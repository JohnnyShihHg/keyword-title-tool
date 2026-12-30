// 自動切段頁「每段串接」：正片 →（閃白）→ 影片（可多支）→ promo。
// 依賴 app.js（invoke、$、mkEl、dateInput）、video_shared.js（listen、parsePreciseTime、pickVideo）、
// autocut.js（acDayLoad、acDaySave、acDigitsTime、acMessage、acLabelCells、acPill）。

const AC_CHAIN_STATES = {
  need_yt: ["等 YT", "bad"],
  waiting: ["等正片", ""],
  queued: ["排隊", "ok"],
  rendering: ["串接中", "ok"],
  done: ["完成", "done"],
  stale: ["設定已改", "bad"],
  failed: ["失敗", "bad"],
};

/** 一支要串的影片（YT 網址或檔案） */
function acNewVideo(src = "yt") {
  return { src, url: "", ytPath: "", file: "", startText: "", endText: "", start: null, end: null, flash: true, ytStatus: "", ytError: false };
}

/** 預設：每段都接 45 秒 promo；第三、六段另外串一支 YT（閃白） */
function acChainDefault(n) {
  const yt = n === 3 || n === 6;
  return { promo: 45, yt_mode: yt, videos: yt ? [acNewVideo()] : [] };
}

/** 影片檔：YT 下載好的檔，或直接選的檔案 */
function acChainVideo(v) {
  return v.src === "file" ? v.file : v.ytPath;
}

/** 還沒填網址、也沒選檔案 */
function acVideoEmpty(v) {
  return v.src === "file" ? !v.file : !v.url;
}

function acVideoStatus(v) {
  if (v.src === "file") return v.file ? v.file.split(/[\\/]/).pop() : "";
  return v.ytPath ? "已下載" : "";
}

let acChains = {};
let acChainsDate = null;
let acChainEls = {}; // 段號 → { tr, list, count }
const acVideoEls = new WeakMap(); // 影片 → 它的「影片狀態」欄（不存進 localStorage）

function acParseSavedChain(n, s) {
  let c;
  if (!s) c = acChainDefault(n);
  else if (Array.isArray(s.videos)) c = { promo: s.promo ?? 45, yt_mode: !!s.yt_mode, videos: s.videos.map((v) => ({ ...acNewVideo(), ...v })) };
  else {
    // 0.6.18 以前：一段只有一支影片，欄位直接放在段上
    const v = { ...acNewVideo(s.src || "yt"), url: s.url || "", ytPath: s.ytPath || s.path || "", file: s.file || "", startText: s.startText || "", endText: s.endText || "", start: s.start ?? null, end: s.end ?? null, flash: s.flash !== false };
    c = { promo: s.promo ?? 45, yt_mode: !!s.yt_mode, videos: s.yt_mode || !acVideoEmpty(v) ? [v] : [] };
  }
  for (const v of c.videos) {
    v.ytStatus = acVideoStatus(v);
    v.ytError = false;
  }
  return c;
}

async function acLoadChains() {
  const date = (acChainsDate = dateInput.value.trim());
  const saved = await acDayLoad("acChains", null);
  if (date !== acChainsDate) return; // 讀檔途中又換了日期
  acChains = {};
  const maxSaved = Math.max(0, ...Object.keys(saved || {}).map(Number).filter((k) => Number.isInteger(k) && k > 0));
  const nums = acSegNums();
  const limit = Math.min(MAX_SEGMENTS, Math.max(nums[nums.length - 1] || BASE_SEGMENTS, maxSaved));
  for (let n = 1; n <= limit; n++) {
    acChains[n] = acParseSavedChain(n, saved?.[n]);
  }
  acSyncSegCount();
  acBuildChainRows();
}

function acSaveChains() {
  acDaySave("acChains", acChains);
}

/** 送給 Rust 的設定；不接東西＝null。空白的那列不算；有填但還沒下載好的＝等著 */
function acChainPayload(n) {
  const c = acChains[n];
  if (!c || !(c.promo || c.yt_mode)) return null;
  const filled = c.yt_mode ? c.videos.filter((v) => !acVideoEmpty(v)) : [];
  const ready = filled.filter((v) => acChainVideo(v));
  return {
    promo: c.promo,
    yt_mode: c.yt_mode,
    videos: ready.map((v) => ({ path: acChainVideo(v), start: v.start, end: v.end, flash: v.flash })),
    waiting: ready.length < filled.length,
  };
}

async function acPushChain(n, retry = false) {
  acSaveChains();
  try {
    await invoke("autocut_set_chain", { n, chain: acChainPayload(n), retry });
  } catch (e) {
    acMessage(String(e));
  }
}

function acBuildChainRows() {
  const nums = acSegNums();
  for (const n of nums) acChains[n] ||= acChainDefault(n);
  acChainEls = {};
  $("acChains").replaceChildren(
    ...nums.map((n) => {
      const c = acChains[n];
      const tr = document.createElement("tr");
      tr.dataset.chain = n;
      tr.innerHTML = `<td>第 ${n} 段</td>
        <td><select class="ac-promo"><option value="0">不接</option><option value="20">20 秒</option><option value="45">45 秒</option></select></td>
        <td><input type="checkbox" class="ac-yt switch" /></td>
        <td class="ac-videos-cell"><div class="ac-video-list"></div>
          <button type="button" class="ghost small ac-video-add">＋ 新增影片</button></td>`;
      const q = (s) => tr.querySelector(s);
      const promoSel = q(".ac-promo");
      const ytBox = q(".ac-yt");
      promoSel.value = String(c.promo);
      ytBox.checked = c.yt_mode;
      promoSel.addEventListener("change", () => {
        c.promo = Number(promoSel.value);
        acPushChain(n);
      });
      ytBox.addEventListener("change", () => {
        c.yt_mode = ytBox.checked;
        if (c.yt_mode && !c.videos.length) c.videos.push(acNewVideo());
        acBuildVideoItems(n);
        acPushChain(n);
      });
      q(".ac-video-add").addEventListener("click", () => {
        c.videos.push(acNewVideo());
        c.yt_mode = true;
        ytBox.checked = true;
        acBuildVideoItems(n);
        acPushChain(n);
        acChainEls[n].list.lastElementChild?.querySelector(".ac-url")?.focus();
      });
      acChainEls[n] = { tr, list: q(".ac-video-list") };
      acBuildVideoItems(n);
      return tr;
    }),
  );
  acLabelCells($("acChains"));
}

/** 一段裡的影片列表：每支一列，照順序接在正片後面 */
function acBuildVideoItems(n) {
  const c = acChains[n];
  const el = acChainEls[n];
  el.tr.classList.toggle("ac-chain-off", !c.yt_mode);
  el.list.replaceChildren(
    ...c.videos.map((v, i) => {
      const item = document.createElement("div");
      item.className = "ac-video-item";
      item.innerHTML = `<span class="ac-video-no">${i + 1}</span>
        <select class="ac-src"><option value="yt">YT</option><option value="file">檔案</option></select>
        <input class="ac-url" spellcheck="false" placeholder="https://youtu.be/…" />
        <button type="button" class="ghost small ac-pick">選擇檔案</button>
        <input class="ac-start ac-time" spellcheck="false" placeholder="開頭" title="從這裡開始，支援小數秒（如 0:00、6:57.3；空白＝從頭）" />
        <input class="ac-end ac-time" spellcheck="false" placeholder="結尾" title="到這裡結束，支援小數秒（如 6:57.3、0657.25；空白＝到最後）" />
        <label class="ac-flash-label" title="接在前一支後面時閃白"><input type="checkbox" class="ac-flash switch" />閃白</label>
        <span class="ac-yt-status muted"></span>
        <button type="button" class="ghost small ac-video-retry hidden" title="重新下載這支 YouTube">重試</button>
        <button type="button" class="ghost small danger ac-video-del" title="刪掉這支">刪除</button>`;
      const q = (s) => item.querySelector(s);
      acVideoEls.set(v, { status: q(".ac-yt-status"), retry: q(".ac-video-retry") });
      const srcSel = q(".ac-src");
      const urlInput = q(".ac-url");
      const pickBtn = q(".ac-pick");
      const flashBox = q(".ac-flash");
      srcSel.value = v.src;
      urlInput.value = v.url;
      q(".ac-start").value = v.startText;
      q(".ac-end").value = v.endText;
      flashBox.checked = v.flash;
      const syncSrc = () => {
        urlInput.classList.toggle("hidden", v.src === "file");
        pickBtn.classList.toggle("hidden", v.src !== "file");
      };
      syncSrc();
      srcSel.addEventListener("change", () => {
        v.src = srcSel.value;
        syncSrc();
        acYtStatus(v, acVideoStatus(v), false);
        acPushChain(n);
      });
      pickBtn.addEventListener("click", async () => {
        const path = await pickVideo();
        if (!path) return;
        v.file = path;
        acYtStatus(v, acVideoStatus(v), false);
        acPushChain(n);
      });
      flashBox.addEventListener("change", () => {
        v.flash = flashBox.checked;
        acPushChain(n);
      });
      urlInput.addEventListener("change", () => {
        v.url = urlInput.value.trim();
        v.ytPath = "";
        acPushChain(n);
        if (v.url) acDownloadYt(n, v);
        else acYtStatus(v, "", false);
      });
      q(".ac-video-retry").addEventListener("click", () => {
        if (v.url) acDownloadYt(n, v);
      });
      for (const [sel, key] of [
        [".ac-start", "start"],
        [".ac-end", "end"],
      ]) {
        const field = q(sel);
        const baseTitle = field.title;
        field.addEventListener("change", () => {
          field.value = acDigitsTime(field.value, "pos");
          const text = field.value.trim();
          const parsed = text ? parsePreciseTime(text) : null;
          if (text && parsed == null) {
            field.classList.add("bad");
            field.title = `時間格式看不懂：「${text}」，請輸入像 6:57.5、0657.25 或 00:06:57.3`;
            return;
          }
          v[key] = parsed;
          v[`${key}Text`] = text;
          field.classList.remove("bad");
          field.title = baseTitle;
          acPushChain(n);
        });
      }
      q(".ac-video-del").addEventListener("click", () => {
        c.videos.splice(i, 1);
        if (!c.videos.length) c.yt_mode = false;
        el.tr.querySelector(".ac-yt").checked = c.yt_mode;
        acBuildVideoItems(n);
        acPushChain(n);
      });
      acYtStatus(v, v.ytStatus, !!v.ytError);
      return item;
    }),
  );
  if (!c.videos.length) {
    el.list.append(mkEl("div", { className: "muted ac-video-empty", textContent: "不串影片。按「＋ 新增影片」加一支；可以加好幾支，照順序接。" }));
  }
}

function acYtStatus(v, text, isError = false) {
  v.ytStatus = text;
  v.ytError = isError;
  const els = acVideoEls.get(v);
  if (!els) return;
  els.status.textContent = text;
  els.status.title = text;
  els.status.classList.toggle("bad", isError);
  els.status.classList.toggle("muted", !isError);
  els.retry.classList.toggle("hidden", !(isError && v.src === "yt" && v.url));
}

// YT 一次下載一支
let acYtQueue = Promise.resolve();
let acYtActive = null;
listen("yt-progress", ({ payload }) => {
  if (acYtActive) acYtStatus(acYtActive, `下載中 ${payload.percent.toFixed(0)}%`);
});

function acDownloadYt(n, v) {
  const url = v.url;
  acYtStatus(v, "排隊下載…", false);
  acYtQueue = acYtQueue.then(async () => {
    if (v.url !== url || !acChains[n].videos.includes(v)) return; // 排隊時網址改了、刪掉了
    acYtActive = v;
    acYtStatus(v, "下載中…", false);
    try {
      const path = await invoke("download_youtube", { url });
      if (v.url !== url) return;
      v.ytPath = path;
      acYtStatus(v, "已下載", false);
      acPushChain(n);
    } catch (e) {
      acYtStatus(v, `⚠ ${e}`, true);
    } finally {
      acYtActive = null;
    }
  });
}

/** 段落表的「串接」欄 */
function acChainCell(td, s, running) {
  const ch = s.chain;
  if (!ch) return;
  let [label, cls] = AC_CHAIN_STATES[ch.state] || [ch.state, ""];
  if (ch.state === "rendering" && ch.progress != null) label += ` ${Math.round(ch.progress * 100)}%`;
  const span = mkEl("span", { title: ch.error || "" });
  acPill(span, label, cls, ch.state === "rendering" ? ch.progress : null);
  td.append(span);
  if (ch.output && (ch.state === "done" || ch.state === "stale")) {
    td.append(
      mkEl("button", {
        type: "button",
        className: "ghost small",
        textContent: "開啟",
        on: { click: () => invoke("autocut_reveal", { path: ch.output }) },
      }),
    );
  }
  if (running && (ch.state === "failed" || ch.state === "stale")) {
    td.append(
      mkEl("button", {
        type: "button",
        className: "small",
        textContent: "重新串接",
        on: { click: () => acPushChain(s.n, true) },
      }),
    );
  }
}

window.acSyncChainSegs = () => {
  const nums = acSegNums();
  const added = nums.filter((n) => !acChains[n]);
  for (const n of added) acChains[n] = acChainDefault(n);
  const shown = Object.keys(acChainEls).map(Number);
  if (shown.length !== nums.length || nums.some((n, i) => shown[i] !== n)) {
    acBuildChainRows();
  }
  if (acStatus?.running && added.length) {
    for (const n of added) acPushChain(n);
  }
};

// 換日期＝換一組串接設定
dateInput.addEventListener("change", () => {
  if (dateInput.value.trim() !== acChainsDate) acLoadChains();
});
