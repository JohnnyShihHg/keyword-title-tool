//! 遮罩規劃、夾心補洞、跨段重播偵測與輪播。

use super::super::stills::StillSet;
use super::super::{FrameInfo, Layout, FLASH_LUMA, FPS, LABEL_IOU, LABEL_IOU_STRONG, SIM_NCC};
use super::{
    best_still_by_score, for_segment, is_any_cut, is_cut, layout_spans, matches_label, mostly,
    runs, shots, smooth_layouts, top_vote, MaskSeg, Segment,
};
use std::collections::BTreeSet;

/// 整個鏡頭遮的時候，最多從命中的格往前後各延伸幾秒（鏡頭切換漏判時不會一路遮下去）
pub const SHOT_EXTEND_SECS: f64 = 15.0;
/// 整個鏡頭遮的時候，「還看得到同一個來源字」的門檻（比 LABEL_IOU 寬：只是確認還在同一支影片，不是拿來單獨判斷）
pub const SHOT_LABEL_IOU: f32 = 0.4;

/// 來源字只有普通像（LABEL_IOU）時，畫面也要跟那個來源的靜圖有這麼像才算命中
pub const LABEL_WITH_SIM: f32 = 0.6;
/// 靜圖有專屬（兩行以上）來源字樣板卻對不到時，純靠畫面相似直接硬遮的門檻（中間灰色地帶交給 AI）
pub const SIM_NCC_WITH_LABEL: f32 = 0.90;
/// 放在「每段都比」（未指定段落子資料夾）的小框衍生圖（`from_full`）只比 80×45 左框灰階、不看來源字，
/// 提高命中門檻避免跨段誤遮（如 23-2 跳傘圖誤遮第 1 段）；放進「第N段」子資料夾後仍維持一般 `SIM_NCC`
pub const GLOBAL_DERIVED_BOX_SIM_NCC: f32 = 0.90;

/// 真的雙框截圖分數有滿版圖小框版本的這麼多，就用真的截圖蓋（11/20 第 2 段：Still019 對 Still020（小框））
pub const REAL_STILL_PREFER: f32 = 0.85;
/// 靠畫面相似命中（SIM_NCC）的遮罩，往前後延伸到相似度還有這麼高的格（雙框只有左框在換，整張畫面看不出鏡頭切換）
pub const SIM_EXTEND: f32 = 0.55;
/// 靠畫面相似延伸遮罩（SIM_EXTEND）從原命中段前後最多各延伸幾秒（避免相似背景一路延燒整場）
pub const SIM_EXTEND_SECS: usize = 10;

/// 夾心空檔最長幾秒（前後都在遮，中間這幾秒直接補）
pub const SANDWICH_SECS: f64 = 8.0;
/// 兩段同版型遮罩之間不到這麼短的縫，即使有鏡頭切換也只是甩鏡／轉場閃過幾格（不可能是棚內），直接補起來（12/18 10／12 格閃現）
pub const MICRO_GAP_SECS: f64 = 0.50;
pub const SANDWICH_NOTE: &str = "補上夾在中間的空檔";

/// 別段的素材在這段重播的證據門檻與最短連續秒數
pub const REUSE_SIM: f32 = 0.85;
pub const REUSE_SIM_NO_LABEL: f32 = 0.92;
pub const REUSE_SECS: f64 = 1.0;

/// 來源字命中：兩行專屬來源字 IoU 夠高，或普通像且畫面也有幾分像（單行通用字完全不當證據）
pub fn label_hit(f: &FrameInfo, set: &StillSet) -> bool {
    if f.tmpl < 0 {
        return false;
    }
    let t = &set.templates[f.tmpl as usize];
    if t.generic || t.stills.is_empty() {
        return false;
    }
    if f.iou >= LABEL_IOU_STRONG {
        return true;
    }
    f.iou >= LABEL_IOU && t.stills.iter().any(|&k| f.sims[k] >= LABEL_WITH_SIM)
}

/// 這一格是否靠「畫面相似」命中第 `k` 張靜圖
pub fn sim_hit_still(f: &FrameInfo, set: &StillSet, k: usize) -> bool {
    let sim = f.sims.get(k).copied().unwrap_or(0.0);
    if sim < SIM_NCC {
        return false;
    }
    let Some(st) = set.stills.get(k) else {
        return true;
    };
    if st.from_full && st.segment.is_none() && sim < GLOBAL_DERIVED_BOX_SIM_NCC {
        return false;
    }
    if sim >= SIM_NCC_WITH_LABEL {
        return true;
    }
    let Some(t) = st.template else {
        // 12/28 第 4 段：無來源字靜圖（模糊側邊直式）不可在 0.80–0.89 壓過明確兩行來源字畫面
        return st.derived() || f.label_lines < 2;
    };
    if set.templates[t].generic {
        // 12/28 第 4 段：伊朗汽車起火（兩行來源字）誤配古巴單行「翻攝 X」模糊側邊靜圖（最高 0.849），要求 >= SIM_NCC_WITH_LABEL
        return st.derived() || f.label_lines < 2;
    }
    matches_label(f, set, t, SHOT_LABEL_IOU)
}

/// 這一格是否靠「畫面相似」命中任一張靜圖
pub fn sim_hit(f: &FrameInfo, set: &StillSet) -> bool {
    (0..set.stills.len()).any(|k| sim_hit_still(f, set, k))
}

pub fn plan_masks(frames: &[FrameInfo], set: &StillSet, range: (usize, usize)) -> Vec<MaskSeg> {
    let stills = &set.stills;
    let (r0, r1) = range;
    let fps = FPS as usize;
    let two_sec = 2 * fps;
    // 閃光格（亮度突變）沿用前一格
    let mut hit = vec![false; r1 - r0];
    for i in r0..r1 {
        let f = &frames[i];
        let flash = i > 0 && (f.luma - frames[i - 1].luma).abs() > FLASH_LUMA;
        let h = label_hit(f, set) || sim_hit(f, set);
        hit[i - r0] = if flash && i > r0 { hit[i - r0 - 1] } else { h };
    }
    let mut lay: Vec<Layout> = frames[r0..r1].iter().map(|f| f.layout).collect();
    smooth_layouts(&mut lay);
    let layout_at = |i: usize| lay[i - r0];
    // 滿版：畫面跟靜圖幾乎一樣就遮整個鏡頭；有來源字的只延伸到還看得到同一個來源字（斷 1 秒內不算）
    let lim = (SHOT_EXTEND_SECS * FPS) as usize;
    for (a, b) in shots(frames, (r0, r1)) {
        let matched: Vec<usize> = (a..b)
            .filter(|&i| layout_at(i) == Layout::Full && sim_hit(&frames[i], set))
            .collect();
        let (Some(&m0), Some(&m1)) = (matched.first(), matched.last()) else {
            continue;
        };
        let labels: BTreeSet<usize> = matched
            .iter()
            .flat_map(|&i| (0..stills.len()).filter(move |&k| sim_hit_still(&frames[i], set, k)))
            .filter_map(|k| stills[k].template)
            .collect();
        let same_label = |i: usize| {
            let f = &frames[i];
            labels.is_empty()
                || labels
                    .iter()
                    .any(|&t| matches_label(f, set, t, SHOT_LABEL_IOU))
        };
        let (lo, hi) = (a.max(m0.saturating_sub(lim)), b.min(m1 + lim));
        let reach = |range: &mut dyn Iterator<Item = usize>| {
            let (mut last, mut miss) = (None, 0);
            for i in range {
                if same_label(i) {
                    last = Some(i);
                    miss = 0;
                } else {
                    miss += 1;
                    if miss > fps {
                        break;
                    }
                }
            }
            last
        };
        let start = reach(&mut (lo..m0).rev()).unwrap_or(m0);
        let end = reach(&mut (m1 + 1..hi)).map_or(m1 + 1, |i| i + 1);
        for i in start..end {
            if layout_at(i) == Layout::Full {
                hit[i - r0] = true;
            }
        }
    }
    let evidence = |f: &FrameInfo| label_hit(f, set) || sim_hit(f, set);

    let mut segs: Vec<MaskSeg> = Vec::new();
    for (s, e) in runs(&hit, two_sec, 4) {
        let (mut s, mut e) = (s + r0, e + r0);
        // 靠畫面相似命中的靜圖：往前後延伸到「還算像」為止
        let ks: Vec<usize> = (0..stills.len())
            .filter(|&k| frames[s..e].iter().any(|f| sim_hit_still(f, set, k)))
            .collect();
        if !ks.is_empty() {
            let like = |i: usize| ks.iter().any(|&k| frames[i].sims[k] >= SIM_EXTEND);
            let lim = SIM_EXTEND_SECS * fps;
            let (s0, e0) = (s, e);
            while s > r0 && s0 - s < lim && like(s - 1) {
                s -= 1;
            }
            while e < r1 && e - e0 < lim && like(e) {
                e += 1;
            }
        }
        let start = (s.saturating_sub(5 * fps).max(r0)..=s)
            .rev()
            .find(|&c| is_cut(frames, c))
            .unwrap_or(s);
        let end = (e..(e + two_sec).min(r1))
            .find(|&c| is_cut(frames, c))
            .unwrap_or(e);
        for (a, b, layout) in layout_spans(&lay[start - r0..end - r0]) {
            let (i, j) = (start + a, start + b);
            // 本身沒有證據（補洞／延伸）→ 沿用前一段（沒有相連的前段就不遮）
            if !frames[i..j].iter().any(evidence) {
                if let Some(last) = segs.last_mut().filter(|l| l.end >= i && l.layout == layout) {
                    last.end = last.end.max(j);
                }
                continue;
            }
            if let Some(last) = segs
                .last_mut()
                .filter(|l| j - i < 10 && l.end >= i && l.layout == layout)
            {
                last.end = last.end.max(j);
                continue;
            }
            let max_iou = frames[i..j]
                .iter()
                .filter(|f| label_hit(f, set))
                .map(|f| f.iou)
                .fold(0f32, f32::max);
            let top_tmpl = top_vote(
                frames[i..j]
                    .iter()
                    .filter(|f| label_hit(f, set))
                    .map(|f| f.tmpl),
            );
            let by_label = top_tmpl.is_some();
            let pool: Vec<usize> = if let Some((t, _)) = top_tmpl {
                set.templates[t as usize].stills.clone()
            } else {
                // 只從這截真的靠畫面相似命中的靜圖裡挑，避免沒命中的別場靜圖靠整段平均分搶走（12/18 停車場被電梯圖搶走）
                let matched: Vec<usize> = (0..stills.len())
                    .filter(|&k| {
                        !set.is_off(k) && frames[i..j].iter().any(|f| sim_hit_still(f, set, k))
                    })
                    .collect();
                if matched.is_empty() {
                    (0..stills.len()).filter(|&k| !set.is_off(k)).collect()
                } else {
                    matched
                }
            };
            let same: Vec<usize> = pool
                .iter()
                .copied()
                .filter(|&k| stills[k].layout == layout)
                .collect();
            let pool = if same.is_empty() { pool } else { same };
            let (mut still, best_score) =
                best_still_by_score(&frames[i..j], pool.iter().copied()).unwrap();
            // 真的小框截圖跟滿版圖的小框版本都比到時，優先用真的截圖
            if stills[still].derived() {
                if let Some((real, _)) = best_still_by_score(
                    &frames[i..j],
                    (0..stills.len()).filter(|&k| {
                        !set.is_off(k) && stills[k].layout == layout && !stills[k].derived()
                    }),
                )
                .filter(|&(_, sc)| sc >= best_score * REAL_STILL_PREFER)
                {
                    still = real;
                }
            }
            if let Some(last) = segs.last_mut().filter(|l| {
                l.layout == layout && l.still == still && i >= l.start && i <= l.end + two_sec
            }) {
                last.end = last.end.max(j);
                last.by_label |= by_label;
                last.iou = last.iou.max(max_iou);
                continue;
            }
            segs.push(MaskSeg {
                start: i,
                end: j,
                layout,
                still,
                by_label,
                iou: max_iou,
                ai: false,
                note: None,
                rotate_pool: Vec::new(),
            });
        }
    }
    // 雙框相隔 ≤ 8 秒且中間一直是雙框，或滿版同一張靜圖相隔 ≤ 8 秒且沒換鏡頭 → 併成一段
    segs.sort_by_key(|m| (m.start, m.end));
    let mut merged: Vec<MaskSeg> = Vec::new();
    for mut m in segs {
        if let Some(last) = merged.last_mut() {
            if m.start < last.end {
                if m.layout == last.layout && (m.layout == Layout::Dual || m.still == last.still) {
                    last.end = last.end.max(m.end);
                    last.by_label |= m.by_label;
                    last.iou = last.iou.max(m.iou);
                    continue;
                }
                m.start = last.end;
                if m.start >= m.end {
                    continue;
                }
            }
            let cut_between = (last.end.saturating_sub(3).max(r0 + 1)..(m.start + 3).min(r1))
                .any(|i| is_any_cut(frames, i));
            let near = m.layout == last.layout
                && m.start >= last.end
                && m.start - last.end <= 8 * fps
                && (last.end..m.start).all(|i| layout_at(i) == m.layout)
                && (m.start == last.end || !cut_between);
            if near && (m.layout == Layout::Dual || m.still == last.still) {
                last.end = last.end.max(m.end);
                last.by_label |= m.by_label;
                last.iou = last.iou.max(m.iou);
                continue;
            }
        }
        merged.push(m);
    }
    merged
}

/// 一段的所有遮罩（每個片段分開規劃）
pub fn segment_masks(frames: &[FrameInfo], set: &StillSet, seg: &Segment) -> Vec<MaskSeg> {
    if let Some((frames, set)) = for_segment(frames, set, seg) {
        return segment_masks(&frames, &set, seg);
    }
    seg.pieces
        .iter()
        .flat_map(|&p| fill_sandwich_gaps(frames, &plan_masks(frames, set, p)))
        .collect()
}

/// 補上兩段同版型遮罩之間 ≤ MICRO_GAP_SECS（約 9 格）的極短閃現（12/18 停車場 1／5／8 格縫隙）
pub fn fill_micro_gaps(frames: &[FrameInfo], masks: &[MaskSeg]) -> Vec<MaskSeg> {
    let lim = (MICRO_GAP_SECS * FPS).round() as usize;
    let mut out: Vec<MaskSeg> = Vec::new();
    for m in masks {
        let m = m.clone();
        if let Some(last) = out.last_mut() {
            let (g0, g1) = (last.end, m.start);
            if g1 > g0
                && g1 - g0 <= lim
                && last.layout == m.layout
                && g1 <= frames.len()
                && mostly(
                    &frames[g0..g1],
                    |f| f.program && f.layout == last.layout,
                    9,
                    10,
                )
            {
                if last.still == m.still {
                    last.end = m.end;
                    last.ai = last.ai || m.ai;
                    continue;
                }
                last.end = g1;
                if last.note.is_none() {
                    last.note = Some(SANDWICH_NOTE);
                }
            }
        }
        out.push(m);
    }
    out
}

/// 夾心空檔：兩段遮罩相隔 ≤ 8 秒、中間是節目且沒換鏡頭 → 依版型接到前後段（不讓中間露出）
pub fn fill_sandwich_gaps(frames: &[FrameInfo], masks: &[MaskSeg]) -> Vec<MaskSeg> {
    let lim = (SANDWICH_SECS * FPS) as usize;
    let mut out: Vec<MaskSeg> = Vec::new();
    for m in masks {
        let mut m = m.clone();
        if let Some(prev) = out.last().cloned() {
            let (g0, g1) = (prev.end, m.start);
            let cut_near = (g0.saturating_sub(3).max(1)..(g1 + 3).min(frames.len()))
                .any(|i| is_any_cut(frames, i));
            if g1 > g0
                && g1 - g0 <= lim
                && g1 <= frames.len()
                && mostly(&frames[g0..g1], |f| f.program, 9, 10)
                && !cut_near
            {
                let mut lay: Vec<Layout> = frames[g0..g1].iter().map(|f| f.layout).collect();
                smooth_layouts(&mut lay);
                for (a, b, l) in layout_spans(&lay) {
                    let (i, j) = (g0 + a, g0 + b);
                    let last = out.last_mut().unwrap();
                    if last.layout == l && last.end == i {
                        last.end = j;
                        last.note = Some(SANDWICH_NOTE);
                    } else if j == g1 && m.layout == l {
                        m.start = i;
                        m.note = Some(SANDWICH_NOTE);
                    } else if let Some(src) =
                        [&prev, &m].into_iter().find(|s| s.layout == l).cloned()
                    {
                        out.push(MaskSeg {
                            start: i,
                            end: j,
                            ai: false,
                            note: Some(SANDWICH_NOTE),
                            ..src
                        });
                    }
                }
            }
        }
        out.push(m);
    }
    fill_micro_gaps(frames, &out)
}

/// 這段重播了哪幾段的素材：(那一段, 證據靜圖, 證據開始的格, 最高相似度)，每段只列第一個證據
pub fn reused_segments(
    frames: &[FrameInfo],
    set: &StillSet,
    seg: &Segment,
) -> Vec<(usize, usize, usize, f32)> {
    let need = (REUSE_SECS * FPS) as usize;
    let mut out: Vec<(usize, usize, usize, f32)> = Vec::new();
    for (k, s) in set.stills.iter().enumerate() {
        let Some(m) = s.segment.filter(|&m| m != seg.n) else {
            continue;
        };
        if out.iter().any(|o| o.0 == m) {
            continue;
        }
        let label = s.template.filter(|&t| !set.templates[t].generic);
        let strong = |f: &FrameInfo| {
            let v = f.sims.get(k).copied().unwrap_or(0.0);
            match label {
                Some(t) => v >= REUSE_SIM && matches_label(f, set, t, LABEL_IOU),
                None => v >= REUSE_SIM_NO_LABEL,
            }
        };
        'pieces: for &(a, b) in &seg.pieces {
            let end = b.min(frames.len());
            if a >= end {
                continue;
            }
            let (mut run, mut best) = (0usize, 0f32);
            for (off, f) in frames[a..end].iter().enumerate() {
                if strong(f) {
                    run += 1;
                    best = best.max(f.sims[k]);
                    if run >= need {
                        out.push((m, k, a + off + 1 - run, best));
                        break 'pieces;
                    }
                } else {
                    run = 0;
                    best = 0.0;
                }
            }
        }
    }
    out.sort_by_key(|o| o.0);
    out
}

/// 遮罩輪播：手動遮罩選了多張同版型圖、或自動遮罩同來源靜圖不只一張時，每 `every` 秒換下一張；結尾剩不到 2 秒併進前一張
pub fn rotate_mask(set: &StillSet, m: &MaskSeg, every: f64) -> Vec<MaskSeg> {
    let pool = if m.rotate_pool.len() >= 2 {
        m.rotate_pool.clone()
    } else {
        set.rotation_pool(m.still)
    };
    let step = (every * FPS) as usize;
    if pool.len() < 2 || step == 0 {
        return vec![m.clone()];
    }
    let mut out: Vec<MaskSeg> = Vec::new();
    let mut at = m.start;
    while at < m.end {
        let end = if m.end - at < step + (2.0 * FPS) as usize {
            m.end
        } else {
            at + step
        };
        out.push(MaskSeg {
            start: at,
            end,
            still: pool[out.len() % pool.len()],
            rotate_pool: Vec::new(),
            ..m.clone()
        });
        at = end;
    }
    out
}

/// 一段的遮罩套上輪播（只用這段能用的靜圖）
pub fn rotate_masks(set: &StillSet, n: usize, masks: &[MaskSeg], every: f64) -> Vec<MaskSeg> {
    let own = set.for_segment(n);
    let set = own.as_ref().unwrap_or(set);
    masks
        .iter()
        .flat_map(|m| rotate_mask(set, m, every))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::autocut::frame::Mask;
    use crate::autocut::stills::{Still, StillSet};
    use crate::autocut::{H, W};
    use image::{GrayImage, RgbImage};

    fn unlabeled_still_set() -> StillSet {
        let mut set = StillSet::build(vec![("s.jpg".into(), "/s.jpg".into(), RgbImage::new(W, H))]);
        // 測試只留一張無來源字雙框靜圖（避免滿版 SHOT_EXTEND_SECS=15 先行延伸干擾 SIM_EXTEND 驗證）
        set.stills.truncate(1);
        set.stills[0] = Still {
            name: "s.jpg".into(),
            path: "/s.jpg".into(),
            segment: None,
            layout: Layout::Dual,
            template: None,
            source: set.stills[0].source.clone(),
            small: GrayImage::new(80, 45),
            content_x: None,
            non_1080p: false,
            from_full: false,
            from_box: false,
        };
        let _ = Mask::from_fn(4, 4, |_, _| 0.0);
        set
    }

    fn sim_frames(n: usize, sim: f32) -> Vec<FrameInfo> {
        (0..n)
            .map(|_| FrameInfo {
                program: true,
                layout: Layout::Dual,
                luma: 100.0,
                cut_diff: 0.0,
                tmpl: -1,
                iou: 0.0,
                label_lines: 0,
                sims: vec![sim],
            })
            .collect()
    }

    #[test]
    fn sim_extend_bounds_for_long_run() {
        let set = unlabeled_still_set();
        let fps = FPS as usize;
        let lim = SIM_EXTEND_SECS * fps;
        // 50 秒節目：15..27 秒 (12s >= 10s) 靠 SIM_NCC 命中，前後各 15 秒為 SIM_EXTEND 門檻內 (0.60)
        let mut frames = sim_frames(50 * fps, 0.2);
        for f in &mut frames[..45 * fps] {
            f.sims[0] = 0.60;
        }
        let (s0, e0) = (15 * fps, 27 * fps);
        for f in &mut frames[s0..e0] {
            f.sims[0] = SIM_NCC;
        }
        let m = plan_masks(&frames, &set, (0, frames.len()));
        assert_eq!(m.len(), 1, "{m:?}");
        assert_eq!(
            (m[0].start, m[0].end),
            (s0 - lim, e0 + lim),
            "≥ 10 秒的命中段也應往前後各延伸 SIM_EXTEND_SECS 秒"
        );
    }

    #[test]
    fn sim_extend_bounds_for_short_run() {
        let set = unlabeled_still_set();
        let fps = FPS as usize;
        let lim = SIM_EXTEND_SECS * fps;
        // 40 秒節目：18..21 秒 (3s < 10s) 靠 SIM_NCC 命中，前後各 15 秒為 0.60
        let mut frames = sim_frames(40 * fps, 0.2);
        for f in &mut frames[2 * fps..37 * fps] {
            f.sims[0] = 0.60;
        }
        let (s0, e0) = (18 * fps, 21 * fps);
        for f in &mut frames[s0..e0] {
            f.sims[0] = SIM_NCC;
        }
        let m = plan_masks(&frames, &set, (0, frames.len()));
        assert_eq!(m.len(), 1, "{m:?}");
        assert_eq!(
            (m[0].start, m[0].end),
            (s0 - lim, e0 + lim),
            "< 10 秒的命中段應從原起訖往前後各延伸 SIM_EXTEND_SECS 秒"
        );
    }

    #[test]
    fn sim_extend_clamps_to_range_bounds() {
        let set = unlabeled_still_set();
        let fps = FPS as usize;
        // 區間只有 12 秒，命中段在 3..6 秒（距邊界皆 < 10 秒）→ 夾到 range 兩端
        let mut frames = sim_frames(20 * fps, 0.60);
        for f in &mut frames[6 * fps..9 * fps] {
            f.sims[0] = SIM_NCC;
        }
        let (r0, r1) = (3 * fps, 15 * fps);
        let m = plan_masks(&frames, &set, (r0, r1));
        assert_eq!(m.len(), 1, "{m:?}");
        assert_eq!((m[0].start, m[0].end), (r0, r1));
    }

    #[test]
    fn sim_extend_overlapping_runs_merge_cleanly() {
        let set = unlabeled_still_set();
        let fps = FPS as usize;
        let lim = SIM_EXTEND_SECS * fps;
        // 兩段命中（12..14 秒、26..28 秒）相距 12 秒（< 20 秒），中間都是 0.60 → 延伸後重疊並乾淨合併
        let mut frames = sim_frames(45 * fps, 0.2);
        for f in &mut frames[fps..40 * fps] {
            f.sims[0] = 0.60;
        }
        for f in &mut frames[12 * fps..14 * fps] {
            f.sims[0] = SIM_NCC;
        }
        for f in &mut frames[26 * fps..28 * fps] {
            f.sims[0] = SIM_NCC;
        }
        let m = plan_masks(&frames, &set, (0, frames.len()));
        assert_eq!(m.len(), 1, "{m:?}");
        assert_eq!((m[0].start, m[0].end), (12 * fps - lim, 28 * fps + lim));
    }

    /// 重現 23-2 跳傘圖放「每段都比」時小框衍生圖跨段誤遮第 1 段：
    /// 放在「每段都比」（segment=None）的小框衍生圖需達 GLOBAL_DERIVED_BOX_SIM_NCC (0.90) 才命中；
    /// 放進「第5段」子資料夾（segment=Some(5)）後，在該段內維持原本 SIM_NCC (0.80) 的命中力。
    #[test]
    fn global_derived_box_raises_threshold_while_scoped_keeps_standard() {
        let img = RgbImage::from_fn(W, H, |x, y| {
            image::Rgb([(x % 180) as u8 + 20, (y % 160) as u8 + 30, 90])
        });
        let set = StillSet::build(vec![
            (
                "23-2-root.jpg".into(),
                "/s/23-2-root.jpg".into(),
                img.clone(),
            ),
            (
                "第5段/23-2-scoped.jpg".into(),
                "/s/第5段/23-2-scoped.jpg".into(),
                img,
            ),
        ]);
        let root_box = set
            .stills
            .iter()
            .position(|s| s.from_full && s.segment.is_none())
            .unwrap();
        let scoped_box = set
            .stills
            .iter()
            .position(|s| s.from_full && s.segment == Some(5))
            .unwrap();

        let mk_frame = |sim: f32| {
            let mut sims = vec![0.0; set.stills.len()];
            sims[root_box] = sim;
            sims[scoped_box] = sim;
            FrameInfo {
                program: true,
                layout: Layout::Dual,
                luma: 110.0,
                cut_diff: 0.0,
                tmpl: -1,
                iou: 0.0,
                label_lines: 2,
                sims,
            }
        };

        let mid = mk_frame(0.85);
        assert!(
            !sim_hit_still(&mid, &set, root_box),
            "每段都比的小框衍生圖在 0.85 不應跨段誤遮"
        );
        assert!(
            sim_hit_still(&mid, &set, scoped_box),
            "已放進第 5 段子資料夾的小框衍生圖在 0.85 仍應正常命中"
        );

        let strong = mk_frame(GLOBAL_DERIVED_BOX_SIM_NCC);
        assert!(sim_hit_still(&strong, &set, root_box));
    }
}
