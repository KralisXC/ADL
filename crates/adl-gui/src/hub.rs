//! 顶栏右上角合并后的「下载概况」浮层。
//!
//! 参考 DSH 的侧栏信息卡：白底、柔和描边与阴影、细分隔线、弱化的小节标题、
//! 彩色分段进度条、带状态圆标的紧凑列表。内容全部换成下载器自己的概念：
//! 实时速度 / 活跃线路 / 任务分布、同进程可调的并发与限速档位、当前任务摘要。
//! 这里只负责画和收集意图，真正的配置落盘、暂停/继续由调用方执行。

use std::cmp::Reverse;

use adl_ui::{ChipIcon, Theme};
use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontId, Layout, Rect, RichText, Sense, Stroke, Ui,
    UiBuilder, vec2,
};

use crate::{
    TaskView, display_name, format_bytes, format_speed, format_speed_unit, platform, status_style_task,
};

const BLUE: Color32 = Color32::from_rgb(0x3B, 0x82, 0xF6);
const GREEN: Color32 = Color32::from_rgb(0x2E, 0x8B, 0x74);
const AMBER: Color32 = Color32::from_rgb(0xD3, 0x93, 0x2E);
const TRACK: Color32 = Color32::from_rgb(0xE9, 0xEF, 0xEE);
const SOFT: Color32 = Color32::from_rgb(0xF2, 0xF6, 0xF5);

/// 顶栏合并按钮需要的聚合数字（只在锁内扫一遍，不克隆任务）。
#[derive(Clone, Copy, Default)]
pub(crate) struct HubStats {
    pub total: usize,
    pub running: usize,
    pub queued: usize,
    pub paused: usize,
    pub done: usize,
    pub failed: usize,
    pub conns: u32,
    pub speed_bps: u64,
    pub bytes_done: u64,
    pub bytes_total: u64,
}

impl HubStats {
    /// 折叠按钮展开时显示的短摘要；运行中优先显示任务数和实时总速度。
    pub(crate) fn chip_label(&self) -> String {
        if self.running > 0 {
            let speed = if self.speed_bps > 0 {
                format_speed(self.speed_bps)
            } else {
                "连接中".to_string()
            };
            format!("下载中 {} · {}", self.running, speed)
        } else if self.queued > 0 {
            format!("排队 {} · 完成 {}/{}", self.queued, self.done, self.total)
        } else if self.total == 0 {
            "下载概况".to_string()
        } else {
            format!("完成 {} / {}", self.done, self.total)
        }
    }
}

/// 浮层里用户触发的动作。一次最多触发一个“跳转/批量动作”，限速与并发可同时改。
#[derive(Default)]
pub(crate) struct HubAction {
    pub open_tasks: bool,
    pub open_settings: bool,
    pub open_task: Option<u64>,
    pub clear_finished: bool,
    pub pause_all: bool,
    pub resume_all: bool,
    pub picked_limit: Option<u64>,
    pub picked_connections: Option<u64>,
}

fn with_alpha(c: Color32, a: f32) -> Color32 {
    let alpha = (c.a() as f32 * a.clamp(0.0, 1.0)).round() as u8;
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), alpha)
}

/// 画右侧浮层内容。外层宽度固定 360，调用方负责 Popup 的圆角/阴影外框。
pub(crate) fn hub_panel(
    ui: &mut Ui,
    tasks: &[TaskView],
    stats: &HubStats,
    cfg_limit: u64,
    cfg_unit: &str,
    cfg_connections: u64,
    power: &platform::PowerStatus,
    low_power: bool,
) -> HubAction {
    let th = Theme::from_ui(ui);
    let p = th.palette.clone();
    let r = th.radius.clone();
    let mut act = HubAction::default();

    ui.set_width(360.0);
    ui.spacing_mut().item_spacing = vec2(6.0, 3.0);

    // ── 顶部标题 + 运行状态胶囊 ─────────────────────────────────────
    ui.horizontal(|ui| {
        ui.label(RichText::new("下载概况").size(12.0).color(p.muted));
        ui.with_layout(Layout::right_to_left(egui::Align::Center), |ui| {
            let (txt, color): (String, Color32) = if stats.running > 0 {
                ("运行中".to_string(), BLUE)
            } else if stats.queued > 0 {
                ("排队中".to_string(), AMBER)
            } else if stats.paused > 0 {
                (format!("已暂停 {}", stats.paused), AMBER)
            } else if stats.failed > 0 {
                (format!("失败 {}", stats.failed), p.danger)
            } else {
                ("空闲".to_string(), p.muted)
            };
            status_pill(ui, &txt, color);
            if low_power {
                ui.add_space(4.0);
                let (batt_txt, batt_color) = if !power.on_ac {
                    match power.battery_percent {
                        Some(pct) => (
                            format!("电池 {pct}%"),
                            if pct <= 20 { p.danger } else { AMBER },
                        ),
                        None => ("省电模式".to_string(), AMBER),
                    }
                } else {
                    ("省电模式".to_string(), AMBER)
                };
                status_pill(ui, &batt_txt, batt_color);
            }
        });
    });

    // ── 总进度主视觉 ────────────────────────────────────────────────
    ui.horizontal(|ui| {
        ui.label(RichText::new("总进度").size(11.5).color(p.muted));
        ui.with_layout(Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(
                RichText::new(format!("{} 个任务", stats.total))
                    .size(11.0)
                    .color(p.muted),
            );
        });
    });
    let ratio = if stats.bytes_total > 0 {
        (stats.bytes_done as f64 / stats.bytes_total as f64).clamp(0.0, 1.0)
    } else {
        0.0
    };
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        ui.label(
            RichText::new(format_bytes(stats.bytes_done))
                .size(21.0)
                .strong()
                .color(p.ink),
        );
        ui.label(
            RichText::new(format!("/ {}", format_bytes(stats.bytes_total)))
                .size(12.0)
                .color(p.muted),
        );
        ui.with_layout(Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(
                RichText::new(format!("{:.1}%", ratio * 100.0))
                    .size(16.0)
                    .strong()
                    .color(if stats.running > 0 { BLUE } else { p.accent }),
            );
        });
    });
    paint_overall_bar(ui, tasks, stats, ratio, &p);

    divider(ui, &p);

    // ── 实时状态（三行，参考“环境”卡片）──────────────────────────
    section_label(ui, "实时状态", &p);
    let speed_txt = if stats.running == 0 {
        "—".to_string()
    } else if stats.speed_bps > 0 {
        format_speed(stats.speed_bps)
    } else {
        "连接中…".to_string()
    };
    metric_row(
        ui,
        ChipIcon::Gauge,
        "当前速度",
        &speed_txt,
        if stats.running > 0 && stats.speed_bps > 0 {
            p.ink
        } else {
            p.muted
        },
        &p,
    );
    let conns_color = if stats.running > 0 { p.ink } else { p.muted };
    metric_row(
        ui,
        ChipIcon::Lines,
        "活跃线路",
        &format!("{} 条", stats.conns),
        conns_color,
        &p,
    );
    metric_row(
        ui,
        ChipIcon::Stack,
        "进行中",
        &format!(
            "{} 下载{}",
            stats.running,
            if stats.queued > 0 {
                format!(" · {} 排队", stats.queued)
            } else {
                String::new()
            }
        ),
        if stats.running > 0 { p.ink } else { p.muted },
        &p,
    );

    divider(ui, &p);

    // ── 线路 / 限速：在面板里直接调，不再分散成两个弹出菜单 ─────────
    section_label(ui, "线路与限速", &p);
    control_header(
        ui,
        "单任务并发上限",
        &format!("{} 条", cfg_connections),
        if cfg_connections == 0 { p.muted } else { p.ink },
        &p,
    );
    let conns_options: [(u64, &str); 6] =
        [(4, "4"), (8, "8"), (12, "12"), (16, "16"), (32, "32"), (64, "64")];
    if let Some(v) = option_strip(
        ui,
        "adl_hub_conns",
        &conns_options,
        cfg_connections,
        &p,
        &r,
    ) {
        act.picked_connections = Some(v);
    }

    control_header(
        ui,
        "全局限速档位",
        &if cfg_limit == 0 {
            "不限速".to_string()
        } else {
            format_speed_unit(cfg_limit, cfg_unit)
        },
        if cfg_limit == 0 { p.muted } else { p.accent },
        &p,
    );
    let limit_options: [(u64, &str); 5] = [
        (0, "不限"),
        (1 << 20, "1M"),
        (2 << 20, "2M"),
        (5 << 20, "5M"),
        (10 << 20, "10M"),
    ];
    if let Some(v) = option_strip(ui, "adl_hub_limit", &limit_options, cfg_limit, &p, &r) {
        act.picked_limit = Some(v);
    }

    divider(ui, &p);

    // ── 任务列表（最多三行，其余去任务页）──────────────────────────
    ui.horizontal(|ui| {
        ui.label(RichText::new("任务").size(12.0).color(p.muted));
        if stats.total > 0 {
            ui.label(
                RichText::new(format!("{}", stats.total))
                    .size(10.5)
                    .color(p.muted),
            );
        }
        ui.with_layout(Layout::right_to_left(egui::Align::Center), |ui| {
            if stats.total > 0 {
                let more = if stats.total > 3 {
                    format!("全部 {} 个 ›", stats.total)
                } else {
                    "任务列表 ›".to_string()
                };
                if link_text(ui, &more, p.accent).clicked() {
                    act.open_tasks = true;
                }
                if stats.done > 0 {
                    ui.add_space(4.0);
                    if link_text(ui, "清空已完成", p.muted).clicked() {
                        act.clear_finished = true;
                    }
                }
            }
        });
    });

    if tasks.is_empty() {
        ui.add_space(4.0);
        ui.label(RichText::new("还没有下载任务").size(12.5).color(p.ink));
        ui.label(
            RichText::new("点左上角「+ 新建下载」，任务会在这里和右上角同步出现。")
                .size(11.0)
                .color(p.muted),
        );
        ui.add_space(4.0);
    } else {
        let mut ordered: Vec<&TaskView> = tasks.iter().collect();
        ordered.sort_by_key(|t| (task_rank(&t.status), Reverse(t.id)));
        for t in ordered.iter().take(3) {
            if hub_task_row(ui, t, &p) {
                act.open_task = Some(t.id);
            }
        }
    }

    divider(ui, &p);

    // ── 底部快捷动作 ───────────────────────────────────────────────
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        if stats.running > 0 || stats.queued > 0 {
            if hub_button(ui, "全部暂停", false, &p, &r).clicked() {
                act.pause_all = true;
            }
        }
        if stats.paused > 0 || stats.failed > 0 {
            if hub_button(ui, "全部继续", false, &p, &r).clicked() {
                act.resume_all = true;
            }
        }
        ui.with_layout(Layout::right_to_left(egui::Align::Center), |ui| {
            if hub_button(ui, "设置", false, &p, &r).clicked() {
                act.open_settings = true;
            }
            if hub_button(ui, "任务列表", true, &p, &r).clicked() {
                act.open_tasks = true;
            }
        });
    });

    act
}

fn task_rank(status: &str) -> u8 {
    match status {
        "downloading" => 0,
        "queued" => 1,
        "paused" => 2,
        "failed" => 3,
        _ => 4,
    }
}

fn divider(ui: &mut Ui, p: &adl_ui::theme::Palette) {
    ui.add_space(2.0);
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter().line_segment(
        [rect.left_center(), rect.right_center()],
        Stroke::new(1.0, p.hair),
    );
    ui.add_space(1.0);
}

fn section_label(ui: &mut Ui, text: &str, p: &adl_ui::theme::Palette) {
    ui.label(RichText::new(text).size(12.0).color(p.muted));
}

fn status_pill(ui: &mut Ui, text: &str, color: Color32) {
    let font = FontId::proportional(11.0);
    let galley = ui.painter().layout_no_wrap(text.to_string(), font, color);
    let w = galley.size().x + 25.0;
    let (rect, _) = ui.allocate_exact_size(vec2(w, 21.0), Sense::hover());
    ui.painter().rect_filled(
        rect,
        CornerRadius::same(10),
        with_alpha(color, 0.12),
    );
    ui.painter()
        .circle_filled(egui::pos2(rect.left() + 9.0, rect.center().y), 2.7, color);
    ui.painter().galley(
        egui::pos2(
            rect.left() + 15.0,
            rect.center().y - galley.size().y / 2.0,
        ),
        galley,
        color,
    );
}

fn bar_colors(status: &str, p: &adl_ui::theme::Palette) -> (Color32, Color32) {
    match status {
        "completed" => (GREEN, with_alpha(GREEN, 0.16)),
        "downloading" => (BLUE, with_alpha(BLUE, 0.15)),
        "paused" => (AMBER, with_alpha(AMBER, 0.16)),
        "failed" => (p.danger, with_alpha(p.danger, 0.15)),
        _ => (Color32::from_rgb(0x9C, 0xAA, 0xA8), Color32::from_rgb(0xE8, 0xED, 0xEC)),
    }
}

/// 整条进度带：每个任务占与其大小成比例的槽；槽内浅色是未完成，深色是已写。
/// 空任务 / 未知总长走浅灰槽，这样多任务时也能看出各自占比和进度，比单一
/// 进度条更贴近下载器的工作状态，同时保留参考图那种多色分段条。
fn paint_overall_bar(
    ui: &mut Ui,
    tasks: &[TaskView],
    stats: &HubStats,
    ratio: f64,
    p: &adl_ui::theme::Palette,
) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 10.0), Sense::hover());
    let track_r = CornerRadius::same(5);
    ui.painter().rect_filled(rect, track_r, TRACK);
    if tasks.is_empty() || stats.bytes_total == 0 {
        // 没有可用大小信息时至少给一条短的强调色起点，避免看着像坏掉的空槽。
        if ratio > 0.0 {
            let w = (rect.width() * ratio as f32).clamp(2.0, rect.width());
            let fill = Rect::from_min_size(rect.min, vec2(w, rect.height()));
            ui.painter().rect_filled(fill, track_r, p.accent);
        }
        return;
    }

    let mut slots: Vec<&TaskView> = tasks.iter().filter(|t| t.total > 0).collect();
    slots.sort_by_key(|t| (task_rank(&t.status), Reverse(t.id)));
    if slots.is_empty() {
        return;
    }
    let gap = if slots.len() > 1 && slots.len() <= 32 {
        2.0f32
    } else {
        0.0
    };
    let usable = (rect.width() - gap * slots.len().saturating_sub(1) as f32).max(0.0);
    let painter = ui.painter().with_clip_rect(rect);
    let mut x = rect.left();
    for t in slots {
        let sw = (usable as f64 * t.total as f64 / stats.bytes_total as f64) as f32;
        if sw < 0.01 {
            continue;
        }
        let slot = Rect::from_min_size(egui::pos2(x, rect.top()), vec2(sw, rect.height()));
        let (strong, soft) = bar_colors(&t.status, p);
        let rr = CornerRadius::same(3);
        painter.rect_filled(slot, rr, soft);
        let frac = if t.status == "completed" {
            1.0
        } else {
            (t.completed.min(t.total) as f32 / t.total as f32).clamp(0.0, 1.0)
        };
        if frac > 0.0 {
            let fw = (sw * frac).max(1.0).min(sw);
            let fill = Rect::from_min_size(slot.min, vec2(fw, slot.height()));
            painter.rect_filled(fill, rr, strong);
        }
        x += sw + gap;
    }
}

fn metric_row(
    ui: &mut Ui,
    icon: ChipIcon,
    label: &str,
    value: &str,
    value_color: Color32,
    p: &adl_ui::theme::Palette,
) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 22.0), Sense::hover());
    let cy = rect.center().y;
    adl_ui::widgets::paint_chip_icon(ui, egui::pos2(rect.left() + 9.0, cy), icon, p.muted);
    let painter = ui.painter();
    painter.text(
        egui::pos2(rect.left() + 27.0, cy),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(12.2),
        p.muted,
    );
    painter.text(
        egui::pos2(rect.right() - 1.0, cy),
        Align2::RIGHT_CENTER,
        value,
        FontId::proportional(12.4),
        value_color,
    );
}

fn control_header(
    ui: &mut Ui,
    label: &str,
    value: &str,
    value_color: Color32,
    p: &adl_ui::theme::Palette,
) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 19.0), Sense::hover());
    let cy = rect.center().y;
    let painter = ui.painter();
    painter.text(
        egui::pos2(rect.left() + 1.0, cy),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(11.8),
        p.ink,
    );
    painter.text(
        egui::pos2(rect.right() - 1.0, cy),
        Align2::RIGHT_CENTER,
        value,
        FontId::proportional(11.8),
        value_color,
    );
}

fn option_strip(
    ui: &mut Ui,
    id_salt: &str,
    options: &[(u64, &str)],
    current: u64,
    p: &adl_ui::theme::Palette,
    r: &adl_ui::theme::Radius,
) -> Option<u64> {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 29.0), Sense::hover());
    ui.painter()
        .rect_filled(rect, CornerRadius::same(r.nav), SOFT);
    let inner = rect.shrink(3.0);
    let gap = 2.0f32;
    let n = options.len().max(1) as f32;
    let w = (inner.width() - gap * (n - 1.0)) / n;
    let mut picked = None;
    for (i, (v, label)) in options.iter().enumerate() {
        let x = inner.left() + i as f32 * (w + gap);
        let item = Rect::from_min_size(egui::pos2(x, inner.top()), vec2(w, inner.height()));
        let resp = ui.interact(
            item,
            ui.make_persistent_id((id_salt, i)),
            Sense::click(),
        );
        let selected = current == *v;
        let cr = CornerRadius::same(r.button);
        if selected {
            ui.painter().rect_filled(item, cr, p.card);
            ui.painter().rect_stroke(
                item,
                cr,
                Stroke::new(1.0, p.line),
                egui::StrokeKind::Inside,
            );
        } else if resp.hovered() {
            ui.painter()
                .rect_filled(item, cr, with_alpha(p.card, 0.72));
        }
        if resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        let color = if selected {
            p.accent
        } else if resp.hovered() {
            p.ink
        } else {
            p.muted
        };
        ui.painter().text(
            item.center(),
            Align2::CENTER_CENTER,
            *label,
            FontId::proportional(11.5),
            color,
        );
        if resp.clicked() {
            picked = Some(*v);
        }
    }
    picked
}

fn link_text(ui: &mut Ui, text: &str, color: Color32) -> egui::Response {
    let resp = ui.add(
        egui::Label::new(RichText::new(text).size(11.2).color(color))
            .sense(Sense::click()),
    );
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp
}

fn hub_button(
    ui: &mut Ui,
    text: &str,
    primary: bool,
    p: &adl_ui::theme::Palette,
    r: &adl_ui::theme::Radius,
) -> egui::Response {
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_string(), FontId::proportional(12.0), p.ink);
    let w = (galley.size().x + 25.0).max(54.0);
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 30.0), Sense::click());
    let hovered = resp.hovered();
    let cr = CornerRadius::same(r.nav);
    if primary {
        let bg = if hovered { p.accent_hover } else { p.accent };
        ui.painter().rect_filled(rect, cr, bg);
        ui.painter().galley(
            egui::pos2(
                rect.center().x - galley.size().x / 2.0,
                rect.center().y - galley.size().y / 2.0,
            ),
            galley,
            Color32::WHITE,
        );
    } else {
        let bg = if hovered { p.accent_soft } else { p.card };
        let stroke = if hovered { p.accent } else { p.line };
        ui.painter().rect_filled(rect, cr, bg);
        ui.painter().rect_stroke(
            rect,
            cr,
            Stroke::new(1.0, stroke),
            egui::StrokeKind::Inside,
        );
        ui.painter().galley(
            egui::pos2(
                rect.center().x - galley.size().x / 2.0,
                rect.center().y - galley.size().y / 2.0,
            ),
            galley,
            if hovered { p.accent } else { p.ink },
        );
    }
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp
}

/// 一行任务：状态圆标 + 文件名 + 右侧速度/百分比 + 底部细进度条。
fn hub_task_row(
    ui: &mut Ui,
    t: &TaskView,
    p: &adl_ui::theme::Palette,
) -> bool {
    let name = display_name(t);
    let (status_txt, raw_color) = status_style_task(&t.status, t.stopping);
    let color = if t.status == "downloading" && !t.stopping {
        BLUE
    } else {
        raw_color
    };
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 40.0), Sense::hover());
    let resp = ui.interact(
        rect,
        ui.make_persistent_id(("adl_hub_task", t.id)),
        Sense::click(),
    );
    if resp.hovered() {
        ui.painter()
            .rect_filled(rect.expand2(vec2(4.0, 1.0)), CornerRadius::same(8), p.hover_bg);
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }

    // 左侧状态标记：完成是绿底白勾，失败是红底白叉，其余用细圆环。
    let mark = egui::pos2(rect.left() + 10.0, rect.top() + 13.0);
    let painter = ui.painter();
    match t.status.as_str() {
        "completed" => {
            painter.circle_filled(mark, 6.2, GREEN);
            painter.add(egui::Shape::line(
                vec![
                    mark + vec2(-2.8, 0.1),
                    mark + vec2(-0.8, 2.1),
                    mark + vec2(3.0, -2.1),
                ],
                Stroke::new(1.5, Color32::WHITE),
            ));
        }
        "failed" => {
            painter.circle_filled(mark, 6.2, p.danger);
            painter.line_segment(
                [mark + vec2(-2.3, -2.3), mark + vec2(2.3, 2.3)],
                Stroke::new(1.5, Color32::WHITE),
            );
            painter.line_segment(
                [mark + vec2(2.3, -2.3), mark + vec2(-2.3, 2.3)],
                Stroke::new(1.5, Color32::WHITE),
            );
        }
        "paused" => {
            painter.circle_stroke(mark, 5.3, Stroke::new(1.4, color));
            painter.line_segment(
                [mark + vec2(-1.7, -2.2), mark + vec2(-1.7, 2.2)],
                Stroke::new(1.5, color),
            );
            painter.line_segment(
                [mark + vec2(1.7, -2.2), mark + vec2(1.7, 2.2)],
                Stroke::new(1.5, color),
            );
        }
        "downloading" => {
            painter.circle_stroke(mark, 5.2, Stroke::new(1.4, color));
            painter.circle_filled(mark, 2.2, color);
        }
        _ => {
            painter.circle_stroke(mark, 5.2, Stroke::new(1.3, color));
        }
    }

    // 右侧尾巴先量宽度，标题只拿到剩余区域，Label.truncate 才能在中间省略。
    let pct = if t.total > 0 {
        (t.completed.min(t.total) as f64 / t.total as f64 * 100.0) as u32
    } else {
        0
    };
    let tail = if t.status == "downloading" {
        if t.stopping {
            status_txt.to_string()
        } else if t.speed > 0 {
            format!("{pct}% · {}", format_speed(t.speed))
        } else if t.total > 0 {
            format!("{pct}% · 连接中")
        } else {
            "连接中…".to_string()
        }
    } else if t.status == "completed" {
        format_bytes(t.total.max(t.completed))
    } else if t.status == "failed" {
        if pct > 0 {
            format!("已中断 · {pct}%")
        } else {
            "已中断".to_string()
        }
    } else if t.status == "paused" {
        if t.total > 0 {
            format!("已暂停 · {pct}%")
        } else {
            "已暂停".to_string()
        }
    } else {
        status_txt.to_string()
    };
    let tail_color = if t.status == "failed" {
        p.danger
    } else if t.status == "completed" {
        GREEN
    } else if t.status == "downloading" && !t.stopping {
        p.muted
    } else {
        p.muted
    };
    let tail_painter = ui.painter();
    let tail_galley = tail_painter.layout_no_wrap(tail, FontId::proportional(11.0), tail_color);
    let tail_w = tail_galley.size().x;
    let title_right = rect.right() - 8.0 - tail_w - 10.0;
    let title_rect = Rect::from_min_max(
        egui::pos2(rect.left() + 25.0, rect.top() + 2.0),
        egui::pos2(title_right.max(rect.left() + 60.0), rect.top() + 25.0),
    );
    ui.scope_builder(UiBuilder::new().max_rect(title_rect), |ui| {
        ui.with_layout(Layout::left_to_right(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.add(
                egui::Label::new(RichText::new(&name).size(12.6).color(p.ink))
                    .truncate()
                    .sense(Sense::hover()),
            )
            .on_hover_text(&t.url);
        });
    });
    ui.painter().galley(
        egui::pos2(
            rect.right() - 8.0 - tail_w,
            rect.top() + 13.0 - tail_galley.size().y / 2.0,
        ),
        tail_galley,
        tail_color,
    );

    // 底部细进度条：与整体条同一套状态色。
    let bar = Rect::from_min_size(
        egui::pos2(rect.left() + 25.0, rect.top() + 31.0),
        vec2((rect.width() - 35.0).max(20.0), 3.0),
    );
    let rr = CornerRadius::same(1);
    ui.painter().rect_filled(bar, rr, TRACK);
    let frac = if t.status == "completed" {
        1.0
    } else if t.total > 0 {
        (t.completed.min(t.total) as f32 / t.total as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };
    if frac > 0.0 {
        let w = (bar.width() * frac).max(1.5).min(bar.width());
        let fill = Rect::from_min_size(bar.min, vec2(w, bar.height()));
        let c = match t.status.as_str() {
            "completed" => GREEN,
            "downloading" if !t.stopping => BLUE,
            "paused" => AMBER,
            "failed" => p.danger,
            _ => color,
        };
        ui.painter().rect_filled(fill, rr, c);
    }

    resp.clicked()
}

// 保留给调用方设置浮层外框的统一视觉（白卡 + 细描边 + 柔和阴影）。
pub(crate) fn panel_frame(p: &adl_ui::theme::Palette) -> egui::Frame {
    egui::Frame::new()
        .fill(p.card)
        .stroke(Stroke::new(1.0, p.line))
        .corner_radius(CornerRadius::same(16))
        .inner_margin(egui::Margin::symmetric(18, 14))
        .shadow(egui::epaint::Shadow {
            offset: [0, 9],
            blur: 28,
            spread: 0,
            color: Color32::from_black_alpha(28),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hub_summary_tracks_activity_and_idle_counts() {
        let mut s = HubStats::default();
        assert_eq!(s.chip_label(), "下载概况");

        s.total = 4;
        s.done = 2;
        s.paused = 1;
        s.queued = 1;
        assert_eq!(s.chip_label(), "排队 1 · 完成 2/4");

        s.queued = 0;
        s.running = 1;
        s.speed_bps = 2 * 1024 * 1024;
        assert_eq!(s.chip_label(), "下载中 1 · 2.0 MB/s");

        s.speed_bps = 0;
        assert_eq!(s.chip_label(), "下载中 1 · 连接中");
    }

    #[test]
    fn hub_task_rank_puts_live_work_before_history() {
        let mut statuses = ["completed", "failed", "paused", "queued", "downloading"];
        statuses.sort_by_key(|s| task_rank(s));
        assert_eq!(
            statuses,
            ["downloading", "queued", "paused", "failed", "completed"]
        );
    }

    #[test]
    fn empty_hub_panel_fits_minimum_window_height() {
        let ctx = egui::Context::default();
        adl_ui::Theme::light().install_and_apply(&ctx);
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            let _ = hub_panel(
                ui,
                &[],
                &HubStats::default(),
                0,
                "auto",
                16,
                &platform::PowerStatus::default(),
                false,
            );
        });
        out.textures_delta.clear();
        let bottom = out
            .shapes
            .iter()
            .map(|s| s.shape.visual_bounding_rect().max.y)
            .fold(0.0f32, f32::max);
        assert!(
            bottom + 28.0 <= 540.0,
            "空任务面板含上下内边距应能放进 640px 最小窗口的顶栏下方，实际高 {}",
            bottom + 28.0
        );
    }

    #[test]
    fn busy_hub_panel_with_overflow_hint_fits_minimum_window_height() {
        let mk = |id: u64, status: &str, completed: u64, total: u64| TaskView {
            id,
            url: format!("https://example.com/dl/very-long-file-name-{id}.mp4"),
            status: status.to_string(),
            completed,
            total,
            speed: if status == "downloading" { 12_345_678 } else { 0 },
            connections: if status == "downloading" { 8 } else { 0 },
            runs: Vec::new(),
            dir: Some("E:/Downloads".to_string()),
            path: Some(format!("E:/Downloads/very-long-file-name-{id}.mp4")),
            error: None,
            added_unix: 1,
            stopping: false,
        };
        let tasks = vec![
            mk(1, "downloading", 2_500_000_000, 5_000_000_000),
            mk(2, "downloading", 1_000_000_000, 4_000_000_000),
            mk(3, "paused", 700_000_000, 1_500_000_000),
            mk(4, "completed", 500_000_000, 500_000_000),
        ];
        let mut stats = HubStats::default();
        for t in &tasks {
            stats.running += usize::from(t.status == "downloading");
            stats.paused += usize::from(t.status == "paused");
            stats.conns += t.connections;
            stats.speed_bps += t.speed;
            stats.bytes_total += t.total;
            stats.bytes_done += t.completed;
        }
        stats.total = tasks.len();
        let ctx = egui::Context::default();
        adl_ui::Theme::light().install_and_apply(&ctx);
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            let _ = hub_panel(
                ui,
                &tasks,
                &stats,
                5 << 20,
                "MB/s",
                16,
                &platform::PowerStatus::default(),
                false,
            );
        });
        out.textures_delta.clear();
        let bottom = out
            .shapes
            .iter()
            .map(|s| s.shape.visual_bounding_rect().max.y)
            .fold(0.0f32, f32::max);
        assert!(
            bottom + 28.0 <= 540.0,
            "运行中三行任务的面板高 {}，最小窗口 640px 下会贴近/超出底边",
            bottom + 28.0
        );
    }
}
