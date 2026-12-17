//! 出片工作者執行緒池、段落去交錯／遮蓋／壓 BAR／水印渲染、ffmpeg 進度與硬體偵測。

use super::chain_all::{run_chain, verify_length};
use super::{
    finish_temp_render, AutocutConfig, Done, Job, Render, RenderJob, Shared, MAX_RENDER_WORKERS,
    MIN_THREADS_FOR_PARALLEL,
};
use crate::video::{collect_tail, command};
use keyword_title_core::autocut::plan::MaskSeg;
use keyword_title_core::autocut::{image, secs, Layout, BAND, BOX, FULL_IN_BOX, H, W};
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
pub(super) const SEG_NVENC: [&str; 10] = [
    "-c:v",
    "h264_nvenc",
    "-preset",
    "p2",
    "-b:v",
    "12M",
    "-pix_fmt",
    "yuv420p",
    "-r",
    "30000/1001",
];

/// NVENC 不可用時退回的 CPU 編碼參數（與 SEG_NVENC 維持相同幀率與像素格式）
pub(super) const X264_SEG_ARGS: [&str; 10] = [
    "-c:v",
    "libx264",
    "-preset",
    "veryfast",
    "-crf",
    "20",
    "-pix_fmt",
    "yuv420p",
    "-r",
    "30000/1001",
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
    shared
        .renders
        .lock()
        .unwrap()
        .insert(n, Render::Rendering(0.0));
    shared.publish(app);
    let r = shared.stage(
        app,
        &format!("輸出第 {n} 段（去交錯、遮蓋、編碼）"),
        || render_segment(app, shared, ffmpeg, job),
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
        // 去交錯後統一成 TV 範圍 bt709 yuv420p：避免 JPEG 靜圖讓 FFmpeg 走 RGB→yuvj420p（拖慢 3 倍並破壞全集直拷）
        "[vc]bwdif=mode=send_frame:parity=tff,setsar=1,format=yuv420p,setparams=colorspace=bt709:range=tv[v0]".to_string(),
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
    for (si, (still_path, still_layout, layout, ms)) in still_groups.iter().enumerate() {
        args.extend(["-i".into(), (*still_path).clone()]);
        let inp = n_in + si;
        let en = format!(
            "enable='{}'",
            ms.iter()
                .map(|m| format!("between(t,{:.4},{:.4})", rel(m.start), rel(m.end)))
                .collect::<Vec<_>>()
                .join("+")
        );
        match layout {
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
    let mut n_bar = 0;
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
        let inp = n_in + still_groups.len() + n_bar;
        n_bar += 1;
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
    let mut n_wm = 0;
    for (wi, p) in job.watermarks.iter().enumerate() {
        if !Path::new(p).is_file() {
            return Err(format!("找不到水印：{p}"));
        }
        let crop = overlay_crop(Path::new(p), W, H);
        if crop == OverlayCrop::Empty {
            continue;
        }
        args.extend(["-i".into(), p.clone()]);
        let inp = n_in + still_groups.len() + n_bar + n_wm;
        n_wm += 1;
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
