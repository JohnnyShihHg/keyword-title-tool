//! 自動切段：監看側錄資料夾，每錄完一個 10 分鐘檔就掃描；偵測到完整一段就遮蓋出片，
//! 6 段到齊合成全集。判斷規則全在 core（`keyword_title_core::autocut`），這裡負責
//! 執行 ffmpeg／OCR、逐檔快取、段落狀態與出片佇列。
//!
//! 兩條執行緒：監看（輪詢資料夾 → 掃描 → OCR → 規劃）和出片（一次一支 ffmpeg）。
//! 掃描跟出片可以同時跑（實測不衝突，只是互相變慢）。

use crate::video::{command, require_tool};
use keyword_title_core::autocut::plan::{self, MaskSeg, Segment};
use keyword_title_core::autocut::seam::{self, Seam};
use keyword_title_core::autocut::stills::StillSet;
use keyword_title_core::autocut::titles::{parse_titles, Titles};
use keyword_title_core::autocut::{bars, image};
use keyword_title_core::autocut::{
    cache, frame, secs, tc, FrameInfo, Layout, BAND, BOX, CANVAS_BYTES, FPS, FULL_IN_BOX, H,
    LOGO_H, LOGO_W, START_DELAY, W,
};
use keyword_title_core::smart_render;
use keyword_title_core::video::{self, Clip, Encoder, Join, RenderSpec};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, State};

/// 輪詢間隔（側錄可能在網路磁碟，檔案監聽事件不可靠）
const POLL: Duration = Duration::from_secs(15);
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

// ───────────────────────── 對外型別 ─────────────────────────

#[derive(Clone, Deserialize)]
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

#[derive(Clone, Deserialize)]
pub struct AutocutConfig {
    /// 側錄資料夾
    pub watch_dir: String,
    /// 靜圖資料夾；空白＝跟側錄同資料夾
    #[serde(default)]
    pub stills_dir: String,
    /// 成品資料夾
    pub output_dir: String,
    pub titles: TitlesSource,
    /// 完整就自動出片
    #[serde(default = "yes")]
    pub auto_render: bool,
    /// 6 段齊了合成全集
    #[serde(default = "yes")]
    pub make_all: bool,
    /// 從幾點開始的側錄才看（`21:50`）；空白＝資料夾裡全部
    #[serde(default)]
    pub since: Option<String>,
    /// 最後一段：側錄過了這個時間（`23:59:30`）節目還沒回來就算結束；沒給＝不用
    #[serde(default)]
    pub end_cutoff: Option<String>,
    /// 遮罩輪播：同來源的靜圖每幾秒換一張；沒給＝不輪播
    #[serde(default)]
    pub rotate_secs: Option<f64>,
    /// 只輸出這幾段（不合成全集）
    #[serde(default)]
    pub only: Option<Vec<usize>>,
    /// 開發用：人工切點（gt_segments.txt），報告會列出差幾格
    #[serde(default)]
    pub gt: Option<String>,
    /// 整批模式（隱藏命令列參數 `--autocut-batch` 用）：資料夾裡的檔都當成已錄完，
    /// 全部掃完、出完片就結束，不等新檔
    #[serde(default)]
    pub batch: bool,
    /// AI 補判（Gemini）：金鑰（畫面上的設定）或金鑰檔（整批模式用）；都沒有＝不用 AI
    #[serde(default)]
    pub ai_key: Option<String>,
    #[serde(default)]
    pub ai_key_file: Option<String>,
    #[serde(default)]
    pub ai_model: Option<String>,

    // --- 成品加工（跟影片頁單集一樣：正片 +6dB、壓水印；YT、promo 不動） ---
    /// 正片音量增益（dB）
    #[serde(default)]
    pub gain_db: f64,
    /// 水印（台標、月份標）：1920×1080 透明 PNG，依序整張蓋上；空的＝不壓
    #[serde(default)]
    pub watermarks: Vec<String>,
    #[serde(default)]
    pub promo_20: String,
    #[serde(default)]
    pub promo_45: String,
    /// 閃白長度（秒）
    #[serde(default = "half")]
    pub transition: f64,
    /// 串接、全集用的編碼器（畫面先偵測好）；失敗退回 CPU
    #[serde(default)]
    pub encoder: Option<Encoder>,
    /// 串接成品檔名的日期（`1020` → `上傳\1020-3.mp4`）
    #[serde(default)]
    pub date_tag: String,
    /// 每段後面接什麼（開始時的設定；之後用 `autocut_set_chain` 改）
    #[serde(default)]
    pub chains: HashMap<usize, Chain>,
    /// 每段要壓的 BAR（開始時的設定；之後用 `autocut_set_bars` 改）
    #[serde(default)]
    pub bars: HashMap<usize, Vec<Bar>>,
    /// 每段手動指定要遮的時段（開始時的設定；之後用 `autocut_set_manual_masks` 改）
    #[serde(default)]
    pub manual_masks: HashMap<usize, Vec<ManualMask>>,
}

/// 監看中可以改、馬上生效的設定（畫面改了就送 `autocut_set_live`）。資料夾、文稿日期不在這裡：監看中畫面直接鎖住。
/// 11/07：以前這些都只在按「開始監看」時讀一次，監看中改了沒反應（例如換 AI 金鑰要停止再開）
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

/// 手動遮罩：自動判斷漏掉的地方，指定時段一定遮（11/06 第 1 段 16:01–16:10 歌劇的其他鏡頭，
/// 跟靜圖不夠像、來源字是一行的「翻攝 Youtube」、離其他歌劇遮罩太遠，AI 也問不到）
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ManualMask {
    /// 時段（成品的段內秒數）
    #[serde(default)]
    pub ranges: Vec<(f64, f64)>,
    /// 用哪張靜圖（靜圖資料夾裡的完整路徑）；空的＝挑這段時間畫面最像的。舊版設定只有這一欄
    #[serde(default)]
    pub still: String,
    /// 可以選好幾張（滿版、雙框混著選）：時段照版型切開，每截用同版型、畫面最像的那張（`plan::manual_plan`）
    #[serde(default)]
    pub stills: Vec<String>,
    /// 跳過棚內：時段切成一個一個鏡頭問 AI，本節目的棚內、自己的圖卡不遮（AI 不確定的也不遮，寧可少遮）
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
    /// 要換掉的舊標題（跟標題條 OCR 比對）
    #[serde(default)]
    pub old: String,
    /// 新的 BAR 圖：1920×1080 透明 PNG，整張蓋上
    #[serde(default)]
    pub image: String,
    /// 手動指定的時段（成品的段內秒數）；有填就不用自動找的
    #[serde(default)]
    pub manual: Vec<(f64, f64)>,
}

fn half() -> f64 {
    0.5
}

/// 一段正片後面要接的東西：正片 →（閃白）→ 影片 1 →（閃白）→ 影片 2 … →（直接接）→ promo
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Chain {
    /// 0＝不接 promo；20／45＝接那支
    #[serde(default)]
    pub promo: u32,
    /// 這段要串影片（YT 或檔案，可以好幾支）
    #[serde(default)]
    pub yt_mode: bool,
    /// 已經準備好的影片，照順序接
    #[serde(default)]
    pub videos: Vec<YtClip>,
    /// 還有影片沒準備好（YT 還在下載、還沒填）→ 先等著不串
    #[serde(default)]
    pub waiting: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct YtClip {
    /// 已下載的 YT 或選的檔案
    pub path: String,
    #[serde(default)]
    pub start: Option<f64>,
    #[serde(default)]
    pub end: Option<f64>,
    /// 接在前一支後面時閃白
    #[serde(default = "yes")]
    pub flash: bool,
}

impl Chain {
    fn enabled(&self) -> bool {
        self.promo != 0 || self.yt_mode
    }

    /// 要串影片但還沒有能用的
    fn need_video(&self) -> bool {
        self.yt_mode && (self.waiting || self.videos.is_empty())
    }
}

#[derive(Clone, Serialize, Default)]
pub struct FileStatus {
    name: String,
    /// recording（錄製中）／waiting（等待掃描）／scanning／ocr／done／error
    state: &'static str,
    frames: usize,
}

#[derive(Clone, Serialize, Default)]
pub struct SegStatus {
    n: usize,
    /// waiting／recording／complete／queued／rendering／done／incomplete／failed
    state: &'static str,
    rec_start: Option<f64>,
    rec_end: Option<f64>,
    /// 已錄長度（秒）
    recorded: f64,
    masks: usize,
    output: Option<String>,
    progress: Option<f64>,
    /// 出片後靜圖或判斷結果變了，可以重新出片
    stale: bool,
    error: Option<String>,
    /// 串接（沒設定要接東西＝None）
    chain: Option<ChainStatus>,
    /// 每個 BAR 實際要蓋的時段（成品的段內秒數），順序跟設定一樣；還沒能規劃＝空
    bars: Vec<Vec<(f64, f64)>>,
    /// 每個手動遮罩實際要遮的時段（成品的段內秒數、用的靜圖名稱），順序跟設定一樣；還沒能規劃＝空
    manual: Vec<Vec<(f64, f64, String)>>,
}

#[derive(Clone, Serialize, Default)]
pub struct ChainStatus {
    /// need_yt（還沒填 YT）／waiting（等正片）／queued／rendering／done／stale／failed
    state: &'static str,
    progress: Option<f64>,
    output: Option<String>,
    error: Option<String>,
}

#[derive(Clone, Serialize)]
pub struct StageInfo {
    name: String,
    /// 開始時間（Unix 毫秒）
    started: u64,
    secs: f64,
}

#[derive(Clone, Serialize, Default)]
pub struct AutocutStatus {
    running: bool,
    files: Vec<FileStatus>,
    segments: Vec<SegStatus>,
    stages: Vec<StageInfo>,
    /// 全集.mp4（合成好才有）
    all: Option<String>,
    /// 全集合成進度 0–1（合成中才有）
    all_progress: Option<f64>,
    /// 使用者按了「停止合成全集」：監看照常，全集先不自動合成（按「合成全集」再開始）
    all_held: bool,
    message: String,
}

#[derive(Clone, Serialize)]
struct Done {
    /// 第幾段；0＝全集
    n: usize,
    path: String,
    /// 串接成品（不是正片）
    chain: bool,
    /// 全集才有：(段號, 該段完全出現的秒數)，給文稿回填章節時間點
    chapters: Vec<(usize, f64)>,
}

/// 出片佇列的工作
#[allow(
    clippy::large_enum_variant,
    reason = "佇列裡同時只有幾個工作，不值得為了大小把 RenderJob 包成 Box"
)]
enum Job {
    /// 遮蓋出正片
    Segment(RenderJob),
    /// 正片後面接 YT／promo
    Chain(usize),
    /// 什麼都不做，只是讓出片佇列再看一次要不要合成全集（監看中才勾「合成全集」時）
    CheckAll,
}

// ───────────────────────── 共用狀態 ─────────────────────────

/// 出片需要的全部資料（規劃時算好，出片執行緒不碰判斷）
#[derive(Clone)]
struct RenderJob {
    n: usize,
    pieces: Vec<(usize, usize)>,
    masks: Vec<(MaskSeg, String, Layout)>,
    /// 壓 BAR：(BAR 圖, 側錄時間軸上要蓋的格數範圍)
    bars: Vec<(String, Vec<(usize, usize)>)>,
    files: Vec<(PathBuf, f64, f64)>,
    out: PathBuf,
    work: PathBuf,
    /// 正片增益（dB）
    gain_db: f64,
    /// 水印 PNG（整張蓋上）
    watermarks: Vec<String>,
    /// 段落切點＋遮罩＋靜圖（＋增益、水印）的指紋：跟出片時不同＝可重新出片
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
    /// 每個 BAR 要蓋的時段（成品的段內秒數）
    bars: Vec<Vec<(f64, f64)>>,
    /// 每個手動遮罩要遮的時段（成品的段內秒數、靜圖名稱）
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
    /// 監看中可以改的開關（畫面勾選馬上生效，不用重開監看）：完整一段就自動出片、六段都好了自動合成全集
    auto_render: AtomicBool,
    make_all: AtomicBool,
    /// 使用者停掉全集：不自動合成，直到按「合成全集」或重新勾選（只影響這次監看）
    all_held: AtomicBool,
    /// 正在合成的全集是使用者按停止砍掉的（不是失敗）
    all_cancel: AtomicBool,
    /// 畫面送來、Watcher 還沒套用的設定（下一輪輪詢套用、重新規劃）
    live: Mutex<Option<LiveOptions>>,
    running: AtomicBool,
    files: Mutex<Vec<FileStatus>>,
    plan: Mutex<Vec<PlanSeg>>,
    renders: Mutex<HashMap<usize, Render>>,
    stages: Mutex<Vec<StageInfo>>,
    all: Mutex<Option<String>>,
    message: Mutex<String>,
    report: Mutex<String>,
    /// TitlesSource::Text 的最新內容
    titles_text: Mutex<String>,
    /// 正在跑的掃描／出片 ffmpeg（支援多路平行出片，停止時全部砍掉）
    scan_child: Mutex<Option<Child>>,
    next_child_id: AtomicU64,
    render_children: Mutex<HashMap<u64, Child>>,
    /// 屬於「合成全集」的子程序編號（按「停止合成全集」時只砍這些，不動各段出片）
    all_child_ids: Mutex<HashSet<u64>>,
    jobs: Mutex<Option<Sender<Job>>>,
    config: Mutex<Option<AutocutConfig>>,
    /// 每段後面接什麼（畫面隨時可改）
    chains: Mutex<HashMap<usize, Chain>>,
    /// 每段要壓的 BAR（監看中可以改；Watcher 每輪比對，變了就重新規劃）
    bars: Mutex<HashMap<usize, Vec<Bar>>>,
    /// 每段手動遮罩（跟 BAR 一樣，Watcher 每輪比對，變了就重新規劃）
    manual_masks: Mutex<HashMap<usize, Vec<ManualMask>>>,
    /// 串接成品的狀態（Done 的指紋＝正片指紋＋串接設定）
    chain_renders: Mutex<HashMap<usize, Render>>,
    all_progress: Mutex<Option<f64>>,
    /// 整批模式：紀錄也寫進這個檔（沒有畫面可看）
    log_file: Mutex<Option<PathBuf>>,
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

impl Shared {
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

    /// 出片／串接失敗時馬上把原因寫進 report.txt（不等下一輪規劃）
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

    /// report.txt＝目前的判斷報告＋各階段耗時
    fn write_report_file(&self, output_dir: &str) {
        let mut r = self.report.lock().unwrap().clone();
        // 出片／串接失敗的原因（ffmpeg 最後幾行），之後才查得到為什麼失敗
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

    /// 這段可以串接了（有設定、需要的 YT 已填、正片出好）→ (設定, 正片成品, 串接指紋)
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

    /// 該串接卻還沒串（或設定改過了）就排進出片佇列。`retry`＝失敗過的也重來（畫面按的）
    fn queue_chain(&self, n: usize, retry: bool) {
        let Some((_, _, fp)) = self.chain_ready(n) else {
            return;
        };
        let Some(cfg) = self.config.lock().unwrap().clone() else {
            return;
        };
        let out = chain_out(&cfg, n);
        let mut cr = self.chain_renders.lock().unwrap();
        match cr.get(&n) {
            Some(Render::Queued | Render::Rendering(_)) => return,
            Some(Render::Done { fingerprint, .. }) if *fingerprint == fp => return,
            Some(Render::Failed(_)) if !retry => return,
            _ => {}
        }
        // 工具重開：之前串過、設定也一樣
        if out.is_file()
            && std::fs::read_to_string(chain_marker(&cfg, n))
                .ok()
                .as_deref()
                == Some(fp.as_str())
        {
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

    /// 記一個階段的耗時（畫面顯示、報告最後列出）
    fn stage<T>(&self, app: &AppHandle, name: &str, f: impl FnOnce() -> T) -> T {
        let (started, t) = (now_ms(), Instant::now());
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

// ───────────────────────── 指令 ─────────────────────────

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
    std::fs::create_dir_all(Path::new(&config.output_dir).join(".autocut"))
        .map_err(|e| format!("無法建立成品資料夾：{e}"))?;
    let ffmpeg = require_tool(&app, "ffmpeg")?;
    let ffprobe = require_tool(&app, "ffprobe")?;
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
    let (batch, output_dir) = (config.batch, config.output_dir.clone());
    std::thread::spawn(move || {
        let r = Watcher::new(app.clone(), shared.clone(), config, ffmpeg).and_then(|mut w| w.run());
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

/// 手動重出某段（靜圖更新後）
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
    let job = shared
        .plan
        .lock()
        .unwrap()
        .iter()
        .find(|p| p.n == n)
        .and_then(|p| p.job.clone())
        .ok_or(format!("第 {n} 段還不完整，不能出片"))?;
    if matches!(
        shared.renders.lock().unwrap().get(&n),
        Some(Render::Queued | Render::Rendering(_))
    ) {
        return Err(format!("第 {n} 段已經在出片佇列裡"));
    }
    // 手動重出：串接也一定跟著重串（不然設定沒變時會沿用舊的串接成品）
    if let Some(cfg) = shared.config.lock().unwrap().as_ref() {
        let _ = std::fs::remove_file(chain_marker(cfg, n));
    }
    shared.renders.lock().unwrap().insert(n, Render::Queued);
    shared
        .jobs
        .lock()
        .unwrap()
        .as_ref()
        .ok_or("出片已停止")?
        .send(Job::Segment(job))
        .map_err(|e| e.to_string())?;
    shared.publish(&app);
    Ok(())
}

/// 改某段後面接的東西（None＝不接）。正片已經出好就馬上排進佇列串接；沒在監看時只回報成功，
/// 畫面會在開始監看時一起送
#[tauri::command]
pub fn autocut_set_chain(
    app: AppHandle,
    state: State<'_, AutocutState>,
    n: usize,
    chain: Option<Chain>,
    retry: Option<bool>,
) {
    let Some(shared) = state
        .shared
        .lock()
        .unwrap()
        .clone()
        .filter(|s| s.running.load(Ordering::SeqCst))
    else {
        return;
    };
    match chain {
        Some(c) => shared.chains.lock().unwrap().insert(n, c),
        None => shared.chains.lock().unwrap().remove(&n),
    };
    shared.queue_chain(n, retry.unwrap_or(false));
    shared.publish(&app);
}

/// 改某段要壓的 BAR。監看中下一輪（15 秒內）重新規劃；已經出好的正片會變成「靜圖已更新」可以重新出片
#[tauri::command]
pub fn autocut_set_bars(app: AppHandle, state: State<'_, AutocutState>, n: usize, bars: Vec<Bar>) {
    let Some(shared) = state
        .shared
        .lock()
        .unwrap()
        .clone()
        .filter(|s| s.running.load(Ordering::SeqCst))
    else {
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
    shared.publish(&app);
}

/// 改某段的手動遮罩。跟 BAR 一樣下一輪重新規劃；已經出好的正片會自動重出（開了自動出片）或變「靜圖已更新」
#[tauri::command]
pub fn autocut_set_manual_masks(
    app: AppHandle,
    state: State<'_, AutocutState>,
    n: usize,
    masks: Vec<ManualMask>,
) {
    let Some(shared) = state
        .shared
        .lock()
        .unwrap()
        .clone()
        .filter(|s| s.running.load(Ordering::SeqCst))
    else {
        return;
    };
    let masks: Vec<ManualMask> = masks.into_iter().filter(|m| !m.ranges.is_empty()).collect();
    if masks.is_empty() {
        shared.manual_masks.lock().unwrap().remove(&n);
    } else {
        shared.manual_masks.lock().unwrap().insert(n, masks);
    }
    shared.publish(&app);
}

/// 監看中改設定（開始時間、結束時間、換圖間隔、AI 金鑰／模型、音量、台標、promo、閃白、編碼器）：
/// 出片佇列馬上用新的（`shared.config`），規劃在下一輪輪詢套用；遮罩或加工變了的段會自動重出
#[tauri::command]
pub fn autocut_set_live(app: AppHandle, state: State<'_, AutocutState>, options: LiveOptions) {
    let Some(shared) = state
        .shared
        .lock()
        .unwrap()
        .clone()
        .filter(|s| s.running.load(Ordering::SeqCst))
    else {
        return;
    };
    if let Some(cfg) = shared.config.lock().unwrap().as_mut() {
        options.apply(cfg);
    }
    *shared.live.lock().unwrap() = Some(options);
    shared.publish(&app);
}

/// 監看中改「自動出片」「合成全集」：馬上生效。打開合成全集時讓出片佇列再看一次（六段可能早就都好了）
#[tauri::command]
pub fn autocut_set_options(
    app: AppHandle,
    state: State<'_, AutocutState>,
    auto_render: Option<bool>,
    make_all: Option<bool>,
) {
    let Some(shared) = state
        .shared
        .lock()
        .unwrap()
        .clone()
        .filter(|s| s.running.load(Ordering::SeqCst))
    else {
        return;
    };
    if let Some(v) = auto_render {
        shared.auto_render.store(v, Ordering::SeqCst);
    }
    if let Some(v) = make_all {
        shared.make_all.store(v, Ordering::SeqCst);
        if v {
            // 重新勾選＝要合成：解除「停止合成全集」
            shared.all_held.store(false, Ordering::SeqCst);
        } else if shared.all_progress.lock().unwrap().is_some() {
            // 合成中取消勾選＝不要了：跟「停止合成全集」一樣砍掉
            shared.all_cancel.store(true, Ordering::SeqCst);
            shared.kill_full_episode();
        }
        if v {
            if let Some(tx) = shared.jobs.lock().unwrap().as_ref() {
                let _ = tx.send(Job::CheckAll);
            }
        }
    }
    shared.publish(&app);
}

/// 只停全集：砍掉正在合成的全集 ffmpeg，這次監看先不自動合成（監看、各段出片、串接照常，不用整個停掉重來）
#[tauri::command]
pub fn autocut_stop_all(app: AppHandle, state: State<'_, AutocutState>) {
    let Some(shared) = state.shared.lock().unwrap().clone() else {
        return;
    };
    shared.all_held.store(true, Ordering::SeqCst);
    // 全集合成中（有進度）時，出片的 ffmpeg 就是全集那支（出片佇列一次只跑一個）
    if shared.all_progress.lock().unwrap().is_some() {
        shared.all_cancel.store(true, Ordering::SeqCst);
        shared.kill_full_episode();
    }
    shared.publish(&app);
}

/// 停了全集之後要合成：解除暫停，讓出片佇列再看一次（各段都好了就開始）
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

/// 等同 report.txt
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

/// 更新畫面上的文稿（TitlesSource::Text 時，下一輪輪詢會用新的）
#[tauri::command]
pub fn autocut_set_titles(state: State<'_, AutocutState>, text: String) {
    if let Some(s) = state.shared.lock().unwrap().as_ref() {
        *s.titles_text.lock().unwrap() = text;
    }
}

/// 當天手動設定（手動遮罩、壓 BAR、串接）另存的檔案：成品資料夾\.autocut\{kind}-{YYYYMMDD}.json。
/// 畫面上的設定平常存在瀏覽器的 localStorage，換電腦、清掉程式資料就不見；這份是備份，
/// localStorage 沒有那天的設定時從這裡讀回來。kind 只接受英數字，避免組出奇怪的路徑。
fn day_file(dir: &str, date: &str, kind: &str) -> Result<PathBuf, String> {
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

/// 寫當天設定（先寫暫存檔再改名，寫到一半斷電也不會留下壞掉的檔）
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

/// 讀當天設定；沒有這個檔＝None
#[tauri::command]
pub fn autocut_day_load(dir: String, date: String, kind: String) -> Result<Option<String>, String> {
    let path = day_file(&dir, &date, &kind)?;
    match std::fs::read_to_string(&path) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}：{e}", path.display())),
    }
}

/// 用檔案總管打開資料夾（並選取檔案）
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

// ───────────────────── 替換畫面（靜圖）：資料夾＝每段都比，「第N段」子資料夾＝只給那段 ─────────────────────

/// 刪掉的靜圖搬到這裡（不掃、可以找回來）
const STILLS_REMOVED: &str = "_已移除";

/// 靜圖資料夾本身（""）＋各段子資料夾（「第N段」）
fn still_dirs(dir: &Path) -> std::io::Result<Vec<(String, PathBuf)>> {
    let mut out = vec![(String::new(), dir.to_path_buf())];
    for e in std::fs::read_dir(dir)?.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if e.path().is_dir() && keyword_title_core::autocut::stills::segment_of_dir(&name).is_some()
        {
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

fn still_files(dir: &Path) -> Vec<PathBuf> {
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
            v.into_iter().find(|(name, _)| {
                keyword_title_core::autocut::stills::segment_of_dir(name) == Some(n)
            })
        })
        .map_or_else(|| dir.join(format!("第{n}段")), |(_, p)| p)
}

/// 靜圖資料夾裡的圖：段號（0＝每段都比）→ 路徑
#[tauri::command]
pub fn stills_list(dir: String) -> Result<BTreeMap<usize, Vec<String>>, String> {
    let dir = Path::new(&dir);
    let mut out = BTreeMap::new();
    for (sub, p) in still_dirs(dir).map_err(|e| format!("讀不到靜圖資料夾：{e}"))? {
        let n = keyword_title_core::autocut::stills::segment_of_dir(&sub).unwrap_or(0);
        out.entry(n)
            .or_insert_with(Vec::new)
            .extend(still_files(&p).into_iter().map(|p| p.display().to_string()));
    }
    Ok(out)
}

/// 網路上的路徑（`\\主機\…`、對應成磁碟機代號的網路磁碟）：Windows 的垃圾桶管不到，丟了就救不回來；
/// 也是別人共用的檔案，加入替換畫面時不搬走
fn on_network(p: &Path) -> bool {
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

/// 搬檔：同一顆磁碟直接改名；跨磁碟（下載在 C:、靜圖資料夾在 D:）就複製完再把原檔刪掉
fn move_file(src: &Path, dst: &Path) -> Result<(), String> {
    if std::fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    std::fs::copy(src, dst).map_err(|e| format!("搬不動 {}：{e}", src.display()))?;
    std::fs::remove_file(src).map_err(|e| format!("已複製到 {}，但原檔刪不掉：{e}", dst.display()))
}

/// 把圖搬進第 n 段（0＝每段都比），原本的位置不留（下載資料夾不會越積越多）；
/// 網路上的（共用資料夾裡別人放的）用複製。同名的加 (2)、(3)。回傳新路徑
#[tauri::command]
pub fn stills_add(dir: String, n: usize, paths: Vec<String>) -> Result<Vec<String>, String> {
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
        let stem = src
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let ext = src
            .extension()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let mut dst = to.join(src.file_name().unwrap_or_default());
        let mut k = 2;
        while dst.exists() {
            dst = to.join(format!("{stem} ({k}).{ext}"));
            k += 1;
        }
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

/// 從靜圖資料夾拿掉：搬到「_已移除」（不刪檔，放錯可以去那裡找回來）
#[tauri::command]
pub fn stills_remove(dir: String, path: String) -> Result<(), String> {
    let src = PathBuf::from(&path);
    let trash = Path::new(&dir).join(STILLS_REMOVED);
    std::fs::create_dir_all(&trash).map_err(|e| format!("建不了資料夾：{e}"))?;
    let name = src.file_name().ok_or("不是檔案")?;
    let mut dst = trash.join(name);
    let mut k = 2;
    while dst.exists() {
        dst = trash.join(format!(
            "{} ({k}).{}",
            src.file_stem().unwrap_or_default().to_string_lossy(),
            src.extension().unwrap_or_default().to_string_lossy()
        ));
        k += 1;
    }
    std::fs::rename(&src, &dst).map_err(|e| format!("移不走 {}：{e}", src.display()))
}

/// 清空資料夾（靜圖、成品）：裡面的檔案、子資料夾全部移到垃圾桶，資料夾本身留著。回傳移走幾項。
/// 不清的情況：監看中、跟側錄同一個資料夾、裡面有側錄檔、網路磁碟（沒有垃圾桶，刪了救不回來）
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

/// 資料夾裡檔名（去掉副檔名、空白）以 `prefix` 開頭的圖；`range` 有給就只要後面接的編號在範圍內的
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

// ───────────────────── 成品複製到當天的共用資料夾（給人檢查） ─────────────────────

#[derive(Clone, Serialize)]
struct ShareCopy {
    n: usize,
    /// copying／done／skipped（已經有同名檔，不覆蓋）／failed
    state: &'static str,
    progress: f64,
    dest: String,
    error: Option<String>,
}

/// 第 n 段成品複製成 `共用資料夾\{MMDD}關鍵\{日期}-{n}.mp4`。已經有同名檔就不動；
/// 先寫暫存檔、複製完才改成正式檔名，檢查的人不會打開複製到一半的檔。回傳目的地路徑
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
        // 暫存檔名每次不同：重出後的複製跟上一次還沒做完的複製不會寫到同一個檔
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
                emit("skipped", 0.0, None)
            }
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                emit("failed", 0.0, Some(e))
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
fn free_disk_bytes(dir: &Path) -> Option<u64> {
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
fn free_disk_bytes(_dir: &Path) -> Option<u64> {
    None
}

// ───────────────────────── 本地 MXF 快取（免設定、單次循序預抓） ─────────────────────────

#[derive(Default)]
struct CacheState {
    queue: VecDeque<(String, PathBuf, u64)>,
    in_progress: Option<String>,
    ready: HashMap<String, (u64, PathBuf)>,
    failed: HashMap<String, u64>,
    shutdown: bool,
}

/// 網路磁碟上的播出母帶（.mxf）循序複製到本地 `.autocut\mxf_cache\` 只讀一次：
/// 避免掃描、Logo 對齊、AI 截圖、出片與重出重複跨 1 Gbps 網路讀取並互搶頻寬。
struct MxfCache {
    dir: PathBuf,
    enabled: bool,
    shared: Arc<Shared>,
    state: Arc<(Mutex<CacheState>, Condvar)>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl MxfCache {
    fn new(work: &Path, date_tag: &str, shared: Arc<Shared>) -> Self {
        let dir = work.join("mxf_cache");
        let enabled = !on_network(work);
        if enabled {
            let _ = std::fs::create_dir_all(&dir);
            cleanup_mxf_cache(&dir, date_tag);
        }
        let state = Arc::new((Mutex::new(CacheState::default()), Condvar::new()));
        let worker = if enabled {
            let dir2 = dir.clone();
            let shared2 = shared.clone();
            let state2 = state.clone();
            Some(std::thread::spawn(move || {
                cache_worker_loop(&dir2, &shared2, &state2);
            }))
        } else {
            None
        };
        Self {
            dir,
            enabled,
            shared,
            state,
            worker,
        }
    }

    fn should_cache(&self, path: &Path) -> bool {
        self.enabled && is_master(path) && on_network(path)
    }

    /// 把已經寫完的網路母帶排進背景單執行緒預抓佇列（與本地掃描／出片完全錯開，不搶網卡）
    fn prefetch(&self, files: &[(String, PathBuf, u64)]) {
        if !self.enabled {
            return;
        }
        let (lock, cv) = &*self.state;
        let mut st = lock.lock().unwrap();
        let mut added = false;
        for (name, path, size) in files {
            if !self.should_cache(path) || *size == 0 {
                continue;
            }
            if st
                .ready
                .get(name)
                .is_some_and(|(s, p)| *s == *size && p.is_file())
            {
                continue;
            }
            if is_cached_on_disk(&self.dir, name, *size) {
                st.ready.insert(name.clone(), (*size, self.dir.join(name)));
                continue;
            }
            if st.failed.get(name) == Some(size)
                || st.in_progress.as_deref() == Some(name.as_str())
                || st.queue.iter().any(|(n, _, s)| n == name && s == size)
            {
                continue;
            }
            st.queue.push_back((name.clone(), path.clone(), *size));
            added = true;
        }
        if added {
            cv.notify_one();
        }
    }

    /// 取得這支母帶的本地快取路徑；還沒抓好就插隊最前面並等待抓完。失敗或空間不足退回原路徑。
    fn get_or_fetch(&self, app: &AppHandle, name: &str, src: &Path, size: u64) -> PathBuf {
        if !self.should_cache(src) || size == 0 {
            return src.to_path_buf();
        }
        if is_cached_on_disk(&self.dir, name, size) {
            return self.dir.join(name);
        }
        let (lock, cv) = &*self.state;
        let mut st = lock.lock().unwrap();
        if let Some((s, p)) = st.ready.get(name) {
            if *s == size && p.is_file() {
                return p.clone();
            }
        }
        if st.failed.get(name) == Some(&size) {
            return src.to_path_buf();
        }
        // 插隊到最前面（若背景還沒開始抓這支）
        if st.in_progress.as_deref() != Some(name) {
            st.queue.retain(|(n, _, _)| n != name);
            st.queue
                .push_front((name.to_string(), src.to_path_buf(), size));
            cv.notify_one();
        }
        let started = now_ms();
        let t = Instant::now();
        let mut logged = false;
        loop {
            if let Some((s, p)) = st.ready.get(name) {
                if *s == size && p.is_file() {
                    let secs = t.elapsed().as_secs_f64();
                    let p = p.clone();
                    drop(st);
                    if secs >= 0.5 {
                        let mb = size as f64 / (1024.0 * 1024.0);
                        self.shared.log(
                            app,
                            format!(
                                "已快取到本地：{name}（{mb:.0} MB，{secs:.1} 秒，{:.0} MB/s）",
                                mb / secs.max(0.01)
                            ),
                        );
                        self.shared.stages.lock().unwrap().push(StageInfo {
                            name: format!("快取到本地 {name}"),
                            started,
                            secs,
                        });
                        self.shared.publish(app);
                    }
                    return p;
                }
            }
            if st.failed.get(name) == Some(&size) || self.shared.stopped() || st.shutdown {
                drop(st);
                if !self.shared.stopped() {
                    self.shared.log(
                        app,
                        format!("★ {name} 無法快取到本地（空間不足或讀取異常），改為直讀網路磁碟"),
                    );
                }
                return src.to_path_buf();
            }
            if !logged && t.elapsed() >= Duration::from_secs(1) {
                logged = true;
                self.shared.log(app, format!("正在快取到本地：{name}"));
            }
            let (guard, _) = cv.wait_timeout(st, Duration::from_millis(200)).unwrap();
            st = guard;
        }
    }
}

impl Drop for MxfCache {
    fn drop(&mut self) {
        let (lock, cv) = &*self.state;
        lock.lock().unwrap().shutdown = true;
        cv.notify_all();
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

fn cache_meta_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.meta"))
}

fn is_cached_on_disk(dir: &Path, name: &str, size: u64) -> bool {
    let dst = dir.join(name);
    let ok_size = std::fs::metadata(&dst).is_ok_and(|m| m.is_file() && m.len() == size);
    let ok_meta = std::fs::read_to_string(cache_meta_path(dir, name))
        .ok()
        .is_some_and(|s| s.trim() == size.to_string());
    ok_size && ok_meta
}

/// 啟動時清掉上次中斷留下的 .part，以及非今天（或超過 24 小時）的舊母帶快取
fn cleanup_mxf_cache(dir: &Path, date_tag: &str) {
    let day = date_tag.trim();
    let max_age = Duration::from_secs(24 * 3600);
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        let name = e.file_name().to_string_lossy().to_string();
        if name.ends_with(".part") {
            let _ = std::fs::remove_file(&p);
            continue;
        }
        let stem = name.strip_suffix(".meta").unwrap_or(&name);
        let stale = if !day.is_empty() {
            !master_of_day(stem, day)
        } else {
            e.metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > max_age)
        };
        if stale {
            let _ = std::fs::remove_file(&p);
        }
    }
}

fn cache_worker_loop(dir: &Path, shared: &Shared, state: &(Mutex<CacheState>, Condvar)) {
    let (lock, cv) = state;
    loop {
        let item = {
            let mut st = lock.lock().unwrap();
            loop {
                if st.shutdown || shared.stopped() {
                    return;
                }
                if let Some(it) = st.queue.pop_front() {
                    st.in_progress = Some(it.0.clone());
                    break it;
                }
                st = cv.wait(st).unwrap();
            }
        };
        let (name, src, size) = item;
        let ok = if is_cached_on_disk(dir, &name, size) {
            Ok(dir.join(&name))
        } else {
            copy_mxf_to_cache(dir, &name, &src, size, shared)
        };
        let mut st = lock.lock().unwrap();
        st.in_progress = None;
        match ok {
            Ok(p) => {
                st.ready.insert(name, (size, p));
            }
            Err(()) => {
                if !shared.stopped() {
                    st.failed.insert(name, size);
                }
            }
        }
        cv.notify_all();
    }
}

fn copy_mxf_to_cache(
    dir: &Path,
    name: &str,
    src: &Path,
    size: u64,
    shared: &Shared,
) -> Result<PathBuf, ()> {
    if let Some(avail) = free_disk_bytes(dir) {
        if avail < size.saturating_add(MIN_CACHE_FREE_BYTES) {
            return Err(());
        }
    }
    let dst = dir.join(name);
    let tmp = dir.join(format!("{name}.part"));
    let _ = std::fs::remove_file(&tmp);
    let mut r = std::fs::File::open(src).map_err(|_| ())?;
    let mut w = std::fs::File::create(&tmp).map_err(|_| ())?;
    let mut buf = vec![0u8; CACHE_COPY_BUF];
    let mut copied = 0u64;
    loop {
        if shared.stopped() {
            drop(w);
            let _ = std::fs::remove_file(&tmp);
            return Err(());
        }
        let k = r.read(&mut buf).map_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })?;
        if k == 0 {
            break;
        }
        w.write_all(&buf[..k]).map_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })?;
        copied += k as u64;
    }
    w.flush().map_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })?;
    drop(w);
    if copied != size {
        let _ = std::fs::remove_file(&tmp);
        return Err(());
    }
    let _ = std::fs::remove_file(&dst);
    std::fs::rename(&tmp, &dst).map_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })?;
    let _ = std::fs::write(cache_meta_path(dir, name), size.to_string());
    Ok(dst)
}

// ───────────────────────── 監看 ─────────────────────────

/// 一個側錄檔的掃描結果
struct Scanned {
    name: String,
    path: PathBuf,
    size: u64,
    frames: Vec<FrameInfo>,
    /// 這個檔裡第幾格 → 標題條文字
    ocr: BTreeMap<usize, String>,
}

struct Watcher {
    app: AppHandle,
    shared: Arc<Shared>,
    cfg: AutocutConfig,
    ffmpeg: PathBuf,
    work: PathBuf,
    logo: image::GrayImage,
    stills: StillSet,
    stills_key: String,
    signature: String,
    titles: Titles,
    scanned: Vec<Scanned>,
    /// 最後一個檔：(大小, 從什麼時候開始沒變)
    sizes: HashMap<String, (u64, Instant)>,
    /// 段落開頭（未修準）→ Logo 轉場結束的格；None＝找不到
    refined: HashMap<usize, Option<usize>>,
    /// 掃描失敗的檔 → 當時的大小
    failed: HashMap<String, u64>,
    /// 規劃用的資料有沒有變（新掃好的檔、靜圖、文稿）
    dirty: bool,
    last_titles: String,
    /// 上次規劃時的壓 BAR 設定
    last_bars: HashMap<usize, Vec<Bar>>,
    /// 上次規劃時的手動遮罩設定
    last_manual: HashMap<usize, Vec<ManualMask>>,
    /// 上次規劃時「自動出片」有沒有開（監看中打開 → 重新規劃，完整的段送去出片）
    last_auto_render: bool,
    /// 「從幾點開始看」那一刻某段正在播、開頭不在讀到的檔裡：往前多讀幾個側錄檔（最多 MAX_LOOKBACK 個）
    lookback: usize,
    /// 「從幾點開始看」之前還有幾個側錄檔可以往前讀
    lookback_avail: usize,
    /// 這次列出來的檔已經往前讀了幾個（往前多讀要等真的讀到了才再往前，不然一輪裡會連加好幾次）
    lookback_listed: usize,
    last_since: Option<String>,
    /// 壓 BAR 時段的邊界窗口 (lo, hi, 進場?) → 對準的那一格（要解碼一小段，結果記起來）
    bar_edges: HashMap<(usize, usize, bool), usize>,
    /// AI 補判（沒設金鑰＝None）與判斷過的結果（存在 .autocut\ai.tsv，同一個地方不重複問）
    ai: Option<ai::Gemini>,
    ai_cache: HashMap<String, (bool, String)>,
    /// 某段因 AI 暫時性錯誤（503／限流）暫緩出片的開始時間（最多等 AI_HOLD_MAX）
    ai_hold_since: HashMap<usize, Instant>,
    /// 已等滿 AI_HOLD_MAX 並放行先出片的段落，避免下一輪立刻又被卡住
    ai_hold_released: HashSet<usize>,
    /// 下一次自動重試 503 失敗 AI 點位的時間
    ai_retry_at: Option<Instant>,
    /// 已經自動重新出片過的 (段, 判斷結果指紋)：同一個結果只自動重出一次
    rerendered: HashSet<(usize, String)>,
    /// 側錄接縫的聲音比對結果（存在 .autocut\seams.tsv）：「前檔|大小|後檔|大小」→ 結果
    seams: HashMap<String, Seam>,
    /// 上次規劃時每個檔結尾拿掉幾格（變了的話時間軸會移，之前對準的格數要重找）
    last_trims: Vec<usize>,
    /// 網路母帶（.mxf）本地單次快取與背景預抓
    mxf_cache: MxfCache,
}

impl Watcher {
    fn new(
        app: AppHandle,
        shared: Arc<Shared>,
        cfg: AutocutConfig,
        ffmpeg: PathBuf,
    ) -> Result<Watcher, String> {
        let logo = image::load_from_memory(include_bytes!("../assets/bumper_logo.png"))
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
        let ai_cache = ai::load_cache(&work.join("ai.tsv"));
        let seams = load_seams(&work.join("seams.tsv"));
        let mxf_cache = MxfCache::new(&work, &cfg.date_tag, shared.clone());
        Ok(Watcher {
            seams,
            last_trims: Vec::new(),
            mxf_cache,
            ai: key.map(|k| ai::Gemini::new(k, model, shared.stop.clone())),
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
            dirty: true,
            last_titles: String::new(),
            last_bars: HashMap::new(),
            last_manual: HashMap::new(),
            last_auto_render: true,
            lookback: 0,
            lookback_avail: 0,
            lookback_listed: 0,
            last_since: None,
            bar_edges: HashMap::new(),
            rerendered: HashSet::new(),
        })
    }

    fn log(&self, line: impl Into<String>) {
        self.shared.log(&self.app, line);
    }

    fn run(&mut self) -> Result<(), String> {
        self.log(format!("開始監看 {}", self.cfg.watch_dir));
        match &self.ai {
            Some(g) => self.log(format!(
                "AI 補判：開啟（{}，已判斷過 {} 處）",
                g.model,
                self.ai_cache.len()
            )),
            None => self.log("AI 補判：關閉（沒有設定金鑰）"),
        }
        while !self.shared.stopped() {
            // 停止時砍掉 ffmpeg 造成的錯誤不用報
            match self.poll().or_else(|e| {
                if self.shared.stopped() {
                    Ok(false)
                } else {
                    Err(e)
                }
            }) {
                // 整批模式：資料夾裡的檔都處理過就結束，出片佇列由呼叫端等它送完
                // 還要再規劃一輪（例如「從幾點開始看」要往前多讀檔）就先不結束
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
            // 每秒看一次要不要停
            let t = Instant::now();
            while t.elapsed() < POLL && !self.shared.stopped() {
                std::thread::sleep(Duration::from_millis(500));
            }
        }
        // 停止：還在錄製中（缺頭或尾）的段落標不完整
        for p in self.shared.plan.lock().unwrap().iter_mut() {
            if p.state == "recording" || p.state == "seeking" {
                p.state = "incomplete";
            }
        }
        self.write_report();
        self.log("已停止監看");
        Ok(())
    }

    /// 掃描資料夾一輪。回傳：資料夾裡的檔是不是都處理過了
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
                self.ai = key.map(|k| ai::Gemini::new(k, model, self.shared.stop.clone()));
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
        // 開始時間改了：往前多讀的檔重新算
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
        if !self.dirty && self.ai_retry_at.is_some_and(|t| Instant::now() >= t) {
            self.ai_retry_at = None;
            self.dirty = true;
        }
        // 出片途中判斷改了（例如手動遮罩先打時間、出片已經開始才選靜圖）：出好的是舊判斷 → 重新規劃，讓它自動重出。
        // 11/07 第 1 段 16:01：時間一打好就用自動挑的 BTS 靜圖開始出片，選了歌劇靜圖後成品還是 BTS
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
        let files = self.list_files()?;
        // 先把已經寫完的網路母帶送進背景預抓佇列：掃描／出片讀本地 NVMe 時，背景單線程循序抓下一個檔
        let ready_masters: Vec<(String, PathBuf, u64)> = files
            .iter()
            .enumerate()
            .filter(|(k, (name, path, size))| {
                is_master(path)
                    && (self.cfg.batch
                        || !wait_stable(k + 1 == files.len(), path)
                        || self.stable(name, path, *size))
            })
            .map(|(_, f)| f.clone())
            .collect();
        self.mxf_cache.prefetch(&ready_masters);
        // 依序處理錄完的檔；中間任何一個還沒錄完，後面的都等（時間軸要連續）
        let mut statuses: Vec<FileStatus> = Vec::new();
        let mut ready = true;
        for (k, (name, path, size)) in files.iter().enumerate() {
            if self.shared.stopped() {
                return Ok(false);
            }
            // 側錄照時間順序錄，前面的檔一定錄完了；母帶不照順序匯出（12/11 的 -1 比 -2、-3 晚 3 分鐘寫完，
            // 被當成錄完拿去掃而失敗），每個都要等大小穩定
            let finished = self.cfg.batch
                || !wait_stable(k + 1 == files.len(), path)
                || self.stable(name, path, *size);
            if !ready || !finished {
                ready = false;
                statuses.push(FileStatus {
                    name: name.clone(),
                    state: if finished { "waiting" } else { "recording" },
                    frames: 0,
                });
                continue;
            }
            // 掃描或 OCR 失敗過的檔不要每一輪重試（大小變了才再試）；時間軸斷在這裡
            if self.failed.get(name) == Some(size) {
                ready = false;
                statuses.push(FileStatus {
                    name: name.clone(),
                    state: "error",
                    frames: 0,
                });
                continue;
            }
            let have = self
                .scanned
                .get(k)
                .is_some_and(|s| &s.name == name && s.size == *size);
            if !have {
                self.scanned.truncate(k);
                *self.shared.files.lock().unwrap() = statuses
                    .iter()
                    .cloned()
                    .chain(std::iter::once(FileStatus {
                        name: name.clone(),
                        state: "scanning",
                        frames: 0,
                    }))
                    .collect();
                self.shared.publish(&self.app);
                let local_path = self.mxf_cache.get_or_fetch(&self.app, name, path, *size);
                match self.scan(name, &local_path, *size) {
                    Ok(s) => self.scanned.push(s),
                    // 最後一個檔其實還在錄（資料夾裡的大小沒即時更新，看起來像停了）：
                    // 不算錯，重新等它大小穩定再掃
                    Err(e)
                        if k + 1 == files.len()
                            && !self.cfg.batch
                            && !self.shared.stopped()
                            && still_recording_error(&e) =>
                    {
                        self.sizes.remove(name);
                        statuses.push(FileStatus {
                            name: name.clone(),
                            state: "recording",
                            frames: 0,
                        });
                        *self.shared.files.lock().unwrap() = statuses;
                        self.shared.publish(&self.app);
                        return Ok(false);
                    }
                    Err(e) => {
                        if !self.shared.stopped() {
                            self.failed.insert(name.clone(), *size);
                        }
                        *self.shared.files.lock().unwrap() = statuses
                            .iter()
                            .cloned()
                            .chain(std::iter::once(FileStatus {
                                name: name.clone(),
                                state: "error",
                                frames: 0,
                            }))
                            .collect();
                        return Err(format!("{name}：{e}"));
                    }
                }
                self.dirty = true;
            }
            statuses.push(FileStatus {
                name: name.clone(),
                state: "done",
                frames: self.scanned[k].frames.len(),
            });
            *self.shared.files.lock().unwrap() = statuses.clone();
            // 掃好一個就規劃一次，段落一完整就能出片，不用等後面的檔
            if self.dirty {
                self.replan();
            }
        }
        // 資料夾裡的檔變少（被搬走）→ 丟掉多的
        let done = statuses.iter().filter(|s| s.state == "done").count();
        if self.scanned.len() > done {
            self.scanned.truncate(done);
            self.dirty = true;
        }
        // 都處理過（失敗的也算，整批模式不會卡住）
        let all_done = statuses
            .iter()
            .all(|s| s.state == "done" || s.state == "error");
        *self.shared.files.lock().unwrap() = statuses;
        if self.dirty {
            self.replan();
        }
        self.shared.publish(&self.app);
        Ok(all_done)
    }

    /// 最後一個檔（或母帶）：大小連續穩定一段時間才算寫完（母帶 20 秒、側錄 60 秒）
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

    /// 側錄檔清單（依檔名裡的時間排序）：(檔名, 路徑, 大小)
    fn list_files(&mut self) -> Result<Vec<(String, PathBuf, u64)>, String> {
        // 播出母帶：關鍵22／關鍵23 和底下的日期資料夾裡、檔名有當天日期的 .mxf（舊的不會混進來）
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
                // .mxf：播出母帶（關鍵22／關鍵23 資料夾，一個檔一段、沒有廣告）
                let ok = Path::new(&name).extension().is_some_and(|x| {
                    x.eq_ignore_ascii_case("mp4") || x.eq_ignore_ascii_case("mxf")
                });
                ok.then(|| (name, e.path(), e.metadata().map_or(0, |m| m.len())))
            })
            .collect();
        // 有側錄檔名時間的只取那些（成品跟側錄放同一個資料夾也不會被當成側錄）；都沒有就全部依檔名
        if all.iter().any(|f| cache::name_timestamp(&f.0).is_some()) {
            all.retain(|f| cache::name_timestamp(&f.0).is_some());
            all.sort_by_key(|f| (cache::name_timestamp(&f.0), f.0.clone()));
            // 側錄資料夾是整天的頻道錄影：只看「幾點開始」之後的。
            // 填到分（21:50）：照舊只看檔名時間在這之後的檔；
            // 填到秒（21:55:40）：從含這一秒的那個檔開始看，檔裡這一秒之前的畫面在規劃時當成非節目（見 replan）
            // 那一刻有一段正在播、開頭在更早的檔：再往前多讀 lookback 個檔（見 replan）
            let start =
                |f: &(String, PathBuf, u64)| cache::name_timestamp(&f.0).and_then(|t| clock_of(&t));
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
        // 資料夾裡的＝每段都比；「第N段」子資料夾裡的＝只給第 N 段（顯示名稱帶「第N段/」）
        let mut files: Vec<(String, PathBuf, String)> = Vec::new();
        for (sub, p) in still_dirs(Path::new(&dir)).map_err(|e| format!("讀不到靜圖資料夾：{e}"))?
        {
            for p in still_files(&p) {
                let Ok(m) = std::fs::metadata(&p) else {
                    continue;
                };
                let mtime = m
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_millis());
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
        self.stills = set;
        // 只是搬到別段（簽名不變、不用重掃）也要重新規劃
        self.dirty = true;
        self.ai_hold_released.clear();
        if sig != self.signature {
            if !first {
                self.log("靜圖改過，重新掃描已掃過的檔（OCR 沿用）");
            }
            self.signature = sig;
            // 靜圖改了：每格跟每張靜圖的相似度都要重算，已掃過的檔全部重掃
            self.scanned.clear();
            self.refined.clear();
            self.dirty = true;
        }
        Ok(())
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

    // ───── 掃描一個檔 ─────

    fn cache_paths(&self, name: &str) -> (PathBuf, PathBuf) {
        (
            self.work.join(format!("{name}.cache")),
            self.work.join(format!("{name}.ocr.tsv")),
        )
    }

    fn scan(&mut self, name: &str, path: &Path, size: u64) -> Result<Scanned, String> {
        let (cache_path, ocr_path) = self.cache_paths(name);
        let ocr_cached = std::fs::read_to_string(&ocr_path)
            .ok()
            .map(|s| cache::decode_ocr(&s));
        // 快取能用就不掃
        if let (Ok(b), Some(ocr)) = (std::fs::read(&cache_path), ocr_cached.as_ref()) {
            match cache::decode(&b, size, &self.signature) {
                Ok(frames) => {
                    self.log(format!("{name}：沿用掃描快取（{} 格）", frames.len()));
                    return Ok(Scanned {
                        name: name.into(),
                        path: path.into(),
                        size,
                        frames,
                        ocr: ocr.clone(),
                    });
                }
                Err(why) => self.log(format!("{name}：快取不能沿用（{why}），重新掃描")),
            }
        }
        let ocr_dir = self.work.join(format!("{name}.ocr"));
        let want_ocr = ocr_cached.is_none();
        if want_ocr {
            let _ = std::fs::remove_dir_all(&ocr_dir);
            std::fs::create_dir_all(&ocr_dir).map_err(|e| e.to_string())?;
        }
        let frames = self.shared.stage(&self.app, &format!("掃描 {name}"), || {
            self.analyze(path, want_ocr.then_some(ocr_dir.as_path()))
        })?;
        if self.shared.stopped() {
            return Err("已停止".into());
        }
        let ocr = match ocr_cached {
            Some(o) => o,
            None => {
                let ocr = self
                    .shared
                    .stage(&self.app, &format!("OCR {name}"), || run_ocr(&ocr_dir))?;
                std::fs::write(&ocr_path, cache::encode_ocr(&ocr))
                    .map_err(|e| format!("寫不進 OCR 結果：{e}"))?;
                let _ = std::fs::remove_dir_all(&ocr_dir);
                ocr
            }
        };
        std::fs::write(
            &cache_path,
            cache::encode(size, &self.signature, self.stills.stills.len(), &frames),
        )
        .map_err(|e| format!("寫不進掃描快取：{e}"))?;
        Ok(Scanned {
            name: name.into(),
            path: path.into(),
            size,
            frames,
            ocr,
        })
    }

    /// 解碼一個側錄檔、逐格判斷。`ocr_dir` 有給就同時每 2 秒截一張標題條（bar_000000.png 起）
    fn analyze(&self, path: &Path, ocr_dir: Option<&Path>) -> Result<Vec<FrameInfo>, String> {
        let mut cmd = command(&self.ffmpeg);
        cmd.args(["-hide_banner", "-loglevel", "error", "-threads", "0", "-i"])
            .arg(path)
            .args([
                "-filter_complex",
                &keyword_title_core::autocut::scan_filter(ocr_dir.is_some()),
            ])
            .args([
                "-map", "[out]", "-an", "-f", "rawvideo", "-pix_fmt", "rgb24", "-",
            ]);
        if let Some(dir) = ocr_dir {
            cmd.args(["-map", "[ocr]", "-start_number", "0"])
                .arg(dir.join("bar_%06d.png"));
        }
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("無法執行 ffmpeg：{e}"))?;
        let mut out = child.stdout.take().unwrap();
        let err_tail = collect_stderr(child.stderr.take().unwrap());
        *self.shared.scan_child.lock().unwrap() = Some(child);
        let threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        let batch = threads * 8;
        let mut frames: Vec<FrameInfo> = Vec::new();
        // 檔與檔交界的第一格沒有前一格可比，cut_diff 記 0（實測交界不在鏡頭切換上）
        let mut prev: Option<image::GrayImage> = None;
        let stills = &self.stills;
        // 獨立讀取執行緒搭配有界通道：ffmpeg 解碼與 Rust 判斷重疊執行，不再等判斷完才繼續讀
        let (tx, rx) = mpsc::sync_channel::<Vec<Vec<u8>>>(2);
        let reader = std::thread::spawn(move || loop {
            let mut bufs: Vec<Vec<u8>> = Vec::with_capacity(batch);
            while bufs.len() < batch {
                let mut b = vec![0u8; CANVAS_BYTES];
                if out.read_exact(&mut b).is_err() {
                    break;
                }
                bufs.push(b);
            }
            if bufs.is_empty() {
                break;
            }
            let eof = bufs.len() < batch;
            if tx.send(bufs).is_err() || eof {
                break;
            }
        });
        for bufs in rx {
            if self.shared.stopped() {
                break;
            }
            let chunk = bufs.len().div_ceil(threads);
            let results: Vec<(FrameInfo, image::GrayImage)> = std::thread::scope(|sc| {
                let hs: Vec<_> = bufs
                    .chunks(chunk)
                    .map(|part| {
                        sc.spawn(|| {
                            part.iter()
                                .map(|b| frame::judge(b, stills))
                                .collect::<Vec<_>>()
                        })
                    })
                    .collect();
                hs.into_iter().flat_map(|h| h.join().unwrap()).collect()
            });
            for (mut info, whole) in results {
                info.cut_diff = prev
                    .as_ref()
                    .map(|p| frame::frame_diff(p, &whole))
                    .unwrap_or(0.0);
                prev = Some(whole);
                frames.push(info);
            }
            if self.shared.stopped() {
                break;
            }
        }
        drop(reader);
        let status = self
            .shared
            .scan_child
            .lock()
            .unwrap()
            .take()
            .map(|mut c| c.wait());
        if self.shared.stopped() {
            return Err("已停止".into());
        }
        let ok = matches!(status, Some(Ok(s)) if s.success());
        if !ok && frames.is_empty() {
            return Err(format!("掃描失敗：{}", err_tail.join().unwrap_or_default()));
        }
        Ok(frames)
    }

    // ───── 規劃 ─────

    /// 所有已掃好的檔接成一條時間軸，規劃段落與遮罩，更新狀態、把完整的段落送去出片
    fn replan(&mut self) {
        self.dirty = false;
        let t = Instant::now();
        let started = now_ms();
        let mut frames: Vec<FrameInfo> = Vec::new();
        let mut ocr: BTreeMap<usize, String> = BTreeMap::new();
        let mut files: Vec<(PathBuf, f64, f64)> = Vec::new();
        // 「從幾點開始看」那一刻在時間軸上的哪一格（在讀到的檔裡才有）
        let mut since_at: Option<usize> = None;
        // 接縫：下一檔開頭重複了前一檔最後一秒多 → 前一檔結尾拿掉那幾格（兩份一模一樣，拿哪份都一樣；
        // 拿前一檔的，後面每個檔的「檔內時間＝時間軸−檔開頭」照舊成立，出片、截圖都不用改）
        let mut log = String::new();
        let seams: Vec<Option<Seam>> = (0..self.scanned.len().saturating_sub(1))
            .map(|i| self.seam(i))
            .collect();
        let trims: Vec<usize> = (0..self.scanned.len())
            .map(|i| {
                seams
                    .get(i)
                    .copied()
                    .flatten()
                    .map_or(0, |s| s.trim_frames())
            })
            .collect();
        if trims.iter().zip(&self.last_trims).any(|(a, b)| a != b)
            || trims.iter().skip(self.last_trims.len()).any(|&t| t > 0)
        {
            // 時間軸移了：之前對準的 Logo 轉場、BAR 邊界都要重找
            self.refined.clear();
            self.bar_edges.clear();
        }
        self.last_trims = trims.clone();
        for (s, &trim) in self.scanned.iter().zip(&trims) {
            let off = frames.len();
            let keep = s.frames.len().saturating_sub(trim);
            // 每 2 秒一張：第 k 張＝這個檔第 2k 秒
            ocr.extend(
                s.ocr
                    .iter()
                    .map(|(k, text)| (((*k * 2) as f64 * FPS) as usize, text))
                    .filter(|(f, _)| *f < keep)
                    .map(|(f, text)| (off + f, text.clone())),
            );
            // 整體時間軸＝各檔格數依序相加（不用秒數相加，每檔是 17,984 格＝600.066 秒）
            files.push((s.path.clone(), secs(off), secs(keep)));
            frames.extend(s.frames[..keep].iter().cloned());
            if let (Some((since, _)), Some(start)) = (
                since_clock(self.cfg.since.as_deref()),
                cache::name_timestamp(&s.name).and_then(|t| clock_of(&t)),
            ) {
                let cut = (((since.saturating_sub(start)) as f64) * FPS).round() as usize;
                if since >= start && cut < keep {
                    since_at = Some(off + cut);
                }
            }
        }
        // 「從幾點開始看」：那一刻之前已經播完的不看（11/09 開場提要在 21:51，填 21:55:40 就避開）；
        // 那一刻正在播的那一段要從它真正的開頭算（填 2300 時第 4 段 22:55 就開始了），開頭不在讀到的檔裡就往前多讀檔。
        // 時間＝檔名時間＋檔內秒數，誤差約檔名的一兩秒
        let fps = FPS as usize;
        let mut window_start = 0usize;
        if let Some(tc) = since_at.filter(|&t| t > 0) {
            let w = &frames[tc.saturating_sub(2 * fps)..tc];
            let on_air = !w.is_empty() && w.iter().filter(|f| f.program).count() * 2 >= w.len();
            let mut r = tc;
            if on_air {
                // 往前走到連續 5 秒以上沒有標題條（廣告、轉場）為止；走到時間軸開頭都還在播＝開頭在更早的檔
                let (mut i, mut gap) = (tc, 0usize);
                while i > 0 {
                    i -= 1;
                    if frames[i].program {
                        r = i;
                        gap = 0;
                    } else {
                        gap += 1;
                        if gap >= 5 * fps {
                            break;
                        }
                    }
                }
                if i == 0 && gap < 5 * fps {
                    r = 0;
                }
            }
            frames[..r].iter_mut().for_each(|f| f.program = false);
            window_start = r;
            if let Some((since, _)) = since_clock(self.cfg.since.as_deref()) {
                log.push_str(&format!(
                    "  從 {:02}:{:02}:{:02} 開始看：之前已經播完的不看{}\n",
                    since / 3600,
                    since / 60 % 60,
                    since % 60,
                    if on_air {
                        "；那一刻正在播的那段從它的開頭算"
                    } else {
                        ""
                    }
                ));
            }
        }
        log.push_str(&self.seam_report(&seams));
        let masters = !self.scanned.is_empty() && self.scanned.iter().all(|s| is_master(&s.path));
        let mut segs = plan::plan_segments_with(&frames, &ocr, &self.titles, masters, &mut log);
        // 有一段在讀到的範圍一開頭就已經在播（開頭在更早的檔）：往前多讀一個檔，下一輪再規劃
        // 這段在畫面上顯示「往前找開頭」，不是「不完整」（還有救，只是要多等一輪）
        let mut seeking: Option<usize> = None;
        if since_clock(self.cfg.since.as_deref()).is_some() {
            if let Some(seg) = segs
                .iter()
                .find(|s| !s.start_ok && s.start() <= window_start + 3 * fps)
            {
                if self.lookback != self.lookback_listed {
                    // 已經決定往前多讀了，下一輪列檔才會讀到：先不動
                    self.dirty = true;
                    seeking = Some(seg.n);
                    log.push_str(&format!(
                        "  第 {} 段：等往前多讀的側錄檔讀進來找開頭\n",
                        seg.n
                    ));
                } else if self.lookback < self.lookback_avail.min(MAX_LOOKBACK) {
                    self.lookback += 1;
                    self.dirty = true;
                    seeking = Some(seg.n);
                    log.push_str(&format!("  第 {} 段在「從幾點開始看」之前就開始了：往前多讀一個側錄檔找開頭（往前 {} 個）\n", seg.n, self.lookback));
                } else {
                    log.push_str(&format!("    ★ 第 {} 段在「從幾點開始看」之前就開始了，往前找不到開頭，不完整、不出片\n", seg.n));
                }
            }
        }
        // 最後一段沒收黑、也等不到錄滿 8 分鐘：看側錄的時鐘（檔名開始時間＋檔案長度）
        let clock = self.scanned.last().and_then(|s| {
            let t = cache::name_timestamp(&s.name)?;
            let n = |r: std::ops::Range<usize>| t[r].parse::<u32>().ok();
            Some((n(8..10)? * 3600 + n(10..12)? * 60 + n(12..14)?) as f64 + secs(s.frames.len()))
        });
        if let (Some(cutoff), Some(end), Some(last)) = (
            self.cfg.end_cutoff.as_deref().and_then(plan::parse_clock),
            clock,
            self.titles.keys().max().copied(),
        ) {
            if let Some(seg) = segs
                .iter_mut()
                .find(|s| s.n == last && s.start_ok && !s.end_ok)
            {
                if plan::clock_end_ok(&frames, seg.end(), end, cutoff) {
                    seg.end_ok = true;
                    log.push_str(&format!(
                        "    → 第 {last} 段（最後一段）：側錄已過 {}，節目沒回來，算結束
",
                        self.cfg.end_cutoff.as_deref().unwrap_or("").trim()
                    ));
                }
            }
        }
        // 母帶的最後一段：母帶播完不會收黑、後面也不會再錄 8 分鐘。結尾接著 5 秒以上片尾（非節目）、
        // 而且已經 MASTER_SETTLE 沒有新的母帶進來，就算結束。要等：12/10 第 7 段拆成兩個檔，
        // 前半那個檔結尾也有片尾（文稿最後的標題也不一定會上標題條，不能靠標題判斷）
        let masters = !self.scanned.is_empty() && self.scanned.iter().all(|s| is_master(&s.path));
        if let (true, Some(last)) = (masters, self.titles.keys().max().copied()) {
            let need = (5.0 * FPS) as usize;
            // 資料夾裡這天所有的母帶都掃好了（整批模式也是一個一個掃、掃一個規劃一次：12/10 只掃到 03
            // 就把半段第 7 段送去出片），而且都超過 MASTER_SETTLE 沒動（整批模式不用等）
            let all = master_files(Path::new(&self.cfg.watch_dir), self.cfg.date_tag.trim());
            let settled = all
                .iter()
                .all(|(name, _, _)| self.scanned.iter().any(|s| &s.name == name))
                && (self.cfg.batch
                    || all.iter().all(|(_, p, _)| {
                        std::fs::metadata(p)
                            .and_then(|m| m.modified())
                            .ok()
                            .and_then(|t| t.elapsed().ok())
                            .is_some_and(|age| age >= MASTER_SETTLE)
                    }));
            if let Some(seg) = segs
                .iter_mut()
                .find(|s| s.n == last && s.start_ok && !s.end_ok)
            {
                let e = seg.end();
                let tail = frames.get(e..e + need).unwrap_or(&[]);
                let nonprog = tail.iter().filter(|f| !f.program).count() as f32;
                if tail.len() == need && nonprog >= need as f32 * plan::EDGE_NONPROGRAM {
                    if settled {
                        seg.end_ok = true;
                        log.push_str(&format!(
                            "    → 第 {last} 段（最後一段）：母帶結尾接著片尾、{} 分鐘沒有新的母帶，算結束\n",
                            MASTER_SETTLE.as_secs() / 60
                        ));
                    } else {
                        // 沒有新檔也要再規劃一次，時間到了才會變完整
                        self.dirty = true;
                        log.push_str(&format!(
                            "    → 第 {last} 段（最後一段）：母帶結尾接著片尾，再等 {} 分鐘看還有沒有後半段\n",
                            MASTER_SETTLE.as_secs() / 60
                        ));
                    }
                }
            }
        }
        // 完整的段落：開頭對到 Logo 轉場結束那一格（要解碼一小段，結果記起來）
        // 最後一段廣告後接回來的那一片也一樣要對
        for seg in segs.iter_mut().filter(|s| s.complete()) {
            let after_break: Vec<usize> = (0..seg.pieces.len())
                .filter(|&p| plan::piece_after_break(seg, p))
                .collect();
            for p in after_break {
                let s = seg.pieces[p].0;
                let what = if p == 0 { "開頭" } else { "廣告後接回" };
                let k = match self.refined.get(&s) {
                    Some(k) => *k,
                    None => {
                        let k = self.refine_start(&files, s);
                        self.refined.insert(s, k);
                        k
                    }
                };
                match k {
                    Some(s2) => {
                        let s2 = s2 + START_DELAY;
                        log.push_str(&format!(
                            "  第 {} 段{what}：{} → {}（Logo 轉場結束）\n",
                            seg.n,
                            tc(secs(s)),
                            tc(secs(s2))
                        ));
                        seg.pieces[p].0 = s2;
                    }
                    None => log.push_str(&format!(
                        "  第 {} 段{what}：找不到 Logo 轉場，維持 {}\n",
                        seg.n,
                        tc(secs(s))
                    )),
                }
            }
        }
        let mut planned: Vec<(Segment, Vec<MaskSeg>)> = segs
            .into_iter()
            .map(|s| {
                let m = if s.complete() {
                    plan::segment_masks(&frames, &self.stills, &s)
                } else {
                    Vec::new()
                };
                (s, m)
            })
            .collect();
        // 別段的素材在這段重播：那一段子資料夾的靜圖這段也拿來比（plan::for_segment 裡套用，這裡只寫報告）
        for (seg, _) in planned.iter().filter(|(s, _)| s.complete()) {
            for (m, k, at, sim) in plan::reused_segments(&frames, &self.stills, seg) {
                log.push_str(&format!(
                    "  第 {} 段重播了第 {m} 段的素材（{} 在側錄 {} 相似 {sim:.2}、來源字也對得上）→ 第 {m} 段的靜圖這段也拿來比\n",
                    seg.n,
                    self.stills.stills[k].name,
                    tc(secs(at))
                ));
            }
        }
        // AI 補判：規則沒把握的地方截右上角來源字給 Gemini 看（判斷過的存起來，不重複問）
        let mut held_segs: HashSet<usize> = HashSet::new();
        if self.ai.is_some() {
            let mut asked = 0usize;
            let mut transient_fails: HashMap<usize, usize> = HashMap::new();
            let t_ai = (now_ms(), Instant::now());
            for (seg, masks) in planned.iter_mut().filter(|(s, _)| s.complete()) {
                if self.shared.stopped() {
                    break;
                }
                // AI 接上一段後，新的相鄰鏡頭／空檔要再問，一直問到遮罩不再變（11/06 第 1 段 12:47：
                // 接上 12:41–12:47 那個鏡頭後，緊接的 12:47–12:59 還是水電爸爸，以前只問一輪就露出來）
                let mut seen: std::collections::HashSet<(usize, usize, u8)> =
                    std::collections::HashSet::new();
                for _round in 0..20 {
                    if self.shared.stopped() {
                        break;
                    }
                    let key = |c: &plan::AiCandidate| (c.start, c.end, c.kind as u8);
                    let cands: Vec<plan::AiCandidate> =
                        plan::ai_candidates(&frames, &self.stills, seg, masks)
                            .into_iter()
                            .filter(|c| !seen.contains(&key(c)))
                            .collect();
                    if cands.is_empty() {
                        break;
                    }
                    seen.extend(cands.iter().map(key));
                    let before = masks.iter().map(|m| (m.start, m.end)).collect::<Vec<_>>();
                    // 本節目棚內的樣本：這段開頭 Logo 轉場後 1.5 秒（一定是棚內），給 AI 分辨「我們的棚」和別的節目的棚
                    let studio = seg.pieces.first().map(|p| p.0 + (1.5 * FPS) as usize);
                    let answers = self.ai_decide_many(&files, &cands, studio);
                    for (c, a) in cands.iter().zip(answers) {
                        let (same, note, fresh) = match a {
                            Ok(x) => x,
                            Err(e) => {
                                if ai::is_transient_error(&e) {
                                    *transient_fails.entry(seg.n).or_default() += 1;
                                }
                                log.push_str(&format!(
                                    "  ★ AI 補判失敗（第 {} 段 側錄 {}）：{e}\n",
                                    seg.n,
                                    tc(secs(c.start))
                                ));
                                continue;
                            }
                        };
                        asked += fresh as usize;
                        let kind = match c.kind {
                            plan::AiKind::Gap => "空檔",
                            plan::AiKind::Weak => "灰色地帶",
                            plan::AiKind::Scene => "相鄰鏡頭",
                        };
                        log.push_str(&format!(
                            "  AI：第 {} 段 側錄 {} – {}（{kind}）→ {}｜{note}\n",
                            seg.n,
                            tc(secs(c.start)),
                            tc(secs(c.end)),
                            if same {
                                "同一個來源，遮"
                            } else {
                                "不同，不遮"
                            }
                        ));
                        if same {
                            plan::apply_ai(&frames, masks, c);
                        }
                    }
                    if masks.iter().map(|m| (m.start, m.end)).collect::<Vec<_>>() == before {
                        break;
                    }
                }
            }
            if asked > 0 {
                self.shared.stages.lock().unwrap().push(StageInfo {
                    name: format!("AI 補判（問了 {asked} 處）"),
                    started: t_ai.0,
                    secs: t_ai.1.elapsed().as_secs_f64(),
                });
            }
            // 若某段仍有暫時性 503／限流失敗，先單獨暫緩此段出片（上限 AI_HOLD_MAX），不影響其他段
            if !self.shared.stopped() {
                for (seg, _) in planned.iter().filter(|(s, _)| s.complete()) {
                    let fails = transient_fails.get(&seg.n).copied().unwrap_or(0);
                    if fails == 0 {
                        if self.ai_hold_since.remove(&seg.n).is_some() {
                            self.log(format!("第 {} 段 AI 補判全部完成，恢復出片", seg.n));
                        }
                        self.ai_hold_released.remove(&seg.n);
                    } else if !self.cfg.batch && !self.ai_hold_released.contains(&seg.n) {
                        let since = *self.ai_hold_since.entry(seg.n).or_insert_with(Instant::now);
                        let waited = since.elapsed();
                        if waited < AI_HOLD_MAX {
                            held_segs.insert(seg.n);
                            let msg = format!(
                                "第 {} 段有 {fails} 處 AI 暫時失敗（503／限流），暫緩此段出片等待重試（已等 {} 秒／上限 {} 分鐘）",
                                seg.n,
                                waited.as_secs(),
                                AI_HOLD_MAX.as_secs() / 60
                            );
                            log.push_str(&format!("  {msg}\n"));
                            self.log(msg);
                        } else {
                            self.ai_hold_since.remove(&seg.n);
                            self.ai_hold_released.insert(seg.n);
                            let msg = format!(
                                "★ 第 {} 段等待 AI 503／限流重試已滿 {} 分鐘（仍有 {fails} 處未完成），先照現有結果出片",
                                seg.n,
                                AI_HOLD_MAX.as_secs() / 60
                            );
                            log.push_str(&format!("  {msg}\n"));
                            self.log(msg);
                        }
                    }
                }
                self.ai_retry_at =
                    (!held_segs.is_empty()).then(|| Instant::now() + AI_HOLD_RETRY_GAP);
            }
        } else {
            self.ai_hold_since.clear();
            self.ai_hold_released.clear();
            self.ai_retry_at = None;
        }
        // 手動遮罩：最後套上，一定遮（蓋過自動判斷的）
        let mut manual_out: HashMap<usize, Vec<Vec<(f64, f64, String)>>> = HashMap::new();
        for (seg, masks) in planned.iter_mut().filter(|(s, _)| s.complete()) {
            let specs = self.last_manual.get(&seg.n).cloned().unwrap_or_default();
            let mut per = Vec::new();
            for spec in &specs {
                let mut chosen = Vec::new();
                for p in spec.paths() {
                    // 同一張圖自動做的另一種版型（小框圖拉成滿版、滿版圖縮進小框）也算選了：
                    // 12/02 第 4 段只有雙框截圖，滿版那幾秒要用拉大的版本
                    let found: Vec<usize> = self
                        .stills
                        .stills
                        .iter()
                        .enumerate()
                        .filter(|(_, s)| Path::new(&s.path) == Path::new(&p))
                        .map(|(k, _)| k)
                        .collect();
                    match found.is_empty() {
                        false => chosen.extend(found),
                        true => log.push_str(&format!(
                            "  ★ 第 {} 段手動遮罩：靜圖資料夾裡找不到 {p}，不用這張\n",
                            seg.n
                        )),
                    }
                }
                // 結束時間超過這段長度（多抓了幾秒）＝遮到段尾，不要整個丟掉
                let seg_end = seg.pieces.last().map(|p| p.1);
                let ranges: Vec<(usize, usize)> = spec
                    .ranges
                    .iter()
                    .filter_map(|&(a, b)| {
                        Some((
                            in_frame(&seg.pieces, a)?,
                            in_frame(&seg.pieces, b).or(seg_end)?,
                        ))
                    })
                    .filter(|(a, b)| b > a)
                    .collect();
                let mut shown = Vec::new();
                // 跳過棚內：先切成鏡頭問 AI，只留外部素材的鏡頭（相鄰的接起來）
                let mut ranges = clip_to_pieces(&seg.pieces, &ranges);
                if spec.skip_studio {
                    let studio = seg.pieces.first().map(|p| p.0 + (1.5 * FPS) as usize);
                    let mut keep: Vec<(usize, usize)> = Vec::new();
                    for (a, b) in ranges {
                        let shots = plan::manual_shots(&frames, a, b);
                        let verdicts = self.ai_classify_shots(&files, &shots, studio, &chosen);
                        for ((s, e, l), (ext, why)) in shots.iter().zip(verdicts) {
                            let what = match ext {
                                Some(true) => "遮（外部素材）",
                                Some(false) => "不遮（本節目棚內／圖卡）",
                                None => "不遮（不確定）",
                            };
                            log.push_str(&format!(
                                "  第 {} 段手動遮罩（跳過棚內）：成品 {} – {} {} {what}｜{why}\n",
                                seg.n,
                                tc(out_time(&seg.pieces, *s)),
                                tc(out_time(&seg.pieces, *e)),
                                l.zh()
                            ));
                            if ext == Some(true) {
                                match keep.last_mut() {
                                    Some(k) if k.1 == *s => k.1 = *e,
                                    _ => keep.push((*s, *e)),
                                }
                            } else {
                                // 畫面上要寫「AI 看是棚內，沒遮」，不是「時段不在這段裡」
                                let at = (out_time(&seg.pieces, *s), out_time(&seg.pieces, *e));
                                match shown.last_mut() {
                                    Some((_, b, name))
                                        if name == MANUAL_SKIPPED_STUDIO && *b == at.0 =>
                                    {
                                        *b = at.1
                                    }
                                    _ => {
                                        shown.push((at.0, at.1, MANUAL_SKIPPED_STUDIO.to_string()))
                                    }
                                }
                            }
                        }
                    }
                    ranges = keep;
                }
                for (a, b) in ranges {
                    let parts = plan::manual_plan(&frames, &self.stills, seg, a, b, &chosen, masks);
                    for &(s, e, k, _) in &parts {
                        if k.is_none() {
                            log.push_str(&format!(
                                "  ★ 第 {} 段手動遮罩：成品 {} – {} 沒選這種版型的靜圖、畫面也沒有夠像的，不遮（請選靜圖）\n",
                                seg.n,
                                tc(out_time(&seg.pieces, s)),
                                tc(out_time(&seg.pieces, e))
                            ));
                            // 名字空白＝這幾秒沒遮（畫面上提醒選圖）
                            shown.push((
                                out_time(&seg.pieces, s),
                                out_time(&seg.pieces, e),
                                String::new(),
                            ));
                        }
                    }
                    for (s, e, k, guess) in parts
                        .into_iter()
                        .filter_map(|(s, e, k, g)| Some((s, e, k?, g)))
                    {
                        let st = &self.stills.stills[k];
                        plan::apply_manual(masks, s, e, k, st.layout);
                        // 沒有夠像、來源字也對不上、附近也沒遮罩：用最像的那張，提醒使用者確認
                        let warn = if guess {
                            "｜不太像，請確認"
                        } else {
                            ""
                        };
                        log.push_str(&format!(
                            "  {}第 {} 段手動遮罩：成品 {} – {}（側錄 {} – {}）{}用 {}{warn}\n",
                            if guess { "★ " } else { "" },
                            seg.n,
                            tc(out_time(&seg.pieces, s)),
                            tc(out_time(&seg.pieces, e)),
                            tc(secs(s)),
                            tc(secs(e)),
                            st.layout.zh(),
                            st.name
                        ));
                        shown.push((
                            out_time(&seg.pieces, s),
                            out_time(&seg.pieces, e),
                            format!("{}{warn}", st.name),
                        ));
                    }
                }
                per.push(shown);
            }
            manual_out.insert(seg.n, per);
        }

        // 段落狀態：文稿有的每一段都列出來
        let only = self.cfg.only.clone();
        let wanted = |n: usize| only.as_ref().is_none_or(|o| o.contains(&n));
        let mut ns: Vec<usize> = self.titles.keys().copied().collect();
        ns.extend(
            planned
                .iter()
                .map(|(s, _)| s.n)
                .filter(|n| !self.titles.contains_key(n)),
        );
        ns.sort();
        let total = frames.len();
        let mut plan_segs = Vec::new();
        for n in ns {
            let Some((seg, masks)) = planned.iter().find(|(s, _)| s.n == n) else {
                plan_segs.push(PlanSeg {
                    n,
                    state: "waiting",
                    rec_start: None,
                    rec_end: None,
                    recorded: 0.0,
                    masks: 0,
                    job: None,
                    bars: Vec::new(),
                    manual: Vec::new(),
                });
                continue;
            };
            let state = if !seg.start_ok && seeking == Some(n) {
                "seeking"
            } else if !seg.start_ok {
                "incomplete"
            } else if seg.complete() {
                "complete"
            } else {
                "recording"
            };
            let job = (seg.complete() && wanted(n)).then(|| self.job(seg, masks, &files, &ocr));
            // 畫面列出每個 BAR 實際要蓋的時段（段內秒數）
            let bars = job.as_ref().map_or_else(Vec::new, |j| {
                j.bars
                    .iter()
                    .map(|(_, rs)| {
                        rs.iter()
                            .map(|&(a, b)| (out_time(&j.pieces, a), out_time(&j.pieces, b)))
                            .collect()
                    })
                    .collect()
            });
            plan_segs.push(PlanSeg {
                n,
                state,
                rec_start: Some(secs(seg.start())),
                rec_end: seg.end_ok.then(|| secs(seg.end())),
                recorded: if seg.end_ok {
                    seg.duration()
                } else {
                    secs(total.saturating_sub(seg.start()))
                },
                masks: masks.len(),
                job,
                bars,
                manual: manual_out.remove(&n).unwrap_or_default(),
            });
        }
        // 送去出片：完整、還沒出過的段落。之前出過（工具重開）且判斷一樣就直接算完成。
        // 出過但判斷變了（開播後才加入、搬移靜圖等）→ 自動重新出片：10/28 第 3 段電工的靜圖在段落出好後才加，
        // 只標「靜圖已更新」等人按，結果成品沒遮到
        let mut to_send = Vec::new();
        {
            let mut renders = self.shared.renders.lock().unwrap();
            for p in &plan_segs {
                let Some(job) = &p.job else { continue };
                if held_segs.contains(&p.n) {
                    continue;
                }
                let done_fp = match renders.get(&p.n) {
                    Some(Render::Done { fingerprint, .. }) => Some(fingerprint.clone()),
                    Some(_) => continue, // 排隊中、出片中、失敗（失敗要人按重新出片）
                    None => done_marker(job),
                };
                let done = |fp: String| Render::Done {
                    output: job.out.display().to_string(),
                    fingerprint: fp,
                };
                if done_fp.as_deref() == Some(job.fingerprint.as_str()) {
                    renders.insert(p.n, done(job.fingerprint.clone()));
                    continue;
                }
                if !self.shared.auto_render.load(Ordering::SeqCst) {
                    if let Some(fp) = done_fp {
                        renders.insert(p.n, done(fp));
                    }
                    continue;
                }
                if let Some(fp) = done_fp {
                    // 同一個判斷結果只自動重出一次，判斷來回變的時候不會一直重出
                    if !self.rerendered.insert((p.n, job.fingerprint.clone())) {
                        renders.insert(p.n, done(fp));
                        continue;
                    }
                    self.log(format!("第 {} 段的靜圖或判斷結果改了，自動重新出片", p.n));
                }
                renders.insert(p.n, Render::Queued);
                to_send.push(job.clone());
            }
        }
        let ns: Vec<usize> = plan_segs.iter().map(|p| p.n).collect();
        *self.shared.plan.lock().unwrap() = plan_segs;
        self.shared.stages.lock().unwrap().push(StageInfo {
            name: "規劃段落與遮罩".into(),
            started,
            secs: t.elapsed().as_secs_f64(),
        });
        if let Some(tx) = self.shared.jobs.lock().unwrap().as_ref() {
            for job in to_send {
                self.log(format!("第 {} 段完整，送去出片", job.n));
                let _ = tx.send(Job::Segment(job));
            }
        }
        // 工具重開時之前出好的正片：該串接的補串（串過且設定一樣的直接算完成）
        for n in ns {
            self.shared.queue_chain(n, false);
        }

        // 報告
        let mut r = self.stills.report();
        r.push_str(&format!("\n== 文稿：{} 段 ==\n", self.titles.len()));
        for (n, l) in &self.titles {
            r.push_str(&format!("  第 {n} 段：{} 行標題\n", l.len()));
        }
        r.push_str(&log);
        let mut segs_report =
            plan::report_segments(&planned, &self.stills, self.cfg.rotate_secs.unwrap_or(0.0));
        if let Some(n) = seeking {
            // 往前多讀檔還在進行：不是壞掉，跟畫面上的「往前找開頭」一致
            segs_report = segs_report.replace(
                &format!("第 {n} 段（不完整，不輸出）"),
                &format!("第 {n} 段（往前找開頭中，先不出）"),
            );
        }
        r.push_str(&segs_report);
        if !self.stills.stills.is_empty() && !frames.is_empty() {
            r.push_str(&plan::report_coverage(&frames, &planned, &self.stills));
        }
        if let Some(gt) = self
            .cfg
            .gt
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
        {
            r.push_str(&plan::report_gt(
                &gt,
                &planned.iter().map(|(s, _)| s.clone()).collect::<Vec<_>>(),
            ));
        }
        r.push_str(&format!(
            "\n側錄 {} 個檔、{}\n",
            self.scanned.len(),
            tc(secs(total))
        ));
        *self.shared.report.lock().unwrap() = r;
        self.write_report();
        self.shared.publish(&self.app);
    }

    fn write_report(&self) {
        self.shared.write_report_file(&self.cfg.output_dir);
    }

    /// 第 i 個和第 i+1 個檔的接縫：下一檔開頭有沒有重複上一檔結尾（聲音比對，結果記起來）。取不到聲音＝None
    fn seam(&mut self, i: usize) -> Option<Seam> {
        let (a, b) = (&self.scanned[i], &self.scanned[i + 1]);
        // 播出母帶（.mxf）是 EDIUS 匯出的獨立段落，不像電視側錄會有重疊 1 秒的切檔接縫，直接視為乾淨接縫
        if is_master(&a.path) && is_master(&b.path) {
            return Some(Seam::Clean { best: 0.0 });
        }
        let key = format!("{}|{}|{}|{}", a.name, a.size, b.name, b.size);
        if let Some(s) = self.seams.get(&key) {
            return Some(*s);
        }
        let tail = seam_audio(&self.ffmpeg, &a.path, true);
        let head = seam_audio(&self.ffmpeg, &b.path, false);
        let (tail, head) = match (tail, head) {
            (Ok(t), Ok(h)) => (t, h),
            (Err(e), _) | (_, Err(e)) => {
                self.log(format!(
                    "★ 接縫 {} → {}：取不到聲音（{e}），不檢查",
                    a.name, b.name
                ));
                return None;
            }
        };
        let mut s = seam::overlap(&tail, &head);
        // 聲音說重複 → 畫面再確認，格數以畫面為準
        if let Seam::Overlap { score, .. } = s {
            let guess = s.trim_frames();
            let n = guess + seam::VIDEO_SLACK + 2;
            let k = match (
                seam_frames(&self.ffmpeg, &a.path, true, n),
                seam_frames(&self.ffmpeg, &b.path, false, n),
            ) {
                (Ok(t), Ok(h)) => seam::video_overlap(&t, &h, guess),
                _ => None,
            };
            s = match k {
                Some(k) => {
                    self.log(format!(
                        "接縫 {} → {}：開頭重複了前一檔最後 {k} 格（{:.2} 秒），拿掉",
                        a.name,
                        b.name,
                        secs(k)
                    ));
                    Seam::Overlap {
                        secs: secs(k),
                        score,
                    }
                }
                None => {
                    self.log(format!(
                        "接縫 {} → {}：聲音像重複（{score:.2}）但畫面不像，不拿掉",
                        a.name, b.name
                    ));
                    Seam::Clean { best: score }
                }
            };
        } else if s == Seam::Silent {
            // 開頭沒聲音：只看畫面（靜止畫面判斷不了就維持「比不出來」）；score 記 0＝只靠畫面
            let n = seam::VIDEO_ONLY_MAX;
            if let (Ok(t), Ok(h)) = (
                seam_frames(&self.ffmpeg, &a.path, true, n),
                seam_frames(&self.ffmpeg, &b.path, false, n),
            ) {
                if let Some(k) = seam::video_only_overlap(&t, &h) {
                    self.log(format!("接縫 {} → {}：開頭沒聲音，畫面看出重複了前一檔最後 {k} 格（{:.2} 秒），拿掉", a.name, b.name, secs(k)));
                    s = Seam::Overlap {
                        secs: secs(k),
                        score: 0.0,
                    };
                }
            }
        }
        append_seam(&self.work.join("seams.tsv"), &key, &s);
        self.seams.insert(key, s);
        Some(s)
    }

    /// 判斷報告的接縫段：有重複（已拿掉）、檔名時間看起來少錄、比不出來的才列
    fn seam_report(&self, seams: &[Option<Seam>]) -> String {
        let mut lines = Vec::new();
        for (i, s) in seams.iter().enumerate() {
            let (a, b) = (&self.scanned[i], &self.scanned[i + 1]);
            let at = tc(secs(
                self.scanned[..=i]
                    .iter()
                    .map(|x| x.frames.len())
                    .sum::<usize>(),
            ));
            let gap = seam::gap_secs(&a.name, secs(a.frames.len()), &b.name);
            let what = match s {
                Some(s @ Seam::Overlap { secs, score }) if *score > 0.0 => format!(
                    "後一檔開頭重複 {} 格（{secs:.2} 秒，聲音 {score:.2}、畫面確認），已拿掉",
                    s.trim_frames()
                ),
                Some(s @ Seam::Overlap { secs, .. }) => format!(
                    "後一檔開頭重複 {} 格（{secs:.2} 秒，開頭沒聲音、畫面比對），已拿掉",
                    s.trim_frames()
                ),
                Some(Seam::Silent) => "開頭沒聲音、畫面也看不出來（靜止或黑畫面），沒檢查到".into(),
                None => "取不到聲音，沒檢查".into(),
                Some(Seam::Clean { .. }) => match gap {
                    Some(g) if g > 1.5 => {
                        format!("檔名時間看起來少錄約 {g:.1} 秒（補不回來，照樣出片）")
                    }
                    _ => continue,
                },
            };
            lines.push(format!("  側錄 {at}：{} → {}：{what}\n", a.name, b.name));
        }
        let n = seams.len();
        if lines.is_empty() {
            return if n > 0 {
                format!("  側錄接縫 {n} 個：都正常\n")
            } else {
                String::new()
            };
        }
        format!("  側錄接縫 {n} 個，要注意的：\n{}", lines.concat())
    }

    fn job(
        &mut self,
        seg: &Segment,
        masks: &[MaskSeg],
        files: &[(PathBuf, f64, f64)],
        ocr: &BTreeMap<usize, String>,
    ) -> RenderJob {
        let masks: Vec<(MaskSeg, String, Layout)> = plan::rotate_masks(
            &self.stills,
            seg.n,
            masks,
            self.cfg.rotate_secs.unwrap_or(0.0),
        )
        .iter()
        .map(|m| {
            let s = &self.stills.stills[m.still];
            // 自動做出來的版本：檔案是原本的圖（滿版圖／小框圖），出片時再壓進小框或拉成滿版
            (m.clone(), s.path.clone(), s.file_layout())
        })
        .collect();
        // 指紋裡的位置都寫成「檔名@檔內第幾格」：「從幾點開始看」往前多讀一個檔、時間軸整個往後移時，
        // 同一個判斷的指紋不變，已經出好的段不會被當成「判斷改了」重出
        let at = |f: usize| anchor(files, f);
        let mut fingerprint = format!(
            "{}\n{}",
            seg.pieces
                .iter()
                .map(|&(s, e)| format!("{} – {}", at(s), at(e)))
                .collect::<Vec<_>>()
                .join(", "),
            masks
                .iter()
                .map(|(m, p, _)| format!("{} {} {:?} {}", at(m.start), at(m.end), m.layout, p))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let watermarks: Vec<String> = self
            .cfg
            .watermarks
            .iter()
            .filter(|p| !p.trim().is_empty())
            .cloned()
            .collect();
        // 沒加工時指紋跟舊版一樣（之前出好的不用重出）
        if self.cfg.gain_db != 0.0 {
            fingerprint.push_str(&format!("\ngain {}", self.cfg.gain_db));
        }
        for p in &watermarks {
            let mtime = std::fs::metadata(p)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs());
            fingerprint.push_str(&format!("\nwatermark {p} {mtime}"));
        }
        // 壓 BAR：每個 BAR 要蓋的格數範圍（只留在這段片段裡的部分）
        let specs = self.last_bars.get(&seg.n).cloned().unwrap_or_default();
        let mut bars = Vec::new();
        for bar in specs.iter().filter(|b| !b.image.trim().is_empty()) {
            let ranges = if bar.manual.is_empty() {
                self.bar_ranges(files, ocr, seg, &bar.old)
            } else {
                bar.manual
                    .iter()
                    .filter_map(|&(a, b)| {
                        Some((in_frame(&seg.pieces, a)?, in_frame(&seg.pieces, b)?))
                    })
                    .filter(|(a, b)| b > a)
                    .collect()
            };
            let ranges = clip_to_pieces(&seg.pieces, &ranges);
            let mtime = std::fs::metadata(&bar.image)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs());
            let at_ranges: Vec<String> = ranges
                .iter()
                .map(|&(a, b)| format!("{} – {}", anchor(files, a), anchor(files, b)))
                .collect();
            fingerprint.push_str(&format!(
                "
bar {} {mtime} {at_ranges:?}",
                bar.image
            ));
            bars.push((bar.image.clone(), ranges));
        }
        // 只取這段用得到的檔（出片時不用開整天的檔）
        let (a, b) = (secs(seg.start()), secs(seg.end()));
        let files = files
            .iter()
            .filter(|(_, fs, fd)| fs + fd > a && *fs < b)
            .cloned()
            .collect();
        RenderJob {
            n: seg.n,
            pieces: seg.pieces.clone(),
            masks,
            bars,
            files,
            out: Path::new(&self.cfg.output_dir).join(format!("第{}段.mp4", seg.n)),
            work: self.work.clone(),
            gain_db: self.cfg.gain_db,
            watermarks,
            fingerprint,
        }
    }

    /// 問 AI 這些地方的來源字跟參考靜圖是不是同一個（判斷過的直接用；沒判斷過的 4 個同時問）。
    /// 每個回傳 (同一個?, 說明, 這次有沒有真的呼叫 API)
    fn ai_decide_many(
        &mut self,
        files: &[(PathBuf, f64, f64)],
        cands: &[plan::AiCandidate],
        studio: Option<usize>,
    ) -> Vec<Result<(bool, String, bool), String>> {
        let key_of = |c: &plan::AiCandidate| {
            let names: Vec<&str> = c
                .stills
                .iter()
                .map(|&k| self.stills.stills[k].name.as_str())
                .collect();
            // 相鄰鏡頭的判斷規則改過就換鍵，舊結果不再沿用：0.6.20「|all」全部格都說相同；0.6.21「|studio」另外排除攝影棚；
            // 0.6.30「|ours2」附上本節目棚內樣本，別的節目的棚不算（雙框只看左框）；每張圖都標名稱
            let rule = if c.kind == plan::AiKind::Scene {
                "|ours2"
            } else {
                ""
            };
            format!(
                "{}|{}|{:?}|{:?}|{}{rule}",
                c.start,
                c.end,
                c.kind,
                c.layout,
                names.join(",")
            )
        };
        let keys: Vec<String> = cands.iter().map(key_of).collect();
        let mut out: Vec<Option<Result<(bool, String, bool), String>>> = keys
            .iter()
            .map(|k| {
                self.ai_cache
                    .get(k)
                    .map(|(s, n)| Ok((*s, n.clone(), false)))
            })
            .collect();
        let todo: Vec<usize> = (0..cands.len()).filter(|&i| out[i].is_none()).collect();
        if !todo.is_empty() {
            let Some(gemini) = self.ai.as_ref() else {
                return vec![Err("AI 沒開".into()); cands.len()];
            };
            let (ffmpeg, stills) = (&self.ffmpeg, &self.stills);
            let chunk = todo.len().div_ceil(AI_THREADS);
            let sample = studio.and_then(|f| grab_whole(ffmpeg, files, f).ok());
            let sample = sample.as_ref();
            let fresh: Vec<(usize, Result<(bool, String), String>)> = std::thread::scope(|sc| {
                let hs: Vec<_> = todo
                    .chunks(chunk)
                    .map(|part| {
                        sc.spawn(move || {
                            part.iter()
                                .map(|&i| {
                                    (i, ai_eval(ffmpeg, stills, gemini, files, &cands[i], sample))
                                })
                                .collect::<Vec<_>>()
                        })
                    })
                    .collect();
                hs.into_iter()
                    .flat_map(|h| h.join().unwrap_or_default())
                    .collect()
            });
            for (i, r) in fresh {
                if let Ok((same, note)) = &r {
                    self.ai_cache.insert(keys[i].clone(), (*same, note.clone()));
                    ai::append_cache(&self.work.join("ai.tsv"), &keys[i], *same, note);
                }
                out[i] = Some(r.map(|(s, n)| (s, n, true)));
            }
        }
        out.into_iter()
            .map(|r| r.unwrap_or_else(|| Err("沒有結果".into())))
            .collect()
    }

    /// 手動遮罩「跳過棚內」：每個鏡頭是不是外部素材。Some(true)＝外部素材（遮）、Some(false)＝本節目棚內／圖卡、None＝不確定或問不到。
    /// 先沿用之前相鄰鏡頭問過的答案（AI 說同一場＝外部素材；被「本節目的攝影棚／圖卡」擋下＝棚內），
    /// 其他的 8 個一題問 AI（附本節目棚內樣本；雙框只看左框），答案存進 ai.tsv。
    /// `refs`：這組手動遮罩選的靜圖＝要遮的外部素材，一起給 AI 看（最多 3 張）：11/07 第 2 段 9:17–9:28
    /// 綜藝節目的粉紅佈景被當成本節目的棚。有選靜圖時，之前「被本節目攝影棚擋下」的答案不沿用（那時沒有參考圖）
    fn ai_classify_shots(
        &mut self,
        files: &[(PathBuf, f64, f64)],
        shots: &[(usize, usize, Layout)],
        studio: Option<usize>,
        refs: &[usize],
    ) -> Vec<(Option<bool>, String)> {
        // 之前相鄰鏡頭的答案：(開始, 結束, 版型, 同一場?, 說明)
        let prior: Vec<(usize, usize, String, bool, String)> = self
            .ai_cache
            .iter()
            .filter_map(|(k, (same, note))| {
                let p: Vec<&str> = k.split('|').collect();
                (p.len() >= 6 && p[2] == "Scene" && p.last() == Some(&"ours2"))
                    .then(|| (p[0].parse().ok(), p[1].parse().ok()))
                    .and_then(|(a, b)| Some((a?, b?, p[3].to_string(), *same, note.clone())))
            })
            .collect();
        let mut ref_names: Vec<&str> = refs
            .iter()
            .take(3)
            .map(|&k| self.stills.stills[k].name.as_str())
            .collect();
        ref_names.sort_unstable();
        let ref_tag = ref_names.join(",");
        let key = |&(s, e, l): &(usize, usize, Layout)| format!("{s}|{e}|Shot|{l:?}|v2|{ref_tag}");
        let mut out: Vec<Option<(Option<bool>, String)>> = shots
            .iter()
            .map(|sh| {
                if let Some((ext, note)) = self.ai_cache.get(&key(sh)) {
                    let unsure = note.starts_with("不確定");
                    return Some((if unsure { None } else { Some(*ext) }, note.clone()));
                }
                let (s, e, l) = *sh;
                let lay = format!("{l:?}");
                // 跟之前問過的鏡頭重疊一半以上、同版型
                let hit = prior.iter().find(|(a, b, pl, _, _)| {
                    *pl == lay && (*b).min(e).saturating_sub((*a).max(s)) * 2 >= e - s
                })?;
                neighbour_verdict(hit.3, &hit.4)
            })
            .collect();
        let todo: Vec<usize> = (0..shots.len()).filter(|&i| out[i].is_none()).collect();
        if !todo.is_empty() {
            match self.ai.as_ref() {
                None => {
                    for &i in &todo {
                        out[i] = Some((None, "沒開 AI，判斷不了".into()));
                    }
                }
                Some(gemini) => {
                    let sample = studio.and_then(|f| grab_whole(&self.ffmpeg, files, f).ok());
                    let ext_refs: Vec<Vec<u8>> = refs
                        .iter()
                        .take(3)
                        .filter_map(|&k| {
                            let st = &self.stills.stills[k];
                            if st.layout == Layout::Dual {
                                ai::still_box(st)
                            } else {
                                ai::still_whole(&st.path)
                            }
                            .ok()
                        })
                        .collect();
                    for chunk in todo.chunks(8) {
                        let imgs: Result<Vec<Vec<u8>>, String> = chunk
                            .iter()
                            .map(|&i| {
                                let (s, e, l) = shots[i];
                                let mid = s + (e - s) / 2;
                                if l == Layout::Dual {
                                    grab_box(&self.ffmpeg, files, mid)
                                } else {
                                    grab_whole(&self.ffmpeg, files, mid)
                                }
                            })
                            .collect();
                        let dual: Vec<bool> =
                            chunk.iter().map(|&i| shots[i].2 == Layout::Dual).collect();
                        let ans = imgs.and_then(|imgs| {
                            gemini.classify(sample.as_ref(), &ext_refs, &imgs, &dual)
                        });
                        for (j, &i) in chunk.iter().enumerate() {
                            let v = match &ans {
                                Ok(kinds) => {
                                    match kinds.get(j).map(|(k, t)| (k.as_str(), t.clone())) {
                                        Some(("external", t)) => {
                                            (Some(true), format!("AI：外部素材「{t}」"))
                                        }
                                        Some(("ours", t)) => {
                                            (Some(false), format!("AI：本節目「{t}」"))
                                        }
                                        Some((_, t)) => (None, format!("不確定：AI「{t}」")),
                                        None => (None, "不確定：AI 沒回答".into()),
                                    }
                                }
                                Err(e) => (None, format!("不確定：AI 問不到（{e}）")),
                            };
                            if ans.is_ok() {
                                self.ai_cache
                                    .insert(key(&shots[i]), (v.0 == Some(true), v.1.clone()));
                                ai::append_cache(
                                    &self.work.join("ai.tsv"),
                                    &key(&shots[i]),
                                    v.0 == Some(true),
                                    &v.1,
                                );
                            }
                            out[i] = Some(v);
                        }
                    }
                }
            }
        }
        let mut out: Vec<(Option<bool>, String)> = out
            .into_iter()
            .map(|v| v.unwrap_or((None, "不確定".into())))
            .collect();
        // 第二關：判成本節目、但有選靜圖 → 再問「跟選的靜圖是不是同一支素材」（跟相鄰鏡頭同一個題目，這題 AI 比較準）。
        // 是同一支、而且不是本節目的棚內／圖卡才改成遮。11/07 第 2 段 9:17–9:28 綜藝節目的粉紅佈景，
        // 「是不是本節目」一直答是，但「跟綜藝節目的靜圖是不是同一場」答得出來
        if !refs.is_empty() {
            let rkey =
                |&(s, e, l): &(usize, usize, Layout)| format!("{s}|{e}|Recheck|{l:?}|v1|{ref_tag}");
            let mut todo: Vec<usize> = Vec::new();
            for i in 0..shots.len() {
                if out[i].0 != Some(false) {
                    continue;
                }
                match self.ai_cache.get(&rkey(&shots[i])) {
                    Some((true, note)) => {
                        out[i] = (
                            Some(true),
                            format!("{}；再比對選的靜圖：同一支素材（{note}）", out[i].1),
                        )
                    }
                    Some((false, _)) => {}
                    None => todo.push(i),
                }
            }
            if let (Some(gemini), false) = (self.ai.as_ref(), todo.is_empty()) {
                let sample = studio.and_then(|f| grab_whole(&self.ffmpeg, files, f).ok());
                for layout in [Layout::Full, Layout::Dual] {
                    let ids: Vec<usize> = todo
                        .iter()
                        .copied()
                        .filter(|&i| shots[i].2 == layout)
                        .collect();
                    // 參考圖：選的靜圖裡同版型的優先（雙框看左框）
                    let mut ks: Vec<usize> = refs
                        .iter()
                        .copied()
                        .filter(|&k| self.stills.stills[k].layout == layout)
                        .collect();
                    if ks.is_empty() {
                        ks = refs.to_vec();
                    }
                    let rimgs: Vec<Vec<u8>> = ks
                        .iter()
                        .take(2)
                        .filter_map(|&k| {
                            let st = &self.stills.stills[k];
                            if layout == Layout::Dual {
                                ai::still_box(st)
                            } else {
                                ai::still_whole(&st.path)
                            }
                            .ok()
                        })
                        .collect();
                    if rimgs.is_empty() {
                        continue;
                    }
                    for chunk in ids.chunks(8) {
                        let imgs: Result<Vec<Vec<u8>>, String> = chunk
                            .iter()
                            .map(|&i| {
                                let (s, e, _) = shots[i];
                                let mid = s + (e - s) / 2;
                                if layout == Layout::Dual {
                                    grab_box(&self.ffmpeg, files, mid)
                                } else {
                                    grab_whole(&self.ffmpeg, files, mid)
                                }
                            })
                            .collect();
                        let ans = imgs.and_then(|imgs| {
                            if layout == Layout::Dual {
                                gemini.compare_box(&rimgs, &imgs)
                            } else {
                                gemini.compare_scene(&rimgs, &imgs, sample.as_ref())
                            }
                        });
                        let Ok(ans) = ans else { continue };
                        for (j, &i) in chunk.iter().enumerate() {
                            let same = ans.same.get(j).copied().unwrap_or(false);
                            let studio_flag = ans.studio.get(j).copied().unwrap_or(true);
                            let ours = layout == Layout::Dual
                                || sample.is_none()
                                || ans.ours.get(j).copied().flatten().unwrap_or(true);
                            let ext = same && !(studio_flag && ours);
                            let text = ans.texts.get(j).cloned().unwrap_or_default();
                            self.ai_cache.insert(rkey(&shots[i]), (ext, text.clone()));
                            ai::append_cache(
                                &self.work.join("ai.tsv"),
                                &rkey(&shots[i]),
                                ext,
                                &text,
                            );
                            if ext {
                                out[i] = (
                                    Some(true),
                                    format!("{}；再比對選的靜圖：同一支素材（{text}）", out[i].1),
                                );
                            }
                        }
                    }
                }
            }
        }
        out
    }

    /// 段落開頭修準：在標題條出現前 6 秒內，找「關鍵時刻」Logo 轉場溶接到棚內結束的那一格。
    /// 只解碼這一小段（80×45 灰階）。
    /// 自動找舊標題出現的時段：OCR（2 秒一張）找大概位置，邊界再逐格對準
    fn bar_ranges(
        &mut self,
        files: &[(PathBuf, f64, f64)],
        ocr: &BTreeMap<usize, String>,
        seg: &Segment,
        old: &str,
    ) -> Vec<(usize, usize)> {
        bars::title_runs(ocr, old, seg.start(), seg.end())
            .into_iter()
            .map(|r| {
                let start = self.bar_edge(files, r.start_lo, r.start_hi, true);
                let end = self.bar_edge(files, r.end_lo, r.end_hi, false);
                (start, end.max(start + 1))
            })
            .collect()
    }

    /// 標題條在 [lo, hi] 之間換標題的那一格。進場＝新標題出現的第一格往前多蓋 2 格；
    /// 出場＝舊標題最後一格往後多蓋 2 格（換標題常有幾格動畫，寧可多蓋一點）。解碼失敗就蓋整個窗口
    fn bar_edge(
        &mut self,
        files: &[(PathBuf, f64, f64)],
        lo: usize,
        hi: usize,
        entering: bool,
    ) -> usize {
        if let Some(&k) = self.bar_edges.get(&(lo, hi, entering)) {
            return k;
        }
        let fallback = if entering { lo } else { hi };
        let k = self.bar_change(files, lo, hi).map_or(fallback, |c| {
            if entering {
                c.saturating_sub(2).max(lo)
            } else {
                (c + 1).min(hi)
            }
        });
        self.bar_edges.insert((lo, hi, entering), k);
        k
    }

    /// 解碼 [lo-1, hi] 的標題條（縮小灰階），回傳差異最大的那一格（換標題的第一格）
    fn bar_change(&self, files: &[(PathBuf, f64, f64)], lo: usize, hi: usize) -> Option<usize> {
        let s0 = lo.saturating_sub(1);
        let count = (hi + 1).saturating_sub(s0).min(240);
        if count < 2 {
            return None;
        }
        let t0 = secs(s0);
        let (p, fs, _) = files.iter().rev().find(|(_, fs, _)| *fs <= t0)?;
        let (bw, bh) = (150u32, 11u32);
        let o = command(&self.ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-ss", &format!("{:.4}", t0 - fs), "-i"])
            .arg(p)
            .args(["-frames:v", &count.to_string(), "-an", "-vf", &format!("bwdif=mode=send_frame:parity=tff,crop=1500:110:400:860,scale={bw}:{bh}:flags=area,format=gray"), "-f", "rawvideo", "-"])
            .stdin(Stdio::null())
            .output()
            .ok()?;
        let frames: Vec<&[u8]> = o.stdout.chunks_exact((bw * bh) as usize).collect();
        let mut diffs = vec![0.0f32; frames.len()];
        for k in 1..frames.len() {
            diffs[k] = frames[k]
                .iter()
                .zip(frames[k - 1])
                .map(|(a, b)| (*a as f32 - *b as f32).abs())
                .sum::<f32>()
                / frames[k].len() as f32;
        }
        bars::change_frame(&diffs).map(|k| s0 + k)
    }

    fn refine_start(&self, files: &[(PathBuf, f64, f64)], s: usize) -> Option<usize> {
        let (s0, count) = plan::refine_window(s);
        // 轉場可能跨兩個側錄檔（11/12 第 6 段：Logo 在前一檔最後 48 秒、溶接在下一檔開頭）：
        // 一個檔讀到底還不夠就接著讀下一個檔，每檔只讀時間軸用到的部分（接縫拿掉的格不讀）
        let mut frames: Vec<image::GrayImage> = Vec::new();
        let first = files
            .iter()
            .rposition(|(_, fs, _)| *fs <= secs(s0) + 1e-6)?;
        for (p, fs, fd) in &files[first..] {
            if frames.len() >= count {
                break;
            }
            let start = (secs(s0 + frames.len()) - fs).max(0.0);
            let avail = ((fd - start) * FPS).round().max(0.0) as usize;
            let want = (count - frames.len()).min(avail);
            if want == 0 {
                continue;
            }
            let o = command(&self.ffmpeg)
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-ss",
                    &format!("{start:.4}"),
                    "-i",
                ])
                .arg(p)
                .args([
                    "-frames:v",
                    &want.to_string(),
                    "-an",
                    "-vf",
                    &format!("scale={LOGO_W}:{LOGO_H}:flags=area,format=gray"),
                    "-f",
                    "rawvideo",
                    "-",
                ])
                .stdin(Stdio::null())
                .output()
                .ok()?;
            let got: Vec<image::GrayImage> = o
                .stdout
                .as_chunks::<{ (LOGO_W * LOGO_H) as usize }>()
                .0
                .iter()
                .filter_map(|c| image::GrayImage::from_raw(LOGO_W, LOGO_H, c.to_vec()))
                .collect();
            if got.is_empty() {
                break;
            }
            frames.extend(got);
        }
        plan::logo_end(&self.logo, &frames).map(|k| s0 + k)
    }
}

/// 「從幾點開始看」那一刻某段正在播時，最多往前多讀幾個側錄檔找它的開頭（一個檔 10 分鐘，最長一段約 40 分鐘）
const MAX_LOOKBACK: usize = 6;

/// 「從幾點開始看」→ (當天第幾秒, 有沒有填到秒)。「21:50」「2150」＝到分；「21:55:40」「215540」＝到秒；看不懂＝None
fn since_clock(since: Option<&str>) -> Option<(u32, bool)> {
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
fn clock_of(t: &str) -> Option<u32> {
    let n = |r: std::ops::Range<usize>| t.get(r).and_then(|x| x.parse::<u32>().ok());
    Some(n(8..10)? * 3600 + n(10..12)? * 60 + n(12..14)?)
}

/// 側錄時間軸的格 → `檔名@檔內第幾格`（指紋用，跟前面讀了幾個檔無關）
fn anchor(files: &[(PathBuf, f64, f64)], f: usize) -> String {
    let t = secs(f);
    match files
        .iter()
        .rev()
        .find(|(_, fs, _)| *fs <= t + 1e-6)
        .or(files.first())
    {
        Some((p, fs, _)) => format!(
            "{}@{}",
            p.file_name().map_or_else(
                || p.display().to_string(),
                |n| n.to_string_lossy().to_string()
            ),
            ((t - fs) * FPS).round() as i64
        ),
        None => f.to_string(),
    }
}

/// 側錄時間軸的格 → 成品的段內秒數（不在片段裡就貼到最近的片段邊界）
fn out_time(pieces: &[(usize, usize)], f: usize) -> f64 {
    let mut acc = 0.0;
    for &(s, e) in pieces {
        if f <= e {
            return acc + secs(f.saturating_sub(s));
        }
        acc += secs(e - s);
    }
    acc
}

/// 成品的段內秒數 → 側錄時間軸的格
fn in_frame(pieces: &[(usize, usize)], t: f64) -> Option<usize> {
    let mut acc = 0.0;
    for &(s, e) in pieces {
        let d = secs(e - s);
        if t <= acc + d {
            return Some(s + ((t - acc).max(0.0) * FPS).round() as usize);
        }
        acc += d;
    }
    None
}

/// 只留下落在片段裡的部分（片段之間被剪掉的不蓋）
fn clip_to_pieces(pieces: &[(usize, usize)], ranges: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    for &(a, b) in ranges {
        for &(s, e) in pieces {
            let (x, y) = (a.max(s), b.min(e));
            if y > x {
                out.push((x, y));
            }
        }
    }
    out
}

/// 手動遮罩（跳過棚內）的鏡頭跟之前問過的相鄰鏡頭重疊：能不能沿用那次的答案。
/// 只沿用「同一場、要遮」的。「看得到本節目的攝影棚，不接」是在問相鄰鏡頭接不接，
/// 不能拿來當成這個鏡頭是棚內（12/09 第 1 段 5:10–5:14 倉庫影片被這樣判成棚內、手動遮罩沒遮）；交給 AI 重問
fn neighbour_verdict(same: bool, note: &str) -> Option<(Option<bool>, String)> {
    same.then(|| (Some(true), format!("沿用相鄰鏡頭的判斷：{note}")))
}

/// 播出母帶（.mxf，關鍵22／關鍵23 資料夾）；其他是頻道側錄（.mp4）
fn is_master(p: &Path) -> bool {
    p.extension().is_some_and(|x| x.eq_ignore_ascii_case("mxf"))
}

/// 母帶最後一段：最後一個母帶寫完後等這麼久沒有新的才算播完（12/10 第 7 段拆成兩個檔；留 10 分鐘避免 -03 與 -04 間隔較長時提前結算）
const MASTER_SETTLE: Duration = Duration::from_secs(10 * 60);

/// 往下找母帶的層數：關鍵時刻\關鍵23\1210\*.MXF（監看資料夾可以指到其中任何一層）
const MASTER_DEPTH: usize = 2;

/// 母帶檔名有沒有這天：`CM23OK-1210-4971-01.MXF` 的 `-1210-`；沒給日期＝都算
fn master_of_day(name: &str, date: &str) -> bool {
    date.is_empty() || name.contains(&format!("-{date}-"))
}

/// 監看資料夾（和往下 MASTER_DEPTH 層）裡這天的母帶，依檔名排序（CM22… 在 CM23… 前面、-01 在 -02 前面）
fn master_files(dir: &Path, date: &str) -> Vec<(String, PathBuf, u64)> {
    let mut out = Vec::new();
    let mut dirs = vec![(dir.to_path_buf(), 0)];
    while let Some((d, depth)) = dirs.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().to_string();
            match e.file_type() {
                Ok(t) if t.is_dir() && depth < MASTER_DEPTH => dirs.push((p, depth + 1)),
                Ok(t) if t.is_file() && is_master(&p) && master_of_day(&name, date) => {
                    out.push((name, p, e.metadata().map_or(0, |m| m.len())));
                }
                _ => {}
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// 這個檔要不要等大小穩定才掃：側錄只有最後一個（前面的一定錄完了）；母帶每個都要（不照順序匯出）
fn wait_stable(last: bool, path: &Path) -> bool {
    last || is_master(path)
}

/// ffmpeg 讀不到 mp4 的索引（moov）：錄影中的檔要錄完才會寫索引
fn still_recording_error(err: &str) -> bool {
    err.contains("moov atom not found")
}

fn is_output_name(name: &str) -> bool {
    name == "全集.mp4"
        || name
            .strip_prefix('第')
            .and_then(|s| s.strip_suffix("段.mp4"))
            .is_some_and(|n| n.parse::<usize>().is_ok())
}

/// 接縫比對用的聲音：結尾（`tail`）取最後 TAIL_SECS 秒、開頭取最前 HEAD_SECS 秒，轉 8kHz 單聲道 s16le
fn seam_audio(ffmpeg: &Path, path: &Path, tail: bool) -> Result<Vec<i16>, String> {
    let mut cmd = command(ffmpeg);
    cmd.args(["-hide_banner", "-loglevel", "error"]);
    if tail {
        cmd.args(["-sseof", &format!("-{}", seam::TAIL_SECS)]);
    }
    cmd.arg("-i").arg(path);
    if !tail {
        cmd.args(["-t", &seam::HEAD_SECS.to_string()]);
    }
    let o = cmd
        .args([
            "-map",
            "0:a:0",
            "-vn",
            "-ac",
            "1",
            "-ar",
            &seam::SR.to_string(),
            "-f",
            "s16le",
            "-",
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("無法執行 ffmpeg：{e}"))?;
    if o.stdout.len() < 2 * seam::SR / 2 {
        return Err(String::from_utf8_lossy(&o.stderr)
            .trim()
            .chars()
            .take(200)
            .collect());
    }
    Ok(o.stdout
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| i16::from_le_bytes([c[0], c[1]]))
        .collect())
}

/// 接縫確認用的畫面：結尾最後 `n` 格或開頭最前 `n` 格，64×36 灰階
fn seam_frames(ffmpeg: &Path, path: &Path, tail: bool, n: usize) -> Result<Vec<Vec<u8>>, String> {
    const SZ: usize = 64 * 36;
    let mut cmd = command(ffmpeg);
    cmd.args(["-hide_banner", "-loglevel", "error"]);
    if tail {
        // 多取一點再留最後 n 格（-sseof 對到的是附近的關鍵格）
        cmd.args(["-sseof", &format!("-{:.2}", secs(n) + 1.0)]);
    }
    cmd.arg("-i").arg(path);
    if !tail {
        cmd.args(["-frames:v", &n.to_string()]);
    }
    let o = cmd
        .args([
            "-an",
            "-vf",
            "scale=64:36:flags=area,format=gray",
            "-f",
            "rawvideo",
            "-",
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("無法執行 ffmpeg：{e}"))?;
    let mut frames: Vec<Vec<u8>> = o
        .stdout
        .as_chunks::<SZ>()
        .0
        .iter()
        .map(|c| c.to_vec())
        .collect();
    if frames.len() < n {
        return Err("畫面不夠".into());
    }
    if tail {
        frames.drain(..frames.len() - n);
    }
    Ok(frames)
}

fn load_seams(path: &Path) -> HashMap<String, Seam> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split('\t').collect();
            let num = |i: usize| f.get(i)?.parse::<f64>().ok();
            let s = match *f.get(1)? {
                "overlap" => Seam::Overlap {
                    secs: num(2)?,
                    score: num(3)?,
                },
                "clean" => Seam::Clean { best: num(3)? },
                "silent" => Seam::Silent,
                _ => return None,
            };
            Some((f[0].to_string(), s))
        })
        .collect()
}

fn append_seam(path: &Path, key: &str, s: &Seam) {
    let line = match s {
        Seam::Overlap { secs, score } => format!("{key}\toverlap\t{secs:.4}\t{score:.3}\n"),
        Seam::Clean { best } => format!("{key}\tclean\t0\t{best:.3}\n"),
        Seam::Silent => format!("{key}\tsilent\t0\t0\n"),
    };
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        use std::io::Write;
        let _ = f.write_all(line.as_bytes());
    }
}

fn read_titles_file(p: &Path) -> Result<String, String> {
    let b = std::fs::read(p).map_err(|e| format!("讀不到文稿 {}：{e}", p.display()))?;
    String::from_utf8(b).map_err(|_| format!("文稿不是 UTF-8 文字檔：{}", p.display()))
}

fn collect_stderr(stderr: impl Read + Send + 'static) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut s = String::new();
        let _ = BufReader::new(stderr).read_to_string(&mut s);
        s.lines()
            .rev()
            .take(12)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("\n")
    })
}

// ───────────────────────── AI 補判（Gemini） ─────────────────────────

/// 同時問 AI 幾個地方
const AI_THREADS: usize = 4;

/// 一個地方：截參考靜圖與側錄 3 格的右上角給 AI，過半說「相同」才算
fn ai_eval(
    ffmpeg: &Path,
    stills: &StillSet,
    gemini: &ai::Gemini,
    files: &[(PathBuf, f64, f64)],
    c: &plan::AiCandidate,
    studio: Option<&Vec<u8>>,
) -> Result<(bool, String), String> {
    // 相鄰鏡頭：看整張畫面（是不是同一場；雙框只看左框），其他：看右上角來源字
    let whole = c.kind == plan::AiKind::Scene;
    let boxed = whole && c.layout == Layout::Dual;
    let refs: Vec<Vec<u8>> = c
        .stills
        .iter()
        .take(2)
        .map(|&k| {
            let s = &stills.stills[k];
            if boxed {
                ai::still_box(s)
            } else if whole {
                ai::still_whole(&s.path)
            } else {
                ai::still_crop(s, c.layout)
            }
        })
        .collect::<Result<_, _>>()?;
    let targets: Vec<Vec<u8>> = c
        .samples
        .iter()
        .map(|&f| {
            if boxed {
                grab_box(ffmpeg, files, f)
            } else if whole {
                grab_whole(ffmpeg, files, f)
            } else {
                grab_crop(ffmpeg, files, f, c.layout)
            }
        })
        .collect::<Result<_, _>>()?;
    let ans = if boxed {
        gemini.compare_box(&refs, &targets)?
    } else if whole {
        gemini.compare_scene(&refs, &targets, studio)?
    } else {
        gemini.compare(&refs, &targets)?
    };
    // 相鄰鏡頭要每一格都說同一場才接（11/02 第 1 段 15:16.8：三格都描述成棚內來賓，卻有兩格回答相同）
    // 0.6.21：而且沒有任何一格是攝影棚（11/02 第 1 段 13:53、15:16.8：三格都描述成棚內主持人／來賓在大螢幕前講解，
    // 卻都回答同一場——棚內螢幕上播著辯論會）。
    // 0.6.30：附上本節目棚內樣本，只擋「本節目的棚」：11/06 第 2 段 8:16 綜藝節目的棚（播出的外部素材）被當成攝影棚不接。
    // 沒有樣本、或 AI 沒回答是不是本節目的棚 → 照舊，看得到任何攝影棚都不接；雙框左框是本節目的圖卡也不接
    let yes = ans.same.iter().filter(|b| **b).count();
    let ours =
        |i: usize| boxed || studio.is_none() || ans.ours.get(i).copied().flatten().unwrap_or(true);
    let blocked = ans.studio.iter().enumerate().any(|(i, b)| *b && ours(i));
    let same = if whole {
        !ans.same.is_empty() && yes == ans.same.len() && !blocked
    } else {
        yes * 2 > ans.same.len().max(1)
    };
    let mut note = format!(
        "參考「{}」、讀到 {}",
        ans.reference,
        ans.texts
            .iter()
            .map(|t| format!("「{t}」"))
            .collect::<Vec<_>>()
            .join("")
    );
    if whole && blocked {
        note.push_str(if boxed {
            "（左框是本節目的圖卡／棚內，不接）"
        } else {
            "（看得到本節目的攝影棚，不接）"
        });
    }
    Ok((same, note))
}

/// 截側錄某一格的雙框左框（PNG，縮成 3/4）
fn grab_box(ffmpeg: &Path, files: &[(PathBuf, f64, f64)], frame: usize) -> Result<Vec<u8>, String> {
    let t = secs(frame);
    let (p, fs, _) = files
        .iter()
        .rev()
        .find(|(_, fs, _)| *fs <= t)
        .ok_or("找不到這一格的側錄檔")?;
    let (bw, bh) = (BOX.2 - BOX.0, BOX.3.min(BAND.0) - BOX.1);
    let o = command(ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-ss",
            &format!("{:.4}", t - fs),
            "-i",
        ])
        .arg(p)
        .args([
            "-frames:v",
            "1",
            "-an",
            "-vf",
            &format!(
                "crop={bw}:{bh}:{}:{},scale={}:{}:flags=lanczos",
                BOX.0,
                BOX.1,
                bw * 3 / 4 / 2 * 2,
                bh * 3 / 4 / 2 * 2
            ),
            "-f",
            "image2pipe",
            "-vcodec",
            "png",
            "-",
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("無法執行 ffmpeg：{e}"))?;
    if o.stdout.is_empty() {
        return Err("截不到畫面".into());
    }
    Ok(o.stdout)
}

/// 截側錄某一格的右上角來源字（PNG）
fn grab_crop(
    ffmpeg: &Path,
    files: &[(PathBuf, f64, f64)],
    frame: usize,
    layout: Layout,
) -> Result<Vec<u8>, String> {
    let t = secs(frame);
    let (p, fs, _) = files
        .iter()
        .rev()
        .find(|(_, fs, _)| *fs <= t)
        .ok_or("找不到這一格的側錄檔")?;
    let (x, y, w, h, k) = ai::crop_box(layout);
    let o = command(ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-ss",
            &format!("{:.4}", t - fs),
            "-i",
        ])
        .arg(p)
        .args([
            "-frames:v",
            "1",
            "-an",
            "-vf",
            &format!(
                "crop={w}:{h}:{x}:{y},scale={}:{}:flags=lanczos",
                w * k,
                h * k
            ),
            "-f",
            "image2pipe",
            "-vcodec",
            "png",
            "-",
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("無法執行 ffmpeg：{e}"))?;
    if o.stdout.is_empty() {
        return Err("截不到畫面".into());
    }
    Ok(o.stdout)
}

/// 截側錄某一格的整張畫面（縮成 ai::WHOLE_W×WHOLE_H 的 PNG）
fn grab_whole(
    ffmpeg: &Path,
    files: &[(PathBuf, f64, f64)],
    frame: usize,
) -> Result<Vec<u8>, String> {
    let t = secs(frame);
    let (p, fs, _) = files
        .iter()
        .rev()
        .find(|(_, fs, _)| *fs <= t)
        .ok_or("找不到這一格的側錄檔")?;
    let o = command(ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-ss",
            &format!("{:.4}", t - fs),
            "-i",
        ])
        .arg(p)
        .args([
            "-frames:v",
            "1",
            "-an",
            "-vf",
            &format!("scale={}:{}:flags=lanczos", ai::WHOLE_W, ai::WHOLE_H),
            "-f",
            "image2pipe",
            "-vcodec",
            "png",
            "-",
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("無法執行 ffmpeg：{e}"))?;
    if o.stdout.is_empty() {
        return Err("截不到畫面".into());
    }
    Ok(o.stdout)
}

mod ai {
    use base64::Engine as _;
    use keyword_title_core::autocut::image::{self, imageops, ImageFormat, RgbImage};
    use keyword_title_core::autocut::stills::{box_into_full, full_into_box, Still};
    use keyword_title_core::autocut::{Layout, H, W};
    use std::collections::HashMap;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    pub struct Gemini {
        key: String,
        pub model: String,
        stop: Arc<AtomicBool>,
    }

    /// 這組金鑰其他工具也在用，上限每分鐘 15 次：這裡最多每分鐘 10 次（所有執行緒共用），留餘裕給別人
    const MAX_PER_MINUTE: u64 = 10;
    static LAST_CALL: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);
    /// 5xx（特別是 503 高負載）退避重試間隔（秒）
    const SERVER_RETRY_SECS: [u64; 3] = [5, 10, 20];
    /// 429 限流重試次數與預設等待秒數
    const RATE_LIMIT_RETRIES: usize = 3;
    const RATE_LIMIT_WAIT_SECS: u64 = 20;

    fn sleep_stoppable(stop: &AtomicBool, dur: Duration) -> bool {
        let end = Instant::now() + dur;
        while Instant::now() < end {
            if stop.load(Ordering::SeqCst) {
                return true;
            }
            let rem = end.saturating_duration_since(Instant::now());
            std::thread::sleep(rem.min(Duration::from_millis(250)));
        }
        stop.load(Ordering::SeqCst)
    }

    fn wait_turn(stop: &AtomicBool) -> bool {
        let gap = Duration::from_millis(60_000 / MAX_PER_MINUTE);
        let mut last = LAST_CALL.lock().unwrap();
        if let Some(t) = *last {
            let elapsed = t.elapsed();
            if elapsed < gap && sleep_stoppable(stop, gap - elapsed) {
                return true;
            }
        }
        if stop.load(Ordering::SeqCst) {
            return true;
        }
        *last = Some(Instant::now());
        false
    }

    pub fn is_transient_status(code: u16) -> bool {
        matches!(code, 429 | 500 | 502 | 503 | 504)
    }

    pub fn is_transient_error(err: &str) -> bool {
        ["429", "500", "502", "503", "504"]
            .iter()
            .any(|c| err.contains(&format!("Gemini 回應 {c}")))
    }

    pub fn parse_retry_after(header: Option<&str>) -> Option<Duration> {
        let secs: u64 = header?.trim().parse().ok()?;
        Some(Duration::from_secs(secs.clamp(1, 60)))
    }

    pub fn retry_delay(code: u16, attempt: usize, retry_after: Option<&str>) -> Option<Duration> {
        if !is_transient_status(code) {
            return None;
        }
        let max_retries = if code == 429 {
            RATE_LIMIT_RETRIES
        } else {
            SERVER_RETRY_SECS.len()
        };
        if attempt >= max_retries {
            return None;
        }
        if let Some(d) = parse_retry_after(retry_after) {
            return Some(d);
        }
        let secs = if code == 429 {
            RATE_LIMIT_WAIT_SECS
        } else {
            SERVER_RETRY_SECS[attempt]
        };
        Some(Duration::from_secs(secs))
    }

    pub struct Answer {
        pub reference: String,
        pub texts: Vec<String>,
        pub same: Vec<bool>,
        /// 相鄰鏡頭的題目：這一格看得到攝影棚（主持人、來賓、棚內螢幕）
        pub studio: Vec<bool>,
        /// 相鄰鏡頭的題目（有附棚內樣本時）：看到的是不是「本節目」的攝影棚；沒回答＝None
        pub ours: Vec<Option<bool>>,
        /// 跳過棚內的題目：ours／external／unsure
        pub kind: Vec<String>,
    }

    /// 靜圖 1920×1080；滿版圖的小框版本（from_full）先照實際雙框的樣子壓進左框，小框圖的滿版版本（from_box）拉回滿版
    fn open_still(st: &Still) -> Result<RgbImage, String> {
        let path = &st.path;
        let img = image::open(path)
            .map_err(|e| format!("讀不到靜圖 {path}：{e}"))?
            .to_rgb8();
        let img = if img.dimensions() != (W, H) {
            imageops::resize(&img, W, H, imageops::FilterType::Triangle)
        } else {
            img
        };
        Ok(if st.from_full {
            full_into_box(&img)
        } else if st.from_box {
            box_into_full(&img)
        } else {
            img
        })
    }

    /// 雙框靜圖的左框（滿版靜圖就整張）縮成跟 `grab_box` 差不多大的 PNG
    pub fn still_box(st: &Still) -> Result<Vec<u8>, String> {
        use keyword_title_core::autocut::{BAND, BOX};
        let img = open_still(st)?;
        let (bw, bh) = (BOX.2 - BOX.0, BOX.3.min(BAND.0) - BOX.1);
        let crop = if st.layout == Layout::Dual {
            imageops::crop_imm(&img, BOX.0, BOX.1, bw, bh).to_image()
        } else {
            img
        };
        let crop = imageops::resize(
            &crop,
            bw * 3 / 4,
            bh * 3 / 4,
            imageops::FilterType::Lanczos3,
        );
        let mut out = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(crop)
            .write_to(&mut out, ImageFormat::Png)
            .map_err(|e| e.to_string())?;
        Ok(out.into_inner())
    }

    /// 給 AI 看的右上角範圍 x y w h 與放大倍數（比規則用的範圍寬：一行長字、兩行字都放得進去）
    pub fn crop_box(layout: Layout) -> (u32, u32, u32, u32, u32) {
        match layout {
            // 雙框：左框右上角（右界不超過左框 x 942）；字小，放大 2 倍
            Layout::Dual => (560, 70, 382, 160, 2),
            Layout::Full => (1280, 40, 640, 210, 1),
        }
    }

    /// 靜圖的同一塊（PNG）
    pub fn still_crop(st: &Still, layout: Layout) -> Result<Vec<u8>, String> {
        let img = open_still(st)?;
        let (x, y, w, h, k) = crop_box(layout);
        let crop = imageops::crop_imm(&img, x, y, w, h).to_image();
        let crop = imageops::resize(&crop, w * k, h * k, imageops::FilterType::Lanczos3);
        let mut out = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(crop)
            .write_to(&mut out, ImageFormat::Png)
            .map_err(|e| e.to_string())?;
        Ok(out.into_inner())
    }

    /// 整張畫面給 AI 看的大小
    pub const WHOLE_W: u32 = 768;
    pub const WHOLE_H: u32 = 432;

    /// 靜圖整張（縮成 WHOLE_W×WHOLE_H 的 PNG）
    pub fn still_whole(path: &str) -> Result<Vec<u8>, String> {
        let img = image::open(path)
            .map_err(|e| format!("讀不到靜圖 {path}：{e}"))?
            .to_rgb8();
        let img = imageops::resize(&img, WHOLE_W, WHOLE_H, imageops::FilterType::Lanczos3);
        let mut out = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut out, ImageFormat::Png)
            .map_err(|e| e.to_string())?;
        Ok(out.into_inner())
    }

    impl Gemini {
        pub fn new(key: String, model: String, stop: Arc<AtomicBool>) -> Gemini {
            Gemini { key, model, stop }
        }

        /// 參考圖（要遮掉的那支素材的靜圖）＋要判斷的幾格 → 每格是不是同一場活動／同一支素材的畫面（不看來源字）
        pub fn compare_scene(
            &self,
            refs: &[Vec<u8>],
            targets: &[Vec<u8>],
            studio: Option<&Vec<u8>>,
        ) -> Result<Answer, String> {
            if let Some(sample) = studio {
                let prompt = format!(
                    "以下是台灣電視談話節目的整張畫面截圖，下方的標題條、字幕、台標都不用管。\n\
                     第 1～{r} 張是參考圖：節目裡播出的一支外部素材（例如某一場辯論會、記者會、綜藝節目、活動現場）。\
                     第 {s} 張是「本節目自己的攝影棚」樣本（本節目的主持人、佈景、大螢幕）。第 {a}～{b} 張是要判斷的畫面。\n\
                     請逐張判斷要判斷的畫面，是不是跟參考圖「同一場活動／同一支素材」的畫面：同一個場地、佈景、同樣的人物與服裝，只是換了鏡頭角度、遠近或時間點，就算相同；\
                     右上角的來源標示不同沒關係。本節目棚內主持人／來賓的畫面、別的新聞事件、同一個人在別的場合，都算不同。\n\
                     另外逐張判斷 studio：畫面裡看得到電視台攝影棚或舞台就是 true。再判斷 ours：看到的是不是「本節目」的攝影棚——\
                     跟第 {s} 張樣本同一個棚（同樣的佈景、大螢幕或觸控螢幕、本節目的主持人或來賓）就是 true，\
                     就算棚內螢幕上正在播參考素材、或主持人正在講解參考素材的照片也是 true；\
                     整個畫面是播出的外部素材本身（例如別的節目、綜藝節目的棚或舞台）就是 false；不確定就是 true。\n\
                     只回傳 JSON：{{\"ref\":\"一句話描述參考圖的場景\",\"targets\":[{{\"text\":\"一句話描述這張畫面\",\"studio\":false,\"ours\":false,\"same\":true}}]}}，targets 依序共 {n} 個。",
                    r = refs.len(),
                    s = refs.len() + 1,
                    a = refs.len() + 2,
                    b = refs.len() + 1 + targets.len(),
                    n = targets.len()
                );
                let mut all = refs.to_vec();
                all.push(sample.clone());
                return self.ask(prompt, &all, targets, true);
            }
            let prompt = format!(
                "以下是台灣電視談話節目的整張畫面截圖，下方的標題條、字幕、台標都不用管。\n\
                 第 1～{r} 張是參考圖：節目裡播出的一支外部素材（例如某一場辯論會、記者會、活動現場）。第 {a}～{b} 張是要判斷的畫面。\n\
                 請逐張判斷要判斷的畫面，是不是「同一場活動／同一支素材」的畫面：同一個場地、佈景、同樣的人物與服裝，只是換了鏡頭角度、遠近或時間點，就算相同；\
                 右上角的來源標示不同沒關係。棚內主持人／來賓的畫面、別的新聞事件、同一個人在別的場合，都算不同。\n\
                 另外逐張判斷 studio：畫面裡看得到電視台攝影棚（主持人、來賓、棚內佈景、棚內大螢幕或觸控螢幕）就是 true——\
                 就算棚內螢幕上正在播參考素材、或主持人正在講解參考素材的照片，也是 true；只有整個畫面都是外部素材本身才是 false。\n\
                 只回傳 JSON：{{\"ref\":\"一句話描述參考圖的場景\",\"targets\":[{{\"text\":\"一句話描述這張畫面\",\"studio\":false,\"same\":true}}]}}，targets 依序共 {n} 個。",
                r = refs.len(),
                a = refs.len() + 1,
                b = refs.len() + targets.len(),
                n = targets.len()
            );
            self.ask(prompt, refs, targets, false)
        }

        /// 雙框左框：參考圖（要遮的那支素材）＋要判斷的幾格左框 → 每格是不是同一支素材；本節目自己的圖卡、棚內畫面算 studio
        pub fn compare_box(&self, refs: &[Vec<u8>], targets: &[Vec<u8>]) -> Result<Answer, String> {
            let prompt = format!(
                "以下是台灣電視談話節目「雙框」畫面的左框截圖（左框播素材、右框是棚內來賓，這裡只截了左框）。\n\
                 第 1～{r} 張是參考圖：左框播出的一支外部素材（例如某一個綜藝節目、演唱會、活動現場）。第 {a}～{b} 張是要判斷的左框。\n\
                 請逐張判斷要判斷的左框，是不是跟參考圖「同一場活動／同一支素材」的畫面：同一個場地、佈景、同樣的人物與服裝，只是換了鏡頭角度、遠近或時間點，就算相同；\
                 右上角的來源標示不同沒關係。別的節目、別的演出、別的事件都算不同。\n\
                 另外逐張判斷 studio：左框是本節目自己做的圖卡、名單、文字說明、照片拼貼，或是本節目的攝影棚畫面，就是 true；\
                 是播出的外部影片畫面本身就是 false；不確定就是 true。\n\
                 只回傳 JSON：{{\"ref\":\"一句話描述參考圖的場景\",\"targets\":[{{\"text\":\"一句話描述這張畫面\",\"studio\":false,\"same\":true}}]}}，targets 依序共 {n} 個。",
                r = refs.len(),
                a = refs.len() + 1,
                b = refs.len() + targets.len(),
                n = targets.len()
            );
            self.ask(prompt, refs, targets, false)
        }

        /// 手動遮罩跳過棚內：幾個鏡頭各一格（雙框只截左框）→ 每格是本節目（棚內／圖卡）、外部素材、還是不確定。
        /// 回傳 (kind, 描述)，順序跟 targets 一樣
        pub fn classify(
            &self,
            studio: Option<&Vec<u8>>,
            ext: &[Vec<u8>],
            targets: &[Vec<u8>],
            dual: &[bool],
        ) -> Result<Vec<(String, String)>, String> {
            let mut sample = String::new();
            if !ext.is_empty() {
                sample.push_str(&format!(
                    "第 1～{} 張是這次要遮的外部素材的參考圖（例如別的節目、綜藝節目、演唱會）：要判斷的畫面跟參考圖是同一個場景、佈景或節目，就是 external——就算那是別的節目的攝影棚或舞台也一樣。",
                    ext.len()
                ));
            }
            if studio.is_some() {
                sample.push_str(&format!(
                    "第 {} 張是本節目攝影棚的樣本（只拿來比對，不用判斷）。",
                    ext.len() + 1
                ));
            }
            let idx: Vec<String> = dual
                .iter()
                .enumerate()
                .filter(|(_, d)| **d)
                .map(|(i, _)| format!("第 {} 個", i + 1))
                .collect();
            let duals = if idx.is_empty() {
                "都是整張畫面。".to_string()
            } else {
                format!("{}是「雙框」畫面的左框（左框播素材、右框是棚內來賓，只截了左框），其他是整張畫面。", idx.join("、"))
            };
            let prompt = format!(
                "以下是台灣電視談話節目的畫面截圖，下方的標題條、字幕、台標都不用管。{sample}\n\
                 要判斷的畫面裡，{duals}\n\
                 請逐張判斷 kind：\n\
                 ours＝本節目自己的畫面：攝影棚（主持人、來賓、棚內佈景、棚內大螢幕或觸控螢幕，就算螢幕上在播別的東西也算），\
                 或本節目自己做的圖卡（名單、表格、文字整理、照片拼貼、社群貼文截圖加上標註圈選）；\n\
                 external＝播出的外部影片素材本身（例如演唱會、MV、綜藝節目、新聞畫面、訪談影片、活動現場）；\n\
                 unsure＝看不出來（例如可能是官方海報也可能是本節目做的圖卡）。不確定就回答 unsure。\n\
                 只回傳 JSON：{{\"targets\":[{{\"text\":\"一句話描述這張畫面\",\"kind\":\"external\"}}]}}，targets 依序共 {n} 個。",
                n = targets.len()
            );
            let mut refs: Vec<Vec<u8>> = ext.to_vec();
            refs.extend(studio.into_iter().cloned());
            let a = self.ask(prompt, &refs, targets, studio.is_some())?;
            Ok(a.kind.into_iter().zip(a.texts).collect())
        }

        /// 參考圖（同一個來源的靜圖）＋要判斷的幾格 → 每格的來源字是不是跟參考相同
        pub fn compare(&self, refs: &[Vec<u8>], targets: &[Vec<u8>]) -> Result<Answer, String> {
            let prompt = format!(
                "以下是台灣電視節目畫面右上角「來源標示」區域的截圖。來源標示是白色或灰色的小字，例如「翻攝 IG / 伊朗女忍者」「翻攝 Youtube 少康戰情室」「翻攝 抖音 / 中國辦公大樓空置」，也可能只有一行說明文字；截圖裡可能還有別台的台標、字幕，那些不算。\n\
                 第 1～{r} 張是參考圖（同一個來源）。第 {a}～{b} 張是要判斷的畫面。\n\
                 請先讀出參考圖的來源標示文字，再逐張判斷要判斷的畫面裡是否出現「完全相同」的來源標示（平台和主題都要相同；畫面內容、背景不同沒關係）。看不到任何來源標示就算不同。\n\
                 只回傳 JSON：{{\"ref\":\"參考圖的來源標示\",\"targets\":[{{\"text\":\"讀到的來源標示，沒有就空字串\",\"same\":true}}]}}，targets 依序共 {n} 個。",
                r = refs.len(),
                a = refs.len() + 1,
                b = refs.len() + targets.len(),
                n = targets.len()
            );
            self.ask(prompt, refs, targets, false)
        }

        /// 送出：題目＋參考圖＋要判斷的圖 → JSON 回答
        /// 每張圖前面都標上「第 N 張（參考圖／要判斷的畫面 j）」：只靠順序時，AI 會把附在參考圖後面的棚內樣本
        /// 當成第一張要判斷的畫面（11/07 重跑：targets 第一個都描述成「本節目主持人在棚內播報」，整批被擋掉）。
        /// `sample_last`：refs 的最後一張是本節目棚內樣本
        fn ask(
            &self,
            prompt: String,
            refs: &[Vec<u8>],
            targets: &[Vec<u8>],
            sample_last: bool,
        ) -> Result<Answer, String> {
            let b64 = |b: &Vec<u8>| base64::engine::general_purpose::STANDARD.encode(b);
            let mut parts = vec![serde_json::json!({ "text": prompt })];
            for (i, img) in refs.iter().enumerate() {
                let label = if sample_last && i + 1 == refs.len() {
                    format!(
                        "第 {} 張（本節目攝影棚樣本：只拿來比對，不用判斷，不要放進 targets）",
                        i + 1
                    )
                } else {
                    format!("第 {} 張（參考圖）", i + 1)
                };
                parts.push(serde_json::json!({ "text": label }));
                parts.push(serde_json::json!({ "inline_data": { "mime_type": "image/png", "data": b64(img) } }));
            }
            for (j, img) in targets.iter().enumerate() {
                parts.push(serde_json::json!({ "text": format!("第 {} 張（要判斷的畫面 {}，對應 targets 第 {} 個）", refs.len() + j + 1, j + 1, j + 1) }));
                parts.push(serde_json::json!({ "inline_data": { "mime_type": "image/png", "data": b64(img) } }));
            }
            let body = serde_json::json!({
                "contents": [{ "role": "user", "parts": parts }],
                "generationConfig": { "temperature": 0, "response_mime_type": "application/json" }
            });
            let url = format!(
                "https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent",
                self.model
            );
            let body = body.to_string();
            let mut tries = 0usize;
            let text = loop {
                if wait_turn(&self.stop) {
                    return Err("已停止".into());
                }
                let resp = ureq::post(&url)
                    .set("x-goog-api-key", &self.key)
                    .set("Content-Type", "application/json")
                    .timeout(Duration::from_secs(90))
                    .send_string(&body);
                match resp {
                    Ok(r) => break r.into_string().map_err(|e| e.to_string())?,
                    Err(ureq::Error::Status(code, r)) => {
                        if let Some(wait) = retry_delay(code, tries, r.header("Retry-After")) {
                            tries += 1;
                            if sleep_stoppable(&self.stop, wait) {
                                return Err("已停止".into());
                            }
                            continue;
                        }
                        let detail = r.into_string().unwrap_or_default();
                        let msg = serde_json::from_str::<serde_json::Value>(&detail)
                            .ok()
                            .and_then(|v| v["error"]["message"].as_str().map(String::from))
                            .unwrap_or(detail);
                        return Err(format!(
                            "Gemini 回應 {code}：{}",
                            msg.chars().take(300).collect::<String>()
                        ));
                    }
                    Err(e) => return Err(format!("連不到 Gemini：{e}")),
                }
            };
            let v: serde_json::Value =
                serde_json::from_str(&text).map_err(|e| format!("Gemini 回應看不懂：{e}"))?;
            let out = v["candidates"][0]["content"]["parts"][0]["text"]
                .as_str()
                .ok_or("Gemini 沒有回答")?;
            let a: serde_json::Value = serde_json::from_str(
                out.trim()
                    .trim_start_matches("```json")
                    .trim_end_matches("```")
                    .trim(),
            )
            .map_err(|e| format!("Gemini 回答不是 JSON：{e}"))?;
            let targets = a["targets"].as_array().cloned().unwrap_or_default();
            Ok(Answer {
                reference: a["ref"].as_str().unwrap_or("").to_string(),
                texts: targets
                    .iter()
                    .map(|t| t["text"].as_str().unwrap_or("").to_string())
                    .collect(),
                same: targets
                    .iter()
                    .map(|t| t["same"].as_bool().unwrap_or(false))
                    .collect(),
                // 來源字的題目沒有這個欄位 → false
                studio: targets
                    .iter()
                    .map(|t| t["studio"].as_bool().unwrap_or(false))
                    .collect(),
                ours: targets.iter().map(|t| t["ours"].as_bool()).collect(),
                kind: targets
                    .iter()
                    .map(|t| t["kind"].as_str().unwrap_or("").to_string())
                    .collect(),
            })
        }
    }

    /// ai.tsv：每行「位置<Tab>1|0<Tab>說明」
    pub fn load_cache(path: &Path) -> HashMap<String, (bool, String)> {
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| {
                let mut it = l.splitn(3, '\t');
                let k = it.next()?.to_string();
                let same = it.next()? == "1";
                Some((k, (same, it.next().unwrap_or("").to_string())))
            })
            .collect()
    }

    pub fn append_cache(path: &Path, key: &str, same: bool, note: &str) {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = writeln!(
                f,
                "{key}\t{}\t{}",
                if same { 1 } else { 0 },
                note.replace(['\t', '\n', '\r'], " ")
            );
        }
    }
}

// ───────────────────────── OCR ─────────────────────────

/// 資料夾裡的 bar_000000.png… 丟給 Windows 內建 OCR（zh-Hant-TW，幾條執行緒同時跑）→ 第幾張 → 文字
fn run_ocr(dir: &Path) -> Result<BTreeMap<usize, String>, String> {
    let mut imgs: Vec<(usize, PathBuf)> = std::fs::read_dir(dir)
        .map_err(|e| e.to_string())?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter_map(|p| {
            let k = p
                .file_stem()?
                .to_str()?
                .strip_prefix("bar_")?
                .parse()
                .ok()?;
            Some((k, p))
        })
        .collect();
    imgs.sort();
    if imgs.is_empty() {
        return Ok(BTreeMap::new());
    }
    let chunk = imgs.len().div_ceil(OCR_THREADS);
    let parts: Vec<Result<Vec<(usize, String)>, String>> = std::thread::scope(|sc| {
        let hs: Vec<_> = imgs
            .chunks(chunk)
            .map(|part| {
                sc.spawn(move || {
                    let engine = ocr::Engine::new()?;
                    part.iter()
                        .map(|(k, p)| {
                            let img = image::open(p)
                                .map_err(|e| format!("讀不到 {}：{e}", p.display()))?
                                .to_rgb8();
                            Ok((*k, engine.recognize(&img)?))
                        })
                        .collect()
                })
            })
            .collect();
        hs.into_iter()
            .map(|h| h.join().unwrap_or_else(|_| Err("OCR 執行緒當掉".into())))
            .collect()
    });
    let mut out = BTreeMap::new();
    for p in parts {
        out.extend(p?);
    }
    Ok(out)
}

#[cfg(windows)]
mod ocr {
    use keyword_title_core::autocut::image::RgbImage;
    use windows::core::HSTRING;
    use windows::Globalization::Language;
    use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
    use windows::Media::Ocr::OcrEngine;
    use windows::Storage::Streams::DataWriter;

    pub struct Engine(OcrEngine);

    impl Engine {
        pub fn new() -> Result<Engine, String> {
            let lang = Language::CreateLanguage(&HSTRING::from("zh-Hant-TW"))
                .map_err(|e| e.to_string())?;
            OcrEngine::TryCreateFromLanguage(&lang).map(Engine).map_err(|_| {
                "系統沒有繁體中文 OCR（zh-Hant-TW）。請到 Windows「設定 → 時間與語言 → 語言」新增「中文（台灣）」並安裝「光學字元辨識」。".to_string()
            })
        }

        /// 每行去掉空白、行與行用一個空格接起來
        pub fn recognize(&self, img: &RgbImage) -> Result<String, String> {
            let e = |e: windows::core::Error| format!("OCR 失敗：{e}");
            let (w, h) = img.dimensions();
            let mut bgra = Vec::with_capacity((w * h * 4) as usize);
            for p in img.pixels() {
                bgra.extend([p[2], p[1], p[0], 255]);
            }
            let writer = DataWriter::new().map_err(e)?;
            writer.WriteBytes(&bgra).map_err(e)?;
            let buf = writer.DetachBuffer().map_err(e)?;
            let bmp = SoftwareBitmap::CreateCopyFromBuffer(
                &buf,
                BitmapPixelFormat::Bgra8,
                w as i32,
                h as i32,
            )
            .map_err(e)?;
            let res = self.0.RecognizeAsync(&bmp).map_err(e)?.get().map_err(e)?;
            let mut lines = Vec::new();
            for line in res.Lines().map_err(e)? {
                lines.push(
                    line.Text()
                        .map_err(e)?
                        .to_string()
                        .chars()
                        .filter(|c| !c.is_whitespace())
                        .collect::<String>(),
                );
            }
            Ok(lines.join(" "))
        }
    }
}

#[cfg(not(windows))]
mod ocr {
    use keyword_title_core::autocut::image::RgbImage;

    /// 開發用（Mac）：沒有 Windows OCR。可以先把 Windows 跑出來的 .ocr.tsv 放進 .autocut 沿用。
    pub struct Engine;

    impl Engine {
        pub fn new() -> Result<Engine, String> {
            Err("OCR 只支援 Windows（使用 Windows 內建的繁體中文 OCR）".into())
        }

        pub fn recognize(&self, _img: &RgbImage) -> Result<String, String> {
            unreachable!()
        }
    }
}

// ───────────────────────── 出片 ─────────────────────────

fn marker_path(job: &RenderJob) -> PathBuf {
    job.work.join(format!("第{}段.done", job.n))
}

/// 之前出過這段（成品還在）→ 回傳當時的指紋
fn done_marker(job: &RenderJob) -> Option<String> {
    if !job.out.is_file() {
        return None;
    }
    std::fs::read_to_string(marker_path(job)).ok()
}

/// 串接成品：`成品資料夾\上傳\1020-3.mp4`（沒有日期時 `第3段.mp4`）。放子資料夾，
/// 成品跟側錄同資料夾時也不會被當成側錄檔
fn chain_out(cfg: &AutocutConfig, n: usize) -> PathBuf {
    let name = if cfg.date_tag.trim().is_empty() {
        format!("第{n}段.mp4")
    } else {
        format!("{}-{n}.mp4", video::sanitize_file_name(cfg.date_tag.trim()))
    };
    Path::new(&cfg.output_dir).join("上傳").join(name)
}

fn chain_marker(cfg: &AutocutConfig, n: usize) -> PathBuf {
    Path::new(&cfg.output_dir)
        .join(".autocut")
        .join(format!("第{n}段.chain.done"))
}

/// 已知內建兩顆以上 NVENC 硬體編碼晶片的 NVIDIA 顯卡型號關鍵字（如 Quadro P5000、RTX 4080/4090 等）。
/// Quadro P2000 等單晶片顯卡不在清單中，會自動維持單路出片，避免互搶 CPU 與編碼器。
fn has_dual_nvenc(gpu_name: &str) -> bool {
    let u = gpu_name.to_ascii_uppercase();
    const DUAL_NVENC_MODELS: [&str; 17] = [
        "P5000",
        "P6000",
        "GP100",
        "GV100",
        "RTX 4000",
        "RTX 5000",
        "RTX 6000",
        "RTX 8000",
        "RTX 4070 TI",
        "RTX 4080",
        "RTX 4090",
        "RTX 5070 TI",
        "RTX 5080",
        "RTX 5090",
        "A5000",
        "A6000",
        "L40",
    ];
    DUAL_NVENC_MODELS.iter().any(|m| u.contains(m))
}

/// 依本機 GPU（是否雙 NVENC）與 CPU 執行緒數自動決定同時出片路數（1 或 2）。
fn detect_render_workers() -> (usize, String) {
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    if threads < MIN_THREADS_FOR_PARALLEL {
        return (1, format!("{threads} 緒 CPU，維持單路"));
    }
    let gpu = command(Path::new("nvidia-smi"))
        .args(["--query-gpu=name", "--format=csv,noheader"])
        .stdin(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    if gpu.lines().any(has_dual_nvenc) {
        let name = gpu.lines().next().unwrap_or("NVIDIA").trim();
        (
            MAX_RENDER_WORKERS,
            format!("{name}（雙 NVENC）＋ {threads} 緒 CPU，啟用 {MAX_RENDER_WORKERS} 路平行出片"),
        )
    } else if !gpu.is_empty() {
        let name = gpu.lines().next().unwrap_or("NVIDIA").trim();
        (1, format!("{name}（單 NVENC），維持單路"))
    } else {
        (1, format!("{threads} 緒 CPU，維持單路"))
    }
}

fn render_loop(
    app: &AppHandle,
    shared: &Arc<Shared>,
    ffmpeg: &Path,
    ffprobe: &Path,
    cfg0: &AutocutConfig,
    rx: Receiver<Job>,
) {
    let (workers, hw_note) = detect_render_workers();
    shared.log(app, format!("出片並行偵測：{hw_note}"));
    let mut pending: VecDeque<Job> = Default::default();
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let mut active = 0usize;
    let mut handles: Vec<std::thread::JoinHandle<()>> = Vec::new();
    let mut need_check_all = false;

    let drain_done = |done_rx: &Receiver<()>, active: &mut usize| {
        while done_rx.try_recv().is_ok() {
            *active = active.saturating_sub(1);
        }
    };
    let wait_all_idle = |done_rx: &Receiver<()>,
                         active: &mut usize,
                         handles: &mut Vec<std::thread::JoinHandle<()>>| {
        while *active > 0 {
            if done_rx.recv().is_ok() {
                *active = active.saturating_sub(1);
            } else {
                break;
            }
        }
        for h in handles.drain(..) {
            let _ = h.join();
        }
    };

    loop {
        drain_done(&done_rx, &mut active);
        if pending.is_empty() {
            pending.extend(rx.try_iter());
        }
        let job = match pending.pop_front() {
            Some(j) => j,
            None => {
                // 還有背景出片在跑：不要死等它做完才接下一個工作（否則 2 路平行變單路）；
                // 輪詢收新工作或等完成通知，等全部閒下來且沒有新工作才檢查全集
                if active > 0 {
                    match rx.recv_timeout(Duration::from_millis(100)) {
                        Ok(j) => j,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            drain_done(&done_rx, &mut active);
                            continue;
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                } else {
                    for h in handles.drain(..) {
                        let _ = h.join();
                    }
                    if need_check_all {
                        need_check_all = false;
                        let latest = shared
                            .config
                            .lock()
                            .unwrap()
                            .clone()
                            .unwrap_or_else(|| cfg0.clone());
                        if shared.make_all.load(Ordering::SeqCst)
                            && !shared.all_held.load(Ordering::SeqCst)
                            && latest.only.is_none()
                            && !shared.stopped()
                        {
                            maybe_concat_all(app, shared, ffmpeg, ffprobe, &latest);
                        }
                    }
                    match rx.recv() {
                        Ok(j) => j,
                        Err(_) => break,
                    }
                }
            }
        };
        if shared.stopped() {
            break;
        }
        // 每個工作都用最新的設定（監看中改了 promo、閃白、編碼器要馬上用上）
        let latest = shared
            .config
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| cfg0.clone());
        match job {
            Job::CheckAll => {
                need_check_all = true;
            }
            Job::Segment(job) => {
                need_check_all = true;
                if workers <= 1 {
                    let n = job.n;
                    if render_one_segment(app, shared, ffprobe, ffmpeg, &job)
                        && shared.chain_ready(n).is_some()
                    {
                        shared
                            .chain_renders
                            .lock()
                            .unwrap()
                            .insert(n, Render::Queued);
                        run_chain(app, shared, ffmpeg, ffprobe, &latest, n);
                    }
                } else {
                    while active >= workers {
                        if done_rx.recv().is_ok() {
                            active = active.saturating_sub(1);
                        } else {
                            break;
                        }
                    }
                    let (app2, shared2) = (app.clone(), shared.clone());
                    let (ffmpeg2, ffprobe2) = (ffmpeg.to_path_buf(), ffprobe.to_path_buf());
                    let done2 = done_tx.clone();
                    active += 1;
                    handles.push(std::thread::spawn(move || {
                        let n = job.n;
                        if render_one_segment(&app2, &shared2, &ffprobe2, &ffmpeg2, &job)
                            && shared2.chain_ready(n).is_some()
                        {
                            shared2
                                .chain_renders
                                .lock()
                                .unwrap()
                                .insert(n, Render::Queued);
                            run_chain(&app2, &shared2, &ffmpeg2, &ffprobe2, &latest, n);
                        }
                        let _ = done2.send(());
                    }));
                }
            }
            Job::Chain(n) => {
                need_check_all = true;
                if workers <= 1 {
                    run_chain(app, shared, ffmpeg, ffprobe, &latest, n);
                } else {
                    while active >= workers {
                        if done_rx.recv().is_ok() {
                            active = active.saturating_sub(1);
                        } else {
                            break;
                        }
                    }
                    let (app2, shared2) = (app.clone(), shared.clone());
                    let (ffmpeg2, ffprobe2) = (ffmpeg.to_path_buf(), ffprobe.to_path_buf());
                    let done2 = done_tx.clone();
                    active += 1;
                    handles.push(std::thread::spawn(move || {
                        run_chain(&app2, &shared2, &ffmpeg2, &ffprobe2, &latest, n);
                        let _ = done2.send(());
                    }));
                }
            }
        }
        pending.extend(rx.try_iter());
    }
    wait_all_idle(&done_rx, &mut active, &mut handles);
    if need_check_all && !shared.stopped() {
        let latest = shared
            .config
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| cfg0.clone());
        if shared.make_all.load(Ordering::SeqCst)
            && !shared.all_held.load(Ordering::SeqCst)
            && latest.only.is_none()
        {
            maybe_concat_all(app, shared, ffmpeg, ffprobe, &latest);
        }
    }
}

/// 出一段正片；成功回傳 true
fn render_one_segment(
    app: &AppHandle,
    shared: &Arc<Shared>,
    ffprobe: &Path,
    ffmpeg: &Path,
    job: &RenderJob,
) -> bool {
    {
        let n = job.n;
        shared
            .renders
            .lock()
            .unwrap()
            .insert(n, Render::Rendering(0.0));
        shared.publish(app);
        let r = shared.stage(
            app,
            &format!("輸出第 {n} 段（去交錯、遮蓋、編碼）"),
            || render_segment(app, shared, ffmpeg, job),
        );
        let r = r.and_then(|_| verify_length(ffprobe, &job.out, job.duration()));
        let ok = r.is_ok();
        match r {
            Ok(()) => {
                if let Err(e) = std::fs::write(marker_path(job), &job.fingerprint) {
                    shared.log(
                        app,
                        format!("★ 第 {n} 段的出片紀錄寫不進去（下次可能會重出）：{e}"),
                    );
                }
                let output = job.out.display().to_string();
                shared.renders.lock().unwrap().insert(
                    n,
                    Render::Done {
                        output: output.clone(),
                        fingerprint: job.fingerprint.clone(),
                    },
                );
                shared.log(app, format!("第 {n} 段完成：{output}"));
                let _ = app.emit(
                    "autocut-done",
                    Done {
                        n,
                        path: output,
                        chain: false,
                        chapters: Vec::new(),
                    },
                );
            }
            Err(e) => {
                let e = if shared.stopped() {
                    "已停止".to_string()
                } else {
                    e
                };
                shared.log(app, format!("★ 第 {n} 段輸出失敗：{e}"));
                shared.renders.lock().unwrap().insert(n, Render::Failed(e));
                shared.write_report_now();
            }
        }
        shared.publish(app);
        ok
    }
}

/// 第 n 段正片後面接 YT／promo，輸出上傳用的成品
fn run_chain(
    app: &AppHandle,
    shared: &Arc<Shared>,
    ffmpeg: &Path,
    ffprobe: &Path,
    cfg: &AutocutConfig,
    n: usize,
) {
    // 排隊時設定可能被改掉（取消串接、YT 清掉）
    let Some((chain, seg_out, fp)) = shared.chain_ready(n) else {
        shared.chain_renders.lock().unwrap().remove(&n);
        shared.publish(app);
        return;
    };
    let out = chain_out(cfg, n);
    if out.is_file()
        && std::fs::read_to_string(chain_marker(cfg, n))
            .ok()
            .as_deref()
            == Some(fp.as_str())
    {
        shared.chain_renders.lock().unwrap().insert(
            n,
            Render::Done {
                output: out.display().to_string(),
                fingerprint: fp,
            },
        );
        shared.publish(app);
        return;
    }
    shared
        .chain_renders
        .lock()
        .unwrap()
        .insert(n, Render::Rendering(0.0));
    shared.publish(app);
    let videos = (!chain.videos.is_empty()).then(|| {
        if chain.videos.len() == 1 {
            "影片".to_string()
        } else {
            format!("影片 {} 支", chain.videos.len())
        }
    });
    let promo = (chain.promo != 0).then(|| format!("promo {} 秒", chain.promo));
    let what = [videos, promo]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("＋");
    let r = shared.stage(app, &format!("串接第 {n} 段（{what}）"), || {
        render_chain(app, shared, ffmpeg, ffprobe, cfg, n, &chain, &seg_out, &out)
    });
    match r {
        Ok(()) => {
            if let Err(e) = std::fs::write(chain_marker(cfg, n), &fp) {
                shared.log(
                    app,
                    format!("★ 第 {n} 段的串接紀錄寫不進去（下次可能會重接）：{e}"),
                );
            }
            let output = out.display().to_string();
            shared.chain_renders.lock().unwrap().insert(
                n,
                Render::Done {
                    output: output.clone(),
                    fingerprint: fp,
                },
            );
            shared.log(app, format!("第 {n} 段串接完成：{output}"));
            let _ = app.emit(
                "autocut-done",
                Done {
                    n,
                    path: output,
                    chain: true,
                    chapters: Vec::new(),
                },
            );
        }
        Err(e) => {
            let e = if shared.stopped() {
                "已停止".to_string()
            } else {
                e
            };
            shared.log(app, format!("★ 第 {n} 段串接失敗：{e}"));
            shared
                .chain_renders
                .lock()
                .unwrap()
                .insert(n, Render::Failed(e));
            shared.write_report_now();
        }
    }
    shared.publish(app);
    // 串接途中設定又改了 → 再排一次
    if !shared.stopped() {
        shared.queue_chain(n, false);
    }
}

fn probe(ffprobe: &Path, path: &str) -> Result<video::ProbeInfo, String> {
    let out = command(ffprobe)
        .args(video::probe_args(path))
        .stdin(Stdio::null())
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!(
            "讀不到 {path}：{}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    video::parse_probe_json(&String::from_utf8_lossy(&out.stdout))
}

fn clip_of(
    ffprobe: &Path,
    path: &str,
    label: &str,
    join: Join,
    start: Option<f64>,
    end: Option<f64>,
) -> Result<Clip, String> {
    if !Path::new(path).is_file() {
        return Err(format!("找不到「{label}」的檔案：{path}"));
    }
    let info = probe(ffprobe, path)?;
    Ok(Clip {
        path: path.to_string(),
        duration: info.duration,
        has_audio: info.has_audio,
        start,
        end,
        join,
        signature: Some(info.copy_signature),
        label: Some(label.to_string()),
        gain_db: 0.0,
    })
}

fn promo_path(cfg: &AutocutConfig, secs: u32) -> Result<&str, String> {
    let p = if secs == 20 {
        &cfg.promo_20
    } else {
        &cfg.promo_45
    };
    if p.trim().is_empty() {
        return Err(format!("設定頁還沒指定 {secs} 秒 promo 的檔案"));
    }
    Ok(p)
}

/// promo 先轉成跟正片一樣的規格（存在 .autocut，promo 檔沒換就只轉一次）：只接 promo 時
/// 畫面能直接複製串接，幾秒就好，不用把整段正片重新編碼
fn promo_like(
    app: &AppHandle,
    shared: &Arc<Shared>,
    ffmpeg: &Path,
    ffprobe: &Path,
    cfg: &AutocutConfig,
    secs: u32,
    seg: &Clip,
) -> Result<String, String> {
    let src = promo_path(cfg, secs)?;
    let info = probe(ffprobe, src)?;
    let Some(want) = seg.signature.as_deref() else {
        return Ok(src.to_string());
    };
    if want == info.copy_signature {
        return Ok(src.to_string());
    }
    // 轉好的檔跟正片規格一字不差才算數（不然串接會退回整段重新編碼）
    let spec_of = |p: &Path| {
        probe(ffprobe, &p.display().to_string())
            .map(|i| i.copy_signature)
            .unwrap_or_default()
    };
    let dst = Path::new(&cfg.output_dir).join(".autocut").join(format!(
        "promo{secs}-{}.mp4",
        want.bytes().map(u64::from).sum::<u64>()
    ));
    let tag = dst.with_extension("src.txt");
    let mtime = std::fs::metadata(src)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());
    let stamp = format!("{src}\n{mtime}");
    if dst.is_file() && std::fs::read_to_string(&tag).ok().as_deref() == Some(stamp.as_str()) {
        let got = spec_of(&dst);
        if got == want {
            return Ok(dst.display().to_string());
        }
        shared.log(
            app,
            format!("之前轉好的 promo {secs} 秒規格跟正片不同（{got} ≠ {want}），重轉"),
        );
    }
    // 照正片的 profile 轉：顯卡預設 Main、CPU 預設 High，不指定的話退回 CPU 就對不上
    let profile = match want.split('|').nth(1) {
        Some("Main") => Some("main"),
        Some("High") => Some("high"),
        Some("Baseline" | "Constrained Baseline") => Some("baseline"),
        _ => None,
    };
    let profile_args: Vec<&str> = profile.map_or(Vec::new(), |p| vec!["-profile:v", p]);
    let tmp = dst.with_extension("part.mp4");
    let base: Vec<String> = [
        "-hide_banner", "-y", "-loglevel", "error", "-i", src,
        "-vf", "scale=1920:1080:force_original_aspect_ratio=decrease:out_color_matrix=bt709:out_range=tv,pad=1920:1080:(ow-iw)/2:(oh-ih)/2,setsar=1,fps=30000/1001,format=yuv420p,setparams=colorspace=bt709:range=tv",
    ]
    .map(String::from)
    .to_vec();
    let tail_for = |audio_codec: &str| -> Vec<String> {
        [
            "-c:a",
            audio_codec,
            "-b:a",
            "192k",
            "-ar",
            "48000",
            "-ac",
            "2",
            "-movflags",
            "+faststart",
            "-progress",
            "pipe:1",
            "-nostats",
        ]
        .map(String::from)
        .to_vec()
    };
    // 跟 render_segment 同一組編碼參數（p2 兼顧畫質與速度，SPS/PPS 與正片一致）
    let run = |enc: &[&str], audio_codec: &str| {
        let mut a = base.clone();
        a.extend(enc.iter().map(|s| s.to_string()));
        a.extend(profile_args.iter().map(|s| s.to_string()));
        a.extend(tail_for(audio_codec));
        a.push(tmp.display().to_string());
        run_ffmpeg(shared, ffmpeg, &a, info.duration, &mut |_| {})
    };
    let nvenc_promo = [
        "-c:v",
        "h264_nvenc",
        "-preset",
        "p2",
        "-b:v",
        "12M",
        "-pix_fmt",
        "yuv420p",
    ];
    let x264_promo = [
        "-c:v", "libx264", "-preset", "veryfast", "-crf", "20", "-pix_fmt", "yuv420p",
    ];
    let r = shared.stage(
        app,
        &format!("promo {secs} 秒轉成正片規格（只做一次）"),
        || {
            let ac = preferred_audio_codec();
            run(&nvenc_promo, ac)
                .or_else(|_| {
                    if ac != "aac" {
                        run(&nvenc_promo, "aac")
                    } else {
                        Err(String::new())
                    }
                })
                .or_else(|e| {
                    shared.log(
                        app,
                        format!(
                            "promo {secs} 秒用顯卡轉檔失敗，改用 CPU：{}",
                            e.lines().last().unwrap_or("")
                        ),
                    );
                    run(&x264_promo, "aac")
                })
        },
    );
    if let Err(e) = r {
        let _ = std::fs::remove_file(&tmp);
        shared.log(
            app,
            format!("★ promo 轉檔失敗，這段串接改成整段重新編碼（比較慢）：{e}"),
        );
        return Ok(src.to_string());
    }
    let got = spec_of(&tmp);
    if got != want {
        let _ = std::fs::remove_file(&tmp);
        shared.log(app, format!("★ promo {secs} 秒轉完規格還是跟正片不同（{got} ≠ {want}），這段串接改成整段重新編碼（比較慢）"));
        return Ok(src.to_string());
    }
    std::fs::rename(&tmp, &dst).map_err(|e| e.to_string())?;
    if let Err(e) = std::fs::write(&tag, stamp) {
        shared.log(
            app,
            format!("★ promo {secs} 秒的轉檔紀錄寫不進去（下次會再轉一次）：{e}"),
        );
    }
    Ok(dst.display().to_string())
}

/// 正片 →（閃白）→ 影片（一支或好幾支）→（直接接）→ promo。正片已經 +6dB、壓過水印，這裡都不再加
#[allow(clippy::too_many_arguments)]
fn render_chain(
    app: &AppHandle,
    shared: &Arc<Shared>,
    ffmpeg: &Path,
    ffprobe: &Path,
    cfg: &AutocutConfig,
    n: usize,
    chain: &Chain,
    seg_out: &str,
    out: &Path,
) -> Result<(), String> {
    let mut clips = vec![clip_of(
        ffprobe,
        seg_out,
        &format!("第 {n} 段"),
        Join::Cut,
        None,
        None,
    )?];
    for (i, v) in chain.videos.iter().enumerate() {
        let label = if chain.videos.len() == 1 {
            "影片".to_string()
        } else {
            format!("影片 {}", i + 1)
        };
        clips.push(clip_of(
            ffprobe,
            &v.path,
            &label,
            if v.flash { Join::Flash } else { Join::Cut },
            v.start,
            v.end,
        )?);
    }
    if chain.promo != 0 {
        let p = promo_like(app, shared, ffmpeg, ffprobe, cfg, chain.promo, &clips[0])?;
        clips.push(clip_of(
            ffprobe,
            &p,
            &format!("Promo {} 秒", chain.promo),
            Join::Cut,
            None,
            None,
        )?);
    }
    let dir = out.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).map_err(|e| format!("無法建立 {}：{e}", dir.display()))?;
    let tmp = out.with_extension("part.mp4");
    let spec = RenderSpec {
        clips,
        transition: cfg.transition,
        width: W,
        height: H,
        fps: "30000/1001".into(),
        encoder: cfg.encoder.unwrap_or(Encoder::X264),
        output: tmp.display().to_string(),
    };
    let list = Path::new(&cfg.output_dir)
        .join(".autocut")
        .join(format!("第{n}段.chain.txt"));
    let r = render_spec(app, shared, ffmpeg, ffprobe, spec, &list, &mut |p| {
        shared
            .chain_renders
            .lock()
            .unwrap()
            .insert(n, Render::Rendering(p));
    });
    if let Err(e) = r {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    std::fs::rename(&tmp, out).map_err(|e| format!("無法寫入 {}：{e}", out.display()))
}

/// 用影片頁同一套參數輸出。能直接複製畫面就走快速模式；硬體編碼失敗退回 CPU
fn render_spec(
    app: &AppHandle,
    shared: &Arc<Shared>,
    ffmpeg: &Path,
    ffprobe: &Path,
    mut spec: RenderSpec,
    list: &Path,
    on_progress: &mut dyn FnMut(f64),
) -> Result<(), String> {
    let total = video::output_duration(&spec);
    let mut progress = |p: f64| {
        on_progress(p);
        shared.publish(app);
    };
    if video::can_copy_video(&spec) {
        std::fs::write(list, video::concat_list(&spec)).map_err(|e| e.to_string())?;
        let r = run_ffmpeg(
            shared,
            ffmpeg,
            &video::build_copy_args(&spec, &list.display().to_string()),
            total,
            &mut progress,
        );
        let _ = std::fs::remove_file(list);
        return r;
    }
    // 有閃白：先試只重編閃白附近、其他直接複製；不適用或失敗就照原本整支重編
    let work = list.with_extension("smart");
    let smart = smart_render(
        &|m| shared.log(app, m),
        shared,
        ffmpeg,
        ffprobe,
        &spec,
        &work,
        &mut progress,
    );
    let _ = std::fs::remove_dir_all(&work);
    match smart {
        Ok(true) => return Ok(()),
        Ok(false) => {}
        Err(e) if shared.stopped() || shared.all_cancel.load(Ordering::SeqCst) => return Err(e),
        Err(e) => {
            let _ = std::fs::remove_file(&spec.output);
            shared.log(
                app,
                format!(
                    "只重編閃白附近的做法失敗，改成整支重新編碼（比較慢）：{}",
                    e.lines().last().unwrap_or("")
                ),
            );
            progress(0.0);
        }
    }
    match run_ffmpeg(
        shared,
        ffmpeg,
        &video::build_render_args(&spec)?,
        total,
        &mut progress,
    ) {
        // 使用者按停止（整個停、只停全集）砍掉的不是編碼失敗，不要改用 CPU 重跑
        Err(e)
            if spec.encoder != Encoder::X264
                && !shared.stopped()
                && !shared.all_cancel.load(Ordering::SeqCst) =>
        {
            shared.log(
                app,
                format!(
                    "{} 編碼失敗，改用 CPU：{}",
                    spec.encoder.label(),
                    e.lines().last().unwrap_or("")
                ),
            );
            spec.encoder = Encoder::X264;
            run_ffmpeg(
                shared,
                ffmpeg,
                &video::build_render_args(&spec)?,
                total,
                &mut progress,
            )
        }
        r => r,
    }
}

/// 跑一支 ffmpeg（停止鍵砍得到），`-progress pipe:1` 的進度每半秒回報一次
fn run_ffmpeg(
    shared: &Shared,
    ffmpeg: &Path,
    args: &[String],
    total: f64,
    on_progress: &mut dyn FnMut(f64),
) -> Result<(), String> {
    let mut child = command(ffmpeg)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("無法執行 ffmpeg：{e}"))?;
    let stdout = child.stdout.take().unwrap();
    let err_tail = collect_stderr(child.stderr.take().unwrap());
    let is_all = shared.all_progress.lock().unwrap().is_some();
    let child_id = shared.register_render_child(child, is_all);
    let mut last = Instant::now();
    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
        if let Some(t) = video::parse_progress_line(&line) {
            if last.elapsed() > Duration::from_millis(500) && total > 0.0 {
                last = Instant::now();
                on_progress((t / total).clamp(0.0, 1.0));
            }
        }
    }
    let status = shared.take_render_child(child_id).map(|mut c| c.wait());
    match status {
        Some(Ok(s)) if s.success() => Ok(()),
        _ => Err(err_tail.join().unwrap_or_default()),
    }
}

/// Windows 優先使用系統內建 Media Foundation AAC（實測比 ffmpeg 內建 aac 快約 4 倍）；失敗會自動退回 aac
fn preferred_audio_codec() -> &'static str {
    if cfg!(windows) {
        "aac_mf"
    } else {
        "aac"
    }
}

/// 各段成品的顯示卡編碼參數（p2 實測在 Pascal P2000/P5000 上比 p5 快約 1.8 倍且 12M 畫質一致）。
/// 聰明輸出重編的小段也用這組，檔頭（SPS／PPS）才會一模一樣、接得起來
const SEG_NVENC: [&str; 10] = [
    "-c:v",
    "h264_nvenc",
    "-preset",
    "p2",
    "-b:v",
    "12M",
    "-pix_fmt",
    "yuv420p",
    "-r",
    "30000/1001",
];

/// 估進度用：最後合成（畫面、聲音都直接複製，一小時多的全集約 20 秒）佔整個的比例；
/// 前面主要在等聲音編碼（約 5 分鐘）
const SMART_MUX_SHARE: f64 = 0.1;

fn probe_stream(ffprobe: &Path, path: &str) -> Result<smart_render::StreamInfo, String> {
    let out = command(ffprobe)
        .args(smart_render::stream_probe_args(path))
        .output()
        .map_err(|e| format!("無法執行 ffprobe：{e}"))?;
    smart_render::parse_stream_probe(&String::from_utf8_lossy(&out.stdout))
        .map_err(|e| format!("{path}：{e}"))
}

/// 只重編閃白附近、其他畫面直接複製（見 core 的 smart_render）。
/// 舊版（v0.6.48 以前）段落成品未標註 bt709 色彩標籤且用 p5，重編小段時比對 reference 選用
const SEG_NVENC_LEGACY: &[&str] = &[
    "-c:v",
    "h264_nvenc",
    "-preset",
    "p5",
    "-b:v",
    "12M",
    "-pix_fmt",
    "yuv420p",
    "-r",
    "30000/1001",
];

fn smart_nvenc_args(reference: &smart_render::StreamInfo) -> Vec<String> {
    let base: &[&str] = if reference.color_space == "bt709" {
        &SEG_NVENC
    } else {
        SEG_NVENC_LEGACY
    };
    let mut out: Vec<String> = base.iter().map(|s| s.to_string()).collect();
    if reference.color_space == "bt709" {
        out.extend(
            [
                "-colorspace",
                "bt709",
                "-color_primaries",
                "bt709",
                "-color_trc",
                "bt709",
                "-color_range",
                "tv",
            ]
            .into_iter()
            .map(String::from),
        );
    }
    out
}

/// 給影片頁（video.rs）共用的聰明輸出取消把柄
pub(crate) struct SmartCancel(Arc<Shared>);

impl SmartCancel {
    pub(crate) fn new() -> Self {
        Self(Arc::new(Shared::default()))
    }

    pub(crate) fn cancel(&self) {
        self.0.stop.store(true, Ordering::SeqCst);
        let children: Vec<Child> = self
            .0
            .render_children
            .lock()
            .unwrap()
            .drain()
            .map(|(_, c)| c)
            .collect();
        for mut c in children {
            let _ = c.kill();
        }
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.0.stopped()
    }
}

/// 給影片頁（video.rs）共用的聰明輸出：有閃白或結尾裁切時只重編接點附近，其餘畫面直接複製。
/// Ok(false) 表示不適用，由呼叫端退回整支重編。
pub(crate) fn smart_render_video(
    cancel: &SmartCancel,
    ffmpeg: &Path,
    ffprobe: &Path,
    spec: &RenderSpec,
    work: &Path,
    progress: &mut dyn FnMut(f64),
) -> Result<bool, String> {
    let r = smart_render(&|_| {}, &cancel.0, ffmpeg, ffprobe, spec, work, progress);
    let _ = std::fs::remove_dir_all(work);
    r
}

/// 供 video.rs 共用：Windows 優先使用硬體／系統內建 `aac_mf`。
pub(crate) fn default_audio_codec() -> &'static str {
    preferred_audio_codec()
}

/// Ok(false)＝不適用（例如各段不是顯示卡編的），照原本整支重編；Err＝做到一半失敗
fn smart_render(
    log: &dyn Fn(String),
    shared: &Shared,
    ffmpeg: &Path,
    ffprobe: &Path,
    spec: &RenderSpec,
    work: &Path,
    progress: &mut dyn FnMut(f64),
) -> Result<bool, String> {
    if spec.encoder != Encoder::Nvenc {
        return Ok(false);
    }
    let Some(fd) = smart_render::frame_secs(&spec.fps) else {
        return Ok(false);
    };
    if spec.clips.is_empty() {
        return Ok(false);
    }
    // 預先探測全部素材規格，挑第一支符合目標解析度／幀率的 NVIDIA 編碼檔當參考基準
    let mut infos = Vec::with_capacity(spec.clips.len());
    for clip in &spec.clips {
        infos.push(probe_stream(ffprobe, &clip.path)?);
    }
    let Some(reference) = infos
        .iter()
        .find(|info| {
            info.encoder.ends_with("h264_nvenc")
                && info.codec == "h264"
                && info.width == spec.width
                && info.height == spec.height
                && info.pix_fmt == "yuv420p"
                && info.frame_rate == spec.fps
                && !info.extradata_hash.is_empty()
        })
        .cloned()
    else {
        return Ok(false);
    };
    let mut media = Vec::with_capacity(spec.clips.len());
    for (clip, info) in spec.clips.iter().zip(&infos) {
        let mut m = smart_render::Media {
            frames: info.frames,
            ..Default::default()
        };
        if smart_render::is_copyable(clip, info, &reference, spec) {
            let out = command(ffprobe)
                .args(smart_render::keyframe_probe_args_for(
                    &clip.path,
                    clip.trim_end(),
                    clip.duration,
                ))
                .output()
                .map_err(|e| format!("無法執行 ffprobe：{e}"))?;
            if let Some(k) = smart_render::parse_keyframes(
                &String::from_utf8_lossy(&out.stdout),
                &info.time_base,
                &spec.fps,
            ) {
                m.keyframes = k;
                m.copyable = true;
            }
        }
        media.push(m);
    }
    let Some(parts) = smart_render::plan(spec, &media) else {
        return Ok(false);
    };
    let _ = std::fs::remove_dir_all(work);
    std::fs::create_dir_all(work).map_err(|e| format!("無法建立 {}：{e}", work.display()))?;

    let run_secs = |run: &[smart_render::RunPart]| -> f64 {
        run.iter()
            .map(|p| {
                let c = &spec.clips[p.clip];
                let a = p.from.map_or(0.0, |f| f as f64 * fd);
                let b = p.to.map_or(c.used_duration(), |t| t as f64 * fd);
                (b - a).max(0.0)
            })
            .sum()
    };
    let total_secs = video::output_duration(spec);

    // 聲音：規格都一樣且沒裁切／增益就直接複製（1～2 秒完成），否則才重編（Windows 優先用 aac_mf）
    let t_start = Instant::now();
    let audio_path = work.join("audio.m4a");
    let audio_copy = smart_render::can_copy_audio(spec);
    let audio_cmd_args = if audio_copy {
        let audio_list = work.join("audio.list.txt");
        std::fs::write(&audio_list, smart_render::audio_concat_list(spec))
            .map_err(|e| e.to_string())?;
        smart_render::audio_copy_args(
            &audio_list.display().to_string(),
            &audio_path.display().to_string(),
        )
    } else {
        smart_render::audio_args_with_codec(
            spec,
            preferred_audio_codec(),
            &audio_path.display().to_string(),
        )
    };
    let mut audio = KillOnDrop(Some(
        command(ffmpeg)
            .args(&audio_cmd_args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("無法執行 ffmpeg：{e}"))?,
    ));
    let (audio_err, audio_at) = {
        let child = audio.0.as_mut().ok_or("聲音沒有開始做")?;
        let err = collect_stderr(child.stderr.take().ok_or("讀不到 ffmpeg 輸出")?);
        let out = child.stdout.take().ok_or("讀不到 ffmpeg 輸出")?;
        let at = Arc::new(Mutex::new(0.0f64));
        let at2 = at.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if let Some(t) = video::parse_progress_line(&line) {
                    *at2.lock().unwrap() = t;
                }
            }
        });
        (err, at)
    };
    // 進度跟著聲音走（最久的那一步），最後合成佔 SMART_MUX_SHARE
    let audio_progress = || {
        (*audio_at.lock().unwrap() / total_secs.max(1.0)).clamp(0.0, 1.0) * (1.0 - SMART_MUX_SHARE)
    };

    let mut files: Vec<smart_render::ListEntry> = Vec::new();
    // 各步驟花的時間（切開、重編、等聲音、合成），記在 log 裡
    let (mut t_split, mut t_enc) = (0.0, 0.0);
    let mut pos: u64 = 0;
    let mut copied: u64 = 0;
    // 閃白接進來的素材，整支重編時最後被吃掉幾格（從開頭的試做量到）：後面再閃白的，
    // 少那一格閃白會早一格結束；後面直接接的，後面的畫面會早一格
    let mut drops: HashMap<usize, u64> = HashMap::new();
    for (k, part) in parts.iter().enumerate() {
        match part {
            smart_render::Part::Copy { clip, from, to } => {
                let m = &media[*clip];
                let path = &spec.clips[*clip].path;
                let piece = if *from == 0 && *to == m.frames {
                    (path.clone(), probe_stream(ffprobe, path)?.start)
                } else {
                    let cuts: Vec<u64> = [*from, *to]
                        .into_iter()
                        .filter(|&f| f > 0 && f < m.frames)
                        .collect();
                    let pattern = work.join(format!("c{clip}_%d.mp4"));
                    let t = Instant::now();
                    run_ffmpeg(
                        shared,
                        ffmpeg,
                        &smart_render::split_args(path, &cuts, &pattern.display().to_string()),
                        m.frames as f64 * fd,
                        &mut |_| progress(audio_progress()),
                    )?;
                    t_split += t.elapsed().as_secs_f64();
                    let idx = usize::from(*from > 0);
                    let piece = work.join(format!("c{clip}_{idx}.mp4"));
                    // 立刻刪掉不需要的頭／尾切片（例如被砍掉的 promo／YT 片段），省暫存空間
                    for drop_idx in 0..=cuts.len() {
                        if drop_idx != idx {
                            let _ =
                                std::fs::remove_file(work.join(format!("c{clip}_{drop_idx}.mp4")));
                        }
                    }
                    let got = probe_stream(ffprobe, &piece.display().to_string())?;
                    if got.frames != to - from || got.extradata_hash != reference.extradata_hash {
                        return Err(format!(
                            "{path} 切出來的畫面不對（{} 格，應該 {} 格）",
                            got.frames,
                            to - from
                        ));
                    }
                    (piece.display().to_string(), got.start)
                };
                files.push(smart_render::ListEntry {
                    path: piece.0,
                    frames: to - from,
                    start: piece.1,
                });
                pos += to - from;
                copied += to - from;
            }
            smart_render::Part::Run(_) => {
                let out = work.join(format!("r{k}.mp4"));
                let run_start = pos as f64 * fd;
                let (mut run, target) = smart_render::with_lookahead(spec, &parts, k);
                for p in run.iter_mut() {
                    if let (Some(_), None, Some(&d)) = (p.from, p.to, drops.get(&p.clip)) {
                        if spec.clips[p.clip].end.is_none() {
                            p.to = Some(media[p.clip].frames - d);
                        }
                    }
                }
                let mut enc = smart_nvenc_args(&reference);
                let t = Instant::now();
                // 後面接直接複製的：先試做一次（不編碼）找出切點，小段只留到切點前一格
                let want = match &target {
                    Some(tg) => {
                        let hashes = |args: Vec<String>| -> Result<Vec<String>, String> {
                            let o = command(ffmpeg)
                                .args(args)
                                .stdin(Stdio::null())
                                .output()
                                .map_err(|e| format!("無法執行 ffmpeg：{e}"))?;
                            if !o.status.success() {
                                return Err(String::from_utf8_lossy(&o.stderr).trim().to_string());
                            }
                            Ok(smart_render::parse_framemd5(&String::from_utf8_lossy(
                                &o.stdout,
                            )))
                        };
                        let got = hashes(smart_render::run_hash_args(spec, &run, run_start)?)?;
                        let src = hashes(smart_render::source_hash_args(
                            &spec.clips[tg.clip].path,
                            tg.frame,
                            tg.frames,
                            &spec.fps,
                        ))?;
                        let n = smart_render::find_cut(&got, &src).ok_or_else(|| {
                            format!(
                                "找不到閃白小段跟直接複製的畫面從哪一格接（畫面靜止或對不上）：\
                                 試做 {} 格、比對 {} 格，第一格出現在 {:?}",
                                got.len(),
                                src.len(),
                                src.first().and_then(|h| got.iter().position(|g| g == h))
                            )
                        })?;
                        // 試做到最後吃掉幾格：多做的 tg.frames 格應該全部在，少的就是被吃掉的
                        let tail = (got.len() as u64).checked_sub(n as u64);
                        let d = tail
                            .and_then(|t| tg.frames.checked_sub(t))
                            .filter(|&d| d <= 1);
                        let Some(d) = d else {
                            return Err(format!(
                                "閃白小段試做的格數不對（{} 格，切點在第 {n} 格，多做 {} 格）",
                                got.len(),
                                tg.frames
                            ));
                        };
                        drops.insert(tg.clip, d);
                        enc.extend(["-frames:v".to_string(), n.to_string()]);
                        Some(n as u64)
                    }
                    None => None,
                };
                let args = smart_render::run_args(
                    spec,
                    &run,
                    run_start,
                    &enc,
                    &out.display().to_string(),
                )?;
                run_ffmpeg(shared, ffmpeg, &args, run_secs(&run), &mut |_| {
                    progress(audio_progress())
                })?;
                t_enc += t.elapsed().as_secs_f64();
                let got = probe_stream(ffprobe, &out.display().to_string())?;
                if got.extradata_hash != reference.extradata_hash || got.frames == 0 {
                    return Err("重編的小段跟各段成品的編碼規格不同，接不起來".into());
                }
                if want.is_some_and(|n| n != got.frames) {
                    return Err(format!(
                        "重編的小段 {} 格，應該 {} 格",
                        got.frames,
                        want.unwrap_or(0)
                    ));
                }
                files.push(smart_render::ListEntry {
                    path: out.display().to_string(),
                    frames: got.frames,
                    start: got.start,
                });
                pos += got.frames;
            }
        }
    }

    // 等聲音做完：放進 render_children，停止鍵砍得到
    let t = Instant::now();
    let audio_child = audio.0.take().ok_or("聲音沒有開始做")?;
    let is_all = shared.all_progress.lock().unwrap().is_some();
    let audio_id = shared.register_render_child(audio_child, is_all);
    let status = loop {
        let st = match shared.render_children.lock().unwrap().get_mut(&audio_id) {
            Some(c) => c.try_wait().map_err(|e| e.to_string())?,
            None => return Err("聲音被中斷了".into()),
        };
        if let Some(s) = st {
            shared.take_render_child(audio_id);
            break s;
        }
        progress(audio_progress());
        std::thread::sleep(Duration::from_millis(200));
    };
    if !status.success() {
        let err = audio_err.join().unwrap_or_default();
        // 若 Windows 的 aac_mf 或直拷異常，退回內建 aac 重編一次，確保不會整支全集失敗
        if !shared.stopped() && !shared.all_cancel.load(Ordering::SeqCst) {
            log(format!(
                "快速音訊處理失敗，改用內建 aac 重編：{}",
                err.lines().last().unwrap_or("")
            ));
            run_ffmpeg(
                shared,
                ffmpeg,
                &smart_render::audio_args(spec, &audio_path.display().to_string()),
                total_secs,
                &mut |_| {},
            )?;
        } else {
            return Err(err);
        }
    }
    let t_audio = t.elapsed().as_secs_f64();

    let list = work.join("list.txt");
    std::fs::write(&list, smart_render::concat_list(&files, &spec.fps))
        .map_err(|e| e.to_string())?;
    let t = Instant::now();
    run_ffmpeg(
        shared,
        ffmpeg,
        &smart_render::mux_args(
            &list.display().to_string(),
            &audio_path.display().to_string(),
            &spec.output,
        ),
        total_secs,
        &mut |p| progress(1.0 - SMART_MUX_SHARE + SMART_MUX_SHARE * p),
    )?;
    let t_mux = t.elapsed().as_secs_f64();
    // 成品畫格數要剛好是各部分相加，長度跟整支重編算的差不到 1 秒
    let got = probe_stream(ffprobe, &spec.output)?;
    let len = pos as f64 * fd;
    if got.frames != pos || (len - total_secs).abs() > 1.0 {
        return Err(format!(
            "合成出來 {} 格（應該 {pos} 格）、{len:.2} 秒（應該 {total_secs:.2} 秒）",
            got.frames
        ));
    }
    log(format!(
        "只重編閃白附近：直接複製 {:.1} 分鐘、重新編碼 {:.0} 秒，共 {:.0} 秒\
         （切開 {t_split:.0} 秒、重編 {t_enc:.0} 秒、再等聲音 {t_audio:.0} 秒、合成 {t_mux:.0} 秒）",
        copied as f64 * fd / 60.0,
        (pos - copied) as f64 * fd,
        t_start.elapsed().as_secs_f64()
    ));
    progress(1.0);
    Ok(true)
}

/// 做到一半出錯（或按停止）時，另外跑的聲音也要一起停
struct KillOnDrop(Option<Child>);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if let Some(c) = self.0.as_mut() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// 文稿的每一段都出好（而且不是舊的）→ 合成全集。
/// 有設定 promo：跟影片頁全集一樣（第一段 → promo 20 → 閃白接各段 → promo 45，重新編碼）；
/// 沒設定 promo（整批測試）：直接接，不重新編碼
fn maybe_concat_all(
    app: &AppHandle,
    shared: &Arc<Shared>,
    ffmpeg: &Path,
    ffprobe: &Path,
    cfg: &AutocutConfig,
) {
    let plan = shared.plan.lock().unwrap().clone();
    let renders = shared.renders.lock().unwrap().clone();
    if plan.is_empty() {
        return;
    }
    let mut clips = Vec::new();
    let mut fps = Vec::new();
    for p in &plan {
        match (renders.get(&p.n), &p.job) {
            (
                Some(Render::Done {
                    output,
                    fingerprint,
                }),
                Some(job),
            ) if &job.fingerprint == fingerprint => {
                clips.push((p.n, PathBuf::from(output)));
                fps.push(fingerprint.clone());
            }
            _ => return,
        }
    }
    let out = Path::new(&cfg.output_dir).join("全集.mp4");
    let marker = Path::new(&cfg.output_dir)
        .join(".autocut")
        .join("全集.done");
    let with_promo = !cfg.promo_20.trim().is_empty() || !cfg.promo_45.trim().is_empty();
    let mut fp = fps.join("\n---\n");
    if with_promo {
        fp.push_str(&format!(
            "\n---\n{}\n{}\n{}",
            cfg.promo_20, cfg.promo_45, cfg.transition
        ));
    }
    if out.is_file() && std::fs::read_to_string(&marker).ok().as_deref() == Some(fp.as_str()) {
        *shared.all.lock().unwrap() = Some(out.display().to_string());
        return;
    }
    // 上一次按停止時全集剛好做完：旗子沒被用掉，這次重新開始
    shared.all_cancel.store(false, Ordering::SeqCst);
    let ok = if with_promo {
        shared.stage(
            app,
            "合成全集（promo、閃白，重新編碼）",
            || render_all(app, shared, ffmpeg, ffprobe, cfg, &clips, &out),
        )
    } else {
        shared.stage(app, "合成全集（直接接，不重新編碼）", || {
            concat_all(ffmpeg, ffprobe, &clips, &out)
        })
    };
    *shared.all_progress.lock().unwrap() = None;
    match ok {
        Ok(chapters) => {
            if let Err(e) = std::fs::write(&marker, fp) {
                shared.log(
                    app,
                    format!("★ 全集的出片紀錄寫不進去（下次可能會重出）：{e}"),
                );
            }
            let path = out.display().to_string();
            *shared.all.lock().unwrap() = Some(path.clone());
            shared.log(app, format!("全集完成：{path}"));
            let _ = app.emit(
                "autocut-done",
                Done {
                    n: 0,
                    path,
                    chain: false,
                    chapters,
                },
            );
        }
        Err(_) if shared.all_cancel.swap(false, Ordering::SeqCst) => {
            let _ = std::fs::remove_file(out.with_extension("part.mp4"));
            shared.log(
                app,
                "已停止合成全集（監看、出片照常；要合成時按「合成全集」）",
            );
        }
        Err(e) => {
            let e = if shared.stopped() {
                "已停止".to_string()
            } else {
                e
            };
            shared.log(app, format!("★ 合成全集失敗：{e}"));
        }
    }
    shared.publish(app);
}

/// 全集跟影片頁一樣：第一段 → promo 20（直接接）→ 各段之間閃白 → promo 45（直接接）。
/// 正片已經 +6dB、壓過水印；promo 沒設定的就略過
/// 回傳各段的章節時間（閃白結束、該段完全出現的秒數，跟影片頁「填入章節時間」同一套）
fn render_all(
    app: &AppHandle,
    shared: &Arc<Shared>,
    ffmpeg: &Path,
    ffprobe: &Path,
    cfg: &AutocutConfig,
    segs: &[(usize, PathBuf)],
    out: &Path,
) -> Result<Vec<(usize, f64)>, String> {
    let mut clips = Vec::new();
    // clips 裡第幾個是哪一段
    let mut seg_at = Vec::new();
    for (i, (n, p)) in segs.iter().enumerate() {
        seg_at.push((*n, clips.len()));
        clips.push(clip_of(
            ffprobe,
            &p.display().to_string(),
            &format!("第 {n} 段"),
            Join::Flash,
            None,
            None,
        )?);
        if i == 0 && !cfg.promo_20.trim().is_empty() {
            let p20 = promo_like(app, shared, ffmpeg, ffprobe, cfg, 20, &clips[0])?;
            clips.push(clip_of(
                ffprobe,
                &p20,
                "Promo 20 秒",
                Join::Cut,
                None,
                None,
            )?);
        }
    }
    if !cfg.promo_45.trim().is_empty() {
        let p45 = match clips.first() {
            Some(first) => promo_like(app, shared, ffmpeg, ffprobe, cfg, 45, first)?,
            None => cfg.promo_45.clone(),
        };
        clips.push(clip_of(
            ffprobe,
            &p45,
            "Promo 45 秒",
            Join::Cut,
            None,
            None,
        )?);
    }
    let tmp = out.with_extension("part.mp4");
    *shared.all_progress.lock().unwrap() = Some(0.0);
    let spec = RenderSpec {
        clips,
        transition: cfg.transition,
        width: W,
        height: H,
        fps: "30000/1001".into(),
        encoder: cfg.encoder.unwrap_or(Encoder::X264),
        output: tmp.display().to_string(),
    };
    let (places, _) = video::plan(&spec);
    let chapters = seg_at
        .iter()
        .map(|&(n, k)| (n, places[k].visible_at))
        .collect();
    let list = Path::new(&cfg.output_dir)
        .join(".autocut")
        .join("全集.list.txt");
    let r = render_spec(app, shared, ffmpeg, ffprobe, spec, &list, &mut |p| {
        *shared.all_progress.lock().unwrap() = Some(p);
    });
    if let Err(e) = r {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    std::fs::rename(&tmp, out).map_err(|e| format!("無法寫入 {}：{e}", out.display()))?;
    Ok(chapters)
}

/// 依片段從各側錄檔取出來接起來，去交錯、蓋上靜圖、編碼。先試 NVENC，不行改 x264
fn render_segment(
    app: &AppHandle,
    shared: &Shared,
    ffmpeg: &Path,
    job: &RenderJob,
) -> Result<(), String> {
    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        "-y".into(),
        "-loglevel".into(),
        "error".into(),
    ];
    let mut n_in = 0usize;
    let mut cat = String::new();
    let mut pre: Vec<String> = Vec::new();
    // 成品時間軸：每個片段接在前一個後面
    let mut offsets: Vec<(usize, usize, f64)> = Vec::new();
    let mut acc = 0.0;
    for &(s, e) in &job.pieces {
        let (t0, t1) = (secs(s), secs(e));
        for (p, fs, fd) in &job.files {
            let (a, b) = ((t0 - fs).max(0.0), (t1 - fs).min(*fd));
            if b - a <= 0.01 {
                continue;
            }
            args.extend([
                "-ss".into(),
                format!("{a:.4}"),
                "-to".into(),
                format!("{b:.4}"),
                "-i".into(),
                p.display().to_string(),
            ]);
            if is_master(p) {
                // 母帶的聲音是 8 軌單聲道（1～4 軌同一份節目聲音、5～8 軌靜音）：取第 1 軌放到左右兩聲道，
                // 各 -3 dB（兩聲道一樣大時響度會多 3 dB）；12/10 實測這樣＋正片增益跟同事人工剪的一樣 -16.2 LUFS
                pre.push(format!(
                    "[{n_in}:a:0]pan=stereo|c0={MASTER_PAN}*c0|c1={MASTER_PAN}*c0[am{n_in}]"
                ));
                cat.push_str(&format!("[{n_in}:v:0][am{n_in}]"));
            } else {
                cat.push_str(&format!("[{n_in}:v:0][{n_in}:a:0]"));
            }
            n_in += 1;
        }
        offsets.push((s, e, acc));
        acc += t1 - t0;
    }
    if n_in == 0 {
        return Err("找不到這段的側錄檔".into());
    }
    let rel = |f: usize| -> f64 {
        for &(s, e, o) in &offsets {
            if f >= s && f <= e {
                return o + secs(f - s);
            }
        }
        0.0
    };
    let mut g = pre;
    g.extend([
        format!("{cat}concat=n={n_in}:v=1:a=1[vc][ac]"),
        // 去交錯後統一成 TV 範圍 bt709 yuv420p：避免 JPEG 靜圖（bt470bg/pc）讓 FFmpeg 把整條影片透過 RGB 轉成 yuvj420p（會拖慢 3 倍並破壞全集直拷）
        "[vc]bwdif=mode=send_frame:parity=tff,setsar=1,format=yuv420p,setparams=colorspace=bt709:range=tv[v0]".to_string(),
    ]);
    let mut cur = "v0".to_string();
    // 同一張圖、同一種遮法的時段併成一個 overlay（輪播時一張圖會出現很多次，不用每次都開一個輸入）
    let mut still_groups: Vec<(&String, Layout, Layout, Vec<&MaskSeg>)> = Vec::new();
    for (m, still_path, still_layout) in &job.masks {
        match still_groups
            .iter_mut()
            .find(|g| g.0 == still_path && g.2 == m.layout)
        {
            Some(g) => g.3.push(m),
            None => still_groups.push((still_path, *still_layout, m.layout, vec![m])),
        }
    }
    for (si, (still_path, still_layout, layout, ms)) in still_groups.iter().enumerate() {
        args.extend(["-i".into(), (*still_path).clone()]);
        let inp = n_in + si;
        let en = format!(
            "enable='{}'",
            ms.iter()
                .map(|m| format!("between(t,{:.4},{:.4})", rel(m.start), rel(m.end)))
                .collect::<Vec<_>>()
                .join("+")
        );
        match layout {
            Layout::Full => {
                if *still_layout == Layout::Dual {
                    // 小框圖蓋滿版：左框那塊照 FULL_IN_BOX 拉回滿版（跟 stills::box_into_full 一樣），外圈用同一塊拉滿墊底
                    let (bw, bh) = (BOX.2 - BOX.0, BAND.0 - BOX.1);
                    let (fx, fy, fw, fh) = FULL_IN_BOX;
                    g.push(format!(
                        "[{inp}:v]scale={W}:{H}:out_color_matrix=bt709:out_range=tv,crop={bw}:{bh}:{}:{},split[q{si}a][q{si}b]",
                        BOX.0, BOX.1
                    ));
                    g.push(format!("[q{si}a]scale={W}:{H}[qb{si}]"));
                    g.push(format!("[q{si}b]scale={fw}:{fh}[qf{si}]"));
                    g.push(format!(
                        "[qb{si}][qf{si}]overlay={fx}:{fy},format=yuva420p,setparams=colorspace=bt709:range=tv,split[p{si}a][p{si}b]"
                    ));
                } else {
                    g.push(format!(
                        "[{inp}:v]scale={W}:{H}:out_color_matrix=bt709:out_range=tv,format=yuva420p,setparams=colorspace=bt709:range=tv,split[p{si}a][p{si}b]"
                    ));
                }
                g.push(format!("[p{si}a]crop={W}:{}:0:0[t{si}]", BAND.0));
                g.push(format!(
                    "[p{si}b]crop={W}:{}:0:{}[b{si}]",
                    H - BAND.1,
                    BAND.1
                ));
                g.push(format!(
                    "[{cur}][t{si}]overlay=0:0:format=yuv420:{en}[m{si}a]"
                ));
                g.push(format!(
                    "[m{si}a][b{si}]overlay=0:{}:format=yuv420:{en}[m{si}]",
                    BAND.1
                ));
            }
            Layout::Dual => {
                let (bw, bh) = (BOX.2 - BOX.0, BOX.3.min(BAND.0) - BOX.1);
                // 滿版圖蓋小框：照實際雙框的樣子（FULL_IN_BOX 那塊不等比例壓進框）
                let (fx, fy, fw, fh) = FULL_IN_BOX;
                let src = if *still_layout == Layout::Dual {
                    format!(
                        "scale={W}:{H}:out_color_matrix=bt709:out_range=tv,crop={bw}:{bh}:{}:{}",
                        BOX.0, BOX.1
                    )
                } else {
                    format!(
                        "scale={W}:{H}:out_color_matrix=bt709:out_range=tv,crop={fw}:{fh}:{fx}:{fy},scale={bw}:{bh}"
                    )
                };
                g.push(format!(
                    "[{inp}:v]{src},format=yuva420p,setparams=colorspace=bt709:range=tv[d{si}]"
                ));
                g.push(format!(
                    "[{cur}][d{si}]overlay={}:{}:format=yuv420:{en}[m{si}]",
                    BOX.0, BOX.1
                ));
            }
        }
        cur = format!("m{si}");
    }
    // 壓 BAR：遮罩之後、水印之前，舊標題出現的時段蓋上新的 BAR 圖（自動裁到非透明範圍加速疊圖）
    let mut n_bar = 0;
    for (bi, (img, ranges)) in job.bars.iter().enumerate() {
        if ranges.is_empty() {
            continue;
        }
        if !Path::new(img).is_file() {
            return Err(format!("找不到 BAR 圖：{img}"));
        }
        let crop = overlay_crop(Path::new(img), W, H);
        if crop == OverlayCrop::Empty {
            continue;
        }
        args.extend(["-i".into(), img.clone()]);
        let inp = n_in + still_groups.len() + n_bar;
        n_bar += 1;
        let en = ranges
            .iter()
            .map(|&(a, b)| format!("between(t,{:.4},{:.4})", rel(a), rel(b)))
            .collect::<Vec<_>>()
            .join("+");
        match crop {
            OverlayCrop::Rect(x, y, bw, bh) => {
                g.push(format!(
                    "[{inp}:v]scale={W}:{H}:out_color_matrix=bt709:out_range=tv,crop={bw}:{bh}:{x}:{y},format=yuva420p,setparams=colorspace=bt709:range=tv[bar{bi}]"
                ));
                g.push(format!(
                    "[{cur}][bar{bi}]overlay={x}:{y}:format=yuv420:enable='{en}'[bo{bi}]"
                ));
            }
            OverlayCrop::Full | OverlayCrop::Empty => {
                g.push(format!(
                    "[{inp}:v]scale={W}:{H}:out_color_matrix=bt709:out_range=tv,format=yuva420p,setparams=colorspace=bt709:range=tv[bar{bi}]"
                ));
                g.push(format!(
                    "[{cur}][bar{bi}]overlay=0:0:format=yuv420:enable='{en}'[bo{bi}]"
                ));
            }
        }
        cur = format!("bo{bi}");
    }
    // 水印蓋在最上面（遮罩之後），只對實際有畫面的非透明框疊圖（台標＋月份標通常僅佔畫面 3.5%，省 ~24% 時間）
    let mut n_wm = 0;
    for (wi, p) in job.watermarks.iter().enumerate() {
        if !Path::new(p).is_file() {
            return Err(format!("找不到水印：{p}"));
        }
        let crop = overlay_crop(Path::new(p), W, H);
        if crop == OverlayCrop::Empty {
            continue;
        }
        args.extend(["-i".into(), p.clone()]);
        let inp = n_in + still_groups.len() + n_bar + n_wm;
        n_wm += 1;
        match crop {
            OverlayCrop::Rect(x, y, bw, bh) => {
                g.push(format!(
                    "[{inp}:v]scale={W}:{H}:out_color_matrix=bt709:out_range=tv,crop={bw}:{bh}:{x}:{y},format=yuva420p,setparams=colorspace=bt709:range=tv[wm{wi}]"
                ));
                g.push(format!(
                    "[{cur}][wm{wi}]overlay={x}:{y}:format=yuv420[wmo{wi}]"
                ));
            }
            OverlayCrop::Full | OverlayCrop::Empty => {
                g.push(format!(
                    "[{inp}:v]scale={W}:{H}:out_color_matrix=bt709:out_range=tv,format=yuva420p,setparams=colorspace=bt709:range=tv[wm{wi}]"
                ));
                g.push(format!("[{cur}][wm{wi}]overlay=0:0:format=yuv420[wmo{wi}]"));
            }
        }
        cur = format!("wmo{wi}");
    }
    g.push(format!("[{cur}]null[vout]"));
    // 正片 +6dB：跟影片頁一樣拉高後用限幅器壓住峰值
    let audio = if job.gain_db != 0.0 {
        g.push(format!(
            "[ac]volume={}dB,alimiter=limit=0.95:level=false:latency=1[aout]",
            job.gain_db
        ));
        "[aout]"
    } else {
        "[ac]"
    };
    let script = job.work.join(format!("第{}段.filter.txt", job.n));
    std::fs::write(&script, g.join(";\n")).map_err(|e| e.to_string())?;
    let total = job.duration();
    let tmp = job.out.with_extension("part.mp4");
    let run = |enc: &[&str], audio_codec: &str| -> Result<(), String> {
        let mut a = args.clone();
        a.extend([
            "-filter_complex_script".into(),
            script.display().to_string(),
            "-map".into(),
            "[vout]".into(),
            "-map".into(),
            audio.into(),
        ]);
        a.extend(enc.iter().map(|s| s.to_string()));
        a.extend(
            [
                "-c:a",
                audio_codec,
                "-b:a",
                "192k",
                "-ar",
                "48000",
                "-movflags",
                "+faststart",
                "-progress",
                "pipe:1",
                "-nostats",
            ]
            .map(String::from),
        );
        a.push(tmp.display().to_string());
        let mut child = command(ffmpeg)
            .args(&a)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("無法執行 ffmpeg：{e}"))?;
        let stdout = child.stdout.take().unwrap();
        let err_tail = collect_stderr(child.stderr.take().unwrap());
        let child_id = shared.register_render_child(child, false);
        let mut last = Instant::now();
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Some(t) = keyword_title_core::video::parse_progress_line(&line) {
                if last.elapsed() > Duration::from_millis(500) {
                    last = Instant::now();
                    shared
                        .renders
                        .lock()
                        .unwrap()
                        .insert(job.n, Render::Rendering((t / total).clamp(0.0, 1.0)));
                    shared.publish(app);
                }
            }
        }
        let status = shared.take_render_child(child_id).map(|mut c| c.wait());
        match status {
            Some(Ok(s)) if s.success() => Ok(()),
            _ => Err(err_tail.join().unwrap_or_default()),
        }
    };
    let ac = preferred_audio_codec();
    let r = run(&SEG_NVENC, ac)
        .or_else(|e| {
            if shared.stopped() || ac == "aac" {
                return Err(e);
            }
            run(&SEG_NVENC, "aac")
        })
        .or_else(|e| {
            if shared.stopped() {
                return Err(e);
            }
            shared.log(app, format!("第 {} 段 NVENC 不能用，改用 CPU 編碼", job.n));
            run(
                &[
                    "-c:v",
                    "libx264",
                    "-preset",
                    "veryfast",
                    "-crf",
                    "20",
                    "-pix_fmt",
                    "yuv420p",
                    "-r",
                    "30000/1001",
                ],
                "aac",
            )
        });
    if let Err(e) = r {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    // 寫好才換上正式檔名，出到一半停掉不會留下半個第N段.mp4
    std::fs::rename(&tmp, &job.out).map_err(|e| format!("無法寫入 {}：{e}", job.out.display()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OverlayCrop {
    Empty,
    Full,
    Rect(u32, u32, u32, u32),
}

/// 掃描透明 PNG（台標、月份標、BAR 圖）的實際非透明邊界框（對齊偶數座標供 yuv420 疊圖）。
/// 若非透明區佔全畫面 75% 以上直接疊整張；讀失敗也安全退回 Full。
fn overlay_crop(path: &Path, target_w: u32, target_h: u32) -> OverlayCrop {
    let Ok(img) = image::open(path) else {
        return OverlayCrop::Full;
    };
    let rgba = if img.width() == target_w && img.height() == target_h {
        img.to_rgba8()
    } else {
        img.resize_exact(target_w, target_h, image::imageops::FilterType::Triangle)
            .to_rgba8()
    };
    overlay_crop_rgba(&rgba)
}

fn overlay_crop_rgba(rgba: &image::RgbaImage) -> OverlayCrop {
    let (w, h) = rgba.dimensions();
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (w, h, 0u32, 0u32);
    let mut found = false;
    for (x, y, px) in rgba.enumerate_pixels() {
        if px[3] > 0 {
            found = true;
            if x < min_x {
                min_x = x;
            }
            if x > max_x {
                max_x = x;
            }
            if y < min_y {
                min_y = y;
            }
            if y > max_y {
                max_y = y;
            }
        }
    }
    if !found {
        return OverlayCrop::Empty;
    }
    // yuv420 色度以 2×2 為單位：座標往外對齊偶數，不切掉任何邊緣像素
    let x0 = min_x & !1;
    let y0 = min_y & !1;
    let x1 = ((max_x + 2) & !1).min(w);
    let y1 = ((max_y + 2) & !1).min(h);
    let bw = x1.saturating_sub(x0);
    let bh = y1.saturating_sub(y0);
    if bw == 0 || bh == 0 {
        return OverlayCrop::Empty;
    }
    // 非透明區域已超過 75% 就直接疊整張，省掉 crop
    if u64::from(bw) * u64::from(bh) * 4 >= u64::from(w) * u64::from(h) * 3 {
        OverlayCrop::Full
    } else {
        OverlayCrop::Rect(x0, y0, bw, bh)
    }
}

/// 成品長度跟段落長度差不到 1 秒才算成功
fn verify_length(ffprobe: &Path, out: &Path, expected: f64) -> Result<(), String> {
    let o = command(ffprobe)
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "csv=p=0",
        ])
        .arg(out)
        .output()
        .map_err(|e| e.to_string())?;
    let d: f64 = String::from_utf8_lossy(&o.stdout)
        .trim()
        .parse()
        .map_err(|_| "讀不到成品長度".to_string())?;
    if (d - expected).abs() > 1.0 {
        return Err(format!(
            "成品長度 {} 跟段落長度 {} 不符",
            tc(d),
            tc(expected)
        ));
    }
    Ok(())
}

fn concat_all(
    ffmpeg: &Path,
    ffprobe: &Path,
    segs: &[(usize, PathBuf)],
    out: &Path,
) -> Result<Vec<(usize, f64)>, String> {
    // 直接接：每段的起點＝前面各段長度相加
    let mut chapters = Vec::new();
    let mut at = 0.0;
    for (n, p) in segs {
        chapters.push((*n, at));
        at += probe(ffprobe, &p.display().to_string())?.duration;
    }
    let clips: Vec<&PathBuf> = segs.iter().map(|(_, p)| p).collect();
    let list = out.with_extension("list.txt");
    let body: String = std::iter::once("ffconcat version 1.0".to_string())
        .chain(
            clips
                .iter()
                .map(|p| format!("file '{}'", p.display().to_string().replace('\'', "'\\''"))),
        )
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(&list, body).map_err(|e| e.to_string())?;
    let o = command(ffmpeg)
        .args([
            "-hide_banner",
            "-y",
            "-loglevel",
            "error",
            "-f",
            "concat",
            "-safe",
            "0",
            "-i",
        ])
        .arg(&list)
        .args(["-c", "copy", "-movflags", "+faststart"])
        .arg(out)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(&list);
    if o.status.success() {
        Ok(chapters)
    } else {
        Err(String::from_utf8_lossy(&o.stderr).trim().to_string())
    }
}

#[cfg(test)]
mod day_file_tests {
    use super::*;

    #[test]
    fn day_settings_round_trip_and_reject_odd_names() {
        let dir = std::env::temp_dir().join(format!("kwt-day-{}", std::process::id()));
        let d = dir.to_str().unwrap().to_string();
        let s = |x: &str| x.to_string();
        assert_eq!(
            autocut_day_load(d.clone(), s("20261120"), s("acMasks")).unwrap(),
            None
        );
        autocut_day_save(d.clone(), s("20261120"), s("acMasks"), s(r#"{"1":[]}"#)).unwrap();
        autocut_day_save(d.clone(), s("20261120"), s("acMasks"), s(r#"{"2":[]}"#)).unwrap(); // 覆蓋
        assert_eq!(
            autocut_day_load(d.clone(), s("20261120"), s("acMasks"))
                .unwrap()
                .as_deref(),
            Some(r#"{"2":[]}"#)
        );
        assert!(dir.join(".autocut").join("acMasks-20261120.json").is_file());
        assert!(!dir
            .join(".autocut")
            .join("acMasks-20261120.json.tmp")
            .exists());
        for (date, kind) in [
            ("today", "acMasks"),
            ("2026112", "acMasks"),
            ("20261120", "../x"),
            ("20261120", ""),
        ] {
            assert!(
                autocut_day_save(d.clone(), s(date), s(kind), s("{}")).is_err(),
                "{date} {kind}"
            );
        }
        assert!(autocut_day_save(s(" "), s("20261120"), s("acMasks"), s("{}")).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn since_accepts_minutes_or_seconds() {
        // 指紋位置跟前面多讀幾個檔無關：同一格畫面，時間軸前面多一個 588 秒的檔，anchor 一樣
        // 時間軸上的檔開頭都是整數格（replan 用 secs(格數) 算）
        let (len, shift) = (17_984usize, 17_623usize);
        let a = vec![
            (PathBuf::from(r"\\srv\ch03\b.mp4"), 0.0, secs(len)),
            (PathBuf::from(r"\\srv\ch03\c.mp4"), secs(len), secs(len)),
        ];
        let b = vec![
            (PathBuf::from(r"\\srv\ch03\a.mp4"), 0.0, secs(shift)),
            (PathBuf::from(r"\\srv\ch03\b.mp4"), secs(shift), secs(len)),
            (
                PathBuf::from(r"\\srv\ch03\c.mp4"),
                secs(shift + len),
                secs(len),
            ),
        ];
        for f in [0usize, 1234, len - 1, len, len + 77, 2 * len - 5] {
            assert_eq!(anchor(&a, f), anchor(&b, f + shift), "frame {f}");
        }
        assert_eq!(anchor(&a, 1234), "b.mp4@1234");
        assert_eq!(
            since_clock(Some("21:50")),
            Some((21 * 3600 + 50 * 60, false))
        );
        assert_eq!(
            since_clock(Some("2150")),
            Some((21 * 3600 + 50 * 60, false))
        );
        assert_eq!(
            since_clock(Some("21:55:40")),
            Some((21 * 3600 + 55 * 60 + 40, true))
        );
        assert_eq!(
            since_clock(Some("21：55：40")),
            Some((21 * 3600 + 55 * 60 + 40, true))
        );
        assert_eq!(since_clock(Some("")), None);
        assert_eq!(since_clock(Some("9:5")), None);
        assert_eq!(since_clock(None), None);
        assert_eq!(clock_of("20261109215113"), Some(21 * 3600 + 51 * 60 + 13));
    }

    #[test]
    fn network_paths() {
        assert!(on_network(Path::new(r"\\server\yt上傳\1028關鍵\替換畫面")));
        assert!(on_network(Path::new(r"\\?\UNC\server\share")));
        assert!(!on_network(Path::new(r"\\?\C:\Users\user\Downloads")));
        assert!(!on_network(Path::new("/tmp/stills")));
    }

    #[test]
    fn adding_stills_moves_local_files() {
        let tmp = std::env::temp_dir().join(format!("ktt-move-{}", std::process::id()));
        let (dl, stills) = (tmp.join("下載"), tmp.join("靜圖"));
        std::fs::create_dir_all(&dl).unwrap();
        std::fs::create_dir_all(&stills).unwrap();
        std::fs::write(dl.join("靜幀導出01.jpg"), b"x").unwrap();
        let out = stills_add(
            stills.display().to_string(),
            3,
            vec![dl.join("靜幀導出01.jpg").display().to_string()],
        )
        .unwrap();
        assert_eq!(out.len(), 1);
        assert!(Path::new(&out[0]).is_file());
        assert!(!dl.join("靜幀導出01.jpg").exists(), "下載資料夾不留原檔");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn output_names_are_not_recordings() {
        assert!(is_output_name("第1段.mp4"));
        assert!(is_output_name("全集.mp4"));
        assert!(!is_output_name("第一段.mp4"));
        assert!(!is_output_name("1022-1NEW.mp4"));
    }

    /// 12/11：-2、-3 先寫完，-1 晚 3 分鐘才寫完。以前只有清單最後一個檔要等大小穩定，
    /// 還在寫的 -1 排第一個被當成錄完拿去掃 → 掃描失敗
    #[test]
    fn masters_wait_until_written_whatever_the_order() {
        let mxf = Path::new(r"\\server\share\關鍵22\CM22OK-1211-4968-1.MXF");
        let mp4 = Path::new(r"\\server\share\2026_12_11\錄影_20261211215000.mp4");
        assert!(wait_stable(false, mxf), "母帶排前面也要等");
        assert!(wait_stable(true, mxf));
        assert!(!wait_stable(false, mp4), "側錄前面的檔一定錄完了");
        assert!(wait_stable(true, mp4));
    }

    #[test]
    fn master_files_of_the_day_across_folders() {
        // 12/10 實際的擺法：關鍵22 直接放、關鍵23 多一層日期資料夾；前一天的不能混進來
        let root = std::env::temp_dir().join(format!("ktt-master-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (dir, name) in [
            ("關鍵22", "CM22OK-1210-4967-2.MXF"),
            ("關鍵22", "CM22OK-1210-4967-1.MXF"),
            ("關鍵22", "CM22OK-1209-4960-1.MXF"),
            ("關鍵22", "notes.txt"),
            ("關鍵23/1210", "CM23OK-1210-4971-02.MXF"),
            ("關鍵23/1210", "CM23OK-1210-4971-01.MXF"),
        ] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
            std::fs::write(root.join(dir).join(name), b"x").unwrap();
        }
        let names = |d: &Path, date: &str| -> Vec<String> {
            master_files(d, date).into_iter().map(|f| f.0).collect()
        };
        assert_eq!(
            names(&root, "1210"),
            [
                "CM22OK-1210-4967-1.MXF",
                "CM22OK-1210-4967-2.MXF",
                "CM23OK-1210-4971-01.MXF",
                "CM23OK-1210-4971-02.MXF"
            ]
        );
        assert_eq!(names(&root.join("關鍵23"), "1210").len(), 2);
        assert!(names(&root, "1211").is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn manual_mask_does_not_reuse_neighbour_studio_answer() {
        // 12/09 ai.tsv 18823|18932|Scene 的實際答案：倉庫影片被說成看得到本節目的攝影棚
        let ours = "參考「穿著粉色洋裝的女子在堆滿包裝貨物的倉庫中展示 B300 機頭」、讀到 「政論節目畫面播出女子在倉庫展示貨物的影片」（看得到本節目的攝影棚，不接）";
        assert_eq!(neighbour_verdict(false, ours), None);
        assert_eq!(
            neighbour_verdict(true, "同一場").map(|v| v.0),
            Some(Some(true))
        );
    }

    #[test]
    fn unfinished_recording_is_not_a_scan_error() {
        // 12/09 22:03 split001 還在錄就被掃到（實際 ffmpeg 訊息，路徑換掉）
        let err = "掃描失敗：[mov,mp4,m4a,3gp,3g2,mj2 @ 000001e0d3e60940] moov atom not found\n\
                   [in#0 @ 000001e0d3e610c0] Error opening input: Invalid data found when processing input\n\
                   Error opening input file \\\\server\\share\\split001.mp4.";
        assert!(still_recording_error(err));
        assert!(!still_recording_error(
            "掃描失敗：No such file or directory"
        ));
    }

    #[test]
    fn titles_source_json() {
        let c: AutocutConfig = serde_json::from_str(
            r#"{"watch_dir":"a","output_dir":"b","titles":{"kind":"Sync","value":"20261022"}}"#,
        )
        .unwrap();
        assert!(matches!(c.titles, TitlesSource::Sync(ref d) if d == "20261022"));
        assert!(c.auto_render && c.make_all && c.only.is_none());
    }

    #[test]
    fn dual_nvenc_detection_distinguishes_p5000_and_p2000() {
        assert!(has_dual_nvenc("NVIDIA Quadro P5000"));
        assert!(has_dual_nvenc("NVIDIA GeForce RTX 4090"));
        assert!(!has_dual_nvenc("NVIDIA Quadro P2000"));
        assert!(!has_dual_nvenc("NVIDIA GeForce GTX 1060 6GB"));
    }

    #[test]
    fn overlay_crop_finds_even_aligned_bbox() {
        let empty = image::RgbaImage::new(100, 60);
        assert_eq!(overlay_crop_rgba(&empty), OverlayCrop::Empty);

        let mut img = image::RgbaImage::new(100, 60);
        img.put_pixel(11, 7, image::Rgba([255, 0, 0, 255]));
        img.put_pixel(25, 19, image::Rgba([255, 0, 0, 128]));
        // 11..=25 → 偶數對齊 10..26（寬 16）；7..=19 → 偶數對齊 6..20（高 14）
        assert_eq!(overlay_crop_rgba(&img), OverlayCrop::Rect(10, 6, 16, 14));

        let full = image::RgbaImage::from_pixel(100, 60, image::Rgba([0, 0, 0, 255]));
        assert_eq!(overlay_crop_rgba(&full), OverlayCrop::Full);
    }

    #[test]
    fn mxf_cache_cleanup_removes_old_day_and_part_files() {
        let root = std::env::temp_dir().join(format!("ktt-mxf-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("CM22OK-1215-01.MXF"), b"today").unwrap();
        std::fs::write(root.join("CM22OK-1215-01.MXF.meta"), b"5").unwrap();
        std::fs::write(root.join("CM22OK-1214-01.MXF"), b"old").unwrap();
        std::fs::write(root.join("CM22OK-1215-02.MXF.part"), b"half").unwrap();

        assert!(is_cached_on_disk(&root, "CM22OK-1215-01.MXF", 5));
        assert!(!is_cached_on_disk(&root, "CM22OK-1215-01.MXF", 99));

        cleanup_mxf_cache(&root, "1215");
        assert!(root.join("CM22OK-1215-01.MXF").is_file());
        assert!(root.join("CM22OK-1215-01.MXF.meta").is_file());
        assert!(!root.join("CM22OK-1214-01.MXF").exists());
        assert!(!root.join("CM22OK-1215-02.MXF.part").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ai_retry_delay_handles_503_429_and_retry_after() {
        assert_eq!(ai::retry_delay(503, 0, None), Some(Duration::from_secs(5)));
        assert_eq!(ai::retry_delay(503, 1, None), Some(Duration::from_secs(10)));
        assert_eq!(ai::retry_delay(503, 2, None), Some(Duration::from_secs(20)));
        assert_eq!(ai::retry_delay(503, 3, None), None);
        assert_eq!(
            ai::retry_delay(503, 0, Some("12")),
            Some(Duration::from_secs(12))
        );
        assert_eq!(
            ai::retry_delay(503, 0, Some("999")),
            Some(Duration::from_secs(60))
        );
        assert_eq!(ai::retry_delay(429, 0, None), Some(Duration::from_secs(20)));
        assert_eq!(ai::retry_delay(500, 0, None), Some(Duration::from_secs(5)));
        assert_eq!(ai::retry_delay(502, 0, None), Some(Duration::from_secs(5)));
        assert_eq!(ai::retry_delay(504, 0, None), Some(Duration::from_secs(5)));
        assert_eq!(ai::retry_delay(400, 0, None), None);
        assert_eq!(ai::retry_delay(403, 0, None), None);
        assert!(ai::is_transient_error(
            "Gemini 回應 503：This model is currently experiencing high demand."
        ));
        assert!(ai::is_transient_error("Gemini 回應 429：quota"));
        assert!(!ai::is_transient_error("Gemini 回應 400：bad request"));
        assert!(!ai::is_transient_error("已停止"));
    }
}

#[cfg(test)]
mod smart_render_tests {
    use super::*;

    /// 拿真的各段成品合成全集（只重編閃白附近），跟整支重編的全集比對用。很慢、要有素材，預設不跑：
    ///   KTT_SMART_DIR=<有第1段…第6段.mp4 的資料夾> KTT_PROMO20=… KTT_PROMO45=… KTT_TOOLS_DIR=<ffmpeg 資料夾>
    ///   KTT_SMART_OUT=<輸出檔> cargo test -p keyword-title-tool smart_render_real -- --ignored --nocapture
    #[test]
    #[ignore]
    fn smart_render_real_full_episode() {
        let env = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("set {k}"));
        let dir = PathBuf::from(env("KTT_SMART_DIR"));
        let tools = PathBuf::from(env("KTT_TOOLS_DIR"));
        let (ffmpeg, ffprobe) = (tools.join("ffmpeg.exe"), tools.join("ffprobe.exe"));
        let out = env("KTT_SMART_OUT");
        let mut clips = Vec::new();
        for n in 1..=6 {
            let p = dir.join(format!("第{n}段.mp4")).display().to_string();
            clips.push(
                clip_of(&ffprobe, &p, &format!("第 {n} 段"), Join::Flash, None, None).unwrap(),
            );
            if n == 1 {
                let p20 = env("KTT_PROMO20");
                clips.push(clip_of(&ffprobe, &p20, "Promo 20 秒", Join::Cut, None, None).unwrap());
            }
        }
        let p45 = env("KTT_PROMO45");
        clips.push(clip_of(&ffprobe, &p45, "Promo 45 秒", Join::Cut, None, None).unwrap());
        let spec = RenderSpec {
            clips,
            transition: 0.5,
            width: W,
            height: H,
            fps: "30000/1001".into(),
            encoder: Encoder::Nvenc,
            output: out.clone(),
        };
        let work = PathBuf::from(&out).with_extension("smart");
        let shared = Shared::default();
        let t = Instant::now();
        let r = smart_render(
            &|m| println!("{m}"),
            &shared,
            &ffmpeg,
            &ffprobe,
            &spec,
            &work,
            &mut |_| {},
        );
        let _ = std::fs::remove_dir_all(&work);
        println!("smart_render: {r:?} in {:.1}s", t.elapsed().as_secs_f64());
        assert_eq!(r, Ok(true));
        // 12/08：畫面整條晚了 21 毫秒（清單第一個檔的聲音前置被當成起點）
        let got = probe_stream(&ffprobe, &out).unwrap();
        assert_eq!(got.start, 0.0, "畫面要從 0 開始");
    }

    /// 模擬影片頁全集：吃 6 支已串接成品（每支皆結尾裁切砍片尾／閃白切點）＋ Promo 20/45，驗證聰明直拷正確性與速度。
    ///   KTT_TRIM_CLIPS="1.mp4=1610.7|2.mp4=1075.6|..." KTT_PROMO20=... KTT_PROMO45=... KTT_TOOLS_DIR=... KTT_SMART_OUT=...
    #[test]
    #[ignore]
    fn smart_render_real_trimmed_full_episode() {
        let env = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("set {k}"));
        let tools = PathBuf::from(env("KTT_TOOLS_DIR"));
        let (ffmpeg, ffprobe) = (tools.join("ffmpeg.exe"), tools.join("ffprobe.exe"));
        let out = env("KTT_SMART_OUT");
        let mut clips = Vec::new();
        for (idx, item) in env("KTT_TRIM_CLIPS").split('|').enumerate() {
            let (p, end_s) = item.split_once('=').expect("path=end_secs");
            let end: f64 = end_s.parse().expect("end secs");
            clips.push(
                clip_of(
                    &ffprobe,
                    p,
                    &format!("第 {} 段", idx + 1),
                    Join::Flash,
                    None,
                    Some(end),
                )
                .unwrap(),
            );
            if idx == 0 {
                let p20 = env("KTT_PROMO20");
                clips.push(clip_of(&ffprobe, &p20, "Promo 20 秒", Join::Cut, None, None).unwrap());
            }
        }
        let p45 = env("KTT_PROMO45");
        clips.push(clip_of(&ffprobe, &p45, "Promo 45 秒", Join::Cut, None, None).unwrap());
        let spec = RenderSpec {
            clips,
            transition: 0.5,
            width: W,
            height: H,
            fps: "30000/1001".into(),
            encoder: Encoder::Nvenc,
            output: out.clone(),
        };
        let work = PathBuf::from(&out).with_extension("smart");
        let shared = Shared::default();
        let t = Instant::now();
        let r = smart_render(
            &|m| println!("{m}"),
            &shared,
            &ffmpeg,
            &ffprobe,
            &spec,
            &work,
            &mut |_| {},
        );
        let _ = std::fs::remove_dir_all(&work);
        println!(
            "smart_render_trimmed: {r:?} in {:.1}s",
            t.elapsed().as_secs_f64()
        );
        assert_eq!(r, Ok(true));
        let got = probe_stream(&ffprobe, &out).unwrap();
        assert_eq!(got.start, 0.0, "畫面要從 0 開始");
    }
}
