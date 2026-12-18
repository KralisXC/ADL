//! ADL 图形界面：纯 Rust 原生 UI（egui / eframe），**不依赖 WebView2**。
//! 跨平台：Windows / Linux / macOS 均可编译运行。
//!
//! 本文件只负责“壳”（窗口与交互）；下载引擎在 `adl-core`，插件在 `adl-plugin`，
//! 配置与历史在 `adl-app`。浏览器接管用的本地 HTTP API 仍由 `api_server` 提供。

// 🔴 不加这一行，Windows 会给这个 exe 分配一个控制台窗口 —— 用户双击
// 启动时看到的那些「闪一下的 PowerShell 黑框」就是它（严格说是 conhost
// 承载的 console 窗口，宿主进程就是我们自己）。这是 exe 自己的 PE 头属性，
// 跟打包工具无关：只要在 release 里加了，打包后也一样没有窗口。
//
// 用 `cfg_attr(not(debug_assertions))`：debug 下保留控制台，`eprintln!`
// 打的插件加载日志、panic 回溯都能直接在终端里看到；release 下才藏起来。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod addwin;
mod api_server;
mod boot;
mod hooks_all;
mod hub;
mod install;
mod logfile;
mod market;
mod native_host;
mod notice;
mod plugins;
mod queue_fn;
mod resolve;
mod terminal;
mod update;

use plugins::{plugins_root, PluginsTab};
use queue_fn::{add_batch, add_task, pause_all, pause_task, remove_task, remove_tasks_bulk,
               restore_tasks, resume_all, resume_task, save_tasks};
use terminal::TerminalState;
mod platform;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use eframe::egui;
use serde_json::{json, Value};
use tray_icon::menu::{Menu, MenuEvent, MenuItem};
use tray_icon::{Icon, MouseButton, TrayIcon, TrayIconBuilder, TrayIconEvent};
#[cfg(target_os = "macos")]
use tray_icon::MouseButtonState;

use adl_app::config::Config;
use adl_plugin::{Mode, PluginHooks};
use adl_ui::ChipIcon;

// ───────────────────────── 共享状态 ─────────────────────────

pub(crate) struct Task {
    pub(crate) id: u64,
    pub(crate) url: String,
    /// "downloading" | "queued" | "paused" | "completed" | "failed"
    pub(crate) status: String,
    pub(crate) completed: u64,
    pub(crate) total: u64,
    pub(crate) speed: u64,
    /// 当前活跃连接数（引擎每帧通过 `Progress::connections` 报上来）。
    /// 顶栏的"并行线路"chip 就是把所有进行中任务的这个值加起来。
    pub(crate) connections: u32,
    /// 每条活跃线路的区间与已写字节（任务详情页的热力矩阵就画这个）。
    /// 由引擎 `Progress::runs` 每 64 KB 上报一次；空 `Vec` = 没有在跑的线路。
    pub(crate) runs: Vec<adl_core::hooks::RunInfo>,
    /// 下载目录。控制文件在任务跑完之前就存在（`<目标>.adl`），但目标
    /// 文件名要探测完才知道，所以在下载过程中 `path` 是空的。详情页要
    /// 画分片图就得靠这个目录 + URL 去反查控制文件（用户 m15179）。
    pub(crate) dir: Option<String>,
    pub(crate) path: Option<String>,
    pub(crate) error: Option<String>,
    /// 单任务下载参数。以前只活在 `add_task` 的局部变量里，重启/排队后
    /// 就再也没人知道"这条当初是用哪个 UA 要的"（用户 m18583 要求持久化）。
    pub(crate) out_name: Option<String>,
    pub(crate) user_agent: Option<String>,
    pub(crate) referer: Option<String>,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) cookies: Option<String>,
    /// 配套音频轨（音视频分离时才有）：本任务只下视频，
    /// 音频交给媒体转换插件拉取并合并进同一个 mp4。
    pub(crate) audio: Option<String>,
    /// 入队时刻（unix 秒），排序用。
    pub(crate) added_unix: u64,
    /// 结束时刻（unix 秒）：下完或失败那一下写进来，0 = 还在跑。
    ///
    /// 「下完一段时间后自动从列表里消失」靠它算时长（用户 m25147）。
    pub(crate) done_unix: u64,
    pub(crate) handle: Option<tokio::task::JoinHandle<()>>,
    /// 「停下来」信号（传给引擎的 `DownloadOptions::cancel`）。
    ///
    /// 暂停不再直接 `abort()` —— 那会留下还在写盘的 worker，并丢掉最后那点
    /// 进度。这里只是置位，引擎自己在 chunk 边界收线、存盘、返回
    /// `AdlError::Cancelled`（用户 m31707 报的损坏就是 abort 导致的）。
    pub(crate) cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// 正在收线：用户已经点了暂停，引擎还没退干净。
    ///
    /// 这期间 `pump_queue` 不能把"排队中"的它再拉起来（会变成两个引擎
    /// 同时写同一个文件）；等收线结束、`cancel` 生效返回后清掉。
    pub(crate) stopping: bool,
}

pub(crate) struct Gui {
    pub(crate) tasks: Mutex<Vec<Task>>,
    pub(crate) next_id: AtomicU64,
    /// 任务可见状态版本：每轮界面进度落表或 save_tasks 时 +1。
    /// 页面快照只在版本变化时重建；持续边框动画的中间帧直接复用。
    pub(crate) task_rev: AtomicU64,
    pub(crate) rt: tokio::runtime::Runtime,
    pub(crate) cfg: Mutex<Config>,
    /// 引擎用的钩子：Rust 原生内置插件 + 用户装的 QuickJS 插件（见 `hooks_all`）。
    pub(crate) hooks: Mutex<Arc<hooks_all::GuiHooks>>,
    /// 后台（下载任务、插件线程）要弹给用户的消息。界面每帧取走，
    /// 因为那些线程拿不到 `App`，只能往这里塞。
    pub(crate) pending_notices: Mutex<Vec<(notice::Level, String, String)>>,
    /// 浏览器接管要求"先弹新建下载确认"的那些参数。
    ///
    /// `/add` 在 API 线程里跑，拿不到 `App`（表单字段全在 `App` 上），
    /// 只能把参数塞进这里，让界面线程取走填进弹窗。用户 m24756：
    /// 「接管下载后没有软件弹出来，而是直接静默下载，可能会导致用户
    /// 不知道下载没有多点了好几下，可以弹出一个新建下载，然后获取的
    /// 数据直接填上去」。
    pub(crate) pending_prefill: Mutex<Vec<Prefill>>,
    /// 自动动作（下载完成后插件自己跑的那种）等着用户放行的请求。
    ///
    /// 早先这种情况是**静默跳过**（怕在用户没看屏幕的时候替他点「允许」）。
    /// 但用户 m38685 说得很清楚：装了转换插件、下完分轨视频，应该**弹一次
    /// 确认框问要不要让它跑**，而不是什么都不发生、文件静静地没有声音。
    /// 跳过和"问一句"的区别只是多一次点击，代价远小于"以为转好了"。
    pub(crate) pending_grant: Mutex<Vec<GrantReq>>,
    /// 本地接口实际监听的端口（0 = 还没起来 / 起失败了）。
    ///
    /// 端口是自动选的（用户 m26072：「本地接口的话就自动吧」），17800 被
    /// 占用时可能顺延到 17801…，所以界面必须显示**真实端口**而不是配置里
    /// 那个首选值，否则用户按界面上的数字去连会连不上。
    pub(crate) api_port: AtomicU64,
    /// 插件正在跑的外部程序进度（转码/转封装这类几秒钟到十几分钟的事）。
    ///
    /// 键是"插件 id + 标题"，值是 `(0..1, 说明, 最后一次更新时间)`。放在
    /// `Gui` 上而不是 `App` 里：插件跑在各自的 OS 线程上，那会儿拿不到 `App`，
    /// 只能往共享状态里塞，界面每帧取走画（用户 m34152 第 2 条：转码要有
    /// 进度条，不然不知道转了多少、还是卡住了）。
    pub(crate) job_progress: Mutex<std::collections::BTreeMap<String, (f32, String, Instant)>>,
    /// 正在解析中的占位请求（键是 `Prefill.key`）。
    ///
    /// 站点解析要问接口、还要探几个 CDN 节点，几百毫秒到几秒。用户在视频页
    /// 连点几下按钮时，扩展会发来一包又一包同样 `key` 的请求；这里用它保证
    /// **同一个 key 只解析一趟**，否则几趟并发互相抢接口和 socket，越点越慢
    /// （用户 m38338 报过的"多点几次就卡住"就是这类堆积）。
    pub(crate) resolving: Mutex<std::collections::HashSet<String>>,
}

/// 一条"交给新建下载弹窗预填"的请求。
#[derive(Clone, Default)]
pub(crate) struct Prefill {
    pub(crate) url: String,
    pub(crate) out: String,
    pub(crate) dir: String,
    pub(crate) user_agent: String,
    pub(crate) referer: String,
    pub(crate) cookies: String,
    /// 配套音频轨（音视频分离时才有，其它站点为空串）。
    pub(crate) audio: String,
    /// 同一个下载请求的稳定标识（该类站点是 `page:<vid>`，其它站点为空串）。
    ///
    /// 有了它才能"先弹窗、后解析"：扩展先发一包 `defer` 占位请求让窗口
    /// 立刻出来，解析完再发一包同 key 的把真地址填回**同一个**窗口
    /// （用户 m38046：「为啥点下载视频按钮要等这么久才能弹窗出来呢？
    /// 不能先弹窗再等下载吗？」）。
    pub(crate) key: String,
    /// 只占位、地址随后再来：窗口先出来，但还不能点「开始下载」。
    pub(crate) defer: bool,
    /// 解析失败时给用户看的一句话（占位窗要能说清楚为什么没下文，
    /// 否则它会永远转着圈等一个不会来的地址）。
    pub(crate) note: String,
}

#[derive(Clone)]
struct TaskView {
    id: u64,
    url: String,
    status: String,
    completed: u64,
    total: u64,
    speed: u64,
    connections: u32,
    runs: Vec<adl_core::hooks::RunInfo>,
    dir: Option<String>,
    path: Option<String>,
    error: Option<String>,
    added_unix: u64,
    /// 已点暂停、引擎还在收线（见 `status_style_task`）。
    stopping: bool,
}

/// 这条任务该打开哪个目录。
///
/// 以前只认 `path.parent()`，而 `path` 要等下载成功才有 —— 于是「打开文件
/// 所在位置」对正在下载 / 暂停中的任务是灰的，用户明明知道文件就在那儿却
/// 打不开（用户 m48623）。文件还没落盘时退到下载目录本身，这也正是用户
/// 想看的那个地方。
fn task_open_dir(t: &TaskView) -> Option<std::path::PathBuf> {
    if let Some(p) = t.path.as_ref().filter(|p| !p.is_empty()) {
        let path = std::path::Path::new(p);
        return Some(
            path.parent()
                .map(|d| d.to_path_buf())
                .unwrap_or_else(|| path.to_path_buf()),
        );
    }
    t.dir
        .as_ref()
        .filter(|d| !d.is_empty())
        .map(std::path::PathBuf::from)
}

fn task_view_of(t: &Task) -> TaskView {
    TaskView {
        id: t.id,
        url: t.url.clone(),
        status: t.status.clone(),
        completed: t.completed,
        total: t.total,
        speed: t.speed,
        connections: t.connections,
        runs: t.runs.clone(),
        dir: t.dir.clone(),
        path: t.path.clone(),
        error: t.error.clone(),
        added_unix: t.added_unix,
        stopping: t.stopping,
    }
}

fn snapshot(gui: &Gui) -> Vec<TaskView> {
    gui.tasks.lock().unwrap().iter().map(task_view_of).collect()
}

/// 只取一条任务的只读副本。详情页在下载期间跟着圆角边框动效持续重绘，
/// 之前每帧把整张任务表连同活跃 runs 全克隆一遍只为找这一条，任务多时白做功。
fn snapshot_one(gui: &Gui, id: u64) -> Option<TaskView> {
    gui.tasks
        .lock()
        .unwrap()
        .iter()
        .find(|t| t.id == id)
        .map(task_view_of)
}

/// 主页/顶栏只要总数与状态计数，不需要把每条任务的 URL、路径、`runs` 全拷一遍。
fn task_counts(gui: &Gui) -> (usize, usize, usize) {
    let tasks = gui.tasks.lock().unwrap();
    let done = tasks.iter().filter(|t| t.status == "completed").count();
    let failed = tasks.iter().filter(|t| t.status == "failed").count();
    (tasks.len(), done, failed)
}

// ───────────────────────── 应用 ─────────────────────────

#[derive(Clone, PartialEq)]
enum Tab {
    Home,
    Tasks,
    /// 常驻的「插件」页：安装 / 启用停用 / 查看声明。
    ///
    /// 和下面的 `Plugin(..)` 是两件事：`Plugin` 是**插件自己声明的页面**
    /// （由插件返回组件树来画），而 `Plugins` 是宿主自己的管理页，插件没装
    /// 也能进。
    Plugins,
    /// 消息中心：下载完成 / 失败 / 插件通知留档在这里。
    Notices,
    /// 终端：命令行界面，替代原来的 Ctrl+K 浮层命令面板。
    ///
    /// 做成独立页面而不是浮层，是因为浮层每次只活一次、没有历史，
    /// 想翻上一条命令的输出就得重新跑一遍。终端页能留下滚动历史，
    /// 也更接近用户熟悉的 PowerShell。
    Terminal,
    /// 单个任务的详情页（从任务行的「⋯ → 查看详情…」进）。
    ///
    /// 带任务 id：详情页只读 `snapshot()` 里同 id 的那条，任务被删掉时
    /// 页面显示"任务已删除"而不是崩。
    TaskDetail(u64),
    Settings,
    /// 下载历史：`history.json` 的完整台账（任务列表会被自动清理，这里不会）。
    ///
    /// 从主页「累计下载」卡片点进来（m34668）—— 那个数字就是这张表的求和，
    /// 点进来的地方和数字出处必须是同一个东西，否则用户会怀疑数字是编的。
    History,
    /// 浏览器接管：扩展端的全部配置都在这里调，浏览器里只留一个开关。
    ///
    /// 用户 m24075：「浏览器上只有开启关闭，其他的我想能在我们的软件里调」。
    Browser,
    Plugin(String, String),
}


/// 主页热力图的时间跨度。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Range {
    Week,
    Month,
    Year,
}

enum Dispatch {
    Action { plugin: String, action: String },
    Setting { plugin: String, key: String, value: String },
}

struct App {
    gui: Arc<Gui>,
    tab: Tab,
    // 「新建下载」= 每个下载一个独立小窗（见 `addwin.rs`）。
    //
    // 用户 m27046：「每次弹窗都是一个新建下载（不是固定一个窗口，是可拖动的
    // 多个窗口，就如同 idm）」。所以这里不再是一组 `f_*` 字段 + 一个
    // `add_open: bool`，而是一个窗口列表 —— 同时开三个互不干扰。
    add_wins: Vec<addwin::AddWin>,
    /// 给新窗口分 id（窗口身份、ViewportId 都用它）。
    add_seq: u64,
    /// 被用户关掉的那些「先弹窗、后解析」请求的 key → 关掉的时刻。
    ///
    /// 这类站点的解析要十秒上下，用户早把窗关掉了它才回来填地址。要是这里不
    /// 留个记号，那包迟到的东西就找不到窗、于是**又开一个新窗** —— 点下载、
    /// 取消、再点、再取消，屏幕上会攒出一串没人要的窗，一个窗一个真 OS
    /// viewport，越点越慢直到卡死（用户 m38338）。
    ///
    /// 同一个 key 再来**占位**包（用户确实又点了一次）就把记号清掉 ——
    /// 那是新的意图，不该被上一次的取消挡住。
    add_cancelled: std::collections::HashMap<String, Instant>,
    // 设置表单
    s_dir: String,
    s_conn: u64,
    s_limit: u64,
    s_proxy: String,
    s_ua: String,
    s_mode: String,
    // 队列上限（同时下载几条任务）—— 草稿值，点「保存设置」才落盘
    s_max_tasks: u64,
    // 启动时检查更新 —— 草稿值
    s_check_update: bool,
    /// 自动更新的接口地址 —— 草稿值。空 = 用内置官方源（用户 m41579：
    /// 「自动更新地址也可以换源」）。
    s_update_api: String,
    /// 下载加速镜像前缀，多行文本一行一个 —— 草稿值。空 = 用内置那三个。
    s_mirrors: String,
    /// 插件市场索引地址 —— 草稿值。空 = 用内置官方源。
    s_market_url: String,
    // 开机自启动 —— 草稿值。真相在注册表里（用户可能用任务管理器的
    // 「启动」页关掉它，那种工具只删注册表、不改我们的配置），
    // 所以这个值每次都从 `platform::auto_start_enabled()` 读回来。
    s_auto_start: bool,
    // 开机自启动后是否显示主界面 —— 草稿值（用户 m23062）
    s_show_on_boot: bool,
    // 浏览器接管的几项 —— 都是草稿值，点「保存设置」才落盘（用户 m24075：
    // 「浏览器上只有开启关闭，其他的我想能在我们的软件里调」）。
    // 端口不再由用户配置（用户 m26072：「本地接口的话就自动吧」），
    // 真实端口在 `Gui::api_port` 里，界面直接读那个。
    s_browser_cookies: bool,
    s_browser_min_mb: u64,
    s_browser_notify_fail: bool,
    s_browser_allow_launch: bool,
    // 接管时先弹「新建下载」确认 —— 草稿值（用户 m24756：
    // 「接管下载后没有软件弹出来…可以弹出一个新建下载，然后获取的数据直接填上去」）
    s_browser_confirm: bool,
    // 关闭窗口时的行为 —— 草稿值（"tray" / "close"）
    s_close_action: String,
    /// 删除任务时要不要连本地文件一起删 —— 草稿值。
    ///
    /// `None` = 每次都问，`Some(true)` = 总是删文件，`Some(false)` = 只删任务。
    /// 用户 m24756：「删除文件这边没在设置选回是直接删除文件还是删除列表不删文件」
    /// —— 原来只有删除弹窗里的「记住我的选择」能写，写进去之后就再也改不回来。
    s_delete_files: Option<bool>,
    /// 界面缩放倍率 —— 草稿值。`0.0` = 跟随系统（用户 m32132：
    /// 「就是类似 win 的那种缩放的」）。
    s_ui_zoom: f32,
    /// 渲染后端 —— 草稿值：`false` = 正常模式（glow），`true` = 安全启动（wgpu）。
    ///
    /// 用户 m42187：「正常就 glow，如果卡死崩溃了就 wgpu」＋ m42209：
    /// 「设置里面添加一个可选的设置，改了保存后直接重启这个软件就行了」。
    s_renderer_safe: bool,
    /// 正在等这一帧画完就重启（设置页改了渲染后端）。
    ///
    /// 不能当场 `Command::spawn` + `exit`：那样会跳过存任务表、销毁托盘，
    /// 而且新进程可能抢在单实例锁释放之前启动。统一走"置位 → 下一帧发 Close
    /// → 正常退出路径里重启"。
    restart_pending: bool,
    /// 退出流程里要拉起新进程（和 `restart_pending` 配对，由 `on_exit` 消费）。
    restart_on_exit: bool,
    /// 「上次没正常退出，要不要继续安全启动」的询问框是否还挂着。
    safe_boot_ask: bool,
    // 限速显示单位（"auto" 或固定单位）
    limit_unit: String,
    // 侧栏收起
    sidebar_collapsed: bool,
    // 主页热力图范围
    home_range: Range,
    // 关闭行为询问弹窗（None = 不显示）
    close_ask: Option<CloseAsk>,
    // 删除任务确认弹窗（None = 不显示）
    del_ask: Option<DeleteAsk>,
    // 插件要危险能力时的确认弹窗（None = 不显示；用户 m32088）
    grant_ask: Option<GrantAsk>,
    // 卸载插件确认弹窗（None = 不显示；用户 m43272）
    uninstall_ask: Option<UninstallAsk>,
    // 提示
    status: Option<(String, bool, Instant)>,
    // 插件 UI 缓存
    plugin_snapshot: Value,
    plugin_snapshot_at: Instant,
    /// 停用插件的展示条目 / 市场「已安装」id：只随插件快照刷新，不每帧扫目录。
    disabled_plugins: Vec<Value>,
    installed_plugins: Vec<String>,
    /// `history.json` 缓存：按文件 mtime + 长度失效，避免每秒多次解析同一份 JSON。
    history_cache_stamp: Option<(SystemTime, u64)>,
    history_cache: Option<Arc<adl_app::history::History>>,
    /// 任务列表页只读快照：按 `Gui::task_rev` 复用，25fps 边框动画中间帧不重拷全表。
    task_view_cache: Option<(u64, Arc<Vec<TaskView>>)>,
    plugin_view: Option<Value>,
    plugin_edit: BTreeMap<(String, String), String>,
    // 唤醒/电源标志
    wake: Arc<AtomicBool>,
    suspend: Arc<AtomicBool>,
    resume: Arc<AtomicBool>,
    /// 供电状态缓存：电池 / 节能模式下降低持续动效帧率，3 秒刷新一次。
    power_checked_at: Instant,
    power_status: platform::PowerStatus,
    low_power: bool,
    /// 终端页状态（Ctrl+K 进入）
    term: TerminalState,
    /// 插件页当前分段（已安装 / 插件市场 / 发现）
    plugins_tab: PluginsTab,
    // 托盘图标：持有即可保活（Windows 上 tray-icon 自己带消息线程）
    _tray: Option<TrayIcon>,
    // 自绘标题栏用的最大化状态（从 ViewportInfo 同步，点击时本地翻转以即时响应）
    maximized: bool,
    /// "正在退出"闸门：用户确认退出后放行 Close，避免被自己的关闭拦截挡回去。
    closing: bool,
    /// 弹窗淡入计时器
    fade: Fade,
    /// 侧栏竖条此刻画在哪（`None` = 还没初始化，首帧直接吸附到目标位置）
    nav_slide: Option<f32>,
    /// 换页时刻：驱动底色擦入与页面下刷。页签一变就重置。
    page_start: Option<Instant>,
    /// 上一帧的页签，用来检测换页
    page_last_tab: Option<Tab>,
    /// 本帧的换页进度（0.0..=1.0，缓出）。每帧在 `ui()` 开头算一次，
    /// 侧栏擦入和页面下刷共用同一个值，两者才像同一次切换。
    page_fill: f32,
    /// 消息中心（持久化到 `notices.json`）。
    notices: notice::Store,
    /// 右下角 toast：当前显示的那条 + 它出现的时间。
    toast: Option<(notice::Notice, Instant)>,
    /// 正在等系统目录选择框的结果。
    ///
    /// `SHBrowseForFolderW` 是模态阻塞调用，不能在有绘制的时候跑，
    /// 所以丢进独立线程、把结果从这个 channel 收回来。
    ///
    /// 这个接收端只服务**设置页的默认下载目录**：新建下载小窗自己有
    /// 一份（`addwin::AddWin.pick_rx`），因为小窗可能同时开好几个，
    /// 共用一个接收端会把 A 窗选的目录填到 B 窗。
    pick_rx: Option<std::sync::mpsc::Receiver<Option<std::path::PathBuf>>>,
    /// 正在进行的"从压缩包安装插件"。
    ///
    /// 选文件 + 解包都是阻塞动作（系统对话框要等人点，解包要读磁盘），
    /// 所以整条链路丢进一个线程，只把最终结果（成功说装了什么、失败说
    /// 为什么）从这个 channel 送回来。
    zip_rx: Option<std::sync::mpsc::Receiver<Result<String, String>>>,
    /// 任务列表的搜索词（匹配文件名与 URL）。
    task_search: String,
    /// 任务列表状态筛选：all / downloading / queued / paused / completed / failed。
    /// 初值来自 `cfg.task_filter`，改动即落盘。
    task_filter: String,
    /// 任务列表排序：status（默认，进行中在上）/ added / name / size / progress。
    task_sort: String,
    /// 下载历史页的搜索词（用户 m35334：「历史下载可以添加一个分类和搜索」）。
    ///
    /// 和任务列表的 `task_search` 分开存：两个页面筛的东西不一样，
    /// 共用一个字符串会变成"在任务页搜了个词，切到历史页莫名其妙只剩几条"。
    hist_search: String,
    /// 下载历史页的分类筛选：all / completed / failed / cancelled。
    ///
    /// 只分这四类：历史记录里没有"下载中/排队中"这种活状态，它只有结局。
    hist_filter: String,
    /// 任务列表里被勾选的任务 id（多选管理，用户 m25107：「没有任务列表的多选管理」）。
    ///
    /// 存 id 而不是行下标：列表会随搜索/筛选/排序重排，下标每一帧都可能变，
    /// 存下标等于"勾着勾着勾到别人身上"。id 在整个列表里唯一且稳定。
    selected: BTreeSet<u64>,
    /// 批量删除的确认（`Some(..)` = 正在问"要移除这几条吗"）。
    bulk_ask: Option<BulkAsk>,
    /// 批量转换剩下的任务 id（用户 m34668「怎么做多选转换呢？就是批量转换」）。
    ///
    /// 第一次点「批量转 MP4」时把整批 id 放这儿，`pump_bulk_convert` 只派
    /// 第一条（它会触发一次授权弹窗），用户在弹窗里点「允许并继续」之后
    /// 再由回调把剩下的跑完。放成 `App` 字段是因为授权弹窗跨帧，局部变量
    /// 活不到用户点按钮那一刻。
    bulk_convert: Option<Vec<u64>>,
    /// 上次自动清理"已完成任务"的时刻。
    ///
    /// 用户 m25147：「这个 #N 的 id 可以就是下载了东西之后一定时间清理这个 id
    /// 就行了，就是之后的 id 还是会从 1 开始」。清理是"从列表里拿走"，
    /// 历史还在 `history.json` 里；拿光之后 `next_id` 归 1，编号重新开始。
    last_cleanup: Instant,
    /// 消息列表逐条量到的高度（含它前面那个时间分隔标题）。
    ///
    /// 消息是变高的卡片（正文一行、两行、三行都有），要做到"只画看得见的
    /// 那几条"就必须先知道每条多高 —— 而高度只有画过一次才量得出来。
    /// 所以缓存上一帧量到的值，没量过的先用估算 (`NOTICE_EST_H`)。滚动条
    /// 长度靠这些值累加，量到之后自动变准。
    notice_h: std::collections::HashMap<u64, f32>,
    /// 有未落盘的"已读"改动时记下第一次变脏的时刻。
    ///
    /// 触控板快速滑动一帧能扫过十几条，每条都 `save()` 就是一帧写十几次盘
    /// （`serde_json` + 写文件 + rename），表现就是"卡一下再窜上去"
    /// （用户 m39501/m39508，鼠标滚轮一次只跨一两条所以看不出来）。
    /// 攒着，等滚动停下再写一次。
    notices_dirty_at: Option<Instant>,
    /// 插件市场的索引结果（后台拉，UI 这里只负责取）。
    ///
    /// `None` = 还没点过「刷新」。`Some(Err(_))` 也要留住，否则"拉失败了"
    /// 每一帧都会重拉一次，变成死循环打 GitHub。
    market_rx: Option<std::sync::mpsc::Receiver<Result<(Vec<market::Entry>, Vec<String>), String>>>,
    /// 已经拿到的市场清单（空 Vec = 拉到了但一条能用的都没有）。
    market_entries: Vec<market::Entry>,
    /// 上次拉取失败/跳过条目的说明，直接显示在界面上。
    market_note: Option<(String, bool)>,
    /// 正在装的市场条目 id（同一时间只装一个，装的时候按钮禁用）。
    market_installing: Option<String>,
    /// 市场安装的进度通道（下载 → 校验 → 解包 → 结束）。
    ///
    /// 用户 m30744：「还有就是插件市场的下载进度，安装进度，与验证进度」——
    /// 之前只有一句「安装中…」，29 MB 的媒体插件包要等好久，看不出在哪一步。
    market_install_rx: Option<std::sync::mpsc::Receiver<market::MarketMsg>>,
    /// 市场安装当前阶段 + 下载字节，画进度条用。
    market_stage: Option<market::MarketMsg>,
    /// 市场索引地址（用户可以在设置里换镜像）。
    market_url: String,

    // ── 软件自动更新（走 GitHub Releases）──
    // 启动时查一次，之后每 24 小时再查一次（用户 m34668 让我定时机）。
    // 不常驻轮询：下载器没必要隔几分钟打一次 GitHub。`update_rx` 拿到结果
    // 后必须置 None（同 market_rx），否则会每帧重试。
    update_rx: Option<std::sync::mpsc::Receiver<Result<update::ReleaseInfo, String>>>,
    /// 下一次**自动**检查更新的时刻。
    ///
    /// 用"下一次"而不是"上次"：成功之后是 24 小时后，失败之后是 1 小时后
    /// （断网、GitHub 抖动不该让用户等一整天，但也不能失败就每帧重试）。
    update_next: Option<std::time::Instant>,
    /// 已经查到的最新版本信息（`None` = 还没查过）。
    update_info: Option<update::ReleaseInfo>,
    /// 检查更新的结果说明（错误或"已是最新"）。
    update_note: Option<(String, bool)>,
    /// 正在下载的安装包通道。
    ///
    /// 用户 m30744：「还有更新软件的下载进度和验证那些的」—— 通道里现在
    /// 走的是 `update::DlMsg`（下载了多少 / 开始校验 / 结束），不是终值。
    update_dl_rx: Option<std::sync::mpsc::Receiver<update::DlMsg>>,
    /// 下载进度用的提示文字（`None` = 没在下载）。
    update_downloading: bool,
    /// 这次下载已经收了多少字节 / 总共多少（0 = 还不知道）。
    update_got: u64,
    update_total: u64,
    /// 字节收齐、正在算 sha256 比对摘要。
    update_verifying: bool,
    /// 已下好的新 exe，等用户点「重启并安装」。
    update_staged: Option<std::path::PathBuf>,

    /// 托盘图标的注册结果，一句话（"已注册（任务栏可见）" / "没注册上：…"）。
    ///
    /// 用户 m22507 报"没有托盘"，而 release 版是 `windows_subsystem="windows"`，
    /// stderr 全丢、界面上又什么都不说 —— 只能让用户去翻 startup.log。
    /// 现在把这句话原样显示在设置页「启动」卡里。
    tray_status: String,

    /// 本次是被开机自启拉起的（`--auto-start`）。第一帧要悄悄缩到托盘。
    ///
    /// 单独存一个字段而不是每帧读 `args()`：一来重复解析命令行没必要，
    /// 二来这个动作只该做一次（做完置 false），否则用户点托盘"显示主界面"
    /// 之后下一帧又会被自己藏回去。
    boot_hidden: bool,

    /// 主窗口此刻是否被藏起来了（缩托盘 / 静默启动 / 关到托盘）。
    ///
    /// **主窗隐藏时不能开子窗口**：eframe 0.37 在主窗不可见时走
    /// `update_logic_only`，本轮没有 event loop 上下文；
    /// `show_viewport_immediate` 于是走到 `render_immediate_viewport`
    /// 里因 `viewport.window == None` 提前 return，**用户回调一次都不跑**，
    /// `egui::Context` 随即在 `context.rs:4714` 断言
    /// 「the user callback was never called」panic 掉。release 是
    /// `panic = "abort"`，现象就是"点下载，程序没了"（用户 m45223）。
    main_hidden: bool,

    /// **本次进程实际用的**渲染后端（`"glow"` / `"wgpu"`）。
    ///
    /// 不能每处都拿 `cfg.renderer_choice()` 当"现在跑的是哪个"：崩溃恢复
    /// 那一次 `main` 会改用 wgpu 但**故意不写配置**（弹窗里按叉 / Esc 的
    /// 语义就是"这次先这么用着，别改我的设置"）。于是配置里还是 glow、
    /// 实际跑的却是 wgpu，凡是拿配置比的地方都会恒判"改过" ——
    /// 用户 m45223 报的「浏览器接管页一直挂着一个未保存的东西」就是这个：
    /// 设置页和接管页共用同一条草稿 bar，上面永远写着「已更改 1 项」。
    renderer_now: &'static str,
}

/// 首次点关闭时问用户"退出还是最小化"。
struct CloseAsk {
    /// 勾选"记住我的选择"
    remember: bool,
}

/// 删除任务前的确认：问一句"本地文件要不要一起删"。
///
/// 用户 m15179：「删除文件，是否删除本地文件（还有记住选项）」——
/// `remember` 勾上就把这次的选择写进 `cfg.delete_files_choice`，
/// 之后删除不再弹这个框。
struct DeleteAsk {
    id: u64,
    /// 显示用（文件名或 URL 尾段）
    name: String,
    /// 这个任务有没有落盘路径；没有的话"删文件"这个勾选框没意义
    has_file: bool,
    /// 当前是否勾着"同时删除本地文件"
    delete_files: bool,
    /// 是否记住这次选择
    remember: bool,
}

/// 卸载插件前的确认。
///
/// 用户 m43272：「点卸载的确认弹窗」—— 卸载是不可逆的（目录会被删掉），
/// 但**不会立刻生效**：点确认只是打标记，插件照常跑完这一轮，下次启动
/// 才删目录（同一条消息：「卸载后给标记但是不关闭插件，反正我们都是
/// 重启后自动卸载的」）。
struct UninstallAsk {
    id: String,
    /// 显示用的人类可读名（不是 id）
    name: String,
    /// 插件目录，弹窗里给用户看一眼到底要删哪儿
    dir: String,
}

/// 批量删除前的确认（多选管理，用户 m25107：「没有任务列表的多选管理」）。
///
/// 与单条删除分开一个结构：批量删除不问"要不要连文件一起删"那么细，
/// 但**默认不勾**删文件 —— 一次删十几条时误勾的代价太大。
struct BulkAsk {
    /// 要删的任务 id 快照：确认框开着的时候列表可能因为下载完成而重排，
    /// 不能等到点"删除"时再回头从列表里捞。
    ids: Vec<u64>,
    /// 是否连本地文件一起删
    delete_files: bool,
}

/// 确认之后要做什么（`GrantAsk` 的"剧本"）。
///
/// 用户 m32088：「必须弹窗确认是用户需要（权限单独放行），这样不用信任模式
/// 也行」—— 弹框本身不区分意图，但确认后得知道该替用户接着干哪件事，
/// 否则用户点了「允许」还得再点一次按钮。
enum GrantThen {
    /// 插件页上的通用动作（`Dispatch::Action`）
    Action { action: String },
    /// 作用于单个任务的动作（「⋯」菜单 / 详情页顶栏 / m3u8 的「转 MP4」）
    TaskAction { action: String, task_id: u64 },
    /// 插件页上的命令
    Command { command: String },
}

/// 插件要「危险能力」（跑程序 / 读写文件）时的确认框。
///
/// 只问一次：点「允许」后 `adl_plugin::hostapi::grant` 会把这个插件记进
/// 进程内的放行表，之后同一进程里不再弹（用户 m32176 第 4 条：「应用一直
/// 开着就弹一次…重新开启软件就要重新弹窗」）。整机信任模式下压根不会出现。
struct GrantAsk {
    /// 插件 id（放行表按它记）
    plugin: String,
    /// 显示给人看的插件名（不是 id）
    name: String,
    /// 大标题：这次到底要干什么，一句人话。
    ///
    /// 用户 m41095：「这个权限不知道是干什么的…我觉得可以加一个大标题写是要干什么」。
    /// 光说"它要跑外部程序"没法让人判断该不该点允许 —— 得先说是为了哪件事。
    title: String,
    /// 这句话里要处理的具体对象（文件名），没有就给空串。
    what: String,
    /// 它想要什么能力，人话（来自 manifest 的 `risk_explain`）
    why: String,
    /// 确认之后接的动作
    then: GrantThen,
}

/// 自动动作等放行的请求（后台线程 → 界面线程）。
///
/// 下载完成回调跑在 tokio worker 上，拿不到 `App`，所以只能把"想让用户点
/// 一次允许"这件事塞进队列，由 `fn ui` 每帧取走再弹框（用户 m38685）。
pub(crate) struct GrantReq {
    pub(crate) plugin: String,
    pub(crate) name: String,
    /// 大标题：这次要干什么（见 `GrantAsk::title`）。
    pub(crate) title: String,
    /// 要处理的具体文件（显示用，可为空）。
    pub(crate) what: String,
    pub(crate) why: String,
    pub(crate) action: String,
    pub(crate) task_id: u64,
    /// 有值 = 这一单是「站点解析」等放行，放行后要把解析补上（见
    /// `GrantThen::Resolve`）。动作类请求这里是 `None`。
    pub(crate) resolve: Option<(String, serde_json::Value, String)>,
}

/// 起一个线程去弹系统的「选择文件夹」对话框，立刻返回收结果的 channel。
///
/// `SHBrowseForFolderW` / `osascript choose folder` 都是**模态阻塞**的：
/// 直接在 `update` 里调用，整个界面会连重绘都停住（用户看到的是一张卡死的
/// 旧画面，连"取消"都点不了）。所以必须离开主线程，等结果回来再写回字段。
pub(crate) fn start_pick_folder() -> std::sync::mpsc::Receiver<Option<std::path::PathBuf>> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let picked = platform::pick_folder("选择下载目录");
        // 接收端可能已经丢了（用户切换页面把状态清掉），忽略发送失败。
        let _ = tx.send(picked);
    });
    rx
}

/// 「从压缩包安装插件」的整条链路：选文件 → 解包 → 删包。
///
/// 三件事都是阻塞的（系统对话框要等人点、解包要读磁盘），所以整段丢进
/// 一个线程，只把最终结论送回来 —— `Ok(插件 id)` 或 `Err(给人看的理由)`。
/// 成功之后调用方还要重建 `PluginHooks`、让快照失效，那两步需要 `self`，
/// 不能在这里做。
fn start_install_zip(root: std::path::PathBuf) -> std::sync::mpsc::Receiver<Result<String, String>> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let picked = platform::pick_file("选择插件压缩包", ("插件压缩包", "zip"));
        let Some(zip_path) = picked else {
            // 用户取消：发个空结果让界面把「安装中」的状态收掉。
            let _ = tx.send(Err(String::new()));
            return;
        };
        let res = install::install_zip(&zip_path, &root).map(|inst| inst.id);
        let _ = tx.send(res);
    });
    rx
}

/// 按比例缩放一个颜色的 alpha（保留 RGB）。
///
/// 不能直接用 `gamma_multiply`：它把 RGB 也一起乘，白色卡片淡到一半会变成
/// **灰色**卡片，看起来像蒙了层脏东西，而不是"半透明地浮出来"。
fn fade_color(c: egui::Color32, a: f32) -> egui::Color32 {
    let a = (c.a() as f32 * a.clamp(0.0, 1.0)).round() as u8;
    egui::Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), a)
}

/// 弹窗淡入用的 `Frame`：底色 / 描边 / 阴影一起跟着 `a` 走。
///
/// 为什么要显式给 `Modal` 传 frame：`Modal` 内部是 `Frame::popup(style)` 在
/// **内容画完之后**才 `paint` 卡片，`ui.set_opacity` 只影响"之后画的图元"，
/// 管不到它。不这么写的话，文字在淡入、白卡却是"啪"地一下出现的。
fn fade_frame(ctx: &egui::Context, a: f32) -> egui::Frame {
    // `Context` 没有 `style()`，只有按主题取的 `style_of`；本项目 Light/Dark
    // 装的是同一份样式，取 Light 即可。
    let mut f = egui::Frame::popup(&ctx.style_of(egui::Theme::Light));
    f.fill = fade_color(f.fill, a);
    f.stroke.color = fade_color(f.stroke.color, a);
    f.shadow.color = fade_color(f.shadow.color, a);
    f
}

/// 弹窗淡入时长（秒）。0.14 和 `style.animation_time` 对齐，切换时不打架。
const FADE_SECS: f32 = 0.14;

/// 「新建下载」窗首次弹出时保持置顶的时长。
///
/// 用户 m28371：「第一次弹出来的的时候置顶（就是点下载的时候），后面可以不用
/// 强制置顶，现在好像又一个小问题就是不会置顶」。0.6 秒够它压过浏览器、
/// 让用户看清弹出来的是哪个文件，又不至于挡住他后面继续点下载。
const TOP_HOLD: std::time::Duration = std::time::Duration::from_millis(600);

/// 关掉的「先弹窗、后解析」请求，记号留多久。
///
/// 留着的唯一目的是挡住那包**迟到的地址**：解析要十秒上下，用户关窗之后
/// 它照样会回来。两分钟足够覆盖最慢的一轮取流，又不至于把用户的"我确实
/// 又点了一次同一个视频"永远挡在门外（同一个 key 再来占位包会清掉记号）。
const CANCEL_TTL: std::time::Duration = std::time::Duration::from_secs(120);

/// Edge 扩展商店的详情页（用户 m26072 定的主渠道：让用户从商店装）。
///
/// 用 "扩展详情页" 而不是搜索结果页：搜索结果会随商店排序变化，
/// 里面还可能混进别人的同名扩展；详情页是固定的。ID 由 Edge 分配
/// （CRX ID `ojmgmjjeikafpmldfmlebakickaknmoe`，见 docs/DESIGN.md §13.21）。
const EDGE_STORE_URL: &str =
    "https://microsoftedge.microsoft.com/addons/detail/ojmgmjjeikafpmldfmlebakickaknmoe";

/// 会调用 `adl://` 的扩展 id：商店版 + 开发者模式加载的解压版。
///
/// 解压版的 id 是把目录路径哈希出来的（本机 `E:\ADL\dist\ADL\browser-extension`
/// 对应 `ejmemccpkfeigjnlfljlkcmmecpnadjn`），换个目录就变；两个都列上，
/// 换目录时用户在设置页点一次「修复浏览器接管」就会重新写。
const EDGE_EXT_IDS: &[&str] = &[
    "ojmgmjjeikafpmldfmlebakickaknmoe",
    "ejmemccpkfeigjnlfljlkcmmecpnadjn",
];

/// 侧栏竖条跨行滑动时长。比弹窗稍长一点，滑得太快就看不出"滑"了。
const NAV_SLIDE_SECS: f32 = 0.18;

/// 选中底色淡入的时长，也用于页面内容的下刷淡入。
const NAV_FILL_SECS: f32 = 0.16;

/// 侧栏收起 / 展开的时长。
///
/// 比换页动效长一些：位移 212px 这种幅度，0.16 秒看完只会觉得"闪了一下"，
/// 0.22 秒才看得出是"被推出去"。
const SIDEBAR_SECS: f32 = 0.22;

/// 状态提示条显示时长与"末尾淡出"区间。
const STATUS_SECS: f32 = 6.0;
const STATUS_FADE: f32 = 0.45;

/// 右下角 toast 停留时长与末尾淡出区间。
///
/// 比状态条短：toast 盖在内容上，挡久了烦；重要的事都进「消息」页了。
const TOAST_SECS: f32 = 4.0;
const TOAST_FADE: f32 = 0.35;

/// 消息列表里没量过高度的那一条，先按这个高度占位。
///
/// 消息是变高卡片（正文可能一行、两行、三行），要做到只画看得见的那几条，
/// 就得先知道每条多高 —— 而高度只有画过一次才量得出来。第一帧全用估算值，
/// 量到之后（`App.notice_h`）自动变准。数字取"标题 22 + 正文一行 18 +
/// 上下内边距 18 + 段间距 8"的常见形态。
const NOTICE_EST_H: f32 = 66.0;
/// 时间分隔小标题占的高度（含它上下各 2px 的空隙）。
const NOTICE_HEAD_H: f32 = 26.0;
/// 两条消息之间的间距（与渲染时 `add_space` 的量保持一致）。
const NOTICE_GAP: f32 = 8.0;
/// "已读"改动攒多久才落盘。
///
/// 触控板快速滑动一帧能扫过十几条，记一条写一次盘就是十几毫秒的卡顿。
/// 攒到停手 300ms 后写一次，用户感觉不到差别（已读本来也不是分秒必争的状态）。
const NOTICE_SAVE_IDLE: std::time::Duration = std::time::Duration::from_millis(300);

/// 把主窗口收起来（"缩到托盘"那个动作）。
///
/// 两个平台走的是**两条不同的路**，这是踩过才知道的（用户 m55231/m55285）：
///
/// - Windows/Linux：`Visible(false)` 就是 `ShowWindow(SW_HIDE)`，窗口还在，
///   托盘双击再 `Visible(true)` 能原样捞回来。
/// - macOS：`Visible(false)` 落到 winit 是 `-[NSWindow orderOut:]`
///   （`winit platform_impl/macos/window_delegate.rs:904`），窗口从窗口列表里
///   摘掉而 NSWindow 还活着。麻烦的是 mac 上**没有**一条可靠的路把它
///   orderFront 回来：`ViewportCommand::Focus` 会被
///   `focus_window` 的 `if !is_minimized && is_visible` 直接挡掉
///   （`:1573`），`open .app` 对已经在跑的实例只做 activate 不 orderFront，
///   点 Dock 图标也不会（eframe 根本没接 `Reopen` 事件，
///   `winit_integration.rs` 里搜不到）。表现就是用户说的
///   "任务栏里短暂出现 ADL 下载器，过几秒又没了，界面出不来"。
///
/// 所以 mac 上改用 `Minimized(true)` 缩进 Dock —— dock 图标点一下就回来，
/// 这是 AppKit 自己处理的标准行为，不需要我们去 orderFront。
fn hide_main_window(ctx: &egui::Context) {
    #[cfg(target_os = "macos")]
    {
        // 先真的收进 Dock，再补一个 Visible(true) 保证它是"可见但最小化"，
        // 而不是"不可见" —— 后者就是我们刚修掉的那个死状态。
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
    }
    #[cfg(not(target_os = "macos"))]
    {
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
    }
}

/// 外部程序（转码）进度条目多久没更新就丢掉。
///
/// ffmpeg 每处理一小段就写一行 `out_time_us=`，正常转码期间不会超过几秒；
/// 8 秒没动静基本就是插件线程被杀、ffmpeg 崩了、或者用户直接关了窗口。
/// 不清理的话那条进度会永远停在最后一次的百分比上，比不显示更糟。
const JOB_PROGRESS_TTL: std::time::Duration = std::time::Duration::from_secs(8);

/// 自动检查更新的间隔（用户 m34668 让我定）。
///
/// 定 24 小时的理由：
/// - 启动时查一次已经覆盖了绝大多数场景（用户一天到晚不会重启十几次）；
/// - 下载器常驻几天不关时，一天查一次足够 —— 新版本也不差这几个小时，
///   而这个程序没有后台服务，多查只是白打 GitHub 的 API；
/// - 失败之后单独缩短到 [`UPDATE_RETRY`]，见 `fn logic` 里的分派。
const UPDATE_EVERY: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

/// 检查更新**失败**之后多久再试。
///
/// 不能也等 24 小时：刚开机那一下经常是网络还没通（Wi-Fi 尚在认证、
/// 代理还没起来），失败一次就一整天不查，用户会觉得"自动更新坏了"。
/// 也不能立刻重试：GitHub 限流的响应本来就带 60 秒冷却，1 小时是折中。
const UPDATE_RETRY: std::time::Duration = std::time::Duration::from_secs(3600);

/// 托盘图标的固定身份。
///
/// Windows 用 GUID（而不是 exe 路径 + 进程序号）来记住这个图标在任务栏上的
/// 位置：用户把它从溢出区拖出来之后，下次启动还在原地。随便定一个常量即可，
/// 只要**永远不变**就行 —— 换了 GUID 等于换了一个新图标，位置又重置了。
const TRAY_GUID: u128 = 0x4144_4c31_0000_4000_8000_0000_0000_0001;

/// 弹窗淡入计时器。
///
/// 为什么不用 `ctx.animate_bool`：egui 的动画管理器在**首次**遇到某个 id 时
/// 直接把 `last_value` 初始化成目标值并原样返回，也就是"第一帧就是全不透明"，
/// 根本不会播动画（`animation_manager.rs` 里 `None => insert(...); end`）。
/// 弹窗恰恰每次都换 id、每帧只在打开期间存在，正好踩中这个分支。
///
/// 所以这里自己记时间戳：overlay 身份一变就重置起点，`alpha()` 按经过时间
/// 给出 0→1 的缓出曲线。
struct Fade {
    /// 当前 overlay 的身份（0 = 没有弹窗，1/2/3 = 添加/关闭/命令面板）
    key: u8,
    /// 淡入起点
    start: Option<Instant>,
}

impl Default for Fade {
    fn default() -> Self {
        Self {
            key: 0,
            start: None,
        }
    }
}

impl Fade {
    /// 每帧绘制前调用：overlay 换了就重置起点。
    fn track(&mut self, key: u8) {
        if self.key != key {
            self.key = key;
            self.start = if key == 0 { None } else { Some(Instant::now()) };
        }
    }

    /// 0.0（刚打开）→ 1.0（完全不透明），`dur` 秒内走完，缓出曲线。
    fn alpha(&self, dur: f32) -> f32 {
        let Some(t0) = self.start else {
            return 1.0;
        };
        let t = (t0.elapsed().as_secs_f32() / dur.max(0.001)).clamp(0.0, 1.0);
        // 缓出：开头快、结尾慢，观感比线性"软"。
        1.0 - (1.0 - t) * (1.0 - t)
    }

    /// 是否还在淡入（用来决定要不要继续请求重绘）。
    fn running(&self, dur: f32) -> bool {
        self.start.is_some() && self.alpha(dur) < 1.0
    }
}

impl App {
    fn new(
        cc: &eframe::CreationContext<'_>,
        gui: Arc<Gui>,
        wake: Arc<AtomicBool>,
        suspend: Arc<AtomicBool>,
        resume: Arc<AtomicBool>,
        tray: Option<TrayIcon>,
        tray_status: String,
        recovered: bool,
        // 本次进程**实际**用的渲染后端（"glow" / "wgpu"）。和
        // `cfg.renderer_choice()` 不一定一致：崩溃恢复那次临时上 wgpu 但
        // 不写配置。见字段注释。
        renderer_now: &'static str,
    ) -> Self {
        install_cjk_font(&cc.egui_ctx);
        // 主题令牌与全局 Visuals 全部由 adl-ui 提供：这里不再手工赋值颜色，
        // 换肤只需改 `adl_ui::Palette`。
        adl_ui::Theme::light().install_and_apply(&cc.egui_ctx);

        // 上次标记"卸载"的插件：这一刻才真正删目录。
        //
        // 为什么不点按钮就删：卸载时插件可能正在跑（onProgress 每 64 KB 调
        // 一次），当场 remove_dir_all 会把它脚下的文件抽走。用户 m15179 的
        // 要求就是"等整个软件重启后再删"。这里是启动路径，插件还没加载，
        // 删起来安全。
        //
        // 🔴 必须在读 `cfg` 之前做（用户 m43607：卸载后用托盘「退出并重启」，
        // 插件页显示还没卸载、插件市场却已经能重新安装）。原因：`main()` 里
        // `hooks: Mutex::new(build_hooks(&cfg))` 在 `App::new` **之前**就建好了，
        // 那会儿目录还在、插件被正常加载进 `PluginHooks`。插件页读的是
        // `plugin_snapshot["all"]`（来自 hooks），插件市场读的是磁盘 + 配置 ——
        // 目录删掉之后两边就一个说"还在"、一个说"没了"。
        // 所以顺序必须是：先删目录 → 再重建 hooks → 最后读 cfg。
        run_pending_uninstall(&gui);
        // 用户自己删了插件目录（在资源管理器里直接删），配置里那条开关记录
        // 会留下来，插件市场就一直把它算成「已安装」、再也不给安装按钮
        // （用户 m43272：「删除插件后重启还是已安装的 bug」）。启动时对一遍账。
        prune_missing_plugins(&gui);
        // 上面两步都可能改动配置（清 pending_uninstall、删插件开关记录），
        // 也可能删掉插件目录；hooks 必须按**现在的**磁盘状态重建一次。
        {
            let cfg_now = gui.cfg.lock().unwrap().clone();
            *gui.hooks.lock().unwrap() = build_hooks(&cfg_now);
        }

        let cfg = gui.cfg.lock().unwrap().clone();

        // ADL_TAB 仅用于开发/截图脚本直达某个页面，不写进文档：
        //   home | tasks | plugins | notices | terminal | settings | add | plugin:<pluginId>:<pageId>
        // `add` 现在开一个小窗而不是切页。
        let mut add_open = false;
        let initial_tab = match std::env::var("ADL_TAB").unwrap_or_default().as_str() {
            "add" => {
                add_open = true;
                Tab::Tasks
            }
            "home" => Tab::Home,
            "plugins" => Tab::Plugins,
            "notices" => Tab::Notices,
            "terminal" => Tab::Terminal,
            "settings" => Tab::Settings,
            "browser" => Tab::Browser,
            s if s.starts_with("plugin:") => {
                let mut it = s.trim_start_matches("plugin:").splitn(2, ':');
                let p = it.next().unwrap_or("").to_string();
                let g = it.next().unwrap_or("").to_string();
                Tab::Plugin(p, g)
            }
            // 默认落在主页：用户打开下载器第一件事是看"现在在干什么"，
            // 而主页有统计卡 + 热力图，任务列表反而要再点一下才看得到
            // （用户 m34668：打开软件自动到主页）。
            _ => Tab::Home,
        };

        // 启动时查一次更新（设置里可关）。这里先起，免得在 `Self { .. }`
        // 里再借 `gui` —— 那时 `gui` 已经被移进结构体了。
        let boot_update = if cfg.check_update {
            Some(update::start_check(&gui, String::new()))
        } else {
            None
        };

        Self {
            gui,
            tab: initial_tab,
            add_wins: if add_open {
                vec![addwin::AddWin::empty(0)]
            } else {
                Vec::new()
            },
            add_seq: if add_open { 1 } else { 0 },
            add_cancelled: std::collections::HashMap::new(),
            s_dir: cfg.dir.clone(),
            s_conn: cfg.connections as u64,
            s_limit: cfg.limit,
            s_proxy: cfg.proxy.clone(),
            s_ua: cfg.user_agent.clone(),
            s_mode: if cfg.mode_trusted() { "trusted".into() } else { "safe".into() },
            s_max_tasks: cfg.max_concurrent_tasks as u64,
            s_check_update: cfg.check_update,
            s_update_api: cfg.update_api.clone(),
            s_mirrors: cfg.mirror_prefixes.join("\n"),
            s_market_url: cfg.market_url.clone(),
            // 自启动以注册表为准，不信配置：用户可能在任务管理器的「启动」
            // 页把它关了，那种操作只删注册表项、不会改 config.toml。
            s_auto_start: platform::auto_start_enabled(),
            s_show_on_boot: cfg.show_on_auto_start,
            s_browser_cookies: cfg.browser_send_cookies,
            s_browser_min_mb: cfg.browser_min_mb,
            s_browser_notify_fail: cfg.browser_notify_fail,
            s_browser_allow_launch: cfg.browser_allow_launch,
            s_browser_confirm: cfg.browser_confirm_first,
            s_close_action: if cfg.close_action.trim().is_empty() {
                "tray".to_string()
            } else {
                cfg.close_action.clone()
            },
            s_delete_files: cfg.delete_files_choice,
            s_ui_zoom: cfg.ui_zoom,
            // 草稿按"实际会用什么"初始化，而不是按配置里那个字符串：
            // 配置是 "" 时实际用 glow，草稿就该显示"正常模式"被选中。
            // 草稿的初始值取**本次实际在跑的后端**，不取配置：崩溃恢复那次
            // 实际上了 wgpu 而配置仍是 glow，拿配置比就会在用户什么都没动的
            // 情况下一直显示「已更改 1 项」（m45223）。界面上显示"安全启动"
            // 也是实话 —— 这一刻确实跑在 wgpu 上。
            s_renderer_safe: renderer_now == "wgpu",
            restart_pending: false,
            restart_on_exit: false,
            safe_boot_ask: recovered,
            limit_unit: if cfg.limit_unit.trim().is_empty() {
                "auto".to_string()
            } else {
                cfg.limit_unit.clone()
            },
            sidebar_collapsed: cfg.sidebar_collapsed,
            home_range: Range::Month,
            close_ask: None,
            del_ask: None,
            grant_ask: None,
            uninstall_ask: None,
            status: None,
            plugin_snapshot: json!({}),
            plugin_snapshot_at: Instant::now() - Duration::from_secs(3600),
            disabled_plugins: Vec::new(),
            installed_plugins: Vec::new(),
            history_cache_stamp: None,
            history_cache: None,
            task_view_cache: None,
            plugin_view: None,
            plugin_edit: BTreeMap::new(),
            wake,
            suspend,
            resume,
            power_checked_at: Instant::now() - Duration::from_secs(30),
            power_status: platform::PowerStatus::default(),
            low_power: false,
            term: TerminalState::default(),
            plugins_tab: PluginsTab::Installed,
            _tray: tray,
            tray_status,
            // 静默起的两种来源：开机自启（且用户没要求显示界面）、
            // 被浏览器扩展通过 adl:// 拉起来。后者必须静默 —— 用户正在浏览器
            // 里点下载，这时候弹一个主窗口盖上来是纯打扰。
            boot_hidden: (platform::launched_by_auto_start() && !cfg.show_on_auto_start)
                || platform::launched_by_browser(),
            // 启动那一刻还不知道托盘能不能用，先按"要静默"算：
            // 真藏成功会在 `fn logic` 的 boot_hidden 分支里置 true，
            // 托盘不可用那条路径会置回 false。
            main_hidden: false,
            // 实际用的后端由 `main` 算好后传进来（崩溃恢复那次和配置不一样）。
            renderer_now,
            maximized: false,
            closing: false,
            fade: Fade::default(),
            nav_slide: None,
            page_start: None,
            page_last_tab: None,
            page_fill: 1.0,
            notices: notice::Store::load(),
            toast: None,
            pick_rx: None,
            zip_rx: None,
            task_search: String::new(),
            task_filter: cfg.task_filter.clone(),
            task_sort: cfg.task_sort.clone(),
            hist_search: String::new(),
            hist_filter: "all".to_string(),
            selected: BTreeSet::new(),
            bulk_ask: None,
            bulk_convert: None,
            last_cleanup: Instant::now(),
            notice_h: std::collections::HashMap::new(),
            notices_dirty_at: None,
            market_rx: None,
            market_entries: Vec::new(),
            market_note: None,
            market_installing: None,
            market_install_rx: None,
            market_stage: None,
            market_url: if cfg.market_url.trim().is_empty() {
                market::DEFAULT_INDEX_URL.to_string()
            } else {
                cfg.market_url.clone()
            },
            update_rx: boot_update,
            // 启动那次已经把 24 小时计时起点用了：无论成功失败都从现在重算。
            update_next: if cfg.check_update {
                Some(Instant::now() + UPDATE_EVERY)
            } else {
                None
            },
            update_info: None,
            update_note: None,
            update_dl_rx: None,
            update_downloading: false,
            update_got: 0,
            update_total: 0,
            update_verifying: false,
            update_staged: None,
        }
    }

    fn set_status(&mut self, msg: impl Into<String>, err: bool) {
        self.status = Some((msg.into(), err, Instant::now()));
    }

    /// 可见窗口是否有需要 4 Hz 跟进的状态（下载中的速度、提示条淡出、安装/更新流、
    /// 新建下载小窗等）。空闲时降到 1 Hz，仍能及时收到后台线程的新任务/通知。
    fn wants_fast_repaint(&self) -> bool {
        let downloading = self
            .gui
            .tasks
            .lock()
            .map(|tasks| {
                tasks
                    .iter()
                    .any(|t| matches!(t.status.as_str(), "downloading" | "queued"))
            })
            .unwrap_or(false);
        downloading
            || self.status.is_some()
            || self.toast.is_some()
            || self.notices_dirty_at.is_some()
            || self.bulk_convert.is_some()
            || self.update_downloading
            || self.update_rx.is_some()
            || self.update_dl_rx.is_some()
            || self.market_rx.is_some()
            || self.market_installing.is_some()
            || self.market_install_rx.is_some()
            || !self.add_wins.is_empty()
    }

    /// 每 3 秒读一次电源状态；Windows 电池或系统节能模式时，让 adl-ui 的
    /// 持续边框动效自动降帧（插电 30fps / 省电 15fps）。`ADL_LOW_POWER=1`
    /// 可强制开启省电节奏，方便插电时也能对比验证。
    fn refresh_power_mode(&mut self, ctx: &egui::Context) {
        if self.power_checked_at.elapsed() >= Duration::from_secs(3) {
            self.power_status = platform::power_status();
            let forced = std::env::var("ADL_LOW_POWER")
                .map(|v| {
                    let v = v.trim().to_ascii_lowercase();
                    !(v.is_empty() || v == "0" || v == "off" || v == "false")
                })
                .unwrap_or(false);
            let low = forced || self.power_status.low_power();
            if low != self.low_power {
                logfile::log(&format!(
                    "[power] low_power={low} ac={} battery={:?}% saver={}",
                    self.power_status.on_ac,
                    self.power_status.battery_percent,
                    self.power_status.battery_saver
                ));
            }
            self.low_power = low;
            self.power_checked_at = Instant::now();
        }
        platform::set_low_power_hint(self.low_power);
        adl_ui::widgets::set_low_power_mode(ctx, self.low_power);
    }

    /// 记一条消息：落盘 + 立刻弹 toast。
    ///
    /// `set_status` 那条 6 秒就消失，重要事件（下完 / 失败 / 插件通知）
    /// 走这里才翻得回来。
    fn notify(&mut self, level: notice::Level, title: impl Into<String>, body: impl Into<String>) {
        let title = title.into();
        let body = body.into();
        self.notices.push(level, title.clone(), body.clone());
        self.notices.save();
        self.toast = Some((
            notice::Notice {
                id: 0,
                level,
                title,
                body,
                at: adl_app::history::now_unix(),
                read: false,
            },
            Instant::now(),
        ));
    }

    fn refresh_plugin_snapshot(&mut self) {
        // 插件清单/设置不会自己凭空变化：配置改动、安装卸载都会把
        // `plugin_snapshot_at` 拨回过去强制立刻刷新。常驻兜底轮询从 1.2s
        // 放宽到 5s，省掉下载动画期间每两秒一轮的目录扫描 + manifest 解析。
        if self.plugin_snapshot_at.elapsed() < Duration::from_secs(5) {
            return;
        }
        let hooks = self.gui.hooks.lock().unwrap().clone();
        let snapshot = hooks.ui_snapshot(&load_plugin_settings());
        let root = plugins_root();
        // 停用插件不在 hooks 快照里，市场「已装」还要看目录 / 配置。两件都只在
        // 快照刷新时扫盘，不再放进每帧绘制函数里反复 read_dir + 解析 manifest。
        let known: Vec<String> = snapshot
            .get("all")
            .and_then(|x| x.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|p| p.get("id").and_then(Value::as_str).map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        self.disabled_plugins = plugins::disabled_plugin_entries(root.as_ref(), &known);
        let mut installed = plugins::installed_ids(root.as_ref());
        {
            let cfg = self.gui.cfg.lock().unwrap();
            // 配置里预留的 id（例如等待卸载的）也算市场口径里的已安装。
            for id in cfg.plugins.keys().chain(cfg.pending_uninstall.iter()) {
                if !installed.iter().any(|x| x == id) {
                    installed.push(id.clone());
                }
            }
        }
        self.installed_plugins = installed;
        self.plugin_snapshot = snapshot;
        if std::env::var_os("ADL_DEBUG_PLUGINS").is_some() {
            eprintln!(
                "[dbg] all = {}",
                serde_json::to_string(&self.plugin_snapshot.get("all")).unwrap_or_default()
            );
        }
        self.plugin_snapshot_at = Instant::now();
    }

    /// 取当前历史台账的只读快照。磁盘文件没变时直接复用上次解析结果；
    /// CLI / 后台任务写入会改 mtime/长度，下一次调用自动重载，不需要手动广播。
    fn history_cached(&mut self) -> Arc<adl_app::history::History> {
        let stamp = std::fs::metadata(adl_app::history::history_path())
            .ok()
            .and_then(|m| m.modified().ok().map(|t| (t, m.len())));
        if self.history_cache.is_none() || self.history_cache_stamp != stamp {
            self.history_cache = Some(Arc::new(adl_app::history::History::load()));
            self.history_cache_stamp = stamp;
        }
        Arc::clone(self.history_cache.as_ref().expect("刚刚已填充"))
    }

    /// 任务页的只读快照按版本号缓存。下载动画以 25fps 重绘整窗，但任务表
    /// 只在进度落表（350/600ms）或增删/状态转换时变化；中间帧直接拿同一个
    /// `Arc<Vec<TaskView>>`，不再每帧锁表克隆所有 URL/路径/runs。
    fn tasks_cached(&mut self) -> Arc<Vec<TaskView>> {
        let rev = self.gui.task_rev.load(Ordering::Acquire);
        if let Some((cached_rev, data)) = &self.task_view_cache {
            if *cached_rev == rev {
                return Arc::clone(data);
            }
        }
        let data = Arc::new(snapshot(&self.gui));
        self.task_view_cache = Some((rev, Arc::clone(&data)));
        data
    }

    fn reload_plugin_view(&mut self) {
        if let Tab::Plugin(plugin, page) = self.tab.clone() {
            let hooks = self.gui.hooks.lock().unwrap().clone();
            let ctx = json!({});
            self.plugin_view = hooks.render(&plugin, &page, &ctx);
        }
    }

    /// 把一个「新建下载」小窗里的内容提交成任务，成功后关掉那个小窗。
    ///
    /// 用户 m27046 要的是"每个下载一个小窗"，所以入口是窗口 id 而不是
    /// 一份全局表单：小窗里的字段本来就互不相干，提交也只影响自己那一条。
    fn do_add_win(&mut self, wid: u64) {
        let Some(w) = self.add_wins.iter().find(|w| w.id == wid) else {
            return;
        };
        let url = w.url.trim().to_string();
        if url.is_empty() {
            if let Some(w) = self.add_wins.iter_mut().find(|w| w.id == wid) {
                w.error = "请先粘贴下载地址（http/https）。".to_string();
            }
            self.set_status("请填写下载地址", true);
            return;
        }
        // 多行粘贴 = 批量添加。文件名/UA/目录只对单条有意义，批量时忽略。
        if url.contains('\n') {
            let (ok, errs) = add_batch(&self.gui, &url);
            if ok == 0 && !errs.is_empty() {
                if let Some(w) = self.add_wins.iter_mut().find(|w| w.id == wid) {
                    w.error = format!("一条都没加进去：{}", errs[0]);
                }
                self.set_status(format!("一条都没加进去：{}", errs[0]), true);
                return;
            }
            let msg = if errs.is_empty() {
                format!("已添加 {ok} 条任务")
            } else {
                format!("已添加 {ok} 条，跳过 {} 条（{}）", errs.len(), errs[0])
            };
            self.set_status(msg, false);
            self.add_wins.retain(|w| w.id != wid);
            self.switch_tab(Tab::Tasks);
            return;
        }
        let args = addwin::to_args(w);
        match add_task(&self.gui, &args) {
            Ok(v) => {
                let id = v.get("id").and_then(|x| x.as_u64()).unwrap_or(0);
                let queued = v.get("queued").and_then(|x| x.as_bool()).unwrap_or(false);
                if queued {
                    self.set_status(format!("已加入队列 #{id}（同时在下的任务已满）"), false);
                } else {
                    self.set_status(format!("已添加任务 #{id}"), false);
                }
                self.add_wins.retain(|w| w.id != wid);
                self.switch_tab(Tab::Tasks);
            }
            Err(e) => {
                // 独立小窗在后台/置顶时，主窗口状态栏可能完全看不见；
                // 把失败原因也写回同一扇窗，用户才知道要改哪里。
                if let Some(w) = self.add_wins.iter_mut().find(|w| w.id == wid) {
                    w.error = e.clone();
                }
                self.set_status(e, true);
            }
        }
    }

    fn do_save_settings(&mut self) {
        // `http1` 不再暴露给用户（自动协商失败会自己退回 HTTP/1.1），
        // 这里仍原样带上当前配置值，避免保存时把它重置。
        let http1 = self.gui.cfg.lock().unwrap().http1;
        let args = json!({
            "dir": self.s_dir,
            "connections": self.s_conn,
            "limit": self.s_limit,
            "proxy": self.s_proxy,
            "mode": self.s_mode,
            "http1": http1,
            "limit_unit": self.limit_unit,
            // 空字符串 = 回到内置默认 UA（引擎侧 user_agent_opt() 返回 None）
            "user_agent": self.s_ua,
            // 下面几项以前是"一改就落盘"，现在和别的设置一样走草稿
            "max_concurrent_tasks": self.s_max_tasks,
            "check_update": self.s_check_update,
            // 换源三项（用户 m41579）：自动更新接口、下载加速镜像前缀、
            // 插件市场索引。空串/空列表都表示"回到内置默认"。
            "update_api": self.s_update_api,
            "mirror_prefixes": self
                .s_mirrors
                .lines()
                .map(|l| l.trim())
                .filter(|l| !l.is_empty())
                .collect::<Vec<_>>(),
            "market_url": self.s_market_url,
            "auto_start": self.s_auto_start,
            "show_on_auto_start": self.s_show_on_boot,
            "close_action": self.s_close_action,
            // 浏览器接管：端口/规则都在桌面端调，扩展只留一个开关（m24075）
            "browser_send_cookies": self.s_browser_cookies,
            "browser_min_mb": self.s_browser_min_mb,
            "browser_notify_fail": self.s_browser_notify_fail,
            "browser_allow_launch": self.s_browser_allow_launch,
            "browser_confirm_first": self.s_browser_confirm,
            // 删除任务时要不要连文件一起删：None 也要显式传，否则用户
            // 从"总是删文件"改回"每次问"时会被 `if let Some` 忽略掉。
            "delete_files_choice": match self.s_delete_files {
                None => Value::Null,
                Some(b) => json!(b),
            },
            // 界面缩放：0 = 跟随系统，别的值按倍率叠加在系统缩放之上。
            "ui_zoom": self.s_ui_zoom,
            // 渲染后端：true = 安全启动（wgpu），false = 正常模式（glow）。
            "renderer": if self.s_renderer_safe { "wgpu" } else { "" },
        });
        // 渲染后端改了要重启才生效 —— 先记住"改没改"，保存流程末尾据此决定
        // 是弹一句提示还是直接重启（用户 m42209：「改了保存后直接重启这个
        // 软件就行了」）。
        let renderer_changed = self.s_renderer_safe != (self.renderer_now == "wgpu");
        match set_settings(&self.gui, &args) {
            Ok(_) => {
                // 自启动真正的动作在注册表里，配置项只是个记录。写失败
                // （组策略禁用 Run 项、注册表被锁）必须当场说出来，
                // 否则用户以为开了、重启一看没自启。
                if let Err(e) = platform::set_auto_start(self.s_auto_start) {
                    self.set_status(format!("设置已保存，但自启动没改成: {e}"), true);
                } else {
                    self.set_status("已保存设置", false);
                }
                // 队列上限可能被调大了，立刻看一眼有没有空位可以补。
                queue_fn::pump_queue(&self.gui);
                // 市场索引地址可能刚被改过 —— 这里同步"当前实际用的 URL"，
                // 否则插件页还会拿旧地址去拉（`App.market_url` 是启动时算的）。
                {
                    let cfg = self.gui.cfg.lock().unwrap();
                    self.market_url = if cfg.market_url.trim().is_empty() {
                        market::DEFAULT_INDEX_URL.to_string()
                    } else {
                        cfg.market_url.clone()
                    };
                }
                self.plugin_snapshot_at = Instant::now() - Duration::from_secs(3600);
                if renderer_changed {
                    // 用户 m42209：「改了保存后直接重启这个软件就行了」。
                    // 后端是 `run_native` 之前定的，改配置不重启等于没改，
                    // 所以这里不再多问一句 —— 配置已经落盘，下一帧发 Close
                    // 让 `fn ui` 走一遍正常退出（存任务表、销毁托盘）。
                    self.restart_pending = true;
                }
            }
            Err(e) => self.set_status(e, true),
        }
    }

    /// 把草稿字段全部重置回已保存的配置（「取消」按钮）。
    fn reset_settings_draft(&mut self) {
        let cfg = self.gui.cfg.lock().unwrap().clone();
        self.s_dir = cfg.dir.clone();
        self.s_conn = cfg.connections as u64;
        self.s_limit = cfg.limit;
        self.s_proxy = cfg.proxy.clone();
        self.s_ua = cfg.user_agent.clone();
        self.s_mode = if cfg.mode_trusted() {
            "trusted".into()
        } else {
            "safe".into()
        };
        self.s_max_tasks = cfg.max_concurrent_tasks as u64;
        self.s_check_update = cfg.check_update;
        self.s_update_api = cfg.update_api.clone();
        self.s_mirrors = cfg.mirror_prefixes.join("\n");
        self.s_market_url = cfg.market_url.clone();
        // 「取消」把自启动也退回注册表的当前实际状态（不是配置里的值）：
        // 用户改了开关但没保存，取消就该回到"现在真的会怎样"。
        self.s_auto_start = platform::auto_start_enabled();
        self.s_show_on_boot = cfg.show_on_auto_start;
        self.s_browser_cookies = cfg.browser_send_cookies;
        self.s_browser_min_mb = cfg.browser_min_mb;
        self.s_browser_notify_fail = cfg.browser_notify_fail;
        self.s_browser_allow_launch = cfg.browser_allow_launch;
        self.s_browser_confirm = cfg.browser_confirm_first;
        self.s_close_action = if cfg.close_action.trim().is_empty() {
            "tray".to_string()
        } else {
            cfg.close_action.clone()
        };
        self.s_delete_files = cfg.delete_files_choice;
        self.s_ui_zoom = cfg.ui_zoom;
        // 「取消」退回**现在真的在跑的**后端（不是配置里的值），与脏计数同口径。
        self.s_renderer_safe = self.renderer_now == "wgpu";
        self.limit_unit = if cfg.limit_unit.trim().is_empty() {
            "auto".to_string()
        } else {
            cfg.limit_unit.clone()
        };
    }

    /// 设置页的草稿与已保存配置差了几项。
    ///
    /// 每帧现算，**不缓存脏标记**：用户把一个值改回去时计数必须跟着减，
    /// 脏标记做不到这件事（除非每次编辑都反查原值，那就等于现算了）。
    fn settings_dirty_count(&self) -> usize {
        let cfg = self.gui.cfg.lock().unwrap();
        let cfg_limit_unit = if cfg.limit_unit.trim().is_empty() {
            "auto".to_string()
        } else {
            cfg.limit_unit.clone()
        };
        let cfg_mode = if cfg.mode_trusted() {
            "trusted".to_string()
        } else {
            "safe".to_string()
        };
        let cfg_close = if cfg.close_action.trim().is_empty() {
            "tray".to_string()
        } else {
            cfg.close_action.clone()
        };
        let cfg_delete_files = cfg.delete_files_choice;
        let mut n = 0usize;
        if self.s_conn as usize != cfg.connections {
            n += 1;
        }
        if self.s_limit != cfg.limit {
            n += 1;
        }
        if self.limit_unit != cfg_limit_unit {
            n += 1;
        }
        if self.s_dir.trim() != cfg.dir.trim() {
            n += 1;
        }
        if self.s_proxy.trim() != cfg.proxy.trim() {
            n += 1;
        }
        if self.s_ua.trim() != cfg.user_agent.trim() {
            n += 1;
        }
        if self.s_mode != cfg_mode {
            n += 1;
        }
        if self.s_max_tasks as usize != cfg.max_concurrent_tasks {
            n += 1;
        }
        if self.s_check_update != cfg.check_update {
            n += 1;
        }
        if self.s_update_api.trim() != cfg.update_api.trim() {
            n += 1;
        }
        // 镜像按"有效行"比：多敲几个空行、行尾多个空格不该算改动。
        let draft_mirrors: Vec<&str> = self
            .s_mirrors
            .lines()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty())
            .collect();
        let saved_mirrors: Vec<&str> = cfg
            .mirror_prefixes
            .iter()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty())
            .collect();
        if draft_mirrors != saved_mirrors {
            n += 1;
        }
        if self.s_market_url.trim() != cfg.market_url.trim() {
            n += 1;
        }
        // 自启动跟**注册表实际状态**比，不跟配置比：任务管理器里关掉自启动
        // 只删注册表项，配置里还留着 true，拿配置比会永远显示"已更改"。
        if self.s_auto_start != platform::auto_start_enabled() {
            n += 1;
        }
        if self.s_show_on_boot != cfg.show_on_auto_start {
            n += 1;
        }
        if self.s_browser_cookies != cfg.browser_send_cookies {
            n += 1;
        }
        if self.s_browser_min_mb != cfg.browser_min_mb {
            n += 1;
        }
        if self.s_browser_notify_fail != cfg.browser_notify_fail {
            n += 1;
        }
        if self.s_browser_allow_launch != cfg.browser_allow_launch {
            n += 1;
        }
        if self.s_browser_confirm != cfg.browser_confirm_first {
            n += 1;
        }
        if self.s_close_action != cfg_close {
            n += 1;
        }
        if self.s_delete_files != cfg_delete_files {
            n += 1;
        }
        // 浮点比较：都是 0.0 / 都夹到 1.0 的两种情况要视为相同，否则
        // 跟随系统时永远显示"已更改 1 项"。
        if (self.s_ui_zoom.max(0.0) - cfg.ui_zoom.max(0.0)).abs() > 0.001 {
            n += 1;
        }
        // 渲染后端跟"**本次实际在跑的**那个"比，不跟配置比：崩溃恢复那次
        // 实际上了 wgpu 但配置没动，拿配置比就永远显示"已更改"（m45223）。
        if self.s_renderer_safe != (self.renderer_now == "wgpu") {
            n += 1;
        }
        n
    }

    /// 设置页顶部那条固定工具条：保存 / 取消 / 已更改 N 项。
    ///
    /// 它必须画在页面级 `ScrollArea` **外面**（用户 m19629：把「保存设置」
    /// 从页面底部挪到「设置」标题下面），否则一滚动就跟着往上跑，设置页
    /// 又有十来张卡片，改完最后一项还得滚回底部才能保存。
    fn settings_bar(&mut self, ui: &mut egui::Ui) -> bool {
        let dirty = self.settings_dirty_count();
        let mut save = false;
        let mut cancel = false;
        adl_ui::widgets::card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                if dirty == 0 {
                    ui.label(
                        egui::RichText::new("没有未保存的更改")
                            .size(12.5)
                            .color(muted()),
                    );
                } else {
                    adl_ui::widgets::badge(
                        ui,
                        &format!("已更改 {dirty} 项"),
                        pal().warn,
                    );
                    ui.label(
                        egui::RichText::new("改动只是预演，点「保存设置」才生效")
                            .size(12.0)
                            .color(muted()),
                    );
                }
                // 按钮靠右：`right_to_left` 里第一个 add 落在最右边，
                // 所以视觉顺序"取消 → 保存"要倒着 add。
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    if ui.button("保存设置").clicked() {
                        save = true;
                    }
                    if ui
                        .add_enabled(dirty > 0, egui::Button::new("取消"))
                        .clicked()
                    {
                        cancel = true;
                    }
                });
            });
        });
        if cancel {
            self.reset_settings_draft();
            self.set_status("已撤销未保存的更改", false);
        }
        save
    }

    /// 关闭行为：记住用户的选择并落盘。
    fn remember_close_action(&mut self, action: &str) {
        {
            let mut cfg = self.gui.cfg.lock().unwrap();
            cfg.close_action = action.to_string();
            let _ = cfg.save();
        }
        self.close_ask = None;
        if action == "tray" {
            self.set_status("已记住：关闭时最小化到托盘（下载继续）", false);
        } else {
            self.set_status("已记住：关闭时退出程序", false);
        }
    }

    /// 移除所有已完成的任务（只从列表里删，不碰磁盘文件）。
    ///
    /// 顶栏"后台任务"下拉里的「清空已完成」用它 —— 磁盘上的文件是用户
    /// 自己下的东西，清理界面不该顺手删掉。
    fn clear_finished(&mut self) {
        {
            let mut tasks = self.gui.tasks.lock().unwrap();
            tasks.retain(|t| t.status != "completed");
        }
        // 列表变了就等于用户改过任务表：落盘，否则重启后已完成的任务
        // 又"复活"回列表里。
        save_tasks(&self.gui);
    }

    /// 这个插件跑动作之前要不要先问一句。
    ///
    /// 不需要问的两种情况：整机已经在信任模式；或者用户这次开机之后已经
    /// 对它点过「允许」（`hostapi::is_granted`）。其余一律先弹确认框 ——
    /// 用户 m32088 的原话是「必须弹窗确认是用户需要（权限单独放行），
    /// 这样不用信任模式也行」。
    fn needs_grant(&self, plugin: &str) -> bool {
        let granted = adl_plugin::hostapi::is_granted(plugin);
        if granted {
            return false;
        }
        // 信任模式下 `trusted` 为真，也不需要问。
        let trusted = self
            .plugin_snapshot
            .get("all")
            .and_then(|x| x.as_array())
            .map(|arr| {
                arr.iter().any(|p| {
                    p.get("id").and_then(|v| v.as_str()) == Some(plugin)
                        && p.get("trusted").and_then(|v| v.as_bool()).unwrap_or(false)
                })
            })
            .unwrap_or(false);
        !trusted
    }

    /// 拼一个「要危险能力」的确认框，`then` 是用户点「允许」之后接着做的事。
    ///
    /// `title` 是这次要干什么（大标题），`what` 是具体对象（文件名之类）——
    /// 用户 m41095：「这个权限不知道是干什么的…我觉得可以加一个大标题写是要干什么」。
    fn grant_prompt(
        &self,
        plugin: &str,
        title: String,
        what: String,
        then: GrantThen,
    ) -> GrantAsk {
        let entry = self
            .plugin_snapshot
            .get("all")
            .and_then(|x| x.as_array())
            .and_then(|arr| {
                arr.iter()
                    .find(|p| p.get("id").and_then(|v| v.as_str()) == Some(plugin))
            });
        let name = entry
            .and_then(|p| p.get("name"))
            .and_then(|v| v.as_str())
            .unwrap_or(plugin)
            .to_string();
        let why = entry
            .and_then(|p| p.get("risk_explain"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "它需要运行程序或读写文件的能力。".to_string());
        GrantAsk {
            plugin: plugin.to_string(),
            name,
            title,
            what,
            why,
            then,
        }
    }

    /// 插件在 `[[ui.actions]]` 里声明的中文名（`label`），找不到返回 `None`。
    fn action_label(&self, plugin: &str, action: &str) -> Option<String> {
        self.plugin_snapshot
            .get("actions")
            .and_then(|x| x.as_array())
            .and_then(|arr| {
                arr.iter()
                    .find(|a| {
                        a.get("plugin").and_then(|v| v.as_str()) == Some(plugin)
                            && a.get("id").and_then(|v| v.as_str()) == Some(action)
                    })
                    .and_then(|a| a.get("label"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
            })
    }

    /// 「作用于某个任务的动作」这次到底在干什么 —— `(大标题, 文件名)`。
    ///
    /// 有配套音频轨的那一单，标题直接说人话：用户此刻最需要知道的是
    /// "这条下载还缺声音"，而不是插件叫什么名字。
    fn task_action_words(&self, plugin: &str, action: &str, id: u64) -> (String, String) {
        let name = snapshot_one(&self.gui, id)
            .map(|t| display_name(&t))
            .unwrap_or_default();
        let has_audio = self
            .gui
            .tasks
            .lock()
            .unwrap()
            .iter()
            .find(|t| t.id == id)
            .and_then(|t| t.audio.clone())
            .map(|a| !a.trim().is_empty())
            .unwrap_or(false);
        let title = if has_audio {
            "把音轨接上，做成能播的视频".to_string()
        } else {
            self.action_label(plugin, action)
                .unwrap_or_else(|| "处理这个文件".to_string())
        };
        let what = if name.trim().is_empty() {
            "这个文件".to_string()
        } else {
            name
        };
        (title, what)
    }

    fn run_action(&mut self, plugin: &str, action: &str) {
        if self.needs_grant(plugin) {
            let title = self
                .action_label(plugin, action)
                .unwrap_or_else(|| "运行这个插件动作".to_string());
            let ask = self.grant_prompt(
                plugin,
                title,
                String::new(),
                GrantThen::Action {
                    action: action.to_string(),
                },
            );
            self.grant_ask = Some(ask);
            return;
        }
        self.do_run_action(plugin, action);
    }

    fn do_run_action(&mut self, plugin: &str, action: &str) {
        let hooks = self.gui.hooks.lock().unwrap().clone();
        match hooks.run_action(plugin, action, &json!({})) {
            Some(v) => {
                let msg = v
                    .get("message")
                    .and_then(|x| x.as_str())
                    .unwrap_or("插件动作已执行")
                    .to_string();
                self.set_status(msg, false);
                self.reload_plugin_view();
            }
            None => self.set_status("插件没有应答，可能还在跑或在后台出错了，看看消息中心", true),
        }
    }

    fn run_command(&mut self, plugin: &str, command: &str) {
        if self.needs_grant(plugin) {
            let ask = self.grant_prompt(
                plugin,
                format!("运行命令：{command}"),
                String::new(),
                GrantThen::Command {
                    command: command.to_string(),
                },
            );
            self.grant_ask = Some(ask);
            return;
        }
        self.do_run_command(plugin, command);
    }

    fn do_run_command(&mut self, plugin: &str, command: &str) {
        let hooks = self.gui.hooks.lock().unwrap().clone();
        match hooks.run_command(plugin, command) {
            Some(v) => {
                let msg = v
                    .get("message")
                    .and_then(|x| x.as_str())
                    .unwrap_or("命令已执行")
                    .to_string();
                self.set_status(msg, false);
            }
            None => self.set_status("命令没有返回结果", true),
        }
    }

    /// 执行「作用于单个任务」的插件动作，把任务的文件信息塞进 payload。
    ///
    /// 插件拿不到全局任务表（`getTask` 在宿主里还是空实现），所以这里
    /// 主动把 `path` / `dir` / `url` / `name` 一起递过去 —— 媒体插件至少
    /// 得知道要转哪个文件。
    ///
    /// 🔴 **必须丢到子线程**：转码一个 1 GB 的视频要几分钟，而 `run_action`
    /// 是同步等待 JS 返回的。在 UI 线程上直接调，整个窗口会卡死到转完为止。
    /// 结果从 `pending_notices` 回来，走的是和后台下载任务同一条通道。
    fn run_task_action(&mut self, plugin: &str, action: &str, id: u64) {
        if self.needs_grant(plugin) {
            let (title, what) = self.task_action_words(plugin, action, id);
            let ask = self.grant_prompt(
                plugin,
                title,
                what,
                GrantThen::TaskAction {
                    action: action.to_string(),
                    task_id: id,
                },
            );
            self.grant_ask = Some(ask);
            return;
        }
        self.do_run_task_action(plugin, action, id);
    }

    fn do_run_task_action(&mut self, plugin: &str, action: &str, id: u64) {
        let task = snapshot_one(&self.gui, id);
        let Some(t) = task else {
            self.set_status(format!("任务 #{id} 已经不在了"), true);
            return;
        };
        if t.path.as_ref().map(|p| p.is_empty()).unwrap_or(true) {
            self.set_status("这个任务还没有落盘文件，等下载完再操作", true);
            return;
        }
        let name = display_name(&t);
        // 手动点的动作也要带音频轨：用户下完分轨视频点「合并音轨」时，
        // 插件需要这条地址（`spawn_auto_actions` 走的是同一个 payload 形状）。
        let audio = {
            let tasks = self.gui.tasks.lock().unwrap();
            tasks
                .iter()
                .find(|x| x.id == id)
                .and_then(|x| x.audio.clone())
                .unwrap_or_default()
        };
        let payload = json!({
            "taskId": t.id,
            "url": t.url,
            "name": name,
            "path": t.path,
            "dir": t.dir,
            "status": t.status,
            "total": t.total,
            "audio": audio,
        });
        let hooks = self.gui.hooks.lock().unwrap().clone();
        let gui = self.gui.clone();
        let plugin = plugin.to_string();
        let action = action.to_string();
        self.set_status(format!("已交给插件处理：{name}"), false);
        std::thread::spawn(move || {
            let res = hooks.run_action(&plugin, &action, &payload);
            // 动作结束（无论成败）都清掉这个插件的进度条：成功时它会停在
            // 100%，失败时停在半路，两种都不该继续挂在那里当"还在转"。
            adl_plugin::hostapi::clear_progress(&plugin);
            let (level, title, body) = match res {
                Some(v) => {
                    let ok = v.get("ok").and_then(|x| x.as_bool()).unwrap_or(true);
                    let msg = v
                        .get("message")
                        .and_then(|x| x.as_str())
                        .unwrap_or(if ok { "插件动作已完成" } else { "插件动作失败" })
                        .to_string();
                    let lv = if ok {
                        crate::notice::Level::Ok
                    } else {
                        crate::notice::Level::Error
                    };
                    (lv, format!("{plugin} · {name}"), msg)
                }
                None => (
                    crate::notice::Level::Warn,
                    format!("{plugin} · {name}"),
                    // 走到这里只有两种可能：插件线程已经没了，或者动作真跑过了
                    // `action_timeout_ms` 还在挂。以前 3 秒预算时它天天误报，
                    // 用户会以为插件坏了（m34428）。
                    "插件没有应答（可能卡住了，或者已经崩溃），这个动作的结果不确定。"
                        .to_string(),
                ),
            };
            if let Ok(mut q) = gui.pending_notices.lock() {
                q.push((level, title, body));
            }
        });
    }
}

// ───────────────────────── 主题（来自 adl-ui） ─────────────────────────

/// 主题令牌的唯一来源是 `adl_ui::theme`，这里只做短名转发。
///
/// 以前这些是散在本文件里的 `const teal(): Color32 = ...`，想加深色模式
/// 或换配色得改几十处；现在换 `adl_ui::Palette` 一处即可。
fn theme() -> adl_ui::Theme {
    adl_ui::Theme::get()
}
fn pal() -> adl_ui::Palette {
    theme().palette
}
fn teal() -> egui::Color32 {
    pal().accent
}
fn muted() -> egui::Color32 {
    pal().muted
}
fn ink() -> egui::Color32 {
    pal().ink
}

/// 弹出菜单里的一项：平时无框，鼠标扫过时浮出浅底。
///
/// 之前这些项都写成 `Button::new(..).frame(false)`，`frame(false)` 是把
/// **整块**框连同 hover 底色一起关掉，于是菜单打开后完全看不出鼠标停在哪
/// 一项上（用户 m35514：「点更多操作的三个点的时候没法看到鼠标选中了哪一个」）。
///
/// `frame(true).frame_when_inactive(false)` 才是想要的那个组合：非活动态不
/// 画框，一旦 hover / 按下就用主题的 `widgets.hovered.weak_bg_fill` 铺底色。
fn menu_item(ui: &mut egui::Ui, text: impl Into<egui::WidgetText>) -> egui::Response {
    ui.add(
        egui::Button::new(text)
            .frame(true)
            .frame_when_inactive(false),
    )
}

/// 设置卡的小节标题：`dirty == true` 时用强调色，提示"这张卡里改过东西"。
///
/// 用户 m19629 要求"改了就是绿色的"，指的就是这种即时反馈：
/// 草稿改过但还没保存的项是绿的，下面再用 `hint_was` 把原值用黄字标出来。
fn dirty_title(ui: &mut egui::Ui, title: &str, dirty: bool) {
    let color = if dirty { pal().accent } else { pal().ink };
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        ui.label(
            egui::RichText::new(title)
                .size(theme().text.section)
                .strong()
                .color(color),
        );
        if dirty {
            adl_ui::widgets::badge(ui, "已修改", pal().accent);
        }
    });
}
/// 界面缩放的人类可读标签：`0.0` = 跟随系统，其余按百分比。
///
/// 设置页「原：…」和状态提示两处共用，避免两处各写一遍格式化。
fn zoom_label(z: f32) -> String {
    if z <= 0.0 {
        "跟随系统".to_string()
    } else {
        format!("{:.0}%", z * 100.0)
    }
}

/// 渲染后端的人类可读标签。
///
/// 传进来的是 `Config::renderer_choice()` 的返回值（`"glow"` / `"wgpu"`），
/// 不是配置里那个可能为空的字符串 —— 设置页要显示的是"现在实际在用哪个"。
fn renderer_label(choice: &str) -> &'static str {
    // macOS 上两个后端的语义与 Windows 不同（见设置页那段注释）：
    // 那边没有"省内存的 glow"，wgpu 才是 Metal、glow 是已弃用的 OpenGL。
    // 🔴 两个平台的映射方向是反的，别照抄：
    //    Windows: 0=glow(省内存) 1=wgpu(安全启动)
    //    macOS:   1=wgpu(Metal)  0=glow(OpenGL)
    if cfg!(target_os = "macos") {
        return if choice == "wgpu" {
            "Metal（推荐）"
        } else {
            "OpenGL（兼容）"
        };
    }
    if choice == "wgpu" {
        "安全启动（wgpu）"
    } else {
        "正常模式（省内存）"
    }
}

/// 侧栏左右内边距，必须与 `sidebar_frame()` 的 `Margin::symmetric(12, 14)`
/// 保持一致：面板内的可用宽度已经是 `sidebar_w - 2*PAD`，内容再按
/// `sidebar_w` 定宽就会溢出 24px，导航项的右侧圆角正好被面板裁平。
const SIDEBAR_PAD: f32 = 12.0;
fn sidebar_w() -> f32 {
    theme().spacing.sidebar_w
}
// 顶栏已并进主区外壳（不再是独立的 Panel），这个高度只作为
// chips 行的视觉参考值保留，避免主题里删字段引起大范围改动；
// 目前没有调用点，留着说明"这里曾经有一条顶栏"。
#[allow(dead_code)]
fn topbar_h() -> f32 {
    theme().spacing.topbar_h
}
fn titlebar_h() -> f32 {
    theme().spacing.titlebar_h
}

/// 自绘标题栏（白底、无描边）
fn titlebar_frame() -> egui::Frame {
    theme().titlebar_frame()
}

/// 整高侧边栏：白底
fn sidebar_frame() -> egui::Frame {
    theme().sidebar_frame()
}

/// 右侧主区外壳：浅底 + 左上圆角
fn shell_frame() -> egui::Frame {
    theme().shell_frame()
}

/// 设置页左侧标签格、表格单元格、导航项、顶栏按钮等已统一迁到
/// `adl_ui::widgets` / `adl_ui::table`，本文件只保留页面组装逻辑。

impl eframe::App for App {
    /// 窗口清屏色。
    ///
    /// 主区左上角是圆角（`shell_frame` 只切 `nw`），圆角外侧露出来的就是
    /// 这个清屏色。eframe 默认是半透明深色 `rgba(12,12,12,180)`，在浅色
    /// 界面里会变成一块黑三角 —— 所以必须显式给白，和侧栏/标题栏同色。
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        let c = pal().card;
        [
            c.r() as f32 / 255.0,
            c.g() as f32 / 255.0,
            c.b() as f32 / 255.0,
            1.0,
        ]
    }

    /// 退出收尾：清掉"我正在运行"的标记，需要的话再拉起一个新进程。
    ///
    /// 两件事必须在这里做，别处都不对：
    /// - **删标记**：只有走到这一步才说明是正常退出。崩溃 / 被结束根本不会
    ///   进这个函数，标记就留着，下次启动据此判定"上次没走完"（`boot` 模块）。
    /// - **重启**：设置页改了渲染后端时，配置已经落盘，但后端是
    ///   `run_native` 之前定的，只能换一个进程才生效。放这里而不是保存那一帧，
    ///   是因为那时任务表还没存、托盘还没销毁，直接 spawn 会丢状态。
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        boot::clear_crash_flag();
        if self.restart_on_exit {
            self.restart_on_exit = false;
            if let Err(e) = boot::restart_self() {
                logfile::log(&format!("[boot] 重启失败: {e}"));
            }
        }
    }

    /// 不画界面的那一遍：窗口最小化 / 被完全遮挡时 eframe 只调这个，
    /// 调完 `ui()` 就不跑了（`eframe-0.37.0/src/native/epi_integration.rs`
    /// 的 `update_logic_only`，以及 `glow_integration.rs` 里
    /// `if !show_ui { ... update_logic_only ... }` 那条分支）。
    ///
    /// 所以**凡是"窗口看不见时也得处理"的东西都必须放这里**：
    /// 托盘图标事件、托盘菜单、唤醒信号。否则表现就是用户 m23462 报的
    /// "最小化之后双击托盘叫不出来" —— 事件确实到了，只是没人读。
    ///
    /// 这里只能碰 `ctx`，不能碰任何 `Ui`（这一遍根本没有 Ui）。
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // 🔴 必须自己催帧。
        //
        // egui 只在"有输入或有动画"时才重绘；窗口最小化 / 缩到托盘之后
        // 既没有鼠标事件也没有动画，一帧都不再画 —— 于是 `logic()` 根本
        // 不会被调用，托盘事件积在那个 channel 里没人读，用户双击托盘
        // 看起来就是死的（用户 m23610）。实测证据：窗口最小化时连点
        // 托盘十几次，`data/startup.log` 里一条 `[tray]` 都没有；把窗口
        // 从外部还原（`[EW3]::Restore`）之后，积压的事件才被一次读完。
        //
        // 250ms 一次空帧的代价极低（最小化时 eframe 走 `update_logic_only`，
        // 不跑 UI 也不提交绘制），换来托盘响应延迟不超过四分之一秒。
        ctx.request_repaint_after(std::time::Duration::from_millis(250));

        // 开机自启拉起的那一次：缩到托盘、不弹主窗口。
        //
        // 只在第一帧做一次（`boot_hidden` 立刻置 false），否则用户从托盘点
        // "显示主界面"之后下一帧又会被这里藏回去。
        //
        // 🔴 前提是托盘真的注册上了：托盘没起来的时候藏窗口 = 用户从此
        // 再也叫不出界面（任务管理器里才找得到）。所以这里必须看
        // `_tray` 在不在，不在就当普通双击处理，宁可弹窗。
        if self.boot_hidden {
            self.boot_hidden = false;
            if self._tray.is_some() {
                hide_main_window(ctx);
                self.main_hidden = true;
                logfile::log("[boot] 已缩到托盘");
            } else {
                logfile::log("[boot] 托盘不可用，取消静默启动、正常显示主窗口");
            }
        }

        // 处理唤醒 / 电源事件。唤醒必须在这里：休眠醒来时窗口多半是最小化
        // 或已隐藏的，等 `ui()` 处理就永远等不到。
        if self.wake.swap(false, Ordering::SeqCst) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            self.main_hidden = false;
        }
        if self.suspend.swap(false, Ordering::SeqCst) {
            pause_all(&self.gui);
        }
        if self.resume.swap(false, Ordering::SeqCst) {
            self.set_status("系统已从休眠恢复，如需继续请点「继续」", false);
        }

        // 托盘左键双击 = 唤醒窗口（用户 m23062：「双击左键可以唤醒这个软件，
        // 右键就是菜单，单击左键没反应」）。
        //
        // 菜单本身由 `with_menu_on_left_click(false)` 关掉左键绑定，所以
        // 左键单击不会再弹菜单、也不用在这里"吞掉"它 —— tray-icon 会把
        // 单击作为 `Click { button: Left, .. }` 送进来，我们什么都不做即可。
        while let Ok(ev) = TrayIconEvent::receiver().try_recv() {
            // 🔴 macOS 上 `DoubleClick` **永远不会出现**（tray-icon 的文档写着
            // "Windows Only"，macOS 侧只发 `Click`）。照抄 Windows 那套等于
            // 菜单栏图标点了没反应。macOS 的惯例也是"单击图标"就切窗口
            // （菜单里另外有「显示主界面」，功能不丢）。
            #[cfg(target_os = "macos")]
            let hit = matches!(
                ev,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    // 只认抬起来那一下：macOS 侧按下、抬起各发一次 `Click`，
                    // 不筛就是一次点击唤醒两遍（第二遍撞上已经在显示的状态，
                    // 表现是多闪一下）。
                    button_state: MouseButtonState::Up,
                    ..
                }
            );
            #[cfg(not(target_os = "macos"))]
            let hit = matches!(
                ev,
                TrayIconEvent::DoubleClick {
                    button: MouseButton::Left,
                    ..
                }
            );
            if hit {
                self.main_hidden = false;
                // 最小化时 `Visible(true)` 单独发是没用的：Windows 的
                // SW_SHOW 不还原最小化窗口，必须再发 `Minimized(false)`
                // 让 winit 走 `restore()`。
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                // 🔴 光发上面三条不够：winit 的 `set_minimized` 会先把内部
                // flag 改成"当前实际状态"再改成目标值，状态对不上时它认为
                // 没变化、`ShowWindow(SW_RESTORE)` 根本不发，窗口就永远停在
                // IsIconic。实测过（见 startup.log 与 platform::
                // force_show_main_window 的注释），所以这里直接对 HWND
                // 调 Win32 兜底。上面三条仍保留，让 egui/winit 内部状态同步。
                platform::schedule_force_show();
                #[cfg(target_os = "macos")]
                logfile::log("[tray] 点击托盘：唤醒主窗口");
                #[cfg(not(target_os = "macos"))]
                logfile::log("[tray] 双击托盘：唤醒主窗口");
            }
        }

        // 托盘菜单事件（显示主界面 / 退出）
        while let Ok(ev) = MenuEvent::receiver().try_recv() {
            match ev.id.0.as_str() {
                "show" => {
                    self.main_hidden = false;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                    // 同双击：最小化时 egui 的命令不保证真还原，Win32 兜底。
                    platform::schedule_force_show();
                    logfile::log("[tray] 菜单：显示主界面");
                }
                "quit" => {
                    // 托盘「退出」是用户的明确意图，直接放行。
                    // 不设 closing 的话，Close 会再被关闭拦截抓住、弹一次询问框
                    // —— 表现就是"点了退出没反应，还得再点 X"。
                    self.closing = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                "restart" => {
                    // 退出并重启（用户 m43272）。和设置页"改了要重启"走同一条
                    // 路：`restart_on_exit` 由 `on_exit` 消费，在进程真正退出
                    // 之后再拉起新的一份 —— 先拉的话新进程会撞上还没释放的
                    // 单实例锁（那个坑在自动更新里踩过）。
                    self.closing = true;
                    self.restart_on_exit = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                _ => {}
            }
        }

        // 定时把"已经下完一段时间"的任务从列表里拿走。
        //
        // 用户 m25147：「这个 #N 的 id 可以就是下载了东西之后一定时间清理这个
        // id 就行了，就是之后的 id 还是会从 1 开始」。
        //
        // 为什么不是每次删任务就把 id 还回去：id 是用户能看见、能口头说的
        // 编号（"那个 #7 下完了吗"），中途回收会让同一个编号指到另一条任务
        // 上。只在"整张列表清空"时把 `next_id` 归 1，编号才不会互相串。
        if self.last_cleanup.elapsed() >= Duration::from_secs(60) {
            self.last_cleanup = Instant::now();
            self.run_cleanup();
            // 取消记号也顺手过一遍期。不靠"关窗那一刻顺便清"是因为
            // 用户可能开了窗就再也没关（程序挂到明天），那些记号会一直攒。
            self.add_cancelled.retain(|_, t| t.elapsed() < CANCEL_TTL);
        }

        // 攒着的"已读"改动，等手停下再落盘。
        //
        // 放在 `logic()` 而不是 `page_notices()` 里：用户滚完立刻切去别的页，
        // 靠页面自己下次被调用才写就永远等不到。这里每 250ms 醒一次
        // （上面那句 `request_repaint_after`），足够及时。
        if let Some(t) = self.notices_dirty_at {
            let scrolling = ctx.input(|i| i.is_scrolling());
            if !scrolling && t.elapsed() >= NOTICE_SAVE_IDLE {
                self.notices_dirty_at = None;
                self.notices.save();
            }
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.refresh_power_mode(&ctx);

        // 界面缩放：每帧对齐一次配置（`set_zoom_factor` 内部会判等，
        // 值没变就是空操作，不触发重排）。
        //
        // 放在 `ui()` 最前面而不是启动时设一次：用户改完设置点「保存设置」
        // 之后要立刻看到效果，重启才生效的缩放很难试出自己想要多大。
        let want_zoom = self.gui.cfg.lock().unwrap().zoom_factor();
        if (ctx.zoom_factor() - want_zoom).abs() > 0.001 {
            ctx.set_zoom_factor(want_zoom);
        }

        // 托盘/菜单/唤醒/静默启动都在 `logic()` 里处理（最小化时只有它被调用）。

        // 关闭拦截：行为由配置决定（首次点关闭时问一次，可以记住）
        //
        // `closing` 是个"放行闸"——用户选了"退出程序"之后我们要再发一次 Close，
        // 如果不放行就会在这里被自己拦回去，永远关不掉。
        if ctx.input(|i| i.viewport().close_requested()) {
            if self.closing {
                // 已在退出流程里，不再拦截
            } else {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                let action = self.gui.cfg.lock().unwrap().close_action.clone();
                match action.as_str() {
                    "close" => {
                        self.closing = true;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                    "tray" => {
                        self.main_hidden = true;
                        hide_main_window(&ctx);
                    }
                    _ => {
                        // 还没问过：弹窗让用户选，并允许记住
                        self.close_ask = Some(CloseAsk { remember: true });
                    }
                }
            }
        }

        // 托盘与菜单事件**不在这里**处理 —— 见 `fn pump_tray_events`。
        //
        // 原因：窗口最小化之后 eframe 走 `update_logic_only`，
        // 只调 `App::logic`、根本不调这个函数（`epi_integration.rs`），
        // 事件放在这里就等于"最小化时双击托盘毫无反应"（用户 m23462 报的
        // 就是这个）。现在统一由 `logic()` 每帧调一次。

        // 设置页刚把渲染后端改掉了：走正常退出路径，退出去之后由
        // `on_exit` 拉起新进程。
        //
        // 不在这里直接 spawn：`fn ui` 还在画这一帧，任务表也还没落盘。
        if self.restart_pending {
            self.restart_pending = false;
            self.restart_on_exit = true;
            self.closing = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }

        // Ctrl+K：跳到终端页（不再是浮层命令面板）。
        //
        // 再按一次回到原来的页面 —— 但只在"当前就在终端"时才回退，
        // 否则从别的页面按 Ctrl+K 会被误判成"关闭终端"而什么也没发生。
        //
        // 用 `modifiers.command` 而不是 `modifiers.ctrl`：egui 里前者在
        // macOS 上映射到 ⌘、在 Windows/Linux 上映射到 Ctrl。写死 `ctrl`
        // 的话 Mac 用户得按 Control+K，跟这台机器的习惯（⌘ 才是命令键）
        // 正好拧着 —— 实测 `ctrl` 在 macOS 上仍然为真，但没人会那么按。
        if ctx.input(|i| i.key_pressed(egui::Key::K) && i.modifiers.command) {
            if self.tab == Tab::Terminal {
                self.switch_tab(Tab::Tasks);
            } else {
                self.switch_tab(Tab::Terminal);
                self.term.focus = true;
            }
        }

        self.refresh_plugin_snapshot();

        // 目录选择框的结果（用户可能还在选，`try_recv` 没东西就是还没选完）。
        // 选完就回填到设置页的输入框里 —— 这里只改草稿 `s_dir`，
        // 还得点「保存设置」才真正落盘，跟手打路径一个待遇。
        //
        // 新建下载小窗的目录选择不在这里：每个小窗有自己的接收端
        // （`AddWin.pick_rx`），否则同时开两个窗会把目录填串。
        if let Some(rx) = &self.pick_rx {
            if let Ok(picked) = rx.try_recv() {
                if let Some(p) = picked {
                    // 存成带正斜杠的路径：TOML 里反斜杠是转义符，
                    // 用户手改配置文件时最容易在这里踩坑。
                    self.s_dir = p.display().to_string().replace('\\', "/");
                }
                self.pick_rx = None;
            } else {
                // 对话框开着的时候界面也得继续呼吸（不然用户以为程序死了）
                ctx.request_repaint_after(std::time::Duration::from_millis(120));
            }
        }

        // 「从压缩包安装」的结果：真正的解包在子线程做完了，这里只负责
        // 重建 hooks + 让插件快照立刻失效 + 报一句结果。
        if let Some(rx) = &self.zip_rx {
            match rx.try_recv() {
                Ok(Ok(id)) => {
                    self.zip_rx = None;
                    let new_cfg = self.gui.cfg.lock().unwrap().clone();
                    *self.gui.hooks.lock().unwrap() = build_hooks(&new_cfg);
                    self.plugin_snapshot_at = Instant::now() - Duration::from_secs(3600);
                    self.set_status(format!("已安装插件 {id}（压缩包已删除）"), false);
                }
                Ok(Err(e)) => {
                    self.zip_rx = None;
                    // 空串 = 用户在对话框里点了取消，什么都不用说。
                    if !e.is_empty() {
                        self.set_status(format!("安装失败：{e}"), true);
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(std::time::Duration::from_millis(120));
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.zip_rx = None;
                }
            }
        }

        // 插件市场的两个后台任务：拉索引、装某个条目。
        //
        // 这里的 `market_rx` 在拿到结果后置 None —— 拉失败也不会每帧重试，
        // 否则连不上 GitHub 时会变成一秒几次的无效请求。
        if let Some(rx) = &self.market_rx {
            match rx.try_recv() {
                Ok(Ok((entries, skipped))) => {
                    self.market_rx = None;
                    self.market_entries = entries;
                    self.market_note = if skipped.is_empty() {
                        None
                    } else {
                        Some((format!("跳过 {} 条：{}", skipped.len(), skipped.join("；")), true))
                    };
                }
                Ok(Err(e)) => {
                    self.market_rx = None;
                    self.market_note = Some((e, true));
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(std::time::Duration::from_millis(120));
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.market_rx = None;
                    self.market_note = Some(("拉取插件索引的连接断了".to_string(), true));
                }
            }
        }
        if let Some(rx) = &self.market_install_rx {
            match rx.try_recv() {
                Ok(msg @ market::MarketMsg::Download { .. }) => {
                    self.market_stage = Some(msg);
                    ctx.request_repaint_after(std::time::Duration::from_millis(60));
                }
                Ok(msg @ market::MarketMsg::Verifying) => {
                    self.market_stage = Some(msg);
                    ctx.request_repaint_after(std::time::Duration::from_millis(60));
                }
                Ok(msg @ market::MarketMsg::Installing) => {
                    self.market_stage = Some(msg);
                    ctx.request_repaint_after(std::time::Duration::from_millis(60));
                }
                Ok(market::MarketMsg::Done(Ok(id))) => {
                    self.market_install_rx = None;
                    self.market_installing = None;
                    self.market_stage = None;
                    let new_cfg = self.gui.cfg.lock().unwrap().clone();
                    *self.gui.hooks.lock().unwrap() = build_hooks(&new_cfg);
                    self.plugin_snapshot_at = Instant::now() - Duration::from_secs(3600);
                    self.notify(
                        notice::Level::Ok,
                        format!("插件已安装：{id}"),
                        "可以到「已安装」里打开它的开关。",
                    );
                }
                Ok(market::MarketMsg::Done(Err(e))) => {
                    self.market_install_rx = None;
                    self.market_installing = None;
                    self.market_stage = None;
                    self.set_status(format!("安装失败：{e}"), true);
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(std::time::Duration::from_millis(120));
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.market_install_rx = None;
                    self.market_installing = None;
                    self.market_stage = None;
                }
            }
        }

        // 自动更新：查版本 → 下载安装包。两段都拿到结果就清空通道，
        // 否则连不上 GitHub 时会每帧重试。
        if let Some(rx) = &self.update_rx {
            match rx.try_recv() {
                Ok(Ok(info)) => {
                    self.update_rx = None;
                    let newer = update::is_newer(update::CURRENT_VERSION, &info.version);
                    self.update_note = if newer {
                        Some((format!("发现新版本 {}", info.version), false))
                    } else {
                        Some((format!("已是最新（{}）", update::CURRENT_VERSION), false))
                    };
                    self.update_info = Some(info);
                    // 查成功了一次，下一次在 24 小时后。
                    self.update_next = Some(Instant::now() + UPDATE_EVERY);
                }
                Ok(Err(e)) => {
                    self.update_rx = None;
                    self.update_note = Some((e, true));
                    // 失败只等 1 小时（开机时网络常常还没就绪）。
                    self.update_next = Some(Instant::now() + UPDATE_RETRY);
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(std::time::Duration::from_millis(150));
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.update_rx = None;
                    self.update_note = Some(("检查更新的连接断了".to_string(), true));
                    self.update_next = Some(Instant::now() + UPDATE_RETRY);
                }
            }
        }
        // 定时的那一路：到点就发一次，只在没有正在进行的检查时发。
        //
        // 半分钟的可容忍偏差是为了让 `request_repaint_after` 不必精确到毫秒
        // —— `logic` 本来就被托盘的 250 ms 心跳驱动着，多等半分钟没人察觉。
        if self.update_rx.is_none() {
            if let Some(at) = self.update_next {
                if Instant::now() >= at {
                    if self.gui.cfg.lock().unwrap().check_update {
                        self.update_rx = Some(update::start_check(&self.gui, String::new()));
                    } else {
                        // 用户中途把开关关了：不要再排下一次。
                        self.update_next = None;
                    }
                } else {
                    ctx.request_repaint_after(std::time::Duration::from_secs(30));
                }
            }
        }
        if let Some(rx) = &self.update_dl_rx {
            match rx.try_recv() {
                Ok(update::DlMsg::Progress { got, total }) => {
                    self.update_got = got;
                    self.update_total = total;
                    self.update_verifying = false;
                    ctx.request_repaint_after(std::time::Duration::from_millis(60));
                }
                Ok(update::DlMsg::Verifying) => {
                    self.update_verifying = true;
                    ctx.request_repaint_after(std::time::Duration::from_millis(60));
                }
                Ok(update::DlMsg::Done(Ok(path))) => {
                    self.update_dl_rx = None;
                    self.update_downloading = false;
                    self.update_verifying = false;
                    self.update_staged = Some(path);
                    // macOS 下的是一个 `.app` 的 zip，说"安装包"会让用户以为
                    // 会弹安装向导 —— 它其实是整包换个新的。
                    self.update_note = Some((
                        if cfg!(target_os = "macos") {
                            "新版本已下好，点「重启并安装」".to_string()
                        } else {
                            "安装包已下好，点「重启并安装」".to_string()
                        },
                        false,
                    ));
                }
                Ok(update::DlMsg::Done(Err(e))) => {
                    self.update_dl_rx = None;
                    self.update_downloading = false;
                    self.update_verifying = false;
                    self.update_note = Some((e, true));
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(std::time::Duration::from_millis(150));
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.update_dl_rx = None;
                    self.update_downloading = false;
                    self.update_verifying = false;
                    self.update_note = Some(("下载安装包时连接断了".to_string(), true));
                }
            }
        }

        // 无边框窗口：系统不再提供边缘拖拽，八向热区要自己铺。
        resize_borders(ui);

        // ===== 整体布局 =====
        // 自绘标题栏（整宽，含侧栏折叠按钮与三个窗口键）
        // → 左侧整高侧边栏
        // → 右侧一整块浅底"外壳"（左上圆角），里面是 chips 行 + 内容区。
        // 以前顶栏是白底独立一条，结果侧栏白 / 顶栏白 / 内容浅灰之间出现
        // 一条横向的白灰分界带；现在顶栏并进外壳的浅底里，只靠间距分层。
        egui::Panel::top("adl_titlebar")
            .exact_size(titlebar_h())
            .resizable(false)
            .show_separator_line(false)
            .frame(titlebar_frame())
            .show(ui, |ui| self.titlebar(ui));

        // 侧栏：收起时**整个隐藏**，不保留一条窄轨。
        //
        // 一开始做成"收窄到 56px 只剩首字"，实测那样很怪（首字导航既认不出
        // 也不好看）。现在收起 = 真的不要侧栏，重新展开靠标题栏最左上角那个
        // 折叠键。
        //
        // 但"硬切"会闪一下：侧栏整块消失的同时外壳横移 212px，观感像窗口
        // 抖了一下。所以宽度改成插值 —— 面板一直存在，只是 `exact_size`
        // 从 `sidebar_w()` 收到 0。
        //
        // 关键：**面板内容按原宽排版、靠裁剪裁掉溢出**。如果让宽度真去挤压
        // 内部布局，导航文字会在中途换行、按钮被压扁，动起来像坏的。
        //
        // 换页进度也在这一层算（而不是在 `sidebar` 里），因为侧栏收起时页面
        // 照样要下刷 —— 时钟必须独立于侧栏是否存在。
        self.page_fill = self.tick_page(&ctx);

        let target_w = if self.sidebar_collapsed { 0.0 } else { sidebar_w() };
        let mut w = ctx.animate_value_with_time(
            egui::Id::unique("adl_sidebar_width"),
            target_w,
            SIDEBAR_SECS,
        );
        // `animate_value_with_time` 在动画结束后仍返回目标值，这里夹一下防止
        // 浮点残留让面板留一条 0.4px 的缝。
        if (w - target_w).abs() < 0.5 {
            w = target_w;
        } else {
            ctx.request_repaint();
        }
        if w > 0.5 {
            let reveal = (w / sidebar_w()).clamp(0.0, 1.0);
            egui::Panel::left("adl_sidebar")
                .exact_size(w)
                .resizable(false)
                .show_separator_line(false)
                .frame(sidebar_frame())
                .show(ui, |ui| {
                    // 裁剪 + 定宽：内容始终按完整侧栏宽排版，多出来的部分被
                    // 面板边缘切掉，于是看起来像"侧栏被推出去/拉进来"。
                    ui.set_clip_rect(ui.max_rect());
                    // 必须减掉两侧内边距（sidebar_frame 是 symmetric(12,_)）：
                    // 直接写 sidebar_w() 会让内容比可用宽度宽 24px，导航项
                    // 右侧圆角正好被面板裁掉，看着像"高亮条被切平了"。
                    ui.set_width(sidebar_w() - SIDEBAR_PAD * 2.0);
                    // 宽度只剩一半时内容还完整，只用透明度跟着收，避免
                    // 出现"半截文字卡在边上"。
                    ui.set_opacity((reveal * 1.6).clamp(0.0, 1.0));
                    self.sidebar(ui);
                });
        }

        // 状态提示条（6 秒后消失）——浮在内容上方的圆角小条，不占布局
        //
        // 原来是一条通栏色带（`Panel::top` + 满宽底色），压在标题栏下面：
        // 方角、通宽、和周围全是圆角卡片的界面格格不入（用户说"突兀、
        // 不适配"）。改成和右下角 toast 同一套形态：圆角 + 描边 + 左侧色点，
        // 只是锚在顶部居中，宽度随文字自适应、上限 520。
        //
        // 最后 0.45 秒做淡出，否则会"啪"地消失；淡出期间持续请求重绘，
        // 不然静止的窗口只会重绘一次就停在半透明。
        if let Some((msg, err, at)) = &self.status {
            let el = at.elapsed().as_secs_f32();
            if el < STATUS_SECS {
                let p = pal();
                let (color, fill) = if *err {
                    (p.danger, p.err_bg)
                } else {
                    (egui::Color32::from_rgb(0x2E, 0x7D, 0x6B), p.ok_bg)
                };
                let alpha = ((STATUS_SECS - el) / STATUS_FADE).clamp(0.0, 1.0);
                if alpha < 1.0 {
                    ctx.request_repaint();
                }
                let text = msg.clone();
                let is_err = *err;
                egui::Area::new(egui::Id::unique("adl_statusbar"))
                    .order(egui::Order::Middle)
                    .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 54.0))
                    // `Area` 自带 fade_in 会和这里的 alpha 叠乘，显得发虚。
                    .fade_in(false)
                    .interactable(false)
                    .show(&ctx, |ui| {
                        ui.set_opacity(alpha);
                        egui::Frame::new()
                            .fill(fade_color(fill, alpha))
                            // 描边用同色系但更重一档，弱到只在浅底上勾出边界；
                            // 不用 `card` 的白底 + 阴影，那是给可交互卡片的。
                            .stroke(egui::Stroke::new(1.0, fade_color(color.gamma_multiply(0.35), alpha)))
                            .corner_radius(egui::CornerRadius::same(8))
                            .inner_margin(egui::Margin::symmetric(14, 8))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    let dot_at = egui::pos2(
                                        ui.cursor().left() + 4.0,
                                        ui.cursor().top() + 8.0,
                                    );
                                    ui.painter().circle_filled(dot_at, 3.4, fade_color(color, alpha));
                                    ui.add_space(14.0);
                                    ui.label(
                                        egui::RichText::new(if is_err { "失败" } else { "完成" })
                                            .size(12.5)
                                            .strong()
                                            .color(fade_color(color, alpha)),
                                    );
                                    ui.add_space(6.0);
                                    ui.label(
                                        egui::RichText::new(text)
                                            .size(12.5)
                                            .color(fade_color(ink(), alpha)),
                                    );
                                });
                            });
                    });
            }
        }

        egui::CentralPanel::default()
            .frame(shell_frame())
            .show(ui, |ui| {
                self.topbar(ui);
                // 标题行与内容区之间一条浅黑细线。
                //
                // 全站别处都不用线分区（靠底色差），但这里内容会从上往下滚，
                // 需要一条看得见的边界提示"上面这一行是固定的"。用低透明度
                // 黑而不是主题灰绿 —— 灰绿在这层浅底上几乎看不见。
                ui.add_space(4.0);
                adl_ui::widgets::rule(ui);
                ui.add_space(4.0);

                // 设置页的「保存 / 取消 / 已更改 N 项」固定在标题下面。
                //
                // 必须放在页面级 ScrollArea **外面**：设置页有十来张卡片，
                // 保存按钮原来在页面最底部，改完靠上的某项还得一路滚下去。
                // 「浏览器接管」页也是同一套草稿机制，共用这条 bar。
                if matches!(self.tab, Tab::Settings | Tab::Browser) {
                    if self.settings_bar(ui) {
                        self.do_save_settings();
                    }
                    ui.add_space(8.0);
                }

                // 换页淡入：只做透明度，**不做位移**。
                //
                // 早先这里还有一句 `ui.add_space((1.0 - pf) * 8.0)` 想让内容
                // "从上往下落"。结果每帧布局高度都在变，内容整体位置每帧挪
                // 零点几像素，配合半透明就是满屏抖 —— 用户报的"淡入淡出会
                // 闪烁"就是它。8px 的方向感换不来这么明显的瑕疵，删掉。
                let pf = self.page_fill.clamp(0.0, 1.0);
                ui.scope(|ui| {
                    // 这三个页面自己管滚动，外面**不能**再套页面级 ScrollArea：
                    //  - 终端：输入行必须永远停在看得见的地方，套两层会被视口切掉一半；
                    //  - 任务列表 / 消息：用 show_rows 只渲染视口内的行，
                    //    它需要自己拿到滚动区才能知道视口位置（见 adl_ui::virtual_table）。
                    //
                    // 而且这三页**不参与淡入**：终端是一整块深色底，半透明时
                    // 会透出下面的浅色页面变成一块灰板；虚拟列表首帧还在
                    // 量尺寸，跟着一起半透明就会闪。
                    if matches!(
                        self.tab,
                        Tab::Terminal | Tab::Tasks | Tab::Notices
                    ) {
                        match self.tab.clone() {
                            Tab::Terminal => self.page_terminal(ui),
                            Tab::Tasks => self.page_tasks(ui),
                            Tab::Notices => self.page_notices(ui),
                            _ => {}
                        }
                        return;
                    }
                    ui.set_opacity(pf);
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            match self.tab.clone() {
                                Tab::Home => self.page_home(ui),
                                Tab::History => self.page_history(ui),
                                Tab::Plugins => self.page_plugins(ui),
                                Tab::Settings => self.page_settings(ui),
                                Tab::Browser => self.page_browser(ui),
                                Tab::Plugin(_, _) => self.page_plugin(ui),
                                Tab::TaskDetail(id) => self.page_task_detail(ui, id),
                                // 上面已经 return 了，这里只是让 match 穷尽。
                                Tab::Tasks | Tab::Notices | Tab::Terminal => {}
                            }
                        });
                });
            });

        // 后台线程（下载任务、插件）投递过来的消息：每帧取空。
        // 放在弹窗之前取，这样同帧就能弹 toast。
        let incoming: Vec<(notice::Level, String, String)> = {
            let mut q = self.gui.pending_notices.lock().unwrap();
            std::mem::take(&mut *q)
        };
        for (level, title, body) in incoming {
            self.notify(level, title, body);
        }

        // 自动动作想跑、但插件还没放行：在这里问一句（用户 m38685）。
        //
        // 下载完成回调在 tokio worker 上，拿不到 `App`，只能把请求塞进
        // `pending_grant`。放到这里而不是下载线程里弹，是因为弹框必须由
        // 界面线程发起（也要跨帧活着）。
        let grants: Vec<GrantReq> = {
            let mut q = self.gui.pending_grant.lock().unwrap();
            std::mem::take(&mut *q)
        };
        for mut g in grants {
            // 站点解析这一类：放行卡片画在**它自己那扇窗**里，不进主窗口模态框。
            //
            // 早先是主窗口的模态框，于是两扇窗轮流抢置顶 —— 小窗刚压上来、
            // 主窗为了弹框又被抬起来，来回闪（用户 m49516）。问题本来就是那扇
            // 窗引起的，就地在那扇窗里问。
            if let Some((key, spec, ua)) = g.resolve.take() {
                let shown = addwin::GrantView {
                    name: g.name.clone(),
                    title: g.title.clone(),
                    what: g.what.clone(),
                    why: g.why.clone(),
                    plugin: g.plugin.clone(),
                    key: key.clone(),
                    spec: spec.clone(),
                    ua: ua.clone(),
                };
                // 窗可能还没建出来（占位包和这条请求是两次入队，谁先到不保证），
                // 那就放回队列，下一帧再试。
                let mut found = None;
                for w in self.add_wins.iter_mut() {
                    if w.key.trim() == key.trim() {
                        found = Some(w);
                        break;
                    }
                }
                match found {
                    Some(w) => {
                        w.grant = Some(shown);
                        w.focus_until = Some(Instant::now() + TOP_HOLD);
                        w.demoted = false;
                        w.reactivated = true;
                        ctx.request_repaint();
                    }
                    None => {
                        // 窗已经不在了（用户点了取消）：这张卡片没有地方可画，
                        // 直接丢掉。不丢的话它会每帧回队一次、永远等一扇不会
                        // 再出现的窗（那扇窗的 key 已经在 `add_cancelled` 里）。
                        let gone = self
                            .add_cancelled
                            .get(key.trim())
                            .map(|t| t.elapsed() < CANCEL_TTL)
                            .unwrap_or(false);
                        if !gone {
                            if let Ok(mut q) = self.gui.pending_grant.lock() {
                                g.resolve = Some((key, spec, ua));
                                q.push(g);
                            }
                        }
                    }
                }
                continue;
            }
            if self.grant_ask.is_some() {
                // 已经有一个确认框挂着（用户可能正在读），这一条放回队列，
                // 下一帧再说 —— 覆盖掉前一个等于让用户点了他没看见的事。
                if let Ok(mut q) = self.gui.pending_grant.lock() {
                    q.push(g);
                }
                break;
            }
            self.grant_ask = Some(GrantAsk {
                plugin: g.plugin,
                name: g.name,
                title: g.title,
                what: g.what,
                why: g.why,
                then: GrantThen::TaskAction {
                    action: g.action,
                    task_id: g.task_id,
                },
            });
        }

        // 浏览器接管送来的"先弹确认"请求：每条开一个独立小窗。
        //
        // 用户 m27046：「每次弹窗都是一个新建下载（不是固定一个窗口，是可拖动
        // 的多个窗口，就如同 idm）」。所以这里是**取空队列**，一条一个窗口 ——
        // 一次连点三个下载就该出现三个窗，而不是排着队共用同一个弹窗。
        let prefills: Vec<Prefill> = {
            let mut q = self.gui.pending_prefill.lock().unwrap();
            std::mem::take(&mut *q)
        };
        for p in prefills {
            // 迟到的地址：这个 key 的窗已经被用户关掉了，不能再把它变出来。
            //
            // 「先弹窗、后解析」把一单拆成两包：占位包（地址空）先摆窗，十秒
            // 后地址包回来填空。用户中途点了取消，窗没了，地址包照样会到 ——
            // 不挡的话它就当"没见过这个 key"，于是又开一个新窗（用户 m38338
            // 的「点下载→取消」循环：窗越来越多、越点越慢，最后卡死）。
            //
            // 只有 `defer` 且地址为空的包才算"用户又点了一次"，那时把记号
            // 清掉，让新窗正常出来。
            if !p.key.trim().is_empty() {
                let k = p.key.trim().to_string();
                let stale = self
                    .add_cancelled
                    .get(&k)
                    .map(|t| t.elapsed() < CANCEL_TTL)
                    .unwrap_or(false);
                if stale {
                    if p.defer && p.url.trim().is_empty() {
                        self.add_cancelled.remove(&k);
                    } else {
                        continue;
                    }
                }
            }
            // 同一个下载请求不该堆出好几个一模一样的窗 —— 只把已经开着的那
            // 一个提到前面来，并把浏览器这次带过来的 UA / Referer / Cookie
            // 覆盖上去（这些字段比上次的更新，例如换了账号就是新 Cookie）。
            //
            // 先按 `key` 找，再按地址找。`key` 是给「先弹窗、后解析」用的：
            // 第一包进来时地址还是空的（正在问接口和 CDN），这一包只
            // 负责把窗摆出来；第二包带着同样的 key 和真地址，必须落到**同
            // 一个**窗里，而不是再开一个（用户 m38046）。
            let dup = if !p.key.trim().is_empty() {
                self.add_wins
                    .iter_mut()
                    .find(|w| w.key.trim() == p.key.trim())
            } else {
                self.add_wins
                    .iter_mut()
                    .find(|w| !w.url.trim().is_empty() && w.url.trim() == p.url.trim())
            };
            if let Some(old) = dup {
                if !p.out.trim().is_empty() {
                    old.out = p.out.clone();
                }
                if !p.user_agent.trim().is_empty() {
                    old.ua = p.user_agent.clone();
                }
                if !p.referer.trim().is_empty() {
                    old.referer = p.referer.clone();
                }
                if !p.cookies.trim().is_empty() {
                    old.cookies = p.cookies.clone();
                }
                if !p.audio.trim().is_empty() {
                    old.audio = p.audio.clone();
                }
                if !p.url.trim().is_empty() {
                    old.url = p.url.clone();
                }
                if !p.note.trim().is_empty() {
                    old.note = p.note.clone();
                    // 解析失败也算"等完了"：别让它继续转圈。
                    old.resolving = false;
                }
                // 有下文了（地址到手 / 明确报错），那张"要不要放行"的卡片
                // 就该撤掉 —— 事情已经有结果了，再问就是多余。
                if !p.url.trim().is_empty() || !p.note.trim().is_empty() {
                    old.grant = None;
                }
                // 解析结束（第二包到了）：占位态解除，可以开始下载了。
                if old.resolving && p.defer && old.url.trim().is_empty() {
                    old.resolving = true;
                } else if !old.url.trim().is_empty() {
                    old.resolving = false;
                }
                // 重新探测一次：上次可能是失败态，现在服务器换了也说不定。
                old.probed_url.clear();
                old.reactivated = true;
                ctx.request_repaint();
                continue;
            }
            let id = self.add_seq;
            self.add_seq += 1;
            self.add_wins.push(addwin::AddWin::from_prefill(id, p));
            ctx.request_repaint();
        }

        // 右下角 toast：4 秒后自己淡出消失，点了跳「消息」页。
        self.show_toast(&ctx);

        // 弹窗淡入：先根据"当前开着哪个 overlay"确定身份，再决定透明度。
        // 新建下载已经是独立窗口了，不参与主窗口的淡入。
        let overlay = if self.close_ask.is_some() {
            2
        } else if self.del_ask.is_some() {
            3
        } else if self.bulk_ask.is_some() {
            4
        } else if self.grant_ask.is_some() {
            5
        } else if self.uninstall_ask.is_some() {
            6
        } else {
            0
        };
        self.fade.track(overlay);
        if self.fade.running(FADE_SECS) {
            ctx.request_repaint();
        }

        // 新建下载小窗（每个一个原生窗口，置顶）
        self.show_add_windows(&ctx);

        // 关闭行为首次询问
        if self.close_ask.is_some() {
            self.show_close_modal(&ctx);
        }

        // 删除任务确认
        if self.del_ask.is_some() {
            self.show_delete_modal(&ctx);
        }

        // 批量删除确认（多选管理）
        if self.bulk_ask.is_some() {
            self.show_bulk_modal(&ctx);
        }

        // 插件要危险能力：单次确认（用户 m32088 / m32176）
        //
        // 这里只剩「任务动作」这一类。站点解析的放行卡片画在它自己那扇
        // 「新建下载」窗里（见 `addwin::GrantView`）—— 曾经也在主窗口弹模态框，
        // 结果是两扇窗轮流抢置顶、来回闪（用户 m49516）。
        if self.grant_ask.is_some() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            self.show_grant_modal(&ctx);
        }

        // 卸载插件确认（用户 m43272）
        if self.uninstall_ask.is_some() {
            self.show_uninstall_modal(&ctx);
        }

        // 上次没正常退出：问要不要继续用安全启动（用户 m42187）
        if self.safe_boot_ask {
            self.show_safe_boot_modal(&ctx);
        }

        // 原先无论有没有活动都按 4 Hz 重绘，主页/插件页会跟着每秒多次读盘。
        // 有活动时保持 250 ms；静止后降到 1 Hz，动画和异步通道各自仍会按需催帧。
        ctx.request_repaint_after(Duration::from_millis(if self.wants_fast_repaint() {
            250
        } else {
            1000
        }));
    }
}

impl App {
    /// 画插件跑外部程序（转码）的进度条。
    ///
    /// 数据来自 `Gui::job_progress`，由 `adl_plugin::hostapi` 的进度出口往里塞：
    /// 宿主读 ffmpeg `-progress pipe:1` 的 stdout，把 `out_time_us` 换算成比例。
    /// 键是 `插件id \x01 标题`，所以同一个插件同时转两个文件也能各占一行。
    ///
    /// 超时清理：`JOB_PROGRESS_TTL` 内没再更新就丢掉 —— 插件线程被杀、ffmpeg
    /// 崩掉的时候没人来删，不清理的话进度条会永远停在 63% 骗人。
    fn draw_job_progress(&mut self, ui: &mut egui::Ui) {
        let now = Instant::now();
        let items: Vec<(String, f32, String)> = {
            let mut m = self.gui.job_progress.lock().unwrap();
            m.retain(|_, (_, _, at)| now.duration_since(*at) < JOB_PROGRESS_TTL);
            m.iter()
                .map(|(k, (frac, detail, _))| {
                    // 键里第一段是插件 id，第二段是标题；界面上显示标题就够，
                    // 除非标题本来就是空的（插件没传）才退回 id。
                    let (pid, title) = k.split_once('\u{1}').unwrap_or((k.as_str(), ""));
                    let label = if title.trim().is_empty() {
                        pid.to_string()
                    } else {
                        title.to_string()
                    };
                    (label, *frac, detail.clone())
                })
                .collect()
        };
        if items.is_empty() {
            return;
        }
        let p = pal();
        ui.add_space(6.0);
        for (label, frac, detail) in items {
            egui::Frame::new()
                .fill(p.accent_soft)
                .corner_radius(egui::CornerRadius::same(8))
                .inner_margin(egui::Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    let known = frac >= 0.0;
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(&label)
                                .size(12.5)
                                .color(ink()),
                        );
                        ui.with_layout(
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                // 总时长拿不到（HLS 拉流常见）时不能假装有百分比，
                                // 只显示"处理中"—— 编一个数字比不显示更糟。
                                let right = if known {
                                    format!("{:.0}%", frac.clamp(0.0, 1.0) * 100.0)
                                } else {
                                    "处理中".to_string()
                                };
                                ui.label(egui::RichText::new(right).small().color(muted()));
                                if !detail.trim().is_empty() {
                                    ui.add_space(6.0);
                                    ui.label(
                                        egui::RichText::new(&detail).small().color(muted()),
                                    );
                                }
                            },
                        );
                    });
                    ui.add_space(2.0);
                    if known {
                        ui.add(
                            egui::ProgressBar::new(frac.clamp(0.0, 1.0))
                                .desired_width(ui.available_width())
                                .desired_height(6.0)
                                .corner_radius(egui::CornerRadius::same(3))
                                .fill(p.accent),
                        );
                    } else {
                        // 不确定态：一条 6px 高的浅色轨道，不填。egui 的
                        // ProgressBar 没有 spinner 模式，画个空轨道比画
                        // 一个永远 0% 的实心条诚实。
                        ui.add(
                            egui::ProgressBar::new(0.0)
                                .desired_width(ui.available_width())
                                .desired_height(6.0)
                                .corner_radius(egui::CornerRadius::same(3))
                                .fill(p.accent),
                        );
                    }
                });
            ui.add_space(6.0);
        }
    }

    /// 清掉已经结束一段时间的任务（只清列表，不碰文件）。
    ///
    /// 用户 m25147：「这个 #N 的 id 可以就是下载了东西之后一定时间清理这个
    /// id 就行了，就是之后的 id 还是会从 1 开始」。
    ///
    /// 判定用 `done_unix` 而不是 `added_unix`：一个 3 GB 的镜像可能挂了半小时
    /// 才下完，按添加时间算等于"刚下完就消失"，用户连看一眼都来不及。
    fn run_cleanup(&mut self) {
        let (enabled, minutes) = {
            let cfg = self.gui.cfg.lock().unwrap();
            (cfg.auto_clean_completed, cfg.auto_clean_minutes)
        };
        if !enabled || minutes == 0 {
            return;
        }
        let now = adl_app::history::now_unix();
        let limit = minutes.saturating_mul(60);
        let removed = {
            let mut tasks = self.gui.tasks.lock().unwrap();
            let before = tasks.len();
            tasks.retain(|t| {
                let ended = matches!(t.status.as_str(), "completed" | "failed");
                // `done_unix == 0` 是"还在跑 / 老版本存下来的记录"，不动它。
                !(ended && t.done_unix > 0 && now.saturating_sub(t.done_unix) >= limit)
            });
            let removed = before - tasks.len();
            if tasks.is_empty() {
                // 列表清空了，编号从头开始（用户 m25147）。
                self.gui.next_id.store(1, Ordering::SeqCst);
            }
            removed
        };
        if removed > 0 {
            // 不弹消息、不弹 toast：这是用户自己开的自动清理，每次下完都弹
            // 一条"已清理 1 项"反而是噪音。状态条轻轻带一下就够了。
            self.set_status(format!("已自动清理 {removed} 条已完成的任务"), false);
            save_tasks(&self.gui);
        }
    }

    /// 左侧整高边栏。
    ///
    /// 布局参考 DSH 的侧栏：最上面是 `ADL` 品牌字，接着是主操作按钮（新建下载），
    /// 然后是主导航 + 插件分组，最后把"设置"钉在左下角。
    /// 收起时整个侧栏不渲染（`Panel::left` 外面那层 `if` 决定），
    /// 品牌字由 `titlebar()` 在折叠键右侧补画，所以这里不处理收起态。
    fn sidebar(&mut self, ui: &mut egui::Ui) {
        // ── 品牌：只写 ADL ──
        // 早先是个青绿方块加一个字母 A，再配 "ADL / 下载器" 两行小字；
        // 用户觉得那个假图标不好看，改成纯文字。
        ui.add_space(8.0);
        ui.label(egui::RichText::new("ADL").size(19.0).strong().color(teal()));
        ui.add_space(10.0);

        // ── 主操作：新建下载（取代原来的"添加下载"导航项）──
        let btn_h = 34.0;
        let (btn_rect, _) =
            ui.allocate_exact_size(egui::vec2(ui.available_width(), btn_h), egui::Sense::hover());
        if adl_ui::widgets::small_button(ui, btn_rect, "+ 新建下载", true) {
            // 每次点都开一个**新**小窗，不复用旧的 —— 用户可能想一边下一个、
            // 一边准备下另一个（m27046 要的 IDM 式多窗口）。
            let id = self.add_seq;
            self.add_seq += 1;
            self.add_wins.push(addwin::AddWin::empty(id));
        }
        ui.add_space(12.0);

        // ── 主导航 ──
        //
        // 这一段写法有点绕，原因是"小绿条要跨行滑动"：竖条不能由每一行自己画
        // —— 切页那一帧旧选中行已经不渲染了，竖条会原地消失再在下一行冒出来，
        // 就是用户说的"点任务列表时直接出现"。所以这里只记录选中行在哪，
        // 等整栏画完再用 `nav_bar` 统一画一次。
        let fill = self.page_fill;
        let mut sel_geom: Option<(f32, f32, f32)> = None;
        let mut track = |ui: &mut egui::Ui, sel: bool, label: &str| {
            let r = adl_ui::widgets::nav_item_anim(ui, sel, label, fill);
            if sel {
                sel_geom = Some((r.rect.left(), r.rect.top(), r.rect.height()));
            }
            r.clicked()
        };

        if track(ui, self.tab == Tab::Home, "主页") {
            self.switch_tab(Tab::Home);
        }
        ui.add_space(2.0);
        if track(ui, self.tab == Tab::Tasks, "任务列表") {
            self.switch_tab(Tab::Tasks);
        }
        ui.add_space(2.0);
        // 常驻插件页：装了什么、启用没启用、声明了哪些 hook，都在这儿看。
        // 它上面的"插件页面"分组是插件自己声明的页，两者不冲突。
        if track(ui, self.tab == Tab::Plugins, "插件") {
            self.switch_tab(Tab::Plugins);
        }
        ui.add_space(2.0);
        // 终端：原 Ctrl+K 命令面板改成的独立页面，有滚动历史。
        if track(ui, self.tab == Tab::Terminal, "终端") {
            self.switch_tab(Tab::Terminal);
            self.term.focus = true;
        }
        ui.add_space(2.0);
        // 浏览器接管：扩展那边只有一个开关，其余设置全在这一页（m24075）。
        if track(ui, self.tab == Tab::Browser, "浏览器接管") {
            self.switch_tab(Tab::Browser);
        }

        // ── 插件：页面 + 最多 5 个设置入口，超出的走"更多设置" ──
        let pages = self
            .plugin_snapshot
            .get("pages")
            .and_then(|x| x.as_array())
            .cloned()
            .unwrap_or_default();
        // 有设置的插件各算一个入口；最多在侧栏放 5 个，其余收进"更多"
        //
        // 显示名用插件自己声明的 `name`（"本地媒体转换 设置"），不是 id ——
        // 之前直接拿 id 拼，侧栏上是一串 `com.kralisxc.media-conve…` 被截断
        // 的反向域名，看不出是什么东西。
        let plugin_names: std::collections::HashMap<String, String> = self
            .plugin_snapshot
            .get("all")
            .and_then(|x| x.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|p| {
                        let id = p.get("id")?.as_str()?.to_string();
                        let name = p
                            .get("name")
                            .and_then(|x| x.as_str())
                            .filter(|s| !s.is_empty())
                            .unwrap_or(&id)
                            .to_string();
                        Some((id, name))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut setting_plugins: Vec<(String, String)> = Vec::new();
        if let Some(arr) = self.plugin_snapshot.get("settings").and_then(|x| x.as_array()) {
            for s in arr {
                let plugin = s.get("plugin").and_then(|x| x.as_str()).unwrap_or("");
                if plugin.is_empty() {
                    continue;
                }
                if !setting_plugins.iter().any(|(p, _)| p == plugin) {
                    let name = plugin_names
                        .get(plugin)
                        .cloned()
                        .unwrap_or_else(|| plugin.to_string());
                    setting_plugins.push((plugin.to_string(), name));
                }
            }
        }
        let shown = setting_plugins.len().min(5);
        let has_more = setting_plugins.len() > shown;

        if !pages.is_empty() || !setting_plugins.is_empty() {
            // 分隔只留一条极淡的线，不再写"插件页面"这种小字分组标题。
            //
            // 原来那行灰色小字既难看清，又把插件页压成了"二级入口"，而用户
            // 的心智是"插件页也是页面"，与主页/任务列表平级。现在插件声明的
            // 页面直接排进主导航，靠一条 `hairline` 做视觉分隔就够了。
            ui.add_space(10.0);
            adl_ui::widgets::hairline(ui);
            ui.add_space(8.0);
            for p in pages {
                let plugin = p
                    .get("plugin")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                let id = p.get("id").and_then(|x| x.as_str()).unwrap_or("").to_string();
                let title = p
                    .get("title")
                    .and_then(|x| x.as_str())
                    .unwrap_or(&id)
                    .to_string();
                let selected =
                    matches!(&self.tab, Tab::Plugin(pl, pg) if pl == &plugin && pg == &id);
                if track(ui, selected, &title) {
                    self.switch_tab(Tab::Plugin(plugin.clone(), id.clone()));
                    self.plugin_view = None;
                    self.reload_plugin_view();
                }
                ui.add_space(2.0);
            }
            for (plugin, name) in setting_plugins.iter().take(shown) {
                let tab_id = format!("settings:{plugin}");
                let selected =
                    matches!(&self.tab, Tab::Plugin(pl, pg) if pl == "adl" && pg == &tab_id);
                let label = format!("{name} 设置");
                if track(ui, selected, &label) {
                    self.switch_tab(Tab::Plugin("adl".to_string(), tab_id));
                }
                ui.add_space(2.0);
            }
            if has_more {
                if track(ui, false, "更多设置…") {
                    self.switch_tab(Tab::Settings);
                }
                ui.add_space(2.0);
            }
        }

        // ── 底部：设置 + 模式胶囊 + 快捷键提示 ──
        let trusted = self
            .plugin_snapshot
            .get("trusted")
            .and_then(|x| x.as_bool())
            .unwrap_or(false);
        ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
            // bottom_up 从下往上排，这里加的就是"距离窗口底边"的留白。
            // 只给 2 会贴底：模式胶囊的下半圈圆角正好压在窗口边缘上。
            ui.add_space(10.0);
            let (txt, fg, bg) = if trusted {
                (
                    "信任模式",
                    egui::Color32::from_rgb(0x8B, 0x5A, 0x10),
                    egui::Color32::from_rgb(0xFD, 0xF2, 0xDC),
                )
            } else {
                ("安全模式", teal(), egui::Color32::from_rgb(0xDD, 0xEE, 0xE9))
            };
            let (rect, _) = ui.allocate_exact_size(egui::vec2(76.0, 22.0), egui::Sense::hover());
            ui.painter()
                .rect_filled(rect, egui::CornerRadius::same(11), bg);
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                txt,
                egui::FontId::proportional(12.0),
                fg,
            );
            ui.add_space(8.0);
            // 设置钉在左下角
            if track(ui, self.tab == Tab::Settings, "设置") {
                self.switch_tab(Tab::Settings);
            }
            ui.add_space(2.0);
            // 消息紧挨在设置上方：`bottom_up` 里后加的在上，所以放在设置之后。
            // 未读数直接写进标题，不然用户永远不会想到点进来。
            let unread = self.notices.unread();
            let label = if unread > 0 {
                format!("消息 ({unread})")
            } else {
                "消息".to_string()
            };
            if track(ui, self.tab == Tab::Notices, &label) {
                self.switch_tab(Tab::Notices);
            }
            ui.add_space(4.0);
        });

        // 整栏画完，最后补画竖条 —— 它要跨行滑动，所以必须由这里统一决定位置。
        //
        // `slide` 是插值后的 y（朝 `top` 缓动）。首帧 `nav_slide` 是 `None`，
        // 直接吸附到目标位置，避免进侧栏时竖条从顶上滑下来。
        if let Some((left, top, h)) = sel_geom {
            let ctx = ui.ctx();
            let slide = match self.nav_slide {
                Some(_) => {
                    let t = ctx.animate_value_with_time(
                        egui::Id::unique("adl_nav_slide"),
                        top,
                        NAV_SLIDE_SECS,
                    );
                    if (t - top).abs() > 0.5 {
                        ctx.request_repaint();
                    }
                    t
                }
                None => top,
            };
            self.nav_slide = Some(slide);
            adl_ui::widgets::nav_bar(ui, left, slide, h);
        }
    }

    /// 换页进度：0.0..=1.0，缓出。
    ///
    /// 页签一变就重置起点，于是选中底色重新从左到右铺一遍、页面内容同时
    /// 从上往下刷出来。两者共用这一个值，才像"一次切换"而不是两件事。
    fn tick_page(&mut self, ctx: &egui::Context) -> f32 {
        if self.page_last_tab.as_ref() != Some(&self.tab) {
            self.page_last_tab = Some(self.tab.clone());
            self.page_start = Some(Instant::now());
        }
        let Some(t0) = self.page_start else {
            return 1.0;
        };
        let t = (t0.elapsed().as_secs_f32() / NAV_FILL_SECS).clamp(0.0, 1.0);
        if t < 1.0 {
            ctx.request_repaint();
        }
        1.0 - (1.0 - t) * (1.0 - t)
    }

    /// 统一换页入口：先重置过渡时钟，再切目标页。
    ///
    /// `tick_page` 在本帧标题栏/侧栏绘制前只计算一次；如果点击发生在侧栏里，
    /// 只改 `self.tab` 会让本帧 CentralPanel 立刻用**旧页的 1.0 透明度**画
    /// 新页面，下一帧才从头淡入——肉眼看就是"新页先完整闪一下、再淡入一次"。
    /// 所以点击/快捷键/自动跳转全部走这里：当场把页面进度归零，等到下一帧
    /// 才从透明淡入，中间不会出现满不透明度的一帧。
    fn switch_tab(&mut self, tab: Tab) {
        if self.tab == tab {
            return;
        }
        self.tab = tab;
        self.page_last_tab = Some(self.tab.clone());
        self.page_start = Some(Instant::now());
        self.page_fill = 0.0;
    }

    fn page_title(&self) -> String {
        match &self.tab {
            Tab::Home => "主页".to_string(),
            Tab::Tasks => "任务列表".to_string(),
            Tab::History => "下载历史".to_string(),
            Tab::Plugins => "插件".to_string(),
            Tab::Notices => "消息".to_string(),
            Tab::Terminal => "终端".to_string(),
            Tab::TaskDetail(id) => format!("任务 #{id}"),
            Tab::Settings => "设置".to_string(),
            Tab::Browser => "浏览器接管".to_string(),
            Tab::Plugin(plugin, page) => {
                // 插件设置伪页面：`adl` + `settings:<pluginId>`
                if plugin == "adl" {
                    if let Some(pid) = page.strip_prefix("settings:") {
                        // 标题用插件自己声明的 `name`，与侧栏入口保持一致
                        // （侧栏已经改成 name 了，标题还写 id 会一页两个名字）。
                        let shown = self
                            .plugin_snapshot
                            .get("all")
                            .and_then(|x| x.as_array())
                            .and_then(|a| {
                                a.iter().find_map(|p| {
                                    if p.get("id").and_then(|x| x.as_str()) == Some(pid) {
                                        p.get("name")
                                            .and_then(|x| x.as_str())
                                            .filter(|s| !s.is_empty())
                                            .map(|s| s.to_string())
                                    } else {
                                        None
                                    }
                                })
                            });
                        let shown = shown.unwrap_or_else(|| pid.to_string());
                        return format!("{shown} · 设置");
                    }
                }
                let p = page.clone();
                let pl = plugin.clone();
                self.plugin_snapshot
                    .get("pages")
                    .and_then(|x| x.as_array())
                    .and_then(|arr| {
                        arr.iter().find_map(|n| {
                            let same_plugin =
                                n.get("plugin").and_then(|x| x.as_str()) == Some(pl.as_str());
                            let same_page =
                                n.get("id").and_then(|x| x.as_str()) == Some(p.as_str());
                            if same_plugin && same_page {
                                n.get("title")
                                    .and_then(|x| x.as_str())
                                    .map(|s| s.to_string())
                            } else {
                                None
                            }
                        })
                    })
                    .unwrap_or_else(|| "插件页面".to_string())
            }
        }
    }

    /// 自绘标题栏：侧栏显隐键 + 可拖动空白区 + 最小化/最大化/关闭。
    ///
    /// 窗口用 `.with_decorations(false)` 关掉了系统标题栏，所以这里的拖动与
    /// 双击最大化必须自己实现（`ViewportCommand::StartDrag` / `Maximized`）。
    /// 拖动区只覆盖标题栏里除按钮外的部分，否则点按钮会变成拖窗口。
    ///
    /// 显隐键放最左上角（与用户要的第 5 张参考图一致）：这一栏与窗口三键
    /// 本该是同一个横条，而不是让侧栏顶部再单独占一行。
    fn titlebar(&mut self, ui: &mut egui::Ui) {
        // 跟随系统状态（用户用快捷键 Win+↑ 时也要同步）
        if let Some(m) = ui.ctx().input(|i| i.viewport().maximized) {
            self.maximized = m;
        }

        let band = ui.available_rect_before_wrap();
        let cy = band.center().y;

        // 折叠/展开侧栏
        //
        // 🔴 位置按平台分左右，因为窗口按钮已经分了左右：
        //   Windows —— 无边框，三键自绘在**右**边（见下面），折叠键留在最左；
        //   macOS   —— 系统标题栏，红黄绿在**左**上角，折叠键必须在**右**边，
        //              否则会和红黄绿挤在同一角（用户 m53917：「保留系统的，
        //              但是我们这个收起怎么放呢在mac上，放在右边吗？」)。
        //              这个 band 在 mac 上是系统标题栏**下方**那一条，右边空着
        //              正好放它。
        let tw = 34.0;
        let th = band.height().min(34.0);
        #[cfg(target_os = "macos")]
        let toggle_x = band.right() - tw / 2.0;
        #[cfg(not(target_os = "macos"))]
        let toggle_x = band.left() + tw / 2.0;
        let toggle_rect =
            egui::Rect::from_center_size(egui::pos2(toggle_x, cy), egui::vec2(tw, th));
        if adl_ui::widgets::sidebar_toggle(ui, toggle_rect, self.sidebar_collapsed) {
            self.sidebar_collapsed = !self.sidebar_collapsed;
            let mut cfg = self.gui.cfg.lock().unwrap();
            cfg.sidebar_collapsed = self.sidebar_collapsed;
            let _ = cfg.save();
        }

        // 侧栏收起后标题栏不再补画 "ADL"（用户要求）。
        // 收起时整个界面只剩折叠键与窗口三键，品牌字跟着侧栏一起消失，
        // 这样"收起"才是真的收干净，而不是换个地方继续占位。

        // 右侧三个窗口按钮，从右缘往左排
        //
        // 🔴 macOS 上**不画**这三个：那边用的是系统标题栏（见 main() 里
        // `with_decorations` 的 cfg），左上角本来就有红黄绿三个圆点，
        // 功能完全重合。再画一套右对齐的方块按钮，Mac 用户会觉得这是一个
        // 套了 Windows 皮肤的怪东西。
        let bw = 46.0;
        let bh = band.height().min(34.0);
        let close_rect = egui::Rect::from_center_size(
            egui::pos2(band.right() - bw / 2.0, cy),
            egui::vec2(bw, bh),
        );
        let max_rect = close_rect.translate(egui::vec2(-bw, 0.0));
        let min_rect = max_rect.translate(egui::vec2(-bw, 0.0));

        // 品牌与拖动区：夹在折叠键与窗口三键之间。
        //
        //   Windows —— 左边是折叠键、右边是三键 → `[toggle.right, min.left-6]`
        //   macOS   —— 折叠键已经挪到最右、左边没有三键 → `[band.left, toggle.left-4]`
        //
        // mac 上系统标题栏自己负责拖动，这个 drag_rect 其实用不上，但留着更省事：
        // 万一将来改成 `with_titlebar_transparent(true)`（内容铺到标题栏底下），
        // 这条横带就能直接接手拖动。
        #[cfg(target_os = "macos")]
        let drag_rect = egui::Rect::from_min_max(
            egui::pos2(band.left(), band.top()),
            egui::pos2(toggle_rect.left() - 4.0, band.bottom()),
        );
        #[cfg(not(target_os = "macos"))]
        let drag_rect = egui::Rect::from_min_max(
            egui::pos2(toggle_rect.right() + 4.0, band.top()),
            egui::pos2(min_rect.left() - 6.0, band.bottom()),
        );
        let drag = ui.interact(
            drag_rect,
            ui.scope_id().with("adl_titlebar_drag"),
            egui::Sense::click_and_drag(),
        );
        if drag.drag_started() {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
        }
        if drag.double_clicked() {
            self.toggle_maximize(ui.ctx());
        }

        // 品牌字：侧栏显示时在侧栏里，隐藏时在标题栏补一个（见上）
        let _ = drag_rect;

        #[cfg(not(target_os = "macos"))]
        {
            if adl_ui::widgets::window_button(ui, min_rect, adl_ui::WindowButton::Minimize) {
                ui.ctx()
                    .send_viewport_cmd(egui::ViewportCommand::Minimized(true));
            }
            let kind = if self.maximized {
                adl_ui::WindowButton::Restore
            } else {
                adl_ui::WindowButton::Maximize
            };
            if adl_ui::widgets::window_button(ui, max_rect, kind) {
                self.toggle_maximize(ui.ctx());
            }
            if adl_ui::widgets::window_button(ui, close_rect, adl_ui::WindowButton::Close) {
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
        #[cfg(target_os = "macos")]
        {
            // 三个矩形算出来了但用不上，消掉 unused 警告。
            let _ = (min_rect, max_rect, close_rect);
        }
    }

    fn toggle_maximize(&mut self, ctx: &egui::Context) {
        self.maximized = !self.maximized;
        ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(self.maximized));
    }

    /// 顶栏：左侧页面标题，右侧一排状态 chip（参考 DSH 的顶栏）。
    ///
    /// 三个状态（限速档位 / 活跃线路 / 下载进度）已合并成右上角单一入口：
    /// 静止时只有一枚叠层图标；悬停或运行中向左拉长为摘要，运行中边框绕行；
    /// 点击后展开下载概况面板——实时速度、任务分布、并发/限速调整和任务列表
    /// 都在同一张卡片里完成，不再各弹一个孤立菜单。
    ///
    /// 不放"退出"按钮：标题栏右上角已经有系统级关闭键，重复摆两个关闭
    /// 入口会让人犹豫"这两个有什么区别"。
    fn topbar(&mut self, ui: &mut egui::Ui) {
        let title = self.page_title();
        // 顶栏每帧都在，之前为了几个计数把整张任务表连同 `runs` 全克隆一遍。
        // 这里只持有锁做聚合；任务弹层只在用户真的展开时才取有界快照。
        let mut stats = hub::HubStats::default();
        {
            let tasks = self.gui.tasks.lock().unwrap();
            stats.total = tasks.len();
            for t in tasks.iter() {
                match t.status.as_str() {
                    "downloading" => stats.running += 1,
                    "queued" => stats.queued += 1,
                    "paused" => stats.paused += 1,
                    "completed" => stats.done += 1,
                    "failed" => stats.failed += 1,
                    _ => {}
                }
                if t.status == "downloading" {
                    stats.conns = stats.conns.saturating_add(t.connections);
                    stats.speed_bps = stats.speed_bps.saturating_add(t.speed);
                }
                if t.total > 0 {
                    stats.bytes_total = stats.bytes_total.saturating_add(t.total);
                    stats.bytes_done = stats
                        .bytes_done
                        .saturating_add(t.completed.min(t.total));
                }
            }
        }

        // 限速 / 并发：从配置读当前值，浮层里直接调。
        let (limit, unit, max_conns) = {
            let cfg = self.gui.cfg.lock().unwrap();
            (cfg.limit, cfg.limit_unit.clone(), cfg.connections as u64)
        };
        let hub_label = stats.chip_label();
        let running_now = stats.running > 0;
        let mut hub_act = hub::HubAction::default();

        ui.horizontal(|ui| {
            ui.add_space(2.0);
            ui.label(egui::RichText::new(title).size(16.0).color(ink()));

            // 单一概况入口，贴右排；它向左展开不会挤到页面标题。
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_space(2.0);
                let hub_resp = adl_ui::widgets::icon_chip(
                    ui,
                    &hub_label,
                    ChipIcon::Stack,
                    running_now,
                    running_now,
                );
                hub_resp.clone().on_hover_text(format!(
                    "下载概况 · 进行中 {} · 完成 {}/{}（点击展开）",
                    stats.running, stats.done, stats.total
                ));
                let popup = egui::Popup::menu(&hub_resp)
                    .gap(8.0)
                    // 面板比图标宽得多：右缘对齐入口，始终朝窗口内侧展开，
                    // 不会从卡片右边溢出到窗口外。
                    .align(egui::RectAlign::BOTTOM_END)
                    .frame(hub::panel_frame(&pal()));
                adl_ui::widgets::set_chip_popup_open(ui, ChipIcon::Stack, popup.is_open());
                popup.show(|ui| {
                    let tasks = snapshot(&self.gui);
                    hub_act = hub::hub_panel(
                        ui,
                        &tasks,
                        &stats,
                        limit,
                        &unit,
                        max_conns,
                        &self.power_status,
                        self.low_power,
                    );
                });
            });
        });

        // 先把公开动作处理完；跳转放最后，本帧其余设置已经送到配置/队列。
        if let Some(v) = hub_act.picked_limit {
            {
                let mut cfg = self.gui.cfg.lock().unwrap();
                cfg.limit = v;
                let _ = cfg.save();
            }
            self.s_limit = v;
            self.set_status(
                if v == 0 {
                    "已切换为不限速".to_string()
                } else {
                    format!("限速已设为 {}", format_speed_unit(v, &unit))
                },
                false,
            );
        }
        if let Some(v) = hub_act.picked_connections {
            let v = adl_core::clamp_concurrency(v as usize) as u64;
            {
                let mut cfg = self.gui.cfg.lock().unwrap();
                cfg.connections = v as usize;
                let _ = cfg.save();
            }
            self.s_conn = v;
            self.set_status(format!("单任务并发上限已设为 {v} 条"), false);
        }
        if hub_act.clear_finished {
            self.clear_finished();
            self.set_status("已清空已完成的任务", false);
        }
        if hub_act.pause_all {
            pause_all(&self.gui);
            self.set_status("已暂停全部下载任务", false);
        }
        if hub_act.resume_all {
            resume_all(&self.gui);
            self.set_status("已恢复暂停/失败的任务", false);
        }
        if let Some(id) = hub_act.open_task {
            self.switch_tab(Tab::TaskDetail(id));
        } else if hub_act.open_tasks {
            self.switch_tab(Tab::Tasks);
        } else if hub_act.open_settings {
            self.switch_tab(Tab::Settings);
        }
    }

    /// 单个任务的详情页：热力矩阵 + 每条线路的下载量。
    ///
    /// 数据来源分两块：
    /// - **已完成的分片**来自落盘的 `.adl` 控制文件里的位图（1 bit = 1 片，
    ///   片长 `DEFAULT_PIECE_LENGTH` = 1 MiB）—— 这是唯一能拿到"整张图"的地方；
    /// - **正在跑的分片**来自 `TaskView.runs`（引擎每 64 KB 上报一次，
    ///   见 `adl_core::hooks::RunInfo`），它带真实区间与已写字节。
    ///
    /// 两条合起来才画得出"哪块已经好了、哪块正在动、哪块还没开始"。
    fn page_task_detail(&mut self, ui: &mut egui::Ui, id: u64) {
        ui.add_space(2.0);
        let Some(task) = snapshot_one(&self.gui, id) else {
            adl_ui::widgets::card(ui, |ui| {
                adl_ui::widgets::section_title(ui, "任务已不存在");
                ui.add_space(8.0);
                adl_ui::widgets::hint(ui, "它可能已经被删掉了。");
                ui.add_space(10.0);
                if ui.button("← 回到任务列表").clicked() {
                    self.switch_tab(Tab::Tasks);
                }
            });
            return;
        };
        let t = &task;

        let name = display_name(t);
        let plugin_actions = task_actions_for(&self.plugin_snapshot, &t.url);
        let (status_txt, status_color) = status_style_task(&t.status, t.stopping);
        let frac = if t.total > 0 {
            (t.completed as f32 / t.total as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };

        // ── 顶部：名字 + 状态 + 主要动作 ──
        adl_ui::widgets::card(ui, |ui| {
            ui.horizontal(|ui| {
                if ui.button("←").on_hover_text("回到任务列表").clicked() {
                    self.switch_tab(Tab::Tasks);
                }
                ui.add_space(2.0);
                ui.label(
                    egui::RichText::new(&name)
                        .size(15.0)
                        .strong()
                        .color(pal().ink),
                );
                ui.add_space(8.0);
                adl_ui::widgets::badge(ui, status_txt, status_color);

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("删除…").clicked() {
                        let has_file = queue_fn::targets_of(
                            t.path.as_deref(),
                            t.dir.as_deref(),
                            &t.url,
                        )
                        .iter()
                        .any(|p| p.exists());
                        self.del_ask = Some(DeleteAsk {
                            id: t.id,
                            name: name.clone(),
                            has_file,
                            delete_files: has_file,
                            remember: false,
                        });
                    }
                    if matches!(t.status.as_str(), "paused" | "failed") {
                        if ui.button("继续").clicked() {
                            let _ = resume_task(&self.gui, &json!({"id": id}));
                        }
                    } else if matches!(t.status.as_str(), "downloading" | "queued") {
                        if ui.button("暂停").clicked() {
                            let _ = pause_task(&self.gui, &json!({"id": id}));
                        }
                    }
                    if ui.button("打开目录").clicked() {
                        if let Some(p) = t.path.as_ref().filter(|p| !p.is_empty()) {
                            let dir = std::path::Path::new(p)
                                .parent()
                                .map(|d| d.to_path_buf())
                                .unwrap_or_else(|| std::path::PathBuf::from(p));
                            let _ = platform::open_path(&dir);
                        } else {
                            self.set_status("这个任务还没有落盘路径", true);
                        }
                    }
                });
            });

            // 插件声明的「作用于单个任务」的动作（`place = "task"`）单独一排，
            // 不再和「删除/暂停/打开目录」挤在标题右侧：media-converter 有两个
            // 动作，长标签堆在右对齐区会把标题挤压甚至跑出卡片。现在放标题
            // 下方自然换行，和破坏性按钮分区，一眼知道这是插件的工具入口。
            if !plugin_actions.is_empty() {
                ui.add_space(9.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(7.0, 5.0);
                    adl_ui::widgets::badge(ui, "插件工具", pal().accent);
                    for (plugin, action, label) in &plugin_actions {
                        if ui
                            .button(label.as_str())
                            .on_hover_text(format!("由插件 {plugin} 提供"))
                            .clicked()
                        {
                            self.run_task_action(plugin, action, t.id);
                        }
                    }
                });
            }

            ui.add_space(10.0);
            ui.horizontal(|ui| {
                let bar_w = (ui.available_width() - 90.0).max(80.0);
                ui.add(
                    egui::ProgressBar::new(frac)
                        .desired_width(bar_w)
                        .desired_height(8.0)
                        .corner_radius(egui::CornerRadius::same(3))
                        .fill(teal()),
                );
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new(format!("{:.1}%", frac * 100.0))
                        .small()
                        .color(muted()),
                );
            });

            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                let kv = |ui: &mut egui::Ui, k: &str, v: String| {
                    ui.label(egui::RichText::new(k).small().color(muted()));
                    ui.label(egui::RichText::new(v).small().color(pal().ink));
                    ui.add_space(14.0);
                };
                kv(ui, "已下载", format_bytes(t.completed));
                kv(ui, "总大小", format_bytes(t.total));
                kv(
                    ui,
                    "速度",
                    if t.speed > 0 { format_speed(t.speed) } else { "—".into() },
                );
                kv(ui, "活跃线路", format!("{} / {}", t.connections, t.runs.len()));
            });

            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new("地址").small().color(muted()));
                ui.label(egui::RichText::new(&t.url).small().color(pal().ink));
            });
            if let Some(p) = t.path.as_ref().filter(|p| !p.is_empty()) {
                ui.horizontal_wrapped(|ui| {
                    ui.label(egui::RichText::new("保存到").small().color(muted()));
                    ui.label(egui::RichText::new(p).small().color(pal().ink));
                });
            }
            if let Some(e) = t.error.as_ref().filter(|e| !e.is_empty()) {
                ui.add_space(6.0);
                ui.label(egui::RichText::new(e).small().color(pal().danger));
            }
        });

        // ── 分片热力矩阵 ──
        ui.add_space(10.0);
        adl_ui::widgets::card(ui, |ui| {
            ui.horizontal(|ui| {
                adl_ui::widgets::section_title(ui, "分片");
                ui.add_space(8.0);
                adl_ui::widgets::hint(
                    ui,
                    "一格 = 1 MiB。绿=已完成，橙=正在下载，灰=还没开始。",
                );
            });
            ui.add_space(10.0);

            match piece_states(t) {
                Some((pieces, done, active)) => {
                    piece_matrix(ui, pieces, &done, &active);
                    ui.add_space(8.0);
                    let done_n = done.iter().filter(|b| **b).count();
                    adl_ui::widgets::hint(
                        ui,
                        &format!(
                            "共 {pieces} 片，已完成 {done_n} 片，正在下载 {} 片。",
                            active.len()
                        ),
                    );
                }
                None => {
                    adl_ui::widgets::hint(
                        ui,
                        "还没有控制文件（任务刚建立或已清理），暂时画不出分片图。",
                    );
                }
            }
        });

        // ── 每条线路的下载量 ──
        ui.add_space(10.0);
        adl_ui::widgets::card(ui, |ui| {
            ui.horizontal(|ui| {
                adl_ui::widgets::section_title(ui, "活跃线路");
                ui.add_space(8.0);
                adl_ui::widgets::hint(
                    ui,
                    "引擎此刻正在跑的分片区间与各自写入的字节数。",
                );
            });
            ui.add_space(10.0);

            if t.runs.is_empty() {
                adl_ui::widgets::hint(
                    ui,
                    if t.status == "downloading" {
                        "这一帧没有在跑的线路（可能正在重试或等待调度）。"
                    } else {
                        "任务没在跑，没有活跃线路。"
                    },
                );
                return;
            }

            let mut runs: Vec<&adl_core::hooks::RunInfo> = t.runs.iter().collect();
            runs.sort_by_key(|r| r.start);
            for (i, r) in runs.iter().enumerate() {
                let span = r.end.saturating_sub(r.start) + 1;
                let ratio = if span > 0 {
                    (r.written as f32 / span as f32).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(format!("#{}", i + 1))
                            .small()
                            .color(muted()),
                    );
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new(format!(
                            "{:>12} – {:>12}",
                            format_bytes(r.start),
                            format_bytes(r.end)
                        ))
                        .monospace()
                        .small()
                        .color(pal().ink),
                    );
                    ui.add_space(8.0);
                    let w = (ui.available_width() - 150.0).max(60.0);
                    ui.add(
                        egui::ProgressBar::new(ratio)
                            .desired_width(w)
                            .desired_height(6.0)
                            .corner_radius(egui::CornerRadius::same(3))
                            .fill(pal().warn),
                    );
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new(format!(
                            "{} / {}",
                            format_bytes(r.written),
                            format_bytes(span)
                        ))
                        .small()
                        .color(muted()),
                    );
                });
                ui.add_space(4.0);
            }
        });
    }

    fn page_tasks(&mut self, ui: &mut egui::Ui) {
        ui.add_space(2.0);
        // 工具栏动作（插件）
        let actions: Vec<(String, String, String)> = self
            .plugin_snapshot
            .get("actions")
            .and_then(|x| x.as_array())
            .map(|arr| {
                arr.iter()
                    .filter(|a| a.get("place").and_then(|x| x.as_str()) == Some("toolbar"))
                    .filter_map(|a| {
                        Some((
                            a.get("plugin")?.as_str()?.to_string(),
                            a.get("id")?.as_str()?.to_string(),
                            a.get("label")?.as_str()?.to_string(),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        if !actions.is_empty() {
            ui.horizontal(|ui| {
                for (plugin, action, label) in actions {
                    if ui.button(label).clicked() {
                        self.run_action(&plugin, &action);
                    }
                }
            });
        }

        // 插件正在跑的外部程序（转码）进度条。
        //
        // 用户在任务上点了「转 MP4」之后，ffmpeg 可能跑十几分钟，以前界面
        // 上只有一条"正在处理"的消息，看不出是在转还是卡死了（用户 m34152
        // 第 2 条）。这里把 `job_progress` 里的条目画成一行：插件名 + 细进度条
        // + 百分比；超过 `JOB_PROGRESS_TTL` 没更新的自动清掉（插件崩了/被杀的
        // 时候没人来删，不清理会一直挂在那里骗人）。
        self.draw_job_progress(ui);

        // 只在这一帧拿到只读快照的 Arc；后续筛选/排序用引用视图，不复制 TaskView。
        // 圆角边框的 25fps 中间帧若任务版本没变，直接复用同一份快照。
        let task_snapshot = self.tasks_cached();
        let mut tasks: Vec<&TaskView> = task_snapshot.iter().collect();

        // 勾选集合里可能残留已经消失的任务 id（被删除、被自动清理、
        // 或者上一次运行留下的），每帧先按当前列表清一遍。
        // 不做这件事的话「已选 3 条」会随着列表变短一直挂着，
        // 点批量删除时又把早已不存在的 id 再删一遍。
        {
            let live: BTreeSet<u64> = tasks.iter().map(|t| t.id).collect();
            self.selected.retain(|id| live.contains(id));
        }

        // ── 搜索 / 筛选 / 排序（用户 m18583）───────────────
        //
        // 先过滤再排序：`total` 与 `completed` 都是过滤后的子集，计数才对得上。
        // 默认排序是 `status`，它把"正在下载"顶到最上面、已完成的沉到最下面 ——
        // 用户明确要求过这一点（原来按 id 排，新下的反而在最下面）。
        let mut filter_changed = false;
        // Some(true) = 点了「全部继续」；Some(false) = 点了「全部暂停」。
        let mut bulk_action: Option<bool> = None;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            let search_w = 220.0;
            ui.add(
                egui::TextEdit::singleline(&mut self.task_search)
                    .hint_text("搜索文件名 / 地址")
                    .desired_width(search_w),
            );
            egui::ComboBox::from_id_salt("adl_task_filter")
                .width(96.0)
                .selected_text(match self.task_filter.as_str() {
                    "downloading" => "下载中",
                    "queued" => "排队中",
                    "paused" => "已暂停",
                    "completed" => "已完成",
                    "failed" => "失败",
                    _ => "全部",
                })
                .show_ui(ui, |ui| {
                    for (v, label) in [
                        ("all", "全部"),
                        ("downloading", "下载中"),
                        ("queued", "排队中"),
                        ("paused", "已暂停"),
                        ("completed", "已完成"),
                        ("failed", "失败"),
                    ] {
                        if ui.selectable_label(self.task_filter == v, label).clicked() {
                            self.task_filter = v.to_string();
                            filter_changed = true;
                        }
                    }
                });
            egui::ComboBox::from_id_salt("adl_task_sort")
                .width(104.0)
                .selected_text(match self.task_sort.as_str() {
                    "added" => "按添加时间",
                    "name" => "按文件名",
                    "size" => "按大小",
                    "progress" => "按进度",
                    _ => "按状态",
                })
                .show_ui(ui, |ui| {
                    for (v, label) in [
                        ("status", "按状态"),
                        ("added", "按添加时间"),
                        ("name", "按文件名"),
                        ("size", "按大小"),
                        ("progress", "按进度"),
                    ] {
                        if ui.selectable_label(self.task_sort == v, label).clicked() {
                            self.task_sort = v.to_string();
                            filter_changed = true;
                        }
                    }
                });
            ui.label(
                egui::RichText::new(format!("{} 条", tasks.len()))
                    .small()
                    .color(muted()),
            );
            // 全选 / 反选放这里而不是表头：表头那格是 `Column` 的静态标题，
            // 要放控件就得让 `adl_ui::table` 支持自定义表头，为一个复选框
            // 不值当。按钮在工具条上一样好用，而且"全选"这个词比表头一个
            // 光秃秃的勾更好懂。
            if ui.small_button("全选").clicked() {
                self.selected = tasks.iter().map(|t| t.id).collect();
            }
            if ui.small_button("反选").clicked() {
                let mut next = BTreeSet::new();
                for t in tasks.iter() {
                    if !self.selected.contains(&t.id) {
                        next.insert(t.id);
                    }
                }
                self.selected = next;
            }
            // 批量控制放在右边：任务一多，逐行点暂停很烦。
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("全部继续").clicked() {
                    bulk_action = Some(true);
                }
                if ui.small_button("全部暂停").clicked() {
                    bulk_action = Some(false);
                }
            });
        });

        // ── 多选工具条（用户 m25107：「没有任务列表的多选管理」）──────
        //
        // 勾了才出现：没勾的时候多一行空工具条等于白占 30px 高度。
        // 选中数从 `self.selected` 现算 —— 它是 id 集合，不是"上次点了几个"。
        let selected_n = self.selected.len();
        if selected_n > 0 {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.label(
                    egui::RichText::new(format!("已选 {selected_n} 条"))
                        .small()
                        .color(teal()),
                );
                if ui.small_button("暂停所选").clicked() {
                    let ids: Vec<u64> = self.selected.iter().copied().collect();
                    let mut n = 0;
                    for id in ids {
                        if pause_task(&self.gui, &json!({"id": id})).is_ok() {
                            n += 1;
                        }
                    }
                    self.set_status(format!("已暂停 {n} 条任务"), false);
                }
                if ui.small_button("继续所选").clicked() {
                    let ids: Vec<u64> = self.selected.iter().copied().collect();
                    let mut n = 0;
                    for id in ids {
                        if resume_task(&self.gui, &json!({"id": id})).is_ok() {
                            n += 1;
                        }
                    }
                    self.set_status(format!("已把 {n} 条任务放回队列"), false);
                }
                // 批量转 MP4（用户 m34668）。
                //
                // 只统计"能转"的：已完成、且 URL 是 HLS 播放清单。别的任务
                // 即使勾上也别混进来 —— 用户勾了十条，其中三条不是 m3u8，
                // 弹一句"其中 3 条不是 m3u8 流，已跳过"比什么都不说好。
                let hls_ids: Vec<u64> = {
                    let tasks = self.gui.tasks.lock().unwrap();
                    self.selected
                        .iter()
                        .filter_map(|id| {
                            tasks
                                .iter()
                                .find(|t| t.id == *id)
                                .filter(|t| t.status == "completed" && is_hls_url(&t.url))
                                .map(|t| t.id)
                        })
                        .collect()
                };
                if !hls_ids.is_empty() {
                    let label = if hls_ids.len() == selected_n {
                        format!("批量转 MP4（{} 条）", hls_ids.len())
                    } else {
                        format!("转 MP4（{}/{} 条）", hls_ids.len(), selected_n)
                    };
                    if ui
                        .small_button(label)
                        .on_hover_text(
                            "把选中的 HLS 播放清单逐个交给媒体转换插件，\
                             一次授权之后这批就不再问",
                        )
                        .clicked()
                    {
                        self.bulk_convert = Some(hls_ids);
                        self.pump_bulk_convert();
                    }
                }
                if ui.small_button("删除所选…").clicked() {
                    self.bulk_ask = Some(BulkAsk {
                        ids: self.selected.iter().copied().collect(),
                        // 默认不勾"连文件一起删"：一次十几条时误勾的代价太大。
                        delete_files: false,
                    });
                }
                if ui.small_button("取消选择").clicked() {
                    self.selected.clear();
                }
            });
        }
        if filter_changed {
            // 筛选/排序是用户偏好，下次打开还要在，所以落配置里。
            let mut cfg = self.gui.cfg.lock().unwrap();
            cfg.task_filter = self.task_filter.clone();
            cfg.task_sort = self.task_sort.clone();
            let _ = cfg.save();
        }
        match bulk_action {
            Some(true) => {
                resume_all(&self.gui);
                self.set_status("已把暂停/失败的任务全部放回队列", false);
            }
            Some(false) => {
                pause_all(&self.gui);
                self.set_status("已暂停全部任务", false);
            }
            None => {}
        }

        let needle = self.task_search.trim().to_lowercase();
        if !needle.is_empty() {
            tasks.retain(|t| {
                t.url.to_lowercase().contains(&needle)
                    || display_name(t).to_lowercase().contains(&needle)
            });
        }
        if self.task_filter != "all" {
            tasks.retain(|t| t.status == self.task_filter);
        }
        // 状态排序：下载中 → 排队中 → 暂停/失败 → 完成，同档内按 id 正序
        // （先加的在上面，符合"队列"的直觉）。
        fn rank(s: &str) -> u8 {
            match s {
                "downloading" => 0,
                "queued" => 1,
                "paused" | "failed" => 2,
                _ => 3,
            }
        }
        match self.task_sort.as_str() {
            "added" => tasks.sort_by_key(|t| (std::cmp::Reverse(t.added_unix), t.id)),
            "name" => tasks.sort_by(|a, b| display_name(a).cmp(&display_name(b))),
            "size" => tasks.sort_by_key(|t| (std::cmp::Reverse(t.total), t.id)),
            "progress" => tasks.sort_by(|a, b| {
                let fa = if b.total > 0 { a.completed as f64 / b.total as f64 } else { 0.0 };
                let fb = if b.total > 0 { b.completed as f64 / b.total as f64 } else { 0.0 };
                fb.partial_cmp(&fa).unwrap_or(std::cmp::Ordering::Equal)
            }),
            // 默认：状态档优先，再按 id（先加的在上）
            _ => tasks.sort_by_key(|t| (rank(&t.status), t.id)),
        }

        if tasks.is_empty() {
            if self.gui.tasks.lock().unwrap().is_empty() {
                adl_ui::widgets::empty_state(ui, "还没有下载任务，点左上角「+ 新建下载」开始。");
            } else {
                adl_ui::widgets::empty_state(ui, "没有符合当前筛选条件的任务。");
            }
            return;
        }
        ui.add_space(8.0);

        // 列定义搬到 adl-ui：固定宽 + 一列吃剩余 + 单行截断。
        // 以前这里 170 行手写水平布局与 table_cell(..) 胶水，现在只有表与行。
        let cols = [
            // 多选列（用户 m25107：「没有任务列表的多选管理」）。
            // 34px：刚好放一个 checkbox，再多就白占文件名的地方。
            adl_ui::Column::new("", 34.0),
            adl_ui::Column::new("状态", 72.0),
            adl_ui::Column::remainder("文件"),
            adl_ui::Column::new("进度", 150.0),
            adl_ui::Column::new("速度", 92.0),
            adl_ui::Column::new("大小", 82.0),
            // 152 而不是 104：多了一个「复制」。三个两字按钮 + 间距刚好放下，
            // 挤到 104 的时候「删除」会被表右边裁掉（虚拟表格不给横向滚动）。
            adl_ui::Column::new("操作", 152.0),
        ];

        let mut pause_id: Option<u64> = None;
        let mut resume_id: Option<u64> = None;
        let mut remove_id: Option<u64> = None;
        let mut open_dir_id: Option<u64> = None;
        let mut detail_id: Option<u64> = None;
        let mut copy_url: Option<String> = None;
        // 插件声明的「作用于单个任务」的动作，以及这一帧用户点了哪一个。
        // 每个任务一份（插件可以按扩展名限定哪些动作有意义，见 `task_actions_for`），
        // 所以按行预计算成和 `tasks` 同长的表，行内只做下标。
        let task_actions: Vec<Vec<(String, String, String)>> = tasks
            .iter()
            .map(|t| task_actions_for(&self.plugin_snapshot, &t.url))
            .collect();
        let mut task_action: Option<(String, String, u64)> = None;

        // 行数可能上千（重装系统后补历史时就是），整表渲染会让每帧都画全部行。
        // virtual_table 自带 ScrollArea + show_rows，只画视口里的那几十行。
        adl_ui::table::virtual_table(ui, &cols, tasks.len(), |ui, i, w| {
            let t = &tasks[i];
            let (txt, color) = status_style_task(&t.status, t.stopping);

            // 行首复选框。用自绘的 `widgets::check` 而不是 `ui.checkbox("")`：
            // egui 的复选框填充取 `widgets.inactive.bg_fill`，本主题把它设成了
            // `accent_soft`（#E2F1ED），白卡上几乎看不见（实测整列像空的）。
            // `BTreeSet` 没有可变槽位，先算当前状态再按结果增删。
            adl_ui::widgets::cell(ui, w[0], |ui| {
                if adl_ui::widgets::check(ui, self.selected.contains(&t.id)).clicked() {
                    if !self.selected.remove(&t.id) {
                        self.selected.insert(t.id);
                    }
                }
            });

            adl_ui::widgets::cell(ui, w[1], |ui| {
                let r = ui.label(egui::RichText::new(txt).color(color));
                if t.status == "failed" {
                    let msg = t.error.as_deref().unwrap_or("失败");
                    r.on_hover_text(msg);
                }
            });

            let name = display_name(t);
            adl_ui::widgets::cell(ui, w[2], |ui| {
                // 文件名整格可点 = 直接进详情页（用户 m24756：不用再点「⋯」）。
                if adl_ui::table::truncated_link(ui, &name, &t.url).clicked() {
                    detail_id = Some(t.id);
                }
            });

            let frac = if t.total > 0 {
                (t.completed as f32 / t.total as f32).clamp(0.0, 1.0)
            } else {
                0.0
            };
            // 失败原因不塞进"进度"列（150px 装不下，实测被截成"资源不存在（HTTP 4…"），
            // 改成在进度列给一行短标记，完整原因挂到状态列的悬停提示上。
            adl_ui::widgets::cell(ui, w[3], |ui| {
                if t.status == "completed" {
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new("已完成").color(teal()));
                        // HLS 播放清单落到本地只是几百字节的 .m3u8 文本，双击
                        // 播放器打不开 —— 用户看到的就是"下完了但播不了"
                        // （m31709）。这里给一个就地转 MP4 的按钮，不用再翻
                        // 「⋯」菜单（m32060：转换让用户来点）。
                        if is_hls_url(&t.url) {
                            if ui
                                .small_button("转 MP4")
                                .on_hover_text("把这个播放清单交给插件，拉分片并封装成 MP4")
                                .clicked()
                            {
                                task_action =
                                    Some((HLS_PLUGIN.to_string(), HLS_ACTION.to_string(), t.id));
                            }
                        }
                    });
                } else if t.status == "failed" {
                    ui.label(
                        egui::RichText::new("已中断")
                            .color(egui::Color32::from_rgb(0xB0, 0x30, 0x30)),
                    );
                } else {
                    // 圆角矩形进度条，不是胶囊更不是圆点。
                    //
                    // 原来只给了 `desired_width`，高度就落到主题的
                    // `interact_size.y = 30`；而 ProgressBar 的默认圆角是
                    // **高度的一半**（`progress_bar.rs:137-138`），于是
                    // 20% 时填充宽度被 `min_width = 2*圆角 = 30` 兜住，
                    // 画出来是个 30×30 的实心圆（用户 m15179 截图）。
                    // 现在把高度压到 8、圆角给 3、最小填充宽度自然变成 6，
                    // 才是「细长圆角条」。
                    ui.horizontal(|ui| {
                        let bar_w = (w[3] - 52.0).max(40.0);
                        ui.add(
                            egui::ProgressBar::new(frac)
                                .desired_width(bar_w)
                                .desired_height(8.0)
                                .corner_radius(egui::CornerRadius::same(3))
                                .fill(teal()),
                        );
                        ui.label(
                            egui::RichText::new(format!("{:.0}%", frac * 100.0))
                                .small()
                                .color(muted()),
                        );
                    });
                }
            });

            adl_ui::widgets::cell(ui, w[4], |ui| {
                let s = if t.speed > 0 {
                    format_speed(t.speed)
                } else {
                    "—".to_string()
                };
                ui.label(egui::RichText::new(s).color(muted()));
            });

            adl_ui::widgets::cell(ui, w[5], |ui| {
                ui.label(format_bytes(t.total));
            });

            adl_ui::widgets::cell(ui, w[6], |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    // 只有下载中的任务能暂停，其余状态这里留空会显得缺一块，
                    // 所以已完成/失败/暂停的给一个「继续」。
                    if t.status == "downloading" {
                        if ui.small_button("暂停").clicked() {
                            pause_id = Some(t.id);
                        }
                    } else if t.status == "paused" {
                        if ui
                            .small_button("继续")
                            .on_hover_text("从断点继续下载")
                            .clicked()
                        {
                            resume_id = Some(t.id);
                        }
                    }
                    // 其余操作收进「⋯」：三个两字按钮挤在 152px 里既挤又
                    // 容易点错（用户 m15179：「这些按钮有点挤和奇怪」）。
                    // 菜单里的项都带完整文字，读起来比挤成两个字清楚。
                    let more = adl_ui::widgets::more_button(ui)
                        .on_hover_text("更多操作");
                    egui::Popup::menu(&more).show(|ui| {
                        ui.set_min_width(180.0);
                        let has_path = task_open_dir(t).is_some();
                        if ui
                            .add_enabled(
                                has_path,
                                egui::Button::new("打开文件所在位置")
                                    .frame(true)
                                    .frame_when_inactive(false),
                            )
                            .clicked()
                        {
                            open_dir_id = Some(t.id);
                            ui.close();
                        }
                        if menu_item(ui, "查看详情…").clicked() {
                            detail_id = Some(t.id);
                            ui.close();
                        }
                        if menu_item(ui, "复制下载地址").clicked() {
                            copy_url = Some(t.url.clone());
                            ui.close();
                        }
                        // 插件声明的、作用于单个任务的动作（`place = "task"`）。
                        // 放在这里而不是工具栏：转码这类动作天然要指定"哪一个文件"。
                        if !task_actions[i].is_empty() {
                            ui.separator();
                            adl_ui::widgets::hint(ui, "插件工具");
                        }
                        for (plugin, action, label) in task_actions[i].iter() {
                            if menu_item(ui, label.as_str()).clicked() {
                                task_action = Some((plugin.clone(), action.clone(), t.id));
                                ui.close();
                            }
                        }
                        ui.separator();
                        if menu_item(
                            ui,
                            egui::RichText::new("删除任务…")
                                .color(egui::Color32::from_rgb(0xB0, 0x30, 0x30)),
                        )
                        .clicked()
                        {
                            remove_id = Some(t.id);
                            ui.close();
                        }
                    });
                });
            });
        });

        if let Some(id) = pause_id {
            let _ = pause_task(&self.gui, &json!({"id": id}));
        }
        if let Some(id) = resume_id {
            // 继续 = 把这一条放回队列（原行复用），不再新开一条。
            match resume_task(&self.gui, &json!({"id": id})) {
                Ok(_) => self.set_status(format!("已把 #{id} 放回队列"), false),
                Err(e) => self.set_status(e, true),
            }
        }
        if let Some(id) = open_dir_id {
            // 打开文件所在目录，不打开文件本身 —— 用户想干的是"看一眼""拷走"。
            // 文件还没落盘（正在下 / 暂停中）就打开下载目录本身。
            if let Some(t) = tasks.iter().find(|t| t.id == id) {
                match task_open_dir(t) {
                    Some(dir) => {
                        if let Err(e) = platform::open_path(&dir) {
                            self.set_status(format!("打开目录失败: {e}"), true);
                        }
                    }
                    None => self.set_status("这个任务还没有下载目录", true),
                }
            }
        }
        if let Some(id) = detail_id {
            self.switch_tab(Tab::TaskDetail(id));
        }
        if let Some(id) = remove_id {
            // 删除前先问一句"本地文件要不要一起删"。用户 m15179 要求的
            // "记住选项"存在 cfg.delete_files_choice 里，问过一次就不再问。
            let remembered = self.gui.cfg.lock().unwrap().delete_files_choice;
            if let Some(del_files) = remembered {
                self.do_remove_task(id, del_files);
            } else if let Some(t) = tasks.iter().find(|t| t.id == id) {
                let has_file =
                    queue_fn::targets_of(t.path.as_deref(), t.dir.as_deref(), &t.url)
                        .iter()
                        .any(|p| p.exists());
                self.del_ask = Some(DeleteAsk {
                    id,
                    name: display_name(t),
                    has_file,
                    delete_files: has_file,
                    remember: false,
                });
            }
        }
        if let Some(url) = copy_url {
            ui.ctx().copy_text(url);
            self.set_status("已复制下载地址", false);
        }
        if let Some((plugin, action, id)) = task_action {
            self.run_task_action(&plugin, &action, id);
        }
    }

    /// 真正执行删除。`files` = 是否连本地文件与控制文件一起删。
    fn do_remove_task(&mut self, id: u64, files: bool) {
        match remove_task(&self.gui, &json!({"id": id, "files": files})) {
            Ok(_) => self.set_status(
                if files { format!("已删除任务 #{id} 和本地文件") } else { format!("已删除任务 #{id}") },
                false,
            ),
            Err(e) => self.set_status(e, true),
        }
    }

    /// 批量删除确认弹窗（多选管理，用户 m25107）。
    ///
    /// 与单条删除不同：这里**不问"记住选择"**。记住的语义是"以后删除都按
    /// 这个来"，一条批量删除的选择会顺手改掉用户单条删除的习惯，代价太大。
    fn show_bulk_modal(&mut self, ctx: &egui::Context) {
        let mut go = false;
        let mut cancel = false;

        let a = self.fade.alpha(FADE_SECS);
        let resp = egui::Modal::new(egui::Id::unique("adl_bulk_modal"))
            .frame(fade_frame(ctx, a))
            .backdrop_color(fade_color(egui::Color32::from_black_alpha(100), a))
            .show(ctx, |ui| {
                ui.set_opacity(a);
                ui.set_width(420.0);
                adl_ui::widgets::section_title(ui, "删除所选任务");
                ui.add_space(10.0);
                if let Some(ask) = self.bulk_ask.as_ref() {
                    adl_ui::widgets::hint(ui, &format!("将移除选中的 {} 条任务。", ask.ids.len()));
                }
                ui.add_space(10.0);
                if let Some(ask) = self.bulk_ask.as_mut() {
                    adl_ui::widgets::checkbox(
                        ui,
                        &mut ask.delete_files,
                        "同时删除这些任务的本地文件和控制文件（不可恢复）",
                    );
                    ui.add_space(14.0);
                    ui.horizontal(|ui| {
                        if ui.button("删除").clicked() {
                            go = true;
                        }
                        if ui.button("取消").clicked() {
                            cancel = true;
                        }
                    });
                }
            });

        if resp.should_close() {
            cancel = true;
        }
        if cancel {
            self.bulk_ask = None;
            return;
        }
        if go {
            let (ids, files) = match self.bulk_ask.take() {
                Some(a) => (a.ids, a.delete_files),
                None => return,
            };
            let (n, errs) = remove_tasks_bulk(&self.gui, &ids, files);
            self.selected.clear();
            let msg = if errs == 0 {
                if files {
                    format!("已删除 {n} 条任务和本地文件")
                } else {
                    format!("已删除 {n} 条任务")
                }
            } else {
                format!("已删除 {n} 条任务，{errs} 条失败")
            };
            self.set_status(msg, errs > 0);
        }
    }

    /// 删除确认弹窗：问一句"本地文件要不要一起删"，可勾"记住"。
    fn show_delete_modal(&mut self, ctx: &egui::Context) {
        let mut go: Option<bool> = None;
        let mut cancel = false;

        let a = self.fade.alpha(FADE_SECS);
        let resp = egui::Modal::new(egui::Id::unique("adl_delete_modal"))
            .frame(fade_frame(ctx, a))
            .backdrop_color(fade_color(egui::Color32::from_black_alpha(100), a))
            .show(ctx, |ui| {
            ui.set_opacity(a);
            ui.set_width(420.0);
            adl_ui::widgets::section_title(ui, "删除任务");
            ui.add_space(10.0);
            if let Some(ask) = self.del_ask.as_ref() {
                adl_ui::widgets::hint(ui, &format!("将删除任务「{}」。", ask.name));
            }
            ui.add_space(10.0);

            if let Some(ask) = self.del_ask.as_mut() {
                if !ask.has_file {
                    adl_ui::widgets::hint(ui, "这个任务还没有落盘文件，只会删掉任务记录。");
                } else {
                    adl_ui::widgets::checkbox(
                        ui,
                        &mut ask.delete_files,
                        "同时删除本地文件和控制文件（不可恢复）",
                    );
                }
                ui.add_space(8.0);
                adl_ui::widgets::checkbox(ui, &mut ask.remember, "记住我的选择（以后不再询问）");
                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    let del_files = ask.delete_files && ask.has_file;
                    if ui.button("删除").clicked() {
                        go = Some(del_files);
                    }
                    if ui.button("取消").clicked() {
                        cancel = true;
                    }
                });
            }
        });

        if resp.should_close() {
            cancel = true;
        }
        if cancel {
            self.del_ask = None;
            return;
        }
        if let Some(del_files) = go {
            let (id, remember) = match self.del_ask.take() {
                Some(a) => (a.id, a.remember),
                None => return,
            };
            if remember {
                // 记住 = 以后所有删除都按这次的选择，不再弹这个框。
                let mut cfg = self.gui.cfg.lock().unwrap();
                cfg.delete_files_choice = Some(del_files);
                let _ = cfg.save();
            }
            self.do_remove_task(id, del_files);
        }
    }

    /// 插件要「危险能力」（跑程序 / 读写文件）时的确认框。
    ///
    /// 用户 m32088：「必须弹窗确认是用户需要（权限单独放行），这样不用信任
    /// 模式也行」；m32176 第 4 条：「做成单次确认，就是应用一直开着就弹一次…
    /// 重新开启软件就要重新弹窗」。所以：
    ///   · 点「允许」→ `hostapi::grant` 记进进程内的放行表，**并立刻**接着
    ///     执行刚才点的那个动作（不然用户还得再点一次按钮）；
    ///   · 点「取消」→ 什么都不做，也不留记录（下次点还会问）。
    fn show_grant_modal(&mut self, ctx: &egui::Context) {
        let mut allow = false;
        let mut cancel = false;

        let a = self.fade.alpha(FADE_SECS);
        let resp = egui::Modal::new(egui::Id::unique("adl_grant_modal"))
            .frame(fade_frame(ctx, a))
            .backdrop_color(fade_color(egui::Color32::from_black_alpha(100), a))
            .show(ctx, |ui| {
                ui.set_opacity(a);
                ui.set_width(440.0);
                if let Some(ask) = self.grant_ask.as_ref() {
                    // 大标题先说这次要干什么（用户 m41095）。
                    adl_ui::widgets::section_title(ui, &ask.title);
                    if !ask.what.trim().is_empty() {
                        ui.add_space(6.0);
                        ui.label(
                            egui::RichText::new(&ask.what)
                                .size(12.5)
                                .color(pal().muted),
                        );
                    }
                    ui.add_space(10.0);
                    adl_ui::widgets::hint(
                        ui,
                        &format!("要让「{}」来做这件事，它需要下面这些能力：", ask.name),
                    );
                    ui.add_space(6.0);
                    // 它想要什么，说人话（manifest 里的 risk_explain）。
                    ui.label(
                        egui::RichText::new(&ask.why)
                            .size(12.5)
                            .color(pal().ink),
                    );
                    ui.add_space(10.0);
                    adl_ui::widgets::hint(
                        ui,
                        "允许之后本次运行期间不再询问（关掉软件就失效）。\
                         想去掉这个插件的权限，把设置里的「运行模式」调回安全模式再重启。",
                    );
                }
                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    if ui.button("允许并继续").clicked() {
                        allow = true;
                    }
                    if ui.button("取消").clicked() {
                        cancel = true;
                    }
                });
            });

        if resp.should_close() {
            cancel = true;
        }
        if cancel {
            // 用户不想让它联网：什么都不做，也不留记录（下次点还会问）。
            self.grant_ask = None;
            return;
        }
        if !allow {
            return;
        }
        let Some(ask) = self.grant_ask.take() else {
            return;
        };
        self.grant_plugin(&ask.plugin);
        match ask.then {
            GrantThen::Action { action } => self.do_run_action(&ask.plugin, &action),
            GrantThen::TaskAction { action, task_id } => {
                self.do_run_task_action(&ask.plugin, &action, task_id);
                // 批量转换：刚才那条只是"第一个"，放行之后把剩下的补上。
                //
                // 之所以不在点按钮那一刻就把 N 条都派出去：`run_task_action`
                // 遇到未放行会把**每条**都塞成 `grant_ask`，后一条覆盖前一条，
                // 用户点一次「允许」只会跑掉最后一条。现在一次弹框、一次放行，
                // 头一条由 `GrantThen::TaskAction` 跑，其余走这里。
                self.pump_bulk_convert();
            }
            GrantThen::Command { command } => self.do_run_command(&ask.plugin, &command),
        }
    }

    /// 把一个插件记进本次运行的放行表，并让所有依赖它的派生状态跟上。
    ///
    /// 两条放行路径（主窗口的任务动作框、新建下载窗里的解析卡片）共用这一份，
    /// 免得哪天只改了一边 —— 用户 m38685 那轮就是漏了重建钩子，明明刚点过
    /// 允许，新建下载窗的黄条还写着"还差一步才能用"。
    pub(crate) fn grant_plugin(&mut self, plugin: &str) {
        adl_plugin::hostapi::grant(plugin);
        // 放行之后快照里的 `granted` 变了，插件页的徽章要跟着变。
        self.plugin_snapshot_at = Instant::now() - Duration::from_secs(3600);
        // 🔴 光刷快照不够：内置钩子里那份「转换插件现在能不能干活」
        // （`converter_present`）是在 `build_hooks` 时算死的，放行之后不重建
        // 它就一直停在 false —— 「新建下载」窗的黄条会继续显示「去插件页…」，
        // 明明刚点过允许。放行一次重建一次，代价可以忽略。
        {
            let cfg = self.gui.cfg.lock().unwrap().clone();
            *self.gui.hooks.lock().unwrap() = build_hooks(&cfg);
        }
    }

    /// 卸载插件前的确认框（用户 m43272：「点卸载的确认弹窗」）。
    ///
    /// 确认之后**只打标记**：写进 `cfg.pending_uninstall`，插件这一轮照常
    /// 跑完（用户同一条消息：「卸载后给标记但是不关闭插件，反正我们都是
    /// 重启后自动卸载的」）。目录由下次启动的 `run_pending_uninstall` 删。
    fn show_uninstall_modal(&mut self, ctx: &egui::Context) {
        let mut go = false;
        let mut cancel = false;

        let a = self.fade.alpha(FADE_SECS);
        let resp = egui::Modal::new(egui::Id::unique("adl_uninstall_modal"))
            .frame(fade_frame(ctx, a))
            .backdrop_color(fade_color(egui::Color32::from_black_alpha(100), a))
            .show(ctx, |ui| {
                ui.set_opacity(a);
                ui.set_width(430.0);
                adl_ui::widgets::section_title(ui, "卸载插件");
                ui.add_space(10.0);
                if let Some(ask) = self.uninstall_ask.as_ref() {
                    adl_ui::widgets::hint(
                        ui,
                        &format!("将卸载「{}」。", ask.name),
                    );
                    ui.add_space(6.0);
                    // 把"到底删哪儿"摆出来：插件目录是用户自己可能放东西的地方，
                    // 只说"删掉"容易让人以为连配置一起没了。
                    if !ask.dir.trim().is_empty() {
                        ui.label(
                            egui::RichText::new(&ask.dir)
                                .font(egui::FontId::monospace(11.5))
                                .color(pal().muted),
                        );
                        ui.add_space(6.0);
                    }
                    adl_ui::widgets::hint(
                        ui,
                        "确认后只是打上卸载标记，插件这次照常跑完；\
                         插件目录会在下次启动 ADL 时删除。",
                    );
                }
                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    if ui.button("卸载").clicked() {
                        go = true;
                    }
                    if ui.button("取消").clicked() {
                        cancel = true;
                    }
                });
            });

        if resp.should_close() {
            cancel = true;
        }
        if cancel {
            self.uninstall_ask = None;
            return;
        }
        if !go {
            return;
        }
        let Some(ask) = self.uninstall_ask.take() else {
            return;
        };
        let id = ask.id;

        // 只写标记，不动 `cfg.plugins` 的开关、也不重建 hooks —— 用户明确
        // 要"卸载后不关闭插件"。插件会一直跑到这次进程结束，下次启动
        // `build_hooks` 时它的目录已经没了，自然就不在列表里。
        let mut cfg = self.gui.cfg.lock().unwrap();
        if !cfg.pending_uninstall.iter().any(|x| x == &id) {
            cfg.pending_uninstall.push(id.clone());
        }
        if let Err(e) = cfg.save() {
            drop(cfg);
            self.set_status(format!("保存卸载标记失败: {e}"), true);
            return;
        }
        drop(cfg);
        // 快照要刷：卡片上得出现"待卸载"的标记，否则用户不知道标记打上了。
        self.plugin_snapshot_at = Instant::now() - Duration::from_secs(3600);
        self.set_status(
            format!("已标记卸载 {id}（目录将在下次启动时删除）"),
            false,
        );
    }

    /// 把 `bulk_convert` 里的任务逐个交给插件；已经放行过就不必再弹框。
    ///
    /// 队列放在 `App` 上而不是闭包里：授权弹窗是**跨帧**的（用户可能盯着
    /// 那句话看几秒），局部变量活不到那时候。
    fn pump_bulk_convert(&mut self) {
        let Some(mut ids) = self.bulk_convert.take() else {
            return;
        };
        if ids.is_empty() {
            return;
        }
        let first = ids.remove(0);
        if self.needs_grant(HLS_PLUGIN) {
            // 还没放行：只派第一条（它会弹一次框），剩下的存回去，
            // 等 `show_grant_modal` 里的回调再接着走。
            self.bulk_convert = Some(ids);
            self.run_task_action(HLS_PLUGIN, HLS_ACTION, first);
            return;
        }
        // 已放行（信任模式，或用户刚点过「允许」）：整批直接跑，
        // 不再为每条重新问一遍 `needs_grant`。
        self.do_run_task_action(HLS_PLUGIN, HLS_ACTION, first);
        for id in &ids {
            self.do_run_task_action(HLS_PLUGIN, HLS_ACTION, *id);
        }
        self.set_status(
            format!("已把 {} 条 HLS 任务交给媒体转换插件", ids.len() + 1),
            false,
        );
    }

    /// 新建下载：**每个下载一个独立小窗**（原生窗口、置顶、可拖动）。
    ///
    /// 用户 m27046：「每次弹窗都是一个新建下载（不是固定一个窗口，是可拖动的
    /// 多个窗口，就如同 idm）」。所以这里不再用主窗口里的 `egui::Modal`：
    ///
    /// - Modal 画在主窗口的绘制层里，主窗口在后台时它也在后台 —— 用户点了下载
    ///   却看不见任何东西，只能靠托盘图标闪一下（m27046 报的就是这个）。
    /// - 每个小窗走 `show_viewport_immediate` 开一个真 OS 窗口，带标题栏、能拖、
    ///   能被任务栏单独切换，并且 `with_always_on_top` 压住浏览器。
    ///
    /// 窗口内容本身在 `addwin::draw` 里（不借 `self` 才能进闭包）。
    fn show_add_windows(&mut self, ctx: &egui::Context) {
        if self.add_wins.is_empty() {
            return;
        }

        // 🔴 主窗不可见时不能开子窗（用户 m45223：「在托盘的话会崩溃」）。
        //
        // 不可见（藏到托盘 / 最小化）时 eframe 走的是
        // `run_ui_and_paint(.., PassMode::Full)` 那条补救路径
        // （`run.rs:246-251`，在 `about_to_wait` 里），**没有 event loop
        // 上下文**。`show_viewport_immediate` 于是进到
        // `render_immediate_viewport` 里、`viewport.window` 还是 `None`
        // 就提前 return，我们那个 `draw` 回调一次都不执行，接着
        // `egui::Context` 在 `context.rs:4714` 断言
        // 「the user callback was never called」→ panic →
        // release 的 `panic = "abort"` 让整个进程消失。
        //
        // 处理办法：先把主窗叫回来，**这一帧不建子窗**，下一帧再照常画。
        // 用户看到的只是"程序自己冒出来、紧接着弹出下载窗"，比崩掉好得多。
        if self.main_hidden || platform::main_window_minimized() {
            self.main_hidden = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            // 和托盘那条路一样：winit 的 `set_minimized` 有时认为状态没变化
            // 就不发 `ShowWindow`，得直接对 HWND 补一刀。
            platform::schedule_force_show();
            logfile::log("[add] 主窗口不可见，先还原再开新建下载窗");
            // 别用 `request_repaint()`：主窗最小化时它会变成满速空转。
            ctx.request_repaint_after(std::time::Duration::from_millis(16));
            return;
        }

        let gui = self.gui.clone();
        let mut started: Vec<u64> = Vec::new();
        let mut closed: Vec<u64> = Vec::new();
        let mut open_market = false;
        let mut allowed: Vec<u64> = Vec::new();
        let mut denied: Vec<u64> = Vec::new();

        for w in self.add_wins.iter_mut() {
            let vid = egui::ViewportId::from_hash_of(("adl_add_win", w.id));
            // 手动新建时把默认下载目录真实填进去，而不是只留一句占位提示：
            // 用户能看到会存到哪，也能直接改。只在首次激活时补，之后用户主动
            // 清空仍保留为空（提交时引擎照样回退默认目录）。
            if !w.activated && w.dir.trim().is_empty() {
                let default_dir = gui
                    .cfg
                    .lock()
                    .map(|c| c.dir.replace('\\', "/"))
                    .unwrap_or_default();
                if !default_dir.trim().is_empty() {
                    w.dir = default_dir;
                }
            }
            let mut vb = egui::ViewportBuilder::default()
                .with_title(w.title())
                // 固定大小的卡片（用户 m27685）：不可拉伸，高度只在
                // 「高级选项」展开/收起时由 `addwin::draw` 发命令切换两档。
                .with_inner_size([addwin::WIN_W, addwin::COLLAPSED_H])
                .with_min_inner_size([addwin::WIN_W, addwin::COLLAPSED_H])
                .with_max_inner_size([addwin::WIN_W, addwin::MAX_H])
                .with_resizable(false)
                // 不要 Windows 那套标题栏 —— 自己画一个带关闭按钮的标题条
                // （用户 m27685：「不用这个 win 自带的标题那些，我们就留一个
                //   自己的关闭按钮在右上角」）。无边框之后拖动靠
                // `ViewportCommand::StartDrag` 自己在标题条上补。
                .with_decorations(false)
                // 不再 always-on-top（用户 m28163：「这个新建弹窗一直是置顶的有点
                // 难受，可以不用让他一直置顶」）。原来用置顶是为了解决"被浏览器压
                // 在后面看不见"（m27046），现在改成**只在出现的那一刻抢一次焦点**
                // 就够：`with_active(true)` 会把它提到前台并聚焦，之后用户切到浏览器
                // 它就老老实实待着，不会一直压在最上面。
                .with_icon(crate::make_window_icon());
            if !w.activated {
                // 第一次出现时激活 + 摆到屏幕中间，之后不再抢焦点
                // （用户可能正在浏览器里点第二、第三个下载）。
                vb = vb.with_active(true)
                    // 用户 m28371：「第一次弹出来的的时候置顶（就是点下载的时候），
                    // 后面可以不用强制置顶」。`with_active` 只够"想"抢前台，Windows
                    // 有前台锁，窗口刚建出来还没 visible 时 winit 的
                    // `focus_window()` 会落空（就是 M28371 说的"有时候不置顶"）。
                    // 所以用**窗口层置顶**把开头这几百毫秒压住，到点再降回 Normal。
                    .with_window_level(egui::WindowLevel::AlwaysOnTop);
                if let Some(pos) = centered_pos(ctx, addwin::WIN_W, addwin::COLLAPSED_H, w.id) {
                    vb = vb.with_position(pos);
                }
                w.activated = true;
                // 首帧就把档位记成"收起"，避免第一帧又发一次尺寸命令。
                w.size_for = 0.0;
                w.focus_until = Some(Instant::now() + TOP_HOLD);
                w.demoted = false;
            } else if w.reactivated {
                // 同一个地址又来了一次（用户以为没反应又点了一遍）：
                // 把这个已经开着的窗提到前面，别让它压在浏览器后面。
                vb = vb.with_active(true);
                w.reactivated = false;
                w.focus_until = Some(Instant::now() + TOP_HOLD);
                w.demoted = false;
                // 🔴 `ViewportBuilder::with_window_level` 只在**创建**窗口时生效，
                // 已经存在的 viewport 改档位必须发命令，否则这条"重复点同一下载"
                // 的路径永远压不上去（实测 topmost 一直是 0）。
                ctx.send_viewport_cmd_to(
                    vid,
                    egui::ViewportCommand::WindowLevel(egui::WindowLevel::AlwaysOnTop),
                );
            }

            let mut act: Option<addwin::WinAction> = None;
            let mut want_close = false;
            ctx.show_viewport_immediate(vid, vb, |ui, _class| {
                // `_class` 是 `ViewportClass::Immediate`（真窗口）；
                // 如果哪天跑在 `embed_viewports` 的环境里（例如某些 Linux
                // 后端），拿到的是 `EmbeddedWindow`，内容仍会画出来，只是
                // 变成主窗口里的一个浮动块 —— 功能不丢，所以不用分支处理。
                ui.set_width(ui.available_width());
                ui.add_space(6.0);
                act = addwin::draw(ui, w, &gui, ctx);
                if ui.ctx().input(|i| i.viewport().close_requested()) {
                    want_close = true;
                }
            });

            // 置顶只保留开头这一小段（用户 m28371：第一次弹出时置顶，之后不用
            // 强制）。到点就发一条 `WindowLevel::Normal` 降回去，只发一次；
            // 没到点则约好下次重绘的时刻，否则空闲时这个循环不会再跑。
            if let Some(until) = w.focus_until {
                let now = Instant::now();
                if now >= until {
                    w.focus_until = None;
                    if !w.demoted {
                        w.demoted = true;
                        ctx.send_viewport_cmd_to(
                            vid,
                            egui::ViewportCommand::WindowLevel(egui::WindowLevel::Normal),
                        );
                    }
                } else {
                    // 窗口层置顶只保证"压在上面"，键盘焦点还得单独要一次 ——
                    // 用户接着就能直接在地址框里改字，或者按回车开跑。
                    ctx.send_viewport_cmd_to(vid, egui::ViewportCommand::Focus);
                    ctx.request_repaint_after(until - now);
                }
            }

            if want_close {
                closed.push(w.id);
                continue;
            }
            match act {
                Some(addwin::WinAction::Start) => started.push(w.id),
                Some(addwin::WinAction::Cancel) => closed.push(w.id),
                // 窗口**不**关：用户可能只是想去看看市场、装完回来接着下。
                // 跳页本身在主循环里做（这里拿不到 `&mut self`）。
                Some(addwin::WinAction::OpenMarket) => open_market = true,
                Some(addwin::WinAction::Allow) => allowed.push(w.id),
                Some(addwin::WinAction::Deny) => denied.push(w.id),
                None => {}
            }
        }

        // 窗里的放行卡片：允许 / 不允许。
        //
        // 这两条以前走主窗口的模态框（`GrantThen::Resolve`），结果是两扇窗
        // 轮流抢置顶来回闪（用户 m49516）。现在卡片就在本窗里，动作也在这里
        // 就地结清，不再往主窗口搬。
        for id in allowed {
            let (plugin, key, spec, ua) = match self
                .add_wins
                .iter_mut()
                .find(|w| w.id == id)
                .and_then(|w| w.grant.take())
            {
                Some(g) => (g.plugin, g.key, g.spec, g.ua),
                None => continue,
            };
            if let Some(w) = self.add_wins.iter_mut().find(|w| w.id == id) {
                w.resolving = true;
                w.referer = spec
                    .get("referer")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
            }
            self.grant_plugin(&plugin);
            // 放行之后立刻重跑解析。`spawn_fill` 自己会再查一次闸，
            // 这时 `is_granted` 已经是 true，于是直接进解析线程。
            resolve::spawn_fill(self.gui.clone(), key, spec, ua);
            ctx.request_repaint();
        }
        for id in denied {
            let (key, spec, ua) = match self
                .add_wins
                .iter_mut()
                .find(|w| w.id == id)
                .and_then(|w| w.grant.take())
            {
                Some(g) => (g.key, g.spec, g.ua),
                None => continue,
            };
            if let Some(w) = self.add_wins.iter_mut().find(|w| w.id == id) {
                w.resolving = false;
            }
            let referer = spec
                .get("referer")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            // 占位窗还挂在屏幕上，得给它一句交代，否则永远停在"正在解析"。
            resolve::refuse(&self.gui, &key, &ua, &referer);
            ctx.request_repaint();
        }

        for id in started {
            self.do_add_win(id);
        }
        if open_market {
            self.switch_tab(Tab::Plugins);
            self.plugins_tab = PluginsTab::Market;
            // 🔴 不能只把 tab 拨过去就完事：市场页的自动拉取挂在
            // 「用户点了分段控件、且和上一次不同」那一刻（`plugins.rs` 的
            // `enter_market`）。这里直接改字段，那一帧 `self.plugins_tab`
            // 已经是 Market，判定等于"没有切换"→ 清单永远不拉，用户看到
            // 的是一片「还没有清单」。所以拉取要在这里显式发起。
            //
            // 已经有清单（用户之前逛过）就不重拉，省一次 GitHub 请求。
            if self.market_rx.is_none() && self.market_entries.is_empty() {
                self.market_note = None;
                self.market_rx = Some(market::start_fetch(&self.gui, self.market_url.clone()));
            }
            ctx.request_repaint();
        }
        if !closed.is_empty() {
            // 关掉的窗如果有 key，留一个记号：它的"地址包"可能还在路上。
            for w in self.add_wins.iter().filter(|w| closed.contains(&w.id)) {
                if !w.key.trim().is_empty() {
                    self.add_cancelled
                        .insert(w.key.trim().to_string(), Instant::now());
                }
            }
            self.add_cancelled
                .retain(|_, t| t.elapsed() < CANCEL_TTL);
            self.add_wins.retain(|w| !closed.contains(&w.id));
            ctx.request_repaint();
        }
    }

    /// 首次点关闭时问一次"退出还是最小化到托盘"。
    ///
    /// 用户明确要求：必须能记住选择，否则每次都弹窗会很烦。
    /// 勾了"记住"就写进 config.toml；不勾则只对本次生效。
    fn show_close_modal(&mut self, ctx: &egui::Context) {
        let mut choice: Option<&str> = None;
        let mut cancel = false;

        let a = self.fade.alpha(FADE_SECS);
        let resp = egui::Modal::new(egui::Id::unique("adl_close_modal"))
            .frame(fade_frame(ctx, a))
            .backdrop_color(fade_color(egui::Color32::from_black_alpha(100), a))
            .show(ctx, |ui| {
            ui.set_opacity(a);
            ui.set_width(400.0);
            adl_ui::widgets::section_title(ui, "关闭窗口时怎么做？");
            ui.add_space(10.0);
            adl_ui::widgets::hint(
                ui,
                "你现在还有没下完的任务。选「最小化到托盘」下载会继续跑；\
                 选「退出程序」会先保存进度再退出，下次可以接着下。",
            );
            ui.add_space(12.0);

            // 勾选框在上、按钮在下 —— 和 Windows 自己的确认框一致。
            // 原来按钮在上、勾选框在下，读起来像"先做决定再看到选项"。
            if let Some(ask) = self.close_ask.as_mut() {
                adl_ui::widgets::checkbox(ui, &mut ask.remember, "记住我的选择（以后不再询问）");
            }
            ui.add_space(14.0);

            ui.horizontal(|ui| {
                if ui.button("最小化到托盘").clicked() {
                    choice = Some("tray");
                }
                if ui.button("退出程序").clicked() {
                    choice = Some("close");
                }
                if ui.button("取消").clicked() {
                    cancel = true;
                }
            });
        });

        if resp.should_close() {
            cancel = true;
        }
        if cancel {
            self.close_ask = None;
            return;
        }
        if let Some(action) = choice {
            let remember = self.close_ask.as_ref().map(|a| a.remember).unwrap_or(false);
            if remember {
                self.remember_close_action(action);
            } else {
                self.close_ask = None;
            }
            // 不管勾没勾"记住"，选完之后都要**立刻把这一步做完**。
            //
            // 这里的坑：`ui()` 开头那段关闭拦截看到 `close_requested()` 时，
            // 只要 `closing` 还是 false 就会再弹一次框（并且 CancelClose）。
            // 原来"退出程序"只是发了个 Close 就把弹窗关了，于是
            // 关窗 → 又弹一次 → 再点一次才能真退。用户说的"要点两遍"
            // 就是这个；勾了"记住"的路径更糟 —— 只写了配置，连 Close 都没发。
            if action == "tray" {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.main_hidden = true;
                hide_main_window(ctx);
            } else {
                self.closing = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
    }

    /// 上次没正常退出 → 问一句"要不要就这么用安全启动"。
    ///
    /// 用户 m42187：「如果用户选使用 glow 启动（小内存，正常启动）我们就重新
    /// 使用 glow 启动，如果选安全启动那就使用 wgpu 启动（大内存但是安全不卡）」。
    ///
    /// 三个出口：
    /// - 「用正常模式启动」：配置写回 glow 并重启。用户可能只是自己把进程
    ///   杀了（任务管理器、关机），未必真崩过 —— 这条路必须留着。
    /// - 「继续安全启动」：配置写 `wgpu`，重启进安全模式。之后就不再问了
    ///   （已经在 wgpu 上还崩的话，`main` 里不会判成 recovered）。
    /// - 右上角叉 / Esc：等同"继续安全启动"，但不改配置 —— 本次已经跑在
    ///   wgpu 上了，下次启动重新按配置（glow）来，等于"这次先这么用着"。
    fn show_safe_boot_modal(&mut self, ctx: &egui::Context) {
        let mut pick: Option<&str> = None;
        let a = self.fade.alpha(FADE_SECS);
        let resp = egui::Modal::new(egui::Id::unique("adl_safe_boot"))
            .frame(fade_frame(ctx, a))
            .backdrop_color(fade_color(egui::Color32::from_black_alpha(100), a))
            .show(ctx, |ui| {
                ui.set_opacity(a);
                ui.set_width(430.0);
                adl_ui::widgets::section_title(ui, "上次没有正常退出");
                ui.add_space(10.0);
                adl_ui::widgets::hint(
                    ui,
                    "软件上一次可能是卡住或崩溃了。这次已经用「安全启动」起来 —— \
                     它换了一套渲染方式，内存多占两百多兆，但不会因为显卡驱动崩掉。",
                );
                ui.add_space(8.0);
                adl_ui::widgets::hint(
                    ui,
                    "正常模式下内存只要七十多兆。要是刚才只是你自己关掉了进程，\
                     那就回正常模式；真卡死过，就留着安全启动。",
                );
                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    if ui.button("用正常模式启动（省内存）").clicked() {
                        pick = Some("glow");
                    }
                    if ui.button("继续安全启动").clicked() {
                        pick = Some("wgpu");
                    }
                });
            });

        let dismissed = resp.should_close();
        match pick {
            Some("glow") => {
                self.safe_boot_ask = false;
                self.s_renderer_safe = false;
                // 直接写配置，不走设置页那套草稿：用户点的是"现在就换回来"。
                //
                // 🔴 这里必须写 `"glow"` 而不是 `""`：空串的语义是"跟着平台
                // 默认走"，而 macOS 的默认是 wgpu —— 写空串等于用户点了"用
                // 正常模式"却仍然停在安全启动，重启一次白等。
                let args = json!({ "renderer": "glow" });
                match set_settings(&self.gui, &args) {
                    Ok(_) => {
                        self.restart_pending = true;
                        ctx.request_repaint();
                    }
                    Err(e) => self.set_status(e, true),
                }
            }
            Some("wgpu") => {
                self.safe_boot_ask = false;
                self.s_renderer_safe = true;
                let args = json!({ "renderer": "wgpu" });
                match set_settings(&self.gui, &args) {
                    Ok(_) => {
                        self.restart_pending = true;
                        ctx.request_repaint();
                    }
                    Err(e) => self.set_status(e, true),
                }
            }
            _ if dismissed => {
                // 叉掉 = "这次先这么用着"，不动配置。
                self.safe_boot_ask = false;
            }
            _ => {}
        }
    }

    /// 主页：四个统计卡片 + 下载热力图（周 / 月 / 年）。
    /// 数据源是 `history.json` 的 `started_unix`，所以只统计"走完整个流程"
    /// 的任务（包括失败的）—— 中断后没记账的不在内，这与任务列表口径一致。
    fn page_home(&mut self, ui: &mut egui::Ui) {
        ui.add_space(2.0);
        // 统计卡只要三个计数，没必要把每条任务的字符串与活跃 runs 拷一遍。
        let (total, done, failed) = task_counts(&self.gui);
        // 累计下载看**历史台账**，不看当前任务表。
        //
        // 原来是从 `tasks` 里筛 completed 求和，用户一删任务那个数字就掉下来
        // —— 这跟"累计"两个字自相矛盾（m34668）。历史文件是长期档案，
        // 任务表只是"现在手上有什么"。
        let hist = self.history_cached();
        let bytes: u64 = hist
            .tasks
            .iter()
            .filter(|t| t.status == "completed")
            .map(|t| t.total)
            .sum();
        let hist_count = hist.tasks.len();

        // 四张统计卡：宽度必须"刚好填满一行"。
        //
        // 之前写成 `(avail - gap*3)/4` 然后又每张后面 `add_space(gap)`，
        // 于是 4 张卡吃了 4 份间距而不是 3 份，最右那张被裁掉半个。
        // 这里改成把间距交给 `item_spacing`：horizontal 只会在**元素之间**
        // 插间距，n 个元素天然只有 n-1 个间隙。
        let gap = 10.0;
        let n = 4usize;
        let avail = ui.available_width();
        let w = ((avail - gap * (n as f32 - 1.0)) / n as f32 - 1.0).max(80.0);
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            for (val, label, tone) in [
                (format!("{total}"), "任务总数", ink()),
                (format!("{done}"), "已完成", teal()),
                (
                    format!("{failed}"),
                    "失败",
                    egui::Color32::from_rgb(0xB0, 0x30, 0x30),
                ),
                (format_bytes(bytes), "累计下载", ink()),
            ] {
                adl_ui::widgets::cell(ui, w, |ui| {
                    adl_ui::widgets::stat_card(ui, &val, label, tone);
                });
            }
        });
        // 累计下载那张卡下面给一个入口（m34668）：数字是历史台账求和，
        // 点进去就该能看到这笔账的每一行。
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            let (r, _) = ui.allocate_exact_size(egui::vec2(112.0, 24.0), egui::Sense::hover());
            if adl_ui::widgets::small_button(ui, r, "查看下载历史", false) {
                self.switch_tab(Tab::History);
            }
            ui.add_space(8.0);
            adl_ui::widgets::hint(
                ui,
                &format!("共 {hist_count} 条历史记录，删掉任务列表也不会少。"),
            );
        });

        ui.add_space(16.0);
        adl_ui::widgets::card(ui, |ui| {
            ui.horizontal(|ui| {
                adl_ui::widgets::section_title(ui, "下载热力图");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let items = [
                        (Range::Year, "年"),
                        (Range::Month, "月"),
                        (Range::Week, "周"),
                    ];
                    if let Some(r) = adl_ui::widgets::segmented(ui, "home_range", self.home_range, &items) {
                        self.home_range = r;
                    }
                });
            });
            ui.add_space(10.0);

            // 历史里每个任务落在"哪一天"：按范围铺格子
            let now = adl_app::history::now_unix();
            let day = 86_400u64;
            let cols = match self.home_range {
                Range::Week => 7,
                Range::Month => 7,
                Range::Year => 53,
            };
            let rows = match self.home_range {
                Range::Week => 1,
                Range::Month => 5,
                Range::Year => 7,
            };
            let start_days_ago = (cols * rows) as u64 - 1;
            // 先按网格顺序铺满 0，再用历史里的 started_unix 累加计数
            let mut counts = vec![0u32; cols * rows];
            for t in &hist.tasks {
                if t.started_unix == 0 {
                    continue;
                }
                let ago_days = now.saturating_sub(t.started_unix) / day;
                if ago_days > start_days_ago {
                    continue;
                }
                let idx = (start_days_ago - ago_days) as usize; // 0 = 最早
                // 年视图：一列一周、一行一天；周/月视图：一行一周、一格一天
                let i = if matches!(self.home_range, Range::Year) {
                    (idx / 7) * rows + (idx % 7)
                } else {
                    idx
                };
                if i < counts.len() {
                    counts[i] += 1;
                }
            }
            let cells: Vec<(usize, usize, u8)> = counts
                .iter()
                .enumerate()
                .map(|(i, &n)| {
                    let level = match n {
                        0 => 0,
                        1 => 1,
                        2..=3 => 2,
                        4..=7 => 3,
                        _ => 4,
                    };
                    if matches!(self.home_range, Range::Year) {
                        (i / rows, i % rows, level)
                    } else {
                        (i % cols, i / cols, level)
                    }
                })
                .collect();
            adl_ui::widgets::heatmap(ui, &cells, cols, rows);

            ui.add_space(8.0);
            let label = match self.home_range {
                Range::Week => "最近 7 天",
                Range::Month => "最近 5 周",
                Range::Year => "最近 1 年",
            };
            adl_ui::widgets::hint(
                ui,
                &format!("{label}每天启动的下载数量，颜色越深越多（数据来自下载历史）。"),
            );
        });
    }

    /// 下载历史：`history.json` 的完整台账。
    ///
    /// 和任务列表的分工：任务列表是"现在手上有什么"，会被自动清理、也会被
    /// 用户手动删；这里是"这辈子下过什么"，只增不改（用户 m34668：
    /// 任务列表删了，这里还能看到每个任务下载的消耗）。
    fn page_history(&mut self, ui: &mut egui::Ui) {
        ui.add_space(2.0);
        let hist = self.history_cached();
        // 最近优先（`recent` 已按 id 降序排过）。
        let all: Vec<adl_app::history::TaskRecord> =
            hist.recent(usize::MAX).into_iter().cloned().collect();
        let total = all.len();
        let ok = all.iter().filter(|r| r.status == "completed").count();
        let bytes: u64 = all
            .iter()
            .filter(|r| r.status == "completed")
            .map(|r| r.total)
            .sum();

        // ── 分类 + 搜索（用户 m35334）─────────────────────────
        //
        // 先过滤再统计下面的行数：顶栏那个"共 N 条"说的是**全部**历史，
        // 表格里的行数说的是"筛完剩几条"，两者含义不同，所以下面另给一个
        // "筛出 X 条"。混在一起会让人以为历史被删了。
        let needle = self.hist_search.trim().to_lowercase();
        let rows: Vec<adl_app::history::TaskRecord> = all
            .iter()
            .filter(|r| match self.hist_filter.as_str() {
                "completed" => r.status == "completed",
                "failed" => r.status == "failed",
                // 历史里除了 completed / failed 就只有取消，用排除法而不
                // 是 `== "cancelled"`：早期版本可能写过别的字符串。
                "cancelled" => r.status != "completed" && r.status != "failed",
                _ => true,
            })
            .filter(|r| {
                if needle.is_empty() {
                    return true;
                }
                r.url.to_lowercase().contains(&needle)
                    || r.path.to_lowercase().contains(&needle)
            })
            .cloned()
            .collect();
        let shown = rows.len();

        let mut back = false;
        let mut clear = false;
        adl_ui::widgets::card(ui, |ui| {
            ui.horizontal(|ui| {
                let (r, _) = ui.allocate_exact_size(egui::vec2(72.0, 24.0), egui::Sense::hover());
                if adl_ui::widgets::small_button(ui, r, "‹ 主页", false) {
                    back = true;
                }
                ui.add_space(10.0);
                ui.label(
                    egui::RichText::new(format!(
                        "共 {total} 条 · 成功 {ok} 条 · 累计 {}",
                        format_bytes(bytes)
                    ))
                    .size(13.0)
                    .color(ink()),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(total > 0, egui::Button::new("清空历史"))
                        .clicked()
                    {
                        clear = true;
                    }
                });
            });
            ui.add_space(4.0);
            adl_ui::widgets::hint(
                ui,
                "每个走完流程的下载都在这里留一条（暂停后继续的不重复记）。\
                 任务列表被自动清理或手动删除之后，这里仍然保留。",
            );
        });
        if back {
            self.switch_tab(Tab::Home);
        }
        if clear {
            let mut h = adl_app::history::History::load();
            h.tasks.clear();
            h.save();
            self.history_cache = None;
            self.history_cache_stamp = None;
            self.notify(
                notice::Level::Info,
                "已清空下载历史",
                "热力图和累计下载会一起归零。",
            );

            return;
        }

        if total == 0 {
            ui.add_space(10.0);
            adl_ui::widgets::empty_state(
                ui,
                "还没有历史记录。下载完一个文件之后，这里会出现它用了多久、多大。",
            );
            return;
        }

        ui.add_space(10.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            ui.add(
                egui::TextEdit::singleline(&mut self.hist_search)
                    .hint_text("搜索文件名 / 地址")
                    .desired_width(220.0),
            );
            egui::ComboBox::from_id_salt("adl_hist_filter")
                .width(96.0)
                .selected_text(match self.hist_filter.as_str() {
                    "completed" => "已完成",
                    "failed" => "失败",
                    "cancelled" => "已取消",
                    _ => "全部",
                })
                .show_ui(ui, |ui| {
                    for (v, label) in [
                        ("all", "全部"),
                        ("completed", "已完成"),
                        ("failed", "失败"),
                        ("cancelled", "已取消"),
                    ] {
                        if ui.selectable_label(self.hist_filter == v, label).clicked() {
                            self.hist_filter = v.to_string();
                        }
                    }
                });
            // 筛了才显示"筛出几条"：没筛的时候这个数字和上面的"共 N 条"
            // 永远一样，多写一个只是噪音。
            if shown != total {
                ui.label(
                    egui::RichText::new(format!("筛出 {shown} 条"))
                        .small()
                        .color(muted()),
                );
            }
        });

        if shown == 0 {
            ui.add_space(10.0);
            adl_ui::widgets::empty_state(ui, "没有符合条件的记录。换个词或者把分类切回「全部」。");
            return;
        }

        ui.add_space(10.0);
        // 列宽：状态 / 文件 / 大小 / 用时 / 时间。
        let cols = [
            adl_ui::table::Column::new("状态", 72.0),
            adl_ui::table::Column::remainder("文件"),
            adl_ui::table::Column::new("大小", 90.0),
            adl_ui::table::Column::new("用时", 82.0),
            adl_ui::table::Column::new("时间", 110.0),
        ];
        let mut open_dir: Option<String> = None;
        let mut copy_url: Option<String> = None;
        adl_ui::table::virtual_table(ui, &cols, rows.len(), |ui, i, w| {
            let r = &rows[i];
            let (txt, color) = if r.status == "completed" {
                ("已完成", teal())
            } else if r.status == "failed" {
                ("失败", egui::Color32::from_rgb(0xB0, 0x30, 0x30))
            } else {
                ("已取消", muted())
            };
            adl_ui::widgets::cell(ui, w[0], |ui| {
                ui.label(egui::RichText::new(txt).size(12.0).color(color));
            });
            // 文件名整格可点：点开就是文件所在目录（历史记录里没有活的
            // 任务 id，进不了详情页，所以这是最自然的落点）。
            let name = if r.path.is_empty() {
                display_name_of_url(&r.url)
            } else {
                std::path::Path::new(&r.path)
                    .file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_else(|| r.path.clone())
            };
            let full = if r.path.is_empty() { r.url.clone() } else { r.path.clone() };
            adl_ui::widgets::cell(ui, w[1], |ui| {
                let resp = adl_ui::table::truncated_link(ui, &name, &full);
                if resp.clicked() {
                    if !r.path.is_empty() {
                        open_dir = Some(r.path.clone());
                    } else {
                        copy_url = Some(r.url.clone());
                    }
                }
            });
            adl_ui::widgets::cell(ui, w[2], |ui| {
                ui.label(
                    egui::RichText::new(if r.total == 0 {
                        "—".to_string()
                    } else {
                        format_bytes(r.total)
                    })
                    .size(12.0)
                    .color(muted()),
                );
            });
            adl_ui::widgets::cell(ui, w[3], |ui| {
                ui.label(
                    egui::RichText::new(format_elapsed(r.elapsed_ms))
                        .size(12.0)
                        .color(muted()),
                );
            });
            adl_ui::widgets::cell(ui, w[4], |ui| {
                ui.label(
                    egui::RichText::new(adl_app::history::format_ago(r.started_unix))
                        .size(12.0)
                        .color(muted()),
                );
            });
        });
        if let Some(p) = open_dir {
            if let Some(dir) = std::path::Path::new(&p).parent() {
                // 打开失败（目录被删了）不必打扰用户：这条记录本来就只是
                // "以前下过"，文件没了很正常。
                let _ = crate::platform::open_path(dir);
            }
        }
        if let Some(u) = copy_url {
            ui.ctx().copy_text(u);
            self.set_status("这条记录已经没有本地文件了，已把下载地址复制到剪贴板", false);
        }
    }

    fn page_settings(&mut self, ui: &mut egui::Ui) {
        // 标题已在顶栏显示
        ui.add_space(2.0);

        // 草稿模式下每张卡都要回答两个问题："这项改了吗"、"原来是什么"。
        // 这里一次性把已保存的值抄出来，下面各卡直接比、直接显示原值。
        let (
            was_conn,
            was_limit,
            was_limit_unit,
            was_dir,
            was_proxy,
            was_ua,
            was_mode,
            was_max_tasks,
            was_check_update,
            was_close,
            was_show_on_boot,
            was_delete_files,
            was_ui_zoom,
            was_update_api,
            was_mirrors,
            was_market_url,
            was_renderer,
        ) = {
            let cfg = self.gui.cfg.lock().unwrap();
            (
                cfg.connections as u64,
                cfg.limit,
                if cfg.limit_unit.trim().is_empty() {
                    "auto".to_string()
                } else {
                    cfg.limit_unit.clone()
                },
                cfg.dir.clone(),
                cfg.proxy.clone(),
                cfg.user_agent.clone(),
                if cfg.mode_trusted() {
                    "trusted".to_string()
                } else {
                    "safe".to_string()
                },
                cfg.max_concurrent_tasks as u64,
                cfg.check_update,
                if cfg.close_action.trim().is_empty() {
                    "tray".to_string()
                } else {
                    cfg.close_action.clone()
                },
                cfg.show_on_auto_start,
                cfg.delete_files_choice,
                cfg.ui_zoom,
                cfg.update_api.clone(),
                cfg.mirror_prefixes.join("\n"),
                cfg.market_url.clone(),
                // 原值取"实际会用哪个"而不是配置里那个字符串：配置是 "" 时
                // 实际是 glow，草稿显示正常模式，两者不该判成"已更改"。
                cfg.renderer_choice().to_string(),
            )
        };
        // 自启动的"原值"不取配置，取注册表实际状态（任务管理器关掉后
        // 配置里还是 true，拿配置比会永远显示"已更改"）。
        let was_auto_start = platform::auto_start_enabled();
        // 字符串项的原值只在真的改过时才传给 `Field::mark`（`None` = 没改，
        // 不画那一行黄字）。空串也算一个合法原值，所以不能拿"非空"当条件。
        let was_dir = (self.s_dir.trim() != was_dir.trim()).then_some(was_dir);
        let was_proxy = (self.s_proxy.trim() != was_proxy.trim()).then_some(was_proxy);
        let was_ua = (self.s_ua.trim() != was_ua.trim()).then_some(was_ua);
        // 换源那三个地址既要判"脏没脏"又要显示"原：…"，所以原值单独留一份
        // 纯字符串 —— 上面那种 `then_some` 的写法会把它变成 `Option`。
        let saved_update_api = was_update_api;
        let saved_market_url = was_market_url;
        let was_mirrors = (self
            .s_mirrors
            .lines()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            != was_mirrors
                .lines()
                .map(|l| l.trim())
                .filter(|l| !l.is_empty())
                .collect::<Vec<_>>())
        .then_some(was_mirrors);

        // ── 并发：只给档位，不给自由输入 ──
        // 用户要求"最大值 + 固定 1/2/4/8/16/32/64，本质还是自适应"：
        // 这里选的是**上限**，引擎会按服务器实际放行量自动收敛。
        //
        // 从 m19629 起，这一项也是草稿：改动只动 `self.s_conn`，点「保存设置」
        // 才写进配置。以前是"点一下立刻落盘"，用户想反悔只能自己记住原值再点回去。
        adl_ui::widgets::card(ui, |ui| {
            dirty_title(ui, "并发上限", self.s_conn != was_conn);
            ui.add_space(4.0);
            let opts: [(u64, &str); 7] = [
                (1, "1"),
                (2, "2"),
                (4, "4"),
                (8, "8"),
                (16, "16"),
                (32, "32"),
                (64, "64"),
            ];
            if let Some(v) = adl_ui::widgets::segmented(ui, "conn_limit", self.s_conn, &opts) {
                self.s_conn = v;
            }
            if self.s_conn != was_conn {
                adl_ui::widgets::hint_was(ui, &format!("原：{}", was_conn));
            }
            ui.add_space(6.0);
            adl_ui::widgets::hint(
                ui,
                "服务器通常不会给满（常见 16 只放 9）。引擎会按实际放行量自动收敛，\
                 稳定后偶尔试探 +1，被拒就退回并把试探间隔翻倍，避免触发反爬。",
            );
        });

        ui.add_space(12.0);

        // ── 限速：数值 + 单位选择（英文单位，中文读起来别扭）──
        adl_ui::widgets::card(ui, |ui| {
            let dirty = self.s_limit != was_limit || self.limit_unit != was_limit_unit;
            dirty_title(ui, "限速", dirty);
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                let unit_scale = unit_scale_of(&self.limit_unit);
                let mut shown = self.s_limit / unit_scale.max(1) as u64;
                let resp = ui.add(
                    egui::DragValue::new(&mut shown)
                        .speed(1.0)
                        .range(0..=10_000u64),
                );
                if resp.changed() {
                    self.s_limit = shown.saturating_mul(unit_scale.max(1) as u64);
                }
                let units: [(&str, &str); 5] = [
                    ("auto", "自动"),
                    ("B/s", "B/s"),
                    ("KB/s", "KB/s"),
                    ("MB/s", "MB/s"),
                    ("GB/s", "GB/s"),
                ];
                let mut cur = self.limit_unit.clone();
                if cur.is_empty() {
                    cur = "auto".to_string();
                }
                egui::ComboBox::from_id_salt("adl_limit_unit")
                    .width(96.0)
                    .selected_text(units.iter().find(|(v, _)| *v == cur).map(|(_, l)| *l).unwrap_or("自动"))
                    .show_ui(ui, |ui| {
                        for (v, l) in units {
                            if ui.selectable_value(&mut cur, v.to_string(), l).clicked() {
                                self.limit_unit = v.to_string();
                            }
                        }
                    });
                ui.label(
                    egui::RichText::new(if self.s_limit == 0 {
                        "不限速".to_string()
                    } else {
                        format_speed_unit(self.s_limit, &self.limit_unit)
                    })
                    .color(muted()),
                );
            });
            ui.add_space(6.0);
            if dirty {
                adl_ui::widgets::hint_was(
                    ui,
                    &format!(
                        "原：{}（{}）",
                        if was_limit == 0 {
                            "不限速".to_string()
                        } else {
                            format_speed_unit(was_limit, &was_limit_unit)
                        },
                        was_limit_unit
                    ),
                );
                ui.add_space(4.0);
            }
            adl_ui::widgets::hint(
                ui,
                "0 = 不限速。限速是全局上限，所有任务共享同一个令牌桶。",
            );
        });

        ui.add_space(12.0);

        // ── 同时下载的任务数（队列上限）──
        // 这是"同时跑几条任务"，和上面的"并发上限"（一条任务开几条连接）是两回事：
        // 前者决定带宽怎么分给不同文件，后者决定单个文件能不能吃满带宽。
        adl_ui::widgets::card(ui, |ui| {
            dirty_title(ui, "同时下载", self.s_max_tasks != was_max_tasks);
            ui.add_space(4.0);
            let opts: [(u64, &str); 7] = [
                (1, "1"),
                (2, "2"),
                (3, "3"),
                (5, "5"),
                (8, "8"),
                (12, "12"),
                (16, "16"),
            ];
            if let Some(v) = adl_ui::widgets::segmented(ui, "max_tasks", self.s_max_tasks, &opts) {
                self.s_max_tasks = v;
            }
            if self.s_max_tasks != was_max_tasks {
                adl_ui::widgets::hint_was(ui, &format!("原：{}", was_max_tasks));
            }
            ui.add_space(6.0);
            adl_ui::widgets::hint(
                ui,
                "超过这个数量的任务会排在队里等着，前面的下完自动补位。\
                 想先下某个文件，可以在任务列表里把它「继续」——它会被放回队首。",
            );
        });

        ui.add_space(12.0);

        // ── 其它：目录、代理与 UA ──
        // 两个后缀按钮：
        //  - `pick_dir` 弹系统目录选择框（手打 Windows 路径很容易漏反斜杠）
        //  - `fill_ua`   一键填入内置 Chrome 串，用户在这个基础上改，
        //                比"从 blank 开始自己拼一整串 UA"现实得多
        let mut fields = vec![
            adl_ui::Field::text("默认下载目录", &mut self.s_dir)
                .hint("留空 = 系统的「下载」文件夹")
                .action("选择…", "pick_dir")
                .mark(was_dir.as_deref()),
            adl_ui::Field::text("HTTP 代理", &mut self.s_proxy)
                .hint("http://127.0.0.1:7890（留空 = 直连）")
                .mark(was_proxy.as_deref()),
            adl_ui::Field::text("User-Agent", &mut self.s_ua)
                .hint("留空 = 内置的 Chrome 串（推荐）")
                .action("填入 Chrome", "fill_ua")
                .mark(was_ua.as_deref())
                .note(
                    "有些站点只认特定客户端，可以在这里填整串 UA；\
                     单次覆盖在「新建下载」里填",
                ),
        ];
        if let Some(hit) = adl_ui::form(ui, "其它", &mut fields) {
            match hit.as_str() {
                // 目录选择是模态的，会阻塞到用户选完 —— 必须丢线程里，
                // 否则整个界面（包括"取消"按钮）都没反应。
                "pick_dir" => {
                    self.pick_rx = Some(start_pick_folder());
                }
                "fill_ua" => {
                    self.s_ua = adl_core::http::DEFAULT_UA.to_string();
                }
                _ => {}
            }
        }

        ui.add_space(10.0);

        // ── 换源（用户 m41579）──
        // 「插件中心的换源没地方改」：市场索引地址早在 `Config` 里，但设置页
        // 一直没有输入框，插件页的「换源…」按钮只是跳到这里干瞪眼。顺手把
        // 另外两个同类的地址也放进来：自动更新接口、下载加速镜像。
        ui.add_space(12.0);
        let mirrors_dirty = was_mirrors.is_some();
        let rest_dirty = self.s_update_api.trim() != saved_update_api.trim()
            || self.s_market_url.trim() != saved_market_url.trim();
        adl_ui::widgets::card(ui, |ui| {
            dirty_title(ui, "换源", mirrors_dirty || rest_dirty);
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(116.0, 20.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        let label = "更新接口";
                        if self.s_update_api.trim() != saved_update_api.trim() {
                            ui.label(egui::RichText::new(label).strong().color(pal().accent));
                        } else {
                            ui.label(label);
                        }
                    },
                );
                ui.add(
                    egui::TextEdit::singleline(&mut self.s_update_api)
                        .hint_text("留空 = 内置的 api.github.com")
                        .desired_width((ui.available_width() - 8.0).max(200.0)),
                );
            });
            ui.add_space(2.0);
            adl_ui::widgets::hint(
                ui,
                "只填 API 端点（…/releases/latest）。填网页地址会被 GitHub 回 406。",
            );

            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(116.0, 20.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        let label = "市场索引";
                        if self.s_market_url.trim() != saved_market_url.trim() {
                            ui.label(egui::RichText::new(label).strong().color(pal().accent));
                        } else {
                            ui.label(label);
                        }
                    },
                );
                ui.add(
                    egui::TextEdit::singleline(&mut self.s_market_url)
                        .hint_text("留空 = 内置的 adl-extensions 官方源")
                        .desired_width((ui.available_width() - 8.0).max(200.0)),
                );
            });
            ui.add_space(2.0);
            adl_ui::widgets::hint(
                ui,
                "插件市场拉的是这里的 index.json。换镜像或自己的 fork 时改这一项。",
            );

            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(116.0, 20.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        let label = "加速镜像";
                        if mirrors_dirty {
                            ui.label(egui::RichText::new(label).strong().color(pal().accent));
                        } else {
                            ui.label(label);
                        }
                    },
                );
                // 一行一个，多行输入。
                ui.vertical(|ui| {
                    let w = (ui.available_width() - 8.0).max(200.0);
                    ui.add_sized(
                        [w, 62.0],
                        egui::TextEdit::multiline(&mut self.s_mirrors)
                            .hint_text("留空 = 内置的三个镜像")
                            .font(egui::TextStyle::Monospace),
                    );
                    if let Some(orig) = &was_mirrors {
                        let shown = if orig.trim().is_empty() {
                            "内置的三个".to_string()
                        } else {
                            orig.replace('\n', " · ")
                        };
                        adl_ui::widgets::hint_was(ui, &format!("原：{shown}"));
                    }
                });
            });
            ui.add_space(2.0);
            adl_ui::widgets::hint(
                ui,
                "一行一个，按顺序试，以 / 结尾。只对 github.com 的下载地址生效，\
                 而且只在能用哈希验证时才走（更新包比对官方摘要，插件包比对签过名的 sha256）。",
            );
            ui.add_space(6.0);
            if ui.button("填回内置镜像").clicked() {
                self.s_mirrors = update::MIRRORS
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect::<Vec<_>>()
                    .join("\n");
            }
        });

        ui.add_space(10.0);
        let mode_opts: [(&str, &str); 2] = [
            ("safe", "安全（只读观察 / 拦截）"),
            ("trusted", "信任（可改写请求 / 替换界面）"),
        ];
        // 先算好"改没改"，再借 `self.s_mode`：写成
        // `.mark((self.s_mode != was_mode).then_some(...))` 会和
        // 同一个表达式里的 `&mut self.s_mode` 冲突（E0502）。
        let mode_mark = (self.s_mode != was_mode).then_some(was_mode.as_str());
        let mut plug_fields = vec![
            adl_ui::Field::select("插件模式", &mut self.s_mode, &mode_opts)
                .mark(mode_mark)
                .note("信任模式下插件才能改写请求、注册按钮与替换内置页面"),
        ];
        adl_ui::form(ui, "插件", &mut plug_fields);
        // 插件目录不再可配（用户 m19629）：永远在 exe 同级的 plugins/ 下，
        // 这里只说清楚位置，不给输入框。
        if let Some(root) = plugins_root() {
            adl_ui::widgets::hint(ui, &format!("插件目录：{}", root.display()));
        }

        // ── 软件更新 ──
        // 只认 release 里挂的 .exe：没有 CI 的时候发布可能只带源码包，
        // 那种情况下退化成"打开下载页"，不做自动替换。
        ui.add_space(10.0);
        let mut check_now = false;
        let mut download_now = false;
        let mut apply_now = false;
        adl_ui::widgets::card(ui, |ui| {
            let dirty = self.s_check_update != was_check_update;
            dirty_title(ui, "软件更新", dirty);
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                let mut on = self.s_check_update;
                if adl_ui::widgets::checkbox(ui, &mut on, "启动时检查更新").changed() {
                    self.s_check_update = on;
                }
                if dirty {
                    adl_ui::widgets::badge(
                        ui,
                        &format!(
                            "原：{}",
                            if was_check_update { "开启" } else { "关闭" }
                        ),
                        pal().warn,
                    );
                }
                ui.add_space(6.0);
                let busy = self.update_rx.is_some();
                if ui
                    .add_enabled(!busy, egui::Button::new(if busy { "正在检查…" } else { "检查更新" }))
                    .clicked()
                {
                    check_now = true;
                }
            });
            adl_ui::widgets::hint(
                ui,
                &format!(
                    "当前版本 {}。只检查，不自动装 —— 换二进制要你点一下。",
                    update::CURRENT_VERSION
                ),
            );
            if let Some((msg, err)) = &self.update_note {
                ui.add_space(4.0);
                let color = if *err { pal().danger } else { pal().muted };
                ui.label(egui::RichText::new(msg).size(12.5).color(color));
            }
            // 发布名（release 的 `name`）：GitHub 上常写成「ADL 0.2.0」，
            // 比 tag 好读，直接拿来当标题行。
            if self
                .update_info
                .as_ref()
                .map(|i| update::is_newer(update::CURRENT_VERSION, &i.version))
                .unwrap_or(false)
            {
                if let Some(info) = &self.update_info {
                    if !info.title.trim().is_empty() {
                        ui.add_space(4.0);
                        ui.label(
                            egui::RichText::new(&info.title)
                                .size(13.0)
                                .strong()
                                .color(pal().ink),
                        );
                    }
                }
            }
            // 查到新版本：给出下载按钮；没挂 exe 就退化成打开发布页。
            let newer = self
                .update_info
                .as_ref()
                .map(|i| update::is_newer(update::CURRENT_VERSION, &i.version))
                .unwrap_or(false);
            if newer {
                if let Some(info) = &self.update_info {
                    ui.add_space(6.0);
                    if !info.notes.trim().is_empty() {
                        // 更新说明只显示前 12 行：GitHub 上的正文可能很长，
                        // 塞满设置页反而把按钮挤下去。
                        let short: String = info
                            .notes
                            .lines()
                            .take(12)
                            .collect::<Vec<_>>()
                            .join("\n");
                        ui.label(egui::RichText::new(short).size(12.0).color(pal().muted));
                        ui.add_space(4.0);
                    }
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 10.0;
                        // 有安装包就下安装包（用户 m44168）；没有才退回裸 exe。
                        // macOS 的整包 zip 也算"安装包"—— 对用户来说两者都是
                        // "下载一个东西然后重启装上去"，说法统一。
                        let is_setup = info.is_setup() || info.is_app_bundle();
                        if info.asset().is_some() {
                            let label = if self.update_downloading {
                                if self.update_verifying {
                                    "正在校验…"
                                } else {
                                    "正在下载…"
                                }
                            } else if self.update_staged.is_some() {
                                "已下载"
                            } else if is_setup {
                                "下载安装包"
                            } else {
                                "下载更新"
                            };
                            if ui
                                .add_enabled(
                                    !self.update_downloading && self.update_staged.is_none(),
                                    egui::Button::new(label),
                                )
                                .clicked()
                            {
                                download_now = true;
                            }
                            if self.update_staged.is_some()
                                && ui
                                    .button(if is_setup { "重启并安装" } else { "重启并替换" })
                                    .clicked()
                            {
                                apply_now = true;
                            }
                        } else {
                            // 两个 asset 都没挂：只能让用户自己去发布页拿包。
                            if ui.button("打开发布页").clicked() {
                                platform::open_in_browser(&info.page);
                            }
                        }
                    });
                    // 下载进度条。用户 m30744：「还有更新软件的下载进度和验证
                    // 那些的」—— 11 MB 走镜像十几秒，只写「正在下载…」用户
                    // 分不清是在动还是卡死了，所以要一条会走的条 + 字节数。
                    if self.update_downloading {
                        ui.add_space(6.0);
                        let frac = if self.update_total > 0 {
                            (self.update_got as f32 / self.update_total as f32).clamp(0.0, 1.0)
                        } else {
                            // 服务器没给 Content-Length（镜像偶尔这样），
                            // 画不出百分比就画一条不确定态的条 —— 至少它在动。
                            ((self.update_got / 262_144) as f32 * 0.07).fract()
                        };
                        ui.add(
                            egui::ProgressBar::new(if self.update_verifying { 1.0 } else { frac })
                                .desired_width(ui.available_width().min(360.0))
                                .desired_height(8.0)
                                .corner_radius(egui::CornerRadius::same(3))
                                .fill(if self.update_verifying {
                                    pal().warn
                                } else {
                                    pal().accent
                                }),
                        );
                        let detail = if self.update_verifying {
                            "字节已收齐，正在比对 GitHub 给的 sha256…".to_string()
                        } else if self.update_total > 0 {
                            format!(
                                "{} / {}（{}%）",
                                format_bytes(self.update_got),
                                format_bytes(self.update_total),
                                (frac * 100.0).round() as u32
                            )
                        } else {
                            format!("已下载 {}", format_bytes(self.update_got))
                        };
                        ui.add_space(2.0);
                        ui.label(
                            egui::RichText::new(detail)
                                .size(12.0)
                                .color(pal().muted),
                        );
                    }
                }
            }
        });
        if check_now {
            self.update_note = None;
            self.update_staged = None;
            self.update_rx = Some(update::start_check(&self.gui, String::new()));
        }
        if download_now {
            if let Some(info) = &self.update_info {
                // 优先装包：安装包才知道该放哪儿、该写哪些注册表
                // （用户 m44168）。没有安装包时才退回裸 exe。
                if let Some((_, url, size, sha)) = info.asset() {
                    self.update_downloading = true;
                    self.update_got = 0;
                    self.update_total = size;
                    self.update_verifying = false;
                    self.update_dl_rx = Some(update::start_download(
                        &self.gui,
                        url.to_string(),
                        size,
                        sha.map(|s| s.to_string()),
                    ));
                }
            }
        }
        if apply_now {
            if let Some(path) = self.update_staged.clone() {
                // 三条完全不同的路：
                //   · macOS 上下载的是整个 `.app` 的 zip → 整包替换；
                //   · Windows 上安装包交给 Inno Setup 静默安装（它知道目录、
                //     注册表、plugins\ 空目录）；
                //   · 其余才是裸 exe 的"改名再拷"原地替换（用户 m44168）。
                //
                // 🔴 判据的顺序不能反：macOS 的包名是 `ADL-0.3.6-macos-arm64.zip`，
                // 里面不含 "setup"，先按文件名判 is_setup 会把它送到
                // `swap_and_spawn` —— 那个函数把 zip 拷成 `adl-gui.exe`，
                // 程序就再也起不来了（用户 m52858）。
                //
                // 🔴 这里用 `#[cfg]` 而不是 `cfg!`：`install_app_bundle` 只在
                // macOS 上有定义，`cfg!` 是运行期常量、两边都要过类型检查，
                // Windows 上会报"找不到函数"。
                #[cfg(target_os = "macos")]
                let res = update::install_app_bundle(&path);
                #[cfg(not(target_os = "macos"))]
                let res = if path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_ascii_lowercase().contains("setup"))
                    .unwrap_or(false)
                {
                    update::run_setup(&path)
                } else {
                    update::swap_and_spawn(&path)
                };
                match res {
                    Ok(_) => {
                        // 安装包/新进程已经接管。这里必须走正常退出路径：
                        // 直接 `exit` 会跳过配置落盘，还可能和新进程抢单实例锁。
                        self.closing = true;
                        ui.ctx()
                            .send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                    Err(e) => self.set_status(e, true),
                }
            }
        }

        // ── 启动 ──
        // 用户 m22520：「记得加一个是否自启动的设置」。刻意做成设置项而不是
        // 安装器选项 —— 绿色版用户根本没机会看到安装界面。
        //
        // 真相在注册表：这个开关的当前状态每次都从 `HKCU\...\Run` 读，
        // 不信 config.toml。任务管理器「启动」页关掉自启时只删注册表项，
        // 只信配置的话界面会显示"开着"但实际不会自启。
        ui.add_space(10.0);
        adl_ui::widgets::card(ui, |ui| {
            let dirty = self.s_auto_start != was_auto_start
                || self.s_show_on_boot != was_show_on_boot;
            dirty_title(ui, "启动", dirty);
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                let mut on = self.s_auto_start;
                if adl_ui::widgets::checkbox(ui, &mut on, "开机自动启动").changed() {
                    self.s_auto_start = on;
                }
                if self.s_auto_start != was_auto_start {
                    adl_ui::widgets::badge(
                        ui,
                        &format!("原：{}", if was_auto_start { "开启" } else { "关闭" }),
                        pal().warn,
                    );
                }
            });
            // 第二项只在真的会自启时才有意义，关着就灰掉，省得用户以为
            // "勾了这个就能开机弹窗" —— 开机根本不跑，弹什么窗。
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                let mut show = self.s_show_on_boot;
                let resp = ui.add_enabled_ui(self.s_auto_start, |ui| {
                    adl_ui::widgets::checkbox(ui, &mut show, "启动后显示主界面")
                });
                if resp.inner.changed() {
                    self.s_show_on_boot = show;
                }
                if self.s_show_on_boot != was_show_on_boot {
                    adl_ui::widgets::badge(
                        ui,
                        &format!("原：{}", if was_show_on_boot { "显示" } else { "静默" }),
                        pal().warn,
                    );
                }
            });
            ui.add_space(4.0);
            adl_ui::widgets::hint(
                ui,
                if self.s_show_on_boot {
                    "开机那次会照常弹出主窗口。手动双击启动永远会开窗口，不受这里影响。"
                } else if cfg!(target_os = "macos") {
                    // macOS 的自启是 LaunchAgent，「系统设置 → 通用 → 登录项」
                    // 里能看见、也能在那儿关掉，不是任务管理器。
                    "开机那次只在菜单栏待着，不弹主窗口，接着下上次没下完的。\
                     手动双击启动永远会开窗口，不受这里影响。\
                     不想让它开机跑，也可以在「系统设置 → 通用 → 登录项」里关掉。"
                } else {
                    "开机那次缩到托盘后台跑，不弹主窗口，接着下上次没下完的。\
                     手动双击启动永远会开窗口，不受这里影响。\
                     不想让它开机跑，也可以在任务管理器的「启动」页关掉。"
                },
            );
            // 托盘状态：注册失败时用户只知道"没有图标"，不知道原因。
            // 这一行直接摊开说，免得再走"翻 startup.log"那一步。
            let tray_ok = self._tray.is_some() && !self.tray_status.contains("没注册上")
                && !self.tray_status.contains("创建失败");
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let color = if tray_ok { pal().muted } else { pal().danger };
                ui.label(
                    egui::RichText::new(format!("托盘图标：{}", self.tray_status))
                        .size(12.0)
                        .color(color),
                );
            });
        });

        // ── 删除任务时怎么处理本地文件 ──
        //
        // 用户 m24756：「删除文件这边没在设置选回是直接删除文件还是删除列表
        // 不删文件」。原来只有删除弹窗里的「记住我的选择」能写这个值，
        // 写进去之后设置页没有任何入口，等于一选定终身。
        ui.add_space(10.0);
        adl_ui::widgets::card(ui, |ui| {
            let dirty = self.s_delete_files != was_delete_files;
            dirty_title(ui, "删除任务时", dirty);
            ui.add_space(6.0);
            // 三态：None = 每次问。用 selectable_label 而不是 ComboBox，
            // 三项都摊开更符合"这是个会被反复改的偏好"。
            let cur = self.s_delete_files;
            ui.horizontal(|ui| {
                for (v, l) in [
                    (None, "每次都问"),
                    (Some(true), "连本地文件一起删"),
                    (Some(false), "只删列表，留文件"),
                ] {
                    if ui.selectable_label(cur == v, l).clicked() {
                        self.s_delete_files = v;
                    }
                }
            });
            if dirty {
                let was_label = match was_delete_files {
                    None => "每次都问",
                    Some(true) => "连本地文件一起删",
                    Some(false) => "只删列表，留文件",
                };
                adl_ui::widgets::hint_was(ui, &format!("原：{was_label}"));
            }
            ui.add_space(6.0);
            adl_ui::widgets::hint(
                ui,
                "选「每次都问」时，删除会弹一个确认框，里面还有「记住我的选择」——\
                 勾了就会自动变成上面两种之一。",
            );
        });

        // ── 关闭行为 ──
        // 只有两个选项：问过一次之后就定下来了，"每次询问"不再是可选状态
        // （用户明确要求：选了就不能调回询问）。
        //
        // 从 m19629 起也是草稿：改动只动 `self.s_close_action`，点「保存设置」
        // 才写进配置。真关窗口时的分派逻辑读的是配置，所以必须保存才生效 ——
        // 这正是"先预演、再提交"该有的样子。
        ui.add_space(10.0);
        adl_ui::widgets::card(ui, |ui| {
            let dirty = self.s_close_action != was_close;
            dirty_title(ui, "关闭窗口时", dirty);
            ui.add_space(6.0);
            let cfg_close = was_close.clone();
            let known = matches!(cfg_close.as_str(), "tray" | "close");
            let opts: [(&str, &str); 2] = [("tray", "最小化到托盘"), ("close", "退出程序")];
            ui.horizontal(|ui| {
                for (v, l) in opts {
                    if ui.selectable_label(self.s_close_action == v, l).clicked() {
                        self.s_close_action = v.to_string();
                    }
                }
            });
            if dirty {
                let was_label = if cfg_close == "close" {
                    "退出程序"
                } else {
                    "最小化到托盘"
                };
                adl_ui::widgets::hint_was(ui, &format!("原：{was_label}"));
            }
            ui.add_space(6.0);
            adl_ui::widgets::hint(
                ui,
                if known {
                    "第一次点关闭时问过一次，之后按这里的设置走。选「最小化到托盘」下载继续跑；\
                     选「退出程序」会先存进度，下次可续传。"
                } else {
                    "第一次点关闭时会让你选一次并记住；在那之前这里先显示默认值「最小化到托盘」。"
                },
            );
        });

        // ── 界面缩放 ──
        // 用户 m32132：「就是类似 win 的那种缩放的」＋ m32176 第 5 条：
        // 「可以跟随系统，…可能会有人开很小的比如 75% 但是软件又开大的
        // 比如 150% 这种」。
        //
        // 两态：跟随系统 / 手动倍率。手动档只给七个常用值，不给自由输入 ——
        // 这个值一旦填错界面就会糊成一屏一个字，用户还得靠改 config.toml 救回来。
        ui.add_space(10.0);
        adl_ui::widgets::card(ui, |ui| {
            let dirty = (self.s_ui_zoom.max(0.0) - was_ui_zoom.max(0.0)).abs() > 0.001;
            dirty_title(ui, "界面缩放", dirty);
            ui.add_space(5.0);
            // 「跟随系统」= 0.0，其余是倍率 ×100 展示。
            let opts: [(u64, &str); 8] = [
                (0, "跟随系统"),
                (75, "75%"),
                (90, "90%"),
                (100, "100%"),
                (115, "115%"),
                (125, "125%"),
                (150, "150%"),
                (200, "200%"),
            ];
            let cur = if self.s_ui_zoom <= 0.0 {
                0u64
            } else {
                (self.s_ui_zoom * 100.0).round() as u64
            };
            if let Some(v) = adl_ui::widgets::segmented(ui, "ui_zoom", cur, &opts) {
                self.s_ui_zoom = v as f32 / 100.0;
            }
            if dirty {
                adl_ui::widgets::hint_was(
                    ui,
                    &format!("原：{}", zoom_label(was_ui_zoom)),
                );
            }
            ui.add_space(5.0);
            adl_ui::widgets::hint(
                ui,
                "「跟随系统」= 系统缩放多少就多少（Windows 里 150% 时界面自然变大）。\
                 手动倍率是在系统缩放**之上**再乘一次，所以系统 150% + 这里 150% 会是 225%。",
            );
        });

        // ── 渲染后端 ──
        // 用户 m42151：「如果卡死崩溃了就 wgpu，顺便问用户是否继续使用安全启动？」
        // ＋ m42187：「正常就 glow，如果卡死崩溃了就 wgpu」＋ m42209：
        // 「设置里面添加一个可选的设置，改了保存后直接重启这个软件就行了」。
        //
        // 🔴 macOS 上这两档的**语义完全不同**（用户 m51768：「很多设置都没法使用」，
        // 渲染这块就是一处）：那边没有 DX12，glow 走的是苹果 10.14 起就标记弃用
        // 的 OpenGL（在 Metal 机器上是转译层），wgpu 才是正道。所以 macOS 的
        // 默认和推荐都在 wgpu 那一档 —— 与 Windows 正好相反。
        //
        // 两个平台的分段控件索引也不同，别照抄：
        //   Windows: 0 = glow(正常/省内存)  1 = wgpu(安全启动)
        //   macOS:   0 = wgpu(Metal/推荐)  1 = glow(OpenGL/兼容)
        ui.add_space(10.0);
        adl_ui::widgets::card(ui, |ui| {
            let dirty = self.s_renderer_safe != (was_renderer == "wgpu");
            dirty_title(ui, "渲染后端", dirty);
            ui.add_space(5.0);
            #[cfg(target_os = "macos")]
            {
                let opts: [(u64, &str); 2] = [(0, "Metal（推荐）"), (1, "OpenGL（兼容）")];
                // macOS 上 wgpu 是第 0 格。
                let cur = if self.s_renderer_safe { 0u64 } else { 1u64 };
                if let Some(v) = adl_ui::widgets::segmented(ui, "renderer", cur, &opts) {
                    self.s_renderer_safe = v == 0;
                }
            }
            #[cfg(not(target_os = "macos"))]
            {
                let opts: [(u64, &str); 2] = [(0, "正常模式（省内存）"), (1, "安全启动（wgpu）")];
                let cur = if self.s_renderer_safe { 1u64 } else { 0u64 };
                if let Some(v) = adl_ui::widgets::segmented(ui, "renderer", cur, &opts) {
                    self.s_renderer_safe = v == 1;
                }
            }
            if dirty {
                adl_ui::widgets::hint_was(
                    ui,
                    &format!("原：{}", renderer_label(&was_renderer)),
                );
            }
            ui.add_space(5.0);
            #[cfg(target_os = "macos")]
            adl_ui::widgets::hint(
                ui,
                "Metal 是苹果现在的图形接口，稳定、显卡驱动不会崩；OpenGL 在 macOS 上\
                 已经被苹果弃用，只在极老的机器上才需要它。改这一项保存后会重启软件 ——\
                 渲染方式是启动时定的，不重启换不了。",
            );
            #[cfg(not(target_os = "macos"))]
            adl_ui::widgets::hint(
                ui,
                "正常模式内存约 75 MB；安全启动约 280 MB（多出来的是显卡驱动的 DX12 那套）。\
                 改这一项保存后会直接重启软件 —— 渲染方式是启动时定的，不重启换不了。",
            );
            if self.gui.cfg.lock().unwrap().renderer_from_env() {
                ui.add_space(4.0);
                adl_ui::widgets::hint_was(
                    ui,
                    "当前由环境变量 ADL_RENDERER 决定，这里的设置不会生效。",
                );
            }
        });

        // 底部不再放「保存设置」——它已经固定到页面顶部了（见 `settings_bar`）。
        // 这里只留一点空白，和上面的插件设置区隔开。
        // 插件设置区
        let settings = self
            .plugin_snapshot
            .get("settings")
            .and_then(|x| x.as_array())
            .cloned()
            .unwrap_or_default();
        if !settings.is_empty() {
            ui.add_space(16.0);
            let mut pending: Vec<(String, String, String)> = Vec::new();
            adl_ui::widgets::card(ui, |ui| {
                ui.label(
                    egui::RichText::new("插件设置")
                        .size(15.0)
                        .strong()
                        .color(teal()),
                );
                ui.add_space(8.0);
                // 每行：标签格 + 控件格 + 只读标记，全部走 adl-ui 的定宽单元格，
                // 不再手写 Grid + end_row。
                for s in &settings {
                    let plugin = s.get("plugin").and_then(|x| x.as_str()).unwrap_or("").to_string();
                    let key = s.get("key").and_then(|x| x.as_str()).unwrap_or("").to_string();
                    let label = s.get("label").and_then(|x| x.as_str()).unwrap_or(&key).to_string();
                    let kind = s.get("kind").and_then(|x| x.as_str()).unwrap_or("string").to_string();
                    let value = s
                        .get("value")
                        .and_then(|x| x.as_str())
                        .map(|v| v.to_string())
                        .or_else(|| s.get("default").and_then(|x| x.as_str()).map(|v| v.to_string()))
                        .unwrap_or_default();
                    let editable = s.get("editable").and_then(|x| x.as_bool()).unwrap_or(false);

                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 12.0;
                        adl_ui::widgets::label_cell(ui, 210.0, &label);
                        adl_ui::widgets::cell(ui, 260.0, |ui| match kind.as_str() {
                            "boolean" => {
                                let mut b = value == "true";
                                // 插件设置里的布尔项：插件没申请 fs_write 权限时
                                // 只能看不能改，灰掉交给 `add_enabled_ui` 统一处理。
                                let r = ui.add_enabled_ui(editable, |ui| {
                                    adl_ui::widgets::check(ui, b)
                                });
                                if r.inner.clicked() {
                                    b = !b;
                                    pending.push((plugin.clone(), key.clone(), b.to_string()));
                                }
                            }
                            "select" => {
                                let opts: Vec<String> = s
                                    .get("options")
                                    .and_then(|x| x.as_array())
                                    .map(|a| {
                                        a.iter()
                                            .filter_map(|o| o.as_str().map(|s| s.to_string()))
                                            .collect()
                                    })
                                    .unwrap_or_default();
                                let mut cur = value.clone();
                                ui.add_enabled_ui(editable, |ui| {
                                    egui::ComboBox::from_id_salt(format!("{plugin}.{key}"))
                                        .width(240.0)
                                        .selected_text(cur.clone())
                                        .show_ui(ui, |ui| {
                                            for o in &opts {
                                                ui.selectable_value(&mut cur, o.clone(), o.clone());
                                            }
                                        });
                                });
                                if cur != value {
                                    pending.push((plugin.clone(), key.clone(), cur));
                                }
                            }
                            _ => {
                                let buf = self
                                    .plugin_edit
                                    .entry((plugin.clone(), key.clone()))
                                    .or_insert_with(|| value.clone());
                                if ui
                                    .add_enabled(
                                        editable,
                                        egui::TextEdit::singleline(buf).desired_width(240.0),
                                    )
                                    .changed()
                                {
                                    pending.push((plugin.clone(), key.clone(), buf.clone()));
                                }
                            }
                        });
                        if !editable {
                            adl_ui::widgets::hint(ui, "（只读）");
                        }
                    });
                }
            });
            for (p, k, v) in pending {
                self.save_plugin_setting(&p, &k, &v);
            }
        }
    }

    /// 浏览器接管页：扩展端的一切配置都在这里调。
    ///
    /// 用户 m24075：「我们的浏览器插件我想的是特别简洁的，意思就是在浏览器上
    /// 只有开启接管和关闭接管和获取页面的这些，就如同 idm，只有开启关闭……
    /// 其他的我想能在我们的软件插件连接浏览器插件调整」。所以浏览器里只剩
    /// 一个开关，端口、Cookie、大小阈值、失败提示全搬到这一页。
    ///
    /// 这一页和「设置」共用顶部那条 `settings_bar`（草稿 + 已更改 N 项 + 取消），
    /// 因为两者改的都是同一份 `Config`，各留一套保存按钮只会让人搞不清存了没。
    fn page_browser(&mut self, ui: &mut egui::Ui) {
        ui.add_space(2.0);

        // 「原值」一次抄出来，下面按项比。端口/阈值都是 u64 草稿值。
        let (was_cookies, was_min_mb, was_notify, was_launch, was_confirm, mode_name) = {
            let cfg = self.gui.cfg.lock().unwrap();
            (
                cfg.browser_send_cookies,
                cfg.browser_min_mb,
                cfg.browser_notify_fail,
                cfg.browser_allow_launch,
                cfg.browser_confirm_first,
                if cfg.mode_trusted() {
                    "信任模式"
                } else {
                    "安全模式"
                }
                .to_string(),
            )
        };

        // ── 1. 状态 ──
        adl_ui::widgets::card(ui, |ui| {
            adl_ui::widgets::section_title(ui, "本地接口");
            ui.add_space(4.0);
            // 端口不让用户调（用户 m26072：「本地接口的话就自动吧，不用让人调了」）：
            // 优先 17800，被占了就顺延找一个空闲端口，扩展靠 `/bridge` 问出来。
            // 界面必须显示**实际监听的那个**，不是配置里的首选值。
            let port = self.gui.api_port.load(Ordering::Relaxed);
            let listening = port != 0 && {
                let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port as u16));
                std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(120)).is_ok()
            };
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let color = if listening { pal().accent } else { pal().danger };
                ui.label(egui::RichText::new("●").size(11.0).color(color));
                ui.label(
                    egui::RichText::new(if port == 0 {
                        "127.0.0.1:—".to_string()
                    } else {
                        format!("127.0.0.1:{port}")
                    })
                    .font(egui::FontId::monospace(12.5))
                    .color(ink()),
                );
                if listening {
                    adl_ui::widgets::badge(ui, "正在监听", pal().accent);
                } else {
                    adl_ui::widgets::badge(ui, "没在监听", pal().danger);
                }
            });
            ui.add_space(6.0);
            adl_ui::widgets::hint(
                ui,
                "端口自动选：优先 17800，被占了就顺延。浏览器扩展自己会问出实际端口，不用填。",
            );
        });

        ui.add_space(10.0);

        // ── 2. 接管行为 ──
        adl_ui::widgets::card(ui, |ui| {
            let dirty = self.s_browser_confirm != was_confirm
                || self.s_browser_cookies != was_cookies
                || self.s_browser_notify_fail != was_notify
                || self.s_browser_allow_launch != was_launch;
            dirty_title(ui, "接管行为", dirty);
            ui.add_space(6.0);

            // 放在第一位：这是"接管之后你能不能看见它"的问题，比 Cookie
            // 这类细节更影响用户感受（用户 m24756 的第一条反馈就是它）。
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                let mut on = self.s_browser_confirm;
                if adl_ui::widgets::checkbox(ui, &mut on, "接管时先弹「新建下载」让我确认").changed() {
                    self.s_browser_confirm = on;
                }
                if self.s_browser_confirm != was_confirm {
                    adl_ui::widgets::badge(
                        ui,
                        &format!("原：{}", if was_confirm { "开启" } else { "关闭" }),
                        pal().warn,
                    );
                }
            });
            adl_ui::widgets::hint(
                ui,
                "开：浏览器点下载后桌面端弹出新建下载，地址和文件名已填好，点「开始下载」才真下。\
                 关：后台直接接管，界面不出声（容易让人以为没下成，于是多点几次）。",
            );

            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                let mut on = self.s_browser_cookies;
                if adl_ui::widgets::checkbox(ui, &mut on, "把页面 Cookie 一起交给下载器").changed() {
                    self.s_browser_cookies = on;
                }
                if self.s_browser_cookies != was_cookies {
                    adl_ui::widgets::badge(
                        ui,
                        &format!("原：{}", if was_cookies { "开启" } else { "关闭" }),
                        pal().warn,
                    );
                }
            });
            adl_ui::widgets::hint(
                ui,
                "需要登录才能下的站点必须开（比如网盘、论坛附件）。关掉之后站点会认为你没登录。",
            );

            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                let mut on = self.s_browser_notify_fail;
                if adl_ui::widgets::checkbox(ui, &mut on, "接管失败时在消息中心提醒").changed() {
                    self.s_browser_notify_fail = on;
                }
                if self.s_browser_notify_fail != was_notify {
                    adl_ui::widgets::badge(
                        ui,
                        &format!("原：{}", if was_notify { "开启" } else { "关闭" }),
                        pal().warn,
                    );
                }
            });
            adl_ui::widgets::hint(
                ui,
                "扩展那边只会在自己的控制台里留一行警告，用户根本看不到，所以由桌面端来说。",
            );

            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                let mut on = self.s_browser_allow_launch;
                if adl_ui::widgets::checkbox(ui, &mut on, "ADL 没开时允许浏览器把它拉起来").changed() {
                    self.s_browser_allow_launch = on;
                }
                if self.s_browser_allow_launch != was_launch {
                    adl_ui::widgets::badge(
                        ui,
                        &format!("原：{}", if was_launch { "开启" } else { "关闭" }),
                        pal().warn,
                    );
                }
            });
            // 用户 m24107：「如果我没开软件但是浏览器插件开了接管可以直接打开
            // 我们的软件」。实现走自注册的 adl:// 协议 —— 但协议注册是写注册表，
            // 得等安装器/首次运行时做，这里先如实说清当前状态。
            adl_ui::widgets::hint(
                ui,
                "靠 adl:// 协议把程序拉起来，拉起后静默缩到托盘、只开本地接口。\
                 协议要由安装器注册，绿色版需要手动关联一次。",
            );
        });

        ui.add_space(10.0);

        // ── 3. 哪些下载交给浏览器自己下 ──
        adl_ui::widgets::card(ui, |ui| {
            dirty_title(ui, "接管范围", self.s_browser_min_mb != was_min_mb);
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                ui.label("小于");
                let mut mb = self.s_browser_min_mb;
                if ui
                    .add(egui::DragValue::new(&mut mb).range(0..=10240).speed(1.0))
                    .changed()
                {
                    self.s_browser_min_mb = mb;
                }
                ui.label("MB 的下载不接管");
                if self.s_browser_min_mb != was_min_mb {
                    adl_ui::widgets::badge(ui, &format!("原：{was_min_mb}"), pal().warn);
                }
            });
            adl_ui::widgets::hint(
                ui,
                "0 = 全部接管。小文件走浏览器原生下载更快 —— 不用起引擎、不用建断点续传的控制文件。",
            );
        });

        ui.add_space(10.0);

        // ── 4. 怎么装扩展 ──
        adl_ui::widgets::card(ui, |ui| {
            adl_ui::widgets::section_title(ui, "浏览器扩展");
            ui.add_space(4.0);
            // 主渠道是商店：用户不用碰"开发者模式 / 加载解压缩"，点两下装上就好
            // （用户 m26072：「直接让用户安装浏览器 edge 的商店插件就行了」）。
            ui.label(
                egui::RichText::new(
                    "在 Edge 扩展商店搜索「ADL 下载器」安装。装好点一下工具栏图标就是接管开关。",
                )
                .size(12.5)
                .color(ink()),
            );
            ui.add_space(6.0);
            let mut open_dir = false;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                if ui.button("打开扩展商店").clicked() {
                    platform::open_in_browser(EDGE_STORE_URL);
                }
                adl_ui::widgets::hint(
                    ui,
                    &format!("当前插件模式：{mode_name}。扩展只把网址和 Cookie 交给本地接口，不碰别的。"),
                );
            });
            ui.add_space(8.0);
            adl_ui::widgets::hint(
                ui,
                "其他 Chromium 浏览器（Chrome / Brave 等）如果商店里没有，可以留一份备用：\
                 用程序目录里的 browser-extension/ 走「开发者模式 → 加载解压缩的扩展」。",
            );
            // 备用通道：目录里的解压版扩展。找不到就只报状态，别弹不存在的路径。
            if ui.small_button("打开扩展目录（备用）").clicked() {
                open_dir = true;
            }
            if open_dir {
                match platform::extension_dir() {
                    Some(d) => {
                        if let Err(e) = platform::open_path(&d) {
                            self.set_status(format!("打开目录失败: {e}"), true);
                        }
                    }
                    None => self.set_status(
                        "这个包里没有带扩展目录；发布版会在程序目录下放 browser-extension/",
                        true,
                    ),
                }
            }

            // ── 哪些浏览器能被接管 ──
            //
            // 用户 m53167：「如果 mac 用户使用的不是 edge 用的是默认浏览器呢，
            // 这个怎么接管？」—— 这个问题的答案不是"我们再多写点代码"，而是
            // "那个浏览器根本不允许"，得如实说清楚，否则用户会一直以为是
            // 我们没做好。
            ui.add_space(12.0);
            adl_ui::widgets::hairline(ui);
            ui.add_space(8.0);
            adl_ui::widgets::section_title(ui, "哪些浏览器能被接管");
            ui.add_space(4.0);

            if cfg!(target_os = "macos") {
                // mac 上的默认浏览器是 Safari，它接管不了 —— 用户 m56544 试过
                // 一整轮（扩展 + 页面层拦链接 + adl://）之后定的：不做了，如实说。
                //
                // 技术原因是硬的：Safari 的扩展体系（Safari Web Extensions）
                // 没有 `downloads` 命名空间，浏览器自己发起的下载扩展收不到任何
                // 通知；也没有 native messaging，进程间拉不起 ADL。想在页面层
                // 拦链接又只能靠扩展，而 Safari 扩展必须走 App Store 或 Xcode
                // 签名打包，用户装起来比换个浏览器麻烦得多。
                ui.label(
                    egui::RichText::new("Safari：接管不了（苹果没给这条路）。")
                        .size(12.5)
                        .color(pal().warn),
                );
                adl_ui::widgets::hint(
                    ui,
                    "Safari 的扩展拿不到浏览器的下载事件，也没有能在进程间叫起 ADL 的通道。\
                     想自动接管，请用下面这几个浏览器。",
                );
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new("Edge / Chrome / Brave / Vivaldi / Arc 可以完整接管。")
                        .size(12.5)
                        .color(ink()),
                );
                adl_ui::widgets::hint(
                    ui,
                    "这些都是 Chromium 内核，同一份扩展通用，点下载就被接管（先按住浏览器的\
                     下载、投递成功才取消）。把它们设成默认浏览器，是否默认只影响\
                     「你用哪个浏览器点下载」，不影响接管本身。",
                );
            } else {
                ui.label(
                    egui::RichText::new("Edge / Chrome / Brave / Vivaldi 都可以。")
                        .size(12.5)
                        .color(ink()),
                );
                adl_ui::widgets::hint(
                    ui,
                    "同一份 Chromium 扩展通用。装好之后设成默认浏览器即可，\
                     是否默认不影响接管本身。",
                );
                ui.add_space(6.0);
                // Firefox 的扩展体系不同（WebExtensions 但用 moz-extension:// 源、
                // 且后台脚本是常驻页面不是 service worker），我们没做。
                adl_ui::widgets::hint_was(
                    ui,
                    "Firefox 目前不行：它的扩展格式与 Chromium 不通用，还没做适配。",
                );
            }
        });
    }

    /// 消息中心：下载完成 / 失败 / 插件通知留档在这里。
    ///
    /// 时间倒序（新的在上面）：追事件的时候人总是想知道"刚才发生了什么"。
    fn page_notices(&mut self, ui: &mut egui::Ui) {
        let unread = self.notices.unread();
        let total = self.notices.items.len();

        let mut mark_read = false;
        let mut clear = false;
        adl_ui::widgets::card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(if total == 0 {
                        "还没有消息".to_string()
                    } else if unread > 0 {
                        format!("共 {total} 条，{unread} 条未读")
                    } else {
                        format!("共 {total} 条，全部已读")
                    })
                    .size(13.0)
                    .color(ink()),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.add_enabled(total > 0, egui::Button::new("清空")).clicked() {
                        clear = true;
                    }
                    if ui
                        .add_enabled(unread > 0, egui::Button::new("全部已读"))
                        .clicked()
                    {
                        mark_read = true;
                    }
                });
            });
            ui.add_space(4.0);
            adl_ui::widgets::hint(
                ui,
                "下载完成、下载失败、插件通过 notify 权限发来的提醒都会记在这里。\
                 最多保留最近 200 条。",
            );
        });

        if clear {
            self.notices.clear();
            self.notices.save();
            self.notices_dirty_at = None;
            self.notice_h.clear();
            self.toast = None;
        } else if mark_read {
            self.notices.mark_all_read();
            self.notices.save();
            self.notices_dirty_at = None;
            self.toast = None;
        }

        if total == 0 {
            ui.add_space(10.0);
            adl_ui::widgets::empty_state(ui, "消息是空的。下完一个文件、或者某个插件提醒你的时候，会出现在这里。");
            return;
        }

        ui.add_space(10.0);
        // 滚动区必须在这一层建：外层页面级 ScrollArea 对 Tab::Notices 已经
        // 关掉了，否则表头那张卡会跟着消息一起滚走。
        //
        // 这里自己算可视区、只画看得见的那几条（虚拟滚动）。原来是把 200 条
        // 全画一遍，一条一个 `Frame` + 两三个 label + 一段手画矩形 —— 鼠标滚
        // 轮一帧只挪几像素，多画几条没人察觉；但触控板的位移是"一大坨 delta
        // 一次吃掉"，快速一划就换掉一整屏，同时跨过十几条未读 → 十几条
        // `mark_read_at` + 一次 `save()`（`serde_json` + 写文件 + rename），
        // 表现就是"卡一下再窜上去"（用户 m39501/m39508）。
        let items: Vec<notice::Notice> = self.notices.items.iter().rev().cloned().collect();
        // 进页面时把已经滚到可视区的条目自动标成已读（用户 m34668：
        // "点过去看到哪一条那一条就自动已读了"）。
        //
        // 这里用「画出来之后整条矩形有没有落在视口里」判断，而不是用
        // `Response::clicked()`：用户根本不会去点一条通知 —— 它的正文是
        // 多行的，点一下弹个"已读"反而别扭。滚过去就算看过，这才是消息
        // 中心的常识行为（微信/邮件都是这样）。
        //
        // 收集到 `seen` 里，出滚动区再统一落盘：一帧里可能同时露出来好几条，
        // 每条都 `save()` 就是一帧写十几次盘。
        let mut seen: Vec<u64> = Vec::new();
        // 这一帧量到的块高（含前面的时间分隔标题和后面的间距），下一帧拿来
        // 排位置。量不到（还没画过）的就先用 `NOTICE_EST_H` 顶着 —— 估歪了
        // 只影响这一帧的间距，每一块都按绝对 y 摆，误差不会累积。
        let mut measured: Vec<(u64, f32)> = Vec::new();
        {
            // 预算每条消息的起始 y 和它前面那个时间分隔标题占多高。
            //
            // 🔴 这两样必须在**预扫**里算完，不能边画边算：虚拟滚动只画看得
            // 见的那几条，如果"是不是新分组的头一条"靠绘制顺序判断，滑到中间
            // 时每帧看到的"第一条"都会变，标题忽有忽无、块高跟着抖。
            let mut tops: Vec<f32> = Vec::with_capacity(items.len());
            let mut heads: Vec<f32> = Vec::with_capacity(items.len());
            let mut y = 0.0_f32;
            let mut prev: Option<usize> = None;
            for n in &items {
                let b = notice::bucket(n.at);
                let mut head = 0.0;
                if prev != Some(b) {
                    head = if prev.is_none() {
                        NOTICE_HEAD_H
                    } else {
                        NOTICE_HEAD_H + 4.0
                    };
                    y += head;
                    prev = Some(b);
                }
                tops.push(y);
                heads.push(head);
                y += self.notice_h.get(&n.id).copied().unwrap_or(NOTICE_EST_H);
            }
            let total_h = y.max(0.0);
            egui::ScrollArea::vertical()
                .id_salt("adl_notices_scroll")
                .auto_shrink([false, false])
                .show_viewport(ui, |ui, viewport| {
                    let top0 = ui.max_rect().top();
                    // 🔴 只报真实内容高度，不要 `.max(ui.available_height())`：
                    // 滚动区内部拿到的可用高度是外层剩下的一大片，撑进去之后
                    // 内容高度虚高，滚到下面就是一片空白（实测过）。
                    ui.set_height(total_h);
                    for (i, n) in items.iter().enumerate() {
                        let top = top0 + tops[i];
                        let h = self.notice_h.get(&n.id).copied().unwrap_or(NOTICE_EST_H);
                        // 只画落在视口里的（多留半屏余量，快速滑动时边画边补，
                        // 不会出现"滑过去了但还没画"的空白）。
                        //
                        // 🔴 拿 `tops[i]`（**内容坐标**）跟 `viewport` 比，不能拿
                        // `top`（已经加上内容原点、是屏幕坐标）：`ui.max_rect()`
                        // 的顶边随滚动上移，滚到下面时它变成负几千，而
                        // `viewport.min.y` 是内容坐标 0 起算 —— 两者相减永远
                        // "在视口上方"，于是滚到下面就整片空白（实测）。
                        if tops[i] + h < viewport.min.y - 200.0 || tops[i] > viewport.max.y + 200.0 {
                            continue;
                        }
                        let b = notice::bucket(n.at);
                        let head_h = heads[i];
                        let rect = egui::Rect::from_x_y_ranges(
                            ui.max_rect().x_range(),
                            top..=(top + h),
                        );
                        let mut drew_h = head_h;
                        ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
                            // 时间分隔（m34668）：列表是倒序的，桶号一变就插一个标题。
                            if head_h > 0.0 {
                                if i != 0 {
                                    ui.add_space(4.0);
                                }
                                ui.add_space(2.0);
                                ui.label(
                                    egui::RichText::new(notice::bucket_label(b))
                                        .size(12.0)
                                        .strong()
                                        .color(muted()),
                                );
                                ui.add_space(2.0);
                            }
                            // 用 alert 组件的样式（底色块 + 左侧色条）而不是白卡 + 圆点：
                            // 一屏十几条时，底色比一个小圆点更快区分"完成/注意/失败"。
                            let (bar, bg) = match n.level {
                                notice::Level::Info => (pal().accent, pal().accent_soft),
                                notice::Level::Ok => {
                                    (egui::Color32::from_rgb(0x2E, 0x7D, 0x6B), pal().ok_bg)
                                }
                                notice::Level::Warn => (pal().warn, pal().warn_bg),
                                notice::Level::Error => (pal().danger, pal().err_bg),
                            };
                            // 已读的只把标题压淡，底色和正文保持原样：整条一起乘 alpha
                            // 会让旧记录彻底看不清（实测 0.5 时正文灰到读不出来），
                            // 而这里的目的是"扫一眼能分出读没读"，不是"藏起来"。
                            let resp = egui::Frame::new()
                                .fill(bg)
                                .corner_radius(egui::CornerRadius::same(8))
                                .inner_margin(egui::Margin::symmetric(14, 9))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            egui::RichText::new(&n.title)
                                                .size(13.5)
                                                .strong()
                                                .color(if n.read { muted() } else { ink() }),
                                        );
                                        ui.with_layout(
                                            egui::Layout::right_to_left(
                                                egui::Align::Center,
                                            ),
                                            |ui| {
                                                ui.label(
                                                    egui::RichText::new(notice::ago(n.at))
                                                        .small()
                                                        .color(muted()),
                                                );
                                                ui.add_space(8.0);
                                                adl_ui::widgets::badge(
                                                    ui,
                                                    n.level.label(),
                                                    bar,
                                                );
                                            },
                                        );
                                    });
                                    if !n.body.is_empty() {
                                        ui.add_space(4.0);
                                        ui.label(
                                            egui::RichText::new(&n.body)
                                                .size(12.5)
                                                .color(pal().ink),
                                        );
                                    }
                                });
                            // 左侧色条画在 Frame 之外，避免和内容抢布局（同 alert 组件）。
                            let r = resp.response.rect;
                            ui.painter().rect_filled(
                                egui::Rect::from_min_size(
                                    egui::pos2(r.left() + 5.0, r.top() + 8.0),
                                    egui::vec2(3.0, (r.height() - 16.0).max(0.0)),
                                ),
                                egui::CornerRadius::same(2),
                                if n.read { fade_color(bar, 0.45) } else { bar },
                            );
                            drew_h = head_h + r.height() + NOTICE_GAP;
                            // 整条进了视口就记下来（`intersects` 而不是 `contains`：
                            // 半截露在底边的那条也算看见了）。
                            if !n.read && viewport.intersects(r) {
                                seen.push(n.id);
                            }
                        });
                        measured.push((n.id, drew_h));
                    }
                });
        }
        // 记下这一帧真实量到的高度，下一帧就排得准了。
        for (id, h) in measured {
            self.notice_h.insert(id, h);
        }
        // 只留还在列表里的那些，否则删掉的消息会一直占着表。
        if self.notice_h.len() > items.len() {
            let live: std::collections::HashSet<u64> = items.iter().map(|n| n.id).collect();
            self.notice_h.retain(|id, _| live.contains(id));
        }
        if !seen.is_empty() {
            let mut changed = false;
            for id in seen {
                changed |= self.notices.mark_read_at(id);
            }
            if changed {
                // 滚动没停就先攒着，停手再落盘 —— 见 `notices_dirty_at` 的注释。
                match self.notices_dirty_at {
                    None => self.notices_dirty_at = Some(Instant::now()),
                    Some(t) if t.elapsed() >= NOTICE_SAVE_IDLE => {
                        self.notices_dirty_at = None;
                        self.notices.save();
                    }
                    Some(_) => {}
                }
            }
        }
    }

    /// 右下角 toast：4 秒后淡出。
    ///
    /// 刻意不拦截点击（点别处照常生效），但点它本身会跳到「消息」页 ——
    /// 那种"刚才好像弹了个什么"的时候，一口气就能翻到全部。
    fn show_toast(&mut self, ctx: &egui::Context) {
        let Some((n, at)) = self.toast.clone() else {
            return;
        };
        let el = at.elapsed().as_secs_f32();
        if el > TOAST_SECS {
            self.toast = None;
            return;
        }
        // 最后 0.35 秒淡出；淡出期间要持续请求重绘，否则窗口静止时会停在半透明。
        let alpha = ((TOAST_SECS - el) / TOAST_FADE).clamp(0.0, 1.0);
        if alpha < 1.0 {
            ctx.request_repaint();
        }

        let (dot, tone) = match n.level {
            notice::Level::Info => (pal().accent, pal().accent),
            notice::Level::Ok => (egui::Color32::from_rgb(0x2E, 0x7D, 0x6B), pal().accent),
            notice::Level::Warn => (pal().warn, pal().warn),
            notice::Level::Error => (pal().danger, pal().danger),
        };

        let mut clicked = false;
        egui::Area::new(egui::Id::unique("adl_toast"))
            .order(egui::Order::Tooltip)
            .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-18.0, -18.0))
            // `Area` 自带 fade_in，会和这里的 alpha 叠乘；toast 只活 4 秒，
            // 再叠一层入场淡入会显得发虚，所以关掉。
            .fade_in(false)
            .show(ctx, |ui| {
                ui.set_opacity(alpha);
                let mut frame = egui::Frame::popup(&ctx.style_of(egui::Theme::Light));
                frame.fill = fade_color(frame.fill, alpha);
                frame.stroke.color = fade_color(frame.stroke.color, alpha);
                frame.shadow.color = fade_color(frame.shadow.color, alpha);
                let resp = frame
                    .inner_margin(egui::Margin::symmetric(14, 10))
                    .show(ui, |ui| {
                        ui.set_width(300.0);
                        ui.horizontal(|ui| {
                            let dot_at =
                                egui::pos2(ui.cursor().left() + 4.0, ui.cursor().top() + 8.0);
                            ui.painter().circle_filled(dot_at, 3.6, dot);
                            ui.add_space(14.0);
                            ui.label(
                                egui::RichText::new(&n.title)
                                    .size(13.0)
                                    .strong()
                                    .color(ink()),
                            );
                        });
                        if !n.body.is_empty() {
                            ui.add_space(3.0);
                            ui.horizontal(|ui| {
                                ui.add_space(14.0);
                                ui.label(
                                    egui::RichText::new(&n.body).size(12.0).color(muted()),
                                );
                            });
                        }
                        ui.add_space(3.0);
                        ui.horizontal(|ui| {
                            ui.add_space(14.0);
                            adl_ui::widgets::badge(ui, n.level.label(), tone);
                            ui.label(
                                egui::RichText::new("点击查看全部")
                                    .small()
                                    .color(muted()),
                            );
                        });
                    })
                    .response;
                if resp.interact(egui::Sense::click()).clicked() {
                    clicked = true;
                }
            });

        if clicked {
            self.switch_tab(Tab::Notices);
            self.toast = None;
            self.notices.mark_all_read();
            self.notices.save();
        }
    }

}

// ───────────────────────── 无边框窗口的边缘缩放 ─────────────────────────

/// 无边框窗口的边缘缩放热区。
///
/// `with_decorations(false)` 之后，Windows 不再提供 `WS_SIZEBOX` 那种边缘命中
/// 测试（winit 的 `WM_NCCALCSIZE` 把客户区铺满整个非客户区），所以八个方向的
/// 缩放必须自己铺：沿四边画不可见的热区，按住时发 `BeginResize`。
///
/// 热区宽度取 5px：再宽会挡住内容区的边缘控件，再窄鼠标不好瞄。
#[cfg(target_os = "macos")]
fn resize_borders(_ui: &mut egui::Ui) {
    // macOS 保留系统标题栏（`with_decorations(true)`），边缘缩放是 AppKit
    // 自己处理的；而且 winit 在 macOS 上把 `BeginResize` 直接实现成
    // `NotSupported`，铺了热区也只会让光标变成箭头却拖不动 —— 干脆不铺。
}

#[cfg(not(target_os = "macos"))]
fn resize_borders(ui: &mut egui::Ui) {
    const G: f32 = 5.0;
    use egui::viewport::ResizeDirection as Dir;

    let full = ui.ctx().input(|i| i.viewport_rect());

    // (矩形, 方向, 光标)
    let items: [(egui::Rect, Dir, egui::CursorIcon); 8] = [
        (
            egui::Rect::from_min_max(full.left_top(), egui::pos2(full.left() + G, full.bottom())),
            Dir::West,
            egui::CursorIcon::ResizeHorizontal,
        ),
        (
            egui::Rect::from_min_max(
                egui::pos2(full.right() - G, full.top()),
                full.right_bottom(),
            ),
            Dir::East,
            egui::CursorIcon::ResizeHorizontal,
        ),
        (
            egui::Rect::from_min_max(full.left_top(), egui::pos2(full.right(), full.top() + G)),
            Dir::North,
            egui::CursorIcon::ResizeVertical,
        ),
        (
            egui::Rect::from_min_max(
                egui::pos2(full.left(), full.bottom() - G),
                full.right_bottom(),
            ),
            Dir::South,
            egui::CursorIcon::ResizeVertical,
        ),
        (
            egui::Rect::from_min_max(full.left_top(), egui::pos2(full.left() + G, full.top() + G)),
            Dir::NorthWest,
            egui::CursorIcon::ResizeNorthWest,
        ),
        (
            egui::Rect::from_min_max(
                egui::pos2(full.right() - G, full.top()),
                egui::pos2(full.right(), full.top() + G),
            ),
            Dir::NorthEast,
            egui::CursorIcon::ResizeNorthEast,
        ),
        (
            egui::Rect::from_min_max(
                egui::pos2(full.left(), full.bottom() - G),
                egui::pos2(full.left() + G, full.bottom()),
            ),
            Dir::SouthWest,
            egui::CursorIcon::ResizeSouthWest,
        ),
        (
            egui::Rect::from_min_max(
                egui::pos2(full.right() - G, full.bottom() - G),
                full.right_bottom(),
            ),
            Dir::SouthEast,
            egui::CursorIcon::ResizeSouthEast,
        ),
    ];

    for (i, (rect, dir, cursor)) in items.into_iter().enumerate() {
        let resp = ui.interact(
            rect,
            ui.make_persistent_id(("adl_resize_hot", i)),
            egui::Sense::drag(),
        );
        if resp.hovered() {
            ui.ctx().set_cursor_icon(cursor);
        }
        if resp.drag_started() {
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::BeginResize(dir));
        }
    }
}

// ───────────────────────── 插件组件树渲染 ─────────────────────────

/// 取字符串字段（缺失/类型不符都当空串）。
fn s_of<'a>(node: &'a Value, k: &str) -> &'a str {
    node.get(k).and_then(|x| x.as_str()).unwrap_or("")
}
/// 取数字字段。
fn f_of(node: &Value, k: &str) -> Option<f64> {
    node.get(k).and_then(|x| x.as_f64())
}
/// 取布尔字段。
fn b_of(node: &Value, k: &str, default: bool) -> bool {
    node.get(k).and_then(|x| x.as_bool()).unwrap_or(default)
}
/// 取字符串数组。
fn sa_of(node: &Value, k: &str) -> Vec<String> {
    node.get(k)
        .and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|o| o.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default()
}

/// 语义色：把插件写的 `tone` 名字翻成主题色。
///
/// 插件**不能**直接传 RGB —— 那样换主题/深色模式时插件会变成一块突兀的
/// 硬编码色。只允许语义名，颜色归主题管。
fn tone_color(tone: &str) -> egui::Color32 {
    let p = pal();
    match tone {
        "accent" | "primary" | "ok" | "completed" => p.accent,
        "warn" | "paused" => p.warn,
        "danger" | "error" | "failed" => p.danger,
        _ => p.muted,
    }
}

/// 插件声明的组件树 → egui。
///
/// 设计约束（与 DESIGN.md §5.2 一致）：插件只能返回**声明式 JSON**，
/// 绝不返回 HTML/JS。这里每个 `type` 都是白名单里的一项，未识别的一律
/// 画成 `[xxx]` 而不是报错 —— 这样新版插件在旧版 ADL 上只是少画点东西，
/// 不会整页崩掉。
fn render_node(ui: &mut egui::Ui, plugin: &str, node: &Value, out: &mut Vec<Dispatch>) {
    let ty = node.get("type").and_then(|x| x.as_str()).unwrap_or("text");
    match ty {
        "text" => {
            let v = s_of(node, "value");
            let dim = b_of(node, "dim", false);
            let r = egui::RichText::new(v);
            ui.label(if dim { r.color(pal().muted) } else { r });
        }
        "heading" => {
            ui.label(
                egui::RichText::new(s_of(node, "value"))
                    .size(17.0)
                    .strong()
                    .color(pal().ink),
            );
        }
        "label" => {
            // 表单左侧的小标题
            ui.label(
                egui::RichText::new(s_of(node, "value"))
                    .small()
                    .color(pal().muted),
            );
        }
        "badge" => {
            let v = s_of(node, "value");
            if v.is_empty() {
                return;
            }
            adl_ui::badge(ui, v, tone_color(s_of(node, "tone")));
        }
        "status" => {
            // = badge + 圆点，用于"运行中/已完成"这类状态
            let v = s_of(node, "value");
            let c = tone_color(s_of(node, "tone"));
            ui.horizontal(|ui| {
                let (rect, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
                ui.painter().circle_filled(rect.center(), 3.5, c);
                ui.label(egui::RichText::new(v).color(c));
            });
        }
        "divider" => {
            // 极细线：插件也可能想分段，但不要粗沟
            adl_ui::hairline(ui);
        }
        "spacer" => {
            let h = f_of(node, "height").unwrap_or(8.0) as f32;
            ui.add_space(h);
        }
        "row" => {
            let gap = f_of(node, "gap").unwrap_or(8.0) as f32;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                if let Some(ch) = node.get("children").and_then(|x| x.as_array()) {
                    for c in ch {
                        render_node(ui, plugin, c, out);
                    }
                }
            });
        }
        "col" => {
            let gap = f_of(node, "gap").unwrap_or(6.0) as f32;
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = gap;
                if let Some(ch) = node.get("children").and_then(|x| x.as_array()) {
                    for c in ch {
                        render_node(ui, plugin, c, out);
                    }
                }
            });
        }
        "card" => {
            // 插件页里也能有卡片，视觉与本体一致
            adl_ui::card(ui, |ui| {
                if let Some(ch) = node.get("children").and_then(|x| x.as_array()) {
                    for c in ch {
                        render_node(ui, plugin, c, out);
                    }
                }
            });
        }
        "button" => {
            let label = node.get("label").and_then(|x| x.as_str()).unwrap_or("按钮");
            let kind = s_of(node, "kind");
            let clicked = if kind == "primary" {
                ui.add(egui::Button::new(
                    egui::RichText::new(label).color(egui::Color32::WHITE),
                )
                .fill(pal().accent))
                .clicked()
            } else if kind == "ghost" {
                ui.add(egui::Button::new(label).frame(false)).clicked()
            } else {
                ui.button(label).clicked()
            };
            if clicked {
                if let Some(action) = node.get("action").and_then(|x| x.as_str()) {
                    out.push(Dispatch::Action {
                        plugin: plugin.to_string(),
                        action: action.to_string(),
                    });
                }
            }
        }
        "progress" => {
            // 两种写法：value 是 0..1 比例，或 value/total 是绝对量
            let total = f_of(node, "total");
            let ratio = match total {
                Some(t) if t > 0.0 => (f_of(node, "value").unwrap_or(0.0) / t) as f32,
                _ => f_of(node, "value").unwrap_or(0.0) as f32,
            };
            let mut pb = egui::ProgressBar::new(ratio.clamp(0.0, 1.0)).fill(pal().accent);
            let label = s_of(node, "label");
            pb = if let Some(t) = total {
                pb.text(format!(
                    "{} / {}",
                    format_bytes(f_of(node, "value").unwrap_or(0.0) as u64),
                    format_bytes(t as u64)
                ))
            } else if !label.is_empty() {
                pb.text(label)
            } else {
                pb.show_percentage()
            };
            let width = ui.available_width();
            ui.add(pb.desired_width(width));
        }
        "list" => {
            let items = node.get("items").and_then(|x| x.as_array()).cloned();
            if let Some(items) = items {
                for it in items.iter() {
                    ui.horizontal(|ui| {
                        let (rect, _) =
                            ui.allocate_exact_size(egui::vec2(6.0, 6.0), egui::Sense::hover());
                        ui.painter().circle_filled(rect.center(), 2.0, pal().muted);
                        ui.add_space(2.0);
                        if it.is_string() {
                            ui.label(it.as_str().unwrap_or(""));
                        } else {
                            render_node(ui, plugin, it, out);
                        }
                    });
                }
            } else if let Some(ch) = node.get("children").and_then(|x| x.as_array()) {
                for c in ch {
                    render_node(ui, plugin, c, out);
                }
            }
        }
        "kv" => {
            // 键值对：左侧灰标签定宽，右侧值
            let rows = node.get("items").and_then(|x| x.as_array()).cloned();
            let lw = f_of(node, "labelWidth").unwrap_or(110.0) as f32;
            if let Some(rows) = rows {
                for r in rows.iter() {
                    let k = s_of(r, "key");
                    let v = s_of(r, "value");
                    let tone = s_of(r, "tone");
                    ui.horizontal(|ui| {
                        // 键用弱色、值用正文色：一眼能分出"标签/内容"
                        ui.allocate_ui_with_layout(
                            egui::vec2(lw, 22.0),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.label(egui::RichText::new(k).color(pal().muted));
                            },
                        );
                        let text = egui::RichText::new(v);
                        if tone.is_empty() {
                            ui.label(text);
                        } else {
                            ui.label(text.color(tone_color(tone)));
                        }
                    });
                }
            }
        }
        "stat" => {
            // 大数字卡片：value 为主，label 为辅
            adl_ui::card(ui, |ui| {
                ui.vertical(|ui| {
                    ui.label(
                        egui::RichText::new(s_of(node, "value"))
                            .size(22.0)
                            .strong()
                            .color(pal().ink),
                    );
                    let sub = s_of(node, "label");
                    if !sub.is_empty() {
                        ui.label(egui::RichText::new(sub).small().color(pal().muted));
                    }
                });
            });
        }
        "grid" => {
            // 等宽网格：按 columns 把 children 分行排（用于统计卡片墙）
            let cols = f_of(node, "columns").unwrap_or(3.0).max(1.0) as usize;
            let children: Vec<Value> = node
                .get("children")
                .and_then(|x| x.as_array())
                .cloned()
                .unwrap_or_default();
            let gap = f_of(node, "gap").unwrap_or(10.0) as f32;
            let avail = ui.available_width();
            let cell_w = ((avail - gap * (cols as f32 - 1.0)) / cols as f32).max(80.0);
            for chunk in children.chunks(cols) {
                // horizontal_top：否则各行高度不同时卡片会像阶梯一样上下错开
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    for c in chunk {
                        ui.allocate_ui_with_layout(
                            egui::vec2(cell_w, 10.0),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| {
                                ui.set_min_width(cell_w);
                                ui.set_max_width(cell_w);
                                render_node(ui, plugin, c, out);
                            },
                        );
                    }
                });
                ui.add_space(gap);
            }
        }
        "table" => {
            // 插件表格：columns=[{title,width?}]，rows=[[cell,...]]
            let titles: Vec<String> = node
                .get("columns")
                .and_then(|x| x.as_array())
                .map(|a| {
                    a.iter()
                        .map(|c| {
                            if c.is_string() {
                                c.as_str().unwrap_or("").to_string()
                            } else {
                                s_of(c, "title").to_string()
                            }
                        })
                        .collect()
                })
                .unwrap_or_default();
            if titles.is_empty() {
                return;
            }
            // rows 的单元格可以是纯字符串，也可以是 {value, tone}。
            // tone 以前被解析后丢弃，现在真的上色 —— 插件表格里
            // "已完成/失败"这类列终于能和本体一样有颜色。
            let rows: Vec<Vec<(String, String)>> = node
                .get("rows")
                .and_then(|x| x.as_array())
                .map(|a| {
                    a.iter()
                        .map(|r| {
                            r.as_array()
                                .map(|cells| {
                                    cells
                                        .iter()
                                        .map(|c| match c {
                                            Value::String(s) => (s.clone(), String::new()),
                                            other => (
                                                s_of(other, "value").to_string(),
                                                s_of(other, "tone").to_string(),
                                            ),
                                        })
                                        .collect()
                                })
                                .unwrap_or_default()
                        })
                        .collect()
                })
                .unwrap_or_default();
            // 手写表头（列宽均分，插件不参与列宽计算，避免布局失控）
            let n = titles.len();
            let gap = 10.0;
            let avail = ui.available_width();
            let w = ((avail - gap * (n as f32 - 1.0) - 16.0) / n as f32).max(60.0);
            let widths: Vec<f32> = vec![w; n];
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                for t in &titles {
                    adl_ui::widgets::cell(ui, w, |ui| {
                        ui.label(egui::RichText::new(t).small().color(pal().muted));
                    });
                }
            });
            ui.add_space(4.0);
            adl_ui::hairline(ui);
            ui.add_space(4.0);
            for row in rows {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    for (i, cw) in widths.iter().enumerate() {
                        let (v, tone) = row
                            .get(i)
                            .cloned()
                            .unwrap_or_else(|| (String::new(), String::new()));
                        adl_ui::widgets::cell(ui, *cw, |ui| {
                            if tone.is_empty() {
                                adl_ui::truncated(ui, &v, &v);
                            } else {
                                let r = egui::RichText::new(&v).color(tone_color(&tone));
                                ui.add(egui::Label::new(r).truncate()).on_hover_text(&v);
                            }
                        });
                    }
                });
                ui.add_space(4.0);
            }
        }
        "link" => {
            let label = s_of(node, "label");
            let url = s_of(node, "url");
            if url.is_empty() {
                ui.label(label);
            } else {
                ui.hyperlink_to(label, url);
            }
        }
        "toggle" => {
            let label = s_of(node, "label");
            let cur = b_of(node, "value", false);
            let mut b = cur;
            if adl_ui::widgets::checkbox(ui, &mut b, label).changed() {
                if let Some(key) = node.get("setting").and_then(|x| x.as_str()) {
                    out.push(Dispatch::Setting {
                        plugin: plugin.to_string(),
                        key: key.to_string(),
                        value: b.to_string(),
                    });
                }
            }
        }
        "select" => {
            let label = s_of(node, "label");
            let cur = s_of(node, "value").to_string();
            let opts = sa_of(node, "options");
            let mut sel = cur.clone();
            ui.horizontal(|ui| {
                if !label.is_empty() {
                    ui.label(label);
                }
                egui::ComboBox::from_id_salt(format!("{plugin}.{label}"))
                    .width(200.0)
                    .selected_text(sel.clone())
                    .show_ui(ui, |ui| {
                        for o in &opts {
                            ui.selectable_value(&mut sel, o.clone(), o.clone());
                        }
                    });
            });
            if sel != cur {
                if let Some(key) = node.get("setting").and_then(|x| x.as_str()) {
                    out.push(Dispatch::Setting {
                        plugin: plugin.to_string(),
                        key: key.to_string(),
                        value: sel,
                    });
                }
            }
        }
        "input" => {
            // 只读：插件不能往宿主抢焦点，输入类交回本体页面处理
            let label = s_of(node, "label");
            let val = s_of(node, "value");
            ui.horizontal(|ui| {
                if !label.is_empty() {
                    ui.label(label);
                }
                ui.label(egui::RichText::new(val).color(pal().ink));
            });
        }
        "code" => {
            // 等宽只读文本（日志/哈希）。
            //
            // 全站默认关掉了"拖选文字"（见 `Theme::apply`），但哈希、日志、
            // 错误堆栈这类内容用户真的会想复制，所以这里显式放开。
            ui.add(
                egui::Label::new(
                    egui::RichText::new(s_of(node, "value"))
                        .monospace()
                        .small()
                        .color(pal().muted),
                )
                .selectable(true),
            );
        }
        "timestamp" => {
            let v = s_of(node, "value");
            ui.label(egui::RichText::new(v).small().color(pal().muted));
        }
        "copy" => {
            // 一键复制：值本身只读展示（等宽，方便核对哈希/路径），
            // 真正写剪贴板的是宿主 —— 插件拿不到剪贴板 API。
            let v = s_of(node, "value").to_string();
            let label = s_of(node, "label");
            let btn = if label.is_empty() { "复制" } else { label };
            ui.horizontal(|ui| {
                if !v.is_empty() {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(&v)
                                .monospace()
                                .small()
                                .color(pal().muted),
                        )
                        .selectable(true),
                    );
                }
                if ui
                    .add(egui::Button::new(egui::RichText::new(btn).small()).frame(false))
                    .on_hover_text("复制到剪贴板")
                    .clicked()
                {
                    ui.ctx().copy_text(v.clone());
                }
            });
        }
        "spinner" => {
            // 加载中：插件页在等异步结果时给个活物，别让用户以为卡死
            let size = f_of(node, "size").unwrap_or(16.0).clamp(8.0, 48.0) as f32;
            let label = s_of(node, "label");
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new().size(size).color(pal().accent));
                if !label.is_empty() {
                    ui.label(egui::RichText::new(label).color(pal().muted));
                }
            });
        }
        "alert" => {
            // 提示条：底色块 + 左侧细色条，比 badge 更能承载一段话
            let p = pal();
            let tone = s_of(node, "tone");
            let c = tone_color(tone);
            let bg = match tone {
                "danger" | "error" | "failed" => p.err_bg,
                "warn" | "paused" => p.warn_bg,
                _ => p.accent_soft,
            };
            let title = s_of(node, "title");
            let text = s_of(node, "value");
            let resp = egui::Frame::new()
                .fill(bg)
                .corner_radius(egui::CornerRadius::same(8))
                .inner_margin(egui::Margin::symmetric(14, 9))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.vertical(|ui| {
                        if !title.is_empty() {
                            ui.label(egui::RichText::new(title).strong().color(c));
                        }
                        if !text.is_empty() {
                            ui.label(egui::RichText::new(text).color(p.ink));
                        }
                    });
                });
            // 左侧色条画在 Frame 之外，避免和内容抢布局
            let r = resp.response.rect;
            ui.painter().rect_filled(
                egui::Rect::from_min_size(
                    egui::pos2(r.left() + 5.0, r.top() + 8.0),
                    egui::vec2(3.0, (r.height() - 16.0).max(0.0)),
                ),
                egui::CornerRadius::same(2),
                c,
            );
        }
        "collapse" => {
            // 折叠面板：长页面把次要信息收起来
            let t = s_of(node, "title");
            let title = if t.is_empty() { s_of(node, "label") } else { t };
            let open = b_of(node, "open", true);
            let hdr = egui::CollapsingHeader::new(
                egui::RichText::new(title).strong().color(pal().ink),
            )
            .default_open(open)
            .show_background(false)
            .id_salt(format!("{plugin}.collapse.{title}"));
            hdr.show(ui, |ui| {
                if let Some(ch) = node.get("children").and_then(|x| x.as_array()) {
                    for c in ch {
                        render_node(ui, plugin, c, out);
                    }
                }
            });
        }
        "scroll" => {
            // 限高滚动：插件塞长列表时不把整页顶出屏幕
            let h = f_of(node, "maxHeight").unwrap_or(240.0).clamp(40.0, 2000.0) as f32;
            let id = s_of(node, "id");
            let mut sa = egui::ScrollArea::vertical()
                .max_height(h)
                .auto_shrink([false, false]);
            if !id.is_empty() {
                sa = sa.id_salt(format!("{plugin}.scroll.{id}"));
            }
            sa.show(ui, |ui| {
                if let Some(ch) = node.get("children").and_then(|x| x.as_array()) {
                    for c in ch {
                        render_node(ui, plugin, c, out);
                    }
                }
            });
        }
        "steps" => {
            // 步骤条：current 之前的算已完成（实心），当前步用 tone，之后是灰
            let cur = f_of(node, "current").unwrap_or(0.0).max(0.0) as usize;
            let items: Vec<Value> = node
                .get("items")
                .and_then(|x| x.as_array())
                .cloned()
                .unwrap_or_default();
            let p = pal();
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                for (i, it) in items.iter().enumerate() {
                    let (label, tone) = if it.is_string() {
                        (it.as_str().unwrap_or("").to_string(), String::new())
                    } else {
                        (
                            s_of(it, "label").to_string(),
                            s_of(it, "tone").to_string(),
                        )
                    };
                    let c = if i == cur {
                        tone_color(if tone.is_empty() { "accent" } else { tone.as_str() })
                    } else if i < cur {
                        p.accent
                    } else {
                        p.muted
                    };
                    let (rect, _) =
                        ui.allocate_exact_size(egui::vec2(18.0, 18.0), egui::Sense::hover());
                    // 已完成和当前步都是实心圆，靠"当前步多一圈光晕"区分 ——
                    // 否则两步同色，用户看不出走到哪了。
                    if i == cur {
                        ui.painter().circle_filled(rect.center(), 9.0, c.gamma_multiply(0.22));
                    }
                    ui.painter().circle_filled(
                        rect.center(),
                        if i == cur { 7.0 } else { 9.0 },
                        if i <= cur { c } else { p.hair },
                    );
                    if i < cur {
                        // 已完成：手画对勾。simhei 没有 ✓ 的字形，用字体符号会
                        // 渲染成空方块（顶栏图标踩过这个坑）。
                        let ctr = rect.center();
                        let s = 4.2;
                        let stroke = egui::Stroke::new(1.6, egui::Color32::WHITE);
                        ui.painter().line_segment(
                            [
                                egui::pos2(ctr.x - s * 0.9, ctr.y + s * 0.05),
                                egui::pos2(ctr.x - s * 0.2, ctr.y + s * 0.75),
                            ],
                            stroke,
                        );
                        ui.painter().line_segment(
                            [
                                egui::pos2(ctr.x - s * 0.2, ctr.y + s * 0.75),
                                egui::pos2(ctr.x + s * 0.95, ctr.y - s * 0.8),
                            ],
                            stroke,
                        );
                    } else {
                        ui.painter().text(
                            rect.center(),
                            egui::Align2::CENTER_CENTER,
                            format!("{}", i + 1),
                            egui::FontId::proportional(10.0),
                            if i <= cur {
                                egui::Color32::WHITE
                            } else {
                                p.muted
                            },
                        );
                    }
                    if !label.is_empty() {
                        ui.add_space(6.0);
                        ui.label(
                            egui::RichText::new(label)
                                .small()
                                .color(if i <= cur { p.ink } else { p.muted }),
                        );
                        ui.add_space(6.0);
                    }
                    if i + 1 < items.len() {
                        let (lr, _) = ui
                            .allocate_exact_size(egui::vec2(24.0, 18.0), egui::Sense::hover());
                        ui.painter().hline(
                            lr.x_range(),
                            lr.center().y,
                            egui::Stroke::new(1.0, p.hair),
                        );
                    }
                }
            });
        }
        other => {
            // 未知类型：画占位而不是 panic —— 新版插件在旧版宿主上要能降级
            ui.label(
                egui::RichText::new(format!("[{other}]"))
                    .small()
                    .color(pal().muted),
            );
        }
    }
}

// ───────────────────────── 辅助 ─────────────────────────

fn install_cjk_font(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let candidates = [
        "C:/Windows/Fonts/simhei.ttf",
        "C:/Windows/Fonts/Deng.ttf",
        "C:/Windows/Fonts/msyh.ttc",
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
        "/System/Library/Fonts/PingFang.ttc",
        "/System/Library/Fonts/Hiragino Sans GB.ttc",
    ];
    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            // macOS 自己那两套中文字体（PingFang / Hiragino）的行高比
            // Windows 的 simhei 松，而 egui 是按 galley 的**顶部**对齐的，
            // 结果整屏文字看着都往上飘了半个字（用户 m55285「mac版的里面的
            // 字体好像都偏上一点」）。
            //
            // `FontTweak::y_offset_factor` 是"按字号比例下移"（负数上移），
            // 正数 = 往下压。0.06 相当于 12.5 号字下移 0.75px —— 远看正合适，
            // 再多就变成字贴着下边框。
            //
            // 只在 mac 上压：Windows/Linux 现在看着是正的，一起压反而坏了。
            let data = egui::FontData::from_owned(bytes);
            #[cfg(target_os = "macos")]
            let data = data.tweak(egui::FontTweak {
                y_offset_factor: 0.06,
                ..Default::default()
            });
            fonts.font_data.insert("cjk".to_owned(), std::sync::Arc::new(data));
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .insert(0, "cjk".to_owned());
            fonts
                .families
                .entry(egui::FontFamily::Monospace)
                .or_default()
                .push("cjk".to_owned());
            break;
        }
    }
    ctx.set_fonts(fonts);
}

/// 插件声明的、作用于**单个任务**的动作（`[[ui.actions]] place = "task"`）。
///
/// 返回 `(plugin_id, action_id, 按钮文案)`。任务列表的「⋯」菜单和任务详情页
/// 顶栏都用这一份 —— 详情页是用户"看着这个文件"的地方，转码/转 MP4 这类
/// 动作从这里点最自然（用户 m30744 要的 m3u8 直转就走这条路：插件拿任务的
/// URL 交给 ffmpeg 自己拉分片，ADL 不碰分片）。
fn task_actions_for(snapshot: &serde_json::Value, url: &str) -> Vec<(String, String, String)> {
    let ext = url_ext(url);
    snapshot
        .get("actions")
        .and_then(|x| x.as_array())
        .map(|arr| {
            arr.iter()
                .filter(|a| a.get("place").and_then(|x| x.as_str()) == Some("task"))
                // 插件可以声明"这个动作只对这些扩展名有意义"（`[[ui.actions]] ext`）。
                // 转码动作摆在一个 .exe / .zip 任务上只会让人以为点错了（m35514）。
                // 没声明 `ext` 的照旧全都显示，向后兼容老插件。
                .filter(|a| {
                    let want: Vec<&str> = a
                        .get("ext")
                        .and_then(|x| x.as_array())
                        .map(|v| v.iter().filter_map(|e| e.as_str()).collect())
                        .unwrap_or_default();
                    want.is_empty() || want.iter().any(|w| w.eq_ignore_ascii_case(&ext))
                })
                .filter_map(|a| {
                    Some((
                        a.get("plugin")?.as_str()?.to_string(),
                        a.get("id")?.as_str()?.to_string(),
                        a.get("label")?.as_str()?.to_string(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// 从 URL 取小写扩展名（去掉 query / fragment）。`http://x/a.M3U8?t=1` → `m3u8`。
fn url_ext(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or("");
    path.rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default()
}

/// HLS 播放清单的扩展名判断。`url` 可能带 query/fragment，
/// 也可能写成大写（有的站是 `.M3U8`），统一在路径末段上比。
fn is_hls_url(url: &str) -> bool {
    let path = url.split(['?', '#']).next().unwrap_or("");
    let ext = path.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    ext.eq_ignore_ascii_case("m3u8")
}

/// 内置的 m3u8 → MP4 快捷按钮指向哪个插件动作。
///
/// 写死 id 是刻意的：这个按钮是**给 HLS 这个场景**做的（用户 m32060
/// 「在 m3u8 那边添加一个转换 mp4 的按钮」），不是通用的插件动作面板 ——
/// 通用的那一份在「⋯」菜单里，由 `[[ui.actions]]` 自动生成。
const HLS_PLUGIN: &str = "com.kralisxc.media-converter";
const HLS_ACTION: &str = "to-mp4";

fn status_style(status: &str) -> (&'static str, egui::Color32) {    match status {
        "completed" => ("完成", egui::Color32::from_rgb(0x2E, 0x7D, 0x6B)),
        "failed" => ("失败", egui::Color32::from_rgb(0xB0, 0x30, 0x30)),
        "paused" => ("已暂停", egui::Color32::from_rgb(0x8A, 0x6D, 0x1F)),
        // 排队等名额的状态必须看得见：否则用户以为点了没反应。
        "queued" => ("排队中", egui::Color32::from_rgb(0x5E, 0x6D, 0x6B)),
        _ => ("下载中", egui::Color32::from_rgb(0x1F, 0x5F, 0x8A)),
    }
}

/// 任务行/详情页用的状态样式。
///
/// 比 `status_style` 多一档「正在暂停」：点暂停之后引擎要等在跑的线路退到
/// chunk 边界、把位图落盘，这期间任务在内存里仍是 `downloading`（还占着
/// 一个并发名额，也确实还在写盘）。直接显示「下载中」会让用户以为按钮没
/// 生效（用户 m31707 就是在这段时间里又点了一次暂停/继续）。
fn status_style_task(status: &str, stopping: bool) -> (&'static str, egui::Color32) {
    if stopping && status == "downloading" {
        return ("正在暂停", egui::Color32::from_rgb(0x8A, 0x6D, 0x1F));
    }
    status_style(status)
}

/// 顶栏"后台任务"下拉里的一行：状态点 + 文件名 + 进度/大小 + 速度。
///
/// 刻意做得比任务列表松（高约 30px、不带操作按钮）—— 它只是"瞥一眼"的
/// 面板，真正的操作在任务列表页。
/// 任务在界面上的显示名：优先落盘文件名；还没落盘（失败/刚入队）就退到
/// URL 的最后一段（很多失败任务是 0 字节，`path` 为空，直接把整条 URL
/// 当名字会把弹出面板撑得很宽）。
fn display_name(t: &TaskView) -> String {
    if let Some(name) = t
        .path
        .as_deref()
        .and_then(|p| std::path::Path::new(p).file_name())
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
    {
        return name.to_string();
    }
    display_name_of_url(&t.url)
}

/// 从 URL 猜一个显示名：去掉 query/fragment，取最后一段路径。
fn display_name_of_url(url: &str) -> String {
    let no_query = url.split(['?', '#']).next().unwrap_or(url);
    let tail = no_query.trim_end_matches('/');
    let last = tail.rsplit('/').find(|s| !s.is_empty());
    match last {
        Some(s) => s.to_string(),
        None => url.to_string(),
    }
}

/// 从任务的 `.adl` 控制文件读回"已完成哪些片"。
///
/// 返回 `(总片数, 每片是否完成, 正在跑的分片索引)`；返回 `None` 表示
/// 拿不到控制文件（任务刚建立、已完成被清理、或路径还没落盘），
/// 这时详情页只显示一句说明，不画假的图。
///
/// 关键：**下载过程中 `path` 是空的** —— 目标文件名要探测完才知道，
/// 引擎是在拿到响应头之后才定下来的。但控制文件早就写在下载目录里了，
/// 所以这里先用 `path` 试，失败再按 `dir` + URL 扫一遍 `.adl`
/// （和引擎 `find_control_by_url` 同一个思路）。
fn piece_states(t: &TaskView) -> Option<(usize, Vec<bool>, Vec<usize>)> {
    let cf = control_of(t)?;
    let piece_len = cf.piece_length.max(1);
    let pieces = (cf.total.div_ceil(piece_len)).max(1) as usize;
    let bits = hex::decode(&cf.bitfield).ok()?;
    let mut done = vec![false; pieces];
    for (p, slot) in done.iter_mut().enumerate() {
        *slot = bits
            .get(p / 8)
            .map(|b| b & (1 << (p % 8)) != 0)
            .unwrap_or(false);
    }
    // 正在跑的分片：把 `runs` 的字节区间映射到片号。
    let mut active: Vec<usize> = Vec::new();
    for r in &t.runs {
        let first = (r.start / piece_len) as usize;
        let last = (r.end / piece_len) as usize;
        for p in first..=last.min(pieces.saturating_sub(1)) {
            if !active.contains(&p) {
                active.push(p);
            }
        }
    }
    Some((pieces, done, active))
}

/// 找到这个任务对应的控制文件：先按落盘路径，再按下载目录 + URL 扫。
fn control_of(t: &TaskView) -> Option<adl_core::ControlFile> {
    if let Some(p) = t.path.as_ref().filter(|p| !p.is_empty()) {
        if let Ok(Some(cf)) = adl_core::ControlFile::load(std::path::Path::new(p)) {
            return Some(cf);
        }
    }
    let dir = t.dir.as_ref().filter(|d| !d.is_empty())?;
    let rd = std::fs::read_dir(dir).ok()?;
    for e in rd.flatten() {
        let p = e.path();
        if p.extension().and_then(|s| s.to_str()) != Some(adl_core::control::CONTROL_EXT) {
            continue;
        }
        // `.adl` 是 `<目标>.adl`，而 `ControlFile::load` 吃的是目标路径。
        let data = p.with_extension("");
        if let Ok(Some(cf)) = adl_core::ControlFile::load(&data) {
            if cf.url == t.url {
                return Some(cf);
            }
        }
    }
    None
}

/// 画分片热力矩阵：每格一片，绿=完成，橙=正在下载，灰=未开始。
///
/// 分片可能上万（几 GB 的文件），所以列数按可用宽度自适应，
/// 行数 = 向上取整。格子最小 3px，再小就一片糊成一块。
fn piece_matrix(ui: &mut egui::Ui, pieces: usize, done: &[bool], active: &[usize]) {
    let pw = pal();
    let gap = 2.0;
    let avail = ui.available_width();
    // 12px 一格起，最多铺满一行；行数随之变化。
    let cell = 12.0;
    let cols = (((avail + gap) / (cell + gap)).floor() as usize).max(1);
    let rows = pieces.div_ceil(cols);
    let w = cols as f32 * cell + (cols as f32 - 1.0) * gap;
    let h = rows as f32 * cell + (rows as f32 - 1.0) * gap;
    // 太高的矩阵截断到 260px，避免把页面撑得滚不完 —— 但这时只剩
    // "前若干片"，所以下面那句统计仍然报全量。
    let max_h = 260.0;
    let (slot, _) = ui.allocate_exact_size(egui::vec2(w, h.min(max_h)), egui::Sense::hover());
    let clip = slot.intersect(egui::Rect::from_min_size(
        slot.min,
        egui::vec2(w, max_h),
    ));
    let mut pnt = ui.painter().clone();
    pnt.set_clip_rect(pnt.clip_rect().intersect(clip));

    let active_set: std::collections::HashSet<usize> = active.iter().copied().collect();
    for i in 0..pieces {
        let c = i % cols;
        let r = i / cols;
        let x = slot.left() + c as f32 * (cell + gap);
        let y = slot.top() + r as f32 * (cell + gap);
        if y > clip.bottom() {
            break;
        }
        let color = if active_set.contains(&i) {
            pw.warn
        } else if done.get(i).copied().unwrap_or(false) {
            pw.accent
        } else {
            pw.hover_bg
        };
        pnt.rect_filled(
            egui::Rect::from_min_size(egui::pos2(x, y), egui::vec2(cell, cell)),
            egui::CornerRadius::same(2),
            color,
        );
    }
}

fn format_bytes(n: u64) -> String {
    const U: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}

fn format_speed(bps: u64) -> String {
    if bps == 0 {
        "-".to_string()
    } else {
        format!("{}/s", format_bytes(bps))
    }
}

/// 下载历史里的「用时」。
///
/// 和任务行里那个实时耗时不同：那个是秒表，永远在动；这里是**已经结束**的
/// 一次下载花了多久，所以只保留两个有意义的量级 —— 不到一分钟说秒，
/// 超过一分钟说"分:秒"，超过一小时说"时:分"。历史列表一行只有 82 px，
/// 写 "0:00:07" 会挤掉后面的东西。
fn format_elapsed(ms: u64) -> String {
    if ms == 0 {
        return "—".to_string();
    }
    if ms < 1000 {
        return "<1 秒".to_string();
    }
    let secs = (ms + 500) / 1000;
    if secs < 60 {
        format!("{secs} 秒")
    } else if secs < 3600 {
        format!("{}:{:02}", secs / 60, secs % 60)
    } else {
        format!("{}:{:02}", secs / 3600, (secs % 3600) / 60)
    }
}

/// 单位字符串 → 每个单位多少字节；`auto` 返回 0（表示让 `format_speed` 自己挑）。
fn unit_scale_of(unit: &str) -> u32 {
    match unit {
        "B/s" => 1,
        "KB/s" => 1024,
        "MB/s" => 1024 * 1024,
        "GB/s" => 1024 * 1024 * 1024,
        _ => 0, // auto
    }
}

/// 按用户选的单位显示速度。
///
/// 中文"兆字节/秒"读起来别扭，这里统一走 `MB/s` 这类英文单位；
/// `auto` 时退化为自适应（沿用 `format_speed`）。
fn format_speed_unit(bps: u64, unit: &str) -> String {
    if bps == 0 {
        return "0 B/s".to_string();
    }
    match unit_scale_of(unit) {
        0 => format_speed(bps),
        scale => {
            let v = bps as f64 / scale as f64;
            if scale == 1 {
                format!("{bps} B/s")
            } else {
                format!("{v:.1} {}", unit)
            }
        }
    }
}

// ───────────────────────── 与后端交互（复用原有逻辑） ─────────────────────────

/// 把上次标记为"卸载"的插件目录真正删掉，然后清空标记。
///
/// 在 `App::new` 里调用：那时插件还没被加载进 `PluginHooks`，
/// 删目录不会踩到正在执行它的 QuickJS 线程。
///
/// 删不掉的（被占用 / 权限）保留标记，下次启动再试 —— 宁可多留一轮，
/// 也不要静默把标记丢掉、让插件变成"半卸载"状态。
fn run_pending_uninstall(gui: &Arc<Gui>) {
    let (ids, root) = {
        let cfg = gui.cfg.lock().unwrap();
        if cfg.pending_uninstall.is_empty() {
            return;
        }
        (cfg.pending_uninstall.clone(), plugins_root())
    };
    let Some(root) = root else {
        return;
    };

    let mut still: Vec<String> = Vec::new();
    let mut gone: Vec<String> = Vec::new();
    for id in ids {
        // 目录名不一定等于插件 id（manifest 里 id 和文件夹名可以不一样），
        // 所以扫一遍目录、按各自的 plugin.toml 里的 id 匹配。
        let dir = find_plugin_dir(&root, &id).unwrap_or_else(|| root.join(&id));
        if !dir.exists() {
            // 目录本来就不在了：标记也该清掉，否则它会在 `pending_uninstall`
            // 里越攒越多，插件市场那边还会一直把它算进「已安装」。
            gone.push(id);
            continue;
        }
        if let Err(e) = std::fs::remove_dir_all(&dir) {
            eprintln!("[plugin] 删除插件目录失败 {}: {e}", dir.display());
            still.push(id);
        } else {
            gone.push(id);
        }
    }

    let mut cfg = gui.cfg.lock().unwrap();
    cfg.pending_uninstall = still;
    // 🔴 目录删掉了，`cfg.plugins` 里那条开关记录也必须一起删。
    //
    // 插件市场的「已安装」判据是"磁盘上有目录" ∪ `cfg.plugins` 的键。目录
    // 已经没了、键还留着的话，那一行会永远显示「已安装」、按钮永远不出现
    // —— 用户 m43272 报的「删除插件后重启还是已安装的」就是这个。
    for id in &gone {
        cfg.plugins.remove(id);
    }
    let _ = cfg.save();
}

/// 配置里记着、但磁盘上已经没有对应目录的插件，把记录清掉。
///
/// 三种情况会留下这种"幽灵记录"：
///   1. 用户在资源管理器里直接删了插件目录（最常见，也是 m43272 报的那个）；
///   2. 卸载标记打完、目录删成功了，但写配置那一步失败；
///   3. 老版本留下的、`cfg.plugins` 里塞过的 id。
///
/// 不清的后果是插件市场那一行永远显示「已安装」、安装按钮永远不出现 ——
/// 因为「已安装」的判据是「磁盘上有目录」∪「`cfg.plugins` 里有键」。
///
/// 只清**用户自己装的**（内置插件的 id 不在 `plugins_root` 下，也不该被清）。
fn prune_missing_plugins(gui: &Arc<Gui>) {
    let Some(root) = plugins_root() else {
        return;
    };
    let mut cfg = gui.cfg.lock().unwrap();
    if cfg.plugins.is_empty() {
        return;
    }
    let on_disk: Vec<String> = {
        let Ok(rd) = std::fs::read_dir(&root) else {
            return;
        };
        let mut v = Vec::new();
        for e in rd.flatten() {
            let mf = e.path().join(adl_plugin::MANIFEST_FILE);
            if let Ok(m) = adl_plugin::Manifest::load(&mf) {
                v.push(m.id);
            }
        }
        v
    };
    let before = cfg.plugins.len();
    cfg.plugins.retain(|id, _| {
        // 内置插件（`com.adl.*`）本来就没有目录，不能按"磁盘上没有"清掉。
        if adl_builtin::CATALOG.iter().any(|b| b.id == id) {
            return true;
        }
        on_disk.iter().any(|d| d == id)
    });
    if cfg.plugins.len() != before {
        let _ = cfg.save();
    }
}

/// 在插件根目录里按 manifest 的 id 找对应文件夹。
fn find_plugin_dir(root: &std::path::Path, id: &str) -> Option<PathBuf> {
    let rd = std::fs::read_dir(root).ok()?;
    for e in rd.flatten() {
        let dir = e.path();
        if !dir.is_dir() {
            continue;
        }
        let mf = dir.join(adl_plugin::MANIFEST_FILE);
        if !mf.is_file() {
            continue;
        }
        if let Ok(m) = adl_plugin::Manifest::load(&mf) {
            if m.id == id {
                return Some(dir);
            }
        }
    }
    None
}

/// 内置插件（`adl-builtin`）发通知的出口。
///
/// 为什么不直接让 `build_hooks` 闭包捕获 `Arc<Gui>`：`build_hooks(&cfg)` 在
/// `App::new` 里就被调用了，那时 `Gui` 还在构造中；而且重建钩子的地方有六处
/// （插件页、终端页、设置保存…），每处都传一遍 `Gui` 纯属重复。
///
/// 这里用进程级 `OnceLock`：`main()` 起来后设一次，之后任何一次 `build_hooks`
/// 造出来的 `BuiltinHooks` 都接到同一条通道上。
static BUILTIN_NOTIFY: std::sync::OnceLock<adl_builtin::NotifyFn> =
    std::sync::OnceLock::new();

fn builtin_notify() -> Option<adl_builtin::NotifyFn> {
    BUILTIN_NOTIFY.get().cloned()
}

/// 重建整条钩子链：内置（Rust 原生）+ 用户插件（QuickJS）。
///
/// 内置那四个的行为不再是 `plugins/` 下的 JS（用户 m32088/m32176），
/// 它们的开关仍然走 `Config.plugins`（键就是 `com.adl.*` 那四个 id），
/// 所以"插件页关掉自动并发"这条路径没变，只是执行体换了。
fn build_hooks(cfg: &Config) -> Arc<hooks_all::GuiHooks> {
    let mode = if cfg.mode_trusted() { Mode::Trusted } else { Mode::Safe };
    // 插件启动前就把已保存的设置快照交给 host API；之后每次保存设置也会
    // 更新这份快照，插件里的 adl.settings.get 才能读到真实用户值。
    adl_plugin::hostapi::set_settings_values(load_plugin_settings());
    let plugins = match plugins_root() {
        Some(dir) if dir.is_dir() => {
            let all = adl_plugin::load_dir(&dir, mode);
            let kept: Vec<_> = all
                .into_iter()
                // 当前系统上跑不了的插件**根本不加载**（用户 m53827：「如果用
                // 不了为啥不给他禁用掉」）。原先只是给它挂一个红徽章，插件照常
                // 加载、hook 照常挂上去 —— 界面上写着"不支持当前系统"，实际上
                // 它每次都参与下载流程，跑到 ffmpeg 那一步才失败，用户看到的是
                // 一个莫名其妙的错误而不是"这个插件在这台机器上用不了"。
                //
                // 不加载比加载后过滤 hook 更彻底：QuickJS 运行时都不建，内存和
                // 启动时间都省了。
                .filter(|p| p.manifest.platform_ok())
                // 缺省值取清单里的 enabled_by_default：示例插件写 false，
                // 免得和一个文件的两条"下载完成"叠在一起（用户 m12538）。
                .filter(|p| {
                    let d = p.manifest.enabled_by_default;
                    cfg.plugin_enabled_or(&p.id, d)
                })
                .collect();
            Arc::new(PluginHooks::new(kept))
        }
        _ => Arc::new(PluginHooks::new(Vec::new())),
    };
    // 「转换插件在不在」要问的是**真正加载进来的**那一份，不是磁盘上有没有
    // 目录 —— 用户把插件关掉了，媒体守卫就该重新开口提醒（否则他会以为
    // 关掉插件不影响，结果拿到一个没声音的 mp4）。
    //
    // 还要再问一句"它现在能不能干活"：安全模式下它只被加载、没被放行，
    // 动作照样跑不了，对用户来说和没装是一回事。
    // 「转换插件在不在」只看**装没装**，不看放没放行（用户 m38685）。
    //
    // 早先这里是 `contains && (trusted || granted)`：安全模式下装好了、只是
    // 还没点过允许，就当成"不在"——于是「新建下载」窗照样弹「还差一步」，
    // 用户明明已经装好了转换器（m38623/m38685 连着问了两次）。
    //
    // 允许那一步本来就该在**真要转的时候**问（`run_action` 会弹确认框），
    // 不该拦在下载之前。守卫因此只在"压根没装"时说话。
    let converter_installed = plugins.contains(HLS_PLUGIN);
    let converter_present = converter_installed;

    let builtin = adl_builtin::BuiltinHooks::from_flags(
        cfg.plugin_enabled_or("com.adl.auto-concurrency", true),
        cfg.plugin_enabled_or("com.adl.block-html", true),
        cfg.plugin_enabled_or("com.adl.ua-fixer", true),
        cfg.plugin_enabled_or("com.adl.notify-on-complete", false),
        cfg.plugin_enabled_or("com.adl.media-guard", true),
    )
    .with_converter(converter_present)
    .with_converter_installed(converter_installed);
    // 完成通知的出口是进程级的（见 `BUILTIN_NOTIFY`）；还没设好就先空着，
    // 通知这一步会自己跳过，不影响其它几个行为。
    let builtin = match builtin_notify() {
        Some(f) => builtin.with_notify(f),
        None => builtin,
    };

    Arc::new(hooks_all::GuiHooks::new(builtin, plugins))
}

fn plugin_settings_dir() -> PathBuf {
    adl_app::config::app_data_dir().join("plugin-settings")
}

fn load_plugin_settings() -> adl_plugin::ui::SettingsValues {
    let mut out = BTreeMap::new();
    if let Ok(rd) = std::fs::read_dir(plugin_settings_dir()) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            let Some(id) = p.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let Ok(txt) = std::fs::read_to_string(&p) else {
                continue;
            };
            let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&txt) else {
                continue;
            };
            let mut inner = BTreeMap::new();
            for (k, v) in map {
                let sv = match v {
                    Value::String(s) => s,
                    other => other.to_string(),
                };
                inner.insert(k, sv);
            }
            out.insert(id.to_string(), inner);
        }
    }
    out
}

fn save_plugin_setting(plugin: &str, key: &str, value: &str) -> Result<(), String> {
    let dir = plugin_settings_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join(format!("{plugin}.json"));
    let mut map: BTreeMap<String, Value> = if let Ok(t) = std::fs::read_to_string(&path) {
        serde_json::from_str(&t).unwrap_or_default()
    } else {
        BTreeMap::new()
    };
    map.insert(key.to_string(), Value::String(value.to_string()));
    let txt = serde_json::to_string_pretty(&map).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, txt).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
    Ok(())
}

pub(crate) fn gui_snapshot(gui: &Arc<Gui>) -> Value {
    let tasks = gui.tasks.lock().unwrap();
    let arr: Vec<Value> = tasks
        .iter()
        .map(|t| {
            json!({
                "id": t.id,
                "url": t.url,
                "status": t.status,
                "completed": t.completed,
                "total": t.total,
                "speed": t.speed,
                "path": t.path,
                "error": t.error,
            })
        })
        .collect();
    json!(arr)
}

/// 从非 UI 线程往消息中心塞一条通知（界面每帧取走并弹 toast）。
///
/// 和下载任务、插件走同一条通道；`api_server` 用它把"浏览器接管失败"
/// 报给桌面端 —— 扩展那边的 `console.warn` 用户是看不到的。
pub(crate) fn push_notice(gui: &Arc<Gui>, level: notice::Level, title: String, body: String) {
    if let Ok(mut q) = gui.pending_notices.lock() {
        q.push((level, title, body));
    }
}

fn settings_json(cfg: &Config) -> Value {
    json!({
        "dir": cfg.dir,
        "connections": cfg.connections,
        "limit": cfg.limit,
        "limit_unit": cfg.limit_unit,
        "proxy": cfg.proxy,
        "mode": cfg.mode,
        "http1": cfg.http1,
        "user_agent": cfg.user_agent,
        "max_concurrent_tasks": cfg.max_concurrent_tasks,
        "check_update": cfg.check_update,
        "update_api": cfg.update_api,
        "mirror_prefixes": cfg.mirror_prefixes,
        "market_url": cfg.market_url,
        "auto_start": cfg.auto_start,
        "show_on_auto_start": cfg.show_on_auto_start,
        "close_action": cfg.close_action,
        "browser_port": cfg.browser_port,
        "browser_send_cookies": cfg.browser_send_cookies,
        "browser_min_mb": cfg.browser_min_mb,
        "browser_notify_fail": cfg.browser_notify_fail,
        "browser_allow_launch": cfg.browser_allow_launch,
        "browser_confirm_first": cfg.browser_confirm_first,
        "delete_files_choice": match cfg.delete_files_choice {
            None => Value::Null,
            Some(b) => json!(b),
        },
        "ui_zoom": cfg.ui_zoom,
        "renderer": cfg.renderer,
        "renderer_choice": cfg.renderer_choice(),
    })
}

fn set_settings(gui: &Arc<Gui>, args: &Value) -> Result<Value, String> {
    let mut cfg = gui.cfg.lock().unwrap();
    if let Some(d) = args.get("dir").and_then(|x| x.as_str()) {
        cfg.dir = d.to_string();
    }
    if let Some(c) = args.get("connections").and_then(|x| x.as_u64()) {
        cfg.connections = adl_core::clamp_concurrency(c as usize);
    }
    if let Some(l) = args.get("limit").and_then(|x| x.as_u64()) {
        cfg.limit = l;
    }
    if let Some(p) = args.get("proxy").and_then(|x| x.as_str()) {
        cfg.proxy = p.to_string();
    }
    if let Some(m) = args.get("mode").and_then(|x| x.as_str()) {
        let want_trusted = m.eq_ignore_ascii_case("trusted");
        // 从信任模式退回安全模式 = 把之前「允许并继续」放行的插件全部收回。
        //
        // 只改 `cfg.mode` 是假的：`HostCtx.allowed()` 是
        // `mode.trusted() || granted`，而 `granted` 是进程级的，用户点过
        // 一次「允许」之后就一直有效。不收回的话，切回安全模式后那些
        // 需要 exec/fs 的按钮和开关照样能用（用户 m34668 明确要求
        // "自动关闭且无法使用"）。
        //
        // 反过来（安全 → 信任）不用做任何事：`mode` 一变，所有插件立刻
        // 通过 `allowed()`，放行的那点状态就无所谓了。
        if !want_trusted {
            adl_plugin::hostapi::revoke_all();
        }
        // 🔴 先落 `mode` 再重建钩子：`build_hooks` 是拿 `cfg.mode_trusted()`
        // 去算 `converter_present` 的，顺序反了会拿旧值（退回安全模式却
        // 仍认为插件能干活），守卫继续闭嘴。
        cfg.mode = if want_trusted { "trusted".into() } else { "safe".into() };
        if !want_trusted {
            // 撤销放行之后「转换插件能不能干活」也变了，重建一次钩子。
            *gui.hooks.lock().unwrap() = build_hooks(&cfg);
        }
    }
    if let Some(h) = args.get("http1").and_then(|x| x.as_bool()) {
        cfg.http1 = h;
    }
    // 空字符串表示"用内置默认 UA"，不是"没有 UA" —— 引擎侧
    // `user_agent_opt()` 会把空串当 None，再退回默认 Chrome 串。
    if let Some(ua) = args.get("user_agent").and_then(|x| x.as_str()) {
        cfg.user_agent = ua.trim().to_string();
    }
    if let Some(n) = args.get("max_concurrent_tasks").and_then(|x| x.as_u64()) {
        cfg.max_concurrent_tasks = (n as usize).clamp(1, 16);
    }
    if let Some(b) = args.get("check_update").and_then(|x| x.as_bool()) {
        cfg.check_update = b;
    }
    // ── 换源（用户 m41579）──
    // 空串 = 回到内置官方源，这是配置层的约定，不是"清空配置"。
    if let Some(u) = args.get("update_api").and_then(|x| x.as_str()) {
        cfg.update_api = u.trim().to_string();
    }
    if let Some(arr) = args.get("mirror_prefixes").and_then(|x| x.as_array()) {
        cfg.mirror_prefixes = arr
            .iter()
            .filter_map(|x| x.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
    }
    if let Some(u) = args.get("market_url").and_then(|x| x.as_str()) {
        cfg.market_url = u.trim().to_string();
    }
    // 注意：这里只记下用户的意愿，真正的动作（写/删注册表 Run 项）由
    // 调用方 `do_save_settings` 做 —— 因为 `set_settings` 也走命令行/API，
    // 而命令行改配置不该悄悄动注册表。
    if let Some(b) = args.get("auto_start").and_then(|x| x.as_bool()) {
        cfg.auto_start = b;
    }
    if let Some(b) = args.get("show_on_auto_start").and_then(|x| x.as_bool()) {
        cfg.show_on_auto_start = b;
    }
    if let Some(a) = args.get("close_action").and_then(|x| x.as_str()) {
        cfg.close_action = a.to_string();
    }
    if let Some(u) = args.get("limit_unit").and_then(|x| x.as_str()) {
        cfg.limit_unit = u.to_string();
    }
    // ── 浏览器接管 ──
    // 端口改成 0 没意义，直接拒绝比绑到随机端口再让扩展猜好。
    if let Some(p) = args.get("browser_port").and_then(|x| x.as_u64()) {
        if p > 0 && p < 65536 {
            cfg.browser_port = p as u16;
        }
    }
    if let Some(b) = args.get("browser_send_cookies").and_then(|x| x.as_bool()) {
        cfg.browser_send_cookies = b;
    }
    if let Some(m) = args.get("browser_min_mb").and_then(|x| x.as_u64()) {
        cfg.browser_min_mb = m.min(1024 * 64);
    }
    if let Some(b) = args.get("browser_notify_fail").and_then(|x| x.as_bool()) {
        cfg.browser_notify_fail = b;
    }
    if let Some(b) = args.get("browser_allow_launch").and_then(|x| x.as_bool()) {
        cfg.browser_allow_launch = b;
    }
    if let Some(b) = args.get("browser_confirm_first").and_then(|x| x.as_bool()) {
        cfg.browser_confirm_first = b;
    }
    // 删除是否含本地文件的三态：显式传 null = 回到"每次询问"。
    //
    // `args.get(..)` 拿到 `Some(Value::Null)` 时 `as_bool()` 是 None，
    // 所以这里必须**先判断键存不存在**，再看值是不是 null。
    if args.get("delete_files_choice").is_some() {
        cfg.delete_files_choice = match args.get("delete_files_choice") {
            Some(Value::Bool(b)) => Some(*b),
            _ => None,
        };
    }
    // 界面缩放：0 = 跟随系统；非有限值当 0；别的一律夹进 0.5–3.0。
    if let Some(z) = args.get("ui_zoom").and_then(|x| x.as_f64()) {
        let z = z as f32;
        cfg.ui_zoom = if !z.is_finite() || z <= 0.0 { 0.0 } else { z.clamp(0.5, 3.0) };
    }
    // 渲染后端：`""`/`"glow"` = 正常模式，`"wgpu"`/`"vulkan"` = 安全启动。
    // 认不出来的值一律存成空串 —— 一个拼写错误不该把软件永久卡在安全模式。
    if let Some(r) = args.get("renderer").and_then(|x| x.as_str()) {
        cfg.renderer = match r.trim().to_ascii_lowercase().as_str() {
            "wgpu" | "vulkan" => "wgpu".to_string(),
            _ => String::new(),
        };
    }
    cfg.save().map_err(|e| format!("保存配置失败: {e}"))?;
    let snapshot = settings_json(&cfg);
    let new_cfg = cfg.clone();
    drop(cfg);
    *gui.hooks.lock().unwrap() = build_hooks(&new_cfg);
    Ok(snapshot)
}


// ───────────────────────── 入口 ─────────────────────────

/// 画图标像素：圆角方块 + 中间一个向下的箭头。
///
/// 早先这里画的是**全不透明**的方块：alpha 恒 `0xFF`、从边到边铺满，于是
/// 在托盘里就是一块纯色方砖 —— 用户报的"托盘还没有"，一半原因就是这个
/// 形状根本看不出是个图标，另一半是下面 `build_tray` 把错误 `.ok()` 掉了，
/// 就算注册失败界面上也毫无提示。
///
/// 现在按圆角矩形的符号距离场算覆盖率：圆角外是真透明（`alpha = 0`），
/// 边缘留 1px 抗锯齿。托盘图标在 100% 缩放下实际只有 16×16，圆角给到 7
/// 大了会糊成一个点，小了又和方砖没区别 —— 所以各尺寸都按边长比例算，
/// 16、32、64 看起来才是同一个图标。
fn icon_rgba(size: u32) -> Vec<u8> {
    let n = size as f32;
    let half = n * 0.5;
    // 以下比例都从 32×32 的调参值折算而来，见函数上方注释。
    let r = n * 0.21875;
    let stem_hw = n * 0.08125;
    let stem_top = -n * 0.21875;
    let stem_bot = n * 0.03125;
    let head_top = n * 0.015625;
    let head_bot = n * 0.25;

    // 底色用主题的青绿（#2E7D6B），箭头用白 —— 深色/浅色任务栏上都看得清。
    const BG: [f32; 3] = [0x2E as f32, 0x7D as f32, 0x6B as f32];
    const FG: [f32; 3] = [0xF2 as f32, 0xF7 as f32, 0xF6 as f32];

    let mut rgba = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            // 像素中心，坐标系原点在图标正中。
            let px = x as f32 + 0.5 - half;
            let py = y as f32 + 0.5 - half;

            // 圆角矩形 SDF：到"内缩 r 的矩形"的距离再减 r。
            let qx = (px.abs() - (half - r)).max(0.0);
            let qy = (py.abs() - (half - r)).max(0.0);
            let d_rect = (qx * qx + qy * qy).sqrt() - r;
            let cover = (0.5 - d_rect).clamp(0.0, 1.0);
            if cover <= 0.0 {
                rgba.extend_from_slice(&[0, 0, 0, 0]);
                continue;
            }

            // 箭头 = 竖杆 + 三角头（两者取并集，即 SDF 取 min）。
            let d_stem = (px.abs() - stem_hw).max(stem_top - py).max(py - stem_bot);
            let head_hw = ((head_bot - py) * 0.95).max(0.0);
            let d_head = (px.abs() - head_hw).max(head_top - py).max(py - head_bot);
            let d_arrow = d_stem.min(d_head);
            let arrow = (0.5 - d_arrow).clamp(0.0, 1.0);

            let mut rgb = [0u8; 3];
            for i in 0..3 {
                rgb[i] = (BG[i] + (FG[i] - BG[i]) * arrow).round() as u8;
            }
            rgba.extend_from_slice(&[rgb[0], rgb[1], rgb[2], (cover * 255.0).round() as u8]);
        }
    }
    rgba
}

/// 托盘用的 32×32 图标。
fn make_icon() -> Option<Icon> {
    Icon::from_rgba(icon_rgba(32), 32, 32).ok()
}

/// 窗口图标（任务栏 / Alt+Tab 用）。
///
/// 和托盘图标同一套几何，但画大一点：`with_icon` 给的是原图，系统按需缩放，
/// 32×32 直接放大到 150% 缩放的任务栏会发虚，给 64×64 更稳。
pub(crate) fn make_window_icon() -> egui::IconData {
    let size = 64;
    egui::IconData {
        rgba: icon_rgba(size),
        width: size,
        height: size,
    }
}

/// 新建下载小窗第一次出现时的摆放位置：屏幕正中，多个窗按 id 错开一点，
/// 免得三个窗完全重叠成一个。
///
/// 拿不到 `monitor_size`（Wayland / 首帧）时返回 `None`，让系统自己决定。
fn centered_pos(ctx: &egui::Context, w: f32, h: f32, seq: u64) -> Option<egui::Pos2> {
    ctx.input(|i| {
        let monitor = i.viewport().monitor_size?;
        if monitor.x <= 1.0 || monitor.y <= 1.0 {
            return None;
        }
        // 每多开一个窗往下右各挪 26px，最多错开 4 层，再多就回到原点重叠。
        let step = 26.0 * (seq % 5) as f32;
        let x = ((monitor.x - w) * 0.5 + step).max(0.0);
        let y = ((monitor.y - h) * 0.5 - 40.0 + step).max(0.0);
        Some(egui::pos2(x, y))
    })
}

/// 确认图标是不是真的进了任务栏。
///
/// 🔴 以前这里用 `TrayIcon::rect()` 当判据，那是**错的**：`rect()` 内部走
/// `Shell_NotifyIconGetRect`，而图标被折叠进「溢出区」（任务栏那个 `^`
/// 后面）时它会直接返 `E_FAIL`，于是注册明明成功却被判成失败 —— 接着
/// `build_tray` 把刚建好的实例丢掉（`Drop` 会 `NIM_DELETE` 把图标删掉），
/// 再建一个无 GUID 的，用户永远看不到图标。
///
/// 换成 `set_tooltip`：它走 `NIM_MODIFY`，图标没登记时必然返回
/// `os error 5 (拒绝访问)`，登记了就一定成功，跟图标摆在哪无关。
///
/// 只在 Windows 上需要：macOS 的 `NSStatusItem` 建出来就在菜单栏，没有
/// 「注册成功与否」这件事；而且 macOS 的 `set_tooltip` 走
/// `NSStatusBarButton.setToolTip`，**永远成功**，拿它当判据等于恒真。
#[cfg(windows)]
fn tray_registered(t: &TrayIcon) -> Result<(), String> {
    t.set_tooltip(Some("ADL 下载器"))
        .map_err(|e| format!("{e}"))
}

fn build_tray() -> (Option<TrayIcon>, String) {
    // macOS：菜单栏图标，一次性建好就行。
    //
    // 没有 Windows 那套"GUID 身份 / 溢出区 / 完整性级别"的问题 ——
    // `NSStatusItem` 建出来就在菜单栏上，也不存在"注册失败"的第二条路。
    // 顺便说一句为什么不调 `set_icon_as_template(true)`：模板图只看 alpha
    // 通道，我们的图标是"整块实心圆角方块 + 白色箭头"，转成模板会变成
    // 一坨纯黑方块，箭头完全看不见。
    #[cfg(target_os = "macos")]
    {
        return match build_tray_inner(false) {
            Some(t) => {
                logfile::log("[tray] 菜单栏图标已创建");
                (Some(t), "已创建（显示在菜单栏）".to_string())
            }
            None => (
                None,
                "创建失败，托盘不可用（详细原因见 data/startup.log）".to_string(),
            ),
        };
    }

    // 先按"带 GUID"建一次：GUID 能让 Windows 记住用户把图标摆在溢出区还是
    // 钉在任务栏上。注册不上才退回不带 GUID 的老式 `hWnd + uID` 身份 ——
    // 宁可下次启动图标归回溢出区，也不要干脆没有图标。
    //
    // 顺便把结论返回给界面：用户 m22507 报"没有托盘"，而 release 版没有
    // 控制台、stderr 全丢，界面上又什么都不说 —— 只能在日志里找。现在
    // 设置页直接显示这一行状态。
    #[cfg(not(target_os = "macos"))]
    return build_tray_windows();
}

#[cfg(not(target_os = "macos"))]
fn build_tray_windows() -> (Option<TrayIcon>, String) {
    match build_tray_inner(true) {
        Some(t) => match tray_registered(&t) {
            Ok(()) => {
                logfile::log("[tray] 托盘图标已注册（GUID 身份）");
                return (Some(t), "已注册（固定在任务栏的位置会被记住）".to_string());
            }
            Err(e) => {
                logfile::log(&format!("[tray] GUID 身份没注册上（{e}），改试老式身份"));
                // 先 drop，让它的 NIM_DELETE 把残留清掉，再建第二个。
            }
        },
        None => logfile::log("[tray] GUID 身份创建失败，改试老式身份"),
    }
    match build_tray_inner(false) {
        Some(t) => {
            match tray_registered(&t) {
                Ok(()) => {
                    // 注册成功但 rect() 仍可能问不到位置（在溢出区里），
                    // 这条只作参考，不当失败判据。
                    let where_at = match t.rect() {
                        Some(_) => "任务栏可见",
                        None => "可能在溢出区（点任务栏的 ^ 看看）",
                    };
                    logfile::log(&format!("[tray] 托盘图标已注册（hWnd + uID 身份，{where_at}）"));
                    (Some(t), format!("已注册（{where_at}）"))
                }
                Err(e) => {
                    // 真正注册失败最常见的原因是本进程跑在 Low 完整性级别
                    // （目录带了 Low 完整性标签，子进程会继承；沙箱/受限令牌
                    // 同理）：那种情况下 Shell_NotifyIconW 直接返回 FALSE + 5。
                    // 把原始错误和当前完整性级别一起写出来，别让用户猜。
                    let il = platform::integrity_level();
                    logfile::log(&format!(
                        "[tray] 托盘图标没能注册到任务栏（{e}，当前完整性级别 {il}）"
                    ));
                    (
                        Some(t),
                        format!("没注册上：{e}（当前 {il}；Low 会被系统拒绝，见 data/startup.log）"),
                    )
                }
            }
        }
        None => (
            None,
            "创建失败，托盘不可用（详细原因见 data/startup.log）".to_string(),
        ),
    }
}

fn build_tray_inner(use_guid: bool) -> Option<TrayIcon> {
    let menu = Menu::new();
    let show = MenuItem::with_id("show", "显示主界面", true, None);
    // 用户 m43272：「托盘右键菜单加一个退出并重启的按钮」。
    // 场景就是插件卸载：标记打上了，但目录要等下次启动才删 —— 与其让用户
    // 自己去任务管理器结束进程，不如给一个"现在就重启"的入口。
    let restart = MenuItem::with_id("restart", "退出并重启", true, None);
    let quit = MenuItem::with_id("quit", "退出", true, None);
    let _ = menu.append(&show);
    let _ = menu.append(&restart);
    let _ = menu.append(&quit);
    let mut b = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        // 🔴 `tray-icon` 默认把左键和右键**都**绑到菜单上
        // （`menu_on_left_click: true` / `menu_on_right_click: true`），
        // 所以不关掉的话单击、双击都会弹菜单。用户 m23062 要的是
        // 左键双击唤醒窗口、右键弹菜单、左键单击没反应。
        .with_menu_on_left_click(false)
        .with_tooltip("ADL 下载器");
    if use_guid {
        // 固定身份：Windows 用 GUID 记住"固定到任务栏 / 收进溢出区"。
        // 不给 GUID 时身份是「exe 路径 + 进程序号」，每次启动都是新图标，
        // 用户把它拖出溢出区之后下次启动又回去了。
        b = b.with_guid(TRAY_GUID);
    }
    if let Some(ic) = make_icon() {
        b = b.with_icon(ic);
    }
    match b.build() {
        Ok(t) => Some(t),
        Err(e) => {
            // 以前这里是 `.ok()`：注册失败静默返回 None，界面上完全看不出
            // 托盘没起来。至少留一行日志，排查时能知道是这一步挂的。
            logfile::log(&format!("[tray] 托盘图标创建失败（use_guid={use_guid}）: {e}"));
            None
        }
    }
}

/// 把 panic 信息写进 `data/panic.log`。
///
/// 为什么值得单独一个文件：`[profile.release]` 是 `panic = "abort"` +
/// `strip = true`，崩了之后 Windows 只留一条 `0xc0000409`（以及一个
/// 毫无意义的模块内偏移），源码位置、消息、甚至"是不是 Rust panic"
/// 都无从得知。有了这个钩子，下一次崩溃能直接读到文件和行号。
///
/// 追加而不是截断：连着崩几次时，前面那次往往才是真因（后面可能是
/// 恢复流程里的次生问题）。
fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let where_ = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "未知位置".to_string());
        // `payload` 是 `&(dyn Any + Send)`，绝大多数 panic 都是 &str 或 String。
        let what = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "（消息不是字符串）".to_string()
        };
        // 线程名能区分"主线程（画界面）"和"后台任务/插件线程"。
        let thread = std::thread::current();
        let tname = thread.name().unwrap_or("未命名").to_string();
        let text = format!(
            "=== panic {} ===\n线程: {tname}\n位置: {where_}\n消息: {what}\n",
            adl_app::history::now_unix()
        );
        let path = adl_app::config::app_data_dir().join("panic.log");
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            use std::io::Write;
            let _ = f.write_all(text.as_bytes());
            let _ = f.flush();
        }
        // 顺手也往 startup.log 记一行：用户只会想到发这个文件。
        logfile::log(&format!("[panic] {where_} — {what}"));
        // 默认钩子还会打一遍到 stderr（release 下没人看），保留它不影响。
    }));
}

/// 安装后的第一次正常启动：默认请求一次管理员（UAC）；拒绝或失败则保持当前
/// 中等权限继续，不再打扰。之后固定按调用者令牌运行：普通双击=中权限，
/// 「以管理员身份运行」=高权限。自动更新重启带 `--wait-lock`，直接跳过。
fn maybe_first_run_admin() {
    #[cfg(windows)]
    {
        if std::env::var_os("ADL_NO_FIRST_RUN_ELEVATE").is_some() {
            return;
        }
        let args: Vec<String> = std::env::args().skip(1).collect();
        if args.iter().any(|a| a == "--wait-lock" || a == "--elevated") {
            return;
        }
        let marker = adl_app::config::app_data_dir().join("first_run_admin_prompted");
        if marker.exists() {
            // 被外壳/受限父进程降到 Low 时设置与托盘 API 会大面积失败：即使
            // 首次询问已经做过，也再尝试恢复权限；拒绝则留在当前权限并写日志。
            if platform::is_low_integrity() {
                logfile::log("[privilege] 当前是 Low 完整性，尝试以管理员重新启动");
                if platform::relaunch_elevated(&args) {
                    std::process::exit(0);
                }
                logfile::log("[privilege] 未授予管理员；Low 下部分设置/托盘功能可能不可用");
            }
            return;
        }
        // 已经是管理员：只记下"已询问过"，下次普通启动不再提。
        if platform::is_elevated_process() {
            let _ = std::fs::write(&marker, "already-elevated\n");
            return;
        }
        // 先落标记再请求：即使提升后的新进程/用户取消，也不会形成 UAC 循环。
        if std::fs::write(&marker, "prompted\n").is_err() {
            logfile::log("[privilege] 无法写首次运行标记，跳过管理员请求");
            return;
        }
        logfile::log("[privilege] 首次运行：默认请求管理员权限（推荐）；拒绝则按中等权限继续");
        if platform::relaunch_elevated(&args) {
            logfile::log("[privilege] 已启动提升后的进程，首次启动进程退出");
            std::process::exit(0);
        }
        logfile::log("[privilege] 未授予管理员，继续以当前权限运行（之后不再自动请求管理员）");
    }
    #[cfg(not(windows))]
    {
        let _ = ();
    }
}

fn main() -> eframe::Result {
    // 原生消息宿主模式要先判、先分流：它和主程序共用一个 exe，但绝不能
    // 走主程序那套（建窗口 / 建托盘 / 抢单实例锁 / 截断 startup.log）。
    //
    // 🔴 浏览器的调用方式没法传参数：清单里 `path` 只能指向一个 exe，Chromium
    //    自己会追加**扩展的 origin**作为第一个参数（Windows/Linux 都是这样）。
    //    所以真正的判据是"第一个参数是个扩展 origin"，`--native-host` 只是
    //    手工调试用的显式入口。少了这一条，宿主会被当成第二个实例唤醒主程序
    //    然后退出，扩展那边只看到
    //    `Error when communicating with the native messaging host.`
    let first_arg = std::env::args().nth(1).unwrap_or_default();
    let native_host_mode = first_arg == "--native-host"
        || first_arg.starts_with("chrome-extension://")
        || first_arg.starts_with("moz-extension://");
    if native_host_mode {
        // 宿主写自己的日志文件：`startup.log` 是主程序的，被宿主截断会让
        // "扩展为什么连不上"这类问题两边都查不到。
        logfile::init_host();
        std::process::exit(native_host::run());
    }

    // 日志最先初始化：release 版没有控制台，eprintln 全丢。写一份到
    // data/startup.log，用户报"没有托盘图标"时能直接看是哪一步挂的。
    logfile::init();
    logfile::log("main 开始");

    // panic 落盘：release 带 `panic = "abort"`、又开了 `strip`，进程一崩
    // 什么痕迹都不留 —— 用户报"崩溃"时我们连是哪一行都不知道（`0xc0000409`
    // 只说明是 abort，不含任何代码信息）。
    //
    // 钩子必须在 `panic = "abort"` 下也能写：abort 之前会先跑钩子，所以
    // 这一行信息是唯一的现场。单独开一个文件、追加，不截断 startup.log。
    install_panic_hook();
    // 完整性级别：`Shell_NotifyIconW` 只在 Medium 及以上才肯登记图标，
    // Low 完整性（沙箱、受限令牌）下恒定失败且错误码是 5。先记下来，
    // 免得以后又把"环境限制"当成"代码 bug"查半天。
    logfile::log(&format!("进程完整性级别: {}", platform::integrity_level()));

    // 权限策略：第一次在全新数据目录运行（安装后首次启动）默认请求一次管理员；
    // 用户拒绝 UAC 就以当前中等权限继续，之后不再重复请求。平时双击按 Windows
    // 默认令牌（通常 Medium）运行；右键「以管理员身份运行」或从已提升终端启动
    // 则保持 High。自动更新带 --wait-lock 重启，不触发这一次询问。
    maybe_first_run_admin();

    // 单实例：已有实例则唤醒它并退出。
    //
    // 🔴 自动更新时不能用这条路。`swap_and_spawn` 是"换好文件 → 立刻拉起新
    // 进程"，而旧进程这时**还活着**（它收到 Ok 之后才走关闭流程，中间还要
    // 存配置、销毁托盘）。新进程抢先抢锁必然拿到 `None`，于是把自己当成
    // "第二个实例"唤醒旧进程然后退出 —— 而旧进程正忙着退出，谁也不管这条
    // 唤醒。结果就是用户点完「重启并安装」，程序整个消失。
    //
    // 所以更新拉起的那个进程带 `--wait-lock`：等旧进程真正放手（窗口关掉、
    // 互斥量释放）再拿锁。最多等 15 秒，超时说明旧进程卡住了，照常唤醒退出。
    let wait_lock = std::env::args().any(|a| a == "--wait-lock");
    let mut single = platform::acquire_single_instance();
    if single.is_none() && wait_lock {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(120));
            single = platform::acquire_single_instance();
            if single.is_some() {
                logfile::log("等到了旧实例退出，单实例锁已拿到（自动更新）");
                break;
            }
        }
    }
    let Some(_single) = single else {
        logfile::log("已有实例在运行，唤醒它并退出（本次不建窗口、不建托盘）");
        platform::signal_existing_instance();
        return Ok(());
    };
    logfile::log("单实例锁已拿到");

    // 上一次自动更新留下的 `<exe>.old`：那一刻它还是正在运行的旧程序，
    // Windows 不让删；现在跑的是新 exe，可以清了。
    update::cleanup_old();

    let cfg = Config::load();

    // 上次是不是没走完退出流程（崩溃 / 被结束 / 卡死后强杀）。
    //
    // 用户 m42187 定的规矩：正常用 glow（省内存），一旦崩过就先用 wgpu 起来、
    // 再问用户要不要就这么继续用。所以这里拿到标记之后**只在本来打算用
    // glow 时**才切安全模式 —— 用户已经在用 wgpu 了还崩，再问一遍没有意义。
    let crashed = boot::take_crash_flag();
    let recovered = crashed && cfg.renderer_choice() != "wgpu";
    if crashed {
        logfile::log(if recovered {
            "[boot] 上次没有正常退出，本次先进安全模式（wgpu）"
        } else {
            "[boot] 上次没有正常退出，但当前已在安全模式，照常启动"
        });
    }

    // adl:// 协议：浏览器扩展靠它把 ADL 拉起来（用户 m24107）。
    // 写失败了不影响使用，只是"没开 ADL 时点下载不会自动拉起"，说一声就行。
    if !platform::url_scheme_registered() {
        match platform::register_url_scheme() {
            Ok(()) => logfile::log("[browser] 已注册 adl:// 协议"),
            Err(e) => logfile::log(&format!("[browser] 注册 adl:// 协议失败: {e}")),
        }
    }

    // 光注册协议还不够：Chromium 系每次从网页拉起外部程序都会弹
    // 「此站点正在尝试打开 ADL 下载器」，而且不提供"记住"。
    // 用户 m30744 报的就是这个。Edge 策略可以按来源放行，见
    // `platform::register_edge_autolaunch` 的注释。写失败只影响"会不会多问一句"。
    match platform::register_edge_autolaunch(EDGE_EXT_IDS) {
        Ok(()) => logfile::log("[browser] 已允许扩展免确认拉起 adl://"),
        Err(e) => logfile::log(&format!("[browser] 写 Edge 自动放行策略失败: {e}")),
    }

    // 上面那条策略在多数机器上写不进去（`HKCU\Software\Policies` 常被 ACL
    // 锁成只读，本机就是），所以真正的主力是 native messaging：扩展直接和
    // 这个 exe 开管道，压根不经过协议对话框。
    //
    // 注册项要逐家写（`HKCU\Software\<厂商>\NativeMessagingHosts\`）：每套
    // Chromium 内核的浏览器只认自己那一项。用户 m53167 问的"不用 Edge 的
    // 默认浏览器怎么接管"，答案就在这儿 —— 装了 Chrome / Brave 且设成默认
    // 浏览器的人，也得能接上。registry 写法见 `platform::register_native_host`。
    match platform::register_native_host(native_host::HOST_NAME) {
        Ok(()) => logfile::log("[browser] 原生消息宿主已注册（已装的 Chromium 系浏览器都认）"),
        Err(e) => logfile::log(&format!("[browser] 注册原生消息宿主失败: {e}")),
    }
    let gui = Arc::new(Gui {
        tasks: Mutex::new(Vec::new()),
        next_id: AtomicU64::new(1),
        task_rev: AtomicU64::new(0),
        rt: tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("构建 tokio 运行时失败"),
        cfg: Mutex::new(cfg.clone()),
        hooks: Mutex::new(build_hooks(&cfg)),
        pending_notices: Mutex::new(Vec::new()),
        pending_prefill: Mutex::new(Vec::new()),
        pending_grant: Mutex::new(Vec::new()),
        api_port: AtomicU64::new(0),
        job_progress: Mutex::new(std::collections::BTreeMap::new()),
        resolving: Mutex::new(std::collections::HashSet::new()),
    });

    // 插件线程调 `adl.notify()` 时往 pending_notices 里塞，界面每帧取走。
    // 插件跑在各自的 OS 线程上，拿不到 `App`，只能走这个通道。
    {
        let g = gui.clone();
        adl_plugin::hostapi::set_notify_sink(Some(std::sync::Arc::new(
            move |plugin: &str, title: &str, body: &str| {
                if let Ok(mut q) = g.pending_notices.lock() {
                    q.push((
                        notice::Level::Info,
                        if title.is_empty() {
                            format!("插件 {plugin}")
                        } else {
                            title.to_string()
                        },
                        body.to_string(),
                    ));
                }
            },
        )));
    }

    // 内置插件的「完成通知」出口（见 `BUILTIN_NOTIFY`）。
    // 必须在这里设：`Gui` 还没构造完时 `build_hooks` 就拿不到 `Arc<Gui>`，
    // 所以先把出口挂上，再把钩子链重建一次，让早先那份也带上 notify。
    {
        let g = gui.clone();
        let sink: adl_builtin::NotifyFn = std::sync::Arc::new(
            move |title: &str, body: &str| {
                if let Ok(mut q) = g.pending_notices.lock() {
                    q.push((notice::Level::Ok, title.to_string(), body.to_string()));
                }
            },
        );
        let _ = BUILTIN_NOTIFY.set(sink);
        let cfg_now = gui.cfg.lock().unwrap().clone();
        let rebuilt = build_hooks(&cfg_now);
        *gui.hooks.lock().unwrap() = rebuilt;
    }

    // 插件跑外部程序（目前只有媒体转换的 ffmpeg）时的进度出口。
    //
    // 和上面两个 sink 一样是进程级：插件在自己的 OS 线程里同步 `exec`，
    // 宿主边读 stdout 边把比例推过来，这里只负责记进 `job_progress`，
    // 界面每帧取走画在任务页顶部（用户 m34152 第 2 条）。
    {
        let g = gui.clone();
        adl_plugin::hostapi::set_progress_sink(Some(std::sync::Arc::new(
            move |plugin: &str, title: &str, frac: f32, detail: &str| {
                let key = format!("{plugin}\u{1}{title}");
                if let Ok(mut m) = g.job_progress.lock() {
                    // `f32::NAN` 是"删掉这个插件的条目"的哨兵（见
                    // `hostapi::clear_progress`）：动作结束时插件线程会调它，
                    // 免得进度条停在 100% 和结果通知各说各话。
                    if frac.is_nan() {
                        m.retain(|k, _| !k.starts_with(&format!("{plugin}\u{1}")));
                        return;
                    }
                    m.insert(key, (frac.clamp(0.0, 1.0), detail.to_string(), Instant::now()));
                }
            },
        )));
    }

    // 浏览器接管用的本地 API（与 UI 同进程共享状态）
    //
    // 端口优先取环境变量（测试用），否则取配置里的 `browser_port`；
    // 两者都是 17800 时不额外绑定发现端口。
    let api_port = std::env::var("ADL_API_PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| gui.cfg.lock().unwrap().browser_port);
    match api_server::start(gui.clone(), api_port) {
        Ok(p) => {
            // 界面显示真实端口：17800 被占时会顺延，按首选值显示会误导。
            gui.api_port.store(p as u64, Ordering::Relaxed);
            logfile::log(&format!("[api] 浏览器接管 API 监听 127.0.0.1:{p}"))
        }
        Err(e) => logfile::log(&format!("[api] 启动失败: {e}")),
    }

    // 把上次退出时的任务表读回来。未完成的（含上次还在下的、排队的、
    // 用户手动暂停的）一律转成 queued 交给队列按上限慢慢拉起 ——
    // 开机一次拉起十几条会把刚连上的网络打满（用户 m18583）。
    // 已完成/失败的照原样进列表，方便直接「打开文件所在位置」。
    let restored = restore_tasks(&gui);
    if restored > 0 {
        eprintln!("[tasks] 从 tasks.json 恢复了 {restored} 条任务");
    }

    // 休眠 / 唤醒
    let suspend = Arc::new(AtomicBool::new(false));
    let resume = Arc::new(AtomicBool::new(false));
    {
        let s = suspend.clone();
        let r = resume.clone();
        let _ = platform::register_power(move |ev| match ev {
            platform::PowerEvent::Suspend => s.store(true, Ordering::SeqCst),
            platform::PowerEvent::Resume => r.store(true, Ordering::SeqCst),
            platform::PowerEvent::Other => {}
        });
    }

    // 第二实例唤醒
    let wake = Arc::new(AtomicBool::new(false));
    {
        let w = wake.clone();
        platform::spawn_wakeup_listener(move || w.store(true, Ordering::SeqCst));
    }

    // 渲染后端选择：正常模式 glow（省内存）/ 安全启动 wgpu（DX12，内存大但不卡）。
    //
    // 🔴 用户 m42151 / m42187 定的策略：
    // - **默认 glow**。同一份界面 glow 私有工作集 75 MB，wgpu 282 MB，差的
    //   那 200 MB 全是 Intel DX12 驱动 DLL（`igc64.dll` 55.6 MB、
    //   `igd12dxva64.dll` 48.9 MB …），不是我们的代码。
    // - **崩过一次就自动上 wgpu**，并在界面上问用户要不要继续（见
    //   `boot::take_crash_flag` 与 `App::show_safe_boot_modal`）。
    //   原因：glow 走的 `ig11icd64.dll`（31.0.101.2125）会以 `c0000005`
    //   访问违例随机崩掉整个进程，表现是窗口卡住、"程序未响应"然后进程消失
    //   （用户 m35151，事件日志 11/27 与 12/02 各一次）。
    // - `ADL_RENDERER` 环境变量仍然优先，排查问题不必改配置。
    let choice = cfg.renderer_choice();
    // 🔴 这里以前只看 `choice`，`recovered` 算出来就没人用 —— 于是崩溃之后
    // 弹出「这次已经用安全启动起来」，实际跑的还是 glow，一崩再崩（用户
    // m45223）。恢复模式必须真的换后端。
    let want_wgpu = recovered || choice == "wgpu";
    let renderer = if want_wgpu {
        // 实测：本机 wgpu 自动选后端会优先拿到 Vulkan，而 Intel Vulkan 驱动在
        // 远程/无独显会话下 swapchain 会在数秒内静默崩溃；DX12 稳定。所以
        // 未显式指定 WGPU_BACKEND 时，Windows 上默认走 dx12。
        if cfg!(windows) && std::env::var_os("WGPU_BACKEND").is_none() {
            std::env::set_var("WGPU_BACKEND", "dx12");
        }
        eframe::Renderer::Wgpu
    } else {
        eframe::Renderer::Glow
    };
    eprintln!("[gui] 渲染后端: {:?}", renderer);

    let opts = eframe::NativeOptions {
        renderer,
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1040.0, 700.0])
            // 最小尺寸要兜住任务页那一整条工具条（搜索框 220 + 筛选 96 +
            // 排序 104 + 条数 + 全选/反选 + 右侧全部暂停/全部继续）。
            // 原来的 760×520 能把窗口拖到工具条开始互相压字（用户 m32072
            // 的截图就是这样：右边两个按钮被裁掉一半）。
            .with_min_inner_size([1000.0, 640.0])
            .with_title("ADL 下载器")
            // 任务栏 / Alt+Tab 的窗口图标。exe 文件本身的图标在 PE 资源里
            // （assets/adl.rc，由 build.rs 编译进去），两者是分开的两处。
            // macOS 上图标由 Info.plist 的 CFBundleIconFile 决定，不用这个。
            .with_icon(make_window_icon())
            // 关掉系统标题栏，自己画（见 App::titlebar）。
            // 代价：系统不再提供边缘缩放，八向热区由 resize_borders() 铺。
            //
            // 🔴 macOS 例外，**保留系统标题栏**：
            //   1. `ViewportCommand::BeginResize` 在 macOS 上是
            //      `NotSupported`（winit 的 `drag_resize_window` 直接返回
            //      `Err`），自绘无边窗口拖不出可缩放的手感，还得自己写一套
            //      NSEvent 逻辑；
            //   2. 红黄绿三个按钮是 Mac 用户的肌肉记忆，重画成方块按钮既不像
            //      也用不了（全屏/绿色按钮的行为跟 Windows 的最大化不一样）；
            //   3. 有标题栏才能双击标题栏走系统的"缩放"，那是 Mac 上的惯例。
            // 🔴 这里是 `cfg!(target_os = "macos")`，不是 `cfg!(windows)`。
            //
            // 曾经写成 `cfg!(windows)`，正好反过来：Windows 上取 true → 系统标题栏
            // 和自绘的并排出现（用户 m53887 截图里上面两排一模一样的「— ▢ ✕」），
            // macOS 上取 false → 无边框、方块直角、红黄绿三个键连同系统圆角一起
            // 消失（用户 m53827 报的「窗口是方的没有圆角」「还是没用最小化关闭」）。
            // 判定条件要的是「mac 保留系统标题栏」，那就直接拿 mac 判断。
            .with_decorations(cfg!(target_os = "macos")),
        ..Default::default()
    };

    // 🔴 macOS 上光 `with_decorations(true)` 还是**看不到**红黄绿三个键。
    //
    // `egui-winit` 把这三个 `Option<bool>` 用 `unwrap_or(true)` 取反后传给
    // winit（`egui-winit-0.37.0/src/lib.rs:2459-2462`）：
    //   `with_title_hidden(!title_shown.unwrap_or(true))`            → 默认隐藏标题
    //   `with_titlebar_buttons_hidden(!buttons_shown.unwrap_or(true))` → 默认隐藏三键
    //   `with_titlebar_transparent(!titlebar_shown.unwrap_or(true))`  → 默认透明
    // 我们不设 = None = 把标题、三键、标题栏底色全关掉。用户 m51768 报的
    // "没有最大化/最小化/关闭按钮"就是这么来的 —— 窗口有标题栏，但标题栏是
    // 透明的、按钮是隐藏的，看着像一块空白。
    //
    // 所以必须显式把这三项都设成 true。`ViewportBuilder` 是链式的，只能在
    // 构造之后另起一次赋值；`with_*` 返回 Self，重新绑定即可。
    #[cfg(target_os = "macos")]
    let opts = {
        let mut o = opts;
        o.viewport = o
            .viewport
            .with_titlebar_shown(true)
            .with_titlebar_buttons_shown(true)
            .with_title_shown(true)
            // 标题栏不透明、内容区从标题栏下方开始，才是 Mac 应用的样子。
            // 设成 true 会变成"内容铺到标题栏底下"，那需要我们自己给左上角
            // 让出三键的位置，还没做。
            .with_fullsize_content_view(false)
            .with_has_shadow(true);
        o
    };
    let gui2 = gui.clone();
    logfile::log(&format!(
        "数据目录: {}",
        adl_app::config::app_data_dir().display()
    ));
    logfile::log(&format!(
        "插件目录: {}",
        plugins_root().map(|p| p.display().to_string()).unwrap_or_else(|| "（无）".into())
    ));
    let (tray, tray_status) = build_tray();
    logfile::log(&format!("[tray] {tray_status}"));
    eframe::run_native(
        "ADL",
        opts,
        Box::new(move |cc| {
            Ok(Box::new(App::new(
                cc,
                gui2,
                wake,
                suspend,
                resume,
                tray,
                tray_status,
                recovered,
                if want_wgpu { "wgpu" } else { "glow" },
            )))
        }),
    )
}
