//! AI 遮罩覆寫檔（`.autocut\mask_overrides.json`）：不重寫 `.done`、不改原始比對邏輯，
//! 就能對指定段號精準排除誤遮、新增或延伸遮罩，或整段覆寫遮罩清單。

use super::plan::{MaskSeg, Segment};
use super::{secs, tc, Layout, FPS};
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
    #[serde(alias = "Overlay", alias = "透明疊加", alias = "原位", alias = "透明")]
    Overlay,
}

impl From<OverrideLayout> for Layout {
    fn from(v: OverrideLayout) -> Self {
        match v {
            OverrideLayout::Full => Layout::Full,
            OverrideLayout::Dual => Layout::Dual,
            OverrideLayout::Overlay => Layout::Overlay,
        }
    }
}

/// 將某一段在成品相對秒數 `at` 處拆成兩段（例如 23-2 拆成第 5、6 段）：
/// `shift` 省略時，若 `segment + 1` 已存在則自動把 `>= segment + 1` 往後順移 +1；空缺則直接補入。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SegmentSplitOverride {
    pub segment: usize,
    pub at: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shift: Option<bool>,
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
    /// 選填：直接覆寫或建立該段的側錄時間軸區間 `[rec_start_sec, rec_end_sec)`（秒）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rec_ranges: Option<Vec<(f64, f64)>>,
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub splits: Vec<SegmentSplitOverride>,
    #[serde(default)]
    pub segments: BTreeMap<String, SegmentOverride>,
}

impl MaskOverridesFile {
    pub fn segment(&self, n: usize) -> Option<&SegmentOverride> {
        self.segments.get(&n.to_string())
    }

    pub fn is_empty(&self) -> bool {
        self.segments.is_empty() && self.splits.is_empty()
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

/// 在遮罩規劃前套用段落切點覆寫（`rec_ranges` 與 `splits` 拆段），回傳人可讀紀錄行
pub fn apply_segment_geometry_overrides(
    segs: &mut Vec<Segment>,
    total_frames: usize,
    ov: &MaskOverridesFile,
) -> Vec<String> {
    let mut logs = Vec::new();
    for (key, seg_ov) in &ov.segments {
        let Some(ranges) = &seg_ov.rec_ranges else {
            continue;
        };
        let Ok(n) = key.parse::<usize>() else {
            logs.push(format!("★ AI 覆寫 rec_ranges 段號無效：{key}"));
            continue;
        };
        if !(1..=crate::render::MAX_SEGMENTS).contains(&n) {
            logs.push(format!("★ AI 覆寫 rec_ranges 段號超出範圍：{n}"));
            continue;
        }
        let mut pieces = Vec::new();
        for &(a, b) in ranges {
            if !a.is_finite() || !b.is_finite() || b <= a || a < 0.0 {
                logs.push(format!("★ 第 {n} 段 rec_ranges 無效區間：{a} – {b}"));
                continue;
            }
            let s = ((a * FPS).round() as usize).min(total_frames);
            let e = ((b * FPS).round() as usize).min(total_frames);
            if e.saturating_sub(s) >= MIN_OVERRIDE_MASK_FRAMES {
                pieces.push((s, e));
            }
        }
        if pieces.is_empty() {
            logs.push(format!("★ 第 {n} 段 rec_ranges 沒有有效側錄格數，略過"));
            continue;
        }
        match segs.iter_mut().find(|s| s.n == n) {
            Some(existing) => {
                existing.pieces = pieces.clone();
                existing.start_ok = true;
                existing.end_ok = true;
            }
            None => segs.push(Segment {
                n,
                pieces: pieces.clone(),
                start_ok: true,
                end_ok: true,
            }),
        }
        let summary = pieces
            .iter()
            .map(|&(s, e)| format!("{}–{}", tc(secs(s)), tc(secs(e))))
            .collect::<Vec<_>>()
            .join(", ");
        logs.push(format!("第 {n} 段 AI 切點覆寫（rec_ranges）：{summary}"));
    }
    segs.sort_by_key(|s| s.n);

    for sp in &ov.splits {
        if !(1..crate::render::MAX_SEGMENTS).contains(&sp.segment) {
            logs.push(format!("★ AI 拆段段號超出範圍：{}", sp.segment));
            continue;
        }
        let Some(idx) = segs.iter().position(|s| s.n == sp.segment) else {
            logs.push(format!("★ AI 拆段找不到第 {} 段", sp.segment));
            continue;
        };
        let Some(cut_f) = sec_to_frame(&segs[idx].pieces, sp.at) else {
            logs.push(format!(
                "★ AI 拆段第 {} 段切點超出段長：{:.3}s",
                sp.segment, sp.at
            ));
            continue;
        };
        let mut left = Vec::new();
        let mut right = Vec::new();
        for &(s, e) in &segs[idx].pieces {
            if e <= cut_f {
                left.push((s, e));
            } else if s >= cut_f {
                right.push((s, e));
            } else {
                left.push((s, cut_f));
                right.push((cut_f, e));
            }
        }
        let left_frames: usize = left.iter().map(|(s, e)| e.saturating_sub(*s)).sum();
        let right_frames: usize = right.iter().map(|(s, e)| e.saturating_sub(*s)).sum();
        if left_frames < MIN_OVERRIDE_MASK_FRAMES || right_frames < MIN_OVERRIDE_MASK_FRAMES {
            logs.push(format!(
                "★ AI 拆段第 {} 段切點 {:.3}s 太靠邊界，略過",
                sp.segment, sp.at
            ));
            continue;
        }
        let next_n = sp.segment + 1;
        let next_exists = segs.iter().any(|s| s.n == next_n);
        let do_shift = sp.shift.unwrap_or(next_exists);
        if do_shift {
            if segs
                .iter()
                .any(|s| s.n >= next_n && s.n >= crate::render::MAX_SEGMENTS)
            {
                logs.push(format!(
                    "★ AI 拆段第 {} 段順移後會超過上限 {} 段，略過",
                    sp.segment,
                    crate::render::MAX_SEGMENTS
                ));
                continue;
            }
            for s in segs.iter_mut() {
                if s.n >= next_n {
                    s.n += 1;
                }
            }
        } else if next_exists {
            segs.retain(|s| s.n != next_n);
        }
        let pos = segs.iter().position(|s| s.n == sp.segment).unwrap();
        let orig_end_ok = segs[pos].end_ok;
        segs[pos].pieces = left;
        segs[pos].end_ok = true;
        segs.push(Segment {
            n: next_n,
            pieces: right,
            start_ok: true,
            end_ok: orig_end_ok,
        });
        segs.sort_by_key(|s| s.n);
        logs.push(format!(
            "第 {} 段 AI 拆段：於段內 {}（側錄 {}）拆為第 {}、{} 段{}",
            sp.segment,
            tc(sp.at),
            tc(secs(cut_f)),
            sp.segment,
            next_n,
            if do_shift && next_exists {
                "（後續段落順移 +1）"
            } else {
                ""
            }
        ));
    }
    logs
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
                tc(secs(cs)),
                tc(secs(ce)),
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
            rec_ranges: None,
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
            rec_ranges: None,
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
            rec_ranges: None,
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

    #[test]
    fn overlay_layout_aliases_and_geometry_splits_and_rec_ranges() {
        let raw = r#"{
            "version": 1,
            "splits": [{"segment": 5, "at": 10.0}],
            "segments": {
                "1": {
                    "add": [
                        {"start": 1.0, "end": 5.0, "still": "關鍵遮版(小).png", "layout": "overlay"},
                        {"start": 6.0, "end": 9.0, "still": "card.png", "layout": "透明疊加"}
                    ]
                },
                "2": {
                    "rec_ranges": [[20.0, 40.0]]
                }
            }
        }"#;
        let parsed = parse_overrides(raw).unwrap();
        assert!(!parsed.is_empty());
        assert_eq!(parsed.splits.len(), 1);
        let s1 = parsed.segment(1).unwrap();
        assert_eq!(s1.add[0].layout.map(Layout::from), Some(Layout::Overlay));
        assert_eq!(s1.add[1].layout.map(Layout::from), Some(Layout::Overlay));
        assert_eq!(
            parsed.segment(2).unwrap().rec_ranges,
            Some(vec![(20.0, 40.0)])
        );

        // 6 段節目中把 23-2（第 5 段，1000..2000 格）在段內第 300 格拆兩段：
        // 原第 6 段（23-3，2500..3000 格）自動順移成第 7 段
        let mut segs = vec![
            Segment {
                n: 4,
                pieces: vec![(100, 800)],
                start_ok: true,
                end_ok: true,
            },
            Segment {
                n: 5,
                pieces: vec![(1000, 2000)],
                start_ok: true,
                end_ok: true,
            },
            Segment {
                n: 6,
                pieces: vec![(2500, 3000)],
                start_ok: true,
                end_ok: true,
            },
        ];
        let ov_split = MaskOverridesFile {
            version: 1,
            splits: vec![SegmentSplitOverride {
                segment: 5,
                at: secs(300),
                shift: None,
            }],
            segments: BTreeMap::from([(
                "2".into(),
                SegmentOverride {
                    rec_ranges: Some(vec![(secs(10), secs(50))]),
                    ..Default::default()
                },
            )]),
        };
        let logs = apply_segment_geometry_overrides(&mut segs, 4000, &ov_split);
        assert_eq!(logs.len(), 2, "{logs:?}");
        assert_eq!(
            segs.iter()
                .map(|s| (s.n, s.pieces.clone(), s.complete()))
                .collect::<Vec<_>>(),
            vec![
                (2, vec![(10, 50)], true),
                (4, vec![(100, 800)], true),
                (5, vec![(1000, 1300)], true),
                (6, vec![(1300, 2000)], true),
                (7, vec![(2500, 3000)], true),
            ]
        );

        // 若文稿已先建成 7 段（第 6 段空缺，只有 5 與 7），拆第 5 段時直接填入第 6 段，不順移第 7 段
        let mut pre_seven = vec![
            Segment {
                n: 5,
                pieces: vec![(1000, 2000)],
                start_ok: true,
                end_ok: true,
            },
            Segment {
                n: 7,
                pieces: vec![(2500, 3000)],
                start_ok: true,
                end_ok: true,
            },
        ];
        let ov_fill = MaskOverridesFile {
            version: 1,
            splits: vec![SegmentSplitOverride {
                segment: 5,
                at: secs(400),
                shift: None,
            }],
            segments: BTreeMap::new(),
        };
        apply_segment_geometry_overrides(&mut pre_seven, 4000, &ov_fill);
        assert_eq!(
            pre_seven
                .iter()
                .map(|s| (s.n, s.pieces[0]))
                .collect::<Vec<_>>(),
            vec![(5, (1000, 1400)), (6, (1400, 2000)), (7, (2500, 3000))]
        );
    }
}
