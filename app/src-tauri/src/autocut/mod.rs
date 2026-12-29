//! 自動切段：監看側錄資料夾，每錄完一個檔就掃描；偵測到完整一段就遮蓋出片，
//! 6 段到齊合成全集。判斷規則全在 core（`keyword_title_core::autocut`），這裡負責
//! 執行 ffmpeg／OCR、逐檔快取、段落狀態與出片佇列。

mod ai;
mod audit_sheets;
mod chain_all;
mod cli_tools;
mod commands;
mod gemini;
mod job;
mod local_ai;
mod lock;
mod mxf_cache;
mod render;
mod replan;
mod scan;
mod smart;
mod stills_share;
mod watcher;

#[cfg(test)]
mod tests;

pub(crate) use audit_sheets::{parse_audit_sheets_args, run_audit_sheets};
pub(crate) use cli_tools::{
    parse_promo_args, parse_write_chapters_args, run_promo, run_write_chapters,
};
pub use commands::*;
pub(crate) use lock::WATCHER_ACTIVE_PREFIX;
pub(crate) use smart::{default_audio_codec, fast_copy_plan, smart_render_video, SmartCancel};
pub use stills_share::*;

use keyword_title_core::autocut::plan::MaskSeg;
use keyword_title_core::autocut::{secs, Layout};
use keyword_title_core::video::Encoder;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter};

/// 輪詢間隔（側錄可能在網路磁碟，檔案監聽事件不可靠；畫面改設定會透過 `wake` 提前喚醒）
const POLL: Duration = Duration::from_secs(15);
/// 輪詢休眠切片（毫秒）：改手動遮罩／BAR／按重出時最慢這麼久內就會醒來重規劃
const WAKE_POLL_STEP: Duration = Duration::from_millis(200);
/// 當晚最後一個側錄檔：大小連續這麼久不變才算錄完
const STABLE: Duration = Duration::from_secs(60);
/// 播出母帶（.mxf）：EDIUS 匯出完即停止寫入，大小連續 20 秒不變即可開始處理（省去每檔多等 40 秒）
const MASTER_STABLE: Duration = Duration::from_secs(20);
/// 某段 AI 補判遇到暫時性 503／限流時，單獨暫緩此段出片的最長等待時間（不影響其他段落）
const AI_HOLD_MAX: Duration = Duration::from_secs(3 * 60);
/// 暫緩出片期間，每隔多久重試一次還沒拿到答案的 AI 點位
const AI_HOLD_RETRY_GAP: Duration = Duration::from_secs(20);
/// 本地 MXF 快取至少保留這麼多磁碟空間，不足就自動退回直讀網路磁碟，不塞爆硬碟
const MIN_CACHE_FREE_BYTES: u64 = 20 * 1024 * 1024 * 1024;
/// 本地 MXF 快取循序複製的緩衝區大小（4 MB：吃滿 1 Gbps 網卡同時保持停止鍵反應靈敏）
const CACHE_COPY_BUF: usize = 4 * 1024 * 1024;
/// 自動啟用雙路平行出片的最少邏輯執行緒數：避免舊工作站（如單路 Xeon E5-2640）CPU 互搶變慢
const MIN_THREADS_FOR_PARALLEL: usize = 16;
/// 雙 NVENC 顯卡（如 Quadro P5000）最多同時開幾路出片，剛好吃滿兩顆編碼晶片
const MAX_RENDER_WORKERS: usize = 2;
/// 同時跑幾個 OCR
const OCR_THREADS: usize = 6;
/// 母帶單聲道放到左右兩聲道時每邊的倍數（-3 dB）：兩聲道一樣大響度會多 3 dB，這樣跟原本一樣大
const MASTER_PAN: f64 = std::f64::consts::FRAC_1_SQRT_2;
/// 手動遮罩狀態裡的圖名：這幾秒勾了「跳過棚內」、AI 看是棚內或不確定，沒遮（masks.js 認這個字）
const MANUAL_SKIPPED_STUDIO: &str = "#棚內";
/// 「從幾點開始看」那一刻某段正在播時，最多往前多讀幾個側錄檔找它的開頭（一個檔 10 分鐘，最長一段約 40 分鐘）
const MAX_LOOKBACK: usize = 6;
/// 母帶最後一段：最後一個母帶寫完後等這麼久沒有新的才算播完（12/10 第 7 段拆成兩個檔；留 10 分鐘避免 -03 與 -04 間隔較長時提前結算）
const MASTER_SETTLE: Duration = Duration::from_secs(10 * 60);
/// 往下找母帶的層數：關鍵時刻\關鍵23\1210\*.MXF（監看資料夾可以指到其中任何一層）
const MASTER_DEPTH: usize = 2;

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value")]
pub enum TitlesSource {
    /// 共用資料夾當天的 `{日期}關鍵標題1-6.txt`（日期 20261022）
    Sync(String),
    File(String),
    /// 畫面上目前的文稿（之後用 `autocut_set_titles` 更新）
    Text(String),
}

fn yes() -> bool {
    true
}

fn half() -> f64 {
    0.5
}

#[derive(Clone, Serialize, Deserialize)]
pub struct AutocutConfig {
    pub watch_dir: String,
    #[serde(default)]
    pub stills_dir: String,
    pub output_dir: String,
    pub titles: TitlesSource,
    #[serde(default = "yes")]
    pub auto_render: bool,
    #[serde(default = "yes")]
    pub make_all: bool,
    #[serde(default)]
    pub since: Option<String>,
    #[serde(default)]
    pub end_cutoff: Option<String>,
    #[serde(default)]
    pub rotate_secs: Option<f64>,
    #[serde(default)]
    pub only: Option<Vec<usize>>,
    #[serde(default)]
    pub gt: Option<String>,
    /// 整批模式（`--autocut-batch`）：資料夾裡的檔都當成已錄完，全部掃完、出完片就結束
    #[serde(default)]
    pub batch: bool,
    #[serde(default)]
    pub ai_key: Option<String>,
    #[serde(default)]
    pub ai_key_file: Option<String>,
    #[serde(default)]
    pub ai_model: Option<String>,
    #[serde(default)]
    pub gain_db: f64,
    #[serde(default)]
    pub watermarks: Vec<String>,
    #[serde(default)]
    pub promo_20: String,
    #[serde(default)]
    pub promo_45: String,
    #[serde(default = "half")]
    pub transition: f64,
    #[serde(default)]
    pub encoder: Option<Encoder>,
    #[serde(default)]
    pub date_tag: String,
    #[serde(default)]
    pub chains: HashMap<usize, Chain>,
    #[serde(default)]
    pub bars: HashMap<usize, Vec<Bar>>,
    #[serde(default)]
    pub manual_masks: HashMap<usize, Vec<ManualMask>>,
}

/// 監看中可以改、馬上生效的設定（11/07：以前只在「開始監看」時讀一次，監看中改了沒反應）
#[derive(Clone, Debug, Default, Deserialize)]
pub struct LiveOptions {
    #[serde(default)]
    pub since: Option<String>,
    #[serde(default)]
    pub end_cutoff: Option<String>,
    #[serde(default)]
    pub rotate_secs: Option<f64>,
    #[serde(default)]
    pub ai_key: Option<String>,
    #[serde(default)]
    pub ai_model: Option<String>,
    #[serde(default)]
    pub gain_db: f64,
    #[serde(default)]
    pub watermarks: Vec<String>,
    #[serde(default)]
    pub promo_20: String,
    #[serde(default)]
    pub promo_45: String,
    #[serde(default = "half")]
    pub transition: f64,
    #[serde(default)]
    pub encoder: Option<Encoder>,
}

impl LiveOptions {
    fn apply(&self, cfg: &mut AutocutConfig) {
        cfg.since = self.since.clone();
        cfg.end_cutoff = self.end_cutoff.clone();
        cfg.rotate_secs = self.rotate_secs;
        cfg.ai_key = self.ai_key.clone();
        cfg.ai_model = self.ai_model.clone();
        cfg.gain_db = self.gain_db;
        cfg.watermarks = self.watermarks.clone();
        cfg.promo_20 = self.promo_20.clone();
        cfg.promo_45 = self.promo_45.clone();
        cfg.transition = self.transition;
        cfg.encoder = self.encoder;
    }
}

/// 手動遮罩：自動判斷漏掉的地方，指定時段一定遮（11/06 第 1 段 16:01–16:10 歌劇鏡頭）
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ManualMask {
    #[serde(default)]
    pub ranges: Vec<(f64, f64)>,
    #[serde(default)]
    pub still: String,
    #[serde(default)]
    pub stills: Vec<String>,
    #[serde(default)]
    pub skip_studio: bool,
}

impl ManualMask {
    fn paths(&self) -> Vec<String> {
        let mut v: Vec<String> = self
            .stills
            .iter()
            .chain(std::iter::once(&self.still))
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
            .collect();
        v.dedup();
        v
    }
}

/// 壓 BAR：舊標題出現在標題條的時段，整張蓋上新的 BAR 圖
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Bar {
    #[serde(default)]
    pub old: String,
    #[serde(default)]
    pub image: String,
    #[serde(default)]
    pub manual: Vec<(f64, f64)>,
}

/// 一段正片後面要接的東西：正片 →（閃白）→ 影片 1 → … →（直接接）→ promo
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Chain {
    #[serde(default)]
    pub promo: u32,
    #[serde(default)]
    pub yt_mode: bool,
    #[serde(default)]
    pub videos: Vec<YtClip>,
    #[serde(default)]
    pub waiting: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct YtClip {
    pub path: String,
    #[serde(default)]
    pub start: Option<f64>,
    #[serde(default)]
    pub end: Option<f64>,
    #[serde(default = "yes")]
    pub flash: bool,
}

impl Chain {
    fn enabled(&self) -> bool {
        self.promo != 0 || self.yt_mode
    }

    fn need_video(&self) -> bool {
        self.yt_mode && (self.waiting || self.videos.is_empty())
    }
}

#[derive(Clone, Serialize, Default)]
pub struct FileStatus {
    name: String,
    state: &'static str,
    frames: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Clone, Serialize, Default)]
pub struct SegStatus {
    n: usize,
    state: &'static str,
    rec_start: Option<f64>,
    rec_end: Option<f64>,
    recorded: f64,
    masks: usize,
    output: Option<String>,
    progress: Option<f64>,
    stale: bool,
    error: Option<String>,
    chain: Option<ChainStatus>,
    bars: Vec<Vec<(f64, f64)>>,
    manual: Vec<Vec<(f64, f64, String)>>,
}

#[derive(Clone, Serialize, Default)]
pub struct ChainStatus {
    state: &'static str,
    progress: Option<f64>,
    output: Option<String>,
    error: Option<String>,
}

#[derive(Clone, Serialize)]
pub struct StageInfo {
    name: String,
    started: u64,
    secs: f64,
}

#[derive(Clone, Serialize, Default)]
pub struct AutocutStatus {
    running: bool,
    files: Vec<FileStatus>,
    segments: Vec<SegStatus>,
    stages: Vec<StageInfo>,
    all: Option<String>,
    all_progress: Option<f64>,
    all_held: bool,
    message: String,
}

#[derive(Clone, Serialize)]
struct Done {
    n: usize,
    path: String,
    chain: bool,
    chapters: Vec<(usize, f64)>,
}

enum Job {
    Segment(Box<RenderJob>),
    Chain(usize),
    CheckAll,
}

#[derive(Clone)]
struct RenderJob {
    n: usize,
    pieces: Vec<(usize, usize)>,
    masks: Vec<(MaskSeg, String, Layout)>,
    bars: Vec<(String, Vec<(usize, usize)>)>,
    files: Vec<(PathBuf, f64, f64)>,
    out: PathBuf,
    work: PathBuf,
    gain_db: f64,
    watermarks: Vec<String>,
    fingerprint: String,
}

impl RenderJob {
    fn duration(&self) -> f64 {
        self.pieces.iter().map(|(s, e)| secs(e - s)).sum()
    }
}

#[derive(Clone)]
struct PlanSeg {
    n: usize,
    state: &'static str,
    rec_start: Option<f64>,
    rec_end: Option<f64>,
    recorded: f64,
    masks: usize,
    job: Option<RenderJob>,
    bars: Vec<Vec<(f64, f64)>>,
    manual: Vec<Vec<(f64, f64, String)>>,
}

#[derive(Clone)]
enum Render {
    Queued,
    Rendering(f64),
    Done { output: String, fingerprint: String },
    Failed(String),
}

#[derive(Default)]
struct Shared {
    stop: Arc<AtomicBool>,
    auto_render: AtomicBool,
    make_all: AtomicBool,
    all_held: AtomicBool,
    all_cancel: AtomicBool,
    live: Mutex<Option<LiveOptions>>,
    running: AtomicBool,
    files: Mutex<Vec<FileStatus>>,
    plan: Mutex<Vec<PlanSeg>>,
    renders: Mutex<HashMap<usize, Render>>,
    stages: Mutex<Vec<StageInfo>>,
    all: Mutex<Option<String>>,
    message: Mutex<String>,
    report: Mutex<String>,
    titles_text: Mutex<String>,
    scan_child: Mutex<Option<Child>>,
    next_child_id: AtomicU64,
    render_children: Mutex<HashMap<u64, Child>>,
    /// 屬於「合成全集」的子程序編號（按「停止合成全集」時只砍這些，不動各段出片）
    all_child_ids: Mutex<HashSet<u64>>,
    jobs: Mutex<Option<Sender<Job>>>,
    config: Mutex<Option<AutocutConfig>>,
    chains: Mutex<HashMap<usize, Chain>>,
    bars: Mutex<HashMap<usize, Vec<Bar>>>,
    manual_masks: Mutex<HashMap<usize, Vec<ManualMask>>>,
    /// 手動按「重新出片」等待重規劃後才送出的段號，確保一定吃到最新的靜圖／手動遮罩／壓 BAR
    pending_renders: Mutex<HashSet<usize>>,
    /// 手動按「重新掃描」等待監看清掉失敗／快取並重掃的檔名
    retry_files: Mutex<HashSet<String>>,
    /// 手動按「略過此檔」跳過不掃的檔名（避免一支壞檔卡住後面所有母帶）
    skipped_files: Mutex<HashSet<String>>,
    /// 畫面修改設定或按重出時拉起，讓監看執行緒不等完整 POLL 就立刻重規劃
    wake: AtomicBool,
    chain_renders: Mutex<HashMap<usize, Render>>,
    all_progress: Mutex<Option<f64>>,
    log_file: Mutex<Option<PathBuf>>,
    last_render_status_key: Mutex<String>,
}

#[derive(Default)]
pub struct AutocutState {
    shared: Mutex<Option<Arc<Shared>>>,
    last: Mutex<Option<Arc<Shared>>>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn file_mtime_duration(p: &Path) -> Option<Duration> {
    std::fs::metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
}

fn file_mtime_secs(p: &Path) -> u64 {
    file_mtime_duration(p).map_or(0, |d| d.as_secs())
}

fn file_mtime_millis(p: &Path) -> u128 {
    file_mtime_duration(p).map_or(0, |d| d.as_millis())
}

fn marker_matches(out: &Path, marker: &Path, fp: &str) -> bool {
    out.is_file() && std::fs::read_to_string(marker).ok().as_deref() == Some(fp)
}

fn finish_temp_render(tmp: &Path, out: &Path, res: Result<(), String>) -> Result<(), String> {
    if let Err(e) = res {
        let _ = std::fs::remove_file(tmp);
        return Err(e);
    }
    // 寫好才換上正式檔名，出到一半停掉不會留下半個成品
    std::fs::rename(tmp, out).map_err(|e| format!("無法寫入 {}：{e}", out.display()))
}

fn read_titles_file(p: &Path) -> Result<String, String> {
    let b = std::fs::read(p).map_err(|e| format!("讀不到文稿 {}：{e}", p.display()))?;
    String::from_utf8(b).map_err(|_| format!("文稿不是 UTF-8 文字檔：{}", p.display()))
}

impl Shared {
    pub(super) fn notify_wake(&self) {
        self.wake.store(true, Ordering::SeqCst);
    }

    pub(super) fn take_wake(&self) -> bool {
        self.wake.swap(false, Ordering::SeqCst)
    }

    pub(super) fn has_pending_renders(&self) -> bool {
        !self.pending_renders.lock().unwrap().is_empty()
    }

    pub(super) fn take_pending_renders(&self) -> HashSet<usize> {
        std::mem::take(&mut *self.pending_renders.lock().unwrap())
    }

    pub(super) fn take_retry_files(&self) -> HashSet<String> {
        std::mem::take(&mut *self.retry_files.lock().unwrap())
    }

    pub(super) fn skipped_files_snapshot(&self) -> HashSet<String> {
        self.skipped_files.lock().unwrap().clone()
    }

    fn status(&self) -> AutocutStatus {
        let renders = self.renders.lock().unwrap().clone();
        let segments = self
            .plan
            .lock()
            .unwrap()
            .iter()
            .map(|p| {
                let mut s = SegStatus {
                    n: p.n,
                    state: p.state,
                    rec_start: p.rec_start,
                    rec_end: p.rec_end,
                    recorded: p.recorded,
                    masks: p.masks,
                    bars: p.bars.clone(),
                    manual: p.manual.clone(),
                    ..Default::default()
                };
                match renders.get(&p.n) {
                    Some(Render::Queued) => s.state = "queued",
                    Some(Render::Rendering(pct)) => {
                        s.state = "rendering";
                        s.progress = Some(*pct);
                    }
                    Some(Render::Done {
                        output,
                        fingerprint,
                    }) => {
                        s.state = "done";
                        s.output = Some(output.clone());
                        s.stale = p
                            .job
                            .as_ref()
                            .is_some_and(|j| &j.fingerprint != fingerprint);
                    }
                    Some(Render::Failed(e)) => {
                        s.state = "failed";
                        s.error = Some(e.clone());
                    }
                    None => {}
                }
                s.chain = self.chain_status(p.n);
                s
            })
            .collect();
        AutocutStatus {
            running: self.running.load(Ordering::SeqCst),
            files: self.files.lock().unwrap().clone(),
            segments,
            stages: self.stages.lock().unwrap().clone(),
            all: self.all.lock().unwrap().clone(),
            all_progress: *self.all_progress.lock().unwrap(),
            all_held: self.all_held.load(Ordering::SeqCst),
            message: self.message.lock().unwrap().clone(),
        }
    }

    fn publish(&self, app: &AppHandle) {
        let _ = app.emit("autocut-status", self.status());
        let output_dir = self
            .config
            .lock()
            .unwrap()
            .as_ref()
            .map(|c| c.output_dir.clone());
        if let Some(dir) = output_dir {
            let running = self.running.load(Ordering::SeqCst);
            let renders = self.renders.lock().unwrap().clone();
            let chain_renders = self.chain_renders.lock().unwrap().clone();
            let all_busy = self.all_progress.lock().unwrap().is_some();
            let (key, status) =
                lock::build_render_status(&dir, running, &renders, &chain_renders, all_busy);
            let mut last = self.last_render_status_key.lock().unwrap();
            if *last != key {
                *last = key;
                drop(last);
                lock::write_render_status_file(&dir, &status);
            }
        }
    }

    fn log(&self, app: &AppHandle, line: impl Into<String>) {
        let line = line.into();
        if let Some(p) = self.log_file.lock().unwrap().as_ref() {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(p)
            {
                let t = now_ms() / 1000 % 86_400;
                let _ = writeln!(
                    f,
                    "[{:02}:{:02}:{:02} UTC] {line}",
                    t / 3600,
                    t / 60 % 60,
                    t % 60
                );
            }
        }
        let _ = app.emit("autocut-log", line);
    }

    fn write_report_now(&self) {
        let dir = self
            .config
            .lock()
            .unwrap()
            .as_ref()
            .map(|c| c.output_dir.clone());
        if let Some(dir) = dir {
            self.write_report_file(&dir);
        }
    }

    fn write_report_file(&self, output_dir: &str) {
        let mut r = self.report.lock().unwrap().clone();
        let mut failed: Vec<String> = Vec::new();
        for (what, map) in [("輸出", &self.renders), ("串接", &self.chain_renders)] {
            let map = map.lock().unwrap();
            let mut ns: Vec<&usize> = map.keys().collect();
            ns.sort();
            for n in ns {
                if let Some(Render::Failed(e)) = map.get(n) {
                    let lines: Vec<&str> =
                        e.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
                    let tail = lines[lines.len().saturating_sub(6)..].join("\n      ");
                    failed.push(format!("  第 {n} 段{what}失敗：\n      {tail}\n"));
                }
            }
        }
        if !failed.is_empty() {
            r.push_str("\n== 失敗 ==\n");
            r.push_str(&failed.concat());
        }
        let stages = self.stages.lock().unwrap();
        r.push_str("\n== 各階段耗時 ==\n");
        let all: f64 = stages.iter().map(|s| s.secs).sum();
        for s in stages.iter() {
            r.push_str(&format!("  {}：{:.1} 秒\n", s.name, s.secs));
        }
        r.push_str(&format!(
            "  合計：{all:.1} 秒（約 {:.1} 分鐘）\n",
            all / 60.0
        ));
        let _ = std::fs::write(Path::new(output_dir).join("report.txt"), r);
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    fn register_render_child(&self, child: Child, is_all: bool) -> u64 {
        let id = self.next_child_id.fetch_add(1, Ordering::Relaxed) + 1;
        self.render_children.lock().unwrap().insert(id, child);
        if is_all {
            self.all_child_ids.lock().unwrap().insert(id);
        }
        id
    }

    fn take_render_child(&self, id: u64) -> Option<Child> {
        self.all_child_ids.lock().unwrap().remove(&id);
        self.render_children.lock().unwrap().remove(&id)
    }

    fn kill_all_renders(&self) {
        for c in self.render_children.lock().unwrap().values_mut() {
            let _ = c.kill();
        }
    }

    fn kill_full_episode(&self) {
        let ids: Vec<u64> = self.all_child_ids.lock().unwrap().iter().copied().collect();
        let mut children = self.render_children.lock().unwrap();
        for id in ids {
            if let Some(c) = children.get_mut(&id) {
                let _ = c.kill();
            }
        }
    }

    fn chain_ready(&self, n: usize) -> Option<(Chain, String, String)> {
        let chain = self
            .chains
            .lock()
            .unwrap()
            .get(&n)
            .cloned()
            .filter(Chain::enabled)?;
        if chain.need_video() {
            return None;
        }
        let (output, seg_fp) = match self.renders.lock().unwrap().get(&n) {
            Some(Render::Done {
                output,
                fingerprint,
            }) => (output.clone(), fingerprint.clone()),
            _ => return None,
        };
        let cfg = self.config.lock().unwrap().clone()?;
        let promo = match chain.promo {
            20 => cfg.promo_20.as_str(),
            45 => cfg.promo_45.as_str(),
            _ => "",
        };
        let fp = format!(
            "{seg_fp}\n---\n{}\n{promo}\n{}",
            serde_json::to_string(&chain).unwrap_or_default(),
            cfg.transition
        );
        Some((chain, output, fp))
    }

    fn chain_status(&self, n: usize) -> Option<ChainStatus> {
        let chain = self
            .chains
            .lock()
            .unwrap()
            .get(&n)
            .cloned()
            .filter(Chain::enabled)?;
        let mut s = ChainStatus::default();
        match self.chain_renders.lock().unwrap().get(&n).cloned() {
            Some(Render::Queued) => s.state = "queued",
            Some(Render::Rendering(p)) => {
                s.state = "rendering";
                s.progress = Some(p);
            }
            Some(Render::Done {
                output,
                fingerprint,
            }) => {
                s.output = Some(output);
                let current = self.chain_ready(n).map(|r| r.2);
                s.state = if current.is_some_and(|c| c != fingerprint) {
                    "stale"
                } else {
                    "done"
                };
            }
            Some(Render::Failed(e)) => {
                s.state = "failed";
                s.error = Some(e);
            }
            None => {
                s.state = if chain.need_video() {
                    "need_yt"
                } else {
                    "waiting"
                }
            }
        }
        Some(s)
    }

    fn queue_chain(&self, n: usize, retry: bool) {
        let Some((_, _, fp)) = self.chain_ready(n) else {
            return;
        };
        let Some(cfg) = self.config.lock().unwrap().clone() else {
            return;
        };
        let out = chain_all::chain_out(&cfg, n);
        let mut cr = self.chain_renders.lock().unwrap();
        match cr.get(&n) {
            Some(Render::Queued | Render::Rendering(_)) => return,
            Some(Render::Done { fingerprint, .. }) if *fingerprint == fp => return,
            Some(Render::Failed(_)) if !retry => return,
            _ => {}
        }
        if marker_matches(&out, &chain_all::chain_marker(&cfg, n), &fp) {
            cr.insert(
                n,
                Render::Done {
                    output: out.display().to_string(),
                    fingerprint: fp,
                },
            );
            return;
        }
        if let Some(tx) = self.jobs.lock().unwrap().as_ref() {
            cr.insert(n, Render::Queued);
            let _ = tx.send(Job::Chain(n));
        }
    }

    fn stage<T>(&self, app: &AppHandle, name: &str, f: impl FnOnce() -> T) -> T {
        let (started, t) = (now_ms(), std::time::Instant::now());
        self.log(app, format!("開始：{name}"));
        let r = f();
        let secs = t.elapsed().as_secs_f64();
        self.log(app, format!("結束：{name}（{secs:.1} 秒）"));
        self.stages.lock().unwrap().push(StageInfo {
            name: name.to_string(),
            started,
            secs,
        });
        self.publish(app);
        r
    }
}
