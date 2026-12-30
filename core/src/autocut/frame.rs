//! 單格判斷：標題條、版型、來源字遮罩、相似度。輸入是 ffmpeg 拼好的分析畫布（見 `scan_filter`）。

use super::stills::StillSet;
use super::{
    FrameInfo, Layout, BAND, BAR, BOX, CW, FULL_IN_BOX, LD, LF, ROI_DUAL, ROI_FULL, STRIP,
};
use image::{imageops, GrayImage, RgbImage};

// ───────────────────────── 來源字 ─────────────────────────

/// 二值化的來源字（比周圍背景亮一截的點）
#[derive(Clone, Debug)]
pub struct Mask {
    pub w: usize,
    pub h: usize,
    pub bits: Vec<bool>,
    pub bbox: (usize, usize),
    pub count: usize,
    stride: usize,
    rows: Vec<u64>,
}

#[inline]
fn shifted_word(other_row: &[u64], wi: usize, ox: i32) -> u64 {
    let s = (wi as i64) * 64 + (ox as i64);
    let q = s.div_euclid(64);
    let r = s.rem_euclid(64) as u32;
    let get = |idx: i64| -> u64 {
        if idx >= 0 && (idx as usize) < other_row.len() {
            other_row[idx as usize]
        } else {
            0
        }
    };
    if r == 0 {
        get(q)
    } else {
        (get(q) >> r) | (get(q + 1) << (64 - r))
    }
}

impl Mask {
    /// 從既有的位元陣列建構 `Mask`（保留呼叫端指定的 `bbox` 與 `count` 並預編列位元組）
    pub fn from_bits(
        w: usize,
        h: usize,
        bits: Vec<bool>,
        bbox: (usize, usize),
        count: usize,
    ) -> Mask {
        assert_eq!(bits.len(), w * h);
        let stride = w.div_ceil(64);
        let mut rows = vec![0u64; h * stride];
        for y in 0..h {
            let row_bits = &bits[y * w..(y + 1) * w];
            let row_words = &mut rows[y * stride..(y + 1) * stride];
            for (x, &b) in row_bits.iter().enumerate() {
                if b {
                    row_words[x >> 6] |= 1u64 << (x & 63);
                }
            }
        }
        Mask {
            w,
            h,
            bits,
            bbox,
            count,
            stride,
            rows,
        }
    }
    /// 亮點＝比 21×21 鄰近平均亮 30 以上、且本身 ≥ 120（白字、灰字都算，模糊背景不算）
    pub fn from_fn(w: usize, h: usize, f: impl Fn(usize, usize) -> f32) -> Mask {
        let lum: Vec<f32> = (0..w * h).map(|i| f(i % w, i / w)).collect();
        // 積分圖算鄰近平均
        let mut ii = vec![0f64; (w + 1) * (h + 1)];
        for y in 0..h {
            let mut row = 0f64;
            for x in 0..w {
                row += lum[y * w + x] as f64;
                ii[(y + 1) * (w + 1) + x + 1] = ii[y * (w + 1) + x + 1] + row;
            }
        }
        let r = 10usize;
        let mut bits = vec![false; w * h];
        for y in 0..h {
            for x in 0..w {
                let (x0, y0, x1, y1) = (
                    x.saturating_sub(r),
                    y.saturating_sub(r),
                    (x + r + 1).min(w),
                    (y + r + 1).min(h),
                );
                let s = ii[y1 * (w + 1) + x1] - ii[y0 * (w + 1) + x1] - ii[y1 * (w + 1) + x0]
                    + ii[y0 * (w + 1) + x0];
                let mean = s / ((x1 - x0) * (y1 - y0)) as f64;
                let l = lum[y * w + x];
                bits[y * w + x] = l >= 120.0 && l as f64 - mean >= 30.0;
            }
        }
        let row = (0..h).find(|&y| (0..w).filter(|&x| bits[y * w + x]).count() >= 2);
        let col = (0..w).find(|&x| (0..h).filter(|&y| bits[y * w + x]).count() >= 2);
        let count = bits.iter().filter(|b| **b).count();
        Mask::from_bits(w, h, bits, (col.unwrap_or(0), row.unwrap_or(0)), count)
    }

    /// 來源字有幾行。範圍最上面會切到「東森新聞」台標的字腳、亮的背景（天空、街景）也會被當成亮點，
    /// 所以要像一行字才算：有 ≥ 3 個亮點的列連成一塊（中間斷 3 列以內算同一塊），至少 6 列高、
    /// 平均每列 ≥ 8 點（雙框字小，≥ 4 點）；第二行以後要緊接在上一行下面（間隔 ≤ 15 列）。
    /// （10/28 第 3 段 lenskart 靜圖「翻攝 Youtube」以前被算成 3 行，單行來源字被當成證據，到處誤遮）
    pub fn text_lines(&self) -> usize {
        self.line_spans().len()
    }

    /// 每一行字的列範圍（起, 訖），規則見 `text_lines`
    pub fn line_spans(&self) -> Vec<(usize, usize)> {
        let counts: Vec<usize> = (0..self.h)
            .map(|y| (0..self.w).filter(|&x| self.bits[y * self.w + x]).count())
            .collect();
        let min_mean = if self.w < ROI_FULL.2 as usize {
            4.0
        } else {
            8.0
        };
        // 一塊一塊：(起, 訖)
        let mut blocks: Vec<(usize, usize)> = Vec::new();
        for y in (0..self.h).filter(|&y| counts[y] >= 3) {
            match blocks.last_mut() {
                Some(b) if y - b.1 <= 4 => b.1 = y,
                _ => blocks.push((y, y)),
            }
        }
        let mut lines: Vec<(usize, usize)> = Vec::new();
        for (a, b) in blocks {
            let h = b - a + 1;
            let mean = counts[a..=b].iter().sum::<usize>() as f32 / h as f32;
            if h < 6 || mean < min_mean || lines.last().is_some_and(|l| a - l.1 > 15) {
                continue;
            }
            lines.push((a, b));
        }
        lines
    }

    /// 以外框左上角對齊（±2 px），回傳最大 IoU
    pub fn iou(&self, other: &Mask) -> f32 {
        self.iou_parts(other, self.h).0
    }

    /// 兩行以上的來源字：(整個的 IoU, 第二行以下逐字比最差的那個字的 IoU)，都在整個 IoU 最大的對齊位置算。
    /// `self` 是樣板，`split` 用樣板的座標（第二行開頭）。
    /// - 只看整個：「翻攝 抖音／藍澤鵬程」跟「翻攝 抖音／北京無人機新規」第一行一樣就 0.62（10/29 第 5 段 6:22 誤遮）
    /// - 第二行整行一起比：「中國觀音無人機」跟「中國仙鶴無人機」7 個字有 5 個一樣，還有 0.69；
    ///   同一支影片背景雜的時候也只有 0.70～0.76，分不開。切成一個字寬一塊逐塊比，不一樣的字那塊會掉很多
    pub fn iou_parts(&self, other: &Mask, split: usize) -> (f32, f32) {
        if self.count == 0 || other.count == 0 {
            return (0.0, 0.0);
        }
        let (lo, hi) = (
            self.count.min(other.count) as f32,
            self.count.max(other.count) as f32,
        );
        if lo / hi < 0.3 {
            return (lo / hi, 0.0); // IoU 不可能超過這個比例，省得逐點比
        }
        let base_x = other.bbox.0 as i32 - self.bbox.0 as i32;
        let base_y = other.bbox.1 as i32 - self.bbox.1 as i32;
        let (mut full, mut at) = (0f32, (base_x, base_y));
        for dy in -2..=2 {
            for dx in -2..=2 {
                let (ox, oy) = (base_x + dx, base_y + dy);
                let mut inter = 0usize;
                let y_lo = (-oy).max(0) as usize;
                let y_hi = (self.h as i32).min(other.h as i32 - oy).max(0) as usize;
                for y in y_lo..y_hi {
                    let sy = &self.rows[y * self.stride..(y + 1) * self.stride];
                    let oy_row = (y as i32 + oy) as usize;
                    let oy_slice = &other.rows[oy_row * other.stride..(oy_row + 1) * other.stride];
                    for (wi, &sw) in sy.iter().enumerate() {
                        if sw != 0 {
                            inter += (sw & shifted_word(oy_slice, wi, ox)).count_ones() as usize;
                        }
                    }
                }
                let v = inter as f32 / (self.count + other.count - inter) as f32;
                if v > full {
                    (full, at) = (v, (ox, oy));
                }
            }
        }
        // 第二行以下：樣板有字的範圍切成一個字寬（≈ 行高）一塊
        let (ox, oy) = at;
        let split = split.min(self.h);
        let mut y0 = None;
        let mut y1 = 0usize;
        let mut col_or = vec![0u64; self.stride];
        for y in split..self.h {
            let sy = &self.rows[y * self.stride..(y + 1) * self.stride];
            let mut row_any = false;
            for (wi, &w) in sy.iter().enumerate() {
                if w != 0 {
                    col_or[wi] |= w;
                    row_any = true;
                }
            }
            if row_any {
                if y0.is_none() {
                    y0 = Some(y);
                }
                y1 = y;
            }
        }
        let Some(y0) = y0 else {
            return (full, 0.0);
        };
        let x0 = col_or
            .iter()
            .enumerate()
            .find_map(|(wi, &w)| (w != 0).then(|| wi * 64 + w.trailing_zeros() as usize));
        let x1 = col_or
            .iter()
            .enumerate()
            .rev()
            .find_map(|(wi, &w)| (w != 0).then(|| wi * 64 + 63 - w.leading_zeros() as usize));
        let (Some(x0), Some(x1)) = (x0, x1) else {
            return (full, 0.0);
        };
        let (y0_i, y1_i, x0_i, x1_i) = (y0 as i32, y1 as i32, x0 as i32, x1 as i32);
        let char_w = ((y1_i - y0_i + 1) as f32 * 0.9).max(8.0) as i32;
        let n = (((x1_i - x0_i + 1) as f32 / char_w as f32).round() as i32).max(1);
        let mut worst = 1f32;
        let mut col_masks = vec![0u64; self.stride];
        for k in 0..n {
            let a = (x0_i + (x1_i - x0_i + 1) * k / n) as usize;
            let b = (x0_i + (x1_i - x0_i + 1) * (k + 1) / n) as usize;
            if b <= a {
                continue;
            }
            for (wi, cm) in col_masks.iter_mut().enumerate() {
                let lo = wi * 64;
                let hi = lo + 64;
                let c0 = lo.max(a);
                let c1 = hi.min(b);
                if c0 < c1 {
                    let start_bit = (c0 - lo) as u32;
                    let end_bit = (c1 - lo) as u32;
                    let m_lo = !0u64 << start_bit;
                    let m_hi = if end_bit == 64 {
                        !0u64
                    } else {
                        (1u64 << end_bit) - 1
                    };
                    *cm = m_lo & m_hi;
                } else {
                    *cm = 0;
                }
            }
            let (mut s, mut o, mut inter) = (0usize, 0usize, 0usize);
            for y in y0..=y1 {
                let sy = &self.rows[y * self.stride..(y + 1) * self.stride];
                let oy_i = y as i32 + oy;
                let oy_slice = if oy_i >= 0 && (oy_i as usize) < other.h {
                    let oy_u = oy_i as usize;
                    Some(&other.rows[oy_u * other.stride..(oy_u + 1) * other.stride])
                } else {
                    None
                };
                for (wi, &cm) in col_masks.iter().enumerate() {
                    if cm == 0 {
                        continue;
                    }
                    let sw = sy[wi] & cm;
                    let ow = oy_slice.map_or(0, |row| shifted_word(row, wi, ox) & cm);
                    s += sw.count_ones() as usize;
                    o += ow.count_ones() as usize;
                    inter += (sw & ow).count_ones() as usize;
                }
            }
            if s < 15 {
                continue; // 筆畫太少（字縫、標點）
            }
            worst = worst.min(inter as f32 / (s + o - inter) as f32);
        }
        (full, worst)
    }
}

pub fn luma(p: &[u8]) -> f32 {
    0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32
}

/// 比相似度的區域（320×180 座標）：滿版取字幕以上，雙框取左框
pub fn sim_region(layout: Layout) -> (u32, u32, u32, u32) {
    match layout {
        Layout::Full | Layout::Overlay => (0, 0, 320, BAND.0 / 6),
        Layout::Dual => (
            BOX.0 / 6,
            BOX.1 / 6,
            (BOX.2 - BOX.0) / 6,
            (BOX.3 - BOX.1) / 6,
        ),
    }
}

pub fn small_gray(img320: &RgbImage, layout: Layout) -> GrayImage {
    gray_of(img320, sim_region(layout))
}

/// 雙框左框只取字幕以上（BOX.1..BAND.0）：滿版靜圖的小框版本只比這塊（下面是背景和字幕，靜圖裡沒有）
pub fn box_region() -> (u32, u32, u32, u32) {
    (
        BOX.0 / 6,
        BOX.1 / 6,
        (BOX.2 - BOX.0) / 6,
        (BAND.0 - BOX.1) / 6,
    )
}

pub fn box_gray(img320: &RgbImage) -> GrayImage {
    gray_of(img320, box_region())
}

/// 滿版畫面裡、雙框左框看得到的那塊（FULL_IN_BOX）字幕以上（..BAND.0）：小框靜圖的滿版版本只比這塊
/// （下面是本節目的字幕和標題條，外圈小框裡看不到）
pub fn full_top_region() -> (u32, u32, u32, u32) {
    (
        FULL_IN_BOX.0 / 6,
        FULL_IN_BOX.1 / 6,
        FULL_IN_BOX.2 / 6,
        (BAND.0 - FULL_IN_BOX.1) / 6,
    )
}

pub fn full_top_gray(img320: &RgbImage) -> GrayImage {
    gray_of(img320, full_top_region())
}

fn gray_of(img320: &RgbImage, (x, y, w, h): (u32, u32, u32, u32)) -> GrayImage {
    let crop = imageops::crop_imm(img320, x, y, w, h).to_image();
    imageops::resize(
        &imageops::grayscale(&crop),
        80,
        45,
        imageops::FilterType::Triangle,
    )
}

/// 純黑直式黑邊判定：整欄平均亮度低於此值且最亮像素也低於 PILLARBOX_COL_MAX，視為黑邊
const PILLARBOX_COL_MEAN: f32 = 10.0;
const PILLARBOX_COL_MAX: u8 = 28;
/// 左右兩側至少各有這麼多欄（80 寬中 ≥ 10 欄＝單側 ≥ 12.5%）才是明顯直式黑邊
const PILLARBOX_MIN_SIDE_COLS: u32 = 10;
/// 扣掉黑邊後中間內容至少要保留這麼寬，避免全黑圖誤判
const PILLARBOX_MIN_CONTENT_W: u32 = 16;

/// 偵測 80×45 小灰階兩側是否有明顯純黑直式黑邊，有則回傳中間內容欄範圍 `(x0, x1)`
pub fn detect_pillarbox_x(small: &GrayImage) -> Option<(u32, u32)> {
    let (w, h) = small.dimensions();
    if w == 0 || h == 0 {
        return None;
    }
    let is_black_col = |x: u32| {
        let mut sum = 0f32;
        let mut max_v = 0u8;
        for y in 0..h {
            let v = small.get_pixel(x, y)[0];
            sum += v as f32;
            max_v = max_v.max(v);
        }
        sum / h as f32 <= PILLARBOX_COL_MEAN && max_v <= PILLARBOX_COL_MAX
    };
    let mut left = 0u32;
    while left < w && is_black_col(left) {
        left += 1;
    }
    let mut right = w;
    while right > left && is_black_col(right - 1) {
        right -= 1;
    }
    if left >= PILLARBOX_MIN_SIDE_COLS
        && w - right >= PILLARBOX_MIN_SIDE_COLS
        && right.saturating_sub(left) >= PILLARBOX_MIN_CONTENT_W
    {
        Some((left, right))
    } else {
        None
    }
}

/// 只針對指定欄範圍 `x0..x1` 計算 NCC（避開直式黑邊把兩個毫無關聯的畫面拉到高分）
pub fn ncc_rect(a: &GrayImage, b: &GrayImage, x0: u32, x1: u32) -> f32 {
    let (aw, ah) = a.dimensions();
    let (bw, bh) = b.dimensions();
    let w = aw.min(bw);
    let h = ah.min(bh);
    let sx = x0.min(w);
    let ex = x1.min(w);
    if ex <= sx || h == 0 {
        return 0.0;
    }
    let n = ((ex - sx) * h) as f32;
    let (mut sa_sum, mut sb_sum) = (0f32, 0f32);
    for y in 0..h {
        for x in sx..ex {
            sa_sum += a.get_pixel(x, y)[0] as f32;
            sb_sum += b.get_pixel(x, y)[0] as f32;
        }
    }
    let ma = sa_sum / n;
    let mb = sb_sum / n;
    let (mut s, mut sa, mut sb) = (0f32, 0f32, 0f32);
    for y in 0..h {
        for x in sx..ex {
            let dx = a.get_pixel(x, y)[0] as f32 - ma;
            let dy = b.get_pixel(x, y)[0] as f32 - mb;
            s += dx * dy;
            sa += dx * dx;
            sb += dy * dy;
        }
    }
    if sa < 1.0 || sb < 1.0 {
        0.0
    } else {
        s / (sa.sqrt() * sb.sqrt())
    }
}

/// 靜圖與畫格相似度：若有偵測到直式黑邊，取「整張 NCC」與「去除黑邊後 NCC」的較小值
pub fn still_sim(
    still_small: &GrayImage,
    frame_small: &GrayImage,
    content_x: Option<(u32, u32)>,
) -> f32 {
    let full = ncc(still_small, frame_small);
    match content_x {
        Some((x0, x1)) => full.min(ncc_rect(still_small, frame_small, x0, x1)),
        None => full,
    }
}

pub fn ncc(a: &GrayImage, b: &GrayImage) -> f32 {
    let n = a.len() as f32;
    let ma = a.iter().map(|&v| v as f32).sum::<f32>() / n;
    let mb = b.iter().map(|&v| v as f32).sum::<f32>() / n;
    let (mut s, mut sa, mut sb) = (0f32, 0f32, 0f32);
    for (&x, &y) in a.iter().zip(b.iter()) {
        let (dx, dy) = (x as f32 - ma, y as f32 - mb);
        s += dx * dy;
        sa += dx * dx;
        sb += dy * dy;
    }
    if sa < 1.0 || sb < 1.0 {
        0.0
    } else {
        s / (sa.sqrt() * sb.sqrt())
    }
}

pub type Strip = [[f32; 48]; 72];

/// 雙框兩框之間的縫每列都是「暗（944–947）、亮（951–954）、暗（973–976）」——這條縫是固定的框線，跟框裡播什麼無關。
/// （舊版還要求右框左緣 980–983 夠亮，右框剛好是暗的鏡頭就會誤判成滿版，已拿掉）
pub fn layout_from_strip(s: &Strip) -> Layout {
    let min =
        |row: &[f32; 48], a: usize, b: usize| row[a..=b].iter().cloned().fold(f32::MAX, f32::min);
    let mean =
        |row: &[f32; 48], a: usize, b: usize| row[a..=b].iter().sum::<f32>() / (b - a + 1) as f32;
    let ok = s
        .iter()
        .filter(|r| {
            let (d1, b1, d2) = (min(r, 6, 9), mean(r, 13, 16), min(r, 35, 38));
            d1 < 65.0 && b1 > 85.0 && b1 - d1 > 40.0 && d2 < 65.0 && b1 - d2 > 40.0
        })
        .count();
    if ok as f32 / 72.0 > 0.6 {
        Layout::Dual
    } else {
        Layout::Full
    }
}

/// 標題條上下兩條深藍邊線都在＝節目畫面
pub fn bar_present(canvas: &[u8]) -> bool {
    let row_ok = |r: usize| {
        let (mut rs, mut gs, mut bs) = (0f32, 0f32, 0f32);
        for x in 0..BAR.2 {
            let i = ((BAR.1 + r) * CW + BAR.0 + x) * 3;
            rs += canvas[i] as f32;
            gs += canvas[i + 1] as f32;
            bs += canvas[i + 2] as f32;
        }
        let k = BAR.2 as f32;
        rs / k < 45.0 && bs / k > 90.0 && bs / k > gs / k + 35.0
    };
    (4..=16).any(row_ok) && (92..=106).any(row_ok)
}

/// 判斷一格。回傳判斷結果和整張畫面的 80×45 灰階（算鏡頭切換用，`cut_diff` 由呼叫端跟前一格比）
pub fn judge(buf: &[u8], set: &StillSet) -> (FrameInfo, GrayImage) {
    let mut s320 = RgbImage::new(320, 180);
    for y in 0..180 {
        for x in 0..320 {
            let i = (y * CW + x) * 3;
            s320.put_pixel(
                x as u32,
                y as u32,
                image::Rgb([buf[i], buf[i + 1], buf[i + 2]]),
            );
        }
    }
    let px = |cx: usize, cy: usize| luma(&buf[(cy * CW + cx) * 3..(cy * CW + cx) * 3 + 3]);
    let mut strip: Strip = [[0f32; 48]; 72];
    for (r, row) in strip.iter_mut().enumerate() {
        for (c, v) in row.iter_mut().enumerate() {
            *v = px(STRIP.0 + c, STRIP.1 + r);
        }
    }
    let layout = layout_from_strip(&strip);
    let label_mask = match layout {
        Layout::Full | Layout::Overlay => {
            Mask::from_fn(ROI_FULL.2 as usize, ROI_FULL.3 as usize, |x, y| {
                px(LF.0 + x, LF.1 + y)
            })
        }
        Layout::Dual => Mask::from_fn(ROI_DUAL.2 as usize, ROI_DUAL.3 as usize, |x, y| {
            px(LD.0 + x, LD.1 + y)
        }),
    };
    let (mut tmpl, mut iou) = (-1i16, 0f32);
    for (k, t) in set.templates.iter().enumerate() {
        if t.layout == layout {
            let v = t.score(&label_mask);
            if v > iou {
                iou = v;
                tmpl = k as i16;
            }
        }
    }
    let g = small_gray(&s320, layout);
    // 自動做出來的版本只比一部分：滿版圖的小框版本比左框字幕以上、小框圖的滿版版本比滿版字幕以上
    let g_part = match layout {
        Layout::Dual if set.stills.iter().any(|s| s.from_full) => Some(box_gray(&s320)),
        Layout::Full if set.stills.iter().any(|s| s.from_box) => Some(full_top_gray(&s320)),
        _ => None,
    };
    let sims = set
        .stills
        .iter()
        .map(|s| match (s.layout == layout, &g_part) {
            (false, _) => 0.0,
            (true, Some(p)) if s.derived() => still_sim(&s.small, p, s.content_x),
            _ => still_sim(&s.small, &g, s.content_x),
        })
        .collect();
    let whole = imageops::resize(
        &imageops::grayscale(&s320),
        80,
        45,
        imageops::FilterType::Triangle,
    );
    let lum = whole.iter().map(|&v| v as f32).sum::<f32>() / whole.len() as f32;
    let label_lines = label_mask.text_lines().min(u8::MAX as usize) as u8;
    (
        FrameInfo {
            program: bar_present(buf),
            layout,
            luma: lum,
            cut_diff: 0.0,
            tmpl,
            iou,
            label_lines,
            sims,
        },
        whole,
    )
}

/// 兩格整張畫面 80×45 灰階的平均差（鏡頭切換）
pub fn frame_diff(prev: &GrayImage, cur: &GrayImage) -> f32 {
    prev.iter()
        .zip(cur.iter())
        .map(|(a, b)| (*a as f32 - *b as f32).abs())
        .sum::<f32>()
        / cur.len() as f32
}

/// Logo 轉場樣板 → 80×45 灰階（跟 `refine_start` 解出來的小圖比）
pub fn logo_template(img: &image::DynamicImage) -> GrayImage {
    imageops::resize(
        &imageops::grayscale(img),
        super::LOGO_W,
        super::LOGO_H,
        imageops::FilterType::Triangle,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn canvas() -> Vec<u8> {
        vec![0u8; super::super::CANVAS_BYTES]
    }

    fn paint_row(c: &mut [u8], r: usize, rgb: [u8; 3]) {
        for x in 0..BAR.2 {
            let i = ((BAR.1 + r) * CW + BAR.0 + x) * 3;
            c[i..i + 3].copy_from_slice(&rgb);
        }
    }

    #[test]
    fn text_lines_ignore_logo_tip_and_background_streak() {
        // 字：一行在 y 15..40；第二行（兩行來源字）在 y 50..75
        let label = |x: usize, y: usize| {
            (20..160).contains(&x) && (15..40).contains(&y) && (x / 3 + y).is_multiple_of(4)
        };
        let second = |x: usize, y: usize| {
            (10..170).contains(&x) && (50..75).contains(&y) && (x / 3 + y).is_multiple_of(4)
        };
        // 最上面一列台標字腳 4 點、最下面兩列背景亮邊
        let noise = |x: usize, y: usize| {
            (y == 0 && (60..64).contains(&x)) || (y >= 88 && (30..56).contains(&x))
        };
        let m = |f: &dyn Fn(usize, usize) -> bool| {
            Mask::from_fn(180, 90, |x, y| if f(x, y) { 230.0 } else { 40.0 })
        };
        assert_eq!(m(&|x, y| label(x, y)).text_lines(), 1);
        assert_eq!(
            m(&|x, y| label(x, y) || noise(x, y)).text_lines(),
            1,
            "雜訊不算一行"
        );
        assert_eq!(m(&|x, y| label(x, y) || second(x, y)).text_lines(), 2);
        assert_eq!(
            m(&|x, y| label(x, y) || second(x, y) || noise(x, y)).text_lines(),
            2
        );
        assert_eq!(m(&|_, _| false).text_lines(), 0);
    }

    #[test]
    fn bar_needs_both_navy_lines() {
        let mut c = canvas();
        assert!(!bar_present(&c));
        paint_row(&mut c, 10, [10, 40, 140]);
        assert!(!bar_present(&c), "只有上線不算");
        paint_row(&mut c, 100, [10, 40, 140]);
        assert!(bar_present(&c));
    }

    #[test]
    fn strip_dark_bright_dark_is_dual() {
        let mut s: Strip = [[120f32; 48]; 72];
        assert_eq!(layout_from_strip(&s), Layout::Full);
        for row in s.iter_mut() {
            row[6..=9].fill(20.0);
            row[13..=16].fill(150.0);
            row[35..=38].fill(20.0);
            // 右框剛好是暗的也照樣算雙框（舊版規則的誤判）
            row[42..=45].fill(10.0);
        }
        assert_eq!(layout_from_strip(&s), Layout::Dual);
        // 超過四成的列不符合 → 滿版
        for row in s.iter_mut().take(30) {
            row[13..=16].fill(40.0);
        }
        assert_eq!(layout_from_strip(&s), Layout::Full);
    }

    #[test]
    fn mask_iou_identical_and_shifted() {
        let glyph = |ox: usize| {
            move |x: usize, y: usize| {
                if (20 + ox..40 + ox).contains(&x) && (30..34).contains(&y)
                    || (25 + ox..28 + ox).contains(&x) && (20..50).contains(&y)
                {
                    230.0
                } else {
                    40.0
                }
            }
        };
        let a = Mask::from_fn(100, 70, glyph(0));
        let b = Mask::from_fn(100, 70, glyph(7));
        assert!(a.count > 50);
        assert!((a.iou(&a) - 1.0).abs() < 1e-6);
        assert!((a.iou(&b) - 1.0).abs() < 1e-6, "外框對齊後位移不影響");
        let empty = Mask::from_fn(100, 70, |_, _| 40.0);
        assert_eq!(a.iou(&empty), 0.0);
    }

    #[test]
    fn text_lines_ignore_bright_background() {
        // 滿版來源字區 180×90：每列亮點數照 10/28 實測的樣子做
        let mask = |rows: &[(usize, usize, usize)]| {
            let mut bits = vec![false; 180 * 90];
            for &(a, b, n) in rows {
                for y in a..=b {
                    bits[y * 180..y * 180 + n].fill(true);
                }
            }
            let count = bits.iter().filter(|b| **b).count();
            Mask::from_bits(180, 90, bits, (0, 0), count)
        };
        // 「翻攝 Youtube」＋下面零星亮點、離很遠的一塊亮背景、最底下兩列
        assert_eq!(
            mask(&[
                (15, 39, 50),
                (50, 50, 4),
                (59, 60, 10),
                (73, 82, 25),
                (88, 89, 40)
            ])
            .text_lines(),
            1
        );
        // 兩行（「翻攝 X」＋「藍澤鵬程」）
        assert_eq!(mask(&[(15, 40, 50), (50, 74, 60)]).text_lines(), 2);
        // 雙框（110 寬）第一行很淡也算
        let mut dual_bits = vec![false; 110 * 75];
        for y in 17..=31 {
            dual_bits[y * 110..y * 110 + if y % 2 == 0 { 3 } else { 6 }].fill(true);
        }
        for y in 41..=55 {
            dual_bits[y * 110..y * 110 + 20].fill(true);
        }
        let dual = Mask::from_bits(110, 75, dual_bits, (0, 0), 0);
        assert_eq!(dual.text_lines(), 2);
    }

    #[test]
    fn two_line_labels_compare_the_second_line_char_by_char() {
        // 「翻攝 抖音／中國仙鶴無人機」對「翻攝 抖音／中國觀音無人機」：第一行一樣、第二行 7 個字差 2 個
        let glyph = |x: usize, y: usize, k: usize, alt: bool| {
            // 每個字 22×22 格子裡畫一個跟 k 有關的筆畫圖案；alt＝換成別的字
            let (cx, cy) = (x % 24, y % 30);
            let s = if alt { k * 7 + 3 } else { k * 3 };
            cx < 22 && cy < 22 && ((cx + cy * s) % 5 == 0 || (cx * (s + 1) + cy) % 7 == 0)
        };
        let label = |alt: &[usize]| {
            Mask::from_fn(180, 90, |x, y| {
                let line1 = (14..36).contains(&y)
                    && (20..20 + 24 * 5).contains(&x)
                    && glyph(x - 20, y - 14, (x - 20) / 24, false);
                let line2 = (50..72).contains(&y) && (4..4 + 24 * 7).contains(&x) && {
                    let k = (x - 4) / 24;
                    glyph(x - 4, y - 50, k + 10, alt.contains(&k))
                };
                if line1 || line2 {
                    230.0
                } else {
                    40.0
                }
            })
        };
        let tmpl = label(&[]);
        let spans = tmpl.line_spans();
        assert_eq!(spans.len(), 2, "{spans:?}");
        let split = spans[1].0 - 2;
        let (full, worst) = tmpl.iou_parts(&label(&[]), split);
        assert!(full > 0.95 && worst > 0.95, "同一個來源字：{full} {worst}");
        let (full, worst) = tmpl.iou_parts(&label(&[2, 3]), split);
        assert!(full > 0.6, "整個比還是很像：{full}");
        assert!(worst < 0.5, "逐字比，不一樣的字那塊掉很多：{worst}");
    }

    #[test]
    fn ncc_basics() {
        let a = GrayImage::from_fn(80, 45, |x, y| image::Luma([(x * 3 + y) as u8]));
        let inv = GrayImage::from_fn(80, 45, |x, y| image::Luma([255 - (x * 3 + y) as u8]));
        let flat = GrayImage::from_pixel(80, 45, image::Luma([100]));
        assert!((ncc(&a, &a) - 1.0).abs() < 1e-4);
        assert!((ncc(&a, &inv) + 1.0).abs() < 1e-4);
        assert_eq!(ncc(&a, &flat), 0.0);
    }

    fn iou_parts_scalar(a: &Mask, b: &Mask, split: usize) -> (f32, f32) {
        if a.count == 0 || b.count == 0 {
            return (0.0, 0.0);
        }
        let (lo, hi) = (a.count.min(b.count) as f32, a.count.max(b.count) as f32);
        if lo / hi < 0.3 {
            return (lo / hi, 0.0);
        }
        let on_self = |x: i32, y: i32| a.bits[y as usize * a.w + x as usize];
        let on_other = |x: i32, y: i32| {
            x >= 0
                && y >= 0
                && (x as usize) < b.w
                && (y as usize) < b.h
                && b.bits[y as usize * b.w + x as usize]
        };
        let base_x = b.bbox.0 as i32 - a.bbox.0 as i32;
        let base_y = b.bbox.1 as i32 - a.bbox.1 as i32;
        let (mut full, mut at) = (0f32, (base_x, base_y));
        for dy in -2..=2 {
            for dx in -2..=2 {
                let (ox, oy) = (base_x + dx, base_y + dy);
                let mut inter = 0usize;
                for y in 0..a.h as i32 {
                    for x in 0..a.w as i32 {
                        if on_self(x, y) && on_other(x + ox, y + oy) {
                            inter += 1;
                        }
                    }
                }
                let v = inter as f32 / (a.count + b.count - inter) as f32;
                if v > full {
                    (full, at) = (v, (ox, oy));
                }
            }
        }
        let (ox, oy) = at;
        let split = split.min(a.h) as i32;
        let rows: Vec<i32> = (split..a.h as i32)
            .filter(|&y| (0..a.w as i32).any(|x| on_self(x, y)))
            .collect();
        let cols: Vec<i32> = (0..a.w as i32)
            .filter(|&x| (split..a.h as i32).any(|y| on_self(x, y)))
            .collect();
        let (Some(&y0), Some(&y1), Some(&x0), Some(&x1)) =
            (rows.first(), rows.last(), cols.first(), cols.last())
        else {
            return (full, 0.0);
        };
        let char_w = ((y1 - y0 + 1) as f32 * 0.9).max(8.0) as i32;
        let n = (((x1 - x0 + 1) as f32 / char_w as f32).round() as i32).max(1);
        let mut worst = 1f32;
        for k in 0..n {
            let (ax, bx) = (x0 + (x1 - x0 + 1) * k / n, x0 + (x1 - x0 + 1) * (k + 1) / n);
            let (mut s, mut o, mut inter) = (0usize, 0usize, 0usize);
            for y in y0..=y1 {
                for x in ax..bx {
                    let (p, q) = (on_self(x, y), on_other(x + ox, y + oy));
                    s += p as usize;
                    o += q as usize;
                    inter += (p && q) as usize;
                }
            }
            if s < 15 {
                continue;
            }
            worst = worst.min(inter as f32 / (s + o - inter) as f32);
        }
        (full, worst)
    }

    fn rand_mask(w: usize, h: usize, pct: u64, bbox: (usize, usize), seed: &mut u64) -> Mask {
        let mut bits = vec![false; w * h];
        for b in &mut bits {
            *seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            *b = ((*seed >> 32) % 100) < pct;
        }
        let count = bits.iter().filter(|b| **b).count();
        Mask::from_bits(w, h, bits, bbox, count)
    }

    fn make_label_mask(w: usize, h: usize, shift_x: usize, shift_y: usize) -> Mask {
        let mut bits = vec![false; w * h];
        for y in 0..h {
            for x in 0..w {
                let lx = x.wrapping_sub(shift_x);
                let ly = y.wrapping_sub(shift_y);
                let l1 = (10..32).contains(&ly)
                    && (10..w.saturating_sub(10)).contains(&lx)
                    && (lx + ly).is_multiple_of(3);
                let l2 = (44..68).contains(&ly)
                    && (8..w.saturating_sub(8)).contains(&lx)
                    && (lx * 2 + ly).is_multiple_of(3);
                bits[y * w + x] = l1 || l2;
            }
        }
        let count = bits.iter().filter(|b| **b).count();
        Mask::from_bits(w, h, bits, (shift_x + 10, shift_y + 10), count)
    }

    #[test]
    fn iou_parts_bitset_matches_scalar_exactly() {
        let assert_exact = |a: &Mask, b: &Mask, split: usize, tag: &str| {
            let (fb, wb) = a.iou_parts(b, split);
            let (fs, ws) = iou_parts_scalar(a, b, split);
            assert_eq!(fb.to_bits(), fs.to_bits(), "{tag} full: {fb} != {fs}");
            assert_eq!(wb.to_bits(), ws.to_bits(), "{tag} worst: {wb} != {ws}");
        };

        // 180x90 與 110x75 相同及微調位移（±2）
        let m180 = make_label_mask(180, 90, 2, 2);
        for dy in 0..=4 {
            for dx in 0..=4 {
                let other = make_label_mask(180, 90, dx, dy);
                assert_exact(&m180, &other, 42, &format!("180x90 dx={dx} dy={dy}"));
            }
        }
        let m110 = make_label_mask(110, 75, 2, 2);
        assert_exact(&m110, &make_label_mask(110, 75, 4, 3), 40, "110x75");

        // 大位移 |ox| > 64 與 |oy| 大於多列
        let big_a = make_label_mask(180, 90, 0, 0);
        let big_b = make_label_mask(180, 90, 70, 15);
        assert_exact(&big_a, &big_b, 42, "large_pos_shift");
        assert_exact(&big_b, &big_a, 42, "large_neg_shift");

        // 跨 word 邊界（ox = -65, +65, -128, +129）
        let mut s = 42u64;
        for ox in [-129i32, -128, -65, -64, -63, 63, 64, 65, 128, 129] {
            let a = rand_mask(180, 90, 50, (100, 10), &mut s);
            let bx = (100i32 + ox).max(0) as usize;
            let b = rand_mask(180, 90, 50, (bx, 12), &mut s);
            assert_exact(&a, &b, 45, &format!("word_boundary ox={ox}"));
        }

        // 尺寸不同
        assert_exact(&m180, &m110, 42, "180_vs_110");
        assert_exact(&m110, &m180, 40, "110_vs_180");

        // 空遮罩、split >= h、第二行無亮點、s < 15 稀疏塊
        let empty = Mask::from_bits(180, 90, vec![false; 180 * 90], (0, 0), 0);
        assert_exact(&m180, &empty, 42, "other_empty");
        assert_exact(&empty, &m180, 42, "self_empty");
        assert_exact(&m180, &m180, 90, "split_at_h");
        assert_exact(&m180, &m180, 120, "split_past_h");
        let sparse = rand_mask(180, 90, 2, (5, 5), &mut s);
        assert_exact(&sparse, &m180, 42, "sparse_s_lt_15");

        // 隨機稀疏與稠密遮罩（多種寬度與分割列）
        for case in 0..30 {
            let (w1, h1) = [(64, 50), (65, 60), (110, 75), (128, 80), (180, 90)][case % 5];
            let (w2, h2) = [(64, 50), (110, 75), (180, 90)][case % 3];
            let pct1 = if case % 2 == 0 { 45 } else { 15 };
            let pct2 = if case % 3 == 0 { 55 } else { 20 };
            let a = rand_mask(w1, h1, pct1, (case % 20, case % 10), &mut s);
            let b = rand_mask(w2, h2, pct2, ((case * 7) % 30, (case * 3) % 12), &mut s);
            assert_exact(&a, &b, h1 / 2, &format!("random_{case}"));
        }
    }

    #[test]
    fn iou_parts_benchmark_vs_scalar() {
        let a = make_label_mask(180, 90, 2, 2);
        let b = make_label_mask(180, 90, 3, 1);
        let iters = 200;

        let t0 = std::time::Instant::now();
        for _ in 0..iters {
            std::hint::black_box(iou_parts_scalar(&a, &b, 42));
        }
        let scalar_dt = t0.elapsed();

        let t1 = std::time::Instant::now();
        for _ in 0..iters {
            std::hint::black_box(a.iou_parts(&b, 42));
        }
        let bitset_dt = t1.elapsed();

        let speedup = scalar_dt.as_secs_f64() / bitset_dt.as_secs_f64().max(1e-9);
        println!(
            "frame::iou_parts benchmark ({iters}x 180x90): scalar={:.2}ms bitset={:.2}ms speedup={speedup:.2}x",
            scalar_dt.as_secs_f64() * 1000.0,
            bitset_dt.as_secs_f64() * 1000.0
        );
    }

    fn make_pillarbox(width: u32, height: u32, fill: impl Fn(u32, u32) -> u8) -> GrayImage {
        let mut img = GrayImage::new(width, height);
        for y in 0..height {
            for x in 0..width {
                let v = if !(24..56).contains(&x) {
                    2
                } else {
                    fill(x, y)
                };
                img.put_pixel(x, y, image::Luma([v]));
            }
        }
        img
    }

    #[test]
    fn pillarbox_detects_black_sides_and_ignores_full_bleed() {
        let pb = make_pillarbox(80, 45, |x, y| ((x * 5 + y * 3) % 180 + 50) as u8);
        assert_eq!(detect_pillarbox_x(&pb), Some((24, 56)));

        let full = GrayImage::from_fn(80, 45, |x, y| {
            image::Luma([((x * 3 + y * 5) % 180 + 40) as u8])
        });
        assert_eq!(detect_pillarbox_x(&full), None);

        let all_black = GrayImage::from_pixel(80, 45, image::Luma([0]));
        assert_eq!(detect_pillarbox_x(&all_black), None);
    }

    #[test]
    fn pillarbox_still_sim_rejects_unrelated_center_and_keeps_true_match() {
        // 模擬「俄國咖啡革命 03」vs「川普聲明文件」：兩邊同樣有純黑直式黑邊，但中間內容完全不同
        let a = make_pillarbox(80, 45, |x, y| if (x + y) % 2 == 0 { 220 } else { 150 });
        let b = make_pillarbox(80, 45, |x, y| if (x + y) % 2 == 0 { 145 } else { 215 });
        let raw_ncc = ncc(&a, &b);
        assert!(
            raw_ncc > 0.78,
            "重現原始 bug：兩邊黑邊讓整體 NCC 偏高 ({raw_ncc:.3})"
        );
        let cx = detect_pillarbox_x(&a);
        assert_eq!(cx, Some((24, 56)));
        let fixed = still_sim(&a, &b, cx);
        assert!(fixed < 0.2, "去掉黑邊後不同內容分數應大幅下降 ({fixed:.3})");
        // 同內容（加輕微雜訊）仍須高分命中
        let a_same = make_pillarbox(80, 45, |x, y| if (x + y) % 2 == 0 { 215 } else { 152 });
        assert!(still_sim(&a, &a_same, cx) > 0.98);
    }
}
