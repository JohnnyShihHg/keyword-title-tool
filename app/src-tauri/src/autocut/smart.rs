//! 聰明直拷：有閃白或結尾裁切時只重編接點附近，其餘畫面直接複製（與影片頁共用）。

use super::render::{preferred_audio_codec, run_ffmpeg, SEG_NVENC};
use super::Shared;
use crate::video::{collect_tail, command};
use keyword_title_core::smart_render;
use keyword_title_core::video::{self, Encoder, RenderSpec};
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Stdio};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 估進度用：最後合成（畫面、聲音都直接複製，一小時多的全集約 20 秒）佔整個的比例；
/// 前面主要在等聲音編碼（約 5 分鐘）
const SMART_MUX_SHARE: f64 = 0.1;

/// 舊版（v0.6.48 以前）段落成品未標註 bt709 色彩標籤且用 p5，重編小段時比對 reference 選用
const SEG_NVENC_LEGACY: &[&str] = &[
    "-c:v",
    "h264_nvenc",
    "-preset",
    "p5",
    "-b:v",
    "12M",
    "-pix_fmt",
    "yuv420p",
    "-r",
    "30000/1001",
];

pub(super) fn probe_stream(ffprobe: &Path, path: &str) -> Result<smart_render::StreamInfo, String> {
    let out = command(ffprobe)
        .args(smart_render::stream_probe_args(path))
        .output()
        .map_err(|e| format!("無法執行 ffprobe：{e}"))?;
    smart_render::parse_stream_probe(&String::from_utf8_lossy(&out.stdout))
        .map_err(|e| format!("{path}：{e}"))
}

fn smart_nvenc_args(reference: &smart_render::StreamInfo) -> Vec<String> {
    let base: &[&str] = if reference.color_space == "bt709" {
        &SEG_NVENC
    } else {
        SEG_NVENC_LEGACY
    };
    let mut out: Vec<String> = base.iter().map(|s| s.to_string()).collect();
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

/// 給影片頁（video）共用的聰明輸出：有閃白或結尾裁切時只重編接點附近，其餘畫面直接複製。
/// Ok(false) 表示不適用，由呼叫端退回整支重編。
pub(crate) fn smart_render_video(
    cancel: &SmartCancel,
    ffmpeg: &Path,
    ffprobe: &Path,
    spec: &RenderSpec,
    work: &Path,
    progress: &mut dyn FnMut(f64),
) -> Result<bool, String> {
    let r = smart_render(
        &|_| {},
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

/// Ok(false)＝不適用（例如各段不是顯示卡編的），照原本整支重編；Err＝做到一半失敗
pub(super) fn smart_render(
    log: &dyn Fn(String),
    shared: &Shared,
    (ffmpeg, ffprobe): (&Path, &Path),
    spec: &RenderSpec,
    work: &Path,
    is_all: bool,
    progress: &mut dyn FnMut(f64),
) -> Result<bool, String> {
    if spec.encoder != Encoder::Nvenc {
        return Ok(false);
    }
    let Some(fd) = smart_render::frame_secs(&spec.fps) else {
        return Ok(false);
    };
    if spec.clips.is_empty() {
        return Ok(false);
    }
    let mut infos = Vec::with_capacity(spec.clips.len());
    for clip in &spec.clips {
        infos.push(probe_stream(ffprobe, &clip.path)?);
    }
    let Some(reference) = infos
        .iter()
        .find(|info| {
            info.encoder.ends_with("h264_nvenc")
                && info.codec == "h264"
                && info.width == spec.width
                && info.height == spec.height
                && info.pix_fmt == "yuv420p"
                && info.frame_rate == spec.fps
                && !info.extradata_hash.is_empty()
        })
        .cloned()
    else {
        return Ok(false);
    };
    let mut media = Vec::with_capacity(spec.clips.len());
    for (clip, info) in spec.clips.iter().zip(&infos) {
        let mut m = smart_render::Media {
            frames: info.frames,
            ..Default::default()
        };
        if smart_render::is_copyable(clip, info, &reference, spec) {
            let out = command(ffprobe)
                .args(smart_render::keyframe_probe_args_for(
                    &clip.path,
                    clip.trim_end(),
                    clip.duration,
                ))
                .output()
                .map_err(|e| format!("無法執行 ffprobe：{e}"))?;
            if let Some(k) = smart_render::parse_keyframes(
                &String::from_utf8_lossy(&out.stdout),
                &info.time_base,
                &spec.fps,
            ) {
                m.keyframes = k;
                m.copyable = true;
            }
        }
        media.push(m);
    }
    let Some(parts) = smart_render::plan(spec, &media) else {
        return Ok(false);
    };
    let _ = std::fs::remove_dir_all(work);
    std::fs::create_dir_all(work).map_err(|e| format!("無法建立 {}：{e}", work.display()))?;

    let run_secs = |run: &[smart_render::RunPart]| -> f64 {
        run.iter()
            .map(|p| {
                let c = &spec.clips[p.clip];
                let a = p.from.map_or(0.0, |f| f as f64 * fd);
                let b = p.to.map_or(c.used_duration(), |t| t as f64 * fd);
                (b - a).max(0.0)
            })
            .sum()
    };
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
    let audio_progress = || {
        (*audio_at.lock().unwrap() / total_secs.max(1.0)).clamp(0.0, 1.0) * (1.0 - SMART_MUX_SHARE)
    };

    let mut files: Vec<smart_render::ListEntry> = Vec::new();
    let (mut t_split, mut t_enc) = (0.0, 0.0);
    let mut pos: u64 = 0;
    let mut copied: u64 = 0;
    let mut drops: HashMap<usize, u64> = HashMap::new();
    for (k, part) in parts.iter().enumerate() {
        match part {
            smart_render::Part::Copy { clip, from, to } => {
                let m = &media[*clip];
                let path = &spec.clips[*clip].path;
                let piece = if *from == 0 && *to == m.frames {
                    (path.clone(), probe_stream(ffprobe, path)?.start)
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
                        &mut |_| progress(audio_progress()),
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
                    let got = probe_stream(ffprobe, &piece.display().to_string())?;
                    if got.frames != to - from || got.extradata_hash != reference.extradata_hash {
                        return Err(format!(
                            "{path} 切出來的畫面不對（{} 格，應該 {} 格）",
                            got.frames,
                            to - from
                        ));
                    }
                    (piece.display().to_string(), got.start)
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
                let mut enc = smart_nvenc_args(&reference);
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
                        enc.extend(["-frames:v".to_string(), n.to_string()]);
                        Some(n as u64)
                    }
                    None => None,
                };
                let args = smart_render::run_args(
                    spec,
                    &run,
                    run_start,
                    &enc,
                    &out.display().to_string(),
                )?;
                run_ffmpeg(shared, ffmpeg, &args, run_secs(&run), is_all, &mut |_| {
                    progress(audio_progress())
                })?;
                t_enc += t.elapsed().as_secs_f64();
                let got = probe_stream(ffprobe, &out.display().to_string())?;
                if got.extradata_hash != reference.extradata_hash || got.frames == 0 {
                    return Err("重編的小段跟各段成品的編碼規格不同，接不起來".into());
                }
                if want.is_some_and(|n| n != got.frames) {
                    return Err(format!(
                        "重編的小段 {} 格，應該 {} 格",
                        got.frames,
                        want.unwrap_or(0)
                    ));
                }
                files.push(smart_render::ListEntry {
                    path: out.display().to_string(),
                    frames: got.frames,
                    start: got.start,
                });
                pos += got.frames;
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
        progress(audio_progress());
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
        &mut |p| progress(1.0 - SMART_MUX_SHARE + SMART_MUX_SHARE * p),
    )?;
    let t_mux = t.elapsed().as_secs_f64();
    let got = probe_stream(ffprobe, &spec.output)?;
    let len = pos as f64 * fd;
    if got.frames != pos || (len - total_secs).abs() > 1.0 {
        return Err(format!(
            "合成出來 {} 格（應該 {pos} 格）、{len:.2} 秒（應該 {total_secs:.2} 秒）",
            got.frames
        ));
    }
    log(format!(
        "只重編閃白附近：直接複製 {:.1} 分鐘、重新編碼 {:.0} 秒，共 {:.0} 秒\
         （切開 {t_split:.0} 秒、重編 {t_enc:.0} 秒、再等聲音 {t_audio:.0} 秒、合成 {t_mux:.0} 秒）",
        copied as f64 * fd / 60.0,
        (pos - copied) as f64 * fd,
        t_start.elapsed().as_secs_f64()
    ));
    progress(1.0);
    Ok(true)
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
