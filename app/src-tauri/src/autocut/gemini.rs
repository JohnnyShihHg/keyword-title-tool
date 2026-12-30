//! Gemini AI 視覺比對客戶端、速率／重試退避與靜圖前處理、ai.tsv 快取讀寫。

use base64::Engine as _;
use keyword_title_core::autocut::image::{self, imageops, ImageFormat, RgbImage};
use keyword_title_core::autocut::stills::{box_into_full, full_into_box, Still};
use keyword_title_core::autocut::{Layout, H, W};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub(super) struct Gemini {
    key: String,
    pub(super) model: String,
    stop: Arc<AtomicBool>,
}

/// 這組金鑰其他工具也在用，上限每分鐘 15 次：這裡最多每分鐘 10 次（所有執行緒共用），留餘裕給別人
const MAX_PER_MINUTE: u64 = 10;
static LAST_CALL: Mutex<Option<Instant>> = Mutex::new(None);
/// 5xx（特別是 503 高負載）退避重試間隔（秒）
const SERVER_RETRY_SECS: [u64; 3] = [5, 10, 20];
/// 429 限流重試次數與預設等待秒數
const RATE_LIMIT_RETRIES: usize = 3;
const RATE_LIMIT_WAIT_SECS: u64 = 20;

/// 整張畫面給 AI 看的大小
pub(super) const WHOLE_W: u32 = 768;
pub(super) const WHOLE_H: u32 = 432;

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

pub(super) fn is_transient_status(code: u16) -> bool {
    matches!(code, 429 | 500 | 502 | 503 | 504)
}

pub(super) fn is_transient_error(err: &str) -> bool {
    ["429", "500", "502", "503", "504"]
        .iter()
        .any(|c| err.contains(&format!("Gemini 回應 {c}")))
}

fn parse_retry_after(header: Option<&str>) -> Option<Duration> {
    let secs: u64 = header?.trim().parse().ok()?;
    Some(Duration::from_secs(secs.clamp(1, 60)))
}

pub(super) fn retry_delay(
    code: u16,
    attempt: usize,
    retry_after: Option<&str>,
) -> Option<Duration> {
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

pub(super) struct Answer {
    pub(super) reference: String,
    pub(super) texts: Vec<String>,
    pub(super) same: Vec<bool>,
    pub(super) studio: Vec<bool>,
    pub(super) ours: Vec<Option<bool>>,
    pub(super) kind: Vec<String>,
}

fn encode_png(img: RgbImage) -> Result<Vec<u8>, String> {
    let mut out = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut out, ImageFormat::Png)
        .map_err(|e| e.to_string())?;
    Ok(out.into_inner())
}

/// 靜圖 1920×1080；滿版圖的小框版本（from_full）先壓進左框，小框圖的滿版版本（from_box）拉回滿版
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

pub(super) fn still_box(st: &Still) -> Result<Vec<u8>, String> {
    use keyword_title_core::autocut::{BAND, BOX};
    let img = open_still(st)?;
    let (bw, bh) = (BOX.2 - BOX.0, BOX.3.min(BAND.0) - BOX.1);
    let crop = if st.layout == Layout::Dual {
        imageops::crop_imm(&img, BOX.0, BOX.1, bw, bh).to_image()
    } else {
        img
    };
    encode_png(imageops::resize(
        &crop,
        bw * 3 / 4,
        bh * 3 / 4,
        imageops::FilterType::Lanczos3,
    ))
}

/// 給 AI 看的右上角範圍 x y w h 與放大倍數（雙框只看左框右上角）
pub(super) fn crop_box(layout: Layout) -> (u32, u32, u32, u32, u32) {
    match layout {
        Layout::Dual => (560, 70, 382, 160, 2),
        Layout::Full | Layout::Overlay => (1280, 40, 640, 210, 1),
    }
}

pub(super) fn still_crop(st: &Still, layout: Layout) -> Result<Vec<u8>, String> {
    let img = open_still(st)?;
    let (x, y, w, h, k) = crop_box(layout);
    let crop = imageops::crop_imm(&img, x, y, w, h).to_image();
    encode_png(imageops::resize(
        &crop,
        w * k,
        h * k,
        imageops::FilterType::Lanczos3,
    ))
}

pub(super) fn still_whole(path: &str) -> Result<Vec<u8>, String> {
    let img = image::open(path)
        .map_err(|e| format!("讀不到靜圖 {path}：{e}"))?
        .to_rgb8();
    encode_png(imageops::resize(
        &img,
        WHOLE_W,
        WHOLE_H,
        imageops::FilterType::Lanczos3,
    ))
}

pub(super) fn still_for_layout(st: &Still, dual: bool) -> Result<Vec<u8>, String> {
    if dual {
        still_box(st)
    } else {
        still_whole(&st.path)
    }
}

pub(super) fn compare_scene_prompt(r: usize, tlen: usize, has_studio: bool) -> String {
    if has_studio {
        format!(
            "以下是台灣電視談話節目的整張畫面截圖，下方的藍底標題條、字幕、跑馬燈、右上角台標都不用管。\n\
             第 1～{r} 張是參考圖：節目裡播出的一支外部素材（例如某一場辯論會、記者會、綜藝節目、活動現場）。\
             第 {s} 張是「本節目自己的攝影棚」樣本（本節目的主持人、佈景、大螢幕）。第 {a}～{b} 張是要判斷的畫面。\n\
             請逐張判斷要判斷的畫面，是不是跟參考圖「同一支翻攝影片／同一場演出或訪談的連續畫面」：同一個場地、佈景、同樣的人物與服裝，只是換了鏡頭角度、遠近或時間點，就算相同；\
             即使在報導同一個新聞事件，不同來源的影片（例如戰機畫面、官員會面、別的場地畫面、別家媒體新聞畫面）一律算不同（same: false）；\
             右上角來源標示僅平台或格式小異沒關係，但如果清楚寫著別的新聞主題／事件名稱，就算不同。本節目棚內主持人／來賓的畫面、別的新聞事件、同一個人在別的場合，都算不同。寧可判 false，不確定就回 same: false。\n\
             另外逐張判斷 studio：畫面裡看得到電視台攝影棚或舞台（主持人、來賓、棚內佈景、棚內大螢幕或觸控螢幕）就是 true；\
             只有下方的藍底標題條、字幕、跑馬燈、台標不算攝影棚，即使背景畫面模糊、晃動或打馬賽克，只要沒看到主持人、來賓或棚內佈景，studio 就是 false。\
             再判斷 ours：看到的是不是「本節目」的攝影棚——\
             跟第 {s} 張樣本同一個棚（同樣的佈景、大螢幕或觸控螢幕、本節目的主持人或來賓）就是 true，\
             就算棚內螢幕上正在播參考素材、或主持人正在講解參考素材的照片也是 true；\
             整個畫面是播出的外部素材本身（例如別的節目、綜藝節目的棚或舞台）就是 false；不確定就是 true。\n\
             只回傳 JSON：{{\"ref\":\"一句話描述參考圖的場景\",\"targets\":[{{\"text\":\"一句話描述這張畫面\",\"studio\":false,\"ours\":false,\"same\":true}}]}}，targets 依序共 {n} 個。",
            s = r + 1,
            a = r + 2,
            b = r + 1 + tlen,
            n = tlen
        )
    } else {
        format!(
            "以下是台灣電視談話節目的整張畫面截圖，下方的藍底標題條、字幕、跑馬燈、右上角台標都不用管。\n\
             第 1～{r} 張是參考圖：節目裡播出的一支外部素材（例如某一場辯論會、記者會、活動現場）。第 {a}～{b} 張是要判斷的畫面。\n\
             請逐張判斷要判斷的畫面，是不是跟參考圖「同一支翻攝影片／同一場演出或訪談的連續畫面」：同一個場地、佈景、同樣的人物與服裝，只是換了鏡頭角度、遠近或時間點，就算相同；\
             即使在報導同一個新聞事件，不同來源的影片（例如戰機畫面、官員會面、別的場地畫面、別家媒體新聞畫面）一律算不同（same: false）；\
             右上角來源標示僅平台或格式小異沒關係，但如果清楚寫著別的新聞主題／事件名稱，就算不同。棚內主持人／來賓的畫面、別的新聞事件、同一個人在別的場合，都算不同。寧可判 false，不確定就回 same: false。\n\
             另外逐張判斷 studio：畫面裡看得到電視台攝影棚（主持人、來賓、棚內佈景、棚內大螢幕或觸控螢幕）就是 true——\
             就算棚內螢幕上正在播參考素材、或主持人正在講解參考素材的照片，也是 true；\
             只有下方的藍底標題條、字幕、跑馬燈、台標不算攝影棚，即使背景畫面模糊、晃動或打馬賽克，只要沒看到主持人、來賓或棚內佈景，studio 就是 false。\n\
             只回傳 JSON：{{\"ref\":\"一句話描述參考圖的場景\",\"targets\":[{{\"text\":\"一句話描述這張畫面\",\"studio\":false,\"same\":true}}]}}，targets 依序共 {n} 個。",
            a = r + 1,
            b = r + tlen,
            n = tlen
        )
    }
}

pub(super) fn compare_box_prompt(r: usize, tlen: usize) -> String {
    format!(
        "以下是台灣電視談話節目「雙框」畫面的左框截圖（左框播素材、右框是棚內來賓，這裡只截了左框）。\n\
         第 1～{r} 張是參考圖：左框播出的一支外部素材（例如某一個綜藝節目、演唱會、活動現場）。第 {a}～{b} 張是要判斷的左框。\n\
         請逐張判斷要判斷的左框，是不是跟參考圖「同一支外部影片／同一場演出或訪談」的畫面：同一個場地、佈景、同樣的人物與服裝，只是換了鏡頭角度、遠近或時間點，就算相同；\
         若左框右上角看得到具體來源標示，僅平台名稱簡寫小異沒關係，但如果清楚寫著不同的新聞主題、事件或帳號名稱，一律算不同（same: false）。\
         報導同一新聞事件的別支影片（例如不同場地、別的社群帳號、不同新聞畫面）一律算不同；不確定就回 same: false。\n\
         另外逐張判斷 studio：左框是本節目自己做的圖卡、名單、文字說明、照片拼貼，或是本節目的攝影棚畫面，就是 true；\
         是播出的外部影片畫面本身就是 false；不確定就是 true。\n\
         只回傳 JSON：{{\"ref\":\"一句話描述參考圖的場景\",\"targets\":[{{\"text\":\"一句話描述這張畫面\",\"studio\":false,\"same\":true}}]}}，targets 依序共 {n} 個。",
        a = r + 1,
        b = r + tlen,
        n = tlen
    )
}

pub(super) fn compare_label_prompt(r: usize, tlen: usize) -> String {
    format!(
        "以下是台灣電視節目畫面右上角「來源標示」區域的截圖。來源標示是白色或灰色的小字，例如「翻攝 IG / 伊朗女忍者」「翻攝 Youtube 少康戰情室」「翻攝 抖音 / 中國辦公大樓空置」，也可能只有一行說明文字；截圖裡可能還有別台的台標、字幕，那些不算。\n\
         第 1～{r} 張是參考圖（同一個來源）。第 {a}～{b} 張是要判斷的畫面。\n\
         請先讀出參考圖的來源標示文字，再逐張判斷要判斷的畫面裡是否出現「完全相同」的來源標示（平台和主題都要相同；畫面內容、背景不同沒關係）。看不到任何來源標示就算不同；若參考圖本身沒有來源標示，ref 填空字串且全部判為 false，絕不可把要判斷的畫面的文字當成參考圖的字。若參考圖只有單行通用平台字樣（例如只有「翻攝 X」「翻攝 抖音」「翻攝 網路」而沒有第二行主題說明），無法確認是否同一支素材，請全部判為 false。\n\
         只回傳 JSON：{{\"ref\":\"參考圖的來源標示\",\"targets\":[{{\"text\":\"讀到的來源標示，沒有就空字串\",\"same\":true}}]}}，targets 依序共 {n} 個。",
        a = r + 1,
        b = r + tlen,
        n = tlen
    )
}

impl Gemini {
    pub(super) fn new(key: String, model: String, stop: Arc<AtomicBool>) -> Gemini {
        Gemini { key, model, stop }
    }

    pub(super) fn compare_scene(
        &self,
        refs: &[Vec<u8>],
        targets: &[Vec<u8>],
        studio: Option<&Vec<u8>>,
    ) -> Result<Answer, String> {
        let prompt = compare_scene_prompt(refs.len(), targets.len(), studio.is_some());
        if let Some(sample) = studio {
            let mut all = refs.to_vec();
            all.push(sample.clone());
            return self.ask(prompt, &all, targets, true);
        }
        self.ask(prompt, refs, targets, false)
    }

    pub(super) fn compare_box(
        &self,
        refs: &[Vec<u8>],
        targets: &[Vec<u8>],
    ) -> Result<Answer, String> {
        let prompt = compare_box_prompt(refs.len(), targets.len());
        self.ask(prompt, refs, targets, false)
    }

    pub(super) fn classify(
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
            format!(
                "{}是「雙框」畫面的左框（左框播素材、右框是棚內來賓，只截了左框），其他是整張畫面。",
                idx.join("、")
            )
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

    pub(super) fn compare(&self, refs: &[Vec<u8>], targets: &[Vec<u8>]) -> Result<Answer, String> {
        let prompt = compare_label_prompt(refs.len(), targets.len());
        self.ask(prompt, refs, targets, false)
    }

    /// 每張圖前面都標上「第 N 張（參考圖／要判斷的畫面 j）」：避免 AI 把棚內樣本當成要判斷的畫面（11/07 回歸）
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
            parts.push(
                serde_json::json!({ "inline_data": { "mime_type": "image/png", "data": b64(img) } }),
            );
        }
        for (j, img) in targets.iter().enumerate() {
            parts.push(serde_json::json!({ "text": format!("第 {} 張（要判斷的畫面 {}，對應 targets 第 {} 個）", refs.len() + j + 1, j + 1, j + 1) }));
            parts.push(
                serde_json::json!({ "inline_data": { "mime_type": "image/png", "data": b64(img) } }),
            );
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
pub(super) fn load_cache(path: &Path) -> HashMap<String, (bool, String)> {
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

pub(super) fn append_cache(path: &Path, key: &str, same: bool, note: &str) {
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
