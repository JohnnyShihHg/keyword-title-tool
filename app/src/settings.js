// --- 設定後台、畫面配色、版本與自動更新、啟動流程 ---
// 依賴 app.js（invoke、$、mkEl、dateInput、today、settings、loadDraft、changed、refresh）與 sync.js（syncOpenSoon、syncStartup）。

const settingsForm = $("settingsForm");

// 配色主題：id 對應 styles.css 的 [data-theme]
const THEMES = [
  { id: "light", name: "淺色（預設）" },
  { id: "dark", name: "深色剪輯風" },
  { id: "paper", name: "護眼米色" },
  { id: "green", name: "豆沙綠" },
  { id: "slate", name: "深藍灰" },
  { id: "contrast", name: "高對比" },
];

function applyTheme(id) {
  document.documentElement.dataset.theme = THEMES.some((t) => t.id === id) ? id : "light";
}

// 每個選項自己套上該主題的 data-theme，色塊直接用主題的色票畫出來
$("themeList").replaceChildren(
  ...THEMES.map((t) =>
    mkEl(
      "label",
      { className: "theme-option" },
      mkEl("input", { type: "radio", name: "theme", value: t.id }),
      mkEl("span", {
        className: "theme-swatch",
        dataset: { theme: t.id },
        style: { background: "var(--panel)", color: "var(--text)" },
        textContent: "關鍵 Aa",
      }),
      mkEl("span", { textContent: t.name }),
    ),
  ),
);

function fillSettingsForm() {
  for (const [key, value] of Object.entries(settings)) {
    const input = settingsForm.elements[key];
    if (!input) continue;
    if (input.type === "checkbox") input.checked = value;
    else input.value = value;
  }
  applyTheme(settings.theme);
  showSettingsExample();
}

function syncSettingsKey(s) {
  return JSON.stringify([s.sync_enabled, s.sync_root, s.sync_folder_format, s.sync_auto_load, s.sync_auto_write]);
}

function clampNum(raw, min, max, fallback) {
  const n = parseFloat(raw);
  return Number.isFinite(n) ? Math.min(max, Math.max(min, n)) : fallback;
}

function readSettingsForm() {
  const f = settingsForm.elements;
  const max = parseInt(f.max_speaker_chars.value, 10);
  return {
    host: f.host.value.trim() || settings.host,
    program_tag: f.program_tag.value.trim() || settings.program_tag,
    label_segments: f.label_segments.checked,
    number_line: f.number_line.checked,
    show_header: f.show_header.checked,
    halfwidth_timestamps: f.halfwidth_timestamps.checked,
    max_speaker_chars: Number.isFinite(max) && max > 0 ? max : settings.max_speaker_chars,
    theme: f.theme.value || settings.theme,
    promo_20_path: f.promo_20_path.value,
    promo_45_path: f.promo_45_path.value,
    audio_gain_db: clampNum(f.audio_gain_db.value, -20, 20, settings.audio_gain_db),
    transition_secs: Math.min(3, Math.max(0.1, parseFloat(f.transition_secs.value) || settings.transition_secs)),
    promo_tail_adjust_secs: clampNum(f.promo_tail_adjust_secs.value, -10, 10, settings.promo_tail_adjust_secs),
    notify_popup: f.notify_popup.checked,
    notify_sound: f.notify_sound.checked,
    notify_sound_id: f.notify_sound_id.value || settings.notify_sound_id,
    notify_volume: clampNum(f.notify_volume.value, 0, 100, 0),
    output_dir: f.output_dir.value,
    encoder: f.encoder.value || settings.encoder,
    sync_enabled: f.sync_enabled.checked,
    sync_root: f.sync_root.value.trim(),
    sync_folder_format: f.sync_folder_format.value.trim() || settings.sync_folder_format,
    sync_auto_load: f.sync_auto_load.checked,
    sync_auto_write: f.sync_auto_write.checked,
    // 自動切段的欄位在自動切段頁（autocut.js）改，這裡原樣保留
    autocut_watch_dir: settings.autocut_watch_dir,
    autocut_stills_dir: settings.autocut_stills_dir,
    autocut_output_dir: settings.autocut_output_dir,
    autocut_auto_render: settings.autocut_auto_render,
    autocut_since: settings.autocut_since,
    autocut_end_cutoff: settings.autocut_end_cutoff,
    autocut_rotate_secs: settings.autocut_rotate_secs,
    autocut_ai_key: f.autocut_ai_key.value.trim(),
    autocut_ai_model: f.autocut_ai_model.value.trim() || settings.autocut_ai_model,
    autocut_watermark: f.autocut_watermark.value,
    autocut_watermark_month: f.autocut_watermark_month.value,
    autocut_copy_to_share: settings.autocut_copy_to_share,
    yt_client_id: f.yt_client_id.value.trim(),
    yt_client_secret: f.yt_client_secret.value.trim(),
    yt_default_tags: f.yt_default_tags.value,
    yt_description_footer: f.yt_description_footer.value,
    yt_auto_upload: f.yt_auto_upload.checked,
    yt_require_thumbnail: f.yt_require_thumbnail.checked,
    yt_require_keywords: f.yt_require_keywords.checked,
    yt_require_playlist: f.yt_require_playlist.checked,
    yt_required_playlists: f.yt_required_playlists.value,
    // 播放清單在自動切段頁選（youtube.js），這裡原樣保留
    yt_playlist_id: settings.yt_playlist_id,
  };
}

async function showSettingsExample() {
  const date = dateInput.value.trim() || today();
  $("settingsExample").textContent = `範例：段標題${settings.program_tag}${date}-1${settings.host}`;
  // 關閉同步時下面的選項變灰、不能改
  $("syncOpts").disabled = !settings.sync_enabled;
  const path = await invoke("sync_path", { settings, date });
  $("syncExample").textContent = path ? `今天的檔案：${path}` : "⚠ 根目錄或資料夾格式不完整";
}

let settingsTimer = null;
settingsForm.addEventListener("input", () => {
  const before = syncSettingsKey(settings);
  settings = readSettingsForm();
  if (syncSettingsKey(settings) !== before) syncOpenSoon();
  applyTheme(settings.theme);
  showSettingsExample();
  window.onSettingsChanged?.();
  changed();
  clearTimeout(settingsTimer);
  settingsTimer = setTimeout(persistSettings, 300);
});

/** 檔案選擇器改了唯讀欄位後呼叫：input 事件不會自己觸發。 */
function settingsFieldChanged() {
  settingsForm.dispatchEvent(new Event("input"));
}

async function persistSettings() {
  try {
    await invoke("save_settings", { settings });
    $("settingsStatus").textContent = "已儲存";
  } catch (e) {
    $("settingsStatus").textContent = `儲存失敗：${e}`;
  }
}

$("resetSettingsBtn").addEventListener("click", async () => {
  settings = await invoke("default_settings");
  fillSettingsForm();
  changed();
  syncOpenSoon();
  await persistSettings();
  $("settingsStatus").textContent = "已還原預設";
});

// --- 版本與自動更新 ---

const tauriUpdater = window.__TAURI__.updater;
let pendingUpdate = null;

function setUpdateStatus(text) {
  $("updateStatus").textContent = text;
}

async function showCurrentVersion() {
  try {
    $("versionLabel").textContent = `目前版本 v${await window.__TAURI__.app.getVersion()}`;
  } catch (e) {
    console.warn("讀取目前版本失敗", e);
    $("versionLabel").textContent = "";
  }
}

/** silent：開啟時的自動檢查，沒新版或沒網路都不出聲。 */
async function checkForUpdate({ silent }) {
  if (!silent) setUpdateStatus("檢查中…");
  let update;
  try {
    update = await tauriUpdater.check();
  } catch (e) {
    if (!silent) setUpdateStatus(`⚠ 檢查更新失敗：${e}`);
    return;
  }
  pendingUpdate = update;
  const badge = $("updateBadge");
  if (!update) {
    badge.classList.add("hidden");
    $("installUpdateBtn").classList.add("hidden");
    if (!silent) setUpdateStatus("已經是最新版本。");
    return;
  }
  badge.textContent = `有新版本 v${update.version}`;
  badge.classList.remove("hidden");
  $("installUpdateBtn").classList.remove("hidden");
  setUpdateStatus(`有新版本 v${update.version}` + (releaseSummary(update.body) ? `：${releaseSummary(update.body)}` : ""));
}

/** 更新說明的第一行實際內容（跳過「## 更新內容」標題、HTML 註解、分隔線）。 */
function releaseSummary(body) {
  return (body || "")
    .replace(/<!--[\s\S]*?-->/g, "")
    .split("\n")
    .map((l) => l.trim())
    .find((l) => l && !l.startsWith("#") && !/^-{3,}$/.test(l)) || "";
}

async function installUpdate() {
  if (!pendingUpdate) return;
  const progress = $("updateProgress");
  const btn = $("installUpdateBtn");
  btn.disabled = true;
  progress.classList.remove("hidden");
  let downloaded = 0;
  let total = 0;
  try {
    await pendingUpdate.downloadAndInstall((event) => {
      if (event.event === "Started") {
        total = event.data.contentLength ?? 0;
        setUpdateStatus("下載更新中…");
      } else if (event.event === "Progress") {
        downloaded += event.data.chunkLength ?? 0;
        if (total) {
          progress.value = downloaded / total;
          setUpdateStatus(`下載更新 ${Math.round((downloaded / total) * 100)}%`);
        }
      } else if (event.event === "Finished") {
        progress.value = 1;
        setUpdateStatus("安裝中…");
      }
    });
    setUpdateStatus("更新完成，即將重新啟動…");
    await window.__TAURI__.process.relaunch();
  } catch (e) {
    setUpdateStatus(`⚠ 更新失敗：${e}`);
    btn.disabled = false;
    progress.classList.add("hidden");
  }
}

$("checkUpdateBtn").addEventListener("click", () => checkForUpdate({ silent: false }));
$("installUpdateBtn").addEventListener("click", installUpdate);
$("updateBadge").addEventListener("click", () => {
  document.querySelector('.tab[data-page="settings"]').click();
});

(async () => {
  showCurrentVersion();
  checkForUpdate({ silent: true });
  settings = await invoke("get_settings");
  fillSettingsForm();
  loadDraft();
  refresh();
  window.onSettingsChanged?.();
  syncStartup();
})();
