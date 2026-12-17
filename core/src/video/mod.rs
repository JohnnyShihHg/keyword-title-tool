//! 影片串接：組 ffmpeg / yt-dlp 參數、解析它們的輸出。
//!
//! 只做純字串處理，實際執行在 app 端，這裡才能單元測試。

use serde::{Deserialize, Serialize};

mod probe;

pub(crate) use probe::parse_rational;
pub use probe::*;

#[cfg(test)]
mod tests;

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
    /// 這段的音量增益（dB），0 表示不調整。
    #[serde(default)]
    pub gain_db: f64,
}

/// 拉高音量後用限幅器壓住峰值：level=false 關自動音量，latency=1 補償預看延遲。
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
    /// Windows Media Foundation（備援硬體編碼）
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

    fn quality_args(self) -> &'static [&'static str] {
        match self {
            Encoder::X264 => &["-preset", "veryfast", "-crf", "20"],
            Encoder::Nvenc => &["-preset", "p2", "-rc", "vbr", "-cq", "21", "-b:v", "0"],
            Encoder::Qsv => &["-preset", "medium", "-global_quality", "21"],
            Encoder::Amf => &[
                "-quality", "balanced", "-rc", "cqp", "-qp_i", "20", "-qp_p", "22",
            ],
            // hw_encoding=1：只接受硬體編碼，沒有就失敗（不要默默退回軟體編碼）
            Encoder::Mf => &["-hw_encoding", "1", "-b:v", "12M"],
        }
    }

    /// 偵測這台電腦能不能用此編碼器：編一小段 1080p 黑畫面，結束碼為 0 就是可以。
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

/// 依序算出每段在成品上的位置與成品總長（閃白置中在切點上，不增不減）。
pub fn plan(spec: &RenderSpec) -> (Vec<Placement>, f64) {
    let half = spec.transition / 2.0;
    let mut length = 0.0;
    let mut placements = Vec::with_capacity(spec.clips.len());
    for (i, clip) in spec.clips.iter().enumerate() {
        let d = clip.used_duration();
        let (transition_at, visible_at) = if i == 0 {
            (None, 0.0)
        } else if clip.join == Join::Flash {
            (Some(length - half), length + half)
        } else {
            (None, length)
        };
        placements.push(Placement {
            transition_at,
            visible_at,
        });
        length += d;
    }
    (placements, length)
}

/// 輸出影片總長：各段相加（閃白置中在切點上，不增不減）。
pub fn output_duration(spec: &RenderSpec) -> f64 {
    plan(spec).1
}

/// 組出整支 ffmpeg 指令（不含 ffmpeg 本身）。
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

/// [`build_render_args`] 的本體。`ats`：每段的閃白從成品第幾秒開始；`with_audio` 關掉時只出畫面。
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
    // settb=AVTB：concat 輸出時間基準是 1/1000000，xfade 要求輸入相同時間基準，先統一
    for (i, clip) in spec.clips.iter().enumerate() {
        graph.push(format!(
            "[{i}:v]setpts=PTS-STARTPTS,scale={w}:{h}:force_original_aspect_ratio=decrease,\
             pad={w}:{h}:(ow-iw)/2:(oh-ih)/2,setsar=1,fps={fps},format=yuv420p,settb=AVTB[v{i}]"
        ));
        if with_audio {
            graph.push(audio_chain(clip, i, &format!("a{i}")));
        }
    }

    // 逐段往後接；xfade 後再過 fps＋settb 整理時間戳，避免連續閃白的 tpad 補格時間戳跳掉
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
    push_output_flags(&mut args, true, &spec.output);
    Ok(args)
}

/// 快速模式：全部直接接、無裁切、每段指紋相同且符合目標解析度時，畫面直接複製串接。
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

/// ffconcat 單引號內全部照字面解讀；路徑本身的單引號要跳出來另外處理。
pub(crate) fn escape_ffconcat_path(path: &str) -> String {
    path.replace('\'', "'\\''")
}

/// concat demuxer 的清單檔內容（ffconcat 格式）。
pub fn concat_list(spec: &RenderSpec) -> String {
    let mut out = String::from("ffconcat version 1.0\n");
    for clip in &spec.clips {
        out.push_str(&format!("file '{}'\n", escape_ffconcat_path(&clip.path)));
    }
    out
}

/// `[a0][a1]...concat=n=N:v=0:a=1[aout]` 串接音軌。
pub(crate) fn concat_audio_chain(count: usize) -> String {
    let inputs: String = (0..count).map(|i| format!("[a{i}]")).collect();
    format!("{inputs}concat=n={count}:v=0:a=1[aout]")
}

/// 結尾共用輸出旗標（`-movflags +faststart` 選填、進度輸出與輸出檔路徑）。
pub(crate) fn push_output_flags(args: &mut Vec<String>, faststart: bool, output: &str) {
    if faststart {
        args.extend(strings(&["-movflags", "+faststart"]));
    }
    args.extend(strings(&["-progress", "pipe:1", "-nostats"]));
    args.push(output.to_string());
}

/// 快速模式的 ffmpeg 參數，`list_path` 是 [`concat_list`] 寫成的檔案。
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
        graph.push(concat_audio_chain(spec.clips.len()));
        args.push("-filter_complex".into());
        args.push(graph.join(";"));
        args.extend(strings(&[
            "-map", "0:v:0", "-map", "[aout]", "-c:v", "copy", "-c:a", "aac", "-b:a", "192k",
        ]));
    }
    push_output_flags(&mut args, true, &spec.output);
    args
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
