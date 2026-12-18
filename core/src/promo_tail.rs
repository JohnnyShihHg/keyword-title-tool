//! 片尾 45 秒 promo 起點對齊：用聲音能量包絡（log-RMS）比對片尾最後幾秒與 45 秒 promo 開頭，
//! 找出實際 promo 開始時間，避免不同剪輯工具／幀率造成片尾長差幾格（約 0.08～0.10 秒）而殘留 promo 聲音。
//!
//! 只做純運算與 ffmpeg 參數組裝，實際執行在 app 端。

use serde::Serialize;

/// 比對用的單聲道取樣率（Hz）：8kHz 解碼快且足以保留完整的節奏包絡細節
pub const PROMO_MATCH_SAMPLE_RATE: u32 = 8000;

/// 每個能量包絡格的取樣數（8kHz 下 40 樣本＝5ms，約 30fps 的 1/6 格，對 AAC 相位與微幅幀率飄移免疫）
pub const PROMO_ENV_HOP_SAMPLES: usize = 40;

/// 一格包絡對應的秒數（0.005 秒）
pub const PROMO_ENV_HOP_SECS: f64 = PROMO_ENV_HOP_SAMPLES as f64 / PROMO_MATCH_SAMPLE_RATE as f64;

/// 取 45 秒 promo 開頭這段秒數當範本：2.5 秒涵蓋開場重音與前幾拍節奏，解碼快又不易誤判
pub const PROMO_TEMPLATE_SECS: f64 = 2.5;

/// 在預估起點（片長 − promo 長）前後各搜尋幾秒：足夠涵蓋不同剪輯工具／幀率的尾長誤差
pub const PROMO_SEARCH_RADIUS_SECS: f64 = 1.5;

/// 認定比對成功的最小皮爾森相關係數：實測跨日（29.97／30fps）真樣本落在 0.81～0.98，非 promo 約 0.20
pub const PROMO_MATCH_MIN_CORR: f64 = 0.60;

/// 訊號標準差低於此值視為靜音或平線，不做相關係數比對（避免靜音段誤判）
const MIN_STD_EPS: f64 = 1e-6;

/// 片尾 promo 起點比對結果
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PromoTailMatch {
    /// 偵測到的片尾 promo 實際起點（秒，取到毫秒）
    pub start: f64,
    /// 包絡相關係數（0～1）
    pub correlation: f64,
}

/// 算出要在原片上抽聲音的搜尋區間 `(開始秒, 長度秒)`；片長太短不構成片尾 promo 時回傳 `None`。
/// 開始秒會取到毫秒，讓傳給 ffmpeg `-ss` 與加回偏移量的是同一個值。
pub fn search_window(clip_duration: f64, promo_duration: f64) -> Option<(f64, f64)> {
    if !clip_duration.is_finite()
        || !promo_duration.is_finite()
        || promo_duration < PROMO_TEMPLATE_SECS
        || clip_duration <= promo_duration
    {
        return None;
    }
    let approx = clip_duration - promo_duration;
    let start = ((approx - PROMO_SEARCH_RADIUS_SECS).max(0.0) * 1000.0).round() / 1000.0;
    let end = (approx + PROMO_SEARCH_RADIUS_SECS + PROMO_TEMPLATE_SECS).min(clip_duration);
    let dur = ((end - start) * 1000.0).round() / 1000.0;
    (dur >= PROMO_TEMPLATE_SECS).then_some((start, dur))
}

/// 抽出一段 8kHz 單聲道 s16le 原始 PCM 的 ffmpeg 參數（stdout 輸出）。
pub fn pcm_args(path: &str, start_secs: f64, duration_secs: f64) -> Vec<String> {
    let mut args = vec![
        "-hide_banner".to_string(),
        "-loglevel".to_string(),
        "error".to_string(),
    ];
    if start_secs > 0.0 {
        args.push("-ss".to_string());
        args.push(format!("{start_secs:.3}"));
    }
    args.extend([
        "-i".to_string(),
        path.to_string(),
        "-t".to_string(),
        format!("{duration_secs:.3}"),
        "-vn".to_string(),
        "-ac".to_string(),
        "1".to_string(),
        "-ar".to_string(),
        PROMO_MATCH_SAMPLE_RATE.to_string(),
        "-f".to_string(),
        "s16le".to_string(),
        "-".to_string(),
    ]);
    args
}

/// 把 8kHz 單聲道 s16le 原始位元組轉成每 5ms 一格的 `ln(1 + RMS)` 能量包絡。
pub fn log_rms_envelope(pcm_s16le: &[u8]) -> Vec<f64> {
    let hop_bytes = PROMO_ENV_HOP_SAMPLES * 2;
    let bins = pcm_s16le.len() / hop_bytes;
    let mut out = Vec::with_capacity(bins);
    for b in 0..bins {
        let chunk = &pcm_s16le[b * hop_bytes..(b + 1) * hop_bytes];
        let mut sum_sq = 0.0f64;
        for k in 0..PROMO_ENV_HOP_SAMPLES {
            let s = i16::from_le_bytes([chunk[k * 2], chunk[k * 2 + 1]]) as f64;
            sum_sq += s * s;
        }
        let rms = (sum_sq / PROMO_ENV_HOP_SAMPLES as f64).sqrt();
        out.push(rms.ln_1p());
    }
    out
}

/// 在原片搜尋區間的包絡 `clip_env` 裡，找最像 `promo_env` 的位置；相關係數達標才回傳。
pub fn find_promo_start(
    clip_env: &[f64],
    promo_env: &[f64],
    window_start: f64,
) -> Option<PromoTailMatch> {
    let w = promo_env.len();
    if w < 10 || clip_env.len() < w {
        return None;
    }
    let p_mean = promo_env.iter().sum::<f64>() / w as f64;
    let p_centered: Vec<f64> = promo_env.iter().map(|&v| v - p_mean).collect();
    let p_norm = p_centered.iter().map(|v| v * v).sum::<f64>().sqrt();
    if p_norm <= MIN_STD_EPS * (w as f64).sqrt() {
        return None;
    }

    let mut best_corr = f64::NEG_INFINITY;
    let mut best_idx = 0usize;
    for i in 0..=(clip_env.len() - w) {
        let slice = &clip_env[i..i + w];
        let s_mean = slice.iter().sum::<f64>() / w as f64;
        let mut dot = 0.0f64;
        let mut s_sq = 0.0f64;
        for (a, &b) in slice.iter().zip(&p_centered) {
            let d = a - s_mean;
            dot += d * b;
            s_sq += d * d;
        }
        let s_norm = s_sq.sqrt();
        if s_norm <= MIN_STD_EPS * (w as f64).sqrt() {
            continue;
        }
        let corr = dot / (s_norm * p_norm);
        if corr > best_corr {
            best_corr = corr;
            best_idx = i;
        }
    }

    if best_corr < PROMO_MATCH_MIN_CORR {
        return None;
    }
    let raw = window_start + best_idx as f64 * PROMO_ENV_HOP_SECS;
    let start = (raw * 1000.0).round() / 1000.0;
    Some(PromoTailMatch {
        start,
        correlation: (best_corr * 10000.0).round() / 10000.0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synth_pcm(amplitudes_per_bin: &[f64]) -> Vec<u8> {
        let mut out = Vec::with_capacity(amplitudes_per_bin.len() * PROMO_ENV_HOP_SAMPLES * 2);
        for (b, &amp) in amplitudes_per_bin.iter().enumerate() {
            for k in 0..PROMO_ENV_HOP_SAMPLES {
                let phase = ((b * PROMO_ENV_HOP_SAMPLES + k) as f64) * 0.35;
                let sample = (phase.sin() * amp).clamp(-32767.0, 32767.0) as i16;
                out.extend_from_slice(&sample.to_le_bytes());
            }
        }
        out
    }

    fn promo_pattern(bins: usize) -> Vec<f64> {
        (0..bins)
            .map(|i| {
                if i < 5 {
                    10.0 // 開頭 25ms 靜音（模擬實際 45 秒 promo）
                } else if i < 20 {
                    20000.0 // 開場重音
                } else {
                    1500.0 + ((i * 17) % 13) as f64 * 1200.0
                }
            })
            .collect()
    }

    #[test]
    fn search_window_clamps_and_rejects_short_clips() {
        // 模擬 20261217-2：片長 1114.42s、promo 45.047s
        let (start, dur) = search_window(1114.42, 45.047).expect("valid window");
        assert!((start - 1067.873).abs() < 1e-6);
        assert!((dur - 5.5).abs() < 1e-6);

        // 片長只比 promo 多 0.5 秒時起點夾到 0
        let (start, dur) = search_window(45.5, 45.0).expect("clamped window");
        assert_eq!(start, 0.0);
        assert!((dur - 4.5).abs() < 1e-6);

        // 比 promo 還短回傳 None
        assert_eq!(search_window(30.0, 45.047), None);
        assert_eq!(search_window(100.0, 1.0), None);
    }

    #[test]
    fn finds_shifted_promo_start_even_with_gain_change() {
        let promo_bins = promo_pattern(200); // 1.0 秒
        let promo_env = log_rms_envelope(&synth_pcm(&promo_bins));

        // 模擬片尾實際 promo 比檔長提早 0.090s（18 格）：搜尋窗內從第 122 格開始出現 promo，且音量打 0.6 倍
        let mut clip_bins: Vec<f64> = (0..122).map(|i| 800.0 + (i % 7) as f64 * 200.0).collect();
        clip_bins.extend(promo_bins.iter().map(|&v| v * 0.6));
        clip_bins.extend((0..100).map(|_| 500.0));
        let clip_env = log_rms_envelope(&synth_pcm(&clip_bins));

        let hit = find_promo_start(&clip_env, &promo_env, 1068.673).expect("should match");
        // 1068.673 + 122 * 0.005 = 1069.283
        assert!((hit.start - 1069.283).abs() < 1e-6, "{hit:?}");
        assert!(hit.correlation > 0.99, "{hit:?}");
    }

    #[test]
    fn rejects_unrelated_audio_and_silence() {
        let promo_env = log_rms_envelope(&synth_pcm(&promo_pattern(200)));

        // 完全不同的平緩噪音
        let other_bins: Vec<f64> = (0..400)
            .map(|i| 4000.0 + ((i % 2) as f64) * 300.0)
            .collect();
        let other_env = log_rms_envelope(&synth_pcm(&other_bins));
        assert_eq!(find_promo_start(&other_env, &promo_env, 100.0), None);

        // 全靜音不誤判
        let silent_env = log_rms_envelope(&vec![0u8; 400 * PROMO_ENV_HOP_SAMPLES * 2]);
        assert_eq!(find_promo_start(&silent_env, &promo_env, 100.0), None);
    }
}
