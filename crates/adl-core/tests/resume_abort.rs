//! 「暂停 → 改并发数 → 继续」不能把文件弄坏（用户 m31707 / m31709）。
//!
//! 这个测试复刻 GUI 的真实路径，而不是只测分片几何：
//!
//! 1. 起一个**慢速** HTTP 服务器（每 64 KB 睡一会儿，否则 loopback 上
//!    24 MiB 一秒就完了，来不及中断）；
//! 2. 用 `concurrency = 8` 起下载，中途 `JoinHandle::abort()` ——
//!    这就是 `crates/adl-gui/src/queue_fn.rs::pause_task` 干的事
//!    （它 `h.abort()`，绕过引擎的 stop 协议，所以这条路径必须被钉住）；
//! 3. 换 `concurrency = 2` 再续传同一份文件（用户改「线程数」）；
//! 4. **逐字节**比对落盘结果与服务器上的原始内容。
//!
//! 曾经的 bug：初始分片表用等字节切段，段边界不对齐 1 MiB piece；存盘时
//! `to_bitfield` 把段尾那一片里没下载的字节也标成 Done，续传跳过，
//! 于是文件里留下预分配时的零字节 —— 用户看到的就是"某个节点损坏"。
//! 修复见 `SegmentTable::split_pieces` 与收紧后的 `to_bitfield`。

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use adl_core::{download, DownloadOptions, NoopHooks};

const MIB: u64 = 1024 * 1024;

/// 测试目录：先试系统临时目录，不可写就退回仓库里的 `target/test-tmp`
/// （本机 `%TEMP%` 对 Rust 进程是拒绝访问，`Os { code: 5 }`）。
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

/// 内容可自证的测试数据：第 i 字节 = `(i % 251)`，这样"哪一段坏了"一眼可见。
fn make_pattern(total: u64) -> Vec<u8> {
    (0..total).map(|i| (i % 251) as u8).collect()
}

/// 一个支持 Range、写盘前带延迟的极简 HTTP 服务器。
struct SlowServer {
    port: u16,
}

impl SlowServer {
    fn url(&self, name: &str) -> String {
        format!("http://127.0.0.1:{}/{name}", self.port)
    }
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
                     ETag: \"abort-test-v1\"\r\nConnection: close\r\n\r\n"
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
        out_name: Some("pattern.bin".to_string()),
        concurrency,
        ..Default::default()
    }
}

/// 等控制文件里出现至少 `want` 字节的已完成量，返回实际值。
///
/// 🔴 别再用"睡死 500 ms 然后中断"来判断进度。这个时间窗在 Windows 的
/// loopback 上刚好够跑完一片（1 MiB ÷ 3.2 MB/s ≈ 320 ms），换到 macOS 的
/// CI runner 上就差那么一点点：一片都没完成就中断，控制文件里
/// `done = 0`，于是 `assert!(done_bytes > 0)` 和 `assert!(r.resumed)` 双双
/// 失败 —— v0.3.6 的两轮 macOS 构建就是这么红的（第一轮卡在单测，第二轮
/// 卡在这两条集成测试）。
///
/// 改成"轮询到真有进度为止"，测试就和机器快慢无关了：慢机器多等一会儿，
/// 快机器立刻通过，测的还是同一件事（暂停时位图是否诚实）。
async fn wait_for_progress(dir: &Path, want: u64, timeout: Duration) -> u64 {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut last = 0u64;
    loop {
        if let Ok(Some(cf)) = adl_core::ControlFile::load(&dir.join("pattern.bin")) {
            if let Ok(t) = cf.resume_table(cf.total, cf.piece_length) {
                last = t.completed();
                if last >= want {
                    return last;
                }
            }
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("等了 {timeout:?}，控制文件里的完成量还只有 {last} 字节（想要 {want}）");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// 真实路径：中途 abort（等价「暂停」）→ 改并发数 → 继续 → 逐字节比对。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn abort_then_resume_with_other_concurrency_keeps_bytes_intact() {
    let total = 24 * MIB + 7777;
    let payload = Arc::new(make_pattern(total));
    // 每 64 KB 睡 20 ms → 1 MiB 约 320 ms，24 MiB 在 8 条连接上约 1 秒多，
    // 留出足够窗口中途打断。
    let server = spawn_server(payload.clone(), Duration::from_millis(20));
    let dir = tmpdir("resume-abort");
    let url = server.url("pattern.bin");

    // ── 第一次：8 条连接，等到真有整片落盘后硬中断（= pause_task 的 h.abort()）──
    let handle = tokio::spawn({
        let url = url.clone();
        let dir = dir.clone();
        async move { download(opts(url, &dir, 8), Arc::new(NoopHooks), None).await }
    });
    // 至少两片：一片就够 `done > 0`，但两片能顺带验证"多个完成段"的续传。
    wait_for_progress(&dir, 2 * MIB, Duration::from_secs(60)).await;
    handle.abort();
    // abort 之后 worker 是 detached 的：它们会在下一个 chunk 边界看到
    // stop 通道被 drop 而退出。给它们一点时间，避免与本测试的第二阶段
    // 抢同一个文件（真实 GUI 里用户改设置也要几秒，天然拉开）。
    let _ = handle.await;
    tokio::time::sleep(Duration::from_millis(300)).await;

    let ctl = dir.join("pattern.bin.adl");
    assert!(ctl.is_file(), "第一阶段应该已经落下控制文件：{ctl:?}");
    let partial = std::fs::metadata(dir.join("pattern.bin"))
        .map(|m| m.len())
        .unwrap_or(0);
    assert_eq!(partial, total, "trunc 预分配应该已把文件撑到全长");

    // ── 第二次：改成 2 条连接再续传（用户说的「修改线程数」）──
    let r = download(opts(url, &dir, 2), Arc::new(NoopHooks), None)
        .await
        .expect("续传应该成功");
    assert!(r.resumed, "第二次必须走续传，否则这个测试没测到东西");

    let got = std::fs::read(&r.path).expect("读回下载结果");
    assert_eq!(got.len(), payload.len(), "长度不一致");
    if got != *payload {
        // 报出第一处不一致的位置，方便定位是哪一段的空洞。
        let first = got
            .iter()
            .zip(payload.iter())
            .position(|(a, b)| a != b)
            .unwrap_or(0);
        let zeros = got.iter().filter(|b| **b == 0).count();
        panic!(
            "文件内容不一致：第一处差异在 {first}（应 {:?}，实 {:?}），零字节 {} 个 —— \
             大概率是某片被误标成已完成、续传时跳过了",
            payload[first], got[first], zeros
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// 用户点「暂停」（新版：置 `cancel`，引擎自己收线存盘）→ 改并发数 → 继续。
///
/// 与下面那条 abort 版本的区别：abort 是**绕过**引擎 stop 协议的粗暴中断
/// （老 GUI 的做法，保留这条测试是为了保证即使有人再那样干也不坏文件）；
/// 这条走的是现在 `queue_fn::pause_task` 的真实路径 —— 引擎先给所有线路发
/// 停止信号、等它们退到 chunk 边界、把位图落盘，然后返回 `Cancelled`。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_then_resume_with_other_concurrency_keeps_bytes_intact() {
    let total = 24 * MIB + 7777;
    let payload = Arc::new(make_pattern(total));
    let server = spawn_server(payload.clone(), Duration::from_millis(20));
    let dir = tmpdir("resume-cancel");
    let url = server.url("pattern.bin");

    let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag2 = flag.clone();
    let handle = tokio::spawn({
        let url = url.clone();
        let dir = dir.clone();
        async move {
            let mut o = opts(url, &dir, 8);
            o.cancel = Some(flag2);
            download(o, Arc::new(NoopHooks), None).await
        }
    });
    // 等到真有整片落盘再喊停 —— 别用固定睡眠，理由见 `wait_for_progress`。
    wait_for_progress(&dir, 2 * MIB, Duration::from_secs(60)).await;
    flag.store(true, std::sync::atomic::Ordering::SeqCst);

    let paused = handle.await.expect("下载任务不该 panic");
    assert!(
        matches!(paused, Err(adl_core::AdlError::Cancelled)),
        "置 cancel 之后引擎必须返回 Cancelled（实际：{paused:?}）"
    );

    // 引擎返回时已经把位图存进控制文件了 —— 不需要再等 worker。
    let ctl = adl_core::ControlFile::load(&dir.join("pattern.bin"))
        .expect("读控制文件")
        .expect("暂停之后控制文件必须存在");
    let table = ctl.resume_table(ctl.total, ctl.piece_length).expect("位图");
    let done_bytes = table.completed();
    assert!(done_bytes > 0, "500 ms 至少应该下完几片");
    assert!(done_bytes < total, "还没下完就被暂停了，不该是全量");

    // 换 2 条连接续传（用户说的「修改线程数」）。
    let r = download(opts(url, &dir, 2), Arc::new(NoopHooks), None)
        .await
        .expect("续传应该成功");
    assert!(r.resumed, "第二次必须走续传");
    assert_eq!(r.resumed_from, done_bytes, "续传起点应等于暂停时的进度");

    let got = std::fs::read(&r.path).expect("读回下载结果");
    assert_eq!(got.len(), payload.len(), "长度不一致");
    if got != *payload {
        let first = got
            .iter()
            .zip(payload.iter())
            .position(|(a, b)| a != b)
            .unwrap_or(0);
        panic!(
            "文件内容不一致：第一处差异在 {first}（应 {:?}，实 {:?}）",
            payload[first], got[first]
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// 只中断、不续传：控制文件里不能出现"谎报完成"的位图。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn abort_leaves_control_file_honest() {
    let total = 24 * MIB;
    let payload = Arc::new(make_pattern(total));
    let server = spawn_server(payload.clone(), Duration::from_millis(20));
    let dir = tmpdir("resume-honest");
    let url = server.url("pattern.bin");

    let handle = tokio::spawn({
        let url = url.clone();
        let dir = dir.clone();
        async move { download(opts(url, &dir, 8), Arc::new(NoopHooks), None).await }
    });
    // 等到真有整片落盘再中断：引擎只在「有新片完成」或「距上次存盘 2 秒」
    // 时才写控制文件，太早中断会连控制文件都还没有，这个测试就什么也没测到。
    // （以前这里是睡死 600 ms，在慢机器上正好卡在这个边界上。）
    wait_for_progress(&dir, MIB, Duration::from_secs(60)).await;
    handle.abort();
    let _ = handle.await;
    tokio::time::sleep(Duration::from_millis(300)).await;

    let listing: Vec<String> = std::fs::read_dir(&dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| format!("{:?}", e.file_name()))
                .collect()
        })
        .unwrap_or_default();
    // 注意 `ControlFile::load` 收的是**目标文件**路径，它自己会拼 `.adl`
    // （传 `pattern.bin.adl` 会让它去找 `pattern.bin.adl.adl`）。
    let ctl = adl_core::ControlFile::load(&dir.join("pattern.bin"))
        .expect("读控制文件")
        .unwrap_or_else(|| panic!("控制文件应该存在，目录里只有 {listing:?}"));
    let table = ctl
        .resume_table(ctl.total, ctl.piece_length)
        .expect("位图");

    // 位图声称完成的片，其字节必须真的写进去了。用"非零字节"做粗检：
    // 我们的测试数据第 0 字节是 0，但后面的片不会整片是 0。
    let bytes = std::fs::read(dir.join("pattern.bin")).expect("读半成品");
    let piece = ctl.piece_length as usize;
    for (i, seg) in table.segments.iter().enumerate() {
        if !matches!(seg.state, adl_core::SegState::Done) {
            continue;
        }
        let lo = (i * piece).min(bytes.len());
        let hi = ((i + 1) * piece).min(bytes.len());
        if lo >= hi {
            continue;
        }
        let all_zero = bytes[lo..hi].iter().all(|b| *b == 0);
        assert!(
            !all_zero,
            "第 {i} 片被标成 Done，但磁盘上整片都是 0 —— 续传会跳过它，这就是空洞"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}
