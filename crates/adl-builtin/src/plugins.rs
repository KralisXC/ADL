//! 内置插件的元数据目录。
//!
//! 这里只有"身份证"（`BuiltinInfo`），没有任何执行逻辑 —— 插件页要像列真插件
//! 一样把这四个列出来（id/名字/描述/版本/hook 点/能否关闭），但它不需要、
//! 也不该为了画一行字就构造一个 `BuiltinHooks`。
//!
//! 四个插件原本是 QuickJS 写的（`plugins/*/main.js`），改成 Rust 原生实现是为了
//! 不再为这几行策略背一个 JS 引擎（用户 m32088）。行为必须与 JS 一一对应，
//! 对应关系见 `hooks.rs` 里各自的注释。

/// 一个内置插件的"身份证"，只描述、不执行。
#[derive(Debug, Clone)]
pub struct BuiltinInfo {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub version: &'static str,
    /// 随发行包分发、由我们调好，用户不该关掉（界面上连开关都不画）。
    pub fixed: bool,
    /// 没写过配置时默认开还是关。
    pub enabled_by_default: bool,
    /// 它实现了哪些 hook 点（`onResolve` 这种规范名），插件页要显示。
    pub hooks: &'static [&'static str],
}

/// 全部内置插件的身份证（顺序 = 展示顺序）。
///
/// `fixed` / `enabled_by_default` 沿用原 `plugin.toml` 的 `builtin_fixed` /
/// `enabled_by_default`（用户 m29085、用户 m30554）：
/// - auto-concurrency / block-html / ua-fixer 是"替用户调好的"，关掉会被当成程序坏了；
/// - notify-on-complete 是可开可关的那一档，而且默认关 —— 本体在完成/失败时
///   已经发过一条通知，再发一条同一个文件就会弹两次（用户 m12538）。
pub const CATALOG: &[BuiltinInfo] = &[
    BuiltinInfo {
        id: "com.adl.auto-concurrency",
        name: "自动并发",
        description: "按站点给出并发上限，避免把大站挂满",
        version: "0.1.0",
        fixed: true,
        enabled_by_default: true,
        // 只声明 onPlan：JS 版为了跨 hook 传 host 才注册了 onResolve，
        // Rust 版直接从 `DownloadPlan.url` 取 host，不需要那个空转的 hook。
        hooks: &["onPlan"],
    },
    BuiltinInfo {
        id: "com.adl.block-html",
        name: "拦截 HTML 错误页",
        description: "服务器返回 HTML（登录页/错误页）时拒绝写入文件",
        version: "0.1.0",
        fixed: true,
        enabled_by_default: true,
        hooks: &["onResponse"],
    },
    BuiltinInfo {
        id: "com.adl.ua-fixer",
        name: "伪装成浏览器",
        description: "给不带 UA 的请求补一个真实浏览器 UA，否则很多站点直接拒绝",
        version: "0.1.0",
        fixed: true,
        enabled_by_default: true,
        hooks: &["onResolve"],
    },
    BuiltinInfo {
        id: "com.adl.notify-on-complete",
        name: "完成通知",
        description: "每个任务下载完成后弹一条系统通知",
        version: "0.1.0",
        fixed: false,
        enabled_by_default: false,
        hooks: &["onComplete"],
    },
    BuiltinInfo {
        id: "com.adl.media-guard",
        name: "媒体文件守卫",
        description: "下到需要合并/转码的文件（m3u8、分轨视频）却没有转换插件时，主动说清楚差哪一步",
        version: "0.1.0",
        // 常开（用户 m39073）：它只是把「下载成功」和「能看」之间的落差说出来，
        // 关掉它唯一的后果是用户对着一个打不开的文件猜半天，没有让人想关的理由。
        fixed: true,
        enabled_by_default: true,
        hooks: &["onComplete"],
    },
    BuiltinInfo {
        id: "com.adl.site-resolver",
        name: "视频站解析",
        description: "内置解析引擎：直连视频站公开接口挑画质、探 CDN，不使用第三方解析服务",
        version: "1.0.0",
        fixed: true,
        enabled_by_default: true,
        hooks: &["onAction"],
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_ids_are_unique_and_namespaced() {
        let mut seen = std::collections::HashSet::new();
        for info in CATALOG {
            assert!(
                info.id.starts_with("com.adl."),
                "内置插件 id 必须带 com.adl. 前缀：{}",
                info.id
            );
            assert!(seen.insert(info.id), "内置插件 id 重复：{}", info.id);
            assert!(!info.hooks.is_empty(), "{} 没声明任何 hook", info.id);
        }
    }

    #[test]
    fn first_three_are_fixed_and_on_by_default() {
        assert_eq!(CATALOG.len(), 6);
        for info in &CATALOG[..3] {
            assert!(info.fixed, "{} 应该是固定不可关的", info.id);
            assert!(info.enabled_by_default, "{} 应该默认开启", info.id);
        }
        // 第四个是可开可关、默认关的（用户 m12538：否则同一个文件弹两条通知）
        let notify = &CATALOG[3];
        assert!(!notify.fixed);
        assert!(!notify.enabled_by_default);
    }

    /// 媒体守卫固定常开。
    ///
    /// 一开始做成了可关（"它只是提醒，不该钉死"），用户 m39073 直接否了：
    /// 关掉它唯一的后果是拿到一个打不开的文件还找不到原因。它只有一句
    /// 话要说，没有让人想关的理由，所以并进 fixed 那一组。
    #[test]
    fn media_guard_is_fixed_and_on_by_default() {
        let g = CATALOG
            .iter()
            .find(|i| i.id == "com.adl.media-guard")
            .expect("媒体守卫必须在目录里");
        assert!(g.fixed, "媒体守卫固定常开，不给用户关");
        assert!(g.enabled_by_default);
        assert_eq!(g.hooks, &["onComplete"]);
    }

    #[test]
    fn builtin_site_resolver_is_fixed_and_on_by_default() {
        let r = CATALOG
            .iter()
            .find(|i| i.id == adl_site_resolver_id())
            .expect("内置视频站解析必须在目录里");
        assert!(r.fixed && r.enabled_by_default);
        assert_eq!(r.hooks, &["onAction"]);
    }

    fn adl_site_resolver_id() -> &'static str {
        crate::resolver::ID
    }

    /// 除了「完成通知」，其余内置插件都应该固定不可关。
    ///
    /// 这条把"哪些能关"钉在测试里：以后新增内置插件时，如果是能关的，
    /// 就必须显式改这里，而不是顺手写个 `fixed: false` 混进去。
    #[test]
    fn only_notify_on_complete_is_toggleable() {
        for info in CATALOG {
            let toggleable = !info.fixed;
            assert_eq!(
                toggleable,
                info.id == "com.adl.notify-on-complete",
                "{} 的可关闭性不符合预期",
                info.id
            );
        }
    }
}
