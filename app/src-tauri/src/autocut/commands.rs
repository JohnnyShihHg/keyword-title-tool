//! Tauri 指令：開始／停止監看、狀態查詢、即時選項更新、當天設定備份與開啟檔案總管。

use super::chain_all::chain_marker;
use super::lock::{write_last_autocut, LockGuard};
use super::render::render_loop;
use super::watcher::Watcher;
use super::{
    AutocutConfig, AutocutState, AutocutStatus, Bar, Chain, Job, LiveOptions, ManualMask, Render,
    Shared, TitlesSource,
};
use crate::video::{command, require_tool};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{mpsc, Arc};
use tauri::{AppHandle, State};

#[tauri::command]
pub fn autocut_start(
    app: AppHandle,
    state: State<'_, AutocutState>,
    config: AutocutConfig,
) -> Result<(), String> {
    start(app, &state, config)
}

/// 開始監看（畫面按「開始監看」或整批模式）。整批模式跑完會寫好報告並結束程式。
pub fn start(app: AppHandle, state: &AutocutState, config: AutocutConfig) -> Result<(), String> {
    let mut slot = state.shared.lock().unwrap();
    if slot
        .as_ref()
        .is_some_and(|s| s.running.load(Ordering::SeqCst))
    {
        return Err("已經在監看中".into());
    }
    if !Path::new(&config.watch_dir).is_dir() {
        return Err(format!("找不到側錄資料夾：{}", config.watch_dir));
    }
    if config.output_dir.trim().is_empty() {
        return Err("請選擇成品資料夾".into());
    }
    let lock = LockGuard::acquire(&config.output_dir, config.batch)?;
    let ffmpeg = require_tool(&app, "ffmpeg")?;
    let ffprobe = require_tool(&app, "ffprobe")?;

    write_last_autocut(&config, !config.batch);
    let shared = Arc::new(Shared::default());
    shared.running.store(true, Ordering::SeqCst);
    shared
        .auto_render
        .store(config.auto_render, Ordering::SeqCst);
    shared.make_all.store(config.make_all, Ordering::SeqCst);
    if let TitlesSource::Text(t) = &config.titles {
        *shared.titles_text.lock().unwrap() = t.clone();
    }
    *shared.config.lock().unwrap() = Some(config.clone());
    *shared.chains.lock().unwrap() = config.chains.clone();
    *shared.bars.lock().unwrap() = config.bars.clone();
    *shared.manual_masks.lock().unwrap() = config.manual_masks.clone();
    if config.batch {
        let p = Path::new(&config.output_dir)
            .join(".autocut")
            .join("batch.log");
        let _ = std::fs::remove_file(&p);
        *shared.log_file.lock().unwrap() = Some(p);
    }
    let (tx, rx) = mpsc::channel();
    *shared.jobs.lock().unwrap() = Some(tx);
    *slot = Some(shared.clone());
    *state.last.lock().unwrap() = Some(shared.clone());

    let (app2, shared2, ffmpeg2) = (app.clone(), shared.clone(), ffmpeg.clone());
    let cfg2 = config.clone();
    let render =
        std::thread::spawn(move || render_loop(&app2, &shared2, &ffmpeg2, &ffprobe, &cfg2, rx));
    let (batch, output_dir, cfg_end) = (config.batch, config.output_dir.clone(), config.clone());
    std::thread::spawn(move || {
        let r = Watcher::new(app.clone(), shared.clone(), config, ffmpeg)
            .and_then(|mut w| w.run(&lock));
        if let Err(e) = r {
            *shared.message.lock().unwrap() = e.clone();
            shared.log(&app, format!("★ {e}"));
        }
        // 監看停了：出片佇列送完就收（停止鍵會直接砍掉正在出的片）
        shared.jobs.lock().unwrap().take();
        let _ = render.join();
        for slot in [&shared.renders, &shared.chain_renders] {
            for r in slot.lock().unwrap().values_mut() {
                if matches!(r, Render::Queued | Render::Rendering(_)) {
                    *r = Render::Failed("已停止".into());
                }
            }
        }
        *shared.all_progress.lock().unwrap() = None;
        shared.running.store(false, Ordering::SeqCst);
        write_last_autocut(&cfg_end, false);
        shared.publish(&app);
        if batch {
            // 出片、合成全集的耗時也要進報告
            shared.write_report_file(&output_dir);
            shared.log(&app, "整批完成，結束程式");
            app.exit(0);
        }
    });
    Ok(())
}

#[tauri::command]
pub fn autocut_stop(state: State<'_, AutocutState>) {
    if let Some(s) = state.shared.lock().unwrap().as_ref() {
        s.stop.store(true, Ordering::SeqCst);
        if let Some(c) = s.scan_child.lock().unwrap().as_mut() {
            let _ = c.kill();
        }
        s.kill_all_renders();
    }
}

/// 畫面重新開啟時拿目前狀態（沒在跑時是上一次的結果）
#[tauri::command]
pub fn autocut_status(state: State<'_, AutocutState>) -> AutocutStatus {
    state
        .last
        .lock()
        .unwrap()
        .as_ref()
        .map(|s| s.status())
        .unwrap_or_default()
}

/// 手動重出某段（靜圖、壓 BAR 或手動遮罩更新後）：先喚醒監看重新載入與規劃，再送出最新 job
#[tauri::command]
pub fn autocut_render(
    app: AppHandle,
    state: State<'_, AutocutState>,
    n: usize,
) -> Result<(), String> {
    let shared = state
        .shared
        .lock()
        .unwrap()
        .clone()
        .filter(|s| s.running.load(Ordering::SeqCst))
        .ok_or("監看已停止，請先按「開始監看」")?;
    let complete = shared
        .plan
        .lock()
        .unwrap()
        .iter()
        .find(|p| p.n == n)
        .is_some_and(|p| p.job.is_some());
    if !complete {
        return Err(format!("第 {n} 段還不完整，不能出片"));
    }
    if matches!(
        shared.renders.lock().unwrap().get(&n),
        Some(Render::Queued | Render::Rendering(_))
    ) {
        return Err(format!("第 {n} 段已經在出片佇列裡"));
    }
    if shared.jobs.lock().unwrap().is_none() {
        return Err("出片已停止".into());
    }
    // 手動重出：串接也一定跟著重串（不然設定沒變時會沿用舊的串接成品）
    if let Some(cfg) = shared.config.lock().unwrap().as_ref() {
        let _ = std::fs::remove_file(chain_marker(cfg, n));
    }
    shared.renders.lock().unwrap().insert(n, Render::Queued);
    shared.pending_renders.lock().unwrap().insert(n);
    shared.notify_wake();
    shared.publish(&app);
    Ok(())
}

fn running_shared(state: &State<'_, AutocutState>) -> Option<Arc<Shared>> {
    state
        .shared
        .lock()
        .unwrap()
        .clone()
        .filter(|s| s.running.load(Ordering::SeqCst))
}

#[tauri::command]
pub fn autocut_set_chain(
    app: AppHandle,
    state: State<'_, AutocutState>,
    n: usize,
    chain: Option<Chain>,
    retry: Option<bool>,
) {
    let Some(shared) = running_shared(&state) else {
        return;
    };
    match chain {
        Some(c) => shared.chains.lock().unwrap().insert(n, c),
        None => shared.chains.lock().unwrap().remove(&n),
    };
    shared.queue_chain(n, retry.unwrap_or(false));
    shared.publish(&app);
}

#[tauri::command]
pub fn autocut_set_bars(app: AppHandle, state: State<'_, AutocutState>, n: usize, bars: Vec<Bar>) {
    let Some(shared) = running_shared(&state) else {
        return;
    };
    let bars: Vec<Bar> = bars
        .into_iter()
        .filter(|b| {
            !b.image.trim().is_empty() && (!b.old.trim().is_empty() || !b.manual.is_empty())
        })
        .collect();
    if bars.is_empty() {
        shared.bars.lock().unwrap().remove(&n);
    } else {
        shared.bars.lock().unwrap().insert(n, bars);
    }
    shared.notify_wake();
    shared.publish(&app);
}

#[tauri::command]
pub fn autocut_set_manual_masks(
    app: AppHandle,
    state: State<'_, AutocutState>,
    n: usize,
    masks: Vec<ManualMask>,
) {
    let Some(shared) = running_shared(&state) else {
        return;
    };
    let masks: Vec<ManualMask> = masks.into_iter().filter(|m| !m.ranges.is_empty()).collect();
    if masks.is_empty() {
        shared.manual_masks.lock().unwrap().remove(&n);
    } else {
        shared.manual_masks.lock().unwrap().insert(n, masks);
    }
    shared.notify_wake();
    shared.publish(&app);
}

#[tauri::command]
pub fn autocut_set_live(app: AppHandle, state: State<'_, AutocutState>, options: LiveOptions) {
    let Some(shared) = running_shared(&state) else {
        return;
    };
    if let Some(cfg) = shared.config.lock().unwrap().as_mut() {
        options.apply(cfg);
    }
    *shared.live.lock().unwrap() = Some(options);
    shared.notify_wake();
    shared.publish(&app);
}

#[tauri::command]
pub fn autocut_set_options(
    app: AppHandle,
    state: State<'_, AutocutState>,
    auto_render: Option<bool>,
    make_all: Option<bool>,
) {
    let Some(shared) = running_shared(&state) else {
        return;
    };
    if let Some(v) = auto_render {
        shared.auto_render.store(v, Ordering::SeqCst);
        shared.notify_wake();
    }
    if let Some(v) = make_all {
        shared.make_all.store(v, Ordering::SeqCst);
        if v {
            // 重新勾選＝要合成：解除「停止合成全集」
            shared.all_held.store(false, Ordering::SeqCst);
            if let Some(tx) = shared.jobs.lock().unwrap().as_ref() {
                let _ = tx.send(Job::CheckAll);
            }
        } else if shared.all_progress.lock().unwrap().is_some() {
            // 合成中取消勾選＝不要了：跟「停止合成全集」一樣砍掉
            shared.all_cancel.store(true, Ordering::SeqCst);
            shared.kill_full_episode();
        }
    }
    shared.publish(&app);
}

#[tauri::command]
pub fn autocut_stop_all(app: AppHandle, state: State<'_, AutocutState>) {
    let Some(shared) = state.shared.lock().unwrap().clone() else {
        return;
    };
    shared.all_held.store(true, Ordering::SeqCst);
    if shared.all_progress.lock().unwrap().is_some() {
        shared.all_cancel.store(true, Ordering::SeqCst);
        shared.kill_full_episode();
    }
    shared.publish(&app);
}

#[tauri::command]
pub fn autocut_resume_all(app: AppHandle, state: State<'_, AutocutState>) {
    let Some(shared) = state.shared.lock().unwrap().clone() else {
        return;
    };
    shared.all_held.store(false, Ordering::SeqCst);
    if let Some(tx) = shared.jobs.lock().unwrap().as_ref() {
        let _ = tx.send(Job::CheckAll);
    }
    shared.publish(&app);
}

#[tauri::command]
pub fn autocut_report(state: State<'_, AutocutState>) -> String {
    state
        .last
        .lock()
        .unwrap()
        .as_ref()
        .map(|s| s.report.lock().unwrap().clone())
        .unwrap_or_default()
}

/// 免停監看重新掃描單一側錄／母帶（清掉失敗紀錄、略過狀態、本地快取與掃描快取，不影響正在出片的段落）
#[tauri::command]
pub fn autocut_retry_file(
    app: AppHandle,
    state: State<'_, AutocutState>,
    name: String,
) -> Result<(), String> {
    let shared = running_shared(&state).ok_or("監看已停止，請先按「開始監看」")?;
    let name = name.trim().to_string();
    if name.is_empty() {
        return Err("檔名不能空白".into());
    }
    shared.skipped_files.lock().unwrap().remove(&name);
    shared.retry_files.lock().unwrap().insert(name.clone());
    {
        let mut msg = shared.message.lock().unwrap();
        if msg.contains(&name) {
            msg.clear();
        }
    }
    shared.notify_wake();
    shared.publish(&app);
    Ok(())
}

/// 略過單一損毀／無法讀取的側錄或母帶，讓後續檔案能繼續掃描與出片（之後仍可按「重新掃描」恢復）
#[tauri::command]
pub fn autocut_skip_file(
    app: AppHandle,
    state: State<'_, AutocutState>,
    name: String,
) -> Result<(), String> {
    let shared = running_shared(&state).ok_or("監看已停止，請先按「開始監看」")?;
    let name = name.trim().to_string();
    if name.is_empty() {
        return Err("檔名不能空白".into());
    }
    shared.retry_files.lock().unwrap().remove(&name);
    shared.skipped_files.lock().unwrap().insert(name.clone());
    {
        let mut msg = shared.message.lock().unwrap();
        if msg.contains(&name) {
            msg.clear();
        }
    }
    shared.log(&app, format!("已略過檔案（不掃描）：{name}"));
    shared.notify_wake();
    shared.publish(&app);
    Ok(())
}

#[tauri::command]
pub fn autocut_set_titles(state: State<'_, AutocutState>, text: String) {
    if let Some(s) = state.shared.lock().unwrap().as_ref() {
        *s.titles_text.lock().unwrap() = text;
        s.notify_wake();
    }
}

/// 當天手動設定另存的檔案：成品資料夾\.autocut\{kind}-{YYYYMMDD}.json（kind 只接受英數字）
pub(super) fn day_file(dir: &str, date: &str, kind: &str) -> Result<PathBuf, String> {
    let ok = |s: &str, n: usize| {
        !s.is_empty() && s.len() <= n && s.chars().all(|c| c.is_ascii_alphanumeric())
    };
    if dir.trim().is_empty() || !ok(date, 8) || date.len() != 8 || !ok(kind, 20) {
        return Err(format!("設定檔名稱不對：{kind}-{date}"));
    }
    Ok(Path::new(dir)
        .join(".autocut")
        .join(format!("{kind}-{date}.json")))
}

#[tauri::command]
pub fn autocut_day_save(
    dir: String,
    date: String,
    kind: String,
    json: String,
) -> Result<(), String> {
    let path = day_file(&dir, &date, &kind)?;
    let fail = |e: std::io::Error| format!("{}：{e}", path.display());
    std::fs::create_dir_all(path.parent().unwrap()).map_err(fail)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json).map_err(fail)?;
    std::fs::rename(&tmp, &path).map_err(fail)
}

#[tauri::command]
pub fn autocut_day_load(dir: String, date: String, kind: String) -> Result<Option<String>, String> {
    let path = day_file(&dir, &date, &kind)?;
    match std::fs::read_to_string(&path) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}：{e}", path.display())),
    }
}

#[tauri::command]
pub fn autocut_reveal(path: String) -> Result<(), String> {
    let p = Path::new(&path);
    #[cfg(windows)]
    let r = if p.is_file() {
        command(Path::new("explorer"))
            .arg(format!("/select,{}", p.display()))
            .spawn()
    } else {
        command(Path::new("explorer")).arg(p).spawn()
    };
    #[cfg(target_os = "macos")]
    let r = if p.is_file() {
        command(Path::new("open")).arg("-R").arg(p).spawn()
    } else {
        command(Path::new("open")).arg(p).spawn()
    };
    #[cfg(not(any(windows, target_os = "macos")))]
    let r = command(Path::new("xdg-open"))
        .arg(if p.is_file() {
            p.parent().unwrap_or(p)
        } else {
            p
        })
        .spawn();
    r.map(|_| ()).map_err(|e| format!("無法開啟：{e}"))
}
