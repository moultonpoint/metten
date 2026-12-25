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

test("dashboard fixed-point USD formatters preserve exact 1e-8 precision and never throw on malformed values", () => {
  const { safeBigInt, parseFixed1e8, formatUsd1e8, formatUsdString, formatEngineRaw1e8, formatContractCents1e6 } =
    loadDashboardHelpers();

  assert.equal(parseFixed1e8("12.34"), 1234000000n);
  assert.equal(parseFixed1e8("-0.0525"), -5250000n);
  assert.equal(parseFixed1e8("1e-7"), 0n, "scientific notation must not throw BigInt SyntaxError");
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

test("dashboard aggregates arena totals separating settled P&L, pending exposure, attempts and fills", () => {
  const { summarizeArenaTotals, topSkipReason, filterJournalMarkets } =
    loadDashboardHelpers();

  const totals = summarizeArenaTotals([
    {
      settled_net_usd: "4.25",
      pending_holdings_usd: "1.50",
      attempts: 3,
      markets_traded: 2,
      full_fills: 1,
      partial_fills: 1,
      zero_fills: 1,
    },
    {
      settled_net_usd: "-1.00",
      pending_holdings_usd: "0.75",
      attempts: 1,
      markets_traded: 1,
      full_fills: 1,
      partial_fills: 0,
      zero_fills: 0,
    },
  ]);

  assert.equal(totals.settled, 325000000n);
  assert.equal(totals.pending, 225000000n);
  assert.equal(totals.attempts, 4);
  assert.equal(totals.filledMarkets, 3);
  assert.equal(totals.fullFills, 2);
  assert.equal(totals.partialFills, 1);
  assert.equal(totals.zeroFills, 1);

  assert.equal(
    topSkipReason({ rule_not_met: 5, daily_limit: 2 }),
    "rule_not_met (5)",
  );
  assert.equal(topSkipReason({}), "None");

  const markets = [
    { source_market_id: "M1", filled_quantity: "2" },
    { source_market_id: "M2", filled_quantity: "0" },
    { source_market_id: "M3", filled_quantity: null },
  ];
  assert.equal(filterJournalMarkets(markets, "all").length, 3);
  assert.equal(filterJournalMarkets(markets, "filled").length, 1);
  assert.equal(filterJournalMarkets(markets, "unfilled").length, 2);
});

test("dashboard assets honor strict CSP, CSS token discipline, focus precedence, and replay controls", () => {
  const appCss = fs.readFileSync(path.join(dashboardDir, "app.css"), "utf8");
  const indexHtml = fs.readFileSync(path.join(dashboardDir, "index.html"), "utf8");

  // Token discipline in app.css
  assert.equal(/#[0-9a-fA-F]{3,8}\b/.test(appCss), false, "app.css must reference CSS tokens, not raw hex");
  assert.equal(/oklch\(/.test(appCss), false, "app.css must reference CSS tokens, not raw oklch()");
  assert.equal(/transition:\s*all\b/.test(appCss), false, "app.css must not use transition: all");

  // [hidden] must override component display rules
  assert.match(appCss, /\[hidden\]\s*\{\s*display:\s*none\s*!important;/, "[hidden] override required");

  // Keyboard :focus-visible rules must appear AFTER .btn and .code-editor definitions so cascade never erases focus rings
  assert.ok(
    appCss.lastIndexOf(".btn:focus-visible") > appCss.indexOf(".btn {"),
    ".btn:focus-visible must follow .btn base styles",
  );
  assert.ok(
    appCss.lastIndexOf(".code-editor:focus-visible") > appCss.indexOf(".code-editor {"),
    ".code-editor:focus-visible must follow .code-editor base styles",
  );
  assert.match(appCss, /\.file-label:focus-within/, "file upload button requires :focus-within ring");

  // Strict CSP compatibility: only the single deferred external script and no inline styles
  const scriptSegments = indexHtml.toLowerCase().split("<script").slice(1);
  assert.equal(scriptSegments.length, 1, "expected exactly one script tag");
  assert.ok(
    scriptSegments[0].startsWith(' src="/assets/app.js" defer></script>'),
    "script tag must load only /assets/app.js with no inline body",
  );
  assert.equal(
    indexHtml.toLowerCase().includes(" style="),
    false,
    "no inline style attributes in index.html",
  );

  // Required interactive controls & accessibility landmarks
  assert.match(indexHtml, /href="#main-content"/, "skip link required");
  assert.match(indexHtml, /id="btn-replay"/, "Fast Replay button required");
  assert.match(indexHtml, /id="btn-benchmark-all"/, "Benchmark All button required");
  assert.match(indexHtml, /id="btn-resume"/, "Resume control required");
  assert.match(indexHtml, /<dialog id="cmd-dialog"/, "native command palette dialog required");
  assert.match(indexHtml, /<dialog id="stop-dialog"/, "native stop confirmation dialog required");
  assert.match(indexHtml, /<dialog id="overwrite-dialog"/, "native overwrite confirmation dialog required");
});
