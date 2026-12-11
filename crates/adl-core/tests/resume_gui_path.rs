//! 复刻 GUI 里"暂停 → 改并发 → 继续"的**完整参数**：
//!
//! * 64 MiB 文件（PieceTable 64 片 × 1 MiB），
//! * 第一次 `concurrency = 4`（`chunk_pieces = 64/(4*4) = 4`），跑到约 50 MiB 时
//!   用 `JoinHandle::abort()` 硬停（和 `queue_fn::pause_task` 一样），
//! * 立刻用 `concurrency = 16`（`chunk_pieces = 64/(16*4) = 1`）续传。
//!
//! 两种载荷都跑：`random`（每字节都不同，任何空洞都看得见）与 `sparse`
//! （每个 1 MiB 只有首字节非零 —— 用户当时用的 `test64m.bin` 就是这种，
//! 它会让"整片没写"和"只少首字节"在字节层面无法区分，所以两种都要测）。

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use adl_core::{download, DownloadOptions, NoopHooks};

const MIB: u64 = 1024 * 1024;
const TOTAL: u64 = 64 * MIB;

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

/// 每字节都不同：`(i * 31 + 7) % 251`。
fn random_pattern(total: u64) -> Vec<u8> {
    (0..total).map(|i| ((i * 31 + 7) % 251) as u8).collect()
}

/// 每个 1 MiB 只有首字节非零 —— 用户那个 `test64m.bin` 的形状。
fn sparse_pattern(total: u64) -> Vec<u8> {
    let mut v = vec![0u8; total as usize];
    let mut off = 0usize;
    while off < v.len() {
        v[off] = ((off / MIB as usize) as u8).wrapping_add(0x2E);
        off += MIB as usize;
    }
    v
}

struct SlowServer {
    port: u16,
}

fn spawn_server(payload: Arc<Vec<u8>>, delay: Duration) -> SlowServer {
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
                let _first = lines.next().unwrap_or("");
                let mut start: u64 = 0;
                let mut end: Option<u64> = None;
                for line in lines {
                    let low = line.to_ascii_lowercase();
                    if let Some(v) = low.strip_prefix("range:") {
                        let v = v.trim();
                        let v = v.strip_prefix("bytes=").unwrap_or(v);
                        let mut it = v.split('-');
                        start = it.next().and_then(|x| x.parse().ok()).unwrap_or(0);
                        end = it.next().and_then(|x| {
                            if x.is_empty() {
                                None
                            } else {
                                x.parse::<u64>().ok()
                            }
                        });
                    }
                }
                let total = payload.len() as u64;
                let last = total.saturating_sub(1);
                let end = end.unwrap_or(last).min(last);
                if start > end {
                    let _ = s.write_all(b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    return;
                }
                let len = end - start + 1;
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {len}\r\n\
                     Content-Range: bytes {start}-{end}/{total}\r\n\
                     Accept-Ranges: bytes\r\nContent-Type: application/octet-stream\r\n\
                     ETag: \"gui-path-v1\"\r\nConnection: close\r\n\r\n"
                );
                if s.write_all(head.as_bytes()).is_err() {
                    return;
                }
                let mut off = start as usize;
                let mut left = len;
                while left > 0 {
                    let want = (left as usize).min(64 * 1024).min(payload.len() - off);
                    if want == 0 {
                        break;
                    }
                    if s.write_all(&payload[off..off + want]).is_err() {
                        return;
                    }
                    off += want;
                    left -= want as u64;
                    std::thread::sleep(delay);
                }
            });
        }
    });
    SlowServer { port }
}

fn opts(url: String, dir: &Path, concurrency: usize) -> DownloadOptions {
    DownloadOptions {
        url,
        dir: dir.to_path_buf(),
        out_name: Some("gui.bin".to_string()),
        concurrency,
        ..Default::default()
    }
}

/// 等控制文件里的完成量涨到 `want` 以上，返回实际值。
///
/// 🔴 别用"睡死 N 毫秒"代替进度判断。这个测试原本睡 2400 ms 指望下到
/// ~50 MiB，在开发机上刚好、在 CI 的 macOS runner 上就可能差一截 ——
/// 位图恢复后 `resumed` 之类的前置断言会莫名其妙地红。
async fn wait_for_progress(dir: &Path, want: u64, timeout: Duration) -> u64 {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut last = 0u64;
    loop {
        if let Ok(Some(cf)) = adl_core::ControlFile::load(&dir.join("gui.bin")) {
            if let Ok(t) = cf.resume_table(cf.total, cf.piece_length) {
                last = t.completed();
                if last >= want {
                    return last;
                }
            }
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("等了 {timeout:?}，完成量还只有 {last} 字节（想要 {want}）");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// 返回"坏片"列表（片号, 片内首差异偏移, 差异字节数）。
fn bad_pieces(got: &[u8], want: &[u8]) -> Vec<(usize, usize, usize)> {    let mut out = Vec::new();
    for p in 0..want.len().div_ceil(MIB as usize) {
        let s = p * MIB as usize;
        let e = (s + MIB as usize).min(want.len());
        let g = &got[s..e];
        let w = &want[s..e];
        if g != w {
            let mut n = 0usize;
            let mut first = 0usize;
            let mut seen = false;
            for i in 0..w.len() {
                if g[i] != w[i] {
                    n += 1;
                    if !seen {
                        first = i;
                        seen = true;
                    }
                }
            }
            out.push((p, first, n));
        }
    }
    out
}

async fn run_case(tag: &str, payload: Vec<u8>) {
    let payload = Arc::new(payload);
    // 每 64 KB 睡 12ms → 1 MiB 约 192ms；64 MiB 在 4 连接上约 3 秒。
    let server = spawn_server(payload.clone(), Duration::from_millis(12));
    let dir = tmpdir(tag);
    let url = format!("http://127.0.0.1:{}/gui.bin", server.port);

    let handle = tokio::spawn({
        let url = url.clone();
        let dir = dir.clone();
        async move { download(opts(url, &dir, 4), Arc::new(NoopHooks), None).await }
    });
    // 让它跑到 ~40 MiB 再打断（64 MiB 全程约 3 秒）。用轮询而不是睡死，
    // 慢机器多等一会儿、快机器立刻走（理由见 `wait_for_progress`）。
    // 🔴 目标别贴到总量：真下完了引擎会删掉控制文件，轮询就再也看不到进度。
    wait_for_progress(&dir, 40 * MIB, Duration::from_secs(120)).await;
    handle.abort();
    let _ = handle.await;

    let cf_path = dir.join("gui.bin");
    let paused_bitfield = match adl_core::ControlFile::load(&cf_path) {
        Ok(Some(c)) => Some(c.bitfield),
        _ => None,
    };
    eprintln!("[{tag}] 暂停时位图 = {paused_bitfield:?}");

    // 🔴 不睡，立刻续传（GUI 里用户改完设置点继续可能只隔几百毫秒）。
    let r = download(opts(url.clone(), &dir, 16), Arc::new(NoopHooks), None)
        .await
        .expect("续传失败");
    let got = std::fs::read(&r.path).expect("读回结果");
    assert_eq!(got.len(), payload.len(), "[{tag}] 长度不一致");

    let bad = bad_pieces(&got, &payload);
    if bad.is_empty() {
        eprintln!("[{tag}] OK：逐字节一致");
    } else {
        panic!(
            "[{tag}] 有 {} 片不一致：{:?}",
            bad.len(),
            bad
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn gui_path_random_payload() {
    run_case("gui-path-random", random_pattern(TOTAL)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn gui_path_sparse_payload() {
    run_case("gui-path-sparse", sparse_pattern(TOTAL)).await;
}
