//! 同步引擎：宿主拿在手里的句柄。
//!
//! 同步开着的时候，引擎有一条自己的线程（[`worker`]）：单线程的 tokio 运行时，一轮一轮地
//! 同步（[`round`]），附件的传输穿插在轮次之间（[`transfer`]）。宿主的线程——界面、turn
//! ——不等它，例外只有两类，而且都有上限或者是用户自己点的：发送前的那次拉取
//! （[`SyncEngine::presend`]，最多等 `presend_pull_wait_ms`），和面板上的操作（立即同步、
//! 处理待办事项、创建 / 加入 / 退出空间）。
//!
//! 同步关着的时候没有线程、不建同步表、不碰磁盘。用户自己点的本机操作（看回收站、从
//! 回收站恢复、导出导入会话包）不在此列：它们不需要同步开着，做的时候才读写对应的文件。
//!
//! 句柄上的方法分两种：`async` 的要经过引擎线程（排在两轮之间执行）；其余的直接在调用
//! 线程上做（[`local`]），只碰数据库和本机文件——它们是阻塞调用，宿主要从阻塞线程上调。

mod local;
mod round;
mod space;
mod transfer;
mod worker;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use rclaw_store::{sync_db, MemoryStore, SessionStore};
use tokio::sync::{mpsc, oneshot, Notify};

use std::io::Read;

use crate::attach::now_ms;
use crate::bundle::{self, ImportOptions, Imported};
use crate::config::{SyncConfig, SyncPaths};
use crate::db;
use crate::error::{Result, SyncError};

/// 行域删除进度三元组：(channel, chat_id, 被删行主键)。
pub type DeleteProgressKey = (String, String, Option<i64>);
/// 行域删除进度的结果：成功回传全部已删键；错误携带【已提交删除的部分进度】
/// + 文案（`delete_published_sessions_keys` 及其全链）。
pub type DeleteProgressResult =
    std::result::Result<Vec<DeleteProgressKey>, (Vec<DeleteProgressKey>, String)>;
use crate::files;
use crate::pairing::PairingCode;
use crate::publish;
use crate::secrets::Secrets;
use crate::status::SyncStatus;
use crate::transport::net;
use crate::trash;
use crate::wire::Env;
use crate::{blocking, CronHost, Ctx, Reload, SessionGate, SkillHost, SyncEvent, SyncHost};

use transfer::FetchReq;
use worker::{Cmd, Reply};

pub use crate::attach::Backlog;
pub use crate::files::cron::RemoteJob;
pub use crate::files::memory::MemoryRestored;
pub use crate::transport::SelfTestStep;
pub use crate::trash::{MemoryTrashItem, TrashItem};
pub use local::{AttachmentInfo, SessionMark};

/// 边读边算 SHA-256 的读取器：调用方读走的字节和读完时的摘要是同一份内容。
struct HashingReader<R> {
    inner: R,
    ctx: ring::digest::Context,
    total: u64,
}

impl<R: std::io::Read> HashingReader<R> {
    fn new(inner: R) -> Self {
        HashingReader {
            inner,
            ctx: ring::digest::Context::new(&ring::digest::SHA256),
            total: 0,
        }
    }

    fn finish(self) -> ring::digest::Digest {
        self.ctx.finish()
    }
}

impl<R: std::io::Read> std::io::Read for HashingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.ctx.update(&buf[..n]);
            self.total += n as u64;
        }
        Ok(n)
    }
}

/// 一次「按对象核对并读出一份内容」的结果：`Bytes` 里的字节就是核对过的那些
/// （同一次读里算的摘要）。预览、导出、转发都用它，不再「先核对路径、再重新打开」。
#[derive(Debug)]
pub enum AttachmentBytes {
    Bytes(Vec<u8>),
    /// 登记的明文长度超过调用方给的上限（预览/原图这类读进内存的入口）。
    TooLarge,
    /// 内容对不上（被就地改写过）或文件/路径不安全。
    Rejected,
    /// 读文件时的 I/O 失败（权限、共享冲突、磁盘错误）：不是内容对不上，调用方
    /// 按「暂时读不了」处理，不能当成文件被改写。
    Failed,
    /// 核不了（没有登记/引用、读不出密钥）：按老行为处理。
    Unverifiable,
}

/// 「边核对边交给调用方」的结果：保存快照、读缓存副本用。
#[derive(Debug, Clone)]
pub enum AttachmentCopy {
    /// 交出去的字节就是 `blob` 这个对象（摘要来自同一次读）。
    Copied,
    /// 内容对得上，但登记是旧版本按明文摘要写的（无密钥时导入会话包留下的）：
    /// 内容一样，调用方可以照常用；`keyed` 是这次核对算出的带密钥对象名，调用方在
    /// 整次操作成功之后用 [`SyncEngine::settle_legacy_blob`] 归一（或确认别人已归一）。
    CopiedLegacy { keyed: String },
    /// 内容对不上（缓存副本被原地改写过）：调用方写出去的东西要作废。
    Rejected,
    /// 核不了（没有登记、不在本机、读不出密钥）：按老行为处理。
    Unverifiable,
}

/// 暂存一份「核对过的副本」的结果。
#[derive(Debug)]
pub enum AttachmentStage {
    /// 副本已写好，字节核对过。
    Staged(String),
    /// 内容对不上 / 路径不安全：调用方不能退回原路径。
    Rejected,
    /// 暂存 I/O 失败（建目录、写盘、磁盘满、权限）：不是内容问题，调用方按
    /// 「暂时打不开/写不出」处理，不能当成「内容被改写了」。
    Failed,
    /// 核不了（没有登记/引用、读不出密钥）：按老行为。
    Unverifiable,
}

/// 文件版本针（长度-修改时间-变更时间）：流式入口钉「核对过的那一份」用。
/// 工作区里 `path` 上的文件是不是这个对象（`on_blob_want` 判断「放回原处」用）。
pub(crate) fn file_is_blob(
    keys: &crate::crypto::Keys,
    path: &std::path::Path,
    blob: &str,
    size: u64,
) -> bool {
    local::same_blob(keys, path, blob, size)
}

pub fn file_version_pin(path: &std::path::Path) -> Option<String> {
    local::file_version_pin(path)
}

/// 同一个文件的版本针，但全部字段取自这个已经打开的句柄（校验与发送同一个文件）。
pub fn file_version_pin_of(file: &std::fs::File) -> Option<String> {
    local::file_version_pin_of(file)
}

/// 一次「按对象核对要读/要导出的文件」的结果（§8.7）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachmentReadCheck {
    /// 内容就是它；`pin` 是核对到的那一份的版本（`长度-修改时间`，流式入口用它钉住）。
    Verified { pin: String },
    /// 内容对不上（被就地改写过），或者路径不安全。
    Mismatch,
    /// 没有登记/引用、读不出密钥、文件读不了：核不了，按老行为处理。
    Unverifiable,
}
pub use space::{apply_pairing, pairing_config};
pub use worker::{
    storage_intent_clear_if, storage_intent_config, storage_intent_plan, storage_intent_save,
    IntentDeviceNameEdit, StorageIntentPlan, StorageLock,
};

/// 距上次拉取不到这么久就不再拉（发送前、窗口获得焦点、打开会话时）。
pub(crate) const PULL_FRESH_MS: i64 = 5_000;
/// 当前这一轮已经跑了这么久的话，发送前不等它（等也多半等不到）。
const ROUND_BUSY_MS: i64 = 3_000;
/// 引擎线程自己退出之后，距它启动满这么久才自动重新起一条（见 [`SyncEngine::live`]）。
const REVIVE_AFTER: Duration = Duration::from_secs(60);

/// 从宿主的配置文件重读 `[sync]`（见 [`SyncDeps::refresh_config`]）。`Err` = 文件在但
/// 这次读不出来（稍后重试）；`Ok(None)` = 还没有这个文件（按当前配置，与首次运行一致）。
pub type ConfigRefresh = Arc<dyn Fn() -> std::result::Result<Option<SyncConfig>, ()> + Send + Sync>;

/// 宿主注入的依赖。
pub struct SyncDeps {
    pub sessions: SessionStore,
    /// `rclaw.toml` 所在的目录（同步目录是它下面的 `sync/`）。
    pub data_root: PathBuf,
    pub memory: MemoryStore,
    pub gate: Arc<dyn SessionGate>,
    pub host: Arc<dyn SyncHost>,
    pub cron: Option<Arc<dyn CronHost>>,
    pub skills: Option<Arc<dyn SkillHost>>,
    /// 写进设备清单的平台名（`windows`、`android`……）与程序版本。
    pub platform: String,
    pub version: String,
    /// 宿主有没有会话列表、能不能打开同步来的会话。CLI / Termux 没有：只同步文件类数据。
    pub sessions_supported: bool,
    /// 内存紧张的设备（手机）：一次读写的批量小一些。
    pub low_memory: bool,
    /// 宿主侧的重读入口（有的话）：启动/待机接手前引擎会按磁盘上的 `rclaw.toml`
    /// 重读 `[sync]`，确认没有被同一数据目录里的另一个进程改掉。
    pub refresh_config: Option<ConfigRefresh>,
}

/// 宿主告诉引擎「发生了什么」，引擎自己决定要不要同步、什么时候同步。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trigger {
    /// 本机有东西要发布：会话改了名、归档了、设了目标，或者删了会话。
    LocalChange,
    /// 一个 turn 结束了（它的消息去抖之后发布）。不通知也行，引擎每几秒自己看一次。
    TurnEnded,
    /// 应用回到前台。
    Foreground,
    /// 应用转入后台：把手头的冲刷出去，此后按后台的间隔轮询。
    Background,
    /// 窗口获得焦点。
    Focus,
    /// 用户打开了一个会话：拉取一次，并把它末尾引用的附件取回来。
    OpenSession { channel: String, chat_id: String },
    /// 导入了会话包、从回收站恢复了会话：所有会话重新扫描一遍。
    Imported,
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 引擎线程与句柄共用的状态。每次启动引擎线程新建一份：上一个线程收尾时写的东西不会
/// 串到新线程上。
pub(crate) struct Shared {
    pub ctx: Arc<Ctx>,
    pub platform: String,
    pub version: String,
    pub sessions_supported: bool,
    pub low_memory: bool,
    /// 宿主侧的重读入口（有的话）：启动/待机接手前按磁盘上的 `rclaw.toml` 重新取一份
    /// `[sync]`，确认配置没有被同一数据目录里的另一个进程改掉。`Err` = 文件在但这次
    /// 读不出来（稍后重试），`Ok(None)` = 还没有这个文件（按当前配置，与首次运行一致）。
    pub refresh_config: Option<ConfigRefresh>,
    /// 宿主与引擎线程共用的一份配置（桌面 + CLI 共用一个数据目录时，启动那一刻的
    /// 配置可能已被另一个进程更新；引擎线程从磁盘确认后会写回这里，宿主读到的就是
    /// 同一份）。
    pub config: Arc<Mutex<SyncConfig>>,
    /// 共享配置的版本（见 [`Inner::config_version`]）：引擎线程提交磁盘确认前复核。
    pub config_version: Arc<std::sync::atomic::AtomicU64>,
    /// 引擎线程实际安装过的配置序号：保存/加入的回执带着它，宿主只在「没有更新的
    /// 安装」时才发布自己那一份——发布顺序跟随 worker 的提交顺序，而不是回执到达顺序。
    pub config_seq: Arc<std::sync::atomic::AtomicU64>,
    view: Mutex<local::View>,
    /// 上次拉取成功的时刻（Unix 毫秒）。
    pub last_pull_ms: AtomicI64,
    /// 上一轮访问存储是成功的。
    pub storage_ok: AtomicBool,
    /// 正在跑的这一轮是什么时候开始的（Unix 毫秒）；没有在跑为 0。
    pub round_since_ms: AtomicI64,
    /// 已经创建或加入了同步空间。
    pub paired: AtomicBool,
    pub paused: AtomicBool,
    /// 正等着引擎线程回话的调用数。一轮同步看到有人在等，就把还能往后放的活留给下一轮。
    waiting: AtomicU32,
    /// 下载任务的入口；没有连上同步空间时为空。
    fetch: Mutex<Option<mpsc::UnboundedSender<FetchReq>>>,
    /// 叫醒上传任务。
    pub uploads: Notify,
    /// 附件任务请引擎马上跑一轮（有 `blob.want` 要发）。
    pub kick: Notify,
    /// 有点名要过的附件：以后的轮次隔一阵去取一次。
    pub wants: AtomicBool,
    /// 本机设置的附件大小上限（字节）。比它大的附件不取回（§11.3）；下载任务不经引擎
    /// 线程的命令循环，所以放在这里，配置改了由引擎线程更新。
    pub attachment_max: AtomicU64,
}

impl Shared {
    fn new(inner: &Inner, config: &SyncConfig) -> Shared {
        Shared {
            attachment_max: AtomicU64::new(config.attachment_max_bytes()),
            ctx: inner.ctx.clone(),
            platform: inner.platform.clone(),
            version: inner.version.clone(),
            sessions_supported: inner.sessions_supported,
            low_memory: inner.low_memory,
            refresh_config: inner.refresh_config.clone(),
            config: inner.config.clone(),
            config_version: inner.config_version.clone(),
            config_seq: inner.config_seq.clone(),
            view: Mutex::new(local::View {
                state: "syncing",
                ..local::View::default()
            }),
            last_pull_ms: AtomicI64::new(0),
            storage_ok: AtomicBool::new(true),
            round_since_ms: AtomicI64::new(0),
            paired: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            waiting: AtomicU32::new(0),
            fetch: Mutex::new(None),
            uploads: Notify::new(),
            kick: Notify::new(),
            wants: AtomicBool::new(false),
        }
    }

    pub(crate) fn emit(&self, event: SyncEvent) {
        self.ctx.host.emit(event);
    }

    /// 改面板上的状态；有变化才通知界面。
    pub(crate) fn set_state(&self, state: &'static str, message: Option<String>) {
        let changed = {
            let mut view = lock(&self.view);
            let changed = view.state != state || view.message != message;
            view.state = state;
            view.message = message;
            changed
        };
        if changed {
            self.emit(SyncEvent::Status);
        }
    }

    /// 本机所在的空间、存没存着存储的密码。
    pub(crate) fn set_space(&self, space_id: Option<String>, secret_saved: bool) {
        let changed = {
            let mut view = lock(&self.view);
            let changed = view.space_id != space_id || view.secret_saved != secret_saved;
            view.space_id = space_id;
            view.secret_saved = secret_saved;
            changed
        };
        if changed {
            self.emit(SyncEvent::Status);
        }
    }

    /// 完整地跑完了一轮。
    pub(crate) fn mark_synced(&self) {
        lock(&self.view).last_sync_ms = now_ms();
    }

    fn view(&self) -> local::View {
        lock(&self.view).clone()
    }

    /// 有调用在等引擎线程回话。
    pub(crate) fn interrupted(&self) -> bool {
        self.waiting.load(Ordering::Relaxed) > 0
    }

    pub(crate) fn set_fetch(&self, sender: Option<mpsc::UnboundedSender<FetchReq>>) {
        *lock(&self.fetch) = sender;
    }

    /// 排一个取回附件的请求。没有连上同步空间时返回 `false`。
    pub(crate) fn request_fetch(&self, blob: String, user: bool, request: Option<String>) -> bool {
        lock(&self.fetch).as_ref().is_some_and(|sender| {
            sender
                .send(FetchReq {
                    blob,
                    user,
                    request,
                })
                .is_ok()
        })
    }
}

/// 清理分享缓存目录：删掉一小时前的旧副本，最多留 `keep` 份（新的在前）。
/// 暂存条目的最近活动时间：目录取「自己与直接子项的 mtime 最大值」——点播的流只刷新
/// 文件本身的 mtime，父目录的 mtime 不会跟着变（每个请求一个随机子目录，按目录时间判断
/// 会把正在播放的副本当成旧的删掉）。
fn entry_activity(path: &std::path::Path, meta: &std::fs::Metadata) -> std::time::SystemTime {
    let mut newest = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
    if meta.is_dir() {
        if let Ok(children) = std::fs::read_dir(path) {
            for child in children.flatten() {
                if let Ok(child_meta) = child.metadata() {
                    if let Ok(modified) = child_meta.modified() {
                        newest = newest.max(modified);
                    }
                }
            }
        }
    }
    newest
}

/// 一条暂存条目现在是不是「最近还在用」（回收的宽限期）。比扫描时刻还新的
/// （扫描之后刚被读过）也算。
fn entry_fresh(now: std::time::SystemTime, path: &std::path::Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    let activity = entry_activity(path, &meta);
    activity >= now
        || now
            .duration_since(activity)
            .map(|age| age.as_secs() <= 300)
            .unwrap_or(false)
}

fn prune_share_cache(dir: &std::path::Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    // 每个请求一个随机子目录（暂存文件名保持原样），也有直接放的普通文件：两种都算。
    let mut files: Vec<(std::time::SystemTime, std::path::PathBuf, bool)> = entries
        .flatten()
        .filter_map(|entry| {
            let meta = entry.metadata().ok()?;
            let is_file = meta.is_file();
            Some((entry_activity(&entry.path(), &meta), entry.path(), is_file))
        })
        .collect();
    files.sort_by_key(|file| std::cmp::Reverse(file.0));
    let now = std::time::SystemTime::now();
    for (index, (mtime, path, is_file)) in files.into_iter().enumerate() {
        let age = now
            .duration_since(mtime)
            .map(|age| age.as_secs())
            .unwrap_or(0);
        // 刚写下 / 刚被读过的（播放中的流每读一段会刷新 mtime）不删：删掉正在播放、
        // 正在分享（chooser 还开着）的副本会让后续 Range 请求 404。
        if age <= 300 {
            continue;
        }
        let stale = age > 3600;
        if index >= keep || stale {
            // 扫描和删除之间可能刚有 Range 请求刷新过：删之前再核一次活跃时间
            // （目录也要核：点播的副本在随机子目录里，活跃的是它里面的文件）。
            if entry_fresh(now, &path) {
                continue;
            }
            let _ = if is_file {
                std::fs::remove_file(&path)
            } else {
                std::fs::remove_dir_all(&path)
            };
        }
    }
}

/// 撤掉一条为「重新下载」临时补的 `BLOB_REMOTE` 登记（只撤还是这个状态的）。
///
/// `attempt` 是取回开始时记下的尝试标识：只撤**这一次**留下的标记与登记。一次旧的
/// 取回晚到的清理（超时、连接断开）不能把新一次重试的登记删掉。
pub(crate) fn drop_remote_registration(ctx: &crate::Ctx, blob: &str, attempt: Option<&str>) {
    let Some(attempt) = attempt else {
        return;
    };
    let commit = ctx.space.begin();
    if !commit.valid() {
        return;
    }
    let _ = db::write(ctx.db(), |tx| {
        if !commit.valid() {
            return Ok(());
        }
        // 只撤「这次重试临时补的」那一条：标记还是这一次的、行还是等待取回。并发登记
        // 进来的普通登记（没有标记，或已变成取回完成）不动。
        let probe = db::state_get(tx, crate::db::scope::BLOB_PROBE, blob)?
            .and_then(|row| row.value)
            .as_deref()
            .and_then(crate::attach::probe_parts)
            .is_some_and(|(_, token, _)| token == attempt);
        if probe {
            if let Some(row) = db::blob_get(tx, blob)? {
                if row.state == crate::db::BLOB_REMOTE {
                    db::blob_delete(tx, blob)?;
                }
            }
            tx.execute(
                "DELETE FROM sync_state WHERE scope = ?1 AND key = ?2",
                rusqlite::params![crate::db::scope::BLOB_PROBE, blob],
            )?;
        }
        Ok(())
    });
}

/// 一次等引擎线程回话的调用。
struct Waiting(Arc<Shared>);

impl Waiting {
    fn enter(shared: &Arc<Shared>) -> Waiting {
        shared.waiting.fetch_add(1, Ordering::Relaxed);
        Waiting(shared.clone())
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        self.0.waiting.fetch_sub(1, Ordering::Relaxed);
    }
}

/// 一条正在运行的引擎线程。命令通道的发送端只放在这里：句柄全部释放时通道关闭，线程
/// 随之退出。
struct Running {
    commands: mpsc::UnboundedSender<Cmd>,
    shared: Arc<Shared>,
    started: Instant,
}

impl Running {
    /// 引擎线程自己退出了：没能启动，或者中途出了没料到的错。正常停下（关掉同步、
    /// [`SyncEngine::stop`]）之前这一项已经先拿掉了，走不到这里。
    fn dead(&self) -> bool {
        self.commands.is_closed()
    }
}

struct Inner {
    ctx: Arc<Ctx>,
    platform: String,
    version: String,
    sessions_supported: bool,
    low_memory: bool,
    /// 宿主侧的重读入口：引擎线程在打开连接前按磁盘确认 `[sync]`。
    refresh_config: Option<ConfigRefresh>,
    config: Arc<Mutex<SyncConfig>>,
    /// 配置版本：宿主每次整份发布配置（`apply_config`、保存存储、加入空间）都 +1。
    /// 引擎线程从磁盘确认存储段前记下版本，提交合并时发现变了就重读，避免把较早读到
    /// 的存储段写回已经换了设置的那一份。
    config_version: Arc<std::sync::atomic::AtomicU64>,
    config_seq: Arc<std::sync::atomic::AtomicU64>,
    running: Mutex<Option<Running>>,
}

/// 引擎句柄。克隆出来的句柄指向同一个引擎。
#[derive(Clone)]
pub struct SyncEngine {
    inner: Arc<Inner>,
}

fn not_enabled() -> SyncError {
    SyncError::other("多端同步没有开启")
}

impl SyncEngine {
    /// 只组装，不碰磁盘、不起线程；[`SyncEngine::start`] 之后才开始同步。
    pub fn new(deps: SyncDeps, config: SyncConfig) -> SyncEngine {
        let ctx = Ctx {
            env: Env::new(&deps.sessions, &deps.data_root),
            paths: SyncPaths::new(&deps.data_root),
            layout: deps.sessions.layout().clone(),
            memory: deps.memory,
            gate: deps.gate,
            host: deps.host,
            cron: deps.cron,
            skills: deps.skills,
            space: Arc::new(crate::SpaceEpoch::default()),
        };
        SyncEngine {
            inner: Arc::new(Inner {
                ctx: Arc::new(ctx),
                platform: deps.platform,
                version: deps.version,
                sessions_supported: deps.sessions_supported,
                low_memory: deps.low_memory,
                refresh_config: deps.refresh_config,
                config: Arc::new(Mutex::new(config)),
                config_version: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                config_seq: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                running: Mutex::new(None),
            }),
        }
    }

    /// 配置里开着同步就启动引擎线程。
    pub fn start(&self) {
        let config = self.config();
        let mut running = lock(&self.inner.running);
        if config.enabled && running.as_ref().is_none_or(Running::dead) {
            *running = self.spawn(config);
        }
    }

    /// 停掉引擎线程（它做完手头这一轮就退出，不等它）。
    pub fn stop(&self) {
        if let Some(running) = lock(&self.inner.running).take() {
            let _ = running.commands.send(Cmd::Stop);
        }
    }

    /// 配置交给引擎（用户在设置里改的，或者重新读了 `rclaw.toml`）。开关变了就启停引擎
    /// 线程，其余的交给它自己对比。
    ///
    /// 没变的配置也交过去：面板上的「重试」就是把现有的配置再存一遍，没连上同步空间的
    /// 引擎线程收到之后会再试一次。线程自己退出了的话重新起一条。
    pub fn apply_config(&self, config: SyncConfig) -> Result<()> {
        // 兼容入口：非阻塞地拿存储协议锁，被占用就返回可处理的错误（持锁的保存路径
        // 会负责发布）。不能阻塞等待：从 `save_storage_with` 的写盘回调里重入时，
        // 锁正被这个保存自己持有，等待会死锁。
        let paths = self.inner.ctx.paths.clone();
        let Some(_lock) = worker::StorageLock::try_acquire(&paths)? else {
            return Err(SyncError::other(
                "同步设置正在保存，稍后重试发布（当前调用未生效）",
            ));
        };
        self.apply_config_locked(config);
        Ok(())
    }

    /// 在**已持有存储协议锁**时发布配置：写盘、读盘与发布在同一临界区里，较早读到的
    /// 快照不会盖过之后完成的保存。发布存储段变化会推进提交代次（旧意图失效）。
    pub fn apply_config_locked(&self, config: SyncConfig) {
        let paths = self.inner.ctx.paths.clone();
        let _ = worker::storage_commit_advance_if_changed(&paths, &config);
        let mut running = lock(&self.inner.running);
        let host_seq = {
            // 值与版本、安装序号在同一把锁里提交：引擎线程只会在锁内看到成对的
            // 「新值 + 新版本 + 新序号」。更早派发的保存/加入回执（序号更小）不能
            // 把这份发布覆盖回去；旧的重配命令带着小序号也不会再发布。
            let mut guard = lock(&self.inner.config);
            *guard = config.clone();
            self.inner.config_version.fetch_add(1, Ordering::Relaxed);
            self.inner.config_seq.fetch_add(1, Ordering::Relaxed) + 1
        };
        // 这次发布是一次显式改名：取消仍在等待的旧设备名编辑（凭据部分保留）。
        let _ = worker::storage_intent_cancel_name_edit(&paths, &config.device_name);
        if !config.enabled {
            if let Some(running) = running.take() {
                let _ = running.commands.send(Cmd::Stop);
            }
            return;
        }
        let delivered = running.as_ref().is_some_and(|live| {
            live.commands
                .send(Cmd::Reconfigure(config.clone(), host_seq))
                .is_ok()
        });
        if !delivered {
            *running = self.spawn(config);
        }
    }

    pub fn config(&self) -> SyncConfig {
        lock(&self.inner.config).clone()
    }

    /// 引擎线程最近一次安装配置的序号（见 [`Inner::config_seq`]）。宿主用它判断
    /// 「我这次加入/保存是不是最后一次安装」，免得迟到的回写盖掉更新的设置。
    pub fn config_seq(&self) -> u64 {
        self.inner.config_seq.load(Ordering::Relaxed)
    }

    fn spawn(&self, config: SyncConfig) -> Option<Running> {
        let shared = Arc::new(Shared::new(&self.inner, &config));
        let (commands, receiver) = mpsc::unbounded_channel();
        match worker::spawn(shared.clone(), config, receiver) {
            Ok(()) => Some(Running {
                commands,
                shared,
                started: Instant::now(),
            }),
            Err(error) => {
                tracing::error!("同步引擎的线程没能启动: {error}");
                None
            }
        }
    }

    /// 在运行的引擎线程。
    ///
    /// 线程自己退出了的话（[`Running::dead`]）在这里重新起一条。`force`（用户点名要做的
    /// 操作）时马上起；否则要等到距它启动满 [`REVIVE_AFTER`]——一起来就出错的线程不会被
    /// 界面上的各种动静带着连轴转。
    fn live(&self, force: bool) -> Option<(mpsc::UnboundedSender<Cmd>, Arc<Shared>)> {
        let mut running = lock(&self.inner.running);
        let revive = running
            .as_ref()
            .is_some_and(|old| old.dead() && (force || old.started.elapsed() >= REVIVE_AFTER));
        if revive {
            let config = self.config();
            if config.enabled {
                tracing::warn!("同步引擎的线程已经退出，重新启动");
                *running = self.spawn(config);
            }
        }
        running
            .as_ref()
            .filter(|running| !running.dead())
            .map(|running| (running.commands.clone(), running.shared.clone()))
    }

    /// 引擎线程不在时，给调用方的说法。
    fn not_running(&self) -> SyncError {
        if self.config().enabled {
            SyncError::other("同步引擎没有在运行，请到「多端同步」页面点「重试」")
        } else {
            not_enabled()
        }
    }

    /// 通知引擎发生了什么。不阻塞；同步没开时什么都不做。
    pub fn notify(&self, trigger: Trigger) {
        if let Some((commands, _)) = self.live(false) {
            let _ = commands.send(Cmd::Trigger(trigger));
        }
    }

    /// 把一个命令交给引擎线程，等它在两轮之间执行完。
    async fn call<T>(&self, make: impl FnOnce(Reply<T>) -> Cmd) -> Result<T> {
        let Some((commands, shared)) = self.live(true) else {
            return Err(self.not_running());
        };
        let (reply, answer) = oneshot::channel();
        let _waiting = Waiting::enter(&shared);
        commands.send(make(reply)).map_err(|_| self.not_running())?;
        answer
            .await
            .map_err(|_| SyncError::other("同步引擎已经停止"))?
    }

    // -- 经引擎线程的操作 -----------------------------------------------------

    /// 「立即同步」：马上完整地跑一轮，返回这一轮成没成。
    pub async fn sync_now(&self) -> Result<()> {
        self.call(Cmd::SyncNow).await
    }

    /// 发送消息之前调（§7.4）：如果这个会话参与同步、距上次拉取已经有一阵，先拉取一次，
    /// 让别的设备刚写的内容先落到本机，尽量不分叉。从进来算起最多等
    /// `presend_pull_wait_ms`（查这个会话参不参与同步的那次读库也算在里面），到点就返回，
    /// 已经开始的拉取在后台接着做。斜杠命令、不参与同步的会话、同步暂停或关着、上一次
    /// 访问存储失败时都不等。
    pub async fn presend(&self, channel: &str, chat_id: &str, text: &str) {
        if text.trim_start().starts_with('/') {
            return;
        }
        let (enabled, wait_ms) = {
            let config = lock(&self.inner.config);
            (config.enabled, config.presend_pull_wait_ms)
        };
        let Some((commands, shared)) = self.live(false) else {
            return;
        };
        if !enabled
            || !shared.paired.load(Ordering::Relaxed)
            || shared.paused.load(Ordering::Relaxed)
        {
            return;
        }
        // 续聊要用到的附件（会话末尾引用的、还在别的设备上的）顺带取回来。
        let _ = commands.send(Cmd::Prefetch {
            channel: channel.to_string(),
            chat_id: chat_id.to_string(),
        });
        let now = now_ms();
        let round_since = shared.round_since_ms.load(Ordering::Relaxed);
        if wait_ms == 0
            || !shared.storage_ok.load(Ordering::Relaxed)
            || now - shared.last_pull_ms.load(Ordering::Relaxed) < PULL_FRESH_MS
            || (round_since > 0 && now - round_since > ROUND_BUSY_MS)
        {
            return;
        }
        let pull = async {
            let eligible = {
                let (ctx, config) = (self.inner.ctx.clone(), self.config());
                let supported = self.inner.sessions_supported;
                let (channel, chat_id) = (channel.to_string(), chat_id.to_string());
                blocking(move || {
                    db::read(ctx.db(), |conn| {
                        if !sync_db::sync_tables_exist(conn)? {
                            return Ok(false);
                        }
                        let s = local::local_settings(conn, &config, supported)?;
                        publish::eligible(conn, &s, &channel, &chat_id)
                    })
                })
                .await
            };
            if !matches!(eligible, Ok(true)) {
                return;
            }
            let (reply, answer) = oneshot::channel();
            let _waiting = Waiting::enter(&shared);
            if commands.send(Cmd::Presend(reply)).is_ok() {
                let _ = answer.await;
            }
        };
        // 一个期限管两段：读库排在别的事务后面等久了，也不会让发送多等。
        let _ = tokio::time::timeout(Duration::from_millis(wait_ms), pull).await;
    }

    /// 暂停 / 恢复同步。暂停期间不跑轮次、不自动上传；用户点名要的附件照样取。
    pub async fn set_paused(&self, paused: bool) -> Result<()> {
        self.call(|reply| Cmd::Pause(paused, reply)).await
    }

    /// 处理一条待办事项：`accept` / `reject`（等确认的人格、技能、bot 改动）、`retry` /
    /// `discard`（被隔离的会话）、`dismiss`（提示）。
    ///
    /// `reviewed` 是用户看到的那一版（[`PendingItem::version`]，详情里的 `hlc`）。等确认的
    /// 改动必须带着它：事项的标识不随版本变，用户看着旧内容点「接受」的时候，等着的可能
    /// 已经是另一份没看过的内容了——对不上就拒绝，让用户重新看。
    pub async fn resolve_pending(
        &self,
        id: &str,
        action: &str,
        reviewed: Option<&str>,
    ) -> Result<()> {
        let (id, action) = (id.to_string(), action.to_string());
        let reviewed = reviewed.map(str::to_string);
        self.call(|reply| Cmd::Resolve {
            id,
            action,
            reviewed,
            reply,
        })
        .await
    }

    /// 把别的设备上的一个定时任务接管到本机（§8.6）。`force`：那台设备已经标成「已丢失」，
    /// 不等它确认。`reviewed` 是用户看到的那份定义的版本（[`RemoteJob::version`]）：那台
    /// 设备在这之后改过任务的话不办，让用户先看新的。
    pub async fn cron_takeover(
        &self,
        owner: &str,
        id: &str,
        force: bool,
        reviewed: &str,
    ) -> Result<()> {
        let (owner, id, reviewed) = (owner.to_string(), id.to_string(), reviewed.to_string());
        self.call(|reply| Cmd::Takeover {
            owner,
            id,
            force,
            reviewed,
            reply,
        })
        .await
    }

    /// 创建一个新的同步空间（本机是第一台设备）。
    pub async fn create_space(&self) -> Result<()> {
        self.call(Cmd::CreateSpace).await
    }

    /// 用配对码加入一个同步空间。返回加入之后的配置——配对码里带了存储设置的话与原来
    /// 不同，宿主负责把它写回 `rclaw.toml`（不必再调 [`SyncEngine::apply_config`]）。
    pub async fn join_space(&self, code: &str) -> Result<SyncConfig> {
        self.join_space_with_seq(code)
            .await
            .map(|(config, _)| config)
    }

    /// 同 [`Self::join_space`]，另外返回这次加入在引擎线程里的安装序号：宿主写回
    /// `rclaw.toml` 前用它确认「这仍是最近一次安装」，迟到的回写不会盖掉更新的设置。
    pub async fn join_space_with_seq(&self, code: &str) -> Result<(SyncConfig, u64)> {
        let code = code.trim().to_string();
        let host_seq = self.inner.config_seq.load(Ordering::Relaxed);
        let (joined, seq) = self
            .call(|reply| Cmd::JoinSpace {
                code,
                host_seq,
                reply,
            })
            .await?;
        {
            let mut guard = lock(&self.inner.config);
            if seq == self.inner.config_seq.load(Ordering::Relaxed) {
                *guard = joined.clone();
                self.inner.config_version.fetch_add(1, Ordering::Relaxed);
            } else {
                tracing::info!("加入空间的回执不是最新安装，跳过发布（由更新的那次提交发布）");
            }
        }
        Ok((joined, seq))
    }

    /// 退出同步空间：本机的密钥与存储凭据清掉，会话、记忆等数据原样留着。
    ///
    /// 同步关着的时候（没有引擎线程）也能退：本机可能还配着对，`/clear confirm local` 要
    /// 靠它把配对解掉。那时直接在这里做，先拿引擎锁——用同一个数据目录的另一个进程正在
    /// 同步的话，不能在它脚下把密钥和同步状态清掉。
    pub async fn leave_space(&self) -> Result<()> {
        if self.live(true).is_some() {
            // 在线路径把结果（成功或业务错误）原样交回：已经执行过的退出不能再走
            // 离线路径重复清理。关闭态的 worker 会在命令里自己走离线退出。
            return self.call(Cmd::LeaveSpace).await;
        }
        // 离线（同步从启动起就关着，没有引擎线程）：整个退出放到独立任务里执行到
        // 结算。先取引擎锁、再读 secrets 与待恢复记录——另一个进程正在退出/重建的
        // 中途，不能在它脚下清理本机状态。调用方对这次等待有 5 秒上限：future 被
        // 丢弃时任务仍在跑、仍持锁，远端标记（文件后端的 space.json）与本机写入都
        // 不会在锁释放之后继续——否则迟到的「创建空间」写入会把后来标成关闭的空间
        // 重新打开。
        let ctx = self.inner.ctx.clone();
        let config = self.config();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let result = async {
                let paths = ctx.paths.clone();
                let (lock, mut secrets) = blocking(move || {
                    let lock = worker::take_lock(&paths)?
                        .ok_or_else(|| SyncError::other(worker::STANDBY_HINT))?;
                    let secrets = Secrets::load(&paths)?;
                    Ok((std::sync::Arc::new(lock), secrets))
                })
                .await?;
                let result = space::leave(&ctx, &config, &mut secrets, Some(lock.clone())).await;
                drop(lock);
                result
            }
            .await;
            let _ = tx.send(result);
        });
        rx.await
            .unwrap_or_else(|_| Err(SyncError::other("退出同步空间的任务没有回话（稍后重试）")))
    }

    /// 重置同步空间（§11.2，设备丢失之后用）：换新空间、新密钥，其余设备要拿新的配对码
    /// 重新加入。
    pub async fn reset_space(&self) -> Result<()> {
        self.call(Cmd::ResetSpace).await
    }

    /// 本机所在空间的配对码。`include_storage`：带上存储的地址与凭据，新设备扫一下就能
    /// 用。配对码等同于密钥，只能显示给用户，不能写进日志、会话或记忆。
    pub async fn pairing_code(&self, include_storage: bool) -> Result<String> {
        self.call(|reply| Cmd::PairingCode {
            include_storage,
            reply,
        })
        .await
    }

    /// 保存存储的密码（WebDAV 的密码 / 对象存储的 Secret Key）。它只存在本机的
    /// `sync/secrets.json` 里，不进 `rclaw.toml`。
    pub async fn set_storage_secret(&self, secret: &str) -> Result<()> {
        let secret = secret.to_string();
        self.call(|reply| Cmd::SetSecret { secret, reply }).await
    }

    /// 存储的设置与密码一起保存并生效（面板「保存」用这个）：密码按这条命令里的配置
    /// 绑定存储账户，中间不会有别的配置变更插进来。`secret` 为空 = 不动已经存着的。
    ///
    /// 派发之前先把「更新意图」落盘：命令失败（worker 待机、secrets 写失败）时，
    /// `rclaw.toml` 已经是新的一套而 secrets 还是旧的，重启后的引擎会按记录把剩下的
    /// 一半补上。命令成功才把新配置公布给宿主、清掉意图——失败时宿主内存里仍是旧配置，
    /// 界面上看到的与实际生效的一致。
    pub async fn save_storage(&self, config: SyncConfig, secret: Option<String>) -> Result<()> {
        self.save_storage_with(
            config,
            secret,
            None,
            |config| Ok(config.clone()),
            |_| Ok(()),
        )
        .await
    }

    /// 保存存储设置与密码的完整协议：`persist` 在这一段里把设置写回宿主的配置文件
    /// （`rclaw.toml`）。整段在一把跨进程锁里串行：先落「更新意图」→ 写配置文件 →
    /// 引擎按同一条请求绑定 secrets 并生效 → 按意图标识结算。中途失败留下意图，下次
    /// 启动由宿主与引擎收敛到同一套；两次保存不会交错出 TOML 与运行配置各一套的状态。
    pub async fn save_storage_with<M, W>(
        &self,
        config: SyncConfig,
        secret: Option<String>,
        // 这次请求**明确修改**的设备名目标（向导里编辑过）：原值取锁内合并时磁盘上
        // 的当前名——向导打开时的基线可能早已过期。`None` = 不负责设备名。
        explicit_device_name: Option<String>,
        merge: M,
        write: W,
    ) -> Result<()>
    where
        M: FnOnce(&SyncConfig) -> std::result::Result<SyncConfig, String> + Send + 'static,
        W: FnOnce(&SyncConfig) -> std::result::Result<(), String> + Send + 'static,
    {
        let paths = self.inner.ctx.paths.clone();
        let lock_paths = paths.clone();
        let _lock = blocking(move || worker::StorageLock::acquire(&lock_paths)).await?;
        let secret = secret.filter(|secret| !secret.is_empty());
        // 协议顺序：锁内先算出要提交的配置（宿主把它和磁盘上的最新一份合并），**先**
        // 耐久登记「更新意图」（含这次要绑的密码），再写 TOML、派发命令。意图没写上
        // 就停下：不能出现「TOML 已经是新存储、凭据却还绑在旧账户」而重启后无从恢复
        // 的状态。
        let mut merged = blocking(move || merge(&config).map_err(SyncError::other)).await?;
        // 明确改名：原值取锁内读到的磁盘名（不是向导打开时的旧基线），再把目标写进
        // 要落盘的配置。
        let device_edit = explicit_device_name.and_then(|to| {
            if merged.device_name == to {
                None
            } else {
                let edit = (merged.device_name.clone(), to.clone());
                merged.device_name = to;
                Some(edit)
            }
        });
        // 最后一份 TOML 已提交的记录先放进备份：新请求在这之后任何一步失败，启动
        // 都能按磁盘存储段找回它；备份都写不成就别动任何东西。
        if let Some(prev) = worker::storage_intent_last_written(&paths, &merged)? {
            worker::storage_intent_backup_save(&paths, &prev)?;
        }
        let id = worker::storage_intent_save(&paths, &merged, secret.as_deref(), device_edit)?;
        let written = {
            let target = merged.clone();
            blocking(move || write(&target).map_err(SyncError::other)).await
        };
        if let Err(error) = written {
            // 确定 TOML 没换成：删掉这次的主记录（它从没生效）；备份里的上一份仍
            // 可按磁盘存储段恢复。
            let _ = worker::storage_intent_clear_if(&paths, &id);
            return Err(error);
        }
        // TOML 已写成：存储段若变了，这里才推进提交代次并淘汰其它存储段的旧记录
        // （登记意图时没有动过它们）。
        let _ = worker::storage_commit_advance_if_changed(&paths, &merged);
        // 这一条从此有资格在启动时被采用（要等密码补上才结算）。
        if let Err(error) = worker::storage_intent_mark_written(&paths, &id) {
            tracing::warn!("记录存储设置的提交状态失败: {error}");
        }
        let config = merged;
        let seq = self
            .call(|reply| Cmd::SaveStorage {
                config: config.clone(),
                secret,
                reply,
            })
            .await?;
        // 密码已经绑定、配置已经生效：先删落选的备份，再删主记录（中途中断时
        // 胜出记录还在，下次启动接着结算同一笔）。
        worker::storage_intent_settle(&paths, false)?;
        {
            // 发布顺序跟随 worker 的安装顺序：回执号不是当前最新的安装（期间又装了
            // 别的配置）就不发布这一份，让最后安装的那条路径去发布。
            let mut guard = lock(&self.inner.config);
            if seq == self.inner.config_seq.load(Ordering::Relaxed) {
                *guard = config;
                self.inner.config_version.fetch_add(1, Ordering::Relaxed);
            } else {
                tracing::info!("保存存储设置的回执不是最新安装，跳过发布（由更新的那次提交发布）");
            }
        }
        Ok(())
    }

    /// 用户同意在按流量计费的网络下做首次同步（§8.8）。
    pub async fn confirm_metered(&self) -> Result<()> {
        self.call(Cmd::ConfirmMetered).await
    }

    /// 用户选了「同步已有附件」的范围（§8.8）。
    pub async fn set_backlog(&self, choice: Backlog) -> Result<()> {
        self.call(|reply| Cmd::SetBacklog { choice, reply }).await
    }

    /// 「测试连接」（§10）：用给定的配置——界面上正在填的那一份，还没保存也可以——把存储
    /// 要用到的操作逐个走一遍。`secret` 是界面上刚填的密码；不给就用本机存着的。跑在
    /// 调用方的运行时上，不占引擎线程。
    pub async fn test_connection(
        &self,
        config: &SyncConfig,
        secret: Option<&str>,
    ) -> Vec<SelfTestStep> {
        let paths = self.inner.ctx.paths.clone();
        let mut secrets = blocking(move || Secrets::load(&paths))
            .await
            .unwrap_or_default();
        if let Some(secret) = secret {
            let _ = secrets.set_storage_secret(config, secret.to_string());
        }
        space::test_connection(config, &secrets).await
    }

    /// 取一个 HTTPS 地址出示的证书指纹（自签证书的「信任这张证书」用，§10）。
    pub async fn probe_certificate(url: &str) -> Result<String> {
        let digest = net::probe_certificate(url).await?;
        Ok(net::format_fingerprint(&digest))
    }

    // -- 直接在调用线程上做的本机操作（阻塞） ---------------------------------

    /// 面板上的同步状态。同步没开时不碰数据库。
    pub fn status(&self) -> SyncStatus {
        let config = self.config();
        // 引擎线程不在：面板上显示「同步没有启动」和「重试」。线程是自己退出的话，把它
        // 最后留下的说法带上。
        let stopped = |last: Option<local::View>| local::View {
            state: "error",
            message: last
                .filter(|last| last.state == "error")
                .and_then(|last| last.message)
                .or_else(|| Some("同步引擎没有在运行".into())),
            ..local::View::default()
        };
        let view = match lock(&self.inner.running).as_ref() {
            Some(running) if running.dead() => stopped(Some(running.shared.view())),
            Some(running) => running.shared.view(),
            None if config.enabled => stopped(None),
            None => local::View::default(),
        };
        local::status(
            &self.inner.ctx,
            &config,
            self.inner.sessions_supported,
            view,
        )
    }

    /// 这台设备（这个数据目录）是否在一个同步空间里：创建或加入过，还没有退出。**阻塞**——
    /// 引擎没在这个进程里连着空间时，要读一次 `sync/secrets.json`。
    ///
    /// 同步关着、或者负责同步的是用同一个数据目录的另一个进程时，也算在：运行时的 `/clear`
    /// 据此要用户指明范围。那时候不指明就清空的话，记忆文件空了而合并基线还在，同步一
    /// 恢复（或者那个进程的下一轮）就会把每一条记忆都当成「本机删掉了」发给所有设备。
    pub fn in_space(&self) -> Result<bool> {
        let live = self
            .live(false)
            .is_some_and(|(_, shared)| shared.paired.load(Ordering::Relaxed));
        if live {
            return Ok(true);
        }
        let secrets = Secrets::load(&self.inner.ctx.paths)?;
        if secrets.space_id.is_empty() && secrets.key.is_empty() {
            return Ok(false);
        }
        secrets.space_key()?;
        Ok(true)
    }

    /// 一条待办事项的详情（等确认的改动的新旧内容，给界面做对比）。
    pub fn pending_detail(&self, id: &str) -> Result<serde_json::Value> {
        files::detail(&self.inner.ctx, id)
    }

    /// 删除一个会话（§7.5）。已经发布过的会话：删除会传播到其他设备，本机先留一份在
    /// 回收站；`purge`（「彻底删除」）不留，其他设备也不进回收站。返回会话原来在不在。
    /// 会话正忙时最多等两秒，然后报错。
    pub fn delete_session(&self, channel: &str, chat_id: &str, purge: bool) -> Result<bool> {
        // 回收站留不留只看保留天数，不看同步此刻开没开：发布过的会话，删除登记在库里，
        // 同步一恢复就传出去，所以关着的时候删也要留得回来。
        let keep_trash = self.config().trash_days > 0;
        let existed = local::delete_session(&self.inner.ctx, channel, chat_id, purge, keep_trash)?;
        self.notify(Trigger::LocalChange);
        Ok(existed)
    }

    /// 删除会话并要求会话行主键仍是调用方看到的那一行。校验在删除事务内完成：
    /// 同 chat_id 的重建记录（同步恢复/导入）不会被旧确认误删。
    pub fn delete_session_checked(
        &self,
        channel: &str,
        chat_id: &str,
        purge: bool,
        expected_row_id: i64,
    ) -> Result<bool> {
        let keep_trash = self.config().trash_days > 0;
        let existed = local::delete_session_checked(
            &self.inner.ctx,
            channel,
            chat_id,
            purge,
            keep_trash,
            Some(expected_row_id),
        )?;
        self.notify(Trigger::LocalChange);
        Ok(existed)
    }

    /// 批量清空（一键清空全部会话）的单条删除：语义同 [`Self::delete_session_checked`]，
    /// 返回结构化结果，并在删除事务内核对置顶守卫（`NotPinned`：入口快照读到的置顶
    /// 视图与逐条写入之间刚被置顶的会话不删，什么都没改）。
    ///
    /// `caller_holds_runtime_guard`：调用方已持该会话的运行时合入守卫
    /// （`SessionLifecycle::begin_merge`）——引擎跳过自己的 `hold_session`（同一登记
    /// 重复申请必失败），直接走已占住路径。
    pub fn delete_session_bulk_checked(
        &self,
        channel: &str,
        chat_id: &str,
        purge: bool,
        expected_row_id: i64,
        pin_guard: rclaw_store::session::BulkPinGuard,
        caller_holds_runtime_guard: bool,
    ) -> Result<rclaw_store::session::BulkOutcome> {
        self.delete_session_bulk_checked_opt(
            channel,
            chat_id,
            purge,
            Some(expected_row_id),
            pin_guard,
            caller_holds_runtime_guard,
        )
    }

    /// 同上，但期望行主键可缺省（调用方未绑定行主键的单次删除；登记/守卫语义
    /// 与带行版本一致）。
    pub fn delete_session_bulk_checked_opt(
        &self,
        channel: &str,
        chat_id: &str,
        purge: bool,
        expected_row_id: Option<i64>,
        pin_guard: rclaw_store::session::BulkPinGuard,
        caller_holds_runtime_guard: bool,
    ) -> Result<rclaw_store::session::BulkOutcome> {
        let keep_trash = self.config().trash_days > 0;
        let outcome = local::delete_session_bulk_checked(
            &self.inner.ctx,
            channel,
            chat_id,
            purge,
            keep_trash,
            expected_row_id,
            pin_guard,
            caller_holds_runtime_guard,
        )?;
        self.notify(Trigger::LocalChange);
        Ok(outcome)
    }

    /// `/clear confirm all`（§7.5）第一半：把参与同步、已经发布的会话逐个删除并传播出去，
    /// 本机各留一份在回收站。返回登记删除的会话数。其余会话由调用方接着清。
    ///
    /// 记忆的清空拆在 [`Self::stash_memory_for_clear`]（清空之前留副本）与
    /// [`Self::commit_memory_clear`]（本地清空成功后才登记为可发送的删除）两步：本地清空
    /// 中途失败的话，记忆的删除不能已经发出去。
    ///
    /// 调用方必须保证这期间没有 turn 在跑、合入也进不来（运行时持着静默门调用）：这里不
    /// 逐个去占会话。
    pub fn delete_published_sessions(&self) -> Result<usize> {
        match self.delete_published_sessions_keys() {
            Ok(deleted) => Ok(deleted.len()),
            // 计数口径不关心部分进度：错误包回统一错误类型。
            Err((_, message)) => Err(SyncError::other(message)),
        }
    }

    /// 同上，但回传实际物理删除的 (channel, chat_id) 键集合——/clear all 的
    /// 行域登记按实际提交结算（部分成功时已删键保留登记、未删键恢复快照）。
    /// 错误携带【已提交删除的进度】（逐条提交的部分成功不丢）。
    pub fn delete_published_sessions_keys(&self) -> DeleteProgressResult {
        let config = self.config();
        let keep_trash = config.trash_days > 0;
        match local::delete_published_keys(
            &self.inner.ctx,
            &config,
            self.inner.sessions_supported,
            keep_trash,
        ) {
            Ok(deleted) => {
                self.notify(Trigger::LocalChange);
                Ok(deleted)
            }
            Err((deleted, message)) => {
                // 部分提交：已删行的删除同样要传播给其他设备，再带着进度报错。
                if !deleted.is_empty() {
                    self.notify(Trigger::LocalChange);
                }
                Err((deleted, message))
            }
        }
    }

    /// `/clear confirm all`（§7.5）第二半的前一步：把本机 `MEMORY.md` 现有的条目在回收站
    /// 里留一份，并登记「正在清理」的意图，返回条目标识与这次登记的操作标识。没有可发布
    /// 的副作用：意图先耐久落库，调用方才删本机文件。
    pub fn stash_memory_for_clear(&self) -> Result<(Vec<String>, String)> {
        let config = self.config();
        let keep_trash = config.trash_days > 0;
        // 同步关着时「等同步连上再清」永远等不到：按没加入空间处理（本机删除不传播）。
        let in_space = config.enabled && self.in_space()?;
        local::stash_memory_clear(&self.inner.ctx, keep_trash, in_space)
    }

    /// `/clear confirm all`（§7.5）第二半的后一步：本地清空已成功，把清空登记成发给所有
    /// 设备的删除。`ids` / `op` 是 [`Self::stash_memory_for_clear`] 返回的那些。记忆范围
    /// 关着时没有可发布的删除，只明确结束这次清理的意图（不留下挡住对比的标记）。
    pub fn commit_memory_clear(&self, ids: &[String], op: &str) -> Result<usize> {
        let config = self.config();
        let committed = local::commit_memory_clear(
            &self.inner.ctx,
            &config,
            self.inner.sessions_supported,
            ids,
            op,
        )?;
        self.notify(Trigger::LocalChange);
        Ok(committed)
    }

    /// 标记 / 取消「仅本机」（§7.9）。
    pub fn set_local_only(&self, channel: &str, chat_id: &str, on: bool) -> Result<()> {
        self.set_local_only_confirmed(channel, chat_id, on, true)
    }

    /// 同 [`Self::set_local_only`]，写事务内校验会话行主键（同键重建后旧确认失效）。
    pub fn set_local_only_checked(
        &self,
        channel: &str,
        chat_id: &str,
        on: bool,
        expected_row_id: i64,
        confirmed: bool,
    ) -> Result<()> {
        local::set_local_only_checked(
            &self.inner.ctx,
            &self.config(),
            channel,
            chat_id,
            on,
            Some(expected_row_id),
            confirmed,
        )?;
        self.notify(Trigger::LocalChange);
        Ok(())
    }

    /// 无记录 ID 的「仅本机」：仍走写事务内的发布状态检查，confirmed=true 才允许
    /// 对已发布会话登记跨设备删除。
    pub fn set_local_only_confirmed(
        &self,
        channel: &str,
        chat_id: &str,
        on: bool,
        confirmed: bool,
    ) -> Result<()> {
        local::set_local_only_checked(
            &self.inner.ctx,
            &self.config(),
            channel,
            chat_id,
            on,
            None,
            confirmed,
        )?;
        self.notify(Trigger::LocalChange);
        Ok(())
    }

    pub fn is_local_only(&self, channel: &str, chat_id: &str) -> Result<bool> {
        local::is_local_only(&self.inner.ctx, channel, chat_id)
    }

    /// 会话列表的角标：仅本机、已同步、自动分出的分支、正在别的设备上运行。
    pub fn session_marks(&self) -> Result<Vec<SessionMark>> {
        local::session_marks(
            &self.inner.ctx,
            &self.config(),
            self.inner.sessions_supported,
        )
    }

    /// 一个会话里各条消息引用的附件在本机的情况（§8.7）。
    ///
    /// 清单要能回答「消息里写的那个路径本机是不是真有这份内容」：落点不是消息路径的
    /// （同步缓存里的副本、同一对象的另一个路径），要核对内容摘要，所以这里取出空间
    /// 密钥。没配对、读不出密钥时按「验不了」处理（那种文件不算本机有）。
    pub fn attachments(&self, channel: &str, chat_id: &str) -> Result<Vec<AttachmentInfo>> {
        self.attachments_matching(channel, chat_id, None)
    }

    /// 只要某个附件对象的登记（预览图、保存快照用）：不必核对这个会话里别的文件的
    /// 摘要——会话里文件多的时候，预览/保存不该为此重读一堆不相干的文件。
    pub fn attachments_of(
        &self,
        channel: &str,
        chat_id: &str,
        blob: &str,
    ) -> Result<Vec<AttachmentInfo>> {
        self.attachments_matching(channel, chat_id, Some(blob))
    }

    fn attachments_matching(
        &self,
        channel: &str,
        chat_id: &str,
        blob: Option<&str>,
    ) -> Result<Vec<AttachmentInfo>> {
        let keys = Secrets::load(&self.inner.ctx.paths)
            .ok()
            .and_then(|secrets| secrets.keys().ok());
        local::attachments(&self.inner.ctx, keys.as_ref(), channel, chat_id, blob)
    }

    /// 本机缓存里 `blob` 副本的一次「边核对边交给调用方」的读：`consume` 读走的字节
    /// 与读完时的摘要是同一份内容，摘要要和 `blob` 对上。保存快照用它——调用方写出去
    /// 的字节就是核对过的那些，不给「核对完再按路径重新打开」留窗口。
    ///
    /// `Unverifiable` 表示核不了（没有登记、不在本机、读不出密钥）：调用方按老行为处理。
    /// 旧版明文摘要登记的内容对得上时返回 `CopiedLegacy`（内容可用，登记不改——归一由
    /// 调用方在整次操作成功之后用 [`Self::normalize_cached_blob`] 做）。
    pub fn copy_cached_blob(
        &self,
        blob: &str,
        consume: &mut dyn FnMut(&mut dyn std::io::Read) -> std::io::Result<()>,
    ) -> std::io::Result<AttachmentCopy> {
        let ctx = &self.inner.ctx;
        let Some(keys) = Secrets::load(&ctx.paths)
            .ok()
            .and_then(|secrets| secrets.keys().ok())
        else {
            return Ok(AttachmentCopy::Unverifiable);
        };
        let row = db::read(ctx.db(), |conn| db::blob_get(conn, blob))
            .ok()
            .flatten();
        let Some(row) = row else {
            return Ok(AttachmentCopy::Unverifiable);
        };
        if row.state == db::BLOB_REMOTE {
            return Ok(AttachmentCopy::Unverifiable);
        }
        let path = match ctx.env.checked_path_typed(&row.rel_path) {
            Ok(path) => path,
            Err(crate::wire::LinkCheckError::Policy) => return Ok(AttachmentCopy::Rejected),
            // 元数据/权限 I/O：交给调用方按「暂时读不了」处理。
            Err(crate::wire::LinkCheckError::Io(error)) => return Err(error),
        };
        let file = match std::fs::File::open(&path) {
            Ok(file) => file,
            // 缓存副本不在：登记失效。
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(AttachmentCopy::Rejected)
            }
            // 权限/共享冲突：暂时读不了。
            Err(e) => return Err(e),
        };
        // 最多读「登记长度 + 允许的误差 + 1」：缓存里的文件被换成超大文件时不会把
        // 调用方的内存/磁盘写爆。
        let cap = row.size.saturating_add(local::SIZE_SLACK).saturating_add(1);
        let mut reader = HashingReader::new(file.take(cap));
        consume(&mut reader)?;
        // 消费方没读到 EOF 就返回的（提前停下）：摘要只覆盖了前缀，不能当成整份内容
        // 核对过——补读一个字节，还有内容就按对不上处理。
        let mut probe = [0u8; 1];
        match reader.read(&mut probe) {
            Ok(0) => {}
            Ok(_) => return Ok(AttachmentCopy::Rejected),
            // 探测读失败（权限/共享冲突）：暂时读不了，交给调用方归 Failed。
            Err(e) => return Err(e),
        }
        let total = reader.total;
        let digest: [u8; 32] = reader
            .finish()
            .as_ref()
            .try_into()
            .expect("SHA-256 是 32 字节");
        if total.abs_diff(row.size) > local::SIZE_SLACK {
            return Ok(AttachmentCopy::Rejected);
        }
        let current = keys.blob_id(&digest);
        if current != blob {
            // 旧版本按明文摘要登记的内联缓存（无密钥时导入会话包留下的）：内容对得上
            // 明文摘要就照常接受。这里**不改登记**——保存要读两遍、发布还可能重试，
            // 提前换掉旧对象名会让后面的读按旧名找不到登记（退回不核对的复制）。
            if crate::ids::hex(&digest) != *blob {
                return Ok(AttachmentCopy::Rejected);
            }
            return Ok(AttachmentCopy::CopiedLegacy { keyed: current });
        }
        Ok(AttachmentCopy::Copied)
    }

    /// 旧版按明文摘要登记的本机副本：内容核对得上时把登记归一成带密钥的对象名
    /// （只改登记与消息引用，不改文件）。调用方已经在同一次读里确认过内容就是这个
    /// 对象；这里再读一遍只为拿摘要，失败就算了（登记归一只是补救）。
    ///
    /// 归一成功时返回新对象名（调用方要按它记落点：消息引用也换成了它）。
    pub fn normalize_cached_blob(&self, blob: &str) -> Option<String> {
        let ctx = &self.inner.ctx;
        let epoch = ctx.space.epoch();
        let keys = Secrets::load(&ctx.paths)
            .ok()
            .and_then(|secrets| secrets.keys().ok())?;
        let row = db::read(ctx.db(), |conn| db::blob_get(conn, blob))
            .ok()
            .flatten()?;
        if row.state == db::BLOB_REMOTE {
            return None;
        }
        let path = ctx.env.checked_path(&row.rel_path).ok()?;
        let file = std::fs::File::open(&path).ok()?;
        let cap = row.size.saturating_add(local::SIZE_SLACK).saturating_add(1);
        let (digest, read) = crate::crypto::sha256_reader(&mut file.take(cap)).ok()?;
        if read > row.size.saturating_add(local::SIZE_SLACK) {
            return None;
        }
        let keyed = keys.blob_id(&digest);
        if keyed == blob || crate::ids::hex(&digest) != blob {
            return None;
        }
        if ctx.space.epoch() != epoch {
            return None;
        }
        crate::attach::normalize_registration(ctx, blob, &keyed, &row.rel_path, read, epoch)
            .ok()
            .map(|_| keyed)
    }

    /// 旧版明文登记的内容已经核对过：把登记归一（如果还没被别的请求归一）并返回界面
    /// 刷新后该用的对象名。`keyed` 是这次核对算出的带密钥对象名——另一个请求抢先
    /// 归一过（旧登记没了）时，只要新登记还在、不是「等待取回」，就用它。
    pub fn settle_legacy_blob(&self, blob: &str, keyed: &str) -> String {
        if let Some(new) = self.normalize_cached_blob(blob) {
            return new;
        }
        // 归一没做成：只有「旧登记已经没了」（说明别的请求归一过、消息引用也换成了
        // 新名）并且新登记在、不是「等待取回」时，才按新名字回执；否则消息引用还是
        // 旧名，落点只能记在旧名下。
        //
        // 两个判据放在**同一条 SQL** 里：两条语句各自取快照的话，另一个进程可以在
        // 中间提交归一（旧登记没了、新登记就绪），回执和消息引用就对不上。
        let (old_gone, new_ready) = db::read(self.inner.ctx.db(), |conn| {
            Ok(conn.query_row(
                "SELECT                    (SELECT COUNT(*) FROM sync_blob WHERE blob_id = ?1),                    (SELECT COUNT(*) FROM sync_blob WHERE blob_id = ?2 AND state != ?3)",
                rusqlite::params![blob, keyed, db::BLOB_REMOTE],
                |row| Ok((row.get::<_, i64>(0)? == 0, row.get::<_, i64>(1)? > 0)),
            )?)
        })
        .unwrap_or((false, false));
        if old_gone && new_ready {
            keyed.to_string()
        } else {
            blob.to_string()
        }
    }

    /// 流式写出本机缓存里 `blob` 副本（边写边核对摘要；不把整份内容载入内存）。
    pub fn stream_cached_blob_to_writer(
        &self,
        blob: &str,
        limit: u64,
        writer: &mut dyn std::io::Write,
    ) -> std::result::Result<(), String> {
        let ctx = &self.inner.ctx;
        let row = db::read(ctx.db(), |conn| db::blob_get(conn, blob))
            .ok()
            .flatten();
        if let Some(row) = &row {
            if row.size > limit {
                return Err("同步附件超过大小上限".to_string());
            }
        }
        let mut written = 0u64;
        let mut too_large = false;
        let outcome = self.copy_cached_blob(blob, &mut |reader| {
            let mut buffer = vec![0u8; 64 * 1024];
            loop {
                let n = reader.read(&mut buffer)?;
                if n == 0 {
                    return Ok(());
                }
                if written.saturating_add(n as u64) > limit {
                    too_large = true;
                    return Err(std::io::Error::other("超过读取上限"));
                }
                writer.write_all(&buffer[..n])?;
                written = written.saturating_add(n as u64);
            }
        });
        if too_large {
            return Err("同步附件超过大小上限".to_string());
        }
        match outcome {
            Ok(AttachmentCopy::Copied) => Ok(()),
            Ok(AttachmentCopy::CopiedLegacy { keyed }) => {
                self.settle_legacy_blob(blob, &keyed);
                Ok(())
            }
            Ok(AttachmentCopy::Rejected) => {
                Err("同步附件内容与登记不一致（可能已被改写或路径不安全）".to_string())
            }
            Ok(AttachmentCopy::Unverifiable) => Err("无法核对同步附件内容，已拒绝读取".to_string()),
            Err(_) => Err("同步附件暂时不可读取".to_string()),
        }
    }

    /// 流式写出工作区同步附件（边写边算 SHA-256 并核对对象 blob；不整读进内存）。
    pub fn stream_attachment_to_writer(
        &self,
        channel: &str,
        chat_id: &str,
        blob: &str,
        rel_path: &str,
        limit: u64,
        writer: &mut dyn std::io::Write,
    ) -> std::result::Result<(), String> {
        let ctx = &self.inner.ctx;
        let Some(keys) = Secrets::load(&ctx.paths)
            .ok()
            .and_then(|secrets| secrets.keys().ok())
        else {
            return Err("无法核对同步附件内容，已拒绝读取".to_string());
        };
        let path = match ctx.env.checked_path_typed(rel_path) {
            Ok(path) => path,
            Err(crate::wire::LinkCheckError::Policy) => {
                return Err("同步附件路径不安全，已拒绝读取".to_string())
            }
            Err(crate::wire::LinkCheckError::Io(_)) => {
                return Err("同步附件暂时不可读取".to_string())
            }
        };
        let row = db::read(ctx.db(), |conn| db::blob_get(conn, blob))
            .ok()
            .flatten();
        let Some(size) = row.map(|row| row.size).or_else(|| {
            local::referenced_attachment(ctx, channel, chat_id, blob).map(|(_, size, _)| size)
        }) else {
            return Err("无法核对同步附件内容，已拒绝读取".to_string());
        };
        if size > limit {
            return Err("同步附件超过大小上限".to_string());
        }
        let file = match std::fs::File::open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err("同步附件已丢失".to_string())
            }
            Err(_) => return Err("同步附件暂时不可读取".to_string()),
        };
        let cap = size
            .saturating_add(local::SIZE_SLACK)
            .saturating_add(1)
            .min(limit.saturating_add(1));
        let mut reader = HashingReader::new(file.take(cap));
        let mut buffer = [0u8; 64 * 1024];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => {
                    if let Err(error) = writer.write_all(&buffer[..n]) {
                        return Err(format!("写入目标文件失败: {error}"));
                    }
                }
                Err(_) => return Err("同步附件暂时不可读取".to_string()),
            }
        }
        let total = reader.total;
        let digest: [u8; 32] = reader
            .finish()
            .as_ref()
            .try_into()
            .expect("SHA-256 是 32 字节");
        if total > limit
            || total.abs_diff(size) > local::SIZE_SLACK
            || keys.blob_id(&digest) != blob
        {
            return Err("同步附件内容与登记不一致（可能已被改写或路径不安全）".to_string());
        }
        Ok(())
    }

    /// 读出本机缓存里 `blob` 副本的字节（与 [`Self::copy_cached_blob`] 同一次读核对）。
    pub fn read_cached_blob_bytes(&self, blob: &str, limit: u64) -> AttachmentBytes {
        // 先按登记长度挡掉读进内存会爆的大文件（预览只处理小图）。
        let ctx = &self.inner.ctx;
        let row = db::read(ctx.db(), |conn| db::blob_get(conn, blob))
            .ok()
            .flatten();
        if let Some(row) = &row {
            if row.size > limit {
                return AttachmentBytes::TooLarge;
            }
        }
        // 登记长度只是「别的设备报来的」：实际读入同样按 `limit` 截住（登记比实际小、
        // 文件又被换大了的时候，不能把内存读爆）。
        let mut bytes: Vec<u8> = Vec::new();
        let mut too_large = false;
        let outcome = match self.copy_cached_blob(blob, &mut |reader| {
            let mut buffer = vec![0u8; 64 * 1024];
            loop {
                let n = reader.read(&mut buffer)?;
                if n == 0 {
                    return Ok(());
                }
                if (bytes.len() as u64).saturating_add(n as u64) > limit {
                    too_large = true;
                    return Err(std::io::Error::other("超过读取上限"));
                }
                bytes.extend_from_slice(&buffer[..n]);
            }
        }) {
            Ok(outcome) => outcome,
            // 超上限被这里截断：按 TooLarge 报（不是「内容对不上」）。
            Err(_) if too_large => return AttachmentBytes::TooLarge,
            // 读缓存副本时的 I/O 失败：暂时读不了，不是内容被改写。
            Err(_) => return AttachmentBytes::Failed,
        };
        match outcome {
            AttachmentCopy::Copied => AttachmentBytes::Bytes(bytes),
            AttachmentCopy::CopiedLegacy { keyed } => {
                // 内容已经核对过：顺手把旧登记归一（失败不影响这次读）。
                self.settle_legacy_blob(blob, &keyed);
                AttachmentBytes::Bytes(bytes)
            }
            AttachmentCopy::Rejected => AttachmentBytes::Rejected,
            AttachmentCopy::Unverifiable => AttachmentBytes::Unverifiable,
        }
    }

    /// 按对象核对一次「要读/要导出的文件」，并给出被核对的那一份的版本针。
    /// 发布顺序：先看路径守卫，再取长度（登记或消息引用），读前后各取一次版本——
    /// 两次不一致说明读的时候文件在变，核的是哪一份说不清，按对不上处理。
    pub fn check_attachment_read(
        &self,
        channel: &str,
        chat_id: &str,
        blob: &str,
        rel_path: &str,
        fresh: bool,
    ) -> AttachmentReadCheck {
        let ctx = &self.inner.ctx;
        let Some(keys) = Secrets::load(&ctx.paths)
            .ok()
            .and_then(|secrets| secrets.keys().ok())
        else {
            return AttachmentReadCheck::Unverifiable;
        };
        let path = match ctx.env.checked_path_typed(rel_path) {
            Ok(path) => path,
            // 路径不安全（链接/越界）：不能当「核不了就放行」。
            Err(crate::wire::LinkCheckError::Policy) => return AttachmentReadCheck::Mismatch,
            // 元数据/权限 I/O：暂时核不了，按老行为放行，别报成「内容被改写」。
            Err(crate::wire::LinkCheckError::Io(_)) => return AttachmentReadCheck::Unverifiable,
        };
        let row = db::read(ctx.db(), |conn| db::blob_get(conn, blob))
            .ok()
            .flatten();
        let Some(size) = row.map(|row| row.size).or_else(|| {
            local::referenced_attachment(ctx, channel, chat_id, blob).map(|(_, size, _)| size)
        }) else {
            return AttachmentReadCheck::Unverifiable;
        };
        // 钉版本用与摘要缓存同一套元数据（长度 + mtime + 变更时间）：Windows 上同长度
        // 覆盖常常不改 mtime，只有变更时间会变。
        let stamp = |path: &std::path::Path| -> Option<String> { local::file_version_pin(path) };
        let before = stamp(&path);
        let matched = if fresh {
            local::same_blob_now_status(&keys, &path, blob, size)
        } else {
            local::same_blob_status(&keys, &path, blob, size)
        };
        if matched == local::BlobMatch::Unknown {
            return AttachmentReadCheck::Unverifiable;
        }
        let after = stamp(&path);
        match after {
            Some(pin) if matched == local::BlobMatch::Yes && before.as_ref() == Some(&pin) => {
                AttachmentReadCheck::Verified { pin }
            }
            None if matched == local::BlobMatch::Yes => AttachmentReadCheck::Unverifiable,
            _ => AttachmentReadCheck::Mismatch,
        }
    }

    /// 按对象核对并读完这份内容（最多 `limit` 字节）：返回的字节和算过的摘要来自同一次
    /// 读，调用方直接编码/导出这份字节，不给「核对之后路径被换掉」留窗口。
    pub fn read_attachment_bytes(
        &self,
        channel: &str,
        chat_id: &str,
        blob: &str,
        rel_path: &str,
        limit: u64,
    ) -> AttachmentBytes {
        let ctx = &self.inner.ctx;
        let Some(keys) = Secrets::load(&ctx.paths)
            .ok()
            .and_then(|secrets| secrets.keys().ok())
        else {
            return AttachmentBytes::Unverifiable;
        };
        let path = match ctx.env.checked_path_typed(rel_path) {
            Ok(path) => path,
            // 链接/特殊文件是路径策略拒绝：落点不可信，收掉「已保存」。
            Err(crate::wire::LinkCheckError::Policy) => return AttachmentBytes::Rejected,
            // 元数据/权限 I/O 失败：暂时核不了，别当内容被改写。
            Err(crate::wire::LinkCheckError::Io(_)) => return AttachmentBytes::Failed,
        };
        let row = db::read(ctx.db(), |conn| db::blob_get(conn, blob))
            .ok()
            .flatten();
        let Some(size) = row.map(|row| row.size).or_else(|| {
            local::referenced_attachment(ctx, channel, chat_id, blob).map(|(_, size, _)| size)
        }) else {
            return AttachmentBytes::Unverifiable;
        };
        if size > limit {
            return AttachmentBytes::TooLarge;
        }
        let file = match std::fs::File::open(&path) {
            Ok(file) => file,
            // 文件不在：落点失效（调用方可以收掉「已保存」）。
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return AttachmentBytes::Rejected,
            // 权限/共享冲突/磁盘错误：暂时读不了，别当内容被改写。
            Err(_) => return AttachmentBytes::Failed,
        };
        // 最多读「登记长度 + 允许的误差 + 1」：路径被换成超大文件时不会把内存读爆。
        let cap = size.saturating_add(local::SIZE_SLACK).saturating_add(1);
        let mut reader = file.take(cap);
        let mut bytes: Vec<u8> = Vec::new();
        let (digest, read) = match crate::crypto::copy_hash(&mut reader, &mut bytes) {
            Ok(outcome) => outcome,
            // 读到一半失败（权限/共享冲突/磁盘错误）：不是内容对不上。
            Err(_) => return AttachmentBytes::Failed,
        };
        if read > limit || read.abs_diff(size) > local::SIZE_SLACK || keys.blob_id(&digest) != blob
        {
            return AttachmentBytes::Rejected;
        }
        AttachmentBytes::Bytes(bytes)
    }

    /// 只看摘要缓存里已有的结论（不读文件）：海报帧这类「顺带核对一下」的入口用，
    /// 不能因为打开一个多视频会话就把每个视频整读一遍。缓存里没有/过期 → `Unverifiable`
    /// （不钉版本，按老行为放行）。
    pub fn check_attachment_read_cached(
        &self,
        channel: &str,
        chat_id: &str,
        blob: &str,
        rel_path: &str,
    ) -> AttachmentReadCheck {
        let ctx = &self.inner.ctx;
        let Some(keys) = Secrets::load(&ctx.paths)
            .ok()
            .and_then(|secrets| secrets.keys().ok())
        else {
            return AttachmentReadCheck::Unverifiable;
        };
        let path = match ctx.env.checked_path_typed(rel_path) {
            Ok(path) => path,
            Err(crate::wire::LinkCheckError::Policy) => return AttachmentReadCheck::Mismatch,
            // 元数据/权限 I/O：暂时核不了，按老行为放行。
            Err(crate::wire::LinkCheckError::Io(_)) => return AttachmentReadCheck::Unverifiable,
        };
        let row = db::read(ctx.db(), |conn| db::blob_get(conn, blob))
            .ok()
            .flatten();
        let Some(size) = row.map(|row| row.size).or_else(|| {
            local::referenced_attachment(ctx, channel, chat_id, blob).map(|(_, size, _)| size)
        }) else {
            return AttachmentReadCheck::Unverifiable;
        };
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            // 文件不在：按对不上/失效处理；其它 I/O：暂时核不了。
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return AttachmentReadCheck::Mismatch
            }
            Err(_) => return AttachmentReadCheck::Unverifiable,
        };
        if meta.len().abs_diff(size) > local::SIZE_SLACK {
            return AttachmentReadCheck::Mismatch;
        }
        let Some(version) = local::version_of(&path, &meta) else {
            return AttachmentReadCheck::Unverifiable;
        };
        let key = path.to_string_lossy().into_owned();
        let Some((digest, at)) = local::cached_digest(&key, &version) else {
            return AttachmentReadCheck::Unverifiable;
        };
        if at.elapsed() >= local::DIGEST_TRUST {
            return AttachmentReadCheck::Unverifiable;
        }
        if keys.blob_id(&digest) != blob {
            return AttachmentReadCheck::Mismatch;
        }
        // 版本针必须出自「缓存里那份摘要对应的版本」这一份元数据，不能重新按路径再
        // stat 一次：两次之间文件被原子替换的话，签出去的就是新版本的针，流式服务拿
        // 它比对打开的新文件正好通过——等于放行了没核对过的那一版。
        match local::pin_of_version(&version) {
            Some(pin) => AttachmentReadCheck::Verified { pin },
            None => AttachmentReadCheck::Unverifiable,
        }
    }

    /// 把核对过的内容写到 `dest_rel`（工作区相对路径）：边读边写边算摘要，写出来的
    /// 字节必须就是 `blob`；写入按上限截断、目标必须新建、目录不允许是链接。写完把
    /// 目录里过期的旧副本清掉。
    pub fn stage_attachment_copy(
        &self,
        channel: &str,
        chat_id: &str,
        blob: &str,
        rel_path: &str,
        cache_root_rel: &str,
        dest_rel: &str,
    ) -> AttachmentStage {
        let ctx = &self.inner.ctx;
        let Some(keys) = Secrets::load(&ctx.paths)
            .ok()
            .and_then(|secrets| secrets.keys().ok())
        else {
            return AttachmentStage::Unverifiable;
        };
        let row = db::read(ctx.db(), |conn| db::blob_get(conn, blob))
            .ok()
            .flatten();
        let Some(size) = row.map(|row| row.size).or_else(|| {
            local::referenced_attachment(ctx, channel, chat_id, blob).map(|(_, size, _)| size)
        }) else {
            return AttachmentStage::Unverifiable;
        };
        let source = match ctx.env.checked_path_typed(rel_path) {
            Ok(source) => source,
            // 链接/特殊文件：路径策略拒绝。
            Err(crate::wire::LinkCheckError::Policy) => return AttachmentStage::Rejected,
            // 元数据/权限 I/O 失败：暂时读不了。
            Err(crate::wire::LinkCheckError::Io(_)) => return AttachmentStage::Failed,
        };
        let dest = ctx.env.resolve(dest_rel);
        let Some(parent) = dest.parent() else {
            return AttachmentStage::Rejected;
        };
        // 目录也不许是链接（不然明文副本会写到别处）。暂存目录的问题（权限/IO）
        // 不是源文件的问题：按暂时失败处理，别让前端撤掉有效的保存记录。
        if ctx.env.check_path_typed(dest_rel, &dest).is_err() {
            return AttachmentStage::Failed;
        }
        if std::fs::create_dir_all(parent).is_err() {
            return AttachmentStage::Failed;
        }
        let input = match std::fs::File::open(&source) {
            Ok(input) => input,
            // 源文件不在：落点失效。
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return AttachmentStage::Rejected,
            // 权限/共享冲突：暂时读不了。
            Err(_) => return AttachmentStage::Failed,
        };
        // 先写私有随机暂存（0600），摘要/对象核对完成后再 hard_link 原子、不覆盖地
        // 发布到最终文件名：未验证字节与半截文件不会出现在共享可见路径，也不放宽
        // 私有源文件的权限。
        let temp = parent.join(format!(
            ".rclaw-sync-{}-{}.tmp",
            std::process::id(),
            crate::ids::random_hex::<8>()
        ));
        let mut open_options = std::fs::OpenOptions::new();
        open_options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            open_options.mode(0o600);
        }
        let mut output = match open_options.open(&temp) {
            Ok(file) => file,
            Err(_) => return AttachmentStage::Failed,
        };
        let temp_identity = rclaw_store::document::file_object_identity_from_handle(&output);
        if temp_identity.is_empty() {
            drop(output);
            return AttachmentStage::Failed;
        }
        let remove_owned_temp = |path: &std::path::Path, identity: &str| {
            if !identity.is_empty() && rclaw_store::document::file_object_identity(path) == identity
            {
                let _ = std::fs::remove_file(path);
            }
        };
        let cap = size.saturating_add(local::SIZE_SLACK).saturating_add(1);
        let mut reader = input.take(cap);
        let result = crate::crypto::copy_hash(&mut reader, &mut output);
        let handle_identity = rclaw_store::document::file_object_identity_from_handle(&output);
        drop(output);
        let (digest, read) = match result {
            Ok(outcome) => outcome,
            Err(_) => {
                // 写到一半失败（磁盘满/权限）：不是内容对不上。
                remove_owned_temp(&temp, &temp_identity);
                return AttachmentStage::Failed;
            }
        };
        if handle_identity != temp_identity {
            return AttachmentStage::Failed;
        }
        if read > size.saturating_add(local::SIZE_SLACK) || keys.blob_id(&digest) != blob {
            remove_owned_temp(&temp, &temp_identity);
            return AttachmentStage::Rejected;
        }
        if rclaw_store::document::file_object_identity(&temp) != temp_identity {
            return AttachmentStage::Failed;
        }
        match std::fs::hard_link(&temp, &dest) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                remove_owned_temp(&temp, &temp_identity);
                return AttachmentStage::Failed;
            }
            Err(_) => {
                remove_owned_temp(&temp, &temp_identity);
                return AttachmentStage::Failed;
            }
        }
        // 发布后重新打开已安装对象核对身份与摘要，绝不把被替换内容当成功。
        let mut installed = match std::fs::File::open(&dest) {
            Ok(file) => file,
            Err(_) => return AttachmentStage::Failed,
        };
        let installed_identity =
            rclaw_store::document::file_object_identity_from_handle(&installed);
        let installed_digest = crate::crypto::sha256_reader(&mut installed).map(|(d, _)| d);
        if installed_identity != temp_identity
            || !matches!(installed_digest, Ok(actual) if actual == digest)
        {
            return AttachmentStage::Rejected;
        }
        drop(installed);
        remove_owned_temp(&temp, &temp_identity);
        // 过期的旧副本按**缓存根**回收（每个请求一个随机子目录，只看自己的目录永远
        // 清不到别人）：一小时前的清掉，最多留 8 份；新写下的这份在 1 小时之内。
        if let Ok(cache_root) = ctx.env.checked_path(cache_root_rel) {
            prune_share_cache(&cache_root, 8);
        }
        // `resolve` 会把本机上拼不得的段按可移植规则改写掉：返回**实际**落点的相对
        // 路径，调用方按它去打开/流式读（按改写前的名字会找不到文件）。
        let staged = if let Ok(rest) = dest.strip_prefix(ctx.env.base()) {
            rest.to_string_lossy().replace('\\', "/")
        } else if let Ok(rest) = dest.strip_prefix(&ctx.env.sync_root) {
            format!("sync/{}", rest.to_string_lossy().replace('\\', "/"))
        } else {
            dest_rel.to_string()
        };
        AttachmentStage::Staged(staged)
    }

    /// 工作区里 `rel_path` 上的文件是不是 `blob` 这个对象（点开前按需核对）。
    /// 没有登记、读不出密钥、路径不安全时返回 `None`：核不了，按老行为打开。
    pub fn attachment_file_matches(
        &self,
        channel: &str,
        chat_id: &str,
        blob: &str,
        rel_path: &str,
        fresh: bool,
    ) -> Option<bool> {
        let ctx = &self.inner.ctx;
        let keys = Secrets::load(&ctx.paths)
            .ok()
            .and_then(|secrets| secrets.keys().ok())?;
        let path = match ctx.env.checked_path(rel_path) {
            Ok(path) => path,
            // 路径不安全（工作区里的链接、越界）：不能当成「核不了就放行」——普通媒体
            // 解析会跟着链接走，那样打开的就是别处的文件。
            Err(_) => return Some(false),
        };
        let row = db::read(ctx.db(), |conn| db::blob_get(conn, blob))
            .ok()
            .flatten();
        // 登记里有长度就用它；登记被回收的（上传失败留下的 `BLOB_GONE` 记录）用消息
        // 引用里记的长度——否则这里返回 None，界面就把「核不了」当成「可以打开」。
        let size = row.map(|row| row.size).or_else(|| {
            local::referenced_attachment(ctx, channel, chat_id, blob).map(|(_, size, _)| size)
        })?;
        // 用户点开的那一下直接读一遍当前内容（不走摘要缓存那 60 秒的窗口）；
        // 预览/播放按缓存结论核对，避免每张图、每个视频都整读一遍。
        Some(if fresh {
            local::same_blob_now(&keys, &path, blob, size)
        } else {
            local::same_blob(&keys, &path, blob, size)
        })
    }

    /// 点「重新下载」：登记被回收过的（很少见）先按消息里的引用补一条「等待取回」，
    /// 再排队取回。补登记只在用户明确点了的时候做——清单查询是只读的，不在读路径上
    /// 写库（换空间的那段窗口里旧对象名不该被写进新空间）。
    pub fn fetch_attachment_at(
        &self,
        channel: &str,
        chat_id: &str,
        blob: &str,
        request: Option<String>,
    ) -> Result<()> {
        let ctx = &self.inner.ctx;
        // 读引用之前记下同步空间的代：读完之后补登记要核对的是**同一代**（换空间之后
        // 旧引用里的对象名不该被写进新空间）。
        let epoch_before = ctx.space.epoch();
        let missing = db::read(ctx.db(), |conn| db::blob_get(conn, blob))
            .map(|row| row.is_none())
            .unwrap_or(false);
        let mut registered = false;
        // 这次「重新下载」的尝试标识：写进 `blob-probe` 标记，失败清理只撤这一次的。
        let mut attempt: Option<String> = None;
        if missing {
            if let Some((path, size, artifact)) =
                local::referenced_attachment(ctx, channel, chat_id, blob)
            {
                let rel_path = if artifact {
                    format!(
                        "{}{}",
                        crate::wire::artifact_rel_dir(channel, chat_id),
                        path
                    )
                } else {
                    crate::wire::landing_path(&path, blob)
                };
                // 补一条临时登记去存储上看一眼。`BLOB_GONE` 记录**不删**：存储上确实
                // 没有的时候（`transfer::finish`）登记会被撤掉、记录留着，文件放回原处
                // 之后别的设备来要还能重新上传。
                let commit = ctx.space.begin();
                if commit.valid() && ctx.space.epoch() == epoch_before {
                    // 只有真的插入了这一行才算「这次补的登记」；标记里带开始时间，
                    // `on_blob_want` 据此区分「刚点的、还在下载」与「陈旧残留」。
                    attempt = db::write(ctx.db(), |tx| {
                        if !commit.valid() {
                            return Ok(None);
                        }
                        if db::blob_get(tx, blob)?.is_some() {
                            return Ok(None);
                        }
                        db::blob_register(tx, blob, &rel_path, size, crate::db::BLOB_REMOTE)?;
                        let token = crate::ids::random_hex::<4>();
                        db::state_put(
                            tx,
                            crate::db::scope::BLOB_PROBE,
                            blob,
                            db::HLC_ZERO,
                            None,
                            Some(&crate::attach::probe_value(
                                &rel_path,
                                &token,
                                crate::attach::now_ms(),
                            )),
                        )?;
                        Ok(Some(token))
                    })?;
                    registered = attempt.is_some();
                }
            }
        }
        // 读引用之后换过空间：这次要的旧对象不属于新空间，别排队去取（刚补的临时登记
        // 也撤掉——旧空间的登记不能留在新空间里）。
        if ctx.space.epoch() != epoch_before {
            if registered {
                drop_remote_registration(ctx, blob, attempt.as_deref());
            }
            return Err(SyncError::other("同步空间刚换过，请重试一次"));
        }
        let queued = self.fetch_attachment(blob, request);
        if queued.is_err() && registered {
            // 没排上队（没连上同步空间、引擎在重连）：撤掉刚补的临时登记，别挡住
            // `BLOB_GONE` 记录「文件放回原处后重新上传」的那条路。
            drop_remote_registration(ctx, blob, attempt.as_deref());
        }
        queued
    }

    /// 用户点了一个还没下载的附件：排到下载队列的最前面。结果经
    /// [`SyncEvent::Attachment`] 通知。
    pub fn fetch_attachment(&self, blob: &str, request: Option<String>) -> Result<()> {
        match self.live(true) {
            Some((_, shared)) if shared.request_fetch(blob.to_string(), true, request) => Ok(()),
            _ => Err(SyncError::other("还没有连上同步空间，取不了这个附件")),
        }
    }

    // 回收站（§7.5）不看同步此刻开没开、在不在同步空间里：退出同步空间之后，里面的东西
    // 照样列得出来、恢复得了。

    /// 回收站里的会话。列之前先把过了保留期的清掉：同步关着、或者已经退出同步空间的时候
    /// 没有引擎线程替它清，用户打开回收站的这一刻就是清理的时机。
    pub fn trash_list(&self) -> Vec<TrashItem> {
        let paths = &self.inner.ctx.paths;
        trash::sweep(paths, self.trash_days());
        trash::list(paths)
    }

    /// 从回收站恢复一个会话：作为新线程回到本机，并发布给其他设备。
    pub fn trash_restore(&self, id: &str) -> Result<Imported> {
        let imported = trash::restore_with(&self.inner.ctx, id, &self.config().scope_set())?;
        self.notify(Trigger::Imported);
        Ok(imported)
    }

    pub fn trash_remove(&self, id: &str) -> Result<()> {
        trash::remove(&self.inner.ctx.paths, id)?;
        self.notify(Trigger::LocalChange);
        Ok(())
    }

    pub fn trash_days(&self) -> u64 {
        let cfg = self.config();
        if cfg.enabled && cfg.scope_set().recycle_bin {
            files::portable::retention(&self.inner.ctx, cfg.trash_days)
        } else {
            cfg.trash_days
        }
    }
    pub fn file_versions(&self) -> Result<Vec<files::portable::Version>> {
        files::portable::versions(&self.inner.ctx)
    }
    pub fn change_file_version(&self, id: &str, restore: bool) -> Result<()> {
        files::portable::change_version(&self.inner.ctx, id, restore)?;
        self.inner.ctx.host.reload(crate::Reload::Documents);
        self.notify(Trigger::LocalChange);
        Ok(())
    }

    /// 回收站里的记忆条目：因为同步而从本机的记忆文件里删掉的那些（别的设备删的，或者
    /// `/clear confirm all` 清空的）。过了保留期的由 [`Self::trash_list`] 清。
    pub fn trash_memory_list(&self) -> Vec<MemoryTrashItem> {
        trash::list_memory(&self.inner.ctx.paths)
    }

    /// 把回收站里的一份记忆条目放回它原来所在的记忆文件。同步开着的话，放回去的条目随后
    /// 作为本机新写的内容发给其他设备。
    pub fn trash_memory_restore(&self, id: &str) -> Result<MemoryRestored> {
        let restored = trash::restore_memory(&self.inner.ctx, id)?;
        let host = &self.inner.ctx.host;
        if restored.restored > 0 {
            host.reload(Reload::Memory);
            self.notify(Trigger::LocalChange);
        }
        // 指着这份副本的提示可能撤掉了。
        host.emit(SyncEvent::Status);
        Ok(restored)
    }

    pub fn trash_memory_remove(&self, id: &str) -> Result<()> {
        trash::remove_memory(&self.inner.ctx.paths, id)?;
        self.inner.ctx.host.emit(SyncEvent::Status);
        Ok(())
    }

    /// 把一台设备标成「已丢失」（它的定时任务可以被强制接管，§8.6），或取消。
    pub fn mark_lost(&self, device: &str, lost: bool) -> Result<()> {
        local::mark_lost(&self.inner.ctx, device, lost)?;
        if let Some((_, shared)) = self.live(false) {
            shared.emit(SyncEvent::Status);
        }
        Ok(())
    }

    pub fn cron_result(
        &self,
        channel: &str,
        chat: &str,
        id: &str,
        name: &str,
        text: &str,
        success: bool,
    ) -> Result<()> {
        let cfg = self.config();
        let scopes = cfg.scope_set();
        if !cfg.enabled || !scopes.cron {
            return Ok(());
        }
        let ctx = &self.inner.ctx;
        let permit = ctx.space.enter();
        if !permit.ok() || !self.in_space()? {
            return Ok(());
        }
        db::write(ctx.db(), |tx| {
            if !sync_db::sync_tables_exist(tx)? {
                return Ok(());
            }
            let settings = local::local_settings(tx, &cfg, self.inner.sessions_supported)?;
            if settings.device.is_empty() {
                return Ok(());
            }
            files::history::cron_result(tx, &settings, (channel, chat), id, name, text, success)
        })?;
        ctx.host.reload(crate::Reload::Cron);
        self.notify(Trigger::LocalChange);
        Ok(())
    }

    pub fn knowledge_overview(&self) -> Result<crate::knowledge::Overview> {
        let ctx = &self.inner.ctx;
        db::read(ctx.db(), |conn| {
            local::local_settings(conn, &self.config(), self.inner.sessions_supported)
        })
        .and_then(|s| crate::knowledge::overview(ctx, &db::Range::of(&s)))
    }

    pub fn request_original(&self, key: &str) -> Result<()> {
        let config = self.config();
        if !config.enabled || !self.in_space()? {
            return Err(SyncError::invalid("未启用多端同步"));
        }
        let ctx = &self.inner.ctx;
        let s = db::read(ctx.db(), |conn| {
            local::local_settings(conn, &config, self.inner.sessions_supported)
        })?;
        crate::knowledge::request(ctx, &db::Range::of(&s), key)?;
        self.notify(Trigger::LocalChange);
        Ok(())
    }

    fn channel_settings(&self) -> Result<Option<publish::Settings>> {
        let cfg = self.config();
        if !cfg.enabled || !cfg.scope_set().channel_data || !self.in_space()? {
            return Ok(None);
        }
        let s = db::read(self.inner.ctx.db(), |conn| {
            local::local_settings(conn, &cfg, self.inner.sessions_supported)
        })?;
        Ok(files::records::enabled(&db::Range::of(&s), "wxbot").then_some(s))
    }
    pub fn channel_history(
        &self,
        offset: u32,
        contacts: bool,
    ) -> Result<Vec<files::channels::Entry>> {
        if self.channel_settings()?.is_none() {
            return Ok(vec![]);
        }
        files::channels::list(&self.inner.ctx, offset, contacts)
    }

    pub fn save_contacts(
        &self,
        bucket: &str,
        rows: Vec<(String, String, String, String)>,
    ) -> Result<()> {
        let permit = self.inner.ctx.space.enter();
        if !permit.ok() {
            return Ok(());
        }
        if let Some(s) = self.channel_settings()? {
            files::channels::contacts(&self.inner.ctx, &s, bucket, rows)?;
            self.notify(Trigger::LocalChange);
        }
        Ok(())
    }

    pub fn message_edits(
        &self,
        chat: &str,
        instance: Option<&str>,
        change: Option<(i64, Option<String>)>,
    ) -> Result<files::edits::Edits> {
        let ctx = &self.inner.ctx;
        let cfg = self.config();
        let permit = ctx.space.enter();
        if !permit.ok() || !cfg.enabled || !cfg.scope_set().sessions || !self.in_space()? {
            return if change.is_none() {
                Ok(Default::default())
            } else {
                Err(SyncError::invalid("会话同步未开启"))
            };
        }
        let exchange = |conn: &rusqlite::Connection, change| {
            let settings = local::local_settings(conn, &cfg, self.inner.sessions_supported)?;
            files::edits::exchange(conn, &settings, chat, instance, change)
        };
        if change.is_none() {
            return db::read(ctx.db(), |conn| exchange(conn, None));
        }
        let edits = db::write(ctx.db(), |tx| exchange(tx, change))?;
        self.notify(Trigger::LocalChange);
        Ok(edits)
    }

    pub fn saved_paths(
        &self,
        chat: &str,
        input: files::preferences::SavedPaths,
    ) -> Result<files::preferences::SavedPaths> {
        let ctx = &self.inner.ctx;
        let cfg = self.config();
        let permit = ctx.space.enter();
        let scopes = cfg.scope_set();
        if !permit.ok()
            || !cfg.enabled
            || !scopes.preferences
            || !scopes.attachments
            || !self.in_space()?
        {
            return Ok(Default::default());
        }
        let s = db::read(ctx.db(), |c| {
            local::local_settings(c, &cfg, self.inner.sessions_supported)
        })?;
        let (mut paths, changed) = files::preferences::exchange_paths(ctx, &s, chat, input)?;
        // 远端只能提供相对路径提示。只有本机的同一内容通过核对，界面才能显示“已保存”。
        paths.retain(|key, path| {
            key.split_once(':').is_some_and(|(blob, _)| {
                self.attachment_file_matches("desktop", chat, blob, path, false) == Some(true)
            })
        });
        if changed {
            self.notify(Trigger::LocalChange);
        }
        Ok(paths)
    }

    pub fn portable_preferences(
        &self,
        input: files::preferences::Prefs,
    ) -> Result<files::preferences::Prefs> {
        let ctx = &self.inner.ctx;
        let cfg = self.config();
        let permit = ctx.space.enter();
        if !cfg.enabled || !cfg.scope_set().preferences || !permit.ok() || !self.in_space()? {
            return Ok(Default::default());
        }
        let settings = db::read(ctx.db(), |conn| {
            local::local_settings(conn, &cfg, self.inner.sessions_supported)
        })?;
        let (changes, published) = files::preferences::exchange(ctx, &settings, input)?;
        if published {
            self.notify(Trigger::LocalChange);
        }
        Ok(changes)
    }

    pub fn change_receipt(&self, key: &str, restore: bool) -> Result<()> {
        let ctx = &self.inner.ctx;
        let cfg = self.config();
        let permit = ctx.space.enter();
        if !permit.ok()
            || !cfg.enabled
            || !cfg.scope_set().cron_results
            || !cfg.scope_set().cron
            || !self.in_space()?
        {
            return Err(SyncError::invalid("定时回执同步未开启"));
        }
        db::write(ctx.db(), |tx| {
            let settings = local::local_settings(tx, &cfg, self.inner.sessions_supported)?;
            files::history::change_receipt(tx, &settings, key, restore)
        })?;
        ctx.host.reload(crate::Reload::Cron);
        self.notify(Trigger::LocalChange);
        Ok(())
    }

    fn workflow_settings(&self) -> Result<crate::publish::Settings> {
        let cfg = self.config();
        let scopes = cfg.scope_set();
        if !cfg.enabled || !scopes.workflows || !scopes.workflow_files || !self.in_space()? {
            return Err(SyncError::invalid("工作流文件同步未开启"));
        }
        db::read(self.inner.ctx.db(), |c| {
            local::local_settings(c, &cfg, self.inner.sessions_supported)
        })
    }

    pub fn received_scripts(&self) -> Result<Vec<String>> {
        let ctx = &self.inner.ctx;
        let permit = ctx.space.enter();
        if !permit.ok() || !self.config().scope_set().workflow_files {
            return Ok(vec![]);
        }
        files::recovery::received(ctx, &self.workflow_settings()?)
    }

    pub fn received_script(
        &self,
        key: &str,
    ) -> Result<(
        String,
        Option<rclaw_store::workflow_copy::Checkpoint>,
        String,
    )> {
        let ctx = &self.inner.ctx;
        let permit = ctx.space.enter();
        if !permit.ok() {
            return Err(SyncError::invalid("同步空间正在切换"));
        }
        let (script, point) = files::recovery::load(ctx, &self.workflow_settings()?, key)?;
        let digest = crate::crypto::sha256_hex(&serde_json::to_vec(&(key, &script, &point))?);
        Ok((script, point, digest))
    }

    pub fn execution_history(
        &self,
        domain: &str,
        offset: u32,
    ) -> Result<Vec<files::history::History>> {
        let config = self.config();
        let scopes = config.scope_set();
        let enabled = match domain {
            "workflow" => scopes.workflows,
            "cron-result" | "cron-archive" => scopes.cron_results && scopes.cron,
            _ => return Err(SyncError::invalid("未知历史类型")),
        };
        if !config.enabled || !enabled {
            return Ok(Vec::new());
        }
        db::read(self.inner.ctx.db(), |conn| {
            if !sync_db::sync_tables_exist(conn)? {
                return Ok(Vec::new());
            }
            files::history::list(conn, domain, offset)
        })
    }

    /// 别的设备上的定时任务（只读镜像，§8.6）。
    pub fn remote_cron(&self) -> Result<Vec<RemoteJob>> {
        local::remote_cron(
            &self.inner.ctx,
            &self.config(),
            self.inner.sessions_supported,
        )
    }

    /// 从别的设备同步来、现在装在本机的技能：`(技能名, 来源设备的展示名)`（§8.4）。界面在
    /// 技能列表里标出来源——依赖 shell 的技能到了手机上不一定能跑，同步不替用户过滤。
    pub fn skill_origins(&self) -> Result<Vec<(String, String)>> {
        local::skill_origins(&self.inner.ctx)
    }

    /// 把一个会话导出成会话包（§6）。不需要开启同步。
    pub fn export_session(&self, channel: &str, chat_id: &str) -> Result<String> {
        self.export_session_checked(channel, chat_id, None)
    }

    /// 在读取会话的同一事务内核对行主键，避免导出同键重建的另一份会话。
    pub fn export_session_checked(
        &self,
        channel: &str,
        chat_id: &str,
        expected_row_id: Option<i64>,
    ) -> Result<String> {
        let text =
            bundle::export_session_checked(&self.inner.ctx.env, channel, chat_id, expected_row_id)?
                .ok_or_else(|| {
                    SyncError::invalid(format!("会话 {channel}/{chat_id} 不存在或已变化，导出中止"))
                })?;
        // 导出给还没发布的行分配了身份：让下一次发布扫描把它们捡起来。
        self.notify(Trigger::LocalChange);
        Ok(text)
    }

    /// 导入一个会话包（§6）。不需要开启同步；开着的话导入的会话随后发布给其他设备。
    pub fn import_session(&self, text: &str, options: &ImportOptions) -> Result<Imported> {
        let imported = bundle::import_session(&self.inner.ctx.env, text, options)?;
        self.notify(Trigger::Imported);
        Ok(imported)
    }
}

/// 用这个配对码加入之前，要不要先向用户要存储的密码：配对码里没带存储设置、配置的存储
/// 又需要密码、而本机没存着。配对码格式不对在这里就报出来。
pub fn join_needs_secret(data_root: &Path, config: &SyncConfig, code: &str) -> Result<bool> {
    if PairingCode::parse(code.trim())?.storage.is_some() {
        return Ok(false);
    }
    let secrets = Secrets::load(&SyncPaths::new(data_root))?;
    Ok(match config.transport.as_str() {
        "webdav" => {
            !config.webdav.username.trim().is_empty() && secrets.storage_secret(config).is_empty()
        }
        "s3" => secrets.storage_secret(config).is_empty(),
        _ => false,
    })
}

/// 没有引擎在跑的时候加入同步空间（CLI 的 `--sync-join`）：核对配对码、把密钥存到本机，
/// 返回加入之后的配置，调用方写回 `rclaw.toml`。`secret` 是用户刚输入的存储密码（见
/// [`join_needs_secret`]）；配对码里带了存储设置时以配对码为准。同一个数据目录上有 RClaw
/// 正在同步时拒绝，让用户到那个进程里去加入。
pub async fn join_space_offline(
    data_root: &Path,
    config: &SyncConfig,
    code: &str,
    secret: Option<&str>,
) -> Result<SyncConfig> {
    let paths = SyncPaths::new(data_root);
    let held = {
        let paths = paths.clone();
        blocking(move || Ok(worker::take_lock(&paths)?)).await?
    };
    let Some(_held) = held else {
        return Err(SyncError::other(
            "这个数据目录上有 RClaw 正在运行并同步：请在运行着的应用里加入同步空间，或者先退出它",
        ));
    };
    let mut secrets = {
        let paths = paths.clone();
        blocking(move || Secrets::load(&paths)).await?
    };
    if let Some(secret) = secret {
        secrets.set_storage_secret(config, secret.to_string())?;
    }
    // 重复执行（上次已经把密钥存下了，但调用方没能把配置写回去）：还是同一个空间就再走
    // 一遍，不算「已经在别的空间里」。
    if secrets.is_paired() {
        let parsed = PairingCode::parse(code.trim())?;
        if parsed.space_id == secrets.space_id && parsed.key == secrets.key {
            secrets.space_id.clear();
            secrets.key.clear();
        }
    }
    let plan = space::join_verify(&paths, config, &secrets, code.trim()).await?;
    let lock_paths = paths.clone();
    let _lock = blocking(move || worker::StorageLock::acquire(&lock_paths)).await?;
    plan.commit(&mut secrets).await
}

#[cfg(test)]
mod tests;
