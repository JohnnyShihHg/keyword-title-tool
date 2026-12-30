const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

function loadAutocutHelpers(state = {}) {
  const autocutSrc = fs.readFileSync(path.join(__dirname, "..", "src", "autocut.js"), "utf8");
  const s0 = autocutSrc.indexOf("function acSegCount(");
  const e0 = autocutSrc.indexOf("function acOutputDir(");
  assert.ok(s0 >= 0 && e0 > s0, "找不到 autocut.js 的動態段數函式區塊");

  const stillsSrc = fs.readFileSync(path.join(__dirname, "..", "src", "stills.js"), "utf8");
  const s1 = stillsSrc.indexOf("function acStillCode(");
  const e1 = stillsSrc.indexOf("function acParseStillMsg(");
  assert.ok(s1 >= 0 && e1 > s1, "找不到 stills.js 的 acStillCode 函式");

  const ctx = vm.createContext({
    BASE_SEGMENTS: 6,
    MAX_SEGMENTS: 10,
    acLastSegCount: 6,
    segments: Array.from({ length: 6 }, () => ({})),
    acStatus: null,
    acChains: {},
    acBars: {},
    acMasks: {},
    acStills: {},
    window: {},
    ...state,
  });
  vm.runInContext(autocutSrc.slice(s0, e0), ctx);
  vm.runInContext(stillsSrc.slice(s1, e1), ctx);
  return ctx;
}

test("自動切段頁段數隨文稿、監看狀態或第 7+ 段設定動態擴充至最多 10 段，清空後自動收合回 6 段", () => {
  const ctx = loadAutocutHelpers();
  assert.deepEqual([...ctx.acSegNums()], [1, 2, 3, 4, 5, 6]);

  // 文稿新增第七段（例如 23-2 拆兩段）
  ctx.segments = Array.from({ length: 7 }, () => ({}));
  assert.equal(ctx.acSegCount(), 7);
  assert.deepEqual([...ctx.acSegNums()], [1, 2, 3, 4, 5, 6, 7]);

  // 監看狀態（例如 mask_overrides.json splits 拆出第 8 段）
  ctx.acStatus = { segments: [{ n: 1 }, { n: 8 }] };
  assert.equal(ctx.acSegCount(), 8);

  // 第 9 段資料夾已有靜圖、預設未改動的空 acChains[7] 不會卡住收合
  ctx.segments = Array.from({ length: 6 }, () => ({}));
  ctx.acStatus = null;
  ctx.acChains = { 7: { promo: 45, yt_mode: false, videos: [] } };
  assert.equal(ctx.acSegCount(), 6);

  ctx.acStills = { 9: ["D:\\stills\\第9段\\a.jpg"] };
  assert.equal(ctx.acSegCount(), 9);

  // 上限不超過 MAX_SEGMENTS (10)
  ctx.acMasks = { 12: [{ ranges: "00:10-00:20" }] };
  assert.equal(ctx.acSegCount(), 10);
});

test("靜圖檔名 22／23／22-N／23-N 前綴解析支援動態段數（含 23-4 第 7 段）", () => {
  const ctx = loadAutocutHelpers({ segments: Array.from({ length: 7 }, () => ({})) });

  const c221 = ctx.acStillCode("22-1-開場素材01.jpg");
  assert.equal(c221.exact, 1);
  assert.equal(c221.code, "22-1");

  const c232 = ctx.acStillCode("23-2_跳傘畫面01.jpg");
  assert.equal(c232.exact, 5);
  assert.equal(c232.code, "23-2");

  const c234 = ctx.acStillCode("23-4-加段素材01.png");
  assert.equal(c234.exact, 7);
  assert.equal(c234.code, "23-4");

  const half23 = ctx.acStillCode("23-世聰-華為電動車01.jpg");
  assert.equal(half23.exact, null);
  assert.deepEqual([...half23.segs], [4, 5, 6, 7]);

  assert.equal(ctx.acStillCode("關鍵遮版(小).png"), null);
});
