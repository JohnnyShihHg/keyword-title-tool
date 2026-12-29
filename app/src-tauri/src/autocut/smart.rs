//! 聰明直拷：有閃白或結尾裁切時只重編接點附近，其餘畫面直接複製（與影片頁共用）。

use super::render::{preferred_audio_codec, run_ffmpeg};
use super::Shared;
use crate::video::{collect_tail, command};
use keyword_title_core::smart_render;
use keyword_title_core::video::{self, Encoder, RenderSpec};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Stdio};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 估進度用：最後合成（畫面、聲音都直接複製，一小時多的全集約 20 秒）佔整個的比例；
/// 前面主要在等聲音編碼（約 5 分鐘）
const SMART_MUX_SHARE: f64 = 0.1;

/// 有異質長段需要先用顯卡預轉時，預轉階段佔進度條的比例（其餘 0.70～0.90 給接點重編與等待聲音）
const SMART_PRE_NORM_SHARE: f64 = 0.7;

/// 聰明直拷重編小段用的顯卡預設碼率（與本工具 SEG_NVENC 一致，確保 NVENC 段落 SPS/PPS 完全一致）
const SMART_NVENC_BITRATE: &str = "12M";
/// 聰明直拷統一的 GOP 長度（與 SEG_NVENC / X264_SEG_ARGS 一致，方便跨機台對齊關鍵格）
const SMART_GOP_FRAMES: &str = "250";
/// CPU 重編小段（閃白／裁切處僅數秒）用的畫質參數：比整支重編略高（18）以維持接點畫質一致
const SMART_X264_CRF: &str = "18";

/// 聰明直拷完成後的摘要資訊（供影片頁顯示直拷與預轉段數）
pub(crate) struct SmartOutcome {
    pub(crate) fps: String,
    pub(crate) summary: String,
}

pub(super) fn probe_stream(ffprobe: &Path, path: &str) -> Result<smart_render::StreamInfo, String> {
    let out = command(ffprobe)
        .args(smart_render::stream_probe_args(path))
        .output()
        .map_err(|e| format!("無法執行 ffprobe：{e}"))?;
    smart_render::parse_stream_probe(&String::from_utf8_lossy(&out.stdout))
        .map_err(|e| format!("{path}：{e}"))
}

fn push_bt709_tags(out: &mut Vec<String>, reference: &smart_render::StreamInfo) {
    if reference.color_space == "bt709" {
        out.extend(
            [
                "-colorspace",
                "bt709",
                "-color_primaries",
                "bt709",
                "-color_trc",
                "bt709",
                "-color_range",
                "tv",
            ]
            .into_iter()
            .map(String::from),
        );
    }
}

/// 依參考串流的色彩、profile、B-frame 深度與目標幀率組出 NVENC 重編參數
pub(super) fn smart_nvenc_args(reference: &smart_render::StreamInfo, fps: &str) -> Vec<String> {
    // 舊版（v0.6.48 以前）NVENC 段落未標 bt709 且用 p5，維持 p5 以對齊檔頭
    let preset = if reference.encoder.ends_with("h264_nvenc") && reference.color_space != "bt709" {
        "p5"
    } else {
        "p2"
    };
    let mut out: Vec<String> = [
        "-c:v",
        "h264_nvenc",
        "-preset",
        preset,
        "-b:v",
        SMART_NVENC_BITRATE,
    ]
    .into_iter()
    .map(String::from)
    .collect();
    if let Some(profile) = smart_render::h264_profile_flag(&reference.profile) {
        out.extend(["-profile:v".into(), profile.into()]);
    }
    if let Some(level) = smart_render::h264_level_flag(reference.level) {
        out.extend(["-level:v".into(), level]);
    }
    match reference.has_b_frames {
        0 => out.extend(["-bf".into(), "0".into()]),
        1 => out.extend(["-bf".into(), "1".into()]),
        _ => out.extend([
            "-bf".into(),
            "2".into(),
            "-b_ref_mode".into(),
            "middle".into(),
        ]),
    }
    out.extend([
        "-g".into(),
        SMART_GOP_FRAMES.into(),
        "-pix_fmt".into(),
        "yuv420p".into(),
        "-r".into(),
        fps.into(),
    ]);
    push_bt709_tags(&mut out, reference);
    out
}

/// 依參考串流的 profile、level、B-frame 深度與目標幀率組出 x264 重編參數（無 NVIDIA 顯卡或顯卡不支援該 B-frame 模式時使用）
pub(super) fn smart_x264_args(reference: &smart_render::StreamInfo, fps: &str) -> Vec<String> {
    let mut out: Vec<String> = [
        "-c:v",
        "libx264",
        "-preset",
        "veryfast",
        "-crf",
        SMART_X264_CRF,
    ]
    .into_iter()
    .map(String::from)
    .collect();
    if let Some(profile) = smart_render::h264_profile_flag(&reference.profile) {
        out.extend(["-profile:v".into(), profile.into()]);
    }
    if let Some(level) = smart_render::h264_level_flag(reference.level) {
        out.extend(["-level".into(), level]);
    }
    match reference.has_b_frames {
        0 => out.extend(["-bf".into(), "0".into()]),
        1 => out.extend([
            "-bf".into(),
            "1".into(),
            "-x264-params".into(),
            "b-pyramid=none".into(),
        ]),
        _ => out.extend(["-bf".into(), "2".into()]),
    }
    out.extend([
        "-g".into(),
        SMART_GOP_FRAMES.into(),
        "-pix_fmt".into(),
        "yuv420p".into(),
        "-r".into(),
        fps.into(),
    ]);
    push_bt709_tags(&mut out, reference);
    out
}

/// 給影片頁（video）共用的聰明輸出取消把柄
pub(crate) struct SmartCancel(Arc<Shared>);

impl SmartCancel {
    pub(crate) fn new() -> Self {
        Self(Arc::new(Shared::default()))
    }

    pub(crate) fn cancel(&self) {
        self.0.stop.store(true, Ordering::SeqCst);
        let children: Vec<Child> = self
            .0
            .render_children
            .lock()
            .unwrap()
            .drain()
            .map(|(_, c)| c)
            .collect();
        for mut c in children {
            let _ = c.kill();
        }
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.0.stopped()
    }
}

/// 探測各段串流並檢查是否能安全走無損直拷串接（回傳含精確 `inpoint`／`duration` 的清單項目與標準幀率）。
pub(crate) fn fast_copy_plan(
    ffprobe: &Path,
    spec: &RenderSpec,
) -> Option<(Vec<smart_render::ListEntry>, String)> {
    let mut infos = Vec::with_capacity(spec.clips.len());
    for clip in &spec.clips {
        infos.push(probe_stream(ffprobe, &clip.path).ok()?);
    }
    smart_render::fast_copy_entries(spec, &infos)
}

/// 給影片頁（video）共用的聰明輸出：有閃白或結尾裁切時只重編接點附近，其餘畫面直接複製。
/// Ok(Some(outcome)) 表示成功；Ok(None) 表示不適用，由呼叫端退回整支重編。
pub(crate) fn smart_render_video(
    cancel: &SmartCancel,
    ffmpeg: &Path,
    ffprobe: &Path,
    spec: &RenderSpec,
    work: &Path,
    log: &dyn Fn(String),
    progress: &mut dyn FnMut(f64, Option<&str>),
) -> Result<Option<SmartOutcome>, String> {
    let r = smart_render_with_fps(
        log,
        &cancel.0,
        (ffmpeg, ffprobe),
        spec,
        work,
        false,
        progress,
    );
    let _ = std::fs::remove_dir_all(work);
    r
}

/// 供 video 共用：Windows 優先使用硬體／系統內建 `aac_mf`。
pub(crate) fn default_audio_codec() -> &'static str {
    preferred_audio_codec()
}

/// Ok(false)＝不適用（例如沒有可複製的 29.97/30fps H.264 段落），照原本整支重編；Err＝做到一半失敗
pub(super) fn smart_render(
    log: &dyn Fn(String),
    shared: &Shared,
    tools: (&Path, &Path),
    spec: &RenderSpec,
    work: &Path,
    is_all: bool,
    progress: &mut dyn FnMut(f64),
) -> Result<bool, String> {
    smart_render_with_fps(log, shared, tools, spec, work, is_all, &mut |p, _| {
        progress(p)
    })
    .map(|r| r.is_some())
}

fn probe_keyframes_for_clip(
    ffprobe: &Path,
    path: &str,
    used_end: f64,
    duration: f64,
    time_base: &str,
    fps: &str,
    start_secs: f64,
) -> Result<Option<Vec<u64>>, String> {
    let out = command(ffprobe)
        .args(smart_render::keyframe_probe_args_for(
            path, used_end, duration,
        ))
        .output()
        .map_err(|e| format!("無法執行 ffprobe：{e}"))?;
    Ok(smart_render::parse_keyframes_with_start(
        &String::from_utf8_lossy(&out.stdout),
        time_base,
        fps,
        start_secs,
    ))
}

fn smart_render_with_fps(
    log: &dyn Fn(String),
    shared: &Shared,
    (ffmpeg, ffprobe): (&Path, &Path),
    spec: &RenderSpec,
    work: &Path,
    is_all: bool,
    progress: &mut dyn FnMut(f64, Option<&str>),
) -> Result<Option<SmartOutcome>, String> {
    if spec.clips.is_empty() {
        return Ok(None);
    }
    let mut infos = Vec::with_capacity(spec.clips.len());
    for clip in &spec.clips {
        infos.push(probe_stream(ffprobe, &clip.path)?);
    }
    let Some((reference, effective_fps)) = smart_render::pick_reference(spec, &infos) else {
        log("找不到可作為聰明直拷基準的 1080p 29.97/30fps H.264 段落，改走整支重編".into());
        return Ok(None);
    };
    if spec.force_standard
        && (!smart_render::same_fps(&effective_fps, smart_render::SMART_FPS_NTSC)
            || reference.has_b_frames != 0
            || !reference.profile.eq_ignore_ascii_case("Main")
            || reference.color_space != "bt709"
            || reference.color_range != "tv")
    {
        log("已啟用統一全集直拷規格（29.97fps Main bt709），來源無相容基準，直接統一重編".into());
        return Ok(None);
    }
    let mut work_spec = RenderSpec {
        fps: effective_fps.clone(),
        ..spec.clone()
    };
    let Some(fd) = smart_render::frame_secs(&work_spec.fps) else {
        return Ok(None);
    };
    let mut media = Vec::with_capacity(work_spec.clips.len());
    for (clip, info) in work_spec.clips.iter().zip(&infos) {
        let mut m = smart_render::Media {
            frames: info.frames,
            ..Default::default()
        };
        if smart_render::is_copyable(clip, info, &reference, &work_spec) {
            if let Some(k) = probe_keyframes_for_clip(
                ffprobe,
                &clip.path,
                clip.trim_end(),
                clip.duration,
                &info.time_base,
                &work_spec.fps,
                info.start,
            )? {
                m.keyframes = k;
                m.copyable = true;
            }
        }
        media.push(m);
    }
    let _ = std::fs::remove_dir_all(work);
    std::fs::create_dir_all(work).map_err(|e| format!("無法建立 {}：{e}", work.display()))?;

    let total_secs = video::output_duration(spec);
    let t_start = Instant::now();
    let audio_path = work.join("audio.m4a");
    let audio_copy = smart_render::can_copy_audio(spec);
    let audio_cmd_args = if audio_copy {
        let audio_list = work.join("audio.list.txt");
        std::fs::write(&audio_list, smart_render::audio_concat_list(spec))
            .map_err(|e| e.to_string())?;
        smart_render::audio_copy_args(
            &audio_list.display().to_string(),
            &audio_path.display().to_string(),
        )
    } else {
        smart_render::audio_args_with_codec(
            spec,
            preferred_audio_codec(),
            &audio_path.display().to_string(),
        )
    };
    // 音訊先用原始 spec 背景平行處理（不受後續影片預正規化替換影響）
    let mut audio = KillOnDrop(Some(
        command(ffmpeg)
            .args(&audio_cmd_args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("無法執行 ffmpeg：{e}"))?,
    ));
    let (audio_err, audio_at) = {
        let child = audio.0.as_mut().ok_or("聲音沒有開始做")?;
        let err = collect_tail(child.stderr.take().ok_or("讀不到 ffmpeg 輸出")?);
        let out = child.stdout.take().ok_or("讀不到 ffmpeg 輸出")?;
        let at = Arc::new(Mutex::new(0.0f64));
        let at2 = at.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if let Some(t) = video::parse_progress_line(&line) {
                    *at2.lock().unwrap() = t;
                }
            }
        });
        (err, at)
    };

    // 單段 GPU 預正規化：超過門檻的異質段落先逐段轉成基準規格，避免整條併入巨型 Run 跑 CPU framemd5
    let pre_norm_indices: Vec<usize> = work_spec
        .clips
        .iter()
        .enumerate()
        .filter(|(i, clip)| smart_render::should_pre_normalize(clip, media[*i].copyable))
        .map(|(i, _)| i)
        .collect();
    let pre_norm_total_secs: f64 = pre_norm_indices
        .iter()
        .map(|&i| work_spec.clips[i].used_duration())
        .sum();
    let work_base_share = if pre_norm_total_secs > 0.0 {
        SMART_PRE_NORM_SHARE
    } else {
        0.0
    };
    let audio_progress = || {
        let a = (*audio_at.lock().unwrap() / total_secs.max(1.0)).clamp(0.0, 1.0);
        work_base_share + a * (1.0 - SMART_MUX_SHARE - work_base_share)
    };

    let mut normalized_indices: HashSet<usize> = HashSet::new();
    let mut t_norm = 0.0;
    let mut norm_done_secs = 0.0;
    for (norm_idx, &i) in pre_norm_indices.iter().enumerate() {
        if shared.stopped() || shared.all_cancel.load(Ordering::SeqCst) {
            return Err("已停止".into());
        }
        let orig_clip = work_spec.clips[i].clone();
        let clip_dur = orig_clip.used_duration();
        let norm_path = work.join(format!("norm_{i}.mp4"));
        let norm_str = norm_path.display().to_string();
        let label = orig_clip
            .label
            .clone()
            .unwrap_or_else(|| format!("第 {} 段", i + 1));
        let stage_msg = format!(
            "顯卡統一「{label}」規格（{}/{}）",
            norm_idx + 1,
            pre_norm_indices.len()
        );
        let t = Instant::now();
        let mut run_norm = |use_nvenc: bool| -> Result<(), String> {
            let enc = if use_nvenc {
                smart_nvenc_args(&reference, &work_spec.fps)
            } else {
                smart_x264_args(&reference, &work_spec.fps)
            };
            let args = smart_render::normalize_clip_args(&orig_clip, &work_spec, &enc, &norm_str);
            run_ffmpeg(shared, ffmpeg, &args, clip_dur, is_all, &mut |p| {
                let frac = ((norm_done_secs + clip_dur * p) / pre_norm_total_secs.max(1.0))
                    .clamp(0.0, 1.0);
                progress(frac * SMART_PRE_NORM_SHARE, Some(&stage_msg));
            })
        };
        let norm_res = if work_spec.encoder == Encoder::Nvenc {
            match run_norm(true) {
                Ok(()) => Ok(()),
                Err(e) if !shared.stopped() && !shared.all_cancel.load(Ordering::SeqCst) => {
                    log(format!(
                        "顯卡預轉「{label}」失敗，改用 CPU：{}",
                        e.lines().last().unwrap_or("")
                    ));
                    run_norm(false)
                }
                Err(e) => Err(e),
            }
        } else {
            run_norm(false)
        };
        t_norm += t.elapsed().as_secs_f64();
        norm_done_secs += clip_dur;
        if let Err(e) = norm_res {
            if shared.stopped() || shared.all_cancel.load(Ordering::SeqCst) {
                return Err(e);
            }
            let _ = std::fs::remove_file(&norm_path);
            log(format!(
                "「{label}」預轉失敗，維持原檔處理：{}",
                e.lines().last().unwrap_or("")
            ));
            continue;
        }
        let norm_info = probe_stream(ffprobe, &norm_str)?;
        let norm_dur = (norm_info.frames as f64 * fd).max(0.01);
        let probe_clip = video::Clip {
            path: norm_str.clone(),
            duration: norm_dur,
            start: None,
            end: None,
            ..orig_clip.clone()
        };
        if smart_render::is_copyable(&probe_clip, &norm_info, &reference, &work_spec) {
            if let Some(k) = probe_keyframes_for_clip(
                ffprobe,
                &norm_str,
                norm_dur,
                norm_dur,
                &norm_info.time_base,
                &work_spec.fps,
                norm_info.start,
            )? {
                if k.contains(&0) {
                    work_spec.clips[i] = probe_clip;
                    media[i] = smart_render::Media {
                        frames: norm_info.frames,
                        keyframes: k,
                        copyable: true,
                    };
                    normalized_indices.insert(i);
                    log(format!(
                        "已預轉「{label}」（{:.1} 分鐘，耗時 {:.0} 秒）→ 併入直拷",
                        norm_dur / 60.0,
                        t.elapsed().as_secs_f64()
                    ));
                    continue;
                }
            }
        }
        let _ = std::fs::remove_file(&norm_path);
        log(format!(
            "「{label}」預轉後編碼檔頭與基準不一致（{} ≠ {}），不硬接直拷",
            norm_info.extradata_hash, reference.extradata_hash
        ));
    }

    let spec = &work_spec;
    let Some(parts) = smart_render::plan(spec, &media) else {
        log("預轉後仍無可直拷段落，改走整支重編".into());
        return Ok(None);
    };
    // 安全防呆：任何帶 lookahead（需跑 CPU framemd5）的 Run 超過上限就直接退回，杜絕數十分鐘 CPU 雜湊
    for (k, part) in parts.iter().enumerate() {
        if matches!(part, smart_render::Part::Run(_)) {
            let (run, target) = smart_render::with_lookahead(spec, &parts, k);
            if target.is_some() {
                let dur = smart_render::run_duration_secs(spec, &run, fd);
                if dur > smart_render::MAX_LOOKAHEAD_RUN_SECS {
                    log(format!(
                        "接點重編區間長達 {dur:.0} 秒（超過 {:.0} 秒安全上限），改走整支重編以避免 CPU 長時間雜湊",
                        smart_render::MAX_LOOKAHEAD_RUN_SECS
                    ));
                    return Ok(None);
                }
            }
        }
    }

    let target_tb = smart_render::canonical_time_base(&spec.fps);
    let target_ts = smart_render::canonical_timescale(&spec.fps);
    let ensure_timebase = |piece_path: String,
                           info: smart_render::StreamInfo,
                           expected_frames: u64,
                           remux_name: String,
                           progress: &mut dyn FnMut(f64, Option<&str>)|
     -> Result<(String, f64), String> {
        let (Some(want_tb), Some(want_ts)) = (target_tb, target_ts) else {
            return Ok((piece_path, info.start));
        };
        if info.time_base == want_tb {
            return Ok((piece_path, info.start));
        }
        let remux_path = work.join(remux_name);
        let remux_str = remux_path.display().to_string();
        let est_dur = (expected_frames as f64 * fd).max(0.1);
        run_ffmpeg(
            shared,
            ffmpeg,
            &smart_render::remux_timebase_args(&piece_path, want_ts, &remux_str),
            est_dur,
            is_all,
            &mut |_| progress(audio_progress(), Some("對齊影片時間基準")),
        )?;
        let got = probe_stream(ffprobe, &remux_str)?;
        if got.frames != expected_frames || got.time_base != want_tb {
            return Err(format!(
                "{piece_path} 對齊 time_base 失敗（{} 格／{}，應為 {expected_frames} 格／{want_tb}）",
                got.frames, got.time_base
            ));
        }
        Ok((remux_str, got.start))
    };

    let mut files: Vec<smart_render::ListEntry> = Vec::new();
    let mut copied_clip_indices: HashSet<usize> = HashSet::new();
    let (mut t_split, mut t_enc) = (0.0, 0.0);
    let mut pos: u64 = 0;
    let mut copied: u64 = 0;
    let mut drops: HashMap<usize, u64> = HashMap::new();
    for (k, part) in parts.iter().enumerate() {
        match part {
            smart_render::Part::Copy { clip, from, to } => {
                copied_clip_indices.insert(*clip);
                let m = &media[*clip];
                let path = &spec.clips[*clip].path;
                let piece = if *from == 0 && *to == m.frames {
                    let info = probe_stream(ffprobe, path)?;
                    ensure_timebase(
                        path.clone(),
                        info,
                        to - from,
                        format!("tb_c{clip}_{k}.mp4"),
                        progress,
                    )?
                } else {
                    let cuts: Vec<u64> = [*from, *to]
                        .into_iter()
                        .filter(|&f| f > 0 && f < m.frames)
                        .collect();
                    let pattern = work.join(format!("c{clip}_%d.mp4"));
                    let t = Instant::now();
                    run_ffmpeg(
                        shared,
                        ffmpeg,
                        &smart_render::split_args(path, &cuts, &pattern.display().to_string()),
                        m.frames as f64 * fd,
                        is_all,
                        &mut |_| progress(audio_progress(), Some("切出直拷畫面")),
                    )?;
                    t_split += t.elapsed().as_secs_f64();
                    let idx = usize::from(*from > 0);
                    let piece = work.join(format!("c{clip}_{idx}.mp4"));
                    for drop_idx in 0..=cuts.len() {
                        if drop_idx != idx {
                            let _ =
                                std::fs::remove_file(work.join(format!("c{clip}_{drop_idx}.mp4")));
                        }
                    }
                    let piece_str = piece.display().to_string();
                    let got = probe_stream(ffprobe, &piece_str)?;
                    if got.frames != to - from || got.extradata_hash != reference.extradata_hash {
                        return Err(format!(
                            "{path} 切出來的畫面不對（{} 格，應該 {} 格）",
                            got.frames,
                            to - from
                        ));
                    }
                    ensure_timebase(
                        piece_str,
                        got,
                        to - from,
                        format!("tb_c{clip}_{k}.mp4"),
                        progress,
                    )?
                };
                files.push(smart_render::ListEntry {
                    path: piece.0,
                    frames: to - from,
                    start: piece.1,
                });
                pos += to - from;
                copied += to - from;
            }
            smart_render::Part::Run(_) => {
                let out = work.join(format!("r{k}.mp4"));
                let run_start = pos as f64 * fd;
                let (mut run, target) = smart_render::with_lookahead(spec, &parts, k);
                for p in run.iter_mut() {
                    if let (Some(_), None, Some(&d)) = (p.from, p.to, drops.get(&p.clip)) {
                        if spec.clips[p.clip].end.is_none() {
                            p.to = Some(media[p.clip].frames - d);
                        }
                    }
                }
                let t = Instant::now();
                let want = match &target {
                    Some(tg) => {
                        let hashes = |args: Vec<String>| -> Result<Vec<String>, String> {
                            let o = command(ffmpeg)
                                .args(args)
                                .stdin(Stdio::null())
                                .output()
                                .map_err(|e| format!("無法執行 ffmpeg：{e}"))?;
                            if !o.status.success() {
                                return Err(String::from_utf8_lossy(&o.stderr).trim().to_string());
                            }
                            Ok(smart_render::parse_framemd5(&String::from_utf8_lossy(
                                &o.stdout,
                            )))
                        };
                        let got = hashes(smart_render::run_hash_args(spec, &run, run_start)?)?;
                        let src = hashes(smart_render::source_hash_args(
                            &spec.clips[tg.clip].path,
                            tg.frame,
                            tg.frames,
                            &spec.fps,
                        ))?;
                        let n = smart_render::find_cut(&got, &src).ok_or_else(|| {
                            format!(
                                "找不到閃白小段跟直接複製的畫面從哪一格接（畫面靜止或對不上）：\
                                 試做 {} 格、比對 {} 格，第一格出現在 {:?}",
                                got.len(),
                                src.len(),
                                src.first().and_then(|h| got.iter().position(|g| g == h))
                            )
                        })?;
                        let tail = (got.len() as u64).checked_sub(n as u64);
                        let d = tail
                            .and_then(|t| tg.frames.checked_sub(t))
                            .filter(|&d| d <= 1);
                        let Some(d) = d else {
                            return Err(format!(
                                "閃白小段試做的格數不對（{} 格，切點在第 {n} 格，多做 {} 格）",
                                got.len(),
                                tg.frames
                            ));
                        };
                        drops.insert(tg.clip, d);
                        Some(n as u64)
                    }
                    None => None,
                };
                let run_dur = smart_render::run_duration_secs(spec, &run, fd);
                let out_str = out.display().to_string();
                let mut encode_run = |use_nvenc: bool| -> Result<smart_render::StreamInfo, String> {
                    let mut enc = if use_nvenc {
                        smart_nvenc_args(&reference, &spec.fps)
                    } else {
                        smart_x264_args(&reference, &spec.fps)
                    };
                    if let Some(n) = want {
                        enc.extend(["-frames:v".to_string(), n.to_string()]);
                    }
                    let args = smart_render::run_args(spec, &run, run_start, &enc, &out_str)?;
                    run_ffmpeg(shared, ffmpeg, &args, run_dur, is_all, &mut |_| {
                        progress(audio_progress(), Some("重編閃白接點"))
                    })?;
                    let got = probe_stream(ffprobe, &out_str)?;
                    if !smart_render::is_run_compatible(&got, &reference, &spec.fps) {
                        return Err("重編的小段跟各段成品的編碼規格不同，接不起來".into());
                    }
                    if want.is_some_and(|n| n != got.frames) {
                        return Err(format!(
                            "重編的小段 {} 格，應該 {} 格",
                            got.frames,
                            want.unwrap_or(0)
                        ));
                    }
                    Ok(got)
                };
                let got = if spec.encoder == Encoder::Nvenc {
                    match encode_run(true) {
                        Ok(g) => g,
                        Err(e)
                            if !shared.stopped() && !shared.all_cancel.load(Ordering::SeqCst) =>
                        {
                            log(format!(
                                "顯卡重編接點小段不適用，改用 CPU 重編小段：{}",
                                e.lines().last().unwrap_or("")
                            ));
                            encode_run(false)?
                        }
                        Err(e) => return Err(e),
                    }
                } else {
                    encode_run(false)?
                };
                t_enc += t.elapsed().as_secs_f64();
                let frames = got.frames;
                let (aligned_path, aligned_start) =
                    ensure_timebase(out_str, got, frames, format!("tb_r{k}.mp4"), progress)?;
                files.push(smart_render::ListEntry {
                    path: aligned_path,
                    frames,
                    start: aligned_start,
                });
                pos += frames;
            }
        }
    }

    let t = Instant::now();
    let audio_child = audio.0.take().ok_or("聲音沒有開始做")?;
    let audio_id = shared.register_render_child(audio_child, is_all);
    let status = loop {
        let st = match shared.render_children.lock().unwrap().get_mut(&audio_id) {
            Some(c) => c.try_wait().map_err(|e| e.to_string())?,
            None => return Err("聲音被中斷了".into()),
        };
        if let Some(s) = st {
            shared.take_render_child(audio_id);
            break s;
        }
        progress(audio_progress(), Some("等待聲音處理完成"));
        std::thread::sleep(Duration::from_millis(200));
    };
    if !status.success() {
        let err = audio_err.join().unwrap_or_default();
        if !shared.stopped() && !shared.all_cancel.load(Ordering::SeqCst) {
            log(format!(
                "快速音訊處理失敗，改用內建 aac 重編：{}",
                err.lines().last().unwrap_or("")
            ));
            run_ffmpeg(
                shared,
                ffmpeg,
                &smart_render::audio_args(spec, &audio_path.display().to_string()),
                total_secs,
                is_all,
                &mut |_| {},
            )?;
        } else {
            return Err(err);
        }
    }
    let t_audio = t.elapsed().as_secs_f64();

    let list = work.join("list.txt");
    std::fs::write(&list, smart_render::concat_list(&files, &spec.fps))
        .map_err(|e| e.to_string())?;
    let t = Instant::now();
    run_ffmpeg(
        shared,
        ffmpeg,
        &smart_render::mux_args(
            &list.display().to_string(),
            &audio_path.display().to_string(),
            &spec.output,
        ),
        total_secs,
        is_all,
        &mut |p| {
            progress(
                1.0 - SMART_MUX_SHARE + SMART_MUX_SHARE * p,
                Some("合成成品"),
            )
        },
    )?;
    let t_mux = t.elapsed().as_secs_f64();
    let got = probe_stream(ffprobe, &spec.output)?;
    let len = pos as f64 * fd;
    if got.frames != pos
        || (len - total_secs).abs() > 1.0
        || (got.duration > 0.0 && (got.duration - total_secs).abs() > 1.0)
    {
        return Err(format!(
            "合成出來 {} 格／{:.2} 秒（應該 {pos} 格／{total_secs:.2} 秒）",
            got.frames, got.duration
        ));
    }
    let orig_copied = copied_clip_indices
        .iter()
        .filter(|i| !normalized_indices.contains(i))
        .count();
    let norm_count = normalized_indices.len();
    let summary = if norm_count > 0 {
        format!("直拷 {orig_copied} 段、顯卡預轉 {norm_count} 段")
    } else {
        format!("直拷 {orig_copied} 段")
    };
    log(format!(
        "只重編閃白附近（{}fps，{summary}）：直接複製 {:.1} 分鐘、重編接點 {:.0} 秒，共 {:.0} 秒\
         （預轉 {t_norm:.0} 秒、切開 {t_split:.0} 秒、重編 {t_enc:.0} 秒、再等聲音 {t_audio:.0} 秒、合成 {t_mux:.0} 秒）",
        video::pretty_fps(&effective_fps),
        copied as f64 * fd / 60.0,
        (pos - copied) as f64 * fd,
        t_start.elapsed().as_secs_f64()
    ));
    progress(1.0, Some("完成"));
    Ok(Some(SmartOutcome {
        fps: effective_fps,
        summary,
    }))
}

/// 做到一半出錯（或按停止）時，另外跑的聲音也要一起停
struct KillOnDrop(Option<Child>);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if let Some(c) = self.0.as_mut() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}
