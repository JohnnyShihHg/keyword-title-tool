//! 防衝突監看鎖（`.autocut\watcher.lock`）、即時出片狀態檔（`render_status.json`）與
//! 最近一次專案指標檔（`%LOCALAPPDATA%\tw.ebc.keyword-title-tool\last_autocut.json`）。

use super::{file_mtime_millis, now_ms, AutocutConfig, Render};
use crate::video::command;
use keyword_title_core::autocut::audit::{
    is_lock_active, LastAutocutPointer, RenderStatusFile, WatcherLock, AUDIT_FILE,
    AUDIT_SCHEMA_VERSION, LAST_AUTOCUT_FILE, RENDER_STATUS_FILE, WATCHER_LOCK_FILE,
};
use keyword_title_core::autocut::overrides::OVERRIDES_FILE;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;

/// 監看鎖衝突錯誤前綴：`main.rs` 辨識此標記後以 exit code 3 結束離線批次，避免與監看中 GUI 互撞
pub(crate) const WATCHER_ACTIVE_PREFIX: &str = "WATCHER_ACTIVE:";

/// 應用程式本地資料目錄（無 `AppHandle` 的早期 CLI 模式與監看執行緒共用）
pub(crate) fn app_data_dir() -> Option<PathBuf> {
    if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("tw.ebc.keyword-title-tool"))
    } else {
        std::env::var_os("HOME")
            .map(|d| PathBuf::from(d).join(".local/share/tw.ebc.keyword-title-tool"))
    }
}

/// 應用程式設定檔目錄（對應 Tauri `app_config_dir()`）
pub(crate) fn app_config_dir() -> Option<PathBuf> {
    if cfg!(windows) {
        std::env::var_os("APPDATA").map(|d| PathBuf::from(d).join("tw.ebc.keyword-title-tool"))
    } else {
        std::env::var_os("HOME").map(|d| PathBuf::from(d).join(".config/tw.ebc.keyword-title-tool"))
    }
}

/// 讀取使用者存於設定頁的 `settings.json`（先找 config 目錄，再退回 local data 目錄）
pub(crate) fn load_app_settings() -> Option<keyword_title_core::Settings> {
    let candidates = [app_config_dir(), app_data_dir()];
    for dir in candidates.into_iter().flatten() {
        let p = dir.join("settings.json");
        if let Ok(raw) = std::fs::read_to_string(p) {
            if let Ok(s) = serde_json::from_str(raw.trim_start_matches('\u{feff}')) {
                return Some(s);
            }
        }
    }
    None
}

pub(crate) fn last_autocut_path() -> Option<PathBuf> {
    app_data_dir().map(|d| d.join(LAST_AUTOCUT_FILE))
}

pub(crate) fn read_last_autocut() -> Option<LastAutocutPointer> {
    let p = last_autocut_path()?;
    let raw = std::fs::read_to_string(p).ok()?;
    serde_json::from_str(raw.trim_start_matches('\u{feff}')).ok()
}

/// 檢查 PID 是否仍在執行（免新增 Win32 feature，僅於啟動與 `--audit-sheets` 低頻呼叫）
pub(crate) fn pid_is_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if pid == std::process::id() {
        return true;
    }
    if cfg!(windows) {
        let out = command(Path::new("tasklist"))
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .stdin(Stdio::null())
            .output();
        match out {
            Ok(o) if o.status.success() => {
                let s = String::from_utf8_lossy(&o.stdout);
                s.contains(&format!("\"{pid}\""))
            }
            _ => false,
        }
    } else {
        Path::new(&format!("/proc/{pid}")).exists()
    }
}

pub(crate) fn read_active_lock(output_dir: &Path) -> Option<WatcherLock> {
    let p = output_dir.join(".autocut").join(WATCHER_LOCK_FILE);
    let raw = std::fs::read_to_string(p).ok()?;
    let lock: WatcherLock = serde_json::from_str(raw.trim_start_matches('\u{feff}')).ok()?;
    is_lock_active(&lock, std::process::id(), now_ms(), pid_is_alive).then_some(lock)
}

fn write_json_atomic(path: &Path, json: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json)?;
    std::fs::rename(&tmp, path)
}

/// 持有 `<output_dir>\.autocut\watcher.lock`；卸除時只清除自己 PID 寫下的鎖檔
pub(super) struct LockGuard {
    path: PathBuf,
    pid: u32,
    batch: bool,
    started_at_ms: u64,
    output_dir: String,
}

impl LockGuard {
    pub(super) fn acquire(output_dir: &str, batch: bool) -> Result<Self, String> {
        let out_path = Path::new(output_dir);
        let work = out_path.join(".autocut");
        std::fs::create_dir_all(&work).map_err(|e| format!("無法建立成品資料夾：{e}"))?;
        let path = work.join(WATCHER_LOCK_FILE);
        if let Some(active) = read_active_lock(out_path) {
            if batch {
                return Err(format!(
                    "{WATCHER_ACTIVE_PREFIX}偵測到關鍵時刻工具正在監看此輸出資料夾（PID {}），不重複啟動離線批次；若已更新 mask_overrides.json，監看中工具會在 0.2 秒內自動重出。",
                    active.pid
                ));
            }
            return Err(format!(
                "已有另一個關鍵時刻行程（PID {}）正在處理這個成品資料夾",
                active.pid
            ));
        }
        let started_at_ms = now_ms();
        let pid = std::process::id();
        let guard = Self {
            path,
            pid,
            batch,
            started_at_ms,
            output_dir: output_dir.to_string(),
        };
        guard.heartbeat(false);
        Ok(guard)
    }

    pub(super) fn heartbeat(&self, rendering: bool) {
        let lock = WatcherLock {
            pid: self.pid,
            batch: self.batch,
            started_at_ms: self.started_at_ms,
            heartbeat_ms: now_ms(),
            output_dir: self.output_dir.clone(),
            rendering,
        };
        if let Ok(json) = serde_json::to_string_pretty(&lock) {
            let _ = write_json_atomic(&self.path, &json);
        }
    }
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        let mine = std::fs::read_to_string(&self.path)
            .ok()
            .and_then(|s| serde_json::from_str::<WatcherLock>(&s).ok())
            .is_some_and(|l| l.pid == self.pid);
        if mine {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn is_under_temp_dir(path: &Path) -> bool {
    let tmp = std::env::temp_dir();
    let norm = |p: &Path| {
        let s = p.to_string_lossy().replace('/', "\\");
        if cfg!(windows) {
            s.trim_end_matches('\\').to_ascii_lowercase()
        } else {
            s.trim_end_matches('\\').to_string()
        }
    };
    let (p_s, t_s) = (norm(path), norm(&tmp));
    !t_s.is_empty() && (p_s == t_s || p_s.starts_with(&format!("{t_s}\\")))
}

/// 更新使用者本地的 `last_autocut.json`（略過系統暫存目錄裡的 batch 測試，避免汙染 golden／測試指標）
pub(super) fn write_last_autocut(cfg: &AutocutConfig, watching: bool) {
    let out = Path::new(&cfg.output_dir);
    if cfg.batch && is_under_temp_dir(out) {
        return;
    }
    let Some(ptr_path) = last_autocut_path() else {
        return;
    };
    let work = out.join(".autocut");
    let ptr = LastAutocutPointer {
        schema_version: AUDIT_SCHEMA_VERSION,
        date_tag: cfg.date_tag.clone(),
        output_dir: cfg.output_dir.clone(),
        stills_dir: cfg.stills_dir.clone(),
        watch_dir: cfg.watch_dir.clone(),
        audit_path: work.join(AUDIT_FILE).display().to_string(),
        overrides_path: work.join(OVERRIDES_FILE).display().to_string(),
        rerender_cfg_path: work.join("rerender_cfg.json").display().to_string(),
        lock_path: work.join(WATCHER_LOCK_FILE).display().to_string(),
        render_status_path: work.join(RENDER_STATUS_FILE).display().to_string(),
        watching,
        pid: std::process::id(),
        updated_at_ms: now_ms(),
    };
    if let Ok(json) = serde_json::to_string_pretty(&ptr) {
        let _ = write_json_atomic(&ptr_path, &json);
    }
}

fn render_state_label(r: &Render) -> &'static str {
    match r {
        Render::Queued => "queued",
        Render::Rendering(_) => "rendering",
        Render::Done { .. } => "done",
        Render::Failed(_) => "failed",
    }
}

pub(super) fn build_render_status(
    output_dir: &str,
    running: bool,
    renders: &HashMap<usize, Render>,
    chain_renders: &HashMap<usize, Render>,
    all_busy: bool,
) -> (String, RenderStatusFile) {
    let work = Path::new(output_dir).join(".autocut");
    let overrides_mtime_ms = file_mtime_millis(&work.join(OVERRIDES_FILE)) as u64;
    let mut segments = BTreeMap::new();
    let mut busy = all_busy;
    for (&n, r) in renders {
        if matches!(r, Render::Queued | Render::Rendering(_)) {
            busy = true;
        }
        segments.insert(n.to_string(), render_state_label(r).to_string());
    }
    for (&n, r) in chain_renders {
        if matches!(r, Render::Queued | Render::Rendering(_)) {
            busy = true;
        }
        segments.insert(format!("{n}_chain"), render_state_label(r).to_string());
    }
    let key =
        serde_json::to_string(&(running, busy, overrides_mtime_ms, &segments)).unwrap_or_default();
    let file = RenderStatusFile {
        running,
        busy,
        overrides_mtime_ms,
        segments,
        updated_at_ms: now_ms(),
    };
    (key, file)
}

pub(super) fn write_render_status_file(output_dir: &str, status: &RenderStatusFile) {
    let path = Path::new(output_dir)
        .join(".autocut")
        .join(RENDER_STATUS_FILE);
    if let Ok(json) = serde_json::to_string_pretty(status) {
        let _ = write_json_atomic(&path, &json);
    }
}
