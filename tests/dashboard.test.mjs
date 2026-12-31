import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import vm from "node:vm";

const dashboardDir = path.resolve("crates/runtime/src/dashboard");

function loadDashboardHelpers() {
  const source = fs.readFileSync(path.join(dashboardDir, "app.js"), "utf8");
  const sandbox = { globalThis: {} };
  vm.runInNewContext(source, sandbox);
  return sandbox.globalThis.__mettenDashboard;
}

test("dashboard fixed-point USD and contract-cent formatters preserve exact precision without throwing", () => {
  const { safeBigInt, parseFixed1e8, formatUsd1e8, formatUsdString, formatEngineRaw1e8, formatContractCents1e6 } =
    loadDashboardHelpers();

  assert.equal(parseFixed1e8("12.34"), 1234000000n);
  assert.equal(parseFixed1e8("-0.0525"), -5250000n);
  assert.equal(parseFixed1e8("1e-7"), 0n);
  assert.equal(parseFixed1e8("not-a-number"), 0n);
  assert.equal(safeBigInt("250000000"), 250000000n);
  assert.equal(safeBigInt("bad"), null);

  assert.equal(formatUsd1e8(1234000000n, true), "+$12.34");
  assert.equal(formatUsd1e8(123456789000n, true), "+$1,234.56789");
  assert.equal(formatUsd1e8(-5250000n, true), "-$0.0525");
  assert.equal(formatUsdString("100.00", false), "$100.00");
  assert.equal(formatEngineRaw1e8("250000000", true), "+$2.50");
  assert.equal(formatEngineRaw1e8("corrupt", true), "corrupt");
  assert.equal(formatEngineRaw1e8(null, true), "—");
  assert.equal(formatContractCents1e6("53000000"), "53¢");
  assert.equal(formatContractCents1e6("53250000"), "53.25¢");
  assert.equal(formatContractCents1e6(null), "—");
});

test("dashboard computes arena totals, chronological equity series, and strategy blueprints cleanly", () => {
  const {
    summarizeArenaTotals,
    computeEquitySeries,
    extractStrategyBlueprint,
    topSkipReason,
    filterJournalMarkets,
    pauseNotice,
  } = loadDashboardHelpers();

  const totals = summarizeArenaTotals([
    {
      settled_net_usd: "4.25",
      pending_holdings_usd: "1.50",
      max_drawdown_usd: "0.55",
      total_fees_usd: "0.05",
      attempts: 3,
      markets_traded: 2,
      full_fills: 1,
      partial_fills: 1,
      zero_fills: 1,
      wins: 2,
      losses: 0,
    },
    {
      settled_net_usd: "-1.00",
      pending_holdings_usd: "0.75",
      max_drawdown_usd: "1.00",
      total_fees_usd: "0.02",
      attempts: 1,
      markets_traded: 1,
      full_fills: 1,
      partial_fills: 0,
      zero_fills: 0,
      wins: 0,
      losses: 1,
    },
  ]);

  assert.equal(totals.settled, 325000000n);
  assert.equal(totals.pending, 225000000n);
  assert.equal(totals.maxDrawdown, 100000000n);
  assert.equal(totals.fees, 7000000n);
  assert.equal(totals.attempts, 4);
  assert.equal(totals.filledMarkets, 3);
  assert.equal(totals.wins, 2);
  assert.equal(totals.losses, 1);

  const curve = computeEquitySeries([
    { source_market_id: "M2", open_utc_ms: "2000", paper_market_id: "2", settled_net: "-50000000" },
    { source_market_id: "M1", open_utc_ms: "1000", paper_market_id: "1", settled_net: "100000000" },
    { source_market_id: "M3", open_utc_ms: "3000", paper_market_id: "3", settled_net: null },
  ]);
  assert.equal(curve.length, 3);
  assert.equal(curve[0].equity, 0n);
  assert.equal(curve[1].equity, 100000000n);
  assert.equal(curve[2].equity, 50000000n);

  // A sale before settlement is its own outcome and counts in the result and the fees.
  const { realizedNet, totalFee, describeOutcome } = loadDashboardHelpers();
  const exit = { rule_id: "stop_loss", price: "20000000", filled_quantity: "2", fee: "3", net: "-70" };
  const sold = { reason: "exited", filled_quantity: "2", fee: "5", settled_net: null, exit };
  assert.equal(realizedNet(sold), -70n);
  assert.equal(totalFee(sold), 8n);
  assert.equal(describeOutcome(sold), "exited · sold 2 of 2 at 20¢ (stop_loss)");
  assert.equal(realizedNet({ ...sold, filled_quantity: "5", settled_net: "100" }), 30n);
  const unsold = { ...sold, reason: "holding", exit: { ...exit, filled_quantity: "0", fee: "0", net: "0" } };
  assert.equal(realizedNet(unsold), null);
  assert.equal(describeOutcome(unsold), "holding · nothing sold (stop_loss)");
  const settledOnly = { reason: "settled", fee: "5", settled_net: "100" };
  assert.equal(describeOutcome(settledOnly), "settled");
  assert.equal(realizedNet(settledOnly), 100n);
  assert.equal(computeEquitySeries([sold, settledOnly]).at(-1).equity, 30n);

  const reversalJson = fs.readFileSync(path.resolve("examples/reversal-2tick.json"), "utf8");
  const bp = extractStrategyBlueprint(reversalJson);
  assert.equal(bp.checkpointCount, 2);
  assert.equal(bp.optionCount, 1);
  assert.equal(bp.windowLabel, "0s–720s");
  assert.deepEqual([...bp.fields], ["kalshi.bid", "kalshi.buyable_ask"]);

  assert.deepEqual([...topSkipReason({ rule_not_met: 5, daily_limit: 2 })], ["rule_not_met", 5]);
  assert.equal(topSkipReason({}), null);

  const markets = [
    { source_market_id: "M1", filled_quantity: "2" },
    { source_market_id: "M2", filled_quantity: "0" },
    { source_market_id: "M3", filled_quantity: null },
  ];
  assert.equal(filterJournalMarkets(markets, "all").length, 3);
  assert.equal(filterJournalMarkets(markets, "filled").length, 1);
  assert.equal(filterJournalMarkets(markets, "unfilled").length, 2);

  // Pause notice: only a saved pause is promised to outlast a restart
  assert.equal(pauseNotice(undefined), null);
  assert.equal(pauseNotice({ paused: false, pause_saved: true }), null);
  assert.match(pauseNotice({ paused: true, pause_saved: true }).message, /even after a restart\. Exits can still sell/);
  assert.match(pauseNotice({ paused: true, pause_saved: false }).message, /NOT saved.*Exits can still sell/);
});

test("dashboard assets self-host Inter, honor strict CSP, token discipline, focus precedence, and workbench controls", () => {
  const tokensCss = fs.readFileSync(path.join(dashboardDir, "tokens.css"), "utf8");
  const appCss = fs.readFileSync(path.join(dashboardDir, "app.css"), "utf8");
  const indexHtml = fs.readFileSync(path.join(dashboardDir, "index.html"), "utf8");

  assert.match(tokensCss, /url\("\/assets\/inter\.woff2"\)/, "Inter Variable must be self-hosted");

  // Token discipline in app.css
  assert.equal(/#[0-9a-fA-F]{3,8}\b/.test(appCss), false, "app.css must reference CSS tokens, not raw hex");
  assert.equal(/oklch\(/.test(appCss), false, "app.css must reference CSS tokens, not raw oklch()");
  assert.equal(/transition:\s*all\b/.test(appCss), false, "app.css must not use transition: all");

  // [hidden] must override component display rules
  assert.match(appCss, /\[hidden\]\s*\{\s*display:\s*none\s*!important;/, "[hidden] override required");

  // Keyboard :focus-visible rules must appear AFTER .btn and .code-editor definitions
  assert.ok(appCss.lastIndexOf(".btn:focus-visible") > appCss.indexOf(".btn {"), ".btn:focus-visible must follow .btn");
  assert.ok(appCss.lastIndexOf(".code-editor:focus-visible") > appCss.indexOf(".code-editor {"), ".code-editor:focus-visible must follow .code-editor");
  assert.match(appCss, /\.file-label:focus-within/, "file upload requires :focus-within ring");

  // Strict CSP compatibility: only single deferred script, zero inline styles
  const scriptSegments = indexHtml.toLowerCase().split("<script").slice(1);
  assert.equal(scriptSegments.length, 1, "expected exactly one script tag");
  assert.ok(scriptSegments[0].startsWith(' src="/assets/app.js" defer></script>'), "only /assets/app.js deferred");
  assert.equal(indexHtml.toLowerCase().includes(" style="), false, "no inline style attributes");

  // Required workbench views & dialogs
  assert.match(indexHtml, /href="#main-content"/, "skip link required");
  assert.match(indexHtml, /id="tab-arena"/, "Arena Overview tab required");
  assert.match(indexHtml, /id="tab-lab"/, "Strategy Lab tab required");
  assert.match(indexHtml, /id="tab-journal"/, "Market Journal tab required");
  assert.match(indexHtml, /id="btn-replay"/, "Fast Replay CTA required");
  assert.match(indexHtml, /id="btn-resume"/, "Resume control required");
  assert.match(indexHtml, /<dialog id="cmd-dialog"/, "command palette dialog required");
  assert.match(indexHtml, /<dialog id="pause-dialog"/, "pause dialog required");
  assert.match(indexHtml, /<dialog id="stop-dialog"/, "stop dialog required");
  assert.match(indexHtml, /<dialog id="overwrite-dialog"/, "overwrite dialog required");
});

// `hash` names the view it opens on. Runs app.js against stand-in elements: `status()` answers /api/status, `tick(ms)` fires the timers
// that run every `ms`, `deviceNow` is the phone's own clock, and `touch` makes it a touch screen.
function openPage(fetch, deviceNow = Date.now, touch = false, hash = "") {
  const elements = new Map();
  const node = () => ({
    textContent: "", className: "", hidden: false, value: "", options: [], selectedOptions: [],
    dataset: {}, style: { setProperty() {} }, classList: { add() {}, remove() {}, toggle() {} }, on: {},
    addEventListener(type, handler) { this.on[type] = handler; },
    setAttribute() {}, removeAttribute() {}, getAttribute: () => null, children: [],
    appendChild(child) { this.children.push(child); return child; },
    replaceChildren(...next) { for (const child of this.children) child.wasRemoved = true; this.children = next; },
    replaceChild(next, old) { old.wasRemoved = true; this.children[this.children.indexOf(old)] = next; },
    removeChild(child) { child.wasRemoved = true; this.children.splice(this.children.indexOf(child), 1); },
    insertBefore(child, next) {
      if (this.children.includes(child)) this.removeChild(child);
      this.children.splice(next ? this.children.indexOf(next) : this.children.length, 0, child);
    },
    closest: () => null, scrollIntoView() {}, querySelectorAll: () => [], querySelector: node, open: false, close() { this.open = false; }, showModal() { this.open = true; }, focus() { sandbox.document.activeElement = this; },
  });
  const $ = (id) => elements.get(id) ?? elements.set(id, node()).get(id);
  $("status-banner").hidden = true;
  const timers = [];
  const tabs = ["arena", "lab", "journal"].map((view) => Object.assign(node(), { dataset: { view } }));
  const localStorage = { getItem: () => null, setItem() {} };
  const sandbox = {
    document: {
      hidden: false, readyState: "complete", getElementById: $, createElement: node, createElementNS: node,
      createTextNode: node, querySelectorAll: (query) => (query === ".nav-tab" ? tabs : []), addEventListener() {}, documentElement: node(), body: node(),
    },
    window: {
      location: { hash, pathname: "/", search: "" }, history: { replaceState() {} }, localStorage,
      setInterval(handler, ms) { timers.push([ms, handler]); },
      matchMedia: (query) => ({ matches: touch && query.includes("coarse"), addEventListener() {} }),
    },
    localStorage, Intl, AbortController, setTimeout, clearTimeout, fetch,
    Date: class extends Date { static now() { return deviceNow(); } },
  };
  vm.runInNewContext(fs.readFileSync(path.join(dashboardDir, "app.js"), "utf8"), sandbox);
  return {
    $,
    view: (name) => tabs.find((tab) => tab.dataset.view === name).on.click(),
    focused: () => sandbox.document.activeElement,
    tick: (every) => timers.forEach(([ms, handler]) => { if (ms === every) handler(); }),
    settle: () => new Promise((resolve) => setTimeout(resolve, 5)),
  };
}

const reply = (status, body) => ({ ok: status < 400, status, json: async () => body });

test("dashboard counts down to the market's real close, by the server's clock", async () => {
  // The two readings taken from a live bot that started at 22:51:59 UTC: open_ms and close_ms count
  // from that start, not from the time of the answer.
  const started = Date.parse("2026-12-26T22:51:59Z");
  const row = (market_id, close) => ({
    market_id,
    open_ms: String(Date.parse(close) - 900000 - started),
    close_ms: String(Date.parse(close) - started),
  });
  const m2300 = row("KXBTC15M-26DEC261800-00", "2026-12-26T23:00:00Z");
  const m2315 = row("KXBTC15M-26DEC261815-15", "2026-12-26T23:15:00Z");
  const m2345 = row("KXBTC15M-26DEC261845-45", "2026-12-26T23:45:00Z");
  const m0000 = row("KXBTC15M-26DEC261900-00", "2026-12-27T00:00:00Z");

  let server;
  let deviceAhead = 0;
  let markets;
  const page = openPage(async (url) => {
    if (url !== "/api/status") return reply(200, { strategies: [], recordings: [] });
    return reply(200, {
      mode: "paper", runtime_state: "live_arena", server_utc_ms: server, scorecard: { strategies: [] },
      sources: { sources: [], markets }, controls: {},
    });
  }, () => server + deviceAhead);
  const at = async (iso, rows) => {
    server = Date.parse(iso);
    markets = rows;
    page.tick(2000);
    await page.settle();
  };
  const shown = () => [
    page.$("active-market-ticker").textContent, page.$("active-market-clock").textContent, page.$("window-progress").value,
  ];
  await page.settle();

  await at("2026-12-26T23:44:39Z", [m2345, m0000]);
  assert.deepEqual(shown(), [m2345.market_id, "00:21", 98]);
  await at("2026-12-26T22:53:57Z", [m2300, m2315]);
  assert.deepEqual(shown(), [m2300.market_id, "06:03", 60]);

  // A phone clock an hour out changes nothing.
  for (deviceAhead of [3600000, -3600000]) {
    await at("2026-12-26T22:53:57Z", [m2300, m2315]);
    assert.deepEqual(shown(), [m2300.market_id, "06:03", 60]);
  }

  // Between answers the page counts by itself, and moves to the next market at the close.
  server += 3000;
  page.tick(1000);
  assert.deepEqual(shown(), [m2300.market_id, "06:00", 60]);
  server = Date.parse("2026-12-26T22:59:59.500Z");
  page.tick(1000);
  assert.equal(shown()[1], "00:01");
  server = Date.parse("2026-12-26T23:00:00Z");
  page.tick(1000);
  assert.deepEqual(shown(), [m2315.market_id, "15:00", 0]);

  // Left open for hours without an answer, it says the market closed; the next answer puts it right.
  server = Date.parse("2026-12-27T03:10:00Z");
  page.tick(1000);
  assert.deepEqual(shown(), [m2315.market_id, "Closed", 100]);
  await at("2026-12-26T23:44:39Z", [m2345, m0000]);
  assert.deepEqual(shown(), [m2345.market_id, "00:21", 98]);

  // Tickers are in New York time: four hours behind UTC in summer. Only an upcoming market is known.
  await at("2026-07-01T16:58:00Z", [{ market_id: "KXETH15M-26JUL011315-15" }]);
  assert.deepEqual(shown(), ["KXETH15M-26JUL011315-15", "Opens in 02:00", 0]);

  // Never a made-up time.
  await at("2026-12-26T23:44:39Z", [{ ...m2345, market_id: "KXBTC15M-NEW-FORMAT" }]);
  assert.deepEqual(shown(), ["KXBTC15M-NEW-FORMAT", "--:--", 0]);
});

test("dashboard says in plain words what happened and whether the bot is running", () => {
  const { plainWords, runState, summarizeToday, marketClock, classifySourceConnection } = loadDashboardHelpers();

  assert.equal(plainWords("condition_false"), "Entry conditions not met");
  assert.equal(plainWords("some_new_code"), "Some new code");
  assert.equal(plainWords("constructor"), "Constructor");
  assert.equal(classifySourceConnection("missing_credentials").label, "Needs a key");

  const live = (strategies, controls = {}, connection = "open") => runState({
    mode: "paper", runtime_state: "live_arena", scorecard: { strategies }, controls,
    sources: { sources: [{ source: "kalshi", connection }] },
  });
  const active = { control_state: "active" };
  assert.equal(live([active]).title, "Running");
  assert.equal(live([active]).detail, "Paper money, no real trades.");
  assert.match(live([active, { control_state: "stopped" }]).detail, /1 of 2 strategies stopped or failed/);
  assert.equal(live([{ ...active, error: "storage" }, { control_state: "stopped" }]).title, "Not trading");
  assert.match(live([active], {}, "disconnected").detail, /Kalshi is not connected/);
  assert.equal(live([active], { paused: true, pause_saved: true, can_resume: true }).title, "Paused");
  assert.equal(live([active], { paused: true, pause_saved: false, can_resume: true }).title, "Paused, Not Saved");
  assert.equal(live([active], { can_resume: true }).title, "Partly paused");
  assert.equal(runState({ mode: "live", runtime_state: "standby" }).title, "Not running");
  assert.equal(runState({ mode: "live", runtime_state: "standby" }).detail, "Real money.");

  // Exact, and never a guess for a strategy whose figure is missing or from another day.
  const daily = new Map([
    ["a", { day: "20813", net: "700240001" }], ["b", { day: "20813", net: "-31740000" }],
    ["c", { day: "20812", net: "500000000" }], ["d", { day: null, net: null }],
  ]);
  const today = summarizeToday(["a", "b", "c", "d", "e"].map((slug) => ({ slug })), daily, "20813");
  assert.deepEqual({ ...today }, { net: 668500001n, known: 2, total: 5 });

  // 01:45 happens twice when New York's clocks go back; the server's time tells which one is meant.
  const twice = [{ market_id: "KXBTC15M-26NOV010145-45" }];
  assert.equal(marketClock(twice, Date.parse("2026-11-01T05:40:00Z")).text, "05:00");
  assert.equal(marketClock(twice, Date.parse("2026-11-01T06:40:00Z")).text, "05:00");
  assert.equal(marketClock([], 0), null);
});

test("dashboard shows today's result from the engine's figure for the current UTC day", async () => {
  let server = Date.parse("2026-12-26T23:59:58Z");
  let risk = { utc_day: "20813", settled_net: "668500000" };
  let asked = 0;
  const { $, tick, settle } = openPage(async (url) => {
    if (url.endsWith("/history")) {
      asked += 1;
      return reply(200, { slug: "a", name: "A", markets: [], run: { daily_risk: risk } });
    }
    if (url !== "/api/status") return reply(200, { strategies: [], recordings: [] });
    return reply(200, {
      mode: "paper", runtime_state: "live_arena", server_utc_ms: server, sources: { sources: [], markets: [] },
      scorecard: { strategies: [{ slug: "a", name: "A", control_state: "active", settled_net_usd: "9.00" }] }, controls: {},
    });
  }, () => server);
  const poll = async () => { tick(2000); await settle(); };
  await settle();
  assert.equal($("kpi-today").textContent, "+$6.685");
  assert.equal($("kpi-settled").textContent, "+$9.00");
  // The figure starts over when Metten starts, so the label must not promise the whole day.
  assert.match($("kpi-today-note").textContent, /^Markets closed since .+ or Metten's last start, whichever is later$/);
  const before = asked;
  await poll();
  assert.equal(asked, before, "nothing changed, so nothing is read again");

  // Past midnight UTC yesterday's result is not today's, even while the engine still reports it.
  server += 4000;
  await poll();
  assert.equal($("kpi-today").textContent, "—");
  risk = { utc_day: "20814", settled_net: "0" };
  server += 31000;
  await poll();
  assert.equal($("kpi-today").textContent, "$0.00");
});

test("dashboard pause banners never outlive the state they describe", async () => {
  const controls = { paused: false, pause_saved: false, can_pause: true, can_resume: false, can_stop: true };
  let control;
  let offline = false;
  let slow = null;
  const { $, tick, settle } = openPage(async (url) => {
    if (url.startsWith("/api/control/")) return control();
    if (offline === true) throw new Error("offline");
    if (offline && url === "/api/status") return reply(200, { error: offline });
    if (url !== "/api/status") return reply(200, { strategies: [], recordings: [] });
    const body = {
      mode: "paper", runtime_state: "live_arena", scorecard: { strategies: [] },
      sources: { sources: [], markets: [] }, controls: { ...controls },
    };
    await slow;
    return reply(200, body);
  });
  const poll = () => tick(2000);
  const arena = async (paused, pause_saved, can_resume = paused) => {
    Object.assign(controls, { paused, pause_saved, can_resume });
    poll();
    await settle();
  };
  const press = async (id, status, body, after = {}) => {
    control = () => { Object.assign(controls, after); return reply(status, body); };
    $(id).on.click();
    await settle();
    poll();
    await settle();
  };
  const banner = () => ($("status-banner").hidden ? null : $("status-banner-text").textContent);
  await settle();
  assert.equal(banner(), null);

  // A failed save keeps its reason on screen, however often it is retried, until the pause ends.
  const unsaved = { paused: true, pause_saved: false, can_resume: true };
  for (let attempt = 0; attempt < 2; attempt++) {
    await press("btn-pause", 409, { error: "disk full" }, unsaved);
    assert.match(banner(), /Pause All was not completed: disk full/);
    assert.match($("badge-runtime").textContent, /Not Saved/);
  }
  await arena(false, false);
  assert.equal(banner(), null, "a restart lifted the pause");

  // Pausing twice, then a Resume in another tab.
  const saved = { paused: true, pause_saved: true, can_resume: true };
  await press("btn-pause", 200, {}, saved);
  await press("btn-pause", 200, {}, saved);
  assert.match(banner(), /Pause All was accepted.*even after a restart/);
  await arena(false, false);
  assert.equal(banner(), null, "another tab resumed");

  // A partly refused Resume keeps its error until the rest resumes.
  await arena(true, true);
  await press("btn-resume", 409, { error: "b is still paused" }, { paused: false });
  assert.match(banner(), /b is still paused.*others can buy/);
  await arena(false, true, false);
  assert.equal(banner(), null, "the refused strategy resumed");

  // Paused when the page first sees it, resumed in another tab.
  await arena(true, true);
  assert.match(banner(), /even after a restart/);
  await arena(true, false);
  assert.match(banner(), /NOT saved/, "the saved pause was lost");
  await arena(false, false);
  assert.equal(banner(), null);

  // An answer never repeats a state that was not read again, or that has changed since.
  await arena(true, true);
  offline = true;
  await press("btn-resume", 200, {}, { paused: false, pause_saved: false, can_resume: false });
  assert.match(banner(), /Resume was accepted.*could not be read/);
  assert.doesNotMatch(banner(), /is paused/);
  offline = false;
  await arena(false, false);
  await press("btn-pause", 200, {});
  assert.match(banner(), /Pause All was accepted.*No strategy is paused/, "a Resume landed after it");

  // Once Metten can be read again the answer says what is true, though the pause state never changed.
  offline = true;
  await press("btn-pause", 409, { error: "disk full" });
  assert.match(banner(), /disk full.*could not be read/);
  offline = false;
  await arena(false, false);
  assert.equal(banner(), "Pause All was not completed: disk full. No strategy is paused.");

  // Neither drawing the last status again nor an error in place of a status counts as reading it.
  await arena(true, true);
  offline = true;
  await press("btn-resume", 200, {}, { paused: false, pause_saved: false, can_resume: false });
  $("btn-clear-overview-replay").on.click();
  assert.match(banner(), /Resume was accepted.*could not be read/);
  offline = "error in reply";
  poll();
  await settle();
  assert.match(banner(), /Resume was accepted.*could not be read/);
  offline = false;
  await arena(false, false);
  assert.equal(banner(), "Resume was accepted. No strategy is paused.");

  // A status read before the press but answered after it does not count as fresh.
  let answerSlowPoll;
  slow = new Promise((resolve) => { answerSlowPoll = resolve; });
  poll();
  slow = null;
  await press("btn-pause", 409, { error: "disk full" }, unsaved);
  answerSlowPoll();
  await arena(true, false);
  assert.match(banner(), /disk full.*NOT saved/);

  // Another subject's banner is left alone.
  await arena(true, true);
  await press("btn-stop-confirm", 409, { error: "busy" });
  assert.match(banner(), /Stop After Market was not completed: busy/);
  await arena(false, false);
  assert.match(banner(), /Stop After Market was not completed: busy/);
});

test("dashboard touch Pause asks first, sends one request, and shows a failure", async () => {
  const sent = [];
  let answer;
  const { $, settle } = openPage(async (url) => {
    if (url.startsWith("/api/control/")) {
      sent.push(url);
      return answer();
    }
    if (url === "/api/strategies/a/history") return reply(500, {});
    if (url !== "/api/status") return reply(200, { strategies: [], recordings: [] });
    return reply(200, {
      mode: "paper", runtime_state: "live_arena", sources: { sources: [], markets: [] },
      scorecard: { strategies: [{ slug: "a", name: "A", control_state: "active" }] },
      controls: { paused: false, pause_saved: false, can_pause: true, can_resume: false, can_stop: true },
    });
  }, Date.now, true);
  const click = async (id) => { $(id).on.click(); await settle(); };
  const banner = () => [$("status-banner").hidden, $("status-banner").dataset.tone, $("status-banner-text").textContent];
  await settle();

  await click("btn-pause");
  assert.equal($("pause-dialog").open, true);
  await click("btn-pause-cancel");
  assert.equal($("pause-dialog").open, false);
  assert.deepEqual(sent, [], "neither asking nor Cancel sends anything");

  // From the press until Metten answers, the page says it is waiting, never that it worked.
  let fail;
  answer = () => new Promise((resolve, reject) => { fail = reject; });
  await click("btn-pause");
  await click("btn-pause-confirm");
  assert.deepEqual(sent, ["/api/control/pause"], "one press, one request");
  assert.equal($("pause-dialog").open, false);
  assert.match(banner()[2], /Pause All was sent\. Waiting/);
  fail(new Error("connection lost"));
  await settle();
  assert.deepEqual(banner().slice(0, 2), [false, "loss"]);
  assert.match(banner()[2], /Pause All may not have worked.*connection lost.*No strategy is paused/);
  assert.equal($("run-state-title").textContent, "Running");

  answer = () => reply(409, { error: "disk full" });
  await click("btn-pause");
  await click("btn-pause-confirm");
  assert.equal(sent.length, 2);
  assert.deepEqual(banner(), [false, "loss", "Pause All was not completed: disk full. No strategy is paused."]);
  // An error from the page's own background reading does not take its place.
  await click("btn-refresh");
  assert.match(banner()[2], /disk full/);
});

test("dashboard keeps a control's failure on screen whatever another control answers", async () => {
  const controls = { paused: false, pause_saved: false, can_pause: true, can_resume: false, can_stop: true };
  const open = [];
  const page = () => openPage(async (url) => {
    if (url.startsWith("/api/control/")) return new Promise((resolve) => open.push([url.split("/").pop(), resolve]));
    if (url !== "/api/status") return reply(200, { strategies: [], recordings: [] });
    return reply(200, {
      mode: "paper", runtime_state: "live_arena", scorecard: { strategies: [] },
      sources: { sources: [], markets: [] }, controls: { ...controls },
    });
  });
  const set = (paused, pause_saved, can_resume = paused) => Object.assign(controls, { paused, pause_saved, can_resume });
  // Answers the oldest unanswered press of `name`, leaving the arena in the state `after` sets.
  const answer = async (p, name, status, after = () => {}) => {
    const [[, resolve]] = open.splice(open.findIndex(([sent]) => sent === name), 1);
    after();
    resolve(reply(status, status < 400 ? {} : { error: `${name} broke` }));
    await p.settle();
  };
  const start = async () => {
    open.length = 0;
    set(false, false);
    const p = page();
    await p.settle();
    return Object.assign(p, {
      press: (id) => p.$(id).on.click(),
      text: () => (p.$("status-banner").hidden ? null : p.$("status-banner-text").textContent),
      tone: () => p.$("status-banner").dataset.tone,
      poll: async () => { p.tick(2000); await p.settle(); },
    });
  };

  // Pause goes out at once, though Stop and Resume are unanswered; its failure outlasts their success.
  let p = await start();
  p.press("btn-stop-confirm");
  p.press("btn-resume");
  p.press("btn-pause");
  assert.deepEqual(open.map(([name]) => name), ["stop", "resume", "pause"]);
  await answer(p, "pause", 409);
  assert.match(p.text(), /Pause All was not completed: pause broke/);
  await answer(p, "stop", 200);
  assert.match(p.text(), /pause broke/);
  assert.match(p.text(), /Stop After Market was accepted/);
  assert.equal(p.tone(), "loss");
  await answer(p, "resume", 200);
  await p.poll();
  assert.match(p.text(), /pause broke/);
  p.$("btn-dismiss-banner").on.click();
  assert.equal(p.text(), null);

  // The other order: a failed Stop, then a Pause that works, and then a Resume elsewhere.
  p = await start();
  p.press("btn-pause");
  p.press("btn-stop-confirm");
  await answer(p, "stop", 409);
  await answer(p, "pause", 200, () => set(true, true));
  assert.match(p.text(), /Stop After Market was not completed: stop broke/);
  assert.match(p.text(), /Pause All was accepted.*even after a restart/);
  assert.equal(p.tone(), "loss");
  set(false, false);
  await p.poll();
  assert.equal(p.text(), "Stop After Market was not completed: stop broke.");

  // A slow Resume that lands after a partly failed Pause changes the pause state, but was pressed here:
  // the failure stays, with the state as it now is. A later change from elsewhere takes it down.
  p = await start();
  set(true, true);
  await p.poll();
  p.press("btn-resume");
  p.press("btn-pause");
  await answer(p, "pause", 409, () => set(true, false));
  assert.match(p.text(), /pause broke.*NOT saved/);
  await answer(p, "resume", 200, () => set(false, false));
  assert.match(p.text(), /pause broke/);
  assert.match(p.text(), /No strategy is paused/);
  assert.doesNotMatch(p.text(), /NOT saved/);
  set(true, true);
  await p.poll();
  assert.match(p.text(), /^Arena is paused/);

  // Pressed again, the same control's answer takes the place of its failure, and only the latest
  // press counts when they are answered out of order.
  p = await start();
  p.press("btn-pause");
  await answer(p, "pause", 409);
  p.press("btn-pause");
  await answer(p, "pause", 200, () => set(true, true));
  assert.match(p.text(), /^Pause All was accepted\. Arena is paused[^\n]*$/);
  assert.equal(p.tone(), "warn");
  p = await start();
  p.press("btn-pause");
  p.press("btn-pause");
  const [first] = open.splice(0, 1);
  await answer(p, "pause", 409);
  open.push(first);
  await answer(p, "pause", 200);
  assert.match(p.text(), /pause broke/);
});

test("dashboard shows the newest message first, scrolled into view", async () => {
  const errors = { pause: "one", stop: "two", resume: "three" };
  let hold = null;
  const { $, settle } = openPage(async (url) => {
    const control = url.startsWith("/api/control/") && url.split("/").pop();
    if (control) return errors[control] ? reply(409, { error: errors[control] }) : reply(200, {});
    if (url !== "/api/status") return reply(200, { strategies: [], recordings: [] });
    await hold;
    return reply(200, {
      mode: "paper", runtime_state: "live_arena", scorecard: { strategies: [] },
      sources: { sources: [], markets: [] }, controls: { paused: false, pause_saved: false },
    });
  });
  const press = async (id) => { $(id).on.click(); await settle(); };
  const order = () => $("status-banner-text").textContent.match(/one|two|three/g);
  await settle();
  await press("btn-pause");
  await press("btn-stop-confirm");
  $("status-banner-text").scrollTop = 99;
  await press("btn-resume");
  assert.deepEqual([...order()], ["three", "two", "one"]);
  assert.equal($("status-banner-text").scrollTop, 0);

  // The refresh after an older answer does not lift it above a newer one, failed or accepted.
  let release;
  const held = async (steps) => {
    hold = new Promise((resolve) => { release = resolve; });
    await steps();
    release();
    await settle();
  };
  await held(async () => { await press("btn-pause"); await press("btn-stop-confirm"); });
  assert.deepEqual([...order()], ["two", "one", "three"]);
  $("btn-dismiss-banner").on.click();
  errors.pause = null;
  await held(async () => { await press("btn-pause"); await press("btn-stop-confirm"); });
  assert.equal($("status-banner-text").textContent, "Stop After Market was not completed: two.");

  // Nor does it bring back a message dismissed meanwhile.
  await held(async () => { await press("btn-pause"); $("btn-dismiss-banner").on.click(); });
  assert.equal($("status-banner").hidden, true);
});

test("dashboard chart names points by local closing time and thins them so they never touch", () => {
  const { chartTimeLabels, computeEquitySeries } = loadDashboardHelpers();
  const noon = new Date(2026, 11, 26, 12, 0).getTime();
  const points = (count, every) => computeEquitySeries(Array.from({ length: count }, (_, i) => ({
    source_market_id: `KXBTC15M-26DEC261845-${i}`, paper_market_id: String(i), settled_net: "1",
    open_utc_ms: String(noon + i * every - 900000), close_utc_ms: String(noon + i * every),
  })));
  const hour = (ms) => new Intl.DateTimeFormat(undefined, { hour: "numeric", minute: "2-digit" }).format(ms);
  const day = (ms) => new Intl.DateTimeFormat(undefined, { month: "short", day: "numeric", hour: "numeric", minute: "2-digit" }).format(ms);

  assert.deepEqual([...chartTimeLabels(points(3, 900000), 280, 6)].map((l) => l.text), [0, 1, 2].map((i) => hour(noon + i * 900000)));
  assert.deepEqual([...chartTimeLabels(points(2, 86400000), 280, 6)].map((l) => l.text), [day(noon), day(noon + 86400000)]);
  for (const every of [900000, 86400000]) {
    for (const count of [1, 2, 5, 12, 50, 200]) {
      const gap = 258 / count;
      const labels = [...chartTimeLabels(points(count, every), gap, 7.2)];
      assert.equal(labels.at(-1).idx, count, "the latest point is always named");
      let end = "Start".length * 7.2;
      for (const { idx, text } of labels) {
        const half = (text.length * 7.2) / 2;
        assert.ok(idx * gap - half > end, `${count} points: ${text} touches the label before it`);
        end = idx * gap + half;
      }
    }
  }
});

const run = (id, more = {}) => ({
  run_id: String(id), strategy_version_id: "1", control_state: "stopped", started_utc_ms: id * 86400000,
  ended_utc_ms: id * 86400000 + 3600000, end_reason: null, trades: 1, settled_trades: 1, unsettled_trades: 0,
  wins: 1, losses: 0, settled_net_usd: "1.50", total_fees_usd: "0.05", error: null, ...more,
});
const allTime = (more = {}) => ({
  runs: 2, unreadable_runs: [], first_started_utc_ms: 86400000, trades: 2, settled_trades: 2, unsettled_trades: 0,
  wins: 2, losses: 0, settled_net_usd: "3.00", total_fees_usd: "0.10", ...more,
});
const shownText = (node) => [node.textContent, ...node.children.map(shownText)].filter(Boolean).join(" ");

test("dashboard keeps the current run apart from all runs and names what is missing", () => {
  const { recordRows, recordNote, runEnding, mergeRuns } = loadDashboardHelpers();
  const plain = (value) => JSON.parse(JSON.stringify(value));

  const open = run(2, { control_state: "active", ended_utc_ms: null, settled_net_usd: null, settled_trades: 0, unsettled_trades: 1, wins: 0 });
  const [current, all] = plain(recordRows({ current_run_id: "2", runs: [open, run(1)], all_time: allTime() }));
  assert.deepEqual([current.label, current.note, current.net, current.unsettled], ["Current run", "run 2", null, 1]);
  assert.deepEqual([all.label, all.note, all.net], ["All runs", "2 runs, the current one included", "3.00"]);
  assert.equal(recordRows({ current_run_id: "2", runs: [run(2), run(1)], all_time: allTime() })[0].label, "Latest run");
  assert.equal(recordRows({ current_run_id: null, runs: [], all_time: allTime({ runs: 0 }) }).length, 0);

  assert.equal(recordNote({ all_time: allTime({ runs: 0, settled_net_usd: null }) }), "No runs recorded yet.");
  assert.equal(recordNote({ all_time: allTime({ settled_net_usd: null }) }), "No settled trades yet.");
  assert.match(recordNote({ all_time: allTime({ unreadable_runs: ["1"] }) }), /^Incomplete: run 1 cannot be read/);
  assert.match(recordNote({ all_time: allTime({ unreadable_runs: ["1", "2", "3", "4", "5", "6"] }) }), /runs 1, 2, 3, 4, 5 and 1 more cannot/);

  assert.equal(runEnding(open).ended, "Not ended");
  assert.equal(runEnding(run(1)).why, "Stopped, reason not saved");
  assert.equal(runEnding(run(1, { end_reason: "daily_loss" })).why, "Daily loss limit reached");
  // The run may have been reopened after the error and ended later, so the error is not called its end.
  assert.equal(runEnding(run(1, { end_reason: "unavailable_evidence" })).why, "Error saved: Price data was missing");
  assert.equal(runEnding(run(1, { control_state: "unresolved" })).why, "Needs checking");
  assert.equal(runEnding(run(1, { error: "damaged" })).why, "Records cannot be read");

  // A refresh keeps the earlier runs that were loaded, each once.
  const shown = { runs: [run(4), run(3), run(2), run(1)], next_cursor: null };
  const merged = mergeRuns(shown, { runs: [run(5), run(4), run(3)], next_cursor: "3" });
  assert.deepEqual(plain(merged.runs.map((r) => r.run_id)), ["5", "4", "3", "2", "1"]);
  assert.equal(merged.next_cursor, null);
  // Runs 6 and 5 would be missing between the two, so the earlier ones are loaded again.
  const apart = mergeRuns(shown, { runs: [run(8), run(7)], next_cursor: "7" });
  assert.deepEqual([plain(apart.runs.map((r) => r.run_id)), apart.next_cursor], [["8", "7"], "7"]);
});

test("dashboard reads past runs only in the journal and only when something changed", async () => {
  const score = { slug: "a", name: "A", run_id: "2", control_state: "active", settled_net_usd: "1.50" };
  const answer = (asked, failing = () => false) => async (url) => {
    asked.push(url);
    if (url.includes("/runs")) {
      if (failing()) return reply(500, { error: "the saved records of 'a' cannot be read" });
      return reply(200, { all_time: allTime(), current_run_id: "2", runs: [run(2, { control_state: "active" }), run(1)], next_cursor: null });
    }
    if (url.includes("/history")) return reply(200, { slug: "a", name: "A", markets: [], run: {} });
    if (url !== "/api/status") return reply(200, { strategies: [], recordings: [] });
    return reply(200, { mode: "paper", runtime_state: "live_arena", scorecard: { strategies: [{ ...score }] }, sources: {}, controls: {} });
  };
  const runsAsked = (asked) => asked.filter((url) => url.includes("/runs")).length;

  const overview = [];
  const first = openPage(answer(overview));
  await first.settle();
  first.tick(2000);
  await first.settle();
  assert.equal(runsAsked(overview), 0, "the overview must not read past runs");

  const asked = [];
  let failing = false;
  let now = 1e12;
  const { $, tick, settle } = openPage(answer(asked, () => failing), () => now, false, "#journal");
  const poll = async () => { tick(2000); await settle(); };
  await settle();
  assert.equal(runsAsked(asked), 1);
  const record = shownText($("record-tbody"));
  assert.match(record, /Current run .*\+\$1\.50.*All runs .*\+\$3\.00/);
  assert.match(shownText($("runs-tbody")), /Run 2, current .*Run 1 .*Stopped, reason not saved/);
  await poll();
  await poll();
  assert.equal(runsAsked(asked), 1, "nothing changed, so nothing is read again");

  // Opening a run shows its own markets, and a later status answer does not take them away.
  const button = $("runs-tbody").children[1].children.at(-1).children[0];
  await button.on.click();
  assert.equal(asked.at(-1), "/api/strategies/a/history?run=1");
  assert.equal($("journal-run-title").textContent, "Markets in Run 1");
  score.settled_net_usd = "2.00";
  await poll();
  assert.equal(runsAsked(asked), 2);
  assert.equal($("journal-run-title").textContent, "Markets in Run 1");
  await $("btn-current-run").on.click();
  assert.equal($("journal-run-title").textContent, "Markets in the Current Run");

  // A restart's new run is noticed even before it has any figures; a failure is named and retried.
  failing = true;
  score.run_id = "3";
  await poll();
  assert.match($("record-note").textContent, /could not be loaded, so these figures may be old: the saved records of 'a' cannot be read/);
  const failed = runsAsked(asked);
  await poll();
  assert.equal(runsAsked(asked), failed);
  failing = false;
  now += 31000;
  await poll();
  assert.equal(runsAsked(asked), failed + 1);
  assert.match($("record-note").textContent, /^Settled trades only/);
});

// Two strategies whose requests a test answers by hand: `answer(url part, status, body)` settles the
// oldest open request for it, so any order can be played.
function twoStrategies(hash = "#journal") {
  const scores = ["a", "b"].map((slug) => ({
    slug, name: `Strategy ${slug.toUpperCase()}`, run_id: "31", control_state: "active", settled_net_usd: "1.00",
    skip_reasons: { condition_false: 4 },
  }));
  const open = [];
  const asked = [];
  let now = 1e12;
  const page = openPage((url, options) => {
    // The daily figure's own read of the same address: it shows no market.
    if (url.includes("/history") && !options.signal) return Promise.resolve(reply(200, { run: {} }));
    if (url.includes("/history") || url.includes("/runs")) {
      asked.push(url);
      const request = { url, gone: false };
      options.signal?.addEventListener("abort", () => { request.gone = true; });
      return new Promise((resolve) => open.push(Object.assign(request, { resolve })));
    }
    if (url === "/api/strategies/replay") {
      return Promise.resolve(reply(200, { result: { report: { slug: "r", name: "Replayed", error: "made up" }, markets: [] }, recording: { path: "p" } }));
    }
    if (url !== "/api/status") return Promise.resolve(reply(200, { strategies: [], recordings: [] }));
    return Promise.resolve(reply(200, {
      mode: "paper", runtime_state: "live_arena", scorecard: { strategies: scores.map((s) => ({ ...s })) }, sources: {}, controls: {},
    }));
  }, () => now, false, hash);
  const { $, tick, settle } = page;
  const answer = async (part, status, body) => {
    // A request the page gave up on is answered only when no other is open: a late answer.
    const live = open.findIndex((request) => request.url.endsWith(part) && !request.gone);
    const at = live === -1 ? open.findIndex((request) => request.url.endsWith(part)) : live;
    assert.notEqual(at, -1, `nothing asked for ${part}; open: ${open.map((o) => o.url)}`);
    open.splice(at, 1)[0].resolve(reply(status, body));
    await settle();
  };
  const markets = (slug, id, names, next_cursor = null) => ({
    slug, name: `Strategy ${slug.toUpperCase()}`, mode: "paper", run: { run_id: String(id) }, next_cursor,
    markets: names.map((name) => ({ paper_market_id: name, source_market_id: name, reason: "condition_false" })),
  });
  const runs = (from, to, next_cursor, current = from) => ({
    all_time: allTime({ runs: 31 }), current_run_id: String(current), next_cursor,
    runs: Array.from({ length: from - to + 1 }, (_, i) => run(from - i, from - i === current ? { control_state: "active", ended_utc_ms: null } : {})),
  });
  return {
    $, settle, asked, answer, markets, runs, scores, view: page.view, focused: page.focused,
    poll: async (ms = 2000) => { now += ms; tick(2000); await settle(); },
    waiting: (part) => open.filter((request) => request.url.endsWith(part) && !request.gone).length,
    choose: async (slug) => { $("journal-strategy-select").on.change({ target: { value: slug } }); await settle(); },
    press: async (id) => { $(id).on.click(); await settle(); },
    openRun: async (id) => {
      const row = $("runs-tbody").children.find((tr) => shownText(tr).startsWith(`Run ${id} `) || shownText(tr).startsWith(`Run ${id},`));
      row.children.at(-1).children[0].on.click();
      await settle();
    },
    listed: () => $("runs-tbody").children.map((tr) => shownText(tr).match(/^Run (\d+)/)?.[1]),
  };
}

test("dashboard never drops a refresh of the runs for a press on Load Earlier Runs, nor the press for a refresh", async () => {
  const { $, settle, asked, answer, markets, runs, scores, poll, choose, press, listed } = twoStrategies();
  await settle();
  await answer("a/history", 200, markets("a", 30, []));
  scores[0].run_id = "30";
  await answer("a/runs", 200, runs(30, 6, "6"));
  await poll();
  await answer("a/runs", 200, runs(30, 6, "6"));
  await answer("a/history", 200, markets("a", 30, []));

  // After a restart run 31 is new, and the press comes while the refresh is still loading.
  scores[0].run_id = "31";
  await poll();
  await press("btn-more-runs");
  await answer("a/runs", 200, runs(31, 7, "7"));
  assert.doesNotMatch(shownText($("record-tbody")), /No runs recorded/);
  assert.match(shownText($("record-tbody")), /Current run run 31/);
  assert.equal(asked.at(-1), "/api/strategies/a/runs?before=6", "asks for the runs after the last one shown");
  // A change meanwhile waits for the pressed page, then is read.
  scores[0].settled_net_usd = "2.00";
  await poll();
  await answer("a/runs?before=6", 200, runs(5, 1, null, 31));
  const every = Array.from({ length: 31 }, (_, i) => String(31 - i));
  assert.deepEqual(listed(), every);
  assert.match(shownText($("record-tbody")), /Current run run 31/);
  await poll();
  await answer("a/runs", 200, runs(31, 7, "7"));
  assert.deepEqual(listed(), every, "a refresh keeps the earlier runs, each once");

  // An earlier page that already names a newer current run is not joined to the older list.
  await answer("a/history", 200, markets("a", 31, []));
  scores[1].run_id = "30";
  await choose("b");
  await answer("b/runs", 200, runs(30, 6, "6"));
  await press("btn-more-runs");
  await answer("b/runs?before=6", 200, runs(5, 1, null, 31));
  await answer("b/runs", 200, runs(31, 7, "7"));
  assert.equal(listed()[0], "31");
  assert.match(shownText($("record-tbody")), /Current run run 31/);
});

test("dashboard never shows one run's markets under another's name", async () => {
  const { $, settle, asked, answer, markets, runs, scores, poll, press, openRun } = twoStrategies();
  const rows = () => shownText($("journal-tbody"));
  await settle();
  await answer("a/runs", 200, runs(31, 7, "7"));
  await answer("a/history", 200, markets("a", 31, ["A-NOW"]));
  assert.match(rows(), /A-NOW/);
  assert.equal($("skip-bar").children.length, 1);

  // A past run: the rows before it go at once, and the current run's counts with them.
  await openRun(9);
  assert.equal($("journal-run-title").textContent, "Markets in Run 9");
  assert.equal(rows(), "Loading…");
  assert.equal($("skip-bar").children.length, 0);
  await answer("a/history?run=9", 200, markets("a", 9, ["A-NINE"]));
  assert.match(rows(), /A-NINE/);
  // A refresh of the figures neither replaces nor reads it again.
  const before = asked.filter((url) => url.includes("a/history")).length;
  scores[0].settled_net_usd = "2.00";
  await poll();
  assert.equal(asked.filter((url) => url.includes("a/history")).length, before);
  assert.match(rows(), /A-NINE/);

  // A failed opening names the run that was asked for, never the one before.
  await openRun(8);
  assert.equal(rows(), "Loading…");
  await answer("a/history?run=8", 500, { error: "damaged" });
  assert.equal($("journal-run-title").textContent, "Markets in Run 8");
  assert.match(rows(), /could not be loaded/);
  // The current run's own rows are still there, and are read again because the figures changed.
  await press("btn-current-run");
  assert.equal($("journal-run-title").textContent, "Markets in the Current Run");
  assert.match(rows(), /^A-NOW /);
  await answer("a/history", 200, markets("a", 31, ["A-NEXT"]));
  assert.match(rows(), /^A-NEXT /);

  // A restart: the ended run's markets do not stand under the new current run.
  scores[0].run_id = "32";
  await poll();
  assert.equal(rows(), "Loading…");
  await answer("a/history", 200, markets("a", 32, ["A-FIRST"], "77"));
  assert.match(rows(), /A-FIRST/);
  // Neither do a newer run's when more of the older run's were asked for.
  await press("btn-load-more");
  await answer("a/history?before=77", 200, markets("a", 33, ["A-NEWER"]));
  assert.doesNotMatch(rows(), /A-FIRST/);
  await answer("a/history", 200, markets("a", 33, ["A-NEWER"], "88"));
  assert.match(rows(), /A-NEWER/);

  // More markets asked for during a refresh: both arrive.
  scores[0].run_id = "33";
  await poll();
  await press("btn-load-more");
  await answer("a/history", 200, markets("a", 33, ["A-NEWEST", "A-NEWER"], "88"));
  await answer("a/history?before=88", 200, markets("a", 33, ["A-OLDER"]));
  assert.match(rows(), /A-NEWEST.*A-NEWER.*A-OLDER/);
});

test("dashboard never shows one strategy's markets under another's name", async () => {
  const { $, settle, answer, markets, runs, poll, choose, openRun, waiting } = twoStrategies();
  const rows = () => shownText($("journal-tbody"));
  const chart = () => shownText($("overview-chart-wrap"));
  await settle();
  await answer("a/runs", 200, runs(31, 7, "7"));
  await answer("a/history", 200, markets("a", 31, ["A-NOW"]));
  await openRun(9);
  await answer("a/history?run=9", 200, markets("a", 9, ["A-NINE"]));

  // The other strategy: nothing of the first is left under its name, also when its request fails.
  await choose("b");
  assert.equal($("journal-run-title").textContent, "Markets in the Current Run");
  assert.match($("journal-subtitle").textContent, /^Strategy B/);
  assert.match($("overview-chart-title").textContent, /Strategy B$/);
  assert.equal(rows(), "Loading…");
  assert.equal(chart(), "Loading…");
  assert.doesNotMatch(shownText($("runs-tbody")), /Run \d/);
  await answer("b/history", 500, { error: "broken" });
  assert.match(rows(), /could not be loaded/);
  assert.match(chart(), /could not be loaded/);
  assert.equal($("journal-run-title").textContent, "Markets in the Current Run");
  // It is asked again by itself, without waiting for a trade.
  await poll();
  assert.equal(waiting("b/history"), 0);
  await poll(31000);
  await answer("b/history", 200, markets("b", 31, ["B-NOW"]));
  assert.match(rows(), /B-NOW/);

  // Answers that come after the choice moved on are ignored, failed ones too.
  await choose("a");
  await choose("b");
  await answer("b/history", 200, markets("b", 31, ["B-NOW"]));
  await answer("a/history", 200, markets("a", 31, ["A-LATE"]));
  assert.match(rows(), /B-NOW/);
  await choose("a");
  await choose("b");
  await answer("a/history", 500, {});
  assert.equal(rows(), "Loading…");
  await answer("b/history", 200, markets("b", 31, ["B-NOW"]));
  assert.doesNotMatch(rows(), /A-|could not/);
  await answer("a/runs", 200, runs(31, 30, null));
  assert.doesNotMatch(shownText($("runs-tbody")), /Run \d/, "the runs of A stood under B");
});

test("dashboard updates the list of runs without taking away the button a reader is on", async () => {
  const { $, settle, answer, runs, scores, poll, asked, openRun, listed } = twoStrategies();
  await settle();
  await answer("a/runs", 200, runs(31, 29, null));
  const button = (i) => $("runs-tbody").children[i].children.at(-1).children[0];
  const [first, second] = [button(0), button(1)];
  const kept = (node) => assert.ok(!node.wasRemoved);

  scores[0].run_id = "32";
  await poll();
  const next = runs(32, 30, null);
  next.runs[1].settled_net_usd = "7.00";
  await answer("a/runs", 200, next);
  assert.deepEqual(listed(), ["32", "31", "30"]);
  assert.ok(button(1) === first && button(2) === second);
  [first, second, ...$("runs-tbody").children].forEach(kept);
  const row = shownText($("runs-tbody").children[1]);
  assert.match(row, /^Run 31 /, "no longer the current run");
  assert.match(row, /\+\$7\.00/);
  await openRun(31);
  assert.equal(asked.at(-1), "/api/strategies/a/history?run=31", "the kept button opens its run as a past one");
});

test("dashboard labels the overview's result as the current run's", async () => {
  assert.match(fs.readFileSync(path.join(dashboardDir, "index.html"), "utf8"), /id="kpi-settled-label">Current Run</);
  const { $, settle } = twoStrategies("");
  await settle();
  assert.equal($("kpi-settled-label").textContent, "Current Run");
});

test("dashboard keeps the warning on old figures until they are read again", async () => {
  // With the press after the failed refresh, and with the press already waiting during it.
  for (const waiting of [false, true]) {
    const { $, settle, answer, runs, scores, poll, press, asked } = twoStrategies();
    const note = () => $("record-note").textContent;
    await settle();
    await answer("a/runs", 200, runs(31, 7, "7"));
    scores[0].settled_net_usd = "9.00";
    await poll();
    if (waiting) await press("btn-more-runs");
    await answer("a/runs", 500, { error: "broken" });
    assert.match(note(), /may be old: broken/);
    if (!waiting) await press("btn-more-runs");
    else await poll(31000);
    assert.equal(asked.at(-1), "/api/strategies/a/runs", "the old figures are read again before earlier runs");
    assert.match(note(), /may be old/);
    const fresh = runs(31, 7, "7");
    fresh.runs[0].settled_net_usd = "9.00";
    await answer("a/runs", 200, fresh);
    assert.doesNotMatch(note(), /may be old/);
    assert.match(shownText($("record-tbody")), /Current run run 31 \+\$9\.00/);
    await answer("a/runs?before=7", 500, { error: "broken" });
    assert.match(note(), /^Earlier runs could not be loaded: broken/, "the figures shown are not old");
    await poll(31000);
    await answer("a/runs?before=7", 200, runs(6, 1, null, 31));
    assert.match(note(), /^Settled trades only/);
  }
});

test("dashboard's chart loads after a past run and a replay, and retries after one", async () => {
  const { $, settle, answer, markets, runs, poll, openRun, press, view } = twoStrategies();
  const chart = () => shownText($("overview-chart-wrap"));
  const replay = async () => { view("lab"); $("inspector-json").value = "{}"; await press("btn-replay"); };
  const settled = (names) => {
    const page = markets("a", 31, names);
    for (const row of page.markets) row.settled_net = "100000000";
    return page;
  };
  await settle();
  await answer("a/runs", 200, runs(31, 1, null));
  await openRun(9);
  await replay();
  assert.equal($("journal-run-title").textContent, "Markets in This Replay");
  view("arena");
  await poll();
  await answer("a/history", 200, settled(["A-NOW"]));
  assert.match(chart(), /A-NOW/);

  // A load that failed before the replay is tried again on the overview.
  const other = twoStrategies("");
  await other.settle();
  await other.answer("a/history", 500, {});
  assert.match(shownText(other.$("overview-chart-wrap")), /could not be loaded/);
  assert.equal(other.$("status-banner").hidden, false);
  other.$("btn-dismiss-banner").on.click();
  await other.poll(31000);
  await other.answer("a/history", 500, {});
  assert.ok(other.$("status-banner").hidden, "a failed retry brings the closed message back");
  other.view("lab");
  other.$("inspector-json").value = "{}";
  await other.press("btn-replay");
  other.view("arena");
  await other.poll(31000);
  await other.answer("a/history", 200, markets("a", 31, []));
  assert.match(shownText(other.$("overview-chart-wrap")), /No finished trades yet/);
});

test("dashboard loses neither a Refresh nor a Load Earlier press, in any order", async () => {
  const { $, settle, answer, markets, runs, press, waiting } = twoStrategies();
  await settle();
  await answer("a/runs", 200, runs(31, 1, null));
  await answer("a/history", 200, markets("a", 31, ["M3"], "3"));
  await press("btn-refresh");
  await press("btn-load-more");
  await press("btn-refresh");
  assert.equal(waiting("a/history"), 1, "the second Refresh replaces the first");
  await answer("a/history", 200, markets("a", 31, ["M4", "M3"], "3"));
  await answer("a/history?before=3", 200, markets("a", 31, ["M3", "M2"], "2"));
  assert.match(shownText($("journal-tbody")), /M4.*M3.*M2/);
  assert.equal(shownText($("journal-tbody")).match(/M3/g).length, 1, "a market was doubled");
  assert.equal(waiting("a/history?before=2"), 0, "one press loads one page");
});

test("dashboard gives up on a request that is never answered, and Refresh frees it at once", async () => {
  const { $, settle, answer, markets, runs, scores, poll, press, waiting, asked } = twoStrategies();
  await settle();
  await answer("a/history", 200, markets("a", 31, []));
  await answer("a/runs", 200, runs(31, 1, null));
  for (let change = 2; change < 25; change += 1) {
    scores[0].settled_net_usd = `${change}.00`;
    await poll();
  }
  assert.equal(waiting("a/runs"), 1, "changes piled up requests");
  await press("btn-refresh");
  assert.equal(waiting("a/runs"), 1);
  assert.equal(asked.filter((url) => url.endsWith("/runs")).length, 3, "Refresh asked nothing new");
  await poll(61000);
  assert.match($("record-note").textContent, /may be old: no answer within a minute/);
  await poll(31000);
  await answer("a/runs", 200, runs(31, 1, null));
  assert.match($("record-note").textContent, /^Settled trades only/);
});

test("dashboard's list never marks an ended run as the current one", async () => {
  const { $, settle, answer, markets, runs, scores, poll } = twoStrategies();
  const row = (i) => $("runs-tbody").children[i];
  await settle();
  await answer("a/history", 200, markets("a", 31, []));
  await answer("a/runs", 200, runs(31, 30, null));
  assert.match(shownText(row(0)), /^Run 31, current/);
  assert.deepEqual([row(0).dataset.selected, row(1).dataset.selected], ["true", "false"]);
  scores[0].run_id = "32";
  await poll();
  for (const status of [null, 500]) {
    if (status) await answer("a/runs", status, { error: "broken" });
    assert.match(shownText(row(0)), /^Run 31 /);
    assert.equal(row(0).dataset.selected, "false");
    assert.match(shownText($("record-tbody")), /^Previous run run 31 .* All runs 31 runs, the previous one included/);
  }
});

test("dashboard's run buttons: focus goes on after the last page, and a damaged run cannot be opened", async () => {
  const { $, settle, answer, runs, press, focused, waiting } = twoStrategies();
  const button = (i) => $("runs-tbody").children[i].children.at(-1).children[0];
  await settle();
  const page = runs(31, 7, "7");
  page.runs[1].error = "damaged";
  await answer("a/runs", 200, page);
  assert.deepEqual([button(0).disabled, button(1).disabled], [false, true]);
  $("btn-more-runs").focus();
  await press("btn-more-runs");
  await press("btn-more-runs");
  assert.equal(waiting("a/runs?before=7"), 1, "one press at a time");
  await answer("a/runs?before=7", 200, runs(6, 1, null, 31));
  assert.ok($("btn-more-runs").hidden && focused() === button(25));

  const none = twoStrategies();
  await none.settle();
  await none.answer("a/runs", 200, { all_time: allTime({ runs: 0 }), current_run_id: null, runs: [], next_cursor: null });
  assert.match(shownText(none.$("runs-tbody")), /^No runs recorded yet\.$/);
});

// A made-up server and reader for the random test below. A market is named strategy|run|number, the
// newest having the highest number, which is also the figure in the status answer.
function randomPage(seed) {
  let random = seed;
  const below = (n) => {
    random = (Math.imul(random, 1103515245) + 12345) >>> 0;
    return (random >>> 8) % n;
  };
  const truth = { a: { run: 30, n: 2 }, b: { run: 40, n: 3 } };
  let seen = null; // the last status answer the page got
  let now = 1e12;
  const open = [];
  const history = (slug, id, before) => {
    const last = id === truth[slug].run ? truth[slug].n : 6;
    const from = before ? before - 1 : last;
    const ids = Array.from({ length: Math.min(from, 3) }, (_, i) => from - i);
    return {
      slug, name: `Strategy ${slug}`, mode: "paper", run: { run_id: String(id) }, next_cursor: from > 3 ? String(from - 2) : null,
      markets: ids.map((n) => ({ paper_market_id: n, source_market_id: `${slug}|${id}|${n}`, reason: "x", settled_net: "100000000", open_utc_ms: n })),
    };
  };
  const list = (slug, before) => {
    const { run: current, n } = truth[slug];
    const from = before ? before - 1 : current;
    const ids = Array.from({ length: Math.min(from, 25) }, (_, i) => from - i);
    return {
      all_time: allTime({ runs: current, settled_net_usd: `${1000 + n}.00` }), current_run_id: String(current),
      next_cursor: from > 25 ? String(from - 24) : null,
      runs: ids.map((id) => run(id, { strategy_version_id: slug, settled_net_usd: `${id === current ? n : 6}.00`, control_state: id === current ? "active" : "stopped" })),
    };
  };
  const page = openPage((url, options = {}) => {
    if (url === "/api/status") {
      seen = structuredClone(truth);
      return Promise.resolve(reply(200, {
        mode: "paper", runtime_state: "live_arena", sources: {}, controls: {},
        scorecard: { strategies: ["a", "b"].map((slug) => ({ slug, name: `Strategy ${slug}`, run_id: String(truth[slug].run), control_state: "active", settled_net_usd: `${truth[slug].n}.00` })) },
      }));
    }
    if (url === "/api/strategies/replay") {
      const markets = [{ paper_market_id: 1, source_market_id: "replay|0|1", reason: "x" }];
      return Promise.resolve(reply(200, { result: { report: { slug: "r", name: "Replayed", error: "made up" }, markets }, recording: { path: "p" } }));
    }
    const [, slug, what, query] = /strategies\/([ab])\/(runs|history)\??(.*)$/.exec(url) || [];
    if (!slug) return Promise.resolve(reply(200, { strategies: [], recordings: [] }));
    if (what === "history" && !options.signal) return Promise.resolve(reply(200, { run: {} }));
    const asked = new URLSearchParams(query);
    const id = Number(asked.get("run")) || truth[slug].run;
    const body = what === "runs" ? list(slug, Number(asked.get("before"))) : history(slug, id, Number(asked.get("before")));
    return new Promise((resolve, reject) => {
      const request = { what, slug, past: asked.get("run"), body, resolve, gone: false };
      open.push(request);
      // A browser fails an aborted request at once, but an answer already on its way can still come.
      if (options.signal) options.signal.addEventListener("abort", () => {
        request.gone = true;
        if (below(2)) reject(Object.assign(new Error("aborted"), { name: "AbortError" }));
      });
    });
  }, () => now, false, ["", "#journal"][below(2)]);
  const { $ } = page;
  const settle = async () => { for (let i = 0; i < 6; i += 1) await new Promise(setImmediate); };
  const user = { view: "arena", slug: "a", past: null, replay: false };
  const answer = (at, status) => {
    const [request] = open.splice(at, 1);
    request.resolve(status === 200 ? reply(200, request.body) : reply(status, { error: "broken" }));
  };
  const poll = (ms) => { now += ms; page.tick(2000); };
  const go = (view) => {
    page.view(view);
    user.view = view;
    if (view === "arena") user.past = null;
  };
  const choose = (slug) => {
    $("journal-strategy-select").on.change({ target: { value: slug } });
    Object.assign(user, { slug, past: null, replay: false });
  };
  const steps = {
    poll: () => poll(2000),
    wait: () => poll([10000, 31000, 61000][below(3)]),
    trade: () => { truth[["a", "b"][below(2)]].n += 1; poll(2000); },
    restart: () => { const own = truth[["a", "b"][below(2)]]; own.run += 1; own.n = 1; if (below(2)) poll(2000); },
    answer: () => { if (open.length) answer(below(open.length), 200); },
    fail: () => { if (open.length) answer(below(open.length), 500); },
    choose: () => choose(["a", "b"][below(2)]),
    view: () => go(["arena", "lab", "journal"][below(3)]),
    refresh: () => $("btn-refresh").on.click(),
    moreRuns: () => { if (user.view === "journal" && !user.replay && !$("btn-more-runs").hidden) $("btn-more-runs").on.click(); },
    moreMarkets: () => { if (user.view === "journal" && !$("btn-load-more").hidden) $("btn-load-more").on.click(); },
    openRun: () => {
      const rows = $("runs-tbody").children.filter((tr) => /^Run/.test(shownText(tr)));
      if (user.view !== "journal" || user.replay || !rows.length) return;
      const row = rows[below(Math.min(rows.length, 3))];
      const [, id, marked] = /^Run (\d+)(, current)?/.exec(shownText(row));
      row.children.at(-1).children[0].on.click();
      user.past = marked ? null : id;
    },
    currentRun: () => { if (user.view === "journal" && !$("btn-current-run").hidden) { $("btn-current-run").on.click(); user.past = null; } },
    replay: () => {
      if (user.view !== "lab") return;
      $("inspector-json").value = "{}";
      $("btn-replay").on.click();
      Object.assign(user, { past: null, replay: true });
    },
  };

  // What must hold after every step. `rested`: everything was answered and had time to be retried.
  const check = (rested) => {
    const known = seen[user.slug];
    const live = open.filter((request) => !request.gone);
    const loads = (what, past = null) => live.some((request) => request.what === what && request.slug === user.slug && request.past === past);
    assert.ok(live.length <= 3, `${live.length} requests open`);
    // `text` shows the markets of `run` (null: the current one), `warning` stands beside them.
    const markets = (text, warning, past, name) => {
      if (/Loading|Not loaded/.test(text)) assert.ok(loads("history", past), `${name} says "${text}" and nothing is asked`);
      const shown = [...text.matchAll(/([ab]|replay)\|(\d+)\|(\d+)/g)].map(([, slug, id, n]) => ({ slug, id: Number(id), n: Number(n) }));
      const newest = Math.max(0, ...shown.map((row) => row.n));
      for (const row of shown) {
        assert.equal(row.slug, user.slug, `${name} shows another strategy`);
        assert.ok(past ? row.id === Number(past) : row.id >= known.run, `${name} shows run ${row.id}`);
        assert.equal(row.id, shown[0].id, `${name} mixes runs`);
      }
      assert.equal(new Set(shown.map((row) => row.n)).size, shown.length, `${name} doubles a market`);
      if (shown.length) assert.equal(newest - shown.length + 1, Math.min(...shown.map((row) => row.n)), `${name} misses a market`);
      if (past) return assert.ok(!rested || shown.length, `${name} never came`);
      const old = shown.length && shown[0].id === known.run && newest < known.n;
      if (old && !loads("history")) assert.match(warning, /may be old/, `${name} is old without a warning`);
      if (rested) assert.deepEqual([shown[0]?.id, newest, /could not|old/.test(warning)], [known.run, known.n, false], `${name} never caught up`);
    };
    if (user.view === "arena") {
      assert.equal($("overview-chart-title").textContent, `Profit Over Time: Strategy ${user.slug}`);
      markets(shownText($("overview-chart-wrap")), $("overview-chart-meta").textContent, null, "chart");
    }
    if (user.view !== "journal") return;
    const title = $("journal-run-title").textContent;
    assert.equal(title, user.replay ? "Markets in This Replay" : user.past ? `Markets in Run ${user.past}` : "Markets in the Current Run");
    if (user.replay) return assert.match(shownText($("journal-tbody")), /^replay\|0\|1 /);
    assert.match($("journal-subtitle").textContent, new RegExp(`^Strategy ${user.slug}`));
    markets(shownText($("journal-tbody")), $("journal-subtitle").textContent, user.past, "journal");

    const note = $("record-note").textContent;
    const rows = $("runs-tbody").children.map(shownText).filter((text) => /^Run/.test(text));
    if (/Loading|Not loaded/.test(note)) assert.ok(loads("runs"), `runs say "${note}" and nothing is asked`);
    if (!rows.length) return assert.ok(!rested, "runs never came");
    assert.doesNotMatch(note, /Loading|No runs/);
    const ids = rows.map((text) => Number(/^Run (\d+)/.exec(text)[1]));
    assert.deepEqual(ids, ids.map((_, i) => ids[0] - i), "a run is missing, doubled or out of order");
    for (const text of rows) assert.match(text, new RegExp(`strategy version ${user.slug}`));
    const record = shownText($("record-tbody"));
    const [, label, id, own, all] = /^(\w+) run run (\d+) \+\$(\d+)\.00.*\+\$1,?0*(\d+)\.00/.exec(record);
    assert.equal(own, all, "the current run and the total are of different times");
    assert.equal(label, Number(id) < known.run ? "Previous" : "Current");
    rows.forEach((text, i) => assert.equal(/^Run \d+, current/.test(text), ids[i] >= Math.max(known.run, ids[0]), `${text} beside run ${known.run}`));
    const old = Number(id) < known.run || (Number(id) === known.run && Number(own) < known.n);
    if (old && !loads("runs")) assert.match(note, /may be old/, "the runs are old without a warning");
    if (rested) {
      assert.ok(!old, "the runs never caught up");
      assert.match(note, /^Settled trades only/);
    }
  };
  const names = Object.keys(steps).flatMap((name) => Array(({ answer: 5, trade: 3, fail: 2, poll: 2, view: 2 })[name] || 1).fill(name));
  return {
    done: [],
    async start() { await settle(); if ($("view-arena").hidden) user.view = "journal"; },
    async step() {
      const name = names[below(names.length)];
      this.done.push(name);
      steps[name]();
      await settle();
      if (seen) check(false);
    },
    // Nothing more happens, every request is answered: all there is to show must be shown.
    async rest() {
      this.done.push("rest");
      for (let i = 0; i < 6; i += 1) {
        poll([2000, 31000][i % 2]);
        await settle();
        while (open.length) { answer(0, 200); await settle(); }
      }
      check(true);
    },
  };
}

test("dashboard stays right in any order of answers, failures, choices, restarts and presses", async () => {
  const failures = [];
  for (let seed = 1; seed <= (Number(process.env.DASHBOARD_SEEDS) || 60); seed += 1) {
    const page = randomPage(seed);
    try {
      await page.start();
      for (let round = 0; round < 6; round += 1) {
        for (let i = 0; i < 30; i += 1) await page.step();
        await page.rest();
      }
    } catch (error) {
      failures.push(`seed ${seed}, after ${page.done.slice(-12).join(", ")}: ${error.message.split("\n")[0]}`);
    }
  }
  assert.deepEqual(failures, []);
});
