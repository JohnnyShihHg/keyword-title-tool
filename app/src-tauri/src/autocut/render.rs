//! 出片工作者執行緒池、段落去交錯／遮蓋／壓 BAR／水印渲染、ffmpeg 進度與硬體偵測。

use super::chain_all::{run_chain, verify_length};
use super::smart::{probe_stream, smart_nvenc_args, smart_x264_args};
use super::{
    finish_temp_render, AutocutConfig, Done, Job, Render, RenderJob, Shared, MAX_RENDER_WORKERS,
    MIN_THREADS_FOR_PARALLEL,
};
use crate::video::{collect_tail, command};
use keyword_title_core::autocut::mask_patch::{self, PatchPart, SMART_PATCH_FRAME_TOLERANCE};
use keyword_title_core::autocut::plan::MaskSeg;
use keyword_title_core::autocut::{image, secs, Layout, BAND, BOX, FPS, FULL_IN_BOX, H, W};
use keyword_title_core::smart_render;
use keyword_title_core::video;
use std::collections::VecDeque;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};

/// Windows 優先使用系統內建 Media Foundation AAC（實測比 ffmpeg 內建 aac 快約 4 倍）；失敗會自動退回 aac
pub(super) fn preferred_audio_codec() -> &'static str {
    if cfg!(windows) {
        "aac_mf"
    } else {
        "aac"
    }
}

/// 各段成品的顯示卡編碼參數（p2 實測在 Pascal P2000/P5000 上比 p5 快約 1.8 倍且 12M 畫質一致）。
/// 聰明輸出重編的小段也用這組，檔頭（SPS／PPS）才會一模一樣、接得起來
pub(super) const SEG_NVENC: [&str; 26] = [
    "-c:v",
    "h264_nvenc",
    "-preset",
    "p2",
    "-b:v",
    "12M",
    "-profile:v",
    "main",
    "-level:v",
    "4.0",
    "-bf",
    "0",
    "-g",
    "250",
    "-pix_fmt",
    "yuv420p",
    "-r",
    "30000/1001",
    "-colorspace",
    "bt709",
    "-color_primaries",
    "bt709",
    "-color_trc",
    "bt709",
    "-color_range",
    "tv",
];

/// NVENC 不可用時退回的 CPU 編碼參數（與 SEG_NVENC 維持相同幀率、色彩標註與像素格式）
pub(super) const X264_SEG_ARGS: [&str; 26] = [
    "-c:v",
    "libx264",
    "-preset",
    "veryfast",
    "-crf",
    "20",
    "-profile:v",
    "main",
    "-level",
    "4.0",
    "-bf",
    "0",
    "-g",
    "250",
    "-pix_fmt",
    "yuv420p",
    "-r",
    "30000/1001",
    "-colorspace",
    "bt709",
    "-color_primaries",
    "bt709",
    "-color_trc",
    "bt709",
    "-color_range",
    "tv",
];

fn marker_path(job: &RenderJob) -> PathBuf {
    job.work.join(format!("第{}段.done", job.n))
}

/// 之前出過這段（成品還在）→ 回傳當時的指紋
pub(super) fn done_marker(job: &RenderJob) -> Option<String> {
    if !job.out.is_file() {
        return None;
    }
    std::fs::read_to_string(marker_path(job)).ok()
}

/// 已知內建兩顆以上 NVENC 硬體編碼晶片的 NVIDIA 顯卡型號關鍵字；單晶片顯卡維持單路出片
pub(super) fn has_dual_nvenc(gpu_name: &str) -> bool {
    let u = gpu_name.to_ascii_uppercase();
    const DUAL_NVENC_MODELS: [&str; 17] = [
        "P5000",
        "P6000",
        "GP100",
        "GV100",
        "RTX 4000",
        "RTX 5000",
        "RTX 6000",
        "RTX 8000",
        "RTX 4070 TI",
        "RTX 4080",
        "RTX 4090",
        "RTX 5070 TI",
        "RTX 5080",
        "RTX 5090",
        "A5000",
        "A6000",
        "L40",
    ];
    DUAL_NVENC_MODELS.iter().any(|m| u.contains(m))
}

fn detect_render_workers() -> (usize, String) {
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    if threads < MIN_THREADS_FOR_PARALLEL {
        return (1, format!("{threads} 緒 CPU，維持單路"));
    }
    let gpu = command(Path::new("nvidia-smi"))
        .args(["--query-gpu=name", "--format=csv,noheader"])
        .stdin(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    if gpu.lines().any(has_dual_nvenc) {
        let name = gpu.lines().next().unwrap_or("NVIDIA").trim();
        (
            MAX_RENDER_WORKERS,
            format!("{name}（雙 NVENC）＋ {threads} 緒 CPU，啟用 {MAX_RENDER_WORKERS} 路平行出片"),
        )
    } else if !gpu.is_empty() {
        let name = gpu.lines().next().unwrap_or("NVIDIA").trim();
        (1, format!("{name}（單 NVENC），維持單路"))
    } else {
        (1, format!("{threads} 緒 CPU，維持單路"))
    }
}

fn dispatch_worker<F>(
    workers: usize,
    active: &mut usize,
    done_rx: &Receiver<()>,
    done_tx: &Sender<()>,
    handles: &mut Vec<std::thread::JoinHandle<()>>,
    task: F,
) where
    F: FnOnce() + Send + 'static,
{
    if workers <= 1 {
        task();
        return;
    }
    while *active >= workers {
        if done_rx.recv().is_ok() {
            *active = active.saturating_sub(1);
        } else {
            break;
        }
    }
    let done2 = done_tx.clone();
    *active += 1;
    handles.push(std::thread::spawn(move || {
        task();
        let _ = done2.send(());
    }));
}

pub(super) fn render_loop(
    app: &AppHandle,
    shared: &Arc<Shared>,
    ffmpeg: &Path,
    ffprobe: &Path,
    cfg0: &AutocutConfig,
    rx: Receiver<Job>,
) {
    let (workers, hw_note) = detect_render_workers();
    shared.log(app, format!("出片並行偵測：{hw_note}"));
    let mut pending: VecDeque<Job> = Default::default();
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let mut active = 0usize;
    let mut handles: Vec<std::thread::JoinHandle<()>> = Vec::new();
    let mut need_check_all = false;

    let drain_done = |done_rx: &Receiver<()>, active: &mut usize| {
        while done_rx.try_recv().is_ok() {
            *active = active.saturating_sub(1);
        }
    };
    let wait_all_idle = |done_rx: &Receiver<()>,
                         active: &mut usize,
                         handles: &mut Vec<std::thread::JoinHandle<()>>| {
        while *active > 0 {
            if done_rx.recv().is_ok() {
                *active = active.saturating_sub(1);
            } else {
                break;
            }
        }
        for h in handles.drain(..) {
            let _ = h.join();
        }
    };

    loop {
        drain_done(&done_rx, &mut active);
        if pending.is_empty() {
            pending.extend(rx.try_iter());
        }
        let job = match pending.pop_front() {
            Some(j) => j,
            None => {
                if active > 0 {
                    match rx.recv_timeout(Duration::from_millis(100)) {
                        Ok(j) => j,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            drain_done(&done_rx, &mut active);
                            continue;
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                } else {
                    for h in handles.drain(..) {
                        let _ = h.join();
                    }
                    if need_check_all {
                        need_check_all = false;
                        let latest = shared
                            .config
                            .lock()
                            .unwrap()
                            .clone()
                            .unwrap_or_else(|| cfg0.clone());
                        if shared.make_all.load(Ordering::SeqCst)
                            && !shared.all_held.load(Ordering::SeqCst)
                            && latest.only.is_none()
                            && !shared.stopped()
                        {
                            super::chain_all::maybe_concat_all(
                                app, shared, ffmpeg, ffprobe, &latest,
                            );
                        }
                    }
                    match rx.recv() {
                        Ok(j) => j,
                        Err(_) => break,
                    }
                }
            }
        };
        if shared.stopped() {
            break;
        }
        let latest = shared
            .config
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| cfg0.clone());
        match job {
            Job::CheckAll => {
                need_check_all = true;
            }
            Job::Segment(job) => {
                need_check_all = true;
                let (app2, shared2) = (app.clone(), shared.clone());
                let (ffmpeg2, ffprobe2) = (ffmpeg.to_path_buf(), ffprobe.to_path_buf());
                dispatch_worker(
                    workers,
                    &mut active,
                    &done_rx,
                    &done_tx,
                    &mut handles,
                    move || {
                        let n = job.n;
                        if render_one_segment(&app2, &shared2, &ffprobe2, &ffmpeg2, &job)
                            && shared2.chain_ready(n).is_some()
                        {
                            shared2
                                .chain_renders
                                .lock()
                                .unwrap()
                                .insert(n, Render::Queued);
                            run_chain(&app2, &shared2, &ffmpeg2, &ffprobe2, &latest, n);
                        }
                    },
                );
            }
            Job::Chain(n) => {
                need_check_all = true;
                let (app2, shared2) = (app.clone(), shared.clone());
                let (ffmpeg2, ffprobe2) = (ffmpeg.to_path_buf(), ffprobe.to_path_buf());
                dispatch_worker(
                    workers,
                    &mut active,
                    &done_rx,
                    &done_tx,
                    &mut handles,
                    move || {
                        run_chain(&app2, &shared2, &ffmpeg2, &ffprobe2, &latest, n);
                    },
                );
            }
        }
        pending.extend(rx.try_iter());
    }
    wait_all_idle(&done_rx, &mut active, &mut handles);
    if need_check_all && !shared.stopped() {
        let latest = shared
            .config
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| cfg0.clone());
        if shared.make_all.load(Ordering::SeqCst)
            && !shared.all_held.load(Ordering::SeqCst)
            && latest.only.is_none()
        {
            super::chain_all::maybe_concat_all(app, shared, ffmpeg, ffprobe, &latest);
        }
    }
}

fn render_one_segment(
    app: &AppHandle,
    shared: &Arc<Shared>,
    ffprobe: &Path,
    ffmpeg: &Path,
    job: &RenderJob,
) -> bool {
    let n = job.n;
    let prev_fp = done_marker(job);
    shared
        .renders
        .lock()
        .unwrap()
        .insert(n, Render::Rendering(0.0));
    shared.publish(app);
    let r = shared.stage(
        app,
        &format!("輸出第 {n} 段（去交錯、遮蓋、編碼）"),
        || {
            if let Some(ref old_fp) = prev_fp {
                match try_smart_mask_render(app, shared, ffprobe, ffmpeg, job, old_fp) {
                    Ok(true) => return Ok(()),
                    Ok(false) => {}
                    Err(e) => {
                        shared.log(app, format!("第 {n} 段局部聰明重出退回整段重編：{e}"));
                    }
                }
            }
            render_segment(app, shared, ffmpeg, job)
        },
    );
    let r = r.and_then(|_| verify_length(ffprobe, &job.out, job.duration()));
    let ok = r.is_ok();
    match r {
        Ok(()) => {
            if let Err(e) = std::fs::write(marker_path(job), &job.fingerprint) {
                shared.log(
                    app,
                    format!("★ 第 {n} 段的出片紀錄寫不進去（下次可能會重出）：{e}"),
                );
            }
            let output = job.out.display().to_string();
            shared.renders.lock().unwrap().insert(
                n,
                Render::Done {
                    output: output.clone(),
                    fingerprint: job.fingerprint.clone(),
                },
            );
            shared.log(app, format!("第 {n} 段完成：{output}"));
            let _ = app.emit(
                "autocut-done",
                Done {
                    n,
                    path: output,
                    chain: false,
                    chapters: Vec::new(),
                },
            );
        }
        Err(e) => {
            let e = if shared.stopped() {
                "已停止".to_string()
            } else {
                e
            };
            shared.log(app, format!("★ 第 {n} 段輸出失敗：{e}"));
            shared.renders.lock().unwrap().insert(n, Render::Failed(e));
            shared.write_report_now();
        }
    }
    shared.publish(app);
    ok
}

fn push_overlay_filter(
    g: &mut Vec<String>,
    cur: &mut String,
    inp: usize,
    crop: OverlayCrop,
    src_lbl: &str,
    out_lbl: &str,
    enable: Option<&str>,
) {
    let (crop_part, x, y) = match crop {
        OverlayCrop::Rect(x, y, bw, bh) => (format!(",crop={bw}:{bh}:{x}:{y}"), x, y),
        OverlayCrop::Full | OverlayCrop::Empty => (String::new(), 0, 0),
    };
    g.push(format!(
        "[{inp}:v]scale={W}:{H}:out_color_matrix=bt709:out_range=tv{crop_part},format=yuva420p,setparams=colorspace=bt709:range=tv[{src_lbl}]"
    ));
    let en = enable.map_or(String::new(), |e| format!(":enable='{e}'"));
    g.push(format!(
        "[{cur}][{src_lbl}]overlay={x}:{y}:format=yuv420{en}[{out_lbl}]"
    ));
    *cur = out_lbl.to_string();
}

fn render_segment(
    app: &AppHandle,
    shared: &Shared,
    ffmpeg: &Path,
    job: &RenderJob,
) -> Result<(), String> {
    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        "-y".into(),
        "-loglevel".into(),
        "error".into(),
    ];
    let mut n_in = 0usize;
    let mut cat = String::new();
    let mut pre: Vec<String> = Vec::new();
    let mut offsets: Vec<(usize, usize, f64)> = Vec::new();
    let mut acc = 0.0;
    for &(s, e) in &job.pieces {
        let (t0, t1) = (secs(s), secs(e));
        for (p, fs, fd) in &job.files {
            let (a, b) = ((t0 - fs).max(0.0), (t1 - fs).min(*fd));
            if b - a <= 0.01 {
                continue;
            }
            args.extend([
                "-ss".into(),
                format!("{a:.4}"),
                "-to".into(),
                format!("{b:.4}"),
                "-i".into(),
                p.display().to_string(),
            ]);
            if super::mxf_cache::is_master(p) {
                // 母帶是 8 軌單聲道：取第 1 軌放到左右各 -3 dB，響度才跟原本一致
                pre.push(format!(
                    "[{n_in}:a:0]pan=stereo|c0={0}*c0|c1={0}*c0[am{n_in}]",
                    super::MASTER_PAN
                ));
                cat.push_str(&format!("[{n_in}:v:0][am{n_in}]"));
            } else {
                cat.push_str(&format!("[{n_in}:v:0][{n_in}:a:0]"));
            }
            n_in += 1;
        }
        offsets.push((s, e, acc));
        acc += t1 - t0;
    }
    if n_in == 0 {
        return Err("找不到這段的側錄檔".into());
    }
    let rel = |f: usize| -> f64 {
        for &(s, e, o) in &offsets {
            if f >= s && f <= e {
                return o + secs(f - s);
            }
        }
        0.0
    };
    let mut g = pre;
    g.extend([
        format!("{cat}concat=n={n_in}:v=1:a=1[vc][ac]"),
        // 去交錯後統一成 1920x1080 TV 範圍 bt709 yuv420p：避免非 1080p 來源或 JPEG 靜圖破壞全集直拷
        format!("[vc]bwdif=mode=send_frame:parity=tff,scale={W}:{H}:force_original_aspect_ratio=decrease,pad={W}:{H}:(ow-iw)/2:(oh-ih)/2,setsar=1,format=yuv420p,setparams=colorspace=bt709:color_primaries=bt709:color_trc=bt709:range=tv[v0]"),
    ]);
    let mut cur = "v0".to_string();
    let mut still_groups: Vec<(&String, Layout, Layout, Vec<&MaskSeg>)> = Vec::new();
    for (m, still_path, still_layout) in &job.masks {
        match still_groups
            .iter_mut()
            .find(|g| g.0 == still_path && g.2 == m.layout)
        {
            Some(g) => g.3.push(m),
            None => still_groups.push((still_path, *still_layout, m.layout, vec![m])),
        }
    }
    let mut next_inp = n_in;
    for (si, (still_path, still_layout, layout, ms)) in still_groups.iter().enumerate() {
        let en_expr = ms
            .iter()
            .map(|m| format!("between(t,{:.4},{:.4})", rel(m.start), rel(m.end)))
            .collect::<Vec<_>>()
            .join("+");
        if *layout == Layout::Overlay || *still_layout == Layout::Overlay {
            let crop = overlay_crop(Path::new(still_path), W, H);
            if crop == OverlayCrop::Empty {
                continue;
            }
            args.extend(["-i".into(), (*still_path).clone()]);
            let inp = next_inp;
            next_inp += 1;
            push_overlay_filter(
                &mut g,
                &mut cur,
                inp,
                crop,
                &format!("ov{si}"),
                &format!("m{si}"),
                Some(&en_expr),
            );
            continue;
        }
        args.extend(["-i".into(), (*still_path).clone()]);
        let inp = next_inp;
        next_inp += 1;
        let en = format!("enable='{en_expr}'");
        match layout {
            Layout::Overlay => unreachable!(),
            Layout::Full => {
                if *still_layout == Layout::Dual {
                    let (bw, bh) = (BOX.2 - BOX.0, BAND.0 - BOX.1);
                    let (fx, fy, fw, fh) = FULL_IN_BOX;
                    g.push(format!(
                        "[{inp}:v]scale={W}:{H}:out_color_matrix=bt709:out_range=tv,crop={bw}:{bh}:{}:{},split[q{si}a][q{si}b]",
                        BOX.0, BOX.1
                    ));
                    g.push(format!("[q{si}a]scale={W}:{H}[qb{si}]"));
                    g.push(format!("[q{si}b]scale={fw}:{fh}[qf{si}]"));
                    g.push(format!(
                        "[qb{si}][qf{si}]overlay={fx}:{fy},format=yuva420p,setparams=colorspace=bt709:range=tv,split[p{si}a][p{si}b]"
                    ));
                } else {
                    g.push(format!(
                        "[{inp}:v]scale={W}:{H}:out_color_matrix=bt709:out_range=tv,format=yuva420p,setparams=colorspace=bt709:range=tv,split[p{si}a][p{si}b]"
                    ));
                }
                g.push(format!("[p{si}a]crop={W}:{}:0:0[t{si}]", BAND.0));
                g.push(format!(
                    "[p{si}b]crop={W}:{}:0:{}[b{si}]",
                    H - BAND.1,
                    BAND.1
                ));
                g.push(format!(
                    "[{cur}][t{si}]overlay=0:0:format=yuv420:{en}[m{si}a]"
                ));
                g.push(format!(
                    "[m{si}a][b{si}]overlay=0:{}:format=yuv420:{en}[m{si}]",
                    BAND.1
                ));
            }
            Layout::Dual => {
                let (bw, bh) = (BOX.2 - BOX.0, BOX.3.min(BAND.0) - BOX.1);
                let (fx, fy, fw, fh) = FULL_IN_BOX;
                let src = if *still_layout == Layout::Dual {
                    format!(
                        "scale={W}:{H}:out_color_matrix=bt709:out_range=tv,crop={bw}:{bh}:{}:{}",
                        BOX.0, BOX.1
                    )
                } else {
                    format!(
                        "scale={W}:{H}:out_color_matrix=bt709:out_range=tv,crop={fw}:{fh}:{fx}:{fy},scale={bw}:{bh}"
                    )
                };
                g.push(format!(
                    "[{inp}:v]{src},format=yuva420p,setparams=colorspace=bt709:range=tv[d{si}]"
                ));
                g.push(format!(
                    "[{cur}][d{si}]overlay={}:{}:format=yuv420:{en}[m{si}]",
                    BOX.0, BOX.1
                ));
            }
        }
        cur = format!("m{si}");
    }
    for (bi, (img, ranges)) in job.bars.iter().enumerate() {
        if ranges.is_empty() {
            continue;
        }
        if !Path::new(img).is_file() {
            return Err(format!("找不到 BAR 圖：{img}"));
        }
        let crop = overlay_crop(Path::new(img), W, H);
        if crop == OverlayCrop::Empty {
            continue;
        }
        args.extend(["-i".into(), img.clone()]);
        let inp = next_inp;
        next_inp += 1;
        let en = ranges
            .iter()
            .map(|&(a, b)| format!("between(t,{:.4},{:.4})", rel(a), rel(b)))
            .collect::<Vec<_>>()
            .join("+");
        push_overlay_filter(
            &mut g,
            &mut cur,
            inp,
            crop,
            &format!("bar{bi}"),
            &format!("bo{bi}"),
            Some(&en),
        );
    }
    for (wi, p) in job.watermarks.iter().enumerate() {
        if !Path::new(p).is_file() {
            return Err(format!("找不到水印：{p}"));
        }
        let crop = overlay_crop(Path::new(p), W, H);
        if crop == OverlayCrop::Empty {
            continue;
        }
        args.extend(["-i".into(), p.clone()]);
        let inp = next_inp;
        next_inp += 1;
        push_overlay_filter(
            &mut g,
            &mut cur,
            inp,
            crop,
            &format!("wm{wi}"),
            &format!("wmo{wi}"),
            None,
        );
    }
    g.push(format!("[{cur}]null[vout]"));
    let audio = if job.gain_db != 0.0 {
        g.push(format!(
            "[ac]volume={}dB,alimiter=limit=0.95:level=false:latency=1[aout]",
            job.gain_db
        ));
        "[aout]"
    } else {
        "[ac]"
    };
    let script = job.work.join(format!("第{}段.filter.txt", job.n));
    std::fs::write(&script, g.join(";\n")).map_err(|e| e.to_string())?;
    let total = job.duration();
    let tmp = job.out.with_extension("part.mp4");
    let r = run_with_fallback(
        shared,
        &SEG_NVENC,
        &X264_SEG_ARGS,
        |enc, audio_codec| {
            let mut a = args.clone();
            a.extend([
                "-filter_complex_script".into(),
                script.display().to_string(),
                "-map".into(),
                "[vout]".into(),
                "-map".into(),
                audio.into(),
            ]);
            a.extend(enc.iter().map(|s| s.to_string()));
            a.extend(
                [
                    "-c:a",
                    audio_codec,
                    "-b:a",
                    "192k",
                    "-ar",
                    "48000",
                    "-ac",
                    "2",
                    "-movflags",
                    "+faststart",
                    "-progress",
                    "pipe:1",
                    "-nostats",
                ]
                .map(String::from),
            );
            a.push(tmp.display().to_string());
            run_ffmpeg(shared, ffmpeg, &a, total, false, &mut |p| {
                shared
                    .renders
                    .lock()
                    .unwrap()
                    .insert(job.n, Render::Rendering(p));
                shared.publish(app);
            })
        },
        |_| shared.log(app, format!("第 {} 段 NVENC 不能用，改用 CPU 編碼", job.n)),
    );
    finish_temp_render(&tmp, &job.out, r)
}

/// 把 `.done` 指紋裡的 `檔名@檔內格數` 轉成段內相對格數
pub(super) fn anchor_to_seg_frame(
    anchor: &str,
    files: &[(PathBuf, f64, f64)],
    pieces: &[(usize, usize)],
) -> Option<u64> {
    let (fname, frame_str) = anchor.rsplit_once('@')?;
    let local_f: i64 = frame_str.parse().ok()?;
    let (_, fs, _) = files.iter().find(|(p, _, _)| {
        p.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n == fname)
    })?;
    let rec_f = ((fs * FPS).round() as i64 + local_f).max(0) as usize;
    let mut acc = 0u64;
    for &(s, e) in pieces {
        if rec_f >= s && rec_f <= e {
            return Some(acc + (rec_f - s) as u64);
        }
        acc += e.saturating_sub(s) as u64;
    }
    None
}

fn seg_window_pieces(
    pieces: &[(usize, usize)],
    from_frame: u64,
    to_frame: u64,
) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut acc = 0u64;
    for &(s, e) in pieces {
        let len = e.saturating_sub(s) as u64;
        let a = from_frame.max(acc);
        let b = to_frame.min(acc + len);
        if b > a {
            out.push((s + (a - acc) as usize, s + (b - acc) as usize));
        }
        acc += len;
    }
    out
}

/// 只從來源 MXF 重編段內 `[from_frame, to_frame)` 這一小窗（純影像，無音訊）
fn render_segment_window(
    shared: &Shared,
    ffmpeg: &Path,
    job: &RenderJob,
    (from_frame, to_frame): (u64, u64),
    video_args: &[String],
    script_path: &Path,
    out_path: &Path,
) -> Result<(), String> {
    let win_pieces = seg_window_pieces(&job.pieces, from_frame, to_frame);
    if win_pieces.is_empty() {
        return Err("局部重編視窗沒有對應的側錄片段".into());
    }
    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        "-y".into(),
        "-loglevel".into(),
        "error".into(),
    ];
    let mut n_in = 0usize;
    let mut cat = String::new();
    let mut offsets: Vec<(usize, usize, f64)> = Vec::new();
    let mut acc = 0.0;
    for &(s, e) in &win_pieces {
        let (t0, t1) = (secs(s), secs(e));
        for (p, fs, fd) in &job.files {
            let (a, b) = ((t0 - fs).max(0.0), (t1 - fs).min(*fd));
            if b - a <= 0.01 {
                continue;
            }
            args.extend([
                "-ss".into(),
                format!("{a:.4}"),
                "-to".into(),
                format!("{b:.4}"),
                "-i".into(),
                p.display().to_string(),
            ]);
            cat.push_str(&format!("[{n_in}:v:0]"));
            n_in += 1;
        }
        offsets.push((s, e, acc));
        acc += t1 - t0;
    }
    if n_in == 0 {
        return Err("局部重編視窗找不到側錄檔".into());
    }
    let win_dur = acc;
    let rel_clipped = |a: usize, b: usize| -> Vec<(f64, f64)> {
        let mut out = Vec::new();
        for &(s, e, o) in &offsets {
            let x = a.max(s);
            let y = b.min(e);
            if y > x {
                out.push(((o + secs(x - s)).max(0.0), (o + secs(y - s)).min(win_dur)));
            }
        }
        out
    };
    let mut g = vec![
        format!("{cat}concat=n={n_in}:v=1:a=0[vc]"),
        format!("[vc]bwdif=mode=send_frame:parity=tff,scale={W}:{H}:force_original_aspect_ratio=decrease,pad={W}:{H}:(ow-iw)/2:(oh-ih)/2,setsar=1,format=yuv420p,setparams=colorspace=bt709:color_primaries=bt709:color_trc=bt709:range=tv[v0]"),
    ];
    let mut cur = "v0".to_string();
    let mut still_groups: Vec<(&String, Layout, Layout, Vec<(f64, f64)>)> = Vec::new();
    for (m, still_path, still_layout) in &job.masks {
        let ranges = rel_clipped(m.start, m.end);
        if ranges.is_empty() {
            continue;
        }
        match still_groups
            .iter_mut()
            .find(|gr| gr.0 == still_path && gr.2 == m.layout)
        {
            Some(gr) => gr.3.extend(ranges),
            None => still_groups.push((still_path, *still_layout, m.layout, ranges)),
        }
    }
    let mut next_inp = n_in;
    for (si, (still_path, still_layout, layout, ranges)) in still_groups.iter().enumerate() {
        let en_expr = ranges
            .iter()
            .map(|&(a, b)| format!("between(t,{a:.4},{b:.4})"))
            .collect::<Vec<_>>()
            .join("+");
        if *layout == Layout::Overlay || *still_layout == Layout::Overlay {
            let crop = overlay_crop(Path::new(still_path), W, H);
            if crop == OverlayCrop::Empty {
                continue;
            }
            args.extend(["-i".into(), (*still_path).clone()]);
            let inp = next_inp;
            next_inp += 1;
            push_overlay_filter(
                &mut g,
                &mut cur,
                inp,
                crop,
                &format!("ov{si}"),
                &format!("m{si}"),
                Some(&en_expr),
            );
            continue;
        }
        args.extend(["-i".into(), (*still_path).clone()]);
        let inp = next_inp;
        next_inp += 1;
        let en = format!("enable='{en_expr}'");
        match layout {
            Layout::Overlay => unreachable!(),
            Layout::Full => {
                if *still_layout == Layout::Dual {
                    let (bw, bh) = (BOX.2 - BOX.0, BAND.0 - BOX.1);
                    let (fx, fy, fw, fh) = FULL_IN_BOX;
                    g.push(format!(
                        "[{inp}:v]scale={W}:{H}:out_color_matrix=bt709:out_range=tv,crop={bw}:{bh}:{}:{},split[q{si}a][q{si}b]",
                        BOX.0, BOX.1
                    ));
                    g.push(format!("[q{si}a]scale={W}:{H}[qb{si}]"));
                    g.push(format!("[q{si}b]scale={fw}:{fh}[qf{si}]"));
                    g.push(format!(
                        "[qb{si}][qf{si}]overlay={fx}:{fy},format=yuva420p,setparams=colorspace=bt709:range=tv,split[p{si}a][p{si}b]"
                    ));
                } else {
                    g.push(format!(
                        "[{inp}:v]scale={W}:{H}:out_color_matrix=bt709:out_range=tv,format=yuva420p,setparams=colorspace=bt709:range=tv,split[p{si}a][p{si}b]"
                    ));
                }
                g.push(format!("[p{si}a]crop={W}:{}:0:0[t{si}]", BAND.0));
                g.push(format!(
                    "[p{si}b]crop={W}:{}:0:{}[b{si}]",
                    H - BAND.1,
                    BAND.1
                ));
                g.push(format!(
                    "[{cur}][t{si}]overlay=0:0:format=yuv420:{en}[m{si}a]"
                ));
                g.push(format!(
                    "[m{si}a][b{si}]overlay=0:{}:format=yuv420:{en}[m{si}]",
                    BAND.1
                ));
            }
            Layout::Dual => {
                let (bw, bh) = (BOX.2 - BOX.0, BOX.3.min(BAND.0) - BOX.1);
                let (fx, fy, fw, fh) = FULL_IN_BOX;
                let src = if *still_layout == Layout::Dual {
                    format!(
                        "scale={W}:{H}:out_color_matrix=bt709:out_range=tv,crop={bw}:{bh}:{}:{}",
                        BOX.0, BOX.1
                    )
                } else {
                    format!(
                        "scale={W}:{H}:out_color_matrix=bt709:out_range=tv,crop={fw}:{fh}:{fx}:{fy},scale={bw}:{bh}"
                    )
                };
                g.push(format!(
                    "[{inp}:v]{src},format=yuva420p,setparams=colorspace=bt709:range=tv[d{si}]"
                ));
                g.push(format!(
                    "[{cur}][d{si}]overlay={}:{}:format=yuv420:{en}[m{si}]",
                    BOX.0, BOX.1
                ));
            }
        }
        cur = format!("m{si}");
    }
    for (bi, (img, ranges)) in job.bars.iter().enumerate() {
        let mut clipped = Vec::new();
        for &(a, b) in ranges {
            clipped.extend(rel_clipped(a, b));
        }
        if clipped.is_empty() {
            continue;
        }
        if !Path::new(img).is_file() {
            return Err(format!("找不到 BAR 圖：{img}"));
        }
        let crop = overlay_crop(Path::new(img), W, H);
        if crop == OverlayCrop::Empty {
            continue;
        }
        args.extend(["-i".into(), img.clone()]);
        let inp = next_inp;
        next_inp += 1;
        let en = clipped
            .iter()
            .map(|&(a, b)| format!("between(t,{a:.4},{b:.4})"))
            .collect::<Vec<_>>()
            .join("+");
        push_overlay_filter(
            &mut g,
            &mut cur,
            inp,
            crop,
            &format!("bar{bi}"),
            &format!("bo{bi}"),
            Some(&en),
        );
    }
    for (wi, p) in job.watermarks.iter().enumerate() {
        if !Path::new(p).is_file() {
            return Err(format!("找不到水印：{p}"));
        }
        let crop = overlay_crop(Path::new(p), W, H);
        if crop == OverlayCrop::Empty {
            continue;
        }
        args.extend(["-i".into(), p.clone()]);
        let inp = next_inp;
        next_inp += 1;
        push_overlay_filter(
            &mut g,
            &mut cur,
            inp,
            crop,
            &format!("wm{wi}"),
            &format!("wmo{wi}"),
            None,
        );
    }
    g.push(format!("[{cur}]null[vout]"));
    std::fs::write(script_path, g.join(";\n")).map_err(|e| e.to_string())?;
    let frames = to_frame.saturating_sub(from_frame);
    args.extend([
        "-filter_complex_script".into(),
        script_path.display().to_string(),
        "-map".into(),
        "[vout]".into(),
        "-an".into(),
        "-frames:v".into(),
        frames.to_string(),
    ]);
    args.extend(video_args.iter().cloned());
    args.extend(["-progress".into(), "pipe:1".into(), "-nostats".into()]);
    args.push(out_path.display().to_string());
    run_ffmpeg(shared, ffmpeg, &args, win_dur.max(0.5), false, &mut |_| {})
}

struct PatchDirGuard(PathBuf);
impl Drop for PatchDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 僅遮罩異動時的局部 GOP 聰明重出：`Ok(true)` 表示已直接完成；`Ok(false)` 表示不適用，改走整段重編
fn try_smart_mask_render(
    app: &AppHandle,
    shared: &Shared,
    ffprobe: &Path,
    ffmpeg: &Path,
    job: &RenderJob,
    prev_fp: &str,
) -> Result<bool, String> {
    if !job.out.is_file() {
        return Ok(false);
    }
    let Some((old_fp_masks, _)) = mask_patch::only_masks_changed(prev_fp, &job.fingerprint) else {
        return Ok(false);
    };
    let mut old_seg = Vec::with_capacity(old_fp_masks.len());
    for m in &old_fp_masks {
        let (Some(s), Some(e)) = (
            anchor_to_seg_frame(&m.start_anchor, &job.files, &job.pieces),
            anchor_to_seg_frame(&m.end_anchor, &job.files, &job.pieces),
        ) else {
            return Ok(false);
        };
        if e > s {
            old_seg.push((s, e, m.layout, m.still_path.clone()));
        }
    }
    let mut new_seg = Vec::with_capacity(job.masks.len());
    for (m, still_path, _) in &job.masks {
        let mut acc = 0u64;
        for &(ps, pe) in &job.pieces {
            let x = m.start.max(ps);
            let y = m.end.min(pe);
            if y > x {
                new_seg.push((
                    acc + (x - ps) as u64,
                    acc + (y - ps) as u64,
                    m.layout,
                    still_path.clone(),
                ));
            }
            acc += pe.saturating_sub(ps) as u64;
        }
    }
    let dirty = mask_patch::mask_diff_ranges(&old_seg, &new_seg);
    if dirty.is_empty() {
        return Ok(false);
    }
    let out_str = job.out.display().to_string();
    let info = probe_stream(ffprobe, &out_str)?;
    let expected_frames: u64 = job
        .pieces
        .iter()
        .map(|&(s, e)| e.saturating_sub(s) as u64)
        .sum();
    if info.codec != "h264"
        || info.width != W
        || info.height != H
        || info.pix_fmt != "yuv420p"
        || info.extradata_hash.is_empty()
        || info.frames.abs_diff(expected_frames) > SMART_PATCH_FRAME_TOLERANCE
    {
        return Ok(false);
    }
    let kf_out = command(ffprobe)
        .args(mask_patch::keyframe_probe_all_args(&out_str))
        .output()
        .map_err(|e| format!("無法執行 ffprobe：{e}"))?;
    if !kf_out.status.success() {
        return Ok(false);
    }
    let Some(keyframes) = smart_render::parse_keyframes(
        &String::from_utf8_lossy(&kf_out.stdout),
        &info.time_base,
        smart_render::SMART_FPS_NTSC,
    ) else {
        return Ok(false);
    };
    let Some(parts) = mask_patch::plan_patch(info.frames, &keyframes, &dirty) else {
        return Ok(false);
    };

    let t0 = Instant::now();
    let patch_dir = job.work.join(format!("patch_{}", job.n));
    let _ = std::fs::remove_dir_all(&patch_dir);
    std::fs::create_dir_all(&patch_dir).map_err(|e| format!("無法建立暫存資料夾：{e}"))?;
    let _guard = PatchDirGuard(patch_dir.clone());

    let mut cut_set: Vec<u64> = Vec::new();
    for p in &parts {
        let (a, b) = match *p {
            PatchPart::Copy { from, to } | PatchPart::Reencode { from, to } => (from, to),
        };
        if a > 0 && a < info.frames {
            cut_set.push(a);
        }
        if b > 0 && b < info.frames {
            cut_set.push(b);
        }
    }
    cut_set.sort_unstable();
    cut_set.dedup();
    let pattern = patch_dir.join("s_%d.mp4");
    run_ffmpeg(
        shared,
        ffmpeg,
        &smart_render::split_args(&out_str, &cut_set, &pattern.display().to_string()),
        job.duration(),
        false,
        &mut |p| {
            shared
                .renders
                .lock()
                .unwrap()
                .insert(job.n, Render::Rendering(p * 0.4));
            shared.publish(app);
        },
    )?;

    let mut nvenc_args = smart_nvenc_args(&info, smart_render::SMART_FPS_NTSC);
    let x264_args = smart_x264_args(&info, smart_render::SMART_FPS_NTSC);
    let mut entries: Vec<smart_render::ListEntry> = Vec::with_capacity(parts.len());
    let (mut copy_frames, mut reenc_frames) = (0u64, 0u64);
    for (idx, part) in parts.iter().enumerate() {
        let (slice_path, slice_frames, slice_start) = match *part {
            PatchPart::Copy { from, to } => {
                let p = patch_dir.join(format!("s_{idx}.mp4"));
                let got = probe_stream(ffprobe, &p.display().to_string())?;
                if got.frames != to - from || got.extradata_hash != info.extradata_hash {
                    return Err(format!(
                        "直拷切片 s_{idx} 格數或檔頭不符（{} 格，應 {} 格）",
                        got.frames,
                        to - from
                    ));
                }
                copy_frames += to - from;
                (p, to - from, got.start)
            }
            PatchPart::Reencode { from, to } => {
                let p = patch_dir.join(format!("r_{idx}.mp4"));
                let script = patch_dir.join(format!("r_{idx}.filter.txt"));
                let try_enc = |enc: &[String]| -> Result<(), String> {
                    render_segment_window(shared, ffmpeg, job, (from, to), enc, &script, &p)
                };
                if try_enc(&nvenc_args).is_err() {
                    if shared.stopped() {
                        return Err("已停止".into());
                    }
                    try_enc(&x264_args)?;
                    nvenc_args = x264_args.clone();
                }
                let got = probe_stream(ffprobe, &p.display().to_string())?;
                if got.frames != to - from
                    || !smart_render::is_run_compatible(&got, &info, smart_render::SMART_FPS_NTSC)
                {
                    return Err(format!(
                        "重編切片 r_{idx} 規格不相容（{} 格，應 {} 格，{} {}x{} {} bf={}）",
                        got.frames,
                        to - from,
                        got.codec,
                        got.width,
                        got.height,
                        got.profile,
                        got.has_b_frames
                    ));
                }
                reenc_frames += to - from;
                (p, to - from, got.start)
            }
        };
        entries.push(smart_render::ListEntry {
            path: slice_path.display().to_string(),
            frames: slice_frames,
            start: slice_start,
        });
        shared.renders.lock().unwrap().insert(
            job.n,
            Render::Rendering(0.4 + 0.45 * ((idx + 1) as f64 / parts.len() as f64)),
        );
        shared.publish(app);
    }

    let list_path = patch_dir.join("vlist.txt");
    std::fs::write(
        &list_path,
        smart_render::concat_list(&entries, smart_render::SMART_FPS_NTSC),
    )
    .map_err(|e| e.to_string())?;
    let tmp = job.out.with_extension("part.mp4");
    let mux_args = vec![
        "-hide_banner".into(),
        "-y".into(),
        "-copyts".into(),
        "-loglevel".into(),
        "error".into(),
        "-f".into(),
        "concat".into(),
        "-safe".into(),
        "0".into(),
        "-i".into(),
        list_path.display().to_string(),
        "-i".into(),
        out_str,
        "-map".into(),
        "0:v:0".into(),
        "-map".into(),
        "1:a:0".into(),
        "-c:v".into(),
        "copy".into(),
        "-c:a".into(),
        "copy".into(),
        "-movflags".into(),
        "+faststart".into(),
        "-progress".into(),
        "pipe:1".into(),
        "-nostats".into(),
        tmp.display().to_string(),
    ];
    run_ffmpeg(shared, ffmpeg, &mux_args, job.duration(), false, &mut |p| {
        shared
            .renders
            .lock()
            .unwrap()
            .insert(job.n, Render::Rendering(0.85 + 0.15 * p));
        shared.publish(app);
    })?;
    verify_length(ffprobe, &tmp, job.duration())?;
    finish_temp_render(&tmp, &job.out, Ok(()))?;
    shared.log(
        app,
        format!(
            "第 {} 段局部聰明重出完成（重編 {:.1} 秒／直拷 {:.1} 秒，耗時 {:.1} 秒）",
            job.n,
            secs(reenc_frames as usize),
            secs(copy_frames as usize),
            t0.elapsed().as_secs_f64()
        ),
    );
    Ok(true)
}

pub(super) fn run_with_fallback(
    shared: &Shared,
    nvenc: &[&str],
    x264: &[&str],
    mut run: impl FnMut(&[&str], &str) -> Result<(), String>,
    on_x264: impl FnOnce(&str),
) -> Result<(), String> {
    let ac = preferred_audio_codec();
    run(nvenc, ac)
        .or_else(|e| {
            if shared.stopped() || ac == "aac" {
                return Err(e);
            }
            run(nvenc, "aac")
        })
        .or_else(|e| {
            if shared.stopped() {
                return Err(e);
            }
            on_x264(&e);
            run(x264, "aac")
        })
}

/// 跑一支 ffmpeg（停止鍵砍得到；`is_all` 必須明確傳入，不可從 `all_progress` 推測以免誤殺平行段／串接），進度每半秒回報一次
pub(super) fn run_ffmpeg(
    shared: &Shared,
    ffmpeg: &Path,
    args: &[String],
    total: f64,
    is_all: bool,
    on_progress: &mut dyn FnMut(f64),
) -> Result<(), String> {
    let mut child = command(ffmpeg)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("無法執行 ffmpeg：{e}"))?;
    let stdout = child.stdout.take().unwrap();
    let err_tail = collect_tail(child.stderr.take().unwrap());
    let child_id = shared.register_render_child(child, is_all);
    let mut last = Instant::now();
    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
        if let Some(t) = video::parse_progress_line(&line) {
            if last.elapsed() > Duration::from_millis(500) && total > 0.0 {
                last = Instant::now();
                on_progress((t / total).clamp(0.0, 1.0));
            }
        }
    }
    let status = shared.take_render_child(child_id).map(|mut c| c.wait());
    match status {
        Some(Ok(s)) if s.success() => Ok(()),
        _ => Err(err_tail.join().unwrap_or_default()),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OverlayCrop {
    Empty,
    Full,
    Rect(u32, u32, u32, u32),
}

fn overlay_crop(path: &Path, target_w: u32, target_h: u32) -> OverlayCrop {
    let Ok(img) = image::open(path) else {
        return OverlayCrop::Full;
    };
    let rgba = if img.width() == target_w && img.height() == target_h {
        img.to_rgba8()
    } else {
        img.resize_exact(target_w, target_h, image::imageops::FilterType::Triangle)
            .to_rgba8()
    };
    overlay_crop_rgba(&rgba)
}

pub(super) fn overlay_crop_rgba(rgba: &image::RgbaImage) -> OverlayCrop {
    let (w, h) = rgba.dimensions();
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (w, h, 0u32, 0u32);
    let mut found = false;
    for (x, y, px) in rgba.enumerate_pixels() {
        if px[3] > 0 {
            found = true;
            min_x = min_x.min(x);
            max_x = max_x.max(x);
            min_y = min_y.min(y);
            max_y = max_y.max(y);
        }
    }
    if !found {
        return OverlayCrop::Empty;
    }
    // yuv420 色度以 2×2 為單位：座標往外對齊偶數，不切掉任何邊緣像素
    let x0 = min_x & !1;
    let y0 = min_y & !1;
    let x1 = ((max_x + 2) & !1).min(w);
    let y1 = ((max_y + 2) & !1).min(h);
    let bw = x1.saturating_sub(x0);
    let bh = y1.saturating_sub(y0);
    if bw == 0 || bh == 0 {
        return OverlayCrop::Empty;
    }
    // 非透明區域已超過 75% 就直接疊整張，省掉 crop
    if u64::from(bw) * u64::from(bh) * 4 >= u64::from(w) * u64::from(h) * 3 {
        OverlayCrop::Full
    } else {
        OverlayCrop::Rect(x0, y0, bw, bh)
    }
}
