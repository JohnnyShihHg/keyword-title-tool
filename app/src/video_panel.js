// 影片頁共用的時間軸、切點檢視與播放、輸出面板（單集、全集各建一個）。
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
 * @param hooks.autoOpenTrim 放好素材後自動展開第一個切點的檢視器
 */
function createPanel(prefix, buildSequence, defaultName, hooks = {}) {
  const el = (name) => $(`${prefix}${name}`);
  const panel = { sequence: () => buildSequence().filter((item) => store[item.key]) };
  let lastOutput = null;
  // 輸出當下的時間軸（不含檔名、編碼器），用來判斷成品是不是目前時間軸的樣子
  let lastOutputKey = null;
  let overwriteArmed = null;
  let drawSeq = 0;
  let thumbSeq = 0;
  let prefetchSeq = 0;
  let prefetchTimer = 0;
  let stripSeq = 0;

  const tl = { seq: [], placements: [], total: 0, usedTotal: 0 };
  const trim = { key: null, strip: null, reqSeq: 0, fetchingKey: null, dragging: false };
  const playState = {
    seq: 0,
    mode: "idle", // idle | loading | playing | paused
    phase: "a", // a（切點前）| b（切點後）
    raf: 0,
    plan: null,
    tour: false,
    labelA: "",
    labelB: "",
    cutKey: null,
    cutEnd: null,
    cutPathA: "",
    cutPathB: "",
  };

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
      force_standard: !!hooks.forceStandard?.(),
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

  /** 時間軸改過之後，「觀看成品」要講清楚開的是上次輸出的檔案。 */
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
    const myPrefetchSeq = ++prefetchSeq;
    clearTimeout(prefetchTimer);
    prefetchTimer = 0;
    await loadThumbs(plan.seq);
    if (mySeq !== drawSeq || myPrefetchSeq !== prefetchSeq) return;
    schedulePrefetchCutStrips(myPrefetchSeq);
  };

  const sumUsed = (seq) => seq.reduce((sum, item) => sum + usedDuration(store[item.key]), 0);
  const thumbCount = (used, total) => Math.max(3, Math.round((TIMELINE_THUMBS * used) / Math.max(total, 1)));

  /** 解析一段素材目前可直接顯示的縮圖（優先從範圍補抽或全片池切片，0ms 不重跑 ffmpeg）。 */
  function resolveClipThumbs(clip, usedTotal) {
    const fullDur = clip.info.duration;
    const start = Math.min(clip.start ?? 0, fullDur);
    const used = usedDuration(clip);
    const end = start + used;
    const displayCount = thumbCount(used, usedTotal);
    const poolCount = thumbPoolCount(fullDur);
    const poolKey = thumbFetchKey(clip.path, 0, fullDur, poolCount);
    const pool = thumbCache.get(poolKey);
    const rangeReq = quantizedRangeRequest(start, end, fullDur, displayCount);
    const rangeKey = thumbFetchKey(clip.path, rangeReq.start, rangeReq.duration, rangeReq.count);
    const rangePool = thumbCache.get(rangeKey);

    if (rangePool?.length) {
      const sliced = selectThumbsForRange(rangePool, rangeReq.start, rangeReq.duration, start, end, displayCount, fullDur);
      return { thumbs: sliced.thumbs, needsPool: false, needsRefine: false, poolCount, rangeReq };
    }
    if (pool?.length) {
      const sliced = selectThumbsForRange(pool, 0, fullDur, start, end, displayCount, fullDur);
      return { thumbs: sliced.thumbs, needsPool: false, needsRefine: sliced.needsRefine, poolCount, rangeReq };
    }
    return { thumbs: null, needsPool: poolCount > 0, needsRefine: false, poolCount, rangeReq };
  }

  function renderThumbsInto(container, thumbs) {
    if (!container) return;
    if (thumbs?.length) {
      container.replaceChildren(...thumbs.map((src) => (src ? mkEl("img", { src }) : mkEl("div"))));
    } else {
      container.replaceChildren(mkEl("span", { className: "muted", textContent: "縮圖讀取中…" }));
    }
  }

  /** 單段縮圖完成後只更新該段的 `.thumbs` 容器，不重呼 `plan_video` 也不拆建整條時間軸。 */
  function patchClipThumbs(clipKey) {
    const clip = store[clipKey];
    if (!clip) return;
    const block = [...el("Timeline").querySelectorAll(".clip")].find((b) => b.dataset.clipKey === clipKey);
    if (!block) return;
    const resolved = resolveClipThumbs(clip, tl.usedTotal);
    if (resolved.thumbs?.length) renderThumbsInto(block.querySelector(".thumbs"), resolved.thumbs);
  }

  function clipRange(item) {
    const c = store[item.key];
    const start = Math.min(c.start ?? 0, c.info.duration);
    return { start, end: start + usedDuration(c) };
  }

  /** 這段原始畫面在成品上從第幾秒開始：閃白置中在切點上，所以是過場的正中間。 */
  function contentAt(p) {
    return p.transition_at != null ? p.transition_at + (settings?.transition_secs ?? 0.5) / 2 : p.visible_at;
  }

  /** 所有可在上半檢視／播放的切點（所有兩段之間的接點；只有 1 段可裁切素材時則檢視片尾）。 */
  function junctionItems() {
    if (tl.seq.length >= 2) {
      return tl.seq.slice(0, -1).map((item, idx) => ({
        idx,
        key: item.key,
        item,
        next: tl.seq[idx + 1],
        canTrim: Boolean(hooks.setEnd && item.kind !== "promo"),
      }));
    }
    if (tl.seq.length === 1 && hooks.setEnd && tl.seq[0].kind !== "promo" && store[tl.seq[0].key]) {
      return [{ idx: 0, key: tl.seq[0].key, item: tl.seq[0], next: null, canTrim: true }];
    }
    return [];
  }

  function trimmableItems() {
    return junctionItems().filter((j) => j.canTrim && store[j.key]);
  }

  function trimItem() {
    const j = junctionItems().find((it) => it.key === trim.key);
    return j && store[j.key] ? j : null;
  }

  /** 每個切點（第 k 段接第 k+1 段）在成品上的時間，用來畫快捷切換膠囊。 */
  function cutList() {
    return tl.seq.slice(1).map((item, k) => ({
      at: contentAt(tl.placements[k + 1]),
      from: tl.seq[k].label,
      fromKey: tl.seq[k].key,
      canTrim: Boolean(hooks.setEnd && tl.seq[k].kind !== "promo"),
      to: item.label,
      flash: item.join !== "cut",
    }));
  }

  function drawCuts() {
    const chips = el("Cuts");
    chips.replaceChildren();
    if (tl.seq.length < 2) return;
    cutList().forEach((c) => {
      const title = c.canTrim
        ? `${fmtPrecise(c.at)} ${c.from} → ${c.to}（${c.flash ? "閃白" : "直接接"}）：點一下檢視、拖拉或播放切點`
        : `${fmtPrecise(c.at)} ${c.from} → ${c.to}（${c.flash ? "閃白" : "直接接"}）：點一下檢視並播放接點`;
      chips.append(
        mkEl("button", {
          type: "button",
          className: "out-cut",
          textContent: `${c.flash ? "⚡" : "｜"} ${fmtTime(c.at)} ${c.to}`,
          title,
          on: { click: () => panel.openTrim(c.fromKey) },
        }),
      );
    });
    markCut();
  }

  function markCut() {
    const cuts = cutList();
    const k = trim.key ? cuts.findIndex((c) => c.fromKey === trim.key) : -1;
    el("Cuts").querySelectorAll(".out-cut").forEach((c, i) => c.classList.toggle("active", i === k));
  }

  function draw({ seq, placements, total, fastBlockers }) {
    tl.seq = seq;
    tl.placements = placements;
    tl.total = total;
    const timeline = el("Timeline");
    const ruler = el("Ruler");
    const fastInfo = el("FastInfo");
    if (fastInfo) {
      if (hooks.renderFastInfo) {
        hooks.renderFastInfo(fastInfo, seq, fastBlockers);
      } else if (!seq.length) {
        fastInfo.replaceChildren();
      } else if (fastBlockers.length) {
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
      syncTrimAfterDraw();
      return;
    }
    el("Total").textContent = `成品長度 ${fmtTime(total)}`;

    // 照實際比例的話 20 秒 promo 在 30 分鐘影片旁邊只剩一條線，所以每段至少佔一定寬度
    const usedTotal = sumUsed(seq);
    tl.usedTotal = usedTotal;
    const minShare = seq.length > 4 ? 0.06 : 0.15;
    const widthOf = (used) => String(Math.max(used, usedTotal * minShare));

    seq.forEach((item, i) => {
      const clip = store[item.key];
      const used = usedDuration(clip);
      if (i > 0) {
        timeline.append(
          mkEl("div", {
            className: item.join === "cut" ? "cut" : "flash",
            title: `${item.join === "cut" ? "直接接" : `閃白 ${settings.transition_secs} 秒`}（點一下檢視這個接點）`,
            on: { click: () => panel.openTrim(seq[i - 1].key) },
          }),
        );
      }
      const { thumbs: cached } = resolveClipThumbs(clip, usedTotal);
      const thumbs = mkEl("div", { className: "thumbs" });
      renderThumbsInto(thumbs, cached);
      const handle =
        hooks.setEnd && item.kind !== "promo"
          ? mkEl("div", {
              className: "clip-handle",
              title: "按住左右拖拉調整切點；點一下開啟切點檢視",
            })
          : null;
      const block = mkEl(
        "div",
        {
          className: `clip ${SLOT_CLASS[item.kind]}`,
          dataset: { clipKey: item.key },
          style: { flexGrow: widthOf(used) },
          title: `${item.label}：${baseName(clip.path)}（${fmtTime(used)}）`,
          on: {
            click: (ev) => {
              if (ev.target.closest(".clip-handle")) return;
              // 點段落直接打開這段尾端的切點（最後一段若為不可調的 promo，就開接在它前面的切點）
              const targetKey = i < seq.length - 1 || (hooks.setEnd && item.kind !== "promo") ? item.key : seq[i - 1]?.key;
              if (targetKey) panel.openTrim(targetKey);
            },
          },
        },
        mkEl("div", { className: "clip-name", textContent: `${item.label} · ${fmtTime(used)}` }),
        thumbs,
        handle,
      );
      if (handle) attachHandleDrag(handle, block, item);
      timeline.append(block);
      ruler.append(mkEl("span", { style: { flexGrow: widthOf(used) }, textContent: fmtTime(placements[i].visible_at) }));
    });
    ruler.append(mkEl("span", { className: "ruler-end", textContent: fmtTime(total) }));
    syncTrimAfterDraw();
  }

  async function loadThumbs(seq) {
    const myThumbSeq = ++thumbSeq;
    const usedTotal = sumUsed(seq);
    const jobs = seq.map(async (item) => {
      const clip = store[item.key];
      if (!clip) return;
      const state = resolveClipThumbs(clip, usedTotal);
      if (state.needsPool) {
        try {
          await fetchThumbsCached(clip.path, 0, clip.info.duration, state.poolCount);
          if (myThumbSeq !== thumbSeq) return;
          patchClipThumbs(item.key);
        } catch (e) {
          // 縮圖失敗不影響輸出
          console.debug("縮圖讀取失敗", e);
          return;
        }
      }
      // 重度裁切（例如 1 小時 YT 只取 1 分鐘）才補抽一次量子化區間縮圖，期間已先用全片池畫面佔位
      const after = store[item.key] ? resolveClipThumbs(store[item.key], tl.usedTotal || usedTotal) : null;
      if (after?.needsRefine) {
        try {
          const { start, duration, count } = after.rangeReq;
          await fetchThumbsCached(clip.path, start, duration, count);
          if (myThumbSeq !== thumbSeq) return;
          patchClipThumbs(item.key);
        } catch (e) {
          console.debug("範圍縮圖補抽失敗", e);
        }
      }
    });
    await Promise.all(jobs);
  }

  // --- 逐格／逐秒步進 ---
  const stepDelta = (kind, fps) => (kind.endsWith("s") ? 1 : 1 / fps) * (kind.startsWith("-") ? -1 : 1);
  const arrowStep = (e) => `${e.key === "ArrowLeft" ? "-" : "+"}1${e.shiftKey ? "s" : "f"}`;

  // --- 切點微調與播放（上半整合視窗）：雙格對照＋膠捲波形秒拉＋原地雙影片無縫播放 ---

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

  function schedulePrefetchCutStrips(mySeq) {
    if (!hooks.setEnd) return;
    clearTimeout(prefetchTimer);
    prefetchTimer = setTimeout(() => {
      prefetchTimer = 0;
      if (mySeq !== prefetchSeq) return;
      prefetchCutStrips(mySeq);
    }, CUT_STRIP_PREFETCH_DELAY_MS);
  }

  async function prefetchCutStrips(mySeq) {
    if (!hooks.setEnd) return;
    const items = trimmableItems();
    for (const j of items) {
      if (mySeq !== prefetchSeq) return;
      if (hooks.isReady && !hooks.isReady(j.item)) continue;
      const clip = store[j.key];
      if (!clip) continue;
      const nextClip = j.next && store[j.next.key];
      const nextStart = nextClip ? clipRange(j.next).start : 0;
      const { end } = clipRange(j.item);
      const cached = cutStripCache.get(stripCacheKey(clip, nextClip, nextStart));
      if (stripCovers(cached, end, clip.info.duration)) continue;
      try {
        await getCutStrip(clip, nextClip, nextStart, end);
      } catch (e) {
        console.debug("背景預抽切點膠捲條失敗", j.key, e);
      }
    }
  }

  /** 載入影片到指定時間並等影格就緒（含錯誤與逾時保護，避免 WebView2 卡住）。 */
  function waitMediaEvent(video, events, isCanceled, label) {
    return new Promise((resolve, reject) => {
      if (isCanceled()) return resolve(false);
      let settled = false;
      const cleanup = () => {
        clearTimeout(timer);
        events.forEach((ev) => video.removeEventListener(ev, onOk));
        video.removeEventListener("error", onErr);
      };
      const done = (fn, val) => {
        if (settled) return;
        settled = true;
        cleanup();
        fn(val);
      };
      const onOk = () => done(resolve, !isCanceled());
      const onErr = () => {
        const msg = video.error?.message || `代碼 ${video.error?.code ?? "未知"}`;
        done(reject, new Error(`${label}失敗（${msg}）`));
      };
      const timer = setTimeout(() => {
        if (isCanceled()) done(resolve, false);
        else done(reject, new Error(`${label}逾時，請再試一次`));
      }, VIDEO_PREPARE_TIMEOUT_MS);
      events.forEach((ev) => video.addEventListener(ev, onOk, { once: true }));
      video.addEventListener("error", onErr, { once: true });
    });
  }

  async function prepareVideo(video, path, targetSec, isCanceled) {
    video.pause();
    if (video.dataset.path !== path || video.readyState < 1) {
      const waitMeta = waitMediaEvent(video, ["loadedmetadata"], isCanceled, "讀取影片資訊");
      if (video.dataset.path !== path) {
        video.dataset.path = path;
        video.src = convertFileSrc(path);
      } else {
        video.load();
      }
      if (!(await waitMeta) || isCanceled()) return false;
    }
    const maxT = Math.max(0, (video.duration || targetSec) - CUT_PLAY_END_MARGIN_SECS);
    const clamped = Math.max(0, Math.min(targetSec, maxT));
    if (Math.abs(video.currentTime - clamped) > VIDEO_SEEK_TOLERANCE_SECS) {
      const waitSeek = waitMediaEvent(video, ["seeked"], isCanceled, "跳轉至切點");
      video.currentTime = clamped;
      if (!(await waitSeek) || isCanceled()) return false;
    }
    if (video.readyState < 2) {
      const waitReady = waitMediaEvent(video, ["loadeddata", "canplay"], isCanceled, "載入畫面");
      if (!(await waitReady) || isCanceled()) return false;
    }
    return !isCanceled();
  }

  function showFrame(video, path, t) {
    return prepareVideo(video, path, Math.max(0, t), () => false).catch((e) => {
      console.debug("讀取單格預覽失敗", e);
    });
  }

  function warmPreloadCut(clipA, clipB) {
    if (playState.mode !== "idle") return;
    const vidA = el("TrimPlayA");
    const vidB = el("TrimPlayB");
    if (clipA && vidA.dataset.path !== clipA.path) {
      vidA.pause();
      vidA.dataset.path = clipA.path;
      vidA.src = convertFileSrc(clipA.path);
    }
    if (clipB && vidB.dataset.path !== clipB.path) {
      vidB.pause();
      vidB.dataset.path = clipB.path;
      vidB.src = convertFileSrc(clipB.path);
    }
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

  // 右欄拉寬或視窗縮放時重畫音訊波形，保持清晰不模糊
  if (typeof ResizeObserver !== "undefined") {
    const waveEl = el("TrimWave");
    new ResizeObserver(() => {
      if (trim.strip?.peaks?.length && waveEl.clientWidth > 0) {
        drawWaveform(waveEl, trim.strip.peaks);
      }
    }).observe(waveEl);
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
    const joinNote = t.next ? (t.next.join === "flash" ? "接閃白" : "直接接") : "片尾";
    el("TrimNote").textContent = `（最後一格約 ${fmtPrecise(end - 1 / fps)}，${joinNote}）`;
  }

  function setPlayStatus(text, isWarn = false) {
    const status = el("TrimPlayStatus");
    status.textContent = text;
    status.classList.toggle("warn", isWarn);
  }

  function syncPlayButtons() {
    const editor = el("TrimEditor");
    const playBtn = editor.querySelector('button[data-trim="play"]');
    const stopBtn = editor.querySelector('button[data-trim="stop"]');
    const tourBtn = editor.querySelector('button[data-trim="tour"]');
    const t = trimItem();
    const idleLabel = t?.next ? `▶ 播放這個接點（前後各 ${CUT_PREVIEW_SECS} 秒）` : `▶ 播放結尾（前 ${CUT_PREVIEW_SECS} 秒）`;
    if (playBtn) {
      if (playState.mode === "loading") playBtn.textContent = "準備播放中…";
      else if (playState.mode === "playing") playBtn.textContent = "⏸ 暫停播放";
      else if (playState.mode === "paused") playBtn.textContent = "▶ 繼續播放";
      else playBtn.textContent = idleLabel;
    }
    if (stopBtn) stopBtn.classList.toggle("hidden", playState.mode === "idle");
    if (tourBtn) {
      const hasMulti = junctionItems().length > 1;
      tourBtn.classList.toggle("hidden", !hasMulti);
      tourBtn.textContent = playState.tour && playState.mode !== "idle" ? "■ 停止巡切點" : "▶ 切點巡一遍";
    }
  }

  function updateStripPlayhead(currentTime) {
    const head = el("TrimPlayhead");
    const s = trim.strip;
    if (playState.mode === "idle" || playState.phase !== "a" || !s || !(s.duration > 0)) {
      head.classList.add("hidden");
      return;
    }
    const frac = (currentTime - s.start) / s.duration;
    if (frac < 0 || frac > 1) {
      head.classList.add("hidden");
      return;
    }
    head.style.left = `${(frac * 100).toFixed(2)}%`;
    head.classList.remove("hidden");
  }

  function stopTrimPlay({ keepStatus = false } = {}) {
    playState.seq++;
    if (playState.raf) cancelAnimationFrame(playState.raf);
    playState.raf = 0;
    playState.mode = "idle";
    playState.phase = "a";
    playState.plan = null;
    playState.tour = false;
    el("TrimPlayA").pause();
    el("TrimPlayB").pause();
    el("TrimFlash").style.opacity = "0";
    el("TrimPlayLoading").classList.add("hidden");
    el("TrimPlayBadge").textContent = "";
    el("TrimPlayer").classList.add("hidden");
    el("TrimFrames").classList.remove("hidden");
    el("TrimPlayhead").classList.add("hidden");
    if (!keepStatus) setPlayStatus("");
    syncPlayButtons();
  }

  function pauseTrimPlay() {
    if (playState.mode !== "playing") return;
    if (playState.raf) cancelAnimationFrame(playState.raf);
    playState.raf = 0;
    playState.mode = "paused";
    playState.tour = false;
    el("TrimPlayA").pause();
    el("TrimPlayB").pause();
    syncPlayButtons();
  }

  async function resumeTrimPlay() {
    if (playState.mode !== "paused") return;
    const mySeq = playState.seq;
    const active = playState.phase === "a" ? el("TrimPlayA") : el("TrimPlayB");
    playState.mode = "playing";
    syncPlayButtons();
    try {
      await active.play();
      if (mySeq !== playState.seq) return;
      trimPlayTick();
      if (playState.mode === "playing" && !playState.raf) {
        playState.raf = requestAnimationFrame(trimPlayFrame);
      }
    } catch (e) {
      if (mySeq !== playState.seq) return;
      stopTrimPlay({ keepStatus: true });
      setPlayStatus(`⚠ 無法繼續播放：${e.message || e}`, true);
    }
  }

  function finishTrimPlay() {
    const wasTour = playState.tour;
    const currentKey = trim.key;
    if (wasTour) {
      const list = junctionItems();
      const pos = list.findIndex((it) => it.key === currentKey);
      const next = pos >= 0 ? list[pos + 1] : null;
      if (next) {
        panel.openTrim(next.key, { focus: false });
        playCurrentTrimCut({ tour: true });
        return;
      }
    }
    stopTrimPlay();
  }

  function trimPlayFrame() {
    playState.raf = 0;
    if (playState.mode !== "playing") return;
    trimPlayTick();
    if (playState.mode === "playing") {
      playState.raf = requestAnimationFrame(trimPlayFrame);
    }
  }

  function trimPlayTick() {
    if (playState.mode !== "playing" || !playState.plan) return;
    const plan = playState.plan;
    const vidA = el("TrimPlayA");
    const vidB = el("TrimPlayB");
    const active = playState.phase === "a" ? vidA : vidB;
    const t = active.currentTime;

    el("TrimFlash").style.opacity = String(cutPreviewFlashOpacity(playState.phase, t, plan));
    const label = playState.phase === "a" ? playState.labelA : playState.labelB;
    el("TrimPlayBadge").textContent = `${label}　${fmtPrecise(t)}`;
    updateStripPlayhead(t);

    const action = cutPreviewPhaseAction(playState.phase, t, active.ended, plan, CUT_PLAY_END_MARGIN_SECS);
    if (action === "switch-to-b") {
      const mySeq = playState.seq;
      vidA.pause();
      playState.phase = "b";
      vidA.classList.add("hidden");
      vidB.classList.remove("hidden");
      el("TrimPlayhead").classList.add("hidden");
      if (Math.abs(vidB.currentTime - plan.playFromB) > VIDEO_SEEK_TOLERANCE_SECS) {
        vidB.currentTime = plan.playFromB;
      }
      el("TrimFlash").style.opacity = String(cutPreviewFlashOpacity("b", vidB.currentTime, plan));
      el("TrimPlayBadge").textContent = `${playState.labelB}　${fmtPrecise(vidB.currentTime)}`;
      vidB.play().catch((e) => {
        if (mySeq !== playState.seq) return;
        stopTrimPlay({ keepStatus: true });
        setPlayStatus(`⚠ 無法接續播放下一段：${e.message || e}`, true);
      });
      return;
    }
    if (action === "done") {
      active.pause();
      finishTrimPlay();
    }
  }

  async function playCurrentTrimCut({ tour = false } = {}) {
    const t = trimItem();
    if (!t || !store[t.key]) return;
    if (!tour && playState.mode === "playing") return pauseTrimPlay();
    if (!tour && playState.mode === "paused" && playState.cutKey === t.key) return resumeTrimPlay();

    const clipA = store[t.key];
    const nextClip = t.next && store[t.next.key];
    const rangeA = clipRange(t.item);
    const rangeB = nextClip ? clipRange(t.next) : { start: 0, end: 0 };
    const plan = buildCutPreviewPlan({
      startA: rangeA.start,
      endA: rangeA.end,
      hasNext: Boolean(nextClip),
      startB: rangeB.start,
      endB: rangeB.end,
      flash: t.next?.join !== "cut",
      transitionSecs: settings?.transition_secs ?? 0.5,
      previewSecs: CUT_PREVIEW_SECS,
    });

    const mySeq = ++playState.seq;
    const isCanceled = () => mySeq !== playState.seq;
    if (playState.raf) cancelAnimationFrame(playState.raf);
    playState.raf = 0;
    playState.mode = "loading";
    playState.phase = "a";
    playState.plan = plan;
    playState.tour = tour;
    playState.labelA = t.item.label;
    playState.labelB = t.next?.label || "";
    playState.cutKey = t.key;
    playState.cutEnd = rangeA.end;
    playState.cutPathA = clipA.path;
    playState.cutPathB = nextClip?.path || "";

    const vidA = el("TrimPlayA");
    const vidB = el("TrimPlayB");
    vidA.pause();
    vidB.pause();
    vidA.classList.remove("hidden");
    vidB.classList.add("hidden");
    el("TrimFlash").style.opacity = "0";
    el("TrimPlayBadge").textContent = `${t.item.label}　${fmtPrecise(plan.playFromA)}`;
    el("TrimFrames").classList.add("hidden");
    el("TrimPlayer").classList.remove("hidden");
    el("TrimPlayLoading").classList.remove("hidden");
    setPlayStatus("");
    syncPlayButtons();

    try {
      const jobs = [prepareVideo(vidA, clipA.path, plan.playFromA, isCanceled)];
      if (plan.hasNext && nextClip) {
        jobs.push(prepareVideo(vidB, nextClip.path, plan.playFromB, isCanceled));
      }
      const results = await Promise.all(jobs);
      if (isCanceled() || results.some((ok) => !ok)) return;

      el("TrimPlayLoading").classList.add("hidden");
      playState.mode = "playing";
      syncPlayButtons();
      await vidA.play();
      if (isCanceled()) {
        vidA.pause();
        return;
      }
      trimPlayTick();
      if (playState.mode === "playing" && !playState.raf) {
        playState.raf = requestAnimationFrame(trimPlayFrame);
      }
    } catch (e) {
      if (isCanceled()) return;
      stopTrimPlay({ keepStatus: true });
      setPlayStatus(`⚠ 無法播放這個接點：${e.message || e}`, true);
    }
  }

  // rAF 在視窗不在前景時會停，用 timeupdate／ended 補位確保切點準時切換與停止
  for (const name of ["TrimPlayA", "TrimPlayB"]) {
    const vid = el(name);
    vid.addEventListener("timeupdate", () => {
      if (playState.mode === "playing") trimPlayTick();
    });
    vid.addEventListener("ended", () => {
      if (playState.mode === "playing") trimPlayTick();
    });
  }

  el("TrimPlayer").addEventListener("click", () => {
    if (playState.mode === "playing") pauseTrimPlay();
    else if (playState.mode === "paused") resumeTrimPlay();
  });

  function updateTrimHeader(t) {
    const list = junctionItems();
    const pos = list.findIndex((it) => it.key === t.key);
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
    el("TrimSteps").classList.toggle("hidden", !t.canTrim);
    editor.querySelector('[data-trim="reset"]').classList.toggle("hidden", !(t.canTrim && hooks.isManual?.(t.item)));
    syncPlayButtons();
  }

  async function renderTrim({ center = null, force = false } = {}) {
    const t = trimItem();
    if (!t || !store[t.key]) return panel.closeTrim();
    const clip = store[t.key];
    const fps = clip.info.fps || 29.97;
    const { end } = clipRange(t.item);
    const nextClip = t.next && store[t.next.key];
    const nextStart = nextClip ? clipRange(t.next).start : 0;
    const targetCenter = center ?? end;

    updateTrimHeader(t);
    el("TrimAt").textContent = fmtPrecise(end);
    const joinNote = t.next ? (t.next.join === "flash" ? "接閃白" : "直接接") : "片尾";
    el("TrimNote").textContent = t.canTrim
      ? `（最後一格約 ${fmtPrecise(end - 1 / fps)}，${joinNote}）`
      : `（Promo 結尾自動接下一段，${joinNote}）`;
    el("TrimIn").closest("figure").classList.toggle("hidden", !nextClip);
    warmPreloadCut(clip, nextClip);

    if (!t.canTrim) {
      trim.strip = null;
      trim.fetchingKey = null;
      el("TrimLoading").classList.add("hidden");
      el("TrimStripWrap").classList.add("hidden");
      el("TrimOutImg").classList.add("hidden");
      el("TrimOut").classList.remove("hidden");
      const jobs = [showFrame(el("TrimOut"), clip.path, Math.max(0, end - 0.5 / fps))];
      if (nextClip) {
        el("TrimInImg").classList.add("hidden");
        el("TrimIn").classList.remove("hidden");
        jobs.push(showFrame(el("TrimIn"), nextClip.path, nextStart + 0.001));
      }
      await Promise.all(jobs);
      markCut();
      return;
    }

    // 正在為同一段重新居中抽視窗時，不要被背景 draw() 重刷打斷
    if (!force && trim.fetchingKey === t.key) {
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
    trim.fetchingKey = t.key;
    el("TrimLoading").classList.remove("hidden");
    try {
      const strip = await getCutStrip(clip, nextClip, nextStart, targetCenter, { force });
      if (req !== trim.reqSeq || trim.key !== t.key) return;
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
    if (req !== trim.reqSeq || trim.key !== t.key) return;

    // 備援：若無法抽膠捲條，退回原本的 <video> 顯示
    trim.strip = null;
    el("TrimLoading").classList.add("hidden");
    el("TrimStripWrap").classList.add("hidden");
    el("TrimOutImg").classList.add("hidden");
    el("TrimOut").classList.remove("hidden");
    const jobs = [showFrame(el("TrimOut"), clip.path, Math.max(0, end - 0.5 / fps))];
    if (nextClip) {
      el("TrimInImg").classList.add("hidden");
      el("TrimIn").classList.remove("hidden");
      jobs.push(showFrame(el("TrimIn"), nextClip.path, nextStart + 0.001));
    }
    await Promise.all(jobs);
    markCut();
  }

  function syncTrimAfterDraw() {
    const list = junctionItems();
    if (!list.length) {
      if (trim.key || playState.mode !== "idle") panel.closeTrim();
      return;
    }
    if (trim.key) {
      const cur = list.find((it) => it.key === trim.key);
      if (!cur) {
        stopTrimPlay();
        panel.openTrim(list[0].key, { focus: false });
        return;
      }
      if (playState.mode !== "idle") {
        const clipA = store[cur.key];
        const nextClip = cur.next && store[cur.next.key];
        const endA = clipRange(cur.item).end;
        const unchanged =
          clipA?.path === playState.cutPathA &&
          (nextClip?.path || "") === playState.cutPathB &&
          Math.abs(endA - (playState.cutEnd ?? endA)) < 0.001;
        if (unchanged) {
          // 縮圖背景載入重畫時間軸時，不打斷正在播放的切點
          updateTrimHeader(cur);
          markCut();
          return;
        }
        stopTrimPlay();
      }
      if (!trim.dragging) renderTrim();
      return;
    }
    if (hooks.autoOpenTrim) {
      const ready = list.find((it) => !hooks.isReady || hooks.isReady(it.item)) || list[0];
      if (ready) panel.openTrim(ready.key, { focus: false });
    }
  }

  panel.openTrim = (key, { focus = true } = {}) => {
    const target = junctionItems().find((it) => it.key === key);
    if (!target) return;
    if (playState.mode !== "idle") stopTrimPlay();
    trim.key = key;
    el("TrimEditor").classList.remove("hidden");
    if (focus) el("TrimEditor").focus({ preventScroll: true });
    markCut();
    renderTrim();
  };

  panel.closeTrim = () => {
    stopTrimPlay();
    trim.key = null;
    trim.strip = null;
    el("TrimEditor").classList.add("hidden");
    markCut();
  };

  panel.stopPlay = () => stopTrimPlay();

  panel.resetPlayers = () => {
    stopTrimPlay();
    for (const suffix of ["TrimPlayA", "TrimPlayB", "TrimOut", "TrimIn"]) {
      const v = el(suffix);
      if (!v) continue;
      v.pause();
      v.removeAttribute("src");
      delete v.dataset.path;
      v.load();
    }
  };

  function stepCut(delta) {
    const list = junctionItems();
    const pos = list.findIndex((it) => it.key === trim.key);
    const next = list[pos + delta];
    if (next) panel.openTrim(next.key);
  }

  async function moveTrim(kind) {
    const t = trimItem();
    if (!t || !t.canTrim) return;
    if (playState.mode !== "idle") stopTrimPlay();
    const clip = store[t.key];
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

  // 膠捲條＋波形軌道拖拉：拖曳中直接切記憶體影格（0ms），放開後才寫回並於貼邊時重抽視窗
  {
    const stripEl = el("TrimStrip");
    let dragEnd = null;
    const endAtClientX = (clientX) => {
      const t = trimItem();
      const s = trim.strip;
      if (!t || !t.canTrim || !s || !store[t.key]) return null;
      const clip = store[t.key];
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
      if (playState.mode !== "idle") stopTrimPlay();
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
      const clip = store[t.key];
      const s = trim.strip;
      await hooks.setEnd(t.item, committed);
      const nearLeft = s && s.start > 0.01 && committed - s.start < CUT_STRIP_EDGE_MARGIN_SECS;
      const nearRight = s && s.start + s.duration < clip.info.duration - 0.05 && s.start + s.duration - committed < CUT_STRIP_EDGE_MARGIN_SECS;
      await renderTrim(nearLeft || nearRight ? { center: committed, force: true } : {});
    };
    stripEl.addEventListener("pointerup", finishDrag);
    stripEl.addEventListener("pointercancel", finishDrag);
  }

  /** Timeline 段尾把手：按住左右拖拉直接改切點，點一下開啟切點檢視器 */
  function attachHandleDrag(handle, block, item) {
    handle.addEventListener("pointerdown", (ev) => {
      if (ev.button !== 0) return;
      ev.stopPropagation();
      if (playState.mode !== "idle") stopTrimPlay();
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
    if (act === "prev-cut") return stepCut(-1);
    if (act === "next-cut") return stepCut(1);
    if (act === "stop") return stopTrimPlay();
    if (act === "tour") {
      if (playState.tour && playState.mode !== "idle") return stopTrimPlay();
      const list = junctionItems();
      if (!list.length) return;
      panel.openTrim(list[0].key, { focus: false });
      return playCurrentTrimCut({ tour: true });
    }
    if (act === "win-prev" || act === "win-next") {
      if (playState.mode !== "idle") stopTrimPlay();
      const t = trimItem();
      if (!t || !t.canTrim || !store[t.key]) return;
      const clip = store[t.key];
      const base = trim.strip ? trim.strip.start + trim.strip.duration / 2 : clipRange(t.item).end;
      const shifted = Math.max(0, Math.min(clip.info.duration, base + (act === "win-prev" ? -CUT_STRIP_SHIFT_SECS : CUT_STRIP_SHIFT_SECS)));
      return renderTrim({ center: shifted, force: true });
    }
    if (act === "reset") {
      if (playState.mode !== "idle") stopTrimPlay();
      const t = trimItem();
      if (t && t.canTrim) await hooks.resetEnd?.(t.item);
      return renderTrim();
    }
    if (act === "play") return playCurrentTrimCut();
    moveTrim(act);
  });

  // 焦點在切點檢視器上時：← → 逐格、Shift 逐秒、空白鍵播放／暫停、Esc 回對照格、[ / ] 切上／下個切點
  el("TrimEditor").addEventListener("keydown", (e) => {
    if (e.key === "ArrowLeft" || e.key === "ArrowRight") {
      e.preventDefault();
      moveTrim(arrowStep(e));
    } else if (e.key === " ") {
      e.preventDefault();
      playCurrentTrimCut();
    } else if (e.key === "Escape" && playState.mode !== "idle") {
      e.preventDefault();
      stopTrimPlay();
    } else if (e.key === "[") {
      e.preventDefault();
      stepCut(-1);
    } else if (e.key === "]") {
      e.preventDefault();
      stepCut(1);
    }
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
      const label = p.stage ? p.stage : `輸出中（${encoderName}）`;
      status.textContent =
        `${label} ${Math.min(99, Math.floor(frac * 100))}%` +
        (remain != null ? ` · 編碼剩約 ${fmtTime(remain)}（之後還要收尾）` : "");
    });
    try {
      const result = await invoke("render_video", { spec });
      lastOutput = result.output;
      lastOutputKey = renderKey;
      progress.value = 1;
      const fpsNote = result.fps ? ` ${result.fps}fps` : "";
      const detailNote = result.detail ? `（${result.detail}）` : "";
      const mode = result.fast
        ? `快速模式${fpsNote}，畫面未重新編碼`
        : result.smart
          ? `聰明直拷${fpsNote}${detailNote || "（僅重編閃白與裁切處）"}`
          : `${encoderName}${fpsNote}${detailNote}`;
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
  el("PreviewBtn").addEventListener("click", async () => {
    if (!lastOutput) return;
    try {
      await invoke("open_video_file", { path: lastOutput });
    } catch (e) {
      el("Status").textContent = `⚠ ${e}`;
    }
  });

  return panel;
}
