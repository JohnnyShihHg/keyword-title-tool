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
