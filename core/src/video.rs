//! 影片串接：組 ffmpeg / yt-dlp 參數、解析它們的輸出。
//!
//! 只做純字串處理，實際執行在 app 端，這裡才能單元測試。

use serde::{Deserialize, Serialize};

/// 串接用的一段素材。`start` / `end` 為選填的裁切範圍（秒）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Clip {
    pub path: String,
    /// 原始檔案長度（秒），來自 ffprobe。
    pub duration: f64,
    pub has_audio: bool,
    #[serde(default)]
    pub start: Option<f64>,
    #[serde(default)]
    pub end: Option<f64>,
    /// 和前一段怎麼接（第一段忽略）。
    #[serde(default)]
    pub join: Join,
    /// [`ProbeInfo::copy_signature`]，判斷能不能走快速模式。
    #[serde(default)]
    pub signature: Option<String>,
    /// 顯示用名稱（「Promo 45 秒」），說明為什麼不能走快速模式時用。
    #[serde(default)]
    pub label: Option<String>,
    /// 這段的音量增益（dB），剪映的 +6 就是 6.0；0 表示不調整。
    /// 只加在需要的素材上（單集正片），YT、promo、全集的素材都已經加過了。
    #[serde(default)]
    pub gain_db: f64,
}

/// 拉高音量後用限幅器壓住峰值，避免原本就大聲的地方爆音。
/// level=false 關掉 alimiter 的自動音量，不然它會再把整體推到上限；
/// latency=1 補償限幅器預看造成的延遲，不然每段聲音會晚幾毫秒、尾巴被吃掉一點。
fn gain_filter(gain_db: f64) -> Option<String> {
    (gain_db != 0.0).then(|| {
        format!(
            "volume={}dB,alimiter=limit=0.95:level=false:latency=1",
            secs(gain_db)
        )
    })
}

/// 兩段之間的接法。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Join {
    /// 白閃過場（兩段重疊 `transition` 秒）
    #[default]
    Flash,
    /// 直接接（乾淨檔接 promo 用）
    Cut,
}

impl Clip {
    fn trim_start(&self) -> f64 {
        self.start.unwrap_or(0.0).clamp(0.0, self.duration)
    }

    pub fn trim_end(&self) -> f64 {
        self.end.unwrap_or(self.duration).clamp(0.0, self.duration)
    }

    /// 裁切後實際使用的長度。
    pub fn used_duration(&self) -> f64 {
        (self.trim_end() - self.trim_start()).max(0.0)
    }

    pub(crate) fn is_start_trimmed(&self) -> bool {
        self.trim_start() > 0.0
    }

    pub(crate) fn is_end_trimmed(&self) -> bool {
        self.trim_end() < self.duration
    }

    pub(crate) fn is_trimmed(&self) -> bool {
        self.is_start_trimmed() || self.is_end_trimmed()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Encoder {
    /// CPU 軟體編碼，任何電腦都能用
    X264,
    /// NVIDIA 顯示卡
    Nvenc,
    /// Intel 內顯
    Qsv,
    /// AMD 顯示卡
    Amf,
    /// Windows Media Foundation：透過顯示卡驅動做硬體編碼，NVIDIA／Intel／AMD 都能用。
    /// 畫質控制不如各家專用編碼器細，所以排在最後當備援。
    Mf,
}

impl Encoder {
    /// 自動偵測時依序嘗試的硬體編碼器（都失敗就用 x264）。
    pub const HARDWARE: [Encoder; 4] = [Encoder::Nvenc, Encoder::Qsv, Encoder::Amf, Encoder::Mf];

    fn codec(self) -> &'static str {
        match self {
            Encoder::X264 => "libx264",
            Encoder::Nvenc => "h264_nvenc",
            Encoder::Qsv => "h264_qsv",
            Encoder::Amf => "h264_amf",
            Encoder::Mf => "h264_mf",
        }
    }

    /// 編碼器吃的像素格式：Intel QSV 和 Media Foundation 只收 nv12。
    fn pix_fmt(self) -> &'static str {
        match self {
            Encoder::Qsv | Encoder::Mf => "nv12",
            _ => "yuv420p",
        }
    }

    /// 顯示用名稱
    pub fn label(self) -> &'static str {
        match self {
            Encoder::X264 => "CPU",
            Encoder::Nvenc => "NVIDIA",
            Encoder::Qsv => "Intel",
            Encoder::Amf => "AMD",
            Encoder::Mf => "Windows 硬體加速",
        }
    }

    /// 畫質參數：都調在「肉眼看不出差異、檔案不過大」的程度。
    fn quality_args(self) -> &'static [&'static str] {
        match self {
            Encoder::X264 => &["-preset", "veryfast", "-crf", "20"],
            Encoder::Nvenc => &["-preset", "p2", "-rc", "vbr", "-cq", "21", "-b:v", "0"],
            Encoder::Qsv => &["-preset", "medium", "-global_quality", "21"],
            Encoder::Amf => &[
                "-quality", "balanced", "-rc", "cqp", "-qp_i", "20", "-qp_p", "22",
            ],
            // hw_encoding=1：只接受硬體編碼，沒有就失敗（不要默默退回 Windows 的軟體編碼）
            Encoder::Mf => &["-hw_encoding", "1", "-b:v", "12M"],
        }
    }

    /// 偵測這台電腦能不能用此編碼器：用輸出時同一組參數編一小段 1080p 黑畫面，
    /// ffmpeg 結束碼為 0 就是可以。失敗原因在 stderr（`-v error` 只留錯誤）。
    pub fn probe_args(self) -> Vec<String> {
        let mut args = strings(&[
            "-hide_banner",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=black:s=1920x1080:r=30000/1001:d=0.5",
            "-frames:v",
            "10",
            "-pix_fmt",
        ]);
        args.push(self.pix_fmt().to_string());
        args.extend(["-c:v".into(), self.codec().to_string()]);
        args.extend(strings(self.quality_args()));
        args.extend(strings(&["-f", "null", "-"]));
        args
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RenderSpec {
    pub clips: Vec<Clip>,
    /// 閃白過場長度（秒）。
    pub transition: f64,
    pub width: u32,
    pub height: u32,
    /// ffmpeg 幀率寫法，例如 `30000/1001`（29.97）。
    pub fps: String,
    pub encoder: Encoder,
    pub output: String,
}

/// 每段在成品上的位置。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Placement {
    /// 和前一段的過場從第幾秒開始（只有閃白接法才有）
    pub transition_at: Option<f64>,
    /// 這段完全出現的時間點（閃白結束後）——章節時間就用這個
    pub visible_at: f64,
}

/// 依序算出每段在成品上的位置與成品總長。
///
/// 閃白和剪輯軟體一樣「置中在切點上」：前半段蓋在前一段的尾巴（邊播邊變白），後半段
/// 蓋在下一段的開頭（從白色裡浮出來），兩段內容都不會被推開或吃掉一整段，成品總長就是
/// 各段相加。過場從「切點 − transition/2」開始，到「切點 + transition/2」結束，
/// 結束時這段完全出現（章節時間）。
///
/// （以前整個閃白放在前一段的尾巴，等於往前偏了 transition/2：前一段最後那段畫面
/// 整個被白色蓋掉、聲音也淡掉，切點抓在最後一格乾淨畫面時最後一個字會被吃掉。）
pub fn plan(spec: &RenderSpec) -> (Vec<Placement>, f64) {
    let half = spec.transition / 2.0;
    let mut length = 0.0;
    let mut placements = Vec::with_capacity(spec.clips.len());
    for (i, clip) in spec.clips.iter().enumerate() {
        let d = clip.used_duration();
        if i == 0 {
            placements.push(Placement {
                transition_at: None,
                visible_at: 0.0,
            });
        } else if clip.join == Join::Flash {
            placements.push(Placement {
                transition_at: Some(length - half),
                visible_at: length + half,
            });
        } else {
            placements.push(Placement {
                transition_at: None,
                visible_at: length,
            });
        }
        length += d;
    }
    (placements, length)
}

/// 輸出影片總長：各段相加（閃白置中在切點上，不增不減）。
pub fn output_duration(spec: &RenderSpec) -> f64 {
    plan(spec).1
}

/// 組出整支 ffmpeg 指令（不含 ffmpeg 本身）。
///
/// 每段先統一成相同解析度、幀率、像素格式、聲音格式，再用 `xfade=fadewhite`
/// 和 `acrossfade` 串起來。沒有聲音的素材補一段等長靜音，避免 acrossfade 斷掉。
pub fn build_render_args(spec: &RenderSpec) -> Result<Vec<String>, String> {
    build_render_args_with_audio(spec, "aac")
}

/// 同 [`build_render_args`]，但可指定音訊編碼器（例如 Windows 上的 `aac_mf`）。
pub fn build_render_args_with_audio(
    spec: &RenderSpec,
    audio_codec: &str,
) -> Result<Vec<String>, String> {
    let ats: Vec<Option<String>> = plan(spec)
        .0
        .iter()
        .map(|p| p.transition_at.map(secs))
        .collect();
    let mut enc = vec!["-c:v".to_string(), spec.encoder.codec().to_string()];
    enc.extend(strings(spec.encoder.quality_args()));
    enc.extend(["-pix_fmt".to_string(), spec.encoder.pix_fmt().to_string()]);
    render_args_with_audio(spec, &ats, Some(audio_codec), &enc)
}

/// 每段聲音統一成 48k 立體聲（有增益就加上）；沒聲音的補等長靜音。`input` 是第幾個 `-i`
pub(crate) fn audio_chain(clip: &Clip, input: usize, label: &str) -> String {
    if clip.has_audio {
        let gain = gain_filter(clip.gain_db)
            .map(|g| format!(",{g}"))
            .unwrap_or_default();
        format!(
            "[{input}:a]asetpts=PTS-STARTPTS,aresample=48000,\
             aformat=sample_fmts=fltp:channel_layouts=stereo{gain}[{label}]"
        )
    } else {
        format!(
            "anullsrc=channel_layout=stereo:sample_rate=48000,atrim=0:{},aformat=sample_fmts=fltp[{label}]",
            secs(clip.used_duration())
        )
    }
}

/// 裁切過的素材在 `-i` 前面加 `-ss`／`-t`
pub(crate) fn input_args(clip: &Clip) -> Vec<String> {
    let mut args = Vec::new();
    if clip.is_trimmed() {
        args.extend([
            "-ss".into(),
            secs(clip.trim_start()),
            "-t".into(),
            secs(clip.used_duration()),
        ]);
    }
    args.extend(["-i".into(), clip.path.clone()]);
    args
}

/// [`build_render_args`] 的本體。`ats`：每段的閃白從成品第幾秒開始（寫好的字串，第一段不看）；
/// `with_audio` 關掉時只出畫面（聰明輸出的閃白小段，聲音最後整條另外做）；`enc` 是畫面編碼參數
pub(crate) fn render_args(
    spec: &RenderSpec,
    ats: &[Option<String>],
    with_audio: bool,
    enc: &[String],
) -> Result<Vec<String>, String> {
    render_args_with_audio(spec, ats, with_audio.then_some("aac"), enc)
}

fn render_args_with_audio(
    spec: &RenderSpec,
    ats: &[Option<String>],
    audio_codec: Option<&str>,
    enc: &[String],
) -> Result<Vec<String>, String> {
    let with_audio = audio_codec.is_some();
    if spec.clips.is_empty() {
        return Err("沒有任何影片".to_string());
    }
    let t = spec.transition;
    let has_flash = spec.clips.iter().skip(1).any(|c| c.join == Join::Flash);
    if has_flash && t <= 0.0 {
        return Err("閃白長度必須大於 0 秒".to_string());
    }
    for (i, clip) in spec.clips.iter().enumerate() {
        let d = clip.used_duration();
        if d <= 0.0 {
            return Err(format!("第 {} 段影片長度為 0，請檢查裁切時間", i + 1));
        }
        if has_flash && d <= t * 2.0 {
            return Err(format!("第 {} 段影片（{d:.1} 秒）比閃白過場還短", i + 1));
        }
    }

    let mut args = strings(&["-hide_banner", "-y"]);
    for clip in &spec.clips {
        args.extend(input_args(clip));
    }

    let (w, h, fps) = (spec.width, spec.height, &spec.fps);
    let mut graph = Vec::new();
    // settb=AVTB：concat 的輸出時間基準是 1/1000000，xfade 要求兩個輸入的時間基準相同，
    // 所以每段都先統一成同一個時間基準，閃白和直接接才能混著用。
    for (i, clip) in spec.clips.iter().enumerate() {
        graph.push(format!(
            "[{i}:v]setpts=PTS-STARTPTS,scale={w}:{h}:force_original_aspect_ratio=decrease,\
             pad={w}:{h}:(ow-iw)/2:(oh-ih)/2,setsar=1,fps={fps},format=yuv420p,settb=AVTB[v{i}]"
        ));
        if with_audio {
            graph.push(audio_chain(clip, i, &format!("a{i}")));
        }
    }

    // 逐段往後接。閃白：畫面用 xfade 置中在切點上——前一條尾巴、下一段開頭各補 t/2 秒
    // 定格（被白色蓋住，看不到），讓過場能從「切點 − t/2」做到「切點 + t/2」；聲音不淡入
    // 淡出，前一段完整播到切點、下一段從切點開始，直接接起來。直接接：畫面聲音都 concat。
    // xfade 的 offset 是相對於「目前已接好的那條」的長度，所以邊接邊累計。
    // xfade 輸出後要再過 fps＋settb 把時間戳整理回固定幀率：不然下一個閃白的 tpad 接在
    // xfade 後面時，補出來的定格時間戳會往回跳而被丟掉，連續閃白從第二個起每個都斷 7 格。
    let (mut v_last, mut a_last) = ("v0".to_string(), "a0".to_string());
    for (k, clip) in spec.clips.iter().enumerate().skip(1) {
        let (v_out, a_out) = (format!("vx{k}"), format!("ax{k}"));
        match (clip.join, ats.get(k).cloned().flatten()) {
            (Join::Flash, Some(at)) => {
                let hs = secs(t / 2.0);
                graph.push(format!(
                    "[{v_last}]tpad=stop_mode=clone:stop_duration={hs}[vt{k}]"
                ));
                graph.push(format!(
                    "[v{k}]tpad=start_mode=clone:start_duration={hs}[vh{k}]"
                ));
                graph.push(format!(
                    "[vt{k}][vh{k}]xfade=transition=fadewhite:duration={}:offset={},fps={fps},settb=AVTB[{v_out}]",
                    secs(t),
                    at
                ));
            }
            _ => graph.push(format!("[{v_last}][v{k}]concat=n=2:v=1:a=0[{v_out}]")),
        }
        if with_audio {
            graph.push(format!("[{a_last}][a{k}]concat=n=2:v=0:a=1[{a_out}]"));
        }
        v_last = v_out;
        a_last = a_out;
    }

    args.push("-filter_complex".into());
    args.push(graph.join(";"));
    args.extend(["-map".into(), format!("[{v_last}]")]);
    if with_audio {
        args.extend(["-map".into(), format!("[{a_last}]")]);
    }
    args.extend(enc.iter().cloned());
    if let Some(codec) = audio_codec {
        args.extend(strings(&["-c:a", codec, "-b:a", "192k"]));
    } else {
        args.push("-an".into());
    }
    args.extend(strings(&[
        "-movflags",
        "+faststart",
        "-progress",
        "pipe:1",
        "-nostats",
    ]));
    args.push(spec.output.clone());
    Ok(args)
}

/// 快速模式：全部直接接（沒有閃白）、沒有裁切、每段規格指紋相同且是目標解析度時，
/// 畫面不用重新編碼，用 concat demuxer 直接複製串接，只重新編碼聲音（為了音量增益）。
/// 30 分鐘的影片從十幾分鐘縮短到一分鐘內，畫質也完全不損失。
pub fn can_copy_video(spec: &RenderSpec) -> bool {
    copy_blockers(spec).is_empty()
}

/// 不能走快速模式的原因（白話），空的就是可以。
pub fn copy_blockers(spec: &RenderSpec) -> Vec<String> {
    let name = |i: usize, c: &Clip| {
        c.label
            .clone()
            .unwrap_or_else(|| format!("第 {} 段", i + 1))
    };
    let mut reasons = Vec::new();
    if spec.clips.iter().skip(1).any(|c| c.join == Join::Flash) {
        reasons.push("有閃白過場（閃白一定要重新編碼畫面）".to_string());
    }
    for (i, c) in spec.clips.iter().enumerate() {
        if c.is_trimmed() {
            reasons.push(format!("「{}」有設定開始／結束時間", name(i, c)));
        }
        if !c.has_audio {
            reasons.push(format!("「{}」沒有聲音", name(i, c)));
        }
    }
    let Some(first) = spec.clips.first() else {
        return reasons;
    };
    let Some(first_sig) = first.signature.as_deref() else {
        reasons.push("讀不到影片規格".to_string());
        return reasons;
    };
    let first_fields = signature_fields(first_sig);
    if first_fields.get(2) != Some(&format!("{}x{}", spec.width, spec.height)) {
        reasons.push(format!(
            "「{}」解析度是 {}，不是 {}x{}",
            name(0, first),
            first_fields.get(2).cloned().unwrap_or_default(),
            spec.width,
            spec.height
        ));
    }
    for (i, c) in spec.clips.iter().enumerate().skip(1) {
        let Some(sig) = c.signature.as_deref() else {
            reasons.push(format!("讀不到「{}」的規格", name(i, c)));
            continue;
        };
        if sig == first_sig {
            continue;
        }
        let fields = signature_fields(sig);
        let diffs: Vec<String> = SIGNATURE_NAMES
            .iter()
            .enumerate()
            .filter(|(k, _)| fields.get(*k) != first_fields.get(*k))
            .map(|(k, field)| {
                let show = |v: Option<&String>| {
                    let v = v.cloned().unwrap_or_default();
                    if k == 4 {
                        pretty_fps(&v)
                    } else if v.is_empty() {
                        "無".to_string()
                    } else {
                        v
                    }
                };
                format!(
                    "{field} {} ≠ {}",
                    show(fields.get(k)),
                    show(first_fields.get(k))
                )
            })
            .collect();
        reasons.push(format!(
            "「{}」和「{}」規格不同：{}",
            name(i, c),
            name(0, first),
            diffs.join("、")
        ));
    }
    reasons
}

const SIGNATURE_NAMES: [&str; 8] = [
    "編碼",
    "profile",
    "解析度",
    "像素格式",
    "幀率",
    "聲音編碼",
    "聲音取樣率",
    "聲道數",
];

fn signature_fields(sig: &str) -> Vec<String> {
    let mut f: Vec<String> = sig.split('|').map(str::to_string).collect();
    // 沒有聲音的指紋最後是單一個 "noaudio"，補齊成三欄方便逐欄比較
    if f.last().map(String::as_str) == Some("noaudio") {
        f.pop();
        f.extend(["無".to_string(), "無".to_string(), "無".to_string()]);
    }
    f
}

/// `30000/1001` → `29.97`、`30/1` → `30`
fn pretty_fps(rational: &str) -> String {
    match parse_rational(rational) {
        Some(v) if (v - v.round()).abs() < 0.001 => format!("{}", v.round()),
        Some(v) => format!("{v:.2}"),
        None => rational.to_string(),
    }
}

/// concat demuxer 的清單檔內容（ffconcat 格式）。
pub fn concat_list(spec: &RenderSpec) -> String {
    let mut out = String::from("ffconcat version 1.0\n");
    for clip in &spec.clips {
        // 單引號內全部照字面解讀；路徑本身的單引號要跳出來另外處理
        out.push_str(&format!("file '{}'\n", clip.path.replace('\'', "'\\''")));
    }
    out
}

/// 快速模式的 ffmpeg 參數，`list_path` 是 [`concat_list`] 寫成的檔案。
///
/// 每段都不加音量時聲音也直接複製。有段要加音量時，聲音改從各檔案另外讀進來，
/// 只對那幾段加，再接起來；每段聲音補齊或截到該檔長度，和 concat demuxer 的畫面對齊。
pub fn build_copy_args(spec: &RenderSpec, list_path: &str) -> Vec<String> {
    let mut args = strings(&["-hide_banner", "-y", "-f", "concat", "-safe", "0", "-i"]);
    args.push(list_path.to_string());
    if spec.clips.iter().all(|c| c.gain_db == 0.0) {
        args.extend(strings(&[
            "-map", "0:v:0", "-map", "0:a:0", "-c:v", "copy", "-c:a", "copy",
        ]));
    } else {
        let mut graph = Vec::new();
        for (i, clip) in spec.clips.iter().enumerate() {
            args.extend(["-i".into(), clip.path.clone()]);
            let gain = gain_filter(clip.gain_db)
                .map(|g| format!("{g},"))
                .unwrap_or_default();
            let d = secs(clip.duration);
            graph.push(format!(
                "[{}:a:0]{gain}apad=whole_dur={d},atrim=end={d}[a{i}]",
                i + 1
            ));
        }
        let inputs: String = (0..spec.clips.len()).map(|i| format!("[a{i}]")).collect();
        graph.push(format!(
            "{inputs}concat=n={}:v=0:a=1[aout]",
            spec.clips.len()
        ));
        args.push("-filter_complex".into());
        args.push(graph.join(";"));
        args.extend(strings(&[
            "-map", "0:v:0", "-map", "[aout]", "-c:v", "copy", "-c:a", "aac", "-b:a", "192k",
        ]));
    }
    args.extend(strings(&[
        "-movflags",
        "+faststart",
        "-progress",
        "pipe:1",
        "-nostats",
    ]));
    args.push(spec.output.clone());
    args
}

/// ffmpeg `-progress pipe:1` 輸出的一行，回傳目前輸出到第幾秒。
pub fn parse_progress_line(line: &str) -> Option<f64> {
    // out_time_ms 其實也是微秒（ffmpeg 的歷史包袱），兩個都當微秒處理。
    let value = line
        .strip_prefix("out_time_us=")
        .or_else(|| line.strip_prefix("out_time_ms="))?;
    let us: i64 = value.trim().parse().ok()?;
    (us >= 0).then(|| us as f64 / 1_000_000.0)
}

/// ffprobe 讀到的影片資訊。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProbeInfo {
    pub duration: f64,
    pub width: u32,
    pub height: u32,
    /// 例如 29.97
    pub fps: f64,
    pub has_audio: bool,
    /// 影音規格指紋（編碼、profile、解析度、像素格式、幀率、聲音格式）。
    /// 每段指紋都一樣時，畫面可以直接複製串接，不用重新編碼。
    pub copy_signature: String,
}

pub fn probe_args(path: &str) -> Vec<String> {
    let mut args = strings(&[
        "-v",
        "error",
        "-print_format",
        "json",
        "-show_format",
        "-show_streams",
    ]);
    args.push(path.to_string());
    args
}

/// 解析 `ffprobe -print_format json -show_format -show_streams` 的輸出。
pub fn parse_probe_json(json: &str) -> Result<ProbeInfo, String> {
    #[derive(Deserialize)]
    struct Root {
        #[serde(default)]
        streams: Vec<Stream>,
        format: Option<Format>,
    }
    #[derive(Deserialize)]
    struct Stream {
        codec_type: Option<String>,
        codec_name: Option<String>,
        profile: Option<String>,
        pix_fmt: Option<String>,
        sample_rate: Option<String>,
        channels: Option<u32>,
        width: Option<u32>,
        height: Option<u32>,
        avg_frame_rate: Option<String>,
        r_frame_rate: Option<String>,
        duration: Option<String>,
        disposition: Option<Disposition>,
    }
    #[derive(Deserialize)]
    struct Disposition {
        #[serde(default)]
        attached_pic: u8,
    }
    #[derive(Deserialize)]
    struct Format {
        duration: Option<String>,
    }

    let root: Root =
        serde_json::from_str(json).map_err(|e| format!("讀不懂 ffprobe 的輸出：{e}"))?;
    // 封面圖（attached_pic）也被當成 video stream，要跳過
    let video = root
        .streams
        .iter()
        .find(|s| {
            s.codec_type.as_deref() == Some("video")
                && s.disposition.as_ref().map_or(0, |d| d.attached_pic) == 0
        })
        .ok_or("這個檔案裡沒有影像")?;
    let has_audio = root
        .streams
        .iter()
        .any(|s| s.codec_type.as_deref() == Some("audio"));

    let duration = root
        .format
        .and_then(|f| f.duration)
        .or_else(|| video.duration.clone())
        .and_then(|d| d.parse::<f64>().ok())
        .filter(|d| *d > 0.0)
        .ok_or("讀不到影片長度")?;

    let fps = [&video.avg_frame_rate, &video.r_frame_rate]
        .into_iter()
        .flatten()
        .find_map(|r| parse_rational(r))
        .unwrap_or(0.0);

    let audio = root
        .streams
        .iter()
        .find(|s| s.codec_type.as_deref() == Some("audio"));
    let opt = |v: &Option<String>| v.clone().unwrap_or_default();
    let copy_signature = format!(
        "{}|{}|{}x{}|{}|{}|{}",
        opt(&video.codec_name),
        opt(&video.profile),
        video.width.unwrap_or(0),
        video.height.unwrap_or(0),
        opt(&video.pix_fmt),
        opt(&video.r_frame_rate),
        audio.map_or("noaudio".to_string(), |a| format!(
            "{}|{}|{}",
            opt(&a.codec_name),
            opt(&a.sample_rate),
            a.channels.unwrap_or(0)
        )),
    );

    Ok(ProbeInfo {
        duration,
        width: video.width.unwrap_or(0),
        height: video.height.unwrap_or(0),
        fps,
        has_audio,
        copy_signature,
    })
}

pub(crate) fn parse_rational(s: &str) -> Option<f64> {
    let (n, d) = s.split_once('/').unwrap_or((s, "1"));
    let (n, d): (f64, f64) = (n.parse().ok()?, d.parse().ok()?);
    (d > 0.0 && n > 0.0).then(|| n / d)
}

/// 縮圖要截的時間點：平均分布，避開頭尾（頭尾常是黑畫面）。
pub fn thumbnail_times(duration: f64, count: usize) -> Vec<f64> {
    if duration <= 0.0 || count == 0 {
        return Vec::new();
    }
    let step = duration / count as f64;
    (0..count).map(|i| step * (i as f64 + 0.5)).collect()
}

/// 截一張縮圖（輸出到 stdout 的 JPEG）。`-ss` 放在 `-i` 前面是快速跳轉，長影片也只要零點幾秒。
pub fn thumbnail_args(path: &str, at: f64, height: u32) -> Vec<String> {
    let mut args = strings(&["-hide_banner", "-v", "error", "-ss"]);
    args.push(secs(at));
    args.extend(["-i".into(), path.to_string()]);
    args.extend(strings(&["-frames:v", "1", "-vf"]));
    args.push(format!("scale=-2:{height}"));
    args.extend(strings(&[
        "-q:v", "6", "-f", "image2", "-c:v", "mjpeg", "pipe:1",
    ]));
    args
}

/// yt-dlp 下載參數：最高 1080p、合併成 mp4，進度一行一行印出來方便解析，
/// 最後印出存檔路徑。
pub fn ytdlp_args(url: &str, output_template: &str, ffmpeg_dir: &str) -> Vec<String> {
    let mut args = strings(&[
        // 優先 H.264（avc1）＋AAC（mp4a）：YouTube 同一支影片也有 VP9、AV1，沒指定編碼常會抓到 VP9，
        // 跟電視台的 H.264 素材規格不同、解碼也慢。1080p 以內 YouTube 一定有 avc1，找不到才退而求其次。
        "-f",
        "bv*[vcodec^=avc1][height<=1080]+ba[acodec^=mp4a]/bv*[vcodec^=avc1][height<=1080]+ba/bv*[height<=1080]+ba/b[height<=1080]/b",
        "--merge-output-format",
        "mp4",
        "--no-playlist",
        "--newline",
        // --print 會默認 --simulate 和 --quiet，要明確關掉模擬、打開進度
        "--no-simulate",
        "--progress",
        "--progress-template",
        "download:PROGRESS %(progress._percent_str)s",
        "--print",
        "video:ID %(id)s",
        "--print",
        "after_move:FILEPATH %(filepath)s",
        "--ffmpeg-location",
    ]);
    args.push(ffmpeg_dir.to_string());
    args.extend(["-o".into(), output_template.to_string(), url.to_string()]);
    args
}

pub enum YtdlpLine {
    /// 0–100
    Progress(f64),
    /// 影片 id；已下載過時 yt-dlp 可能不印 FILEPATH，用 id 找檔案
    Id(String),
    FilePath(String),
}

pub fn parse_ytdlp_line(line: &str) -> Option<YtdlpLine> {
    if let Some(rest) = line.strip_prefix("PROGRESS ") {
        let pct: f64 = rest.trim().trim_end_matches('%').trim().parse().ok()?;
        return Some(YtdlpLine::Progress(pct));
    }
    if let Some(id) = line.strip_prefix("ID ") {
        return Some(YtdlpLine::Id(id.trim().to_string()));
    }
    line.strip_prefix("FILEPATH ")
        .map(|p| YtdlpLine::FilePath(p.trim().to_string()))
}

/// 拿掉 Windows 檔名不允許的字元（全形標點可以用，不用換）。
pub fn sanitize_file_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    // Windows 不允許結尾是空白或句點
    cleaned.trim().trim_end_matches(['.', ' ']).to_string()
}

pub(crate) fn secs(v: f64) -> String {
    let s = format!("{v:.3}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s.is_empty() {
        "0".to_string()
    } else {
        s.to_string()
    }
}

pub(crate) fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clip(path: &str, duration: f64) -> Clip {
        Clip {
            path: path.into(),
            duration,
            has_audio: true,
            start: None,
            end: None,
            join: Join::Flash,
            signature: Some("h264|High|1920x1080|yuv420p|30000/1001|aac|48000|2".into()),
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
            encoder: Encoder::X264,
            output: "out.mp4".into(),
        }
    }

    #[test]
    fn plan_places_flash_and_cut_joins() {
        // 全集：第一段 ｜ promo20 ⚡ 第二段 ⚡ 第三段 ｜ promo45
        let mut clips = vec![
            clip("s1", 600.0),
            clip("p20", 20.0),
            clip("s2", 300.0),
            clip("s3", 400.0),
            clip("p45", 45.0),
        ];
        clips[1].join = Join::Cut;
        clips[4].join = Join::Cut;
        let (places, total) = plan(&spec(clips));
        let visible: Vec<f64> = places.iter().map(|p| p.visible_at).collect();
        // 閃白置中在切點：第二段的切點在 620，過場 619.75–620.25
        assert_eq!(visible, vec![0.0, 600.0, 620.25, 920.25, 1320.0]);
        assert_eq!(places[2].transition_at, Some(619.75));
        assert_eq!(places[1].transition_at, None);
        assert_eq!(total, 1365.0);
    }

    #[test]
    fn output_duration_is_the_sum_of_clips() {
        let s = spec(vec![clip("a", 60.0), clip("b", 20.0), clip("c", 45.0)]);
        assert_eq!(output_duration(&s), 125.0);
    }

    #[test]
    fn three_clip_graph_chains_xfade_and_acrossfade() {
        let s = spec(vec![
            clip("main.mp4", 60.0),
            clip("yt.mp4", 20.0),
            clip("promo.mp4", 45.0),
        ]);
        let args = build_render_args(&s).unwrap();
        let graph = &args[args.iter().position(|a| a == "-filter_complex").unwrap() + 1];
        assert!(graph.contains("[v0]tpad=stop_mode=clone:stop_duration=0.25[vt1]"));
        assert!(graph.contains("[v1]tpad=start_mode=clone:start_duration=0.25[vh1]"));
        assert!(graph.contains("[vt1][vh1]xfade=transition=fadewhite:duration=0.5:offset=59.75,fps=30000/1001,settb=AVTB[vx1]"));
        // 第二個閃白的 tpad 接的是已經整理過時間戳的 xfade 輸出（上面 [vx1] 結尾是 settb）
        assert!(graph.contains("[vx1]tpad=stop_mode=clone:stop_duration=0.25[vt2]"));
        assert!(graph.contains("[vt2][vh2]xfade=transition=fadewhite:duration=0.5:offset=79.75,fps=30000/1001,settb=AVTB[vx2]"));
        assert!(graph.contains("[a0][a1]concat=n=2:v=0:a=1[ax1]"));
        assert!(graph.contains("[ax1][a2]concat=n=2:v=0:a=1[ax2]"));
        assert!(
            !graph.contains("acrossfade"),
            "audio is not faded at a flash"
        );
        assert!(graph.contains("fps=30000/1001"));
        assert!(args.windows(2).any(|w| w == ["-map", "[vx2]"]));
        assert!(args.windows(2).any(|w| w == ["-map", "[ax2]"]));
        assert_eq!(args.last().unwrap(), "out.mp4");
        assert_eq!(args.iter().filter(|a| *a == "-i").count(), 3);
    }

    #[test]
    fn cut_join_uses_concat_and_shifts_later_offsets() {
        // 單集：完整影片 ⚡ YT ｜ promo45
        let mut promo = clip("promo45.mp4", 45.0);
        promo.join = Join::Cut;
        let s = spec(vec![clip("main.mp4", 60.0), clip("yt.mp4", 20.0), promo]);
        let args = build_render_args(&s).unwrap();
        let graph = &args[args.iter().position(|a| a == "-filter_complex").unwrap() + 1];
        assert!(graph.contains("[vt1][vh1]xfade=transition=fadewhite:duration=0.5:offset=59.75,fps=30000/1001,settb=AVTB[vx1]"));
        assert!(graph.contains("[vx1][v2]concat=n=2:v=1:a=0[vx2]"));
        assert!(graph.contains("[ax1][a2]concat=n=2:v=0:a=1[ax2]"));
        assert_eq!(output_duration(&s), 125.0);
    }

    #[test]
    fn all_cut_joins_need_no_transition_length() {
        let mut b = clip("b", 0.8);
        b.join = Join::Cut;
        let mut s = spec(vec![clip("a", 60.0), b]);
        s.transition = 0.0;
        assert!(build_render_args(&s).is_ok());
    }

    #[test]
    fn gain_only_applies_to_marked_clips() {
        // 單集：正片 +6 ⚡ YT ｜ promo45，YT 和 promo 不加
        let mut main = clip("main.mp4", 60.0);
        main.gain_db = 6.0;
        let mut promo = clip("promo45.mp4", 45.0);
        promo.join = Join::Cut;
        let s = spec(vec![main, clip("yt.mp4", 20.0), promo]);
        let args = build_render_args(&s).unwrap();
        let graph = &args[args.iter().position(|a| a == "-filter_complex").unwrap() + 1];
        assert!(
            graph.contains("stereo,volume=6dB,alimiter=limit=0.95:level=false:latency=1[a0]"),
            "{graph}"
        );
        assert!(graph.contains("channel_layouts=stereo[a1]"));
        assert!(graph.contains("channel_layouts=stereo[a2]"));
        assert_eq!(graph.matches("volume=").count(), 1);
        assert!(args.windows(2).any(|w| w == ["-map", "[ax2]"]));

        // 全集：都不加就完全沒有音量濾鏡
        let s = spec(vec![clip("a", 60.0), clip("b", 20.0)]);
        assert!(!build_render_args(&s)
            .unwrap()
            .iter()
            .any(|a| a.contains("volume=")));
    }

    #[test]
    fn trimmed_clip_seeks_input_and_uses_trimmed_length() {
        let mut yt = clip("yt.mp4", 300.0);
        yt.start = Some(30.0);
        yt.end = Some(90.0);
        let s = spec(vec![clip("main.mp4", 60.0), yt, clip("promo.mp4", 20.0)]);
        let args = build_render_args(&s).unwrap();
        let i = args.iter().position(|a| a == "yt.mp4").unwrap();
        assert_eq!(&args[i - 5..i], ["-ss", "30", "-t", "60", "-i"]);
        let graph = &args[args.iter().position(|a| a == "-filter_complex").unwrap() + 1];
        assert!(
            graph.contains("offset=119.75,fps=30000/1001,settb=AVTB[vx2]"),
            "{graph}"
        ); // 切點在 60 + 60，過場置中
    }

    #[test]
    fn silent_clip_gets_generated_silence() {
        let mut promo = clip("promo.mp4", 20.0);
        promo.has_audio = false;
        let args = build_render_args(&spec(vec![clip("main.mp4", 60.0), promo])).unwrap();
        let graph = &args[args.iter().position(|a| a == "-filter_complex").unwrap() + 1];
        assert!(graph.contains("anullsrc=channel_layout=stereo:sample_rate=48000,atrim=0:20"));
        assert!(!graph.contains("[1:a]"));
    }

    #[test]
    fn single_clip_is_just_normalized() {
        let args = build_render_args(&spec(vec![clip("main.mp4", 60.0)])).unwrap();
        assert!(args.windows(2).any(|w| w == ["-map", "[v0]"]));
        assert!(!args.iter().any(|a| a.contains("xfade")));
    }

    #[test]
    fn rejects_bad_specs() {
        assert!(build_render_args(&spec(vec![])).is_err());
        assert!(build_render_args(&spec(vec![clip("a", 60.0), clip("b", 0.8)])).is_err());
        let mut s = spec(vec![clip("a", 60.0), clip("b", 20.0)]);
        s.transition = 0.0;
        assert!(build_render_args(&s).is_err());
    }

    #[test]
    fn hardware_encoder_args() {
        let mut s = spec(vec![clip("a", 60.0), clip("b", 20.0)]);
        s.encoder = Encoder::Nvenc;
        let args = build_render_args(&s).unwrap();
        assert!(args.windows(2).any(|w| w == ["-c:v", "h264_nvenc"]));
        assert!(Encoder::Qsv.probe_args().contains(&"h264_qsv".to_string()));

        s.encoder = Encoder::Qsv;
        let args = build_render_args(&s).unwrap();
        assert!(args.windows(2).any(|w| w == ["-pix_fmt", "nv12"]));

        let mf = Encoder::Mf.probe_args();
        assert!(mf.windows(2).any(|w| w == ["-c:v", "h264_mf"]));
        assert!(mf.windows(2).any(|w| w == ["-hw_encoding", "1"]));
        assert_eq!(Encoder::HARDWARE.last(), Some(&Encoder::Mf));
    }

    #[test]
    fn copy_mode_only_when_all_cut_untrimmed_and_identical() {
        let mut promo = clip("promo45.mp4", 45.0);
        promo.join = Join::Cut;
        let s = spec(vec![clip("main.mp4", 1800.0), promo.clone()]);
        assert!(can_copy_video(&s));

        // 有閃白（接 YT）就不行
        let s2 = spec(vec![
            clip("main.mp4", 1800.0),
            clip("yt.mp4", 60.0),
            promo.clone(),
        ]);
        assert!(!can_copy_video(&s2));

        // 規格不同就不行
        let mut other = promo.clone();
        other.signature = Some("h264|Main|1920x1080|yuv420p|30/1|aac|44100|2".into());
        assert!(!can_copy_video(&spec(vec![
            clip("main.mp4", 1800.0),
            other
        ])));

        // 不是 1080p 就不行（輸出規格要 1920×1080）
        let mut small = clip("main.mp4", 1800.0);
        small.signature = Some("h264|High|1280x720|yuv420p|30000/1001|aac|48000|2".into());
        let mut small_promo = promo.clone();
        small_promo.signature = small.signature.clone();
        assert!(!can_copy_video(&spec(vec![small, small_promo])));

        // 沒有聲音、或有裁切就不行
        let mut silent = promo.clone();
        silent.has_audio = false;
        assert!(!can_copy_video(&spec(vec![
            clip("main.mp4", 1800.0),
            silent
        ])));
        let mut trimmed = promo;
        trimmed.end = Some(10.0);
        assert!(!can_copy_video(&spec(vec![
            clip("main.mp4", 1800.0),
            trimmed
        ])));
    }

    #[test]
    fn blockers_explain_why_copy_mode_is_off() {
        let mut promo = clip("promo45.mp4", 45.0);
        promo.join = Join::Cut;
        promo.label = Some("Promo 45 秒".into());
        promo.signature = Some("h264|High|1920x1080|yuv420p|30/1|aac|48000|2".into());
        let mut main = clip("main.mp4", 300.0);
        main.label = Some("測試3".into());
        let r = copy_blockers(&spec(vec![main.clone(), promo.clone()]));
        assert_eq!(
            r,
            vec!["「Promo 45 秒」和「測試3」規格不同：幀率 30 ≠ 29.97"]
        );

        let r = copy_blockers(&spec(vec![main.clone(), clip("yt.mp4", 60.0)]));
        assert_eq!(r, vec!["有閃白過場（閃白一定要重新編碼畫面）"]);

        promo.signature = main.signature.clone();
        assert!(copy_blockers(&spec(vec![main, promo])).is_empty());
    }

    #[test]
    fn copy_args_and_list() {
        let mut promo = clip("C:\\promo\\it's.mp4", 45.0);
        promo.join = Join::Cut;
        let s = spec(vec![clip("C:\\video\\main.mp4", 1800.0), promo]);
        assert_eq!(
            concat_list(&s),
            "ffconcat version 1.0\nfile 'C:\\video\\main.mp4'\nfile 'C:\\promo\\it'\\''s.mp4'\n"
        );
        // 都不加音量（全集）：聲音也直接複製
        let args = build_copy_args(&s, "list.txt");
        assert!(args.windows(2).any(|w| w == ["-c:v", "copy"]));
        assert!(args.windows(2).any(|w| w == ["-c:a", "copy"]));
        assert!(!args.iter().any(|a| a.contains("volume=")));
        assert_eq!(args.iter().filter(|a| *a == "-i").count(), 1);
        assert_eq!(args.last().unwrap(), "out.mp4");
    }

    #[test]
    fn copy_args_gain_only_marked_clips() {
        let mut main = clip("main.mp4", 1800.0);
        main.gain_db = 6.0;
        let mut promo = clip("promo45.mp4", 45.0);
        promo.join = Join::Cut;
        let args = build_copy_args(&spec(vec![main, promo]), "list.txt");
        let graph = &args[args.iter().position(|a| a == "-filter_complex").unwrap() + 1];
        assert_eq!(
            graph,
            "[1:a:0]volume=6dB,alimiter=limit=0.95:level=false:latency=1,apad=whole_dur=1800,atrim=end=1800[a0];\
             [2:a:0]apad=whole_dur=45,atrim=end=45[a1];[a0][a1]concat=n=2:v=0:a=1[aout]"
        );
        assert!(args.windows(2).any(|w| w == ["-map", "0:v:0"]));
        assert!(args.windows(2).any(|w| w == ["-map", "[aout]"]));
        assert!(args.windows(2).any(|w| w == ["-c:v", "copy"]));
        assert!(args.windows(2).any(|w| w == ["-c:a", "aac"]));
        assert_eq!(args.iter().filter(|a| *a == "-i").count(), 3);
    }

    #[test]
    fn progress_lines() {
        assert_eq!(parse_progress_line("out_time_us=59500000"), Some(59.5));
        assert_eq!(parse_progress_line("out_time_ms=1000000"), Some(1.0));
        assert_eq!(parse_progress_line("out_time_us=N/A"), None);
        assert_eq!(parse_progress_line("frame=10"), None);
    }

    #[test]
    fn probe_json() {
        let json = r#"{"streams":[
            {"codec_type":"video","codec_name":"h264","profile":"High","pix_fmt":"yuv420p","width":1920,"height":1080,"avg_frame_rate":"30000/1001","r_frame_rate":"30000/1001"},
            {"codec_type":"audio","codec_name":"aac","sample_rate":"48000","channels":2},
            {"codec_type":"video","width":600,"height":600,"disposition":{"attached_pic":1}}
        ],"format":{"duration":"1935.402000"}}"#;
        let p = parse_probe_json(json).unwrap();
        assert_eq!((p.width, p.height), (1920, 1080));
        assert!((p.fps - 29.97).abs() < 0.01);
        assert!(p.has_audio);
        assert!((p.duration - 1935.402).abs() < 1e-6);
        assert_eq!(
            p.copy_signature,
            "h264|High|1920x1080|yuv420p|30000/1001|aac|48000|2"
        );
    }

    #[test]
    fn probe_json_without_video_fails() {
        assert!(parse_probe_json(
            r#"{"streams":[{"codec_type":"audio"}],"format":{"duration":"3"}}"#
        )
        .is_err());
    }

    #[test]
    fn thumbnails_spread_evenly() {
        assert_eq!(thumbnail_times(100.0, 4), vec![12.5, 37.5, 62.5, 87.5]);
        assert!(thumbnail_times(0.0, 4).is_empty());
    }

    #[test]
    fn ytdlp_lines() {
        assert!(
            matches!(parse_ytdlp_line("PROGRESS  42.3%"), Some(YtdlpLine::Progress(p)) if (p - 42.3).abs() < 1e-9)
        );
        assert!(
            matches!(parse_ytdlp_line("FILEPATH C:\\x\\abc.mp4"), Some(YtdlpLine::FilePath(p)) if p == "C:\\x\\abc.mp4")
        );
        assert!(
            matches!(parse_ytdlp_line("ID dQw4w9WgXcQ"), Some(YtdlpLine::Id(i)) if i == "dQw4w9WgXcQ")
        );
        assert!(parse_ytdlp_line("[youtube] abc: Downloading webpage").is_none());
        let args = ytdlp_args("https://youtu.be/x", "/tmp/%(id)s.%(ext)s", "/tools");
        assert!(args.contains(&"--no-simulate".to_string()));
        let format = &args[args.iter().position(|a| a == "-f").unwrap() + 1];
        assert!(
            format.starts_with("bv*[vcodec^=avc1][height<=1080]+ba[acodec^=mp4a]"),
            "{format}"
        );
        assert_eq!(args.last().unwrap(), "https://youtu.be/x");
    }

    #[test]
    fn file_names() {
        assert_eq!(
            sanitize_file_name(
                "Intel「逆轉王牌」爆炸！？ 魏哲家嗆：食物【關鍵時刻】20261016-1張炤和"
            ),
            "Intel「逆轉王牌」爆炸！？ 魏哲家嗆：食物【關鍵時刻】20261016-1張炤和"
        );
        assert_eq!(sanitize_file_name("a/b:c?. "), "a_b_c_");
    }
}
