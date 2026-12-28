//! 給 AI 稽查用的結構化索引檔（`.autocut\audit.json`）：一次列出每段成品路徑、時間軸對照、
//! 所有遮罩區間（成品相對秒數與側錄秒數）、AI 補判紀錄與靜圖清單。

use super::Layout;
use serde::{Deserialize, Serialize};

/// 輸出資料夾 `.autocut\` 底下的稽查索引檔名
pub const AUDIT_FILE: &str = "audit.json";

/// 索引格式版本
pub const AUDIT_SCHEMA_VERSION: u32 = 1;

/// `audit.json` 版型欄位（跟既有 `Layout` 序列化格式相容：`Full` / `Dual`）
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AuditLayout {
    Full,
    Dual,
}

impl From<Layout> for AuditLayout {
    fn from(v: Layout) -> Self {
        match v {
            Layout::Full => AuditLayout::Full,
            Layout::Dual => AuditLayout::Dual,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AuditStill {
    pub index: usize,
    pub name: String,
    pub path: String,
    pub layout: AuditLayout,
    pub has_template: bool,
    pub derived: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AuditPiece {
    pub file: String,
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
                layout: Layout::Full.into(),
                has_template: false,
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
}
