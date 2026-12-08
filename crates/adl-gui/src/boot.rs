//! 「上次没正常退出」的检测，以及"重启自己"。
//!
//! 用户 m42187：「正常就 glow，如果卡死崩溃了就 wgpu，顺便问用户是否继续
//! 使用安全启动？如果用户选使用 glow 启动（小内存，正常启动）我们就重新
//! 使用 glow 启动，如果选安全启动那就使用 wgpu 启动（大内存但是安全不卡）」。
//!
//! 判"上次崩了"的办法只有一种能在进程**被杀**之后仍然成立：启动时在数据
//! 目录留一个标记文件，正常退出时删掉它。下次启动要是还看得见这个文件，
//! 就说明上一条命没走完退出流程 —— 崩溃、被任务管理器结束、卡死后强杀都算。
//!
//! 为什么不记"崩溃次数"或者读事件日志：事件日志要管理员权限、还要按模块名
//! 过滤，而"标记还在"这个事实已经足够决定"这次要不要先上安全模式"。

use std::path::PathBuf;

/// 标记文件的路径（`data/boot.lock`）。
///
/// 放在 `app_data_dir()` 里而不是 `%TEMP%`：本机 `%TEMP%` 对 Rust 进程是
/// 拒绝访问的（Os error 5），写不进去就等于检测永远失效。
fn marker_path() -> PathBuf {
    adl_app::config::app_data_dir().join("boot.lock")
}

/// 启动时调用：返回"上次是不是没正常退出"，并立刻把标记重新写上。
///
/// **必须在读完就写**：这一行之后进程随时可能再崩，下次还得能看见它。
pub fn take_crash_flag() -> bool {
    let p = marker_path();
    let crashed = p.exists();
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    // 内容写进程号，出问题时能对着日志看出是哪一次留下的。
    let _ = std::fs::write(&p, std::process::id().to_string());
    crashed
}

/// 正常退出时调用：把标记删掉，下次启动就不会再判"崩过"。
///
/// 删不掉也无所谓（杀毒软件锁着之类）：最坏结果是下次多问一句
/// "要不要继续安全启动"，比漏报安全。
pub fn clear_crash_flag() {
    let _ = std::fs::remove_file(marker_path());
}

/// 重启自己：拉起新进程 → 让调用方关掉当前窗口。
///
/// 🔴 **这里刻意不调 `platform::release_single_instance()`**，和自动更新那条
/// 路（`update::swap_and_spawn`）不一样。
///
/// 自动更新必须提前放锁，是因为要接管的可能是**老版本**（0.1.x 不认识
/// `--wait-lock`），锁还握着的话它会把自己当第二个实例、唤醒我们然后退出。
/// 而"退出并重启"拉起的一定是**同一个 exe**，认识 `--wait-lock` —— 让它
/// 老老实实等旧进程真正退出（互斥量随进程结束释放）再拿锁，比抢跑安全得多。
///
/// 抢跑会连带把端口弄坏（用户 m43876）：新进程在旧进程还活着时就绑端口，
/// 17800 被占 → 顺延到 17801；等旧进程退出、17800 空出来，已经没人回去绑
/// 它了。扩展只会问 17800（`DISCOVER_PORT`），问不到就当 ADL 没开，去
/// "拉起"一个已经在跑的实例 —— 表现就是点了下载只把主窗口置顶、不弹新建
/// 下载窗，再重启一次才正常。
///
/// 返回新进程是否拉起成功；失败时**不**该继续关闭窗口。
pub fn restart_self() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("找不到自己的位置: {e}"))?;
    std::process::Command::new(&exe)
        // 新进程等旧进程真正放手（互斥量随进程结束释放）再拿锁。
        .arg("--wait-lock")
        .spawn()
        .map_err(|e| format!("已保存，但重启失败（请手动关掉再打开）: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 标记文件的语义：写 → 读得到 → 删掉 → 读不到。
    ///
    /// 这里直接操作真实的 `data/`，因为 `marker_path()` 的整个意义就是
    /// "和 app_data_dir 对齐"；换成临时目录测，测的就不是它了。
    /// 为了不干扰正在运行的实例，测完把原状态恢复回去。
    #[test]
    fn marker_round_trip() {
        let p = marker_path();
        let had = p.exists();
        let saved = if had { std::fs::read(&p).ok() } else { None };

        clear_crash_flag();
        assert!(!p.exists(), "clear 之后不该还在");
        // 第一次 take：本来没有标记 → 不算崩过，但会把标记写上。
        assert!(!take_crash_flag(), "刚清干净不该判成崩过");
        assert!(p.exists(), "take 之后必须留下标记");
        // 第二次 take：标记还在 → 判成崩过（模拟"上次没走退出流程"）。
        assert!(take_crash_flag(), "标记还在就该判成崩过");

        // 复原现场。
        clear_crash_flag();
        if let Some(bytes) = saved {
            let _ = std::fs::write(&p, bytes);
        }
    }
}
