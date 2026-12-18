//! YouTube 授權、帳號管理與查詢：Google OAuth 登入、token 刷新、影片狀態與播放清單查詢。
//! 上傳與續傳邏輯在 `upload` 子模組；只上傳成私人影片，後續發布由人在 Studio 完成。

mod upload;

pub use upload::*;

use keyword_title_core::settings::Settings;
use keyword_title_core::youtube::{self, VideoMeta};
use serde::{Deserialize, Serialize};
use std::collections::hash_map::RandomState;
use std::collections::{BTreeMap, HashMap};
use std::hash::{BuildHasher, Hasher};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Manager, State};

/// `youtube` 涵蓋上傳，之後加播放清單也不用重新授權
const SCOPE: &str = "https://www.googleapis.com/auth/youtube";
const AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";

/// 登入過期時的錯誤訊息；畫面靠開頭這幾個字認出來（youtube.js 的 YT_EXPIRED）
pub const EXPIRED: &str = "YouTube 登入已過期";

/// 配額用完時的錯誤訊息前綴；畫面靠開頭這幾個字認出來（youtube.js 的 YT_QUOTA）
pub const QUOTA_EXCEEDED: &str = "今日 YouTube API 配額已用完";

/// 登入當下若剛好配額用完讀不到頻道名，先顯示這個佔位文字，等之後配額恢復自動補上
const CHANNEL_PENDING_LABEL: &str = "已登入（待讀取頻道名）";

/// 單頁最多拉幾筆播放清單（YouTube Data API v3 上限為 50，每頁只算 1 點配額）
const PLAYLIST_PAGE_SIZE: usize = 50;
/// 完整載入播放清單最多拉幾頁（5000 筆，防止異常分頁無限迴圈）
const PLAYLIST_MAX_PAGES: usize = 100;
/// 輪詢或上傳前檢查「今天新開的必選清單」只抓最新幾頁（新清單排在最前面，1 頁＝50 筆＝1 點配額）
const PLAYLIST_RECENT_PAGES: usize = 1;

/// access token 剩不到這麼久就先換新的（傳完影片後設縮圖、等 YouTube 查得到影片、加好幾個播放清單，前後可能要好幾分鐘）
const TOKEN_MARGIN_SECS: u64 = 600;

#[derive(Default)]
pub struct YoutubeState {
    /// 段號 → 取消旗標（上傳中才有）
    pub(super) cancels: Mutex<HashMap<usize, Arc<AtomicBool>>>,
    /// 等瀏覽器登入中的那一次；再按登入就取消它重開（Google 擋下時不會回呼，不然要等 5 分鐘）
    login_cancel: Mutex<Option<Arc<AtomicBool>>>,
    /// 保護 youtube_token.json 與 youtube_uploads.json 避免多條上傳執行緒同時讀寫互相覆蓋
    pub(super) file_lock: Mutex<()>,
    /// 同時上傳名額限制（最多 MAX_CONCURRENT_UPLOADS 支並行，其餘排隊等候且可隨時取消）
    pub(super) upload_slots: (Mutex<usize>, Condvar),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct Token {
    refresh_token: String,
    access_token: String,
    /// UNIX 秒
    expires_at: u64,
    channel: String,
    /// Google 不再接受 refresh token（同意畫面在「測試」狀態約 7 天就失效，或被撤銷）：要重新登入
    #[serde(default)]
    expired: bool,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

pub(super) fn config_file(app: &AppHandle, name: &str) -> Result<PathBuf, String> {
    let dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir.join(name))
}

fn load_token(app: &AppHandle) -> Option<Token> {
    let s = std::fs::read_to_string(config_file(app, "youtube_token.json").ok()?).ok()?;
    serde_json::from_str::<Token>(&s)
        .ok()
        .filter(|t| !t.refresh_token.is_empty())
}

pub(super) fn load_valid_token(app: &AppHandle) -> Result<Token, String> {
    let t = load_token(app).ok_or("還沒登入 YouTube")?;
    if t.expired {
        return Err(format!("{EXPIRED}，請按「重新登入」"));
    }
    Ok(t)
}

fn save_token(app: &AppHandle, t: &Token) -> Result<(), String> {
    let json = serde_json::to_string_pretty(t).map_err(|e| e.to_string())?;
    std::fs::write(config_file(app, "youtube_token.json")?, json).map_err(|e| e.to_string())
}

/// 上傳過的檔：`路徑|大小` → 影片 ID（同一個檔不重複上傳）
pub(super) fn load_uploads(app: &AppHandle) -> BTreeMap<String, String> {
    config_file(app, "youtube_uploads.json")
        .ok()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub(super) fn upload_key(path: &str) -> Option<String> {
    let len = std::fs::metadata(path).ok()?.len();
    Some(format!("{path}|{len}"))
}

fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn dec(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => match std::str::from_utf8(&b[i + 1..i + 3])
                .ok()
                .and_then(|h| u8::from_str_radix(h, 16).ok())
            {
                Some(v) => {
                    out.push(v);
                    i += 3;
                    continue;
                }
                None => out.push(b'%'),
            },
            b'+' => out.push(b' '),
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn random_state() -> String {
    let mut h = RandomState::new().build_hasher();
    h.write_u128(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos()),
    );
    format!("{:016x}", h.finish())
}

pub(super) fn check_client(settings: &Settings) -> Result<(), String> {
    if settings.yt_client_id.trim().is_empty() || settings.yt_client_secret.trim().is_empty() {
        return Err("請先到設定頁填 YouTube 的 OAuth 用戶端 ID 和密碼".into());
    }
    Ok(())
}

pub(super) fn format_http_error(code: u16, body: &str) -> String {
    let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
    let msg = parsed
        .as_ref()
        .and_then(|v| {
            v["error"]["message"]
                .as_str()
                .or(v["error_description"].as_str())
                .or(v["error"].as_str())
                .map(str::to_string)
        })
        .unwrap_or_else(|| body.to_string());
    let is_quota = code == 403
        && (parsed
            .as_ref()
            .and_then(|v| v["error"]["errors"].as_array())
            .is_some_and(|errs| {
                errs.iter()
                    .any(|e| e["reason"].as_str() == Some("quotaExceeded"))
            })
            || msg.to_lowercase().contains("exceeded your quota"));
    if is_quota {
        return format!("{QUOTA_EXCEEDED}（台灣時間下午 4 點重置；{msg}）");
    }
    format!("HTTP {code}：{msg}")
}

pub(super) fn http_err(e: ureq::Error) -> String {
    match e {
        ureq::Error::Status(code, r) => {
            let body = r.into_string().unwrap_or_default();
            format_http_error(code, &body)
        }
        e => e.to_string(),
    }
}

pub(super) fn json(r: ureq::Response) -> Result<serde_json::Value, String> {
    let body = r.into_string().map_err(|e| e.to_string())?;
    serde_json::from_str(&body).map_err(|e| format!("YouTube 回應看不懂：{e}"))
}

fn token_request(form: &[(&str, &str)]) -> Result<serde_json::Value, String> {
    json(
        ureq::post(TOKEN_URL)
            .timeout(Duration::from_secs(30))
            .send_form(form)
            .map_err(http_err)?,
    )
}

fn yt_get_json(token: &str, url: &str) -> Result<serde_json::Value, String> {
    json(
        ureq::get(url)
            .set("Authorization", &format!("Bearer {token}"))
            .timeout(Duration::from_secs(30))
            .call()
            .map_err(http_err)?,
    )
}

fn open_browser(url: &str) -> Result<(), String> {
    std::process::Command::new("rundll32")
        .args(["url.dll,FileProtocolHandler", url])
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("開不了瀏覽器：{e}"))
}

/// 有效的 access token（快過期就用 refresh token 換新的）。
/// force＝不管存的還剩多久，直接換一張新的（Google 回 401 說存的那張不能用時）。
/// 呼叫 API 請用 `with_token`，不要自己拿一張一直用。
pub(super) fn fresh_token(
    app: &AppHandle,
    settings: &Settings,
    force: bool,
) -> Result<String, String> {
    let st = app.state::<YoutubeState>();
    let _guard = st.file_lock.lock().unwrap();
    let mut t = load_valid_token(app)?;
    if !force && t.expires_at > now() + TOKEN_MARGIN_SECS && !t.access_token.is_empty() {
        return Ok(t.access_token);
    }
    let v = match token_request(&[
        ("client_id", settings.yt_client_id.trim()),
        ("client_secret", settings.yt_client_secret.trim()),
        ("refresh_token", &t.refresh_token),
        ("grant_type", "refresh_token"),
    ]) {
        Ok(v) => v,
        // 400／401＝Google 說這個 refresh token 不能用了（網路斷線不算，那是別的錯誤）
        Err(e) if e.starts_with("HTTP 400") || e.starts_with("HTTP 401") => {
            t.expired = true;
            t.access_token.clear();
            save_token(app, &t)?;
            return Err(format!("{EXPIRED}，請按「重新登入」（{e}）"));
        }
        Err(e) => return Err(format!("換 YouTube 授權失敗：{e}")),
    };
    t.access_token = v["access_token"].as_str().unwrap_or_default().to_string();
    t.expires_at = now() + v["expires_in"].as_u64().unwrap_or(3600);
    save_token(app, &t)?;
    Ok(t.access_token)
}

/// 呼叫 YouTube API：每次都拿目前有效的 token；回 401（token 過期或失效）就換一張新的再試一次。
/// 11/20 第三段：傳完影片後設縮圖等了一陣子，接著加播放清單時 token 剛好過期，三個清單都 401。
pub(super) fn with_token<T>(
    app: &AppHandle,
    settings: &Settings,
    call: impl FnMut(&str) -> Result<T, String>,
) -> Result<T, String> {
    retry_on_401(|force| fresh_token(app, settings, force), call)
}

fn retry_on_401<T>(
    mut token: impl FnMut(bool) -> Result<String, String>,
    mut call: impl FnMut(&str) -> Result<T, String>,
) -> Result<T, String> {
    match call(&token(false)?) {
        Err(e) if e.starts_with("HTTP 401") => call(&token(true)?),
        r => r,
    }
}

fn channel_title(token: &str) -> Result<String, String> {
    let v = yt_get_json(
        token,
        "https://www.googleapis.com/youtube/v3/channels?part=snippet&mine=true",
    )?;
    Ok(v["items"][0]["snippet"]["title"]
        .as_str()
        .unwrap_or("（這個帳號沒有頻道）")
        .to_string())
}

fn resolve_login_channel(
    result: Result<String, String>,
) -> Result<(String, Option<String>), String> {
    match result {
        Ok(ch) => Ok((ch, None)),
        // 已經拿到有效的 refresh_token，只因今日配額滿了讀不到頻道名：照常存下登入，避免讓使用者反覆重登
        Err(e) if e.starts_with(QUOTA_EXCEEDED) => Ok((String::new(), Some(e))),
        Err(e) => Err(e),
    }
}

fn playlist_page_limit(recent_only: bool) -> usize {
    if recent_only {
        PLAYLIST_RECENT_PAGES
    } else {
        PLAYLIST_MAX_PAGES
    }
}

fn fill_missing_channel(app: &AppHandle, settings: &Settings) {
    let needs_channel = {
        let st = app.state::<YoutubeState>();
        let _guard = st.file_lock.lock().unwrap();
        load_token(app).is_some_and(|t| !t.expired && t.channel.is_empty())
    };
    if !needs_channel {
        return;
    }
    if let Ok(ch) = with_token(app, settings, channel_title) {
        let st = app.state::<YoutubeState>();
        let _guard = st.file_lock.lock().unwrap();
        if let Some(mut t) = load_token(app) {
            if t.channel.is_empty() {
                t.channel = ch;
                let _ = save_token(app, &t);
            }
        }
    }
}

/// 開瀏覽器登入 Google，等本機回呼拿到授權碼，換成 refresh token 存起來。回傳頻道名稱。
fn login(app: &AppHandle, settings: &Settings, cancel: &AtomicBool) -> Result<String, String> {
    check_client(settings)?;
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    let redirect = format!(
        "http://127.0.0.1:{}",
        listener.local_addr().map_err(|e| e.to_string())?.port()
    );
    let state = random_state();
    let url = format!(
        // select_account：每次都讓使用者選帳號，品牌帳戶（例如「關鍵時刻」頻道）才選得到、也能換帳號
        "{AUTH_URL}?client_id={}&redirect_uri={}&response_type=code&scope={}&access_type=offline&prompt=consent%20select_account&state={state}",
        enc(settings.yt_client_id.trim()),
        enc(&redirect),
        enc(SCOPE)
    );
    open_browser(&url)?;

    // 等瀏覽器回來（最多 5 分鐘）；其他請求（favicon 之類）略過
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let deadline = Instant::now() + Duration::from_secs(300);
    let params = loop {
        if cancel.load(Ordering::SeqCst) {
            return Err("CANCELED".into());
        }
        if Instant::now() > deadline {
            return Err("等 Google 登入逾時（5 分鐘），請再按一次登入".into());
        }
        let mut stream = match listener.accept() {
            Ok((s, _)) => s,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(200));
                continue;
            }
            Err(e) => return Err(e.to_string()),
        };
        let _ = stream.set_nonblocking(false);
        let mut line = String::new();
        let _ = BufReader::new(&stream).read_line(&mut line);
        let target = line.split_whitespace().nth(1).unwrap_or("");
        let query = target.split_once('?').map_or("", |q| q.1);
        let params: HashMap<String, String> = query
            .split('&')
            .filter_map(|kv| kv.split_once('='))
            .map(|(k, v)| (k.to_string(), dec(v)))
            .collect();
        if !params.contains_key("code") && !params.contains_key("error") {
            let _ = stream.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            continue;
        }
        let ok = params.contains_key("code") && params.get("state") == Some(&state);
        let body = if ok {
            "授權完成，可以關掉這個分頁回到關鍵標題工具。"
        } else {
            "授權沒有完成，請回到關鍵標題工具再試一次。"
        };
        let page = format!("<!doctype html><meta charset=\"utf-8\"><title>關鍵標題工具</title><p style=\"font:18px sans-serif;margin:40px\">{body}</p>");
        let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}", page.len());
        break params;
    };
    if let Some(e) = params.get("error") {
        return Err(format!("Google 沒有授權：{e}"));
    }
    if params.get("state") != Some(&state) {
        return Err("授權回應對不上（state 不符），請再試一次".into());
    }
    let code = params.get("code").cloned().unwrap_or_default();
    let v = token_request(&[
        ("code", &code),
        ("client_id", settings.yt_client_id.trim()),
        ("client_secret", settings.yt_client_secret.trim()),
        ("redirect_uri", &redirect),
        ("grant_type", "authorization_code"),
    ])?;
    let refresh = v["refresh_token"].as_str().unwrap_or_default().to_string();
    if refresh.is_empty() {
        return Err(
            "Google 沒有給 refresh token，請到 Google 帳號的第三方存取移除本工具後再登入".into(),
        );
    }
    let access = v["access_token"].as_str().unwrap_or_default().to_string();
    let (channel, quota_err) = resolve_login_channel(channel_title(&access))?;
    save_token(
        app,
        &Token {
            refresh_token: refresh,
            access_token: access,
            expires_at: now() + v["expires_in"].as_u64().unwrap_or(3600),
            channel: channel.clone(),
            expired: false,
        },
    )?;
    if let Some(e) = quota_err {
        return Err(format!("已儲存登入，但{e}"));
    }
    Ok(channel)
}

#[derive(Serialize)]
pub struct AccountStatus {
    logged_in: bool,
    channel: String,
    /// 登入過，但 Google 已經不接受了（要重新登入）
    expired: bool,
}

#[tauri::command]
pub fn yt_account(app: AppHandle) -> AccountStatus {
    match load_token(&app) {
        Some(t) => AccountStatus {
            logged_in: !t.expired,
            channel: if t.channel.is_empty() {
                CHANNEL_PENDING_LABEL.to_string()
            } else {
                t.channel
            },
            expired: t.expired,
        },
        None => AccountStatus {
            logged_in: false,
            channel: String::new(),
            expired: false,
        },
    }
}

#[tauri::command]
pub async fn yt_login(app: AppHandle, settings: Settings) -> Result<String, String> {
    let cancel = Arc::new(AtomicBool::new(false));
    if let Some(prev) = app
        .state::<YoutubeState>()
        .login_cancel
        .lock()
        .unwrap()
        .replace(cancel.clone())
    {
        prev.store(true, Ordering::SeqCst);
    }
    tauri::async_runtime::spawn_blocking(move || login(&app, &settings, &cancel))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub fn yt_logout(app: AppHandle) -> Result<(), String> {
    let p = config_file(&app, "youtube_token.json")?;
    if p.exists() {
        std::fs::remove_file(p).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// 文稿 → 每段的標題、說明
#[tauri::command]
pub fn yt_meta(text: String) -> Vec<VideoMeta> {
    youtube::video_meta(&text)
}

/// 文稿 → 全集影片的說明（文稿最後的全集區）；全集區還沒內容＝null
#[tauri::command]
pub fn yt_full_meta(text: String) -> Option<VideoMeta> {
    youtube::full_meta(&text)
}

/// 這些檔上傳過的影片 ID（沒傳過的不列）
#[tauri::command]
pub fn yt_uploaded(app: AppHandle, paths: Vec<String>) -> HashMap<String, String> {
    let done = load_uploads(&app);
    paths
        .into_iter()
        .filter_map(|p| Some((p.clone(), done.get(&upload_key(&p)?)?.clone())))
        .collect()
}

#[derive(Serialize)]
pub struct VideoState {
    /// private／unlisted／public；影片被刪掉＝None
    privacy: Option<String>,
    /// 排程公開時間（有排程才有）
    publish_at: Option<String>,
}

/// 這些影片在 YouTube 上現在的狀態（每 50 支一次查詢，1 個配額單位）
#[tauri::command]
pub async fn yt_video_states(
    app: AppHandle,
    settings: Settings,
    ids: Vec<String>,
) -> Result<HashMap<String, VideoState>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let mut out: HashMap<String, VideoState> = ids
            .iter()
            .map(|id| {
                (
                    id.clone(),
                    VideoState {
                        privacy: None,
                        publish_at: None,
                    },
                )
            })
            .collect();
        for chunk in ids.chunks(50) {
            let url = format!(
                "https://www.googleapis.com/youtube/v3/videos?part=status&id={}",
                enc(&chunk.join(","))
            );
            let v = with_token(&app, &settings, |token| yt_get_json(token, &url))?;
            for item in v["items"].as_array().into_iter().flatten() {
                let id = item["id"].as_str().unwrap_or_default().to_string();
                out.insert(
                    id,
                    VideoState {
                        privacy: item["status"]["privacyStatus"].as_str().map(str::to_string),
                        publish_at: item["status"]["publishAt"].as_str().map(str::to_string),
                    },
                );
            }
        }
        Ok(out)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 在瀏覽器開 Studio 的影片編輯頁（補片尾、中插、確認版權、發布）
#[tauri::command]
pub fn yt_open(video_id: String) -> Result<(), String> {
    if !video_id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err("影片 ID 不對".into());
    }
    open_browser(&format!("https://studio.youtube.com/video/{video_id}/edit"))
}

#[tauri::command]
pub fn yt_cancel(state: State<YoutubeState>, n: usize) {
    if let Some(c) = state.cancels.lock().unwrap().get(&n) {
        c.store(true, Ordering::SeqCst);
    }
}

#[derive(Serialize)]
pub struct Playlist {
    id: String,
    title: String,
}

/// 頻道的播放清單（給下拉選單）。
/// `recent_only = true` 時只抓最新 1 頁（50 筆＝1 點配額），用來補抓今天新開的必選清單，避免把每日配額燒光。
#[tauri::command]
pub async fn yt_playlists(
    app: AppHandle,
    settings: Settings,
    recent_only: Option<bool>,
) -> Result<Vec<Playlist>, String> {
    let max_pages = playlist_page_limit(recent_only.unwrap_or(false));
    tauri::async_runtime::spawn_blocking(move || {
        let mut out = Vec::new();
        let mut page = String::new();
        for _ in 0..max_pages {
            let url = format!(
                "https://www.googleapis.com/youtube/v3/playlists?part=snippet&mine=true&maxResults={PLAYLIST_PAGE_SIZE}&pageToken={}",
                enc(&page)
            );
            let v = with_token(&app, &settings, |token| yt_get_json(token, &url))?;
            for item in v["items"].as_array().into_iter().flatten() {
                out.push(Playlist {
                    id: item["id"].as_str().unwrap_or_default().to_string(),
                    title: item["snippet"]["title"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                });
            }
            match v["nextPageToken"].as_str() {
                Some(t) => page = t.to_string(),
                None => break,
            }
        }
        fill_missing_channel(&app, &settings);
        Ok(out)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests;
