//! ADL 的内置插件（Rust 原生实现）。
//!
//! 原先前四个是随包分发的 QuickJS 插件（`plugins/auto-concurrency` 等），为了
//! 几行站点策略让整个发行包背一个 JS 引擎不划算，改成 Rust 直接实现
//! `adl_core::Hooks`（用户 m32088）。对外只有两样东西：
//!
//! - [`CATALOG`]：五张"身份证"，插件页拿它列表（不执行任何逻辑）；
//! - [`BuiltinHooks`]：真正干活的执行体，五个行为按固定顺序组合。
//!
//! ```no_run
//! use adl_builtin::{BuiltinHooks, CATALOG};
//! use std::sync::Arc;
//!
//! let hooks = BuiltinHooks::from_flags(true, true, true, false, true)
//!     .with_notify(Arc::new(|title: &str, body: &str| println!("{title}: {body}")));
//! let _ = CATALOG.len();
//! let _: Arc<dyn adl_core::Hooks> = Arc::new(hooks);
//! ```

mod hooks;
mod plugins;
pub mod resolver;

pub use hooks::{human_size, BuiltinHooks, NotifyFn, BROWSER_UA};
pub use plugins::{BuiltinInfo, CATALOG};

#[cfg(test)]
mod tests {
    use super::*;

    /// 四个行为全开时，它们互不干扰：并发被压、UA 被换、HTML 被拦、通知发出。
    #[test]
    fn all_behaviours_compose_in_one_pass() {
        use adl_core::{Completed, Hooks, ResponseVerdict, SegmentTable};
        use std::sync::{Arc, Mutex};

        let sink: Arc<Mutex<u32>> = Arc::new(Mutex::new(0));
        let s = sink.clone();
        let h = BuiltinHooks::all_enabled().with_notify(Arc::new(move |_, _| {
            *s.lock().unwrap() += 1;
        }));

        let cand = h.on_resolve("https://github.com/a.zip").unwrap().remove(0);
        assert_eq!(cand.user_agent.as_deref(), Some(BROWSER_UA));

        let mut plan = adl_core::DownloadPlan {
            url: "https://github.com/a.zip".to_string(),
            total: 10,
            segments: SegmentTable::single(10),
            concurrency: 32,
            user_agent: String::new(),
            referer: None,
            headers: Vec::new(),
        };
        h.on_plan(&mut plan).unwrap();
        assert_eq!(plan.concurrency, 4);
        assert_eq!(plan.user_agent, BROWSER_UA);

        assert!(matches!(
            h.on_response(0, 200, Some("text/html")).unwrap(),
            ResponseVerdict::Deny { .. }
        ));

        h.on_complete(&Completed {
            path: std::path::PathBuf::from("a.zip"),
            total: 10,
            sha256: None,
            url: String::new(),
        })
        .unwrap();
        assert_eq!(*sink.lock().unwrap(), 1);
    }
}
