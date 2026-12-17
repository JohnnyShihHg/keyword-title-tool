//! 聰明輸出：有閃白的串接不整支重新編碼，只重新編碼閃白前後一小段，其他畫面直接複製。
//! 只做純字串處理，實際執行在 app 端。

use serde::Deserialize;

use crate::video::{
    self, audio_chain, input_args, parse_rational, secs, strings, Clip, Join, RenderSpec,
};

/// 閃白前後離關鍵格至少留這麼多秒才開始直接複製：切點時間與實際畫格可能差幾十毫秒，留 1 秒很保險
const COPY_MARGIN_SECS: f64 = 1.0;

/// 找關鍵格時只讀頭尾這麼多秒（成品每 8.3 秒一個關鍵格，30 秒內一定找得到）
pub const KEYFRAME_WINDOW_SECS: f64 = 30.0;

/// 一支素材的畫面資訊（app 用 ffprobe 讀）
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Media {
    pub frames: u64,
    /// 關鍵格是第幾格（只有頭尾附近的，由小到大）
    pub keyframes: Vec<u64>,
    pub copyable: bool,
}

/// 成品依序由這些部分組成
#[derive(Debug, Clone, PartialEq)]
pub enum Part {
    /// 第 `clip` 支素材的第 `from`～`to - 1` 格直接複製
    Copy { clip: usize, from: u64, to: u64 },
    /// 重新編碼（閃白、規格不同的素材）
    Run(Vec<RunPart>),
}

/// 重新編碼的一小段裡用到的素材範圍；`None`＝照素材原本的裁切
#[derive(Debug, Clone, PartialEq)]
pub struct RunPart {
    pub clip: usize,
    pub from: Option<u64>,
    pub to: Option<u64>,
}

/// 一格幾秒
pub fn frame_secs(fps: &str) -> Option<f64> {
    parse_rational(fps).map(|f| 1.0 / f)
}

/// 決定哪些直接複製、哪些重新編碼。沒有任何可以複製的部分就回 `None`（照原本整支重編）
pub fn plan(spec: &RenderSpec, media: &[Media]) -> Option<Vec<Part>> {
    let fd = frame_secs(&spec.fps)?;
    if media.len() != spec.clips.len() {
        return None;
    }
    let safe = spec.transition * 2.0 + COPY_MARGIN_SECS;
    let n = spec.clips.len();
    let mut parts = Vec::new();
    let mut run: Vec<RunPart> = Vec::new();
    for (c, (clip, m)) in spec.clips.iter().zip(media).enumerate() {
        let flash_in = c > 0 && clip.join == Join::Flash;
        let flash_out = c + 1 < n && spec.clips[c + 1].join == Join::Flash;
        match copy_range(clip, m, flash_in, flash_out, safe, fd) {
            Some((h, e)) => {
                if h > 0 {
                    run.push(RunPart {
                        clip: c,
                        from: None,
                        to: Some(h),
                    });
                }
                if !run.is_empty() {
                    parts.push(Part::Run(std::mem::take(&mut run)));
                }
                parts.push(Part::Copy {
                    clip: c,
                    from: h,
                    to: e,
                });
                if e < effective_end_frame(clip, m, fd) || clip.is_end_trimmed() {
                    run.push(RunPart {
                        clip: c,
                        from: Some(e),
                        to: None,
                    });
                }
            }
            None => run.push(RunPart {
                clip: c,
                from: None,
                to: None,
            }),
        }
    }
    if !run.is_empty() {
        parts.push(Part::Run(run));
    }
    parts
        .iter()
        .any(|p| matches!(p, Part::Copy { .. }))
        .then_some(parts)
}

/// 裁切尾巴的素材有效結尾格數（沒裁切時等於 `m.frames`）
fn effective_end_frame(clip: &Clip, m: &Media, fd: f64) -> u64 {
    if clip.is_end_trimmed() {
        ((clip.trim_end() / fd).floor().max(0.0) as u64).min(m.frames)
    } else {
        m.frames
    }
}

/// 這支素材可以直接複製的範圍 [h, e)
fn copy_range(
    clip: &Clip,
    m: &Media,
    flash_in: bool,
    flash_out: bool,
    safe: f64,
    fd: f64,
) -> Option<(u64, u64)> {
    if !m.copyable || clip.is_start_trimmed() || m.frames == 0 || !m.keyframes.contains(&0) {
        return None;
    }
    let end_frame = effective_end_frame(clip, m, fd);
    if end_frame == 0 {
        return None;
    }
    let h = if flash_in {
        *m.keyframes.iter().find(|&&k| k as f64 * fd >= safe)?
    } else {
        0
    };
    // 閃白接進來的、尾巴有閃白或有結尾裁切時都停在最後一個安全關鍵格，確保切點精準到格
    let e = if flash_out || flash_in || clip.is_end_trimmed() {
        *m.keyframes
            .iter()
            .rev()
            .find(|&&k| k < end_frame && (end_frame - k) as f64 * fd >= safe)?
    } else {
        end_frame
    };
    (h < e).then_some((h, e))
}

/// 重新編碼一小段的 ffmpeg 參數（只出畫面）。`run_start`：這段第一格在成品上的秒數。
pub fn run_args(
    spec: &RenderSpec,
    run: &[RunPart],
    run_start: f64,
    enc: &[String],
    output: &str,
) -> Result<Vec<String>, String> {
    let fd = frame_secs(&spec.fps).ok_or("幀率不對")?;
    let (places, _) = video::plan(spec);
    let mut clips = Vec::with_capacity(run.len());
    let mut ats = Vec::with_capacity(run.len());
    for (k, p) in run.iter().enumerate() {
        let mut c = spec.clips.get(p.clip).ok_or("素材編號不對")?.clone();
        // 切在兩格中間，四捨五入也不會多一格少一格
        if let Some(f) = p.from {
            c.start = Some((f as f64 - 0.5) * fd);
        }
        if let Some(t) = p.to {
            c.end = Some((t as f64 - 0.5) * fd);
        }
        clips.push(c);
        // 整支重編時閃白時間只寫到毫秒；先照樣取到毫秒再換算，寫到微秒，避免邊界格跳位
        ats.push(if k == 0 {
            None
        } else {
            places[p.clip].transition_at.map(|a| {
                let ms: f64 = secs(a).parse().unwrap_or(a);
                format!("{:.6}", ms - run_start)
            })
        });
    }
    let sub = RenderSpec {
        clips,
        output: output.to_string(),
        ..spec.clone()
    };
    video::render_args(&sub, &ats, false, enc)
}

/// 重編小段多做到直接複製開頭之後這麼多秒，避開調幀率濾鏡吃掉最後一格的問題
const LOOKAHEAD_SECS: f64 = 3.0;

/// 接在重編小段後面、直接複製的第一格：第 `clip` 支素材的第 `frame` 格
#[derive(Debug, Clone, PartialEq)]
pub struct RunTarget {
    pub clip: usize,
    pub frame: u64,
    pub frames: u64,
}

/// `parts[k]` 是重編小段、後面接同一支素材直接複製時，多做到直接複製開頭之後 [`LOOKAHEAD_SECS`] 秒
pub fn with_lookahead(
    spec: &RenderSpec,
    parts: &[Part],
    k: usize,
) -> (Vec<RunPart>, Option<RunTarget>) {
    let Some(Part::Run(run)) = parts.get(k) else {
        return (Vec::new(), None);
    };
    let mut run = run.clone();
    let (Some(fd), Some(Part::Copy { clip, from, to })) = (frame_secs(&spec.fps), parts.get(k + 1))
    else {
        return (run, None);
    };
    let n = ((LOOKAHEAD_SECS / fd).ceil() as u64).min(to - from);
    match run.last_mut() {
        Some(last) if last.clip == *clip && last.to == Some(*from) => {
            last.to = Some(from + n);
            (
                run,
                Some(RunTarget {
                    clip: *clip,
                    frame: *from,
                    frames: n,
                }),
            )
        }
        _ => (run, None),
    }
}

/// 雜湊前轉成 4:4:4：xfade 用 4:4:4 做，原始素材是 4:2:0，同一格轉同格式才比得了
const HASH_PIX_FMT: &str = "yuv444p";

/// 試做一次重編小段（不編碼），輸出每一格的雜湊（framemd5），用來找切點
pub fn run_hash_args(
    spec: &RenderSpec,
    run: &[RunPart],
    run_start: f64,
) -> Result<Vec<String>, String> {
    let args = run_args(
        spec,
        run,
        run_start,
        &strings(&["-pix_fmt", HASH_PIX_FMT, "-f", "framemd5"]),
        "-",
    )?;
    // 拿掉寫 mp4 和回報進度用的旗標，輸出到 stdout 的雜湊不要
    let mut out = Vec::with_capacity(args.len());
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-movflags" | "-progress" => {
                it.next();
            }
            "-nostats" => {}
            _ => out.push(a),
        }
    }
    let at = out.len() - 1;
    out.insert(at, "-loglevel".into());
    out.insert(at + 1, "error".into());
    Ok(out)
}

/// 原始素材第 `frame` 格起 `count` 格的雜湊
pub fn source_hash_args(path: &str, frame: u64, count: u64, fps: &str) -> Vec<String> {
    let fd = frame_secs(fps).unwrap_or(1001.0 / 30000.0);
    let mut args = strings(&["-hide_banner", "-loglevel", "error"]);
    if frame > 0 {
        args.extend(["-ss".into(), secs((frame as f64 - 0.5) * fd)]);
    }
    args.extend(["-i".into(), path.to_string()]);
    args.extend(strings(&["-map", "0:v:0", "-frames:v"]));
    args.push(count.to_string());
    args.extend(strings(&["-pix_fmt", HASH_PIX_FMT, "-f", "framemd5", "-"]));
    args
}

/// framemd5 輸出的每一格雜湊
pub fn parse_framemd5(text: &str) -> Vec<String> {
    text.lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
        .filter_map(|l| l.rsplit(',').next().map(|h| h.trim().to_string()))
        .collect()
}

/// 重編小段要留幾格：找 `src` 在試做結果 `out` 裡從第幾格開始（唯一定位才算數）
pub fn find_cut(out: &[String], src: &[String]) -> Option<usize> {
    for a in 1..src.len() {
        if src[a] == src[a - 1] {
            continue;
        }
        let hits: Vec<usize> = (1..out.len())
            .filter(|&p| out[p] == src[a] && out[p - 1] == src[a - 1])
            .collect();
        let &[p] = hits.as_slice() else {
            continue;
        };
        let n = p.checked_sub(a)?;
        // 記號前面那幾格也要一格一格對得上
        return (0..a).all(|i| out.get(n + i) == Some(&src[i])).then_some(n);
    }
    None
}

/// 把一支素材在關鍵格 `cuts`（第幾格）切開、只留畫面：輸出 `pattern`（`%d` 換成 0、1、2…）
pub fn split_args(path: &str, cuts: &[u64], pattern: &str) -> Vec<String> {
    let mut args = strings(&["-hide_banner", "-y", "-loglevel", "error", "-i"]);
    args.push(path.to_string());
    args.extend(strings(&[
        "-map",
        "0:v:0",
        "-c",
        "copy",
        "-an",
        "-f",
        "segment",
        "-segment_frames",
    ]));
    args.push(
        cuts.iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(","),
    );
    args.extend(strings(&[
        "-reset_timestamps",
        "1",
        "-segment_format",
        "mp4",
    ]));
    video::push_output_flags(&mut args, false, pattern);
    args
}

/// 清單裡的一個檔：路徑、畫格數、畫面第一格的時間（秒）
#[derive(Debug, Clone, PartialEq)]
pub struct ListEntry {
    pub path: String,
    pub frames: u64,
    pub start: f64,
}

/// 直接複製的畫面清單（ffconcat）。每個檔寫明 `inpoint` 與 `duration`，
/// 避免原始檔 AAC 前置或聲音比畫面長幾毫秒導致整段往後推。
pub fn concat_list(files: &[ListEntry], fps: &str) -> String {
    let fd = frame_secs(fps).unwrap_or(1001.0 / 30000.0);
    let mut out = String::from("ffconcat version 1.0\n");
    for f in files {
        out.push_str(&format!(
            "file '{}'\ninpoint {:.6}\nduration {:.6}\n",
            video::escape_ffconcat_path(&f.path),
            f.start,
            f.frames as f64 * fd
        ));
    }
    out
}

/// 整條聲音：跟整支重編時一樣（同一組濾鏡、AAC 編碼），另外做成一個檔
pub fn audio_args(spec: &RenderSpec, output: &str) -> Vec<String> {
    audio_args_with_codec(spec, "aac", output)
}

/// 同 [`audio_args`]，但可指定音訊編碼器（例如 Windows 上的 `aac_mf`）。
pub fn audio_args_with_codec(spec: &RenderSpec, codec: &str, output: &str) -> Vec<String> {
    let mut args = strings(&["-hide_banner", "-y", "-loglevel", "error"]);
    let mut graph = Vec::new();
    for (i, clip) in spec.clips.iter().enumerate() {
        args.extend(input_args(clip));
        graph.push(audio_chain(clip, i, &format!("a{i}")));
    }
    graph.push(video::concat_audio_chain(spec.clips.len()));
    args.push("-filter_complex".into());
    args.push(graph.join(";"));
    args.extend(strings(&["-map", "[aout]", "-vn", "-c:a"]));
    args.push(codec.to_string());
    args.extend(strings(&["-b:a", "192k"]));
    video::push_output_flags(&mut args, false, output);
    args
}

/// 抽取規格指紋裡的聲音欄位（`編碼|取樣率|聲道數`，例如 `aac|48000|2`）。
fn audio_sig(sig: &str) -> Option<&str> {
    let idx = sig.match_indices('|').nth(4)?.0 + 1;
    let tail = &sig[idx..];
    (!tail.is_empty() && tail != "noaudio" && tail.matches('|').count() == 2).then_some(tail)
}

/// 所有素材都有 AAC 聲音、未裁切、無增益且規格一致時，整條聲音可直接複製串接
pub fn can_copy_audio(spec: &RenderSpec) -> bool {
    let Some(first) = spec.clips.first() else {
        return false;
    };
    let Some(want) = first.signature.as_deref().and_then(audio_sig) else {
        return false;
    };
    // 只有 AAC 才能直接寫進 m4a 容器
    if !want.starts_with("aac|") {
        return false;
    }
    spec.clips.iter().all(|c| {
        c.has_audio
            && !c.is_trimmed()
            && c.gain_db == 0.0
            && c.signature.as_deref().and_then(audio_sig) == Some(want)
    })
}

/// 聲音直接複製用的 concat demuxer 清單。
pub fn audio_concat_list(spec: &RenderSpec) -> String {
    video::concat_list(spec)
}

/// 聲音直接複製的 ffmpeg 參數（不重新編碼 AAC）。
pub fn audio_copy_args(list_path: &str, output: &str) -> Vec<String> {
    let mut args = strings(&[
        "-hide_banner",
        "-y",
        "-loglevel",
        "error",
        "-f",
        "concat",
        "-safe",
        "0",
        "-i",
    ]);
    args.push(list_path.to_string());
    args.extend(strings(&["-map", "0:a:0", "-vn", "-c:a", "copy"]));
    video::push_output_flags(&mut args, false, output);
    args
}

/// 最後一步：畫面照清單、聲音用 [`audio_args`] 做好的檔，都直接複製。
/// `-copyts`：避免第一檔 AAC 聲音前置把整條畫面往後推 21 毫秒
pub fn mux_args(list_path: &str, audio_path: &str, output: &str) -> Vec<String> {
    let mut args = strings(&[
        "-hide_banner",
        "-y",
        "-copyts",
        "-f",
        "concat",
        "-safe",
        "0",
        "-i",
    ]);
    args.push(list_path.to_string());
    args.push("-i".into());
    args.push(audio_path.to_string());
    args.extend(strings(&["-map", "0:v:0", "-map", "1:a:0", "-c", "copy"]));
    video::push_output_flags(&mut args, true, output);
    args
}

/// 判斷能不能直接複製用的畫面規格
#[derive(Debug, Clone, PartialEq, Default)]
pub struct StreamInfo {
    pub codec: String,
    pub width: u32,
    pub height: u32,
    pub pix_fmt: String,
    pub frame_rate: String,
    pub time_base: String,
    pub frames: u64,
    pub start: f64,
    pub encoder: String,
    /// SPS／PPS 的雜湊：一樣才能直接接在同一個檔裡
    pub extradata_hash: String,
    /// 色彩空間與範圍（`bt709`／`tv`；空字串＝未標註，舊版 NVENC 產出）
    pub color_space: String,
    pub color_range: String,
}

pub fn stream_probe_args(path: &str) -> Vec<String> {
    let mut args = strings(&[
        "-v", "error", "-select_streams", "v:0", "-show_data_hash", "md5", "-show_entries",
        "stream=codec_name,width,height,pix_fmt,color_space,color_range,r_frame_rate,time_base,start_time,nb_frames,extradata_hash:stream_tags=encoder",
        "-of", "json",
    ]);
    args.push(path.to_string());
    args
}

pub fn parse_stream_probe(json: &str) -> Result<StreamInfo, String> {
    #[derive(Deserialize)]
    struct Root {
        #[serde(default)]
        streams: Vec<S>,
    }
    #[derive(Deserialize)]
    struct S {
        codec_name: Option<String>,
        width: Option<u32>,
        height: Option<u32>,
        pix_fmt: Option<String>,
        color_space: Option<String>,
        color_range: Option<String>,
        r_frame_rate: Option<String>,
        time_base: Option<String>,
        start_time: Option<String>,
        nb_frames: Option<String>,
        extradata_hash: Option<String>,
        #[serde(default)]
        tags: std::collections::HashMap<String, String>,
    }
    let root: Root =
        serde_json::from_str(json).map_err(|e| format!("讀不懂 ffprobe 的輸出：{e}"))?;
    let s = root.streams.into_iter().next().ok_or("沒有畫面")?;
    Ok(StreamInfo {
        codec: s.codec_name.unwrap_or_default(),
        width: s.width.unwrap_or(0),
        height: s.height.unwrap_or(0),
        pix_fmt: s.pix_fmt.unwrap_or_default(),
        frame_rate: s.r_frame_rate.unwrap_or_default(),
        time_base: s.time_base.unwrap_or_default(),
        frames: s.nb_frames.and_then(|n| n.parse().ok()).unwrap_or(0),
        start: s.start_time.and_then(|n| n.parse().ok()).unwrap_or(0.0),
        encoder: s.tags.get("encoder").cloned().unwrap_or_default(),
        extradata_hash: s.extradata_hash.unwrap_or_default(),
        color_space: s.color_space.unwrap_or_default(),
        color_range: s.color_range.unwrap_or_default(),
    })
}

/// 只讀檔案頭尾各 [`KEYFRAME_WINDOW_SECS`] 秒的封包，找關鍵格
pub fn keyframe_probe_args(path: &str, duration: f64) -> Vec<String> {
    keyframe_probe_args_for(path, duration, duration)
}

/// 同 [`keyframe_probe_args`]，若素材有結尾裁切（`used_end < duration`），只讀裁切結尾前 30 秒
pub fn keyframe_probe_args_for(path: &str, used_end: f64, duration: f64) -> Vec<String> {
    let w = secs(KEYFRAME_WINDOW_SECS);
    let intervals = if used_end >= duration {
        let tail = (duration - KEYFRAME_WINDOW_SECS).max(0.0);
        format!("%+{w},{}%", secs(tail))
    } else {
        let tail = (used_end - KEYFRAME_WINDOW_SECS).max(0.0);
        format!("%+{w},{}%+{w}", secs(tail))
    };
    let mut args = strings(&["-v", "error", "-select_streams", "v:0", "-read_intervals"]);
    args.push(intervals);
    args.extend(strings(&[
        "-show_entries",
        "packet=pts,flags",
        "-of",
        "csv=p=0",
    ]));
    args.push(path.to_string());
    args
}

/// `pts,flags` 每行一個封包 → 關鍵格是第幾格。有關鍵格不在整數格上（不是固定幀率）就回 `None`
pub fn parse_keyframes(csv: &str, time_base: &str, fps: &str) -> Option<Vec<u64>> {
    let tb = parse_rational(time_base)?;
    let fd = frame_secs(fps)?;
    let mut out = Vec::new();
    for line in csv.lines() {
        let mut it = line.trim().split(',');
        let (Some(pts), Some(flags)) = (it.next(), it.next()) else {
            continue;
        };
        if !flags.starts_with('K') {
            continue;
        }
        let pts: i64 = pts.parse().ok()?;
        let f = pts as f64 * tb / fd;
        if f < -0.01 || (f - f.round()).abs() > 0.01 {
            return None;
        }
        out.push(f.round() as u64);
    }
    out.sort_unstable();
    out.dedup();
    Some(out)
}

/// 畫面規格跟 `reference` 一模一樣、而且是成品解析度、幀率，才能直接複製
pub fn is_copyable(
    clip: &Clip,
    info: &StreamInfo,
    reference: &StreamInfo,
    spec: &RenderSpec,
) -> bool {
    !clip.is_start_trimmed()
        && info.codec == "h264"
        && info.width == spec.width
        && info.height == spec.height
        && info.pix_fmt == "yuv420p"
        && info.frame_rate == spec.fps
        && info.frames > 0
        && !info.extradata_hash.is_empty()
        && info.extradata_hash == reference.extradata_hash
        && info.encoder == reference.encoder
}

#[cfg(test)]
#[path = "smart_render_tests.rs"]
mod tests;
