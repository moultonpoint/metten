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

  assert.equal(topSkipReason({ rule_not_met: 5, daily_limit: 2 }), "rule_not_met (5)");
  assert.equal(topSkipReason({}), "None");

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
  assert.match(indexHtml, /<dialog id="stop-dialog"/, "stop dialog required");
  assert.match(indexHtml, /<dialog id="overwrite-dialog"/, "overwrite dialog required");
});

test("dashboard pause banners never outlive the state they describe", async () => {
  const elements = new Map();
  const node = () => ({
    textContent: "", className: "", hidden: false, value: "", options: [], selectedOptions: [],
    dataset: {}, style: { setProperty() {} }, classList: { add() {}, remove() {}, toggle() {} }, on: {},
    addEventListener(type, handler) { this.on[type] = handler; },
    setAttribute() {}, removeAttribute() {}, getAttribute: () => null, appendChild: (child) => child,
    replaceChildren() {}, querySelectorAll: () => [], querySelector: node, close() {}, showModal() {}, focus() {},
  });
  const $ = (id) => elements.get(id) ?? elements.set(id, node()).get(id);
  $("status-banner").hidden = true;
  const controls = { paused: false, pause_saved: false, can_pause: true, can_resume: false, can_stop: true };
  let control;
  let poll;
  let offline = false;
  let slow = null;
  const reply = (status, body) => ({ ok: status < 400, status, json: async () => body });
  const localStorage = { getItem: () => null, setItem() {} };
  const sandbox = {
    document: {
      hidden: false, readyState: "complete", getElementById: $, createElement: node, createElementNS: node,
      createTextNode: node, querySelectorAll: () => [], addEventListener() {}, documentElement: node(), body: node(),
    },
    window: {
      location: { hash: "", pathname: "/", search: "" }, history: { replaceState() {} }, localStorage,
      setInterval(handler) { poll = handler; }, matchMedia: () => ({ matches: false, addEventListener() {} }),
    },
    localStorage, Intl, AbortController, setTimeout, clearTimeout,
    fetch: async (url) => {
      if (url.startsWith("/api/control/")) return control();
      if (offline) throw new Error("offline");
      if (url !== "/api/status") return reply(200, { strategies: [], recordings: [] });
      const body = {
        mode: "paper", runtime_state: "live_arena", scorecard: { strategies: [] },
        sources: { sources: [], markets: [] }, controls: { ...controls },
      };
      await slow;
      return reply(200, body);
    },
  };
  vm.runInNewContext(fs.readFileSync(path.join(dashboardDir, "app.js"), "utf8"), sandbox);
  const settle = () => new Promise((resolve) => setTimeout(resolve, 5));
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
