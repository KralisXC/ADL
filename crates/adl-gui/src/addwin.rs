//! 「新建下载」= 每个下载一个**独立小窗**（IDM 那种），不再是主窗口里的居中弹窗。
//!
//! 用户 m27046：
//! 「我想我们下载东西会多点好几次就是每次弹窗都是一个新建下载（不是固定一个
//!   窗口，是可拖动的多个窗口，就如同 idm）这个新建下载可以优化一下，不用这么
//!   大，而且可以显示下载的文件和名字那些的（先提前发一个过去获取文件名字那些
//!   的然后显示到我们这边新建下载，其他的 user-agent 那些可以塞到新建下载的
//!   高级选项就是开一个手风琴的那种，点开就展开显示里面的设置，每一个都是
//!   单独的）。」
//!
//! 所以这里做三件事：
//! 1. **真窗口**：走 `egui::Context::show_viewport_immediate` 开操作系统窗口，
//!    自带标题栏（能拖、能被任务栏单独切换），`with_always_on_top` 让它压住浏览器
//!    —— 之前是主窗口里的 Modal，主窗口在后台时弹出来用户根本看不见。
//! 2. **先探测再显示**：窗口一出现就发一个 `Range: bytes=0-0` 的探测请求，
//!    把 `Content-Disposition` / URL 末段解析出的文件名和总大小显示出来，
//!    不用等下载开始才知道自己在下什么。
//! 3. **高级选项手风琴**：UA / Referer / Cookie / 目录默认折起来，房子小、字少；
//!    点开才展开。
//!
//! 每个窗口的字段全是自己的（`AddWin`），所以同时开三个互不干扰 —— 用户可能
//! 一次点好几个下载。

use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui;
use serde_json::{json, Value};

use crate::Gui;

/// 小窗宽度（逻辑像素）。窗口整体按"一张固定大小的卡片"来做，
/// 用户只能拖动位置、不能拉伸 —— 所以他 m27685 说的"固定大小的卡片"。
pub const WIN_W: f32 = 440.0;
/// 高级选项收起时的高度。
pub const COLLAPSED_H: f32 = 320.0;
/// 高级选项展开时的高度（四个输入框 + 一句 hint）。
pub const EXPANDED_H: f32 = 520.0;
/// 黄条（"还差一步才能用"）出现时额外需要的高度。
///
/// 窗口是固定两档的卡片（用户 m27685），黄条不是浮层而是真的占位置，
/// 所以必须把这一截加进目标高度里 —— 否则它会把底部的「开始下载」挤出
/// 可视区，用户看得见提示却点不到按钮。
pub const BAR_EXTRA_H: f32 = 66.0;
/// 放行卡片占的高度。比黄条高（多一段标题 + 指定对象 + 两个按钮）。
pub const GRANT_EXTRA_H: f32 = 132.0;
/// 窗口允许长到的最大高度（展开档 + 高的那条）。
pub const MAX_H: f32 = EXPANDED_H + GRANT_EXTRA_H;

/// 探测结果（窗口里显示"文件名 + 大小"）。
#[derive(Debug, Clone, Default)]
pub struct ProbeOut {
    /// 解析出来的文件名（Content-Disposition 优先，其次 URL 末段）。
    pub name: Option<String>,
    /// 总字节数；`None` = 服务器没给（chunked）。
    pub total: Option<u64>,
    /// 支不支持 Range（能不能多连接）。
    pub ranges: bool,
    /// 失败原因（只有 `Err` 才有）。
    pub error: Option<String>,
}

/// 画在一个「新建下载」窗里的放行确认卡片。
///
/// 早先放行框是主窗口的模态框（`show_grant_modal`），而这扇窗是另一个独立
/// OS 窗口 —— 用户看到的是**两扇窗轮流抢置顶**：小窗刚压上来、主窗为了
/// 弹框又被抬起来，来回闪（用户 m49516）。视频站这条链路的放行请求本来就
/// 是这扇窗引起的，问题在哪扇窗就在哪扇窗里问，不再来回搬窗口。
pub struct GrantView {
    /// 插件显示名
    pub name: String,
    /// 大标题：这次要干什么
    pub title: String,
    /// 具体对象（文件名/视频名），可为空
    pub what: String,
    /// 它要什么能力，人话
    pub why: String,
    /// 哪个插件要放行（`hostapi::grant` 按它记）。
    pub(crate) plugin: String,
    /// 解析请求的 key —— 放行之后要把这次解析补上，得知道回填哪扇窗。
    pub(crate) key: String,
    /// 解析请求的原始参数（放行后重跑要用）。
    pub(crate) spec: serde_json::Value,
    /// 解析请求的 UA。
    pub(crate) ua: String,
}

/// 一个「新建下载」小窗的全部状态。
pub struct AddWin {
    pub id: u64,
    pub url: String,
    pub out: String,
    pub dir: String,
    pub ua: String,
    pub referer: String,
    pub cookies: String,
    /// 配套音频轨（音视频分离时才有）。只读字段，不在窗口里
    /// 让用户改 —— 它是扩展解析出来的，用户能改的只有文件名和目录。
    pub audio: String,
    /// 同一个下载请求的稳定标识（该类站点是 `page:<vid>`，其它站点为空串）。
    ///
    /// 「先弹窗、后解析」全靠它把第二包数据填回**同一个**窗口：这类站点要连着
    /// 问十来次接口和 CDN 节点才拿得到能下的地址（用户 m38046：「点了要等
    /// 这么久才能弹窗出来」），这期间地址根本不存在、更不会稳定，按 URL
    /// 匹配对不上。
    pub key: String,
    /// 地址还在解析中：窗口已经出来了，但还不能开始下载。
    pub resolving: bool,
    /// 解析失败/放弃时的一句话（解析成功则为空串）。
    pub note: String,
    /// 有值 = 这一帧要在窗里画放行卡片（`GrantView`）。
    pub grant: Option<GrantView>,
    /// 高级选项手风琴展开没有。
    pub advanced: bool,
    /// 探测进度。
    pub probe: ProbeOut,
    pub probing: bool,
    pub probe_rx: Option<Receiver<ProbeOut>>,
    /// 上一次地址变更的时刻，用来做输入防抖（停止输入 ~700ms 才去探测）。
    pub last_edit: Instant,
    /// 上一次已探测过的地址，避免同一地址反复探测。
    pub probed_url: String,
    /// 目录选择框的接收端（和设置页那套一样，模态对话框必须丢子线程）。
    pub pick_rx: Option<Receiver<Option<std::path::PathBuf>>>,
    /// 第一次画要保持置顶+激活，之后不再反复抢焦点。
    pub activated: bool,
    /// 已经开着的窗口又被同一个下载请求命中 —— 下一帧重新激活并提到前面
    /// （用户 m27046 那套「点了没反应就多点几下」会连发同一个地址，
    /// 不能只把新字段塞进去、窗口却还压在浏览器后面）。
    pub reactivated: bool,
    /// 上一次已经把窗口高度设成多少（`0.0` = 还没设过）。
    ///
    /// 只在目标高度变化的那一帧发一次 `InnerSize`。
    /// 🔴 早先是"内容比窗口高就长高、只增不减"，结果展开高级选项再收起来，
    /// 窗口永远停在展开时的高度（用户 m27685 报的）。现在窗口是
    /// **固定几档的卡片**，每个方向都精确落到目标高度。
    pub size_for: f32,
    /// 到这个时刻之前一直保持"置顶 + 抢焦点"，到点立刻降回去。
    ///
    /// 用户 m28371：「第一次弹出来的的时候置顶（就是点下载的时候），后面可以
    /// 不用强制置顶，现在好像又一个小问题就是不会置顶」。只靠
    /// `with_active(true)` 不够 —— Windows 有前台锁，刚创建的窗口抢不到前台；
    /// winit 的 `focus_window()` 要用模拟 Alt 键绕过前台锁，可那时窗口往往还
    /// 没 visible，第一帧就落空了。所以开头这一小段用**窗口层置顶**兜住。
    pub focus_until: Option<Instant>,
    /// 是否已经发过"降回 Normal"那条命令（只发一次，不每帧刷）。
    pub demoted: bool,
}

impl AddWin {
    /// 用户手动点「+ 新建下载」时开一个空窗口。
    pub fn empty(id: u64) -> Self {
        Self {
            id,
            url: String::new(),
            out: String::new(),
            dir: String::new(),
            ua: String::new(),
            referer: String::new(),
            cookies: String::new(),
            audio: String::new(),
            key: String::new(),
            resolving: false,
            note: String::new(),
            grant: None,
            advanced: false,
            probe: ProbeOut::default(),
            probing: false,
            probe_rx: None,
            last_edit: Instant::now(),
            probed_url: String::new(),
            pick_rx: None,
            activated: false,
            reactivated: false,
            size_for: 0.0,
            focus_until: None,
            demoted: false,
        }
    }

    /// 浏览器接管带过来的预填窗口：地址/目录/UA/Referer/Cookie 都是现成的。
    pub fn from_prefill(id: u64, p: crate::Prefill) -> Self {
        let mut w = Self::empty(id);
        w.url = p.url;
        w.out = p.out;
        w.dir = p.dir;
        w.ua = p.user_agent;
        w.referer = p.referer;
        w.cookies = p.cookies;
        w.audio = p.audio;
        w.key = p.key;
        w.note = p.note;
        // 扩展先发一包「占位」让窗口立刻出来，地址留空、标成解析中；
        // 解析完再发一包同 key 的把真地址填进来（见 `Prefill::defer`）。
        w.resolving = w.url.trim().is_empty();
        w
    }

    /// 窗口标题：带上文件名，任务栏里能分辨是哪一条。
    pub fn title(&self) -> String {
        let name = if !self.out.trim().is_empty() {
            self.out.trim().to_string()
        } else if let Some(n) = &self.probe.name {
            n.clone()
        } else {
            display_name_of_url(&self.url)
        };
        if name.is_empty() {
            "新建下载 - ADL".to_string()
        } else {
            format!("新建下载 - {name} - ADL")
        }
    }

    fn needs_probe(&self) -> bool {
        let u = self.url.trim();
        !u.is_empty()
            && !self.resolving
            && !self.probing
            && self.probe_key() != self.probed_url
            && (u.starts_with("http://") || u.starts_with("https://"))
    }

    /// 决定"要不要重新探测"的钥匙：地址 + Referer + Cookie。
    ///
    /// 只比地址不够 —— 用户先把 Referer 补上、再回来点"重新探测"时，
    /// 地址没变但能拿到的结果完全不同（站点不带 Referer 就是 403）。
    fn probe_key(&self) -> String {
        format!(
            "{}\u{1}{}\u{1}{}",
            self.url.trim(),
            self.referer.trim(),
            self.cookies.trim()
        )
    }
}

/// 从 URL 猜显示名（和主窗口 `display_name_of_url` 同一逻辑，那边是私有的）。
pub fn display_name_of_url(url: &str) -> String {
    // 先交给核心那套「路径末段有扩展名才算数，否则看查询参数」的猜测
    // （用户 m45223：`/ueditorupload/read?fileOriName=xxx.pdf` 这种链路
    // 以前会显示成 `read`，浏览器却能显示真名）。
    if let Some(n) = adl_core::path::guess_name_from_url_str(url) {
        return n;
    }
    let no_query = url.split(['?', '#']).next().unwrap_or(url);
    let tail = no_query.trim_end_matches('/');
    let last = tail.rsplit('/').find(|s| !s.is_empty());
    match last {
        Some(s) => adl_core::path::percent_decode(s),
        None => String::new(),
    }
}

/// 在一个「新建下载」小窗里点出来的动作。窗口画完由主循环执行，
/// 因为真正入队要碰 `Gui`（不能在小窗闭包里借）。
pub enum WinAction {
    /// 用户点了「开始下载」。
    Start,
    /// 用户关掉了窗口 / 点了取消。
    Cancel,
    /// 用户点了黄条上的「去插件市场安装」。
    ///
    /// 单独立一个动作而不是自己在这里改 `App.tab`：`draw` 是自由函数，
    /// 只借得到 `&mut AddWin`，跳页面要碰 `App`（和其它动作一样由主循环执行）。
    OpenMarket,
    /// 用户在窗口里的放行卡片上点了「允许并继续」。
    Allow,
    /// 用户点了「不允许」。
    Deny,
}

/// 在子线程里探测 URL（拿文件名 + 大小）。
///
/// 为什么用 `gui.rt`：探测是异步的，主 UI 线程不能 await；而 tokio runtime
/// 已经在 `Gui` 里建好了。结果通过 mpsc 回传，窗口每帧 `try_recv` 一下。
///
/// 🔴 必须把 `referer` / `cookies` 一起带过去：不少站点（它们的 CDN 就是）
/// 不带 Referer 直接回 403，探测失败就等于「文件信息获取不到」——
/// 而真正下载的时候 worker 是带的。预探测和真下载必须用同一套请求头，
/// 否则窗口上显示"获取文件信息失败"，点开始却又能下，自相矛盾。
pub fn spawn_probe(
    gui: &Arc<Gui>,
    url: String,
    referer: String,
    cookies: String,
) -> Receiver<ProbeOut> {
    let (tx, rx) = std::sync::mpsc::channel();
    let cfg = gui.cfg.lock().unwrap().clone();
    gui.rt.spawn(async move {
        let out = probe_once(&cfg, &url, &referer, &cookies).await;
        let _ = tx.send(out);
    });
    rx
}

async fn probe_once(
    cfg: &adl_app::config::Config,
    url: &str,
    referer: &str,
    cookies: &str,
) -> ProbeOut {
    let ua = if cfg.user_agent.trim().is_empty() {
        adl_core::http::DEFAULT_UA
    } else {
        cfg.user_agent.as_str()
    };
    let proxy = if cfg.proxy.trim().is_empty() {
        None
    } else {
        Some(cfg.proxy.as_str())
    };
    let client = match adl_core::http::build_client(ua, cfg.http1, proxy) {
        Ok(c) => c,
        Err(e) => {
            return ProbeOut {
                error: Some(e.to_string()),
                ..Default::default()
            }
        }
    };
    // Cookie 与 Referer 走 header 传，不塞成 `Cookie:` 字符串 —— 引擎那边
    // `DownloadOptions.headers` 也是这么处理的，两条路径的行为要一致。
    let mut extra: Vec<(String, String)> = Vec::new();
    if !cookies.trim().is_empty() {
        extra.push(("Cookie".to_string(), cookies.trim().to_string()));
    }
    match adl_core::probe::probe_with(&client, url, Some(referer), &extra).await {
        Ok((p, meta)) => {
            // 文件名优先级：Content-Disposition > URL 末段。
            // 和引擎 `resolve_out_name` 的候选顺序保持一致，否则窗口上显示的
            // 名字和真正落盘的名字会对不上。
            let name = meta
                .content_disposition
                .as_deref()
                .and_then(adl_core::path::filename_from_content_disposition)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    let n = display_name_of_url(url);
                    if n.is_empty() {
                        None
                    } else {
                        Some(adl_core::path::sanitize_name(&n))
                    }
                });
            ProbeOut {
                name,
                total: p.total(),
                ranges: p.supports_ranges(),
                error: None,
            }
        }
        Err(e) => ProbeOut {
            // 探测失败不该拦住用户 —— 有些站点对 Range 探测返回 403，
            // 但正常 GET 能下。只把原因写在窗口里当提示。
            error: Some(e.to_string()),
            ..Default::default()
        },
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

/// 画一个小窗的全部内容。
///
/// 抽成自由函数（不借 `self`）是为了能在 `show_viewport_immediate` 的 `FnMut`
/// 闭包里安全地拿到 `&mut AddWin` —— 闭包同时还要 `&Arc<Gui>` 去发探测请求，
/// 借 `&mut App` 会撞借用检查。
pub fn draw(
    ui: &mut egui::Ui,
    w: &mut AddWin,
    gui: &Arc<Gui>,
    ctx: &egui::Context,
) -> Option<WinAction> {
    let th = adl_ui::Theme::get();
    let pal = th.palette;
    let mut action: Option<WinAction> = None;
    // 黄条这一帧画没画 —— 画了窗口就得高一截（在闭包外声明，闭包外算高度）。
    let mut bar_shown = false;

    ui.set_opacity(1.0);

    // 🔴 独立 viewport 是**新的原生窗口**，主窗口那套面板/框架一个都没有，
    // 不自己铺底就是 eframe 的默认清屏色 `rgba(12,12,12,180)` —— 深色，
    // `ink` 的深字直接看不见（第一版实测就是这样，整个窗口像块黑板）。
    // 所以第一件事是整块刷成本主题的 `pal.bg`，再在四边留白里排控件。
    let full = ui.max_rect();
    // 圆角 + 描边跟主窗口的 `shell_frame` 一个调子，看起来像一张卡片。
    ui.painter().rect_filled(
        full,
        egui::CornerRadius::same(10),
        pal.bg,
    );
    ui.painter().rect_stroke(
        full.shrink(0.5),
        egui::CornerRadius::same(10),
        egui::Stroke::new(1.0, pal.line),
        egui::StrokeKind::Inside,
    );

    // ── 自绘标题栏（用户 m27685：不要 Windows 那套标题，只留一个关闭按钮）──
    //
    // `with_decorations(false)` 之后系统不再给"拖标题栏移动窗口"，得自己用
    // `ViewportCommand::StartDrag` 补回来 —— 和主窗口无边框时同一套做法。
    let bar = egui::Rect::from_min_size(full.min, egui::vec2(full.width(), 34.0));
    let bar_resp = ui.interact(
        bar,
        ui.scope_id().with("adl_add_bar"),
        egui::Sense::click_and_drag(),
    );
    if bar_resp.drag_started() {
        ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
    }

    // 关闭按钮（右上角，20×20 命中区）。叉号用手画两条线：
    // 中文字体没有 `✕` 字形，直接写字符会变成空方块。
    let close_rect = egui::Rect::from_center_size(
        egui::pos2(full.right() - 22.0, bar.center().y),
        egui::vec2(22.0, 22.0),
    );
    let close_resp = ui.interact(close_rect, ui.scope_id().with("adl_add_close"), egui::Sense::click());
    if close_resp.hovered() {
        ui.painter().rect_filled(
            close_rect,
            egui::CornerRadius::same(6),
            egui::Color32::from_rgb(0xC4, 0x2B, 0x1C),
        );
        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let x_col = if close_resp.hovered() {
        egui::Color32::WHITE
    } else {
        pal.muted
    };
    let c = close_rect.center();
    let s = 4.0;
    let xs = egui::Stroke::new(1.3, x_col);
    ui.painter().line_segment(
        [egui::pos2(c.x - s, c.y - s), egui::pos2(c.x + s, c.y + s)],
        xs,
    );
    ui.painter().line_segment(
        [egui::pos2(c.x + s, c.y - s), egui::pos2(c.x - s, c.y + s)],
        xs,
    );
    if close_resp.clicked() {
        action = Some(WinAction::Cancel);
    }

    // 标题放左，跟着拖动区一起走。
    ui.painter().text(
        egui::pos2(full.left() + 14.0, bar.center().y),
        egui::Align2::LEFT_CENTER,
        "新建下载",
        egui::FontId::proportional(th.text.small),
        pal.muted,
    );
    if bar_resp.hovered() {
        ctx.set_cursor_icon(egui::CursorIcon::Grab);
    }
    if bar_resp.dragged() {
        ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
    }

    // 内容区从标题栏下面开始。
    let inner = egui::Rect::from_min_max(
        egui::pos2(full.left() + 14.0, full.top() + 34.0),
        egui::pos2(full.right() - 14.0, full.bottom() - 12.0),
    );
    ui.scope_builder(egui::UiBuilder::new().max_rect(inner), |ui| {

    // 探测结果回收（每帧看一眼，别阻塞）。放在最前面：同一帧就能显示出来。
    if let Some(rx) = &w.probe_rx {
        match rx.try_recv() {
            Ok(out) => {
                w.probed_url = w.probe_key();
                w.probe = out;
                w.probing = false;
                w.probe_rx = None;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(120));
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                w.probing = false;
                w.probe_rx = None;
            }
        }
    }

    // 目录选择框的结果。
    if let Some(rx) = &w.pick_rx {
        match rx.try_recv() {
            Ok(Some(p)) => {
                w.dir = p.display().to_string().replace('\\', "/");
                w.pick_rx = None;
            }
            Ok(None) => w.pick_rx = None,
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(120));
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => w.pick_rx = None,
        }
    }

    // 输入防抖：地址停下来 700ms 才去探测，避免每敲一个字符发一个请求。
    if w.needs_probe() && w.last_edit.elapsed() >= Duration::from_millis(700) {
        w.probing = true;
        w.probe = ProbeOut {
            name: None,
            total: None,
            ranges: false,
            error: None,
        };
        w.probe_rx = Some(spawn_probe(
            gui,
            w.url.trim().to_string(),
            w.referer.trim().to_string(),
            w.cookies.trim().to_string(),
        ));
        ctx.request_repaint();
    }
    if w.probing {
        ctx.request_repaint_after(Duration::from_millis(120));
    }

    // ── 头部：文件名（大字）+ 大小 ───────────────────────────────
    let shown_name = if !w.out.trim().is_empty() {
        w.out.trim().to_string()
    } else if let Some(n) = &w.probe.name {
        n.clone()
    } else if w.probing || w.resolving {
        "正在获取文件信息…".to_string()
    } else {
        display_name_of_url(&w.url)
    };

    ui.horizontal(|ui| {
        let right_w = 96.0;
        let name_w = (ui.available_width() - right_w).max(120.0);
        ui.allocate_ui_with_layout(
            egui::vec2(name_w, 26.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                let mut rt = egui::RichText::new(if shown_name.is_empty() {
                    "（等地址）".to_string()
                } else {
                    shown_name.clone()
                })
                .size(th.text.section)
                // 🔴 `.strong()` 不带 `.color()` 会画成白字（本主题 active 是
                // 白色），白底上整行看不见 —— 这个坑之前踩过两次。
                .strong()
                .color(pal.ink);
                if shown_name.chars().count() > 34 {
                    rt = rt.size(th.text.body);
                }
                ui.add(egui::Label::new(rt).truncate());
            },
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let size_txt = match (w.probe.total, w.probing || w.resolving) {
                (Some(t), _) => format_bytes(t),
                (None, true) => "…".to_string(),
                (None, false) => "大小未知".to_string(),
            };
            // `badge` 的第三个参数同时当**文字色**和**底色**（内部
            // `gamma_multiply(0.12)` 压成浅底）。所以这里必须给实色
            // `pal.accent`，给 `accent_soft`（#E2F1ED）会得到"近白字贴白底"。
            adl_ui::widgets::badge(ui, &size_txt, pal.accent);
        });
    });

    // 一句话说明（服务器支不支持多连接 / 探测失败原因）。
    //
    // 「地址还在解析」优先说：那会儿窗口里既没有地址也没有大小，用户第一
    // 反应是"卡住了"，得让他知道后台正在问接口（这类站点要问十来次才拿得到能
    // 下的节点，用户 m38046 就是被这段等待时间问住的）。
    if w.grant.is_some() {
        // 放行卡片自己会说清楚，这里不再叠一句。
    } else if w.resolving {
        adl_ui::widgets::hint(ui, "正在解析视频地址，稍等一下…");
    } else if !w.note.trim().is_empty() {
        // 解析失败（占位窗被收尾了）：得说清楚，不然窗口一直转圈。
        adl_ui::widgets::hint(ui, w.note.trim());
    } else if let Some(e) = &w.probe.error {
        adl_ui::widgets::hint(ui, &format!("预取文件信息失败（不影响下载）：{e}"));
    } else if !w.probing && w.probe.total.is_some() {
        adl_ui::widgets::hint(
            ui,
            if w.probe.ranges {
                "服务器支持分段，会用多连接下载。"
            } else {
                "服务器不支持分段，只能单连接顺序下载。"
            },
        );
    }

    // ── 放行卡片：插件要用危险能力，就地在本窗里问 ───────────────
    //
    // 早先这一步是主窗口的模态框，而这扇窗是另一个独立 OS 窗口 —— 用户
    // 看到的是两扇窗轮流抢置顶：小窗刚压上来、主窗为了弹框又被抬起来，
    // 来回闪（用户 m49516：「我刚刚手动点允许才能访问的」+ 观察到的闪烁）。
    // 请求本来就是这扇窗引起的，问题在哪扇窗就在哪扇窗里问。
    if let Some(g) = &w.grant {
        bar_shown = true;
        egui::Frame::new()
            .fill(pal.warn_bg)
            .corner_radius(egui::CornerRadius::same(8))
            .inner_margin(egui::Margin::symmetric(12, 9))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    egui::RichText::new(&g.title)
                        .size(th.text.body)
                        .strong()
                        .color(pal.ink),
                );
                ui.add_space(2.0);
                if !g.what.trim().is_empty() {
                    ui.label(
                        egui::RichText::new(&g.what)
                            .size(th.text.small)
                            .color(pal.muted),
                    );
                }
                ui.label(
                    egui::RichText::new(format!("要让「{}」来做这件事，它需要：", g.name))
                        .size(th.text.small)
                        .color(pal.muted),
                );
                ui.add_space(2.0);
                ui.label(
                    egui::RichText::new(&g.why)
                        .size(th.text.small)
                        .color(pal.ink),
                );
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("允许并继续").clicked() {
                        action = Some(WinAction::Allow);
                    }
                    if ui.button("不允许").clicked() {
                        action = Some(WinAction::Deny);
                    }
                });
            });
        ui.add_space(6.0);
    }

    // ── 黄条：这单下下来还得再加工，但没人能加工 ─────────────────
    //
    // 用户 m37230 直接问了「如果我们没安装这个 ffmpeg 的插件我们下载 b 站
    // 那些视频还有 m3u8 应该会出问题的吧？这个有治法吗？」—— 会，而且以前
    // 界面上一点提示都没有：分轨视频下完只有画面，m3u8 下完是几百字节的
    // 文本。用户 m37250 定了调子「一些简单的内置没事但是我不想让软件太
    // 臃肿」，所以不在本体里塞 ffmpeg，只在**动手之前**把话说清楚，并给一个
    // 直接去市场的入口。
    //
    // 判据只认两种确凿的：地址是 `.m3u8`，或者扩展已经解析出了音频轨
    // （`w.audio` 非空 = 音视频分离）。别去猜 `.ts`/`.mp4`，那些下完就能用。
    let wants_converter = {
        let path = w.url.split(['?', '#']).next().unwrap_or("").to_ascii_lowercase();
        path.ends_with(".m3u8") || !w.audio.trim().is_empty()
    };
    if wants_converter {
        // 只看"能不能干活"，而 `converter_ready()` 现在等同于"装没装"
        // （放没放行不再影响判断，见 `build_hooks` 里的注释）。所以这条黄条
        // 只在**压根没装转换插件**时出现 —— 装了的人不该再看到它。
        let ready = gui
            .hooks
            .lock()
            .map(|h| h.converter_ready())
            .unwrap_or(false);
        if !ready {
            bar_shown = true;
            // 正文只放"为什么打不开"，下一步动作交给按钮文案去说。
            // 两句压成一行，黄条高度才是确定的 36px，`BAR_EXTRA_H` 也才对得上
            // —— 多一行就会把底部的「开始下载」挤出窗口。
            let why = if w.audio.trim().is_empty() {
                "这是播放列表，不是视频文件本身，直接打不开。"
            } else {
                "这是分开的视频轨，下下来没有声音。"
            };
            let btn = "去插件市场…";
            let bg = pal.warn_bg;
            egui::Frame::new()
                .fill(bg)
                .corner_radius(egui::CornerRadius::same(8))
                .inner_margin(egui::Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    // 一行三段：色条 / 文字 / 按钮。
                    //
                    // 🔴 不能用 `horizontal_wrapped` 再套 `right_to_left`：
                    // 换行时右边那段会被排到下一行的行首，按钮直接压在第二
                    // 行文字上（第一版实测就是这样，"去插件市场…"糊在
                    // "插件后，在这条任务上点…"上面）。这里给文字块一个
                    // 算好的定宽，按钮才有自己的位置。
                    ui.horizontal(|ui| {
                        let (bar, _) =
                            ui.allocate_exact_size(egui::vec2(3.0, 36.0), egui::Sense::hover());
                        ui.painter().rect_filled(
                            egui::Rect::from_min_size(bar.min, egui::vec2(3.0, bar.height())),
                            egui::CornerRadius::same(2),
                            pal.warn,
                        );
                        ui.add_space(4.0);
                        let btn_w = 92.0;
                        let text_w = (ui.available_width() - btn_w - 8.0).max(140.0);
                        ui.allocate_ui_with_layout(
                            egui::vec2(text_w, 36.0),
                            egui::Layout::top_down(egui::Align::LEFT),
                            |ui| {
                                ui.label(
                                    egui::RichText::new("还差一步才能用")
                                        .size(th.text.body)
                                        .strong()
                                        .color(pal.ink),
                                );
                                ui.label(
                                    egui::RichText::new(why)
                                        .size(th.text.small)
                                        .color(pal.muted),
                                );
                            },
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button(btn).clicked() {
                                action = Some(WinAction::OpenMarket);
                            }
                        });
                    });
                });
            ui.add_space(6.0);
        }
    }

    ui.add_space(8.0);

    // ── 地址 ────────────────────────────────────────────────────
    let r = ui.add(
        egui::TextEdit::singleline(&mut w.url)
            .hint_text("https://…")
            .desired_width(f32::INFINITY),
    );
    if r.changed() {
        w.last_edit = Instant::now();
        w.probed_url.clear();
        // 用户手改了地址，之前探测出的文件名就不作数了。
        w.probe = ProbeOut::default();
    }
    // 地址框里按回车 = 直接开始（和旧弹窗一致的习惯）。
    if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
        action = Some(WinAction::Start);
    }

    ui.add_space(6.0);

    // ── 保存到 ──────────────────────────────────────────────────
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("保存到").color(pal.muted));
        let pick_w = 62.0;
        let edit_w = (ui.available_width() - pick_w - 8.0).max(80.0);
        ui.add(
            egui::TextEdit::singleline(&mut w.dir)
                .hint_text("默认下载目录")
                .desired_width(edit_w),
        );
        if ui.button("选择…").clicked() {
            w.pick_rx = Some(crate::start_pick_folder());
        }
    });

    ui.add_space(6.0);

    // ── 高级选项（手风琴）──────────────────────────────────────
    //
    // 🔴 不要用 `▸` / `▾` 这种几何字符：主题的中文字体（simhei）没有这些字形，
    // 渲染出来是个空方块 —— 本工程里所有的箭头/叉号/三点都是手画的线段。
    // 这里画一个 9×9 的三点小三角，展开朝下、收起朝右。
    let head = ui.horizontal(|ui| {
        let (r, resp) = ui.allocate_exact_size(egui::vec2(9.0, 9.0), egui::Sense::click());
        let c = r.center();
        let col = if resp.hovered() { pal.accent } else { pal.muted };
        let pts = if w.advanced {
            vec![
                egui::pos2(c.x - 4.0, c.y - 2.0),
                egui::pos2(c.x + 4.0, c.y - 2.0),
                egui::pos2(c.x, c.y + 3.0),
            ]
        } else {
            vec![
                egui::pos2(c.x - 2.0, c.y - 4.0),
                egui::pos2(c.x + 3.0, c.y),
                egui::pos2(c.x - 2.0, c.y + 4.0),
            ]
        };
        ui.painter()
            .add(egui::Shape::convex_polygon(pts, col, egui::Stroke::NONE));
        let lbl = ui.add(
            egui::Label::new(
                egui::RichText::new("高级选项")
                    .size(th.text.small)
                    .color(if resp.hovered() {
                        pal.accent
                    } else {
                        pal.muted
                    }),
            )
            .sense(egui::Sense::click()),
        );
        resp.union(lbl)
    });
    if head.inner.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if head.inner.clicked() {
        w.advanced = !w.advanced;
    }

    if w.advanced {
        ui.add_space(4.0);
        // 缩进一点，视觉上从属于「高级选项」。
        ui.indent("adl_add_adv", |ui| {
            let fw = (ui.available_width() - 74.0).max(100.0);

            ui.horizontal(|ui| {
                ui.add_sized(
                    [70.0, 20.0],
                    egui::Label::new(egui::RichText::new("文件名").color(pal.muted)),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut w.out)
                        .hint_text("留空自动推断")
                        .desired_width(fw),
                );
            });
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.add_sized(
                    [70.0, 20.0],
                    egui::Label::new(egui::RichText::new("User-Agent").color(pal.muted)),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut w.ua)
                        .hint_text("留空用设置里的默认 UA")
                        .desired_width(fw),
                );
            });
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.add_sized(
                    [70.0, 20.0],
                    egui::Label::new(egui::RichText::new("Referer").color(pal.muted)),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut w.referer)
                        .hint_text("防盗链站点需要")
                        .desired_width(fw),
                );
            });
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.add_sized(
                    [70.0, 20.0],
                    egui::Label::new(egui::RichText::new("Cookie").color(pal.muted)),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut w.cookies)
                        .hint_text("需要登录的站点")
                        .desired_width(fw),
                );
            });
            ui.add_space(2.0);
            adl_ui::widgets::hint(
                ui,
                "浏览器接管时会自动带上这些，不用手填；这里改只影响这一单。",
            );
        });
    }

    // ── 底部按钮 ────────────────────────────────────────────────
    ui.add_space(6.0);
    ui.separator();
    ui.add_space(2.0);
    ui.horizontal(|ui| {
        // 地址还在解析时不能开始：那会儿 `w.url` 是空串（这类站点要等接口和
        // CDN 探测），点下去只会报"不是 http/https 地址"。
        let can_start = !w.url.trim().is_empty() && !w.resolving;
        if ui
            .add_enabled(can_start, egui::Button::new("开始下载"))
            .clicked()
        {
            action = Some(WinAction::Start);
        }
        if ui.button("取消").clicked() {
            action = Some(WinAction::Cancel);
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if w.probing || w.resolving {
                ui.spinner();
            }
        });
    });

    }); // scope_builder(inner)

    // ── 固定几档的高度 ───────────────────────────────────────────
    //
    // 用户 m27685：「展开了高级选项了之后再收起来会把窗口拉长，需要修复一下」
    // + 「类似于固定大小的卡片一样的就行」。
    //
    // 所以不做"按内容自动长高"了 —— 那种做法只会往大里长，收起来自然回不去。
    // 现在目标是**算出来的固定值**（写 `size_for` 记住上次设到多少），
    // 每个方向都精确落到目标，**而且只在目标变化的那一帧发命令**
    // （每帧发会让用户手动拖拽失效）。
    let extra = if w.grant.is_some() {
        GRANT_EXTRA_H
    } else if bar_shown {
        BAR_EXTRA_H
    } else {
        0.0
    };
    let want_h = if w.advanced { EXPANDED_H } else { COLLAPSED_H } + extra;
    if w.size_for != want_h {
        w.size_for = want_h;
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(WIN_W, want_h)));
    }

    action
}

/// 把小窗里的内容变成 `add_task` 认的参数。
pub fn to_args(w: &AddWin) -> Value {
    let blank = |s: &str| s.trim().is_empty();
    json!({
        "url": w.url.trim(),
        "out": if blank(&w.out) { Value::Null } else { json!(w.out.trim()) },
        "dir": if blank(&w.dir) { Value::Null } else { json!(w.dir.trim()) },
        "user_agent": if blank(&w.ua) { Value::Null } else { json!(w.ua.trim()) },
        "referer": if blank(&w.referer) { Value::Null } else { json!(w.referer.trim()) },
        "cookies": if blank(&w.cookies) { Value::Null } else { json!(w.cookies.trim()) },
        "audio": if blank(&w.audio) { Value::Null } else { json!(w.audio.trim()) },
    })
}
