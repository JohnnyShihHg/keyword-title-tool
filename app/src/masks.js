// 自動切段頁「手動遮罩」：自動判斷漏掉的地方，指定時段一定遮（蓋過自動判斷的）。
// 時段是成品的段內時間，可以直接貼同事回報的剪輯時間碼「00;16;01;20-00;16;10;25」（;＝29.97 掉格、:＝不掉格，最後一節是格數）
// 或一般的「16:01.6-16:10.8」。靜圖可以選好幾張：Rust 端照版型切開，每截用同版型最像的；不選就從這段能用的挑（plan::manual_plan）。
// 設定依日期存在 localStorage＋成品資料夾的備份（autocut.js 的 acDayLoad／acDaySave），改了就送給監看中的 Rust（autocut_set_manual_masks）。
// 和 video_shared.js／autocut.js 共用全域的 invoke、$、mkEl、dialog、dateInput、convertFileSrc、acFmtTime、acParseRanges、acStatus、acMessage。

let acMasks = {}; // 段號 → [{ ranges: "16:01.6-16:10.8", stills: [路徑…] }]（舊設定是單張的 still）
let acMasksDate = null;
let acMaskEls = {}; // 段號 → { details, count, list, items: [{ spec, chips }] }

async function acLoadMasks() {
  const date = (acMasksDate = dateInput.value.trim());
  const saved = await acDayLoad("acMasks", {});
  if (date !== acMasksDate) return; // 讀檔途中又換了日期
  acMasks = saved;
  acSyncSegCount();
  acBuildMasks();
}

function acSaveMasks() {
  acDaySave("acMasks", acMasks);
}

const acParseMaskRanges = acParseRanges;

function acMaskComplete(m) {
  return !!(acParseMaskRanges(m.ranges || "") || []).length;
}

/** 選的靜圖（舊設定只有一張 still，讀進來時併進 stills） */
function acMaskStills(m) {
  if (m.still) {
    m.stills = [...new Set([...(m.stills || []), m.still])];
    delete m.still;
  }
  return (m.stills ||= []);
}

function acMaskPayload(n) {
  return (acMasks[n] || []).filter(acMaskComplete).map((m) => ({ ranges: acParseMaskRanges(m.ranges), stills: acMaskStills(m), skip_studio: !!m.skip_studio }));
}

function acPushMasks(n) {
  acSaveMasks();
  invoke("autocut_set_manual_masks", { n, masks: acMaskPayload(n) }).catch((e) => acMessage(String(e)));
  acUpdateMaskChips();
}

/** 開始監看時一起送的設定 */
function acMasksConfig() {
  return Object.fromEntries(acSegNums().map((n) => [n, acMaskPayload(n)]).filter(([, m]) => m.length));
}

function acBuildMasks() {
  const root = $("acMasks");
  if (!root) return;
  const open = new Set(Object.entries(acMaskEls).filter(([, el]) => el.details.open).map(([n]) => Number(n)));
  acMaskEls = {};
  root.replaceChildren(
    ...acSegNums().map((n) => {
      const details = document.createElement("details");
      details.className = "ac-bar-seg";
      details.open = open.has(n); // 預設收起來（東西多時整頁太長）；有幾個遮罩看標題旁的數字
      details.innerHTML = `<summary><span class="ac-bar-name">第 ${n} 段</span><span class="ac-bar-count"></span><span class="spacer"></span>
        <button type="button" class="ghost small ac-bar-add">＋ 新增遮罩</button></summary><div class="ac-bar-list"></div>`;
      const el = { details, count: details.querySelector(".ac-bar-count"), list: details.querySelector(".ac-bar-list"), items: [] };
      details.querySelector(".ac-bar-add").addEventListener("click", (e) => {
        e.preventDefault(); // 不要觸發收合
        (acMasks[n] ||= []).push({ ranges: "", stills: [] });
        acSaveMasks();
        details.open = true;
        acBuildMaskItems(n);
        el.list.lastElementChild?.querySelector(".ac-mask-ranges")?.focus();
      });
      acMaskEls[n] = el;
      acBuildMaskItems(n);
      return details;
    }),
  );
}

function acBuildMaskItems(n) {
  const el = acMaskEls[n];
  const specs = acMasks[n] || [];
  el.count.textContent = specs.length ? `${specs.length} 個` : "";
  el.items = [];
  el.list.replaceChildren(
    ...specs.map((m, i) => {
      const item = document.createElement("div");
      item.className = "ac-bar-item";
      item.innerHTML = `<div class="ac-bar-fields">
          <label>時段（成品段內時間）<input class="ac-mask-ranges" spellcheck="false" placeholder="例如 00;16;01;20-00;16;10;25 或 16:01.6-16:10.8" /></label>
          <label class="ac-mask-skip"><input type="checkbox" class="ac-mask-skip-box" /> 跳過棚內、自己的圖卡（問 AI；不確定的不遮）</label>
          <div class="ac-mask-label">要蓋的圖（可多選：同版型多張會輪播，也可滿版、雙框各選）</div>
          <div class="ac-mask-stills"></div>
          <div class="ac-bar-chips muted"></div>
        </div>
        <button type="button" class="ghost small danger ac-bar-del">刪除</button>`;
      const q = (s) => item.querySelector(s);
      const list = acMaskStills(m);
      const box = q(".ac-mask-stills");
      const drawStills = () => {
        box.replaceChildren(
          ...list.map((path, j) => {
            const t = mkEl("button", {
              type: "button",
              className: "ac-bar-thumb ac-mask-thumb",
              title: `${path}\n點一下移除這張`,
              on: {
                click: () => {
                  list.splice(j, 1);
                  drawStills();
                  acPushMasks(n);
                },
              },
            });
            const img = mkEl("img", { src: convertFileSrc(path), alt: path.split(/[\\/]/).pop() });
            img.addEventListener("error", () => t.replaceChildren(img.alt));
            t.append(img);
            return t;
          }),
        );
        const add = mkEl(
          "button",
          {
            type: "button",
            className: "ac-bar-thumb ac-mask-thumb",
            title: "選靜圖（可選任何資料夾的圖片，也可以一次選好幾張）",
            on: {
              click: async () => {
                const dir = list.length ? list[list.length - 1].replace(/[\\/][^\\/]*$/, "") : $("acStillsDir")?.value?.trim() || undefined;
                const picked = await dialog.open({ multiple: true, defaultPath: dir, filters: [{ name: "圖片", extensions: ["jpg", "jpeg", "png"] }] });
                const paths = (Array.isArray(picked) ? picked : picked ? [picked] : []).filter((p) => !list.includes(p));
                if (!paths.length) return;
                list.push(...paths);
                drawStills();
                acPushMasks(n);
              },
            },
          },
          mkEl("span", { textContent: list.length ? "＋ 再加" : "＋ 選靜圖（不選＝自動挑）" }),
        );
        box.append(add);
      };
      drawStills();
      const skip = q(".ac-mask-skip-box");
      skip.checked = !!m.skip_studio;
      skip.addEventListener("change", () => {
        m.skip_studio = skip.checked;
        acPushMasks(n);
      });
      const ranges = q(".ac-mask-ranges");
      ranges.value = m.ranges || "";
      const commit = () => {
        ranges.value = acDigitsRanges(ranges.value, "tc");
        const ok = acParseMaskRanges(ranges.value) != null;
        ranges.classList.toggle("bad", !ok);
        ranges.title = ok ? "" : "看不懂：每段寫「開始-結束」，例如 00;16;01;20-00;16;10;25 或 16:01.6-16:10.8，好幾段用逗號分開";
        if (!ok) return;
        m.ranges = ranges.value;
        acPushMasks(n);
      };
      ranges.addEventListener("change", commit);
      // 貼上後馬上套用（不用再點別的地方）
      ranges.addEventListener("paste", () => setTimeout(commit, 0));
      q(".ac-bar-del").addEventListener("click", () => {
        specs.splice(i, 1);
        if (!specs.length) delete acMasks[n];
        acBuildMaskItems(n);
        acPushMasks(n);
      });
      el.items.push({ spec: m, chips: q(".ac-bar-chips") });
      return item;
    }),
  );
  if (!specs.length) el.list.append(mkEl("div", { className: "muted ac-bar-empty", textContent: "沒有手動遮罩。同事回報哪裡沒遮到，按「＋ 新增遮罩」把時間貼進來。" }));
  acUpdateMaskChips();
}

/** 每個手動遮罩實際要遮的時段（監看狀態送來的；填好的依序對到 manual[j]） */
function acUpdateMaskChips() {
  for (const [n, el] of Object.entries(acMaskEls)) {
    const seg = acStatus?.segments?.find((s) => s.n === Number(n));
    const found = seg?.manual || [];
    // 段落已經完整（出過片也算）：剛填的時段還沒輪到規劃，不是「還沒錄完」（12/11 第 2 段出好後加遮罩，被這句嚇到刪掉）
    const complete = ["complete", "queued", "rendering", "done", "failed"].includes(seg?.state);
    let j = 0;
    for (const it of el.items) {
      const m = it.spec;
      let text;
      const parsed = acParseMaskRanges(m.ranges || "");
      if (!parsed || !parsed.length) text = "填要遮的時段";
      else {
        const got = found[j++];
        const want = parsed.map(([a, z]) => `${acFmtTime(a)}–${acFmtTime(z)}`).join("、");
        if (!acStatus?.running) text = `會遮 ${want}（開始監看後套用）`;
        else if (!got && complete) text = `會遮 ${want}（套用中，工具忙完手上的事就重新出片）`;
        else if (!got) text = `會遮 ${want}（這段還沒錄完，完整後套用）`;
        else if (!got.length) text = "時段不在這段裡（超過這段長度？）";
        else {
          const span = ([a, z]) => `${acFmtTime(a)}–${acFmtTime(z)}`;
          // "#棚內"＝勾了跳過棚內、AI 看是棚內或不確定（Rust 的 MANUAL_SKIPPED_STUDIO）
          const studio = got.filter(([, , name]) => name === "#棚內");
          const done = got.filter(([, , name]) => name && name !== "#棚內");
          const miss = got.filter(([, , name]) => !name);
          text = [
            done.length ? `遮 ${done.map((g) => `${span(g)}（${g[2].split(/[\\/]/).pop()}）`).join("、")}` : "",
            miss.length ? `⚠ ${miss.map(span).join("、")} 沒遮：找不到合適的圖，請選圖` : "",
            studio.length ? `⚠ ${studio.map(span).join("、")} 沒遮：AI 看是棚內或不確定（要遮就取消勾「跳過棚內」）` : "",
          ]
            .filter(Boolean)
            .join("；");
        }
      }
      it.chips.textContent = text;
    }
  }
}

window.acMaskCount = (n) => (acMasks[n] || []).filter(acMaskComplete).length;
window.acSyncMaskSegs = () => {
  const nums = acSegNums();
  const shown = Object.keys(acMaskEls).map(Number);
  if (shown.length !== nums.length || nums.some((n, i) => shown[i] !== n)) {
    acBuildMasks();
  }
};

listen("autocut-status", () => acUpdateMaskChips());

// 換日期＝換一組手動遮罩
const acMasksPrevDocRefreshed = window.onDocRefreshed;
window.onDocRefreshed = () => {
  acMasksPrevDocRefreshed?.();
  if (dateInput.value.trim() !== acMasksDate) acLoadMasks();
};

(async function acMasksInit() {
  while (!settings) await new Promise((r) => setTimeout(r, 100));
  acLoadMasks();
})();
