//! 靜圖 → 版型、來源字樣板、小灰階。吃已解碼的圖（讀檔在 app 端）。

use super::frame::{
    box_gray, detect_pillarbox_x, full_top_gray, layout_from_strip, luma, small_gray, Mask, Strip,
};
use super::{Layout, BAND, BOX, FULL_IN_BOX, H, ROI_DUAL, ROI_FULL, W};
use image::{imageops, GrayImage, RgbImage};

#[derive(Clone)]
pub struct Still {
    /// 顯示名稱（報告用；段落子資料夾裡的會帶「第N段/」）
    pub name: String,
    /// 完整路徑（出片時給 ffmpeg）
    pub path: String,
    /// 放在靜圖資料夾的「第N段」子資料夾＝只給第 N 段用；直接放在資料夾裡＝每段都比
    pub segment: Option<usize>,
    pub layout: Layout,
    /// 屬於哪一個來源字樣板（沒有來源字＝None）
    pub template: Option<usize>,
    /// 輪播時確認來源相同用（`rotation_pool`）
    pub source: SourceText,
    /// 80×45 灰階（比相似度用）
    pub small: GrayImage,
    /// 直式純黑黑邊扣除後的內容欄範圍 `(x0, x1)`（`None`＝無明顯黑邊，走原本整張 NCC）
    pub content_x: Option<(u32, u32)>,
    /// 原始寬或高明顯非 1920×1080（差距 ≥ `NON_1080P_TOL_PCT`%）：裁切截圖易導致來源字位移出 ROI，需進入本機 AI 補判
    pub non_1080p: bool,
    /// 滿版靜圖自動做的「小框版本」（layout＝Dual、path 是原本的滿版圖）：同一支素材在雙框左框播時也比得到。
    /// 只比畫面（沒有來源字樣板），出片時把滿版圖照 `FULL_IN_BOX` 壓進小框蓋上
    pub from_full: bool,
    /// 小框靜圖自動做的「滿版版本」（layout＝Full、path 是原本的小框圖）：同一支素材放成滿版時也比得到。
    /// 只比畫面（沒有來源字樣板），出片時把左框那塊照 `FULL_IN_BOX` 拉回滿版蓋上（`box_into_full`）
    pub from_box: bool,
}

impl Still {
    /// 從別張靜圖自動做出來的（滿版圖的小框版本、小框圖的滿版版本）
    pub fn derived(&self) -> bool {
        self.from_full || self.from_box
    }

    /// 檔案本身的版型（出片時決定怎麼切圖）
    pub fn file_layout(&self) -> Layout {
        match (self.from_full, self.from_box) {
            (true, _) => Layout::Full,
            (_, true) => Layout::Dual,
            _ => self.layout,
        }
    }
}

#[derive(Clone)]
pub struct Template {
    pub layout: Layout,
    pub mask: Mask,
    pub stills: Vec<usize>,
    /// 只有一行（「翻攝 X」「翻攝 微博」沒有說明）：別的素材常常一模一樣，字形像不能當證據
    pub generic: bool,
    /// 兩行以上：第二行從樣板的第幾列開始（比對時第二行也要像，見 `Mask::iou_parts`）
    pub split: Option<usize>,
}

impl Template {
    /// 這一格的來源字跟樣板像不像：兩行以上取「整個」和「第二行以下」比較低的那個
    pub fn score(&self, label: &Mask) -> f32 {
        match self.split {
            Some(split) => {
                let (full, below) = self.mask.iou_parts(label, split);
                full.min(below)
            }
            None => self.mask.iou(label),
        }
    }
}

#[derive(Clone, Default)]
pub struct StillSet {
    pub stills: Vec<Still>,
    pub templates: Vec<Template>,
    /// `for_segment` 排除掉的靜圖（別段的）；空的＝全部可用
    pub off: Vec<bool>,
    /// 樣板 a、b 是不是同一個來源字（同一個樣板，或字形 IoU ≥ 0.5：同一個來源字的靜圖背景不同，沒併成一個樣板）
    pub kin: Vec<Vec<bool>>,
}

/// 來源字比對算法的版本（label-v3：兩行來源字第二行逐字比）
const SIGNATURE_VERSION: &str = "label-v3";

/// 靜圖原始寬或高與 1920×1080 差距達此比例（≥ 2%）時視為裁切截圖：來源字易位移出 ROI，放寬進入本機 AI 補判
const NON_1080P_TOL_PCT: u32 = 2;

/// 兩張靜圖的來源字每一塊至少要重疊幾成才算同一個來源（見 `SourceText::same`）
const SAME_SOURCE: f32 = 0.65;

/// 透明遮版／公版圖卡偵測：alpha 低於此門檻的像素視為透明挖空（排除邊緣抗鋸齒微幅半透明）
const ALPHA_TRANSPARENT_MAX: u8 = 16;
/// 整張圖至少有此百分比的像素為透明挖空（且至少有不透明像素），才自動視為 `Layout::Overlay` 原位疊加圖卡
const ALPHA_CUTOUT_MIN_TRANSPARENT_PCT: u64 = 5;

/// 檔名前綴對應的播出時段／段落提示（例：`23-2` → 第 5 段、`22` → 前半場第 1～3 段）
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrefixSegmentHint {
    /// 明確寫到小段，例如 `22-1`（第 1 段）、`23-2`（第 5 段）
    Exact { code: String, segment: usize },
    /// 只寫 `22`（前半場第 1～3 段）或 `23`（後半場第 4 段起）
    Half { code: String, first_segment: usize },
}

impl PrefixSegmentHint {
    pub fn code(&self) -> &str {
        match self {
            PrefixSegmentHint::Exact { code, .. } | PrefixSegmentHint::Half { code, .. } => code,
        }
    }

    pub fn summary(&self) -> String {
        match self {
            PrefixSegmentHint::Exact { code, segment } => format!("{code}→第{segment}段"),
            PrefixSegmentHint::Half {
                code,
                first_segment: 1,
            } => format!("{code}→前半場(第1~3段)"),
            PrefixSegmentHint::Half { code, .. } => format!("{code}→後半場(第4段起)"),
        }
    }
}

/// 從檔名（或含子資料夾的顯示名）辨識開頭 `22`／`23`／`22-1`／`23-2` 段落編號提示
pub fn segment_hint_of_name(name: &str) -> Option<PrefixSegmentHint> {
    let base = file_name(name).trim_start();
    let (h, rest) = if let Some(r) = base.strip_prefix("22") {
        (22usize, r)
    } else {
        let r = base.strip_prefix("23")?;
        (23usize, r)
    };
    let rest_trimmed = rest.trim_start_matches(' ');
    let sep = |c: char| matches!(c, '-' | '－' | '_');
    let after_first_sep = rest_trimmed.strip_prefix(sep)?;
    let after = after_first_sep.trim_start_matches(' ');
    let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
    if let Ok(sub) = digits.parse::<usize>() {
        let rem = after[digits.len()..].trim_start_matches(' ');
        if (1..=6).contains(&sub) && rem.starts_with(sep) {
            let base_seg = if h == 22 { 0 } else { 3 };
            let segment = (base_seg + sub).min(crate::render::MAX_SEGMENTS);
            return Some(PrefixSegmentHint::Exact {
                code: format!("{h}-{sub}"),
                segment,
            });
        }
    }
    // 排除像 `22-00` 或沒有主題文字的純數字檔名
    if after.is_empty() || after.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        return None;
    }
    Some(PrefixSegmentHint::Half {
        code: h.to_string(),
        first_segment: if h == 22 { 1 } else { 4 },
    })
}

/// 判斷一張 RGBA 圖片是否為帶透明挖空的遮版／公版圖卡（如 `關鍵遮版(小).png`）
pub fn has_alpha_cutout(rgba: &image::RgbaImage) -> bool {
    let total = u64::from(rgba.width()) * u64::from(rgba.height());
    if total == 0 {
        return false;
    }
    let mut transparent = 0u64;
    let mut opaque_any = false;
    for px in rgba.pixels() {
        if px[3] <= ALPHA_TRANSPARENT_MAX {
            transparent += 1;
        }
        if px[3] > ALPHA_TRANSPARENT_MAX {
            opaque_any = true;
        }
    }
    opaque_any && transparent * 100 >= total * ALPHA_CUTOUT_MIN_TRANSPARENT_PCT
}

/// 檔名（不含資料夾）
fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// 段落子資料夾名稱：`第2段`、`第二段`、`第十段` → 2..=10
pub fn segment_of_dir(dir: &str) -> Option<usize> {
    let n = dir.strip_prefix('第')?.strip_suffix('段')?;
    n.parse().ok().or_else(|| {
        ["一", "二", "三", "四", "五", "六", "七", "八", "九", "十"]
            .iter()
            .position(|c| *c == n)
            .map(|k| k + 1)
    })
}

/// 路徑的上一層是段落子資料夾 → 第幾段
pub fn segment_of_path(path: &str) -> Option<usize> {
    let mut parts = path.rsplit(['/', '\\']);
    parts.next()?;
    segment_of_dir(parts.next()?)
}

/// 判斷一張靜圖本身是滿版還是雙框（跟 `StillSet::build` 用同一條中縫偵測規則）
pub fn detect_layout(img: &RgbImage) -> Layout {
    let resized;
    let img = if img.dimensions() != (W, H) {
        resized = imageops::resize(img, W, H, imageops::FilterType::Triangle);
        &resized
    } else {
        img
    };
    let lum = |x: u32, y: u32| luma(&img.get_pixel(x, y).0);
    let mut strip: Strip = [[0f32; 48]; 72];
    for (r, row) in strip.iter_mut().enumerate() {
        for (c, v) in row.iter_mut().enumerate() {
            *v = (0..10)
                .map(|k| lum(938 + c as u32, 90 + r as u32 * 10 + k))
                .sum::<f32>()
                / 10.0;
        }
    }
    layout_from_strip(&strip)
}

impl StillSet {
    /// `(顯示名稱, 路徑, 圖)`，依檔名排序後處理（樣板編號、每格相似度的順序跟著走，順序要固定）。
    /// 用檔名不用完整路徑排：靜圖從一段的子資料夾搬到另一段，順序不變、不用重新掃描
    pub fn build(mut images: Vec<(String, String, RgbImage)>) -> StillSet {
        images.sort_by(|a, b| {
            file_name(&a.1)
                .cmp(file_name(&b.1))
                .then_with(|| a.1.cmp(&b.1))
        });
        let mut stills = Vec::new();
        let mut templates: Vec<Template> = Vec::new();
        let mut fulls: Vec<(usize, RgbImage)> = Vec::new();
        let mut duals: Vec<(usize, RgbImage)> = Vec::new();
        for (name, path, img) in images {
            let (orig_w, orig_h) = img.dimensions();
            let non_1080p = orig_w.abs_diff(W) * 100 >= W * NON_1080P_TOL_PCT
                || orig_h.abs_diff(H) * 100 >= H * NON_1080P_TOL_PCT;
            let img = if img.dimensions() != (W, H) {
                imageops::resize(&img, W, H, imageops::FilterType::Triangle)
            } else {
                img
            };
            let layout = detect_layout(&img);
            let (rx, ry, rw, rh) = if layout == Layout::Full {
                ROI_FULL
            } else {
                ROI_DUAL
            };
            let lum = |x: u32, y: u32| luma(&img.get_pixel(x, y).0);
            let m = Mask::from_fn(rw as usize, rh as usize, |x, y| {
                lum(rx + x as u32, ry + y as u32)
            });
            let idx = stills.len();
            let template = if m.count >= if layout == Layout::Full { 120 } else { 50 } {
                // 同一個來源字只留一份樣板，靜圖掛在它底下
                match templates
                    .iter()
                    .position(|t| t.layout == layout && t.mask.iou(&m) >= 0.75)
                {
                    Some(k) => {
                        templates[k].stills.push(idx);
                        Some(k)
                    }
                    None => {
                        let lines = m.line_spans();
                        let generic = lines.len() <= 1;
                        // 第二行開頭往上留 2 列（對齊有 ±2 px 的誤差）
                        let split = lines.get(1).map(|l| l.0.saturating_sub(2));
                        templates.push(Template {
                            layout,
                            mask: m,
                            stills: vec![idx],
                            generic,
                            split,
                        });
                        Some(templates.len() - 1)
                    }
                }
            } else {
                None
            };
            let s320 = imageops::resize(&img, 320, 180, imageops::FilterType::Triangle);
            let small = small_gray(&s320, layout);
            let segment = segment_of_path(&path);
            let source = SourceText::from_image(&img, layout);
            if layout == Layout::Full {
                fulls.push((idx, img.clone()));
            } else {
                duals.push((idx, img.clone()));
            }
            let content_x = detect_pillarbox_x(&small);
            stills.push(Still {
                name,
                path,
                segment,
                layout,
                template,
                source,
                small,
                content_x,
                non_1080p,
                from_full: false,
                from_box: false,
            });
        }
        // 滿版靜圖的小框版本：排在所有靜圖後面（原本的編號、樣板都不變）。製作單位現在只給滿版大圖，
        // 同一支素材在雙框左框播時要靠這張比到。只比畫面、不做來源字樣板（壓進小框的字太小，容易誤認）
        for (k, img) in fulls {
            let canvas = full_into_box(&img);
            let s320 = imageops::resize(&canvas, 320, 180, imageops::FilterType::Triangle);
            let small = box_gray(&s320);
            let content_x = detect_pillarbox_x(&small);
            let base = &stills[k];
            let still = Still {
                name: format!("{}（小框）", base.name),
                path: base.path.clone(),
                segment: base.segment,
                layout: Layout::Dual,
                template: None,
                source: SourceText::from_image(&canvas, Layout::Dual),
                small,
                content_x,
                non_1080p: false,
                from_full: true,
                from_box: false,
            };
            stills.push(still);
        }
        // 小框靜圖的滿版版本：再排在後面。12/02 製作單位只給小框截圖，同一支素材大框、小框都會播。
        // 只比滿版畫面字幕以上那塊（`full_top_gray`），不做來源字樣板（小框的字放大後跟滿版的字對不上）
        for (k, img) in duals {
            let canvas = box_into_full(&img);
            let s320 = imageops::resize(&canvas, 320, 180, imageops::FilterType::Triangle);
            let small = full_top_gray(&s320);
            let content_x = detect_pillarbox_x(&small);
            let base = &stills[k];
            let still = Still {
                name: format!("{}（滿版）", base.name),
                path: base.path.clone(),
                segment: base.segment,
                layout: Layout::Full,
                template: None,
                source: SourceText::from_image(&canvas, Layout::Full),
                small,
                content_x,
                non_1080p: false,
                from_full: false,
                from_box: true,
            };
            stills.push(still);
        }
        let kin = (0..templates.len())
            .map(|a| {
                (0..templates.len())
                    .map(|b| {
                        a == b
                            || (templates[a].layout == templates[b].layout
                                && templates[a].mask.iou(&templates[b].mask) >= 0.5)
                    })
                    .collect()
            })
            .collect();
        StillSet {
            stills,
            templates,
            off: Vec::new(),
            kin,
        }
    }

    /// 樣板 a、b 是不是同一個來源字
    pub fn same_label(&self, a: usize, b: usize) -> bool {
        a == b
            || self
                .kin
                .get(a)
                .and_then(|r| r.get(b))
                .copied()
                .unwrap_or(false)
    }

    /// 第 n 段能用的靜圖：共用的（直接放在資料夾裡）＋放在這段子資料夾的。
    /// 靜圖編號不變（每格的相似度照舊對得上），別段的標成 off、從來源字樣板底下拿掉。沒有要排除的回傳 None
    pub fn for_segment(&self, n: usize) -> Option<StillSet> {
        self.for_segment_with(n, &[])
    }

    /// 同 `for_segment`，另外把 `also` 這幾段子資料夾的靜圖也算進來（那幾段的素材在第 n 段重播，見 `plan::reused_segments`）
    pub fn for_segment_with(&self, n: usize, also: &[usize]) -> Option<StillSet> {
        if !self.off.is_empty() {
            return None; // 已經是某一段的
        }
        let off: Vec<bool> = self
            .stills
            .iter()
            .map(|s| s.segment.is_some_and(|g| g != n && !also.contains(&g)))
            .collect();
        if !off.contains(&true) {
            return None;
        }
        let templates = self
            .templates
            .iter()
            .map(|t| Template {
                stills: t.stills.iter().copied().filter(|&k| !off[k]).collect(),
                ..t.clone()
            })
            .collect();
        Some(StillSet {
            stills: self.stills.clone(),
            templates,
            off,
            kin: self.kin.clone(),
        })
    }

    pub fn is_off(&self, k: usize) -> bool {
        self.off.get(k).copied().unwrap_or(false)
    }

    /// 掛進一張手動遮罩或覆寫指定的外部圖片（不在靜圖資料夾裡）：不改自動比對與簽名。
    /// 一般圖片同時補上滿版／小框兩個版型項目；透明挖空圖卡（`Layout::Overlay`）只掛單一原位透明疊加項目。
    pub fn push_manual_still_with_layout(
        &mut self,
        name: String,
        path: String,
        file_layout: Layout,
    ) -> Vec<usize> {
        let primary = self.stills.len();
        self.stills.push(Still {
            name: name.clone(),
            path: path.clone(),
            segment: None,
            layout: file_layout,
            template: None,
            source: SourceText::empty(),
            small: GrayImage::new(1, 1),
            content_x: None,
            non_1080p: false,
            from_full: false,
            from_box: false,
        });
        let (other_layout, suffix, from_full, from_box) = match file_layout {
            Layout::Full => (Layout::Dual, "小框", true, false),
            Layout::Dual => (Layout::Full, "滿版", false, true),
            Layout::Overlay => return vec![primary],
        };
        let derived = self.stills.len();
        self.stills.push(Still {
            name: format!("{name}（{suffix}）"),
            path,
            segment: None,
            layout: other_layout,
            template: None,
            source: SourceText::empty(),
            small: GrayImage::new(1, 1),
            content_x: None,
            non_1080p: false,
            from_full,
            from_box,
        });
        vec![primary, derived]
    }

    /// 遮罩輪播可以用的靜圖：第一張是 `k`，後面接來源字一字不差的（同版型、這段能用）。
    /// 樣板分不出來：同一個來源字背景不同時會分到不同樣板（10/30 第 6 段 8 張都是「翻攝 X／亞美尼亞國會變格鬥場」，分在 4 個樣板）。
    /// 只有一行（「翻攝 X」）的不同素材常常一模一樣，沒有來源字的看不出來源，都不輪播
    pub fn rotation_pool(&self, k: usize) -> Vec<usize> {
        let s = &self.stills[k];
        let with_detail = |o: &Still| o.template.is_some_and(|t| !self.templates[t].generic);
        if !with_detail(s) {
            return vec![k];
        }
        let mut pool: Vec<usize> = (0..self.stills.len())
            .filter(|&o| {
                o == k
                    || (!self.is_off(o)
                        && self.stills[o].layout == s.layout
                        && with_detail(&self.stills[o])
                        && s.source.same(&self.stills[o].source))
            })
            .collect();
        let at = pool.iter().position(|&o| o == k).unwrap_or(0);
        pool.rotate_left(at);
        pool
    }

    /// 快取簽名：每張靜圖的檔名＋版型＋樣板編號。靜圖增減、換圖造成判斷改變，簽名就不同
    /// 開頭是比對算法的版本：每格來源字比對的算法改了就換，舊的掃描快取全部作廢重掃
    pub fn signature(&self) -> String {
        let stills = self.stills.iter().map(|s| {
            let kind = if s.from_full {
                "|box"
            } else if s.from_box {
                "|full"
            } else {
                ""
            };
            let pb = s
                .content_x
                .map_or_else(String::new, |(x0, x1)| format!("|pb:{x0}-{x1}"));
            format!(
                "{}|{}|{}{kind}{pb}",
                file_name(&s.path),
                s.layout == Layout::Dual,
                s.template.map(|t| t as i64).unwrap_or(-1)
            )
        });
        std::iter::once(SIGNATURE_VERSION.to_string())
            .chain(stills)
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// 報告開頭的靜圖清單
    pub fn report(&self) -> String {
        let mut r = format!(
            "== 靜圖 {} 張、來源字樣板 {} 個 ==\n",
            self.stills.len(),
            self.templates.len()
        );
        for s in &self.stills {
            let t = s
                .template
                .map(|k| format!("樣板 #{k}"))
                .unwrap_or_else(|| "無來源字→比畫面".into());
            let seg = s
                .segment
                .map(|n| format!("只用在第 {n} 段"))
                .unwrap_or_else(|| {
                    if !s.derived() {
                        if let Some(hint) = segment_hint_of_name(&s.name) {
                            return format!(
                                "每段都比（★前綴 {}，建議移入對應段落子資料夾避免跨段誤遮）",
                                hint.summary()
                            );
                        }
                    }
                    "每段都比".into()
                });
            let layout = if s.from_full {
                "滿版圖壓進小框"
            } else if s.from_box {
                "小框圖拉成滿版"
            } else {
                s.layout.zh()
            };
            r.push_str(&format!("  {}  {}  {}  {}\n", s.name, layout, t, seg));
        }
        r
    }
}

/// 滿版圖照實際雙框的樣子壓進左框（`FULL_IN_BOX` 那塊壓成 BOX.0..BOX.2 × BOX.1..BAND.0），框外黑色
pub fn full_into_box(img: &RgbImage) -> RgbImage {
    let (x, y, w, h) = FULL_IN_BOX;
    let part = imageops::crop_imm(img, x, y, w, h).to_image();
    let squeezed = imageops::resize(
        &part,
        BOX.2 - BOX.0,
        BAND.0 - BOX.1,
        imageops::FilterType::Triangle,
    );
    let mut canvas = RgbImage::new(W, H);
    imageops::replace(&mut canvas, &squeezed, BOX.0 as i64, BOX.1 as i64);
    canvas
}

/// 小框圖的左框（BOX.0..BOX.2 × BOX.1..BAND.0）照 `FULL_IN_BOX` 拉回滿版（`full_into_box` 反過來）。
/// FULL_IN_BOX 外面那一圈小框裡看不到：用同一塊整張拉滿墊底，不留黑邊
pub fn box_into_full(img: &RgbImage) -> RgbImage {
    let (x, y, w, h) = FULL_IN_BOX;
    let part = imageops::crop_imm(img, BOX.0, BOX.1, BOX.2 - BOX.0, BAND.0 - BOX.1).to_image();
    let mut canvas = imageops::resize(&part, W, H, imageops::FilterType::Triangle);
    let fit = imageops::resize(&part, w, h, imageops::FilterType::Triangle);
    imageops::replace(&mut canvas, &fit, x as i64, y as i64);
    canvas
}

/// 靜圖右上角來源字的點陣（比 `Mask` 範圍寬、只留白字黑邊的點），輪播時確認兩張靜圖的來源字一字不差
#[derive(Clone)]
pub struct SourceText {
    w: usize,
    h: usize,
    bits: Vec<bool>,
    /// 一塊約一個字寬（比對時逐塊比）
    block: (usize, usize),
}

impl SourceText {
    fn empty() -> SourceText {
        SourceText {
            w: 0,
            h: 0,
            bits: Vec::new(),
            block: (1, 1),
        }
    }

    fn from_image(img: &RgbImage, layout: Layout) -> SourceText {
        // 滿版的字約 26×30；雙框的字小一號
        let ((x0, y0, w, h), block) = if layout == Layout::Full {
            ((1390, 85, 530, 120), (26, 30))
        } else {
            ((700, 100, 340, 100), (16, 18))
        };
        let mut bits = Vec::with_capacity((w * h) as usize);
        for y in y0..y0 + h {
            for x in x0..x0 + w {
                let v = luma(&img.get_pixel(x, y).0);
                // 字是白的、外面有一圈黑邊
                let on = v >= 175.0
                    && (y.saturating_sub(3)..=(y + 3).min(H - 1)).any(|yy| {
                        (x.saturating_sub(3)..=(x + 3).min(W - 1))
                            .any(|xx| luma(&img.get_pixel(xx, yy).0) <= v - 60.0)
                    });
                bits.push(on);
            }
        }
        SourceText {
            w: w as usize,
            h: h as usize,
            bits,
            block,
        }
    }

    /// 兩張的字是不是一樣：整體對齊（±2 px）後逐塊比，取最差的一塊。
    /// 兩邊都有筆畫的塊才比（背景雜的圖會多出一些亮點，字不會少）；比得到的塊太少＝看不出來，不算一樣。
    /// 10/30 的靜圖：同來源最低 0.69，不同來源最高 0.52（「10 元」跟「1000 元」0.28）
    fn same(&self, o: &SourceText) -> bool {
        let at = |t: &SourceText, x: i32, y: i32| {
            x >= 0
                && y >= 0
                && (x as usize) < t.w
                && (y as usize) < t.h
                && t.bits[y as usize * t.w + x as usize]
        };
        let (w, h) = (self.w as i32, self.h as i32);
        let (mut best, mut off) = (-1i32, (0, 0));
        for dy in -2..=2 {
            for dx in -2..=2 {
                let mut inter = 0;
                for y in 0..h {
                    for x in 0..w {
                        inter += (at(self, x, y) && at(o, x + dx, y + dy)) as i32;
                    }
                }
                if inter > best {
                    (best, off) = (inter, (dx, dy));
                }
            }
        }
        let (bw, bh) = (self.block.0 as i32, self.block.1 as i32);
        let min_px = bw * bh / 32;
        let (mut compared, mut worst) = (0, 1f32);
        for y0 in (0..h).step_by(self.block.1) {
            for x0 in (0..w).step_by(self.block.0) {
                let (mut s, mut t, mut inter) = (0, 0, 0);
                for y in y0..(y0 + bh).min(h) {
                    for x in x0..(x0 + bw).min(w) {
                        let (p, q) = (at(self, x, y), at(o, x + off.0, y + off.1));
                        s += p as i32;
                        t += q as i32;
                        inter += (p && q) as i32;
                    }
                }
                if s >= min_px && t >= min_px {
                    compared += 1;
                    worst = worst.min(inter as f32 / s.min(t) as f32);
                }
            }
        }
        compared >= 4 && worst >= SAME_SOURCE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 滿版靜圖：右上角來源字區畫一個白色字形（offset 讓字形不同）
    fn still_with_label(shape: u32) -> RgbImage {
        RgbImage::from_fn(W, H, |x, y| {
            let (lx, ly) = (x.wrapping_sub(ROI_FULL.0), y.wrapping_sub(ROI_FULL.1));
            let on = lx < 160 && ly < 80 && (lx / 8 + ly / 8 * shape).is_multiple_of(3);
            if on {
                image::Rgb([240, 240, 240])
            } else {
                image::Rgb([((x / 7) % 90) as u8 + 20, 60, ((y / 5) % 80) as u8 + 20])
            }
        })
    }

    #[test]
    fn same_label_shares_template() {
        let a = still_with_label(1);
        let set = StillSet::build(vec![
            ("b.jpg".into(), "/s/b.jpg".into(), a.clone()),
            ("a.jpg".into(), "/s/a.jpg".into(), a),
            ("c.jpg".into(), "/s/c.jpg".into(), still_with_label(2)),
            (
                "d.jpg".into(),
                "/s/d.jpg".into(),
                RgbImage::from_pixel(W, H, image::Rgb([50, 50, 50])),
            ),
        ]);
        let names: Vec<&str> = set.stills.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "a.jpg",
                "b.jpg",
                "c.jpg",
                "d.jpg",
                "a.jpg（小框）",
                "b.jpg（小框）",
                "c.jpg（小框）",
                "d.jpg（小框）"
            ],
            "依路徑排序，小框版本排在最後"
        );
        assert!(set.stills[..4]
            .iter()
            .all(|s| s.layout == Layout::Full && !s.from_full));
        assert!(set.stills[4..].iter().all(|s| s.layout == Layout::Dual
            && s.from_full
            && s.template.is_none()
            && s.path.starts_with("/s/")));
        assert_eq!(set.stills[0].template, Some(0));
        assert_eq!(set.stills[1].template, Some(0));
        assert_eq!(set.stills[2].template, Some(1));
        assert_eq!(set.stills[3].template, None, "沒有來源字");
        assert_eq!(set.templates[0].stills, vec![0, 1]);
        assert!(set
            .signature()
            .starts_with("label-v3\na.jpg|false|0\nb.jpg|false|0"));
        assert!(
            set.for_segment(1).is_none(),
            "沒有放進段落子資料夾的，不用排除"
        );
    }

    #[test]
    fn signature_marks_pillarboxed_stills_only() {
        let mut pb = RgbImage::from_pixel(W, H, image::Rgb([0, 0, 0]));
        for y in 0..H {
            for x in 600..1320 {
                let v = ((x + y) % 150 + 60) as u8;
                pb.put_pixel(x, y, image::Rgb([v, v, v]));
            }
        }
        let full = RgbImage::from_pixel(W, H, image::Rgb([90, 90, 90]));
        let set = StillSet::build(vec![
            ("normal.jpg".into(), "/s/normal.jpg".into(), full),
            ("pb.jpg".into(), "/s/pb.jpg".into(), pb),
        ]);
        let sig = set.signature();
        let lines: Vec<&str> = sig.lines().collect();
        assert_eq!(lines[1], "normal.jpg|false|-1");
        assert!(
            lines[2].starts_with("pb.jpg|false|-1|pb:"),
            "直式黑邊靜圖應更新簽名以重掃：{sig}"
        );
    }

    #[test]
    fn rotation_only_uses_same_source_stills() {
        let a = still_with_label(1);
        let mut set = StillSet::build(vec![
            ("a.jpg".into(), "/s/a.jpg".into(), a.clone()),
            ("b.jpg".into(), "/s/b.jpg".into(), a.clone()),
            ("c.jpg".into(), "/s/c.jpg".into(), a),
            ("d.jpg".into(), "/s/d.jpg".into(), still_with_label(2)),
            (
                "e.jpg".into(),
                "/s/e.jpg".into(),
                RgbImage::from_pixel(W, H, image::Rgb([50, 50, 50])),
            ),
        ]);
        // 測試圖的字形只算得出一行，這裡當成有說明的來源字
        set.templates.iter_mut().for_each(|t| t.generic = false);
        assert_eq!(
            set.rotation_pool(1),
            vec![1, 2, 0],
            "自己先，來源不同的不混進來"
        );
        assert_eq!(set.rotation_pool(3), vec![3]);
        assert_eq!(set.rotation_pool(4), vec![4], "沒有來源字不輪播");
        let mut one_line = set.clone();
        one_line.templates.iter_mut().for_each(|t| t.generic = true);
        assert_eq!(
            one_line.rotation_pool(0),
            vec![0],
            "只有一行的來源字看不出是不是同一個來源"
        );
        let m = crate::autocut::plan::MaskSeg {
            start: 0,
            end: (17.0 * crate::autocut::FPS) as usize,
            layout: Layout::Full,
            still: 0,
            by_label: true,
            iou: 0.9,
            ai: false,
            note: None,
            rotate_pool: Vec::new(),
        };
        let fps = crate::autocut::FPS;
        let turns = crate::autocut::plan::rotate_mask(&set, &m, 7.0);
        assert_eq!(
            turns.iter().map(|t| t.still).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        assert_eq!(turns[1].start, (7.0 * fps) as usize);
        assert_eq!(turns[2].end, m.end, "最後接到結尾");
        assert!(
            turns.windows(2).all(|w| w[0].end == w[1].start),
            "中間不能露出原畫面"
        );
        let short = crate::autocut::plan::MaskSeg {
            end: (8.0 * fps) as usize,
            ..m.clone()
        };
        assert_eq!(
            crate::autocut::plan::rotate_mask(&set, &short, 7.0).len(),
            1,
            "剩不到 2 秒不另外換一張"
        );
        assert_eq!(
            crate::autocut::plan::rotate_mask(&set, &m, 0.0),
            vec![m.clone()],
            "0＝不輪播"
        );
    }

    /// 11/20 第 2 段：製作單位只給滿版大圖，素材在雙框左框播。小框版本要比得到同一支素材、比不到別的
    #[test]
    fn full_still_matches_same_footage_in_small_box() {
        use crate::autocut::frame::{box_gray, ncc};
        let footage = |seed: u32| {
            RgbImage::from_fn(W, H, |x, y| {
                image::Rgb([
                    ((x * seed / 9 + y / 4) % 200) as u8 + 20,
                    ((y * seed / 13) % 150) as u8 + 40,
                    ((x / 11 + y / 7 * seed) % 180) as u8 + 30,
                ])
            })
        };
        let set = StillSet::build(vec![("a.jpg".into(), "/s/a.jpg".into(), footage(3))]);
        let boxed = set
            .stills
            .iter()
            .find(|s| s.from_full)
            .expect("滿版圖要有小框版本");
        // 實際的雙框畫面：左框是同一支素材壓進去，框外是背景，字幕帶有字
        let dual_frame = |seed: u32| {
            let mut f = full_into_box(&footage(seed));
            for (x, y, p) in f.enumerate_pixels_mut() {
                if !(BOX.0..BOX.2).contains(&x) || !(BOX.1..BAND.0).contains(&y) {
                    *p = image::Rgb([((x + y) % 60) as u8, 30, 120]);
                }
                if (BAND.0..BAND.1).contains(&y) && (x / 13) % 3 == 0 {
                    *p = image::Rgb([250, 250, 250]);
                }
            }
            imageops::resize(&f, 320, 180, imageops::FilterType::Triangle)
        };
        let same = ncc(&boxed.small, &box_gray(&dual_frame(3)));
        let other = ncc(&boxed.small, &box_gray(&dual_frame(7)));
        assert!(same > 0.95, "同一支素材 {same}");
        assert!(other < 0.5, "別的素材 {other}");
    }

    /// 12/02 紅果短劇：製作單位只給小框截圖，同一支素材也會放成滿版。滿版版本要比得到同一支、比不到別的
    #[test]
    fn small_still_matches_same_footage_full_screen() {
        use crate::autocut::frame::{full_top_gray, ncc};
        let footage = |seed: u32| {
            RgbImage::from_fn(W, H, |x, y| {
                image::Rgb([
                    ((x * seed / 9 + y / 4) % 200) as u8 + 20,
                    ((y * seed / 13) % 150) as u8 + 40,
                    ((x / 11 + y / 7 * seed) % 180) as u8 + 30,
                ])
            })
        };
        // 小框截圖：左框是素材壓進去，框外是背景（右框主持人），左框下面是字幕
        let dual_still = {
            let mut f = full_into_box(&footage(3));
            for (x, y, p) in f.enumerate_pixels_mut() {
                if !(BOX.0..BOX.2).contains(&x) || !(BOX.1..BAND.0).contains(&y) {
                    *p = image::Rgb([((x + y) % 60) as u8, 30, 120]);
                }
            }
            // 兩框之間的縫：x 944–947 暗、951–954 亮、973–976 暗（`layout_from_strip`）
            for y in 90..810 {
                for x in 938..986 {
                    let v = if (951..=954).contains(&x) {
                        200
                    } else if (944..=947).contains(&x) || (973..=976).contains(&x) {
                        20
                    } else {
                        120
                    };
                    f.put_pixel(x, y, image::Rgb([v, v, v]));
                }
            }
            f
        };
        let set = StillSet::build(vec![("a.jpg".into(), "/s/a.jpg".into(), dual_still)]);
        assert_eq!(set.stills[0].layout, Layout::Dual);
        let full = set
            .stills
            .iter()
            .find(|s| s.from_box)
            .expect("小框圖要有滿版版本");
        assert_eq!(
            set.stills.iter().filter(|s| s.from_full).count(),
            0,
            "小框圖不做小框版本"
        );
        assert_eq!(full.name, "a.jpg（滿版）");
        assert_eq!(
            (full.layout, full.template, full.path.as_str()),
            (Layout::Full, None, "/s/a.jpg")
        );
        // 實際的滿版畫面：整張是素材，下面字幕帶、標題條是本節目的
        let full_frame = |seed: u32| {
            let mut f = footage(seed);
            for (x, y, p) in f.enumerate_pixels_mut() {
                if (BAND.0..BAND.1).contains(&y) && (x / 13) % 3 == 0 {
                    *p = image::Rgb([250, 250, 250]);
                }
            }
            imageops::resize(&f, 320, 180, imageops::FilterType::Triangle)
        };
        let same = ncc(&full.small, &full_top_gray(&full_frame(3)));
        let other = ncc(&full.small, &full_top_gray(&full_frame(7)));
        assert!(same > 0.9, "同一支素材 {same}");
        assert!(other < 0.5, "別的素材 {other}");
    }

    #[test]
    fn stills_in_segment_folders_only_serve_that_segment() {
        assert_eq!(
            segment_of_path(r"\\server\yt上傳\替換畫面\第2段\a.jpg"),
            Some(2)
        );
        assert_eq!(segment_of_path("/s/第六段/a.jpg"), Some(6));
        assert_eq!(segment_of_path("/s/a.jpg"), None);
        let a = still_with_label(1);
        let set = StillSet::build(vec![
            ("第3段/b.jpg".into(), "/s/第3段/b.jpg".into(), a.clone()),
            ("第2段/a.jpg".into(), "/s/第2段/a.jpg".into(), a),
            ("c.jpg".into(), "/s/c.jpg".into(), still_with_label(2)),
        ]);
        let names: Vec<&str> = set.stills.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names[..3],
            ["第2段/a.jpg", "第3段/b.jpg", "c.jpg"],
            "依檔名排序，不看在哪個子資料夾"
        );
        assert_eq!(
            names[3..],
            [
                "第2段/a.jpg（小框）",
                "第3段/b.jpg（小框）",
                "c.jpg（小框）"
            ],
            "小框版本跟著原圖的段落"
        );
        assert_eq!(
            set.templates[0].stills,
            vec![0, 1],
            "同一個來源字還是同一個樣板"
        );
        let two = set.for_segment(2).unwrap();
        assert_eq!(
            two.templates[0].stills,
            vec![0],
            "第 2 段只看得到自己的和共用的"
        );
        assert_eq!(two.off, vec![false, true, false, false, true, false]);
        let five = set.for_segment(5).unwrap();
        assert!(five.templates[0].stills.is_empty());
        assert_eq!(five.off, vec![true, true, false, true, true, false]);
        // 搬到別段：順序、簽名都不變（不用重新掃描）
        let moved = StillSet::build(vec![
            (
                "第3段/b.jpg".into(),
                "/s/第3段/b.jpg".into(),
                still_with_label(1),
            ),
            (
                "第3段/a.jpg".into(),
                "/s/第3段/a.jpg".into(),
                still_with_label(1),
            ),
            ("c.jpg".into(), "/s/c.jpg".into(), still_with_label(2)),
        ]);
        assert_eq!(moved.signature(), set.signature());
    }

    #[test]
    fn alpha_cutout_and_prefix_segment_hints() {
        // 1920×1080 只有左框不透明的透明遮版 PNG → true
        let mut left_card = image::RgbaImage::from_pixel(W, H, image::Rgba([0, 0, 0, 0]));
        for y in BOX.1..BAND.0 {
            for x in BOX.0..BOX.2 {
                left_card.put_pixel(x, y, image::Rgba([20, 40, 90, 255]));
            }
        }
        assert!(has_alpha_cutout(&left_card));

        // 一般整張不透明的截圖 PNG → false
        let opaque = image::RgbaImage::from_pixel(320, 180, image::Rgba([80, 90, 100, 255]));
        assert!(!has_alpha_cutout(&opaque));

        // 全透明空圖 → false
        let blank = image::RgbaImage::from_pixel(320, 180, image::Rgba([0, 0, 0, 0]));
        assert!(!has_alpha_cutout(&blank));

        // 22 / 23 / 22-N / 23-N 檔名前綴解析與第十段資料夾
        assert_eq!(segment_of_dir("第十段"), Some(10));
        assert_eq!(
            segment_hint_of_name("23-2-跳傘01.jpg"),
            Some(PrefixSegmentHint::Exact {
                code: "23-2".into(),
                segment: 5
            })
        );
        assert_eq!(
            segment_hint_of_name("23-4_加段素材01.png"),
            Some(PrefixSegmentHint::Exact {
                code: "23-4".into(),
                segment: 7
            })
        );
        assert_eq!(
            segment_hint_of_name("22-1-開場01.jpg"),
            Some(PrefixSegmentHint::Exact {
                code: "22-1".into(),
                segment: 1
            })
        );
        assert_eq!(
            segment_hint_of_name("22-敬平-iphone01.jpg"),
            Some(PrefixSegmentHint::Half {
                code: "22".into(),
                first_segment: 1
            })
        );
        assert_eq!(
            segment_hint_of_name("23-世聰-華為電動車01.jpg"),
            Some(PrefixSegmentHint::Half {
                code: "23".into(),
                first_segment: 4
            })
        );
        assert_eq!(segment_hint_of_name("cuba02.jpg"), None);
        assert_eq!(segment_hint_of_name("20261230.png"), None);

        let set = StillSet::build(vec![
            (
                "23-2-跳傘01.jpg".into(),
                "/s/23-2-跳傘01.jpg".into(),
                RgbImage::from_pixel(W, H, image::Rgb([60, 80, 100])),
            ),
            (
                "第5段/23-2-跳傘02.jpg".into(),
                "/s/第5段/23-2-跳傘02.jpg".into(),
                RgbImage::from_pixel(W, H, image::Rgb([60, 80, 100])),
            ),
        ]);
        let rep = set.report();
        assert!(
            rep.contains("23-2-跳傘01.jpg") && rep.contains("★前綴 23-2→第5段"),
            "{rep}"
        );
        assert!(
            rep.contains("第5段/23-2-跳傘02.jpg") && rep.contains("只用在第 5 段"),
            "{rep}"
        );
    }
}

/// 開發用：`KWT_STILLS=資料夾 cargo test -p keyword-title-core probe_stills -- --ignored --nocapture`
/// 列出每張靜圖的版型、樣板、來源字亮點數與行數
#[cfg(test)]
mod probe {
    use super::*;

    #[test]
    #[ignore]
    fn probe_stills() {
        let dir = std::env::var("KWT_STILLS").expect("KWT_STILLS");
        let mut images = Vec::new();
        for e in std::fs::read_dir(&dir).unwrap().flatten() {
            let p = e.path();
            if p.extension()
                .is_some_and(|x| x.eq_ignore_ascii_case("jpg") || x.eq_ignore_ascii_case("png"))
            {
                let img = image::open(&p).unwrap().to_rgb8();
                images.push((
                    p.file_name().unwrap().to_string_lossy().into_owned(),
                    p.display().to_string(),
                    img,
                ));
            }
        }
        let set = StillSet::build(images);
        for (k, t) in set.templates.iter().enumerate() {
            println!(
                "template #{k} {:?} count={} lines={} generic={} stills={:?}",
                t.layout,
                t.mask.count,
                t.mask.text_lines(),
                t.generic,
                t.stills
                    .iter()
                    .map(|&s| set.stills[s].name.clone())
                    .collect::<Vec<_>>()
            );
        }
    }
}
