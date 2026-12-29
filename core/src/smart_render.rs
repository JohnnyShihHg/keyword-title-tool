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

/// 聰明直拷支援自動偵測的目標幀率（電視台 29.97fps 與剪映等 30fps）
pub const SMART_FPS_NTSC: &str = "30000/1001";
pub const SMART_FPS_30: &str = "30/1";

/// 聰明直拷統一的 MP4 video track timescale（避免混接 1/30 與 1/15360 造成 ffconcat 時間戳壓縮 512 倍）
pub const SMART_TIMESCALE_NTSC: u32 = 30000;
/// 30fps 與 ffmpeg 預設 MP4 muxer（1/15360）一致，可對齊 segment 與重編小段的 time_base
pub const SMART_TIMESCALE_30: u32 = 15360;

/// 單段不符基準規格且超過此秒數時，先單獨用顯卡正規化再進聰明直拷：
/// 避免數十分鐘的異質段落併入巨型 Run，導致 CPU 逐格跑 framemd5 雜湊
pub const PRE_NORMALIZE_MIN_SECS: f64 = 30.0;

/// 帶 lookahead（需跑 CPU framemd5 對齊接點）的單一 Run 上限（秒）：
/// 正常閃白接點＋45 秒 promo 約 60 秒內，超過則禁止跑全段 framemd5 以防卡死 CPU
pub const MAX_LOOKAHEAD_RUN_SECS: f64 = 90.0;

/// H.264 常見 1080p level 範圍（3.0～5.2），超出時不額外強制指定 `-level`
const MIN_H264_LEVEL: i32 = 30;
const MAX_H264_LEVEL: i32 = 52;

fn parse_rational_pair(s: &str) -> Option<(u128, u128)> {
    let trimmed = s.trim();
    let (n, d) = trimmed.split_once('/').unwrap_or((trimmed, "1"));
    let (n, d): (u128, u128) = (n.parse().ok()?, d.parse().ok()?);
    (n > 0 && d > 0).then_some((n, d))
}

/// 兩個有理數幀率是否相等（例如 `30/1` 與 `30000/1000`）
pub fn same_fps(a: &str, b: &str) -> bool {
    match (parse_rational_pair(a), parse_rational_pair(b)) {
        (Some((n1, d1)), Some((n2, d2))) => n1 * d2 == n2 * d1,
        _ => a == b,
    }
}

/// 判斷是否為聰明直拷支援的標準幀率（29.97fps 或 30fps），並轉成標準分數寫法
pub fn canonical_smart_fps(fps: &str) -> Option<&'static str> {
    if same_fps(fps, SMART_FPS_NTSC) {
        Some(SMART_FPS_NTSC)
    } else if same_fps(fps, SMART_FPS_30) {
        Some(SMART_FPS_30)
    } else {
        None
    }
}

/// 標準幀率對應的 MP4 `-video_track_timescale` 數值。
pub fn canonical_timescale(fps: &str) -> Option<u32> {
    if same_fps(fps, SMART_FPS_NTSC) {
        Some(SMART_TIMESCALE_NTSC)
    } else if same_fps(fps, SMART_FPS_30) {
        Some(SMART_TIMESCALE_30)
    } else {
        None
    }
}

/// 標準幀率對應的 ffprobe `time_base` 字串（與 [`canonical_timescale`] 成對）。
pub fn canonical_time_base(fps: &str) -> Option<&'static str> {
    if same_fps(fps, SMART_FPS_NTSC) {
        Some("1/30000")
    } else if same_fps(fps, SMART_FPS_30) {
        Some("1/15360")
    } else {
        None
    }
}

/// 無損重包 MP4 的影片串流，只改寫 `time_base`（`-video_track_timescale`），不重編碼畫面。
pub fn remux_timebase_args(path: &str, timescale: u32, output: &str) -> Vec<String> {
    let mut args = strings(&["-hide_banner", "-y", "-loglevel", "error", "-i"]);
    args.push(path.to_string());
    args.extend(strings(&["-map", "0:v:0", "-c", "copy", "-an"]));
    args.extend(["-video_track_timescale".into(), timescale.to_string()]);
    video::push_output_flags(&mut args, false, output);
    args
}

/// 把 ffprobe 回報的 H.264 profile 名稱轉成 ffmpeg `-profile:v` 參數
pub fn h264_profile_flag(profile: &str) -> Option<&'static str> {
    match profile {
        "Main" => Some("main"),
        "High" => Some("high"),
        "Baseline" | "Constrained Baseline" => Some("baseline"),
        _ => None,
    }
}

/// 把 ffprobe 的 level 整數（例如 40 → `"4.0"`）轉成 ffmpeg `-level` 參數
pub fn h264_level_flag(level: i32) -> Option<String> {
    (MIN_H264_LEVEL..=MAX_H264_LEVEL)
        .contains(&level)
        .then(|| format!("{}.{}", level / 10, level % 10))
}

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
    let mut enc_owned = enc.to_vec();
    if output != "-" {
        if let Some(ts) = canonical_timescale(&spec.fps) {
            enc_owned.extend(["-video_track_timescale".into(), ts.to_string()]);
        }
    }
    video::render_args(&sub, &ats, false, &enc_owned)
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
    pub profile: String,
    pub level: i32,
    pub width: u32,
    pub height: u32,
    pub pix_fmt: String,
    pub frame_rate: String,
    pub time_base: String,
    pub frames: u64,
    pub duration: f64,
    pub start: f64,
    pub encoder: String,
    /// B-frame 重排深度（0、1、2）：重編小段必須 >= 參考值，接回複製段才不會發生 DTS 碰撞
    pub has_b_frames: u32,
    /// SPS／PPS 的雜湊：一樣才能直接接在同一個檔裡
    pub extradata_hash: String,
    /// 色彩空間與範圍（`bt709`／`tv`；空字串＝未標註，舊版 NVENC 產出）
    pub color_space: String,
    pub color_range: String,
}

pub fn stream_probe_args(path: &str) -> Vec<String> {
    let mut args = strings(&[
        "-v", "error", "-select_streams", "v:0", "-show_data_hash", "md5", "-show_entries",
        "stream=codec_name,profile,level,width,height,pix_fmt,color_space,color_range,has_b_frames,r_frame_rate,time_base,start_time,nb_frames,duration,extradata_hash:stream_tags=encoder",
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
        profile: Option<String>,
        level: Option<i32>,
        width: Option<u32>,
        height: Option<u32>,
        pix_fmt: Option<String>,
        color_space: Option<String>,
        color_range: Option<String>,
        has_b_frames: Option<u32>,
        r_frame_rate: Option<String>,
        time_base: Option<String>,
        start_time: Option<String>,
        nb_frames: Option<String>,
        duration: Option<String>,
        extradata_hash: Option<String>,
        #[serde(default)]
        tags: std::collections::HashMap<String, String>,
    }
    let root: Root =
        serde_json::from_str(json).map_err(|e| format!("讀不懂 ffprobe 的輸出：{e}"))?;
    let s = root.streams.into_iter().next().ok_or("沒有畫面")?;
    Ok(StreamInfo {
        codec: s.codec_name.unwrap_or_default(),
        profile: s.profile.unwrap_or_default(),
        level: s.level.unwrap_or_default(),
        width: s.width.unwrap_or(0),
        height: s.height.unwrap_or(0),
        pix_fmt: s.pix_fmt.unwrap_or_default(),
        frame_rate: s.r_frame_rate.unwrap_or_default(),
        time_base: s.time_base.unwrap_or_default(),
        frames: s.nb_frames.and_then(|n| n.parse().ok()).unwrap_or(0),
        duration: s.duration.and_then(|d| d.parse().ok()).unwrap_or(0.0),
        start: s.start_time.and_then(|n| n.parse().ok()).unwrap_or(0.0),
        encoder: s.tags.get("encoder").cloned().unwrap_or_default(),
        has_b_frames: s.has_b_frames.unwrap_or(0),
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
    parse_keyframes_with_start(csv, time_base, fps, 0.0)
}

/// 同 [`parse_keyframes`]，但先扣除串流起始時間 `start_secs`，容忍 AAC priming 等造成的非零 `start_pts` 偏移
pub fn parse_keyframes_with_start(
    csv: &str,
    time_base: &str,
    fps: &str,
    start_secs: f64,
) -> Option<Vec<u64>> {
    let tb = parse_rational(time_base)?;
    let fd = frame_secs(fps)?;
    let base = if start_secs.is_finite() {
        start_secs
    } else {
        0.0
    };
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
        let f = (pts as f64 * tb - base) / fd;
        if f < -0.01 || (f - f.round()).abs() > 0.01 {
            return None;
        }
        out.push(f.round() as u64);
    }
    out.sort_unstable();
    out.dedup();
    Some(out)
}

/// 這支素材是否應先單段轉成基準規格再進聰明直拷
pub fn should_pre_normalize(clip: &Clip, copyable: bool) -> bool {
    !copyable && clip.used_duration() >= PRE_NORMALIZE_MIN_SECS
}

/// 單一 `Run`（重編小段）的實際秒數
pub fn run_duration_secs(spec: &RenderSpec, run: &[RunPart], fd: f64) -> f64 {
    run.iter()
        .map(|p| {
            let c = &spec.clips[p.clip];
            let a = p.from.map_or(0.0, |f| f as f64 * fd);
            let b = p.to.map_or(c.used_duration(), |t| t as f64 * fd);
            (b - a).max(0.0)
        })
        .sum()
}

/// 單段正規化轉碼參數（純影像，聲音由 `audio_args` 平行處理），只轉實際使用的 `[trim_start, trim_end]`
pub fn normalize_clip_args(
    clip: &Clip,
    spec: &RenderSpec,
    enc: &[String],
    output: &str,
) -> Vec<String> {
    let mut args = strings(&["-hide_banner", "-y", "-loglevel", "error"]);
    args.extend(input_args(clip));
    let (w, h, fps) = (spec.width, spec.height, &spec.fps);
    let force_bt709 = enc.iter().any(|a| a == "-colorspace");
    let vf = if force_bt709 {
        format!(
            "setpts=PTS-STARTPTS,scale={w}:{h}:force_original_aspect_ratio=decrease:out_color_matrix=bt709:out_range=tv,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2,setsar=1,fps={fps},format=yuv420p,setparams=colorspace=bt709:color_primaries=bt709:color_trc=bt709:range=tv"
        )
    } else {
        format!(
            "setpts=PTS-STARTPTS,scale={w}:{h}:force_original_aspect_ratio=decrease,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2,setsar=1,fps={fps},format=yuv420p"
        )
    };
    args.extend(["-vf".into(), vf, "-an".into()]);
    args.extend(enc.iter().cloned());
    if let Some(ts) = canonical_timescale(fps) {
        args.extend(["-video_track_timescale".into(), ts.to_string()]);
    }
    video::push_output_flags(&mut args, false, output);
    args
}

/// 從各段素材挑出最適合當聰明直拷基準的規格與目標幀率（支援 29.97fps 與 30fps，不限編碼器來源）：
/// 以 `(幀率, extradata_hash)` 分組累加有效長度，選總時長最長的那組；同分時優先符合 `spec.fps` 與 NVENC。
pub fn pick_reference(spec: &RenderSpec, infos: &[StreamInfo]) -> Option<(StreamInfo, String)> {
    if spec.clips.len() != infos.len() {
        return None;
    }
    struct Group<'a> {
        fps: &'static str,
        hash: &'a str,
        total_secs: f64,
        matches_spec_fps: bool,
        is_nvenc: bool,
        first_idx: usize,
    }
    let mut groups: Vec<Group<'_>> = Vec::new();
    for (idx, (clip, info)) in spec.clips.iter().zip(infos).enumerate() {
        if clip.is_start_trimmed()
            || info.codec != "h264"
            || info.width != spec.width
            || info.height != spec.height
            || info.pix_fmt != "yuv420p"
            || info.frames == 0
            || info.extradata_hash.is_empty()
        {
            continue;
        }
        let Some(fps) = canonical_smart_fps(&info.frame_rate) else {
            continue;
        };
        let dur = clip.used_duration();
        if let Some(g) = groups
            .iter_mut()
            .find(|g| g.fps == fps && g.hash == info.extradata_hash)
        {
            g.total_secs += dur;
            g.is_nvenc |= info.encoder.ends_with("h264_nvenc");
        } else {
            groups.push(Group {
                fps,
                hash: &info.extradata_hash,
                total_secs: dur,
                matches_spec_fps: same_fps(fps, &spec.fps),
                is_nvenc: info.encoder.ends_with("h264_nvenc"),
                first_idx: idx,
            });
        }
    }
    let best = groups.into_iter().max_by(|a, b| {
        a.total_secs
            .total_cmp(&b.total_secs)
            .then_with(|| a.matches_spec_fps.cmp(&b.matches_spec_fps))
            .then_with(|| a.is_nvenc.cmp(&b.is_nvenc))
            .then_with(|| b.first_idx.cmp(&a.first_idx))
    })?;
    Some((infos[best.first_idx].clone(), best.fps.to_string()))
}

/// 檢查所有素材是否可安全走無損直拷串接（全部未裁切、H.264 1080p/指定解析度、yuv420p、標準幀率，
/// 且 `extradata_hash`、`has_b_frames`、`color_space`、`color_range` 完全一致）。
/// 回傳寫入 `ffconcat` 清單所需的逐格精確項目與標準幀率。
pub fn fast_copy_entries(
    spec: &RenderSpec,
    infos: &[StreamInfo],
) -> Option<(Vec<ListEntry>, String)> {
    if spec.clips.is_empty() || infos.len() != spec.clips.len() {
        return None;
    }
    let reference = &infos[0];
    let fps = canonical_smart_fps(&reference.frame_rate)?;
    if reference.extradata_hash.is_empty() || reference.time_base.is_empty() {
        return None;
    }
    if spec.force_standard
        && (fps != SMART_FPS_NTSC
            || reference.has_b_frames != 0
            || !reference.profile.eq_ignore_ascii_case("Main")
            || reference.color_space != "bt709"
            || reference.color_range != "tv")
    {
        return None;
    }
    let mut entries = Vec::with_capacity(spec.clips.len());
    for (clip, info) in spec.clips.iter().zip(infos) {
        if clip.is_trimmed()
            || info.codec != "h264"
            || info.width != spec.width
            || info.height != spec.height
            || info.pix_fmt != "yuv420p"
            || !same_fps(&info.frame_rate, fps)
            || info.frames == 0
            || info.extradata_hash.is_empty()
            || info.extradata_hash != reference.extradata_hash
            || info.time_base.is_empty()
            || info.time_base != reference.time_base
            || info.has_b_frames != reference.has_b_frames
            || info.color_space != reference.color_space
            || info.color_range != reference.color_range
        {
            return None;
        }
        entries.push(ListEntry {
            path: clip.path.clone(),
            frames: info.frames,
            start: info.start,
        });
    }
    Some((entries, fps.to_string()))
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
        && same_fps(&info.frame_rate, &spec.fps)
        && info.frames > 0
        && !info.extradata_hash.is_empty()
        && info.extradata_hash == reference.extradata_hash
        && info.has_b_frames == reference.has_b_frames
}

/// 重編小段的規格是否能與 `reference` 無縫直拷串接：
/// 編碼／解析度／像素格式／幀率一致、profile 相容，且 B-frame 深度不可小於 `reference`（避免接回複製段時 DTS 碰撞）
pub fn is_run_compatible(got: &StreamInfo, reference: &StreamInfo, fps: &str) -> bool {
    let profile_ok = reference.profile.is_empty()
        || got.profile.is_empty()
        || got.profile.eq_ignore_ascii_case(&reference.profile);
    got.frames > 0
        && got.codec == "h264"
        && got.width == reference.width
        && got.height == reference.height
        && got.pix_fmt == "yuv420p"
        && same_fps(&got.frame_rate, fps)
        && got.has_b_frames >= reference.has_b_frames
        && profile_ok
}

#[cfg(test)]
#[path = "smart_render_tests.rs"]
mod tests;
