//! 規劃報告文字生成（`report.txt` 區段）。

use super::super::stills::StillSet;
use super::super::{secs, tc, FrameInfo, FPS, SIM_NCC};
use super::{rotate_mask, MaskSeg, Segment, MANUAL_NOTE, SCENE_NOTE};

/// 「== 段落 ==」那一節
pub fn report_segments(
    segs: &[(Segment, Vec<MaskSeg>)],
    set: &StillSet,
    rotate_secs: f64,
) -> String {
    let mut r = String::from("\n== 段落 ==\n");
    for (seg, masks) in segs {
        let label = if seg.complete() {
            ""
        } else if seg.start_ok {
            "（還沒錄到結尾，等後面的檔）"
        } else {
            "（不完整，不輸出）"
        };
        r.push_str(&format!(
            "第 {} 段{label}：長 {}，遮罩 {} 段\n",
            seg.n,
            tc(seg.duration()),
            masks.len()
        ));
        for (s, e) in &seg.pieces {
            r.push_str(&format!("  側錄 {} – {}\n", tc(secs(*s)), tc(secs(*e))));
        }
        let own = set.for_segment(seg.n);
        let seg_set = own.as_ref().unwrap_or(set);
        for m in masks {
            let turns = rotate_mask(seg_set, m, rotate_secs);
            let mut used: Vec<usize> = turns.iter().map(|t| t.still).collect();
            used.sort_unstable();
            used.dedup();
            let rotate = if used.len() > 1 {
                format!(" ｜ 輪播 {} 張、換 {} 次", used.len(), turns.len() - 1)
            } else {
                String::new()
            };
            let mut why = if m.note == Some(MANUAL_NOTE) {
                String::new()
            } else if m.ai && m.iou == 0.0 && m.by_label && m.note.is_none() {
                "AI 判斷（來源字相同）".to_string()
            } else {
                format!(
                    "{}{}{}",
                    if m.by_label {
                        "來源字"
                    } else {
                        "畫面相似"
                    },
                    if m.by_label {
                        format!("(IoU {:.2})", m.iou)
                    } else {
                        String::new()
                    },
                    if m.ai && m.note != Some(SCENE_NOTE) {
                        "＋AI 接上空檔"
                    } else {
                        ""
                    }
                )
            };
            if let Some(n) = m.note {
                if !why.is_empty() {
                    why.push('＋');
                }
                why.push_str(n);
            }
            r.push_str(&format!(
                "    遮 {} – {} ｜ {} ｜ {} ｜ {}{rotate}\n",
                tc(secs(m.start)),
                tc(secs(m.end)),
                m.layout.zh(),
                why,
                set.stills[m.still].name
            ));
            if used.len() > 1 {
                for k in used.iter().filter(|&&k| k != m.still) {
                    r.push_str(&format!("      輪播：{}\n", set.stills[*k].name));
                }
            }
        }
    }
    r
}

/// 覆蓋檢查：每張靜圖在影片裡最像的那一格，有沒有被遮到
pub fn report_coverage(
    frames: &[FrameInfo],
    segs: &[(Segment, Vec<MaskSeg>)],
    set: &StillSet,
) -> String {
    let mut r = String::from("\n== 覆蓋檢查 ==（靜圖｜側錄中最像的位置｜相似度｜狀態）\n");
    for (k, s) in set.stills.iter().enumerate() {
        let own = |i: usize| {
            s.segment.is_none_or(|n| {
                segs.iter()
                    .any(|(g, _)| g.n == n && g.pieces.iter().any(|(a, b)| i >= *a && i < *b))
            })
        };
        if let Some((i, f)) = frames
            .iter()
            .enumerate()
            .filter(|(i, _)| own(*i))
            .max_by(|a, b| a.1.sims[k].total_cmp(&b.1.sims[k]))
        {
            if s.derived() && f.sims[k] < SIM_NCC {
                continue;
            }
            let in_seg = segs
                .iter()
                .find(|(g, _)| g.pieces.iter().any(|(a, b)| i >= *a && i < *b));
            let masked = segs
                .iter()
                .any(|(_, ms)| ms.iter().any(|m| i >= m.start && i < m.end));
            let state = match (in_seg, masked) {
                (None, _) => "不在節目段內".to_string(),
                (Some((g, _)), true) => format!("第 {} 段，已遮", g.n),
                (Some((g, _)), false) => format!("第 {} 段，★沒遮", g.n),
            };
            r.push_str(&format!(
                "  {} ｜ {} ｜ {:.2} ｜ {}\n",
                s.name,
                tc(secs(i)),
                f.sims[k],
                state
            ));
        }
    }
    r
}

/// 跟人工切點比（開發用）。`gt`：每行「段 開頭秒 結尾秒」
pub fn report_gt(gt: &str, segs: &[Segment]) -> String {
    let mut r = String::from("\n== 跟人工切點比對 ==（差幾格；正＝比人工晚）\n");
    for line in gt.lines() {
        let v: Vec<f64> = line
            .split_whitespace()
            .filter_map(|x| x.parse().ok())
            .collect();
        if v.len() < 3 {
            continue;
        }
        let n = v[0] as usize;
        match segs.iter().find(|s| s.n == n) {
            Some(s) => {
                let (a, b) = (secs(s.start()), secs(s.end()));
                r.push_str(&format!(
                    "  第 {n} 段：開頭 {:+.0} 格、結尾 {:+.0} 格\n",
                    (a - v[1]) * FPS,
                    (b - v[2]) * FPS
                ));
            }
            None => r.push_str(&format!("  第 {n} 段：★沒找到\n")),
        }
    }
    r
}
