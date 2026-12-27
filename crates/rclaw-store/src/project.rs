//! 侧栏项目分组（docs/projects-sidebar-design.md）。
//!
//! `project` = 用户定义的手动分组（名称 + 置顶 + 手动排序 + 软删），目录绑定仅保留在本机。
//! `project_member` = 会话归属，成员键 `(channel, chat_id)`，
//! `record_id` 是归属提交时捕获的 session 行主键（换代防线）。成员只对已落库
//! 会话存在——项目内新建对话的归属由前端 pending、在会话落库后经
//! [`ProjectStore::set_member`] 提交，占位期不写任何行。
//!
//! 会话删除路径的成员清理不在这里：`session/raw.rs::delete_session_tx`（逐条/
//! 批量/远端删除）与 `SessionStore::clear_all_sessions`（/clear 全清）在同一
//! 事务内直接 `DELETE FROM project_member`，与本模块共用同一张表。

use crate::db::{now_ms, Db};
use crate::{Result, StoreError};
use rusqlite::{params, Connection, OptionalExtension};

/// 项目下的一个成员会话。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectMember {
    pub chat_id: String,
    /// 归属提交时捕获的 session 行主键；与会话列表 join 时必须相等才渲染。
    pub record_id: i64,
}

/// 一个项目（含成员快照）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    pub id: i64,
    pub name: String,
    /// 手动排序：新项目取最小 position - 1（前插），拖拽提交全量顺序。
    pub position: i64,
    pub pinned: bool,
    /// 软删时间戳（unix ms）；`None` = 活跃项目。软删保留成员关系，恢复原样归队。
    pub deleted_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
    /// 项目工作目录（docs/projects-directory-design.md v3 §5）：本机绝对路径；
    /// `None` = 纯分组项目（v2.8.66 行为）。**非法值不降格**——派生侧按
    /// [`DirSource::Unavailable`] fail-closed 处理（codex r2 P1-2）。
    pub dir: Option<String>,
    /// 成员按加入顺序；会话行可能在读取后换代/被删，渲染侧按真实状态回退。
    pub members: Vec<ProjectMember>,
}

/// 单项目归属不变式 / 身份校验失败：会话行与操作者所见不一致。
const SESSION_CHANGED: &str = "会话记录已变化，请刷新列表后再试";

/// 会话的项目目录派生结果（docs/projects-directory-design.md v3 §3.1）。
/// `Ok(None)` = 确实无可生效配置；非法已存值与 DB 错误都走
/// [`DirSource::Unavailable`] fail-closed（**不降格为 None**）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirSource {
    /// 该会话不在任何活跃项目中（无正式归属）：pending 意图的 hint 可生效。
    None,
    /// 成员行 + 项目目录 + 行身份三者齐备（v16 派生）。
    Project(String),
    /// 有正式归属但无可用目录（R4-P1-01 + R5-P1-02）：项目纯分组、或项目已被
    /// 软删（成员行保留）。hint 一律不生效——会话已归属项目 B 时不得再按在途
    /// 旧 hint 落到其它项目 A 的目录；工具基座保持 agent storage。
    MemberWithoutDir,
    /// 有配置但不可用（目录值非法 / DB 查询失败 / 行身份失配）：文件工具
    /// fail-closed，不回落 storage。
    Unavailable(&'static str),
}

/// `project_edit` 的目录三态（codex r2 P2-01）：`Keep` 让改名/成员编辑不动目录；
/// `Set` 校验后写入；`Clear` 对失效目录也允许清除。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum DirEdit {
    #[default]
    Keep,
    Set(String),
    Clear,
}
/// 项目不存在或已软删（写侧 `deleted_at IS NULL` 谓词 0 行命中）。
const PROJECT_GONE: &str = "项目不存在或已删除";

pub struct ProjectStore {
    db: Db,
}

impl ProjectStore {
    /// 共享既有库句柄（与 [`crate::session::SessionStore`] 同一连接，不另开文件）。
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// 全部项目（含成员）。`include_deleted=false` 只返回活跃项目。
    /// 排序 `(position, id)`：恢复软删项目保留原 position，撞号时顺序仍稳定。
    pub fn list(&self, include_deleted: bool) -> Result<Vec<Project>> {
        self.db.read_snapshot(|conn| list_tx(conn, include_deleted))
    }

    /// 项目列表 + 归属版本表，**同一读快照**（R7-P2-01）：两条独立查询之间
    /// 发生移出时，UI 会拿到「旧列表 + 新版本」的组合，把冻结版本配错。
    pub fn list_with_membership_versions(
        &self,
        include_deleted: bool,
    ) -> Result<(Vec<Project>, std::collections::HashMap<String, u64>)> {
        self.db
            .read_snapshot(|conn| Ok((list_tx(conn, include_deleted)?, versions_tx(conn)?)))
    }

    /// 新建项目（名称由调用方 trim；UI 空名回退「新项目」）。前插到列表最前。
    /// `dir` 为可选工作目录（Some 时 store 层校验非空绝对路径——codex r2
    /// P2-02；存在性/禁区校验在命令层）。
    pub fn create(&self, name: &str, dir: Option<&str>) -> Result<Project> {
        // 写入校验与 edit 的 Set 路径同口径（codex r1 P2-01）：非空 + 绝对路径形态。
        let dir = dir.map(validate_dir_value).transpose()?;
        self.db.transaction(|tx| {
            tx.execute(
                "INSERT INTO project(name, position, pinned, dir, created_at, updated_at) \
                 VALUES (?1, (SELECT COALESCE(MIN(position), 0) - 1 FROM project), 0, ?3, ?2, ?2)",
                params![name, now_ms(), dir.as_deref()],
            )?;
            project_by_id(tx, tx.last_insert_rowid())
        })
    }

    /// 编辑（单事务）：`name` 变更 + 成员增删。added/removed 都携带调用方所见
    /// 的 session 行主键——事务内逐条核对（r3 §9-1：任何成员前置条件失败都回滚
    /// 整笔，包括已写成功的改名）。added 还要求会话当前不归属**其它**项目（防
    /// 弹窗打开期间被归组后抢走）；removed 要求当前确实归属本项目（0 行命中 =
    /// 来源已变，拒绝）。项目必须活跃。
    /// 返回提交后的完整快照（R3-P1-04）：项目行 + 有序成员在**同一事务内**读取，
    /// 随提交一起返回——调用方（UI）拿到的回包不会丢成员，也不需要提交后再开
    /// 一次独立读取（那次读失败会被误当成「编辑未生效」）。
    pub fn edit(
        &self,
        id: i64,
        name: Option<&str>,
        added: &[(String, i64)],
        removed: &[(String, i64)],
        dir: DirEdit,
    ) -> Result<Project> {
        self.db.transaction(|tx| {
            require_active_project(tx, id)?;
            match &dir {
                DirEdit::Keep => {}
                DirEdit::Set(path) => {
                    let dir = validate_dir_value(path)?;
                    tx.execute(
                        "UPDATE project SET dir = ?1, updated_at = ?2 \n                         WHERE id = ?3 AND deleted_at IS NULL",
                        params![dir, now_ms(), id],
                    )?;
                }
                DirEdit::Clear => {
                    // Clear 对失效目录也允许（目录被移走后用户仍能清除重配）。
                    tx.execute(
                        "UPDATE project SET dir = NULL, updated_at = ?1 \n                         WHERE id = ?2 AND deleted_at IS NULL",
                        params![now_ms(), id],
                    )?;
                }
            }
            if let Some(name) = name {
                let name = name.trim();
                if name.is_empty() {
                    return Err(StoreError::Other("项目名称不能为空".into()));
                }
                tx.execute(
                    "UPDATE project SET name = ?1, updated_at = ?2 \
                     WHERE id = ?3 AND deleted_at IS NULL",
                    params![name, now_ms(), id],
                )?;
            }
            for (chat_id, record_id) in added {
                insert_member_tx(tx, id, "desktop", chat_id, *record_id, false)?;
            }
            for (chat_id, record_id) in removed {
                // 行身份先核对再删：弹窗打开期间会话同键重建（新行）时拒绝——
                // 否则会把用户已在新归属下的会话误删出本项目。
                let actual: Option<i64> = tx
                    .query_row(
                        "SELECT id FROM session WHERE channel = 'desktop' AND chat_id = ?1",
                        params![chat_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                if actual != Some(*record_id) {
                    return Err(StoreError::Other(SESSION_CHANGED.into()));
                }
                let n = tx.execute(
                    "DELETE FROM project_member \
                     WHERE project_id = ?1 AND channel = 'desktop' AND chat_id = ?2 AND record_id = ?3",
                    params![id, chat_id, record_id],
                )?;
                if n == 0 {
                    // 零行命中：会话已不在本项目（被并发移动/移出），调用方的
                    // 来源快照过期——回滚整笔，让 UI 刷新后重试。
                    return Err(StoreError::Other(SESSION_CHANGED.into()));
                }
                // R5-P1-02：编辑移出 = 归属变更 → 版本自增。
                bump_membership_version_tx(tx, "desktop", chat_id)?;
            }
            let mut project = project_by_id(tx, id)?;
            project.members = project_members_tx(tx, id)?;
            Ok(project)
        })
    }

    /// 置顶 / 取消置顶。项目必须活跃。
    /// 读取单个项目（含软删与成员快照）。不存在 = Err（NoRows）。
    pub fn get(&self, id: i64) -> Result<Project> {
        self.db.read_snapshot(|tx| {
            let mut project = project_by_id(tx, id)?;
            project.members = project_members_tx(tx, id)?;
            Ok(project)
        })
    }

    pub fn pin(&self, id: i64, pinned: bool) -> Result<()> {
        self.db.transaction(|tx| {
            require_active_project(tx, id)?;
            let n = tx.execute(
                "UPDATE project SET pinned = ?1, updated_at = ?2 \
                 WHERE id = ?3 AND deleted_at IS NULL",
                params![pinned, now_ms(), id],
            )?;
            if n == 0 {
                return Err(StoreError::Other(PROJECT_GONE.into()));
            }
            Ok(())
        })
    }

    /// 软删（成员关系保留，恢复原样归队）。幂等。
    pub fn delete(&self, id: i64) -> Result<()> {
        self.db.transaction(|tx| {
            let n = tx.execute(
                "UPDATE project SET deleted_at = ?1, updated_at = ?1 \
                 WHERE id = ?2 AND deleted_at IS NULL",
                params![now_ms(), id],
            )?;
            if n == 0 {
                return Err(StoreError::Other(PROJECT_GONE.into()));
            }
            Ok(())
        })
    }

    /// 恢复软删项目（保留原 position 与 pinned）。
    pub fn restore(&self, id: i64) -> Result<()> {
        self.db.transaction(|tx| {
            let n = tx.execute(
                "UPDATE project SET deleted_at = NULL, updated_at = ?1 \
                 WHERE id = ?2 AND deleted_at IS NOT NULL",
                params![now_ms(), id],
            )?;
            if n == 0 {
                return Err(StoreError::Other("项目不存在（或未被删除）".into()));
            }
            Ok(())
        })
    }

    /// 条件移除（r9-1，弹窗补偿路径）：仅当会话仍归属 `project_id` 且行主键
    /// 匹配时删除。返回是否真的移除了——已移出/已迁移/从未写入都返回 `false`
    ///（调用方视为「移除意图已完成」，不报错）；会话行换代拒绝。这里故意不校验
    /// 项目活跃：软删项目的成员行同样要能被清理。
    pub fn remove_member_from(
        &self,
        project_id: i64,
        channel: &str,
        chat_id: &str,
        expected_record_id: i64,
    ) -> Result<bool> {
        self.db.transaction(|tx| {
            let actual: Option<i64> = tx
                .query_row(
                    "SELECT id FROM session WHERE channel = ?1 AND chat_id = ?2",
                    params![channel, chat_id],
                    |row| row.get(0),
                )
                .optional()?;
            // 会话已被删除（/clear 等成员随会话一并清理）：移除意图已完成，
            // 返回 false 而不是误报补偿失败（r10-P2-2）；查到不同主键（换代）
            // 仍拒绝——那不是同一行。
            if actual.is_none() {
                return Ok(false);
            }
            if actual != Some(expected_record_id) {
                return Err(StoreError::Other(SESSION_CHANGED.into()));
            }
            let n = tx.execute(
                "DELETE FROM project_member \
                 WHERE project_id = ?1 AND channel = ?2 AND chat_id = ?3 AND record_id = ?4",
                params![project_id, channel, chat_id, expected_record_id],
            )?;
            if n > 0 {
                // R5-P1-02：移出 = 归属变更 → 版本自增。
                bump_membership_version_tx(tx, channel, chat_id)?;
            }
            Ok(n > 0)
        })
    }

    /// 拖拽排序：按入参顺序写 `position = idx`（只写活跃项目）。
    /// 会话的项目目录派生（docs/projects-directory-design.md v3 §3.1）：
    /// `project_member JOIN project JOIN session`——行身份（`record_id = session.id`）
    /// 是换代防线（codex r2 P1-01）。非法已存值与 DB 错误都由调用方转
    /// `DirSource::Unavailable`（不降格）。
    /// R4-P1-01：同一读快照两步判定——先查「有目录的活跃归属」；查不到再查
    /// 「任何活跃归属（行身份同口径）」：有 = [`DirSource::MemberWithoutDir`]
    ///（正式归属已存在，hint 一律不生效），无 = [`DirSource::None`]（确实未
    /// 归属，pending 意图的 hint 可生效）。
    pub fn project_dir_source(&self, channel: &str, chat_id: &str) -> Result<DirSource> {
        self.db.read_snapshot(|conn| {
            let dir: Option<String> = match conn.query_row(
                "SELECT p.dir FROM project_member m                  JOIN project p ON p.id = m.project_id                  JOIN session s ON s.channel = m.channel AND s.chat_id = m.chat_id                  WHERE m.channel = ?1 AND m.chat_id = ?2                    AND s.id = m.record_id                    AND p.deleted_at IS NULL AND p.dir IS NOT NULL                  LIMIT 1",
                params![channel, chat_id],
                |row| row.get::<_, String>(0),
            ) {
                Ok(value) => Some(value),
                Err(rusqlite::Error::QueryReturnedNoRows) => None,
                // DB 错误保留 Err 通道：调用方（runtime）把它转 Unavailable，
                // 与 Ok(None)（确实无配置）严格区分（codex r2 P1-2）。
                Err(error) => return Err(StoreError::from(error)),
            };
            if let Some(dir) = dir {
                return Ok(if is_valid_dir_value(&dir) {
                    DirSource::Project(dir)
                } else {
                    // WHERE 已滤 NULL，此处仅为类型完备；防御性按非法值处理。
                    DirSource::Unavailable("项目目录配置非法")
                });
            }
            // R5-P1-02：成员行**不因项目软删而失效**——B 软删后成员行保留，此时
            // 归派应为「已有正式归属（不可用）」而不是「未归属」：否则在途旧
            // hint 会把消息带回 A 的目录。
            let member: i64 = match conn.query_row(
                "SELECT 1 FROM project_member m                  JOIN project p ON p.id = m.project_id                  JOIN session s ON s.channel = m.channel AND s.chat_id = m.chat_id                  WHERE m.channel = ?1 AND m.chat_id = ?2                    AND s.id = m.record_id                  LIMIT 1",
                params![channel, chat_id],
                |row| row.get::<_, i64>(0),
            ) {
                Ok(_) => 1,
                Err(rusqlite::Error::QueryReturnedNoRows) => 0,
                Err(error) => return Err(StoreError::from(error)),
            };
            Ok(if member != 0 {
                DirSource::MemberWithoutDir
            } else {
                DirSource::None
            })
        })
    }

    /// 全部会话的归属版本（R6-P1-01）：UI 在 project_list 时一次取回并缓存，
    /// hint 冻结时随消息携带**冻结时刻**的版本（不是消息执行时刻的现读值）。
    pub fn all_membership_versions(&self) -> Result<std::collections::HashMap<String, u64>> {
        self.db.read_snapshot(versions_tx)
    }

    /// 会话归属版本（R5-P1-02；无记录 = 0）：发送侧随 hint 携带，开轮侧比对
    /// ——不一致 = 消息发出后归属已变更，hint 作废。
    pub fn membership_version(&self, channel: &str, chat_id: &str) -> Result<u64> {
        self.db.read_snapshot(|conn| {
            let key = membership_version_key(channel, chat_id);
            let text: Option<String> = conn
                .query_row("SELECT value FROM kv WHERE key = ?1", params![key], |row| {
                    row.get(0)
                })
                .optional()?;
            // R11-P2-04：缺行 = 从未归属（0）；已有值解析失败返回 Err（调用方
            // workspace_hint_usable 按不可用处理，fail-closed），不得当成 0——
            // 「损坏 = 从未归属」会让冻结于 0 的旧 hint 重新通过版本比对。
            match text {
                None => Ok(0),
                Some(t) => serde_json::from_str::<u64>(&t)
                    .map_err(|_| StoreError::Other("归属版本数据损坏".into())),
            }
        })
    }

    /// 项目是否仍活跃（存在且未软删）。R3-P1-05：hint 消费侧的复核——pending
    /// 归属的目标项目被软删后，在途消息不得再按 hint 落到原目录。
    pub fn project_is_active(&self, id: i64) -> Result<bool> {
        self.db.read_snapshot(|conn| {
            let deleted_at: Option<Option<i64>> = conn
                .query_row(
                    "SELECT deleted_at FROM project WHERE id = ?1",
                    params![id],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(deleted_at == Some(None))
        })
    }

    pub fn reorder(&self, ids: &[i64]) -> Result<()> {
        self.db.transaction(|tx| {
            for (idx, id) in ids.iter().enumerate() {
                tx.execute(
                    "UPDATE project SET position = ?1 WHERE id = ?2 AND deleted_at IS NULL",
                    params![idx as i64, id],
                )?;
            }
            Ok(())
        })
    }

    /// 移动会话归属：`Some(pid)` = 放入项目，`None` = 移出所有项目。
    /// `expected_record_id` 是调用方所见行主键，`expected_source` 是调用方所见
    /// 当前归属（`None` = 未归属；r3 §9-1：拖拽/菜单基于旧快照时，事务内同时
    /// 核对行身份与来源归属，来源已变即拒绝而非误写）。目标项目必须活跃。
    pub fn set_member(
        &self,
        project_id: Option<i64>,
        channel: &str,
        chat_id: &str,
        expected_record_id: i64,
        expected_source: Option<i64>,
    ) -> Result<()> {
        self.db.transaction(|tx| {
            let actual: Option<i64> = tx
                .query_row(
                    "SELECT id FROM session WHERE channel = ?1 AND chat_id = ?2",
                    params![channel, chat_id],
                    |row| row.get(0),
                )
                .optional()?;
            if actual != Some(expected_record_id) {
                return Err(StoreError::Other(SESSION_CHANGED.into()));
            }
            let current: Option<i64> = tx
                .query_row(
                    "SELECT project_id FROM project_member WHERE channel = ?1 AND chat_id = ?2",
                    params![channel, chat_id],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(pid) = project_id {
                // 目标活跃校验在前（r2 P2-2）：拖拽期间目标软删时，同项目幂等
                // 分支也不得静默成功。
                require_active_project(tx, pid)?;
                if current == Some(pid)
                    && (expected_source.is_none() || expected_source == Some(pid))
                {
                    // 已在目标项目：幂等出队（r7-4a/r8-3/r9-P2-1：expected_source
                    // =null 的重复登记——保存窗口内扫描已提交、成员快照未跟上时，
                    // 再提交一次应当成功返回而不是来源误报。仅 None/同目标放行；
                    // expected_source=Some(other) 且 current==Some(pid) 的旧移动
                    // 请求仍走下面的核对拒绝）。
                    return Ok(());
                }
            }
            if current != expected_source {
                return Err(StoreError::Other(SESSION_CHANGED.into()));
            }
            if let Some(pid) = project_id {
                // 来源归属已核对（current == expected_source）：move 语义下
                // 迁出旧项目是本操作的目的，allow_migrate = true。
                insert_member_tx(tx, pid, channel, chat_id, expected_record_id, true)?;
            } else {
                let n = tx.execute(
                    "DELETE FROM project_member WHERE channel = ?1 AND chat_id = ?2",
                    params![channel, chat_id],
                )?;
                // R6-P1-01：明确移出（set_member(null)）也是归属变更——真实删除
                // 时自增版本，在途旧 hint 作废（r5 只接了 remove_member_from/
                // edit 移除，漏了这条真实路径）。
                if n > 0 {
                    bump_membership_version_tx(tx, channel, chat_id)?;
                }
            }
            Ok(())
        })
    }
}

/// 要求项目存在且未软删（编辑/置顶/放入成员的前置条件）。
fn require_active_project(tx: &Connection, id: i64) -> Result<()> {
    let deleted_at: Option<Option<i64>> = tx
        .query_row(
            "SELECT deleted_at FROM project WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .optional()?;
    match deleted_at {
        // 行不存在或已软删都按「项目不存在或已删除」拒绝。
        None | Some(Some(_)) => Err(StoreError::Other(PROJECT_GONE.into())),
        Some(None) => Ok(()),
    }
}

/// 插入成员。`record_id` 在本事务内核对会话行身份（防编辑期间同键重建后把
/// 归属写到新行上）；会话不存在也拒绝——成员只对已落库会话存在。
/// `migrate_from_other = false`（编辑弹窗 added）要求会话当前**不归属其它项目**
/// （r3 §9-1：added 不得抢走弹窗打开期间被归组到别处的会话；已归属本项目 =
/// 幂等跳过）；`true`（set_member 的移动语义）迁出旧项目——来源归属已由调用方
/// 核对过。
fn insert_member_tx(
    tx: &Connection,
    project_id: i64,
    channel: &str,
    chat_id: &str,
    record_id: i64,
    migrate_from_other: bool,
) -> Result<()> {
    let actual: Option<i64> = tx
        .query_row(
            "SELECT id FROM session WHERE channel = ?1 AND chat_id = ?2",
            params![channel, chat_id],
            |row| row.get(0),
        )
        .optional()?;
    if actual != Some(record_id) {
        return Err(StoreError::Other(SESSION_CHANGED.into()));
    }
    let current: Option<i64> = tx
        .query_row(
            "SELECT project_id FROM project_member WHERE channel = ?1 AND chat_id = ?2",
            params![channel, chat_id],
            |row| row.get(0),
        )
        .optional()?;
    if current == Some(project_id) {
        return Ok(());
    }
    if current.is_some() && !migrate_from_other {
        return Err(StoreError::Other(SESSION_CHANGED.into()));
    }
    tx.execute(
        "DELETE FROM project_member WHERE channel = ?1 AND chat_id = ?2",
        params![channel, chat_id],
    )?;
    tx.execute(
        "INSERT INTO project_member(project_id, channel, chat_id, record_id, added_at) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![project_id, channel, chat_id, record_id, now_ms()],
    )?;
    // R5-P1-02：归属真实变更 → 版本自增（在途旧 hint 作废）。
    bump_membership_version_tx(tx, channel, chat_id)?;
    Ok(())
}

/// store 层目录值校验（写入路径）：非空 + 绝对路径。存在性/禁区/符号链接
/// 校验在命令层（docs §5），store 只守「可持久化的形态」。
///
/// R11-P1-02：不改写传入值——首尾含空白视为不可无损表示直接拒绝（trim 会把
/// 用户选定的目录静默扩成父目录/另一个同名目录）。
fn validate_dir_value(path: &str) -> Result<String> {
    if path.trim() != path {
        return Err(StoreError::Other(
            "项目目录路径首尾含空白字符，无法无损绑定".into(),
        ));
    }
    if path.is_empty() {
        return Err(StoreError::Other("项目目录不能为空".into()));
    }
    let candidate = std::path::Path::new(path);
    if !candidate.is_absolute() {
        return Err(StoreError::Other("项目目录必须是绝对路径".into()));
    }
    Ok(path.to_string())
}

/// 读取侧防御：已存值不符合形态（空/相对路径/首尾空白）→ Unavailable 而不是
/// None（codex r2 P1-2：非法已存值不降格；R11-P1-02：带空白的旧值同样不可
/// 安全解析，按不可用处理）。
fn is_valid_dir_value(path: &str) -> bool {
    path.trim() == path && !path.is_empty() && std::path::Path::new(path).is_absolute()
}

fn project_by_id(tx: &Connection, id: i64) -> Result<Project> {
    tx.query_row(
        "SELECT id, name, position, pinned, deleted_at, created_at, updated_at, dir \
         FROM project WHERE id = ?1",
        params![id],
        row_project,
    )
    .map_err(|_| StoreError::Other(PROJECT_GONE.into()))
}

/// 会话归属版本键（R5-P1-02）：归属每次**变更**（加入/迁移/移出）自增，
/// hint 携带发送时刻的版本，开轮时版本不一致即视为旧意图（hint 不生效）。
fn membership_version_key(channel: &str, chat_id: &str) -> String {
    format!("project_membership_version:{channel}:{chat_id}")
}

/// 事务内自增版本（与成员写入同事务，回滚即不生效）。
///
/// R11-P2-04：缺行 = 0 → 1；已有值解析失败或溢出必须报错（事务回滚），不得
/// 按 0 重置——损坏的版本一旦被写成 1，旧 hint（冻结版本 0）会重新通过比对。
pub fn bump_membership_version_tx(tx: &Connection, channel: &str, chat_id: &str) -> Result<()> {
    let key = membership_version_key(channel, chat_id);
    let current: Option<String> = tx
        .query_row("SELECT value FROM kv WHERE key = ?1", params![key], |row| {
            row.get(0)
        })
        .optional()?;
    let next = match current {
        None => 1,
        Some(text) => serde_json::from_str::<u64>(&text)
            .map_err(|_| StoreError::Other("归属版本数据损坏".into()))?
            .checked_add(1)
            .ok_or_else(|| StoreError::Other("归属版本溢出".into()))?,
    };
    tx.execute(
        "INSERT INTO kv(key, value, updated_at) VALUES (?1, ?2, ?3)          ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        params![key, serde_json::to_string(&next)?, now_ms()],
    )?;
    Ok(())
}

/// 项目列表查询体（`list` 与 `list_with_membership_versions` 共用；调用方保证
/// 同一读快照）。
fn list_tx(conn: &Connection, include_deleted: bool) -> Result<Vec<Project>> {
    let mut stmt = conn.prepare(
        "SELECT id, name, position, pinned, deleted_at, created_at, updated_at, dir          FROM project          WHERE (?1 OR deleted_at IS NULL)          ORDER BY position ASC, id ASC",
    )?;
    let mut projects = stmt
        .query_map(params![include_deleted], row_project)?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    // 成员一次取全（按加入顺序），在内存里分桶——项目数量是十的量级。
    let mut stmt = conn.prepare(
        "SELECT project_id, chat_id, record_id FROM project_member          ORDER BY added_at ASC, rowid ASC",
    )?;
    let mut members = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                ProjectMember {
                    chat_id: row.get(1)?,
                    record_id: row.get(2)?,
                },
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    drop(stmt);
    for project in &mut projects {
        let pid = project.id;
        project.members = members
            .iter_mut()
            .filter(|(owner, _)| *owner == pid)
            .map(|(_, member)| {
                std::mem::replace(
                    member,
                    ProjectMember {
                        chat_id: String::new(),
                        record_id: 0,
                    },
                )
            })
            .collect();
    }
    Ok(projects)
}

/// 归属版本表查询体（桌面通道；键 `project_membership_version:desktop:{chat}`）。
fn versions_tx(conn: &Connection) -> Result<std::collections::HashMap<String, u64>> {
    let mut stmt =
        conn.prepare("SELECT key, value FROM kv WHERE key LIKE 'project_membership_version:%'")?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut out = std::collections::HashMap::new();
    let prefix = "project_membership_version:desktop:";
    for (key, value) in rows {
        if let Some(chat) = key.strip_prefix(prefix) {
            if let Ok(version) = serde_json::from_str::<u64>(&value) {
                out.insert(chat.to_string(), version);
            }
        }
    }
    Ok(out)
}

/// 单项目的有序成员（加入顺序，与 [`ProjectStore::list`] 同口径）。
fn project_members_tx(tx: &Connection, project_id: i64) -> Result<Vec<ProjectMember>> {
    let mut stmt = tx.prepare(
        "SELECT chat_id, record_id FROM project_member \
         WHERE project_id = ?1 \
         ORDER BY added_at ASC, rowid ASC",
    )?;
    let members = stmt
        .query_map(params![project_id], |row| {
            Ok(ProjectMember {
                chat_id: row.get(0)?,
                record_id: row.get(1)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(members)
}

fn row_project(row: &rusqlite::Row<'_>) -> std::result::Result<Project, rusqlite::Error> {
    Ok(Project {
        id: row.get(0)?,
        name: row.get(1)?,
        position: row.get(2)?,
        pinned: row.get::<_, i64>(3)? != 0,
        deleted_at: row.get(4)?,
        created_at: row.get(5)?,
        updated_at: row.get(6)?,
        dir: row.get(7)?,
        members: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::SessionStore;
    use rclaw_core::{Message, Role};

    fn setup(dir: &std::path::Path) -> (SessionStore, ProjectStore) {
        let session = SessionStore::new(crate::fs::Layout::new(dir.join("agent")));
        let projects = ProjectStore::new(session.db().clone());
        (session, projects)
    }

    fn add_session(session: &SessionStore, chat_id: &str) -> i64 {
        session
            .append("desktop", chat_id, &Message::plain(Role::User, "hello"))
            .unwrap();
        session
            .session_row_id("desktop", chat_id)
            .unwrap()
            .expect("落库行")
    }

    #[test]
    fn membership_version_bumps_on_every_change() {
        // R5-P1-02：归属每次真实变更（加入/迁移/移出）版本 +1；幂等加入不增。
        let dir = tempfile::tempdir().unwrap();
        let (s, p) = setup(dir.path());
        let row = add_session(&s, "chat-v");
        assert_eq!(p.membership_version("desktop", "chat-v").unwrap(), 0);
        let a = p.create("A", None).unwrap();
        let b = p.create("B", None).unwrap();
        p.set_member(Some(a.id), "desktop", "chat-v", row, None)
            .unwrap();
        assert_eq!(p.membership_version("desktop", "chat-v").unwrap(), 1);
        // 幂等（已是 A 的成员）不再自增。
        p.set_member(Some(a.id), "desktop", "chat-v", row, None)
            .unwrap();
        assert_eq!(p.membership_version("desktop", "chat-v").unwrap(), 1);
        // 迁移 A→B 自增（expected_source = 当前来源 A）。
        p.set_member(Some(b.id), "desktop", "chat-v", row, Some(a.id))
            .unwrap();
        assert_eq!(p.membership_version("desktop", "chat-v").unwrap(), 2);
        // 条件移出自增。
        assert!(p
            .remove_member_from(b.id, "desktop", "chat-v", row)
            .unwrap());
        assert_eq!(p.membership_version("desktop", "chat-v").unwrap(), 3);
        // 零命中移除不增。
        assert!(!p
            .remove_member_from(b.id, "desktop", "chat-v", row)
            .unwrap());
        assert_eq!(p.membership_version("desktop", "chat-v").unwrap(), 3);
        // 明确移出（set_member(None)，真实 IPC 路径）同样自增（R6-P1-01）。
        p.set_member(Some(a.id), "desktop", "chat-v", row, None)
            .unwrap();
        assert_eq!(p.membership_version("desktop", "chat-v").unwrap(), 4);
        p.set_member(None, "desktop", "chat-v", row, Some(a.id))
            .unwrap();
        assert_eq!(p.membership_version("desktop", "chat-v").unwrap(), 5);
        // 已无归属时再移出不增（n=0）。
        p.set_member(None, "desktop", "chat-v", row, None).unwrap();
        assert_eq!(p.membership_version("desktop", "chat-v").unwrap(), 5);
    }

    #[test]
    fn list_with_membership_versions_returns_consistent_pair() {
        // R7-P2-01 / R8 复核：列表与版本表同一快照返回——成员与版本必须同时可见。
        let dir = tempfile::tempdir().unwrap();
        let (s, p) = setup(dir.path());
        let project = p.create("A", None).unwrap();
        let row = add_session(&s, "chat-lv");
        p.set_member(Some(project.id), "desktop", "chat-lv", row, None)
            .unwrap();
        let (list, versions) = p.list_with_membership_versions(false).unwrap();
        let got = list.iter().find(|x| x.id == project.id).unwrap();
        assert_eq!(got.members.len(), 1);
        assert_eq!(versions.get("chat-lv"), Some(&1));
    }

    #[test]
    fn corrupt_membership_version_is_rejected_not_zeroed() {
        // R11-P2-04：损坏的版本 = 数据异常，不是「从未归属」。读取报错、写事务
        // 拒绝（回滚），不得把计数重置为 1 让旧 hint（冻结 0）重新通过。
        let dir = tempfile::tempdir().unwrap();
        let (s, p) = setup(dir.path());
        let row = add_session(&s, "chat-corrupt");
        let a = p.create("A", None).unwrap();
        let b = p.create("B", None).unwrap();
        p.set_member(Some(a.id), "desktop", "chat-corrupt", row, None)
            .unwrap();
        assert_eq!(p.membership_version("desktop", "chat-corrupt").unwrap(), 1);
        s.db()
            .with(|conn| {
                conn.execute(
                    "UPDATE kv SET value = '\"not-a-number\"' \
                     WHERE key = 'project_membership_version:desktop:chat-corrupt'",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        assert!(
            p.membership_version("desktop", "chat-corrupt").is_err(),
            "损坏值必须报错（开轮侧 hint 按不可用 fail-closed）"
        );
        // 写路径同样拒绝，且事务回滚——成员仍在 A、值仍是损坏原文（未被重置）。
        assert!(p
            .set_member(Some(b.id), "desktop", "chat-corrupt", row, Some(a.id))
            .is_err());
        assert!(p.membership_version("desktop", "chat-corrupt").is_err());
        let projects = p.list(false).unwrap();
        let a_rows = projects.iter().find(|project| project.id == a.id).unwrap();
        assert!(
            a_rows
                .members
                .iter()
                .any(|member| member.chat_id == "chat-corrupt"),
            "失败的迁移必须整体回滚（成员仍在 A）"
        );
    }

    #[test]
    fn padded_dir_values_are_rejected_not_trimmed() {
        // R11-P1-02：首尾空白（含 U+3000 全角空格）不可无损表示，写入拒绝；
        // 读取侧旧值按 Unavailable 处理（不 trim 成父目录/另一个同名目录）。
        let dir = tempfile::tempdir().unwrap();
        let (_s, p) = setup(dir.path());
        let base = dir.path().join("proj").to_string_lossy().to_string();
        assert!(p.create("x", Some(&format!("{base}\u{3000}"))).is_err());
        assert!(p.create("x", Some(&format!(" {base}"))).is_err());
        assert!(p.create("x", Some(&format!("{base} "))).is_err());
        assert!(p.create("x", Some(&base)).is_ok());
        assert!(is_valid_dir_value(&base));
        assert!(!is_valid_dir_value(&format!("{base}\u{3000}")));
        assert!(!is_valid_dir_value(&format!(" {base}")));
    }

    #[test]
    fn project_dir_source_covers_lifecycle_states() {
        // codex r2 P3-03：派生五态——有目录/无目录/未归属/stale record/软删项目。
        let dir = tempfile::tempdir().unwrap();
        let (session, p) = setup(dir.path());
        // R3-P3-01：目录值用本机绝对路径（tempdir 拼接）——"C:/..." 在 Unix 的
        // Path 下是相对路径，会被 store 层拒绝。
        let proj_dir = dir.path().join("proj").to_string_lossy().to_string();
        let old_dir = dir.path().join("old").to_string_lossy().to_string();
        let with_dir = p.create("有目录", Some(&proj_dir)).unwrap();
        let without_dir = p.create("纯分组", None).unwrap();
        let removed = p.create("已删", Some(&old_dir)).unwrap();

        // 已归属 + 项目有目录 → Project。
        let row1 = add_session(&session, "chat-1");
        p.set_member(Some(with_dir.id), "desktop", "chat-1", row1, None)
            .unwrap();
        assert!(matches!(
            p.project_dir_source("desktop", "chat-1").unwrap(),
            DirSource::Project(ref path) if *path == proj_dir
        ));

        // 已归属 + 项目无目录 → MemberWithoutDir（R4-P1-01：正式归属已存在，
        // pending hint 一律不生效——即使该 hint 指向的其它项目仍活跃）。
        let row2 = add_session(&session, "chat-2");
        p.set_member(Some(without_dir.id), "desktop", "chat-2", row2, None)
            .unwrap();
        assert!(matches!(
            p.project_dir_source("desktop", "chat-2").unwrap(),
            DirSource::MemberWithoutDir
        ));

        // 未归属 → None。
        let row3 = add_session(&session, "chat-3");
        assert!(matches!(
            p.project_dir_source("desktop", "chat-3").unwrap(),
            DirSource::None
        ));

        // 软删项目的成员行保留 → MemberWithoutDir（R5-P1-02：已有正式归属但
        // 项目不可用，在途旧 hint 不生效；不等于「未归属」）。
        p.set_member(Some(removed.id), "desktop", "chat-3", row3, None)
            .unwrap();
        p.delete(removed.id).unwrap();
        assert!(matches!(
            p.project_dir_source("desktop", "chat-3").unwrap(),
            DirSource::MemberWithoutDir
        ));

        // stale record（换代后旧行主键）→ None（行身份防线）：归属绑定旧行，
        // 旧行删除重建（新 id）后 JOIN 不命中。
        let row4 = add_session(&session, "chat-4");
        p.set_member(Some(with_dir.id), "desktop", "chat-4", row4, None)
            .unwrap();
        session
            .db()
            .with(|conn| {
                conn.execute("DELETE FROM session WHERE id = ?1", [row4])
                    .map_err(crate::StoreError::from)
            })
            .unwrap();
        let _row4_new = add_session(&session, "chat-4");
        assert!(matches!(
            p.project_dir_source("desktop", "chat-4").unwrap(),
            DirSource::None
        ));
    }

    #[test]
    fn create_prepends_and_list_orders_by_position() {
        let dir = tempfile::tempdir().unwrap();
        let (_s, p) = setup(dir.path());
        let a = p.create("甲", None).unwrap();
        let b = p.create("乙", None).unwrap();
        // 新项目前插：乙（后建）排最前。
        let listed = p.list(false).unwrap();
        assert_eq!(
            listed.iter().map(|x| x.id).collect::<Vec<_>>(),
            vec![b.id, a.id]
        );
        assert!(listed.iter().all(|x| x.deleted_at.is_none()));
    }

    #[test]
    fn edit_renames_and_members_in_one_transaction() {
        let dir = tempfile::tempdir().unwrap();
        let (s, p) = setup(dir.path());
        let project = p.create("旧名", None).unwrap();
        let row = add_session(&s, "chat-1");
        // 名称 + 成员一次提交。
        // R3-P1-04：edit 返回提交后的完整快照——成员在**同一事务内**随提交读出，
        // 回包不再丢正式成员（调用方据此合并缓存，不依赖二次读取）。
        let edited = p
            .edit(
                project.id,
                Some("新名"),
                &[("chat-1".into(), row)],
                &[],
                DirEdit::Keep,
            )
            .unwrap();
        assert_eq!(edited.name, "新名");
        assert_eq!(
            edited.members,
            vec![ProjectMember {
                chat_id: "chat-1".into(),
                record_id: row
            }]
        );
        let listed = p.list(false).unwrap();
        assert_eq!(listed[0].name, "新名");
        assert_eq!(
            listed[0].members,
            vec![ProjectMember {
                chat_id: "chat-1".into(),
                record_id: row
            }]
        );
        // get 与 list 同口径带成员（R3-P1-04：单读接口不再是空成员陷阱）。
        assert_eq!(p.get(project.id).unwrap().members.len(), 1);

        // record_id 换代（同键重建）拒绝增删。
        let row2 = add_session(&s, "chat-2");
        let err = p
            .edit(
                project.id,
                None,
                &[("chat-2".into(), row + 100)],
                &[],
                DirEdit::Keep,
            )
            .unwrap_err();
        assert!(err.to_string().contains("已变化"), "{err}");
        let err = p
            .edit(
                project.id,
                None,
                &[],
                &[("chat-2".into(), row + 100)],
                DirEdit::Keep,
            )
            .unwrap_err();
        assert!(err.to_string().contains("已变化"), "{err}");
        // 正确身份的**真实成员**移除成功（先置入再删，成员数真实变化）。
        p.set_member(Some(project.id), "desktop", "chat-2", row2, None)
            .unwrap();
        assert_eq!(p.list(false).unwrap()[0].members.len(), 2);
        p.edit(
            project.id,
            None,
            &[],
            &[("chat-2".into(), row2)],
            DirEdit::Keep,
        )
        .unwrap();
        let listed = p.list(false).unwrap();
        assert_eq!(listed[0].members.len(), 1);
        assert_eq!(listed[0].members[0].chat_id, "chat-1");
    }

    /// r3 §9-1：编辑事务内任一成员前置条件失败 → 整笔回滚（改名不生效、
    /// 已写成功的第一项增员也不留）。removed 用【真实存在但从未入组】的会话，
    /// 让失败落在「删除零行」分支而不是行身份校验（r2 P2-7）。
    #[test]
    fn edit_rolls_back_on_member_precondition_failure() {
        let dir = tempfile::tempdir().unwrap();
        let (s, p) = setup(dir.path());
        let project = p.create("原名", None).unwrap();
        let row = add_session(&s, "chat-1");
        let row_stray = add_session(&s, "chat-2");
        // 改名成功 + 第一项增员成功 + 第二项 removed 零行命中（真实会话但
        // 从未属于本项目）→ 全回滚。
        let err = p
            .edit(
                project.id,
                Some("新名"),
                &[("chat-1".into(), row)],
                &[("chat-2".into(), row_stray)],
                DirEdit::Keep,
            )
            .unwrap_err();
        assert!(err.to_string().contains("已变化"), "{err}");
        let listed = p.list(false).unwrap();
        assert_eq!(listed[0].name, "原名", "改名应被回滚");
        assert!(listed[0].members.is_empty(), "增员应被回滚");
    }

    /// r3 §9-1：added 不得抢走已归属其它项目的会话；removed 对「已移到别处」
    /// 的成员零行命中拒绝。
    #[test]
    fn edit_member_preconditions_reject_stale_source() {
        let dir = tempfile::tempdir().unwrap();
        let (s, p) = setup(dir.path());
        let a = p.create("A", None).unwrap();
        let b = p.create("B", None).unwrap();
        let row = add_session(&s, "chat-1");
        p.set_member(Some(b.id), "desktop", "chat-1", row, None)
            .unwrap();
        // A 的编辑弹窗（打开期间会话被归到 B）想加 chat-1 → 拒绝。
        let err = p
            .edit(a.id, None, &[("chat-1".into(), row)], &[], DirEdit::Keep)
            .unwrap_err();
        assert!(err.to_string().contains("已变化"), "{err}");
        // A 的编辑以为 chat-1 还是自己的成员（陈旧快照）想移除 → 零行命中拒绝。
        let err = p
            .edit(a.id, None, &[], &[("chat-1".into(), row)], DirEdit::Keep)
            .unwrap_err();
        assert!(err.to_string().contains("已变化"), "{err}");
    }

    #[test]
    fn set_member_moves_between_projects_and_validates_identity() {
        let dir = tempfile::tempdir().unwrap();
        let (s, p) = setup(dir.path());
        let a = p.create("A", None).unwrap();
        let b = p.create("B", None).unwrap();
        let row = add_session(&s, "chat-1");
        p.set_member(Some(a.id), "desktop", "chat-1", row, None)
            .unwrap();
        // 列表按 position 排：B（后建，position 更小）在前。
        let listed = p.list(false).unwrap();
        assert_eq!(listed[0].name, "B");
        assert_eq!(listed[0].members.len(), 0, "B 无成员");
        assert_eq!(listed[1].members.len(), 1, "A 有成员");
        // 移到 B：单项目不变式（不再属于 A）；来源预期 = A（陈旧来源被拒）。
        p.set_member(Some(b.id), "desktop", "chat-1", row, Some(a.id))
            .unwrap();
        let listed = p.list(false).unwrap();
        assert_eq!(listed[0].members.len(), 1, "B 持有成员");
        assert_eq!(listed[1].members.len(), 0, "A 已无成员");
        // 来源预期失配（以为还在 A）拒绝。
        let err = p
            .set_member(Some(a.id), "desktop", "chat-1", row, Some(a.id))
            .unwrap_err();
        assert!(err.to_string().contains("已变化"), "{err}");
        // 行主键失配拒绝。
        let err = p
            .set_member(Some(a.id), "desktop", "chat-1", row + 5, Some(b.id))
            .unwrap_err();
        assert!(err.to_string().contains("已变化"), "{err}");
        // 移出全部（来源预期 = 当前 B）。
        p.set_member(None, "desktop", "chat-1", row, Some(b.id))
            .unwrap();
        assert!(p.list(false).unwrap().iter().all(|x| x.members.is_empty()));
    }

    #[test]
    fn set_member_rejects_soft_deleted_project() {
        let dir = tempfile::tempdir().unwrap();
        let (s, p) = setup(dir.path());
        let project = p.create("P", None).unwrap();
        let row = add_session(&s, "chat-1");
        p.delete(project.id).unwrap();
        let err = p
            .set_member(Some(project.id), "desktop", "chat-1", row, None)
            .unwrap_err();
        assert!(err.to_string().contains("已删除"), "{err}");
        let err = p.pin(project.id, true).unwrap_err();
        assert!(err.to_string().contains("已删除"), "{err}");
        let err = p
            .edit(project.id, Some("x"), &[], &[], DirEdit::Keep)
            .unwrap_err();
        assert!(err.to_string().contains("已删除"), "{err}");
    }

    #[test]
    fn soft_delete_keeps_members_and_restore_reassembles() {
        let dir = tempfile::tempdir().unwrap();
        let (s, p) = setup(dir.path());
        let project = p.create("P", None).unwrap();
        let row = add_session(&s, "chat-1");
        p.set_member(Some(project.id), "desktop", "chat-1", row, None)
            .unwrap();
        p.pin(project.id, true).unwrap();
        p.delete(project.id).unwrap();
        // 软删：list(false) 不含；list(true) 含且成员与置顶保留。
        assert!(p.list(false).unwrap().is_empty());
        let all = p.list(true).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(
            all[0].members,
            vec![ProjectMember {
                chat_id: "chat-1".into(),
                record_id: row
            }]
        );
        assert!(all[0].pinned);
        // 恢复：原样归队。
        p.restore(project.id).unwrap();
        let listed = p.list(false).unwrap();
        assert_eq!(listed[0].members.len(), 1);
        assert!(listed[0].pinned);
        // 重复恢复报错。
        assert!(p.restore(project.id).is_err());
    }

    #[test]
    fn reorder_writes_positions_for_active_projects() {
        let dir = tempfile::tempdir().unwrap();
        let (_s, p) = setup(dir.path());
        let a = p.create("甲", None).unwrap();
        let b = p.create("乙", None).unwrap();
        let c = p.create("丙", None).unwrap();
        p.reorder(&[c.id, a.id, b.id]).unwrap();
        let listed = p.list(false).unwrap();
        assert_eq!(
            listed.iter().map(|x| x.id).collect::<Vec<_>>(),
            vec![c.id, a.id, b.id]
        );
        assert_eq!(
            listed.iter().map(|x| x.position).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
    }

    #[test]
    fn deleting_session_clears_membership_in_delete_tx() {
        let dir = tempfile::tempdir().unwrap();
        let (s, p) = setup(dir.path());
        let project = p.create("P", None).unwrap();
        let row = add_session(&s, "chat-1");
        p.set_member(Some(project.id), "desktop", "chat-1", row, None)
            .unwrap();
        // 逐条删除（delete_session_tx 同事务清理成员）。
        s.delete_session("desktop", "chat-1").unwrap();
        assert!(p.list(false).unwrap()[0].members.is_empty());
    }

    /// 条件移除（r9-1）：命中才删；已移出/迁移返回 false 不报错；换代拒绝。
    #[test]
    fn remove_member_from_is_conditional() {
        let dir = tempfile::tempdir().unwrap();
        let (s, p) = setup(dir.path());
        let project = p.create("P", None).unwrap();
        let row = add_session(&s, "chat-1");
        let row2 = add_session(&s, "chat-2");
        p.set_member(Some(project.id), "desktop", "chat-1", row, None)
            .unwrap();
        // 命中：真移除。
        assert!(p
            .remove_member_from(project.id, "desktop", "chat-1", row)
            .unwrap());
        assert!(p.list(false).unwrap()[0].members.is_empty());
        // 已不在本项目：false（调用方视为完成）。
        assert!(!p
            .remove_member_from(project.id, "desktop", "chat-1", row)
            .unwrap());
        // 行主键换代：拒绝。
        let err = p
            .remove_member_from(project.id, "desktop", "chat-2", row2 + 9)
            .unwrap_err();
        assert!(err.to_string().contains("已变化"), "{err}");
    }

    #[test]
    fn clear_all_sessions_clears_membership() {
        let dir = tempfile::tempdir().unwrap();
        let (s, p) = setup(dir.path());
        let project = p.create("P", None).unwrap();
        let row = add_session(&s, "chat-1");
        p.set_member(Some(project.id), "desktop", "chat-1", row, None)
            .unwrap();
        s.clear_all_sessions().unwrap();
        assert!(p.list(false).unwrap()[0].members.is_empty());
    }
}
