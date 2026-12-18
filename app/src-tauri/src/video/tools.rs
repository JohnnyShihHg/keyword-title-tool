//! 影片外部工具管理：ffmpeg / ffprobe / yt-dlp 的路徑搜尋與自動下載安裝。

use serde::Serialize;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};
use tauri::{AppHandle, Emitter, Manager};

pub(super) const FFMPEG: &str = "ffmpeg";
/// Windows 版 ffmpeg 鎖定 7.1.1：9.0 的 NVENC 要求 NVIDIA 驅動 610 以上，但 Pascal 世代
/// （Quadro P2000/P5000、GTX 10 系列）的驅動最新只到 580，用 9.0 就永遠用不了 N 卡編碼。
/// 換版本時改這裡，已安裝的會被提示重新下載。
const FFMPEG_BUILD: &str = "7.1.1-essentials";
const FFMPEG_BUILD_MARKER: &str = "ffmpeg-build.txt";
pub(super) const FFPROBE: &str = "ffprobe";
pub(super) const YTDLP: &str = "yt-dlp";
/// yt-dlp 超過這個天數沒更新就提醒（YouTube 常改版，yt-dlp 超過 90 天自己也會印過舊警告，提前到 60 天提醒）。
const YTDLP_STALE_DAYS: u64 = 60;
const SECONDS_PER_DAY: u64 = 86_400;

pub(super) fn is_older_than_days(mtime: SystemTime, now: SystemTime, days: u64) -> bool {
    now.duration_since(mtime)
        .is_ok_and(|age| age >= Duration::from_secs(days.saturating_mul(SECONDS_PER_DAY)))
}

fn tools_dir(app: &AppHandle) -> Result<PathBuf, String> {
    app.path()
        .app_local_data_dir()
        .map(|d| d.join("tools"))
        .map_err(|e| e.to_string())
}

pub(super) fn exe_name(tool: &str) -> String {
    format!("{tool}{}", std::env::consts::EXE_SUFFIX)
}

/// 先找程式自己下載的工具，找不到再找系統 PATH（開發時用 brew 裝的也能跑）。
pub(crate) fn find_tool(app: &AppHandle, tool: &str) -> Option<PathBuf> {
    let name = exe_name(tool);
    if let Ok(dir) = tools_dir(app) {
        let p = dir.join(&name);
        if p.is_file() {
            return Some(p);
        }
    }
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|d| d.join(&name))
            .find(|p| p.is_file())
    })
}

pub(crate) fn require_tool(app: &AppHandle, tool: &str) -> Result<PathBuf, String> {
    find_tool(app, tool)
        .ok_or_else(|| format!("找不到 {tool}，請到「設定 → 影片工具」按「下載工具」"))
}

#[derive(Serialize)]
pub struct ToolsStatus {
    ffmpeg: Option<String>,
    ffprobe: Option<String>,
    ytdlp: Option<String>,
    /// 這個平台能不能自動下載（Windows、Apple Silicon Mac）
    can_install: bool,
    /// 程式資料夾裡的 ffmpeg 不是目前指定的版本，建議重新下載
    ffmpeg_outdated: bool,
    /// 程式資料夾裡的 yt-dlp 超過指定天數沒更新，建議更新避免 YouTube 下載失敗
    ytdlp_outdated: bool,
}

fn status(app: &AppHandle) -> ToolsStatus {
    let show = |t: &str| find_tool(app, t).map(|p| p.display().to_string());
    let ffmpeg_outdated = cfg!(windows)
        && tools_dir(app).is_ok_and(|dir| {
            dir.join(exe_name(FFMPEG)).is_file()
                && std::fs::read_to_string(dir.join(FFMPEG_BUILD_MARKER))
                    .map_or(true, |v| v.trim() != FFMPEG_BUILD)
        });
    let ytdlp_outdated = !downloads_for(false, true).is_empty()
        && tools_dir(app).is_ok_and(|dir| {
            std::fs::metadata(dir.join(exe_name(YTDLP)))
                .and_then(|m| m.modified())
                .is_ok_and(|mtime| is_older_than_days(mtime, SystemTime::now(), YTDLP_STALE_DAYS))
        });
    ToolsStatus {
        ffmpeg: show(FFMPEG),
        ffprobe: show(FFPROBE),
        ytdlp: show(YTDLP),
        can_install: !downloads_for(true, true).is_empty(),
        ffmpeg_outdated,
        ytdlp_outdated,
    }
}

#[tauri::command]
pub fn tools_status(app: AppHandle) -> ToolsStatus {
    status(&app)
}

enum Payload {
    /// 壓縮檔：(壓縮檔內路徑結尾, 存成的檔名)
    Zip(&'static [(&'static str, &'static str)]),
    /// 單一執行檔，存成這個檔名
    File(&'static str),
}

pub(super) struct Download {
    pub(super) label: &'static str,
    url: &'static str,
    payload: Payload,
}

pub(super) fn downloads_for(ffmpeg: bool, ytdlp: bool) -> Vec<Download> {
    let mut list = Vec::new();
    if cfg!(windows) {
        if ffmpeg {
            list.push(Download {
                label: "ffmpeg",
                url: "https://github.com/GyanD/codexffmpeg/releases/download/7.1.1/ffmpeg-7.1.1-essentials_build.zip",
                payload: Payload::Zip(&[("bin/ffmpeg.exe", "ffmpeg.exe"), ("bin/ffprobe.exe", "ffprobe.exe")]),
            });
        }
        if ytdlp {
            list.push(Download {
                label: "yt-dlp",
                url: "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe",
                payload: Payload::File("yt-dlp.exe"),
            });
        }
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        if ffmpeg {
            list.push(Download {
                label: "ffmpeg",
                url:
                    "https://ffmpeg.martin-riedl.de/redirect/latest/macos/arm64/release/ffmpeg.zip",
                payload: Payload::Zip(&[("ffmpeg", "ffmpeg")]),
            });
            list.push(Download {
                label: "ffprobe",
                url: "https://ffmpeg.martin-riedl.de/redirect/latest/macos/arm64/release/ffprobe.zip",
                payload: Payload::Zip(&[("ffprobe", "ffprobe")]),
            });
        }
        if ytdlp {
            list.push(Download {
                label: "yt-dlp",
                url: "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp_macos",
                payload: Payload::File("yt-dlp"),
            });
        }
    }
    list
}

#[derive(Clone, Serialize)]
pub(super) struct ToolsProgress {
    pub(super) label: String,
    pub(super) downloaded: u64,
    pub(super) total: u64,
}

/// `which`：`all`、`ffmpeg`、`ytdlp`。yt-dlp 要常更新（YouTube 常改版），所以可以單獨重抓。
#[tauri::command]
pub async fn install_tools(app: AppHandle, which: String) -> Result<ToolsStatus, String> {
    let (ffmpeg, ytdlp) = match which.as_str() {
        "ffmpeg" => (true, false),
        "ytdlp" => (false, true),
        _ => (true, true),
    };
    let list = downloads_for(ffmpeg, ytdlp);
    if list.is_empty() {
        return Err("這個系統不支援自動下載，請自行安裝 ffmpeg 和 yt-dlp".to_string());
    }
    let dir = tools_dir(&app)?;
    let app2 = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        install_into(&dir, &list, &|p| {
            let _ = app2.emit("tools-progress", p);
        })
    })
    .await
    .map_err(|e| e.to_string())??;
    Ok(status(&app))
}

pub(super) fn install_into(
    dir: &Path,
    list: &[Download],
    on_progress: &dyn Fn(ToolsProgress),
) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    list.iter()
        .try_for_each(|d| install_one(dir, d, on_progress))
}

fn install_one(
    dir: &Path,
    d: &Download,
    on_progress: &dyn Fn(ToolsProgress),
) -> Result<(), String> {
    let tmp = dir.join(format!("{}.download", d.label));
    download_to(d, &tmp, on_progress)?;
    let result = match d.payload {
        Payload::File(name) => replace_file(&tmp, &dir.join(name)),
        Payload::Zip(entries) => extract(&tmp, dir, entries),
    };
    let _ = std::fs::remove_file(&tmp);
    if result.is_ok() && d.label == "ffmpeg" {
        std::fs::write(dir.join(FFMPEG_BUILD_MARKER), FFMPEG_BUILD).map_err(|e| e.to_string())?;
    }
    result
}

fn download_to(
    d: &Download,
    dest: &Path,
    on_progress: &dyn Fn(ToolsProgress),
) -> Result<(), String> {
    let resp = ureq::get(d.url)
        .call()
        .map_err(|e| format!("下載 {} 失敗：{e}", d.label))?;
    let total: u64 = resp
        .header("Content-Length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut reader = resp.into_reader();
    let mut file = std::fs::File::create(dest).map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; 256 * 1024];
    let mut downloaded = 0u64;
    let mut last_emit = Instant::now() - Duration::from_secs(1);
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("下載 {} 中斷：{e}", d.label))?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        downloaded += n as u64;
        if last_emit.elapsed() > Duration::from_millis(200) {
            last_emit = Instant::now();
            on_progress(ToolsProgress {
                label: d.label.into(),
                downloaded,
                total,
            });
        }
    }
    on_progress(ToolsProgress {
        label: d.label.into(),
        downloaded,
        total: downloaded,
    });
    if total > 0 && downloaded != total {
        return Err(format!("下載 {} 不完整（{downloaded}/{total}）", d.label));
    }
    Ok(())
}

fn extract(zip_path: &Path, dir: &Path, entries: &[(&str, &str)]) -> Result<(), String> {
    let file = std::fs::File::open(zip_path).map_err(|e| e.to_string())?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("壓縮檔損壞：{e}"))?;
    for (suffix, dest_name) in entries {
        let index = (0..archive.len())
            .find(|&i| {
                archive
                    .by_index(i)
                    .map(|f| f.name().replace('\\', "/").ends_with(suffix))
                    .unwrap_or(false)
            })
            .ok_or_else(|| format!("壓縮檔裡找不到 {suffix}"))?;
        let mut entry = archive.by_index(index).map_err(|e| e.to_string())?;
        let tmp = dir.join(format!("{dest_name}.extract"));
        let mut out = std::fs::File::create(&tmp).map_err(|e| e.to_string())?;
        std::io::copy(&mut entry, &mut out).map_err(|e| e.to_string())?;
        drop(out);
        replace_file(&tmp, &dir.join(dest_name))?;
    }
    Ok(())
}

fn replace_file(from: &Path, to: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(from, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
    }
    if to.exists() {
        std::fs::remove_file(to)
            .map_err(|e| format!("無法覆蓋 {}（是否正在使用中？）：{e}", to.display()))?;
    }
    std::fs::rename(from, to).map_err(|e| e.to_string())
}
