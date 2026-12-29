const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

// 只抓 video_shared.js 裡的純時間／切點播放函式（不依賴 DOM／Tauri）
function loadTimeFns() {
  const src = fs.readFileSync(path.join(__dirname, "..", "src", "video_shared.js"), "utf8");
  const start = src.indexOf("function fmtTime(");
  const end = src.indexOf("// --- 完成提示");
  assert.ok(start >= 0 && end > start, "找不到 video_shared.js 的時間函式區塊");
  const ctx = vm.createContext({
    CUT_PREVIEW_SECS: 3,
    CUT_PLAY_END_MARGIN_SECS: 0.02,
    THUMB_POOL_SHORT_SECS: 60,
    THUMB_POOL_MEDIUM_SECS: 300,
    THUMB_POOL_LONG_SECS: 1200,
    THUMB_RANGE_QUANT_SECS: 5,
    THUMB_MIN_DISTINCT_IN_RANGE: 3,
    THUMB_REFINE_COVERAGE_RATIO: 0.6,
    THUMB_RANGE_MAX_COUNT: 12,
  });
  vm.runInContext(src.slice(start, end), ctx);
  return ctx;
}

test("手動輸入的切點時間會統一成和自動偵測相同的 00:00:00.00 格式", () => {
  const { fmtPrecise, formatPreciseInput } = loadTimeFns();

  // 自動偵測輸出的標準樣態
  assert.equal(fmtPrecise(296.43), "00:04:56.43");

  // 各種手動寫法都轉成 HH:MM:SS.cc
  assert.equal(formatPreciseInput("0456"), "00:04:56.00");
  assert.equal(formatPreciseInput("456"), "00:04:56.00");
  assert.equal(formatPreciseInput("0456.43"), "00:04:56.43");
  assert.equal(formatPreciseInput("04:56"), "00:04:56.00");
  assert.equal(formatPreciseInput("4:56.5"), "00:04:56.50");
  assert.equal(formatPreciseInput("015620"), "01:56:20.00");
  assert.equal(formatPreciseInput("1:56:20.1"), "01:56:20.10");
  assert.equal(formatPreciseInput("０４：５６．４３"), "00:04:56.43");
  assert.equal(formatPreciseInput("  0456  "), "00:04:56.00");

  // 已經是偵測格式時不變
  assert.equal(formatPreciseInput("00:15:20.43"), "00:15:20.43");

  // 空白清成空字串；錯誤格式保留原字方便使用者修改
  assert.equal(formatPreciseInput(""), "");
  assert.equal(formatPreciseInput("   "), "");
  assert.equal(formatPreciseInput("0475"), "0475");
  assert.equal(formatPreciseInput("abc"), "abc");
  assert.equal(formatPreciseInput("1234567"), "1234567");
});

test("閃白偵測上限會避開片尾 45 秒 promo（重現 12/17 第一段誤抓 promo 內白閃）", () => {
  const { flashSearchUntil } = loadTimeFns();

  // 20261217-1.mp4 總長 1657.768s，45 秒 promo 長 45.047s，裡面第 14.8s（1627.6s）有白閃
  const until = flashSearchUntil(1657.768, 45.047);
  assert.ok(until != null);
  assert.ok(until < 1657.768 - 45.047, "上限必須早於片尾 promo 起點");
  assert.ok(until < 1627.6, "不可掃進 promo 第 14.8 秒的白閃");

  // 沒設 promo 或片長比 promo 短時不加限制
  assert.equal(flashSearchUntil(1657.768, null), null);
  assert.equal(flashSearchUntil(30, 45.047), null);
});

test("切點落在片尾 45 秒 promo 內會回報預計殘留秒數，正常砍片尾與小幅微調不誤報", () => {
  const { promoTailOverlapSecs } = loadTimeFns();
  const dur = 1657.768;
  const tail = 45.047;
  const promoStart = dur - tail; // 1612.721

  // 重現 12/17 第一段切在 1627.5s（多留約 14.8 秒 45 秒 promo）
  const bad = promoTailOverlapSecs(dur, 1627.5, tail);
  assert.ok(bad != null && Math.abs(bad - 14.779) < 0.05);

  // 取消勾選裁切（cutEnd = null）等同留下整段 45 秒 promo，也會跳警告
  const uncut = promoTailOverlapSecs(dur, null, tail);
  assert.ok(uncut != null && Math.abs(uncut - tail) < 0.05);

  // 正常砍片尾或容許範圍內（±1 秒）手動微調不誤報
  assert.equal(promoTailOverlapSecs(dur, promoStart, tail), null);
  assert.equal(promoTailOverlapSecs(dur, promoStart + 1.0, tail), null);
  assert.equal(promoTailOverlapSecs(dur, promoStart - 5.0, tail), null);
  // 第三、六段切在前面閃白處（遠早於片尾 promo）不誤報
  assert.equal(promoTailOverlapSecs(991.84, 286.0, tail), null);
});

test("砍片尾切點優先採用聲音對齊到的 promo 起點，並套用微調秒數；沒對到時回退相減", () => {
  const { computeTailCutEnd } = loadTimeFns();
  // 重現 20261217-2：片長 1114.42s、promo 45.047s，實際 promo 從 1069.283s 開始（比相減提早 90ms）
  assert.ok(Math.abs(computeTailCutEnd(1114.42, 45.047, 1069.283, 0) - 1069.283) < 1e-6);
  // 設定額外微調 +0.05s（正數多剪）、-0.05s（負數少剪）都照樣套用在起點上
  assert.ok(Math.abs(computeTailCutEnd(1114.42, 45.047, 1069.283, 0.05) - 1069.233) < 1e-6);
  assert.ok(Math.abs(computeTailCutEnd(1114.42, 45.047, 1069.283, -0.05) - 1069.333) < 1e-6);
  // 未偵測到（null）時回退為片長 − (promo 長 + 微調)
  assert.ok(Math.abs(computeTailCutEnd(1114.42, 45.047, null, 0) - (1114.42 - 45.047)) < 1e-6);
  assert.ok(Math.abs(computeTailCutEnd(1114.42, 45.047, null, 0.12) - (1114.42 - 45.167)) < 1e-6);
});

test("上半切點播放計畫：正確計算前後 3 秒範圍、無縫切換至下一段、閃白不透明度與片尾停止", () => {
  const { buildCutPreviewPlan, cutPreviewFlashOpacity, cutPreviewPhaseAction } = loadTimeFns();

  // 一般接點（第三段 00:04:46.27 → 第四段開頭，接 0.5 秒閃白）
  const plan = buildCutPreviewPlan({
    startA: 0,
    endA: 286.27,
    hasNext: true,
    startB: 0,
    endB: 2254.33,
    flash: true,
    transitionSecs: 0.5,
    previewSecs: 3,
  });
  assert.equal(plan.playFromA, 283.27);
  assert.equal(plan.stopAtA, 286.27);
  assert.equal(plan.hasNext, true);
  assert.equal(plan.playFromB, 0);
  assert.equal(plan.stopAtB, 3);
  assert.equal(plan.halfFlash, 0.25);

  // A 段播放中、到切點觸發切至 B 段、B 段播完 3 秒結束
  assert.equal(cutPreviewPhaseAction("a", 284.0, false, plan), "continue");
  assert.equal(cutPreviewPhaseAction("a", 286.25, false, plan), "switch-to-b");
  assert.equal(cutPreviewPhaseAction("a", 285.0, true, plan), "switch-to-b");
  assert.equal(cutPreviewPhaseAction("b", 1.5, false, plan), "continue");
  assert.equal(cutPreviewPhaseAction("b", 2.98, false, plan), "done");
  assert.equal(cutPreviewPhaseAction("b", 0.5, true, plan), "done");

  // 閃白在切點前 0.25s 淡入白、切點後 0.25s 淡出白
  assert.equal(cutPreviewFlashOpacity("a", 285.5, plan), 0);
  assert.ok(Math.abs(cutPreviewFlashOpacity("a", 286.145, plan) - 0.5) < 0.01);
  assert.equal(cutPreviewFlashOpacity("a", 286.27, plan), 1);
  assert.equal(cutPreviewFlashOpacity("b", 0, plan), 1);
  assert.ok(Math.abs(cutPreviewFlashOpacity("b", 0.125, plan) - 0.5) < 0.01);
  assert.equal(cutPreviewFlashOpacity("b", 0.25, plan), 0);

  // 直接接（如接 Promo）不應產生閃白
  const directPlan = buildCutPreviewPlan({
    startA: 0,
    endA: 1612.63,
    hasNext: true,
    startB: 0,
    endB: 20,
    flash: false,
    transitionSecs: 0.5,
    previewSecs: 3,
  });
  assert.equal(directPlan.halfFlash, 0);
  assert.equal(cutPreviewFlashOpacity("a", 1612.6, directPlan), 0);
  assert.equal(cutPreviewFlashOpacity("b", 0.05, directPlan), 0);

  // 沒有下一段（單集僅放一片）且片長短於 3 秒時夾到開頭、播完直接 done
  const tailOnly = buildCutPreviewPlan({
    startA: 10,
    endA: 11.5,
    hasNext: false,
    flash: true,
    transitionSecs: 0.5,
    previewSecs: 3,
  });
  assert.equal(tailOnly.playFromA, 10);
  assert.equal(tailOnly.hasNext, false);
  assert.equal(tailOnly.halfFlash, 0);
  assert.equal(cutPreviewPhaseAction("a", 11.49, false, tailOnly), "done");
});

test("全片縮圖池依單檔長度決定張數，並能從池中穩定切片不因總長或微調重抽", () => {
  const { thumbPoolCount, selectThumbsForRange, quantizedRangeRequest } = loadTimeFns();

  assert.equal(thumbPoolCount(0), 0);
  assert.equal(thumbPoolCount(45), 4);
  assert.equal(thumbPoolCount(240), 8);
  assert.equal(thumbPoolCount(900), 12);
  assert.equal(thumbPoolCount(2200), 16);

  // 模擬 12 分鐘檔案（12 張全片池），閃白切到前 3 分 12 秒（192s），要顯示 3 張
  // 池內時間點為 30, 90, 150, 210...，前 192s 已有 3 張不同圖，不需要觸發重抽
  const pool12 = Array.from({ length: 12 }, (_, i) => `img-${i}`);
  const s6 = selectThumbsForRange(pool12, 0, 720, 0, 192, 3, 720);
  assert.equal(s6.thumbs.length, 3);
  assert.deepEqual([...s6.thumbs], ["img-0", "img-1", "img-2"]);
  assert.equal(s6.distinctInRange, 3);
  assert.equal(s6.needsRefine, false);

  // 微調切點 ±0.03s 或總長改變使顯示張數由 3 變 4，仍直接從池切片
  const s6Nudged = selectThumbsForRange(pool12, 0, 720, 0, 192.03, 4, 720);
  assert.equal(s6Nudged.thumbs.length, 4);
  assert.equal(s6Nudged.needsRefine, false);

  // 重度裁切（60 分鐘影片只取中間 1 分鐘）：區間內僅 1 張（1237.5s），先回傳佔位圖並標記 needsRefine
  const pool16 = Array.from({ length: 16 }, (_, i) => `yt-${i}`);
  const heavy = selectThumbsForRange(pool16, 0, 3600, 1200, 1260, 6, 3600);
  assert.equal(heavy.thumbs.length, 6);
  assert.equal(heavy.distinctInRange, 1);
  assert.equal(heavy.needsRefine, true);

  // 量子化區間對齊 5 秒邊界：微調 1201.1 → 1201.13 仍落在同一快取桶
  const q1 = quantizedRangeRequest(1201.1, 1258.2, 3600, 6);
  const q2 = quantizedRangeRequest(1201.13, 1258.23, 3600, 6);
  assert.deepEqual({ ...q1 }, { ...q2 });
  assert.equal(q1.start, 1200);
  assert.equal(q1.duration, 60);
});

test("全集規格一致性檢查會比對編碼檔頭與 B-frame（重現 12/28 第 1、2、3、6 段預轉提示）", () => {
  const { analyzeFullSpecParity } = loadTimeFns();
  const makeInfo = (fps, sr, bf, hash) => ({
    copy_signature: `h264|Main|1920x1080|yuv420p|${fps}|aac|${sr}|2`,
    has_b_frames: bf,
    extradata_hash: hash,
  });

  // 重現 12/28 舊素材：4、5 段為基準（29.97fps, bf=0, MD5:e288cf1f...）
  const r = analyzeFullSpecParity([
    { label: "第一段", info: makeInfo("30000/1001", "48000", 2, "MD5:4b036fc8"), duration: 1611 },
    { label: "第二段", info: makeInfo("30/1", "44100", 1, "MD5:eb4159d8"), duration: 1068 },
    { label: "第三段", info: makeInfo("30000/1001", "48000", 0, "MD5:1c7b52de"), duration: 249 },
    { label: "第四段", info: makeInfo("30000/1001", "48000", 0, "MD5:e288cf1f"), duration: 2216 },
    { label: "第五段", info: makeInfo("30000/1001", "48000", 0, "MD5:e288cf1f"), duration: 735 },
    { label: "第六段", info: makeInfo("30/1", "44100", 1, "MD5:eb4159d8"), duration: 215 },
  ]);
  assert.equal(r.baseFpsText, "29.97");
  assert.equal(r.totalCount, 6);
  assert.equal(r.copyCount, 2);
  assert.deepEqual(
    [...r.convertList.map((x) => ({ label: x.label, reason: x.reason }))],
    [
      { label: "第一段", reason: "編碼參數不同" },
      { label: "第二段", reason: "30fps/44100Hz" },
      { label: "第三段", reason: "編碼參數不同" },
      { label: "第六段", reason: "30fps/44100Hz" },
    ],
  );

  // 全部同規格時不需預轉
  const allOk = analyzeFullSpecParity([
    { label: "第一段", info: makeInfo("30000/1001", "48000", 0, "MD5:e288cf1f"), duration: 1000 },
    { label: "第二段", info: makeInfo("30000/1001", "48000", 0, "MD5:e288cf1f"), duration: 1000 },
  ]);
  assert.equal(allOk.copyCount, 2);
  assert.equal(allOk.convertList.length, 0);

  // 只有音訊取樣率不同時提示聲音取樣率
  const srDiff = analyzeFullSpecParity([
    { label: "第一段", info: makeInfo("30000/1001", "48000", 0, "MD5:e288cf1f"), duration: 1000 },
    { label: "第二段", info: makeInfo("30000/1001", "44100", 0, "MD5:e288cf1f"), duration: 500 },
  ]);
  assert.deepEqual(
    [...srDiff.convertList.map((x) => ({ label: x.label, reason: x.reason }))],
    [{ label: "第二段", reason: "聲音 44100Hz" }],
  );

  // 缺 extradata_hash 時退回用 copy_signature 比對（相容舊快取）
  const fallback = analyzeFullSpecParity([
    { label: "第一段", info: { copy_signature: "h264|Main|1920x1080|yuv420p|30000/1001|aac|48000|2" }, duration: 1000 },
    { label: "第二段", info: { copy_signature: "h264|Main|1920x1080|yuv420p|30/1|aac|48000|2" }, duration: 500 },
  ]);
  assert.deepEqual(
    [...fallback.convertList.map((x) => ({ label: x.label, reason: x.reason }))],
    [{ label: "第二段", reason: "30fps" }],
  );
});
