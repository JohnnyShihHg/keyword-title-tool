//! 單段串接（YT／promo）與全集合成（promo＋閃白或無損直拷）。

use super::render::{preferred_audio_codec, run_ffmpeg, run_with_fallback};
use super::smart::{fast_copy_plan, probe_stream, smart_nvenc_args, smart_render, smart_x264_args};
use super::{
    file_mtime_secs, finish_temp_render, marker_matches, AutocutConfig, Chain, Done, Render, Shared,
};
use crate::video::{command, probe_sync};
use keyword_title_core::autocut::{tc, H, W};
use keyword_title_core::smart_render;
use keyword_title_core::video::{self, Clip, Encoder, Join, RenderSpec};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tauri::{AppHandle, Emitter};

/// 串接成品：`成品資料夾\上傳\1020-3.mp4`（沒有日期時 `第3段.mp4`），放子資料夾避免被當成側錄檔
pub(super) fn chain_out(cfg: &AutocutConfig, n: usize) -> PathBuf {
    let name = if cfg.date_tag.trim().is_empty() {
        format!("第{n}段.mp4")
    } else {
        format!("{}-{n}.mp4", video::sanitize_file_name(cfg.date_tag.trim()))
    };
    Path::new(&cfg.output_dir).join("上傳").join(name)
}

pub(super) fn chain_marker(cfg: &AutocutConfig, n: usize) -> PathBuf {
    Path::new(&cfg.output_dir)
        .join(".autocut")
        .join(format!("第{n}段.chain.done"))
}

struct ChainTarget<'a> {
    n: usize,
    chain: &'a Chain,
    seg_out: &'a str,
    out: &'a Path,
}

/// 第 n 段正片後面接 YT／promo，輸出上傳用的成品
pub(super) fn run_chain(
    app: &AppHandle,
    shared: &Arc<Shared>,
    ffmpeg: &Path,
    ffprobe: &Path,
    cfg: &AutocutConfig,
    n: usize,
) {
    let Some((chain, seg_out, fp)) = shared.chain_ready(n) else {
        shared.chain_renders.lock().unwrap().remove(&n);
        shared.publish(app);
        return;
    };
    let out = chain_out(cfg, n);
    if marker_matches(&out, &chain_marker(cfg, n), &fp) {
        shared.chain_renders.lock().unwrap().insert(
            n,
            Render::Done {
                output: out.display().to_string(),
                fingerprint: fp,
            },
        );
        shared.publish(app);
        return;
    }
    shared
        .chain_renders
        .lock()
        .unwrap()
        .insert(n, Render::Rendering(0.0));
    shared.publish(app);
    let videos = (!chain.videos.is_empty()).then(|| {
        if chain.videos.len() == 1 {
            "影片".to_string()
        } else {
            format!("影片 {} 支", chain.videos.len())
        }
    });
    let promo = (chain.promo != 0).then(|| format!("promo {} 秒", chain.promo));
    let what = [videos, promo]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("＋");
    let target = ChainTarget {
        n,
        chain: &chain,
        seg_out: &seg_out,
        out: &out,
    };
    let r = shared.stage(app, &format!("串接第 {n} 段（{what}）"), || {
        render_chain(app, shared, ffmpeg, ffprobe, cfg, &target)
    });
    match r {
        Ok(()) => {
            if let Err(e) = std::fs::write(chain_marker(cfg, n), &fp) {
                shared.log(
                    app,
                    format!("★ 第 {n} 段的串接紀錄寫不進去（下次可能會重接）：{e}"),
                );
            }
            let output = out.display().to_string();
            shared.chain_renders.lock().unwrap().insert(
                n,
                Render::Done {
                    output: output.clone(),
                    fingerprint: fp,
                },
            );
            shared.log(app, format!("第 {n} 段串接完成：{output}"));
            let _ = app.emit(
                "autocut-done",
                Done {
                    n,
                    path: output,
                    chain: true,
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
            shared.log(app, format!("★ 第 {n} 段串接失敗：{e}"));
            shared
                .chain_renders
                .lock()
                .unwrap()
                .insert(n, Render::Failed(e));
            shared.write_report_now();
        }
    }
    shared.publish(app);
    if !shared.stopped() {
        shared.queue_chain(n, false);
    }
}

pub(super) fn clip_of(
    ffprobe: &Path,
    path: &str,
    label: &str,
    join: Join,
    start: Option<f64>,
    end: Option<f64>,
) -> Result<Clip, String> {
    if !Path::new(path).is_file() {
        return Err(format!("找不到「{label}」的檔案：{path}"));
    }
    let info = probe_sync(ffprobe, path)?;
    Ok(Clip {
        path: path.to_string(),
        duration: info.duration,
        has_audio: info.has_audio,
        start,
        end,
        join,
        signature: Some(info.copy_signature),
        label: Some(label.to_string()),
        gain_db: 0.0,
    })
}

fn promo_path(cfg: &AutocutConfig, secs: u32) -> Result<&str, String> {
    let p = if secs == 20 {
        &cfg.promo_20
    } else {
        &cfg.promo_45
    };
    if p.trim().is_empty() {
        return Err(format!("設定頁還沒指定 {secs} 秒 promo 的檔案"));
    }
    Ok(p)
}

/// promo 先轉成跟正片一樣的規格（存在 .autocut，promo 檔沒換就只轉一次），只接 promo 時就能直接複製串接
fn promo_like(
    app: &AppHandle,
    shared: &Arc<Shared>,
    ffmpeg: &Path,
    ffprobe: &Path,
    cfg: &AutocutConfig,
    secs: u32,
    seg: &Clip,
) -> Result<String, String> {
    let configured = promo_path(cfg, secs)?;
    let resolved = crate::video::resolve_promo_variant(
        ffprobe,
        None,
        configured,
        seg.signature.as_deref(),
        keyword_title_core::smart_render::SMART_FPS_NTSC,
    )?;
    if resolved.switched {
        let name = Path::new(&resolved.path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&resolved.path);
        shared.log(app, format!("promo {secs} 秒依正片規格自動改用：{name}"));
    }
    let src = resolved.path.as_str();
    let info = resolved.info;
    let Some(want) = seg.signature.as_deref() else {
        return Ok(src.to_string());
    };
    let seg_stream = probe_stream(ffprobe, &seg.path).ok();
    let stream_matches_seg =
        |promo_path: &str, seg_st: Option<&smart_render::StreamInfo>| -> bool {
            let Some(s) = seg_st else {
                return true;
            };
            let Ok(p) = probe_stream(ffprobe, promo_path) else {
                return false;
            };
            !s.extradata_hash.is_empty()
                && p.extradata_hash == s.extradata_hash
                && !s.time_base.is_empty()
                && p.time_base == s.time_base
                && p.has_b_frames == s.has_b_frames
                && p.color_space == s.color_space
                && p.color_range == s.color_range
        };
    if want == info.copy_signature && stream_matches_seg(src, seg_stream.as_ref()) {
        return Ok(src.to_string());
    }
    let spec_of = |p: &Path| {
        probe_sync(ffprobe, &p.display().to_string())
            .map(|i| i.copy_signature)
            .unwrap_or_default()
    };
    let target_stream = seg_stream.clone().unwrap_or_else(|| {
        let profile = want.split('|').nth(1).unwrap_or("Main").to_string();
        smart_render::StreamInfo {
            codec: "h264".into(),
            profile,
            width: W,
            height: H,
            pix_fmt: "yuv420p".into(),
            frame_rate: smart_render::SMART_FPS_NTSC.into(),
            color_space: "bt709".into(),
            color_range: "tv".into(),
            has_b_frames: 0,
            ..Default::default()
        }
    });
    let cs_tag = if target_stream.color_space.is_empty() {
        "none"
    } else {
        target_stream.color_space.as_str()
    };
    let dst = Path::new(&cfg.output_dir).join(".autocut").join(format!(
        "promo{secs}-v2-{}-bf{}-{cs_tag}.mp4",
        want.bytes().map(u64::from).sum::<u64>(),
        target_stream.has_b_frames
    ));
    let tag = dst.with_extension("src.txt");
    let mtime = file_mtime_secs(Path::new(src));
    let stamp = format!("{src}\n{mtime}");
    let dst_str = dst.display().to_string();
    if marker_matches(&dst, &tag, &stamp) {
        let got = spec_of(&dst);
        if got == want && stream_matches_seg(&dst_str, seg_stream.as_ref()) {
            return Ok(dst_str);
        }
        shared.log(
            app,
            format!("之前轉好的 promo {secs} 秒規格跟正片不同（{got} ≠ {want} 或檔頭不符），重轉"),
        );
    }
    let tmp = dst.with_extension("part.mp4");
    let vf = if target_stream.color_space == "bt709" {
        "scale=1920:1080:force_original_aspect_ratio=decrease:out_color_matrix=bt709:out_range=tv,pad=1920:1080:(ow-iw)/2:(oh-ih)/2,setsar=1,fps=30000/1001,format=yuv420p,setparams=colorspace=bt709:color_primaries=bt709:color_trc=bt709:range=tv"
    } else {
        "scale=1920:1080:force_original_aspect_ratio=decrease,pad=1920:1080:(ow-iw)/2:(oh-ih)/2,setsar=1,fps=30000/1001,format=yuv420p"
    };
    let base: Vec<String> = [
        "-hide_banner",
        "-y",
        "-loglevel",
        "error",
        "-i",
        src,
        "-vf",
        vf,
    ]
    .map(String::from)
    .to_vec();
    let nvenc_vec = smart_nvenc_args(&target_stream, smart_render::SMART_FPS_NTSC);
    let x264_vec = smart_x264_args(&target_stream, smart_render::SMART_FPS_NTSC);
    let nvenc_refs: Vec<&str> = nvenc_vec.iter().map(String::as_str).collect();
    let x264_refs: Vec<&str> = x264_vec.iter().map(String::as_str).collect();
    let tail_for = |audio_codec: &str| -> Vec<String> {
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
        .map(String::from)
        .to_vec()
    };
    let r = shared.stage(
        app,
        &format!("promo {secs} 秒轉成正片規格（只做一次）"),
        || {
            run_with_fallback(
                shared,
                &nvenc_refs,
                &x264_refs,
                |enc, audio_codec| {
                    let mut a = base.clone();
                    a.extend(enc.iter().map(|s| s.to_string()));
                    a.extend(tail_for(audio_codec));
                    a.push(tmp.display().to_string());
                    run_ffmpeg(shared, ffmpeg, &a, info.duration, false, &mut |_| {})
                },
                |e| {
                    shared.log(
                        app,
                        format!(
                            "promo {secs} 秒用顯卡轉檔失敗，改用 CPU：{}",
                            e.lines().last().unwrap_or("")
                        ),
                    );
                },
            )
        },
    );
    if let Err(e) = r {
        let _ = std::fs::remove_file(&tmp);
        shared.log(
            app,
            format!("★ promo 轉檔失敗，這段串接改成整段重新編碼（比較慢）：{e}"),
        );
        return Ok(src.to_string());
    }
    let got = spec_of(&tmp);
    let tmp_str = tmp.display().to_string();
    if got != want || !stream_matches_seg(&tmp_str, seg_stream.as_ref()) {
        let _ = std::fs::remove_file(&tmp);
        shared.log(
            app,
            format!(
                "★ promo {secs} 秒轉完規格還是跟正片不同（{got} ≠ {want} 或檔頭不符），這段串接改成整段重新編碼（比較慢）"
            ),
        );
        return Ok(src.to_string());
    }
    std::fs::rename(&tmp, &dst).map_err(|e| e.to_string())?;
    if let Err(e) = std::fs::write(&tag, stamp) {
        shared.log(
            app,
            format!("★ promo {secs} 秒的轉檔紀錄寫不進去（下次會再轉一次）：{e}"),
        );
    }
    Ok(dst_str)
}

fn render_chain(
    app: &AppHandle,
    shared: &Arc<Shared>,
    ffmpeg: &Path,
    ffprobe: &Path,
    cfg: &AutocutConfig,
    target: &ChainTarget<'_>,
) -> Result<(), String> {
    let n = target.n;
    let chain = target.chain;
    let mut clips = vec![clip_of(
        ffprobe,
        target.seg_out,
        &format!("第 {n} 段"),
        Join::Cut,
        None,
        None,
    )?];
    for (i, v) in chain.videos.iter().enumerate() {
        let label = if chain.videos.len() == 1 {
            "影片".to_string()
        } else {
            format!("影片 {}", i + 1)
        };
        clips.push(clip_of(
            ffprobe,
            &v.path,
            &label,
            if v.flash { Join::Flash } else { Join::Cut },
            v.start,
            v.end,
        )?);
    }
    if chain.promo != 0 {
        let p = promo_like(app, shared, ffmpeg, ffprobe, cfg, chain.promo, &clips[0])?;
        clips.push(clip_of(
            ffprobe,
            &p,
            &format!("Promo {} 秒", chain.promo),
            Join::Cut,
            None,
            None,
        )?);
    }
    let dir = target.out.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).map_err(|e| format!("無法建立 {}：{e}", dir.display()))?;
    let tmp = target.out.with_extension("part.mp4");
    let spec = RenderSpec {
        clips,
        transition: cfg.transition,
        width: W,
        height: H,
        fps: "30000/1001".into(),
        encoder: cfg.encoder.unwrap_or(Encoder::X264),
        output: tmp.display().to_string(),
        force_standard: false,
    };
    let list = Path::new(&cfg.output_dir)
        .join(".autocut")
        .join(format!("第{n}段.chain.txt"));
    let r = render_spec(
        app,
        shared,
        (ffmpeg, ffprobe),
        spec,
        &list,
        false,
        &mut |p| {
            shared
                .chain_renders
                .lock()
                .unwrap()
                .insert(n, Render::Rendering(p));
        },
    );
    finish_temp_render(&tmp, target.out, r)
}

fn render_spec(
    app: &AppHandle,
    shared: &Arc<Shared>,
    (ffmpeg, ffprobe): (&Path, &Path),
    mut spec: RenderSpec,
    list: &Path,
    is_all: bool,
    on_progress: &mut dyn FnMut(f64),
) -> Result<(), String> {
    let total = video::output_duration(&spec);
    let mut progress = |p: f64| {
        on_progress(p);
        shared.publish(app);
    };
    if video::can_copy_video(&spec) {
        if let Some((entries, copy_fps)) = fast_copy_plan(ffprobe, &spec) {
            std::fs::write(list, smart_render::concat_list(&entries, &copy_fps))
                .map_err(|e| e.to_string())?;
            let r = run_ffmpeg(
                shared,
                ffmpeg,
                &video::build_copy_args(&spec, &list.display().to_string()),
                total,
                is_all,
                &mut progress,
            );
            let _ = std::fs::remove_file(list);
            return r;
        }
    }
    let work = list.with_extension("smart");
    let smart = smart_render(
        &|m| shared.log(app, m),
        shared,
        (ffmpeg, ffprobe),
        &spec,
        &work,
        is_all,
        &mut progress,
    );
    let _ = std::fs::remove_dir_all(&work);
    match smart {
        Ok(true) => return Ok(()),
        Ok(false) => {}
        Err(e) if shared.stopped() || shared.all_cancel.load(Ordering::SeqCst) => return Err(e),
        Err(e) => {
            let _ = std::fs::remove_file(&spec.output);
            shared.log(
                app,
                format!(
                    "只重編閃白附近的做法失敗，改成整支重新編碼（比較慢）：{}",
                    e.lines().last().unwrap_or("")
                ),
            );
            progress(0.0);
        }
    }
    let run_full = |s: &RenderSpec, progress: &mut dyn FnMut(f64)| -> Result<(), String> {
        let ac = preferred_audio_codec();
        let args = video::build_render_args_with_audio(s, ac)?;
        match run_ffmpeg(shared, ffmpeg, &args, total, is_all, progress) {
            Err(e)
                if ac != "aac"
                    && !shared.stopped()
                    && !shared.all_cancel.load(Ordering::SeqCst) =>
            {
                let fallback = video::build_render_args(s)?;
                run_ffmpeg(shared, ffmpeg, &fallback, total, is_all, progress).map_err(|_| e)
            }
            r => r,
        }
    };
    match run_full(&spec, &mut progress) {
        // 使用者按停止砍掉的不是編碼失敗，不改用 CPU 重跑
        Err(e)
            if spec.encoder != Encoder::X264
                && !shared.stopped()
                && !shared.all_cancel.load(Ordering::SeqCst) =>
        {
            shared.log(
                app,
                format!(
                    "{} 編碼失敗，改用 CPU：{}",
                    spec.encoder.label(),
                    e.lines().last().unwrap_or("")
                ),
            );
            spec.encoder = Encoder::X264;
            run_full(&spec, &mut progress)
        }
        r => r,
    }
}

pub(super) fn maybe_concat_all(
    app: &AppHandle,
    shared: &Arc<Shared>,
    ffmpeg: &Path,
    ffprobe: &Path,
    cfg: &AutocutConfig,
) {
    let plan = shared.plan.lock().unwrap().clone();
    let renders = shared.renders.lock().unwrap().clone();
    if plan.is_empty() {
        return;
    }
    let mut clips = Vec::new();
    let mut fps = Vec::new();
    for p in &plan {
        match (renders.get(&p.n), &p.job) {
            (
                Some(Render::Done {
                    output,
                    fingerprint,
                }),
                Some(job),
            ) if &job.fingerprint == fingerprint => {
                clips.push((p.n, PathBuf::from(output)));
                fps.push(fingerprint.clone());
            }
            _ => return,
        }
    }
    let out = Path::new(&cfg.output_dir).join("全集.mp4");
    let marker = Path::new(&cfg.output_dir)
        .join(".autocut")
        .join("全集.done");
    let with_promo = !cfg.promo_20.trim().is_empty() || !cfg.promo_45.trim().is_empty();
    let mut fp = fps.join("\n---\n");
    if with_promo {
        fp.push_str(&format!(
            "\n---\n{}\n{}\n{}",
            cfg.promo_20, cfg.promo_45, cfg.transition
        ));
    }
    if marker_matches(&out, &marker, &fp) {
        *shared.all.lock().unwrap() = Some(out.display().to_string());
        shared.publish(app);
        return;
    }
    shared.all_cancel.store(false, Ordering::SeqCst);
    let ok = if with_promo {
        shared.stage(
            app,
            "合成全集（promo、閃白，重新編碼）",
            || render_all(app, shared, ffmpeg, ffprobe, cfg, &clips, &out),
        )
    } else {
        shared.stage(app, "合成全集（直接接，不重新編碼）", || {
            concat_all(app, shared, ffmpeg, ffprobe, cfg, &clips, &out)
        })
    };
    *shared.all_progress.lock().unwrap() = None;
    match ok {
        Ok(chapters) => {
            if let Err(e) = std::fs::write(&marker, fp) {
                shared.log(
                    app,
                    format!("★ 全集的出片紀錄寫不進去（下次可能會重出）：{e}"),
                );
            }
            let path = out.display().to_string();
            *shared.all.lock().unwrap() = Some(path.clone());
            shared.log(app, format!("全集完成：{path}"));
            let _ = app.emit(
                "autocut-done",
                Done {
                    n: 0,
                    path,
                    chain: false,
                    chapters,
                },
            );
        }
        Err(_) if shared.all_cancel.swap(false, Ordering::SeqCst) => {
            let _ = std::fs::remove_file(out.with_extension("part.mp4"));
            shared.log(
                app,
                "已停止合成全集（監看、出片照常；要合成時按「合成全集」）",
            );
        }
        Err(e) => {
            let e = if shared.stopped() {
                "已停止".to_string()
            } else {
                e
            };
            shared.log(app, format!("★ 合成全集失敗：{e}"));
        }
    }
    shared.publish(app);
}

fn render_all(
    app: &AppHandle,
    shared: &Arc<Shared>,
    ffmpeg: &Path,
    ffprobe: &Path,
    cfg: &AutocutConfig,
    segs: &[(usize, PathBuf)],
    out: &Path,
) -> Result<Vec<(usize, f64)>, String> {
    let mut clips = Vec::new();
    let mut seg_at = Vec::new();
    for (i, (n, p)) in segs.iter().enumerate() {
        seg_at.push((*n, clips.len()));
        clips.push(clip_of(
            ffprobe,
            &p.display().to_string(),
            &format!("第 {n} 段"),
            Join::Flash,
            None,
            None,
        )?);
        if i == 0 && !cfg.promo_20.trim().is_empty() {
            let p20 = promo_like(app, shared, ffmpeg, ffprobe, cfg, 20, &clips[0])?;
            clips.push(clip_of(
                ffprobe,
                &p20,
                "Promo 20 秒",
                Join::Cut,
                None,
                None,
            )?);
        }
    }
    if !cfg.promo_45.trim().is_empty() {
        let p45 = match clips.first() {
            Some(first) => promo_like(app, shared, ffmpeg, ffprobe, cfg, 45, first)?,
            None => cfg.promo_45.clone(),
        };
        clips.push(clip_of(
            ffprobe,
            &p45,
            "Promo 45 秒",
            Join::Cut,
            None,
            None,
        )?);
    }
    let tmp = out.with_extension("part.mp4");
    *shared.all_progress.lock().unwrap() = Some(0.0);
    let spec = RenderSpec {
        clips,
        transition: cfg.transition,
        width: W,
        height: H,
        fps: "30000/1001".into(),
        encoder: cfg.encoder.unwrap_or(Encoder::X264),
        output: tmp.display().to_string(),
        force_standard: false,
    };
    let (places, _) = video::plan(&spec);
    let chapters = seg_at
        .iter()
        .map(|&(n, k)| (n, places[k].visible_at))
        .collect();
    let list = Path::new(&cfg.output_dir)
        .join(".autocut")
        .join("全集.list.txt");
    let r = render_spec(
        app,
        shared,
        (ffmpeg, ffprobe),
        spec,
        &list,
        true,
        &mut |p| {
            *shared.all_progress.lock().unwrap() = Some(p);
        },
    );
    finish_temp_render(&tmp, out, r)?;
    Ok(chapters)
}

/// 成品長度跟段落長度差不到 1 秒才算成功
pub(super) fn verify_length(ffprobe: &Path, out: &Path, expected: f64) -> Result<(), String> {
    let o = command(ffprobe)
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "csv=p=0",
        ])
        .arg(out)
        .output()
        .map_err(|e| e.to_string())?;
    let d: f64 = String::from_utf8_lossy(&o.stdout)
        .trim()
        .parse()
        .map_err(|_| "讀不到成品長度".to_string())?;
    if (d - expected).abs() > 1.0 {
        return Err(format!(
            "成品長度 {} 跟段落長度 {} 不符",
            tc(d),
            tc(expected)
        ));
    }
    Ok(())
}

fn concat_all(
    app: &AppHandle,
    shared: &Arc<Shared>,
    ffmpeg: &Path,
    ffprobe: &Path,
    cfg: &AutocutConfig,
    segs: &[(usize, PathBuf)],
    out: &Path,
) -> Result<Vec<(usize, f64)>, String> {
    let mut clips = Vec::with_capacity(segs.len());
    let mut seg_at = Vec::with_capacity(segs.len());
    for (n, p) in segs {
        seg_at.push((*n, clips.len()));
        clips.push(clip_of(
            ffprobe,
            &p.display().to_string(),
            &format!("第 {n} 段"),
            Join::Cut,
            None,
            None,
        )?);
    }
    let tmp = out.with_extension("part.mp4");
    *shared.all_progress.lock().unwrap() = Some(0.0);
    let spec = RenderSpec {
        clips,
        transition: cfg.transition,
        width: W,
        height: H,
        fps: "30000/1001".into(),
        encoder: cfg.encoder.unwrap_or(Encoder::X264),
        output: tmp.display().to_string(),
        force_standard: false,
    };
    let (places, _) = video::plan(&spec);
    let chapters = seg_at
        .iter()
        .map(|&(n, k)| (n, places[k].visible_at))
        .collect();
    let list = Path::new(&cfg.output_dir)
        .join(".autocut")
        .join("全集.list.txt");
    let r = render_spec(
        app,
        shared,
        (ffmpeg, ffprobe),
        spec,
        &list,
        true,
        &mut |p| {
            *shared.all_progress.lock().unwrap() = Some(p);
        },
    );
    finish_temp_render(&tmp, out, r)?;
    Ok(chapters)
}
