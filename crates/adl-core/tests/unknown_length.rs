//! 未知长度（chunked / close-delimited）兜底路径的回归：
//! 1. 200 探测不把整份响应体读进内存再重下；
//! 2. 正常下单能取消，且不会留下一个看似完整的半成品文件。

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use adl_core::{download, AdlError, DownloadOptions, NoopHooks};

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

/// 对每个请求都回 200 chunked，每 8 KB 睡 8ms。命中计数用来确认探针与
/// 正式下载确实是两条请求；响应没有 Content-Length，会走未知长度兜底。
fn spawn_chunked_server(hits: Arc<AtomicUsize>) -> u16 {
    let l = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            let hits = hits.clone();
            std::thread::spawn(move || {
                let mut s = s;
                s.set_read_timeout(Some(Duration::from_secs(5))).ok();
                let mut buf = Vec::new();
                let mut tmp = [0u8; 2048];
                loop {
                    match s.read(&mut tmp) {
                        Ok(0) => return,
                        Ok(n) => {
                            buf.extend_from_slice(&tmp[..n]);
                            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                        Err(_) => return,
                    }
                }
                hits.fetch_add(1, Ordering::SeqCst);
                if s.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\n\
                      Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                )
                .is_err()
                {
                    return;
                }
                let chunk = vec![b'x'; 8 * 1024];
                // 足够长：若探针还在读完整个响应 / 取消无效，测试会超时。
                for _ in 0..300 {
                    let head = format!("{:x}\r\n", chunk.len());
                    if s.write_all(head.as_bytes()).is_err()
                        || s.write_all(&chunk).is_err()
                        || s.write_all(b"\r\n").is_err()
                    {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(8));
                }
                let _ = s.write_all(b"0\r\n\r\n");
            });
        }
    });
    port
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_length_cancel_removes_partial_and_probe_does_not_drain_body() {
    let hits = Arc::new(AtomicUsize::new(0));
    let port = spawn_chunked_server(hits.clone());
    let dir = tmpdir("unknown-length-cancel");
    let url = format!("http://127.0.0.1:{port}/chunked.bin");
    let cancel = Arc::new(AtomicBool::new(false));
    let opts = DownloadOptions {
        url,
        dir: dir.clone(),
        out_name: Some("chunked.bin".to_string()),
        cancel: Some(cancel.clone()),
        ..Default::default()
    };

    let flip = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(250)).await;
        flip.store(true, Ordering::SeqCst);
    });
    let started = std::time::Instant::now();
    let res = tokio::time::timeout(
        Duration::from_secs(5),
        download(opts, Arc::new(NoopHooks), None),
    )
    .await
    .expect("取消后必须在超时前收线");
    assert!(
        matches!(res, Err(AdlError::Cancelled)),
        "应返回 Cancelled，实际 {res:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "不能等整段 chunked 流发完才停，实际 {:?}",
        started.elapsed()
    );
    assert!(hits.load(Ordering::SeqCst) >= 2, "应经过探测 + 正式下载两次请求");
    let target = dir.join("chunked.bin");
    assert!(!target.exists(), "取消后应清掉未完成的兜底文件");
    assert!(!adl_core::ControlFile::path_for(&target).exists());
    let _ = std::fs::remove_dir_all(&dir);
}
