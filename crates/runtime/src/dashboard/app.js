(function () {
  "use strict";

  const FIXED_DECIMAL_RE = /^-?\d+(?:\.\d+)?$/;
  const INT_RE = /^-?\d+$/;
  const SVG_NS = "http://www.w3.org/2000/svg";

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

  // Exact 10^-8 USD fixed-point parsing and formatting (zero float rounding)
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

  // Engine stores contract prices in millionths of a cent (53000000 -> "53¢", 53250000 -> "53.25¢")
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
    let maxDrawdown = 0n;
    let fees = 0n;
    let attempts = 0;
    let fullFills = 0;
    let partialFills = 0;
    let zeroFills = 0;
    let filledMarkets = 0;
    let wins = 0;
    let losses = 0;
    for (const s of strategies || []) {
      settled += parseFixed1e8(String(s.settled_net_usd || "0"));
      pending += parseFixed1e8(String(s.pending_holdings_usd || "0"));
      const dd = parseFixed1e8(String(s.max_drawdown_usd || "0"));
      if (dd > maxDrawdown) maxDrawdown = dd;
      fees += parseFixed1e8(String(s.total_fees_usd || "0"));
      attempts += Number(s.attempts || 0);
      fullFills += Number(s.full_fills || 0);
      partialFills += Number(s.partial_fills || 0);
      zeroFills += Number(s.zero_fills || 0);
      filledMarkets += Number(s.markets_traded || 0);
      wins += Number(s.wins || 0);
      losses += Number(s.losses || 0);
    }
    return {
      settled,
      pending,
      maxDrawdown,
      fees,
      attempts,
      fullFills,
      partialFills,
      zeroFills,
      filledMarkets,
      wins,
      losses,
    };
  }

  // A sale before settlement, when any contracts were sold.
  function soldExit(row) {
    return row.exit && Number(row.exit.filled_quantity || 0) > 0 ? row.exit : null;
  }

  // Sale and settlement results together; null while nothing is realized.
  function realizedNet(row) {
    const exit = soldExit(row);
    const settled = safeBigInt(row.settled_net);
    const sold = exit ? safeBigInt(exit.net) : null;
    return settled === null && sold === null ? null : (settled || 0n) + (sold || 0n);
  }

  function totalFee(row) {
    const fee = safeBigInt(row.fee);
    return fee === null ? null : fee + ((row.exit && safeBigInt(row.exit.fee)) || 0n);
  }

  // The reason, then what an exit rule sold, so a sale never reads as a settlement.
  function describeOutcome(row) {
    const reason = row.risk_block ? `${row.reason} (${row.risk_block})` : row.reason;
    if (!row.exit) return reason;
    const exit = soldExit(row);
    return exit
      ? `${reason} · sold ${exit.filled_quantity} of ${row.filled_quantity} at ${formatContractCents1e6(exit.price)} (${exit.rule_id})`
      : `${reason} · nothing sold (${row.exit.rule_id})`;
  }

  // Chronological cumulative realized equity curve points from MarketReceipt[]
  function computeEquitySeries(markets) {
    const settled = (Array.isArray(markets) ? markets : [])
      .filter((m) => realizedNet(m) !== null)
      .slice()
      .sort((a, b) => {
        const oa = Number(a.open_utc_ms || 0);
        const ob = Number(b.open_utc_ms || 0);
        if (oa !== ob) return oa - ob;
        return Number(a.paper_market_id || 0) - Number(b.paper_market_id || 0);
      });

    if (!settled.length) return [];
    const points = [{ label: "Start", delta: 0n, equity: 0n, side: null, price: null, close: null }];
    let running = 0n;
    for (const row of settled) {
      const net = realizedNet(row);
      running += net;
      points.push({
        label: row.source_market_id || "Market",
        delta: net,
        equity: running,
        side: row.side || null,
        price: row.price || null,
        close: Number(row.close_utc_ms) || null,
      });
    }
    return points;
  }

  const hourFormatter = new Intl.DateTimeFormat(undefined, { hour: "numeric", minute: "2-digit" });
  const dayHourFormatter = new Intl.DateTimeFormat(undefined, { month: "short", day: "numeric", hour: "numeric", minute: "2-digit" });

  // Local closing times under the chart, with the day once the points span more than one. Points are
  // `gap` apart; every label is centred on its point, the last point always has one, and the rest
  // are thinned evenly so that none touch each other or "Start".
  function chartTimeLabels(points, gap, charWidth) {
    const closes = points.map((p) => p.close).filter(Boolean);
    const days = new Set(closes.map((close) => new Date(close).toDateString()));
    const texts = points.map((p) => (p.close ? (days.size > 1 ? dayHourFormatter : hourFormatter).format(p.close) : ""));
    const width = Math.max(...texts.map((text) => text.length)) * charWidth;
    const space = 2 * charWidth;
    const step = Math.ceil((width + space) / gap);
    const labels = [];
    for (let idx = points.length - 1; idx > 0 && (idx * gap - width / 2 > "Start".length * charWidth + space || !labels.length); idx -= step) {
      if (texts[idx]) labels.unshift({ idx, text: texts[idx] });
    }
    return labels;
  }

  function extractStrategyBlueprint(rawJson) {
    try {
      const doc = JSON.parse(rawJson);
      if (!doc || typeof doc !== "object") return null;
      const inputs = Array.isArray(doc.inputs) ? doc.inputs : [];
      const checkpoints = Array.isArray(doc.checkpoints) ? doc.checkpoints : [];
      const options = Array.isArray(doc.purchase_options) ? doc.purchase_options : [];
      const fields = Array.from(new Set(inputs.map((i) => `${i.source}.${i.field}`).filter(Boolean)));
      let minStart = 900;
      let maxEnd = 0;
      const collectWindow = (node) => {
        if (node && node.during) {
          if (typeof node.during.start_seconds === "number") minStart = Math.min(minStart, node.during.start_seconds);
          if (typeof node.during.end_seconds === "number") maxEnd = Math.max(maxEnd, node.during.end_seconds);
        }
        if (node && Array.isArray(node.options)) node.options.forEach(collectWindow);
      };
      checkpoints.forEach(collectWindow);
      options.forEach(collectWindow);
      return {
        name: typeof doc.name === "string" ? doc.name : "Untitled Strategy",
        inputCount: inputs.length,
        checkpointCount: checkpoints.length,
        optionCount: options.length,
        fields,
        windowLabel: maxEnd > minStart ? `${minStart}s–${maxEnd}s` : "0s–900s",
      };
    } catch {
      return null;
    }
  }

  // The most frequent reason for not buying, as [code, count].
  function topSkipReason(skipMap) {
    if (!skipMap || typeof skipMap !== "object") return null;
    let bestKey = null;
    let bestCount = 0;
    for (const [k, v] of Object.entries(skipMap)) {
      const count = Number(v || 0);
      if (count > bestCount) {
        bestCount = count;
        bestKey = k;
      }
    }
    return bestKey ? [bestKey, bestCount] : null;
  }

  const PLAIN_WORDS = {
    // Why a market ended as it did (`reason`, `risk_block`)
    prepared: "Not reached yet",
    condition_false: "Entry conditions not met",
    unavailable: "Data the rules need was missing",
    unavailable_evidence: "Price data was missing",
    ambiguous_side: "Rules matched both YES and NO",
    price: "Price outside the allowed range",
    objective_blocked: "Not allowed to buy at that moment",
    eligible: "Ready to buy",
    lower_priority: "Another rule went first",
    insufficient_funds: "Not enough cash",
    funds_unavailable: "Cash balance was not available",
    daily_budget: "Too close to the daily loss limit",
    daily_entry_block: "Daily limit reached",
    purchases_paused: "Buying was paused",
    evidence_mismatch: "Prices changed before the order",
    insufficient_quantity: "Not enough on offer at that price",
    canceled_before_dispatch: "Order canceled before it was sent",
    checking_purchase: "Checking whether the order went through",
    confirmed_full_fill_pending_settlement: "Bought, waiting for the result",
    confirmed_partial_fill_pending_settlement: "Partly bought, waiting for the result",
    exited: "Sold before the close",
    exited_partial_pending_settlement: "Partly sold, rest waiting for the result",
    settled: "Held to the close",
    report_conflict: "Results conflict, needs checking",
    // What a strategy is doing (`control_state`)
    starting: "Starting",
    collecting: "Collecting prices",
    waiting: "Waiting for a market",
    active: "Running",
    running: "Running",
    paused: "Paused",
    stopping_after_market: "Stopping after this market",
    stopped: "Stopped",
    unresolved: "Needs checking",
    // Why a run ended (`end_reason`), where no market says it too
    daily_loss: "Daily loss limit reached",
    daily_profit: "Daily profit target reached",
    storage: "Its records could not be saved",
    // How an order went (`attempt_state`)
    full: "Filled",
    partial: "Partly filled",
    zero: "Not filled",
    canceled: "Canceled",
    intent: "Sending",
    dispatched: "Sent",
    unknown: "Not confirmed",
  };

  // Plain words for an engine code. One added later still reads as words.
  function plainWords(code) {
    if (Object.hasOwn(PLAIN_WORDS, code)) return PLAIN_WORDS[code];
    const words = String(code).replace(/_/g, " ");
    return words.charAt(0).toUpperCase() + words.slice(1);
  }

  const MONTHS = ["JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC"];
  const NEW_YORK_HOUR = new Intl.DateTimeFormat("en-US", { timeZone: "America/New_York", hour: "numeric", hourCycle: "h23" });

  // A Kalshi ticker names its close in New York time: KXBTC15M-26DEC261845-45 closes at 18:45 there.
  // New York is four or five hours behind UTC; in the autumn hour that fits both, the nearer one is meant.
  function tickerCloseMs(marketId, nowMs) {
    const [, year, month, day, hour, minute] = /-(\d\d)([A-Z]{3})(\d\d)(\d\d)(\d\d)-/.exec(marketId) || [];
    if (!MONTHS.includes(month)) return null;
    const wall = Date.UTC(2000 + Number(year), MONTHS.indexOf(month), Number(day), Number(hour), Number(minute));
    const closes = [4, 5]
      .map((behind) => wall + behind * 3600000)
      .filter((close) => Number(NEW_YORK_HOUR.format(close)) === Number(hour))
      .sort((a, b) => Math.abs(a - nowMs) - Math.abs(b - nowMs));
    return closes.length ? closes[0] : null;
  }

  // The market open at `nowMs` (server time) and its time left. The API's open_ms and close_ms count
  // from when the bot started, which it does not report, so only their difference is usable here.
  function marketClock(markets, nowMs) {
    const rows = (Array.isArray(markets) ? markets : []).filter((m) => m && m.market_id);
    if (!rows.length) return null;
    const timed = rows
      .map((m) => ({ id: m.market_id, close: tickerCloseMs(m.market_id, nowMs), length: Number(m.close_ms) - Number(m.open_ms) || 900000 }))
      .filter((m) => m.close !== null)
      .sort((a, b) => a.close - b.close);
    if (!timed.length) return { id: rows[0].market_id, close: null, text: "--:--", pct: 0, open: false };
    const market = timed.find((m) => nowMs < m.close);
    if (!market) {
      const last = timed[timed.length - 1];
      return { id: last.id, close: last.close, text: "Closed", pct: 100, open: false };
    }
    const elapsed = nowMs - (market.close - market.length);
    const seconds = Math.ceil((elapsed < 0 ? -elapsed : market.close - nowMs) / 1000);
    const text = `${String(Math.floor(seconds / 60)).padStart(2, "0")}:${String(seconds % 60).padStart(2, "0")}`;
    return elapsed < 0
      ? { id: market.id, close: market.close, text: `Opens in ${text}`, pct: 0, open: false }
      : { id: market.id, close: market.close, text, pct: Math.round((elapsed / market.length) * 100), open: true };
  }

  // Whether the bot is running, in the words shown first on the page.
  function runState(data) {
    const strategies = (data.scorecard && data.scorecard.strategies) || [];
    const controls = data.controls || {};
    const notes = [data.mode === "live" ? "Real money." : "Paper money, no real trades."];
    if (data.runtime_state !== "live_arena") return { title: "Not running", tone: "warn", detail: notes[0] };
    const halted = strategies.filter((s) => s.error || s.control_state === "stopped" || s.control_state === "unresolved").length;
    const kalshi = ((data.sources && data.sources.sources) || []).find((s) => s.source === "kalshi");
    if (halted) notes.push(`${halted} of ${strategies.length} strategies stopped or failed.`);
    if (kalshi && kalshi.connection !== "open") notes.push("Kalshi is not connected.");
    const detail = notes.join(" ");
    if (halted && halted === strategies.length) return { title: "Not trading", tone: "loss", detail };
    if (controls.paused) {
      return controls.pause_saved ? { title: "Paused", tone: "warn", detail } : { title: "Paused, Not Saved", tone: "loss", detail };
    }
    if (controls.can_resume) return { title: "Partly paused", tone: "warn", detail };
    return { title: "Running", tone: notes.length > 1 ? "warn" : "open", detail };
  }

  // Adds up the engine's own figure for UTC day `day`; strategies without one are counted, not guessed.
  function summarizeToday(strategies, daily, day) {
    let net = 0n;
    let known = 0;
    for (const s of strategies) {
      const entry = daily.get(s.slug);
      const value = entry && entry.day === day ? safeBigInt(entry.net) : null;
      if (value === null) continue;
      net += value;
      known += 1;
    }
    return { net, known, total: strategies.length };
  }

  function classifySourceConnection(connection) {
    switch (connection) {
      case "open":
        return { label: "Connected", state: "open" };
      case "access_refused":
        return { label: "Access refused", state: "refused" };
      case "missing_configuration":
      case "missing_credentials":
        return { label: "Needs a key", state: "warn" };
      case "connecting":
      case "reconnecting":
        return { label: "Connecting…", state: "warn" };
      default:
        return { label: "Not connected", state: "idle" };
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

  // What the page says about a run's end: plain words, and the engine's code when there is one. A
  // record that does not give the reason, as after a restart, is never explained by a guess.
  function runEnding(run) {
    if (run.error) return { ended: "Not known", why: "Records cannot be read", code: run.error };
    if (!["stopped", "unresolved"].includes(run.control_state)) {
      return { ended: "Not ended", why: plainWords(run.control_state), code: run.control_state };
    }
    const code = run.end_reason || run.control_state;
    let why = "Stopped, reason not saved";
    if (["daily_loss", "daily_profit"].includes(code) || code === "unresolved") why = plainWords(code);
    // The run may have been reopened after its error, only to sell, and ended later in another way.
    else if (run.end_reason) why = `Error saved: ${plainWords(code)}`;
    return { ended: run.ended_utc_ms, why, code };
  }

  // The two rows that keep the current run apart from every run together. Null means no figure.
  // `now` is the current run by the status answer: a list read before a restart names an older one.
  function recordRows(data, now) {
    const current = data.runs.find((run) => run.run_id === data.current_run_id);
    const all = data.all_time;
    if (!current) return [];
    const over = ["stopped", "unresolved"].includes(current.control_state);
    const which = now && now !== current.run_id ? "previous" : over ? "latest" : "current";
    const row = (label, note, source, since) => ({
      label, note, since, net: source.settled_net_usd, settled: source.settled_trades,
      wins: source.wins, losses: source.losses, fees: source.total_fees_usd, unsettled: source.unsettled_trades,
    });
    return [
      row({ previous: "Previous run", latest: "Latest run", current: "Current run" }[which], `run ${current.run_id}`, current, current.started_utc_ms),
      row("All runs", all.runs === 1 ? "1 run" : `${all.runs} runs, the ${which} one included`, all, all.first_started_utc_ms),
    ];
  }

  function recordNote(data) {
    const lost = data.all_time.unreadable_runs;
    if (lost.length) {
      return `Incomplete: ${lost.length === 1 ? "run" : "runs"} ${lost.slice(0, 5).join(", ")}${lost.length > 5 ? ` and ${lost.length - 5} more` : ""} cannot be read, so all-run totals leave ${lost.length === 1 ? "it" : "them"} out.`;
    }
    if (!data.all_time.runs) return "No runs recorded yet.";
    return data.all_time.settled_net_usd === null ? "No settled trades yet." : "Settled trades only. Fees include trades not settled yet.";
  }

  // A newer first page over the rows already shown, so runs loaded earlier stay on screen.
  function mergeRuns(shown, latest) {
    if (!shown || !latest.runs.length || !latest.next_cursor) return latest;
    const oldest = Number(latest.runs[latest.runs.length - 1].run_id);
    // Joined only where the two overlap, so no run between them goes missing unnoticed.
    if (!shown.runs.some((run) => Number(run.run_id) >= oldest)) return latest;
    const older = shown.runs.filter((run) => Number(run.run_id) < oldest);
    return older.length ? { ...latest, runs: [...latest.runs, ...older], next_cursor: shown.next_cursor } : latest;
  }

  const PAUSE_STATE_UNREAD = "The arena's current state could not be read.";

  // Null unless every strategy is held; promises a restart keeps the pause only when it is saved.
  function pauseNotice(controls) {
    if (!controls || !controls.paused) return null;
    return controls.pause_saved
      ? { message: "Arena is paused: no strategy will buy until you press Resume, even after a restart. Exits can still sell.", tone: "warn" }
      : { message: "Arena is paused, but the pause is NOT saved: strategies can buy again if Metten restarts. Press Pause All to retry. Exits can still sell.", tone: "loss" };
  }

  function pauseSummary(controls) {
    const notice = pauseNotice(controls);
    if (notice) return notice.message;
    return controls && controls.can_resume
      ? "Some strategies are paused; the others can buy."
      : "No strategy is paused.";
  }

  const exportedHelpers = {
    pauseNotice,
    safeBigInt,
    parseFixed1e8,
    formatUsd1e8,
    formatUsdString,
    formatEngineRaw1e8,
    formatContractCents1e6,
    summarizeArenaTotals,
    computeEquitySeries,
    chartTimeLabels,
    realizedNet,
    totalFee,
    describeOutcome,
    extractStrategyBlueprint,
    topSkipReason,
    plainWords,
    marketClock,
    runState,
    summarizeToday,
    classifySourceConnection,
    filterJournalMarkets,
    runEnding,
    recordRows,
    recordNote,
    mergeRuns,
  };

  if (typeof globalThis !== "undefined") {
    globalThis.__mettenDashboard = exportedHelpers;
  }

  if (typeof window === "undefined" || typeof document === "undefined") {
    return;
  }

  const PAUSE_CONTROLS = ["Pause All", "Resume"];

  const state = {
    activeView: "arena", // "arena" | "lab" | "journal"
    activeSubtab: "replay", // "replay" | "benchmark" | "rules"
    status: null,
    catalog: [],
    recordings: [],
    selectedSlug: "",
    filter: "all",
    journalMode: "arena", // "arena" | "replay"
    replayRows: [], // the journal's markets in "replay"
    journalRun: null, // the past run the journal shows; null for the current one
    lastScore: null, // the selected strategy as the status answer last had it
    runRows: new Map(), // run id -> its row in the list
    overviewReplayOutcomes: null, // populated when user clicks Run Replay Benchmark in Standby
    overviewReplayMeta: null,
    overviewChartSlug: "",
    lastArenaRenderKey: "",
    lastUpdatedMs: 0,
    serverAheadMs: 0, // server clock minus this device's
    daily: new Map(), // slug -> the engine's result for one UTC day
    dailyLoading: false,
    charts: new Map(), // container -> its last renderEquityChart arguments
    compact: false, // panels are in their small-screen order
    cmdIndex: 0,
    cmdItems: [],
    polling: null,
    pendingOverwrite: null,
    controlKey: "",
    messages: new Map(), // what the banner shows, oldest first (showMessage)
    pauseSummary: "", // the arena's pause state in words, when last read
    presses: new Map(), // control label -> its latest press
    unsettled: new Set(), // Pause and Resume presses whose effect no status answer has shown yet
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

  const runTimeFormatter = new Intl.DateTimeFormat(undefined, {
    year: "numeric",
    month: "short",
    day: "numeric",
    hour: "2-digit",
    minute: "2-digit",
  });

  // Small screens show the panels in reading order; phones also draw the chart to be read at that size.
  const smallScreen = window.matchMedia("(max-width: 980px)");
  const phoneScreen = window.matchMedia("(max-width: 640px)");
  const touchScreen = window.matchMedia("(max-width: 640px), (pointer: coarse)");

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

  function tableRow(attrs) {
    return el("tr", { role: "row", ...attrs });
  }

  // Roles are spelled out because the phone layout turns tables into cards, which drops the built-in ones.
  function tableCell(label, text, cls) {
    return el("td", { role: "cell", "data-label": label, class: cls || null }, text);
  }

  // Plain words first, the engine's exact code after them.
  function withCode(text, code) {
    const node = el("span", { class: "reason" });
    node.appendChild(el("span", null, text));
    node.appendChild(el("span", { class: "code-note", translate: "no" }, code));
    return node;
  }

  function reasonChip(code, count) {
    const chip = withCode(`${plainWords(code)}: ${count}`, code);
    chip.setAttribute("class", "reason reason-chip");
    return chip;
  }

  function svgEl(tag, attrs, text) {
    const node = document.createElementNS(SVG_NS, tag);
    if (attrs) {
      for (const [k, v] of Object.entries(attrs)) {
        if (v !== null && v !== undefined) node.setAttribute(k, String(v));
      }
    }
    if (text !== undefined && text !== null) node.textContent = String(text);
    return node;
  }

  // Messages share the banner, each under its own key: a control's label, "notice" or "other". A
  // lasting one (a control's failure, or a press not yet answered) stays beside whatever comes later,
  // until its own control is pressed again or it is dismissed. The rest give way to the next message.
  function showMessage(key, text, tone, lasting = tone === "loss") {
    for (const [other, message] of state.messages) if (!message.lasting) state.messages.delete(other);
    state.messages.delete(key);
    // A Pause or Resume message ends with the arena's state, which is all the notice says.
    if (PAUSE_CONTROLS.includes(key)) state.messages.delete("notice");
    state.messages.set(key, { text, tone, lasting });
    renderBanner();
    $("status-banner-text").scrollTop = 0;
  }

  function showBanner(message, tone) {
    showMessage("other", message, tone, false);
  }

  // Newest first: a small screen shows only the top of a long banner.
  function renderBanner() {
    const messages = [...state.messages].reverse();
    const latest = messages.find(([key]) => PAUSE_CONTROLS.includes(key));
    $("status-banner-text").textContent = messages
      .map((entry) => (entry === latest ? `${entry[1].text} ${state.pauseSummary}`.trim() : entry[1].text))
      .join("\n");
    $("status-banner").dataset.tone = messages.some(([, m]) => m.tone === "loss") ? "loss" : messages.length ? messages[0][1].tone : "info";
    $("status-banner").hidden = !messages.length;
  }

  // Takes down what was said about an earlier pause state. An answer stays when the change may be the
  // work of a Pause or Resume pressed here: one control's success must not hide another's failure.
  function pauseStateChanged(controls) {
    state.pauseSummary = pauseSummary(controls);
    if (!state.unsettled.size) for (const key of PAUSE_CONTROLS) state.messages.delete(key);
    state.messages.delete("notice");
    const notice = pauseNotice(controls);
    if (notice && !PAUSE_CONTROLS.some((key) => state.messages.has(key))) showMessage("notice", notice.message, notice.tone);
    else renderBanner();
  }

  function hideBanner() {
    state.messages.clear();
    renderBanner();
  }

  function switchView(view) {
    const valid = view === "lab" || view === "journal" ? view : "arena";
    state.activeView = valid;
    for (const name of ["arena", "lab", "journal"]) {
      const panel = $(`view-${name}`);
      const tab = $(`tab-${name}`);
      const active = name === valid;
      if (panel) panel.hidden = !active;
      if (tab) tab.setAttribute("aria-selected", active ? "true" : "false");
    }
    // The overview shows the current run, and so does the journal after it.
    if (valid === "arena" && state.journalRun) openRun(null);
    else syncPanels();
    placePanels();
    if (window.location.hash !== `#${valid}`) {
      window.history.replaceState(null, "", `${window.location.pathname}${window.location.search}#${valid}`);
    }
  }

  // On a small screen the page itself follows the reading order, so focus and screen readers do too:
  // money, strategies, current market, controls, feeds, then the rest. Wide screens keep the sidebar.
  function placePanels() {
    if (!smallScreen.matches && !state.compact) return;
    state.compact = smallScreen.matches;
    const live = [$("market-strip"), $("controls"), $("feeds")];
    if (state.compact) {
      $("kpi-strip").after($("leaderboard-panel"));
      $("view-arena").append($("overview-tools"));
      $("main-content").after($("page-foot"));
      if (state.activeView === "arena") $("leaderboard-panel").after(...live);
      else $(`view-${state.activeView}`).append(...live);
    } else {
      $("topbar-actions").before($("market-strip"));
      $("sidebar-top").append($("feeds"), $("controls"));
      $("sidebar").append($("page-foot"));
      $("chart-panel").after($("leaderboard-panel"));
      $("overview-title").closest(".view-head").append($("overview-tools"));
    }
  }

  function switchLabSubtab(subtab) {
    const valid = subtab === "benchmark" || subtab === "rules" ? subtab : "replay";
    state.activeSubtab = valid;
    for (const name of ["replay", "benchmark", "rules"]) {
      const pane = $(`pane-${name}`);
      const btn = $(`subtab-${name}`);
      const active = name === valid;
      if (pane) pane.hidden = !active;
      if (btn) btn.setAttribute("aria-selected", active ? "true" : "false");
    }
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

  function updateEditorGutter() {
    const editor = $("inspector-json");
    const text = editor.value || "";
    const lines = text.split("\n").length;
    const nums = [];
    for (let i = 1; i <= lines; i++) nums.push(String(i));
    $("editor-gutter").textContent = nums.join("\n");
    const bytes = new Blob([text]).size;
    const sizeLabel = bytes >= 1024 ? `${(bytes / 1024).toFixed(1)} KB` : `${bytes} B`;
    const slug = $("inspector-preset").value || $("inspector-slug").value.trim() || "strategy";
    $("editor-meta").textContent = `${slug}.json · ${lines} lines · ${sizeLabel}`;
    renderBlueprintStrip(text);
  }

  function renderBlueprintStrip(rawJson) {
    const wrap = $("blueprint-strip");
    wrap.replaceChildren();
    const bp = extractStrategyBlueprint(rawJson);
    if (!bp) {
      wrap.appendChild(el("span", { class: "badge badge--warn" }, "Invalid JSON syntax"));
      return;
    }
    wrap.appendChild(el("span", { class: "badge badge--cobalt" }, `${bp.checkpointCount} ${bp.checkpointCount === 1 ? "checkpoint" : "checkpoints"}`));
    wrap.appendChild(el("span", { class: "badge" }, `${bp.optionCount} ${bp.optionCount === 1 ? "buy option" : "buy options"}`));
    wrap.appendChild(el("span", { class: "badge" }, `Window ${bp.windowLabel}`));
    for (const field of bp.fields) {
      wrap.appendChild(el("span", { class: "badge", translate: "no" }, field));
    }
  }

  function formatAxisUsd1e8(value) {
    const neg = value < 0n;
    const abs = neg ? -value : value;
    // Round to nearest cent (1e6 units = $0.01) for clean non-noisy axis ticks
    const cents = (abs + 500000n) / 1000000n;
    const dollars = cents / 100n;
    const rem = (cents % 100n).toString().padStart(2, "0");
    if (cents === 0n) return "$0.00";
    return `${neg ? "−" : "+"}$${dollars}.${rem}`;
  }

  function formatCompactPct(rawPct) {
    const n = Number(rawPct);
    if (!Number.isFinite(n)) return String(rawPct);
    if (Math.abs(n - Math.round(n)) < 0.05) return `${Math.round(n)}%`;
    return `${n.toFixed(1)}%`;
  }

  // Real data SVG Equity Curve (strictly from settled trades, zero decorative fake paths)
  function renderEquityChart(container, markets, emptyMessage, dimensions) {
    state.charts.set(container, [markets, emptyMessage, dimensions]);
    container.replaceChildren();
    const points = computeEquitySeries(markets);
    if (points.length < 2) {
      container.appendChild(
        el("div", { class: "chart-empty" }, emptyMessage || "No settled trades yet.")
      );
      return;
    }

    const phone = phoneScreen.matches;
    const W = phone ? Math.min(340, window.innerWidth - 50) : (dimensions && dimensions.width) || 920;
    const H = phone ? 220 : (dimensions && dimensions.height) || 196;
    const padL = phone ? 6 : 16;
    const padR = phone ? 76 : 64;
    const padT = 16;
    const padB = 26;
    const plotW = W - padL - padR;
    const plotH = H - padT - padB;

    let minVal = 0n;
    let maxVal = 0n;
    for (const p of points) {
      if (p.equity < minVal) minVal = p.equity;
      if (p.equity > maxVal) maxVal = p.equity;
    }
    if (minVal === maxVal) {
      maxVal = minVal + 100000000n;
      minVal = minVal - 100000000n;
    } else {
      const span = maxVal - minVal;
      const pad = span / 10n;
      maxVal += pad;
      minVal = minVal < 0n ? minVal - pad : 0n;
    }
    const spanNum = Number(maxVal - minVal) || 1;
    const xOf = (idx) => padL + (plotW * idx) / (points.length - 1);
    const yOf = (val) => padT + plotH * (1 - Number(val - minVal) / spanNum);

    const svg = svgEl("svg", {
      class: "equity-svg",
      viewBox: `0 0 ${W} ${H}`,
      role: "img",
      "aria-label": `Cumulative realized P&L curve ending at ${formatUsd1e8(points[points.length - 1].equity, true)}`,
    });

    // Horizontal hairlines
    const zeroY = yOf(0n);
    for (const frac of [0, 0.5, 1]) {
      const y = padT + plotH * frac;
      svg.appendChild(svgEl("line", { class: "chart-grid-line", x1: padL, x2: W - padR, y1: y.toFixed(1), y2: y.toFixed(1) }));
    }
    svg.appendChild(svgEl("line", { class: "chart-zero-line", x1: padL, x2: W - padR, y1: zeroY.toFixed(1), y2: zeroY.toFixed(1) }));

    // Right axis labels (skip zero label if too close to top/bottom tick so labels never collide)
    const topY = padT + 4;
    const botY = padT + plotH + 3;
    svg.appendChild(svgEl("text", { class: "chart-label", x: W - padR + 8, y: topY.toFixed(1) }, formatAxisUsd1e8(maxVal)));
    if (Math.abs(zeroY + 3 - topY) >= 16 && Math.abs(zeroY + 3 - botY) >= 16) {
      svg.appendChild(svgEl("text", { class: "chart-label", x: W - padR + 8, y: (zeroY + 3).toFixed(1) }, "$0.00"));
    }
    svg.appendChild(svgEl("text", { class: "chart-label", x: W - padR + 8, y: botY.toFixed(1) }, minVal === 0n ? "$0.00" : formatAxisUsd1e8(minVal)));

    const finalEq = points[points.length - 1].equity;
    const tone = finalEq > 0n ? "pos" : finalEq < 0n ? "neg" : "flat";
    const coords = points.map((p, idx) => `${xOf(idx).toFixed(1)},${yOf(p.equity).toFixed(1)}`);

    // Area fill down to zero line
    const areaD = `M ${xOf(0).toFixed(1)},${zeroY.toFixed(1)} L ${coords.join(" L ")} L ${xOf(points.length - 1).toFixed(1)},${zeroY.toFixed(1)} Z`;
    if (tone !== "flat") {
      svg.appendChild(svgEl("path", { class: `chart-area--${tone}`, d: areaD }));
    }
    svg.appendChild(svgEl("polyline", { class: `chart-line--${tone}`, points: coords.join(" ") }));

    // Plotted market points with exact hover titles
    points.forEach((p, idx) => {
      const cx = xOf(idx);
      const cy = yOf(p.equity);
      const ptCls = idx === 0 ? "chart-point--flat" : p.delta > 0n ? "chart-point--win" : p.delta < 0n ? "chart-point--loss" : "chart-point--flat";
      const circle = svgEl("circle", {
        class: `chart-point ${ptCls}`,
        cx: cx.toFixed(1),
        cy: cy.toFixed(1),
        r: phone && points.length > 25 ? "2" : idx === 0 ? "3" : "4",
      });
      const detail =
        idx === 0
          ? "Start: $0.00"
          : `${p.close ? `Closed ${dayHourFormatter.format(p.close)}, ` : ""}${p.label} (${(p.side || "").toUpperCase()} @ ${formatContractCents1e6(p.price)}): ${formatUsd1e8(p.delta, true)} · Cumulative ${formatUsd1e8(p.equity, true)}`;
      circle.appendChild(svgEl("title", null, detail));
      svg.appendChild(circle);
    });

    // .chart-label is 12px on phones, 10px elsewhere, and its letters are 0.6 of that wide.
    svg.appendChild(svgEl("text", { class: "chart-label", x: xOf(0), y: H - 6 }, "Start"));
    for (const { idx, text } of chartTimeLabels(points, plotW / (points.length - 1), phone ? 7.2 : 6)) {
      svg.appendChild(svgEl("text", { class: "chart-label chart-label--time", x: xOf(idx).toFixed(1), y: H - 6 }, text));
    }

    container.appendChild(svg);
  }

  function renderOverviewFromList(strategies, options) {
    const isReplayPreview = Boolean(options && options.isReplayPreview);
    const openCount = Number((options && options.openFeedsCount) || 0);
    const totalFeeds = Number((options && options.totalFeeds) || 4);
    const totals = summarizeArenaTotals(strategies);

    $("overview-source-badge").hidden = !isReplayPreview;
    $("btn-clear-overview-replay").hidden = !isReplayPreview;
    if (isReplayPreview && state.overviewReplayMeta) {
      $("overview-source-badge").textContent = "Replay, not live";
      $("leaderboard-title").textContent = "Strategies in This Replay";
      $("leaderboard-meta").textContent = state.overviewReplayMeta.recordingPath;
    } else {
      $("leaderboard-title").textContent = "Strategies";
      $("leaderboard-meta").textContent = "Current run only, best result first";
    }

    const settledEl = $("kpi-settled");
    settledEl.textContent = formatUsd1e8(totals.settled, true);
    settledEl.dataset.sign = totals.settled > 0n ? "pos" : totals.settled < 0n ? "neg" : "zero";
    $("kpi-settled-label").textContent = isReplayPreview ? "Overall" : "Current Run";
    $("kpi-settled-note").textContent = isReplayPreview
      ? "Finished trades in this replay"
      : "Finished trades since each strategy last started or restarted itself. Earlier runs are in the Journal.";
    renderToday(isReplayPreview ? null : strategies);

    $("kpi-pending").textContent = formatUsd1e8(totals.pending, false);
    $("kpi-pending-note").textContent = `Biggest drop so far ${formatUsd1e8(totals.maxDrawdown, false)}${strategies.length > 1 ? " (one strategy)" : ""}`;

    $("kpi-fills").textContent = `${totals.filledMarkets} / ${totals.attempts}`;
    $("kpi-fills-note").textContent = `${totals.fullFills} full · ${totals.partialFills} partial · ${totals.zeroFills} not filled`;

    const decided = totals.wins + totals.losses;
    $("kpi-winrate").textContent =
      decided > 0 ? `${((totals.wins * 100) / decided).toFixed(1)}% (${totals.wins}–${totals.losses})` : "—";
    $("kpi-winrate-note").textContent = `${formatUsd1e8(totals.fees, false)} fees · ${openCount} of ${totalFeeds} feeds connected`;

    $("nav-count-arena").textContent = String(strategies.length);
    renderArenaTableIfChanged(strategies, isReplayPreview);
  }

  function renderToday(strategies) {
    const value = $("kpi-today");
    const note = $("kpi-today-note");
    const nowMs = Date.now() + state.serverAheadMs;
    const day = Math.floor(nowMs / 86400000);
    const { net, known, total } = summarizeToday(strategies || [], state.daily, String(day));
    const shown = known > 0 || (strategies && total === 0);
    value.textContent = shown ? formatUsd1e8(net, true) : "—";
    value.dataset.sign = shown && net > 0n ? "pos" : shown && net < 0n ? "neg" : "zero";
    if (!strategies) note.textContent = "Not counted in a replay";
    else if (total === 0) note.textContent = "No trades yet";
    else if (known === 0) note.textContent = "No figure for today yet";
    else {
      // The engine starts a new daily account when Metten starts, and keeps it when a strategy restarts itself.
      const since = `Markets closed since ${hourFormatter.format(day * 86400000)} or Metten's last start, whichever is later`;
      note.textContent = known === total ? since : `${since}. ${known} of ${total} strategies`;
    }
  }

  function strategySignature(s) {
    return `${s.slug}|${s.run_id}|${s.markets_seen}|${s.attempts}|${s.settled_net_usd}|${s.pending_holdings_usd}|${s.control_state}`;
  }

  // The status answer has no daily figure, so each strategy's is read from its history when it may
  // have changed. While the engine still reports an earlier day, or fails, it is asked again.
  async function loadDaily(strategies) {
    if (state.dailyLoading) return;
    const now = Date.now();
    const day = String(Math.floor((now + state.serverAheadMs) / 86400000));
    const due = strategies.filter((s) => {
      const had = state.daily.get(s.slug);
      return !had || had.key !== `${day}|${strategySignature(s)}` || (had.day !== day && now - had.at > 30000);
    });
    if (!due.length) return;
    state.dailyLoading = true;
    await Promise.all(due.map(async (s) => {
      const entry = { key: `${day}|${strategySignature(s)}`, at: now, day: null, net: null };
      try {
        const res = await fetch(`/api/strategies/${encodeURIComponent(s.slug)}/history`, { headers: { Accept: "application/json" } });
        const risk = res.ok && ((await res.json()).run || {}).daily_risk;
        if (risk) Object.assign(entry, { day: String(risk.utc_day), net: risk.settled_net });
      } catch {}
      state.daily.set(s.slug, entry);
    }));
    state.dailyLoading = false;
    if (!state.overviewReplayOutcomes) renderToday(strategies);
  }

  // Written only when it changes: the title is announced by screen readers.
  function showRunState(shown) {
    const { title, tone, detail } = shown;
    if ($("run-state-title").textContent !== title) $("run-state-title").textContent = title;
    $("run-state-dot").className = `dot dot--${tone}`;
    $("workspace-subtitle").textContent = detail;
    return shown;
  }

  function renderMarketClock() {
    const data = state.status;
    if (!data) return;
    const clock = marketClock(data.sources && data.sources.markets, Date.now() + state.serverAheadMs);
    const asset = clock && /^KX(BTC|ETH|SOL)/.exec(clock.id);
    $("active-market-title").textContent =
      clock && clock.close !== null && asset
        ? `${{ BTC: "Bitcoin", ETH: "Ethereum", SOL: "Solana" }[asset[1]]}, ${clock.text === "Closed" ? "closed" : "closes"} ${hourFormatter.format(clock.close)}`
        : "Current market";
    $("active-market-ticker").textContent = clock
      ? clock.id
      : data.runtime_state === "live_arena" ? "Waiting for the next market…" : "No market while stopped";
    $("active-market-clock").textContent = clock ? clock.text : "--:--";
    $("active-market-left").hidden = !(clock && clock.open);
    $("window-progress").value = clock ? clock.pct : 0;
  }

  function renderStatus(data) {
    state.status = data;
    state.lastUpdatedMs = Date.now();
    state.serverAheadMs = data.server_utc_ms ? Number(data.server_utc_ms) - state.lastUpdatedMs : 0;
    const liveStrategies = (data.scorecard && data.scorecard.strategies) || [];

    // If live/standby workspace has real strategies, clear any temporary standby replay preview
    if (liveStrategies.length > 0 && state.overviewReplayOutcomes) {
      state.overviewReplayOutcomes = null;
      state.overviewReplayMeta = null;
      renderCurrentChart();
    }

    const isLiveMode = data.mode === "live";
    const modeBadge = $("badge-mode");
    modeBadge.className = `badge ${isLiveMode ? "badge--loss" : "badge--cobalt"}`;
    modeBadge.textContent = isLiveMode ? "Real Money" : "Paper Money";

    const runtimeBadge = $("badge-runtime");
    const tickerDot = $("ticker-dot");
    const { paused, pause_saved: saved, can_resume: canResume } = data.controls || {};
    const controlKey = [paused, saved, canResume].join();
    if (controlKey !== state.controlKey) {
      state.controlKey = controlKey;
      pauseStateChanged(data.controls);
    }
    const { title, tone } = showRunState(runState(data));
    runtimeBadge.textContent = liveStrategies.length ? `${title} · ${liveStrategies.length}` : title;
    runtimeBadge.className = `badge badge--${tone === "open" ? "gain" : tone}`;
    tickerDot.className = `dot dot--${tone}`;

    const recRow = $("recorder-row");
    if (data.recorder) {
      recRow.hidden = false;
      const dropped = Number(data.recorder.frames_dropped || 0);
      $("badge-recorder").textContent = dropped ? "On, some missed" : "On";
      $("badge-recorder").className = `badge ${dropped ? "badge--warn" : "badge--cobalt"}`;
      $("recorder-note").textContent = `${withCommas(String(data.recorder.frames_written))} frames${dropped ? `, ${withCommas(String(dropped))} dropped` : ""}`;
    } else {
      recRow.hidden = true;
    }

    // Controls
    const controls = data.controls || {};
    $("btn-pause").disabled = !controls.can_pause;
    $("btn-pause").title = controls.can_pause
      ? "Pause new entries across active strategies"
      : "Available when running a live Arena";

    $("btn-resume").hidden = !controls.can_resume;
    $("btn-resume").disabled = !controls.can_resume;

    $("btn-stop").disabled = !controls.can_stop;
    $("btn-stop").title = controls.can_stop
      ? "Finish active markets cleanly and exit"
      : "Available when running a live Arena";

    const btnSave = $("btn-save-strategy");
    btnSave.disabled = !controls.can_save_strategy;
    const saveHint = $("save-hint");
    if (controls.can_save_strategy) {
      btnSave.title = "Save validated strategy JSON to the strategies folder";
      saveHint.textContent = "Checks for existing files before overwriting.";
    } else {
      const reason =
        controls.save_disabled_reason ||
        "Saving is disabled (set METTEN_HTTP_ALLOW_SAVE=1 with a writable strategies mount).";
      btnSave.title = reason;
      saveHint.textContent = reason;
    }

    // Sidebar Market Feeds
    const sourceList = (data.sources && data.sources.sources) || [];
    const openCount = sourceList.filter((s) => s.connection === "open").length;
    const sourcesWrap = $("feed-sources");
    sourcesWrap.replaceChildren();
    const expected = ["kalshi", "brti", "coinbase", "kraken"];
    const byName = new Map(sourceList.map((s) => [s.source, s]));
    for (const key of expected) {
      const info = byName.get(key) || { source: key, connection: "disconnected" };
      const cls = classifySourceConnection(info.connection);
      const row = el("div", { class: "feed-row", "data-state": cls.state });
      const nameSpan = el("span", { class: "feed-name" });
      const dotCls = cls.state === "open" ? "dot dot--open" : cls.state === "refused" ? "dot dot--loss" : cls.state === "warn" ? "dot dot--warn" : "dot";
      nameSpan.appendChild(el("span", { class: dotCls }));
      const label = key === "brti" ? "CF index" : key.charAt(0).toUpperCase() + key.slice(1);
      nameSpan.appendChild(document.createTextNode(label));
      row.appendChild(nameSpan);
      row.appendChild(el("span", { class: "feed-state" }, cls.label));
      sourcesWrap.appendChild(row);
    }

    renderMarketClock();

    // Standby callout visibility
    $("standby-callout").hidden = liveStrategies.length > 0 || Boolean(state.overviewReplayOutcomes);

    if (state.overviewReplayOutcomes) {
      const replayScores = state.overviewReplayOutcomes.map((o) => ({
        ...o.report,
        cash_usd: o.report.ending_cash_usd,
      }));
      renderOverviewFromList(replayScores, {
        isReplayPreview: true,
        openFeedsCount: openCount,
        totalFeeds: sourceList.length || 4,
      });
    } else {
      renderOverviewFromList(liveStrategies, {
        isReplayPreview: false,
        openFeedsCount: openCount,
        totalFeeds: sourceList.length || 4,
      });
    }

    syncStrategySelector(liveStrategies);
    loadDaily(liveStrategies);

    syncPanels();

    const serverStamp = data.server_utc_ms
      ? timeFormatter.format(new Date(Number(data.server_utc_ms)))
      : timeFormatter.format(new Date(state.lastUpdatedMs));
    $("footer-updated").textContent =
      data.runtime_state === "live_arena" ? `Updated ${serverStamp}` : `Not running · ${serverStamp}`;
  }

  function renderArenaTableIfChanged(strategies, isReplayPreview) {
    const key = JSON.stringify({
      selected: isReplayPreview ? state.overviewChartSlug : state.selectedSlug,
      isReplayPreview,
      strategies,
    });
    if (key === state.lastArenaRenderKey) return;
    state.lastArenaRenderKey = key;

    const tbody = $("arena-tbody");
    tbody.replaceChildren();
    if (!strategies.length) {
      const tr = tableRow();
      tr.appendChild(el("td", { role: "cell", colspan: "9", class: "empty-cell" }, "No strategies have run here yet."));
      tbody.appendChild(tr);
      return;
    }

    for (const s of strategies) {
      const selected = isReplayPreview
        ? s.slug === state.overviewChartSlug
        : state.journalMode === "arena" && s.slug === state.selectedSlug;
      const tr = tableRow({ "data-slug": s.slug, "data-selected": selected ? "true" : "false" });

      const tdName = tableCell("Strategy");
      const box = el("div", { class: "strat-cell" });
      box.appendChild(el("span", { class: "strat-name" }, s.name));
      const meta = el("div", { class: "strat-meta" });
      const stateCls = s.error || s.control_state === "unresolved"
        ? "badge--loss"
        : ["running", "collecting", "active", "waiting"].includes(s.control_state)
          ? "badge--gain"
          : s.control_state === "paused" || s.control_state === "stopping_after_market"
            ? "badge--warn"
            : "";
      meta.appendChild(el("span", { class: `badge ${isReplayPreview && !s.error ? "" : stateCls}` }, s.error ? "Error" : isReplayPreview ? "Replay" : plainWords(s.control_state)));
      meta.appendChild(el("span", { translate: "no" }, isReplayPreview ? s.slug : `${s.slug} · ${s.control_state}`));
      box.appendChild(meta);
      if (s.error) box.appendChild(el("span", { class: "kpi-note text-loss" }, s.error));
      tdName.appendChild(box);
      tr.appendChild(tdName);

      const netVal = parseFixed1e8(String(s.settled_net_usd || "0"));
      tr.appendChild(tableCell("Profit / loss", formatUsd1e8(netVal, true), netVal > 0n ? "num num--pos" : netVal < 0n ? "num num--neg" : "num"));
      tr.appendChild(tableCell("Biggest drop", formatUsdString(s.max_drawdown_usd || "0.00", false), "num"));
      tr.appendChild(tableCell("Cash", formatUsdString(s.cash_usd || s.ending_cash_usd, false), "num"));
      tr.appendChild(tableCell("Bought / tries", `${s.markets_traded || 0} / ${s.attempts || 0}`, "num"));

      // Win rate with subtle visual proportion bar
      const tdWin = tableCell("Win rate", null, "num");
      const decided = Number(s.wins || 0) + Number(s.losses || 0);
      if (decided > 0 && s.win_rate_pct) {
        const winWrap = el("div", { class: "win-cell" });
        winWrap.appendChild(el("span", null, `${formatCompactPct(s.win_rate_pct)} (${s.wins}–${s.losses})`));
        const bar = el("span", { class: "win-bar", "aria-hidden": "true" });
        const fill = el("span", { class: "win-bar-fill" });
        fill.style.width = `${Math.round((Number(s.wins) * 100) / decided)}%`;
        bar.appendChild(fill);
        winWrap.appendChild(bar);
        tdWin.appendChild(winWrap);
      } else {
        tdWin.textContent = "—";
      }
      tr.appendChild(tdWin);

      tr.appendChild(tableCell("Fees", formatUsdString(s.total_fees_usd, false), "num"));

      const top = topSkipReason(s.skip_reasons);
      const tdSkip = tableCell("Usual reason not bought", top ? null : "None");
      if (top) tdSkip.appendChild(withCode(`${plainWords(top[0])} (${top[1]})`, top[0]));
      tr.appendChild(tdSkip);

      const tdAct = tableCell("Trades", null, "num");
      const btn = el("button", { type: "button", class: "btn btn--sm", "aria-label": `Trades of ${s.name}` }, "Trades");
      btn.addEventListener("click", () => {
        if (isReplayPreview && state.overviewReplayOutcomes) {
          const match = state.overviewReplayOutcomes.find((o) => o.report.slug === s.slug);
          if (match) {
            state.overviewChartSlug = s.slug;
            renderOverviewChartForOutcome(match);
            showReplayInJournal(match, state.overviewReplayMeta.recordingPath, true);
          }
        } else {
          selectStrategy(s.slug, true);
        }
      });
      tdAct.appendChild(btn);
      tr.appendChild(tdAct);
      tbody.appendChild(tr);
    }
  }

  function renderOverviewChartForOutcome(outcome) {
    $("overview-chart-title").textContent = `Profit Over Time: ${outcome.report.name}`;
    $("overview-chart-meta").textContent = `${formatUsdString(outcome.report.settled_net_usd, true)} net · ${formatUsdString(outcome.report.max_drawdown_usd, false)} biggest drop`;
    renderEquityChart($("overview-chart-wrap"), outcome.markets, "No settled trades in this replay.", { width: 920, height: 196 });
  }

  function syncStrategySelector(strategies) {
    const select = $("journal-strategy-select");
    const existing = Array.from(select.options).map((o) => o.value);
    const next = strategies.map((s) => s.slug);
    if (existing.length !== next.length || existing.some((s, i) => s !== next[i])) {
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
      if (!strategies.some((s) => s.slug === state.selectedSlug)) {
        state.selectedSlug = strategies[0].slug;
        state.journalRun = null;
      }
      select.value = state.selectedSlug;
    }
    if (state.journalMode === "arena") renderSkipBar();
  }

  function renderSkipBar(overrideSkipReasons) {
    const wrap = $("skip-bar");
    wrap.replaceChildren();
    let skipMap = overrideSkipReasons;
    // The status answer counts these for the current run only.
    if (!skipMap && state.journalRun) return;
    if (!skipMap) {
      const strategies = (state.status && state.status.scorecard && state.status.scorecard.strategies) || [];
      const active = strategies.find((s) => s.slug === state.selectedSlug);
      skipMap = active && active.skip_reasons;
    }
    if (!skipMap) return;
    const entries = Object.entries(skipMap).sort((a, b) => Number(b[1]) - Number(a[1]));
    if (!entries.length) {
      wrap.appendChild(el("span", { class: "kpi-note" }, "It has not passed on any market yet."));
      return;
    }
    for (const [reason, count] of entries) {
      wrap.appendChild(reasonChip(reason, count));
    }
  }

  function selectStrategy(slug, openJournalView) {
    state.journalMode = "arena";
    $("badge-journal-origin").hidden = true;
    $("btn-exit-replay").hidden = true;
    const stratField = $("journal-strategy-select").closest(".field-group");
    if (stratField) stratField.hidden = false;
    state.selectedSlug = slug;
    state.journalRun = null;
    $("journal-strategy-select").value = slug;
    state.lastArenaRenderKey = "";
    if (state.status && state.status.scorecard) {
      renderArenaTableIfChanged(state.status.scorecard.strategies || [], false);
    }
    renderSkipBar();
    syncPanels();
    renderJournalTable();
    if (openJournalView) switchView("journal");
  }

  const RETRY_MS = 30000;
  const ANSWER_LIMIT_MS = 60000;

  // One panel's list, read page by page, newest first. It owns everything about its loading and has
  // at most one request open; `step` alone decides what to ask next. At rest it is in one of:
  //   loading: a request is open;
  //   shown:   `data` was read for the latest figures;
  //   old:     `data` was read for earlier figures, `error` says why and a retry is planned;
  //   failed:  there is no `data`, `error` says why and a retry is planned.
  // While its panel is hidden it asks nothing, and catches up once it is needed again.
  // `join(data, page)` adds an earlier page, or gives null if the page is not part of `data`.
  function pagedList({ url, first, join, render, failed }) {
    let asked = null; // the target last asked for: whose list this is
    let shown = null; // the target `data` turned out to belong to
    let figures = null; // the figures the list should match, and those it was read for
    let readFor = null;
    let needed = false;
    let request = null;
    let retryAt = 0;
    const list = {
      data: null,
      error: "",
      more: false, // an earlier page was asked for and has not come yet
      get loading() { return Boolean(request); },
      get old() { return readFor !== figures; },
      get needed() { return needed; },
      // Says whose list is needed, for which figures.
      sync(isNeeded, target, wanted) {
        needed = isNeeded;
        if (target !== asked) {
          asked = target;
          if (target !== shown) clear();
        }
        if (wanted !== figures) {
          figures = wanted;
          retryAt = 0;
          if (request) render(list);
        }
        step();
      },
      // Reads the first page again now, in place of any request still open.
      refresh() {
        drop();
        readFor = null;
        retryAt = 0;
        step();
      },
      // Asks for the page after the last one shown. Old figures are read again before it.
      loadMore() {
        list.more = true;
        retryAt = 0;
        step();
      },
      tick() {
        if (request && Date.now() - request.at > ANSWER_LIMIT_MS) {
          drop();
          fail(new Error("no answer within a minute"));
        }
        step();
      },
    };

    function drop() {
      if (request) request.controller.abort();
      request = null;
    }

    function clear() {
      drop();
      Object.assign(list, { data: null, error: "", more: false });
      shown = asked;
      readFor = null;
      retryAt = 0;
      render(list);
    }

    function fail(err) {
      const again = Boolean(list.error);
      list.error = err.message;
      retryAt = Date.now() + RETRY_MS;
      render(list);
      if (failed && !again) failed(err);
    }

    function step() {
      if (!needed || request || Date.now() < retryAt) return;
      if (!list.old) {
        list.more = Boolean(list.more && list.data.cursor);
        if (!list.more) return;
      }
      const before = list.old ? null : list.data.cursor;
      const mine = { at: Date.now(), controller: new AbortController(), figures };
      request = mine;
      render(list);
      fetchJson(url(asked, before), mine.controller.signal).then(
        (page) => { if (request === mine) accept(page, before, mine.figures); },
        (err) => { if (request === mine) { request = null; fail(err); } }
      );
    }

    function accept(page, before, readNow) {
      request = null;
      const data = before ? join(list.data, page) : first(list.data, page);
      if (!data) {
        clear();
      } else {
        list.data = data;
        list.error = "";
        shown = data.target || asked;
        if (before) list.more = false;
        else readFor = readNow;
        render(list);
      }
      step();
    }
    return list;
  }

  async function fetchJson(url, signal) {
    const res = await fetch(url, { headers: { Accept: "application/json" }, signal });
    const data = await res.json().catch(() => null);
    if (!res.ok || !data) throw new Error((data && data.error) || `HTTP ${res.status}`);
    return data;
  }

  // Lists are named "strategy" or "strategy/run".
  const marketsTarget = (slug, run) => `${slug}/${run || ""}`;
  const apiPath = (target, list, params) => {
    const query = params.filter(([, value]) => value).map(([key, value]) => `${key}=${encodeURIComponent(value)}`);
    return `/api/strategies/${encodeURIComponent(target.split("/")[0])}/${list}${query.length ? `?${query.join("&")}` : ""}`;
  };
  const marketsPage = (_, page) => ({
    // The answer may already be of a newer run than the status answer named.
    target: page.run && page.run.run_id ? marketsTarget(page.slug, page.run.run_id) : "",
    name: page.name, live: page.mode === "live", rows: page.markets || [], cursor: page.next_cursor || null,
  });
  const marketsList = (ofPastRun) => pagedList({
    url: (target, before) => apiPath(target, "history", [["run", ofPastRun && target.split("/")[1]], ["before", before]]),
    first: marketsPage,
    join(data, page) {
      const next = marketsPage(null, page);
      if (next.target !== data.target) return null;
      const seen = new Set(data.rows.map((row) => String(row.paper_market_id)));
      return { ...next, rows: [...data.rows, ...next.rows.filter((row) => !seen.has(String(row.paper_market_id)))] };
    },
    render(list) {
      if (list === currentMarkets) renderCurrentChart();
      if (list === journalMarkets()) renderJournalTable();
    },
    failed: (err) => showBanner(`Unable to load journal for ${state.selectedSlug}: ${err.message}`, "loss"),
  });
  const currentMarkets = marketsList(false); // the journal's and the overview chart's
  const pastMarkets = marketsList(true);
  const journalMarkets = () => (state.journalMode !== "arena" ? null : state.journalRun ? pastMarkets : currentMarkets);

  // Past runs are read only while the journal shows them.
  const runsList = pagedList({
    url: (target, before) => apiPath(target, "runs", [["before", before]]),
    first(data, page) {
      const merged = mergeRuns(data, page);
      return { ...merged, cursor: merged.next_cursor };
    },
    join: (data, page) => (page.current_run_id === data.current_run_id ? { ...page, cursor: page.next_cursor, runs: [...data.runs, ...page.runs] } : null),
    render: () => renderRuns(),
  });

  // Tells every list whose figures its panel needs now. Called when that may have changed.
  function syncPanels() {
    const arena = state.journalMode === "arena";
    $("record-panel").hidden = $("runs-panel").hidden = !arena;
    const strategies = (state.status && state.status.scorecard && state.status.scorecard.strategies) || [];
    const score = strategies.find((s) => s.slug === state.selectedSlug) || state.lastScore;
    if (!score || score.slug !== state.selectedSlug) return;
    state.lastScore = score;
    const figures = strategySignature(score);
    const overview = state.activeView === "arena";
    const past = arena && state.journalRun;
    currentMarkets.sync(overview || (arena && !past), marketsTarget(score.slug, score.run_id), figures);
    pastMarkets.sync(Boolean(past), past ? marketsTarget(score.slug, past) : "", "");
    runsList.sync(arena && state.activeView === "journal", score.slug, figures);
  }

  // What stands in place of the rows, and what warns that rows shown may be old.
  const emptyNote = (list) => (list.data ? "" : list.error ? "These markets could not be loaded. Trying again soon." : list.loading ? "Loading…" : "Not loaded yet.");
  const oldNote = (list) => (list.data && list.error ? (list.old ? "These markets may be old: they could not be refreshed. Trying again soon." : "Earlier markets could not be loaded. Trying again soon.") : "");

  function renderCurrentChart() {
    if (state.overviewReplayOutcomes || !state.lastScore) return;
    const { data, old } = currentMarkets;
    $("overview-chart-title").textContent = `Profit Over Time: ${data ? data.name : state.lastScore.name}`;
    $("overview-chart-meta").textContent = !data ? "" : (old && oldNote(currentMarkets)) || (data.cursor
      ? `Latest ${data.rows.length} markets only, counted from $0.00`
      : "Adds up each finished market");
    renderEquityChart($("overview-chart-wrap"), data ? data.rows : [], emptyNote(currentMarkets) || "No finished trades yet for this strategy.");
  }

  function showReplayInJournal(outcome, recordingPath, openJournalView) {
    state.journalMode = "replay";
    state.replayRows = Array.isArray(outcome.markets) ? outcome.markets : [];
    state.journalRun = null;
    syncPanels();

    const badge = $("badge-journal-origin");
    badge.hidden = false;
    badge.textContent = "Replay, not live";

    const hasArena =
      state.status &&
      state.status.scorecard &&
      Array.isArray(state.status.scorecard.strategies) &&
      state.status.scorecard.strategies.length > 0;
    $("btn-exit-replay").hidden = !hasArena;
    const stratField = $("journal-strategy-select").closest(".field-group");
    if (stratField) stratField.hidden = true;
    $("journal-subtitle").textContent = `${outcome.report.name}, replayed on ${recordingPath}`;
    renderSkipBar(outcome.report.skip_reasons || {});
    renderJournalTable();
    if (openJournalView) switchView("journal");
  }

  // Shows the markets of one past run, or of the current run for null.
  function openRun(run) {
    state.journalRun = run;
    syncPanels();
    renderSkipBar();
    renderJournalTable();
  }

  const startedText = (ms) => (ms ? runTimeFormatter.format(new Date(ms)) : "Not saved");
  const signClass = (usd) => {
    const value = usd === null ? 0n : parseFixed1e8(usd);
    return value > 0n ? "num num--pos" : value < 0n ? "num num--neg" : "num";
  };

  function runsNote({ data, error, old, loading }) {
    if (!data && error) return `Past runs could not be loaded: ${error}. Trying again soon.`;
    if (!data) return loading ? "Loading…" : "Not loaded yet.";
    if (!error) return recordNote(data);
    return old
      ? `Past runs could not be loaded, so these figures may be old: ${error}. Trying again soon.`
      : `Earlier runs could not be loaded: ${error}. Trying again soon.`;
  }

  function renderRuns() {
    const data = runsList.data;
    const note = runsNote(runsList);
    const now = currentRunId();
    if ($("record-note").textContent !== note) $("record-note").textContent = note;
    const record = $("record-tbody");
    const list = $("runs-tbody");
    record.replaceChildren();
    const more = $("btn-more-runs");
    const listed = list.children.length;
    const onMore = document.activeElement === more;
    more.hidden = !(data && data.next_cursor);
    $("runs-count").textContent = data ? `${data.runs.length} of ${data.all_time.runs} runs shown` : "";
    const count = (value) => (value === null || value === undefined ? "—" : String(value));
    const empty = (tbody) => {
      const tr = tableRow();
      tr.appendChild(el("td", { role: "cell", colspan: "7", class: "empty-cell" }, data && !data.all_time.runs ? "No runs recorded yet." : "—"));
      tbody.appendChild(tr);
    };

    const rows = data ? recordRows(data, now) : [];
    if (!rows.length) empty(record);
    for (const row of rows) {
      const tr = tableRow();
      const name = tableCell("Counted");
      name.appendChild(el("strong", null, row.label));
      name.appendChild(el("span", { class: "code-note" }, row.note));
      tr.appendChild(name);
      tr.appendChild(tableCell("Profit / loss", formatUsdString(row.net, true), signClass(row.net)));
      tr.appendChild(tableCell("Settled trades", count(row.settled), "num"));
      tr.appendChild(tableCell("Won–lost", row.settled ? `${row.wins}–${row.losses}` : "—", "num"));
      tr.appendChild(tableCell("Fees", formatUsdString(row.fees, false), "num"));
      tr.appendChild(tableCell("Not settled yet", count(row.unsettled), "num"));
      tr.appendChild(tableCell("First started", startedText(row.since)));
      record.appendChild(tr);
    }

    if (!data || !data.runs.length) {
      state.runRows.clear();
      list.replaceChildren();
      return empty(list);
    }
    // Rows stay in place and only their cells change, so a reader keeps the button they are on.
    const kept = new Set(data.runs.map((run) => state.runRows.get(run.run_id)));
    for (const tr of [...list.children]) if (!kept.has(tr)) list.removeChild(tr);
    for (const id of [...state.runRows.keys()]) if (!data.runs.some((run) => run.run_id === id)) state.runRows.delete(id);
    data.runs.forEach((run, i) => {
      const current = run.run_id === now;
      const ending = runEnding(run);
      const tr = state.runRows.get(run.run_id) || runRow(run.run_id);
      state.runRows.set(run.run_id, tr);
      if (list.children[i] !== tr) list.insertBefore(tr, list.children[i] || null);
      const name = tableCell("Run");
      name.appendChild(el("strong", null, `Run ${run.run_id}${current ? (typeof ending.ended === "string" ? ", current" : ", latest") : ""}`));
      name.appendChild(el("span", { class: "code-note" }, run.strategy_version_id ? `strategy version ${run.strategy_version_id}` : "strategy version not known"));
      const why = tableCell("Why it ended");
      why.appendChild(withCode(ending.why, ending.code));
      const cells = [
        name,
        tableCell("Started", startedText(run.started_utc_ms)),
        tableCell("Ended", typeof ending.ended === "string" ? ending.ended : startedText(ending.ended)),
        why,
        tableCell("Trades made", run.unsettled_trades ? `${run.trades} (${run.unsettled_trades} not settled)` : count(run.trades), "num"),
        tableCell("Profit / loss", formatUsdString(run.settled_net_usd, true), signClass(run.settled_net_usd)),
      ];
      cells.forEach((cell, n) => tr.replaceChild(cell, tr.children[n]));
      tr.children[cells.length].children[0].disabled = Boolean(run.error);
    });
    // The button goes with the last page; a keyboard user goes on at the first run it brought.
    if (onMore && more.hidden && list.children[listed]) list.children[listed].children[6].children[0].focus();
    renderJournalRun();
  }

  // A run's row, its cells still empty and its button in the last one.
  function runRow(id) {
    const tr = tableRow();
    for (let n = 0; n < 6; n += 1) tr.appendChild(tableCell(""));
    const act = tableCell("Markets", null, "num");
    const btn = el("button", { type: "button", class: "btn btn--sm", "aria-label": `Markets of run ${id}` }, "Markets");
    btn.addEventListener("click", () => {
      openRun(id === currentRunId() ? null : id);
      $("journal-run-title").scrollIntoView({ block: "start" });
      $("journal-run-title").focus({ preventScroll: true });
    });
    act.appendChild(btn);
    tr.appendChild(act);
    return tr;
  }

  // The newer of what the status answer and the list say: after a restart one of them is behind.
  function currentRunId() {
    const known = [state.lastScore && state.lastScore.run_id, runsList.data && runsList.data.current_run_id];
    return known.filter(Boolean).sort((a, b) => Number(b) - Number(a))[0];
  }

  // Names the run whose markets are shown, and marks it in the list.
  function renderJournalRun() {
    const replay = state.journalMode !== "arena";
    const past = state.journalRun;
    $("journal-run-title").textContent = replay ? "Markets in This Replay" : past ? `Markets in Run ${past}` : "Markets in the Current Run";
    $("btn-current-run").hidden = replay || !past;
    for (const [id, tr] of state.runRows) {
      tr.dataset.selected = !replay && id === (past || currentRunId()) ? "true" : "false";
    }
  }

  function renderJournalTable() {
    renderJournalRun();
    const tbody = $("journal-tbody");
    tbody.replaceChildren();
    const list = journalMarkets();
    const all = list ? (list.data ? list.data.rows : []) : state.replayRows;
    const filtered = filterJournalMarkets(all, state.filter);
    if (list && state.lastScore) {
      const { data } = list;
      const of = data ? `${data.name}, ${data.live ? "real money" : "paper money"}` : state.lastScore.name;
      $("journal-subtitle").textContent = [of, oldNote(list)].filter(Boolean).join(". ");
    }
    $("nav-count-journal").textContent = String(all.length);
    $("journal-count").textContent = `${filtered.length} ${filtered.length === 1 ? "market" : "markets"} shown`;
    $("btn-load-more").hidden = !(list && list.data && list.data.cursor);

    if (!filtered.length) {
      const tr = tableRow();
      const empty = (list && emptyNote(list)) || (all.length ? "No markets match this filter." : state.journalRun ? "No markets recorded in this run." : "No markets recorded yet.");
      tr.appendChild(el("td", { role: "cell", colspan: "9", class: "empty-cell" }, empty));
      tbody.appendChild(tr);
      return;
    }

    for (const row of filtered) {
      const tr = tableRow({ "data-ordered": Number(row.attempt_count || 0) > 0 ? "true" : "false" });
      const marketTd = tableCell("Market", row.source_market_id, "mono-cell");
      marketTd.setAttribute("translate", "no");
      tr.appendChild(marketTd);

      const openedMs = Number(row.open_utc_ms || 0);
      tr.appendChild(tableCell("Opened", openedMs > 0 ? dateTimeFormatter.format(new Date(openedMs)) : "—"));

      const outcomeTd = tableCell("What happened");
      const blocked = row.risk_block ? `. ${plainWords(row.risk_block)}` : "";
      outcomeTd.appendChild(withCode(`${plainWords(row.reason)}${blocked}`, describeOutcome(row)));
      tr.appendChild(outcomeTd);

      const sideTd = tableCell("Side");
      if (row.side === "yes" || row.side === "no") {
        sideTd.appendChild(el("span", { class: `side-pill side-pill--${row.side}` }, row.side));
      } else {
        sideTd.textContent = "—";
      }
      tr.appendChild(sideTd);

      tr.appendChild(tableCell("Price", formatContractCents1e6(row.price), "num"));

      const orderTd = tableCell("Order (tries)", row.attempt_state ? null : row.attempt_count || "0", "num");
      if (row.attempt_state) orderTd.appendChild(withCode(`${plainWords(row.attempt_state)} (${row.attempt_count || "0"})`, row.attempt_state));
      tr.appendChild(orderTd);
      tr.appendChild(tableCell("Contracts", row.filled_quantity || "0", "num"));
      tr.appendChild(tableCell("Fees", formatEngineRaw1e8(totalFee(row), false), "num"));

      const netBig = realizedNet(row);
      const netCls = netBig === null ? "num" : netBig > 0n ? "num num--pos" : netBig < 0n ? "num num--neg" : "num";
      tr.appendChild(tableCell("Profit / loss", formatEngineRaw1e8(netBig, true), netCls));
      tbody.appendChild(tr);
    }
  }

  function pollStatus() {
    state.polling ??= fetchStatus().finally(() => { state.polling = null; });
    return state.polling;
  }

  async function fetchStatus() {
    const answered = [...state.unsettled].filter((press) => press.answered);
    try {
      const res = await fetch("/api/status", { headers: { Accept: "application/json" } });
      if (!res.ok) throw new Error(`HTTP ${res.status}`);
      const data = await res.json();
      if (!data.controls) throw new Error(data.error || "status not available");
      try {
        renderStatus(data);
      } catch (renderErr) {
        showBanner(`Display update error: ${renderErr.message}`, "warn");
      }
      if (state.pauseSummary === PAUSE_STATE_UNREAD) {
        state.pauseSummary = pauseSummary(data.controls);
        renderBanner();
      }
      for (const press of answered) state.unsettled.delete(press);
      return true;
    } catch (err) {
      $("badge-runtime").textContent = "Offline";
      $("badge-runtime").className = "badge badge--loss";
      $("ticker-dot").className = "dot dot--loss";
      showRunState({
        title: "Not connected",
        tone: "loss",
        detail: state.status
          ? `This page cannot reach Metten. Numbers are from ${timeFormatter.format(new Date(state.lastUpdatedMs))}. Trying again.`
          : "This page cannot reach Metten. Trying again.",
      });
      $("footer-updated").textContent = `Offline · ${err.message}`;
      return false;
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
        const preferred = state.catalog.find((s) => s.slug === "reversal-2tick") || state.catalog[0];
        $("inspector-json").value = preferred.json;
        preset.value = preferred.slug;
        updateEditorGutter();
        validateStrategyJson();
      }
    } catch {}
  }

  function markValidationStale() {
    const chip = $("readout-status");
    if (chip.textContent === "200 Valid" || chip.textContent.includes("Invalid")) {
      chip.textContent = "Edited";
      chip.className = "badge badge--warn";
      $("inspector-help").dataset.tone = "warn";
      $("inspector-help").textContent = "Strategy edited. Validate or run Fast Replay to test your changes.";
    }
  }

  async function validateStrategyJson() {
    const editor = $("inspector-json");
    const help = $("inspector-help");
    const chip = $("readout-status");
    const body = $("readout-body");
    const raw = editor.value.trim();
    if (!raw) {
      editor.setAttribute("aria-invalid", "true");
      help.dataset.tone = "error";
      help.textContent = "Strategy JSON is empty. Select a preset or paste JSON first.";
      return false;
    }

    chip.textContent = "Checking…";
    chip.className = "badge";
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
        chip.textContent = "200 Valid";
        chip.className = "badge badge--gain";

        const meta = el("div", { class: "action-row" });
        meta.appendChild(el("span", { class: "badge badge--cobalt" }, data.support_profile));
        meta.appendChild(el("span", { class: "badge" }, `Reserve: ${data.planned_bytes} B`));
        for (const src of data.sources || []) {
          meta.appendChild(el("span", { class: "badge", translate: "no" }, src));
        }
        body.appendChild(meta);

        const lines = String(data.explanation || "")
          .split(/\r?\n/)
          .map((l) => l.trim())
          .filter(Boolean);
        const ol = el("ol", { class: "rule-list" });
        for (const line of lines) ol.appendChild(el("li", null, line));
        body.appendChild(ol);
        return true;
      } else {
        editor.setAttribute("aria-invalid", "true");
        help.dataset.tone = "error";
        help.textContent = "Validation failed. Open the Engine Rules tab to review exact rule errors.";
        chip.textContent = `${res.status} Invalid`;
        chip.className = "badge badge--loss";
        switchLabSubtab("rules");

        const ul = el("ul", { class: "error-list" });
        const errors = data.errors || [{ path: "$", code: "invalid", message: data.error || "Invalid JSON" }];
        for (const err of errors) {
          ul.appendChild(el("li", { class: "error-item" }, `${err.path || "$"} [${err.code || "error"}]: ${err.message}`));
        }
        body.appendChild(ul);
        return false;
      }
    } catch (err) {
      help.dataset.tone = "error";
      help.textContent = `Validation request failed: ${err.message}`;
      chip.textContent = "Error";
      chip.className = "badge badge--loss";
      return false;
    }
  }

  function renderSingleReplayOutcome(outcome, recording, disclaimer) {
    const r = outcome.report;
    const chip = $("replay-status");
    const body = $("replay-body");
    body.replaceChildren();
    switchLabSubtab("replay");

    if (r.error) {
      chip.textContent = "Error";
      chip.className = "badge badge--loss";
      body.appendChild(el("div", { class: "error-item" }, r.error));
      $("lab-chart-wrap").replaceChildren();
      return;
    }

    chip.textContent = `${r.elapsed_ms} ms · ${recording.frames_loaded} frames`;
    chip.className = "badge badge--gain";

    const netVal = parseFixed1e8(String(r.settled_net_usd || "0"));
    const grid = el("div", { class: "replay-grid" });
    const add = (label, value, sign) => {
      const cell = el("div", { class: "replay-metric" });
      cell.appendChild(el("span", { class: "replay-metric-label" }, label));
      const attrs = { class: "replay-metric-value" };
      if (sign) attrs["data-sign"] = sign;
      cell.appendChild(el("span", attrs, value));
      grid.appendChild(cell);
    };
    add("Realized Net", formatUsd1e8(netVal, true), netVal > 0n ? "pos" : netVal < 0n ? "neg" : "");
    add("Max Drawdown", formatUsdString(r.max_drawdown_usd, false));
    add("Ending Cash", formatUsdString(r.ending_cash_usd, false));
    add("Filled / Attempts", `${r.markets_traded} / ${r.attempts}`);
    add("Win Rate", r.win_rate_pct ? `${r.win_rate_pct}% (${r.wins}–${r.losses})` : "—");
    add("Fees Paid", formatUsdString(r.total_fees_usd, false));
    body.appendChild(grid);

    const chips = el("div", { class: "action-row" });
    chips.appendChild(el("span", { class: "badge" }, `${r.markets_seen} markets seen`));
    chips.appendChild(el("span", { class: "badge" }, `${r.full_fills}F · ${r.partial_fills}P · ${r.zero_fills}Z`));
    if (Number(r.unsettled_markets || 0) > 0) {
      chips.appendChild(el("span", { class: "badge badge--warn" }, `${r.unsettled_markets} unsettled`));
    }
    for (const [reason, count] of Object.entries(r.skip_reasons || {})) {
      chips.appendChild(reasonChip(reason, count));
    }
    body.appendChild(chips);

    const jumpBtn = el("button", { type: "button", class: "btn btn--sm btn--primary" }, "Inspect Trades in Market Journal");
    jumpBtn.addEventListener("click", () => showReplayInJournal(outcome, recording.path, true));
    body.appendChild(jumpBtn);

    body.appendChild(el("p", { class: "disclaimer-note" }, disclaimer || "Deterministic replay never proves live fills."));
    renderEquityChart($("lab-chart-wrap"), outcome.markets, "No settled trades in this replay.", { width: 540, height: 172 });
  }

  function renderBenchmarkBody(data) {
    const list = data.results || [];
    const chip = $("replay-status");
    const body = $("benchmark-body");
    body.replaceChildren();
    chip.textContent = `${list.length} strategies · ${data.total_elapsed_ms} ms`;
    chip.className = "badge badge--gain";

    const scroll = el("div", { class: "table-scroll" });
    const table = el("table", { class: "data-table", role: "table" });
    const thead = el("thead", { role: "rowgroup" });
    const hr = tableRow();
    for (const [label, cls] of [["Strategy", null], ["Profit / Loss", "num"], ["Biggest Drop", "num"], ["Win Rate", "num"], ["Trades", "num"]]) {
      hr.appendChild(el("th", { scope: "col", role: "columnheader", class: cls }, label));
    }
    thead.appendChild(hr);
    table.appendChild(thead);

    const tbody = el("tbody", { role: "rowgroup" });
    for (const outcome of list) {
      const r = outcome.report;
      const tr = tableRow();
      const nameTd = tableCell("Strategy");
      const cell = el("div", { class: "strat-cell" });
      cell.appendChild(el("span", { class: "strat-name", translate: "no" }, r.slug));
      cell.appendChild(el("span", { class: "strat-meta" }, `${r.markets_traded}/${r.attempts} filled · ${r.elapsed_ms} ms`));
      nameTd.appendChild(cell);
      tr.appendChild(nameTd);

      const netVal = parseFixed1e8(String(r.settled_net_usd || "0"));
      tr.appendChild(tableCell("Profit / loss", formatUsd1e8(netVal, true), netVal > 0n ? "num num--pos" : netVal < 0n ? "num num--neg" : "num"));
      tr.appendChild(tableCell("Biggest drop", formatUsdString(r.max_drawdown_usd, false), "num"));
      tr.appendChild(tableCell("Win rate", r.win_rate_pct ? `${r.wins}–${r.losses} (${r.win_rate_pct}%)` : "—", "num"));

      const btnTd = tableCell("Trades", null, "num");
      const btn = el("button", { type: "button", class: "btn btn--sm", "aria-label": `Trades of ${r.slug}` }, "Trades");
      btn.addEventListener("click", () => showReplayInJournal(outcome, data.recording.path, true));
      btnTd.appendChild(btn);
      tr.appendChild(btnTd);
      tbody.appendChild(tr);
    }
    table.appendChild(tbody);
    scroll.appendChild(table);
    body.appendChild(scroll);
    body.appendChild(el("p", { class: "disclaimer-note" }, data.disclaimer || "Deterministic replay never proves live fills."));
  }

  async function runFastReplay() {
    const raw = $("inspector-json").value.trim();
    const recording = $("inspector-recording").value || "sample:btc15m-reversal";
    const slug = $("inspector-preset").value || $("inspector-slug").value.trim() || "custom";
    const btn = $("btn-replay");
    if (!raw) {
      $("inspector-help").dataset.tone = "error";
      $("inspector-help").textContent = "Paste or select a strategy JSON before running Fast Replay.";
      return;
    }

    btn.disabled = true;
    btn.querySelector("span").textContent = "Replaying…";
    $("replay-status").textContent = "Running…";
    $("replay-status").className = "badge badge--cobalt";

    try {
      const res = await fetch("/api/strategies/replay", {
        method: "POST",
        headers: { "Content-Type": "application/json", Accept: "application/json" },
        body: JSON.stringify({ slug, json: raw, recording }),
      });
      const data = await res.json();
      if (!res.ok) {
        $("replay-status").textContent = `${res.status} Failed`;
        $("replay-status").className = "badge badge--loss";
        if (data.errors) validateStrategyJson();
        else showBanner(data.error || `Replay failed (HTTP ${res.status})`, "loss");
        return;
      }
      renderSingleReplayOutcome(data.result, data.recording, data.disclaimer);
      showReplayInJournal(data.result, data.recording.path, false);
      $("inspector-help").dataset.tone = "ok";
      $("inspector-help").textContent = `Replay completed in ${data.total_elapsed_ms} ms (${data.result.report.markets_traded} markets filled).`;
    } catch (err) {
      showBanner(`Fast Replay failed: ${err.message}`, "loss");
    } finally {
      btn.disabled = false;
      btn.querySelector("span").textContent = "Run Fast Replay";
    }
  }

  async function runBenchmarkAll(populateOverview) {
    const recording = $("inspector-recording").value || "sample:btc15m-reversal";
    const btns = [$("btn-benchmark-all"), $("btn-quick-benchmark"), $("btn-callout-benchmark")].filter(Boolean);
    for (const b of btns) b.disabled = true;

    try {
      const res = await fetch("/api/strategies/replay", {
        method: "POST",
        headers: { "Content-Type": "application/json", Accept: "application/json" },
        body: JSON.stringify({ all: true, recording }),
      });
      const data = await res.json();
      if (!res.ok) {
        showBanner(data.error || `Benchmark failed (HTTP ${res.status})`, "loss");
        return;
      }
      renderBenchmarkBody(data);
      const results = data.results || [];
      if (results.length) {
        const preferred = results.find((o) => o.report.slug === "reversal-2tick") || results[0];
        showReplayInJournal(preferred, data.recording.path, false);
        if (populateOverview) {
          state.overviewReplayOutcomes = results;
          state.overviewReplayMeta = {
            totalMs: data.total_elapsed_ms,
            frames: data.recording.frames_loaded,
            recordingPath: data.recording.path,
          };
          state.overviewChartSlug = preferred.report.slug;
          state.lastArenaRenderKey = "";
          renderOverviewChartForOutcome(preferred);
          if (state.status) renderStatus(state.status);
        } else {
          switchLabSubtab("benchmark");
        }
      }
    } catch (err) {
      showBanner(`Benchmark failed: ${err.message}`, "loss");
    } finally {
      for (const b of btns) b.disabled = false;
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
    btn.textContent = "Saving…";
    try {
      const res = await fetch("/api/strategies/save", {
        method: "POST",
        headers: { "Content-Type": "application/json", Accept: "application/json" },
        body: JSON.stringify({ slug, json: raw, overwrite: Boolean(overwriteConfirmed) }),
      });
      const data = await res.json();
      if (res.status === 409 && data.exists && !overwriteConfirmed) {
        state.pendingOverwrite = slug;
        $("overwrite-dialog-message").textContent = `Strategy "${slug}.json" already exists. Overwrite it with your editor contents?`;
        $("overwrite-dialog").showModal();
        return;
      }
      if (res.ok) {
        help.dataset.tone = "ok";
        help.textContent = `Saved ${data.slug}.json. Test immediately with Fast Replay or restart Arena to load it live.`;
        showBanner(`Saved "${data.name}" as ${data.slug}.json.`, "gain");
        loadCatalog();
      } else {
        help.dataset.tone = "error";
        help.textContent = data.error || `Save refused (HTTP ${res.status}).`;
      }
    } catch (err) {
      help.dataset.tone = "error";
      help.textContent = `Save failed: ${err.message}`;
    } finally {
      btn.disabled = !(state.status && state.status.controls && state.status.controls.can_save_strategy);
      btn.textContent = "Save to Folder";
    }
  }

  // Nothing here waits for another control: a Pause goes out even while a Stop or Resume is unanswered.
  async function sendControl(endpoint, label) {
    const press = { answered: false };
    state.presses.set(label, press);
    if (PAUSE_CONTROLS.includes(label)) state.unsettled.add(press);
    // Only the latest press of a control speaks for it.
    const show = (...message) => { if (state.presses.get(label) === press) showMessage(label, ...message); };
    let answer;
    let tone = "loss";
    show(`${label} was sent. Waiting for Metten to answer…`, "warn", true);
    try {
      const res = await fetch(endpoint, {
        method: "POST",
        headers: { "Content-Type": "application/json", Accept: "application/json" },
        body: "{}",
      });
      const data = await res.json();
      answer = res.ok
        ? `${label} was accepted.`
        : `${label} was not completed: ${data.error || `HTTP ${res.status}`}.`;
      if (res.ok) tone = "warn";
    } catch (err) {
      answer = `${label} may not have worked: no answer from Metten (${err.message}).`;
    }
    press.answered = true;
    state.pauseSummary = "";
    show(answer, tone);
    // A poll already running may have read the old state. After the refresh the answer
    // says what is true by then: another Pause or Resume may have landed since.
    await state.polling;
    const fresh = await pollStatus();
    state.pauseSummary = fresh ? pauseSummary(state.status.controls) : PAUSE_STATE_UNREAD;
    renderBanner();
  }

  // On a touch screen a stray tap must not pause the bot, so it asks first, as Stop always does.
  function requestPause() {
    if (touchScreen.matches) $("pause-dialog").showModal();
    else sendControl("/api/control/pause", "Pause All");
  }

  // Command palette
  function buildCommands() {
    const cmds = [
      { label: "Open Arena Overview", hint: "View", run: () => switchView("arena") },
      { label: "Open Strategy Lab & Replay", hint: "View", run: () => switchView("lab") },
      { label: "Open Market Journal", hint: "View", run: () => switchView("journal") },
      { label: "Run Fast Replay on Current Strategy", hint: "Replay", run: () => { switchView("lab"); runFastReplay(); } },
      { label: "Benchmark All Strategies Side-by-Side", hint: "Replay", run: () => runBenchmarkAll(true) },
      { label: "Toggle Dark / Light Theme", hint: "Theme", run: () => toggleTheme() },
      { label: "Refresh Live Status", hint: "Sync", run: () => pollStatus() },
    ];
    const controls = (state.status && state.status.controls) || {};
    if (controls.can_resume) cmds.push({ label: "Resume Paused Strategies", hint: "Control", run: () => sendControl("/api/control/resume", "Resume") });
    if (controls.can_pause) cmds.push({ label: "Pause All Active Strategies", hint: "Control", run: requestPause });
    if (controls.can_stop) cmds.push({ label: "Stop Arena After Current Market", hint: "Control", run: () => $("stop-dialog").showModal() });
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
    if (activeId) $("cmd-input").setAttribute("aria-activedescendant", activeId);
    else $("cmd-input").removeAttribute("aria-activedescendant");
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
      const li = el("li", { id: `cmd-opt-${idx}`, class: "cmd-option", role: "option", "aria-selected": idx === state.cmdIndex ? "true" : "false" });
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
    $("brand-home").addEventListener("click", (e) => { e.preventDefault(); switchView("arena"); });
    for (const tab of document.querySelectorAll(".nav-tab")) {
      tab.addEventListener("click", () => switchView(tab.dataset.view));
    }
    for (const sub of document.querySelectorAll(".subtab-btn")) {
      sub.addEventListener("click", () => switchLabSubtab(sub.dataset.subtab));
    }

    $("btn-theme").addEventListener("click", toggleTheme);
    $("btn-dismiss-banner").addEventListener("click", hideBanner);
    $("btn-refresh").addEventListener("click", () => {
      pollStatus();
      const markets = journalMarkets() || currentMarkets;
      if (markets.needed) markets.refresh();
      // Past runs are read again by themselves when they change; this frees or repeats a stuck read.
      if (runsList.needed && (runsList.loading || runsList.error)) runsList.refresh();
    });
    $("btn-open-lab").addEventListener("click", () => switchView("lab"));
    $("btn-quick-benchmark").addEventListener("click", () => runBenchmarkAll(true));
    $("btn-callout-benchmark").addEventListener("click", () => runBenchmarkAll(true));
    $("btn-clear-overview-replay").addEventListener("click", () => {
      state.overviewReplayOutcomes = null;
      state.overviewReplayMeta = null;
      state.lastArenaRenderKey = "";
      $("overview-chart-title").textContent = "Profit Over Time";
      renderEquityChart($("overview-chart-wrap"), [], "No finished trades yet.");
      renderCurrentChart();
      if (state.status) renderStatus(state.status);
    });

    $("btn-jump-controls").addEventListener("click", () => {
      $("controls").scrollIntoView({ block: "center" });
      $("controls-heading").focus({ preventScroll: true });
    });
    $("btn-pause").addEventListener("click", requestPause);
    $("btn-pause-cancel").addEventListener("click", () => $("pause-dialog").close());
    $("btn-pause-confirm").addEventListener("click", () => {
      $("pause-dialog").close();
      sendControl("/api/control/pause", "Pause All");
    });
    $("btn-resume").addEventListener("click", () => sendControl("/api/control/resume", "Resume"));
    $("btn-stop").addEventListener("click", () => $("stop-dialog").showModal());
    $("btn-stop-cancel").addEventListener("click", () => $("stop-dialog").close());
    $("btn-stop-confirm").addEventListener("click", () => {
      $("stop-dialog").close();
      sendControl("/api/control/stop", "Stop After Market");
    });

    $("btn-overwrite-cancel").addEventListener("click", () => { state.pendingOverwrite = null; $("overwrite-dialog").close(); });
    $("btn-overwrite-confirm").addEventListener("click", () => {
      $("overwrite-dialog").close();
      if (state.pendingOverwrite) { state.pendingOverwrite = null; saveStrategyJson(true); }
    });

    for (const id of ["cmd-dialog", "pause-dialog", "stop-dialog", "overwrite-dialog"]) {
      const dlg = $(id);
      dlg.addEventListener("click", (e) => { if (e.target === dlg) dlg.close(); });
    }

    $("btn-cmd").addEventListener("click", openCmdPalette);
    $("cmd-input").addEventListener("input", (e) => { state.cmdIndex = 0; renderCmdList(e.target.value); });
    $("cmd-input").addEventListener("keydown", (e) => {
      if (e.isComposing || !state.cmdItems.length) return;
      if (e.key === "ArrowDown") { e.preventDefault(); state.cmdIndex = (state.cmdIndex + 1) % state.cmdItems.length; updateCmdSelection(); }
      else if (e.key === "ArrowUp") { e.preventDefault(); state.cmdIndex = (state.cmdIndex - 1 + state.cmdItems.length) % state.cmdItems.length; updateCmdSelection(); }
      else if (e.key === "Enter") { e.preventDefault(); const chosen = state.cmdItems[state.cmdIndex]; $("cmd-dialog").close(); if (chosen) chosen.run(); }
    });

    document.addEventListener("keydown", (e) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "k") {
        e.preventDefault();
        if ($("cmd-dialog").open) $("cmd-dialog").close();
        else openCmdPalette();
      }
    });

    $("journal-strategy-select").addEventListener("change", (e) => { if (e.target.value) selectStrategy(e.target.value, false); });
    $("btn-exit-replay").addEventListener("click", () => { if (state.selectedSlug) selectStrategy(state.selectedSlug, false); });

    for (const btn of document.querySelectorAll(".filter-btn")) {
      btn.addEventListener("click", () => {
        state.filter = btn.dataset.filter || "all";
        for (const b of document.querySelectorAll(".filter-btn")) b.setAttribute("aria-pressed", b === btn ? "true" : "false");
        renderJournalTable();
      });
    }

    $("btn-current-run").addEventListener("click", () => {
      openRun(null);
      $("journal-run-title").focus({ preventScroll: true });
    });
    $("btn-more-runs").addEventListener("click", runsList.loadMore);
    $("btn-load-more").addEventListener("click", () => {
      const markets = journalMarkets();
      if (markets) markets.loadMore();
    });

    $("inspector-preset").addEventListener("change", (e) => {
      const found = state.catalog.find((s) => s.slug === e.target.value);
      if (found) {
        $("inspector-json").value = found.json;
        $("inspector-slug").value = "";
        updateEditorGutter();
        validateStrategyJson();
      }
    });

    const editor = $("inspector-json");
    editor.addEventListener("input", () => { updateEditorGutter(); markValidationStale(); });
    editor.addEventListener("scroll", () => { $("editor-gutter").scrollTop = editor.scrollTop; });

    $("btn-format-json").addEventListener("click", () => {
      try {
        const parsed = JSON.parse(editor.value);
        editor.value = JSON.stringify(parsed, null, 2);
        updateEditorGutter();
      } catch (err) {
        $("inspector-help").dataset.tone = "error";
        $("inspector-help").textContent = `Cannot format invalid JSON: ${err.message}`;
      }
    });

    $("inspector-file").addEventListener("change", async (e) => {
      const file = e.target.files && e.target.files[0];
      e.target.value = "";
      if (!file) return;
      try {
        editor.value = await file.text();
        const stem = file.name.replace(/\.json$/i, "").toLowerCase().replace(/[^a-z0-9-]+/g, "-").replace(/^-+|-+$/g, "");
        if (stem) $("inspector-slug").value = stem.slice(0, 48);
        updateEditorGutter();
        validateStrategyJson();
      } catch (err) {
        showBanner(`Could not read file: ${err.message}`, "loss");
      }
    });

    $("btn-replay").addEventListener("click", runFastReplay);
    $("btn-benchmark-all").addEventListener("click", () => runBenchmarkAll(false));
    $("btn-validate").addEventListener("click", validateStrategyJson);
    $("btn-save-strategy").addEventListener("click", () => saveStrategyJson(false));

    document.addEventListener("visibilitychange", () => {
      if (document.hidden) return;
      renderMarketClock();
      pollStatus();
    });

    smallScreen.addEventListener("change", placePanels);
    phoneScreen.addEventListener("change", () => {
      for (const [container, args] of [...state.charts]) renderEquityChart(container, ...args);
    });
  }

  function start() {
    initTheme();
    const hash = (window.location.hash || "").replace(/^#/, "");
    if (hash === "lab" || hash === "inspector") switchView("lab");
    else if (hash === "journal") switchView("journal");
    else switchView("arena");

    bindEvents();
    pollStatus();
    loadCatalog();
    loadRecordings();
    window.setInterval(renderMarketClock, 1000);
    window.setInterval(() => {
      if (document.hidden) return;
      for (const list of [currentMarkets, pastMarkets, runsList]) list.tick();
      pollStatus();
    }, 2000);
  }

  if (document.readyState === "loading") document.addEventListener("DOMContentLoaded", start);
  else start();
})();
