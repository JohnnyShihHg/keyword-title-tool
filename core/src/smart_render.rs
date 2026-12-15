//! 聰明輸出：有閃白的串接（全集、第 N 段＋影片＋promo）不整支重新編碼，
//! 只重新編碼閃白前後一小段（和規格不同、要縮放轉檔的素材），其他畫面直接複製。
//!
//! 做法：各段成品每 8 秒左右有一個關鍵格（IDR），從關鍵格切開的畫面可以原封不動複製。
//! 每個閃白往前、往後找最近的關鍵格，中間那一小段照原本全部重編的濾鏡重做一次，
//! 再跟直接複製的部分接起來；聲音整條照原本的做法另外做。成品的畫面、時間點跟
//! 全部重編一樣，大部分畫面還少壓一次，畫質更好。
//!
//! 只做純字串處理，實際執行在 app 端。

use serde::Deserialize;

use crate::video::{
    self, audio_chain, input_args, parse_rational, secs, strings, Clip, Join, RenderSpec,
};

/// 閃白前後離關鍵格至少留這麼多秒（加在閃白長度的兩倍上）才開始直接複製：
/// 全集的閃白時間點是用各段檔案長度累加的，跟實際畫格可能差幾十毫秒，留 1 秒很保險，
/// 而且每個接點多重編 1 秒幾乎不花時間
const COPY_MARGIN_SECS: f64 = 1.0;

/// 找關鍵格時只讀檔案頭尾這麼多秒（整支讀要十幾秒）：成品每 250 格（8.3 秒）一個關鍵格，
/// 閃白加上緩衝不到 3 秒，30 秒內一定找得到
pub const KEYFRAME_WINDOW_SECS: f64 = 30.0;

/// 一支素材的畫面資訊（app 用 ffprobe 讀）
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Media {
    /// 畫格數
    pub frames: u64,
    /// 關鍵格是第幾格（只有頭尾附近的，由小到大）
    pub keyframes: Vec<u64>,
    /// 畫面規格跟重編出來的一模一樣（可以直接複製接在一起）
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
        let range = copy_range(clip, m, flash_in, flash_out, safe, fd);
        match range {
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

/// 這支素材可以直接複製的範圍 [h, e)：前面有閃白就從閃白後第一個關鍵格開始，
/// 後面有閃白或有結尾裁切（例如全集砍片尾 promo／閃白切點）就停在結尾前最後一個關鍵格，
/// 只重新編碼尾巴一小段，前面 98% 直接複製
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
    // 閃白接進來的：整支重編時它是閃白濾鏡輸出的一段，最後一格可能被調幀率的濾鏡吃掉；
    // 尾巴有閃白或有結尾裁切時一定重編尾巴，確保切點精準到格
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

/// 重新編碼一小段的 ffmpeg 參數（只出畫面）。`run_start`：這段第一格在成品上的秒數，
/// 閃白時間點照整支重編時的位置換算過來；`enc`：畫面編碼參數，要跟各段成品一模一樣才接得起來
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
        // 整支重編時閃白時間只寫到毫秒；先照樣取到毫秒再換算，寫到微秒：閃白結束那一格常常離
        // 結束時間不到 1 毫秒，換算後再取一次毫秒，那格會從「已經是下一段」變成「還在閃白」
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

/// 重編小段多做到直接複製那段開頭之後這麼多秒，再從中間切：小段的濾鏡做到最後一格時，
/// 調幀率的濾鏡會吃掉最後一格（整支重編時後面還有畫面，不會），後面直接複製的畫面就早了一格（33 毫秒）
const LOOKAHEAD_SECS: f64 = 3.0;

/// 接在重編小段後面、直接複製的第一格：第 `clip` 支素材的第 `frame` 格
#[derive(Debug, Clone, PartialEq)]
pub struct RunTarget {
    pub clip: usize,
    pub frame: u64,
    /// 多做了幾格（從 `frame` 開始）
    pub frames: u64,
}

/// `parts[k]` 是重編小段、後面接同一支素材直接複製的部分時，多做到直接複製那段的開頭之後
/// [`LOOKAHEAD_SECS`] 秒。其他情況（後面沒東西、直接接下一支）照原樣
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
        // 同一支素材接下去（閃白後的開頭重編、後面直接複製）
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
        // 下一支素材直接接：整支重編時那支素材本來就做到最後一格，不會差
        _ => (run, None),
    }
}

/// 雜湊前都轉成 4:4:4：閃白濾鏡（xfade）用 4:4:4 做，原始素材是 4:2:0，同一格畫面轉成同一種才比得了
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
    // 這些是寫 mp4 和回報進度用的，輸出到 stdout 的雜湊不要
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

/// 重編小段要留幾格：找原始素材 `src`（直接複製那段開頭起的幾格）在試做結果 `out` 裡從第幾格開始。
/// 用「前一格跟這一格不一樣」的兩格當記號，只出現一次才算數（靜止畫面、黑畫面分不出來，回 `None`）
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
        "-progress",
        "pipe:1",
        "-nostats",
    ]));
    args.push(pattern.to_string());
    args
}

/// 清單裡的一個檔：路徑、畫格數、畫面第一格的時間（秒）
#[derive(Debug, Clone, PartialEq)]
pub struct ListEntry {
    pub path: String,
    pub frames: u64,
    pub start: f64,
}

/// 直接複製的畫面清單（ffconcat）。每個檔都寫明：
/// - `inpoint`＝畫面第一格的時間：不寫的話 ffmpeg 用整個檔最早的時間，原始成品檔的聲音
///   （AAC 前置）比畫面早 21 毫秒，整段畫面會被往後推 21 毫秒
/// - `duration`＝格數換算的長度：原始成品檔的長度含聲音、比畫面長幾毫秒，不寫的話後面每段會往後推
pub fn concat_list(files: &[ListEntry], fps: &str) -> String {
    let fd = frame_secs(fps).unwrap_or(1001.0 / 30000.0);
    let mut out = String::from("ffconcat version 1.0\n");
    for f in files {
        out.push_str(&format!("file '{}'\n", f.path.replace('\'', "'\\''")));
        out.push_str(&format!("inpoint {:.6}\n", f.start));
        out.push_str(&format!("duration {:.6}\n", f.frames as f64 * fd));
    }
    out
}

/// 整條聲音：跟整支重編時一模一樣（同一組濾鏡、同一個 AAC 設定），只是另外做成一個檔。
/// AAC 編碼只能用一顆 CPU，所以一開始就跟切開、重編同時做；若全部素材聲音規格相同且無裁切／增益，
/// 請優先改走 [`audio_copy_args`] 直接複製。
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
    let inputs: String = (0..spec.clips.len()).map(|i| format!("[a{i}]")).collect();
    graph.push(format!(
        "{inputs}concat=n={}:v=0:a=1[aout]",
        spec.clips.len()
    ));
    args.push("-filter_complex".into());
    args.push(graph.join(";"));
    args.extend(strings(&["-map", "[aout]", "-vn", "-c:a"]));
    args.push(codec.to_string());
    args.extend(strings(&[
        "-b:a",
        "192k",
        "-progress",
        "pipe:1",
        "-nostats",
    ]));
    args.push(output.to_string());
    args
}

/// 抽取規格指紋裡的聲音欄位（`編碼|取樣率|聲道數`，例如 `aac|48000|2`）。
fn audio_sig(sig: &str) -> Option<&str> {
    let mut splits = sig.match_indices('|');
    let idx = splits.nth(4)?.0 + 1;
    let tail = &sig[idx..];
    (!tail.is_empty() && tail != "noaudio" && tail.matches('|').count() == 2).then_some(tail)
}

/// 所有素材都有聲音、未裁切、不調整音量，且聲音規格一致（例如皆為 `aac|48000|2`）時，
/// 整條聲音可以直接用 concat demuxer 複製串接，免重編（全集 103 分鐘從數分鐘縮短到 1～2 秒）。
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
    args.extend(strings(&[
        "-map",
        "0:a:0",
        "-vn",
        "-c:a",
        "copy",
        "-progress",
        "pipe:1",
        "-nostats",
    ]));
    args.push(output.to_string());
    args
}

/// 最後一步：畫面照清單、聲音用 [`audio_args`] 做好的檔，都直接複製。
/// `-copyts`：清單第一個檔是原始成品時，ffmpeg 會把它的聲音（AAC 前置，比畫面早 21 毫秒）
/// 當成整個清單的起點，畫面整條被往後推 21 毫秒；保留原本的時間就不會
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
    args.extend(strings(&[
        "-map",
        "0:v:0",
        "-map",
        "1:a:0",
        "-c",
        "copy",
        "-movflags",
        "+faststart",
        "-progress",
        "pipe:1",
        "-nostats",
    ]));
    args.push(output.to_string());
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
    /// 畫面第一格的時間（秒）
    pub start: f64,
    /// 編碼器（`Lavc61.19.101 h264_nvenc`）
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
    let tail = (duration - KEYFRAME_WINDOW_SECS).max(0.0);
    let mut args = strings(&["-v", "error", "-select_streams", "v:0", "-read_intervals"]);
    args.push(format!("%+{},{}%", secs(KEYFRAME_WINDOW_SECS), secs(tail)));
    args.extend(strings(&[
        "-show_entries",
        "packet=pts,flags",
        "-of",
        "csv=p=0",
    ]));
    args.push(path.to_string());
    args
}

/// 同 [`keyframe_probe_args`]，但若素材有結尾裁切（`used_end < duration`），
/// 改讀「開頭 30 秒」與「裁切結尾前 30 秒」，免讀後面被砍掉的 promo／YT 片段
pub fn keyframe_probe_args_for(path: &str, used_end: f64, duration: f64) -> Vec<String> {
    if used_end >= duration {
        return keyframe_probe_args(path, duration);
    }
    let tail = (used_end - KEYFRAME_WINDOW_SECS).max(0.0);
    let mut args = strings(&["-v", "error", "-select_streams", "v:0", "-read_intervals"]);
    args.push(format!(
        "%+{},{tail}%+{w}",
        secs(KEYFRAME_WINDOW_SECS),
        tail = secs(tail),
        w = secs(KEYFRAME_WINDOW_SECS)
    ));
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

/// 畫面規格跟 `reference`（重新編碼出來會長的樣子）一模一樣、而且是成品解析度、幀率，才能直接複製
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
mod tests {
    use super::*;
    use crate::video::Encoder;

    const FD: f64 = 1001.0 / 30000.0;

    fn clip(path: &str, frames: u64, join: Join) -> Clip {
        Clip {
            path: path.into(),
            duration: frames as f64 * FD + 0.005,
            has_audio: true,
            start: None,
            end: None,
            join,
            signature: None,
            label: None,
            gain_db: 0.0,
        }
    }

    fn spec(clips: Vec<Clip>) -> RenderSpec {
        RenderSpec {
            clips,
            transition: 0.5,
            width: 1920,
            height: 1080,
            fps: "30000/1001".into(),
            encoder: Encoder::Nvenc,
            output: "out.mp4".into(),
        }
    }

    /// 每 250 格一個關鍵格（跟各段成品一樣）
    fn media(frames: u64) -> Media {
        Media {
            frames,
            keyframes: (0..frames).step_by(250).collect(),
            copyable: true,
        }
    }

    #[test]
    fn flash_join_reencodes_only_around_the_cut() {
        // 第 1 段 → 閃白 → 第 2 段：第 1 段複製到最後一個離切點 ≥ 2 秒的關鍵格，第 2 段從第一個 ≥ 2 秒的關鍵格開始
        let s = spec(vec![
            clip("1.mp4", 1000, Join::Flash),
            clip("2.mp4", 900, Join::Flash),
        ]);
        let parts = plan(&s, &[media(1000), media(900)]).unwrap();
        assert_eq!(
            parts,
            vec![
                Part::Copy {
                    clip: 0,
                    from: 0,
                    to: 750
                },
                Part::Run(vec![
                    RunPart {
                        clip: 0,
                        from: Some(750),
                        to: None
                    },
                    RunPart {
                        clip: 1,
                        from: None,
                        to: Some(250)
                    },
                ]),
                Part::Copy {
                    clip: 1,
                    from: 250,
                    to: 750
                },
                Part::Run(vec![RunPart {
                    clip: 1,
                    from: Some(750),
                    to: None
                }]),
            ]
        );
    }

    #[test]
    fn keyframe_too_close_to_cut_is_skipped() {
        // 第 950 格離結尾只有 50 格（1.7 秒），不夠閃白加緩衝，往前用第 750 格
        let s = spec(vec![
            clip("1.mp4", 1000, Join::Flash),
            clip("2.mp4", 900, Join::Flash),
        ]);
        let mut m = media(1000);
        m.keyframes.push(950);
        let parts = plan(&s, &[m, media(900)]).unwrap();
        assert_eq!(
            parts[0],
            Part::Copy {
                clip: 0,
                from: 0,
                to: 750
            }
        );
    }

    #[test]
    fn cut_join_copies_whole_files() {
        // 第 N 段 → 直接接 promo：兩支都整支複製，不用重編任何東西
        let s = spec(vec![
            clip("6.mp4", 1000, Join::Flash),
            clip("promo.mp4", 600, Join::Cut),
        ]);
        let parts = plan(&s, &[media(1000), media(600)]).unwrap();
        assert_eq!(
            parts,
            vec![
                Part::Copy {
                    clip: 0,
                    from: 0,
                    to: 1000
                },
                Part::Copy {
                    clip: 1,
                    from: 0,
                    to: 600
                },
            ]
        );
    }

    #[test]
    fn different_spec_clip_goes_into_the_run() {
        // 全集：第 1 段 → 直接接 promo 20（30fps 原檔，不能複製）→ 閃白 → 第 2 段 … → 直接接 promo 45
        let s = spec(vec![
            clip("1.mp4", 1000, Join::Flash),
            clip("p20.mp4", 600, Join::Cut),
            clip("2.mp4", 1000, Join::Flash),
            clip("p45.mp4", 1350, Join::Cut),
        ]);
        let other = Media {
            copyable: false,
            ..media(600)
        };
        let parts = plan(
            &s,
            &[
                media(1000),
                other.clone(),
                media(1000),
                Media {
                    frames: 1350,
                    ..other
                },
            ],
        )
        .unwrap();
        assert_eq!(
            parts,
            vec![
                Part::Copy {
                    clip: 0,
                    from: 0,
                    to: 1000
                },
                Part::Run(vec![
                    RunPart {
                        clip: 1,
                        from: None,
                        to: None
                    },
                    RunPart {
                        clip: 2,
                        from: None,
                        to: Some(250)
                    },
                ]),
                Part::Copy {
                    clip: 2,
                    from: 250,
                    to: 750
                },
                Part::Run(vec![
                    RunPart {
                        clip: 2,
                        from: Some(750),
                        to: None
                    },
                    RunPart {
                        clip: 3,
                        from: None,
                        to: None
                    },
                ]),
            ]
        );
    }

    #[test]
    fn short_clip_between_flashes_is_reencoded_whole() {
        // 中間那支太短，頭尾都要閃白、找不到可以複製的範圍：整支併進同一段重編
        let s = spec(vec![
            clip("1.mp4", 1000, Join::Flash),
            clip("short.mp4", 200, Join::Flash),
            clip("3.mp4", 1000, Join::Flash),
        ]);
        let parts = plan(&s, &[media(1000), media(200), media(1000)]).unwrap();
        assert_eq!(
            parts[1],
            Part::Run(vec![
                RunPart {
                    clip: 0,
                    from: Some(750),
                    to: None
                },
                RunPart {
                    clip: 1,
                    from: None,
                    to: None
                },
                RunPart {
                    clip: 2,
                    from: None,
                    to: Some(250)
                },
            ])
        );
    }

    #[test]
    fn nothing_copyable_falls_back() {
        let s = spec(vec![
            clip("1.mp4", 1000, Join::Flash),
            clip("2.mp4", 900, Join::Flash),
        ]);
        let no = Media {
            copyable: false,
            ..media(1000)
        };
        assert_eq!(plan(&s, &[no.clone(), Media { frames: 900, ..no }]), None);
        // 剪過開頭的素材不能直接複製（只剪結尾的改由 end_trimmed_clip_copies_body_and_reencodes_tail 驗證）
        let mut trimmed = s.clone();
        trimmed.clips[0].start = Some(1.0);
        trimmed.clips[1].start = Some(1.0);
        assert_eq!(plan(&trimmed, &[media(1000), media(900)]), None);
    }

    #[test]
    fn run_keeps_flash_where_full_render_puts_it() {
        let s = spec(vec![
            clip("1.mp4", 1000, Join::Flash),
            clip("2.mp4", 900, Join::Flash),
        ]);
        let run = [
            RunPart {
                clip: 0,
                from: Some(750),
                to: None,
            },
            RunPart {
                clip: 1,
                from: None,
                to: Some(250),
            },
        ];
        let enc = strings(&["-c:v", "h264_nvenc"]);
        let args = run_args(&s, &run, 750.0 * FD, &enc, "run.mp4").unwrap();
        // 從第 750 格前半格開始、到第 250 格前半格結束
        let joined = args.join(" ");
        assert!(
            joined.contains(&format!("-ss {} -t", secs(749.5 * FD))),
            "{joined}"
        );
        assert!(
            joined.contains(&format!("-ss 0 -t {} -i 2.mp4", secs(249.5 * FD))),
            "{joined}"
        );
        // 整支重編時閃白在 (1000 格長 + 0.005) − 0.25 秒（寫到毫秒）；這段從第 750 格開始，往前移 750 格，寫到微秒
        let full: f64 = secs(1000.0 * FD + 0.005 - 0.25).parse().unwrap();
        assert!(
            joined.contains(&format!("offset={:.6}", full - 750.0 * FD)),
            "{joined}"
        );
        // 只出畫面
        assert!(args.contains(&"-an".to_string()));
        assert!(!joined.contains("[0:a]"));
        assert!(!joined.contains("-c:a"));
        assert_eq!(args.last().unwrap(), "run.mp4");
    }

    #[test]
    fn full_render_args_unchanged_by_refactor() {
        // 整支重編的參數跟以前一樣有聲音
        let s = spec(vec![
            clip("1.mp4", 1000, Join::Flash),
            clip("2.mp4", 900, Join::Flash),
        ]);
        let args = video::build_render_args(&s).unwrap();
        assert!(args.contains(&"[ax1]".to_string()));
        assert!(args.windows(2).any(|w| w == ["-c:a", "aac"]));
    }

    #[test]
    fn split_and_list_and_mux() {
        let a = split_args("C:\\x\\第2段.mp4", &[250, 750], "C:\\w\\c1_%d.mp4");
        assert!(a.windows(2).any(|w| w == ["-segment_frames", "250,750"]));
        assert!(a.windows(2).any(|w| w == ["-reset_timestamps", "1"]));
        let e = ListEntry {
            path: "a'b.mp4".into(),
            frames: 30000,
            start: 0.1,
        };
        let l = concat_list(&[e], "30000/1001");
        assert_eq!(
            l,
            "ffconcat version 1.0\nfile 'a'\\''b.mp4'\ninpoint 0.100000\nduration 1001.000000\n"
        );
        let mut s = spec(vec![
            clip("1.mp4", 1000, Join::Flash),
            clip("2.mp4", 900, Join::Flash),
        ]);
        s.clips[1].start = Some(2.0);
        let a = audio_args(&s, "a.m4a");
        let joined = a.join(" ");
        assert!(joined.contains("-i 1.mp4 -ss 2 -t"), "{joined}");
        assert!(
            joined.contains("[0:a]asetpts") && joined.contains("[1:a]asetpts"),
            "{joined}"
        );
        assert!(
            joined.contains("[a0][a1]concat=n=2:v=0:a=1[aout]"),
            "{joined}"
        );
        assert!(joined.contains("-c:a aac -b:a 192k"), "{joined}");
        let m = mux_args("list.txt", "a.m4a", "out.mp4");
        assert_eq!(
            m.join(" "),
            "-hide_banner -y -copyts -f concat -safe 0 -i list.txt -i a.m4a -map 0:v:0 -map 1:a:0 -c copy \
             -movflags +faststart -progress pipe:1 -nostats out.mp4"
        );
    }

    #[test]
    fn lookahead_extends_run_into_copied_part() {
        let s = spec(vec![
            clip("1.mp4", 1000, Join::Flash),
            clip("2.mp4", 1000, Join::Flash),
            clip("p45.mp4", 1350, Join::Cut),
        ]);
        let other = Media {
            copyable: false,
            ..media(1350)
        };
        let parts = plan(&s, &[media(1000), media(1000), media(1350)]).unwrap();
        // 閃白小段：第 2 段開頭多做 3 秒（90 格）
        let (run, target) = with_lookahead(&s, &parts, 1);
        assert_eq!(
            run[1],
            RunPart {
                clip: 1,
                from: None,
                to: Some(250 + 90)
            }
        );
        assert_eq!(
            target,
            Some(RunTarget {
                clip: 1,
                frame: 250,
                frames: 90
            })
        );
        // 規格不同的素材後面直接接可以複製的：照原樣（直接接不會差一格）
        let parts = plan(&s, &[media(1000), other.clone(), media(1350)]).unwrap();
        let k = parts
            .iter()
            .position(|p| matches!(p, Part::Run(_)))
            .unwrap();
        let (run, target) = with_lookahead(&s, &parts, k);
        assert_eq!(
            run.last(),
            Some(&RunPart {
                clip: 1,
                from: None,
                to: None
            })
        );
        assert_eq!(target, None);
        // 最後一段後面沒東西：照原樣
        let s2 = spec(vec![
            clip("6.mp4", 1000, Join::Flash),
            clip("p45.mp4", 1350, Join::Cut),
        ]);
        let parts = plan(&s2, &[media(1000), other]).unwrap();
        let (run, target) = with_lookahead(&s2, &parts, 1);
        assert_eq!(
            run,
            vec![RunPart {
                clip: 1,
                from: None,
                to: None
            }]
        );
        assert_eq!(target, None);
    }

    #[test]
    fn cut_found_by_frame_hashes() {
        let h = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // 試做結果：閃白……、b0 b1 b2 b3；原始素材從 b2 開始直接複製 → 小段留 5 格
        let out = h(&["w", "w", "b0", "b1", "b2", "b3", "b4"]);
        assert_eq!(find_cut(&out, &h(&["b2", "b3", "b4"])), Some(4));
        // 開頭幾格一樣（靜止畫面）：用後面第一個變化的地方定位
        let out = h(&["x", "k", "k", "k", "m", "n"]);
        assert_eq!(find_cut(&out, &h(&["k", "k", "m", "n"])), Some(2));
        // 全部一樣（黑畫面）分不出來
        assert_eq!(find_cut(&h(&["k", "k", "k", "k"]), &h(&["k", "k"])), None);
        // 對不上（濾鏡改了畫面）
        assert_eq!(find_cut(&h(&["a", "b", "c"]), &h(&["x", "y"])), None);
        let text = "#format: frame checksums
#tb 0: 1001/30000
0,          0,          0,        1,  3110400, 858aded3
";
        assert_eq!(parse_framemd5(text), vec!["858aded3".to_string()]);
    }

    #[test]
    fn hash_dry_run_writes_framemd5_to_stdout() {
        let s = spec(vec![
            clip("1.mp4", 1000, Join::Flash),
            clip("2.mp4", 900, Join::Flash),
        ]);
        let run = [
            RunPart {
                clip: 0,
                from: Some(750),
                to: None,
            },
            RunPart {
                clip: 1,
                from: None,
                to: Some(340),
            },
        ];
        let a = run_hash_args(&s, &run, 750.0 * FD).unwrap();
        let joined = a.join(" ");
        assert!(
            joined.ends_with("-pix_fmt yuv444p -f framemd5 -an -loglevel error -"),
            "{joined}"
        );
        assert!(
            !joined.contains("movflags") && !joined.contains("progress"),
            "{joined}"
        );
        let src = source_hash_args("2.mp4", 250, 90, "30000/1001");
        assert_eq!(
            src.join(" "),
            format!(
                "-hide_banner -loglevel error -ss {} -i 2.mp4 -map 0:v:0 -frames:v 90 -pix_fmt yuv444p -f framemd5 -",
                secs(249.5 * FD)
            )
        );
    }

    #[test]
    fn keyframes_from_packets() {
        let csv = "0,K__\n4004,___\n250250,K__\n500500,K_\n\n";
        assert_eq!(
            parse_keyframes(csv, "1/30000", "30000/1001"),
            Some(vec![0, 250, 500])
        );
        // 關鍵格不在整數格上（不是固定幀率）→ 不用聰明輸出
        assert_eq!(parse_keyframes("1500,K__\n", "1/30000", "30000/1001"), None);
        let args = keyframe_probe_args("a.mp4", 100.0);
        assert!(args
            .windows(2)
            .any(|w| w == ["-read_intervals", "%+30,70%"]));
    }

    #[test]
    fn stream_probe_and_copyable() {
        let json = r#"{"streams":[{"codec_name":"h264","width":1920,"height":1080,"pix_fmt":"yuv420p",
            "r_frame_rate":"30000/1001","time_base":"1/30000","start_time":"0.021000","nb_frames":"48243",
            "extradata_hash":"MD5:4b03","tags":{"encoder":"Lavc61.19.101 h264_nvenc"}}]}"#;
        let info = parse_stream_probe(json).unwrap();
        assert_eq!(info.frames, 48243);
        assert_eq!(info.start, 0.021);
        assert_eq!(info.encoder, "Lavc61.19.101 h264_nvenc");
        let s = spec(vec![clip("1.mp4", 48243, Join::Flash)]);
        assert!(is_copyable(&s.clips[0], &info, &info, &s));
        let other = StreamInfo {
            extradata_hash: "MD5:ffff".into(),
            ..info.clone()
        };
        assert!(!is_copyable(&s.clips[0], &other, &info, &s));
        let p30 = StreamInfo {
            frame_rate: "30/1".into(),
            ..info.clone()
        };
        assert!(!is_copyable(&s.clips[0], &p30, &info, &s));
    }

    #[test]
    fn audio_copy_detection_and_args() {
        let mut c1 = clip("1.mp4", 1000, Join::Flash);
        let mut c2 = clip("2.mp4", 1000, Join::Flash);
        c1.signature = Some("h264|Main|1920x1080|yuv420p|30000/1001|aac|48000|2".into());
        c2.signature = Some("h264|Main|1920x1080|yuv420p|30000/1001|aac|48000|2".into());
        let s = spec(vec![c1.clone(), c2.clone()]);
        assert!(can_copy_audio(&s));

        // 任一段有裁切、增益、或聲音規格不同就不能直接複製
        let mut trimmed = c2.clone();
        trimmed.start = Some(1.0);
        assert!(!can_copy_audio(&spec(vec![c1.clone(), trimmed])));

        let mut gained = c2.clone();
        gained.gain_db = 6.0;
        assert!(!can_copy_audio(&spec(vec![c1.clone(), gained])));

        let mut diff_sr = c2.clone();
        diff_sr.signature = Some("h264|Main|1920x1080|yuv420p|30000/1001|aac|44100|2".into());
        assert!(!can_copy_audio(&spec(vec![c1, diff_sr])));

        let args = audio_copy_args("audio.list.txt", "audio.m4a");
        assert!(args.windows(2).any(|w| w == ["-c:a", "copy"]));
        assert!(args.contains(&"-vn".to_string()));
        let mf = audio_args_with_codec(&s, "aac_mf", "audio.m4a");
        assert!(mf.windows(2).any(|w| w == ["-c:a", "aac_mf"]));
    }

    #[test]
    fn end_trimmed_clip_copies_body_and_reencodes_tail() {
        // 模擬影片頁全集：2000 格素材只用到 1500 格（砍掉後面 500 格 promo）
        let mut c1 = clip("1.mp4", 2000, Join::Flash);
        c1.end = Some(1500.0 * FD);
        let mut c2 = clip("2.mp4", 2000, Join::Flash);
        c2.end = Some(1500.0 * FD);
        let s = spec(vec![c1, c2]);
        let kf = vec![0, 250, 500, 750, 1000, 1250, 1400, 1500, 1750];
        let media = vec![
            Media {
                frames: 2000,
                keyframes: kf.clone(),
                copyable: true,
            },
            Media {
                frames: 2000,
                keyframes: kf,
                copyable: true,
            },
        ];
        let parts = plan(&s, &media).expect("結尾裁切的素材應可直接複製前半段");
        assert_eq!(
            parts,
            vec![
                Part::Copy {
                    clip: 0,
                    from: 0,
                    to: 1400,
                },
                Part::Run(vec![
                    RunPart {
                        clip: 0,
                        from: Some(1400),
                        to: None,
                    },
                    RunPart {
                        clip: 1,
                        from: None,
                        to: Some(250),
                    },
                ]),
                Part::Copy {
                    clip: 1,
                    from: 250,
                    to: 1400,
                },
                Part::Run(vec![RunPart {
                    clip: 1,
                    from: Some(1400),
                    to: None,
                }]),
            ]
        );
        // 確認開頭有裁切的素材不會直接複製
        let mut start_trimmed = clip("3.mp4", 2000, Join::Flash);
        start_trimmed.start = Some(10.0);
        let info = StreamInfo {
            codec: "h264".into(),
            width: 1920,
            height: 1080,
            pix_fmt: "yuv420p".into(),
            frame_rate: "30000/1001".into(),
            time_base: "1/30000".into(),
            frames: 2000,
            start: 0.0,
            encoder: "Lavc61.19.101 h264_nvenc".into(),
            extradata_hash: "MD5:aaaa".into(),
            color_space: "bt709".into(),
            color_range: "tv".into(),
        };
        assert!(!is_copyable(&start_trimmed, &info, &info, &s));
        assert!(is_copyable(&s.clips[0], &info, &info, &s));

        let probe = keyframe_probe_args_for("1.mp4", 50.0, 100.0);
        assert!(probe
            .windows(2)
            .any(|w| w == ["-read_intervals", "%+30,20%+30"]));
    }
}
