//! 把「内置插件（Rust 原生）」和「用户插件（QuickJS）」拼成一套钩子。
//!
//! 用户 m32088：「内置插件都是像终端那种的，其他的都是已安装插件了」＋
//! m32176 第 1 条「可以全部改成 rust 原生，但是单独开文件夹」——
//! 于是 `plugins/` 目录只剩用户自己装的东西，四个随包分发的行为搬进
//! `adl-builtin` crate，由这里在运行时组合。
//!
//! **为什么要单独一层**：`adl-builtin` 只依赖 `adl-core`（它得能被 CLI、
//! 测试单独用），`adl-plugin` 也不该反过来知道内置插件长什么样。组合点
//! 放在 GUI 侧，两边都干净。
//!
//! **顺序**（照抄原 JS 版的 priority：auto-concurrency 10、block-html 10、
//! ua-fixer 50、notify 10）：
//!
//! | 钩子 | 先 | 后 | 理由 |
//! |---|---|---|---|
//! | `on_resolve` | 用户插件 | 内置 | 插件可能自己指定 UA，内置只补「没指定」的空缺 |
//! | `on_plan` | 内置 | 用户插件 | 内置先压并发，用户的站点规则可以再上调/下调 |
//! | `on_response` | 内置 | 用户插件 | 内置先拦 HTML 错误页，用户的 guard 仍有机会看 |
//! | `on_complete` | 内置 | 用户插件 | 通知先发，插件的后续动作（转码）最后跑 |
//!
//! 反过来（内置永远最后写）会让 UA 伪装覆盖掉插件的选择 —— 而插件是用户
//! 装了并（在信任模式下）显式授权的，它的意愿优先。

use adl_core::{
    AdlError, Candidate, Completed, DownloadPlan, Hooks, Progress, ResponseVerdict, Verdict,
};
use adl_builtin::BuiltinHooks;
use adl_plugin::plugin_hooks::PluginHooks;
use std::sync::Arc;

/// 引擎实际拿到的钩子：内置 + 用户插件。
pub struct GuiHooks {
    pub(crate) builtin: BuiltinHooks,
    pub(crate) plugins: Arc<PluginHooks>,
}

impl GuiHooks {
    pub fn new(builtin: BuiltinHooks, plugins: Arc<PluginHooks>) -> Self {
        Self { builtin, plugins }
    }

    /// 插件页要的那份快照（内置插件由 `plugins.rs` 另外拼进去，不走这里）。
    pub fn ui_snapshot(&self, values: &adl_plugin::ui::SettingsValues) -> serde_json::Value {
        self.plugins.ui_snapshot(values)
    }

    pub fn render(&self, plugin: &str, page: &str, ctx: &serde_json::Value) -> Option<serde_json::Value> {
        self.plugins.render(plugin, page, ctx)
    }

    pub fn run_action(
        &self,
        plugin: &str,
        action: &str,
        payload: &serde_json::Value,
    ) -> Option<serde_json::Value> {
        self.plugins.run_action(plugin, action, payload)
    }

    pub fn run_command(&self, plugin: &str, command: &str) -> Option<serde_json::Value> {
        self.plugins.run_command(plugin, command)
    }

    /// 转换插件在不在（用户 m38685 之后只看**装没装**，不看放没放行）。
    ///
    /// 直接问内置钩子：`build_hooks` 每次重建时已经算好塞进
    /// `converter_present` 了，这里不必再翻一遍插件清单。
    /// 「新建下载」窗靠它决定要不要出那条黄条（用户 m37230 问的就是这个：
    /// 「没安装这个 ffmpeg 插件…应该会出问题的吧？」）。
    pub fn converter_ready(&self) -> bool {
        self.builtin.converter_present
    }

    /// 这个插件现在能不能跑（装了、且信任模式或用户放过一次）。
    ///
    /// 站点解析（`resolve.rs`）是插件干的活，动手之前要问一句 —— 没装就得
    /// 告诉用户去市场装，装了没放行就得弹确认框，别让占位窗干等着。
    pub fn plugin_allowed(&self, plugin: &str) -> bool {
        // 内置解析引擎不经 QuickJS、没有插件权限闸：它是固定常开能力。
        if plugin == adl_builtin::resolver::ID {
            return true;
        }
        self.plugins.allowed_by_id(plugin)
    }

    /// 声明了站点适配的插件表（给 `/bridge` 下发、给插件页显示用）。
    ///
    /// 只返回**当前启用**的插件：用户关掉一个站点插件，浏览器那边就该跟着
    /// 不出按钮，而不是点了才发现没人接。`enabled` 由调用方按配置过滤好再问，
    /// 这里只做 `ui_snapshot` 的取字段动作。
    pub fn sites(&self) -> Vec<serde_json::Value> {
        let snap = self.ui_snapshot(&adl_plugin::ui::SettingsValues::new());
        let mut out = adl_builtin::resolver::sites();
        let extra = snap.get("sites")
            .and_then(|x| x.as_array())
            .cloned()
            .unwrap_or_default();
        for s in extra {
            // 内置解析引擎优先：旧用户装过的 com.kralisxc.site-resolver 仍可
            // 留着给其他站点用，但同一个站点（id+host）不能重复下发，否则
            // 扩展会看到两个相同按钮来源。
            let id = s.get("id").and_then(|x| x.as_str()).unwrap_or("");
            let host = s.get("host").and_then(|x| x.as_str()).unwrap_or("");
            let duplicate = out.iter().any(|b| {
                b.get("id").and_then(|x| x.as_str()) == Some(id)
                    && b.get("host").and_then(|x| x.as_str()) == Some(host)
            });
            if !duplicate {
                out.push(s);
            }
        }
        out
    }
}

impl std::fmt::Debug for GuiHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GuiHooks")
            .field("builtin", &self.builtin)
            .field("plugins", &self.plugins.len())
            .finish()
    }
}

impl Hooks for GuiHooks {
    fn on_resolve(&self, url: &str) -> Result<Vec<Candidate>, AdlError> {
        let mut cands = self.plugins.on_resolve(url)?;
        // 用户插件先过。只有它**没**指定 UA 时才由内置补上 ——
        // 原 JS 的 ua-fixer 是无条件覆盖，但那时它排在所有插件最后；
        // 现在内置和用户插件分属两层，「用户的意愿优先」更讲得通。
        if self.builtin.ua_fixer {
            for c in &mut cands {
                if c.user_agent.is_none() {
                    c.user_agent = Some(adl_builtin::BROWSER_UA.to_string());
                }
            }
        }
        Ok(cands)
    }

    fn on_plan(&self, plan: &mut DownloadPlan) -> Result<(), AdlError> {
        // 内置先：按站点压并发（只会往下压，不会抬高引擎的期望值）。
        self.builtin.on_plan(plan)?;
        // 再让用户插件改 —— 它在信任模式下被显式授权过，可以推翻内置的判断。
        self.plugins.on_plan(plan)
    }

    fn on_before_request(
        &self,
        seg_index: usize,
        start: u64,
        end: u64,
    ) -> Result<Verdict, AdlError> {
        // 内置四个行为都不在 beforeRequest 上（`BuiltinHooks` 走 trait 默认 = 放行），
        // 但还是调一下：以后加内置 guard 时不用回来改这里。
        let v = self.builtin.on_before_request(seg_index, start, end)?;
        if !matches!(v, Verdict::Allow) {
            return Ok(v);
        }
        self.plugins.on_before_request(seg_index, start, end)
    }

    fn on_response(
        &self,
        seg_index: usize,
        status: u16,
        content_type: Option<&str>,
    ) -> Result<ResponseVerdict, AdlError> {
        // 内置先拦 HTML 错误页：这是"别把登录页当文件存下来"的兜底，
        // 用户插件仍有否决权（它可以返回 Deny 或 Retry）。
        let v = self.builtin.on_response(seg_index, status, content_type)?;
        if !matches!(v, ResponseVerdict::Allow) {
            return Ok(v);
        }
        self.plugins.on_response(seg_index, status, content_type)
    }

    fn on_progress(&self, p: Progress) {
        self.builtin.on_progress(p.clone());
        self.plugins.on_progress(p);
    }

    fn on_retry(&self, seg_index: usize, attempt: u8, error: &str) {
        self.builtin.on_retry(seg_index, attempt, error);
        self.plugins.on_retry(seg_index, attempt, error);
    }

    fn on_preempt(&self, seg_index: usize, preempts: u8) {
        self.builtin.on_preempt(seg_index, preempts);
        self.plugins.on_preempt(seg_index, preempts);
    }

    fn on_degrade(&self, concurrency: usize, reason: &str) {
        self.builtin.on_degrade(concurrency, reason);
        self.plugins.on_degrade(concurrency, reason);
    }

    fn on_complete(&self, c: &Completed) -> Result<(), AdlError> {
        // 内置先发通知（几毫秒），再交给插件跑后续动作（可能是几分钟的转码）。
        self.builtin.on_complete(c)?;
        self.plugins.on_complete(c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use adl_core::SegmentTable;

    fn plan(url: &str, concurrency: usize) -> DownloadPlan {
        DownloadPlan {
            url: url.to_string(),
            total: 1024,
            segments: SegmentTable::single(1024),
            concurrency,
            user_agent: String::new(),
            referer: None,
            headers: Vec::new(),
        }
    }

    /// 没装任何用户插件时，内置行为照常工作。
    #[test]
    fn builtin_still_works_without_plugins() {
        let h = GuiHooks::new(
            BuiltinHooks::from_flags(true, true, false, false, false),
            Arc::new(PluginHooks::new(Vec::new())),
        );

        let cands = h.on_resolve("https://example.com/a.bin").unwrap();
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].url, "https://example.com/a.bin");

        let mut p = plan("https://github.com/a.zip", 32);
        h.on_plan(&mut p).unwrap();
        assert_eq!(p.concurrency, 4, "内置应该把 github 压到 4");

        assert!(matches!(
            h.on_response(0, 200, Some("text/html")).unwrap(),
            ResponseVerdict::Deny { .. }
        ));
    }

    /// 关掉的内置行为不能生效（插件页的开关要真的能关）。
    #[test]
    fn disabled_builtin_stays_quiet() {
        let h = GuiHooks::new(
            BuiltinHooks::from_flags(false, false, false, false, false),
            Arc::new(PluginHooks::new(Vec::new())),
        );
        let mut p = plan("https://github.com/a.zip", 32);
        h.on_plan(&mut p).unwrap();
        assert_eq!(p.concurrency, 32);
        assert_eq!(
            h.on_response(0, 200, Some("text/html")).unwrap(),
            ResponseVerdict::Allow
        );
    }

    #[test]
    fn builtin_resolver_is_available_without_any_external_plugin() {
        let h = GuiHooks::new(
            BuiltinHooks::all_enabled(),
            Arc::new(PluginHooks::new(Vec::new())),
        );
        assert!(h.plugin_allowed(adl_builtin::resolver::ID));
        let sites = h.sites();
        assert_eq!(sites.len(), 1, "没有外部插件时也应下发内置站点");
        assert_eq!(sites[0]["plugin"], adl_builtin::resolver::ID);
        assert_eq!(sites[0]["id"], "mse");
        assert_eq!(sites[0]["host"], "bilibili.com");
    }
}
