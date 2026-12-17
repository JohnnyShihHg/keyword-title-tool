//! YouTube 可續傳上傳與收尾（自訂縮圖、加入播放清單）。

use super::{
    check_client, config_file, fresh_token, http_err, json, load_uploads, load_valid_token,
    upload_key, with_token, YoutubeState,
};
use keyword_title_core::settings::Settings;
use keyword_title_core::youtube;
use serde::{Deserialize, Serialize};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager, State};

const UPLOAD_URL: &str =
    "https://www.googleapis.com/upload/youtube/v3/videos?uploadType=resumable&part=snippet,status";
/// 每次送 8 MB（必須是 256 KB 的倍數；比 16 MB 進度更即時，也減少長連線被防火牆／NAT 切斷的機率）
const CHUNK: u64 = 8 * 1024 * 1024;
/// 單塊上傳讀寫逾時（60 秒）：原本 300 秒遇網路閃斷會乾等 5 分鐘看起來像卡死，縮短到 60 秒並重建連線重試
const UPLOAD_IO_TIMEOUT: Duration = Duration::from_secs(60);
/// 最多同時幾支影片在上傳（避免多段同時自動上傳互搶上行頻寬造成逾時）
const MAX_CONCURRENT_UPLOADS: usize = 2;
/// 「新聞與政治」
const CATEGORY_NEWS: &str = "25";
/// 縮圖上限 2 MB（YouTube 規定）
const THUMB_MAX: u64 = 2 * 1024 * 1024;

#[derive(Deserialize)]
pub struct UploadRequest {
    n: usize,
    path: String,
    title: String,
    description: String,
    /// 標記（預設標記＋文稿的後臺關鍵字，逗號分隔）
    tags: String,
    /// 自訂縮圖（共用資料夾的 `N.jpg`）；沒有就不設
    thumbnail: Option<String>,
    /// 上傳後加入的播放清單（可以多個）
    #[serde(default)]
    playlist_ids: Vec<String>,
}

#[derive(Clone, Serialize)]
struct UploadEvent {
    n: usize,
    path: String,
    /// uploading／done／failed／canceled
    state: &'static str,
    progress: f64,
    video_id: Option<String>,
    error: Option<String>,
    /// 影片傳好了，但縮圖或播放清單沒成功
    warning: Option<String>,
}

fn set_thumbnail(token: &str, video_id: &str, path: &str) -> Result<(), String> {
    let bytes = std::fs::read(path).map_err(|e| format!("讀不到縮圖：{e}"))?;
    if bytes.len() as u64 > THUMB_MAX {
        return Err(format!(
            "縮圖 {:.1} MB，超過 YouTube 的 2 MB 上限",
            bytes.len() as f64 / 1048576.0
        ));
    }
    let mime = if path.to_lowercase().ends_with(".png") {
        "image/png"
    } else {
        "image/jpeg"
    };
    ureq::post(&format!("https://www.googleapis.com/upload/youtube/v3/thumbnails/set?videoId={video_id}&uploadType=media"))
        .set("Authorization", &format!("Bearer {token}"))
        .set("Content-Type", mime)
        .timeout(Duration::from_secs(120))
        .send_bytes(&bytes)
        .map_err(http_err)?;
    Ok(())
}

fn add_to_playlist(token: &str, video_id: &str, playlist_id: &str) -> Result<(), String> {
    let body = serde_json::json!({ "snippet": { "playlistId": playlist_id, "resourceId": { "kind": "youtube#video", "videoId": video_id } } });
    ureq::post("https://www.googleapis.com/youtube/v3/playlistItems?part=snippet")
        .set("Authorization", &format!("Bearer {token}"))
        .set("Content-Type", "application/json; charset=UTF-8")
        .timeout(Duration::from_secs(30))
        .send_string(&body.to_string())
        .map_err(http_err)?;
    Ok(())
}

/// 影片傳好後：設縮圖、加播放清單。失敗不算上傳失敗，回傳要提醒的事
fn finish(
    app: &AppHandle,
    settings: &Settings,
    video_id: &str,
    thumbnail: Option<&str>,
    playlist_ids: &[String],
) -> Vec<String> {
    let mut warnings = Vec::new();
    if let Some(t) = thumbnail.filter(|t| !t.is_empty()) {
        // 剛傳完的影片偶爾還查不到（404），等一下再試
        let mut result = with_token(app, settings, |token| set_thumbnail(token, video_id, t));
        for _ in 0..3 {
            match &result {
                Err(e) if e.starts_with("HTTP 404") => {
                    std::thread::sleep(Duration::from_secs(10));
                    result = with_token(app, settings, |token| set_thumbnail(token, video_id, t));
                }
                _ => break,
            }
        }
        if let Err(e) = result {
            warnings.push(format!("縮圖沒設成功：{e}"));
        }
    }
    for p in playlist_ids.iter().filter(|p| !p.is_empty()) {
        if let Err(e) = with_token(app, settings, |token| add_to_playlist(token, video_id, p)) {
            warnings.push(format!("沒加進播放清單（{p}）：{e}"));
        }
    }
    warnings
}

#[tauri::command]
pub fn yt_upload(
    app: AppHandle,
    state: State<YoutubeState>,
    settings: Settings,
    req: UploadRequest,
) -> Result<(), String> {
    check_client(&settings)?;
    load_valid_token(&app)?;
    if !Path::new(&req.path).is_file() {
        return Err(format!("找不到檔案：{}", req.path));
    }
    if req.title.trim().is_empty() {
        return Err(format!("文稿裡沒有第 {} 段的標題", req.n));
    }
    let cancel = Arc::new(AtomicBool::new(false));
    {
        let mut c = state.cancels.lock().unwrap();
        if c.contains_key(&req.n) {
            return Err(format!("第 {} 段已經在上傳", req.n));
        }
        c.insert(req.n, cancel.clone());
    }
    let app2 = app.clone();
    std::thread::spawn(move || {
        let (n, path) = (req.n, req.path.clone());
        // 無論正常結束或 panic 都一定釋放段號與上傳名額，不會永久卡在「已經在上傳」
        struct CancelGuard {
            app: AppHandle,
            n: usize,
            has_slot: bool,
        }
        impl Drop for CancelGuard {
            fn drop(&mut self) {
                let st = self.app.state::<YoutubeState>();
                if self.has_slot {
                    let (lock, cv) = &st.upload_slots;
                    let mut active = lock.lock().unwrap();
                    *active = active.saturating_sub(1);
                    cv.notify_one();
                }
                st.cancels.lock().unwrap().remove(&self.n);
            }
        }
        let mut guard = CancelGuard {
            app: app2.clone(),
            n,
            has_slot: false,
        };
        let emit = |state: &'static str,
                    progress: f64,
                    video_id: Option<String>,
                    error: Option<String>,
                    warning: Option<String>| {
            let _ = app2.emit(
                "yt-upload",
                UploadEvent {
                    n,
                    path: path.clone(),
                    state,
                    progress,
                    video_id,
                    error,
                    warning,
                },
            );
        };
        emit("uploading", 0.0, None, None, None);
        // 排隊取得上傳名額（最多同時 2 支，等候期間每 250ms 檢查取消）
        {
            let st = app2.state::<YoutubeState>();
            let (lock, cv) = &st.upload_slots;
            let mut active = lock.lock().unwrap();
            while *active >= MAX_CONCURRENT_UPLOADS {
                if cancel.load(Ordering::SeqCst) {
                    emit("canceled", 0.0, None, None, None);
                    return;
                }
                let (g, _) = cv.wait_timeout(active, Duration::from_millis(250)).unwrap();
                active = g;
            }
            if cancel.load(Ordering::SeqCst) {
                emit("canceled", 0.0, None, None, None);
                return;
            }
            *active += 1;
            guard.has_slot = true;
        }
        match upload(&app2, &settings, &req, &cancel, &|p| {
            emit("uploading", p, None, None, None)
        }) {
            Ok(id) => {
                if let Some(key) = upload_key(&path) {
                    let st = app2.state::<YoutubeState>();
                    let _flock = st.file_lock.lock().unwrap();
                    let mut done = load_uploads(&app2);
                    done.insert(key, id.clone());
                    if let (Ok(p), Ok(json)) = (
                        config_file(&app2, "youtube_uploads.json"),
                        serde_json::to_string_pretty(&done),
                    ) {
                        let _ = std::fs::write(p, json);
                    }
                }
                let warnings = finish(
                    &app2,
                    &settings,
                    &id,
                    req.thumbnail.as_deref(),
                    &req.playlist_ids,
                );
                emit(
                    "done",
                    1.0,
                    Some(id),
                    None,
                    (!warnings.is_empty()).then(|| warnings.join("；")),
                );
            }
            Err(_) if cancel.load(Ordering::SeqCst) => emit("canceled", 0.0, None, None, None),
            Err(e) => emit("failed", 0.0, None, Some(e), None),
        }
    });
    Ok(())
}

fn build_upload_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .redirects(0)
        .timeout_connect(Duration::from_secs(30))
        .timeout_read(UPLOAD_IO_TIMEOUT)
        .timeout_write(UPLOAD_IO_TIMEOUT)
        .build()
}

/// 可被取消的等待（每 250ms 檢查一次取消旗標，按取消不會卡著等退避時間）
pub(super) fn sleep_cancelable(dur: Duration, cancel: &AtomicBool) -> bool {
    let deadline = Instant::now() + dur;
    while Instant::now() < deadline {
        if cancel.load(Ordering::SeqCst) {
            return true;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        std::thread::sleep(left.min(Duration::from_millis(250)));
    }
    cancel.load(Ordering::SeqCst)
}

enum ChunkOutcome {
    Done(String),
    Resume(u64),
    Retry { err: String, unauthorized: bool },
}

fn handle_chunk_status(
    resp: Result<ureq::Response, ureq::Error>,
    fatal_4xx: bool,
) -> Result<ChunkOutcome, String> {
    match resp {
        Ok(r) if r.status() == 200 || r.status() == 201 => {
            let v = json(r)?;
            let id = v["id"]
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| "YouTube 沒有回傳影片 ID".to_string())?;
            Ok(ChunkOutcome::Done(id))
        }
        Ok(r) if r.status() == 308 => Ok(ChunkOutcome::Resume(received(&r))),
        Ok(r) => Ok(ChunkOutcome::Retry {
            err: format!("HTTP {}", r.status()),
            unauthorized: false,
        }),
        Err(ureq::Error::Status(404 | 410, _)) => Err("上傳工作階段過期，請重新上傳".into()),
        Err(ureq::Error::Status(code, r))
            if fatal_4xx && code < 500 && code != 401 && code != 408 && code != 429 =>
        {
            Err(http_err(ureq::Error::Status(code, r)))
        }
        Err(e) => Ok(ChunkOutcome::Retry {
            unauthorized: matches!(e, ureq::Error::Status(401, _)),
            err: http_err(e),
        }),
    }
}

/// 可續傳上傳：先開一個上傳工作階段，再一塊一塊送；斷線就重建連線問伺服器收到哪裡、從那裡接著送。
fn upload(
    app: &AppHandle,
    settings: &Settings,
    req: &UploadRequest,
    cancel: &AtomicBool,
    progress: &dyn Fn(f64),
) -> Result<String, String> {
    let mut file = std::fs::File::open(&req.path).map_err(|e| e.to_string())?;
    let total = file.metadata().map_err(|e| e.to_string())?.len();
    let tags = youtube::parse_tags(&req.tags);
    // 說明加上固定內容後可能超過 5000 位元組
    let mut description = req.description.clone();
    if description.len() > youtube::DESCRIPTION_MAX_BYTES {
        let mut cut = youtube::DESCRIPTION_MAX_BYTES;
        while !description.is_char_boundary(cut) {
            cut -= 1;
        }
        description.truncate(cut);
    }
    let body = serde_json::json!({
        "snippet": {
            "title": req.title,
            "description": description,
            "tags": tags,
            "categoryId": CATEGORY_NEWS,
            "defaultLanguage": "zh-TW",
            "defaultAudioLanguage": "zh-TW",
        },
        "status": { "privacyStatus": "private", "selfDeclaredMadeForKids": false },
    });
    let mut agent = build_upload_agent();

    let session = with_token(app, settings, |token| {
        agent
            .post(UPLOAD_URL)
            .set("Authorization", &format!("Bearer {token}"))
            .set("Content-Type", "application/json; charset=UTF-8")
            .set("X-Upload-Content-Type", "video/mp4")
            .set("X-Upload-Content-Length", &total.to_string())
            .send_string(&body.to_string())
            .map_err(http_err)?
            .header("Location")
            .map(str::to_string)
            .ok_or_else(|| "YouTube 沒有回傳上傳位置".to_string())
    })?;

    let mut offset = 0u64;
    let mut failures = 0u32;
    // 上一次被 401 拒絕＝token 失效，下次強制換新的
    let mut last_401 = false;
    let mut buf = Vec::with_capacity(CHUNK as usize);
    loop {
        if cancel.load(Ordering::SeqCst) {
            return Err("已取消".into());
        }
        let end = (offset + CHUNK).min(total);
        buf.clear();
        file.seek(SeekFrom::Start(offset))
            .map_err(|e| e.to_string())?;
        (&mut file)
            .take(end - offset)
            .read_to_end(&mut buf)
            .map_err(|e| e.to_string())?;
        let token = fresh_token(app, settings, last_401)?;
        let resp = agent
            .put(&session)
            .set("Authorization", &format!("Bearer {token}"))
            .set("Content-Type", "video/mp4")
            .set(
                "Content-Range",
                &format!("bytes {offset}-{}/{total}", end - 1),
            )
            .send_bytes(&buf);
        match handle_chunk_status(resp, true)? {
            ChunkOutcome::Done(id) => {
                progress(1.0);
                return Ok(id);
            }
            ChunkOutcome::Resume(n) => {
                last_401 = false;
                offset = n;
                failures = 0;
                progress(offset as f64 / total as f64);
            }
            ChunkOutcome::Retry { err, unauthorized } => {
                failures += 1;
                if failures > 8 {
                    return Err(format!("上傳一直失敗：{err}"));
                }
                if sleep_cancelable(Duration::from_secs(2u64.pow(failures.min(5))), cancel) {
                    return Err("已取消".into());
                }
                // 重建全新 HTTP 連線池：丟掉可能已半死的 keep-alive TCP 連線再查伺服器進度
                agent = build_upload_agent();
                let token = fresh_token(app, settings, unauthorized)?;
                let probe = agent
                    .put(&session)
                    .set("Authorization", &format!("Bearer {token}"))
                    .set("Content-Range", &format!("bytes */{total}"))
                    .send_bytes(&[]);
                match handle_chunk_status(probe, false)? {
                    ChunkOutcome::Done(id) => {
                        progress(1.0);
                        return Ok(id);
                    }
                    ChunkOutcome::Resume(n) => {
                        last_401 = false;
                        offset = n;
                    }
                    ChunkOutcome::Retry { unauthorized, .. } => last_401 = unauthorized,
                }
            }
        }
    }
}

/// 308 回應的 `Range: bytes=0-12345` → 下一個要送的位置（沒有 Range＝什麼都還沒收到）
fn received(r: &ureq::Response) -> u64 {
    r.header("Range")
        .and_then(|v| v.rsplit('-').next())
        .and_then(|n| n.trim().parse::<u64>().ok())
        .map_or(0, |n| n + 1)
}
