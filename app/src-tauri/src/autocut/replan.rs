//! 時間軸規劃：串起各側錄檔、切分段落、AI 補判與手動遮罩、更新出片佇列與寫出 report.txt。

use super::ai::AiSource;
use super::gemini;
use super::job::{clip_to_pieces, in_frame, out_time};
use super::mxf_cache::{is_master, master_files};
use super::render::done_marker;
use super::watcher::{clock_of, since_clock, Watcher};
use super::{
    file_mtime_secs, now_ms, AutocutConfig, Bar, Chain, Job, ManualMask, PlanSeg, Render,
    StageInfo, TitlesSource, AI_HOLD_MAX, AI_HOLD_RETRY_GAP, MANUAL_SKIPPED_STUDIO, MASTER_SETTLE,
    MAX_LOOKBACK,
};
use keyword_title_core::autocut::audit::{
    AuditAiDecision, AuditManifest, AuditMask, AuditPiece, AuditSegment, AuditStill, AUDIT_FILE,
    AUDIT_SCHEMA_VERSION,
};
use keyword_title_core::autocut::overrides;
use keyword_title_core::autocut::plan::{self, MaskSeg, Segment};
use keyword_title_core::autocut::seam::Seam;
use keyword_title_core::autocut::stills::{
    detect_layout, has_alpha_cutout, segment_hint_of_name, StillSet,
};
use keyword_title_core::autocut::{cache, image, secs, tc, FrameInfo, Layout, FPS, START_DELAY};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// 母帶最後一段結尾是否有 5 秒以上片尾（非節目比例 >= EDGE_NONPROGRAM）
pub(super) fn master_tail_nonprogram(frames: &[FrameInfo], end: usize) -> bool {
    let need = (5.0 * FPS) as usize;
    let tail = frames.get(end..end + need).unwrap_or(&[]);
    let nonprog = tail.iter().filter(|f| !f.program).count() as f32;
    tail.len() == need && nonprog >= need as f32 * plan::EDGE_NONPROGRAM
}

/// 資料夾裡這天所有的母帶都已掃完（防 12/10 只掃到 -03 就提前送出半段），且在非整批模式下全部超過 MASTER_SETTLE 未修改
pub(super) fn master_final_settled(
    all: &[(&str, Option<Duration>)],
    scanned: &[&str],
    batch: bool,
) -> bool {
    all.iter().all(|(name, _)| scanned.contains(name))
        && (batch
            || all
                .iter()
                .all(|(_, age)| age.is_some_and(|a| a >= MASTER_SETTLE)))
}

/// 所有段落都已出完（指紋與目前規劃一致）且本次沒有新段落待出時，主動送 `Job::CheckAll` 觸發全集檢查
/// （避免重開監看時各段皆已命中 `.done`、沒有送任何 `Job::Segment`，導致 `全集.mp4` 是舊版或缺檔卻不重合成）。
pub(super) fn should_check_all(
    plan_segs: &[PlanSeg],
    renders: &HashMap<usize, Render>,
    to_send_empty: bool,
) -> bool {
    to_send_empty
        && !plan_segs.is_empty()
        && plan_segs.iter().all(|p| {
            matches!(
                (renders.get(&p.n), &p.job),
                (Some(Render::Done { fingerprint, .. }), Some(job))
                    if fingerprint == &job.fingerprint
            )
        })
}

/// 路徑相等比對（Windows 不分大小寫且統一斜線，避免同檔因大小寫不同沒配到）
pub(super) fn same_path(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        a.replace('/', "\\")
            .eq_ignore_ascii_case(&b.replace('/', "\\"))
    } else {
        Path::new(a) == Path::new(b)
    }
}

/// 偵測並快取圖片檔案本身的版型：若為帶透明挖空的 PNG（如 `關鍵遮版(小).png`）自動回傳 `Layout::Overlay`
pub(super) fn detect_still_file_layout(
    layout_cache: &mut HashMap<String, (u64, u64, Layout)>,
    path: &str,
) -> Result<Layout, String> {
    let p = Path::new(path);
    let meta = std::fs::metadata(p).map_err(|e| format!("找不到或讀不到 {path}：{e}"))?;
    if !meta.is_file() {
        return Err(format!("不是檔案：{path}"));
    }
    let stamp = (file_mtime_secs(p), meta.len());
    if let Some(&(m, l, lay)) = layout_cache.get(path) {
        if (m, l) == stamp {
            return Ok(lay);
        }
    }
    let dyn_img = image::open(p).map_err(|e| format!("讀不到圖片 {path}：{e}"))?;
    let lay = if dyn_img.color().has_alpha() && has_alpha_cutout(&dyn_img.to_rgba8()) {
        Layout::Overlay
    } else {
        detect_layout(&dyn_img.to_rgb8())
    };
    layout_cache.insert(path.to_string(), (stamp.0, stamp.1, lay));
    Ok(lay)
}

fn is_png_alpha_overlay(
    layout_cache: &mut HashMap<String, (u64, u64, Layout)>,
    path: &str,
) -> bool {
    Path::new(path)
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("png"))
        && detect_still_file_layout(layout_cache, path) == Ok(Layout::Overlay)
}

/// 載入並快取外部手動遮罩圖片的版型（不放進靜圖資料夾也能直接拿來遮，且不用重掃側錄）
pub(super) fn resolve_manual_still_indices(
    stills: &mut StillSet,
    layout_cache: &mut HashMap<String, (u64, u64, Layout)>,
    path: &str,
) -> Result<Vec<usize>, String> {
    let found: Vec<usize> = stills
        .stills
        .iter()
        .enumerate()
        .filter(|(_, s)| same_path(&s.path, path))
        .map(|(k, _)| k)
        .collect();
    if !found.is_empty() {
        let base_path = stills.stills[found[0]].path.clone();
        if is_png_alpha_overlay(layout_cache, &base_path) {
            if let Some(&ov_idx) = found
                .iter()
                .find(|&&k| stills.stills[k].layout == Layout::Overlay)
            {
                return Ok(vec![ov_idx]);
            }
            let name = stills.stills[found[0]].name.clone();
            return Ok(stills.push_manual_still_with_layout(name, base_path, Layout::Overlay));
        }
        return Ok(found);
    }
    let p = Path::new(path);
    let layout = detect_still_file_layout(layout_cache, path)?;
    let name = p
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| path.to_string());
    Ok(stills.push_manual_still_with_layout(name, path.to_string(), layout))
}

/// 解析 AI 覆寫檔 `add[].still`：可填靜圖資料夾內的檔名（如 `cuba02.jpg`）或任意圖片完整路徑
pub(super) fn resolve_override_still(
    stills: &mut StillSet,
    layout_cache: &mut HashMap<String, (u64, u64, Layout)>,
    spec: &str,
    hint: Option<Layout>,
) -> Result<(usize, Layout), String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err("未指定圖片".into());
    }
    let name_match = |s_path: &str| {
        Path::new(s_path)
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case(trimmed))
    };
    let matches: Vec<usize> = stills
        .stills
        .iter()
        .enumerate()
        .filter(|(_, s)| same_path(&s.path, trimmed) || name_match(&s.path))
        .map(|(k, _)| k)
        .collect();
    if !matches.is_empty() {
        let base_pick = matches
            .iter()
            .copied()
            .find(|&k| !stills.stills[k].derived())
            .unwrap_or(matches[0]);
        let base_path = stills.stills[base_pick].path.clone();
        if hint == Some(Layout::Overlay) || is_png_alpha_overlay(layout_cache, &base_path) {
            return Ok((base_pick, Layout::Overlay));
        }
        let pick = hint
            .and_then(|h| {
                matches
                    .iter()
                    .copied()
                    .find(|&k| stills.stills[k].layout == h)
            })
            .unwrap_or(base_pick);
        return Ok((pick, stills.stills[pick].layout));
    }
    let pair = resolve_manual_still_indices(stills, layout_cache, trimmed)?;
    if hint == Some(Layout::Overlay) || stills.stills[pair[0]].layout == Layout::Overlay {
        return Ok((pair[0], Layout::Overlay));
    }
    let pick = hint
        .and_then(|h| pair.iter().copied().find(|&k| stills.stills[k].layout == h))
        .unwrap_or(pair[0]);
    Ok((pick, stills.stills[pick].layout))
}

/// 產生不含任何 API 金鑰的離線重出設定檔內容（供 `--autocut-batch` 直接吃 `.autocut\rerender_cfg.json`）
pub(super) fn build_sanitized_rerender_cfg(
    cfg: &AutocutConfig,
    titles_file_for_text: Option<&Path>,
    chains: HashMap<usize, Chain>,
    bars: HashMap<usize, Vec<Bar>>,
    manual_masks: HashMap<usize, Vec<ManualMask>>,
) -> AutocutConfig {
    let mut out = cfg.clone();
    out.ai_key = None;
    out.ai_key_file = None;
    out.batch = true;
    out.auto_render = true;
    out.only = None;
    out.chains = chains;
    out.bars = bars;
    out.manual_masks = manual_masks;
    if let (TitlesSource::Text(_), Some(p)) = (&out.titles, titles_file_for_text) {
        out.titles = TitlesSource::File(p.display().to_string());
    }
    out
}

fn write_json_atomic(path: &Path, json: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json)?;
    std::fs::rename(&tmp, path)
}

impl Watcher {
    pub(super) fn replan(&mut self) {
        self.dirty = false;
        let t = Instant::now();
        let started = now_ms();
        let mut frames: Vec<FrameInfo> = Vec::new();
        let mut ocr: BTreeMap<usize, String> = BTreeMap::new();
        let mut files: Vec<(PathBuf, f64, f64)> = Vec::new();
        let mut since_at: Option<usize> = None;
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
            self.refined.clear();
            self.bar_edges.clear();
            self.studio_anchors.clear();
        }
        self.last_trims = trims.clone();
        for (s, &trim) in self.scanned.iter().zip(&trims) {
            let off = frames.len();
            let keep = s.frames.len().saturating_sub(trim);
            ocr.extend(
                s.ocr
                    .iter()
                    .map(|(k, text)| (((*k * 2) as f64 * FPS) as usize, text))
                    .filter(|(f, _)| *f < keep)
                    .map(|(f, text)| (off + f, text.clone())),
            );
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
        // 「從幾點開始看」：那一刻正在播的那段從真正的開頭算，開頭不在讀到的檔裡就往前多讀檔
        let fps = FPS as usize;
        let mut window_start = 0usize;
        if let Some(tc) = since_at.filter(|&t| t > 0) {
            let w = &frames[tc.saturating_sub(2 * fps)..tc];
            let on_air = !w.is_empty() && w.iter().filter(|f| f.program).count() * 2 >= w.len();
            let mut r = tc;
            if on_air {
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
        let mut seeking: Option<usize> = None;
        if since_clock(self.cfg.since.as_deref()).is_some() {
            if let Some(seg) = segs
                .iter()
                .find(|s| !s.start_ok && s.start() <= window_start + 3 * fps)
            {
                if self.lookback != self.lookback_listed {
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
                        "    → 第 {last} 段（最後一段）：側錄已過 {}，節目沒回來，算結束\n",
                        self.cfg.end_cutoff.as_deref().unwrap_or("").trim()
                    ));
                }
            }
        }
        // 母帶最後一段：播完不會收黑也不會再錄 8 分鐘；結尾接著 5 秒以上片尾且 MASTER_SETTLE 無新母帶才結算
        if let (true, Some(last)) = (masters, self.titles.keys().max().copied()) {
            let all = master_files(Path::new(&self.cfg.watch_dir), self.cfg.date_tag.trim());
            let all_info: Vec<(&str, Option<Duration>)> = all
                .iter()
                .map(|(name, p, _)| {
                    let age = if self.cfg.batch {
                        None
                    } else {
                        std::fs::metadata(p)
                            .and_then(|m| m.modified())
                            .ok()
                            .and_then(|t| t.elapsed().ok())
                    };
                    (name.as_str(), age)
                })
                .collect();
            let scanned_names: Vec<&str> = self.scanned.iter().map(|s| s.name.as_str()).collect();
            let settled = master_final_settled(&all_info, &scanned_names, self.cfg.batch);
            if let Some(seg) = segs
                .iter_mut()
                .find(|s| s.n == last && s.start_ok && !s.end_ok)
            {
                if master_tail_nonprogram(&frames, seg.end()) {
                    if settled {
                        seg.end_ok = true;
                        log.push_str(&format!(
                            "    → 第 {last} 段（最後一段）：母帶結尾接著片尾、{} 分鐘沒有新的母帶，算結束\n",
                            MASTER_SETTLE.as_secs() / 60
                        ));
                    } else {
                        self.dirty = true;
                        log.push_str(&format!(
                            "    → 第 {last} 段（最後一段）：母帶結尾接著片尾，再等 {} 分鐘看還有沒有後半段\n",
                            MASTER_SETTLE.as_secs() / 60
                        ));
                    }
                }
            }
        }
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
        let mut override_applied: HashSet<usize> = HashSet::new();
        if !self.last_overrides.is_empty() {
            let geo_logs = overrides::apply_segment_geometry_overrides(
                &mut segs,
                frames.len(),
                &self.last_overrides,
            );
            for line in geo_logs {
                log.push_str(&format!("  {line}\n"));
            }
            for sp in &self.last_overrides.splits {
                override_applied.insert(sp.segment);
                override_applied.insert(sp.segment + 1);
            }
            for (k, seg_ov) in &self.last_overrides.segments {
                if seg_ov.rec_ranges.is_some() {
                    if let Ok(n) = k.parse::<usize>() {
                        override_applied.insert(n);
                    }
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
        let mut held_segs: HashSet<usize> = HashSet::new();
        let mut ai_records: HashMap<usize, Vec<AuditAiDecision>> = HashMap::new();
        if self.ai.is_some() || self.local_ai.is_some() {
            let mut local_asked = 0usize;
            let mut cloud_asked = 0usize;
            let mut transient_fails: HashMap<usize, usize> = HashMap::new();
            let t_ai = (now_ms(), Instant::now());
            for (seg, masks) in planned.iter_mut().filter(|(s, _)| s.complete()) {
                if self.shared.stopped() {
                    break;
                }
                // AI 接上一段後，新的相鄰鏡頭／空檔要再問，一直問到遮罩不再變（11/06 第 1 段 12:47）
                let mut seen: HashSet<(usize, usize, u8)> = HashSet::new();
                let mut rejected_blur: Vec<(usize, usize, Layout, usize)> = Vec::new();
                for _round in 0..20 {
                    if self.shared.stopped() {
                        break;
                    }
                    let key = |c: &plan::AiCandidate| (c.start, c.end, c.kind as u8);
                    let mut cands: Vec<plan::AiCandidate> =
                        plan::ai_candidates(&frames, &self.stills, seg, masks)
                            .into_iter()
                            .filter(|c| !seen.contains(&key(c)))
                            .collect();
                    for p in plan::scene_peek_candidates(
                        &frames,
                        &self.stills,
                        seg,
                        masks,
                        &rejected_blur,
                    ) {
                        if !seen.contains(&key(&p))
                            && !cands.iter().any(|c| {
                                c.kind == plan::AiKind::Scene && p.start < c.end && p.end > c.start
                            })
                        {
                            cands.push(p);
                        }
                    }
                    if cands.is_empty() {
                        break;
                    }
                    seen.extend(cands.iter().map(key));
                    let before = masks.iter().map(|m| (m.start, m.end)).collect::<Vec<_>>();
                    let rejected_before = rejected_blur.len();
                    let studio = seg
                        .pieces
                        .first()
                        .map(|p| p.0 + (1.5 * FPS) as usize)
                        .filter(|&idx| {
                            frames
                                .get(idx)
                                .is_some_and(|f| f.program && f.layout == Layout::Full)
                        });
                    let answers = self.ai_decide_many(&files, &cands, studio);
                    for (c, a) in cands.iter().zip(answers) {
                        let (same, note, source) = match a {
                            Ok(x) => x,
                            Err(e) => {
                                if gemini::is_transient_error(&e) {
                                    *transient_fails.entry(seg.n).or_default() += 1;
                                }
                                let kind = match c.kind {
                                    plan::AiKind::Gap => "空檔",
                                    plan::AiKind::Weak => "灰色地帶",
                                    plan::AiKind::Scene => "相鄰鏡頭",
                                };
                                if self.ai.is_none() && e.starts_with("本機 AI 不確定") {
                                    log.push_str(&format!(
                                        "  AI：第 {} 段 側錄 {} – {}（{kind}）→ {e}（不遮）\n",
                                        seg.n,
                                        tc(secs(c.start)),
                                        tc(secs(c.end))
                                    ));
                                    let out_s = out_time(&seg.pieces, c.start);
                                    let out_e = out_time(&seg.pieces, c.end);
                                    let still_name = c
                                        .stills
                                        .first()
                                        .and_then(|&k| self.stills.stills.get(k))
                                        .map(|s| s.name.clone())
                                        .unwrap_or_default();
                                    ai_records.entry(seg.n).or_default().push(AuditAiDecision {
                                        start_sec: out_s,
                                        end_sec: out_e,
                                        start_tc: tc(out_s),
                                        end_tc: tc(out_e),
                                        kind: kind.to_string(),
                                        accepted: false,
                                        still_name,
                                        note: e.clone(),
                                    });
                                } else {
                                    log.push_str(&format!(
                                        "  ★ AI 補判失敗（第 {} 段 側錄 {}）：{e}\n",
                                        seg.n,
                                        tc(secs(c.start))
                                    ));
                                }
                                continue;
                            }
                        };
                        match source {
                            AiSource::Cached => {}
                            AiSource::Local => local_asked += 1,
                            AiSource::Cloud => cloud_asked += 1,
                        }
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
                        let out_s = out_time(&seg.pieces, c.start);
                        let out_e = out_time(&seg.pieces, c.end);
                        let still_name = c
                            .stills
                            .first()
                            .and_then(|&k| self.stills.stills.get(k))
                            .map(|s| s.name.clone())
                            .unwrap_or_default();
                        ai_records.entry(seg.n).or_default().push(AuditAiDecision {
                            start_sec: out_s,
                            end_sec: out_e,
                            start_tc: tc(out_s),
                            end_tc: tc(out_e),
                            kind: kind.to_string(),
                            accepted: same,
                            still_name,
                            note: note.clone(),
                        });
                        if same {
                            plan::apply_ai(&frames, masks, c);
                        } else if c.kind == plan::AiKind::Scene
                            && !note.contains("攝影棚")
                            && !note.contains("圖卡")
                            && !note.contains("不同來源")
                        {
                            if let Some(&st) = c.stills.first() {
                                rejected_blur.push((c.start, c.end, c.layout, st));
                            }
                        }
                    }
                    if masks.iter().map(|m| (m.start, m.end)).collect::<Vec<_>>() == before
                        && rejected_blur.len() == rejected_before
                    {
                        break;
                    }
                }
                // AI 延伸後前後兩段遮罩間若只剩 ≤ MICRO_GAP_SECS 的短縫（轉場／甩鏡閃現），順手補起來
                *masks = plan::fill_micro_gaps(&frames, masks);
            }
            if local_asked > 0 || cloud_asked > 0 {
                self.shared.stages.lock().unwrap().push(StageInfo {
                    name: format!("AI 補判（本機 {local_asked} 處、雲端 {cloud_asked} 處）"),
                    started: t_ai.0,
                    secs: t_ai.1.elapsed().as_secs_f64(),
                });
            }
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
        let mut effective_stills = self.stills.clone();
        let mut manual_out: HashMap<usize, Vec<Vec<(f64, f64, String)>>> = HashMap::new();
        for (seg, masks) in planned.iter_mut().filter(|(s, _)| s.complete()) {
            let specs = self.last_manual.get(&seg.n).cloned().unwrap_or_default();
            let mut per = Vec::new();
            for spec in &specs {
                let wanted_paths = spec.paths();
                let mut chosen = Vec::new();
                for p in &wanted_paths {
                    match resolve_manual_still_indices(
                        &mut effective_stills,
                        &mut self.manual_still_layouts,
                        p,
                    ) {
                        Ok(found) => chosen.extend(found),
                        Err(e) => {
                            log.push_str(&format!("  ★ 第 {} 段手動遮罩：{e}，不用這張\n", seg.n))
                        }
                    }
                }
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
                let mut ranges = clip_to_pieces(&seg.pieces, &ranges);
                // 使用者明確指定了圖，但全部都讀不到時，不可默默退回自動亂挑靜圖資料夾的別張圖
                if !wanted_paths.is_empty() && chosen.is_empty() {
                    for (a, b) in ranges {
                        log.push_str(&format!(
                            "  ★ 第 {} 段手動遮罩：成品 {} – {} 指定的圖都讀不到，先不遮（請重新選圖）\n",
                            seg.n,
                            tc(out_time(&seg.pieces, a)),
                            tc(out_time(&seg.pieces, b))
                        ));
                        shown.push((
                            out_time(&seg.pieces, a),
                            out_time(&seg.pieces, b),
                            String::new(),
                        ));
                    }
                    per.push(shown);
                    continue;
                }
                if spec.skip_studio {
                    let studio = seg
                        .pieces
                        .first()
                        .map(|p| p.0 + (1.5 * FPS) as usize)
                        .filter(|&idx| {
                            frames
                                .get(idx)
                                .is_some_and(|f| f.program && f.layout == Layout::Full)
                        });
                    let mut keep: Vec<(usize, usize)> = Vec::new();
                    for (a, b) in ranges {
                        let shots = plan::manual_shots(&frames, a, b);
                        let verdicts = self.ai_classify_shots(
                            &files,
                            &shots,
                            studio,
                            &effective_stills,
                            &chosen,
                        );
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
                    let parts =
                        plan::manual_plan(&frames, &effective_stills, seg, a, b, &chosen, masks);
                    for &(s, e, k, _) in &parts {
                        if k.is_none() {
                            log.push_str(&format!(
                                "  ★ 第 {} 段手動遮罩：成品 {} – {} 沒選這種版型的靜圖、畫面也沒有夠像的，不遮（請選靜圖）\n",
                                seg.n,
                                tc(out_time(&seg.pieces, s)),
                                tc(out_time(&seg.pieces, e))
                            ));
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
                        let st = &effective_stills.stills[k];
                        let pool = plan::manual_rotate_pool(&effective_stills, &chosen, st.layout);
                        let rotate_secs = self.cfg.rotate_secs.unwrap_or(0.0);
                        let rotating = pool.len() >= 2 && rotate_secs > 0.0;
                        let first_name = pool
                            .first()
                            .map(|&i| effective_stills.stills[i].name.as_str())
                            .unwrap_or(st.name.as_str());
                        plan::apply_manual_pool(masks, s, e, k, st.layout, pool.clone());
                        let warn = if guess {
                            "｜不太像，請確認"
                        } else {
                            ""
                        };
                        let label = if rotating {
                            format!("輪播 {} 張：{} 等", pool.len(), first_name)
                        } else {
                            format!("{}{warn}", st.name)
                        };
                        log.push_str(&format!(
                            "  {}第 {} 段手動遮罩：成品 {} – {}（側錄 {} – {}）{}用 {}\n",
                            if guess && !rotating { "★ " } else { "" },
                            seg.n,
                            tc(out_time(&seg.pieces, s)),
                            tc(out_time(&seg.pieces, e)),
                            tc(secs(s)),
                            tc(secs(e)),
                            st.layout.zh(),
                            label
                        ));
                        shown.push((out_time(&seg.pieces, s), out_time(&seg.pieces, e), label));
                    }
                }
                per.push(shown);
            }
            manual_out.insert(seg.n, per);
        }

        // AI 遮罩覆寫檔（.autocut\mask_overrides.json）：在自動＋手動遮罩之後套用，保證最高優先權
        let mut cleared_by_override: HashMap<usize, Vec<MaskSeg>> = HashMap::new();
        for (seg, masks) in planned.iter_mut().filter(|(s, _)| s.complete()) {
            let Some(ov) = self.last_overrides.segment(seg.n) else {
                continue;
            };
            override_applied.insert(seg.n);
            let mut pre_masks = masks.clone();
            let lines = overrides::apply_segment_override(masks, &seg.pieces, ov, |spec, hint| {
                resolve_override_still(
                    &mut effective_stills,
                    &mut self.manual_still_layouts,
                    spec,
                    hint,
                )
            });
            let kept_ranges: Vec<(usize, usize)> = masks.iter().map(|m| (m.start, m.end)).collect();
            overrides::subtract_ranges(&mut pre_masks, &kept_ranges);
            if !pre_masks.is_empty() {
                cleared_by_override.insert(seg.n, pre_masks);
            }
            for line in lines {
                log.push_str(&format!("  第 {} 段 {line}\n", seg.n));
            }
        }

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
            let job = (seg.complete() && wanted(n))
                .then(|| self.job(seg, masks, &effective_stills, &files, &ocr));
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
        // 完整、還沒出過或判斷結果變了的段送出片（同一個指紋只自動重出一次）；手動重出（pending_renders）一定用本次最新 job 送出
        let forced_renders = self.shared.take_pending_renders();
        let mut to_send = Vec::new();
        let check_all;
        {
            let mut renders = self.shared.renders.lock().unwrap();
            let mut dispatched_forced = HashSet::new();
            for p in &plan_segs {
                let forced = forced_renders.contains(&p.n);
                let Some(job) = &p.job else {
                    if forced && matches!(renders.get(&p.n), Some(Render::Queued)) {
                        renders.remove(&p.n);
                    }
                    continue;
                };
                if forced {
                    dispatched_forced.insert(p.n);
                    renders.insert(p.n, Render::Queued);
                    to_send.push(job.clone());
                    continue;
                }
                if held_segs.contains(&p.n) {
                    continue;
                }
                let done_fp = match renders.get(&p.n) {
                    Some(Render::Done { fingerprint, .. }) => Some(fingerprint.clone()),
                    Some(_) => continue,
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
                    if !self.rerendered.insert((p.n, job.fingerprint.clone())) {
                        renders.insert(p.n, done(fp));
                        continue;
                    }
                    self.log(format!("第 {} 段的靜圖或判斷結果改了，自動重新出片", p.n));
                }
                renders.insert(p.n, Render::Queued);
                to_send.push(job.clone());
            }
            for n in forced_renders {
                if !dispatched_forced.contains(&n)
                    && matches!(renders.get(&n), Some(Render::Queued))
                {
                    renders.remove(&n);
                }
            }
            check_all = should_check_all(&plan_segs, &renders, to_send.is_empty());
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
                let _ = tx.send(Job::Segment(Box::new(job)));
            }
            if check_all {
                let _ = tx.send(Job::CheckAll);
            }
        }
        for n in ns {
            self.shared.queue_chain(n, false);
        }

        let mut r = self.stills.report();
        r.push_str(&format!("\n== 文稿：{} 段 ==\n", self.titles.len()));
        for (n, l) in &self.titles {
            r.push_str(&format!("  第 {n} 段：{} 行標題\n", l.len()));
        }
        r.push_str(&log);
        let mut segs_report = plan::report_segments(
            &planned,
            &effective_stills,
            self.cfg.rotate_secs.unwrap_or(0.0),
        );
        if let Some(n) = seeking {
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
        self.write_audit_and_rerender_cfg(
            &planned,
            &effective_stills,
            &files,
            &ai_records,
            &override_applied,
            &cleared_by_override,
        );
        self.shared.publish(&self.app);
    }

    fn write_audit_and_rerender_cfg(
        &self,
        planned: &[(Segment, Vec<MaskSeg>)],
        stills: &StillSet,
        files: &[(PathBuf, f64, f64)],
        ai_records: &HashMap<usize, Vec<AuditAiDecision>>,
        override_applied: &HashSet<usize>,
        cleared_by_override: &HashMap<usize, Vec<MaskSeg>>,
    ) {
        let overrides_path = self.overrides_path();
        let rerender_cfg_path = self.work.join("rerender_cfg.json");
        let titles_txt_path = self.work.join("rerender_titles.txt");
        let titles_for_cfg = if matches!(self.cfg.titles, TitlesSource::Text(_)) {
            let text = self.shared.titles_text.lock().unwrap().clone();
            if std::fs::write(&titles_txt_path, text).is_ok() {
                Some(titles_txt_path.as_path())
            } else {
                None
            }
        } else {
            None
        };
        let sanitized = build_sanitized_rerender_cfg(
            &self.cfg,
            titles_for_cfg,
            self.shared.chains.lock().unwrap().clone(),
            self.last_bars.clone(),
            self.last_manual.clone(),
        );
        if let Ok(json) = serde_json::to_string_pretty(&sanitized) {
            if let Err(e) = write_json_atomic(&rerender_cfg_path, &json) {
                self.log(format!("★ 寫入 rerender_cfg.json 失敗：{e}"));
            }
        }
        let audit_stills: Vec<AuditStill> = stills
            .stills
            .iter()
            .enumerate()
            .map(|(index, s)| {
                let prefix_hint = (!s.derived() && s.segment.is_none())
                    .then(|| segment_hint_of_name(&s.name).map(|h| h.summary()))
                    .flatten();
                AuditStill {
                    index,
                    name: s.name.clone(),
                    path: s.path.clone(),
                    segment: s.segment,
                    prefix_hint,
                    layout: s.layout.into(),
                    has_template: s.template.is_some(),
                    generic_template: s.template.is_some_and(|t| stills.templates[t].generic),
                    pillarbox: s.content_x,
                    non_1080p: s.non_1080p,
                    derived: s.derived(),
                }
            })
            .collect();
        let audit_segments: Vec<AuditSegment> = planned
            .iter()
            .map(|(seg, masks)| {
                let mut acc = 0.0;
                let mut pieces = Vec::new();
                for &(s, e) in &seg.pieces {
                    let dur = secs(e.saturating_sub(s));
                    let matched_file = files.iter().rev().find(|(_, fs, _)| *fs <= secs(s) + 1e-6);
                    let file = matched_file
                        .and_then(|(p, _, _)| p.file_name())
                        .and_then(|n| n.to_str())
                        .unwrap_or("")
                        .to_string();
                    let file_path = matched_file
                        .map(|(p, _, _)| p.display().to_string())
                        .unwrap_or_default();
                    let file_offset_sec = matched_file
                        .map(|(_, fs, _)| (secs(s) - *fs).max(0.0))
                        .unwrap_or(0.0);
                    pieces.push(AuditPiece {
                        file,
                        file_path,
                        file_offset_sec,
                        rec_start_sec: secs(s),
                        rec_end_sec: secs(e),
                        out_start_sec: acc,
                        out_end_sec: acc + dur,
                    });
                    acc += dur;
                }
                let to_audit_mask = |m: &MaskSeg| {
                    let out_s = out_time(&seg.pieces, m.start);
                    let out_e = out_time(&seg.pieces, m.end);
                    let (still_name, still_path) = stills
                        .stills
                        .get(m.still)
                        .map(|s| (s.name.clone(), s.path.clone()))
                        .unwrap_or_default();
                    let source = if let Some(note) = m.note {
                        note.to_string()
                    } else if m.ai {
                        "AI 補判".to_string()
                    } else if m.by_label {
                        "來源字".to_string()
                    } else {
                        "畫面相似".to_string()
                    };
                    AuditMask {
                        start_sec: out_s,
                        end_sec: out_e,
                        start_tc: tc(out_s),
                        end_tc: tc(out_e),
                        rec_start_sec: secs(m.start),
                        rec_end_sec: secs(m.end),
                        layout: m.layout.into(),
                        still_name,
                        still_path,
                        source,
                    }
                };
                let audit_masks: Vec<AuditMask> = masks.iter().map(to_audit_mask).collect();
                let cleared_masks: Vec<AuditMask> = cleared_by_override
                    .get(&seg.n)
                    .map(|ms| ms.iter().map(to_audit_mask).collect())
                    .unwrap_or_default();
                let state = if !seg.start_ok {
                    "incomplete"
                } else if seg.complete() {
                    "complete"
                } else {
                    "recording"
                };
                AuditSegment {
                    n: seg.n,
                    state: state.to_string(),
                    output_mp4: Path::new(&self.cfg.output_dir)
                        .join(format!("第{}段.mp4", seg.n))
                        .display()
                        .to_string(),
                    duration_sec: seg.duration(),
                    rec_start_sec: Some(secs(seg.start())),
                    rec_end_sec: seg.end_ok.then_some(secs(seg.end())),
                    pieces,
                    masks: audit_masks,
                    cleared_masks,
                    ai_decisions: ai_records.get(&seg.n).cloned().unwrap_or_default(),
                    override_applied: override_applied.contains(&seg.n),
                }
            })
            .collect();
        let manifest = AuditManifest {
            schema_version: AUDIT_SCHEMA_VERSION,
            output_dir: self.cfg.output_dir.clone(),
            stills_dir: self.cfg.stills_dir.clone(),
            watch_dir: self.cfg.watch_dir.clone(),
            overrides_path: overrides_path.display().to_string(),
            rerender_cfg_path: rerender_cfg_path.display().to_string(),
            fps: FPS,
            stills: audit_stills,
            segments: audit_segments,
        };
        if let Ok(json) = serde_json::to_string_pretty(&manifest) {
            if let Err(e) = write_json_atomic(&self.work.join(AUDIT_FILE), &json) {
                self.log(format!("★ 寫入 audit.json 失敗：{e}"));
            }
        }
        super::lock::write_last_autocut(&self.cfg, !self.cfg.batch);
    }

    pub(super) fn write_report(&self) {
        self.shared.write_report_file(&self.cfg.output_dir);
    }
}
