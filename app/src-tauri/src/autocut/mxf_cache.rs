//! 網路磁碟播出母帶（.mxf）本地單次快取與背景預抓，以及母帶清單探索。

use super::stills_share::{free_disk_bytes, on_network};
use super::{now_ms, Shared, StageInfo, CACHE_COPY_BUF, MASTER_DEPTH, MIN_CACHE_FREE_BYTES};
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use tauri::AppHandle;

/// 播出母帶（.mxf，關鍵22／關鍵23 資料夾）；其他是頻道側錄（.mp4）
pub(super) fn is_master(p: &Path) -> bool {
    p.extension().is_some_and(|x| x.eq_ignore_ascii_case("mxf"))
}

/// 母帶檔名有沒有這天：`CM23OK-1210-4971-01.MXF` 的 `-1210-`；沒給日期＝都算
pub(super) fn master_of_day(name: &str, date: &str) -> bool {
    date.is_empty() || name.contains(&format!("-{date}-"))
}

/// 解析母帶檔名的基礎編號與修訂後綴：
/// 例如 `CM22OK-1218-4973-01.MXF` → `("CM22OK-1218-4973-01", "")`、
/// `CM22OK-1218-4973-01N.MXF` → `("CM22OK-1218-4973-01", "N")`、
/// `CM22OK-1218-4973-01NEW.MXF` → `("CM22OK-1218-4973-01", "NEW")`。
/// 後綴第一個字必須是文字（非數字、非 `-`/`_`/空白，避免把 `-1` 跟 `-10` 或 `-01` 跟 `-01_2` 當成同一版）。
pub(super) fn master_revision_key(name: &str) -> Option<(String, String)> {
    let stem = Path::new(name).file_stem()?.to_str()?;
    let (prefix, tail) = stem.rsplit_once('-')?;
    let digits = tail.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    let (num, suffix) = tail.split_at(digits);
    if !suffix.is_empty() {
        let first = suffix.chars().next()?;
        if first.is_ascii_digit() || matches!(first, '-' | '_' | ' ' | '.') {
            return None;
        }
    }
    Some((
        format!("{prefix}-{num}").to_ascii_uppercase(),
        suffix.to_string(),
    ))
}

/// 監看資料夾（和往下 MASTER_DEPTH 層）裡這天的母帶，依檔名排序（CM22… 在 CM23… 前面、-01 在 -02 前面）。
/// 同一個基礎編號同時有原版與加字修訂版（例如 `-01.MXF` 與 `-01N.MXF`）時，自動只留修訂版（多版留最新修改者），
/// 避免把舊版跟重出版接成 60 分鐘同一段。
pub(super) fn master_files(dir: &Path, date: &str) -> Vec<(String, PathBuf, u64)> {
    let mut raw = Vec::new();
    let mut dirs = vec![(dir.to_path_buf(), 0)];
    while let Some((d, depth)) = dirs.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().to_string();
            match e.file_type() {
                Ok(t) if t.is_dir() && depth < MASTER_DEPTH => dirs.push((p, depth + 1)),
                Ok(t) if t.is_file() && is_master(&p) && master_of_day(&name, date) => {
                    let meta = e.metadata().ok();
                    let size = meta.as_ref().map_or(0, |m| m.len());
                    let mtime = meta.and_then(|m| m.modified().ok());
                    raw.push((name, p, size, mtime));
                }
                _ => {}
            }
        }
    }
    let mut by_key: HashMap<String, (String, PathBuf, u64, Option<std::time::SystemTime>, String)> =
        HashMap::new();
    let mut out = Vec::new();
    for (name, p, size, mtime) in raw {
        let Some((key, suffix)) = master_revision_key(&name) else {
            out.push((name, p, size));
            continue;
        };
        let replace = match by_key.get(&key) {
            None => true,
            Some(cur) => {
                let new_rev = !suffix.is_empty();
                let cur_rev = !cur.4.is_empty();
                if new_rev != cur_rev {
                    new_rev
                } else {
                    (mtime, suffix.as_str(), name.as_str())
                        > (cur.3, cur.4.as_str(), cur.0.as_str())
                }
            }
        };
        if replace {
            by_key.insert(key, (name, p, size, mtime, suffix));
        }
    }
    out.extend(by_key.into_values().map(|(n, p, s, _, _)| (n, p, s)));
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

#[derive(Default)]
struct CacheState {
    queue: VecDeque<(String, PathBuf, u64)>,
    in_progress: Option<String>,
    ready: HashMap<String, (u64, PathBuf)>,
    failed: HashMap<String, u64>,
    shutdown: bool,
}

/// 網路磁碟上的播出母帶（.mxf）循序複製到本地 `.autocut\mxf_cache\` 只讀一次：
/// 避免掃描、Logo 對齊、AI 截圖、出片與重出重複跨 1 Gbps 網路讀取並互搶頻寬。
pub(super) struct MxfCache {
    dir: PathBuf,
    enabled: bool,
    shared: Arc<Shared>,
    state: Arc<(Mutex<CacheState>, Condvar)>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl MxfCache {
    pub(super) fn new(work: &Path, date_tag: &str, shared: Arc<Shared>) -> Self {
        let dir = work.join("mxf_cache");
        let enabled = !on_network(work);
        if enabled {
            let _ = std::fs::create_dir_all(&dir);
            cleanup_mxf_cache(&dir, date_tag);
        }
        let state = Arc::new((Mutex::new(CacheState::default()), Condvar::new()));
        let worker = if enabled {
            let dir2 = dir.clone();
            let shared2 = shared.clone();
            let state2 = state.clone();
            Some(std::thread::spawn(move || {
                cache_worker_loop(&dir2, &shared2, &state2);
            }))
        } else {
            None
        };
        Self {
            dir,
            enabled,
            shared,
            state,
            worker,
        }
    }

    fn should_cache(&self, path: &Path) -> bool {
        self.enabled && is_master(path) && on_network(path)
    }

    /// 清除單一母帶的本地快取（重掃或掃描失敗時呼叫，避免反覆讀到不完整／損毀快取）
    pub(super) fn evict(&self, name: &str) {
        if !self.enabled {
            return;
        }
        if let Ok(mut st) = self.state.0.lock() {
            st.ready.remove(name);
            st.failed.remove(name);
            st.queue.retain(|(n, _, _)| n != name);
            if st.in_progress.as_deref() != Some(name) {
                let _ = std::fs::remove_file(self.dir.join(name));
                let _ = std::fs::remove_file(cache_meta_path(&self.dir, name));
            }
        }
    }

    pub(super) fn prefetch(&self, files: &[(String, PathBuf, u64)]) {
        if !self.enabled {
            return;
        }
        let (lock, cv) = &*self.state;
        let mut st = lock.lock().unwrap();
        let mut added = false;
        for (name, path, size) in files {
            if !self.should_cache(path) || *size == 0 {
                continue;
            }
            if st
                .ready
                .get(name)
                .is_some_and(|(s, p)| *s == *size && p.is_file())
            {
                continue;
            }
            if is_cached_on_disk(&self.dir, name, *size) {
                st.ready.insert(name.clone(), (*size, self.dir.join(name)));
                continue;
            }
            if st.failed.get(name) == Some(size)
                || st.in_progress.as_deref() == Some(name.as_str())
                || st.queue.iter().any(|(n, _, s)| n == name && s == size)
            {
                continue;
            }
            st.queue.push_back((name.clone(), path.clone(), *size));
            added = true;
        }
        if added {
            cv.notify_one();
        }
    }

    pub(super) fn get_or_fetch(
        &self,
        app: &AppHandle,
        name: &str,
        src: &Path,
        size: u64,
    ) -> PathBuf {
        if !self.should_cache(src) || size == 0 {
            return src.to_path_buf();
        }
        if is_cached_on_disk(&self.dir, name, size) {
            return self.dir.join(name);
        }
        let (lock, cv) = &*self.state;
        let mut st = lock.lock().unwrap();
        if let Some((s, p)) = st.ready.get(name) {
            if *s == size && p.is_file() {
                return p.clone();
            }
        }
        if st.failed.get(name) == Some(&size) {
            return src.to_path_buf();
        }
        if st.in_progress.as_deref() != Some(name) {
            st.queue.retain(|(n, _, _)| n != name);
            st.queue
                .push_front((name.to_string(), src.to_path_buf(), size));
            cv.notify_one();
        }
        let started = now_ms();
        let t = Instant::now();
        let mut logged = false;
        loop {
            if let Some((s, p)) = st.ready.get(name) {
                if *s == size && p.is_file() {
                    let secs = t.elapsed().as_secs_f64();
                    let p = p.clone();
                    drop(st);
                    if secs >= 0.5 {
                        let mb = size as f64 / (1024.0 * 1024.0);
                        self.shared.log(
                            app,
                            format!(
                                "已快取到本地：{name}（{mb:.0} MB，{secs:.1} 秒，{:.0} MB/s）",
                                mb / secs.max(0.01)
                            ),
                        );
                        self.shared.stages.lock().unwrap().push(StageInfo {
                            name: format!("快取到本地 {name}"),
                            started,
                            secs,
                        });
                        self.shared.publish(app);
                    }
                    return p;
                }
            }
            if st.failed.get(name) == Some(&size) || self.shared.stopped() || st.shutdown {
                drop(st);
                if !self.shared.stopped() {
                    self.shared.log(
                        app,
                        format!("★ {name} 無法快取到本地（空間不足或讀取異常），改為直讀網路磁碟"),
                    );
                }
                return src.to_path_buf();
            }
            if !logged && t.elapsed() >= Duration::from_secs(1) {
                logged = true;
                self.shared.log(app, format!("正在快取到本地：{name}"));
            }
            let (guard, _) = cv.wait_timeout(st, Duration::from_millis(200)).unwrap();
            st = guard;
        }
    }
}

impl Drop for MxfCache {
    fn drop(&mut self) {
        let (lock, cv) = &*self.state;
        lock.lock().unwrap().shutdown = true;
        cv.notify_all();
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

fn cache_meta_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.meta"))
}

pub(super) fn is_cached_on_disk(dir: &Path, name: &str, size: u64) -> bool {
    let dst = dir.join(name);
    let ok_size = std::fs::metadata(&dst).is_ok_and(|m| m.is_file() && m.len() == size);
    let ok_meta = std::fs::read_to_string(cache_meta_path(dir, name))
        .ok()
        .is_some_and(|s| s.trim() == size.to_string());
    ok_size && ok_meta
}

/// 啟動時清掉上次中斷留下的 .part，以及非今天（或超過 24 小時）的舊母帶快取
pub(super) fn cleanup_mxf_cache(dir: &Path, date_tag: &str) {
    let day = date_tag.trim();
    let max_age = Duration::from_secs(24 * 3600);
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        let name = e.file_name().to_string_lossy().to_string();
        if name.ends_with(".part") {
            let _ = std::fs::remove_file(&p);
            continue;
        }
        let stem = name.strip_suffix(".meta").unwrap_or(&name);
        let stale = if !day.is_empty() {
            !master_of_day(stem, day)
        } else {
            e.metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > max_age)
        };
        if stale {
            let _ = std::fs::remove_file(&p);
        }
    }
}

fn cache_worker_loop(dir: &Path, shared: &Shared, state: &(Mutex<CacheState>, Condvar)) {
    let (lock, cv) = state;
    loop {
        let item = {
            let mut st = lock.lock().unwrap();
            loop {
                if st.shutdown || shared.stopped() {
                    return;
                }
                if let Some(it) = st.queue.pop_front() {
                    st.in_progress = Some(it.0.clone());
                    break it;
                }
                st = cv.wait(st).unwrap();
            }
        };
        let (name, src, size) = item;
        let ok = if is_cached_on_disk(dir, &name, size) {
            Ok(dir.join(&name))
        } else {
            copy_mxf_to_cache(dir, &name, &src, size, shared)
        };
        let mut st = lock.lock().unwrap();
        st.in_progress = None;
        match ok {
            Ok(p) => {
                st.ready.insert(name, (size, p));
            }
            Err(()) => {
                if !shared.stopped() {
                    st.failed.insert(name, size);
                }
            }
        }
        cv.notify_all();
    }
}

fn copy_mxf_to_cache(
    dir: &Path,
    name: &str,
    src: &Path,
    size: u64,
    shared: &Shared,
) -> Result<PathBuf, ()> {
    if let Some(avail) = free_disk_bytes(dir) {
        if avail < size.saturating_add(MIN_CACHE_FREE_BYTES) {
            return Err(());
        }
    }
    let dst = dir.join(name);
    let tmp = dir.join(format!("{name}.part"));
    let _ = std::fs::remove_file(&tmp);
    let mut r = std::fs::File::open(src).map_err(|_| ())?;
    let mut w = std::fs::File::create(&tmp).map_err(|_| ())?;
    let mut buf = vec![0u8; CACHE_COPY_BUF];
    let mut copied = 0u64;
    let rm = || {
        let _ = std::fs::remove_file(&tmp);
    };
    loop {
        if shared.stopped() {
            drop(w);
            rm();
            return Err(());
        }
        let k = r.read(&mut buf).map_err(|_| rm())?;
        if k == 0 {
            break;
        }
        w.write_all(&buf[..k]).map_err(|_| rm())?;
        copied += k as u64;
    }
    w.flush().map_err(|_| rm())?;
    drop(w);
    if copied != size {
        rm();
        return Err(());
    }
    let _ = std::fs::remove_file(&dst);
    std::fs::rename(&tmp, &dst).map_err(|_| rm())?;
    let _ = std::fs::write(cache_meta_path(dir, name), size.to_string());
    Ok(dst)
}
