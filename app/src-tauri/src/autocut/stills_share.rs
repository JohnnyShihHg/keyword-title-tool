//! 替換畫面（靜圖）管理、清空資料夾與成品複製到共用資料夾。

use super::AutocutState;
use keyword_title_core::autocut::{cache, stills};
use serde::Serialize;
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, State};

/// 刪掉的靜圖搬到這裡（不掃、可以找回來）
const STILLS_REMOVED: &str = "_已移除";

/// 靜圖資料夾本身（""）＋各段子資料夾（「第N段」）
pub(super) fn still_dirs(dir: &Path) -> std::io::Result<Vec<(String, PathBuf)>> {
    let mut out = vec![(String::new(), dir.to_path_buf())];
    for e in std::fs::read_dir(dir)?.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if e.path().is_dir() && stills::segment_of_dir(&name).is_some() {
            out.push((name, e.path()));
        }
    }
    Ok(out)
}

fn is_still(p: &Path) -> bool {
    let ext = p
        .extension()
        .and_then(|x| x.to_str())
        .map(|x| x.to_lowercase());
    matches!(ext.as_deref(), Some("jpg" | "jpeg" | "png"))
}

pub(super) fn still_files(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && is_still(p))
        .collect();
    v.sort();
    v
}

/// 段號 → 那段的子資料夾（0＝靜圖資料夾本身，每段都比）
fn segment_dir(dir: &Path, n: usize) -> PathBuf {
    if n == 0 {
        return dir.to_path_buf();
    }
    // 已經有「第二段」這種寫法的就沿用
    still_dirs(dir)
        .ok()
        .and_then(|v| {
            v.into_iter()
                .find(|(name, _)| stills::segment_of_dir(name) == Some(n))
        })
        .map_or_else(|| dir.join(format!("第{n}段")), |(_, p)| p)
}

#[tauri::command]
pub fn stills_list(dir: String) -> Result<BTreeMap<usize, Vec<String>>, String> {
    let dir = Path::new(&dir);
    let mut out = BTreeMap::new();
    for (sub, p) in still_dirs(dir).map_err(|e| format!("讀不到靜圖資料夾：{e}"))? {
        let n = stills::segment_of_dir(&sub).unwrap_or(0);
        out.entry(n)
            .or_insert_with(Vec::new)
            .extend(still_files(&p).into_iter().map(|p| p.display().to_string()));
    }
    Ok(out)
}

/// 網路上的路徑（UNC 或對應成磁碟機代號的網路磁碟）：Windows 的垃圾桶管不到，也是別人共用的檔案
pub(super) fn on_network(p: &Path) -> bool {
    let s = p.to_string_lossy();
    // `\\?\C:\…` 是本機路徑的長路徑寫法，`\\?\UNC\…` 才是網路
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        return rest.starts_with("UNC\\");
    }
    if s.starts_with(r"\\") {
        return true;
    }
    #[cfg(windows)]
    {
        use windows::core::HSTRING;
        use windows::Win32::Storage::FileSystem::GetDriveTypeW;
        const DRIVE_REMOTE: u32 = 4;
        let mut c = s.chars();
        if let (Some(d), Some(':')) = (c.next(), c.next()) {
            return unsafe { GetDriveTypeW(&HSTRING::from(format!("{d}:\\"))) } == DRIVE_REMOTE;
        }
    }
    false
}

/// 搬檔：同一顆磁碟直接改名；跨磁碟就複製完再把原檔刪掉
fn move_file(src: &Path, dst: &Path) -> Result<(), String> {
    if std::fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    std::fs::copy(src, dst).map_err(|e| format!("搬不動 {}：{e}", src.display()))?;
    std::fs::remove_file(src).map_err(|e| format!("已複製到 {}，但原檔刪不掉：{e}", dst.display()))
}

fn unique_dest(dir: &Path, src: &Path) -> PathBuf {
    let stem = src.file_stem().unwrap_or_default().to_string_lossy();
    let ext = src.extension().unwrap_or_default().to_string_lossy();
    let mut dst = dir.join(src.file_name().unwrap_or_default());
    let mut k = 2;
    while dst.exists() {
        dst = dir.join(format!("{stem} ({k}).{ext}"));
        k += 1;
    }
    dst
}

pub(super) fn stills_add_files(
    dir: String,
    n: usize,
    paths: Vec<String>,
) -> Result<Vec<String>, String> {
    let root = Path::new(&dir);
    let to = segment_dir(root, n);
    std::fs::create_dir_all(&to).map_err(|e| format!("建不了資料夾 {}：{e}", to.display()))?;
    let inside: Vec<PathBuf> = still_dirs(root)
        .unwrap_or_default()
        .into_iter()
        .map(|(_, p)| p)
        .collect();
    let mut out = Vec::new();
    for src in paths.iter().map(PathBuf::from).filter(|p| is_still(p)) {
        if src.parent() == Some(to.as_path()) {
            out.push(src.display().to_string());
            continue;
        }
        let dst = unique_dest(&to, &src);
        let inside_stills = src.parent().is_some_and(|p| inside.iter().any(|d| d == p));
        if inside_stills || !on_network(&src) {
            move_file(&src, &dst)?;
        } else {
            std::fs::copy(&src, &dst).map_err(|e| format!("複製不了 {}：{e}", src.display()))?;
        }
        out.push(dst.display().to_string());
    }
    Ok(out)
}

#[tauri::command]
pub fn stills_add(
    state: State<'_, AutocutState>,
    dir: String,
    n: usize,
    paths: Vec<String>,
) -> Result<Vec<String>, String> {
    let out = stills_add_files(dir, n, paths)?;
    if let Some(s) = state.shared.lock().unwrap().as_ref() {
        s.notify_wake();
    }
    Ok(out)
}

#[tauri::command]
pub fn stills_remove(
    state: State<'_, AutocutState>,
    dir: String,
    path: String,
) -> Result<(), String> {
    let src = PathBuf::from(&path);
    let trash = Path::new(&dir).join(STILLS_REMOVED);
    std::fs::create_dir_all(&trash).map_err(|e| format!("建不了資料夾：{e}"))?;
    if src.file_name().is_none() {
        return Err("不是檔案".into());
    }
    let dst = unique_dest(&trash, &src);
    std::fs::rename(&src, &dst).map_err(|e| format!("移不走 {}：{e}", src.display()))?;
    if let Some(s) = state.shared.lock().unwrap().as_ref() {
        s.notify_wake();
    }
    Ok(())
}

#[tauri::command]
pub fn clear_folder(
    state: State<'_, AutocutState>,
    dir: String,
    watch_dir: String,
) -> Result<usize, String> {
    if state
        .shared
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(|s| s.running.load(Ordering::SeqCst))
    {
        return Err("監看中不能清空，請先停止".into());
    }
    let dir = dir.trim();
    if dir.is_empty() {
        return Err("還沒選資料夾".into());
    }
    let path = Path::new(dir);
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    if !watch_dir.trim().is_empty() && canon(path) == canon(Path::new(watch_dir.trim())) {
        return Err("這是側錄資料夾，不清空".into());
    }
    if on_network(path) {
        return Err("這是網路磁碟，沒有垃圾桶（刪了救不回來），請自己到資料夾裡清".into());
    }
    let entries: Vec<PathBuf> = std::fs::read_dir(path)
        .map_err(|e| format!("讀不到 {dir}：{e}"))?
        .flatten()
        .map(|e| e.path())
        .collect();
    if let Some(rec) = entries.iter().find(|p| {
        p.file_name()
            .is_some_and(|n| cache::name_timestamp(&n.to_string_lossy()).is_some())
    }) {
        return Err(format!(
            "裡面有側錄檔（{}），不清空",
            rec.file_name().unwrap_or_default().to_string_lossy()
        ));
    }
    if entries.is_empty() {
        return Ok(0);
    }
    trash::delete_all(&entries).map_err(|e| format!("移到垃圾桶失敗：{e}"))?;
    Ok(entries.len())
}

#[tauri::command]
pub fn stills_find(
    dir: String,
    prefix: String,
    range: Option<(u32, u32)>,
) -> Result<Vec<String>, String> {
    let squash = |s: &str| {
        s.chars()
            .filter(|c| !c.is_whitespace())
            .flat_map(|c| c.to_lowercase())
            .collect::<String>()
    };
    let want = squash(&prefix);
    let rd = std::fs::read_dir(&dir).map_err(|e| format!("讀不到 {dir}：{e}"))?;
    let mut out: Vec<String> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && is_still(p))
        .filter(|p| {
            let stem = squash(&p.file_stem().unwrap_or_default().to_string_lossy());
            let Some(rest) = stem.strip_prefix(&want) else {
                return false;
            };
            match range {
                None => true,
                Some((a, b)) => {
                    let num: String = rest
                        .trim_start_matches(|c: char| !c.is_ascii_digit())
                        .chars()
                        .take_while(|c| c.is_ascii_digit())
                        .collect();
                    num.parse::<u32>().is_ok_and(|k| k >= a && k <= b)
                }
            }
        })
        .map(|p| p.display().to_string())
        .collect();
    out.sort();
    Ok(out)
}

#[derive(Clone, Serialize)]
struct ShareCopy {
    n: usize,
    state: &'static str,
    progress: f64,
    dest: String,
    error: Option<String>,
}

#[tauri::command]
pub fn autocut_copy_to_share(
    app: AppHandle,
    settings: keyword_title_core::Settings,
    date: String,
    n: usize,
    src: String,
    overwrite: Option<bool>,
) -> Result<String, String> {
    let overwrite = overwrite.unwrap_or(false);
    let txt = keyword_title_core::sync::file_path(&settings, &date)
        .ok_or("共用資料夾設定不完整（設定頁的共用資料夾根目錄、資料夾格式）")?;
    let dir = txt.parent().ok_or("共用資料夾設定不完整")?.to_path_buf();
    let ext = Path::new(&src)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("mp4")
        .to_string();
    let name = format!("{date}-{n}.{ext}");
    let dest = dir.join(&name);
    let dest_s = dest.display().to_string();
    let out = dest_s.clone();
    std::thread::spawn(move || {
        let emit = |state: &'static str, progress: f64, error: Option<String>| {
            let _ = app.emit(
                "share-copy",
                ShareCopy {
                    n,
                    state,
                    progress,
                    dest: dest_s.clone(),
                    error,
                },
            );
        };
        if dest.exists() && !overwrite {
            return emit("skipped", 0.0, None);
        }
        if !dir.is_dir() {
            return emit(
                "failed",
                0.0,
                Some(format!("當天資料夾 {} 還沒建立", dir.display())),
            );
        }
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        let tmp = dir.join(format!(".~{name}.{stamp}.tmp"));
        let result = copy_with_progress(Path::new(&src), &tmp, &|p| emit("copying", p, None))
            .and_then(|()| {
                // 複製期間有人放了同名檔：不蓋（重出的成品例外，就是要換掉舊的）
                if dest.exists() && !overwrite {
                    return Ok(false);
                }
                std::fs::rename(&tmp, &dest)
                    .map(|()| true)
                    .map_err(|e| format!("換不掉共用資料夾的舊檔（可能有人開著在看）：{e}"))
            });
        match result {
            Ok(true) => emit("done", 1.0, None),
            Ok(false) => {
                let _ = std::fs::remove_file(&tmp);
                emit("skipped", 0.0, None);
            }
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                emit("failed", 0.0, Some(e));
            }
        }
    });
    Ok(out)
}

fn copy_with_progress(src: &Path, dst: &Path, progress: &dyn Fn(f64)) -> Result<(), String> {
    use std::io::Write;
    let mut r = std::fs::File::open(src).map_err(|e| format!("讀不到成品：{e}"))?;
    let total = r.metadata().map_err(|e| e.to_string())?.len().max(1);
    let mut w = std::fs::File::create(dst).map_err(|e| format!("寫不進共用資料夾：{e}"))?;
    let mut buf = vec![0u8; 8 * 1024 * 1024];
    let (mut done, mut last) = (0u64, Instant::now());
    loop {
        let k = r.read(&mut buf).map_err(|e| format!("讀取成品失敗：{e}"))?;
        if k == 0 {
            break;
        }
        w.write_all(&buf[..k])
            .map_err(|e| format!("寫入共用資料夾失敗：{e}"))?;
        done += k as u64;
        if last.elapsed() > Duration::from_secs(1) {
            progress(done as f64 / total as f64);
            last = Instant::now();
        }
    }
    w.flush().map_err(|e| format!("寫入共用資料夾失敗：{e}"))
}

#[cfg(windows)]
pub(super) fn free_disk_bytes(dir: &Path) -> Option<u64> {
    use windows::core::HSTRING;
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let mut avail = 0u64;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            &HSTRING::from(dir.as_os_str()),
            Some(&mut avail),
            None,
            None,
        )
        .is_ok()
    };
    ok.then_some(avail)
}

#[cfg(not(windows))]
pub(super) fn free_disk_bytes(_dir: &Path) -> Option<u64> {
    None
}
