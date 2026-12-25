(function () {
  "use strict";

  const FIXED_DECIMAL_RE = /^-?\d+(?:\.\d+)?$/;
  const INT_RE = /^-?\d+$/;

  function safeBigInt(raw) {
    if (raw === null || raw === undefined) return null;
    const text = String(raw).trim();
    if (!INT_RE.test(text)) return null;
    try {
      return BigInt(text);
    } catch {
      return null;
    }
  }

  // Pure fixed-point decimal helpers (10^-8 USD strings from Rust, zero float rounding)
  function parseFixed1e8(text) {
    if (typeof text !== "string") return 0n;
    const raw = text.trim();
    if (!FIXED_DECIMAL_RE.test(raw)) return 0n;
    const neg = raw.startsWith("-");
    const clean = neg ? raw.slice(1) : raw;
    const parts = clean.split(".");
    const whole = BigInt(parts[0] || "0");
    const fracStr = (parts[1] || "").padEnd(8, "0").slice(0, 8);
    const frac = BigInt(fracStr || "0");
    const val = whole * 100000000n + frac;
    return neg ? -val : val;
  }

  function withCommas(digits) {
    return digits.replace(/\B(?=(\d{3})+(?!\d))/g, ",");
  }

  function formatUsd1e8(val, signed) {
    const neg = val < 0n;
    const abs = neg ? -val : val;
    const whole = withCommas((abs / 100000000n).toString());
    const frac = (abs % 100000000n).toString().padStart(8, "0");
    const trimmed = frac.replace(/0+$/, "");
    const dec = trimmed.length <= 2 ? frac.slice(0, 2) : trimmed;
    const sign = neg ? "-" : signed && val > 0n ? "+" : "";
    return `${sign}$${whole}.${dec}`;
  }

  function formatUsdString(raw, signed) {
    if (raw === null || raw === undefined || raw === "") return "—";
    const text = String(raw).trim();
    if (!FIXED_DECIMAL_RE.test(text)) return text;
    return formatUsd1e8(parseFixed1e8(text), Boolean(signed));
  }

  function formatEngineRaw1e8(raw, signed) {
    if (raw === null || raw === undefined || raw === "") return "—";
    const parsed = safeBigInt(raw);
    if (parsed === null) return String(raw);
    return formatUsd1e8(parsed, Boolean(signed));
  }

  // Engine stores contract prices as millionths of a cent (10^-6 cents, e.g. 53000000 -> "53¢", 53250000 -> "53.25¢")
  function formatContractCents1e6(raw) {
    if (raw === null || raw === undefined || raw === "") return "—";
    const parsed = safeBigInt(raw);
    if (parsed === null) return `${String(raw)}¢`;
    const neg = parsed < 0n;
    const abs = neg ? -parsed : parsed;
    const whole = abs / 1000000n;
    const frac = (abs % 1000000n).toString().padStart(6, "0").replace(/0+$/, "");
    const sign = neg ? "-" : "";
    return frac ? `${sign}${whole.toString()}.${frac}¢` : `${sign}${whole.toString()}¢`;
  }

  function summarizeArenaTotals(strategies) {
    let settled = 0n;
    let pending = 0n;
    let attempts = 0;
    let fullFills = 0;
    let partialFills = 0;
    let zeroFills = 0;
    let filledMarkets = 0;
    for (const s of strategies || []) {
      settled += parseFixed1e8(String(s.settled_net_usd || "0"));
      pending += parseFixed1e8(String(s.pending_holdings_usd || "0"));
      attempts += Number(s.attempts || 0);
      fullFills += Number(s.full_fills || 0);
      partialFills += Number(s.partial_fills || 0);
      zeroFills += Number(s.zero_fills || 0);
      filledMarkets += Number(s.markets_traded || 0);
    }
    return {
      settled,
      pending,
      attempts,
      fullFills,
      partialFills,
      zeroFills,
      filledMarkets,
    };
  }

  function topSkipReason(skipMap) {
    if (!skipMap || typeof skipMap !== "object") return "None";
    let bestKey = null;
    let bestCount = 0;
    for (const [k, v] of Object.entries(skipMap)) {
      const count = Number(v || 0);
      if (count > bestCount) {
        bestCount = count;
        bestKey = k;
      }
    }
    return bestKey ? `${bestKey} (${bestCount})` : "None";
  }

  function classifySourceConnection(connection) {
    switch (connection) {
      case "open":
        return { label: "Open", state: "open" };
      case "access_refused":
        return { label: "Refused", state: "refused" };
      case "missing_configuration":
        return { label: "Missing Key", state: "warn" };
      case "connecting":
      case "reconnecting":
        return { label: "Connecting…", state: "warn" };
      default:
        return { label: "Disconnected", state: "idle" };
    }
  }

  function filterJournalMarkets(markets, filter) {
    const list = Array.isArray(markets) ? markets : [];
    if (filter === "filled") {
      return list.filter((m) => Number(m.filled_quantity || 0) > 0);
    }
    if (filter === "unfilled" || filter === "skipped") {
      return list.filter((m) => Number(m.filled_quantity || 0) === 0);
    }
    return list;
  }

  const exportedHelpers = {
    safeBigInt,
    parseFixed1e8,
    formatUsd1e8,
    formatUsdString,
    formatEngineRaw1e8,
    formatContractCents1e6,
    summarizeArenaTotals,
    topSkipReason,
    classifySourceConnection,
    filterJournalMarkets,
  };

  if (typeof globalThis !== "undefined") {
    globalThis.__mettenDashboard = exportedHelpers;
  }

  if (typeof window === "undefined" || typeof document === "undefined") {
    return;
  }

  // Runtime UI state
  const state = {
    status: null,
    catalog: [],
    recordings: [],
    selectedSlug: "",
    filter: "all",
    journalMode: "arena", // "arena" | "replay"
    journalRows: [],
    journalNextCursor: null,
    journalReplayMeta: null,
    lastArenaRenderKey: "",
    lastSelectedSignature: "",
    lastUpdatedMs: 0,
    cmdIndex: 0,
    cmdItems: [],
    polling: null,
    pollInFlight: false,
    historySeq: 0,
    historyController: null,
    loadingMore: false,
    pendingOverwrite: null,
    lastBenchmarkOutcomes: [],
  };

  const timeFormatter = new Intl.DateTimeFormat(undefined, {
    hour: "2-digit",
    minute: "2-digit",
    second: "2-digit",
  });
  const dateTimeFormatter = new Intl.DateTimeFormat(undefined, {
    month: "short",
    day: "numeric",
    hour: "2-digit",
    minute: "2-digit",
  });

  function $(id) {
    return document.getElementById(id);
  }

  function el(tag, attrs, text) {
    const node = document.createElement(tag);
    if (attrs) {
      for (const [k, v] of Object.entries(attrs)) {
        if (v !== null && v !== undefined) node.setAttribute(k, String(v));
      }
    }
    if (text !== undefined && text !== null) node.textContent = String(text);
    return node;
  }

  function scrollIntoViewRespectingMotion(node) {
    if (!node) return;
    const reduced =
      window.matchMedia && window.matchMedia("(prefers-reduced-motion: reduce)").matches;
    node.scrollIntoView({ behavior: reduced ? "auto" : "smooth", block: "start" });
  }

  function readUrlParams() {
    const params = new URLSearchParams(window.location.search);
    const slug = params.get("strategy");
    const filter = params.get("filter");
    if (slug) state.selectedSlug = slug;
    if (filter === "all" || filter === "filled" || filter === "unfilled") {
      state.filter = filter;
    } else if (filter === "skipped") {
      state.filter = "unfilled";
    }
  }

  function syncUrlParams() {
    const params = new URLSearchParams(window.location.search);
    if (state.selectedSlug) params.set("strategy", state.selectedSlug);
    else params.delete("strategy");
    if (state.filter && state.filter !== "all") params.set("filter", state.filter);
    else params.delete("filter");
    const query = params.toString();
    const nextUrl = `${window.location.pathname}${query ? "?" + query : ""}${window.location.hash}`;
    window.history.replaceState(null, "", nextUrl);
  }

  function showBanner(message, tone) {
    const banner = $("status-banner");
    const text = $("status-banner-text");
    banner.dataset.tone = tone || "info";
    text.textContent = message;
    banner.hidden = false;
  }

  function hideBanner() {
    $("status-banner").hidden = true;
  }

  function applyTheme(theme) {
    const root = document.documentElement;
    if (theme === "dark" || theme === "light") {
      root.setAttribute("data-theme", theme);
      try {
        window.localStorage.setItem("metten-theme", theme);
      } catch {}
    } else {
      root.removeAttribute("data-theme");
    }
  }

  function initTheme() {
    let saved = null;
    try {
      saved = window.localStorage.getItem("metten-theme");
    } catch {}
    if (saved === "dark" || saved === "light") applyTheme(saved);
  }

  function toggleTheme() {
    const current = document.documentElement.getAttribute("data-theme");
    const systemDark =
      window.matchMedia && window.matchMedia("(prefers-color-scheme: dark)").matches;
    const isDark = current === "dark" || (!current && systemDark);
    applyTheme(isDark ? "light" : "dark");
  }

  function updateNavActive(sectionId) {
    for (const link of document.querySelectorAll(".nav-link")) {
      if (link.dataset.section === sectionId) {
        link.setAttribute("aria-current", "location");
      } else {
        link.removeAttribute("aria-current");
      }
    }
  }

  function renderStatus(data) {
    state.status = data;
    state.lastUpdatedMs = Date.now();
    const strategies = (data.scorecard && data.scorecard.strategies) || [];
    const totals = summarizeArenaTotals(strategies);

    // Mode & runtime badges
    const isLive = data.mode === "live";
    const modeBadge = $("badge-mode");
    modeBadge.className = `badge ${isLive ? "badge--live" : "badge--paper"}`;
    $("badge-mode-text").textContent = isLive ? "Live Money" : "Paper Mode";

    const runtimeBadge = $("badge-runtime");
    if (data.runtime_state === "live_arena") {
      runtimeBadge.textContent = `Arena · ${strategies.length} ${strategies.length === 1 ? "strategy" : "strategies"}`;
      runtimeBadge.className = "badge badge--gain";
    } else {
      runtimeBadge.textContent = "Standby Mode";
      runtimeBadge.className = "badge badge--warn";
    }

    const recBadge = $("badge-recorder");
    if (data.recorder) {
      recBadge.hidden = false;
      recBadge.textContent = `Recording · ${data.recorder.frames_written} frames`;
      recBadge.className = "badge badge--paper";
    } else {
      recBadge.hidden = true;
    }

    // Controls enablement & honest disabled explanations
    const controls = data.controls || {};
    const btnPause = $("btn-pause");
    const btnResume = $("btn-resume");
    const btnStop = $("btn-stop");
    const btnSave = $("btn-save-strategy");

    btnPause.disabled = !controls.can_pause;
    btnPause.title = controls.can_pause
      ? "Pause new entries across all active strategies"
      : "Disabled in Standby Mode (start metten arena --dashboard for live controls)";

    btnResume.hidden = !controls.can_resume;
    btnResume.disabled = !controls.can_resume;

    btnStop.disabled = !controls.can_stop;
    btnStop.title = controls.can_stop
      ? "Finish active markets cleanly and exit"
      : "Disabled in Standby Mode (start metten arena --dashboard for live controls)";

    btnSave.disabled = !controls.can_save_strategy;
    const saveHint = $("save-hint");
    if (controls.can_save_strategy) {
      btnSave.title = "Save validated strategy JSON to the strategies folder";
      saveHint.textContent = "Saving checks for existing files before overwriting.";
      saveHint.dataset.tone = "";
    } else {
      const reason =
        controls.save_disabled_reason ||
        "Saving is disabled (strategies folder is read-only or METTEN_HTTP_ALLOW_SAVE is off).";
      btnSave.title = reason;
      saveHint.textContent = reason;
      saveHint.dataset.tone = "";
    }

    // KPI band
    const settledEl = $("kpi-settled");
    settledEl.textContent = formatUsd1e8(totals.settled, true);
    settledEl.dataset.sign = totals.settled > 0n ? "pos" : totals.settled < 0n ? "neg" : "zero";
    $("kpi-settled-note").textContent = `${isLive ? "Live" : "Paper"} realized P&L across closed markets`;

    $("kpi-pending").textContent = formatUsd1e8(totals.pending, false);
    $("kpi-pending-note").textContent = "Open holdings kept separate from settled P&L";

    $("kpi-fills").textContent = `${totals.filledMarkets} / ${totals.attempts}`;
    $("kpi-fills-note").textContent = `${totals.fullFills} full · ${totals.partialFills} partial · ${totals.zeroFills} zero-fill`;

    // Sources & active market strip
    const sourceList = (data.sources && data.sources.sources) || [];
    const openCount = sourceList.filter((s) => s.connection === "open").length;
    $("kpi-feeds").textContent = `${openCount} / ${sourceList.length || 4}`;

    const sourcesWrap = $("feed-sources");
    sourcesWrap.replaceChildren();
    const expected = ["kalshi", "brti", "coinbase", "kraken"];
    const byName = new Map(sourceList.map((s) => [s.source, s]));
    for (const key of expected) {
      const info = byName.get(key) || { source: key, connection: "disconnected" };
      const cls = classifySourceConnection(info.connection);
      const pill = el("span", { class: "source-pill", "data-state": cls.state });
      const name = key === "brti" ? "BRTI" : key.charAt(0).toUpperCase() + key.slice(1);
      pill.textContent = `${name}: ${cls.label}`;
      sourcesWrap.appendChild(pill);
    }

    const activeMarket =
      (data.sources && Array.isArray(data.sources.markets) && data.sources.markets[0]) || null;
    if (activeMarket && activeMarket.market_id) {
      $("active-market-ticker").textContent = activeMarket.market_id;
      $("kpi-feeds-note").textContent = activeMarket.market_id;
      const nowMs = Number(data.server_utc_ms || Date.now());
      const openMs = Number(activeMarket.open_utc_ms || 0);
      const closeMs = Number(activeMarket.close_utc_ms || openMs + 900000);
      const pct =
        closeMs > openMs
          ? Math.max(0, Math.min(100, Math.round(((nowMs - openMs) / (closeMs - openMs)) * 100)))
          : 0;
      $("window-progress").value = pct;
      const remainingSec = Math.max(0, Math.floor((closeMs - nowMs) / 1000));
      const mm = String(Math.floor(remainingSec / 60)).padStart(2, "0");
      const ss = String(remainingSec % 60).padStart(2, "0");
      $("active-market-clock").textContent = `${mm}:${ss} left`;
    } else {
      $("active-market-ticker").textContent =
        data.runtime_state === "live_arena" ? "Waiting for market open" : "Standby (no live feed)";
      $("kpi-feeds-note").textContent =
        data.runtime_state === "live_arena"
          ? "Subscribing to BTC 15m series"
          : "Use Fast Replay below or start metten arena";
      $("window-progress").value = 0;
      $("active-market-clock").textContent = "--:--";
    }

    renderArenaTableIfChanged(strategies);
    syncStrategySelector(strategies);

    // Auto-refresh live arena journal whenever the selected strategy's totals change
    if (state.journalMode === "arena" && state.selectedSlug) {
      const active = strategies.find((s) => s.slug === state.selectedSlug);
      if (active) {
        const sig = `${active.slug}|${active.markets_seen}|${active.attempts}|${active.settled_net_usd}|${active.pending_holdings_usd}|${active.control_state}`;
        if (state.lastSelectedSignature && sig !== state.lastSelectedSignature) {
          loadStrategyHistory(state.selectedSlug, null);
        }
        state.lastSelectedSignature = sig;
      }
    }

    const serverStamp = data.server_utc_ms
      ? timeFormatter.format(new Date(Number(data.server_utc_ms)))
      : timeFormatter.format(new Date(state.lastUpdatedMs));
    $("footer-updated").textContent =
      data.runtime_state === "live_arena"
        ? `Live snapshot ${serverStamp}`
        : `Standby snapshot ${serverStamp}`;
    if (data.disclaimer) {
      $("footer-disclaimer").textContent = `Metten container runtime · ${data.disclaimer}`;
    }
  }

  function renderArenaTableIfChanged(strategies) {
    const renderKey = JSON.stringify({
      selected: state.journalMode === "arena" ? state.selectedSlug : "",
      strategies,
    });
    if (renderKey === state.lastArenaRenderKey) {
      return;
    }
    state.lastArenaRenderKey = renderKey;
    renderArenaTable(strategies);
  }

  function renderArenaTable(strategies) {
    const tbody = $("arena-tbody");
    tbody.replaceChildren();
    if (!strategies.length) {
      const tr = el("tr");
      const td = el(
        "td",
        { colspan: "10", class: "empty-cell" },
        "No live or standby runs recorded yet. Use Test & Replay below to benchmark any strategy immediately."
      );
      tr.appendChild(td);
      tbody.appendChild(tr);
      return;
    }

    for (const s of strategies) {
      const tr = el("tr", {
        "data-slug": s.slug,
        "data-selected":
          state.journalMode === "arena" && s.slug === state.selectedSlug ? "true" : "false",
      });

      const tdName = el("td");
      const box = el("div", { class: "strat-cell" });
      box.appendChild(el("span", { class: "strat-name" }, s.name));
      const meta = el("div", { class: "strat-meta" });
      meta.appendChild(el("span", { translate: "no" }, s.slug));
      const stateCls =
        s.control_state === "running" || s.control_state === "collecting" || s.control_state === "active"
          ? "badge--gain"
          : s.control_state === "paused" || s.control_state === "stopping_after_market"
            ? "badge--warn"
            : s.error
              ? "badge--loss"
              : "";
      meta.appendChild(el("span", { class: `badge ${stateCls}` }, s.error ? "error" : s.control_state));
      box.appendChild(meta);
      if (s.error) {
        box.appendChild(el("span", { class: "kpi-note text-loss" }, s.error));
      }
      tdName.appendChild(box);
      tr.appendChild(tdName);

      const netVal = parseFixed1e8(String(s.settled_net_usd || "0"));
      const netCls = netVal > 0n ? "num num--pos" : netVal < 0n ? "num num--neg" : "num";
      tr.appendChild(el("td", { class: netCls }, formatUsd1e8(netVal, true)));

      tr.appendChild(el("td", { class: "num" }, formatUsdString(s.max_drawdown_usd || "0.00", false)));
      tr.appendChild(el("td", { class: "num" }, formatUsdString(s.pending_holdings_usd, false)));
      tr.appendChild(el("td", { class: "num" }, formatUsdString(s.cash_usd, false)));

      tr.appendChild(
        el(
          "td",
          { class: "num" },
          `${s.markets_traded || 0} / ${s.attempts || 0} (${s.full_fills || 0}F·${s.partial_fills || 0}P·${s.zero_fills || 0}Z)`
        )
      );

      const winText = s.win_rate_pct ? `${s.win_rate_pct}% (${s.wins}–${s.losses})` : "—";
      tr.appendChild(el("td", { class: "num" }, winText));

      tr.appendChild(el("td", { class: "num" }, formatUsdString(s.total_fees_usd, false)));
      tr.appendChild(el("td", null, topSkipReason(s.skip_reasons)));

      const tdAction = el("td");
      const btn = el("button", { type: "button", class: "btn btn--compact" }, "Inspect");
      btn.addEventListener("click", () => selectStrategy(s.slug, true));
      tdAction.appendChild(btn);
      tr.appendChild(tdAction);

      tbody.appendChild(tr);
    }
  }

  function syncStrategySelector(strategies) {
    const select = $("journal-strategy-select");
    const existingSlugs = Array.from(select.options).map((o) => o.value);
    const nextSlugs = strategies.map((s) => s.slug);
    const changed =
      existingSlugs.length !== nextSlugs.length ||
      existingSlugs.some((slug, idx) => slug !== nextSlugs[idx]);

    if (changed) {
      select.replaceChildren();
      if (!strategies.length) {
        select.appendChild(el("option", { value: "" }, "No recorded runs yet"));
      } else {
        for (const s of strategies) {
          select.appendChild(el("option", { value: s.slug }, `${s.name} (${s.slug})`));
        }
      }
    }

    if (strategies.length) {
      const valid = strategies.some((s) => s.slug === state.selectedSlug);
      if (!valid) {
        state.selectedSlug = strategies[0].slug;
        syncUrlParams();
        if (state.journalMode === "arena") {
          loadStrategyHistory(state.selectedSlug, null);
        }
      }
      select.value = state.selectedSlug;
    }
    if (state.journalMode === "arena") {
      renderSkipBar();
    }
  }

  function renderSkipBar(overrideSkipReasons) {
    const wrap = $("skip-bar");
    wrap.replaceChildren();
    let skipMap = overrideSkipReasons;
    if (!skipMap) {
      const strategies = (state.status && state.status.scorecard && state.status.scorecard.strategies) || [];
      const active = strategies.find((s) => s.slug === state.selectedSlug);
      skipMap = active && active.skip_reasons;
    }
    if (!skipMap) return;
    const entries = Object.entries(skipMap).sort((a, b) => Number(b[1]) - Number(a[1]));
    if (!entries.length) {
      wrap.appendChild(el("span", { class: "kpi-note" }, "No unfilled or skipped markets in this view."));
      return;
    }
    for (const [reason, count] of entries) {
      wrap.appendChild(el("span", { class: "skip-chip" }, `${reason}: ${count}`));
    }
  }

  async function selectStrategy(slug, scrollToJournal) {
    state.journalMode = "arena";
    state.journalReplayMeta = null;
    $("badge-journal-origin").hidden = true;
    $("btn-exit-replay").hidden = true;
    state.selectedSlug = slug;
    $("journal-strategy-select").value = slug;
    syncUrlParams();
    state.lastArenaRenderKey = "";
    if (state.status && state.status.scorecard) {
      renderArenaTableIfChanged(state.status.scorecard.strategies || []);
    }
    renderSkipBar();
    await loadStrategyHistory(slug, null);
    if (scrollToJournal) {
      scrollIntoViewRespectingMotion($("journal"));
    }
  }

  function showReplayInJournal(outcome, recordingPath, scrollToJournal) {
    state.journalMode = "replay";
    state.journalReplayMeta = { report: outcome.report, recordingPath };
    state.journalRows = Array.isArray(outcome.markets) ? outcome.markets : [];
    state.journalNextCursor = null;

    const badge = $("badge-journal-origin");
    badge.hidden = false;
    badge.textContent = `Replay · ${outcome.report.elapsed_ms} ms`;

    const hasArena =
      state.status &&
      state.status.scorecard &&
      Array.isArray(state.status.scorecard.strategies) &&
      state.status.scorecard.strategies.length > 0;
    $("btn-exit-replay").hidden = !hasArena;

    $("journal-subtitle").textContent =
      `${outcome.report.name} (${outcome.report.slug}) · Deterministic replay on ${recordingPath}`;
    renderSkipBar(outcome.report.skip_reasons || {});
    renderJournalTable();
    if (scrollToJournal) {
      scrollIntoViewRespectingMotion($("journal"));
    }
  }

  async function loadStrategyHistory(slug, beforeCursor) {
    if (!slug) return;
    if (beforeCursor && state.loadingMore) return;

    const seq = ++state.historySeq;
    if (!beforeCursor && state.historyController) {
      state.historyController.abort();
    }
    const controller = new AbortController();
    state.historyController = controller;
    if (beforeCursor) state.loadingMore = true;

    const url = beforeCursor
      ? `/api/strategies/${encodeURIComponent(slug)}/history?before=${encodeURIComponent(beforeCursor)}`
      : `/api/strategies/${encodeURIComponent(slug)}/history`;
    try {
      const res = await fetch(url, {
        headers: { Accept: "application/json" },
        signal: controller.signal,
      });
      if (!res.ok) throw new Error(`HTTP ${res.status}`);
      const data = await res.json();
      if (seq !== state.historySeq || state.journalMode !== "arena") return;

      const incoming = Array.isArray(data.markets) ? data.markets : [];
      if (beforeCursor) {
        const seen = new Set(state.journalRows.map((r) => String(r.paper_market_id)));
        for (const row of incoming) {
          if (!seen.has(String(row.paper_market_id))) {
            state.journalRows.push(row);
          }
        }
      } else {
        state.journalRows = incoming;
      }
      state.journalNextCursor = data.next_cursor || null;
      $("journal-subtitle").textContent = `${data.name} (${data.slug}) · ${String(data.mode || "paper").toUpperCase()} journal`;
      renderJournalTable();
    } catch (err) {
      if (err && err.name === "AbortError") return;
      showBanner(`Unable to load journal for ${slug}: ${err.message}`, "loss");
    } finally {
      if (beforeCursor) state.loadingMore = false;
    }
  }

  function renderJournalTable() {
    const tbody = $("journal-tbody");
    tbody.replaceChildren();
    const filtered = filterJournalMarkets(state.journalRows, state.filter);
    $("journal-count").textContent = `${filtered.length} ${filtered.length === 1 ? "market" : "markets"} shown`;
    $("btn-load-more").hidden = state.journalMode !== "arena" || !state.journalNextCursor;

    if (!filtered.length) {
      const tr = el("tr");
      tr.appendChild(
        el(
          "td",
          { colspan: "9", class: "empty-cell" },
          state.journalRows.length
            ? "No markets match this filter."
            : "No recorded markets yet. Run Fast Replay below to inspect any strategy immediately."
        )
      );
      tbody.appendChild(tr);
      return;
    }

    for (const row of filtered) {
      const tr = el("tr");
      tr.appendChild(el("td", { translate: "no", class: "mono-cell" }, row.source_market_id));

      const openedMs = Number(row.open_utc_ms || 0);
      tr.appendChild(el("td", null, openedMs > 0 ? dateTimeFormatter.format(new Date(openedMs)) : "—"));

      const outcomeText = row.risk_block ? `${row.reason} (${row.risk_block})` : row.reason;
      tr.appendChild(el("td", null, outcomeText));

      tr.appendChild(el("td", { class: "side-cell" }, row.side || "—"));
      tr.appendChild(el("td", { class: "num" }, formatContractCents1e6(row.price)));

      const attemptLabel = row.attempt_state
        ? `${row.attempt_state} (${row.attempt_count || "0"})`
        : row.attempt_count || "0";
      tr.appendChild(el("td", { class: "num" }, attemptLabel));

      tr.appendChild(el("td", { class: "num" }, row.filled_quantity || "0"));
      tr.appendChild(el("td", { class: "num" }, formatEngineRaw1e8(row.fee, false)));

      const netBig = safeBigInt(row.settled_net);
      const netCls =
        netBig === null ? "num" : netBig > 0n ? "num num--pos" : netBig < 0n ? "num num--neg" : "num";
      tr.appendChild(el("td", { class: netCls }, formatEngineRaw1e8(row.settled_net, true)));

      tbody.appendChild(tr);
    }
  }

  async function pollStatus() {
    if (state.pollInFlight) return;
    state.pollInFlight = true;
    try {
      const res = await fetch("/api/status", { headers: { Accept: "application/json" } });
      if (!res.ok) throw new Error(`HTTP ${res.status}`);
      const data = await res.json();
      try {
        renderStatus(data);
      } catch (renderErr) {
        showBanner(`Dashboard display error: ${renderErr.message}`, "warn");
      }
    } catch (err) {
      $("badge-runtime").textContent = "Offline";
      $("badge-runtime").className = "badge badge--loss";
      $("footer-updated").textContent = `Connection lost: ${err.message}`;
    } finally {
      state.pollInFlight = false;
    }
  }

  async function loadRecordings() {
    try {
      const res = await fetch("/api/recordings", { headers: { Accept: "application/json" } });
      if (!res.ok) return;
      const data = await res.json();
      state.recordings = data.recordings || [];
      const select = $("inspector-recording");
      const current = select.value;
      select.replaceChildren();
      for (const rec of state.recordings) {
        select.appendChild(el("option", { value: rec.id }, rec.label));
      }
      if (current && state.recordings.some((r) => r.id === current)) {
        select.value = current;
      }
    } catch {}
  }

  async function loadCatalog() {
    try {
      const res = await fetch("/api/strategies", { headers: { Accept: "application/json" } });
      if (!res.ok) return;
      const data = await res.json();
      state.catalog = data.strategies || [];
      const preset = $("inspector-preset");
      preset.replaceChildren();
      preset.appendChild(el("option", { value: "" }, "Choose a strategy…"));
      for (const s of state.catalog) {
        preset.appendChild(el("option", { value: s.slug }, `${s.name} (${s.slug})`));
      }
      if (state.catalog.length && !$("inspector-json").value.trim()) {
        // Prefer reversal-2tick if shipped in catalog so authors see the reversal example first.
        const preferred =
          state.catalog.find((s) => s.slug === "reversal-2tick") || state.catalog[0];
        $("inspector-json").value = preferred.json;
        preset.value = preferred.slug;
        validateStrategyJson();
      }
    } catch {}
  }

  function markValidationStale() {
    const statusChip = $("readout-status");
    if (statusChip.textContent === "200 Valid" || statusChip.textContent.includes("Invalid")) {
      statusChip.textContent = "Edited";
      statusChip.className = "badge badge--warn";
      const help = $("inspector-help");
      help.dataset.tone = "warn";
      help.textContent = "Strategy edited. Validate or run Fast Replay to check your changes.";
    }
  }

  async function validateStrategyJson() {
    const editor = $("inspector-json");
    const help = $("inspector-help");
    const statusChip = $("readout-status");
    const body = $("readout-body");
    const btn = $("btn-validate");
    const raw = editor.value.trim();
    if (!raw) {
      editor.setAttribute("aria-invalid", "true");
      help.dataset.tone = "error";
      help.textContent = "Strategy JSON is empty. Choose a preset or paste a format-2 strategy first.";
      return false;
    }

    btn.disabled = true;
    btn.querySelector("span").textContent = "Validating…";
    statusChip.textContent = "Checking…";
    statusChip.className = "badge";

    try {
      const res = await fetch("/api/strategies/validate", {
        method: "POST",
        headers: { "Content-Type": "application/json", Accept: "application/json" },
        body: JSON.stringify({ json: raw }),
      });
      const data = await res.json();
      body.replaceChildren();

      if (res.ok && data.valid) {
        editor.removeAttribute("aria-invalid");
        help.dataset.tone = "ok";
        help.textContent = `Valid format-2 strategy (“${data.name}”). Ready for Fast Replay.`;
        statusChip.textContent = "200 Valid";
        statusChip.className = "badge badge--gain";

        body.appendChild(el("h3", { class: "readout-title" }, data.name));
        const meta = el("div", { class: "readout-meta" });
        meta.appendChild(el("span", { class: "badge" }, `Profile: ${data.support_profile}`));
        meta.appendChild(el("span", { class: "badge" }, `Memory: ${data.planned_bytes} B`));
        for (const src of data.sources || []) {
          meta.appendChild(el("span", { class: "badge", translate: "no" }, src));
        }
        body.appendChild(meta);

        const lines = Array.isArray(data.explanation)
          ? data.explanation
          : String(data.explanation || "")
              .split(/\r?\n/)
              .map((line) => line.trim())
              .filter(Boolean);
        const list = el("ol", { class: "readout-list" });
        for (const line of lines) {
          list.appendChild(el("li", null, line));
        }
        body.appendChild(list);
        return true;
      } else {
        editor.setAttribute("aria-invalid", "true");
        help.dataset.tone = "error";
        help.textContent = "Validation failed. Fix the rule errors shown on the right.";
        statusChip.textContent = `${res.status} Invalid`;
        statusChip.className = "badge badge--loss";

        body.appendChild(el("h3", { class: "readout-title" }, "Strategy Rejected"));
        const ul = el("ul", { class: "readout-errors" });
        const errors = data.errors || [
          { path: "$", code: "invalid", message: data.error || "Invalid JSON" },
        ];
        for (const err of errors) {
          ul.appendChild(
            el(
              "li",
              { class: "readout-error-item" },
              `${err.path || "$"} [${err.code || "error"}]: ${err.message}`
            )
          );
        }
        body.appendChild(ul);
        return false;
      }
    } catch (err) {
      editor.setAttribute("aria-invalid", "true");
      help.dataset.tone = "error";
      help.textContent = `Validation request failed: ${err.message}`;
      statusChip.textContent = "Error";
      statusChip.className = "badge badge--loss";
      return false;
    } finally {
      btn.disabled = false;
      btn.querySelector("span").textContent = "Validate Rules";
    }
  }

  function renderSingleReplayOutcome(outcome, recording, disclaimer) {
    const r = outcome.report;
    const statusChip = $("replay-status");
    const body = $("replay-body");
    body.replaceChildren();

    if (r.error) {
      statusChip.textContent = "Error";
      statusChip.className = "badge badge--loss";
      body.appendChild(el("h3", { class: "readout-title" }, r.name));
      body.appendChild(el("div", { class: "readout-error-item" }, r.error));
      return;
    }

    statusChip.textContent = `${r.elapsed_ms} ms · ${recording.frames_loaded} frames`;
    statusChip.className = "badge badge--gain";

    body.appendChild(el("h3", { class: "readout-title" }, r.name));

    const netVal = parseFixed1e8(String(r.settled_net_usd || "0"));
    const grid = el("div", { class: "replay-grid" });
    const addMetric = (label, value, sign) => {
      const cell = el("div", { class: "replay-metric" });
      cell.appendChild(el("span", { class: "replay-metric-label" }, label));
      const attrs = { class: "replay-metric-value" };
      if (sign) attrs["data-sign"] = sign;
      cell.appendChild(el("span", attrs, value));
      grid.appendChild(cell);
    };

    addMetric(
      "Settled Net",
      formatUsd1e8(netVal, true),
      netVal > 0n ? "pos" : netVal < 0n ? "neg" : ""
    );
    addMetric("Max Drawdown", formatUsdString(r.max_drawdown_usd, false));
    addMetric("Ending Cash", formatUsdString(r.ending_cash_usd, false));
    addMetric("Filled / Attempts", `${r.markets_traded} / ${r.attempts}`);
    addMetric(
      "Win Rate",
      r.win_rate_pct ? `${r.win_rate_pct}% (${r.wins}–${r.losses})` : "—"
    );
    addMetric("Fees Paid", formatUsdString(r.total_fees_usd, false));
    body.appendChild(grid);

    const meta = el("div", { class: "readout-meta" });
    meta.appendChild(el("span", { class: "badge" }, `${r.markets_seen} markets seen`));
    meta.appendChild(
      el("span", { class: "badge" }, `${r.full_fills}F · ${r.partial_fills}P · ${r.zero_fills}Z`)
    );
    if (Number(r.unsettled_markets || 0) > 0) {
      meta.appendChild(
        el(
          "span",
          { class: "badge badge--warn" },
          `${r.unsettled_markets} unsettled (recording lacked results)`
        )
      );
    }
    for (const [reason, count] of Object.entries(r.skip_reasons || {})) {
      meta.appendChild(el("span", { class: "badge" }, `${reason}: ${count}`));
    }
    body.appendChild(meta);

    const actions = el("div", { class: "section-actions" });
    const jumpBtn = el("button", { type: "button", class: "btn btn--compact btn--primary" }, "Inspect Trades in Market Journal");
    jumpBtn.addEventListener("click", () => showReplayInJournal(outcome, recording.path, true));
    actions.appendChild(jumpBtn);
    body.appendChild(actions);

    body.appendChild(
      el(
        "p",
        { class: "replay-disclaimer" },
        disclaimer || "Deterministic replay never proves live exchange fills."
      )
    );
  }

  function renderBenchmarkResults(data) {
    const statusChip = $("replay-status");
    const body = $("replay-body");
    body.replaceChildren();

    const list = data.results || [];
    state.lastBenchmarkOutcomes = list;
    statusChip.textContent = `${list.length} strategies · ${data.total_elapsed_ms} ms`;
    statusChip.className = "badge badge--gain";

    body.appendChild(
      el("h3", { class: "readout-title" }, `Benchmark Ranking (${data.recording.frames_loaded} frames)`)
    );

    const wrap = el("div", { class: "replay-bench-wrap" });
    const table = el("table", { class: "replay-bench-table" });
    const thead = el("thead");
    const hrow = el("tr");
    for (const [label, cls] of [
      ["Strategy", ""],
      ["Net", "num"],
      ["DD", "num"],
      ["W–L", "num"],
      ["", "num"],
    ]) {
      hrow.appendChild(el("th", cls ? { class: cls } : null, label));
    }
    thead.appendChild(hrow);
    table.appendChild(thead);

    const tbody = el("tbody");
    for (const outcome of list) {
      const r = outcome.report;
      const tr = el("tr");
      const nameTd = el("td", { class: "bench-strat-cell" });
      nameTd.appendChild(el("span", { class: "bench-slug", translate: "no" }, r.slug));
      nameTd.appendChild(el("span", { class: "bench-sub" }, `${r.markets_traded}/${r.attempts} filled · ${r.elapsed_ms} ms`));
      tr.appendChild(nameTd);
      const netVal = parseFixed1e8(String(r.settled_net_usd || "0"));
      const netCls = netVal > 0n ? "num num--pos" : netVal < 0n ? "num num--neg" : "num";
      tr.appendChild(el("td", { class: netCls }, formatUsd1e8(netVal, true)));
      tr.appendChild(el("td", { class: "num" }, formatUsdString(r.max_drawdown_usd, false)));
      tr.appendChild(
        el("td", { class: "num" }, r.win_rate_pct ? `${r.wins}–${r.losses} (${r.win_rate_pct}%)` : "—")
      );
      const tdBtn = el("td", { class: "num" });
      const btn = el("button", { type: "button", class: "btn btn--compact" }, "Trades");
      btn.addEventListener("click", () => showReplayInJournal(outcome, data.recording.path, true));
      tdBtn.appendChild(btn);
      tr.appendChild(tdBtn);
      tbody.appendChild(tr);
    }
    table.appendChild(tbody);
    wrap.appendChild(table);
    body.appendChild(wrap);

    body.appendChild(
      el(
        "p",
        { class: "replay-disclaimer" },
        data.disclaimer || "Deterministic replay never proves live exchange fills."
      )
    );
  }

  async function runFastReplay() {
    const raw = $("inspector-json").value.trim();
    const recording = $("inspector-recording").value || "sample:btc15m-reversal";
    const presetSlug = $("inspector-preset").value || $("inspector-slug").value.trim() || "custom";
    const btn = $("btn-replay");
    const statusChip = $("replay-status");
    const help = $("inspector-help");

    if (!raw) {
      help.dataset.tone = "error";
      help.textContent = "Paste or select a strategy JSON before running Fast Replay.";
      return;
    }

    btn.disabled = true;
    btn.querySelector("span").textContent = "Replaying…";
    statusChip.textContent = "Running…";
    statusChip.className = "badge badge--paper";

    try {
      const res = await fetch("/api/strategies/replay", {
        method: "POST",
        headers: { "Content-Type": "application/json", Accept: "application/json" },
        body: JSON.stringify({ slug: presetSlug, json: raw, recording }),
      });
      const data = await res.json();
      if (!res.ok) {
        statusChip.textContent = `${res.status} Failed`;
        statusChip.className = "badge badge--loss";
        const body = $("replay-body");
        body.replaceChildren();
        body.appendChild(el("h3", { class: "readout-title" }, "Replay Failed"));
        body.appendChild(
          el("div", { class: "readout-error-item" }, data.error || `HTTP ${res.status}`)
        );
        if (data.errors) {
          validateStrategyJson();
        }
        return;
      }

      renderSingleReplayOutcome(data.result, data.recording, data.disclaimer);
      showReplayInJournal(data.result, data.recording.path, false);
      help.dataset.tone = "ok";
      help.textContent = `Replay completed in ${data.total_elapsed_ms} ms (${data.result.report.markets_traded} markets filled). Trades loaded into Market Journal above.`;
    } catch (err) {
      statusChip.textContent = "Error";
      statusChip.className = "badge badge--loss";
      showBanner(`Fast Replay failed: ${err.message}`, "loss");
    } finally {
      btn.disabled = false;
      btn.querySelector("span").textContent = "Run Fast Replay";
    }
  }

  async function runBenchmarkAll() {
    const recording = $("inspector-recording").value || "sample:btc15m-reversal";
    const btn = $("btn-benchmark-all");
    const statusChip = $("replay-status");

    btn.disabled = true;
    btn.querySelector("span").textContent = "Benchmarking…";
    statusChip.textContent = "Running…";
    statusChip.className = "badge badge--paper";

    try {
      const res = await fetch("/api/strategies/replay", {
        method: "POST",
        headers: { "Content-Type": "application/json", Accept: "application/json" },
        body: JSON.stringify({ all: true, recording }),
      });
      const data = await res.json();
      if (!res.ok) {
        statusChip.textContent = `${res.status} Failed`;
        statusChip.className = "badge badge--loss";
        showBanner(data.error || `Benchmark failed (HTTP ${res.status})`, "loss");
        return;
      }
      renderBenchmarkResults(data);
      if (data.results && data.results.length) {
        showReplayInJournal(data.results[0], data.recording.path, false);
      }
    } catch (err) {
      statusChip.textContent = "Error";
      statusChip.className = "badge badge--loss";
      showBanner(`Benchmark failed: ${err.message}`, "loss");
    } finally {
      btn.disabled = false;
      btn.querySelector("span").textContent = "Benchmark All";
    }
  }

  async function saveStrategyJson(overwriteConfirmed) {
    const slug = $("inspector-slug").value.trim();
    const raw = $("inspector-json").value.trim();
    const help = $("inspector-help");
    if (!slug) {
      $("inspector-slug").setAttribute("aria-invalid", "true");
      help.dataset.tone = "error";
      help.textContent = "Enter a lowercase filename slug (e.g. my-reversal-v2) before saving.";
      $("inspector-slug").focus();
      return;
    }
    $("inspector-slug").removeAttribute("aria-invalid");
    const btn = $("btn-save-strategy");
    btn.disabled = true;
    btn.querySelector("span").textContent = "Saving…";
    try {
      const res = await fetch("/api/strategies/save", {
        method: "POST",
        headers: { "Content-Type": "application/json", Accept: "application/json" },
        body: JSON.stringify({ slug, json: raw, overwrite: Boolean(overwriteConfirmed) }),
      });
      const data = await res.json();
      if (res.status === 409 && data.exists && !overwriteConfirmed) {
        state.pendingOverwrite = slug;
        $("overwrite-dialog-message").textContent =
          `Strategy "${slug}.json" already exists in the strategies folder. Overwrite it with the editor contents?`;
        $("overwrite-dialog").showModal();
        return;
      }
      if (res.ok) {
        help.dataset.tone = "ok";
        help.textContent = `Saved ${data.slug}.json. Restart the arena container to include it in live runs (or test immediately with Fast Replay).`;
        showBanner(`Saved validated strategy "${data.name}" as ${data.slug}.json.`, "gain");
        loadCatalog();
      } else {
        help.dataset.tone = "error";
        help.textContent = data.error || `Save refused (HTTP ${res.status}).`;
      }
    } catch (err) {
      help.dataset.tone = "error";
      help.textContent = `Save request failed: ${err.message}`;
    } finally {
      btn.disabled = !(state.status && state.status.controls && state.status.controls.can_save_strategy);
      btn.querySelector("span").textContent = "Save to Folder";
    }
  }

  async function sendControl(endpoint, label) {
    try {
      const res = await fetch(endpoint, {
        method: "POST",
        headers: { "Content-Type": "application/json", Accept: "application/json" },
        body: "{}",
      });
      const data = await res.json();
      if (!res.ok) {
        showBanner(`${label} refused: ${data.error || `HTTP ${res.status}`}`, "loss");
        return;
      }
      showBanner(`${label} applied to active strategies.`, "warn");
      await pollStatus();
    } catch (err) {
      showBanner(`${label} failed: ${err.message}`, "loss");
    }
  }

  // Command palette (⌘K / Ctrl+K)
  function buildCommands() {
    const cmds = [
      { label: "Run Fast Replay on Current Strategy", hint: "Replay", run: () => runFastReplay() },
      { label: "Benchmark All Strategies Side-by-Side", hint: "Replay", run: () => runBenchmarkAll() },
      { label: "Jump to Leaderboard", hint: "#arena", run: () => scrollIntoViewRespectingMotion($("arena")) },
      { label: "Jump to Market Journal", hint: "#journal", run: () => scrollIntoViewRespectingMotion($("journal")) },
      { label: "Jump to Test & Replay", hint: "#inspector", run: () => scrollIntoViewRespectingMotion($("inspector")) },
      { label: "Refresh Status Now", hint: "API", run: () => pollStatus() },
      { label: "Toggle Light / Dark Theme", hint: "Theme", run: () => toggleTheme() },
      { label: "Validate Strategy Rules", hint: "Inspector", run: () => validateStrategyJson() },
    ];
    const strategies = (state.status && state.status.scorecard && state.status.scorecard.strategies) || [];
    for (const s of strategies) {
      cmds.push({
        label: `Inspect Strategy: ${s.name}`,
        hint: s.slug,
        run: () => selectStrategy(s.slug, true),
      });
    }
    const controls = (state.status && state.status.controls) || {};
    if (controls.can_resume) {
      cmds.push({
        label: "Resume Paused Strategies",
        hint: "Control",
        run: () => sendControl("/api/control/resume", "Resume"),
      });
    }
    if (controls.can_pause) {
      cmds.push({
        label: "Pause All Active Strategies",
        hint: "Control",
        run: () => sendControl("/api/control/pause", "Pause All"),
      });
    }
    if (controls.can_stop) {
      cmds.push({
        label: "Stop Arena After Current Market",
        hint: "Control",
        run: () => $("stop-dialog").showModal(),
      });
    }
    return cmds;
  }

  function updateCmdSelection() {
    const options = $("cmd-list").querySelectorAll("li.cmd-option");
    let activeId = "";
    options.forEach((li, idx) => {
      const selected = idx === state.cmdIndex;
      li.setAttribute("aria-selected", selected ? "true" : "false");
      if (selected) {
        activeId = li.id;
        li.scrollIntoView({ block: "nearest" });
      }
    });
    if (activeId) {
      $("cmd-input").setAttribute("aria-activedescendant", activeId);
    } else {
      $("cmd-input").removeAttribute("aria-activedescendant");
    }
  }

  function renderCmdList(query) {
    const q = (query || "").trim().toLowerCase();
    state.cmdItems = buildCommands().filter(
      (c) => !q || c.label.toLowerCase().includes(q) || c.hint.toLowerCase().includes(q)
    );
    state.cmdIndex = Math.min(state.cmdIndex, Math.max(0, state.cmdItems.length - 1));
    const list = $("cmd-list");
    list.replaceChildren();
    if (!state.cmdItems.length) {
      list.appendChild(el("li", { class: "empty-cell" }, "No matching commands."));
      $("cmd-input").removeAttribute("aria-activedescendant");
      return;
    }
    state.cmdItems.forEach((item, idx) => {
      const li = el("li", {
        id: `cmd-opt-${idx}`,
        class: "cmd-option",
        role: "option",
        "aria-selected": idx === state.cmdIndex ? "true" : "false",
      });
      const btn = el("button", { type: "button", class: "cmd-item", tabindex: "-1" });
      btn.appendChild(el("span", null, item.label));
      btn.appendChild(el("span", { class: "cmd-hint" }, item.hint));
      btn.addEventListener("click", () => {
        $("cmd-dialog").close();
        item.run();
      });
      li.appendChild(btn);
      list.appendChild(li);
    });
    updateCmdSelection();
  }

  function openCmdPalette() {
    const dlg = $("cmd-dialog");
    const input = $("cmd-input");
    input.value = "";
    state.cmdIndex = 0;
    renderCmdList("");
    dlg.showModal();
    input.focus();
  }

  function bindEvents() {
    $("btn-theme").addEventListener("click", toggleTheme);
    $("btn-refresh").addEventListener("click", () => {
      pollStatus();
      if (state.journalMode === "arena" && state.selectedSlug) {
        loadStrategyHistory(state.selectedSlug, null);
      }
    });
    $("btn-dismiss-banner").addEventListener("click", hideBanner);

    for (const link of document.querySelectorAll(".nav-link")) {
      link.addEventListener("click", () => {
        if (link.dataset.section) updateNavActive(link.dataset.section);
      });
    }

    $("btn-pause").addEventListener("click", () => sendControl("/api/control/pause", "Pause All"));
    $("btn-resume").addEventListener("click", () => sendControl("/api/control/resume", "Resume"));
    $("btn-stop").addEventListener("click", () => $("stop-dialog").showModal());
    $("btn-stop-cancel").addEventListener("click", () => $("stop-dialog").close());
    $("btn-stop-confirm").addEventListener("click", () => {
      $("stop-dialog").close();
      sendControl("/api/control/stop", "Stop After Market");
    });

    $("btn-overwrite-cancel").addEventListener("click", () => {
      state.pendingOverwrite = null;
      $("overwrite-dialog").close();
    });
    $("btn-overwrite-confirm").addEventListener("click", () => {
      $("overwrite-dialog").close();
      if (state.pendingOverwrite) {
        state.pendingOverwrite = null;
        saveStrategyJson(true);
      }
    });

    for (const id of ["cmd-dialog", "stop-dialog", "overwrite-dialog"]) {
      const dlg = $(id);
      dlg.addEventListener("click", (e) => {
        if (e.target === dlg) dlg.close();
      });
    }

    $("btn-cmd").addEventListener("click", openCmdPalette);
    $("cmd-input").addEventListener("input", (e) => {
      state.cmdIndex = 0;
      renderCmdList(e.target.value);
    });
    $("cmd-input").addEventListener("keydown", (e) => {
      if (e.isComposing || !state.cmdItems.length) return;
      if (e.key === "ArrowDown") {
        e.preventDefault();
        state.cmdIndex = (state.cmdIndex + 1) % state.cmdItems.length;
        updateCmdSelection();
      } else if (e.key === "ArrowUp") {
        e.preventDefault();
        state.cmdIndex = (state.cmdIndex - 1 + state.cmdItems.length) % state.cmdItems.length;
        updateCmdSelection();
      } else if (e.key === "Enter") {
        e.preventDefault();
        const chosen = state.cmdItems[state.cmdIndex];
        $("cmd-dialog").close();
        if (chosen) chosen.run();
      }
    });

    document.addEventListener("keydown", (e) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "k") {
        e.preventDefault();
        if ($("cmd-dialog").open) $("cmd-dialog").close();
        else openCmdPalette();
      }
    });

    $("journal-strategy-select").addEventListener("change", (e) => {
      if (e.target.value) selectStrategy(e.target.value, false);
    });

    $("btn-exit-replay").addEventListener("click", () => {
      if (state.selectedSlug) {
        selectStrategy(state.selectedSlug, false);
      }
    });

    for (const btn of document.querySelectorAll(".filter-btn")) {
      btn.addEventListener("click", () => {
        state.filter = btn.dataset.filter || "all";
        for (const b of document.querySelectorAll(".filter-btn")) {
          b.setAttribute("aria-pressed", b === btn ? "true" : "false");
        }
        syncUrlParams();
        renderJournalTable();
      });
    }

    $("btn-load-more").addEventListener("click", () => {
      if (state.journalMode === "arena" && state.selectedSlug && state.journalNextCursor) {
        loadStrategyHistory(state.selectedSlug, state.journalNextCursor);
      }
    });

    $("inspector-preset").addEventListener("change", (e) => {
      const found = state.catalog.find((s) => s.slug === e.target.value);
      if (found) {
        $("inspector-json").value = found.json;
        // Leave save slug blank when loading an existing preset to prevent accidental overwrites.
        $("inspector-slug").value = "";
        validateStrategyJson();
      }
    });

    $("inspector-json").addEventListener("input", () => {
      markValidationStale();
    });

    $("inspector-file").addEventListener("change", async (e) => {
      const file = e.target.files && e.target.files[0];
      e.target.value = "";
      if (!file) return;
      try {
        const text = await file.text();
        $("inspector-json").value = text;
        const stem = file.name
          .replace(/\.json$/i, "")
          .toLowerCase()
          .replace(/[^a-z0-9-]+/g, "-")
          .replace(/^-+|-+$/g, "");
        if (stem) $("inspector-slug").value = stem.slice(0, 48);
        validateStrategyJson();
      } catch (err) {
        showBanner(`Could not read uploaded file: ${err.message}`, "loss");
      }
    });

    $("btn-replay").addEventListener("click", runFastReplay);
    $("btn-benchmark-all").addEventListener("click", runBenchmarkAll);
    $("btn-validate").addEventListener("click", validateStrategyJson);
    $("btn-save-strategy").addEventListener("click", () => saveStrategyJson(false));

    document.addEventListener("visibilitychange", () => {
      if (!document.hidden) pollStatus();
    });
  }

  function start() {
    initTheme();
    readUrlParams();
    for (const b of document.querySelectorAll(".filter-btn")) {
      b.setAttribute("aria-pressed", b.dataset.filter === state.filter ? "true" : "false");
    }
    bindEvents();
    pollStatus();
    loadCatalog();
    loadRecordings();
    state.polling = window.setInterval(() => {
      if (!document.hidden) pollStatus();
    }, 2000);
  }

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", start);
  } else {
    start();
  }
})();
