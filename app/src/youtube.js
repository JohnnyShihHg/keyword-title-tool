// 自動切段頁「上傳 YouTube（私人）」：標題、說明、後臺關鍵字從文稿帶入，上傳在 Rust 端（youtube.rs）。
// 和 autocut.js／video.js 共用全域的 invoke、$、settings、listen、dialog、dateInput、convertFileSrc、
// acStatus、acCurrentTitles、acPill、acLabelCells、persistSettings、showNotice。

let ytMeta = []; // [{ number, title, description, keywords, warnings }]
let ytUploads = {}; // 段號 → { state, progress, video_id, error, warning, path }
let ytDone = {}; // 檔案路徑 → 影片 ID（上傳過的）
let ytRowEls = {}; // 段號 → 這列的元素
let ytMetaTimer = null;
let ytLoggedIn = false;
let ytThumbAuto = {}; // 段號 → 共用資料夾當天的 N.jpg（有才列）
let ytThumbDir = ""; // 共用資料夾當天的資料夾（選縮圖時從這裡開）
let ytPlaylists = []; // 頻道的播放清單 [{ id, title }]
let ytRemote = {}; // 影片 ID → { privacy, publish_at }（YouTube 上的實際狀態）；privacy 是 null＝找不到
let ytRemoteAt = {}; // 影片 ID → 上次查的時間
let ytRemoteBusy = false;

function ytLoad(kind) {
  return dayLoad(kind, {});
}

function ytSave(kind, value) {
  const err = daySave(kind, value);
  if (err) ytMessage(`⚠ 沒存好：${err}`);
}

function ytMessage(text) {
  $("ytMessage").textContent = text;
  $("ytMessage").title = text;
}

// ───────── 帳號 ─────────

// 登入過期（同意畫面在「測試」狀態約 7 天）：Rust 端錯誤訊息以這幾個字開頭
const YT_EXPIRED = "YouTube 登入已過期";
// 配額用完：Rust 端錯誤訊息包含這幾個字
const YT_QUOTA = "今日 YouTube API 配額已用完";
/** 配額滿了之後先暫停背景輪詢這麼久（30 分鐘），避免繼續空打 API */
const YT_QUOTA_COOLDOWN_MS = 30 * 60 * 1000;
/** 平常沒有成品在等時，背景補查「今天新開的必選清單」的間隔（5 分鐘，每次只抓最新 1 頁＝1 點配額） */
const YT_PLAYLIST_IDLE_POLL_MS = 5 * 60 * 1000;
/** 點開播放清單選單時，距離上次檢查至少隔這麼久才補抓最新 1 頁（60 秒） */
const YT_PLAYLIST_PICKER_COOLDOWN_MS = 60 * 1000;

let ytExpired = false;
let ytExpiredNoticed = false;
let ytQuotaBlockedUntil = 0;
let ytPlaylistsLoadedFull = false;
let ytPlaylistsLastCheckAt = 0;
let ytPlaylistsBusy = false;

function ytQuotaBlocked() {
  return Date.now() < ytQuotaBlockedUntil;
}

function ytCheckQuota(e) {
  if (!String(e).includes(YT_QUOTA)) return false;
  ytQuotaBlockedUntil = Date.now() + YT_QUOTA_COOLDOWN_MS;
  return true;
}

async function ytShowAccount({ skipPlaylists = false } = {}) {
  const a = await invoke("yt_account");
  ytLoggedIn = a.logged_in;
  ytExpired = a.expired;
  if (!a.expired) ytExpiredNoticed = false;
  if (!a.logged_in) ytPlaylistsLoadedFull = false;
  $("ytAccount").textContent = a.expired ? `${a.channel}：登入已過期，請重新登入` : a.logged_in ? a.channel : "還沒登入";
  const bar = $("ytAccount").closest(".ac-account");
  bar.classList.toggle("on", a.logged_in);
  bar.classList.toggle("expired", a.expired);
  $("ytLoginBtn").textContent = a.expired ? "重新登入" : a.logged_in ? "換帳號" : "登入 YouTube";
  $("ytLogoutBtn").classList.toggle("hidden", !a.logged_in && !a.expired);
  $("ytPlaylistDefault").classList.toggle("hidden", !a.logged_in);
  if (a.expired && !ytExpiredNoticed) {
    ytExpiredNoticed = true;
    showNotice({ title: "YouTube 登入已過期", message: "到自動切段頁按「重新登入」；登入後自動上傳會接著跑。" });
  }
  if (a.logged_in && !skipPlaylists && !ytPlaylistsLoadedFull && !ytQuotaBlocked()) {
    ytLoadPlaylists({ recentOnly: false });
  }
  ytUpdate();
}

/** 任何 YouTube 呼叫的錯誤：是登入過期就更新帳號列（紅字＋提示一次），回傳是不是過期 */
function ytCheckExpired(e) {
  if (!String(e).startsWith(YT_EXPIRED)) return false;
  if (!ytExpired) ytShowAccount();
  return true;
}

$("ytLoginBtn").addEventListener("click", async () => {
  // 不停用按鈕：Google 擋下或關掉分頁時不會回來，再按一次就取消上一次、重開登入頁
  ytQuotaBlockedUntil = 0;
  ytPlaylistsLoadedFull = false;
  ytMessage("已開瀏覽器，請在 Google 頁面登入並允許…（沒反應就再按一次）");
  try {
    const channel = await invoke("yt_login", { settings });
    ytMessage(`登入完成：${channel}`);
  } catch (e) {
    if (String(e) === "CANCELED") return; // 被新的一次取代
    ytCheckQuota(e);
    ytMessage(String(e));
  }
  ytShowAccount();
});

$("ytLogoutBtn").addEventListener("click", async () => {
  await invoke("yt_logout").catch((e) => ytMessage(String(e)));
  ytPlaylists = [];
  ytPlaylistsLoadedFull = false;
  ytQuotaBlockedUntil = 0;
  ytMessage("");
  ytShowAccount();
});

// ───────── 每段要用的檔案、縮圖、播放清單 ─────────

/** 要上傳的檔：自己選的 ＞ 串接成品（上傳\MMDD-N.mp4）＞ 正片 */
function ytFileFor(n) {
  const picked = ytLoad("ytFiles")[n];
  if (picked) return picked;
  if (n === 0) return ytFullOutput(); // 全集：自動切段合成的全集.mp4
  const s = acStatus?.segments?.find((x) => x.n === n);
  if (s?.chain?.output && s.chain.state === "done") return s.chain.output;
  if (!s?.chain && s?.output && s.state === "done") return s.output;
  return "";
}

/** 自動切段合成好的全集（合成中、還沒合成＝""） */
function ytFullOutput() {
  return acStatus?.all && acStatus.all_progress == null ? acStatus.all : "";
}

/** 全集的標題（全集只帶說明、預設播放清單、預設標記，其他到 Studio 再改） */
function ytFullTitle() {
  return `關鍵時刻${dateInput.value.trim()}全集`;
}

/** 全集區的章節時間還有沒填的（--:--:--） */
function ytFullNoTimes(m) {
  return /--[:：]--[:：]--/.test(m?.description || "");
}

/** 縮圖：自己選的 ＞ 共用資料夾當天的 N.jpg */
function ytThumbFor(n) {
  return ytLoad("ytThumbs")[n] || ytThumbAuto[n] || "";
}

function ytIds(v) {
  if (Array.isArray(v)) return v.filter(Boolean);
  return typeof v === "string" ? v.split(",").filter(Boolean) : [];
}

/** 必選播放清單的名稱（設定頁，一行一個；{日期} 換成文稿日期） */
function ytRequiredNames() {
  const date = dateInput.value.trim();
  return (settings?.yt_required_playlists || "")
    .split("\n")
    .map((s) => s.trim())
    .filter(Boolean)
    .map((s) => s.replaceAll("{日期}", date));
}

/** 比對清單名稱用：全形半形統一、去掉所有空白（含全形空白、零寬字元）、不分大小寫 */
function ytNorm(s) {
  return String(s || "")
    .normalize("NFKC")
    .replace(/[\s\u200b-\u200d\u2060\ufeff]/g, "")
    .toLowerCase();
}

/** 用名稱找頻道上的播放清單（忽略空白、全形半形） */
function ytFindPlaylist(name) {
  return ytPlaylists.find((p) => ytNorm(p.title) === ytNorm(name));
}

/** 必選清單：已經建好的 ID、還沒建的名稱 */
function ytRequired() {
  const ids = [];
  const missing = [];
  for (const name of ytRequiredNames()) {
    const p = ytFindPlaylist(name);
    if (p) ids.push(p.id);
    else missing.push(name);
  }
  return { ids, missing };
}

/** 預設播放清單＝必選的＋上面那個選單另外加的（存成逗號分隔的 ID） */
function ytDefaultPlaylists() {
  return [...new Set([...ytRequired().ids, ...ytIds(settings?.yt_playlist_id || "")])];
}

/** 這段的播放清單：必選的一定有，再加這列自己選過的（沒選過就用預設） */
function ytPlaylistsFor(n) {
  const saved = ytLoad("ytPlaylists")[n];
  return [...new Set([...ytRequired().ids, ...(saved === undefined ? ytDefaultPlaylists() : ytIds(saved))])];
}

/** 共用資料夾（`\\伺服器\共用資料夾\1026關鍵`）裡的 1.jpg～6.jpg */
async function ytFindThumbs() {
  ytThumbAuto = {};
  ytThumbDir = "";
  const date = dateInput.value.trim();
  if (!/^\d{8}$/.test(date)) return;
  const txt = await invoke("sync_path", { settings, date }).catch(() => null);
  if (!txt) return;
  const dir = txt.replace(/[\\/][^\\/]*$/, "");
  ytThumbDir = dir;
  for (const m of ytMeta) {
    if (m.number === 0) continue; // 全集不設縮圖
    for (const ext of ["jpg", "png"]) {
      const p = `${dir}\\${m.number}.${ext}`;
      if (await invoke("path_exists", { path: p }).catch(() => false)) {
        ytThumbAuto[m.number] = p;
        break;
      }
    }
  }
}

async function ytRefreshMeta() {
  try {
    const text = await acCurrentTitles();
    ytMeta = await invoke("yt_meta", { text });
    // 全集（段號 0）：說明＝文稿最後的全集區（章節時間點），標記只用設定頁的預設標記
    const full = ytMeta.length ? await invoke("yt_full_meta", { text }) : null;
    if (full) ytMeta.push({ ...full, title: ytFullTitle() });
  } catch {
    ytMeta = [];
  }
  ytBuild();
  ytRefreshPickers(); // 換日期時必選的「關鍵時刻{日期}全集」也跟著換
  await ytFindThumbs();
  ytUpdate();
}

// ───────── 播放清單複選（可搜尋） ─────────

/** 按鈕顯示選了哪些；點開是搜尋框＋勾選清單（浮在畫面上，不會被表格裁掉） */
function ytPlaylistPicker(getIds, setIds, emptyText) {
  const wrap = document.createElement("div");
  wrap.className = "yt-pl-picker";
  const btn = document.createElement("button");
  btn.type = "button";
  btn.className = "ghost small yt-pl-btn";
  const pop = document.createElement("div");
  pop.className = "yt-pl-pop hidden";
  pop.innerHTML = `<input class="yt-pl-search" placeholder="搜尋播放清單" spellcheck="false" />
    <div class="yt-pl-list"></div>
    <div class="yt-pl-foot"><span class="yt-pl-n muted"></span><button type="button" class="ghost small yt-pl-clear">只留必選</button><button type="button" class="small yt-pl-done">完成</button></div>`;
  wrap.append(btn, pop);
  const search = pop.querySelector(".yt-pl-search");
  const list = pop.querySelector(".yt-pl-list");

  const summary = () => {
    const ids = getIds();
    const names = ids.map((id) => ytPlaylists.find((p) => p.id === id)?.title || "（找不到的清單）");
    btn.textContent = !ids.length ? emptyText : ids.length === 1 ? names[0] : `${names[0]} 等 ${ids.length} 個`;
    btn.title = names.length ? names.join("\n") : emptyText;
    pop.querySelector(".yt-pl-n").textContent = `已選 ${ids.length} 個`;
  };
  const render = () => {
    const ids = getIds();
    const q = ytNorm(search.value);
    // 已選的排前面，方便看
    const required = ytRequired().ids;
    const items = ytPlaylists.filter((p) => !q || ytNorm(p.title).includes(q)).sort((a, b) => ids.includes(b.id) - ids.includes(a.id));
    list.replaceChildren(
      ...items.map((p) => {
        const label = document.createElement("label");
        label.className = "yt-pl-item";
        const box = document.createElement("input");
        box.type = "checkbox";
        box.checked = ids.includes(p.id);
        // 必選的勾著、不能取消（改設定頁的「必選播放清單」）
        if (required.includes(p.id)) {
          box.disabled = true;
          label.classList.add("required");
          label.title = "必選（設定頁可改）";
        }
        box.onchange = () => {
          const cur = getIds().filter((x) => x !== p.id);
          if (box.checked) cur.push(p.id);
          setIds(cur);
          summary();
        };
        label.append(box, document.createTextNode(p.title));
        return label;
      }),
    );
    if (!items.length) list.textContent = ytPlaylists.length ? "找不到符合的清單" : "還沒讀到播放清單（請先登入）";
  };
  const place = () => {
    const r = btn.getBoundingClientRect();
    const w = 320;
    pop.style.left = `${Math.max(8, Math.min(r.left, window.innerWidth - w - 8))}px`;
    const below = window.innerHeight - r.bottom;
    if (below < 300 && r.top > below) {
      pop.style.top = "";
      pop.style.bottom = `${window.innerHeight - r.top + 4}px`;
    } else {
      pop.style.bottom = "";
      pop.style.top = `${r.bottom + 4}px`;
    }
  };

  btn.onclick = () => {
    const open = pop.classList.contains("hidden");
    ytClosePickers();
    if (!open) return;
    search.value = "";
    render();
    place();
    pop.classList.remove("hidden");
    search.focus();
    // 必選清單還沒出現時，點開選單順手補抓最新 1 頁（1 點配額），讓同事剛開的清單馬上出現
    if (
      ytLoggedIn &&
      !ytExpired &&
      !ytQuotaBlocked() &&
      ytRequired().missing.length > 0 &&
      Date.now() - ytPlaylistsLastCheckAt >= YT_PLAYLIST_PICKER_COOLDOWN_MS
    ) {
      ytLoadPlaylists({ recentOnly: ytPlaylistsLoadedFull });
    }
  };
  search.oninput = render;
  // 從別的地方複製來的名稱：自己接手貼上（只取第一行、去頭尾空白），貼完馬上篩選
  search.addEventListener("paste", (e) => {
    const text = e.clipboardData?.getData("text/plain");
    if (text == null) return; // 讀不到剪貼簿就交給瀏覽器預設的貼上
    e.preventDefault();
    const line = text.split(/\r?\n/).map((l) => l.trim()).find(Boolean) || "";
    const { selectionStart: a = search.value.length, selectionEnd: b = search.value.length } = search;
    search.value = search.value.slice(0, a) + line + search.value.slice(b);
    search.setSelectionRange(a + line.length, a + line.length);
    render();
  });
  // 右鍵也能貼：浮動視窗裡的右鍵不要被當成點到外面
  search.addEventListener("mousedown", (e) => e.stopPropagation());
  // 注意不能寫成 `=> e.key === "Escape" && …`：on 事件回傳 false 會擋掉打字、刪除、Ctrl+V
  search.addEventListener("keydown", (e) => {
    if (e.key === "Escape") pop.classList.add("hidden");
  });
  pop.querySelector(".yt-pl-clear").onclick = () => {
    setIds([]);
    summary();
    render();
  };
  pop.querySelector(".yt-pl-done").onclick = () => pop.classList.add("hidden");
  wrap.refresh = () => {
    summary();
    if (!pop.classList.contains("hidden")) render();
  };
  summary();
  return wrap;
}

function ytClosePickers() {
  document.querySelectorAll(".yt-pl-pop").forEach((p) => p.classList.add("hidden"));
}
document.addEventListener("mousedown", (e) => {
  if (!e.target.closest(".yt-pl-picker")) ytClosePickers();
});
$("page-autocut").addEventListener("scroll", ytClosePickers, { passive: true });

function ytMergePlaylists(incoming) {
  const byId = new Map(ytPlaylists.map((p) => [p.id, p]));
  for (const p of incoming) byId.set(p.id, p);
  ytPlaylists = [...byId.values()].sort((a, b) => a.title.localeCompare(b.title, "zh-Hant"));
}

/** 讀頻道的播放清單；recentOnly=true 只抓最新 1 頁（1 點配額）合併進快取，失敗時保留既有快取。 */
async function ytLoadPlaylists({ recentOnly = false } = {}) {
  if (ytPlaylistsBusy) return;
  ytPlaylistsBusy = true;
  ytPlaylistsLastCheckAt = Date.now();
  try {
    const list = await invoke("yt_playlists", { settings, recentOnly });
    ytQuotaBlockedUntil = 0;
    if (recentOnly && ytPlaylistsLoadedFull) {
      ytMergePlaylists(list);
    } else {
      ytPlaylists = list.slice().sort((a, b) => a.title.localeCompare(b.title, "zh-Hant"));
      ytPlaylistsLoadedFull = !recentOnly;
    }
    if ($("ytAccount").textContent.includes("待讀取頻道名")) {
      ytShowAccount({ skipPlaylists: true });
    }
  } catch (e) {
    if (ytCheckExpired(e)) return;
    ytCheckQuota(e);
    ytMessage(`讀不到播放清單：${e}`);
  } finally {
    ytPlaylistsBusy = false;
  }
  ytRefreshPickers();
  ytUpdate();
}

function ytRefreshPickers() {
  $("ytPlaylistDefault").firstElementChild?.refresh();
  for (const el of Object.values(ytRowEls)) el.picker?.refresh();
}

// 上面那個是預設：還沒自己選過的列跟著預設
$("ytPlaylistDefault").replaceChildren(
  ytPlaylistPicker(
    () => ytDefaultPlaylists(),
    (ids) => {
      settings.yt_playlist_id = ids.join(",");
      persistSettings();
      for (const el of Object.values(ytRowEls)) el.picker?.refresh();
    },
    "預設：不加播放清單",
  ),
);

// ───────── 表格 ─────────

/** 有標題的段各一列；只在段落組成或日期改變時重建，選單開到一半不會被洗掉 */
function ytBuild() {
  const tbody = $("ytRows");
  const numbers = ytMeta.map((m) => m.number).join(",");
  if (tbody.dataset.numbers !== numbers || tbody.dataset.date !== dateInput.value.trim()) {
    tbody.dataset.numbers = numbers;
    tbody.dataset.date = dateInput.value.trim();
    ytRowEls = {};
    tbody.replaceChildren(
      ...ytMeta.map((m) => {
        const n = m.number;
        const tr = document.createElement("tr");
        tr.innerHTML = `<td>${ytName(n)}</td><td class="yt-main"><div class="yt-title"></div><div class="yt-count"></div></td>
          <td class="yt-thumb"></td><td class="yt-pl"></td><td class="yt-file"></td><td class="yt-status"></td><td class="ac-actions"></td>`;
        const el = {
          tr,
          title: tr.querySelector(".yt-title"),
          count: tr.querySelector(".yt-count"),
          thumb: tr.querySelector(".yt-thumb"),
          file: tr.querySelector(".yt-file"),
          status: tr.querySelector(".yt-status"),
          actions: tr.querySelector(".ac-actions"),
        };
        el.picker = ytPlaylistPicker(
          () => ytPlaylistsFor(n),
          (ids) => {
            const all = ytLoad("ytPlaylists");
            all[n] = ids;
            ytSave("ytPlaylists", all);
          },
          "不加清單",
        );
        tr.querySelector(".yt-pl").append(el.picker);
        // 檔案、縮圖都是點了就選（縮圖從共用資料夾開）
        el.fileBtn = Object.assign(document.createElement("button"), { type: "button", className: "yt-file-btn", onclick: () => ytPick(n) });
        el.file.append(el.fileBtn);
        ytRowEls[n] = el;
        return tr;
      }),
    );
    if (!ytMeta.length) {
      const tr = document.createElement("tr");
      tr.innerHTML = `<td colspan="7" class="muted">文稿還沒有段落標題</td>`;
      tbody.append(tr);
    }
    acLabelCells(tbody);
  }
  for (const m of ytMeta) {
    const el = ytRowEls[m.number];
    if (!el) continue;
    el.m = m;
    el.title.textContent = m.title;
    el.title.title = `${m.title}\n\n${m.description}${m.warnings.length ? `\n\n⚠ ${m.warnings.join("\n⚠ ")}` : ""}`;
    ytCount(el);
    el.picker.refresh();
  }
  ytUpdate();
}

/** 實際送出的標記：預設標記 → 文稿的後臺關鍵字（Rust 端去重複、超過 500 字的從後面截掉） */
function ytTagsFor(m) {
  return [settings?.yt_default_tags || "", (m?.keywords || []).join(",")].filter((s) => s.trim()).join(",");
}

/** 只有標記超過 500 字時才提醒（跟 Studio 一樣算：含逗號，有空白的標記加引號） */
function ytCount(el) {
  const tags = [...new Set(ytTagsFor(el.m).split(/[,，、\n]/).map((t) => t.trim()).filter(Boolean))];
  const total = tags.reduce((a, t) => a + t.length + (t.includes(" ") ? 2 : 0), 0) + Math.max(0, tags.length - 1);
  el.count.textContent = total > 500 ? `標記 ${total}/500，後面的後臺關鍵字會截掉` : "";
}

/** 縮圖框：有圖顯示小圖，沒有顯示「未取得」；都可以點來自己選 */
function ytThumbCell(el, n) {
  const thumb = ytThumbFor(n);
  if (el.thumbPath === thumb && el.thumb.firstChild) return; // 沒變不重畫（避免閃）
  el.thumbPath = thumb;
  const btn = document.createElement("button");
  btn.type = "button";
  btn.className = "yt-thumb-btn";
  btn.title = thumb ? `${thumb}\n點一下換別張` : "共用資料夾沒有這段的縮圖，點一下自己選";
  btn.onclick = () => ytPickThumb(n);
  const empty = () => btn.replaceChildren(Object.assign(document.createElement("span"), { className: "yt-thumb-empty", textContent: "未取得縮圖\n點一下選擇" }));
  if (thumb) {
    const img = document.createElement("img");
    img.alt = thumb.split(/[\\/]/).pop();
    img.src = convertFileSrc(thumb);
    img.onerror = empty;
    btn.append(img);
  } else empty();
  el.thumb.replaceChildren(btn);
}

/** 檔案、縮圖、狀態、按鈕（監看狀態、上傳進度變了就更新） */
async function ytUpdate() {
  const files = Object.fromEntries(ytMeta.map((m) => [m.number, ytFileFor(m.number)]));
  const paths = Object.values(files).filter(Boolean);
  if (paths.length) ytDone = { ...ytDone, ...(await invoke("yt_uploaded", { paths }).catch(() => ({}))) };
  for (const m of ytMeta) {
    const el = ytRowEls[m.number];
    if (!el) continue;
    const n = m.number;
    const path = files[n];
    el.fileBtn.textContent = path ? path.split(/[\\/]/).pop() : "還沒有成品，點一下選檔";
    el.fileBtn.classList.toggle("empty", !path);
    el.fileBtn.title = path ? `${path}\n點一下換別的檔` : "點一下選要上傳的影片";
    ytThumbCell(el, n);

    const up = ytUploads[n];
    // 哪支影片：文稿這段的 YT 連結（大家共用，以它為準）＞ 剛傳完的 ＞ 本機上傳紀錄
    const docId = ytLinkId(ytDocLink(n));
    let id = docId || (up?.state === "done" ? up.video_id : ytDone[path]);
    el.videoId = id;
    // 再跟 YouTube 對一次：被刪掉（或連結打錯）就當沒傳過
    const remote = id ? ytRemote[id] : undefined;
    const deleted = remote && !remote.privacy;
    if (deleted) id = null;
    el.tr.classList.toggle("yt-uploaded", !!id && up?.state !== "uploading");
    let label = "";
    let cls = "";
    if (up?.state === "uploading") [label, cls] = [`上傳中 ${Math.round(up.progress * 100)}%`, "ok"];
    else if (up?.state === "failed") [label, cls] = ["失敗", "bad"];
    else if (up?.state === "canceled") label = "已取消";
    else if (deleted) [label, cls] = [docId ? "文稿連結的影片找不到" : "YouTube 上已刪除", "bad"];
    else if (id) [label, cls] = [remote || !docId ? `已上傳（${ytPrivacyLabel(remote)}）` : "已上傳", "done"];
    else if (settings?.yt_auto_upload && ytAutoStopped(n)) label = "已停止自動上傳";
    else if (ytWaitingFor(m)) [label, cls] = [`等${ytWaitingFor(m).join("、")}`, "wait"];
    else label = path ? "未上傳" : "";
    el.status.replaceChildren();
    if (label) {
      const pill = document.createElement("span");
      acPill(pill, label, cls, up?.state === "uploading" ? up.progress : null);
      if (up?.error) pill.title = up.error;
      el.status.append(pill);
    }
    if (up?.warning) el.status.append(Object.assign(document.createElement("div"), { className: "yt-warn", textContent: up.warning }));

    el.actions.replaceChildren();
    const button = (text, cls, onclick) => el.actions.append(Object.assign(document.createElement("button"), { type: "button", className: cls, textContent: text, onclick }));
    if (up?.state === "uploading") {
      // 取消也記成「停止自動上傳」：不然工具重開後自動上傳會再傳一次
      button("取消", "ghost small danger", () => {
        if (settings?.yt_auto_upload) ytSetAutoStopped(n, true);
        invoke("yt_cancel", { n });
      });
      continue;
    }
    if (id) button("開 Studio", "ghost small", () => invoke("yt_open", { videoId: id }).catch((e) => ytMessage(String(e))));
    if (path) button(id ? "再傳一次" : "上傳", id ? "ghost small" : "small", () => ytUpload(m, path, !!id));
    // 自動上傳開著、這段還沒傳：可以單獨停掉（例如遮蓋失效要重出），其他段照常自動傳
    if (settings?.yt_auto_upload && !id) {
      if (ytAutoStopped(n)) button("恢復自動上傳", "ghost small", () => ytSetAutoStopped(n, false));
      else button("停止自動上傳", "ghost small danger", () => ytSetAutoStopped(n, true));
    }
  }
  ytFetchStates(Object.values(ytRowEls).map((el) => el.videoId).filter(Boolean));
  ytAutoUpload();
}

// ───────── 文稿的 YT 連結（檔頭「串N」）：讀出影片 ID、上傳完回寫短網址 ─────────

/** 文稿頁第 n 段的 YT 連結欄（app.js 的 segments）；0＝檔頭「全集」的連結 */
function ytLinkInput(n) {
  return n === 0 ? fullLinkInput : segments[n - 1]?.link;
}

function ytDocLink(n) {
  return ytLinkInput(n)?.value.trim() || "";
}

/** 畫面上顯示的段名 */
function ytName(n) {
  return n === 0 ? "全集" : `第 ${n} 段`;
}

/** youtu.be/ID、youtube.com/watch?v=ID、/shorts/ID、/live/ID → ID；不是 YouTube 網址回傳 "" */
function ytLinkId(url) {
  const m =
    url.match(/youtu\.be\/([\w-]{11})/) ||
    url.match(/youtube\.com\/(?:watch\?(?:.*&)?v=|shorts\/|live\/|embed\/)([\w-]{11})/) ||
    url.match(/studio\.youtube\.com\/video\/([\w-]{11})/);
  return m ? m[1] : "";
}

/** 上傳完把短網址填進文稿這段的 YT 連結；原本有別的連結就先問。
 *  先讀共用資料夾最新的文稿再改（docAutoEdit），不會用工具裡舊的文稿蓋掉別人的修改 */
async function ytWriteLink(n, videoId) {
  const url = `https://youtu.be/${videoId}`;
  const ok = await docAutoEdit(`${ytName(n)}的 YT 連結`, async () => {
    const input = ytLinkInput(n);
    if (!input) return false;
    const old = input.value.trim();
    if (ytLinkId(old) === videoId) return false;
    if (old) {
      const yes = await dialog.ask(`${ytName(n)}的 YT 連結原本是\n${old}\n\n要換成剛上傳的\n${url}\n嗎？`, {
        title: "更新文稿的 YT 連結",
        kind: "warning",
        okLabel: "換成新的",
        cancelLabel: "保留原本的",
      });
      if (!yes) return false;
    }
    input.value = url;
    return true;
  });
  if (ok) ytMessage(`${ytName(n)}的連結已寫進文稿：${url}`);
}

// ───────── YouTube 上的實際狀態（公開／私人／不公開／排程／已刪除） ─────────

function ytPrivacyLabel(remote) {
  if (!remote) return "私人"; // 還沒查到：剛傳完一定是私人
  if (remote.publish_at && remote.privacy === "private") return "排程公開";
  return { private: "私人", unlisted: "不公開", public: "公開" }[remote.privacy] || remote.privacy;
}

/** 傳過的影片每 2 分鐘最多查一次（1 個配額單位查 50 支） */
async function ytFetchStates(ids) {
  if (!ytLoggedIn || ytRemoteBusy || ytQuotaBlocked()) return;
  const now = Date.now();
  const due = [...new Set(ids)].filter((id) => !(now - (ytRemoteAt[id] || 0) < 120000));
  if (!due.length) return;
  ytRemoteBusy = true;
  due.forEach((id) => (ytRemoteAt[id] = now));
  try {
    ytRemote = { ...ytRemote, ...(await invoke("yt_video_states", { settings, ids: due })) };
    ytRemoteBusy = false;
    ytUpdate();
  } catch (e) {
    ytRemoteBusy = false; // 查不到（沒網路、配額）就先照本機紀錄顯示
    ytCheckExpired(e);
    ytCheckQuota(e);
  }
}

async function ytPick(n) {
  const current = ytFileFor(n);
  const defaultPath = current ? current.replace(/[\\/][^\\/]*$/, "") : undefined;
  const path = await dialog.open({ multiple: false, defaultPath, filters: [{ name: "影片", extensions: ["mp4", "mov", "mkv"] }] });
  if (!path) return;
  const all = ytLoad("ytFiles");
  all[n] = path;
  ytSave("ytFiles", all);
  ytUpdate();
}

async function ytPickThumb(n) {
  const current = ytThumbFor(n);
  const defaultPath = current ? current.replace(/[\\/][^\\/]*$/, "") : ytThumbDir || undefined;
  const path = await dialog.open({ multiple: false, defaultPath, filters: [{ name: "圖片", extensions: ["jpg", "jpeg", "png"] }] });
  if (!path) return;
  const all = ytLoad("ytThumbs");
  all[n] = path;
  ytSave("ytThumbs", all);
  ytUpdate();
}

// ───────── 上傳 ─────────

async function ytUpload(m, path, again, auto = false) {
  const n = m.number;
  if (again) {
    const ok = await dialog.ask(`${ytName(n)}已經上傳過，要再傳一支新的私人影片嗎？`, {
      title: "再傳一次",
      kind: "warning",
      okLabel: "再傳",
      cancelLabel: "取消",
    });
    if (!ok) return;
  }
  // 上傳前先讀共用資料夾最新的文稿：標題、說明、後臺關鍵字、YT 連結都用最新的
  const fresh = await syncFresh();
  if (fresh === "conflict") {
    ytMessage(`${ytName(n)}先不上傳：文稿和共用資料夾的版本不一樣，處理完衝突再傳`);
    if (auto) ytAutoTried.delete(path); // 處理完衝突後自動上傳會再試
    return;
  }
  await ytRefreshMeta();
  // 手動按上傳時先清除配額冷卻，方便配額重置後立刻重試
  if (!auto) ytQuotaBlockedUntil = 0;
  // 必選清單可能是登入後才開的：上傳前只補抓最新 1 頁（1 點配額），才加得進去又不浪費配額
  if (ytLoggedIn && !ytQuotaBlocked() && ytRequired().missing.length) {
    await ytLoadPlaylists({ recentOnly: ytPlaylistsLoadedFull });
  }
  m = ytMeta.find((x) => x.number === n);
  if (!m) return ytMessage(`最新的文稿裡沒有${ytName(n)}的標題，沒有上傳`);
  if (auto && ytLinkId(ytDocLink(n))) return ytMessage(`最新的文稿裡${ytName(n)}已經有 YT 連結（別台電腦傳過），不自動上傳`);
  if (auto && ytMissing(m).length) {
    ytAutoTried.delete(path);
    return ytUpdate(); // 最新的文稿資料還沒齊，回去等
  }
  const footer = (settings.yt_description_footer || "").trim();
  const req = {
    n: m.number,
    path,
    title: m.title,
    description: footer ? `${m.description}\n\n${footer}` : m.description,
    tags: ytTagsFor(m),
    thumbnail: ytThumbFor(m.number) || null,
    playlist_ids: ytPlaylistsFor(m.number),
  };
  try {
    await invoke("yt_upload", { settings, req });
    ytMessage("");
  } catch (e) {
    ytMessage(String(e));
    ytCheckQuota(e);
    if (ytCheckExpired(e)) ytAutoTried.delete(path); // 重新登入後自動上傳會再試
  }
}

// 自動上傳：成品做好、登入了、還沒傳過，就自動傳（每個檔這次開程式只自動試一次）
const ytAutoTried = new Set();

/** 自動上傳用的檔：只認自動切段做出來的成品（不傳自己選的檔），有串接就等串接完成 */
/** 這一段被按了「停止自動上傳」（單集，依日期存；手動「上傳」照常可以按） */
function ytAutoStopped(n) {
  return !!ytLoad("ytAutoStop")[n];
}

function ytSetAutoStopped(n, stopped) {
  const all = ytLoad("ytAutoStop");
  if (stopped) all[n] = true;
  else delete all[n];
  ytSave("ytAutoStop", all);
  ytMessage(stopped ? `${ytName(n)}停止自動上傳` : `${ytName(n)}恢復自動上傳`);
  ytUpdate();
}

function ytAutoPath(n) {
  if (n === 0) return ytFullOutput();
  const s = acStatus?.segments?.find((x) => x.n === n);
  return s?.chain ? (s.chain.state === "done" ? s.chain.output : "") : s?.state === "done" && !s.stale ? s.output : "";
}

/** 設定頁勾的「自動上傳前要備齊」裡，這段還缺哪些 */
function ytMissing(m) {
  const miss = [];
  if (m.number === 0) {
    // 全集：等章節時間回寫進文稿（說明要用）；縮圖、後臺關鍵字不管
    if (ytFullNoTimes(m)) miss.push("章節時間");
    if (settings.yt_require_playlist) for (const name of ytRequired().missing) miss.push(`播放清單「${name}」`);
    return miss;
  }
  if (settings.yt_require_thumbnail && !ytThumbFor(m.number)) miss.push("縮圖");
  if (settings.yt_require_keywords && !m.keywords.length) miss.push("後臺關鍵字");
  if (settings.yt_require_playlist) for (const name of ytRequired().missing) miss.push(`播放清單「${name}」`);
  return miss;
}

/** 這段在等資料（成品好了、還沒傳、資料沒齊）：回傳缺的東西，不是在等就回傳 null */
function ytWaitingFor(m) {
  if (!settings?.yt_auto_upload || ytAutoStopped(m.number)) return null;
  const path = ytAutoPath(m.number);
  if (!path || ytLinkId(ytDocLink(m.number)) || ytDone[path] || (ytUploads[m.number] && !ytExpired)) return null;
  if (ytExpired) return ["重新登入"]; // 過期時清單也讀不到，別誤報成「等播放清單」
  const miss = ytMissing(m);
  return miss.length ? miss : null;
}

async function ytAutoUpload() {
  if (!settings?.yt_auto_upload || !ytLoggedIn) return;
  for (const m of ytMeta) {
    const path = ytAutoPath(m.number);
    // 文稿這段已經有 YT 連結＝已經傳過（可能是別台電腦或 Studio 手動傳的），不自動再傳
    if (!path || ytAutoStopped(m.number) || ytLinkId(ytDocLink(m.number)) || ytDone[path] || ytAutoTried.has(path) || ytUploads[m.number]?.state === "uploading") continue;
    if (ytMissing(m).length) continue; // 資料還沒齊，先等（狀態欄顯示「等…」）
    ytAutoTried.add(path);
    const done = await invoke("yt_uploaded", { paths: [path] }).catch(() => ({}));
    if (done[path]) {
      ytDone[path] = done[path];
      continue;
    }
    ytMessage(`${ytName(m.number)}成品做好了，自動上傳中`);
    ytUpload(m, path, false, true);
  }
}

// 有段在等資料時，每分鐘看一次：當天的播放清單建了沒、共用資料夾的文稿有沒有人改過（沒在編輯就載入，
// 跟點進文稿時一樣）、縮圖到了沒
setInterval(async () => {
  const waiting = ytMeta.map((m) => ytWaitingFor(m)).filter(Boolean);
  // 必選清單還沒找到時，只抓最新 1 頁（1 點配額）合併進快取：
  // 有成品正在等播放清單就每分鐘看一次，平常沒在等就每 5 分鐘看一次；配額滿了就先暫停輪詢
  if (ytLoggedIn && !ytExpired && !ytQuotaBlocked() && ytRequired().missing.length > 0) {
    const waitingPlaylist = waiting.some((miss) => miss.some((x) => x.startsWith("播放清單")));
    const gap = waitingPlaylist ? 0 : YT_PLAYLIST_IDLE_POLL_MS;
    if (Date.now() - ytPlaylistsLastCheckAt >= gap) {
      await ytLoadPlaylists({ recentOnly: ytPlaylistsLoadedFull });
    }
  }
  if (!waiting.length) return;
  if (syncLoads() && sync.path && !sync.busy && !sync.conflict && !sync.dirty && !syncPaused()) {
    try {
      const mtime = await invoke("sync_stat", { path: sync.path });
      if ((mtime ?? null) !== sync.mtime) await syncPull(); // 載入後 onDocRefreshed 會重讀標題、關鍵字
    } catch (e) {
      // 共用資料夾暫時連不到：這個迴圈每分鐘會再看一次
      console.warn("自動上傳等待中，讀不到共用文稿", e);
    }
  }
  await ytFindThumbs();
  ytUpdate();
}, 60000);

listen("yt-upload", (e) => {
  const u = e.payload;
  ytUploads[u.n] = u;
  if (u.state === "done") {
    ytDone[u.path] = u.video_id;
    showNotice({ title: `${ytName(u.n)}已上傳 YouTube（私人）`, message: `https://youtu.be/${u.video_id}` });
    ytWriteLink(u.n, u.video_id);
  }
  if (u.state === "failed") {
    ytMessage(`${ytName(u.n)}上傳失敗：${u.error}`);
    // 傳到一半過期：重新登入後讓自動上傳再試一次
    if (ytCheckExpired(u.error)) {
      ytAutoTried.delete(u.path);
      delete ytUploads[u.n];
    }
  }
  ytUpdate();
});

listen("autocut-status", () => ytUpdate());

// 文稿改了（打字、換日期、匯入、同步讀進來）就重讀標題；跟 autocut.js 的同一個鉤子串起來
const ytPrevDocRefreshed = window.onDocRefreshed;
window.onDocRefreshed = () => {
  ytPrevDocRefreshed?.();
  clearTimeout(ytMetaTimer);
  ytMetaTimer = setTimeout(ytRefreshMeta, 500);
};
const ytPrevSettingsChanged = window.onSettingsChanged;
window.onSettingsChanged = () => {
  ytPrevSettingsChanged?.();
  if (settings) {
    ytBuild();
    ytRefreshPickers();
  }
};

(async function ytInit() {
  while (!settings) await new Promise((r) => setTimeout(r, 100));
  ytRefreshPickers();
  ytShowAccount();
  ytRefreshMeta();
})();
