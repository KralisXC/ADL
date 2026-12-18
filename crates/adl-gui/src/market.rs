//! 插件市场：从 `index.json` 拉插件清单，按条目下载 zip、校验 sha256、交给
//! `install::install_zip` 解开。
//!
//! 索引与包都托管在 `https://github.com/KralisXC/adl-extensions`
//! （`index.json` 在 main 分支，包在 Releases）。用户 m18583 的原话是
//! 「插件市场仍是空壳，我们不是已经差不多弄好了嘛」—— 装的这条链路
//! （下载 → 校验 → 解包 → 删包）在 m16664 里已经打通了，缺的只有
//! 「清单从哪来」和「点了怎么下」。这个文件补的就是这两块。
//!
//! 三条硬约束：
//! 1. **必须校验 sha256**。插件能 `exec`，索引是走明文 HTTP 拿的，不校验
//!    等于把"随便谁改一下 index.json 就能让用户装木马"写进设计里。
//!    哈希对不上就整包丢掉，绝不解包。
//! 2. **索引本身也要验签**。sha256 是索引自己写的，改了索引就能配一个新哈希，
//!    所以 `index.json` 必须带 `index.json.sig`（ed25519），公钥硬编码在
//!    `INDEX_PUBKEY_B64`。没有签名文件的源直接拒绝。
//! 3. **`min_api` 要挡**。宿主 API 每加一个能力就 +1，老宿主跑新插件会在
//!    调用不存在的方法时炸在 QuickJS 里，报错还看不懂。宁可在这儿拒绝。
//! 4. 网络动作全部 async，由调用方丢到 tokio 上跑；UI 只收结果，不阻塞。

use std::path::PathBuf;

use serde::Deserialize;

/// 官方索引地址。GitHub raw 会带 `Cache-Control`，但 reqwest 这边不缓存，
/// 每次点刷新都是真请求。
pub const DEFAULT_INDEX_URL: &str =
    "https://raw.githubusercontent.com/KralisXC/adl-extensions/main/index.json";

/// 校验索引签名用的 ed25519 公钥（32 字节，base64）。
///
/// 私钥保存在仓库之外、仅当前用户可读写的受控目录，绝不放进工作区或入库。
/// 发布索引时用 `scripts/sign-index.js` 显式指定仓库外的私钥路径（或
/// `ADL_INDEX_KEY`）生成 `index.json.sig`（对 `index.json` 的**原始字节**
/// 签名，base64 编码），一起推到 `adl-extensions` 的 main 分支。
///
/// 🔴 2026-12-18 已轮换：旧公钥 `arrI2a/wB7xEnYy3JCAoZ6SAqBhSXlwqXVS5QUOwwUw=`
/// 对应的私钥曾留在工作区，已备份到仓库外并从工程目录移除，不再用于签名。
/// 换密钥会让所有老版本拒绝新索引，必须同时发新版本内置上面的新公钥。
pub const INDEX_PUBKEY_B64: &str = "PcZK7fuxC1ZNrtyrQez44QSnMyK2QV3hkS5sZsK37do=";

/// 宿主支持的插件 API 版本（与 `adl_plugin::manifest` 里的 `API_VERSION` 对齐）。
pub const HOST_API: u32 = adl_plugin::manifest::API_VERSION;

/// 验一个索引签名。
///
/// 为什么需要它：索引里写的是"哪个 zip、sha256 是多少"，而 sha256 是**索引自己
/// 给的**。谁改了 `index.json` 就能指定任意 zip 并配上对应的 sha256，光比对
/// 哈希挡不住。所以索引本身必须带签名，签名对不上就整份拒绝。
pub fn verify_index_signature(text: &str, sig_b64: &str) -> Result<(), String> {
    verify_with(INDEX_PUBKEY_B64, text, sig_b64)
}

fn verify_with(pubkey_b64: &str, text: &str, sig_b64: &str) -> Result<(), String> {
    use base64::Engine as _;
    let eng = base64::engine::general_purpose::STANDARD;
    let pk = eng
        .decode(pubkey_b64.trim())
        .map_err(|e| format!("内置公钥解不出来: {e}"))?;
    if pk.len() != 32 {
        return Err(format!("内置公钥长度不对（{} 字节，应为 32）", pk.len()));
    }
    let sig = eng
        .decode(sig_b64.trim())
        .map_err(|e| format!("签名不是合法 base64: {e}"))?;
    if sig.len() != 64 {
        return Err(format!("签名长度不对（{} 字节，应为 64）", sig.len()));
    }
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, pk.as_slice())
        .verify(text.as_bytes(), &sig)
        .map_err(|_| "索引签名校验失败：这份清单不是我们发布的，或者内容被改过".to_string())
}

#[derive(Deserialize)]
struct RawIndex {
    #[serde(default)]
    api_version: u32,
    #[serde(default)]
    plugins: Vec<RawEntry>,
}

#[derive(Deserialize)]
struct RawEntry {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    zip: String,
    #[serde(default)]
    sha256: String,
    #[serde(default)]
    size_mb: f64,
    #[serde(default = "default_api")]
    min_api: u32,
    #[serde(default)]
    needs_trusted: bool,
    /// 这个包支持哪些系统；空 = 全都支持。
    ///
    /// 索引里的插件大多是"带一套自己平台的二进制"的，市场页得在**装之前**
    /// 就说清楚（用户 m51768 在 Mac 上装了带 `ffmpeg.exe` 的插件，装完才
    /// 发现跑不了）。取值同 `plugin.toml` 的 `platforms`。
    #[serde(default)]
    platforms: Vec<String>,
}

fn default_api() -> u32 {
    1
}

/// 一条市场条目（已校验过必填字段，UI 直接拿去画）。
#[derive(Clone, Debug)]
pub struct Entry {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub zip: String,
    pub sha256: String,
    pub size_mb: f64,
    pub min_api: u32,
    /// 需要信任模式才能用（声明了 exec / 改写请求这类权限）。
    pub needs_trusted: bool,
    /// 这个包支持的系统；空 = 全都支持。市场页据此标红「不支持当前系统」。
    pub platforms: Vec<String>,
}

impl Entry {
    /// 这个包在当前系统上能不能装/能不能用。
    ///
    /// 判定放在市场页而不是安装器里：装还是允许装（用户可能就是想先备着，
    /// 或者把 zip 拷到另一台机器上），但界面必须说清楚。
    pub fn platform_ok(&self) -> bool {
        if self.platforms.is_empty() {
            return true;
        }
        let want = adl_plugin::current_platform();
        self.platforms
            .iter()
            .any(|p| adl_plugin::platform_matches(p, want))
    }
}

/// 解析索引文本。
///
/// 逐条校验：缺 `id` / `zip` / `sha256` 的条目直接跳过 —— 宁可市场里少一行，
/// 也别让用户点一个注定装不上的东西。`min_api` 高于宿主的也跳过，但会
/// 在返回的错误列表里说清楚是哪个插件要求太新。
pub fn parse_index(text: &str) -> Result<(Vec<Entry>, Vec<String>), String> {
    let raw: RawIndex = serde_json::from_str(text).map_err(|e| format!("索引不是合法 JSON: {e}"))?;
    if raw.api_version > HOST_API {
        return Err(format!(
            "索引要求的 API 版本 {} 比本程序支持的 {} 新，请先更新 ADL",
            raw.api_version, HOST_API
        ));
    }
    let mut out = Vec::new();
    let mut skipped = Vec::new();
    for e in raw.plugins {
        if e.id.is_empty() || e.zip.is_empty() || e.sha256.is_empty() {
            skipped.push(format!(
                "{}：缺少 id / zip / sha256",
                if e.id.is_empty() { "(未命名)" } else { &e.id }
            ));
            continue;
        }
        if e.min_api > HOST_API {
            skipped.push(format!(
                "{}：需要 API {}（本程序是 {}）",
                e.id, e.min_api, HOST_API
            ));
            continue;
        }
        out.push(Entry {
            id: e.id,
            name: if e.name.is_empty() {
                String::new()
            } else {
                e.name
            },
            version: e.version,
            description: e.description,
            zip: e.zip,
            sha256: e.sha256.to_ascii_lowercase(),
            size_mb: e.size_mb,
            min_api: e.min_api,
            needs_trusted: e.needs_trusted,
            platforms: e.platforms,
        });
    }
    Ok((out, skipped))
}

/// 拉索引并验签。返回 `(条目, 被跳过的条目说明)`。
///
/// 签名文件放在索引同目录的 `<索引文件名>.sig`（例如 `index.json.sig`），
/// 内容和索引一样是 base64 文本。没提供签名文件的源一律拒绝 —— 允许"无签名
/// 也能装"等于把上面那条硬约束作废。
pub async fn fetch_index(client: &reqwest::Client, url: &str) -> Result<(Vec<Entry>, Vec<String>), String> {
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("连不上插件源: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("插件源返回 HTTP {}", resp.status().as_u16()));
    }
    let text = resp.text().await.map_err(|e| format!("读取索引失败: {e}"))?;

    let sig_url = format!("{url}.sig");
    let sig_resp = client
        .get(&sig_url)
        .send()
        .await
        .map_err(|e| format!("连不上索引签名 {sig_url}: {e}"))?;
    if !sig_resp.status().is_success() {
        return Err(format!(
            "插件源没有提供索引签名（{sig_url} 返回 HTTP {}）。\
             未签名的清单不装，请让源维护者签名后再试。",
            sig_resp.status().as_u16()
        ));
    }
    let sig = sig_resp
        .text()
        .await
        .map_err(|e| format!("读取索引签名失败: {e}"))?;
    verify_index_signature(&text, &sig)?;

    parse_index(&text)
}

/// 装一个市场条目时发回界面的消息。
///
/// 用户 m30744：「还有就是插件市场的下载进度，安装进度，与验证进度」——
/// 媒体插件那个包 29 MB，原来界面上只有一句「安装中…」，看不出是在下载、
/// 在校验、还是在解包。
pub enum MarketMsg {
    /// 正在下载：已收 `got` 字节，总共 `total`（0 = 服务器没给长度）。
    Download { got: u64, total: u64 },
    /// 字节收齐了，正在算 sha256 和索引里的哈希比对。
    Verifying,
    /// 校验通过，正在解包写盘。
    Installing,
    /// 结束（Ok = 插件 id）。
    Done(Result<String, String>),
}

/// 下载 → 校验 → 解包。成功返回插件的 `id`。
///
/// 中间那个 zip 落在 `app_data/cache/<id>-<version>.zip`，`install_zip` 装完
/// 自己会把它删掉；校验失败则由这里负责清理，免得盘上留一堆下坏了的包。
///
/// `on` 会按阶段被调用多次，供界面画进度；下载阶段走分片引擎。
pub async fn download_and_install(
    gui: &Arc<Gui>,
    entry: &Entry,
    root: &std::path::Path,
    mirrors: &[String],
    on: Arc<std::sync::Mutex<dyn FnMut(MarketMsg) + Send>>,
) -> Result<String, String> {
    // 界面已经把按钮灰掉了，这里再挡一道：`download_and_install` 还有
    // 「命令行 / 以后别的入口」会调，29 MB 下完才被解包拒绝太浪费
    // （用户 m54865「mac 还是可以下载 win 的插件」）。
    // `install_zip` 里还有一道按**包内 manifest** 判的闸，两道都要。
    if !entry.platform_ok() {
        return Err(format!(
            "「{}」只提供了 {} 的版本，装在这台机器上用不了。",
            if entry.name.is_empty() {
                entry.id.as_str()
            } else {
                entry.name.as_str()
            },
            entry.platforms.join(" / ")
        ));
    }
    let cache = cache_dir();
    std::fs::create_dir_all(&cache).map_err(|e| format!("建缓存目录失败: {e}"))?;
    let safe_id: String = entry
        .id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' { c } else { '_' })
        .collect();
    let zip_path = cache.join(format!("{safe_id}-{}.zip", entry.version));

    // 先试镜像，最后直连。
    //
    // 用户 m30744 之后实测：直连 GitHub 下这个 29 MB 的包只有 ~12 KB/s，
    // 界面上进度条 95 秒才走到 11%。而 `update.rs` 里那套镜像早就验证过
    // 5 MB/s，没道理让市场还傻等。
    //
    // 为什么这里敢走镜像：`entry.sha256` 来自**已经验签的** `index.json`
    // （见 `fetch_index`，ed25519 签过），不是明文，也不是镜像给的。
    // 所以镜像能改字节但改不了哈希，对不上就丢弃换下一个源。
    let mut cands: Vec<(String, &'static str)> = mirrors
        .iter()
        .filter_map(|p| crate::update::mirror_url(p, &entry.zip).map(|u| (u, "镜像")))
        .collect();
    // 镜像按当下实测延迟重排：可用性每天在变，写死顺序常常先撞上最慢的那个
    // （实测同一天 ghfast.top 0.41 MB/s、gh-proxy.com 0.08、ghproxy.net 502）。
    if cands.len() > 1 {
        if let Ok(c) = market_client(gui) {
            cands = crate::update::rank_by_latency(&c, cands).await;
        }
    }
    cands.push((entry.zip.clone(), "直连"));

    // 用下载引擎（分片 + 多连接）来拿这个包。
    //
    // 原来这里是一条 `client.get(url)` 流式收，用户 m42685 报「镜像源没加速」。
    // 实测同一个 ghfast.top 镜像：单连接 0.02 MB/s，16 连接 2.16 MB/s ——
    // 镜像限的是**每条连接**的速，单连接换多少个镜像都没用。
    let mut last_err = String::new();
    let mut engine_out: Option<adl_core::DownloadResult> = None;
    for (url, via) in &cands {
        let name = zip_path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "plugin.zip".to_string());
        let sink = {
            let out = Arc::clone(&on);
            Arc::new(std::sync::Mutex::new(move |got: u64, total: u64| {
                if let Ok(mut f) = out.lock() {
                    (*f)(MarketMsg::Download { got, total });
                }
            }))
        };
        let out = crate::update::fetch_with_engine(gui, url, &cache, &name, sink).await;
        match out {
            Ok(r) => {
                // 引擎会把半成品按同名覆盖（restart），落盘路径一般就等于 zip_path；
                // 万一它加了序号，挪回来，后面的解包和删除都按 zip_path 走。
                if r.path != zip_path {
                    let _ = std::fs::remove_file(&zip_path);
                    if let Err(e) = std::fs::rename(&r.path, &zip_path) {
                        last_err = format!("{via}整理插件包失败: {e}");
                        continue;
                    }
                }
                engine_out = Some(r);
                break;
            }
            Err(e) => last_err = format!("{via}下载失败: {e}"),
        }
    }
    let got_result = engine_out.ok_or_else(|| format!("插件包取不到：{last_err}"))?;

    // 校验在解包之前。哈希不对说明包被换过（或者下坏了），两种都不能装。
    // 引擎已经算过一遍 sha256，直接用，省掉再读 30 MB。
    if let Ok(mut f) = on.lock() { (*f)(MarketMsg::Verifying); }
    let got_hash = got_result.sha256.clone();
    if !got_hash.eq_ignore_ascii_case(&entry.sha256) {
        let _ = std::fs::remove_file(&zip_path);
        return Err(format!(
            "插件包校验失败（期望 {}…，实际 {}…），已丢弃",
            &entry.sha256.chars().take(12).collect::<String>(),
            &got_hash.chars().take(12).collect::<String>()
        ));
    }
    if let Ok(mut f) = on.lock() { (*f)(MarketMsg::Installing); }
    match crate::install::install_zip(&zip_path, root) {
        Ok(inst) => Ok(inst.id),
        Err(e) => {
            let _ = std::fs::remove_file(&zip_path);
            Err(e)
        }
    }
}

/// 下载插件包用的缓存目录（`data/cache`，见 `adl_app::config::app_data_dir`）。
///
/// 不能用 `std::env::temp_dir()`：本机受限令牌下 Rust 进程对 `%TEMP%` 是
/// 拒绝访问的（`os error 5`），这一点在单测里已经踩过。
fn cache_dir() -> PathBuf {
    adl_app::config::app_data_dir().join("cache")
}

// ───────────────────────── 与界面的接线 ─────────────────────────
//
// 网络全部丢在 tokio 上跑，UI 只从 channel 取结果。为什么连"拉索引"也要
// 丢线程：reqwest 的第一次 TLS 握手在本机能到几百毫秒，同步写在 `fn ui`
// 里就是肉眼可见的卡顿。

use std::sync::mpsc::Receiver;
use std::sync::Arc;

use crate::Gui;

/// 按当前配置造一个给市场用的 client（跟下载走同一套 UA/代理/HTTP1 选择）。
fn market_client(gui: &Arc<Gui>) -> Result<reqwest::Client, String> {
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

/// 后台拉索引，结果从返回的 channel 里取。
pub fn start_fetch(gui: &Arc<Gui>, url: String) -> Receiver<Result<(Vec<Entry>, Vec<String>), String>> {
    let (tx, rx) = std::sync::mpsc::channel();
    // 两个 Arc：一个用来拿 runtime（`spawn` 会借它），一个 move 进任务里读配置。
    let rt_gui = Arc::clone(gui);
    let cfg_gui = Arc::clone(gui);
    rt_gui.rt.spawn(async move {
        let out = match market_client(&cfg_gui) {
            Ok(client) => fetch_index(&client, &url).await,
            Err(e) => Err(e),
        };
        let _ = tx.send(out);
    });
    rx
}

/// 后台装某个市场条目（下载 + 校验 + 解包），成功时回插件 id。
///
/// 进度走 `MarketMsg`：下载百分比 / 开始校验 / 开始解包 / 结束。
pub fn start_install(
    gui: &Arc<Gui>,
    entry: Entry,
    root: PathBuf,
) -> Receiver<MarketMsg> {
    let (tx, rx) = std::sync::mpsc::channel();
    let rt_gui = Arc::clone(gui);
    let cfg_gui = Arc::clone(gui);
    rt_gui.rt.spawn(async move {
        let tx_p = tx.clone();
        let on: Arc<std::sync::Mutex<dyn FnMut(MarketMsg) + Send>> =
            Arc::new(std::sync::Mutex::new(move |m: MarketMsg| {
                // 终值只由下面那条 `tx.send` 发，免得 UI 收到两条 Done。
                if matches!(m, MarketMsg::Done(_)) {
                    return;
                }
                let _ = tx_p.send(m);
            }));
        let out = match market_client(&cfg_gui) {
            Ok(_client) => {
                let mirrors = {
                    let cfg = cfg_gui.cfg.lock().unwrap();
                    cfg.mirror_prefixes_or(crate::update::MIRRORS)
                };
                download_and_install(&cfg_gui, &entry, &root, &mirrors, on).await
            }
            Err(e) => Err(e),
        };
        let _ = tx.send(MarketMsg::Done(out));
    });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_index_and_skips_incomplete() {
        let text = r#"{
            "api_version": 1,
            "plugins": [
                {"id":"a.b","name":"甲","version":"1.0.0","description":"d",
                 "zip":"https://x/a.zip","sha256":"ABC","size_mb":1.5},
                {"id":"","name":"坏","version":"1.0.0","zip":"u","sha256":"h"},
                {"id":"c.d","version":"2.0.0","zip":"https://x/c.zip","sha256":"def",
                 "min_api": 99}
            ]
        }"#;
        let (entries, skipped) = parse_index(text).expect("parse");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, "a.b");
        // 哈希统一按小写比较，索引里写大写也能对上。
        assert_eq!(entries[0].sha256, "abc");
        assert_eq!(skipped.len(), 2);
        assert!(skipped[1].contains("99"));
    }

    #[test]
    fn rejects_newer_index() {
        let err = parse_index(r#"{"api_version":9,"plugins":[]}"#).unwrap_err();
        assert!(err.contains("比本程序支持的"), "{err}");
    }

    /// 签名校验的三条硬边界：对的通过、改一个字就失败、空签名失败。
    #[test]
    fn index_signature_roundtrip() {
        // 固定的测试密钥对（不是线上那把）。签名由 node 的
        // `crypto.generateKeyPairSync("ed25519")` + `crypto.sign` 生成。
        const PUB: &str = "jhauwco/KaVjWpXdN/tZ/F+0p5gkYvdLrABlK/iIMoo=";
        const TEXT: &str = r#"{"api_version":1,"plugins":[]}"#;
        const SIG: &str =
            "594s5rzgiDdCeL8UPrRr1teonDwMc+WvRDTT9qWveA7vnS4MnmtDFMxx61iXLjhbQlJjLgMs31n9tjBKyKPODg==";
        assert!(verify_with(PUB, TEXT, SIG).is_ok());
        // 内容被改一个字节 → 必须失败
        let tampered = TEXT.replace("1", "2");
        assert!(verify_with(PUB, &tampered, SIG).is_err());
        // 换一把公钥 → 失败（防止"签名其实没校验"的假绿）
        let other = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
        assert!(verify_with(other, TEXT, SIG).is_err());
        // 垃圾输入不 panic
        assert!(verify_with(PUB, TEXT, "not-base64!!").is_err());
        assert!(verify_with("short", TEXT, SIG).is_err());
    }
}
