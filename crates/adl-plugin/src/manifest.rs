//! 插件清单（manifest.toml，DESIGN.md §4.5）。
//!
//! 格式由用户 m02307 拍板：**TOML**（与 ADL 配置一致）。

use serde::Deserialize;
use std::collections::HashSet;
use std::fmt;

/// ADL 插件 API 版本。插件 `api_version` 不匹配 → 直接拒载（不同版本 hook 语义可能变）。
pub const API_VERSION: u32 = 1;

/// 插件清单文件在插件目录里的固定文件名。
pub const MANIFEST_FILE: &str = "plugin.toml";

/// 九个 hook 点。内部一律用 snake_case 键，manifest 里两种写法都接受。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HookPoint {
    Resolve,
    Plan,
    BeforeRequest,
    Response,
    Progress,
    Retry,
    Preempt,
    Degrade,
    Complete,
    /// 用户在界面/终端里点插件声明的按钮时触发。
    ///
    /// 它不在下载管线里，是"用户主动发起"的入口；但照样要走 `[[hooks]]`
    /// 声明，否则宿主的 `active_hooks` 里没有它，插件页会显示"没挂任何 hook"。
    Action,
    /// 用户在终端里敲插件命令时触发，同上。
    Command,
}

impl HookPoint {
    pub fn canonical(self) -> &'static str {
        match self {
            HookPoint::Resolve => "onResolve",
            HookPoint::Plan => "onPlan",
            HookPoint::BeforeRequest => "onBeforeRequest",
            HookPoint::Response => "onResponse",
            HookPoint::Progress => "onProgress",
            HookPoint::Retry => "onRetry",
            HookPoint::Preempt => "onPreempt",
            HookPoint::Degrade => "onDegrade",
            HookPoint::Complete => "onComplete",
            HookPoint::Action => "onAction",
            HookPoint::Command => "onCommand",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        let k = s
            .trim()
            .trim_start_matches("on")
            .replace(['_', '-'], "")
            .to_ascii_lowercase();
        match k.as_str() {
            "resolve" => Some(Self::Resolve),
            "plan" => Some(Self::Plan),
            "beforerequest" => Some(Self::BeforeRequest),
            "response" => Some(Self::Response),
            "progress" => Some(Self::Progress),
            "retry" => Some(Self::Retry),
            "preempt" => Some(Self::Preempt),
            "degrade" => Some(Self::Degrade),
            "complete" => Some(Self::Complete),
            "action" => Some(Self::Action),
            "command" => Some(Self::Command),
            _ => None,
        }
    }

    /// 这个 hook 是否需要 Transform 权限（能改写引擎行为，或替用户动手）。
    ///
    /// `Action` / `Command` 也算：它们由用户点击触发，但里面能干的事
    /// （执行外部程序、写文件）比下载管线里的 hook 更重，safe 模式下
    /// 按钮本来就不显示（`ui.collect` 只在 trusted 下输出 actions），
    /// 这里保持一致，否则插件页会显示"挂着 onAction"却点不动。
    pub fn needs_transform(self) -> bool {
        matches!(
            self,
            HookPoint::Resolve
                | HookPoint::Plan
                | HookPoint::BeforeRequest
                | HookPoint::Action
                | HookPoint::Command
        )
    }

    pub fn is_observe(self) -> bool {
        matches!(
            self,
            HookPoint::Progress | HookPoint::Retry | HookPoint::Preempt | HookPoint::Degrade
        )
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct HookDecl {
    pub point: String,
    #[serde(default)]
    pub priority: i64,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Permissions {
    /// 允许发起 http 请求（`adl.httpGet`，需 trusted 模式才真正放行）
    #[serde(default)]
    pub net: bool,
    /// 允许读取的目录前缀（空 = 不允许读任何文件）
    #[serde(default)]
    pub fs_read: Vec<String>,
    /// 允许写入的目录前缀
    #[serde(default)]
    pub fs_write: Vec<String>,
    /// 允许执行外部程序（M7 才真正放开）
    #[serde(default)]
    pub exec: bool,
    /// 允许发系统通知
    #[serde(default)]
    pub notify: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Limits {
    #[serde(default = "default_timeout")]
    pub timeout_ms: u64,
    /// 用户点出来的动作（`onAction` / `onCommand` / `onUiRender`）等多久。
    ///
    /// 和 `timeout_ms` 分开：`timeout_ms` 是下载管线里那些 hook 的预算
    /// （`onResolve` 慢一点就是拖慢整条连接），而动作是用户明确点了一下
    /// 等着结果的，转码一段十分钟的视频本来就要几分钟 —— 用 5 秒去卡它，
    /// 只会得到「插件动作没有返回结果」这种把人吓一跳的提示，其实它还在
    /// 好好跑着（用户 m34428 就是这么被误会的）。
    #[serde(default = "default_action_timeout")]
    pub action_timeout_ms: u64,
    #[serde(default = "default_memory")]
    pub memory_mb: usize,
}

fn default_timeout() -> u64 {
    3000
}
fn default_action_timeout() -> u64 {
    30 * 60 * 1000
}
fn default_memory() -> usize {
    32
}

/// 插件声明的 UI 扩展点（M7，the agent harness 式：插件只声明、不注入代码）。
#[derive(Debug, Clone, Default, Deserialize)]
pub struct UiDecl {
    #[serde(default)]
    pub pages: Vec<UiPage>,
    #[serde(default)]
    pub actions: Vec<UiAction>,
    #[serde(default)]
    pub settings: Vec<UiSetting>,
    #[serde(default)]
    pub commands: Vec<UiCommand>,
    #[serde(default)]
    pub theme: Option<UiTheme>,
    /// 这个插件"认识"哪些站点（用户 m46604：站点适配也交给插件）。
    #[serde(default)]
    pub sites: Vec<UiSite>,
}

/// 一个插件认识的站点：从网址认出视频页、从接口解析出可下的地址。
///
/// ## 为什么放在插件里而不是本体里
///
/// 用户 m46506：「每个插件更新都得等几天…就怕到时候还要更新浏览器插件」，
/// m46604：「解析 bilibili 下载的我觉得可以变成插件扩展（用户自己安装的），
/// 就是放到插件中心去，好的话就用，不好的话就不用」。
///
/// 站点改版是常态，而商店审核要几天。把这份知识放进插件，改版就只是发一个
/// 插件版本；不想用的人不装就是了 —— 本体里不再有任何具体站点的痕迹。
///
/// ## 字段怎么用
///
/// - `host` / `video_path`：给内容脚本认页面、从地址里抠视频号（JS 正则源码）。
/// - `api` / `referer`：插件自己拿去调接口、给 CDN 带 Referer。
/// - `bar` / `before`：按钮插进播放器控制条的哪个容器、插在哪个按钮前面
///   （用户 m36047：「adl下载视频的按钮放在视频中间的这两个按钮那边…把不要
///   放在右下挡住全屏就不行了」—— 所以 `before` 一律是画中画/全屏那一侧）。
/// - `action`：万一不止一种解析方式，指明用哪个动作（空 = `resolve-media`）。
#[derive(Debug, Clone, Deserialize)]
pub struct UiSite {
    /// 站点标识，扩展端回报时用（`mse` 这种短名，别带域名）。
    pub id: String,
    /// 主机名后缀（`example.com` 能匹配 `www.example.com`）。
    pub host: String,
    #[serde(default)]
    pub name: String,
    /// 视频号在路径里的位置（JS 正则源码，扩展 `new RegExp`）。
    #[serde(default)]
    pub video_path: String,
    /// 调接口用的源，扩展拿它取 Cookie。
    #[serde(default)]
    pub api: String,
    /// 调接口与下分轨时要带的 Referer。
    #[serde(default)]
    pub referer: String,
    #[serde(default)]
    pub bar: Vec<String>,
    #[serde(default)]
    pub before: Vec<String>,
    #[serde(default)]
    pub action: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct UiPage {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub icon: String,
    /// 非空时：trusted 模式下用本页替换内置页（tasks / add / settings）。
    #[serde(default)]
    pub replaces: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct UiAction {
    pub id: String,
    pub label: String,
    /// toolbar | task
    #[serde(default)]
    pub place: String,
    #[serde(default)]
    pub icon: String,
    /// 这些扩展名的下载**一完成就自动执行**这个动作，不用用户点按钮。
    ///
    /// 为 HLS 而生：`.m3u8` 落到本地只有几百字节的播放清单，本身不是能播的
    /// 视频；真正的内容在服务器的分片里，得拿 URL 让 ffmpeg 自己拉。用户
    /// 要的是"下完就能播"，不该让他再去任务详情页点一次「转成 MP4」
    /// （用户 m31709）。按扩展名声明是纯数据，插件依旧不注入任何代码。
    #[serde(default)]
    pub auto_ext: Vec<String>,
    /// 只对这些扩展名的任务显示这个动作（空 = 全都显示）。
    ///
    /// 和 `auto_ext` 是两个方向：`auto_ext` 说"下完自动跑"，这里说"按钮给谁看"。
    /// 之所以要分开是因为转码插件同时声明了两条动作（转 MP4 / 提取音轨），
    /// 它们对 `.exe`、`.zip` 这种任务毫无意义 —— 详情页里摆一排点不动的按钮
    /// 只会让人怀疑是不是点错了（用户 m35514）。
    #[serde(default)]
    pub ext: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct UiSetting {
    pub key: String,
    pub label: String,
    /// boolean | string | number | select
    #[serde(default = "default_setting_kind")]
    pub kind: String,
    #[serde(default)]
    pub options: Vec<String>,
    #[serde(default)]
    pub default: String,
    /// 设置项下方的人话说明 / 风险提示（可选）。
    #[serde(default)]
    pub note: String,
}

fn default_setting_kind() -> String {
    "string".to_string()
}

#[derive(Debug, Clone, Deserialize)]
pub struct UiCommand {
    pub id: String,
    pub title: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct UiTheme {
    #[serde(default)]
    pub accent: String,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            timeout_ms: default_timeout(),
            action_timeout_ms: default_action_timeout(),
            memory_mb: default_memory(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Manifest {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub version: String,
    pub api_version: u32,
    pub entry: String,
    #[serde(default = "default_kind")]
    pub kind: String,
    #[serde(default)]
    pub hooks: Vec<HookDecl>,
    #[serde(default)]
    pub permissions: Permissions,
    #[serde(default)]
    pub limits: Limits,
    #[serde(default)]
    pub ui: UiDecl,
    /// 首次加载时是否默认启用（缺省 true，保持老 manifest 行为不变）。
    ///
    /// 示例插件（`plugins/` 下那几个）都写 false：它们和本体功能重叠
    /// —— 最典型的是 `notify-on-complete` 和本体的"下载完成"通知，
    /// 两个都开就会给同一个文件发两条提醒（用户 m12538 报的就是这个）。
    #[serde(default = "default_true")]
    pub enabled_by_default: bool,
    /// 是不是"软件自带的功能"（用户 m29085：「现在的内置插件只有终端嘛，
    /// 我想我们这里有的已安装插件可以变成内置插件」）。
    ///
    /// 判据不是"名字带 com.adl. 前缀"，而是**这个功能是不是我们写进发行包、
    /// 跟着 exe 一起分发的**。`ua-fixer` / `block-html` / `auto-concurrency` /
    /// `notify-on-complete` 都是我们自己的代码、随安装包放在 `plugins/` 下，
    /// 所以标 true；用户从插件市场或压缩包装进来的自然没有这个字段（false）。
    ///
    /// 内置插件在插件页里只读、没有启停开关：关掉 ua-fixer 只会让人以为
    /// 程序坏了，而它本来就是我们替用户调好的默认行为。
    ///
    /// **内置分两档**（用户 m30554：「我们内部插件是有分类的，就是固定不可改的
    /// （比如终端），还有就是可开可关的内置插件比如下载好发系统通知」）：
    /// 这一位为 true 表示"固定不可改"，连同开关一起在界面上藏掉；
    /// 为 false（默认）表示"出厂自带但用户能自己关"，仍然给开关、只是不给卸载。
    #[serde(default)]
    pub builtin: bool,
    /// 内置插件里是不是"固定不可改"的那一档。
    ///
    /// 只有 `builtin = true` 时才有意义。终端这种必须常驻的、以及
    /// ua-fixer / auto-concurrency / block-html 这种我们已经替用户调好的默认
    /// 行为，写 true —— 界面上连开关都不画，杜绝"关掉之后以为程序坏了"。
    /// `notify-on-complete` 这种"可能有用户就想要"的写 false（或不写），
    /// 给开关但不给卸载。
    #[serde(default)]
    pub builtin_fixed: bool,
    /// 这个插件支持哪些平台；空 = 全都支持。
    ///
    /// 用户 m51768：「我们的那些插件怎么说？是不是也要分类和修改一下？」——
    /// 起因是媒体转换插件带着 `ffmpeg.exe` + 一堆 Windows DLL，在 Mac 上
    /// 根本起不来。**这不是 bug，是插件本身只做了 Windows 一份**，界面该
    /// 如实说出来，而不是让用户在 Mac 上点了按钮干等。
    ///
    /// 取值是 `rustc` 那一套平台名，写短的也行（见 `platform_ok()`）：
    /// `windows` / `macos` / `linux`，或全名 `x86_64-pc-windows-msvc` 等。
    ///
    /// ```toml
    /// platforms = ["windows"]        # 只支持 Windows（带 .exe 的插件）
    /// platforms = ["windows", "macos"]
    /// # 不写 = 所有平台
    /// ```
    ///
    /// 为什么不做成"按文件自动推断"：插件里带什么二进制只有作者知道，
    /// 猜出来的结论一旦错了，比不写还糟糕。
    #[serde(default)]
    pub platforms: Vec<String>,
}

fn default_true() -> bool {
    true
}

fn default_kind() -> String {
    "quickjs".to_string()
}

/// 本机的平台名，取值与 `platforms` 字段同一套词表。
pub fn current_platform() -> &'static str {
    if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else {
        "unknown"
    }
}

/// 一条 `platforms` 声明能不能覆盖 `want`（都已是小写）。
///
/// 短名走包含判断：写 `macos` 时，`aarch64-apple-darwin` 也算命中 ——
/// 作者记不住 rustc 三元组，而插件里的 `bin/ffmpeg` 通常与指令集无关
/// （真有架构差异时该写全名，并在 README 里说清）。
fn platform_name_matches(decl: &str, want: &str) -> bool {
    let d = decl.trim().to_ascii_lowercase();
    if d.is_empty() {
        return false;
    }
    match d.as_str() {
        "windows" | "win" => want.contains("windows"),
        "macos" | "mac" | "darwin" | "osx" => want.contains("macos") || want.contains("darwin"),
        "linux" => want.contains("linux"),
        _ => {
            // 写了全名就逐字比；另外允许"架构不同但三元组尾巴相同"（作者写
            // `x86_64-apple-darwin` 时，M 芯片的 `aarch64-apple-darwin` 也算）。
            want == d
                || (d.contains('-') && {
                    let tail: Vec<&str> = d.splitn(2, '-').collect();
                    tail.len() == 2 && want.ends_with(&format!("-{}", tail[1]))
                })
        }
    }
}

/// 同 [`platform_name_matches`]，给别的 crate 用（插件市场要判断索引里的
/// 条目能不能装在本机）。`want` 由调用方给，通常是 [`current_platform`]。
pub fn platform_matches(decl: &str, want: &str) -> bool {
    platform_name_matches(decl, &want.trim().to_ascii_lowercase())
}

/// 插件「信息分级」——用户 m29085：「插件的信息分级你也可以做」。
///
/// 只看 **manifest 声明**，不看插件自己写的好话（`description` 想怎么写都行）。
/// 分三档，判据是"这个插件能碰到什么"：
///
/// | 档位 | 判据 | 等于交出了什么 |
/// |---|---|---|
/// | 低 | 只有 notify / 观察类 hook | 什么也没给，最多弹个通知 |
/// | 中 | 能联网，或能读写指定目录，或能改写请求/响应 | 你的数据流 |
/// | 高 | 能执行外部程序，或读写 `*` 任意路径 | 这台机器 |
///
/// 为什么"能改写请求"算中而不是低：Transform 类 hook 能把 URL 换掉、
/// 把 Cookie 塞进去，等于能替你去访问任何站点（用户 m09142 那一版
/// 就是靠这个把 safe 模式做成默认值的）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Risk {
    Low,
    Medium,
    High,
}

impl Risk {
    /// 给 UI 用的稳定字符串（写进 `collect()` 的 JSON）。
    pub fn as_str(self) -> &'static str {
        match self {
            Risk::Low => "low",
            Risk::Medium => "medium",
            Risk::High => "high",
        }
    }

    /// 给人看的中文档名。
    pub fn label(self) -> &'static str {
        match self {
            Risk::Low => "低风险",
            Risk::Medium => "中风险",
            Risk::High => "高风险",
        }
    }

    /// 一句话说明"这一档意味着什么"，鼠标悬停时显示。
    pub fn explain(self) -> &'static str {
        match self {
            Risk::Low => "只发通知、只看下载过程，不碰文件也不联网。",
            Risk::Medium => "能联网，或能读写它声明过的目录，或能改写下载请求。",
            Risk::High => "能执行外部程序，或能读写任意路径 —— 等于交出了这台机器。",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ManifestError(pub String);

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for ManifestError {}

impl Manifest {
    pub fn load(path: &std::path::Path) -> Result<Self, ManifestError> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| ManifestError(format!("读不到 {}: {e}", path.display())))?;
        Self::parse(&text)
    }

    pub fn parse(text: &str) -> Result<Self, ManifestError> {
        let m: Manifest =
            toml::from_str(text).map_err(|e| ManifestError(format!("manifest 解析失败: {e}")))?;
        m.validate()?;
        Ok(m)
    }

    fn validate(&self) -> Result<(), ManifestError> {
        if self.id.trim().is_empty() {
            return Err(ManifestError("manifest.id 不能为空".into()));
        }
        if self.api_version != API_VERSION {
            return Err(ManifestError(format!(
                "api_version={} 与本机 ADL 支持的 {} 不匹配，拒绝加载",
                self.api_version, API_VERSION
            )));
        }
        if self.kind != "quickjs" {
            return Err(ManifestError(format!(
                "kind={} 暂不支持（M3 只支持 quickjs）",
                self.kind
            )));
        }
        if self.entry.trim().is_empty() {
            return Err(ManifestError("manifest.entry 不能为空".into()));
        }
        Ok(())
    }

    /// 这个插件在当前平台上能不能用。
    ///
    /// 没声明 `platforms` 一律算能用 —— 绝大多数纯 JS 插件确实跨平台，
    /// 逼作者逐个列全只会让人干脆不写。声明了就只认列出来的那几个。
    ///
    /// 匹配是宽松的：写 `macos` 能匹配 `aarch64-apple-darwin`（我们的
    /// 编译目标），写全名也能匹配。这样作者不用记 rustc 的三元组。
    pub fn platform_ok(&self) -> bool {
        self.platform_on(current_platform())
    }

    /// 给定平台名（`windows` / `macos` / `linux` 或完整 target 三元组），
    /// 判断这个插件是否支持它。拆出来是为了让 CI 和测试能问"这个包在
    /// Mac 上行不行"，不必真跑在 Mac 上。
    pub fn platform_on(&self, plat: &str) -> bool {
        if self.platforms.is_empty() {
            return true;
        }
        let want = plat.to_ascii_lowercase();
        self.platforms
            .iter()
            .any(|p| platform_name_matches(p, &want))
    }

    /// 解析出的 hook 订阅（point, priority），跳过无法识别的点。
    pub fn hook_subscriptions(&self) -> Vec<(HookPoint, i64)> {
        let mut v = Vec::new();
        for h in &self.hooks {
            match HookPoint::parse(&h.point) {
                Some(p) => v.push((p, h.priority)),
                None => eprintln!(
                    "[plugin:{}] 未知 hook 点 '{}'，已忽略",
                    self.id, h.point
                ),
            }
        }
        v
    }

    /// 有效订阅集合：按运行模式过滤掉需要 Transform 的 hook（safe 模式只放 Observe+Guard）。
    pub fn active_hooks(&self, trusted: bool) -> HashSet<HookPoint> {
        self.hook_subscriptions()
            .into_iter()
            .filter(|(p, _)| trusted || !p.needs_transform())
            .map(|(p, _)| p)
            .collect()
    }

    /// 按 manifest 声明算风险等级（见 [`Risk`]）。
    ///
    /// 只用声明、不看运行模式：用户在插件页要先看到"它**想**要什么"，
    /// 才知道要不要开信任模式。safe 模式下 hook 被挡住这件事由
    /// 「生效几个 hook」那一行单独表达。
    pub fn risk(&self) -> Risk {
        let p = &self.permissions;
        // 高：能跑程序 / 能读写任意路径。这两样等价于"能在这台机器上做任何事"，
        // 路径白名单再多也没意义（`*` 就是明写"随便"）。
        let any_path = |v: &Vec<String>| v.iter().any(|s| s.trim() == "*");
        if p.exec || any_path(&p.fs_read) || any_path(&p.fs_write) {
            return Risk::High;
        }
        // 中：联网、读写具体目录、或能改写请求/响应。
        let transforms = self
            .hook_subscriptions()
            .into_iter()
            .any(|(hp, _)| hp.needs_transform());
        if p.net || !p.fs_read.is_empty() || !p.fs_write.is_empty() || transforms {
            return Risk::Medium;
        }
        Risk::Low
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
id = "com.adl.test"
name = "Test"
version = "1.0.0"
api_version = 1
entry = "main.js"
kind = "quickjs"

[[hooks]]
point = "onBeforeRequest"
priority = 50

[[hooks]]
point = "onComplete"
priority = 10

[permissions]
notify = true
fs_read = ["E:/dl"]
"#;

    #[test]
    fn parses_sample() {
        let m = Manifest::parse(SAMPLE).unwrap();
        assert_eq!(m.id, "com.adl.test");
        assert_eq!(m.hook_subscriptions().len(), 2);
        assert!(m.permissions.notify);
        assert_eq!(m.permissions.fs_read, vec!["E:/dl".to_string()]);
        assert_eq!(m.limits.timeout_ms, 3000);
    }

    #[test]
    fn rejects_wrong_api_version() {
        let bad = SAMPLE.replace("api_version = 1", "api_version = 99");
        assert!(Manifest::parse(&bad).is_err());
    }

    /// 没写 `platforms` 的老插件必须继续在所有平台上可用 —— 加这个字段
    /// 不能把已经装好的插件变成"不支持当前系统"。
    #[test]
    fn missing_platforms_means_everywhere() {
        let m = Manifest::parse(SAMPLE).unwrap();
        assert!(m.platforms.is_empty());
        for p in ["windows", "macos", "linux"] {
            assert!(m.platform_on(p), "没声明 platforms 时 {p} 也该能用");
        }
    }

    #[test]
    fn platforms_limits_to_declared() {
        // 🔴 必须插在第一个表头**之前**。写成 `SAMPLE + "\nplatforms = [...]"`
        // 会落到 `[permissions]` 表里去（TOML 的键归属看位置不看缩进），
        // 顶层永远读不到 —— 这个坑 `enabled_by_default` 已经踩过一次。
        let with = SAMPLE.replace(
            "kind = \"quickjs\"",
            "kind = \"quickjs\"\nplatforms = [\"windows\"]",
        );
        let m = Manifest::parse(&with).unwrap();
        assert_eq!(m.platforms, vec!["windows".to_string()]);
        assert!(m.platform_on("windows"));
        assert!(!m.platform_on("macos"));
        assert!(!m.platform_on("linux"));
    }

    /// 短名与三元组互相认：作者写 `macos` 要能覆盖 `aarch64-apple-darwin`，
    /// 写全名时 M 芯片与 Intel 都算命中（插件里的二进制通常与指令集无关）。
    #[test]
    fn platform_names_match_target_triples() {
        assert!(platform_name_matches("macos", "aarch64-apple-darwin"));
        assert!(platform_name_matches("macos", "macos"));
        assert!(platform_name_matches("windows", "x86_64-pc-windows-msvc"));
        assert!(platform_name_matches("linux", "x86_64-unknown-linux-gnu"));
        assert!(platform_name_matches(
            "x86_64-apple-darwin",
            "aarch64-apple-darwin"
        ));
        assert!(!platform_name_matches("windows", "aarch64-apple-darwin"));
        assert!(!platform_name_matches("", "macos"));
    }

    #[test]
    fn hook_point_parsing_is_lenient() {
        assert_eq!(HookPoint::parse("onBeforeRequest"), Some(HookPoint::BeforeRequest));
        assert_eq!(HookPoint::parse("on_before_request"), Some(HookPoint::BeforeRequest));
        assert_eq!(HookPoint::parse("BeforeRequest"), Some(HookPoint::BeforeRequest));
        assert_eq!(HookPoint::parse("onComplete"), Some(HookPoint::Complete));
        assert_eq!(HookPoint::parse("nope"), None);
    }

    #[test]
    fn safe_mode_filters_transform_hooks() {
        let m = Manifest::parse(SAMPLE).unwrap();
        let safe = m.active_hooks(false);
        assert!(!safe.contains(&HookPoint::BeforeRequest));
        assert!(safe.contains(&HookPoint::Complete));
        let trusted = m.active_hooks(true);
        assert!(trusted.contains(&HookPoint::BeforeRequest));
    }

    #[test]
    fn risk_low_for_notify_only() {
        let text = SAMPLE.replace("fs_read = [\"E:/dl\"]", "").replace(
            "point = \"onBeforeRequest\"",
            "point = \"onComplete\"",
        );
        let m = Manifest::parse(&text).unwrap();
        assert_eq!(m.risk(), Risk::Low);
    }

    #[test]
    fn risk_medium_for_dir_access_or_net_or_transform() {
        // SAMPLE 里既有 onBeforeRequest（Transform）又有 fs_read 白名单 → 中
        let m = Manifest::parse(SAMPLE).unwrap();
        assert_eq!(m.risk(), Risk::Medium);
    }

    #[test]
    fn risk_high_for_exec_or_any_path() {
        let exec = SAMPLE.replace("[permissions]", "[permissions]\nexec = true");
        assert_eq!(Manifest::parse(&exec).unwrap().risk(), Risk::High);
        let star = SAMPLE.replace("fs_read = [\"E:/dl\"]", "fs_read = [\"*\"]");
        assert_eq!(Manifest::parse(&star).unwrap().risk(), Risk::High);
    }

    #[test]
    fn risk_labels_are_stable() {
        // UI 侧按字符串判等，改名等于改协议。
        assert_eq!(Risk::Low.as_str(), "low");
        assert_eq!(Risk::Medium.as_str(), "medium");
        assert_eq!(Risk::High.as_str(), "high");
    }
}
