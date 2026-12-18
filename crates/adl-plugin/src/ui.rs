//! 插件 UI 扩展点的聚合层（M7）。
//!
//! 只做「把各插件在 manifest 里声明的 UI + 它们的设置值，汇总成一个 JSON 描述」。
//! 真正的组件树由插件在 `onUiRender()` 时返回（前端用白名单渲染器画），
//! 这里不产生任何 HTML/JS。
//!
//! 分级（安全模式的基础）：`safe` 只暴露页面（只读展示）与设置项，**不暴露**
//! 动作/命令/替换内置页；`trusted` 才暴露全部（含「替换内置 UI」）。

use crate::runtime::LoadedPlugin;
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// plugin_id -> (setting_key -> value)
pub type SettingsValues = BTreeMap<String, BTreeMap<String, String>>;

fn setting_value(values: &SettingsValues, plugin: &str, key: &str, default: &str) -> String {
    values
        .get(plugin)
        .and_then(|m| m.get(key))
        .cloned()
        .unwrap_or_else(|| default.to_string())
}

/// manifest 里声明的全部 hook 名（`onResolve` 这种规范写法）。
fn hook_names(p: &LoadedPlugin) -> Vec<String> {
    p.manifest
        .hook_subscriptions()
        .into_iter()
        .map(|(hp, _)| hp.canonical().to_string())
        .collect()
}

/// 当前模式下**实际生效**的 hook 名。
///
/// 和 `hook_names` 分开是因为 safe 模式会过滤掉需要 Transform 的点：
/// 插件页要能告诉用户"你声明了 onPlan，但安全模式下它没跑"。
fn active_hook_names(p: &LoadedPlugin) -> Vec<String> {
    let mut v: Vec<String> = p
        .manifest
        .active_hooks(p.mode.trusted())
        .into_iter()
        .map(|hp| hp.canonical().to_string())
        .collect();
    v.sort();
    v
}

pub fn collect(plugins: &[LoadedPlugin], values: &SettingsValues, trusted: bool) -> Value {
    let mut pages = Vec::new();
    let mut actions = Vec::new();
    let mut settings = Vec::new();
    let mut commands = Vec::new();
    let mut replace = serde_json::Map::new();
    let mut with_ui = Vec::new();
    let mut all = Vec::new();
    let mut theme = serde_json::Map::new();
    // 站点适配表（用户 m46604：站点解析交给插件）。
    //
    // 这份表要下发给浏览器扩展，那边据此决定"这个页面认不认、按钮插哪"。
    // 所以它**不按 trusted 过滤**：认得页面是一回事，真要解析时插件还会
    // 单独要一次联网放行（`needs_trusted`）。要是这里也拦住，safe 模式下
    // 视频页连按钮都不出来，用户根本不知道有这功能、也没机会去点允许。
    let mut sites = Vec::new();

    for p in plugins {
        let ui = &p.manifest.ui;
        // 用户对这个插件单独放过行没有（进程内有效）。
        let granted = crate::hostapi::is_granted(&p.id);
        let has_ui = !ui.pages.is_empty()
            || !ui.actions.is_empty()
            || !ui.settings.is_empty()
            || !ui.commands.is_empty()
            || !ui.sites.is_empty();

        // 「全部插件」清单：常驻插件页要显示**没声明 UI 的插件**（它们正是
        // 干活的那批，比如 ua-fixer / block-html），所以这一份必须在下面的
        // `continue` 之前收集，不能复用 `with_ui`。
        all.push(json!({
            "id": p.id,
            "name": p.manifest.name,
            "version": p.manifest.version,
            "description": p.manifest.description,
            "api_version": p.manifest.api_version,
            "kind": p.manifest.kind,
            "dir": p.dir.display().to_string(),
            "trusted": p.mode.trusted(),
            // 单独放过行（用户 m32088 的"单次允许"）：界面据此把徽章从
            // 「安全模式」改成「已允许」，也让动作按钮点了直接跑不再弹框。
            "granted": granted,
            "has_ui": has_ui,
            // 宿主算"启用没有"时要用的缺省值：没写过配置的插件按它决定
            // 开还是关（示例插件是 false，用户自装的是 true）。
            "enabled_by_default": p.manifest.enabled_by_default,
            "hooks": hook_names(p),
            "active_hooks": active_hook_names(p),
            // 插件信息分级（低/中/高），只看 manifest 声明。
            // 插件页用它画一颗 badge，让用户在开信任模式之前先看见
            // "这个插件想要什么"（用户 m29085）。
            "risk": p.manifest.risk().as_str(),
            "risk_label": p.manifest.risk().label(),
            "risk_explain": p.manifest.risk().explain(),
            // 内置 = 随发行包分发、由我们调好的功能（不是名字带前缀）。
            "builtin": p.manifest.builtin,
            // 内置里"固定不可改"的那一档（终端、ua-fixer…）：界面连开关都不画。
            // 用户 m30554 要求把内置再分两类。
            "builtin_fixed": p.manifest.builtin_fixed,
            // 这个插件在**当前平台**上能不能跑（用户 m51768：「插件怎么说？
            // 是不是也要分类和修改一下」）。媒体转换插件带的是 `ffmpeg.exe`
            // + Windows DLL，Mac 上根本起不来 —— 界面据此换成「不支持当前系统」
            // 并把按钮灰掉，而不是让用户点了干等。
            "platform_ok": p.manifest.platform_ok(),
            "platforms": p.manifest.platforms,
            "pages": ui.pages.len(),
            "actions": ui.actions.len(),
            "settings": ui.settings.len(),
            "commands": ui.commands.len(),
            "permissions": json!({
                "net": p.manifest.permissions.net,
                "exec": p.manifest.permissions.exec,
                "notify": p.manifest.permissions.notify,
                "fs_read": p.manifest.permissions.fs_read,
                "fs_write": p.manifest.permissions.fs_write,
            }),
        }));

        if !has_ui {
            continue;
        }
        with_ui.push(json!(p.id));

        for page in &ui.pages {
            pages.push(json!({
                "plugin": p.id,
                "id": page.id,
                "title": page.title,
                "icon": page.icon,
                "replaces": page.replaces,
            }));
            if trusted && !page.replaces.is_empty() {
                replace.insert(
                    page.replaces.clone(),
                    json!({ "plugin": p.id, "page": page.id }),
                );
            }
        }

        // 动作和命令**无条件**输出（用户 m32088 / m32176 第 3 条）：
        // 以前 safe 模式下连按钮都不画，用户看不见插件能干什么，只能先把整机
        // 切到信任模式再回来找 —— 那是"要么全信、要么全不信"。现在按钮照常
        // 显示，点的时候由界面弹一次确认框（`needs_trusted` 告诉它要不要弹），
        // 允许之后本进程内不再问（`adl_plugin::hostapi::grant`）。
        for a in &ui.actions {
            actions.push(json!({
                "plugin": p.id,
                "id": a.id,
                "label": a.label,
                "place": if a.place.is_empty() { "toolbar" } else { &a.place },
                "icon": a.icon,
                // 下完自动执行的扩展名（目前用于 HLS：`.m3u8` 下完直接转 MP4）。
                // 自动执行**必须**在信任模式下（或用户放行过），否则等于背着用户跑程序。
                "auto_ext": a.auto_ext,
                // 只对这些扩展名的任务显示按钮（空 = 全都显示）。界面拿它
                // 过滤「⋯」菜单和详情页动作 —— 转码动作摆在一个 .exe 任务上
                // 毫无意义，只会让用户以为点错了（m35514）。
                "ext": a.ext,
                // 界面据此决定：点了之后是先弹确认框，还是直接跑。
                "needs_trusted": !trusted && !granted,
            }));
        }
        for c in &ui.commands {
            commands.push(json!({
                "plugin": p.id,
                "id": c.id,
                "title": c.title,
                "needs_trusted": !trusted && !granted,
            }));
        }

        for s in &ui.sites {
            // `host` / `videoPath` 会拿去给扩展 `new RegExp()`，所以只做最基本的
            // 非空校验，别在这里猜正则合不合法 —— 写错了是插件作者的事，
            // 扩展那边 `try/catch` 兜住即可。
            if s.id.trim().is_empty() || s.host.trim().is_empty() {
                continue;
            }
            sites.push(json!({
                "plugin": p.id,
                "id": s.id.trim(),
                "name": if s.name.is_empty() { s.id.as_str() } else { s.name.as_str() },
                "host": s.host.trim(),
                "videoPath": s.video_path,
                "api": s.api,
                "referer": s.referer,
                "bar": s.bar,
                "before": s.before,
                "action": if s.action.is_empty() { "resolve-media" } else { s.action.as_str() },
                // 真正去解析时要不要先问一次（safe 模式且没放过行就是 true）。
                "needs_trusted": !trusted && !granted,
            }));
        }

        for s in &ui.settings {
            settings.push(json!({
                "plugin": p.id,
                "key": s.key,
                "label": s.label,
                "kind": if s.kind.is_empty() { "string" } else { &s.kind },
                "options": s.options,
                "default": s.default,
                "note": s.note,
                "value": setting_value(values, &p.id, &s.key, &s.default),
                // 能改 = 信任模式、或用户放过行。以前只有 trusted 一种途径，
                // 于是 safe 模式下所有插件设置都是灰的 —— 连"关掉通知"都做不到。
                "editable": trusted || granted,
            }));
        }

        if let Some(th) = &ui.theme {
            if !th.accent.is_empty() {
                theme.insert(p.id.clone(), json!(th.accent));
            }
        }
    }

    json!({
        "trusted": trusted,
        "plugins": with_ui,
        // 全部已加载插件（含没有 UI 的）。侧栏「插件」分组用 `plugins`，
        // 常驻插件页用 `all` —— 后者才是"装了哪些东西"的完整视图。
        "all": all,
        "pages": pages,
        "actions": actions,
        "settings": settings,
        "commands": commands,
        // 站点适配表：给浏览器扩展认页面用（见上面 `sites` 的说明）。
        "sites": sites,
        "replace": Value::Object(replace),
        "theme": Value::Object(theme),
    })
}
