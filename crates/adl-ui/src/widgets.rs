//! 基础控件：egui 表达力不足或需要反复手写的那几个，收进来一次写好。
//!
//! 这里只放"长得不能只靠 `ui.add(...)` 一句话说清"的控件。
//! 普通按钮、输入框不必包 —— 包的越多，反而离 egui 越远。

use egui::{
    Align, Color32, CornerRadius, FontId, Layout, Rect, Response, Role, Sense, Ui, WidgetInfo, vec2,
};

use super::theme::Theme;

/// 固定宽度、左对齐、垂直居中的标签格。
///
/// **不能**直接用 `ui.add_sized([w, h], Label::new(..).halign(Align::LEFT))`：
/// 那样拿到的是"居中"的观感（各标签看起来像右对齐），必须显式建左对齐布局。
pub fn label_cell(ui: &mut Ui, w: f32, text: &str) {
    let h = Theme::from_ui(ui).spacing.field_h;
    ui.allocate_ui_with_layout(vec2(w, h), Layout::left_to_right(Align::Center), |ui| {
        ui.label(text);
    });
}

/// 固定宽度、左对齐、垂直居中的单元格。
///
/// `set_min_width` 是关键：`allocate_ui_with_layout` 只提供 max_rect，
/// 水平布局前进时用的是子 Ui 的"已用宽度"。表头文字很窄，不强制撑满
/// 就会各列挤在一起、与数据行对不齐（实测过）。
pub fn cell<R>(ui: &mut Ui, w: f32, add: impl FnOnce(&mut Ui) -> R) -> R {
    ui.allocate_ui_with_layout(vec2(w, 26.0), Layout::left_to_right(Align::Center), |ui| {
        ui.set_min_width(w);
        ui.set_max_width(w);
        add(ui)
    })
    .inner
}

/// 侧边栏导航项：整行可点，选中态浅青底 + 左侧 3px 竖条。
///
/// 静态版本（插件页等首次进入的场景直接用这个）。
pub fn nav_item(ui: &mut Ui, selected: bool, label: &str) -> bool {
    nav_item_anim(ui, selected, label, 1.0).clicked()
}

/// 带淡入的导航项，返回整行的 `Response`。
///
/// `fill` 是选中底色的不透明度（0.0..=1.0）。早先这里是"从左到右擦入"，
/// 用户觉得那块底色扫过来太抢眼，改成整体淡入。
/// 左侧那根 3px 竖条**不在这里画** —— 它要在整栏画完之后单独画一次
/// （见 `nav_bar`），否则切换页面时竖条只能"瞬间跳行"，做不出滑动。
pub fn nav_item_anim(ui: &mut Ui, selected: bool, label: &str, fill: f32) -> egui::Response {
    let th = Theme::from_ui(ui);
    let p = &th.palette;
    let h = th.spacing.nav_h;
    let w = ui.available_width();

    let (rect, resp) = ui.allocate_exact_size(vec2(w, h), Sense::click());

    if resp.hovered() && !selected {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(th.radius.nav), p.hover_bg);
    }
    if selected {
        // 只改 alpha、不改 RGB：整块 `gamma_multiply` 会连颜色一起压暗，
        // 淡到一半会变成脏青色，而不是"浅底慢慢浮出来"。
        let a = (fill.clamp(0.0, 1.0) * 255.0).round() as u8;
        if a > 0 {
            let c = p.accent_soft;
            let fill = Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), a);
            ui.painter()
                .rect_filled(rect, CornerRadius::same(th.radius.nav), fill);
        }
    }

    let color = if selected { p.accent } else { p.ink };
    ui.painter().text(
        egui::pos2(rect.left() + 14.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        label,
        FontId::proportional(th.text.body),
        color,
    );

    resp
}

/// 侧栏选中项的 3px 竖条，画在任意 y 上（供滑动动画跨行使用）。
///
/// `top` 是竖条顶端在**屏幕坐标**里的 y（调用方负责把行内偏移换算好）。
/// 竖条本身比行高短 16px，所以这里再往下让 8px 居中。
pub fn nav_bar(ui: &Ui, left: f32, top: f32, h: f32) {
    let th = Theme::from_ui(ui);
    let bar = Rect::from_min_size(egui::pos2(left, top + 8.0), vec2(3.0, h - 16.0));
    ui.painter()
        .rect_filled(bar, CornerRadius::same(2), th.palette.accent);
}

/// 自绘小按钮（顶栏用）。
///
/// 不用 `with_layout(right_to_left)` 或 `egui::Sides`：在 `Panel::top` 的
/// 内边距里会被裁掉或跑到面板外面（实测过）。这里直接按矩形画。
pub fn small_button(ui: &mut Ui, rect: Rect, label: &str, primary: bool) -> bool {
    let th = Theme::from_ui(ui);
    let p = &th.palette;

    // 用 scope_id 派生唯一 id：`ui.id()` 在 0.37 已弃用。
    let resp = ui.interact(rect, ui.scope_id().with(label), Sense::click());

    let (bg, fg) = if primary {
        let bg = if resp.hovered() { p.accent_hover } else { p.accent };
        (bg, Color32::WHITE)
    } else {
        let bg = if resp.hovered() {
            p.line
        } else {
            p.hover_bg
        };
        (bg, p.ink)
    };

    ui.painter()
        .rect_filled(rect, CornerRadius::same(th.radius.button), bg);
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        label,
        FontId::proportional(th.text.button),
        fg,
    );

    resp.clicked()
}

/// 「⋯」更多操作按钮：三个点**手画**，不用字符。
///
/// 不能用 `small_button(ui, rect, "⋯", false)`：simhei 没有 U+22EF 这个字形，
/// 渲染出来是个空方块（用户 m15179 的截图里那一列就是个空白方框）。
/// 和标题栏的窗口按钮一样，几何形状一律自己画。
pub fn more_button(ui: &mut Ui) -> Response {
    let th = Theme::from_ui(ui);
    let p = &th.palette;

    let size = vec2(30.0, 24.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    if resp.hovered() {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(th.radius.button), p.hover_bg);
    }
    let fg = if resp.hovered() { p.ink } else { p.muted };
    let c = rect.center();
    for i in -1..=1 {
        ui.painter()
            .circle_filled(egui::pos2(c.x + i as f32 * 4.6, c.y), 1.5, fg);
    }
    resp
}

/// 状态胶囊（"安全模式" / "信任模式"）。
pub fn mode_pill(ui: &mut Ui, trusted: bool) {
    let th = Theme::from_ui(ui);
    let p = &th.palette;

    let (text, fg, bg) = if trusted {
        ("信任模式", p.warn, p.warn_bg)
    } else {
        ("安全模式", p.accent, p.accent_soft)
    };

    let (rect, _) = ui.allocate_exact_size(vec2(76.0, 22.0), Sense::hover());
    ui.painter()
        .rect_filled(rect, CornerRadius::same(th.radius.pill), bg);
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        text,
        FontId::proportional(th.text.hint),
        fg,
    );
}

/// 小徽章（状态标记）。
pub fn badge(ui: &mut Ui, text: &str, color: Color32) -> Response {
    let th = Theme::from_ui(ui);
    let galley = ui.painter().layout_no_wrap(
        text.to_owned(),
        FontId::proportional(th.text.hint),
        color,
    );
    let pad = vec2(7.0, 3.0);
    let (rect, resp) =
        ui.allocate_exact_size(galley.size() + pad * 2.0, Sense::hover());
    ui.painter().rect_filled(
        rect,
        CornerRadius::same(th.radius.pill),
        color.gamma_multiply(0.12),
    );
    ui.painter().galley(
        rect.center() - galley.size() / 2.0,
        galley,
        color,
    );
    resp
}

/// 开关（插件启停、布尔型设置）。
///
/// egui 自带的 `Checkbox` 是方形勾选框；在"启用/停用某个东西"的语境里，
/// 长条滑块（左边关/右边开）比打勾更直观 —— 所以自己画一个。
///
/// 圆点靠 `animate_bool_responsive` 平移：切一次开关会看到它滑过去，
/// 而不是"啪"地跳一下。
pub fn switch(ui: &mut Ui, on: bool) -> Response {
    let th = Theme::from_ui(ui);
    let p = &th.palette;

    let (rect, resp) = ui.allocate_exact_size(vec2(38.0, 21.0), Sense::click());
    let t = ui.ctx().animate_bool_responsive(resp.id, on);

    // 轨道颜色也跟着淡：`line`（关）→ `accent`（开）
    let track = mix_color(p.line, p.accent, t);
    ui.painter()
        .rect_filled(rect, CornerRadius::same(11), track);

    let knob_r = 8.0;
    let travel = rect.width() - 2.0 * (knob_r + 2.5);
    let cx = rect.left() + knob_r + 2.5 + travel * t;
    ui.painter()
        .circle_filled(egui::pos2(cx, rect.center().y), knob_r, Color32::WHITE);

    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp
}

/// 表格行首的勾选框（18×18）。
///
/// 为什么不用 `egui::Checkbox`：egui 0.37 的复选框**填充取
/// `widgets.inactive.bg_fill`、描边取 `bg_stroke`**（见
/// `egui-0.37.0/src/theme/default_style.rs:192-200`），而本主题把
/// `inactive.bg_fill` 设成了 `accent_soft`（#E2F1ED）、又没设 `bg_stroke`
/// → 白卡上就是一块几乎看不见的浅青方块（实测整列像空的，用户以为没有
/// 多选功能；截图 `m12.png`）。这里直接画：未选 = 白底 + `muted` 描边，
/// 已选 = `accent` 底 + 白勾，和侧栏选中态、主按钮的视觉语言一致。
///
/// 勾用 `animate_bool_responsive` 淡入，不做缩放 —— 缩放会让虚拟滚动的
/// 每一行各自算一次尺寸，滚动时轻微地"呼吸"。
pub fn check(ui: &mut Ui, on: bool) -> Response {
    let th = Theme::from_ui(ui);
    let p = &th.palette;
    let enabled = ui.is_enabled();

    let (rect, mut resp) = ui.allocate_exact_size(vec2(18.0, 18.0), Sense::click());
    let t = ui.ctx().animate_bool_responsive(resp.id, on);

    // 禁用态（插件设置里没有 `editable` 权限的项）不能画得跟能点一样，
    // 否则用户会以为点了没反应是 bug。整块压成 `line`/`muted` 的浅色。
    let base = if !enabled {
        p.bg
    } else if resp.hovered() {
        p.hover_bg
    } else {
        Color32::WHITE
    };
    let edge = if !enabled {
        p.line
    } else if resp.hovered() {
        p.accent
    } else {
        p.muted
    };
    let fill_to = if enabled { p.accent } else { p.line };
    ui.painter().rect(
        rect.shrink(0.5),
        CornerRadius::same(4),
        mix_color(base, fill_to, t),
        egui::Stroke::new(1.0, mix_color(edge, fill_to, t)),
        egui::StrokeKind::Inside,
    );

    if t > 0.01 {
        let s = rect.shrink(4.5);
        let tick = if enabled { 255.0 } else { 200.0 };
        ui.painter().add(egui::Shape::line(
            vec![
                egui::pos2(s.left(), s.center().y),
                egui::pos2(s.center().x, s.bottom()),
                egui::pos2(s.right(), s.top()),
            ],
            egui::Stroke::new(2.0, Color32::from_white_alpha((tick * t) as u8)),
        ));
    }

    if resp.clicked() {
        resp.mark_changed();
    }
    resp.widget_info(|| WidgetInfo::selected(Role::CheckBox, enabled, on, ""));
    if resp.hovered() && enabled {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp
}

/// 带文字的勾选框：`check()` + 可点击的文字。
///
/// 为什么需要它：本主题下 `ui.checkbox` 画出来几乎看不见（原因见
/// `check()` 的注释），而设置页、弹窗里有十几处"勾一下某个选项"，
/// 全部改写成 `check()` + 手写 label 会让每处都要管 id 和点击命中区。
/// 这里把两件事包一起：方块与文字**整行可点**（只点文字也算勾选，
/// 用户不会盯着 18px 的方块戳），并且给出正确的 `WidgetInfo`。
///
/// 用 `ui.horizontal` 而不是 `allocate_ui_with_layout` + 手算宽度：
/// 标签可能带换行（说明性长句），横向布局会让方块和第一行文字基线对齐。
pub fn checkbox(ui: &mut Ui, value: &mut bool, label: &str) -> Response {
    let th = Theme::from_ui(ui);
    let mut clicked = false;
    let (r, text) = ui
        .horizontal(|ui| {
            let r = check(ui, *value);
            if r.clicked() {
                clicked = true;
            }
            // 文字紧贴方块，不留大空隙（`item_spacing.x` 是 8，再补 2 刚好）
            ui.add_space(2.0);
            let text = ui.add(
                egui::Label::new(
                    egui::RichText::new(label)
                        .size(th.text.body)
                        .color(th.palette.ink),
                )
                .sense(egui::Sense::click()),
            );
            if text.clicked() {
                clicked = true;
            }
            if text.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            (r, text)
        })
        .inner;
    if clicked {
        *value = !*value;
    }
    // 返回文字那一格（id 稳定、大小正确），`changed()` 由调用方判定。
    let mut resp = text;
    resp.rect = r.rect.union(resp.rect);
    if clicked {
        resp.mark_changed();
    }
    resp.widget_info(|| WidgetInfo::selected(Role::CheckBox, ui.is_enabled(), *value, label));
    resp
}

/// 两色之间按 `t`（0..=1）插值。
///
/// `Color32` 没有现成的 lerp：`gamma_multiply` 只是整体缩放亮度，
/// 从浅灰到青绿这种换色必须逐通道算。
fn mix_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let f = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgba_unmultiplied(
        f(a.r(), b.r()),
        f(a.g(), b.g()),
        f(a.b(), b.b()),
        f(a.a(), b.a()),
    )
}

/// 卡片容器（白底 + 圆角 + 细描边 + 内边距），并让内容撑满可用宽度。
pub fn card<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    let th = Theme::from_ui(ui);
    th.card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        add(ui)
    })
    .inner
}

/// 小节标题（卡片内的"下载" / "插件" 分组标题）。
///
/// 用 `ink` 而不是 `muted`：小节标题是卡片内的第一层信息，本该比正文更重；
/// 之前的浅灰在小字号下几乎糊在白底里。
pub fn section_title(ui: &mut Ui, text: &str) {
    let th = Theme::from_ui(ui);
    ui.label(
        egui::RichText::new(text)
            .size(th.text.section)
            .strong()
            .color(th.palette.ink),
    );
}

/// 说明性小字（控件右侧或下方的注释）。
pub fn hint(ui: &mut Ui, text: &str) {
    let th = Theme::from_ui(ui);
    ui.label(
        egui::RichText::new(text)
            .small()
            .color(th.palette.muted),
    );
}

/// 草稿模式下"原值是多少"那行小字。
///
/// 用 `warn` 而不是 `muted`：这行的意思是"你将要改掉这个值"，
/// 和普通说明文字不是一回事，灰色会被当成又一条 hint 略过。
pub fn hint_was(ui: &mut Ui, text: &str) {
    let th = Theme::from_ui(ui);
    ui.label(
        egui::RichText::new(text)
            .small()
            .color(th.palette.warn),
    );
}

/// 空状态提示（列表无数据时）。
pub fn empty_state(ui: &mut Ui, text: &str) {
    let th = Theme::from_ui(ui);
    ui.add_space(20.0);
    ui.label(
        egui::RichText::new(text)
            .color(th.palette.muted)
            .size(th.text.body),
    );
}

/// 极细分割线（1 物理像素观感）。
///
/// **只在"内容被截断/滚动"的地方用**：表头下沿、可滚动区域的上/下边缘。
/// 分区本身靠底色差（白卡 vs 浅底）表达，不要用线去划每个面板 —— 那样
/// 界面会被一堆框裹住（用户明确说过"分隔线太明显了"）。
///
/// 用 `hair` 令牌而不是 `line`：`line` 是卡片描边强度，做面板分隔太重。
pub fn hairline(ui: &mut Ui) {
    let th = Theme::from_ui(ui);
    let w = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(w, 1.0), Sense::hover());
    // 只画中间 0.5 高的一根线，让它在 2x DPI 下也不至于变成一条 2px 粗线。
    let y = rect.center().y;
    ui.painter().line_segment(
        [
            egui::pos2(rect.left(), y),
            egui::pos2(rect.right(), y),
        ],
        egui::Stroke::new(0.6, th.palette.hair),
    );
}

/// 比 [`hairline`] 更明确的一条分隔线：**低透明度黑**，不是主题色。
///
/// 用在"标题行与内容区交界"这种真需要一条视觉边界的地方。`hair` 在这里
/// 太淡（几乎看不见），`ui.separator()` 又像一道沟。
pub fn rule(ui: &mut Ui) {
    let w = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(w, 1.0), Sense::hover());
    let y = rect.center().y;
    ui.painter().line_segment(
        [
            egui::pos2(rect.left(), y),
            egui::pos2(rect.right(), y),
        ],
        egui::Stroke::new(0.8, Color32::from_black_alpha(22)),
    );
}

/// 自绘标题栏上的窗口按钮。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WindowButton {
    Minimize,
    Maximize,
    Restore,
    Close,
}

/// 窗口控制按钮（最小化 / 最大化·还原 / 关闭）。
///
/// 关闭按钮悬停时变红底白叉（Windows 习惯），其余悬停浅灰底。
/// 图标全部用 `line_segment` 画，不依赖字体里的几何符号 ——
/// 中文字体（simhei）没有 `✕ ▢ ─` 这些字形，会渲染成方块。
pub fn window_button(ui: &mut Ui, rect: Rect, kind: WindowButton) -> bool {
    let th = Theme::from_ui(ui);
    let p = &th.palette;

    let resp = ui.interact(
        rect,
        ui.scope_id().with(("winbtn", kind as u8)),
        Sense::click(),
    );

    let is_close = kind == WindowButton::Close;
    if resp.hovered() {
        let bg = if is_close {
            Color32::from_rgb(0xC4, 0x2B, 0x1C)
        } else {
            p.hover_bg
        };
        ui.painter()
            .rect_filled(rect, CornerRadius::same(6), bg);
    }
    let fg = if resp.hovered() && is_close {
        Color32::WHITE
    } else if resp.hovered() {
        p.ink
    } else {
        p.muted
    };

    let c = rect.center();
    let s = 4.5; // 半边长
    let stroke = egui::Stroke::new(1.2, fg);
    let painter = ui.painter();
    match kind {
        WindowButton::Minimize => {
            painter.line_segment(
                [egui::pos2(c.x - s, c.y + 0.5), egui::pos2(c.x + s, c.y + 0.5)],
                stroke,
            );
        }
        WindowButton::Maximize => {
            let r = Rect::from_center_size(c, vec2(s * 2.0, s * 2.0));
            painter.rect_stroke(
                r,
                CornerRadius::same(1),
                stroke,
                egui::StrokeKind::Inside,
            );
        }
        WindowButton::Restore => {
            // 两个叠起来的小方框（错开 2px）
            let r1 = Rect::from_center_size(
                egui::pos2(c.x - 1.0, c.y + 1.0),
                vec2(s * 1.8, s * 1.8),
            );
            let r2 = Rect::from_center_size(
                egui::pos2(c.x + 1.0, c.y - 1.0),
                vec2(s * 1.8, s * 1.8),
            );
            painter.rect_stroke(r2, CornerRadius::same(1), stroke, egui::StrokeKind::Inside);
            painter.rect_filled(r1, CornerRadius::same(1), p.card);
            painter.rect_stroke(r1, CornerRadius::same(1), stroke, egui::StrokeKind::Inside);
        }
        WindowButton::Close => {
            painter.line_segment(
                [egui::pos2(c.x - s, c.y - s), egui::pos2(c.x + s, c.y + s)],
                stroke,
            );
            painter.line_segment(
                [egui::pos2(c.x - s, c.y + s), egui::pos2(c.x + s, c.y - s)],
                stroke,
            );
        }
    }

    resp.clicked()
}

// ═══════════════════════════════════════════════════════════════════════
// 顶栏 chip / 分段选择 / 热力图 / 统计卡 / 侧栏折叠
// ═══════════════════════════════════════════════════════════════════════

/// 胶囊块的左侧图标。
///
/// 全部用线段/圆弧手画，**不依赖字体符号** —— 中文字体（simhei）里没有
/// 这些几何字形，`⌘ ⚡ ⋮` 之类会渲染成空方块。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ChipIcon {
    /// 限速：小表盘 + 指针
    Gauge,
    /// 并行线路：一台机架服务器（几层硬盘抽屉）
    Lines,
    /// 后台任务：上面一颗菱形 + 下面堆叠层
    Stack,
}

pub fn paint_chip_icon(ui: &Ui, c: egui::Pos2, icon: ChipIcon, color: Color32) {
    let p = ui.painter();
    let stroke = egui::Stroke::new(1.15, color);
    match icon {
        ChipIcon::Gauge => {
            // 表盘：一段开口圆弧 + 一根指针。egui 没有 arc 图元，
            // 用 12 段短折线拼（这个尺寸下肉眼看不出棱角）。
            let r = 5.3f32;
            let (a0, a1) = (0.85f32, 0.85 + 4.4); // 留出右下缺口
            let mut pts = Vec::with_capacity(13);
            for i in 0..=12 {
                let a = a0 + (a1 - a0) * (i as f32 / 12.0);
                pts.push(c + vec2(a.cos(), a.sin()) * r);
            }
            p.add(egui::Shape::line(pts, stroke));
            let a = -1.15f32; // 指针指向左上
            p.line_segment(
                [c, c + vec2(a.cos(), a.sin()) * (r - 1.2)],
                egui::Stroke::new(1.3, color),
            );
            p.circle_filled(c, 1.15, color);
        }
        ChipIcon::Lines => {
            // 机架服务器：一个竖长方形外框，里面两条分隔线 + 左侧状态点。
            // 只用线条，厚度统一，12px 下仍然认得出是"一台机器"。
            let outer = Rect::from_center_size(c, vec2(10.4, 12.0));
            p.rect_stroke(
                outer,
                CornerRadius::same(1),
                stroke,
                egui::StrokeKind::Inside,
            );
            for f in [1.0f32 / 3.0, 2.0 / 3.0] {
                let y = outer.top() + outer.height() * f;
                p.line_segment(
                    [egui::pos2(outer.left() + 1.0, y), egui::pos2(outer.right() - 1.0, y)],
                    egui::Stroke::new(0.9, color),
                );
            }
            for i in 0..3 {
                let y = outer.top() + outer.height() * ((i as f32 + 0.5) / 3.0);
                p.circle_filled(egui::pos2(outer.left() + 2.6, y), 1.0, color);
            }
        }
        ChipIcon::Stack => {
            // 三层堆叠（按用户给的那张 23×31 参考图重画）。
            //
            // 参考图的真实几何（逐像素测量）：菱形半宽 7 / 半高 4，
            // 层与层的中线间距 4 —— 正好是半个菱形高，于是上层菱形的
            // **下顶点**恰好落在下层 V 的两个**左右顶点**连线上，看着才像
            // 一摞叠起来的平面。最上面一层画完整菱形，下面两层只画下半截
            // 的 V（上半截被上一层挡住，画出来会变成一团糊）。
            //
            // 这里按参考图实测的 7:4 画（半宽 = 半高 × 1.75）：先用 2:1
            // 试过，12px 下顶点是利落些，但总宽变成 4h，比左边的机架图标
            // 宽出一截，三个 chip 的图标看着不一样大。1.75 的斜率在这个
            // 尺寸下抗锯齿完全够用。
            //
            // 尺寸取 h=2.75 → 总宽 2w=9.6、总高 4h=11（含描边约 16×19
            // 物理像素，dpi=144），与左边"机架"图标实测 16×18 视觉等大。
            let h = 2.75f32; // 菱形半高
            let w = h * 1.75; // 半宽（参考图实测 7:4）
            let y0 = c.y - h; // 最上层菱形中线
            p.add(egui::Shape::closed_line(
                vec![
                    egui::pos2(c.x, y0 - h),
                    egui::pos2(c.x + w, y0),
                    egui::pos2(c.x, y0 + h),
                    egui::pos2(c.x - w, y0),
                ],
                stroke,
            ));
            for i in 1..3 {
                let y = y0 + h * i as f32;
                p.add(egui::Shape::line(
                    vec![
                        egui::pos2(c.x - w, y),
                        egui::pos2(c.x, y + h),
                        egui::pos2(c.x + w, y),
                    ],
                    stroke,
                ));
            }
        }
    }
}

/// 顶栏那种"胶囊信息块"（左边可带一个状态圆点）。
///
/// 返回值是 `Response`：调用方拿它去 `Popup::menu(&resp)` 弹卡片，
/// 或者直接判 `clicked()`。宽度按文字自适应，所以几个 chip 排在一起
/// 不会像固定宽度那样留下大片空白。
pub fn chip(ui: &mut Ui, label: &str, dot: Option<Color32>, active: bool) -> Response {
    chip_impl(ui, label, dot, None, active)
}

/// 通知细粒度动效层：当前是否需要省电节奏（电池供电 / 系统节能模式）。
/// 由宿主每帧写入 egui 临时数据；adl-ui 不直接依赖平台电源 API。
pub fn set_low_power_mode(ctx: &egui::Context, on: bool) {
    ctx.data_mut(|d| {
        d.insert_temp(egui::Id::unique("adl_ui_low_power_mode"), on);
    });
}

fn low_power_mode(ctx: &egui::Context) -> bool {
    ctx.data(|d| {
        d.get_temp::<bool>(egui::Id::unique("adl_ui_low_power_mode"))
            .unwrap_or(false)
    })
}

/// 展开/收起这种短过渡：插电 60fps，电池 30fps。
fn transition_frame_time(ctx: &egui::Context) -> std::time::Duration {
    std::time::Duration::from_millis(if low_power_mode(ctx) { 33 } else { 16 })
}

/// 运行边框旋转：固定目标 30fps（33ms 一帧）。
///
/// 25fps 的 40ms 放在 60Hz 垂直同步上会落到 50ms（实际约 20fps）且间隔
/// 不均匀，闲置久看反而更卡；33ms 正好每两帧 vsync 一次，稳定落在 30fps。
/// 电池供电只放慢数据刷新速度，不再牺牲这个实时动画的帧率。
fn running_frame_time(_ctx: &egui::Context) -> std::time::Duration {
    std::time::Duration::from_millis(33)
}

/// 带图标的胶囊块（顶栏那排用它）。
///
/// 造型与交互参考 DSH 右上角的状态控件：静止时只画一个中性色图标，指针移入
/// 或状态生效时**向左拉长**，渐显标签与白底细边框；`running` 期间沿圆角边框
/// 画一段绕行的强调色亮线。`expanded` 用于“非默认值常驻展开但不跑动”
/// （例如用户设了限速档位），`running` 会同时自动展开并点亮边框。
///
/// 展开是纯布局宽度动画：控件在右对齐布局里右缘固定，宽度从 30px 增长，
/// 所以看起来就是图标往左让出位置、标签从右边露出来，不会抖动相邻行。
pub fn icon_chip(
    ui: &mut Ui,
    label: &str,
    icon: ChipIcon,
    expanded: bool,
    running: bool,
) -> Response {
    let th = Theme::from_ui(ui);
    let p = &th.palette;
    let font = FontId::proportional(th.text.small);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font, p.ink);

    // 每个图标对应固定 id：三枚 chip 在不同页面复用同一进度，不会互相串动画。
    let base_id = ui.make_persistent_id(("adl_status_chip", icon as u8));
    let was_hovered = ui.memory(|m| m.data.get_temp::<bool>(base_id.with("hovered")));
    let was_hovered = was_hovered.unwrap_or(false);
    let popup_open = ui
        .memory(|m| m.data.get_temp::<bool>(base_id.with("popup_open")))
        .unwrap_or(false);
    let target_open = expanded || running || was_hovered || popup_open;
    let target = if target_open { 1.0 } else { 0.0 };
    let t = ui
        .ctx()
        .animate_value_with_time(base_id.with("expand"), target, 0.20);
    if (t - target).abs() > 0.002 {
        ui.ctx().request_repaint_after(transition_frame_time(ui.ctx()));
    }

    const COLLAPSED_W: f32 = 30.0;
    const HEIGHT: f32 = 30.0;
    const PAD_L: f32 = 10.0;
    const ICON_SLOT: f32 = 16.0;
    const GAP: f32 = 7.0;
    const PAD_R: f32 = 11.0;
    const RADIUS: u8 = 10;
    let full_w = (PAD_L + ICON_SLOT + GAP + galley.size().x + PAD_R).max(COLLAPSED_W);
    let w = COLLAPSED_W + (full_w - COLLAPSED_W) * t.clamp(0.0, 1.0);
    let (rect, resp) = ui.allocate_exact_size(vec2(w, HEIGHT), Sense::click());
    let hovered = resp.hovered();
    if hovered != was_hovered {
        ui.memory_mut(|m| {
            m.data.insert_temp(base_id.with("hovered"), hovered);
        });
        // 进入/离开的那一帧只登记 hover，催下一帧立刻开始展开或收回。
        ui.ctx().request_repaint();
    }

    let vis = t.clamp(0.0, 1.0);
    if vis > 0.004 {
        let rr = CornerRadius::same(RADIUS);
        ui.painter()
            .rect_filled(rect, rr, with_alpha(p.card, vis));
        ui.painter().rect_stroke(
            rect,
            rr,
            egui::Stroke::new(1.0, with_alpha(p.line, vis)),
            egui::StrokeKind::Inside,
        );
    }

    // 图标从折叠态的中心（距右缘 15px）平滑移向展开态图标槽中心。
    let rest_distance = COLLAPSED_W / 2.0;
    let open_icon_x = PAD_L + ICON_SLOT / 2.0;
    let open_distance = full_w - open_icon_x;
    let icon_cx = rect.right() - (rest_distance + (open_distance - rest_distance) * vis);
    let engaged = hovered || was_hovered || popup_open;
    let icon_color = if running || engaged {
        p.ink
    } else if expanded {
        p.accent
    } else {
        p.muted
    };
    paint_chip_icon(
        ui,
        egui::pos2(icon_cx, rect.center().y),
        icon,
        icon_color,
    );

    // 文字在宽度让出足够空间后渐显；超出的部分按控件矩形裁掉，避免扩张中途
    // 文字跑到相邻 chip 上。
    let text_vis = ((vis - 0.25) / 0.55).clamp(0.0, 1.0);
    if text_vis > 0.01 {
        let tx = rect.left() + PAD_L + ICON_SLOT + GAP;
        let ty = rect.center().y - galley.size().y / 2.0;
        let clip = ui.clip_rect().intersect(rect);
        let painter = ui.painter().with_clip_rect(clip);
        painter.galley(
            egui::pos2(tx, ty),
            galley,
            with_alpha(p.ink, text_vis),
        );
    }

    // 只有“正在运行”的线路/进度 chip 才绕边转；静止态和限速档位不转。
    if running {
        paint_running_border(ui, rect, RADIUS as f32, p.accent, vis);
        ui.ctx().request_repaint_after(running_frame_time(ui.ctx()));
    }
    resp
}

/// 记录某个状态 chip 的下拉菜单是否打开。打开期间继续占用展开宽度，
/// 这样鼠标移进弹出菜单时 chip 不会突然缩回图标。
pub fn set_chip_popup_open(ui: &Ui, icon: ChipIcon, open: bool) {
    let base_id = ui.make_persistent_id(("adl_status_chip", icon as u8));
    ui.memory_mut(|m| {
        m.data.insert_temp(base_id.with("popup_open"), open);
    });
}

fn with_alpha(c: Color32, a: f32) -> Color32 {
    let alpha = (c.a() as f32 * a.clamp(0.0, 1.0)).round() as u8;
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), alpha)
}

/// 圆角矩形周长上按距离 `s` 取点（从顶边左上圆角之后开始，顺时针一圈）。
///
/// 不使用 `Painter::rect_stroke` 来做移动亮线，因为那是整圈同色；这里需要
/// 沿真实周长均匀取样，才能在四条直边与四个圆角之间匀速“绕圈”。
fn rounded_outline_point(rect: Rect, radius: f32, s: f32) -> egui::Pos2 {
    let r = radius
        .max(0.0)
        .min(rect.width() / 2.0)
        .min(rect.height() / 2.0);
    let w = rect.width();
    let h = rect.height();
    let top = (w - 2.0 * r).max(0.0);
    let side = (h - 2.0 * r).max(0.0);
    let arc = std::f32::consts::FRAC_PI_2 * r;
    let total = 2.0 * top + 2.0 * side + 4.0 * arc;
    if total <= f32::EPSILON {
        return rect.left_top();
    }
    let mut d = s.rem_euclid(total);
    let mut take = |len: f32| -> bool {
        if d <= len {
            true
        } else {
            d -= len;
            false
        }
    };
    // 1. 顶边：左上圆角终点 → 右上圆角起点
    if take(top) {
        return egui::pos2(rect.left() + r + d, rect.top());
    }
    // 2. 右上圆角：-90° → 0°
    if take(arc) {
        let a = -std::f32::consts::FRAC_PI_2 + d / r.max(f32::EPSILON);
        return egui::pos2(rect.right() - r + r * a.cos(), rect.top() + r + r * a.sin());
    }
    // 3. 右边
    if take(side) {
        return egui::pos2(rect.right(), rect.top() + r + d);
    }
    // 4. 右下圆角：0° → 90°
    if take(arc) {
        let a = d / r.max(f32::EPSILON);
        return egui::pos2(
            rect.right() - r + r * a.cos(),
            rect.bottom() - r + r * a.sin(),
        );
    }
    // 5. 底边（从右往左）
    if take(top) {
        return egui::pos2(rect.right() - r - d, rect.bottom());
    }
    // 6. 左下圆角：90° → 180°
    if take(arc) {
        let a = std::f32::consts::FRAC_PI_2 + d / r.max(f32::EPSILON);
        return egui::pos2(
            rect.left() + r + r * a.cos(),
            rect.bottom() - r + r * a.sin(),
        );
    }
    // 7. 左边（从下往上）
    if take(side) {
        return egui::pos2(rect.left(), rect.bottom() - r - d);
    }
    // 8. 左上圆角：180° → 270°
    let a = std::f32::consts::PI + d / r.max(f32::EPSILON);
    egui::pos2(rect.left() + r + r * a.cos(), rect.top() + r + r * a.sin())
}

/// 沿圆角边框画一段带拖尾的强调色亮线（“正在运行”的绕边转）。
fn paint_running_border(ui: &Ui, rect: Rect, radius: f32, color: Color32, visibility: f32) {
    if visibility <= 0.01 {
        return;
    }
    let r = radius
        .max(0.0)
        .min(rect.width() / 2.0)
        .min(rect.height() / 2.0);
    let straight = ((rect.width() - 2.0 * r).max(0.0) + (rect.height() - 2.0 * r).max(0.0)) * 2.0;
    let perimeter = straight + 4.0 * std::f32::consts::FRAC_PI_2 * r;
    if perimeter <= 1.0 {
        return;
    }
    let time = ui.input(|i| i.time) as f32;
    // 约 1.8 秒一圈；亮线占周长的 30%，分 20 段做渐变压尾。
    // 30fps 下每圈约 55 帧，沿圆角边界走仍然连续。
    let head = (time * 0.55).fract();
    let tail_len = 0.30;
    const SEGMENTS: usize = 20;
    let painter = ui.painter();
    for j in 0..SEGMENTS {
        let u0 = head - tail_len * (1.0 - j as f32 / SEGMENTS as f32);
        let u1 = head - tail_len * (1.0 - (j + 1) as f32 / SEGMENTS as f32);
        let fade = ((j + 1) as f32 / SEGMENTS as f32).powf(1.6);
        let p0 = rounded_outline_point(rect, r, u0 * perimeter);
        let p1 = rounded_outline_point(rect, r, u1 * perimeter);
        painter.line_segment(
            [p0, p1],
            egui::Stroke::new(1.9, with_alpha(color, fade * visibility)),
        );
    }
    // 头部一个略粗的小圆点，圆角/直边过渡处也不会出现断口气。
    let tip = rounded_outline_point(rect, r, head * perimeter);
    painter.circle_filled(tip, 1.45, with_alpha(color, visibility));
}

fn chip_impl(
    ui: &mut Ui,
    label: &str,
    dot: Option<Color32>,
    icon: Option<ChipIcon>,
    active: bool,
) -> Response {
    let th = Theme::from_ui(ui);
    let p = &th.palette;

    let font = FontId::proportional(th.text.small);
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, p.ink);

    let pad_x = 10.0;
    // 圆点占 10px；图标占 16px（含右侧 4px 空隙）
    let lead_w = match (dot.is_some(), icon.is_some()) {
        (true, _) => 12.0,
        (_, true) => 17.0,
        _ => 0.0,
    };
    let w = pad_x * 2.0 + lead_w + galley.size().x;
    let h = 26.0;

    let (rect, resp) = ui.allocate_exact_size(vec2(w, h), Sense::click());

    let bg = if active {
        p.accent_soft
    } else if resp.hovered() {
        p.hover_bg
    } else {
        Color32::TRANSPARENT
    };
    if bg != Color32::TRANSPARENT {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(th.radius.pill), bg);
    }

    let color = if active { p.accent } else { p.muted };
    let mut tx = rect.left() + pad_x;
    if let Some(c) = dot {
        ui.painter()
            .circle_filled(egui::pos2(tx + 3.0, rect.center().y), 3.2, c);
        tx += lead_w;
    } else if let Some(ic) = icon {
        paint_chip_icon(ui, egui::pos2(tx + 6.6, rect.center().y), ic, color);
        tx += lead_w;
    }
    ui.painter().galley(
        egui::pos2(tx, rect.center().y - galley.size().y / 2.0),
        galley,
        color,
    );

    resp
}

/// 分段选择器（并发档位、热力图范围切换）。
///
/// 返回 `Some(值)` 表示本帧用户点选了另一个选项。
///
/// `id_salt` 必须**每个调用点都不一样**：格子的交互 id 是
/// `ui.scope_id().with((id_salt, i))`，而 `ui.scope_id()` 在同一张页面里
/// 对所有卡片都是同一个值 —— 同页放两个分段控件（设置页的"并发上限"和
/// "同时下载"）时 id 会逐格撞车，点前者的第 4 格后者的第 4 格也一起响应，
/// 表现为"调同时下载把并发上限也改了，而且并发手动调不动"。
pub fn segmented<T: PartialEq + Copy>(
    ui: &mut Ui,
    id_salt: &str,
    current: T,
    items: &[(T, &str)],
) -> Option<T> {
    let th = Theme::from_ui(ui);
    let p = &th.palette;
    let font = FontId::proportional(th.text.small);

    let pad_x = 12.0;
    let h = 28.0;
    let widths: Vec<f32> = items
        .iter()
        .map(|(_, label)| {
            let g = ui
                .painter()
                .layout_no_wrap((*label).to_owned(), font.clone(), p.ink);
            g.size().x + pad_x * 2.0
        })
        .collect();
    let total: f32 = widths.iter().sum();
    let (bg_rect, _) = ui.allocate_exact_size(vec2(total + 4.0, h + 4.0), Sense::hover());
    ui.painter()
        .rect_filled(bg_rect, CornerRadius::same(th.radius.pill), p.hover_bg);

    let mut picked = None;
    let mut x = bg_rect.left() + 2.0;
    for (i, (value, label)) in items.iter().enumerate() {
        let rect = Rect::from_min_size(egui::pos2(x, bg_rect.top() + 2.0), vec2(widths[i], h));
        let resp = ui.interact(rect, ui.scope_id().with((id_salt, i)), Sense::click());
        let on = *value == current;
        // 自绘控件必须自己登记 WidgetInfo，否则屏幕阅读器（以及任何基于
        // UI Automation 的自动化）看不到这一格 —— 界面上明明有"8"，
        // 控件树里却什么都没有。
        resp.widget_info(|| WidgetInfo::selected(Role::RadioButton, true, on, *label));
        if on {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(th.radius.pill), p.card);
        }
        let color = if on {
            p.accent
        } else if resp.hovered() {
            p.ink
        } else {
            p.muted
        };
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            *label,
            font.clone(),
            color,
        );
        if resp.clicked() && !on {
            picked = Some(*value);
        }
        x += widths[i];
    }
    picked
}

/// 热力图（GitHub 贡献图那种）：`cells` 是 `(列, 行, 强度 0..=4)`。
///
/// 只负责画格子与 5 档配色；日期与统计由调用方算好传进来 ——
/// 这样周/月/年三种视图都能复用同一个控件。
///
/// 格子整体**水平居中**：周视图只有 7 格，靠左放会显得整张卡片空得莫名其妙。
pub fn heatmap(ui: &mut Ui, cells: &[(usize, usize, u8)], cols: usize, rows: usize) {
    let th = Theme::from_ui(ui);
    let p = &th.palette;

    let gap = 3.0;
    let cell = ((ui.available_width() - gap * (cols as f32 - 1.0)) / cols.max(1) as f32)
        .clamp(6.0, 18.0);
    let h = rows as f32 * cell + gap * (rows as f32 - 1.0);
    let w = cols as f32 * cell + gap * (cols as f32 - 1.0);
    let full_w = ui.available_width();
    let (slot, _) = ui.allocate_exact_size(vec2(full_w, h), Sense::hover());
    let rect = Rect::from_min_size(
        egui::pos2(slot.left() + ((full_w - w) * 0.5).max(0.0), slot.top()),
        vec2(w, h),
    );

    let levels = [
        p.hover_bg,
        p.accent.gamma_multiply(0.22),
        p.accent.gamma_multiply(0.42),
        p.accent.gamma_multiply(0.66),
        p.accent,
    ];

    for (c, r, level) in cells {
        if *c >= cols || *r >= rows {
            continue;
        }
        let x = rect.left() + *c as f32 * (cell + gap);
        let y = rect.top() + *r as f32 * (cell + gap);
        let cr = Rect::from_min_size(egui::pos2(x, y), vec2(cell, cell));
        ui.painter().rect_filled(
            cr,
            CornerRadius::same(2),
            levels[(*level as usize).min(4)],
        );
    }
}

/// 主页统计卡片：大数字 + 小标题。
pub fn stat_card(ui: &mut Ui, value: &str, label: &str, tone: Color32) {
    let th = Theme::from_ui(ui);
    card(ui, |ui| {
        ui.vertical(|ui| {
            ui.label(egui::RichText::new(value).size(22.0).strong().color(tone));
            ui.add_space(2.0);
            ui.label(
                egui::RichText::new(label)
                    .size(th.text.small)
                    .color(th.palette.muted),
            );
        });
    });
}

/// 侧栏显隐按钮。
///
/// 图标**固定不变**：一个带竖向分隔线的圆角矩形（左边那块 = 侧栏）。
///
/// 早先画的是"点下去会变成什么"——展开时画带分隔线的方框、收起时画三条
/// 横线。用户反馈"收起来之后图标变了个样，像换了个按钮"，所以改成始终
/// 画同一个符号。`_will_expand` 保留在签名里是为了让调用方继续表达意图，
/// 图标本身不再依赖它。
pub fn sidebar_toggle(ui: &mut Ui, rect: Rect, _will_expand: bool) -> bool {
    let th = Theme::from_ui(ui);
    let p = &th.palette;
    let resp = ui.interact(
        rect,
        ui.scope_id().with("adl_sidebar_toggle"),
        Sense::click(),
    );
    if resp.hovered() {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(6), p.hover_bg);
    }
    let fg = if resp.hovered() { p.ink } else { p.muted };
    let stroke = egui::Stroke::new(1.2, fg);
    let c = rect.center();

    let outer = Rect::from_center_size(c, vec2(14.0, 11.2));
    ui.painter()
        .rect_stroke(outer, CornerRadius::same(2), stroke, egui::StrokeKind::Inside);
    let x = outer.left() + 4.6;
    ui.painter().line_segment(
        [
            egui::pos2(x, outer.top() + 1.0),
            egui::pos2(x, outer.bottom() - 1.0),
        ],
        stroke,
    );

    resp.clicked()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounded_outline_is_continuous_and_inside_rect() {
        let rect = Rect::from_min_size(egui::pos2(10.0, 20.0), vec2(100.0, 40.0));
        let r = 10.0f32;
        let top = 100.0 - 2.0 * r;
        let side = 40.0 - 2.0 * r;
        let arc = std::f32::consts::FRAC_PI_2 * r;
        let perimeter = 2.0 * top + 2.0 * side + 4.0 * arc;

        let start = rounded_outline_point(rect, r, 0.0);
        assert!((start.x - (rect.left() + r)).abs() < 0.01);
        assert!((start.y - rect.top()).abs() < 0.01);

        // 半圈恰好落在右下圆角结束、底边开始处。
        let half = rounded_outline_point(rect, r, perimeter / 2.0);
        assert!((half.x - (rect.right() - r)).abs() < 0.05, "{half:?}");
        assert!((half.y - rect.bottom()).abs() < 0.05, "{half:?}");

        // 任意取样都不能跑出控件矩形；负数 / 超过一周按取模回绕。
        for i in 0..97 {
            let s = perimeter * i as f32 / 96.0;
            for sample in [s, s - perimeter, s + perimeter] {
                let p = rounded_outline_point(rect, r, sample);
                assert!(p.x >= rect.left() - 0.01 && p.x <= rect.right() + 0.01, "{p:?}");
                assert!(p.y >= rect.top() - 0.01 && p.y <= rect.bottom() + 0.01, "{p:?}");
            }
        }
    }

    #[test]
    fn running_border_keeps_30fps_even_in_low_power_mode() {
        let ctx = egui::Context::default();
        assert_eq!(running_frame_time(&ctx), std::time::Duration::from_millis(33));
        set_low_power_mode(&ctx, true);
        // 电池供电只降低数据刷新频率，不把绕边动画降帧。
        assert_eq!(running_frame_time(&ctx), std::time::Duration::from_millis(33));
        // 短过渡仍可在省电模式降到 30fps。
        assert_eq!(transition_frame_time(&ctx), std::time::Duration::from_millis(33));
    }
}
