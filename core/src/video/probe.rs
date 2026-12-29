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
    (us >= 0).then_some(us as f64 / 1_000_000.0)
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
    /// B-frame 深度（用於判斷是否能與基準段直接無損串接）
    pub has_b_frames: u32,
    /// 視訊編碼檔頭雜湊（ffprobe `-show_data_hash md5` 的 extradata_hash，例如 `MD5:...`）
    pub extradata_hash: String,
}

pub fn probe_args(path: &str) -> Vec<String> {
    let mut args = strings(&[
        "-v",
        "error",
        "-print_format",
        "json",
        "-show_format",
        "-show_streams",
        "-show_data_hash",
        "md5",
    ]);
    args.push(path.to_string());
    args
}

/// 解析 `ffprobe -print_format json -show_format -show_streams -show_data_hash md5` 的輸出。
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
        has_b_frames: Option<u32>,
        extradata_hash: Option<String>,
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
        has_b_frames: video.has_b_frames.unwrap_or(0),
        extradata_hash: video.extradata_hash.clone().unwrap_or_default(),
    })
}

pub(crate) fn parse_rational(s: &str) -> Option<f64> {
    let (n, d) = s.split_once('/').unwrap_or((s, "1"));
    let (n, d): (f64, f64) = (n.parse().ok()?, d.parse().ok()?);
    (d > 0.0 && n > 0.0).then_some(n / d)
}

/// 時間軸總覽縮圖預設高度（像素）：軌道高度約 70px，90px 兼顧高 DPI 清晰度與解碼速度
pub const TIMELINE_THUMB_HEIGHT: u32 = 90;
/// 單次批次 ffmpeg 最多同時抽幾張縮圖：避開 Windows 指令列長度上限，同時限制單程序開啟控制代碼數
pub const TIMELINE_THUMB_BATCH_SIZE: usize = 16;
/// 時間軸總覽縮圖最大請求張數：避免異常傳值造成過多解碼工作
pub const TIMELINE_THUMB_MAX_COUNT: usize = 60;

/// 縮圖要截的時間點：平均分布，避開頭尾（頭尾常是黑畫面）。
pub fn thumbnail_times(duration: f64, count: usize) -> Vec<f64> {
    if duration <= 0.0 || count == 0 {
        return Vec::new();
    }
    let step = duration / count as f64;
    (0..count).map(|i| step * (i as f64 + 0.5)).collect()
}

/// 切點膠捲條混合跳轉時先往前多跳的秒數：跨過關鍵影格間距，確保起點精準不漂移
const CUT_STRIP_PRE_SEEK_SECS: f64 = 2.0;
/// 切點膠捲條單次抽取視窗上限（秒），避免誤傳過大區間耗盡記憶體
const CUT_STRIP_MAX_WINDOW_SECS: f64 = 10.0;
/// 切點膠捲條最高抽格率：超過 30fps（如 60fps）仍以 30fps 抽格，兼顧流暢與記憶體
const CUT_STRIP_MAX_FPS: f64 = 30.0;
/// 切點膠捲條音訊波形取樣率：看說話尾音包絡只需 2kHz 單聲道（5 秒僅約 20KB）
const CUT_STRIP_AUDIO_RATE: u32 = 2000;
/// 切點膠捲條縮圖高度下限／上限（像素）
const CUT_STRIP_MIN_HEIGHT: u32 = 90;
const CUT_STRIP_MAX_HEIGHT: u32 = 360;

/// 算出切點附近抽取視窗 `(start, window_dur)`，貼近開頭或結尾時自動平移以維持完整寬度。
pub fn cut_strip_window(center: f64, radius: f64, duration: f64) -> (f64, f64) {
    if !(duration > 0.0 && radius > 0.0) {
        return (0.0, 0.0);
    }
    let want = (radius * 2.0).min(CUT_STRIP_MAX_WINDOW_SECS).min(duration);
    let max_start = (duration - want).max(0.0);
    let start = (center - want / 2.0).clamp(0.0, max_start);
    (start, want)
}

/// 單次 ffmpeg 連續抽出切點附近所有影格（MJPEG 串流到 stdout）。
/// 先用 `-ss` 放在 `-i` 前做快速粗跳，再用 `-i` 後的 `-ss` 做精準跳轉，兼顧速度與格準度。
pub fn cut_strip_video_args(
    path: &str,
    start: f64,
    duration: f64,
    fps: f64,
    height: u32,
) -> Vec<String> {
    let start = start.max(0.0);
    let duration = duration.clamp(0.05, CUT_STRIP_MAX_WINDOW_SECS);
    let fps = if fps.is_finite() && fps > 0.0 {
        fps.clamp(1.0, CUT_STRIP_MAX_FPS)
    } else {
        30000.0 / 1001.0
    };
    let height = height.clamp(CUT_STRIP_MIN_HEIGHT, CUT_STRIP_MAX_HEIGHT);
    let fast = (start - CUT_STRIP_PRE_SEEK_SECS).max(0.0);
    let fine = (start - fast).max(0.0);

    let mut args = strings(&["-hide_banner", "-v", "error"]);
    if fast > 0.0 {
        args.extend(["-ss".into(), secs(fast)]);
    }
    args.extend(["-i".into(), path.to_string()]);
    if fine > 0.0 {
        args.extend(["-ss".into(), secs(fine)]);
    }
    args.extend([
        "-t".into(),
        secs(duration),
        "-an".into(),
        "-sn".into(),
        "-dn".into(),
        "-vf".into(),
        format!("fps={fps:.4},scale=-2:{height}:flags=fast_bilinear"),
        "-q:v".into(),
        "7".into(),
        "-f".into(),
        "image2pipe".into(),
        "-vcodec".into(),
        "mjpeg".into(),
        "pipe:1".into(),
    ]);
    args
}

/// 單次 ffmpeg 抽出切點附近單聲道低取樣率 PCM，用來畫音訊波形。
pub fn cut_strip_audio_args(path: &str, start: f64, duration: f64) -> Vec<String> {
    let start = start.max(0.0);
    let duration = duration.clamp(0.05, CUT_STRIP_MAX_WINDOW_SECS);
    vec![
        "-hide_banner".into(),
        "-v".into(),
        "error".into(),
        "-ss".into(),
        secs(start),
        "-i".into(),
        path.to_string(),
        "-t".into(),
        secs(duration),
        "-vn".into(),
        "-sn".into(),
        "-dn".into(),
        "-ac".into(),
        "1".into(),
        "-ar".into(),
        CUT_STRIP_AUDIO_RATE.to_string(),
        "-f".into(),
        "s16le".into(),
        "pipe:1".into(),
    ]
}

/// 把 `image2pipe -vcodec mjpeg` 串流依 JPEG 標記（SOI `FF D8` … EOI `FF D9`）切成一張張完整 JPEG。
pub fn split_jpeg_stream(bytes: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let len = bytes.len();
    let mut i = 0;
    while i + 1 < len {
        if bytes[i] != 0xFF || bytes[i + 1] != 0xD8 {
            i += 1;
            continue;
        }
        let start = i;
        i += 2;
        let mut end = None;
        while i + 1 < len {
            if bytes[i] != 0xFF {
                i += 1;
                continue;
            }
            while i < len && bytes[i] == 0xFF {
                i += 1;
            }
            if i >= len {
                break;
            }
            let marker = bytes[i];
            i += 1;
            match marker {
                // EOI：這張圖結束
                0xD9 => {
                    end = Some(i);
                    break;
                }
                // 沒有長度欄位的獨立標記（RST0..7、SOI、TEM）
                0x00 | 0x01 | 0xD0..=0xD8 => {}
                // SOS：跳過標頭後掃過壓縮資料直到下一個非填補、非 RST 標記
                0xDA => {
                    if i + 2 > len {
                        break;
                    }
                    let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
                    if seg_len < 2 || i + seg_len > len {
                        break;
                    }
                    i += seg_len;
                    while i + 1 < len {
                        if bytes[i] != 0xFF {
                            i += 1;
                            continue;
                        }
                        let mut k = i;
                        while k < len && bytes[k] == 0xFF {
                            k += 1;
                        }
                        if k >= len {
                            i = len;
                            break;
                        }
                        let next = bytes[k];
                        // 0x00 是壓縮資料裡的 byte-stuffing，RSTn 仍在掃描段內
                        if next == 0x00 || (0xD0..=0xD7).contains(&next) {
                            i = k + 1;
                            continue;
                        }
                        // 碰到下一個標記（通常是 0xD9 EOI），交給外層迴圈處理
                        i = k - 1;
                        break;
                    }
                }
                // 一般標記段：跳過 2-byte 長度指定的位元組數
                _ => {
                    if i + 2 > len {
                        break;
                    }
                    let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
                    if seg_len < 2 || i + seg_len > len {
                        break;
                    }
                    i += seg_len;
                }
            }
        }
        if let Some(e) = end {
            out.push(&bytes[start..e]);
        }
    }
    out
}

/// 把 s16le 單聲道 PCM 壓成 `bars` 根 0.0～1.0 的音量峰值（給切點音訊波形用）。
pub fn audio_waveform_peaks(pcm_s16le: &[u8], bars: usize) -> Vec<f32> {
    let sample_count = pcm_s16le.len() / 2;
    if sample_count == 0 || bars == 0 {
        return Vec::new();
    }
    let bars = bars.min(sample_count);
    let mut peaks = Vec::with_capacity(bars);
    for b in 0..bars {
        let s0 = b * sample_count / bars;
        let s1 = ((b + 1) * sample_count / bars)
            .max(s0 + 1)
            .min(sample_count);
        let mut peak: u32 = 0;
        for idx in s0..s1 {
            let sample = i16::from_le_bytes([pcm_s16le[idx * 2], pcm_s16le[idx * 2 + 1]]);
            peak = peak.max(sample.unsigned_abs() as u32);
        }
        // i16 最小值 -32768 的絕對值為 32768，正規化到 0.0..=1.0
        peaks.push((peak as f32 / 32768.0).min(1.0));
    }
    peaks
}

/// 截一張精準縮圖（輸出到 stdout 的 JPEG），供切點下一段首格等需要格準度的場景使用。
pub fn thumbnail_args(path: &str, at: f64, height: u32) -> Vec<String> {
    let mut args = strings(&["-hide_banner", "-v", "error", "-ss"]);
    args.push(secs(at));
    args.extend([
        "-an".into(),
        "-sn".into(),
        "-dn".into(),
        "-i".into(),
        path.to_string(),
    ]);
    args.extend(strings(&["-frames:v", "1", "-vf"]));
    args.push(format!("scale=-2:{height}:flags=fast_bilinear"));
    args.extend(strings(&[
        "-q:v", "6", "-f", "image2", "-c:v", "mjpeg", "pipe:1",
    ]));
    args
}

/// 截一張時間軸總覽縮圖：加 `-noaccurate_seek` 只解最近關鍵影格，不逐格解碼整個 GOP。
pub fn timeline_thumbnail_single_args(path: &str, at: f64, height: u32) -> Vec<String> {
    let mut args = strings(&["-hide_banner", "-v", "error", "-noaccurate_seek", "-ss"]);
    args.push(secs(at.max(0.0)));
    args.extend([
        "-an".into(),
        "-sn".into(),
        "-dn".into(),
        "-threads".into(),
        "1".into(),
        "-i".into(),
        path.to_string(),
    ]);
    args.extend(strings(&["-frames:v", "1", "-vf"]));
    args.push(format!("scale=-2:{height}:flags=fast_bilinear"));
    args.extend(strings(&[
        "-q:v", "6", "-f", "image2", "-c:v", "mjpeg", "pipe:1",
    ]));
    args
}

/// 單一 ffmpeg 程序一次抽出同支影片多張時間軸縮圖（MJPEG 串流到 stdout，用 [`split_jpeg_stream`] 拆開）。
/// 每個時間點都用 `-noaccurate_seek` 只解最近關鍵影格，大幅減少 Windows 子程序建立與 GOP 解碼時間。
pub fn timeline_thumbnail_batch_args(path: &str, times: &[f64], height: u32) -> Vec<String> {
    match times {
        [] => Vec::new(),
        [at] => timeline_thumbnail_single_args(path, *at, height),
        _ => {
            let mut args = strings(&["-hide_banner", "-v", "error"]);
            let mut filters = Vec::with_capacity(times.len() + 1);
            let mut concat_inputs = String::with_capacity(times.len() * 5);
            for (i, &t) in times.iter().enumerate() {
                args.extend([
                    "-noaccurate_seek".into(),
                    "-ss".into(),
                    secs(t.max(0.0)),
                    "-an".into(),
                    "-sn".into(),
                    "-dn".into(),
                    "-threads".into(),
                    "1".into(),
                    "-i".into(),
                    path.to_string(),
                ]);
                filters.push(format!(
                    "[{i}:v]trim=end_frame=1,scale=-2:{height}:flags=fast_bilinear,setpts=PTS-STARTPTS[v{i}]"
                ));
                concat_inputs.push_str(&format!("[v{i}]"));
            }
            filters.push(format!(
                "{concat_inputs}concat=n={}:v=1:a=0[out]",
                times.len()
            ));
            args.extend([
                "-filter_complex".into(),
                filters.join(";"),
                "-map".into(),
                "[out]".into(),
                "-fps_mode".into(),
                "passthrough".into(),
                "-q:v".into(),
                "6".into(),
                "-f".into(),
                "image2pipe".into(),
                "-vcodec".into(),
                "mjpeg".into(),
                "pipe:1".into(),
            ]);
            args
        }
    }
}

/// 128-bit FNV-1a 決定性雜湊（官方常數），不依賴外部 crate，跨版本穩定。
fn fnv1a_128(bytes: &[u8]) -> u128 {
    const OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    let mut hash = OFFSET;
    for &b in bytes {
        hash ^= b as u128;
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

/// 產生時間軸縮圖的本機磁碟快取檔名。綁定路徑、檔案修改時間／大小與抽樣區間，檔案異動即自動失效。
pub fn thumbnail_cache_key(
    path: &str,
    mtime: u64,
    file_len: u64,
    start: f64,
    duration: f64,
    count: usize,
    height: u32,
) -> String {
    let start_ms = (start.max(0.0) * 1000.0).round() as u64;
    let dur_ms = (duration.max(0.0) * 1000.0).round() as u64;
    let payload = format!("{path}|{mtime}|{file_len}|{start_ms}|{dur_ms}|{count}|{height}");
    format!("v1_{:032x}.mjpeg", fnv1a_128(payload.as_bytes()))
}

/// yt-dlp 下載參數：最高 1080p、合併成 mp4，進度一行一行印出來，最後印出存檔路徑。
pub fn ytdlp_args(url: &str, output_template: &str, ffmpeg_dir: &str) -> Vec<String> {
    ytdlp_args_with_deno(url, output_template, ffmpeg_dir, None)
}

/// 同 [`ytdlp_args`]，有本機 `deno` 時透過 `--js-runtimes` 交給 yt-dlp 解 YouTube JS 簽章。
pub fn ytdlp_args_with_deno(
    url: &str,
    output_template: &str,
    ffmpeg_dir: &str,
    deno_path: Option<&str>,
) -> Vec<String> {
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
    if let Some(deno) = deno_path.map(str::trim).filter(|p| !p.is_empty()) {
        args.extend(["--js-runtimes".into(), format!("deno:{deno}")]);
    }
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

/// yt-dlp stderr 是否印出版本過舊警告（例如超過 90 天未更新）。
pub fn ytdlp_is_outdated_warning(stderr: &str) -> bool {
    let lower = stderr.to_lowercase();
    const AGE_HINTS: [&str; 2] = ["older than 90 days", "yt-dlp --update"];
    AGE_HINTS.iter().any(|h| lower.contains(h))
}

/// yt-dlp stderr 是否印出缺少 JavaScript 執行環境（deno）警告。
pub fn ytdlp_missing_js_runtime(stderr: &str) -> bool {
    let lower = stderr.to_lowercase();
    const JS_HINTS: [&str; 2] = [
        "no supported javascript runtime",
        "javascript runtime could be found",
    ];
    JS_HINTS.iter().any(|h| lower.contains(h))
}

fn ytdlp_is_extraction_failure(stderr: &str) -> bool {
    let lower = stderr.to_lowercase();
    const EXTRACTION_HINTS: [&str; 7] = [
        "http error 403",
        "403: forbidden",
        "unable to extract",
        "signature extraction failed",
        "nsig extraction failed",
        "requested format is not available",
        "challenge solving failed",
    ];
    EXTRACTION_HINTS.iter().any(|h| lower.contains(h))
}

/// yt-dlp 因缺少 deno（JS runtime）導致 403／解簽章／格式失敗時回傳 true（影片已下架等無關錯誤不誤報）。
pub fn ytdlp_needs_deno(stderr: &str) -> bool {
    !ytdlp_is_outdated_warning(stderr)
        && ytdlp_missing_js_runtime(stderr)
        && ytdlp_is_extraction_failure(stderr)
}

/// yt-dlp 失敗時，判斷 stderr 是否指向需要更新 yt-dlp（版本過舊、403、簽章或格式解析失敗）。
/// 若實際原因是缺少 deno（JS runtime），回傳 false，避免誤報「yt-dlp 版本過舊」。
pub fn ytdlp_needs_update(stderr: &str) -> bool {
    if ytdlp_is_outdated_warning(stderr) {
        return true;
    }
    if ytdlp_missing_js_runtime(stderr) {
        return false;
    }
    ytdlp_is_extraction_failure(stderr)
}

/// 從 yt-dlp stderr 抽出真正失敗的那一行（優先抓 `ERROR:`，略過 `WARNING:` 及其縮排續行）。
fn extract_ytdlp_cause(stderr: &str) -> String {
    if let Some(err) = stderr
        .lines()
        .rev()
        .map(str::trim)
        .find_map(|l| l.strip_prefix("ERROR:").map(str::trim))
        .filter(|s| !s.is_empty())
    {
        return err.to_string();
    }
    let mut in_warning = false;
    let mut last_other = None;
    for raw in stderr.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            in_warning = false;
            continue;
        }
        if trimmed.starts_with("WARNING:") {
            in_warning = true;
            continue;
        }
        if in_warning && raw.starts_with([' ', '\t']) {
            continue;
        }
        in_warning = false;
        last_other = Some(trimmed);
    }
    if let Some(line) = last_other {
        return line.to_string();
    }
    stderr
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .to_string()
}

/// 把 yt-dlp 的失敗輸出整理成人看得懂的訊息：略過開頭 WARNING 雜訊，區分缺少 deno 與版本過舊。
pub fn explain_ytdlp_error(stderr: &str) -> String {
    let cause = extract_ytdlp_cause(stderr);
    if ytdlp_needs_deno(stderr) {
        if cause.is_empty() {
            "缺少 deno（YouTube 下載需要），請到「設定 → 影片工具」按「只更新 yt-dlp」自動安裝"
                .to_string()
        } else {
            format!("缺少 deno（YouTube 下載需要），請到「設定 → 影片工具」按「只更新 yt-dlp」自動安裝：{cause}")
        }
    } else if ytdlp_needs_update(stderr) {
        if cause.is_empty() {
            "請更新 yt-dlp（設定 → 影片工具 → 只更新 yt-dlp）".to_string()
        } else {
            format!("請更新 yt-dlp（設定 → 影片工具 → 只更新 yt-dlp）：{cause}")
        }
    } else if cause.is_empty() {
        "YouTube 下載失敗".to_string()
    } else {
        format!("YouTube 下載失敗：{cause}")
    }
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
