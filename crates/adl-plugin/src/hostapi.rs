//! 宿主能力（host API）。JS 侧唯一出口是 `__adl_host(op, payloadJson) -> String`。
//!
//! 原则（DESIGN.md §4.6）：**manifest 声明 ≠ 用户授权**。这里同时检查
//! `declared`（manifest 写的）与运行模式（`--safe` / `--trusted`）；
//! 任何越权调用一律返回 `{"ok":false,"error":...}` 并写审计日志。

use crate::manifest::Permissions;
use serde_json::{json, Value};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// 单次放行的登记簿（进程级，重启即清空）。
///
/// 为什么放在全局而不是只留 `HostCtx.granted` 字段：用户点「允许」发生在
/// UI 线程上，那一刻要改的是**已经被加载、正跑在别的线程里**的那份 `HostCtx`；
/// 而且插件重扫（`build_hooks` 重建）会重新 `load_plugin`，新 `HostCtx` 必须
/// 继承刚才的放行，否则用户允许一次、界面刷新一下就又弹。
///
/// 键是插件 id（不是目录），一个 id 一份 `AtomicBool`。
static GRANTS: OnceLock<Mutex<std::collections::HashMap<String, Arc<std::sync::atomic::AtomicBool>>>> =
    OnceLock::new();

/// 宿主加载的插件设置快照（plugin_id -> key -> value）。
///
/// 设置文件由界面进程管理；这里存最近一次成功保存后的值，让插件在动作里
/// `adl.settings.get(key, 默认)` 真能读到用户选项，而不是永远拿到默认值。
/// 仍然只在 Trusted 或用户放行后放行，安全模式读不到。
static SETTINGS_VALUES: OnceLock<Mutex<crate::ui::SettingsValues>> = OnceLock::new();

pub fn set_settings_values(values: crate::ui::SettingsValues) {
    let lock = SETTINGS_VALUES.get_or_init(|| Mutex::new(crate::ui::SettingsValues::new()));
    if let Ok(mut current) = lock.lock() {
        *current = values;
    }
}

fn setting_for(plugin: &str, key: &str) -> Option<String> {
    SETTINGS_VALUES
        .get()
        .and_then(|lock| lock.lock().ok())
        .and_then(|values| values.get(plugin).and_then(|m| m.get(key)).cloned())
}

fn grant_slot(plugin_id: &str) -> Arc<std::sync::atomic::AtomicBool> {
    let map = GRANTS.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    let mut g = match map.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    g.entry(plugin_id.to_string())
        .or_insert_with(|| Arc::new(std::sync::atomic::AtomicBool::new(false)))
        .clone()
}

/// 放行一个插件（用户点了「允许」）。本进程内一直有效。
pub fn grant(plugin_id: &str) {
    grant_slot(plugin_id).store(true, std::sync::atomic::Ordering::Relaxed);
}

/// 收回放行（用户关掉开关、或卸载插件时）。
pub fn revoke(plugin_id: &str) {
    grant_slot(plugin_id).store(false, std::sync::atomic::Ordering::Relaxed);
}

/// 收回**所有**放行。
///
/// 用户把模式从「信任模式」切回「安全模式」时调它（用户 m34668：
/// "信任模式变成安全模式的时候，那些需要信任模式的开关自动关闭且无法使用"）。
/// 光把 `cfg.mode` 改掉不够 —— 之前点过「允许并继续」的插件在 `GRANTS` 里
/// 还留着 `true`，于是转码按钮照样能点、自动转换开关照样能拨，跟安全模式
/// 自相矛盾。用户切回安全模式的意思就是"把刚才那些临时授权都收回去"。
pub fn revoke_all() {
    let Some(map) = GRANTS.get() else {
        return;
    };
    let g = match map.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    for slot in g.values() {
        slot.store(false, std::sync::atomic::Ordering::Relaxed);
    }
}

/// 有没有放过行。界面上要据此显示「已允许」而不是再弹一次。
pub fn is_granted(plugin_id: &str) -> bool {
    grant_slot(plugin_id).load(std::sync::atomic::Ordering::Relaxed)
}

/// 插件主动通知的出口。宿主（GUI）在启动时注册一个回调，把 `notify` 变成
/// 界面上的消息；CLI 不注册，就还退化成写 stderr。
///
/// 用全局而不是 `HostCtx` 字段：插件各自跑在独立线程上，`HostCtx` 在插件加载
/// 时就固定了，而宿主可能比插件晚就绪（GUI 是先建 hooks 再建窗口）。
pub type NotifySink = Arc<dyn Fn(&str, &str, &str) + Send + Sync>;

static NOTIFY_SINK: OnceLock<Mutex<Option<NotifySink>>> = OnceLock::new();

/// 注册插件通知出口（传 `None` 取消）。后注册的覆盖先注册的。
pub fn set_notify_sink(sink: Option<NotifySink>) {
    let slot = NOTIFY_SINK.get_or_init(|| Mutex::new(None));
    if let Ok(mut g) = slot.lock() {
        *g = sink;
    }
}

fn emit_notify(plugin: &str, title: &str, body: &str) -> bool {
    let Some(slot) = NOTIFY_SINK.get() else {
        return false;
    };
    let Ok(g) = slot.lock() else {
        return false;
    };
    match g.as_ref() {
        Some(f) => {
            f(plugin, title, body);
            true
        }
        None => false,
    }
}

/// 外部程序的运行进度出口：`(插件 id, 标题, 0..1 的完成度或负数表示未知, 说明文字)`。
///
/// 为什么需要它：`exec` 是同步阻塞的，ffmpeg 转一个 3.8 MB 的片子要几秒、转
/// 一个 1 GB 的要十几分钟。没有进度的话用户只看到"正在处理"一条消息，既不知道
/// 是在转还是卡死了，也不知道转了多少（用户 m34152 第 2 条）。
///
/// 实现上不碰插件的同步模型：宿主在自己的线程里逐行读子进程输出，把
/// `-progress` 写出的 `out_time_us=` 换算成比例，直接推给界面。
pub type ProgressSink = Arc<dyn Fn(&str, &str, f32, &str) + Send + Sync>;

static PROGRESS_SINK: OnceLock<Mutex<Option<ProgressSink>>> = OnceLock::new();

/// 注册外部程序进度出口（传 `None` 取消）。后注册的覆盖先注册的。
pub fn set_progress_sink(sink: Option<ProgressSink>) {
    let slot = PROGRESS_SINK.get_or_init(|| Mutex::new(None));
    if let Ok(mut g) = slot.lock() {
        *g = sink;
    }
}

fn emit_progress(plugin: &str, title: &str, frac: f32, detail: &str) {
    let Some(slot) = PROGRESS_SINK.get() else {
        return;
    };
    let Ok(g) = slot.lock() else {
        return;
    };
    if let Some(f) = g.as_ref() {
        f(plugin, title, frac, detail);
    }
}

/// 「这个插件的任务结束了」：让界面把它的进度条目清掉。
///
/// 不靠超时是因为成功的转码会停在 100%，超时前那几秒用户会看到一条
/// "100% 但什么都不发生"的条；显式清掉才能让它和结果通知同步消失。
pub fn clear_progress(plugin: &str) {
    let Some(slot) = PROGRESS_SINK.get() else {
        return;
    };
    let Ok(g) = slot.lock() else {
        return;
    };
    if let Some(f) = g.as_ref() {
        // 用 `frac = f32::NAN` 当"请删除这一条"的哨兵：真实的进度永远不会是
        // NaN，调用方（GUI）看到它就 remove 而不是 insert。
        f(plugin, "", f32::NAN, "");
    }
}

/// 运行模式。`safe` 只允许 Observe/Guard 类能力；`trusted` 额外允许网络/文件/设置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Safe,
    Trusted,
}

impl Mode {
    pub fn trusted(self) -> bool {
        matches!(self, Mode::Trusted)
    }
}

#[derive(Debug, Clone)]
pub struct HostCtx {
    pub plugin_id: String,
    /// 插件自己的目录（绝对路径）。插件常要调用随包分发的可执行文件
    /// （比如媒体插件自带的 `bin/ffmpeg.exe`），它没法自己知道装在哪儿。
    pub plugin_dir: String,
    pub declared: Permissions,
    pub mode: Mode,
    /// 单次放行标记（用户 m32088：「必须弹窗确认是用户需要（权限单独放行），
    /// 这样不用信任模式也行」）。
    ///
    /// `mode` 是**加载期**定的（`safe`/`trusted`）改不了；这个标记是进程内的
    /// 运行期开关：用户点一次「允许」就置位，之后同一个插件在本进程内一路放行，
    /// 重启自然失效（用户 m32176 第 4 条：「应用一直开着就弹一次，重新开启
    /// 软件就要重新弹窗」）。
    pub granted: Arc<std::sync::atomic::AtomicBool>,
    pub audit: Arc<Mutex<Vec<String>>>,
}

impl HostCtx {
    pub fn new(plugin_id: String, declared: Permissions, mode: Mode) -> Self {
        let granted = grant_slot(&plugin_id);
        Self {
            plugin_id,
            plugin_dir: String::new(),
            declared,
            mode,
            granted,
            audit: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// 这个插件现在能不能用「要授权」的能力：整机信任模式 **或** 用户放过一次。
    fn allowed(&self) -> bool {
        self.mode.trusted() || self.granted.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// 带上插件目录（由 `load_plugin` 传进来）。
    pub fn with_dir(mut self, dir: &std::path::Path) -> Self {
        self.plugin_dir = dir.display().to_string().replace('\\', "/");
        self
    }

    fn deny(&self, op: &str, why: &str) -> String {
        let line = format!("[plugin:{}] 能力调用被拒绝：{op}（{why}）", self.plugin_id);
        eprintln!("{line}");
        if let Ok(mut a) = self.audit.lock() {
            a.push(line);
        }
        json!({ "ok": false, "error": format!("权限不足: {why}") }).to_string()
    }

    fn ok(&self) -> String {
        json!({ "ok": true }).to_string()
    }
    fn ok_data(&self, data: Value) -> String {
        json!({ "ok": true, "data": data }).to_string()
    }

    /// 唯一入口。
    pub fn respond(&self, op: &str, payload: &str) -> String {
        let p: Value = serde_json::from_str(payload).unwrap_or(Value::Null);
        match op {
            "log" => {
                let msg = p.get("msg").and_then(Value::as_str).unwrap_or("");
                eprintln!("[plugin:{}] {msg}", self.plugin_id);
                self.ok()
            }
            "notify" => {
                if !self.declared.notify {
                    return self.deny(op, "manifest 未声明 notify 权限");
                }
                let title = p.get("title").and_then(Value::as_str).unwrap_or("");
                let body = p.get("body").and_then(Value::as_str).unwrap_or("");
                // 宿主有界面时走界面消息（可翻查），否则退回 stderr。
                if !emit_notify(&self.plugin_id, title, body) {
                    eprintln!("[plugin:{}] 🔔 {title} — {body}", self.plugin_id);
                }
                self.ok()
            }
            "getTask" => {
                // M3 CLI 无任务库；返回空对象，插件应容忍。
                self.ok_data(json!({}))
            }
            "settings.get" => {
                if !self.allowed() {
                    return self.deny(op, "safe 模式不允许读取设置");
                }
                let key = p.get("key").and_then(Value::as_str).unwrap_or("");
                let def = p.get("default").cloned().unwrap_or(Value::Null);
                match setting_for(&self.plugin_id, key) {
                    Some(v) => self.ok_data(Value::String(v)),
                    None => self.ok_data(def),
                }
            }
            "httpGet" => {
                // 插件联网是显式能力：manifest 必须写 `net = true`，且只有
                // 信任模式才放行。safe 模式下即便声明了也一律拒绝（用户
                // m02900 定的"声明 ≠ 授权"）。
                if !self.declared.net {
                    return self.deny(op, "manifest 未声明 net 权限");
                }
                if !self.allowed() {
                    return self.deny(op, "safe 模式不允许联网");
                }
                let url = p.get("url").and_then(Value::as_str).unwrap_or("");
                if url.trim().is_empty() {
                    return json!({ "ok": false, "error": "缺少 url" }).to_string();
                }
                let method = p
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or("GET")
                    .to_ascii_uppercase();
                let body = p.get("body").and_then(Value::as_str).unwrap_or("");
                let mut headers: Vec<(String, String)> = Vec::new();
                if let Some(h) = p.get("headers").and_then(Value::as_object) {
                    for (k, v) in h {
                        if let Some(v) = v.as_str() {
                            headers.push((k.clone(), v.to_string()));
                        }
                    }
                }
                let timeout_ms = p
                    .get("timeoutMs")
                    .and_then(Value::as_u64)
                    .unwrap_or(15_000)
                    .clamp(1_000, 120_000);
                let max_bytes = p
                    .get("maxBytes")
                    .and_then(Value::as_u64)
                    .unwrap_or(MAX_HTTP_BYTES as u64)
                    .clamp(1024, MAX_HTTP_BYTES as u64) as usize;
                match http_request_blocking(
                    url,
                    &method,
                    &headers,
                    body,
                    timeout_ms,
                    max_bytes,
                ) {
                    Ok(v) => v.to_string(),
                    Err(e) => json!({ "ok": false, "error": e }).to_string(),
                }
            }
            "fs.read" => {
                if !self.allowed() {
                    return self.deny(op, "safe 模式不允许读文件");
                }
                let path = p.get("path").and_then(Value::as_str).unwrap_or("");
                if !self.path_allowed(path, &self.declared.fs_read) {
                    return self.deny(op, "路径不在 manifest 声明的 fs_read 白名单内");
                }
                match std::fs::read(path) {
                    Ok(bytes) => {
                        let s = String::from_utf8_lossy(&bytes).to_string();
                        self.ok_data(json!({ "content": s, "bytes": bytes.len() }))
                    }
                    Err(e) => json!({ "ok": false, "error": format!("读取失败: {e}") }).to_string(),
                }
            }
            "fs.write" => {
                if !self.allowed() {
                    return self.deny(op, "safe 模式不允许写文件");
                }
                let path = p.get("path").and_then(Value::as_str).unwrap_or("");
                let content = p.get("content").and_then(Value::as_str).unwrap_or("");
                if !self.path_allowed(path, &self.declared.fs_write) {
                    return self.deny(op, "路径不在 manifest 声明的 fs_write 白名单内");
                }
                match std::fs::write(path, content.as_bytes()) {
                    Ok(()) => self.ok(),
                    Err(e) => json!({ "ok": false, "error": format!("写入失败: {e}") }).to_string(),
                }
            }
            "pluginDir" => {
                // 插件查自己的安装目录。取随包分发的可执行文件（ffmpeg、
                // yt-dlp 之类）时必须有这条 —— 插件不知道自己被装在哪。
                self.ok_data(json!({ "dir": self.plugin_dir }))
            }
            "fs.remove" => {
                // 删掉中间文件（分轨合并后要把分开的音轨临时文件清掉）。
                // 只允许删 manifest 声明过 `fs_write` 的路径 —— 能写的地方才能删。
                if !self.allowed() {
                    return self.deny(op, "safe 模式不允许删除文件");
                }
                let path = p.get("path").and_then(Value::as_str).unwrap_or("");
                if !self.path_allowed(path, &self.declared.fs_write) {
                    return self.deny(op, "路径不在 manifest 声明的 fs_write 白名单内");
                }
                match std::fs::remove_file(path) {
                    Ok(()) => self.ok(),
                    // 已经不在了也算成功：调这个函数的目的就是"别留垃圾"。
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => self.ok(),
                    Err(e) => json!({ "ok": false, "error": format!("删除失败: {e}") }).to_string(),
                }
            }
            "fs.exists" => {
                // 只问"在不在"，不读内容，所以 fs_read 白名单够用，不需要 trusted
                // 之外的新权限。仍要求 trusted：路径本身也是信息。
                if !self.allowed() {
                    return self.deny(op, "safe 模式不允许探测文件");
                }
                let path = p.get("path").and_then(Value::as_str).unwrap_or("");
                if !self.path_allowed(path, &self.declared.fs_read) {
                    return self.deny(op, "路径不在 manifest 声明的 fs_read 白名单内");
                }
                self.ok_data(json!({ "exists": std::path::Path::new(path).exists() }))
            }
            "fs.writeBytes" => {
                // 二进制写：`content` 是 base64。媒体插件要用它写封面、切片之类
                // 的二进制，文本写（fs.write）办不到。
                if !self.allowed() {
                    return self.deny(op, "safe 模式不允许写文件");
                }
                let path = p.get("path").and_then(Value::as_str).unwrap_or("");
                let b64 = p.get("base64").and_then(Value::as_str).unwrap_or("");
                if !self.path_allowed(path, &self.declared.fs_write) {
                    return self.deny(op, "路径不在 manifest 声明的 fs_write 白名单内");
                }
                let bytes = match base64_decode(b64) {
                    Ok(b) => b,
                    Err(e) => return json!({ "ok": false, "error": format!("base64 解码失败: {e}") }).to_string(),
                };
                match std::fs::write(path, &bytes) {
                    Ok(()) => self.ok_data(json!({ "bytes": bytes.len() })),
                    Err(e) => json!({ "ok": false, "error": format!("写入失败: {e}") }).to_string(),
                }
            }
            "fs.rename" => {
                // 改名/移动。媒体插件合并 dash 音轨时要用：ffmpeg **不允许**
                // 输出文件与某个输入同名（`Output ... same as Input #0`，
                // 退出码 -22），只能先写到 `<name>.tmp.mp4` 再改名盖掉原来
                // 那个无声的视频。两个路径都必须在 `fs_write` 白名单里。
                if !self.allowed() {
                    return self.deny(op, "safe 模式不允许移动文件");
                }
                let from = p.get("from").and_then(Value::as_str).unwrap_or("");
                let to = p.get("to").and_then(Value::as_str).unwrap_or("");
                if !self.path_allowed(from, &self.declared.fs_write)
                    || !self.path_allowed(to, &self.declared.fs_write)
                {
                    return self.deny(op, "路径不在 manifest 声明的 fs_write 白名单内");
                }
                // Windows 的 `rename` 不覆盖已存在的目标，先删掉它 —— 这里要的
                // 语义就是"盖掉"，删不掉的错误留给 rename 自己报。
                let _ = std::fs::remove_file(to);
                match std::fs::rename(from, to) {
                    Ok(()) => self.ok(),
                    Err(e) => json!({ "ok": false, "error": format!("移动失败: {e}") }).to_string(),
                }
            }
            "exec" => {
                if !self.declared.exec {
                    return self.deny(op, "manifest 未声明 exec 权限");
                }
                if !self.allowed() {
                    return self.deny(op, "safe 模式不允许执行外部程序");
                }
                let program = p.get("program").and_then(Value::as_str).unwrap_or("");
                if program.trim().is_empty() {
                    return json!({ "ok": false, "error": "缺少 program" }).to_string();
                }
                let args: Vec<String> = p
                    .get("args")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
                    .unwrap_or_default();
                let cwd = p.get("cwd").and_then(Value::as_str).unwrap_or("");
                let timeout_ms = p
                    .get("timeoutMs")
                    .and_then(Value::as_u64)
                    .unwrap_or(120_000)
                    .clamp(1_000, 3_600_000);
                // 可选进度：插件传 `progress: { title, totalMs }`。总时长拿不到
                // 时传 0 也有用 —— 宿主会推"已处理第几秒"，界面画不确定态，
                // 总比什么都不显示强（HLS 拉流时 ffprobe 常常给不出时长）。
                let progress = p.get("progress").and_then(|v| {
                    let title = v.get("title")?.as_str()?.to_string();
                    let total_ms = v.get("totalMs").and_then(Value::as_u64).unwrap_or(0);
                    Some((title, total_ms))
                });
                match run_process(program, &args, cwd, timeout_ms, &self.plugin_id, progress) {
                    Ok(v) => v.to_string(),
                    Err(e) => json!({ "ok": false, "error": e }).to_string(),
                }
            }
            _ => self.deny(op, "未知能力"),
        }
    }

    fn path_allowed(&self, path: &str, prefixes: &[String]) -> bool {
        if path.is_empty() {
            return false;
        }
        // `"*"` 是"任意路径"的显式写法。
        //
        // 媒体转换这类插件要处理用户在任意目录里的文件，写死一个
        // 前缀等于没法用；而它们本来就要 `exec` 权限（能跑任意程序
        // 已经比读写文件强得多），再拿路径白名单当安全边界是自欺
        // 欺人。所以给一个可读的显式开关，插件页里能一眼看到它声
        // 明了 `"*"`。它是显式的高风险声明，保持"任意路径"的原语义。
        if prefixes.iter().any(|pre| pre == "*") {
            return true;
        }
        let p = Path::new(path);
        // 1) 先按路径分量拒绝任何 `..`：`E:/dl/../other` 的词法前缀虽然
        //    匹配 `E:/dl`，实际却落在外面，不能靠字符串前缀糊弄过去。
        if p.components().any(|c| matches!(c, Component::ParentDir)) {
            return false;
        }
        // 2) 词法前缀核对（按分量，兼容 Windows 盘符大小写与 verbatim 写法）。
        let lexical = comparable_components(p);
        let lexically_allowed = prefixes.iter().any(|pre| {
            let pre = Path::new(pre);
            !pre.as_os_str().is_empty()
                && components_start_with(&lexical, &comparable_components(pre))
        });
        if !lexically_allowed {
            return false;
        }
        // 3) 真实路径边界：目标和前缀都先"真实化"（存在的 canonicalize；
        //    尚不存在时用最近存在祖先的 canonicalize + 剩余 Normal 分量），
        //    再按分量比较。junction / symlink 指到白名单外会在这一步被拒；
        //    解析不了（dangling symlink、无权限等）一律失败关闭。
        let Some(real_target) = resolve_real_path(p) else {
            return false;
        };
        let real_target = comparable_components(&real_target);
        prefixes.iter().any(|pre| {
            let pre = Path::new(pre);
            if pre.as_os_str().is_empty() {
                return false;
            }
            let Some(real_prefix) = resolve_real_path(pre) else {
                return false;
            };
            components_start_with(&real_target, &comparable_components(&real_prefix))
        })
    }
}

/// 把路径拆成用于前缀边界比较的分量序列。
///
/// - 去掉 `.`，`..` 原样保留（调用方在此之前已拒绝）。
/// - Windows 上 `fs::canonicalize` 返回 `\\?\E:\...` 形式的 verbatim 路径，
///   这里把 verbatim 盘符 / UNC 折回普通盘符 / UNC，并做 ASCII 小写化：
///   Windows 路径不区分大小写，manifest 写 `E:/dl`、磁盘上是 `E:\DL` 时
///   仍应视为同一个位置。非 Windows 保持原样、区分大小写。
fn comparable_components(p: &Path) -> Vec<std::ffi::OsString> {
    #[cfg(windows)]
    {
        use std::path::Prefix;
        let mut out: Vec<std::ffi::OsString> = Vec::new();
        for c in p.components() {
            match c {
                Component::CurDir => {}
                Component::Prefix(pre) => match pre.kind() {
                    Prefix::VerbatimDisk(d) | Prefix::Disk(d) => {
                        out.push(std::ffi::OsString::from(format!("{}:", d as char)));
                    }
                    Prefix::VerbatimUNC(server, share) | Prefix::UNC(server, share) => {
                        out.push(std::ffi::OsString::from("\\\\"));
                        out.push(server.to_ascii_lowercase());
                        out.push(share.to_ascii_lowercase());
                    }
                    _ => out.push(pre.as_os_str().to_ascii_lowercase()),
                },
                other => out.push(other.as_os_str().to_ascii_lowercase()),
            }
        }
        out
    }
    #[cfg(not(windows))]
    {
        p.components()
            .filter(|c| !matches!(c, Component::CurDir))
            .map(|c| c.as_os_str().to_os_string())
            .collect()
    }
}

fn components_start_with(target: &[std::ffi::OsString], prefix: &[std::ffi::OsString]) -> bool {
    !prefix.is_empty() && target.len() >= prefix.len() && target[..prefix.len()] == prefix[..]
}

/// 把路径解析成"真实路径"：
/// 1. 目标存在（或整条路径都能解析，包括指向存在的目标的 symlink）→
///    `fs::canonicalize` 的结果。
/// 2. 目标不存在 → 从完整路径往前找最近一个"名字存在"的祖先，把它
///    `canonicalize`，再把剩下的 Normal 分量拼回去。
///
/// 最近存在的祖先是 symlink 但 `canonicalize` 失败（dangling symlink）、
/// 权限不足、或剩余分量不只是普通名字时返回 `None`，调用方应失败关闭。
fn resolve_real_path(path: &Path) -> Option<PathBuf> {
    if let Ok(real) = std::fs::canonicalize(path) {
        return Some(real);
    }
    let comps: Vec<Component> = path.components().collect();
    for i in (1..=comps.len()).rev() {
        let ancestor: PathBuf = comps[..i].iter().collect();
        match std::fs::symlink_metadata(&ancestor) {
            Ok(_) => {
                // 最近一个"名字存在"的祖先必须能完整解析；dangling symlink
                // 或其它无法解析的情况直接失败关闭。
                let mut real = std::fs::canonicalize(&ancestor).ok()?;
                for c in &comps[i..] {
                    match c {
                        Component::Normal(seg) => real.push(seg),
                        _ => return None,
                    }
                }
                return Some(real);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        }
    }
    None
}

/// 极简 base64 解码（标准字母表 + padding）。空串返回空 Vec。
fn base64_decode(s: &str) -> Result<Vec<u8>, String> {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD
        .decode(s.trim())
        .map_err(|e| e.to_string())
}

/// `httpGet` 单次响应最多读多少字节。
///
/// 插件拿网络能力是为了"问一个 API / 取一段 JSON"，不是拿来当下载器
/// （下载是引擎的活）。给一个硬上限，避免某个插件把几 GB 拉进内存把
/// 进程拖死；要下大文件请走 `download` 链路。
const MAX_HTTP_BYTES: usize = 8 * 1024 * 1024;

/// 同步发一次 HTTP 请求。
///
/// 和 `run_process` 一样，这个函数是在插件自己的 OS 线程里被同步调用的
/// （`invoke_sync` 那条路），所以这里临时建一个**当前线程**的 tokio 运行时
/// 把 future 跑完 —— 不能假设调用方有运行时，也不能把异步句柄漏出去。
///
/// 返回 `{ok, status, headers, body, bytes, truncated}`；`body` 是 UTF-8 宽松
/// 解码后的文本（二进制响应请让插件改用别的办法，插件生态目前没有这个需求）。
fn http_request_blocking(
    url: &str,
    method: &str,
    headers: &[(String, String)],
    body: &str,
    timeout_ms: u64,
    max_bytes: usize,
) -> Result<Value, String> {
    use std::time::Duration;

    let client = adl_core::http::build_client(adl_core::http::DEFAULT_UA, false, None)
        .map_err(|e| format!("构造 HTTP 客户端失败: {e}"))?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("建 tokio 运行时失败: {e}"))?;

    rt.block_on(async move {
        let m = reqwest::Method::from_bytes(method.as_bytes())
            .map_err(|e| format!("不支持的 method {method}: {e}"))?;
        let mut rb = client.request(m, url).timeout(Duration::from_millis(timeout_ms));
        for (k, v) in headers {
            rb = rb.header(k.as_str(), v.as_str());
        }
        if !body.is_empty() {
            rb = rb.body(body.to_string());
        }
        let resp = rb.send().await.map_err(|e| format!("请求失败: {e}"))?;
        let status = resp.status().as_u16();
        let mut hmap = serde_json::Map::new();
        for (k, v) in resp.headers() {
            hmap.insert(
                k.as_str().to_string(),
                Value::String(v.to_str().unwrap_or("").to_string()),
            );
        }
        // 先按上限读，读满就停 —— `content_length` 可能没给（chunked），
        // 不能靠它判断要不要截断。
        let mut buf: Vec<u8> = Vec::new();
        let mut truncated = false;
        let mut stream = resp;
        loop {
            match stream.chunk().await {
                Ok(Some(chunk)) => {
                    let room = max_bytes.saturating_sub(buf.len());
                    if room == 0 {
                        truncated = true;
                        break;
                    }
                    if chunk.len() > room {
                        buf.extend_from_slice(&chunk[..room]);
                        truncated = true;
                        break;
                    }
                    buf.extend_from_slice(&chunk);
                }
                Ok(None) => break,
                Err(e) => return Err(format!("读取响应失败: {e}")),
            }
        }
        let bytes = buf.len();
        Ok(json!({
            "ok": true,
            "status": status,
            "headers": Value::Object(hmap),
            "body": String::from_utf8_lossy(&buf).to_string(),
            "bytes": bytes,
            "truncated": truncated,
        }))
    })
}

/// 跑一个外部程序，带超时；可选地把执行进度推给界面。
///
/// 用 `std::process` + 轮询而不是 tokio 的 `Command`：这个函数是在插件的 OS
/// 线程里被同步调用的（`invoke_sync` 那条路），那里没有 async 运行时可用。
/// 超时就 `kill` 并等到子进程真的退掉 —— 否则会留下孤儿子进程继续占着文件。
///
/// `progress` 非空时（`(标注, 总时长毫秒)`），会逐行解析 stdout 里
/// `out_time_us=<微秒>` 这种 `-progress pipe:1` 的输出，换算成 0..1 推给界面。
/// ffmpeg 只有在我们主动加了 `-progress pipe:1` 时才这么写（插件侧负责加），
/// 所以普通程序传 `None`，行为与以前完全一致。
fn run_process(
    program: &str,
    args: &[String],
    cwd: &str,
    timeout_ms: u64,
    plugin: &str,
    progress: Option<(String, u64)>,
) -> Result<Value, String> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if !cwd.trim().is_empty() {
        cmd.current_dir(cwd);
    }
    // Windows 上不要弹出控制台窗口（GUI 是 windows_subsystem，子进程默认会闪）。
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("无法启动 {program}: {e}"))?;

    // 两个管道都得读，否则子进程写满管道缓冲就卡住了。
    //
    // stdout 这一路顺手当进度通道：ffmpeg 加 `-progress pipe:1` 之后会不断
    // 往 stdout 打 `key=value`，其中 `out_time_us=` 是"已处理到第几微秒"，
    // 除以总时长就是完成度。读线程边读边推，主线程仍旧只负责等退出，
    // 两条路互不阻塞（少读一路会把子进程卡死，这是原来的注释就强调过的）。
    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    let prog_meta = progress.clone();
    let plugin_id = plugin.to_string();
    let out_h = out_pipe.take().map(|mut p| {
        std::thread::spawn(move || {
            let mut v = Vec::new();
            if prog_meta.is_none() {
                let _ = p.read_to_end(&mut v);
                return v;
            }
            let (title, total_ms) = prog_meta.unwrap();
            let mut reader = std::io::BufReader::new(p);
            let mut line = String::new();
            let mut last_frac = -1.0f32;
            let mut last_sec = u64::MAX;
            loop {
                line.clear();
                match std::io::BufRead::read_line(&mut reader, &mut line) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(_) => break,
                }
                v.extend_from_slice(line.as_bytes());
                let t = line.trim();
                if let Some(us) = t.strip_prefix("out_time_us=") {
                    let Ok(us) = us.trim().parse::<u64>() else {
                        continue;
                    };
                    if total_ms == 0 {
                        // 不知道总时长（不少 HLS 流拿不到）：只报"已经处理到
                        // 第几秒"，界面画不确定态的滚动条。按整秒节流。
                        let sec = us / 1_000_000;
                        if sec == last_sec {
                            continue;
                        }
                        last_sec = sec;
                        emit_progress(
                            &plugin_id,
                            &title,
                            -1.0,
                            &format!("已处理 {}:{:02}", sec / 60, sec % 60),
                        );
                        continue;
                    }
                    let total_us = total_ms.saturating_mul(1000).max(1);
                    let mut frac = (us as f32 / total_us as f32).clamp(0.0, 1.0);
                    // 只推变化超过 0.5% 的，不然几千行刷爆界面。
                    if frac - last_frac < 0.005 && frac < 1.0 {
                        continue;
                    }
                    last_frac = frac;
                    if frac >= 1.0 {
                        frac = 1.0;
                    }
                    emit_progress(&plugin_id, &title, frac, "");
                }
            }
            v
        })
    });
    let err_h = err_pipe.take().map(|mut p| {
        std::thread::spawn(move || {
            let mut v = Vec::new();
            let _ = p.read_to_end(&mut v);
            v
        })
    });

    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    let _ = child.kill();
                    // kill 之后还要 wait 回收，不然是僵尸。
                    break child.wait().ok();
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => return Err(format!("等待 {program} 失败: {e}")),
        }
    };

    let stdout = out_h
        .and_then(|h| h.join().ok())
        .map(|b| String::from_utf8_lossy(&b).to_string())
        .unwrap_or_default();
    let stderr = err_h
        .and_then(|h| h.join().ok())
        .map(|b| String::from_utf8_lossy(&b).to_string())
        .unwrap_or_default();
    let code = status.and_then(|s| s.code()).unwrap_or(-1);

    Ok(json!({
        // 🔴 必须带 `ok`：插件侧 `adl.exec` 看到 `r.ok` 不为真就当成
        // "程序没起来"（PRELUDE 里那句 `if (r && r.ok) { r.ok = true; return r; }`），
        // 少这个字段会让跑成功的转码被报成"ffmpeg 起不来"。
        "ok": true,
        "code": code,
        "timedOut": timed_out,
        "stdout": stdout,
        "stderr": stderr,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(safe: bool) -> HostCtx {
        let mut perm = Permissions::default();
        perm.notify = true;
        perm.net = true;
        perm.fs_read = vec!["E:/dl".into()];
        perm.fs_write = vec!["E:/dl".into()];
        HostCtx::new(
            "t".into(),
            perm,
            if safe { Mode::Safe } else { Mode::Trusted },
        )
    }

    #[test]
    fn log_always_allowed() {
        let r = ctx(true).respond("log", r#"{"msg":"hi"}"#);
        assert!(r.contains("\"ok\":true"));
    }

    #[test]
    fn settings_get_reads_saved_values_after_trust_and_denies_safe() {
        let mut values = crate::ui::SettingsValues::new();
        let mut one = std::collections::BTreeMap::new();
        one.insert("greeting".to_string(), "hello-saved".to_string());
        values.insert("settings-probe".to_string(), one);
        set_settings_values(values);
        let trusted = HostCtx::new(
            "settings-probe".into(),
            Permissions::default(),
            Mode::Trusted,
        );
        let r = trusted.respond(
            "settings.get",
            r#"{"key":"greeting","default":"fallback"}"#,
        );
        assert!(r.contains("hello-saved"), "{r}");
        // 未声明/默认值：键不存在仍返回调用方默认。
        let d = trusted.respond("settings.get", r#"{"key":"missing","default":"fallback"}"#);
        assert!(d.contains("fallback"), "{d}");
        let safe = HostCtx::new(
            "settings-probe-safe".into(),
            Permissions::default(),
            Mode::Safe,
        );
        let denied = safe.respond(
            "settings.get",
            r#"{"key":"greeting","default":"fallback"}"#,
        );
        assert!(denied.contains("\"ok\":false"), "{denied}");
        assert!(!denied.contains("hello-saved"), "{denied}");
    }

    #[test]
    fn notify_requires_declaration() {
        let mut c = ctx(true);
        c.declared.notify = false;
        let r = c.respond("notify", r#"{"title":"a","body":"b"}"#);
        assert!(r.contains("\"ok\":false"));
    }

    #[test]
    fn fs_blocked_in_safe_mode() {
        let r = ctx(true).respond("fs.read", r#"{"path":"E:/dl/x"}"#);
        assert!(r.contains("\"ok\":false"));
        assert!(r.contains("safe"));
    }

    #[test]
    fn fs_prefix_enforced_when_trusted() {
        // 前缀必须在所有 runner 上都真实存在：Windows runner 没有 E: 盘，
        // macOS/Linux 上 `E:/dl` 也不是绝对路径。用受控临时目录才测得到
        // “权限通过、只是文件不存在”，而不是误撞规范化失败。
        let base = review_tmp("fs-prefix");
        let allowed = base.join("dl");
        std::fs::create_dir_all(&allowed).unwrap();
        let prefix = allowed.to_string_lossy().to_string();
        let c = temp_ctx("fs-prefix", vec![prefix]);
        let outside = base.join("other").join("x");
        let bad = c.respond(
            "fs.read",
            &json!({ "path": outside.to_string_lossy() }).to_string(),
        );
        assert!(bad.contains("\"ok\":false"));
        let missing = allowed.join("definitely-missing-xyz");
        let good = c.respond(
            "fs.read",
            &json!({ "path": missing.to_string_lossy() }).to_string(),
        );
        // 路径在白名单内 → 通过权限检查，只是文件不存在
        assert!(!good.contains("权限不足"));
        assert!(good.contains("读取失败") || good.contains("\"ok\":false"), "{good}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn unknown_op_denied() {
        let r = ctx(false).respond("evil", "{}");
        assert!(r.contains("\"ok\":false"));
    }

    #[test]
    fn http_get_requires_declaration_and_trust() {
        // 声明了 net 但 safe 模式 → 拒绝
        let safe = ctx(true).respond("httpGet", r#"{"url":"http://127.0.0.1:1/x"}"#);
        assert!(safe.contains("\"ok\":false"), "{safe}");
        assert!(safe.contains("safe"), "{safe}");

        // trusted 但没声明 net → 拒绝
        let mut c = ctx(false);
        c.declared.net = false;
        let undeclared = c.respond("httpGet", r#"{"url":"http://127.0.0.1:1/x"}"#);
        assert!(undeclared.contains("\"ok\":false"), "{undeclared}");
        assert!(undeclared.contains("net"), "{undeclared}");
    }

    #[test]
    fn http_get_rejects_empty_url() {
        let r = ctx(false).respond("httpGet", r#"{"url":"  "}"#);
        assert!(r.contains("\"ok\":false"), "{r}");
        assert!(r.contains("url"), "{r}");
    }

    /// 测试用临时目录固定在工作区 `target/review-tmp` 下，不碰系统 `%TEMP%`。
    fn review_tmp(tag: &str) -> PathBuf {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .expect("workspace root")
            .join("target")
            .join("review-tmp");
        let _ = std::fs::create_dir_all(&root);
        let uniq = format!(
            "hostapi-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        root.join(uniq)
    }

    fn temp_ctx(tag: &str, prefixes: Vec<String>) -> HostCtx {
        let mut perm = Permissions::default();
        perm.net = true;
        perm.notify = true;
        perm.fs_read = prefixes.clone();
        perm.fs_write = prefixes;
        HostCtx::new(
            format!("hostapi-test-{tag}-{}", std::process::id()),
            perm,
            Mode::Trusted,
        )
    }

    #[test]
    fn path_rejects_parent_dir_escape() {
        let c = ctx(false);
        let dl = vec!["E:/dl".to_string()];
        assert!(!c.path_allowed("E:/dl/../other", &dl));
        assert!(!c.path_allowed("E:/dl/../other/x", &dl));
        assert!(!c.path_allowed("E:/dl/sub/../../other/x", &dl));
        let r = c.respond("fs.read", r#"{"path":"E:/dl/../other/x"}"#);
        assert!(r.contains("\"ok\":false"), "{r}");
        assert!(r.contains("权限不足"), "{r}");
        // 显式 "*" 保持"任意路径"的原语义。
        assert!(c.path_allowed("E:/dl/../other/x", &["*".to_string()]));
        // 空路径 / 空前缀不因通配以外的写法放行。
        assert!(!c.path_allowed("", &dl));
        assert!(!c.path_allowed("E:/dl/x", &[String::new()]));
    }

    #[test]
    fn path_allows_legit_missing_subpaths_only() {
        // 必须用本机真实存在的前缀目录：CI 的 Windows runner 没有 E: 盘，
        // macOS/Linux 上 `E:/dl` 更是普通相对路径，拿它当"存在的前缀"会让
        // 权限测试随机器变化。这里在 workspace 的 target 下造一个真实目录。
        let base = review_tmp("allowed-missing");
        let allowed = base.join("dl");
        std::fs::create_dir_all(&allowed).unwrap();
        let prefix = allowed.to_string_lossy().to_string();
        let dl = vec![prefix.clone()];
        // 响应型调用还要求 manifest 声明的 fs_read 与这个真实前缀一致。
        let c = temp_ctx("allowed-missing", dl.clone());
        // 白名单内、文件尚不存在：应通过权限检查。
        let missing = allowed.join("definitely-missing-file.bin");
        assert!(c.path_allowed(&missing.to_string_lossy(), &dl));
        assert!(c.path_allowed(
            &allowed.join("new-sub/deeper/out.bin").to_string_lossy(),
            &dl
        ));
        let r = c.respond(
            "fs.exists",
            &json!({ "path": missing.to_string_lossy() }).to_string(),
        );
        assert!(!r.contains("权限不足"), "{r}");
        // 分量前缀不是字符串前缀：同级的 `dlx` 不属于 `dl`。
        let sibling = base.join("dlx/file");
        let other = base.join("other/x");
        assert!(!c.path_allowed(&sibling.to_string_lossy(), &dl));
        assert!(!c.path_allowed(&other.to_string_lossy(), &dl));
        // 相对路径的 `..` 同样拒绝。
        assert!(!c.path_allowed("dl/../other", &["dl".to_string()]));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn all_fs_ops_reject_parent_dir_escape() {
        let c = ctx(false);
        for (op, payload) in [
            ("fs.read", r#"{"path":"E:/dl/../other/x"}"#),
            ("fs.write", r#"{"path":"E:/dl/../other/x","content":"x"}"#),
            (
                "fs.writeBytes",
                r#"{"path":"E:/dl/../other/x","base64":"eA=="}"#,
            ),
            ("fs.remove", r#"{"path":"E:/dl/../other/x"}"#),
            ("fs.exists", r#"{"path":"E:/dl/../other/x"}"#),
            ("fs.rename", r#"{"from":"E:/dl/a","to":"E:/dl/../other/x"}"#),
            ("fs.rename", r#"{"from":"E:/dl/../other/x","to":"E:/dl/a"}"#),
        ] {
            let r = c.respond(op, payload);
            assert!(
                r.contains("\"ok\":false") && r.contains("权限不足"),
                "{op}: {r}"
            );
        }
    }

    #[test]
    fn comparable_components_normalizes_verbatim_and_case() {
        // 非 Windows 上 verbatim 只是普通字符串；规范化逻辑本身也跨平台可测。
        let pre = comparable_components(Path::new("E:/dl"));
        let target = comparable_components(Path::new("E:/dl/sub/x"));
        assert!(components_start_with(&target, &pre), "{target:?} vs {pre:?}");
        assert!(!components_start_with(
            &comparable_components(Path::new("E:/dlx/a")),
            &pre
        ));
        // 空前缀永远不能当边界。
        assert!(!components_start_with(&target, &[]));
        #[cfg(windows)]
        {
            let t = comparable_components(Path::new(r"\\?\E:\DL\Sub\x.bin"));
            assert!(components_start_with(&t, &pre), "{t:?} vs {pre:?}");
            let p = comparable_components(Path::new(r"\\?\E:\dl"));
            assert!(components_start_with(&t, &p), "{t:?} vs {p:?}");
        }
    }

    #[cfg(windows)]
    fn make_junction(link: &Path, target: &Path) -> bool {
        std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    #[test]
    fn junction_escape_rejected_in_temp_dir() {
        let base = review_tmp("junction");
        let allowed = base.join("allowed");
        let outside = base.join("outside");
        std::fs::create_dir_all(&allowed).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), b"outside-secret").unwrap();
        let prefix = allowed.to_string_lossy().to_string();
        let c = temp_ctx("junction", vec![prefix.clone()]);

        // 白名单内、尚未存在的合法子路径应通过。
        let ok_new = allowed
            .join("new-sub")
            .join("out.bin")
            .to_string_lossy()
            .to_string();
        assert!(
            c.path_allowed(&ok_new, &[prefix.clone()]),
            "legit nonexistent subpath should pass: {ok_new}"
        );

        #[cfg(windows)]
        {
            // 真 Windows 上大小写/盘符不同的声明也必须能用。
            let mixed = allowed
                .join("CaseFile.txt")
                .to_string_lossy()
                .to_string();
            let lower_prefix = prefix.to_ascii_lowercase();
            assert!(
                c.path_allowed(&mixed, &[lower_prefix]),
                "case-insensitive prefix should pass: {mixed} vs {prefix}"
            );
        }

        let link = allowed.join("link");
        #[cfg(windows)]
        let created = make_junction(&link, &outside);
        #[cfg(unix)]
        let created = std::os::unix::fs::symlink(&outside, &link).is_ok();
        #[cfg(not(any(windows, unix)))]
        let created = false;

        if created {
            let existing = link.join("secret.txt").to_string_lossy().to_string();
            let missing = link
                .join("not-there.txt")
                .to_string_lossy()
                .to_string();
            assert!(
                !c.path_allowed(&existing, &[prefix.clone()]),
                "junction escape must be rejected: {existing}"
            );
            assert!(
                !c.path_allowed(&missing, &[prefix.clone()]),
                "new file through junction must be rejected: {missing}"
            );
            let r = c.respond("fs.read", &json!({ "path": existing }).to_string());
            assert!(r.contains("\"ok\":false"), "{r}");
            assert!(r.contains("权限不足"), "{r}");
            assert!(!r.contains("outside-secret"), "{r}");
            let r = c.respond(
                "fs.write",
                &json!({ "path": missing, "content": "x" }).to_string(),
            );
            assert!(r.contains("\"ok\":false"), "{r}");
            assert!(!outside.join("not-there.txt").exists());
        } else {
            eprintln!("跳过 junction/symlink 用例：当前环境无法创建链接");
        }

        // 只清理本次测试自己的临时目录（先摘掉 junction 本身，再删目录）。
        let _ = std::fs::remove_dir(&link);
        let _ = std::fs::remove_dir_all(&base);
    }
}
