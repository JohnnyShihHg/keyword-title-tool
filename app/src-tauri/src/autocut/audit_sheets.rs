//! `--audit-sheets` 早期 CLI 子指令：不開視窗、不碰 `single_instance` 鎖，直接讀取
//! `<輸出資料夾>\.autocut\audit.json` 並以 ffmpeg 平行產出遮罩／升階候選／整段總覽／秒數放大／覆寫驗收比對拼圖。

use super::lock::{app_data_dir, read_active_lock, read_last_autocut};
use crate::video::command;
use keyword_title_core::autocut::audit::{AuditManifest, AuditPiece, AuditSegment, AUDIT_FILE};
use keyword_title_core::autocut::image::{self, imageops, Rgb, RgbImage};
use keyword_title_core::autocut::overrides::{parse_overrides, OverrideMode, OVERRIDES_FILE};
use keyword_title_core::autocut::{tc, FPS};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Stdio;

/// 同時抽取比對畫格的執行緒數
const SHEET_THREADS: usize = 4;
/// 遮罩比對圖單格寬高（6 欄 = 1920×180）
const MASK_TILE_W: u32 = 320;
const MASK_TILE_H: u32 = 180;
/// 每張遮罩拼圖最多放幾條遮罩
const MASKS_PER_SHEET: usize = 5;
/// 升階候選、秒數放大與覆寫驗收拼圖單格寬高（4 欄 = 1920×270）
const WIDE_TILE_W: u32 = 480;
const WIDE_TILE_H: u32 = 270;
/// 每張升階候選拼圖最多放幾條
const UNSURE_PER_SHEET: usize = 6;
/// 整段總覽拼圖單格寬高與排版（5 欄 × 8 列 = 40 格，每張最高 1920×1920）
const OVERVIEW_TILE_W: u32 = 384;
const OVERVIEW_TILE_H: u32 = 216;
const OVERVIEW_COLS: usize = 5;
const OVERVIEW_ROWS_PER_SHEET: usize = 8;
/// 整段總覽預設抽格間隔（秒）：兼顧抓漏遮與拼圖張數（15 分鐘段約 6 張）
const OVERVIEW_DEFAULT_STEP_SECS: f64 = 4.0;
/// 指定秒數放大拼圖排版（4 欄 × 6 列 = 每張 24 格，1920×1764）
const ZOOM_COLS: usize = 4;
const ZOOM_ROWS_PER_SHEET: usize = 6;
/// 單次 `--overview` 或 `--zoom` 允許的最大總抽格數，避免誤填極小 `--step` 卡死
const MAX_AUDIT_TILES_PER_RUN: usize = 600;
/// 最小允許的抽格步距（約 1 格 29.97fps）
const MIN_SAMPLE_STEP_SECS: f64 = 0.03;
/// `replace` 模式驗收時，被清掉的原遮罩區間至少達此秒數才抽格，忽略極短邊界殘片
const MIN_VERIFY_CLEARED_SECS: f64 = 0.10;
/// 每列標題列高度（px）
const ROW_HDR_H: u32 = 24;
/// 覆寫驗收圖每列最多放幾格
const VERIFY_COLS: usize = 4;

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) enum AuditSheetsMode {
    #[default]
    Full,
    Verify,
    /// `--overview <seg|all|1,4>`：整段定時抽格總覽（抓漏遮或快速掃視段落結構）
    Overview {
        /// 空陣列代表 `all`（所有已完成或有長度的段落）
        segments: Vec<usize>,
    },
    /// `--zoom <seg> <start> <end>`：指定秒數區間高密度放大（抓精準切點或漏遮起訖）
    Zoom {
        segment: usize,
        start_sec: f64,
        end_sec: f64,
    },
}

#[derive(Clone, Debug, Default)]
pub(crate) struct AuditSheetsArgs {
    pub(crate) output_dir: Option<PathBuf>,
    pub(crate) verify: bool,
    pub(crate) mode: AuditSheetsMode,
    pub(crate) step_sec: Option<f64>,
    pub(crate) rendered: bool,
    pub(crate) parse_error: Option<String>,
}

#[derive(Serialize, Deserialize)]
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

#[derive(Serialize, Deserialize)]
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

#[derive(Serialize, Deserialize)]
struct AuditSheetsIndex {
    output_dir: String,
    watcher_active: bool,
    masks_sheets: Vec<String>,
    unsure_sheets: Vec<String>,
    masks: Vec<MaskEntry>,
    unsure: Vec<UnsureEntry>,
}

#[derive(Serialize)]
struct TimelineTileEntry {
    sec: f64,
    tc: String,
    masked: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    still_name: String,
    sheet: String,
}

#[derive(Serialize)]
struct OverviewSegmentEntry {
    segment: usize,
    duration_sec: f64,
    step_sec: f64,
    source: &'static str,
    sheets: Vec<String>,
    tiles: Vec<TimelineTileEntry>,
}

#[derive(Serialize)]
struct OverviewIndex {
    output_dir: String,
    watcher_active: bool,
    step_sec: f64,
    rendered: bool,
    segments: Vec<OverviewSegmentEntry>,
}

#[derive(Serialize)]
struct ZoomIndex {
    output_dir: String,
    watcher_active: bool,
    segment: usize,
    start_sec: f64,
    end_sec: f64,
    step_sec: f64,
    source: &'static str,
    sheets: Vec<String>,
    tiles: Vec<TimelineTileEntry>,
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

/// 解析秒數或時間碼字串（支援純秒數 `67.5`、`01:07.5`、`00:01:07.500` 與剪輯時間碼 `00;01;07;15`）
pub(crate) fn parse_audit_time_sec(raw: &str) -> Result<f64, String> {
    let norm: String = raw
        .trim()
        .chars()
        .map(|c| match c {
            '０'..='９' => char::from_u32(c as u32 - '０' as u32 + '0' as u32).unwrap_or(c),
            '：' => ':',
            '；' => ';',
            '．' => '.',
            other => other,
        })
        .collect();
    if norm.is_empty() {
        return Err("時間不可空白".into());
    }
    if !norm.contains([':', ';']) {
        let v: f64 = norm.parse().map_err(|_| format!("看不懂秒數：「{raw}」"))?;
        if !v.is_finite() || v < 0.0 {
            return Err(format!("秒數必須為非負數：「{raw}」"));
        }
        return Ok(v);
    }
    let parts: Vec<&str> = norm.split([':', ';']).collect();
    match parts.as_slice() {
        [m_s, s_s] => {
            let m: f64 = m_s
                .parse()
                .map_err(|_| format!("時間格式錯誤：「{raw}」"))?;
            let s: f64 = s_s
                .parse()
                .map_err(|_| format!("時間格式錯誤：「{raw}」"))?;
            if !m.is_finite() || !s.is_finite() || m < 0.0 || s < 0.0 {
                return Err(format!("時間不可為負數：「{raw}」"));
            }
            Ok(m * 60.0 + s)
        }
        [h_s, m_s, s_s] => {
            let h: f64 = h_s
                .parse()
                .map_err(|_| format!("時間格式錯誤：「{raw}」"))?;
            let m: f64 = m_s
                .parse()
                .map_err(|_| format!("時間格式錯誤：「{raw}」"))?;
            let s: f64 = s_s
                .parse()
                .map_err(|_| format!("時間格式錯誤：「{raw}」"))?;
            if !h.is_finite() || !m.is_finite() || !s.is_finite() || h < 0.0 || m < 0.0 || s < 0.0 {
                return Err(format!("時間不可為負數：「{raw}」"));
            }
            Ok(h * 3600.0 + m * 60.0 + s)
        }
        [h_s, m_s, s_s, f_s] => {
            let h: f64 = h_s
                .parse()
                .map_err(|_| format!("時間碼格式錯誤：「{raw}」"))?;
            let m: f64 = m_s
                .parse()
                .map_err(|_| format!("時間碼格式錯誤：「{raw}」"))?;
            let s: f64 = s_s
                .parse()
                .map_err(|_| format!("時間碼格式錯誤：「{raw}」"))?;
            let f: f64 = f_s
                .parse()
                .map_err(|_| format!("時間碼格數錯誤：「{raw}」"))?;
            if !h.is_finite()
                || !m.is_finite()
                || !s.is_finite()
                || !f.is_finite()
                || h < 0.0
                || m < 0.0
                || s < 0.0
                || f < 0.0
            {
                return Err(format!("時間碼不可為負數：「{raw}」"));
            }
            Ok(h * 3600.0 + m * 60.0 + s + f / FPS)
        }
        _ => Err(format!("時間格式錯誤：「{raw}」")),
    }
}

fn parse_overview_segments(spec: &str) -> Result<Vec<usize>, String> {
    let trimmed = spec.trim();
    if trimmed.eq_ignore_ascii_case("all") || trimmed == "*" {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for part in trimmed.split(',') {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        let n: usize = p
            .parse()
            .map_err(|_| format!("--overview 段號格式錯誤：「{spec}」（可填如 4、1,4 或 all）"))?;
        if n == 0 {
            return Err("--overview 段號從 1 開始（或填 all）".into());
        }
        if !out.contains(&n) {
            out.push(n);
        }
    }
    if out.is_empty() {
        return Err("--overview 後面要接段號（如 4、1,4 或 all）".into());
    }
    Ok(out)
}

/// 從命令列參數解析 `--audit-sheets [輸出資料夾] [--verify | --overview <seg> | --zoom <seg> <start> <end>] [--step <秒>] [--rendered]`
pub(crate) fn parse_audit_sheets_args(args: &[String]) -> Option<AuditSheetsArgs> {
    let pos = args.iter().position(|a| a == "--audit-sheets")?;
    let mut parsed = AuditSheetsArgs::default();
    let mut i = pos + 1;
    while i < args.len() {
        match args[i].as_str() {
            "--verify" => {
                parsed.verify = true;
                parsed.mode = AuditSheetsMode::Verify;
                i += 1;
            }
            "--rendered" | "--from-output" => {
                parsed.rendered = true;
                i += 1;
            }
            "--step" => {
                let Some(val) = args.get(i + 1) else {
                    parsed.parse_error = Some("--step 後面要接抽格秒數（例如 2 或 0.5）".into());
                    return Some(parsed);
                };
                match val.parse::<f64>() {
                    Ok(v) if v.is_finite() && v >= MIN_SAMPLE_STEP_SECS => {
                        parsed.step_sec = Some(v);
                    }
                    _ => {
                        parsed.parse_error = Some(format!(
                            "--step 秒數不合法：「{val}」（至少 {MIN_SAMPLE_STEP_SECS} 秒）"
                        ));
                        return Some(parsed);
                    }
                }
                i += 2;
            }
            "--overview" => {
                let Some(seg_spec) = args.get(i + 1).filter(|s| !s.starts_with("--")) else {
                    parsed.parse_error = Some(
                        "--overview 後面要接段號（例如 --overview 4 或 --overview all）".into(),
                    );
                    return Some(parsed);
                };
                match parse_overview_segments(seg_spec) {
                    Ok(segments) => parsed.mode = AuditSheetsMode::Overview { segments },
                    Err(e) => {
                        parsed.parse_error = Some(e);
                        return Some(parsed);
                    }
                }
                i += 2;
            }
            "--zoom" => {
                let (Some(seg_s), Some(start_s), Some(end_s)) = (
                    args.get(i + 1).filter(|s| !s.starts_with("--")),
                    args.get(i + 2).filter(|s| !s.starts_with("--")),
                    args.get(i + 3).filter(|s| !s.starts_with("--")),
                ) else {
                    parsed.parse_error = Some(
                        "--zoom 後面要接 `<段號> <開始秒或時間碼> <結束秒或時間碼>`（例如 --zoom 4 60 90）"
                            .into(),
                    );
                    return Some(parsed);
                };
                let segment = match seg_s.parse::<usize>() {
                    Ok(n) if n >= 1 => n,
                    _ => {
                        parsed.parse_error = Some(format!("--zoom 段號不合法：「{seg_s}」"));
                        return Some(parsed);
                    }
                };
                let start_sec = match parse_audit_time_sec(start_s) {
                    Ok(v) => v,
                    Err(e) => {
                        parsed.parse_error = Some(format!("--zoom 開始時間錯誤：{e}"));
                        return Some(parsed);
                    }
                };
                let end_sec = match parse_audit_time_sec(end_s) {
                    Ok(v) => v,
                    Err(e) => {
                        parsed.parse_error = Some(format!("--zoom 結束時間錯誤：{e}"));
                        return Some(parsed);
                    }
                };
                if end_sec <= start_sec {
                    parsed.parse_error = Some(format!(
                        "--zoom 結束時間（{end_sec:.3}s）必須大於開始時間（{start_sec:.3}s）"
                    ));
                    return Some(parsed);
                }
                parsed.mode = AuditSheetsMode::Zoom {
                    segment,
                    start_sec,
                    end_sec,
                };
                i += 4;
            }
            flag if flag.starts_with("--") => {
                parsed.parse_error = Some(format!("--audit-sheets 不認識參數：{flag}"));
                return Some(parsed);
            }
            dir => {
                if parsed.output_dir.is_none() {
                    parsed.output_dir = Some(PathBuf::from(dir));
                }
                i += 1;
            }
        }
    }
    Some(parsed)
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
        'J' => [0x07, 0x02, 0x02, 0x02, 0x12, 0x12, 0x0C],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x11, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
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
        '_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1F],
        '+' => [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00],
        ':' => [0x00, 0x04, 0x04, 0x00, 0x04, 0x04, 0x00],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        '/' => [0x01, 0x02, 0x02, 0x04, 0x08, 0x08, 0x10],
        '[' | '(' => [0x0E, 0x08, 0x08, 0x08, 0x08, 0x08, 0x0E],
        ']' | ')' => [0x0E, 0x02, 0x02, 0x02, 0x02, 0x02, 0x0E],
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
    let output_dir_opt = args
        .output_dir
        .clone()
        .or_else(|| read_last_autocut().map(|p| PathBuf::from(p.output_dir)));
    if let Some(err) = args.parse_error {
        if let Some(ref dir) = output_dir_opt {
            let sheets_dir = dir.join(".autocut").join("audit_sheets");
            let _ = std::fs::create_dir_all(&sheets_dir);
            let _ = std::fs::write(sheets_dir.join("error.txt"), &err);
        }
        return Err(err);
    }
    let output_dir = output_dir_opt.ok_or("找不到 last_autocut.json，請指定輸出資料夾路徑")?;
    let work = output_dir.join(".autocut");
    let sheets_dir = work.join("audit_sheets");
    std::fs::create_dir_all(&sheets_dir).map_err(|e| format!("無法建立稽查目錄：{e}"))?;
    let mode = if args.verify && args.mode == AuditSheetsMode::Full {
        AuditSheetsMode::Verify
    } else {
        args.mode
    };
    let res = match mode {
        AuditSheetsMode::Verify => run_verify(&output_dir, &sheets_dir),
        AuditSheetsMode::Overview { segments } => run_overview(
            &output_dir,
            &sheets_dir,
            &segments,
            args.step_sec,
            args.rendered,
        ),
        AuditSheetsMode::Zoom {
            segment,
            start_sec,
            end_sec,
        } => run_zoom(
            &output_dir,
            &sheets_dir,
            segment,
            (start_sec, end_sec),
            args.step_sec,
            args.rendered,
        ),
        AuditSheetsMode::Full => run_full_audit(&output_dir, &sheets_dir),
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

fn short_mm_ss(sec: f64) -> String {
    let tenths = (sec.max(0.0) * 10.0).round() as u64;
    let total_s = tenths / 10;
    let d = tenths % 10;
    if total_s >= 3600 {
        format!(
            "{}:{:02}:{:02}.{d}",
            total_s / 3600,
            total_s / 60 % 60,
            total_s % 60
        )
    } else {
        format!("{:02}:{:02}.{d}", total_s / 60, total_s % 60)
    }
}

/// 依 `rendered` 選項決定抽格來源：預設優先抽原始側錄／母帶（抓漏遮與來源字最準），找不到原檔時自動退回成品 MP4
fn resolve_segment_sample_video(
    seg: &AuditSegment,
    out_sec: f64,
    output_dir: &Path,
    watch_dir: &str,
    rendered: bool,
) -> Option<(PathBuf, f64, &'static str)> {
    let out_mp4 = if !seg.output_mp4.is_empty() {
        PathBuf::from(&seg.output_mp4)
    } else {
        output_dir.join(format!("第{}段.mp4", seg.n))
    };
    if rendered {
        return out_mp4.is_file().then_some((out_mp4, out_sec, "rendered"));
    }
    if let Some((piece, local_sec)) = piece_and_offset(&seg.pieces, out_sec) {
        if let Some(raw_file) = resolve_piece_file(piece, output_dir, watch_dir) {
            return Some((raw_file, local_sec, "raw"));
        }
    }
    out_mp4.is_file().then_some((out_mp4, out_sec, "rendered"))
}

fn sample_timestamps(start: f64, end: f64, step: f64) -> Result<Vec<f64>, String> {
    if !step.is_finite() || step < MIN_SAMPLE_STEP_SECS {
        return Err(format!("抽格間隔不合法：{step}"));
    }
    if end <= start {
        return Err(format!(
            "結束秒數（{end:.3}）必須大於開始秒數（{start:.3}）"
        ));
    }
    let est = ((end - start) / step).floor() as usize + 1;
    if est > MAX_AUDIT_TILES_PER_RUN {
        return Err(format!(
            "抽格數量過多（預估 {est} 格，上限 {MAX_AUDIT_TILES_PER_RUN} 格），請調大 --step 或縮小區間"
        ));
    }
    let mut pts = Vec::with_capacity(est);
    let mut k = 0usize;
    loop {
        let t = start + (k as f64) * step;
        if t > end - 1e-6 && !pts.is_empty() {
            break;
        }
        pts.push(t.min(end));
        k += 1;
        if pts.len() >= MAX_AUDIT_TILES_PER_RUN {
            break;
        }
    }
    Ok(pts)
}

fn mask_at_sec(seg: &AuditSegment, t: f64) -> Option<&str> {
    seg.masks
        .iter()
        .find(|m| t >= m.start_sec - 1e-3 && t < m.end_sec + 1e-3)
        .map(|m| m.still_name.as_str())
}

struct GridRenderSpec<'a> {
    output_dir: &'a Path,
    watch_dir: &'a str,
    sheets_dir: &'a Path,
    rendered: bool,
    tile_w: u32,
    tile_h: u32,
    cols: usize,
    rows_per_sheet: usize,
    sheet_prefix: &'a str,
    precise_label: bool,
}

fn render_timeline_sheets(
    ffmpeg: &Path,
    seg: &AuditSegment,
    pts: &[f64],
    spec: &GridRenderSpec<'_>,
) -> Result<(Vec<String>, Vec<TimelineTileEntry>, &'static str), String> {
    let mut source_used: &'static str = if spec.rendered { "rendered" } else { "raw" };
    let jobs: Vec<(f64, Option<(PathBuf, f64)>)> = pts
        .iter()
        .map(|&t| {
            let resolved = resolve_segment_sample_video(
                seg,
                t,
                spec.output_dir,
                spec.watch_dir,
                spec.rendered,
            );
            if let Some((_, _, src)) = resolved {
                source_used = src;
            }
            (t, resolved.map(|(p, s, _)| (p, s)))
        })
        .collect();
    if jobs.iter().all(|(_, src)| src.is_none()) {
        return Err(format!(
            "第 {} 段找不到原始側錄／母帶與成品 MP4，無法抽格",
            seg.n
        ));
    }

    let slots: std::sync::Mutex<Vec<(usize, Option<RgbImage>)>> = std::sync::Mutex::new(Vec::new());
    let indexed: Vec<(usize, &(f64, Option<(PathBuf, f64)>))> = jobs.iter().enumerate().collect();
    let (tw, th) = (spec.tile_w, spec.tile_h);
    run_jobs(indexed, |&(idx, (_, src))| {
        let img = src
            .as_ref()
            .and_then(|(v, sec)| grab_tile(ffmpeg, v, *sec, tw, th));
        slots.lock().unwrap().push((idx, img));
    });
    let mut tiles = slots.into_inner().unwrap();
    tiles.sort_by_key(|(i, _)| *i);

    let per_sheet = spec.cols * spec.rows_per_sheet;
    let hdr_bg = Rgb([36, 40, 52]);
    let mask_bg = Rgb([68, 52, 20]);
    let yellow = Rgb([255, 224, 64]);
    let white = Rgb([245, 245, 245]);

    let mut sheets = Vec::new();
    let mut entries = Vec::with_capacity(tiles.len());
    for (si, chunk) in tiles.chunks(per_sheet).enumerate() {
        let sheet_name = format!("{}_part{}.jpg", spec.sheet_prefix, si + 1);
        let rows = chunk.len().div_ceil(spec.cols) as u32;
        let sheet_w = tw * spec.cols as u32;
        let sheet_h = rows * (th + ROW_HDR_H);
        let mut canvas = RgbImage::from_pixel(sheet_w, sheet_h, Rgb([20, 20, 24]));
        for (k, &(idx, ref img)) in chunk.iter().enumerate() {
            let t = pts[idx];
            let r = (k / spec.cols) as u32;
            let c = (k % spec.cols) as u32;
            let x0 = c * tw;
            let y0 = r * (th + ROW_HDR_H);
            let active_still = mask_at_sec(seg, t);
            let masked = active_still.is_some();
            fill_rect(
                &mut canvas,
                x0,
                y0,
                tw,
                ROW_HDR_H,
                if masked { mask_bg } else { hdr_bg },
            );
            if let Some(im) = img {
                imageops::replace(&mut canvas, im, x0 as i64, (y0 + ROW_HDR_H) as i64);
            }
            let lbl = if spec.precise_label {
                format!(
                    "{:.2}S | {}{}",
                    t,
                    tc(t),
                    if masked { " [MASK]" } else { "" }
                )
            } else {
                format!(
                    "{:.1}S | {}{}",
                    t,
                    short_mm_ss(t),
                    if masked { " [MASK]" } else { "" }
                )
            };
            draw_tag(
                &mut canvas,
                x0 + 2,
                y0 + 2,
                &lbl,
                if masked { yellow } else { white },
            );
            entries.push(TimelineTileEntry {
                sec: (t * 1000.0).round() / 1000.0,
                tc: tc(t),
                masked,
                still_name: active_still.unwrap_or("").to_string(),
                sheet: sheet_name.clone(),
            });
        }
        save_jpeg(&canvas, &spec.sheets_dir.join(&sheet_name))?;
        sheets.push(sheet_name);
    }
    Ok((sheets, entries, source_used))
}

fn run_overview(
    output_dir: &Path,
    sheets_dir: &Path,
    segments: &[usize],
    step_override: Option<f64>,
    rendered: bool,
) -> Result<(), String> {
    let manifest = read_manifest(output_dir)?;
    let ffmpeg = find_ffmpeg()?;
    let watcher_active = read_active_lock(output_dir).is_some();
    let step = step_override.unwrap_or(OVERVIEW_DEFAULT_STEP_SECS);

    let targets: Vec<&AuditSegment> = if segments.is_empty() {
        manifest
            .segments
            .iter()
            .filter(|s| s.duration_sec > 0.0)
            .collect()
    } else {
        let mut v = Vec::new();
        for &n in segments {
            let seg = manifest
                .segments
                .iter()
                .find(|s| s.n == n)
                .ok_or_else(|| format!("audit.json 裡找不到第 {n} 段"))?;
            if seg.duration_sec <= 0.0 {
                return Err(format!("第 {n} 段長度為 0（尚未錄到或無有效內容）"));
            }
            v.push(seg);
        }
        v
    };
    if targets.is_empty() {
        return Err("audit.json 裡沒有任何有長度的段落可產生總覽".into());
    }

    let mut seg_entries = Vec::with_capacity(targets.len());
    for seg in targets {
        let pts = sample_timestamps(0.0, seg.duration_sec, step)?;
        let prefix = format!("overview_s{}", seg.n);
        let spec = GridRenderSpec {
            output_dir,
            watch_dir: &manifest.watch_dir,
            sheets_dir,
            rendered,
            tile_w: OVERVIEW_TILE_W,
            tile_h: OVERVIEW_TILE_H,
            cols: OVERVIEW_COLS,
            rows_per_sheet: OVERVIEW_ROWS_PER_SHEET,
            sheet_prefix: &prefix,
            precise_label: false,
        };
        let (sheets, tiles, source) = render_timeline_sheets(&ffmpeg, seg, &pts, &spec)?;
        seg_entries.push(OverviewSegmentEntry {
            segment: seg.n,
            duration_sec: seg.duration_sec,
            step_sec: step,
            source,
            sheets,
            tiles,
        });
    }

    let index = OverviewIndex {
        output_dir: output_dir.display().to_string(),
        watcher_active,
        step_sec: step,
        rendered,
        segments: seg_entries,
    };
    let json = serde_json::to_string_pretty(&index).map_err(|e| e.to_string())?;
    std::fs::write(sheets_dir.join("overview_index.json"), json).map_err(|e| e.to_string())
}

fn default_zoom_step(span: f64) -> f64 {
    if span <= 6.0 {
        0.25
    } else if span <= 20.0 {
        0.5
    } else if span <= 60.0 {
        1.0
    } else {
        (span / 48.0).ceil().max(1.0)
    }
}

fn run_zoom(
    output_dir: &Path,
    sheets_dir: &Path,
    segment: usize,
    (start_sec, end_sec): (f64, f64),
    step_override: Option<f64>,
    rendered: bool,
) -> Result<(), String> {
    let manifest = read_manifest(output_dir)?;
    let ffmpeg = find_ffmpeg()?;
    let watcher_active = read_active_lock(output_dir).is_some();
    let seg = manifest
        .segments
        .iter()
        .find(|s| s.n == segment)
        .ok_or_else(|| format!("audit.json 裡找不到第 {segment} 段"))?;
    if seg.duration_sec <= 0.0 {
        return Err(format!("第 {segment} 段長度為 0，無法放大抽格"));
    }
    if start_sec >= seg.duration_sec {
        return Err(format!(
            "第 {segment} 段長度只有 {:.2}s，開始秒數 {:.2}s 已超出段長",
            seg.duration_sec, start_sec
        ));
    }
    let clamped_end = end_sec.min(seg.duration_sec);
    if clamped_end <= start_sec {
        return Err(format!(
            "--zoom 區間無效：{start_sec:.3}s – {clamped_end:.3}s"
        ));
    }
    let step = step_override.unwrap_or_else(|| default_zoom_step(clamped_end - start_sec));
    let pts = sample_timestamps(start_sec, clamped_end, step)?;
    let tag_num = |v: f64| format!("{:.2}", v).replace('.', "p");
    let prefix = format!(
        "zoom_s{}_{}_{}",
        segment,
        tag_num(start_sec),
        tag_num(clamped_end)
    );
    let spec = GridRenderSpec {
        output_dir,
        watch_dir: &manifest.watch_dir,
        sheets_dir,
        rendered,
        tile_w: WIDE_TILE_W,
        tile_h: WIDE_TILE_H,
        cols: ZOOM_COLS,
        rows_per_sheet: ZOOM_ROWS_PER_SHEET,
        sheet_prefix: &prefix,
        precise_label: true,
    };
    let (sheets, tiles, source) = render_timeline_sheets(&ffmpeg, seg, &pts, &spec)?;

    let index = ZoomIndex {
        output_dir: output_dir.display().to_string(),
        watcher_active,
        segment,
        start_sec,
        end_sec: clamped_end,
        step_sec: step,
        source,
        sheets,
        tiles,
    };
    let json = serde_json::to_string_pretty(&index).map_err(|e| e.to_string())?;
    std::fs::write(sheets_dir.join("zoom_index.json"), json).map_err(|e| e.to_string())
}

/// 從一組秒數區間扣掉另一組秒數區間（供 `mode: "replace"` 推算原本被清掉、未被 `add` 覆蓋的區間）
pub(crate) fn subtract_sec_intervals(
    ranges: &[(f64, f64)],
    cuts: &[(f64, f64)],
) -> Vec<(f64, f64)> {
    let mut out = Vec::new();
    for &(a, b) in ranges {
        if b - a < MIN_VERIFY_CLEARED_SECS {
            continue;
        }
        let mut kept = vec![(a, b)];
        for &(cs, ce) in cuts {
            if ce <= cs {
                continue;
            }
            let mut next = Vec::with_capacity(kept.len());
            for (ks, ke) in kept {
                if ce <= ks || cs >= ke {
                    next.push((ks, ke));
                } else {
                    if cs - ks >= MIN_VERIFY_CLEARED_SECS {
                        next.push((ks, cs));
                    }
                    if ke - ce >= MIN_VERIFY_CLEARED_SECS {
                        next.push((ce, ke));
                    }
                }
            }
            kept = next;
            if kept.is_empty() {
                break;
            }
        }
        out.extend(kept);
    }
    out.sort_by(|x, y| x.0.total_cmp(&y.0).then_with(|| x.1.total_cmp(&y.1)));
    out
}

fn collect_replace_cleared_ranges(
    seg_n: usize,
    seg_entry: Option<&AuditSegment>,
    seg_ov: &keyword_title_core::autocut::overrides::SegmentOverride,
    sheets_dir: &Path,
) -> Vec<(f64, f64)> {
    let mut covered: Vec<(f64, f64)> = seg_ov.add.iter().map(|a| (a.start, a.end)).collect();
    covered.extend(seg_ov.exclude.iter().copied());

    // 1. 優先使用重出／重規劃後寫入 audit.json 的 cleared_masks（精確記錄 replace 清掉的原遮罩）
    if let Some(seg) = seg_entry.filter(|s| !s.cleared_masks.is_empty()) {
        let base: Vec<(f64, f64)> = seg
            .cleared_masks
            .iter()
            .map(|m| (m.start_sec, m.end_sec))
            .collect();
        return subtract_sec_intervals(&base, &covered);
    }
    // 2. 若 audit.json 尚未套用此次覆寫（例如覆寫剛寫好、舊 audit.json 仍留著原 masks），從 seg.masks 扣除 add
    if let Some(seg) = seg_entry.filter(|s| !s.override_applied && !s.masks.is_empty()) {
        let base: Vec<(f64, f64)> = seg.masks.iter().map(|m| (m.start_sec, m.end_sec)).collect();
        let diff = subtract_sec_intervals(&base, &covered);
        if !diff.is_empty() {
            return diff;
        }
    }
    // 3. 退回讀步驟 2 產生的 audit_sheets/index.json 舊遮罩紀錄
    if let Ok(raw) = std::fs::read_to_string(sheets_dir.join("index.json")) {
        if let Ok(prev_idx) =
            serde_json::from_str::<AuditSheetsIndex>(raw.trim_start_matches('\u{feff}'))
        {
            let base: Vec<(f64, f64)> = prev_idx
                .masks
                .into_iter()
                .filter(|m| m.segment == seg_n)
                .map(|m| (m.start_sec, m.end_sec))
                .collect();
            return subtract_sec_intervals(&base, &covered);
        }
    }
    Vec::new()
}

fn run_verify(output_dir: &Path, sheets_dir: &Path) -> Result<(), String> {
    let manifest = read_manifest(output_dir)?;
    let ffmpeg = find_ffmpeg()?;
    let ov_path = output_dir.join(".autocut").join(OVERRIDES_FILE);
    let raw = std::fs::read_to_string(&ov_path)
        .map_err(|e| format!("讀不到 {}：{e}", ov_path.display()))?;
    let ov = parse_overrides(&raw)?;

    let mut items = Vec::new();
    let mut jobs: Vec<(String, PathBuf, f64, bool)> = Vec::new();
    for (seg_key, seg_ov) in &ov.segments {
        let Ok(seg_n) = seg_key.parse::<usize>() else {
            continue;
        };
        let seg_entry = manifest.segments.iter().find(|s| s.n == seg_n);
        let mp4 = seg_entry
            .map(|s| PathBuf::from(&s.output_mp4))
            .unwrap_or_else(|| output_dir.join(format!("第{seg_n}段.mp4")));
        if seg_ov.mode == OverrideMode::Replace {
            let cleared = collect_replace_cleared_ranges(seg_n, seg_entry, seg_ov, sheets_dir);
            for (i, (a, b)) in cleared.iter().copied().enumerate() {
                let mid = (a + b) * 0.5;
                let id = format!("S{seg_n} CLR{}", i + 1);
                items.push(VerifyEntry {
                    id: id.clone(),
                    segment: seg_n,
                    kind: "replace_cleared".into(),
                    start_sec: a,
                    end_sec: b,
                    sample_sec: mid,
                });
                jobs.push((id, mp4.clone(), mid, false));
            }
            // replace 清空整段且原本也沒有紀錄、add/exclude 皆為空時，仍抽 1 格中點供確認整段無殘留遮罩
            if cleared.is_empty() && seg_ov.exclude.is_empty() && seg_ov.add.is_empty() {
                let dur = seg_entry.map_or(2.0, |s| s.duration_sec.max(1.0));
                let mid = dur * 0.5;
                let id = format!("S{seg_n} CLEAN");
                items.push(VerifyEntry {
                    id: id.clone(),
                    segment: seg_n,
                    kind: "replace_clean".into(),
                    start_sec: 0.0,
                    end_sec: dur,
                    sample_sec: mid,
                });
                jobs.push((id, mp4.clone(), mid, false));
            }
        }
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
            jobs.push((id, mp4.clone(), mid, false));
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
            jobs.push((id, mp4.clone(), mid, true));
        }
    }
    if jobs.is_empty() {
        return Err("mask_overrides.json 裡沒有任何 exclude、add 或 replace 區間可驗收".into());
    }
    let slots: std::sync::Mutex<Vec<(usize, Option<RgbImage>)>> = std::sync::Mutex::new(Vec::new());
    let indexed: Vec<(usize, &(String, PathBuf, f64, bool))> = jobs.iter().enumerate().collect();
    run_jobs(indexed, |&(idx, (_, mp4, sec, _))| {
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
    let yellow = Rgb([255, 224, 64]);
    for (i, (_, img)) in tiles.iter().enumerate() {
        let r = (i / VERIFY_COLS) as u32;
        let c = (i % VERIFY_COLS) as u32;
        let x0 = c * WIDE_TILE_W;
        let y0 = r * (WIDE_TILE_H + ROW_HDR_H);
        if let Some(im) = img {
            imageops::replace(&mut canvas, im, x0 as i64, (y0 + ROW_HDR_H) as i64);
        }
        let lbl = format!("{} | {}", jobs[i].0, tc(jobs[i].2));
        let color = if jobs[i].3 { yellow } else { green };
        draw_tag(&mut canvas, x0 + 2, y0 + 2, &lbl, color);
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
