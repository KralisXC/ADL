//! 续传前的目标文件校验、坏控制文件容错和摘要持久化回归。

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use adl_core::{
    download, AdlError, ControlFile, DownloadOptions, NoopHooks, SegmentTable,
    DEFAULT_PIECE_LENGTH,
};

const PIECE: u64 = DEFAULT_PIECE_LENGTH;
const TOTAL: u64 = 3 * PIECE;

fn tmpdir(tag: &str) -> PathBuf {
    let mut base = std::env::temp_dir();
    if std::fs::create_dir_all(&base).is_err() {
        base = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-tmp")
            .to_path_buf();
        std::fs::create_dir_all(&base).expect("建不出测试目录");
    }
    let d = base.join(format!("adl-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).expect("建不出测试目录");
    d
}

fn pattern(total: u64) -> Vec<u8> {
    (0..total).map(|i| (i.wrapping_mul(37).wrapping_add(11) & 0xff) as u8).collect()
}

/// 最小 Range 服务端：只够这些测试用，支持 206 / 416。
fn spawn_server(payload: Arc<Vec<u8>>) -> u16 {
    let l = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            let payload = payload.clone();
            std::thread::spawn(move || {
                let mut s = s;
                s.set_read_timeout(Some(Duration::from_secs(10))).ok();
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                loop {
                    match s.read(&mut tmp) {
                        Ok(0) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&tmp[..n]);
                            if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() > 64 * 1024 {
                                break;
                            }
                        }
                        Err(_) => return,
                    }
                }
                let text = String::from_utf8_lossy(&buf).to_string();
                let mut lines = text.split("\r\n");
                let first = lines.next().unwrap_or("");
                if !first.starts_with("GET ") {
                    return;
                }
                let mut start: u64 = 0;
                let mut end: Option<u64> = None;
                for line in lines {
                    let low = line.to_ascii_lowercase();
                    if let Some(v) = low.strip_prefix("range:") {
                        let v = v.trim().strip_prefix("bytes=").unwrap_or(v.trim());
                        let mut it = v.split('-');
                        start = it.next().and_then(|x| x.parse().ok()).unwrap_or(0);
                        end = it.next().and_then(|x| x.parse().ok());
                    }
                }
                let total = payload.len() as u64;
                let last = total.saturating_sub(1);
                let end = end.unwrap_or(last).min(last);
                if start > end || start >= total {
                    let _ = s.write_all(
                        b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    return;
                }
                let len = end - start + 1;
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {len}\r\n\
                     Content-Range: bytes {start}-{end}/{total}\r\n\
                     Accept-Ranges: bytes\r\nContent-Type: application/octet-stream\r\n\
                     ETag: \"validation-v1\"\r\nConnection: close\r\n\r\n"
                );
                if s.write_all(head.as_bytes()).is_err() {
                    return;
                }
                let _ = s.write_all(&payload[start as usize..=end as usize]);
            });
        }
    });
    port
}

fn opts(url: String, dir: &Path, out_name: &str) -> DownloadOptions {
    DownloadOptions {
        url,
        dir: dir.to_path_buf(),
        out_name: Some(out_name.to_string()),
        concurrency: 3,
        ..Default::default()
    }
}

fn stale_control(target: &Path, url: &str, done_pieces: u8) -> ControlFile {
    let bits = vec![done_pieces];
    let table = SegmentTable::from_bitfield(TOTAL, PIECE, &bits);
    let cf = ControlFile::new(url, TOTAL, &table, PIECE);
    cf.save(target).expect("写旧控制文件");
    cf
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_target_invalidates_resume_progress() {
    let payload = Arc::new(pattern(TOTAL));
    let port = spawn_server(payload.clone());
    let dir = tmpdir("resume-missing-target");
    let target = dir.join("movie.bin");
    let url = format!("http://127.0.0.1:{port}/movie.bin");
    // 记着前两片已完成，却根本没有目标文件 —— 旧逻辑会新建零文件并跳过它们。
    stale_control(&target, &url, 0b11);
    assert!(!target.exists());

    let r = download(
        opts(url, &dir, "movie.bin"),
        Arc::new(NoopHooks),
        None,
    )
    .await
    .expect("应当从头下载成功");
    assert_eq!(std::fs::read(&r.path).unwrap(), *payload);
    assert!(!r.resumed, "失效进度不能算续传");
    assert_eq!(r.resumed_from, 0);
    assert!(!ControlFile::path_for(&target).exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn truncated_target_is_not_resumed_as_complete() {
    let payload = Arc::new(pattern(TOTAL));
    let port = spawn_server(payload.clone());
    let dir = tmpdir("resume-truncated-target");
    let target = dir.join("movie.bin");
    let url = format!("http://127.0.0.1:{port}/movie.bin");
    stale_control(&target, &url, 0b11);
    // 目标被截断：长度与 cf.total 不符，Done 位图全部不可信。
    std::fs::write(&target, &payload[..PIECE as usize]).unwrap();

    let r = download(
        opts(url, &dir, "movie.bin"),
        Arc::new(NoopHooks),
        None,
    )
    .await
    .expect("截断文件不应挡住重新下载");
    assert_eq!(std::fs::read(&r.path).unwrap(), *payload);
    assert!(!r.resumed);
    // unique_path 保护了被截断的旧文件，新下载落到 (1)。
    assert_ne!(r.path, target);
    assert!(!ControlFile::path_for(&target).exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn corrupt_unrelated_control_does_not_block_download() {
    let payload = Arc::new(pattern(TOTAL));
    let port = spawn_server(payload.clone());
    let dir = tmpdir("resume-corrupt-unrelated");
    let url = format!("http://127.0.0.1:{port}/fresh.bin");
    std::fs::write(dir.join("broken.bin.adl"), b"{ not valid json").unwrap();

    let r = download(
        opts(url, &dir, "fresh.bin"),
        Arc::new(NoopHooks),
        None,
    )
    .await
    .expect("坏掉的无关控制文件不应阻断新下载");
    assert_eq!(std::fs::read(&r.path).unwrap(), *payload);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_preserves_server_digest_and_rejects_mismatch() {
    let payload = Arc::new(pattern(TOTAL));
    let port = spawn_server(payload.clone());
    let dir = tmpdir("resume-digest");
    let target = dir.join("movie.bin");
    let url = format!("http://127.0.0.1:{port}/movie.bin");
    let mut cf = stale_control(&target, &url, 0b1);
    // 首片真正落盘，其余留零；故意写入一个与内容不符的服务器摘要。
    let mut disk = vec![0u8; TOTAL as usize];
    disk[..PIECE as usize].copy_from_slice(&payload[..PIECE as usize]);
    std::fs::write(&target, disk).unwrap();
    cf.digest_sha256 = Some("00".repeat(32));
    cf.save(&target).unwrap();

    let err = download(
        opts(url, &dir, "movie.bin"),
        Arc::new(NoopHooks),
        None,
    )
    .await
    .expect_err("续传收尾必须仍按控制文件里保存的摘要校验");
    assert!(matches!(err, AdlError::ChecksumMismatch { .. }), "实际错误: {err:?}");
    assert!(!target.exists(), "校验失败应删掉坏文件");
    assert!(!ControlFile::path_for(&target).exists());
    let _ = std::fs::remove_dir_all(&dir);
}
