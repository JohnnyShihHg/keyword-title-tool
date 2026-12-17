//! ffprobe、縮圖、yt-dlp 參數組裝與輸出解析，以及檔名清理。

use serde::{Deserialize, Serialize};

use super::{secs, strings};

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
    let audio = root
        .streams
        .iter()
        .find(|s| s.codec_type.as_deref() == Some("audio"));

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
        has_audio: audio.is_some(),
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

/// 截一張縮圖（輸出到 stdout 的 JPEG）。`-ss` 放在 `-i` 前面是快速跳轉。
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

/// yt-dlp 下載參數：最高 1080p、合併成 mp4，進度一行一行印出來，最後印出存檔路徑。
pub fn ytdlp_args(url: &str, output_template: &str, ffmpeg_dir: &str) -> Vec<String> {
    let mut args = strings(&[
        // 優先 H.264（avc1）＋AAC（mp4a），避免抓到 VP9／AV1 跟電視台素材規格不同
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
