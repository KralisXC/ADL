//! 四个内置行为的执行体。
//!
//! **一个 `BuiltinHooks` 同时实现四个行为，不做通用的插件串联。**
//! 每个行为在原 JS 版里是一个独立插件，`PluginHooks` 会把它们按 priority 依次调用；
//! 但 `onPlan` 的语义是"读-改-写同一份 plan"，多个实现串联时优先级不同结果就不同。
//! 内置这四个是固定的、由我们自己调的，顺序写死更好推理（用户 m32088）。
//!
//! 行为对照表（改任何一条都要回头看 `plugins/*/main.js`）：
//!
//! | 行为 | hook | 原插件 |
//! |---|---|---|
//! | auto-concurrency | `on_plan` | `plugins/auto-concurrency/main.js` |
//! | block-html | `on_response` | `plugins/block-html/main.js` |
//! | ua-fixer | `on_resolve` / `on_plan` | `plugins/ua-fixer/main.js` |
//! | notify-on-complete | `on_complete` | `plugins/notify-on-complete/main.js` |

use adl_core::{AdlError, Candidate, Completed, DownloadPlan, Hooks, ResponseVerdict};
use std::sync::Arc;

/// "完成通知"的出口。
///
/// 内置插件不能依赖 `adl_plugin`（`adl_plugin` 依赖 `adl_core`，反过来再指回去
/// 就是循环依赖），所以不直接调 `hostapi::notify`，而是由 GUI 侧注入一个回调，
/// 接到它自己的消息中心 / 系统通知上。
pub type NotifyFn = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// 伪装成浏览器用的 UA。
///
/// 一个字都不能改：部分站点（网盘/防盗链）是按 UA 白名单放行的，
/// 换成别的版本号就可能又被拒（原 `plugins/ua-fixer/main.js:6`）。
pub const BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
(KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 Edg/131.0.0.0";

/// 按 host 给并发上限（原 `plugins/auto-concurrency/main.js:11-16`）。
///
/// JS 用 `indexOf(h) >= 0` 匹配（等价于"包含"），`URL.hostname` 已经是小写，
/// 所以这里是"小写 host 包含规则串"。命中多条取**最小**值 —— 比 JS 更保守：
/// JS 是遇到第一条就返回，`tencent.github.com` 会先命中 github.com 给 4；
/// 我们要求这种"既像 GitHub 又像腾讯"的站按更严的 1 走（用户 m32088 的用例）。
const CONCURRENCY_RULES: &[(&str, usize)] = &[
    ("github.com", 4),
    ("githubusercontent.com", 4),
    ("sourceforge.net", 4),
    ("tencent", 1),
];

/// 内置插件的执行体。四个行为固定按此顺序组合，不做通用插件串联。
///
/// `Debug` 手写：`notify` 是 `dyn Fn`，没法 derive（引擎那边打印 hook 时
/// 只要知道"挂了没有"，不需要看闭包本身）。
#[derive(Clone, Default)]
pub struct BuiltinHooks {
    pub auto_concurrency: bool,
    pub block_html: bool,
    pub ua_fixer: bool,
    pub notify_on_complete: bool,
    /// `notify_on_complete` 为真时用来弹通知；为 `None` 就只跳过通知这一步。
    pub notify: Option<NotifyFn>,
}

impl std::fmt::Debug for BuiltinHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BuiltinHooks")
            .field("auto_concurrency", &self.auto_concurrency)
            .field("block_html", &self.block_html)
            .field("ua_fixer", &self.ua_fixer)
            .field("notify_on_complete", &self.notify_on_complete)
            .field("notify", &self.notify.is_some())
            .finish()
    }
}

impl BuiltinHooks {
    /// 按 `enabled` 判定函数决定各行为的开关（插件页的开关状态由 GUI 传入）。
    pub fn from_flags(
        auto_concurrency: bool,
        block_html: bool,
        ua_fixer: bool,
        notify_on_complete: bool,
    ) -> Self {
        Self {
            auto_concurrency,
            block_html,
            ua_fixer,
            notify_on_complete,
            notify: None,
        }
    }

    /// 四个行为全开（`notify` 仍需另挂，否则完成通知发不出去）。
    pub fn all_enabled() -> Self {
        Self::from_flags(true, true, true, true)
    }

    /// 挂上通知出口。链式写法方便 GUI 侧一行构造。
    pub fn with_notify(mut self, f: NotifyFn) -> Self {
        self.notify = Some(f);
        self
    }
}

/// 从 URL 里抠 hostname。
///
/// 不用 `url` crate：adl-builtin 不想为这一处字符串处理多引一条依赖
/// （adl-core 已经有 url，但没再导出给下游用）。JS 版用的是
/// `new URL(u).hostname` —— 它顺带做两件事，这里也要做：
/// 去掉 userinfo（`user:pass@`）和端口（`:8443`），只留域名。
fn host_of(url: &str) -> String {
    let after_scheme = match url.split_once("//") {
        Some((_, rest)) => rest,
        // 没有 scheme（`example.com/a` 这种）：JS 的 URL 会解析失败、host 为空，
        // 我们也返回空 —— 空 host 不命中任何规则，等价于"不动"。
        None => return String::new(),
    };
    let authority = match after_scheme.find(['/', '?', '#']) {
        Some(i) => &after_scheme[..i],
        None => after_scheme,
    };
    let no_userinfo = match authority.rfind('@') {
        Some(i) => &authority[i + 1..],
        None => authority,
    };
    // IPv6 字面量 `[::1]:80` 里的冒号不是端口分隔符，先跳过方括号。
    let host = if no_userinfo.starts_with('[') {
        match no_userinfo.find(']') {
            Some(i) => &no_userinfo[..=i],
            None => no_userinfo,
        }
    } else {
        match no_userinfo.rfind(':') {
            Some(i) => &no_userinfo[..i],
            None => no_userinfo,
        }
    };
    host.to_ascii_lowercase()
}

/// 人读的文件大小：`B` / `KB` / `MB` / `GB`，非字节单位保留一位小数。
///
/// 原 JS 只分两档（`>= 1 MB` 显示 `x.x MB`，否则显示 `N 字节`，见
/// `plugins/notify-on-complete/main.js:4-6`），这里补上 KB/GB —— 与
/// `adl-app` 的 `human_size` 同格式，界面各处对数就不会出现两种写法。
pub fn human_size(n: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

impl Hooks for BuiltinHooks {
    fn on_resolve(&self, url: &str) -> Result<Vec<Candidate>, AdlError> {
        let mut cand = Candidate {
            url: url.to_string(),
            ..Default::default()
        };
        // ua-fixer：原 JS 的 `ONLY_HOSTS = []` 表示"对所有站点生效"，
        // 命中后无条件 `rewrite` 成固定 UA，**不看请求里原本有没有 UA**
        // （`plugins/ua-fixer/main.js:9-19`）。这里照抄这个无条件覆盖，
        // 不做"已有 UA 就不动"的改写 —— 那是另一种行为。
        if self.ua_fixer {
            cand.user_agent = Some(BROWSER_UA.to_string());
        }
        Ok(vec![cand])
    }

    fn on_plan(&self, plan: &mut DownloadPlan) -> Result<(), AdlError> {
        // 顺序无关（两个行为都不读对方写的东西），但固定下来便于复现：
        // 先并发，再 UA。
        if self.auto_concurrency {
            let host = host_of(&plan.url);
            if !host.is_empty() {
                let mut cap: Option<usize> = None;
                for (needle, limit) in CONCURRENCY_RULES {
                    if host.contains(needle) {
                        cap = Some(match cap {
                            Some(c) => c.min(*limit),
                            None => *limit,
                        });
                    }
                }
                // 只往下压，不往上抬：引擎的期望值本来就小的时候保持原样
                // （JS 的 `Math.min(c, plan.concurrency)`）。
                if let Some(c) = cap {
                    plan.concurrency = plan.concurrency.min(c);
                }
            }
        }
        if self.ua_fixer {
            plan.user_agent = BROWSER_UA.to_string();
        }
        Ok(())
    }

    fn on_response(
        &self,
        _seg_index: usize,
        status: u16,
        content_type: Option<&str>,
    ) -> Result<ResponseVerdict, AdlError> {
        if !self.block_html {
            return Ok(ResponseVerdict::Allow);
        }
        // 原 JS：`(status === 200 || status === 206) && ct.indexOf("text/html") >= 0`
        // （`plugins/block-html/main.js:6-11`）。404 之类的错误页故意放行 ——
        // 那是 HTTP 层的错，引擎自己会按状态码处理，轮不到插件再喊一次。
        let ct = content_type.unwrap_or("").to_ascii_lowercase();
        if (status == 200 || status == 206) && ct.contains("text/html") {
            return Ok(ResponseVerdict::Deny {
                reason: "服务器返回的是 HTML 页面（疑似错误页/登录页），已拒绝写入".to_string(),
            });
        }
        Ok(ResponseVerdict::Allow)
    }

    fn on_complete(&self, c: &Completed) -> Result<(), AdlError> {
        if self.notify_on_complete {
            if let Some(f) = &self.notify {
                let body = format!("{}（{}）", c.path.display(), human_size(c.total));
                f("下载完成", &body);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use adl_core::{SegmentTable, Verdict};
    use std::sync::Mutex;

    fn plan_for(url: &str, concurrency: usize) -> DownloadPlan {
        let total = 1024u64;
        DownloadPlan {
            url: url.to_string(),
            total,
            segments: SegmentTable::single(total),
            concurrency,
            user_agent: "adl/0.2".to_string(),
            referer: None,
            headers: Vec::new(),
        }
    }

    fn concurrency_only() -> BuiltinHooks {
        BuiltinHooks::from_flags(true, false, false, false)
    }

    #[test]
    fn auto_concurrency_caps_known_hosts() {
        let h = concurrency_only();

        let mut p = plan_for("https://github.com/a/b.zip", 32);
        h.on_plan(&mut p).unwrap();
        assert_eq!(p.concurrency, 4, "github.com 应压到 4");

        // 子域也命中（JS 的 indexOf 匹配）
        let mut p = plan_for("https://objects.githubusercontent.com/x", 32);
        h.on_plan(&mut p).unwrap();
        assert_eq!(p.concurrency, 4);

        // 没命中就不动
        let mut p = plan_for("https://example.com/f.bin", 32);
        h.on_plan(&mut p).unwrap();
        assert_eq!(p.concurrency, 32);

        // 规则串大小写不敏感（host 会先 to_ascii_lowercase）
        let mut p = plan_for("https://dl.Tencent.com/a.exe", 16);
        h.on_plan(&mut p).unwrap();
        assert_eq!(p.concurrency, 1);

        // 命中多条取最小：tencent.github.com 既像 GitHub 又像腾讯 → 1
        let mut p = plan_for("https://tencent.github.com/a.zip", 32);
        h.on_plan(&mut p).unwrap();
        assert_eq!(p.concurrency, 1);
    }

    #[test]
    fn auto_concurrency_never_raises_existing_cap() {
        let h = concurrency_only();
        let mut p = plan_for("https://github.com/a.zip", 2);
        h.on_plan(&mut p).unwrap();
        assert_eq!(p.concurrency, 2, "引擎期望值更小时不该被抬高");
    }

    #[test]
    fn auto_concurrency_off_by_default_flag() {
        let h = BuiltinHooks::from_flags(false, false, false, false);
        let mut p = plan_for("https://github.com/a.zip", 32);
        h.on_plan(&mut p).unwrap();
        assert_eq!(p.concurrency, 32, "关掉后不该动 plan");
    }

    #[test]
    fn block_html_denies_html_body() {
        let h = BuiltinHooks::from_flags(false, true, false, false);

        let v = h.on_response(0, 200, Some("text/html; charset=utf-8")).unwrap();
        assert!(matches!(v, ResponseVerdict::Deny { .. }), "200 + text/html 应拒绝");

        let v = h.on_response(0, 200, Some("text/plain")).unwrap();
        assert_eq!(v, ResponseVerdict::Allow);

        let v = h.on_response(0, 404, Some("text/html")).unwrap();
        assert_eq!(v, ResponseVerdict::Allow, "非 200/206 的 HTML 错误页放行");

        // 大小写：CT 要 to_ascii_lowercase 后再比
        let v = h.on_response(0, 206, Some("TEXT/HTML")).unwrap();
        assert!(matches!(v, ResponseVerdict::Deny { .. }), "206 + TEXT/HTML 应拒绝");

        let v = h.on_response(0, 200, None).unwrap();
        assert_eq!(v, ResponseVerdict::Allow, "没有 Content-Type 不该拦");
    }

    #[test]
    fn ua_fixer_sets_browser_ua_on_resolve_and_plan() {
        let h = BuiltinHooks::from_flags(false, false, true, false);

        let cands = h.on_resolve("https://example.com/f.bin").unwrap();
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].url, "https://example.com/f.bin");
        assert_eq!(cands[0].user_agent.as_deref(), Some(BROWSER_UA));
        assert!(BROWSER_UA.contains("Edg/131.0.0.0"));

        let mut p = plan_for("https://example.com/f.bin", 8);
        h.on_plan(&mut p).unwrap();
        assert_eq!(p.user_agent, BROWSER_UA);

        // 关掉时不碰 UA，走 trait 默认（on_resolve 只回一个原样候选）
        let off = BuiltinHooks::from_flags(false, false, false, false);
        let cands = off.on_resolve("https://example.com/f.bin").unwrap();
        assert!(cands[0].user_agent.is_none());
    }

    #[test]
    fn notify_on_complete_reports_path_and_size() {
        let sink: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let s = sink.clone();
        let h = BuiltinHooks::from_flags(false, false, false, true).with_notify(Arc::new(
            move |title: &str, body: &str| {
                s.lock().unwrap().push(format!("{title}|{body}"));
            },
        ));

        h.on_complete(&Completed {
            path: std::path::PathBuf::from("E:\\下载\\video.mp4"),
            total: 5 * 1024 * 1024,
            sha256: None,
            url: "https://example.com/video.mp4".to_string(),
        })
        .unwrap();

        // 先拷出来再断言 —— 直接拿着 guard 去断言会把它活到函数末尾，
        // 后面再 `sink.lock()` 就是自己锁自己（测试会挂死，不是失败）。
        let got: Vec<String> = sink.lock().unwrap().clone();
        assert_eq!(got.len(), 1);
        assert!(got[0].contains("下载完成"));
        assert!(got[0].contains("video.mp4"), "正文要带文件名：{}", got[0]);
        assert!(got[0].contains("5.0 MB"), "大小格式要对：{}", got[0]);

        // 关掉后不该发
        let quiet = BuiltinHooks::from_flags(false, false, false, false);
        quiet
            .on_complete(&Completed {
                path: std::path::PathBuf::from("x"),
                total: 1,
                sha256: None,
                url: String::new(),
            })
            .unwrap();
        assert_eq!(sink.lock().unwrap().len(), 1);
    }

    #[test]
    fn browser_ua_is_byte_exact() {
        // 常量是用 `\` 折行写的，折行处必须正好留一个空格 —— 少/多一个空格
        // 在 UA 白名单站点上就是"能不能下"的区别，所以逐字节钉死。
        // 这里故意用 `concat!` 拼接，避免断言自己也被同一个折行规则带偏。
        assert_eq!(
            BROWSER_UA,
            concat!(
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 ",
                "(KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 Edg/131.0.0.0"
            )
        );
        assert!(BROWSER_UA.contains("537.36 (KHTML"), "折行后必须保留那个空格");
    }

    #[test]
    fn human_size_matches_display_convention() {        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(1024), "1.0 KB");
        assert_eq!(human_size(1024 * 1024), "1.0 MB");
        assert_eq!(human_size(1536 * 1024), "1.5 MB");
        assert_eq!(human_size(3 * 1024 * 1024 * 1024), "3.0 GB");
    }

    #[test]
    fn host_parsing_handles_ports_and_userinfo() {
        assert_eq!(host_of("https://github.com/a"), "github.com");
        assert_eq!(host_of("https://user:pw@GitHub.com:8443/a"), "github.com");
        assert_eq!(host_of("https://example.com?q=1"), "example.com");
        assert_eq!(host_of("example.com/a"), "", "没有 scheme 就当解析失败");
    }

    #[test]
    fn builtin_hooks_do_not_touch_before_request() {
        // 四个行为都不在 onBeforeRequest 上，默认实现必须放行
        let h = BuiltinHooks::all_enabled();
        assert_eq!(h.on_before_request(0, 0, 1023).unwrap(), Verdict::Allow);
    }
}
