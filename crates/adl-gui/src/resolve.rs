//! 站点解析的调度层：问解析引擎"这条视频该下哪个地址"，再把结果填回占位窗。
//!
//! ## 当前架构（0.4.0 起）
//!
//! **核心解析引擎内置**：`adl_builtin::resolver` 是 Rust 原生 async 实现，
//! 随安装包固定提供、不需要市场安装也不能关闭。它直接调用视频站自己的公开
//! 接口、由本机探测 CDN，不使用任何第三方解析服务；站点与按钮位置由内置
//! `sites()` 经 `/bridge` 下发给扩展。
//!
//! **外部插件仍可扩展另外的站点**：启用了的 QuickJS 插件可通过
//! `[[ui.sites]]` + `onAction("resolve-media")` 接入；与内置站点重复的条目
//! 由 `GuiHooks::sites()` 过滤，内置优先。
//!
//! 这里负责调度：找到解析人、外部插件先等权限放行、把结果塞回屏幕上的占位窗。

use serde_json::{json, Value};
use std::sync::Arc;

use crate::Gui;

/// 插件里干这件事的动作名（站点没另指定 `action` 时用它）。
pub const RESOLVE_ACTION: &str = "resolve-media";

/// 谁是这单的解析人。
///
/// `want` 为空时按 `site` 找：站点表里 `id == site` 的那条就指明了 `plugin`，
/// 所以这里不必再猜。扩展只报"哪个站点的哪个视频"，不该由它决定用哪个插件 ——
/// 换一个解析插件时，扩展那边什么都不用改。
fn pick_plugin(gui: &Gui, want: &str, site: &str) -> Option<String> {
    let hooks = gui.hooks.lock().unwrap().clone();
    // `GuiHooks::sites()` 只含**当前启用**的插件（`build_hooks` 已按配置过滤），
    // 所以用户关掉站点插件后，这里自然找不到人、占位窗会提示去装。
    hooks
        .sites()
        .iter()
        .find(|s| {
            let plugin = s.get("plugin").and_then(|x| x.as_str()).unwrap_or("");
            if !want.is_empty() {
                plugin == want
            } else {
                s.get("id").and_then(|x| x.as_str()) == Some(site)
            }
        })
        .and_then(|s| s.get("plugin").and_then(|x| x.as_str()).map(|s| s.to_string()))
}

/// 在这个站点上出按钮之前，先问一声"有没有人管这活"。
///
/// 扩展自己也能从 `/bridge` 的 `sites` 判断，所以这个函数平时用不上；
/// 留着是因为将来本体要画插件页的"站点适配"清单（用户 m46604 的"放到插件
/// 中心去"）时，同一套判断不必再写第二遍。
#[allow(dead_code)]
pub fn site_known(gui: &Gui, plugin: &str, site: &str) -> bool {
    let hooks = gui.hooks.lock().unwrap().clone();
    hooks.sites().iter().any(|s| {
        s.get("plugin").and_then(|x| x.as_str()) == Some(plugin)
            && s.get("id").and_then(|x| x.as_str()) == Some(site)
    })
}

/// 在后台跑一次解析，然后把结果（或失败原因）投回那个占位窗。
///
/// `key` 与占位包一致，界面那边靠它把地址填进**同一个**窗口，而不是另开一个。
/// `cookies` 由扩展按 `[[ui.sites]].api` 那个源取来 —— 画质取决于登录状态，
/// 未登录一般只到 480P/360P，要高清就得把登录 Cookie 递过来。
pub fn spawn_fill(gui: Arc<Gui>, key: String, spec: Value, ua: String) {
    let want_plugin = spec.get("plugin").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
    let site = spec.get("site").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
    let vid = spec.get("vid").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
    let cookies = spec.get("cookies").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
    let referer = spec.get("referer").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
    if vid.is_empty() || site.is_empty() {
        return;
    }

    let ua = if ua.trim().is_empty() {
        adl_builtin::BROWSER_UA.to_string()
    } else {
        ua
    };

    // 先过权限闸，再占"正在进行"的坑。
    //
    // 顺序不能反：解析插件要联网（`net = true`），safe 模式下一律拒绝。要是在
    // 这里直接开跑，用户只会看到占位窗里一句"插件没有应答"，还得自己去插件页
    // 找开关（用户 m46604 第 4 项要的是**首次点按钮弹一次确认**）。所以先问，
    // 没放行就把这单塞进 `pending_grant` 让界面在占位窗里画一张放行卡片，
    // 用户点了「允许并继续」之后再回到这里。
    let plugin = {
        match pick_plugin(&gui, &want_plugin, &site) {
            Some(p) => p,
            None => {
                fill_note(
                    &gui,
                    &key,
                    &ua,
                    &referer,
                    "没有插件负责这个站点。到「插件」页的插件市场装一个站点解析插件，\
                     装好后再点一次这个按钮。"
                        .to_string(),
                );
                return;
            }
        }
    };
    {
        let hooks = gui.hooks.lock().unwrap().clone();
        if !hooks.plugin_allowed(&plugin) {
            let spec = json!({
                "plugin": plugin,
                "site": site,
                "vid": vid,
                "cookies": cookies,
                "referer": referer,
            });
            // 卡片上给人看的名字：能拿到 manifest 里的显示名就用它，
            // 拿不到才退回 id（用户 m48055 看到的是「com.kralisxc.site-resolver」，
            // 那不是个能让人判断"该不该点允许"的名字）。
            let (shown, explain) = {
                let snap = hooks.ui_snapshot(&Default::default());
                let entry = snap
                    .get("all")
                    .and_then(|x| x.as_array())
                    .and_then(|arr| {
                        arr.iter()
                            .find(|p| p.get("id").and_then(|x| x.as_str()) == Some(plugin.as_str()))
                    });
                let name = entry
                    .and_then(|p| p.get("name"))
                    .and_then(|x| x.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(plugin.as_str())
                    .to_string();
                let why = entry
                    .and_then(|p| p.get("risk_explain"))
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .trim()
                    .trim_end_matches(['。', '.'])
                    .to_string();
                (name, why)
            };
            if let Ok(mut q) = gui.pending_grant.lock() {
                // 同一个 key 只问一次：连点几下不该弹好几个框。
                if !q.iter().any(|r| r.resolve.as_ref().map(|t| t.0 == key).unwrap_or(false)) {
                    q.push(crate::GrantReq {
                        plugin: plugin.clone(),
                        name: shown,
                        title: "允许「视频站解析」运行吗？".to_string(),
                        what: "从视频页解析出真正能下载的地址".to_string(),
                        why: if explain.is_empty() {
                            "它需要联网去问站点接口。".to_string()
                        } else {
                            format!("{explain}。")
                        },
                        action: RESOLVE_ACTION.to_string(),
                        task_id: 0,
                        resolve: Some((key, spec, ua)),
                    });
                }
            }
            return;
        }
    }

    // 同一个 key 只解析一趟：用户连点几下时，第二、三次不必各自再问一轮接口
    // 和 CDN 节点（那样既慢又互相抢 socket，用户 m38338 就是这么点卡的）。
    {
        let mut set = gui.resolving.lock().unwrap();
        if !set.insert(key.clone()) {
            return;
        }
    }

    let payload = json!({
        "site": site,
        "vid": vid,
        "cookies": cookies,
        "referer": referer,
        "userAgent": ua,
    });

    // 内置解析引擎是 async Rust 原生实现：丢到 GUI 的 tokio runtime，
    // 网络等待不占界面线程，也不经过 QuickJS 的同步动作线程。
    if plugin == adl_builtin::resolver::ID {
        let ua2 = ua.clone();
        let referer2 = referer.clone();
        let handle = gui.rt.handle().clone();
        let gui2 = gui.clone();
        handle.spawn(async move {
            let res = Some(adl_builtin::resolver::resolve(&payload).await);
            finish(&gui2, &key, &ua2, &referer2, res);
            gui2.resolving.lock().unwrap().remove(&key);
        });
        return;
    }

    // 外部解析插件的动作在插件自己的 OS 线程上同步跑，几百毫秒到几秒 ——
    // 绝不能占着界面线程。丢给普通线程；`run_action` 自己处理 tokio 上下文。
    std::thread::spawn(move || {
        let hooks = gui.hooks.lock().unwrap().clone();
        let res = hooks.run_action(&plugin, RESOLVE_ACTION, &payload);
        finish(&gui, &key, &ua, &referer, res);
        // 🔴 不管成功失败都要撤掉这个坑。
        //
        // `resolving` 的语义只是"这一单**正在**解析"，用来挡住用户连点几下
        // 时并发的第二、三条（用户 m38338 就是这么点卡的）。它**不是**"这个
        // 视频已经解析过"的存档 —— 早先只在失败路径才 remove，于是成功解析
        // 一次之后这个 key 就永远留在集合里，用户第二次点同一个视频被上面
        // 的 `set.insert` 直接吞掉：窗口原地转圈、什么都不发生（用户 m49516
        // 报的"同一视频再解析就解析不出来"）。解析完就忘掉它。
        gui.resolving.lock().unwrap().remove(&key);
    });
}

/// 把插件返回的东西翻译成一包预填。
fn finish(gui: &Arc<Gui>, key: &str, ua: &str, referer: &str, res: Option<Value>) {
    let Some(v) = res else {
        fill_note(
            gui,
            key,
            ua,
            referer,
            "解析插件没有应答（可能被关掉了，或者它跑挂了）。".to_string(),
        );
        return;
    };
    // 插件按约定返回 `{ok, url, audio, out, quality}`；也接受 `{error}`。
    let ok = v.get("ok").and_then(|x| x.as_bool()).unwrap_or(false);
    if !ok {
        let why = v
            .get("error")
            .or_else(|| v.get("message"))
            .and_then(|x| x.as_str())
            .unwrap_or("插件没有给出可下载的地址");
        fill_note(gui, key, ua, referer, format!("没解析出可下载的地址：{why}"));
        return;
    }
    let url = v.get("url").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
    if url.is_empty() {
        fill_note(
            gui,
            key,
            ua,
            referer,
            "插件说解析成功了，却没有给出地址。".to_string(),
        );
        return;
    }
    let txt = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
    let quality = txt("quality");
    let p = crate::Prefill {
        url,
        audio: txt("audio"),
        out: txt("out"),
        referer: referer.to_string(),
        user_agent: ua.to_string(),
        key: key.to_string(),
        ..Default::default()
    };
    if let Ok(mut q) = gui.pending_prefill.lock() {
        q.push(p);
    }
    if !quality.is_empty() {
        crate::push_notice(
            gui,
            crate::notice::Level::Info,
            "浏览器接管".to_string(),
            format!("解析完成：{quality}"),
        );
    }
}

/// 用户在放行卡片上点了「不允许」。
///
/// 占位窗已经摆在屏幕上了，必须给它一句交代，否则它会一直转圈等一个永远
/// 不会来的地址（用户看到的就是"卡住了"）。顺便把"正在进行"的坑清掉，
/// 免得下次点同一个视频被 `resolving` 当成重复请求吞掉。
pub fn refuse(gui: &Arc<Gui>, key: &str, ua: &str, referer: &str) {
    gui.resolving.lock().unwrap().remove(key);
    fill_note(
        gui,
        key,
        ua,
        referer,
        "没有允许解析插件联网，所以这条视频拿不到地址。想下载就再点一次按钮，\
         在窗口里点「允许并继续」。"
            .to_string(),
    );
}

/// 把"为什么没下文"填进占位窗 —— 否则它会一直转着圈等一个不会来的地址。
fn fill_note(gui: &Arc<Gui>, key: &str, ua: &str, referer: &str, note: String) {
    crate::push_notice(
        gui,
        crate::notice::Level::Warn,
        "浏览器接管".to_string(),
        note.clone(),
    );
    if let Ok(mut q) = gui.pending_prefill.lock() {
        q.push(crate::Prefill {
            key: key.to_string(),
            note,
            user_agent: ua.to_string(),
            referer: referer.to_string(),
            ..Default::default()
        });
    }
}
