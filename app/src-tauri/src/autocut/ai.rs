//! AI 補判（空檔／灰色地帶／相鄰鏡頭）與手動遮罩「跳過棚內」鏡頭分類、截圖。

use super::gemini;
use super::watcher::Watcher;
use crate::video::command;
use keyword_title_core::autocut::plan;
use keyword_title_core::autocut::stills::StillSet;
use keyword_title_core::autocut::{secs, Layout, BAND, BOX};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;

/// 同時問 AI 幾個地方
const AI_THREADS: usize = 4;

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

impl Watcher {
    pub(super) fn ai_decide_many(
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
                    save_ai_cache(&mut self.ai_cache, &self.work, keys[i].clone(), *same, note);
                }
                out[i] = Some(r.map(|(s, n)| (s, n, true)));
            }
        }
        out.into_iter()
            .map(|r| r.unwrap_or_else(|| Err("沒有結果".into())))
            .collect()
    }

    /// 手動遮罩「跳過棚內」：先沿用之前相鄰鏡頭答案（只沿用同一場），其餘 8 個一題問 AI，
    /// 有選靜圖但判成 ours 時再以 compare_scene/compare_box 複檢一次（11/07 綜藝粉紅佈景案例）
    pub(super) fn ai_classify_shots(
        &mut self,
        files: &[(PathBuf, f64, f64)],
        shots: &[(usize, usize, Layout)],
        studio: Option<usize>,
        refs: &[usize],
    ) -> Vec<(Option<bool>, String)> {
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
                    let dual = layout == Layout::Dual;
                    let ids: Vec<usize> = todo
                        .iter()
                        .copied()
                        .filter(|&i| shots[i].2 == layout)
                        .collect();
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
                            gemini::still_for_layout(&self.stills.stills[k], dual).ok()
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
    let same = if whole {
        !ans.same.is_empty() && yes == ans.same.len() && !blocked
    } else {
        !ans.reference.trim().is_empty() && yes * 2 > ans.same.len().max(1)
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
