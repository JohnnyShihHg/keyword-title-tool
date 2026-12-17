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
