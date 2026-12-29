//! 影片處理：讀影片資訊、縮圖、YouTube 下載、硬體編碼偵測、串接輸出與閃白偵測。
//! 參數組裝和輸出解析都在 core（`keyword_title_core::video`），這裡負責執行程式和回報進度。

mod tools;

pub use tools::*;
pub(crate) use tools::{ai_tools_dir, find_tool, require_tool};

use base64::Engine;
use keyword_title_core::video::{self, Encoder, ProbeInfo, PromoCandidate, RenderSpec, YtdlpLine};
use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::UNIX_EPOCH;
use tauri::{AppHandle, Emitter, Manager, State};
use tools::{DENO, FFMPEG, FFPROBE, YTDLP};

/// 失敗時只保留 stderr 最後幾行，避免無限累積記憶體並聚焦最後原因
const STDERR_TAIL_LINES: usize = 12;
/// 時間軸縮圖同時執行的 ffmpeg 批次上限：4 路併發兼顧載入速度與避免拖垮 CPU／硬碟
const THUMB_MAX_CONCURRENT_JOBS: usize = 4;
/// 本機磁碟縮圖快取檔案上限：每檔約 20～40KB，保留 200 檔約 5～8MB，超過自動清最舊
const THUMB_DISK_CACHE_MAX_FILES: usize = 200;
/// 批次抽圖失敗退回逐張模式時的同時執行數
const THUMB_FALLBACK_CHUNK_SIZE: usize = 4;

type ProbeCache = Mutex<HashMap<String, (u64, u64, ProbeInfo)>>;
type PromoEnvCache = Mutex<HashMap<String, (u64, u64, Vec<f64>)>>;

/// 限制同時執行的縮圖批次數（無外部套件的輕量信號量）。
struct ThumbGate {
    active: Mutex<usize>,
    cv: Condvar,
    limit: usize,
}

impl Default for ThumbGate {
    fn default() -> Self {
        Self {
            active: Mutex::new(0),
            cv: Condvar::new(),
            limit: THUMB_MAX_CONCURRENT_JOBS,
        }
    }
}

struct ThumbPermit(Arc<ThumbGate>);

impl Drop for ThumbPermit {
    fn drop(&mut self) {
        let mut active = self.0.active.lock().unwrap();
        *active = active.saturating_sub(1);
        self.0.cv.notify_one();
    }
}

impl ThumbGate {
    fn acquire(self: &Arc<Self>) -> ThumbPermit {
        let mut active = self.active.lock().unwrap();
        while *active >= self.limit {
            active = self.cv.wait(active).unwrap();
        }
        *active += 1;
        ThumbPermit(self.clone())
    }
}

#[derive(Default)]
pub struct VideoState {
    render: Arc<Mutex<Option<Child>>>,
    smart: Arc<Mutex<Option<Arc<crate::autocut::SmartCancel>>>>,
    running: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
    encoder: Mutex<Option<EncoderReport>>,
    probe_cache: Arc<ProbeCache>,
    promo_env_cache: Arc<PromoEnvCache>,
    thumb_gate: Arc<ThumbGate>,
}

/// 開子程序。Windows 上要加 CREATE_NO_WINDOW，否則每次呼叫 ffmpeg 都會閃一個黑色命令列視窗。
pub(crate) fn command(program: &Path) -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut cmd = Command::new(program);
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd
    }
    #[cfg(not(windows))]
    {
        Command::new(program)
    }
}

// --- 影片資訊與縮圖 ---

pub(crate) fn probe_sync(ffprobe: &Path, path: &str) -> Result<ProbeInfo, String> {
    let out = command(ffprobe)
        .args(video::probe_args(path))
        .stdin(Stdio::null())
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!(
            "讀不到 {path}：{}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    video::parse_probe_json(&String::from_utf8_lossy(&out.stdout))
}

#[tauri::command]
pub async fn probe_video(app: AppHandle, path: String) -> Result<ProbeInfo, String> {
    let ffprobe = require_tool(&app, FFPROBE)?;
    tauri::async_runtime::spawn_blocking(move || probe_sync(&ffprobe, &path))
        .await
        .map_err(|e| e.to_string())?
}

/// 依輸入素材規格從同資料夾自動挑出最適合的 promo 版本。
#[derive(Clone, Serialize)]
pub struct ResolvedPromo {
    pub path: String,
    pub info: ProbeInfo,
    /// 與設定頁指定的路徑不同（由系統依輸入檔案自動切換）
    pub switched: bool,
}

fn file_stamp(path: &Path) -> Option<(u64, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    Some((mtime, meta.len()))
}

fn probe_cached(
    cache: Option<&ProbeCache>,
    ffprobe: &Path,
    path: &str,
) -> Result<ProbeInfo, String> {
    let stamp = file_stamp(Path::new(path));
    if let (Some(c), Some((mtime, len))) = (cache, stamp) {
        if let Some((cm, cl, info)) = c.lock().unwrap().get(path) {
            if *cm == mtime && *cl == len {
                return Ok(info.clone());
            }
        }
    }
    let info = probe_sync(ffprobe, path)?;
    if let (Some(c), Some((mtime, len))) = (cache, stamp) {
        c.lock()
            .unwrap()
            .insert(path.to_string(), (mtime, len, info.clone()));
    }
    Ok(info)
}

/// 掃描 `configured_path` 同資料夾內的同系列 promo（檔名只差 FPS 標記），依輸入素材規格挑出輸出最佳化的檔案。
pub(crate) fn resolve_promo_variant(
    ffprobe: &Path,
    cache: Option<&ProbeCache>,
    configured_path: &str,
    target_sig: Option<&str>,
    target_fps: &str,
) -> Result<ResolvedPromo, String> {
    let base_info = probe_cached(cache, ffprobe, configured_path)?;
    if target_sig.is_none() && target_fps.is_empty() {
        return Ok(ResolvedPromo {
            path: configured_path.to_string(),
            info: base_info,
            switched: false,
        });
    }
    let cfg = Path::new(configured_path);
    let Some(cfg_name) = cfg.file_name().and_then(|n| n.to_str()) else {
        return Ok(ResolvedPromo {
            path: configured_path.to_string(),
            info: base_info,
            switched: false,
        });
    };
    let mut probed: Vec<(String, ProbeInfo)> = vec![(configured_path.to_string(), base_info)];
    if let Some(dir) = cfg.parent() {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if !p.is_file() {
                    continue;
                }
                let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if !video::is_promo_sibling(cfg_name, name) {
                    continue;
                }
                let p_str = p.display().to_string();
                if p_str.eq_ignore_ascii_case(configured_path) {
                    continue;
                }
                if let Ok(info) = probe_cached(cache, ffprobe, &p_str) {
                    probed.push((p_str, info));
                }
            }
        }
    }
    let candidates: Vec<PromoCandidate> = probed
        .iter()
        .map(|(p, info)| PromoCandidate {
            path: p.clone(),
            signature: info.copy_signature.clone(),
        })
        .collect();
    let best_path = video::pick_best_promo(configured_path, &candidates, target_sig, target_fps)
        .map(|c| c.path.as_str())
        .unwrap_or(configured_path);
    let (path, info) = probed
        .into_iter()
        .find(|(p, _)| p == best_path)
        .unwrap_or_else(|| unreachable!("best_path always comes from probed"));
    let switched = !path.eq_ignore_ascii_case(configured_path);
    Ok(ResolvedPromo {
        path,
        info,
        switched,
    })
}

#[tauri::command]
pub async fn resolve_promo(
    app: AppHandle,
    state: State<'_, VideoState>,
    path: String,
    target_signature: Option<String>,
    target_fps: String,
) -> Result<ResolvedPromo, String> {
    let ffprobe = require_tool(&app, FFPROBE)?;
    let cache = state.probe_cache.clone();
    tauri::async_runtime::spawn_blocking(move || {
        resolve_promo_variant(
            &ffprobe,
            Some(&cache),
            &path,
            target_signature.as_deref(),
            &target_fps,
        )
    })
    .await
    .map_err(|e| e.to_string())?
}

static THUMB_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub(super) fn load_cached_thumbs(cache_path: &Path, expected_count: usize) -> Option<Vec<String>> {
    let bytes = std::fs::read(cache_path).ok()?;
    let frames = video::split_jpeg_stream(&bytes);
    if frames.len() != expected_count {
        return None;
    }
    Some(frames.into_iter().map(jpeg_data_url).collect())
}

pub(super) fn save_cached_thumbs(cache_dir: &Path, cache_path: &Path, mjpeg_bytes: &[u8]) {
    if mjpeg_bytes.is_empty() || std::fs::create_dir_all(cache_dir).is_err() {
        return;
    }
    let seq = THUMB_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = cache_path.with_extension(format!("tmp_{}_{seq}", std::process::id()));
    if std::fs::write(&tmp, mjpeg_bytes).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return;
    }
    if std::fs::rename(&tmp, cache_path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    prune_thumb_cache(cache_dir, THUMB_DISK_CACHE_MAX_FILES);
}

pub(super) fn prune_thumb_cache(cache_dir: &Path, max_files: usize) {
    let Ok(entries) = std::fs::read_dir(cache_dir) else {
        return;
    };
    let mut files: Vec<(u64, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) != Some("mjpeg") {
                return None;
            }
            let mtime = e
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            Some((mtime, p))
        })
        .collect();
    if files.len() <= max_files {
        return;
    }
    files.sort_by_key(|(mtime, _)| *mtime);
    for (_, path) in files.iter().take(files.len() - max_files) {
        let _ = std::fs::remove_file(path);
    }
}

fn extract_thumbnails_fallback(
    ffmpeg: &Path,
    path: &str,
    times: &[f64],
    height: u32,
) -> (Vec<String>, Option<Vec<u8>>) {
    let mut urls = vec![String::new(); times.len()];
    let mut raw_frames: Vec<Option<Vec<u8>>> = vec![None; times.len()];
    for (chunk_index, chunk) in times.chunks(THUMB_FALLBACK_CHUNK_SIZE).enumerate() {
        let handles: Vec<_> = chunk
            .iter()
            .map(|&t| {
                let (ffmpeg, path) = (ffmpeg.to_path_buf(), path.to_string());
                std::thread::spawn(move || {
                    command(&ffmpeg)
                        .args(video::timeline_thumbnail_single_args(&path, t, height))
                        .stdin(Stdio::null())
                        .stderr(Stdio::null())
                        .output()
                        .ok()
                        .filter(|o| o.status.success() && !o.stdout.is_empty())
                        .map(|o| o.stdout)
                })
            })
            .collect();
        for (i, h) in handles.into_iter().enumerate() {
            if let Some(bytes) = h.join().ok().flatten() {
                let idx = chunk_index * THUMB_FALLBACK_CHUNK_SIZE + i;
                urls[idx] = jpeg_data_url(&bytes);
                raw_frames[idx] = Some(bytes);
            }
        }
    }
    let all_ok = raw_frames.iter().all(Option::is_some);
    let combined = all_ok.then(|| {
        let total_len: usize = raw_frames.iter().flatten().map(Vec::len).sum();
        let mut buf = Vec::with_capacity(total_len);
        for bytes in raw_frames.into_iter().flatten() {
            buf.extend_from_slice(&bytes);
        }
        buf
    });
    (urls, combined)
}

fn extract_thumbnails_sync(
    ffmpeg: &Path,
    path: &str,
    times: &[f64],
    height: u32,
) -> (Vec<String>, Option<Vec<u8>>) {
    let mut results = Vec::with_capacity(times.len());
    let mut combined_raw = Vec::new();
    let mut all_ok = true;

    for chunk in times.chunks(video::TIMELINE_THUMB_BATCH_SIZE) {
        let batch_out = command(ffmpeg)
            .args(video::timeline_thumbnail_batch_args(path, chunk, height))
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok();
        let batch_ok = batch_out.as_ref().and_then(|o| {
            if !o.status.success() || o.stdout.is_empty() {
                return None;
            }
            let frames = video::split_jpeg_stream(&o.stdout);
            (frames.len() == chunk.len()).then_some(frames)
        });
        if let Some(frames) = batch_ok {
            for frame in frames {
                results.push(jpeg_data_url(frame));
                if all_ok {
                    combined_raw.extend_from_slice(frame);
                }
            }
        } else {
            let (fallback_urls, fallback_raw) =
                extract_thumbnails_fallback(ffmpeg, path, chunk, height);
            results.extend(fallback_urls);
            if let Some(raw) = fallback_raw {
                if all_ok {
                    combined_raw.extend_from_slice(&raw);
                }
            } else {
                all_ok = false;
            }
        }
    }

    (results, all_ok.then_some(combined_raw))
}

/// 回傳 data URL（`data:image/jpeg;base64,...`），失敗的那張回傳空字串。
/// `start` / `duration` 為要取樣的範圍；會優先命中本機磁碟快取，未命中時單一 ffmpeg 批次抽取。
#[tauri::command]
pub async fn video_thumbnails(
    app: AppHandle,
    state: State<'_, VideoState>,
    path: String,
    start: f64,
    duration: f64,
    count: usize,
) -> Result<Vec<String>, String> {
    let ffmpeg = require_tool(&app, FFMPEG)?;
    let clamped_count = count.min(video::TIMELINE_THUMB_MAX_COUNT);
    let times: Vec<f64> = video::thumbnail_times(duration, clamped_count)
        .into_iter()
        .map(|t| t + start)
        .collect();
    if times.is_empty() {
        return Ok(Vec::new());
    }
    let cache_dir = app.path().app_cache_dir().ok().map(|d| d.join("thumbs"));
    let gate = state.thumb_gate.clone();

    tauri::async_runtime::spawn_blocking(move || {
        let height = video::TIMELINE_THUMB_HEIGHT;
        let cache_target = cache_dir.as_ref().and_then(|dir| {
            let (mtime, len) = file_stamp(Path::new(&path))?;
            let key =
                video::thumbnail_cache_key(&path, mtime, len, start, duration, times.len(), height);
            Some((dir.clone(), dir.join(key)))
        });

        if let Some((_, cache_path)) = &cache_target {
            if let Some(hit) = load_cached_thumbs(cache_path, times.len()) {
                return Ok(hit);
            }
        }

        let _permit = gate.acquire();
        // 拿到執行權後再檢查一次快取，避免併發同檔請求重複跑 ffmpeg
        if let Some((_, cache_path)) = &cache_target {
            if let Some(hit) = load_cached_thumbs(cache_path, times.len()) {
                return Ok(hit);
            }
        }

        let (urls, raw_mjpeg) = extract_thumbnails_sync(&ffmpeg, &path, &times, height);
        if let (Some((dir, cache_path)), Some(raw)) = (&cache_target, raw_mjpeg.as_deref()) {
            save_cached_thumbs(dir, cache_path, raw);
        }
        Ok(urls)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 切點膠捲條音訊波形的柱狀數量：寬約 360～420px 的軌道畫 180 根約每根 2px，清晰又不佔傳輸量
const CUT_STRIP_WAVEFORM_BARS: usize = 180;
/// 切點膠捲條預設縮圖高度（像素）：270p（480×270）在加大後的右欄雙格預覽清晰且單張約 10KB
const CUT_STRIP_DEFAULT_HEIGHT: u32 = 270;

/// 切點附近膠捲條＋音訊波形：前端快取在記憶體，拖拉切點時 0ms 即時換圖。
#[derive(Serialize)]
pub struct CutStrip {
    /// 實際抽出的第一格時間（秒）
    pub start: f64,
    /// 視窗總長（秒）
    pub duration: f64,
    /// 相鄰兩格時間間隔（秒）
    pub step: f64,
    /// 連續影格 JPEG data URL（`data:image/jpeg;base64,...`）
    pub frames: Vec<String>,
    /// 音訊波形峰值（0.0～1.0），涵蓋 `[start, start + duration]`
    pub peaks: Vec<f32>,
    /// 下一段開頭第一格 JPEG data URL（有傳 `next_path` 時才抽）
    pub next_frame: Option<String>,
}

fn jpeg_data_url(bytes: &[u8]) -> String {
    format!(
        "data:image/jpeg;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    )
}

/// 一次抽完切點前後 ±`radius` 秒的連續縮圖＋音訊波形（＋下一段第一格）。
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn video_cut_strip(
    app: AppHandle,
    path: String,
    center: f64,
    radius: f64,
    duration: f64,
    fps: f64,
    has_audio: bool,
    next_path: Option<String>,
    next_at: Option<f64>,
) -> Result<CutStrip, String> {
    let ffmpeg = require_tool(&app, FFMPEG)?;
    let (start, window) = video::cut_strip_window(center, radius, duration);
    if window <= 0.0 {
        return Ok(CutStrip {
            start: 0.0,
            duration: 0.0,
            step: 1.0 / 29.97,
            frames: Vec::new(),
            peaks: Vec::new(),
            next_frame: None,
        });
    }
    let clamped_fps = if fps.is_finite() && fps > 0.0 {
        fps.clamp(1.0, 30.0)
    } else {
        30000.0 / 1001.0
    };
    let height = CUT_STRIP_DEFAULT_HEIGHT;

    tauri::async_runtime::spawn_blocking(move || {
        // 影像膠捲、音訊波形、下一段首格平行執行，總耗時只看單次影像解碼（約 0.2～0.4 秒）
        let ffmpeg_a = ffmpeg.clone();
        let path_a = path.clone();
        let audio_job = has_audio.then(|| {
            std::thread::spawn(move || {
                command(&ffmpeg_a)
                    .args(video::cut_strip_audio_args(&path_a, start, window))
                    .stdin(Stdio::null())
                    .stderr(Stdio::null())
                    .output()
                    .ok()
                    .filter(|o| o.status.success() && !o.stdout.is_empty())
                    .map(|o| video::audio_waveform_peaks(&o.stdout, CUT_STRIP_WAVEFORM_BARS))
                    .unwrap_or_default()
            })
        });

        let ffmpeg_n = ffmpeg.clone();
        let next_job = next_path.map(|np| {
            let at = next_at.unwrap_or(0.0).max(0.0);
            std::thread::spawn(move || {
                command(&ffmpeg_n)
                    .args(video::thumbnail_args(&np, at, height))
                    .stdin(Stdio::null())
                    .stderr(Stdio::null())
                    .output()
                    .ok()
                    .filter(|o| o.status.success() && !o.stdout.is_empty())
                    .map(|o| jpeg_data_url(&o.stdout))
            })
        });

        let video_out = command(&ffmpeg)
            .args(video::cut_strip_video_args(
                &path,
                start,
                window,
                clamped_fps,
                height,
            ))
            .stdin(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .map_err(|e| format!("無法執行 ffmpeg：{e}"))?;

        let peaks = audio_job.and_then(|h| h.join().ok()).unwrap_or_default();
        let next_frame = next_job.and_then(|h| h.join().ok()).flatten();

        if !video_out.status.success() && video_out.stdout.is_empty() {
            let err = String::from_utf8_lossy(&video_out.stderr);
            return Err(format!("讀取切點影格失敗：{}", key_error_lines(&err)));
        }
        let frames: Vec<String> = video::split_jpeg_stream(&video_out.stdout)
            .into_iter()
            .map(jpeg_data_url)
            .collect();

        Ok(CutStrip {
            start,
            duration: window,
            step: 1.0 / clamped_fps,
            frames,
            peaks,
            next_frame,
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

// --- 硬體編碼偵測 ---

#[derive(Clone, Serialize)]
pub struct EncoderAttempt {
    encoder: Encoder,
    label: &'static str,
    ok: bool,
    /// 失敗時 ffmpeg 的錯誤訊息（例如「驅動版本太舊」），設定頁顯示用
    error: String,
}

#[derive(Clone, Serialize)]
pub struct EncoderReport {
    chosen: Encoder,
    attempts: Vec<EncoderAttempt>,
}

pub(crate) fn detect_encoder_sync(ffmpeg: &Path) -> Encoder {
    for enc in Encoder::HARDWARE {
        if let Ok(o) = command(ffmpeg)
            .args(enc.probe_args())
            .stdout(Stdio::null())
            .output()
        {
            if o.status.success() {
                return enc;
            }
        }
    }
    Encoder::X264
}

/// 依序試 NVIDIA → Intel → AMD → Windows Media Foundation，都不行就用 CPU。
/// 每一個的成敗和錯誤訊息都回傳，偵測失敗時才看得出原因。結果記住，`force` 才重測。
#[tauri::command]
pub async fn detect_encoder(
    app: AppHandle,
    state: State<'_, VideoState>,
    force: Option<bool>,
) -> Result<EncoderReport, String> {
    if !force.unwrap_or(false) {
        if let Some(r) = state.encoder.lock().unwrap().clone() {
            return Ok(r);
        }
    }
    let ffmpeg = require_tool(&app, FFMPEG)?;
    let report = tauri::async_runtime::spawn_blocking(move || {
        let mut attempts = Vec::new();
        let mut chosen = None;
        for enc in Encoder::HARDWARE {
            let (ok, error) = match command(&ffmpeg)
                .args(enc.probe_args())
                .stdout(Stdio::null())
                .output()
            {
                Ok(o) if o.status.success() => (true, String::new()),
                Ok(o) => (
                    false,
                    explain_encoder_error(&key_error_lines(&String::from_utf8_lossy(&o.stderr))),
                ),
                Err(e) => (false, e.to_string()),
            };
            attempts.push(EncoderAttempt {
                encoder: enc,
                label: enc.label(),
                ok,
                error,
            });
            if ok {
                chosen = Some(enc);
                break;
            }
        }
        EncoderReport {
            chosen: chosen.unwrap_or(Encoder::X264),
            attempts,
        }
    })
    .await
    .map_err(|e| e.to_string())?;
    *state.encoder.lock().unwrap() = Some(report.clone());
    Ok(report)
}

/// 把 ffmpeg 常見的硬體編碼錯誤翻成白話，原始訊息放後面方便回報。
pub(super) fn explain_encoder_error(raw: &str) -> String {
    let lower = raw.to_lowercase();
    let hint = if lower.contains("driver does not support")
        || lower.contains("minimum required nvidia driver")
    {
        "NVIDIA 驅動版本太舊，請更新顯示卡驅動"
    } else if lower.contains("no capable devices")
        || lower.contains("cuda_error_no_device")
        || lower.contains("cannot load nvcuda")
        || lower.contains("cannot load nvencodeapi")
    {
        "這台電腦沒有可用的 NVIDIA 顯示卡"
    } else if lower.contains("amfrt64") || lower.contains("amf") && lower.contains("failed to") {
        "這台電腦沒有可用的 AMD 顯示卡"
    } else if lower.contains("mfx") || lower.contains("qsv") || lower.contains("libvpl") {
        "Intel 內顯不支援，或沒有安裝 Intel 顯示驅動"
    } else if lower.contains("encoder not found") || lower.contains("unrecognized option") {
        "這個系統或 ffmpeg 不支援此編碼器"
    } else if lower.contains("no hardware mft")
        || lower.contains("could not find") && lower.contains("mft")
    {
        "Windows 找不到可用的硬體編碼器"
    } else {
        ""
    };
    if hint.is_empty() {
        raw.to_string()
    } else {
        format!("{hint}（{raw}）")
    }
}

/// ffmpeg 失敗時最後幾行通常是「Task finished / Terminating / Nothing was written」這類收尾訊息，
/// 真正的原因（例如「minimum required Nvidia driver is 610」）在前面。去掉收尾訊息，留前兩句。
pub(super) fn key_error_lines(text: &str) -> String {
    const NOISE: [&str; 6] = [
        "task finished with error code",
        "terminating thread with return code",
        "nothing was written into output file",
        "conversion failed",
        "could not open encoder before eof",
        "error sending frames to consumers",
    ];
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .filter(|l| {
            let lower = l.to_lowercase();
            !NOISE.iter().any(|n| lower.contains(n))
        })
        .collect();
    if lines.is_empty() {
        return last_lines(text, 2);
    }
    // 去掉「[h264_nvenc @ 0000…] 」這種前綴，訊息比較好讀
    lines
        .iter()
        .take(2)
        .map(|l| match (l.starts_with('['), l.find("] ")) {
            (true, Some(i)) => &l[i + 2..],
            _ => l,
        })
        .collect::<Vec<_>>()
        .join(" / ")
}

fn last_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    lines[lines.len().saturating_sub(n)..].join(" / ")
}

// --- YouTube 下載 ---

#[derive(Clone, Serialize)]
struct YtProgress {
    percent: f64,
}

#[tauri::command]
pub async fn download_youtube(app: AppHandle, url: String) -> Result<String, String> {
    let url = url.trim().to_string();
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err("請貼上完整的 YouTube 網址".to_string());
    }
    let ytdlp = require_tool(&app, YTDLP)?;
    let ffmpeg = require_tool(&app, FFMPEG)?;
    let deno_path = find_tool(&app, DENO).map(|p| p.display().to_string());
    let dir = app
        .path()
        .app_cache_dir()
        .map_err(|e| e.to_string())?
        .join("youtube");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;

    tauri::async_runtime::spawn_blocking(move || {
        // 檔名加 -h264：舊版抓下來的是 VP9（同名 .mp4），換檔名才不會被 yt-dlp 當成已下載而沿用
        let template = dir.join("%(id)s-h264.%(ext)s").display().to_string();
        let ffmpeg_dir = ffmpeg
            .parent()
            .unwrap_or(Path::new("."))
            .display()
            .to_string();
        let mut child = command(&ytdlp)
            .args(video::ytdlp_args_with_deno(
                &url,
                &template,
                &ffmpeg_dir,
                deno_path.as_deref(),
            ))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("無法執行 yt-dlp：{e}"))?;
        let stderr_tail = collect_tail(child.stderr.take().unwrap());

        let (mut file_path, mut id) = (None, None);
        for line in BufReader::new(child.stdout.take().unwrap())
            .lines()
            .map_while(Result::ok)
        {
            match video::parse_ytdlp_line(&line) {
                Some(YtdlpLine::Progress(percent)) => {
                    let _ = app.emit("yt-progress", YtProgress { percent });
                }
                Some(YtdlpLine::Id(i)) => id = Some(i),
                Some(YtdlpLine::FilePath(p)) => file_path = Some(p),
                None => {}
            }
        }
        let status = child.wait().map_err(|e| e.to_string())?;
        let stderr = stderr_tail.join().unwrap_or_default();
        if !status.success() {
            if video::ytdlp_needs_deno(&stderr) {
                let _ = app.emit("ytdlp-deno-missing", ());
            } else if video::ytdlp_needs_update(&stderr) {
                let _ = app.emit("ytdlp-outdated", ());
            }
            return Err(video::explain_ytdlp_error(&stderr));
        }
        if video::ytdlp_is_outdated_warning(&stderr) {
            let _ = app.emit("ytdlp-outdated", ());
        }
        file_path
            .map(PathBuf::from)
            .or_else(|| id.map(|i| dir.join(format!("{i}-h264.mp4"))))
            .filter(|p| p.is_file())
            .map(|p| p.display().to_string())
            .ok_or_else(|| "下載完成但找不到影片檔".to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

// --- 串接輸出 ---

#[derive(Clone, Serialize)]
struct RenderProgress {
    seconds: f64,
    total: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    stage: Option<String>,
}

#[derive(Serialize)]
pub struct RenderResult {
    output: String,
    /// 走了快速模式（畫面直接複製、沒有重新編碼）
    fast: bool,
    /// 走了聰明直拷（僅重編閃白與裁切附近，其餘畫面直接複製）
    smart: bool,
    /// 實際輸出的幀率顯示文字（例如 `"29.97"` 或 `"30"`）
    fps: String,
    /// 直拷／預轉段數或退回重編的原因摘要
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
}

struct RunningGuard(Arc<AtomicBool>);
impl Drop for RunningGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

#[tauri::command]
pub async fn render_video(
    app: AppHandle,
    state: State<'_, VideoState>,
    mut spec: RenderSpec,
) -> Result<RenderResult, String> {
    if spec.width == 0 {
        spec.width = 1920;
    }
    if spec.height == 0 {
        spec.height = 1080;
    }
    let ffmpeg = require_tool(&app, FFMPEG)?;
    let ffprobe = find_tool(&app, FFPROBE);
    let can_fast_sig = video::can_copy_video(&spec);
    if !can_fast_sig {
        spec.fps = video::resolve_output_fps(&spec);
    }
    let total = video::output_duration(&spec);
    let output = spec.output.clone();
    if let Some(dir) = Path::new(&output).parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("無法建立輸出資料夾：{e}"))?;
    }
    let cache_dir = app.path().app_cache_dir().map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&cache_dir).map_err(|e| e.to_string())?;

    if state
        .running
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err("已經有一支影片在輸出中".to_string());
    }
    let running = state.running.clone();
    let slot = state.render.clone();
    let smart_slot = state.smart.clone();
    let cancelled = state.cancelled.clone();
    cancelled.store(false, Ordering::SeqCst);

    tauri::async_runtime::spawn_blocking(move || {
        let _guard = RunningGuard(running);

        let fast_plan = if can_fast_sig {
            match ffprobe.as_deref() {
                Some(fp) => crate::autocut::fast_copy_plan(fp, &spec),
                None => None,
            }
        } else {
            None
        };
        let fast = can_fast_sig && (ffprobe.is_none() || fast_plan.is_some());
        if !fast && can_fast_sig {
            spec.fps = video::resolve_output_fps(&spec);
        }

        // 有閃白、結尾裁切或快速模式檔頭不完全一致時優先走聰明直拷（只重編接點附近，其餘畫面直接複製；不適用或失敗則退回整支重編）
        let mut fallback_detail: Option<String> = None;
        if !fast {
            if let Some(ffprobe) = ffprobe.as_deref() {
                let handle = Arc::new(crate::autocut::SmartCancel::new());
                *smart_slot.lock().unwrap() = Some(handle.clone());
                let work =
                    Path::new(&output).with_extension(format!("smart_{}", std::process::id()));
                let last_note: Mutex<Option<String>> = Mutex::new(None);
                let smart_res = crate::autocut::smart_render_video(
                    &handle,
                    &ffmpeg,
                    ffprobe,
                    &spec,
                    &work,
                    &|msg| {
                        *last_note.lock().unwrap() = Some(msg);
                    },
                    &mut |p, stage| {
                        let _ = app.emit(
                            "render-progress",
                            RenderProgress {
                                seconds: (p * total).clamp(0.0, total),
                                total,
                                stage: stage.map(str::to_string),
                            },
                        );
                    },
                );
                *smart_slot.lock().unwrap() = None;
                if cancelled.load(Ordering::SeqCst) || handle.is_cancelled() {
                    let _ = std::fs::remove_file(&output);
                    return Err("已取消".to_string());
                }
                match smart_res {
                    Ok(Some(outcome)) => {
                        return Ok(RenderResult {
                            output,
                            fast: false,
                            smart: true,
                            fps: video::pretty_fps(&outcome.fps),
                            detail: Some(outcome.summary),
                        });
                    }
                    Ok(None) => {
                        fallback_detail = last_note.into_inner().unwrap_or(None);
                    }
                    Err(e) => {
                        let tail = e.lines().last().unwrap_or(&e).trim().to_string();
                        if !tail.is_empty() {
                            fallback_detail = Some(format!("聰明直拷失敗，已改走重編：{tail}"));
                        }
                    }
                }
                let _ = std::fs::remove_file(&output);
            }
        }

        let run_once = |args: &[String]| -> Result<(), String> {
            let mut child = command(&ffmpeg)
                .args(args)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| format!("無法執行 ffmpeg：{e}"))?;
            let stdout = child.stdout.take().unwrap();
            let stderr_tail = collect_tail(child.stderr.take().unwrap());
            *slot.lock().unwrap() = Some(child);

            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Some(seconds) = video::parse_progress_line(&line) {
                    let _ = app.emit(
                        "render-progress",
                        RenderProgress {
                            seconds,
                            total,
                            stage: None,
                        },
                    );
                }
            }

            let status = slot.lock().unwrap().take().map(|mut c| c.wait());
            if cancelled.load(Ordering::SeqCst) {
                let _ = std::fs::remove_file(&output);
                return Err("已取消".to_string());
            }
            match status {
                Some(Ok(s)) if s.success() => Ok(()),
                Some(Ok(_)) => {
                    let _ = std::fs::remove_file(&output);
                    Err(format!(
                        "輸出失敗：{}",
                        stderr_tail.join().unwrap_or_default()
                    ))
                }
                Some(Err(e)) => Err(e.to_string()),
                None => Err("輸出程序遺失".to_string()),
            }
        };

        if fast {
            let list = cache_dir.join("concat.txt");
            let (list_body, fast_fps) = if let Some((entries, copy_fps)) = fast_plan {
                (
                    keyword_title_core::smart_render::concat_list(&entries, &copy_fps),
                    video::pretty_fps(&copy_fps),
                )
            } else {
                let fps = spec
                    .clips
                    .first()
                    .and_then(|c| c.signature.as_deref())
                    .and_then(|sig| sig.split('|').nth(4))
                    .map(video::pretty_fps)
                    .unwrap_or_else(|| video::pretty_fps(&spec.fps));
                (video::concat_list(&spec), fps)
            };
            std::fs::write(&list, list_body).map_err(|e| e.to_string())?;
            let args = video::build_copy_args(&spec, &list.display().to_string());
            run_once(&args)?;
            return Ok(RenderResult {
                output,
                fast: true,
                smart: false,
                fps: fast_fps,
                detail: None,
            });
        }

        let audio_codec = crate::autocut::default_audio_codec();
        let args = video::build_render_args_with_audio(&spec, audio_codec)?;
        if let Err(e) = run_once(&args) {
            if audio_codec == "aac" || cancelled.load(Ordering::SeqCst) {
                return Err(e);
            }
            // 若 Windows 的 aac_mf 失敗，自動退回內建 aac 重試一次
            let fallback = video::build_render_args(&spec)?;
            run_once(&fallback).map_err(|_| e)?;
        }
        Ok(RenderResult {
            output,
            fast: false,
            smart: false,
            fps: video::pretty_fps(&spec.fps),
            detail: fallback_detail,
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub fn cancel_render(state: State<'_, VideoState>) {
    state.cancelled.store(true, Ordering::SeqCst);
    if let Some(smart) = state.smart.lock().unwrap().as_ref() {
        smart.cancel();
    }
    if let Some(child) = state.render.lock().unwrap().as_mut() {
        let _ = child.kill();
    }
}

/// 在背景收集 stderr 最後幾行，失敗時拿來當錯誤訊息。
pub(crate) fn collect_tail(stderr: impl Read + Send + 'static) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut tail = VecDeque::new();
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if tail.len() == STDERR_TAIL_LINES {
                tail.pop_front();
            }
            tail.push_back(line);
        }
        Vec::from(tail).join("\n")
    })
}

/// 每段在成品上的位置與總長（timeline 刻度、章節時間用）。
#[derive(Serialize)]
pub struct PlanResult {
    placements: Vec<video::Placement>,
    total: f64,
    /// 不能走快速模式的原因；空的就是會走快速模式
    fast_blockers: Vec<String>,
}

#[tauri::command]
pub fn plan_video(spec: RenderSpec) -> PlanResult {
    let (placements, total) = video::plan(&spec);
    PlanResult {
        placements,
        total,
        fast_blockers: video::copy_blockers(&spec),
    }
}

/// 輸出資料夾 + 檔名（去掉 Windows 不允許的字元）+ `.mp4`
#[tauri::command]
pub fn output_path(dir: String, name: String) -> Result<String, String> {
    let name = video::sanitize_file_name(&name);
    if name.is_empty() {
        return Err("請輸入檔名".to_string());
    }
    let name = name.strip_suffix(".mp4").unwrap_or(&name).to_string();
    Ok(Path::new(&dir)
        .join(format!("{name}.mp4"))
        .display()
        .to_string())
}

#[tauri::command]
pub fn path_exists(path: String) -> bool {
    Path::new(&path).exists()
}

/// 用系統預設播放器開啟輸出好的影片檔。
#[tauri::command]
pub fn open_video_file(path: String) -> Result<(), String> {
    let p = Path::new(&path);
    if !p.is_file() {
        return Err(format!("找不到影片檔案：{}", p.display()));
    }
    #[cfg(windows)]
    let r = command(Path::new("explorer")).arg(p).spawn();
    #[cfg(target_os = "macos")]
    let r = command(Path::new("open")).arg(p).spawn();
    #[cfg(not(any(windows, target_os = "macos")))]
    let r = command(Path::new("xdg-open")).arg(p).spawn();
    r.map(|_| ()).map_err(|e| format!("無法開啟影片：{e}"))
}

pub(super) fn detect_flash_args(
    path: &str,
    from: f64,
    until: Option<f64>,
    hwaccel: bool,
) -> Vec<String> {
    let mut args = vec![
        "-hide_banner".into(),
        "-nostats".into(),
        "-loglevel".into(),
        "error".into(),
    ];
    if hwaccel {
        args.extend(["-hwaccel".into(), "auto".into()]);
    }
    args.extend(["-ss".into(), format!("{from:.3}"), "-i".into(), path.into()]);
    if let Some(limit) = until {
        args.extend(["-t".into(), format!("{:.3}", (limit - from).max(0.0))]);
    }
    args.extend([
        "-an".into(),
        "-sn".into(),
        "-dn".into(),
        "-vf".into(),
        "scale=64:36,signalstats,metadata=print:key=lavfi.signalstats.YAVG:file=-".into(),
        "-f".into(),
        "null".into(),
        "-".into(),
    ]);
    args
}

/// 從 `from` 秒往後找第一個閃白（給全集第三、六段自動抓切點），找到就停掉 ffmpeg。
/// `until` 為選填上限（秒），有指定時不掃進片尾 promo 區間，避免誤抓 45 秒 promo 內的白閃轉場。
/// 畫面縮到 64×36 只算亮度；帶子三到五分鐘，通常掃一兩分鐘就找到。
#[tauri::command]
pub async fn detect_flash(
    app: AppHandle,
    path: String,
    from: f64,
    until: Option<f64>,
) -> Result<Option<keyword_title_core::flash::FlashCandidate>, String> {
    use keyword_title_core::flash::{FlashScanner, YavgParser};
    let ffmpeg = require_tool(&app, FFMPEG)?;
    // 取到毫秒，傳給 -ss 的和加回每格時間的是同一個數
    let from = (from.max(0.0) * 1000.0).round() / 1000.0;
    let until = until
        .filter(|u| u.is_finite())
        .map(|u| (u.max(0.0) * 1000.0).round() / 1000.0);
    if until.is_some_and(|limit| limit <= from) {
        return Ok(None);
    }
    tauri::async_runtime::spawn_blocking(move || {
        let within = |cut: f64| until.is_none_or(|limit| cut <= limit);
        let run =
            |hwaccel: bool| -> Result<Option<keyword_title_core::flash::FlashCandidate>, String> {
                let mut child = command(&ffmpeg)
                    .args(detect_flash_args(&path, from, until, hwaccel))
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .map_err(|e| format!("無法執行 ffmpeg：{e}"))?;
                let mut parser = YavgParser::new(from);
                let mut scanner = FlashScanner::new();
                let mut frames = 0usize;
                for line in BufReader::new(child.stdout.take().unwrap()).lines() {
                    let Ok(line) = line else { break };
                    if let Some(frame) = parser.push_line(&line) {
                        if until.is_some_and(|limit| frame.0 > limit) {
                            let _ = child.kill();
                            let _ = child.wait();
                            return Ok(scanner.finish().filter(|hit| within(hit.cut)));
                        }
                        frames += 1;
                        if let Some(hit) = scanner.push(frame) {
                            let _ = child.kill();
                            let _ = child.wait();
                            return Ok(within(hit.cut).then_some(hit));
                        }
                    }
                }
                let mut err = String::new();
                if let Some(mut e) = child.stderr.take() {
                    let _ = e.read_to_string(&mut err);
                }
                let status = child.wait().map_err(|e| e.to_string())?;
                if !status.success() && frames == 0 {
                    return Err(err.trim().to_string());
                }
                Ok(scanner.finish().filter(|hit| within(hit.cut)))
            };
        // 硬體解碼較快；有些顯卡／驅動開不起來就改用 CPU
        run(true)
            .or_else(|_| run(false))
            .map_err(|e| format!("偵測閃白失敗：{e}"))
    })
    .await
    .map_err(|e| e.to_string())?
}

fn decode_pcm_envelope(
    ffmpeg: &Path,
    path: &str,
    start: f64,
    dur: f64,
) -> Result<Vec<f64>, String> {
    let out = command(ffmpeg)
        .args(keyword_title_core::promo_tail::pcm_args(path, start, dur))
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("無法執行 ffmpeg：{e}"))?;
    if !out.status.success() {
        return Err(format!(
            "擷取音訊失敗：{}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(keyword_title_core::promo_tail::log_rms_envelope(
        &out.stdout,
    ))
}

/// 同步執行片尾 promo 聲音能量包絡對齊（供早期 CLI 子指令與 Tauri 指令共用）。
pub(crate) fn detect_promo_tail_sync(
    ffmpeg: &Path,
    path: &str,
    clip_duration: f64,
    promo_path: &str,
    promo_duration: f64,
) -> Result<Option<keyword_title_core::promo_tail::PromoTailMatch>, String> {
    use keyword_title_core::promo_tail::{find_promo_start, search_window, PROMO_TEMPLATE_SECS};
    let Some((window_start, window_dur)) = search_window(clip_duration, promo_duration) else {
        return Ok(None);
    };
    let promo_env = decode_pcm_envelope(ffmpeg, promo_path, 0.0, PROMO_TEMPLATE_SECS)?;
    let clip_env = decode_pcm_envelope(ffmpeg, path, window_start, window_dur)?;
    Ok(find_promo_start(&clip_env, &promo_env, window_start))
}

/// 比對片尾最後幾秒與 45 秒 promo 開頭的聲音能量包絡，對齊實際 promo 起點（給全集「砍片尾」段防殘音用）。
#[tauri::command]
pub async fn detect_promo_tail(
    app: AppHandle,
    state: State<'_, VideoState>,
    path: String,
    clip_duration: f64,
    promo_path: String,
    promo_duration: f64,
) -> Result<Option<keyword_title_core::promo_tail::PromoTailMatch>, String> {
    use keyword_title_core::promo_tail::{find_promo_start, search_window, PROMO_TEMPLATE_SECS};
    let Some((window_start, window_dur)) = search_window(clip_duration, promo_duration) else {
        return Ok(None);
    };
    let ffmpeg = require_tool(&app, FFMPEG)?;
    let cache = state.promo_env_cache.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let stamp = file_stamp(Path::new(&promo_path));
        let promo_env = if let Some((m, s)) = stamp {
            let hit = cache
                .lock()
                .unwrap()
                .get(&promo_path)
                .filter(|(cm, cs, _)| *cm == m && *cs == s)
                .map(|(_, _, env)| env.clone());
            match hit {
                Some(env) => env,
                None => {
                    let env = decode_pcm_envelope(&ffmpeg, &promo_path, 0.0, PROMO_TEMPLATE_SECS)?;
                    cache
                        .lock()
                        .unwrap()
                        .insert(promo_path.clone(), (m, s, env.clone()));
                    env
                }
            }
        } else {
            decode_pcm_envelope(&ffmpeg, &promo_path, 0.0, PROMO_TEMPLATE_SECS)?
        };
        let clip_env = decode_pcm_envelope(&ffmpeg, &path, window_start, window_dur)?;
        Ok(find_promo_start(&clip_env, &promo_env, window_start))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub fn parse_timecode(input: String) -> Result<Option<f64>, String> {
    keyword_title_core::timecode::parse(&input).map(|t| t.map(|t| t.total_seconds as f64))
}

#[cfg(test)]
mod tests;
