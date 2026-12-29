//! `--audit-sheets` 早期 CLI 子指令：不開視窗、不碰 `single_instance` 鎖，直接讀取
//! `<輸出資料夾>\.autocut\audit.json` 並以 ffmpeg 平行產出遮罩／升階候選／覆寫驗收比對拼圖。

use super::lock::{app_data_dir, read_active_lock, read_last_autocut};
use crate::video::command;
use keyword_title_core::autocut::audit::{AuditManifest, AuditPiece, AUDIT_FILE};
use keyword_title_core::autocut::image::{self, imageops, Rgb, RgbImage};
use keyword_title_core::autocut::overrides::{parse_overrides, OVERRIDES_FILE};
use keyword_title_core::autocut::tc;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::process::Stdio;

/// 同時抽取比對畫格的執行緒數
const SHEET_THREADS: usize = 4;
/// 遮罩比對圖單格寬高（6 欄 = 1920×180）
const MASK_TILE_W: u32 = 320;
const MASK_TILE_H: u32 = 180;
/// 每張遮罩拼圖最多放幾條遮罩
const MASKS_PER_SHEET: usize = 5;
/// 升階候選與覆寫驗收拼圖單格寬高
const WIDE_TILE_W: u32 = 480;
const WIDE_TILE_H: u32 = 270;
/// 每張升階候選拼圖最多放幾條
const UNSURE_PER_SHEET: usize = 6;
/// 每列標題列高度（px）
const ROW_HDR_H: u32 = 24;
/// 覆寫驗收圖每列最多放幾格
const VERIFY_COLS: usize = 4;

#[derive(Clone, Debug)]
pub(crate) struct AuditSheetsArgs {
    pub(crate) output_dir: Option<PathBuf>,
    pub(crate) verify: bool,
}

#[derive(Serialize)]
struct MaskEntry {
    id: String,
    segment: usize,
    start_tc: String,
    end_tc: String,
    start_sec: f64,
    end_sec: f64,
    duration_sec: f64,
    layout: String,
    source: String,
    still_name: String,
    sheet: String,
}

#[derive(Serialize)]
struct UnsureEntry {
    id: String,
    segment: usize,
    start_tc: String,
    end_tc: String,
    start_sec: f64,
    end_sec: f64,
    kind: String,
    still_name: String,
    note: String,
    sheet: String,
}

#[derive(Serialize)]
struct AuditSheetsIndex {
    output_dir: String,
    watcher_active: bool,
    masks_sheets: Vec<String>,
    unsure_sheets: Vec<String>,
    masks: Vec<MaskEntry>,
    unsure: Vec<UnsureEntry>,
}

#[derive(Serialize)]
struct VerifyEntry {
    id: String,
    segment: usize,
    kind: String,
    start_sec: f64,
    end_sec: f64,
    sample_sec: f64,
}

#[derive(Serialize)]
struct VerifyIndex {
    output_dir: String,
    sheet: String,
    items: Vec<VerifyEntry>,
}

/// 從命令列參數解析 `--audit-sheets [輸出資料夾] [--verify]`
pub(crate) fn parse_audit_sheets_args(args: &[String]) -> Option<AuditSheetsArgs> {
    let pos = args.iter().position(|a| a == "--audit-sheets")?;
    let verify = args.iter().any(|a| a == "--verify");
    let output_dir = args
        .get(pos + 1)
        .filter(|a| !a.starts_with("--"))
        .map(PathBuf::from);
    Some(AuditSheetsArgs { output_dir, verify })
}

fn find_ffmpeg() -> Result<PathBuf, String> {
    let exe = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    if let Some(dir) = app_data_dir() {
        let p = dir.join("tools").join(exe);
        if p.is_file() {
            return Ok(p);
        }
    }
    Ok(PathBuf::from(exe))
}

fn resolve_piece_file(piece: &AuditPiece, output_dir: &Path, watch_dir: &str) -> Option<PathBuf> {
    if !piece.file_path.is_empty() {
        let p = PathBuf::from(&piece.file_path);
        if p.is_file() {
            return Some(p);
        }
    }
    let cached = output_dir
        .join(".autocut")
        .join("mxf_cache")
        .join(&piece.file);
    if !piece.file.is_empty() && cached.is_file() {
        return Some(cached);
    }
    if !piece.file.is_empty() && !watch_dir.is_empty() {
        let direct = Path::new(watch_dir).join(&piece.file);
        if direct.is_file() {
            return Some(direct);
        }
        // 往下兩層找母帶（關鍵22/1228/*.MXF）
        for e1 in std::fs::read_dir(watch_dir).into_iter().flatten().flatten() {
            let p1 = e1.path();
            if p1.is_dir() {
                let c1 = p1.join(&piece.file);
                if c1.is_file() {
                    return Some(c1);
                }
                for e2 in std::fs::read_dir(&p1).into_iter().flatten().flatten() {
                    let c2 = e2.path().join(&piece.file);
                    if c2.is_file() {
                        return Some(c2);
                    }
                }
            }
        }
    }
    None
}

fn grab_tile(ffmpeg: &Path, video: &Path, sec: f64, tw: u32, th: u32) -> Option<RgbImage> {
    let ts = format!("{:.3}", sec.max(0.0));
    let vf = format!("scale={tw}:{th}:flags=fast_bilinear");
    let out = command(ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-ss", &ts, "-i"])
        .arg(video)
        .args([
            "-frames:v",
            "1",
            "-an",
            "-vf",
            &vf,
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgb24",
            "-",
        ])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    let need = (tw * th * 3) as usize;
    if out.stdout.len() != need {
        return None;
    }
    RgbImage::from_raw(tw, th, out.stdout)
}

fn load_still_tile(path: &str, tw: u32, th: u32) -> Option<RgbImage> {
    let img = image::open(path).ok()?.to_rgb8();
    Some(imageops::resize(
        &img,
        tw,
        th,
        imageops::FilterType::Triangle,
    ))
}

fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch.to_ascii_uppercase() {
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0E],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x11, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        '3' => [0x1E, 0x01, 0x01, 0x0E, 0x01, 0x01, 0x1E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x0E, 0x10, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x01, 0x0E],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        '+' => [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00],
        ':' => [0x00, 0x04, 0x04, 0x00, 0x04, 0x04, 0x00],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        '|' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        _ => [0x00; 7],
    }
}

pub(crate) fn draw_tag(canvas: &mut RgbImage, x0: u32, y0: u32, text: &str, color: Rgb<u8>) {
    let scale = 2u32;
    let cw = 6 * scale;
    let box_w = (text.chars().count() as u32 * cw + 6).min(canvas.width().saturating_sub(x0));
    let box_h = (7 * scale + 4).min(canvas.height().saturating_sub(y0));
    for y in y0..y0 + box_h {
        for x in x0..x0 + box_w {
            let p = canvas.get_pixel_mut(x, y);
            p[0] /= 4;
            p[1] /= 4;
            p[2] /= 4;
        }
    }
    let mut cx = x0 + 3;
    for ch in text.chars() {
        let bits = glyph_5x7(ch);
        for (ry, row) in bits.iter().enumerate() {
            for rx in 0..5u32 {
                if (row >> (4 - rx)) & 1 == 1 {
                    for dy in 0..scale {
                        for dx in 0..scale {
                            let px = cx + rx * scale + dx;
                            let py = y0 + 2 + ry as u32 * scale + dy;
                            if px < canvas.width() && py < canvas.height() {
                                canvas.put_pixel(px, py, color);
                            }
                        }
                    }
                }
            }
        }
        cx += cw;
    }
}

fn fill_rect(canvas: &mut RgbImage, x0: u32, y0: u32, w: u32, h: u32, color: Rgb<u8>) {
    let x1 = (x0 + w).min(canvas.width());
    let y1 = (y0 + h).min(canvas.height());
    for y in y0..y1 {
        for x in x0..x1 {
            canvas.put_pixel(x, y, color);
        }
    }
}

fn piece_and_offset(pieces: &[AuditPiece], out_sec: f64) -> Option<(&AuditPiece, f64)> {
    let p = pieces
        .iter()
        .find(|p| out_sec >= p.out_start_sec - 1e-3 && out_sec <= p.out_end_sec + 1e-3)
        .or_else(|| pieces.first())?;
    let local = p.file_offset_sec + (out_sec - p.out_start_sec).max(0.0);
    Some((p, local))
}

fn run_jobs<T: Send + Sync>(items: Vec<T>, f: impl Fn(&T) + Sync) {
    if items.is_empty() {
        return;
    }
    let chunk = items.len().div_ceil(SHEET_THREADS).max(1);
    let f = &f;
    std::thread::scope(|sc| {
        let hs: Vec<_> = items
            .chunks(chunk)
            .map(|part| {
                sc.spawn(move || {
                    for item in part {
                        f(item);
                    }
                })
            })
            .collect();
        for h in hs {
            let _ = h.join();
        }
    });
}

fn save_jpeg(img: &RgbImage, path: &Path) -> Result<(), String> {
    image::DynamicImage::ImageRgb8(img.clone())
        .save_with_format(path, image::ImageFormat::Jpeg)
        .map_err(|e| format!("儲存拼圖失敗 {}：{e}", path.display()))
}

struct MaskJob {
    id: String,
    seg_n: usize,
    start_tc: String,
    end_tc: String,
    start_sec: f64,
    end_sec: f64,
    layout: String,
    source: String,
    still_name: String,
    still_path: String,
    video: Option<PathBuf>,
    pts: [(String, f64); 5],
}

struct UnsureJob {
    id: String,
    seg_n: usize,
    start_tc: String,
    end_tc: String,
    start_sec: f64,
    end_sec: f64,
    kind: String,
    still_name: String,
    still_path: String,
    note: String,
    video: Option<PathBuf>,
    pts: [(String, f64); 3],
}

pub(crate) fn run_audit_sheets(args: AuditSheetsArgs) -> Result<(), String> {
    let output_dir = match args.output_dir {
        Some(p) => p,
        None => read_last_autocut()
            .map(|p| PathBuf::from(p.output_dir))
            .ok_or("找不到 last_autocut.json，請指定輸出資料夾路徑")?,
    };
    let work = output_dir.join(".autocut");
    let sheets_dir = work.join("audit_sheets");
    std::fs::create_dir_all(&sheets_dir).map_err(|e| format!("無法建立稽查目錄：{e}"))?;
    let res = if args.verify {
        run_verify(&output_dir, &sheets_dir)
    } else {
        run_full_audit(&output_dir, &sheets_dir)
    };
    if let Err(ref e) = res {
        let _ = std::fs::write(sheets_dir.join("error.txt"), e);
    } else {
        let _ = std::fs::remove_file(sheets_dir.join("error.txt"));
    }
    res
}

fn read_manifest(output_dir: &Path) -> Result<AuditManifest, String> {
    let audit_path = output_dir.join(".autocut").join(AUDIT_FILE);
    let raw = std::fs::read_to_string(&audit_path)
        .map_err(|e| format!("讀不到 {}：{e}", audit_path.display()))?;
    serde_json::from_str(raw.trim_start_matches('\u{feff}'))
        .map_err(|e| format!("audit.json 格式錯誤：{e}"))
}

fn run_full_audit(output_dir: &Path, sheets_dir: &Path) -> Result<(), String> {
    let manifest = read_manifest(output_dir)?;
    let ffmpeg = find_ffmpeg()?;
    let watcher_active = read_active_lock(output_dir).is_some();

    let mut mask_jobs = Vec::new();
    let mut unsure_jobs = Vec::new();
    for seg in &manifest.segments {
        for m in &seg.masks {
            let id = format!("M{:02}", mask_jobs.len() + 1);
            let dur = (m.end_sec - m.start_sec).max(0.0);
            let mid = (m.start_sec + m.end_sec) * 0.5;
            let video = piece_and_offset(&seg.pieces, mid)
                .and_then(|(p, _)| resolve_piece_file(p, output_dir, &manifest.watch_dir));
            let local_at = |t: f64| piece_and_offset(&seg.pieces, t).map_or(0.0, |(_, l)| l);
            let pad = (dur * 0.25).min(0.5);
            mask_jobs.push(MaskJob {
                id,
                seg_n: seg.n,
                start_tc: m.start_tc.clone(),
                end_tc: m.end_tc.clone(),
                start_sec: m.start_sec,
                end_sec: m.end_sec,
                layout: format!("{:?}", m.layout),
                source: m.source.clone(),
                still_name: m.still_name.clone(),
                still_path: m.still_path.clone(),
                video,
                pts: [
                    ("T-1".into(), local_at((m.start_sec - 1.0).max(0.0))),
                    ("START".into(), local_at(m.start_sec + pad)),
                    ("MID".into(), local_at(mid)),
                    ("END".into(), local_at((m.end_sec - pad).max(m.start_sec))),
                    ("T+1".into(), local_at(m.end_sec + 1.0)),
                ],
            });
        }
        for d in seg
            .ai_decisions
            .iter()
            .filter(|d| d.note.starts_with("本機 AI 不確定"))
        {
            let id = format!("E{:02}", unsure_jobs.len() + 1);
            let dur = (d.end_sec - d.start_sec).max(0.0);
            let mid = (d.start_sec + d.end_sec) * 0.5;
            let video = piece_and_offset(&seg.pieces, mid)
                .and_then(|(p, _)| resolve_piece_file(p, output_dir, &manifest.watch_dir));
            let local_at = |t: f64| piece_and_offset(&seg.pieces, t).map_or(0.0, |(_, l)| l);
            let pad = (dur * 0.2).min(0.3);
            let still_path = manifest
                .stills
                .iter()
                .find(|s| s.name == d.still_name)
                .map(|s| s.path.clone())
                .unwrap_or_default();
            unsure_jobs.push(UnsureJob {
                id,
                seg_n: seg.n,
                start_tc: d.start_tc.clone(),
                end_tc: d.end_tc.clone(),
                start_sec: d.start_sec,
                end_sec: d.end_sec,
                kind: d.kind.clone(),
                still_name: d.still_name.clone(),
                still_path,
                note: d.note.clone(),
                video,
                pts: [
                    ("START".into(), local_at(d.start_sec + pad)),
                    ("MID".into(), local_at(mid)),
                    ("END".into(), local_at((d.end_sec - pad).max(d.start_sec))),
                ],
            });
        }
    }

    // 平行抽遮罩比對圖
    let mask_slots: std::sync::Mutex<Vec<(usize, Vec<Option<RgbImage>>)>> =
        std::sync::Mutex::new(Vec::new());
    let indexed_masks: Vec<(usize, &MaskJob)> = mask_jobs.iter().enumerate().collect();
    run_jobs(indexed_masks, |&(idx, job)| {
        let mut tiles = Vec::with_capacity(6);
        for (_, sec) in &job.pts {
            tiles.push(
                job.video
                    .as_deref()
                    .and_then(|v| grab_tile(&ffmpeg, v, *sec, MASK_TILE_W, MASK_TILE_H)),
            );
        }
        tiles.push(load_still_tile(&job.still_path, MASK_TILE_W, MASK_TILE_H));
        mask_slots.lock().unwrap().push((idx, tiles));
    });
    let mut mask_tiles = mask_slots.into_inner().unwrap();
    mask_tiles.sort_by_key(|(i, _)| *i);

    let mut masks_sheets = Vec::new();
    let mut mask_entries = Vec::new();
    let yellow = Rgb([255, 224, 64]);
    let white = Rgb([245, 245, 245]);
    let hdr_bg = Rgb([36, 40, 52]);
    for (si, chunk) in mask_tiles.chunks(MASKS_PER_SHEET).enumerate() {
        let name = format!("masks_part{}.jpg", si + 1);
        let sheet_w = MASK_TILE_W * 6;
        let sheet_h = chunk.len() as u32 * (MASK_TILE_H + ROW_HDR_H);
        let mut canvas = RgbImage::from_pixel(sheet_w, sheet_h, Rgb([20, 20, 24]));
        for (row, (idx, tiles)) in chunk.iter().enumerate() {
            let job = &mask_jobs[*idx];
            let y0 = row as u32 * (MASK_TILE_H + ROW_HDR_H);
            fill_rect(&mut canvas, 0, y0, sheet_w, ROW_HDR_H, hdr_bg);
            let hdr = format!(
                "{} | S{} | {}-{} | {:.1}S",
                job.id,
                job.seg_n,
                job.start_tc,
                job.end_tc,
                (job.end_sec - job.start_sec).max(0.0)
            );
            draw_tag(&mut canvas, 4, y0 + 2, &hdr, yellow);
            for (col, tile) in tiles.iter().enumerate() {
                let x0 = col as u32 * MASK_TILE_W;
                if let Some(img) = tile {
                    imageops::replace(&mut canvas, img, x0 as i64, (y0 + ROW_HDR_H) as i64);
                }
                let cap = job.pts.get(col).map_or("STILL", |(c, _)| c.as_str());
                draw_tag(&mut canvas, x0, y0 + ROW_HDR_H, cap, white);
            }
            mask_entries.push(MaskEntry {
                id: job.id.clone(),
                segment: job.seg_n,
                start_tc: job.start_tc.clone(),
                end_tc: job.end_tc.clone(),
                start_sec: job.start_sec,
                end_sec: job.end_sec,
                duration_sec: (job.end_sec - job.start_sec).max(0.0),
                layout: job.layout.clone(),
                source: job.source.clone(),
                still_name: job.still_name.clone(),
                sheet: name.clone(),
            });
        }
        save_jpeg(&canvas, &sheets_dir.join(&name))?;
        masks_sheets.push(name);
    }

    // 平行抽升階候選圖
    let unsure_slots: std::sync::Mutex<Vec<(usize, Vec<Option<RgbImage>>)>> =
        std::sync::Mutex::new(Vec::new());
    let indexed_unsure: Vec<(usize, &UnsureJob)> = unsure_jobs.iter().enumerate().collect();
    run_jobs(indexed_unsure, |&(idx, job)| {
        let mut tiles = Vec::with_capacity(4);
        for (_, sec) in &job.pts {
            tiles.push(
                job.video
                    .as_deref()
                    .and_then(|v| grab_tile(&ffmpeg, v, *sec, WIDE_TILE_W, WIDE_TILE_H)),
            );
        }
        tiles.push(if job.still_path.is_empty() {
            None
        } else {
            load_still_tile(&job.still_path, WIDE_TILE_W, WIDE_TILE_H)
        });
        unsure_slots.lock().unwrap().push((idx, tiles));
    });
    let mut unsure_tiles = unsure_slots.into_inner().unwrap();
    unsure_tiles.sort_by_key(|(i, _)| *i);

    let mut unsure_sheets = Vec::new();
    let mut unsure_entries = Vec::new();
    for (si, chunk) in unsure_tiles.chunks(UNSURE_PER_SHEET).enumerate() {
        let name = format!("unsure_part{}.jpg", si + 1);
        let sheet_w = WIDE_TILE_W * 4;
        let sheet_h = chunk.len() as u32 * (WIDE_TILE_H + ROW_HDR_H);
        let mut canvas = RgbImage::from_pixel(sheet_w, sheet_h, Rgb([20, 20, 24]));
        for (row, (idx, tiles)) in chunk.iter().enumerate() {
            let job = &unsure_jobs[*idx];
            let y0 = row as u32 * (WIDE_TILE_H + ROW_HDR_H);
            fill_rect(&mut canvas, 0, y0, sheet_w, ROW_HDR_H, hdr_bg);
            let hdr = format!(
                "{} | S{} | {}-{} | {:.1}S",
                job.id,
                job.seg_n,
                job.start_tc,
                job.end_tc,
                (job.end_sec - job.start_sec).max(0.0)
            );
            draw_tag(&mut canvas, 4, y0 + 2, &hdr, yellow);
            for (col, tile) in tiles.iter().enumerate() {
                let x0 = col as u32 * WIDE_TILE_W;
                if let Some(img) = tile {
                    imageops::replace(&mut canvas, img, x0 as i64, (y0 + ROW_HDR_H) as i64);
                }
                let cap = job.pts.get(col).map_or("STILL", |(c, _)| c.as_str());
                draw_tag(&mut canvas, x0, y0 + ROW_HDR_H, cap, white);
            }
            unsure_entries.push(UnsureEntry {
                id: job.id.clone(),
                segment: job.seg_n,
                start_tc: job.start_tc.clone(),
                end_tc: job.end_tc.clone(),
                start_sec: job.start_sec,
                end_sec: job.end_sec,
                kind: job.kind.clone(),
                still_name: job.still_name.clone(),
                note: job.note.clone(),
                sheet: name.clone(),
            });
        }
        save_jpeg(&canvas, &sheets_dir.join(&name))?;
        unsure_sheets.push(name);
    }

    let index = AuditSheetsIndex {
        output_dir: output_dir.display().to_string(),
        watcher_active,
        masks_sheets,
        unsure_sheets,
        masks: mask_entries,
        unsure: unsure_entries,
    };
    let json = serde_json::to_string_pretty(&index).map_err(|e| e.to_string())?;
    std::fs::write(sheets_dir.join("index.json"), json).map_err(|e| e.to_string())
}

fn run_verify(output_dir: &Path, sheets_dir: &Path) -> Result<(), String> {
    let manifest = read_manifest(output_dir)?;
    let ffmpeg = find_ffmpeg()?;
    let ov_path = output_dir.join(".autocut").join(OVERRIDES_FILE);
    let raw = std::fs::read_to_string(&ov_path)
        .map_err(|e| format!("讀不到 {}：{e}", ov_path.display()))?;
    let ov = parse_overrides(&raw)?;

    let mut items = Vec::new();
    let mut jobs: Vec<(String, PathBuf, f64)> = Vec::new();
    for (seg_key, seg_ov) in &ov.segments {
        let Ok(seg_n) = seg_key.parse::<usize>() else {
            continue;
        };
        let mp4 = manifest
            .segments
            .iter()
            .find(|s| s.n == seg_n)
            .map(|s| PathBuf::from(&s.output_mp4))
            .unwrap_or_else(|| output_dir.join(format!("第{seg_n}段.mp4")));
        for (i, &(a, b)) in seg_ov.exclude.iter().enumerate() {
            let mid = (a + b) * 0.5;
            let id = format!("S{seg_n} EX{}", i + 1);
            items.push(VerifyEntry {
                id: id.clone(),
                segment: seg_n,
                kind: "exclude".into(),
                start_sec: a,
                end_sec: b,
                sample_sec: mid,
            });
            jobs.push((id, mp4.clone(), mid));
        }
        for (i, add) in seg_ov.add.iter().enumerate() {
            let mid = (add.start + add.end) * 0.5;
            let id = format!("S{seg_n} ADD{}", i + 1);
            items.push(VerifyEntry {
                id: id.clone(),
                segment: seg_n,
                kind: "add".into(),
                start_sec: add.start,
                end_sec: add.end,
                sample_sec: mid,
            });
            jobs.push((id, mp4.clone(), mid));
        }
    }
    if jobs.is_empty() {
        return Err("mask_overrides.json 裡沒有任何 exclude 或 add 區間可驗收".into());
    }
    let slots: std::sync::Mutex<Vec<(usize, Option<RgbImage>)>> = std::sync::Mutex::new(Vec::new());
    let indexed: Vec<(usize, &(String, PathBuf, f64))> = jobs.iter().enumerate().collect();
    run_jobs(indexed, |&(idx, (_, mp4, sec))| {
        let img = grab_tile(&ffmpeg, mp4, *sec, WIDE_TILE_W, WIDE_TILE_H);
        slots.lock().unwrap().push((idx, img));
    });
    let mut tiles = slots.into_inner().unwrap();
    tiles.sort_by_key(|(i, _)| *i);

    let rows = tiles.len().div_ceil(VERIFY_COLS) as u32;
    let sheet_w = WIDE_TILE_W * VERIFY_COLS as u32;
    let sheet_h = rows * (WIDE_TILE_H + ROW_HDR_H);
    let mut canvas = RgbImage::from_pixel(sheet_w, sheet_h, Rgb([20, 20, 24]));
    let green = Rgb([120, 255, 140]);
    for (i, (_, img)) in tiles.iter().enumerate() {
        let r = (i / VERIFY_COLS) as u32;
        let c = (i % VERIFY_COLS) as u32;
        let x0 = c * WIDE_TILE_W;
        let y0 = r * (WIDE_TILE_H + ROW_HDR_H);
        if let Some(im) = img {
            imageops::replace(&mut canvas, im, x0 as i64, (y0 + ROW_HDR_H) as i64);
        }
        let lbl = format!("{} | {}", jobs[i].0, tc(jobs[i].2));
        draw_tag(&mut canvas, x0 + 2, y0 + 2, &lbl, green);
    }
    let sheet_name = "verify_overrides.jpg".to_string();
    save_jpeg(&canvas, &sheets_dir.join(&sheet_name))?;
    let idx = VerifyIndex {
        output_dir: output_dir.display().to_string(),
        sheet: sheet_name,
        items,
    };
    let json = serde_json::to_string_pretty(&idx).map_err(|e| e.to_string())?;
    std::fs::write(sheets_dir.join("verify_index.json"), json).map_err(|e| e.to_string())
}
