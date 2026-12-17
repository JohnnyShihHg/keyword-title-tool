//! 逐檔掃描、Windows 繁中標題條 OCR 與側錄接縫聲音／畫面比對。

use super::mxf_cache::is_master;
use super::watcher::Watcher;
use super::OCR_THREADS;
use crate::video::{collect_tail, command};
use keyword_title_core::autocut::seam::{self, Seam};
use keyword_title_core::autocut::{
    cache, frame, image, scan_filter, secs, tc, FrameInfo, CANVAS_BYTES,
};
use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::mpsc;

pub(super) struct Scanned {
    pub(super) name: String,
    pub(super) path: PathBuf,
    pub(super) size: u64,
    pub(super) frames: Vec<FrameInfo>,
    pub(super) ocr: BTreeMap<usize, String>,
}

impl Watcher {
    fn cache_paths(&self, name: &str) -> (PathBuf, PathBuf) {
        (
            self.work.join(format!("{name}.cache")),
            self.work.join(format!("{name}.ocr.tsv")),
        )
    }

    pub(super) fn scan(&mut self, name: &str, path: &Path, size: u64) -> Result<Scanned, String> {
        let (cache_path, ocr_path) = self.cache_paths(name);
        let ocr_cached = std::fs::read_to_string(&ocr_path)
            .ok()
            .map(|s| cache::decode_ocr(&s));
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
            .args(["-filter_complex", &scan_filter(ocr_dir.is_some())])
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
        let err_tail = collect_tail(child.stderr.take().unwrap());
        *self.shared.scan_child.lock().unwrap() = Some(child);
        let threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        let batch = threads * 8;
        let mut frames: Vec<FrameInfo> = Vec::new();
        // 檔與檔交界的第一格沒有前一格可比，cut_diff 記 0
        let mut prev: Option<image::GrayImage> = None;
        let stills = &self.stills;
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

    pub(super) fn seam(&mut self, i: usize) -> Option<Seam> {
        let (a, b) = (&self.scanned[i], &self.scanned[i + 1]);
        // 播出母帶（.mxf）是 EDIUS 匯出的獨立段落，直接視為乾淨接縫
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
            let n = seam::VIDEO_ONLY_MAX;
            if let (Ok(t), Ok(h)) = (
                seam_frames(&self.ffmpeg, &a.path, true, n),
                seam_frames(&self.ffmpeg, &b.path, false, n),
            ) {
                if let Some(k) = seam::video_only_overlap(&t, &h) {
                    self.log(format!(
                        "接縫 {} → {}：開頭沒聲音，畫面看出重複了前一檔最後 {k} 格（{:.2} 秒），拿掉",
                        a.name,
                        b.name,
                        secs(k)
                    ));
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

    pub(super) fn seam_report(&self, seams: &[Option<Seam>]) -> String {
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
}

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

fn seam_frames(ffmpeg: &Path, path: &Path, tail: bool, n: usize) -> Result<Vec<Vec<u8>>, String> {
    const SZ: usize = 64 * 36;
    let mut cmd = command(ffmpeg);
    cmd.args(["-hide_banner", "-loglevel", "error"]);
    if tail {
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

pub(super) fn load_seams(path: &Path) -> HashMap<String, Seam> {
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
