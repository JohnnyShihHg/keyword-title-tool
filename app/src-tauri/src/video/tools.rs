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
pub(super) const DENO: &str = "deno";
/// yt-dlp 超過這個天數沒更新就提醒（YouTube 常改版，yt-dlp 超過 90 天自己也會印過舊警告，提前到 60 天提醒）。
const YTDLP_STALE_DAYS: u64 = 60;
const SECONDS_PER_DAY: u64 = 86_400;

const ORT_DIR: &str = "ort";
const ORT_VERSION: &str = "1.24.4+dml1.15.4";
const ORT_VERSION_MARKER: &str = "ort-version.txt";
const ORT_DLLS: &[&str] = &[
    "onnxruntime.dll",
    "onnxruntime_providers_shared.dll",
    "DirectML.dll",
];

const AI_DIR: &str = "ai";
const AI_MODELS_VERSION: &str = "ai-v1";
const AI_MODELS_VERSION_MARKER: &str = "ai-models-version.txt";
const AI_FILES: &[&str] = &[
    "clip_vit_b32_vision.onnx",
    "ch_PP-OCRv5_det_mobile.onnx",
    "ch_PP-OCRv5_rec_mobile.onnx",
    "ch_PP-OCRv5_rec_server.onnx",
    "ppocrv5_dict.txt",
    "xfeat_640x352.onnx",
];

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

pub(crate) fn ai_tools_dir(app: &AppHandle) -> Option<PathBuf> {
    tools_dir(app)
        .ok()
        .filter(|dir| dir.join(ORT_DIR).join(ORT_DLLS[0]).is_file())
}

pub(super) fn ai_files_ready(dir: &Path) -> bool {
    let ort_dir = dir.join(ORT_DIR);
    let ai_dir = dir.join(AI_DIR);
    ORT_DLLS.iter().all(|f| ort_dir.join(f).is_file())
        && AI_FILES.iter().all(|f| ai_dir.join(f).is_file())
}

#[derive(Serialize)]
pub struct ToolsStatus {
    ffmpeg: Option<String>,
    ffprobe: Option<String>,
    ytdlp: Option<String>,
    deno: Option<String>,
    /// 這個平台能不能自動下載（Windows、Apple Silicon Mac）
    can_install: bool,
    /// 程式資料夾裡的 ffmpeg 不是目前指定的版本，建議重新下載
    ffmpeg_outdated: bool,
    /// 程式資料夾裡的 yt-dlp 超過指定天數沒更新，建議更新避免 YouTube 下載失敗
    ytdlp_outdated: bool,
    /// yt-dlp 已裝但缺少 deno（新版 YouTube 解簽章需要），建議按「只更新 yt-dlp」自動補裝
    deno_missing: bool,
    /// 本機 AI 執行環境與所有模型檔都已就緒
    ai_ready: bool,
    /// 本機 AI 模型資料夾路徑（就緒時才有值）
    ai_dir: Option<String>,
    /// 這個平台能不能自動下載本機 AI 模型（目前僅 Windows）
    can_install_ai: bool,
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
    let ytdlp = show(YTDLP);
    let deno = show(DENO);
    let deno_missing = !downloads_for(false, true).is_empty() && ytdlp.is_some() && deno.is_none();
    let ai_dir = tools_dir(app)
        .ok()
        .filter(|dir| ai_files_ready(dir))
        .map(|dir| dir.join(AI_DIR).display().to_string());
    let ai_ready = ai_dir.is_some();
    ToolsStatus {
        ffmpeg: show(FFMPEG),
        ffprobe: show(FFPROBE),
        ytdlp,
        deno,
        can_install: !downloads_for(true, true).is_empty(),
        ffmpeg_outdated,
        ytdlp_outdated,
        deno_missing,
        ai_ready,
        ai_dir,
        can_install_ai: !ai_downloads().is_empty(),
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

impl Download {
    #[cfg(test)]
    pub(super) fn dest_paths(&self) -> Vec<&'static str> {
        match self.payload {
            Payload::Zip(entries) => entries.iter().map(|(_, dest)| *dest).collect(),
            Payload::File(name) => vec![name],
        }
    }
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
            list.push(Download {
                label: "deno",
                url: "https://github.com/denoland/deno/releases/latest/download/deno-x86_64-pc-windows-msvc.zip",
                payload: Payload::Zip(&[("deno.exe", "deno.exe")]),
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
            list.push(Download {
                label: "deno",
                url: "https://github.com/denoland/deno/releases/latest/download/deno-aarch64-apple-darwin.zip",
                payload: Payload::Zip(&[("deno", "deno")]),
            });
        }
    }
    list
}

pub(super) fn ai_downloads() -> Vec<Download> {
    if !cfg!(windows) {
        return Vec::new();
    }
    vec![
        Download {
            label: "ort-dml",
            url: "https://api.nuget.org/v3-flatcontainer/microsoft.ml.onnxruntime.directml/1.24.4/microsoft.ml.onnxruntime.directml.1.24.4.nupkg",
            payload: Payload::Zip(&[
                ("runtimes/win-x64/native/onnxruntime.dll", "ort/onnxruntime.dll"),
                (
                    "runtimes/win-x64/native/onnxruntime_providers_shared.dll",
                    "ort/onnxruntime_providers_shared.dll",
                ),
            ]),
        },
        Download {
            label: "directml",
            url: "https://api.nuget.org/v3-flatcontainer/microsoft.ai.directml/1.15.4/microsoft.ai.directml.1.15.4.nupkg",
            payload: Payload::Zip(&[("bin/x64-win/DirectML.dll", "ort/DirectML.dll")]),
        },
        Download {
            label: "clip",
            url: "https://huggingface.co/Qdrant/clip-ViT-B-32-vision/resolve/main/model.onnx",
            payload: Payload::File("ai/clip_vit_b32_vision.onnx"),
        },
        Download {
            label: "ocr-det",
            url: "https://www.modelscope.cn/models/RapidAI/RapidOCR/resolve/v3.5.0/onnx/PP-OCRv5/det/ch_PP-OCRv5_mobile_det.onnx",
            payload: Payload::File("ai/ch_PP-OCRv5_det_mobile.onnx"),
        },
        Download {
            label: "ocr-rec-mobile",
            url: "https://www.modelscope.cn/models/RapidAI/RapidOCR/resolve/v3.5.0/onnx/PP-OCRv5/rec/ch_PP-OCRv5_rec_mobile_infer.onnx",
            payload: Payload::File("ai/ch_PP-OCRv5_rec_mobile.onnx"),
        },
        Download {
            label: "ocr-rec-server",
            url: "https://www.modelscope.cn/models/RapidAI/RapidOCR/resolve/v3.5.0/onnx/PP-OCRv5/rec/ch_PP-OCRv5_rec_server_infer.onnx",
            payload: Payload::File("ai/ch_PP-OCRv5_rec_server.onnx"),
        },
        Download {
            label: "ocr-dict",
            url: "https://www.modelscope.cn/models/RapidAI/RapidOCR/resolve/v3.5.0/paddle/PP-OCRv5/rec/ch_PP-OCRv5_rec_server_infer/ppocrv5_dict.txt",
            payload: Payload::File("ai/ppocrv5_dict.txt"),
        },
        Download {
            label: "xfeat",
            url: "https://github.com/Kazuhito00/XFeat-Image-Matching-ONNX-Sample/raw/main/onnx_model/xfeat_640x352.onnx",
            payload: Payload::File("ai/xfeat_640x352.onnx"),
        },
    ]
}

#[derive(Clone, Serialize)]
pub(super) struct ToolsProgress {
    pub(super) label: String,
    pub(super) downloaded: u64,
    pub(super) total: u64,
}

/// `which`：`all`、`ffmpeg`、`ytdlp`、`ai`。yt-dlp 要常更新（YouTube 常改版），所以可以單獨重抓。
#[tauri::command]
pub async fn install_tools(app: AppHandle, which: String) -> Result<ToolsStatus, String> {
    let is_ai = which == "ai";
    let list = if is_ai {
        ai_downloads()
    } else {
        let (ffmpeg, ytdlp) = match which.as_str() {
            "ffmpeg" => (true, false),
            "ytdlp" => (false, true),
            _ => (true, true),
        };
        downloads_for(ffmpeg, ytdlp)
    };
    if list.is_empty() {
        return Err(if is_ai {
            "目前只有 Windows 支援自動下載本機 AI 模型".to_string()
        } else {
            "這個系統不支援自動下載，請自行安裝 ffmpeg 和 yt-dlp".to_string()
        });
    }
    let dir = tools_dir(&app)?;
    let app2 = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let emit = |p: ToolsProgress| {
            let _ = app2.emit("tools-progress", p);
        };
        if is_ai {
            install_ai_into(&dir, &list, &emit)
        } else {
            install_into(&dir, &list, &emit)
        }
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

pub(super) fn install_ai_into(
    dir: &Path,
    list: &[Download],
    on_progress: &dyn Fn(ToolsProgress),
) -> Result<(), String> {
    install_into(dir, list, on_progress)?;
    write_ai_markers(dir)
}

pub(super) fn write_ai_markers(dir: &Path) -> Result<(), String> {
    let ort_dir = dir.join(ORT_DIR);
    let ai_dir = dir.join(AI_DIR);
    std::fs::create_dir_all(&ort_dir).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&ai_dir).map_err(|e| e.to_string())?;
    std::fs::write(ort_dir.join(ORT_VERSION_MARKER), ORT_VERSION).map_err(|e| e.to_string())?;
    std::fs::write(ai_dir.join(AI_MODELS_VERSION_MARKER), AI_MODELS_VERSION)
        .map_err(|e| e.to_string())?;
    Ok(())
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

pub(super) fn extract(zip_path: &Path, dir: &Path, entries: &[(&str, &str)]) -> Result<(), String> {
    let file = std::fs::File::open(zip_path).map_err(|e| e.to_string())?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("壓縮檔損壞：{e}"))?;
    for (suffix, dest_name) in entries {
        let index = (0..archive.len())
            .find(|&i| {
                archive
                    .by_index(i)
                    .map(|f| {
                        if f.is_dir() {
                            return false;
                        }
                        let name = f.name().replace('\\', "/");
                        name == *suffix || name.ends_with(&format!("/{suffix}"))
                    })
                    .unwrap_or(false)
            })
            .ok_or_else(|| format!("壓縮檔裡找不到 {suffix}"))?;
        let mut entry = archive.by_index(index).map_err(|e| e.to_string())?;
        let tmp = dir.join(format!("{}.extract", dest_name.replace('/', "_")));
        if let Some(parent) = tmp.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let mut out = std::fs::File::create(&tmp).map_err(|e| e.to_string())?;
        let copy_res = std::io::copy(&mut entry, &mut out);
        drop(out);
        if let Err(e) = copy_res {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.to_string());
        }
        replace_file(&tmp, &dir.join(dest_name))?;
    }
    Ok(())
}

fn replace_file(from: &Path, to: &Path) -> Result<(), String> {
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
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
