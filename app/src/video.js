// 影片頁「全集」與頁面初始化：各段列表、閃白偵測、檔案總管拖放、章節時間回寫、輸出資料夾。
// 依賴 app.js（invoke、$、mkEl、settings、settingsForm、settingsFieldChanged、segments、segName）、
// sync.js（docAutoEdit）、video_shared.js、video_panel.js、video_single.js。

// 切點時間比對誤差門檻：1 毫秒遠小於 29.97fps 一格（約 33ms），避免浮點誤差誤判為手動修改
const MANUAL_CUT_TOLERANCE_SECS = 0.001;

const full = createPanel(
  "full",
  () => {
    const present = fullSegNums().filter((n) => store[`s${n}`]);
    const items = [];
    present.forEach((n, i) => {
      items.push({ key: `s${n}`, label: `第${segName(n)}段`, kind: "main", join: "flash", segment: n });
      // 20 秒 promo 接在第一段（缺第一段時接在第一個有選的段落）後面
      if (i === 0) items.push({ key: "promo20", label: "Promo 20 秒", kind: "promo", join: "cut" });
    });
    if (present.length) items.push({ key: "promo45", label: "Promo 45 秒", kind: "promo", join: "cut" });
    return items;
  },
  () => fullDefaultName(),
  {
    // 微調器移動切點：選「切在閃白」的段寫回時間欄；只砍片尾的段記成手動切點（不再自動砍 promo 長度）
    setEnd: async (item, end) => {
      const n = item.segment;
      if (!n) return;
      if (usesCutAt(n)) {
        const text = fmtPrecise(end);
        segTrim[n].text = text;
        segTrim[n].auto = { text, end };
        if (segRows[n].timeInput) segRows[n].timeInput.value = text;
      } else segTrim[n].manualEnd = end;
      segTrim[n].on = true;
      const box = segRows[n].el.querySelector(".seg-trim-on");
      if (box) box.checked = true;
      await applySegTrim(n);
    },
    resetEnd: async (item) => {
      const n = item.segment;
      if (!n) return;
      if (usesCutAt(n)) {
        const f = segFlash[n];
        if (f?.list[f.pick]) return useFlashCandidate(n, f.pick);
      } else segTrim[n].manualEnd = null;
      await applySegTrim(n);
    },
    isManual: (item) => {
      const n = item.segment;
      if (!n) return false;
      if (usesCutAt(n)) {
        const f = segFlash[n];
        const c = f?.list[f.pick];
        return !!c && Math.abs((store[item.key]?.end ?? 0) - c.cut) > MANUAL_CUT_TOLERANCE_SECS;
      }
      return segTrim[n].manualEnd != null;
    },
    // 正在偵測閃白或對齊片尾 promo 的段先不要預抽膠捲條，等切點就緒再抽
    isReady: (item) => {
      const n = item.segment;
      return !n || (segFlash[n]?.state !== "running" && segPromoTail[n]?.state !== "running");
    },
    renderFastInfo: (fastInfo, seq) => {
      const mains = seq.filter((item) => item.kind === "main");
      if (!mains.length) return fastInfo.replaceChildren();
      const target = dominantPromoTarget(mains.map((item) => store[item.key]));
      const baseFields = (target.targetSignature || "").split("|");
      const baseFps = baseFields[4] || "";
      const baseSr = baseFields[6] || "";
      const diff = [];
      for (const item of mains) {
        const sig = store[item.key]?.info?.copy_signature || "";
        const f = sig.split("|");
        const fps = f[4] || "";
        const sr = f[6] || "";
        if (fps !== baseFps || sr !== baseSr) {
          const fpsTxt = fps === "30000/1001" ? "29.97" : fps === "30/1" ? "30" : fps;
          const note = sr && sr !== baseSr ? `${fpsTxt}fps/${sr}Hz` : `${fpsTxt}fps`;
          diff.push(`第${segName(item.segment)}段（${note}）`);
        }
      }
      if (!diff.length) {
        fastInfo.replaceChildren(
          mkEl("span", { className: "fast-yes", textContent: "⚡ 各段規格一致，全集將走聰明直拷（只重編閃白接點）" }),
        );
      } else {
        fastInfo.replaceChildren(
          mkEl("span", { className: "fast-no", textContent: "將自動預轉異質段落再直拷：" }),
          `${diff.join("、")}與主體規格不同，輸出時會先用顯卡統一這 ${diff.length} 段。`,
        );
      }
    },
    autoOpenTrim: true,
  },
);

/** 全集預設檔名：當天日期（月日）＋全集，例如 1018全集。 */
function fullDefaultName() {
  const d = $("date").value.trim();
  return `${/^\d{8}$/.test(d) ? d.slice(4) : d}全集`;
}

// 砍掉片尾：一、二、四、五段預設砍掉 45 秒 promo 長度（＋微調）；三、六段預設切在閃白／指定時間點，可各自切換。
const CUT_AT_SEGMENTS = new Set([3, 6]);
const defaultSegMode = (n) => (CUT_AT_SEGMENTS.has(n) ? "cut" : "tail");
const newSegTrim = (n) => ({ on: true, text: "", ok: true, error: "", auto: null, manualEnd: null, mode: defaultSegMode(n) });
const segTrim = {};
const segRows = {};
/** 全集有哪幾段（跟文稿頁的段數一樣：平常 1～6，多加段落就到 7） */
const fullSegNums = () => Object.keys(segRows).map(Number).sort((a, b) => a - b);
const fullMainClips = () => fullSegNums().map((n) => store[`s${n}`]).filter(Boolean);

async function syncFullPromos({ silent = false } = {}) {
  if (!settings) return false;
  const changed = await refreshPromos(fullMainClips(), { silent });
  if (changed && !silent) {
    await applyAllSegTrims();
    detectAllSegPromoTails();
  }
  return changed;
}

function usesCutAt(n) {
  return segTrim[n].mode === "cut";
}

/** 片尾要砍的秒數＝45 秒 promo 檔的實際長度＋微調；還沒指定 promo 時回傳 null。 */
function promoTailSecs() {
  const promo = store.promo45;
  if (!promo) return null;
  return Math.max(0, promo.info.duration + (settings?.promo_tail_adjust_secs ?? 0));
}

/** 依勾選狀態算出第 n 段的結束點，寫回 store，並更新該列的說明（silent＝批次載入時由呼叫端統一重畫）。 */
async function applySegTrim(n, { silent = false } = {}) {
  const clip = store[`s${n}`];
  const t = segTrim[n];
  const row = segRows[n];
  t.ok = true;
  t.error = "";
  if (clip) {
    const duration = clip.info.duration;
    let end = null;
    if (t.on && usesCutAt(n)) {
      if (!t.text.trim()) {
        t.ok = false;
        t.error = "請填入從哪個時間點以後不要";
      } else {
        // 自動偵測的切點用精確值；畫面上的文字只到小數兩位
        end = t.auto && t.auto.text === t.text ? t.auto.end : parsePreciseTime(t.text);
        if (end == null) {
          t.ok = false;
          t.error = "時間格式不對，例如 0456（4 分 56 秒）、015620（1 小時 56 分 20 秒）或 04:56.43";
        }
        if (t.ok && !(end > 0 && end < duration)) {
          t.ok = false;
          t.error = `時間點要在 00:00:00 和檔案長度 ${fmtTime(duration)} 之間`;
        }
      }
    } else if (t.on && t.manualEnd != null) {
      // 用切點微調器調過：照手動的切點
      end = Math.min(t.manualEnd, duration);
    } else if (t.on) {
      const tail = promoTailSecs();
      const promo = store.promo45;
      if (tail == null || !promo) {
        t.ok = false;
        t.error = "請先在設定指定 45 秒 promo 檔案，才知道片尾要砍多長";
      } else {
        const aligned = detectedPromoTailStart(n);
        end = computeTailCutEnd(duration, promo.info.duration, aligned, settings?.promo_tail_adjust_secs ?? 0);
        if (!(end > 0)) {
          t.ok = false;
          t.error = `檔案只有 ${fmtPrecise(duration)}，比片尾要砍的 ${tail.toFixed(2)} 秒還短`;
        }
      }
    }
    clip.end = t.ok ? end : null;
  }
  if (row) {
    row.timeInput?.classList.toggle("invalid", !t.ok);
    const tail = promoTailSecs();
    const aligned = clip && t.on && !usesCutAt(n) && t.manualEnd == null ? detectedPromoTailStart(n) : null;
    const overlap = clip && t.ok ? promoTailOverlapSecs(clip.info.duration, clip.end, tail) : null;
    // 左欄文字保持精簡：切點模式時間已在輸入框，只顯示錯誤或片尾 promo 重疊警告；砍片尾模式顯示切至時間
    row.trimInfo.textContent = !clip
      ? ""
      : t.on && !t.ok
        ? `⚠ ${t.error}`
        : overlap != null
          ? `⚠ 可能會留到片尾 ${Math.round(overlap)} 秒 promo`
          : !t.on || usesCutAt(n)
            ? ""
            : `${t.manualEnd != null ? "手動 " : "切至 "}${fmtPrecise(clip.end)}`;
    row.trimInfo.title = !clip
      ? ""
      : t.on && !t.ok
        ? ""
        : overlap != null
          ? `切點 ${fmtPrecise(clip.end ?? clip.info.duration)} 已超過片尾 promo 起點 ${fmtPrecise(clip.info.duration - tail)}，可能會殘留原本片尾約 ${overlap.toFixed(1)} 秒 promo`
          : !t.on
            ? ""
            : `${aligned != null ? "已對齊片尾 promo 起點，" : ""}使用到 ${fmtPrecise(clip.end)}，略過尾段 ${fmtPrecise(clip.info.duration - clip.end)}`;
    row.trimInfo.classList.toggle("warn", (t.on && !t.ok) || overlap != null);
  }
  renderFlashUi(n);
  if (!silent) full.refresh();
}

/** 找出切點落在片尾 45 秒 promo 內（會殘留原本片尾 promo）的段落清單。 */
function promoOverlapWarnings() {
  const tail = promoTailSecs();
  if (tail == null) return [];
  const list = [];
  for (const n of fullSegNums()) {
    const clip = store[`s${n}`];
    if (!clip || (segTrim[n].on && !segTrim[n].ok)) continue;
    const overlap = promoTailOverlapSecs(clip.info.duration, clip.end, tail);
    if (overlap != null) list.push({ n, overlap });
  }
  return list;
}

async function applyAllSegTrims({ silent = false } = {}) {
  for (const n of fullSegNums()) await applySegTrim(n, { silent });
}

// 選「切在閃白」的段從開頭 2 分半之後找第一個閃白（帶子接 YT 的位置）。
const FLASH_SKIP_SECS = 150; // 帶子最短約 3 分鐘，提早 30 秒開始找，剛好 3 分鐘的也不會漏
const segFlash = {};
const segPromoTail = {};

/** 取得第 n 段已對齊且仍對應目前影片與 45 秒 promo 的起點（秒）；尚未對齊回傳 null。 */
function detectedPromoTailStart(n) {
  const rec = segPromoTail[n];
  const clip = store[`s${n}`];
  const promo = store.promo45;
  if (!rec || rec.state !== "found" || !clip || !promo) return null;
  return rec.clipPath === clip.path && rec.promoPath === promo.path ? rec.start : null;
}

/** 用聲音能量包絡對齊第 n 段「砍片尾」的實際 45 秒 promo 起點（避免多留約 0.1 秒 promo 殘音）。 */
function detectSegPromoTail(n) {
  const clip = store[`s${n}`];
  const promo = store.promo45;
  if (!clip || !promo || usesCutAt(n) || !segTrim[n]?.on) return null;
  if (!clip.info.has_audio || !promo.info.has_audio) return null;
  const prev = segPromoTail[n];
  if (prev && prev.clipPath === clip.path && prev.promoPath === promo.path) {
    return prev.promise || null;
  }
  const rec = { state: "running", clipPath: clip.path, promoPath: promo.path, start: null, promise: null };
  segPromoTail[n] = rec;
  rec.promise = (async () => {
    try {
      const hit = await invoke("detect_promo_tail", {
        path: clip.path,
        clipDuration: clip.info.duration,
        promoPath: promo.path,
        promoDuration: promo.info.duration,
      });
      if (store[`s${n}`] !== clip || store.promo45?.path !== promo.path || segPromoTail[n] !== rec) return;
      rec.state = hit ? "found" : "none";
      rec.start = hit ? hit.start : null;
    } catch (e) {
      if (segPromoTail[n] !== rec) return;
      console.error("片尾 promo 起點對齊失敗", e);
      rec.state = "none";
      rec.start = null;
    }
    await applySegTrim(n);
  })();
  return rec.promise;
}

function detectAllSegPromoTails() {
  for (const n of fullSegNums()) {
    if (store[`s${n}`] && !usesCutAt(n) && segTrim[n]?.on) detectSegPromoTail(n);
  }
}

function renderFlashUi(n) {
  const box = segRows[n]?.flashBox;
  if (!box) return;
  const f = segFlash[n];
  const clip = store[`s${n}`];
  if (!clip || !segTrim[n].on) return box.replaceChildren();
  const btn = (act, label, title = "") => mkEl("button", { className: "ghost small", dataset: { flash: act }, title, textContent: label });
  const trimBtn = () => btn("show", "微調", "開啟右側切點秒拉檢視器");
  if (!usesCutAt(n)) {
    box.replaceChildren(...(segTrim[n].ok && clip.end != null ? [trimBtn()] : []));
    return;
  }
  const hasManualCut = segTrim[n].ok && clip.end != null;
  if (!f && !hasManualCut) return box.replaceChildren();
  // 往後找不到時，「上一個」退回剛剛那個
  const prev = f && (f.pick > 0 || (f.state === "none" && f.list.length)) ? btn("prev", "◀", "上一個閃白") : null;
  if (f?.state === "running") {
    box.replaceChildren(mkEl("span", { className: "muted", textContent: "偵測閃白中…" }));
    return;
  }
  if (!f) {
    box.replaceChildren(
      mkEl("span", { className: "flash-pill", textContent: "手動", title: `手動切點 ${fmtPrecise(clip.end)}` }),
      trimBtn(),
    );
    return;
  }
  if (f.state === "error") {
    box.replaceChildren(
      ...(hasManualCut
        ? [mkEl("span", { className: "flash-pill", textContent: "手動", title: `手動切點 ${fmtPrecise(clip.end)}` }), trimBtn()]
        : [mkEl("span", { className: "warn", textContent: `⚠ ${f.error}` })]),
      btn("retry", "重測", "重新偵測閃白"),
    );
    return;
  }
  if (f.state === "none") {
    const fromStart = f.from > 0 ? btn("start", "從頭找", "帶子比 2 分半短時用") : null;
    box.replaceChildren(
      ...[
        ...(hasManualCut
          ? [mkEl("span", { className: "flash-pill", textContent: "手動", title: `手動切點 ${fmtPrecise(clip.end)}` }), trimBtn()]
          : [mkEl("span", { className: "warn", textContent: "⚠ 找不到閃白", title: `${fmtTime(f.from)} 之後找不到閃白，請手動輸入時間` })]),
        prev,
        fromStart,
      ].filter(Boolean),
    );
    return;
  }
  const c = f.list[f.pick];
  const isManual = hasManualCut && Math.abs(clip.end - c.cut) > MANUAL_CUT_TOLERANCE_SECS;
  const pillText = isManual ? "手動" : `⚡ 閃白${f.list.length > 1 ? ` #${f.pick + 1}` : ""}`;
  const pillTitle = isManual
    ? `手動切點 ${fmtPrecise(clip.end)}（原偵測閃白 ${fmtPrecise(c.peak)}）`
    : `偵測到閃白 ${fmtPrecise(c.peak)}，切在閃白中心（保留完整尾音）`;
  box.replaceChildren(
    ...[
      mkEl("span", { className: "flash-pill", textContent: pillText, title: pillTitle }),
      trimBtn(),
      prev,
      btn("next", "▶", "下一個閃白（抓錯時往後找）"),
    ].filter(Boolean),
  );
}

function useFlashCandidate(n, i) {
  const f = segFlash[n];
  const c = f?.list[i];
  if (!c) return;
  f.pick = i;
  f.state = "found";
  // 切點落在閃白中心（開始變亮與淡出結束的中間），讓前一段尾音完整播完，後面全集疊加閃白時直接接白色
  const end = c.cut;
  const text = fmtPrecise(end);
  segTrim[n].text = text;
  segTrim[n].auto = { text, end };
  if (segRows[n].timeInput) segRows[n].timeInput.value = text;
  renderFlashUi(n);
  return applySegTrim(n);
}

/** 從 from 秒往後找第一個閃白（沒給則從 2 分半之後找，片子太短從頭）；next：接著目前往後找。 */
async function detectSegFlash(n, { from, next = false } = {}) {
  const clip = store[`s${n}`];
  if (!clip || !usesCutAt(n) || !segTrim[n].on) return;
  const prev = segFlash[n];
  const list = next && prev ? prev.list.slice(0, prev.pick + 1) : [];
  if (from == null) from = clip.info.duration > FLASH_SKIP_SECS + 30 ? FLASH_SKIP_SECS : 0;
  const until = flashSearchUntil(clip.info.duration, promoTailSecs());
  const f = (segFlash[n] = { state: "running", list, pick: list.length - 1, from, error: "" });
  if (until != null && from >= until) {
    f.state = "none";
    renderFlashUi(n);
    return;
  }
  renderFlashUi(n);
  try {
    const hit = await invoke("detect_flash", { path: clip.path, from, until });
    if (store[`s${n}`] !== clip || segFlash[n] !== f) return; // 偵測途中換了檔案
    if (hit && (until == null || hit.cut <= until)) {
      f.list.push(hit);
      await useFlashCandidate(n, f.list.length - 1);
      return;
    }
    f.state = "none";
  } catch (e) {
    f.state = "error";
    f.error = String(e);
  }
  renderFlashUi(n);
}

/** 第 n 段放入影片（選擇檔案和拖曳共用），接著套用砍片尾；選「切在閃白」的段自動抓閃白。 */
async function loadSegment(n, path, { batch = false } = {}) {
  const row = segRows[n];
  const prevPath = store[`s${n}`]?.path;
  // 換了不同影片檔時重置回該段預設模式（1/2/4/5 砍片尾、3/6 閃白），避免上一集切過「閃白／切點」殘留到下一集
  if (prevPath !== path) {
    segTrim[n].mode = defaultSegMode(n);
    segTrim[n].on = true;
    const box = row.el.querySelector(".seg-trim-on");
    if (box) box.checked = true;
    row.el.querySelector(".seg-mode")?.classList.remove("hidden");
    row.el.querySelectorAll(".seg-mode-btn").forEach((b) => b.classList.toggle("active", b.dataset.mode === segTrim[n].mode));
    row.el.querySelector(".seg-cut-at")?.classList.toggle("hidden", !usesCutAt(n));
  }
  row.info.textContent = "讀取中…";
  row.info.classList.remove("empty");
  segTrim[n].text = "";
  segTrim[n].auto = null;
  segTrim[n].manualEnd = null;
  delete segFlash[n];
  delete segPromoTail[n];
  if (row.timeInput) row.timeInput.value = "";
  try {
    const c = await setClip(`s${n}`, path, { fresh: true, silent: batch });
    row.info.textContent = `${baseName(path)} · ${describe(c.info)}`;
    row.info.classList.remove("empty");
    if (!batch) await syncFullPromos();
  } catch (e) {
    row.info.textContent = `⚠ ${e}`;
    row.info.classList.remove("empty");
  }
  if (!batch) {
    await applySegTrim(n);
    renderFlashUi(n);
    if (usesCutAt(n) && segTrim[n].on) detectSegFlash(n);
    else if (!usesCutAt(n) && segTrim[n].on) detectSegPromoTail(n);
  }
}

/** 全集第 n 段的那一列 */
function makeFullSegRow(n) {
  const name = segName(n);
  segTrim[n] = newSegTrim(n);
  const cutAt = defaultSegMode(n) === "cut";
  const info = mkEl("button", {
    type: "button",
    className: "vinfo seg-info seg-file-btn empty",
    textContent: "點此選擇影片…",
    title: "點一下選擇或更換影片（也可直接從資料夾拖進來）",
    on: {
      click: async () => {
        const p = await pickVideo();
        if (p) loadSegment(n, p);
      },
    },
  });
  const trimInfo = mkEl("span", { className: "vinfo muted seg-trim-info" });
  const onBox = mkEl("input", { type: "checkbox", className: "seg-trim-on", checked: true });
  const normalizeTimeInput = () => {
    const raw = timeInput.value;
    // 沒改到自動偵測值就不覆寫，保留小數兩位以下的精確秒數
    if (segTrim[n].auto && segTrim[n].auto.text === raw) return;
    const formatted = formatPreciseInput(raw);
    if (formatted !== raw) {
      timeInput.value = formatted;
      segTrim[n].text = formatted;
      applySegTrim(n);
    }
  };
  const timeInput = mkEl("input", {
    className: "time seg-trim-time",
    placeholder: "例 0456",
    title: "自動抓閃白，也可手動輸入：0456＝4 分 56 秒、015620＝1 小時 56 分 20 秒；要更準可加小數，如 0456.43（輸入完會統一成 00:04:56.00 格式）",
    on: {
      input: () => {
        if (segTrim[n].auto && segTrim[n].auto.text !== timeInput.value) segTrim[n].auto = null;
        segTrim[n].text = timeInput.value;
        applySegTrim(n);
      },
      blur: normalizeTimeInput,
      keydown: (ev) => {
        if (ev.key === "Enter") normalizeTimeInput();
      },
    },
  });
  const cutAtBox = mkEl("span", { className: `seg-cut-at${cutAt ? "" : " hidden"}` }, timeInput);
  const modeBox = mkEl("span", { className: "seg-mode", role: "radiogroup", title: "有接 YT（有閃白）選「閃白／切點」，沒有就選「砍片尾」" },
    mkEl("button", { type: "button", className: `seg-mode-btn${cutAt ? " active" : ""}`, dataset: { mode: "cut" }, textContent: "閃白／切點" }),
    mkEl("button", { type: "button", className: `seg-mode-btn${cutAt ? "" : " active"}`, dataset: { mode: "tail" }, textContent: "砍片尾" }),
  );
  const flashBox = mkEl("span", { className: "seg-flash" });
  const row = mkEl("div", { className: "seg-row" },
    mkEl("div", { className: "seg-row-main" },
      mkEl("span", { className: "vlabel", textContent: `第${name}段` }),
      info,
    ),
    mkEl("div", { className: "seg-row-controls" },
      mkEl("label", {
        className: "seg-trim",
        title: "閃白／切點：從閃白或指定時間點以後略過；砍片尾：扣掉最後的片尾 promo",
      }, onBox, " 裁切"),
      modeBox,
      cutAtBox,
      trimInfo,
      flashBox,
    ),
  );
  segRows[n] = { el: row, info, timeInput, flashBox, trimInfo };

  const syncModeUi = () => {
    cutAtBox.classList.toggle("hidden", !usesCutAt(n) || !segTrim[n].on);
    applySegTrim(n);
    if (usesCutAt(n) && segTrim[n].on && !segFlash[n] && !segTrim[n].text) detectSegFlash(n);
    else if (!usesCutAt(n) && segTrim[n].on) detectSegPromoTail(n);
    renderFlashUi(n);
  };
  onBox.addEventListener("change", () => {
    segTrim[n].on = onBox.checked;
    modeBox.classList.toggle("hidden", !onBox.checked);
    syncModeUi();
  });
  modeBox.addEventListener("click", (ev) => {
    const mode = ev.target.dataset?.mode;
    if (!mode || mode === segTrim[n].mode) return;
    segTrim[n].mode = mode;
    modeBox.querySelectorAll(".seg-mode-btn").forEach((b) => b.classList.toggle("active", b.dataset.mode === mode));
    syncModeUi();
  });
  flashBox.addEventListener("click", (ev) => {
    const act = ev.target.dataset?.flash;
    const f = segFlash[n];
    if (act === "retry") detectSegFlash(n);
    if (act === "start") detectSegFlash(n, { from: 0 });
    if (act === "prev" && f) useFlashCandidate(n, f.state === "none" ? f.pick : f.pick - 1);
    if (act === "next" && f) detectSegFlash(n, { from: f.list[f.pick].peak + 1, next: true });
    if (act === "show") full.openTrim(`s${n}`);
  });
  return row;
}

/** 全集的段數跟著文稿頁（app.js 的 segmentsChanged 呼叫）：多加段落就多一列，移除就拿掉那列和放進去的影片 */
function syncFullSegRows(count, { refresh = true } = {}) {
  const box = $("fullSegments");
  for (let n = fullSegNums().length + 1; n <= count; n++) box.appendChild(makeFullSegRow(n));
  for (const n of fullSegNums().filter((k) => k > count)) {
    segRows[n].el.remove();
    delete segRows[n];
    delete segTrim[n];
    delete segFlash[n];
    delete segPromoTail[n];
    delete store[`s${n}`];
  }
  if (refresh) full.refresh();
}
syncFullSegRows(segments.length, { refresh: false });
window.onSegmentCountChanged = syncFullSegRows;

/** 全集每段全部清掉（含切點、閃白偵測結果），勾選回到預設。 */
async function clearFullSegments() {
  for (const n of fullSegNums()) {
    delete store[`s${n}`];
    delete segFlash[n];
    delete segPromoTail[n];
    segTrim[n] = newSegTrim(n);
    const row = segRows[n];
    row.info.textContent = "點此選擇影片…";
    row.info.classList.add("empty");
    row.trimInfo.textContent = "";
    if (row.timeInput) row.timeInput.value = "";
    const box = row.el.querySelector(".seg-trim-on");
    if (box) box.checked = true;
    row.el.querySelector(".seg-cut-at").classList.toggle("hidden", !usesCutAt(n));
    row.el.querySelector(".seg-mode").classList.remove("hidden");
    row.el.querySelectorAll(".seg-mode-btn").forEach((b) => b.classList.toggle("active", b.dataset.mode === segTrim[n].mode));
    renderFlashUi(n);
  }
  $("fullStatus").textContent = "";
  $("chapterInfo").textContent = "時間點＝閃白結束、該段完全出現的那一秒";
  await syncFullPromos();
  full.refresh();
}

// 影片頁的「清空全部」：只清目前這邊（單集或全集）
window.onClearVideo = async () => {
  const isFull = !!document.querySelector('.mode-btn[data-mode="full"].active');
  const ok = await dialog.ask(isFull ? "確定要清空全集的各段影片嗎？" : "確定要移除單集的所有積木嗎？", {
    title: "清空全部",
    kind: "warning",
    okLabel: "清空",
    cancelLabel: "取消",
  });
  if (!ok) return;
  single.resetPlayers();
  full.resetPlayers();
  if (isFull) await clearFullSegments();
  else clearBlocks();
};

// --- 單集／全集切換鈕（取代折疊區塊的摘要列） ---
{
  const accs = [...document.querySelectorAll("#page-video details.acc")];
  const accOf = (mode) => accs.find((d) => d.querySelector(mode === "full" ? "#fullSegments" : "#blockList"));
  const sync = () => {
    const open = accs.find((d) => d.open) || accs[0];
    if (!open.open) open.open = true;
    const mode = open.querySelector("#fullSegments") ? "full" : "single";
    document.querySelectorAll(".mode-btn").forEach((b) => b.classList.toggle("active", b.dataset.mode === mode));
    $("modeHint").textContent = open.querySelector(".acc-hint")?.textContent ?? "";
    single.stopPlay();
    full.stopPlay();
  };
  document.querySelectorAll(".mode-btn").forEach((b) =>
    b.addEventListener("click", () => {
      accOf(b.dataset.mode).open = true;
      sync();
    }),
  );
  accs.forEach((d) => d.addEventListener("toggle", sync));
  sync();
}

// --- 從檔案總管拖影片進來 ---
// 放進目前展開的那一邊：單集放一支，全集一次多支、依檔名「4 碼日期-段號」排進對應段落。

const VIDEO_EXT_RE = new RegExp(`\\.(${VIDEO_EXTENSIONS.join("|")})$`, "i");

/** 從檔名判斷第幾段；判斷不出來回傳 null。 */
function segmentFromName(path) {
  const name = baseName(path).replace(/\.[^.]+$/, "");
  const m = [...name.matchAll(/(?:^|\D)(?:\d{4})?\d{4}[-－_](\d{1,2})(?!\d)/g)].pop();
  const n = m ? Number(m[1]) : NaN;
  return segRows[n] ? n : null;
}

function openAccordion() {
  const acc = [...document.querySelectorAll("#page-video details.acc")];
  return acc.find((d) => d.open && d.querySelector("#fullSegments"))
    ? "full"
    : acc.find((d) => d.open && d.querySelector("#blockList"))
      ? "single"
      : null;
}

/** 拖曳放入的動畫：檔名從放開的位置飛進對應欄位；系統設定「減少動態效果」時不播。 */
function flyInto(items, from) {
  if (matchMedia("(prefers-reduced-motion: reduce)").matches) return;
  items.forEach(({ name, target }, i) => {
    if (!target) return;
    const chip = mkEl("div", { className: "fly-chip", textContent: name, style: { left: "0px", top: "0px" } });
    document.body.appendChild(chip);
    const r = target.getBoundingClientRect();
    const w = chip.offsetWidth;
    const h = chip.offsetHeight;
    const start = `translate(${from.x - w / 2}px, ${from.y - h / 2}px)`;
    const end = `translate(${r.left + 90}px, ${r.top + r.height / 2 - h / 2}px)`;
    const anim = chip.animate(
      [
        { transform: `${start} scale(.8)`, opacity: 0 },
        { transform: `${start} scale(1.05)`, opacity: 1, offset: 0.18 },
        { transform: `${end} scale(.55)`, opacity: 0.15 },
      ],
      { duration: 560, delay: i * 90, easing: "cubic-bezier(.55, 0, .2, 1)", fill: "both" },
    );
    anim.addEventListener("finish", () => {
      chip.remove();
      target.classList.remove("landed");
      void target.offsetWidth; // 重播落地閃一下
      target.classList.add("landed");
    });
  });
}

async function dropIntoSingle(paths, from) {
  const status = $("singleStatus");
  let b = blocks.find((x) => x.type === "video" && !store[x.id]);
  if (!b) b = addBlock("video", blocks.findIndex((x) => x.type !== "video") >= 0 ? 0 : blocks.length);
  flyInto([{ name: baseName(paths[0]), target: document.querySelector(`[data-block="${b.id}"]`) }], from);
  await loadFileBlock(b, paths[0]);
  status.textContent = paths.length > 1 ? `⚠ 單集一次只放一支，已放入 ${baseName(paths[0])}，其他 ${paths.length - 1} 支沒有放` : "";
}

async function dropIntoFull(paths, from) {
  const status = $("fullStatus");
  const bySeg = new Map();
  const unknown = [];
  const clash = new Set();
  for (const p of paths) {
    const n = segmentFromName(p);
    if (n == null) unknown.push(baseName(p));
    else if (bySeg.has(n)) clash.add(n);
    else bySeg.set(n, p);
  }
  clash.forEach((n) => bySeg.delete(n));
  const placed = [...bySeg.keys()].sort((a, b) => a - b);
  const msgs = [];
  if (placed.length) msgs.push(`已放入：${placed.map((n) => `第${segName(n)}段 ${baseName(bySeg.get(n))}`).join("、")}`);
  if (unknown.length) msgs.push(`⚠ 看不出第幾段（檔名要有「日期-段號」，如 1017-3）：${unknown.join("、")}`);
  if (clash.size) msgs.push(`⚠ 好幾支都是同一段，沒有放入：${[...clash].map((n) => `第${segName(n)}段`).join("、")}`);
  status.textContent = msgs.join("　");
  flyInto(placed.map((n) => ({ name: baseName(bySeg.get(n)), target: segRows[n].el })), from);
  await Promise.all(placed.map((n) => loadSegment(n, bySeg.get(n), { batch: true })));
  if (!placed.length) return;
  const promoChanged = await syncFullPromos({ silent: true });
  if (promoChanged) {
    await applyAllSegTrims({ silent: true });
  } else {
    for (const n of placed) await applySegTrim(n, { silent: true });
  }
  full.refresh();
  for (const n of placed) {
    if (usesCutAt(n) && segTrim[n].on) detectSegFlash(n);
    else if (!usesCutAt(n) && segTrim[n].on) detectSegPromoTail(n);
  }
  if (promoChanged) detectAllSegPromoTails();
}

{
  const page = $("page-video");
  window.__TAURI__.webview.getCurrentWebview().onDragDropEvent(async ({ payload: p }) => {
    if (page.classList.contains("hidden")) return;
    const target = openAccordion();
    if (p.type === "enter" || p.type === "over") {
      page.classList.add("drop-hover");
      return;
    }
    page.classList.remove("drop-hover");
    if (p.type !== "drop") return;
    const paths = (p.paths || []).filter((x) => VIDEO_EXT_RE.test(x));
    if (!paths.length) return;
    // Tauri 給的是實體像素，換成 CSS 像素
    const dpr = window.devicePixelRatio || 1;
    const from = p.position ? { x: p.position.x / dpr, y: p.position.y / dpr } : { x: innerWidth / 2, y: innerHeight / 2 };
    if (target === "single") await dropIntoSingle(paths, from);
    else if (target === "full") await dropIntoFull(paths, from);
    else {
      // 兩邊都收合時：一支當單集、多支當全集
      const want = paths.length > 1 ? "#fullSegments" : "#blockList";
      const acc = [...document.querySelectorAll("#page-video details.acc")].find((d) => d.querySelector(want));
      if (acc) acc.open = true;
      await (paths.length > 1 ? dropIntoFull(paths, from) : dropIntoSingle(paths, from));
    }
  });
}

/** 章節時間＝閃白結束、該段完全出現的那一秒（無條件進位，確保已經完全出現）。 */
$("fillChaptersBtn").addEventListener("click", async () => {
  const { seq, placements } = await full.plan();
  const times = [];
  seq.forEach((item, i) => {
    if (item.segment) times.push([item.segment, fmtTime(Math.ceil(placements[i].visible_at - 1e-6))]);
  });
  if (!times.length) return ($("chapterInfo").textContent = "⚠ 還沒選任何段落");
  // 先讀共用資料夾最新的文稿再填（docAutoEdit），不會用工具裡舊的文稿蓋掉別人的修改
  const ok = await docAutoEdit("章節時間", () => {
    for (const [n, t] of times) if (segments[n - 1]) segments[n - 1].time.value = t;
  });
  const filled = times.map(([n, t]) => `第${segName(n)}段 ${t}`).join("、");
  $("chapterInfo").textContent = ok ? `已填入：${filled}` : `⚠ 文稿和共用資料夾的版本不一樣，處理完衝突後會填入：${filled}`;
});

$("fullRenderBtn").addEventListener("click", () =>
  full.render($("fullName"), async () => {
    if (!fullSegNums().some((n) => store[`s${n}`])) return "請至少選擇一段影片";
    if (!store.promo20) return "請先在設定指定 20 秒 promo 檔案";
    if (!store.promo45) return "請先在設定指定 45 秒 promo 檔案";
    // 若使用者一放進影片立刻按輸出，等片尾 promo 起點對齊（約半秒內）完成再送出切點
    await Promise.all(
      fullSegNums().map((n) => (segPromoTail[n]?.state === "running" ? segPromoTail[n].promise : null)),
    );
    for (const n of fullSegNums()) {
      const t = segTrim[n];
      if (store[`s${n}`] && t.on && !t.ok) return `第${segName(n)}段砍掉片尾：${t.error}`;
    }
    const overlaps = promoOverlapWarnings();
    if (overlaps.length) {
      const detail = overlaps.map(({ n, overlap }) => `第${segName(n)}段（約多留 ${Math.round(overlap)} 秒）`).join("、");
      const ok = await showNotice({
        title: "切點落在片尾 promo 區間內",
        message: `${detail}的切點超過片尾 45 秒 promo 起點，可能會多留原本片尾的 promo，確定仍要輸出嗎？`,
        okText: "仍要輸出",
        cancelText: "回去檢查",
      });
      if (!ok) return "已取消輸出，請檢查上方標示警告的段落切點";
    }
    return null;
  }),
);

const panels = [single, full];

// --- 輸出資料夾 ---

function refreshOutDir() {
  document.querySelectorAll(".out-dir-label").forEach((l) => {
    l.textContent = settings?.output_dir || "未指定（輸出時選擇存檔位置）";
  });
}

document.querySelectorAll(".pick-out-dir").forEach((btn) =>
  btn.addEventListener("click", async () => {
    const dir = await dialog.open({ directory: true, multiple: false });
    if (!dir) return;
    settingsForm.elements.output_dir.value = dir;
    settingsFieldChanged();
  }),
);

// --- 與 app.js 的接點 ---

/** 設定改變時（promo 檔案、閃白長度、音量、輸出資料夾）同步到影片頁。 */
window.onSettingsChanged = async () => {
  if (!settings) return;
  refreshOutDir();
  const changed = await refreshPromos(fullMainClips());
  await applyAllSegTrims();
  if (changed) detectAllSegPromoTails();
  await syncSinglePromos();
  // 沒自己改過音量的影片積木跟著設定頁的預設走
  renderBlocks();
  panels.forEach((p) => p.refresh());
};

document.querySelectorAll(".tab").forEach((tab) => {
  tab.addEventListener("click", () => {
    if (tab.dataset.page !== "video") {
      single.stopPlay();
      full.stopPlay();
    }
  });
});
document.querySelector('.tab[data-page="video"]').addEventListener("click", () => {
  refreshPartOptions();
  refreshTools();
});
document.querySelector('.tab[data-page="settings"]').addEventListener("click", refreshTools);

// app.js 可能已經先載好設定（設定讀取比這個檔案載入還快時），補跑一次
window.onSettingsChanged();
restoreBlocks();
refreshTools();
