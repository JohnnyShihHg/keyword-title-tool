// 影片頁共用：Tauri API、時間格式、提示音與提示框、素材快取、工具與 Promo 檢查、硬體編碼報告。
// 和 app.js 共用全域的 invoke、$、mkEl、settings、settingsForm、settingsFieldChanged。

const { listen } = window.__TAURI__.event;
const dialog = window.__TAURI__.dialog;
const { convertFileSrc } = window.__TAURI__.core;

const ENCODER_NAMES = { x264: "CPU", nvenc: "NVIDIA", qsv: "Intel", amf: "AMD", mf: "Windows 硬體加速" };

const VIDEO_EXTENSIONS = ["mp4", "mov", "mkv", "m4v", "avi", "mxf", "webm"];
const OUTPUT = { width: 1920, height: 1080, fps: "30000/1001" };
/** 整條 timeline 大約放幾張縮圖 */
const TIMELINE_THUMBS = 36;
/** 全片縮圖池分級門檻（秒）：依單檔自身長度抽固定張數，避免因全集總長或微調切點造成快取失效 */
const THUMB_POOL_SHORT_SECS = 60;
const THUMB_POOL_MEDIUM_SECS = 300;
const THUMB_POOL_LONG_SECS = 1200;
/** 重度裁切補抽範圍縮圖時的區間量子化步長（秒）：對齊 5 秒邊界，微調 ±1 格不會重跑 ffmpeg */
const THUMB_RANGE_QUANT_SECS = 5;
/** 全片池在裁切區間內至少要有幾張不同縮圖才免補抽；低於此數且裁切比例過小時才補抽 */
const THUMB_MIN_DISTINCT_IN_RANGE = 3;
/** 裁切後剩餘長度低於原片此比例且區間縮圖不足時，才觸發範圍補抽 */
const THUMB_REFINE_COVERAGE_RATIO = 0.6;
/** 範圍補抽最多抽幾張縮圖（在單次批次上限內） */
const THUMB_RANGE_MAX_COUNT = 12;
/** 左下角縮圖與現有切點優先跑完後，延遲多久（毫秒）才在背景預抽其餘切點膠捲條 */
const CUT_STRIP_PREFETCH_DELAY_MS = 250;
/** 點切點、巡切點時，切點前後各播幾秒（跟微調器的「播放這個接點」一樣） */
const CUT_PREVIEW_SECS = 3;
/** 切點膠捲條：切點前後各預抽 2.5 秒（總長 5 秒），涵蓋微調與看尾音的常見範圍 */
const CUT_STRIP_RADIUS_SECS = 2.5;
/** 拖拉放開時離膠捲條視窗邊緣不到此秒數，自動以新切點重抽一組視窗 */
const CUT_STRIP_EDGE_MARGIN_SECS = 0.35;
/** 膠捲條前後平移鈕每次移動的秒數 */
const CUT_STRIP_SHIFT_SECS = 2.0;
/** 膠捲條軌道上平鋪顯示幾張代表縮圖（其餘逐格影格留在記憶體供 0ms 秒換） */
const CUT_STRIP_FILM_SLOTS = 10;
/** 記憶體快取最多留幾組膠捲條（每組約 0.6～0.9MB），超過淘汰最舊的 */
const CUT_STRIP_CACHE_LIMIT = 24;
/** 拖拉 Timeline 切點把手超過幾像素才視為拖曳（以下視為點擊開啟微調器） */
const HANDLE_DRAG_THRESHOLD_PX = 4;
/** 切點播放器載入／跳轉逾時上限（毫秒）：避免異常檔或無回應串流一直卡在準備中 */
const VIDEO_PREPARE_TIMEOUT_MS = 10000;
/** 播放器當前時間與目標差距超過此秒數才重新 seek（小於半格不重跳，減少卡頓） */
const VIDEO_SEEK_TOLERANCE_SECS = 0.02;
/** 切點播放接近段尾提前切換／停止的緩衝（秒）：rAF 間隔約 16ms，20ms 可在切點準確換段不超播 */
const CUT_PLAY_END_MARGIN_SECS = 0.02;

/**
 * 所有素材，key → { path, info: ProbeInfo, start, end }。
 * 單集：積木 id；全集：s1～s6（文稿頁多加段落就有 s7…）；兩邊共用：promo20、promo45（來自設定）。
 */
const store = {};
const probeCache = new Map();
const thumbCache = new Map();
const thumbPending = new Map();
const cutStripCache = new Map();
const cutStripPending = new Map();

function fmtTime(sec) {
  const s = Math.max(0, Math.round(sec));
  const p = (n) => String(n).padStart(2, "0");
  return `${p(Math.floor(s / 3600))}:${p(Math.floor((s / 60) % 60))}:${p(s % 60)}`;
}

/** 精確到小數兩位：00:15:20.43 */
function fmtPrecise(sec) {
  const cs = Math.max(0, Math.round(sec * 100));
  const p = (n) => String(n).padStart(2, "0");
  const s = Math.floor(cs / 100);
  return `${p(Math.floor(s / 3600))}:${p(Math.floor((s / 60) % 60))}:${p(s % 60)}.${p(cs % 100)}`;
}

/** 把輸入的切點時間（0456、4:56、04:56.5 等）統一成和自動偵測相同的格式（00:04:56.00）；格式不對保留原字串。 */
function formatPreciseInput(text) {
  const raw = String(text ?? "");
  if (!raw.trim()) return "";
  const sec = parsePreciseTime(raw);
  return sec == null ? raw : fmtPrecise(sec);
}

/**
 * 解析切點時間，全形數字與冒號也可；格式不對回傳 null。
 *   0456 → 4 分 56 秒、015620 → 1 小時 56 分 20 秒（純數字從右邊每兩位一組：秒、分、時）
 *   04:56、1:56:20、0456.5、04:56.43 也可以
 */
function parsePreciseTime(text) {
  const t = String(text ?? "")
    .replace(/[\uFF10-\uFF19\uFF1A\uFF0E]/g, (c) => String.fromCharCode(c.charCodeAt(0) - 0xfee0))
    .replace(/\s+/g, "");
  let parts;
  let frac = 0;
  if (/^\d+(\.\d+)?$/.test(t)) {
    const [digits, dec] = t.split(".");
    if (digits.length > 6) return null;
    const padded = digits.padStart(Math.ceil(digits.length / 2) * 2, "0");
    parts = padded.match(/\d\d/g).map(Number);
    frac = dec ? parseFloat(`0.${dec}`) : 0;
  } else if (/^\d+(:\d{1,2}){1,2}(\.\d+)?$/.test(t)) {
    const [main, dec] = t.split(".");
    parts = main.split(":").map(Number);
    frac = dec ? parseFloat(`0.${dec}`) : 0;
  } else {
    return null;
  }
  // 分、秒超過 59 多半是打錯（例如 0475），不要默默換算
  if (parts.slice(1).some((n) => n > 59) || (parts.length > 1 && parts[parts.length - 1] > 59)) return null;
  return parts.reduce((acc, n) => acc * 60 + n, 0) + frac;
}

/** 「1:02:03.5」「29:55」「95」→ 秒；看不懂回傳 null */
function acParseTime(s) {
  const parts = s.trim().split(":");
  if (!parts.length || parts.length > 3 || parts.some((p) => !/^\d+(\.\d+)?$/.test(p))) return null;
  return parts.reduce((a, p) => a * 60 + parseFloat(p), 0);
}

function acFmtTime(t) {
  // 先四捨五入到 0.1 秒再拆分：1799.98 秒要顯示 30:00.0，不是 29:60.0
  const s = Math.round(Math.max(0, t) * 10) / 10;
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  const sec = (s % 60).toFixed(1).padStart(4, "0");
  return h ? `${h}:${String(m).padStart(2, "0")}:${sec}` : `${m}:${sec}`;
}

/** 剪輯時間碼「00;16;01;20」「00:16:01:20」→ 秒（29.97fps；用 ; 的是掉格時間碼）；其他格式交給 acParseTime */
function acParseMaskTime(s) {
  const t = s.trim();
  const m = t.match(/^(\d+)[:;](\d+)[:;](\d+)([:;.,])(\d+)$/);
  if (m && (t.includes(";") || m[4] === ":")) {
    const [h, mi, se, ff] = [m[1], m[2], m[3], m[5]].map(Number);
    if (mi > 59 || se > 59 || ff > 29) return null;
    const minutes = h * 60 + mi;
    let frames = (minutes * 60 + se) * 30 + ff;
    if (t.includes(";")) frames -= 2 * (minutes - Math.floor(minutes / 10));
    return frames / (30000 / 1001);
  }
  return acParseTime(t);
}

/** 「16:01.6-16:10.8, 00;17;00;00-00;17;05;00」→ [[秒, 秒], …]；有一段看不懂回傳 null */
function acParseRanges(text) {
  const out = [];
  for (const part of text.split(/[,，、\n]/).map((s) => s.trim()).filter(Boolean)) {
    const [a, b, extra] = part.split(/\s*[-~～–]\s*/);
    const s = acParseMaskTime(a || "");
    const e = acParseMaskTime(b || "");
    if (extra != null || s == null || e == null || e <= s) return null;
    out.push([s, e]);
  }
  return out;
}

// 閃白偵測避開片尾 promo 往前多留的緩衝秒數：45 秒 promo 起點與檔長可能差幾格，預留 1 秒避免掃進 promo 內部的轉場白閃（如第 14.8 秒）
const FLASH_PROMO_TAIL_GUARD_SECS = 1.0;
// 切點超過「片長 − 45 秒 promo」超過此秒數才跳警告：容許砍片尾微調 ±1 秒，避免正常微調誤報
const PROMO_TAIL_OVERLAP_TOLERANCE_SECS = 1.5;

/** 閃白偵測上限（秒）：有設定 45 秒 promo 且片長夠長時，停在片尾 promo 起點前，避免誤抓 promo 內的白閃。 */
function flashSearchUntil(duration, promoTail) {
  if (!(duration > 0) || !(promoTail > 0)) return null;
  const limit = duration - promoTail - FLASH_PROMO_TAIL_GUARD_SECS;
  return limit > 0 ? limit : null;
}

/** 切點落在片尾 45 秒 promo 內時回傳預計殘留秒數（> 容忍值），否則回傳 null。 */
function promoTailOverlapSecs(duration, cutEnd, promoTail) {
  if (!(duration > 0) || !(promoTail > 0)) return null;
  const promoStart = duration - promoTail;
  if (promoStart <= 0) return null;
  const effectiveEnd = cutEnd ?? duration;
  const overlap = effectiveEnd - promoStart;
  return overlap > PROMO_TAIL_OVERLAP_TOLERANCE_SECS ? overlap : null;
}

/** 算出「砍片尾」模式的切點（秒）：有對齊到實際 promo 起點時以起點減微調秒數為準，否則回退為片長減 promo 長度與微調。 */
function computeTailCutEnd(duration, promoDuration, detectedPromoStart, adjustSecs = 0) {
  if (!(duration > 0) || !(promoDuration > 0)) return null;
  const adj = Number.isFinite(adjustSecs) ? adjustSecs : 0;
  if (detectedPromoStart != null && Number.isFinite(detectedPromoStart)) {
    return Math.min(duration, Math.max(0, detectedPromoStart - adj));
  }
  const tail = Math.max(0, promoDuration + adj);
  return Math.min(duration, duration - tail);
}

/** 算出「播放這個接點（前後各 previewSecs 秒）」的兩段播法與閃白半長。 */
function buildCutPreviewPlan({
  startA = 0,
  endA = 0,
  hasNext = false,
  startB = 0,
  endB = 0,
  flash = false,
  transitionSecs = 0.5,
  previewSecs = CUT_PREVIEW_SECS,
}) {
  const safeStartA = Math.max(0, startA);
  const safeEndA = Math.max(safeStartA, endA);
  const playFromA = Math.max(safeStartA, safeEndA - Math.max(0, previewSecs));
  const safeStartB = Math.max(0, startB);
  const safeEndB = Math.max(safeStartB, endB);
  const nextReady = Boolean(hasNext && safeEndB > safeStartB);
  const stopAtB = nextReady ? Math.min(safeEndB, safeStartB + Math.max(0, previewSecs)) : safeStartB;
  const halfFlash = nextReady && flash && transitionSecs > 0 ? transitionSecs / 2 : 0;
  return {
    playFromA,
    stopAtA: safeEndA,
    hasNext: nextReady,
    playFromB: safeStartB,
    stopAtB,
    halfFlash,
  };
}

/** 切點播放某時刻的閃白遮罩不透明度（0～1）：前段尾半個過場淡白、後段頭半個過場退白。 */
function cutPreviewFlashOpacity(phase, currentTime, plan) {
  const half = plan?.halfFlash || 0;
  if (!(half > 0)) return 0;
  if (phase === "a") {
    const startWhite = plan.stopAtA - half;
    return currentTime > startWhite ? Math.min(1, Math.max(0, (currentTime - startWhite) / half)) : 0;
  }
  if (phase === "b") {
    const endWhite = plan.playFromB + half;
    return currentTime < endWhite ? Math.min(1, Math.max(0, 1 - (currentTime - plan.playFromB) / half)) : 0;
  }
  return 0;
}

/** 切點播放每一格要做的狀態轉換：continue／switch-to-b／done。 */
function cutPreviewPhaseAction(phase, currentTime, ended, plan, marginSecs = CUT_PLAY_END_MARGIN_SECS) {
  const margin = Math.max(0, marginSecs);
  if (phase === "a") {
    if (ended || currentTime >= plan.stopAtA - margin) {
      return plan.hasNext ? "switch-to-b" : "done";
    }
    return "continue";
  }
  if (phase === "b") {
    if (ended || currentTime >= plan.stopAtB - margin) {
      return "done";
    }
    return "continue";
  }
  return "done";
}

/** 依單檔長度決定全片縮圖池張數（最多 16 張，符合後端單次批次 ffmpeg 上限）。 */
function thumbPoolCount(fullDuration) {
  if (!(fullDuration > 0)) return 0;
  if (fullDuration <= THUMB_POOL_SHORT_SECS) return 4;
  if (fullDuration <= THUMB_POOL_MEDIUM_SECS) return 8;
  if (fullDuration <= THUMB_POOL_LONG_SECS) return 12;
  return 16;
}

/** 與 Rust 端 `thumbnail_times` 一致的平均取樣時間點。 */
function sampleTimestamps(start, duration, count) {
  if (!(duration > 0) || !(count > 0)) return [];
  const step = duration / count;
  const out = new Array(count);
  for (let i = 0; i < count; i++) out[i] = start + step * (i + 0.5);
  return out;
}

/**
 * 從已抽好的縮圖池（涵蓋 `[poolStart, poolStart + poolDuration]`）切出顯示用的 `displayCount` 張圖。
 * 回傳 `{ thumbs, distinctInRange, needsRefine }`；若裁切比例過小且區間內不同縮圖太少，`needsRefine` 為 true。
 */
function selectThumbsForRange(pool, poolStart, poolDuration, start, end, displayCount, fullDuration = poolDuration) {
  if (!pool?.length || !(poolDuration > 0) || !(displayCount > 0)) {
    return { thumbs: [], distinctInRange: 0, needsRefine: false };
  }
  const used = Math.max(0, end - start);
  const poolTimes = sampleTimestamps(poolStart, poolDuration, pool.length);
  const inRangeIdx = [];
  for (let i = 0; i < poolTimes.length; i++) {
    if (poolTimes[i] >= start && poolTimes[i] <= end) inRangeIdx.push(i);
  }
  const candidates = inRangeIdx.length ? inRangeIdx : poolTimes.map((_, i) => i);
  const wantTimes = sampleTimestamps(start, Math.max(used, 0.001), displayCount);
  const thumbs = wantTimes.map((wt) => {
    let best = candidates[0];
    let bestDist = Math.abs(poolTimes[best] - wt);
    for (let k = 1; k < candidates.length; k++) {
      const idx = candidates[k];
      const d = Math.abs(poolTimes[idx] - wt);
      if (d < bestDist) {
        best = idx;
        bestDist = d;
      }
    }
    return pool[best];
  });
  const needDistinct = Math.min(displayCount, THUMB_MIN_DISTINCT_IN_RANGE);
  const coverage = fullDuration > 0 ? used / fullDuration : 1;
  const needsRefine = coverage < THUMB_REFINE_COVERAGE_RATIO && inRangeIdx.length < needDistinct;
  return { thumbs, distinctInRange: inRangeIdx.length, needsRefine };
}

/** 重度裁切補抽時的量子化區間：對齊 5 秒邊界，避免微調 ±1 格就重抽。 */
function quantizedRangeRequest(start, end, fullDuration, displayCount) {
  const safeDur = Math.max(0, fullDuration || 0);
  const qStart = Math.max(0, Math.floor(Math.max(0, start) / THUMB_RANGE_QUANT_SECS) * THUMB_RANGE_QUANT_SECS);
  const qEnd = Math.min(safeDur, Math.ceil(Math.min(safeDur, Math.max(start, end)) / THUMB_RANGE_QUANT_SECS) * THUMB_RANGE_QUANT_SECS);
  const duration = Math.max(0.1, qEnd - qStart);
  const count = Math.min(THUMB_RANGE_MAX_COUNT, Math.max(4, displayCount));
  return { start: qStart, duration, count };
}

/** 檢查全集各段影音規格是否能直接聰明直拷（對齊後端 smart_render::pick_reference 條件）。 */
function analyzeFullSpecParity(items) {
  const list = Array.isArray(items) ? items : [];
  if (!list.length) return { baseFpsText: "", totalCount: 0, copyCount: 0, convertList: [] };

  const fmtFps = (fps) => (fps === "30000/1001" ? "29.97" : fps === "30/1" || fps === "30000/1000" ? "30" : fps);
  const canonFps = (fps) => (fps === "30000/1001" ? "30000/1001" : fps === "30/1" || fps === "30000/1000" ? "30/1" : "");

  const parsed = list.map((item) => {
    const info = item?.info || {};
    const sig = info.copy_signature || "";
    const [codec = "", , size = "", pixFmt = "", fps = "", , sr = ""] = sig.split("|");
    const cFps = canonFps(fps);
    const hash = info.extradata_hash || "";
    const bf = Number.isFinite(info.has_b_frames) ? info.has_b_frames : 0;
    const dur = Number.isFinite(item?.duration) && item.duration > 0 ? item.duration : 0;
    const eligibleDeep = Boolean(hash && codec === "h264" && size === "1920x1080" && pixFmt === "yuv420p" && cFps);
    return { label: item?.label || "", sig, codec, size, pixFmt, fps, cFps, sr, hash, bf, dur, eligibleDeep };
  });

  const deepGroups = new Map();
  for (const p of parsed) {
    if (!p.eligibleDeep) continue;
    const key = `${p.cFps}|${p.hash}|${p.bf}`;
    const cur = deepGroups.get(key) || {
      key,
      codec: p.codec,
      size: p.size,
      pixFmt: p.pixFmt,
      fps: p.cFps,
      hash: p.hash,
      bf: p.bf,
      sr: p.sr,
      secs: 0,
      isDeep: true,
    };
    cur.secs += p.dur;
    deepGroups.set(key, cur);
  }

  let base = null;
  if (deepGroups.size) {
    for (const g of deepGroups.values()) {
      if (!base || g.secs > base.secs) base = g;
    }
  } else {
    const sigGroups = new Map();
    for (const p of parsed) {
      if (!p.sig) continue;
      const cur = sigGroups.get(p.sig) || {
        key: p.sig,
        codec: p.codec,
        size: p.size,
        pixFmt: p.pixFmt,
        fps: p.cFps || p.fps,
        hash: p.hash,
        bf: p.bf,
        sr: p.sr,
        secs: 0,
        isDeep: false,
      };
      cur.secs += p.dur;
      sigGroups.set(p.sig, cur);
    }
    for (const g of sigGroups.values()) {
      if (!base || g.secs > base.secs) base = g;
    }
  }

  if (!base) return { baseFpsText: "", totalCount: parsed.length, copyCount: parsed.length, convertList: [] };

  const convertList = [];
  for (const p of parsed) {
    const sameDeep = base.isDeep && p.eligibleDeep && p.cFps === base.fps && p.hash === base.hash && p.bf === base.bf;
    const sameSig = !base.isDeep && p.sig === base.key;
    const sameSr = !p.sr || !base.sr || p.sr === base.sr;
    if ((sameDeep || sameSig) && sameSr) continue;

    let reason;
    const fpsCmp = p.cFps || p.fps;
    if (fpsCmp && base.fps && fpsCmp !== base.fps) {
      const fpsTxt = fmtFps(p.fps);
      reason = !sameSr ? `${fpsTxt}fps/${p.sr}Hz` : `${fpsTxt}fps`;
    } else if (base.isDeep && p.eligibleDeep && (p.hash !== base.hash || p.bf !== base.bf)) {
      reason = "編碼參數不同";
    } else if (!sameSr && p.codec === base.codec && p.size === base.size && p.pixFmt === base.pixFmt) {
      reason = `聲音 ${p.sr}Hz`;
    } else {
      reason = "規格不同";
    }
    convertList.push({ label: p.label, reason });
  }

  return {
    baseFpsText: fmtFps(base.fps),
    totalCount: parsed.length,
    copyCount: parsed.length - convertList.length,
    convertList,
  };
}

// --- 完成提示：提示框＋提示音 ---
// 提示音用 Web Audio 即時合成（正弦／三角波＋音量包絡），不用音效檔。每個音：[相對開始秒數, Hz, 長度秒, 波形]

const CHIMES = {
  chime: { name: "叮咚", notes: [[0, 1046.5, 0.5, "sine"], [0.16, 784, 0.7, "sine"]] },
  bell: { name: "清脆鈴聲", notes: [[0, 1318.5, 0.9, "sine"], [0, 2637, 0.5, "sine"]] },
  rise: { name: "上揚三音", notes: [[0, 523.3, 0.25, "triangle"], [0.11, 659.3, 0.25, "triangle"], [0.22, 784, 0.5, "triangle"]] },
  pop: { name: "柔和泡泡", notes: [[0, 587.3, 0.18, "sine"], [0.09, 880, 0.3, "sine"]] },
  done: { name: "完成小號", notes: [[0, 523.3, 0.14, "triangle"], [0.14, 523.3, 0.14, "triangle"], [0.28, 784, 0.6, "triangle"]] },
};

let audioCtx = null;
let noticeAbort = null;

function playChime(id = settings?.notify_sound_id, volume = settings?.notify_volume ?? 60) {
  const chime = CHIMES[id] || CHIMES.chime;
  try {
    audioCtx ||= new AudioContext();
    const now = audioCtx.currentTime + 0.02;
    const peak = Math.max(0, Math.min(1, volume / 100)) * 0.35;
    for (const [at, freq, len, type] of chime.notes) {
      const osc = audioCtx.createOscillator();
      const gain = audioCtx.createGain();
      osc.type = type;
      osc.frequency.value = freq;
      gain.gain.setValueAtTime(0.0001, now + at);
      gain.gain.exponentialRampToValueAtTime(Math.max(peak, 0.0001), now + at + 0.012);
      gain.gain.exponentialRampToValueAtTime(0.0001, now + at + len);
      osc.connect(gain).connect(audioCtx.destination);
      osc.start(now + at);
      osc.stop(now + at + len + 0.05);
    }
  } catch (e) {
    // 沒有音效裝置也不影響使用
    console.debug("無法播放提示音", e);
  }
}

/**
 * 跳出完成提示框（設定關掉時不跳，回傳 false）。有 okText 就是詢問框，回傳使用者是否按了確定。
 * 提示音和提示框分開設定：只開提示音時照樣會響。
 */
function showNotice({ title, message, okText = "好", cancelText = null, input = null }) {
  if (settings?.notify_sound) playChime();
  if (!settings?.notify_popup) return Promise.resolve(false);
  noticeAbort?.abort();
  noticeAbort = new AbortController();
  const { signal } = noticeAbort;
  const field = $("noticeInput");
  $("noticeField").classList.toggle("hidden", !input);
  if (input) {
    $("noticeInputLabel").textContent = input.label;
    field.value = input.value ?? "";
  }
  const box = $("notice");
  $("noticeTitle").textContent = title;
  $("noticeMessage").textContent = message;
  const ok = $("noticeOk");
  const cancel = $("noticeCancel");
  ok.textContent = okText;
  cancel.textContent = cancelText || "";
  cancel.classList.toggle("hidden", !cancelText);
  // 重播勾勾動畫
  const check = box.querySelector(".notice-check");
  check.replaceWith(check.cloneNode(true));
  box.classList.remove("hidden");
  if (input) {
    field.focus();
    field.select();
  } else ok.focus();
  return new Promise((resolve) => {
    const close = (answer) => {
      noticeAbort?.abort();
      noticeAbort = null;
      box.classList.add("hidden");
      resolve(answer);
    };
    ok.addEventListener("click", () => close(input ? { value: field.value.trim() } : true), { signal });
    field.addEventListener(
      "keydown",
      (e) => {
        if (e.key === "Enter") ok.click();
      },
      { signal },
    );
    cancel.addEventListener("click", () => close(false), { signal });
    box.addEventListener(
      "click",
      (e) => {
        if (e.target === box) close(false);
      },
      { signal },
    );
    document.addEventListener(
      "keydown",
      (e) => {
        if (e.key === "Escape") close(false);
      },
      { signal },
    );
  });
}

{
  const select = $("notifySoundSelect");
  select.replaceChildren(...Object.entries(CHIMES).map(([id, c]) => new Option(c.name, id)));
  select.addEventListener("change", () => playChime(select.value, +settingsForm.elements.notify_volume.value));
  $("notifySoundTest").addEventListener("click", () =>
    playChime(select.value, +settingsForm.elements.notify_volume.value),
  );
}

function baseName(path) {
  return path.split(/[\\/]/).pop();
}

function usedDuration(c) {
  const start = Math.min(c.start ?? 0, c.info.duration);
  const end = Math.min(c.end ?? c.info.duration, c.info.duration);
  return Math.max(0, end - start);
}

/** 素材說明只留長度：輸出自動對齊素材幀率（29.97fps 或 30fps，預設 1080p 29.97）；格式衝突由快速模式那行提示。 */
function describe(info) {
  const audio = info.has_audio ? "" : " · 無聲音";
  return `${fmtTime(info.duration)}${audio}`;
}

async function probe(path, { fresh = false } = {}) {
  if (fresh || !probeCache.has(path)) probeCache.set(path, await invoke("probe_video", { path }));
  return probeCache.get(path);
}

function pickVideo() {
  return dialog.open({ multiple: false, filters: [{ name: "影片", extensions: VIDEO_EXTENSIONS }] });
}

function thumbFetchKey(path, start, duration, count) {
  return `${path}|${Math.round(Math.max(0, start) * 1000)}|${Math.round(Math.max(0, duration) * 1000)}|${count}`;
}

function clearThumbCacheForPath(path) {
  const prefix = `${path}|`;
  for (const k of [...thumbCache.keys()]) {
    if (k.startsWith(prefix)) thumbCache.delete(k);
  }
  for (const k of [...thumbPending.keys()]) {
    if (k.startsWith(prefix)) thumbPending.delete(k);
  }
}

/** 帶去重與記憶體快取的縮圖抽取：同檔同區間併發請求會共用同一次後端呼叫。 */
function fetchThumbsCached(path, start, duration, count) {
  if (!path || !(duration > 0) || !(count > 0)) return Promise.resolve([]);
  const key = thumbFetchKey(path, start, duration, count);
  if (thumbCache.has(key)) return Promise.resolve(thumbCache.get(key));
  if (thumbPending.has(key)) return thumbPending.get(key);
  const job = invoke("video_thumbnails", { path, start, duration, count })
    .then((thumbs) => {
      const list = thumbs || [];
      if (thumbPending.get(key) === job && list.length) thumbCache.set(key, list);
      return list;
    })
    .finally(() => {
      if (thumbPending.get(key) === job) thumbPending.delete(key);
    });
  thumbPending.set(key, job);
  return job;
}

/** 設定素材（path 為空就移除），完成後重畫兩個 panel（silent＝批次載入時先不重畫）。 */
async function setClip(key, path, extra = {}) {
  const { fresh = false, silent = false, ...rest } = extra;
  if (fresh && path) clearThumbCacheForPath(path);
  if (!path) delete store[key];
  else store[key] = { path, info: await probe(path, { fresh }), start: null, end: null, ...rest };
  if (!silent) panels.forEach((p) => p.refresh());
  return store[key];
}

// --- 工具狀態 ---

let ytdlpRuntimeOutdated = false;
let ytdlpRuntimeDenoMissing = false;

function openToolsSettings() {
  document.querySelector('.tab[data-page="settings"]').click();
  $("updateYtdlpBtn")?.scrollIntoView({ block: "center" });
}

for (const id of ["toolsWarning", "acYtdlpWarning"]) {
  $(id)?.addEventListener("click", (e) => {
    if (e.target.closest("button")) openToolsSettings();
  });
}

listen("ytdlp-outdated", () => {
  ytdlpRuntimeOutdated = true;
  refreshTools();
});
listen("ytdlp-deno-missing", () => {
  ytdlpRuntimeDenoMissing = true;
  refreshTools();
});

async function refreshTools() {
  const s = await invoke("tools_status");
  const ok = s.ffmpeg && s.ffprobe;
  if (s.deno) ytdlpRuntimeDenoMissing = false;
  const ytdlpOld = !!(s.ytdlp_outdated || ytdlpRuntimeOutdated);
  const denoMissing = !!(s.deno_missing || ytdlpRuntimeDenoMissing);
  const row = (name, path) =>
    mkEl("div", null, `${path ? "✓" : "✗"} ${name}：`, mkEl("span", { className: "muted", textContent: path || "未安裝" }));
  $("toolsStatus").replaceChildren(
    row("ffmpeg", s.ffmpeg),
    row("ffprobe", s.ffprobe),
    row("yt-dlp", s.ytdlp),
    row("deno", s.deno),
    ...(s.ffmpeg_outdated
      ? [mkEl("div", { className: "tools-outdated", textContent: "⚠ ffmpeg 有新的相容版本（支援較舊的 NVIDIA 顯示卡），請按「重新下載全部」" })]
      : []),
    ...(denoMissing
      ? [mkEl("div", { className: "tools-outdated", textContent: "⚠ 缺少 deno（YouTube 下載需要），請按「只更新 yt-dlp」自動安裝" })]
      : []),
    ...(ytdlpOld
      ? [mkEl("div", { className: "tools-outdated", textContent: "⚠ yt-dlp 版本過舊，請按「只更新 yt-dlp」避免 YouTube 下載失敗" })]
      : []),
  );
  const warn = $("toolsWarning");
  warn.replaceChildren(
    !ok
      ? "還沒有影片工具（ffmpeg、yt-dlp）。"
      : s.ffmpeg_outdated
        ? "影片工具需要更新（讓舊的 NVIDIA 顯示卡也能硬體加速）。"
        : denoMissing
          ? "缺少 deno 執行環境，下載 YouTube 可能失敗。"
          : "yt-dlp 版本過舊，下載 YouTube 可能失敗。",
    mkEl("button", { id: "gotoToolsBtn2", className: "small", textContent: !ok ? "前往設定下載" : "前往設定更新" }),
  );
  warn.classList.toggle("hidden", !!ok && !s.ffmpeg_outdated && !ytdlpOld && !denoMissing);
  const acWarn = $("acYtdlpWarning");
  if (acWarn) {
    acWarn.replaceChildren(
      denoMissing ? "缺少 deno 執行環境，抓 YouTube 可能失敗。" : "yt-dlp 版本過舊，抓 YouTube 可能失敗。",
      ...(s.can_install ? [mkEl("button", { type: "button", className: "small", textContent: "前往設定更新" })] : []),
    );
    acWarn.classList.toggle("hidden", !ytdlpOld && !denoMissing);
  }
  $("installToolsBtn").textContent = ok && s.ytdlp && s.deno ? "重新下載全部" : "下載工具";
  $("installToolsBtn").disabled = !s.can_install;
  $("updateYtdlpBtn").disabled = !s.can_install;
  if (!s.can_install) $("toolsMsg").textContent = "這個系統不支援自動下載，請自行安裝 ffmpeg 和 yt-dlp";
  const aiStatus = $("aiToolsStatus");
  if (aiStatus) {
    aiStatus.replaceChildren(
      mkEl(
        "div",
        null,
        s.ai_ready ? "✓ 已安裝本機 AI 模型" : "✗ 尚未下載本機 AI 模型",
        s.ai_dir ? ["：", mkEl("span", { className: "muted", textContent: s.ai_dir })] : null,
      ),
    );
  }
  const aiBtn = $("installAiBtn");
  if (aiBtn) {
    aiBtn.textContent = s.ai_ready ? "重新下載" : "下載本機 AI 模型";
    aiBtn.disabled = !s.can_install_ai;
  }
  const aiMsg = $("aiToolsMsg");
  if (aiMsg && !s.can_install_ai) {
    aiMsg.textContent = "目前只有 Windows 支援自動下載本機 AI 模型";
  }
  return s;
}

async function installTools(which) {
  const isAi = which === "ai";
  const btns = [$("installToolsBtn"), $("updateYtdlpBtn"), $("installAiBtn")].filter(Boolean);
  btns.forEach((b) => (b.disabled = true));
  const progress = $(isAi ? "aiToolsProgress" : "toolsProgress");
  const msgEl = $(isAi ? "aiToolsMsg" : "toolsMsg");
  progress?.classList.remove("hidden");
  const unlisten = await listen("tools-progress", ({ payload: p }) => {
    if (progress) progress.value = p.total ? p.downloaded / p.total : 0;
    const mb = (n) => (n / 1048576).toFixed(0);
    if (msgEl) msgEl.textContent = `下載 ${p.label}：${mb(p.downloaded)}${p.total ? ` / ${mb(p.total)}` : ""} MB`;
  });
  try {
    await invoke("install_tools", { which });
    if (!isAi && which !== "ffmpeg") {
      ytdlpRuntimeOutdated = false;
      ytdlpRuntimeDenoMissing = false;
    }
    if (msgEl) msgEl.textContent = "下載完成";
    if (!isAi && which !== "ytdlp") {
      $("encoderReport").textContent = "偵測中…";
      invoke("detect_encoder", { force: true })
        .then(showEncoderReport)
        .catch((e) => ($("encoderReport").textContent = `⚠ 偵測失敗：${e}`));
    }
  } catch (e) {
    if (msgEl) msgEl.textContent = `⚠ ${e}`;
  } finally {
    unlisten();
    progress?.classList.add("hidden");
    btns.forEach((b) => (b.disabled = false));
    await refreshTools();
  }
}

$("installToolsBtn").addEventListener("click", () => installTools("all"));
$("updateYtdlpBtn").addEventListener("click", () => installTools("ytdlp"));
$("installAiBtn")?.addEventListener("click", () => installTools("ai"));

// 設定頁的檔案／資料夾選擇按鈕
document.querySelectorAll("[data-pick]").forEach((btn) => {
  btn.addEventListener("click", async () => {
    const path = await pickVideo();
    if (!path) return;
    settingsForm.elements[btn.dataset.pick].value = path;
    settingsFieldChanged();
  });
});
document.querySelectorAll("[data-pick-dir]").forEach((btn) => {
  btn.addEventListener("click", async () => {
    const dir = await dialog.open({ directory: true, multiple: false });
    if (!dir) return;
    settingsForm.elements[btn.dataset.pickDir].value = dir;
    settingsFieldChanged();
  });
});

// --- Promo（檔案在設定裡指定；同資料夾有不同 FPS 版本時依輸入影片自動切換） ---

/** 從主體影片清單算出佔時最長的規格指紋與目標幀率（供自動挑選最佳 promo 版本）。 */
function dominantPromoTarget(clips) {
  const bySig = new Map();
  for (const c of clips) {
    const sig = c?.info?.copy_signature;
    if (!sig) continue;
    const fps = sig.split("|")[4] || "";
    const cur = bySig.get(sig) || { sig, fps, secs: 0 };
    cur.secs += usedDuration(c);
    bySig.set(sig, cur);
  }
  let best = null;
  for (const g of bySig.values()) {
    if (!best || g.secs > best.secs) best = g;
  }
  return best ? { targetSignature: best.sig, targetFps: best.fps } : { targetSignature: null, targetFps: "" };
}

async function resolvePromo(configuredPath, clips = [], { forceFps = "" } = {}) {
  const { targetSignature, targetFps } = forceFps
    ? { targetSignature: null, targetFps: forceFps }
    : dominantPromoTarget(clips);
  const res = await invoke("resolve_promo", {
    path: configuredPath,
    targetSignature,
    targetFps,
  });
  probeCache.set(res.path, res.info);
  return res;
}

let promoRefreshSeq = 0;

/** 依全集目前放入的段落更新 promo；若 45 秒 promo 切換了檔案（長度改變），回傳 true 讓呼叫端重算砍片尾切點。 */
async function refreshPromos(mainClips = [], { silent = false } = {}) {
  const mySeq = ++promoRefreshSeq;
  let promo45Changed = false;
  for (const [key, secs, path] of [
    ["promo20", 20, settings.promo_20_path],
    ["promo45", 45, settings.promo_45_path],
  ]) {
    const labels = document.querySelectorAll(`.${key}-info`);
    const show = (text) => labels.forEach((l) => (l.textContent = text));
    if (!path) {
      show(`⚠ 還沒指定 ${secs} 秒 promo，請到設定選擇檔案`);
      if (store[key]) {
        if (key === "promo45") promo45Changed = true;
        await setClip(key, null, { silent });
      }
      continue;
    }
    try {
      const res = await resolvePromo(path, mainClips);
      if (mySeq !== promoRefreshSeq) return false;
      if (store[key]?.path !== res.path) {
        if (key === "promo45") promo45Changed = true;
        await setClip(key, res.path, { silent });
      }
      const note = res.switched ? "，自動對齊" : "";
      show(`${secs} 秒：${baseName(res.path)}（${fmtTime(res.info.duration)}${note}）`);
    } catch (e) {
      if (mySeq !== promoRefreshSeq) return false;
      show(`⚠ ${secs} 秒 promo：${e}`);
    }
  }
  return promo45Changed;
}

// --- 硬體編碼偵測結果（設定頁） ---

function escapeHtml(s) {
  return s.replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" })[c]);
}

function showEncoderReport(r) {
  const lines = r.attempts.map((a) =>
    mkEl(
      "div",
      null,
      `${a.ok ? "✓" : "✗"} ${a.label}`,
      a.ok ? "：可以使用" : ["：", mkEl("span", { className: "muted", textContent: a.error || "失敗" })],
    ),
  );
  if (r.chosen === "x264") lines.push(mkEl("div", { textContent: "→ 都無法使用，改用 CPU 編碼" }));
  else if (r.attempts.length < 4) lines.push(mkEl("div", { className: "muted", textContent: "（找到可用的就不再往下測）" }));
  $("encoderReport").replaceChildren(
    mkEl("div", null, mkEl("strong", { textContent: `目前使用：${ENCODER_NAMES[r.chosen]}` })),
    ...lines,
  );
}

$("redetectEncoderBtn").addEventListener("click", async () => {
  const btn = $("redetectEncoderBtn");
  btn.disabled = true;
  $("encoderReport").textContent = "偵測中…";
  try {
    showEncoderReport(await invoke("detect_encoder", { force: true }));
  } catch (e) {
    $("encoderReport").textContent = `⚠ ${e}`;
  } finally {
    btn.disabled = false;
  }
});
