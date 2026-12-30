//! 監看主迴圈：輪詢資料夾、等檔案寫入穩定、載入靜圖與文稿。

use super::gemini;
use super::local_ai::{LocalAi, StillAiCache};
use super::mxf_cache::{is_master, master_files, MxfCache};
use super::scan::{load_seams, Scanned};
use super::stills_share::{still_dirs, still_files};
use super::{
    file_mtime_millis, read_titles_file, AutocutConfig, Bar, FileStatus, ManualMask, Render,
    Shared, TitlesSource, MASTER_STABLE, POLL, STABLE,
};
use keyword_title_core::autocut::overrides::{self, MaskOverridesFile};
use keyword_title_core::autocut::seam::Seam;
use keyword_title_core::autocut::stills::StillSet;
use keyword_title_core::autocut::titles::{parse_titles, Titles};
use keyword_title_core::autocut::{frame, image, Layout};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;
use tauri::AppHandle;

pub(super) struct Watcher {
    pub(super) app: AppHandle,
    pub(super) shared: Arc<Shared>,
    pub(super) cfg: AutocutConfig,
    pub(super) ffmpeg: PathBuf,
    pub(super) work: PathBuf,
    pub(super) logo: image::GrayImage,
    pub(super) stills: StillSet,
    stills_key: String,
    pub(super) signature: String,
    pub(super) titles: Titles,
    pub(super) scanned: Vec<Scanned>,
    sizes: HashMap<String, (u64, Instant)>,
    pub(super) refined: HashMap<usize, Option<usize>>,
    failed: HashMap<String, (u64, String)>,
    last_skipped: HashSet<String>,
    pub(super) dirty: bool,
    last_titles: String,
    pub(super) last_bars: HashMap<usize, Vec<Bar>>,
    pub(super) last_manual: HashMap<usize, Vec<ManualMask>>,
    /// 外部手動遮罩圖片的版型快取：`路徑 → (mtime_secs, len, Layout)`，避免每次重規劃都重解網路圖片
    pub(super) manual_still_layouts: HashMap<String, (u64, u64, Layout)>,
    pub(super) last_overrides_stamp: Option<(u128, u64)>,
    pub(super) last_overrides: MaskOverridesFile,
    last_auto_render: bool,
    pub(super) lookback: usize,
    pub(super) lookback_avail: usize,
    pub(super) lookback_listed: usize,
    last_since: Option<String>,
    pub(super) bar_edges: HashMap<(usize, usize, bool), usize>,
    pub(super) ai: Option<gemini::Gemini>,
    pub(super) local_ai: Option<LocalAi>,
    pub(super) studio_anchors: HashMap<usize, [f32; 512]>,
    pub(super) still_ai_cache: StillAiCache,
    pub(super) ai_cache: HashMap<String, (bool, String)>,
    pub(super) ai_hold_since: HashMap<usize, Instant>,
    pub(super) ai_hold_released: HashSet<usize>,
    pub(super) ai_retry_at: Option<Instant>,
    pub(super) rerendered: HashSet<(usize, String)>,
    pub(super) seams: HashMap<String, Seam>,
    pub(super) last_trims: Vec<usize>,
    mxf_cache: MxfCache,
}

impl Watcher {
    pub(super) fn new(
        app: AppHandle,
        shared: Arc<Shared>,
        cfg: AutocutConfig,
        ffmpeg: PathBuf,
    ) -> Result<Watcher, String> {
        let logo = image::load_from_memory(include_bytes!("../../assets/bumper_logo.png"))
            .map_err(|e| format!("讀不到 Logo 樣板：{e}"))?;
        let work = Path::new(&cfg.output_dir).join(".autocut");
        let key = match (&cfg.ai_key, &cfg.ai_key_file) {
            (Some(k), _) if !k.trim().is_empty() => Some(k.trim().to_string()),
            (_, Some(f)) => Some(
                std::fs::read_to_string(f)
                    .map_err(|e| format!("讀不到 AI 金鑰檔：{e}"))?
                    .trim()
                    .to_string(),
            )
            .filter(|k| !k.is_empty()),
            _ => None,
        };
        let model = cfg
            .ai_model
            .clone()
            .filter(|m| !m.trim().is_empty())
            .unwrap_or_else(|| "gemini-3.5-flash-lite".into());
        let ai_cache = gemini::load_cache(&work.join("ai.tsv"));
        let local_ai = crate::video::ai_tools_dir(&app).and_then(|d| LocalAi::try_load(&d));
        let seams = load_seams(&work.join("seams.tsv"));
        let mxf_cache = MxfCache::new(&work, &cfg.date_tag, shared.clone());
        Ok(Watcher {
            seams,
            last_trims: Vec::new(),
            mxf_cache,
            ai: key.map(|k| gemini::Gemini::new(k, model, shared.stop.clone())),
            local_ai,
            studio_anchors: HashMap::new(),
            still_ai_cache: StillAiCache::default(),
            ai_cache,
            ai_hold_since: HashMap::new(),
            ai_hold_released: HashSet::new(),
            ai_retry_at: None,
            app,
            shared,
            cfg,
            ffmpeg,
            work,
            logo: frame::logo_template(&logo),
            stills: StillSet::default(),
            stills_key: String::new(),
            signature: String::new(),
            titles: Titles::new(),
            scanned: Vec::new(),
            sizes: HashMap::new(),
            refined: HashMap::new(),
            failed: HashMap::new(),
            last_skipped: HashSet::new(),
            dirty: true,
            last_titles: String::new(),
            last_bars: HashMap::new(),
            last_manual: HashMap::new(),
            manual_still_layouts: HashMap::new(),
            last_overrides_stamp: None,
            last_overrides: MaskOverridesFile::default(),
            last_auto_render: true,
            lookback: 0,
            lookback_avail: 0,
            lookback_listed: 0,
            last_since: None,
            bar_edges: HashMap::new(),
            rerendered: HashSet::new(),
        })
    }

    pub(super) fn log(&self, line: impl Into<String>) {
        self.shared.log(&self.app, line);
    }

    pub(super) fn run(&mut self, lock: &super::lock::LockGuard) -> Result<(), String> {
        self.log(format!("開始監看 {}", self.cfg.watch_dir));
        match &self.ai {
            Some(g) => self.log(format!(
                "AI 補判：開啟（{}，已判斷過 {} 處）",
                g.model,
                self.ai_cache.len()
            )),
            None => self.log("AI 補判：關閉（沒有設定金鑰）"),
        }
        match &self.local_ai {
            Some(l) => self.log(format!("本機 AI：已載入（{}）", l.backend_label())),
            None => self.log("本機 AI：未安裝模型，略過"),
        }
        while !self.shared.stopped() {
            let rendering = self
                .shared
                .renders
                .lock()
                .unwrap()
                .values()
                .any(|r| matches!(r, Render::Queued | Render::Rendering(_)));
            lock.heartbeat(rendering);
            match self.poll().or_else(|e| {
                if self.shared.stopped() {
                    Ok(false)
                } else {
                    Err(e)
                }
            }) {
                // 整批模式：資料夾裡的檔都處理過且不再需要重規劃才結束
                Ok(all_done) if self.cfg.batch && all_done && !self.dirty => break,
                Ok(_) => {}
                Err(e) => {
                    *self.shared.message.lock().unwrap() = e.clone();
                    self.log(format!("★ {e}"));
                    self.shared.publish(&self.app);
                    if self.cfg.batch {
                        break;
                    }
                }
            }
            let t = Instant::now();
            while t.elapsed() < POLL && !self.shared.stopped() && !self.shared.take_wake() {
                if overrides_stamp(&self.overrides_path()) != self.last_overrides_stamp {
                    break;
                }
                std::thread::sleep(super::WAKE_POLL_STEP);
            }
        }
        for p in self.shared.plan.lock().unwrap().iter_mut() {
            if p.state == "recording" || p.state == "seeking" {
                p.state = "incomplete";
            }
        }
        self.write_report();
        self.log("已停止監看");
        Ok(())
    }

    fn poll(&mut self) -> Result<bool, String> {
        self.load_stills()?;
        self.load_titles()?;
        let bars = self.shared.bars.lock().unwrap().clone();
        if bars != self.last_bars {
            self.last_bars = bars;
            self.dirty = true;
        }
        if let Some(live) = self.shared.live.lock().unwrap().take() {
            let (old_key, old_model) = (self.cfg.ai_key.clone(), self.cfg.ai_model.clone());
            live.apply(&mut self.cfg);
            if self.cfg.ai_key != old_key || self.cfg.ai_model != old_model {
                let key = self
                    .cfg
                    .ai_key
                    .clone()
                    .map(|k| k.trim().to_string())
                    .filter(|k| !k.is_empty());
                let model = self
                    .cfg
                    .ai_model
                    .clone()
                    .filter(|m| !m.trim().is_empty())
                    .unwrap_or_else(|| "gemini-3.5-flash-lite".into());
                self.ai = key.map(|k| gemini::Gemini::new(k, model, self.shared.stop.clone()));
                self.ai_hold_since.clear();
                self.ai_hold_released.clear();
                self.ai_retry_at = None;
                self.log(if self.ai.is_some() {
                    "AI 金鑰／模型換了，之後用新的"
                } else {
                    "AI 金鑰清掉了，之後不問 AI"
                });
            }
            self.dirty = true;
        }
        if self.cfg.since != self.last_since {
            self.last_since = self.cfg.since.clone();
            self.lookback = 0;
        }
        let auto = self.shared.auto_render.load(Ordering::SeqCst);
        if auto != self.last_auto_render {
            self.last_auto_render = auto;
            self.dirty = true;
        }
        let manual = self.shared.manual_masks.lock().unwrap().clone();
        if manual != self.last_manual {
            self.last_manual = manual;
            self.dirty = true;
        }
        self.load_overrides();
        if self.shared.has_pending_renders() {
            self.dirty = true;
        }
        if !self.dirty && self.ai_retry_at.is_some_and(|t| Instant::now() >= t) {
            self.ai_retry_at = None;
            self.dirty = true;
        }
        // 出片途中判斷改了（例如手動遮罩先打時間、出片已經開始才選靜圖）：重新規劃讓它自動重出
        if self.shared.auto_render.load(Ordering::SeqCst) && !self.dirty {
            let renders = self.shared.renders.lock().unwrap();
            let plan = self.shared.plan.lock().unwrap();
            let stale = plan.iter().any(|p| {
                !self.ai_hold_since.contains_key(&p.n)
                    && p.job.as_ref().is_some_and(|j| {
                        matches!(renders.get(&p.n), Some(Render::Done { fingerprint, .. }) if fingerprint != &j.fingerprint)
                            && !self.rerendered.contains(&(p.n, j.fingerprint.clone()))
                    })
            });
            if stale {
                self.dirty = true;
            }
        }
        let retry_files = self.shared.take_retry_files();
        for name in &retry_files {
            self.failed.remove(name);
            self.mxf_cache.evict(name);
            let _ = std::fs::remove_file(self.work.join(format!("{name}.cache")));
            let _ = std::fs::remove_file(self.work.join(format!("{name}.ocr.tsv")));
            if let Some(pos) = self.scanned.iter().position(|s| &s.name == name) {
                self.truncate_scanned_from(pos);
            }
            self.log(format!("手動重新掃描：{name}"));
            self.dirty = true;
        }
        let skipped = self.shared.skipped_files_snapshot();
        if skipped != self.last_skipped {
            let newly_skipped: Vec<String> =
                skipped.difference(&self.last_skipped).cloned().collect();
            for name in &newly_skipped {
                self.failed.remove(name);
                if let Some(pos) = self.scanned.iter().position(|s| &s.name == name) {
                    self.truncate_scanned_from(pos);
                }
            }
            self.last_skipped = skipped.clone();
            self.dirty = true;
        }
        let files = self.list_files()?;
        let ready_masters: Vec<(String, PathBuf, u64)> = files
            .iter()
            .enumerate()
            .filter(|(k, (name, path, size))| {
                !skipped.contains(name)
                    && is_master(path)
                    && (self.cfg.batch
                        || !wait_stable(k + 1 == files.len(), path)
                        || self.stable(name, path, *size))
            })
            .map(|(_, f)| f.clone())
            .collect();
        self.mxf_cache.prefetch(&ready_masters);
        let mut statuses: Vec<FileStatus> = Vec::new();
        let mut ready = true;
        let mut scan_idx = 0usize;
        for (k, (name, path, size)) in files.iter().enumerate() {
            if self.shared.stopped() {
                return Ok(false);
            }
            if skipped.contains(name) {
                statuses.push(FileStatus {
                    name: name.clone(),
                    state: "skipped",
                    frames: 0,
                    error: None,
                });
                continue;
            }
            // 側錄照時間順序錄，母帶不照順序匯出（12/11 的 -1 比 -2/-3 晚寫完），每個都要等大小穩定
            let finished = self.cfg.batch
                || !wait_stable(k + 1 == files.len(), path)
                || self.stable(name, path, *size);
            if !ready || !finished {
                ready = false;
                statuses.push(FileStatus {
                    name: name.clone(),
                    state: if finished { "waiting" } else { "recording" },
                    frames: 0,
                    error: None,
                });
                continue;
            }
            if let Some((failed_size, err)) = self.failed.get(name) {
                if failed_size == size {
                    ready = false;
                    statuses.push(FileStatus {
                        name: name.clone(),
                        state: "error",
                        frames: 0,
                        error: Some(err.clone()),
                    });
                    continue;
                }
            }
            let have = self
                .scanned
                .get(scan_idx)
                .is_some_and(|s| &s.name == name && s.size == *size);
            if !have {
                // 前面的檔被換成新版（例如 -01.MXF → -01N.MXF）：清掉該位置之後的 Logo 對齊與 AI 格號快取，避免套到舊檔格號
                if scan_idx < self.scanned.len() {
                    self.truncate_scanned_from(scan_idx);
                }
                *self.shared.files.lock().unwrap() = statuses
                    .iter()
                    .cloned()
                    .chain(std::iter::once(FileStatus {
                        name: name.clone(),
                        state: "scanning",
                        frames: 0,
                        error: None,
                    }))
                    .chain(files[k + 1..].iter().map(|(n, _, _)| FileStatus {
                        name: n.clone(),
                        state: if skipped.contains(n) {
                            "skipped"
                        } else {
                            "waiting"
                        },
                        frames: 0,
                        error: None,
                    }))
                    .collect();
                self.shared.publish(&self.app);
                let local_path = self.mxf_cache.get_or_fetch(&self.app, name, path, *size);
                let from_cache = match self.scan(name, &local_path, *size) {
                    Ok((s, from_cache)) => {
                        self.failed.remove(name);
                        self.scanned.push(s);
                        from_cache
                    }
                    // 最後一個檔（或任一母帶）其實還在錄／還在匯出：重等大小穩定再掃
                    Err(e)
                        if wait_stable(k + 1 == files.len(), path)
                            && !self.cfg.batch
                            && !self.shared.stopped()
                            && still_recording_error(&e) =>
                    {
                        self.sizes.remove(name);
                        self.mxf_cache.evict(name);
                        statuses.push(FileStatus {
                            name: name.clone(),
                            state: "recording",
                            frames: 0,
                            error: None,
                        });
                        *self.shared.files.lock().unwrap() = statuses;
                        self.shared.publish(&self.app);
                        return Ok(false);
                    }
                    Err(e) => {
                        self.mxf_cache.evict(name);
                        if !self.shared.stopped() {
                            self.failed.insert(name.clone(), (*size, e.clone()));
                        }
                        *self.shared.files.lock().unwrap() = statuses
                            .iter()
                            .cloned()
                            .chain(std::iter::once(FileStatus {
                                name: name.clone(),
                                state: "error",
                                frames: 0,
                                error: Some(e.clone()),
                            }))
                            .chain(files[k + 1..].iter().map(|(n, _, _)| FileStatus {
                                name: n.clone(),
                                state: if skipped.contains(n) {
                                    "skipped"
                                } else {
                                    "waiting"
                                },
                                frames: 0,
                                error: None,
                            }))
                            .collect();
                        return Err(format!("{name}：{e}"));
                    }
                };
                self.dirty = true;
                statuses.push(FileStatus {
                    name: name.clone(),
                    state: "done",
                    frames: self.scanned[scan_idx].frames.len(),
                    error: None,
                });
                scan_idx += 1;
                *self.shared.files.lock().unwrap() = statuses.clone();
                // 沿用掃描快取時先讀完所有快取檔，最後在迴圈外一次 replan（避免 rerender_cfg 重複規劃 N 次）
                if !from_cache {
                    self.replan();
                }
                continue;
            }
            statuses.push(FileStatus {
                name: name.clone(),
                state: "done",
                frames: self.scanned[scan_idx].frames.len(),
                error: None,
            });
            scan_idx += 1;
            *self.shared.files.lock().unwrap() = statuses.clone();
        }
        if self.scanned.len() > scan_idx {
            self.truncate_scanned_from(scan_idx);
            self.dirty = true;
        }
        let all_done = statuses
            .iter()
            .all(|s| matches!(s.state, "done" | "error" | "skipped"));
        *self.shared.files.lock().unwrap() = statuses;
        if self.dirty {
            self.replan();
        }
        self.shared.publish(&self.app);
        Ok(all_done)
    }

    fn stable(&mut self, name: &str, path: &Path, size: u64) -> bool {
        let wait = if is_master(path) {
            MASTER_STABLE
        } else {
            STABLE
        };
        let e = self
            .sizes
            .entry(name.to_string())
            .or_insert((size, Instant::now()));
        if e.0 != size {
            *e = (size, Instant::now());
        }
        size > 0 && e.1.elapsed() >= wait
    }

    fn list_files(&mut self) -> Result<Vec<(String, PathBuf, u64)>, String> {
        let masters = master_files(Path::new(&self.cfg.watch_dir), self.cfg.date_tag.trim());
        if !masters.is_empty() {
            self.lookback_avail = 0;
            self.lookback_listed = 0;
            return Ok(masters);
        }
        let rd =
            std::fs::read_dir(&self.cfg.watch_dir).map_err(|e| format!("讀不到側錄資料夾：{e}"))?;
        let mut all: Vec<(String, PathBuf, u64)> = rd
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                let ok = Path::new(&name).extension().is_some_and(|x| {
                    x.eq_ignore_ascii_case("mp4") || x.eq_ignore_ascii_case("mxf")
                });
                ok.then(|| (name, e.path(), e.metadata().map_or(0, |m| m.len())))
            })
            .collect();
        if all
            .iter()
            .any(|f| keyword_title_core::autocut::cache::name_timestamp(&f.0).is_some())
        {
            all.retain(|f| keyword_title_core::autocut::cache::name_timestamp(&f.0).is_some());
            all.sort_by_key(|f| {
                (
                    keyword_title_core::autocut::cache::name_timestamp(&f.0),
                    f.0.clone(),
                )
            });
            let start = |f: &(String, PathBuf, u64)| {
                keyword_title_core::autocut::cache::name_timestamp(&f.0).and_then(|t| clock_of(&t))
            };
            let from = match since_clock(self.cfg.since.as_deref()) {
                Some((sec, true)) => all
                    .iter()
                    .rposition(|f| start(f).is_some_and(|t| t <= sec))
                    .unwrap_or(0),
                Some((sec, false)) => all
                    .iter()
                    .position(|f| start(f).is_some_and(|t| t >= sec))
                    .unwrap_or(all.len()),
                None => 0,
            };
            self.lookback_avail = from;
            self.lookback_listed = self.lookback.min(from);
            all.drain(..from.saturating_sub(self.lookback));
        } else {
            all.retain(|f| !is_output_name(&f.0));
            all.sort_by(|a, b| a.0.cmp(&b.0));
        }
        Ok(all)
    }

    fn load_stills(&mut self) -> Result<(), String> {
        let dir = if self.cfg.stills_dir.trim().is_empty() {
            self.cfg.watch_dir.clone()
        } else {
            self.cfg.stills_dir.clone()
        };
        let mut files: Vec<(String, PathBuf, String)> = Vec::new();
        for (sub, p) in still_dirs(Path::new(&dir)).map_err(|e| format!("讀不到靜圖資料夾：{e}"))?
        {
            for p in still_files(&p) {
                let Ok(m) = std::fs::metadata(&p) else {
                    continue;
                };
                let mtime = file_mtime_millis(&p);
                let file = p
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string();
                let name = if sub.is_empty() {
                    file
                } else {
                    format!("{sub}/{file}")
                };
                files.push((name, p, format!("{}:{mtime}", m.len())));
            }
        }
        files.sort_by(|a, b| a.1.cmp(&b.1));
        let key: String = files.iter().map(|f| format!("{}|{}\n", f.0, f.2)).collect();
        if key == self.stills_key {
            return Ok(());
        }
        let first = self.stills_key.is_empty() && self.signature.is_empty();
        let set = self.shared.stage(&self.app, "讀取靜圖", || {
            let images: Vec<(String, String, image::RgbImage)> = files
                .iter()
                .filter_map(|(name, p, _)| match image::open(p) {
                    Ok(img) => Some((name.clone(), p.display().to_string(), img.to_rgb8())),
                    Err(e) => {
                        self.log(format!("★ 讀不到靜圖 {name}：{e}"));
                        None
                    }
                })
                .collect();
            StillSet::build(images)
        });
        self.stills_key = key;
        let sig = set.signature();
        let bound = set.stills.iter().filter(|s| s.segment.is_some()).count();
        self.log(format!(
            "靜圖 {} 張（指定段落 {bound} 張）、來源字樣板 {} 個",
            set.stills.len(),
            set.templates.len()
        ));
        let prefixed_in_root: Vec<String> = set
            .stills
            .iter()
            .filter(|s| !s.derived() && s.segment.is_none())
            .filter_map(|s| {
                keyword_title_core::autocut::stills::segment_hint_of_name(&s.name)
                    .map(|h| format!("{}（{}）", s.name, h.summary()))
            })
            .collect();
        if !prefixed_in_root.is_empty() {
            let preview = prefixed_in_root
                .iter()
                .take(3)
                .cloned()
                .collect::<Vec<_>>()
                .join("、");
            let more = if prefixed_in_root.len() > 3 {
                format!(" 等 {} 張", prefixed_in_root.len())
            } else {
                format!(" 共 {} 張", prefixed_in_root.len())
            };
            self.log(format!(
                "★ 靜圖歸段提醒：發現帶 22／23 前綴的圖片放在「每段都比」（{preview}{more}），建議移入對應「第N段」子資料夾避免跨段誤遮"
            ));
        }
        self.stills = set;
        self.still_ai_cache.clear();
        self.dirty = true;
        self.ai_hold_released.clear();
        if sig != self.signature {
            if !first {
                self.log("靜圖改過，重新掃描已掃過的檔（OCR 沿用）");
            }
            self.signature = sig;
            self.scanned.clear();
            self.refined.clear();
            self.studio_anchors.clear();
            self.dirty = true;
        }
        Ok(())
    }

    /// 從 `pos` 起截斷已掃描清單，順便清掉該位置之後的 Logo 對齊、BAR 邊界與 AI 格號快取
    fn truncate_scanned_from(&mut self, pos: usize) {
        if pos >= self.scanned.len() {
            return;
        }
        let off: usize = self.scanned[..pos].iter().map(|s| s.frames.len()).sum();
        self.refined.clear();
        self.bar_edges.clear();
        self.studio_anchors.retain(|&f, _| f < off);
        self.drop_ai_cache_from(off);
        self.scanned.truncate(pos);
    }

    /// 檔序前面有檔被換成新版（如 -01.MXF → -01N.MXF）時，丟掉格號 ≥ `from_frame` 的 AI 快取並重寫 ai.tsv
    pub(super) fn drop_ai_cache_from(&mut self, from_frame: usize) {
        if !filter_ai_cache_from(&mut self.ai_cache, from_frame) {
            return;
        }
        let path = self.work.join("ai.tsv");
        let _ = std::fs::remove_file(&path);
        for (k, (same, note)) in &self.ai_cache {
            gemini::append_cache(&path, k, *same, note);
        }
    }

    fn load_titles(&mut self) -> Result<(), String> {
        let text = match &self.cfg.titles {
            TitlesSource::Text(_) => self.shared.titles_text.lock().unwrap().clone(),
            TitlesSource::File(p) => read_titles_file(Path::new(p))?,
            TitlesSource::Sync(date) => {
                let settings = crate::get_settings(self.app.clone());
                let p = keyword_title_core::sync::file_path(&settings, date)
                    .ok_or("共用資料夾設定不完整，讀不到文稿")?;
                read_titles_file(&p)?
            }
        };
        if text != self.last_titles {
            self.titles = parse_titles(&text);
            self.last_titles = text;
            self.dirty = true;
            self.ai_hold_released.clear();
            if self.titles.is_empty() {
                self.log("★ 文稿裡找不到任何一段標題");
            }
        }
        Ok(())
    }
}

/// 保留格號 `< from_frame` 的 AI 快取項目（支援舊版 `<start>|...` 與 `local_v1`/`local_v2|<sig8>|<start>|...`）
pub(super) fn filter_ai_cache_from(
    cache: &mut HashMap<String, (bool, String)>,
    from_frame: usize,
) -> bool {
    let before = cache.len();
    cache.retain(|k, _| {
        let p: Vec<&str> = k.split('|').collect();
        let start_str = if matches!(p.first(), Some(&"local_v1" | &"local_v2")) {
            p.get(2)
        } else {
            p.first()
        };
        start_str
            .and_then(|s| s.parse::<usize>().ok())
            .is_none_or(|start| start < from_frame)
    });
    cache.len() != before
}

/// 「從幾點開始看」→ (當天第幾秒, 有沒有填到秒)。「21:50」「2150」＝到分；「21:55:40」「215540」＝到秒；看不懂＝None
pub(super) fn since_clock(since: Option<&str>) -> Option<(u32, bool)> {
    let d: String = since?.trim().replace([':', '：'], "");
    if !d.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let n = |r: std::ops::Range<usize>| d.get(r).and_then(|x| x.parse::<u32>().ok());
    match d.len() {
        4 => Some(((n(0..2)?).min(23) * 3600 + n(2..4)?.min(59) * 60, false)),
        6 => Some((
            (n(0..2)?).min(23) * 3600 + n(2..4)?.min(59) * 60 + n(4..6)?.min(59),
            true,
        )),
        _ => None,
    }
}

/// 側錄檔名時間（`name_timestamp` 的 20261109215113）→ 當天第幾秒
pub(super) fn clock_of(t: &str) -> Option<u32> {
    let n = |r: std::ops::Range<usize>| t.get(r).and_then(|x| x.parse::<u32>().ok());
    Some(n(8..10)? * 3600 + n(10..12)? * 60 + n(12..14)?)
}

/// 這個檔要不要等大小穩定才掃：側錄只有最後一個（前面的一定錄完了）；母帶每個都要（不照順序匯出）
pub(super) fn wait_stable(last: bool, path: &Path) -> bool {
    last || is_master(path)
}

/// 還在錄影或母帶仍在匯出（被鎖住／檔頭尾未寫完）的 ffmpeg 錯誤：改回「錄製中」重等穩定
pub(super) fn still_recording_error(err: &str) -> bool {
    [
        "moov atom not found",
        "Permission denied",
        "Invalid data found when processing input",
        "End of file",
        "Resource temporarily unavailable",
        "could not find codec parameters",
    ]
    .iter()
    .any(|pat| err.contains(pat))
}

pub(super) fn overrides_stamp(path: &Path) -> Option<(u128, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    Some((file_mtime_millis(path), meta.len()))
}

impl Watcher {
    pub(super) fn overrides_path(&self) -> PathBuf {
        self.work.join(overrides::OVERRIDES_FILE)
    }

    pub(super) fn load_overrides(&mut self) {
        let p = self.overrides_path();
        let stamp = overrides_stamp(&p);
        if stamp == self.last_overrides_stamp {
            return;
        }
        self.last_overrides_stamp = stamp;
        let Some(_) = stamp else {
            if !self.last_overrides.is_empty() {
                self.last_overrides = MaskOverridesFile::default();
                self.log("AI 遮罩覆寫檔已移除，恢復自動規劃結果");
                self.dirty = true;
            }
            return;
        };
        match std::fs::read_to_string(&p)
            .map_err(|e| format!("讀不到 mask_overrides.json：{e}"))
            .and_then(|s| overrides::parse_overrides(&s))
        {
            Ok(parsed) => {
                if parsed != self.last_overrides {
                    self.log(format!(
                        "偵測到 AI 遮罩覆寫檔更新（{} 段），準備重新規劃",
                        parsed.segments.len()
                    ));
                    self.last_overrides = parsed;
                    self.dirty = true;
                }
            }
            Err(e) => {
                self.log(format!("★ {e}（維持前一次有效覆寫）"));
            }
        }
    }
}

pub(super) fn is_output_name(name: &str) -> bool {
    name == "全集.mp4"
        || name
            .strip_prefix('第')
            .and_then(|s| s.strip_suffix("段.mp4"))
            .is_some_and(|n| n.parse::<usize>().is_ok())
}
