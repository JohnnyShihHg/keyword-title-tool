// --- 共用資料夾同步 ---
// 當天資料夾的 txt（路徑見設定）。工具不建資料夾、也不自己建 txt：第一個人按「寫入」或
// 「存成 txt」存到當天資料夾後，大家才開始自動同步。開啟時、開始編輯前看一次有沒有人改過；
// 修改後約 2 秒寫回，寫入前比對內容，別人在我修改時也改過就詢問，不會自動蓋掉別人的。
// 依賴 app.js：invoke、$、dateInput、settings、collect、hasContent、applyDoc、saveDraft、changed、refresh、today。

const sync = {
  path: null, // 目前同步的檔案；null＝關閉或日期不完整
  mtime: null, // 上次讀到／寫入時的修改時間（只用來判斷要不要重讀）
  text: null, // 上次讀到／寫入的內容；null＝還不知道有這個檔案（不會自動寫）
  folder: false, // 當天資料夾在不在
  dirty: false, // 有修改還沒寫回
  detached: null, // 清空全部後暫停同步的檔案路徑（只能按載入恢復）
  rev: 0, // 每次修改 +1，寫入途中又改了就再寫一次
  busy: false,
  conflict: false, // 衝突對話框開著，或選了「先不要」
  writeTimer: null,
  openTimer: null,
};

const syncOn = () => !!settings?.sync_enabled;
const syncWrites = () => syncOn() && settings.sync_auto_write;
const syncLoads = () => syncOn() && settings.sync_auto_load;
const syncPaused = () => !!sync.path && sync.detached === sync.path;
const clock = () => new Date().toLocaleTimeString("zh-TW", { hour12: false });

function setSyncStatus(text, kind = "") {
  const el = $("syncStatus");
  el.textContent = text;
  el.className = `sync-status muted ${kind}`;
  el.title = sync.path || "";
  updateSyncButtons();
}

/**
 * 資料夾還沒建立、畫面是空的、清空後暫停中都不能寫（清空後只能載入）。
 * 「載入」一律可以按：按下去才讀，沒有 txt 會在狀態列說明（不能靠之前讀到的狀態決定，
 * 清空後換了日期或暫停中都不會再自動讀，按鈕會一直灰掉）。
 */
function updateSyncButtons() {
  $("syncBtns").classList.toggle("hidden", !syncOn() || !sync.path);
  const write = $("syncWriteBtn");
  const why = !sync.folder ? "當天資料夾尚未建立" : syncPaused() ? "已清空畫面，只能載入" : !hasContent() ? "畫面上沒有內容可以寫入" : "";
  write.disabled = !!why;
  write.title = why || "把畫面上的內容寫進共用資料夾（還沒有 txt 時會建立）";
}

function syncFailed(e, doing) {
  if (e?.kind === "nofolder") sync.folder = false;
  const msg = {
    unreachable: "⚠ 連不上共用資料夾，先存在這台電腦",
    permission: "⚠ 沒有共用資料夾的權限" + (doing === "write" ? "，無法寫入（仍可載入）" : ""),
    nofolder: "⚠ 當天資料夾尚未建立",
    nofile: "☁ 共用資料夾還沒有今天的 txt，按「寫入」或「存成 txt」建立後開始同步",
    verify: "⚠ 寫入後比對不一致，請檢查網路或手動「存成 txt」",
  }[e?.kind];
  setSyncStatus(msg || `⚠ 同步失敗：${e?.message ?? e}`, e?.kind === "nofile" ? "" : "bad");
}

/** 日期或同步設定改了：換到對應的檔案再讀一次。 */
function syncOpenSoon() {
  clearTimeout(sync.openTimer);
  sync.openTimer = setTimeout(syncOpen, 600);
}

async function syncOpen() {
  if (!syncOn()) {
    sync.path = null;
    return setSyncStatus("");
  }
  const path = await invoke("sync_path", { settings, date: dateInput.value.trim() });
  if (path !== sync.path) {
    Object.assign(sync, { path, mtime: null, text: null, folder: false, conflict: false });
  }
  if (!path) return setSyncStatus("⚠ 日期不完整，暫停同步", "bad");
  await syncPull({ load: syncLoads() });
}

/** 讀共用資料夾。load：別人改過且自己沒在改就載入（雙方都改過就詢問）；false 只更新狀態。 */
async function syncPull({ load = true } = {}) {
  if (!sync.path || sync.busy) return;
  sync.busy = true;
  const rev = sync.rev;
  try {
    const f = await invoke("sync_read", { path: sync.path });
    sync.folder = f.folder;
    if (!f.exists) {
      sync.mtime = null;
      sync.text = null;
      return syncFailed({ kind: f.folder ? "nofile" : "nofolder" });
    }
    if (syncPaused()) return setSyncStatus("⏸ 已清空畫面，自動同步暫停（按「載入」恢復）");
    // 檔案內容就是畫面上這份（例如剛「存成 txt」存到這裡）：直接接上
    const mine = (await invoke("render_document", { doc: collect() })).text.replace(/\r?\n/g, "\r\n");
    if (f.text === sync.text || f.text === mine) {
      sync.text = f.text;
      sync.mtime = f.mtime;
      if (f.text === mine && rev === sync.rev) sync.dirty = false;
      if (sync.dirty) scheduleSyncWrite();
      else setSyncStatus(`☁ 已同步 ${clock()}`, "ok");
      saveDraft();
    } else if (!load) {
      setSyncStatus("☁ 共用資料夾有更新的版本（自動載入已關閉，可按「載入」）");
    } else if ((!sync.dirty || !hasContent()) && rev === sync.rev) {
      await loadSynced(f);
    } else {
      showConflict(f);
    }
  } catch (e) {
    syncFailed(e, "read");
  } finally {
    sync.busy = false;
  }
}

async function loadSynced(f) {
  const doc = await invoke("import_text", { text: f.text, settings });
  applyDoc(doc);
  Object.assign(sync, { text: f.text, mtime: f.mtime, dirty: false, conflict: false, detached: null });
  saveDraft();
  refresh();
  const count = doc.segments.filter((s) => s.text).length;
  setSyncStatus(`☁ 已載入共用資料夾的版本（${count} 段）${clock()}`, "ok");
}

function cancelSyncWrite() {
  clearTimeout(sync.writeTimer);
  sync.writeTimer = null;
}

/** 自動寫回：只在已經有今天的 txt、沒有暫停、沒有衝突時。 */
function scheduleSyncWrite() {
  cancelSyncWrite();
  if (!syncWrites() || !sync.path || sync.text === null || sync.conflict || syncPaused()) return;
  sync.writeTimer = setTimeout(() => syncPush(), 2000);
}

/** create：還沒有 txt 時建立（只有按「寫入」才會）。force：衝突時選了用自己的蓋過去。 */
async function syncPush({ force = false, create = false } = {}) {
  cancelSyncWrite();
  if (!sync.path || !hasContent()) return false; // 空白不寫，免得把共用資料夾的稿子洗掉
  if (sync.busy) {
    scheduleSyncWrite();
    return false;
  }
  sync.busy = true;
  const rev = sync.rev;
  setSyncStatus("☁ 寫入中…");
  try {
    const rendered = await invoke("render_document", { doc: collect() });
    const w = await invoke("sync_write", { path: sync.path, content: rendered.text, known: sync.text, force, create });
    Object.assign(sync, { mtime: w.mtime, text: w.text, conflict: false, detached: null, folder: true });
    if (rev === sync.rev) sync.dirty = false;
    else scheduleSyncWrite();
    saveDraft();
    setSyncStatus(`☁ 已同步 ${clock()}（已讀回確認）`, "ok");
    return true;
  } catch (e) {
    if (e?.kind === "conflict") {
      sync.busy = false;
      const f = await invoke("sync_read", { path: sync.path }).catch((err) => {
        console.warn("衝突時重新讀取失敗", err);
        return null;
      });
      if (f?.exists) showConflict(f);
      return false;
    }
    syncFailed(e, "write");
    return false;
  } finally {
    sync.busy = false;
  }
}

// --- 工具自己改文稿（回寫 YT 連結、全集章節時間）、自動上傳前：先讀共用資料夾最新的版本 ---
// 以前是直接改畫面再寫回：工具裡的文稿如果不是最新的（別台電腦改過、這台還沒讀），寫回時就會跳衝突，
// 選「用我的蓋過去」就把別人的修改蓋掉了。現在一律「先讀最新 → 改 → 馬上寫回」。

const syncSleep = (ms) => new Promise((r) => setTimeout(r, ms));
let syncPendingEdits = []; // 衝突沒處理完，先擱著的自動修改（處理完衝突再補做）

/**
 * 把共用資料夾最新的版本讀進工具。回傳：
 * "ok"＝畫面上已經是最新的（或沒開同步、還沒有 txt）；
 * "conflict"＝這台也有還沒寫回的修改、對方也改過（已跳出衝突視窗，不要接著改）；
 * "error"＝讀不到共用資料夾（狀態列已顯示原因）。
 */
async function syncFresh() {
  if (!syncOn() || !sync.path || syncPaused()) return "ok";
  for (let i = 0; sync.busy && i < 150; i++) await syncSleep(100);
  if (sync.busy) return "error";
  if (sync.conflict) return "conflict";
  sync.busy = true;
  try {
    const f = await invoke("sync_read", { path: sync.path });
    sync.folder = f.folder;
    if (!f.exists) return "ok"; // 還沒有 txt：沒有別人的版本會被蓋掉
    if (f.text === sync.text) {
      sync.mtime = f.mtime;
      return "ok";
    }
    const mine = (await invoke("render_document", { doc: collect() })).text.replace(/\r?\n/g, "\r\n");
    if (f.text === mine) {
      Object.assign(sync, { text: f.text, mtime: f.mtime });
      return "ok";
    }
    if (!sync.dirty || !hasContent()) {
      await loadSynced(f);
      return "ok";
    }
    showConflict(f);
    return "conflict";
  } catch (e) {
    syncFailed(e, "read");
    return "error";
  } finally {
    sync.busy = false;
  }
}

/**
 * 工具自動改文稿：先讀最新的 → apply()（回傳 false＝沒改東西）→ 有開自動寫入就馬上寫回。
 * 衝突時先不改，等使用者處理完衝突再補做；讀不到共用資料夾時照樣改（之後寫回會比對內容，不會蓋掉別人的）。
 * 回傳是否已經改進畫面。
 */
async function docAutoEdit(label, apply) {
  const state = await syncFresh();
  if (state === "conflict") {
    syncPendingEdits.push({ label, apply });
    setSyncStatus(`⚠ 和共用資料夾的版本不一樣，${label}等衝突處理完再寫入`, "bad");
    return false;
  }
  if ((await apply()) === false) return false;
  changed();
  if (syncWrites() && sync.path && sync.text !== null && !sync.conflict && !syncPaused()) await syncPush();
  return true;
}

/** 衝突處理完（載入對方的或用自己的蓋過去）：補做先擱著的自動修改 */
async function syncRunPendingEdits() {
  const edits = syncPendingEdits;
  syncPendingEdits = [];
  for (const e of edits) await docAutoEdit(e.label, e.apply);
}

/** 「存成 txt」剛好存到共用資料夾的今天的檔案：就當作建立了，開始同步。 */
async function syncAfterSave(savedPath) {
  const norm = (p) => p.replace(/\\/g, "/").toLowerCase();
  if (norm(savedPath) !== norm(sync.path)) return;
  sync.detached = null;
  sync.rev++;
  await syncPull({ load: false });
}

/** 清空全部：只清畫面，這個檔案暫停同步，不會把空白寫回共用資料夾。 */
async function syncDetach() {
  cancelSyncWrite();
  if (!syncOn()) return;
  const path = await invoke("sync_path", { settings, date: dateInput.value.trim() });
  if (path !== sync.path) Object.assign(sync, { path, mtime: null, text: null, conflict: false });
  Object.assign(sync, { detached: path, dirty: false });
  saveDraft();
  if (sync.path) setSyncStatus("⏸ 已清空畫面，自動同步暫停（按「載入」恢復）");
}

let conflictFile = null;
function showConflict(f) {
  conflictFile = f;
  sync.conflict = true;
  cancelSyncWrite();
  $("syncConflictMessage").textContent =
    `共用資料夾的 ${sync.path.split(/[\\/]/).pop()} 和你畫面上的內容不一樣（有人改過）。` +
    "「載入對方的版本」會丟掉你這次的修改；「用我的蓋過去」會丟掉對方的修改。";
  $("syncConflict").classList.remove("hidden");
  setSyncStatus("⚠ 和共用資料夾的版本不一樣，尚未同步", "bad");
}

function closeConflict() {
  $("syncConflict").classList.add("hidden");
}

$("conflictTheirsBtn").addEventListener("click", async () => {
  closeConflict();
  await loadSynced(conflictFile);
  syncRunPendingEdits();
});
$("conflictMineBtn").addEventListener("click", async () => {
  closeConflict();
  sync.conflict = false;
  await syncPush({ force: true });
  syncRunPendingEdits();
});
$("conflictLaterBtn").addEventListener("click", () => {
  // 保持暫停寫入；按「載入」或「寫入」再處理
  closeConflict();
});

$("syncLoadBtn").addEventListener("click", async () => {
  if (!sync.path) return;
  if (sync.busy) return setSyncStatus("☁ 正在讀取共用資料夾，請稍候再按一次");
  sync.busy = true;
  setSyncStatus("☁ 讀取中…");
  try {
    const f = await invoke("sync_read", { path: sync.path });
    sync.folder = f.folder;
    if (!f.exists) return syncFailed({ kind: f.folder ? "nofile" : "nofolder" });
    if (hasContent() && f.text !== sync.text) {
      const ok = await window.__TAURI__.dialog.ask("用共用資料夾裡的 txt 取代畫面上的內容嗎？", {
        title: "載入",
        okLabel: "載入",
        cancelLabel: "取消",
      });
      if (!ok) return setSyncStatus(syncPaused() ? "⏸ 已清空畫面，自動同步暫停（按「載入」恢復）" : "已取消載入");
    }
    await loadSynced(f);
    setTimeout(syncRunPendingEdits, 0); // 等這裡的 busy 解開再補做
  } catch (e) {
    syncFailed(e, "read");
  } finally {
    sync.busy = false;
  }
});

$("syncWriteBtn").addEventListener("click", async () => {
  if (syncPaused() || !hasContent()) return;
  sync.conflict = false;
  if (await syncPush({ create: true })) syncRunPendingEdits();
});

// 看一次別人有沒有改過，自己沒在改就載入（避免之後衝突，也讓另一台改的馬上看得到）。
// 時機：點進任何一段、切回這個視窗、在工具裡任何地方按一下（一直停在工具上時視窗不會再收到 focus）、
// 視窗從最小化還原。最多每 5 秒看一次修改時間，只看時間不讀檔，網路磁碟也不卡
let lastRemoteCheck = 0;
async function syncCheckRemote() {
  if (!syncLoads() || !sync.path || sync.busy || sync.conflict || sync.dirty || syncPaused()) return;
  if (Date.now() - lastRemoteCheck < 5000) return;
  lastRemoteCheck = Date.now();
  try {
    const m = await invoke("sync_stat", { path: sync.path });
    if ((m ?? null) !== sync.mtime) await syncPull();
  } catch (e) {
    syncFailed(e, "read");
  }
}
segmentsEl.addEventListener("focusin", syncCheckRemote);
window.addEventListener("focus", syncCheckRemote);
document.addEventListener("pointerdown", syncCheckRemote, true);
document.addEventListener("visibilitychange", () => {
  if (document.visibilityState === "visible") syncCheckRemote();
});

/** 開啟時：開了自動載入就換成今天的檔案（前一天還沒寫回的先寫回）。 */
async function syncStartup() {
  if (!syncOn()) return;
  if (syncLoads() && dateInput.value.trim() !== today()) {
    if (sync.dirty && hasContent() && sync.text !== null && !syncPaused()) {
      sync.path = await invoke("sync_path", { settings, date: dateInput.value.trim() });
      if (!(await syncPush())) {
        // 寫不回去就保留前一天的內容，免得遺失
        return setSyncStatus(`⚠ ${dateInput.value} 的修改還沒寫回共用資料夾，先保留在這裡`, "bad");
      }
    }
    dateInput.value = today();
    applyDoc({ segments: [], full_link: "" });
    sync.dirty = false;
    saveDraft();
    refresh();
  }
  await syncOpen();
}

// 關視窗前把還沒寫回的修改寫完（Rust 端最多等 5 秒）
window.__TAURI__.event.listen("app-close-requested", async () => {
  try {
    if (sync.dirty && sync.writeTimer) {
      await Promise.race([syncPush(), new Promise((r) => setTimeout(r, 4000))]);
    }
  } finally {
    invoke("finish_close");
  }
});
