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
    #[serde(default)]
    name: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    html_url: String,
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
    pub exe: Option<(String, String, u64)>,
    /// 上面那个 exe 的官方 sha256（小写十六进制）。GitHub 从 2024 年起在
    /// assets 里给 `digest`，但老 release 可能没有 —— 那时只能直连、
    /// 不准走镜像。
    pub exe_sha256: Option<String>,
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
    // 挑 Windows 可执行文件。
    //
    // 🔴 优先精确匹配 `adl-gui.exe`：release 里还会挂 `ADL-Setup-x.y.z.exe`
    // （安装包），两个都以 `.exe` 结尾，只按后缀找的话拿到哪个取决于 GitHub
    // 返回 asset 的顺序 —— 万一把安装包当成新版本，用户点"立即更新"后原地
    // 替换出来的 exe 会是个安装器，程序再也起不来。
    let name_is = |a: &&RawAsset, want: &str| a.name.eq_ignore_ascii_case(want);
    let picked = raw
        .assets
        .iter()
        .find(|a| name_is(a, "adl-gui.exe"))
        .or_else(|| {
            raw.assets.iter().find(|a| {
                let n = a.name.to_ascii_lowercase();
                n.ends_with(".exe") && !n.starts_with("adl-setup")
            })
        });
    let exe = picked.map(|a| (a.name.clone(), a.browser_download_url.clone(), a.size));
    // `digest` 形如 `sha256:3a0fb5…`；不是 sha256 的一律当没有（GitHub 以后
    // 可能加别的算法，那时我们宁可不走镜像）。
    let exe_sha256 = picked.and_then(|a| {
        a.digest
            .as_deref()
            .and_then(|d| d.strip_prefix("sha256:"))
            .map(|h| h.trim().to_ascii_lowercase())
            .filter(|h| h.len() == 64 && h.chars().all(|c| c.is_ascii_hexdigit()))
    });
    Ok(ReleaseInfo {
        version,
        title: if raw.name.is_empty() {
            raw.tag_name.clone()
        } else {
            raw.name.clone()
        },
        notes: raw.body,
        page: raw.html_url,
        exe,
        exe_sha256,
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

/// 下载新版 exe 到更新目录，返回落盘路径。
///
/// `expect_sha256` 是 GitHub 官方摘要。给了它就**先试镜像**（快得多），
/// 每一份都当场算哈希，对不上就丢掉换下一个；实在都不行再直连。
/// 没给摘要时只走直连 —— 宁可慢，也不能让第三方决定我们装的是什么。
///
/// `on` 每收一块调用一次（已在内部限流，约每 256 KB 一次），
/// 给 UI 画进度条用。
///
/// `mirrors` 是生效的镜像前缀（用户可在设置里改，见
/// `Config::mirror_prefixes_or`）；空 slice = 不走镜像。
pub async fn download_exe(
    client: &reqwest::Client,
    url: &str,
    expect_size: u64,
    expect_sha256: Option<&str>,
    mirrors: &[String],
    // `+ Send` 是必须的：`download_exe` 跑在 `Runtime::spawn` 出来的任务里，
    // 那个 future 要求 `Send`，而回调会跨 await 存活。
    on: &mut (dyn FnMut(DlMsg) + Send),
) -> Result<PathBuf, String> {
    let dir = update_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("建更新目录失败: {e}"))?;
    let dest = dir.join("adl-gui.new.exe");

    // 候选顺序：能验签时先镜像后直连；不能验签时只有直连。
    let mut urls: Vec<String> = Vec::new();
    if expect_sha256.is_some() {
        urls.extend(mirrors.iter().filter_map(|p| mirror_url(p, url)));
    }
    urls.push(url.to_string());

    let mut last_err = String::new();
    for (i, u) in urls.iter().enumerate() {
        let via = if i + 1 == urls.len() && expect_sha256.is_some() {
            "直连"
        } else if i == 0 && expect_sha256.is_none() {
            "直连"
        } else {
            "镜像"
        };
        match fetch_one(client, u, expect_size, &dest, on).await {
            Ok(()) => {
                if let Some(want) = expect_sha256 {
                    // 校验也报一声：11 MB 算 sha256 要几十毫秒，界面得知道
                    // 现在是"在下"还是"在校验"，别让进度条卡在 100% 不懂在干嘛。
                    on(DlMsg::Verifying);
                    let got = adl_core::hash_file(&dest)
                        .map_err(|e| format!("校验新版本失败: {e}"))?;
                    if !got.eq_ignore_ascii_case(want) {
                        let _ = std::fs::remove_file(&dest);
                        last_err = format!(
                            "{via}下载的内容和 GitHub 给的摘要对不上（期望 {}…，实际 {}…），已丢弃",
                            &want[..want.len().min(12)],
                            &got[..got.len().min(12)]
                        );
                        continue;
                    }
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

/// 从一个地址把字节流式写到 `dest`，边写边报进度，顺手做大小校验。
///
/// 为什么不像原来那样 `resp.bytes()` 一把收完：那样整个过程 UI 只能显示
/// "正在下载…"，用户分不清是慢还是死了（用户 m30744 就是这么报的）。
/// 现在每块直接写进文件，内存占用也只有一个 chunk（约 8~16 KB）。
async fn fetch_one(
    client: &reqwest::Client,
    url: &str,
    expect_size: u64,
    dest: &Path,
    on: &mut (dyn FnMut(DlMsg) + Send),
) -> Result<(), String> {
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("{e}"))?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status().as_u16()));
    }
    // 镜像有时不给 content-length（chunked），那就退回清单里的期望大小。
    let total = resp.content_length().unwrap_or(expect_size);

    let mut f = std::fs::File::create(dest).map_err(|e| format!("建临时文件失败: {e}"))?;
    let mut got: u64 = 0;
    // 进度限流：每 256 KB 才发一次消息，否则每个 chunk 都发一条，
    // 11 MB 下来就是上千条消息、上千次重绘。
    const STEP: u64 = 256 * 1024;
    let mut last_report: u64 = 0;
    on(DlMsg::Progress { got: 0, total });

    let mut resp = resp;
    loop {
        let chunk = resp.chunk().await.map_err(|e| format!("{e}"))?;
        let Some(chunk) = chunk else { break };
        std::io::Write::write_all(&mut f, &chunk).map_err(|e| format!("写入新版本失败: {e}"))?;
        got += chunk.len() as u64;
        if got - last_report >= STEP {
            last_report = got;
            on(DlMsg::Progress { got, total });
        }
    }
    std::io::Write::flush(&mut f).map_err(|e| format!("写入新版本失败: {e}"))?;
    drop(f);
    on(DlMsg::Progress { got, total });

    // 大小对不上通常意味着下到一半断了，或者被 HTTP 中间层塞了错误页。
    if expect_size > 0 && got != expect_size {
        return Err(format!(
            "大小不符（期望 {expect_size} 字节，实际 {got} 字节）"
        ));
    }
    Ok(())
}

/// 把 `new_exe` 换成当前正在运行的可执行文件，然后由调用方退出程序。
///
/// 顺序是"先改名、再拷、失败就改回来"。Windows 上不能删正在运行的 exe，
/// 但能改名，所以这条路是可行的；Linux/macOS 上改名同样没问题。
///
/// 返回新 exe 的路径（调用方用它拉起新进程）。调用方**必须**在成功后尽快
/// `exit`，否则新旧两个进程会抢同一个单实例锁。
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
    let name = cur
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let mut old = cur.clone();
    old.set_file_name(format!("{name}.old"));
    if old.exists() {
        let _ = std::fs::remove_file(&old);
    }
}

// ───────────────────────── 与界面的接线 ─────────────────────────
//
// 和 `market.rs` 同一套路：网络请求全部丢到 tokio 上，UI 只从 channel 取
// 结果。检查更新是用户点一次才发生一次，不做后台轮询 —— 一个下载器没必要
// 常驻一个每小时的 GitHub 请求。

use std::sync::mpsc::Receiver;
use std::sync::Arc;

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
        let mut on = move |m: DlMsg| {
            // UI 线程没了就没人收，send 失败直接忽略 —— 不能让它拖住下载。
            if matches!(m, DlMsg::Done(_)) {
                return;
            }
            let _ = tx_p.send(m);
        };
        let out = match update_client(&cfg_gui) {
            Ok(client) => {
                // 镜像前缀这时候再读一次配置：用户可能刚在设置里改完就来点
                // 「下载」（配置是 `Mutex<Config>`，这里读一次就松手）。
                let mirrors = {
                    let cfg = cfg_gui.cfg.lock().unwrap();
                    cfg.mirror_prefixes_or(MIRRORS)
                };
                download_exe(&client, &url, size, sha256.as_deref(), &mirrors, &mut on).await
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
    }

    /// 安装包也以 `.exe` 结尾。自动更新必须挑 `adl-gui.exe`，不能把
    /// `ADL-Setup-x.y.z.exe` 当成新版本原地替换（那样程序会变成一个安装器）。
    #[test]
    fn prefers_app_exe_over_installer() {
        let text = r####"{
            "tag_name": "v0.2.0",
            "assets": [
                {"name": "ADL-Setup-0.2.0.exe", "browser_download_url": "https://x/setup.exe", "size": 99},
                {"name": "adl-gui.exe", "browser_download_url": "https://x/app.exe", "size": 1024}
            ]
        }"####;
        let r = parse_release(text).expect("parse");
        assert_eq!(r.exe.expect("应该有 exe").0, "adl-gui.exe");

        // 只剩安装包时宁可"没有可替换的目标"，也不能挑错。
        let text = r####"{
            "tag_name": "v0.2.0",
            "assets": [
                {"name": "ADL-Setup-0.2.0.exe", "browser_download_url": "https://x/setup.exe", "size": 99}
            ]
        }"####;
        let r = parse_release(text).expect("parse");
        assert!(r.exe.is_none(), "安装包不能当自动更新目标");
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
}
