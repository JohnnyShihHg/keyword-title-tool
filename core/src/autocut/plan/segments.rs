//! 節目區塊、分段與開頭 Logo 轉場規劃。

use super::super::frame::ncc;
use super::super::titles::{which_line, Titles};
use super::super::{secs, tc, FrameInfo, END_TRIM, FPS};
use super::{is_cut, mostly, runs, Segment};
use image::GrayImage;
use std::collections::BTreeMap;

/// 沒播到文稿這段最後的標題時，至少要這麼長才當成完整一段（11/09 開場提要 14 秒；正式一段最短見過 2 分半）
pub const MIN_SEGMENT_SECS: f64 = 60.0;
/// 段落頭尾前後 5 秒，至少這個比例是非節目畫面（轉場／廣告），才算看得到完整的頭尾
pub const EDGE_NONPROGRAM: f32 = 0.8;

/// 最後一段廣告後還可能回來：隔多久內又出現算同一段；結尾後錄滿這麼久都沒回來也算結束
pub const LAST_GAP_SECS: f64 = 8.0 * 60.0;
/// 收黑：整張畫面平均亮度低於 BLACK_LUMA、連續 BLACK_SECS 秒（廣告之間偶爾閃一兩格黑不算）
pub const BLACK_LUMA: f32 = 24.0;
pub const BLACK_SECS: f64 = 5.0;

/// Logo 畫面「還像 Logo」的相似度（NCC）
pub const LOGO_STILL: f32 = 0.6;
/// 溶接到棚內、跟 Logo 已經不像的相似度（NCC）
pub const LOGO_GONE: f32 = 0.25;

/// 節目區塊 → 依 OCR 分成第幾段。段落結尾已扣掉 END_TRIM；開頭還沒對到 Logo 轉場。
pub fn plan_segments(
    frames: &[FrameInfo],
    ocr: &BTreeMap<usize, String>,
    titles: &Titles,
    log: &mut String,
) -> Vec<Segment> {
    plan_segments_with(frames, ocr, titles, false, log)
}

/// `master`：時間軸全是播出母帶。母帶沒有重播、預告，同一段被片頭隔開（一段拆成兩個檔匯出），
/// 前後兩塊一定是同一段，不管是不是最後一段都接起來
pub fn plan_segments_with(
    frames: &[FrameInfo],
    ocr: &BTreeMap<usize, String>,
    titles: &Titles,
    master: bool,
    log: &mut String,
) -> Vec<Segment> {
    let n = frames.len();
    let fps = FPS as usize;
    let blocks = runs(
        &frames.iter().map(|f| f.program).collect::<Vec<_>>(),
        2 * fps,
        fps,
    );
    // 開頭往前找 Logo 轉場切進棚內的那一格（3 秒內）；結尾停在標題條消失處
    let blocks: Vec<(usize, usize)> = blocks
        .into_iter()
        .map(|(s, e)| {
            let s2 = (s.saturating_sub(3 * fps)..=s)
                .rev()
                .find(|&i| i > 0 && is_cut(frames, i))
                .unwrap_or(s);
            let e2 = (e..(e + fps / 2).min(n))
                .find(|&i| is_cut(frames, i))
                .unwrap_or(e);
            (s2, e2)
        })
        .collect();
    let lines: Vec<(usize, usize, usize)> = ocr
        .iter()
        .filter_map(|(f, text)| which_line(text, titles).map(|(seg, line, _)| (*f, seg, line)))
        .collect();
    let labels: Vec<(usize, usize)> = lines.iter().map(|&(f, g, _)| (f, g)).collect();
    log.push_str("\n== 節目區塊（標題條）＋ OCR 段落 ==\n");
    let mut pieces: Vec<(usize, usize, usize)> = Vec::new();
    for &(s, e) in &blocks {
        let inside: Vec<(usize, usize)> = labels
            .iter()
            .filter(|(f, _)| *f >= s && *f < e)
            .cloned()
            .collect();
        let mut count: BTreeMap<usize, usize> = BTreeMap::new();
        for (_, g) in &inside {
            *count.entry(*g).or_default() += 1;
        }
        log.push_str(&format!(
            "  {} – {}（{:.0} 秒）OCR：{:?}\n",
            tc(secs(s)),
            tc(secs(e)),
            secs(e - s),
            count
        ));
        // 雜訊：只出現 1～2 次的段落不算
        let valid: Vec<usize> = count
            .iter()
            .filter(|(_, c)| **c >= 3)
            .map(|(g, _)| *g)
            .collect();
        if valid.is_empty() {
            log.push_str("    → 沒有對到文稿，不是本集節目，略過\n");
            continue;
        }
        // 區塊裡換段：找第一個「新段落連續出現 3 次」的位置，往前對齊到鏡頭切換點
        let mut cur_start = s;
        let mut cur = *valid
            .iter()
            .min_by_key(|g| {
                inside
                    .iter()
                    .position(|(_, x)| x == *g)
                    .unwrap_or(usize::MAX)
            })
            .unwrap();
        for k in 0..inside.len() {
            let (f, g) = inside[k];
            if g != cur && valid.contains(&g) && inside[k..].iter().take(3).all(|(_, x)| *x == g) {
                let prev_f = if k > 0 { inside[k - 1].0 } else { s };
                let split = (prev_f..f).rev().find(|&i| is_cut(frames, i)).unwrap_or(f);
                pieces.push((cur, cur_start, split));
                log.push_str(&format!(
                    "    → 第 {cur} 段到 {}，接著第 {g} 段\n",
                    tc(secs(split))
                ));
                cur = g;
                cur_start = split;
            }
        }
        pieces.push((cur, cur_start, e));
    }
    // 完整性：頭尾須為 OCR 換段點，或前後至少 5 秒非節目畫面（避免素材斷在節目中間）
    let splits: Vec<usize> = pieces
        .windows(2)
        .filter(|w| w[0].2 == w[1].1)
        .map(|w| w[0].2)
        .collect();
    let nonprog = |a: usize, b: usize| {
        frames[a..b].iter().filter(|f| !f.program).count() as f32 / (b - a).max(1) as f32
    };
    let edge_ok_start = |s: usize| {
        splits.contains(&s) || (s >= 5 * fps && nonprog(s - 5 * fps, s) >= EDGE_NONPROGRAM)
    };
    let edge_ok_end = |e: usize| {
        splits.contains(&e) || (e + 5 * fps <= n && nonprog(e, e + 5 * fps) >= EDGE_NONPROGRAM)
    };

    // 同一段可能出現多次（開場提要／預告／重播）：先接起相連或同組下半部，再挑播到最後標題或較長那組
    let last = titles.keys().max().copied();
    let mut groups: BTreeMap<usize, Vec<Vec<(usize, usize)>>> = BTreeMap::new();
    for (k, (g, s, e)) in pieces.iter().copied().enumerate() {
        let list = groups.entry(g).or_default();
        match list.last_mut() {
            Some(grp) if grp.last().is_some_and(|p| p.1 == s) => grp.push((s, e)),
            Some(grp)
                if (master || Some(g) == last)
                    && k > 0
                    && pieces[k - 1].0 == g
                    && grp.last().is_some_and(|p| secs(s - p.1) <= LAST_GAP_SECS) =>
            {
                let tag = if Some(g) == last {
                    "（最後一段）"
                } else {
                    ""
                };
                let what = if master { "片頭" } else { "廣告" };
                log.push_str(&format!(
                    "    → 第 {g} 段{tag}{what}後在 {} 繼續，接在後面\n",
                    tc(secs(s))
                ));
                grp.push((s, e));
            }
            _ => list.push(vec![(s, e)]),
        }
    }
    let end_line = |g: usize| {
        let n = titles.get(&g).map_or(0, |l| l.len());
        if n >= 3 {
            n - 2
        } else {
            n.saturating_sub(1)
        }
    };
    let covers_end = |g: usize, grp: &[(usize, usize)]| {
        lines.iter().any(|&(f, sg, line)| {
            sg == g && line >= end_line(g) && grp.iter().any(|&(a, b)| f >= a && f < b)
        })
    };
    let dur = |grp: &[(usize, usize)]| grp.iter().map(|&(a, b)| b - a).sum::<usize>();
    let min_len = (MIN_SEGMENT_SECS * FPS) as usize;
    let mut segs: Vec<Segment> = Vec::new();
    for (g, list) in groups {
        let covered = list.iter().position(|grp| covers_end(g, grp));
        let pick = covered.unwrap_or_else(|| {
            let mut p = 0;
            for i in 1..list.len() {
                if dur(&list[i]) >= 2 * dur(&list[p]) {
                    p = i;
                }
            }
            p
        });
        for (i, grp) in list.iter().enumerate() {
            if i == pick {
                continue;
            }
            let at = tc(secs(grp[0].0));
            if i > pick {
                log.push_str(&format!(
                    "    → 第 {g} 段在 {at} 又出現（預告／重播），不收\n"
                ));
            } else {
                let why = if covered.is_some() {
                    "沒播到文稿這段最後的標題"
                } else {
                    "後面那次比它長兩倍以上"
                };
                log.push_str(&format!(
                    "    → 第 {g} 段在 {at} 的 {:.0} 秒是開場預告（{why}），不收\n",
                    secs(dur(grp))
                ));
            }
        }
        let mut seg = Segment {
            n: g,
            pieces: list[pick].clone(),
            start_ok: edge_ok_start(list[pick][0].0),
            end_ok: true,
        };
        seg.end_ok = if Some(seg.n) == last {
            last_end_ok(frames, seg.end())
        } else {
            edge_ok_end(seg.end())
        };
        // 安全網（11/09）：沒播到最後標題時，後面還有在錄就先等；已播完又太短則不出片
        if covered.is_none() {
            if list
                .iter()
                .skip(pick + 1)
                .any(|grp| !edge_ok_end(grp.last().map_or(0, |p| p.1)))
                && seg.end_ok
            {
                seg.end_ok = false;
                log.push_str(&format!(
                    "    → 第 {g} 段後面還有一次正在錄，先等（還沒播到文稿這段最後的標題）\n"
                ));
            }
            if dur(&seg.pieces) < min_len && seg.start_ok && seg.end_ok {
                seg.start_ok = false;
                log.push_str(&format!(
                    "    ★ 第 {g} 段只有 {:.0} 秒、也沒播到文稿這段最後的標題，不像完整一段（開場預告？），不出片\n",
                    secs(dur(&seg.pieces))
                ));
            }
        }
        // 結尾：人工習慣比切進廣告轉場早約 6 格收
        let ends: Vec<usize> = (0..seg.pieces.len())
            .filter(|&k| k + 1 == seg.pieces.len() || seg.pieces[k].1 != seg.pieces[k + 1].0)
            .collect();
        for k in ends {
            let p = &mut seg.pieces[k];
            p.1 = p.1.saturating_sub(END_TRIM).max(p.0 + 1);
        }
        segs.push(seg);
    }
    segs
}

/// 最後一段的結尾：進廣告後要看到收黑；或錄滿 LAST_GAP_SECS 都沒回來也算結束
pub fn last_end_ok(frames: &[FrameInfo], e: usize) -> bool {
    if e + (LAST_GAP_SECS * FPS) as usize <= frames.len() {
        return true;
    }
    let need = (BLACK_SECS * FPS) as usize;
    let mut run = 0;
    for f in &frames[e.min(frames.len())..] {
        run = if f.luma < BLACK_LUMA { run + 1 } else { 0 };
        if run >= need {
            return true;
        }
    }
    false
}

/// `23:59:30`／`23:59` → 當天第幾秒；空白或看不懂回傳 None
pub fn parse_clock(s: &str) -> Option<u32> {
    let s = s.trim().replace('：', ":");
    let s = if !s.contains(':') && s.chars().all(|c| c.is_ascii_digit()) && matches!(s.len(), 3..=6)
    {
        let d = format!("{:0>w$}", s, w = if s.len() <= 4 { 4 } else { 6 });
        d.as_bytes()
            .chunks(2)
            .map(|c| String::from_utf8_lossy(c).to_string())
            .collect::<Vec<_>>()
            .join(":")
    } else {
        s
    };
    let p: Vec<u32> = s
        .split(':')
        .map(|x| x.parse().ok())
        .collect::<Option<_>>()?;
    match p[..] {
        [h, m] if h < 24 && m < 60 => Some(h * 3600 + m * 60),
        [h, m, s] if h < 24 && m < 60 && s < 60 => Some(h * 3600 + m * 60 + s),
        _ => None,
    }
}

/// 最後一段靠時鐘判斷結束：已錄過 `cutoff`，標題條消失後看得到 5 秒以上非節目畫面（不以定格判斷）
pub fn clock_end_ok(frames: &[FrameInfo], e: usize, timeline_end: f64, cutoff: u32) -> bool {
    let need = 5 * FPS as usize;
    timeline_end >= cutoff as f64
        && e + need <= frames.len()
        && mostly(&frames[e..e + need], |f| !f.program, 8, 10)
}

/// 這一片的開頭要不要對 Logo 轉場：第一片、或前面隔著廣告的（區塊裡 OCR 換段接上的不用）
pub fn piece_after_break(seg: &Segment, k: usize) -> bool {
    k == 0 || seg.pieces[k - 1].1 + END_TRIM < seg.pieces[k].0
}

/// 段落開頭修準要解碼的範圍：標題條出現前 6 秒起、解 (s − s0 + 2 秒) 格。回傳 (起始格, 格數)
pub fn refine_window(s: usize) -> (usize, usize) {
    let win = (6.0 * FPS) as usize;
    let s0 = s.saturating_sub(win);
    (s0, s - s0 + 2 * FPS as usize)
}

/// 「關鍵時刻」Logo 轉場溶接到棚內結束的那一格（相對 `refine_window` 的起始格）
pub fn logo_end(logo: &GrayImage, frames: &[GrayImage]) -> Option<usize> {
    let sims: Vec<f32> = frames.iter().map(|g| ncc(logo, g)).collect();
    let last_logo = sims.iter().rposition(|&v| v >= LOGO_STILL)?;
    (last_logo + 1..sims.len()).find(|&k| sims[k] < LOGO_GONE)
}
