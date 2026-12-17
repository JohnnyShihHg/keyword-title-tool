const { invoke } = window.__TAURI__.core;

/** 平常一集的段數；有些天會多一段，用「新增段落」加到第七段（core/src/render.rs 的 SEGMENT_COUNT、MAX_SEGMENTS） */
const BASE_SEGMENTS = 6;
const MAX_SEGMENTS = 10;
const SEG_COUNT_KIND = "docSegments"; // dayLoad／daySave：這天多加到第幾段
const DRAFT_KEY = "keyword-title-draft-v1";
const SEG_FIELDS = ["text", "time", "link", "producer"];

/** 段號的中文：1 → 一、7 → 七、10 → 十、12 → 十二 */
function segName(n) {
  const d = ["", "一", "二", "三", "四", "五", "六", "七", "八", "九"];
  if (n < 10) return d[n] ?? String(n);
  if (n < 100) return `${n < 20 ? "" : d[Math.floor(n / 10)]}十${d[n % 10]}`;
  return String(n);
}

const $ = (id) => document.getElementById(id);
const dateInput = $("date");
const output = $("output");
const segmentsEl = $("segments");

/** 讀 localStorage JSON；沒有或壞掉回傳 fallback 並記警告 */
function lsLoad(key, fallback) {
  try {
    const raw = localStorage.getItem(key);
    return raw == null ? fallback : JSON.parse(raw) ?? fallback;
  } catch (e) {
    console.warn("讀取 localStorage 失敗", key, e);
    return fallback;
  }
}

/** 寫 localStorage JSON；失敗回傳錯誤訊息並記警告，成功回傳 null */
function lsSave(key, value) {
  try {
    localStorage.setItem(key, JSON.stringify(value));
    return null;
  } catch (e) {
    console.warn("寫入 localStorage 失敗", key, e);
    return String(e);
  }
}

/** 建立 DOM 元素；props 可帶 dataset、style 物件、on（addEventListener 事件對照表）、一般屬性 */
function mkEl(tag, props, ...children) {
  const el = document.createElement(tag);
  for (const [k, v] of Object.entries(props || {})) {
    if (v == null) continue;
    if (k === "dataset") Object.assign(el.dataset, v);
    else if (k === "style" && typeof v === "object") Object.assign(el.style, v);
    else if (k === "on") Object.entries(v).forEach(([ev, fn]) => fn && el.addEventListener(ev, fn));
    else el[k] = v;
  }
  for (const ch of children.flat()) if (ch != null && ch !== false) el.append(ch);
  return el;
}

const askConfirm = (message, title, okLabel) =>
  window.__TAURI__.dialog.ask(message, { title, kind: "warning", okLabel, cancelLabel: "取消" });

// --- 依日期存的設定（手動遮罩、壓 BAR、串接、YouTube…）：全部走這兩個，不要自己再寫 localStorage ---

/** localStorage 的 key：「種類:日期」（日期空白＝today） */
function dayKey(kind) {
  return `${kind}:${dateInput.value.trim() || "today"}`;
}

/** 讀當天的設定；沒有或壞掉＝fallback */
function dayLoad(kind, fallback) {
  try {
    return JSON.parse(localStorage.getItem(dayKey(kind))) ?? fallback;
  } catch (e) {
    console.error("讀不到設定", kind, e);
    return fallback;
  }
}

/** 存當天的設定；存不進去回傳錯誤訊息（呼叫端要顯示出來），成功回傳 null */
function daySave(kind, value) {
  try {
    localStorage.setItem(dayKey(kind), JSON.stringify(value));
    return null;
  } catch (e) {
    console.error("存不了設定", kind, e);
    return String(e);
  }
}

// 全集的 YouTube 連結，放在各段最下面（新增的段落插在它前面）
const fullLinkInput = mkEl("input", { className: "link", spellcheck: false, placeholder: "全集上傳後貼上 YouTube 連結（會填在檔頭「全集」後面）", on: { input: changed } });
const fullLinkCard = mkEl("div", { className: "segment" }, mkEl("label", { className: "field link-field" }, mkEl("strong", null, "全集"), " YT 連結\n    ", fullLinkInput));
segmentsEl.appendChild(fullLinkCard);

// 「新增段落」：有第七段的日子按一下多一段，放在最後一段和全集中間
const addSegRow = mkEl("div", { className: "add-seg-row" }, mkEl("button", { id: "addSegBtn", className: "ghost small" }), mkEl("span", { className: "muted add-seg-hint", textContent: "今天有第七段才要按" }));
segmentsEl.insertBefore(addSegRow, fullLinkCard);

/** 每段的 DOM 參照：{ root, text, time, link, producer, warn }；平常六段，「新增段落」會再加 */
const segments = [];

function fillSeg(seg, data = {}) {
  for (const k of SEG_FIELDS) seg[k].value = data[k] || "";
}

function createSegment() {
  const i = segments.length;
  const root = $("segmentTpl").content.firstElementChild.cloneNode(true);
  root.querySelector(".segment-name").textContent = `第${segName(i + 1)}段`;
  const seg = { root, warn: root.querySelector(".segment-warn") };
  for (const k of SEG_FIELDS) {
    seg[k] = root.querySelector(`.${k}`);
    seg[k].addEventListener("input", changed);
  }
  if (i === 0) seg.time.title = "沒填就是 00:00:00";
  root.querySelector(".clear-seg").addEventListener("click", () => {
    fillSeg(seg);
    changed();
  });
  seg.time.addEventListener("blur", () => normalizeTime(i));
  if (i >= BASE_SEGMENTS) {
    // 多加的段落可以拿掉（只有最後一段有這顆，免得中間少一段）
    root.querySelector(".clear-seg").after(mkEl("button", { className: "ghost small remove-seg", textContent: "移除這段", on: { click: () => removeLastSegment() } }));
  }
  segmentsEl.insertBefore(root, addSegRow);
  segments.push(seg);
  return seg;
}

const segEmpty = (s) => !SEG_FIELDS.some((k) => s[k].value.trim());

/** 段數改了：按鈕文字、只有最後一段顯示「移除這段」、通知影片頁 */
function segmentsChanged() {
  const n = segments.length;
  const btn = $("addSegBtn");
  btn.textContent = `＋ 新增第${segName(n + 1)}段`;
  btn.disabled = n >= MAX_SEGMENTS;
  addSegRow.querySelector(".add-seg-hint").classList.toggle("hidden", n > BASE_SEGMENTS);
  segments.forEach((s, i) => s.root.querySelector(".remove-seg")?.classList.toggle("hidden", i !== n - 1));
  window.onSegmentCountChanged?.(n);
}

/** 段數至少 n 段（不夠就補） */
function growSegments(n) {
  const before = segments.length;
  while (segments.length < Math.min(n, MAX_SEGMENTS)) createSegment();
  if (segments.length !== before) segmentsChanged();
}

/** 拿掉後面空著的多加段落，留到 keep 段（有內容的不會拿掉） */
function trimSegments(keep) {
  const before = segments.length;
  while (segments.length > Math.max(keep, BASE_SEGMENTS) && segEmpty(segments[segments.length - 1])) {
    segments.pop().root.remove();
  }
  if (segments.length !== before) segmentsChanged();
}

/** 這天按「新增段落」加到第幾段（沒加過＝6） */
const daySegmentCount = () => Number(dayLoad(SEG_COUNT_KIND, BASE_SEGMENTS)) || BASE_SEGMENTS;

/** 存這天的段數；存失敗顯示在狀態列 */
function saveSegmentCount() {
  const err = daySave(SEG_COUNT_KIND, segments.length);
  if (err) $("status").textContent = `⚠ 段數沒存起來（重開後第${segName(segments.length)}段可能不見）：${err}`;
}

/** 換日期後：段數照那天存的（多的空段拿掉，有內容的留著） */
function applyDaySegmentCount() {
  const want = daySegmentCount();
  growSegments(want);
  trimSegments(want);
}

async function removeLastSegment() {
  const seg = segments[segments.length - 1];
  if (segments.length <= BASE_SEGMENTS) return;
  if (!segEmpty(seg) && !(await askConfirm(`第${segName(segments.length)}段有內容，確定要移除嗎？`, "移除段落", "移除"))) return;
  segments.pop().root.remove();
  segmentsChanged();
  saveSegmentCount();
  changed();
}

$("addSegBtn").addEventListener("click", () => {
  if (segments.length >= MAX_SEGMENTS) return;
  const seg = createSegment();
  segmentsChanged();
  saveSegmentCount();
  changed();
  seg.text.focus();
});

for (let i = 0; i < BASE_SEGMENTS; i++) createSegment();
segmentsChanged();

function today() {
  const d = new Date();
  const p = (n) => String(n).padStart(2, "0");
  return `${d.getFullYear()}${p(d.getMonth() + 1)}${p(d.getDate())}`;
}

/** 設定後台的值，啟動時從 Rust 端的 settings.json 載入。 */
let settings = null;

function collect() {
  return {
    date: dateInput.value.trim(),
    segments: segments.map((s) => ({ text: s.text.value, time: s.time.value, link: s.link.value, producer: s.producer.value })),
    full_link: fullLinkInput.value,
    settings,
  };
}

// --- 草稿：稿子分批進來（10 點、11 點各一次），關掉重開要還在 ---

function saveDraft() {
  // 同步狀態也存著：重開後知道上次同步到哪個版本，不會把自己寫的誤認成別人改的
  const { path, mtime, text, dirty, detached } = sync;
  lsSave(DRAFT_KEY, { ...collect(), sync: { path, mtime, text, dirty, detached } });
}

function loadDraft() {
  const draft = lsLoad(DRAFT_KEY, null);
  dateInput.value = draft?.date || today();
  growSegments(draft?.segments?.length || 0);
  (draft?.segments || []).forEach((s, i) => segments[i] && fillSeg(segments[i], s));
  fullLinkInput.value = draft?.full_link || "";
  applyDaySegmentCount(); // 先填好內容再看：有內容的多加段落不會被拿掉
  Object.assign(sync, { path: null, mtime: null, text: null, dirty: false, detached: null }, draft?.sync);
}

function hasContent() {
  return segments.some((s) => !segEmpty(s)) || !!fullLinkInput.value.trim();
}

/** 把匯入／共用資料夾讀到的內容放進各段（空的就清空）；檔案裡有第七段就多一段。 */
function applyDoc(doc) {
  growSegments(doc.segments.length);
  segments.forEach((s, i) => fillSeg(s, doc.segments[i]));
  fullLinkInput.value = doc.full_link;
  // 檔案沒有第七段、這天也沒按過新增段落：把空著的多加段落拿掉
  trimSegments(Math.max(doc.segments.length, daySegmentCount()));
}

// --- 轉換 ---

let lastRendered = null;
let renderTimer = null;
let renderSeq = 0;

/** 使用者改了內容（打字、貼上、匯入、設定）：記成還沒同步，稍後寫回共用資料夾。 */
function changed() {
  sync.rev++;
  sync.dirty = true;
  scheduleSyncWrite();
  updateSyncButtons();
  saveDraft();
  clearTimeout(renderTimer);
  renderTimer = setTimeout(refresh, 120);
}

async function refresh() {
  const seq = ++renderSeq;
  const rendered = await invoke("render_document", { doc: collect() });
  if (seq !== renderSeq) return; // 已有更新的輸入，丟掉舊結果
  lastRendered = rendered;

  // 保留使用者在預覽區的捲動位置
  const scroll = output.scrollTop;
  output.value = rendered.text;
  output.scrollTop = scroll;

  showWarnings(rendered.warnings);
  window.onDocRefreshed?.();
}

function showWarnings(warnings) {
  $("warnings").replaceChildren(...warnings.map((w) => mkEl("li", { textContent: w.segment ? `第${segName(w.segment)}段：${w.message}` : w.message })));
  $("warnSummary").textContent = warnings.length ? `⚠ ${warnings.length} 項待確認` : "";

  segments.forEach((s, i) => {
    const mine = warnings.filter((w) => w.segment === i + 1);
    s.warn.textContent = mine.length ? `⚠ ${mine.length}` : "";
    s.warn.title = mine.map((w) => w.message).join("\n");
    s.time.classList.toggle("invalid", s.time.value.trim() !== "" && lastRendered?.times[i] == null);
  });
  dateInput.classList.toggle("invalid", warnings.some((w) => w.segment == null));
}

/** 離開時間欄時把 2708、27:08 之類的寫法統一成 00:27:08。 */
async function normalizeTime(i) {
  await refresh();
  const t = lastRendered?.times[i];
  if (t && segments[i].time.value !== t) {
    segments[i].time.value = t;
    saveDraft();
  }
}

// --- 按鈕 ---

function flash(msg) {
  const status = $("status");
  status.textContent = msg;
  clearTimeout(flash.timer);
  flash.timer = setTimeout(() => (status.textContent = ""), 2500);
}

$("copyBtn").addEventListener("click", async () => {
  try {
    await navigator.clipboard.writeText(output.value);
    flash("已複製");
  } catch (e) {
    console.warn("剪貼簿複製失敗，改全選", e);
    output.select();
    flash("自動複製失敗，已全選，請按 Ctrl+C");
  }
});

$("saveBtn").addEventListener("click", async () => {
  try {
    // 開了同步就預設開在共用資料夾的當天資料夾；存到那裡就等於建立了今天的 txt，開始自動同步
    const dir = syncOn() && sync.path ? sync.path.replace(/[\\/][^\\/]*$/, "") : null;
    const saved = await invoke("save_text_file", { date: dateInput.value.trim(), content: output.value, dir });
    if (saved) {
      flash("已存檔");
      if (syncOn() && sync.path) await syncAfterSave(saved);
    }
  } catch (e) {
    flash(`存檔失敗：${e}`);
  }
});

$("todayBtn").addEventListener("click", () => {
  dateInput.value = today();
  applyDaySegmentCount();
  changed();
  syncOpenSoon();
});

dateInput.addEventListener("input", () => {
  applyDaySegmentCount();
  changed();
  syncOpenSoon();
});

// 匯入之前匯出的 txt：日期、各段（由上往下 1–6，有第七段就到 7）、時間、YT 連結；檔案裡空的就留空
$("importBtn").addEventListener("click", async () => {
  const path = await window.__TAURI__.dialog.open({ multiple: false, filters: [{ name: "文字檔", extensions: ["txt"] }] });
  if (!path) return;
  let doc;
  try {
    doc = await invoke("import_text_file", { path, settings });
  } catch (e) {
    $("status").textContent = `⚠ ${e}`;
    return;
  }
  if (hasContent() && !(await askConfirm("匯入會覆蓋目前各段的內容、時間和 YT 連結，確定嗎？", "匯入 txt", "匯入"))) return;
  if (doc.date) dateInput.value = doc.date;
  applyDoc(doc);
  changed();
  const count = doc.segments.filter((s) => s.text).length;
  $("status").textContent = `已匯入 ${count} 段：${path.split(/[\\/]/).pop()}`;
});

// 清空全部前用系統對話框確認（不用 window.confirm()，它在 WebView 裡會卡住）
$("clearAllBtn").addEventListener("click", async () => {
  // 在影片頁按：清空目前這邊（單集或全集）的影片，不動文稿
  if (!$("page-video").classList.contains("hidden") && window.onClearVideo) return window.onClearVideo();
  const shared = syncOn() ? "\n\n只清空這台電腦畫面上的卡片，共用資料夾的 txt 不會動；之後要按「載入」才會再同步。" : "";
  if (!(await askConfirm(`確定要清空各段的內容、時間和 YT 連結嗎？${shared}`, "清空全部", "清空"))) return;
  segments.forEach((s) => fillSeg(s));
  fullLinkInput.value = "";
  dateInput.value = today();
  applyDaySegmentCount();
  changed();
  await syncDetach();
});

// --- 一次貼上：整批文稿依序放進還空著的段落 ---
// 製作單位 10 點、11 點各給一批，每批都從「一段」開始編號，所以不看段號、只看哪幾段還空著。

const batchPanel = $("batchPanel");
const batchText = $("batchText");
let batchUndo = null;

function openBatch(open) {
  batchPanel.classList.toggle("hidden", !open);
  batchText.value = "";
  if (open) {
    segmentsEl.scrollTop = 0;
    batchText.focus();
  }
}

function showBatchResult(text, undoable) {
  $("batchResultText").textContent = text;
  $("batchUndoBtn").classList.toggle("hidden", !undoable);
  $("batchResult").classList.remove("hidden");
  clearTimeout(showBatchResult.timer);
  showBatchResult.timer = setTimeout(() => {
    $("batchResult").classList.add("hidden");
    batchUndo = null;
  }, 30000);
}

async function applyBatch() {
  const parts = await invoke("split_batch", { text: batchText.value });
  if (!parts.length) return batchText.focus();
  const empty = segments.map((s, i) => (s.text.value.trim() ? -1 : i)).filter((i) => i >= 0);
  if (!empty.length) {
    openBatch(false);
    return showBatchResult("⚠ 每段都已經有內容，沒有空的段落可以放（今天有第七段就先按「新增段落」）", false);
  }
  batchUndo = segments.map((s) => s.text.value);
  const used = empty.slice(0, parts.length);
  used.forEach((seg, k) => (segments[seg].text.value = parts[k]));
  openBatch(false);
  changed();
  const names = used.map((i) => segName(i + 1)).join("、");
  const extra = parts.length - used.length;
  showBatchResult(`已帶入第${names}段` + (extra > 0 ? `，⚠ 還有 ${extra} 段沒有空位放（今天有第七段就先按「新增段落」再貼一次）` : ""), true);
}

$("batchBtn").addEventListener("click", () => openBatch(batchPanel.classList.contains("hidden")));
$("batchCancelBtn").addEventListener("click", () => openBatch(false));
$("batchApplyBtn").addEventListener("click", applyBatch);
// 貼上就自動帶入（等貼上的文字進到輸入框再處理）
batchText.addEventListener("paste", () => setTimeout(applyBatch, 0));
batchText.addEventListener("keydown", (e) => {
  if (e.key === "Escape") openBatch(false);
  if (e.key === "Enter" && (e.ctrlKey || e.metaKey)) applyBatch();
});
$("batchUndoBtn").addEventListener("click", () => {
  if (!batchUndo) return;
  batchUndo.forEach((text, i) => {
    if (segments[i]) segments[i].text.value = text;
  });
  batchUndo = null;
  changed();
  showBatchResult("已復原", false);
});

// --- 分頁 ---

document.querySelectorAll(".tab").forEach((tab) => {
  tab.addEventListener("click", () => {
    document.querySelectorAll(".tab").forEach((t) => t.classList.toggle("active", t === tab));
    document.querySelectorAll(".page").forEach((p) => p.classList.toggle("hidden", p.id !== `page-${tab.dataset.page}`));
  });
});

// 舊版 WebView 不支援 field-sizing 時：文稿輸入框自己量高度（打字時、程式改內容後都要跟上，所以每半秒也看一次）
if (!CSS.supports("field-sizing", "content")) {
  const fitText = (el) => {
    el.style.height = "auto";
    el.style.height = `${el.scrollHeight + 2}px`;
  };
  document.addEventListener("input", (e) => {
    if (e.target.matches?.(".segment .text")) fitText(e.target);
  });
  const seen = new WeakMap();
  setInterval(() => {
    for (const el of document.querySelectorAll(".segment .text")) {
      if (seen.get(el) !== el.value) {
        seen.set(el, el.value);
        fitText(el);
      }
    }
  }, 500);
}
