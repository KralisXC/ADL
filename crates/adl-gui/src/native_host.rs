//! 原生消息宿主（native messaging host）。
//!
//! 用户 m30744：「还有就是没开软件的时候会这样弹，不能直接开软件吗？」
//!
//! 那个「此站点正在尝试打开 ADL 下载器」是 Chromium 的外部协议拦截，只要走
//! `adl://` 就一定会弹，且不提供"记住"。IDM 的插件从来不会弹，因为它用的是
//! `chrome.runtime.connectNative` —— 扩展直接和本地程序开一条管道，不经过
//! 任何协议对话框。
//!
//! 于是这里实现宿主那一侧：`adl-gui.exe --native-host` 不建窗口、不建托盘，
//! 只在 stdin/stdout 上按 Chromium 的帧格式（4 字节小端长度 + UTF-8 JSON）收发。
//!
//! 消息协议（我们自己定的，扩展与宿主同版本）：
//! - 扩展发 `{"cmd":"launch"}` → 宿主把主程序拉起来，回 `{"ok":true}`
//! - 扩展发 `{"cmd":"ping"}`   → 回 `{"ok":true,"version":"0.2.x"}`
//!
//! 🔴 只能往 stdout 写帧；任何调试输出都必须进日志文件，否则帧会被污染。
//! 🔴 宿主进程寿命由浏览器决定：扩展那边 `port.disconnect()` 或 SW 被回收都会
//!    让我们读到 EOF，此时直接退出即可，不要赖着。

use std::io::{Read, Write};

use serde_json::{json, Value};

/// 扩展那边 `connectNative` 用的名字，必须与注册表项同名。
pub const HOST_NAME: &str = "com.kralisxc.adl";

/// 读一条消息；返回 `None` 表示管道已关闭（浏览器那边断开了）。
fn read_msg<R: Read>(r: &mut R) -> Option<Value> {
    let mut len = [0u8; 4];
    if r.read_exact(&mut len).is_err() {
        return None;
    }
    let n = u32::from_le_bytes(len) as usize;
    // 浏览器自己限制在 1 MiB 以内（宿主→扩展是 1 MiB，扩展→宿主是 64 MiB），
    // 这里再卡一道，免得一条畸形长度把内存吃光。
    if n == 0 || n > 8 * 1024 * 1024 {
        return None;
    }
    let mut buf = vec![0u8; n];
    if r.read_exact(&mut buf).is_err() {
        return None;
    }
    serde_json::from_slice(&buf).ok()
}

fn write_msg<W: Write>(w: &mut W, v: &Value) -> std::io::Result<()> {
    let body = v.to_string();
    let bytes = body.as_bytes();
    w.write_all(&(bytes.len() as u32).to_le_bytes())?;
    w.write_all(bytes)?;
    w.flush()
}

/// 把主程序拉起来。
///
/// 用 `current_exe()` 而不是记路径：免安装版挪了目录也照样能找到自己。
/// 不带参数 —— 走正常启动流程（会自己注册协议、开本地接口、建窗口）。
fn spawn_main() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("取不到自己的路径：{e}"))?;

    // macOS 上不能直接 spawn `ADL.app/Contents/MacOS/adl-gui`：那样拉起来的
    // 进程没有 LaunchServices 给的 bundle 身份，Dock 里不会出现图标、⌘K 之类
    // 的菜单栏也不会建，用户等于"开了个看不见的程序"。走 `open -a` 交给
    // LaunchServices，它认得出这是那个 .app；已经在跑时等价于"提到前台"。
    #[cfg(target_os = "macos")]
    {
        let mut app = None;
        for anc in exe.ancestors() {
            if anc.extension().and_then(|e| e.to_str()) == Some("app") {
                app = Some(anc.to_path_buf());
                break;
            }
        }
        if let Some(path) = app {
            std::process::Command::new("open")
                .arg(&path)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .map_err(|e| format!("启动失败：{e}"))?;
            return Ok(());
        }
        // 开发时直接跑 `target/release/adl-gui`，外面没有 .app 壳，往下走。
    }

    let mut cmd = std::process::Command::new(exe);
    // 父进程是浏览器，GUI 自己会抢焦点；这里不要继承什么特殊标志。
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW：别给这个 exe 弹一个黑框（release 是 windows 子系统，
        // 但 debug 版是 console，统一压掉更省心）。
        cmd.creation_flags(0x0800_0000);
    }
    cmd.spawn().map_err(|e| format!("启动失败：{e}"))?;
    Ok(())
}

/// 宿主主循环。只有 `--native-host` 时才会走到这里。
pub fn run() -> i32 {
    crate::logfile::log("[host] 原生消息宿主启动");
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut r = stdin.lock();
    let mut w = stdout.lock();

    while let Some(msg) = read_msg(&mut r) {
        let cmd = msg.get("cmd").and_then(|c| c.as_str()).unwrap_or("");
        crate::logfile::log(&format!("[host] 收到 {cmd}"));
        let reply = match cmd {
            "launch" => match spawn_main() {
                Ok(()) => json!({ "ok": true }),
                Err(e) => {
                    crate::logfile::log(&format!("[host] {e}"));
                    json!({ "ok": false, "error": e })
                }
            },
            "ping" => json!({ "ok": true, "version": env!("CARGO_PKG_VERSION") }),
            other => json!({ "ok": false, "error": format!("不认识的命令：{other}") }),
        };
        if write_msg(&mut w, &reply).is_err() {
            break;
        }
    }
    crate::logfile::log("[host] 管道关闭，退出");
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_one_frame() {
        let payload = json!({ "cmd": "ping" });
        let mut buf: Vec<u8> = Vec::new();
        write_msg(&mut buf, &payload).unwrap();
        // 帧头是长度，后面正好是那条 JSON。
        let n = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
        assert_eq!(n, buf.len() - 4);
        let mut cur = std::io::Cursor::new(buf);
        let got = read_msg(&mut cur).expect("应当读到一条");
        assert_eq!(got["cmd"], "ping");
    }

    #[test]
    fn rejects_absurd_length() {
        // 长度声明 16 MiB，但后面没有字节：必须返回 None 而不是分配再 OOM。
        let mut cur = std::io::Cursor::new(vec![0x00, 0x00, 0x00, 0x01]);
        assert!(read_msg(&mut cur).is_none());
    }

    #[test]
    fn eof_is_none() {
        let mut cur = std::io::Cursor::new(Vec::<u8>::new());
        assert!(read_msg(&mut cur).is_none());
    }
}
