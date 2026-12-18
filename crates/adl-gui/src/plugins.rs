//! 插件页：已安装清单、启用开关、单个插件的设置页。
//!
//! 从 `main.rs` 拆出来（用户 m14683：「我们的插件页面也可以从 main 里面单独
//! 拎出来变成一个 rs」）。和 `terminal.rs` 同一个路数：自由函数放上面，
//! `impl App` 块放下面，`main.rs` 只留 `mod plugins;`。
//!
//! 这里还带了两件跟插件管理绑得很紧的东西：`plugins_root`（目录解析）和
//! `disabled_plugin_entries`（停用的插件不在快照里，得扫目录补回来，否则
//! 停用一次就再也点不到「启用」）。

use super::*;
use crate::market;


/// 插件页的两个分段（对应 DSH 的"已安装 / 插件市场"）。
///
/// "插件市场"目前只有骨架：用户说以后要接自己的 GitHub 插件源，
/// 先把入口和文案占住，免得以后加进来时整页要重排。
/// （原先还有"发现"，用户 m11341 说用不上，已删除。）
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PluginsTab {
    Installed,
    Market,
}

// ------------------------- helper functions -------------------------

/// 判断一条插件记录是不是"软件自带"的。
///
/// 用户 m26072：「内置插件都是像终端那种的，其他的都是已安装插件了」——
/// 所以判据不再是 id 前缀，而是记录里显式的 `builtin` 标记：
/// 只有我们自己写的、不走 QuickJS 的页面（终端这类）才是内置，
/// `plugins/` 目录里任何一个真插件（哪怕是 `com.adl.*` 的旧内置）
/// 都算用户可管理的「已安装插件」。
pub(crate) fn is_builtin(v: &Value) -> bool {
    v.get("builtin").and_then(|x| x.as_bool()).unwrap_or(false)
}

/// 内置插件里「固定不可改」的那一档（用户 m30554：「内部插件是有分类的，
/// 就是固定不可改的（比如终端），还有就是可开可关的内置插件比如下载好发
/// 系统通知」）。为真时界面上连开关都不画。
///
/// 判据只看 `builtin_fixed`，**不再拿 `enabled_by_default` 猜** ——
/// 后者只是"出厂默认为开还是关"，与"能不能让用户调"是两件事。
pub(crate) fn is_builtin_fixed(v: &Value) -> bool {
    v.get("builtin_fixed")
        .and_then(|x| x.as_bool())
        .unwrap_or(false)
}

/// 从 `ui_snapshot["all"][i]["hooks"]` 这类 JSON 数组里取字符串列表。
fn str_list(v: Option<&Value>) -> Vec<String> {
    v.and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default()
}

/// 把 `permissions` 对象翻成 [(显示名, 是否声明)]，空的权限不显示。
fn permission_labels(v: Option<&Value>) -> Vec<(String, bool)> {
    let Some(obj) = v.and_then(|x| x.as_object()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (key, name) in [
        ("net", "网络"),
        ("exec", "执行"),
        ("notify", "通知"),
    ] {
        if obj.get(key).and_then(|x| x.as_bool()).unwrap_or(false) {
            out.push((name.to_string(), true));
        }
    }
    // 文件权限是数组，非空才算声明过。
    for (key, name) in [("fs_read", "读文件"), ("fs_write", "写文件")] {
        let n = obj
            .get(key)
            .and_then(|x| x.as_array())
            .map(|a| a.len())
            .unwrap_or(0);
        if n > 0 {
            out.push((format!("{name}×{n}"), true));
        }
    }
    out
}

/// 插件根目录：**永远**是 exe 同级的 `plugins/`。
///
/// 用户 m19629：「插件储存位置还是直接固定吧（放在 exe 同根目录的 plugins
/// 文件夹（每个插件记得分类））」。以前这里允许配置里改一个 `plugin_dir`，
/// 结果同一个软件在两台机器上插件放在完全不同的地方，排错时还得先问
/// "你的插件目录指哪儿了"。现在固定下来，每个插件占一个子目录，名字就是
/// manifest 里的 id（安装器与卸载都按这个走）。
pub(crate) fn plugins_root() -> Option<PathBuf> {
    // macOS：插件放数据目录，不放 exe 同级。
    //
    // exe 在 `ADL.app/Contents/MacOS/` 里，往那儿装插件等于往应用包里写 ——
    // 会破坏代码签名（签名描述里列了包内每个文件），而且用户下次换一份新的
    // .app 覆盖安装时，整个 plugins/ 会被一起替换掉，装过的插件全丢。
    // Windows 是绿色版思路（整个文件夹拷走就带走配置和插件），保持原样。
    #[cfg(target_os = "macos")]
    {
        let root = adl_app::config::app_data_dir().join("plugins");
        let _ = std::fs::create_dir_all(&root);
        return Some(root);
    }
    #[cfg(not(target_os = "macos"))]
    {
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("plugins")))
    }
}

/// 磁盘上真正装着哪些插件（按 manifest 里的 id，不是目录名）。
///
/// 为什么不能只看 `cfg.plugins`：那张表只在用户**手动点开关**时才会写一条
/// （见 `page_plugins` 里的 `PluginCfg { enabled }`）。从插件市场装完的插件
/// 没人往表里写，于是市场那一行永远判"没装"，用户能反复点安装、每次都被
/// "插件目录已存在"拒一次（用户 m42685 报的就是这个）。
///
/// 装没装这件事，唯一的真相是**目录里有没有 `plugin.toml`**。
pub(crate) fn installed_ids(root: Option<&PathBuf>) -> Vec<String> {
    let Some(root) = root else {
        return Vec::new();
    };
    let Ok(rd) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for e in rd.flatten() {
        let manifest = e.path().join(adl_plugin::MANIFEST_FILE);
        if !manifest.is_file() {
            continue;
        }
        if let Ok(m) = adl_plugin::Manifest::load(&manifest) {
            out.push(m.id);
        }
    }
    out
}

/// 补上「已停用」的插件条目。
///
/// 快照里的 `all` 来自**已加载**的插件，而 `build_hooks` 在加载阶段就把停用的
/// 插件过滤掉了 —— 于是停用一次，这个插件就会从清单里彻底消失，再也点不到
/// 「启用」。这里直接扫目录读 `plugin.toml`，把清单里没有的补成停用条目。
pub(crate) fn disabled_plugin_entries(root: Option<&PathBuf>, known: &[String]) -> Vec<Value> {
    let Some(root) = root else {
        return Vec::new();
    };
    let Ok(rd) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for e in rd.flatten() {
        let dir = e.path();
        if !dir.is_dir() {
            continue;
        }
        let manifest = dir.join(adl_plugin::MANIFEST_FILE);
        if !manifest.is_file() {
            continue;
        }
        // 坏 manifest 直接跳过：这个页面只是清单，不该因为一个坏插件整页报错。
        let Ok(m) = adl_plugin::Manifest::load(&manifest) else {
            continue;
        };
        if known.iter().any(|k| k == &m.id) {
            continue;
        }
        let mut hooks: Vec<String> = m
            .hook_subscriptions()
            .into_iter()
            .map(|(hp, _)| hp.canonical().to_string())
            .collect();
        hooks.sort();
        let has_ui = !(m.ui.pages.is_empty()
            && m.ui.actions.is_empty()
            && m.ui.settings.is_empty()
            && m.ui.commands.is_empty());
        out.push(json!({
            "id": m.id,
            "name": m.name,
            "version": m.version,
            "description": m.description,
            "api_version": m.api_version,
            "kind": m.kind,
            "dir": dir.display().to_string(),
            "trusted": false,
            "has_ui": has_ui,
            // 停用的插件也照常带上缺省值：列表里那一行的开关要能算对
            // "下次清掉配置后该是开还是关"。
            "enabled_by_default": m.enabled_by_default,
            "hooks": hooks,
            // 停用的插件没被加载，谈不上"生效的 hook"，留空即可。
            "active_hooks": Vec::<String>::new(),
            "risk": m.risk().as_str(),
            "risk_label": m.risk().label(),
            "risk_explain": m.risk().explain(),
            "builtin": m.builtin,
            "builtin_fixed": m.builtin_fixed,
            // 平台判据要带出来：停用的条目也可能是"这台机器上跑不了"，
            // 那就该继续显示红徽章，而不是让人以为是自已关掉的。
            "platform_ok": m.platform_ok(),
            "platforms": m.platforms,
            "pages": m.ui.pages.len(),
            "actions": m.ui.actions.len(),
            "settings": m.ui.settings.len(),
            "commands": m.ui.commands.len(),
            "permissions": json!({
                "net": m.permissions.net,
                "exec": m.permissions.exec,
                "notify": m.permissions.notify,
                "fs_read": m.permissions.fs_read,
                "fs_write": m.permissions.fs_write,
            }),
        }));
    }
    out
}

// ------------------------- pages -------------------------

impl App {
    /// 常驻的「插件」页：装了什么、启用没启用、声明了哪些 hook。
    ///
    /// 这一版只做骨架（用户原话"先做大概，不用全部功能做了先"）：能看清单、
    /// 能开关、能打开插件目录、能刷新。**没有**在线安装/卸载/更新。
    pub(crate) fn page_plugins(&mut self, ui: &mut egui::Ui) {
        ui.add_space(2.0);

        let mut all: Vec<Value> = self
            .plugin_snapshot
            .get("all")
            .and_then(|x| x.as_array())
            .cloned()
            .unwrap_or_default();

        // 内置功能在插件页里"假装自己是插件"：终端没有 plugin.toml，也不会
        // 走 QuickJS，但它是程序自带的能力，放在「内置插件」组里能让人一眼
        // 看全 ADL 有哪些自带功能，不用去用户装的插件里翻。
        //
        // `builtin: true` 让它进「内置插件」组，也就自动没有右侧开关
        // （终端是页面，不是能开关的东西）。
        all.push(json!({
            "id": "com.adl.terminal",
            "builtin": true,
            "name": "终端",
            "version": env!("CARGO_PKG_VERSION"),
            "description": "仿 PowerShell 的交互式命令行：敲 help 看命令，Tab 补全、↑/↓ 翻历史。",
            "has_ui": true,
            // 终端不是 QuickJS 插件，没有"信任模式"这回事；给 false 让它
            // 和别的内置插件一样显示「安全模式」，不会多出一个容易误读的标。
            "trusted": false,
            "hooks": Vec::<String>::new(),
            "active_hooks": Vec::<String>::new(),
            "permissions": json!({
                "net": false, "exec": false, "notify": false,
                "fs_read": Vec::<String>::new(), "fs_write": Vec::<String>::new()
            }),
            "enabled_by_default": true,
            "builtin": true,
            // 终端是"固定不可改"的那一档：它是页面，不是能开关的东西。
            "builtin_fixed": true,
        }));

        // 另外四个内置功能已经是 Rust 原生实现（`adl-builtin` crate），
        // 不再有 `plugin.toml`，所以快照里根本没有它们 —— 这里从 `CATALOG`
        // 补进来，让插件页和以前长得一样（用户 m32088：「内置插件都是像终端
        // 那种的」，即"看起来是插件、实际是本体功能"）。
        for info in adl_builtin::CATALOG {
            let resolves_sites = info.id == adl_builtin::resolver::ID;
            all.push(json!({
                "id": info.id,
                "builtin": true,
                "name": info.name,
                "version": info.version,
                "description": info.description,
                "has_ui": false,
                "trusted": false,
                "hooks": info.hooks,
                "active_hooks": info.hooks,
                "permissions": json!({
                    "net": resolves_sites, "exec": false, "notify": info.id == "com.adl.notify-on-complete",
                    "fs_read": Vec::<String>::new(), "fs_write": Vec::<String>::new()
                }),
                "risk": if resolves_sites { "medium" } else { "low" },
                "risk_label": if resolves_sites { "中风险" } else { "低风险" },
                "risk_explain": if resolves_sites {
                    "只联网调用视频站公开接口与探测 CDN，不执行外部程序、不读写任意文件；登录 Cookie 仅在用户点击解析时使用。"
                } else {
                    "只做固定的本地策略或通知，不联网执行外部程序。"
                },
                "enabled_by_default": info.enabled_by_default,
                "builtin_fixed": info.fixed,
            }));
        }

        // 顶部：目录位置 + 两个动作
        let root = plugins_root();

        // 停用的插件不在快照里（没被加载），得从目录补回来，否则停用一次
        // 就再也点不到「启用」了。这份清单在刷新快照时已经扫过盘，这里只
        // 克隆缓存，不在每帧绘制里重新 read_dir / 解析 plugin.toml。
        {
            all.extend(self.disabled_plugins.iter().cloned());

            // 启用的排前面，同组按 id 排，列表才不会因为开关一次就跳动。
            let enabled_map: Vec<bool> = {
                let cfg = self.gui.cfg.lock().unwrap();
                all.iter()
                    .map(|p| {
                        let id = p.get("id").and_then(|x| x.as_str()).unwrap_or("");
                        cfg.plugin_enabled(id)
                    })
                    .collect()
            };
            let mut idx: Vec<usize> = (0..all.len()).collect();
            idx.sort_by(|&a, &b| {
                let id = |i: usize| {
                    all[i]
                        .get("id")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string()
                };
                (!enabled_map[a], id(a)).cmp(&(!enabled_map[b], id(b)))
            });
            all = idx.into_iter().map(|i| all[i].clone()).collect();
        }
        let mut open_dir = false;
        let mut refresh = false;
        let mut open_market_cfg = false;
        // 从 zip 装插件：文件选择对话框是模态的，必须丢子线程，否则整个
        // 窗口冻住（和 `pick_folder` 一个道理）。
        let mut pick_zip = false;

        // ── 顶部：说明 + 右侧刷新 / 从压缩包安装 ──
        //
        // 「从压缩包安装」对的是插件分发形态：扩展中心把插件打成 zip 传
        // 到 GitHub Releases，用户下回来点这里装。装完压缩包会被删掉。
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("安装、启用和配置插件")
                    .small()
                    .color(muted()),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("刷新").clicked() {
                    refresh = true;
                }
                if ui.button("从压缩包安装…").clicked() {
                    pick_zip = true;
                }
            });
        });
        ui.add_space(10.0);

        // ── 两段切换 ──
        let tabs = [
            (PluginsTab::Installed, "已安装"),
            (PluginsTab::Market, "插件市场"),
        ];
        let mut enter_market = false;
        if let Some(t) = adl_ui::widgets::segmented(ui, "plugins_tab", self.plugins_tab, &tabs) {
            // 切进「插件市场」时自动拉一次清单：市场页本来就是"给我看有什么可装的"，
            // 进来还空着让人再点一次「刷新清单」是多余的。只在这一刻触发，
            // 不每帧拉（否则每帧都打 GitHub）。
            enter_market = t == PluginsTab::Market && self.plugins_tab != t;
            self.plugins_tab = t;
        }
        if enter_market && self.market_rx.is_none() {
            self.market_note = None;
            self.market_rx = Some(market::start_fetch(&self.gui, self.market_url.clone()));
        }
        ui.add_space(12.0);

        match self.plugins_tab {
            PluginsTab::Installed => {
        adl_ui::widgets::card(ui, |ui| {
            adl_ui::widgets::section_title(ui, "插件目录");
            ui.add_space(4.0);
            // 没有插件目录时 build_hooks 会退化成空集合，这里如实说清楚
            // 目录在哪（也可能是"还没建出来"）。
            let shown = root
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "（未配置）".to_string());
            ui.label(
                egui::RichText::new(shown)
                    .font(egui::FontId::monospace(12.5))
                    .color(pal().ink),
            );
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("打开插件目录").clicked() {
                    open_dir = true;
                }
                if ui.button("重新扫描").clicked() {
                    refresh = true;
                }
            });
            ui.add_space(6.0);
            adl_ui::widgets::hint(
                ui,
                "把插件文件夹（含 plugin.toml）放进这个目录，再点「重新扫描」就会出现在下面。\
                 插件只在启动/重扫时加载，运行中的任务用不上新加载的插件。",
            );
        });

        if open_dir {
            if let Some(dir) = root.as_ref() {
                match platform::open_path(dir) {
                    Ok(()) => {}
                    Err(e) => self.set_status(format!("打开目录失败: {e}"), true),
                }
            }
        }
        if refresh {
            // 重建 hooks + 让快照立刻失效，否则页面要等 1.2 秒才更新。
            let new_cfg = self.gui.cfg.lock().unwrap().clone();
            *self.gui.hooks.lock().unwrap() = build_hooks(&new_cfg);
            self.plugin_snapshot_at = Instant::now() - Duration::from_secs(3600);
            self.set_status("已重新扫描插件目录", false);
        }
        if pick_zip {
            match root.as_ref() {
                Some(dir) => {
                    // 整条链路（选文件 + 解包）丢子线程，结果从 `zip_rx` 回来，
                    // 那边顺带重建 hooks。
                    self.zip_rx = Some(start_install_zip(dir.clone()));
                    self.set_status("正在安装插件…", false);
                }
                None => self.set_status("还没有插件目录，先用「打开插件目录」建一个", true),
            }
        }

        ui.add_space(14.0);

        if all.is_empty() {
            adl_ui::widgets::empty_state(
                ui,
                "还没装任何插件。把插件文件夹（含 plugin.toml）放进上面的目录就会出现在这里。",
            );
            return;
        }

        // 启停要等所有卡片画完再落盘：卡片闭包里已经借了 self.gui 的锁，
        // 在闭包里写配置容易死锁（同一把 Mutex 重复 lock）。
        let mut toggle: Option<(String, bool)> = None;
        // 卸载同理：先记下 id，卡片全部画完再动配置和磁盘。
        let mut uninstall: Option<(String, String, String)> = None;

        // 分三组显示（用户 m30554 / m30651：「内置的也把可调整和不可调整的分开，
        // 就如同已安装插件与内置插件那样，只是再加一个细分」）：
        //   · 内置 · 不可调整：软件自带、由我们调好的行为（终端 / UA Fixer /
        //     Auto Concurrency / Block HTML），只有展示，没有开关；
        //   · 内置 · 可调整：出厂自带但用户可能想自己拧（Notify On Complete），
        //     右侧给开关，不给卸载；
        //   · 已安装：用户自己装的，开关 + 卸载都给。
        // 判据是 manifest 的 `builtin` + `builtin_fixed`，不看 id 前缀。
        let builtin_fixed: Vec<Value> = all
            .iter()
            .filter(|p| is_builtin(p) && is_builtin_fixed(p))
            .cloned()
            .collect();
        let builtin_adj: Vec<Value> = all
            .iter()
            .filter(|p| is_builtin(p) && !is_builtin_fixed(p))
            .cloned()
            .collect();
        let external: Vec<Value> = all.iter().filter(|p| !is_builtin(p)).cloned().collect();

        for (group, list, can_toggle) in [
            ("内置插件 · 不可调整", &builtin_fixed, false),
            ("内置插件 · 可调整", &builtin_adj, false),
            ("已安装插件", &external, true),
        ] {
            if list.is_empty() {
                continue;
            }
            adl_ui::widgets::section_title(ui, group);
            ui.add_space(2.0);
            adl_ui::widgets::hint(
                ui,
                if can_toggle {
                    "你自己放进插件目录的插件，可以随时启用或停用、也可以卸载。"
                } else if group.contains("不可调整") {
                    "程序自带的关键功能（Rust 原生实现），我们替你调好了，这里只做展示 —— \
                     关掉它们只会让人以为程序坏了。"
                } else {
                    "程序自带、但你可能想自己决定的功能。右侧可以开关，不能卸载 —— \
                     删了程序就残了。"
                },
            );
            ui.add_space(8.0);
            // 卡片墙：每排两张（窗口窄时至少保底 220px 一列），扫一眼能看到
            // 更多插件；旧版一条横卡占满整行，四个内置插件就要滚半天。
            let grid_cols = 2usize;
            let grid_gap = 12.0f32;
            let col_w = ((ui.available_width() - grid_gap * (grid_cols - 1) as f32)
                / grid_cols as f32)
                .max(220.0);
            for row in list.chunks(grid_cols) {
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = grid_gap;
                    for p in row {
                        ui.allocate_ui_with_layout(
                            egui::vec2(col_w, 0.0),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| {
                            ui.set_width(col_w);
                let id = p.get("id").and_then(|x| x.as_str()).unwrap_or("");
                if id.is_empty() {
                    return;
                }
                let name = p.get("name").and_then(|x| x.as_str()).unwrap_or(id);
                let version = p.get("version").and_then(|x| x.as_str()).unwrap_or("");
                let desc = p.get("description").and_then(|x| x.as_str()).unwrap_or("");
                let has_ui = p.get("has_ui").and_then(|x| x.as_bool()).unwrap_or(false);
                let trusted = p.get("trusted").and_then(|x| x.as_bool()).unwrap_or(false);
                let enabled_by_default = p
                    .get("enabled_by_default")
                    .and_then(|x| x.as_bool())
                    .unwrap_or(true);
                let enabled = self
                    .gui
                    .cfg
                    .lock()
                    .unwrap()
                    .plugin_enabled_or(id, enabled_by_default);
                let hooks = str_list(p.get("hooks"));
                let active = str_list(p.get("active_hooks"));
                // 这一张卡片要不要给开关。
                //
                // 三档（用户 m30554：「内部插件是有分类的，就是固定不可改的
                // （比如终端），还有就是可开可关的内置插件比如下载好发系统
                // 通知」）：
                //   · 已安装插件（外部）：能给开关，也能卸载；
                //   · 内置 + 固定不可改（`builtin_fixed`，终端 / ua-fixer /
                //     auto-concurrency / block-html）：不给开关，连"关掉之后
                //     以为程序坏了"的机会都不留；
                //   · 内置 + 可开关（`notify-on-complete`）：给开关、不给卸载。
                //     这个档**显式看 `builtin_fixed`**，不再拿
                //     `enabled_by_default` 猜 —— 后者只是"出厂默认为开还是关"，
                //     两者不是一回事。
                let builtin_fixed = p
                    .get("builtin_fixed")
                    .and_then(|x| x.as_bool())
                    .unwrap_or(false);
                let card_toggle = can_toggle || (is_builtin(p) && !builtin_fixed);
                let builtin_card = is_builtin(p);
                // 当前系统上跑不了的插件不给开关（用户 m53827）。真正的拦截在
                // `build_hooks` —— 那种插件**不会被加载**，所以这里画了开关也
                // 只是骗人：打开之后什么都没发生。
                let plat_ok = p
                    .get("platform_ok")
                    .and_then(|x| x.as_bool())
                    .unwrap_or(true);
                let card_toggle = card_toggle && plat_ok;
                // 权限是"声明"，不等于授权：safe 模式下 Transform 类 hook 不生效，
                // 所以同时显示"声明了几个"和"当前生效几个"。
                let perms = permission_labels(p.get("permissions"));
                // 已经打过卸载标记、等下次启动删目录的那些（用户 m43272）。
                let pending_gone = self
                    .gui
                    .cfg
                    .lock()
                    .unwrap()
                    .pending_uninstall
                    .iter()
                    .any(|x| x == id);

                adl_ui::widgets::card(ui, |ui| {
                    // 双列卡片用统一最小高度让同排白卡底边齐平；内容长的自动长高。
                    ui.set_min_height(140.0);
                    ui.horizontal(|ui| {
                        // 必须显式给色：`.strong()` 走 `visuals.strong_text_color()`，
                        // 也就是 `widgets.active.text_color()` —— 我们的主题把 active 设为
                        // 白色（青绿按钮上要白字），于是不带 `.color()` 的 strong 文本
                        // 会画成白字，在白卡上整行消失。
                        let title_color = if enabled { ink() } else { muted() };
                        ui.label(
                            egui::RichText::new(name)
                                .size(14.5)
                                .strong()
                                .color(title_color),
                        );
                        if !version.is_empty() {
                            ui.label(
                                egui::RichText::new(format!("v{version}"))
                                    .small()
                                    .color(muted()),
                            );
                        }
                        // 开关放第一行最右：半宽卡片里标题+徽章全挤一行会顶出
                        // 卡片；状态/风险徽章挪到第二行换行排列，开关永远露着。
                        if card_toggle {
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if adl_ui::widgets::switch(ui, enabled).clicked() {
                                        toggle = Some((id.to_string(), !enabled));
                                    }
                                },
                            );
                        }
                    });
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(5.0, 4.0);
                        // 当前系统上跑不了的插件，状态徽章只留一个"不支持当前系统"。
                        // 再叠一个"已停用"会让人以为是自己关的、去右边找开关（那里
                        // 根本没有开关），点来点去也开不起来（用户 m53827）。
                        let plat_ok = p
                            .get("platform_ok")
                            .and_then(|x| x.as_bool())
                            .unwrap_or(true);
                        if !plat_ok {
                            let want = p
                                .get("platforms")
                                .and_then(|x| x.as_array())
                                .map(|a| {
                                    a.iter()
                                        .filter_map(|v| v.as_str())
                                        .collect::<Vec<_>>()
                                        .join(" / ")
                                })
                                .unwrap_or_default();
                            adl_ui::widgets::badge(ui, "不支持当前系统", pal().danger)
                                .on_hover_text(if want.is_empty() {
                                    "这个插件没有为当前系统打包，装了也不会生效。".to_string()
                                } else {
                                    format!("这个插件只提供了这些系统的版本：{want}")
                                });
                        } else if pending_gone {
                            // 标记打上了但还没删：不显示「已停用」，那会让人以为
                            // 是自己关的。单独一个徽章说明"等重启"。
                            adl_ui::widgets::badge(ui, "待卸载", pal().warn);
                        } else if builtin_card {
                            // 随包内置、由我们自己测试维护：不显示“安全模式/中风险”
                            // 这类给外部插件看的分级，避免内置网络能力被误读成
                            // 不可信或自相矛盾。
                            if enabled {
                                adl_ui::widgets::badge(
                                    ui,
                                    if builtin_fixed { "内置常开" } else { "内置已开启" },
                                    pal().accent,
                                );
                            } else {
                                adl_ui::widgets::badge(ui, "已停用", pal().muted);
                            }
                        } else if !enabled {
                            adl_ui::widgets::badge(ui, "已停用", pal().muted);
                        } else if trusted {
                            adl_ui::widgets::badge(ui, "信任模式", pal().warn);
                        } else {
                            adl_ui::widgets::badge(ui, "安全模式", pal().accent);
                        }
                        // 信息分级（用户 m29085）：只按 manifest 声明算，
                        // 让用户在开信任模式之前先看见"它想要什么"。
                        // 低=灰、中=黄、高=红，悬停给一句人话解释。
                        // 风险分级只对外部插件展示。内置插件由项目自己测试维护。
                        if !builtin_card {
                            let risk_v = p.get("risk").and_then(|x| x.as_str()).unwrap_or("low");
                            let risk_label = p
                                .get("risk_label")
                                .and_then(|x| x.as_str())
                                .unwrap_or("低风险");
                            let risk_color = match risk_v {
                                "high" => pal().danger,
                                "medium" => pal().warn,
                                _ => pal().muted,
                            };
                            let risk_tip = p
                                .get("risk_explain")
                                .and_then(|x| x.as_str())
                                .unwrap_or("");
                            adl_ui::widgets::badge(ui, risk_label, risk_color)
                                .on_hover_text(risk_tip);
                        }
                        // 「不支持当前系统」的徽章已经画在上面的状态位（那里才是
                        // 用户看状态的地方），这里不再重复画一次。
                        if has_ui {
                            adl_ui::widgets::badge(ui, "有界面", pal().accent);
                        }
                    });

                    if !desc.is_empty() {
                        ui.add_space(3.0);
                        ui.label(
                            egui::RichText::new(desc)
                                .size(12.5)
                                .color(if enabled { pal().ink } else { muted() }),
                        );
                    }

                    ui.add_space(6.0);
                    // hook 行：生效的用主色，被安全模式挡住的用灰色并标注。
                    if !hooks.is_empty() {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            ui.label(egui::RichText::new("hook").small().color(muted()));
                            for h in &hooks {
                                let on = active.iter().any(|a| a == h);
                                let short = h.trim_start_matches("on");
                                if on {
                                    adl_ui::widgets::badge(ui, short, pal().accent);
                                } else {
                                    adl_ui::widgets::badge(ui, short, pal().muted);
                                }
                            }
                        });
                    }
                    // 内置插件不给用户看权限徽章：它们随包固定提供、不能改，
                    // 多一行权限还会让同排卡片底边/内容高低不齐。外部插件照旧展示。
                    if !builtin_card && !perms.is_empty() {
                        ui.add_space(4.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            ui.label(egui::RichText::new("权限").small().color(muted()));
                            for (label, on) in &perms {
                                if *on {
                                    adl_ui::widgets::badge(ui, label, pal().warn);
                                } else {
                                    adl_ui::widgets::badge(ui, label, pal().muted);
                                }
                            }
                        });
                    }

                    // 卸载：只对用户自己装的插件开放（内置的删了程序就残了）。
                    // 点下去**不会立刻删目录** —— 用户 m15179 明确要求等重启，
                    // 怕它此刻还在跑；m43272 又补了一句「卸载后给标记但是不关闭
                    // 插件，反正我们都是重启后自动卸载的」。所以这里只弹确认框，
                    // 确认后打标记，插件照常跑完这一轮。
                    if can_toggle {
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            if pending_gone {
                                adl_ui::widgets::hint(
                                    ui,
                                    "已打上卸载标记，重启 ADL 后目录会被删除。",
                                );
                            } else {
                                if ui
                                    .small_button("卸载…")
                                    .on_hover_text("打上卸载标记，下次启动 ADL 时删除插件目录")
                                    .clicked()
                                {
                                    let dir = p
                                        .get("dir")
                                        .and_then(|x| x.as_str())
                                        .unwrap_or("")
                                        .to_string();
                                    uninstall =
                                        Some((id.to_string(), name.to_string(), dir));
                                }
                                adl_ui::widgets::hint(
                                    ui,
                                    "卸载后不再加载，插件目录会在下次启动时删除。",
                                );
                            }
                        });
                    }

                                });
                                ui.add_space(8.0);
                            });
                        }
                    });
                    ui.add_space(grid_gap);
                }
            ui.add_space(4.0);
        }

        if let Some((id, want)) = toggle {
            let mut cfg = self.gui.cfg.lock().unwrap();
            cfg.plugins
                .insert(id.clone(), adl_app::config::PluginCfg { enabled: want });
            if let Err(e) = cfg.save() {
                drop(cfg);
                self.set_status(format!("保存插件开关失败: {e}"), true);
            } else {
                let new_cfg = cfg.clone();
                drop(cfg);
                *self.gui.hooks.lock().unwrap() = build_hooks(&new_cfg);
                self.plugin_snapshot_at = Instant::now() - Duration::from_secs(3600);
                self.set_status(
                    if want {
                        format!("已启用插件 {id}")
                    } else {
                        format!("已停用插件 {id}")
                    },
                    false,
                );
            }
        }

        // 卸载：只弹确认框。真正的标记在确认之后（`show_uninstall_modal`），
        // 这里不动配置 —— 用户 m43272 要的是"点卸载先确认"。
        if let Some((id, name, dir)) = uninstall {
            self.uninstall_ask = Some(UninstallAsk { id, name, dir });
        }
            }
            PluginsTab::Market => {
                // 市场：从 `index.json` 拉清单，点「安装」就地下载 + 校验 sha256
                // + 解包。装的链路复用 `install::install_zip`，所以"装完删包"、
                // zip slip 防护、"目标目录已存在就拒"这些行为跟本地装包一致。
                let mut fetch_now = false;
                let mut install_id: Option<String> = None;

                adl_ui::widgets::card(ui, |ui| {
                    adl_ui::widgets::section_title(ui, "插件市场");
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new(&self.market_url)
                            .font(egui::FontId::monospace(12.0))
                            .color(muted()),
                    );
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        let busy = self.market_rx.is_some();
                        let label = if busy { "正在拉取…" } else { "刷新清单" };
                        if ui.add_enabled(!busy, egui::Button::new(label)).clicked() {
                            fetch_now = true;
                        }
                        if ui.button("换源…").clicked() {
                            open_market_cfg = true;
                        }
                    });
                    ui.add_space(6.0);
                    adl_ui::widgets::hint(
                        ui,
                        "清单来自扩展中心仓库的 index.json，必须带 ed25519 签名（index.json.sig）\
                         才会被采信 —— 没签名或被改过一律拒绝。每份包还会比对 sha256，\
                         对不上就丢弃、绝不解包。",
                    );
                    if let Some((msg, err)) = &self.market_note {
                        ui.add_space(6.0);
                        ui.label(
                            egui::RichText::new(msg)
                                .size(12.0)
                                .color(if *err { pal().danger } else { muted() }),
                        );
                    }
                });

                if fetch_now {
                    self.market_note = None;
                    self.market_rx = Some(market::start_fetch(&self.gui, self.market_url.clone()));
                }

                ui.add_space(12.0);
                if self.market_entries.is_empty() {
                    let msg = if self.market_rx.is_some() {
                        "正在从扩展中心拉取插件清单…"
                    } else {
                        "还没有清单。点「刷新清单」从扩展中心获取。"
                    };
                    adl_ui::widgets::empty_state(ui, msg);
                } else {
                    // 已经装了的 id：市场行上显示「已安装」、按钮不出现，
                    // 否则用户会反复点、每次都被"目录已存在"拒一次。
                    //
                    // 判据是**磁盘上的目录**（`installed_ids`），不是
                    // `cfg.plugins` —— 后者只在手动拨开关时才写，从市场装完
                    // 根本不会留痕，于是「装完还能再装」。
                    // 已在 refresh_plugin_snapshot 里按“目录 + 配置预留 id”算好缓存。
                    let installed = self.installed_plugins.clone();
                    let entries = self.market_entries.clone();
                    // 正在装的那一条：阶段文字 + 下载进度条。
                    //
                    // 用户 m30744：「插件市场的下载进度，安装进度，与验证进度」。
                    // 29 MB 的媒体插件包只写「安装中…」等于什么都没说 ——
                    // 拆成三个阶段各自的文案，下载阶段再画一条会走的条。
                    let stage_text: Option<(String, f32, bool)> =
                        self.market_stage.as_ref().map(|m| match m {
                            market::MarketMsg::Download { got, total } => {
                                let frac = if *total > 0 {
                                    (*got as f32 / *total as f32).clamp(0.0, 1.0)
                                } else {
                                    0.0
                                };
                                let t = if *total > 0 {
                                    format!(
                                        "正在下载插件包… {} / {}（{}%）",
                                        format_bytes(*got),
                                        format_bytes(*total),
                                        (frac * 100.0).round() as u32
                                    )
                                } else {
                                    format!("正在下载插件包… {}", format_bytes(*got))
                                };
                                (t, frac, false)
                            }
                            market::MarketMsg::Verifying => (
                                "下载完成，正在校验 sha256…".to_string(),
                                1.0,
                                true,
                            ),
                            market::MarketMsg::Installing => {
                                ("校验通过，正在解包安装…".to_string(), 1.0, true)
                            }
                            market::MarketMsg::Done(_) => ("安装结束".to_string(), 1.0, true),
                        });
                    // 市场同样用双列卡片墙；条目多时比一长串横条少滚很多。
                    let grid_cols = 2usize;
                    let grid_gap = 12.0f32;
                    let col_w = ((ui.available_width() - grid_gap * (grid_cols - 1) as f32)
                        / grid_cols as f32)
                        .max(220.0);
                    for row in entries.chunks(grid_cols) {
                        ui.horizontal_top(|ui| {
                            ui.spacing_mut().item_spacing.x = grid_gap;
                            for e in row {
                                ui.allocate_ui_with_layout(
                                    egui::vec2(col_w, 0.0),
                                    egui::Layout::top_down(egui::Align::Min),
                                    |ui| {
                                        ui.set_width(col_w);
                                        let is_installed =
                                            installed.iter().any(|x| x == &e.id);
                                        let installing =
                                            self.market_installing.as_deref() == Some(e.id.as_str());
                                        // 市场里也得先说是哪个系统的包（用户 m51768）。索引里带
                                        // `platforms` 才判，没写的当"全平台"——老索引照常能用。
                                        let plat_ok = e.platform_ok();
                                        adl_ui::widgets::card(ui, |ui| {
                                            ui.set_min_height(124.0);
                                            ui.horizontal(|ui| {
                                                ui.label(
                                                    egui::RichText::new(if e.name.is_empty() {
                                                        e.id.as_str()
                                                    } else {
                                                        e.name.as_str()
                                                    })
                                                    .strong()
                                                    .color(pal().ink),
                                                );
                                                ui.label(
                                                    egui::RichText::new(format!("v{}", e.version))
                                                        .small()
                                                        .color(muted()),
                                                );
                                                ui.with_layout(
                                                    egui::Layout::right_to_left(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        if is_installed {
                                                            adl_ui::widgets::badge(
                                                                ui,
                                                                "已安装",
                                                                pal().accent,
                                                            );
                                                        } else if installing {
                                                            ui.label(
                                                                egui::RichText::new("安装中…")
                                                                    .small()
                                                                    .color(muted()),
                                                            );
                                                        } else if ui
                                                            .add_enabled(
                                                                // 别的系统的包装了也用不了，按钮直接灰掉，
                                                                // 免得用户装完才发现（不是禁止：真要拷去别的
                                                                // 机器，还有「从压缩包安装」那条路）。
                                                                self.market_installing.is_none()
                                                                    && plat_ok,
                                                                egui::Button::new("安装"),
                                                            )
                                                            .clicked()
                                                        {
                                                            install_id = Some(e.id.clone());
                                                        }
                                                    },
                                                );
                                            });
                                            if e.needs_trusted || !plat_ok {
                                                ui.add_space(4.0);
                                                ui.horizontal_wrapped(|ui| {
                                                    ui.spacing_mut().item_spacing =
                                                        egui::vec2(5.0, 4.0);
                                                    if e.needs_trusted {
                                                        adl_ui::widgets::badge(
                                                            ui,
                                                            "需信任模式",
                                                            pal().warn,
                                                        );
                                                    }
                                                    if !plat_ok {
                                                        adl_ui::widgets::badge(
                                                            ui,
                                                            "不支持当前系统",
                                                            pal().danger,
                                                        )
                                                        .on_hover_text(format!(
                                                            "这个包只提供了这些系统的版本：{}",
                                                            e.platforms.join(" / ")
                                                        ));
                                                    }
                                                });
                                            }
                                            if !e.description.is_empty() {
                                                ui.add_space(4.0);
                                                ui.label(
                                                    egui::RichText::new(&e.description)
                                                        .size(12.5)
                                                        .color(pal().ink),
                                                );
                                            }
                                            ui.add_space(4.0);
                                            ui.label(
                                                egui::RichText::new(format!(
                                                    "{} · {:.1} MB · API {}+",
                                                    e.id, e.size_mb, e.min_api
                                                ))
                                                .small()
                                                .color(muted()),
                                            );
                                            // 只有正在装的那一张卡显示进度。
                                            if installing {
                                                if let Some((text, frac, done)) = &stage_text {
                                                    ui.add_space(6.0);
                                                    ui.add(
                                                        egui::ProgressBar::new(*frac)
                                                            .desired_width(
                                                                ui.available_width(),
                                                            )
                                                            .desired_height(6.0)
                                                            .corner_radius(
                                                                egui::CornerRadius::same(3),
                                                            )
                                                            .fill(if *done {
                                                                pal().warn
                                                            } else {
                                                                pal().accent
                                                            }),
                                                    );
                                                    ui.add_space(2.0);
                                                    ui.label(
                                                        egui::RichText::new(text)
                                                            .size(12.0)
                                                            .color(muted()),
                                                    );
                                                }
                                            }
                                        });
                                        ui.add_space(8.0);
                                    },
                                );
                            }
                        });
                        ui.add_space(grid_gap);
                    }

                    if let Some(id) = install_id {
                        let entry = entries.iter().find(|e| e.id == id).cloned();
                        if let (Some(entry), Some(dir)) = (entry, root.clone()) {
                            self.market_installing = Some(id);
                            self.market_install_rx =
                                Some(market::start_install(&self.gui, entry, dir));
                        } else if root.is_none() {
                            self.set_status("还没有插件目录，先用「打开插件目录」建一个", true);
                        }
                    }
                }
            }
        }

        if open_market_cfg {
            // 「换源…」：市场源地址在设置页的「换源」卡里改（用户 m41579：
            // 「插件中心的换源没地方改，你在设置添加一下」）。这里只负责把
            // 人送过去，别在插件页再放一套输入框 —— 三处地址（更新接口 /
            // 市场索引 / 加速镜像）放在一起才好解释。
            self.switch_tab(Tab::Settings);
            self.set_status("在「设置 → 换源」里可以改插件市场索引地址", false);
        }
    }

    /// 终端页：一个能留历史的命令行（取代原来的 Ctrl+K 浮层命令面板）。
    ///
    /// 为什么做成页面而不是浮层：浮层关掉就没了，想翻上一条命令的输出只能
    /// 重跑；而且用户明确说想要"终端那种（win 的 powershell）"。
    pub(crate) fn page_plugin(&mut self, ui: &mut egui::Ui) {
        let (plugin, page) = match self.tab.clone() {
            Tab::Plugin(p, g) => (p, g),
            _ => return,
        };

        // 侧栏"插件设置"入口用的是伪页面 `adl` + `settings:<pluginId>`：
        // 它不是插件自己渲染的页，而是宿主把该插件的 settings 项单独列出来。
        if plugin == "adl" {
            if let Some(pid) = page.strip_prefix("settings:") {
                self.page_plugin_settings(ui, pid);
                return;
            }
        }

        ui.add_space(2.0);
        let mut dispatch: Vec<Dispatch> = Vec::new();
        if self.plugin_view.is_none() {
            self.reload_plugin_view();
        }
        if let Some(tree) = self.plugin_view.clone() {
            if tree.get("type").and_then(|x| x.as_str()) == Some("error") {
                let msg = tree.get("error").and_then(|x| x.as_str()).unwrap_or("插件出错");
                ui.colored_label(egui::Color32::from_rgb(0xB0, 0x30, 0x30), msg);
            } else {
                render_node(ui, &plugin, &tree, &mut dispatch);
            }
        } else {
            ui.label("（插件没有返回内容）");
        }
        for d in dispatch {
            match d {
                Dispatch::Action { plugin, action } => self.run_action(&plugin, &action),
                Dispatch::Setting { plugin, key, value } => self.save_plugin_setting(&plugin, &key, &value),
            }
        }
    }

    /// 单个插件的设置页（侧栏入口点进来的那个）。
    pub(crate) fn page_plugin_settings(&mut self, ui: &mut egui::Ui, plugin_id: &str) {
        ui.add_space(2.0);
        let plugin_info = self
            .plugin_snapshot
            .get("all")
            .and_then(|x| x.as_array())
            .and_then(|a| {
                a.iter()
                    .find(|p| p.get("id").and_then(|x| x.as_str()) == Some(plugin_id))
                    .cloned()
            });
        // 高风险权限（尤其是 exec / 任意路径读写）在设置页顶部再明确提醒一次：
        // 设置能改不等于可以放松警惕；执行外部程序仍只在信任/放行后生效。
        if let Some(info) = &plugin_info {
            let exec = info
                .get("permissions")
                .and_then(|p| p.get("exec"))
                .and_then(|x| x.as_bool())
                .unwrap_or(false);
            let any_fs = |k: &str| {
                info.get("permissions")
                    .and_then(|p| p.get(k))
                    .and_then(|x| x.as_array())
                    .map(|a| !a.is_empty())
                    .unwrap_or(false)
            };
            if exec || any_fs("fs_read") || any_fs("fs_write") {
                let risk_label = info
                    .get("risk_label")
                    .and_then(|x| x.as_str())
                    .unwrap_or("高风险");
                let risk_tip = info
                    .get("risk_explain")
                    .and_then(|x| x.as_str())
                    .unwrap_or("");
                egui::Frame::new()
                    .fill(pal().warn_bg)
                    .stroke(egui::Stroke::new(1.0, pal().warn))
                    .corner_radius(egui::CornerRadius::same(12))
                    .inner_margin(egui::Margin::symmetric(14, 10))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(7.0, 4.0);
                            adl_ui::widgets::badge(ui, risk_label, pal().warn);
                            ui.label(
                                egui::RichText::new("此插件的设置只在信任模式或本次放行后可用")
                                    .strong()
                                    .color(pal().ink),
                            );
                        });
                        ui.add_space(4.0);
                        let mut line = String::new();
                        if exec {
                            line.push_str("它会调用本机外部程序（可执行文件）；");
                        }
                        if any_fs("fs_read") || any_fs("fs_write") {
                            line.push_str("并可按插件声明读取/写入你选择的文件。");
                        }
                        line.push_str("请只使用来源可信的插件；首次执行动作时仍会弹出权限确认。");
                        ui.label(egui::RichText::new(line).size(12.5).color(pal().ink));
                        if !risk_tip.is_empty() {
                            ui.add_space(2.0);
                            adl_ui::widgets::hint(ui, risk_tip);
                        }
                    });
                ui.add_space(10.0);
            }
        }
        let settings: Vec<Value> = self
            .plugin_snapshot
            .get("settings")
            .and_then(|x| x.as_array())
            .map(|a| {
                a.iter()
                    .filter(|s| s.get("plugin").and_then(|x| x.as_str()) == Some(plugin_id))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();

        if settings.is_empty() {
            adl_ui::widgets::empty_state(ui, "这个插件没有声明可配置项。");
            return;
        }

        let mut pending: Vec<(String, String, String)> = Vec::new();
        adl_ui::widgets::card(ui, |ui| {
            for (si, s) in settings.iter().enumerate() {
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
                let note = s.get("note").and_then(|x| x.as_str()).map(|v| v.to_string());

                // 标签在上、控件和说明在下：新增的说明可能很长，旧的
                // 160px 标签列会把长标题顶到控件里去；纵向排布不会横向顶出。
                ui.label(
                    egui::RichText::new(&label)
                        .size(13.5)
                        .strong()
                        .color(pal().ink),
                );
                ui.add_space(4.0);
                ui.with_layout(
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| match kind.as_str() {
                        "boolean" => {
                            let mut b = value == "true";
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
                                egui::ComboBox::from_id_salt(format!("page.{plugin}.{key}"))
                                    .width((ui.available_width() - 6.0).clamp(120.0, 320.0))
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
                                    egui::TextEdit::singleline(buf)
                                        .desired_width(ui.available_width() - 6.0),
                                )
                                .changed()
                            {
                                pending.push((plugin.clone(), key.clone(), buf.clone()));
                            }
                        }
                    },
                );
                if !editable {
                    ui.add_space(3.0);
                    adl_ui::widgets::hint(
                        ui,
                        "要信任模式，或先在任务上点一次它的动作并允许，才能修改。",
                    );
                }
                if let Some(n) = note {
                    ui.add_space(3.0);
                    adl_ui::widgets::hint(ui, &n);
                }
                ui.add_space(10.0);
                if si + 1 < settings.len() {
                    ui.separator();
                    ui.add_space(8.0);
                }
            }
        });

        for (p, k, v) in pending {
            self.save_plugin_setting(&p, &k, &v);
        }
    }

    pub(crate) fn save_plugin_setting(&mut self, plugin: &str, key: &str, value: &str) {
        if let Err(e) = save_plugin_setting(plugin, key, value) {
            self.set_status(e, true);
            return;
        }
        adl_plugin::hostapi::set_settings_values(load_plugin_settings());
        self.plugin_snapshot_at = Instant::now() - Duration::from_secs(3600);
    }
}
