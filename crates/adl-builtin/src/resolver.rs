//! 内置「视频站解析」引擎（原 `com.kralisxc.site-resolver` 的 Rust 原生版）。
//!
//! 它调用的是视频站自己的公开接口，不使用任何第三方解析服务：
//! `api.bilibili.com/x/web-interface/view` 拿标题与 cid，
//! `/x/player/playurl` 拿 DASH 音视频分轨，再由本机直连探测 CDN 是否支持
//! Range。登录 Cookie 只来自浏览器扩展在用户点击按钮后带来的同域数据。
//!
//! 站点表用 `sites()` 暴露给 `/bridge`；因为它是随包内置的固定能力，不经过
//! QuickJS、不需要安装或开启插件。旧的外部同名站点插件即使还在，也会在
//! `GuiHooks::sites()` 里被内置条目去重覆盖。

use serde_json::{json, Value};
use std::time::Duration;

pub const ID: &str = "com.adl.site-resolver";
pub const ACTION: &str = "resolve-media";

/// 给浏览器扩展的站点表（结构同原插件 `[[ui.sites]]`，多一个 `plugin` 字段）。
pub fn sites() -> Vec<Value> {
    vec![json!({
        "plugin": ID,
        "id": "mse",
        "name": "视频页",
        "host": "bilibili.com",
        // 扩展 content.js/background.js 读的是 camelCase 的 videoPath；
        // 写成 snake_case 会让 pageHit() 认不出视频号，按钮永远不出现。
        "videoPath": "/video/(BV[0-9A-Za-z]+)",
        "api": "https://api.bilibili.com",
        "referer": "https://www.bilibili.com/",
        "bar": [".bpx-player-control-bottom-right", ".bpx-player-control-bottom"],
        "before": [".bpx-player-ctrl-pip", ".bpx-player-ctrl-web", ".bpx-player-ctrl-full"],
        "action": ACTION,
    })]
}

/// 统一入口：永远返回 `{ok:true,...}` 或 `{ok:false,error}`，不把异常抛给界面。
pub async fn resolve(payload: &Value) -> Value {
    match resolve_inner(payload).await {
        Ok(v) => v,
        Err(e) => json!({ "ok": false, "error": e }),
    }
}

#[derive(Clone)]
struct Ctx {
    client: reqwest::Client,
    referer: String,
    cookies: String,
}

#[derive(Debug, Clone)]
struct Track {
    url: String,
    id: i64,
    codecs: String,
    width: u64,
    height: u64,
    bandwidth: u64,
}

fn codec_rank(codecs: &str) -> u8 {
    let s = codecs.to_ascii_lowercase();
    if s.starts_with("avc1") {
        0
    } else if s.starts_with("hev1") || s.starts_with("hvc1") {
        1
    } else if s.starts_with("av01") {
        2
    } else {
        3
    }
}

fn pick_track(list: &[Value]) -> Option<Track> {
    let mut rows: Vec<Track> = list
        .iter()
        .filter_map(|x| {
            let url = x
                .get("baseUrl")
                .or_else(|| x.get("base_url"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if url.is_empty() {
                return None;
            }
            let num = |k: &str| {
                x.get(k)
                    .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse::<u64>().ok()))
                    .unwrap_or(0)
            };
            Some(Track {
                url,
                id: x.get("id").and_then(Value::as_i64).unwrap_or(0),
                codecs: x
                    .get("codecs")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                width: num("width"),
                height: num("height"),
                bandwidth: num("bandwidth"),
            })
        })
        .collect();
    if rows.is_empty() {
        return None;
    }
    // 同画质优先 H.264（兼容性最好），再 AV1 最后，最后才看带宽。
    rows.sort_by(|a, b| {
        b.id.cmp(&a.id)
            .then_with(|| codec_rank(&a.codecs).cmp(&codec_rank(&b.codecs)))
            .then_with(|| b.bandwidth.cmp(&a.bandwidth))
    });
    rows.into_iter().next()
}

/// 文件名清洗：替换 Windows 非法字符、折叠换行/空白、最多 120 字符。
fn safe_name(s: &str) -> String {
    let mut out = String::new();
    let mut last_space = false;
    for ch in s.chars() {
        let mapped = match ch {
            '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            '\r' | '\n' | '\t' | ' ' => ' ',
            other => other,
        };
        if mapped == ' ' {
            if !last_space && !out.is_empty() {
                out.push(' ');
            }
            last_space = true;
        } else {
            out.push(mapped);
            last_space = false;
        }
    }
    out.trim().chars().take(120).collect()
}

async fn api_json(ctx: &Ctx, url: &str) -> Result<Value, String> {
    let mut req = ctx
        .client
        .get(url)
        .timeout(Duration::from_secs(15))
        .header("Referer", &ctx.referer)
        .header("Accept", "application/json, text/plain, */*");
    if !ctx.cookies.is_empty() {
        req = req.header("Cookie", &ctx.cookies);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("接口没调通：{}", short_err(&e)))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("接口返回 HTTP {}", status.as_u16()));
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("接口响应读取失败：{}", short_err(&e)))?;
    if bytes.len() > 4 * 1024 * 1024 {
        return Err("接口返回内容过大".to_string());
    }
    let j: Value =
        serde_json::from_slice(&bytes).map_err(|_| "接口返回的不是 JSON".to_string())?;
    if let Some(code) = j.get("code").and_then(Value::as_i64) {
        if code != 0 {
            let msg = j
                .get("message")
                .and_then(Value::as_str)
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("code {code}"));
            return Err(format!("接口拒绝了：{msg}"));
        }
    }
    Ok(j.get("data").cloned().unwrap_or(Value::Null))
}

fn short_err(e: &reqwest::Error) -> String {
    let s = e.to_string();
    s.chars().take(160).collect()
}

async fn probe_at(ctx: &Ctx, url: &str, start: u64) -> u16 {
    let req = ctx
        .client
        .get(url)
        .timeout(Duration::from_secs(8))
        .header("Referer", &ctx.referer)
        .header("Range", format!("bytes={}-{}", start, start + 1));
    // 只关心状态码，不读正文：CDN 忽略 Range 时正文可能是整份视频。
    match req.send().await {
        Ok(resp) => resp.status().as_u16(),
        Err(_) => 0,
    }
}

async fn probe_track(ctx: &Ctx, url: &str) -> u16 {
    let first = probe_at(ctx, url, 1_048_576).await;
    if first != 206 {
        return first;
    }
    let second = probe_at(ctx, url, 8_388_608).await;
    if second == 416 {
        206
    } else {
        second
    }
}

async fn resolve_inner(payload: &Value) -> Result<Value, String> {
    let site = payload.get("site").and_then(Value::as_str).unwrap_or("");
    if site != "mse" {
        return Err(format!("内置解析引擎暂不认识站点：{site}"));
    }
    let vid = payload.get("vid").and_then(Value::as_str).unwrap_or("").trim();
    if vid.is_empty() {
        return Err("没拿到视频号".to_string());
    }
    if !vid
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err("视频号格式不对".to_string());
    }
    let referer = payload
        .get("referer")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("https://www.bilibili.com/")
        .to_string();
    let ua = payload
        .get("userAgent")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(crate::BROWSER_UA)
        .to_string();
    let cookies = payload
        .get("cookies")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let client = adl_core::http::build_client(&ua, false, None)
        .map_err(|e| format!("HTTP 客户端初始化失败：{e}"))?;
    let ctx = Ctx {
        client,
        referer,
        cookies,
    };
    let api_base = "https://api.bilibili.com";

    let mut view_url = format!("{api_base}/x/web-interface/view?bvid={vid}");
    let view = api_json(&ctx, &view_url).await?;
    let mut cid = view.get("cid").and_then(Value::as_u64).unwrap_or(0);
    if cid == 0 {
        cid = view
            .get("pages")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(|p| p.get("cid"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
    }
    if cid == 0 {
        return Err("这个视频没有拿到分 P 编号（可能已下架或需要登录）".to_string());
    }
    let title = safe_name(
        view.get("title")
            .and_then(Value::as_str)
            .unwrap_or(vid),
    );

    let mut best_video: Option<Track> = None;
    let mut best_audio: Option<Track> = None;
    let mut last_err = String::new();
    for i in 0..10 {
        if best_video.is_some() && best_audio.is_some() {
            break;
        }
        view_url = format!(
            "{api_base}/x/player/playurl?bvid={vid}&cid={cid}&qn=127&fnval=4048&fourk=1&platform=pc"
        );
        let play = api_json(&ctx, &view_url).await?;
        let dash = play.get("dash");
        let videos = dash
            .and_then(|d| d.get("video"))
            .and_then(Value::as_array);
        if best_video.is_none() {
            if let Some(v) = videos.and_then(|a| pick_track(a)) {
                if probe_track(&ctx, &v.url).await == 206 {
                    best_video = Some(v);
                }
            }
        }
        if best_audio.is_none() {
            if let Some(a) = dash
                .and_then(|d| d.get("audio"))
                .and_then(Value::as_array)
                .and_then(|a| pick_track(a))
            {
                if probe_at(&ctx, &a.url, 1_048_576).await > 0 {
                    best_audio = Some(a);
                }
            }
        }
        if best_video.is_some() && best_audio.is_some() {
            break;
        }
        if videos.map(|v| v.is_empty()).unwrap_or(true) {
            return Err(
                "这个视频没有给出可下载的分轨地址（可能需要登录或受地区限制）".to_string(),
            );
        }
        last_err = format!("CDN 节点都连不上（已试 {} 个）", i + 1);
    }
    let video = best_video.ok_or_else(|| {
        if last_err.is_empty() {
            "拿不到能用的视频地址".to_string()
        } else {
            last_err
        }
    })?;
    let audio = best_audio.map(|a| a.url).unwrap_or_default();
    Ok(json!({
        "ok": true,
        "url": video.url,
        "audio": audio,
        "out": format!("{title}.mp4"),
        "quality": format!("{}x{}", video.width, video.height),
        "referer": ctx.referer,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_site_is_bilibili_video_page() {
        let s = &sites()[0];
        assert_eq!(s["plugin"], ID);
        assert_eq!(s["id"], "mse");
        assert_eq!(s["host"], "bilibili.com");
        assert_eq!(s["videoPath"], "/video/(BV[0-9A-Za-z]+)");
        assert!(s.get("video_path").is_none());
        assert_eq!(s["api"], "https://api.bilibili.com");
        assert_eq!(s["action"], ACTION);
    }

    #[test]
    fn pick_track_prefers_quality_then_h264_then_bandwidth() {
        let list = vec![
            json!({"baseUrl":"av1","id":80,"codecs":"av01.0.08M.08","width":1920,"height":1080,"bandwidth":9000}),
            json!({"base_url":"h265","id":80,"codecs":"hev1.1.6","width":1920,"height":1080,"bandwidth":5000}),
            json!({"baseUrl":"h264-low","id":80,"codecs":"avc1.640028","width":1920,"height":1080,"bandwidth":3000}),
            json!({"baseUrl":"h264-high","id":80,"codecs":"avc1.640028","width":1920,"height":1080,"bandwidth":4000}),
            json!({"baseUrl":"4k","id":120,"codecs":"av01.0.08M.08","width":3840,"height":2160,"bandwidth":12000}),
            json!({"baseUrl":"","id":127,"codecs":"avc1","width":7680,"height":4320,"bandwidth":20000}),
        ];
        let t = pick_track(&list).unwrap();
        assert_eq!(t.url, "4k", "高画质优先，缺 URL 的候选应过滤掉");
        let same = &list[..4];
        assert_eq!(pick_track(same).unwrap().url, "h264-high");
    }

    #[test]
    fn safe_name_matches_resolver_filename_rules() {
        assert_eq!(safe_name("  测试/视频: A?  B*  "), "测试_视频_ A_ B_");
        assert_eq!(safe_name("x".repeat(200).as_str()).chars().count(), 120);
        assert_eq!(safe_name("a\tb\nc"), "a b c");
    }

    #[test]
    fn unknown_site_does_not_touch_network() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let out = rt.block_on(resolve(&json!({"site":"unknown","vid":"BV1xx"})));
        assert_eq!(out["ok"], false);
        assert!(out["error"].as_str().unwrap().contains("暂不认识"));
    }

    /// 需要真实外网；默认忽略，用来人工核对公开接口字段有没有变。
    #[tokio::test]
    #[ignore = "needs live bilibili network"]
    async fn live_resolves_public_video_via_official_api() {
        let out = resolve(&json!({
            "site": "mse",
            "vid": "BV1GJ411x7h7",
            "cookies": "",
            "referer": "https://www.bilibili.com/video/BV1GJ411x7h7/",
            "userAgent": crate::BROWSER_UA
        }))
        .await;
        eprintln!("live resolver result: {}", &out.to_string().chars().take(600).collect::<String>());
        assert_eq!(out["ok"], true, "{}", out);
        assert!(out["url"].as_str().unwrap().starts_with("http"));
        assert!(out["out"].as_str().unwrap().ends_with(".mp4"));
    }
}
