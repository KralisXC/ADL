//! 任务列表持久化（JSON 文件，原子写）。
//!
//! 为什么要有它：`history.json` 只记"下完/失败过什么"给主页热力图用，
//! 完全没有"现在列表里有哪些任务"这件事 —— 关掉再开列表就空了，用户只能
//! 靠「继续」按 URL 重新加一条（用户 m18583："任务列表可以添加筛选和排序
//! ……其他的按你的来"）。这里存的是**列表本身**：每条的 URL、目标目录、
//! 单任务 UA / Referer / 额外请求头 / Cookie、状态、已下字节。
//!
//! 和 `history.json` 的分工：
//! - `history.json`：只追加不可变的历史（用于统计）；
//! - `tasks.json`：当前工作集，随界面的增删改实时改写。

use serde::{Deserialize, Serialize};
use std::io::{ErrorKind, Write};
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// 进程内串行化 `TaskStore::save_to`：GUI 侧有 `save_tasks` 的保存锁，
/// CLI / 测试等直接调用 `save_to` 的并发方也需保证「刷新备份 → 替换主文件」
/// 整体不交错。
static STORE_SAVE_LOCK: Mutex<()> = Mutex::new(());
/// 临时文件名里的进程内单调计数，配合 pid 保证每次保存的 tmp 唯一。
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// 上一版完整快照的备份路径（`tasks.json` → `tasks.json.bak`）。
fn backup_path(path: &Path) -> PathBuf {
    sibling(path, ".bak")
}

/// 在文件名末尾追加后缀（不替换原扩展名）。
fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|s| s.to_os_string())
        .unwrap_or_else(|| "tasks.json".into());
    name.push(suffix);
    path.with_file_name(name)
}

/// 唯一的临时文件路径：`<name>.<pid>.<seq>.<tag>.tmp`。
fn unique_tmp_path(path: &Path, tag: &str) -> PathBuf {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    sibling(
        path,
        &format!(".{}.{}.{tag}.tmp", std::process::id(), seq),
    )
}

/// 写入唯一的临时文件并 fsync；任何失败都先清掉半截临时文件再返回错误。
fn write_tmp(path: &Path, bytes: &[u8], tag: &str) -> std::io::Result<PathBuf> {
    let tmp = unique_tmp_path(path, tag);
    let result = (|| -> std::io::Result<()> {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    match result {
        Ok(()) => Ok(tmp),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// 覆盖主文件前，把当前**有效**的 `tasks.json` 刷新为 `.bak`。
///
/// - 首次保存时主文件还不存在：直接跳过，不算错误，也不凭空造备份；
/// - 主文件已损坏：不拿坏内容覆盖可能仍可恢复的旧备份，保持旧备份不动；
/// - 先写 `.bak` 自己的唯一临时文件再 rename，失败时旧备份保持原样。
fn refresh_backup(path: &Path, backup: &Path) -> std::io::Result<()> {
    let current = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if serde_json::from_slice::<TaskStore>(&current).is_err() {
        return Ok(());
    }
    let tmp = write_tmp(backup, &current, "bak")?;
    if let Err(e) = std::fs::rename(&tmp, backup) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// 读取并解析一份任务表；文件缺失或 JSON 不是合法 `TaskStore` 时返回 `None`。
fn read_valid(path: &Path) -> Option<TaskStore> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// 一条可恢复的任务。
///
/// 所有带 `#[serde(default)]` 的字段都是为了向后兼容：以后加字段时旧文件
/// 不会整份解析失败（解析失败就等于用户的任务全丢，代价太大）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedTask {
    pub id: u64,
    pub url: String,
    /// 显式指定的文件名（`--out` / 新建下载的"保存文件名"）
    #[serde(default)]
    pub out_name: Option<String>,
    /// 保存目录（空 = 用配置里的默认目录）
    #[serde(default)]
    pub dir: Option<String>,
    /// 这个任务专用的 UA（空 = 用设置里的默认 UA）
    #[serde(default)]
    pub user_agent: Option<String>,
    #[serde(default)]
    pub referer: Option<String>,
    /// 浏览器接管时带过来的额外请求头
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    /// 浏览器接管时带过来的 Cookie 串（拼成 `Cookie:` 头发出去）
    #[serde(default)]
    pub cookies: Option<String>,
    /// 配套的音频轨地址（只有音视频分开的站点才有）。
    ///
    /// 这条任务只下视频那一路，音频由媒体转换插件用 ffmpeg 带同样的
    /// Referer 自己拉下来、`-c copy` 合进同一个 mp4 —— 不重编码，
    /// 所以合并是秒级的（用户 m36009 要 1080P+）。
    #[serde(default)]
    pub audio: Option<String>,
    /// "downloading" | "queued" | "paused" | "completed" | "failed"
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub completed: u64,
    #[serde(default)]
    pub total: u64,
    /// 落盘路径（探测完才有；下载过程中是 `None`）
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub added_unix: u64,
    /// 完成 / 失败的时刻（unix 秒）。0 = 还没结束。
    ///
    /// 用户 m25147：「这个 #N 的 id 可以就是下载了东西之后一定时间清理这个 id
    /// 就行了」—— 定时清理靠这个时间戳判断"已经下完多久了"，而不是靠
    /// `added_unix`（大文件可能下了两小时，刚下完就该过一会儿清掉，
    /// 不能因为"添加得早"立刻消失）。
    #[serde(default)]
    pub done_unix: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct TaskStore {
    #[serde(default)]
    pub tasks: Vec<SavedTask>,
    /// 下一个可用 id。存下来是为了让重启后的新任务不会复用旧 id
    /// （否则"删除 #3 再新建"会出现两条 #3，历史对不上）。
    #[serde(default)]
    pub next_id: u64,
}

/// 任务列表文件路径（跟配置、历史放一起）。
pub fn tasks_path() -> PathBuf {
    crate::config::app_data_dir().join("tasks.json")
}

impl TaskStore {
    pub fn load() -> Self {
        Self::load_from(&tasks_path())
    }

    /// 从指定路径读。主文件缺失或 JSON 损坏时回退到 `.bak` 里上一版完整快照；
    /// 只有主文件与备份都不可用才返回空表 —— 列表丢了也不能挡住启动。
    pub fn load_from(path: &Path) -> Self {
        if let Some(store) = read_valid(path) {
            return store;
        }
        read_valid(&backup_path(path)).unwrap_or_default()
    }

    pub fn save(&self) -> std::io::Result<()> {
        self.save_to(&tasks_path())
    }

    /// 原子写：先写唯一的临时文件，再把当前有效主文件刷新为 `.bak`，
    /// 最后 rename 替换主文件。中途写入失败/断电不会留下半个 JSON，
    /// 失败时清理临时文件，旧主文件和旧备份都保持原样。
    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        let _guard = STORE_SAVE_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let text = serde_json::to_string_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
        // 先把新内容写进本次保存专属的临时文件，主文件此时保持不动。
        let tmp = write_tmp(path, text.as_bytes(), "new")?;
        // 覆盖前保留上一版完整备份；备份刷新失败则放弃本次替换。
        if let Err(e) = refresh_backup(path, &backup_path(path)) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        // 原子替换主文件（Windows 上 std::fs::rename 走带替换语义的 MoveFileExW）。
        if let Err(e) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        Ok(())
    }

    /// 表里最大的 id（老文件没写 `next_id` 时用它兜底）。
    pub fn max_id(&self) -> u64 {
        self.tasks.iter().map(|t| t.id).max().unwrap_or(0)
    }

    /// 需要继续跑的任务（下载中被强杀 / 排队中的）。
    pub fn unfinished(&self) -> Vec<&SavedTask> {
        self.tasks
            .iter()
            .filter(|t| matches!(t.status.as_str(), "downloading" | "queued" | "paused"))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        // 不能用 std::env::temp_dir()：本机 %TEMP% 对 Rust 进程是拒绝访问的。
        let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("test-tmp")
            .join(format!("adl-tasks-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn sample(id: u64, status: &str) -> SavedTask {
        SavedTask {
            id,
            url: format!("https://example.com/f{id}.bin"),
            out_name: Some(format!("f{id}.bin")),
            dir: Some("E:/Downloads".into()),
            user_agent: Some("TestUA/1.0".into()),
            referer: Some("https://example.com/".into()),
            headers: vec![("X-Test".into(), "1".into())],
            cookies: Some("a=b".into()),
            audio: None,
            status: status.into(),
            completed: 10,
            total: 100,
            path: None,
            error: None,
            added_unix: 1,
            done_unix: 0,
        }
    }

    #[test]
    fn roundtrips_all_per_task_options() {
        let dir = tmpdir("rt");
        let path = dir.join("tasks.json");
        let mut store = TaskStore::default();
        store.tasks.push(sample(1, "paused"));
        store.next_id = 9;
        store.save_to(&path).unwrap();

        let back = TaskStore::load_from(&path);
        assert_eq!(back.tasks.len(), 1);
        assert_eq!(back.next_id, 9);
        let t = &back.tasks[0];
        // 单任务的 UA / Referer / headers / cookies 必须一起回来，
        // 否则重启后继续下载会退成默认 UA，被站点拒绝。
        assert_eq!(t.user_agent.as_deref(), Some("TestUA/1.0"));
        assert_eq!(t.referer.as_deref(), Some("https://example.com/"));
        assert_eq!(t.headers, vec![("X-Test".to_string(), "1".to_string())]);
        assert_eq!(t.cookies.as_deref(), Some("a=b"));
        assert_eq!(t.dir.as_deref(), Some("E:/Downloads"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_file_is_empty_store() {
        let dir = tmpdir("empty");
        let back = TaskStore::load_from(&dir.join("nope.json"));
        assert!(back.tasks.is_empty());
        assert_eq!(back.max_id(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unfinished_keeps_paused_and_queued_only() {
        let mut store = TaskStore::default();
        store.tasks.push(sample(1, "downloading"));
        store.tasks.push(sample(2, "queued"));
        store.tasks.push(sample(3, "paused"));
        store.tasks.push(sample(4, "completed"));
        store.tasks.push(sample(5, "failed"));
        let ids: Vec<u64> = store.unfinished().iter().map(|t| t.id).collect();
        assert_eq!(ids, vec![1, 2, 3]);
        assert_eq!(store.max_id(), 5);
    }

    fn list_tmp_files(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect()
    }

    #[test]
    fn consecutive_saves_roundtrip_and_keep_previous_backup() {
        let dir = tmpdir("consecutive");
        let path = dir.join("tasks.json");
        let bak = dir.join("tasks.json.bak");

        let mut v1 = TaskStore::default();
        v1.tasks.push(sample(1, "queued"));
        v1.next_id = 2;
        v1.save_to(&path).unwrap();
        // 首次保存：主文件还不存在，不该要求有备份，也不该报错/造空备份。
        assert!(!bak.exists(), "首次保存不应凭空创建备份");
        let back = TaskStore::load_from(&path);
        assert_eq!(back.next_id, 2);
        assert_eq!(back.tasks.len(), 1);
        assert_eq!(back.tasks[0].status, "queued");

        let mut v2 = TaskStore::default();
        v2.tasks.push(sample(1, "completed"));
        v2.tasks.push(sample(2, "paused"));
        v2.next_id = 3;
        v2.save_to(&path).unwrap();
        // 主文件是刚保存的 v2，备份是上一版 v1。
        let main = TaskStore::load_from(&path);
        assert_eq!(main.next_id, 3);
        assert_eq!(main.tasks.len(), 2);
        assert_eq!(main.tasks[0].status, "completed");
        let prev: TaskStore =
            serde_json::from_str(&std::fs::read_to_string(&bak).unwrap()).unwrap();
        assert_eq!(prev.next_id, 2);
        assert_eq!(prev.tasks.len(), 1);
        assert_eq!(prev.tasks[0].status, "queued");

        let mut v3 = TaskStore::default();
        v3.tasks.push(sample(9, "failed"));
        v3.next_id = 10;
        v3.save_to(&path).unwrap();
        let main = TaskStore::load_from(&path);
        assert_eq!(main.next_id, 10);
        assert_eq!(main.tasks.len(), 1);
        assert_eq!(main.tasks[0].id, 9);
        // 备份刷新成 v2（不是更早的 v1，也不是刚写入的 v3）。
        let prev: TaskStore =
            serde_json::from_str(&std::fs::read_to_string(&bak).unwrap()).unwrap();
        assert_eq!(prev.next_id, 3);
        assert_eq!(prev.tasks.len(), 2);

        assert!(
            list_tmp_files(&dir).is_empty(),
            "保存成功后不应遗留临时文件: {:?}",
            list_tmp_files(&dir)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_or_missing_main_falls_back_to_backup() {
        let dir = tmpdir("fallback");
        let path = dir.join("tasks.json");
        let bak = dir.join("tasks.json.bak");

        let mut v1 = TaskStore::default();
        v1.tasks.push(sample(1, "queued"));
        v1.next_id = 2;
        v1.save_to(&path).unwrap();

        let mut v2 = TaskStore::default();
        v2.tasks.push(sample(1, "completed"));
        v2.tasks.push(sample(2, "paused"));
        v2.next_id = 3;
        v2.save_to(&path).unwrap();
        // 此刻 bak = v1。

        // 主文件被截断成半截 JSON：加载不能静默变空表，要回退到上一版备份。
        std::fs::write(&path, "{\"tasks\":[{\"id\":1,\"url\":\"https://exa").unwrap();
        let back = TaskStore::load_from(&path);
        assert_eq!(back.next_id, 2);
        assert_eq!(back.tasks.len(), 1);
        assert_eq!(back.tasks[0].id, 1);
        assert_eq!(back.tasks[0].status, "queued");

        // 坏主文件存在时再次保存：不能拿坏内容覆盖仍有效的旧备份。
        let mut v3 = TaskStore::default();
        v3.tasks.push(sample(7, "paused"));
        v3.next_id = 8;
        v3.save_to(&path).unwrap();
        assert_eq!(TaskStore::load_from(&path).next_id, 8);
        let prev: TaskStore =
            serde_json::from_str(&std::fs::read_to_string(&bak).unwrap()).unwrap();
        assert_eq!(prev.next_id, 2, "坏主文件不应冲掉可恢复的旧备份");
        assert_eq!(prev.tasks.len(), 1);

        // 主文件再次损坏 → 仍能从 bak 恢复 v1。
        std::fs::write(&path, "not json at all").unwrap();
        let back = TaskStore::load_from(&path);
        assert_eq!(back.next_id, 2);
        assert_eq!(back.tasks.len(), 1);

        // 主文件缺失 → 同样回退到备份。
        std::fs::remove_file(&path).unwrap();
        let back = TaskStore::load_from(&path);
        assert_eq!(back.next_id, 2);
        assert_eq!(back.tasks.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_main_without_backup_is_empty_store() {
        let dir = tmpdir("corrupt");
        let path = dir.join("tasks.json");
        std::fs::write(&path, "{\"tasks\": [").unwrap();
        let back = TaskStore::load_from(&path);
        assert!(back.tasks.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_saves_never_produce_torn_json() {
        use std::sync::{Arc, Barrier};
        let dir = tmpdir("concurrent");
        let path = dir.join("tasks.json");
        let bak = dir.join("tasks.json.bak");
        const WRITERS: u64 = 8;
        const VERSIONS: u64 = 20;

        // 先放一版种子，保证从第一轮起就有主文件和备份在反复替换。
        let mut seed = TaskStore::default();
        seed.tasks.push(sample(0, "queued"));
        seed.save_to(&path).unwrap();

        let barrier = Arc::new(Barrier::new(WRITERS as usize));
        let mut handles = Vec::new();
        for t in 0..WRITERS {
            let path = path.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                for v in 0..VERSIONS {
                    let mut store = TaskStore::default();
                    store.next_id = t * 1000 + v;
                    // 每份快照故意多带几条任务、内容足够长，任何截断都会解析失败。
                    for k in 0..8u64 {
                        let mut task = sample(k + 1, "queued");
                        task.url =
                            format!("https://example.com/writer/{t}/version/{v}/part/{k}");
                        store.tasks.push(task);
                    }
                    store
                        .save_to(&path)
                        .unwrap_or_else(|e| panic!("writer {t} version {v} 保存失败: {e}"));
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        // 主文件必须能完整解析，且内容恰好来自某一个写线程的某一个完整版本。
        let text = std::fs::read_to_string(&path).unwrap();
        let store: TaskStore = serde_json::from_str(&text).expect("主文件必须是完整 JSON 快照");
        assert_eq!(store.tasks.len(), 8, "结果必须是某个完整快照，不能是半截");
        let first = &store.tasks[0].url;
        let rest = first
            .strip_prefix("https://example.com/writer/")
            .expect("快照内容应来自某个写线程");
        let mut parts = rest.split('/');
        let t: u64 = parts.next().unwrap().parse().unwrap();
        assert_eq!(parts.next(), Some("version"));
        let v: u64 = parts.next().unwrap().parse().unwrap();
        assert_eq!(store.next_id, t * 1000 + v, "字段必须属于同一份快照");
        for (k, task) in store.tasks.iter().enumerate() {
            assert_eq!(task.id, k as u64 + 1);
            assert_eq!(
                task.url,
                format!("https://example.com/writer/{t}/version/{v}/part/{k}")
            );
        }

        // 备份也应是某个完整可解析的快照（最后一次保存前的上一版）。
        let prev_text = std::fs::read_to_string(&bak).unwrap();
        let prev: TaskStore =
            serde_json::from_str(&prev_text).expect("备份必须是完整 JSON 快照");
        assert_eq!(prev.tasks.len(), 8);

        assert!(
            list_tmp_files(&dir).is_empty(),
            "并发保存后不应遗留临时文件: {:?}",
            list_tmp_files(&dir)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_save_cleans_up_its_temp_file() {
        let dir = tmpdir("cleanup");
        // 让主路径本身是个目录：读旧主文件/最终替换都不可能成功。
        let path = dir.join("tasks.json");
        std::fs::create_dir_all(&path).unwrap();
        let mut store = TaskStore::default();
        store.tasks.push(sample(1, "queued"));
        assert!(store.save_to(&path).is_err());
        assert!(
            list_tmp_files(&dir).is_empty(),
            "写入失败后必须清理临时文件: {:?}",
            list_tmp_files(&dir)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
