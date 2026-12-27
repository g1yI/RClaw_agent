use super::*;
use crate::{
    attach::{self, Scratch},
    blocking, codec,
    crypto::{self, Keys},
    offload,
    publish::Settings,
    transport::SyncTransport,
};
use files::records::REGISTER;
use rclaw_gbrain::replica::{self, Change, Item, Store};
use std::{
    collections::{BTreeSet, HashMap},
    path::PathBuf,
    sync::Arc,
};

const BASE: &str = "gbrain-base";
const INLINE: usize = 48 * 1024;
const MAX_GROUP: usize = 128 * 1024 * 1024;
const MAX_TRANSFERS: usize = 20;

fn error(e: impl std::fmt::Display) -> SyncError {
    SyncError::other(e.to_string())
}

struct Transfer<'a> {
    ctx: &'a Ctx,
    transport: &'a dyn SyncTransport,
    keys: &'a Arc<Keys>,
    sent: HashMap<String, Blob>,
    fetched: HashMap<String, Arc<Scratch>>,
}
impl Transfer<'_> {
    // 使用附件的分块认证、长度校验和按空间去重。先完成上传，再发布依赖它的清单。
    async fn send(
        &mut self,
        bytes: Vec<u8>,
        source: Option<PathBuf>,
        expected: Option<&str>,
    ) -> Result<Blob> {
        let keys = self.keys.clone();
        let expected = expected.map(String::from);
        let path = Scratch(attach::tmp_file(self.ctx, "brain-up"));
        let (path, id, size) = blocking(move || {
            if let Some(f) = source {
                std::fs::copy(f, &path.0)?;
            } else {
                std::fs::write(&path.0, bytes)?;
            }
            let (digest, len) = crypto::sha256_reader(&mut std::fs::File::open(&path.0)?)?;
            if expected.is_some_and(|v| v != ids::hex(&digest)) {
                return Err(error("知识原件已变化"));
            }
            Ok((path, keys.blob_id(&digest), len))
        })
        .await?;
        if let Some(blob) = self.sent.get(&id) {
            return Ok(blob.clone());
        }
        let row = db::BlobRow {
            blob_id: id.clone(),
            size,
            rel_path: self
                .ctx
                .env
                .rel_path(&path.0)
                .ok_or_else(|| error("暂存路径异常"))?,
            state: db::BLOB_PENDING,
        };
        if !attach::upload(self.ctx, self.transport, self.keys, &row).await? {
            return Err(error("知识对象上传未完成"));
        }
        let blob = Blob {
            id: id.clone(),
            size,
        };
        self.sent.insert(id, blob.clone());
        Ok(blob)
    }
    async fn get(&mut self, b: &Blob, limit: u64) -> Result<Arc<Scratch>> {
        if b.size > limit {
            return Err(error("知识对象超过接收上限"));
        }
        if let Some(file) = self.fetched.get(&b.id) {
            return Ok(file.clone());
        }
        let path = codec::blob_path(&b.id);
        let sealed = Scratch(attach::tmp_file(self.ctx, "brain-in"));
        let plain = Arc::new(Scratch(attach::tmp_file(self.ctx, "brain-out")));
        self.transport
            .get_file(&path, &sealed.0, crypto::sealed_blob_len(b.size))
            .await?;
        let keys = self.keys.clone();
        let want = b.clone();
        let file = blocking(move || {
            let mut out = std::io::BufWriter::new(std::fs::File::create(&plain.0)?);
            keys.open_blob(
                &path,
                &mut std::io::BufReader::new(std::fs::File::open(&sealed.0)?),
                &mut out,
            )?;
            std::io::Write::flush(&mut out)?;
            drop(out);
            if attach::hash_file_len(&keys, &plain.0) != Some((want.id, want.size)) {
                return Err(SyncError::corrupt("知识对象校验失败"));
            }
            Ok(plain)
        })
        .await?;
        self.fetched.insert(b.id.clone(), file.clone());
        Ok(file)
    }

    async fn incoming(&mut self, kind: &str, m: &Manifest) -> Result<Option<Item>> {
        let item: Item = if let Some(blob) = &m.payload {
            let path = self.get(blob, MAX_GROUP as u64).await?;
            let hash = m.hash.clone();
            blocking(move || {
                let bytes = crypto::inflate(&std::fs::read(&path.0)?, MAX_GROUP)?;
                if crypto::sha256_hex(&bytes) != hash {
                    return Err(error("解析结果摘要不符"));
                }
                Ok(serde_json::from_slice(&bytes)?)
            })
            .await?
        } else if let Some(value) = &m.inline {
            let mut value = value.clone();
            value.sort_all_objects();
            if crypto::sha256_hex(&serde_json::to_vec(&value)?) != m.hash {
                return Err(error("知识记录摘要不符"));
            }
            serde_json::from_value(value)?
        } else {
            return Ok(None);
        };
        if item.library != m.library || item.deleted() != m.deleted {
            return Err(error("知识记录范围或状态不一致"));
        }
        if let Some(blob) = &m.file {
            let digest = item.digest(kind).ok_or_else(|| error("原件缺少内容摘要"))?;
            if self.keys.blob_id(&ids::unhex(digest).unwrap()) != blob.id {
                return Err(error("原件身份不符"));
            }
        }
        Ok(Some(item))
    }
}

#[derive(Default)]
struct Ledger {
    remote: BTreeMap<String, (String, Manifest)>,
    base: BTreeMap<String, db::StateRow>,
    wants: BTreeMap<String, db::StateRow>,
}
fn ledger(ctx: &Ctx) -> Result<Ledger> {
    db::read(ctx.db(), |conn| {
        let mut book = Ledger {
            base: db::state_scan(conn, BASE, "")?.into_iter().collect(),
            wants: db::state_scan(conn, FETCH, "")?.into_iter().collect(),
            ..Ledger::default()
        };
        for row in files::rows(conn, REGISTER, PREFIX)? {
            if let Op::RecordSet { key, value, .. } = row.op {
                book.remote
                    .insert(key, (row.hlc, serde_json::from_value(value)?));
            }
        }
        Ok(book)
    })
}

fn title(item: &Item, kind: &str) -> String {
    if let Some(row) = item.first(kind) {
        for field in ["name", "original_name", "filename", "title"] {
            if let Some(name) = row[field].as_str() {
                return name
                    .rsplit(['\\', '/'])
                    .next()
                    .unwrap_or_default()
                    .chars()
                    .take(400)
                    .collect();
            }
        }
    }
    String::new()
}

fn data(item: Option<&Item>) -> Result<Vec<u8>> {
    // 唯一序列化顺序，兼容 serde_json 打开 preserve_order 与未打开的两种构建。
    let mut value = serde_json::to_value(item)?;
    value.sort_all_objects();
    Ok(serde_json::to_vec(&value)?)
}

pub(crate) async fn reconcile(
    ctx: &Ctx,
    transport: &dyn SyncTransport,
    keys: &Arc<Keys>,
    s: &Settings,
) -> Result<bool> {
    let commit = ctx.space.begin();
    let result = match store(ctx) {
        Some(store) => run(ctx, transport, keys, s, store, &commit).await,
        None => Err(error("请先启用内嵌 gbrain 并重启应用")),
    };
    if !commit.valid() {
        return Err(error("同步空间已切换"));
    }
    db::write(ctx.db(), |tx| match &result {
        Ok((_, 0)) => db::state_del(tx, INFO, "error"),
        Ok((_, n)) => db::state_put(
            tx,
            INFO,
            "error",
            db::HLC_ZERO,
            None,
            Some(&format!(
                "还有 {n} 项等待关联数据或文件，请检查原件及单件大小上限，下一轮重试"
            )),
        ),
        Err(e) => db::state_put(tx, INFO, "error", db::HLC_ZERO, None, Some(&e.to_string())),
    })?;
    result.map(|r| r.0)
}

async fn run(
    ctx: &Ctx,
    transport: &dyn SyncTransport,
    keys: &Arc<Keys>,
    s: &Settings,
    store: Arc<Store>,
    commit: &crate::Commit,
) -> Result<(bool, usize)> {
    let mut transfer = Transfer {
        ctx,
        transport,
        keys,
        sent: HashMap::new(),
        fetched: HashMap::new(),
    };
    let range = db::Range::of(s);
    let Some((snapshot, book, hashes, stamp)) = ({
        let parts = s.gbrain_parts.clone();
        let libs = s.gbrain_libraries.clone();
        let store = store.clone();
        let settings = serde_json::to_vec(&(&s.device, &parts, &libs, s.attachment_max))?;
        offload(ctx, move |ctx| {
            let stamp = db::read(ctx.db(), |conn| {
                let mut stamp = settings;
                let mut stmt = conn.prepare("SELECT key,hlc FROM sync_state WHERE scope=?1 AND key>='gbrain/' AND key<'gbrain0' ORDER BY key")?;
                let mut rows = stmt.query([REGISTER])?;
                while let Some(row) = rows.next()? {
                    serde_json::to_writer(&mut stamp, &(row.get::<_, String>(0)?, row.get::<_, String>(1)?))?;
                }
                serde_json::to_writer(&mut stamp, &db::state_keys(conn, FETCH, "")?)?;
                Ok(crypto::sha256_hex(&stamp))
            })?;
            if store.unchanged(&stamp) {
                return Ok(None);
            }
            let mut snapshot = store.snapshot(&parts, &libs).map_err(error)?;
            let checkpoint = snapshot.checkpoint().map_err(error)?;
            db::write(ctx.db(), |tx| {
                let expected = db::state_get(tx, INFO, "checkpoint")?.and_then(|r| r.value);
                if expected != checkpoint || (expected.is_none() && tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM sync_state WHERE scope=?1)",[BASE],|r|r.get::<_,bool>(0))?) {
                    // 新挂载的库仅从空间重新建立基线。旧库里存在的对象不能据此推断为本机删除。
                    tx.execute("DELETE FROM sync_state WHERE scope IN (?1,?2,?3)",[BASE, LOCAL, FETCH])?;
                }
                Ok(())
            })?;
            let book = ledger(ctx)?;
            let mut hashes = BTreeMap::new();
            for (key, item) in &mut snapshot.items {
                // 同一受管原件可被多个库引用。子集设备不能因为主库不可见而反复改写归属。
                if key.starts_with("source_artifacts/") {
                    if let Some((_, m)) = book.remote.get(key) {
                        if m.shared_with.contains(&item.library) {
                            item.library.clone_from(&m.library);
                        }
                    }
                }
                hashes.insert(key.clone(), crypto::sha256_hex(&data(Some(item))?));
            }
            Ok(Some((snapshot, book, hashes, stamp)))
        })
        .await?
    }) else {
        return Ok((false, 0));
    };
    let all: BTreeSet<_> = book
        .remote
        .keys()
        .chain(book.base.keys())
        .chain(snapshot.items.keys())
        .cloned()
        .collect();
    let mut incoming = Vec::new();
    let mut outgoing = Vec::new();
    let mut installed = Vec::new();
    let mut present = Vec::new();
    let mut missing = Vec::new();
    let mut acknowledged = Vec::new();
    let mut waiting = 0usize;
    let mut more = false;
    let empty = crypto::sha256_hex(b"null");
    let allow_deletions = range.gbrain_parts.iter().any(|p| p == "deletions");
    for key in all {
        if !commit.valid() {
            return Err(error("同步空间已切换"));
        }
        if snapshot.hidden(&key) || !store.compatible(&key) {
            continue;
        }
        let Some((kind, _)) = key.split_once('/') else {
            continue;
        };
        if replica::order(&key) == usize::MAX {
            continue;
        }
        let local = snapshot.items.get(&key);
        let current = hashes.get(&key).unwrap_or(&empty);
        let base = book.base.get(&key);
        let previous = base.and_then(|r| r.hash.as_deref()).unwrap_or("");
        let remote = book.remote.get(&key);
        let changed = current != previous && (base.is_some() || local.is_some());
        let mut upload_file = false;
        let mut take = false;
        if let Some((hlc, m)) = remote {
            if !allowed(&range, &key, m) {
                continue;
            }
            let add_library = local.is_some_and(|i| {
                i.shared_with
                    .iter()
                    .any(|l| l != &m.library && !m.shared_with.contains(l))
            });
            upload_file = m.file.is_none()
                && !m.deleted
                && current == &m.hash
                && local.is_some_and(|item| item.digest(kind).is_some() && item.file.is_some());
            if upload_file
                && local
                    .and_then(|i| i.file.as_ref())
                    .is_some_and(|p| p.metadata().is_ok_and(|x| x.len() > s.attachment_max))
            {
                upload_file = false;
                waiting += 1;
            }
            if base.is_none_or(|b| b.hlc < *hlc) {
                if current == &m.hash {
                    acknowledged.push(key.clone());
                } else {
                    if transfer.fetched.len() >= MAX_TRANSFERS && m.payload.is_some() {
                        more = true;
                        continue;
                    }
                    let item = match transfer.incoming(kind, m).await {
                        Ok(item) => item,
                        Err(e) => {
                            tracing::warn!("知识对象暂时无法读取: {e}");
                            waiting += 1;
                            continue;
                        }
                    };
                    if !allow_deletions
                        && local.is_some_and(|old| {
                            item.as_ref().is_none_or(|new| new.removes_rows_from(old))
                        })
                    {
                        continue;
                    }
                    let seen = base.is_some_and(|b| {
                        let author = b.hlc.rsplit('-').next().unwrap_or_default();
                        m.seen.get(author).is_some_and(|last| last >= &b.hlc)
                    });
                    let conflict = local.is_some() && (changed || (!seen && m.parent != previous));
                    if conflict && !matches!(kind, "page_vectors" | "vectors") {
                        let bytes = data(local)?;
                        let name = format!("{kind}-{}.json", current);
                        offload(ctx, move |ctx| {
                            files::keep_copy(ctx, "gbrain", &name, &bytes);
                            Ok(())
                        })
                        .await?;
                    }
                    incoming.push(Change {
                        key: key.clone(),
                        item,
                        conflict,
                    });
                    take = true;
                }
            }
            upload_file |= add_library && !take;
            if !upload_file && (take || !changed || current == &m.hash) {
                if let Some(file) = &m.file {
                    let here = local.and_then(|i| i.file.as_ref()).is_some()
                        && local
                            .and_then(|i| i.digest(kind))
                            .and_then(ids::unhex)
                            .is_some_and(|d| keys.blob_id(&d) == file.id);
                    if here {
                        present.push((key.clone(), file.id.clone()));
                    } else if !m.deleted {
                        missing.push(key.clone());
                        let requested = book
                            .wants
                            .values()
                            .any(|r| r.value.as_ref() == Some(&file.id));
                        if requested || range.gbrain_parts.iter().any(|p| p == "download") {
                            if transfer.fetched.len() >= MAX_TRANSFERS {
                                more = true;
                                continue;
                            }
                            if let Some(digest) = incoming
                                .last()
                                .filter(|c| c.key == key)
                                .and_then(|c| c.item.as_ref())
                                .or(local)
                                .and_then(|i| i.digest(kind))
                            {
                                match transfer.get(file, s.attachment_max).await {
                                    Ok(path) => installed.push((
                                        key.clone(),
                                        path,
                                        digest.to_string(),
                                        file.id.clone(),
                                    )),
                                    Err(e) => {
                                        tracing::warn!("知识原件取回失败: {e}");
                                        waiting += 1;
                                    }
                                }
                            }
                        }
                    }
                }
                continue;
            }
        }
        if !changed && !upload_file {
            continue;
        }
        let library = local
            .map(|i| i.library.clone())
            .or_else(|| base.and_then(|b| b.value.clone()))
            .unwrap_or_default();
        let mut shared_with = local.map(|i| i.shared_with.clone()).unwrap_or_default();
        if let Some((_, m)) = remote {
            shared_with.extend(m.shared_with.iter().cloned());
            shared_with.sort();
            shared_with.dedup();
        }
        let needs_page = local
            .and_then(|i| i.first("artifact_projections"))
            .is_some_and(|r| r["projection_type"] != "kb_document")
            || local
                .and_then(|i| i.first("artifact_events"))
                .is_some_and(|r| {
                    r["event_type"]
                        .as_str()
                        .is_some_and(|s| s.starts_with("promotion_"))
                });
        let needs_node = local.and_then(|i| i.first(kind)).is_some_and(|r| {
            !r["kb_node_id"].is_null()
                || (kind == "kb_search_feedback" && !r["node_id"].is_null())
                || r["evidence_json"]
                    .as_str()
                    .is_some_and(|json| json.contains("\"kb_node_id\""))
        });
        let mut seen = BTreeMap::new();
        if let Some((hlc, parent)) = remote {
            seen.clone_from(&parent.seen);
            if let Some(author) = hlc.rsplit('-').next().filter(|id| ids::is_device_id(id)) {
                seen.insert(author.to_owned(), hlc.clone());
            }
        }
        let mut m = Manifest {
            library,
            seen,
            shared_with,
            needs_page,
            needs_node,
            label: local.map_or_else(String::new, |i| title(i, kind)),
            hash: current.clone(),
            parent: previous.into(),
            deleted: local.is_none_or(Item::deleted),
            inline: None,
            payload: None,
            file: None,
        };
        if !allowed(&range, &key, &m) {
            continue;
        }
        if !allow_deletions && changed {
            if let (Some(item), Some((_, prior))) = (local, remote) {
                if transfer.fetched.len() >= MAX_TRANSFERS && prior.payload.is_some() {
                    more = true;
                    continue;
                }
                if transfer
                    .incoming(kind, prior)
                    .await?
                    .is_some_and(|old| item.removes_rows_from(&old))
                {
                    continue;
                }
            }
        }
        if transfer.sent.len() >= MAX_TRANSFERS {
            more = true;
            continue;
        }
        if let Some(item) = local {
            let bytes = data(Some(item))?;
            if bytes.len() > MAX_GROUP {
                waiting += 1;
                continue;
            }
            if bytes.len() > INLINE {
                let deflated = blocking(move || Ok(crypto::deflate(&bytes))).await?;
                m.payload = Some(transfer.send(deflated, None, None).await?);
            } else {
                m.inline = Some(serde_json::from_slice(&bytes)?);
            }
            if let Some(digest) = item.digest(kind) {
                let id = keys.blob_id(&ids::unhex(digest).unwrap());
                m.file = remote
                    .and_then(|(_, m)| m.file.as_ref())
                    .filter(|b| b.id == id)
                    .cloned();
                if let Some(path) = &item.file {
                    if m.file.is_none() {
                        if path.metadata()?.len() > s.attachment_max {
                            waiting += 1;
                        } else {
                            match transfer
                                .send(vec![], Some(path.clone()), Some(digest))
                                .await
                            {
                                Ok(blob) => m.file = Some(blob),
                                Err(e) => {
                                    tracing::warn!("知识原件暂时无法上传: {e}");
                                    waiting += 1;
                                }
                            }
                        }
                    }
                    if m.file.is_some() {
                        present.push((key.clone(), id));
                    }
                }
            }
        }
        outgoing.push((key, m));
    }
    let idle = incoming.is_empty()
        && outgoing.is_empty()
        && installed.is_empty()
        && acknowledged.is_empty()
        && !more
        && waiting == 0;
    let checkpoint = ids::random_hex::<16>();
    let advance = !outgoing.is_empty() || !incoming.is_empty() || !acknowledged.is_empty();
    let next = checkpoint.clone();
    let token = commit.token();
    let done = blocking(move || {
        if idle {
            snapshot.remember(stamp);
            return Ok(Default::default());
        }
        if !token.valid() {
            return Err(error("同步空间已切换"));
        }
        // 先更新知识库。若此后崩溃，两份标记不同，下次按新库处理。
        snapshot
            .apply_with_checkpoint(incoming, advance.then_some(next.as_str()))
            .map_err(error)
    })
    .await?;
    waiting += done.deferred.len();
    for key in &done.conflicts {
        if key.starts_with("pages/") {
            crate::status::notice(
                &ctx.paths,
                "brain-conflict",
                key,
                "知识库脑页出现并发修改",
                "已在 sync-conflicts/ 下保存本机脑页副本。",
            );
        }
    }
    let mut changed = !outgoing.is_empty() || !done.keys.is_empty();
    acknowledged.extend(done.keys);
    for (key, path, digest, id) in installed {
        if done.deferred.contains(&key) {
            continue;
        }
        let token = commit.token();
        let store = store.clone();
        let k = key.clone();
        let installed = blocking(move || {
            if !token.valid() {
                return Err(error("同步空间已切换"));
            }
            store.install(&k, &path.0, &digest).map_err(error)
        })
        .await;
        if let Err(error) = installed {
            tracing::warn!("知识原件暂未安装: {error}");
            waiting += 1;
            continue;
        }
        present.push((key, id));
        changed = true;
    }
    db::write(ctx.db(), |tx| {
        if !commit.valid() {
            return Err(error("同步空间已切换"));
        }
        if !super::store(ctx).is_some_and(|active| Arc::ptr_eq(&active, &store)) {
            return Err(error("内嵌知识库已切换，下一轮重新对比"));
        }
        if advance {
            db::state_put(
                tx,
                INFO,
                "checkpoint",
                db::HLC_ZERO,
                None,
                Some(&checkpoint),
            )?;
        }
        for id in transfer.sent.keys() {
            db::state_put(tx, OWNED, id, db::HLC_ZERO, None, None)?;
        }
        for key in missing {
            db::state_del(tx, LOCAL, &key)?;
        }
        for (key, id) in present {
            db::state_put(tx, LOCAL, &key, db::HLC_ZERO, None, Some(&id))?;
            db::state_del(tx, FETCH, &key)?;
        }
        for key in acknowledged {
            let (hlc, m) = &book.remote[&key];
            db::state_put(tx, BASE, &key, hlc, Some(&m.hash), Some(&m.library))?;
            files::mark(tx, REGISTER, &format!("{PREFIX}{key}"), hlc, files::HANDLED)?;
        }
        for (key, m) in outgoing {
            let value = serde_json::to_value(&m)?;
            validate(&key, &value)?;
            let path = format!("{PREFIX}{key}");
            files::publish(
                tx,
                s,
                REGISTER,
                &path,
                &Op::RecordSet {
                    seen: vec![],
                    domain: "gbrain".into(),
                    key: key.clone(),
                    value,
                },
            )?;
            let row =
                db::state_get(tx, REGISTER, &path)?.ok_or_else(|| error("知识记录登记失败"))?;
            db::state_put(tx, BASE, &key, &row.hlc, Some(&m.hash), Some(&m.library))?;
        }
        Ok(())
    })?;
    Ok((changed || more, waiting))
}
