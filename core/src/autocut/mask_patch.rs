//! 局部 GOP 聰明重出（L2）：當某段既有成品存在、且只有遮罩異動（段落起訖／音量／浮水印／BAR 皆不變）時，
//! 算出有差異的遮罩區間並向外對齊最近關鍵格，只重編那幾秒，其餘畫面與整條音軌直接 `-c copy` 拼回。

use super::Layout;
use std::collections::BTreeSet;

/// 遮罩異動邊界向外擴充的安全緩衝格數（約 1 秒），確保切點與去交錯邊界完全落在重編窗內
pub const PATCH_MARGIN_FRAMES: u64 = 30;

/// 需要重編的總比例達到此門檻時，改走整段重編較單純且總耗時差異不大
pub const MAX_PATCH_REENCODE_RATIO: f64 = 0.50;

/// 既有成品 MP4 的總格數與規劃預期格數允許的最大誤差
pub const SMART_PATCH_FRAME_TOLERANCE: u64 = 2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FingerprintMask {
    pub start_anchor: String,
    pub end_anchor: String,
    pub layout: Layout,
    pub still_path: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedFingerprint {
    pub pieces_line: String,
    pub masks: Vec<FingerprintMask>,
    pub tail_lines: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PatchPart {
    Copy { from: u64, to: u64 },
    Reencode { from: u64, to: u64 },
}

/// 解析 `.autocut\第N段.done` 內的指紋字串（格式見 `app/src-tauri/src/autocut/job.rs`）
pub fn parse_done_fingerprint(fp: &str) -> Option<ParsedFingerprint> {
    let mut lines = fp.lines();
    let pieces_line = lines.next()?.trim().to_string();
    if pieces_line.is_empty() {
        return None;
    }
    let mut masks = Vec::new();
    let mut tail_lines = Vec::new();
    let mut in_tail = false;
    for raw in lines {
        let line = raw.trim_end();
        if line.is_empty() {
            continue;
        }
        if !in_tail
            && (line.starts_with("gain ")
                || line.starts_with("watermark ")
                || line.starts_with("bar "))
        {
            in_tail = true;
        }
        if in_tail {
            tail_lines.push(line.to_string());
            continue;
        }
        let mut it = line.splitn(4, ' ');
        let (Some(start_anchor), Some(end_anchor), Some(lay_str), Some(still_path)) =
            (it.next(), it.next(), it.next(), it.next())
        else {
            return None;
        };
        let layout = match lay_str {
            "Full" => Layout::Full,
            "Dual" => Layout::Dual,
            "Overlay" => Layout::Overlay,
            _ => return None,
        };
        masks.push(FingerprintMask {
            start_anchor: start_anchor.to_string(),
            end_anchor: end_anchor.to_string(),
            layout,
            still_path: still_path.to_string(),
        });
    }
    Some(ParsedFingerprint {
        pieces_line,
        masks,
        tail_lines,
    })
}

/// 只有在 `pieces_line` 與 `tail_lines`（gain／watermark／bar）完全相同、且遮罩有異動時才回傳 `Some((old, new))`
pub fn only_masks_changed(
    old_fp: &str,
    new_fp: &str,
) -> Option<(Vec<FingerprintMask>, Vec<FingerprintMask>)> {
    let old = parse_done_fingerprint(old_fp)?;
    let new = parse_done_fingerprint(new_fp)?;
    if old.pieces_line != new.pieces_line || old.tail_lines != new.tail_lines {
        return None;
    }
    if old.masks == new.masks {
        return None;
    }
    Some((old.masks, new.masks))
}

/// 比較新舊遮罩清單（段內相對格數），回傳排序且合併後的差異區間 `[from, to)`
pub fn mask_diff_ranges(
    old_masks: &[(u64, u64, Layout, String)],
    new_masks: &[(u64, u64, Layout, String)],
) -> Vec<(u64, u64)> {
    let mut pts = BTreeSet::new();
    for (s, e, _, _) in old_masks.iter().chain(new_masks.iter()) {
        if e > s {
            pts.insert(*s);
            pts.insert(*e);
        }
    }
    let coords: Vec<u64> = pts.into_iter().collect();
    fn active_set<'a>(
        list: &'a [(u64, u64, Layout, String)],
        a: u64,
        b: u64,
    ) -> Vec<(u8, &'a str)> {
        let lay_code = |l: Layout| match l {
            Layout::Full => 0u8,
            Layout::Dual => 1u8,
            Layout::Overlay => 2u8,
        };
        let mut v: Vec<(u8, &'a str)> = list
            .iter()
            .filter(|(s, e, _, _)| *s <= a && *e >= b)
            .map(|(_, _, lay, path)| (lay_code(*lay), path.as_str()))
            .collect();
        v.sort_unstable();
        v.dedup();
        v
    }
    let mut dirty: Vec<(u64, u64)> = Vec::new();
    for w in coords.windows(2) {
        let (a, b) = (w[0], w[1]);
        if b <= a {
            continue;
        }
        if active_set(old_masks, a, b) != active_set(new_masks, a, b) {
            match dirty.last_mut() {
                Some(last) if last.1 == a => last.1 = b,
                _ => dirty.push((a, b)),
            }
        }
    }
    dirty
}

/// 把差異區間外擴 `PATCH_MARGIN_FRAMES` 並向外對齊關鍵格，組出完整覆蓋 `[0, total_frames)` 的 `Copy`/`Reencode` 計畫。
/// 若無差異、無任何可直拷區間、或重編比例 >= `MAX_PATCH_REENCODE_RATIO`，回傳 `None`（退回整段重編）
pub fn plan_patch(
    total_frames: u64,
    keyframes: &[u64],
    dirty_ranges: &[(u64, u64)],
) -> Option<Vec<PatchPart>> {
    if total_frames == 0 || keyframes.is_empty() || dirty_ranges.is_empty() {
        return None;
    }
    let mut kfs: Vec<u64> = keyframes
        .iter()
        .copied()
        .filter(|&k| k < total_frames)
        .collect();
    kfs.sort_unstable();
    kfs.dedup();
    if kfs.is_empty() {
        return None;
    }

    let mut reenc: Vec<(u64, u64)> = Vec::new();
    for &(ds, de) in dirty_ranges {
        let a = ds.min(total_frames);
        let b = de.min(total_frames);
        if b <= a {
            continue;
        }
        let ea = a.saturating_sub(PATCH_MARGIN_FRAMES);
        let eb = (b + PATCH_MARGIN_FRAMES).min(total_frames);
        // 起點往左對齊 <= ea 的最大關鍵格；終點往右對齊 >= eb 的最小關鍵格（沒有就貼到 total_frames）
        let snap_s = kfs.iter().rev().copied().find(|&k| k <= ea).unwrap_or(0);
        let snap_e = kfs
            .iter()
            .copied()
            .find(|&k| k >= eb)
            .unwrap_or(total_frames);
        if snap_e > snap_s {
            reenc.push((snap_s, snap_e));
        }
    }
    if reenc.is_empty() {
        return None;
    }
    reenc.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(reenc.len());
    for (s, e) in reenc {
        match merged.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => merged.push((s, e)),
        }
    }
    let reenc_frames: u64 = merged.iter().map(|(s, e)| e - s).sum();
    if reenc_frames == 0
        || reenc_frames >= total_frames
        || (reenc_frames as f64) / (total_frames as f64) >= MAX_PATCH_REENCODE_RATIO
    {
        return None;
    }

    let mut parts = Vec::new();
    let mut pos = 0u64;
    for (s, e) in merged {
        if s > pos {
            parts.push(PatchPart::Copy { from: pos, to: s });
        }
        parts.push(PatchPart::Reencode { from: s, to: e });
        pos = e;
    }
    if pos < total_frames {
        parts.push(PatchPart::Copy {
            from: pos,
            to: total_frames,
        });
    }
    parts
        .iter()
        .any(|p| matches!(p, PatchPart::Copy { .. }))
        .then_some(parts)
}

/// 掃描既有 MP4 全部關鍵格 PTS 的 ffprobe 參數（不解碼影像，只讀封包標頭）
pub fn keyframe_probe_all_args(path: &str) -> Vec<String> {
    [
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-skip_frame",
        "nokey",
        "-show_entries",
        "packet=pts,flags",
        "-of",
        "csv=p=0",
        path,
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_fp(masks: &str, tail: &str) -> String {
        let mut s = "CM22OK-1228-01.MXF@288 – CM22OK-1228-01.MXF@48572\n".to_string();
        s.push_str(masks);
        s.push_str(tail);
        s
    }

    #[test]
    fn parse_done_fingerprint_with_spaces_and_tail() {
        let fp = sample_fp(
            "CM22OK-1228-01.MXF@1724 CM22OK-1228-01.MXF@2118 Full C:\\mask dir\\a 01.jpg\n\
             CM22OK-1228-01.MXF@3000 CM22OK-1228-01.MXF@3500 Dual C:\\mask dir\\b 02.jpg",
            "\ngain 6\nwatermark C:\\wm\\logo.png 123\nbar C:\\bar\\x.png 456 []",
        );
        let parsed = parse_done_fingerprint(&fp).unwrap();
        assert_eq!(
            parsed.pieces_line,
            "CM22OK-1228-01.MXF@288 – CM22OK-1228-01.MXF@48572"
        );
        assert_eq!(parsed.masks.len(), 2);
        assert_eq!(parsed.masks[0].layout, Layout::Full);
        assert_eq!(parsed.masks[0].still_path, r"C:\mask dir\a 01.jpg");
        assert_eq!(parsed.masks[1].layout, Layout::Dual);
        assert_eq!(parsed.masks[1].still_path, r"C:\mask dir\b 02.jpg");
        assert_eq!(parsed.tail_lines.len(), 3);
    }

    #[test]
    fn parse_done_fingerprint_empty_masks() {
        let fp = sample_fp("", "\ngain 6\nwatermark C:\\wm\\logo.png 123");
        let parsed = parse_done_fingerprint(&fp).unwrap();
        assert!(parsed.masks.is_empty());
        assert_eq!(parsed.tail_lines.len(), 2);
    }

    #[test]
    fn only_masks_changed_rejects_piece_or_tail_diff() {
        let m1 = "A.MXF@100 A.MXF@200 Full C:\\a.jpg";
        let m2 = "A.MXF@100 A.MXF@250 Full C:\\a.jpg";
        let tail = "\ngain 6\nwatermark C:\\wm.png 1";
        let fp1 = sample_fp(m1, tail);
        let fp2 = sample_fp(m2, tail);
        assert!(only_masks_changed(&fp1, &fp1).is_none());
        let (old_m, new_m) = only_masks_changed(&fp1, &fp2).unwrap();
        assert_eq!(old_m.len(), 1);
        assert_eq!(new_m[0].end_anchor, "A.MXF@250");

        let diff_tail = sample_fp(m2, "\ngain 3\nwatermark C:\\wm.png 1");
        assert!(only_masks_changed(&fp1, &diff_tail).is_none());

        let diff_piece = "A.MXF@300 – A.MXF@48572\n".to_string() + m2 + tail;
        assert!(only_masks_changed(&fp1, &diff_piece).is_none());
    }

    #[test]
    fn mask_diff_ranges_returns_exact_deltas() {
        let old = vec![
            (100, 200, Layout::Full, "a.jpg".into()),
            (500, 600, Layout::Full, "b.jpg".into()),
            (900, 1000, Layout::Full, "c.jpg".into()),
        ];
        let new = vec![
            (100, 260, Layout::Full, "a.jpg".into()), // 延伸 200..260
            // 移除 500..600
            (900, 1000, Layout::Dual, "c.jpg".into()), // 改版型 900..1000
            (1200, 1250, Layout::Full, "d.jpg".into()), // 新增 1200..1250
        ];
        assert_eq!(
            mask_diff_ranges(&old, &new),
            vec![(200, 260), (500, 600), (900, 1000), (1200, 1250)]
        );
        assert!(mask_diff_ranges(&old, &old).is_empty());

        // 同張透明圖卡從 Dual 改成 Overlay 必須被識別為異動區間並支援指紋解析
        let fp_dual = sample_fp(
            "A.MXF@300 A.MXF@450 Dual C:\\cards\\關鍵遮版(小).png",
            "\ngain 6",
        );
        let fp_ov = sample_fp(
            "A.MXF@300 A.MXF@450 Overlay C:\\cards\\關鍵遮版(小).png",
            "\ngain 6",
        );
        let (om, nm) = only_masks_changed(&fp_dual, &fp_ov).unwrap();
        assert_eq!(om[0].layout, Layout::Dual);
        assert_eq!(nm[0].layout, Layout::Overlay);
        assert_eq!(
            mask_diff_ranges(
                &[(300, 450, Layout::Dual, "card.png".into())],
                &[(300, 450, Layout::Overlay, "card.png".into())]
            ),
            vec![(300, 450)]
        );
    }

    #[test]
    fn plan_patch_snaps_outward_and_merges_adjacent_gops() {
        let kfs: Vec<u64> = (0..=100).map(|i| i * 250).collect(); // 0, 250, 500, ... 25000
                                                                  // 兩個接近的差異區間，外擴 30 格後對齊關鍵格會落在相鄰/重疊 GOP
        let parts = plan_patch(25000, &kfs, &[(600, 650), (740, 760), (10100, 10200)]).unwrap();
        assert_eq!(
            parts,
            vec![
                PatchPart::Copy { from: 0, to: 500 },
                PatchPart::Reencode {
                    from: 500,
                    to: 1000
                },
                PatchPart::Copy {
                    from: 1000,
                    to: 10000
                },
                PatchPart::Reencode {
                    from: 10000,
                    to: 10250
                },
                PatchPart::Copy {
                    from: 10250,
                    to: 25000
                },
            ]
        );
    }

    #[test]
    fn plan_patch_returns_none_when_too_much_dirty_or_empty() {
        let kfs: Vec<u64> = (0..=10).map(|i| i * 100).collect();
        assert!(plan_patch(1000, &kfs, &[]).is_none());
        // 超過 50% 需要重編 → 退回整段重編
        assert!(plan_patch(1000, &kfs, &[(100, 650)]).is_none());
        // 沒有關鍵格清單 → 退回整段重編
        assert!(plan_patch(1000, &[], &[(100, 120)]).is_none());
    }

    #[test]
    fn keyframe_probe_all_args_reads_packets() {
        let args = keyframe_probe_all_args(r"C:\out\第1段.mp4");
        assert!(args.contains(&"packet=pts,flags".into()));
        assert!(args.contains(&"-skip_frame".into()));
        assert!(args.contains(&"nokey".into()));
        assert_eq!(args.last().map(String::as_str), Some(r"C:\out\第1段.mp4"));
    }
}
