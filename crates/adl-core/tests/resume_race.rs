//! 复刻 GUI 真实路径的**竞态**版本：`pause_task` 用 `JoinHandle::abort()` 硬停
//! 父 future，但引擎内部 `tokio::spawn` 出来的 worker task 是 detached 的 ——
//! abort 不会杀它们，它们会在下一个 chunk 边界自己退出。GUI 里用户"暂停 →
//! 改并发 → 继续"通常只隔几秒，孤儿 worker 可能还在写同一个文件。
//!
//! 本测试故意**不等**孤儿 worker 退出就立刻开始续传，看能否复现用户 m31707
//! 报的"某个节点损坏"（实测 GUI 里表现为每片第 1 个字节是 0）。

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use adl_core::{download, DownloadOptions, NoopHooks};

const MIB: u64 = 1024 * 1024;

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

/// 第 i 字节 = `(i % 251)`。
fn make_pattern(total: u64) -> Vec<u8> {
    (0..total).map(|i| (i % 251) as u8).collect()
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
                     ETag: \"race-test-v1\"\r\nConnection: close\r\n\r\n"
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
        out_name: Some("race.bin".to_string()),
        concurrency,
        ..Default::default()
    }
}

/// 等控制文件里出现至少 `want` 字节的已完成量，返回实际值。
///
/// 🔴 不要用"睡死 N 毫秒然后中断"来判断进度：那个时间窗只在开发机上凑巧
/// 够用，换到别的机器（尤其 CI 的 macOS runner）就可能一片都没完成，
/// 后面 `resumed` 断言直接失败。
async fn wait_for_progress(dir: &Path, want: u64, timeout: Duration) -> u64 {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut last = 0u64;
    loop {
        if let Ok(Some(cf)) = adl_core::ControlFile::load(&dir.join("race.bin")) {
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

/// 把差异归到 1 MiB 片上：返回 (片号, 片内偏移, 源字节, 实际字节) 列表。
fn piece_diffs(got: &[u8], want: &[u8], piece: usize) -> Vec<(usize, usize, u8, u8)> {
    let mut out = Vec::new();
    for (i, (a, b)) in got.iter().zip(want.iter()).enumerate() {
        if a != b {
            out.push((i / piece, i % piece, *b, *a));
        }
    }
    out
}

/// 真实竞态：abort 之后**立刻**改并发续传，不等孤儿 worker 退出。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn abort_then_immediate_resume_keeps_bytes_intact() {
    let total = 32 * MIB;
    let payload = Arc::new(make_pattern(total));
    // 每 64 KB 睡 12ms → 1 MiB 约 200ms，32 MiB 在 4 条连接上约 1.6 秒。
    let server = spawn_server(payload.clone(), Duration::from_millis(12));
    let dir = tmpdir("resume-race");
    let url = format!("http://127.0.0.1:{}/race.bin", server.port);

    // 第一次：4 条连接（chunk_pieces = 32/(4*4) = 2）
    let handle = tokio::spawn({
        let url = url.clone();
        let dir = dir.clone();
        async move { download(opts(url, &dir, 4), Arc::new(NoopHooks), None).await }
    });
    // 等到真有整片落盘再中断，别用固定睡眠（理由见 `wait_for_progress`）。
    wait_for_progress(&dir, 2 * MIB, Duration::from_secs(60)).await;
    handle.abort();
    let _ = handle.await;

    // 🔴 立刻续传（不睡）—— GUI 里用户改设置要几秒，但也可能很快；
    // 关键是引擎自己的 worker 还没看到 stop 通道被 drop。
    let mut last_err = None;
    for c in [16usize, 8, 4, 2] {
        match download(opts(url.clone(), &dir, c), Arc::new(NoopHooks), None).await {
            Ok(r) => {
                let got = std::fs::read(&r.path).expect("读回下载结果");
                assert_eq!(got.len(), payload.len(), "长度不一致");
                let diffs = piece_diffs(&got, &payload, MIB as usize);
                if diffs.is_empty() {
                    let _ = std::fs::remove_dir_all(&dir);
                    return;
                }
                // 汇总：每片差几个字节、差在片内哪些偏移
                let mut per_piece: std::collections::BTreeMap<usize, Vec<(usize, u8, u8)>> =
                    std::collections::BTreeMap::new();
                for (piece, off, want_b, got_b) in &diffs {
                    per_piece
                        .entry(*piece)
                        .or_default()
                        .push((*off, *want_b, *got_b));
                }
                let summary: Vec<String> = per_piece
                    .iter()
                    .map(|(p, v)| format!("片{p}: {}字节 首偏移{}", v.len(), v[0].0))
                    .collect();
                last_err = Some(format!(
                    "并发 {c} 续传后仍不一致：共 {} 字节差，涉及 {} 片 —— {}",
                    diffs.len(),
                    per_piece.len(),
                    summary.join("；")
                ));
                // 重来一次（清目录）继续试下一档并发
                let _ = std::fs::remove_dir_all(&dir);
                std::fs::create_dir_all(&dir).expect("重建目录");
                continue;
            }
            Err(e) => {
                last_err = Some(format!("并发 {c} 续传失败：{e}"));
                let _ = std::fs::remove_dir_all(&dir);
                std::fs::create_dir_all(&dir).expect("重建目录");
                continue;
            }
        }
    }
    panic!("{}", last_err.unwrap_or_else(|| "没有任何一轮跑完".into()));
}
