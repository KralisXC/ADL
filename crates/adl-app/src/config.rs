//! 配置文件（TOML）。
//!
//! 全部数据都在 **exe 同级的 `data/`**，只有「默认下载目录」跟着系统的
//! 「下载」文件夹走（用户 m21598）。取 exe 失败才退回旧的
//! `%LOCALAPPDATA%\ADL` / `$HOME/.local/share/adl`。
//!
//! 另外兼容两种历史位置：exe 同级的 `config.toml`（早期便携模式，存在就用它）
//! 和 `data/config.toml`。
//!
//! 命令行显式给出的参数总是覆盖配置里的同名项。

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// 主配置里每个插件只写一小段（开关等），详细设置在各自的
/// `data/plugin-settings/<id>.json` 里，避免主配置膨胀。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginCfg {
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

impl Default for PluginCfg {
    fn default() -> Self {
        Self { enabled: true }
    }
}

/// 应用数据目录（配置、历史、任务表、消息、插件设置、缓存、更新包都放这）。
///
/// 位置是 **exe 同级的 `data/`**。用户 m21598：「除了默认下载位置是放在
/// win 自动那边，其他的数据全都放我们自己的文件夹里面。」
///
/// 之前是 `%LOCALAPPDATA%\ADL`，问题有三个：
/// 1. 用户找不到——程序装在 D 盘/E 盘，数据却飞到 C 盘用户目录里；
/// 2. 绿色版拷走就丢配置，卸载也留一地垃圾；
/// 3. 某些环境下往用户目录写会被拦（`os error 5`），而这跟"下载器"本身
///    没关系，用户只会觉得软件坏了。
///
/// 但装在 `C:\Program Files` 这类地方时 exe 目录是只读的（非管理员写不进去），
/// 所以这里**先探一下能不能写**：能写就用 `data/`，不能写才退回旧的
/// `%LOCALAPPDATA%\ADL`。探测结果缓存住，不用每次调用都建文件。
pub fn app_data_dir() -> PathBuf {
    static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        // 🔴 macOS 上**不走** exe 同级：可执行文件在 `ADL.app/Contents/MacOS/`
        // 里，往里写数据有两个坏处 ——
        //   1. 那层目录属于应用包，用户从 Finder 里拖走/替换 .app 时整个
        //      `data/` 会跟着丢；
        //   2. 包里多出文件会让代码签名失效，改了签名的 app 下次启动可能被
        //      Gatekeeper 拒掉。
        // 平台习惯就是 `~/Library/Application Support/<应用名>`，跟着它走。
        #[cfg(target_os = "macos")]
        {
            if let Ok(home) = std::env::var("HOME") {
                if !home.trim().is_empty() {
                    return PathBuf::from(home)
                        .join("Library")
                        .join("Application Support")
                        .join("ADL");
                }
            }
            return std::env::temp_dir().join("ADL");
        }
        #[cfg(not(target_os = "macos"))]
        {
            if let Ok(exe) = std::env::current_exe() {
                if let Some(dir) = exe.parent() {
                    let own = dir.join("data");
                    if dir_writable(&own) {
                        return own;
                    }
                    eprintln!(
                        "提示：{} 写不进去，数据改放用户目录（绿色版请放到有写权限的文件夹）",
                        own.display()
                    );
                }
            }
            if let Ok(p) = std::env::var("LOCALAPPDATA") {
                if !p.trim().is_empty() {
                    return PathBuf::from(p).join("ADL");
                }
            }
            if let Ok(home) = std::env::var("HOME") {
                if !home.trim().is_empty() {
                    return PathBuf::from(home).join(".local").join("share").join("adl");
                }
            }
            std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
        }
    })
    .clone()
}

/// 这个目录能不能写（不存在就先建）。用一个探针文件实测，
/// 而不是只看 ACL —— 有 Deny ACE、只读卷、OneDrive 占位文件这些
/// 光看权限位判断不出来的情况太多了。
///
/// 只有非 macOS 的 `app_data_dir()` 会用它（那边要判断"能不能写在 exe
/// 旁边"）；macOS 直接走 `~/Library/Application Support`，不需要探测。
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn dir_writable(dir: &std::path::Path) -> bool {
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    let probe = dir.join(".adl-write-probe");
    let ok = std::fs::write(&probe, b"1").is_ok();
    let _ = std::fs::remove_file(&probe);
    ok
}

/// 系统默认的「下载」文件夹。
///
/// 之所以要问系统而不是硬拼 `$HOME/Downloads`：Windows 上这个目录是可以被
/// 用户（或被 OneDrive / 某些优化工具）搬到别处的，注册表里存着真实路径；
/// 硬拼出来的 `C:\Users\x\Downloads` 可能指向一个已经不用的空目录。
///
/// 拿不到就返回 `None`，由调用方回退到 `.`（当前目录）。
pub fn system_download_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Shell::{
            FOLDERID_Downloads, KF_FLAG_DEFAULT, SHGetKnownFolderPath,
        };
        let mut ptr: *mut u16 = std::ptr::null_mut();
        // SAFETY: SHGetKnownFolderPath 成功时把 CoTaskMem 分配的字符串写进 ptr，
        // 失败时不动它（我们预先置空，失败直接返回）。
        let hr = unsafe {
            SHGetKnownFolderPath(&FOLDERID_Downloads, KF_FLAG_DEFAULT as u32, std::ptr::null_mut(), &mut ptr)
        };
        if hr < 0 || ptr.is_null() {
            return None;
        }
        let mut len = 0usize;
        // SAFETY: 系统保证这是以 0 结尾的宽字符串。
        unsafe {
            while *ptr.add(len) != 0 {
                len += 1;
            }
        }
        // SAFETY: 上面已量出长度，只读这一段。
        let s = unsafe { String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len)) };
        // SAFETY: 这个 PIDL/字符串是 COM 分配器给的，必须还给 CoTaskMemFree。
        unsafe { windows_sys::Win32::System::Com::CoTaskMemFree(ptr as *const core::ffi::c_void) };
        if s.trim().is_empty() {
            return None;
        }
        return Some(PathBuf::from(s));
    }
    #[cfg(not(windows))]
    {
        let home = std::env::var("HOME").ok().filter(|h| !h.trim().is_empty())?;
        let home = PathBuf::from(home);
        #[cfg(target_os = "linux")]
        {
            // freedesktop 标准：~/.config/user-dirs.dirs 里 XDG_DOWNLOAD_DIR="$HOME/下载"
            if let Ok(text) = std::fs::read_to_string(home.join(".config/user-dirs.dirs")) {
                for line in text.lines() {
                    let line = line.trim();
                    if let Some(rest) = line.strip_prefix("XDG_DOWNLOAD_DIR=") {
                        let v = rest.trim().trim_matches('"');
                        if !v.is_empty() {
                            return Some(PathBuf::from(v.replace("$HOME", &home.display().to_string())));
                        }
                    }
                }
            }
        }
        Some(home.join("Downloads"))
    }
}

/// 配置文件路径。
///
/// 兼容三种位置，按优先级：
/// 1. exe 同级 `config.toml` —— 早期便携模式，**存在就用**（老用户升级不受影响）；
/// 2. `data/config.toml` —— 现在写在这里（`app_data_dir()` 能写的时候）；
/// 3. 兜底：`app_data_dir()/config.toml`（无法写 exe 目录时就是用户目录）。
pub fn config_path() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let legacy = dir.join("config.toml");
            if legacy.exists() {
                return legacy;
            }
        }
    }
    app_data_dir().join("config.toml")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// 默认保存目录
    pub dir: String,
    /// 期望的最大并发连接数（1–64）
    pub connections: usize,
    /// 单请求分块大小（字节，0 = 按文件大小自动分配）
    pub chunk_size: u64,
    /// 全局限速（字节/秒，0 = 不限）
    pub limit: u64,
    /// User-Agent（空 = 用内置的浏览器 UA）
    pub user_agent: String,
    /// 强制 HTTP/1.1
    pub http1: bool,
    /// HTTP 代理（空 = 不用）
    pub proxy: String,
    /// 插件模式："safe"（默认）或 "trusted"
    pub mode: String,
    /// 是否记录下载历史
    pub history_enabled: bool,
    /// 点窗口关闭按钮时的行为："" = 还没问过用户（下次关闭时弹窗问），
    /// "close" = 直接退出程序，"tray" = 最小化到托盘继续在后台下载。
    pub close_action: String,
    /// 限速显示单位："auto"（按速度自动挑）或 "B/s"/"KB/s"/"MB/s"/"GB/s" 固定。
    pub limit_unit: String,
    /// 侧边栏是否收起（只留图标轨道）。
    pub sidebar_collapsed: bool,
    /// 每个插件的一小段主配置（只用 enabled 开关；详细设置在各插件自己的 json 里）
    pub plugins: BTreeMap<String, PluginCfg>,
    /// 已"卸载"、但要等下次启动才真正删目录的插件 id。
    ///
    /// 用户 m15179：「插件卸载的话可以卸载，但是正常还在跑，要等我们整个软件
    /// 重启后删除（怕用户还在使用）」—— 标记后立即从启用列表里消失、进程里的
    /// `PluginHooks` 也重建掉，但磁盘上的目录留着；下次 `App::new` 启动时
    /// 才 `remove_dir_all`，删完把标记清空。
    pub pending_uninstall: Vec<String>,
    /// 删除任务时是否连本地文件一起删。`None` = 还没问过（弹窗里问），
    /// `Some(true)` = 以后不问、直接删文件，`Some(false)` = 以后不问、只删任务。
    pub delete_files_choice: Option<bool>,
    /// 同时下载的任务数上限（1–16）。超出的进队列，等前面跑完再自动开始。
    ///
    /// 以前是"加上就立刻开跑"，一次粘 20 个链接就有 20 个任务同时抢带宽，
    /// 每个都只能分到一小口，整体反而更慢（用户 m18583："队列"）。
    pub max_concurrent_tasks: usize,
    /// 任务列表默认排序：`status`（进行中在上，默认）/ `name` / `size` / `added`。
    pub task_sort: String,
    /// 任务列表默认筛选：`all` / `downloading` / `completed` / `failed`。
    pub task_filter: String,
    /// 是否自动检查更新（GitHub Releases）。
    pub check_update: bool,
    /// 是否开机自动启动（Windows 写 `HKCU\...\Run`，值名 `ADL`）。
    ///
    /// 用户 m22520：「记得加一个是否自启动的设置」。刻意不做成安装器的
    /// 选项 —— 用户可能一直用绿色版，"装的时候勾一下"根本没机会出现。
    ///
    /// 只在 `HKCU` 下写，**不需要管理员权限**：开机自启是每个用户自己的事，
    /// 写到 HKLM 反而会让普通用户改不动、也让软件被迫提权。
    pub auto_start: bool,
    /// 开机自启动之后要不要把主界面露出来。
    ///
    /// 用户 m23062：「自动启动的话添加多一个设置就是启动之后要不要打开这个界面，
    /// 还是说静默启动在后台」。`true` = 开机那次照常弹窗；`false`（默认）=
    /// 缩到托盘后台跑，不打扰正在开机的人。
    ///
    /// 只在**开机那次**（带 `--auto-start` 参数）有意义：手动双击永远会开窗口，
    /// 否则用户会以为程序没启动起来。
    pub show_on_auto_start: bool,
    /// 插件市场索引地址（`index.json` 的完整 URL）。空 = 用内置官方源。
    ///
    /// 之所以做成可配置：官方源是 GitHub raw，国内直连经常抽风；用户
    /// 换成镜像或自己 fork 的仓库时不用改代码。
    pub market_url: String,
    /// 自动更新的接口地址（GitHub Releases API）。空 = 用内置官方源。
    ///
    /// 用户 m41579：「自动更新地址也可以换源」—— 官方 api.github.com 在国内
    /// 常被限速，换成自己的反代 / 代理网关时不用改代码。
    ///
    /// 必须是 **API** 端点（`.../releases/latest`），不是网页地址：网页端点
    /// 会被 GitHub 回 406（见 `update::DEFAULT_RELEASES_API` 的注释）。
    pub update_api: String,
    /// 下载加速镜像的前缀列表（每个都以 `/` 结尾），按顺序试。
    ///
    /// 空 = 用内置的三个（`update::MIRRORS`）。用户 m41579：「这个换源就是
    /// 更改下载的加速那些的」—— 镜像挂了或想用自己搭的，在这里改。
    ///
    /// 🔴 只在**能验哈希**时才用镜像（更新包用 GitHub 官方 digest、插件包用
    /// 已验签的 `index.json` 里的 sha256）；不能验的函数不接受这个参数。
    pub mirror_prefixes: Vec<String>,
    /// 浏览器接管：ADL 本地 API 的**首选**端口。
    ///
    /// 只是个起点，不是硬性要求：用户 m26072 要求「本地接口的话就自动吧，
    /// 不用让人调了」，所以 `api_server::bind_auto()` 会从这里往上试，第一个
    /// 能绑上的就用（被别的程序占着时顺延到 17801…）。界面上不再暴露这一项，
    /// 只显示实际端口（`Gui::api_port`）。
    ///
    /// 无论最终落在哪个端口，17800 上都还会再绑一个别名监听器，扩展先问
    /// 17800 再靠 `/bridge` 拿到真实端口，所以不需要用户去改扩展。
    pub browser_port: u16,
    /// 浏览器接管：是否把页面 Cookie 一起转交给 ADL。
    ///
    /// 用户 m24075：「浏览器上只有开启关闭，其他的我想能在我们的软件里调」。
    /// 关掉之后扩展不再读 Cookie（`cookies` 权限还在 manifest 里，因为
    /// 权限是安装时一次性授予的、运行期不能要），需要登录的站点会下载失败。
    pub browser_send_cookies: bool,
    /// 浏览器接管：小于这个大小（MB）的下载不接管，交给浏览器自己下。
    ///
    /// 0 = 全部都接管。小文件走浏览器原生下载更快（不用起引擎、不用建控制
    /// 文件），用户也不希望点一个 20KB 的图标就跳进下载器。
    pub browser_min_mb: u64,
    /// 浏览器接管失败时（ADL 没开/接口不通）是否弹通知。
    pub browser_notify_fail: bool,
    /// 允许浏览器扩展在 ADL 没运行时把它拉起来。
    ///
    /// 实现方式是注册 `adl://` 协议：扩展 `chrome.tabs.create({url:"adl://ping"})`，
    /// 浏览器拉起 `adl-gui.exe --from-browser`，后者静默缩到托盘只起 API。
    /// 关掉之后扩展连不上就老老实实让浏览器自己下。
    pub browser_allow_launch: bool,
    /// 浏览器接管时先弹「新建下载」把参数填好，等人点确认再开始。
    ///
    /// 用户 m24756：「接管下载后没有软件弹出来，而是直接静默下载，可能会
    /// 导致用户不知道下载没有多点了好几下，可以弹出一个新建下载，然后获取
    /// 的数据直接填上去」。
    ///
    /// 关掉就退回纯后台接管（点了就下，桌面端不出声）。
    pub browser_confirm_first: bool,
    /// 下完之后过一段时间，把这条任务从列表里自动拿走。
    ///
    /// 用户 m25147：「这个 #N 的 id 可以就是下载了东西之后一定时间清理这个
    /// id 就行了，就是之后的 id 还是会从 1 开始」。
    ///
    /// 只是从**列表**里拿走，不想删用户文件；`history.json` 里照旧留着记录。
    pub auto_clean_completed: bool,
    /// 自动清理的等待时长（分钟）。默认 30。
    pub auto_clean_minutes: u64,
    /// 界面缩放倍率。`0.0`（默认）= 跟随系统（即 egui 的 zoom_factor 1.0）。
    ///
    /// 用户 m32132：「就是类似 win 的那种缩放的」＋ m32176 第 5 条：
    /// 「可以跟随系统，…可能会有人开很小的比如 75% 但是软件又开大的比如 150%，
    /// 你看看怎么弄比较好」。
    ///
    /// 语义分两层，缺一不可：
    /// - **跟随系统**（`0.0`）：egui 的 `pixels_per_point` = 系统 DPI 缩放 × 1.0，
    ///   也就是**不额外缩放**。系统调到 150% 时界面自然跟着放大 —— 这正是
    ///   "跟随系统"该有的样子，我们不该再乘一遍。
    /// - **手动倍率**：`zoom_factor` 直接取这个值，**叠加**在系统缩放之上。
    ///   所以 Windows 里已经是 150%、这里又选 150%，实际是 225%。
    ///
    /// 之所以是"叠加"而不是"绝对值"，是 egui 的模型决定的：
    /// `pixels_per_point = zoom_factor * native_pixels_per_point`，
    /// 而 `native_pixels_per_point` 只能由后端写入、改不了。想要"绝对值"就得
    /// 自己除以系统缩放，可那个值在多显示器切换时会变，反而更难解释。
    pub ui_zoom: f32,
    /// 渲染后端：`""`（默认，跟着平台默认走）/ `glow` / `wgpu`。
    ///
    /// 用户 m42151：「如果卡死崩溃了就 wgpu，顺便问用户是否继续使用安全启动？
    /// 如果用户选使用 glow 启动（小内存，正常启动）我们就重新使用 glow 启动，
    /// 如果选安全启动那就使用 wgpu 启动（大内存但是安全不卡）」。
    ///
    /// 三个值各自的含义：
    /// - `""`：Windows 上 glow（省内存），其它平台也是 glow。
    /// - `"glow"`：OpenGL。私有工作集约 75 MB，但 Intel 核显的 OpenGL 驱动
    ///   (`ig11icd64.dll`) 会随机 `c0000005` 崩掉整个进程。
    /// - `"wgpu"`：DX12。私有工作集约 282 MB（大头是 Intel 的 DX12 驱动 DLL），
    ///   但那条路在本机连续压测稳定。
    ///
    /// 环境变量 `ADL_RENDERER` 仍然优先于这个值 —— 排查问题时不必改配置。
    pub renderer: String,
}

impl Config {
    /// 实际该用哪个渲染后端，把环境变量、配置、平台默认三者的优先级收在一处。
    ///
    /// 返回值只可能是 `"glow"` 或 `"wgpu"`：
    /// - `ADL_RENDERER` 认识的值（含 `vulkan` → `wgpu`）直接说了算；
    /// - 否则看 `self.renderer`；
    /// - 都没有就 `glow`（省内存的那一档）。
    pub fn renderer_choice(&self) -> &'static str {
        let env = std::env::var("ADL_RENDERER")
            .unwrap_or_default()
            .to_ascii_lowercase();
        match env.trim() {
            "glow" => return "glow",
            "wgpu" | "vulkan" => return "wgpu",
            _ => {}
        }
        match self.renderer.trim().to_ascii_lowercase().as_str() {
            "wgpu" | "vulkan" => "wgpu",
            "glow" => "glow",
            // 没配过：按平台默认。
            //
            // macOS 上必须是 wgpu —— glow 走的是 OpenGL，而苹果从 10.14 起
            // 就把 OpenGL 标成弃用（最后停在 4.1，且 Metal 机器上是转译层），
            // 拿来跑 egui 的字体图集很容易出画面撕裂。wgpu 在 macOS 上走
            // Metal，是这台机器上唯一被苹果还在维护的图形 API。
            // Windows/Linux 继续用 glow：私有工作集小得多（用户 m42187 的
            // 规矩是"正常就 glow，崩了才上 wgpu"）。
            _ => {
                if cfg!(target_os = "macos") {
                    "wgpu"
                } else {
                    "glow"
                }
            }
        }
    }

    /// `renderer_choice` 是不是被环境变量顶掉了。
    ///
    /// 设置页要据此提示一句"当前由 ADL_RENDERER 决定" —— 否则用户改了设置、
    /// 重启、发现没变，会以为设置坏了。
    pub fn renderer_from_env(&self) -> bool {
        matches!(
            std::env::var("ADL_RENDERER")
                .unwrap_or_default()
                .to_ascii_lowercase()
                .trim(),
            "glow" | "wgpu" | "vulkan"
        )
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            // 默认落到系统的「下载」文件夹，而不是当前工作目录。
            //
            // 用 `"."` 的话，双击 exe 启动时是 exe 所在目录、从终端启动时是
            // 终端的工作目录 —— 同一个软件在两处下到不同地方，用户会觉得
            // "文件丢了"。问系统要真实路径最稳。
            dir: system_download_dir()
                .map(|p| p.display().to_string().replace('\\', "/"))
                .unwrap_or_else(|| ".".to_string()),
            connections: 16,
            chunk_size: 0,
            limit: 0,
            user_agent: String::new(),
            http1: false,
            proxy: String::new(),
            mode: "safe".to_string(),
            history_enabled: true,
            close_action: String::new(),
            limit_unit: "auto".to_string(),
            sidebar_collapsed: false,
            plugins: BTreeMap::new(),
            pending_uninstall: Vec::new(),
            delete_files_choice: None,
            max_concurrent_tasks: 3,
            task_sort: "status".to_string(),
            task_filter: "all".to_string(),
            check_update: true,
            auto_start: false,
            show_on_auto_start: false,
            market_url: String::new(),
            update_api: String::new(),
            mirror_prefixes: Vec::new(),
            browser_port: 17800,
            browser_send_cookies: true,
            browser_min_mb: 0,
            browser_notify_fail: true,
            browser_allow_launch: true,
            browser_confirm_first: true,
            auto_clean_completed: true,
            auto_clean_minutes: 30,
            ui_zoom: 0.0,
            renderer: String::new(),
        }
    }
}

impl Config {
    /// 读取配置。文件不存在 → 默认值；解析失败 → 打警告 + 默认值（不让一个写坏的配置挡住下载）。
    pub fn load() -> Self {
        let path = config_path();
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                // 兼容记事本 / PowerShell 写出的 UTF-8 BOM。
                let text = text.strip_prefix('\u{feff}').unwrap_or(&text).to_string();
                match toml::from_str::<Config>(&text) {
                    Ok(c) => c,
                    Err(e) => {
                        eprintln!(
                            "警告：配置文件 {} 解析失败（{}），已改用默认配置",
                            path.display(),
                            e
                        );
                        Config::default()
                    }
                }
            }
            Err(_) => Config::default(),
        }
    }

    pub fn mode_trusted(&self) -> bool {
        self.mode.eq_ignore_ascii_case("trusted")
    }

    /// 关闭按钮行为是否已经问过用户。
    pub fn close_action_known(&self) -> bool {
        matches!(self.close_action.as_str(), "close" | "tray")
    }

    /// 关闭时是否最小化到托盘（未选择时按"问一次"处理，由 UI 负责弹窗）。
    pub fn close_to_tray(&self) -> bool {
        self.close_action == "tray"
    }

    /// 插件是否启用（主配置里没有该条目时默认启用）。
    pub fn plugin_enabled(&self, id: &str) -> bool {
        self.plugins.get(id).map(|p| p.enabled).unwrap_or(true)
    }

    /// 插件是否启用，缺省值由清单给出。
    ///
    /// `plugin_enabled` 的 `unwrap_or(true)` 意味着"没写过就是开"，
    /// 这对用户自己装的插件是对的；但示例插件（和本体功能重叠的那些，
    /// 比如 notify-on-complete）应该在首次加载时是关的，否则一个文件
    /// 会收到两条"下载完成"。所以缺省值要从 manifest 的
    /// `enabled_by_default` 取，不能写死 true。
    pub fn plugin_enabled_or(&self, id: &str, default: bool) -> bool {
        self.plugins
            .get(id)
            .map(|p| p.enabled)
            .unwrap_or(default)
    }

    /// 生效的镜像前缀列表。
    ///
    /// 配置里没写（或写了但全是空行）时回退到传入的内置默认值 —— 默认值
    /// 定义在 GUI 侧（`update::MIRRORS`），这里只负责"用户改过没有"。
    ///
    /// 顺手做三件小事：去空白、去掉不以 `/` 结尾的（`prefix + url` 拼起来
    /// 会粘在一起变成 `https://a.comhttps://github.com/...`）、去重。
    pub fn mirror_prefixes_or(&self, fallback: &[&str]) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for p in &self.mirror_prefixes {
            let p = p.trim();
            if p.is_empty() {
                continue;
            }
            // 缺尾斜杠是手打时最常见的一处错，补上比报错友好。
            let p = if p.ends_with('/') { p.to_string() } else { format!("{p}/") };
            if !out.iter().any(|x| x == &p) {
                out.push(p);
            }
        }
        if out.is_empty() {
            out = fallback.iter().map(|s| (*s).to_string()).collect();
        }
        out
    }

    pub fn dir_path(&self) -> PathBuf {
        // 空串 = 用系统的「下载」文件夹。模板里默认就是空的，这样用户
        // 不用改配置也能落在系统认为对的地方；取不到再退回 "."。
        if self.dir.trim().is_empty() {
            return system_download_dir().unwrap_or_else(|| PathBuf::from("."));
        }
        PathBuf::from(&self.dir)
    }

    pub fn proxy_opt(&self) -> Option<String> {
        if self.proxy.trim().is_empty() {
            None
        } else {
            Some(self.proxy.clone())
        }
    }

    pub fn user_agent_opt(&self) -> Option<String> {
        if self.user_agent.trim().is_empty() {
            None
        } else {
            Some(self.user_agent.clone())
        }
    }

    /// 真正交给 `ctx.set_zoom_factor()` 的倍率。
    ///
    /// `0.0` / 负数 / 非有限值一律当"跟随系统"（1.0），并夹在 0.5–3.0 之间 ——
    /// 手改配置写成 `ui_zoom = 100` 会让界面变成一屏一个字，比不缩放还糟。
    pub fn zoom_factor(&self) -> f32 {
        if !self.ui_zoom.is_finite() || self.ui_zoom <= 0.0 {
            1.0
        } else {
            self.ui_zoom.clamp(0.5, 3.0)
        }
    }

    /// 把当前配置写回配置文件（覆盖），用于 GUI 的设置页。
    ///
    /// 失败时把**具体路径**带进错误里：以前只回一个 `os error 5`，
    /// 用户和我们都看不出它到底想写哪（用户 m21507 报过这个）。
    ///
    /// `rename` 在少数环境（目录有 Deny ACE 的"删除子项"权限、只读卷、
    /// 杀软占用句柄）会失败，但直接覆盖写往往还是允许的 —— 所以改名失败
    /// 时退回原地写，别让用户看到一个光秃秃的 `拒绝访问`。
    pub fn save(&self) -> std::io::Result<()> {
        let path = config_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                std::io::Error::new(e.kind(), format!("建目录 {} 失败: {e}", parent.display()))
            })?;
        }
        let text = toml::to_string_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, &text).map_err(|e| {
            std::io::Error::new(e.kind(), format!("写 {} 失败: {e}", tmp.display()))
        })?;
        match std::fs::rename(&tmp, &path) {
            Ok(()) => Ok(()),
            Err(rename_err) => {
                // 退化路径：直接覆盖写目标文件。
                match std::fs::write(&path, &text) {
                    Ok(()) => {
                        let _ = std::fs::remove_file(&tmp);
                        Ok(())
                    }
                    Err(write_err) => Err(std::io::Error::new(
                        write_err.kind(),
                        format!(
                            "保存到 {} 失败: {write_err}（改名也失败: {rename_err}）",
                            path.display()
                        ),
                    )),
                }
            }
        }
    }

    /// 把默认配置（带注释的模板）写到默认位置；已存在则不动。
    /// 返回实际路径。`force=true` 时覆盖。
    pub fn write_template(force: bool) -> std::io::Result<PathBuf> {
        let path = config_path();
        if path.exists() && !force {
            return Ok(path);
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, TEMPLATE)?;
        Ok(path)
    }
}

const TEMPLATE: &str = r#"# ADL 配置文件（TOML）
# 命令行参数会覆盖这里同名的设置。

# 默认保存目录（相对路径相对当前工作目录）。
# 新配置默认填系统的「下载」文件夹（Windows 的 FOLDERID_Downloads /
# macOS 的 ~/Downloads / Linux 的 XDG_DOWNLOAD_DIR），这里留空等于用它。
# 路径里的反斜杠要写成双反斜杠或改用正斜杠，例如 "E:\\Downloads" 或 "E:/Downloads"。
dir = ""

# 期望的最大并发连接数（1–64）。引擎会按服务器实际接受的量自适应收敛。
connections = 16

# 单请求分块大小（字节）。0 = 按文件大小自动分配。也支持写 "4M" 这种？
# 注意：TOML 里这里只接受纯数字字节数，例如 4M 请写 4194304。
chunk_size = 0

# 全局限速，字节/秒，0 = 不限。
limit = 0

# User-Agent。留空 = 使用内置的浏览器 UA（冒充浏览器，避免被当爬虫）。
user_agent = ""

# 强制 HTTP/1.1（少数站点 h2 不稳时用）。
http1 = false

# HTTP 代理，例如 "http://127.0.0.1:7890"。留空 = 不用。
proxy = ""

# 插件模式："safe"（默认，只能观察/拦截）或 "trusted"（允许改写请求）。
mode = "safe"

# 是否记录下载历史（history.json）。
history_enabled = true

# 点窗口右上角关闭按钮时的行为：
#   ""      = 还没选，下次关闭时弹窗问一次
#   "close" = 直接退出程序
#   "tray"  = 最小化到托盘，下载继续在后台跑
close_action = ""

# 限速显示单位："auto" 自动挑，或固定成 "B/s" / "KB/s" / "MB/s" / "GB/s"
limit_unit = "auto"

# 侧边栏是否收起（只留一条窄轨道）
sidebar_collapsed = false

# 同时下载的任务数上限（1–16）。多出来的任务排队，等前面跑完自动开始。
max_concurrent_tasks = 3

# 任务列表默认排序："status"（进行中在最上面）/ "name" / "size" / "added"
task_sort = "status"

# 任务列表默认筛选："all" / "downloading" / "completed" / "failed"
task_filter = "all"

# 启动时自动检查 GitHub 新版本
check_update = true

# 开机自动启动（写 HKCU 下的 Run 项，不需要管理员权限）
auto_start = false

# 开机自启动时是否把主界面露出来。false = 静默缩到托盘后台跑
show_on_auto_start = false

# 插件市场索引地址（index.json 的完整 URL）。留空 = 用内置官方源：
#   https://raw.githubusercontent.com/KralisXC/adl-extensions/main/index.json
# 官方源走 GitHub raw，连不上时可以换成镜像或自己 fork 的仓库。
market_url = ""

# 自动更新的接口地址（GitHub Releases API）。留空 = 用内置官方源：
#   https://api.github.com/repos/KralisXC/ADL/releases/latest
# 只能填 API 端点；填网页地址（.../releases/latest）会被 GitHub 回 406。
update_api = ""

# 下载加速镜像前缀，一行一个，按顺序试。留空 = 用内置的三个：
#   https://gh-proxy.com/
#   https://ghfast.top/
#   https://ghproxy.net/
# 只对 github.com 的下载地址生效，且只在能用哈希验证时才走（更新包比对
# GitHub 官方 digest，插件包比对 index.json 里签过名的 sha256）。
# 例：mirror_prefixes = ["https://gh-proxy.com/"]
mirror_prefixes = []

# ── 浏览器接管 ────────────────────────────────────────────────
# 浏览器扩展自己只有一个「接管开关」，其余行为都在这里调。
#
# ADL 本地接口的首选端口。被别的程序占着时会自动往后顺延，
# 界面上显示的是实际端口；17800 上始终会留一个发现端口给扩展问。
browser_port = 17800
# 是否把页面的 Cookie 一起转交（需要登录的站点必须开）。
browser_send_cookies = true
# 小于这个大小（MB）的下载不接管，交给浏览器自己下。0 = 全部接管。
browser_min_mb = 0
# 接管失败时（ADL 没开 / 接口不通）是否弹通知。
browser_notify_fail = true
# 允许浏览器扩展在 ADL 没运行时把它拉起来（注册 adl:// 协议）。
browser_allow_launch = true
# 接管时先弹「新建下载」把地址/文件名填好，等人点确认再开始。
# 关掉 = 点了就在后台直接下，桌面端不出声。
browser_confirm_first = true
# 下完之后过一段时间把任务从列表里自动拿走（只清列表，不删文件）。
# 用户 m25147：「#N 的 id 下载完一定时间清理，之后的 id 还是会从 1 开始」。
auto_clean_completed = true
# 等多久算"下完一段时间"（分钟）。
auto_clean_minutes = 30

# 界面缩放倍率。0 = 跟随系统（系统调到 125%/150% 时界面自然跟着放大）。
# 填 1.15 / 1.5 这种 = 在系统缩放**之上**再乘一次。
ui_zoom = 0.0

# 渲染后端。"" = 正常模式（glow / OpenGL，省内存）；"wgpu" = 安全启动（DX12，内存大但不卡）。
# 软件崩溃或卡死过一次，下次启动会自动切到 "wgpu" 并问你要不要继续用它。
renderer = ""
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_sane() {
        let c = Config::default();
        assert_eq!(c.connections, 16);
        assert_eq!(c.chunk_size, 0);
        assert!(!c.mode_trusted());
        assert!(c.history_enabled);
        assert!(c.proxy_opt().is_none());
        assert!(c.user_agent_opt().is_none());
        assert!(!c.close_action_known());
        assert!(!c.close_to_tray());
        assert_eq!(c.limit_unit, "auto");
        assert!(!c.sidebar_collapsed);
        assert_eq!(c.max_concurrent_tasks, 3);
        assert_eq!(c.task_sort, "status");
        assert!(c.check_update);
        assert!(!c.auto_start);
        assert!(!c.show_on_auto_start);
        assert!(c.market_url.is_empty());
        assert!(c.update_api.is_empty());
        assert!(c.mirror_prefixes.is_empty());
        assert_eq!(c.browser_port, 17800);
        assert!(c.browser_send_cookies);
        assert_eq!(c.browser_min_mb, 0);
        assert!(c.browser_notify_fail);
        assert!(c.browser_allow_launch);
        assert!(c.browser_confirm_first);
        assert!(c.auto_clean_completed);
        assert_eq!(c.auto_clean_minutes, 30);
        assert_eq!(c.ui_zoom, 0.0);
        // 0 = 跟随系统，交给 egui 时必须是 1.0（否则整个界面缩成 0）。
        assert_eq!(c.zoom_factor(), 1.0);
        assert!(c.renderer.is_empty());
    }

    /// 渲染后端的三个来源要按优先级排队：环境变量 > 配置 > 平台默认。
    ///
    /// 环境变量这一支在测试里改不了（`std::env::set_var` 是进程级的，会和
    /// 别的测试抢），所以只在环境里没有 `ADL_RENDERER` 时跑这几条断言。
    ///
    /// 🔴 期望值必须按平台算：「默认」这件事本身就是平台相关的
    /// （macOS 用 wgpu/Metal，因为那边的 glow 是已弃用的 OpenGL）。
    /// 早先这条测试写死 `"glow"`，CI 在 macOS runner 上直接红。
    #[test]
    fn renderer_choice_falls_back_to_platform_default() {
        let default_backend = if cfg!(target_os = "macos") { "wgpu" } else { "glow" };
        let mut c = Config::default();
        if c.renderer_from_env() {
            return;
        }
        // 空串 = 正常模式，跟平台默认走。
        assert_eq!(c.renderer_choice(), default_backend);
        // 手写错的值也当正常模式，不能让一个拼写错误把软件卡在安全启动里。
        c.renderer = "dx11".into();
        assert_eq!(c.renderer_choice(), default_backend);
        c.renderer = "wgpu".into();
        assert_eq!(c.renderer_choice(), "wgpu");
        // 老文档里写的是 vulkan，同一个后端，别让它悄悄退回默认。
        c.renderer = "Vulkan".into();
        assert_eq!(c.renderer_choice(), "wgpu");
        c.renderer = " glow ".into();
        assert_eq!(c.renderer_choice(), "glow");
    }

    #[test]
    fn parses_partial_toml() {
        let c: Config = toml::from_str("connections = 4\nmode = \"trusted\"").unwrap();
        assert_eq!(c.connections, 4);
        assert!(c.mode_trusted());
        // 其它字段走 default。`dir` 不再固定是 "."，而是系统的「下载」文件夹
        // （拿不到才回退 "."），所以这里只能断言非空。
        assert!(!c.dir.is_empty());
        assert_eq!(c.chunk_size, 0);
    }

    #[test]
    fn system_download_dir_is_absolute_when_present() {
        // 拿不到允许返回 None；拿到了就必须是绝对路径，否则引擎会在
        // 进程工作目录下建目录，等于又回到 "." 的老问题。
        if let Some(p) = system_download_dir() {
            assert!(p.is_absolute(), "系统下载目录应当是绝对路径: {}", p.display());
        }
    }

    #[test]
    fn zoom_factor_clamps_and_defaults_to_system() {
        let mut c = Config::default();
        // 0 / 负数 / NaN 都等于"跟随系统"。
        c.ui_zoom = 0.0;
        assert_eq!(c.zoom_factor(), 1.0);
        c.ui_zoom = -2.0;
        assert_eq!(c.zoom_factor(), 1.0);
        c.ui_zoom = f32::NAN;
        assert_eq!(c.zoom_factor(), 1.0);
        // 手改配置写成离谱的值要夹住，别让界面缩成一屏一个字。
        c.ui_zoom = 100.0;
        assert_eq!(c.zoom_factor(), 3.0);
        c.ui_zoom = 0.01;
        assert_eq!(c.zoom_factor(), 0.5);
        c.ui_zoom = 1.25;
        assert_eq!(c.zoom_factor(), 1.25);
    }

    /// 镜像前缀的三条规矩：留空回退内置、缺尾斜杠补上、重复的只留一份。
    #[test]
    fn mirror_prefixes_fall_back_and_normalize() {
        const FALLBACK: &[&str] = &["https://a.example/", "https://b.example/"];
        let mut c = Config::default();
        // 没配过 → 用内置那套
        assert_eq!(c.mirror_prefixes_or(FALLBACK), vec![
            "https://a.example/".to_string(),
            "https://b.example/".to_string()
        ]);
        // 配了但全是空行 → 仍然回退（不能变成"一个镜像都没有"）
        c.mirror_prefixes = vec!["".into(), "   ".into()];
        assert_eq!(c.mirror_prefixes_or(FALLBACK).len(), 2);
        // 手打缺尾斜杠要补：否则 `prefix + url` 拼出 `https://x.comhttps://...`
        c.mirror_prefixes = vec!["  https://mine.example ".into(), "https://mine.example/".into()];
        assert_eq!(c.mirror_prefixes_or(FALLBACK), vec!["https://mine.example/".to_string()]);
        // 填了就完全替换内置列表，不是"追加"
        c.mirror_prefixes = vec!["https://only.example/".into()];
        assert_eq!(c.mirror_prefixes_or(FALLBACK), vec!["https://only.example/".to_string()]);
    }

    #[test]
    fn template_roundtrips() {        let c: Config = toml::from_str(TEMPLATE).unwrap();
        assert_eq!(c.connections, 16);
        assert_eq!(c.mode, "safe");
        assert!(c.history_enabled);
    }
}
