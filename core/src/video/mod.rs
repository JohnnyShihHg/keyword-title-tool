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
            Encoder::X264 => &[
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
            ],
            Encoder::Nvenc => &[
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
            ],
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
    /// 強制統一成全集直拷標準規格（29.97fps、Main、bt709、AAC 48kHz stereo）
    #[serde(default)]
    pub force_standard: bool,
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
    enc.extend([
        "-r".to_string(),
        spec.fps.clone(),
        "-colorspace".to_string(),
        "bt709".to_string(),
        "-color_primaries".to_string(),
        "bt709".to_string(),
        "-color_trc".to_string(),
        "bt709".to_string(),
        "-color_range".to_string(),
        "tv".to_string(),
    ]);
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
    let force_bt709 = enc.iter().any(|a| a == "-colorspace");
    let color_params = if force_bt709 {
        ",setparams=colorspace=bt709:color_primaries=bt709:color_trc=bt709:range=tv"
    } else {
        ""
    };
    let mut graph = Vec::new();
    // settb=AVTB：concat 輸出時間基準是 1/1000000，xfade 要求輸入相同時間基準，先統一
    for (i, clip) in spec.clips.iter().enumerate() {
        graph.push(format!(
            "[{i}:v]setpts=PTS-STARTPTS,scale={w}:{h}:force_original_aspect_ratio=decrease,\
             pad={w}:{h}:(ow-iw)/2:(oh-ih)/2,setsar=1,fps={fps},format=yuv420p{color_params},settb=AVTB[v{i}]"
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
    if first_fields.first().map(String::as_str) != Some("h264") {
        reasons.push(format!(
            "「{}」編碼是 {}，不是 h264",
            name(0, first),
            first_fields.first().cloned().unwrap_or_default()
        ));
    }
    if first_fields.get(3).map(String::as_str) != Some("yuv420p") {
        reasons.push(format!(
            "「{}」像素格式是 {}，不是 yuv420p",
            name(0, first),
            first_fields.get(3).cloned().unwrap_or_default()
        ));
    }
    if first_fields
        .get(4)
        .and_then(|f| crate::smart_render::canonical_smart_fps(f))
        .is_none()
    {
        reasons.push(format!(
            "「{}」幀率是 {}，不是 29.97 或 30fps",
            name(0, first),
            pretty_fps(first_fields.get(4).map(String::as_str).unwrap_or(""))
        ));
    }
    if spec.force_standard {
        let fps = first_fields.get(4).map(String::as_str).unwrap_or("");
        if !crate::smart_render::same_fps(fps, crate::smart_render::SMART_FPS_NTSC) {
            reasons.push(format!(
                "已啟用統一全集直拷規格：來源幀率 {} ≠ 29.97",
                pretty_fps(fps)
            ));
        }
        let profile = first_fields.get(1).map(String::as_str).unwrap_or("");
        if !profile.eq_ignore_ascii_case("Main") {
            reasons.push(format!("已啟用統一全集直拷規格：profile {profile} ≠ Main"));
        }
        let audio = (
            first_fields.get(5).map(String::as_str).unwrap_or(""),
            first_fields.get(6).map(String::as_str).unwrap_or(""),
            first_fields.get(7).map(String::as_str).unwrap_or(""),
        );
        if audio != ("aac", "48000", "2") {
            reasons.push(format!(
                "已啟用統一全集直拷規格：聲音 {} {}Hz {}ch ≠ aac 48000Hz 2ch",
                audio.0, audio.1, audio.2
            ));
        }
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
pub fn pretty_fps(rational: &str) -> String {
    match parse_rational(rational) {
        Some(v) if (v - v.round()).abs() < 0.001 => format!("{}", v.round()),
        Some(v) => format!("{v:.2}"),
        None => rational.to_string(),
    }
}

/// 同資料夾內可互相切換的 promo 候選檔（路徑與 ffprobe 規格指紋）
#[derive(Debug, Clone, PartialEq)]
pub struct PromoCandidate {
    pub path: String,
    pub signature: String,
}

/// 支援在檔名尾端辨識的常見幀率字樣（括號內可省略 `fps`，底線／連字號後需帶 `fps` 或 `p` 避免誤傷秒數）
const KNOWN_FPS_TAGS: [&str; 8] = ["23.976", "24", "25", "29.97", "30", "50", "59.94", "60"];

/// 影片副檔名白名單（與前端 `VIDEO_EXTENSIONS` 一致）
const PROMO_VIDEO_EXTS: [&str; 7] = ["mp4", "mov", "mkv", "m4v", "avi", "mxf", "webm"];

fn is_known_fps_token(raw: &str, require_unit: bool) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    let (num, has_unit) = if let Some(s) = lower.strip_suffix("fps") {
        (s.trim(), true)
    } else if let Some(s) = lower.strip_suffix('p') {
        (s.trim(), true)
    } else {
        (lower.as_str(), false)
    };
    if require_unit && !has_unit {
        return false;
    }
    KNOWN_FPS_TAGS.contains(&num)
}

/// 取出 promo 檔名去掉副檔名與尾端 FPS 標記後的基底名稱（小寫 ASCII），用來找同資料夾的同系列 promo。
/// 例：`new_關鍵PROMO會員45秒(30FPS).mp4` 與 `new_關鍵PROMO會員45秒.mp4` 都會得到 `new_關鍵promo會員45秒`；
/// `new_關鍵PROMO會員45秒_舊版.mp4` 不會被當成同系列。
pub fn promo_base_stem(file_name: &str) -> String {
    let stem = file_name
        .rsplit_once('.')
        .map_or(file_name, |(s, _)| s)
        .trim();
    let stripped = strip_trailing_fps_tag(stem);
    stripped
        .trim_end_matches([' ', '_', '-'])
        .to_ascii_lowercase()
}

fn strip_trailing_fps_tag(stem: &str) -> &str {
    // 1. 尾端括號形式：`...(30FPS)`、`...（29.97）`、`... (30 fps)`
    for (open, close) in [('(', ')'), ('（', '）')] {
        if let Some(before_close) = stem.strip_suffix(close) {
            if let Some((head, inner)) = before_close.rsplit_once(open) {
                if !head.trim().is_empty() && is_known_fps_token(inner, false) {
                    return head;
                }
            }
        }
    }
    // 2. 分隔符＋單位形式：`..._30FPS`、`...-29.97fps`、`... 30p`
    for sep in ['_', '-', ' '] {
        if let Some((head, tail)) = stem.rsplit_once(sep) {
            if !head.trim().is_empty() && is_known_fps_token(tail, true) {
                return head;
            }
        }
    }
    stem
}

/// 判斷 `candidate_name` 是否與 `configured_name` 屬於同一支 promo 的不同 FPS 版本。
pub fn is_promo_sibling(configured_name: &str, candidate_name: &str) -> bool {
    let ext_ok = candidate_name
        .rsplit_once('.')
        .map(|(_, e)| PROMO_VIDEO_EXTS.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false);
    if !ext_ok {
        return false;
    }
    let base = promo_base_stem(configured_name);
    !base.is_empty() && base == promo_base_stem(candidate_name)
}

/// 判斷 `cand_fps` 是否為 `target_fps` 的整數倍（例如 59.94fps = 2 × 29.97fps、60fps = 2 × 30fps）：
/// 轉成目標幀率時可做整數比抽格，不產生不均勻掉格抖動。
fn is_integer_fps_multiple(cand_fps: &str, target_fps: &str) -> bool {
    let Some((cn, cd)) = parse_rational_u128(cand_fps) else {
        return false;
    };
    let Some((tn, td)) = parse_rational_u128(target_fps) else {
        return false;
    };
    // (cn / cd) / (tn / td) = (cn * td) / (cd * tn) 為 ≥ 2 的整數
    let num = cn * td;
    let den = cd * tn;
    den > 0 && num >= den * 2 && num % den == 0
}

fn parse_rational_u128(s: &str) -> Option<(u128, u128)> {
    let trimmed = s.trim();
    let (n, d) = trimmed.split_once('/').unwrap_or((trimmed, "1"));
    let (n, d): (u128, u128) = (n.parse().ok()?, d.parse().ok()?);
    (n > 0 && d > 0).then_some((n, d))
}

/// 依主體素材的規格指紋與目標幀率，從同系列 promo 候選中挑出最佳化輸出的一個：
/// 1. 指紋完全一致（單集直接快速直拷、全集聰明直拷連 promo 免重編）
/// 2. 同解析度 H.264 yuv420p 且幀率完全一致
/// 3. 幀率為目標的整數倍（如 59.94fps → 29.97fps 剛好 2:1 抽格不抖動）
/// 4. 聲音規格／取樣率一致（例如 48kHz 對 29.97fps、44.1kHz 對 30fps）
/// 5. 同分時維持使用者原本設定的檔案
pub fn pick_best_promo<'a>(
    configured_path: &str,
    candidates: &'a [PromoCandidate],
    target_sig: Option<&str>,
    target_fps: &str,
) -> Option<&'a PromoCandidate> {
    if candidates.is_empty() {
        return None;
    }
    let effective_fps = if !target_fps.is_empty() {
        target_fps
    } else if let Some(sig) = target_sig {
        sig.split('|').nth(4).unwrap_or("")
    } else {
        ""
    };
    if effective_fps.is_empty() && target_sig.is_none() {
        return candidates
            .iter()
            .find(|c| c.path == configured_path)
            .or_else(|| candidates.first());
    }
    let target_fields = target_sig.map(signature_fields);
    let want_size = target_fields
        .as_ref()
        .and_then(|f| f.get(2))
        .map(String::as_str)
        .unwrap_or("1920x1080");

    let score = |c: &PromoCandidate| -> (u8, u8, u8, u8) {
        let exact_sig = u8::from(target_sig == Some(c.signature.as_str()));
        let f = signature_fields(&c.signature);
        let c_codec = f.first().map(String::as_str).unwrap_or("");
        let c_size = f.get(2).map(String::as_str).unwrap_or("");
        let c_pix = f.get(3).map(String::as_str).unwrap_or("");
        let c_fps = f.get(4).map(String::as_str).unwrap_or("");

        let video_fps =
            if !effective_fps.is_empty() && crate::smart_render::same_fps(c_fps, effective_fps) {
                if c_codec == "h264" && c_pix == "yuv420p" && c_size == want_size {
                    3
                } else {
                    2
                }
            } else if !effective_fps.is_empty() && is_integer_fps_multiple(c_fps, effective_fps) {
                1
            } else {
                0
            };

        let audio = match &target_fields {
            Some(tf) if tf.len() >= 8 && f.len() >= 8 => {
                if f[5..8] == tf[5..8] {
                    2
                } else if f[6] == tf[6] {
                    1
                } else {
                    0
                }
            }
            _ => {
                let want_sr = if crate::smart_render::same_fps(
                    effective_fps,
                    crate::smart_render::SMART_FPS_NTSC,
                ) {
                    "48000"
                } else {
                    ""
                };
                u8::from(!want_sr.is_empty() && f.get(6).map(String::as_str) == Some(want_sr))
            }
        };

        let configured = u8::from(c.path == configured_path);
        (exact_sig, video_fps, audio, configured)
    };

    candidates.iter().max_by_key(|c| score(c))
}

/// 依素材規格指紋自動選擇輸出幀率（支援 `30000/1001` 與 `30/1`）：
/// 統計符合目標解析度的 29.97fps 與 30fps 總時長，30fps 較長時採用 `30/1`，其餘維持預設。
pub fn resolve_output_fps(spec: &RenderSpec) -> String {
    if spec.force_standard {
        return crate::smart_render::SMART_FPS_NTSC.to_string();
    }
    let want_size = format!("{}x{}", spec.width, spec.height);
    let (mut dur_ntsc, mut dur_30) = (0.0f64, 0.0f64);
    for clip in &spec.clips {
        let Some(sig) = clip.signature.as_deref() else {
            continue;
        };
        let fields = signature_fields(sig);
        if fields.get(2) != Some(&want_size) {
            continue;
        }
        let Some(fps) = fields
            .get(4)
            .and_then(|f| crate::smart_render::canonical_smart_fps(f))
        else {
            continue;
        };
        let d = clip.used_duration();
        if fps == crate::smart_render::SMART_FPS_30 {
            dur_30 += d;
        } else {
            dur_ntsc += d;
        }
    }
    if dur_30 > dur_ntsc {
        crate::smart_render::SMART_FPS_30.to_string()
    } else if dur_ntsc > 0.0 {
        crate::smart_render::SMART_FPS_NTSC.to_string()
    } else {
        spec.fps.clone()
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
    let mut args = if spec.clips.iter().all(|c| c.gain_db == 0.0) {
        let mut a = strings(&[
            "-hide_banner",
            "-y",
            "-copyts",
            "-f",
            "concat",
            "-safe",
            "0",
            "-i",
        ]);
        a.push(list_path.to_string());
        a.extend(strings(&[
            "-map", "0:v:0", "-map", "0:a:0", "-c:v", "copy", "-c:a", "copy",
        ]));
        a
    } else {
        let mut a = strings(&["-hide_banner", "-y", "-f", "concat", "-safe", "0", "-i"]);
        a.push(list_path.to_string());
        let mut graph = Vec::new();
        for (i, clip) in spec.clips.iter().enumerate() {
            a.extend(["-i".into(), clip.path.clone()]);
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
        a.push("-filter_complex".into());
        a.push(graph.join(";"));
        a.extend(strings(&[
            "-map", "0:v:0", "-map", "[aout]", "-c:v", "copy", "-c:a", "aac", "-b:a", "192k",
        ]));
        a
    };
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
