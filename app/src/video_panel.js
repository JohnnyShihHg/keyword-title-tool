// 影片頁共用的時間軸、預覽與輸出面板（單集、全集各建一個）。
// 依賴 app.js（invoke、$、mkEl、settings）與 video_shared.js（listen、dialog、convertFileSrc、store、thumbCache、fmtTime 等）。

const SLOT_CLASS = { main: "clip-main", yt: "clip-yt", promo: "clip-promo" };

/**
 * @param prefix HTML id 前綴（single / full）
 * @param buildSequence 回傳 [{ key, label, kind: main|yt|promo, join: flash|cut, gain_db?, segment? }]，
 *                      沒選檔案的項目會自動略過
 * @param defaultName 檔名欄空白時的預設檔名
 * @param hooks.setEnd(item, end) 切點微調器改了某段的結束點時呼叫（寫回該段的設定並重算）
 * @param hooks.resetEnd(item) 還原自動切點；hooks.isManual(item) 這段是不是手動切點
 */
function createPanel(prefix, buildSequence, defaultName, hooks = {}) {
  const el = (name) => $(`${prefix}${name}`);
  const panel = { sequence: () => buildSequence().filter((item) => store[item.key]) };
  let lastOutput = null;
  // 輸出當下的時間軸（不含檔名、編碼器），用來判斷成品是不是目前時間軸的樣子
  let lastOutputKey = null;
  let lastOutputStamp = 0;
  let overwriteArmed = null;
  let drawSeq = 0;

  function baseSpec(seq, extra = {}) {
    return {
      clips: seq.map((item) => {
        const c = store[item.key];
        return {
          path: c.path,
          duration: c.info.duration,
          has_audio: c.info.has_audio,
          start: c.start,
          end: c.end,
          join: item.join || "flash",
          signature: c.info.copy_signature,
          label: item.label,
          gain_db: item.gain_db || 0,
        };
      }),
      transition: settings?.transition_secs ?? 0.5,
      ...OUTPUT,
      encoder: "x264",
      output: "",
      ...extra,
    };
  }

  /** 每段在成品上的位置（由 Rust 端計算，和實際輸出一致）。 */
  panel.plan = async () => {
    const seq = panel.sequence();
    if (!seq.length) return { seq, placements: [], total: 0, fastBlockers: [] };
    const r = await invoke("plan_video", { spec: baseSpec(seq) });
    return { seq, placements: r.placements, total: r.total, fastBlockers: r.fast_blockers };
  };

  /** 時間軸的指紋：同樣的片段、裁切、接法、閃白秒數、音量就會一樣。 */
  const timelineKey = (seq) => JSON.stringify(baseSpec(seq));

  /** 時間軸改過之後，「觀看成品」要講清楚播的是上次輸出的檔案。 */
  function updatePreviewBtn() {
    const btn = el("PreviewBtn");
    const stale = lastOutput && timelineKey(panel.sequence()) !== lastOutputKey;
    btn.textContent = stale ? "觀看上次輸出的成品（時間軸已變更，需重新輸出）" : "觀看成品";
    btn.title = lastOutput || "";
  }

  panel.refresh = async () => {
    const mySeq = ++drawSeq;
    const plan = await panel.plan();
    if (mySeq !== drawSeq) return;
    draw(plan);
    updatePreviewBtn();
    loadThumbs(plan.seq);
  };

  const sumUsed = (seq) => seq.reduce((sum, item) => sum + usedDuration(store[item.key]), 0);
  const thumbCount = (used, total) => Math.max(3, Math.round((TIMELINE_THUMBS * used) / Math.max(total, 1)));
  const thumbKey = (clip, count) => `${clip.path}|${clip.start ?? 0}|${usedDuration(clip)}|${count}`;

  function draw({ seq, placements, total, fastBlockers }) {
    // 時間軸播放跟著最新的時間軸走；播放中改了時間軸，下一格就照新的播
    tl.seq = seq;
    tl.placements = placements;
    tl.total = total;
    tl.blocks = [];
    if (tl.idx >= seq.length) tlStop();
    const timeline = el("Timeline");
    const ruler = el("Ruler");
    const fastInfo = el("FastInfo");
    if (fastInfo) {
      if (!seq.length) fastInfo.replaceChildren();
      else if (fastBlockers.length) {
        fastInfo.replaceChildren(
          mkEl("span", { className: "fast-no", textContent: "素材格式不一致，需要重新編碼（較慢）：" }),
          fastBlockers.join("；"),
        );
      } else {
        fastInfo.replaceChildren(mkEl("span", { className: "fast-yes", textContent: "⚡ 快速模式：畫面直接複製，幾十秒內完成" }));
      }
    }
    timeline.replaceChildren();
    ruler.replaceChildren();
    drawCuts();
    if (!seq.length) {
      timeline.append(mkEl("div", { className: "timeline-empty muted", textContent: "選擇影片後會顯示在這裡" }));
      el("Total").textContent = "";
      return;
    }
    el("Total").textContent = `成品長度 ${fmtTime(total)}`;

    // 照實際比例的話 20 秒 promo 在 30 分鐘影片旁邊只剩一條線，所以每段至少佔一定寬度
    const usedTotal = sumUsed(seq);
    const minShare = seq.length > 4 ? 0.06 : 0.15;
    const widthOf = (used) => String(Math.max(used, usedTotal * minShare));

    seq.forEach((item, i) => {
      const clip = store[item.key];
      const used = usedDuration(clip);
      if (i > 0) {
        timeline.append(mkEl("div", {
          className: item.join === "cut" ? "cut" : "flash",
          title: `${item.join === "cut" ? "直接接" : `閃白 ${settings.transition_secs} 秒`}（點一下微調這個接點）`,
          on: { click: () => panel.openTrim(seq[i - 1].key) },
        }));
      }
      const cached = thumbCache.get(thumbKey(clip, thumbCount(used, usedTotal)));
      const thumbs = mkEl("div", { className: "thumbs" },
        ...(cached
          ? cached.map((src) => (src ? mkEl("img", { src }) : mkEl("div")))
          : [mkEl("span", { className: "muted", textContent: "縮圖讀取中…" })]),
      );
      const block = mkEl("div", {
        className: `clip ${SLOT_CLASS[item.kind]}`,
        style: { flexGrow: widthOf(used) },
        title: `${item.label}：${baseName(clip.path)}（${fmtTime(used)}）`,
        on: {
          click: (ev) => {
            const rect = block.getBoundingClientRect();
            const frac = Math.min(1, Math.max(0, (ev.clientX - rect.left) / rect.width));
            endCut();
            tlGoto(i, clipRange(item).start + frac * used, false);
          },
        },
      }, mkEl("div", { className: "clip-name", textContent: `${item.label} · ${fmtTime(used)}` }), thumbs, mkEl("div", { className: "playhead hidden" }));
      tl.blocks.push(block);
      timeline.append(block);
      ruler.append(mkEl("span", { style: { flexGrow: widthOf(used) }, textContent: fmtTime(placements[i].visible_at) }));
    });
    ruler.append(mkEl("span", { className: "ruler-end", textContent: fmtTime(total) }));
  }

  async function loadThumbs(seq) {
    const total = sumUsed(seq);
    for (const item of seq) {
      const clip = store[item.key];
      if (!clip) continue;
      const used = usedDuration(clip);
      const count = thumbCount(used, total);
      const key = thumbKey(clip, count);
      if (thumbCache.has(key)) continue;
      try {
        const thumbs = await invoke("video_thumbnails", { path: clip.path, start: clip.start ?? 0, duration: used, count });
        thumbCache.set(key, thumbs);
        draw(await panel.plan());
      } catch (e) {
        // 縮圖失敗不影響輸出
        console.debug("縮圖讀取失敗", e);
      }
    }
  }

  // --- 播放時間軸：照順序連播原始檔，不用先輸出 ---
  // 近似成品：閃白用白色遮罩模擬，不像 xfade 那樣兩段重疊，音量也沒有 +6dB。
  // cut：正在看第幾個切點；tour：切點巡一遍中；stopAt：播到成品這一秒就停（或接下一個切點）
  const tl = { idx: -1, seq: [], placements: [], total: 0, blocks: [], raf: 0, switching: false, cut: null, tour: false, stopAt: null };

  function clipRange(item) {
    const c = store[item.key];
    const start = Math.min(c.start ?? 0, c.info.duration);
    return { start, end: start + usedDuration(c) };
  }

  function loadInto(player, path) {
    if (player.dataset.path === path && player.readyState >= 1) return Promise.resolve();
    return new Promise((resolve) => {
      player.addEventListener("loadedmetadata", () => resolve(), { once: true });
      player.dataset.path = path;
      player.src = convertFileSrc(path);
    });
  }

  async function tlGoto(i, seconds, play) {
    const item = tl.seq[i];
    if (!item || !store[item.key]) return tlStop();
    tl.idx = i;
    tl.switching = true;
    const player = el("Player");
    player.classList.remove("hidden");
    await loadInto(player, store[item.key].path);
    player.currentTime = seconds;
    tl.switching = false;
    // 播放被下一次跳轉打斷（AbortError）是正常的，記在 console 就好
    if (play) await player.play().catch((e) => console.debug("play 被打斷", e));
    tlTick();
  }

  /** 這段原始畫面在成品上從第幾秒開始：閃白置中在切點上，所以是過場的正中間。 */
  function contentAt(p) {
    return p.transition_at != null ? p.transition_at + (settings?.transition_secs ?? 0.5) / 2 : p.visible_at;
  }

  /** 成品時間 → 第幾段、該段原始檔的第幾秒 */
  function locateOut(out) {
    let idx = 0;
    tl.placements.forEach((p, i) => {
      if (contentAt(p) <= out) idx = i;
    });
    const p = tl.placements[idx];
    const item = tl.seq[idx];
    if (!p || !item) return null;
    const { start, end } = clipRange(item);
    return { idx, seconds: Math.min(end - 0.04, start + Math.max(0, out - contentAt(p))) };
  }

  let outDragging = false;
  function showOutPos(out) {
    el("OutBar").classList.remove("hidden");
    const range = el("OutRange");
    range.max = String(Math.max(tl.total, 0.01));
    if (!outDragging) range.value = String(out);
    const which = tl.cut != null ? `切點 ${tl.cut + 1}/${cutList().length}　` : "";
    el("OutTime").textContent = `${which}${fmtPrecise(out)} / ${fmtPrecise(tl.total)}`;
  }

  {
    const range = el("OutRange");
    range.addEventListener("input", () => {
      outDragging = true;
      el("OutTime").textContent = `${fmtPrecise(+range.value)} / ${fmtPrecise(tl.total)}`;
    });
    range.addEventListener("change", () => {
      outDragging = false;
      endCut();
      const at = locateOut(+range.value);
      if (at) tlGoto(at.idx, at.seconds, !el("Player").paused);
    });
  }

  // --- 成品總覽：進度條一直顯示，每個切點一條刻度＋下面一排可以點的切點 ---
  // 以前要按播放才出現、而且沒刻度，看不出整個全集切在哪裡（12/11 使用者回報）。

  /** 每個切點（第 i 段開頭）在成品上的時間 */
  function cutList() {
    return tl.seq.slice(1).map((item, k) => ({
      at: contentAt(tl.placements[k + 1]),
      from: tl.seq[k].label,
      to: item.label,
      flash: item.join !== "cut",
    }));
  }

  function drawCuts() {
    const bar = el("OutBar");
    const ticks = el("OutTicks");
    const chips = el("Cuts");
    bar.classList.toggle("hidden", !tl.seq.length);
    ticks.replaceChildren();
    chips.replaceChildren();
    if (!tl.seq.length) return;
    if (tl.idx < 0) showOutPos(0);
    const cuts = cutList();
    el("TourBtn").classList.toggle("hidden", !cuts.length);
    cuts.forEach((c, k) => {
      const title = `${fmtPrecise(c.at)} ${c.from} → ${c.to}（${c.flash ? "閃白" : "直接接"}）：點一下播前後各 ${CUT_PREVIEW_SECS} 秒`;
      const onClick = () => playCut(k);
      ticks.append(mkEl("div", {
        className: `out-tick${c.flash ? "" : " cut"}`,
        style: { left: `${(c.at / Math.max(tl.total, 0.01)) * 100}%` },
        title,
        on: { click: onClick },
      }));
      chips.append(mkEl("button", {
        type: "button",
        className: "out-cut",
        textContent: `${c.flash ? "⚡" : "｜"} ${fmtTime(c.at)} ${c.to}`,
        title,
        on: { click: onClick },
      }));
    });
    markCut();
  }

  /** 正在看的切點（刻度、按鈕）標出來 */
  function markCut() {
    const k = tl.cut ?? -1;
    el("OutTicks").querySelectorAll(".out-tick").forEach((t, i) => t.classList.toggle("active", i === k));
    el("Cuts").querySelectorAll(".out-cut").forEach((c, i) => c.classList.toggle("active", i === k));
    el("TourBtn").textContent = tl.tour ? "■ 停止巡切點" : "▶ 切點巡一遍";
  }

  /** 播第 k 個切點前後各 CUT_PREVIEW_SECS 秒；巡切點時播完接下一個 */
  function playCut(k, tour = false) {
    const c = cutList()[k];
    if (!c) return endCut();
    const at = locateOut(Math.max(0, c.at - CUT_PREVIEW_SECS));
    if (!at) return endCut();
    tl.cut = k;
    tl.tour = tour;
    tl.stopAt = c.at + CUT_PREVIEW_SECS;
    markCut();
    tlGoto(at.idx, at.seconds, true);
  }

  function cutDone() {
    const next = (tl.cut ?? -1) + 1;
    if (tl.tour && next < cutList().length) return playCut(next, true);
    el("Player").pause();
    endCut();
  }

  function endCut() {
    tl.cut = null;
    tl.tour = false;
    tl.stopAt = null;
    markCut();
  }

  el("TourBtn").addEventListener("click", () => {
    if (tl.tour) {
      el("Player").pause();
      return endCut();
    }
    playCut(0, true);
  });

  function tlStop() {
    endCut();
    tl.idx = -1;
    if (tl.raf) cancelAnimationFrame(tl.raf);
    tl.raf = 0;
    el("Flash").style.opacity = "0";
    tl.blocks.forEach((b) => b.querySelector(".playhead")?.classList.add("hidden"));
  }

  function tlFrame() {
    tl.raf = 0;
    if (tl.idx < 0) return;
    tlTick();
    if (!el("Player").paused) tl.raf = requestAnimationFrame(tlFrame);
  }

  function tlTick() {
    const item = tl.seq[tl.idx];
    if (!item || tl.switching) return;
    const clip = store[item.key];
    if (!clip) return tlStop();
    const player = el("Player");
    const playing = !player.paused || player.ended;
    const { start, end } = clipRange(item);
    // 播放中把這格換了別的片，就重新載入
    if (player.dataset.path !== clip.path) return tlGoto(tl.idx, start, playing);
    const t = player.currentTime;
    if (t < start - 0.2) {
      player.currentTime = start;
      return;
    }

    // 預覽的閃白和輸出一樣置中在切點：前一段最後半個過場淡到白，下一段開頭半個過場從白淡出
    const half = (settings?.transition_secs ?? 0.5) / 2;
    const next = tl.seq[tl.idx + 1];
    let white = 0;
    if (next && next.join !== "cut" && half > 0 && t > end - half) white = (t - (end - half)) / half;
    if (tl.idx > 0 && item.join !== "cut" && half > 0 && t < start + half) white = Math.max(white, 1 - (t - start) / half);
    el("Flash").style.opacity = String(Math.min(1, Math.max(0, white)));

    const used = end - start;
    tl.blocks.forEach((b, i) => {
      const head = b.querySelector(".playhead");
      if (!head) return;
      head.classList.toggle("hidden", i !== tl.idx);
      if (i === tl.idx) head.style.left = `${Math.min(100, Math.max(0, ((t - start) / Math.max(used, 0.001)) * 100))}%`;
    });
    const place = tl.placements[tl.idx];
    const outAt = place ? contentAt(place) + Math.max(0, t - start) : 0;
    el("PlayerLabel").textContent =
      `播放時間軸（尚未輸出，閃白與音量為近似）：${item.label}。播放器自己的進度條是原始檔長度，請看上面的「成品」進度條`;
    showOutPos(outAt);
    if (tl.stopAt != null && outAt >= tl.stopAt && !player.paused) {
      tl.stopAt = null;
      return cutDone();
    }

    // 播放中提早一點換段（偵測有延遲）；暫停時停在切點前最後一格要能看，不換段
    if (t >= end - (player.paused ? 0 : 0.03) || player.ended) {
      if (next) tlGoto(tl.idx + 1, clipRange(next).start, playing);
      else {
        player.pause();
        el("Flash").style.opacity = "0";
      }
    }
  }

  {
    const player = el("Player");
    player.addEventListener("play", () => {
      if (tl.idx >= 0 && !tl.raf) tl.raf = requestAnimationFrame(tlFrame);
    });
    // rAF 在視窗不在前景時會停，timeupdate 補位
    player.addEventListener("timeupdate", () => tl.idx >= 0 && tlTick());
    player.addEventListener("seeked", () => tl.idx >= 0 && tlTick());
  }

  /** 讓播放器停在 key 那段原始檔的第幾秒（時間軸播放模式）。 */
  panel.seekTo = (key, seconds) => {
    const idx = tl.seq.findIndex((item) => item.key === key);
    if (idx >= 0) tlGoto(idx, seconds, false);
  };

  /** 播放器目前停在 key 那個檔案的第幾秒（原始檔時間）；播放器不在那個檔案就回傳 null。 */
  panel.playerTimeIn = (key) => {
    const player = el("Player");
    const clip = store[key];
    if (!clip || player.classList.contains("hidden") || player.dataset.path !== clip.path) return null;
    return player.currentTime;
  };

  // --- 逐格／逐秒：播放器的拖拉條一格跨好幾秒，抓不準切點 ---
  function currentFps() {
    const player = el("Player");
    const clip = Object.values(store).find((c) => c.path === player.dataset.path);
    return clip?.info.fps || 29.97;
  }

  const stepDelta = (kind, fps) => (kind.endsWith("s") ? 1 : 1 / fps) * (kind.startsWith("-") ? -1 : 1);
  const arrowStep = (e) => `${e.key === "ArrowLeft" ? "-" : "+"}1${e.shiftKey ? "s" : "f"}`;

  function step(kind) {
    const player = el("Player");
    if (player.classList.contains("hidden") || !(player.readyState >= 1)) return;
    player.pause();
    let t = player.currentTime + stepDelta(kind, currentFps());
    // 時間軸播放時往回不跨出這段的開頭（往後跨過結尾會自動接下一段）
    const item = tl.idx >= 0 ? tl.seq[tl.idx] : null;
    if (item && store[item.key]) t = Math.max(clipRange(item).start, t);
    player.currentTime = Math.min(Math.max(0, t), player.duration || t);
  }

  function showPrecise() {
    const player = el("Player");
    const fps = currentFps();
    el("Precise").textContent = `${fmtPrecise(player.currentTime)}（第 ${Math.round(player.currentTime * fps)} 格）`;
  }

  el("StepBar").querySelectorAll("[data-step]").forEach((b) =>
    b.addEventListener("click", () => step(b.dataset.step)),
  );
  {
    const player = el("Player");
    ["timeupdate", "seeked", "loadedmetadata"].forEach((ev) => player.addEventListener(ev, showPrecise));
    // 原生的 ← → 一次跳好幾秒，改成逐格；Shift 逐秒
    player.addEventListener("keydown", (e) => {
      if (e.key !== "ArrowLeft" && e.key !== "ArrowRight") return;
      e.preventDefault();
      step(arrowStep(e));
    }, true);
    new MutationObserver(() => el("StepBar").classList.toggle("hidden", player.classList.contains("hidden"))).observe(
      player,
      { attributes: true, attributeFilter: ["class"] },
    );
  }

  // --- 切點微調器：固定看「某段結尾 → 下一段開頭」，±1 格／秒直接移動切點 ---
  const trim = { key: null };

  function trimItem() {
    const idx = tl.seq.findIndex((it) => it.key === trim.key);
    return idx < 0 ? null : { idx, item: tl.seq[idx], next: tl.seq[idx + 1] || null };
  }

  function showFrame(video, path, t) {
    return new Promise((resolve) => {
      const go = () => {
        video.addEventListener("seeked", () => resolve(), { once: true });
        video.currentTime = Math.max(0, t);
      };
      if (video.dataset.path !== path) {
        video.dataset.path = path;
        video.src = convertFileSrc(path);
        video.addEventListener("loadedmetadata", go, { once: true });
      } else go();
    });
  }

  async function renderTrim() {
    const t = trimItem();
    if (!t || !store[t.item.key]) return panel.closeTrim();
    const clip = store[t.item.key];
    const fps = clip.info.fps || 29.97;
    const { end } = clipRange(t.item);
    el("TrimTitle").textContent = `${t.item.label} → ${t.next ? t.next.label : "（片尾）"}`;
    el("TrimAt").textContent = fmtPrecise(end);
    el("TrimNote").textContent = `（最後一格約 ${fmtPrecise(end - 1 / fps)}，${t.next?.join === "flash" ? "接閃白" : "直接接"}）`;
    el("TrimEditor").querySelector('[data-trim="reset"]').classList.toggle("hidden", !hooks.isManual?.(t.item));
    const jobs = [showFrame(el("TrimOut"), clip.path, end - 0.5 / fps)];
    const nextClip = t.next && store[t.next.key];
    el("TrimIn").classList.toggle("hidden", !nextClip);
    if (nextClip) jobs.push(showFrame(el("TrimIn"), nextClip.path, clipRange(t.next).start + 0.001));
    await Promise.all(jobs);
  }

  panel.openTrim = (key) => {
    const item = tl.seq.find((it) => it.key === key);
    if (!item || !hooks.setEnd || item.kind === "promo") return;
    trim.key = key;
    el("TrimEditor").classList.remove("hidden");
    el("TrimEditor").focus({ preventScroll: true });
    renderTrim();
  };

  panel.closeTrim = () => {
    trim.key = null;
    el("TrimEditor").classList.add("hidden");
  };

  async function moveTrim(kind) {
    const t = trimItem();
    if (!t) return;
    const clip = store[t.item.key];
    const fps = clip.info.fps || 29.97;
    const { start, end } = clipRange(t.item);
    const next = Math.min(clip.info.duration, Math.max(start + 1 / fps, end + stepDelta(kind, fps)));
    if (next === end) return;
    await hooks.setEnd(t.item, next);
    await renderTrim();
  }

  el("TrimEditor").addEventListener("click", async (ev) => {
    const act = ev.target.closest("[data-trim]")?.dataset.trim;
    if (!act) return;
    if (act === "close") return panel.closeTrim();
    if (act === "reset") {
      const t = trimItem();
      if (t) await hooks.resetEnd?.(t.item);
      return renderTrim();
    }
    if (act === "play") {
      const t = trimItem();
      if (!t) return;
      const { start, end } = clipRange(t.item);
      const playFrom = Math.max(start, end - 3);
      await tlGoto(t.idx, playFrom, true);
      // 播過接點 3 秒後自動停
      const stopAt = Date.now() + (end - playFrom + 3) * 1000;
      const timer = setInterval(() => {
        if (Date.now() >= stopAt || el("Player").paused) {
          el("Player").pause();
          clearInterval(timer);
        }
      }, 100);
      return;
    }
    moveTrim(act);
  });
  // 焦點在微調器上時 ← → 逐格、Shift 逐秒
  el("TrimEditor").addEventListener("keydown", (e) => {
    if (e.key !== "ArrowLeft" && e.key !== "ArrowRight") return;
    e.preventDefault();
    moveTrim(arrowStep(e));
  });

  el("PlayTimelineBtn").addEventListener("click", () => {
    if (!tl.seq.length) return;
    endCut();
    tlGoto(0, clipRange(tl.seq[0]).start, true);
  });

  /** 決定輸出路徑；有設定資料夾就直接組，沒有就跳另存新檔。 */
  async function resolveOutputPath(nameInput) {
    if (!nameInput.value.trim()) nameInput.value = defaultName();
    const name = nameInput.value.trim();
    if (!name) throw new Error("請先輸入檔名");
    if (settings.output_dir) return invoke("output_path", { dir: settings.output_dir, name });
    const picked = await dialog.save({
      defaultPath: `${name.replace(/[<>:"/\\|?*]/g, "_")}.mp4`,
      filters: [{ name: "MP4", extensions: ["mp4"] }],
    });
    return picked || null;
  }

  /** @param validate 回傳錯誤訊息字串，沒問題回傳 null */
  panel.render = async (nameInput, validate) => {
    const status = el("Status");
    const problem = await validate();
    if (problem) return (status.textContent = `⚠ ${problem}`);

    let output;
    try {
      output = await resolveOutputPath(nameInput);
    } catch (e) {
      return (status.textContent = `⚠ ${e.message || e}`);
    }
    if (!output) return;

    // 檔案已存在要按第二次才覆蓋（另存新檔對話框已經問過就不再問）
    if (settings.output_dir && (await invoke("path_exists", { path: output })) && overwriteArmed !== output) {
      overwriteArmed = output;
      status.textContent = "⚠ 檔案已存在，再按一次「開始輸出」會覆蓋";
      return;
    }
    overwriteArmed = null;

    let encoder = settings.encoder;
    if (encoder === "auto") {
      status.textContent = "偵測硬體編碼…";
      try {
        const report = await invoke("detect_encoder", { force: false });
        showEncoderReport(report);
        encoder = report.chosen;
      } catch (e) {
        return (status.textContent = `⚠ ${e}`);
      }
    }

    const renderSeq = panel.sequence();
    const renderKey = timelineKey(renderSeq);
    const spec = baseSpec(renderSeq, { encoder, output });
    const progress = el("Progress");
    document.querySelectorAll(".render-btn").forEach((b) => (b.disabled = true));
    el("CancelBtn").classList.remove("hidden");
    el("PreviewBtn").classList.add("hidden");
    progress.classList.remove("hidden");
    progress.value = 0;
    const encoderName = ENCODER_NAMES[encoder] || encoder;
    status.textContent = `輸出中（${encoderName}）…`;
    const startedAt = Date.now();
    // ffmpeg 只回報編碼到第幾秒；最後寫結尾和 faststart 沒有進度，編碼最多顯示到 99%，之後改為「收尾中」。
    const unlisten = await listen("render-progress", ({ payload: p }) => {
      const frac = p.total ? Math.min(1, p.seconds / p.total) : 0;
      if (frac >= 0.999) {
        progress.value = 0.99;
        status.textContent = "收尾中：正在整理檔案，請稍候（長片可能要幾十秒）…";
        return;
      }
      progress.value = Math.min(frac, 0.99);
      const elapsed = (Date.now() - startedAt) / 1000;
      const remain = frac > 0.02 ? (elapsed / frac) * (1 - frac) : null;
      status.textContent =
        `輸出中（${encoderName}）${Math.min(99, Math.floor(frac * 100))}%` +
        (remain != null ? ` · 編碼剩約 ${fmtTime(remain)}（之後還要收尾）` : "");
    });
    try {
      const result = await invoke("render_video", { spec });
      lastOutput = result.output;
      lastOutputKey = renderKey;
      lastOutputStamp = Date.now();
      progress.value = 1;
      const mode = result.fast ? "快速模式，畫面未重新編碼" : result.smart ? "聰明直拷（僅重編閃白與裁切處）" : encoderName;
      status.textContent = `✓ 完成（${mode}，花了 ${fmtTime((Date.now() - startedAt) / 1000)}）：${lastOutput}`;
      el("PreviewBtn").classList.remove("hidden");
      updatePreviewBtn();
      // 不等提示框關掉：按鈕要先在 finally 解鎖
      showNotice({
        title: "轉檔完成",
        message: `${prefix === "full" ? "全集" : "單集"} ${baseName(lastOutput)} 轉檔完成`,
        okText: "觀看成品",
        cancelText: "關閉",
      }).then((watch) => watch && el("PreviewBtn").click());
    } catch (e) {
      status.textContent = `⚠ ${e}`;
    } finally {
      unlisten();
      document.querySelectorAll(".render-btn").forEach((b) => (b.disabled = false));
      el("CancelBtn").classList.add("hidden");
      if (progress.value < 1) progress.classList.add("hidden");
    }
  };

  el("CancelBtn").addEventListener("click", () => invoke("cancel_render"));
  el("PreviewBtn").addEventListener("click", () => {
    if (!lastOutput) return;
    tlStop();
    const player = el("Player");
    player.classList.remove("hidden");
    // 覆蓋同一個檔名時網址不變，播放器會沿用舊檔的快取；加上輸出時間讓它重新讀檔
    player.src = `${convertFileSrc(lastOutput)}?v=${lastOutputStamp}`;
    player.dataset.path = lastOutput;
    player.load();
    player.play();
    el("PlayerLabel").textContent = `觀看成品：${baseName(lastOutput)}`;
  });

  return panel;
}
