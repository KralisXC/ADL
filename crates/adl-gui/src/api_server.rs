//! 本地 HTTP API —— 供浏览器扩展把下载转交给 ADL（M6）。
//!
//! 安全模型（缺一即漏洞）：
//!   1. 只绑 127.0.0.1，外部网络不可达；
//!   2. 会改变状态的接口（/add /probe /check /notify）必须带正确 token；
//!   3. 校验 Origin：空（MV3 Service Worker 直发不带 Origin）或 chrome-extension://
//!      / moz-extension:// 才放行；普通网页无法省略 Origin，因此拿不到 token、也调不动。
//!
//! 只读的 `/ping` `/bridge` 不要 token：扩展刚启动、ADL 刚被拉起时还不知道
//! token，但那时候正需要这两个接口来"问地址、问配置"。
//!
//! 注意：token 由 `/auto-token` 下发给扩展，该接口同样做 Origin 校验。

use crate::{add_task, gui_snapshot, Gui};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

pub const DEFAULT_PORT: u16 = 17800;

/// `/bridge` 的接口版本。扩展拿这个判断自己还能不能用，
/// 将来协议不兼容时加一，扩展发现版本过大就只保留"浏览器原生下载"。
pub const BRIDGE_API: u32 = 1;

fn gen_token() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut a = std::collections::hash_map::RandomState::new().build_hasher();
    a.write_u128(now);
    a.write_u32(std::process::id());
    let mut b = std::collections::hash_map::RandomState::new().build_hasher();
    b.write_u128(now ^ 0x9e37_79b9_7f4a_7c15);
    b.write_u64(0xdead_beef_cafe_babe);
    format!("{:016x}{:016x}", a.finish(), b.finish())
}

/// `/bridge` 里报给扩展的那几项配置快照。
///
/// 单独拷一份而不是每次请求都读 `gui.cfg`：扩展问 bridge 是热路径（每次
/// 下载都会问），而 `cfg` 是 Mutex，没必要为几个 bool 去抢锁。
#[derive(Clone)]
struct BridgeCfg {
    real_port: u16,
    send_cookies: bool,
    min_mb: u64,
    notify_fail: bool,
    allow_launch: bool,
    /// 接管时先弹「新建下载」让人确认，而不是静默在后台开跑。
    confirm_first: bool,
}

/// 启动 API 服务，返回实际监听端口。
///
/// 端口自动选（用户 m26072：「本地接口的话就自动吧，不用让人调了」）：
/// 从首选端口（默认 17800）开始往上找，第一个能绑上的就用。这样哪怕
/// 17800 被别的程序占着（本机就常被另一个 aria2 前端占着），接管也不会
/// 直接失效 —— 扩展问 `/bridge` 拿到的是真实端口。
///
/// 同时只要实际端口不是 17800，还会在 17800 上再绑一个"发现端口"：
/// 扩展是硬编码往 17800 问的，用户/扩展都不知道真实端口时靠它问出来。
/// 两个端口共用同一套 handler，只有 `/bridge` 里报的 `port` 可能不同。
pub fn start(gui: Arc<Gui>, port: u16) -> std::io::Result<u16> {
    let (listener, actual) = bind_auto(port)?;
    let token = Arc::new(gen_token());
    let bridge = {
        let cfg = gui.cfg.lock().unwrap();
        BridgeCfg {
            real_port: actual,
            send_cookies: cfg.browser_send_cookies,
            min_mb: cfg.browser_min_mb,
            notify_fail: cfg.browser_notify_fail,
            allow_launch: cfg.browser_allow_launch,
            confirm_first: cfg.browser_confirm_first,
        }
    };
    spawn_listener(listener, gui.clone(), token.clone(), bridge.clone());
    if actual != DEFAULT_PORT {
        match TcpListener::bind(("127.0.0.1", DEFAULT_PORT)) {
            Ok(alias) => spawn_listener(alias, gui.clone(), token.clone(), bridge),
            // 端口被别的程序占了不算致命：用户手动把扩展指到真实端口也能用。
            Err(e) => {
                eprintln!("[api] {DEFAULT_PORT} 上暂时绑不上（{e}），后台继续等它空出来");
                watch_discovery_port(gui, token, bridge);
            }
        }
    }
    Ok(actual)
}

/// 在发现端口（17800）上守着：先试一次，绑不上就反复重试，直到它空出来。
///
/// 为什么不能"绑不上就算了"（用户 m43876）：
///
/// 托盘「退出并重启」时，旧进程还没走完退出流程，新进程就已经起来了
/// —— `boot::restart_self` 为了让新进程别把自己当"第二个实例"，会**提前
/// 放开单实例锁**。于是新进程立刻拿到锁、立刻绑端口，而这一刻 17800 还
/// 握在旧进程手里 → 顺延到 17801，连发现端口也绑不上。等旧进程真退出了，
/// 17800 才空出来，可这时候没人再去绑它了。
///
/// 扩展找 ADL 只会问两个端口：它自己记着的那个、和 17800（`DISCOVER_PORT`）。
/// 17800 上没人应声 = 它认为 ADL 没开 → 走 native messaging 去"拉起" →
/// 结果拉起的是那个正在运行的实例、只把主窗口提到前面。用户看到的就是
/// 「点了下载没反应，只有下载器被置顶，没有新建下载窗」，再重启一次又好了
/// （那次 17800 本来就空着）。
///
/// 还有一层：Windows 上只要这个端口还有 TIME_WAIT 的已连接套接字，重新
/// bind 就会失败（std 没给监听套接字设 SO_REUSEADDR），而扩展每次接管都会
/// 留一条连接 —— 所以重启后头几秒绑不上是常态，更要重试而不是放弃。
fn watch_discovery_port(gui: Arc<Gui>, token: Arc<String>, bridge: BridgeCfg) {
    const RETRY: std::time::Duration = std::time::Duration::from_millis(200);
    const PATIENCE: std::time::Duration = std::time::Duration::from_secs(60);
    let _ = thread::Builder::new()
        .name("adl-api-discovery".into())
        .spawn(move || {
            let deadline = std::time::Instant::now() + PATIENCE;
            loop {
                match TcpListener::bind(("127.0.0.1", DEFAULT_PORT)) {
                    Ok(l) => {
                        eprintln!("[api] {DEFAULT_PORT} 空出来了，发现端口已就位");
                        spawn_listener(l, gui, token, bridge);
                        return;
                    }
                    Err(e) => {
                        if std::time::Instant::now() >= deadline {
                            eprintln!(
                                "[api] 等了 {} 秒 {DEFAULT_PORT} 仍被占用（{e}），扩展需要手动填端口",
                                PATIENCE.as_secs()
                            );
                            return;
                        }
                        thread::sleep(RETRY);
                    }
                }
            }
        });
}

/// 从 `preferred` 往上最多试 `PORT_TRIES` 个端口，返回第一个绑成功的监听器。
///
/// 只往一个方向试、且范围很小：端口号是给人看的，扫太大一片反而让
/// "到底听在哪个端口"变得不可预测；20 个足够躲开常见的端口冲突。
fn bind_auto(preferred: u16) -> std::io::Result<(TcpListener, u16)> {
    const PORT_TRIES: u16 = 20;
    let mut last = None;
    for off in 0..PORT_TRIES {
        let Some(p) = preferred.checked_add(off) else {
            break;
        };
        match TcpListener::bind(("127.0.0.1", p)) {
            Ok(l) => {
                let actual = l.local_addr()?.port();
                return Ok((l, actual));
            }
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::AddrNotAvailable, "没有可用端口")
    }))
}

fn spawn_listener(
    listener: TcpListener,
    gui: Arc<Gui>,
    token: Arc<String>,
    bridge: BridgeCfg,
) {
    let _ = thread::Builder::new()
        .name("adl-api".into())
        .spawn(move || {
            for stream in listener.incoming() {
                match stream {
                    Ok(s) => {
                        let g = gui.clone();
                        let t = token.clone();
                        let b = bridge.clone();
                        let _ = thread::Builder::new()
                            .name("adl-api-conn".into())
                            .spawn(move || {
                                let _ = handle_conn(s, &g, &t, &b);
                            });
                    }
                    Err(_) => continue,
                }
            }
        });
}

struct Req {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

fn find_sub(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn read_req(stream: &mut TcpStream) -> std::io::Result<Req> {
    stream.set_read_timeout(Some(std::time::Duration::from_secs(10)))?;
    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 8192];
    loop {
        let n = stream.read(&mut tmp)?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_sub(&buf, b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..pos]).to_string();
            let mut lines = head.split("\r\n");
            let first = lines.next().unwrap_or("");
            let mut parts = first.split_whitespace();
            let method = parts.next().unwrap_or("").to_string();
            let raw_target = parts.next().unwrap_or("/").to_string();
            let (path, query) = parse_target(&raw_target);
            let mut headers = HashMap::new();
            for line in lines {
                if let Some((k, v)) = line.split_once(':') {
                    headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                }
            }
            let clen: usize = headers
                .get("content-length")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            let need = pos + 4 + clen;
            while buf.len() < need {
                let n = stream.read(&mut tmp)?;
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            let body = buf[pos + 4..].to_vec();
            return Ok(Req { method, path, query, headers, body });
        }
        if buf.len() > 1 << 20 {
            break;
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "bad request",
    ))
}

fn parse_target(target: &str) -> (String, HashMap<String, String>) {
    let mut q = HashMap::new();
    let (path, qs) = match target.split_once('?') {
        Some((p, s)) => (p.to_string(), s.to_string()),
        None => (target.to_string(), String::new()),
    };
    for pair in qs.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            q.insert(k.to_string(), v.to_string());
        }
    }
    (path, q)
}

fn origin_allowed(origin: &str) -> bool {
    origin.is_empty()
        || origin.starts_with("chrome-extension://")
        || origin.starts_with("moz-extension://")
}

fn handle_conn(
    mut stream: TcpStream,
    gui: &Arc<Gui>,
    token: &str,
    bridge: &BridgeCfg,
) -> std::io::Result<()> {
    let req = match read_req(&mut stream) {
        Ok(r) => r,
        Err(_) => return Ok(()),
    };
    let origin = req.headers.get("origin").cloned().unwrap_or_default();
    let tok = req
        .headers
        .get("x-adl-token")
        .cloned()
        .or_else(|| req.query.get("token").cloned())
        .unwrap_or_default();

    let (status, body): (u16, String) = match (req.method.as_str(), req.path.as_str()) {
        ("OPTIONS", _) => (204, String::new()),
        ("GET", "/ping") => (200, json!({"ok": true, "pong": true}).to_string()),
        // 扩展的"问路"接口：不要 token（ADL 刚被拉起来时扩展还没拿到 token），
        // 但要校验 Origin —— 普通网页拿不到这个响应里的任何敏感信息，
        // 最多知道"这台机器上装了 ADL"。
        ("GET", "/bridge") => {
            if !origin_allowed(&origin) {
                (403, json!({"ok": false, "error": "forbidden origin"}).to_string())
            } else {
                // 站点适配表也一并发下去（用户 m46604：谁来解析站点归插件管）。
                // 扩展据此决定"这个页面认不认、按钮插哪、该找哪个插件要地址"，
                // 于是本体和扩展里都不需要写死任何站点。
                let sites = {
                    let hooks = gui.hooks.lock().unwrap().clone();
                    hooks.sites()
                };
                (
                    200,
                    json!({
                        "ok": true,
                        "api": BRIDGE_API,
                        "version": env!("CARGO_PKG_VERSION"),
                        "port": bridge.real_port,
                        "send_cookies": bridge.send_cookies,
                        "min_mb": bridge.min_mb,
                        "notify_fail": bridge.notify_fail,
                        "allow_launch": bridge.allow_launch,
                        "confirm_first": bridge.confirm_first,
                        "sites": sites,
                    })
                    .to_string(),
                )
            }
        }
        ("GET", "/status") => (
            200,
            json!({
                "ok": true,
                "version": env!("CARGO_PKG_VERSION"),
                "tasks": gui_snapshot(gui),
            })
            .to_string(),
        ),
        ("GET", "/auto-token") => {
            if origin_allowed(&origin) {
                (200, json!({"ok": true, "token": token}).to_string())
            } else {
                (403, json!({"ok": false, "error": "forbidden origin"}).to_string())
            }
        }
        ("POST", "/add") | ("POST", "/probe") | ("POST", "/notify") | ("GET", "/check") => {
            if !origin_allowed(&origin) {
                (403, json!({"ok": false, "error": "forbidden origin"}).to_string())
            } else if tok != token {
                (401, json!({"ok": false, "error": "bad token"}).to_string())
            } else if req.path == "/check" {
                (200, json!({"ok": true}).to_string())
            } else if req.path == "/notify" {
                // 扩展接管失败（连不上、ADL 太旧、参数被拒）时让桌面端弹一条
                // 消息，而不是只在扩展的 console 里 warn —— 用户根本看不到
                // console。`cfg.browser_notify_fail` 关掉时静默丢弃。
                let v: Value = serde_json::from_slice(&req.body).unwrap_or_else(|_| json!({}));
                let msg = v.get("message").and_then(|x| x.as_str()).unwrap_or("");
                let err = v.get("error").and_then(|x| x.as_bool()).unwrap_or(true);
                if bridge.notify_fail && !msg.is_empty() {
                    crate::push_notice(
                        gui,
                        if err {
                            crate::notice::Level::Warn
                        } else {
                            crate::notice::Level::Info
                        },
                        "浏览器接管".to_string(),
                        msg.to_string(),
                    );
                }
                (200, json!({"ok": true}).to_string())
            } else if req.path == "/add" {
                let v: Value = serde_json::from_slice(&req.body).unwrap_or_else(|_| json!({}));
                // `confirm: true` = 只把参数送进「新建下载」弹窗，等人点确认再开始
                // （用户 m24756：「接管下载后没有软件弹出来，而是直接静默下载…
                // 可以弹出一个新建下载，然后获取的数据直接填上去」）。
                //
                // 校验在这里先做一遍：URL 不合法就直接回 400，别让用户点了
                // 浏览器里那条下载、结果桌面端弹出一个填着垃圾地址的表单。
                let confirm = v.get("confirm").and_then(|x| x.as_bool()).unwrap_or(false);
                // `defer: true` = 先开窗占位、地址随后再来（见下面的长注释）。
                let defer = v.get("defer").and_then(|x| x.as_bool()).unwrap_or(false);
                if confirm {
                    let url = v
                        .get("url")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    // 占位 / 收尾失败这两种请求允许地址为空 —— 那正是它们的目的。
                    // 普通请求仍然先卡一道：地址垃圾就别弹一个填着垃圾的表单。
                    let has_note = v
                        .get("note")
                        .and_then(|x| x.as_str())
                        .map(|s| !s.trim().is_empty())
                        .unwrap_or(false);
                    let ok_url = if defer || has_note {
                        url.is_empty() || url.starts_with("http://") || url.starts_with("https://")
                    } else {
                        url.starts_with("http://") || url.starts_with("https://")
                    };
                    // 占位那一包必须带 key，否则解析完那一包接不回同一个窗。
                    let key = v
                        .get("key")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    if defer && key.is_empty() {
                        (
                            400,
                            json!({"ok": false, "error": "占位请求必须带 key"})
                                .to_string(),
                        )
                    } else if !ok_url {
                        (
                            400,
                            json!({"ok": false, "error": format!("不是 http/https 地址：{url}")})
                                .to_string(),
                        )
                    } else {
                        let txt = |k: &str| {
                            v.get(k)
                                .and_then(|x| x.as_str())
                                .unwrap_or("")
                                .trim()
                                .to_string()
                        };
                        // `resolve: { plugin, site, vid, cookies }` —— 扩展自己不知道
                        // 该下哪个地址，把"找谁要"告诉桌面端，由插件去解析。
                        // 用户 m46604 定的分工：站点知识归插件，扩展只认得页面。
                        let resolve = v.get("resolve").filter(|x| x.is_object()).cloned();
                        let ua = txt("user_agent");
                        let referer_in = txt("referer");
                        if let Ok(mut q) = gui.pending_prefill.lock() {
                            q.push(crate::Prefill {
                                url,
                                out: txt("out"),
                                dir: txt("dir"),
                                user_agent: ua.clone(),
                                referer: referer_in.clone(),
                                cookies: txt("cookies"),
                                audio: txt("audio"),
                                key: key.clone(),
                                defer,
                                note: txt("note"),
                            });
                        }
                        // 先把窗摆出来，再让插件慢慢去解析 —— 解析这一步要调接口、
                        // 试 CDN 节点，几秒到十几秒，不能让人对着空屏等（用户
                        // m38046：「为啥点下载视频按钮要等这么久才能弹窗出来呢？
                        // 不能先弹窗再等下载吗？」）。
                        if let Some(spec) = resolve {
                            crate::resolve::spawn_fill(gui.clone(), key, spec, ua);
                        }
                        (200, json!({"ok": true, "pending": true}).to_string())
                    }
                } else {
                    match add_task(gui, &v) {
                        Ok(r) => (200, r.to_string()),
                        Err(e) => (400, json!({"ok": false, "error": e}).to_string()),
                    }
                }
            } else {
                // /probe：最小实现，回显 URL 是否可用（M6 暂不深探）
                let v: Value = serde_json::from_slice(&req.body).unwrap_or_else(|_| json!({}));
                let url = v.get("url").cloned().unwrap_or(Value::Null);
                (200, json!({"ok": true, "url": url}).to_string())
            }
        }
        _ => (404, json!({"ok": false, "error": "not found"}).to_string()),
    };

    write_resp(&mut stream, status, &body, &origin, &req.headers)
}

/// 允许的请求头。
///
/// 原先这里是写死的 `content-type, x-adl-token`，扩展又额外带了
/// `X-ADL-Client`（`background.js:72`）→ 预检时浏览器发现允许列表里没有它，
/// **真实请求根本不发**，扩展侧 `fetch` 直接抛 TypeError。桌面端日志里一片
/// 安静，看起来像"扩展没连上"，实际是 CORS 把请求掐了（用户 m26472）。
///
/// 现在的策略是**以浏览器预检里自报的 `Access-Control-Request-Headers` 为准
/// 原样回显**：浏览器只会问它这次真要发的头，回显必然覆盖；我们额外再兜一个
/// 固定列表，防止某些客户端不发 `Access-Control-Request-Headers`。
fn allow_headers_for(req_headers: &HashMap<String, String>) -> String {
    let mut out: Vec<String> = vec![
        "content-type".into(),
        "x-adl-token".into(),
        "x-adl-client".into(),
    ];
    if let Some(asked) = req_headers.get("access-control-request-headers") {
        for name in asked.split(',') {
            let name = name.trim().to_ascii_lowercase();
            // 只回显合法的头名，避免把请求里的奇怪字节原样塞回响应头
            // （响应头里出现 CR/LF 会被当成头结束，属于注入面）。
            if !name.is_empty()
                && name.len() <= 64
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                && !out.iter().any(|x| *x == name)
            {
                out.push(name);
            }
        }
    }
    out.join(", ")
}

fn write_resp(
    stream: &mut TcpStream,
    status: u16,
    body: &str,
    origin: &str,
    req_headers: &HashMap<String, String>,
) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        _ => "OK",
    };
    let acao = if origin.starts_with("chrome-extension://") || origin.starts_with("moz-extension://")
    {
        origin.to_string()
    } else {
        "*".to_string()
    };
    let allow_headers = allow_headers_for(req_headers);
    let vary = if origin.is_empty() {
        "X-ADL-Client"
    } else {
        // 响应内容/可放行的头都跟着请求走，中间不能缓存成一份。
        "Origin, Access-Control-Request-Headers"
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: application/json; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Access-Control-Allow-Origin: {acao}\r\n\
         Access-Control-Allow-Headers: {allow_headers}\r\n\
         Access-Control-Allow-Methods: GET, POST, OPTIONS\r\n\
         Access-Control-Allow-Private-Network: true\r\n\
         Access-Control-Max-Age: 600\r\n\
         Vary: {vary}\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Connection: close\r\n\r\n",
        body.as_bytes().len()
    );
    stream.write_all(head.as_bytes())?;
    if status != 204 {
        stream.write_all(body.as_bytes())?;
    }
    stream.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hdr(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    /// 用户 m26472：「插件 on 了下载没弹软件的」—— 根因就是允许头列表没带
    /// `x-adl-client`，浏览器把真实请求掐掉。这条测试钉住这个回归。
    #[test]
    fn allow_headers_covers_extension_custom_header() {
        let got = allow_headers_for(&hdr(&[]));
        assert!(got.contains("x-adl-client"), "got: {got}");
        assert!(got.contains("x-adl-token"), "got: {got}");
        assert!(got.contains("content-type"), "got: {got}");
    }

    /// 浏览器预检里自报的头要原样回显（大小写归一），这样扩展以后再加头
    /// 也不用改桌面端。
    #[test]
    fn allow_headers_echoes_preflight_request() {
        let got = allow_headers_for(&hdr(&[("access-control-request-headers", "X-Foo, x-bar")]));
        assert!(got.contains("x-foo"), "got: {got}");
        assert!(got.contains("x-bar"), "got: {got}");
    }

    /// 回显只限合法头名：响应头里混进 CR/LF 会被解析成新的头（注入面）。
    #[test]
    fn allow_headers_rejects_illegal_names() {
        let got = allow_headers_for(&hdr(&[(
            "access-control-request-headers",
            "ok-one, bad\r\nInjected: 1, ," ,
        )]));
        assert!(got.contains("ok-one"), "got: {got}");
        assert!(!got.contains("Injected"), "got: {got}");
        assert!(!got.contains('\r') && !got.contains('\n'), "got: {got:?}");
    }
}
