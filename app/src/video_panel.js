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
 * @param hooks.isReady(item) 這段切點是否已就緒（偵測中回傳 false，避免預抽到還沒算好的位置）
 * @param hooks.autoOpenTrim 放好素材後自動展開第一個切點的秒拉檢視器（全集啟用）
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
  let prefetchSeq = 0;
  let stripSeq = 0;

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
    prefetchCutStrips();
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
      const handle =
        hooks.setEnd && item.kind !== "promo"
          ? mkEl("div", {
              className: "clip-handle",
              title: "按住左右拖拉調整切點；點一下開啟秒拉檢視",
            })
          : null;
      const block = mkEl(
        "div",
        {
          className: `clip ${SLOT_CLASS[item.kind]}`,
          style: { flexGrow: widthOf(used) },
          title: `${item.label}：${baseName(clip.path)}（${fmtTime(used)}）`,
          on: {
            click: (ev) => {
              if (ev.target.closest(".clip-handle")) return;
              const rect = block.getBoundingClientRect();
              const frac = Math.min(1, Math.max(0, (ev.clientX - rect.left) / rect.width));
              endCut();
              tlGoto(i, clipRange(item).start + frac * used, false);
            },
          },
        },
        mkEl("div", { className: "clip-name", textContent: `${item.label} · ${fmtTime(used)}` }),
        thumbs,
        mkEl("div", { className: "playhead hidden" }),
        handle,
      );
      if (handle) attachHandleDrag(handle, block, item);
      tl.blocks.push(block);
      timeline.append(block);
      ruler.append(mkEl("span", { style: { flexGrow: widthOf(used) }, textContent: fmtTime(placements[i].visible_at) }));
    });
    ruler.append(mkEl("span", { className: "ruler-end", textContent: fmtTime(total) }));
    syncTrimAfterDraw();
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

  function preloadNext(i) {
    const pre = el("PlayerPreload");
    const next = tl.seq[i + 1];
    const nextClip = next && store[next.key];
    if (!pre || !nextClip) return;
    const { start } = clipRange(next);
    if (pre.dataset.path !== nextClip.path) {
      pre.dataset.path = nextClip.path;
      pre.src = convertFileSrc(nextClip.path);
      pre.addEventListener(
        "loadedmetadata",
        () => {
          if (pre.dataset.path === nextClip.path) pre.currentTime = start;
        },
        { once: true },
      );
    } else if (pre.readyState >= 1 && Math.abs(pre.currentTime - start) > 0.2) {
      pre.currentTime = start;
    }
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
    preloadNext(i);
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
      fromKey: tl.seq[k].key,
      canTrim: !!hooks.setEnd && tl.seq[k].kind !== "promo",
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
      const title = c.canTrim
        ? `${fmtPrecise(c.at)} ${c.from} → ${c.to}（${c.flash ? "閃白" : "直接接"}）：點一下立刻檢視並拖拉切點`
        : `${fmtPrecise(c.at)} ${c.from} → ${c.to}（${c.flash ? "閃白" : "直接接"}）：點一下播前後各 ${CUT_PREVIEW_SECS} 秒`;
      const onClick = () => {
        if (c.canTrim) {
          endCut();
          panel.openTrim(c.fromKey);
        } else {
          playCut(k);
        }
      };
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

  /** 正在看的切點（播放巡切點或秒拉微調器開著的切點）標出來 */
  function markCut() {
    const cuts = cutList();
    const k = tl.cut != null ? tl.cut : trim.key ? cuts.findIndex((c) => c.fromKey === trim.key) : -1;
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

  // --- 切點微調器（秒拉膠捲條＋音訊波形）：預抽切點前後 ±2.5 秒影格放記憶體，拖拉與 ±1 格 0ms 即時換圖 ---
  const trim = { key: null, strip: null, reqSeq: 0, fetchingKey: null, dragging: false, userClosed: false, playTimer: 0 };

  function trimmableItems() {
    return tl.seq.filter((it) => hooks.setEnd && it.kind !== "promo" && store[it.key]);
  }

  function trimItem() {
    const idx = tl.seq.findIndex((it) => it.key === trim.key);
    return idx < 0 ? null : { idx, item: tl.seq[idx], next: tl.seq[idx + 1] || null };
  }

  function stripCacheKey(clip, nextClip, nextStart) {
    return `${clip.path}|${nextClip?.path || ""}|${nextClip ? nextStart.toFixed(2) : ""}`;
  }

  function stripCovers(strip, target, duration) {
    if (!strip || !strip.frames?.length) return false;
    const hi = strip.start + strip.duration;
    const atStart = strip.start <= 0.01 && target <= hi;
    const atEnd = hi >= duration - 0.05 && target >= strip.start;
    return atStart || atEnd || (target >= strip.start + 0.02 && target <= hi - 0.02);
  }

  function putCutStrip(key, strip) {
    cutStripCache.delete(key);
    cutStripCache.set(key, strip);
    if (cutStripCache.size > CUT_STRIP_CACHE_LIMIT) {
      cutStripCache.delete(cutStripCache.keys().next().value);
    }
  }

  function getCutStrip(clip, nextClip, nextStart, center, { force = false } = {}) {
    const key = stripCacheKey(clip, nextClip, nextStart);
    const cached = cutStripCache.get(key);
    if (!force && stripCovers(cached, center, clip.info.duration)) {
      return Promise.resolve(cached);
    }
    const pendingKey = `${key}|${Math.round(center * 10)}`;
    if (cutStripPending.has(pendingKey)) return cutStripPending.get(pendingKey);
    const job = invoke("video_cut_strip", {
      path: clip.path,
      center,
      radius: CUT_STRIP_RADIUS_SECS,
      duration: clip.info.duration,
      fps: clip.info.fps || 29.97,
      hasAudio: !!clip.info.has_audio,
      nextPath: nextClip?.path ?? null,
      nextAt: nextClip ? nextStart + 0.001 : null,
    })
      .then((strip) => {
        strip._id = ++stripSeq;
        if (strip.frames?.length) putCutStrip(key, strip);
        return strip;
      })
      .finally(() => {
        cutStripPending.delete(pendingKey);
      });
    cutStripPending.set(pendingKey, job);
    return job;
  }

  async function prefetchCutStrips() {
    if (!hooks.setEnd) return;
    const mySeq = ++prefetchSeq;
    const items = trimmableItems();
    for (const item of items) {
      if (mySeq !== prefetchSeq) return;
      if (hooks.isReady && !hooks.isReady(item)) continue;
      const idx = tl.seq.findIndex((it) => it.key === item.key);
      if (idx < 0) continue;
      const clip = store[item.key];
      const next = tl.seq[idx + 1] || null;
      const nextClip = next && store[next.key];
      const nextStart = nextClip ? clipRange(next).start : 0;
      const { end } = clipRange(item);
      const cached = cutStripCache.get(stripCacheKey(clip, nextClip, nextStart));
      if (stripCovers(cached, end, clip.info.duration)) continue;
      try {
        await getCutStrip(clip, nextClip, nextStart, end);
      } catch (e) {
        console.debug("背景預抽切點膠捲條失敗", item.key, e);
      }
    }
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

  function drawWaveform(canvas, peaks) {
    const dpr = window.devicePixelRatio || 1;
    const cssW = Math.max(200, Math.round(canvas.clientWidth || 360));
    const cssH = 42;
    if (canvas.width !== Math.round(cssW * dpr) || canvas.height !== Math.round(cssH * dpr)) {
      canvas.width = Math.round(cssW * dpr);
      canvas.height = Math.round(cssH * dpr);
    }
    const ctx = canvas.getContext("2d");
    if (!ctx) return;
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    ctx.clearRect(0, 0, cssW, cssH);
    const mid = cssH / 2;
    ctx.strokeStyle = "rgba(128, 128, 128, 0.35)";
    ctx.lineWidth = 1;
    ctx.beginPath();
    ctx.moveTo(0, mid);
    ctx.lineTo(cssW, mid);
    ctx.stroke();
    if (!peaks?.length) return;
    const accent = getComputedStyle(document.documentElement).getPropertyValue("--accent").trim() || "#3d7cff";
    ctx.fillStyle = accent;
    const barW = cssW / peaks.length;
    const drawW = Math.max(1, barW - 0.5);
    peaks.forEach((p, i) => {
      // 平方根壓縮讓低音量的尾音細節也看得見
      const h = Math.max(1, Math.sqrt(Math.max(0, Math.min(1, p))) * (cssH - 4));
      ctx.fillRect(i * barW, mid - h / 2, drawW, h);
    });
  }

  function renderStripTrack(strip) {
    const stripEl = el("TrimStrip");
    const filmEl = el("TrimFilm");
    const waveEl = el("TrimWave");
    el("TrimRangeLabel").textContent = `${fmtPrecise(strip.start)} ～ ${fmtPrecise(strip.start + strip.duration)}（拖拉紅線秒調）`;
    if (stripEl.dataset.stripId === String(strip._id)) return;
    stripEl.dataset.stripId = String(strip._id);
    const n = strip.frames.length;
    const slots = Math.min(CUT_STRIP_FILM_SLOTS, n);
    const imgs = [];
    for (let i = 0; i < slots; i++) {
      const idx = Math.min(n - 1, Math.floor(((i + 0.5) * n) / slots));
      imgs.push(mkEl("img", { src: strip.frames[idx], alt: "", draggable: false }));
    }
    filmEl.replaceChildren(...imgs);
    drawWaveform(waveEl, strip.peaks);
  }

  /** 用記憶體裡的膠捲條即時更新預覽圖與紅線位置（0ms，不碰 <video> seek） */
  function paintTrimFromStrip(strip, t, end, fps) {
    renderStripTrack(strip);
    const frameTime = Math.max(0, end - 0.5 / fps);
    const idx = Math.max(0, Math.min(strip.frames.length - 1, Math.round((frameTime - strip.start) / strip.step)));
    const outImg = el("TrimOutImg");
    outImg.src = strip.frames[idx];
    outImg.classList.remove("hidden");
    el("TrimOut").classList.add("hidden");
    el("TrimLoading").classList.add("hidden");

    const inImg = el("TrimInImg");
    const inVid = el("TrimIn");
    if (strip.next_frame) {
      inImg.src = strip.next_frame;
      inImg.classList.remove("hidden");
      inVid.classList.add("hidden");
    } else {
      inImg.classList.add("hidden");
    }

    const frac = strip.duration > 0 ? Math.max(0, Math.min(1, (end - strip.start) / strip.duration)) : 0.5;
    const pct = `${(frac * 100).toFixed(2)}%`;
    el("TrimLine").style.left = pct;
    el("TrimMask").style.left = pct;
    el("TrimTag").textContent = fmtPrecise(end);
    el("TrimAt").textContent = fmtPrecise(end);
    el("TrimNote").textContent = `（最後一格約 ${fmtPrecise(end - 1 / fps)}，${t.next?.join === "flash" ? "接閃白" : "直接接"}）`;
  }

  function updateTrimHeader(t) {
    const list = trimmableItems();
    const pos = list.findIndex((it) => it.key === t.item.key);
    el("TrimTitle").textContent = `${t.item.label} → ${t.next ? t.next.label : "（片尾）"}`;
    el("TrimIndex").textContent = list.length > 1 && pos >= 0 ? `切點 ${pos + 1}/${list.length}` : "";
    const editor = el("TrimEditor");
    const prevBtn = editor.querySelector('[data-trim="prev-cut"]');
    const nextBtn = editor.querySelector('[data-trim="next-cut"]');
    if (prevBtn) {
      prevBtn.classList.toggle("hidden", list.length <= 1);
      prevBtn.disabled = pos <= 0;
    }
    if (nextBtn) {
      nextBtn.classList.toggle("hidden", list.length <= 1);
      nextBtn.disabled = pos < 0 || pos >= list.length - 1;
    }
    editor.querySelector('[data-trim="reset"]').classList.toggle("hidden", !hooks.isManual?.(t.item));
  }

  async function renderTrim({ center = null, force = false } = {}) {
    const t = trimItem();
    if (!t || !store[t.item.key]) return panel.closeTrim();
    const clip = store[t.item.key];
    const fps = clip.info.fps || 29.97;
    const { end } = clipRange(t.item);
    const nextClip = t.next && store[t.next.key];
    const nextStart = nextClip ? clipRange(t.next).start : 0;
    const targetCenter = center ?? end;

    updateTrimHeader(t);
    el("TrimAt").textContent = fmtPrecise(end);
    el("TrimNote").textContent = `（最後一格約 ${fmtPrecise(end - 1 / fps)}，${t.next?.join === "flash" ? "接閃白" : "直接接"}）`;
    el("TrimIn").closest("figure").classList.toggle("hidden", !nextClip);

    // 正在為同一段重新居中抽視窗時，不要被背景 draw() 重刷打斷
    if (!force && trim.fetchingKey === t.item.key) {
      markCut();
      return;
    }

    const key = stripCacheKey(clip, nextClip, nextStart);
    const cached = cutStripCache.get(key);
    if (!force && stripCovers(cached, targetCenter, clip.info.duration)) {
      trim.strip = cached;
      el("TrimStripWrap").classList.remove("hidden");
      paintTrimFromStrip(cached, t, end, fps);
      markCut();
      return;
    }

    const req = ++trim.reqSeq;
    trim.fetchingKey = t.item.key;
    el("TrimLoading").classList.remove("hidden");
    try {
      const strip = await getCutStrip(clip, nextClip, nextStart, targetCenter, { force });
      if (req !== trim.reqSeq || trim.key !== t.item.key) return;
      trim.fetchingKey = null;
      if (strip.frames?.length) {
        trim.strip = strip;
        el("TrimStripWrap").classList.remove("hidden");
        const latest = trimItem();
        if (latest) paintTrimFromStrip(strip, latest, clipRange(latest.item).end, fps);
        markCut();
        return;
      }
    } catch (e) {
      if (req === trim.reqSeq) trim.fetchingKey = null;
      console.debug("讀取切點膠捲條失敗，改用播放器檢視", e);
    }
    if (req !== trim.reqSeq || trim.key !== t.item.key) return;

    // 備援：若無法抽膠捲條，退回原本的 <video> 顯示
    trim.strip = null;
    el("TrimLoading").classList.add("hidden");
    el("TrimStripWrap").classList.add("hidden");
    el("TrimOutImg").classList.add("hidden");
    el("TrimOut").classList.remove("hidden");
    const jobs = [showFrame(el("TrimOut"), clip.path, end - 0.5 / fps)];
    if (nextClip) {
      el("TrimInImg").classList.add("hidden");
      el("TrimIn").classList.remove("hidden");
      jobs.push(showFrame(el("TrimIn"), nextClip.path, nextStart + 0.001));
    }
    await Promise.all(jobs);
    markCut();
  }

  function syncTrimAfterDraw() {
    const list = trimmableItems();
    if (!list.length) {
      trim.userClosed = false;
      if (trim.key) panel.closeTrim();
      return;
    }
    if (trim.key) {
      if (!list.some((it) => it.key === trim.key)) {
        panel.openTrim(list[0].key, { focus: false });
      } else if (!trim.dragging) {
        renderTrim();
      }
      return;
    }
    if (hooks.autoOpenTrim && !trim.userClosed) {
      const ready = list.find((it) => !hooks.isReady || hooks.isReady(it));
      if (ready) panel.openTrim(ready.key, { focus: false });
    }
  }

  panel.openTrim = (key, { focus = true } = {}) => {
    const item = tl.seq.find((it) => it.key === key);
    if (!item || !hooks.setEnd || item.kind === "promo") return;
    trim.userClosed = false;
    trim.key = key;
    el("TrimEditor").classList.remove("hidden");
    if (focus) el("TrimEditor").focus({ preventScroll: true });
    markCut();
    renderTrim();
  };

  panel.closeTrim = (byUser = false) => {
    if (byUser) trim.userClosed = true;
    trim.key = null;
    trim.strip = null;
    clearInterval(trim.playTimer);
    el("TrimEditor").classList.add("hidden");
    markCut();
  };

  function stepCut(delta) {
    const list = trimmableItems();
    const pos = list.findIndex((it) => it.key === trim.key);
    const next = list[pos + delta];
    if (next) panel.openTrim(next.key);
  }

  async function moveTrim(kind) {
    const t = trimItem();
    if (!t) return;
    const clip = store[t.item.key];
    const fps = clip.info.fps || 29.97;
    const { start, end } = clipRange(t.item);
    const next = Math.min(clip.info.duration, Math.max(start + 1 / fps, end + stepDelta(kind, fps)));
    if (next === end) return;
    // 在快取視窗內先 0ms 換圖，不等 hook 重算完
    if (trim.strip && stripCovers(trim.strip, next, clip.info.duration)) {
      paintTrimFromStrip(trim.strip, t, next, fps);
    }
    await hooks.setEnd(t.item, next);
    await renderTrim();
  }

  async function playCurrentTrimCut() {
    const t = trimItem();
    if (!t) return;
    const { start, end } = clipRange(t.item);
    const playFrom = Math.max(start, end - CUT_PREVIEW_SECS);
    clearInterval(trim.playTimer);
    await tlGoto(t.idx, playFrom, true);
    const stopAt = Date.now() + (end - playFrom + CUT_PREVIEW_SECS) * 1000;
    trim.playTimer = setInterval(() => {
      if (Date.now() >= stopAt || el("Player").paused) {
        el("Player").pause();
        clearInterval(trim.playTimer);
        trim.playTimer = 0;
      }
    }, 100);
  }

  // 膠捲條＋波形軌道拖拉：拖曳中直接切記憶體影格（0ms），放開後才寫回並於貼邊時重抽視窗
  {
    const stripEl = el("TrimStrip");
    let dragEnd = null;
    const endAtClientX = (clientX) => {
      const t = trimItem();
      const s = trim.strip;
      if (!t || !s || !store[t.item.key]) return null;
      const clip = store[t.item.key];
      const fps = clip.info.fps || 29.97;
      const { start } = clipRange(t.item);
      const rect = stripEl.getBoundingClientRect();
      const frac = Math.max(0, Math.min(1, (clientX - rect.left) / Math.max(rect.width, 1)));
      const raw = s.start + frac * s.duration;
      const snapped = Math.round(raw * fps) / fps;
      return { t, clip, fps, end: Math.min(clip.info.duration, Math.max(start + 1 / fps, snapped)) };
    };
    stripEl.addEventListener("pointerdown", (ev) => {
      if (ev.button !== 0 || !trim.strip?.frames?.length) return;
      const hit = endAtClientX(ev.clientX);
      if (!hit) return;
      stripEl.setPointerCapture(ev.pointerId);
      trim.dragging = true;
      dragEnd = hit.end;
      paintTrimFromStrip(trim.strip, hit.t, hit.end, hit.fps);
    });
    stripEl.addEventListener("pointermove", (ev) => {
      if (!trim.dragging) return;
      const hit = endAtClientX(ev.clientX);
      if (!hit) return;
      dragEnd = hit.end;
      paintTrimFromStrip(trim.strip, hit.t, hit.end, hit.fps);
    });
    const finishDrag = async () => {
      if (!trim.dragging) return;
      trim.dragging = false;
      const committed = dragEnd;
      dragEnd = null;
      const t = trimItem();
      if (!t || committed == null) return;
      const clip = store[t.item.key];
      const s = trim.strip;
      await hooks.setEnd(t.item, committed);
      const nearLeft = s && s.start > 0.01 && committed - s.start < CUT_STRIP_EDGE_MARGIN_SECS;
      const nearRight = s && s.start + s.duration < clip.info.duration - 0.05 && s.start + s.duration - committed < CUT_STRIP_EDGE_MARGIN_SECS;
      await renderTrim(nearLeft || nearRight ? { center: committed, force: true } : {});
    };
    stripEl.addEventListener("pointerup", finishDrag);
    stripEl.addEventListener("pointercancel", finishDrag);
  }

  /** Timeline 段尾把手：按住左右拖拉直接改切點，點一下開啟秒拉檢視器 */
  function attachHandleDrag(handle, block, item) {
    handle.addEventListener("pointerdown", (ev) => {
      if (ev.button !== 0) return;
      ev.stopPropagation();
      const clip = store[item.key];
      if (!clip) return;
      const fps = clip.info.fps || 29.97;
      const { start, end: origEnd } = clipRange(item);
      const origUsed = Math.max(0.1, origEnd - start);
      const blockW = Math.max(40, block.getBoundingClientRect().width);
      // 用這段在時間軸上的實際秒數／像素換算拖曳距離，放慢到合理手感
      const secPerPx = origUsed / blockW;
      const startX = ev.clientX;
      let moved = false;
      let curEnd = origEnd;
      let tip = null;

      handle.setPointerCapture(ev.pointerId);
      handle.classList.add("dragging");

      const onMove = (e) => {
        const dx = e.clientX - startX;
        if (!moved && Math.abs(dx) < HANDLE_DRAG_THRESHOLD_PX) return;
        moved = true;
        const raw = origEnd + dx * secPerPx;
        const snapped = Math.round(raw * fps) / fps;
        curEnd = Math.min(clip.info.duration, Math.max(start + 1 / fps, snapped));
        if (!tip) {
          tip = mkEl("div", { className: "clip-handle-tip" });
          document.body.appendChild(tip);
        }
        tip.textContent = `${item.label} 切點 ${fmtPrecise(curEnd)}`;
        tip.style.left = `${Math.min(innerWidth - 180, Math.max(8, e.clientX - 70))}px`;
        tip.style.top = `${Math.max(8, e.clientY - 34)}px`;
        // 若秒拉檢視器正好開在這段且在快取視窗內，連同預覽圖即時連動
        if (trim.key === item.key && trim.strip && stripCovers(trim.strip, curEnd, clip.info.duration)) {
          const t = trimItem();
          if (t) paintTrimFromStrip(trim.strip, t, curEnd, fps);
        }
      };

      const onEnd = async () => {
        handle.classList.remove("dragging");
        handle.removeEventListener("pointermove", onMove);
        handle.removeEventListener("pointerup", onEnd);
        handle.removeEventListener("pointercancel", onEnd);
        tip?.remove();
        if (!moved) {
          panel.openTrim(item.key);
          return;
        }
        if (curEnd !== origEnd) {
          await hooks.setEnd(item, curEnd);
        }
        panel.openTrim(item.key);
      };

      handle.addEventListener("pointermove", onMove);
      handle.addEventListener("pointerup", onEnd);
      handle.addEventListener("pointercancel", onEnd);
    });
  }

  el("TrimEditor").addEventListener("click", async (ev) => {
    const act = ev.target.closest("[data-trim]")?.dataset.trim;
    if (!act) return;
    if (act === "close") return panel.closeTrim(true);
    if (act === "prev-cut") return stepCut(-1);
    if (act === "next-cut") return stepCut(1);
    if (act === "win-prev" || act === "win-next") {
      const t = trimItem();
      if (!t || !store[t.item.key]) return;
      const clip = store[t.item.key];
      const base = trim.strip ? trim.strip.start + trim.strip.duration / 2 : clipRange(t.item).end;
      const shifted = Math.max(0, Math.min(clip.info.duration, base + (act === "win-prev" ? -CUT_STRIP_SHIFT_SECS : CUT_STRIP_SHIFT_SECS)));
      return renderTrim({ center: shifted, force: true });
    }
    if (act === "reset") {
      const t = trimItem();
      if (t) await hooks.resetEnd?.(t.item);
      return renderTrim();
    }
    if (act === "play") return playCurrentTrimCut();
    moveTrim(act);
  });
  // 焦點在微調器上時：← → 逐格、Shift 逐秒、空白鍵播接點、[ / ] 切上／下個切點
  el("TrimEditor").addEventListener("keydown", (e) => {
    if (e.key === "ArrowLeft" || e.key === "ArrowRight") {
      e.preventDefault();
      moveTrim(arrowStep(e));
    } else if (e.key === " ") {
      e.preventDefault();
      playCurrentTrimCut();
    } else if (e.key === "[") {
      e.preventDefault();
      stepCut(-1);
    } else if (e.key === "]") {
      e.preventDefault();
      stepCut(1);
    }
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
      const fpsNote = result.fps ? ` ${result.fps}fps` : "";
      const mode = result.fast
        ? `快速模式${fpsNote}，畫面未重新編碼`
        : result.smart
          ? `聰明直拷${fpsNote}（僅重編閃白與裁切處）`
          : `${encoderName}${fpsNote}`;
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
