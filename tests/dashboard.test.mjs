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

// Runs app.js against stand-in elements: `status()` answers /api/status, `tick(ms)` fires the timers
// that run every `ms`, `deviceNow` is the phone's own clock, and `touch` makes it a touch screen.
function openPage(fetch, deviceNow = Date.now, touch = false) {
  const elements = new Map();
  const node = () => ({
    textContent: "", className: "", hidden: false, value: "", options: [], selectedOptions: [],
    dataset: {}, style: { setProperty() {} }, classList: { add() {}, remove() {}, toggle() {} }, on: {},
    addEventListener(type, handler) { this.on[type] = handler; },
    setAttribute() {}, removeAttribute() {}, getAttribute: () => null, appendChild: (child) => child,
    replaceChildren() {}, querySelectorAll: () => [], querySelector: node, closest: () => null, open: false, close() { this.open = false; }, showModal() { this.open = true; }, focus() {},
  });
  const $ = (id) => elements.get(id) ?? elements.set(id, node()).get(id);
  $("status-banner").hidden = true;
  const timers = [];
  const made = [];
  const localStorage = { getItem: () => null, setItem() {} };
  const sandbox = {
    document: {
      hidden: false, readyState: "complete", getElementById: $, createElement: () => (made.push(node()), made.at(-1)), createElementNS: node,
      createTextNode: node, querySelectorAll: () => [], addEventListener() {}, documentElement: node(), body: node(),
    },
    window: {
      location: { hash: "", pathname: "/", search: "" }, history: { replaceState() {} }, localStorage,
      setInterval(handler, ms) { timers.push([ms, handler]); },
      matchMedia: (query) => ({ matches: touch && query.includes("coarse"), addEventListener() {} }),
    },
    localStorage, Intl, AbortController, AbortSignal, setTimeout, clearTimeout, fetch,
    Date: class extends Date { static now() { return deviceNow(); } },
  };
  vm.runInNewContext(fs.readFileSync(path.join(dashboardDir, "app.js"), "utf8"), sandbox);
  return {
    $,
    made,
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
  // The reason alone cannot tell a lost feed from a side nobody sells, or too short a history.
  assert.equal(plainWords("unavailable"), "A price or price history the rules use was not there");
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
  assert.deepEqual([live([active, { ...active, error: "storage" }]).title, live([active, { ...active, error: "storage" }]).tone], ["1 of 2 strategies not trading", "loss"]);
  assert.equal(live([{ ...active, error: "storage" }, { control_state: "stopped" }]).title, "Not trading");
  const lost = live([active], { paused: true, pause_saved: false }, "disconnected");
  assert.deepEqual([lost.title, lost.tone], ["Not trading: no prices", "loss"]);
  assert.match(lost.detail, /Kalshi is not connected.*pause is not saved/);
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

test("dashboard never says Running while a coin has no prices, and tells when they stopped", async () => {
  const MIN = 60000;
  const opened = Date.parse("2026-12-26T20:30:00Z");
  const hour = (at) => new Intl.DateTimeFormat(undefined, { hour: "numeric", minute: "2-digit" }).format(at);
  let now = opened + 8 * MIN;
  // One series as the server sends it. `usable` is false even when all is well, and the next market has no prices yet.
  const feed = (series, age_ms, { connection = "open", market = `${series}-A` } = {}) => ({
    sources: [{ source: "kalshi", enabled: true, connection }], current_market: market,
    markets: market ? [{ market_id: market, open_ms: "0", close_ms: "900000" }] : [],
    bindings: market ? [
      { source: "brti", field: "index_value", market_id: null, age_ms: "700", usable: false },
      ...[[market, age_ms], [`${market}-NEXT`, null]].flatMap(([market_id, age]) => ["bid", "buyable_ask"].map((field) => ({ source: "kalshi", field, market_id, age_ms: age, usable: false }))),
    ] : [],
  });
  const strategies = ["a", "b"].map((slug) => ({ slug, name: slug, control_state: "active", settled_net_usd: "0.00", starting_balance_usd: "100.00" }));
  let series;
  let catalog = [{ slug: "a", name: "a", json: "{}" }, { slug: "b", name: "b", json: '{"series":"KXETH15M"}' }];
  const load = async (btc, eth) => {
    series = { ...(btc && { KXBTC15M: btc }), ...(eth && { KXETH15M: eth }) };
    const page = openPage(async (url) => {
      if (url === "/api/strategies") return catalog ? reply(200, { strategies: catalog }) : reply(500, {});
      if (url !== "/api/status") return reply(200, { strategies: [], recordings: [] });
      const [first] = Object.values(series);
      return reply(200, { mode: "paper", runtime_state: "live_arena", server_utc_ms: now, scorecard: { strategies }, controls: {}, sources: { ...first, series } });
    }, () => now);
    await page.settle();
    const title = () => page.$("run-state-title").textContent;
    const badges = () => page.made.map((node) => node.textContent).filter((text) => /^(Running|No prices|Prices not known)$/.test(text)).slice(-2);
    return { ...page, title, badges, poll: async (btc, eth, at = now) => {
      now = at;
      series = { ...(btc && { KXBTC15M: btc }), ...(eth && { KXETH15M: eth }) };
      page.tick(2000);
      await page.settle();
      return title();
    } };
  };
  const eth = feed("KXETH15M", "500");
  const lost = { connection: "disconnected" };
  let page = await load(feed("KXBTC15M", "500"), eth);
  assert.equal(await page.poll(feed("KXBTC15M", "500"), eth), "Running");
  assert.equal(await page.poll(feed("KXBTC15M", "120000"), eth), "Running", "two quiet minutes are not a fault");

  // Bitcoin frozen, though connected, and Ethereum fine; then the next market, which has no age at all.
  const stopped = now - 5 * MIN;
  assert.equal(await page.poll(feed("KXBTC15M", "300000"), eth), `No Bitcoin prices since ${hour(stopped)}`);
  assert.equal(page.$("run-state-dot").className, "dot dot--loss");
  assert.match(page.$("workspace-subtitle").textContent, /1 of 2 strategies cannot buy, or sell early.*Ethereum prices still arrive/);
  for (const gone of [feed("KXBTC15M", null, { market: "KXBTC15M-B" }), feed("KXBTC15M", null, { market: null }), feed("KXBTC15M", null, { ...lost, market: null })]) {
    // Every two seconds an answer, so the page has seen the last price and keeps its time.
    assert.equal(await page.poll(gone, eth, now + 2000), `No Bitcoin prices since ${hour(stopped)}`);
  }

  // Every coin frozen, though each says it is connected.
  assert.equal(await page.poll(feed("KXBTC15M", "300000"), feed("KXETH15M", "240000")), `Not trading since ${hour(now - 4 * MIN)}`);
  assert.doesNotMatch(page.$("workspace-subtitle").textContent, /not connected/);

  // From the first load on, whichever of the two answers comes first.
  page = await load(feed("KXBTC15M", "300000"), eth);
  assert.match(page.$("workspace-subtitle").textContent, /1 of 2 strategies cannot buy/);

  assert.deepEqual(page.badges(), ["No prices", "Running"]);

  // Without the list of strategies the page cannot tell which coin each one trades, so no badge says Running.
  const listed = catalog;
  catalog = null;
  page = await load(feed("KXBTC15M", "300000"), eth);
  assert.deepEqual(page.badges(), ["Prices not known", "Prices not known"]);
  await page.poll(feed("KXBTC15M", "300000"), feed("KXETH15M", "240000"));
  assert.deepEqual(page.badges(), ["No prices", "No prices"]);
  await page.poll(feed("KXBTC15M", "500"), eth);
  assert.deepEqual(page.badges(), ["Running", "Running"]);
  catalog = listed;

  // Loaded only now, the page has no time to give and does not guess one.
  now = opened + 20 * MIN;
  for (const gone of [feed("KXBTC15M", null), feed("KXBTC15M", null, { market: null }), feed("KXBTC15M", null, lost), null]) {
    page = await load(gone, eth);
    assert.equal(await page.poll(gone, eth), "No Bitcoin prices");
  }
  page = await load(feed("KXBTC15M", null, lost), feed("KXETH15M", null, lost));
  assert.equal(await page.poll(feed("KXBTC15M", null, lost), feed("KXETH15M", null, lost)), "Not trading: no prices");
  assert.equal(await page.poll(feed("KXBTC15M", "180000", lost), feed("KXETH15M", "240000", lost)), `Not trading since ${hour(now - 3 * MIN)}`);

  // A fresh market has no price for a moment. Without having seen the last one, all is not known to be well.
  now = opened + 30 * MIN + 5000;
  page = await load(feed("KXBTC15M", null), eth);
  assert.equal(await page.poll(feed("KXBTC15M", null), eth), "Waiting for Bitcoin prices");
  assert.equal(await page.poll(feed("KXBTC15M", "500"), eth, now + 2000), "Running");
  await page.poll(feed("KXBTC15M", "500"), eth, opened + 45 * MIN - 1000);
  await page.poll(feed("KXBTC15M", "500"), eth, now);
  assert.equal(await page.poll(feed("KXBTC15M", null, { market: "KXBTC15M-B" }), eth, now + 2000), "Running", "the usual change of market");
  // Quiet since before the change of market, by less than two minutes.
  assert.equal(await page.poll(feed("KXBTC15M", "130000", { market: "KXBTC15M-A" }), eth, opened + 45 * MIN + 30000), "Running");
});

test("dashboard never shows zeros for money it could not read", async () => {
  const html = fs.readFileSync(path.join(dashboardDir, "index.html"), "utf8");
  for (const id of ["kpi-today", "kpi-settled", "kpi-pending", "kpi-fills", "kpi-winrate"]) {
    assert.match(html, new RegExp(`id="${id}">—<`), `${id} before the first answer`);
  }
  // No answer, an error in place of one, or one without its parts: unknown, never zero or "none yet".
  for (const answer of [() => { throw new Error("offline"); }, () => reply(500, {}), () => reply(200, { error: "status snapshot worker failed" })]) {
    const page = openPage(async (url) => (url === "/api/status" ? answer() : reply(200, { strategies: [], recordings: [] })));
    await page.settle();
    assert.equal(page.$("run-state-title").textContent, "Not connected");
    for (const id of ["kpi-today-note", "kpi-settled-note", "kpi-pending-note", "kpi-fills-note", "kpi-winrate-note", "arena-empty"]) {
      assert.match(page.$(id).textContent, /^Not known/, id);
    }
  }
  const good = { slug: "a", name: "A", control_state: "active", settled_net_usd: "-3.00", starting_balance_usd: "100.00" };
  const unread = { slug: "b", name: "B", control_state: "starting", settled_net_usd: "0.00", starting_balance_usd: "0.00", error: "failed to read run state: storage" };
  let strategies = [unread];
  const { $, tick, settle } = openPage(async (url) => reply(200, url === "/api/status"
    ? { mode: "paper", runtime_state: "live_arena", scorecard: { strategies }, sources: { sources: [], markets: [] }, controls: {} }
    : url === "/api/strategies/a/history" ? { run: { daily_risk: { utc_day: Math.floor(Date.now() / 86400000), settled_net: "100000000" } } }
    : { strategies: [], recordings: [] }));
  await settle();
  assert.equal($("run-state-title").textContent, "1 of 1 strategies could not be read", "it may well be trading");
  assert.equal($("kpi-settled").textContent, "—");
  assert.equal($("kpi-pending").textContent, "—");
  strategies = [good, unread];
  tick(2000);
  await settle();
  // The one that could not be read may hold a trade or a loss, so no large figure stands alone.
  assert.equal($("kpi-settled").textContent, "-$3.00 + 1 unknown");
  assert.equal($("kpi-settled").dataset.sign, "neg");
  assert.equal($("kpi-pending").textContent, "$0.00 + 1 unknown");
  assert.equal($("kpi-today").textContent, "+$1.00 + 1 unknown");
  assert.equal($("kpi-today").dataset.sign, "zero", "not green while a loss may be missing");
  for (const id of ["kpi-settled-note", "kpi-today-note", "kpi-pending-note", "kpi-fills-note", "kpi-winrate-note"]) {
    assert.match($(id).textContent, /1 of 2 strategies/, id);
  }
  strategies = [good, { ...unread, error: null, starting_balance_usd: "100.00" }];
  tick(2000);
  await settle();
  assert.equal($("kpi-pending").textContent, "$0.00");
});

test("dashboard stops saying Running on every strategy once Metten stops answering", async () => {
  let gone = false;
  const strategies = [["a", "active", null], ["b", "paused", null], ["c", "stopped", "ended: storage"]].map(([slug, control_state, error]) =>
    ({ slug, name: slug, control_state, error, settled_net_usd: "1.00", starting_balance_usd: "100.00" }));
  const { $, made, tick, settle } = openPage(async (url) => {
    if (url !== "/api/status") return reply(200, { strategies: [], recordings: [] });
    if (gone) throw new Error("offline");
    return reply(200, { mode: "paper", runtime_state: "live_arena", scorecard: { strategies }, sources: { sources: [{ source: "kalshi", connection: "open" }], markets: [] }, controls: {}, recorder: { frames_written: 5 } });
  });
  const poll = async () => { made.splice(0); tick(2000); await settle(); return made.map((node) => node.textContent); };
  const badges = (texts) => texts.filter((text) => /^(Running|Paused|Error|Not known)$/.test(text));
  await settle();
  assert.deepEqual(badges(made.map((node) => node.textContent)).slice(-3), ["Running", "Paused", "Error"]);
  gone = true;
  const lost = await poll();
  assert.deepEqual(badges(lost), ["Not known", "Not known", "Error"], "a failure already seen is not taken back");
  assert.ok(lost.some((text) => /^a · last seen active at \d/.test(text)));
  assert.doesNotMatch($("kpi-winrate-note").textContent, /connected/);
  assert.equal($("badge-recorder").textContent, "Not known");
  assert.equal($("kpi-settled").textContent, "+$3.00", "the last figures stay, and the headline gives their time");
  assert.deepEqual(badges(await poll()), [], "drawn once, not on every failed try");
  gone = false;
  assert.deepEqual(badges(await poll()), ["Running", "Paused", "Error"]);
  assert.match($("kpi-winrate-note").textContent, /1 of 1 feeds connected/);
  assert.equal($("badge-recorder").textContent, "On");
});

test("dashboard never shows another strategy's trades, or none, for trades it could not read", async () => {
  let broken = ["b"];
  const row = { source_market_id: "KXBTC15M-A", paper_market_id: "1", open_utc_ms: "1000", settled_net: "100000000", filled_quantity: "1", side: "yes", reason: "settled" };
  const strategies = ["a", "b"].map((slug) => ({ slug, name: slug, control_state: "active", settled_net_usd: "1.00", starting_balance_usd: "100.00" }));
  const page = openPage(async (url) => {
    const slug = (/^\/api\/strategies\/(.)\/history/.exec(url) || [])[1];
    if (slug) return broken.includes(slug) ? reply(500, {}) : reply(200, { name: slug, mode: "paper", markets: [row], next_cursor: null });
    if (url !== "/api/status") return reply(200, { strategies: [], recordings: [] });
    return reply(200, { mode: "paper", runtime_state: "live_arena", scorecard: { strategies }, sources: { sources: [], markets: [] }, controls: {} });
  });
  const { $, made, settle } = page;
  const drawn = () => made.splice(0).map((node) => node.textContent);
  const choose = async (slug) => { drawn(); $("journal-strategy-select").value = slug; $("journal-strategy-select").on.change({ target: $("journal-strategy-select") }); await settle(); };
  await settle();
  assert.equal($("nav-count-journal").textContent, "1");
  await choose("b");
  assert.equal($("nav-count-journal").textContent, "—", "the trades of a are not b's");
  const told = drawn();
  assert.ok(told.includes("Not known: the trades could not be read."));
  assert.ok(!told.some((text) => /^No (finished trades|markets recorded)/.test(text)));
  // One failed refresh of trades already here leaves them, with the banner above.
  await choose("a");
  broken = ["a", "b"];
  await choose("a");
  assert.equal($("nav-count-journal").textContent, "1");
  assert.match($("status-banner-text").textContent, /Unable to load journal for a/);
  // Before any answer nothing is said to be empty.
  assert.doesNotMatch(fs.readFileSync(path.join(dashboardDir, "index.html"), "utf8"), /No finished trades yet|No markets recorded yet|nav-count-journal">0/);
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
