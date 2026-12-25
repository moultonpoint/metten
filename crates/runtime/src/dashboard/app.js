(function () {
  "use strict";

  // Pure fixed-point decimal helpers (10^-8 USD strings from Rust, zero float rounding)
  function parseFixed1e8(text) {
    if (typeof text !== "string" || !text.trim()) return 0n;
    const raw = text.trim();
    const neg = raw.startsWith("-");
    const clean = neg ? raw.slice(1) : raw;
    const parts = clean.split(".");
    const whole = BigInt(parts[0] || "0");
    const fracStr = (parts[1] || "").padEnd(8, "0").slice(0, 8);
    const frac = BigInt(fracStr || "0");
    const val = whole * 100000000n + frac;
    return neg ? -val : val;
  }

  function formatUsd1e8(val, signed) {
    const neg = val < 0n;
    const abs = neg ? -val : val;
    const whole = abs / 100000000n;
    const frac = (abs % 100000000n).toString().padStart(8, "0");
    const trimmed = frac.replace(/0+$/, "");
    const dec = trimmed.length <= 2 ? frac.slice(0, 2) : trimmed;
    const sign = neg ? "-" : signed && val > 0n ? "+" : "";
    return `${sign}$${whole.toString()}.${dec}`;
  }

  function formatUsdString(raw, signed) {
    if (raw === null || raw === undefined || raw === "") return "—";
    return formatUsd1e8(parseFixed1e8(String(raw)), Boolean(signed));
  }

  function formatEngineRaw1e8(raw, signed) {
    if (raw === null || raw === undefined || raw === "") return "—";
    try {
      return formatUsd1e8(BigInt(String(raw)), Boolean(signed));
    } catch {
      return String(raw);
    }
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
      settled += parseFixed1e8(s.settled_net_usd || "0");
      pending += parseFixed1e8(s.pending_holdings_usd || "0");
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
    if (filter === "skipped") {
      return list.filter((m) => Number(m.filled_quantity || 0) === 0);
    }
    return list;
  }

  const exportedHelpers = {
    parseFixed1e8,
    formatUsd1e8,
    formatUsdString,
    formatEngineRaw1e8,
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
    selectedSlug: "",
    filter: "all",
    journalRows: [],
    journalNextCursor: null,
    lastUpdatedMs: 0,
    cmdIndex: 0,
    cmdItems: [],
    polling: null,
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

  function readUrlParams() {
    const params = new URLSearchParams(window.location.search);
    const slug = params.get("strategy");
    const filter = params.get("filter");
    if (slug) state.selectedSlug = slug;
    if (filter === "all" || filter === "filled" || filter === "skipped") {
      state.filter = filter;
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
    const isDark =
      theme === "dark" ||
      (!theme && window.matchMedia && window.matchMedia("(prefers-color-scheme: dark)").matches);
    const meta = $("theme-color-meta");
    if (meta) meta.setAttribute("content", isDark ? "#13151b" : "#f8fafc");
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

    // Controls enablement
    const controls = data.controls || {};
    $("btn-pause").disabled = !controls.can_pause;
    $("btn-stop").disabled = !controls.can_stop;
    $("btn-save-strategy").disabled = !controls.can_save_strategy;

    // KPI band
    const settledEl = $("kpi-settled");
    settledEl.textContent = formatUsd1e8(totals.settled, true);
    settledEl.dataset.sign = totals.settled > 0n ? "pos" : totals.settled < 0n ? "neg" : "zero";
    $("kpi-settled-note").textContent = `${isLive ? "Live" : "Paper"} realized P&L across closed markets`;

    $("kpi-pending").textContent = formatUsd1e8(totals.pending, false);
    $("kpi-pending-note").textContent = "Unsettled exposure (kept separate from settled P&L)";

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
          : "Run metten arena --dashboard for live feeds";
      $("window-progress").value = 0;
      $("active-market-clock").textContent = "--:--";
    }

    renderArenaTable(strategies);
    syncStrategySelector(strategies);

    $("footer-updated").textContent = `Updated ${timeFormatter.format(new Date(state.lastUpdatedMs))}`;
    if (data.disclaimer) {
      $("footer-disclaimer").textContent = `Metten container runtime · ${data.disclaimer}`;
    }
  }

  function renderArenaTable(strategies) {
    const tbody = $("arena-tbody");
    tbody.replaceChildren();
    if (!strategies.length) {
      const tr = el("tr");
      const td = el(
        "td",
        { colspan: "9", class: "empty-cell" },
        "No strategy workspaces recorded yet. Start metten arena or validate a strategy below."
      );
      tr.appendChild(td);
      tbody.appendChild(tr);
      return;
    }

    for (const s of strategies) {
      const tr = el("tr", {
        "data-slug": s.slug,
        "data-selected": s.slug === state.selectedSlug ? "true" : "false",
      });

      // Strategy cell
      const tdName = el("td");
      const box = el("div", { class: "strat-cell" });
      box.appendChild(el("span", { class: "strat-name" }, s.name));
      const meta = el("div", { class: "strat-meta" });
      meta.appendChild(el("span", { translate: "no" }, s.slug));
      const stateCls =
        s.control_state === "running" || s.control_state === "collecting"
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

      // Settled P&L
      const netVal = parseFixed1e8(s.settled_net_usd || "0");
      const netCls = netVal > 0n ? "num num--pos" : netVal < 0n ? "num num--neg" : "num";
      tr.appendChild(el("td", { class: netCls }, formatUsd1e8(netVal, true)));

      // Pending exposure
      tr.appendChild(el("td", { class: "num" }, formatUsdString(s.pending_holdings_usd, false)));

      // Cash
      tr.appendChild(el("td", { class: "num" }, formatUsdString(s.cash_usd, false)));

      // Confirmed Fills / Attempts
      tr.appendChild(
        el(
          "td",
          { class: "num" },
          `${s.markets_traded || 0} / ${s.attempts || 0} (${s.full_fills || 0}F·${s.partial_fills || 0}P·${s.zero_fills || 0}Z)`
        )
      );

      // Win rate
      const winText = s.win_rate_pct ? `${s.win_rate_pct}% (${s.wins}–${s.losses})` : "—";
      tr.appendChild(el("td", { class: "num" }, winText));

      // Fees
      tr.appendChild(el("td", { class: "num" }, formatUsdString(s.total_fees_usd, false)));

      // Top skip reason
      tr.appendChild(el("td", null, topSkipReason(s.skip_reasons)));

      // Inspect button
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
        select.appendChild(el("option", { value: "" }, "No strategies loaded"));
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
        loadStrategyHistory(state.selectedSlug, null);
      }
      select.value = state.selectedSlug;
    }
    renderSkipBar();
  }

  function renderSkipBar() {
    const wrap = $("skip-bar");
    wrap.replaceChildren();
    const strategies = (state.status && state.status.scorecard && state.status.scorecard.strategies) || [];
    const active = strategies.find((s) => s.slug === state.selectedSlug);
    if (!active || !active.skip_reasons) return;
    const entries = Object.entries(active.skip_reasons).sort((a, b) => Number(b[1]) - Number(a[1]));
    if (!entries.length) {
      wrap.appendChild(el("span", { class: "kpi-note" }, "No skipped markets recorded for this strategy."));
      return;
    }
    for (const [reason, count] of entries) {
      wrap.appendChild(el("span", { class: "skip-chip" }, `${reason}: ${count}`));
    }
  }

  async function selectStrategy(slug, scrollToJournal) {
    state.selectedSlug = slug;
    $("journal-strategy-select").value = slug;
    syncUrlParams();
    if (state.status && state.status.scorecard) {
      renderArenaTable(state.status.scorecard.strategies || []);
    }
    renderSkipBar();
    await loadStrategyHistory(slug, null);
    if (scrollToJournal) {
      $("journal").scrollIntoView({ behavior: "smooth", block: "start" });
    }
  }

  async function loadStrategyHistory(slug, beforeCursor) {
    if (!slug) return;
    const url = beforeCursor
      ? `/api/strategies/${encodeURIComponent(slug)}/history?before=${encodeURIComponent(beforeCursor)}`
      : `/api/strategies/${encodeURIComponent(slug)}/history`;
    try {
      const res = await fetch(url, { headers: { Accept: "application/json" } });
      if (!res.ok) throw new Error(`HTTP ${res.status}`);
      const data = await res.json();
      if (beforeCursor) {
        state.journalRows = state.journalRows.concat(data.markets || []);
      } else {
        state.journalRows = data.markets || [];
      }
      state.journalNextCursor = data.next_cursor || null;
      $("journal-subtitle").textContent = `${data.name} (${data.slug}) · ${data.mode.toUpperCase()} journal`;
      renderJournalTable();
    } catch (err) {
      showBanner(`Unable to load journal for ${slug}: ${err.message}`, "loss");
    }
  }

  function renderJournalTable() {
    const tbody = $("journal-tbody");
    tbody.replaceChildren();
    const filtered = filterJournalMarkets(state.journalRows, state.filter);
    $("journal-count").textContent = `${filtered.length} ${filtered.length === 1 ? "market" : "markets"} shown`;
    $("btn-load-more").hidden = !state.journalNextCursor;

    if (!filtered.length) {
      const tr = el("tr");
      tr.appendChild(
        el(
          "td",
          { colspan: "9", class: "empty-cell" },
          state.journalRows.length
            ? "No markets match this filter."
            : "No markets recorded yet for this strategy."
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

      tr.appendChild(el("td", { class: "num" }, row.price ? `${row.price}¢` : "—"));

      const attemptLabel = row.attempt_state ? `${row.attempt_state} (${row.attempt_count || "0"})` : row.attempt_count || "0";
      tr.appendChild(el("td", { class: "num" }, attemptLabel));

      tr.appendChild(el("td", { class: "num" }, row.filled_quantity || "0"));
      tr.appendChild(el("td", { class: "num" }, formatEngineRaw1e8(row.fee, false)));

      const netBig = row.settled_net ? BigInt(String(row.settled_net)) : null;
      const netCls =
        netBig === null ? "num" : netBig > 0n ? "num num--pos" : netBig < 0n ? "num num--neg" : "num";
      tr.appendChild(el("td", { class: netCls }, formatEngineRaw1e8(row.settled_net, true)));

      tbody.appendChild(tr);
    }
  }

  async function pollStatus() {
    try {
      const res = await fetch("/api/status", { headers: { Accept: "application/json" } });
      if (!res.ok) throw new Error(`HTTP ${res.status}`);
      const data = await res.json();
      renderStatus(data);
    } catch (err) {
      $("badge-runtime").textContent = "Offline";
      $("badge-runtime").className = "badge badge--loss";
      $("footer-updated").textContent = `Connection lost: ${err.message}`;
    }
  }

  async function loadCatalog() {
    try {
      const res = await fetch("/api/strategies", { headers: { Accept: "application/json" } });
      if (!res.ok) return;
      const data = await res.json();
      state.catalog = data.strategies || [];
      const preset = $("inspector-preset");
      preset.replaceChildren();
      preset.appendChild(el("option", { value: "" }, "Choose a loaded strategy…"));
      for (const s of state.catalog) {
        preset.appendChild(el("option", { value: s.slug }, `${s.name} (${s.slug})`));
      }
      if (state.catalog.length && !$("inspector-json").value.trim()) {
        $("inspector-json").value = state.catalog[0].json;
        $("inspector-slug").value = state.catalog[0].slug;
        preset.value = state.catalog[0].slug;
        validateStrategyJson();
      }
    } catch {}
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
      help.textContent = "Strategy JSON is empty. Paste or upload a format-2 strategy file first.";
      return;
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
        help.textContent = `Valid format-2 strategy (“${data.name}”).`;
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
      } else {
        editor.setAttribute("aria-invalid", "true");
        help.dataset.tone = "error";
        help.textContent = "Validation failed. Fix the rule errors listed on the right and re-validate.";
        statusChip.textContent = `${res.status} Invalid`;
        statusChip.className = "badge badge--loss";

        body.appendChild(el("h3", { class: "readout-title" }, "Strategy Rejected"));
        const ul = el("ul", { class: "readout-errors" });
        const errors = data.errors || [{ path: "$", code: "invalid", message: data.error || "Invalid JSON" }];
        for (const err of errors) {
          ul.appendChild(
            el("li", { class: "readout-error-item" }, `${err.path || "$"} [${err.code || "error"}]: ${err.message}`)
          );
        }
        body.appendChild(ul);
      }
    } catch (err) {
      editor.setAttribute("aria-invalid", "true");
      help.dataset.tone = "error";
      help.textContent = `Validation request failed: ${err.message}`;
      statusChip.textContent = "Error";
      statusChip.className = "badge badge--loss";
    } finally {
      btn.disabled = false;
      btn.querySelector("span").textContent = "Validate Strategy";
    }
  }

  async function saveStrategyJson() {
    const slug = $("inspector-slug").value.trim();
    const raw = $("inspector-json").value.trim();
    const help = $("inspector-help");
    if (!slug) {
      $("inspector-slug").setAttribute("aria-invalid", "true");
      help.dataset.tone = "error";
      help.textContent = "Enter a lowercase slug (e.g. momentum-v2) before saving to disk.";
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
        body: JSON.stringify({ slug, json: raw }),
      });
      const data = await res.json();
      if (res.ok) {
        help.dataset.tone = "ok";
        help.textContent = `Saved ${data.slug}.json. Restart the arena container to include the new strategy.`;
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
      btn.disabled = false;
      btn.querySelector("span").textContent = "Save to Strategies Folder";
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
      showBanner(`${label} sent to all active strategies.`, "warn");
      await pollStatus();
    } catch (err) {
      showBanner(`${label} failed: ${err.message}`, "loss");
    }
  }

  // Command palette (⌘K / Ctrl+K)
  function buildCommands() {
    const cmds = [
      { label: "Jump to Leaderboard", hint: "#arena", run: () => $("arena").scrollIntoView({ behavior: "smooth" }) },
      { label: "Jump to Market Journal", hint: "#journal", run: () => $("journal").scrollIntoView({ behavior: "smooth" }) },
      { label: "Jump to Strategy Inspector", hint: "#inspector", run: () => $("inspector").scrollIntoView({ behavior: "smooth" }) },
      { label: "Refresh Status Now", hint: "API", run: () => pollStatus() },
      { label: "Toggle Light / Dark Theme", hint: "Theme", run: () => toggleTheme() },
      { label: "Validate Strategy JSON", hint: "Inspector", run: () => validateStrategyJson() },
    ];
    const strategies = (state.status && state.status.scorecard && state.status.scorecard.strategies) || [];
    for (const s of strategies) {
      cmds.push({
        label: `Inspect Strategy: ${s.name}`,
        hint: s.slug,
        run: () => selectStrategy(s.slug, true),
      });
    }
    if (state.status && state.status.controls && state.status.controls.can_pause) {
      cmds.push({
        label: "Pause All Active Strategies",
        hint: "Control",
        run: () => sendControl("/api/control/pause", "Pause All"),
      });
    }
    if (state.status && state.status.controls && state.status.controls.can_stop) {
      cmds.push({
        label: "Stop Arena After Current Market",
        hint: "Control",
        run: () => $("stop-dialog").showModal(),
      });
    }
    return cmds;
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
      return;
    }
    state.cmdItems.forEach((item, idx) => {
      const li = el("li", { role: "option" });
      const btn = el("button", {
        type: "button",
        class: "cmd-item",
        "aria-selected": idx === state.cmdIndex ? "true" : "false",
      });
      btn.appendChild(el("span", null, item.label));
      btn.appendChild(el("span", { class: "cmd-hint" }, item.hint));
      btn.addEventListener("click", () => {
        $("cmd-dialog").close();
        item.run();
      });
      li.appendChild(btn);
      list.appendChild(li);
    });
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
      if (state.selectedSlug) loadStrategyHistory(state.selectedSlug, null);
    });
    $("btn-dismiss-banner").addEventListener("click", hideBanner);

    $("btn-pause").addEventListener("click", () => sendControl("/api/control/pause", "Pause All"));
    $("btn-stop").addEventListener("click", () => $("stop-dialog").showModal());
    $("btn-stop-cancel").addEventListener("click", () => $("stop-dialog").close());
    $("btn-stop-confirm").addEventListener("click", () => {
      $("stop-dialog").close();
      sendControl("/api/control/stop", "Stop After Market");
    });

    // Backdrop click closes native dialogs cleanly
    for (const id of ["cmd-dialog", "stop-dialog"]) {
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
      if (!state.cmdItems.length) return;
      if (e.key === "ArrowDown") {
        e.preventDefault();
        state.cmdIndex = (state.cmdIndex + 1) % state.cmdItems.length;
        renderCmdList($("cmd-input").value);
      } else if (e.key === "ArrowUp") {
        e.preventDefault();
        state.cmdIndex = (state.cmdIndex - 1 + state.cmdItems.length) % state.cmdItems.length;
        renderCmdList($("cmd-input").value);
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
      if (state.selectedSlug && state.journalNextCursor) {
        loadStrategyHistory(state.selectedSlug, state.journalNextCursor);
      }
    });

    $("inspector-preset").addEventListener("change", (e) => {
      const found = state.catalog.find((s) => s.slug === e.target.value);
      if (found) {
        $("inspector-json").value = found.json;
        $("inspector-slug").value = found.slug;
        validateStrategyJson();
      }
    });

    $("inspector-file").addEventListener("change", async (e) => {
      const file = e.target.files && e.target.files[0];
      if (!file) return;
      const text = await file.text();
      $("inspector-json").value = text;
      const stem = file.name.replace(/\.json$/i, "").toLowerCase().replace(/[^a-z0-9-]+/g, "-");
      if (stem) $("inspector-slug").value = stem.slice(0, 48);
      validateStrategyJson();
    });

    $("btn-validate").addEventListener("click", validateStrategyJson);
    $("btn-save-strategy").addEventListener("click", saveStrategyJson);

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
    pollStatus().then(() => {
      if (state.selectedSlug) loadStrategyHistory(state.selectedSlug, null);
    });
    loadCatalog();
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
