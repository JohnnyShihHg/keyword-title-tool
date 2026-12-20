//! 本機 AI 推論引擎：Stage 2A（ClipVitB32 棚內濾除）、Stage 2B（PP-OCRv5 來源字比對）、
//! Stage 2C（XFeat 640×352 跨版型關鍵點幾何驗證），支援 DirectML GPU 加速與 AVX1 安全 CPU 退回。

use image::{imageops, RgbImage};
use keyword_title_core::autocut::image;
use keyword_title_core::autocut::{Layout, BAND, BOX, FULL_IN_BOX, H, W};
use ndarray::{Array2, Array4};
use ort::ep;
use ort::session::Session;
use ort::value::TensorRef;
use rapidfuzz::fuzz;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// `ort 2.0` 每個行程只能建一個 `Environment`；跨監看重啟與換日共用，未找到 DLL 前保持 `None`。
static ORT_ENV: Mutex<Option<ort::environment::Environment>> = Mutex::new(None);

const ORT_DIR: &str = "ort";
const ORT_DLL: &str = "onnxruntime.dll";
const DIRECTML_DLL: &str = "DirectML.dll";
const AI_DIR: &str = "ai";
const CLIP_MODEL: &str = "clip_vit_b32_vision.onnx";
const OCR_DET_MODEL: &str = "ch_PP-OCRv5_det_mobile.onnx";
const OCR_REC_MOBILE_MODEL: &str = "ch_PP-OCRv5_rec_mobile.onnx";
const OCR_REC_SERVER_MODEL: &str = "ch_PP-OCRv5_rec_server.onnx";
const OCR_DICT_FILE: &str = "ppocrv5_dict.txt";
const XFEAT_MODEL: &str = "xfeat_640x352.onnx";

/// 給 CLIP 與 Gemini 使用的整張畫面縮放尺寸（16:9，同 `gemini::WHOLE_W/H`）
const WHOLE_W: u32 = 768;
const WHOLE_H: u32 = 432;

/// CLIP ViT-B/32 輸入解析度（依 `preprocessor_config.json`）
const CLIP_INPUT_SIZE: u32 = 224;
/// CLIP ViT-B/32 標準化均值（依 `preprocessor_config.json`）
const CLIP_MEAN: [f32; 3] = [0.48145466, 0.4578275, 0.40821073];
/// CLIP ViT-B/32 標準化標準差（依 `preprocessor_config.json`）
#[allow(clippy::excessive_precision)]
const CLIP_STD: [f32; 3] = [0.26862954, 0.26130258, 0.27577711];
/// CLIP 768×432 與本節目棚內錨點的最大餘弦相似度門檻：Phase 2A 實測 0.810 即達 0% 誤殺（104 張外部畫面 0 誤殺），加 +0.030 安全邊界至 0.840
pub(super) const CLIP_STUDIO_THRESHOLD: f32 = 0.840;

/// PP-OCRv5 文字區域二值化機率門檻（Phase 2B 實測 0.30 兼顧半透明白字召回與 0% 背景幻覺）
const OCR_DET_THRESH: f32 = 0.30;
/// PP-OCRv5 偵測框平均分數門檻（Phase 2B 實測 0.55 濾除低對比雜訊框）
const OCR_BOX_THRESH: f32 = 0.55;
/// PP-OCRv5 DBNet 擴張倍率（搭配 pad_x=1.25 / pad_y=0.45 防多行垂直黏連與尾字裁切）
const OCR_UNCLIP_RATIO: f32 = 1.6;
/// PP-OCRv5 DBNet 水平框擴張係數（避免每行尾字被裁切）
const OCR_PAD_X_MULT: f32 = 1.25;
/// PP-OCRv5 DBNet 垂直框擴張係數（防止多行來源字垂直黏連成同一框）
const OCR_PAD_Y_MULT: f32 = 0.45;
/// PP-OCRv5 辨識器右側複製邊界寬度（px，避免最後一字因緊貼右緣漏字）
const OCR_REC_PAD_RIGHT: u32 = 8;
/// PP-OCRv5 辨識平均信心門檻（Phase 2B 實測 0.65 保留清晰繁中並阻擋背景誤讀）
const OCR_MIN_REC_SCORE: f32 = 0.65;
/// PP-OCRv5 辨識模型固定輸入高度（px）
const OCR_REC_HEIGHT: u32 = 48;

/// 來源字比對：兩行以上時，第一行（平台，如「翻攝抖音」）最低相似度（Phase 2B 實測 0/22 誤配）
const OCR_TWO_LINE_PLATFORM_MIN: f64 = 0.65;
/// 來源字比對：兩行以上時，第二行起（主題，如「非洲三角洲…」）最低相似度（Phase 2B 實測 0/22 誤配）
const OCR_TWO_LINE_TOPIC_MIN: f64 = 0.72;
/// 來源字比對：單行（非通用字）對單行最低相似度
const OCR_SINGLE_LINE_MIN: f64 = 0.80;
/// 來源字比對：行數不一致（例如疊加友台浮水印造成多出一行）時，整串比對或對應行比對的最低相似度
const OCR_MISMATCH_FULL_MIN: f64 = 0.85;
/// 來源字互斥判定：雙方皆為 2+ 行具體來源字且主題行相似度低於此值時，視為不同素材
const OCR_DIFF_TOPIC_MAX: f64 = 0.45;
/// 來源字互斥判定：雙方皆為 2+ 行具體來源字且整串相似度低於此值時，視為不同素材
const OCR_DIFF_FULL_MAX: f64 = 0.50;
/// 單行來源字純平台／太短的安全上限（<= 5 字且無主題說明時不可單獨作為匹配或互斥證據）
const OCR_GENERIC_MAX_CHARS: usize = 5;

const GENERIC_SOURCE_LABELS: &[&str] = &[
    "翻攝x",
    "翻攝抖音",
    "翻攝微博",
    "翻攝網路",
    "翻攝ig",
    "翻攝yt",
    "翻攝youtube",
    "資料畫面",
    "翻攝畫面",
    "畫面翻攝",
    "翻攝fb",
    "翻攝臉書",
    "翻攝社群",
    "翻攝tiktok",
    "網路畫面",
    "網路翻攝",
];

/// XFeat 每張圖最多保留的特徵點數
const XFEAT_TOP_K: usize = 768;
/// XFeat 關鍵點熱圖最低分數（壓抑平坦背景噪點）
const XFEAT_KPT_THRESH: f32 = 0.05;
/// XFeat H1 可靠度門檻（Phase 2C 實測將純色牆誤配從 38 降到 16）
const XFEAT_REL_THRESH: f32 = 0.25;
/// XFeat 描述子雙向最近鄰最低餘弦相似度
const XFEAT_MIN_COSSIM: f32 = 0.82;
/// XFeat Affine RANSAC 重投影誤差上限（px，於 640×352 座標系）
const XFEAT_REPROJ_THRESH: f32 = 4.5;
/// XFeat Affine RANSAC 疊代次數（固定次確保速度與召回穩定）
const XFEAT_RANSAC_ITERS: usize = 1000;
/// XFeat Affine RANSAC 固定亂數種子（SplitMix64，確保完全可重現）
const XFEAT_RANSAC_SEED: u64 = 42;
/// Affine 幾何合法性檢查：面積縮放倍數下限（排除鏡像翻轉與退化映射）
const XFEAT_AFFINE_DET_MIN: f64 = 0.20;
/// Affine 幾何合法性檢查：面積縮放倍數上限（排除極端透視拉伸）
const XFEAT_AFFINE_DET_MAX: f64 = 5.0;
/// Affine 幾何合法性檢查：X/Y 軸縮放比例下限（容許滿版↔雙框不等比例壓縮）
const XFEAT_AFFINE_SCALE_MIN: f64 = 0.35;
/// Affine 幾何合法性檢查：X/Y 軸縮放比例上限（容許雙框→滿版放大並排除退化映射）
const XFEAT_AFFINE_SCALE_MAX: f64 = 2.8;
/// Affine 幾何合法性檢查：旋轉餘弦下限（廣電畫面皆正立，角度偏移 ≤ 15°）
const XFEAT_AFFINE_COS_MIN: f64 = 0.90;
/// Affine 幾何合法性檢查：軸正交錯切上限（排除嚴重剪切偽影）
const XFEAT_AFFINE_ORTHO_MAX: f64 = 0.25;
/// 本節目棚內已被 2A 排除後，XFeat 幾何驗證通過的內點數門檻（非棚內負樣本最高 16，>=18 達 0% 誤遮、81% 召回）
pub(super) const XFEAT_INLIERS_NON_STUDIO: usize = 18;
/// 無棚內排除資訊時的保守 XFeat 門檻（同棚內背板最高 46，>=47 達 0% 誤遮、56% 召回）
pub(super) const XFEAT_INLIERS_FALLBACK: usize = 47;

/// ORT 單執行緒池上限（避免多核工作站搶佔系統資源）
const ORT_MAX_INTRA_THREADS: usize = 8;

#[derive(Clone, Debug)]
pub(super) struct OcrLine {
    pub(super) bbox: [u32; 4],
    pub(super) text: String,
}

#[derive(Clone, Debug)]
pub(super) struct XFeatFeat {
    pub(super) kpts: Vec<[f32; 2]>,
    pub(super) descs: Vec<[f32; 64]>,
}

struct XFeatSession {
    sess: Session,
    in_w: usize,
    in_h: usize,
}

#[derive(Clone, Default)]
pub(super) struct StillAiEntry {
    pub(super) ocr_lines: Option<Vec<String>>,
    pub(super) xfeat: Option<XFeatFeat>,
}

#[derive(Default)]
pub(super) struct StillAiCache {
    entries: HashMap<(String, bool), StillAiEntry>,
}

impl StillAiCache {
    pub(super) fn clear(&mut self) {
        self.entries.clear();
    }

    pub(super) fn get_or_extract_ocr(
        &mut self,
        ai: &LocalAi,
        path: &str,
        file_layout: Layout,
    ) -> Result<Vec<String>, String> {
        let key = (path.to_string(), file_layout == Layout::Dual);
        if let Some(lines) = self.entries.get(&key).and_then(|e| e.ocr_lines.clone()) {
            return Ok(lines);
        }
        let img = open_1080p(path)?;
        let lines: Vec<String> = ai
            .ocr_source_roi(&img, file_layout)?
            .into_iter()
            .map(|l| l.text)
            .collect();
        self.entries.entry(key).or_default().ocr_lines = Some(lines.clone());
        Ok(lines)
    }

    pub(super) fn get_or_extract_xfeat(
        &mut self,
        ai: &LocalAi,
        path: &str,
        file_layout: Layout,
    ) -> Result<XFeatFeat, String> {
        let key = (path.to_string(), file_layout == Layout::Dual);
        if let Some(feat) = self.entries.get(&key).and_then(|e| e.xfeat.clone()) {
            return Ok(feat);
        }
        let img = open_1080p(path)?;
        let feat = ai.extract_xfeat(&img, file_layout)?;
        self.entries.entry(key).or_default().xfeat = Some(feat.clone());
        Ok(feat)
    }
}

fn open_1080p(path: &str) -> Result<RgbImage, String> {
    let img = image::open(path)
        .map_err(|e| format!("讀不到靜圖 {path}：{e}"))?
        .to_rgb8();
    Ok(ensure_1080p(img))
}

fn ensure_1080p(img: RgbImage) -> RgbImage {
    if img.dimensions() == (W, H) {
        img
    } else {
        imageops::resize(&img, W, H, imageops::FilterType::Triangle)
    }
}

#[cfg(windows)]
fn preload_directml(dll_path: &Path) {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::System::LibraryLoader::LoadLibraryW;

    if !dll_path.is_file() {
        return;
    }
    let wide: Vec<u16> = dll_path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let _ = LoadLibraryW(PCWSTR(wide.as_ptr()));
    }
}

fn build_session(
    model_path: &Path,
    intra_threads: usize,
    use_dml: bool,
) -> Result<Session, String> {
    if !model_path.is_file() {
        return Err(format!("找不到模型檔：{}", model_path.display()));
    }
    let guard = ORT_ENV.lock().map_err(|_| "ORT 環境鎖定失敗".to_string())?;
    let env = guard
        .as_ref()
        .ok_or_else(|| "ORT 環境尚未初始化".to_string())?;
    let eps = if use_dml {
        vec![ep::DirectML::default().build().error_on_failure()]
    } else {
        vec![ep::CPU::default().build()]
    };
    let mut sb = Session::builder(env)
        .map_err(|e| format!("建立 ORT Session 失敗：{e}"))?
        .with_intra_threads(intra_threads)
        .map_err(|e| format!("設定 ORT 執行緒失敗：{e}"))?;
    if use_dml {
        sb = sb
            .with_memory_pattern(false)
            .map_err(|e| format!("停用 ORT memory pattern 失敗：{e}"))?;
    }
    sb.with_execution_providers(eps)
        .map_err(|e| format!("設定 ORT 執行後端失敗：{e}"))?
        .commit_from_file(model_path)
        .map_err(|e| format!("載入模型失敗（{}）：{e}", model_path.display()))
}

fn xfeat_dims_from_session(sess: &Session) -> (usize, usize) {
    match sess.inputs().first().map(|i| i.dtype()) {
        Some(ort::value::ValueType::Tensor { shape, .. }) if shape.len() == 4 => {
            let h = usize::try_from(shape[2])
                .ok()
                .filter(|&v| v > 0)
                .unwrap_or(352);
            let w = usize::try_from(shape[3])
                .ok()
                .filter(|&v| v > 0)
                .unwrap_or(640);
            (w, h)
        }
        _ => (640, 352),
    }
}

pub(super) struct LocalAi {
    ai_dir: PathBuf,
    intra_threads: usize,
    use_dml: bool,
    clip: Mutex<Option<Session>>,
    ocr_det: Mutex<Option<Session>>,
    ocr_rec: Mutex<Option<Session>>,
    ocr_dict: Mutex<Option<Vec<char>>>,
    xfeat: Mutex<Option<XFeatSession>>,
}

impl LocalAi {
    pub(super) fn try_load(tools_dir: &Path) -> Option<Self> {
        let ort_dir = tools_dir.join(ORT_DIR);
        let ort_dll = ort_dir.join(ORT_DLL);
        if !ort_dll.is_file() {
            return None;
        }
        #[cfg(windows)]
        preload_directml(&ort_dir.join(DIRECTML_DLL));

        {
            let mut guard = ORT_ENV.lock().ok()?;
            if guard.is_none() {
                let builder = ort::init_from(&ort_dll).ok()?;
                let env = builder.build().ok()?;
                *guard = Some(env);
            }
        }

        let ai_dir = tools_dir.join(AI_DIR);
        let intra_threads = std::thread::available_parallelism()
            .map(|n| n.get().min(ORT_MAX_INTRA_THREADS))
            .unwrap_or(4);

        let mut clip_init = None;
        let mut det_init = None;
        let mut xfeat_init = None;
        let mut use_dml = false;

        for probe_file in [XFEAT_MODEL, OCR_DET_MODEL, CLIP_MODEL] {
            let probe_path = ai_dir.join(probe_file);
            if !probe_path.is_file() {
                continue;
            }
            if let Ok(sess) = build_session(&probe_path, intra_threads, true) {
                use_dml = true;
                match probe_file {
                    XFEAT_MODEL => {
                        let (in_w, in_h) = xfeat_dims_from_session(&sess);
                        xfeat_init = Some(XFeatSession { sess, in_w, in_h });
                    }
                    OCR_DET_MODEL => det_init = Some(sess),
                    CLIP_MODEL => clip_init = Some(sess),
                    _ => {}
                }
                break;
            }
        }

        Some(Self {
            ai_dir,
            intra_threads,
            use_dml,
            clip: Mutex::new(clip_init),
            ocr_det: Mutex::new(det_init),
            ocr_rec: Mutex::new(None),
            ocr_dict: Mutex::new(None),
            xfeat: Mutex::new(xfeat_init),
        })
    }

    pub(super) fn backend_label(&self) -> &'static str {
        if self.use_dml {
            "DirectML"
        } else {
            "CPU"
        }
    }

    fn load_session_with_fallback(&self, filename: &str) -> Result<Session, String> {
        let path = self.ai_dir.join(filename);
        if self.use_dml {
            if let Ok(sess) = build_session(&path, self.intra_threads, true) {
                return Ok(sess);
            }
        }
        build_session(&path, self.intra_threads, false)
    }

    fn ensure_dict(&self) -> Result<Vec<char>, String> {
        let mut guard = self
            .ocr_dict
            .lock()
            .map_err(|_| "OCR 字典鎖定失敗".to_string())?;
        if let Some(dict) = guard.as_ref() {
            return Ok(dict.clone());
        }
        let dict_path = self.ai_dir.join(OCR_DICT_FILE);
        let raw = std::fs::read_to_string(&dict_path)
            .map_err(|e| format!("讀不到 OCR 字典 {}：{e}", dict_path.display()))?;
        let dict: Vec<char> = raw
            .lines()
            .filter_map(|l| l.trim_end_matches(['\r', '\n']).chars().next())
            .collect();
        if dict.is_empty() {
            return Err(format!("OCR 字典為空：{}", dict_path.display()));
        }
        *guard = Some(dict.clone());
        Ok(dict)
    }

    pub(super) fn embed_clip(&self, imgs: &[RgbImage]) -> Result<Vec<[f32; 512]>, String> {
        if imgs.is_empty() {
            return Ok(Vec::new());
        }
        let arr = preprocess_clip_batch(imgs)?;
        let mut guard = self
            .clip
            .lock()
            .map_err(|_| "CLIP Session 鎖定失敗".to_string())?;
        if guard.is_none() {
            *guard = Some(self.load_session_with_fallback(CLIP_MODEL)?);
        }
        let sess = guard
            .as_mut()
            .ok_or_else(|| "CLIP Session 初始化失敗".to_string())?;
        let inp_name = sess
            .inputs()
            .first()
            .ok_or_else(|| "CLIP 模型缺少輸入張量".to_string())?
            .name()
            .to_string();
        let out_name = sess
            .outputs()
            .first()
            .ok_or_else(|| "CLIP 模型缺少輸出張量".to_string())?
            .name()
            .to_string();
        let tensor =
            TensorRef::from_array_view(&arr).map_err(|e| format!("建立 CLIP 輸入張量失敗：{e}"))?;
        let outputs = sess
            .run(ort::inputs![inp_name => tensor])
            .map_err(|e| format!("CLIP 推論失敗：{e}"))?;
        let emb_arr = outputs
            .get(out_name.as_str())
            .ok_or_else(|| format!("CLIP 輸出缺少 {out_name}"))?
            .try_extract_array::<f32>()
            .map_err(|e| format!("CLIP 輸出格式錯誤：{e}"))?;
        let shape = emb_arr.shape();
        let b = imgs.len();
        let mut out = Vec::with_capacity(b);
        match shape {
            [sb, 512] if *sb == b => {
                for i in 0..b {
                    let mut v = [0f32; 512];
                    for (c, slot) in v.iter_mut().enumerate() {
                        *slot = emb_arr[[i, c]];
                    }
                    l2_normalize_512(&mut v);
                    out.push(v);
                }
            }
            [sb, seq, 512] if *sb == b && *seq >= 1 => {
                for i in 0..b {
                    let mut v = [0f32; 512];
                    for (c, slot) in v.iter_mut().enumerate() {
                        *slot = emb_arr[[i, 0, c]];
                    }
                    l2_normalize_512(&mut v);
                    out.push(v);
                }
            }
            _ => {
                return Err(format!("CLIP 輸出形狀異常：{shape:?}（預期 [{b}, 512]）"));
            }
        }
        Ok(out)
    }

    pub(super) fn ocr_source_roi(
        &self,
        img_1080p: &RgbImage,
        layout: Layout,
    ) -> Result<Vec<OcrLine>, String> {
        let img = if img_1080p.dimensions() == (W, H) {
            img_1080p
        } else {
            &ensure_1080p(img_1080p.clone())
        };
        let (rx, ry, rw, rh) = source_roi_box(layout);
        let roi = imageops::crop_imm(img, rx, ry, rw, rh).to_image();
        let upscale_det = if layout == Layout::Dual { 2 } else { 1 };
        let (orig_w, orig_h) = roi.dimensions();
        if orig_w == 0 || orig_h == 0 {
            return Ok(Vec::new());
        }
        let det_img = if upscale_det > 1 {
            imageops::resize(
                &roi,
                orig_w * upscale_det,
                orig_h * upscale_det,
                imageops::FilterType::Triangle,
            )
        } else {
            roi.clone()
        };
        let (dw, dh) = det_img.dimensions();
        let pad_w = dw.div_ceil(32) * 32;
        let pad_h = dh.div_ceil(32) * 32;
        let mut det_arr = Array4::<f32>::zeros((1, 3, pad_h as usize, pad_w as usize));
        for y in 0..dh {
            for x in 0..dw {
                let p = det_img.get_pixel(x, y).0;
                // PaddleOCR 使用 BGR 通道順序
                det_arr[[0, 0, y as usize, x as usize]] = (p[2] as f32 / 255.0 - 0.5) / 0.5;
                det_arr[[0, 1, y as usize, x as usize]] = (p[1] as f32 / 255.0 - 0.5) / 0.5;
                det_arr[[0, 2, y as usize, x as usize]] = (p[0] as f32 / 255.0 - 0.5) / 0.5;
            }
        }

        let boxes = {
            let mut det_guard = self
                .ocr_det
                .lock()
                .map_err(|_| "OCR det Session 鎖定失敗".to_string())?;
            if det_guard.is_none() {
                *det_guard = Some(self.load_session_with_fallback(OCR_DET_MODEL)?);
            }
            let det = det_guard
                .as_mut()
                .ok_or_else(|| "OCR det Session 初始化失敗".to_string())?;
            let inp_name = det
                .inputs()
                .first()
                .ok_or_else(|| "OCR det 模型缺少輸入".to_string())?
                .name()
                .to_string();
            let out_name = det
                .outputs()
                .first()
                .ok_or_else(|| "OCR det 模型缺少輸出".to_string())?
                .name()
                .to_string();
            let tensor = TensorRef::from_array_view(&det_arr)
                .map_err(|e| format!("建立 OCR det 輸入失敗：{e}"))?;
            let outputs = det
                .run(ort::inputs![inp_name => tensor])
                .map_err(|e| format!("OCR det 推論失敗：{e}"))?;
            let prob_view = outputs
                .get(out_name.as_str())
                .ok_or_else(|| format!("OCR det 輸出缺少 {out_name}"))?
                .try_extract_array::<f32>()
                .map_err(|e| format!("OCR det 輸出格式錯誤：{e}"))?;
            let shape = prob_view.shape();
            if shape.len() != 4 || shape[0] < 1 || shape[1] < 1 || shape[2] == 0 || shape[3] == 0 {
                return Err(format!("OCR det 輸出形狀異常：{shape:?}"));
            }
            let ph = shape[2];
            let pw = shape[3];
            let mut prob_map = Array2::<f32>::zeros((ph, pw));
            for y in 0..ph {
                for x in 0..pw {
                    prob_map[[y, x]] = prob_view[[0, 0, y, x]];
                }
            }
            db_postprocess(
                &prob_map,
                (dw as usize).min(pw),
                (dh as usize).min(ph),
                OCR_DET_THRESH,
                OCR_BOX_THRESH,
                OCR_UNCLIP_RATIO,
                OCR_PAD_X_MULT,
                OCR_PAD_Y_MULT,
            )
        };

        if boxes.is_empty() {
            return Ok(Vec::new());
        }
        let dict = self.ensure_dict()?;
        let mut rec_guard = self
            .ocr_rec
            .lock()
            .map_err(|_| "OCR rec Session 鎖定失敗".to_string())?;
        if rec_guard.is_none() {
            // DirectML 啟用時使用 rec_server；若為 CPU 或 DirectML 載入失敗則改用 CPU + rec_mobile（絕不在 CPU 跑 rec_server）
            let sess = if self.use_dml {
                match build_session(
                    &self.ai_dir.join(OCR_REC_SERVER_MODEL),
                    self.intra_threads,
                    true,
                ) {
                    Ok(s) => s,
                    Err(_) => build_session(
                        &self.ai_dir.join(OCR_REC_MOBILE_MODEL),
                        self.intra_threads,
                        false,
                    )?,
                }
            } else {
                build_session(
                    &self.ai_dir.join(OCR_REC_MOBILE_MODEL),
                    self.intra_threads,
                    false,
                )?
            };
            *rec_guard = Some(sess);
        }
        let rec = rec_guard
            .as_mut()
            .ok_or_else(|| "OCR rec Session 初始化失敗".to_string())?;

        let mut lines = Vec::new();
        for (bx0, by0, bx1, by1, _) in boxes {
            let x0 =
                ((bx0 as f32 / upscale_det as f32).floor() as u32).min(orig_w.saturating_sub(1));
            let y0 =
                ((by0 as f32 / upscale_det as f32).floor() as u32).min(orig_h.saturating_sub(1));
            let x1 = ((bx1 as f32 / upscale_det as f32).ceil() as u32).clamp(x0 + 1, orig_w);
            let y1 = ((by1 as f32 / upscale_det as f32).ceil() as u32).clamp(y0 + 1, orig_h);
            if x1 - x0 < 4 || y1 - y0 < 4 {
                continue;
            }
            let crop = imageops::crop_imm(&roi, x0, y0, x1 - x0, y1 - y0).to_image();
            let (text, rscore) = recognize_crop(rec, &dict, &crop)?;
            if !text.trim().is_empty()
                && rscore >= OCR_MIN_REC_SCORE
                && has_valid_source_text(&text)
            {
                lines.push(OcrLine {
                    bbox: [x0, y0, x1, y1],
                    text,
                });
            }
        }
        lines.sort_by_key(|l| (l.bbox[1] / 10, l.bbox[0]));
        Ok(lines)
    }

    pub(super) fn extract_xfeat(
        &self,
        img_1080p: &RgbImage,
        layout: Layout,
    ) -> Result<XFeatFeat, String> {
        let img = if img_1080p.dimensions() == (W, H) {
            img_1080p
        } else {
            &ensure_1080p(img_1080p.clone())
        };
        let (rx, ry, rw, rh) = xfeat_roi_box(layout);
        let cropped = imageops::crop_imm(img, rx, ry, rw, rh).to_image();

        let mut guard = self
            .xfeat
            .lock()
            .map_err(|_| "XFeat Session 鎖定失敗".to_string())?;
        if guard.is_none() {
            let sess = self.load_session_with_fallback(XFEAT_MODEL)?;
            let (in_w, in_h) = xfeat_dims_from_session(&sess);
            *guard = Some(XFeatSession { sess, in_w, in_h });
        }
        let xf = guard
            .as_mut()
            .ok_or_else(|| "XFeat Session 初始化失敗".to_string())?;
        let (in_w, in_h) = (xf.in_w, xf.in_h);
        let resized = if cropped.dimensions() != (in_w as u32, in_h as u32) {
            imageops::resize(
                &cropped,
                in_w as u32,
                in_h as u32,
                imageops::FilterType::Triangle,
            )
        } else {
            cropped
        };
        let mut arr = Array4::<f32>::zeros((1, 3, in_h, in_w));
        for y in 0..in_h {
            for x in 0..in_w {
                let p = resized.get_pixel(x as u32, y as u32).0;
                arr[[0, 0, y, x]] = p[0] as f32 / 255.0;
                arr[[0, 1, y, x]] = p[1] as f32 / 255.0;
                arr[[0, 2, y, x]] = p[2] as f32 / 255.0;
            }
        }
        let inp_name = xf
            .sess
            .inputs()
            .first()
            .ok_or_else(|| "XFeat 模型缺少輸入".to_string())?
            .name()
            .to_string();
        let out_m_name = xf
            .sess
            .outputs()
            .first()
            .ok_or_else(|| "XFeat 模型缺少輸出 M1".to_string())?
            .name()
            .to_string();
        let out_k_name = xf
            .sess
            .outputs()
            .get(1)
            .ok_or_else(|| "XFeat 模型缺少輸出 K1".to_string())?
            .name()
            .to_string();
        let out_h_name = xf
            .sess
            .outputs()
            .get(2)
            .ok_or_else(|| "XFeat 模型缺少輸出 H1".to_string())?
            .name()
            .to_string();
        let tensor =
            TensorRef::from_array_view(&arr).map_err(|e| format!("建立 XFeat 輸入失敗：{e}"))?;
        let outputs = xf
            .sess
            .run(ort::inputs![inp_name => tensor])
            .map_err(|e| format!("XFeat 推論失敗：{e}"))?;

        let m1_arr = outputs
            .get(out_m_name.as_str())
            .ok_or_else(|| format!("XFeat 輸出缺少 {out_m_name}"))?
            .try_extract_array::<f32>()
            .map_err(|e| format!("XFeat M1 格式錯誤：{e}"))?;
        let k1_arr = outputs
            .get(out_k_name.as_str())
            .ok_or_else(|| format!("XFeat 輸出缺少 {out_k_name}"))?
            .try_extract_array::<f32>()
            .map_err(|e| format!("XFeat K1 格式錯誤：{e}"))?;
        let h1_arr = outputs
            .get(out_h_name.as_str())
            .ok_or_else(|| format!("XFeat 輸出缺少 {out_h_name}"))?
            .try_extract_array::<f32>()
            .map_err(|e| format!("XFeat H1 格式錯誤：{e}"))?;

        let m_shape = m1_arr.shape();
        let k_shape = k1_arr.shape();
        let h_shape = h1_arr.shape();
        if m_shape.len() != 4
            || m_shape[0] < 1
            || m_shape[1] < 64
            || m_shape[2] == 0
            || m_shape[3] == 0
        {
            return Err(format!("XFeat M1 形狀異常：{m_shape:?}"));
        }
        let gh = m_shape[2];
        let gw = m_shape[3];
        if k_shape.len() != 4
            || k_shape[0] < 1
            || k_shape[1] < 65
            || k_shape[2] != gh
            || k_shape[3] != gw
        {
            return Err(format!("XFeat K1 形狀異常：{k_shape:?}"));
        }
        if h_shape.len() != 4
            || h_shape[0] < 1
            || h_shape[1] < 1
            || h_shape[2] != gh
            || h_shape[3] != gw
        {
            return Err(format!("XFeat H1 形狀異常：{h_shape:?}"));
        }

        let mut h_map = vec![0f32; gh * gw];
        for gy in 0..gh {
            for gx in 0..gw {
                h_map[gy * gw + gx] = h1_arr[[0, 0, gy, gx]];
            }
        }

        let mut m_norm = vec![0f32; 64 * gh * gw];
        for gy in 0..gh {
            for gx in 0..gw {
                let mut sq = 0f32;
                for c in 0..64 {
                    let v = m1_arr[[0, c, gy, gx]];
                    sq += v * v;
                }
                let inv = 1.0 / sq.sqrt().max(1e-12);
                for c in 0..64 {
                    m_norm[(c * gh + gy) * gw + gx] = m1_arr[[0, c, gy, gx]] * inv;
                }
            }
        }

        let mut heatmap = vec![0f32; in_h * in_w];
        for gy in 0..gh {
            for gx in 0..gw {
                let mut max_v = f32::NEG_INFINITY;
                for c in 0..65 {
                    let v = k1_arr[[0, c, gy, gx]];
                    if v > max_v {
                        max_v = v;
                    }
                }
                let mut sum_exp = 0f32;
                let mut exps = [0f32; 64];
                for c in 0..65 {
                    let e = (k1_arr[[0, c, gy, gx]] - max_v).exp();
                    sum_exp += e;
                    if c < 64 {
                        exps[c] = e;
                    }
                }
                let inv_s = 1.0 / sum_exp.max(1e-12);
                for (c, &exp_val) in exps.iter().enumerate() {
                    let dy = c / 8;
                    let dx = c % 8;
                    let y = gy * 8 + dy;
                    let x = gx * 8 + dx;
                    if y < in_h && x < in_w {
                        heatmap[y * in_w + x] = exp_val * inv_s;
                    }
                }
            }
        }

        let mut cands: Vec<(usize, usize, f32)> = Vec::new();
        for y in 2..in_h.saturating_sub(2) {
            for x in 2..in_w.saturating_sub(2) {
                let v = heatmap[y * in_w + x];
                if v <= XFEAT_KPT_THRESH {
                    continue;
                }
                let mut is_max = true;
                'nbr: for dy in -2i32..=2 {
                    for dx in -2i32..=2 {
                        if dy == 0 && dx == 0 {
                            continue;
                        }
                        let ny = (y as i32 + dy) as usize;
                        let nx = (x as i32 + dx) as usize;
                        if heatmap[ny * in_w + nx] > v {
                            is_max = false;
                            break 'nbr;
                        }
                    }
                }
                if is_max {
                    cands.push((x, y, v));
                }
            }
        }
        cands.sort_by(|a, b| b.2.total_cmp(&a.2));
        cands.truncate(XFEAT_TOP_K);

        let mut kpts = Vec::with_capacity(cands.len());
        let mut descs = Vec::with_capacity(cands.len());
        for (kx, ky, _) in cands {
            let fx = ((kx as f32 + 0.5) / 8.0 - 0.5).clamp(0.0, (gw - 1) as f32);
            let fy = ((ky as f32 + 0.5) / 8.0 - 0.5).clamp(0.0, (gh - 1) as f32);
            let x0 = (fx.floor() as usize).min(gw - 1);
            let y0 = (fy.floor() as usize).min(gh - 1);
            let x1 = (x0 + 1).min(gw - 1);
            let y1 = (y0 + 1).min(gh - 1);
            let wx = fx - x0 as f32;
            let wy = fy - y0 as f32;

            let rel = (1.0 - wy) * ((1.0 - wx) * h_map[y0 * gw + x0] + wx * h_map[y0 * gw + x1])
                + wy * ((1.0 - wx) * h_map[y1 * gw + x0] + wx * h_map[y1 * gw + x1]);
            if rel < XFEAT_REL_THRESH {
                continue;
            }

            let mut d = [0f32; 64];
            let mut sq = 0f32;
            for (c, slot) in d.iter_mut().enumerate() {
                let off = c * gh * gw;
                let v00 = m_norm[off + y0 * gw + x0];
                let v10 = m_norm[off + y0 * gw + x1];
                let v01 = m_norm[off + y1 * gw + x0];
                let v11 = m_norm[off + y1 * gw + x1];
                let v =
                    (1.0 - wy) * ((1.0 - wx) * v00 + wx * v10) + wy * ((1.0 - wx) * v01 + wx * v11);
                *slot = v;
                sq += v * v;
            }
            let inv = 1.0 / sq.sqrt().max(1e-12);
            for v in &mut d {
                *v *= inv;
            }
            kpts.push([kx as f32, ky as f32]);
            descs.push(d);
        }
        Ok(XFeatFeat { kpts, descs })
    }
}

/// 將 1920×1080 畫面縮放為 768×432（供 CLIP 2A 與 Gemini 共用）
pub(super) fn whole_768x432(frame_1080p: &RgbImage) -> RgbImage {
    if frame_1080p.dimensions() == (WHOLE_W, WHOLE_H) {
        frame_1080p.clone()
    } else {
        imageops::resize(
            frame_1080p,
            WHOLE_W,
            WHOLE_H,
            imageops::FilterType::Lanczos3,
        )
    }
}

fn preprocess_clip_one(img: &RgbImage) -> Result<RgbImage, String> {
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return Err("CLIP 輸入影像寬高不可為 0".into());
    }
    let (short, long) = (w.min(h), w.max(h));
    let scaled_long = if short == CLIP_INPUT_SIZE {
        long
    } else {
        ((CLIP_INPUT_SIZE as f64 * long as f64) / short as f64) as u32
    }
    .max(1);
    let (nw, nh) = if w <= h {
        (CLIP_INPUT_SIZE, scaled_long)
    } else {
        (scaled_long, CLIP_INPUT_SIZE)
    };
    let resized = imageops::resize(img, nw, nh, imageops::FilterType::CatmullRom);
    let ox = nw.saturating_sub(CLIP_INPUT_SIZE) / 2;
    let oy = nh.saturating_sub(CLIP_INPUT_SIZE) / 2;
    Ok(imageops::crop_imm(&resized, ox, oy, CLIP_INPUT_SIZE, CLIP_INPUT_SIZE).to_image())
}

fn preprocess_clip_batch(imgs: &[RgbImage]) -> Result<Array4<f32>, String> {
    let b = imgs.len();
    let sz = CLIP_INPUT_SIZE as usize;
    let mut arr = Array4::<f32>::zeros((b, 3, sz, sz));
    let scale = 1.0f32 / 255.0;
    for (bi, img) in imgs.iter().enumerate() {
        let cropped = preprocess_clip_one(img)?;
        for y in 0..sz {
            for x in 0..sz {
                let p = cropped.get_pixel(x as u32, y as u32).0;
                for c in 0..3 {
                    arr[[bi, c, y, x]] = (p[c] as f32 * scale - CLIP_MEAN[c]) / CLIP_STD[c];
                }
            }
        }
    }
    Ok(arr)
}

fn l2_normalize_512(v: &mut [f32; 512]) {
    let norm = v.iter().map(|&x| x * x).sum::<f32>().sqrt();
    let inv = 1.0 / (norm + 1e-12);
    for x in v.iter_mut() {
        *x *= inv;
    }
}

pub(super) fn cosine_sim(a: &[f32; 512], b: &[f32; 512]) -> f32 {
    let dot: f32 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
    let na: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let nb: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();
    if na < 1e-12 || nb < 1e-12 {
        0.0
    } else {
        dot / (na * nb)
    }
}

/// 2A 棚內過濾：若與當天任何滿版棚內錨點餘弦相似度 >= `CLIP_STUDIO_THRESHOLD`，回傳 `Some(max_sim)`
pub(super) fn is_studio_by_clip(cand_emb: &[f32; 512], day_anchors: &[[f32; 512]]) -> Option<f32> {
    if day_anchors.is_empty() {
        return None;
    }
    let max_sim = day_anchors
        .iter()
        .map(|a| cosine_sim(cand_emb, a))
        .fold(f32::NEG_INFINITY, f32::max);
    (max_sim >= CLIP_STUDIO_THRESHOLD).then_some(max_sim)
}

/// 來源字辨識區域（避開 y < 95 東森台標，防止對空背景誤讀出「OBC 東森新聞」）
pub(super) fn source_roi_box(layout: Layout) -> (u32, u32, u32, u32) {
    match layout {
        Layout::Full => (1360, 95, 540, 125),
        Layout::Dual => (560, 90, 382, 130),
    }
}

fn recognize_crop(
    rec: &mut Session,
    dict: &[char],
    crop: &RgbImage,
) -> Result<(String, f32), String> {
    let (cw, ch) = crop.dimensions();
    if cw == 0 || ch == 0 {
        return Ok((String::new(), 0.0));
    }
    let target_h = OCR_REC_HEIGHT;
    let scaled_w = ((cw as f32 * target_h as f32 / ch as f32).ceil() as u32).max(16);
    let target_w = scaled_w + OCR_REC_PAD_RIGHT;
    let resized = imageops::resize(crop, scaled_w, target_h, imageops::FilterType::Triangle);

    let mut arr = Array4::<f32>::zeros((1, 3, target_h as usize, target_w as usize));
    for y in 0..target_h {
        for x in 0..scaled_w {
            let p = resized.get_pixel(x, y).0;
            arr[[0, 0, y as usize, x as usize]] = (p[2] as f32 / 255.0 - 0.5) / 0.5;
            arr[[0, 1, y as usize, x as usize]] = (p[1] as f32 / 255.0 - 0.5) / 0.5;
            arr[[0, 2, y as usize, x as usize]] = (p[0] as f32 / 255.0 - 0.5) / 0.5;
        }
        if OCR_REC_PAD_RIGHT > 0 {
            let p = resized.get_pixel(scaled_w - 1, y).0;
            let v0 = (p[2] as f32 / 255.0 - 0.5) / 0.5;
            let v1 = (p[1] as f32 / 255.0 - 0.5) / 0.5;
            let v2 = (p[0] as f32 / 255.0 - 0.5) / 0.5;
            for x in scaled_w..target_w {
                arr[[0, 0, y as usize, x as usize]] = v0;
                arr[[0, 1, y as usize, x as usize]] = v1;
                arr[[0, 2, y as usize, x as usize]] = v2;
            }
        }
    }

    let inp_name = rec
        .inputs()
        .first()
        .ok_or_else(|| "OCR rec 模型缺少輸入".to_string())?
        .name()
        .to_string();
    let out_name = rec
        .outputs()
        .first()
        .ok_or_else(|| "OCR rec 模型缺少輸出".to_string())?
        .name()
        .to_string();
    let tensor =
        TensorRef::from_array_view(&arr).map_err(|e| format!("建立 OCR rec 輸入失敗：{e}"))?;
    let outputs = rec
        .run(ort::inputs![inp_name => tensor])
        .map_err(|e| format!("OCR rec 推論失敗：{e}"))?;
    let logits = outputs
        .get(out_name.as_str())
        .ok_or_else(|| format!("OCR rec 輸出缺少 {out_name}"))?
        .try_extract_array::<f32>()
        .map_err(|e| format!("OCR rec 輸出格式錯誤：{e}"))?;
    let shape = logits.shape();
    if shape.len() != 3 || shape[0] < 1 || shape[1] == 0 || shape[2] < 2 {
        return Err(format!("OCR rec 輸出形狀異常：{shape:?}"));
    }
    let seq_len = shape[1];
    let num_classes = shape[2];

    let row0_sum: f32 = (0..num_classes).map(|c| logits[[0, 0, c]]).sum();
    let is_prob = (row0_sum - 1.0).abs() < 0.05 && logits[[0, 0, 0]] >= 0.0;

    let mut text = String::new();
    let mut prev_idx = 0usize;
    let mut score_sum = 0f32;
    let mut score_cnt = 0usize;

    for t in 0..seq_len {
        let mut best_c = 0usize;
        let mut best_v = f32::NEG_INFINITY;
        for c in 0..num_classes {
            let v = logits[[0, t, c]];
            if v > best_v {
                best_v = v;
                best_c = c;
            }
        }
        if best_c != 0 && best_c != prev_idx {
            let prob = if is_prob {
                best_v
            } else {
                let mut sum_exp = 0f32;
                for c in 0..num_classes {
                    sum_exp += (logits[[0, t, c]] - best_v).exp();
                }
                1.0 / sum_exp.max(1e-12)
            };
            if best_c <= dict.len() {
                text.push(dict[best_c - 1]);
                score_sum += prob;
                score_cnt += 1;
            } else if best_c == dict.len() + 1 {
                text.push(' ');
                score_sum += prob;
                score_cnt += 1;
            }
        }
        prev_idx = best_c;
    }
    let mean_score = if score_cnt > 0 {
        score_sum / score_cnt as f32
    } else {
        0.0
    };
    Ok((text, mean_score))
}

#[allow(clippy::too_many_arguments)]
fn db_postprocess(
    prob: &Array2<f32>,
    w: usize,
    h: usize,
    thresh: f32,
    box_thresh: f32,
    unclip_ratio: f32,
    pad_x_mult: f32,
    pad_y_mult: f32,
) -> Vec<(usize, usize, usize, usize, f32)> {
    if w == 0 || h == 0 {
        return Vec::new();
    }
    let mut bin = vec![false; w * h];
    for y in 0..h {
        for x in 0..w {
            if prob[[y, x]] > thresh {
                for dy in 0..=1 {
                    for dx in 0..=1 {
                        let ny = (y + dy).min(h - 1);
                        let nx = (x + dx).min(w - 1);
                        bin[ny * w + nx] = true;
                    }
                }
            }
        }
    }

    let mut visited = vec![false; w * h];
    let mut q = VecDeque::new();
    let mut boxes = Vec::new();

    for sy in 0..h {
        for sx in 0..w {
            let idx = sy * w + sx;
            if !bin[idx] || visited[idx] {
                continue;
            }
            visited[idx] = true;
            q.push_back((sx, sy));
            let (mut x0, mut y0, mut x1, mut y1) = (sx, sy, sx, sy);
            let mut sum_p = 0f32;
            let mut cnt = 0usize;
            while let Some((x, y)) = q.pop_front() {
                x0 = x0.min(x);
                y0 = y0.min(y);
                x1 = x1.max(x);
                y1 = y1.max(y);
                sum_p += prob[[y, x]];
                cnt += 1;
                for (nx, ny) in [
                    (x.wrapping_sub(1), y),
                    (x + 1, y),
                    (x, y.wrapping_sub(1)),
                    (x, y + 1),
                ] {
                    if nx < w && ny < h {
                        let ni = ny * w + nx;
                        if bin[ni] && !visited[ni] {
                            visited[ni] = true;
                            q.push_back((nx, ny));
                        }
                    }
                }
            }
            let bw = x1 - x0 + 1;
            let bh = y1 - y0 + 1;
            if bw < 3 || bh < 3 || cnt < 9 {
                continue;
            }
            let mean_p = sum_p / cnt as f32;
            let mut bsum = 0f32;
            for yy in y0..=y1 {
                for xx in x0..=x1 {
                    bsum += prob[[yy, xx]];
                }
            }
            let box_p = bsum / (bw * bh) as f32;
            let score = mean_p.max(box_p);
            if score < box_thresh {
                continue;
            }
            let area = (bw * bh) as f32;
            let perim = 2.0 * (bw + bh) as f32;
            let dist = area * unclip_ratio / perim;
            let pad_x = (dist * pad_x_mult).round() as usize;
            let pad_y = (dist * pad_y_mult).round() as usize;
            let ex0 = x0.saturating_sub(pad_x);
            let ey0 = y0.saturating_sub(pad_y);
            let ex1 = (x1 + pad_x + 1).min(w);
            let ey1 = (y1 + pad_y + 1).min(h);
            boxes.push((ex0, ey0, ex1, ey1, score));
        }
    }
    boxes
}

fn is_cjk(c: char) -> bool {
    matches!(c as u32, 0x4E00..=0x9FFF | 0x3400..=0x4DBF)
}

/// 過濾裝飾性符號雜訊（如 `"★*★★"`）與過短的標點誤讀
pub(super) fn has_valid_source_text(s: &str) -> bool {
    let mut cjk = 0usize;
    let mut alnum = 0usize;
    let mut total = 0usize;
    for ch in s.chars().filter(|c| !c.is_whitespace()) {
        total += 1;
        if is_cjk(ch) {
            cjk += 1;
        } else if ch.is_ascii_alphanumeric() {
            alnum += 1;
        }
    }
    if total == 0 {
        return false;
    }
    (cjk >= 1 || alnum >= 2) && (cjk + alnum) * 2 >= total
}

pub(super) fn trad_norm(c: char) -> char {
    match c {
        '摄' => '攝',
        '资' => '資',
        '画' => '畫',
        '杀' => '殺',
        '国' => '國',
        '军' => '軍',
        '习' => '習',
        '会' => '會',
        '书' => '書',
        '记' => '記',
        '陈' => '陳',
        '宁' => '寧',
        '视' => '視',
        '网' => '網',
        '台' => '臺',
        '湾' => '灣',
        '广' => '廣',
        '亚' => '亞',
        '马' => '馬',
        '东' => '東',
        '车' => '車',
        '动' => '動',
        '业' => '業',
        '机' => '機',
        '场' => '場',
        '猪' => '豬',
        '猫' => '貓',
        '鱼' => '魚',
        '厂' => '廠',
        '议' => '議',
        '号' => '號',
        '帐' => '帳',
        '乡' => '鄉',
        '买' => '買',
        '丢' => '丟',
        '肠' => '腸',
        '红' => '紅',
        '龙' => '龍',
        '尔' => '爾',
        '滨' => '濱',
        '矿' => '礦',
        '开' => '開',
        '采' => '採',
        '萨' => '薩',
        '铀' => '鈾',
        '听' => '聽',
        '证' => '證',
        '卢' => '盧',
        '导' => '導',
        '体' => '體',
        '电' => '電',
        '门' => '門',
        '陆' => '陸',
        '团' => '團',
        '庄' => '莊',
        '间' => '間',
        '尘' => '塵',
        '风' => '風',
        '迈' => '邁',
        '阳' => '陽',
        '罗' => '羅',
        '抢' => '搶',
        '乌' => '烏',
        '兰' => '蘭',
        '养' => '養',
        '战' => '戰',
        '舰' => '艦',
        '队' => '隊',
        '华' => '華',
        '伟' => '偉',
        '勋' => '勳',
        '黄' => '黃',
        '评' => '評',
        '报' => '報',
        '专' => '專',
        '访' => '訪',
        '脸' => '臉',
        '路' => '路',
        '显' => '顯',
        '见' => '見',
        '岁' => '歲',
        '员' => '員',
        '锡' => '錫',
        '狮' => '獅',
        '众' => '眾',
        '护' => '護',
        '嬷' => '嬤',
        _ => c,
    }
}

pub(super) fn normalize_source_text(s: &str) -> String {
    let mut out = String::new();
    for ch in s.chars() {
        if ch.is_whitespace()
            || matches!(
                ch,
                '·' | '.' | ':' | '：' | '-' | '_' | '|' | '/' | '"' | '\'' | '「' | '」'
            )
        {
            continue;
        }
        let mapped = match ch {
            '×' => 'X',
            c => trad_norm(c),
        };
        for lc in mapped.to_lowercase() {
            out.push(lc);
        }
    }
    out
}

fn is_generic_norm_line(norm: &str) -> bool {
    norm.chars().count() <= OCR_GENERIC_MAX_CHARS || GENERIC_SOURCE_LABELS.contains(&norm)
}

pub(super) fn is_generic_source_lines(lines: &[String]) -> bool {
    let norm: Vec<String> = lines
        .iter()
        .map(|s| normalize_source_text(s))
        .filter(|s| !s.is_empty())
        .collect();
    norm.is_empty() || is_generic_norm_line(&norm.join(""))
}

/// 2B 來源字比對：
/// - `Some(true)`：確認同一來源
/// - `Some(false)`：雙方皆為具體 2+ 行來源字且主題／全文顯著不同
/// - `None`：通用單行（如「翻攝抖音」）、空值或信心不足，交由下游（XFeat／Gemini）續判
pub(super) fn compare_source_lines(cand_lines: &[String], ref_lines: &[String]) -> Option<bool> {
    let c: Vec<String> = cand_lines
        .iter()
        .map(|s| normalize_source_text(s))
        .filter(|s| !s.is_empty())
        .collect();
    let r: Vec<String> = ref_lines
        .iter()
        .map(|s| normalize_source_text(s))
        .filter(|s| !s.is_empty())
        .collect();
    if c.is_empty() || r.is_empty() {
        return None;
    }
    // 安全保護：參考靜圖只有通用來源字（包含拆框如 ["翻攝", "抖音"]／<= 5 字）時，絕不回傳 Some(true) 或 Some(false)
    if is_generic_norm_line(&r.join("")) || is_generic_norm_line(&c.join("")) {
        return None;
    }

    if r.len() == 1 {
        if c.len() == 1 {
            if is_generic_norm_line(&c[0]) {
                return None;
            }
            let sim = fuzz::ratio(c[0].chars(), r[0].chars());
            return (sim >= OCR_SINGLE_LINE_MIN).then_some(true);
        }
        let full_c = c.join("");
        let full_sim = fuzz::ratio(full_c.chars(), r[0].chars());
        let line_match = c.iter().any(|ci| {
            !is_generic_norm_line(ci)
                && fuzz::ratio(ci.chars(), r[0].chars()) >= OCR_MISMATCH_FULL_MIN
        });
        return (full_sim >= OCR_MISMATCH_FULL_MIN || line_match).then_some(true);
    }

    // 參考靜圖有 2+ 行具體來源字
    let r_plat = &r[0];
    let r_topic = r[1..].join("");
    let r_full = r.join("");

    if c.len() == 1 {
        if is_generic_norm_line(&c[0]) {
            return None;
        }
        let full_sim = fuzz::ratio(c[0].chars(), r_full.chars());
        return (full_sim >= OCR_MISMATCH_FULL_MIN).then_some(true);
    }

    // 雙邊皆 >= 2 行：檢查相鄰兩行或首行+剩餘行（容許前後疊加友台浮水印造成多出一行）
    for i in 0..c.len() - 1 {
        let p_sim = fuzz::ratio(c[i].chars(), r_plat.chars());
        if p_sim < OCR_TWO_LINE_PLATFORM_MIN {
            continue;
        }
        let adj_topic_sim = fuzz::ratio(c[i + 1].chars(), r_topic.chars());
        if adj_topic_sim >= OCR_TWO_LINE_TOPIC_MIN {
            return Some(true);
        }
        let rest_topic = c[i + 1..].join("");
        let rest_topic_sim = fuzz::ratio(rest_topic.chars(), r_topic.chars());
        if rest_topic_sim >= OCR_TWO_LINE_TOPIC_MIN {
            return Some(true);
        }
    }

    // 明確互斥判定：僅當參考與候選皆為 >= 2 行且無任何一組行對齊、主題與整串相似度皆低於互斥門檻時
    let mut best_topic_sim = fuzz::ratio(c[1..].join("").chars(), r_topic.chars());
    for ci in &c[1..] {
        best_topic_sim = best_topic_sim.max(fuzz::ratio(ci.chars(), r_topic.chars()));
    }
    let mut best_full_sim = fuzz::ratio(c.join("").chars(), r_full.chars());
    if c.len() > 2 {
        for i in 0..c.len() - 1 {
            let pair_full = format!("{}{}", c[i], c[i + 1]);
            best_full_sim = best_full_sim.max(fuzz::ratio(pair_full.chars(), r_full.chars()));
        }
    }
    if best_topic_sim < OCR_DIFF_TOPIC_MAX && best_full_sim < OCR_DIFF_FULL_MAX {
        return Some(false);
    }
    None
}

/// XFeat 畫面裁剪區域（排除字幕條與框外背景）
pub(super) fn xfeat_roi_box(layout: Layout) -> (u32, u32, u32, u32) {
    match layout {
        Layout::Full => (
            FULL_IN_BOX.0,
            FULL_IN_BOX.1,
            FULL_IN_BOX.2,
            BAND.0 - FULL_IN_BOX.1,
        ),
        Layout::Dual => (BOX.0, BOX.1, BOX.2 - BOX.0, BAND.0 - BOX.1),
    }
}

struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn gen_range(&mut self, n: usize) -> usize {
        ((self.next_u64() as u128 * n as u128) >> 64) as usize
    }
}

/// 2C XFeat 幾何驗證：回傳通過物理合法 Affine RANSAC 的內點數
pub(super) fn match_xfeat(a: &XFeatFeat, b: &XFeatFeat) -> usize {
    let na = a.descs.len();
    let nb = b.descs.len();
    if na < 3 || nb < 3 {
        return 0;
    }

    let mut best_ab = vec![(0usize, -1.0f32); na];
    let mut best_ba = vec![(0usize, -1.0f32); nb];

    for (i, ab_slot) in best_ab.iter_mut().enumerate() {
        let da = &a.descs[i];
        let mut bi = 0usize;
        let mut bv = -2.0f32;
        for (j, ba_slot) in best_ba.iter_mut().enumerate() {
            let db = &b.descs[j];
            let mut s = 0f32;
            for c in 0..64 {
                s += da[c] * db[c];
            }
            if s > bv {
                bv = s;
                bi = j;
            }
            if s > ba_slot.1 {
                *ba_slot = (i, s);
            }
        }
        *ab_slot = (bi, bv);
    }

    let mut pairs: Vec<([f32; 2], [f32; 2])> = Vec::new();
    for (i, &(j, sim)) in best_ab.iter().enumerate() {
        if sim >= XFEAT_MIN_COSSIM && best_ba[j].0 == i {
            pairs.push((a.kpts[i], b.kpts[j]));
        }
    }
    let num_mnn = pairs.len();
    if num_mnn < 3 {
        return 0;
    }

    let mut rng = SplitMix64(XFEAT_RANSAC_SEED);
    let thresh_sq = (XFEAT_REPROJ_THRESH * XFEAT_REPROJ_THRESH) as f64;
    let mut best_count = 0usize;
    let mut best_mask = vec![false; num_mnn];

    for _ in 0..XFEAT_RANSAC_ITERS {
        let i0 = rng.gen_range(num_mnn);
        let i1 = rng.gen_range(num_mnn);
        let i2 = rng.gen_range(num_mnn);
        if i0 == i1 || i1 == i2 || i0 == i2 {
            continue;
        }
        let p = [pairs[i0].0, pairs[i1].0, pairs[i2].0];
        let q = [pairs[i0].1, pairs[i1].1, pairs[i2].1];
        let Some(aff) = solve_affine_3pt(p, q) else {
            continue;
        };
        if !affine_physically_valid(&aff) {
            continue;
        }
        let mut mask = vec![false; num_mnn];
        let mut cnt = 0usize;
        for (idx, (pa, pb)) in pairs.iter().enumerate() {
            let px = aff[0] * pa[0] as f64 + aff[1] * pa[1] as f64 + aff[2];
            let py = aff[3] * pa[0] as f64 + aff[4] * pa[1] as f64 + aff[5];
            let dx = px - pb[0] as f64;
            let dy = py - pb[1] as f64;
            if dx * dx + dy * dy <= thresh_sq {
                mask[idx] = true;
                cnt += 1;
            }
        }
        if cnt > best_count {
            best_count = cnt;
            best_mask = mask;
        }
    }

    if best_count >= 4 {
        let inl: Vec<([f32; 2], [f32; 2])> = pairs
            .iter()
            .zip(best_mask.iter())
            .filter_map(|(&pr, &m)| m.then_some(pr))
            .collect();
        if let Some(refined) = solve_affine_ls(&inl) {
            if affine_physically_valid(&refined) {
                let mut cnt = 0usize;
                for (pa, pb) in &pairs {
                    let px = refined[0] * pa[0] as f64 + refined[1] * pa[1] as f64 + refined[2];
                    let py = refined[3] * pa[0] as f64 + refined[4] * pa[1] as f64 + refined[5];
                    let dx = px - pb[0] as f64;
                    let dy = py - pb[1] as f64;
                    if dx * dx + dy * dy <= thresh_sq {
                        cnt += 1;
                    }
                }
                if cnt >= best_count {
                    best_count = cnt;
                }
            }
        }
    }

    best_count
}

fn solve_affine_3pt(p: [[f32; 2]; 3], q: [[f32; 2]; 3]) -> Option<[f64; 6]> {
    let x0 = p[0][0] as f64;
    let y0 = p[0][1] as f64;
    let x1 = p[1][0] as f64;
    let y1 = p[1][1] as f64;
    let x2 = p[2][0] as f64;
    let y2 = p[2][1] as f64;
    let det = x0 * (y1 - y2) - y0 * (x1 - x2) + (x1 * y2 - x2 * y1);
    if det.abs() < 10.0 {
        return None;
    }
    let inv = 1.0 / det;
    let m00 = (y1 - y2) * inv;
    let m01 = (y2 - y0) * inv;
    let m02 = (y0 - y1) * inv;
    let m10 = (x2 - x1) * inv;
    let m11 = (x0 - x2) * inv;
    let m12 = (x1 - x0) * inv;
    let m20 = (x1 * y2 - x2 * y1) * inv;
    let m21 = (x2 * y0 - x0 * y2) * inv;
    let m22 = (x0 * y1 - x1 * y0) * inv;

    let u0 = q[0][0] as f64;
    let u1 = q[1][0] as f64;
    let u2 = q[2][0] as f64;
    let v0 = q[0][1] as f64;
    let v1 = q[1][1] as f64;
    let v2 = q[2][1] as f64;

    Some([
        m00 * u0 + m01 * u1 + m02 * u2,
        m10 * u0 + m11 * u1 + m12 * u2,
        m20 * u0 + m21 * u1 + m22 * u2,
        m00 * v0 + m01 * v1 + m02 * v2,
        m10 * v0 + m11 * v1 + m12 * v2,
        m20 * v0 + m21 * v1 + m22 * v2,
    ])
}

fn solve_affine_ls(pairs: &[([f32; 2], [f32; 2])]) -> Option<[f64; 6]> {
    let mut ata = [[0.0f64; 3]; 3];
    let mut atbu = [0.0f64; 3];
    let mut atbv = [0.0f64; 3];
    for &(p, q) in pairs {
        let row = [p[0] as f64, p[1] as f64, 1.0];
        for r in 0..3 {
            for c in 0..3 {
                ata[r][c] += row[r] * row[c];
            }
            atbu[r] += row[r] * q[0] as f64;
            atbv[r] += row[r] * q[1] as f64;
        }
    }
    let cu = solve_3x3(ata, atbu)?;
    let cv = solve_3x3(ata, atbv)?;
    Some([cu[0], cu[1], cu[2], cv[0], cv[1], cv[2]])
}

fn solve_3x3(mut a: [[f64; 3]; 3], mut b: [f64; 3]) -> Option<[f64; 3]> {
    for i in 0..3 {
        let mut piv = i;
        for r in (i + 1)..3 {
            if a[r][i].abs() > a[piv][i].abs() {
                piv = r;
            }
        }
        if a[piv][i].abs() < 1e-9 {
            return None;
        }
        a.swap(i, piv);
        b.swap(i, piv);
        let div = a[i][i];
        for val in &mut a[i][i..3] {
            *val /= div;
        }
        b[i] /= div;
        let pivot_row = a[i];
        for (r, row) in a.iter_mut().enumerate() {
            if r == i {
                continue;
            }
            let f = row[i];
            for (dst, &src) in row[i..3].iter_mut().zip(&pivot_row[i..3]) {
                *dst -= f * src;
            }
            b[r] -= f * b[i];
        }
    }
    Some(b)
}

fn affine_physically_valid(aff: &[f64; 6]) -> bool {
    let (a, b, c, d) = (aff[0], aff[1], aff[3], aff[4]);
    let det = a * d - b * c;
    if !(XFEAT_AFFINE_DET_MIN..=XFEAT_AFFINE_DET_MAX).contains(&det) {
        return false;
    }
    let sx = (a * a + c * c).sqrt();
    let sy = (b * b + d * d).sqrt();
    if !(XFEAT_AFFINE_SCALE_MIN..=XFEAT_AFFINE_SCALE_MAX).contains(&sx)
        || !(XFEAT_AFFINE_SCALE_MIN..=XFEAT_AFFINE_SCALE_MAX).contains(&sy)
    {
        return false;
    }
    let cos_angle = a / sx;
    if cos_angle < XFEAT_AFFINE_COS_MIN {
        return false;
    }
    let ortho = (a * b + c * d).abs() / (sx * sy);
    if ortho > XFEAT_AFFINE_ORTHO_MAX {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_preprocessing_and_studio_threshold() {
        let img = RgbImage::from_fn(768, 432, |x, y| {
            image::Rgb([
                (x % 256) as u8,
                (y % 256) as u8,
                ((x * 3 + y * 5) % 256) as u8,
            ])
        });
        let cropped = preprocess_clip_one(&img).unwrap();
        assert_eq!(cropped.dimensions(), (224, 224));

        let batch = preprocess_clip_batch(&[img]).unwrap();
        assert_eq!(batch.shape(), &[1, 3, 224, 224]);
        // Center crop pixels must be finite normalized floats around [-2, +3]
        assert!(batch.iter().all(|v| v.is_finite() && *v > -3.0 && *v < 3.0));

        // Zero-dimension image returns Err without panicking
        let empty = RgbImage::new(0, 432);
        assert!(preprocess_clip_batch(&[empty]).is_err());

        // Cosine threshold tests
        let mut anchor = [0f32; 512];
        anchor[0] = 1.0;
        let mut cand_high = [0f32; 512];
        cand_high[0] = 0.85;
        cand_high[1] = (1.0f32 - 0.85 * 0.85).sqrt();
        assert!(is_studio_by_clip(&cand_high, &[anchor]).is_some());

        let mut cand_low = [0f32; 512];
        cand_low[0] = 0.80;
        cand_low[1] = (1.0f32 - 0.80 * 0.80).sqrt();
        assert!(is_studio_by_clip(&cand_low, &[anchor]).is_none());
        assert!(is_studio_by_clip(&cand_high, &[]).is_none());
    }

    #[test]
    fn ocr_symbol_guard_and_trad_norm() {
        assert!(!has_valid_source_text("★*★★"));
        assert!(!has_valid_source_text("...---"));
        assert!(!has_valid_source_text("   "));
        assert!(!has_valid_source_text("a"));
        assert!(has_valid_source_text("AB"));
        assert!(has_valid_source_text("翻攝 抖音"));
        assert!(has_valid_source_text("翻攝 X"));

        assert_eq!(normalize_source_text("翻攝 ×"), "翻攝x");
        assert_eq!(
            normalize_source_text("摄自 · 台湾 军事网"),
            "攝自臺灣軍事網"
        );
        assert_eq!(normalize_source_text("資料畫面：YT/ABC"), "資料畫面ytabc");
    }

    #[test]
    fn ocr_generic_safeguard_and_two_line_matching() {
        // Generic 1-line safeguard: never returns Some(true) or Some(false) when ref is empty or generic
        assert_eq!(
            compare_source_lines(&["翻攝 X".into()], &["翻攝 X".into()]),
            None
        );
        assert_eq!(
            compare_source_lines(&["翻攝 抖音".into()], &["翻攝 抖音".into()]),
            None
        );
        assert_eq!(
            compare_source_lines(
                &["翻攝 抖音".into(), "非洲獅群".into()],
                &["翻攝 抖音".into()]
            ),
            None
        );
        assert_eq!(
            compare_source_lines(
                &["翻攝 YOUTUBE".into(), "某事件".into()],
                &["翻攝 YouTube".into()]
            ),
            None
        );
        assert_eq!(compare_source_lines(&["翻攝 X".into()], &[]), None);
        assert_eq!(
            compare_source_lines(&["翻攝 X".into()], &["翻攝 X".into(), "黃仁勳專訪".into()]),
            None
        );

        // Split-box generic labels like ["翻攝", "抖音"] or ["資料", "畫面"] must also be rejected
        assert!(is_generic_source_lines(&["翻攝".into(), "抖音".into()]));
        assert!(is_generic_source_lines(&["資料".into(), "畫面".into()]));
        assert_eq!(
            compare_source_lines(
                &["翻攝".into(), "抖音".into()],
                &["翻攝".into(), "抖音".into()]
            ),
            None
        );
        assert_eq!(
            compare_source_lines(
                &["翻攝".into(), "抖音".into()],
                &["翻攝 抖音".into(), "中國兵器工業機器士兵".into()]
            ),
            None
        );

        // Single-line non-generic: matches -> Some(true), non-match -> None (never Some(false))
        assert_eq!(
            compare_source_lines(
                &["資料畫面2024某特別事件".into()],
                &["資料畫面2024某特別事件".into()]
            ),
            Some(true)
        );
        assert_eq!(
            compare_source_lines(
                &["資料畫面2024某特別事件".into()],
                &["完全不同主題新聞影片".into()]
            ),
            None
        );

        // Two-line positive match (with Simplified->Traditional normalization)
        assert_eq!(
            compare_source_lines(
                &["翻攝 抖音".into(), "中国兵器工业机器士兵".into()],
                &["翻攝 抖音".into(), "中國兵器工業機器士兵".into()]
            ),
            Some(true)
        );

        // Two-line hard negative: same platform line 1, different topic line 2 -> Some(false)
        assert_eq!(
            compare_source_lines(
                &["翻攝 抖音".into(), "非洲獅群獵殺水牛".into()],
                &["翻攝 抖音".into(), "中國兵器工業機器士兵".into()]
            ),
            Some(false)
        );

        // Two-line conflict even with an extra overlapping watermark line -> Some(false)
        assert_eq!(
            compare_source_lines(
                &[
                    "央视网.com".into(),
                    "翻攝 抖音".into(),
                    "非洲獅群獵殺水牛".into()
                ],
                &["翻攝 抖音".into(), "中國兵器工業機器士兵".into()]
            ),
            Some(false)
        );
        assert_eq!(
            compare_source_lines(
                &[
                    "翻攝 抖音".into(),
                    "非洲獅群獵殺水牛".into(),
                    "央视网.com".into()
                ],
                &["翻攝 抖音".into(), "中國兵器工業機器士兵".into()]
            ),
            Some(false)
        );

        // Overlapping feed watermark extra line -> still matches paired lines
        assert_eq!(
            compare_source_lines(
                &[
                    "央视网.com".into(),
                    "翻攝 CCTV".into(),
                    "黑龍江哈爾濱紅腸".into()
                ],
                &["翻攝 CCTV".into(), "黑龍江哈爾濱紅腸".into()]
            ),
            Some(true)
        );
        assert_eq!(
            compare_source_lines(
                &[
                    "翻攝 CCTV".into(),
                    "黑龍江哈爾濱紅腸".into(),
                    "央视网.com".into()
                ],
                &["翻攝 CCTV".into(), "黑龍江哈爾濱紅腸".into()]
            ),
            Some(true)
        );
    }

    #[test]
    fn xfeat_deterministic_ransac_and_affine_bounds() {
        // Build 30 well-distributed keypoints in 640x352 and apply a valid cross-layout affine transform
        let mut kpts_a = Vec::new();
        let mut kpts_b = Vec::new();
        let mut descs = Vec::new();
        for i in 0..30 {
            let x = 40.0 + (i % 6) as f32 * 90.0;
            let y = 30.0 + (i / 6) as f32 * 60.0;
            kpts_a.push([x, y]);
            // Slight scale + translation (no reflection, no tilt > 15 deg)
            kpts_b.push([x * 0.85 + 24.0, y * 1.10 + 10.0]);
            let mut d = [0f32; 64];
            d[i % 64] = 1.0;
            d[(i * 7 + 3) % 64] = 0.5;
            let inv = 1.0 / (1.0f32 + 0.25).sqrt();
            for v in &mut d {
                *v *= inv;
            }
            descs.push(d);
        }
        let fa = XFeatFeat {
            kpts: kpts_a,
            descs: descs.clone(),
        };
        let fb = XFeatFeat {
            kpts: kpts_b,
            descs: descs.clone(),
        };
        let inliers1 = match_xfeat(&fa, &fb);
        let inliers2 = match_xfeat(&fa, &fb);
        assert_eq!(inliers1, inliers2, "RANSAC 必須完全可重現");
        assert_eq!(inliers1, 30);

        // Mirrored X coordinates violate det > 0 -> rejected (0 inliers)
        let fb_mirrored = XFeatFeat {
            kpts: fa.kpts.iter().map(|p| [640.0 - p[0], p[1]]).collect(),
            descs,
        };
        assert_eq!(match_xfeat(&fa, &fb_mirrored), 0);

        // ROI geometry invariants
        assert_eq!(source_roi_box(Layout::Full), (1360, 95, 540, 125));
        assert_eq!(source_roi_box(Layout::Dual), (560, 90, 382, 130));
        assert_eq!(xfeat_roi_box(Layout::Full), (75, 20, 1734, 750));
        assert_eq!(xfeat_roi_box(Layout::Dual), (104, 66, 838, 704));
    }

    #[test]
    fn missing_tools_dir_returns_none_cleanly() {
        let dir = std::env::temp_dir().join(format!("kwt_missing_ort_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(LocalAi::try_load(&dir).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
