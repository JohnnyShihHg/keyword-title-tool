//! 逐檔掃描、Windows 繁中標題條 OCR 與側錄接縫聲音／畫面比對。

use super::mxf_cache::is_master;
use super::watcher::Watcher;
#[cfg(any(windows, test))]
use super::OCR_THREADS;
use crate::video::{collect_tail, command};
use keyword_title_core::autocut::seam::{self, Seam};
#[cfg(any(windows, test))]
use keyword_title_core::autocut::OCR_BOX;
use keyword_title_core::autocut::{
    cache, frame, image, scan_filter, secs, tc, FrameInfo, CANVAS_BYTES,
};
use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::AtomicBool;
#[cfg(any(windows, test))]
use std::sync::atomic::Ordering;
use std::sync::mpsc;
#[cfg(any(windows, test))]
use std::sync::Mutex;

/// 單張標題條 BGRA 原始影像大小（1480×90×4 = 532,800 bytes）
#[cfg(any(windows, test))]
const OCR_FRAME_BYTES: usize = OCR_BOX.2 as usize * OCR_BOX.3 as usize * 4;
/// OCR 串流通道容量：每條 worker 預留 2 格，兼顧平行吞吐與記憶體上限（約 6.4 MB）
#[cfg(any(windows, test))]
const OCR_CHANNEL_CAP: usize = OCR_THREADS * 2;
/// Windows 命名管道輸入緩衝區大小（約 4 張標題條），避免 ffmpeg 寫端短暫阻塞
#[cfg(windows)]
const PIPE_BUFFER_BYTES: u32 = (OCR_FRAME_BYTES * 4) as u32;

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

    pub(super) fn scan(
        &mut self,
        name: &str,
        path: &Path,
        size: u64,
    ) -> Result<(Scanned, bool), String> {
        let (cache_path, ocr_path) = self.cache_paths(name);
        let ocr_cached = std::fs::read_to_string(&ocr_path)
            .ok()
            .map(|s| cache::decode_ocr(&s));
        if let (Ok(b), Some(ocr)) = (std::fs::read(&cache_path), ocr_cached.as_ref()) {
            match cache::decode(&b, size, &self.signature) {
                Ok(frames) => {
                    self.log(format!("{name}：沿用掃描快取（{} 格）", frames.len()));
                    return Ok((
                        Scanned {
                            name: name.into(),
                            path: path.into(),
                            size,
                            frames,
                            ocr: ocr.clone(),
                        },
                        true,
                    ));
                }
                Err(why) => self.log(format!("{name}：快取不能沿用（{why}），重新掃描")),
            }
        }
        let want_ocr = ocr_cached.is_none();
        let (frames, ocr_new) = self.shared.stage(&self.app, &format!("掃描 {name}"), || {
            self.analyze(path, want_ocr)
        })?;
        if self.shared.stopped() {
            return Err("已停止".into());
        }
        let ocr = match ocr_cached {
            Some(o) => o,
            None => {
                let ocr = ocr_new.unwrap_or_default();
                std::fs::write(&ocr_path, cache::encode_ocr(&ocr))
                    .map_err(|e| format!("寫不進 OCR 結果：{e}"))?;
                ocr
            }
        };
        std::fs::write(
            &cache_path,
            cache::encode(size, &self.signature, self.stills.stills.len(), &frames),
        )
        .map_err(|e| format!("寫不進掃描快取：{e}"))?;
        Ok((
            Scanned {
                name: name.into(),
                path: path.into(),
                size,
                frames,
                ocr,
            },
            false,
        ))
    }

    /// 解碼一個側錄檔、逐格判斷；`want_ocr` 為 true 時透過記憶體管道同步每 2 秒辨識標題條，不落盤 PNG
    fn analyze(
        &self,
        path: &Path,
        want_ocr: bool,
    ) -> Result<(Vec<FrameInfo>, Option<BTreeMap<usize, String>>), String> {
        #[cfg(not(windows))]
        if want_ocr {
            ocr::Engine::new()?;
        }

        #[cfg(windows)]
        let ocr_pipe = if want_ocr {
            Some(pipe::NamedPipe::create(PIPE_BUFFER_BYTES)?)
        } else {
            None
        };

        let mut cmd = command(&self.ffmpeg);
        cmd.args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-threads",
            "0",
            "-i",
        ])
        .arg(path)
        .args(["-filter_complex", &scan_filter(want_ocr)])
        .args([
            "-map", "[out]", "-an", "-f", "rawvideo", "-pix_fmt", "rgb24", "-",
        ]);
        #[cfg(windows)]
        if let Some(p) = ocr_pipe.as_ref() {
            cmd.args(["-map", "[ocr]", "-an", "-f", "rawvideo", "-pix_fmt", "bgra"])
                .arg(p.path());
        }
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("無法執行 ffmpeg：{e}"))?;
        let mut out = child.stdout.take().unwrap();
        let err_tail = collect_tail(child.stderr.take().unwrap());
        {
            let mut slot = self.shared.scan_child.lock().unwrap();
            if self.shared.stopped() {
                let _ = child.kill();
                let _ = child.wait();
                return Err("已停止".into());
            }
            *slot = Some(child);
        }

        let threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        let batch = threads * 8;
        let mut frames: Vec<FrameInfo> = Vec::new();
        // 檔與檔交界的第一格沒有前一格可比，cut_diff 記 0
        let mut prev: Option<image::GrayImage> = None;
        let stills = &self.stills;
        let (out_tx, out_rx) = mpsc::sync_channel::<Vec<Vec<u8>>>(2);

        #[cfg(windows)]
        let out_eof_event = pipe::WinEvent::new_manual(false)?;
        #[cfg(windows)]
        let out_eof_ref = &out_eof_event;

        let ocr_abort = AtomicBool::new(false);
        let ocr_abort_ref = &ocr_abort;

        let (pipe_res, ocr_res) = std::thread::scope(|sc| {
            let _out_reader = sc.spawn(move || {
                loop {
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
                    if out_tx.send(bufs).is_err() || eof {
                        break;
                    }
                }
                #[cfg(windows)]
                out_eof_ref.signal();
            });

            #[cfg(windows)]
            let (pipe_handle, ocr_handle) = if let Some(p) = ocr_pipe {
                let (ocr_tx, ocr_rx) = mpsc::sync_channel::<(usize, Vec<u8>)>(OCR_CHANNEL_CAP);
                let ocr_h = sc.spawn(move || run_ocr_stream(ocr_rx, ocr_abort_ref));
                let pipe_h = sc.spawn(move || -> Result<(), String> {
                    let stop_pred =
                        || self.shared.stopped() || ocr_abort_ref.load(Ordering::Acquire);
                    if p.connect(&stop_pred, out_eof_ref)? == pipe::ConnectOutcome::Connected {
                        let mut idx = 0usize;
                        loop {
                            if stop_pred() {
                                break;
                            }
                            let mut buf = vec![0u8; OCR_FRAME_BYTES];
                            match p.read_exact_frame(&mut buf, &stop_pred)? {
                                pipe::FrameRead::Full => {
                                    if ocr_tx.send((idx, buf)).is_err() {
                                        break;
                                    }
                                    idx += 1;
                                }
                                pipe::FrameRead::Eof | pipe::FrameRead::Aborted => break,
                            }
                        }
                    }
                    Ok(())
                });
                (Some(pipe_h), Some(ocr_h))
            } else {
                (None, None)
            };

            #[cfg(not(windows))]
            let (pipe_handle, ocr_handle): (
                Option<std::thread::ScopedJoinHandle<'_, Result<(), String>>>,
                Option<std::thread::ScopedJoinHandle<'_, Result<BTreeMap<usize, String>, String>>>,
            ) = {
                let _ = ocr_abort_ref;
                (None, None)
            };

            for bufs in out_rx {
                if self.shared.stopped() {
                    break;
                }
                let chunk = bufs.len().div_ceil(threads);
                let results: Vec<(FrameInfo, image::GrayImage)> = std::thread::scope(|fsc| {
                    let hs: Vec<_> = bufs
                        .chunks(chunk)
                        .map(|part| {
                            fsc.spawn(|| {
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

            let p_res = pipe_handle
                .map(|h| {
                    h.join()
                        .unwrap_or_else(|_| Err("OCR 管道讀取執行緒當掉".into()))
                })
                .transpose();
            let o_res = ocr_handle
                .map(|h| h.join().unwrap_or_else(|_| Err("OCR 執行緒當掉".into())))
                .transpose();
            (p_res, o_res)
        });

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
        pipe_res?;
        let ocr = ocr_res?;
        Ok((frames, ocr))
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

#[cfg(windows)]
fn run_ocr_stream(
    rx: mpsc::Receiver<(usize, Vec<u8>)>,
    abort: &AtomicBool,
) -> Result<BTreeMap<usize, String>, String> {
    run_ocr_workers(rx, OCR_THREADS, abort, || {
        let engine = ocr::Engine::new()?;
        Ok(move |bgra: &[u8]| engine.recognize_bgra(bgra, OCR_BOX.2, OCR_BOX.3))
    })
}

#[cfg(any(windows, test))]
fn run_ocr_workers<R, F>(
    rx: mpsc::Receiver<(usize, Vec<u8>)>,
    threads: usize,
    abort: &AtomicBool,
    make_worker: F,
) -> Result<BTreeMap<usize, String>, String>
where
    F: Fn() -> Result<R, String> + Sync,
    R: FnMut(&[u8]) -> Result<String, String>,
{
    let workers = threads.max(1);
    let rx = Mutex::new(rx);
    let parts: Vec<Result<Vec<(usize, String)>, String>> = std::thread::scope(|sc| {
        let hs: Vec<_> = (0..workers)
            .map(|_| {
                sc.spawn(|| {
                    let mut recognizer: Option<R> = None;
                    let mut local = Vec::new();
                    loop {
                        if abort.load(Ordering::Acquire) {
                            break;
                        }
                        let item = match rx.lock().unwrap().recv() {
                            Ok(item) => item,
                            Err(_) => break,
                        };
                        if abort.load(Ordering::Acquire) {
                            break;
                        }
                        let rec = match recognizer.as_mut() {
                            Some(r) => r,
                            None => match make_worker() {
                                Ok(r) => recognizer.insert(r),
                                Err(e) => {
                                    abort.store(true, Ordering::Release);
                                    return Err(e);
                                }
                            },
                        };
                        match rec(&item.1) {
                            Ok(text) => local.push((item.0, text)),
                            Err(e) => {
                                abort.store(true, Ordering::Release);
                                return Err(e);
                            }
                        }
                    }
                    Ok(local)
                })
            })
            .collect();
        hs.into_iter()
            .map(|h| h.join().unwrap_or_else(|_| Err("OCR 執行緒當掉".into())))
            .collect()
    });
    drop(rx);
    let mut out = BTreeMap::new();
    for p in parts {
        out.extend(p?);
    }
    Ok(out)
}

#[cfg(windows)]
mod pipe {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicU64, Ordering};

    type Handle = *mut c_void;
    const INVALID_HANDLE_VALUE: Handle = (-1isize) as Handle;

    const PIPE_ACCESS_INBOUND: u32 = 0x0000_0001;
    const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
    const PIPE_TYPE_BYTE: u32 = 0x0000_0000;
    const PIPE_READMODE_BYTE: u32 = 0x0000_0000;
    const PIPE_WAIT: u32 = 0x0000_0000;

    const ERROR_BROKEN_PIPE: u32 = 109;
    const ERROR_NO_DATA: u32 = 232;
    const ERROR_PIPE_NOT_CONNECTED: u32 = 233;
    const ERROR_PIPE_CONNECTED: u32 = 535;
    const ERROR_OPERATION_ABORTED: u32 = 995;
    const ERROR_IO_PENDING: u32 = 997;

    const WAIT_OBJECT_0: u32 = 0;
    const WAIT_TIMEOUT: u32 = 0x0000_0102;

    /// 命名管道等待連線／讀取時輪詢停止旗標的間隔（毫秒）
    const PIPE_POLL_MS: u32 = 50;

    static PIPE_SEQ: AtomicU64 = AtomicU64::new(0);

    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        h_event: Handle,
    }

    impl Overlapped {
        fn with_event(h_event: Handle) -> Self {
            Self {
                internal: 0,
                internal_high: 0,
                offset: 0,
                offset_high: 0,
                h_event,
            }
        }
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateNamedPipeW(
            lp_name: *const u16,
            dw_open_mode: u32,
            dw_pipe_mode: u32,
            n_max_instances: u32,
            n_out_buffer_size: u32,
            n_in_buffer_size: u32,
            n_default_time_out: u32,
            lp_security_attributes: *mut c_void,
        ) -> Handle;
        fn ConnectNamedPipe(h_named_pipe: Handle, lp_overlapped: *mut Overlapped) -> i32;
        fn DisconnectNamedPipe(h_named_pipe: Handle) -> i32;
        fn ReadFile(
            h_file: Handle,
            lp_buffer: *mut c_void,
            n_number_of_bytes_to_read: u32,
            lp_number_of_bytes_read: *mut u32,
            lp_overlapped: *mut Overlapped,
        ) -> i32;
        fn GetOverlappedResult(
            h_file: Handle,
            lp_overlapped: *const Overlapped,
            lp_number_of_bytes_transferred: *mut u32,
            b_wait: i32,
        ) -> i32;
        fn CancelIoEx(h_file: Handle, lp_overlapped: *const Overlapped) -> i32;
        fn CreateEventW(
            lp_event_attributes: *mut c_void,
            b_manual_reset: i32,
            b_initial_state: i32,
            lp_name: *const u16,
        ) -> Handle;
        fn SetEvent(h_event: Handle) -> i32;
        fn ResetEvent(h_event: Handle) -> i32;
        fn WaitForSingleObject(h_handle: Handle, dw_milliseconds: u32) -> u32;
        fn WaitForMultipleObjects(
            n_count: u32,
            lp_handles: *const Handle,
            b_wait_all: i32,
            dw_milliseconds: u32,
        ) -> u32;
        fn CloseHandle(h_object: Handle) -> i32;
    }

    fn last_win_err() -> u32 {
        std::io::Error::last_os_error().raw_os_error().unwrap_or(0) as u32
    }

    fn cancel_overlapped(handle: Handle, ov: &Overlapped) {
        unsafe {
            CancelIoEx(handle, ov);
            let mut transferred = 0u32;
            GetOverlappedResult(handle, ov, &mut transferred, 1);
        }
    }

    struct OwnedHandle(Handle);

    unsafe impl Send for OwnedHandle {}
    unsafe impl Sync for OwnedHandle {}

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    pub struct WinEvent(OwnedHandle);

    impl WinEvent {
        pub fn new_manual(initial: bool) -> Result<Self, String> {
            let h = unsafe {
                CreateEventW(
                    std::ptr::null_mut(),
                    1,
                    i32::from(initial),
                    std::ptr::null(),
                )
            };
            if h.is_null() {
                return Err(format!("建立 Win32 事件失敗（錯誤 {}）", last_win_err()));
            }
            Ok(Self(OwnedHandle(h)))
        }

        pub fn signal(&self) {
            unsafe {
                SetEvent(self.0 .0);
            }
        }

        fn reset(&self) {
            unsafe {
                ResetEvent(self.0 .0);
            }
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    pub enum ConnectOutcome {
        Connected,
        Aborted,
        StreamEndedBeforeConnect,
    }

    #[derive(Debug, PartialEq, Eq)]
    pub enum FrameRead {
        Full,
        Eof,
        Aborted,
    }

    enum ReadOutcome {
        Bytes(usize),
        Eof,
        Aborted,
    }

    pub struct NamedPipe {
        handle: OwnedHandle,
        io_event: WinEvent,
        path: String,
    }

    impl Drop for NamedPipe {
        fn drop(&mut self) {
            unsafe {
                DisconnectNamedPipe(self.handle.0);
            }
        }
    }

    impl NamedPipe {
        pub fn create(in_buf_bytes: u32) -> Result<Self, String> {
            let seq = PIPE_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = format!(r"\\.\pipe\kwt_ocr_{}_{seq}", std::process::id());
            let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
            let h = unsafe {
                CreateNamedPipeW(
                    wide.as_ptr(),
                    PIPE_ACCESS_INBOUND | FILE_FLAG_OVERLAPPED,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                    1,
                    0,
                    in_buf_bytes,
                    0,
                    std::ptr::null_mut(),
                )
            };
            if h.is_null() || h == INVALID_HANDLE_VALUE {
                return Err(format!("建立命名管道失敗（錯誤 {}）", last_win_err()));
            }
            let handle = OwnedHandle(h);
            let io_event = WinEvent::new_manual(false)?;
            Ok(Self {
                handle,
                io_event,
                path,
            })
        }

        pub fn path(&self) -> &str {
            &self.path
        }

        pub fn connect(
            &self,
            stop: &dyn Fn() -> bool,
            abort_event: &WinEvent,
        ) -> Result<ConnectOutcome, String> {
            self.io_event.reset();
            let mut ov = Overlapped::with_event(self.io_event.0 .0);
            let ok = unsafe { ConnectNamedPipe(self.handle.0, &mut ov) };
            if ok != 0 {
                return Ok(ConnectOutcome::Connected);
            }
            let err = last_win_err();
            if err == ERROR_PIPE_CONNECTED {
                return Ok(ConnectOutcome::Connected);
            }
            if err != ERROR_IO_PENDING {
                return Err(format!("命名管道連線失敗（錯誤 {err}）"));
            }

            let handles = [self.io_event.0 .0, abort_event.0 .0];
            loop {
                if stop() {
                    cancel_overlapped(self.handle.0, &ov);
                    return Ok(ConnectOutcome::Aborted);
                }
                let w = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, PIPE_POLL_MS) };
                if w == WAIT_OBJECT_0 {
                    let mut transferred = 0u32;
                    let res =
                        unsafe { GetOverlappedResult(self.handle.0, &ov, &mut transferred, 0) };
                    if res != 0 || last_win_err() == ERROR_PIPE_CONNECTED {
                        return Ok(ConnectOutcome::Connected);
                    }
                    let e = last_win_err();
                    return Err(format!("命名管道等待連線失敗（錯誤 {e}）"));
                }
                if w == WAIT_OBJECT_0 + 1 {
                    if unsafe { WaitForSingleObject(self.io_event.0 .0, 0) } == WAIT_OBJECT_0 {
                        let mut transferred = 0u32;
                        let res =
                            unsafe { GetOverlappedResult(self.handle.0, &ov, &mut transferred, 0) };
                        if res != 0 || last_win_err() == ERROR_PIPE_CONNECTED {
                            return Ok(ConnectOutcome::Connected);
                        }
                    }
                    cancel_overlapped(self.handle.0, &ov);
                    return Ok(if stop() {
                        ConnectOutcome::Aborted
                    } else {
                        ConnectOutcome::StreamEndedBeforeConnect
                    });
                }
                if w == WAIT_TIMEOUT {
                    continue;
                }
                let e = last_win_err();
                cancel_overlapped(self.handle.0, &ov);
                return Err(format!("命名管道等待失敗（錯誤 {e}）"));
            }
        }

        fn read_some(
            &self,
            buf: &mut [u8],
            stop: &dyn Fn() -> bool,
        ) -> Result<ReadOutcome, String> {
            self.io_event.reset();
            let mut ov = Overlapped::with_event(self.io_event.0 .0);
            let mut bytes_read = 0u32;
            let to_read = buf.len().min(u32::MAX as usize) as u32;
            let ok = unsafe {
                ReadFile(
                    self.handle.0,
                    buf.as_mut_ptr() as *mut c_void,
                    to_read,
                    &mut bytes_read,
                    &mut ov,
                )
            };
            if ok != 0 {
                return Ok(if bytes_read == 0 {
                    ReadOutcome::Eof
                } else {
                    ReadOutcome::Bytes(bytes_read as usize)
                });
            }
            let err = last_win_err();
            if matches!(
                err,
                ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED | ERROR_NO_DATA
            ) {
                return Ok(ReadOutcome::Eof);
            }
            if err != ERROR_IO_PENDING {
                return Err(format!("命名管道讀取失敗（錯誤 {err}）"));
            }
            loop {
                if stop() {
                    cancel_overlapped(self.handle.0, &ov);
                    return Ok(ReadOutcome::Aborted);
                }
                match unsafe { WaitForSingleObject(self.io_event.0 .0, PIPE_POLL_MS) } {
                    WAIT_OBJECT_0 => {
                        let mut n = 0u32;
                        let res = unsafe { GetOverlappedResult(self.handle.0, &ov, &mut n, 0) };
                        if res != 0 {
                            return Ok(if n == 0 {
                                ReadOutcome::Eof
                            } else {
                                ReadOutcome::Bytes(n as usize)
                            });
                        }
                        let e = last_win_err();
                        if matches!(
                            e,
                            ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED | ERROR_NO_DATA
                        ) {
                            return Ok(ReadOutcome::Eof);
                        }
                        if e == ERROR_OPERATION_ABORTED && stop() {
                            return Ok(ReadOutcome::Aborted);
                        }
                        return Err(format!("命名管道讀取結果失敗（錯誤 {e}）"));
                    }
                    WAIT_TIMEOUT => continue,
                    _ => {
                        let e = last_win_err();
                        cancel_overlapped(self.handle.0, &ov);
                        return Err(format!("命名管道 WaitForSingleObject 失敗（錯誤 {e}）"));
                    }
                }
            }
        }

        pub fn read_exact_frame(
            &self,
            buf: &mut [u8],
            stop: &dyn Fn() -> bool,
        ) -> Result<FrameRead, String> {
            let mut filled = 0usize;
            while filled < buf.len() {
                match self.read_some(&mut buf[filled..], stop)? {
                    ReadOutcome::Bytes(n) => filled += n,
                    ReadOutcome::Eof => return Ok(FrameRead::Eof),
                    ReadOutcome::Aborted => return Ok(FrameRead::Aborted),
                }
            }
            Ok(FrameRead::Full)
        }
    }
}

#[cfg(windows)]
mod ocr {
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

        pub fn recognize_bgra(&self, bgra: &[u8], w: u32, h: u32) -> Result<String, String> {
            let e = |e: windows::core::Error| format!("OCR 失敗：{e}");
            let expected = (w as usize) * (h as usize) * 4;
            if bgra.len() != expected {
                return Err(format!(
                    "OCR 影像大小不符：預期 {expected} bytes，實際 {} bytes",
                    bgra.len()
                ));
            }
            let writer = DataWriter::new().map_err(e)?;
            writer.WriteBytes(bgra).map_err(e)?;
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
    pub struct Engine;

    impl Engine {
        pub fn new() -> Result<Engine, String> {
            Err("OCR 只支援 Windows（使用 Windows 內建的繁體中文 OCR）".into())
        }

        #[allow(dead_code)]
        pub fn recognize_bgra(&self, _bgra: &[u8], _w: u32, _h: u32) -> Result<String, String> {
            unreachable!()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_ocr_workers_preserve_indices_and_encode_tsv() {
        let (tx, rx) = mpsc::sync_channel::<(usize, Vec<u8>)>(OCR_CHANNEL_CAP);
        let abort = AtomicBool::new(false);
        let total = 25usize;
        let producer = std::thread::spawn(move || {
            for i in 0..total {
                let mut frame = vec![0u8; OCR_FRAME_BYTES];
                frame[0..4].copy_from_slice(&(i as u32).to_le_bytes());
                tx.send((i, frame)).unwrap();
            }
        });
        let got = run_ocr_workers(rx, OCR_THREADS, &abort, || {
            Ok(|bgra: &[u8]| {
                assert_eq!(bgra.len(), OCR_FRAME_BYTES);
                let idx = u32::from_le_bytes(bgra[0..4].try_into().unwrap());
                if idx % 5 == 0 {
                    Ok(String::new())
                } else {
                    Ok(format!("標題 {idx}"))
                }
            })
        })
        .unwrap();
        producer.join().unwrap();

        assert_eq!(got.len(), total);
        for i in 0..total {
            let expected = if i % 5 == 0 {
                String::new()
            } else {
                format!("標題 {i}")
            };
            assert_eq!(got.get(&i), Some(&expected));
        }

        let tsv = cache::encode_ocr(&got);
        let decoded = cache::decode_ocr(&tsv);
        assert_eq!(decoded, got);
        assert_eq!(decoded.get(&0).map(String::as_str), Some(""));
        assert_eq!(decoded.get(&1).map(String::as_str), Some("標題 1"));
        assert_eq!(decoded.get(&24).map(String::as_str), Some("標題 24"));
    }

    #[cfg(windows)]
    #[test]
    fn bgra_ocr_rejects_wrong_size_and_accepts_blank_frame() {
        let Ok(engine) = ocr::Engine::new() else {
            return;
        };
        assert!(engine
            .recognize_bgra(&[0u8; 16], OCR_BOX.2, OCR_BOX.3)
            .is_err());
        let blank = vec![255u8; OCR_FRAME_BYTES];
        let text = engine.recognize_bgra(&blank, OCR_BOX.2, OCR_BOX.3).unwrap();
        assert!(text.is_empty());
    }

    #[test]
    fn ocr_worker_error_sets_abort_and_unblocks_sender() {
        let (tx, rx) = mpsc::sync_channel::<(usize, Vec<u8>)>(2);
        let abort = AtomicBool::new(false);
        let producer = std::thread::spawn(move || {
            for i in 0..50usize {
                if tx.send((i, vec![i as u8; 16])).is_err() {
                    return true;
                }
            }
            false
        });
        let res = run_ocr_workers(rx, 4, &abort, || {
            Ok(|bgra: &[u8]| {
                if bgra[0] >= 3 {
                    Err("模擬 OCR 失敗".to_string())
                } else {
                    Ok("ok".to_string())
                }
            })
        });
        assert_eq!(res, Err("模擬 OCR 失敗".to_string()));
        assert!(abort.load(Ordering::Acquire));
        assert!(producer.join().unwrap());
    }

    #[cfg(windows)]
    #[test]
    fn named_pipe_streams_split_frames_and_discards_partial_tail() {
        use std::io::Write;
        use std::time::{Duration, Instant};

        let pipe = pipe::NamedPipe::create(PIPE_BUFFER_BYTES).unwrap();
        let abort_event = pipe::WinEvent::new_manual(false).unwrap();
        let pipe_path = pipe.path().to_string();

        let expected: Vec<Vec<u8>> = (0..3u8)
            .map(|k| {
                let mut f = vec![0u8; OCR_FRAME_BYTES];
                for (j, b) in f.iter_mut().enumerate() {
                    *b = k.wrapping_add((j % 251) as u8);
                }
                f
            })
            .collect();
        let send_frames = expected.clone();

        let writer = std::thread::spawn(move || {
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .open(&pipe_path)
                .unwrap();
            let mut payload = Vec::with_capacity(OCR_FRAME_BYTES * 3 + 123);
            for frame in &send_frames {
                payload.extend_from_slice(frame);
            }
            // 故意附加不足一格的殘餘 bytes，確認 EOF 會安全丟棄
            payload.extend_from_slice(&[0xAB; 123]);
            for chunk in payload.chunks(77_777) {
                f.write_all(chunk).unwrap();
            }
            f.flush().unwrap();
        });

        let t0 = Instant::now();
        assert_eq!(
            pipe.connect(&|| false, &abort_event).unwrap(),
            pipe::ConnectOutcome::Connected
        );
        let mut received = Vec::new();
        loop {
            let mut buf = vec![0u8; OCR_FRAME_BYTES];
            match pipe.read_exact_frame(&mut buf, &|| false).unwrap() {
                pipe::FrameRead::Full => received.push(buf),
                pipe::FrameRead::Eof => break,
                pipe::FrameRead::Aborted => panic!("unexpected abort"),
            }
        }
        writer.join().unwrap();
        assert!(t0.elapsed() < Duration::from_secs(5));
        assert_eq!(received.len(), expected.len());
        assert_eq!(received, expected);
    }

    #[cfg(windows)]
    #[test]
    fn named_pipe_connect_unblocks_on_abort_event_without_writer() {
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        let pipe = pipe::NamedPipe::create(PIPE_BUFFER_BYTES).unwrap();
        let abort_event = Arc::new(pipe::WinEvent::new_manual(false).unwrap());
        let abort_tx = abort_event.clone();
        let trigger = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            abort_tx.signal();
        });
        let t0 = Instant::now();
        let out = pipe.connect(&|| false, &abort_event).unwrap();
        trigger.join().unwrap();
        assert_eq!(out, pipe::ConnectOutcome::StreamEndedBeforeConnect);
        assert!(t0.elapsed() < Duration::from_secs(1));
    }

    #[cfg(windows)]
    #[test]
    fn named_pipe_connect_unblocks_on_stop_flag_without_writer() {
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        let pipe = pipe::NamedPipe::create(PIPE_BUFFER_BYTES).unwrap();
        let abort_event = pipe::WinEvent::new_manual(false).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let trigger = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            stop2.store(true, Ordering::Release);
        });
        let t0 = Instant::now();
        let out = pipe
            .connect(&|| stop.load(Ordering::Acquire), &abort_event)
            .unwrap();
        trigger.join().unwrap();
        assert_eq!(out, pipe::ConnectOutcome::Aborted);
        assert!(t0.elapsed() < Duration::from_secs(1));
    }

    #[cfg(windows)]
    #[test]
    fn named_pipe_read_unblocks_on_stop_flag_while_writer_stalls() {
        use std::io::Write;
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        let pipe = pipe::NamedPipe::create(PIPE_BUFFER_BYTES).unwrap();
        let abort_event = pipe::WinEvent::new_manual(false).unwrap();
        let pipe_path = pipe.path().to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();

        let (done_tx, done_rx) = mpsc::channel();
        let writer = std::thread::spawn(move || {
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .open(&pipe_path)
                .unwrap();
            // 只寫 100 bytes 就停住不關檔，模擬 ffmpeg 卡住或慢速時使用者按停止
            f.write_all(&[1u8; 100]).unwrap();
            f.flush().unwrap();
            let _ = done_rx.recv();
        });

        assert_eq!(
            pipe.connect(&|| false, &abort_event).unwrap(),
            pipe::ConnectOutcome::Connected
        );
        let trigger = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            stop2.store(true, Ordering::Release);
        });
        let t0 = Instant::now();
        let mut buf = vec![0u8; OCR_FRAME_BYTES];
        let res = pipe
            .read_exact_frame(&mut buf, &|| stop.load(Ordering::Acquire))
            .unwrap();
        assert_eq!(res, pipe::FrameRead::Aborted);
        assert!(t0.elapsed() < Duration::from_secs(1));

        let _ = done_tx.send(());
        trigger.join().unwrap();
        writer.join().unwrap();
    }

    /// 真實 ffmpeg 7.1.1 命名管道端到端驗證（不產生任何 bar_*.png）：
    ///   cargo test -p keyword-title-tool ffmpeg_named_pipe_zero_png_smoke -- --ignored --nocapture
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn ffmpeg_named_pipe_zero_png_smoke() {
        use std::time::{Duration, Instant};

        let local_app = std::env::var_os("LOCALAPPDATA").expect("LOCALAPPDATA not set");
        let ffmpeg = PathBuf::from(local_app)
            .join("tw.ebc.keyword-title-tool")
            .join("tools")
            .join("ffmpeg.exe");
        assert!(ffmpeg.is_file(), "missing ffmpeg at {}", ffmpeg.display());

        let work = std::env::temp_dir().join(format!("kwt-scan-pipe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&work);
        std::fs::create_dir_all(&work).unwrap();

        // 1. 正常串流：5 秒 1080p 測試訊號，應同時讀到 ~150 格 [out] 與 3 格 [ocr]，且零 PNG 落盤
        let ocr_pipe = pipe::NamedPipe::create(PIPE_BUFFER_BYTES).unwrap();
        let out_eof_event = pipe::WinEvent::new_manual(false).unwrap();
        let mut child = command(&ffmpeg)
            .args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=5:size=1920x1080:rate=30000/1001",
                "-filter_complex",
                &scan_filter(true),
                "-map",
                "[out]",
                "-an",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgb24",
                "-",
                "-map",
                "[ocr]",
                "-an",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "bgra",
            ])
            .arg(ocr_pipe.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let abort = AtomicBool::new(false);

        let (out_count, ocr_map) = std::thread::scope(|sc| {
            let out_h = sc.spawn(|| {
                let mut n = 0usize;
                let mut buf = vec![0u8; CANVAS_BYTES];
                while stdout.read_exact(&mut buf).is_ok() {
                    n += 1;
                }
                out_eof_event.signal();
                n
            });
            let (ocr_tx, ocr_rx) = mpsc::sync_channel::<(usize, Vec<u8>)>(OCR_CHANNEL_CAP);
            let ocr_h = sc.spawn(|| run_ocr_stream(ocr_rx, &abort));
            let ocr_pipe_ref = &ocr_pipe;
            let out_eof_ref = &out_eof_event;
            let pipe_h = sc.spawn(move || -> Result<(), String> {
                if ocr_pipe_ref.connect(&|| false, out_eof_ref)? == pipe::ConnectOutcome::Connected
                {
                    let mut idx = 0usize;
                    loop {
                        let mut buf = vec![0u8; OCR_FRAME_BYTES];
                        match ocr_pipe_ref.read_exact_frame(&mut buf, &|| false)? {
                            pipe::FrameRead::Full => {
                                if ocr_tx.send((idx, buf)).is_err() {
                                    break;
                                }
                                idx += 1;
                            }
                            pipe::FrameRead::Eof | pipe::FrameRead::Aborted => break,
                        }
                    }
                }
                Ok(())
            });
            pipe_h.join().unwrap().unwrap();
            let map = ocr_h.join().unwrap().unwrap();
            let cnt = out_h.join().unwrap();
            (cnt, map)
        });
        let status = child.wait().unwrap();
        assert!(status.success());
        assert!(out_count >= 145, "out_count={out_count}");
        assert_eq!(ocr_map.keys().copied().collect::<Vec<_>>(), vec![0, 1, 2]);
        assert_eq!(std::fs::read_dir(&work).unwrap().count(), 0);

        // 2. 提前結束：不存在的輸入檔讓 ffmpeg 立刻失敗退出，ConnectNamedPipe 必須不卡死
        let bad_pipe = pipe::NamedPipe::create(PIPE_BUFFER_BYTES).unwrap();
        let bad_eof = pipe::WinEvent::new_manual(false).unwrap();
        let mut bad_child = command(&ffmpeg)
            .args(["-y", "-hide_banner", "-loglevel", "error", "-i"])
            .arg(work.join("missing.mp4"))
            .args(["-filter_complex", &scan_filter(true)])
            .args([
                "-map", "[out]", "-an", "-f", "rawvideo", "-pix_fmt", "rgb24", "-",
            ])
            .args(["-map", "[ocr]", "-an", "-f", "rawvideo", "-pix_fmt", "bgra"])
            .arg(bad_pipe.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut bad_out = bad_child.stdout.take().unwrap();
        let t0 = Instant::now();
        let conn = std::thread::scope(|sc| {
            let bad_eof_ref = &bad_eof;
            let _out_h = sc.spawn(move || {
                let mut tmp = [0u8; 4096];
                while bad_out.read(&mut tmp).unwrap_or(0) > 0 {}
                bad_eof_ref.signal();
            });
            bad_pipe.connect(&|| false, &bad_eof).unwrap()
        });
        assert_eq!(conn, pipe::ConnectOutcome::StreamEndedBeforeConnect);
        assert!(t0.elapsed() < Duration::from_secs(2));
        assert!(!bad_child.wait().unwrap().success());

        let _ = std::fs::remove_dir_all(&work);
        println!(
            "ffmpeg_named_pipe_zero_png_smoke: out_count={out_count}, ocr_frames={}",
            ocr_map.len()
        );
    }
}
