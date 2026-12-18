// ───────────────────────── 队列 + 持久化 ─────────────────────────

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use serde_json::{json, Value};

use adl_core::hooks::Hooks;
use adl_core::{download, DownloadOptions, Progress};

use crate::{display_name_of_url, format_bytes, notice, Gui, Task};

/// 界面任务表接收引擎进度的最小间隔。
///
/// 引擎 5 Hz 派发只是给观察者/插件用的；界面不需要跟着每 200ms 重算整页。
/// 插电 350ms（约 3 Hz）、电池/节能 600ms（约 1.7 Hz）足够让进度条顺眼，
/// 同时把每帧任务快照/GPU 重绘压力压低，对电池供电的轻薄本尤其明显。
/// 速度本身在引擎里已是 1s 窗 EWMA，放慢刷新不会变成冻结。
const GUI_PROGRESS_MIN_MS: u64 = 350;
const GUI_PROGRESS_LOW_POWER_MS: u64 = 600;
/// 速度数字的界面刷新间隔：引擎每秒算一次平滑速度，但面板/顶栏每 2 秒
/// 才换一次显示值。进度条仍按上面的 350/600ms 动，两者解耦后速度不再
/// "一秒一跳"，同时不影响实时进度和 30fps 边框动画。
const GUI_SPEED_MIN_MS: u64 = 2000;

fn speed_display_due(now_ms: u64, last_ms: u64) -> bool {
    // 首个样本满 1 秒先让用户看到速度，之后固定每 2 秒才允许再改显示。
    if last_ms == 0 {
        now_ms >= 1000
    } else {
        now_ms.saturating_sub(last_ms) >= GUI_SPEED_MIN_MS
    }
}

/// 串行化任务表落盘的进程级写锁。
///
/// 🔴 `save_tasks` 会被 UI 线程和多个 tokio 任务并发调用。以前快照在锁外取，
/// 所有保存又共用同一个 `tasks.json.tmp`，交错时会把任务表写坏或 rename 失败。
/// 锁顺序固定为：本锁 → `gui.tasks` 锁（只取快照，取完立刻释放）→ 写盘。
/// **不要**在持有 `gui.tasks` 锁时调用 `save_tasks`。
static SAVE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 把内存里的任务表整份写回 `tasks.json`。
///
/// 只在"用户看得见的状态变化"上调用：加任务、开始/暂停/继续/删除、完成/失败。
/// 不跟着进度每秒写 —— 进度本来就能从 `.adl` 控制文件恢复，丢最后一点点
/// 进度无所谓，而下载时每秒写几十次盘是纯浪费。
pub(crate) fn save_tasks(gui: &Arc<Gui>) {
    // 任何可见状态变更（入队、暂停、完成、删除、队列拉起）都会走到这里；
    // 推进版本让任务页快照失效，而纯动画帧不失效。
    gui.task_rev.fetch_add(1, Ordering::Release);
    // 即使某次保存在持锁时 panic 过，也不让锁中毒把后续保存全部拖死。
    let _save_guard = SAVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let store = {
        let tasks = gui.tasks.lock().unwrap();
        let next_id = gui.next_id.load(Ordering::SeqCst);
        adl_app::tasks::TaskStore {
            next_id,
            tasks: tasks
                .iter()
                .map(|t| adl_app::tasks::SavedTask {
                    id: t.id,
                    url: t.url.clone(),
                    out_name: t.out_name.clone(),
                    dir: t.dir.clone(),
                    user_agent: t.user_agent.clone(),
                    referer: t.referer.clone(),
                    headers: t.headers.clone(),
                    cookies: t.cookies.clone(),
                    audio: t.audio.clone(),
                    status: t.status.clone(),
                    completed: t.completed,
                    total: t.total,
                    path: t.path.clone(),
                    error: t.error.clone(),
                    added_unix: t.added_unix,
                    done_unix: t.done_unix,
                })
                .collect(),
        }
    };
    // 写盘发生在 tasks 锁之外；失败不再静默吞掉，而是写进 startup.log/stderr。
    if let Err(e) = store.save() {
        crate::logfile::log(&format!("[tasks] 保存任务列表失败: {e}"));
    }
}

/// 同时下载上限（至少 1，配置写 0 也不能把队列焊死）。
fn max_active(gui: &Arc<Gui>) -> usize {
    gui.cfg
        .lock()
        .unwrap()
        .max_concurrent_tasks
        .clamp(1, 16)
}

/// 有空位就把排队最久的任务拉起来，直到占满上限或队列空。
///
/// 必须在**不持有任务锁**的时候调用（`launch_task` 里还要加锁）。
pub(crate) fn pump_queue(gui: &Arc<Gui>) {
    loop {
        let next = {
            let tasks = gui.tasks.lock().unwrap();
            let max = max_active(gui);
            let active = tasks.iter().filter(|t| t.status == "downloading").count();
            if active >= max {
                return;
            }
            // 按 id（= 入队顺序）取最早的一条，队列才像队列。
            tasks
                .iter()
                .filter(|t| t.status == "queued")
                .map(|t| t.id)
                .min()
        };
        match next {
            Some(id) => {
                {
                    let mut tasks = gui.tasks.lock().unwrap();
                    if let Some(t) = tasks.iter_mut().find(|t| t.id == id) {
                        // 先改状态再拉起：否则循环第二次还会挑到它。
                        t.status = "downloading".into();
                        t.error = None;
                    } else {
                        return;
                    }
                }
                launch_task(gui, id);
            }
            None => return,
        }
    }
}

/// 真正把一条任务丢给 tokio 跑。
///
/// 从 `Task` 里读参数而不是从 `args` 读：排队中的任务被拉起时早就不记得
/// 当初那个 `Value` 了，而单任务的 UA / Referer / headers 都必须原样复用。
fn launch_task(gui: &Arc<Gui>, id: u64) {
    let (url, opts_fields) = {
        let tasks = gui.tasks.lock().unwrap();
        let Some(t) = tasks.iter().find(|t| t.id == id) else {
            return;
        };
        (
            t.url.clone(),
            (
                t.dir.clone(),
                t.out_name.clone(),
                t.user_agent.clone(),
                t.referer.clone(),
                t.headers.clone(),
                t.cookies.clone(),
            ),
        )
    };
    let (dir, out_name, user_agent, referer, headers, cookies) = opts_fields;

    let cfg = gui.cfg.lock().unwrap().clone();
    let mut opts = DownloadOptions::default();
    opts.url = url.clone();
    opts.dir = dir
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| cfg.dir_path());
    opts.out_name = out_name;
    opts.concurrency = adl_core::clamp_concurrency(cfg.connections);
    opts.speed_limit = cfg.limit;
    opts.http1_only = cfg.http1;
    opts.proxy = cfg.proxy_opt();
    if let Some(ua) = cfg.user_agent_opt() {
        opts.user_agent = ua;
    }
    if let Some(ua) = user_agent.filter(|s| !s.is_empty()) {
        opts.user_agent = ua;
    }
    if let Some(r) = referer.filter(|s| !s.is_empty()) {
        opts.referer = Some(r);
    }
    opts.headers.extend(headers);
    if let Some(c) = cookies.filter(|s| !s.is_empty()) {
        opts.headers.push(("Cookie".to_string(), c));
    }

    let hooks: Arc<dyn Hooks> = gui.hooks.lock().unwrap().clone();

    // 暂停信号：界面线程置位，引擎在 chunk 边界收线后返回 `Cancelled`。
    let cancel = Arc::new(AtomicBool::new(false));
    opts.cancel = Some(cancel.clone());

    let gui2 = gui.clone();
    // 历史记录的时间戳要在**真正开跑**这一刻取：排队几小时之后才轮到的任务，
    // 主页热力图应该算在它真正下的那一天，而不是用户点「新建下载」的那天。
    let started_unix = adl_app::history::now_unix();
    let handle = gui.rt.spawn(async move {
        let gui3 = gui2.clone();
        let start = Instant::now();
        let last_emit = Arc::new(AtomicU64::new(0));
        let last_emit2 = last_emit.clone();
        let last_speed_emit = Arc::new(AtomicU64::new(0));
        let last_speed_emit2 = last_speed_emit.clone();
        let progress: adl_core::ProgressFn = Arc::new(move |p: Progress| {
            let ms = start.elapsed().as_millis() as u64;
            let min_ms = if crate::platform::low_power_hint() {
                GUI_PROGRESS_LOW_POWER_MS
            } else {
                GUI_PROGRESS_MIN_MS
            };
            if ms.saturating_sub(last_emit2.load(Ordering::Relaxed)) >= min_ms {
                last_emit2.store(ms, Ordering::Relaxed);
                let last_speed_ms = last_speed_emit2.load(Ordering::Relaxed);
                let speed_due = speed_display_due(ms, last_speed_ms);
                let mut touched = false;
                if let Ok(mut tasks) = gui3.tasks.lock() {
                    if let Some(t) = tasks.iter_mut().find(|t| t.id == id) {
                        t.completed = p.completed;
                        t.total = p.total;
                        if speed_due {
                            t.speed = p.speed_bps;
                            last_speed_emit2.store(ms, Ordering::Relaxed);
                        }
                        t.connections = p.connections;
                        t.runs = p.runs.clone();
                        // 引擎一探测完就把目标路径报上来了（还早于第一个
                        // 字节落地）。这里趁早记下来：用户在下载过程中点
                        // 「打开文件所在位置」、或者中途删任务连文件一起删，
                        // 都要靠它（用户 m48623）。
                        if let Some(pp) = &p.path {
                            t.path = Some(pp.to_string_lossy().to_string());
                        }
                        touched = true;
                    }
                }
                if touched {
                    gui3.task_rev.fetch_add(1, Ordering::Release);
                }
            }
        });

        let res = download(opts, hooks, Some(progress)).await;

        // 下载完成 → 看看有没有插件声明了"这种扩展名下完就自动跑"的动作。
        // 目前只有 HLS 用它：`.m3u8` 落盘的是几百字节播放清单，用户要的是
        // 能直接播的 MP4（用户 m31709）。必须在这里（下载 future 已返回、
        // 但任务状态还没落盘）就派发，因为转码可能要跑几分钟，不能卡 UI。
        if let Ok(r) = &res {
            spawn_auto_actions(&gui2, id, &url, r);
        }

        // 完成 / 暂停 / 失败都记一条消息：状态条 6 秒就没了，用户切走页面
        // 就看不到"那个到底下完没有"。三种结局语气不同：完成是绿的，暂停是
        // 灰的（用户自己要求的，不是出错了），失败才是红的。
        match &res {
            Ok(r) => {
                let name = r
                    .path
                    .file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_else(|| display_name_of_url(&url));
                if let Ok(mut q) = gui2.pending_notices.lock() {
                    q.push((
                        notice::Level::Ok,
                        format!("下载完成：{name}"),
                        format!(
                            "{} · 用时 {:.1} 秒",
                            format_bytes(r.total),
                            start.elapsed().as_secs_f64()
                        ),
                    ));
                }
            }
            // 🔴 「暂停」走的是同一个 `Err` 分支：引擎按优雅收线返回
            // `AdlError::Cancelled`，以前这里一律当失败报「下载失败」，
            // 用户点了暂停却看到一条红消息，以为文件坏了（用户 m44585）。
            // 现在单列一条，语气按"我做完了你要求的事"写，不报错。
            Err(adl_core::AdlError::Cancelled) => {
                if let Ok(mut q) = gui2.pending_notices.lock() {
                    q.push((
                        notice::Level::Info,
                        format!("已暂停：{}", display_name_of_url(&url)),
                        "进度已经存下来了，点「继续」会从断点接着下。".to_string(),
                    ));
                }
            }
            Err(e) => {
                if let Ok(mut q) = gui2.pending_notices.lock() {
                    q.push((
                        notice::Level::Error,
                        format!("下载失败：{}", display_name_of_url(&url)),
                        e.to_string(),
                    ));
                }
            }
        }

        {
            let mut tasks = gui2.tasks.lock().unwrap();
            if let Some(t) = tasks.iter_mut().find(|t| t.id == id) {
                // 收尾时一定要把"正在跑的线路"清掉：引擎在最后一批 worker
                // 退出之后就不再 emit_progress 了，这里不清的话详情页会
                // 一直挂着几十条残留区间（已写入 0 B 也照样列出来）。
                t.runs.clear();
                let now = adl_app::history::now_unix();
                match &res {
                    Ok(r) => {
                        t.status = "completed".into();
                        t.completed = r.total;
                        t.total = r.total;
                        t.path = Some(r.path.to_string_lossy().to_string());
                        t.speed = r.speed_bps();
                        t.connections = 0;
                        t.done_unix = now;
                    }
                    // 「暂停」不是失败：引擎已经按位图存好进度，任务停在「已暂停」，
                    // 用户点「继续」就能从断点接着下（用户 m31707）。
                    Err(adl_core::AdlError::Cancelled) => {
                        t.status = "paused".into();
                        t.error = None;
                        t.speed = 0;
                        t.connections = 0;
                    }
                    Err(e) => {
                        t.status = "failed".into();
                        t.error = Some(e.to_string());
                        t.connections = 0;
                        t.done_unix = now;
                    }
                }
                t.stopping = false;
                t.cancel = None;
            }
        }

        // 落一条历史记录。
        //
        // 🔴 以前只有 CLI（`adl`）写 `history.json`，GUI 从来没写过 —— 于是
        // 主页那张热力图永远是空的，而「累计下载」只能把**当前任务表**里
        // 状态为 completed 的 total 加起来，用户一删任务那个数字就掉下来
        // （用户 m34668 同时报了这两件事，其实是同一个根因）。
        //
        // 暂停（`Cancelled`）不记：那不是一次完成的下载，用户点「继续」
        // 之后还会再来一次，记了会让热力图把同一份文件数两遍。
        match &res {
            Ok(r) => {
                record_history(
                    &url,
                    r.path.to_string_lossy().to_string(),
                    r.total,
                    "completed",
                    None,
                    started_unix,
                    start.elapsed().as_millis() as u64,
                    Some(r.sha256.clone()),
                );
            }
            Err(adl_core::AdlError::Cancelled) => {}
            Err(e) => {
                let path = {
                    let tasks = gui2.tasks.lock().unwrap();
                    tasks
                        .iter()
                        .find(|t| t.id == id)
                        .and_then(|t| t.path.clone())
                        .unwrap_or_default()
                };
                record_history(
                    &url,
                    path,
                    0,
                    "failed",
                    Some((e.aria2_code() as i32, e.to_string())),
                    started_unix,
                    start.elapsed().as_millis() as u64,
                    None,
                );
            }
        }

        // 一条跑完 = 空出一个位置：拉下一条排队的，再把状态存下来。
        save_tasks(&gui2);
        pump_queue(&gui2);
    });

    {
        let mut tasks = gui.tasks.lock().unwrap();
        if let Some(t) = tasks.iter_mut().find(|t| t.id == id) {
            t.handle = Some(handle);
            t.cancel = Some(cancel);
            t.stopping = false;
        }
    }
}

/// 往 `history.json` 落一条记录。
///
/// 这个文件是**长期档案**，跟 `tasks.json`（当前任务表，会被自动清理）分开：
/// 用户删了任务列表，主页的「累计下载」和历史页仍然记得下过什么（m34668）。
///
/// 每次都 `load()` 再 `save()`：写入频率只有"一条任务结束一次"，重新读一遍
/// 几十 KB 的 JSON 比维护一份常驻内存副本省心得多（CLI 也可能在同时写）。
fn record_history(
    url: &str,
    path: String,
    total: u64,
    status: &str,
    err: Option<(i32, String)>,
    started_unix: u64,
    elapsed_ms: u64,
    sha256: Option<String>,
) {
    let mut h = adl_app::history::History::load();
    h.add(adl_app::history::TaskRecord {
        id: 0,
        url: url.to_string(),
        path,
        total,
        status: status.to_string(),
        error_code: err.as_ref().map(|(c, _)| *c),
        error: err.map(|(_, m)| m),
        started_unix,
        elapsed_ms,
        sha256,
    });
}

/// 新建一条任务。超出并发上限的进队列，返回里 `queued=true`。
pub(crate) fn add_task(gui: &Arc<Gui>, args: &Value) -> Result<Value, String> {
    let url = args
        .get("url")
        .and_then(|x| x.as_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or("缺少下载地址")?
        .trim()
        .to_string();
    // 只接受 http(s)：拖进来一段随便的文字不该变成一条必然失败的任务。
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err(format!("不是 http/https 地址：{url}"));
    }
    let out = args
        .get("out")
        .and_then(|x| x.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let dir = args
        .get("dir")
        .and_then(|x| x.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let user_agent = args
        .get("user_agent")
        .and_then(|x| x.as_str())
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty());
    let referer = args
        .get("referer")
        .and_then(|x| x.as_str())
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty());
    let cookies = args
        .get("cookies")
        .and_then(|x| x.as_str())
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty());
    // dash 分轨：音视频是两条流，这条任务只下视频那一路，音频地址原样
    // 存下来、下完交给媒体转换插件合并（用户 m36009）。
    let audio = args
        .get("audio")
        .and_then(|x| x.as_str())
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty());
    let mut headers: Vec<(String, String)> = Vec::new();
    if let Some(obj) = args.get("headers").and_then(|x| x.as_object()) {
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                headers.push((k.clone(), s.to_string()));
            }
        }
    }

    let cfg = gui.cfg.lock().unwrap().clone();
    let resolved_dir = dir
        .clone()
        .map(PathBuf::from)
        .unwrap_or_else(|| cfg.dir_path());

    let id = gui.next_id.fetch_add(1, Ordering::SeqCst);
    {
        let mut tasks = gui.tasks.lock().unwrap();
        tasks.push(Task {
            id,
            url: url.clone(),
            // 一律先记成「排队中」，再让 `pump_queue` 决定能不能立刻开跑 ——
            // 直接写成 downloading 的话它不会被 pump 挑到，永远不启动。
            status: "queued".into(),
            completed: 0,
            total: 0,
            speed: 0,
            connections: 0,
            runs: Vec::new(),
            dir: Some(resolved_dir.to_string_lossy().to_string()),
            path: None,
            error: None,
            out_name: out,
            user_agent,
            referer,
            headers,
            cookies,
            audio,
            added_unix: adl_app::history::now_unix(),
            done_unix: 0,
            handle: None,
            cancel: None,
            stopping: false,
        });
    }

    // 有空位就立刻开跑；没有就老实排队。
    pump_queue(gui);
    let queued = {
        let tasks = gui.tasks.lock().unwrap();
        tasks
            .iter()
            .find(|t| t.id == id)
            .map(|t| t.status == "queued")
            .unwrap_or(false)
    };
    save_tasks(gui);
    Ok(json!({"ok": true, "id": id, "queued": queued}))
}

/// 批量添加：一次解析多行文本，逐条入队。
///
/// 用户 m18583：「批量添加的话可以添加一下多行黏贴」。每行一条 URL，
/// 空行与重复行跳过 —— 粘贴回来的列表里重复项很常见，重复入队会下两遍。
pub(crate) fn add_batch(gui: &Arc<Gui>, text: &str) -> (usize, Vec<String>) {
    let mut seen: Vec<String> = Vec::new();
    let mut ok = 0usize;
    let mut errs: Vec<String> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if seen.iter().any(|s| s == line) {
            continue;
        }
        seen.push(line.to_string());
        match add_task(gui, &json!({"url": line})) {
            Ok(_) => ok += 1,
            Err(e) => errs.push(e),
        }
    }
    (ok, errs)
}

/// 暂停一条：下载中的停下并让出名额，排队中的直接下队（也停在"已暂停"）。
///
/// 🔴 这里**不再** `JoinHandle::abort()`。abort 只取消下载 future，真正写盘的
/// worker 是引擎内部 `tokio::spawn` 出来的、句柄早就丢了，它们只能靠
/// `stop_tx` 在下一个 chunk 边界退出；abort 之后控制文件不保存最后那点进度，
/// 旧 worker 还会和下一轮下载同时写一个文件 —— 用户 m31707 报的「暂停后改
/// 线程数再继续，文件某段坏」就是这么来的。现在改成置 `cancel` 标志，由引擎
/// 收线 + 存盘 + 返回 `Cancelled`，本函数只先把状态改成"正在暂停"。
pub(crate) fn pause_task(gui: &Arc<Gui>, args: &Value) -> Result<Value, String> {
    let id = args.get("id").and_then(|x| x.as_u64()).ok_or("缺少 id")?;
    {
        let mut tasks = gui.tasks.lock().unwrap();
        let Some(t) = tasks.iter_mut().find(|t| t.id == id) else {
            return Err("任务不存在".into());
        };
        if t.status == "downloading" {
            // 交给引擎收线：等在跑的线路退到 chunk 边界、位图落盘之后，
            // 任务自己会变成 "paused"（见 `launch_task` 的收尾分支）。
            if let Some(c) = &t.cancel {
                c.store(true, Ordering::SeqCst);
                t.stopping = true;
            } else {
                // 没有 cancel 句柄（老任务 / 刚恢复），退回到温和的 abort。
                if let Some(h) = t.handle.take() {
                    h.abort();
                }
                t.status = "paused".into();
            }
            // 停下来的任务没有"正在跑的线路"了，残留的区间留着会让人
            // 以为它还在下（详情页照样会列出来）。
            t.runs.clear();
            t.speed = 0;
            t.connections = 0;
        } else if matches!(t.status.as_str(), "queued" | "paused") {
            if let Some(h) = t.handle.take() {
                h.abort();
            }
            t.status = "paused".into();
            t.runs.clear();
            t.speed = 0;
            t.connections = 0;
        }
    }
    save_tasks(gui);
    // 让出的名额给排队的任务。
    pump_queue(gui);
    Ok(json!({"ok": true}))
}

/// 继续一条：放回队列，由 `pump_queue` 决定什么时候真开跑。
///
/// 以前这里的做法是"按同 id 的 url 重新 add 一条新任务"，于是列表里会
/// 多出一行、原行还挂着「已暂停」—— 看着像下了两遍。
pub(crate) fn resume_task(gui: &Arc<Gui>, args: &Value) -> Result<Value, String> {
    let id = args.get("id").and_then(|x| x.as_u64()).ok_or("缺少 id")?;
    {
        let mut tasks = gui.tasks.lock().unwrap();
        let Some(t) = tasks.iter_mut().find(|t| t.id == id) else {
            return Err("任务不存在".into());
        };
        if !matches!(t.status.as_str(), "paused" | "failed" | "queued") {
            return Ok(json!({"ok": true, "skipped": true}));
        }
        t.status = "queued".into();
        t.error = None;
    }
    save_tasks(gui);
    pump_queue(gui);
    Ok(json!({"ok": true}))
}

pub(crate) fn pause_all(gui: &Arc<Gui>) {
    {
        let mut tasks = gui.tasks.lock().unwrap();
        for t in tasks.iter_mut() {
            if t.status == "downloading" {
                // 与 `pause_task` 同一条路径：置 cancel 让引擎收线存盘。
                if let Some(c) = &t.cancel {
                    c.store(true, Ordering::SeqCst);
                    t.stopping = true;
                } else if let Some(h) = t.handle.take() {
                    h.abort();
                    t.status = "paused".into();
                }
                t.runs.clear();
                t.speed = 0;
                t.connections = 0;
            } else if t.status == "queued" {
                if let Some(h) = t.handle.take() {
                    h.abort();
                }
                t.status = "paused".into();
                t.runs.clear();
                t.speed = 0;
                t.connections = 0;
            }
        }
    }
    save_tasks(gui);
}

pub(crate) fn resume_all(gui: &Arc<Gui>) {
    {
        let mut tasks = gui.tasks.lock().unwrap();
        for t in tasks.iter_mut() {
            if matches!(t.status.as_str(), "paused" | "failed") {
                t.status = "queued".into();
                t.error = None;
            }
        }
    }
    save_tasks(gui);
    pump_queue(gui);
}

/// 删掉这条任务在磁盘上留下的东西：目标文件 + 它的 `.adl` 控制文件。
///
/// 🔴 以前这里是 `if let Some(p) = &t.path { … }`，而 `path` 只在**下载成功**
/// 那一刻才被赋值 —— 于是「删任务 + 连文件一起删」对没下完 / 暂停中 / 失败的
/// 任务一次都没生效，`.adl` 和那个 trunc 预分配出来的大文件永远留在盘上
/// （用户 m48623 报的就是这个）。
///
/// 现在路径在下载一开始就由引擎报上来（`Progress.path`），但**旧任务**
/// （老版本存下来的 `tasks.json`）和"探测完就失败"的任务仍然可能没有，
/// 所以再按下载目录 + URL 兜一层：扫目录里的 `*.adl`，谁的 `url` 对得上
/// 就认谁 —— 与详情页找控制文件是同一套判据（`main.rs::control_of`）。
fn delete_task_files(t: &Task) {
    for target in task_targets(t) {
        let _ = std::fs::remove_file(&target);
        let _ = std::fs::remove_file(adl_core::ControlFile::path_for(&target));
    }
}

/// 猜这条任务在磁盘上的目标路径。可能为空（真的还没落过任何东西）。
///
/// 🔴 刻意**不按"猜出来的文件名"直接删**：同名文件完全可能是别的任务的
/// （`unique_path` 会造出 `x (1).ext`），凭 URL 末段猜一个名字去 `remove_file`
/// 是在赌，赌错就删了用户别的东西。这里只认两种硬证据：
/// ① 界面记下的 `path`（引擎报上来的、或老版本成功时存的）；
/// ② 目录里 `*.adl` 控制文件，其 `url` 与本任务一致（`cf.url == t.url`）。
/// 没下完的任务一定带着 `.adl`，所以第二种覆盖了"半成品 + 控制文件"这个
/// 真正要清理的场景（用户 m48623）。
fn task_targets(t: &Task) -> Vec<PathBuf> {
    targets_of(t.path.as_deref(), t.dir.as_deref(), &t.url)
}

/// `task_targets` 的公共实现：路径 / 目录 / URL 三个字段就够判断了，
/// 好让界面侧的 `TaskView` 复用同一套判据（不复制一份逻辑）。
pub(crate) fn targets_of(path: Option<&str>, dir: Option<&str>, url: &str) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut push = |p: PathBuf| {
        if !out.contains(&p) {
            out.push(p);
        }
    };
    if let Some(p) = path.filter(|p| !p.is_empty()) {
        push(PathBuf::from(p));
    }
    // 目录里真存在 `.adl` 才算数 —— 名字可能被 `unique_path` 改过，也可能
    // 用了服务端 `Content-Disposition` 给的名字，靠猜是猜不准的。
    if let Some(dir) = dir.filter(|d| !d.is_empty()).map(PathBuf::from) {
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for e in rd.flatten() {
                let p = e.path();
                if p.extension().and_then(|s| s.to_str()) != Some(adl_core::control::CONTROL_EXT) {
                    continue;
                }
                let data = p.with_extension("");
                if let Ok(Some(cf)) = adl_core::ControlFile::load(&data) {
                    if cf.url == url {
                        push(data);
                    }
                }
            }
        }
    }
    out
}


/// 从已加锁的任务表里摘掉一条并中止它的下载句柄。
///
/// 只做内存操作，**不删文件、不存盘**：调用方必须在释放 `gui.tasks`
/// 锁之后再去做磁盘 I/O，否则大目录/慢盘会把后台进度回调和界面一起卡住。
fn take_task_locked(tasks: &mut Vec<Task>, id: u64) -> Option<Task> {
    let pos = tasks.iter().position(|t| t.id == id)?;
    let mut t = tasks.remove(pos);
    // 删除是"这条我不要了"，不必等它优雅收线；但先把 cancel 置上，
    // 万一 abort 与 worker 的 chunk 边界撞车，引擎也能自己停下来。
    if let Some(c) = &t.cancel {
        c.store(true, Ordering::SeqCst);
    }
    // 用 take 而不是直接 move `t.handle`：下面还要读 `t` 去删文件，
    // 部分移动会让 `&t` 借不出来（E0382）。
    if let Some(h) = t.handle.take() {
        h.abort();
    }
    Some(t)
}

pub(crate) fn remove_task(gui: &Arc<Gui>, args: &Value) -> Result<Value, String> {
    let id = args.get("id").and_then(|x| x.as_u64()).ok_or("缺少 id")?;
    let delete_files = args.get("files").and_then(|x| x.as_bool()).unwrap_or(false);
    let t = {
        let mut tasks = gui.tasks.lock().unwrap();
        take_task_locked(&mut tasks, id).ok_or("任务不存在")?
    };
    if delete_files {
        delete_task_files(&t);
    }
    save_tasks(gui);
    // 删掉一条正在跑的任务也等于空出一个名额。
    pump_queue(gui);
    Ok(json!({"ok": true}))
}

/// 批量删除：一次摘除、一次存盘、一次拉起队列，文件 I/O 全部在锁外。
///
/// 以前批量删除在 UI 线程里对每条 id 调一次 `remove_task`：每条都会扫目录、
/// 删文件并把整份 `tasks.json` 重写一遍，N 条就是 O(N²)。返回值是
/// `(成功条数, 不存在的条数)`。
pub(crate) fn remove_tasks_bulk(
    gui: &Arc<Gui>,
    ids: &[u64],
    delete_files: bool,
) -> (usize, usize) {
    let mut removed: Vec<Task> = Vec::new();
    let mut missing = 0usize;
    {
        let mut tasks = gui.tasks.lock().unwrap();
        for &id in ids {
            match take_task_locked(&mut tasks, id) {
                Some(t) => removed.push(t),
                None => missing += 1,
            }
        }
    }
    if delete_files {
        for t in &removed {
            delete_task_files(t);
        }
    }
    if !removed.is_empty() {
        save_tasks(gui);
        pump_queue(gui);
    }
    (removed.len(), missing)
}

/// 启动时把 `tasks.json` 读回来。
/// 规则：
/// - 已完成 / 失败的照原样进列表（能点"打开文件所在位置"）；
/// - 上次在跑、或排着队、或用户手动暂停的，一律改成 `queued` 交给队列 ——
///   重启时不该一次拉起十几条把刚开机的网络打满；
/// - `next_id` 取文件里的 `next_id` 与 `max_id+1` 的较大者，避免复用旧 id。
pub(crate) fn restore_tasks(gui: &Arc<Gui>) -> usize {
    let store = adl_app::tasks::TaskStore::load();
    if store.tasks.is_empty() {
        return 0;
    }
    let mut restored = 0usize;
    {
        let mut tasks = gui.tasks.lock().unwrap();
        for s in store.tasks {
            let status = match s.status.as_str() {
                "completed" => "completed",
                "failed" => "failed",
                // downloading / queued / paused / 未知 → 排队等名额
                _ => "queued",
            };
            restored += 1;
            tasks.push(Task {
                id: s.id,
                url: s.url,
                status: status.into(),
                completed: s.completed,
                total: s.total,
                speed: 0,
                connections: 0,
                runs: Vec::new(),
                dir: s.dir,
                path: s.path,
                error: s.error,
                out_name: s.out_name,
                user_agent: s.user_agent,
                referer: s.referer,
                headers: s.headers,
                cookies: s.cookies,
                audio: s.audio,
                added_unix: s.added_unix,
                done_unix: s.done_unix,
                handle: None,
                cancel: None,
                stopping: false,
            });
        }
    }
    let next = store.next_id.max({
        gui.tasks
            .lock()
            .unwrap()
            .iter()
            .map(|t| t.id)
            .max()
            .unwrap_or(0)
            + 1
    });
    gui.next_id.store(next, Ordering::SeqCst);
    // 恢复完立刻推一次队列：用户拉开程序就看见"在下了"，
    // 而不是所有行都停在"排队中"等他手动点。
    pump_queue(gui);
    restored
}

/// 下载完成后按扩展名自动执行插件动作（目前只有 HLS → MP4 用它）。
///
/// 插件在 `[[ui.actions]]` 里写 `auto_ext = ["m3u8"]` 就是在说"这种文件
/// 下完别问我，直接跑"。判据取自 URL 而不是文件名 —— 用户可能把输出改成
/// 任意名字，但"它是从哪个地址下的"不会变，而且 HLS 要用 URL 才能让
/// ffmpeg 拉到分片。
///
/// 只有 trusted 模式的插件才会出现在 `plugin_snapshot["actions"]` 里
/// （`ui.collect` 的 trusted 闸），所以这里不用再判一次权限。
fn spawn_auto_actions(
    gui: &Arc<Gui>,
    id: u64,
    url: &str,
    r: &adl_core::DownloadResult,
) {
    let ext = auto_ext_of(url);
    if ext.is_empty() {
        return;
    }
    let (snapshot, hooks) = {
        let h = gui.hooks.lock().unwrap();
        (h.ui_snapshot(&crate::load_plugin_settings()), h.clone())
    };
    let Some(arr) = snapshot.get("actions").and_then(|x| x.as_array()) else {
        return;
    };
    // 每个插件自己的「自动转换」开关（`[[ui.settings]] key = "auto_convert"`）。
    // 没声明这个 key 的插件保持老行为（声明了 `auto_ext` 就等于要自动跑），
    // 声明了的必须用户亲手拨到开 —— 用户 m32176 第 3 条要的就是"默认关闭"。
    let auto_switch: std::collections::HashMap<String, bool> = snapshot
        .get("settings")
        .and_then(|x| x.as_array())
        .map(|s| {
            s.iter()
                .filter(|v| v.get("key").and_then(|x| x.as_str()) == Some("auto_convert"))
                .filter_map(|v| {
                    let p = v.get("plugin")?.as_str()?.to_string();
                    let on = v.get("value").and_then(|x| x.as_str()) == Some("true");
                    Some((p, on))
                })
                .collect()
        })
        .unwrap_or_default();
    // 这条任务可能带了"配套音频轨"（音视频分离的站点）。
    //
    // 🔴 它决定了下面那把自动开关该不该拦：音视频分离的下载，落盘的那条
    // 只是**视频轨**，单独放着就是一段没声音的画面。合并音轨不是"顺手转个
    // 格式"，是让这次下载变得能看 —— 所以不能因为「自动转换」默认关着就
    // 悄悄跳过，那等于把下载做坏（用户 m40900：装了转换插件，下下来还是
    // 只有画面没有声音）。
    let audio = {
        let tasks = gui.tasks.lock().unwrap();
        tasks
            .iter()
            .find(|t| t.id == id)
            .and_then(|t| t.audio.clone())
            .unwrap_or_default()
    };
    let mut jobs: Vec<(String, String, String)> = Vec::new();
    for a in arr {
        let ext_list = a
            .get("auto_ext")
            .and_then(|x| x.as_array())
            .map(|v| {
                v.iter()
                    .filter_map(|s| s.as_str())
                    .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if !ext_list.iter().any(|e| e == &ext) {
            continue;
        }
        let (Some(plugin), Some(action)) = (
            a.get("plugin").and_then(|x| x.as_str()),
            a.get("id").and_then(|x| x.as_str()),
        ) else {
            continue;
        };
        if let Some(on) = auto_switch.get(plugin) {
            // 有配套音频轨的这一单不受"自动转换"开关管（见上面 `audio` 的注释）：
            // 开关关着只该让"顺手转个格式"不发生，不该让成品缺声音。
            if !on && audio.is_empty() {
                continue;
            }
        }
        // 🔴 自动执行只在两种情况直接放行（用户 m32176 第 3 条）：
        //   ① 整机信任模式；② 用户这次开机后对这个插件点过「允许」。
        // 两个都不是就**问一句**（用户 m38685：装了转换插件、下完分轨视频，
        // 应该弹一次确认框问要不要让它跑，而不是什么都不发生）。
        //
        // 早先这里是静默 `continue` —— 理由是"弹窗出现在用户没看屏幕的时候
        // 等于替他点允许"。但实际后果更糟：文件安安静静地没有声音，用户以为
        // 转好了。问一句只是一次点击，跳过是无声的失败。
        //
        // 🔴 判据用 `needs_trusted` 而不是自己再算一遍：这个字段是
        // `ui.collect` 算好的 `!trusted && !granted`，动作条目里**没有**
        // `trusted` 这个键（它在插件条目上）。早先这里读 `a["trusted"]`
        // 恒为 false，导致信任模式下自动转码也被跳过 —— dash 合并没有跑，
        // 落盘的 mp4 只有画面没有声音（用户 m36009 的分轨视频）。
        let needs_grant = a
            .get("needs_trusted")
            .and_then(|x| x.as_bool())
            .unwrap_or(true);
        if needs_grant && !adl_plugin::hostapi::is_granted(plugin) {
            let pname = snapshot
                .get("all")
                .and_then(|x| x.as_array())
                .and_then(|arr| {
                    arr.iter()
                        .find(|p| p.get("id").and_then(|x| x.as_str()) == Some(plugin))
                })
                .and_then(|p| p.get("name").and_then(|x| x.as_str()))
                .unwrap_or(plugin)
                .to_string();
            let why = snapshot
                .get("all")
                .and_then(|x| x.as_array())
                .and_then(|arr| {
                    arr.iter()
                        .find(|p| p.get("id").and_then(|x| x.as_str()) == Some(plugin))
                })
                .and_then(|p| p.get("risk_explain").and_then(|x| x.as_str()))
                .unwrap_or("它要跑外部程序来转换这个文件")
                .to_string();
            if let Ok(mut q) = gui.pending_grant.lock() {
                // 同一个任务 + 同一个插件只问一次（自动动作和手动点之间可能
                // 撞车，重复弹框比不弹更烦）。
                if !q.iter().any(|r| r.task_id == id && r.plugin == plugin) {
                    // `risk_explain` 自己已经带了句号，这里先削掉再接下一句，
                    // 否则界面上会出现「…这台机器。。下载已经完成…」。
                    let head = why.trim_end_matches(|c: char| c == '。' || c == '.');
                    // 大标题先说这次要干什么（用户 m41095：光说"要权限"没人
                    // 知道是干嘛用的）。有配套音频轨的那一单，落盘只是视频轨，
                    // 合并才是让这次下载变得能看 —— 标题就直说这件事。
                    let title = if audio.is_empty() {
                        a.get("label")
                            .and_then(|x| x.as_str())
                            .unwrap_or("处理这个文件")
                            .to_string()
                    } else {
                        "把音轨接上，做成能播的视频".to_string()
                    };
                    let what = std::path::Path::new(&r.path)
                        .file_name()
                        .map(|s| s.to_string_lossy().to_string())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "这个文件".to_string());
                    q.push(crate::GrantReq {
                        plugin: plugin.to_string(),
                        name: pname,
                        title,
                        what,
                        why: format!("{head}。"),
                        action: action.to_string(),
                        task_id: id,
                        resolve: None,
                    });
                }
            }
            continue;
        }
        let label = a
            .get("label")
            .and_then(|x| x.as_str())
            .unwrap_or("自动处理")
            .to_string();
        jobs.push((plugin.to_string(), action.to_string(), label));
    }
    if jobs.is_empty() {
        return;
    }

    let path = r.path.to_string_lossy().to_string();
    let dir = std::path::Path::new(&path)
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    // `audio` 在上面就算好了（那把自动开关的放行判据要用它）。
    let payload = json!({
        "taskId": id,
        "url": url,
        "name": std::path::Path::new(&path)
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default(),
        "path": path,
        "dir": dir,
        "status": "completed",
        "total": r.total,
        "audio": audio,
    });
    let gui2 = gui.clone();
    for (plugin, action, label) in jobs {
        // 已经发过一条「下载完成」的通知，这里补一条"开始处理"，
        // 否则用户看着一个几百字节的 m3u8 不知道后面还有事在做。
        if let Ok(mut q) = gui2.pending_notices.lock() {
            q.push((
                notice::Level::Info,
                format!("{label}：正在处理"),
                "下载已完成，交给插件继续处理，可以先去干别的。".to_string(),
            ));
        }
        let hooks = hooks.clone();
        let payload = payload.clone();
        let gui3 = gui2.clone();
        let label2 = label.clone();
        // 转码可能跑几分钟，必须离开下载 future（它正要写任务状态），
        // 也不能占 tokio worker —— 插件桥自己就是阻塞的同步调用。
        std::thread::spawn(move || {
            let res = hooks.run_action(&plugin, &action, &payload);
            adl_plugin::hostapi::clear_progress(&plugin);
            let (level, body) = match res {
                Some(v) => {
                    let ok = v.get("ok").and_then(|x| x.as_bool()).unwrap_or(true);
                    let msg = v
                        .get("message")
                        .and_then(|x| x.as_str())
                        .unwrap_or(if ok { "处理完成" } else { "处理失败" })
                        .to_string();
                    (
                        if ok {
                            notice::Level::Ok
                        } else {
                            notice::Level::Error
                        },
                        msg,
                    )
                }
                None => (
                    notice::Level::Warn,
                    "插件动作不可用（需要信任模式）".to_string(),
                ),
            };
            if let Ok(mut q) = gui3.pending_notices.lock() {
                q.push((level, label2, body));
            }
        });
    }
}

/// URL 路径上的扩展名（小写、不含点）。查不到返回空串。
fn auto_ext_of(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or("");
    let last = path.rsplit('/').next().unwrap_or("");
    match last.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => ext.to_ascii_lowercase(),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speed_display_waits_for_first_second_then_changes_every_two() {
        // 首个显示值：未满 1 秒不动，满 1 秒才上屏。
        assert!(!speed_display_due(600, 0));
        assert!(speed_display_due(1000, 0));
        // 之后即使进度每 350ms 回调，速度字符串也要等满 2 秒。
        assert!(!speed_display_due(1350, 1000));
        assert!(!speed_display_due(2000, 1000));
        assert!(!speed_display_due(2999, 1000));
        assert!(speed_display_due(3000, 1000));
        assert!(speed_display_due(3600, 1000));
    }
}
