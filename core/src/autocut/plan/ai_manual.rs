//! AI 輔助判斷候選區段與手動遮罩規劃。

use super::super::stills::StillSet;
use super::super::{FrameInfo, Layout, FLASH_LUMA, FPS, LABEL_IOU, SIM_NCC};
use super::masks::SHOT_LABEL_IOU;
use super::{
    best_still_by_score, for_segment, is_any_cut, is_cut, layout_spans, majority_layout,
    matches_label, mostly, runs, sim_sum, smooth_layouts, top_vote, AiCandidate, AiKind,
    ManualPart, MaskSeg, Segment, DUAL_CUT_DIFF,
};

/// 相鄰鏡頭最長看幾秒（沒找到鏡頭切換就只看這麼長）、最短幾秒才問
pub const SCENE_MAX_SECS: f64 = 15.0;
/// 11/06 第 1 段 8:29 水電爸爸躺下只有 0.57 秒；0.50 秒以下（如 3fps 慢動作每 10 格一跳）併進相鄰鏡頭一起問，避免單獨問到 1 張模糊格
pub const SCENE_MIN_SECS: f64 = 0.50;
/// 遮罩邊界緊接的模糊／轉場碎鏡頭合計不超過幾秒時，判「不同（且不是棚內）」仍往外多看一顆鏡頭；確認同一支素材就連中間轉場一起補遮
pub const SCENE_SKIP_BLUR_SECS: f64 = 1.5;
pub const SCENE_NOTE: &str = "AI 接上相鄰鏡頭（同一場畫面）";
/// 相鄰鏡頭過半格讀得到別的兩行來源字＝別支素材，不問 AI、不接
pub const SCENE_OTHER_LABEL_SHARE: f64 = 0.5;
/// 無來源字的遮罩本身偶爾誤讀到兩行字的比例上限（低於此值＝確實沒來源字，切到有兩行來源字的鏡頭不接）
pub const SCENE_NO_LABEL_MAX_SHARE: f64 = 0.15;

/// 空檔最長幾秒還問 AI（太長多半中間換了別的內容）
pub const AI_GAP_MAX_SECS: f64 = 60.0;
/// 來源字灰色地帶的下限、畫面相似灰色地帶的下限（0.5 會撈到太多別的來源）
pub const AI_WEAK_IOU: f32 = 0.15;
pub const AI_WEAK_SIM: f32 = 0.65;
/// 灰色地帶至少要持續幾秒才問
pub const AI_WEAK_MIN_SECS: f64 = 2.0;
/// 非 1080p 裁切截圖靠畫面相似進入灰色地帶的最低門檻（裁切與播放器角標常把 NCC 拉低到 0.78–0.85）
pub const AI_WEAK_NON1080P_SIM: f32 = 0.75;
/// 非 1080p 裁切截圖灰色地帶最短連續秒數（1.5–1.8 秒短鏡頭也交由本機 OCR 驗證，避免漏遮）
pub const AI_WEAK_NON1080P_MIN_SECS: f64 = 1.2;
/// 灰色地帶每段最多問幾處（空檔一定問，不受限）
pub const AI_MAX_WEAK_PER_SEGMENT: usize = 12;
/// 灰色地帶切開鏡頭時視為「瞬間閃光」的最長格數（5 格≈0.17 秒）：
/// 真閃光會在 1～5 格內回彈原亮度（不切開，避免把 3.5 秒短素材切碎漏遮）；
/// 真正換鏡頭（如 12/28 M11 切進暗場 9 格後才放煙火亮起）仍會確實切開，避免吞入別支素材
pub const WEAK_FLASH_MAX_FRAMES: usize = 5;

/// 灰色地帶內部的鏡頭切換判定：雙框看左框變化；滿版則只抑制 1～5 格內回彈的真閃光
pub(crate) fn is_weak_shot_cut(frames: &[FrameInfo], i: usize) -> bool {
    if i == 0 {
        return false;
    }
    if frames[i].layout == Layout::Dual && frames[i - 1].layout == Layout::Dual {
        return frames[i].cut_diff > DUAL_CUT_DIFF;
    }
    if !is_cut(frames, i) {
        return false;
    }
    let (before, now) = (frames[i - 1].luma, frames[i].luma);
    if (now - before).abs() > FLASH_LUMA {
        let starts = frames[i + 1..(i + 1 + WEAK_FLASH_MAX_FRAMES).min(frames.len())]
            .iter()
            .any(|f| (f.luma - before).abs() < FLASH_LUMA / 2.0);
        let ends = frames[i.saturating_sub(WEAK_FLASH_MAX_FRAMES + 1)..i - 1]
            .iter()
            .any(|f| (f.luma - now).abs() < FLASH_LUMA / 2.0);
        return !starts && !ends;
    }
    true
}

pub const MANUAL_NOTE: &str = "手動指定";
/// 手動遮罩沒選圖時，自動挑同版型靜圖的平均相似度門檻
pub const MANUAL_AUTO_MIN: f32 = 0.5;
/// 手動遮罩挑圖：前後這麼多秒內有自動遮罩，就用它的靜圖
pub const MANUAL_NEAR_SECS: f64 = 30.0;
/// 手動遮罩挑圖：時段裡至少這麼多秒跟某張靜圖像到 MANUAL_PEAK_SIM，就用那張
pub const MANUAL_PEAK_SECS: f64 = 1.0;
/// 跟自動遮罩「命中靜圖」同一個門檻（SIM_NCC）
pub const MANUAL_PEAK_SIM: f32 = SIM_NCC;
/// 手動遮罩挑圖：畫面上讀到的來源字至少要連著這麼多秒，才拿來找同來源靜圖
pub const MANUAL_LABEL_MIN_SECS: f64 = 1.0;
/// 手動遮罩「跳過棚內」：單個鏡頭超過幾秒要切開分次問 AI
pub const MANUAL_SHOT_MAX_SECS: f64 = 8.0;

fn samples(s: usize, e: usize) -> Vec<usize> {
    [1, 2, 3].iter().map(|k| s + (e - s) * k / 4).collect()
}

/// 找出這一段裡要問 AI 的地方。`masks` 是 `segment_masks` 的結果（依時間排序）。
pub fn ai_candidates(
    frames: &[FrameInfo],
    set: &StillSet,
    seg: &Segment,
    masks: &[MaskSeg],
) -> Vec<AiCandidate> {
    if let Some((frames, set)) = for_segment(frames, set, seg) {
        return ai_candidates(&frames, &set, seg, masks);
    }
    let fps = FPS as usize;
    let mut out = Vec::new();
    let template_of = |k: usize| set.stills[k].template;
    let in_piece = |a: usize, b: usize| seg.pieces.iter().any(|&(s, e)| a >= s && b <= e);
    // ① 兩段同來源遮罩之間的空檔
    for w in masks.windows(2) {
        let (m1, m2) = (&w[0], &w[1]);
        let specific = |k: usize| template_of(k).is_some_and(|t| !set.templates[t].generic);
        let same_source = specific(m1.still)
            && (m1.still == m2.still || template_of(m1.still) == template_of(m2.still));
        let gap = m2.start.saturating_sub(m1.end);
        // 空檔補判只比右上角來源字；無來源字或單行通用字（「翻攝 X」「翻攝 網路」）問了會誤接，交給看整張畫面的相鄰鏡頭
        if !same_source
            || m1.layout != m2.layout
            || gap == 0
            || gap as f64 > AI_GAP_MAX_SECS * FPS
            || !in_piece(m1.end, m2.start)
        {
            continue;
        }
        let g = &frames[m1.end..m2.start];
        if mostly(g, |f| f.layout == m1.layout, 9, 10) && mostly(g, |f| f.program, 9, 10) {
            let mut stills = vec![m1.still];
            if m2.still != m1.still {
                stills.push(m2.still);
            }
            out.push(AiCandidate {
                start: m1.end,
                end: m2.start,
                layout: m1.layout,
                stills,
                samples: samples(m1.end, m2.start),
                kind: AiKind::Gap,
            });
        }
    }
    // ② 灰色地帶：沒被遮、但來源字或畫面有幾分像（單行通用字、沒有來源字的靜圖不問——灰色地帶只裁右上角比來源字，避免 AI 把目標字當成參考字誤遮，見 12/18 第 5 段）
    let covered = |i: usize| masks.iter().any(|m| i >= m.start && i < m.end);
    let is_weak_label = |f: &FrameInfo| {
        f.tmpl >= 0
            && f.label_lines >= 2
            && f.iou >= AI_WEAK_IOU
            && !set.templates[f.tmpl as usize].generic
            && !set.templates[f.tmpl as usize].stills.is_empty()
    };
    let still_has_specific_label = |k: usize| {
        let specific = |t: Option<usize>| t.is_some_and(|t| !set.templates[t].generic);
        let st = &set.stills[k];
        if specific(st.template) {
            return true;
        }
        (st.from_full || st.from_box)
            && set
                .stills
                .iter()
                .any(|o| !o.from_full && !o.from_box && o.path == st.path && specific(o.template))
    };
    let weak_cut = |i: usize| is_weak_shot_cut(frames, i);
    let min_weak_len = (AI_WEAK_MIN_SECS * FPS) as usize;
    let min_non1080p_len = (AI_WEAK_NON1080P_MIN_SECS * FPS) as usize;
    let mut weak_cands: Vec<(bool, AiCandidate)> = Vec::new();
    for &(s, e) in &seg.pieces {
        // ① 非 1080p 裁切截圖補救：畫面相似度達 AI_WEAK_NON1080P_SIM 且 >= 1.2 秒即優先交由本機 AI OCR 驗證
        if set.stills.iter().any(|st| st.non_1080p) {
            let n1080: Vec<bool> = (s..e)
                .map(|i| {
                    let f = &frames[i];
                    f.program
                        && !covered(i)
                        && f.sims.iter().enumerate().any(|(k, &v)| {
                            v >= AI_WEAK_NON1080P_SIM
                                && !set.is_off(k)
                                && set.stills[k].non_1080p
                                && still_has_specific_label(k)
                        })
                })
                .collect();
            for (ra, rb) in runs(&n1080, fps / 2, min_non1080p_len) {
                let mut cuts = vec![ra + s];
                for i in ra + s + 1..rb + s {
                    if weak_cut(i) {
                        cuts.push(i);
                    }
                }
                cuts.push(rb + s);
                for w in cuts.windows(2) {
                    let (a, b) = (w[0], w[1]);
                    if b.saturating_sub(a) < min_non1080p_len
                        || !n1080[a - s..b - s].iter().any(|&x| x)
                        || out.iter().any(|c: &AiCandidate| a < c.end && b > c.start)
                        || weak_cands.iter().any(|(_, c)| a < c.end && b > c.start)
                    {
                        continue;
                    }
                    let layout = majority_layout(&frames[a..b]);
                    let mut scored: Vec<(usize, f32)> = (0..set.stills.len())
                        .filter(|&k| {
                            !set.is_off(k)
                                && set.stills[k].non_1080p
                                && set.stills[k].layout == layout
                                && still_has_specific_label(k)
                        })
                        .filter_map(|k| {
                            let peak = frames[a..b]
                                .iter()
                                .filter_map(|f| f.sims.get(k).copied())
                                .fold(0f32, f32::max);
                            (peak >= AI_WEAK_NON1080P_SIM).then_some((k, peak))
                        })
                        .collect();
                    scored.sort_by(|x, y| y.1.total_cmp(&x.1));
                    let stills: Vec<usize> = scored.into_iter().take(3).map(|(k, _)| k).collect();
                    if !stills.is_empty() {
                        weak_cands.push((
                            true,
                            AiCandidate {
                                start: a,
                                end: b,
                                layout,
                                stills,
                                samples: samples(a, b),
                                kind: AiKind::Weak,
                            },
                        ));
                    }
                }
            }
        }
        // ② 既有灰色地帶（沿原始硬切 weak_cut 切開，避免閃光誤判把尾端別支素材吞進來，如 12/28 M11 外灘倒數）
        let weak: Vec<bool> = (s..e)
            .map(|i| {
                let f = &frames[i];
                let sim_weak = f.sims.iter().enumerate().any(|(k, &v)| {
                    v >= AI_WEAK_SIM && !set.is_off(k) && still_has_specific_label(k)
                });
                f.program && !covered(i) && (is_weak_label(f) || sim_weak)
            })
            .collect();
        for (ra, rb) in runs(&weak, fps / 2, min_weak_len) {
            let mut cuts = vec![ra + s];
            for i in ra + s + 1..rb + s {
                if weak_cut(i) {
                    cuts.push(i);
                }
            }
            cuts.push(rb + s);
            for w in cuts.windows(2) {
                let (a, b) = (w[0], w[1]);
                if b.saturating_sub(a) < min_weak_len
                    || !weak[a - s..b - s].iter().any(|&x| x)
                    || out.iter().any(|c: &AiCandidate| a < c.end && b > c.start)
                    || weak_cands.iter().any(|(_, c)| a < c.end && b > c.start)
                {
                    continue;
                }
                let layout = majority_layout(&frames[a..b]);
                let mut stills: Vec<usize> = top_vote(
                    frames[a..b]
                        .iter()
                        .filter(|f| is_weak_label(f))
                        .map(|f| f.tmpl),
                )
                .map(|(t, _)| set.templates[t as usize].stills.clone())
                .unwrap_or_default();
                if let Some((best, sc)) = best_still_by_score(
                    &frames[a..b],
                    (0..set.stills.len()).filter(|&k| {
                        set.stills[k].layout == layout
                            && !set.is_off(k)
                            && still_has_specific_label(k)
                    }),
                ) {
                    if sc / ((b - a) as f32) >= AI_WEAK_SIM && !stills.contains(&best) {
                        stills.push(best);
                    }
                }
                stills.retain(|&k| {
                    set.stills[k].layout == layout || set.stills.iter().all(|s| s.layout != layout)
                });
                stills.truncate(3);
                if !stills.is_empty() {
                    let high_sim = frames[a..b].iter().any(|f| {
                        stills
                            .iter()
                            .any(|&k| f.sims.get(k).copied().unwrap_or(0.0) >= AI_WEAK_SIM)
                    });
                    weak_cands.push((
                        high_sim,
                        AiCandidate {
                            start: a,
                            end: b,
                            layout,
                            stills,
                            samples: samples(a, b),
                            kind: AiKind::Weak,
                        },
                    ));
                }
            }
        }
    }
    // 高相似度候選（含非 1080p 裁切截圖補救）優先保留，不被大量低 IoU 雜訊擠出 AI_MAX_WEAK_PER_SEGMENT
    weak_cands.sort_by_key(|(high_sim, c)| (!*high_sim, c.start));
    weak_cands.truncate(AI_MAX_WEAK_PER_SEGMENT);
    weak_cands.sort_by_key(|(_, c)| c.start);
    out.extend(weak_cands.into_iter().map(|(_, c)| c));
    // ③ 遮罩前後緊接著的鏡頭（雙框看左框換畫面，只看左框）
    let lim = (SCENE_MAX_SECS * FPS) as usize;
    let min_len = (SCENE_MIN_SECS * FPS) as usize;
    for (k, m) in masks.iter().enumerate() {
        let prev_end = if k > 0 { masks[k - 1].end } else { 0 };
        let next_start = masks
            .get(k + 1)
            .map_or(frames.len(), |n| n.start)
            .min(frames.len());
        let edge =
            |i: usize| is_any_cut(frames, i) || (i > 0 && frames[i].layout != frames[i - 1].layout);
        let lo = m.start.saturating_sub(lim).max(prev_end);
        // 不到 SCENE_MIN_SECS 的碎鏡頭併進下一個一起問
        let before = (
            (lo + 1..m.start.saturating_sub(min_len).max(lo + 1))
                .rev()
                .find(|&i| edge(i))
                .unwrap_or(lo),
            m.start,
        );
        let hi = (m.end + lim).min(next_start);
        let after = (
            m.end,
            ((m.end + min_len).min(hi)..hi)
                .find(|&i| edge(i))
                .unwrap_or(hi),
        );
        for (a, b) in [before, after] {
            // 跟 Weak／Gap 重疊照樣問（這裡問是不是同一場）
            if b <= a
                || b - a < min_len
                || !in_piece(a, b)
                || covered(a)
                || covered(b - 1)
                || out
                    .iter()
                    .any(|c: &AiCandidate| c.kind == AiKind::Scene && a < c.end && b > c.start)
            {
                continue;
            }
            let g = &frames[a..b];
            let same_layout = mostly(g, |f| f.layout == m.layout, 9, 10);
            let program = mostly(g, |f| f.program, 9, 10);
            let other_label = scene_has_other_label(frames, set, m, g);
            if same_layout && program && !other_label {
                out.push(AiCandidate {
                    start: a,
                    end: b,
                    layout: m.layout,
                    stills: vec![m.still],
                    samples: samples(a, b),
                    kind: AiKind::Scene,
                });
            }
        }
    }
    // 同一個起點：空檔先處理，相鄰鏡頭後處理
    out.sort_by_key(|c| (c.start, c.kind == AiKind::Scene));
    out
}

/// 遮罩前後緊接的短鏡頭（合計 ≤ SCENE_SKIP_BLUR_SECS）被 AI 判「不同且非棚內」（通常是模糊／甩鏡過場）時，
/// 往外多看一顆鏡頭：若那顆確認同一支素材，`apply_ai` 會連中間這截模糊過場一起補遮（12/18 電梯開槍前 10 秒走廊衝突）。
pub fn scene_peek_candidates(
    frames: &[FrameInfo],
    set: &StillSet,
    seg: &Segment,
    masks: &[MaskSeg],
    rejected_blur: &[(usize, usize, Layout, usize)],
) -> Vec<AiCandidate> {
    if rejected_blur.is_empty() {
        return Vec::new();
    }
    if let Some((frames, set)) = for_segment(frames, set, seg) {
        return scene_peek_candidates(&frames, &set, seg, masks, rejected_blur);
    }
    let lim = (SCENE_MAX_SECS * FPS) as usize;
    let min_len = (SCENE_MIN_SECS * FPS) as usize;
    let skip_lim = (SCENE_SKIP_BLUR_SECS * FPS).round() as usize;
    let in_piece = |a: usize, b: usize| seg.pieces.iter().any(|&(s, e)| a >= s && b <= e);
    let covered = |i: usize| masks.iter().any(|m| i >= m.start && i < m.end);
    let edge =
        |i: usize| is_any_cut(frames, i) || (i > 0 && frames[i].layout != frames[i - 1].layout);
    let mut out: Vec<AiCandidate> = Vec::new();
    for (k, m) in masks.iter().enumerate() {
        let prev_end = if k > 0 { masks[k - 1].end } else { 0 };
        let next_start = masks
            .get(k + 1)
            .map_or(frames.len(), |n| n.start)
            .min(frames.len());
        // 往左沿著已拒非棚內短鏡頭最多跳過 skip_lim
        let mut left = m.start;
        while let Some(&(s, _, _, _)) = rejected_blur
            .iter()
            .find(|&&(s, e, l, st)| e == left && l == m.layout && st == m.still && s >= prev_end)
        {
            if m.start - s > skip_lim {
                break;
            }
            left = s;
        }
        // 往右沿著已拒非棚內短鏡頭最多跳過 skip_lim
        let mut right = m.end;
        while let Some(&(_, e, _, _)) = rejected_blur
            .iter()
            .find(|&&(s, e, l, st)| s == right && l == m.layout && st == m.still && e <= next_start)
        {
            if e - m.end > skip_lim {
                break;
            }
            right = e;
        }
        let mut pairs: Vec<(usize, usize)> = Vec::new();
        if left < m.start {
            let lo = left.saturating_sub(lim).max(prev_end);
            let a = (lo + 1..left.saturating_sub(min_len).max(lo + 1))
                .rev()
                .find(|&i| edge(i))
                .unwrap_or(lo);
            pairs.push((a, left));
        }
        if right > m.end {
            let hi = (right + lim).min(next_start);
            let b = ((right + min_len).min(hi)..hi)
                .find(|&i| edge(i))
                .unwrap_or(hi);
            pairs.push((right, b));
        }
        for (a, b) in pairs {
            if b <= a
                || b - a < min_len
                || !in_piece(a, b)
                || covered(a)
                || covered(b - 1)
                || out.iter().any(|c| a < c.end && b > c.start)
            {
                continue;
            }
            let g = &frames[a..b];
            let same_layout = mostly(g, |f| f.layout == m.layout, 9, 10);
            let program = mostly(g, |f| f.program, 9, 10);
            let other_label = scene_has_other_label(frames, set, m, g);
            if same_layout && program && !other_label {
                out.push(AiCandidate {
                    start: a,
                    end: b,
                    layout: m.layout,
                    stills: vec![m.still],
                    samples: samples(a, b),
                    kind: AiKind::Scene,
                });
            }
        }
    }
    out.sort_by_key(|c| c.start);
    out
}

fn scene_has_other_label(
    frames: &[FrameInfo],
    set: &StillSet,
    m: &MaskSeg,
    g: &[FrameInfo],
) -> bool {
    match set.stills[m.still].template {
        Some(t) if !set.templates[t].generic => {
            let other = g
                .iter()
                .filter(|f| f.label_lines >= 2 && !matches_label(f, set, t, SHOT_LABEL_IOU))
                .count();
            other as f64 >= g.len() as f64 * SCENE_OTHER_LABEL_SHARE
        }
        // 無來源字或單行通用字（「翻攝 X」）遮罩本身幾乎沒兩行字，切到明確兩行來源字的鏡頭視為別支素材
        None | Some(_) => {
            let mf = &frames[m.start.min(frames.len())..m.end.min(frames.len())];
            let m_labeled = mf.iter().filter(|f| f.label_lines >= 2).count();
            let m_unlabeled =
                !mf.is_empty() && (m_labeled as f64) < mf.len() as f64 * SCENE_NO_LABEL_MAX_SHARE;
            let g_labeled = g.iter().filter(|f| f.label_lines >= 2).count();
            m_unlabeled && g_labeled as f64 >= g.len() as f64 * SCENE_OTHER_LABEL_SHARE
        }
    }
}

/// 手動遮罩沒指定靜圖：這段時間裡平均畫面最像的那張（優先同版型、只挑這段能用的靜圖）
pub fn pick_still(
    frames: &[FrameInfo],
    set: &StillSet,
    seg: &Segment,
    start: usize,
    end: usize,
) -> Option<usize> {
    let own = for_segment(frames, set, seg).map(|(_, s)| s);
    let set = own.as_ref().unwrap_or(set);
    let (a, b) = (start.min(frames.len()), end.min(frames.len()));
    let g = &frames[a..b];
    let layout = majority_layout(g);
    let usable: Vec<usize> = (0..set.stills.len()).filter(|&k| !set.is_off(k)).collect();
    let same: Vec<usize> = usable
        .iter()
        .copied()
        .filter(|&k| set.stills[k].layout == layout)
        .collect();
    let pool = if same.is_empty() { usable } else { same };
    best_still_by_score(g, pool).map(|(k, _)| k)
}

/// 手動遮罩依版型切開，每截挑靜圖：chosen(同版型) → pick_still(≥0.5) → peak → label_still → neighbor → chosen(全部) → 最像(guess=true)
pub fn manual_plan(
    frames: &[FrameInfo],
    set: &StillSet,
    seg: &Segment,
    start: usize,
    end: usize,
    chosen: &[usize],
    near: &[MaskSeg],
) -> Vec<ManualPart> {
    let own = for_segment(frames, set, seg).map(|(_, s)| s);
    let usable = |k: usize| own.as_ref().is_none_or(|o| !o.is_off(k));
    let (a, b) = (start.min(frames.len()), end.min(frames.len()));
    if b <= a {
        return Vec::new();
    }
    let mut lay: Vec<Layout> = frames[a..b].iter().map(|f| f.layout).collect();
    smooth_layouts(&mut lay);
    let best = |pool: &mut dyn Iterator<Item = usize>, s: usize, e: usize| {
        best_still_by_score(&frames[s..e], pool).map(|(k, _)| k)
    };
    let peak_need = (MANUAL_PEAK_SECS * FPS) as usize;
    let peak = |s: usize, e: usize, layout: Layout| {
        (0..set.stills.len())
            .filter(|&k| usable(k) && set.stills[k].layout == layout)
            .map(|k| {
                let n = frames[s..e]
                    .iter()
                    .filter(|f| f.sims.get(k).copied().unwrap_or(0.0) >= MANUAL_PEAK_SIM)
                    .count();
                (n, k)
            })
            .filter(|&(n, _)| n >= peak_need)
            .max_by_key(|&(n, _)| n)
            .map(|(_, k)| k)
    };
    let near_limit = (MANUAL_NEAR_SECS * FPS) as usize;
    let neighbor = |s: usize, e: usize, layout: Layout| {
        near.iter()
            .filter(|m| set.stills[m.still].layout == layout && usable(m.still))
            .map(|m| {
                (
                    s.saturating_sub(m.end).max(m.start.saturating_sub(e)),
                    m.still,
                )
            })
            .filter(|&(gap, _)| gap <= near_limit)
            .min_by_key(|&(gap, _)| gap)
            .map(|(_, k)| k)
    };
    let mut out: Vec<ManualPart> = Vec::new();
    for (i, j, layout) in layout_spans(&lay) {
        let (s, e) = (a + i, a + j);
        // chosen 不經過 usable(k) 過濾，尊重使用者手動指定（透明疊加圖卡 Overlay 適用任何版型）
        let still = best(
            &mut chosen.iter().copied().filter(|&k| {
                set.stills[k].layout == layout || set.stills[k].layout == Layout::Overlay
            }),
            s,
            e,
        )
        .or_else(|| {
            pick_still(frames, set, seg, s, e).filter(|&k| {
                set.stills[k].layout == layout
                    && sim_sum(&frames[s..e], k) / (e - s) as f32 >= MANUAL_AUTO_MIN
            })
        })
        .or_else(|| peak(s, e, layout))
        .or_else(|| label_still(frames, set, seg, s, e, layout))
        .or_else(|| neighbor(s, e, layout))
        .or_else(|| best(&mut chosen.iter().copied(), s, e));
        let (still, guess) = match still {
            Some(k) => (Some(k), false),
            None => {
                let k = best(
                    &mut (0..set.stills.len())
                        .filter(|&k| usable(k) && set.stills[k].layout == layout),
                    s,
                    e,
                );
                (k, k.is_some())
            }
        };
        match out.last_mut() {
            Some(last) if last.1 == s && last.2 == still && last.3 == guess => last.1 = e,
            _ => out.push((s, e, still, guess)),
        }
    }
    out
}

/// 畫面讀得到兩行以上來源字時，找同來源、同版型裡最像的靜圖（含小框拉成滿版的版本）
fn label_still(
    frames: &[FrameInfo],
    set: &StillSet,
    seg: &Segment,
    start: usize,
    end: usize,
    layout: Layout,
) -> Option<usize> {
    let own = for_segment(frames, set, seg).map(|(_, s)| s);
    let set = own.as_ref().unwrap_or(set);
    let g = &frames[start.min(frames.len())..end.min(frames.len())];
    let (t, n) = top_vote(
        g.iter()
            .filter(|f| f.tmpl >= 0 && f.iou >= LABEL_IOU)
            .map(|f| f.tmpl as usize),
    )?;
    if (n as f64) < MANUAL_LABEL_MIN_SECS * FPS || set.templates.get(t).is_none_or(|x| x.generic) {
        return None;
    }
    let label_of = |k: usize| {
        let s = &set.stills[k];
        s.template.or_else(|| {
            set.stills
                .iter()
                .find(|o| !o.derived() && o.path == s.path)
                .and_then(|o| o.template)
        })
    };
    best_still_by_score(
        g,
        (0..set.stills.len())
            .filter(|&k| !set.is_off(k) && set.stills[k].layout == layout)
            .filter(|&k| label_of(k).is_some_and(|l| set.same_label(l, t))),
    )
    .map(|(k, _)| k)
}

/// 手動遮罩「跳過棚內」：切出各鏡頭交給 AI 判斷（碎鏡頭併進鄰近同版型、長鏡頭切段）
pub fn manual_shots(frames: &[FrameInfo], start: usize, end: usize) -> Vec<(usize, usize, Layout)> {
    let (a, b) = (start.min(frames.len()), end.min(frames.len()));
    if b <= a {
        return Vec::new();
    }
    let mut lay: Vec<Layout> = frames[a..b].iter().map(|f| f.layout).collect();
    smooth_layouts(&mut lay);
    let min_len = (SCENE_MIN_SECS * FPS) as usize;
    let max_len = (MANUAL_SHOT_MAX_SECS * FPS) as usize;
    let mut cuts: Vec<usize> = vec![a];
    for i in a + 1..b {
        // 閃一下（亮度大變）也切，避免短圖卡跟素材黏在一起被判成本節目
        let dual = frames[i].layout == Layout::Dual && frames[i - 1].layout == Layout::Dual;
        let raw_cut = if dual {
            frames[i].cut_diff > DUAL_CUT_DIFF
        } else {
            is_cut(frames, i)
        };
        if lay[i - a] != lay[i - a - 1] || raw_cut {
            cuts.push(i);
        }
    }
    cuts.push(b);
    let mut out: Vec<(usize, usize, Layout)> = Vec::new();
    for w in cuts.windows(2) {
        let (s, e) = (w[0], w[1]);
        let l = lay[s - a];
        match out.last_mut() {
            Some(last) if e - s < min_len && last.2 == l && last.1 == s => last.1 = e,
            _ => out.push((s, e, l)),
        }
    }
    if out.len() > 1 && out[0].1 - out[0].0 < min_len && out[1].2 == out[0].2 {
        let first = out.remove(0);
        out[0].0 = first.0;
    }
    let mut split = Vec::new();
    for (s, e, l) in out {
        let n = (e - s).div_ceil(max_len).max(1);
        for k in 0..n {
            split.push((s + (e - s) * k / n, s + (e - s) * (k + 1) / n, l));
        }
    }
    split
}

/// 從手動遮罩選取的靜圖清單中抽出同版型的輪播清單（去重並保留使用者選擇順序）。
pub fn manual_rotate_pool(set: &StillSet, chosen: &[usize], layout: Layout) -> Vec<usize> {
    let mut pool = Vec::new();
    for &k in chosen {
        if set
            .stills
            .get(k)
            .is_some_and(|s| s.layout == layout || s.layout == Layout::Overlay)
            && !pool.contains(&k)
        {
            pool.push(k);
        }
    }
    pool
}

/// 手動指定的時段一定遮：重疊的原遮罩切掉重疊部分
pub fn apply_manual(
    masks: &mut Vec<MaskSeg>,
    start: usize,
    end: usize,
    still: usize,
    layout: Layout,
) {
    apply_manual_pool(masks, start, end, still, layout, Vec::new());
}

/// 同 [`apply_manual`]，但帶入使用者選的多張同版型靜圖清單供輪播（不足 2 張時維持單張不覆寫預設規則）。
pub fn apply_manual_pool(
    masks: &mut Vec<MaskSeg>,
    start: usize,
    end: usize,
    still: usize,
    layout: Layout,
    rotate_pool: Vec<usize>,
) {
    if end <= start {
        return;
    }
    let mut out = Vec::new();
    for m in masks.drain(..) {
        if m.end <= start || m.start >= end {
            out.push(m);
            continue;
        }
        if m.start < start {
            out.push(MaskSeg {
                end: start,
                ..m.clone()
            });
        }
        if m.end > end {
            out.push(MaskSeg {
                start: end,
                ..m.clone()
            });
        }
    }
    let rotate_pool = if rotate_pool.len() >= 2 {
        rotate_pool
    } else {
        Vec::new()
    };
    let first = rotate_pool.first().copied().unwrap_or(still);
    out.push(MaskSeg {
        start,
        end,
        layout,
        still: first,
        by_label: false,
        iou: 0.0,
        ai: false,
        note: Some(MANUAL_NOTE),
        rotate_pool,
    });
    out.sort_by_key(|m| m.start);
    *masks = out;
}

/// AI 說「同一個來源」：空檔 → 接成一段；灰色地帶 → 補遮罩；相鄰鏡頭 → 延伸原遮罩
pub fn apply_ai(frames: &[FrameInfo], masks: &mut Vec<MaskSeg>, c: &AiCandidate) {
    match c.kind {
        AiKind::Gap => {
            if let Some(k) = masks.iter().position(|m| m.end == c.start) {
                if k + 1 < masks.len() && masks[k + 1].start == c.end {
                    let next = masks.remove(k + 1);
                    masks[k].end = next.end;
                    masks[k].ai = true;
                }
            }
        }
        AiKind::Weak => {
            let still = best_still_by_score(&frames[c.start..c.end], c.stills.iter().copied())
                .unwrap()
                .0;
            masks.push(MaskSeg {
                start: c.start,
                end: c.end,
                layout: c.layout,
                still,
                by_label: true,
                iou: 0.0,
                ai: true,
                note: None,
                rotate_pool: Vec::new(),
            });
            masks.sort_by_key(|m| m.start);
        }
        AiKind::Scene => {
            let still = c.stills[0];
            if masks.iter().any(|m| m.start < c.end && m.end > c.start) {
                return;
            }
            let skip_lim = (SCENE_SKIP_BLUR_SECS * FPS).round() as usize;
            let clear_between =
                |a: usize, b: usize| !masks.iter().any(|m| m.start < b && m.end > a);
            if let Some(idx) = masks
                .iter()
                .position(|m| m.end == c.start && m.still == still)
                .or_else(|| {
                    masks.iter().position(|m| {
                        m.still == still
                            && c.start > m.end
                            && c.start - m.end <= skip_lim
                            && clear_between(m.end, c.start)
                    })
                })
            {
                masks[idx].end = c.end;
                masks[idx].ai = true;
                masks[idx].note = Some(SCENE_NOTE);
            } else if let Some(idx) = masks
                .iter()
                .position(|m| m.start == c.end && m.still == still)
                .or_else(|| {
                    masks.iter().position(|m| {
                        m.still == still
                            && m.start > c.end
                            && m.start - c.end <= skip_lim
                            && clear_between(c.end, m.start)
                    })
                })
            {
                masks[idx].start = c.start;
                masks[idx].ai = true;
                masks[idx].note = Some(SCENE_NOTE);
            }
        }
    }
}
