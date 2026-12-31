//! Unified strategy catalog, stream mapping, formatting, and read-only ledger scoring.
//!
//! Single source of truth shared by `arena`, `replay`, `http`, `paper`, and the CLI so slug
//! normalization, stream routing, drawdown math, fill/attempt accounting, and USD formatting
//! can never drift across code paths.

use metten_engine::{
    Engine, RuleError, RunReader, ValidatedStrategy,
    paper::{DOLLAR, MarketReceipt, RunSummary},
    sources as engine_sources, strategy,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

/// Formats a fixed-point `10^-8` USD integer without floating-point rounding.
pub fn format_usd_1e8(raw: i64) -> String {
    let sign = if raw < 0 { "-" } else { "" };
    let abs = i128::from(raw).unsigned_abs();
    let whole = abs / (DOLLAR as u128);
    let frac = abs % (DOLLAR as u128);
    let frac_str = format!("{frac:08}");
    let trimmed = frac_str.trim_end_matches('0');
    if trimmed.len() <= 2 {
        format!("{sign}{whole}.{:02}", frac / 1_000_000)
    } else {
        format!("{sign}{whole}.{trimmed}")
    }
}

pub fn parse_i64(text: &str) -> i64 {
    text.parse::<i64>().unwrap_or(0)
}

pub fn format_source_req(req: &strategy::SourceRequirement) -> String {
    let source = match req.index_id() {
        Some(id) if id != "BRTI" => id.into(),
        _ => format!("{:?}", req.source),
    };
    format!("{source}.{}.{}", req.instrument, req.field)
}

pub fn format_first_validation_error(errors: &[RuleError]) -> String {
    errors
        .first()
        .map(|e| format!("{}: {} ({})", e.path, e.message, e.code))
        .unwrap_or_else(|| "invalid strategy".into())
}

pub fn disconnected_sources_snapshot(environment: Option<&str>) -> Value {
    let mut snap = json!({
        "kind": "snapshot",
        "sources": [
            {"source": "kalshi", "connection": "disconnected", "enabled": false},
            {"source": "brti", "connection": "disconnected", "enabled": false},
            {"source": "coinbase", "connection": "disconnected", "enabled": false},
            {"source": "kraken", "connection": "disconnected", "enabled": false}
        ],
        "markets": []
    });
    if let Some(env) = environment {
        snap["environment"] = json!(env);
    }
    snap
}

/// Normalizes a file stem or user label into a safe lowercase hyphenated slug (`1..=48` chars).
pub fn sanitize_slug(stem: &str) -> String {
    let mut out = String::new();
    for ch in stem.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if (ch == '-' || ch == '_' || ch == ' ') && !out.ends_with('-') {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "strategy".into()
    } else {
        trimmed.chars().take(48).collect()
    }
}

/// Validates a safe strategy slug: lowercase ASCII alphanumeric + internal hyphens, `1..=48` chars.
pub fn is_valid_slug(slug: &str) -> bool {
    if slug.is_empty() || slug.len() > 48 {
        return false;
    }
    let bytes = slug.as_bytes();
    if !bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        || !bytes.last().is_some_and(u8::is_ascii_alphanumeric)
    {
        return false;
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
    {
        return false;
    }
    !slug.contains("settings") && !slug.contains("scenario")
}

/// Maps one validated strategy source requirement to its engine `Stream` index.
pub fn stream_for_requirement(r: &strategy::SourceRequirement) -> usize {
    (match (r.source, r.field.as_str()) {
        (strategy::Source::Kalshi, _) if r.instrument == "current_market" => {
            engine_sources::Stream::Metadata
        }
        (strategy::Source::Kalshi, "last_trade") => engine_sources::Stream::Trades,
        (strategy::Source::Kalshi, _) => engine_sources::Stream::Book,
        (strategy::Source::Brti, _) => engine_sources::Stream::Brti,
        (strategy::Source::Coinbase, _) => engine_sources::Stream::Coinbase,
        (strategy::Source::Kraken, _) => engine_sources::Stream::Kraken,
    }) as usize
}

/// Computes all required providers and stream flags for a validated strategy.
pub fn streams_for_strategy(parsed: &ValidatedStrategy) -> (Vec<strategy::Source>, [bool; 6]) {
    let mut sources = vec![strategy::Source::Kalshi];
    let mut streams = [false; 6];
    // Execution book and metadata lifecycle are always required for observed paper runs.
    streams[engine_sources::Stream::Book as usize] = true;
    streams[engine_sources::Stream::Metadata as usize] = true;
    for req in parsed.source_requirements() {
        if !sources.contains(&req.source) {
            sources.push(req.source);
        }
        streams[stream_for_requirement(&req)] = true;
    }
    (sources, streams)
}

#[derive(Clone, Debug)]
pub struct StrategyEntry {
    pub slug: String,
    pub name: String,
    pub path: PathBuf,
    pub series: &'static strategy::MarketSeries,
    pub sources: Vec<strategy::Source>,
    pub streams: [bool; 6],
}

#[derive(Clone, Debug, Serialize)]
pub struct StrategyDocSummary {
    pub slug: String,
    pub name: String,
    pub sources: Vec<String>,
    pub explanation: String,
    pub json: String,
}

fn is_non_strategy_helper_file(path: &Path) -> bool {
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    file_name.contains("settings") || file_name.contains("scenario")
}

/// Loads and validates one strategy JSON file using the canonical slug rule.
pub fn load_strategy_entry(path: &Path) -> Result<StrategyEntry, String> {
    let text = fs::read_to_string(path)
        .map_err(|e| format!("cannot read strategy {}: {e}", path.display()))?;
    let parsed = ValidatedStrategy::parse(&text).map_err(|errors| {
        format!(
            "strategy {} rejected: {}",
            path.display(),
            format_first_validation_error(&errors)
        )
    })?;
    let slug = sanitize_slug(
        path.file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("strategy"),
    );
    let (sources, streams) = streams_for_strategy(&parsed);
    Ok(StrategyEntry {
        slug,
        name: parsed.name().to_owned(),
        path: path.to_path_buf(),
        series: parsed.series(),
        sources,
        streams,
    })
}

/// Discovers validated `format: 2` strategies in `dir`, returning `(entries, skipped_warnings)`.
/// Invalid or half-edited JSON files are skipped with warnings instead of crashing the whole
/// arena, while returning `Err` if no valid strategies exist in the directory.
pub fn discover_strategies_with_warnings(
    dir: &Path,
    settings_path: Option<&Path>,
) -> Result<(Vec<StrategyEntry>, Vec<String>), String> {
    let settings_canon = settings_path.and_then(|p| fs::canonicalize(p).ok());
    let mut paths: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|e| format!("cannot read strategies directory {}: {e}", dir.display()))?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| {
            path.is_file()
                && path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        })
        .collect();
    paths.sort();

    let mut used_slugs = BTreeSet::new();
    let mut entries = Vec::new();
    let mut warnings = Vec::new();

    for path in paths {
        if settings_canon
            .as_ref()
            .is_some_and(|s| fs::canonicalize(&path).ok().as_ref() == Some(s))
        {
            continue;
        }
        if is_non_strategy_helper_file(&path) {
            continue;
        }
        let text = match fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) => {
                warnings.push(format!("skipped unreadable {}: {e}", path.display()));
                continue;
            }
        };
        let parsed = match ValidatedStrategy::parse(&text) {
            Ok(p) => p,
            Err(errors) => {
                warnings.push(format!(
                    "skipped invalid strategy {}: {}",
                    path.display(),
                    format_first_validation_error(&errors)
                ));
                continue;
            }
        };
        let base_slug = sanitize_slug(
            path.file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("strategy"),
        );
        let mut slug = base_slug.clone();
        let mut suffix = 2usize;
        while !used_slugs.insert(slug.clone()) {
            slug = format!("{base_slug}-{suffix}");
            suffix += 1;
        }
        let (sources, streams) = streams_for_strategy(&parsed);
        entries.push(StrategyEntry {
            slug,
            name: parsed.name().to_owned(),
            path,
            series: parsed.series(),
            sources,
            streams,
        });
    }
    if entries.is_empty() {
        let detail = if warnings.is_empty() {
            format!("no valid strategy JSON files found in {}", dir.display())
        } else {
            format!(
                "no valid strategy JSON files found in {} ({})",
                dir.display(),
                warnings.join("; ")
            )
        };
        return Err(detail);
    }
    Ok((entries, warnings))
}

/// Loads all validated strategy documents from `dir` using the exact same slug rules as Arena.
pub fn load_strategy_catalog(dir: &Path) -> Vec<StrategyDocSummary> {
    let Ok((entries, _)) = discover_strategies_with_warnings(dir, None) else {
        return Vec::new();
    };
    entries
        .into_iter()
        .filter_map(|entry| {
            let json = fs::read_to_string(&entry.path).ok()?;
            let parsed = ValidatedStrategy::parse(&json).ok()?;
            let sources = parsed
                .source_requirements()
                .iter()
                .map(format_source_req)
                .collect();
            Some(StrategyDocSummary {
                slug: entry.slug,
                name: entry.name,
                sources,
                explanation: parsed.explanation().to_owned(),
                json,
            })
        })
        .collect()
}

/// Unified accounting metrics computed from a run summary and its full market receipts;
/// money is in `10^-8` USD.
#[derive(Clone, Debug, Serialize)]
pub struct ScoredMetrics {
    pub control_state: String,
    pub cash: i64,
    pub starting_balance: i64,
    pub pending_holdings: i64,
    /// Realized results: sales before settlement plus settlements.
    pub settled_net_sum: i64,
    pub total_fees: i64,
    pub max_drawdown: i64,
    pub markets_seen: u64,
    pub markets_traded: u64,
    pub attempts: u64,
    pub full_fills: u64,
    pub partial_fills: u64,
    pub zero_fills: u64,
    pub unsettled_markets: u64,
    pub filled_contracts: u64,
    pub wins: u64,
    pub losses: u64,
    pub win_rate_pct: Option<String>,
    pub skip_reasons: BTreeMap<String, u64>,
}

/// Collects every market receipt for `run_id` from a live `Engine`, propagating read errors
/// instead of silently truncating totals.
pub fn collect_engine_markets(engine: &Engine, run_id: i64) -> Result<Vec<MarketReceipt>, String> {
    let mut rows = Vec::new();
    let mut cursor = None;
    loop {
        let page = engine
            .paper_history(Some(run_id), cursor)
            .map_err(|e| format!("failed to read strategy history: {}", e.code))?;
        rows.extend(page.markets);
        cursor = page.next_cursor.and_then(|c| c.parse::<i64>().ok());
        if cursor.is_none() {
            break;
        }
    }
    Ok(rows)
}

/// Scores a run summary and its complete market history into exact fixed-point metrics.
pub fn score_markets(run: Option<&RunSummary>, rows: &[MarketReceipt]) -> ScoredMetrics {
    // Chronological order for exact peak-to-trough drawdown across realized results.
    let mut ordered: Vec<&MarketReceipt> = rows.iter().collect();
    ordered.sort_by_key(|r| (parse_i64(&r.open_utc_ms), parse_i64(&r.paper_market_id)));

    let mut markets_seen = 0u64;
    let mut markets_traded = 0u64;
    let mut attempts = 0u64;
    let mut full_fills = 0u64;
    let mut partial_fills = 0u64;
    let mut zero_fills = 0u64;
    let mut unsettled_markets = 0u64;
    let mut filled_contracts = 0u64;
    let mut wins = 0u64;
    let mut losses = 0u64;
    let mut total_fees: i64 = 0;
    let mut equity: i64 = 0;
    let mut peak: i64 = 0;
    let mut max_drawdown: i64 = 0;
    let mut skip_reasons: BTreeMap<String, u64> = BTreeMap::new();

    for row in ordered {
        markets_seen += 1;
        let row_attempts = row.attempt_count.parse::<u64>().unwrap_or(0);
        attempts = attempts.saturating_add(row_attempts);
        let filled = row
            .filled_quantity
            .as_deref()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        match row.attempt_state.as_deref() {
            Some("full") => full_fills += 1,
            Some("partial") => partial_fills += 1,
            Some("zero") => zero_fills += 1,
            Some(other)
                if row_attempts > 0
                    && filled == 0
                    && !matches!(other, "intent" | "dispatched" | "unknown" | "canceled") =>
            {
                zero_fills += 1;
            }
            _ => {}
        }
        if filled > 0 {
            markets_traded += 1;
            filled_contracts += filled;
            let exit = row.exit.as_ref();
            for fee_str in [row.fee.as_ref(), exit.map(|x| &x.fee)]
                .into_iter()
                .flatten()
            {
                total_fees = total_fees.saturating_add(parse_i64(fee_str));
            }
            // A sale's result counts at once; contracts still held wait for settlement.
            let before = equity;
            for net_str in [exit.map(|x| &x.net), row.settled_net.as_ref()]
                .into_iter()
                .flatten()
            {
                equity = equity.saturating_add(parse_i64(net_str));
                peak = peak.max(equity);
                max_drawdown = max_drawdown.max(peak.saturating_sub(equity));
            }
            let sold = exit.map_or(0, |x| x.filled_quantity.parse::<u64>().unwrap_or(0));
            if row.settled_net.is_none() && sold < filled {
                unsettled_markets += 1;
            } else if equity > before {
                wins += 1;
            } else if equity < before {
                losses += 1;
            }
        } else {
            *skip_reasons.entry(row.reason.clone()).or_insert(0) += 1;
        }
    }

    let (control_state, cash, starting_balance, pending_holdings) = match run {
        Some(run) => (
            run.control_state.clone(),
            parse_i64(&run.cash),
            parse_i64(&run.starting_balance),
            run.daily_risk
                .as_ref()
                .map(|r| parse_i64(&r.pending_holdings))
                .unwrap_or(0),
        ),
        None => ("starting".into(), 0, 0, 0),
    };
    let decided = wins + losses;
    let win_rate_pct = (decided > 0).then(|| {
        let bps = (wins * 10_000) / decided;
        format!("{}.{:02}", bps / 100, bps % 100)
    });

    ScoredMetrics {
        control_state,
        cash,
        starting_balance,
        pending_holdings,
        settled_net_sum: equity,
        total_fees,
        max_drawdown,
        markets_seen,
        markets_traded,
        attempts,
        full_fills,
        partial_fills,
        zero_fills,
        unsettled_markets,
        filled_contracts,
        wins,
        losses,
        win_rate_pct,
        skip_reasons,
    }
}

/// Runs listed in one answer; the rest follow through `next_cursor`.
const RUNS_PER_PAGE: usize = 25;

/// One run in a strategy's list. Money is absent, never zero, while there is none to report.
#[derive(Clone, Debug, Default, Serialize)]
pub struct RunRecord {
    pub run_id: String,
    pub strategy_version_id: Option<String>,
    pub control_state: Option<String>,
    pub started_utc_ms: Option<i64>,
    /// The last moment the run evaluated; absent while it is open or if it never did.
    pub ended_utc_ms: Option<i64>,
    /// The error or daily limit that ended it; absent unless the records prove that it did.
    pub end_reason: Option<String>,
    /// Markets bought in: settled, or still unsettled.
    pub trades: Option<u64>,
    pub settled_trades: Option<u64>,
    pub unsettled_trades: Option<u64>,
    pub wins: Option<u64>,
    pub losses: Option<u64>,
    /// Realized results, as `ScoredMetrics::settled_net_sum`.
    pub settled_net_usd: Option<String>,
    pub total_fees_usd: Option<String>,
    /// Why this run's records could not be read; every other figure is then absent.
    pub error: Option<String>,
}

/// A strategy's settled results over every readable run, the current one included. Balances are
/// left out: each run starts again from its own. Counts are absent, as money is, when there are
/// runs but none can be read.
#[derive(Clone, Debug, Default, Serialize)]
pub struct AllTimeRecord {
    pub runs: usize,
    /// Runs counted in `runs` but in no other figure here.
    pub unreadable_runs: Vec<String>,
    pub first_started_utc_ms: Option<i64>,
    pub trades: Option<u64>,
    pub settled_trades: Option<u64>,
    pub unsettled_trades: Option<u64>,
    pub wins: Option<u64>,
    pub losses: Option<u64>,
    pub settled_net_usd: Option<String>,
    pub total_fees_usd: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct RunsPage {
    pub all_time: AllTimeRecord,
    /// The latest run, which the scorecard and the plain history show.
    pub current_run_id: Option<String>,
    /// Newest first.
    pub runs: Vec<RunRecord>,
    pub next_cursor: Option<String>,
}

struct KeptRun {
    /// The run's whole summary when it was scored. Every write that changes a run's results also
    /// changes its `revision` or `history_revision`, so an equal summary means equal results: a
    /// late result, a reopening or a new input reads the run again.
    summary: String,
    record: RunRecord,
    net: i64,
    fees: i64,
}

/// One strategy's scored runs, kept so a run is read again only once it changed.
#[derive(Default)]
pub struct KeptRuns(BTreeMap<i64, KeptRun>);

impl KeptRuns {
    /// Totals over every run of the database at `path`, and the page of runs older than `before`.
    pub fn read(&mut self, path: &Path, before: Option<i64>) -> Result<RunsPage, String> {
        let reader = RunReader::open(path)?;
        let ids = reader.run_ids()?;
        self.0.retain(|id, _| ids.binary_search(id).is_ok());
        let mut all = AllTimeRecord {
            runs: ids.len(),
            ..Default::default()
        };
        let (mut net, mut fees) = (0i64, 0i64);
        let mut unreadable = BTreeMap::new();
        for &id in &ids {
            // One short snapshot per run, never one for all of them.
            let read = reader.at_once(|reader| self.refresh(reader, id));
            if let Err(error) = read.and_then(|done| done) {
                self.0.remove(&id);
                all.unreadable_runs.push(id.to_string());
                unreadable.insert(id, error);
                continue;
            }
            let run = &self.0[&id];
            let add = |all: &mut Option<u64>, one: Option<u64>| {
                *all = Some(all.unwrap_or(0) + one.unwrap_or(0));
            };
            add(&mut all.trades, run.record.trades);
            add(&mut all.settled_trades, run.record.settled_trades);
            add(&mut all.unsettled_trades, run.record.unsettled_trades);
            add(&mut all.wins, run.record.wins);
            add(&mut all.losses, run.record.losses);
            net = net.saturating_add(run.net);
            fees = fees.saturating_add(run.fees);
        }
        // Only the first run can say when the record began.
        all.first_started_utc_ms = (ids.first())
            .and_then(|id| self.0.get(id))
            .and_then(|run| run.record.started_utc_ms);
        if ids.is_empty() {
            let none = Some(0);
            (all.trades, all.settled_trades, all.unsettled_trades) = (none, none, none);
            (all.wins, all.losses) = (none, none);
        }
        all.settled_net_usd = settled_usd(all.settled_trades.unwrap_or(0), net);
        all.total_fees_usd = (all.trades > Some(0)).then(|| format_usd_1e8(fees));

        let older = ids
            .iter()
            .rev()
            .filter(|id| before.is_none_or(|b| **id < b));
        let mut page: Vec<i64> = older.copied().take(RUNS_PER_PAGE + 1).collect();
        let more = page.len() > RUNS_PER_PAGE;
        page.truncate(RUNS_PER_PAGE);
        Ok(RunsPage {
            all_time: all,
            current_run_id: ids.last().map(i64::to_string),
            next_cursor: page.last().filter(|_| more).map(i64::to_string),
            runs: page
                .iter()
                .map(|id| match self.0.get(id) {
                    Some(run) => run.record.clone(),
                    None => RunRecord {
                        run_id: id.to_string(),
                        error: unreadable.remove(id),
                        ..Default::default()
                    },
                })
                .collect(),
        })
    }

    /// Scores run `id` unless it is unchanged since it was last scored.
    fn refresh(&mut self, reader: &RunReader, id: i64) -> Result<(), String> {
        let run = reader.run(id)?;
        let summary = serde_json::to_string(&run).map_err(|e| e.to_string())?;
        if self.0.get(&id).is_some_and(|kept| kept.summary == summary) {
            return Ok(());
        }
        let markets = reader.markets(id)?;
        let scored = score_markets(Some(&run), &markets);
        let kept = KeptRun {
            record: run_record(&run, &markets, &scored),
            net: scored.settled_net_sum,
            fees: scored.total_fees,
            summary,
        };
        self.0.insert(id, kept);
        Ok(())
    }
}

/// Absent until something settled or sold: a zero would read as a result.
fn settled_usd(settled_trades: u64, net: i64) -> Option<String> {
    (settled_trades > 0 || net != 0).then(|| format_usd_1e8(net))
}

/// What ended a stopped run, as far as its records prove it.
fn end_reason(run: &RunSummary, markets: &[MarketReceipt]) -> Option<String> {
    // A conflicting report is recorded on a run whenever it comes, so also long after the end.
    let error = (run.error_code.clone()).filter(|code| code != "report_conflict");
    // A limit reached is not yet an ending: its result may have come after the run stopped, or a
    // restart before the limit did anything. It ends a run by refusing its next market, for good
    // unless the run resumes the next day, and that market's record says so.
    let refused = |m: &MarketReceipt| m.risk_block.as_deref() == Some("daily_entry_block");
    let limit = (run.daily_risk.as_ref())
        .filter(|risk| !risk.resume_next_day && markets.iter().any(refused))
        .and_then(|risk| risk.stop_reason.clone());
    error.or(limit)
}

fn run_record(run: &RunSummary, markets: &[MarketReceipt], scored: &ScoredMetrics) -> RunRecord {
    let go = run.go_utc_ms.parse::<i64>().ok();
    let evaluated = run.last_evaluated_through_ms.parse::<i64>().ok();
    let over = matches!(run.control_state.as_str(), "stopped" | "unresolved");
    let settled = scored.markets_traded - scored.unsettled_markets;
    RunRecord {
        run_id: run.run_id.clone(),
        strategy_version_id: Some(run.strategy_version_id.clone()),
        control_state: Some(run.control_state.clone()),
        started_utc_ms: go,
        ended_utc_ms: (go.zip(evaluated.filter(|ms| over && *ms > 0)))
            .and_then(|(go, ms)| go.checked_add(ms)),
        end_reason: over.then(|| end_reason(run, markets)).flatten(),
        trades: Some(scored.markets_traded),
        settled_trades: Some(settled),
        unsettled_trades: Some(scored.unsettled_markets),
        wins: Some(scored.wins),
        losses: Some(scored.losses),
        settled_net_usd: settled_usd(settled, scored.settled_net_sum),
        total_fees_usd: (scored.markets_traded > 0).then(|| format_usd_1e8(scored.total_fees)),
        error: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_receipt(
        id: &str,
        open: &str,
        reason: &str,
        attempt_count: &str,
        attempt_state: Option<&str>,
        filled: Option<&str>,
        settled_net: Option<&str>,
    ) -> MarketReceipt {
        MarketReceipt {
            run_id: "1".into(),
            paper_market_id: id.into(),
            source_market_id: format!("MKT-{id}"),
            source_contract_id: format!("MKT-{id}-C"),
            series_id: "KXBTC15M".into(),
            open_utc_ms: open.into(),
            close_utc_ms: open.into(),
            close_day: "20261225".into(),
            reason: reason.into(),
            participated: true,
            risk_block: None,
            requested_quantity: "1".into(),
            attempt_state: attempt_state.map(str::to_owned),
            side: Some("yes".into()),
            price: Some("30".into()),
            available_millionths: None,
            attempt_virtual_ms: None,
            filled_quantity: filled.map(str::to_owned),
            cost: None,
            fee: Some("1000000".into()),
            debit: None,
            payout: None,
            settled_net: settled_net.map(str::to_owned),
            winning_side: None,
            settlement_virtual_ms: None,
            settlement_recorded_at: None,
            strategy_version_id: "1".into(),
            scenario_revision: "observed".into(),
            primary_witness: None,
            more_evidence: false,
            purchase_check: None,
            attempt_count: attempt_count.into(),
            recovery: None,
            exit: None,
        }
    }

    #[test]
    fn score_markets_separates_skipped_markets_from_zero_fills_and_tracks_drawdown_and_unsettled() {
        let rows = vec![
            // Skipped market (participated=true, condition_false, zero attempts): NOT a zero-fill!
            sample_receipt("1", "1000", "condition_false", "0", None, None, None),
            // True zero-fill attempt (state = "zero"): counts as zero_fills = 1
            sample_receipt(
                "2",
                "2000",
                "insufficient_quantity",
                "1",
                Some("zero"),
                Some("0"),
                None,
            ),
            // Win (+$0.70)
            sample_receipt(
                "3",
                "3000",
                "filled",
                "1",
                Some("full"),
                Some("1"),
                Some("70000000"),
            ),
            // Loss (-$0.30) -> drawdown = $0.30
            sample_receipt(
                "4",
                "4000",
                "filled",
                "1",
                Some("full"),
                Some("1"),
                Some("-30000000"),
            ),
            // Unsettled fill (no settled_net yet) -> unsettled_markets = 1
            sample_receipt("5", "5000", "filled", "1", Some("full"), Some("1"), None),
        ];

        let scored = score_markets(None, &rows);
        assert_eq!(scored.markets_seen, 5);
        assert_eq!(scored.markets_traded, 3);
        assert_eq!(scored.attempts, 4);
        assert_eq!(scored.full_fills, 3);
        assert_eq!(
            scored.zero_fills, 1,
            "condition_false must never count as a zero fill"
        );
        assert_eq!(scored.unsettled_markets, 1);
        assert_eq!(scored.wins, 1);
        assert_eq!(scored.losses, 1);
        assert_eq!(scored.win_rate_pct.as_deref(), Some("50.00"));
        assert_eq!(scored.settled_net_sum, 40_000_000);
        assert_eq!(scored.max_drawdown, 30_000_000);
        assert_eq!(scored.skip_reasons.get("condition_false"), Some(&1));
        assert_eq!(scored.skip_reasons.get("insufficient_quantity"), Some(&1));
    }

    #[test]
    fn score_markets_counts_a_sale_as_a_result_and_its_remainder_until_settled() {
        let sold = |id: &str, quantity: &str, net: &str, settled: Option<&str>| {
            let mut row = sample_receipt(id, id, "exited", "1", Some("full"), Some("3"), settled);
            row.exit = Some(metten_engine::paper::ExitReceipt {
                rule_id: "out".into(),
                state: "full".into(),
                price: "20000000".into(),
                requested_quantity: "3".into(),
                filled_quantity: quantity.into(),
                proceeds: "0".into(),
                fee: "500000".into(),
                net: net.into(),
                virtual_ms: "0".into(),
                recorded_at: "0".into(),
                attempt_count: "1".into(),
            });
            row
        };
        let scored = score_markets(
            None,
            &[
                // Sold out at a loss: finished without any settlement.
                sold("1", "3", "-40", None),
                // One sold at a loss, two still held.
                sold("2", "1", "-10", None),
                // A sale loss that the remainder's settlement more than recovers.
                sold("3", "1", "-20", Some("90")),
                // Tried, nothing sold: still a plain holding.
                sold("4", "0", "0", None),
            ],
        );
        assert_eq!(scored.settled_net_sum, 20);
        assert_eq!(scored.max_drawdown, 70);
        assert_eq!((scored.wins, scored.losses), (1, 1));
        assert_eq!(scored.unsettled_markets, 2);
        assert_eq!(scored.markets_traded, 4);
        assert_eq!(scored.total_fees, 4 * (1_000_000 + 500_000));
    }

    #[test]
    fn sanitize_slug_normalizes_spaces_and_punctuation_consistently() {
        assert_eq!(sanitize_slug("My Strat"), "my-strat");
        assert_eq!(sanitize_slug("Reversal_2Tick!"), "reversal-2tick");
        assert!(is_valid_slug(&sanitize_slug("My Strat")));
        assert!(!is_valid_slug("my strat"));
        assert!(!is_valid_slug("../escape"));
    }
}
