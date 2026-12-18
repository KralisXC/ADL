//! 平台胶水：
//! - 单实例（Windows 命名互斥量 / macOS 锁文件 flock）
//! - 唤回已经跑着的实例（Windows 命名事件 / macOS Unix 域套接字）
//! - 系统休眠/唤醒通知（`PowerRegisterSuspendResumeNotification`，回调方式，无需窗口消息泵）
//! - WebView2 运行时检测（缺失时降级到默认浏览器）
//! - 开机自启（Windows 注册表 Run / macOS LaunchAgent）
//! - 浏览器接管注册（`adl://` 协议、原生消息宿主、Edge 免确认策略）
//! - 系统对话框（选文件夹 / 选文件，macOS 走 osascript）
//!
//! 各平台实现分别用 `#[cfg]` 包住。非 Windows 平台上 Windows 专属 API 退化为
//! 空实现，但 macOS 的对应能力是**真的实现了**的（用户 m51768 装了 Mac 版
//! 才发现当初全留的空桩）。

#[cfg(windows)]
use std::ffi::c_void;

/// 系统电源事件（只保留我们关心的三种）。
///
/// 只有 Windows 那条路会构造它们；其它平台上 `register_power` 是个
/// 直接返回 `None` 的桩，枚举本身还得留着让签名对得上。
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Clone, Copy, Debug)]
pub enum PowerEvent {
    /// 系统即将休眠（PBT_APMSUSPEND）
    Suspend,
    /// 系统从休眠/睡眠恢复（PBT_APMRESUMESUSPEND / PBT_APMRESUMEAUTOMATIC）
    Resume,
    /// 其它事件，忽略
    Other,
}

/// 当前供电状态（只读快照）。取不到时 `known = false`，调用方按插电性能运行。
#[derive(Clone, Copy, Debug, Default)]
pub struct PowerStatus {
    pub known: bool,
    pub on_ac: bool,
    pub battery_percent: Option<u8>,
    pub battery_saver: bool,
}

impl PowerStatus {
    /// 电池供电或系统开了节能模式时降低界面动画帧率/刷新开销。
    pub fn low_power(&self) -> bool {
        self.known && (!self.on_ac || self.battery_saver)
    }
}

static LOW_POWER_HINT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// 主界面刷新电源状态后写入这里，供队列/进度回调线程读取（不必各自调 Win32）。
pub fn set_low_power_hint(on: bool) {
    LOW_POWER_HINT.store(on, std::sync::atomic::Ordering::Relaxed);
}

pub fn low_power_hint() -> bool {
    LOW_POWER_HINT.load(std::sync::atomic::Ordering::Relaxed)
}

/// 读取一次电源状态。Windows 走 `GetSystemPowerStatus`；其它平台暂按插电处理。
#[cfg(windows)]
pub fn power_status() -> PowerStatus {
    use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    // SAFETY: 只传一个有效的本栈结构体指针，API 失败时不读取未初始化以外的字段。
    unsafe {
        let mut raw: SYSTEM_POWER_STATUS = std::mem::zeroed();
        if GetSystemPowerStatus(&mut raw) == 0 {
            return PowerStatus::default();
        }
        let known = raw.ACLineStatus != 255;
        let on_ac = raw.ACLineStatus == 1;
        let battery_percent = (raw.BatteryLifePercent <= 100).then_some(raw.BatteryLifePercent);
        PowerStatus {
            known,
            on_ac,
            battery_percent,
            battery_saver: raw.SystemStatusFlag != 0,
        }
    }
}

#[cfg(not(windows))]
pub fn power_status() -> PowerStatus {
    PowerStatus::default()
}

/// 把 Rust 字符串转成 Windows API 要的 UTF-16 + NUL 结尾。
///
/// 只有 `#[cfg(windows)]` 的那些函数用得到（注册表、`SHBrowseForFolderW`、
/// 窗口枚举），非 Windows 上留着它只会吃一条 dead_code 警告。
#[cfg(windows)]
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

// ───────────────────────── 完整性级别（诊断用） ─────────────────────────

/// 报告本进程的完整性级别，形如 `S-1-16-8192 (Medium)`。
///
/// 为什么需要：`Shell_NotifyIconW` 在 **Low 完整性**（`S-1-16-4096`）的进程里
/// 恒定返回 FALSE + `GetLastError()=5`（拒绝访问）—— 托盘图标注册不上，但
/// 代码本身没有 bug。我在这台机器上用脚本启动的每个进程都被降成了 Low，
/// 于是"托盘有没有"这件事只能在用户的真实会话里验证；把 IL 写进启动日志，
/// 从此不用再猜。
#[cfg(windows)]
pub fn integrity_level() -> String {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{
        GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TokenIntegrityLevel,
        TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return format!("查询失败（OpenProcessToken err={}）", std::io::Error::last_os_error());
        }

        // 先问需要多大缓冲，再分配。
        let mut needed: u32 = 0;
        GetTokenInformation(token, TokenIntegrityLevel, std::ptr::null_mut(), 0, &mut needed);
        if needed == 0 {
            CloseHandle(token);
            return "查询失败（GetTokenInformation 没给出长度）".to_string();
        }

        let mut buf = vec![0u8; needed as usize];
        let ok = GetTokenInformation(
            token,
            TokenIntegrityLevel,
            buf.as_mut_ptr() as *mut c_void,
            needed,
            &mut needed,
        );
        CloseHandle(token);
        if ok == 0 {
            return format!("查询失败（GetTokenInformation err={}）", std::io::Error::last_os_error());
        }

        let label = &*(buf.as_ptr() as *const TOKEN_MANDATORY_LABEL);
        let sid = label.Label.Sid;
        if sid.is_null() {
            return "查询失败（SID 为空）".to_string();
        }
        let count_ptr = GetSidSubAuthorityCount(sid);
        if count_ptr.is_null() || *count_ptr == 0 {
            return "查询失败（SID 没有子授权）".to_string();
        }
        // 完整性级别的 RID 永远在最后一个子授权里。
        let rid = *GetSidSubAuthority(sid, (*count_ptr - 1) as u32);

        let name = match rid {
            0x0000 => "Untrusted",
            0x1000 => "Low",
            0x2000 => "Medium",
            0x2100 => "Medium Plus",
            0x3000 => "High",
            0x4000 => "System",
            _ => "未知",
        };
        format!("S-1-16-{rid} ({name})")
    }
}

#[cfg(not(windows))]
pub fn integrity_level() -> String {
    "非 Windows，不适用".to_string()
}

/// 当前进程是否已经提升（管理员 High / System 完整性）。
pub fn is_elevated_process() -> bool {
    let s = integrity_level();
    s.contains("(High)") || s.contains("(System)")
}

/// 当前是否被外壳/脚本降到了 Low 完整性（Low 下大量设置与托盘 API 会被拒）。
pub fn is_low_integrity() -> bool {
    integrity_level().contains("(Low)")
}

#[cfg(windows)]
fn quote_windows_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.chars().any(|c| matches!(c, ' ' | '\t' | '"')) {
        return arg.to_string();
    }
    let mut out = String::from("\"");
    let mut slashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            slashes += 1;
        } else if ch == '"' {
            out.push_str(&"\\".repeat(slashes * 2 + 1));
            out.push('"');
            slashes = 0;
        } else {
            out.push_str(&"\\".repeat(slashes));
            slashes = 0;
            out.push(ch);
        }
    }
    out.push_str(&"\\".repeat(slashes * 2));
    out.push('"');
    out
}

/// 以管理员身份重新拉起同一个 exe（UAC）。用户取消时返回 false，调用方继续
/// 以当前（中等）权限运行；不会在拒绝后反复弹框（调用方先落 prompted 标记）。
#[cfg(windows)]
pub fn relaunch_elevated(args: &[String]) -> bool {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let verb = wide("runas");
    let file = wide(&exe.to_string_lossy());
    let params_text = args
        .iter()
        .map(|a| quote_windows_arg(a))
        .collect::<Vec<_>>()
        .join(" ");
    let params = if params_text.is_empty() {
        None
    } else {
        Some(wide(&params_text))
    };
    let h = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            params.as_ref().map(|p| p.as_ptr()).unwrap_or(std::ptr::null()),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    (h as isize) > 32
}

#[cfg(not(windows))]
pub fn relaunch_elevated(_args: &[String]) -> bool {
    false
}

// ───────────────────────── 单实例 ─────────────────────────

#[cfg(windows)]
pub struct SingleInstance;

/// 当前进程握着的单实例互斥量句柄（0 = 没拿到 / 已释放）。
///
/// 存成全局而不是塞进 `SingleInstance` 里：自动更新时**必须能在拉新进程之前
/// 主动放开**，否则新进程（尤其是还没带 `--wait-lock` 的老版本）会把自己当成
/// 第二个实例、唤醒我们然后自杀，最后谁都不剩。`SingleInstance` 因此改成空
/// 结构，句柄生命周期由这里管。
#[cfg(windows)]
static INSTANCE_HANDLE: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

/// 尝试获取单实例锁。
/// - `Some(inst)`：本进程是第一个实例，`inst` 必须活到进程结束（持有互斥量）。
/// - `None`：已有实例在运行，调用方应唤醒旧实例后退出。
#[cfg(windows)]
pub fn acquire_single_instance() -> Option<SingleInstance> {
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows_sys::Win32::System::Threading::CreateMutexW;
    unsafe {
        let name = wide("Global\\ADL_SingleInstance_v1");
        let h = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
        if h.is_null() {
            // 创建失败（受限令牌等）时放行启动，不挡用户
            return Some(SingleInstance);
        }
        if GetLastError() == ERROR_ALREADY_EXISTS {
            // 🔴 这个句柄必须关掉。以前直接 `return None` 泄漏一个内核句柄，
            // 单个进程只泄漏一次无所谓，但自动更新那条路会**反复重试**
            // （见 main.rs 的 `--wait-lock`），一轮下来能漏上百个。
            windows_sys::Win32::Foundation::CloseHandle(h);
            return None;
        }
        INSTANCE_HANDLE.store(h as isize, std::sync::atomic::Ordering::SeqCst);
        Some(SingleInstance)
    }
}

/// 主动放开单实例锁（自动更新专用）。
///
/// 调用之后本进程不再持有互斥量，新拉起的进程能立刻拿到锁 —— 不依赖新版本
/// 认识 `--wait-lock` 参数（老版本也要能顺利接管）。
#[cfg(windows)]
pub fn release_single_instance() {
    let h = INSTANCE_HANDLE.swap(0, std::sync::atomic::Ordering::SeqCst);
    if h != 0 {
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(h as *mut core::ffi::c_void);
        }
    }
}

// ── macOS：锁文件 + flock ──
//
// macOS 上一直没有单实例（`acquire_single_instance` 恒返回 `Some`）。后果在
// 浏览器接管这条路上最明显：扩展每次点下载都会 `spawn_main()` 拉一个新进程，
// 于是每下一条就多一个 ADL 实例，各自开着 API 端口、各自一份任务表。
//
// 用 `File::try_lock()`（std 1.89 起稳定，底层是 `flock(LOCK_EX|LOCK_NB)`）。
// 相比 Windows 的命名互斥量，有两点要注意：
//
// 1. **锁跟着文件描述符走**，不是"锁一个名字"。所以必须**一直持有**这个
//    `File`，一旦被 Drop 锁就没了 —— 这正是 `fds` 字段存在的唯一理由。
// 2. 锁文件本身可以一直留着（内容是空的），判断"有没有人在跑"靠锁不靠存在性。
//    这样进程崩溃留下陈旧文件也不会挡住下次启动（内核会随 fd 关闭自动释放）。
//
// 为什么要 `app_data_dir()` 而不是 `%TEMP%`：本机上系统临时目录对 Rust 进程
// 可能是拒绝访问的（DESIGN 里记过 `Os { code: 5 }`），而 data 目录一定可写
// （`app_data_dir()` 自己做过实写探针）。

#[cfg(target_os = "macos")]
pub struct SingleInstance {
    /// 必须一直持有 —— Drop 时锁自动释放。所以它**不是**死字段，
    /// 哪怕一行代码都不读它。
    #[allow(dead_code)]
    fds: Vec<std::fs::File>,
}

#[cfg(target_os = "macos")]
fn single_instance_locks() -> Vec<std::path::PathBuf> {
    let dir = adl_app::config::app_data_dir();
    vec![dir.join("adl.lock"), dir.join("adl.gui.lock")]
}

#[cfg(target_os = "macos")]
pub fn acquire_single_instance() -> Option<SingleInstance> {
    let mut fds = Vec::new();
    for path in single_instance_locks() {
        if let Some(p) = path.parent() {
            let _ = std::fs::create_dir_all(p);
        }
        let f = match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
        {
            Ok(f) => f,
            // 打不开锁文件就别把用户挡在门外 —— 宁可多开一个实例，
            // 也不要因为权限问题让程序根本起不来。
            Err(_) => continue,
        };
        // `try_lock` 失败 = 已经有实例握着锁。返回 None，主程序那边会
        // 调 `signal_existing_instance()` 把老窗口叫出来然后自己退出。
        if f.try_lock().is_err() {
            return None;
        }
        fds.push(f);
    }
    Some(SingleInstance { fds })
}

#[cfg(target_os = "macos")]
#[allow(dead_code)] // macOS 走整包替换，不解锁单实例（见 update::install_app_bundle）
pub fn release_single_instance() {
    // 自动更新用：让新进程能立刻拿到锁。这里没有全局句柄可关（锁在
    // `SingleInstance` 里、由 App 持有），所以只能尽力把锁文件删掉 ——
    // 删文件不影响已持有的 flock，但新进程打开同一个 inode 会竞争失败…
    // 所以真正起作用的其实是"旧进程马上要 exit()"这件事本身。
    let _ = std::fs::remove_file(adl_app::config::app_data_dir().join("adl.lock"));
}

#[cfg(all(unix, not(target_os = "macos")))]
pub struct SingleInstance;

#[cfg(all(unix, not(target_os = "macos")))]
pub fn acquire_single_instance() -> Option<SingleInstance> {
    Some(SingleInstance)
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn release_single_instance() {}

/// 第二个实例调用：通知第一个实例把窗口显示出来。
#[cfg(windows)]
pub fn signal_existing_instance() -> bool {
    use windows_sys::Win32::System::Threading::{OpenEventW, SetEvent};
    const EVENT_MODIFY_STATE: u32 = 0x0002;
    unsafe {
        let name = wide("Global\\ADL_Wakeup_v1");
        let h = OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr());
        if h.is_null() {
            return false;
        }
        SetEvent(h) != 0
    }
}

// ── macOS：Unix 域套接字 ──
//
// Windows 那边用命名事件（`Global\ADL_Wakeup_v1`），macOS 上就用 domain
// socket：第一个实例在 data 目录下 bind `adl.sock` 并 accept 循环，第二个
// 实例连上去写一个字节就退。比 `kill(getpid(), SIGUSR1)` 可靠 —— 不需要
// 知道对方 pid，也不会被用户的信号屏蔽搞乱。
//
// 🔴 bind 之前要删掉残留的 socket 文件：进程被 kill -9 时不会有人帮你清，
//    下次 bind 会 EADDRINUSE。

#[cfg(target_os = "macos")]
fn wake_socket_path() -> std::path::PathBuf {
    adl_app::config::app_data_dir().join("adl.sock")
}

#[cfg(target_os = "macos")]
pub fn signal_existing_instance() -> bool {
    use std::io::Write;
    let path = wake_socket_path();
    let Ok(mut s) = std::os::unix::net::UnixStream::connect(&path) else {
        return false;
    };
    s.write_all(b"w").is_ok()
}

#[cfg(target_os = "macos")]
pub fn spawn_wakeup_listener<F>(on_wake: F)
where
    F: Fn() + Send + 'static,
{
    use std::os::unix::net::UnixListener;

    let path = wake_socket_path();
    if let Some(p) = path.parent() {
        let _ = std::fs::create_dir_all(p);
    }
    let _ = std::fs::remove_file(&path);
    let Ok(listener) = UnixListener::bind(&path) else {
        return;
    };
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            // 读到东西（或对端直接关掉）都算"有人来叫"，因为第二个实例
            // 只在"想唤出主窗口"这一个场景下才连这个 socket。
            let _ = conn;
            on_wake();
        }
    });
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn signal_existing_instance() -> bool {
    false
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn spawn_wakeup_listener<F>(_on_wake: F)
where
    F: Fn() + Send + 'static,
{
}

/// 第一个实例调用：起一条后台线程等待唤醒事件，收到就执行 `on_wake`。
#[cfg(windows)]
pub fn spawn_wakeup_listener<F>(on_wake: F)
where
    F: Fn() + Send + 'static,
{
    use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
    const INFINITE: u32 = 0xFFFF_FFFF;
    unsafe {
        let name = wide("Global\\ADL_Wakeup_v1");
        // 自动重置事件；已存在则直接打开
        let h = CreateEventW(std::ptr::null(), 0, 0, name.as_ptr());
        if h.is_null() {
            return;
        }
        let hval = h as usize;
        std::thread::spawn(move || loop {
            let h = hval as windows_sys::Win32::Foundation::HANDLE;
            let r = WaitForSingleObject(h, INFINITE);
            if r == 0 {
                on_wake();
            } else {
                break;
            }
        });
    }
}

// ───────────────────────── 休眠 / 唤醒 ─────────────────────────

#[cfg(windows)]
#[repr(C)]
struct SubsParams {
    callback: Option<unsafe extern "system" fn(*const c_void, u32, *const c_void) -> u32>,
    context: *const c_void,
}

#[cfg(windows)]
pub struct PowerRegistration {
    _handle: *mut c_void,
    _params: Box<SubsParams>,
}

#[cfg(not(windows))]
pub struct PowerRegistration;

#[cfg(windows)]
unsafe extern "system" fn power_callback<F>(
    context: *const c_void,
    type_: u32,
    _setting: *const c_void,
) -> u32
where
    F: Fn(PowerEvent) + Send + Sync + 'static,
{
    let f = &*(context as *const F);
    let ev = match type_ {
        0x0004 => PowerEvent::Suspend, // PBT_APMSUSPEND
        0x0007 => PowerEvent::Resume,  // PBT_APMRESUMESUSPEND
        0x0012 => PowerEvent::Resume,  // PBT_APMRESUMEAUTOMATIC
        _ => PowerEvent::Other,
    };
    f(ev);
    0
}

/// 注册系统休眠/唤醒通知。返回的 `PowerRegistration` 必须活到进程结束。
#[cfg(windows)]
pub fn register_power<F>(f: F) -> Option<PowerRegistration>
where
    F: Fn(PowerEvent) + Send + Sync + 'static,
{
    use windows_sys::Win32::System::Power::PowerRegisterSuspendResumeNotification;
    const DEVICE_NOTIFY_CALLBACK: u32 = 2;
    unsafe {
        let boxed: Box<F> = Box::new(f);
        let context = Box::into_raw(boxed) as *const c_void;
        let cb: unsafe extern "system" fn(*const c_void, u32, *const c_void) -> u32 =
            power_callback::<F>;
        let params = Box::new(SubsParams {
            callback: Some(cb),
            context,
        });
        let mut handle: *mut c_void = std::ptr::null_mut();
        let rc = PowerRegisterSuspendResumeNotification(
            DEVICE_NOTIFY_CALLBACK,
            Box::as_ref(&params) as *const SubsParams as *mut c_void,
            &mut handle,
        );
        if rc != 0 {
            return None;
        }
        Some(PowerRegistration {
            _handle: handle,
            _params: params,
        })
    }
}

#[cfg(not(windows))]
pub fn register_power<F>(_f: F) -> Option<PowerRegistration>
where
    F: Fn(PowerEvent) + Send + Sync + 'static,
{
    None
}

// ───────────────────────── WebView2 检测 / 浏览器降级 ─────────────────────────
//
// 自 v0.2 起 GUI 已换成纯 Rust 的 egui/eframe，不再依赖 WebView2，
// 因此下面两个函数在主程序里已无调用点。保留它们是因为：
//   1. 诊断用途 —— 想知道"这台机器到底有没有 WebView2"时可以直接调；
//   2. 将来若再提供"用浏览器打开 ADL 的 Web UI"这种可选模式（`web/` 目录仍在），
//      可以直接复用，不必重写一遍注册表/目录探测。
// 用 allow(dead_code) 显式标记，避免每次构建都刷两条警告。

/// 检测本机是否安装了 WebView2 运行时（Evergreen 或 Fixed Version 均可）。
/// 先看文件目录，再查注册表（HKLM 32 位视图 / HKLM 64 位视图 / HKCU）。
#[allow(dead_code)]
pub fn webview2_available() -> bool {
    let bases = [
        r"C:\Program Files (x86)\Microsoft\EdgeWebView\Application",
        r"C:\Program Files\Microsoft\EdgeWebView\Application",
    ];
    for base in bases {
        if let Ok(rd) = std::fs::read_dir(base) {
            for e in rd.flatten() {
                if e.path().join("msedgewebview2.exe").is_file() {
                    return true;
                }
            }
        }
    }
    let keys = [
        r"HKLM\SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}",
        r"HKLM\SOFTWARE\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}",
        r"HKCU\SOFTWARE\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}",
    ];
    for key in keys {
        if let Ok(out) = std::process::Command::new("reg")
            .args(["query", key, "/v", "pv"])
            .output()
        {
            if out.status.success() {
                return true;
            }
        }
    }
    false
}

/// 用系统默认浏览器打开一个 URL。
///
/// 主要在「有更新」时打开发布页用（自动更新在非 Windows 上退化成这条路）。
pub fn open_in_browser(url: &str) {
    // 允许用环境变量禁用自动拉起浏览器（无桌面环境/测试时有用）。
    if std::env::var_os("ADL_NO_OPEN_BROWSER").is_some() {
        eprintln!("[gui] 浏览器模式：界面地址 {url}（已按 ADL_NO_OPEN_BROWSER 跳过自动打开）");
        return;
    }
    #[cfg(windows)]
    {
        // `cmd /C start "" "<url>"`：第一个空参数是窗口标题占位，避免 URL
        // 被当成标题。
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        // `open <url>` 会交给 LaunchServices 按 scheme 找默认浏览器。
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

/// 用系统文件管理器打开一个目录（插件页的"打开插件目录"）。
///
/// 目录不存在时先建出来：用户第一次点这个按钮时 `plugins/` 往往还没建，
/// 直接 `start` 一个不存在的路径会静默失败，看起来像按钮没反应。
///
/// 🔴 `cmd /C start` 会开一个控制台窗口（用户 m35514 报「打开文件位置会出现
/// cmd 窗口」）。`windows_subsystem = "windows"` 只是让**我们自己**不带控制台，
/// 子进程 `cmd.exe` 照样会新建一个。必须给 `Command` 加
/// `CREATE_NO_WINDOW`（0x0800_0000）才彻底不闪。
pub fn open_path(dir: &std::path::Path) -> std::io::Result<()> {
    if !dir.exists() {
        std::fs::create_dir_all(dir)?;
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::process::Command::new("cmd")
            .args(["/C", "start", "", &dir.display().to_string()])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()?;
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open").arg(dir).spawn()?;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open").arg(dir).spawn()?;
    }
    Ok(())
}

/// 程序自带的浏览器扩展目录（解压版，给「开发者模式 → 加载解压缩的扩展」用）。
///
/// 两边位置不同（用户 m51768 在 Mac 上点「打开扩展目录」报"开发版没带"）：
/// - Windows：exe 同级 `browser-extension/`（绿色版/安装包都这么铺）；
/// - macOS：`ADL.app/Contents/Resources/browser-extension/` —— 应用包内**只读**，
///   但这正好是"资源"该待的地方，`codesign` 也认（安装时就在包里，不是后来
///   写进去的，所以不会破坏签名摘要）。
///
/// 找不到就返回 `None`，调用方据此报状态而不是弹一个不存在的路径。
pub fn extension_dir() -> Option<std::path::PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let macos_dir = exe.parent()?;
    // ADL.app/Contents/MacOS/adl-gui → Contents/Resources/browser-extension
    #[cfg(target_os = "macos")]
    if let Some(contents) = macos_dir.parent() {
        let d = contents.join("Resources").join("browser-extension");
        if d.exists() {
            return Some(d);
        }
    }
    let d = macos_dir.join("browser-extension");
    if d.exists() {
        Some(d)
    } else {
        None
    }
}

/// 解压版（"开发者模式 → 加载已解压的扩展"）扩展的 ID。
///
/// 用户 m53167：「我们这个应该怎么接管呢？在 win 上是有插件那 mac 上怎么说呢？」
///
/// 🔴 这是 mac 上接管失败最隐蔽的一处：解压版扩展**没有固定 id**。Chrome / Edge
/// 会拿"扩展目录的绝对路径"算一遍 SHA-256，取前 16 字节（32 个十六进制位），
/// 再把每个十六进制位映射成 `a`+n。所以同一个扩展换个位置就是另一个 id：
///
/// - Windows `E:\ADL\dist\ADL\browser-extension` → `ejmemccpkfeigjnlfljlkcmmecpnadjn`
/// - Mac `/Applications/ADL.app/Contents/Resources/browser-extension` → 另一串
///
/// 而原生消息宿主的 `allowed_origins` 必须**精确**列出这个源，错一个字符浏览器
/// 就拒绝建管道（`Access to the specified native messaging host is forbidden`）。
/// 之前清单里只硬编码了两个 Windows 路径算出来的 id，所以从「打开扩展目录」
/// 装进去的那份换个位置就接不上 —— mac 上必然如此。
///
/// 算法（Chromium `extensions/common/extension_id.cc`）：目录绝对路径（不带
/// 结尾斜杠）→ SHA-256 → 前 16 字节 → 每半字节映射 `a`..`p`。
///
/// 🔴 **编码按平台分开**，这是踩过才知道的：Chromium 拿的是 `base::FilePath`，
/// 在 Windows 上那是 UTF-16 宽字符，喂给 SHA-256 的是 **UTF-16-LE 的字节**；
/// 在 POSIX 上是 UTF-8 字节。实测 `E:\ADL\dist\ADL\browser-extension`：
/// - UTF-16-LE → `ejmemccpkfeigjnlfljlkcmmecpnadjn`（与浏览器里看到的 id 一致 ✅）
/// - UTF-8      → `dfhehpelcagkhpalddeikalmpcbhddeb`（错）
///
/// 只按 UTF-8 算会让 Windows 上刚修好的东西又坏回去。
pub fn unpacked_extension_id(dir: &std::path::Path) -> Option<String> {
    use sha2::{Digest, Sha256};

    let s = dir.to_string_lossy().trim_end_matches(['/', '\\']).to_string();
    if s.is_empty() {
        return None;
    }
    let mut hasher = Sha256::new();
    #[cfg(windows)]
    {
        // UTF-16-LE：逐字符两个字节，小端。不能用 `to_string_lossy` 再转回去，
        // 那样遇到非 BMP 字符会不一样；不过路径里基本不会有，保持简单。
        for unit in s.encode_utf16() {
            hasher.update(unit.to_le_bytes());
        }
    }
    #[cfg(not(windows))]
    {
        hasher.update(s.as_bytes());
    }
    let digest = hasher.finalize();

    let mut out = String::with_capacity(32);
    for b in &digest[..16] {
        out.push((b'a' + (b >> 4)) as char);
        out.push((b'a' + (b & 0x0f)) as char);
    }
    Some(out)
}

/// 本方所有"可能是解压版扩展"的目录算出来的 id。
///
/// 现在只有一个（`extension_dir()` 指的那个），但接口是列表：将来若把扩展
/// 同时铺到「程序目录」和「用户目录」两处，这里直接 push 就行，调用方不用改。
pub fn unpacked_extension_ids() -> Vec<String> {
    extension_dir()
        .as_deref()
        .and_then(unpacked_extension_id)
        .into_iter()
        .collect()
}

/// 原生消息宿主清单里的 `allowed_origins`。
///
/// = 商店版 id ＋ 解压版 id（按本机实际路径算）＋ 一个历史 id。
///
/// 商店 id 两个都留着：Edge 商店那份与早期内部打包那份（用户 m24576 定的、
/// 扩展 ID 由商店分配，所以商店换号时要在这里补一条）。
pub fn native_host_origins() -> Vec<String> {
    let mut v: Vec<String> = vec![
        // 商店版（Edge Add-ons 分配的 id）。
        "chrome-extension://ojmgmjjeikafpmldfmlebakickaknmoe/".to_string(),
        // 早期内部打包/CI 产物算出来的 id，老用户机器上可能还装着。
        "chrome-extension://ejmemccpkfeigjnlfljlkcmmecpnadjn/".to_string(),
    ];
    for id in unpacked_extension_ids() {
        let o = format!("chrome-extension://{id}/");
        if !v.contains(&o) {
            v.push(o);
        }
    }
    v
}

/// 弹出系统的「选择文件夹」对话框，返回用户选中的目录。
///
/// 🔴 **这个函数会阻塞到用户选完为止**（`SHBrowseForFolderW` 是模态的）。
/// 调用方必须丢到 `std::thread::spawn` 里再用 channel 收结果，
/// 直接在 egui 的 `update` 里调会让整个界面冻住（连重绘都停）。
///
/// 选的是文件夹不是文件，所以用 `SHBrowseForFolderW` 而不是
/// `GetOpenFileNameW` —— 后者选不了目录。也没引 `rfd`/`native-dialog`
/// 这类第三方依赖：系统自带的就够，还省一个编译单元。
#[cfg(windows)]
pub fn pick_folder(title: &str) -> Option<std::path::PathBuf> {
    use windows_sys::Win32::System::Com::{
        CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED,
        COINIT_DISABLE_OLE1DDE,
    };
    use windows_sys::Win32::UI::Shell::{
        SHBrowseForFolderW, SHGetPathFromIDListW, BROWSEINFOW, BIF_EDITBOX, BIF_NEWDIALOGSTYLE,
        BIF_RETURNONLYFSDIRS,
    };

    unsafe {
        // 这个线程大概率是新建的、还没初始化过 COM。返回 S_FALSE 表示
        // "已经初始化过"（此时不该由我们 CoUninitialize），失败就放弃。
        let hr = CoInitializeEx(std::ptr::null(), (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32);
        if hr < 0 {
            return None;
        }
        let should_uninit = hr == 0;

        let title_w: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
        // 对话框自己往里写选中路径的显示名，得给它一块可写缓冲。
        let mut display = [0u16; 260];
        let mut bi: BROWSEINFOW = std::mem::zeroed();
        // hwndOwner 给 null：对话框会当独立窗口弹出，位置交给系统。
        bi.hwndOwner = std::ptr::null_mut();
        bi.pidlRoot = std::ptr::null_mut();
        bi.pszDisplayName = display.as_mut_ptr();
        bi.lpszTitle = title_w.as_ptr();
        // 只要真实目录（不要虚拟文件夹）；带个输入框可以直接粘路径；
        // NEWDIALOGSTYLE 换成 Vista 之后的现代样式（可拖动、可展开）。
        bi.ulFlags = BIF_RETURNONLYFSDIRS | BIF_EDITBOX | BIF_NEWDIALOGSTYLE;
        bi.lpfn = None;
        bi.lParam = 0;

        let pidl = SHBrowseForFolderW(&bi);
        let mut out: Option<std::path::PathBuf> = None;
        if !pidl.is_null() {
            let mut buf = [0u16; 260];
            if SHGetPathFromIDListW(pidl, buf.as_mut_ptr()) != 0 {
                let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
                let s = String::from_utf16_lossy(&buf[..len]);
                if !s.is_empty() {
                    out = Some(std::path::PathBuf::from(s));
                }
            }
            // PIDL 是 COM 分配的，必须用 CoTaskMemFree 还，不能 drop
            CoTaskMemFree(pidl as *const c_void);
        }

        if should_uninit {
            CoUninitialize();
        }
        out
    }
}

/// macOS 的目录 / 文件选择，直接用原生 `NSOpenPanel`。
///
/// 早先是走 `osascript -e 'choose folder ...'`，能用但两个毛病都很显眼
/// （用户 m53827 原话："弹窗会很慢，而且是英文"）：
///
/// - **慢**：每条命令是一次 `osascript` 进程，而且为了拿到提醒/默认目录/
///   兜底还得连开三次；冷启动一次几百毫秒，慢得像卡了一下。
/// - **英文**：面板按钮、侧栏都是 osascript 那个进程的语言，跟系统语言不走
///   同一套本地化，中文系统上照样出 "Cancel / Choose"。
///
/// 换成自己调 `NSOpenPanel` 之后，面板就是本进程弹的：文案、按钮、语言、
/// 圆角全都跟系统一致，只有一次调用。
///
/// 🔴 三个必须照做的细节：
///
/// 1. **必须在主线程**。`runModal` 是应用模态的，从后台线程弹会直接崩
///    （`NSInternalInconsistencyException`）。我们的调用方一律是
///    `std::thread::spawn` 出来的（面板阻塞，不能占着 UI 线程），所以这里
///    用 `DispatchQueue::main().exec_sync` 把活搬回主线程，再把结果用
///    channel 送回调用它的线程 —— 对外仍然是"阻塞直到用户点完"。
/// 2. **先把自己提到前台**。面板是从主线程弹的，但我们这个进程可能正躲在
///    别的窗口后面，不 activate 用户看到的只是"点了没反应"。
/// 3. **默认目录给「下载」**。插件 zip 基本都是从浏览器下来的；不给的话
///    面板会开在上次的位置（首次就是 `/`），用户得从头点进去。
///
/// `ext` 为 `Some("zip")` 时只放行该扩展名，`None` 表示不限。
#[cfg(target_os = "macos")]
fn mac_pick(title: &str, dir_only: bool, ext: Option<&str>) -> Option<std::path::PathBuf> {
    use dispatch2::DispatchQueue;
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSModalResponseOK, NSOpenPanel};
    use objc2_foundation::{NSArray, NSString, NSURL};

    let (tx, rx) = std::sync::mpsc::channel::<Option<std::path::PathBuf>>();
    let title = title.to_string();
    let ext = ext.map(|e| e.to_string());

    DispatchQueue::main().exec_sync(move || {
        // 已经在主队列上了，`new()` 一定成功；写成 Option 只是不想 unwrap。
        let Some(mtm) = MainThreadMarker::new() else {
            let _ = tx.send(None);
            return;
        };

        let app = NSApplication::sharedApplication(mtm);
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);

        let panel = NSOpenPanel::openPanel(mtm);
        panel.setCanChooseFiles(!dir_only);
        panel.setCanChooseDirectories(dir_only);
        panel.setAllowsMultipleSelection(false);
        panel.setResolvesAliases(true);

        let t = NSString::from_str(&title);
        panel.setTitle(Some(&t));

        if let Some(dir) = adl_app::config::system_download_dir() {
            let p = NSString::from_str(&dir.to_string_lossy());
            panel.setDirectoryURL(Some(&NSURL::fileURLWithPath(&p)));
        }

        if let Some(e) = ext.as_deref() {
            let e = NSString::from_str(e);
            let types = NSArray::from_slice(&[&*e]);
            // `setAllowedFileTypes` 官方标注 deprecated（建议用 UTI），但它
            // 仍然有效，而且不用额外拉 objc2-uniform-type-identifiers。
            #[allow(deprecated)]
            panel.setAllowedFileTypes(Some(&types));
        }

        if panel.runModal() != NSModalResponseOK {
            // 取消不是错误，和"没选"一样对待。
            let _ = tx.send(None);
            return;
        }
        let urls = panel.URLs();
        let picked = urls
            .iter()
            .next()
            .and_then(|u| u.path())
            .map(|s| std::path::PathBuf::from(s.to_string()));
        let _ = tx.send(picked);
    });

    // exec_sync 已经把活干完了，这里立刻就能拿到；`.ok().flatten()` 兜住
    // "主线程那边 panic 了 / 通道断了"这种极端情况。
    rx.recv().ok().flatten()
}

/// macOS：选目录。见 [`mac_pick`]。
#[cfg(target_os = "macos")]
pub fn pick_folder(title: &str) -> Option<std::path::PathBuf> {
    mac_pick(title, true, None)
}

/// 其它平台没有现成实现，返回 `None`，界面上退化成手填路径。
#[cfg(all(unix, not(target_os = "macos")))]
pub fn pick_folder(_title: &str) -> Option<std::path::PathBuf> {
    None
}

/// 弹系统的"打开文件"对话框，返回用户选中的文件。
///
/// 和 [`pick_folder`] 一样是**模态阻塞**的 —— 调用方必须丢到
/// `std::thread::spawn` 里再用 channel 收结果，否则整个界面冻住。
///
/// `filter` 是 `(描述, 扩展名不带点)`，比如 `("插件压缩包", "zip")`；
/// 对话框里同时挂一条"所有文件"，免得用户的包扩展名不标准就选不着。
#[cfg(windows)]
pub fn pick_file(title: &str, filter: (&str, &str)) -> Option<std::path::PathBuf> {
    use windows_sys::Win32::UI::Controls::Dialogs::{
        GetOpenFileNameW, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };

    unsafe {
        let title_w: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();

        // 过滤器是 "描述\0通配\0描述\0通配\0\0" 这样双终止的宽字符串，
        // 少一个 \0 系统会一路读过界。
        let parts = [
            filter.0.to_string(),
            format!("*.{}", filter.1),
            "所有文件".to_string(),
            "*.*".to_string(),
        ];
        let mut filter_w: Vec<u16> = Vec::new();
        for part in parts.iter() {
            filter_w.extend(part.encode_utf16());
            filter_w.push(0);
        }
        filter_w.push(0);

        // 1024 个 wchar 够放路径了；不用 MAX_PATH 是因为长路径也常见。
        let mut buf = [0u16; 1024];
        let mut ofn: OPENFILENAMEW = std::mem::zeroed();
        ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
        // hwndOwner 给 null：对话框当独立窗口弹出，位置交给系统。
        ofn.hwndOwner = std::ptr::null_mut();
        ofn.lpstrFilter = filter_w.as_ptr();
        ofn.lpstrFile = buf.as_mut_ptr();
        ofn.nMaxFile = buf.len() as u32;
        ofn.lpstrTitle = title_w.as_ptr();
        ofn.Flags = OFN_EXPLORER | OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST;

        // 返回 0 = 用户取消（或出错），两种情况我们都当"没选"。
        if GetOpenFileNameW(&mut ofn) == 0 {
            return None;
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let s = String::from_utf16_lossy(&buf[..len]);
        if s.is_empty() {
            None
        } else {
            Some(std::path::PathBuf::from(s))
        }
    }
}

/// macOS：选文件。`filter` 的语义与 Windows 那份对齐：`(描述, 扩展名不带点)`。
///
/// 描述串只在 Windows 的过滤器里出现；mac 的面板标题用 `title`，扩展名走
/// `setAllowedFileTypes`。`filter.1` 为空时不限类型。
#[cfg(target_os = "macos")]
pub fn pick_file(title: &str, filter: (&str, &str)) -> Option<std::path::PathBuf> {
    let ext = if filter.1.is_empty() {
        None
    } else {
        Some(filter.1)
    };
    mac_pick(title, false, ext)
}

/// 其它平台没有现成实现，返回 `None`。
#[cfg(all(unix, not(target_os = "macos")))]
pub fn pick_file(_title: &str, _filter: (&str, &str)) -> Option<std::path::PathBuf> {
    None
}

// ───────────────────────── 开机自启动 ─────────────────────────

/// 自启动的注册表值名。固定成 `ADL`：用户关掉自启时我们才能准确删掉那一条，
/// 而不是把 `HKCU\...\Run` 里的其它软件项一起扫一遍。
///
/// macOS 上自启走 LaunchAgent plist（`set_auto_start`），用不到这个名字；
/// Linux 还没实现。留着 `pub` 是因为它对 Windows 那条路是语义的一部分。
#[cfg_attr(not(windows), allow(dead_code))]
pub const AUTO_START_VALUE: &str = "ADL";

/// 开机自启命令行：带引号的 exe 绝对路径 + `--auto-start`。
///
/// 路径里的空格必须用引号包住（`"C:\Program Files\ADL\adl-gui.exe"`），
/// 否则 Windows 会把 `C:\Program` 当程序、把剩下的当参数。
/// 带上 `--auto-start` 是为了让启动时能区分"用户双击"和"开机自动拉起"——
/// 开机那次不该弹主窗口，缩到托盘里安静地接着下就行。
#[cfg(windows)]
fn auto_start_command() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    Some(format!("\"{}\" --auto-start", exe.display()))
}

/// 读当前是否已经登记了自启动（以注册表实际内容为准，不看配置项）。
///
/// 为什么以注册表为准：用户可能用别的工具（任务管理器「启动」页、
/// CCleaner 之类）把它关了，那些工具只删注册表、不会改我们的 config.toml。
/// 如果只信配置，设置页会显示"开着"但实际不会自启，比不知道更糟。
#[cfg(windows)]
pub fn auto_start_enabled() -> bool {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ};

    let sub = wide("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
    let name = wide(AUTO_START_VALUE);
    let mut size: u32 = 0;

    unsafe {
        // 第一次只问长度；返回值不是 ERROR_SUCCESS 就说明这一项不存在。
        let rc = RegGetValueW(
            HKEY_CURRENT_USER,
            sub.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut size,
        );
        rc == 0 && size > 2
    }
}

/// 写 / 删自启动项。`None` = 失败原因，`Some(())` = 成功。
///
/// 只动 `HKCU`，不需要管理员权限。
#[cfg(windows)]
pub fn set_auto_start(on: bool) -> Result<(), String> {
    use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
        KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ,
    };

    let sub = wide("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
    let name = wide(AUTO_START_VALUE);

    unsafe {
        let mut key: HKEY = std::ptr::null_mut();
        let rc = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            sub.as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            std::ptr::null(),
            &mut key,
            std::ptr::null_mut(),
        );
        if rc != 0 {
            return Err(format!(
                "打不开注册表 Run 项（错误码 {rc}）"
            ));
        }

        let result = if on {
            let Some(cmd) = auto_start_command() else {
                RegCloseKey(key);
                return Err("拿不到本程序的路径，没法登记自启动".to_string());
            };
            // REG_SZ 要连结尾的 NUL 一起写，长度按字节算。
            let data = wide(&cmd);
            let bytes = data.len() * std::mem::size_of::<u16>();
            let rc = RegSetValueExW(
                key,
                name.as_ptr(),
                0,
                REG_SZ,
                data.as_ptr() as *const u8,
                bytes as u32,
            );
            if rc == 0 {
                Ok(())
            } else {
                Err(format!("写自启动项失败（错误码 {rc}）"))
            }
        } else {
            let rc = RegDeleteValueW(key, name.as_ptr());
            // 本来就没有这一项也算成功 —— 用户要的是"结果是关的"。
            if rc == 0 || rc == ERROR_FILE_NOT_FOUND {
                Ok(())
            } else {
                Err(format!("删自启动项失败（错误码 {rc}）"))
            }
        };

        RegCloseKey(key);
        result
    }
}

// ── macOS：LaunchAgent ──
//
// macOS 上没有注册表那一套。用户级开机自启的标准做法是往
// `~/Library/LaunchAgents/` 放一个 plist，登录时 launchd 会把里面的程序
// 拉起来。不需要管理员权限，也不用 `sudo launchctl`。
//
// 为什么不用 `SMAppService`（macOS 13+ 的官方新 API）：那是 ObjC 接口，
// 要在 Rust 里手写 objc 消息发送，而且 `register()` 是否成功依赖应用被
// 用户手动「登录项」里点过确认 —— 报错路径比 plist 复杂得多。plist 的
// 代价只是"改完要等下次登录才生效"，对下载器完全够用。

#[cfg(target_os = "macos")]
const LAUNCH_AGENT_LABEL: &str = "com.kralisxc.adl";

#[cfg(target_os = "macos")]
fn launch_agent_plist() -> Option<std::path::PathBuf> {
    let home = std::env::var("HOME").ok()?;
    Some(
        std::path::PathBuf::from(home)
            .join("Library/LaunchAgents")
            .join(format!("{LAUNCH_AGENT_LABEL}.plist")),
    )
}

/// macOS：`~/Library/LaunchAgents/com.kralisxc.adl.plist` 在不在。
#[cfg(target_os = "macos")]
pub fn auto_start_enabled() -> bool {
    launch_agent_plist().map(|p| p.exists()).unwrap_or(false)
}

/// macOS：写 / 删 LaunchAgent plist。
///
/// 只写文件、不调 `launchctl`：`launchctl bootstrap` 的参数是
/// `gui/<uid>/<label>`，拼错会静默失败，而它成功与否并不影响"下次登录
/// 会不会自启"这件事。用户的诉求是"开机自动跑"，那个由 launchd 读
/// `RunAtLoad` 保证。
#[cfg(target_os = "macos")]
pub fn set_auto_start(on: bool) -> Result<(), String> {
    let path = launch_agent_plist().ok_or_else(|| "取不到 HOME 目录".to_string())?;

    if !on {
        return match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            // 本来就没有也算成功 —— 用户要的是"结果是关的"。
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("删不掉自启动项 {}：{e}", path.display())),
        };
    }

    let exe = std::env::current_exe().map_err(|e| format!("拿不到本程序的路径：{e}"))?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("建不了 {}：{e}", dir.display()))?;
    }
    // `--auto-start` 让主程序知道"这次是开机拉起来的"：默认缩到菜单栏
    // 后台跑，不把窗口盖到脸上（与 Windows 那侧同一套语义）。
    //
    // 🔴 路径里有空格（`/Applications/ADL 下载器.app/...`）也不能加引号：
    //    plist 的 `<string>` 是"一个参数"，引号会变成参数的一部分。
    let text = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{LAUNCH_AGENT_LABEL}</string>
	<key>ProgramArguments</key>
	<array>
		<string>{exe}</string>
		<string>--auto-start</string>
	</array>
	<key>RunAtLoad</key>
	<true/>
</dict>
</plist>
"#,
        exe = exe.display()
    );
    std::fs::write(&path, text).map_err(|e| format!("写不了 {}：{e}", path.display()))?;
    Ok(())
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn auto_start_enabled() -> bool {
    false
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn set_auto_start(_on: bool) -> Result<(), String> {
    Err("这个平台还没有实现开机自启动".to_string())
}

/// 本次是不是被开机自启动拉起的（`--auto-start`）。
///
/// 用于决定要不要"静默起"：开机那次不该把主窗口盖到用户脸上。
pub fn launched_by_auto_start() -> bool {
    std::env::args().any(|a| a == "--auto-start")
}

/// 把主窗口从「最小化 / 隐藏」状态强行捞出来（Windows）。
///
/// 为什么不能只发 `ViewportCommand::Visible(true)` + `Minimized(false)`：
/// 那两条最终落到 winit 的 `set_minimized`（`winit-0.30.13/src/platform_impl/
/// windows/window.rs:650-665`），它先把内部 flag 设成*当前实际*状态（把差异吞掉），
/// 再设成目标值；`window_state.rs:372-380` 只在 flag 真的变化时才
/// `ShowWindow(SW_RESTORE)`。我们这个无边框窗口被用户最小化后，winit 记的状态
/// 和 Windows 实际状态常常对不上，于是命令发了、`App::logic` 也确实跑了
/// （startup.log 里有 `[tray] 双击托盘：唤醒主窗口`），窗口却仍 `IsIconic()==TRUE`、
/// 位置停在 `(-21333,-21333)` —— 用户看到的就是"双击没反应"。
///
/// 所以这里绕开 egui/winit，直接对 HWND 调 `ShowWindow(SW_RESTORE)`。
/// 仍然保留 egui 那三条命令：winit 内部状态得同步，否则下次它自己发
/// `SW_MINIMIZE` 时会因为"觉得已经是最小化"而什么都不做。
#[cfg(windows)]
pub fn force_show_main_window() {
    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetClassNameW, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible,
        SetForegroundWindow, ShowWindow, SW_RESTORE, SW_SHOW,
    };

    struct Ctx {
        pid: u32,
        found: Option<HWND>,
    }

    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> i32 {
        let ctx = &mut *(lparam as *mut Ctx);
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid != ctx.pid {
            return 1; // 继续找
        }
        // 只要顶层窗口，且必须是我们自己那扇主窗口：
        // 托盘那边还有一个 `tray_icon_app`、winit 另有一个
        // `Winit Thread Event Target`（22×22），按类名/标题排除。
        let mut cls = [0u16; 64];
        let n = GetClassNameW(hwnd, cls.as_mut_ptr(), cls.len() as i32);
        let class = String::from_utf16_lossy(&cls[..n.max(0) as usize]);
        let mut title = [0u16; 128];
        let m = GetWindowTextW(hwnd, title.as_mut_ptr(), title.len() as i32);
        let text = String::from_utf16_lossy(&title[..m.max(0) as usize]);

        if class == "Window Class" && text == "ADL 下载器" {
            ctx.found = Some(hwnd);
            return 0; // 找到了，停止枚举
        }
        let _ = IsWindowVisible(hwnd);
        1
    }

    let mut ctx = Ctx {
        pid: std::process::id(),
        found: None,
    };
    unsafe {
        EnumWindows(Some(cb), &mut ctx as *mut Ctx as LPARAM);
        match ctx.found {
            Some(hwnd) => {
                // 顺序重要：SW_RESTORE 会同时做"取消最小化 + 显示 + 激活"，
                // 再补一次 SW_SHOW 兜住"只是被 Visible(false) 藏起来"的情况。
                let a = ShowWindow(hwnd, SW_RESTORE);
                let b = ShowWindow(hwnd, SW_SHOW);
                let c = SetForegroundWindow(hwnd);
                crate::logfile::log(&format!(
                    "[tray] force_show: hwnd={hwnd:?} restore={a} show={b} fg={c}"
                ));
            }
            None => crate::logfile::log("[tray] force_show: 没找到主窗口"),
        }
    }
}

// ── macOS：`open` 自己那份 .app ──
//
// macOS 上没有 HWND 可摸。最小化 / 隐藏的窗口要靠 AppKit 的
// `-[NSApplication unhide:]` + `activateIgnoringOtherApps:` 才能回来，而那
// 是 ObjC 消息，得引 `objc2` 或手写 `objc_msgSend` 调用。这里退一步用
// LaunchServices：`open <自己的 .app>` 对**已经在跑**的 app 就等价于
// "取消隐藏 + 提到前面"，正好是我们要的语义，而且零依赖。
//
// 🔴 必须找到 `.app` 那一层：`current_exe()` 是
//    `.../ADL.app/Contents/MacOS/adl-gui`，直接 `open` 这个二进制会另起一个
//    进程（单实例锁会把它挡掉，但用户什么都看不到）。
#[cfg(target_os = "macos")]
pub fn force_show_main_window() {
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(_) => return,
    };
    // 从可执行文件往上找第一个以 .app 结尾的祖先。
    let mut app = None;
    for anc in exe.ancestors() {
        if anc.extension().and_then(|e| e.to_str()) == Some("app") {
            app = Some(anc.to_path_buf());
            break;
        }
    }
    match app {
        Some(path) => {
            let _ = std::process::Command::new("open")
                .arg(&path)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
            crate::logfile::log(&format!("[tray] force_show: open {}", path.display()));
        }
        // 开发时直接跑 `target/release/adl-gui`，外面没有 .app 壳。
        // 这种情形下窗口本来就在前台（终端拉起来的），不用管。
        None => crate::logfile::log("[tray] force_show: 不在 .app 里，跳过"),
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn force_show_main_window() {}

/// 主窗口现在是不是最小化状态（Windows）。
///
/// 用来判断「发的还原命令到底生效没有」。`ShowWindow` 返回非 0 只说明
/// 调用没报错，不代表窗口真的起来了 —— 实测过 `restore=24 show=24`
/// 而 `IsIconic()` 仍是 TRUE。
#[cfg(windows)]
pub fn main_window_minimized() -> bool {
    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetClassNameW, GetWindowTextW, GetWindowThreadProcessId, IsIconic,
    };

    struct Ctx {
        pid: u32,
        iconic: bool,
        found: bool,
    }

    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> i32 {
        let ctx = &mut *(lparam as *mut Ctx);
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid != ctx.pid {
            return 1;
        }
        let mut cls = [0u16; 64];
        let n = GetClassNameW(hwnd, cls.as_mut_ptr(), cls.len() as i32);
        let class = String::from_utf16_lossy(&cls[..n.max(0) as usize]);
        let mut title = [0u16; 128];
        let m = GetWindowTextW(hwnd, title.as_mut_ptr(), title.len() as i32);
        let text = String::from_utf16_lossy(&title[..m.max(0) as usize]);
        if class == "Window Class" && text == "ADL 下载器" {
            ctx.found = true;
            ctx.iconic = IsIconic(hwnd) != 0;
            return 0;
        }
        1
    }

    let mut ctx = Ctx {
        pid: std::process::id(),
        iconic: false,
        found: false,
    };
    unsafe {
        EnumWindows(Some(cb), &mut ctx as *mut Ctx as LPARAM);
    }
    ctx.iconic
}

#[cfg(not(windows))]
pub fn main_window_minimized() -> bool {
    false
}

/// 延后一点再捞窗口（Windows）。
///
/// 为什么不能同步调用：`App::logic` 里发的那几条 `ViewportCommand`
/// 是**本次逻辑跑完之后**才由 eframe 依次执行的（`glow_integration.rs:735-739`
/// 的 `viewport.process_commands`）。如果我们在 logic 里就同步
/// `ShowWindow(SW_RESTORE)`，顺序会变成「先还原 → 再让 eframe 处理
/// Visible/Minimized」，实测结果窗口又被按回最小化（startup.log 里
/// `restore=24 show=24 fg=1` 明明成功、`IsIconic()` 却仍是 TRUE）。
/// 所以挪到子线程延后执行，等 eframe 把命令都处理完再补一刀。
pub fn schedule_force_show() {
    std::thread::spawn(|| {
        // 先量一下再动手：能顺便在日志里记下"还原前到底是不是最小化"，
        // 下次再出问题不用猜是命令没发、还是发了没生效。
        let before = main_window_minimized();
        std::thread::sleep(std::time::Duration::from_millis(30));
        force_show_main_window();
        std::thread::sleep(std::time::Duration::from_millis(120));
        force_show_main_window();
        crate::logfile::log(&format!(
            "[tray] 还原结果: 之前最小化={before} 之后最小化={}",
            main_window_minimized()
        ));
    });
}

// ── adl:// 协议（浏览器扩展把 ADL 拉起来用） ───────────────────────────
//
// 用户 m24107：「如果我没开软件但是浏览器插件开了接管可以直接打开我们的软件」。
// 走自注册的 URL 协议是最省事的做法：扩展只要 `chrome.tabs.create({url:"adl://open"})`
// 就能把程序叫起来，不必知道 exe 装在哪（Web 页面无法启动本地程序，浏览器
// 只认已注册的协议）。
//
// 只写 `HKCU`：不需要管理员，也不影响别的用户。
// 🔴 绿色版 / 免安装版必须调一次才会生效 —— 安装器里会调。

/// 协议名（不含 `://`）。
///
/// Windows 靠它拼注册表路径；macOS 的同一件事写在 `Info.plist` 的
/// `CFBundleURLTypes` 里，代码里用不到 —— 但 `native_host` 与扩展侧的
/// 文案都拿它当"我们叫什么"的单一来源。
#[cfg_attr(not(windows), allow(dead_code))]
pub const URL_SCHEME: &str = "adl";

/// 这个进程是不是被浏览器（`adl://` 协议）拉起的。
///
/// 和 `--auto-start` 分开判断：被浏览器拉起时不该弹主窗口抢焦点，
/// 用户此时正在浏览器里点下载，ADL 只该在后台开好本地接口。
///
/// Windows 靠 `register_url_scheme()` 写进去的 `--from-browser` 标记；
/// macOS 没有这一层 —— LaunchServices 把 `adl://open` **当成参数**传给
/// 应用（`argv[1] == "adl://open"`），所以那边判参数前缀。
pub fn launched_by_browser() -> bool {
    // `std::env::args()` 的迭代器不能 clone（`Skip<Args>` 没实现 Clone），
    // 先收成 Vec 再判两遍。
    let args: Vec<String> = std::env::args().skip(1).collect();
    args.iter().any(|a| a == "--from-browser") || args.iter().any(|a| a.starts_with("adl://"))
}

#[cfg(windows)]
pub fn url_scheme_registered() -> bool {
    use windows_sys::Win32::System::Registry::{
        RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ,
    };
    let sub = wide(&format!("Software\\Classes\\{}", URL_SCHEME));
    let mut size = 0u32;
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            sub.as_ptr(),
            std::ptr::null(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut size,
        )
    };
    rc == 0 && size > 2
}

/// 让 Edge 别为 `adl://` 弹「此站点正在尝试打开 ADL 下载器」。
///
/// 用户 m30744：「还有就是没开软件的时候会这样弹，不能直接开软件吗？」——
/// 那个确认框是 Chromium 的外部协议拦截，不是我们画的，用户点了也没法「记住」。
///
/// 官方给的出口是 Edge 策略 [`AutoLaunchProtocolsFromOrigins`][p]：列出
/// 「哪些源可以无提示地拉起哪些协议」。写 `HKCU\Software\Policies\Microsoft\Edge`，
/// 不需要管理员，也不影响别的用户。
///
/// [p]: https://learn.microsoft.com/deployedge/microsoft-edge-policies/autolaunchprotocolsfromorigins
///
/// 只放行扩展自己的源（`chrome-extension://<id>`），不给 `*` —— 那等于允许任何
/// 网页把我们的程序拉起来。已知两个 id：商店版和开发者模式加载的解压版
/// （解压版的 id 由路径哈希算出来，换目录会变，所以两个都写）。
///
/// 幂等：已有的策略值会被解析后合并，只替换 `protocol == "adl"` 那一条，
/// 别的软件写的协议规则原样保留。
#[cfg(windows)]
pub fn register_edge_autolaunch(ext_ids: &[&str]) -> Result<(), String> {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegSetValueExW, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE,
        REG_OPTION_NON_VOLATILE, REG_SZ,
    };

    let origins: Vec<String> = ext_ids
        .iter()
        .filter(|s| !s.trim().is_empty())
        .map(|s| format!("chrome-extension://{s}"))
        .collect();
    if origins.is_empty() {
        return Ok(());
    }

    let sub = wide("Software\\Policies\\Microsoft\\Edge");
    let name = wide("AutoLaunchProtocolsFromOrigins");

    // 先读现有值：别人（或我们上一版）可能已经写过别的协议规则，
    // 整个覆盖掉等于悄悄改别人的策略。
    let mut existing: Vec<serde_json::Value> = Vec::new();
    {
        use windows_sys::Win32::System::Registry::RegGetValueW;
        let mut size = 0u32;
        let rc = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                sub.as_ptr(),
                name.as_ptr(),
                REG_SZ,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut size,
            )
        };
        if rc == 0 && size >= 4 {
            let mut buf = vec![0u8; size as usize];
            let rc2 = unsafe {
                RegGetValueW(
                    HKEY_CURRENT_USER,
                    sub.as_ptr(),
                    name.as_ptr(),
                    REG_SZ,
                    std::ptr::null_mut(),
                    buf.as_mut_ptr() as *mut c_void,
                    &mut size,
                )
            };
            if rc2 == 0 {
                let u16s: Vec<u16> = buf
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .take_while(|&c| c != 0)
                    .collect();
                let text = String::from_utf16_lossy(&u16s);
                if let Ok(serde_json::Value::Array(arr)) =
                    serde_json::from_str::<serde_json::Value>(text.trim())
                {
                    existing = arr;
                }
            }
        }
    }

    let kept: Vec<serde_json::Value> = existing
        .into_iter()
        .filter(|v| v.get("protocol").and_then(|p| p.as_str()) != Some(URL_SCHEME))
        .collect();
    let mut list = kept;
    list.push(serde_json::json!({
        "protocol": URL_SCHEME,
        "allowed_origins": origins,
    }));
    let json = serde_json::Value::Array(list).to_string();

    let mut key = std::ptr::null_mut();
    let rc = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            sub.as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_READ | KEY_WRITE,
            std::ptr::null(),
            &mut key,
            std::ptr::null_mut(),
        )
    };
    if rc != 0 {
        return Err(format!("建不了 Edge 策略项（错误码 {rc}）"));
    }
    let data = wide(&json);
    let bytes = data.len() * std::mem::size_of::<u16>();
    let rc2 = unsafe {
        RegSetValueExW(
            key,
            name.as_ptr(),
            0,
            REG_SZ,
            data.as_ptr() as *const u8,
            bytes as u32,
        )
    };
    unsafe { RegCloseKey(key) };
    if rc2 != 0 {
        return Err(format!("写 Edge 自动放行策略失败（错误码 {rc2}）"));
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn register_edge_autolaunch(_ext_ids: &[&str]) -> Result<(), String> {
    Ok(())
}

/// 把原生消息宿主的清单文件放好，并在注册表里登记。
///
/// 用户 m30744 要的是「没开软件时点下载能直接开，不要弹那个确认框」。走
/// `adl://` 一定弹（Chromium 的外链拦截，且不给"记住"），而 Edge 的免确认
/// 策略写在 `HKCU\Software\Policies` —— 本机那一支对当前用户是只读的（只有
/// `ReadKey`，写入返回错误码 5），主程序又是零 UAC，写不了。
///
/// 所以改走 native messaging：扩展 `chrome.runtime.connectNative("com.kralisxc.adl")`
/// 直接和本地 exe 开管道，不经过任何协议对话框。这也是 IDM 插件从来不会弹窗
/// 的原因（`manifest.json` 里就带着 `nativeMessaging` 权限）。
///
/// 要做两件事：
/// 1. 生成 `<data>\native-host\com.kralisxc.adl.json` 清单（`path` 指向自己的 exe）；
/// 2. 在 `HKCU\Software\Microsoft\Edge\NativeMessagingHosts\<名字>` 里写一个
///    默认值指向那份清单 —— 这一支**不需要管理员**（实测可写）。
///
/// 幂等：清单内容一样、注册表值一样就什么都不做。
#[cfg(windows)]
pub fn register_native_host(name: &str) -> Result<(), String> {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegSetValueExW, HKEY_CURRENT_USER, KEY_WRITE,
        REG_OPTION_NON_VOLATILE, REG_SZ,
    };

    let exe = std::env::current_exe()
        .map_err(|e| format!("拿不到自己的路径: {e}"))?
        .display()
        .to_string();

    // 清单放数据目录（exe 同级的 data\），跟着程序走，卸载时随 data 一起留着也无害。
    let dir = adl_app::config::app_data_dir().join("native-host");
    std::fs::create_dir_all(&dir).map_err(|e| format!("建不了 {}: {e}", dir.display()))?;
    let manifest_path = dir.join(format!("{name}.json"));

    // `allowed_origins` 必须精确列出扩展的源，不能用通配。
    //
    // 🔴 解压版扩展的 id 是**按路径算出来的**（见 `unpacked_extension_id`），
    // 所以不能只写死两个已知 id：同一个扩展放在 Windows 的 `dist\ADL\` 和放在
    // mac 的 `.app` 里，算出来是两串完全不同的东西。这里每次启动都按**当前**
    // 实际路径重算一遍，用户换目录 / 换系统都能接上。
    let origins = native_host_origins();
    let manifest = serde_json::json!({
        "name": name,
        "description": "ADL 下载器原生消息宿主",
        "path": exe,
        "type": "stdio",
        "allowed_origins": origins
    });
    let text = serde_json::to_string_pretty(&manifest)
        .map_err(|e| format!("序列化清单失败: {e}"))?;
    let existing = std::fs::read_to_string(&manifest_path).unwrap_or_default();
    if existing != text {
        std::fs::write(&manifest_path, &text)
            .map_err(|e| format!("写不了 {}: {e}", manifest_path.display()))?;
    }

    // 每个 Chromium 系浏览器都从自己名下的注册表项里找原生宿主，清单文件
    // 只有一份，注册项要逐家写。
    //
    // 原来只写了 Edge。用户 m53167 问「不用 Edge 的默认浏览器怎么接管」，
    // 那问题不止在 mac —— Windows 上把 Chrome 设成默认浏览器的人一样接不上。
    // 这几家（Brave / Vivaldi / Chromium）的项名是厂商自己固定的，写下去
    // 没装的浏览器只是留了个没人读的注册表项，无害。
    const VENDORS: [&str; 6] = [
        "Microsoft\\Edge",
        "Google\\Chrome",
        "Chromium",
        "BraveSoftware\\Brave-Browser",
        "Vivaldi",
        "Arc",
    ];
    let manifest_text = manifest_path.display().to_string();
    let data = wide(&manifest_text);
    let bytes = data.len() * std::mem::size_of::<u16>();
    let mut wrote = 0usize;
    let mut last_err = String::new();
    for vendor in VENDORS {
        let sub = wide(&format!(
            "Software\\{vendor}\\NativeMessagingHosts\\{name}"
        ));
        let mut key = std::ptr::null_mut();
        let rc = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                sub.as_ptr(),
                0,
                std::ptr::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE,
                std::ptr::null(),
                &mut key,
                std::ptr::null_mut(),
            )
        };
        if rc != 0 {
            last_err = format!("建不了原生宿主注册项（{vendor}，错误码 {rc}）");
            continue;
        }
        let rc2 = unsafe {
            RegSetValueExW(
                key,
                std::ptr::null(),
                0,
                REG_SZ,
                data.as_ptr() as *const u8,
                bytes as u32,
            )
        };
        unsafe { RegCloseKey(key) };
        if rc2 != 0 {
            last_err = format!("写原生宿主注册值失败（{vendor}，错误码 {rc2}）");
            continue;
        }
        wrote += 1;
    }
    if wrote == 0 {
        // 一家都没写成才是真失败；至少 Edge 那项一定要通（Edge 是 Windows
        // 自带浏览器，项一定建得出来）。
        return Err(if last_err.is_empty() {
            "没能给任何浏览器注册原生宿主".to_string()
        } else {
            last_err
        });
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub fn register_native_host(name: &str) -> Result<(), String> {
    // macOS 没有注册表那一套：原生消息宿主就是"某个固定目录下的一个 json"，
    // 浏览器启动时自己去那个目录找。
    //    Edge / Chrome：~/Library/Application Support/<厂商>/NativeMessagingHosts/
    // 清单内容里的 `path` 也必须指向包里的那个可执行文件 —— Chromium 系不认
    // .app 里的相对路径，得给绝对路径。
    let exe = std::env::current_exe()
        .map_err(|e| format!("拿不到自己的路径: {e}"))?
        .display()
        .to_string();
    let manifest = serde_json::json!({
        "name": name,
        "description": "ADL 下载器原生消息宿主",
        "path": exe,
        "type": "stdio",
        // 🔴 这里的 id 与 Windows 那份**不是同一串**：解压版扩展的 id 是按
        // 扩展目录路径算 SHA-256 得来的（`unpacked_extension_id`），mac 上
        // 路径是 `/Applications/ADL.app/Contents/Resources/browser-extension`，
        // 算出来完全是另一个。写死 Windows 那串等于 mac 永远接不上。
        "allowed_origins": native_host_origins()
    });
    let text = serde_json::to_string_pretty(&manifest)
        .map_err(|e| format!("序列化清单失败: {e}"))?;

    let home = std::env::var("HOME").map_err(|_| "取不到 HOME".to_string())?;
    let support = std::path::PathBuf::from(home).join("Library/Application Support");
    // 每个 Chromium 系浏览器各有自己的目录，清单内容完全一样。
    //
    // 用户 m53167：「如果 mac 用户用的不是 edge 用的是默认浏览器呢，这个怎么
    // 接管？」—— 那些能跑同一个扩展的浏览器（Chrome / Brave / Vivaldi / Arc
    // / Chromium）就在这里逐个铺一遍，谁装了谁就能接上；没装的那个目录建不
    // 出来是正常的，不算失败。
    //
    // Safari 不在这个名单里，也**不能**加：它不支持 nativeMessaging，也没有
    // `downloads` 命名空间。用户 m56544 试过一整轮（另写一份 Safari 清单 +
    // 页面层拦链接 + `adl://` 兜底）之后决定不做了 —— 见设置页那段说明。
    const VENDORS: [&str; 6] = [
        "Microsoft Edge",
        "Google/Chrome",
        "Chromium",
        "BraveSoftware/Brave-Browser",
        "Vivaldi",
        "Arc",
    ];
    let mut wrote = 0usize;
    let mut last_err = String::new();
    for vendor in VENDORS {
        let dir = support.join(vendor).join("NativeMessagingHosts");
        if std::fs::create_dir_all(&dir).is_err() {
            continue;
        }
        let path = dir.join(format!("{name}.json"));
        match std::fs::write(&path, &text) {
            Ok(()) => wrote += 1,
            Err(e) => last_err = format!("写不了 {}: {e}", path.display()),
        }
    }
    if wrote == 0 {
        return Err(if last_err.is_empty() {
            "没找到 Edge/Chrome 的用户目录，跳过原生消息宿主".to_string()
        } else {
            last_err
        });
    }
    Ok(())
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn register_native_host(_name: &str) -> Result<(), String> {
    Err("这个平台还没有实现原生消息宿主注册".to_string())
}

/// 把 `adl://` 注册到当前用户（写 `HKCU\Software\Classes\adl`）。
///
/// 幂等：已注册成同一个 exe 就直接返回 Ok，不重复写。
#[cfg(windows)]
pub fn register_url_scheme() -> Result<(), String> {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegSetValueExW, HKEY_CURRENT_USER, KEY_WRITE,
        REG_OPTION_NON_VOLATILE, REG_SZ,
    };

    let exe = std::env::current_exe()
        .map_err(|e| format!("拿不到自己的路径: {e}"))?
        .display()
        .to_string();
    // %1 会被 shell 替换成实际 URL；不加引号的话带空格的路径会被拆开。
    let cmd = format!("\"{exe}\" --from-browser \"%1\"");

    // 已经指对了就不动注册表（省一次写，也少一次被安全软件拦的机会）。
    if url_scheme_registered() {
        if let Some(cur) = scheme_command() {
            if cur == cmd {
                return Ok(());
            }
        }
    }

    let root = wide(&format!("Software\\Classes\\{}", URL_SCHEME));
    let mut key = std::ptr::null_mut();
    let rc = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            root.as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            std::ptr::null(),
            &mut key,
            std::ptr::null_mut(),
        )
    };
    if rc != 0 {
        return Err(format!("建不了 adl:// 的注册表项（错误码 {rc}）"));
    }

    // 1) 标记这是个 URL 协议（值为空字符串）
    let url_protocol = wide("URL Protocol");
    unsafe {
        RegSetValueExW(
            key,
            url_protocol.as_ptr(),
            0,
            REG_SZ,
            b"\0".as_ptr(),
            2,
        );
    }

    // 2) shell\open\command = "exe" --from-browser "%1"
    let cmd_key_path = wide(&format!(
        "Software\\Classes\\{}\\shell\\open\\command",
        URL_SCHEME
    ));
    let mut cmd_key = std::ptr::null_mut();
    let rc2 = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            cmd_key_path.as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            std::ptr::null(),
            &mut cmd_key,
            std::ptr::null_mut(),
        )
    };
    let result = if rc2 != 0 {
        Err(format!("建不了 adl:// 的 command 项（错误码 {rc2}）"))
    } else {
        let data = wide(&cmd);
        let bytes = data.len() * std::mem::size_of::<u16>();
        let rc3 = unsafe {
            RegSetValueExW(
                cmd_key,
                std::ptr::null(),
                0,
                REG_SZ,
                data.as_ptr() as *const u8,
                bytes as u32,
            )
        };
        if rc3 == 0 {
            Ok(())
        } else {
            Err(format!("写 adl:// 的启动命令失败（错误码 {rc3}）"))
        }
    };

    unsafe {
        RegCloseKey(cmd_key);
        RegCloseKey(key);
    }
    result
}

/// 读回当前注册的启动命令（用于判断要不要重写）。
#[cfg(windows)]
fn scheme_command() -> Option<String> {
    use windows_sys::Win32::System::Registry::{
        RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ,
    };
    let sub = wide(&format!(
        "Software\\Classes\\{}\\shell\\open\\command",
        URL_SCHEME
    ));
    let mut size = 0u32;
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            sub.as_ptr(),
            std::ptr::null(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut size,
        )
    };
    if rc != 0 || size < 4 {
        return None;
    }
    let mut buf = vec![0u16; (size as usize) / 2 + 1];
    let rc2 = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            sub.as_ptr(),
            std::ptr::null(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr() as *mut core::ffi::c_void,
            &mut size,
        )
    };
    if rc2 != 0 {
        return None;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..end]))
}

#[cfg(target_os = "macos")]
pub fn url_scheme_registered() -> bool {
    // macOS 上 `adl://` 不是靠运行时写注册表登记的：它写在 `Info.plist` 的
    // `CFBundleURLTypes` 里，LaunchServices 在应用被打开（或拖进「应用程序」）
    // 时自动登记。所以这里恒为 true —— 报 false 会让 main 每次启动都试一遍
    // `register_url_scheme()`，白写一行失败日志。
    true
}

#[cfg(target_os = "macos")]
pub fn register_url_scheme() -> Result<(), String> {
    // 见上：Info.plist 已经声明了，这里没有可做的事。
    Ok(())
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn url_scheme_registered() -> bool {
    false
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn register_url_scheme() -> Result<(), String> {
    Err("这个平台还没有实现 adl:// 协议注册".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 解压版扩展 id 的算法必须与 Chromium 逐字节一致，否则原生消息宿主
    /// 的 `allowed_origins` 对不上，浏览器直接拒绝建管道 —— 而且报错发生在
    /// 浏览器侧，我们这边什么都看不到，只能靠这个测试钉住。
    ///
    /// 两边的期望值都是在真机上抓出来的：Windows 那串是浏览器
    /// `edge://extensions` 里显示的 id，mac 那串由 `probe/eid.py` 按
    /// POSIX 分支算出来（mac 上编码是 UTF-8）。
    #[test]
    fn unpacked_extension_id_matches_chromium() {
        // Windows：路径按 UTF-16-LE 喂给 SHA-256。
        #[cfg(windows)]
        {
            let p = std::path::Path::new(r"E:\ADL\dist\ADL\browser-extension");
            assert_eq!(
                unpacked_extension_id(p).as_deref(),
                Some("ejmemccpkfeigjnlfljlkcmmecpnadjn"),
                "Windows 上必须用 UTF-16-LE 的字节算，用 UTF-8 会得到 dfhehpel…"
            );
        }
        // macOS / Linux：路径按 UTF-8 喂给 SHA-256。
        #[cfg(not(windows))]
        {
            let p = std::path::Path::new(
                "/Applications/ADL.app/Contents/Resources/browser-extension",
            );
            assert_eq!(
                unpacked_extension_id(p).as_deref(),
                Some("kblcfgeiofehapadjhkapmlhamlobcpf")
            );
        }
    }

    /// 结尾斜杠不能影响结果：用户手填路径、或 `Path::join` 出来带尾斜杠，
    /// 都得算出同一个 id，否则同一个扩展装两遍会是两个身份。
    #[test]
    fn unpacked_extension_id_ignores_trailing_separator() {
        #[cfg(windows)]
        let (a, b) = (
            std::path::Path::new(r"E:\ADL\dist\ADL\browser-extension"),
            std::path::Path::new(r"E:\ADL\dist\ADL\browser-extension\"),
        );
        #[cfg(not(windows))]
        let (a, b) = (
            std::path::Path::new("/Applications/ADL.app"),
            std::path::Path::new("/Applications/ADL.app/"),
        );
        assert_eq!(unpacked_extension_id(a), unpacked_extension_id(b));
    }

    /// 空目录名不该算出 id（返回 None 让调用方跳过），而不是给一串
    /// SHA-256 空输入的固定结果 —— 那个 id 谁都对不上，纯属噪声。
    #[test]
    fn unpacked_extension_id_rejects_empty() {
        assert_eq!(unpacked_extension_id(std::path::Path::new("")), None);
    }

    /// `allowed_origins` 里商店 id 与历史 id 必须在，解压版 id 追加在后面
    /// 且不重复。清单里少一条商店 id 就等于让装了商店版的用户接管失败。
    #[test]
    fn native_host_origins_keeps_store_ids() {
        let v = native_host_origins();
        assert!(v
            .iter()
            .any(|o| o.contains("ojmgmjjeikafpmldfmlebakickaknmoe")));
        assert!(v
            .iter()
            .any(|o| o.contains("ejmemccpkfeigjnlfljlkcmmecpnadjn")));
        // 每条都以 chrome-extension:// 开头、以 / 结尾 —— Chromium 认这个格式。
        for o in &v {
            assert!(o.starts_with("chrome-extension://"), "{o}");
            assert!(o.ends_with('/'), "{o}");
        }
        // 去重：同一个 id 出现两次浏览器不会报错，但说明拼接逻辑有 bug。
        let mut sorted = v.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), v.len(), "allowed_origins 里有重复项: {v:?}");
    }

    #[test]
    fn low_power_only_for_known_battery_or_energy_saver() {
        // 取不到状态、或明确插电且没开节能：保持全速动画节奏。
        assert!(!PowerStatus::default().low_power());
        assert!(!PowerStatus {
            known: true,
            on_ac: true,
            battery_percent: Some(80),
            battery_saver: false,
        }
        .low_power());
        // 电池供电，或插电但系统开了节能模式：都进入省电节奏。
        assert!(PowerStatus {
            known: true,
            on_ac: false,
            battery_percent: Some(55),
            battery_saver: false,
        }
        .low_power());
        assert!(PowerStatus {
            known: true,
            on_ac: true,
            battery_percent: Some(80),
            battery_saver: true,
        }
        .low_power());
    }

    #[cfg(windows)]
    #[test]
    fn windows_relaunch_argument_quoting_preserves_spaces_and_quotes() {
        assert_eq!(quote_windows_arg("--wait-lock"), "--wait-lock");
        assert_eq!(quote_windows_arg("C:\\a b\\c.zip"), "\"C:\\a b\\c.zip\"");
        assert_eq!(quote_windows_arg("a\"b"), "\"a\\\"b\"");
        assert_eq!(quote_windows_arg("C:\\dir with space\\"), "\"C:\\dir with space\\\\\"");
    }
}
