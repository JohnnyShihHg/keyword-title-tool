//! AI 遮罩覆寫檔（`.autocut\mask_overrides.json`）：不重寫 `.done`、不改原始比對邏輯，
//! 就能對指定段號精準排除誤遮、新增或延伸遮罩，或整段覆寫遮罩清單。

use super::plan::MaskSeg;
use super::{secs, Layout, FPS};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// 輸出資料夾 `.autocut\` 底下的 AI 遮罩覆寫檔名
pub const OVERRIDES_FILE: &str = "mask_overrides.json";

/// `exclude` 裁剪後殘留短於此格數（約 0.1 秒）的遮罩碎片直接丟掉，避免留下 1～2 格閃爍
const MIN_OVERRIDE_MASK_FRAMES: usize = 3;

/// 覆寫模式：`patch` 在自動規劃結果上增刪（預設）；`replace` 清空自動遮罩只保留 `add`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OverrideMode {
    #[default]
    Patch,
    Replace,
}

/// 覆寫檔專用的版型欄（避免更動既有的 `Layout` 序列化格式）
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OverrideLayout {
    #[serde(alias = "Full", alias = "滿版")]
    Full,
    #[serde(alias = "Dual", alias = "雙框")]
    Dual,
}

impl From<OverrideLayout> for Layout {
    fn from(v: OverrideLayout) -> Self {
        match v {
            OverrideLayout::Full => Layout::Full,
            OverrideLayout::Dual => Layout::Dual,
        }
    }
}

/// 新增／延伸／替換的一段遮罩（秒數一律為該段成品 MP4 內的相對秒數）
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OverrideAdd {
    pub start: f64,
    pub end: f64,
    /// 靜圖資料夾內的檔名，或任意圖片的完整路徑
    pub still: String,
    #[serde(default)]
    pub layout: Option<OverrideLayout>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SegmentOverride {
    #[serde(default)]
    pub mode: OverrideMode,
    /// 要從該段移除的成品相對秒數區間 `[start, end)`
    #[serde(default)]
    pub exclude: Vec<(f64, f64)>,
    /// 要新增／覆蓋的遮罩區間
    #[serde(default)]
    pub add: Vec<OverrideAdd>,
}

fn default_version() -> u32 {
    1
}

/// `.autocut\mask_overrides.json` 頂層結構（`segments` 的鍵接受字串 `"1"`）
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MaskOverridesFile {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub segments: BTreeMap<String, SegmentOverride>,
}

impl MaskOverridesFile {
    pub fn segment(&self, n: usize) -> Option<&SegmentOverride> {
        self.segments.get(&n.to_string())
    }

    pub fn is_empty(&self) -> bool {
        self.segments.is_empty()
    }
}

/// 解析 `mask_overrides.json`（容許 UTF-8 BOM）
pub fn parse_overrides(json: &str) -> Result<MaskOverridesFile, String> {
    let trimmed = json.trim_start_matches('\u{feff}');
    serde_json::from_str(trimmed).map_err(|e| format!("mask_overrides.json 格式錯誤：{e}"))
}

/// 成品段內相對秒數 → 側錄時間軸格數（跨多段 `pieces` 時自動跳過中間被剪掉的區間）
pub fn sec_to_frame(pieces: &[(usize, usize)], t: f64) -> Option<usize> {
    if t < 0.0 || !t.is_finite() {
        return None;
    }
    let mut acc = 0.0;
    for &(s, e) in pieces {
        let d = secs(e.saturating_sub(s));
        if t <= acc + d + 1e-6 {
            let local = ((t - acc).max(0.0) * FPS).round() as usize;
            return Some(s + local.min(e.saturating_sub(s)));
        }
        acc += d;
    }
    None
}

/// 從 `masks` 扣掉所有與 `excludes` 重疊的區間；短於 `MIN_OVERRIDE_MASK_FRAMES` 的碎片丟掉
pub fn subtract_ranges(masks: &mut Vec<MaskSeg>, excludes: &[(usize, usize)]) {
    if excludes.is_empty() {
        return;
    }
    let mut out = Vec::with_capacity(masks.len());
    for m in masks.drain(..) {
        let mut kept = vec![(m.start, m.end)];
        for &(es, ee) in excludes {
            if ee <= es {
                continue;
            }
            let mut next = Vec::with_capacity(kept.len());
            for (ks, ke) in kept {
                if ee <= ks || es >= ke {
                    next.push((ks, ke));
                } else {
                    if es > ks {
                        next.push((ks, es));
                    }
                    if ee < ke {
                        next.push((ee, ke));
                    }
                }
            }
            kept = next;
            if kept.is_empty() {
                break;
            }
        }
        for (ks, ke) in kept {
            if ke.saturating_sub(ks) >= MIN_OVERRIDE_MASK_FRAMES {
                let mut part = m.clone();
                part.start = ks;
                part.end = ke;
                out.push(part);
            }
        }
    }
    *masks = out;
}

fn clip_range_to_pieces(pieces: &[(usize, usize)], a: usize, b: usize) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    for &(s, e) in pieces {
        let (x, y) = (a.max(s), b.min(e));
        if y > x {
            out.push((x, y));
        }
    }
    out
}

fn merge_adjacent_masks(masks: &mut Vec<MaskSeg>) {
    masks.sort_by_key(|m| (m.start, m.end));
    let mut merged: Vec<MaskSeg> = Vec::with_capacity(masks.len());
    for m in masks.drain(..) {
        if let Some(last) = merged.last_mut() {
            if last.layout == m.layout
                && last.still == m.still
                && last.rotate_pool == m.rotate_pool
                && m.start <= last.end
            {
                last.end = last.end.max(m.end);
                if m.note == Some("AI 覆寫") {
                    last.note = Some("AI 覆寫");
                }
                continue;
            }
        }
        merged.push(m);
    }
    *masks = merged;
}

/// 將單段 `SegmentOverride` 套用到規劃好的 `masks`，回傳人可讀的紀錄／警告行
pub fn apply_segment_override(
    masks: &mut Vec<MaskSeg>,
    pieces: &[(usize, usize)],
    ov: &SegmentOverride,
    mut resolve_still: impl FnMut(&str, Option<Layout>) -> Result<(usize, Layout), String>,
) -> Vec<String> {
    let mut logs = Vec::new();
    let seg_end = pieces.last().map(|p| p.1);
    if ov.mode == OverrideMode::Replace {
        let removed = masks.len();
        masks.clear();
        logs.push(format!(
            "AI 覆寫（replace）：已清空原有 {removed} 段自動遮罩"
        ));
    }
    let mut excludes = Vec::new();
    for &(a, b) in &ov.exclude {
        if !a.is_finite() || !b.is_finite() || b <= a {
            logs.push(format!("★ AI 覆寫 exclude 無效區間：{a} – {b}"));
            continue;
        }
        let Some(s) = sec_to_frame(pieces, a) else {
            logs.push(format!("★ AI 覆寫 exclude 起點超出段長：{a:.3}s"));
            continue;
        };
        let Some(e) = sec_to_frame(pieces, b).or(seg_end) else {
            continue;
        };
        if e > s {
            excludes.extend(clip_range_to_pieces(pieces, s, e));
        }
    }
    if !excludes.is_empty() {
        subtract_ranges(masks, &excludes);
        logs.push(format!("AI 覆寫：已套用 {} 處排除區間", excludes.len()));
    }
    for item in &ov.add {
        if !item.start.is_finite() || !item.end.is_finite() || item.end <= item.start {
            logs.push(format!(
                "★ AI 覆寫 add 無效區間：{} – {}",
                item.start, item.end
            ));
            continue;
        }
        let hint = item.layout.map(Layout::from);
        let (still_idx, layout) = match resolve_still(&item.still, hint) {
            Ok(x) => x,
            Err(e) => {
                logs.push(format!("★ AI 覆寫 add 找不到圖 {}：{e}", item.still));
                continue;
            }
        };
        let Some(s) = sec_to_frame(pieces, item.start) else {
            logs.push(format!("★ AI 覆寫 add 起點超出段長：{:.3}s", item.start));
            continue;
        };
        let Some(e) = sec_to_frame(pieces, item.end).or(seg_end) else {
            continue;
        };
        let clipped = clip_range_to_pieces(pieces, s, e);
        if clipped.is_empty() {
            continue;
        }
        subtract_ranges(masks, &clipped);
        for (cs, ce) in clipped {
            masks.push(MaskSeg {
                start: cs,
                end: ce,
                layout,
                still: still_idx,
                by_label: false,
                iou: 1.0,
                ai: false,
                note: Some("AI 覆寫"),
                rotate_pool: Vec::new(),
            });
            logs.push(format!(
                "AI 覆寫：{} – {} {}套用 {}",
                super::tc(secs(cs)),
                super::tc(secs(ce)),
                layout.zh(),
                item.still
            ));
        }
    }
    merge_adjacent_masks(masks);
    logs
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mask(start: usize, end: usize, still: usize, layout: Layout) -> MaskSeg {
        MaskSeg {
            start,
            end,
            layout,
            still,
            by_label: false,
            iou: 0.9,
            ai: false,
            note: None,
            rotate_pool: Vec::new(),
        }
    }

    #[test]
    fn parse_valid_and_bom_and_aliases() {
        let raw = "\u{feff}{\
            \"version\": 1,\
            \"segments\": {\
                \"1\": {\
                    \"mode\": \"patch\",\
                    \"exclude\": [[318.2, 321.0]],\
                    \"add\": [{\"start\": 67.5, \"end\": 71.0, \"still\": \"cuba02.jpg\", \"layout\": \"滿版\"}]\
                },\
                \"2\": {\
                    \"mode\": \"replace\",\
                    \"add\": [{\"start\": 10.0, \"end\": 15.0, \"still\": \"x.jpg\", \"layout\": \"Dual\"}]\
                }\
            }\
        }";
        let parsed = parse_overrides(raw).unwrap();
        assert_eq!(parsed.version, 1);
        let s1 = parsed.segment(1).unwrap();
        assert_eq!(s1.mode, OverrideMode::Patch);
        assert_eq!(s1.exclude, vec![(318.2, 321.0)]);
        assert_eq!(s1.add[0].layout.map(Layout::from), Some(Layout::Full));
        let s2 = parsed.segment(2).unwrap();
        assert_eq!(s2.mode, OverrideMode::Replace);
        assert_eq!(s2.add[0].layout.map(Layout::from), Some(Layout::Dual));
        assert!(parsed.segment(3).is_none());
    }

    #[test]
    fn subtract_removes_trims_splits_and_drops_sliver() {
        let mut ms = vec![
            mask(100, 200, 0, Layout::Full),
            mask(300, 400, 1, Layout::Full),
            mask(500, 600, 2, Layout::Full),
            mask(700, 720, 3, Layout::Full),
        ];
        // 移除整段 100..200、裁頭 300..330、切開 500..600 中間 530..570、裁到剩 2 格 700..702
        subtract_ranges(&mut ms, &[(100, 200), (290, 330), (530, 570), (702, 725)]);
        assert_eq!(
            ms.iter()
                .map(|m| (m.start, m.end, m.still))
                .collect::<Vec<_>>(),
            vec![(330, 400, 1), (500, 530, 2), (570, 600, 2)]
        );
    }

    #[test]
    fn add_extends_and_merges_adjacent_same_still() {
        let pieces = vec![(100, 4000)];
        let mut ms = vec![mask(100 + 1800, 100 + 2025, 2, Layout::Full)];
        let ov = SegmentOverride {
            mode: OverrideMode::Patch,
            exclude: vec![],
            add: vec![OverrideAdd {
                start: secs(2025),
                end: secs(2127),
                still: "cuba02.jpg".into(),
                layout: Some(OverrideLayout::Full),
            }],
        };
        let notes = apply_segment_override(&mut ms, &pieces, &ov, |name, lay| {
            assert_eq!(name, "cuba02.jpg");
            Ok((2, lay.unwrap_or(Layout::Full)))
        });
        assert!(!notes.is_empty());
        assert_eq!(ms.len(), 1);
        assert_eq!(ms[0].start, 1900);
        assert_eq!(ms[0].end, 2227);
        assert_eq!(ms[0].still, 2);
    }

    #[test]
    fn add_replaces_conflicting_mask_in_middle() {
        let pieces = vec![(0, 1000)];
        let mut ms = vec![mask(100, 500, 0, Layout::Full)];
        let ov = SegmentOverride {
            mode: OverrideMode::Patch,
            exclude: vec![],
            add: vec![OverrideAdd {
                start: secs(200),
                end: secs(300),
                still: "other.jpg".into(),
                layout: None,
            }],
        };
        apply_segment_override(&mut ms, &pieces, &ov, |_, _| Ok((1, Layout::Full)));
        assert_eq!(
            ms.iter()
                .map(|m| (m.start, m.end, m.still))
                .collect::<Vec<_>>(),
            vec![(100, 200, 0), (200, 300, 1), (300, 500, 0)]
        );
    }

    #[test]
    fn replace_mode_discards_auto_masks() {
        let pieces = vec![(0, 1000)];
        let mut ms = vec![
            mask(100, 200, 0, Layout::Full),
            mask(300, 400, 1, Layout::Full),
        ];
        let ov = SegmentOverride {
            mode: OverrideMode::Replace,
            exclude: vec![],
            add: vec![OverrideAdd {
                start: secs(500),
                end: secs(600),
                still: "only.jpg".into(),
                layout: None,
            }],
        };
        apply_segment_override(&mut ms, &pieces, &ov, |_, _| Ok((9, Layout::Full)));
        assert_eq!(ms.len(), 1);
        assert_eq!((ms[0].start, ms[0].end, ms[0].still), (500, 600, 9));
    }

    #[test]
    fn sec_to_frame_crosses_multi_piece_gap() {
        // 第 1 段 100..400（300 格 ≈ 10.01s），剪掉廣告 400..1000，第 2 段 1000..1300
        let pieces = vec![(100, 400), (1000, 1300)];
        assert_eq!(sec_to_frame(&pieces, 0.0), Some(100));
        assert_eq!(sec_to_frame(&pieces, secs(300)), Some(400));
        assert_eq!(sec_to_frame(&pieces, secs(310)), Some(1010));
        assert_eq!(sec_to_frame(&pieces, secs(650)), None);
    }
}
