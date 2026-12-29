// 影片頁「單集」：積木清單、拖拉排序、時間軸與輸出設定。
// 依賴 app.js（invoke、$、mkEl、lsLoad、lsSave、settings、lastRendered、segName）、
// video_shared.js（listen、dialog、store、fmtPrecise、formatPreciseInput、parsePreciseTime、baseName、usedDuration、describe、pickVideo、setClip）、
// video_panel.js（createPanel）。

const BLOCKS_KEY = "keyword-title-blocks-v1";
const BLOCK_TYPES = {
  video: { label: "影片檔", kind: "main" },
  yt: { label: "YT 影片", kind: "yt" },
  promo20: { label: "Promo 20 秒", kind: "promo" },
  promo45: { label: "Promo 45 秒", kind: "promo" },
  flash: { label: "⚡ 閃白", kind: "flash" },
};
const PRESETS = {
  basic: ["video", "promo45"],
  yt: ["video", "flash", "yt", "promo45"],
};

/** @type {{id: string, type: string, path?: string, url?: string, startText?: string, endText?: string, gainText?: string, status?: string}[]} */
let blocks = [];
let blockSeq = 0;
const newId = () => `b${Date.now().toString(36)}${blockSeq++}`;

function saveBlocks() {
  const plain = blocks.map(({ id, type, path, url, startText, endText, gainText }) => ({ id, type, path, url, startText, endText, gainText }));
  lsSave(BLOCKS_KEY, plain);
}

function promoPath(type) {
  return type === "promo20" ? settings?.promo_20_path : type === "promo45" ? settings?.promo_45_path : "";
}

/** 影片積木的音量增益（dB）。沒填過就跟設定頁的預設（剪映 +6）；YT、promo 已經加過，不再加。 */
function blockGain(b) {
  if (b.type !== "video") return 0;
  const v = parseFloat(b.gainText);
  return Number.isFinite(v) ? Math.min(20, Math.max(-20, v)) : (settings?.audio_gain_db ?? 6);
}

/** 依積木順序組出 timeline / 輸出用的序列。 */
function blockSequence() {
  const items = [];
  let flashPending = false;
  for (const b of blocks) {
    if (b.type === "flash") {
      if (items.length) flashPending = true;
      continue;
    }
    if (!store[b.id]) continue;
    const t = BLOCK_TYPES[b.type];
    const label = b.type === "video" && store[b.id] ? baseName(store[b.id].path).replace(/\.[^.]+$/, "") : t.label;
    items.push({ key: b.id, label, kind: t.kind, join: flashPending ? "flash" : "cut", gain_db: blockGain(b) });
    flashPending = false;
  }
  return items;
}

/** 閃白積木有沒有作用：前後都要有影片積木（中間不能隔另一個閃白）。 */
function flashIsEffective(index) {
  const prev = blocks[index - 1];
  const next = blocks[index + 1];
  return !!(prev && next && prev.type !== "flash" && next.type !== "flash");
}

function addBlock(type, at = blocks.length) {
  const b = { id: newId(), type, startText: "", endText: "" };
  blocks.splice(at, 0, b);
  if (type === "promo20" || type === "promo45") loadPromoBlock(b);
  renderBlocks();
  saveBlocks();
  return b;
}

function singleMainClips() {
  const videos = blocks.filter((b) => b.type === "video" && store[b.id]).map((b) => store[b.id]);
  if (videos.length) return videos;
  return blocks.filter((b) => b.type === "yt" && store[b.id]).map((b) => store[b.id]);
}

async function loadPromoBlock(b) {
  const path = promoPath(b.type);
  if (!path) {
    b.status = `⚠ 還沒指定 ${b.type === "promo20" ? 20 : 45} 秒 promo，請到設定選擇檔案`;
    await setClip(b.id, null);
  } else {
    try {
      const forceFps = $("singleForceStandard")?.checked ? "30000/1001" : "";
      const res = await resolvePromo(path, singleMainClips(), { forceFps });
      if (store[b.id]?.path !== res.path) await setClip(b.id, res.path);
      b.status = `${baseName(res.path)} · ${describe(res.info)}${res.switched ? "（自動對齊）" : ""}`;
    } catch (e) {
      b.status = `⚠ ${e}`;
    }
  }
  renderBlocks();
}

async function syncSinglePromos() {
  for (const b of blocks) {
    if (b.type === "promo20" || b.type === "promo45") await loadPromoBlock(b);
  }
}

async function loadFileBlock(b, path) {
  b.path = path;
  b.status = "讀取中…";
  renderBlocks();
  try {
    const trim = await readTrim(b);
    await setClip(b.id, path, { start: trim.start, end: trim.end });
    b.status = `${baseName(path)} · ${describe(store[b.id].info)}`;
    await syncSinglePromos();
  } catch (e) {
    b.status = `⚠ ${e}`;
    await setClip(b.id, null);
  }
  renderBlocks();
  saveBlocks();
}

async function downloadYtBlock(b) {
  if (!b.url?.trim()) {
    b.status = "請先貼上 YouTube 連結";
    return renderBlocks();
  }
  b.status = "下載中…";
  b.downloading = true;
  renderBlocks();
  const unlisten = await listen("yt-progress", ({ payload }) => {
    const el = document.querySelector(`[data-block="${b.id}"] .block-status`);
    if (el) el.textContent = `下載中 ${payload.percent.toFixed(0)}%`;
  });
  try {
    const path = await invoke("download_youtube", { url: b.url });
    await loadFileBlock(b, path);
  } catch (e) {
    b.status = `⚠ ${e}`;
  } finally {
    unlisten();
    b.downloading = false;
    renderBlocks();
  }
}

/** 讀積木的開始／結束時間；格式錯誤時 ok 為 false。 */
async function readTrim(b) {
  // 和全集切點同一套：0456、04:56、00:04:55.49 都可以；空白＝從頭／到結尾
  const parse = (text) => {
    if (!String(text ?? "").trim()) return { ok: true, value: null };
    const value = parsePreciseTime(text);
    return value == null ? { ok: false, value: null, error: `時間格式不對：${text}` } : { ok: true, value };
  };
  const [s, e] = [parse(b.startText), parse(b.endText)];
  return { ok: s.ok && e.ok, start: s.value, end: e.value, error: s.error || e.error };
}

async function applyTrim(b) {
  const trim = await readTrim(b);
  const card = document.querySelector(`[data-block="${b.id}"]`);
  card?.querySelectorAll(".time").forEach((i) => i.classList.toggle("invalid", !trim.ok));
  if (!trim.ok || !store[b.id]) return trim.ok;
  store[b.id].start = trim.start;
  store[b.id].end = trim.end;
  if (usedDuration(store[b.id]) <= 0) {
    card?.querySelectorAll(".time").forEach((i) => i.classList.add("invalid"));
    return false;
  }
  single.refresh();
  return true;
}

function moveBlock(from, to) {
  if (to < 0 || to >= blocks.length || from === to) return;
  const [b] = blocks.splice(from, 1);
  blocks.splice(to, 0, b);
  renderBlocks();
  saveBlocks();
  single.refresh();
}

// 積木排序用滑鼠事件自己做：Tauri 的原生拖放要開著才能從檔案總管拖影片進來，
// 開著時 WebView 收不到 HTML5 的 dragover/drop，原本的 draggable 排序就會失效。
let reorder = null;

function blockIndexAt(x, y) {
  const card = document.elementFromPoint(x, y)?.closest?.("#blockList .block");
  return card ? blocks.findIndex((b) => b.id === card.dataset.block) : -1;
}

document.addEventListener("pointermove", (ev) => {
  if (!reorder) return;
  if (!reorder.moving && Math.hypot(ev.clientX - reorder.x, ev.clientY - reorder.y) < 6) return;
  reorder.moving = true;
  reorder.card.classList.add("dragging");
  document.querySelectorAll("#blockList .drop-target").forEach((c) => c.classList.remove("drop-target"));
  const to = blockIndexAt(ev.clientX, ev.clientY);
  if (to >= 0 && to !== reorder.from) $("blockList").children[to]?.classList.add("drop-target");
});

document.addEventListener("pointerup", (ev) => {
  if (!reorder) return;
  const { from, moving, card } = reorder;
  reorder = null;
  card.classList.remove("dragging");
  document.querySelectorAll("#blockList .drop-target").forEach((c) => c.classList.remove("drop-target"));
  if (moving) {
    const to = blockIndexAt(ev.clientX, ev.clientY);
    if (to >= 0) moveBlock(from, to);
  }
});

function renderBlocks() {
  const list = $("blockList");
  if (!blocks.length) {
    list.replaceChildren(mkEl("div", { className: "block-empty muted", textContent: "還沒有積木。用上面的「加入」或「常用組合」開始。" }));
    single.refresh();
    return;
  }
  const makeHead = (t) => [
    mkEl("span", { className: "block-grip", title: "按住拖拉調整順序", textContent: "⋮⋮" }),
    mkEl("strong", { className: "block-title", textContent: t.label }),
  ];
  const makeTools = () => [
    mkEl("span", { className: "spacer" }),
    mkEl("button", { className: "ghost small", dataset: { act: "up" }, title: "上移", textContent: "↑" }),
    mkEl("button", { className: "ghost small", dataset: { act: "down" }, title: "下移", textContent: "↓" }),
    mkEl("button", { className: "ghost small danger", dataset: { act: "remove" }, title: "移除", textContent: "✕" }),
  ];
  list.replaceChildren(
    ...blocks.map((b, i) => {
      const t = BLOCK_TYPES[b.type];
      const children =
        b.type === "flash"
          ? [
              ...makeHead(t),
              mkEl("span", { className: "muted", textContent: `${settings?.transition_secs ?? 0.5} 秒` }),
              !flashIsEffective(i) && mkEl("span", { className: "block-warn", textContent: "⚠ 前後都要有影片才有作用" }),
              ...makeTools(),
            ]
          : [
              mkEl(
                "div",
                { className: "block-row" },
                ...makeHead(t),
                b.type === "video" &&
                  mkEl("button", { className: "ghost small", dataset: { act: "pick" }, textContent: b.path ? "換檔案…" : "選擇檔案…" }),
                b.type === "yt" && [
                  mkEl("input", { className: "grow yt-url", dataset: { field: "url" }, placeholder: "貼上 YouTube 連結", value: b.url || "" }),
                  mkEl("button", { className: "ghost small", dataset: { act: "download" }, disabled: !!b.downloading, textContent: "下載" }),
                ],
                ...makeTools(),
              ),
              mkEl(
                "div",
                { className: "block-row" },
                (b.type === "video" || b.type === "yt") && [
                  mkEl("label", { className: "field" }, "開始 ", mkEl("input", { className: "time", dataset: { field: "startText" }, placeholder: "00:00:00", value: b.startText || "" })),
                  mkEl("label", { className: "field" }, "結束 ", mkEl("input", { className: "time", dataset: { field: "endText" }, placeholder: "到結尾", value: b.endText || "" })),
                ],
                b.type === "video" &&
                  mkEl(
                    "label",
                    { className: "field", title: "剪映的 +6 就是 +6dB，會自動加限幅器不爆音；0＝不調整。只加在這段，YT、promo 不加" },
                    "音量 + ",
                    mkEl("input", { className: "gain", dataset: { field: "gainText" }, type: "number", min: "-20", max: "20", step: "0.5", value: String(blockGain(b)) }),
                    " dB",
                  ),
                (() => {
                  const statusText = b.status || (b.type === "video" ? "尚未選擇" : "");
                  const isErr = statusText.startsWith("⚠");
                  return mkEl("span", {
                    className: `block-status vinfo ${isErr ? "bad" : "muted"}`,
                    textContent: statusText,
                    title: statusText,
                  });
                })(),
              ),
            ];
      const commitTimeInput = (input) => {
        if (!input.classList?.contains("time") || !input.dataset?.field) return;
        const formatted = formatPreciseInput(input.value);
        if (formatted !== input.value) {
          input.value = formatted;
          b[input.dataset.field] = formatted;
          saveBlocks();
        }
        clearTimeout(b.trimTimer);
        applyTrim(b);
      };
      const card = mkEl(
        "div",
        {
          className: `block block-${b.type}`,
          dataset: { block: b.id },
          on: {
            click: async (ev) => {
              const act = ev.target.dataset?.act;
              if (!act) return;
              if (act === "up") moveBlock(i, i - 1);
              else if (act === "down") moveBlock(i, i + 1);
              else if (act === "remove") {
                const removedType = b.type;
                blocks.splice(i, 1);
                delete store[b.id];
                renderBlocks();
                saveBlocks();
                if (removedType === "video" || removedType === "yt") await syncSinglePromos();
                single.refresh();
              } else if (act === "pick") {
                const path = await pickVideo();
                if (path) loadFileBlock(b, path);
              } else if (act === "download") downloadYtBlock(b);
            },
            input: (ev) => {
              const input = ev.target;
              if (!input.dataset?.field) return;
              b[input.dataset.field] = input.value;
              saveBlocks();
              if (input.classList.contains("gain")) single.refresh();
              if (input.classList.contains("time")) {
                clearTimeout(b.trimTimer);
                b.trimTimer = setTimeout(() => applyTrim(b), 500);
              }
            },
            focusout: (ev) => commitTimeInput(ev.target),
            keydown: (ev) => {
              if (ev.key === "Enter") commitTimeInput(ev.target);
            },
            pointerdown: (ev) => {
              // 在輸入框、按鈕上按下是操作它們，不是搬積木
              if (ev.button !== 0 || ev.target.closest("input, button, a, select, textarea")) return;
              reorder = { from: i, card, x: ev.clientX, y: ev.clientY, moving: false };
            },
          },
        },
        ...children,
      );
      return card;
    }),
  );
  single.refresh();
}

const single = createPanel("single", blockSequence, () => $("partSelect").value, {
  setEnd: async (item, end) => {
    const b = blocks.find((x) => x.id === item.key);
    if (!b) return;
    b.endText = fmtPrecise(end);
    const input = document.querySelector(`[data-block="${b.id}"] [data-field="endText"]`);
    if (input) input.value = b.endText;
    saveBlocks();
    await applyTrim(b);
  },
  forceStandard: () => !!$("singleForceStandard")?.checked,
  autoOpenTrim: true,
});

$("singleForceStandard")?.addEventListener("change", async () => {
  await syncSinglePromos();
  single.refresh();
});

document.querySelectorAll("[data-add]").forEach((btn) =>
  btn.addEventListener("click", async () => {
    const b = addBlock(btn.dataset.add);
    if (b.type === "video") {
      const path = await pickVideo();
      if (path) loadFileBlock(b, path);
    }
  }),
);

document.querySelectorAll("[data-preset]").forEach((btn) =>
  btn.addEventListener("click", async () => {
    blocks.forEach((b) => delete store[b.id]);
    blocks = [];
    PRESETS[btn.dataset.preset].forEach((type) => addBlock(type));
    const first = blocks.find((b) => b.type === "video");
    const path = first && (await pickVideo());
    if (path) loadFileBlock(first, path);
  }),
);

function clearBlocks() {
  blocks.forEach((b) => delete store[b.id]);
  blocks = [];
  renderBlocks();
  saveBlocks();
  $("singleStatus").textContent = "";
}

$("clearBlocksBtn").addEventListener("click", async () => {
  if (!blocks.length) return;
  const ok = await dialog.ask("確定要移除單集的所有積木嗎？", { title: "全部移除", kind: "warning", okLabel: "移除", cancelLabel: "取消" });
  if (ok) clearBlocks();
});

/** 啟動時還原上次的積木（影片檔重新讀取；找不到的檔案會標示錯誤）。 */
async function restoreBlocks() {
  const saved = lsLoad(BLOCKS_KEY, []);
  blocks = Array.isArray(saved) && saved.length ? saved : PRESETS.basic.map((type) => ({ id: newId(), type, startText: "", endText: "" }));
  renderBlocks();
  for (const b of blocks) {
    if (b.type !== "promo20" && b.type !== "promo45" && b.path) await loadFileBlock(b, b.path);
  }
  await syncSinglePromos();
}

function refreshPartOptions() {
  const select = $("partSelect");
  const current = select.value;
  const parts = lastRendered?.parts || [];
  select.replaceChildren(
    new Option(parts.length ? "選擇段落…" : "（文稿頁還沒有段落）", ""),
    ...parts.map((p) => new Option(`第${segName(p.number)}段：${p.title_line}`, singleDefaultName(p.number))),
  );
  if (parts.some((p) => singleDefaultName(p.number) === current)) select.value = current;
}

/** 單集檔名＝文稿日期的月日－段號，例如 1021-3（和全集的 1021全集 同一套日期）。 */
function singleDefaultName(n) {
  const d = $("date").value.trim();
  return `${/^\d{8}$/.test(d) ? d.slice(4) : d}-${n}`;
}

$("partSelect").addEventListener("change", () => {
  if ($("partSelect").value) $("singleName").value = $("partSelect").value;
});

$("singleRenderBtn").addEventListener("click", () =>
  single.render($("singleName"), async () => {
    if (!blockSequence().length) return "請先加入影片積木並選擇檔案";
    for (const b of blocks) {
      const name = BLOCK_TYPES[b.type].label;
      if (b.type === "video" && !store[b.id]) return `有一塊「${name}」還沒選檔案，請選擇或移除`;
      if (b.type === "yt" && !store[b.id]) return "有一塊「YT 影片」還沒下載，請按「下載」或移除";
      if ((b.type === "promo20" || b.type === "promo45") && !store[b.id]) return `請先在設定指定「${name}」的檔案`;
      if ((b.type === "video" || b.type === "yt") && !(await applyTrim(b))) return `「${name}」的開始／結束時間有誤`;
    }
    return null;
  }),
);
