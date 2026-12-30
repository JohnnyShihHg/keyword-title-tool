//! 出片工作（RenderJob）組裝、壓 BAR 邊界對齊、Logo 轉場對齊與時間軸轉換。

use super::watcher::Watcher;
use super::{file_mtime_secs, RenderJob};
use crate::video::command;
use keyword_title_core::autocut::plan::{self, MaskSeg, Segment};
use keyword_title_core::autocut::stills::StillSet;
use keyword_title_core::autocut::{bars, image, secs, Layout, FPS, LOGO_H, LOGO_W};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;

impl Watcher {
    pub(super) fn job(
        &mut self,
        seg: &Segment,
        masks: &[MaskSeg],
        stills: &StillSet,
        files: &[(PathBuf, f64, f64)],
        ocr: &BTreeMap<usize, String>,
    ) -> RenderJob {
        let masks: Vec<(MaskSeg, String, Layout)> =
            plan::rotate_masks(stills, seg.n, masks, self.cfg.rotate_secs.unwrap_or(0.0))
                .iter()
                .map(|m| {
                    let s = &stills.stills[m.still];
                    let file_layout = if m.layout == Layout::Overlay
                        || (Path::new(&s.path)
                            .extension()
                            .is_some_and(|e| e.eq_ignore_ascii_case("png"))
                            && super::replan::detect_still_file_layout(
                                &mut self.manual_still_layouts,
                                &s.path,
                            ) == Ok(Layout::Overlay))
                    {
                        Layout::Overlay
                    } else {
                        s.file_layout()
                    };
                    (m.clone(), s.path.clone(), file_layout)
                })
                .collect();
        // 指紋裡的位置寫成「檔名@檔內第幾格」：往前多讀一個檔時，同一判斷的指紋不變
        let at = |f: usize| anchor(files, f);
        let mut fingerprint = format!(
            "{}\n{}",
            seg.pieces
                .iter()
                .map(|&(s, e)| format!("{} – {}", at(s), at(e)))
                .collect::<Vec<_>>()
                .join(", "),
            masks
                .iter()
                .map(|(m, p, _)| format!("{} {} {:?} {}", at(m.start), at(m.end), m.layout, p))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let watermarks: Vec<String> = self
            .cfg
            .watermarks
            .iter()
            .filter(|p| !p.trim().is_empty())
            .cloned()
            .collect();
        if self.cfg.gain_db != 0.0 {
            fingerprint.push_str(&format!("\ngain {}", self.cfg.gain_db));
        }
        for p in &watermarks {
            let mtime = file_mtime_secs(Path::new(p));
            fingerprint.push_str(&format!("\nwatermark {p} {mtime}"));
        }
        let specs = self.last_bars.get(&seg.n).cloned().unwrap_or_default();
        let mut bars = Vec::new();
        for bar in specs.iter().filter(|b| !b.image.trim().is_empty()) {
            let ranges = if bar.manual.is_empty() {
                self.bar_ranges(files, ocr, seg, &bar.old)
            } else {
                bar.manual
                    .iter()
                    .filter_map(|&(a, b)| {
                        Some((in_frame(&seg.pieces, a)?, in_frame(&seg.pieces, b)?))
                    })
                    .filter(|(a, b)| b > a)
                    .collect()
            };
            let ranges = clip_to_pieces(&seg.pieces, &ranges);
            let mtime = file_mtime_secs(Path::new(&bar.image));
            let at_ranges: Vec<String> = ranges
                .iter()
                .map(|&(a, b)| format!("{} – {}", anchor(files, a), anchor(files, b)))
                .collect();
            fingerprint.push_str(&format!("\nbar {} {mtime} {at_ranges:?}", bar.image));
            bars.push((bar.image.clone(), ranges));
        }
        let (a, b) = (secs(seg.start()), secs(seg.end()));
        let files = files
            .iter()
            .filter(|(_, fs, fd)| fs + fd > a && *fs < b)
            .cloned()
            .collect();
        RenderJob {
            n: seg.n,
            pieces: seg.pieces.clone(),
            masks,
            bars,
            files,
            out: Path::new(&self.cfg.output_dir).join(format!("第{}段.mp4", seg.n)),
            work: self.work.clone(),
            gain_db: self.cfg.gain_db,
            watermarks,
            fingerprint,
        }
    }

    fn bar_ranges(
        &mut self,
        files: &[(PathBuf, f64, f64)],
        ocr: &BTreeMap<usize, String>,
        seg: &Segment,
        old: &str,
    ) -> Vec<(usize, usize)> {
        bars::title_runs(ocr, old, seg.start(), seg.end())
            .into_iter()
            .map(|r| {
                let start = self.bar_edge(files, r.start_lo, r.start_hi, true);
                let end = self.bar_edge(files, r.end_lo, r.end_hi, false);
                (start, end.max(start + 1))
            })
            .collect()
    }

    fn bar_edge(
        &mut self,
        files: &[(PathBuf, f64, f64)],
        lo: usize,
        hi: usize,
        entering: bool,
    ) -> usize {
        if let Some(&k) = self.bar_edges.get(&(lo, hi, entering)) {
            return k;
        }
        let fallback = if entering { lo } else { hi };
        let k = self.bar_change(files, lo, hi).map_or(fallback, |c| {
            if entering {
                c.saturating_sub(2).max(lo)
            } else {
                (c + 1).min(hi)
            }
        });
        self.bar_edges.insert((lo, hi, entering), k);
        k
    }

    fn bar_change(&self, files: &[(PathBuf, f64, f64)], lo: usize, hi: usize) -> Option<usize> {
        let s0 = lo.saturating_sub(1);
        let count = (hi + 1).saturating_sub(s0).min(240);
        if count < 2 {
            return None;
        }
        let t0 = secs(s0);
        let (p, fs, _) = files.iter().rev().find(|(_, fs, _)| *fs <= t0)?;
        let (bw, bh) = (150u32, 11u32);
        let o = command(&self.ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-ss",
                &format!("{:.4}", t0 - fs),
                "-i",
            ])
            .arg(p)
            .args([
                "-frames:v",
                &count.to_string(),
                "-an",
                "-vf",
                &format!("bwdif=mode=send_frame:parity=tff,crop=1500:110:400:860,scale={bw}:{bh}:flags=area,format=gray"),
                "-f",
                "rawvideo",
                "-",
            ])
            .stdin(Stdio::null())
            .output()
            .ok()?;
        let frames: Vec<&[u8]> = o.stdout.chunks_exact((bw * bh) as usize).collect();
        let mut diffs = vec![0.0f32; frames.len()];
        for k in 1..frames.len() {
            diffs[k] = frames[k]
                .iter()
                .zip(frames[k - 1])
                .map(|(a, b)| (*a as f32 - *b as f32).abs())
                .sum::<f32>()
                / frames[k].len() as f32;
        }
        bars::change_frame(&diffs).map(|k| s0 + k)
    }

    pub(super) fn refine_start(&self, files: &[(PathBuf, f64, f64)], s: usize) -> Option<usize> {
        let (s0, count) = plan::refine_window(s);
        let mut frames: Vec<image::GrayImage> = Vec::new();
        let first = files
            .iter()
            .rposition(|(_, fs, _)| *fs <= secs(s0) + 1e-6)?;
        for (p, fs, fd) in &files[first..] {
            if frames.len() >= count {
                break;
            }
            let start = (secs(s0 + frames.len()) - fs).max(0.0);
            let avail = ((fd - start) * FPS).round().max(0.0) as usize;
            let want = (count - frames.len()).min(avail);
            if want == 0 {
                continue;
            }
            let o = command(&self.ffmpeg)
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-ss",
                    &format!("{start:.4}"),
                    "-i",
                ])
                .arg(p)
                .args([
                    "-frames:v",
                    &want.to_string(),
                    "-an",
                    "-vf",
                    &format!("scale={LOGO_W}:{LOGO_H}:flags=area,format=gray"),
                    "-f",
                    "rawvideo",
                    "-",
                ])
                .stdin(Stdio::null())
                .output()
                .ok()?;
            let got: Vec<image::GrayImage> = o
                .stdout
                .as_chunks::<{ (LOGO_W * LOGO_H) as usize }>()
                .0
                .iter()
                .filter_map(|c| image::GrayImage::from_raw(LOGO_W, LOGO_H, c.to_vec()))
                .collect();
            if got.is_empty() {
                break;
            }
            frames.extend(got);
        }
        plan::logo_end(&self.logo, &frames).map(|k| s0 + k)
    }
}

/// 側錄時間軸的格 → `檔名@檔內第幾格`（指紋用，跟前面讀了幾個檔無關）
pub(super) fn anchor(files: &[(PathBuf, f64, f64)], f: usize) -> String {
    let t = secs(f);
    match files
        .iter()
        .rev()
        .find(|(_, fs, _)| *fs <= t + 1e-6)
        .or(files.first())
    {
        Some((p, fs, _)) => format!(
            "{}@{}",
            p.file_name().map_or_else(
                || p.display().to_string(),
                |n| n.to_string_lossy().to_string()
            ),
            ((t - fs) * FPS).round() as i64
        ),
        None => f.to_string(),
    }
}

/// 側錄時間軸的格 → 成品的段內秒數（不在片段裡就貼到最近的片段邊界）
pub(super) fn out_time(pieces: &[(usize, usize)], f: usize) -> f64 {
    let mut acc = 0.0;
    for &(s, e) in pieces {
        if f <= e {
            return acc + secs(f.saturating_sub(s));
        }
        acc += secs(e - s);
    }
    acc
}

/// 成品的段內秒數 → 側錄時間軸的格
pub(super) fn in_frame(pieces: &[(usize, usize)], t: f64) -> Option<usize> {
    let mut acc = 0.0;
    for &(s, e) in pieces {
        let d = secs(e - s);
        if t <= acc + d {
            return Some(s + ((t - acc).max(0.0) * FPS).round() as usize);
        }
        acc += d;
    }
    None
}

/// 只留下落在片段裡的部分（片段之間被剪掉的不蓋）
pub(super) fn clip_to_pieces(
    pieces: &[(usize, usize)],
    ranges: &[(usize, usize)],
) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    for &(a, b) in ranges {
        for &(s, e) in pieces {
            let (x, y) = (a.max(s), b.min(e));
            if y > x {
                out.push((x, y));
            }
        }
    }
    out
}
