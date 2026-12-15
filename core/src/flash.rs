//! 從每格平均亮度找出閃白，給全集第三、六段自動抓切點用。
//!
//! 第三、六段的完整單片一定是「當天帶子 ⚡ YT ｜ promo」，閃白之後都不要。閃白（xfade
//! fadewhite、剪映的閃白）在亮度上的形狀固定：前一段畫面連續幾格一路變亮到接近全白，
//! 再淡出到下一段。只是畫面很亮（白色字卡）不算——它沒有逐格變亮的過程。
//!
//! 亮度由 ffmpeg `signalstats` 的 YAVG 提供（8-bit，limited range 白＝235，full range 白＝255）。

/// 頂峰至少要這麼亮才算接近全白
const WHITE_MIN: f64 = 200.0;
/// 從乾淨畫面到頂峰至少要變亮這麼多
const MIN_RISE: f64 = 50.0;
/// 每格亮度增加超過這個值才算還在變亮（畫面本身的雜訊遠小於閃白每格的變化）
const STEP_EPS: f64 = 0.25;
/// 全白停留時，相鄰兩格亮度差在這以內算同一段全白
const PLATEAU_EPS: f64 = 1.0;
/// 往回找乾淨畫面最多退幾格（約 2 秒），避免一路退進一般畫面
const MAX_RAMP_FRAMES: usize = 60;
/// 兩個頂峰相距不到這麼多秒算同一個閃白
const MERGE_SECS: f64 = 1.0;

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct FlashCandidate {
    /// 最白那格的時間
    pub peak: f64,
    /// 閃白前最後一格乾淨畫面的時間
    pub clean_frame: f64,
    /// 切點：閃白中心點（開始變亮與淡出結束的中間），讓前一段尾音完整播完，後續全集疊加閃白時直接銜接白色。
    pub cut: f64,
}

/// 一行一行解析 ffmpeg `metadata=print:key=lavfi.signalstats.YAVG` 的輸出。
/// `offset` 加在每格時間上（`-ss` 放在 `-i` 前時，時間從 0 開始算）。
pub struct YavgParser {
    offset: f64,
    time: Option<f64>,
}

impl YavgParser {
    pub fn new(offset: f64) -> Self {
        Self { offset, time: None }
    }

    /// 讀到一格完整的（時間, 亮度）就回傳。
    pub fn push_line(&mut self, line: &str) -> Option<(f64, f64)> {
        if let Some(rest) = line.split("pts_time:").nth(1) {
            self.time = rest
                .split_whitespace()
                .next()
                .and_then(|t| t.parse::<f64>().ok());
        } else if let Some(v) = line.trim().strip_prefix("lavfi.signalstats.YAVG=") {
            if let (Some(t), Ok(y)) = (self.time.take(), v.trim().parse::<f64>()) {
                return Some((t + self.offset, y));
            }
        }
        None
    }
}

/// 解析整段輸出，回傳 (秒, 亮度)。
pub fn parse_yavg(output: &str, offset: f64) -> Vec<(f64, f64)> {
    let mut parser = YavgParser::new(offset);
    output.lines().filter_map(|l| parser.push_line(l)).collect()
}

/// 邊讀邊找第一個閃白，找到就可以停掉 ffmpeg，不用把整支解碼完。
///
/// 每讀 `CHECK_EVERY` 格，在最近 `WINDOW` 格裡找一次；視窗彼此重疊，一個閃白（不到 2 秒）
/// 一定會完整落在某個視窗裡。頂峰之後還要再讀滿 `CONFIRM_SECS`，確定它真的是頂峰。
pub struct FlashScanner {
    frames: Vec<(f64, f64)>,
    since_check: usize,
}

const WINDOW: usize = 300;
const CHECK_EVERY: usize = 30;
const CONFIRM_SECS: f64 = 0.8;

impl Default for FlashScanner {
    fn default() -> Self {
        Self::new()
    }
}

impl FlashScanner {
    pub fn new() -> Self {
        Self {
            frames: Vec::new(),
            since_check: 0,
        }
    }

    pub fn push(&mut self, frame: (f64, f64)) -> Option<FlashCandidate> {
        self.frames.push(frame);
        self.since_check += 1;
        if self.since_check < CHECK_EVERY {
            return None;
        }
        self.since_check = 0;
        let found = self.check(frame.0 - CONFIRM_SECS);
        // 只留最近一個視窗，長片也不會一直吃記憶體
        if self.frames.len() > WINDOW * 2 {
            self.frames.drain(..self.frames.len() - WINDOW);
        }
        found
    }

    /// 讀完了還沒停：用剩下的畫面最後找一次。
    pub fn finish(&mut self) -> Option<FlashCandidate> {
        self.check(f64::INFINITY)
    }

    fn check(&self, confirmed_before: f64) -> Option<FlashCandidate> {
        let start = self.frames.len().saturating_sub(WINDOW);
        find_flashes(&self.frames[start..])
            .into_iter()
            .find(|c| c.peak <= confirmed_before)
    }
}

/// 依時間順序列出所有像閃白的位置。
pub fn find_flashes(frames: &[(f64, f64)]) -> Vec<FlashCandidate> {
    let mut out: Vec<FlashCandidate> = Vec::new();
    if frames.len() < 3 {
        return out;
    }
    let y = |i: usize| frames[i].1;
    for i in 1..frames.len() - 1 {
        if y(i) < WHITE_MIN || y(i) < y(i - 1) || y(i) < y(i + 1) {
            continue;
        }
        // 有些閃白會在全白停一陣子（剪映：頂端連續十幾格 235，彼此只差 0.00x），
        // 先退到全白開始的那格，再往回找變亮的過程
        let mut k = i;
        while k > 0
            && i - k < MAX_RAMP_FRAMES
            && y(k - 1) >= WHITE_MIN
            && (y(k) - y(k - 1)).abs() <= PLATEAU_EPS
        {
            k -= 1;
        }
        let mut j = k;
        while j > 0 && k - j < MAX_RAMP_FRAMES && y(j) - y(j - 1) > STEP_EPS {
            j -= 1;
        }
        if k - j < 2 || y(i) - y(j) < MIN_RISE {
            continue;
        }
        // 往後找全白結束與淡出結束的那一格（與往回找變亮對稱）：
        // 全集串接時本來就會在切點再疊一次閃白，切在閃白中心點能讓前一段聲音完整播完、
        // 不因提前切在乾淨畫面而被吃掉尾音，同時也不會帶進後段（YT）的聲音。
        let mut p_end = i;
        while p_end + 1 < frames.len()
            && p_end - i < MAX_RAMP_FRAMES
            && y(p_end + 1) >= WHITE_MIN
            && (y(p_end + 1) - y(p_end)).abs() <= PLATEAU_EPS
        {
            p_end += 1;
        }
        let mut end = p_end;
        while end + 1 < frames.len()
            && end - p_end < MAX_RAMP_FRAMES
            && y(end) - y(end + 1) > STEP_EPS
        {
            end += 1;
        }
        let peak = frames[i].0;
        if out.last().is_some_and(|c| peak - c.peak < MERGE_SECS) {
            continue;
        }
        let cut = if end > p_end {
            (frames[j + 1].0 + frames[end].0) / 2.0
        } else {
            frames[(k + p_end) / 2].0
        };
        out.push(FlashCandidate {
            peak,
            clean_frame: frames[j].0,
            cut,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const FPS: f64 = 29.97;

    fn frames(values: &[f64]) -> Vec<(f64, f64)> {
        values
            .iter()
            .enumerate()
            .map(|(i, &y)| (i as f64 / FPS, y))
            .collect()
    }

    /// 一般畫面（亮度在 base 附近小幅晃動）
    fn content(n: usize, base: f64) -> Vec<f64> {
        (0..n)
            .map(|i| base + [0.0, 0.2, -0.1, 0.15][i % 4])
            .collect()
    }

    /// 閃白：從 from 逐格變亮到 235，再逐格淡到 to
    fn flash(from: f64, to: f64) -> Vec<f64> {
        let up: Vec<f64> = (1..=7)
            .map(|k| from + (235.0 - from) * (k as f64 / 7.0).powi(2))
            .collect();
        let down: Vec<f64> = (1..=7)
            .map(|k| 235.0 - (235.0 - to) * (k as f64 / 7.0))
            .collect();
        [up, down].concat()
    }

    #[test]
    fn finds_the_flash_center_to_preserve_tail_audio() {
        let mut v = content(90, 110.0);
        v.extend(flash(110.0, 90.0));
        v.extend(content(60, 90.0));
        let r = find_flashes(&frames(&v));
        assert_eq!(r.len(), 1);
        // 第 89 格是最後一格一般畫面，第 90 格開始變亮，第 103 格淡出完成 → 中心切點在 96.5 格
        assert!((r[0].clean_frame - 89.0 / FPS).abs() < 1e-9, "{r:?}");
        assert!((r[0].cut - 96.5 / FPS).abs() < 1e-9, "{r:?}");
        assert!((r[0].peak - 96.0 / FPS).abs() < 1e-9, "{r:?}");
    }

    #[test]
    fn a_flash_that_holds_on_white_is_still_found() {
        // 實際剪映的閃白（2026-10-18 樣本 4:55）：10 格線性變亮、全白停 14 格、再淡出 10 格
        let mut v = content(90, 87.0);
        v.extend((1..=10).map(|k| 87.0 + 14.8 * k as f64));
        v.push(234.996);
        v.extend(std::iter::repeat_n(235.0, 12));
        v.push(234.999);
        v.extend((1..=10).map(|k| 235.0 - 10.5 * k as f64));
        v.extend(content(60, 130.0));
        let r = find_flashes(&frames(&v));
        assert_eq!(r.len(), 1, "{r:?}");
        assert!((r[0].clean_frame - 89.0 / FPS).abs() < 1e-9, "{r:?}");
        // 第 90 格開始變亮、第 123 格淡出結束 → 中心落在全白平台正中央 106.5 格
        assert!((r[0].cut - 106.5 / FPS).abs() < 1e-9, "{r:?}");
    }

    #[test]
    fn asymmetric_xfade_fadewhite_cuts_at_exact_audio_boundary() {
        // 實測 ffmpeg xfade=fadewhite（0.5 秒置中於切點）：3 格快速拉白、11 格淡出回一般畫面
        let mut v = content(30, 84.0);
        v.extend([
            101.1, 176.2, 240.9, 248.7, 241.4, 232.0, 220.2, 206.3, 191.4, 175.7, 160.7, 147.9,
            138.3, 128.9, 115.4,
        ]);
        v.extend(content(30, 115.4));
        let r = find_flashes(&frames(&v));
        assert_eq!(r.len(), 1, "{r:?}");
        // 開始變亮在第 30 格、淡出結束在第 44 格 → 中點第 37 格（正好是原本 0.5 秒閃白的切點位置）
        assert!((r[0].clean_frame - 29.0 / FPS).abs() < 1e-9, "{r:?}");
        assert!((r[0].cut - 37.0 / FPS).abs() < 1e-9, "{r:?}");
    }

    #[test]
    fn a_white_card_without_a_ramp_is_not_a_flash() {
        let mut v = content(30, 110.0);
        v.extend(std::iter::repeat_n(235.0, 30));
        v.extend(content(30, 110.0));
        assert!(find_flashes(&frames(&v)).is_empty());
    }

    #[test]
    fn a_bright_scene_that_never_gets_white_is_not_a_flash() {
        let mut v = content(30, 120.0);
        v.extend((1..=10).map(|k| 120.0 + k as f64 * 7.0)); // 升到 190
        v.extend(content(30, 190.0));
        assert!(find_flashes(&frames(&v)).is_empty());
    }

    #[test]
    fn several_flashes_come_back_in_order() {
        let mut v = content(60, 100.0);
        v.extend(flash(100.0, 80.0));
        v.extend(content(120, 80.0));
        v.extend(flash(80.0, 130.0));
        v.extend(content(30, 130.0));
        let r = find_flashes(&frames(&v));
        assert_eq!(r.len(), 2);
        assert!(r[0].peak < r[1].peak);
        assert!((r[0].cut - 66.5 / FPS).abs() < 1e-9);
    }

    #[test]
    fn the_scanner_stops_at_the_first_flash() {
        let mut v = content(400, 100.0);
        v.extend(flash(100.0, 80.0));
        v.extend(content(400, 80.0));
        v.extend(flash(80.0, 130.0));
        v.extend(content(100, 130.0));
        let mut scanner = FlashScanner::new();
        let mut hit = None;
        let mut read = 0;
        for f in frames(&v) {
            read += 1;
            if let Some(c) = scanner.push(f) {
                hit = Some(c);
                break;
            }
        }
        let c = hit.expect("found a flash");
        assert!((c.cut - 406.5 / FPS).abs() < 1e-9, "{c:?}");
        assert!(
            read < 500,
            "stopped soon after the first flash, read {read}"
        );
    }

    #[test]
    fn the_scanner_finds_a_flash_right_at_the_end() {
        let mut v = content(50, 100.0);
        v.extend(flash(100.0, 80.0));
        v.extend(content(3, 80.0));
        let mut scanner = FlashScanner::new();
        let mut hit = None;
        for f in frames(&v) {
            hit = hit.or(scanner.push(f));
        }
        let c = hit.or(scanner.finish()).expect("found a flash");
        assert!((c.cut - 56.5 / FPS).abs() < 1e-9, "{c:?}");
    }

    #[test]
    fn parses_metadata_print_output_with_offset() {
        let out = "frame:0    pts:0       pts_time:0\nlavfi.signalstats.YAVG=16.5\n\
                   frame:1    pts:1001    pts_time:0.0333667\nlavfi.signalstats.YAVG=235\n";
        let f = parse_yavg(out, 100.0);
        assert_eq!(f.len(), 2);
        assert_eq!(f[0], (100.0, 16.5));
        assert!((f[1].0 - 100.0333667).abs() < 1e-9);
        assert_eq!(f[1].1, 235.0);
    }
}
