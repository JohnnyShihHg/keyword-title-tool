const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

// 只抓 video_shared.js 裡的純時間函式（不依賴 DOM／Tauri）
function loadTimeFns() {
  const src = fs.readFileSync(path.join(__dirname, "..", "src", "video_shared.js"), "utf8");
  const start = src.indexOf("function fmtTime(");
  const end = src.indexOf("// --- 完成提示");
  assert.ok(start >= 0 && end > start, "找不到 video_shared.js 的時間函式區塊");
  const ctx = vm.createContext({});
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
