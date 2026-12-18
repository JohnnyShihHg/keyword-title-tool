//! 規劃：節目區塊、切點、完整性、分段、遮罩，以及報告文字。

pub mod ai_manual;
pub mod masks;
pub mod report;
pub mod segments;

#[cfg(test)]
mod tests;

pub use ai_manual::*;
pub use masks::*;
pub use report::*;
pub use segments::*;

use super::stills::StillSet;
use super::{FrameInfo, Layout, CUT_DIFF, FLASH_LUMA, FPS};
use serde::Serialize;
use std::collections::BTreeMap;

/// 布林序列 → 區段：間隔 ≤ fill_gap 的補起來，短於 min_len 的丟掉
pub fn runs(flags: &[bool], fill_gap: usize, min_len: usize) -> Vec<(usize, usize)> {
    let mut v: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i < flags.len() {
        if !flags[i] {
            i += 1;
            continue;
        }
        let s = i;
        while i < flags.len() && flags[i] {
            i += 1;
        }
        match v.last_mut() {
            Some(last) if s - last.1 <= fill_gap => last.1 = i,
            _ => v.push((s, i)),
        }
    }
    v.retain(|(s, e)| e - s >= min_len);
    v
}

#[derive(Clone, Debug, PartialEq)]
pub struct Segment {
    pub n: usize,
    /// 側錄時間軸上的片段（格），通常只有一段；區塊內換段時會接起來
    pub pieces: Vec<(usize, usize)>,
    /// 開頭前看得到轉場／廣告（或是 OCR 換段點）
    pub start_ok: bool,
    /// 結尾後看得到轉場／廣告（或是 OCR 換段點）
    pub end_ok: bool,
}

impl Segment {
    pub fn complete(&self) -> bool {
        self.start_ok && self.end_ok
    }

    pub fn start(&self) -> usize {
        self.pieces[0].0
    }

    pub fn end(&self) -> usize {
        self.pieces.last().unwrap().1
    }

    pub fn duration(&self) -> f64 {
        self.pieces.iter().map(|(s, e)| super::secs(e - s)).sum()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct MaskSeg {
    pub start: usize,
    pub end: usize,
    pub layout: Layout,
    pub still: usize,
    pub by_label: bool,
    pub iou: f32,
    /// 規則沒把握、交給 AI 判斷後補上的
    #[serde(default)]
    pub ai: bool,
    /// 報告裡額外說明這段是怎麼補上的（夾心空檔、AI 接上相鄰鏡頭）
    #[serde(skip)]
    pub note: Option<&'static str>,
    /// 手動遮罩指定的多張同版型靜圖（至少 2 張時優先照此順序輪播，不檢查來源字）；空＝走預設的 `rotation_pool`
    #[serde(skip)]
    pub rotate_pool: Vec<usize>,
}

/// 規則沒把握的一段畫面：取幾格右上角來源字給 AI 看，問「跟這些靜圖的來源字是不是同一個」
#[derive(Clone, Debug, PartialEq)]
pub struct AiCandidate {
    pub start: usize,
    pub end: usize,
    pub layout: Layout,
    pub stills: Vec<usize>,
    pub samples: Vec<usize>,
    pub kind: AiKind,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AiKind {
    /// 兩段同來源遮罩中間沒遮到的空檔（例：遠景鏡頭跟特寫靜圖不像、來源字太小比不到）
    Gap,
    /// 來源字比對分數在灰色地帶、或畫面有幾分像但沒達到門檻
    Weak,
    /// 滿版遮罩前後緊接著的鏡頭：問 AI「是不是同一場活動／同一支素材的畫面」（看整張畫面，不看來源字）
    Scene,
}

/// 手動遮罩切出來的一截：(開始格, 結束格, 靜圖, 是不是不太像、只好挑最像的)
pub type ManualPart = (usize, usize, Option<usize>, bool);

pub fn is_cut(frames: &[FrameInfo], i: usize) -> bool {
    frames[i].cut_diff > CUT_DIFF
}

/// 雙框只有左框在換：左框硬切整張畫面只差 15～20（滿版硬切 60 以上），門檻要低很多
pub const DUAL_CUT_DIFF: f32 = 12.0;

/// 換鏡頭：畫面差很多，且不是閃光（亮度突變後 1 秒內回到原亮度不算，頭尾兩刀都不算）
pub fn is_shot_cut(frames: &[FrameInfo], i: usize) -> bool {
    if i == 0 || !is_cut(frames, i) {
        return false;
    }
    let (before, now) = (frames[i - 1].luma, frames[i].luma);
    if (now - before).abs() > FLASH_LUMA {
        let fps = FPS as usize;
        let starts = frames[i + 1..(i + fps).min(frames.len())]
            .iter()
            .any(|f| (f.luma - before).abs() < FLASH_LUMA / 2.0);
        let ends = frames[i.saturating_sub(fps)..i - 1]
            .iter()
            .any(|f| (f.luma - now).abs() < FLASH_LUMA / 2.0);
        return !starts && !ends;
    }
    true
}

/// 換鏡頭：滿版看整張畫面的硬切（`is_shot_cut`）；前後都是雙框時看左框換畫面（門檻 DUAL_CUT_DIFF）
pub fn is_any_cut(frames: &[FrameInfo], i: usize) -> bool {
    if i == 0 || i >= frames.len() {
        return false;
    }
    if frames[i].layout == Layout::Dual && frames[i - 1].layout == Layout::Dual {
        return frames[i].cut_diff > DUAL_CUT_DIFF
            && (frames[i].luma - frames[i - 1].luma).abs() <= FLASH_LUMA;
    }
    is_shot_cut(frames, i)
}

pub fn shots(frames: &[FrameInfo], (r0, r1): (usize, usize)) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut a = r0;
    for i in r0 + 1..r1 {
        if is_shot_cut(frames, i) {
            out.push((a, i));
            a = i;
        }
    }
    if a < r1 {
        out.push((a, r1));
    }
    out
}

pub(super) fn next_layout_run(lay: &[Layout], start: usize) -> usize {
    let mut j = start;
    while j < lay.len() && lay[j] == lay[start] {
        j += 1;
    }
    j
}

pub(super) fn layout_spans(lay: &[Layout]) -> Vec<(usize, usize, Layout)> {
    let mut spans = Vec::new();
    let mut i = 0;
    while i < lay.len() {
        let j = next_layout_run(lay, i);
        spans.push((i, j, lay[i]));
        i = j;
    }
    spans
}

/// 版型平滑：前後都是同一種版型、中間只維持不到 1.5 秒的另一種版型 → 當成前後那種（抖動不算數）
pub fn smooth_layouts(lay: &mut [Layout]) {
    let min_run = (1.5 * FPS) as usize;
    let mut k = 0;
    while k < lay.len() {
        let j = next_layout_run(lay, k);
        if k > 0 && j < lay.len() && j - k < min_run && lay[k - 1] == lay[j] {
            let v = lay[j];
            lay[k..j].iter_mut().for_each(|x| *x = v);
        }
        k = j;
    }
}

pub(super) fn sim_sum(frames: &[FrameInfo], k: usize) -> f32 {
    frames
        .iter()
        .map(|f| f.sims.get(k).copied().unwrap_or(0.0))
        .sum()
}

pub(super) fn best_still_by_score(
    frames: &[FrameInfo],
    pool: impl IntoIterator<Item = usize>,
) -> Option<(usize, f32)> {
    pool.into_iter()
        .map(|k| (k, sim_sum(frames, k)))
        .max_by(|a, b| a.1.total_cmp(&b.1))
}

pub(super) fn mostly<T>(
    slice: &[T],
    mut pred: impl FnMut(&T) -> bool,
    num: usize,
    den: usize,
) -> bool {
    slice.iter().filter(|x| pred(x)).count() * den >= slice.len() * num
}

pub(super) fn top_vote<K: Ord + Copy>(iter: impl IntoIterator<Item = K>) -> Option<(K, usize)> {
    let mut votes: BTreeMap<K, usize> = BTreeMap::new();
    for k in iter {
        *votes.entry(k).or_default() += 1;
    }
    votes.into_iter().max_by_key(|(_, c)| *c)
}

pub(super) fn majority_layout(frames: &[FrameInfo]) -> Layout {
    if frames.iter().filter(|f| f.layout == Layout::Dual).count() * 2 > frames.len() {
        Layout::Dual
    } else {
        Layout::Full
    }
}

pub(super) fn matches_label(f: &FrameInfo, set: &StillSet, tmpl: usize, min_iou: f32) -> bool {
    f.tmpl >= 0 && f.iou >= min_iou && set.same_label(tmpl, f.tmpl as usize)
}

/// 只用這一段能用的靜圖（`StillSet::for_segment`）：段內每格跟別段靜圖的相似度改成 -1。沒有要排除時回傳 None
pub(super) fn for_segment(
    frames: &[FrameInfo],
    set: &StillSet,
    seg: &Segment,
) -> Option<(Vec<FrameInfo>, StillSet)> {
    if (0..set.stills.len()).any(|k| set.is_off(k)) {
        return None; // 已經是某一段的
    }
    let also: Vec<usize> = masks::reused_segments(frames, set, seg)
        .iter()
        .map(|o| o.0)
        .collect();
    let set = set.for_segment_with(seg.n, &also)?;
    let (a, b) = (seg.start(), seg.end().min(frames.len()));
    let mut frames = frames.to_vec();
    for f in &mut frames[a..b] {
        for (k, v) in f.sims.iter_mut().enumerate() {
            if set.is_off(k) {
                *v = -1.0;
            }
        }
    }
    Some((frames, set))
}
