//! Android 更新包的下载写入。限制接收速度和待落盘数据量，避免大 APK 突发回写。

use std::path::Path;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::sync::{Mutex, MutexGuard};
use tokio::time::Instant;

const WRITE_BYTES: usize = 256 * 1024;
const WRITE_PERIOD: Duration = Duration::from_millis(64); // 每秒略低于 4 MiB
const SYNC_BYTES: u64 = 2 * 1024 * 1024;

/// 离开关于页不会取消后台下载，重新打开页面时仍须保护同一更新目录。
pub(super) fn begin() -> Result<MutexGuard<'static, ()>, String> {
    static ACTIVE: Mutex<()> = Mutex::const_new(());
    ACTIVE
        .try_lock()
        .map_err(|_| "更新包正在下载或校验中".into())
}

pub(super) async fn save(
    mut response: reqwest::Response,
    expected: u64,
    dest: &Path,
    mut progress: impl FnMut(u64, u64),
) -> Result<(), String> {
    let total = if expected == 0 {
        response.content_length().unwrap_or(0)
    } else {
        expected
    };
    if total == 0 || response.content_length().is_some_and(|size| size != total) {
        return Err("更新包大小无效或与发布信息不符".into());
    }
    let (file, temp) = tempfile::Builder::new()
        .prefix("RClaw-update-")
        .suffix(".part")
        .tempfile_in(dest.parent().unwrap())
        .map_err(|e| format!("创建下载文件失败: {e}"))?
        .into_parts();
    let mut file = tokio::fs::File::from_std(file);
    let mut block = Vec::with_capacity(WRITE_BYTES);
    let mut received = 0;
    let mut next_write = Instant::now();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| format!("下载中断: {e}"))?
    {
        let mut data = &chunk[..];
        if data.len() as u64 > total - received {
            return Err("下载数据超过更新包大小".into());
        }
        while !data.is_empty() {
            let n = data.len().min(WRITE_BYTES - block.len());
            block.extend_from_slice(&data[..n]);
            data = &data[n..];
            received += n as u64;
            if block.len() < WRITE_BYTES && received < total {
                continue;
            }
            // 网络或存储变慢后从当前时间重新计时，不能补发积攒的写入额度。
            tokio::time::sleep_until(next_write).await;
            next_write = Instant::now() + WRITE_PERIOD;
            file.write_all(&block)
                .await
                .map_err(|e| format!("写入下载文件失败: {e}"))?;
            block.clear();
            if received % SYNC_BYTES == 0 || received == total {
                // Tokio 的 flush 只等后台 write 完成，sync_data 才等待文件数据落盘。
                file.flush()
                    .await
                    .map_err(|e| format!("刷写下载文件失败: {e}"))?;
                file.sync_data()
                    .await
                    .map_err(|e| format!("保存更新包失败: {e}"))?;
                progress(received, total);
            }
        }
    }
    if received != total {
        return Err(format!("下载不完整：{received}/{total} 字节"));
    }
    drop(file);
    temp.persist(dest)
        .map_err(|e| format!("保存更新包失败: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(body: Vec<u8>) -> reqwest::Response {
        tauri::http::Response::new(body).into()
    }

    fn streamed(body: Vec<u8>) -> reqwest::Response {
        let stream = tokio_util::io::ReaderStream::with_capacity(std::io::Cursor::new(body), 8191);
        tauri::http::Response::new(reqwest::Body::wrap_stream(stream)).into()
    }

    #[tokio::test]
    async fn apk_download_paces_a_burst_and_publishes_only_complete_files() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("update.apk");
        let data: Vec<_> = (0..SYNC_BYTES + 17).map(|i| (i % 251) as u8).collect();
        let total = data.len() as u64;
        let start = tokio::time::Instant::now();
        let mut progress = Vec::new();
        save(response(data.clone()), total, &dest, |received, size| {
            assert!(!dest.exists());
            assert_eq!(size, total);
            progress.push(received);
        })
        .await
        .unwrap();
        assert_eq!(progress, [SYNC_BYTES, total]);
        assert!(start.elapsed() >= WRITE_PERIOD * (SYNC_BYTES as usize / WRITE_BYTES) as u32);
        assert_eq!(std::fs::read(dest).unwrap(), data);
    }

    #[tokio::test]
    async fn apk_download_rejects_incomplete_or_oversized_body() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("update.apk");
        for body in [
            response(vec![1; 7]),
            streamed(vec![1; 7]),
            streamed(vec![1; 9]),
        ] {
            assert!(save(body, 8, &dest, |_, _| {}).await.is_err());
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        }
    }

    #[tokio::test]
    async fn apk_download_coalesces_fragments_and_flushes_the_tail() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("update.apk");
        let data = vec![7; WRITE_BYTES + 3];
        let total = data.len() as u64;
        let mut progress = Vec::new();
        save(streamed(data.clone()), total, &dest, |n, _| {
            progress.push(n)
        })
        .await
        .unwrap();
        assert_eq!(progress, [total]);
        assert_eq!(std::fs::read(dest).unwrap(), data);
    }

    #[test]
    fn apk_download_excludes_a_second_request_until_the_first_finishes() {
        let first = begin().unwrap();
        assert!(begin().is_err());
        drop(first);
        assert!(begin().is_ok());
    }
}
