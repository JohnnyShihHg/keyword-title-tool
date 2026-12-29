//! AI 補判（空檔／灰色地帶／相鄰鏡頭）與手動遮罩「跳過棚內」鏡頭分類、截圖。

use super::gemini;
use super::local_ai::{
    compare_source_lines, is_generic_source_lines, is_studio_by_clip, match_xfeat,
    normalize_source_text, whole_768x432, LocalAi, StillAiCache, XFEAT_INLIERS_FALLBACK,
    XFEAT_INLIERS_NON_STUDIO,
};
use super::watcher::Watcher;
use crate::video::command;
use keyword_title_core::autocut::image::RgbImage;
use keyword_title_core::autocut::plan;
use keyword_title_core::autocut::stills::StillSet;
use keyword_title_core::autocut::{secs, Layout, BAND, BOX, H, W};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;

/// 同時問 AI 幾個地方
const AI_THREADS: usize = 4;
/// 本機 AI 批次預抓 1080p 畫面的每批數量上限（兼顧平行解碼與記憶體上限）
const LOCAL_GRAB_BATCH: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AiSource {
    Cached,
    Local,
    Cloud,
}

enum LocalVerdict {
    Mask(String),
    NoMask(String),
    Unsure,
}

fn save_ai_cache(
    ai_cache: &mut HashMap<String, (bool, String)>,
    work: &Path,
    key: String,
    same: bool,
    note: &str,
) {
    ai_cache.insert(key.clone(), (same, note.to_string()));
    gemini::append_cache(&work.join("ai.tsv"), &key, same, note);
}

/// 產生本機 AI 快取鍵用的 8 位十六進位簽章（FNV-1a：`signature`＋參與靜圖名稱、檔案大小與修改時間）
pub(super) fn local_sig8(signature: &str, stills: &StillSet, indices: &[usize]) -> String {
    const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0100_0000_01b3;
    let mut h = FNV_OFFSET_BASIS;
    let mut feed = |bytes: &[u8]| {
        for &b in bytes {
            h ^= b as u64;
            h = h.wrapping_mul(FNV_PRIME);
        }
        h ^= 0xff;
        h = h.wrapping_mul(FNV_PRIME);
    };
    feed(signature.as_bytes());
    for &idx in indices {
        if let Some(st) = stills.stills.get(idx) {
            feed(st.name.as_bytes());
            if let Ok(meta) = std::fs::metadata(&st.path) {
                feed(&meta.len().to_le_bytes());
                let mtime_ms = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0u128, |d| d.as_millis());
                feed(&mtime_ms.to_le_bytes());
            }
        }
    }
    let folded = ((h >> 32) ^ h) as u32;
    format!("{folded:08x}")
}

/// 以 ffmpeg 直接輸出 1920×1080 raw RGB24 給本機 AI 使用，略過 PNG 編解碼往返
pub(super) fn grab_rgb_1080p(
    ffmpeg: &Path,
    files: &[(PathBuf, f64, f64)],
    frame: usize,
) -> Result<RgbImage, String> {
    let t = secs(frame);
    let (p, fs, _) = files
        .iter()
        .rev()
        .find(|(_, fs, _)| *fs <= t)
        .ok_or("找不到這一格的側錄檔")?;
    let vf = format!("scale={W}:{H}:flags=lanczos");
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
            &vf,
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgb24",
            "-",
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("無法執行 ffmpeg：{e}"))?;
    let expected = (W * H * 3) as usize;
    if o.stdout.len() != expected {
        return Err("截不到畫面".into());
    }
    RgbImage::from_raw(W, H, o.stdout).ok_or_else(|| "截不到畫面".into())
}

fn grab_rgb_batch(
    ffmpeg: &Path,
    files: &[(PathBuf, f64, f64)],
    frames: &[usize],
) -> HashMap<usize, RgbImage> {
    let mut uniq = frames.to_vec();
    uniq.sort_unstable();
    uniq.dedup();
    if uniq.is_empty() {
        return HashMap::new();
    }
    let chunk = uniq.len().div_ceil(AI_THREADS).max(1);
    std::thread::scope(|sc| {
        let hs: Vec<_> = uniq
            .chunks(chunk)
            .map(|part| {
                sc.spawn(move || {
                    part.iter()
                        .filter_map(|&f| grab_rgb_1080p(ffmpeg, files, f).ok().map(|img| (f, img)))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        hs.into_iter()
            .flat_map(|h| h.join().unwrap_or_default())
            .collect()
    })
}

fn ensure_studio_anchor(
    local: &LocalAi,
    anchors: &mut HashMap<usize, [f32; 512]>,
    ffmpeg: &Path,
    files: &[(PathBuf, f64, f64)],
    studio: Option<usize>,
) -> Option<[f32; 512]> {
    let sf = studio?;
    if let Some(&emb) = anchors.get(&sf) {
        return Some(emb);
    }
    let img = grab_rgb_1080p(ffmpeg, files, sf).ok()?;
    let whole = whole_768x432(&img);
    let embs = local.embed_clip(&[whole]).ok()?;
    let emb = *embs.first()?;
    anchors.insert(sf, emb);
    Some(emb)
}

/// 本機 AI 多數抽樣 OCR 判定：避免 1 格符合＋其餘格沒讀到字就誤遮整段（12/28 第 4 段 M10 棚內與 M11 外灘倒數）
pub(super) fn ocr_majority_verdict(
    total_samples: usize,
    matched_samples: usize,
    conflict_samples: usize,
    any_conflict: bool,
    matched_label: Option<&str>,
    conflict_label: Option<&str>,
    matched_prefix: &str,
) -> Option<(bool, String)> {
    if total_samples == 0 {
        return None;
    }
    if let Some(label) = matched_label {
        if !any_conflict && matched_samples * 2 > total_samples {
            return Some((true, format!("{matched_prefix}「{label}」")));
        }
        return None;
    }
    if conflict_samples * 2 > total_samples {
        let label = conflict_label.unwrap_or_default();
        return Some((false, format!("本機 OCR：不同來源「{label}」")));
    }
    None
}

/// 判斷雲端 Gemini `compare()` 回傳的 `ref` 文字是否為空或僅含單行通用來源字
pub(super) fn is_generic_gemini_ref(reference: &str) -> bool {
    let lines: Vec<String> = reference
        .split(['/', '／', '\n', '\r'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    is_generic_source_lines(&lines)
}

fn local_eval_candidate(
    local: &LocalAi,
    stills: &StillSet,
    still_cache: &mut StillAiCache,
    studio_anchor: Option<[f32; 512]>,
    c: &plan::AiCandidate,
    frame_map: &HashMap<usize, RgbImage>,
) -> LocalVerdict {
    let grabbed: Vec<&RgbImage> = c.samples.iter().filter_map(|f| frame_map.get(f)).collect();
    if grabbed.is_empty() {
        return LocalVerdict::Unsure;
    }
    let all_samples_grabbed = grabbed.len() == c.samples.len();

    match c.kind {
        plan::AiKind::Gap | plan::AiKind::Weak => {
            // 步驟 1：2A 棚內濾除（滿版 Gap／Weak 也先擋掉本節目攝影棚，避免送雲端浪費額度或夾帶棚內畫面）
            if c.layout == Layout::Full {
                if let Some(anchor) = studio_anchor {
                    let wholes: Vec<RgbImage> =
                        grabbed.iter().map(|img| whole_768x432(img)).collect();
                    if let Ok(embs) = local.embed_clip(&wholes) {
                        for emb in &embs {
                            if is_studio_by_clip(emb, &[anchor]).is_some() {
                                return LocalVerdict::NoMask("本機 CLIP：本節目攝影棚".into());
                            }
                        }
                    }
                }
            }
            let mut cand_ocr: Vec<Vec<String>> = Vec::with_capacity(grabbed.len());
            for img in &grabbed {
                if let Ok(lines) = local.ocr_source_roi(img, c.layout) {
                    cand_ocr.push(lines.into_iter().map(|l| l.text).collect());
                }
            }
            if cand_ocr.is_empty() {
                return LocalVerdict::Unsure;
            }
            let mut non_generic_refs: Vec<Vec<String>> = Vec::new();
            for &k in &c.stills {
                let Some(st) = stills.stills.get(k) else {
                    continue;
                };
                if let Ok(lines) = still_cache.get_or_extract_ocr(local, &st.path, st.file_layout())
                {
                    if !is_generic_source_lines(&lines) {
                        non_generic_refs.push(lines);
                    }
                }
            }
            if non_generic_refs.is_empty() {
                return LocalVerdict::Unsure;
            }
            let mut matched_label: Option<String> = None;
            let mut matched_samples = 0usize;
            let mut any_conflict = false;
            let mut conflict_samples = 0usize;
            let mut conflict_label: Option<String> = None;
            for s_lines in &cand_ocr {
                let mut sample_matched = false;
                let mut sample_conflicts_all = true;
                for r_lines in &non_generic_refs {
                    match compare_source_lines(s_lines, r_lines) {
                        Some(true) => {
                            sample_matched = true;
                            if matched_label.is_none() {
                                matched_label = Some(s_lines.join(" / "));
                            }
                            sample_conflicts_all = false;
                        }
                        Some(false) => {
                            any_conflict = true;
                        }
                        None => {
                            sample_conflicts_all = false;
                        }
                    }
                }
                if sample_matched {
                    matched_samples += 1;
                }
                if sample_conflicts_all {
                    conflict_samples += 1;
                    if conflict_label.is_none() {
                        conflict_label = Some(s_lines.join(" / "));
                    }
                }
            }
            match ocr_majority_verdict(
                c.samples.len(),
                matched_samples,
                conflict_samples,
                any_conflict,
                matched_label.as_deref(),
                conflict_label.as_deref(),
                "本機 OCR：來源字符合",
            ) {
                Some((true, note)) => LocalVerdict::Mask(note),
                Some((false, note)) => LocalVerdict::NoMask(note),
                None => LocalVerdict::Unsure,
            }
        }
        plan::AiKind::Scene => {
            // 步驟 1：2A 棚內濾除（僅滿版畫面，需有有效棚內錨點）
            let mut studio_excluded = false;
            if c.layout == Layout::Full {
                if let Some(anchor) = studio_anchor {
                    let wholes: Vec<RgbImage> =
                        grabbed.iter().map(|img| whole_768x432(img)).collect();
                    if let Ok(embs) = local.embed_clip(&wholes) {
                        for emb in &embs {
                            if is_studio_by_clip(emb, &[anchor]).is_some() {
                                return LocalVerdict::NoMask("本機 CLIP：本節目攝影棚".into());
                            }
                        }
                        if all_samples_grabbed && embs.len() == c.samples.len() {
                            studio_excluded = true;
                        }
                    }
                }
            }

            // 步驟 2：2B 來源字比對（僅當參考靜圖具具體 2+ 行來源字時）
            let mut two_line_refs: Vec<Vec<String>> = Vec::new();
            for &k in &c.stills {
                let Some(st) = stills.stills.get(k) else {
                    continue;
                };
                if let Ok(lines) = still_cache.get_or_extract_ocr(local, &st.path, st.file_layout())
                {
                    let non_empty_cnt = lines
                        .iter()
                        .filter(|l| !normalize_source_text(l).is_empty())
                        .count();
                    if non_empty_cnt >= 2 && !is_generic_source_lines(&lines) {
                        two_line_refs.push(lines);
                    }
                }
            }
            if !two_line_refs.is_empty() {
                let mut matched_label: Option<String> = None;
                let mut matched_samples = 0usize;
                let mut any_conflict = false;
                let mut conflict_samples = 0usize;
                let mut conflict_label: Option<String> = None;
                for img in &grabbed {
                    let Ok(lines) = local.ocr_source_roi(img, c.layout) else {
                        continue;
                    };
                    let s_lines: Vec<String> = lines.into_iter().map(|l| l.text).collect();
                    let mut sample_matched = false;
                    let mut sample_conflicts_all = true;
                    for r_lines in &two_line_refs {
                        match compare_source_lines(&s_lines, r_lines) {
                            Some(true) => {
                                sample_matched = true;
                                if matched_label.is_none() {
                                    matched_label = Some(s_lines.join(" / "));
                                }
                                sample_conflicts_all = false;
                            }
                            Some(false) => {
                                any_conflict = true;
                            }
                            None => {
                                sample_conflicts_all = false;
                            }
                        }
                    }
                    if sample_matched {
                        matched_samples += 1;
                    }
                    if sample_conflicts_all {
                        conflict_samples += 1;
                        if conflict_label.is_none() {
                            conflict_label = Some(s_lines.join(" / "));
                        }
                    }
                }
                if let Some((accepted, note)) = ocr_majority_verdict(
                    c.samples.len(),
                    matched_samples,
                    conflict_samples,
                    any_conflict,
                    matched_label.as_deref(),
                    conflict_label.as_deref(),
                    "本機 OCR：同來源",
                ) {
                    return if accepted {
                        LocalVerdict::Mask(note)
                    } else {
                        LocalVerdict::NoMask(note)
                    };
                }
                if any_conflict || matched_label.is_some() {
                    return LocalVerdict::Unsure;
                }
            }

            // 步驟 3：2C XFeat 640×352 幾何關鍵點驗證
            let thr = if c.layout == Layout::Full && studio_excluded {
                XFEAT_INLIERS_NON_STUDIO
            } else {
                XFEAT_INLIERS_FALLBACK
            };
            let mut ref_feats = Vec::new();
            for &k in &c.stills {
                let Some(st) = stills.stills.get(k) else {
                    continue;
                };
                if let Ok(feat) =
                    still_cache.get_or_extract_xfeat(local, &st.path, st.file_layout())
                {
                    ref_feats.push(feat);
                }
            }
            if ref_feats.is_empty() {
                return LocalVerdict::Unsure;
            }
            for img in &grabbed {
                let Ok(cand_feat) = local.extract_xfeat(img, c.layout) else {
                    continue;
                };
                for rf in &ref_feats {
                    let inliers = match_xfeat(&cand_feat, rf);
                    if inliers >= thr {
                        return LocalVerdict::Mask(format!(
                            "本機 XFeat：畫面幾何相符（{inliers} 內點）"
                        ));
                    }
                }
            }
            LocalVerdict::Unsure
        }
    }
}

fn local_match_refs(
    local: &LocalAi,
    stills: &StillSet,
    still_cache: &mut StillAiCache,
    img: &RgbImage,
    layout: Layout,
    refs: &[usize],
    xfeat_thr: usize,
) -> Option<(bool, String)> {
    // 2B 來源字比對
    if let Ok(lines) = local.ocr_source_roi(img, layout) {
        if !lines.is_empty() {
            let cand_lines: Vec<String> = lines.into_iter().map(|l| l.text).collect();
            let mut matched = false;
            let mut any_conflict = false;
            for &k in refs {
                let Some(st) = stills.stills.get(k) else {
                    continue;
                };
                if let Ok(ref_lines) =
                    still_cache.get_or_extract_ocr(local, &st.path, st.file_layout())
                {
                    match compare_source_lines(&cand_lines, &ref_lines) {
                        Some(true) => matched = true,
                        Some(false) => any_conflict = true,
                        None => {}
                    }
                }
            }
            if matched && !any_conflict {
                return Some((true, "本機 OCR 來源字符合".into()));
            }
            if any_conflict {
                return None;
            }
        }
    }

    // 2C XFeat 關鍵點幾何驗證
    let cand_feat = local.extract_xfeat(img, layout).ok()?;
    for &k in refs {
        let Some(st) = stills.stills.get(k) else {
            continue;
        };
        if let Ok(rf) = still_cache.get_or_extract_xfeat(local, &st.path, st.file_layout()) {
            let inliers = match_xfeat(&cand_feat, &rf);
            if inliers >= xfeat_thr {
                return Some((true, format!("本機 XFeat {inliers} 內點")));
            }
        }
    }
    None
}

/// 從 `ai_cache` 解析可沿用的相鄰鏡頭（`Scene|...|ours2`）判斷結果，驗證 `local_v1`/`local_v2` 項目的 `<sig8>` 是否仍符合目前靜圖
pub(super) fn parse_scene_priors(
    ai_cache: &HashMap<String, (bool, String)>,
    signature: &str,
    stills: &StillSet,
) -> Vec<(usize, usize, String, bool, String)> {
    ai_cache
        .iter()
        .filter_map(|(k, (same, note))| {
            let p: Vec<&str> = k.split('|').collect();
            if matches!(p.first(), Some(&"local_v1" | &"local_v2")) {
                if p.len() >= 8 && p[4] == "Scene" && p.last() == Some(&"ours2") {
                    let names: Vec<&str> = if p[6].is_empty() {
                        Vec::new()
                    } else {
                        p[6].split(',').collect()
                    };
                    let idxs: Vec<usize> = names
                        .iter()
                        .filter_map(|n| stills.stills.iter().position(|st| st.name == *n))
                        .collect();
                    if idxs.len() != names.len() || p[1] != local_sig8(signature, stills, &idxs) {
                        return None;
                    }
                    return Some((
                        p[2].parse().ok()?,
                        p[3].parse().ok()?,
                        p[5].to_string(),
                        *same,
                        note.clone(),
                    ));
                }
                None
            } else if p.len() >= 6 && p[2] == "Scene" && p.last() == Some(&"ours2") {
                Some((
                    p[0].parse().ok()?,
                    p[1].parse().ok()?,
                    p[3].to_string(),
                    *same,
                    note.clone(),
                ))
            } else {
                None
            }
        })
        .collect()
}

impl Watcher {
    pub(super) fn ai_decide_many(
        &mut self,
        files: &[(PathBuf, f64, f64)],
        cands: &[plan::AiCandidate],
        studio: Option<usize>,
    ) -> Vec<Result<(bool, String, AiSource), String>> {
        let key_of = |c: &plan::AiCandidate| {
            let names: Vec<&str> = c
                .stills
                .iter()
                .filter_map(|&k| self.stills.stills.get(k).map(|s| s.name.as_str()))
                .collect();
            // 相鄰鏡頭規則：0.6.30「|ours2」附本節目棚內樣本，雙框只看左框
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
        let gemini_keys: Vec<String> = cands.iter().map(key_of).collect();
        let local_keys: Vec<String> = cands
            .iter()
            .zip(&gemini_keys)
            .map(|(c, gk)| {
                let sig8 = local_sig8(&self.signature, &self.stills, &c.stills);
                format!("local_v2|{sig8}|{gk}")
            })
            .collect();

        let mut out: Vec<Option<Result<(bool, String, AiSource), String>>> = gemini_keys
            .iter()
            .zip(&local_keys)
            .map(|(gk, lk)| {
                self.ai_cache
                    .get(gk)
                    .or_else(|| self.ai_cache.get(lk))
                    .map(|(s, n)| Ok((*s, n.clone(), AiSource::Cached)))
            })
            .collect();

        let mut todo: Vec<usize> = (0..cands.len()).filter(|&i| out[i].is_none()).collect();
        if todo.is_empty() {
            return out
                .into_iter()
                .map(|r| r.unwrap_or_else(|| Err("沒有結果".into())))
                .collect();
        }

        // 第一層：本機 AI（2A CLIP 棚內濾除 -> 2B PP-OCRv5 -> 2C XFeat）
        if let Some(local) = self.local_ai.as_ref() {
            let need_anchor = todo.iter().any(|&i| cands[i].layout == Layout::Full);
            let studio_anchor = if need_anchor {
                ensure_studio_anchor(local, &mut self.studio_anchors, &self.ffmpeg, files, studio)
            } else {
                None
            };

            let mut next_todo = Vec::new();
            for batch in todo.chunks(LOCAL_GRAB_BATCH) {
                let frames: Vec<usize> = batch
                    .iter()
                    .flat_map(|&i| cands[i].samples.iter().copied())
                    .collect();
                let frame_map = grab_rgb_batch(&self.ffmpeg, files, &frames);
                for &i in batch {
                    match local_eval_candidate(
                        local,
                        &self.stills,
                        &mut self.still_ai_cache,
                        studio_anchor,
                        &cands[i],
                        &frame_map,
                    ) {
                        LocalVerdict::Mask(note) => {
                            save_ai_cache(
                                &mut self.ai_cache,
                                &self.work,
                                local_keys[i].clone(),
                                true,
                                &note,
                            );
                            out[i] = Some(Ok((true, note, AiSource::Local)));
                        }
                        LocalVerdict::NoMask(note) => {
                            save_ai_cache(
                                &mut self.ai_cache,
                                &self.work,
                                local_keys[i].clone(),
                                false,
                                &note,
                            );
                            out[i] = Some(Ok((false, note, AiSource::Local)));
                        }
                        LocalVerdict::Unsure => {
                            next_todo.push(i);
                        }
                    }
                }
            }
            todo = next_todo;
        }

        // 第二層：僅剩本機不確定的候選才送 Gemini
        if !todo.is_empty() {
            let Some(gemini) = self.ai.as_ref() else {
                let msg = if self.local_ai.is_some() {
                    "本機 AI 不確定（未設定 Gemini 金鑰）"
                } else {
                    "AI 沒開"
                };
                for &i in &todo {
                    out[i] = Some(Err(msg.into()));
                }
                return out
                    .into_iter()
                    .map(|r| r.unwrap_or_else(|| Err("沒有結果".into())))
                    .collect();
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
                    save_ai_cache(
                        &mut self.ai_cache,
                        &self.work,
                        gemini_keys[i].clone(),
                        *same,
                        note,
                    );
                }
                out[i] = Some(r.map(|(s, n)| (s, n, AiSource::Cloud)));
            }
        }
        out.into_iter()
            .map(|r| r.unwrap_or_else(|| Err("沒有結果".into())))
            .collect()
    }

    /// 手動遮罩「跳過棚內」：先沿用之前相鄰鏡頭答案（只沿用同一場），其餘先跑本機 AI（2A/2B/2C），
    /// 仍不確定才 8 個一題問 Gemini；有選靜圖但判成 ours 時再以本機 2B/2C 與 compare_scene/compare_box 複檢一次（11/07 綜藝粉紅佈景案例）
    pub(super) fn ai_classify_shots(
        &mut self,
        files: &[(PathBuf, f64, f64)],
        shots: &[(usize, usize, Layout)],
        studio: Option<usize>,
        stills: &StillSet,
        refs: &[usize],
    ) -> Vec<(Option<bool>, String)> {
        let prior = parse_scene_priors(&self.ai_cache, &self.signature, stills);

        let mut ref_names: Vec<&str> = refs
            .iter()
            .take(3)
            .filter_map(|&k| stills.stills.get(k).map(|st| st.name.as_str()))
            .collect();
        ref_names.sort_unstable();
        let ref_tag = ref_names.join(",");
        let mut all_ref_pairs: Vec<(&str, usize)> = refs
            .iter()
            .filter_map(|&k| stills.stills.get(k).map(|st| (st.name.as_str(), k)))
            .collect();
        all_ref_pairs.sort_unstable_by_key(|&(name, _)| name);
        let all_ref_indices: Vec<usize> = all_ref_pairs.iter().map(|&(_, k)| k).collect();
        let shot_sig8 = local_sig8(&self.signature, stills, &all_ref_indices);

        let key = |&(s, e, l): &(usize, usize, Layout)| format!("{s}|{e}|Shot|{l:?}|v2|{ref_tag}");
        let local_key = |&(s, e, l): &(usize, usize, Layout)| {
            format!("local_v2|{shot_sig8}|{s}|{e}|Shot|{l:?}|{ref_tag}")
        };

        let mut out: Vec<Option<(Option<bool>, String)>> = shots
            .iter()
            .map(|sh| {
                if let Some((ext, note)) = self
                    .ai_cache
                    .get(&key(sh))
                    .or_else(|| self.ai_cache.get(&local_key(sh)))
                {
                    let unsure = note.starts_with("不確定");
                    return Some((if unsure { None } else { Some(*ext) }, note.clone()));
                }
                let (s, e, l) = *sh;
                let lay = format!("{l:?}");
                let hit = prior.iter().find(|(a, b, pl, _, _)| {
                    *pl == lay && (*b).min(e).saturating_sub((*a).max(s)) * 2 >= e - s
                })?;
                neighbour_verdict(hit.3, &hit.4)
            })
            .collect();

        let mut grabbed_mid: HashMap<usize, RgbImage> = HashMap::new();
        let mut todo: Vec<usize> = (0..shots.len()).filter(|&i| out[i].is_none()).collect();

        // 本機 AI 第一層分類（2A 棚內過濾 + 2B/2C 外部確認）
        if !todo.is_empty() {
            if let Some(local) = self.local_ai.as_ref() {
                let need_anchor = todo.iter().any(|&i| shots[i].2 == Layout::Full);
                let studio_anchor = if need_anchor {
                    ensure_studio_anchor(
                        local,
                        &mut self.studio_anchors,
                        &self.ffmpeg,
                        files,
                        studio,
                    )
                } else {
                    None
                };

                let mut next_todo = Vec::new();
                for batch in todo.chunks(LOCAL_GRAB_BATCH) {
                    let frames: Vec<usize> = batch
                        .iter()
                        .map(|&i| {
                            let (s, e, _) = shots[i];
                            s + (e - s) / 2
                        })
                        .collect();
                    let frame_map = grab_rgb_batch(&self.ffmpeg, files, &frames);
                    for &i in batch {
                        let (s, e, layout) = shots[i];
                        let mid = s + (e - s) / 2;
                        let Some(img) = frame_map.get(&mid) else {
                            next_todo.push(i);
                            continue;
                        };
                        let mut studio_cleared = false;
                        if layout == Layout::Full {
                            if let Some(anchor) = studio_anchor {
                                let whole = whole_768x432(img);
                                if let Ok(embs) = local.embed_clip(&[whole]) {
                                    if let Some(emb) = embs.first() {
                                        if is_studio_by_clip(emb, &[anchor]).is_some() {
                                            let note = "本機 AI：本節目攝影棚".to_string();
                                            save_ai_cache(
                                                &mut self.ai_cache,
                                                &self.work,
                                                local_key(&shots[i]),
                                                false,
                                                &note,
                                            );
                                            out[i] = Some((Some(false), note));
                                            if !refs.is_empty() {
                                                grabbed_mid.insert(i, img.clone());
                                            }
                                            continue;
                                        }
                                        studio_cleared = true;
                                    }
                                }
                            }
                        }
                        if !refs.is_empty() {
                            let thr = if layout == Layout::Full && studio_cleared {
                                XFEAT_INLIERS_NON_STUDIO
                            } else {
                                XFEAT_INLIERS_FALLBACK
                            };
                            if local_match_refs(
                                local,
                                stills,
                                &mut self.still_ai_cache,
                                img,
                                layout,
                                refs,
                                thr,
                            )
                            .is_some()
                            {
                                let note = "本機 AI：外部素材（來源字／特徵符合）".to_string();
                                save_ai_cache(
                                    &mut self.ai_cache,
                                    &self.work,
                                    local_key(&shots[i]),
                                    true,
                                    &note,
                                );
                                out[i] = Some((Some(true), note));
                                continue;
                            }
                        }
                        next_todo.push(i);
                    }
                }
                todo = next_todo;
            }
        }

        if !todo.is_empty() {
            match self.ai.as_ref() {
                None => {
                    let msg = if self.local_ai.is_some() {
                        "本機 AI 不確定，未設金鑰"
                    } else {
                        "沒開 AI，判斷不了"
                    };
                    // 沒設金鑰時不寫入 ai.tsv，之後補設金鑰或換靜圖仍可重新判斷
                    for &i in &todo {
                        out[i] = Some((None, msg.into()));
                    }
                }
                Some(gemini) => {
                    let sample = studio.and_then(|f| grab_whole(&self.ffmpeg, files, f).ok());
                    let ext_refs: Vec<Vec<u8>> = refs
                        .iter()
                        .take(3)
                        .filter_map(|&k| {
                            let st = &stills.stills[k];
                            gemini::still_for_layout(st, st.layout == Layout::Dual).ok()
                        })
                        .collect();
                    for chunk in todo.chunks(8) {
                        let imgs: Result<Vec<Vec<u8>>, String> = chunk
                            .iter()
                            .map(|&i| {
                                let (s, e, l) = shots[i];
                                grab_for_layout(
                                    &self.ffmpeg,
                                    files,
                                    s + (e - s) / 2,
                                    l == Layout::Dual,
                                )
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
                                save_ai_cache(
                                    &mut self.ai_cache,
                                    &self.work,
                                    key(&shots[i]),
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
        if !refs.is_empty() {
            let rkey =
                |&(s, e, l): &(usize, usize, Layout)| format!("{s}|{e}|Recheck|{l:?}|v1|{ref_tag}");
            let local_rkey = |&(s, e, l): &(usize, usize, Layout)| {
                format!("local_v2|{shot_sig8}|{s}|{e}|Recheck|{l:?}|{ref_tag}")
            };
            let mut todo: Vec<usize> = Vec::new();
            for i in 0..shots.len() {
                if out[i].0 != Some(false) {
                    continue;
                }
                match self
                    .ai_cache
                    .get(&rkey(&shots[i]))
                    .or_else(|| self.ai_cache.get(&local_rkey(&shots[i])))
                {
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

            // 複檢第一層：本機 2B/2C（已被 2A 判為棚內者一律用保守門檻 XFEAT_INLIERS_FALLBACK）
            if !todo.is_empty() {
                if let Some(local) = self.local_ai.as_ref() {
                    let missing_frames: Vec<usize> = todo
                        .iter()
                        .filter(|&i| !grabbed_mid.contains_key(i))
                        .map(|&i| {
                            let (s, e, _) = shots[i];
                            s + (e - s) / 2
                        })
                        .collect();
                    let extra_map = grab_rgb_batch(&self.ffmpeg, files, &missing_frames);
                    let mut next_todo = Vec::new();
                    for &i in &todo {
                        let (s, e, layout) = shots[i];
                        let mid = s + (e - s) / 2;
                        let Some(img) = grabbed_mid.get(&i).or_else(|| extra_map.get(&mid)) else {
                            next_todo.push(i);
                            continue;
                        };
                        if let Some((_, text)) = local_match_refs(
                            local,
                            stills,
                            &mut self.still_ai_cache,
                            img,
                            layout,
                            refs,
                            XFEAT_INLIERS_FALLBACK,
                        ) {
                            save_ai_cache(
                                &mut self.ai_cache,
                                &self.work,
                                local_rkey(&shots[i]),
                                true,
                                &text,
                            );
                            out[i] = (
                                Some(true),
                                format!("{}；再比對選的靜圖：同一支素材（{text}）", out[i].1),
                            );
                        } else {
                            next_todo.push(i);
                        }
                    }
                    todo = next_todo;
                }
            }

            if let (Some(gemini), false) = (self.ai.as_ref(), todo.is_empty()) {
                let sample = studio.and_then(|f| grab_whole(&self.ffmpeg, files, f).ok());
                for layout in [Layout::Full, Layout::Dual] {
                    let dual = layout == Layout::Dual;
                    let ids: Vec<usize> = todo
                        .iter()
                        .copied()
                        .filter(|&i| shots[i].2 == layout)
                        .collect();
                    let mut ks: Vec<usize> = refs
                        .iter()
                        .copied()
                        .filter(|&k| stills.stills[k].layout == layout)
                        .collect();
                    if ks.is_empty() {
                        ks = refs.to_vec();
                    }
                    let rimgs: Vec<Vec<u8>> = ks
                        .iter()
                        .take(2)
                        .filter_map(|&k| gemini::still_for_layout(&stills.stills[k], dual).ok())
                        .collect();
                    if rimgs.is_empty() {
                        continue;
                    }
                    for chunk in ids.chunks(8) {
                        let imgs: Result<Vec<Vec<u8>>, String> = chunk
                            .iter()
                            .map(|&i| {
                                let (s, e, _) = shots[i];
                                grab_for_layout(&self.ffmpeg, files, s + (e - s) / 2, dual)
                            })
                            .collect();
                        let ans = imgs.and_then(|imgs| {
                            if dual {
                                gemini.compare_box(&rimgs, &imgs)
                            } else {
                                gemini.compare_scene(&rimgs, &imgs, sample.as_ref())
                            }
                        });
                        let Ok(ans) = ans else { continue };
                        for (j, &i) in chunk.iter().enumerate() {
                            let same = ans.same.get(j).copied().unwrap_or(false);
                            let studio_flag = ans.studio.get(j).copied().unwrap_or(true);
                            let ours = dual
                                || sample.is_none()
                                || ans.ours.get(j).copied().flatten().unwrap_or(true);
                            let ext = same && !(studio_flag && ours);
                            let text = ans.texts.get(j).cloned().unwrap_or_default();
                            save_ai_cache(
                                &mut self.ai_cache,
                                &self.work,
                                rkey(&shots[i]),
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
}

fn ai_eval(
    ffmpeg: &Path,
    stills: &StillSet,
    gemini: &gemini::Gemini,
    files: &[(PathBuf, f64, f64)],
    c: &plan::AiCandidate,
    studio: Option<&Vec<u8>>,
) -> Result<(bool, String), String> {
    let whole = c.kind == plan::AiKind::Scene;
    let boxed = whole && c.layout == Layout::Dual;
    let refs: Vec<Vec<u8>> = c
        .stills
        .iter()
        .take(2)
        .map(|&k| {
            let s = &stills.stills[k];
            if whole {
                gemini::still_for_layout(s, boxed)
            } else {
                gemini::still_crop(s, c.layout)
            }
        })
        .collect::<Result<_, _>>()?;
    let targets: Vec<Vec<u8>> = c
        .samples
        .iter()
        .map(|&f| {
            if whole {
                grab_for_layout(ffmpeg, files, f, boxed)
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
    // 相鄰鏡頭要全部格都同一場且無本節目攝影棚才接；雙框左框是本節目圖卡也不接
    let yes = ans.same.iter().filter(|b| **b).count();
    let ours =
        |i: usize| boxed || studio.is_none() || ans.ours.get(i).copied().flatten().unwrap_or(true);
    let blocked = ans.studio.iter().enumerate().any(|(i, b)| *b && ours(i));
    let generic_ref = !whole && is_generic_gemini_ref(&ans.reference);
    let same = if whole {
        !ans.same.is_empty() && yes == ans.same.len() && !blocked
    } else {
        !generic_ref && yes * 2 > ans.same.len().max(1)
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
    if generic_ref && !ans.reference.trim().is_empty() {
        note.push_str("（僅通用來源字，不單獨判定）");
    }
    if whole && blocked {
        note.push_str(if boxed {
            "（左框是本節目的圖卡／棚內，不接）"
        } else {
            "（看得到本節目的攝影棚，不接）"
        });
    }
    Ok((same, note))
}

fn grab_png(
    ffmpeg: &Path,
    files: &[(PathBuf, f64, f64)],
    frame: usize,
    vf: &str,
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
            vf,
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

fn grab_box(ffmpeg: &Path, files: &[(PathBuf, f64, f64)], frame: usize) -> Result<Vec<u8>, String> {
    let (bw, bh) = (BOX.2 - BOX.0, BOX.3.min(BAND.0) - BOX.1);
    let vf = format!(
        "crop={bw}:{bh}:{}:{},scale={}:{}:flags=lanczos",
        BOX.0,
        BOX.1,
        bw * 3 / 4 / 2 * 2,
        bh * 3 / 4 / 2 * 2
    );
    grab_png(ffmpeg, files, frame, &vf)
}

fn grab_crop(
    ffmpeg: &Path,
    files: &[(PathBuf, f64, f64)],
    frame: usize,
    layout: Layout,
) -> Result<Vec<u8>, String> {
    let (x, y, w, h, k) = gemini::crop_box(layout);
    let vf = format!(
        "crop={w}:{h}:{x}:{y},scale={}:{}:flags=lanczos",
        w * k,
        h * k
    );
    grab_png(ffmpeg, files, frame, &vf)
}

fn grab_whole(
    ffmpeg: &Path,
    files: &[(PathBuf, f64, f64)],
    frame: usize,
) -> Result<Vec<u8>, String> {
    let vf = format!(
        "scale={}:{}:flags=lanczos",
        gemini::WHOLE_W,
        gemini::WHOLE_H
    );
    grab_png(ffmpeg, files, frame, &vf)
}

fn grab_for_layout(
    ffmpeg: &Path,
    files: &[(PathBuf, f64, f64)],
    frame: usize,
    dual: bool,
) -> Result<Vec<u8>, String> {
    if dual {
        grab_box(ffmpeg, files, frame)
    } else {
        grab_whole(ffmpeg, files, frame)
    }
}

/// 手動遮罩（跳過棚內）只沿用相鄰鏡頭「同一場、要遮」的答案，不沿用「看得到本節目的棚」擋下（12/09 倉庫影片案例）
pub(super) fn neighbour_verdict(same: bool, note: &str) -> Option<(Option<bool>, String)> {
    same.then(|| (Some(true), format!("沿用相鄰鏡頭的判斷：{note}")))
}
