//! 給 AI 稽查用的結構化索引檔（`.autocut\audit.json`）：一次列出每段成品路徑、時間軸對照、
//! 所有遮罩區間（成品相對秒數與側錄秒數）、AI 補判紀錄與靜圖清單。

use super::Layout;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// 輸出資料夾 `.autocut\` 底下的稽查索引檔名
pub const AUDIT_FILE: &str = "audit.json";

/// 輸出資料夾 `.autocut\` 底下的監看防衝突鎖檔
pub const WATCHER_LOCK_FILE: &str = "watcher.lock";

/// 輸出資料夾 `.autocut\` 底下的即時出片狀態檔（供 AI 等候自動重出完成）
pub const RENDER_STATUS_FILE: &str = "render_status.json";

/// `%LOCALAPPDATA%\tw.ebc.keyword-title-tool\` 底下的最近一次專案指標檔（不含任何 API 金鑰）
pub const LAST_AUTOCUT_FILE: &str = "last_autocut.json";

/// 監看鎖檔心跳超過此秒數視為已異常結束（殘留鎖檔），不擋住離線重出
pub const WATCHER_LOCK_STALE_SECS: u64 = 60;

/// 索引格式版本
pub const AUDIT_SCHEMA_VERSION: u32 = 1;

/// `audit.json` 版型欄位（跟既有 `Layout` 序列化格式相容：`Full` / `Dual` / `Overlay`）
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AuditLayout {
    Full,
    Dual,
    Overlay,
}

impl From<Layout> for AuditLayout {
    fn from(v: Layout) -> Self {
        match v {
            Layout::Full => AuditLayout::Full,
            Layout::Dual => AuditLayout::Dual,
            Layout::Overlay => AuditLayout::Overlay,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AuditStill {
    pub index: usize,
    pub name: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub segment: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix_hint: Option<String>,
    pub layout: AuditLayout,
    pub has_template: bool,
    #[serde(default)]
    pub generic_template: bool,
    #[serde(default)]
    pub pillarbox: Option<(u32, u32)>,
    #[serde(default)]
    pub non_1080p: bool,
    pub derived: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AuditPiece {
    pub file: String,
    #[serde(default)]
    pub file_path: String,
    #[serde(default)]
    pub file_offset_sec: f64,
    pub rec_start_sec: f64,
    pub rec_end_sec: f64,
    pub out_start_sec: f64,
    pub out_end_sec: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AuditMask {
    pub start_sec: f64,
    pub end_sec: f64,
    pub start_tc: String,
    pub end_tc: String,
    pub rec_start_sec: f64,
    pub rec_end_sec: f64,
    pub layout: AuditLayout,
    pub still_name: String,
    pub still_path: String,
    /// 來源說明（例：`來源字`、`畫面相似`、`AI 補判`、`AI 覆寫`、`手動遮罩`）
    pub source: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AuditAiDecision {
    pub start_sec: f64,
    pub end_sec: f64,
    pub start_tc: String,
    pub end_tc: String,
    pub kind: String,
    pub accepted: bool,
    pub still_name: String,
    pub note: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AuditSegment {
    pub n: usize,
    pub state: String,
    pub output_mp4: String,
    pub duration_sec: f64,
    pub rec_start_sec: Option<f64>,
    pub rec_end_sec: Option<f64>,
    pub pieces: Vec<AuditPiece>,
    pub masks: Vec<AuditMask>,
    /// 被 `mask_overrides.json`（`exclude` 或 `mode: "replace"`）清掉的原遮罩區間，供 `--verify` 抽格確認已還原
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cleared_masks: Vec<AuditMask>,
    pub ai_decisions: Vec<AuditAiDecision>,
    pub override_applied: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AuditManifest {
    pub schema_version: u32,
    pub output_dir: String,
    pub stills_dir: String,
    pub watch_dir: String,
    pub overrides_path: String,
    pub rerender_cfg_path: String,
    pub fps: f64,
    pub stills: Vec<AuditStill>,
    pub segments: Vec<AuditSegment>,
}

/// `.autocut\watcher.lock`：避免 GUI 監看中與離線 `--autocut-batch` 互搶出片與 `.done`
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatcherLock {
    pub pid: u32,
    pub batch: bool,
    pub started_at_ms: u64,
    pub heartbeat_ms: u64,
    pub output_dir: String,
    pub rendering: bool,
}

/// 判斷鎖檔是否仍由另一個存活進程持有（同 PID、心跳逾期或 PID 已結束皆視為可接手）
pub fn is_lock_active(
    lock: &WatcherLock,
    self_pid: u32,
    now_ms: u64,
    pid_alive: impl Fn(u32) -> bool,
) -> bool {
    if lock.pid == 0 || lock.pid == self_pid {
        return false;
    }
    let stale_ms = WATCHER_LOCK_STALE_SECS * 1000;
    if now_ms.saturating_sub(lock.heartbeat_ms) > stale_ms {
        return false;
    }
    pid_alive(lock.pid)
}

/// `%LOCALAPPDATA%\tw.ebc.keyword-title-tool\last_autocut.json`：動態指向當天專案位置（不含金鑰）
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastAutocutPointer {
    pub schema_version: u32,
    pub date_tag: String,
    pub output_dir: String,
    pub stills_dir: String,
    pub watch_dir: String,
    pub audit_path: String,
    pub overrides_path: String,
    pub rerender_cfg_path: String,
    pub lock_path: String,
    pub render_status_path: String,
    pub watching: bool,
    pub pid: u32,
    pub updated_at_ms: u64,
}

/// `.autocut\render_status.json`：讓外部 AI 無需碰鎖檔就能判斷自動重出何時完成
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderStatusFile {
    pub running: bool,
    pub busy: bool,
    pub overrides_mtime_ms: u64,
    pub segments: BTreeMap<String, String>,
    pub updated_at_ms: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::autocut::{tc, FPS};

    #[test]
    fn manifest_round_trips_json() {
        let m = AuditManifest {
            schema_version: AUDIT_SCHEMA_VERSION,
            output_dir: r"C:\out".into(),
            stills_dir: r"C:\stills".into(),
            watch_dir: r"C:\watch".into(),
            overrides_path: r"C:\out\.autocut\mask_overrides.json".into(),
            rerender_cfg_path: r"C:\out\.autocut\rerender_cfg.json".into(),
            fps: FPS,
            stills: vec![AuditStill {
                index: 0,
                name: "a.jpg".into(),
                path: r"C:\stills\a.jpg".into(),
                segment: None,
                prefix_hint: None,
                layout: Layout::Full.into(),
                has_template: false,
                generic_template: false,
                pillarbox: Some((27, 53)),
                non_1080p: false,
                derived: false,
            }],
            segments: vec![AuditSegment {
                n: 1,
                state: "complete".into(),
                output_mp4: r"C:\out\第1段.mp4".into(),
                duration_sec: 120.5,
                rec_start_sec: Some(10.0),
                rec_end_sec: Some(130.5),
                pieces: vec![AuditPiece {
                    file: "REC-01.MXF".into(),
                    file_path: r"C:\out\.autocut\mxf_cache\REC-01.MXF".into(),
                    file_offset_sec: 10.0,
                    rec_start_sec: 10.0,
                    rec_end_sec: 130.5,
                    out_start_sec: 0.0,
                    out_end_sec: 120.5,
                }],
                masks: vec![AuditMask {
                    start_sec: 47.914,
                    end_sec: 61.061,
                    start_tc: tc(47.914),
                    end_tc: tc(61.061),
                    rec_start_sec: 57.914,
                    rec_end_sec: 71.061,
                    layout: Layout::Full.into(),
                    still_name: "a.jpg".into(),
                    still_path: r"C:\stills\a.jpg".into(),
                    source: "畫面相似".into(),
                }],
                cleared_masks: Vec::new(),
                ai_decisions: vec![AuditAiDecision {
                    start_sec: 61.061,
                    end_sec: 70.954,
                    start_tc: tc(61.061),
                    end_tc: tc(70.954),
                    kind: "相鄰鏡頭".into(),
                    accepted: false,
                    still_name: "a.jpg".into(),
                    note: "不同來源".into(),
                }],
                override_applied: false,
            }],
        };
        let s = serde_json::to_string_pretty(&m).unwrap();
        let back: AuditManifest = serde_json::from_str(&s).unwrap();
        assert_eq!(back, m);
        assert_eq!(back.schema_version, 1);
        assert_eq!(back.segments[0].masks[0].start_tc, "00:00:47.914");
    }

    #[test]
    fn watcher_lock_active_checks_pid_and_heartbeat() {
        let now = 1_000_000u64;
        let lock = WatcherLock {
            pid: 4242,
            batch: false,
            started_at_ms: now - 5_000,
            heartbeat_ms: now - 5_000,
            output_dir: r"C:\out".into(),
            rendering: true,
        };
        assert!(is_lock_active(&lock, 9999, now, |p| p == 4242));
        assert!(!is_lock_active(&lock, 4242, now, |_| true));
        assert!(!is_lock_active(&lock, 9999, now, |_| false));
        let stale = WatcherLock {
            heartbeat_ms: now - (WATCHER_LOCK_STALE_SECS * 1000 + 1),
            ..lock
        };
        assert!(!is_lock_active(&stale, 9999, now, |_| true));
    }

    #[test]
    fn pointer_and_render_status_round_trip() {
        let ptr = LastAutocutPointer {
            schema_version: AUDIT_SCHEMA_VERSION,
            date_tag: "1229".into(),
            output_dir: r"D:\out".into(),
            stills_dir: r"D:\stills".into(),
            watch_dir: r"D:\watch".into(),
            audit_path: r"D:\out\.autocut\audit.json".into(),
            overrides_path: r"D:\out\.autocut\mask_overrides.json".into(),
            rerender_cfg_path: r"D:\out\.autocut\rerender_cfg.json".into(),
            lock_path: r"D:\out\.autocut\watcher.lock".into(),
            render_status_path: r"D:\out\.autocut\render_status.json".into(),
            watching: true,
            pid: 1234,
            updated_at_ms: 99,
        };
        let ptr_back: LastAutocutPointer =
            serde_json::from_str(&serde_json::to_string(&ptr).unwrap()).unwrap();
        assert_eq!(ptr_back, ptr);

        let st = RenderStatusFile {
            running: true,
            busy: false,
            overrides_mtime_ms: 55,
            segments: BTreeMap::from([("4".into(), "done".into())]),
            updated_at_ms: 99,
        };
        let st_back: RenderStatusFile =
            serde_json::from_str(&serde_json::to_string(&st).unwrap()).unwrap();
        assert_eq!(st_back, st);
    }
}
