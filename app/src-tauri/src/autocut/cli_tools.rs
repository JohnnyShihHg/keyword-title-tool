//! `--write-chapters` 與 `--promo` 早期 CLI 子指令：
//! 不開視窗、不碰 `single_instance` 鎖，直接共用核心排版／匯入／音訊對齊與聰明直拷管線。

use super::lock::{
    app_data_dir, load_app_settings, read_active_lock, read_last_autocut, WATCHER_ACTIVE_PREFIX,
};
use super::smart::{default_audio_codec, fast_copy_plan, smart_render_video, SmartCancel};
use super::{AutocutConfig, TitlesSource};
use crate::video::{
    collect_tail, command, detect_encoder_sync, detect_promo_tail_sync, probe_sync,
    resolve_promo_variant,
};
use keyword_title_core::autocut::audit::WATCHER_LOCK_FILE;
use keyword_title_core::autocut::{H, W};
use keyword_title_core::render::{
    apply_chapters_to_script, format_chapter_timecode, infer_script_settings,
};
use keyword_title_core::smart_render::{self, SMART_FPS_NTSC};
use keyword_title_core::video::{self, Clip, Encoder, Join, RenderSpec};
use keyword_title_core::{sync, Settings};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Instant;

/// 全集章節掃描最多檢查第 1～10 段（與 core `MAX_SEGMENTS` 一致）
const MAX_CHAPTER_SEGMENTS: usize = keyword_title_core::render::MAX_SEGMENTS;
/// 裁切或 promo 起點最小保留長度（秒），避免輸出 0 秒壞檔
const MIN_CLIP_SECS: f64 = 0.1;
/// 預設閃白轉場秒數（與設定頁預設一致）
const DEFAULT_TRANSITION_SECS: f64 = 0.5;
/// 單檔 `--promo trim` 預設尋找的 promo 秒數
const DEFAULT_TRIM_PROMO_SECS: u32 = 45;

#[derive(Clone, Debug)]
pub(crate) struct WriteChaptersArgs {
    pub(crate) output_dir: Option<PathBuf>,
    pub(crate) titles: Option<PathBuf>,
    pub(crate) promo_20: Option<PathBuf>,
    pub(crate) promo_45: Option<PathBuf>,
    pub(crate) no_promo: bool,
    pub(crate) transition: Option<f64>,
    pub(crate) dry_run: bool,
    pub(crate) force: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PromoAction {
    Trim,
    Add,
}

#[derive(Clone, Debug)]
pub(crate) struct PromoArgs {
    pub(crate) action: PromoAction,
    pub(crate) input: PathBuf,
    pub(crate) out: Option<PathBuf>,
    pub(crate) in_place: bool,
    pub(crate) promo: Option<PathBuf>,
    pub(crate) secs: u32,
    pub(crate) adjust: f64,
    pub(crate) fallback_duration: bool,
    pub(crate) cut_at: Option<f64>,
    pub(crate) flash: bool,
    pub(crate) transition: Option<f64>,
    pub(crate) encoder: Option<Encoder>,
}

#[derive(Serialize)]
struct ChapterSegmentEntry {
    segment: usize,
    file: String,
    duration_sec: f64,
    visible_at_sec: f64,
    timecode: String,
}

#[derive(Serialize)]
struct ChaptersResult {
    output_dir: String,
    titles_path: Option<String>,
    dry_run: bool,
    written: bool,
    changed: bool,
    watcher_active: bool,
    with_promo: bool,
    promo_20: Option<String>,
    promo_45: Option<String>,
    transition: f64,
    total_duration_sec: f64,
    segments: Vec<ChapterSegmentEntry>,
    warnings: Vec<String>,
}

#[derive(Serialize)]
struct PromoResult {
    action: &'static str,
    input: String,
    output: String,
    promo: Option<String>,
    promo_secs: Option<u32>,
    method: &'static str,
    correlation: Option<f64>,
    cut_at_sec: Option<f64>,
    input_duration_sec: f64,
    output_duration_sec: f64,
    mode: &'static str,
    elapsed_sec: f64,
    fps: String,
    copy_signature: String,
    detail: Option<String>,
}

struct CliRenderStats {
    mode: &'static str,
    fps: String,
    detail: Option<String>,
}

fn find_tool(name: &str) -> PathBuf {
    let exe = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    };
    if let Some(dir) = app_data_dir() {
        let p = dir.join("tools").join(&exe);
        if p.is_file() {
            return p;
        }
    }
    PathBuf::from(exe)
}

fn parse_encoder_flag(s: &str) -> Option<Encoder> {
    match s.trim().to_ascii_lowercase().as_str() {
        "x264" | "cpu" => Some(Encoder::X264),
        "nvenc" | "nvidia" => Some(Encoder::Nvenc),
        "qsv" | "intel" => Some(Encoder::Qsv),
        "amf" | "amd" => Some(Encoder::Amf),
        "mf" | "wmf" => Some(Encoder::Mf),
        _ => None,
    }
}

fn load_rerender_cfg(output_dir: &Path) -> Option<AutocutConfig> {
    let p = output_dir.join(".autocut").join("rerender_cfg.json");
    let raw = std::fs::read_to_string(p).ok()?;
    serde_json::from_str(raw.trim_start_matches('\u{feff}')).ok()
}

fn write_json_file(path: &Path, value: &impl Serialize) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("無法建立 {}：{e}", parent.display()))?;
    }
    let json = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, &json).map_err(|e| format!("無法寫入 {}：{e}", tmp.display()))?;
    if std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(path);
        std::fs::rename(&tmp, path).map_err(|e| format!("無法寫入 {}：{e}", path.display()))?;
    }
    Ok(())
}

fn write_error_file(path: &Path, msg: &str) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, msg);
}

fn pick_existing_path(candidates: [Option<String>; 3]) -> Option<String> {
    candidates.into_iter().flatten().find(|p| {
        let t = p.trim();
        !t.is_empty() && Path::new(t).is_file()
    })
}

fn clip_from_file(ffprobe: &Path, path: &Path, label: &str, join: Join) -> Result<Clip, String> {
    if !path.is_file() {
        return Err(format!("找不到「{label}」檔案：{}", path.display()));
    }
    let p_str = path.display().to_string();
    let info = probe_sync(ffprobe, &p_str)?;
    Ok(Clip {
        path: p_str,
        duration: info.duration,
        has_audio: info.has_audio,
        start: None,
        end: None,
        join,
        signature: Some(info.copy_signature),
        label: Some(label.to_string()),
        gain_db: 0.0,
    })
}

/// 解析 `--write-chapters [output_dir] [--titles <path>] [--promo-20 <path>] [--promo-45 <path>] [--no-promo] [--transition <secs>] [--dry-run] [--force]`
pub(crate) fn parse_write_chapters_args(
    args: &[String],
) -> Option<Result<WriteChaptersArgs, String>> {
    let pos = args.iter().position(|a| a == "--write-chapters")?;
    let mut parsed = WriteChaptersArgs {
        output_dir: None,
        titles: None,
        promo_20: None,
        promo_45: None,
        no_promo: false,
        transition: None,
        dry_run: false,
        force: false,
    };
    let mut i = pos + 1;
    while i < args.len() {
        match args[i].as_str() {
            "--titles" => {
                let Some(val) = args.get(i + 1) else {
                    return Some(Err("--titles 後面要接文稿 txt 路徑".into()));
                };
                parsed.titles = Some(PathBuf::from(val));
                i += 2;
            }
            "--promo-20" => {
                let Some(val) = args.get(i + 1) else {
                    return Some(Err("--promo-20 後面要接影片路徑".into()));
                };
                parsed.promo_20 = Some(PathBuf::from(val));
                i += 2;
            }
            "--promo-45" => {
                let Some(val) = args.get(i + 1) else {
                    return Some(Err("--promo-45 後面要接影片路徑".into()));
                };
                parsed.promo_45 = Some(PathBuf::from(val));
                i += 2;
            }
            "--transition" => {
                let Some(val) = args.get(i + 1) else {
                    return Some(Err("--transition 後面要接秒數".into()));
                };
                let secs = match val.parse::<f64>() {
                    Ok(v) if v.is_finite() && v >= 0.0 => v,
                    _ => return Some(Err(format!("--transition 秒數不合法：{val}"))),
                };
                parsed.transition = Some(secs);
                i += 2;
            }
            "--no-promo" => {
                parsed.no_promo = true;
                i += 1;
            }
            "--dry-run" => {
                parsed.dry_run = true;
                i += 1;
            }
            "--force" => {
                parsed.force = true;
                i += 1;
            }
            flag if flag.starts_with("--") => {
                return Some(Err(format!("--write-chapters 不認識參數：{flag}")));
            }
            dir => {
                if parsed.output_dir.is_none() {
                    parsed.output_dir = Some(PathBuf::from(dir));
                }
                i += 1;
            }
        }
    }
    Some(Ok(parsed))
}

/// 執行 `--write-chapters`：依成品各段長度與 promo 設定計算全集章節時間標，回寫文稿 `.txt` 並輸出 JSON 摘要。
pub(crate) fn run_write_chapters(args: WriteChaptersArgs) -> Result<(), String> {
    let output_dir = match args.output_dir.clone() {
        Some(d) => d,
        None => PathBuf::from(
            read_last_autocut()
                .ok_or("未指定輸出資料夾，且找不到 last_autocut.json")?
                .output_dir,
        ),
    };
    let err_path = output_dir.join(".autocut").join("chapters_error.txt");
    let _ = std::fs::remove_file(&err_path);
    let res = run_write_chapters_inner(&output_dir, &args);
    if let Err(ref e) = res {
        write_error_file(&err_path, e);
    }
    res
}

fn run_write_chapters_inner(output_dir: &Path, args: &WriteChaptersArgs) -> Result<(), String> {
    if !output_dir.is_dir() {
        return Err(format!("找不到輸出資料夾：{}", output_dir.display()));
    }
    let watcher_active = read_active_lock(output_dir).is_some();
    let cfg = load_rerender_cfg(output_dir);
    let app_settings = load_app_settings();
    let ffprobe = find_tool("ffprobe");

    let mut seg_files = Vec::new();
    for n in 1..=MAX_CHAPTER_SEGMENTS {
        let p = output_dir.join(format!("第{n}段.mp4"));
        if p.is_file() {
            seg_files.push((n, p));
        }
    }
    if seg_files.is_empty() {
        return Err(format!("{} 內找不到任何 第N段.mp4", output_dir.display()));
    }

    let promo_20 = if args.no_promo {
        None
    } else if let Some(ref p) = args.promo_20 {
        if !p.is_file() {
            return Err(format!("找不到 --promo-20 檔案：{}", p.display()));
        }
        Some(p.display().to_string())
    } else {
        pick_existing_path([
            cfg.as_ref().map(|c| c.promo_20.clone()),
            app_settings.as_ref().map(|s| s.promo_20_path.clone()),
            None,
        ])
    };
    let promo_45 = if args.no_promo {
        None
    } else if let Some(ref p) = args.promo_45 {
        if !p.is_file() {
            return Err(format!("找不到 --promo-45 檔案：{}", p.display()));
        }
        Some(p.display().to_string())
    } else {
        pick_existing_path([
            cfg.as_ref().map(|c| c.promo_45.clone()),
            app_settings.as_ref().map(|s| s.promo_45_path.clone()),
            None,
        ])
    };
    let transition = args
        .transition
        .or_else(|| cfg.as_ref().map(|c| c.transition))
        .or_else(|| app_settings.as_ref().map(|s| s.transition_secs))
        .unwrap_or(DEFAULT_TRANSITION_SECS);
    let with_promo = promo_20.is_some() || promo_45.is_some();

    let mut clips = Vec::new();
    let mut seg_at = Vec::new();
    let mut resolved_p20 = promo_20.clone();
    let mut resolved_p45 = promo_45.clone();

    for (i, (n, path)) in seg_files.iter().enumerate() {
        let join = if with_promo { Join::Flash } else { Join::Cut };
        let clip = clip_from_file(&ffprobe, path, &format!("第 {n} 段"), join)?;
        seg_at.push((*n, path.display().to_string(), clip.duration, clips.len()));
        clips.push(clip);
        if i == 0 {
            if let Some(ref p20_cfg) = promo_20 {
                let target_sig = clips[0].signature.as_deref();
                let res =
                    resolve_promo_variant(&ffprobe, None, p20_cfg, target_sig, SMART_FPS_NTSC)?;
                resolved_p20 = Some(res.path.clone());
                clips.push(Clip {
                    path: res.path,
                    duration: res.info.duration,
                    has_audio: res.info.has_audio,
                    start: None,
                    end: None,
                    join: Join::Cut,
                    signature: Some(res.info.copy_signature),
                    label: Some("Promo 20 秒".to_string()),
                    gain_db: 0.0,
                });
            }
        }
    }
    if let Some(ref p45_cfg) = promo_45 {
        let target_sig = clips.first().and_then(|c| c.signature.as_deref());
        let res = resolve_promo_variant(&ffprobe, None, p45_cfg, target_sig, SMART_FPS_NTSC)?;
        resolved_p45 = Some(res.path.clone());
        clips.push(Clip {
            path: res.path,
            duration: res.info.duration,
            has_audio: res.info.has_audio,
            start: None,
            end: None,
            join: Join::Cut,
            signature: Some(res.info.copy_signature),
            label: Some("Promo 45 秒".to_string()),
            gain_db: 0.0,
        });
    }

    let spec = RenderSpec {
        clips,
        transition,
        width: W,
        height: H,
        fps: SMART_FPS_NTSC.into(),
        encoder: Encoder::X264,
        output: String::new(),
        force_standard: false,
    };
    let (places, total_duration_sec) = video::plan(&spec);
    let chapters: Vec<(usize, f64)> = seg_at
        .iter()
        .map(|&(n, _, _, idx)| (n, places[idx].visible_at))
        .collect();
    let segments: Vec<ChapterSegmentEntry> = seg_at
        .iter()
        .map(|&(n, ref file, dur, idx)| {
            let visible_at_sec = places[idx].visible_at;
            ChapterSegmentEntry {
                segment: n,
                file: file.clone(),
                duration_sec: dur,
                visible_at_sec,
                timecode: format_chapter_timecode(visible_at_sec),
            }
        })
        .collect();

    let titles_path = args.titles.clone().or_else(|| {
        if let Some(c) = cfg.as_ref() {
            match &c.titles {
                TitlesSource::File(p) if !p.trim().is_empty() => return Some(PathBuf::from(p)),
                TitlesSource::Sync(date) => {
                    if let Some(s) = app_settings.as_ref() {
                        if let Some(p) = sync::file_path(s, date) {
                            return Some(p);
                        }
                    }
                }
                _ => {}
            }
        }
        if let (Some(s), Some(c)) = (app_settings.as_ref(), cfg.as_ref()) {
            let tag = c.date_tag.trim();
            if tag.len() == 8 && tag.chars().all(|ch| ch.is_ascii_digit()) {
                return sync::file_path(s, tag);
            }
        }
        None
    });

    let mut written = false;
    let mut changed = false;
    let mut warnings = Vec::new();
    if watcher_active {
        warnings.push(format!(
            "偵測到 {}，請確認監看工具不會同時覆寫文稿",
            WATCHER_LOCK_FILE
        ));
    }

    if !args.dry_run {
        let tpath = titles_path
            .clone()
            .ok_or("找不到文稿 txt 路徑，請用 --titles <文稿路徑> 指定")?;
        if !tpath.is_file() {
            return Err(format!("找不到文稿 txt：{}", tpath.display()));
        }
        let bytes =
            std::fs::read(&tpath).map_err(|e| format!("讀取文稿 {} 失敗：{e}", tpath.display()))?;
        let raw = String::from_utf8(bytes)
            .map_err(|_| format!("文稿 {} 不是 UTF-8 文字檔", tpath.display()))?;
        let effective_settings = match app_settings.as_ref() {
            Some(s) => s.clone(),
            None => infer_script_settings(&raw, &Settings::default()),
        };
        let fallback_date = cfg.as_ref().map(|c| c.date_tag.clone()).unwrap_or_default();
        let applied =
            apply_chapters_to_script(&raw, &chapters, &effective_settings, &fallback_date)?;
        changed = applied.changed;
        for w in applied.warnings {
            warnings.push(match w.segment {
                Some(n) => format!("第{n}段：{}", w.message),
                None => w.message,
            });
        }
        let known = raw.trim_start_matches('\u{feff}');
        if changed || args.force {
            crate::sync::write(
                &tpath,
                &applied.rendered_text,
                Some(known),
                args.force,
                false,
            )
            .map_err(|e| {
                serde_json::to_value(&e)
                    .ok()
                    .and_then(|v| v.get("message").and_then(|m| m.as_str()).map(String::from))
                    .unwrap_or_else(|| format!("寫回文稿失敗：{e:?}"))
            })?;
            written = true;
        }
    }

    let result = ChaptersResult {
        output_dir: output_dir.display().to_string(),
        titles_path: titles_path.map(|p| p.display().to_string()),
        dry_run: args.dry_run,
        written,
        changed,
        watcher_active,
        with_promo,
        promo_20: resolved_p20,
        promo_45: resolved_p45,
        transition,
        total_duration_sec,
        segments,
        warnings,
    };
    let out_json = output_dir.join(".autocut").join("chapters_result.json");
    write_json_file(&out_json, &result)
}

/// 解析 `--promo trim|add <input.mp4> ...`
pub(crate) fn parse_promo_args(args: &[String]) -> Option<Result<PromoArgs, String>> {
    let pos = args.iter().position(|a| a == "--promo")?;
    let action = match args.get(pos + 1).map(String::as_str) {
        Some("trim") => PromoAction::Trim,
        Some("add") => PromoAction::Add,
        other => {
            return Some(Err(format!(
                "--promo 後面要接 trim 或 add（收到：{}）",
                other.unwrap_or("空")
            )));
        }
    };
    let Some(input) = args.get(pos + 2).filter(|a| !a.starts_with("--")) else {
        return Some(Err("--promo trim|add 後面要接輸入影片路徑".into()));
    };
    let mut parsed = PromoArgs {
        action,
        input: PathBuf::from(input),
        out: None,
        in_place: false,
        promo: None,
        secs: DEFAULT_TRIM_PROMO_SECS,
        adjust: 0.0,
        fallback_duration: false,
        cut_at: None,
        flash: false,
        transition: None,
        encoder: None,
    };
    let mut i = pos + 3;
    while i < args.len() {
        match args[i].as_str() {
            "--out" => {
                let Some(val) = args.get(i + 1) else {
                    return Some(Err("--out 後面要接輸出影片路徑".into()));
                };
                parsed.out = Some(PathBuf::from(val));
                i += 2;
            }
            "--promo" => {
                let Some(val) = args.get(i + 1) else {
                    return Some(Err("--promo 後面要接 promo 檔案路徑".into()));
                };
                parsed.promo = Some(PathBuf::from(val));
                i += 2;
            }
            "--secs" => {
                let Some(val) = args.get(i + 1) else {
                    return Some(Err("--secs 後面要接 20 或 45".into()));
                };
                match val.as_str() {
                    "20" => parsed.secs = 20,
                    "45" => parsed.secs = 45,
                    _ => return Some(Err(format!("--secs 只支援 20 或 45（收到：{val}）"))),
                }
                i += 2;
            }
            "--adjust" => {
                let Some(val) = args.get(i + 1) else {
                    return Some(Err("--adjust 後面要接微調秒數".into()));
                };
                match val.parse::<f64>() {
                    Ok(v) if v.is_finite() => parsed.adjust = v,
                    _ => return Some(Err(format!("--adjust 秒數不合法：{val}"))),
                }
                i += 2;
            }
            "--cut-at" => {
                let Some(val) = args.get(i + 1) else {
                    return Some(Err("--cut-at 後面要接切點秒數".into()));
                };
                match val.parse::<f64>() {
                    Ok(v) if v.is_finite() && v > 0.0 => parsed.cut_at = Some(v),
                    _ => return Some(Err(format!("--cut-at 秒數不合法：{val}"))),
                }
                i += 2;
            }
            "--transition" => {
                let Some(val) = args.get(i + 1) else {
                    return Some(Err("--transition 後面要接秒數".into()));
                };
                match val.parse::<f64>() {
                    Ok(v) if v.is_finite() && v >= 0.0 => parsed.transition = Some(v),
                    _ => return Some(Err(format!("--transition 秒數不合法：{val}"))),
                }
                i += 2;
            }
            "--encoder" => {
                let Some(val) = args.get(i + 1) else {
                    return Some(Err("--encoder 後面要接 x264|nvenc|qsv|amf|mf".into()));
                };
                let Some(enc) = parse_encoder_flag(val) else {
                    return Some(Err(format!("不支援的 --encoder：{val}")));
                };
                parsed.encoder = Some(enc);
                i += 2;
            }
            "--in-place" => {
                parsed.in_place = true;
                i += 1;
            }
            "--fallback-duration" => {
                parsed.fallback_duration = true;
                i += 1;
            }
            "--flash" => {
                parsed.flash = true;
                i += 1;
            }
            flag => return Some(Err(format!("--promo 不認識參數：{flag}"))),
        }
    }
    Some(Ok(parsed))
}

fn default_promo_out_path(input: &Path, action: PromoAction, secs: u32) -> PathBuf {
    let stem = input
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("output");
    let suffix = match action {
        PromoAction::Trim => "trimmed".to_string(),
        PromoAction::Add => format!("promo{secs}"),
    };
    input
        .parent()
        .unwrap_or(Path::new("."))
        .join(format!("{stem}.{suffix}.mp4"))
}

fn promo_error_path(target_out: &Path) -> PathBuf {
    let parent = target_out.parent().unwrap_or(Path::new("."));
    let autocut = parent.join(".autocut");
    if autocut.is_dir() {
        autocut.join("promo_error.txt")
    } else {
        target_out.with_extension("promo_error.txt")
    }
}

fn run_ffmpeg_simple(ffmpeg: &Path, args: &[String]) -> Result<(), String> {
    let mut child = command(ffmpeg)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("無法執行 ffmpeg：{e}"))?;
    let tail = collect_tail(child.stderr.take().unwrap());
    let status = child.wait().map_err(|e| e.to_string())?;
    let stderr = tail.join().unwrap_or_default();
    if !status.success() {
        return Err(format!("ffmpeg 失敗：{stderr}"));
    }
    Ok(())
}

fn render_spec_cli(
    ffmpeg: &Path,
    ffprobe: &Path,
    spec: &mut RenderSpec,
    work_dir: &Path,
) -> Result<CliRenderStats, String> {
    std::fs::create_dir_all(work_dir).map_err(|e| format!("無法建立暫存目錄：{e}"))?;
    if video::can_copy_video(spec) {
        if let Some((entries, copy_fps)) = fast_copy_plan(ffprobe, spec) {
            let list = work_dir.join("concat.txt");
            std::fs::write(&list, smart_render::concat_list(&entries, &copy_fps))
                .map_err(|e| e.to_string())?;
            let args = video::build_copy_args(spec, &list.display().to_string());
            let r = run_ffmpeg_simple(ffmpeg, &args);
            let _ = std::fs::remove_dir_all(work_dir);
            r?;
            return Ok(CliRenderStats {
                mode: "fast_copy",
                fps: video::pretty_fps(&copy_fps),
                detail: None,
            });
        }
    }

    let cancel = SmartCancel::new();
    let last_note = std::sync::Mutex::new(None);
    let smart = smart_render_video(
        &cancel,
        ffmpeg,
        ffprobe,
        spec,
        work_dir,
        &|m| {
            *last_note.lock().unwrap() = Some(m);
        },
        &mut |_, _| {},
    );
    match smart {
        Ok(Some(outcome)) => {
            return Ok(CliRenderStats {
                mode: "smart",
                fps: video::pretty_fps(&outcome.fps),
                detail: Some(outcome.summary),
            });
        }
        Ok(None) | Err(_) => {
            let _ = std::fs::remove_file(&spec.output);
        }
    }

    let ac = default_audio_codec();
    let run_full = |s: &RenderSpec, audio_codec: &str| -> Result<(), String> {
        let args = video::build_render_args_with_audio(s, audio_codec)?;
        run_ffmpeg_simple(ffmpeg, &args)
    };
    let res = run_full(spec, ac).or_else(|e| {
        if ac != "aac" {
            let _ = std::fs::remove_file(&spec.output);
            run_full(spec, "aac").map_err(|_| e)
        } else {
            Err(e)
        }
    });
    if let Err(e) = res {
        if spec.encoder != Encoder::X264 {
            let _ = std::fs::remove_file(&spec.output);
            spec.encoder = Encoder::X264;
            run_full(spec, "aac").map_err(|_| e)?;
        } else {
            return Err(e);
        }
    }
    let _ = std::fs::remove_dir_all(work_dir);
    Ok(CliRenderStats {
        mode: "reencode",
        fps: video::pretty_fps(&spec.fps),
        detail: last_note.into_inner().unwrap_or(None),
    })
}

/// 執行 `--promo trim|add`：沿用工具既有的聲音能量包絡對齊與 `1080p 29.97fps Main bf=0 bt709` 聰明直拷管線。
pub(crate) fn run_promo(args: PromoArgs) -> Result<(), String> {
    let target_out = if args.in_place {
        args.input.clone()
    } else {
        args.out
            .clone()
            .unwrap_or_else(|| default_promo_out_path(&args.input, args.action, args.secs))
    };
    let err_path = promo_error_path(&target_out);
    let _ = std::fs::remove_file(&err_path);
    let res = run_promo_inner(&args, &target_out);
    if let Err(ref e) = res {
        write_error_file(&err_path, e);
    }
    res
}

fn run_promo_inner(args: &PromoArgs, target_out: &Path) -> Result<(), String> {
    if !args.input.is_file() {
        return Err(format!("找不到輸入影片：{}", args.input.display()));
    }
    let parent = target_out.parent().unwrap_or(Path::new("."));
    if args.in_place {
        if let Some(lock) = read_active_lock(parent) {
            return Err(format!(
                "{WATCHER_ACTIVE_PREFIX}偵測到關鍵時刻工具正在監看此資料夾（PID {}），拒絕 --in-place 覆寫 {}",
                lock.pid,
                target_out.display()
            ));
        }
    }
    std::fs::create_dir_all(parent).map_err(|e| format!("無法建立輸出資料夾：{e}"))?;

    let ffmpeg = find_tool("ffmpeg");
    let ffprobe = find_tool("ffprobe");
    let cfg = load_rerender_cfg(parent);
    let app_settings = load_app_settings();
    let encoder = args
        .encoder
        .or_else(|| cfg.as_ref().and_then(|c| c.encoder))
        .unwrap_or_else(|| detect_encoder_sync(&ffmpeg));
    let transition = args
        .transition
        .or_else(|| cfg.as_ref().map(|c| c.transition))
        .or_else(|| app_settings.as_ref().map(|s| s.transition_secs))
        .unwrap_or(DEFAULT_TRANSITION_SECS);

    let input_str = args.input.display().to_string();
    let input_info = probe_sync(&ffprobe, &input_str)?;

    let resolve_promo_path = |secs: u32| -> Result<String, String> {
        if let Some(ref p) = args.promo {
            if !p.is_file() {
                return Err(format!("找不到 --promo 檔案：{}", p.display()));
            }
            return Ok(p.display().to_string());
        }
        pick_existing_path([
            cfg.as_ref().map(|c| {
                if secs == 20 {
                    c.promo_20.clone()
                } else {
                    c.promo_45.clone()
                }
            }),
            app_settings.as_ref().map(|s| {
                if secs == 20 {
                    s.promo_20_path.clone()
                } else {
                    s.promo_45_path.clone()
                }
            }),
            None,
        ])
        .ok_or_else(|| format!("找不到 {secs} 秒 promo 檔案，請用 --promo <路徑> 指定"))
    };

    let t0 = Instant::now();
    let tmp_out = parent.join(format!(
        ".kwt_promo_{}_{}.part.mp4",
        std::process::id(),
        target_out
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("out")
    ));
    let work_dir = parent.join(format!(".kwt_promo_work_{}", std::process::id()));

    let (mut spec, used_promo, used_secs, method, correlation, cut_at_sec) = match args.action {
        PromoAction::Trim => {
            let (cut_at, used_promo, method, corr) = if let Some(manual) = args.cut_at {
                if manual <= MIN_CLIP_SECS || manual >= input_info.duration - MIN_CLIP_SECS {
                    return Err(format!(
                        "--cut-at {manual:.3}s 超出影片有效範圍（0 ~ {:.3}s）",
                        input_info.duration
                    ));
                }
                (manual, None, "manual", None)
            } else {
                let p_path = resolve_promo_path(DEFAULT_TRIM_PROMO_SECS)?;
                let p_info = probe_sync(&ffprobe, &p_path)?;
                let hit = detect_promo_tail_sync(
                    &ffmpeg,
                    &input_str,
                    input_info.duration,
                    &p_path,
                    p_info.duration,
                )?;
                match hit {
                    Some(m) => {
                        let cut = (m.start - args.adjust)
                            .clamp(MIN_CLIP_SECS, input_info.duration - MIN_CLIP_SECS);
                        (cut, Some(p_path), "audio_envelope", Some(m.correlation))
                    }
                    None if args.fallback_duration => {
                        let cut = input_info.duration - p_info.duration - args.adjust;
                        if cut <= MIN_CLIP_SECS {
                            return Err(format!(
                                "影片長度 {:.2}s 太短，無法以 promo 長度 {:.2}s 推算切點",
                                input_info.duration, p_info.duration
                            ));
                        }
                        (cut, Some(p_path), "duration_fallback", None)
                    }
                    None => {
                        return Err(format!(
                            "未偵測到片尾 promo 聲音特徵（{}），為避免誤砍正片已中止；若確認有片尾 promo 可加 --fallback-duration 或 --cut-at <秒>",
                            args.input.display()
                        ));
                    }
                }
            };
            let spec = RenderSpec {
                clips: vec![Clip {
                    path: input_str.clone(),
                    duration: input_info.duration,
                    has_audio: input_info.has_audio,
                    start: None,
                    end: Some(cut_at),
                    join: Join::Cut,
                    signature: Some(input_info.copy_signature.clone()),
                    label: Some("正片".to_string()),
                    gain_db: 0.0,
                }],
                transition,
                width: W,
                height: H,
                fps: SMART_FPS_NTSC.into(),
                encoder,
                output: tmp_out.display().to_string(),
                force_standard: false,
            };
            (
                spec,
                used_promo,
                Some(DEFAULT_TRIM_PROMO_SECS),
                method,
                corr,
                Some(cut_at),
            )
        }
        PromoAction::Add => {
            let p_cfg = resolve_promo_path(args.secs)?;
            let resolved = resolve_promo_variant(
                &ffprobe,
                None,
                &p_cfg,
                Some(&input_info.copy_signature),
                SMART_FPS_NTSC,
            )?;
            let spec = RenderSpec {
                clips: vec![
                    Clip {
                        path: input_str.clone(),
                        duration: input_info.duration,
                        has_audio: input_info.has_audio,
                        start: None,
                        end: None,
                        join: Join::Cut,
                        signature: Some(input_info.copy_signature.clone()),
                        label: Some("正片".to_string()),
                        gain_db: 0.0,
                    },
                    Clip {
                        path: resolved.path.clone(),
                        duration: resolved.info.duration,
                        has_audio: resolved.info.has_audio,
                        start: None,
                        end: None,
                        join: if args.flash { Join::Flash } else { Join::Cut },
                        signature: Some(resolved.info.copy_signature),
                        label: Some(format!("Promo {} 秒", args.secs)),
                        gain_db: 0.0,
                    },
                ],
                transition,
                width: W,
                height: H,
                fps: SMART_FPS_NTSC.into(),
                encoder,
                output: tmp_out.display().to_string(),
                force_standard: false,
            };
            (
                spec,
                Some(resolved.path),
                Some(args.secs),
                if args.flash {
                    "flash_append"
                } else {
                    "cut_append"
                },
                None,
                None,
            )
        }
    };

    let stats = render_spec_cli(&ffmpeg, &ffprobe, &mut spec, &work_dir).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp_out);
        let _ = std::fs::remove_dir_all(&work_dir);
    })?;
    if std::fs::rename(&tmp_out, target_out).is_err() {
        let _ = std::fs::remove_file(target_out);
        std::fs::rename(&tmp_out, target_out).map_err(|e| {
            let _ = std::fs::remove_file(&tmp_out);
            format!("輸出完成但搬移至 {} 失敗：{e}", target_out.display())
        })?;
    }
    let out_str = target_out.display().to_string();
    let out_info = probe_sync(&ffprobe, &out_str)?;
    let elapsed_sec = t0.elapsed().as_secs_f64();

    let result = PromoResult {
        action: match args.action {
            PromoAction::Trim => "trim",
            PromoAction::Add => "add",
        },
        input: input_str,
        output: out_str,
        promo: used_promo,
        promo_secs: used_secs,
        method,
        correlation,
        cut_at_sec,
        input_duration_sec: input_info.duration,
        output_duration_sec: out_info.duration,
        mode: stats.mode,
        elapsed_sec,
        fps: stats.fps,
        copy_signature: out_info.copy_signature,
        detail: stats.detail,
    };

    let stem = target_out
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("output");
    let sidecar = parent.join(format!("{stem}.promo_result.json"));
    write_json_file(&sidecar, &result)?;
    let autocut = parent.join(".autocut");
    if autocut.is_dir() {
        let _ = write_json_file(&autocut.join("promo_result.json"), &result);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn parse_write_chapters_flags() {
        assert!(parse_write_chapters_args(&s(&["app"])).is_none());
        let args = parse_write_chapters_args(&s(&[
            "app",
            "--write-chapters",
            "D:\\out",
            "--titles",
            "D:\\titles.txt",
            "--no-promo",
            "--dry-run",
            "--force",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(args.output_dir, Some(PathBuf::from("D:\\out")));
        assert_eq!(args.titles, Some(PathBuf::from("D:\\titles.txt")));
        assert!(args.no_promo);
        assert!(args.dry_run);
        assert!(args.force);

        assert!(
            parse_write_chapters_args(&s(&["app", "--write-chapters", "--titles"]))
                .unwrap()
                .is_err()
        );
    }

    #[test]
    fn parse_promo_trim_and_add_flags() {
        assert!(parse_promo_args(&s(&["app"])).is_none());
        let trim = parse_promo_args(&s(&[
            "app",
            "--promo",
            "trim",
            "seg1.mp4",
            "--out",
            "seg1_clean.mp4",
            "--adjust",
            "0.2",
            "--fallback-duration",
            "--encoder",
            "x264",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(trim.action, PromoAction::Trim);
        assert_eq!(trim.input, PathBuf::from("seg1.mp4"));
        assert_eq!(trim.out, Some(PathBuf::from("seg1_clean.mp4")));
        assert!((trim.adjust - 0.2).abs() < 1e-6);
        assert!(trim.fallback_duration);
        assert_eq!(trim.encoder, Some(Encoder::X264));

        let add = parse_promo_args(&s(&[
            "app",
            "--promo",
            "add",
            "seg6.mp4",
            "--secs",
            "20",
            "--promo",
            "p20.mp4",
            "--flash",
            "--transition",
            "0.4",
            "--in-place",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(add.action, PromoAction::Add);
        assert_eq!(add.secs, 20);
        assert_eq!(add.promo, Some(PathBuf::from("p20.mp4")));
        assert!(add.flash);
        assert_eq!(add.transition, Some(0.4));
        assert!(add.in_place);

        assert!(
            parse_promo_args(&s(&["app", "--promo", "add", "seg6.mp4", "--secs", "30"]))
                .unwrap()
                .is_err()
        );
        assert!(parse_promo_args(&s(&["app", "--promo", "bad", "seg6.mp4"]))
            .unwrap()
            .is_err());
    }
}
