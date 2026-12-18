//! 软件自动更新：走 GitHub Releases。
//!
//! 用户 m18583：「软件自动更新的话就接入我们的github自动更新吧」。
//! 仓库是 `https://github.com/KralisXC/ADL`，所以清单直接用
//! GitHub 的 `releases/latest` 接口，不需要自己维护一份版本文件。
//!
//! 三条设计取舍：
//! 1. **只认 asset 里的 `.exe`**。没有 CI 的时候一个 release 可能只挂了
//!    源码包，这时候自动换二进制是不可能成功的 —— 退化成"打开下载页"，
//!    比下载一个 zip 然后不知道怎么装要好。
//! 2. **换文件用"先改名再写回"**。Windows 不允许删除正在运行的 exe，
//!    但**允许改名**（`MoveFileEx` 语义）：把当前 exe 改成 `.old`，把新的
//!    拷到原路径，再拉起新进程、自己退出。万一拷贝失败就把 `.old` 改回来，
//!    不能把用户搞成"双击没反应"。
//! 3. 检查更新只读 release 的元数据，不读正文以外的任何东西；正式下载和
//!    替换动作全部由用户点按钮触发，不做静默更新。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;

/// 最新 release 的元数据接口。
///
/// 必须是 `api.github.com`，**不能**用 `github.com/<repo>/releases/latest`：
/// 后者是给人看的网页端点，会 302 到带标签的 HTML 页，而我们发的是普通
/// HTTP 请求（不是浏览器），GitHub 直接回 **406 Not Acceptable**。用户
/// m19629 报的"获取的是返回 http 406"就是这个原因。
pub const DEFAULT_RELEASES_API: &str = "https://api.github.com/repos/KralisXC/ADL/releases/latest";

/// 当前版本（编进二进制的 crate 版本）。
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Deserialize)]
struct RawRelease {
    #[serde(default)]
    tag_name: String,
    /// 发布标题。**可以是 `null`** —— 发 release 时标题留空就是这个值。
    #[serde(default)]
    name: Option<String>,
    /// 🔴 这个字段必须是 `Option<String>`，不能是 `String`。
    ///
    /// `#[serde(default)]` 只在键**缺失**时兜底；GitHub 对"没写正文的 release"
    /// 发的是 `"body": null`，那仍然要反序列化成 `String` → 整条解析报
    /// `invalid type: null, expected a string at line 222 column 14`（用户
    /// m53827 在 mac 上检查更新撞到的就是这个，v0.3.8 恰好没写正文）。
    /// 同理，凡是 GitHub 可能给 null 的字段（`name`、`html_url` 理论上也可能）
    /// 都别用裸 `String`。
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    html_url: Option<String>,
    #[serde(default)]
    assets: Vec<RawAsset>,
}

#[derive(Deserialize)]
struct RawAsset {
    #[serde(default)]
    name: String,
    #[serde(default)]
    browser_download_url: String,
    #[serde(default)]
    size: u64,
    /// GitHub 给的官方摘要，形如 `sha256:3a0f…`。
    ///
    /// 这是**走镜像时的信任锚**：清单来自 `api.github.com`（可信），字节来自
    /// 第三方代理（不可信），只有对得上这串哈希才敢替换程序。
    #[serde(default)]
    digest: Option<String>,
}

/// 一个已解析的 release。
#[derive(Clone, Debug)]
pub struct ReleaseInfo {
    /// 去掉前缀 `v` 的版本号，例如 `0.2.0`。
    pub version: String,
    pub title: String,
    pub notes: String,
    /// 发布页地址（没有可直接替换的 exe 时用它兜底）。
    pub page: String,
    /// `(文件名, 下载地址, 字节数)`。只有 Windows 的 `.exe` 才会被识别成可用。
    ///
    /// 这是**旧路线**（直接换 `adl-gui.exe`）用的，只有在 release 没挂安装包
    /// 时才会用到 —— 见 `setup`。
    ///
    /// macOS 上这条路整段不走（见 `asset()`），字段还会被解析出来但不读。
    #[cfg_attr(not(windows), allow(dead_code))]
    pub exe: Option<(String, String, u64)>,
    /// 上面那个 exe 的官方 sha256（小写十六进制）。GitHub 从 2024 年起在
    /// assets 里给 `digest`，但老 release 可能没有 —— 那时只能直连、
    /// 不准走镜像。
    #[cfg_attr(not(windows), allow(dead_code))]
    pub exe_sha256: Option<String>,
    /// `(文件名, 下载地址, 字节数)`：Inno Setup 打出来的安装包
    /// （`ADL-Setup-x.y.z.exe`）。
    ///
    /// 用户 m44168：「到时候我们也是这种，直接使用这个iss的exe安装包更新吧」
    /// —— 有这个就优先用它：安装包知道该放哪儿、该写哪些注册表、该建
    /// `plugins\` 空目录，比我们自己"改个名再拷过去"完整得多。
    pub setup: Option<(String, String, u64)>,
    /// 安装包的官方 sha256，语义同 `exe_sha256`。
    #[cfg_attr(not(windows), allow(dead_code))]
    pub setup_sha256: Option<String>,
    /// `(文件名, 下载地址, 字节数)`：macOS 的整包 zip
    /// （`ADL-x.y.z-macos-arm64.zip`，解开就是 `ADL.app`）。
    ///
    /// Mac 上没有"换个 exe"这回事 —— 一个应用就是一个 `.app` 目录，更新等于
    /// 整包替换，所以这条和 Windows 那两条是平行的第三种资产。
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub macos: Option<(String, String, u64)>,
    /// 整包 zip 的官方 sha256，语义同上。
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub macos_sha256: Option<String>,
}

impl ReleaseInfo {
    /// 这次更新到底该下哪个文件。
    ///
    /// 顺序：安装包 → `adl-gui.exe`。返回 `(文件名, 地址, 字节数, sha256)`；
    /// 两个都没有就是 `None`（调用方退化成"打开发布页"）。
    pub fn asset(&self) -> Option<(&str, &str, u64, Option<&str>)> {
        // macOS：更新单位是整个 `.app`，所以取那个 zip。
        //
        // 用户 m52858：「mac 的自动更新记得做好」。做法和 Windows 完全不同：
        //   · Windows 是"关掉自己 → 跑安装器 → 安装器把新文件放回去"；
        //   · Mac 上要"解包 → 把旧 .app 挪走 → 新 .app 放到位 → 重新拉起"。
        //     正在运行的进程占着 bundle 里的可执行文件，但 macOS 允许把
        //     **目录**改名（进程按 inode 记账），所以和 Windows 那套"改名再拷"
        //     形似；区别在于是整棵树一起搬，`info_macos_install_script()` 里写。
        #[cfg(target_os = "macos")]
        {
            return self
                .macos
                .as_ref()
                .map(|(n, u, s)| (n.as_str(), u.as_str(), *s, self.macos_sha256.as_deref()));
        }
        // 非 Windows 也非 mac 的平台（Linux）没有自动更新这条路：
        // 各家发行版的装法都不一样，硬塞一套只会把用户的安装搞坏。
        // 返回 None，调用方退化成「打开发布页」。
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            return None;
        }
        #[cfg(windows)]
        {
            if let Some((n, u, s)) = &self.setup {
                return Some((n.as_str(), u.as_str(), *s, self.setup_sha256.as_deref()));
            }
            self.exe
                .as_ref()
                .map(|(n, u, s)| (n.as_str(), u.as_str(), *s, self.exe_sha256.as_deref()))
        }
    }

    /// 这个更新是不是一个安装包（而不是裸 exe）。
    pub fn is_setup(&self) -> bool {
        self.setup.is_some()
    }

    /// 这个更新在 Mac 上是不是"整包替换"。
    pub fn is_app_bundle(&self) -> bool {
        self.macos.is_some()
    }
}

/// 解析 GitHub 的 release JSON。
///
/// 注意 GitHub 的 `releases/latest` 走的是 302 跳转，reqwest 默认跟随，
/// 这里拿到的已经是最终 JSON。
pub fn parse_release(text: &str) -> Result<ReleaseInfo, String> {
    let raw: RawRelease =
        serde_json::from_str(text).map_err(|e| format!("发布信息不是合法 JSON: {e}"))?;
    let version = raw.tag_name.trim_start_matches('v').trim().to_string();
    if version.is_empty() {
        return Err("发布信息里没有 tag_name".to_string());
    }
    // 挑安装包，再挑裸 exe。
    //
    // 🔴 优先精确匹配 `adl-gui.exe`：release 里还会挂 `ADL-Setup-x.y.z.exe`
    // （安装包），两个都以 `.exe` 结尾，只按后缀找的话拿到哪个取决于 GitHub
    // 返回 asset 的顺序 —— 万一把安装包当成新版本，用户点"立即更新"后原地
    // 替换出来的 exe 会是个安装器，程序再也起不来。
    let name_is = |a: &&RawAsset, want: &str| a.name.eq_ignore_ascii_case(want);
    // 安装包：名字里带 `setup` 且以 `.exe` 结尾（`ADL-Setup-0.3.1.exe`）。
    // 大小写都认，用户自己改名成别的也无所谓 —— 只要不是 `adl-gui.exe`。
    let is_setup = |a: &&RawAsset| {
        let n = a.name.to_ascii_lowercase();
        n.ends_with(".exe") && n.contains("setup")
    };
    let picked_setup = raw.assets.iter().find(is_setup);
    let picked = raw
        .assets
        .iter()
        .find(|a| name_is(a, "adl-gui.exe"))
        .or_else(|| {
            raw.assets.iter().find(|a| {
                let n = a.name.to_ascii_lowercase();
                n.ends_with(".exe") && !n.contains("setup")
            })
        });
    // `digest` 形如 `sha256:3a0fb5…`；不是 sha256 的一律当没有（GitHub 以后
    // 可能加别的算法，那时我们宁可不走镜像）。
    let sha_of = |a: Option<&RawAsset>| {
        a.and_then(|a| {
            a.digest
                .as_deref()
                .and_then(|d| d.strip_prefix("sha256:"))
                .map(|h| h.trim().to_ascii_lowercase())
                .filter(|h| h.len() == 64 && h.chars().all(|c| c.is_ascii_hexdigit()))
        })
    };
    let exe = picked.map(|a| (a.name.clone(), a.browser_download_url.clone(), a.size));
    let exe_sha256 = sha_of(picked);
    let setup = picked_setup.map(|a| (a.name.clone(), a.browser_download_url.clone(), a.size));
    let setup_sha256 = sha_of(picked_setup);

    // macOS 的整包 zip：`ADL-0.3.6-macos-arm64.zip`。
    //
    // 只认名字里同时有 `macos` 和 `.zip` 的；release 里同时挂 x86_64 与 arm64
    // 两个包时优先 arm64（用户要的是 M 芯片原生，Intel 那台跑 Rosetta 也能开
    // arm64 之外的那个，但反过来不行）。脚本产出的名字是
    // `ADL-<版本>-macos-<arch>.zip`（见 scripts/build-macos.sh）。
    let is_macos_zip = |a: &&RawAsset| {
        let n = a.name.to_ascii_lowercase();
        n.ends_with(".zip") && n.contains("macos")
    };
    let picked_macos = raw
        .assets
        .iter()
        .filter(is_macos_zip)
        .find(|a| a.name.to_ascii_lowercase().contains("arm64"))
        .or_else(|| raw.assets.iter().find(is_macos_zip));
    let macos = picked_macos.map(|a| (a.name.clone(), a.browser_download_url.clone(), a.size));
    let macos_sha256 = sha_of(picked_macos);

    Ok(ReleaseInfo {
        version,
        title: match raw.name {
            Some(n) if !n.trim().is_empty() => n,
            _ => raw.tag_name.clone(),
        },
        notes: raw.body.unwrap_or_default(),
        // 发布页地址也可能是 null（draft 转换、API 变更都可能），只当提示用，
        // 缺了就让「打开发布页」按钮自己判断空串。
        page: raw.html_url.unwrap_or_default(),
        exe,
        exe_sha256,
        setup,
        setup_sha256,
        macos,
        macos_sha256,
    })
}

/// 比较两个版本号，`latest` 是否比 `current` 新。
///
/// 只按点分段做数值比较，忽略非数字后缀（`0.2.0-beta.1` 的 `beta` 段按 0 处理）。
/// 这不是完整的 semver —— 我们自己发版只用 `x.y.z`，够用且不会误判。
pub fn is_newer(current: &str, latest: &str) -> bool {
    fn parts(s: &str) -> Vec<u64> {
        // 先砍掉预发布/构建元数据：`0.2.0-beta.1` 只取 `0.2.0`。
        // 不砍的话 `beta.1` 的 `1` 会被当成第四段版本号，把预发布版
        // 判成比正式版还新。
        let core = s
            .trim()
            .trim_start_matches('v')
            .split(['-', '+'])
            .next()
            .unwrap_or("");
        core.split('.')
            .map(|p| {
                p.chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect::<String>()
                    .parse::<u64>()
                    .unwrap_or(0)
            })
            .collect()
    }
    let (a, b) = (parts(current), parts(latest));
    let n = a.len().max(b.len());
    for i in 0..n {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        if x != y {
            return y > x;
        }
    }
    false
}

/// 拉最新 release。`client` 由调用方按设置的 UA/代理建好。
pub async fn fetch_latest(client: &reqwest::Client, url: &str) -> Result<ReleaseInfo, String> {
    let resp = client
        .get(url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| format!("连不上 GitHub: {e}"))?;
    let code = resp.status().as_u16();
    match code {
        // `/releases/latest` 在仓库一个 release 都没有时就是 404（不是空数组）。
        404 => return Err("这个仓库还没有发布任何 release".to_string()),
        // 走成网页端点了（见 `DEFAULT_RELEASES_API` 的注释）。这是配置写错，
        // 不是网络问题，所以给一句能直接改的话。
        406 => {
            return Err(
                "GitHub 拒绝了这次请求（406）。请把发布接口改成 \
                 https://api.github.com/repos/KralisXC/ADL/releases/latest"
                    .to_string(),
            )
        }
        // 未认证的 GitHub API 每小时 60 次；连着点会撞上。
        403 | 429 => {
            return Err("GitHub 接口调用太频繁了，过一会儿再试".to_string());
        }
        _ => {}
    }
    if !resp.status().is_success() {
        return Err(format!("GitHub 返回 HTTP {code}"));
    }
    let text = resp.text().await.map_err(|e| format!("读取发布信息失败: {e}"))?;
    // 用 `/releases`（复数）当接口时，没有 release 会返回 `[]`，解析出来
    // 是"没有 tag_name"。和 404 归成同一句话，别让用户看到技术细节。
    parse_release(&text).map_err(|e| {
        if e.contains("tag_name") {
            "这个仓库还没有发布任何 release".to_string()
        } else {
            e
        }
    })
}

/// 更新文件放哪儿：`app_data/update/`。
fn update_dir() -> PathBuf {
    adl_app::config::app_data_dir().join("update")
}

/// GitHub 的加速镜像前缀，按实测速度排序（2026-11 本机测：gh-proxy.com
/// 约 5 MB/s，直连 180 秒都下不完一个 11 MB 的 exe）。
///
/// 这是**内置默认值**：用户在设置里填了 `mirror_prefixes` 就整份替换掉，
/// 没填才用这一套（用户 m41579：「换源就是更改下载的加速那些的」）。
///
/// 🔴 **只有拿到 GitHub 官方 digest 才允许走镜像**（见 `download_exe`）。
/// 镜像站在中间，能改字节也能换成自己的程序；`api.github.com` 给的
/// `sha256:` 摘要不在镜像的信任链里，两者一对就知道有没有被换。
pub const MIRRORS: &[&str] = &[
    "https://gh-proxy.com/",
    "https://ghfast.top/",
    "https://ghproxy.net/",
];

/// 把一个 github.com 下载地址套到镜像前缀上。
///
/// 只处理 `https://github.com/...` 这种形态 —— 别的域名原样返回，免得
/// 把不相干的请求也塞给镜像。
pub(crate) fn mirror_url(prefix: &str, url: &str) -> Option<String> {
    if url.starts_with("https://github.com/") {
        Some(format!("{prefix}{url}"))
    } else {
        None
    }
}

/// 挨个探一下这些候选地址，按"能连上 + 响应快"排序。
///
/// 为什么需要这一步：镜像的可用性是**每天在变**的。实测同一天同一份 29 MB
/// 的包，`ghfast.top` 0.41 MB/s、`gh-proxy.com` 0.08 MB/s、`ghproxy.net`
/// 0.03 MB/s 甚至直接 502。而候选顺序是写死的，于是"排在第一个的镜像恰好
/// 最慢"就成了常态 —— 用户看到的就是"换了源还是慢"（m42685）。
///
/// 探测只发 `Range: bytes=0-1023`，一个包 1 KB，代价可以忽略；拿不到响应的
/// 直接剔除，剩下的按耗时升序。全都不通时原样返回，让真正的下载去试错。
pub(crate) async fn rank_by_latency(
    client: &reqwest::Client,
    urls: Vec<(String, &'static str)>,
) -> Vec<(String, &'static str)> {
    if urls.len() < 2 {
        return urls;
    }
    // 🔴 探测必须并发。串行的话三个镜像各等一个超时，最坏 18 秒就白扔了 ——
    // 比"选错源"还伤（实测装个插件从 58 秒变成 104 秒）。
    //
    // 🔴 量的是**吞吐**不是首字节延迟。镜像常见的情况是响应头秒回、正文龟速
    // （实测 gh-proxy.com 首字节 1.9s 但只有 0.08 MB/s），只比响应头会把它
    // 排到前面。所以真读 256 KB 再按 MB/s 排。
    const PROBE_BYTES: u64 = 256 * 1024;
    let mut handles = Vec::with_capacity(urls.len());
    for (u, via) in urls.iter() {
        let c = client.clone();
        let u2 = u.clone();
        // 先把 `&'static str` 拷成值再 move 进任务：直接捕获 `via` 会把
        // `urls` 的借用一起带进 `'static` 的 future 里，编译不过。
        let via2: &'static str = *via;
        handles.push(tokio::spawn(async move {
            let t0 = std::time::Instant::now();
            let mut got: u64 = 0;
            let ok = match c
                .get(&u2)
                .header(reqwest::header::RANGE, format!("bytes=0-{}", PROBE_BYTES - 1))
                .timeout(std::time::Duration::from_secs(6))
                .send()
                .await
            {
                Ok(mut r) if r.status().is_success() => {
                    while got < PROBE_BYTES {
                        match r.chunk().await {
                            Ok(Some(c)) => got += c.len() as u64,
                            _ => break,
                        }
                    }
                    got > 0
                }
                _ => false,
            };
            let ms = t0.elapsed().as_millis().max(1);
            // 排序键：越慢越大。用"每 MB 需要多少毫秒"，读得少也算慢。
            let score = ms.saturating_mul(PROBE_BYTES as u128) / (got.max(1) as u128);
            (ok, score, u2, via2)
        }));
    }
    let mut timed: Vec<(u128, String, &'static str)> = Vec::new();
    for h in handles {
        if let Ok((true, score, u, via)) = h.await {
            timed.push((score, u, via));
        }
    }
    if timed.is_empty() {
        return urls;
    }
    timed.sort_by_key(|(score, _, _)| *score);
    timed.into_iter().map(|(_, u, v)| (u, v)).collect()
}

/// 下载新版 exe 过程中发回 UI 的消息。
///
/// 用户 m30744：「还有更新软件的下载进度和验证那些的」—— 原来这个下载只有
/// "正在下载…"一个死文案，11 MB 走镜像也要十几秒，用户不知道它是卡住了还是
/// 在动。所以拆成"下多少 / 在算哈希 / 结束"三条。
pub enum DlMsg {
    /// 已收到 `got` 字节，总共 `total`（0 = 服务器没给长度，画不出百分比）。
    Progress { got: u64, total: u64 },
    /// 字节收齐了，正在算 sha256 比对 GitHub 给的摘要。
    Verifying,
    /// 结束（Ok = 落盘路径）。
    Done(Result<PathBuf, String>),
}

/// 用**下载引擎**（多连接分片）把一个文件下到指定位置。
///
/// 为什么不用 `fetch_one` 那种单连接流式收：用户 m42685 报「镜像源没加速」，
/// 实测同一个 `ghfast.top` 镜像上，单连接只有 0.02 MB/s，而 16 条连接能到
/// 2.16 MB/s（近似线性）—— 限速是按**每条连接**算的，单连接再换镜像也没用。
/// 既然本体已经有分片引擎（自适应并发、断点续传、失败重排），这里就该复用它，
/// 而不是再写一条"把 response 抄进文件"的小路。
///
/// 复用引擎顺带解决三件事：
/// 1. **断点续传**：下到一半断网，重试时会接着下，不用从 0 开始；
/// 2. **sha256 顺带算好**（`DownloadResult.sha256`），调用方不用再读一遍文件；
/// 3. **大小校验**：引擎自己会核对 `total` 与落盘字节数。
///
/// `dir` 与 `name` 决定落盘位置；同名文件已存在时引擎会改名成 `name (1).ext`，
/// 所以调用方要么先删旧的，要么用 `restart` 语义（这里传 `restart: true`：
/// 临时目录里的半成品可以覆盖，不需要保留）。
pub(crate) async fn fetch_with_engine(
    gui: &Arc<Gui>,
    url: &str,
    dir: &Path,
    name: &str,
    on: Arc<std::sync::Mutex<dyn FnMut(u64, u64) + Send>>,
) -> Result<adl_core::DownloadResult, String> {
    // 引擎的进度回调是 `Arc<dyn Fn + Send + Sync>`（隐含 `'static`），而界面
    // 那边给的是借来的 `FnMut`。用一个 `Arc<Mutex<..>>` 把它变成拥有的、
    // 可跨线程共享的形状：回调本身是串行调用的，锁不会成为瓶颈。
    let sink = Arc::clone(&on);
    let progress: adl_core::ProgressFn = Arc::new(move |p: adl_core::Progress| {
        if let Ok(mut f) = sink.lock() {
            (*f)(p.completed, p.total);
        }
    });

    // 并发数与限速跟「设置 → 连接数 / 限速」一致：用户在设置里调过 16 条，
    // 更新和装插件时也该吃满，而不是偷偷退回单连接。
    let (concurrency, speed_limit, http1, proxy, ua) = {
        let cfg = gui.cfg.lock().unwrap();
        (
            adl_core::clamp_concurrency(cfg.connections),
            cfg.limit,
            cfg.http1,
            if cfg.proxy.trim().is_empty() {
                None
            } else {
                Some(cfg.proxy.clone())
            },
            if cfg.user_agent.trim().is_empty() {
                adl_core::http::DEFAULT_UA.to_string()
            } else {
                cfg.user_agent.clone()
            },
        )
    };

    let opts = adl_core::DownloadOptions {
        url: url.to_string(),
        dir: dir.to_path_buf(),
        out_name: Some(name.to_string()),
        user_agent: ua,
        headers: Vec::new(),
        referer: None,
        piece_length: adl_core::DEFAULT_PIECE_LENGTH,
        // 临时目录里的同名半成品直接覆盖，不要攒出 `x (1).zip`。
        restart: true,
        concurrency,
        chunk_size: 0,
        speed_limit,
        http1_only: http1,
        proxy,
        cancel: None,
    };

    adl_core::download(opts, Arc::new(adl_core::NoopHooks), Some(progress))
        .await
        .map_err(|e| e.to_string())
}

/// 更新下载的失败关闭闸：没有合法的 `sha256:<64 hex>` 就根本不下安装包。
fn require_update_digest(expect: Option<&str>) -> Result<&str, String> {
    let Some(sha) = expect else {
        return Err(
            "发布信息缺少官方 SHA-256 摘要，已拒绝下载更新包（无法校验时不会安装）".to_string(),
        );
    };
    if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("发布信息的官方 SHA-256 摘要格式不合法，已拒绝下载更新包".to_string());
    }
    Ok(sha)
}

/// 下载新版 exe 到更新目录，返回落盘路径。
///
/// `expect_sha256` 是 GitHub 官方摘要，**必须提供且格式有效**。缺失或非法时
/// 直接拒绝下载：更新包最终会被执行，不能在没有校验目标的情况下先下下来。
/// 有摘要时先试镜像（快得多），每一份都当场算哈希，对不上就丢掉换下一个；
/// 实在都不行再直连。
///
/// 实际下载走 `fetch_with_engine`（分片引擎、多连接），所以 11 MB 的 exe
/// 不再是一条连接慢慢挪。`on` 由引擎的进度回调转成 `DlMsg::Progress`。
///
/// `mirrors` 是生效的镜像前缀（用户可在设置里改，见
/// `Config::mirror_prefixes_or`）；空 slice = 不走镜像。
pub async fn download_exe(
    gui: &Arc<Gui>,
    url: &str,
    expect_size: u64,
    expect_sha256: Option<&str>,
    mirrors: &[String],
    // 用 `Arc<Mutex<dyn FnMut>>` 而不是 `&mut dyn FnMut`：引擎的进度回调要求
    // `'static`（它要跨 await、跨线程存活），借来的 `&mut` 满足不了。
    on: Arc<std::sync::Mutex<dyn FnMut(DlMsg) + Send>>,
) -> Result<PathBuf, String> {
    let expect_sha256 = require_update_digest(expect_sha256)?;
    let dir = update_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("建更新目录失败: {e}"))?;
    // 落盘名跟着真实文件名走：安装包叫 `ADL-Setup-0.3.1.exe` 就存成那个名字，
    // 裸 exe 仍是 `adl-gui.new.exe`。`apply_update` / `run_setup` 靠扩展名和
    // 文件名判断该怎么处理，混用会变成"拿安装包去替换 adl-gui.exe"。
    let name = url
        .rsplit('/')
        .next()
        .and_then(|s| s.split('?').next())
        .filter(|s| !s.is_empty())
        .unwrap_or("adl-gui.new.exe")
        .to_string();
    let dest = dir.join(&name);

    // 候选顺序：先镜像后直连；每一份都要过官方摘要校验。
    let mut urls: Vec<String> = Vec::new();
    urls.extend(mirrors.iter().filter_map(|p| mirror_url(p, url)));
    urls.push(url.to_string());

    // 镜像的可用性每天在变（实测同一天 ghfast.top 0.41 MB/s、gh-proxy.com
    // 0.08、ghproxy.net 已 502），写死的顺序会让"排第一的恰好最慢"变成常态。
    // 所以先各发一个 1 KB 的 Range 探一下，按响应快慢重排；直连永远排最后。
    let ranked: Vec<(String, &'static str)> = if urls.len() > 2 {
        let mirror_list: Vec<(String, &'static str)> = urls[..urls.len() - 1]
            .iter()
            .map(|u| (u.clone(), "镜像"))
            .collect();
        let mut v = match adl_core::http::build_client(adl_core::http::DEFAULT_UA, false, None) {
            Ok(c) => rank_by_latency(&c, mirror_list).await,
            Err(_) => mirror_list,
        };
        v.push((urls[urls.len() - 1].clone(), "直连"));
        v
    } else {
        urls.iter()
            .enumerate()
            .map(|(i, u)| (u.clone(), if i == 0 { "直连" } else { "镜像" }))
            .collect()
    };

    let mut last_err = String::new();
    for (u, via) in ranked.iter() {
        // 走分片引擎：单连接实测只有 0.02 MB/s，16 连接 2.16 MB/s。
        let sink = {
            let out = Arc::clone(&on);
            Arc::new(std::sync::Mutex::new(move |got: u64, total: u64| {
                if let Ok(mut f) = out.lock() {
                    (*f)(DlMsg::Progress { got, total });
                }
            }))
        };
        let out = fetch_with_engine(gui, u, &dir, &name, sink).await;
        match out {
            Ok(r) => {
                // 引擎自己算过 sha256，不用再读一遍 11 MB 的文件。
                let got = r.sha256.clone();
                if let Ok(mut f) = on.lock() {
                    (*f)(DlMsg::Verifying);
                }
                if !got.eq_ignore_ascii_case(expect_sha256) {
                    let _ = std::fs::remove_file(&dest);
                    last_err = format!(
                        "{via}下载的内容和 GitHub 给的摘要对不上（期望 {}…，实际 {}…），已丢弃",
                        &expect_sha256[..expect_sha256.len().min(12)],
                        &got[..got.len().min(12)]
                    );
                    continue;
                }
                // 引擎在重名时会改名成 `xxx (1).exe`；这里统一收回到
                // `dest`，免得调用方按原文件名找不到。
                if r.path != dest {
                    let _ = std::fs::remove_file(&dest);
                    std::fs::rename(&r.path, &dest)
                        .map_err(|e| format!("整理下载文件失败: {e}"))?;
                }
                if expect_size > 0 && r.total != expect_size {
                    last_err = format!(
                        "{via}下载的大小不符（期望 {expect_size} 字节，实际 {} 字节）",
                        r.total
                    );
                    let _ = std::fs::remove_file(&dest);
                    continue;
                }
                return Ok(dest);
            }
            Err(e) => {
                last_err = format!("{via}下载失败：{e}");
            }
        }
    }
    Err(if last_err.is_empty() {
        "没有可用的下载地址".to_string()
    } else {
        last_err
    })
}

/// 拉起安装包，由调用方随后退出程序。
///
/// 用户 m44168：「到时候我们也是这种，直接使用这个 iss 的 exe 安装包更新吧」。
/// 相比 `apply_update`（改名 → 拷 exe），走安装包多做对几件事：装到正确目录、
/// 写 `adl://` 协议、补 `plugins\` 空目录、刷新卸载信息 —— 这些都是裸 exe
/// 替换做不到的。
///
/// 几个参数的理由：
/// - `/SILENT`：只出进度条，不弹下一步下一步。用户点的是"重启并安装"，
///   不是要重装一遍。
/// - `/CLOSEAPPLICATIONS`：万一还有别的副本在跑，交给 Restart Manager 收。
/// - `/NORESTART`：绝不重启系统。
/// - `/DIR=<当前 exe 所在目录>`：便携版用户放在别处也原地升级，不会凭空多出
///   一份装到 `%LOCALAPPDATA%\Programs\ADL` 的副本。装到原目录还有个隐含
///   好处：`data\` 就在 exe 旁边，用户的配置和任务列表原样还在。
/// - `/SUPPRESSMSGBOXES`：Inno 自己的对话框走默认答案。
///
/// 🔴 **必须先退出、再让安装包动手**（这一条是实测撞出来的）：Inno 的
/// `AppMutex` 检查发生在初始化阶段，比脚本里的 `InitializeSetup` 还早。
/// 我们一边占着互斥量一边拉起安装包，安装包就会在"等这个程序退出"上
/// 一直等（实测挂满 3 分钟，`/SILENT` 也照样等，不弹框）。
///
/// 所以这里写一个小的 `.cmd` 放到更新目录里：它先**轮询我们的 PID 直到消失**，
/// 然后才跑安装包，装完再把新程序拉起来。cmd 活在我们的进程之外，我们退出
/// 它不受影响。
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub fn run_setup(setup: &Path) -> Result<PathBuf, String> {
    let cur = std::env::current_exe().map_err(|e| format!("拿不到当前程序路径: {e}"))?;
    let dir = cur
        .parent()
        .map(|p| p.to_path_buf())
        .ok_or_else(|| "拿不到当前程序所在目录".to_string())?;
    #[cfg(windows)]
    {
        let pid = std::process::id();
        // 脚本内容都是纯 ASCII 之外只有路径，路径用引号包住即可。
        // `ping` 当 sleep 用：`timeout` 在无控制台的子进程里会立刻报
        // "Input redirection is not supported" 并返回，退化成忙等。
        let script = format!(
            concat!(
                "@echo off\r\n",
                "setlocal\r\n",
                ":wait\r\n",
                "tasklist /FI \"PID eq {pid}\" /NH 2>nul | find \"{pid}\" >nul\r\n",
                "if not errorlevel 1 (\r\n",
                "  ping -n 2 127.0.0.1 >nul\r\n",
                "  goto wait\r\n",
                ")\r\n",
                "\"{setup}\" /SILENT /CLOSEAPPLICATIONS /NORESTART /SUPPRESSMSGBOXES /DIR=\"{dir}\"\r\n",
                "if not exist \"{dir}\\adl-gui.exe\" exit /b 1\r\n",
                // 带上 `--wait-lock`：PID 消失到互斥量真正释放之间还有极短的
                // 窗口（句柄晚一步关），新进程要是刚好撞上就会把自己当成
                // "第二个实例"然后退出 —— 表现是更新完程序不见了。
                "start \"\" \"{dir}\\adl-gui.exe\" --wait-lock\r\n",
            ),
            pid = pid,
            setup = setup.display(),
            dir = dir.display(),
        );
        let script_path = update_dir().join("adl-update.cmd");
        if let Some(p) = script_path.parent() {
            let _ = std::fs::create_dir_all(p);
        }
        std::fs::write(&script_path, script)
            .map_err(|e| format!("写更新脚本失败（可以手动双击安装包）: {e}"))?;

        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::process::Command::new("cmd")
            .arg("/C")
            .arg(&script_path)
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("安装包已下好，但拉起失败（可以手动双击安装）: {e}"))?;
    }
    #[cfg(not(windows))]
    {
        std::process::Command::new(setup)
            .arg("/SILENT")
            .arg(format!("/DIR={}", dir.display()))
            .spawn()
            .map_err(|e| format!("安装包已下好，但拉起失败: {e}"))?;
    }
    Ok(setup.to_path_buf())
}

/// 把 `new_exe` 换成当前正在运行的可执行文件，然后由调用方退出程序。
///
/// 顺序是"先改名、再拷、失败就改回来"。Windows 上不能删正在运行的 exe，
/// 但能改名，所以这条路是可行的；Linux/macOS 上改名同样没问题。
///
/// 返回新 exe 的路径（调用方用它拉起新进程）。调用方**必须**在成功后尽快
/// `exit`，否则新旧两个进程会抢同一个单实例锁。
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub fn apply_update(new_exe: &Path) -> Result<PathBuf, String> {
    let cur = std::env::current_exe().map_err(|e| format!("拿不到当前程序路径: {e}"))?;
    let mut old = cur.clone();
    let name = cur
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "adl-gui.exe".to_string());
    old.set_file_name(format!("{name}.old"));

    // 上一次更新留下的 .old（那时它还占着旧 exe，现在旧 exe 已经没人用了）
    let _ = std::fs::remove_file(&old);

    std::fs::rename(&cur, &old).map_err(|e| format!("替换失败（无法重命名旧程序）: {e}"))?;
    if let Err(e) = std::fs::copy(new_exe, &cur) {
        // 回滚：把旧程序放回原处，否则用户下次双击就找不到 exe 了。
        let _ = std::fs::rename(&old, &cur);
        return Err(format!("替换失败（写入新程序出错，已回滚）: {e}"));
    }
    // 新的写好了，旧的（还锁着）留到下次启动再删 —— 见 `cleanup_old`。
    Ok(cur)
}

/// 启动时清掉上一次更新留下的 `.old`。
///
/// 为什么不干脆在 `apply_update` 里删：那一刻它还是"正在运行的旧程序"，
/// Windows 会拒绝；只有**下一次**启动（那时跑的是新 exe）才删得掉。
pub fn cleanup_old() {
    let Ok(cur) = std::env::current_exe() else {
        return;
    };
    // macOS：上一次整包替换留下的 `ADL.app.old` 是个**目录**。
    //
    // 现在跑的是新包（`.app.old` 里的可执行文件已经不映射了），所以删得掉。
    // 删失败也不算错 —— 下次启动再试一次。
    #[cfg(target_os = "macos")]
    if let Some(app) = app_bundle_of(&cur) {
        let mut backup = app.clone();
        backup.set_extension("app.old");
        if backup.exists() {
            let _ = std::fs::remove_dir_all(&backup);
        }
    }
    let name = cur
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let mut old = cur.clone();
    old.set_file_name(format!("{name}.old"));
    if old.exists() {
        let _ = std::fs::remove_file(&old);
    }
    // 更新目录里的残包也一起清掉。那里只放"这一次"下载下来的安装包/exe，
    // 而 `update_staged` 只活在内存里 —— 程序一重启它就失效了，留着纯占地方
    // （安装包 6.8 MB，裸 exe 14 MB）。
    //
    // 🔴 只删 `.exe`：`adl-update.cmd` 也在同一个目录里，而 cmd.exe 是**边读
    // 边执行**批处理的。我们是在它执行到最后一行、刚把我们拉起来之后才跑
    // 到这里的，这时候把它脚下那份脚本删掉，剩下的收尾行就可能读不出来。
    // 留一个几百字节的小文件比赌这个安全得多 —— 下次更新会直接覆盖它。
    if let Ok(entries) = std::fs::read_dir(update_dir()) {
        for e in entries.flatten() {
            let p = e.path();
            let ext = p
                .extension()
                .map(|x| x.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            // macOS 的整包是 `.zip`（有时我们还发 `.dmg`），装完就没用了。
            let disposable = matches!(ext.as_str(), "exe" | "zip" | "dmg");
            if disposable && p.is_file() {
                let _ = std::fs::remove_file(&p);
            }
        }
        // 解包目录（macOS 整包替换用的）也一起清掉。
        let unpack = update_dir().join("unpack");
        if unpack.is_dir() {
            let _ = std::fs::remove_dir_all(&unpack);
        }
    }
}

// ───────────────────────── 与界面的接线 ─────────────────────────
//
// 和 `market.rs` 同一套路：网络请求全部丢到 tokio 上，UI 只从 channel 取
// 结果。检查更新是用户点一次才发生一次，不做后台轮询 —— 一个下载器没必要
// 常驻一个每小时的 GitHub 请求。

use std::sync::mpsc::Receiver;

use crate::Gui;

/// 按当前设置造 client（UA 为空时用内置 Chrome 串，跟下载保持一致）。
fn update_client(gui: &Arc<Gui>) -> Result<reqwest::Client, String> {
    let cfg = gui.cfg.lock().unwrap().clone();
    let ua = if cfg.user_agent.trim().is_empty() {
        adl_core::http::DEFAULT_UA.to_string()
    } else {
        cfg.user_agent.clone()
    };
    let proxy = if cfg.proxy.trim().is_empty() {
        None
    } else {
        Some(cfg.proxy.as_str())
    };
    adl_core::http::build_client(&ua, cfg.http1, proxy).map_err(|e| format!("建 HTTP 客户端失败: {e}"))
}

/// 后台查最新版本。`api` 为空时用配置里的 `update_api`，再为空才用
/// `DEFAULT_RELEASES_API`（用户 m41579：「自动更新地址也可以换源」）。
pub fn start_check(gui: &Arc<Gui>, api: String) -> Receiver<Result<ReleaseInfo, String>> {
    let (tx, rx) = std::sync::mpsc::channel();
    let rt_gui = Arc::clone(gui);
    let cfg_gui = Arc::clone(gui);
    rt_gui.rt.spawn(async move {
        let url = if api.trim().is_empty() {
            let from_cfg = cfg_gui.cfg.lock().unwrap().update_api.trim().to_string();
            if from_cfg.is_empty() {
                DEFAULT_RELEASES_API.to_string()
            } else {
                from_cfg
            }
        } else {
            api
        };
        let out = match update_client(&cfg_gui) {
            Ok(client) => fetch_latest(&client, &url).await,
            Err(e) => Err(e),
        };
        let _ = tx.send(out);
    });
    rx
}

/// 后台下载新版 exe。
///
/// `sha256` 来自 release 清单（GitHub 官方 digest）。有它就能走镜像并在
/// 落盘后强校验；没有就只能直连。
///
/// 进度走 `DlMsg`：下载百分比、开始校验、结束三态。
pub fn start_download(
    gui: &Arc<Gui>,
    url: String,
    size: u64,
    sha256: Option<String>,
) -> Receiver<DlMsg> {
    let (tx, rx) = std::sync::mpsc::channel();
    let rt_gui = Arc::clone(gui);
    let cfg_gui = Arc::clone(gui);
    rt_gui.rt.spawn(async move {
        let tx_p = tx.clone();
        let on: Arc<std::sync::Mutex<dyn FnMut(DlMsg) + Send>> =
            Arc::new(std::sync::Mutex::new(move |m: DlMsg| {
                // UI 线程没了就没人收，send 失败直接忽略 —— 不能让它拖住下载。
                if matches!(m, DlMsg::Done(_)) {
                    return;
                }
                let _ = tx_p.send(m);
            }));
        let out = match update_client(&cfg_gui) {
            Ok(_client) => {
                // 镜像前缀这时候再读一次配置：用户可能刚在设置里改完就来点
                // 「下载」（配置是 `Mutex<Config>`，这里读一次就松手）。
                let mirrors = {
                    let cfg = cfg_gui.cfg.lock().unwrap();
                    cfg.mirror_prefixes_or(MIRRORS)
                };
                download_exe(&cfg_gui, &url, size, sha256.as_deref(), &mirrors, on).await
            }
            Err(e) => Err(e),
        };
        let _ = tx.send(DlMsg::Done(out));
    });
    rx
}

/// 把已下好的新 exe 换上去，然后拉起新进程。
///
/// 这里**不**调用 `std::process::exit`：调用方（`App::ui`）还要跳过一次
/// 自己的 `closing` 闸门、存好配置，由它来退出更安全。这个函数只负责
/// "文件换好 + 新进程起来"。
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub fn swap_and_spawn(new_exe: &Path) -> Result<PathBuf, String> {
    let target = apply_update(new_exe)?;
    // 🔴 先放开单实例锁，再拉新进程。
    //
    // 这里是"换好文件 → 立刻拉起新进程"，而**本进程还活着**（调用方收到 Ok 之后
    // 才走关闭流程，中间还要存配置、销毁托盘）。只要锁还在我们手里，新进程就会
    // 把自己当成第二个实例、唤醒我们然后退出 —— 而正忙着退出的我们不会理它，
    // 用户看到的就是"点完重启并安装，程序整个消失"。
    //
    // 老版本（0.1.x）不认识 `--wait-lock`，所以不能只靠那个参数；必须在拉起
    // 之前就把锁放掉。放掉之后到本进程真正退出之间还有一个极短窗口，理论上能被
    // 别人的第二个实例钻进来，但那个窗口只有几十毫秒，且第三方实例同样会走
    // `signal_existing_instance`，用户无感。
    crate::platform::release_single_instance();
    // `--wait-lock` 是给**新版本**用的双保险：万一锁还没完全释放（句柄关闭是
    // 异步生效的），新进程会重试而不是立刻自杀。
    std::process::Command::new(&target)
        .arg("--wait-lock")
        .spawn()
        .map_err(|e| format!("新版本已就位，但拉起失败（请手动重启）: {e}"))?;
    Ok(target)
}

#[cfg(target_os = "macos")]
/// 从当前可执行文件往上找它所在的 `.app` 目录。
///
/// `ADL.app/Contents/MacOS/adl-gui` → `ADL.app`。开发时直接跑
/// `target/release/adl-gui` 就没有 `.app`，这里返回 None，调用方
/// （自动更新、原生消息宿主的拉起）都要能接受这个结果。
pub fn app_bundle_of(exe: &Path) -> Option<PathBuf> {
    exe.ancestors()
        .find(|p| p.extension().map(|x| x == "app").unwrap_or(false))
        .map(|p| p.to_path_buf())
}

#[cfg(target_os = "macos")]
/// 把下载下来的整包 zip 换上去，然后由调用方退出程序。
///
/// 和 Windows 的 `swap_and_spawn`（改名 → 拷 exe → 拉起）不一样，这里有三件
/// 事必须绕开：
///
/// 1. **不能在本进程里 `open -a 新包`**。`open -a` 走 LaunchServices，而它
///    看到"这个 bundle id 已经有一个活着的实例"时只会把那个实例提到前台，
///    不会再起一个 —— 此刻活着的正是我们自己，于是更新做完了、界面还是旧
///    的那一个。所以换包和拉起都交给一个独立的 shell，它先等我们退出。
/// 2. **整个 `.app` 是更新单位**。不能像 Windows 那样只换里面的可执行文件：
///    `Contents/_CodeSignature` 覆盖整棵树，换一个文件签名就废了，macOS 会
///    报"已损坏"。
/// 3. **权限位不能丢**。zip 里 `Contents/MacOS/adl-gui` 是 0755，而
///    `std::fs::write` 建出来是 0644；丢了可执行位，新包双击就是一闪而过。
///    所以解包时按 `unix_mode()` 逐个还原（`unzip_app` 干这个）。
///
/// 返回新的 `.app` 路径（只用于显示/日志 —— 真正的搬动由脚本完成）。
pub fn install_app_bundle(zip_path: &Path) -> Result<PathBuf, String> {
    let cur = std::env::current_exe().map_err(|e| format!("拿不到当前程序路径: {e}"))?;
    let app = app_bundle_of(&cur).ok_or_else(|| {
        "当前不是从 .app 里运行的，没法整包替换（请手动下载新版本）".to_string()
    })?;

    // 解包到数据目录里，**不要**解到 `.app` 旁边：那里可能是 /Applications，
    // 中途失败会在用户眼前留一堆半成品。
    let unpack = update_dir().join("unpack");
    if unpack.exists() {
        std::fs::remove_dir_all(&unpack)
            .map_err(|e| format!("清理上次的解包目录失败: {e}"))?;
    }
    std::fs::create_dir_all(&unpack).map_err(|e| format!("建解包目录失败: {e}"))?;
    let staged = unzip_app(zip_path, &unpack)?;

    let mut backup = app.clone();
    backup.set_extension("app.old");
    let script = update_dir().join("adl-update.sh");
    let log = update_dir().join("update.log");
    std::fs::write(&script, MACOS_UPDATE_SH)
        .map_err(|e| format!("写更新脚本失败（可以手动下载新版本）: {e}"))?;

    // 路径全部走位置参数，不拼进脚本正文：`/Applications/My Apps/ADL.app`
    // 这种带空格的路径拼进字符串就得做转义，漏一个引号脚本就废了。
    use std::process::Stdio;
    std::process::Command::new("/bin/sh")
        .arg(&script)
        .arg(&app)
        .arg(&backup)
        .arg(&staged)
        .arg(std::process::id().to_string())
        .arg(&log)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("新版本已就位，但拉起失败（请手动重启）: {e}"))?;
    Ok(app)
}

#[cfg(target_os = "macos")]
/// 换包脚本。等旧进程退出 → 旧包改名 → 新包搬进去 → `open -a`。
///
/// 参数：`$1` 目标 .app `$2` 备份路径 `$3` 新 .app `$4` 旧进程 pid `$5` 日志。
const MACOS_UPDATE_SH: &str = r#"#!/bin/sh
APP="$1"; BACKUP="$2"; NEW="$3"; PID="$4"; LOG="$5"
exec >>"$LOG" 2>&1
echo "--- $(date) 更新 $APP"
i=0
while [ "$i" -lt 900 ]; do
  kill -0 "$PID" 2>/dev/null || break
  sleep 0.1
  i=$((i+1))
done
# 句柄关闭比进程退出晚一步；这里多等一会儿，免得搬目录时还有文件被占。
sleep 0.5
rm -rf "$BACKUP"
if ! mv "$APP" "$BACKUP"; then
  echo "旧包改名失败（目录可能只读，或需要管理员权限）"
  exit 1
fi
if ! mv "$NEW" "$APP"; then
  echo "新包搬入失败，已回滚"
  mv "$BACKUP" "$APP"
  exit 1
fi
# 旧包留到下次启动由 cleanup_old 删：此刻我们的可执行文件还映射在里面。
touch "$APP"
open -a "$APP"
echo "done"
"#;

#[cfg(target_os = "macos")]
/// 解 zip 到 `dest`，按 zip 里记录的权限位还原，然后返回里面那个 `.app`。
fn unzip_app(zip_path: &Path, dest: &Path) -> Result<PathBuf, String> {
    use std::io::Read;
    use std::os::unix::fs::PermissionsExt;

    let file = std::fs::File::open(zip_path).map_err(|e| format!("打不开压缩包: {e}"))?;
    let mut zip = zip::ZipArchive::new(file).map_err(|e| format!("不是有效的 zip: {e}"))?;
    for i in 0..zip.len() {
        let mut f = zip
            .by_index(i)
            .map_err(|e| format!("读取压缩包第 {i} 项失败: {e}"))?;
        let raw = f
            .name()
            .map_err(|e| format!("第 {i} 项文件名无效: {e}"))?
            .replace('\\', "/");
        let rel = raw.trim_start_matches("./");
        if rel.is_empty() {
            continue;
        }
        let Some(out) = crate::install::safe_join(dest, rel) else {
            return Err(format!("压缩包里有过不安全的路径：{raw}"));
        };
        let mode = f.unix_mode().unwrap_or(0o644);
        if f.is_dir() || rel.ends_with('/') {
            std::fs::create_dir_all(&out)
                .map_err(|e| format!("建目录失败 {}: {e}", out.display()))?;
            continue;
        }
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("建目录失败 {}: {e}", parent.display()))?;
        }
        if mode & 0o170000 == 0o120000 {
            // 符号链接：内容就是目标路径。`.app` 里 Frameworks 有时这么放。
            let mut target = String::new();
            f.read_to_string(&mut target)
                .map_err(|e| format!("读链接 {raw} 失败: {e}"))?;
            let _ = std::fs::remove_file(&out);
            std::os::unix::fs::symlink(&target, &out)
                .map_err(|e| format!("建链接 {} 失败: {e}", out.display()))?;
        } else {
            let mut buf = Vec::new();
            f.read_to_end(&mut buf)
                .map_err(|e| format!("解压 {raw} 失败: {e}"))?;
            std::fs::write(&out, &buf).map_err(|e| format!("写 {} 失败: {e}", out.display()))?;
            std::fs::set_permissions(&out, std::fs::Permissions::from_mode(mode & 0o7777))
                .map_err(|e| format!("设置 {} 的权限失败: {e}", out.display()))?;
        }
    }

    for e in std::fs::read_dir(dest)
        .map_err(|e| format!("读解包目录失败: {e}"))?
        .flatten()
    {
        let p = e.path();
        if p.extension().map(|x| x == "app").unwrap_or(false) {
            return Ok(p);
        }
    }
    Err(format!(
        "压缩包里没有 .app（解到了 {}）",
        dest.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_versions() {
        assert!(is_newer("0.1.0", "0.2.0"));
        assert!(is_newer("0.1.0", "0.1.1"));
        assert!(is_newer("0.1.0", "1.0.0"));
        assert!(is_newer("v0.1.0", "0.2"));
        assert!(!is_newer("0.2.0", "0.1.9"));
        assert!(!is_newer("0.2.0", "0.2.0"));
        // 预发布后缀按 0 处理，不会被判成新版本。
        assert!(!is_newer("0.2.0", "0.2.0-beta.1"));
    }

    #[test]
    fn parses_release_with_exe_asset() {
        // 用 r####"…"#### 而不是 r#"…"#：正文里有 `"###` 这种序列，
        // 它本身就包含 `"##`，会把 r##" 提前终止掉。
        let text = r####"{
            "tag_name": "v0.2.0",
            "name": "ADL 0.2.0",
            "body": "### 新增\n- 任务队列",
            "html_url": "https://github.com/KralisXC/ADL/releases/tag/v0.2.0",
            "assets": [
                {"name": "source.zip", "browser_download_url": "https://x/s.zip", "size": 10},
                {"name": "adl-gui.exe", "browser_download_url": "https://x/a.exe", "size": 1024}
            ]
        }"####;
        let r = parse_release(text).expect("parse");
        assert_eq!(r.version, "0.2.0");
        assert_eq!(r.title, "ADL 0.2.0");
        let (name, url, size) = r.exe.expect("应该识别到 exe");
        assert_eq!(name, "adl-gui.exe");
        assert_eq!(url, "https://x/a.exe");
        assert_eq!(size, 1024);
    }

    #[test]
    fn release_without_exe_has_no_install_target() {
        let text = r#"{"tag_name":"v0.3.0","assets":[{"name":"src.tgz","browser_download_url":"u","size":1}]}"#;
        let r = parse_release(text).expect("parse");
        assert!(r.exe.is_none());
        assert!(r.setup.is_none());
        assert!(r.asset().is_none());
    }

    /// 安装包也以 `.exe` 结尾，但它是**另一个字段**：`setup`。
    /// 🔴 不能因为 release 里挂了安装包就把 `adl-gui.exe` 认错 —— 那样
    /// 自动更新会拿安装器去原地替换本体，程序再也起不来。
    #[test]
    fn separates_installer_from_app_exe() {
        let text = r####"{
            "tag_name": "v0.2.0",
            "assets": [
                {"name": "ADL-Setup-0.2.0.exe", "browser_download_url": "https://x/setup.exe", "size": 99},
                {"name": "adl-gui.exe", "browser_download_url": "https://x/app.exe", "size": 1024}
            ]
        }"####;
        let r = parse_release(text).expect("parse");
        assert_eq!(r.exe.expect("应该有 exe").0, "adl-gui.exe");
        assert_eq!(r.setup.expect("应该有安装包").0, "ADL-Setup-0.2.0.exe");

        // 只剩安装包：`exe` 为空，但 `setup` 在 —— 自动更新走安装包这条路
        // 仍然可用（用户 m44168）。
        let text = r####"{
            "tag_name": "v0.2.0",
            "assets": [
                {"name": "ADL-Setup-0.2.0.exe", "browser_download_url": "https://x/setup.exe", "size": 99}
            ]
        }"####;
        let r = parse_release(text).expect("parse");
        assert!(r.exe.is_none(), "安装包不能进 exe 字段");
        assert!(r.is_setup());
        let (name, _, size, sha) = r.asset().expect("应该挑到安装包");
        assert_eq!(name, "ADL-Setup-0.2.0.exe");
        assert_eq!(size, 99);
        assert!(sha.is_none());
    }

    /// 有安装包时优先用它 —— 它会把程序、协议注册、`plugins\` 空目录一起装好。
    #[test]
    fn prefers_setup_over_bare_exe() {
        let text = r####"{
            "tag_name": "v0.3.1",
            "assets": [
                {"name": "adl-gui.exe", "browser_download_url": "https://x/app.exe", "size": 1024},
                {"name": "ADL-Setup-0.3.1.exe", "browser_download_url": "https://x/setup.exe", "size": 99,
                 "digest": "sha256:3A0FB552A5039BCB1A9551BEE31EEF0BB82A749A5339C63F6C206382F502EB40"}
            ]
        }"####;
        let r = parse_release(text).expect("parse");
        let (name, url, _, sha) = r.asset().expect("应该挑到安装包");
        assert_eq!(name, "ADL-Setup-0.3.1.exe");
        assert_eq!(url, "https://x/setup.exe");
        // 摘要也要跟着安装包走，不能拿 exe 的那份。
        assert_eq!(
            sha,
            Some("3a0fb552a5039bcb1a9551bee31eef0bb82a749a5339c63f6c206382f502eb40")
        );
    }

    /// GitHub 在 asset 里给 `digest`（`sha256:<hex>`），这是走镜像的唯一
    /// 信任锚 —— 解析时必须认出来，认不出来就只能直连（慢但安全）。
    #[test]
    fn parses_official_digest() {
        let text = r####"{
            "tag_name": "v0.2.0",
            "assets": [
                {"name": "adl-gui.exe", "browser_download_url": "https://x/a.exe", "size": 10,
                 "digest": "sha256:3A0FB552A5039BCB1A9551BEE31EEF0BB82A749A5339C63F6C206382F502EB40"}
            ]
        }"####;
        let r = parse_release(text).expect("parse");
        // 统一转小写，方便和本地算出来的比。
        assert_eq!(
            r.exe_sha256.as_deref(),
            Some("3a0fb552a5039bcb1a9551bee31eef0bb82a749a5339c63f6c206382f502eb40")
        );
    }

    #[test]
    fn refuses_update_without_valid_digest() {
        let good = "a".repeat(64);
        assert_eq!(require_update_digest(Some(&good)).unwrap(), good);
        assert!(require_update_digest(None).unwrap_err().contains("缺少"));
        for bad in [
            String::new(),
            "abc".to_string(),
            "z".repeat(64),
            "a".repeat(65),
        ] {
            assert!(
                require_update_digest(Some(&bad)).is_err(),
                "非法摘要不该被用于更新: {bad}"
            );
        }
    }

    #[test]
    fn ignores_missing_or_odd_digest() {
        // 老 release 没有 digest → None（→ 只走直连）。
        let text = r####"{"tag_name":"v0.1.0","assets":[
            {"name":"adl-gui.exe","browser_download_url":"u","size":10}]}"####;
        assert!(parse_release(text).expect("parse").exe_sha256.is_none());

        // 别的算法或者长度不对 → 也当没有，绝不拿它去校验。
        for d in ["md5:abc", "sha256:tooshort", "sha256:"] {
            let text = format!(
                r#"{{"tag_name":"v0.1.0","assets":[{{"name":"adl-gui.exe","browser_download_url":"u","size":10,"digest":"{d}"}}]}}"#
            );
            assert!(
                parse_release(&text).expect("parse").exe_sha256.is_none(),
                "不该认 {d}"
            );
        }
    }

    /// 镜像只接管 github.com 的下载地址，别的域名原样不动。
    #[test]
    fn mirrors_only_github_urls() {
        let u = "https://github.com/KralisXC/ADL/releases/download/v0.2.0/adl-gui.exe";
        assert_eq!(
            mirror_url("https://gh-proxy.com/", u).as_deref(),
            Some("https://gh-proxy.com/https://github.com/KralisXC/ADL/releases/download/v0.2.0/adl-gui.exe")
        );
        assert!(mirror_url("https://gh-proxy.com/", "https://example.com/a.exe").is_none());
    }

    #[test]
    fn picks_arm64_app_bundle_over_x86_64() {
        // release 里同时挂两个架构的包时给 M 芯片那个（用户 m52858 要的是
        // Apple Silicon 原生；Intel 机跑 arm64 包虽然不行，但反过来 arm64 机
        // 跑 x86_64 包只能靠 Rosetta，而且我们是分别出包的）。
        let text = r####"{
            "tag_name": "v0.3.6",
            "name": "0.3.6",
            "body": "",
            "html_url": "https://x",
            "assets": [
                {"name": "ADL-0.3.6-macos-x86_64.zip", "browser_download_url": "https://x/i.zip", "size": 100},
                {"name": "ADL-0.3.6-macos-arm64.zip", "browser_download_url": "https://x/a.zip", "size": 200},
                {"name": "ADL-Setup-0.3.6.exe", "browser_download_url": "https://x/s.exe", "size": 300}
            ]
        }"####;
        let r = parse_release(text).expect("parse");
        // 先判 `is_app_bundle()` 再取字段：`macos` 是 Option<(String,..)>，
        // `expect` 会把整个结构的部分所有权搬走。
        assert!(r.is_app_bundle());
        let (name, url, size) = r.macos.clone().expect("应该认出 macOS 整包");
        assert_eq!(name, "ADL-0.3.6-macos-arm64.zip");
        assert_eq!(url, "https://x/a.zip");
        assert_eq!(size, 200);
        // Windows 那条路不受影响，安装包仍然优先。
        assert_eq!(r.setup.expect("setup").0, "ADL-Setup-0.3.6.exe");
    }

    #[test]
    fn null_fields_do_not_kill_the_whole_parse() {
        // GitHub 对"没写标题/正文/发布页"的 release 发的是 `null` 而不是空串。
        // 裸 `String` 遇到 null 会让整条反序列化失败，界面上显示的就是
        // 「发布信息不是合法 JSON: invalid type: null, expected a string at
        // line 222 column 14」—— 用户看到这句话只会以为更新功能坏了。
        // 三个可能为 null 的字符串字段（`name`/`body`/`html_url`）都必须能兜住。
        let text = r#"{
            "tag_name": "v0.3.9",
            "name": null,
            "body": null,
            "html_url": null,
            "assets": []
        }"#;
        let r = parse_release(text).expect("null 字段不该让解析失败");
        assert_eq!(r.version, "0.3.9");
        // 标题退回 tag（去掉 v 之前那串原文），正文与发布页退回空串。
        assert_eq!(r.title, "v0.3.9");
        assert_eq!(r.notes, "");
        assert_eq!(r.page, "");
    }

    #[test]
    fn macos_asset_ignored_when_only_exe() {
        let text = r####"{
            "tag_name": "v0.2.0",
            "name": "0.2.0",
            "body": "",
            "html_url": "https://x",
            "assets": [
                {"name": "adl-gui.exe", "browser_download_url": "https://x/a.exe", "size": 1024}
            ]
        }"####;
        let r = parse_release(text).expect("parse");
        assert!(r.macos.is_none());
        assert!(!r.is_app_bundle());
    }
}
