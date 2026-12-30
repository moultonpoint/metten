//! Bounded declarative rules; no feeds or execution.
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Yes,
    No,
}
impl Side {
    pub fn opposite(self) -> Self {
        match self {
            Self::Yes => Self::No,
            Self::No => Self::Yes,
        }
    }
}
const SCALE: i128 = 1_000_000;
const LIMIT: i128 = 1_000_000_000_000_000_000_000_000;
const RESERVE: usize = 8 * 1024 * 1024;
/// An evaluator's binding catalog never shrinks; a run that outgrows it starts a new one.
pub const BINDINGS: usize = 128;
const MEMORY_LIMIT: usize = 256 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct RuleError {
    pub path: String,
    pub code: &'static str,
    pub message: &'static str,
    pub accepted_form: std::borrow::Cow<'static, str>,
}
fn rule_error(path: &str, code: &'static str) -> RuleError {
    fixed_work(1);
    RuleError {
        path: path.into(),
        code,
        message: match code {
            "numeric_range_exceeded" => {
                "This calculation exceeds the format-2 numeric range; dependent values are unavailable."
            }
            "zero_denominator" => {
                "The reference value is zero; this percentage and its dependents are unavailable."
            }
            "unavailable" => "This value needs valid current inputs and complete required history.",
            "resource_limit" => "The rule exceeds the rules_2_initial resource profile.",
            "reference" => "An identifier is missing, duplicated or cannot be used here.",
            "incompatible_units" => "Operands must identify compatible quantities and units.",
            "unreachable_duration" => {
                "This duration cannot complete before the exclusive interval end."
            }
            "unbound_side" => "This condition needs an enclosing side selector.",
            "unsupported_binding" => {
                "This source, instrument, field, unit and side combination is unsupported."
            }
            "cycle" => "References must form an acyclic dependency graph.",
            "unknown" => "This object contains an unsupported field.",
            "unknown_series" => "This Kalshi series is not supported.",
            "series_mismatch" => "This input belongs to a different asset than the strategy's series.",
            "exit_needs_bid" => {
                "An exit sells at the held side's bid, and this strategy has no input for it."
            }
            "exit_never_fires" => "This exit can never fire.",
            _ => "Rule is outside the supported contract.",
        },
        accepted_form: match code {
            "resource_limit" => "Reduce the named workload to fit rules_2_initial.",
            "unreachable_duration" => {
                "Shorten the hold or extend its allowed interval so completion occurs strictly before the end."
            }
            "incompatible_units" => {
                "Use operands with the same physical quantity, unit and compatible instrument identity."
            }
            "series_mismatch" => {
                "Use the series' own asset: instrument, unit and index source must all name it."
            }
            "unknown" => {
                "Remove unsupported fields; use only the documented fields for this object."
            }
            "exit_needs_bid" => {
                "Add an input with source kalshi, instrument current_contract, field bid, unit contract_cents and side selected_side."
            }
            "exit_never_fires" => {
                "End its window after a purchase option can open, and compare prices a contract can reach: 0 to 100 cents, or a position_gain between -100 and 100."
            }
            _ => "Use the format-2 contract at this field.",
        }.into(),
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleUnit {
    ContractCents,
    UsdPerBtc,
    UsdPerEth,
    UsdPerSol,
    Percent,
}
impl RuleUnit {
    /// A dollar price for one asset; always positive.
    pub fn is_asset_price(self) -> bool {
        ASSETS.iter().any(|a| a.unit == self)
    }
}

/// One asset supported series settle on, and the only names its inputs may use.
#[derive(Debug, PartialEq, Eq)]
pub struct Asset {
    pub symbol: &'static str,
    pub instrument: &'static str,
    pub unit: RuleUnit,
    /// The CF Benchmarks index ID Kalshi publishes; in lowercase, the input `source` naming it.
    pub index_id: &'static str,
}
static BTC: Asset = Asset {
    symbol: "BTC",
    instrument: "btc_usd",
    unit: RuleUnit::UsdPerBtc,
    index_id: "BRTI",
};
static ETH: Asset = Asset {
    symbol: "ETH",
    instrument: "eth_usd",
    unit: RuleUnit::UsdPerEth,
    index_id: "ETHUSD_RTI",
};
static SOL: Asset = Asset {
    symbol: "SOL",
    instrument: "sol_usd",
    unit: RuleUnit::UsdPerSol,
    index_id: "SOLUSD_RTI",
};
static ASSETS: [&Asset; 3] = [&BTC, &ETH, &SOL];

/// One supported Kalshi series: the asset its markets settle on and how long each is open.
#[derive(Debug, PartialEq, Eq)]
pub struct MarketSeries {
    pub ticker: &'static str,
    /// The `series_id` saved with this series' markets. BTC 15m keeps the one its history has.
    pub record_id: &'static str,
    pub asset: &'static Asset,
    pub window_seconds: u32,
}
const FIFTEEN_MINUTES: u32 = 900;
const fn series(
    ticker: &'static str,
    record_id: &'static str,
    asset: &'static Asset,
    window_seconds: u32,
) -> MarketSeries {
    MarketSeries {
        ticker,
        record_id,
        asset,
        window_seconds,
    }
}
/// The first is the default. One new entry here adds a series on a supported asset.
static SERIES: [MarketSeries; 6] = [
    series("KXBTC15M", "btc15m", &BTC, FIFTEEN_MINUTES),
    series("KXETH15M", "KXETH15M", &ETH, FIFTEEN_MINUTES),
    series("KXSOL15M", "KXSOL15M", &SOL, FIFTEEN_MINUTES),
    series("KXBTCD", "KXBTCD", &BTC, 3600),
    series("KXETHD", "KXETHD", &ETH, 3600),
    series("KXSOLD", "KXSOLD", &SOL, 3600),
];
impl MarketSeries {
    pub fn find(ticker: &str) -> Option<&'static Self> {
        SERIES.iter().find(|s| s.ticker == ticker)
    }
    /// Why no strategy on this series can run yet, or None when it can.
    /// shortcut: hourly series only validate; running one needs a declared rule for choosing
    /// among its many strikes, and a workspace schema that accepts one-hour markets.
    pub fn run_refusal(&self) -> Option<&'static str> {
        (self.window_seconds != FIFTEEN_MINUTES).then_some(
            "Hourly series list many strikes per hour, and Metten has no rule yet for choosing which one to trade. This strategy can be validated but not run.",
        )
    }
    fn window(&self) -> Interval {
        Interval {
            start_seconds: 0,
            end_seconds: self.window_seconds,
        }
    }
}
/// The series a strategy trades when it declares none.
impl Default for &'static MarketSeries {
    fn default() -> Self {
        &SERIES[0]
    }
}
/// Whether an input is the asset itself, shared by every market, not one market's or contract's.
pub(crate) fn is_underlying(instrument: &str) -> bool {
    ASSETS.iter().any(|a| a.instrument == instrument)
}
#[derive(Clone, Debug, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum ValueSpec {
    Reference { reference: String },
    Literal { value: String, unit: RuleUnit },
}
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct InputSpec {
    id: String,
    source: String,
    instrument: String,
    field: String,
    unit: RuleUnit,
    side: Option<String>,
}
#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
enum Calculation {
    Difference {
        left: ValueSpec,
        right: ValueSpec,
    },
    AbsoluteDifference {
        left: ValueSpec,
        right: ValueSpec,
    },
    PercentageDifference {
        left: ValueSpec,
        reference: ValueSpec,
    },
    Change {
        of: ValueSpec,
        lookback_seconds: u32,
    },
    PercentageChange {
        of: ValueSpec,
        lookback_seconds: u32,
    },
    RollingAverage {
        of: ValueSpec,
        lookback_seconds: u32,
    },
    RollingMinimum {
        of: ValueSpec,
        lookback_seconds: u32,
    },
    RollingMaximum {
        of: ValueSpec,
        lookback_seconds: u32,
    },
    RollingRange {
        of: ValueSpec,
        lookback_seconds: u32,
    },
}
#[derive(Clone, Debug)]
struct MeasurementSpec {
    id: String,
    calculation: Calculation,
}
impl<'de> Deserialize<'de> for MeasurementSpec {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let mut fields = serde_json::Map::<String, serde_json::Value>::deserialize(d)?;
        let id = fields
            .remove("id")
            .and_then(|x| x.as_str().map(str::to_owned))
            .ok_or_else(|| serde::de::Error::custom("measurement id required"))?;
        let calculation = serde_json::from_value(fields.into())
            .map_err(|_| serde::de::Error::custom("invalid measurement"))?;
        Ok(Self { id, calculation })
    }
}
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ComparisonOp {
    LessThan,
    AtMost,
    EqualTo,
    AtLeast,
    GreaterThan,
}
#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Predicate {
    Compare {
        left: ValueSpec,
        comparison: ComparisonOp,
        right: ValueSpec,
    },
    All {
        conditions: Vec<Predicate>,
    },
    Any {
        conditions: Vec<Predicate>,
    },
    CrossedBelow {
        left: ValueSpec,
        right: ValueSpec,
    },
    CrossedAbove {
        left: ValueSpec,
        right: ValueSpec,
    },
    HeldFor {
        condition: Box<Predicate>,
        duration_seconds: u32,
    },
    ConfirmedUpdates {
        condition: Box<Predicate>,
        count: u32,
        count_input: String,
    },
    CheckpointReached {
        checkpoint: String,
    },
    AfterCheckpointUpdate {
        checkpoint: String,
        count_input: String,
    },
}
#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Selector {
    Fixed {
        side: Side,
    },
    CheckpointSide {
        checkpoint: String,
        relation: RuleRelation,
    },
    UniqueSide,
    /// Every exit's side: the one the open position holds. Not a selector an author writes.
    #[serde(skip)]
    HeldSide,
}
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RuleRelation {
    Same,
    Opposite,
}
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Interval {
    start_seconds: u32,
    end_seconds: u32,
}
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckpointSpec {
    id: String,
    when: Predicate,
    during: Interval,
    remember_side: Option<Selector>,
}
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OptionSpec {
    id: String,
    when: Predicate,
    during: Interval,
    options: Option<Vec<OptionSpec>>,
    side: Option<Selector>,
}
/// Sells the whole position when `when` holds for the side it holds.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExitSpec {
    id: String,
    when: Predicate,
    during: Interval,
}
/// What an exit compares for take-profit and stop-loss: the held side's bid minus the average
/// price paid, before fees. Reserved only in a strategy that has exits.
const POSITION_GAIN: &str = "position_gain";
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    /// Read from the document before the rest, which depends on it.
    #[serde(skip)]
    series: &'static MarketSeries,
    format: u32,
    name: String,
    inputs: Vec<InputSpec>,
    #[serde(default)]
    measurements: Vec<MeasurementSpec>,
    #[serde(default)]
    checkpoints: Vec<CheckpointSpec>,
    purchase_options: Vec<OptionSpec>,
    #[serde(default)]
    exits: Vec<ExitSpec>,
}

/// Exact six-place values. No binary floating point or feed rounding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decimal(i128);
impl Decimal {
    pub fn parse(text: &str) -> Result<Self, RuleError> {
        let fail = || rule_error("$", "range");
        let s = text.strip_prefix('-').unwrap_or(text);
        let mut parts = s.split('.');
        let whole = parts.next().ok_or_else(fail)?;
        let frac = parts.next();
        if whole.is_empty()
            || whole.len() > 12
            || !whole
                .bytes()
                .inspect(inspect_entry)
                .all(|b| b.is_ascii_digit())
            || (whole.len() > 1 && whole.starts_with('0'))
            || parts.next().is_some()
        {
            return Err(fail());
        }
        let f = frac.unwrap_or("");
        if (frac.is_some() && f.is_empty())
            || f.len() > 6
            || !f.bytes().inspect(inspect_entry).all(|b| b.is_ascii_digit())
        {
            return Err(fail());
        }
        fixed_work(1);
        vector_copy_work(whole.len() + f.len());
        let mut n = whole.parse::<i128>().map_err(|_| fail())? * SCALE;
        if !f.is_empty() {
            n += f.parse::<i128>().map_err(|_| fail())? * 10_i128.pow(6 - f.len() as u32);
        }
        if text.starts_with('-') {
            if n == 0 {
                return Err(fail());
            }
            n = -n;
        }
        Ok(Self(n))
    }
    pub fn millionths(self) -> i128 {
        self.0
    }
    /// `None` outside what `parse` reads: at most twelve whole digits.
    pub fn from_millionths(value: i128) -> Option<Self> {
        (value.unsigned_abs() < 10_u128.pow(18)).then_some(Self(value))
    }
}
impl std::fmt::Display for Decimal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let n = self.0.abs();
        let sign = if self.0 < 0 { "-" } else { "" };
        let (mut fraction, mut places) = (n % SCALE, 6);
        if fraction == 0 {
            return write!(f, "{sign}{}", n / SCALE);
        }
        while fraction % 10 == 0 {
            (fraction, places) = (fraction / 10, places - 1);
        }
        write!(f, "{sign}{}.{fraction:0places$}", n / SCALE)
    }
}
pub(crate) fn divide_even(a: i128, b: i128) -> Option<i128> {
    fixed_work(1);
    let q = a.checked_div(b)?;
    let r = a.checked_rem(b)?;
    let twice = r.checked_abs()?.checked_mul(2)?;
    let den = b.checked_abs()?;
    if twice > den || (twice == den && q % 2 != 0) {
        q.checked_add(if (a < 0) == (b < 0) { 1 } else { -1 })
    } else {
        Some(q)
    }
}

// This visitor rejects duplicates before serde's tagged/untagged buffering can erase them.
struct StrictJson;
impl<'de> serde::de::Visitor<'de> for StrictJson {
    type Value = serde_json::Value;
    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "bounded JSON without duplicate keys or null")
    }
    fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Self::Value, E> {
        Ok(v.into())
    }
    fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
        Ok(v.into())
    }
    fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
        Ok(v.into())
    }
    fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
        Err(E::custom("integer token required"))
    }
    fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
        if v.len() > 1024 {
            Err(E::custom("string limit"))
        } else {
            Ok(v.into())
        }
    }
    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut a: A) -> Result<Self::Value, A::Error> {
        let mut v = Vec::new();
        while let Some(x) = a.next_element::<StrictValue>()? {
            v.push(x.0);
        }
        Ok(v.into())
    }
    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut a: A) -> Result<Self::Value, A::Error> {
        let mut v = serde_json::Map::new();
        while let Some(k) = a.next_key::<String>()? {
            if k.len() > 1024 {
                return Err(serde::de::Error::custom("string limit"));
            }
            if v.contains_key(&k) {
                return Err(serde::de::Error::custom("duplicate_key"));
            }
            v.insert(k, a.next_value::<StrictValue>()?.0);
        }
        Ok(v.into())
    }
}
struct StrictValue(serde_json::Value);
impl<'de> Deserialize<'de> for StrictValue {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(StrictJson).map(Self)
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Requirements {
    pub support_profile: &'static str,
    pub planned_bytes: usize,
    pub startup_ms: std::collections::BTreeMap<String, u64>,
    pub per_node_bytes: std::collections::BTreeMap<String, usize>,
    pub shared_underlying_bytes: usize,
    pub per_market_bytes: usize,
    pub implicit_buyable_asks: Vec<String>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Kalshi,
    Brti,
    Coinbase,
    Kraken,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceSide {
    Fixed(Side),
    Selected,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceRequirement {
    pub input_id: String,
    pub source: Source,
    pub instrument: String,
    pub field: String,
    pub unit: RuleUnit,
    pub side: Option<SourceSide>,
    pub startup_ms: u64,
    pub implicit: bool,
}
impl SourceRequirement {
    /// Whether this input is the asset itself, not one market's or contract's.
    pub fn is_underlying(&self) -> bool {
        is_underlying(&self.instrument)
    }
    /// The CF Benchmarks index this input reads, when it reads one.
    pub fn index_id(&self) -> Option<&'static str> {
        let asset = ASSETS.iter().find(|a| a.instrument == self.instrument)?;
        (self.source == Source::Brti).then_some(asset.index_id)
    }
}
struct InputIdentity {
    source: Source,
    instrument: &'static str,
    field: &'static str,
    unit: RuleUnit,
}
const IMPLICIT_ASK_IDENTITY: InputIdentity = InputIdentity {
    source: Source::Kalshi,
    instrument: "current_contract",
    field: "buyable_ask",
    unit: RuleUnit::ContractCents,
};
struct ImplicitAsk {
    id: &'static str,
    side: Side,
}
const IMPLICIT_ASKS: [ImplicitAsk; 2] = [
    ImplicitAsk {
        id: "__buyable_ask_yes",
        side: Side::Yes,
    },
    ImplicitAsk {
        id: "__buyable_ask_no",
        side: Side::No,
    },
];
impl ImplicitAsk {
    fn requirement(&self) -> SourceRequirement {
        SourceRequirement {
            input_id: self.id.into(),
            source: IMPLICIT_ASK_IDENTITY.source,
            instrument: IMPLICIT_ASK_IDENTITY.instrument.into(),
            field: IMPLICIT_ASK_IDENTITY.field.into(),
            unit: IMPLICIT_ASK_IDENTITY.unit,
            side: Some(SourceSide::Fixed(self.side)),
            startup_ms: 0,
            implicit: true,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct NumericInfo {
    unit: RuleUnit,
    dependencies: u32,
    horizons: [u64; 32],
    market: bool,
    selected: bool,
}
#[derive(Clone, Debug)]
pub struct ValidatedStrategy {
    text: String,
    document: Document,
    order: Vec<usize>,
    checkpoint_order: Vec<usize>,
    numeric_scopes: Vec<(bool, bool)>,
    numeric_info: std::collections::BTreeMap<String, NumericInfo>,
    requirements: Requirements,
    explanation: String,
    /// The `bid` input exits sell at; only a strategy with exits has one.
    exit_bid: Option<String>,
}
impl ValidatedStrategy {
    pub fn json(&self) -> &str {
        &self.text
    }
    pub fn name(&self) -> &str {
        &self.document.name
    }
    pub fn explanation(&self) -> &str {
        &self.explanation
    }
    pub fn series(&self) -> &'static MarketSeries {
        self.document.series
    }
    pub fn requirements(&self) -> &Requirements {
        &self.requirements
    }
    /// The input whose quotes its exits sell at; `None` for a strategy that only holds to
    /// settlement.
    pub fn exit_bid(&self) -> Option<&str> {
        self.exit_bid.as_deref()
    }
    /// Every checkpoint, option and exit window edge, in ms after market open: when a rule can change
    /// with time alone, so a driver evaluates there even with no new evidence.
    pub fn deadlines(&self) -> Vec<u64> {
        fn option(o: &OptionSpec, out: &mut Vec<u64>) {
            out.extend([o.during.start_seconds, o.during.end_seconds].map(|s| u64::from(s) * 1000));
            for child in o.options.iter().flatten() {
                option(child, out);
            }
        }
        let mut out = Vec::new();
        for c in &self.document.checkpoints {
            out.extend([c.during.start_seconds, c.during.end_seconds].map(|s| u64::from(s) * 1000));
        }
        for o in &self.document.purchase_options {
            option(o, &mut out);
        }
        for e in &self.document.exits {
            out.extend([e.during.start_seconds, e.during.end_seconds].map(|s| u64::from(s) * 1000));
        }
        out.sort_unstable();
        out.dedup();
        out
    }
    pub fn source_requirements(&self) -> Vec<SourceRequirement> {
        self.document
            .inputs
            .iter()
            .map(|i| SourceRequirement {
                input_id: i.id.clone(),
                source: match i.source.as_str() {
                    "kalshi" => Source::Kalshi,
                    "coinbase" => Source::Coinbase,
                    "kraken" => Source::Kraken,
                    // Validated: the only other source is the asset's own index.
                    _ => Source::Brti,
                },
                instrument: i.instrument.clone(),
                field: i.field.clone(),
                unit: i.unit,
                side: i.side.as_deref().map(|s| match s {
                    "yes" => SourceSide::Fixed(Side::Yes),
                    "no" => SourceSide::Fixed(Side::No),
                    _ => SourceSide::Selected,
                }),
                startup_ms: self.requirements.startup_ms[&i.id],
                implicit: false,
            })
            .chain(
                IMPLICIT_ASKS
                    .iter()
                    .filter(|a| {
                        self.requirements
                            .implicit_buyable_asks
                            .iter()
                            .any(|id| id == a.id)
                    })
                    .map(ImplicitAsk::requirement),
            )
            .collect()
    }
    pub fn parse(text: &str) -> Result<Self, Vec<RuleError>> {
        Self::validate(text).map_err(|e| vec![e])
    }
    fn validate(text: &str) -> Result<Self, RuleError> {
        let err = |code| rule_error("$", code);
        if text.len() > 256 * 1024 {
            return Err(err("resource_limit"));
        }
        let mut depth = 0;
        let mut quoted = false;
        let mut escaped = false;
        for b in text.bytes() {
            if quoted {
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == b'"' {
                    quoted = false;
                }
            } else {
                match b {
                    b'"' => quoted = true,
                    b'{' | b'[' => {
                        depth += 1;
                        if depth > 48 {
                            return Err(err("resource_limit"));
                        }
                    }
                    b'}' | b']' => depth -= 1,
                    _ => (),
                }
            }
        }
        let strict: StrictValue = serde_json::from_str(text).map_err(|e| {
            err(if e.to_string().starts_with("duplicate_key") {
                "duplicate"
            } else {
                "malformed"
            })
        })?;
        let mut value = strict.0;
        validate_shape(&value, "document", "$")?;
        let declared = value.as_object_mut().and_then(|o| o.remove("series"));
        let series = match &declared {
            None => <&MarketSeries>::default(),
            Some(ticker) => ticker
                .as_str()
                .and_then(MarketSeries::find)
                .ok_or_else(|| {
                    let mut error = rule_error("$.series", "unknown_series");
                    error.accepted_form = format!(
                        "Use one of {}, or omit series for {}.",
                        SERIES.each_ref().map(|s| s.ticker).join(", "),
                        <&MarketSeries>::default().ticker
                    )
                    .into();
                    error
                })?,
        };
        fill_during(value.get_mut("checkpoints"), series);
        fill_during(value.get_mut("purchase_options"), series);
        fill_during(value.get_mut("exits"), series);
        let mut document: Document = serde_json::from_value(value).map_err(|_| err("malformed"))?;
        document.series = series;
        if document.format != 2 {
            return Err(rule_error("$.format", "unsupported_format"));
        }
        if document.name.trim().is_empty()
            || document.name.chars().count() > 120
            || document.name.chars().any(char::is_control)
        {
            return Err(rule_error("$.name", "range"));
        }
        if document.inputs.is_empty()
            || document.inputs.len() > 32
            || document.measurements.len() > 64
            || document.checkpoints.len() > 32
            || document.exits.len() > 32
            || document.purchase_options.is_empty()
        {
            return Err(err("resource_limit"));
        }
        let mut ids = BTreeSet::new();
        if !document.exits.is_empty() {
            ids.insert(POSITION_GAIN.into());
        }
        for (i, input) in document.inputs.iter().enumerate() {
            let p = format!("$.inputs[{i}]");
            check_id(&input.id, &mut ids, &p)?;
            if !binding_supported(input, series.asset) {
                let other = ASSETS.iter().any(|a| binding_supported(input, a));
                return Err(rule_error(
                    &p,
                    if other {
                        "series_mismatch"
                    } else {
                        "unsupported_binding"
                    },
                ));
            }
        }
        for (i, m) in document.measurements.iter().enumerate() {
            check_id(&m.id, &mut ids, &format!("$.measurements[{i}].id"))?;
        }
        for (i, c) in document.checkpoints.iter().enumerate() {
            check_id(&c.id, &mut ids, &format!("$.checkpoints[{i}].id"))?;
        }
        let mut visiting = BTreeSet::new();
        let mut resolved = std::collections::BTreeMap::new();
        let mut order = Vec::new();
        let mut bytes = RESERVE;
        let mut startup = std::collections::BTreeMap::new();
        for (i, input) in document.inputs.iter().enumerate() {
            resolved.insert(
                input.id.clone(),
                (
                    input.unit,
                    0u64,
                    input.side.as_deref() == Some("selected_side"),
                ),
            );
            startup.insert(input.id.clone(), 0);
            let _ = i;
        }
        for i in 0..document.measurements.len() {
            resolve_measurement(
                i,
                &document,
                &mut visiting,
                &mut resolved,
                &mut order,
                0,
                &mut bytes,
            )?;
        }
        for m in &document.measurements {
            if graph_depth(&m.id, &document, 0) > 12 {
                return Err(rule_error("$.measurements", "resource_limit"));
            }
        }
        let expanded = document
            .inputs
            .iter()
            .map(|x| {
                if x.side.as_deref() == Some("selected_side") {
                    2
                } else {
                    1
                }
            })
            .sum::<usize>()
            + document
                .measurements
                .iter()
                .map(|x| if resolved[&x.id].2 { 2 } else { 1 })
                .sum::<usize>();
        if expanded + 2 > 128 {
            return Err(err("resource_limit"));
        }
        if bytes > MEMORY_LIMIT {
            let mut error = rule_error("$.measurements", "resource_limit");
            error.message = "The strategy needs more memory than the supported limit.";
            let mut details = format!(
                "Planned memory: {bytes} bytes; limit: {MEMORY_LIMIT} bytes; {RESERVE} bytes reserved for non-history state."
            );
            for (i, measurement) in document.measurements.iter().enumerate() {
                let cost = history_bytes(&measurement.calculation)
                    * if resolved[&measurement.id].2 { 2 } else { 1 };
                // Use field locations, never echo author-supplied names or identifiers.
                details.push_str(&format!(
                    "\n$.measurements[{i}]: {cost} bytes of history (including side expansion)."
                ));
            }
            details.push_str(
                "\nShorten lookbacks or remove historical measurements, then preview again.",
            );
            error.accepted_form = details.into();
            return Err(error);
        }
        // Propagate cumulative source horizons through every operand path.
        for m in &document.measurements {
            source_horizons(&m.id, 0, &document, &mut startup)?;
        }
        let mut count = 0;
        let mut options = BTreeSet::new();
        let mut cp_earliest = std::collections::BTreeMap::new();
        let mut cp_visiting = BTreeSet::new();
        let mut checkpoint_order = Vec::new();
        for i in 0..document.checkpoints.len() {
            checkpoint_earliest(
                i,
                &document,
                &resolved,
                &mut cp_earliest,
                &mut cp_visiting,
                &mut count,
                &mut checkpoint_order,
            )?;
        }
        let mut leaves = 0;
        for (i, o) in document.purchase_options.iter().enumerate() {
            validate_option(
                o,
                series.window(),
                0,
                &format!("$.purchase_options[{i}]"),
                &document,
                &resolved,
                &cp_earliest,
                &mut options,
                &mut count,
                &mut leaves,
            )?;
        }
        let mut first_entry = u64::MAX;
        for (i, o) in document.purchase_options.iter().enumerate() {
            first_entry = first_entry.min(option_selector_reachability(
                o,
                series.window(),
                &[],
                &format!("$.purchase_options[{i}]"),
                &document,
                &resolved,
                &cp_earliest,
            )?);
        }
        let exit_bid = validate_exits(
            &document,
            &resolved,
            &cp_earliest,
            first_entry,
            &mut options,
            &mut count,
        )?;
        if count > 512 || leaves == 0 {
            return Err(err("resource_limit"));
        }
        if condition_instances(&document) > 1024 {
            return Err(rule_error("$.purchase_options", "resource_limit"));
        }
        // Resolve shared dependencies once; runtime traversal must not expand a reused DAG.
        let mut numeric_info = std::collections::BTreeMap::new();
        for (i, input) in document.inputs.iter().enumerate() {
            numeric_info.insert(
                input.id.clone(),
                NumericInfo {
                    unit: input.unit,
                    dependencies: 1u32 << i,
                    horizons: [0; 32],
                    market: !is_underlying(&input.instrument),
                    selected: input.side.as_deref() == Some("selected_side"),
                },
            );
        }
        for &i in &order {
            let m = &document.measurements[i];
            let mut info = NumericInfo {
                unit: resolved[&m.id].0,
                dependencies: 0,
                horizons: [0; 32],
                market: false,
                selected: false,
            };
            for value in calculation_values(&m.calculation) {
                if let ValueSpec::Reference { reference } = value {
                    let operand = numeric_info[reference];
                    for (index, horizon) in info.horizons.iter_mut().enumerate() {
                        if operand.dependencies & (1u32 << index) != 0 {
                            *horizon =
                                (*horizon).max(operand.horizons[index] + lookback(&m.calculation));
                        }
                    }
                    info.dependencies |= operand.dependencies;
                    info.market |= operand.market;
                    info.selected |= operand.selected;
                }
            }
            numeric_info.insert(m.id.clone(), info);
        }
        if let Some(bid) = &exit_bid {
            // It changes exactly when its bid does, once a position is held.
            numeric_info.insert(POSITION_GAIN.into(), numeric_info[bid]);
        }
        let mut per_node_bytes = std::collections::BTreeMap::new();
        let mut shared_underlying_bytes = 0usize;
        let mut per_market_bytes = 0usize;
        for m in &document.measurements {
            let cost = history_bytes(&m.calculation)
                .checked_mul(if resolved[&m.id].2 { 2 } else { 1 })
                .ok_or_else(|| err("resource_limit"))?;
            per_node_bytes.insert(m.id.clone(), cost);
            let total = if numeric_info[&m.id].market {
                &mut per_market_bytes
            } else {
                &mut shared_underlying_bytes
            };
            *total = total
                .checked_add(cost)
                .ok_or_else(|| err("resource_limit"))?;
        }
        let implicit_buyable_asks = ["yes", "no"]
            .into_iter()
            .filter(|side| {
                !document.inputs.iter().any(|i| {
                    i.field == "buyable_ask"
                        && (i.side.as_deref() == Some(*side)
                            || i.side.as_deref() == Some("selected_side"))
                })
            })
            .map(|side| format!("__buyable_ask_{side}"))
            .collect();
        let requirements = Requirements {
            support_profile: "rules_2_initial",
            planned_bytes: bytes,
            startup_ms: startup,
            per_node_bytes,
            shared_underlying_bytes,
            per_market_bytes,
            implicit_buyable_asks,
        };
        let explanation = explain(&document, &requirements, declared.is_some());
        if explanation.len() > 128 * 1024 {
            return Err(err("resource_limit"));
        }
        let numeric_scopes = document
            .measurements
            .iter()
            .map(|m| (numeric_info[&m.id].market, resolved[&m.id].2))
            .collect();
        Ok(Self {
            text: text.into(),
            document,
            order,
            checkpoint_order,
            numeric_scopes,
            numeric_info,
            requirements,
            explanation,
            exit_bid,
        })
    }
}
fn binding_supported(input: &InputSpec, asset: &Asset) -> bool {
    match (
        input.source.as_str(),
        input.instrument.as_str(),
        input.field.as_str(),
        input.side.as_deref(),
    ) {
        (
            "kalshi",
            "current_contract",
            "buyable_ask" | "bid" | "last_trade",
            Some("yes" | "no" | "selected_side"),
        ) => input.unit == RuleUnit::ContractCents,
        ("kalshi", "current_market", "opening_reference" | "settlement_reference", None) => {
            input.unit == asset.unit
        }
        ("coinbase" | "kraken", instrument, "last_trade", None) => {
            instrument == asset.instrument && input.unit == asset.unit
        }
        (source, instrument, "index_value", None) => {
            source == asset.index_id.to_ascii_lowercase()
                && instrument == asset.instrument
                && input.unit == asset.unit
        }
        _ => false,
    }
}
/// An omitted `during` covers the series' whole window.
fn fill_during(entries: Option<&mut serde_json::Value>, series: &MarketSeries) {
    let entries = entries.and_then(serde_json::Value::as_array_mut);
    for entry in entries.into_iter().flatten() {
        if let Some(entry) = entry.as_object_mut() {
            entry.entry("during").or_insert_with(
                || serde_json::json!({"start_seconds": 0, "end_seconds": series.window_seconds}),
            );
            fill_during(entry.get_mut("options"), series);
        }
    }
}
fn check_id(id: &str, ids: &mut BTreeSet<String>, p: &str) -> Result<(), RuleError> {
    if id.is_empty()
        || id.len() > 64
        || !id.as_bytes()[0].is_ascii_lowercase()
        || !id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        || !ids.insert(id.into())
    {
        Err(rule_error(p, "reference"))
    } else {
        Ok(())
    }
}
type Resolved = std::collections::BTreeMap<String, (RuleUnit, u64, bool)>;
fn calculation_values(c: &Calculation) -> Vec<&ValueSpec> {
    fixed_work(1);
    let values = match c {
        Calculation::Difference { left, right }
        | Calculation::AbsoluteDifference { left, right } => vec![left, right],
        Calculation::PercentageDifference { left, reference } => vec![left, reference],
        Calculation::Change { of, .. }
        | Calculation::PercentageChange { of, .. }
        | Calculation::RollingAverage { of, .. }
        | Calculation::RollingMinimum { of, .. }
        | Calculation::RollingMaximum { of, .. }
        | Calculation::RollingRange { of, .. } => vec![of],
    };
    vector_copy_work(values.len());
    values
}
fn lookback(c: &Calculation) -> u64 {
    fixed_work(1);
    u64::from(match c {
        Calculation::Change {
            lookback_seconds, ..
        }
        | Calculation::PercentageChange {
            lookback_seconds, ..
        }
        | Calculation::RollingAverage {
            lookback_seconds, ..
        }
        | Calculation::RollingMinimum {
            lookback_seconds, ..
        }
        | Calculation::RollingMaximum {
            lookback_seconds, ..
        }
        | Calculation::RollingRange {
            lookback_seconds, ..
        } => *lookback_seconds,
        _ => 0,
    }) * 1000
}
fn value_type(v: &ValueSpec, r: &Resolved, p: &str) -> Result<(RuleUnit, u64, bool), RuleError> {
    match v {
        ValueSpec::Reference { reference } => r
            .get(reference)
            .copied()
            .ok_or_else(|| rule_error(p, "reference")),
        ValueSpec::Literal { value, unit } => {
            Decimal::parse(value).map_err(|_| rule_error(p, "range"))?;
            Ok((*unit, 0, false))
        }
    }
}
#[allow(clippy::too_many_arguments)]
fn resolve_measurement(
    i: usize,
    d: &Document,
    vis: &mut BTreeSet<usize>,
    r: &mut Resolved,
    order: &mut Vec<usize>,
    depth: usize,
    bytes: &mut usize,
) -> Result<(), RuleError> {
    let m = &d.measurements[i];
    let p = format!("$.measurements[{i}]");
    if r.contains_key(&m.id) {
        return Ok(());
    }
    if depth >= 12 || !vis.insert(i) {
        return Err(rule_error(&p, "cycle"));
    }
    let vals = calculation_values(&m.calculation);
    for v in &vals {
        if let ValueSpec::Reference { reference } = v
            && !r.contains_key(reference)
        {
            let n = d
                .measurements
                .iter()
                .position(|x| x.id == *reference)
                .ok_or_else(|| rule_error(&p, "reference"))?;
            resolve_measurement(n, d, vis, r, order, depth + 1, bytes)?;
        }
    }
    let types = vals
        .iter()
        .map(|v| value_type(v, r, &p))
        .collect::<Result<Vec<_>, _>>()?;
    if types.iter().any(|t| t.0 != types[0].0) {
        return Err(rule_error(&p, "incompatible_units"));
    }
    let w = lookback(&m.calculation);
    if w > 3600000
        || (vals.len() == 1 && (w == 0 || !matches!(vals[0], ValueSpec::Reference { .. })))
    {
        return Err(rule_error(&p, "range"));
    }
    let warm = types.iter().map(|t| t.1).max().unwrap_or(0) + w;
    if warm > 14400000 {
        return Err(rule_error(&p, "resource_limit"));
    }
    let selected = types.iter().any(|t| t.2);
    let cost = history_bytes(&m.calculation);
    *bytes = bytes
        .checked_add(cost * if selected { 2 } else { 1 })
        .ok_or_else(|| rule_error(&p, "resource_limit"))?;
    let unit = if matches!(
        m.calculation,
        Calculation::PercentageDifference { .. } | Calculation::PercentageChange { .. }
    ) {
        RuleUnit::Percent
    } else {
        types[0].0
    };
    r.insert(m.id.clone(), (unit, warm, selected));
    vis.remove(&i);
    order.push(i);
    Ok(())
}
fn source_horizons(
    id: &str,
    extra: u64,
    d: &Document,
    out: &mut std::collections::BTreeMap<String, u64>,
) -> Result<(), RuleError> {
    if let Some(m) = d.measurements.iter().find(|m| m.id == id) {
        let n = extra + lookback(&m.calculation);
        for v in calculation_values(&m.calculation) {
            if let ValueSpec::Reference { reference } = v {
                source_horizons(reference, n, d, out)?;
            }
        }
    } else if let Some(x) = out.get_mut(id) {
        *x = (*x).max(extra);
    }
    Ok(())
}
fn interval(
    i: Interval,
    parent: Interval,
    series: &MarketSeries,
    p: &str,
) -> Result<Interval, RuleError> {
    if i.start_seconds >= i.end_seconds || i.end_seconds > series.window_seconds {
        return Err(rule_error(p, "interval"));
    }
    let x = Interval {
        start_seconds: i.start_seconds.max(parent.start_seconds),
        end_seconds: i.end_seconds.min(parent.end_seconds),
    };
    if x.start_seconds >= x.end_seconds {
        Err(rule_error(p, "interval"))
    } else {
        Ok(x)
    }
}
fn selector_valid(s: &Selector, d: &Document, p: &str) -> Result<(), RuleError> {
    if let Selector::CheckpointSide { checkpoint, .. } = s
        && !d
            .checkpoints
            .iter()
            .any(|c| c.id == *checkpoint && c.remember_side.is_some())
    {
        return Err(rule_error(p, "reference"));
    }
    Ok(())
}
#[allow(clippy::too_many_arguments)]
fn predicate_bound(
    c: &Predicate,
    d: &Document,
    r: &Resolved,
    cp: &std::collections::BTreeMap<String, u64>,
    start: u64,
    end: u64,
    bound: bool,
    depth: usize,
    count: &mut usize,
    p: &str,
) -> Result<u64, RuleError> {
    *count += 1;
    if depth >= 12 {
        return Err(rule_error(p, "resource_limit"));
    }
    let pair = |a: &ValueSpec, b: &ValueSpec| -> Result<(), RuleError> {
        let a = value_type(a, r, p)?;
        let b = value_type(b, r, p)?;
        if a.0 != b.0 {
            return Err(rule_error(p, "incompatible_units"));
        }
        if !bound && (a.2 || b.2) {
            return Err(rule_error(p, "unbound_side"));
        }
        Ok(())
    };
    let earliest = match c {
        Predicate::Compare { left, right, .. }
        | Predicate::CrossedBelow { left, right }
        | Predicate::CrossedAbove { left, right } => {
            pair(left, right)?;
            start
        }
        Predicate::All { conditions } | Predicate::Any { conditions } => {
            if conditions.is_empty() {
                return Err(rule_error(p, "range"));
            }
            let mut times = Vec::new();
            for (i, c) in conditions.iter().enumerate() {
                times.push(predicate_bound(
                    c,
                    d,
                    r,
                    cp,
                    start,
                    end,
                    bound,
                    depth + 1,
                    count,
                    &format!("{p}.conditions[{i}]"),
                )?);
            }
            if matches!(c, Predicate::All { .. }) {
                *times.iter().max().unwrap()
            } else {
                *times.iter().min().unwrap()
            }
        }
        Predicate::HeldFor {
            condition,
            duration_seconds,
        } => {
            if *duration_seconds == 0 || *duration_seconds > 86400 {
                return Err(rule_error(p, "range"));
            }
            predicate_bound(
                condition,
                d,
                r,
                cp,
                start,
                end,
                bound,
                depth + 1,
                count,
                &format!("{p}.condition"),
            )? + u64::from(*duration_seconds) * 1000
        }
        Predicate::ConfirmedUpdates {
            condition,
            count: n,
            count_input,
        } => {
            if *n == 0 || *n > 10000 || !d.inputs.iter().any(|i| i.id == *count_input) {
                return Err(rule_error(p, "reference"));
            }
            if !bound
                && d.inputs
                    .iter()
                    .any(|i| i.id == *count_input && i.side.as_deref() == Some("selected_side"))
            {
                return Err(rule_error(p, "unbound_side"));
            }
            predicate_bound(
                condition,
                d,
                r,
                cp,
                start,
                end,
                bound,
                depth + 1,
                count,
                &format!("{p}.condition"),
            )?
        }
        Predicate::CheckpointReached { checkpoint }
        | Predicate::AfterCheckpointUpdate { checkpoint, .. } => {
            if let Predicate::AfterCheckpointUpdate { count_input, .. } = c
                && !d.inputs.iter().any(|i| i.id == *count_input)
            {
                return Err(rule_error(p, "reference"));
            }
            if let Predicate::AfterCheckpointUpdate { count_input, .. } = c
                && !bound
                && d.inputs
                    .iter()
                    .any(|i| i.id == *count_input && i.side.as_deref() == Some("selected_side"))
            {
                return Err(rule_error(p, "unbound_side"));
            }
            start.max(
                *cp.get(checkpoint)
                    .ok_or_else(|| rule_error(p, "reference"))?,
            )
        }
    };
    if earliest >= end {
        return Err(rule_error(p, "unreachable_duration"));
    }
    Ok(earliest)
}
fn predicate_checkpoints(c: &Predicate, out: &mut BTreeSet<String>) {
    match c {
        Predicate::CheckpointReached { checkpoint }
        | Predicate::AfterCheckpointUpdate { checkpoint, .. } => {
            out.insert(checkpoint.clone());
        }
        Predicate::All { conditions } | Predicate::Any { conditions } => {
            for c in conditions {
                predicate_checkpoints(c, out)
            }
        }
        Predicate::HeldFor { condition, .. } | Predicate::ConfirmedUpdates { condition, .. } => {
            predicate_checkpoints(condition, out)
        }
        _ => (),
    }
}
fn checkpoint_earliest(
    i: usize,
    d: &Document,
    r: &Resolved,
    cp: &mut std::collections::BTreeMap<String, u64>,
    vis: &mut BTreeSet<usize>,
    count: &mut usize,
    order: &mut Vec<usize>,
) -> Result<(), RuleError> {
    let c = &d.checkpoints[i];
    let p = format!("$.checkpoints[{i}]");
    if cp.contains_key(&c.id) {
        return Ok(());
    }
    if !vis.insert(i) {
        return Err(rule_error(&p, "cycle"));
    }
    let mut refs = BTreeSet::new();
    predicate_checkpoints(&c.when, &mut refs);
    if let Some(Selector::CheckpointSide { checkpoint, .. }) = &c.remember_side {
        refs.insert(checkpoint.clone());
    }
    for id in refs {
        let j = d
            .checkpoints
            .iter()
            .position(|c| c.id == id)
            .ok_or_else(|| rule_error(&p, "reference"))?;
        checkpoint_earliest(j, d, r, cp, vis, count, order)?;
    }
    if let Some(s) = &c.remember_side {
        selector_valid(s, d, &p)?;
    }
    let window = interval(c.during, d.series.window(), d.series, &p)?;
    let earliest = predicate_bound(
        &c.when,
        d,
        r,
        cp,
        (u64::from(window.start_seconds) * 1000).max(match &c.remember_side {
            Some(Selector::CheckpointSide { checkpoint, .. }) => cp[checkpoint],
            _ => 0,
        }),
        u64::from(window.end_seconds) * 1000,
        c.remember_side.is_some(),
        0,
        count,
        &p,
    )?;
    cp.insert(c.id.clone(), earliest);
    vis.remove(&i);
    order.push(i);
    Ok(())
}
#[allow(clippy::too_many_arguments)]
fn validate_option(
    o: &OptionSpec,
    parent: Interval,
    depth: usize,
    p: &str,
    d: &Document,
    r: &Resolved,
    cp: &std::collections::BTreeMap<String, u64>,
    ids: &mut BTreeSet<String>,
    count: &mut usize,
    leaves: &mut usize,
) -> Result<(), RuleError> {
    check_id(&o.id, ids, p)?;
    *count += 1;
    if depth >= 8 {
        return Err(rule_error(p, "resource_limit"));
    }
    let w = interval(o.during, parent, d.series, p)?;
    predicate_bound(
        &o.when,
        d,
        r,
        cp,
        u64::from(w.start_seconds) * 1000,
        u64::from(w.end_seconds) * 1000,
        true,
        0,
        count,
        p,
    )?;
    match (&o.options, &o.side) {
        (Some(children), None) if !children.is_empty() => {
            for (i, c) in children.iter().enumerate() {
                validate_option(
                    c,
                    w,
                    depth + 1,
                    &format!("{p}.options[{i}]"),
                    d,
                    r,
                    cp,
                    ids,
                    count,
                    leaves,
                )?;
            }
        }
        (None, Some(s)) => {
            selector_valid(s, d, p)?;
            *leaves += 1;
        }
        _ => return Err(rule_error(p, "malformed")),
    }
    Ok(())
}
#[allow(clippy::too_many_arguments)]
fn option_selector_reachability(
    o: &OptionSpec,
    parent: Interval,
    ancestors: &[(&Predicate, Interval, String)],
    path: &str,
    d: &Document,
    resolved: &Resolved,
    cp: &std::collections::BTreeMap<String, u64>,
) -> Result<u64, RuleError> {
    let window = interval(o.during, parent, d.series, path)?;
    let mut conditions = ancestors.to_vec();
    conditions.push((&o.when, window, path.into()));
    let mut earliest = u64::MAX;
    if let Some(children) = &o.options {
        for (i, child) in children.iter().enumerate() {
            earliest = earliest.min(option_selector_reachability(
                child,
                window,
                &conditions,
                &format!("{path}.options[{i}]"),
                d,
                resolved,
                cp,
            )?);
        }
    } else {
        let side_ready = match &o.side {
            Some(Selector::CheckpointSide { checkpoint, .. }) => cp[checkpoint],
            _ => 0,
        };
        earliest = side_ready;
        for (condition, own_window, p) in conditions {
            earliest = earliest.max(predicate_bound(
                condition,
                d,
                resolved,
                cp,
                (u64::from(own_window.start_seconds) * 1000).max(side_ready),
                u64::from(window.end_seconds) * 1000,
                true,
                0,
                &mut 0,
                &p,
            )?);
        }
    }
    Ok(earliest)
}
/// Checks every exit and returns the bid input they sell at. `first_entry` is the earliest, in ms
/// after open, that any purchase option can qualify.
fn validate_exits(
    d: &Document,
    r: &Resolved,
    cp: &std::collections::BTreeMap<String, u64>,
    first_entry: u64,
    ids: &mut BTreeSet<String>,
    count: &mut usize,
) -> Result<Option<String>, RuleError> {
    if d.exits.is_empty() {
        return Ok(None);
    }
    let bid = d
        .inputs
        .iter()
        .find(|i| i.field == "bid" && i.side.as_deref() == Some("selected_side"))
        .ok_or_else(|| rule_error("$.exits", "exit_needs_bid"))?;
    let mut resolved = r.clone();
    resolved.insert(POSITION_GAIN.into(), (RuleUnit::ContractCents, 0, true));
    for (i, e) in d.exits.iter().enumerate() {
        let p = format!("$.exits[{i}]");
        check_id(&e.id, ids, &p)?;
        let window = interval(e.during, d.series.window(), d.series, &p)?;
        let (start, end) = (
            first_entry.max(u64::from(window.start_seconds) * 1000),
            u64::from(window.end_seconds) * 1000,
        );
        if start >= end || !reachable(&e.when, d, &bid.id) {
            return Err(rule_error(&p, "exit_never_fires"));
        }
        // An exit watches only a held position, so its holds and counts start no earlier.
        predicate_bound(&e.when, d, &resolved, cp, start, end, true, 0, count, &p)?;
    }
    Ok(Some(bid.id.clone()))
}
/// False only when no contract price or gain can meet a comparison while `bid` could sell.
fn reachable(c: &Predicate, d: &Document, bid: &str) -> bool {
    let (left, comparison, right) = match c {
        Predicate::Compare {
            left,
            comparison,
            right,
        } => (left, *comparison, right),
        Predicate::CrossedBelow { left, right } => (left, ComparisonOp::LessThan, right),
        Predicate::CrossedAbove { left, right } => (left, ComparisonOp::GreaterThan, right),
        Predicate::All { conditions } => return conditions.iter().all(|c| reachable(c, d, bid)),
        Predicate::Any { conditions } => return conditions.iter().any(|c| reachable(c, d, bid)),
        Predicate::HeldFor { condition, .. } | Predicate::ConfirmedUpdates { condition, .. } => {
            return reachable(condition, d, bid);
        }
        Predicate::CheckpointReached { .. } | Predicate::AfterCheckpointUpdate { .. } => {
            return true;
        }
    };
    // The lowest and highest value a side of the comparison can take when the exit fires.
    let range = |v: &ValueSpec| match v {
        ValueSpec::Literal { value, .. } => {
            Decimal::parse(value).map_or((i128::MIN, i128::MAX), |v| (v.0, v.0))
        }
        // Nothing is bought at 0 cents or worth 100 before settlement.
        ValueSpec::Reference { reference } if reference == POSITION_GAIN => {
            (1 - 100 * SCALE, 100 * SCALE - 1)
        }
        // A bid of 0 never sells.
        ValueSpec::Reference { reference } if reference == bid => (1, 100 * SCALE),
        ValueSpec::Reference { reference } => {
            let price = |i: &InputSpec| i.id == *reference && i.unit == RuleUnit::ContractCents;
            if d.inputs.iter().any(price) {
                (0, 100 * SCALE)
            } else {
                (i128::MIN, i128::MAX)
            }
        }
    };
    let ((left_low, left_high), (right_low, right_high)) = (range(left), range(right));
    match comparison {
        ComparisonOp::LessThan => left_low < right_high,
        ComparisonOp::AtMost => left_low <= right_high,
        ComparisonOp::EqualTo => left_low <= right_high && right_low <= left_high,
        ComparisonOp::AtLeast => left_high >= right_low,
        ComparisonOp::GreaterThan => left_high > right_low,
    }
}
fn explain_value(v: &ValueSpec) -> String {
    match v {
        ValueSpec::Reference { reference } => reference.clone(),
        ValueSpec::Literal { value, unit } => format!("{value} {unit:?}"),
    }
}
fn explain_condition(c: &Predicate) -> String {
    match c {
        Predicate::Compare {
            left,
            comparison,
            right,
        } => format!(
            "{} {} {}",
            explain_value(left),
            match comparison {
                ComparisonOp::LessThan => "less than",
                ComparisonOp::AtMost => "at most",
                ComparisonOp::EqualTo => "equal to",
                ComparisonOp::AtLeast => "at least",
                ComparisonOp::GreaterThan => "greater than",
            },
            explain_value(right)
        ),
        Predicate::All { conditions } | Predicate::Any { conditions } => format!(
            "{} ({})",
            if matches!(c, Predicate::All { .. }) {
                "all of"
            } else {
                "any of"
            },
            conditions
                .iter()
                .map(explain_condition)
                .collect::<Vec<_>>()
                .join("; ")
        ),
        Predicate::CrossedBelow { left, right } | Predicate::CrossedAbove { left, right } => {
            format!(
                "{} crosses {} {} on a genuine observation after a continuous observed baseline",
                explain_value(left),
                if matches!(c, Predicate::CrossedBelow { .. }) {
                    "strictly below"
                } else {
                    "strictly above"
                },
                explain_value(right)
            )
        }
        Predicate::HeldFor {
            condition,
            duration_seconds,
        } => format!(
            "({}) remains true with complete continuous evidence for {duration_seconds} seconds; false or unavailable resets the hold",
            explain_condition(condition)
        ),
        Predicate::ConfirmedUpdates {
            condition,
            count,
            count_input,
        } => format!(
            "({}) on {count} consecutive distinct observations of {count_input}; false or unavailable resets the count",
            explain_condition(condition)
        ),
        Predicate::CheckpointReached { checkpoint } => {
            format!("checkpoint {checkpoint} is latched")
        }
        Predicate::AfterCheckpointUpdate {
            checkpoint,
            count_input,
        } => format!(
            "checkpoint {checkpoint} is latched and {count_input} has a genuinely new observation in a later transaction beyond its captured observation number"
        ),
    }
}
fn explain_selector(s: &Selector) -> String {
    match s {Selector::Fixed{side}=>format!("fixed {side:?}"),Selector::CheckpointSide{checkpoint,relation}=>format!("the {} side of {checkpoint}",if matches!(relation,RuleRelation::Same){"same"}else{"opposite"}),Selector::UniqueSide=>"exactly one qualifying side with the other false; both true is ambiguous and either unavailable prevents selection".into(),Selector::HeldSide=>"the held side".into()}
}
fn explain(d: &Document, r: &Requirements, series_declared: bool) -> String {
    let mut s = format!(
        "{} — metten_rules_2. Calculations use six decimal places and one-millisecond time steps. Each named calculation rounds to nearest with ties to even. Source access is unverified.\n",
        d.name
    );
    if series_declared {
        let MarketSeries { ticker, asset, .. } = d.series;
        s.push_str(&format!(
            "Series {ticker}: Kalshi {} markets of {} minutes each. Every price, index and reference input is {} and no other asset.\n",
            asset.symbol, d.series.window_seconds / 60, asset.symbol
        ));
        if let Some(reason) = d.series.run_refusal() {
            s.push_str(&format!("{reason}\n"));
        }
    }
    for i in &d.inputs {
        s.push_str(&format!(
            "{}: {} {} {}, {:?}, side {:?}. Required post-Go history {} milliseconds.\n",
            i.id, i.source, i.instrument, i.field, i.unit, i.side, r.startup_ms[&i.id]
        ));
    }
    for m in &d.measurements {
        let operands = calculation_values(&m.calculation)
            .into_iter()
            .map(explain_value)
            .collect::<Vec<_>>();
        let meaning = match m.calculation {
            Calculation::Difference { .. } => format!("{} minus {}", operands[0], operands[1]),
            Calculation::AbsoluteDifference { .. } => {
                format!("absolute value of {} minus {}", operands[0], operands[1])
            }
            Calculation::PercentageDifference { .. } => format!(
                "100 times ({} minus {}) divided by {}; a zero reference is unavailable",
                operands[0], operands[1], operands[1]
            ),
            Calculation::Change { .. } => format!(
                "current {} minus its exact lookback-boundary value",
                operands[0]
            ),
            Calculation::PercentageChange { .. } => format!(
                "100 times the change in {} divided by its signed nonzero lookback-boundary value",
                operands[0]
            ),
            Calculation::RollingAverage { .. } => format!(
                "time-weighted average of {} over every completed millisecond cell",
                operands[0]
            ),
            Calculation::RollingMinimum { .. } => format!(
                "minimum of {} over every completed millisecond cell",
                operands[0]
            ),
            Calculation::RollingMaximum { .. } => format!(
                "maximum of {} over every completed millisecond cell",
                operands[0]
            ),
            Calculation::RollingRange { .. } => format!(
                "maximum minus minimum of {} over every completed millisecond cell",
                operands[0]
            ),
        };
        s.push_str(&format!("{}: {meaning}; lookback {} milliseconds. Missing required coverage makes this value unavailable.\n",m.id,lookback(&m.calculation)));
    }
    for c in &d.checkpoints {
        s.push_str(&format!("Checkpoint {}: during [{}, {}) seconds, latch when {}; remember {}. A completed checkpoint survives gaps until market reset.\n",c.id,c.during.start_seconds,c.during.end_seconds,explain_condition(&c.when),c.remember_side.as_ref().map(explain_selector).unwrap_or_else(||"a Boolean only".into())));
    }
    fn options(nodes: &[OptionSpec], s: &mut String, depth: usize) {
        for o in nodes {
            s.push_str(&format!(
                "{}Option {}: during [{}, {}) seconds and when {}",
                "  ".repeat(depth),
                o.id,
                o.during.start_seconds,
                o.during.end_seconds,
                explain_condition(&o.when)
            ));
            if let Some(side) = &o.side {
                s.push_str(&format!(", consider buying {}.\n", explain_selector(side)));
            } else {
                s.push_str("; gate every child for that child's side.\n");
            }
            if let Some(children) = &o.options {
                options(children, s, depth + 1);
            }
        }
    }
    options(&d.purchase_options, &mut s, 0);
    for e in &d.exits {
        s.push_str(&format!(
            "Exit {}: while holding a position, during [{}, {}) seconds, sell all of it at the held side's bid when {}.\n",
            e.id,
            e.during.start_seconds,
            e.during.end_seconds,
            explain_condition(&e.when)
        ));
    }
    if !d.exits.is_empty() {
        s.push_str("Exits watch the held side from the moment a purchase is confirmed, so holds, counts and crossings start there. position_gain is the held side's bid minus the average price paid, before fees. The first true exit in array order wins, ahead of any purchase. It sells once into the bid size shown: whatever does not sell stays held to settlement, and only a sale that sells nothing is tried again, on a genuinely newer bid. Once a sale is tried, that market buys no more. Pausing stops purchases, not exits.\n");
    }
    s.push_str("Intervals include start and exclude end; nested windows intersect. The first eligible leaf in depth-first array order wins. Missing evidence is unavailable only to dependent paths. Verified quiet coverage adds no observations, confirmations or crossings. Completed checkpoints survive gaps. Collect all required post-Go history, then wait for the next full market; collection becoming ready exactly at open waits for the following open. Market entry clears checkpoints and temporal/objective state while preserving that exact entering contract's history and compatible underlying history; another contract's history cannot substitute. Unknown/in-flight attempts block all purchases. Confirmed zero fill permits reselection; any fill locks the side and leaves only the original remaining quantity. Every candidate requires its current buyable ask, user price range and common safeguards. No trade is executed.\n");
    for (node, bytes) in &r.per_node_bytes {
        s.push_str(&format!("Calculation {node}: {bytes} history bytes per resolved market instance (including side expansion).\n"));
    }
    s.push_str(&format!("Shared underlying history: {} bytes; history replicated per concrete market: {} bytes; fixed non-history reserve: {} bytes.\n", r.shared_underlying_bytes, r.per_market_bytes, RESERVE));
    for input in &r.implicit_buyable_asks {
        let a = IMPLICIT_ASKS
            .iter()
            .find(|a| a.id == input)
            .unwrap()
            .requirement();
        s.push_str(&format!("Required implicit binding {input}: kalshi {} {}, contract_cents, exact market/contract and matching side. Source access is unverified.\n", a.instrument, a.field));
    }
    s.push_str(&format!(
        "Support profile {}: planned {} bytes.\n",
        r.support_profile, r.planned_bytes
    ));
    s
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvidenceError {
    pub code: &'static str,
}
fn evidence(code: &'static str) -> EvidenceError {
    fixed_work(1);
    EvidenceError { code }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MarketDescriptor {
    pub series_id: String,
    pub market_id: String,
    pub contract_id: String,
    pub open_ms: i64,
    pub close_ms: i64,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BindingScope {
    Underlying,
    Market {
        market_id: String,
    },
    Contract {
        market_id: String,
        contract_id: String,
        side: Side,
    },
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BindingDescriptor {
    pub binding_id: u32,
    pub input_id: String,
    pub scope: BindingScope,
}
#[derive(Clone, Debug)]
pub struct RunContext {
    pub strategy_version: String,
    pub run_id: String,
    pub go_time: String,
    pub series_id: String,
    pub markets: Vec<MarketDescriptor>,
    pub bindings: Vec<BindingDescriptor>,
}
#[derive(Clone, Debug)]
pub enum EvidenceChange {
    Observation {
        binding_id: u32,
        observation_number: u64,
        value: Decimal,
    },
    Resynchronize {
        binding_id: u32,
        value: Decimal,
    },
    Validity {
        binding_id: u32,
        valid_until_ms: u64,
        reason: Option<String>,
    },
    Gap {
        binding_id: u32,
        start_ms: u64,
        end_ms: u64,
        reason: String,
    },
    RegisterMarket {
        descriptor: MarketDescriptor,
        bindings: Vec<BindingDescriptor>,
    },
    MarketBoundary {
        market_id: String,
    },
}
#[derive(Clone, Debug)]
pub struct NormalizedTransaction {
    pub number: u64,
    pub at_ms: u64,
    pub changes: Vec<EvidenceChange>,
}
#[derive(Clone, Debug)]
pub struct CoverageFact {
    pub binding_id: u32,
    pub start_ms: u64,
    pub end_ms: u64,
}
#[derive(Clone, Debug)]
pub enum Admission {
    Allowed,
    Blocked(&'static str),
}
#[derive(Clone, Debug)]
pub struct AdvanceBatch {
    pub received_through_ms: u64,
    pub target_ms: u64,
    pub transactions: Vec<NormalizedTransaction>,
    pub coverage: Vec<CoverageFact>,
    pub current_admission: Admission,
}
impl AdvanceBatch {
    /// Owned ingress storage, including spare capacity and nested metadata.
    pub fn ingress_bytes(&self) -> Result<usize, EvidenceError> {
        fn charge(total: &mut usize, count: usize, size: usize) -> Result<(), EvidenceError> {
            *total = count
                .checked_mul(size)
                .and_then(|n| total.checked_add(n))
                .filter(|n| *n <= RESERVE)
                .ok_or_else(|| evidence("resource_limit"))?;
            Ok(())
        }
        let mut bytes = std::mem::size_of::<Self>();
        charge(
            &mut bytes,
            self.transactions.capacity(),
            std::mem::size_of::<NormalizedTransaction>(),
        )?;
        charge(
            &mut bytes,
            self.coverage.capacity(),
            std::mem::size_of::<CoverageFact>(),
        )?;
        for transaction in &self.transactions {
            charge(
                &mut bytes,
                transaction.changes.capacity(),
                std::mem::size_of::<EvidenceChange>(),
            )?;
            for change in &transaction.changes {
                match change {
                    EvidenceChange::Validity {
                        reason: Some(reason),
                        ..
                    }
                    | EvidenceChange::Gap { reason, .. } => {
                        charge(&mut bytes, reason.capacity(), 1)?
                    }
                    EvidenceChange::MarketBoundary { market_id } => {
                        charge(&mut bytes, market_id.capacity(), 1)?
                    }
                    EvidenceChange::RegisterMarket {
                        descriptor,
                        bindings,
                    } => {
                        for id in [
                            &descriptor.series_id,
                            &descriptor.market_id,
                            &descriptor.contract_id,
                        ] {
                            charge(&mut bytes, id.capacity(), 1)?;
                        }
                        charge(
                            &mut bytes,
                            bindings.capacity(),
                            std::mem::size_of::<BindingDescriptor>(),
                        )?;
                        for binding in bindings {
                            charge(&mut bytes, binding.input_id.capacity(), 1)?;
                            match &binding.scope {
                                BindingScope::Underlying => (),
                                BindingScope::Market { market_id } => {
                                    charge(&mut bytes, market_id.capacity(), 1)?
                                }
                                BindingScope::Contract {
                                    market_id,
                                    contract_id,
                                    ..
                                } => {
                                    charge(&mut bytes, market_id.capacity(), 1)?;
                                    charge(&mut bytes, contract_id.capacity(), 1)?;
                                }
                            }
                        }
                    }
                    _ => (),
                }
            }
        }
        Ok(bytes)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttemptState {
    None,
    InFlight,
    Unknown,
    Finished,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PriceRange {
    pub minimum: Decimal,
    pub maximum: Decimal,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Safeguards {
    pub allowed: bool,
    pub yes: PriceRange,
    pub no: PriceRange,
}
/// Contracts an exit may still sell, and the average price paid for them before fees.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Position {
    pub quantity: u64,
    pub entry_price: Decimal,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectiveView {
    pub market_id: String,
    pub requested_quantity: u64,
    pub confirmed_quantity: u64,
    pub locked_side: Option<Side>,
    pub attempt_state: AttemptState,
    pub safeguards: Safeguards,
    /// Set only for a strategy with exits, while it holds contracts no exit has sold from.
    pub position: Option<Position>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AskWitness {
    pub binding_id: u32,
    pub price: Decimal,
    pub value_transaction: u64,
    pub observation_number: u64,
    pub valid_until_ms: u64,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub market_id: String,
    /// The purchase option, or for a sale the exit, that qualified.
    pub option_id: String,
    pub side: Side,
    /// Contracts left to buy, or to sell.
    pub remaining_quantity: u64,
    /// The ask to buy at, or for a sale the bid to sell at.
    pub ask: AskWitness,
    /// Whether this sells the position instead of buying.
    pub exit: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckpointSnapshot {
    pub side: Option<Side>,
    pub at_ms: u64,
    pub transaction: u64,
    pub observations: std::collections::BTreeMap<u32, u64>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeafResult {
    pub option_id: String,
    pub qualified_side: Option<Side>,
    pub purchase_block: Option<&'static str>,
    pub purchase_price: Option<Decimal>,
    pub eligible: bool,
    pub reason: &'static str,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryProgress {
    pub binding_id: u32,
    pub input_id: String,
    pub required_ms: u64,
    pub collected_ms: u64,
}
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct RuleWitness {
    pub path: String,
    pub parent_path: Option<String>,
    pub root_path: String,
    pub root_kind: &'static str,
    pub root_status: &'static str,
    pub option_id: Option<String>,
    pub checkpoint_id: Option<String>,
    pub side: Option<Side>,
    pub kind: &'static str,
    pub status: &'static str,
    pub interval_state: &'static str,
    pub interval_start_seconds: String,
    pub interval_end_seconds: String,
    pub blocked_by_checkpoint: Option<String>,
    pub left_reference: Option<String>,
    pub right_reference: Option<String>,
    pub observed: Option<String>,
    pub required: Option<String>,
    pub comparison: Option<&'static str>,
    pub unit: Option<RuleUnit>,
    pub binding_id: Option<u32>,
    pub value_transaction: Option<String>,
    pub observation_number: Option<String>,
    pub right_binding_id: Option<u32>,
    pub right_value_transaction: Option<String>,
    pub right_observation_number: Option<String>,
    pub evaluated_at_ms: String,
    pub transaction: String,
}
#[derive(Clone, Copy, Debug)]
struct ValueIdentity {
    binding_id: u32,
    value_transaction: u64,
    number: u64,
}
#[derive(Clone, Copy, Debug)]
struct ConditionSample {
    left: Option<i128>,
    right: Option<i128>,
    left_identity: Option<ValueIdentity>,
    right_identity: Option<ValueIdentity>,
    at_ms: u64,
    transaction: u64,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decision {
    pub phase: &'static str,
    pub progress: Vec<HistoryProgress>,
    pub evaluated_through_ms: u64,
    pub checkpoints: std::collections::BTreeMap<String, CheckpointSnapshot>,
    pub leaves: Vec<LeafResult>,
    pub candidate: Option<Box<Candidate>>,
    pub reasons: Vec<RuleError>,
    pub repeated_waits: u64,
    pub witnesses: Vec<std::sync::Arc<RuleWitness>>,
    pub more_evidence: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SliceControl {
    Continue,
    Stop,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SliceResult {
    Pending {
        phase: &'static str,
        evaluated_through_ms: u64,
    },
    Complete(Decision),
    /// An intermediate actionable instant; the pending batch resumes on the next slice.
    Actionable(Decision),
    Stopped,
    Rejected(EvidenceError),
    Failed {
        code: &'static str,
    },
}

/// Compact decision summary returned to `paper::Run::input` without constructing witness text or
/// a duplicate publication `Decision`. Full `Decision` is materialized only when `shape` changes
/// or evidence is actually recorded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PaperDecision {
    pub phase: &'static str,
    pub evaluated_through_ms: u64,
    pub leaves: Vec<LeafResult>,
    pub candidate: Option<Box<Candidate>>,
    pub shape: u64,
    pub intermediate: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PaperSliceResult {
    Pending {
        phase: &'static str,
        evaluated_through_ms: u64,
    },
    Complete(PaperDecision),
    Actionable(PaperDecision),
    Stopped,
    Rejected(EvidenceError),
    Failed {
        code: &'static str,
    },
}

#[derive(Clone, Copy)]
struct WitnessShape {
    plan_index: usize,
    node_index: usize,
    step_index: usize,
    side: Option<Side>,
    kind: &'static str,
    status: &'static str,
    root_status: &'static str,
    interval_state: &'static str,
    blocked: bool,
}

enum SliceDone {
    Full(Box<(Decision, Decision)>),
    Paper(PaperDecision),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Truth {
    True,
    False,
    Unavailable,
}
#[derive(Clone, Debug, Default)]
struct Temporal {
    since: Option<u64>,
    count: u32,
    last_number: u64,
    baseline: Option<(i128, i128)>,
    baseline_ms: u64,
}
#[derive(Clone, Debug)]
struct RawState {
    dependencies: u32,
    selected: bool,
    descriptor: std::sync::Arc<BindingDescriptor>,
    value: Option<i128>,
    number: u64,
    valid_until: u64,
    last_observed_value: Option<i128>,
    observed_transaction: u64,
    value_transaction: u64,
    covered_previous: bool,
    cell_covered: bool,
    covered_cells: u64,
    bad_cell: bool,
}
#[derive(Debug)]
struct History {
    ring: Vec<i128>,
    ring_len: usize,
    cursor: usize,
    count: u64,
    sum: i128,
    bad: Option<u64>,
    minimum: std::collections::VecDeque<(i128, u64)>,
    maximum: std::collections::VecDeque<(i128, u64)>,
    insertion_stage: u8,
}
impl History {
    fn new(c: &Calculation) -> Result<Self, EvidenceError> {
        fixed_work(1);
        let w = lookback(c) as usize;
        let delay = matches!(
            c,
            Calculation::Change { .. } | Calculation::PercentageChange { .. }
        );
        let ring_len = if delay {
            w + 1
        } else if matches!(c, Calculation::RollingAverage { .. }) {
            w
        } else {
            0
        };
        let mut ring = Vec::new();
        ring.try_reserve_exact(ring_len)
            .map_err(|_| evidence("resource_limit"))?;
        let mut minimum = std::collections::VecDeque::new();
        let mut maximum = std::collections::VecDeque::new();
        if matches!(
            c,
            Calculation::RollingMinimum { .. } | Calculation::RollingRange { .. }
        ) {
            minimum
                .try_reserve_exact(w + 1)
                .map_err(|_| evidence("resource_limit"))?;
        }
        if matches!(
            c,
            Calculation::RollingMaximum { .. } | Calculation::RollingRange { .. }
        ) {
            maximum
                .try_reserve_exact(w + 1)
                .map_err(|_| evidence("resource_limit"))?;
        }
        Ok(Self {
            ring,
            ring_len,
            cursor: 0,
            count: 0,
            sum: 0,
            bad: None,
            minimum,
            maximum,
            insertion_stage: 0,
        })
    }
    fn push_step(&mut self, c: &Calculation, value: Option<i128>, tick: u64) -> Option<bool> {
        fixed_work(1);
        let w = lookback(c);
        let v = value.unwrap_or(0);
        match self.insertion_stage {
            0 => {
                if value.is_none() {
                    self.bad = Some(tick);
                }
                if self.ring_len != 0 {
                    let old = self
                        .ring
                        .get(self.cursor)
                        .inspect(inspect_entry)
                        .copied()
                        .unwrap_or(0);
                    self.sum = self.sum.checked_sub(old)?.checked_add(v)?;
                    if self.ring.len() < self.ring_len {
                        // Capacity is reserved before collection; write cells only as they arrive.
                        inspect_entry(&());
                        self.ring.push(v);
                    } else {
                        inspect_entry(&());
                        self.ring[self.cursor] = v;
                    }
                    self.cursor = (self.cursor + 1) % self.ring_len;
                }
                self.insertion_stage = 1;
            }
            1 => {
                if matches!(
                    c,
                    Calculation::RollingMinimum { .. } | Calculation::RollingRange { .. }
                ) {
                    if self
                        .minimum
                        .back()
                        .inspect(inspect_entry)
                        .is_some_and(|x| x.0 >= v)
                    {
                        self.minimum.pop_back().inspect(inspect_entry);
                        return Some(false);
                    }
                    inspect_entry(&());
                    self.minimum.push_back((v, tick));
                }
                self.insertion_stage = 2;
            }
            2 => {
                if self
                    .minimum
                    .front()
                    .inspect(inspect_entry)
                    .is_some_and(|x| x.1 + w <= tick)
                {
                    self.minimum.pop_front().inspect(inspect_entry);
                    return Some(false);
                }
                self.insertion_stage = 3;
            }
            3 => {
                if matches!(
                    c,
                    Calculation::RollingMaximum { .. } | Calculation::RollingRange { .. }
                ) {
                    if self
                        .maximum
                        .back()
                        .inspect(inspect_entry)
                        .is_some_and(|x| x.0 <= v)
                    {
                        self.maximum.pop_back().inspect(inspect_entry);
                        return Some(false);
                    }
                    inspect_entry(&());
                    self.maximum.push_back((v, tick));
                }
                self.insertion_stage = 4;
            }
            _ => {
                if self
                    .maximum
                    .front()
                    .inspect(inspect_entry)
                    .is_some_and(|x| x.1 + w <= tick)
                {
                    self.maximum.pop_front().inspect(inspect_entry);
                    return Some(false);
                }
                self.count += 1;
                self.insertion_stage = 0;
                return Some(true);
            }
        }
        Some(false)
    }
    fn result(&self, c: &Calculation, current: Option<i128>, tick: u64) -> Option<i128> {
        fixed_work(1);
        let w = lookback(c);
        if self.count < w || self.bad.is_some_and(|bad| bad + w >= tick) {
            return None;
        }
        match c {
            Calculation::RollingAverage { .. } => divide_even(self.sum, i128::from(w)),
            Calculation::RollingMinimum { .. } => {
                self.minimum.front().inspect(inspect_entry).map(|x| x.0)
            }
            Calculation::RollingMaximum { .. } => {
                self.maximum.front().inspect(inspect_entry).map(|x| x.0)
            }
            Calculation::RollingRange { .. } => self
                .maximum
                .front()
                .inspect(inspect_entry)?
                .0
                .checked_sub(self.minimum.front().inspect(inspect_entry)?.0),
            Calculation::Change { .. } | Calculation::PercentageChange { .. } => {
                let boundary =
                    self.ring[(self.cursor + self.ring.len() - w as usize) % self.ring.len()];
                let diff = current?.checked_sub(boundary)?;
                if matches!(c, Calculation::PercentageChange { .. }) {
                    divide_even(diff.checked_mul(100 * SCALE)?, boundary)
                } else {
                    Some(diff)
                }
            }
            _ => None,
        }
    }
}
#[derive(Debug)]
struct Series {
    market: Option<String>,
    side: Side,
    measurement: usize,
    current: Option<i128>,
    previous: Option<i128>,
    cell_valid: bool,
    bad_cell: bool,
    continuous: bool,
    history: Option<History>,
    unavailable_reason: &'static str,
}
#[derive(Default)]
struct CoverageCursor {
    raw: usize,
    fact: usize,
    transaction: usize,
    member: usize,
    found: bool,
    gaps: bool,
}
#[derive(Clone, Copy)]
enum ComputeEvent {
    Clock,
    Transaction(usize),
    Final,
}
fn condition_instances(document: &Document) -> usize {
    fn nodes(c: &Predicate) -> usize {
        1 + match c {
            Predicate::All { conditions } | Predicate::Any { conditions } => {
                conditions.iter().map(nodes).sum()
            }
            Predicate::HeldFor { condition, .. }
            | Predicate::ConfirmedUpdates { condition, .. } => nodes(condition),
            _ => 0,
        }
    }
    fn sides(selector: Option<&Selector>) -> usize {
        if matches!(selector, None | Some(Selector::Fixed { .. })) {
            1
        } else {
            2
        }
    }
    fn options(o: &OptionSpec, ancestor_nodes: usize) -> usize {
        let count = ancestor_nodes + nodes(&o.when);
        if let Some(children) = &o.options {
            children.iter().map(|o| options(o, count)).sum()
        } else {
            count * sides(o.side.as_ref())
        }
    }
    document
        .checkpoints
        .iter()
        .map(|c| nodes(&c.when) * sides(c.remember_side.as_ref()))
        .sum::<usize>()
        + document
            .purchase_options
            .iter()
            .map(|o| options(o, 0))
            .sum::<usize>()
        + document
            .exits
            .iter()
            .map(|e| nodes(&e.when) * sides(Some(&Selector::HeldSide)))
            .sum::<usize>()
}
#[derive(Clone)]
struct LeafNode {
    id: String,
    during: Interval,
    side: Option<Selector>,
}
impl From<&OptionSpec> for LeafNode {
    fn from(option: &OptionSpec) -> Self {
        Self {
            id: option.id.clone(),
            during: option.during,
            side: option.side.clone(),
        }
    }
}
struct LeafPlan {
    leaf: LeafNode,
    ancestors: Vec<LeafNode>,
    path: String,
}
fn leaf_plans_fn(nodes: &[OptionSpec], ancestors: &[LeafNode], out: &mut Vec<LeafPlan>) {
    fn collect(
        nodes: &[OptionSpec],
        ancestors: &[LeafNode],
        parent: &str,
        out: &mut Vec<LeafPlan>,
    ) {
        for (index, o) in nodes.iter().enumerate() {
            let path = format!("{parent}[{index}]");
            if let Some(children) = &o.options {
                let mut ancestors = ancestors.to_vec();
                ancestors.push(LeafNode::from(o));
                collect(children, &ancestors, &format!("{path}.options"), out);
            } else {
                out.push(LeafPlan {
                    leaf: LeafNode::from(o),
                    ancestors: ancestors.to_vec(),
                    path: path.clone(),
                });
            }
        }
    }
    collect(nodes, ancestors, "$.purchase_options", out);
}
impl Decision {
    // Destroy one owned entry at a time, including nested checkpoint observations.
    fn discard_step(&mut self) -> bool {
        fixed_work(1);
        let checkpoints = self.checkpoints.len();
        tree_work(checkpoints, false);
        if let Some(mut checkpoint) = self.checkpoints.first_entry() {
            tree_work(checkpoint.get().observations.len(), true);
            if checkpoint.get_mut().observations.pop_first().is_none() {
                tree_work(checkpoints, true);
                checkpoint.remove_entry();
            }
        } else if self.progress.pop().is_some()
            || self.leaves.pop().is_some()
            || self.witnesses.pop().is_some()
            || self.reasons.pop().is_some()
            || self.candidate.take().is_some()
        {
        } else {
            return true;
        }
        #[cfg(test)]
        OUTPUT_DISCARD_PROBES.with(|n| n.set(n.get() + 1));
        false
    }
}
struct DecisionCursor {
    result: Decision,
    publication: Decision,
    paper_mode: bool,
    witness_shapes: Vec<WitnessShape>,
    shape: u64,
    stage: u8,
    index: usize,
    unchanged: bool,
    primary_leaf: Option<usize>,
    primary_unavailable_leaf: Option<usize>,
    primary_emitted: bool,
    primary_initialized: bool,
    primary_ready: bool,
    primary_node: usize,
    primary_side: Option<Side>,
    primary_search: usize,
    primary_candidate: Option<usize>,
    primary_parent: Option<String>,
    witness_plan: usize,
    witness_node: usize,
    witness_step: usize,
    witness_side: usize,
}
impl DecisionCursor {
    fn new(phase: &'static str) -> Self {
        Self::with_mode(phase, false)
    }
    fn with_mode(phase: &'static str, paper_mode: bool) -> Self {
        fixed_work(1);
        let result = Decision {
            phase,
            progress: vec![],
            evaluated_through_ms: 0,
            checkpoints: Default::default(),
            leaves: vec![],
            candidate: None,
            reasons: vec![],
            repeated_waits: 0,
            witnesses: Vec::new(),
            more_evidence: false,
        };
        Self {
            publication: result.clone(),
            result,
            paper_mode,
            witness_shapes: Vec::new(),
            shape: 0,
            stage: 0,
            index: 0,
            unchanged: true,
            primary_leaf: None,
            primary_unavailable_leaf: None,
            primary_emitted: false,
            primary_initialized: false,
            primary_ready: false,
            primary_node: 0,
            primary_side: None,
            primary_search: 0,
            primary_candidate: None,
            primary_parent: None,
            witness_plan: 0,
            witness_node: 0,
            witness_step: 0,
            witness_side: 0,
        }
    }
    fn reason(&mut self, reason: RuleError, old: &Decision) {
        fixed_work(1);
        self.unchanged &= old.reasons.get(self.result.reasons.len()) == Some(&reason);
        vector_growth(&self.publication.reasons);
        self.publication.reasons.push(reason.clone());
        vector_growth(&self.result.reasons);
        self.result.reasons.push(reason);
    }
}
#[derive(Clone)]
struct ConditionNode {
    steps: Vec<(Predicate, String)>,
    path: String,
    during: Interval,
}
impl ConditionNode {
    fn new(condition: &Predicate, path: String, during: Interval) -> Self {
        fn compile(c: &Predicate, path: &str, out: &mut Vec<(Predicate, String)>) {
            let placeholder = || Predicate::CheckpointReached {
                checkpoint: String::new(),
            };
            let shallow = match c {
                Predicate::All { conditions } | Predicate::Any { conditions } => {
                    for (i, child) in conditions.iter().enumerate() {
                        compile(child, &format!("{path}.{i}"), out);
                    }
                    let children = (0..conditions.len()).map(|_| placeholder()).collect();
                    if matches!(c, Predicate::All { .. }) {
                        Predicate::All {
                            conditions: children,
                        }
                    } else {
                        Predicate::Any {
                            conditions: children,
                        }
                    }
                }
                Predicate::HeldFor {
                    condition,
                    duration_seconds,
                } => {
                    compile(condition, &format!("{path}.condition"), out);
                    Predicate::HeldFor {
                        condition: Box::new(placeholder()),
                        duration_seconds: *duration_seconds,
                    }
                }
                Predicate::ConfirmedUpdates {
                    condition,
                    count,
                    count_input,
                } => {
                    compile(condition, &format!("{path}.condition"), out);
                    Predicate::ConfirmedUpdates {
                        condition: Box::new(placeholder()),
                        count: *count,
                        count_input: count_input.clone(),
                    }
                }
                _ => c.clone(),
            };
            // Parent evaluation reads cached children; keep only their arity here.
            out.push((shallow, path.to_owned()));
        }
        let mut steps = Vec::new();
        compile(condition, &path, &mut steps);
        Self {
            steps,
            path,
            during,
        }
    }
}
struct ConditionPlan {
    checkpoint: Option<CheckpointSpec>,
    selector: Option<Selector>,
    nodes: Vec<ConditionNode>,
}
#[derive(Default)]
struct ConditionCursor {
    readiness_raw: usize,
    readiness_bad: bool,
    readiness_done: bool,
    plan: usize,
    side: usize,
    node: usize,
    sides: Option<Vec<Side>>,
    step: usize,
    child: usize,
    aggregate: Option<(Truth, bool)>,
    checkpoint: Option<CheckpointSnapshot>,
    observation: usize,
}
fn condition_plans(strategy: &ValidatedStrategy) -> Vec<ConditionPlan> {
    fn options<'a>(
        o: &'a OptionSpec,
        parent: Interval,
        ancestors: &mut Vec<(&'a OptionSpec, Interval)>,
        out: &mut Vec<ConditionPlan>,
    ) {
        let during = Interval {
            start_seconds: parent.start_seconds.max(o.during.start_seconds),
            end_seconds: parent.end_seconds.min(o.during.end_seconds),
        };
        ancestors.push((o, during));
        if let Some(children) = &o.options {
            for child in children {
                options(child, during, ancestors, out);
            }
        } else {
            let nodes = ancestors
                .iter()
                .map(|(node, during)| {
                    ConditionNode::new(&node.when, format!("option.{}.{}", o.id, node.id), *during)
                })
                .collect();
            out.push(ConditionPlan {
                checkpoint: None,
                selector: o.side.clone(),
                nodes,
            });
        }
        ancestors.pop();
    }
    let mut out = Vec::new();
    for &i in &strategy.checkpoint_order {
        let c = &strategy.document.checkpoints[i];
        out.push(ConditionPlan {
            checkpoint: Some(c.clone()),
            selector: c.remember_side.clone(),
            nodes: vec![ConditionNode::new(
                &c.when,
                format!("checkpoint.{}", c.id),
                c.during,
            )],
        });
    }
    for o in &strategy.document.purchase_options {
        options(
            o,
            strategy.document.series.window(),
            &mut Vec::new(),
            &mut out,
        );
    }
    // After every leaf plan: a plan index past the last leaf is an exit.
    for e in &strategy.document.exits {
        out.push(ConditionPlan {
            checkpoint: None,
            selector: Some(Selector::HeldSide),
            nodes: vec![ConditionNode::new(
                &e.when,
                format!("exit.{}", e.id),
                e.during,
            )],
        });
    }
    out
}
#[derive(Default)]
struct GapCursor {
    transaction: usize,
    member: usize,
    series: Option<usize>,
}
struct Pending {
    cleaning: bool,
    rejection: Option<EvidenceError>,
    finished: Option<(Decision, Decision)>,
    finished_paper: Option<PaperDecision>,
    initial_frontier: u64,
    gap_cursor: GapCursor,
    gaps_ready: bool,
    batch: AdvanceBatch,
    phase: &'static str,
    validation_cursor: usize,
    staging_cursor: usize,
    transaction_cursor: usize,
    cell_cursor: Option<usize>,
    clock_due: bool,
    coverage_ready: bool,
    coverage_cursor: CoverageCursor,
    validation_member: usize,
    registration: RegistrationCursor,
    apply_member: usize,
    transfer_cursor: usize,
    compute_event: Option<ComputeEvent>,
    compute_cursor: usize,
    final_evaluated: bool,
    checking_action: bool,
    action_ready: bool,
    probe_window_edge: bool,
    initial_admission: Admission,
    action_spent: std::collections::BTreeMap<u32, u64>,
    conditions: Option<ConditionCursor>,
    output: Option<DecisionCursor>,
    output_objective: Option<ObjectiveView>,
    discarding_output: bool,
    binding_lookup: usize,
    member_bindings: std::collections::BTreeMap<u32, u8>,
    applying_bindings: std::collections::BTreeMap<u32, u8>,
    entered_markets: u128,
    catalog_context: Option<RunContext>,
    catalog_raw: Option<Vec<RawState>>,
    reserved_series: Vec<Series>,
    allocation: AllocationCursor,
}
impl Pending {
    fn discard_resources_step(&mut self) -> bool {
        fixed_work(1);
        if let Some(transaction) = self.batch.transactions.last_mut() {
            if let Some(EvidenceChange::RegisterMarket { bindings, .. }) =
                transaction.changes.last_mut()
                && bindings.pop().is_some()
            {
            } else if transaction.changes.pop().is_none() {
                self.batch.transactions.pop();
            }
        } else if self.batch.coverage.pop().is_some()
            || self
                .catalog_context
                .as_mut()
                .is_some_and(|c| c.markets.pop().is_some() || c.bindings.pop().is_some())
            || self.catalog_raw.as_mut().is_some_and(|r| r.pop().is_some())
            || self.reserved_series.pop().is_some()
        {
        } else if !self.action_spent.is_empty() {
            tree_work(self.action_spent.len(), true);
            self.action_spent.pop_first();
        } else if !self.member_bindings.is_empty() {
            tree_work(self.member_bindings.len(), true);
            self.member_bindings.pop_first();
        } else if !self.applying_bindings.is_empty() {
            tree_work(self.applying_bindings.len(), true);
            self.applying_bindings.pop_first();
        } else if self.allocation.candidate.take().is_some() {
        } else {
            return true;
        }
        #[cfg(test)]
        CLEANUP_PROBES.with(|n| n.set(n.get() + 1));
        false
    }
}
// Owned heap capacity only; inline storage is charged by its owning container.
trait HeapBytes {
    fn heap_bytes(&self) -> usize;
}
fn sum_bytes(values: impl IntoIterator<Item = usize>) -> usize {
    values
        .into_iter()
        .try_fold(0usize, usize::checked_add)
        .unwrap_or(usize::MAX)
}
fn capacity_bytes<T>(capacity: usize) -> usize {
    capacity
        .checked_mul(std::mem::size_of::<T>())
        .filter(|bytes| *bytes <= RESERVE)
        .unwrap_or(RESERVE + 1)
}
// Rust B-trees have at least five keys per non-root node, up to eleven keys,
// and at most twelve edges. Charge every node as an internal node, including
// the root retained after removing the final entry (Rust 1.100.0).
fn tree_bytes<K, V>(entries: usize) -> usize {
    let nodes = entries.saturating_sub(1) / 5 + 1;
    nodes
        .checked_mul(sum_bytes([
            128,
            capacity_bytes::<K>(11),
            capacity_bytes::<V>(11),
        ]))
        .filter(|bytes| *bytes <= RESERVE)
        .unwrap_or(RESERVE + 1)
}
impl HeapBytes for RuleWitness {
    fn heap_bytes(&self) -> usize {
        fixed_work(18);
        sum_bytes([
            self.path.heap_bytes(),
            self.parent_path.heap_bytes(),
            self.root_path.heap_bytes(),
            self.option_id.heap_bytes(),
            self.checkpoint_id.heap_bytes(),
            self.interval_start_seconds.heap_bytes(),
            self.interval_end_seconds.heap_bytes(),
            self.blocked_by_checkpoint.heap_bytes(),
            self.left_reference.heap_bytes(),
            self.right_reference.heap_bytes(),
            self.observed.heap_bytes(),
            self.required.heap_bytes(),
            self.value_transaction.heap_bytes(),
            self.observation_number.heap_bytes(),
            self.right_value_transaction.heap_bytes(),
            self.right_observation_number.heap_bytes(),
            self.evaluated_at_ms.heap_bytes(),
            self.transaction.heap_bytes(),
        ])
    }
}
impl HeapBytes for String {
    fn heap_bytes(&self) -> usize {
        self.capacity()
    }
}
impl<T: HeapBytes> HeapBytes for Vec<T> {
    fn heap_bytes(&self) -> usize {
        sum_bytes(
            std::iter::once(capacity_bytes::<T>(self.capacity()))
                .chain(self.iter().map(HeapBytes::heap_bytes)),
        )
    }
}
impl<T: HeapBytes> HeapBytes for Option<T> {
    fn heap_bytes(&self) -> usize {
        self.as_ref().map_or(0, HeapBytes::heap_bytes)
    }
}
impl<T: HeapBytes> HeapBytes for Box<T> {
    fn heap_bytes(&self) -> usize {
        sum_bytes([std::mem::size_of::<T>(), (**self).heap_bytes()])
    }
}
impl<A: HeapBytes, B: HeapBytes> HeapBytes for (A, B) {
    fn heap_bytes(&self) -> usize {
        sum_bytes([self.0.heap_bytes(), self.1.heap_bytes()])
    }
}
impl<K: HeapBytes, V: HeapBytes> HeapBytes for std::collections::BTreeMap<K, V> {
    fn heap_bytes(&self) -> usize {
        sum_bytes(
            std::iter::once(tree_bytes::<K, V>(self.len())).chain(
                self.iter()
                    .map(|(k, v)| sum_bytes([k.heap_bytes(), v.heap_bytes()])),
            ),
        )
    }
}
macro_rules! heap_fields {
    ($ty:ty: $($field:ident),+ $(,)?) => {
        impl HeapBytes for $ty { fn heap_bytes(&self) -> usize { sum_bytes([$(self.$field.heap_bytes()),+]) } }
    };
}
macro_rules! no_heap {
    ($($ty:ty),+) => { $(impl HeapBytes for $ty { fn heap_bytes(&self) -> usize { 0 } })+ };
}
no_heap!(usize, u64, bool, NumericInfo);
heap_fields!(InputSpec: id, source, instrument, field, side);
heap_fields!(MeasurementSpec: id, calculation);
heap_fields!(CheckpointSpec: id, when, remember_side);
heap_fields!(OptionSpec: id, when, options, side);
heap_fields!(ExitSpec: id, when);
heap_fields!(Document: name, inputs, measurements, checkpoints, purchase_options, exits);
heap_fields!(Requirements: startup_ms, per_node_bytes, implicit_buyable_asks);
heap_fields!(ValidatedStrategy: text, document, order, checkpoint_order, numeric_scopes, numeric_info, requirements, explanation, exit_bid);
heap_fields!(LeafNode: id, side);
heap_fields!(LeafPlan: leaf, ancestors, path);
heap_fields!(ConditionNode: steps, path);
heap_fields!(ConditionPlan: checkpoint, selector, nodes);
heap_fields!(MarketDescriptor: series_id, market_id, contract_id);
heap_fields!(BindingDescriptor: input_id, scope);
heap_fields!(RunContext: strategy_version, run_id, go_time, series_id, markets, bindings);
impl HeapBytes for BindingScope {
    fn heap_bytes(&self) -> usize {
        match self {
            Self::Underlying => 0,
            Self::Market { market_id } => market_id.heap_bytes(),
            Self::Contract {
                market_id,
                contract_id,
                ..
            } => sum_bytes([market_id.heap_bytes(), contract_id.heap_bytes()]),
        }
    }
}
impl HeapBytes for ValueSpec {
    fn heap_bytes(&self) -> usize {
        match self {
            Self::Reference { reference } => reference.heap_bytes(),
            Self::Literal { value, .. } => value.heap_bytes(),
        }
    }
}
impl HeapBytes for Calculation {
    fn heap_bytes(&self) -> usize {
        sum_bytes(
            calculation_values(self)
                .into_iter()
                .map(HeapBytes::heap_bytes),
        )
    }
}
impl HeapBytes for Selector {
    fn heap_bytes(&self) -> usize {
        match self {
            Self::CheckpointSide { checkpoint, .. } => checkpoint.heap_bytes(),
            _ => 0,
        }
    }
}
impl HeapBytes for Predicate {
    fn heap_bytes(&self) -> usize {
        match self {
            Self::Compare { left, right, .. }
            | Self::CrossedBelow { left, right }
            | Self::CrossedAbove { left, right } => {
                sum_bytes([left.heap_bytes(), right.heap_bytes()])
            }
            Self::All { conditions } | Self::Any { conditions } => conditions.heap_bytes(),
            Self::HeldFor { condition, .. } => condition.heap_bytes(),
            Self::ConfirmedUpdates {
                condition,
                count_input,
                ..
            } => sum_bytes([condition.heap_bytes(), count_input.heap_bytes()]),
            Self::CheckpointReached { checkpoint } => checkpoint.heap_bytes(),
            Self::AfterCheckpointUpdate {
                checkpoint,
                count_input,
            } => sum_bytes([checkpoint.heap_bytes(), count_input.heap_bytes()]),
        }
    }
}

// Compiler ownership: final steps/nodes/leaves plus one recursive path and the
// borrowed ancestor stack. Vec push growth is at most four slots per item.
fn compilation_bytes(strategy: &ValidatedStrategy) -> usize {
    let states = condition_instances(&strategy.document);
    let base_path = 7 + 64 + 1 + 64; // option.<leaf>.<node>
    let step_path = base_path + 12 * ".condition".len();
    let per_state = sum_bytes([
        4 * std::mem::size_of::<(Predicate, String)>(),
        std::mem::size_of::<Predicate>(), // one child edge/box per non-root
        128,                              // at most two cloned identifier/literal payloads
        step_path,
        2 * base_path, // formatted node path capacity
        std::mem::size_of::<ConditionNode>(),
        std::mem::size_of::<LeafNode>(),
        128, // compiled full purchase-option field path
        128, // leaf id and optional checkpoint-side id
    ]);
    sum_bytes([
        states * per_state,
        capacity_bytes::<ConditionPlan>(1024),
        capacity_bytes::<LeafPlan>(1024),
        strategy.document.checkpoints.heap_bytes(), // retained checkpoint definitions
        12 * 2 * step_path, // temporary paths during recursive condition compilation
        8 * 16 * (std::mem::size_of::<LeafNode>() + 128), // leaf traversal ancestor clones
        capacity_bytes::<(&OptionSpec, Interval)>(8),
    ])
}

/// Owns controlled evidence only. It is never attached to desktop Start/Pause.
pub struct Evaluator {
    metadata_reservation: usize,
    strategy: ValidatedStrategy,
    context: RunContext,
    raw: Vec<RawState>,
    series: Vec<Series>,
    frontier: u64,
    last_transaction: u64,
    market: Option<String>,
    // Catalog indices are stable and admission limits the catalog to 128 markets.
    entered_markets: u128,
    ready_at: Option<u64>,
    checkpoints: std::collections::BTreeMap<String, CheckpointSnapshot>,
    temporal: std::collections::BTreeMap<(String, usize), Temporal>,
    pending: Option<Box<Pending>>,
    stopped: bool,
    failed: bool,
    published: Decision,
    retired: Option<Decision>,
    last_objective: Option<ObjectiveView>,
    last_admission: Admission,
    truths: std::collections::BTreeMap<(String, usize), Truth>,
    continuities: std::collections::BTreeMap<(String, usize), bool>,
    samples: std::collections::BTreeMap<(String, usize), ConditionSample>,
    condition_plans: Vec<ConditionPlan>,
    leaf_plans: Vec<LeafPlan>,
    deadlines_ms: Vec<u64>,
    action_changed: bool,
    wait_for_data_at_open: bool,
    /// Observed paper: every required input was ready at the last evaluation. Rules do not wait
    /// for it (each waits for what it reads); only an automatic live transition does.
    observed_ready: bool,
    #[cfg(test)]
    fail_after_mutation: bool,
    #[cfg(test)]
    yield_each_step: bool,
    #[cfg(test)]
    disable_quiet_skip: bool,
}
impl Evaluator {
    pub fn new(strategy: ValidatedStrategy, context: RunContext) -> Result<Self, RuleError> {
        if context.strategy_version.is_empty()
            || context.run_id.is_empty()
            || context.series_id.is_empty()
            || context.markets.len() > 128
        {
            return Err(rule_error("$.context", "incompatible_market"));
        }
        if sum_bytes([
            context.heap_bytes(),
            strategy.heap_bytes(),
            compilation_bytes(&strategy),
        ]) > RESERVE
        {
            return Err(rule_error("$.context", "resource_limit"));
        }
        let condition_plans = condition_plans(&strategy);
        let mut leaf_plans = Vec::new();
        leaf_plans_fn(&strategy.document.purchase_options, &[], &mut leaf_plans);
        let deadlines_ms = strategy.deadlines();
        let mut evaluator = Self {
            metadata_reservation: 0,
            strategy,
            context,
            raw: Vec::new(),
            series: Vec::new(),
            frontier: 0,
            last_transaction: 0,
            market: None,
            entered_markets: 0,
            ready_at: None,
            checkpoints: Default::default(),
            temporal: Default::default(),
            pending: None,
            stopped: false,
            failed: false,
            published: Decision {
                phase: "Prefill — collecting live data",
                progress: Vec::new(),
                evaluated_through_ms: 0,
                checkpoints: Default::default(),
                leaves: Vec::new(),
                candidate: None,
                reasons: Vec::new(),
                repeated_waits: 0,
                witnesses: Vec::new(),
                more_evidence: false,
            },
            retired: None,
            last_objective: None,
            last_admission: Admission::Allowed,
            truths: Default::default(),
            continuities: Default::default(),
            samples: Default::default(),
            condition_plans,
            leaf_plans,
            deadlines_ms,
            action_changed: true,
            wait_for_data_at_open: false,
            observed_ready: false,
            #[cfg(test)]
            fail_after_mutation: false,
            #[cfg(test)]
            yield_each_step: false,
            #[cfg(test)]
            disable_quiet_skip: false,
        };
        evaluator.metadata_reservation = evaluator.plan_metadata_bytes();
        if sum_bytes([
            evaluator.metadata_reservation,
            evaluator.context.heap_bytes(),
        ]) > RESERVE
        {
            return Err(rule_error("$.context", "resource_limit"));
        }
        // Supplied duplicates/spare capacities are charged above, never copied wholesale.
        let markets = std::mem::take(&mut evaluator.context.markets);
        let bindings = std::mem::take(&mut evaluator.context.bindings);
        for descriptor in markets {
            evaluator
                .register(descriptor, Vec::new())
                .map_err(|_| rule_error("$.context", "incompatible_market"))?;
        }
        for b in bindings {
            evaluator
                .add_binding(b)
                .map_err(|_| rule_error("$.context", "unregistered_binding"))?;
        }
        evaluator
            .allocate_series()
            .map_err(|_| rule_error("$.context", "resource_limit"))?;
        if evaluator
            .strategy
            .requirements
            .startup_ms
            .values()
            .all(|w| *w == 0)
        {
            evaluator.ready_at = Some(0);
        }
        Ok(evaluator)
    }
    fn plan_metadata_bytes(&self) -> usize {
        let mut path_bytes = 0usize;
        let mut states = 0usize;
        let mut scratch = 0usize;
        for plan in &self.condition_plans {
            let sides = if matches!(plan.selector, None | Some(Selector::Fixed { .. })) {
                1
            } else {
                2
            };
            for node in &plan.nodes {
                for (predicate, path) in &node.steps {
                    states += sides;
                    path_bytes = sum_bytes([path_bytes, path.len() * sides]);
                    scratch = scratch.max(sum_bytes([
                        std::mem::size_of::<Predicate>(),
                        predicate.heap_bytes(),
                        path.len(),
                    ]));
                }
            }
        }
        let inputs = &self.strategy.document.inputs;
        let input_id = inputs
            .iter()
            .map(|input| input.id.len())
            .max()
            .unwrap_or(0)
            .max("__buyable_ask_yes".len());
        let checkpoint_count = self.strategy.document.checkpoints.len();
        let checkpoint_keys = self
            .strategy
            .document
            .checkpoints
            .iter()
            .map(|checkpoint| checkpoint.id.len())
            .sum::<usize>();
        let leaves = self.leaf_plans.len();
        let leaf_names = self
            .leaf_plans
            .iter()
            .map(|leaf| leaf.leaf.id.len())
            .sum::<usize>();
        let leaf_id = self
            .leaf_plans
            .iter()
            .map(|leaf| leaf.leaf.id.len())
            .chain(self.strategy.document.exits.iter().map(|e| e.id.len()))
            .max()
            .unwrap_or(0);
        // Vec growth from an arbitrary admitted length can approach twice 128.
        let catalogs = sum_bytes([
            2 * capacity_bytes::<MarketDescriptor>(256),
            2 * 128 * 3 * 128,
            2 * capacity_bytes::<BindingDescriptor>(256),
            2 * capacity_bytes::<RawState>(256),
            4 * 128 * (input_id + 256),
            2 * capacity_bytes::<Series>(256),
            2 * 128 * 128,
            2 * sum_bytes([
                self.context.strategy_version.capacity(),
                self.context.run_id.capacity(),
                self.context.go_time.capacity(),
                self.context.series_id.capacity(),
            ]),
        ]);
        let maps = sum_bytes([
            tree_bytes::<(String, usize), Temporal>(states),
            tree_bytes::<(String, usize), Truth>(states),
            tree_bytes::<(String, usize), bool>(states),
            tree_bytes::<(String, usize), ConditionSample>(states),
            4 * path_bytes,
            2 * tree_bytes::<u32, u8>(128),
        ]);
        let checkpoints = sum_bytes([
            tree_bytes::<String, CheckpointSnapshot>(checkpoint_count),
            checkpoint_keys,
            checkpoint_count * tree_bytes::<u32, u64>(128),
        ]);
        // Latest caller result + publication + two private outputs. Retired output
        // is drained before private output starts; changed objectives drain both first.
        let decision = sum_bytes([
            checkpoints,
            capacity_bytes::<HistoryProgress>(256),
            128 * input_id,
            capacity_bytes::<LeafResult>(2 * leaves.max(4)),
            leaf_names,
            capacity_bytes::<RuleError>(2 * (leaves + 128).max(4)),
            (leaves + 128) * 256,
            128 + leaf_id + std::mem::size_of::<Candidate>(),
            capacity_bytes::<RuleWitness>(32),
            21 * 4096,
            8192,
        ]);
        sum_bytes([
            std::mem::size_of::<Self>(),
            std::mem::size_of::<Pending>(),
            self.strategy.heap_bytes(),
            self.condition_plans.heap_bytes(),
            self.leaf_plans.heap_bytes(),
            catalogs,
            maps,
            checkpoints,
            4 * decision,
            // A non-Boolean step owns H + 5P + 158 bytes at most, where
            // scratch >= size_of::<Predicate>() + H + P; eight slots cover this.
            8 * scratch,
            // Phase-exclusive auxiliary peaks: registration <= 640, numeric <= 336,
            // selection <= 282, plus one 128-byte supplied objective and tiny cursors.
            4096,
            tree_bytes::<u32, u64>(128),
            3 * 128,
        ])
    }
    pub fn allocated_bytes(&self) -> usize {
        RESERVE + self.series.iter().map(series_bytes).sum::<usize>()
    }
    pub(crate) fn fits_another_market(&self, bindings: usize) -> bool {
        self.strategy.fits_catalog(
            self.context.markets.len() + 1,
            self.context.bindings.len() + bindings,
        )
    }
    pub fn snapshot(&self) -> &Decision {
        &self.published
    }
    pub(crate) fn wait_for_data_at_open(&mut self) {
        self.wait_for_data_at_open = true;
    }
    pub(crate) fn all_inputs_ready(&self) -> bool {
        !self.wait_for_data_at_open || self.observed_ready
    }
    pub(crate) fn current_market(&self) -> Option<&str> {
        self.market.as_deref().filter(|id| {
            self.context.markets.iter().any(|market| {
                market.market_id == *id
                    && i128::from(market.open_ms) <= i128::from(self.frontier)
                    && i128::from(self.frontier) < i128::from(market.close_ms)
            })
        })
    }
    /// A replacement evaluator (observed-run rotation) starts its clock at `frontier_ms` instead
    /// of stepping empty cells from zero. Nothing before it is known, so history warms up again.
    pub fn start_at(&mut self, frontier_ms: u64) -> Result<(), EvidenceError> {
        if self.frontier != 0 || self.last_transaction != 0 || self.pending.is_some() {
            return Err(evidence("invalid_transaction"));
        }
        self.frontier = frontier_ms;
        self.published.evaluated_through_ms = frontier_ms;
        if self.ready_at.is_some() {
            self.ready_at = Some(frontier_ms);
        }
        Ok(())
    }
    /// Enters a registered market that is already open, only to watch the exits of a position a
    /// restarted run still holds. Checkpoints and history from before the restart are gone.
    pub(crate) fn adopt(&mut self, market_id: &str) -> Result<(), EvidenceError> {
        let frontier = i128::from(self.frontier);
        let index = self
            .context
            .markets
            .iter()
            .position(|m| {
                m.market_id == market_id
                    && i128::from(m.open_ms) <= frontier
                    && frontier < i128::from(m.close_ms)
            })
            .filter(|_| self.market.is_none() && self.pending.is_none())
            .ok_or_else(|| evidence("incompatible_market"))?;
        self.entered_markets |= 1u128 << index;
        self.market = Some(market_id.into());
        Ok(())
    }
    pub fn begin(&mut self, batch: AdvanceBatch) -> Result<(), EvidenceError> {
        let initial_admission = batch.current_admission.clone();
        self.begin_inner(batch, initial_admission, false)
    }
    pub(crate) fn begin_actionable(
        &mut self,
        batch: AdvanceBatch,
        initial_admission: Admission,
    ) -> Result<(), EvidenceError> {
        self.begin_inner(batch, initial_admission, true)
    }
    fn begin_inner(
        &mut self,
        batch: AdvanceBatch,
        initial_admission: Admission,
        lazy_catalog: bool,
    ) -> Result<(), EvidenceError> {
        if self.failed {
            return Err(evidence("internal_evaluation_failure"));
        }
        if self.stopped {
            return Err(evidence("stopped"));
        }
        if self.pending.is_some() {
            return Err(evidence("busy"));
        }
        if batch.transactions.len() > 4096
            || batch
                .ingress_bytes()?
                .checked_add(self.metadata_reservation)
                .is_none_or(|bytes| bytes > RESERVE)
        {
            return Err(evidence("resource_limit"));
        }
        self.published.candidate = None;
        self.pending = Some(Box::new(Pending {
            cleaning: false,
            rejection: None,
            finished: None,
            finished_paper: None,
            initial_frontier: self.frontier,
            gap_cursor: GapCursor::default(),
            gaps_ready: false,
            batch,
            phase: "validating",
            validation_cursor: 0,
            staging_cursor: 0,
            transaction_cursor: 0,
            cell_cursor: None,
            clock_due: false,
            coverage_ready: false,
            coverage_cursor: CoverageCursor::default(),
            validation_member: 0,
            registration: RegistrationCursor::default(),
            apply_member: 0,
            transfer_cursor: 0,
            compute_event: None,
            compute_cursor: 0,
            final_evaluated: false,
            checking_action: false,
            action_ready: false,
            probe_window_edge: false,
            initial_admission,
            action_spent: Default::default(),
            conditions: None,
            output: None,
            output_objective: None,
            discarding_output: false,
            binding_lookup: 0,
            member_bindings: Default::default(),
            applying_bindings: Default::default(),
            entered_markets: self.entered_markets,
            catalog_context: (!lazy_catalog).then(|| self.context.clone()),
            catalog_raw: (!lazy_catalog).then(|| self.raw.clone()),
            reserved_series: Vec::new(),
            allocation: AllocationCursor::default(),
        }));
        Ok(())
    }
    pub fn process_slice(
        &mut self,
        control: SliceControl,
        objective: Option<ObjectiveView>,
    ) -> SliceResult {
        self.process(control, objective, false)
    }
    /// Yield the first actionable intermediate instant before continuing this same batch. The
    /// caller applies its purchase outcome and supplies the resulting objective on resumption.
    pub fn process_slice_until_actionable(
        &mut self,
        control: SliceControl,
        objective: Option<ObjectiveView>,
    ) -> SliceResult {
        self.process(control, objective, true)
    }
    /// Paper-run fast path: evaluates the batch without building witness text or a duplicate
    /// publication `Decision`. Full `Decision` is materialized on demand via `materialize_decision`
    /// only when `shape` changes or evidence is recorded.
    pub(crate) fn process_paper(
        &mut self,
        objective: Option<&ObjectiveView>,
        yield_actions: bool,
    ) -> PaperSliceResult {
        #[cfg(test)]
        let _work_probe = SliceWorkProbe(processing_entries());
        fixed_work(1);
        if self.failed {
            return PaperSliceResult::Failed {
                code: "internal_evaluation_failure",
            };
        }
        if self.stopped {
            self.published.candidate = None;
            return PaperSliceResult::Stopped;
        }
        let objective = objective.filter(|view| view.market_id.capacity() <= 128);
        let Some(mut pending) = self.pending.take() else {
            return PaperSliceResult::Rejected(evidence("no_pending_batch"));
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.slice(&mut pending, objective, yield_actions, true)
        }));
        match result {
            Ok(Ok(Some(SliceDone::Paper(d)))) => {
                self.published.phase = d.phase;
                self.published.evaluated_through_ms = d.evaluated_through_ms;
                self.published.candidate = None;
                let complete = pending.cleaning;
                if !complete {
                    self.pending = Some(pending);
                }
                #[cfg(debug_assertions)]
                {
                    let full = self.materialize_decision(d.phase, objective, d.intermediate);
                    assert_eq!(d.phase, full.phase);
                    assert_eq!(d.evaluated_through_ms, full.evaluated_through_ms);
                    assert_eq!(d.leaves, full.leaves);
                    assert_eq!(d.candidate, full.candidate);
                    if let Some(market) = self.market.as_deref() {
                        assert_eq!(d.shape, crate::paper::shape(market, &full));
                    }
                }
                if complete {
                    PaperSliceResult::Complete(d)
                } else {
                    PaperSliceResult::Actionable(d)
                }
            }
            Ok(Ok(Some(SliceDone::Full(..)))) => unreachable!(),
            Ok(Ok(None)) => {
                let phase = pending.phase;
                self.pending = Some(pending);
                PaperSliceResult::Pending {
                    phase,
                    evaluated_through_ms: self.frontier,
                }
            }
            Ok(Err(e)) if pending.phase != "evaluating" => {
                if pending.cleaning {
                    PaperSliceResult::Rejected(e)
                } else {
                    pending.cleaning = true;
                    pending.rejection = Some(e);
                    let phase = pending.phase;
                    self.pending = Some(pending);
                    PaperSliceResult::Pending {
                        phase,
                        evaluated_through_ms: self.frontier,
                    }
                }
            }
            _ => {
                self.pending = Some(pending);
                self.failed = true;
                self.published.candidate = None;
                PaperSliceResult::Failed {
                    code: "internal_evaluation_failure",
                }
            }
        }
    }
    /// Builds the full `Decision` (including all witness strings and checkpoints) from the current
    /// evaluator state when `paper::Run::input` needs to persist evidence.
    pub(crate) fn materialize_decision(
        &mut self,
        phase: &'static str,
        objective: Option<&ObjectiveView>,
        intermediate: bool,
    ) -> Decision {
        let admission = if intermediate {
            self.pending.as_ref().map_or_else(
                || self.last_admission.clone(),
                |p| p.initial_admission.clone(),
            )
        } else {
            self.last_admission.clone()
        };
        let mut out = DecisionCursor::new(phase);
        while !self.decision_step(&mut out, objective, &admission) {}
        out.result
    }
    fn process(
        &mut self,
        control: SliceControl,
        objective: Option<ObjectiveView>,
        yield_actions: bool,
    ) -> SliceResult {
        #[cfg(test)]
        let _work_probe = SliceWorkProbe(processing_entries());
        fixed_work(1);
        if self.failed {
            return SliceResult::Failed {
                code: "internal_evaluation_failure",
            };
        }
        if self.stopped || control == SliceControl::Stop {
            self.stopped = true;
            // Retain cancelled ownership until evaluator destruction: Stop must not
            // synchronously destroy every member of a large admitted packet.
            self.published.candidate = None;
            return SliceResult::Stopped;
        }
        let objective = objective.filter(|view| view.market_id.capacity() <= 128);
        let Some(mut pending) = self.pending.take() else {
            return SliceResult::Rejected(evidence("no_pending_batch"));
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.slice(&mut pending, objective.as_ref(), yield_actions, false)
        }));
        match result {
            Ok(Ok(Some(SliceDone::Full(pair)))) => {
                let (d, publication) = *pair;
                self.retired = Some(std::mem::replace(&mut self.published, publication));
                if pending.cleaning {
                    SliceResult::Complete(d)
                } else {
                    self.pending = Some(pending);
                    SliceResult::Actionable(d)
                }
            }
            Ok(Ok(Some(SliceDone::Paper(..)))) => unreachable!(),
            Ok(Ok(None)) => {
                let phase = pending.phase;
                self.pending = Some(pending);
                SliceResult::Pending {
                    phase,
                    evaluated_through_ms: self.frontier,
                }
            }
            Ok(Err(e)) if pending.phase != "evaluating" => {
                if pending.cleaning {
                    SliceResult::Rejected(e)
                } else {
                    pending.cleaning = true;
                    pending.rejection = Some(e);
                    let phase = pending.phase;
                    self.pending = Some(pending);
                    SliceResult::Pending {
                        phase,
                        evaluated_through_ms: self.frontier,
                    }
                }
            }
            _ => {
                self.pending = Some(pending);
                self.failed = true;
                self.published.candidate = None;
                SliceResult::Failed {
                    code: "internal_evaluation_failure",
                }
            }
        }
    }
    fn slice(
        &mut self,
        p: &mut Pending,
        objective: Option<&ObjectiveView>,
        yield_actions: bool,
        paper_mode: bool,
    ) -> Result<Option<SliceDone>, EvidenceError> {
        fixed_work(1);
        if let Some(view) = objective
            && self.last_objective.as_ref() != Some(view)
            && self.objective_valid(view)
        {
            // Trusted fills remain binding even if pending evidence is later rejected.
            self.last_objective = Some(view.clone());
            // A position just opened or changed: its exits need the next millisecond.
            self.action_changed |= self.strategy.exit_bid.is_some();
            return Ok(None);
        }
        // Reserve the wrapper, objective-retention prologue and final publication
        // separately from loop dispatch and entry/library work.
        let mut budget = 4096usize - 64;
        #[cfg(test)]
        let mut steps = 0;
        // One dispatch and its bounded scalar/helper control use at most 64
        // record primitives; entry/library work reserves the separate task bound.
        while budget >= 64 {
            fixed_work(1);
            #[cfg(test)]
            if self.yield_each_step {
                if steps > 0 {
                    return Ok(None);
                }
                steps += 1;
            }
            budget -= 64;
            if let Some(retired) = &mut self.retired {
                if budget < 512 {
                    return Ok(None);
                }
                budget -= 512;
                if retired.discard_step() {
                    self.retired = None;
                }
                continue;
            }
            if p.cleaning
                && (p.finished.is_some() || p.finished_paper.is_some())
                && (p.discarding_output || p.output_objective.as_ref() != objective)
            {
                p.discarding_output = true;
                if budget < 512 {
                    return Ok(None);
                }
                budget -= 512;
                if let Some((result, publication)) = p.finished.as_mut() {
                    if result.discard_step() && publication.discard_step() {
                        p.finished = None;
                        p.cleaning = false;
                        p.final_evaluated = true;
                        p.discarding_output = false;
                    }
                } else {
                    p.finished_paper = None;
                    p.cleaning = false;
                    p.final_evaluated = true;
                    p.discarding_output = false;
                }
                continue;
            }
            if p.cleaning {
                if budget < 256 {
                    return Ok(None);
                }
                budget -= 256;
                if !p.discard_resources_step() {
                    continue;
                }
                if let Some(error) = p.rejection.take() {
                    return Err(error);
                }
                if let Some(paper) = p.finished_paper.take() {
                    return Ok(Some(SliceDone::Paper(paper)));
                }
                return Ok(p
                    .finished
                    .take()
                    .map(|pair| SliceDone::Full(Box::new(pair))));
            }
            if p.phase == "validating" {
                if p.batch.target_ms < self.frontier
                    || p.batch.target_ms > p.batch.received_through_ms
                {
                    return Err(evidence("invalid_time"));
                }
                if let Some(t) = p.batch.transactions.get(p.validation_cursor) {
                    let previous = p
                        .validation_cursor
                        .checked_sub(1)
                        .map(|i| &p.batch.transactions[i]);
                    if t.at_ms < self.frontier
                        || t.at_ms > p.batch.target_ms
                        || t.number <= previous.map_or(self.last_transaction, |x| x.number)
                        || previous.is_some_and(|x| x.at_ms > t.at_ms)
                    {
                        return Err(evidence("invalid_transaction"));
                    }
                    if let Some(c) = t.changes.get(p.validation_member) {
                        if let EvidenceChange::RegisterMarket {
                            descriptor,
                            bindings,
                        } = c
                        {
                            // A binding admission scans at most 128 raw and market entries
                            // and 32 declared inputs; never clone an entire registration.
                            if budget < 1024 {
                                return Ok(None);
                            }
                            budget -= 1024;
                            let catalog_context = p
                                .catalog_context
                                .get_or_insert_with(|| self.context.clone());
                            let catalog_raw = p.catalog_raw.get_or_insert_with(|| self.raw.clone());
                            if !p.registration.step(
                                &self.strategy,
                                catalog_context,
                                catalog_raw,
                                descriptor,
                                bindings,
                            )? {
                                continue;
                            }
                        }
                        if let Some(id) = change_binding(c) {
                            let raw = p.catalog_raw.as_deref().unwrap_or(&self.raw);
                            let r = raw
                                .get(p.binding_lookup)
                                .ok_or_else(|| evidence("unregistered_binding"))?;
                            #[cfg(test)]
                            CATALOG_PROBES.with(|n| n.set(n.get() + 1));
                            if r.descriptor.binding_id != id {
                                p.binding_lookup += 1;
                                continue;
                            }
                            if budget < 256 {
                                return Ok(None);
                            }
                            budget -= 256;
                            tree_work(p.member_bindings.len(), true);
                            let kind = member_kind(c);
                            let members = p.member_bindings.entry(id).or_default();
                            if *members & kind != 0
                                || (*members | kind) & VALUE_MEMBERS == VALUE_MEMBERS
                                || (*members != 0 && kind == GAP_MEMBER)
                                || (*members & GAP_MEMBER != 0)
                            {
                                return Err(evidence("unregistered_binding"));
                            }
                            *members |= kind;
                        }
                        if let EvidenceChange::Gap {
                            start_ms, end_ms, ..
                        } = c
                            && (start_ms >= end_ms || *end_ms > p.batch.received_through_ms)
                        {
                            return Err(evidence("invalid_coverage"));
                        }
                        if matches!(c, EvidenceChange::MarketBoundary { .. }) {
                            if budget < 128 {
                                return Ok(None);
                            }
                            budget -= 128;
                        }
                        if let EvidenceChange::MarketBoundary { market_id } = c {
                            let ctx = p.catalog_context.as_ref().unwrap_or(&self.context);
                            let index = ctx
                                .markets
                                .iter()
                                .inspect(inspect_entry)
                                .position(|m| {
                                    m.market_id == *market_id
                                        && i128::from(m.open_ms) == i128::from(t.at_ms)
                                })
                                .ok_or_else(|| evidence("incompatible_market"))?;
                            let bit = 1u128 << index;
                            if p.entered_markets & bit != 0 {
                                return Err(evidence("incompatible_market"));
                            }
                            p.entered_markets |= bit;
                        }
                        p.validation_member += 1;
                        p.binding_lookup = 0;
                        continue;
                    }
                    if !p.member_bindings.is_empty() {
                        if budget < 256 {
                            return Ok(None);
                        }
                        budget -= 256;
                        tree_work(p.member_bindings.len(), true);
                        p.member_bindings.pop_first();
                        inspect_entry(&());
                        continue;
                    }
                    p.validation_member = 0;
                    p.validation_cursor += 1;
                    continue;
                }
                p.phase = "staging";
                continue;
            }
            if p.phase == "staging" {
                if let Some(c) = p.batch.coverage.get(p.staging_cursor) {
                    if c.start_ms >= c.end_ms || c.end_ms > p.batch.received_through_ms {
                        return Err(evidence("invalid_coverage"));
                    }
                    let raw = p.catalog_raw.as_deref().unwrap_or(&self.raw);
                    let r = raw
                        .get(p.binding_lookup)
                        .ok_or_else(|| evidence("invalid_coverage"))?;
                    #[cfg(test)]
                    CATALOG_PROBES.with(|n| n.set(n.get() + 1));
                    if r.descriptor.binding_id != c.binding_id {
                        p.binding_lookup += 1;
                        continue;
                    }
                    p.binding_lookup = 0;
                    p.staging_cursor += 1;
                    continue;
                }
                if budget < 512 {
                    return Ok(None);
                }
                budget -= 512;
                let ctx = p.catalog_context.as_ref().unwrap_or(&self.context);
                if !p
                    .allocation
                    .step(&self.strategy, ctx, &self.series, &mut p.reserved_series)?
                {
                    continue;
                }
                p.phase = "evaluating";
                return Ok(None);
            }
            if !p.gaps_ready {
                let cursor = &mut p.gap_cursor;
                if let Some(t) = p.batch.transactions.get(cursor.transaction) {
                    if let Some(change) = t.changes.get(cursor.member) {
                        if let EvidenceChange::Gap {
                            binding_id,
                            start_ms,
                            end_ms,
                            ..
                        } = change
                            && (*start_ms == self.frontier
                                || (self.frontier == p.initial_frontier
                                    && *start_ms < self.frontier))
                        {
                            if budget < 1024 {
                                return Ok(None);
                            }
                            budget -= 1024;
                            if let Some(index) = cursor.series {
                                if index < self.series.len() {
                                    self.invalidate_series(*binding_id, *start_ms, *end_ms, index);
                                    cursor.series = Some(index + 1);
                                    continue;
                                }
                            } else {
                                let Some(raw) = self
                                    .raw
                                    .iter_mut()
                                    .inspect(inspect_entry)
                                    .find(|r| r.descriptor.binding_id == *binding_id)
                                else {
                                    cursor.member += 1;
                                    continue;
                                };
                                raw.covered_cells = 0;
                                raw.covered_previous = false;
                                raw.value = None;
                                raw.valid_until = 0;
                                raw.bad_cell = true;
                                cursor.series = Some(0);
                                continue;
                            }
                        }
                        cursor.member += 1;
                        cursor.series = None;
                    } else {
                        cursor.transaction += 1;
                        cursor.member = 0;
                    }
                    continue;
                }
                p.gaps_ready = true;
                continue;
            }
            if p.probe_window_edge {
                if budget < 256 {
                    return Ok(None);
                }
                budget -= 256;
                // Every interval edge is an integer second after this market's opening.
                p.checking_action = self
                    .context
                    .markets
                    .iter()
                    .inspect(inspect_entry)
                    .find(|m| Some(m.market_id.as_str()) == self.market.as_deref())
                    .is_some_and(|m| (self.frontier as i128 - i128::from(m.open_ms)) % 1000 == 0);
                p.probe_window_edge = false;
                continue;
            }
            if p.checking_action {
                if p.output.is_none() {
                    p.output_objective = objective.cloned();
                    p.output = Some(DecisionCursor::with_mode("Active", paper_mode));
                }
                if p.action_ready {
                    if budget < 512 {
                        return Ok(None);
                    }
                    let out = p.output.take().unwrap();
                    if let Some(candidate) = &out.result.candidate {
                        tree_work(p.action_spent.len(), true);
                        p.action_spent
                            .insert(candidate.ask.binding_id, candidate.ask.observation_number);
                    }
                    p.checking_action = false;
                    p.action_ready = false;
                    if out.paper_mode {
                        return Ok(Some(SliceDone::Paper(PaperDecision {
                            phase: out.result.phase,
                            evaluated_through_ms: out.result.evaluated_through_ms,
                            leaves: out.result.leaves,
                            candidate: out.result.candidate,
                            shape: out.shape,
                            intermediate: true,
                        })));
                    }
                    return Ok(Some(SliceDone::Full(Box::new((
                        out.result,
                        out.publication,
                    )))));
                }
                let out = p.output.as_mut().unwrap();
                if out.stage == 1
                    && let Some(candidate) = &out.result.candidate
                {
                    tree_work(p.action_spent.len(), false);
                    if p.action_spent
                        .get(&candidate.ask.binding_id)
                        .is_some_and(|number| *number >= candidate.ask.observation_number)
                    {
                        out.result.candidate = None;
                    }
                }
                if p.discarding_output || out.stage > 0 && out.result.candidate.is_none() {
                    p.discarding_output = true;
                    if budget < 512 {
                        return Ok(None);
                    }
                    budget -= 512;
                    if out.result.discard_step() && out.publication.discard_step() {
                        p.output = None;
                        p.discarding_output = false;
                        p.checking_action = false;
                    }
                    continue;
                }
                if budget < 3968 {
                    return Ok(None);
                }
                budget -= 3968;
                let done = if out.paper_mode {
                    self.decision_step_paper(out, objective, &p.initial_admission)
                } else {
                    self.decision_step(out, objective, &p.initial_admission)
                };
                if done {
                    p.action_ready = true;
                    return Ok(None);
                }
                continue;
            }
            if let Some(event) = p.compute_event {
                if p.compute_cursor < self.series.len() {
                    if budget < 2048 {
                        return Ok(None);
                    }
                    budget -= 2048;
                    self.compute_node(p.compute_cursor, &p.batch);
                    p.compute_cursor += 1;
                    continue;
                }
                if p.conditions.is_none() {
                    if budget < 256 {
                        return Ok(None);
                    }
                    self.finish_compute();
                    p.conditions = Some(ConditionCursor::default());
                    return Ok(None);
                }
                if budget < 3968 {
                    return Ok(None);
                }
                budget -= 3968;
                let transaction = match event {
                    ComputeEvent::Transaction(n) => Some(&p.batch.transactions[n]),
                    _ => None,
                };
                if !self.evaluate_step(
                    p.conditions.as_mut().unwrap(),
                    transaction,
                    objective,
                    &p.batch,
                ) {
                    continue;
                }
                p.conditions = None;
                p.final_evaluated |= matches!(event, ComputeEvent::Final);
                p.compute_event = None;
                p.compute_cursor = 0;
                let may_act = yield_actions
                    && self.frontier < p.batch.target_ms
                    && self.market.is_some()
                    && objective
                        .as_ref()
                        .is_some_and(|o| o.safeguards.allowed || o.position.is_some());
                p.checking_action = may_act
                    && (self.action_changed || matches!(event, ComputeEvent::Transaction(_)));
                p.probe_window_edge = may_act && !p.checking_action;
                self.action_changed = false;
                return Ok(None);
            }
            if p.clock_due {
                p.clock_due = false;
                if !p
                    .batch
                    .transactions
                    .get(p.transaction_cursor)
                    .is_some_and(|t| t.at_ms == self.frontier)
                {
                    p.compute_event = Some(ComputeEvent::Clock);
                    continue;
                }
            }
            let next = p.batch.transactions.get(p.transaction_cursor);
            if next.is_some_and(|t| t.at_ms == self.frontier) {
                let t = &p.batch.transactions[p.transaction_cursor];
                if let Some(change) = t.changes.get(p.apply_member) {
                    if budget < 1024 {
                        return Ok(None);
                    }
                    budget -= 1024;
                    if let EvidenceChange::RegisterMarket {
                        descriptor,
                        bindings,
                    } = change
                    {
                        if !p.registration.step(
                            &self.strategy,
                            &mut self.context,
                            &mut self.raw,
                            descriptor,
                            bindings,
                        )? {
                            continue;
                        }
                    } else if !matches!(change, EvidenceChange::Gap { .. }) {
                        if matches!(change, EvidenceChange::MarketBoundary { .. })
                            && (self.wait_for_data_at_open
                                || self.ready_at.is_some_and(|ready| ready < self.frontier))
                        {
                            tree_work(self.checkpoints.len(), true);
                            if let Some((_, checkpoint)) = self.checkpoints.pop_first() {
                                tree_clone_work(checkpoint.observations.len());
                                continue;
                            }
                            tree_work(self.temporal.len(), true);
                            if self.temporal.pop_first().is_some() {
                                continue;
                            }
                            tree_work(self.truths.len(), true);
                            if self.truths.pop_first().is_some() {
                                continue;
                            }
                            tree_work(self.continuities.len(), true);
                            if self.continuities.pop_first().is_some() {
                                continue;
                            }
                            tree_work(self.samples.len(), true);
                            if self.samples.pop_first().is_some() {
                                continue;
                            }
                        }
                        self.apply(change, t.number)?;
                        if let Some(id) = change_binding(change) {
                            tree_work(p.applying_bindings.len(), true);
                            let mask = p.applying_bindings.entry(id).or_default();
                            *mask |= member_kind(change);
                            if matches!(change, EvidenceChange::Validity { valid_until_ms, reason, .. }
                                if reason.is_some() || *valid_until_ms <= t.at_ms)
                            {
                                *mask |= INVALID_PAIRED_VALIDITY;
                            }
                        }
                    }
                    p.apply_member += 1;
                    continue;
                }
                if !p.applying_bindings.is_empty() {
                    if budget < 512 {
                        return Ok(None);
                    }
                    budget -= 512;
                    tree_work(p.applying_bindings.len(), true);
                    let (id, mask) = p.applying_bindings.pop_first().unwrap();
                    if mask & VALUE_MEMBERS != 0 && mask & INVALID_PAIRED_VALIDITY != 0 {
                        let raw = self
                            .raw
                            .iter_mut()
                            .inspect(inspect_entry)
                            .find(|r| r.descriptor.binding_id == id)
                            .ok_or_else(|| evidence("unregistered_binding"))?;
                        raw.value = None;
                        raw.bad_cell = true;
                    }
                    continue;
                }
                if let Some(series) = p.reserved_series.get(p.transfer_cursor) {
                    if budget < 512 {
                        return Ok(None);
                    }
                    budget -= 512;
                    if series.market.as_deref().is_none_or(|market| {
                        self.context
                            .markets
                            .iter()
                            .inspect(inspect_entry)
                            .any(|m| m.market_id == market)
                    }) {
                        vector_growth(&self.series);
                        vector_copy_work(p.reserved_series.len() - p.transfer_cursor - 1);
                        self.series
                            .push(p.reserved_series.remove(p.transfer_cursor));
                    } else {
                        p.transfer_cursor += 1;
                    }
                    continue;
                }
                self.last_transaction = t.number;
                p.apply_member = 0;
                p.transfer_cursor = 0;
                p.compute_event = Some(ComputeEvent::Transaction(p.transaction_cursor));
                p.transaction_cursor += 1;
                continue;
            }
            if self.frontier == p.batch.target_ms {
                if p.batch.transactions.is_empty()
                    && self.published.evaluated_through_ms == self.frontier
                    && !p.final_evaluated
                {
                    p.compute_event = Some(ComputeEvent::Final);
                    continue;
                }
                if p.output.is_some()
                    && (p.discarding_output || p.output_objective.as_ref() != objective)
                {
                    p.discarding_output = true;
                    if budget < 512 {
                        return Ok(None);
                    }
                    budget -= 512;
                    let output = p.output.as_mut().unwrap();
                    if output.result.discard_step() && output.publication.discard_step() {
                        p.output = None;
                        p.discarding_output = false;
                    }
                    continue;
                }
                if p.output.is_none() {
                    p.output_objective = objective.cloned();
                    let phase = if self.market.is_some() {
                        "Active"
                    } else if self.market.is_none() && self.ready_at.is_some() {
                        "Ready — waiting for next market"
                    } else {
                        "Prefill — collecting live data"
                    };
                    p.output = Some(DecisionCursor::with_mode(phase, paper_mode));
                }
                if budget < 3968 {
                    return Ok(None);
                }
                budget -= 3968;
                let out = p.output.as_mut().unwrap();
                let done = if out.paper_mode {
                    self.decision_step_paper(out, objective, &p.batch.current_admission)
                } else {
                    self.decision_step(out, objective, &p.batch.current_admission)
                };
                if done {
                    let output = p.output.take().unwrap();
                    if output.paper_mode {
                        self.last_admission = p.batch.current_admission.clone();
                        p.finished_paper = Some(PaperDecision {
                            phase: output.result.phase,
                            evaluated_through_ms: output.result.evaluated_through_ms,
                            leaves: output.result.leaves,
                            candidate: output.result.candidate,
                            shape: output.shape,
                            intermediate: false,
                        });
                    } else {
                        p.finished = Some((output.result, output.publication));
                    }
                    p.cleaning = true;
                    continue;
                }
                continue;
            }
            if !p.coverage_ready {
                let c = &mut p.coverage_cursor;
                if c.raw == self.raw.len() {
                    p.coverage_ready = true;
                    continue;
                }
                let binding = self.raw[c.raw].descriptor.binding_id;
                if !c.gaps {
                    if let Some(fact) = p.batch.coverage.get(c.fact) {
                        #[cfg(test)]
                        COVERAGE_PROBES.with(|n| n.set(n.get() + 1));
                        c.fact += 1;
                        if fact.binding_id == binding
                            && fact.start_ms <= self.frontier
                            && self.frontier < fact.end_ms
                        {
                            c.found = true;
                            c.gaps = true;
                        }
                    } else {
                        c.gaps = true;
                    }
                    continue;
                }
                if let Some(t) = p.batch.transactions.get(c.transaction) {
                    if let Some(change) = t.changes.get(c.member) {
                        #[cfg(test)]
                        COVERAGE_PROBES.with(|n| n.set(n.get() + 1));
                        c.member += 1;
                        if matches!(change, EvidenceChange::Gap {binding_id, start_ms, end_ms, ..}
                            if *binding_id == binding && *start_ms <= self.frontier && self.frontier < *end_ms)
                        {
                            c.found = false;
                            c.transaction = p.batch.transactions.len();
                        }
                    } else {
                        c.transaction += 1;
                        c.member = 0;
                    }
                    continue;
                }
                self.raw[c.raw].cell_covered = c.found;
                *c = CoverageCursor {
                    raw: c.raw + 1,
                    ..Default::default()
                };
                continue;
            }
            if p.cell_cursor.is_none() {
                if budget < 128 {
                    return Ok(None);
                }
                budget -= 128;
                for series in self.series.iter_mut().inspect(inspect_entry) {
                    series.previous = series.current;
                }
                p.cell_cursor = Some(0);
            }
            let n = p.cell_cursor.unwrap();
            if n < self.series.len() {
                if budget < 1024 {
                    return Ok(None);
                }
                budget -= 1024;
                let series = &self.series[n];
                let c = &self.strategy.document.measurements[series.measurement].calculation;
                let cell_valid = !series.bad_cell
                    && (lookback(c) > 0
                        || calculation_values(c).into_iter().all(|v| {
                            self.value(
                                v,
                                series.market.as_deref(),
                                series.side,
                                true,
                                true,
                                &p.batch,
                            )
                            .is_some()
                        }));
                self.series[n].cell_valid = cell_valid;
                let series = &self.series[n];
                let c = &self.strategy.document.measurements[series.measurement].calculation;
                if lookback(c) == 0 {
                    p.cell_cursor = Some(n + 1);
                    continue;
                }
                let value = self.value(
                    calculation_values(c)[0],
                    series.market.as_deref(),
                    series.side,
                    true,
                    true,
                    &p.batch,
                );
                let c = c.clone();
                if self.series[n]
                    .history
                    .as_mut()
                    .ok_or_else(|| evidence("internal_evaluation_failure"))?
                    .push_step(&c, value, self.frontier)
                    .ok_or_else(|| evidence("internal_evaluation_failure"))?
                {
                    p.cell_cursor = Some(n + 1);
                }
                continue;
            }
            if budget < 128 {
                return Ok(None);
            }
            // This is the last work in the slice; the reservation check covers the sweep.
            p.cell_cursor = None;
            let any_bad_cell = self.raw.iter().any(|r| r.bad_cell);
            for raw in self.raw.iter_mut().inspect(inspect_entry) {
                self.action_changed |= raw.valid_until == self.frontier.saturating_add(1);
                raw.covered_previous = !raw.bad_cell
                    && raw.value.is_some()
                    && raw.valid_until > self.frontier
                    && raw.cell_covered;
                raw.covered_cells = if raw.covered_previous {
                    raw.covered_cells.saturating_add(1)
                } else {
                    0
                };
                raw.bad_cell = false;
            }
            for series in self.series.iter_mut().inspect(inspect_entry) {
                series.bad_cell = false;
            }
            // Provably equivalent quiet-span fast-forward: when no historical series, active
            // `held_for` timers, bad cells, pending actions, expiries, gaps, coverage edges,
            // market window edges, or transactions lie inside `(frontier, stop)`, every skipped
            // millisecond produces identical cell coverage and condition truth.
            let mut next_frontier = self.frontier + 1;
            #[cfg(test)]
            let allow_skip =
                !self.fail_after_mutation && !self.yield_each_step && !self.disable_quiet_skip;
            #[cfg(not(test))]
            let allow_skip = true;
            if allow_skip
                && !any_bad_cell
                && !self.action_changed
                && self.series.is_empty()
                && self.ready_at.is_some()
                && self.frontier > p.initial_frontier
                && p.batch.coverage.len() <= 32
                && p.batch.transactions.len() <= 32
                // Keeps the scan below inside one slice's work bound.
                && p.batch.transactions.iter().map(|t| t.changes.len()).sum::<usize>() <= 1024
                && self.temporal.values().all(|t| t.since.is_none())
            {
                let f = self.frontier;
                let mut stop = p.batch.target_ms;
                if let Some(tx) = p.batch.transactions.get(p.transaction_cursor) {
                    stop = stop.min(tx.at_ms);
                }
                for t in p.batch.transactions.iter().inspect(inspect_entry) {
                    for change in t.changes.iter().inspect(inspect_entry) {
                        if let EvidenceChange::Gap {
                            start_ms, end_ms, ..
                        } = change
                        {
                            if *start_ms > f {
                                stop = stop.min(*start_ms);
                            }
                            if *end_ms > f {
                                stop = stop.min(*end_ms);
                            }
                        }
                    }
                }
                for fact in p.batch.coverage.iter().inspect(inspect_entry) {
                    if fact.start_ms > f {
                        stop = stop.min(fact.start_ms);
                    }
                    if fact.end_ms > f {
                        stop = stop.min(fact.end_ms);
                    }
                }
                for raw in self.raw.iter().inspect(inspect_entry) {
                    if raw.valid_until > f {
                        let pre = raw.valid_until.saturating_sub(1);
                        if pre > f {
                            stop = stop.min(pre);
                        }
                        stop = stop.min(raw.valid_until);
                    }
                }
                if let Some(ref m_id) = self.market
                    && let Some(m) = self.context.markets.iter().find(|m| &m.market_id == m_id)
                {
                    if let Ok(close) = u64::try_from(m.close_ms)
                        && close > f
                    {
                        let pre = close.saturating_sub(1);
                        if pre > f {
                            stop = stop.min(pre);
                        }
                        stop = stop.min(close);
                    }
                    for &d_ms in &self.deadlines_ms {
                        let edge = i128::from(m.open_ms) + i128::from(d_ms);
                        if edge > i128::from(f)
                            && let Ok(edge_u64) = u64::try_from(edge)
                        {
                            let pre = edge_u64.saturating_sub(1);
                            if pre > f {
                                stop = stop.min(pre);
                            }
                            stop = stop.min(edge_u64);
                        }
                    }
                }
                if stop > next_frontier {
                    let skipped = stop - next_frontier;
                    for raw in self.raw.iter_mut().inspect(inspect_entry) {
                        if raw.covered_previous {
                            raw.covered_cells = raw.covered_cells.saturating_add(skipped);
                        }
                    }
                    next_frontier = stop;
                }
            }
            self.frontier = next_frontier;
            p.gaps_ready = false;
            p.gap_cursor = GapCursor::default();
            p.coverage_ready = false;
            p.coverage_cursor = CoverageCursor::default();
            #[cfg(test)]
            if self.fail_after_mutation {
                panic!("controlled internal failure");
            }
            p.clock_due = true;
            return Ok(None);
        }
        Ok(None)
    }
    fn add_binding(&mut self, b: BindingDescriptor) -> Result<(), EvidenceError> {
        add_binding_to(&self.strategy, &mut self.context, &mut self.raw, b)
    }
    fn register(
        &mut self,
        d: MarketDescriptor,
        bindings: Vec<BindingDescriptor>,
    ) -> Result<(), EvidenceError> {
        register_to(
            &self.strategy,
            &mut self.context,
            &mut self.raw,
            d,
            bindings,
        )
    }
    fn allocate_series(&mut self) -> Result<(), EvidenceError> {
        let added = allocate_new(&self.strategy, &self.context, &self.series)?;
        self.series.extend(added);
        Ok(())
    }
    fn apply(&mut self, change: &EvidenceChange, transaction: u64) -> Result<(), EvidenceError> {
        fixed_work(1);
        self.last_transaction = transaction;
        match change {
            EvidenceChange::Observation {
                binding_id,
                observation_number,
                value,
            } => {
                let r = self
                    .raw
                    .iter_mut()
                    .inspect(inspect_entry)
                    .find(|r| r.descriptor.binding_id == *binding_id)
                    .ok_or_else(|| evidence("unregistered_binding"))?;
                let contract = matches!(r.descriptor.scope, BindingScope::Contract { .. });
                if (contract && !(0..=100 * SCALE).contains(&value.0))
                    || (!contract && value.0 <= 0)
                    || *observation_number < r.number
                    || (*observation_number == r.number && r.last_observed_value != Some(value.0))
                {
                    r.value = None;
                    r.bad_cell = true;
                    return Ok(());
                }
                if *observation_number > r.number {
                    r.number = *observation_number;
                    r.last_observed_value = Some(value.0);
                    r.observed_transaction = transaction;
                    r.value_transaction = transaction;
                    r.value = Some(value.0);
                }
            }
            EvidenceChange::Resynchronize { binding_id, value } => {
                let r = self
                    .raw
                    .iter_mut()
                    .inspect(inspect_entry)
                    .find(|r| r.descriptor.binding_id == *binding_id)
                    .ok_or_else(|| evidence("unregistered_binding"))?;
                let contract = matches!(r.descriptor.scope, BindingScope::Contract { .. });
                r.value = if (contract && !(0..=100 * SCALE).contains(&value.0))
                    || (!contract && value.0 <= 0)
                {
                    None
                } else {
                    Some(value.0)
                };
                r.value_transaction = transaction;
                if r.value.is_none() {
                    r.bad_cell = true;
                }
            }
            EvidenceChange::Validity {
                binding_id,
                valid_until_ms,
                reason,
            } => {
                let r = self
                    .raw
                    .iter_mut()
                    .inspect(inspect_entry)
                    .find(|r| r.descriptor.binding_id == *binding_id)
                    .ok_or_else(|| evidence("unregistered_binding"))?;
                r.valid_until = if reason.is_none() { *valid_until_ms } else { 0 };
                if r.valid_until <= self.frontier {
                    r.bad_cell = true;
                }
            }
            EvidenceChange::MarketBoundary { market_id } => {
                let index = self
                    .context
                    .markets
                    .iter()
                    .inspect(inspect_entry)
                    .position(|m| m.market_id == *market_id)
                    .ok_or_else(|| evidence("incompatible_market"))?;
                if i128::from(self.context.markets[index].open_ms) != i128::from(self.frontier) {
                    return Err(evidence("incompatible_market"));
                }
                self.entered_markets |= 1u128 << index;
                if self.wait_for_data_at_open
                    || self.ready_at.is_some_and(|ready| ready < self.frontier)
                {
                    self.market = Some(market_id.clone());
                    self.observed_ready = false;
                    self.checkpoints.clear();
                    self.temporal.clear();
                    self.truths.clear();
                    self.continuities.clear();
                    self.samples.clear();
                    self.last_objective = None;
                }
            }
            EvidenceChange::RegisterMarket { .. } | EvidenceChange::Gap { .. } => {
                return Err(evidence("internal_evaluation_failure"));
            }
        }
        Ok(())
    }
    fn invalidate_series(&mut self, binding_id: u32, start: u64, end: u64, index: usize) {
        fixed_work(1);
        let Some(raw) = self
            .raw
            .iter()
            .inspect(inspect_entry)
            .find(|r| r.descriptor.binding_id == binding_id)
        else {
            return;
        };
        let series = &mut self.series[index];
        let m = &self.strategy.document.measurements[series.measurement];
        if scope_market(&raw.descriptor.scope)
            .is_some_and(|market| series.market.as_deref() != Some(market))
            || (self.strategy.numeric_selected(&raw.descriptor.input_id)
                && matches!(raw.descriptor.scope, BindingScope::Contract { side, .. } if side != series.side))
            || !calculation_values(&m.calculation)
                .into_iter()
                .any(|v| self.strategy.value_depends(v, &raw.descriptor.input_id))
        {
            return;
        }
        tree_work(self.strategy.numeric_info.len(), false);
        let source = self.strategy.numeric_info[&raw.descriptor.input_id]
            .dependencies
            .trailing_zeros() as usize;
        tree_work(self.strategy.numeric_info.len(), false);
        let horizon = self.strategy.numeric_info[&m.id].horizons[source];
        if start < self.frontier && end > self.frontier.saturating_sub(horizon) {
            if let Some(history) = &mut series.history {
                // Recollect contradicted coverage without rewriting prior decisions.
                history.count = 0;
            }
            series.current = None;
            series.previous = None;
        }
    }
    fn raw_state(&self, id: &str, market: Option<&str>, side: Side) -> Option<&RawState> {
        fixed_work(1);
        let id = self.strategy.raw_input(id);
        self.raw.iter().inspect(inspect_entry).find(|r| {
            r.descriptor.input_id == id
                && scope_market(&r.descriptor.scope).is_none_or(|m| Some(m) == market)
                && match r.descriptor.scope {
                    BindingScope::Contract { side: s, .. } => !r.selected || s == side,
                    _ => true,
                }
        })
    }
    fn raw_value(
        &self,
        id: &str,
        market: Option<&str>,
        side: Side,
        cell: bool,
        _batch: &AdvanceBatch,
    ) -> Option<i128> {
        fixed_work(1);
        let r = self.raw_state(id, market, side)?;
        if r.valid_until <= self.frontier {
            return None;
        }
        if cell && (r.bad_cell || !r.cell_covered) {
            return None;
        }
        r.value
    }
    fn value(
        &self,
        v: &ValueSpec,
        market: Option<&str>,
        side: Side,
        previous: bool,
        cell: bool,
        batch: &AdvanceBatch,
    ) -> Option<i128> {
        fixed_work(1);
        match v {
            ValueSpec::Literal { value, .. } => Decimal::parse(value).ok().map(|v| v.0),
            ValueSpec::Reference { reference } => {
                let selected = self.strategy.numeric_selected(reference);
                if let Some(i) = self
                    .strategy
                    .document
                    .measurements
                    .iter()
                    .inspect(inspect_entry)
                    .position(|m| m.id == *reference)
                {
                    let s = self.series.iter().inspect(inspect_entry).find(|s| {
                        s.measurement == i
                            && (s.market.is_none() || s.market.as_deref() == market)
                            && (!selected || s.side == side)
                    })?;
                    if previous {
                        if cell && !s.cell_valid {
                            return None;
                        }
                        s.previous
                    } else {
                        s.current
                    }
                } else {
                    let raw = self.raw_value(reference, market, side, cell, batch)?;
                    if self.strategy.is_gain(reference) {
                        let position = self.last_objective.as_ref()?.position.as_ref()?;
                        raw.checked_sub(position.entry_price.0)
                    } else {
                        Some(raw)
                    }
                }
            }
        }
    }
    fn unavailable_reason(
        &self,
        value: &ValueSpec,
        market: Option<&str>,
        side: Side,
    ) -> &'static str {
        fixed_work(1);
        let ValueSpec::Reference { reference } = value else {
            return "unavailable";
        };
        let selected = self.strategy.numeric_selected(reference);
        let Some(i) = self
            .strategy
            .document
            .measurements
            .iter()
            .inspect(inspect_entry)
            .position(|m| m.id == *reference)
        else {
            return "unavailable";
        };
        self.series
            .iter()
            .inspect(inspect_entry)
            .find(|s| {
                s.measurement == i
                    && (s.market.is_none() || s.market.as_deref() == market)
                    && (!selected || s.side == side)
            })
            .map_or("unavailable", |s| s.unavailable_reason)
    }
    fn compute_node(&mut self, n: usize, batch: &AdvanceBatch) {
        fixed_work(1);
        let s = &self.series[n];
        let m = &self.strategy.document.measurements[s.measurement];
        let c = m.calculation.clone();
        let market = s.market.clone();
        let side = s.side;
        let values = calculation_values(&c)
            .into_iter()
            .map(|v| self.value(v, market.as_deref(), side, false, false, batch))
            .collect::<Vec<_>>();
        vector_copy_work(values.len());
        let mut reason = calculation_values(&c)
            .into_iter()
            .zip(&values)
            .filter(|(_, value)| value.is_none())
            .map(|(operand, _)| self.unavailable_reason(operand, market.as_deref(), side))
            .find(|reason| *reason != "unavailable")
            .unwrap_or("unavailable");
        let result = if lookback(&c) > 0 {
            self.series[n]
                .history
                .as_ref()
                .and_then(|h| h.result(&c, values[0], self.frontier))
        } else {
            match (values[0], values[1]) {
                (Some(a), Some(b)) => {
                    if matches!(c, Calculation::PercentageDifference { .. }) && b == 0 {
                        reason = "zero_denominator";
                    }
                    let diff = a.checked_sub(b);
                    match c {
                        Calculation::Difference { .. } => diff,
                        Calculation::AbsoluteDifference { .. } => diff.and_then(i128::checked_abs),
                        Calculation::PercentageDifference { .. } => diff
                            .and_then(|v| v.checked_mul(100 * SCALE))
                            .and_then(|v| divide_even(v, b)),
                        _ => None,
                    }
                }
                _ => None,
            }
        };
        if result.is_some_and(|value| value.unsigned_abs() > LIMIT as u128) {
            reason = "numeric_range_exceeded";
        }
        let was_available = self.series[n].current.is_some();
        self.series[n].current = result.filter(|x| x.unsigned_abs() <= LIMIT as u128);
        // Initial missing values at Go are collection setup, not a lost valid cell.
        self.series[n].bad_cell |=
            self.series[n].current.is_none() && (self.frontier > 0 || was_available);
        self.series[n].unavailable_reason = reason;
        self.series[n].continuous = if lookback(&c) > 0 {
            self.series[n].current.is_some() && self.series[n].previous.is_some()
        } else {
            calculation_values(&c)
                .into_iter()
                .all(|v| self.value_continuous(v, market.as_deref(), side))
        };
    }
    fn finish_compute(&mut self) {
        fixed_work(1);
        if self.ready_at.is_none()
            && self
                .series
                .iter()
                .inspect(inspect_entry)
                .filter(|s| s.history.is_some())
                .all(|s| s.current.is_some())
            && self
                .strategy
                .requirements
                .startup_ms
                .values()
                .inspect(inspect_entry)
                .copied()
                .max()
                .unwrap_or(0)
                <= self.frontier
        {
            self.ready_at = Some(self.frontier);
        }
    }
    fn predicate(
        &mut self,
        c: &Predicate,
        path: &str,
        side: Side,
        transaction: Option<&NormalizedTransaction>,
        batch: &AdvanceBatch,
    ) -> Truth {
        fixed_work(1);
        let result = self.predicate_eval(c, path, side, transaction, batch);
        if !matches!(
            c,
            Predicate::Compare { .. }
                | Predicate::CrossedBelow { .. }
                | Predicate::CrossedAbove { .. }
        ) {
            tree_work(self.samples.len(), true);
            vector_copy_work(2 * path.len());
            tree_work(self.temporal.len(), false);
            let temporal = self
                .temporal
                .get(&(path.into(), if side == Side::Yes { 0 } else { 1 }));
            let (observed, required) = match c {
                Predicate::HeldFor {
                    duration_seconds, ..
                } => (
                    temporal.map(|state| {
                        i128::from(state.since.map_or(0, |since| self.frontier - since)) * 1000
                    }),
                    Some(i128::from(*duration_seconds) * SCALE),
                ),
                Predicate::ConfirmedUpdates { count, .. } => (
                    temporal.map(|state| i128::from(state.count) * SCALE),
                    Some(i128::from(*count) * SCALE),
                ),
                _ => (None, None),
            };
            let counting_identity = match c {
                Predicate::ConfirmedUpdates { count_input, .. }
                | Predicate::AfterCheckpointUpdate { count_input, .. } => self
                    .raw_state(count_input, self.market.as_deref(), side)
                    .map(|raw| ValueIdentity {
                        binding_id: raw.descriptor.binding_id,
                        value_transaction: raw.value_transaction,
                        number: raw.number,
                    }),
                _ => None,
            };
            self.samples.insert(
                (path.into(), if side == Side::Yes { 0 } else { 1 }),
                ConditionSample {
                    left: observed,
                    right: required,
                    left_identity: counting_identity,
                    right_identity: None,
                    at_ms: self.frontier,
                    transaction: transaction.map_or(self.last_transaction, |t| t.number),
                },
            );
        }

        tree_work(self.continuities.len(), true);
        self.continuities.insert(
            (path.to_owned(), if side == Side::Yes { 0 } else { 1 }),
            self.condition_continuous(c, path, side),
        );
        tree_work(self.truths.len(), true);
        self.action_changed |= self.truths.insert(
            (path.to_owned(), if side == Side::Yes { 0 } else { 1 }),
            result,
        ) != Some(result);
        result
    }
    fn child_truth(
        &self,
        _c: &Predicate,
        path: &str,
        side: Side,
        _transaction: Option<&NormalizedTransaction>,
        _batch: &AdvanceBatch,
    ) -> Truth {
        fixed_work(1);
        tree_work(self.truths.len(), false);
        self.truths
            .get(&(path.to_owned(), if side == Side::Yes { 0 } else { 1 }))
            .copied()
            .unwrap_or(Truth::Unavailable)
    }
    fn value_continuous(&self, v: &ValueSpec, market: Option<&str>, side: Side) -> bool {
        fixed_work(1);
        match v {
            ValueSpec::Literal { .. } => true,
            ValueSpec::Reference { reference } => {
                let selected = self.strategy.numeric_selected(reference);
                if let Some(i) = self
                    .strategy
                    .document
                    .measurements
                    .iter()
                    .inspect(inspect_entry)
                    .position(|m| m.id == *reference)
                {
                    self.series
                        .iter()
                        .inspect(inspect_entry)
                        .find(|s| {
                            s.measurement == i
                                && (s.market.is_none() || s.market.as_deref() == market)
                                && (!selected || s.side == side)
                        })
                        .is_some_and(|s| s.continuous)
                } else {
                    let input = self.strategy.raw_input(reference);
                    self.raw.iter().inspect(inspect_entry).find(|r|r.descriptor.input_id==input && scope_market(&r.descriptor.scope).is_none_or(|m|Some(m)==market) && (!selected || matches!(r.descriptor.scope,BindingScope::Contract{side:s,..} if s==side))).is_some_and(|r|r.covered_previous)
                }
            }
        }
    }
    fn condition_continuous(&self, c: &Predicate, path: &str, side: Side) -> bool {
        fixed_work(1);
        let cached = |path: String| {
            tree_work(self.continuities.len(), false);
            self.continuities
                .get(&(path, if side == Side::Yes { 0 } else { 1 }))
                .copied()
                .unwrap_or(false)
        };
        match c {
            Predicate::Compare { left, right, .. }
            | Predicate::CrossedBelow { left, right }
            | Predicate::CrossedAbove { left, right } => {
                self.value_continuous(left, self.market.as_deref(), side)
                    && self.value_continuous(right, self.market.as_deref(), side)
            }
            Predicate::All { .. } | Predicate::Any { .. } => cached(path.to_owned()),
            Predicate::HeldFor { .. } | Predicate::ConfirmedUpdates { .. } => {
                cached(format!("{path}.condition"))
            }
            _ => true,
        }
    }
    fn predicate_eval(
        &mut self,
        c: &Predicate,
        path: &str,
        side: Side,
        transaction: Option<&NormalizedTransaction>,
        batch: &AdvanceBatch,
    ) -> Truth {
        fixed_work(1);
        let market = self.market.clone();
        let values = |a: &ValueSpec, b: &ValueSpec| {
            self.value(a, market.as_deref(), side, false, false, batch)
                .zip(self.value(b, market.as_deref(), side, false, false, batch))
        };
        let truth = |b| if b { Truth::True } else { Truth::False };
        let key = (path.to_string(), if side == Side::Yes { 0 } else { 1 });
        match c {
            Predicate::Compare {
                left,
                comparison,
                right,
            } => {
                let a = self.value(left, market.as_deref(), side, false, false, batch);
                let b = self.value(right, market.as_deref(), side, false, false, batch);
                let left_identity = self.value_identity(left, side);
                let right_identity = self.value_identity(right, side);
                tree_work(self.samples.len(), true);
                self.samples.insert(
                    key,
                    ConditionSample {
                        left: a,
                        right: b,
                        left_identity,
                        right_identity,
                        at_ms: self.frontier,
                        transaction: transaction.map_or(self.last_transaction, |t| t.number),
                    },
                );
                a.zip(b).map_or(Truth::Unavailable, |(a, b)| {
                    truth(match comparison {
                        ComparisonOp::LessThan => a < b,
                        ComparisonOp::AtMost => a <= b,
                        ComparisonOp::EqualTo => a == b,
                        ComparisonOp::AtLeast => a >= b,
                        ComparisonOp::GreaterThan => a > b,
                    })
                })
            }
            Predicate::All { .. } | Predicate::Any { .. } => {
                unreachable!("Boolean children are processed by the condition continuation")
            }
            Predicate::CrossedBelow { left, right } | Predicate::CrossedAbove { left, right } => {
                let pair = values(left, right);
                let left_identity = self.value_identity(left, side);
                let right_identity = self.value_identity(right, side);
                tree_work(self.samples.len(), true);
                vector_copy_work(path.len());
                self.samples.insert(
                    key.clone(),
                    ConditionSample {
                        left: pair.map(|p| p.0),
                        right: pair.map(|p| p.1),
                        left_identity,
                        right_identity,
                        at_ms: self.frontier,
                        transaction: transaction.map_or(self.last_transaction, |t| t.number),
                    },
                );
                let continuous = self.value_continuous(left, self.market.as_deref(), side)
                    && self.value_continuous(right, self.market.as_deref(), side);
                let dependencies = [left, right].into_iter().fold(0, |mask, value| {
                    mask | match value {
                        ValueSpec::Reference { reference } => {
                            tree_work(self.strategy.numeric_info.len(), false);
                            self.strategy
                                .numeric_info
                                .get(reference)
                                .map_or(0, |info| info.dependencies)
                        }
                        ValueSpec::Literal { .. } => 0,
                    }
                });
                tree_work(self.temporal.len(), true);
                let state = self.temporal.entry(key).or_default();
                let Some((a, b)) = pair else {
                    state.baseline = None;
                    return Truth::Unavailable;
                };
                if !continuous && state.baseline_ms < self.frontier {
                    state.baseline = None;
                }
                if !transaction.is_some_and(|t| {
                    self.raw.iter().inspect(inspect_entry).any(|r| {
                        r.observed_transaction == t.number
                            && scope_market(&r.descriptor.scope).is_none_or(|m| Some(m) == self.market.as_deref())
                            && (!r.selected
                                || matches!(r.descriptor.scope, BindingScope::Contract { side: s, .. } if s == side))
                            && dependencies & r.dependencies != 0
                    })
                }) {
                    return Truth::False;
                }
                let crossed = state.baseline.is_some_and(|(x, y)| {
                    if matches!(c, Predicate::CrossedBelow { .. }) {
                        x >= y && a < b
                    } else {
                        x <= y && a > b
                    }
                });
                state.baseline = Some((a, b));
                state.baseline_ms = self.frontier;
                truth(crossed)
            }
            Predicate::HeldFor {
                condition,
                duration_seconds,
            } => {
                let inner = self.child_truth(
                    condition,
                    &format!("{path}.condition"),
                    side,
                    transaction,
                    batch,
                );
                let continuous = self.condition_continuous(c, path, side);
                tree_work(self.temporal.len(), true);
                let state = self.temporal.entry(key).or_default();
                if !continuous && state.since.is_some_and(|since| since < self.frontier) {
                    state.since = None;
                }
                if inner != Truth::True {
                    state.since = None;
                    return inner;
                }
                let start = *state.since.get_or_insert(self.frontier);
                truth(self.frontier - start >= u64::from(*duration_seconds) * 1000)
            }
            Predicate::ConfirmedUpdates {
                condition,
                count,
                count_input,
            } => {
                let inner = self.child_truth(
                    condition,
                    &format!("{path}.condition"),
                    side,
                    transaction,
                    batch,
                );
                let number = transaction.and_then(|t| {
                    self.raw.iter().inspect(inspect_entry).find(|r| r.observed_transaction == t.number
                        && r.descriptor.input_id == *count_input
                        && scope_market(&r.descriptor.scope).is_none_or(|m| Some(m) == self.market.as_deref())
                        && (!r.selected
                            || matches!(r.descriptor.scope, BindingScope::Contract { side: s, .. } if s == side)))
                        .map(|r| r.number)
                });
                let counting_available = self
                    .raw_value(count_input, self.market.as_deref(), side, false, batch)
                    .is_some();
                tree_work(self.temporal.len(), true);
                let state = self.temporal.entry(key).or_default();
                if inner != Truth::True || !counting_available {
                    state.count = 0;
                    if let Some(n) = number {
                        state.last_number = n;
                    }
                    return if counting_available {
                        inner
                    } else {
                        Truth::Unavailable
                    };
                }
                if let Some(n) = number
                    && n > state.last_number
                {
                    state.last_number = n;
                    state.count = state.count.saturating_add(1).min(*count);
                }
                truth(state.count >= *count)
            }
            Predicate::CheckpointReached { checkpoint } => {
                tree_work(self.checkpoints.len(), false);
                truth(self.checkpoints.contains_key(checkpoint))
            }
            Predicate::AfterCheckpointUpdate {
                checkpoint,
                count_input,
            } => {
                tree_work(self.checkpoints.len(), false);
                let Some(cp) = self.checkpoints.get(checkpoint) else {
                    return Truth::False;
                };
                truth(self.raw.iter().inspect(inspect_entry).any(|r| {
                    r.observed_transaction > cp.transaction
                        && r.descriptor.input_id == *count_input
                        && scope_market(&r.descriptor.scope)
                            .is_none_or(|m| Some(m) == self.market.as_deref())
                        && (!r.selected
                            || matches!(r.descriptor.scope, BindingScope::Contract {side:s,..} if s == side))
                        && {
                            tree_work(cp.observations.len(), false);
                            r.number > cp.observations.get(&r.descriptor.binding_id).copied().unwrap_or(0)
                        }
                }))
            }
        }
    }
    fn selected(&self, selector: &Selector) -> Option<Side> {
        fixed_work(1);
        match selector {
            Selector::Fixed { side } => Some(*side),
            Selector::CheckpointSide {
                checkpoint,
                relation,
            } => {
                tree_work(self.checkpoints.len(), false);
                self.checkpoints.get(checkpoint)?.side.map(|s| {
                    if matches!(relation, RuleRelation::Opposite) {
                        s.opposite()
                    } else {
                        s
                    }
                })
            }
            Selector::UniqueSide => None,
            Selector::HeldSide => {
                let objective = self.last_objective.as_ref()?;
                objective.position.as_ref().and(objective.locked_side)
            }
        }
    }
    fn in_window(&self, w: Interval) -> bool {
        fixed_work(1);
        self.market
            .as_ref()
            .and_then(|id| {
                self.context
                    .markets
                    .iter()
                    .inspect(inspect_entry)
                    .find(|m| m.market_id == *id)
            })
            .is_some_and(|m| {
                let time = self.frontier as i128 - i128::from(m.open_ms);
                time >= i128::from(w.start_seconds) * 1000
                    && time < i128::from(w.end_seconds) * 1000
            })
    }
    fn evaluate_step(
        &mut self,
        cursor: &mut ConditionCursor,
        transaction: Option<&NormalizedTransaction>,
        objective: Option<&ObjectiveView>,
        batch: &AdvanceBatch,
    ) -> bool {
        fixed_work(1);
        if self.wait_for_data_at_open && self.market.is_some() && !cursor.readiness_done {
            if !cursor.readiness_bad
                && let Some(raw) = self.raw.get(cursor.readiness_raw)
            {
                inspect_entry(raw);
                cursor.readiness_raw += 1;
                let relevant = match &raw.descriptor.scope {
                    BindingScope::Underlying => true,
                    BindingScope::Market { market_id }
                    | BindingScope::Contract { market_id, .. } => {
                        Some(market_id.as_str()) == self.market.as_deref()
                    }
                };
                if relevant {
                    tree_work(self.strategy.requirements.startup_ms.len(), false);
                    let history = self
                        .strategy
                        .requirements
                        .startup_ms
                        .get(&raw.descriptor.input_id)
                        .copied()
                        .unwrap_or(0);
                    cursor.readiness_bad |= raw.value.is_none()
                        || raw.valid_until <= self.frontier
                        || raw.covered_cells < history;
                }
                return false;
            }
            // Raw startup coverage includes cumulative history; arithmetic stays branch-local.
            cursor.readiness_done = true;
            self.observed_ready = !cursor.readiness_bad;
        }
        if self.market.is_none() || cursor.plan == self.condition_plans.len() {
            if let Some(o) = objective
                && self.objective_valid(o)
            {
                self.last_objective = Some(o.clone());
            }
            return true;
        }
        let plan = &self.condition_plans[cursor.plan];
        if let Some(snapshot) = &mut cursor.checkpoint {
            if let Some(raw) = self.raw.get(cursor.observation) {
                inspect_entry(&raw);
                tree_work(snapshot.observations.len(), true);
                snapshot
                    .observations
                    .insert(raw.descriptor.binding_id, raw.number);
                cursor.observation += 1;
                return false;
            }
            tree_work(self.checkpoints.len(), true);
            self.action_changed = true;
            self.checkpoints.insert(
                plan.checkpoint.as_ref().unwrap().id.clone(),
                cursor.checkpoint.take().unwrap(),
            );
            cursor.plan += 1;
            cursor.side = 0;
            cursor.node = 0;
            cursor.sides = None;
            cursor.observation = 0;
            return false;
        }
        if cursor.sides.is_none() {
            if plan.checkpoint.as_ref().is_some_and(|c| {
                tree_work(self.checkpoints.len(), false);
                self.checkpoints.contains_key(&c.id) || !self.in_window(c.during)
            }) {
                cursor.plan += 1;
                return false;
            }
            cursor.sides = Some(match &plan.selector {
                None => vec![Side::Yes],
                Some(Selector::UniqueSide) => vec![Side::Yes, Side::No],
                Some(selector) => self.selected(selector).into_iter().collect(),
            });
            vector_copy_work(cursor.sides.as_ref().unwrap().len());
            return false;
        }
        let sides = cursor.sides.as_ref().unwrap();
        if let Some(&side) = sides.get(cursor.side) {
            if let Some(node) = plan.nodes.get(cursor.node) {
                if !self.in_window(node.during) || cursor.step == node.steps.len() {
                    cursor.node += 1;
                    cursor.step = 0;
                    return false;
                }
                let (c, path) = &node.steps[cursor.step];
                if let Predicate::All { conditions } | Predicate::Any { conditions } = c {
                    let all = matches!(c, Predicate::All { .. });
                    let (truth, continuous) = cursor.aggregate.get_or_insert(if all {
                        (Truth::True, true)
                    } else {
                        (Truth::False, false)
                    });
                    if cursor.child < conditions.len() {
                        let key = (
                            format!("{path}.{}", cursor.child),
                            if side == Side::Yes { 0 } else { 1 },
                        );
                        tree_work(self.truths.len(), false);
                        tree_work(self.continuities.len(), false);
                        let child = self.truths.get(&key).copied().unwrap_or(Truth::Unavailable);
                        let continuity = self.continuities.get(&key).copied().unwrap_or(false);
                        if all {
                            *truth = match (*truth, child) {
                                (Truth::False, _) | (_, Truth::False) => Truth::False,
                                (Truth::Unavailable, _) | (_, Truth::Unavailable) => {
                                    Truth::Unavailable
                                }
                                _ => Truth::True,
                            };
                            *continuous &= continuity;
                        } else {
                            *truth = match (*truth, child) {
                                (Truth::True, _) | (_, Truth::True) => Truth::True,
                                (Truth::Unavailable, _) | (_, Truth::Unavailable) => {
                                    Truth::Unavailable
                                }
                                _ => Truth::False,
                            };
                            *continuous |= child == Truth::True && continuity;
                        }
                        cursor.child += 1;
                        #[cfg(test)]
                        BOOLEAN_CHILD_PROBES.with(|n| n.set(n.get() + 1));
                        return false;
                    }
                    let key = (path.clone(), if side == Side::Yes { 0 } else { 1 });
                    tree_work(self.truths.len(), true);
                    tree_work(self.continuities.len(), true);
                    self.action_changed |= self.truths.insert(key.clone(), *truth) != Some(*truth);
                    tree_work(self.samples.len(), true);
                    vector_copy_work(path.len());
                    self.samples.insert(
                        key.clone(),
                        ConditionSample {
                            left: None,
                            right: None,
                            left_identity: None,
                            right_identity: None,
                            at_ms: self.frontier,
                            transaction: transaction.map_or(self.last_transaction, |t| t.number),
                        },
                    );
                    self.continuities.insert(key, *continuous);
                    cursor.aggregate = None;
                    cursor.child = 0;
                } else {
                    let (c, path) = (c.clone(), path.clone());
                    self.predicate(&c, &path, side, transaction, batch);
                }
                cursor.step += 1;
                return false;
            }
            cursor.side += 1;
            cursor.node = 0;
            return false;
        }
        if let Some(c) = &plan.checkpoint {
            let path = &plan.nodes[0].path;
            let truth = |side| self.child_truth(&c.when, path, side, transaction, batch);
            let selected = if matches!(plan.selector, Some(Selector::UniqueSide)) {
                match (truth(Side::Yes), truth(Side::No)) {
                    (Truth::True, Truth::False) => Some(Some(Side::Yes)),
                    (Truth::False, Truth::True) => Some(Some(Side::No)),
                    _ => None,
                }
            } else {
                sides
                    .first()
                    .filter(|s| truth(**s) == Truth::True)
                    .map(|s| plan.selector.as_ref().map(|_| *s))
            };
            if let Some(side) = selected {
                cursor.checkpoint = Some(CheckpointSnapshot {
                    side,
                    at_ms: self.frontier,
                    transaction: transaction.map_or(self.last_transaction, |t| t.number),
                    observations: Default::default(),
                });
                return false;
            }
        }
        cursor.plan += 1;
        cursor.side = 0;
        cursor.node = 0;
        cursor.sides = None;
        false
    }
    fn objective_valid(&self, o: &ObjectiveView) -> bool {
        fixed_work(1);
        self.market.as_deref() == Some(o.market_id.as_str())
            && o.requested_quantity > 0
            && o.confirmed_quantity <= o.requested_quantity
            && ((o.confirmed_quantity > 0) == o.locked_side.is_some())
            && o.position
                .as_ref()
                .is_none_or(|p| p.quantity > 0 && p.quantity <= o.confirmed_quantity)
            && self.last_objective.as_ref().is_none_or(|old| {
                old.requested_quantity == o.requested_quantity
                    && !(matches!(
                        old.attempt_state,
                        AttemptState::InFlight | AttemptState::Unknown
                    ) && o.attempt_state == AttemptState::None)
                    && old.confirmed_quantity <= o.confirmed_quantity
                    && (old.locked_side.is_none() || old.locked_side == o.locked_side)
            })
    }
    fn decision_step_paper(
        &mut self,
        out: &mut DecisionCursor,
        objective: Option<&ObjectiveView>,
        admission: &Admission,
    ) -> bool {
        fixed_work(1);
        match out.stage {
            0 => {
                for (index, plan) in self.leaf_plans.iter().enumerate() {
                    let prior_candidate = out.result.candidate.is_some();
                    self.choose(
                        &plan.leaf,
                        &plan.ancestors,
                        objective,
                        admission,
                        &mut out.result.leaves,
                        &mut out.result.candidate,
                    );
                    if out.primary_unavailable_leaf.is_none()
                        && out
                            .result
                            .leaves
                            .last()
                            .is_some_and(|leaf| leaf.reason == "unavailable")
                    {
                        out.primary_unavailable_leaf = Some(index);
                    }
                    if !prior_candidate && out.result.candidate.is_some()
                        || out.primary_leaf.is_none()
                            && out
                                .result
                                .leaves
                                .last()
                                .is_some_and(|l| l.qualified_side.is_some())
                    {
                        out.primary_leaf = Some(index);
                    }
                }
                for exit in &self.strategy.document.exits {
                    if !out.result.candidate.as_ref().is_some_and(|c| c.exit)
                        && let Some(sale) = self.choose_exit(exit, objective, admission)
                    {
                        out.result.candidate = Some(sale);
                    }
                }
                out.stage = 1;
                out.index = 0;
                false
            }
            1 => {
                if self.market.is_some() && out.result.phase == "Active" {
                    self.collect_witness_shapes(out);
                    out.shape = self.compute_paper_shape(out);
                }
                out.result.evaluated_through_ms = self.frontier;
                true
            }
            _ => true,
        }
    }
    fn collect_witness_shapes(&self, out: &mut DecisionCursor) {
        let leaf = out
            .primary_leaf
            .or(out.primary_unavailable_leaf)
            .unwrap_or(0);
        let plan_index = self.strategy.document.checkpoints.len() + leaf;
        let plan = &self.condition_plans[plan_index];
        let mut side = out
            .result
            .leaves
            .get(leaf)
            .and_then(|l| l.qualified_side)
            .or_else(|| plan.selector.as_ref().and_then(|s| self.selected(s)));
        if matches!(plan.selector, Some(Selector::UniqueSide)) && side.is_none() {
            side = Some(
                [Side::Yes, Side::No]
                    .into_iter()
                    .find(|side| {
                        plan.nodes
                            .iter()
                            .any(|n| self.witness_truth(&n.path, Some(*side)) == Truth::Unavailable)
                    })
                    .unwrap_or(Side::Yes),
            );
        }
        let primary_node = plan
            .nodes
            .iter()
            .position(|n| {
                !self.in_window(n.during) || self.witness_truth(&n.path, side) != Truth::True
            })
            .unwrap_or(plan.nodes.len() - 1);
        let node = &plan.nodes[primary_node];
        let primary_candidate = if !matches!(
            node.steps.last().unwrap().0,
            Predicate::All { .. } | Predicate::Any { .. }
        ) || side.is_none()
        {
            node.steps.len() - 1
        } else {
            let target = self.witness_truth(&node.path, side);
            let mut found = node.steps.len() - 1;
            for (step_idx, (predicate, path)) in node.steps.iter().enumerate() {
                if !matches!(predicate, Predicate::All { .. } | Predicate::Any { .. })
                    && self.witness_truth(path, side) == target
                {
                    let mut parent = path.rsplit_once('.').map(|(p, _)| p);
                    let mut ok = true;
                    while let Some(p) = parent {
                        if self.witness_truth(p, side) != target {
                            ok = false;
                            break;
                        }
                        if p == node.path {
                            break;
                        }
                        parent = p.rsplit_once('.').map(|(p, _)| p);
                    }
                    if ok {
                        found = step_idx;
                        break;
                    }
                }
            }
            found
        };
        let primary_path = node.steps[primary_candidate].1.as_str();
        out.witness_shapes.push(self.make_witness_shape(
            plan_index,
            primary_node,
            primary_candidate,
            side,
        ));
        for (p_idx, plan) in self.condition_plans.iter().enumerate() {
            let idle = matches!(plan.selector, Some(Selector::HeldSide))
                && self.selected(&Selector::HeldSide).is_none();
            if idle {
                continue;
            }
            let unique = matches!(plan.selector, Some(Selector::UniqueSide));
            let selected_side = if unique {
                None
            } else {
                plan.selector.as_ref().and_then(|s| self.selected(s))
            };
            for (n_idx, node) in plan.nodes.iter().enumerate() {
                for step_turn in 0..node.steps.len() {
                    let s_idx = if step_turn == 0 {
                        node.steps.len() - 1
                    } else {
                        step_turn - 1
                    };
                    let path = node.steps[s_idx].1.as_str();
                    let sides: &[Option<Side>] = if unique {
                        &[Some(Side::Yes), Some(Side::No)]
                    } else {
                        std::slice::from_ref(&selected_side)
                    };
                    for &w_side in sides {
                        if path == primary_path && w_side == side {
                            continue;
                        }
                        if out.witness_shapes.len() == 21 {
                            out.result.more_evidence = true;
                            return;
                        }
                        out.witness_shapes
                            .push(self.make_witness_shape(p_idx, n_idx, s_idx, w_side));
                    }
                }
            }
        }
    }
    fn make_witness_shape(
        &self,
        plan_index: usize,
        node_index: usize,
        step_index: usize,
        side: Option<Side>,
    ) -> WitnessShape {
        let plan = &self.condition_plans[plan_index];
        let node = &plan.nodes[node_index];
        let (predicate, path) = &node.steps[step_index];
        let kind = match predicate {
            Predicate::Compare { .. } => "compare",
            Predicate::All { .. } => "all",
            Predicate::Any { .. } => "any",
            Predicate::HeldFor { .. } => "held_for",
            Predicate::ConfirmedUpdates { .. } => "confirmed_updates",
            Predicate::CheckpointReached { .. } => "checkpoint_reached",
            Predicate::AfterCheckpointUpdate { .. } => "after_checkpoint_update",
            Predicate::CrossedBelow { .. } => "crossed_below",
            Predicate::CrossedAbove { .. } => "crossed_above",
        };
        let status_str = |truth| match truth {
            Truth::True => "true",
            Truth::False => "false",
            Truth::Unavailable => "unavailable",
        };
        let status = status_str(self.witness_truth(path, side));
        let root_status = status_str(self.witness_truth(&node.path, side));
        let blocked =
            matches!(plan.selector, Some(Selector::CheckpointSide { .. })) && side.is_none();
        let interval_state = if self.market.is_none() {
            "no_market"
        } else if self.in_window(node.during) {
            "within"
        } else {
            let open = self
                .context
                .markets
                .iter()
                .find(|m| Some(m.market_id.as_str()) == self.market.as_deref())
                .map_or(0, |m| m.open_ms);
            if i128::from(self.frontier) - i128::from(open)
                < i128::from(node.during.start_seconds) * 1000
            {
                "before"
            } else {
                "ended"
            }
        };
        WitnessShape {
            plan_index,
            node_index,
            step_index,
            side,
            kind,
            status,
            root_status,
            interval_state,
            blocked,
        }
    }
    fn compute_paper_shape(&self, out: &DecisionCursor) -> u64 {
        use std::hash::{Hash, Hasher};
        let Some(market) = self.market.as_deref() else {
            return 0;
        };
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        (market, out.result.more_evidence).hash(&mut hash);
        for id in self.checkpoints.keys() {
            id.hash(&mut hash);
        }
        for w in &out.witness_shapes {
            let plan = &self.condition_plans[w.plan_index];
            let path = &plan.nodes[w.node_index].steps[w.step_index].1;
            let blocked: Option<&str> = if w.blocked {
                match &plan.selector {
                    Some(Selector::CheckpointSide { checkpoint, .. }) => Some(checkpoint.as_str()),
                    _ => None,
                }
            } else {
                None
            };
            (path, w.side.map(|side| side as u8), w.kind, w.status).hash(&mut hash);
            (w.root_status, w.interval_state, &blocked).hash(&mut hash);
        }
        for leaf in &out.result.leaves {
            (leaf.purchase_block, leaf.reason, leaf.eligible).hash(&mut hash);
        }
        hash.finish()
    }
    fn decision_step(
        &mut self,
        out: &mut DecisionCursor,
        objective: Option<&ObjectiveView>,
        admission: &Admission,
    ) -> bool {
        fixed_work(1);
        match out.stage {
            0 => {
                if let Some(plan) = self.leaf_plans.get(out.index) {
                    let prior_candidate = out.result.candidate.is_some();
                    self.choose(
                        &plan.leaf,
                        &plan.ancestors,
                        objective,
                        admission,
                        &mut out.result.leaves,
                        &mut out.result.candidate,
                    );
                    if out.primary_unavailable_leaf.is_none()
                        && out
                            .result
                            .leaves
                            .last()
                            .is_some_and(|leaf| leaf.reason == "unavailable")
                    {
                        out.primary_unavailable_leaf = Some(out.index);
                    }
                    if !prior_candidate && out.result.candidate.is_some()
                        || out.primary_leaf.is_none()
                            && out
                                .result
                                .leaves
                                .last()
                                .is_some_and(|l| l.qualified_side.is_some())
                    {
                        out.primary_leaf = Some(out.index);
                    }
                    vector_growth(&out.publication.leaves);
                    out.publication
                        .leaves
                        .push(out.result.leaves.last().unwrap().clone());
                    out.index += 1;
                    return false;
                }
                let exits = &self.strategy.document.exits;
                if let Some(exit) = exits.get(out.index - self.leaf_plans.len()) {
                    if !out.result.candidate.as_ref().is_some_and(|c| c.exit)
                        && let Some(sale) = self.choose_exit(exit, objective, admission)
                    {
                        out.result.candidate = Some(sale);
                    }
                    out.index += 1;
                    return false;
                }
                out.publication.candidate = out.result.candidate.clone();
                out.unchanged &= self.published.phase == out.result.phase
                    && self.published.candidate == out.result.candidate;
            }
            1 => {
                if let Some(leaf) = out.result.leaves.get(out.index) {
                    if !leaf.eligible {
                        out.reason(
                            rule_error(&self.leaf_plans[out.index].path, leaf.reason),
                            &self.published,
                        );
                    }
                    out.index += 1;
                    return false;
                }
            }
            2 => {
                if let Some(series) = self.series.get(out.index) {
                    if series.current.is_none()
                        && (series.market.is_none() || series.market == self.market)
                    {
                        let id = &self.strategy.document.measurements[series.measurement].id;
                        out.reason(
                            rule_error(
                                &format!("$.measurements[{}].{id}", series.measurement),
                                series.unavailable_reason,
                            ),
                            &self.published,
                        );
                    }
                    out.index += 1;
                    return false;
                }
            }
            3 => {
                if let Some(raw) = self.raw.get(out.index) {
                    tree_work(self.strategy.requirements.startup_ms.len(), false);
                    let required_ms = self
                        .strategy
                        .requirements
                        .startup_ms
                        .get(&raw.descriptor.input_id)
                        .copied()
                        .unwrap_or(0);
                    let progress = HistoryProgress {
                        binding_id: raw.descriptor.binding_id,
                        input_id: raw.descriptor.input_id.clone(),
                        required_ms,
                        collected_ms: raw.covered_cells.min(required_ms),
                    };
                    vector_growth(&out.publication.progress);
                    out.publication.progress.push(progress.clone());
                    vector_growth(&out.result.progress);
                    out.result.progress.push(progress);
                    out.index += 1;
                    return false;
                }
            }
            4 => {
                if let Some((id, cp)) = self
                    .checkpoints
                    .iter()
                    .inspect(inspect_entry)
                    .nth(out.index)
                {
                    tree_work(self.published.checkpoints.len(), false);
                    tree_clone_work(cp.observations.len());
                    out.unchanged &= self.published.checkpoints.get(id) == Some(cp);
                    tree_work(out.result.checkpoints.len(), true);
                    tree_work(out.publication.checkpoints.len(), true);
                    tree_clone_work(cp.observations.len());
                    tree_clone_work(cp.observations.len());
                    out.result.checkpoints.insert(id.clone(), cp.clone());
                    out.publication.checkpoints.insert(id.clone(), cp.clone());
                    out.index += 1;
                    return false;
                }
            }
            5 => {
                if !self.witness_step(out) {
                    return false;
                }
            }
            _ => {
                out.unchanged &= self.published.reasons.len() == out.result.reasons.len()
                    && self.published.checkpoints.len() == out.result.checkpoints.len();
                let repeated = if out.unchanged {
                    self.published.repeated_waits.saturating_add(1)
                } else {
                    0
                };
                out.result.repeated_waits = repeated;
                out.publication.repeated_waits = repeated;
                out.result.evaluated_through_ms = self.frontier;
                out.publication.evaluated_through_ms = self.frontier;
                return true;
            }
        }
        out.stage += 1;
        out.index = 0;
        false
    }
    fn choose(
        &self,
        o: &LeafNode,
        ancestors: &[LeafNode],
        objective: Option<&ObjectiveView>,
        admission: &Admission,
        leaves: &mut Vec<LeafResult>,
        candidate: &mut Option<Box<Candidate>>,
    ) {
        fixed_work(1);
        let market_elapsed = self.market.as_ref().and_then(|id| {
            self.context
                .markets
                .iter()
                .inspect(inspect_entry)
                .find(|m| m.market_id == *id)
                .map(|m| i128::from(self.frontier) - i128::from(m.open_ms))
        });
        let mut reason = "condition_false";
        let mut side = None;
        if let Some(selector) = &o.side {
            let choices = if matches!(selector, Selector::UniqueSide) {
                vec![Side::Yes, Side::No]
            } else {
                self.selected(selector).into_iter().collect()
            };
            vector_copy_work(choices.len());
            let mut results = Vec::new();
            for s in choices {
                let mut result = Truth::True;
                for n in ancestors
                    .iter()
                    .inspect(inspect_entry)
                    .chain(std::iter::once(o))
                {
                    if !market_elapsed.is_some_and(|time| {
                        time >= i128::from(n.during.start_seconds) * 1000
                            && time < i128::from(n.during.end_seconds) * 1000
                    }) {
                        result = Truth::False;
                        continue;
                    }
                    tree_work(self.truths.len(), false);
                    let value = self
                        .truths
                        .get(&(
                            format!("option.{}.{}", o.id, n.id),
                            if s == Side::Yes { 0 } else { 1 },
                        ))
                        .copied()
                        .unwrap_or(Truth::Unavailable);
                    if value == Truth::False {
                        result = Truth::False;
                    } else if value == Truth::Unavailable && result == Truth::True {
                        result = Truth::Unavailable;
                    }
                }
                vector_growth(&results);
                results.push((s, result));
            }
            if matches!(selector, Selector::UniqueSide) {
                if results.len() == 2 {
                    side = match (results[0].1, results[1].1) {
                        (Truth::True, Truth::False) => Some(Side::Yes),
                        (Truth::False, Truth::True) => Some(Side::No),
                        _ => None,
                    };
                    if results
                        .iter()
                        .inspect(inspect_entry)
                        .any(|(_, v)| *v == Truth::Unavailable)
                    {
                        reason = "unavailable";
                    } else if results
                        .iter()
                        .inspect(inspect_entry)
                        .all(|(_, v)| *v == Truth::True)
                    {
                        reason = "ambiguous_side";
                    }
                }
            } else {
                if results
                    .first()
                    .is_some_and(|(_, value)| *value == Truth::Unavailable)
                {
                    reason = "unavailable";
                }
                side = results
                    .into_iter()
                    .find(|(_, v)| *v == Truth::True)
                    .map(|(s, _)| s);
            }
        }
        let mut eligible = false;
        let mut purchase_block = None;
        let mut purchase_price = None;
        if let Some(s) = side {
            purchase_block = Some("objective_blocked");
            reason = "objective_blocked";
            if let Some(objective) = objective
                && self.objective_valid(objective)
                && objective.safeguards.allowed
                && objective.confirmed_quantity < objective.requested_quantity
                && !matches!(
                    objective.attempt_state,
                    AttemptState::InFlight | AttemptState::Unknown
                )
                && objective.locked_side.is_none_or(|locked| locked == s)
                && matches!(admission, Admission::Allowed)
            {
                let range = if s == Side::Yes {
                    &objective.safeguards.yes
                } else {
                    &objective.safeguards.no
                };
                let ask_id = self
                    .strategy
                    .document
                    .inputs
                    .iter()
                    .inspect(inspect_entry)
                    .find(|i| {
                        i.field == "buyable_ask"
                            && (i.side.as_deref() == Some("selected_side")
                                || i.side.as_deref()
                                    == Some(if s == Side::Yes { "yes" } else { "no" }))
                    })
                    .map(|i| i.id.as_str())
                    .unwrap_or(if s == Side::Yes {
                        "__buyable_ask_yes"
                    } else {
                        "__buyable_ask_no"
                    });
                let raw = self.raw_state(ask_id, self.market.as_deref(), s);
                purchase_price = raw
                    .filter(|raw| raw.valid_until > self.frontier)
                    .and_then(|raw| raw.value)
                    .map(Decimal);
                purchase_block = Some(if purchase_price.is_some() {
                    "price"
                } else {
                    "unavailable_evidence"
                });
                if let Some(raw) = raw
                    && raw.valid_until > self.frontier
                    && let Some(ask) = raw.value
                    && range.minimum.0 >= 0
                    && range.maximum.0 <= 100 * SCALE
                    && range.minimum.0 <= ask
                    && ask <= range.maximum.0
                {
                    eligible = true;
                    purchase_block = None;
                    reason = if candidate.is_some() {
                        "lower_priority"
                    } else {
                        "eligible"
                    };
                    if candidate.is_none() {
                        *candidate = Some(Box::new(Candidate {
                            market_id: objective.market_id.clone(),
                            option_id: o.id.clone(),
                            side: s,
                            remaining_quantity: objective.requested_quantity
                                - objective.confirmed_quantity,
                            ask: AskWitness {
                                binding_id: raw.descriptor.binding_id,
                                price: Decimal(ask),
                                value_transaction: raw.value_transaction,
                                observation_number: raw.number,
                                valid_until_ms: raw.valid_until,
                            },
                            exit: false,
                        }));
                    }
                }
            }
        }
        vector_growth(leaves);
        leaves.push(LeafResult {
            option_id: o.id.clone(),
            qualified_side: side,
            purchase_block,
            purchase_price,
            eligible,
            reason,
        });
    }
    /// The sale `exit` asks for now: the whole position, at the held side's current bid.
    fn choose_exit(
        &self,
        exit: &ExitSpec,
        objective: Option<&ObjectiveView>,
        admission: &Admission,
    ) -> Option<Box<Candidate>> {
        fixed_work(1);
        let objective = objective.filter(|o| {
            self.objective_valid(o)
                && !matches!(
                    o.attempt_state,
                    AttemptState::InFlight | AttemptState::Unknown
                )
        })?;
        let (position, side) = objective.position.as_ref().zip(objective.locked_side)?;
        tree_work(self.truths.len(), false);
        let truth = self.truths.get(&(
            format!("exit.{}", exit.id),
            if side == Side::Yes { 0 } else { 1 },
        ));
        if truth != Some(&Truth::True)
            || !self.in_window(exit.during)
            || !matches!(admission, Admission::Allowed)
        {
            return None;
        }
        let bid = self.strategy.exit_bid.as_deref()?;
        let raw = self
            .raw_state(bid, self.market.as_deref(), side)
            .filter(|raw| raw.valid_until > self.frontier)?;
        // Selling for nothing is never better than holding to settlement.
        let price = raw.value.filter(|bid| *bid > 0)?;
        Some(Box::new(Candidate {
            market_id: objective.market_id.clone(),
            option_id: exit.id.clone(),
            side,
            remaining_quantity: position.quantity,
            ask: AskWitness {
                binding_id: raw.descriptor.binding_id,
                price: Decimal(price),
                value_transaction: raw.value_transaction,
                observation_number: raw.number,
                valid_until_ms: raw.valid_until,
            },
            exit: true,
        }))
    }
}
fn scope_market(scope: &BindingScope) -> Option<&str> {
    fixed_work(1);
    match scope {
        BindingScope::Underlying => None,
        BindingScope::Market { market_id } | BindingScope::Contract { market_id, .. } => {
            Some(market_id)
        }
    }
}
const OBSERVATION_MEMBER: u8 = 1;
const RESYNCHRONIZE_MEMBER: u8 = 2;
const VALIDITY_MEMBER: u8 = 4;
const GAP_MEMBER: u8 = 8;
const INVALID_PAIRED_VALIDITY: u8 = 16;
const VALUE_MEMBERS: u8 = OBSERVATION_MEMBER | RESYNCHRONIZE_MEMBER;

fn member_kind(change: &EvidenceChange) -> u8 {
    fixed_work(1);
    match change {
        EvidenceChange::Observation { .. } => OBSERVATION_MEMBER,
        EvidenceChange::Resynchronize { .. } => RESYNCHRONIZE_MEMBER,
        EvidenceChange::Validity { .. } => VALIDITY_MEMBER,
        EvidenceChange::Gap { .. } => GAP_MEMBER,
        _ => 0,
    }
}

fn change_binding(c: &EvidenceChange) -> Option<u32> {
    fixed_work(1);
    match c {
        EvidenceChange::Observation { binding_id, .. }
        | EvidenceChange::Resynchronize { binding_id, .. }
        | EvidenceChange::Validity { binding_id, .. }
        | EvidenceChange::Gap { binding_id, .. } => Some(*binding_id),
        _ => None,
    }
}
impl ValidatedStrategy {
    /// The catalog holds both source bindings and concrete measurement series.
    pub(crate) fn fits_catalog(&self, markets: usize, bindings: usize) -> bool {
        let measurements = self
            .numeric_scopes
            .iter()
            .map(|&(per_market, selected_side)| {
                (if per_market { markets } else { 1 }) * (if selected_side { 2 } else { 1 })
            })
            .sum::<usize>();
        markets <= BINDINGS
            && bindings + measurements <= BINDINGS
            && self.requirements.shared_underlying_bytes
                + markets * self.requirements.per_market_bytes
                <= MEMORY_LIMIT - RESERVE
    }

    fn is_gain(&self, id: &str) -> bool {
        self.exit_bid.is_some() && id == POSITION_GAIN
    }
    /// The input whose quotes a raw reference reads: a gain moves with its bid.
    fn raw_input<'a>(&'a self, id: &'a str) -> &'a str {
        match &self.exit_bid {
            Some(bid) if id == POSITION_GAIN => bid,
            _ => id,
        }
    }
    fn numeric_selected(&self, id: &str) -> bool {
        fixed_work(1);
        tree_work(self.numeric_info.len(), false);
        self.numeric_info.get(id).is_some_and(|info| info.selected)
    }
    fn value_depends(&self, value: &ValueSpec, input: &str) -> bool {
        fixed_work(1);
        let ValueSpec::Reference { reference } = value else {
            return false;
        };
        tree_work(self.numeric_info.len(), false);
        tree_work(self.numeric_info.len(), false);
        self.numeric_info
            .get(reference)
            .zip(self.numeric_info.get(input))
            .is_some_and(|(value, input)| value.dependencies & input.dependencies != 0)
    }
}

fn validate_binding_text(binding: &BindingDescriptor) -> Result<(), EvidenceError> {
    fixed_work(1);
    let scope_fits = match &binding.scope {
        BindingScope::Underlying => true,
        BindingScope::Market { market_id } => market_id.len() <= 128,
        BindingScope::Contract {
            market_id,
            contract_id,
            ..
        } => market_id.len() <= 128 && contract_id.len() <= 128,
    };
    if binding.input_id.len() > 64 || !scope_fits {
        return Err(evidence("unregistered_binding"));
    }
    Ok(())
}
pub(crate) fn validate_market_descriptor(
    d: &MarketDescriptor,
    series: &str,
) -> Result<(), EvidenceError> {
    fixed_work(1);
    let valid_id = |x: &str| {
        !x.is_empty() && x.len() <= 128 && !x.chars().inspect(inspect_entry).any(char::is_control)
    };
    if !valid_id(&d.series_id)
        || !valid_id(&d.market_id)
        || !valid_id(&d.contract_id)
        || d.series_id != series
        || d.close_ms.checked_sub(d.open_ms) != Some(900000)
    {
        return Err(evidence("incompatible_market"));
    }
    Ok(())
}

pub(crate) fn validate_binding_scope(
    instrument: &str,
    side: Option<&str>,
    markets: &[MarketDescriptor],
    b: &BindingDescriptor,
) -> Result<(), EvidenceError> {
    validate_binding_text(b)?;
    match (&b.scope, instrument, side) {
        (BindingScope::Underlying, i, None) if is_underlying(i) => (),
        (BindingScope::Market { market_id }, "current_market", None)
            if markets
                .iter()
                .inspect(inspect_entry)
                .any(|m| m.market_id == *market_id) => {}
        (
            BindingScope::Contract {
                market_id,
                contract_id,
                side: bound,
            },
            "current_contract",
            Some(s),
        ) if markets
            .iter()
            .inspect(inspect_entry)
            .any(|m| m.market_id == *market_id && m.contract_id == *contract_id)
            && (s == "selected_side" || s == if *bound == Side::Yes { "yes" } else { "no" }) => {}
        _ => return Err(evidence("incompatible_market")),
    }
    Ok(())
}

fn add_binding_to(
    strategy: &ValidatedStrategy,
    context: &mut RunContext,
    raw: &mut Vec<RawState>,
    b: BindingDescriptor,
) -> Result<(), EvidenceError> {
    fixed_work(1);
    validate_binding_text(&b)?;
    // Normalize caller-owned spare capacity before retaining this definition.
    let b = b.clone();
    if let Some(old) = raw.iter().find(|r| {
        #[cfg(test)]
        REGISTRATION_PROBES.with(|n| n.set(n.get() + 1));
        r.descriptor.binding_id == b.binding_id
    }) {
        return if *old.descriptor == b {
            Ok(())
        } else {
            Err(evidence("unregistered_binding"))
        };
    }
    let input = strategy.document.inputs.iter().find(|i| {
        #[cfg(test)]
        REGISTRATION_PROBES.with(|n| n.set(n.get() + 1));
        i.id == b.input_id
    });
    let implicit = IMPLICIT_ASKS.iter().find(|a| a.id == b.input_id);
    let (instrument, side) = if let Some(i) = input {
        (i.instrument.as_str(), i.side.as_deref())
    } else if let Some(a) = implicit {
        (
            IMPLICIT_ASK_IDENTITY.instrument,
            Some(if a.side == Side::Yes { "yes" } else { "no" }),
        )
    } else {
        return Err(evidence("unregistered_binding"));
    };
    validate_binding_scope(instrument, side, &context.markets, &b)?;
    if raw.iter().any(|r| {
        #[cfg(test)]
        REGISTRATION_PROBES.with(|n| n.set(n.get() + 1));
        r.descriptor.input_id == b.input_id && r.descriptor.scope == b.scope
    }) {
        return Err(evidence("unregistered_binding"));
    }
    if raw.len() >= BINDINGS {
        return Err(evidence("resource_limit"));
    }
    vector_growth(raw);
    tree_work(strategy.numeric_info.len(), false);
    raw.push(RawState {
        dependencies: strategy
            .numeric_info
            .get(&b.input_id)
            .map_or(0, |i| i.dependencies),
        selected: strategy.numeric_selected(&b.input_id),
        descriptor: b.clone().into(),
        value: None,
        number: 0,
        valid_until: 0,
        last_observed_value: None,
        observed_transaction: 0,
        value_transaction: 0,
        covered_previous: false,
        cell_covered: false,
        covered_cells: 0,
        bad_cell: false,
    });
    vector_growth(&context.bindings);
    context.bindings.push(b);
    Ok(())
}

#[derive(Default)]
struct RegistrationCursor {
    descriptor_done: bool,
    binding: usize,
}
impl RegistrationCursor {
    fn step(
        &mut self,
        strategy: &ValidatedStrategy,
        context: &mut RunContext,
        raw: &mut Vec<RawState>,
        d: &MarketDescriptor,
        bindings: &[BindingDescriptor],
    ) -> Result<bool, EvidenceError> {
        fixed_work(1);
        if !self.descriptor_done {
            validate_market_descriptor(d, &context.series_id)?;
            if let Some(old) = context.markets.iter().find(|m| {
                #[cfg(test)]
                REGISTRATION_PROBES.with(|n| n.set(n.get() + 1));
                m.market_id == d.market_id
            }) {
                if old != d {
                    return Err(evidence("incompatible_market"));
                }
            } else {
                if context.markets.len() >= 128 {
                    return Err(evidence("resource_limit"));
                }
                vector_growth(&context.markets);
                context.markets.push(d.clone());
            }
            self.descriptor_done = true;
            return Ok(false);
        }
        if let Some(b) = bindings.get(self.binding) {
            validate_binding_text(b)?;
            add_binding_to(strategy, context, raw, b.clone())?;
            self.binding += 1;
            return Ok(false);
        }
        *self = Self::default();
        Ok(true)
    }
}
fn register_to(
    strategy: &ValidatedStrategy,
    context: &mut RunContext,
    raw: &mut Vec<RawState>,
    d: MarketDescriptor,
    bindings: Vec<BindingDescriptor>,
) -> Result<(), EvidenceError> {
    let mut cursor = RegistrationCursor::default();
    while !cursor.step(strategy, context, raw, &d, &bindings)? {}
    Ok(())
}

#[derive(Default)]
struct AllocationCursor {
    measurement: usize,
    market: usize,
    side: usize,
    existing: usize,
    candidate: Option<(usize, Option<String>, Side)>,
    instances: usize,
    planned: usize,
    allocated: usize,
    accounted_existing: usize,
}
impl AllocationCursor {
    // Each step examines one existing instance or one concrete node/market/side.
    fn step(
        &mut self,
        strategy: &ValidatedStrategy,
        context: &RunContext,
        existing: &[Series],
        added: &mut Vec<Series>,
    ) -> Result<bool, EvidenceError> {
        fixed_work(1);
        if let Some(s) = existing.get(self.accounted_existing) {
            #[cfg(test)]
            ALLOCATION_PROBES.with(|n| n.set(n.get() + 1));
            self.allocated = self
                .allocated
                .checked_add(series_bytes(s))
                .ok_or_else(|| evidence("resource_limit"))?;
            self.accounted_existing += 1;
            return Ok(false);
        }
        if let Some((i, market, side)) = &self.candidate {
            if let Some(s) = existing.get(self.existing) {
                #[cfg(test)]
                ALLOCATION_PROBES.with(|n| n.set(n.get() + 1));
                self.existing += 1;
                if s.measurement == *i && s.market == *market && s.side == *side {
                    self.candidate = None;
                }
                return Ok(false);
            }
            let c = &strategy.document.measurements[*i].calculation;
            // Existing later nodes still own their buffers while this earlier node is staged.
            self.allocated
                .checked_add(history_bytes(c))
                .filter(|bytes| *bytes <= MEMORY_LIMIT - RESERVE)
                .ok_or_else(|| evidence("resource_limit"))?;
            let history = if lookback(c) > 0 {
                Some(History::new(c)?)
            } else {
                None
            };
            let s = Series {
                market: market.clone(),
                side: *side,
                measurement: *i,
                current: None,
                previous: None,
                cell_valid: false,
                bad_cell: false,
                continuous: false,
                history,
                unavailable_reason: "unavailable",
            };
            self.allocated = self
                .allocated
                .checked_add(series_bytes(&s))
                .filter(|n| *n <= MEMORY_LIMIT - RESERVE)
                .ok_or_else(|| evidence("resource_limit"))?;
            vector_growth(added);
            added.push(s);
            self.candidate = None;
            return Ok(false);
        }
        let Some(&i) = strategy.order.get(self.measurement) else {
            return Ok(true);
        };
        let (market_dependent, selected) = strategy.numeric_scopes[i];
        let market_count = if market_dependent {
            context.markets.len()
        } else {
            1
        };
        if self.market == market_count {
            self.measurement += 1;
            self.market = 0;
            return Ok(false);
        }
        #[cfg(test)]
        ALLOCATION_PROBES.with(|n| n.set(n.get() + 1));
        let market = if market_dependent {
            Some(context.markets[self.market].market_id.clone())
        } else {
            None
        };
        let side = if self.side == 0 { Side::Yes } else { Side::No };
        self.side += 1;
        if self.side == if selected { 2 } else { 1 } {
            self.side = 0;
            self.market += 1;
        }
        self.instances += 1;
        self.planned = self
            .planned
            .checked_add(history_bytes(
                &strategy.document.measurements[i].calculation,
            ))
            .filter(|n| *n <= MEMORY_LIMIT - RESERVE)
            .ok_or_else(|| evidence("resource_limit"))?;
        if self.instances + context.bindings.len() > 128 {
            return Err(evidence("resource_limit"));
        }
        self.candidate = Some((i, market, side));
        self.existing = 0;
        Ok(false)
    }
}
fn allocate_new(
    strategy: &ValidatedStrategy,
    context: &RunContext,
    existing: &[Series],
) -> Result<Vec<Series>, EvidenceError> {
    let mut cursor = AllocationCursor::default();
    let mut added = Vec::new();
    while !cursor.step(strategy, context, existing, &mut added)? {}
    Ok(added)
}
fn series_bytes(s: &Series) -> usize {
    fixed_work(1);
    s.history.as_ref().map_or(0, |h| {
        h.ring.capacity() * 16 + (h.minimum.capacity() + h.maximum.capacity()) * 32
    })
}

fn graph_depth(id: &str, d: &Document, depth: usize) -> usize {
    if depth > 12 {
        return depth;
    }
    d.measurements
        .iter()
        .find(|m| m.id == id)
        .map_or(depth, |m| {
            calculation_values(&m.calculation)
                .into_iter()
                .map(|v| {
                    if let ValueSpec::Reference { reference } = v {
                        graph_depth(reference, d, depth + 1)
                    } else {
                        depth + 1
                    }
                })
                .max()
                .unwrap_or(depth + 1)
        })
}

fn history_bytes(c: &Calculation) -> usize {
    fixed_work(1);
    let w = lookback(c) as usize;
    match c {
        Calculation::Change { .. } | Calculation::PercentageChange { .. } => (w + 1) * 16,
        Calculation::RollingAverage { .. } => w * 16,
        Calculation::RollingMinimum { .. } | Calculation::RollingMaximum { .. } => (w + 1) * 32,
        Calculation::RollingRange { .. } => 2 * (w + 1) * 32,
        _ => 0,
    }
}

fn validate_shape(v: &serde_json::Value, kind: &str, p: &str) -> Result<(), RuleError> {
    let object = v.as_object().ok_or_else(|| rule_error(p, "malformed"))?;
    let tag = |field: &str| {
        object
            .get(field)
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| rule_error(&format!("{p}.{field}"), "malformed"))
    };
    let (required, optional): (&[&str], &[&str]) = match kind {
        "document" => (
            &["format", "name", "inputs", "purchase_options"],
            &["series", "measurements", "checkpoints", "exits"],
        ),
        "input" => (&["id", "source", "instrument", "field", "unit"], &["side"]),
        "value" if object.contains_key("reference") => (&["reference"], &[]),
        "value" => (&["value", "unit"], &[]),
        "interval" => (&["start_seconds", "end_seconds"], &[]),
        "checkpoint" => (&["id", "when"], &["during", "remember_side"]),
        "exit" => (&["id", "when"], &["during"]),
        "option" => (&["id", "when"], &["during", "options", "side"]),
        "selector" => match tag("type")? {
            "fixed" => (&["type", "side"], &[]),
            "checkpoint_side" => (&["type", "checkpoint", "relation"], &[]),
            "unique_side" => (&["type"], &[]),
            _ => return Err(rule_error(&format!("{p}.type"), "unsupported_operation")),
        },
        "measurement" => match tag("operation")? {
            "difference" | "absolute_difference" => (&["id", "operation", "left", "right"], &[]),
            "percentage_difference" => (&["id", "operation", "left", "reference"], &[]),
            "change" | "percentage_change" | "rolling_average" | "rolling_minimum"
            | "rolling_maximum" | "rolling_range" => {
                (&["id", "operation", "of", "lookback_seconds"], &[])
            }
            _ => {
                return Err(rule_error(
                    &format!("{p}.operation"),
                    "unsupported_operation",
                ));
            }
        },
        "condition" => match tag("type")? {
            "compare" => (&["type", "left", "comparison", "right"], &[]),
            "all" | "any" => (&["type", "conditions"], &[]),
            "crossed_below" | "crossed_above" => (&["type", "left", "right"], &[]),
            "held_for" => (&["type", "condition", "duration_seconds"], &[]),
            "confirmed_updates" => (&["type", "condition", "count", "count_input"], &[]),
            "checkpoint_reached" => (&["type", "checkpoint"], &[]),
            "after_checkpoint_update" => (&["type", "checkpoint", "count_input"], &[]),
            _ => return Err(rule_error(&format!("{p}.type"), "unsupported_operation")),
        },
        _ => return Err(rule_error(p, "malformed")),
    };
    if object
        .keys()
        .any(|key| !required.contains(&key.as_str()) && !optional.contains(&key.as_str()))
    {
        return Err(rule_error(p, "unknown"));
    }
    for key in required {
        if !object.contains_key(*key) {
            return Err(rule_error(&format!("{p}.{key}"), "malformed"));
        }
    }
    for (key, value) in object {
        let child = match key.as_str() {
            "inputs" => Some(("input", true)),
            "measurements" => Some(("measurement", true)),
            "checkpoints" => Some(("checkpoint", true)),
            "purchase_options" | "options" => Some(("option", true)),
            "exits" => Some(("exit", true)),
            "conditions" => Some(("condition", true)),
            "when" | "condition" => Some(("condition", false)),
            "left" | "right" | "of" => Some(("value", false)),
            "reference" if kind == "measurement" => Some(("value", false)),
            "during" => Some(("interval", false)),
            "remember_side" => Some(("selector", false)),
            "side" if kind == "option" => Some(("selector", false)),
            _ => None,
        };
        if let Some((child, array)) = child {
            let path = format!("{p}.{key}");
            if array {
                let entries = value
                    .as_array()
                    .ok_or_else(|| rule_error(&path, "malformed"))?;
                for (i, value) in entries.iter().enumerate() {
                    validate_shape(value, child, &format!("{path}[{i}]"))?;
                }
            } else {
                validate_shape(value, child, &path)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
fn processing_entries() -> usize {
    FIXED_WORK_PROBES.with(|n| n.get())
        + ENTRY_PROBES.with(|n| n.get())
        + TREE_WORK_PROBES.with(|n| n.get())
        + COPY_WORK_PROBES.with(|n| n.get())
        + CATALOG_PROBES.with(|n| n.get())
        + REGISTRATION_PROBES.with(|n| n.get())
        + ALLOCATION_PROBES.with(|n| n.get())
        + BOOLEAN_CHILD_PROBES.with(|n| n.get())
        + OUTPUT_DISCARD_PROBES.with(|n| n.get())
        + CLEANUP_PROBES.with(|n| n.get())
        + COVERAGE_PROBES.with(|n| n.get())
}

#[cfg(test)]
struct SliceWorkProbe(usize);
#[cfg(test)]
impl Drop for SliceWorkProbe {
    fn drop(&mut self) {
        let work = processing_entries() - self.0;
        MAX_SLICE_WORK.with(|maximum| maximum.set(maximum.get().max(work)));
        assert!(
            work <= 4096,
            "executed record primitives plus library bounds exceeded one slice: {work}"
        );
    }
}

// A record primitive performs one acyclic operation on fixed-width scalars and
// bounded identity fields. Loops, container entries and library movements are
// charged separately at their actual execution sites; see the resource proof.
#[inline]
fn fixed_work(records: usize) {
    #[cfg(test)]
    FIXED_WORK_PROBES.with(|n| n.set(n.get() + records));
    #[cfg(not(test))]
    let _ = records;
}

// Rust 1.100.0 (0ef1bc386): 11 keys/12 edges, minimum 5 non-root keys.
// Paired key/value moves are one entry. Lookup <=11h; split/insert <=62h,
// merge/remove <=77h, including node/edge visits and allocation calls; 80h
// covers either mutation. Re-derive these bounds when changing the toolchain.
#[inline]
fn tree_work(entries: usize, mutation: bool) {
    #[cfg(test)]
    {
        let mut height = 1;
        let mut minimum = 11usize;
        while entries >= minimum {
            height += 1;
            minimum = minimum.saturating_mul(6).saturating_add(5);
        }
        TREE_WORK_PROBES.with(|n| n.set(n.get() + height * if mutation { 80 } else { 11 }));
    }
    #[cfg(not(test))]
    let _ = (entries, mutation);
}

#[inline]
fn tree_clone_work(entries: usize) {
    #[cfg(test)]
    TREE_WORK_PROBES.with(|n| n.set(n.get() + entries + 1 + entries / 5));
    #[cfg(not(test))]
    let _ = entries;
}

#[inline]
fn vector_copy_work(entries: usize) {
    #[cfg(test)]
    COPY_WORK_PROBES.with(|n| n.set(n.get() + entries));
    #[cfg(not(test))]
    let _ = entries;
}

#[inline]
fn vector_growth<T>(values: &Vec<T>) {
    // A growing Vec may relocate every initialized entry, even if realloc stays in place.
    vector_copy_work(
        1 + if values.len() == values.capacity() {
            values.len()
        } else {
            0
        },
    );
}

// Independently count actual entries visited by explicit scans.
#[inline]
fn inspect_entry<T>(_: &T) {
    #[cfg(test)]
    ENTRY_PROBES.with(|n| n.set(n.get() + 1));
}

#[cfg(test)]
std::thread_local! {
    static FIXED_WORK_PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static MAX_SLICE_WORK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static COPY_WORK_PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TREE_WORK_PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static ENTRY_PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    // Actual entries inspected, independent of the continuation's outer allowance.
    static CATALOG_PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static REGISTRATION_PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static ALLOCATION_PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static BOOLEAN_CHILD_PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static OUTPUT_DISCARD_PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static CLEANUP_PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static COVERAGE_PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

// Thread-local accounting isolates controlled tests from the parallel test runner.
#[cfg(test)]
mod heap_probe {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    std::thread_local! {
        static ENABLED: Cell<bool> = const { Cell::new(false) };
        static LIVE: Cell<isize> = const { Cell::new(0) };
        static PEAK: Cell<usize> = const { Cell::new(0) };
    }
    struct Allocator;
    #[global_allocator]
    static ALLOCATOR: Allocator = Allocator;
    fn record(delta: isize) {
        if ENABLED.try_with(Cell::get).unwrap_or(false) {
            LIVE.with(|live| {
                let bytes = live.get() + delta;
                live.set(bytes);
                PEAK.with(|peak| peak.set(peak.get().max(bytes.max(0) as usize)));
            });
        }
    }
    // Delegation preserves System's allocation/layout contract; counters allocate nothing.
    unsafe impl GlobalAlloc for Allocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let pointer = unsafe { System.alloc(layout) };
            if !pointer.is_null() {
                record(layout.size() as isize);
            }
            pointer
        }
        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            let pointer = unsafe { System.alloc_zeroed(layout) };
            if !pointer.is_null() {
                record(layout.size() as isize);
            }
            pointer
        }
        unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
            record(-(layout.size() as isize));
            unsafe { System.dealloc(pointer, layout) };
        }
        unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
            let replacement = unsafe { System.realloc(pointer, layout, size) };
            if !replacement.is_null() {
                record(size as isize - layout.size() as isize);
            }
            replacement
        }
    }
    pub fn live() -> usize {
        LIVE.with(Cell::get).try_into().expect("tracked ownership")
    }
    pub fn measure(work: impl FnOnce()) -> usize {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                ENABLED.with(|enabled| enabled.set(false));
            }
        }
        assert!(!ENABLED.with(|enabled| enabled.replace(true)));
        let _reset = Reset;
        LIVE.with(|live| live.set(0));
        PEAK.with(|peak| peak.set(0));
        work();
        assert_eq!(
            LIVE.with(Cell::get),
            0,
            "measurement must own and release its allocations"
        );
        PEAK.with(Cell::get)
    }
}

#[cfg(test)]
mod controlled_failure_tests {
    use super::*;
    #[test]
    fn intermediate_purchase_yields_within_slice_and_memory_bounds() {
        let mut maximum = 0;
        for (observed, early_gap) in [(false, false), (true, false), (true, true)] {
            for rolling in [false, true] {
                for cooperative in [false, true] {
                    let peak = heap_probe::measure(|| {
                        let text = r#"{"format":2,"name":"Timed purchase","inputs":[{"id":"ask","source":"kalshi","instrument":"current_contract","field":"buyable_ask","unit":"contract_cents","side":"selected_side"}],"purchase_options":[{"id":"buy","side":{"type":"fixed","side":"yes"},"when":{"type":"held_for","duration_seconds":1,"condition":{"type":"compare","left":{"reference":"ask"},"comparison":"less_than","right":{"value":"50","unit":"contract_cents"}}}}]}"#;
                        let mut document: serde_json::Value = serde_json::from_str(text).unwrap();
                        if rolling {
                            document["measurements"] = serde_json::json!([{"id":"average","operation":"rolling_average","of":{"reference":"ask"},"lookback_seconds":1}]);
                            document["purchase_options"][0]["when"] = serde_json::json!({"type":"all","conditions":[
                                {"type":"compare","left":{"reference":"average"},"comparison":"at_most","right":{"value":"55","unit":"contract_cents"}},
                                {"type":"compare","left":{"reference":"average"},"comparison":"at_least","right":{"value":"45","unit":"contract_cents"}}
                            ]});
                        }
                        let mut e = Evaluator::new(
                            ValidatedStrategy::parse(&document.to_string()).unwrap(),
                            RunContext {
                                strategy_version: "v".into(),
                                run_id: "r".into(),
                                go_time: "controlled".into(),
                                series_id: "btc15m".into(),
                                markets: vec![MarketDescriptor {
                                    series_id: "btc15m".into(),
                                    market_id: "m".into(),
                                    contract_id: "c".into(),
                                    open_ms: 1001,
                                    close_ms: 901001,
                                }],
                                bindings: [Side::Yes, Side::No]
                                    .into_iter()
                                    .enumerate()
                                    .map(|(i, side)| BindingDescriptor {
                                        binding_id: i as u32 + 1,
                                        input_id: "ask".into(),
                                        scope: BindingScope::Contract {
                                            market_id: "m".into(),
                                            contract_id: "c".into(),
                                            side,
                                        },
                                    })
                                    .collect(),
                            },
                        )
                        .unwrap();
                        if observed {
                            e.wait_for_data_at_open();
                        }
                        e.begin(AdvanceBatch {
                            received_through_ms: 5000,
                            target_ms: 5000,
                            transactions: vec![
                                NormalizedTransaction {
                                    number: 1,
                                    at_ms: 0,
                                    changes: (1..=2)
                                        .flat_map(|id| {
                                            [
                                                EvidenceChange::Resynchronize {
                                                    binding_id: id,
                                                    value: Decimal(80 * SCALE),
                                                },
                                                EvidenceChange::Validity {
                                                    binding_id: id,
                                                    valid_until_ms: 6000,
                                                    reason: None,
                                                },
                                            ]
                                        })
                                        .collect(),
                                },
                                NormalizedTransaction {
                                    number: 2,
                                    at_ms: 1001,
                                    changes: vec![EvidenceChange::MarketBoundary {
                                        market_id: "m".into(),
                                    }],
                                },
                                NormalizedTransaction {
                                    number: 3,
                                    at_ms: 1002,
                                    changes: vec![EvidenceChange::Observation {
                                        binding_id: 1,
                                        observation_number: 1,
                                        value: Decimal(40 * SCALE),
                                    }],
                                },
                                NormalizedTransaction {
                                    number: 4,
                                    at_ms: if early_gap { 1500 } else { 2500 },
                                    changes: vec![EvidenceChange::Validity {
                                        binding_id: 1,
                                        valid_until_ms: if early_gap { 1500 } else { 2500 },
                                        reason: Some("controlled gap".into()),
                                    }],
                                },
                                NormalizedTransaction {
                                    number: 5,
                                    at_ms: if early_gap { 1600 } else { 2600 },
                                    changes: vec![
                                        EvidenceChange::Resynchronize {
                                            binding_id: 1,
                                            value: Decimal(40 * SCALE),
                                        },
                                        EvidenceChange::Validity {
                                            binding_id: 1,
                                            valid_until_ms: 6000,
                                            reason: None,
                                        },
                                    ],
                                },
                                NormalizedTransaction {
                                    number: 6,
                                    at_ms: if early_gap { 2501 } else { 3501 },
                                    changes: vec![EvidenceChange::Observation {
                                        binding_id: 1,
                                        observation_number: 2,
                                        value: Decimal(60 * SCALE),
                                    }],
                                },
                            ],
                            coverage: (1..=2)
                                .map(|binding_id| CoverageFact {
                                    binding_id,
                                    start_ms: 0,
                                    end_ms: 5000,
                                })
                                .collect(),
                            current_admission: Admission::Allowed,
                        })
                        .unwrap();
                        let mut objective = ObjectiveView {
                            market_id: "m".into(),
                            requested_quantity: 10,
                            confirmed_quantity: 0,
                            locked_side: None,
                            attempt_state: AttemptState::None,
                            safeguards: Safeguards {
                                allowed: true,
                                yes: PriceRange {
                                    minimum: Decimal(0),
                                    maximum: Decimal(50 * SCALE),
                                },
                                no: PriceRange {
                                    minimum: Decimal(0),
                                    maximum: Decimal(50 * SCALE),
                                },
                            },
                            position: None,
                        };
                        let mut actions = 0;
                        MAX_SLICE_WORK.with(|n| n.set(0));
                        loop {
                            let result = if cooperative {
                                e.process_slice_until_actionable(
                                    SliceControl::Continue,
                                    Some(objective.clone()),
                                )
                            } else {
                                e.process_slice(SliceControl::Continue, Some(objective.clone()))
                            };
                            match result {
                                SliceResult::Pending { .. } => (),
                                SliceResult::Actionable(d) => {
                                    actions += 1;
                                    assert_eq!(
                                        d.evaluated_through_ms,
                                        if rolling { 1627 } else { 2002 }
                                    );
                                    assert_eq!(
                                        d.candidate.as_ref().unwrap().ask.price,
                                        Decimal(40 * SCALE)
                                    );
                                    objective.confirmed_quantity = 1;
                                    objective.locked_side = Some(Side::Yes);
                                    objective.attempt_state = AttemptState::Finished;
                                }
                                SliceResult::Complete(d) => {
                                    assert!(d.candidate.is_none());
                                    break;
                                }
                                other => panic!("{other:?}"),
                            }
                        }
                        maximum = maximum.max(MAX_SLICE_WORK.with(|n| n.get()));
                        assert_eq!(actions, usize::from(cooperative && !early_gap));
                    });
                    assert!(peak <= RESERVE, "peak={peak}");
                }
            }
        }
        assert!(maximum <= 4096);
        eprintln!("intermediate purchase maximum actual slice work plus library bound={maximum}");
    }

    #[test]
    fn source_constructor_rejects_oversized_identity_before_allocating_a_copy() {
        let text = r#"{"format":2,"name":"Constructor admission","inputs":[{"id":"price","source":"coinbase","instrument":"btc_usd","field":"last_trade","unit":"usd_per_btc"}],"purchase_options":[{"id":"buy","side":{"type":"fixed","side":"yes"},"when":{"type":"compare","left":{"reference":"price"},"comparison":"greater_than","right":{"value":"1","unit":"usd_per_btc"}}}]}"#;
        let strategy = ValidatedStrategy::parse(text).unwrap();
        let markets = vec![
            MarketDescriptor {
                series_id: "x".repeat(2 * 1024 * 1024),
                market_id: "m".into(),
                contract_id: "c".into(),
                open_ms: 1,
                close_ms: 900001
            };
            3
        ];
        for count in [1, 3] {
            let peak = heap_probe::measure(|| {
                assert!(
                    crate::sources::SourceState::new(&strategy, &markets[..count], &[], &[])
                        .is_err()
                );
            });
            assert!(
                peak < 128 * 1024,
                "Rejected source registration copied unbounded input: {peak}"
            );
            eprintln!("source_rejected_constructor_count={count} peak={peak}");
        }
    }

    #[test]
    fn source_pair_masks_at_binding_cap_remain_within_slice_and_heap_admission() {
        let inputs: Vec<_> = (0..32).map(|i| serde_json::json!({"id":format!("ask_{i}"),"source":"kalshi","instrument":"current_contract","field":"buyable_ask","unit":"contract_cents","side":"selected_side"})).collect();
        let rule = serde_json::json!({"format":2,"name":"Pair maxima","inputs":inputs,"purchase_options":[{"id":"buy","side":{"type":"fixed","side":"yes"},"when":{"type":"compare","left":{"reference":"ask_0"},"comparison":"less_than","right":{"value":"40","unit":"contract_cents"}}}]});
        let markets: Vec<_> = (0..2)
            .map(|i| MarketDescriptor {
                series_id: "btc15m".into(),
                market_id: format!("m{i}"),
                contract_id: format!("c{i}"),
                open_ms: i * 900000 + 1,
                close_ms: (i + 1) * 900000 + 1,
            })
            .collect();
        let mut bindings = Vec::new();
        for (market, m) in markets.iter().enumerate() {
            for input in 0..32 {
                for (n, side) in [Side::Yes, Side::No].into_iter().enumerate() {
                    bindings.push(BindingDescriptor {
                        binding_id: (market * 64 + input * 2 + n) as u32,
                        input_id: format!("ask_{input}"),
                        scope: BindingScope::Contract {
                            market_id: m.market_id.clone(),
                            contract_id: m.contract_id.clone(),
                            side,
                        },
                    });
                }
            }
        }
        let mut changes = Vec::new();
        for b in &bindings {
            changes.push(EvidenceChange::Observation {
                binding_id: b.binding_id,
                observation_number: 1,
                value: Decimal::parse("30").unwrap(),
            });
            changes.push(EvidenceChange::Validity {
                binding_id: b.binding_id,
                valid_until_ms: 0,
                reason: Some("controlled invalid pair".into()),
            });
        }
        let mut e = Evaluator::new(
            ValidatedStrategy::parse(&rule.to_string()).unwrap(),
            RunContext {
                strategy_version: "v".into(),
                run_id: "r".into(),
                go_time: "controlled".into(),
                series_id: "btc15m".into(),
                markets,
                bindings,
            },
        )
        .unwrap();
        e.begin(AdvanceBatch {
            received_through_ms: 0,
            target_ms: 0,
            transactions: vec![NormalizedTransaction {
                number: 1,
                at_ms: 0,
                changes,
            }],
            coverage: vec![],
            current_admission: Admission::Allowed,
        })
        .unwrap();
        let mut maximum = 0;
        loop {
            let before = processing_entries();
            let result = e.process_slice(SliceControl::Continue, None);
            maximum = maximum.max(processing_entries() - before);
            match result {
                SliceResult::Pending { .. } => (),
                SliceResult::Complete(d) => {
                    assert!(d.candidate.is_none());
                    break;
                }
                other => panic!("{other:?}"),
            }
        }
        assert!(e.raw.iter().all(|r| r.value.is_none() && r.number == 1));
        assert!(maximum <= 4096, "{maximum}");
        eprintln!(
            "source_pair_maximum_slice_primitives={maximum}; member_maps_reservation={}",
            2 * tree_bytes::<u32, u8>(128)
        );
    }
    #[test]
    fn constructor_rejects_context_before_duplicating_over_budget_text() {
        let text = r#"{"format":2,"name":"Constructor ownership","inputs":[{"id":"usd","source":"coinbase","instrument":"btc_usd","field":"last_trade","unit":"usd_per_btc"}],"purchase_options":[{"id":"buy","side":{"type":"fixed","side":"yes"},"when":{"type":"compare","left":{"reference":"usd"},"comparison":"greater_than","right":{"value":"1","unit":"usd_per_btc"}}}]}"#;
        let mut nested: serde_json::Value = serde_json::from_str(text).unwrap();
        let condition = nested["purchase_options"][0]["when"].clone();
        let mut option = nested["purchase_options"][0].clone();
        for depth in (0..7).rev() {
            option = serde_json::json!({"id": format!("group_{depth:058}"),
                "when": if depth == 0 {serde_json::json!({"type":"all","conditions":vec![condition.clone(); 494]})} else {condition.clone()},
                "options":[option]});
        }
        nested["purchase_options"] = serde_json::json!([option]);
        let nested = nested.to_string();
        for (text, context_bytes) in [(text, RESERVE - 64 * 1024), (nested.as_str(), 0)] {
            let strategy = ValidatedStrategy::parse(text).unwrap();
            let compiler_peak = heap_probe::measure(|| {
                let plans = condition_plans(&strategy);
                let mut leaves = Vec::new();
                leaf_plans_fn(&strategy.document.purchase_options, &[], &mut leaves);
                drop((plans, leaves));
            });
            assert!(compiler_peak <= compilation_bytes(&strategy));
            eprintln!(
                "compiler peak={compiler_peak}, bound={}",
                compilation_bytes(&strategy)
            );
            drop(strategy);
            let peak = heap_probe::measure(|| {
                let strategy = ValidatedStrategy::parse(text).unwrap();
                let context = RunContext {
                    strategy_version: "fixed".into(),
                    run_id: "x".repeat(if context_bytes == 0 {
                        (RESERVE - strategy.heap_bytes()) / 2 - 1024
                    } else {
                        context_bytes
                    }),
                    go_time: "controlled".into(),
                    series_id: "btc15m".into(),
                    markets: vec![],
                    bindings: vec![],
                };
                assert!(
                    matches!(Evaluator::new(strategy, context), Err(error) if error.code == "resource_limit")
                );
            });
            eprintln!("constructor rejected-context peak={peak}");
            assert!(peak <= RESERVE, "constructor peak {peak} exceeds {RESERVE}");
        }
    }

    #[test]
    fn memory_constructor_streams_supplied_duplicate_and_spare_capacity_bindings() {
        let text = r#"{"format":2,"name":"Supplied ownership","inputs":[{"id":"usd","source":"coinbase","instrument":"btc_usd","field":"last_trade","unit":"usd_per_btc"}],"purchase_options":[{"id":"buy","side":{"type":"fixed","side":"yes"},"when":{"type":"compare","left":{"reference":"usd"},"comparison":"greater_than","right":{"value":"1","unit":"usd_per_btc"}}}]}"#;
        for mode in 0..4 {
            let peak = heap_probe::measure(|| {
                let strategy = ValidatedStrategy::parse(text).unwrap();
                let binding = BindingDescriptor {
                    binding_id: 1,
                    input_id: "usd".into(),
                    scope: BindingScope::Underlying,
                };
                let mut bindings = if mode == 0 || mode == 3 {
                    vec![binding; 60_000]
                } else {
                    let mut bindings = Vec::with_capacity(if mode == 1 { 60_000 } else { 1 });
                    bindings.push(binding);
                    bindings
                };
                if mode == 2 {
                    bindings[0].input_id.reserve_exact(4 * 1024 * 1024);
                }
                if mode == 3 {
                    bindings.last_mut().unwrap().scope = BindingScope::Market {
                        market_id: "unregistered".into(),
                    };
                }
                let result = Evaluator::new(
                    strategy,
                    RunContext {
                        strategy_version: "fixed".into(),
                        run_id: "duplicates".into(),
                        go_time: "controlled".into(),
                        series_id: "btc15m".into(),
                        markets: Vec::new(),
                        bindings,
                    },
                );
                if mode == 3 {
                    assert!(matches!(result, Err(error) if error.code == "unregistered_binding"));
                } else {
                    let evaluator = result.unwrap();
                    assert_eq!(evaluator.raw.len(), 1);
                    assert_eq!(evaluator.context.bindings.len(), 1);
                    assert_eq!(evaluator.context.bindings[0].input_id.capacity(), 3);
                    assert!(evaluator.context.bindings.capacity() <= 4);
                }
            });
            eprintln!("streamed constructor mode={mode}, independently measured peak={peak}");
            assert!(peak <= RESERVE);
        }
    }

    #[test]
    fn memory_latest_return_and_changed_outputs_remain_bounded_on_complete_stop_and_failure() {
        let input_id = format!("usd_{:060}", 0);
        let condition = serde_json::json!({"type":"compare","left":{"reference":input_id},
            "comparison":"greater_than","right":{"value":"0","unit":"usd_per_btc"}});
        let text = serde_json::json!({"format":2,"name":"Returned ownership",
            "inputs":(0..31).map(|n|serde_json::json!({"id":format!("usd_{n:060}"),
                "source":"coinbase","instrument":"btc_usd","field":"last_trade","unit":"usd_per_btc"}))
                .chain(std::iter::once(serde_json::json!({"id":"ask","source":"kalshi",
                    "instrument":"current_contract","field":"buyable_ask","unit":"contract_cents","side":"selected_side"})))
                .collect::<Vec<_>>(),
            "checkpoints":(0..32).map(|n|serde_json::json!({"id":format!("checkpoint_{n:053}"),"when":condition})).collect::<Vec<_>>(),
            "purchase_options":(0..200).map(|n|serde_json::json!({"id":format!("leaf_{n:059}"),
                "side":{"type":"fixed","side":"yes"},"when":condition})).collect::<Vec<_>>()}).to_string();
        let market_id = format!("market_{:0121}", 0);
        let objective = ObjectiveView {
            market_id: market_id.clone(),
            requested_quantity: 10,
            confirmed_quantity: 0,
            locked_side: None,
            attempt_state: AttemptState::None,
            safeguards: Safeguards {
                allowed: true,
                yes: PriceRange {
                    minimum: Decimal(0),
                    maximum: Decimal(100 * SCALE),
                },
                no: PriceRange {
                    minimum: Decimal(0),
                    maximum: Decimal(100 * SCALE),
                },
            },
            position: None,
        };
        // Warm panic reporting's process/thread cache outside evaluator ownership.
        drop(std::panic::catch_unwind(|| {
            panic!("controlled allocator-probe unwind warmup")
        }));
        for terminal in 0..3 {
            let mut inventory = (0, 0, 0, 0, 0);
            let peak = heap_probe::measure(|| {
                let markets = (0..48)
                    .map(|n| MarketDescriptor {
                        series_id: "btc15m".into(),
                        market_id: format!("market_{n:0121}"),
                        contract_id: format!("contract_{n:0119}"),
                        open_ms: 1,
                        close_ms: 900001,
                    })
                    .collect::<Vec<_>>();
                let mut bindings = (0..31)
                    .map(|n| BindingDescriptor {
                        binding_id: n,
                        input_id: format!("usd_{n:060}"),
                        scope: BindingScope::Underlying,
                    })
                    .collect::<Vec<_>>();
                for market in &markets {
                    for side in [Side::Yes, Side::No] {
                        bindings.push(BindingDescriptor {
                            binding_id: bindings.len() as u32,
                            input_id: "ask".into(),
                            scope: BindingScope::Contract {
                                market_id: market.market_id.clone(),
                                contract_id: market.contract_id.clone(),
                                side,
                            },
                        });
                    }
                }
                let mut e = Evaluator::new(
                    ValidatedStrategy::parse(&text).unwrap(),
                    RunContext {
                        strategy_version: "fixed".into(),
                        run_id: "return".into(),
                        go_time: "controlled".into(),
                        series_id: "btc15m".into(),
                        markets,
                        bindings,
                    },
                )
                .unwrap();
                let initial = AdvanceBatch {
                    target_ms: 1,
                    received_through_ms: 1,
                    coverage: vec![],
                    current_admission: Admission::Allowed,
                    transactions: vec![
                        NormalizedTransaction {
                            number: 1,
                            at_ms: 0,
                            changes: (0..127)
                                .map(|binding_id| EvidenceChange::Validity {
                                    binding_id,
                                    valid_until_ms: 100,
                                    reason: None,
                                })
                                .collect(),
                        },
                        NormalizedTransaction {
                            number: 2,
                            at_ms: 1,
                            changes: std::iter::once(EvidenceChange::MarketBoundary {
                                market_id: market_id.clone(),
                            })
                            .chain((0..127).map(|binding_id| EvidenceChange::Observation {
                                binding_id,
                                observation_number: 1,
                                value: Decimal(30 * SCALE),
                            }))
                            .collect(),
                        },
                    ],
                };
                e.begin(initial).unwrap();
                let latest = loop {
                    match e.process_slice(SliceControl::Continue, Some(objective.clone())) {
                        SliceResult::Pending { .. } => (),
                        SliceResult::Complete(d) => break d,
                        other => panic!("{other:?}"),
                    }
                };
                assert_eq!(latest.checkpoints.len(), 32);
                assert_eq!(latest.leaves.len(), 200);
                let mut next = AdvanceBatch {
                    target_ms: if terminal == 2 { 2 } else { 1 },
                    received_through_ms: 2,
                    coverage: vec![],
                    current_admission: Admission::Allowed,
                    transactions: vec![NormalizedTransaction {
                        number: 3,
                        at_ms: 1,
                        changes: vec![EvidenceChange::Validity {
                            binding_id: 126,
                            valid_until_ms: 100,
                            reason: None,
                        }],
                    }],
                };
                let spare = RESERVE - e.metadata_reservation - next.ingress_bytes().unwrap();
                if let EvidenceChange::Validity { reason, .. } =
                    &mut next.transactions[0].changes[0]
                {
                    *reason = Some(String::with_capacity(spare));
                }
                e.begin(next).unwrap();
                if terminal == 2 {
                    e.fail_after_mutation = true;
                }
                if terminal == 2 {
                    loop {
                        match e.process_slice(SliceControl::Continue, Some(objective.clone())) {
                            SliceResult::Pending { .. } => (),
                            SliceResult::Failed { .. } => break,
                            other => panic!("{other:?}"),
                        }
                    }
                    assert!(e.pending.is_some());
                    assert_eq!(e.snapshot().checkpoints, latest.checkpoints);
                } else {
                    loop {
                        assert!(matches!(
                            e.process_slice(SliceControl::Continue, Some(objective.clone())),
                            SliceResult::Pending { .. }
                        ));
                        if e.pending
                            .as_ref()
                            .unwrap()
                            .output
                            .as_ref()
                            .is_some_and(|out| out.stage == 4 && out.index == 16)
                        {
                            break;
                        }
                    }
                    let mut changed = objective.clone();
                    changed.safeguards.allowed = false;
                    loop {
                        assert!(matches!(
                            e.process_slice(SliceControl::Continue, Some(changed.clone())),
                            SliceResult::Pending { .. }
                        ));
                        if e.pending.as_ref().unwrap().discarding_output {
                            break;
                        }
                    }
                    drop(changed);
                    if terminal == 1 {
                        assert_eq!(
                            e.process_slice(SliceControl::Stop, None),
                            SliceResult::Stopped
                        );
                        assert!(e.pending.as_ref().unwrap().output.is_some());
                    } else {
                        loop {
                            match e.process_slice(SliceControl::Continue, Some(objective.clone())) {
                                SliceResult::Pending { .. } => (),
                                SliceResult::Complete(d) => {
                                    assert_eq!(d.candidate, latest.candidate);
                                    assert_eq!(d.leaves, latest.leaves);
                                    assert_eq!(d.checkpoints, latest.checkpoints);
                                    break;
                                }
                                other => panic!("{other:?}"),
                            }
                        }
                    }
                    assert_eq!(e.snapshot().checkpoints, latest.checkpoints);
                }
                inventory = (
                    e.metadata_reservation,
                    spare,
                    heap_probe::live(),
                    latest.progress.capacity(),
                    latest
                        .checkpoints
                        .values()
                        .map(|cp| cp.observations.len())
                        .sum::<usize>(),
                );
            });
            eprintln!(
                "latest-result/changed-output mode={terminal}, independently measured peak={peak}, metadata/diagnostic/live/progress-capacity/observation-count={inventory:?}"
            );
            assert!(
                peak <= RESERVE,
                "ownership peak {peak} exceeds shared reserve"
            );
        }
    }

    #[test]
    fn memory_runtime_scratch_inventory_covers_each_exclusive_phase() {
        let predicate = std::mem::size_of::<Predicate>();
        let numeric = 128
            + 128
            + 2 * std::mem::size_of::<Option<i128>>()
            + 2 * std::mem::size_of::<&ValueSpec>();
        let registration = 2 * (64 + 128 + 128);
        let selection = 2 * (7 + 64 + 1 + 64)
            + 2 * std::mem::size_of::<Side>()
            + 4 * std::mem::size_of::<(Side, Truth)>();
        // Compiled conditions are shallow: Boolean arity never reaches predicate().
        // The maximal non-Boolean payload has two IDs, or one placeholder box plus ID.
        for payload in [128, predicate + 64] {
            for path in [1, 75, 136, 185, 246] {
                let owned = payload + 5 * path + 158;
                assert!(owned <= 8 * (predicate + payload + path));
            }
        }
        let auxiliary = numeric.max(registration).max(selection) + 128 + 2;
        assert!(auxiliary <= 4096);
        eprintln!(
            "scratch inventory Predicate={predicate}, numeric={numeric}, registration={registration}, selection={selection}, auxiliary simultaneous bound={auxiliary}"
        );
    }

    #[test]
    fn source_member_map_reservation_covers_two_simultaneous_masks() {
        let peak = heap_probe::measure(|| {
            let mut validation = std::collections::BTreeMap::<u32, u8>::new();
            let mut application = std::collections::BTreeMap::<u32, u8>::new();
            for n in 0..128 {
                validation.insert(n, 5);
                application.insert(n, 21);
                assert!(
                    heap_probe::live()
                        <= tree_bytes::<u32, u8>(validation.len())
                            + tree_bytes::<u32, u8>(application.len())
                );
            }
            while validation.pop_first().is_some() || application.pop_first().is_some() {
                assert!(
                    heap_probe::live()
                        <= tree_bytes::<u32, u8>(validation.len())
                            + tree_bytes::<u32, u8>(application.len())
                );
            }
        });
        eprintln!(
            "source_member_maps_measured_peak={peak}; reserved={}",
            2 * tree_bytes::<u32, u8>(128)
        );
    }

    #[test]
    fn tree_reservation_covers_measured_insert_clone_remove_and_empty_root() {
        heap_probe::measure(|| {
            let mut map = std::collections::BTreeMap::<(String, usize), Temporal>::new();
            for n in 0..1024 {
                map.insert((format!("condition_{n:04}"), n), Temporal::default());
                assert!(
                    heap_probe::live()
                        <= tree_bytes::<(String, usize), Temporal>(map.len()) + map.len() * 14
                );
            }
            let cloned = map.clone();
            assert!(
                heap_probe::live()
                    <= 2 * (tree_bytes::<(String, usize), Temporal>(1024) + 1024 * 14)
            );
            drop(cloned);
            while map.pop_first().is_some() {
                assert!(
                    heap_probe::live()
                        <= tree_bytes::<(String, usize), Temporal>(map.len()) + map.len() * 14
                );
            }
            assert!(heap_probe::live() > 0, "the empty root remains allocated");
        });
    }

    #[test]
    fn widest_boolean_condition_yields_between_actual_child_lookups() {
        MAX_SLICE_WORK.with(|n| n.set(0));
        for operator in ["all", "any"] {
            let compare = serde_json::json!({"type":"compare","left":{"value":"1","unit":"usd_per_btc"},
                "comparison":"equal_to","right":{"value":"1","unit":"usd_per_btc"}});
            let text = serde_json::json!({"format":2,"name":"Wide Boolean",
                "inputs":[{"id":"usd","source":"coinbase","instrument":"btc_usd","field":"last_trade","unit":"usd_per_btc"}],
                "purchase_options":[{"id":"buy","side":{"type":"fixed","side":"yes"},
                    "when":{"type":operator,"conditions":vec![compare;510]}}]}).to_string();
            let make = || {
                let mut e = Evaluator::new(
                    ValidatedStrategy::parse(&text).unwrap(),
                    RunContext {
                        strategy_version: "fixed".into(),
                        run_id: "boolean".into(),
                        go_time: "controlled".into(),
                        series_id: "btc15m".into(),
                        markets: vec![MarketDescriptor {
                            series_id: "btc15m".into(),
                            market_id: "one".into(),
                            contract_id: "one".into(),
                            open_ms: 1,
                            close_ms: 900001,
                        }],
                        bindings: vec![],
                    },
                )
                .unwrap();
                e.begin(AdvanceBatch {
                    received_through_ms: 1,
                    target_ms: 1,
                    coverage: vec![],
                    current_admission: Admission::Allowed,
                    transactions: vec![NormalizedTransaction {
                        number: 1,
                        at_ms: 1,
                        changes: vec![EvidenceChange::MarketBoundary {
                            market_id: "one".into(),
                        }],
                    }],
                })
                .unwrap();
                e
            };
            let run = |e: &mut Evaluator| {
                let mut children = 0;
                loop {
                    BOOLEAN_CHILD_PROBES.with(|n| n.set(0));
                    let result = e.process_slice(SliceControl::Continue, None);
                    let inspected = BOOLEAN_CHILD_PROBES.with(|n| n.get());
                    assert!(inspected <= 1);
                    children += inspected;
                    match result {
                        SliceResult::Pending { .. } => (),
                        SliceResult::Complete(d) => {
                            assert_eq!(children, 510);
                            return d;
                        }
                        other => panic!("{other:?}"),
                    }
                }
            };
            let expected = run(&mut make());
            let mut yielded = make();
            yielded.yield_each_step = true;
            assert_eq!(run(&mut yielded), expected);
            let mut stopped = make();
            let published = stopped.snapshot().clone();
            loop {
                assert!(matches!(
                    stopped.process_slice(SliceControl::Continue, None),
                    SliceResult::Pending { .. }
                ));
                if stopped
                    .pending
                    .as_ref()
                    .unwrap()
                    .conditions
                    .as_ref()
                    .is_some_and(|c| c.child > 0)
                {
                    break;
                }
            }
            assert_eq!(
                stopped.process_slice(SliceControl::Stop, None),
                SliceResult::Stopped
            );
            assert_eq!(stopped.snapshot(), &published);
        }
        eprintln!(
            "widest_boolean_condition_yields_between_actual_child_lookups maximum observed work plus library bound={}",
            MAX_SLICE_WORK.with(|n| n.get())
        );
    }

    #[test]
    fn staged_allocation_refuses_before_allocating_over_existing_later_nodes() {
        let text = r#"{"format":2,"name":"Staged ownership","inputs":[
            {"id":"ask","source":"kalshi","instrument":"current_contract","field":"buyable_ask","unit":"contract_cents","side":"yes"},
            {"id":"usd","source":"coinbase","instrument":"btc_usd","field":"last_trade","unit":"usd_per_btc"}],
            "measurements":[{"id":"average","operation":"rolling_average","of":{"reference":"ask"},"lookback_seconds":3600},
                {"id":"range","operation":"rolling_range","of":{"reference":"usd"},"lookback_seconds":2700}],
            "purchase_options":[{"id":"buy","side":{"type":"fixed","side":"yes"},"when":{"type":"compare",
                "left":{"reference":"ask"},"comparison":"less_than","right":{"value":"40","unit":"contract_cents"}}}]}"#;
        let peak = heap_probe::measure(|| {
            let market = |id: &str| MarketDescriptor {
                series_id: "btc15m".into(),
                market_id: id.into(),
                contract_id: id.into(),
                open_ms: 1,
                close_ms: 900001,
            };
            let mut e = Evaluator::new(
                ValidatedStrategy::parse(text).unwrap(),
                RunContext {
                    strategy_version: "fixed".into(),
                    run_id: "allocation".into(),
                    go_time: "controlled".into(),
                    series_id: "btc15m".into(),
                    markets: vec![market("one")],
                    bindings: vec![],
                },
            )
            .unwrap();
            assert_eq!(e.allocated_bytes() - RESERVE, 230_400_064);
            e.begin(AdvanceBatch {
                target_ms: 0,
                received_through_ms: 0,
                coverage: vec![],
                current_admission: Admission::Allowed,
                transactions: vec![NormalizedTransaction {
                    number: 1,
                    at_ms: 0,
                    changes: vec![EvidenceChange::RegisterMarket {
                        descriptor: market("two"),
                        bindings: vec![],
                    }],
                }],
            })
            .unwrap();
            loop {
                match e.process_slice(SliceControl::Continue, None) {
                    SliceResult::Pending { .. } => (),
                    SliceResult::Rejected(error) => {
                        assert_eq!(error.code, "resource_limit");
                        break;
                    }
                    other => panic!("{other:?}"),
                }
            }
            assert_eq!(e.context.markets.len(), 1);
            assert_eq!(e.allocated_bytes() - RESERVE, 230_400_064);
            e.begin(AdvanceBatch {
                target_ms: 0,
                received_through_ms: 0,
                coverage: vec![],
                transactions: vec![],
                current_admission: Admission::Allowed,
            })
            .unwrap();
        });
        eprintln!("rejected registration independently measured peak={peak}");
        assert!(peak <= 230_400_064 + RESERVE);
    }

    #[test]
    fn independent_heap_combines_history_catalog_conditions_checkpoints_and_ingress() {
        MAX_SLICE_WORK.with(|n| n.set(0));
        let compare = serde_json::json!({"type":"compare","left":{"reference":format!("usd_{:060}", 0)},
            "comparison":"greater_than","right":{"value":"0","unit":"usd_per_btc"}});
        let mut inputs = (0..31)
            .map(|n| {
                serde_json::json!({"id":format!("usd_{n:060}"),
            "source":"coinbase","instrument":"btc_usd","field":"last_trade","unit":"usd_per_btc"})
            })
            .collect::<Vec<_>>();
        inputs.push(
            serde_json::json!({"id":"ask","source":"kalshi","instrument":"current_contract",
            "field":"buyable_ask","unit":"contract_cents","side":"selected_side"}),
        );
        let mut measurements = (0..31)
            .map(|n| {
                serde_json::json!({"id":format!("difference_{n:053}"),
            "operation":"difference","left":{"reference":format!("usd_{n:060}")},
            "right":{"value":"0","unit":"usd_per_btc"}})
            })
            .collect::<Vec<_>>();
        measurements.push(
            serde_json::json!({"id":"hour_range","operation":"rolling_range",
            "of":{"reference":format!("usd_{:060}", 0)},"lookback_seconds":3600}),
        );
        let text = serde_json::json!({"format":2,"name":"Combined ownership", "inputs":inputs,
            "measurements":measurements,
            "checkpoints":(0..32).map(|n|serde_json::json!({"id":format!("checkpoint_{n:053}"),
                "when":{"type":"confirmed_updates","count":1,"count_input":format!("usd_{:060}", 0),"condition":compare}})).collect::<Vec<_>>(),
            "purchase_options":[{"id":"group","when":{"type":"all","conditions":[compare.clone(),compare.clone()]},"options":(0..120).map(|n|serde_json::json!({
                "id":format!("leaf_{n:059}"),"side":{"type":"unique_side"},"when":compare})).collect::<Vec<_>>()}]}).to_string();
        let peak = heap_probe::measure(|| {
            let strategy = ValidatedStrategy::parse(&text).unwrap();
            assert_eq!(condition_instances(&strategy.document), 1024);
            let markets = (0..128)
                .map(|n| MarketDescriptor {
                    series_id: "btc15m".into(),
                    market_id: format!("market_{n:0121}"),
                    contract_id: format!("contract_{n:0119}"),
                    open_ms: 1,
                    close_ms: 900001,
                })
                .collect::<Vec<_>>();
            let mut bindings = (0..31)
                .map(|n| BindingDescriptor {
                    binding_id: n,
                    input_id: format!("usd_{n:060}"),
                    scope: BindingScope::Underlying,
                })
                .collect::<Vec<_>>();
            for market in markets.iter().take(32) {
                for side in [Side::Yes, Side::No] {
                    bindings.push(BindingDescriptor {
                        binding_id: bindings.len() as u32,
                        input_id: "ask".into(),
                        scope: BindingScope::Contract {
                            market_id: market.market_id.clone(),
                            contract_id: market.contract_id.clone(),
                            side,
                        },
                    });
                }
            }
            let context = RunContext {
                strategy_version: "fixed".into(),
                run_id: "combined".into(),
                go_time: "controlled".into(),
                series_id: "btc15m".into(),
                markets,
                bindings,
            };
            let mut e = Evaluator::new(strategy, context).unwrap();
            assert_eq!(e.raw.len() + e.series.len(), 127);
            // Isolate ownership from the separately tested one-hour clock; no history/result is invented.
            e.ready_at = Some(0);
            let mut changes = vec![EvidenceChange::MarketBoundary {
                market_id: format!("market_{:0121}", 0),
            }];
            for id in 0..95 {
                changes.push(EvidenceChange::Observation {
                    binding_id: id,
                    observation_number: 1,
                    value: Decimal::parse("30").unwrap(),
                });
            }
            let mut batch = AdvanceBatch {
                received_through_ms: 1,
                target_ms: 1,
                coverage: vec![],
                current_admission: Admission::Allowed,
                transactions: vec![
                    NormalizedTransaction {
                        number: 1,
                        at_ms: 0,
                        changes: (0..95)
                            .map(|id| EvidenceChange::Validity {
                                binding_id: id,
                                valid_until_ms: 100,
                                reason: None,
                            })
                            .collect(),
                    },
                    NormalizedTransaction {
                        number: 2,
                        at_ms: 1,
                        changes,
                    },
                ],
            };
            // One nonessential binding carries the largest admitted owned diagnostic.
            let remaining = RESERVE - e.metadata_reservation - batch.ingress_bytes().unwrap();
            if let EvidenceChange::Validity { reason, .. } = &mut batch.transactions[0].changes[94]
            {
                *reason = Some("x".repeat(remaining));
            }
            let history = e.allocated_bytes() - RESERVE;
            assert_eq!(history, 230_400_064);
            e.begin(batch).unwrap();
            loop {
                match e.process_slice(SliceControl::Continue, None) {
                    SliceResult::Pending { .. } => (),
                    SliceResult::Complete(d) => {
                        assert_eq!(d.checkpoints.len(), 32);
                        assert_eq!(d.leaves.len(), 120);
                        assert!(d.candidate.is_none());
                        break;
                    }
                    other => panic!("{other:?}"),
                }
            }
            assert_eq!(e.truths.len(), 1024);
            assert_eq!(e.continuities.len(), 1024);
            assert_eq!(e.temporal.len(), 32);
            let mut discarded = 0;
            let mut maximum = 0;
            for _ in 0..2 {
                e.begin(AdvanceBatch {
                    received_through_ms: 1,
                    target_ms: 1,
                    coverage: vec![],
                    transactions: vec![],
                    current_admission: Admission::Allowed,
                })
                .unwrap();
                loop {
                    OUTPUT_DISCARD_PROBES.with(|n| n.set(0));
                    let result = e.process_slice(SliceControl::Continue, None);
                    let entries = OUTPUT_DISCARD_PROBES.with(|n| n.get());
                    discarded += entries;
                    maximum = maximum.max(entries);
                    assert!(entries <= 7);
                    assert_eq!(e.snapshot().checkpoints.len(), 32);
                    match result {
                        SliceResult::Pending { .. } => (),
                        SliceResult::Complete(d) => {
                            assert_eq!(d.checkpoints.len(), 32);
                            break;
                        }
                        other => panic!("{other:?}"),
                    }
                }
            }
            assert!(discarded >= 32 * 96);
            assert_eq!(maximum, 7);
        });
        eprintln!(
            "combined independently measured heap peak={peak}, history=230400064, non-history ceiling={RESERVE}"
        );
        assert!(peak <= 230_400_064 + RESERVE);
        eprintln!(
            "independent_heap_combines_history_catalog_conditions_checkpoints_and_ingress maximum observed work plus library bound={}",
            MAX_SLICE_WORK.with(|n| n.get())
        );
    }

    #[test]
    fn resolved_dependencies_share_diamonds_and_preserve_the_last_input_bit() {
        let inputs = (0..32)
            .map(|i| {
                serde_json::json!({
                    "id":format!("input_{i}"),"source":"kalshi","instrument":"current_contract",
                    "field":"buyable_ask","unit":"contract_cents",
                    "side":if i == 0 { "selected_side" } else { "yes" }
                })
            })
            .collect::<Vec<_>>();
        let measurements = (0..10)
            .rev()
            .map(|i| {
                let (left, right) = if i == 0 {
                    ("input_0".to_string(), "input_31".to_string())
                } else {
                    (format!("node_{}", i - 1), format!("node_{}", i - 1))
                };
                serde_json::json!({"id":format!("node_{i}"),"operation":"difference",
                "left":{"reference":left},"right":{"reference":right}})
            })
            .collect::<Vec<_>>();
        let text = serde_json::json!({"format":2,"name":"Shared dependencies", "inputs":inputs,
            "measurements":measurements,"purchase_options":[{"id":"buy",
                "side":{"type":"fixed","side":"yes"},"when":{"type":"compare",
                    "left":{"reference":"node_9"},"comparison":"equal_to",
                    "right":{"value":"0","unit":"contract_cents"}}}]})
        .to_string();
        let strategy = ValidatedStrategy::parse(&text).unwrap();
        for i in 0..10 {
            let reference = format!("node_{i}");
            let value = ValueSpec::Reference {
                reference: reference.clone(),
            };
            for input in 0..32 {
                assert_eq!(
                    strategy.value_depends(&value, &format!("input_{input}")),
                    input == 0 || input == 31
                );
            }
            assert!(strategy.numeric_selected(&reference));
            assert!(strategy.numeric_info[&reference].market);
        }
        assert!(!strategy.value_depends(
            &ValueSpec::Literal {
                value: "1".into(),
                unit: RuleUnit::ContractCents
            },
            "input_0"
        ));
    }
    #[test]
    fn numerical_continuity_uses_the_concrete_preopen_market() {
        let strategy = ValidatedStrategy::parse(r#"{"format":2,"name":"Concrete continuity",
            "inputs":[{"id":"ask","source":"kalshi","instrument":"current_contract","field":"buyable_ask","unit":"contract_cents","side":"yes"}],
            "measurements":[{"id":"adjusted","operation":"difference","left":{"reference":"ask"},"right":{"value":"1","unit":"contract_cents"}}],
            "purchase_options":[{"id":"buy","side":{"type":"fixed","side":"yes"},"when":{"type":"compare","left":{"reference":"adjusted"},"comparison":"less_than","right":{"value":"40","unit":"contract_cents"}}}]}"#).unwrap();
        let mut e = Evaluator::new(
            strategy,
            RunContext {
                strategy_version: "immutable".into(),
                run_id: "continuity".into(),
                go_time: "controlled".into(),
                series_id: "btc15m".into(),
                markets: ["one", "two"]
                    .into_iter()
                    .map(|id| MarketDescriptor {
                        series_id: "btc15m".into(),
                        market_id: id.into(),
                        contract_id: id.into(),
                        open_ms: 1,
                        close_ms: 900001,
                    })
                    .collect(),
                bindings: ["one", "two"]
                    .into_iter()
                    .enumerate()
                    .map(|(index, id)| BindingDescriptor {
                        binding_id: index as u32,
                        input_id: "ask".into(),
                        scope: BindingScope::Contract {
                            market_id: id.into(),
                            contract_id: id.into(),
                            side: Side::Yes,
                        },
                    })
                    .collect(),
            },
        )
        .unwrap();
        e.market = Some("one".into());
        for raw in &mut e.raw {
            raw.value = Some(30 * SCALE);
            raw.valid_until = 100;
        }
        e.raw[1].covered_previous = true;
        let batch = AdvanceBatch {
            received_through_ms: 0,
            target_ms: 0,
            transactions: vec![],
            coverage: vec![],
            current_admission: Admission::Allowed,
        };
        for index in 0..e.series.len() {
            e.compute_node(index, &batch);
        }
        assert!(
            !e.series
                .iter()
                .find(|s| s.market.as_deref() == Some("one"))
                .unwrap()
                .continuous
        );
        assert!(
            e.series
                .iter()
                .find(|s| s.market.as_deref() == Some("two"))
                .unwrap()
                .continuous
        );
    }

    #[test]
    fn expanded_ancestor_conditions_obey_the_exact_state_cap() {
        let compare = serde_json::json!({"type":"compare","left":{"reference":"ask"},"comparison":"less_than","right":{"value":"40","unit":"contract_cents"}});
        let mut value = serde_json::json!({"format":2,"name":"Expanded conditions",
            "inputs":[{"id":"ask","source":"kalshi","instrument":"current_contract","field":"buyable_ask","unit":"contract_cents","side":"selected_side"}],
            "purchase_options":[{"id":"group","when":{"type":"all","conditions":[compare.clone(),compare.clone()]},
            "options":(0..128).map(|n|serde_json::json!({"id":format!("leaf_{n}"),"side":{"type":"unique_side"},"when":compare})).collect::<Vec<_>>()}]});
        let valid = ValidatedStrategy::parse(&value.to_string()).unwrap();
        assert_eq!(condition_instances(&valid.document), 1024);
        value["purchase_options"][0]["options"]
            .as_array_mut()
            .unwrap()
            .push(
                serde_json::json!({"id":"one_more","side":{"type":"unique_side"},"when":compare}),
            );
        assert_eq!(
            ValidatedStrategy::parse(&value.to_string()).unwrap_err()[0].code,
            "resource_limit"
        );
    }
    #[test]
    fn condition_and_output_continuations_preserve_results_stop_and_latest_objective() {
        let text = serde_json::json!({"format":2,"name":"Many eligible leaves",
            "inputs":[{"id":"ask","source":"kalshi","instrument":"current_contract",
                "field":"buyable_ask","unit":"contract_cents","side":"selected_side"}],
            "purchase_options":(0..200).map(|n|serde_json::json!({"id":format!("buy_{n}"),
                "side":{"type":"fixed","side":"yes"},"when":{"type":"compare",
                "left":{"reference":"ask"},"comparison":"less_than",
                "right":{"value":"40","unit":"contract_cents"}}})).collect::<Vec<_>>()})
        .to_string();
        let make = || {
            Evaluator::new(
                ValidatedStrategy::parse(&text).unwrap(),
                RunContext {
                    strategy_version: "immutable".into(),
                    run_id: "continuations".into(),
                    go_time: "controlled".into(),
                    series_id: "btc15m".into(),
                    markets: vec![MarketDescriptor {
                        series_id: "btc15m".into(),
                        market_id: "one".into(),
                        contract_id: "contract".into(),
                        open_ms: 1,
                        close_ms: 900001,
                    }],
                    bindings: [Side::Yes, Side::No]
                        .into_iter()
                        .enumerate()
                        .map(|(n, side)| BindingDescriptor {
                            binding_id: n as u32,
                            input_id: "ask".into(),
                            scope: BindingScope::Contract {
                                market_id: "one".into(),
                                contract_id: "contract".into(),
                                side,
                            },
                        })
                        .collect(),
                },
            )
            .unwrap()
        };
        let input = || AdvanceBatch {
            target_ms: 1,
            received_through_ms: 1,
            coverage: vec![],
            current_admission: Admission::Allowed,
            transactions: vec![
                NormalizedTransaction {
                    number: 1,
                    at_ms: 0,
                    changes: vec![EvidenceChange::Validity {
                        binding_id: 0,
                        valid_until_ms: 100,
                        reason: None,
                    }],
                },
                NormalizedTransaction {
                    number: 2,
                    at_ms: 1,
                    changes: vec![
                        EvidenceChange::MarketBoundary {
                            market_id: "one".into(),
                        },
                        EvidenceChange::Observation {
                            binding_id: 0,
                            observation_number: 1,
                            value: Decimal::parse("30").unwrap(),
                        },
                    ],
                },
            ],
        };
        let measured_peak = heap_probe::measure(|| {
            let mut evaluator = make();
            let mut batch = input();
            let remaining =
                RESERVE - evaluator.metadata_reservation - batch.ingress_bytes().unwrap();
            if let EvidenceChange::Validity { reason, .. } = &mut batch.transactions[0].changes[0] {
                *reason = Some("x".repeat(remaining));
            }
            evaluator.begin(batch).unwrap();
            loop {
                match evaluator.process_slice(SliceControl::Continue, None) {
                    SliceResult::Pending { .. } => (),
                    SliceResult::Complete(_) => break,
                    other => panic!("{other:?}"),
                }
            }
        });
        eprintln!("independent exact-boundary peak={measured_peak}");
        assert!(
            measured_peak <= RESERVE,
            "combined non-history peak {measured_peak} exceeds {RESERVE}"
        );
        let mut admission = make();
        let allowance = RESERVE - admission.metadata_reservation;
        let packet = |extra| {
            let mut batch = input();
            let overhead = batch.ingress_bytes().unwrap();
            if let EvidenceChange::Validity { reason, .. } = &mut batch.transactions[0].changes[0] {
                *reason = Some(String::with_capacity(allowance - overhead + extra));
            }
            batch
        };
        let before = admission.snapshot().clone();
        assert_eq!(
            admission.begin(packet(1)).unwrap_err().code,
            "resource_limit"
        );
        assert_eq!(admission.snapshot(), &before);
        let exact = packet(0);
        assert_eq!(
            exact.ingress_bytes().unwrap() + admission.metadata_reservation,
            RESERVE
        );
        admission.begin(exact).unwrap();
        assert_eq!(
            admission.process_slice(SliceControl::Stop, None),
            SliceResult::Stopped
        );
        eprintln!(
            "metadata reservation={}, exact combined ingress allowance={allowance}",
            admission.metadata_reservation
        );
        let objective = ObjectiveView {
            market_id: "one".into(),
            requested_quantity: 10,
            confirmed_quantity: 0,
            locked_side: None,
            attempt_state: AttemptState::None,
            safeguards: Safeguards {
                allowed: true,
                yes: PriceRange {
                    minimum: Decimal::parse("0").unwrap(),
                    maximum: Decimal::parse("100").unwrap(),
                },
                no: PriceRange {
                    minimum: Decimal::parse("0").unwrap(),
                    maximum: Decimal::parse("100").unwrap(),
                },
            },
            position: None,
        };
        let drain = |e: &mut Evaluator, o: &ObjectiveView| {
            for _ in 0..100_000 {
                match e.process_slice(SliceControl::Continue, Some(o.clone())) {
                    SliceResult::Pending { .. } => (),
                    SliceResult::Complete(d) => return d,
                    other => panic!("{other:?}"),
                }
            }
            panic!("continuation did not finish");
        };
        let mut ordinary = make();
        ordinary.begin(input()).unwrap();
        let expected = drain(&mut ordinary, &objective);
        assert_eq!(expected.candidate.as_ref().unwrap().option_id, "buy_0");
        assert_eq!(expected.leaves.len(), 200);
        let mut yielded = make();
        yielded.yield_each_step = true;
        yielded.begin(input()).unwrap();
        assert_eq!(drain(&mut yielded, &objective), expected);
        for stage in 0..6 {
            let mut e = make();
            let before = e.snapshot().clone();
            e.begin(input()).unwrap();
            loop {
                assert!(matches!(
                    e.process_slice(SliceControl::Continue, Some(objective.clone())),
                    SliceResult::Pending { .. }
                ));
                let p = e.pending.as_ref().unwrap();
                if if stage >= 2 {
                    p.cleaning && p.finished.is_some()
                } else if stage == 1 {
                    p.output.as_ref().is_some_and(|o| o.index > 0)
                } else {
                    p.conditions.as_ref().is_some_and(|c| c.step > 0)
                } {
                    break;
                }
            }
            assert_eq!(e.snapshot(), &before);
            if stage >= 4 {
                let mut blocked = objective.clone();
                blocked.safeguards.allowed = false;
                OUTPUT_DISCARD_PROBES.with(|n| n.set(0));
                while !e.pending.as_ref().unwrap().discarding_output {
                    assert!(matches!(
                        e.process_slice(SliceControl::Continue, Some(blocked.clone())),
                        SliceResult::Pending { .. }
                    ));
                }
                assert!(OUTPUT_DISCARD_PROBES.with(|n| n.get()) <= 16);
                if stage == 4 {
                    // Returning to the original objective must rebuild a partially discarded result.
                    assert_eq!(drain(&mut e, &objective), expected);
                } else {
                    assert_eq!(
                        e.process_slice(SliceControl::Stop, None),
                        SliceResult::Stopped
                    );
                    assert_eq!(e.snapshot(), &before);
                }
            } else if stage == 1 || stage == 2 {
                let mut blocked = objective.clone();
                blocked.safeguards.allowed = false;
                assert!(drain(&mut e, &blocked).candidate.is_none());
            } else {
                assert_eq!(
                    e.process_slice(SliceControl::Stop, Some(objective.clone())),
                    SliceResult::Stopped
                );
                assert_eq!(e.snapshot(), &before);
            }
        }
        for during_cleanup in [false, true] {
            for regress_during_disposal in [false, true] {
                for extra_yields in [false, true] {
                    let mut e = make();
                    e.yield_each_step = extra_yields;
                    e.begin(input()).unwrap();
                    loop {
                        assert!(matches!(
                            e.process_slice(SliceControl::Continue, Some(objective.clone())),
                            SliceResult::Pending { .. }
                        ));
                        let pending = e.pending.as_ref().unwrap();
                        if if during_cleanup {
                            pending.cleaning && pending.finished.is_some()
                        } else {
                            pending.output.as_ref().is_some_and(|o| o.index >= 100)
                        } {
                            break;
                        }
                    }
                    let mut filled = objective.clone();
                    filled.confirmed_quantity = 4;
                    filled.locked_side = Some(Side::Yes);
                    filled.attempt_state = AttemptState::Finished;
                    assert!(matches!(
                        e.process_slice(SliceControl::Continue, Some(filled.clone())),
                        SliceResult::Pending { .. }
                    ));
                    if regress_during_disposal {
                        // Observe the fill while discarding, then supply the stale pre-fill view.
                        assert!(matches!(
                            e.process_slice(SliceControl::Continue, Some(filled.clone())),
                            SliceResult::Pending { .. }
                        ));
                        assert!(e.pending.as_ref().unwrap().discarding_output);
                        let blocked = drain(&mut e, &objective);
                        assert_eq!(blocked.leaves.len(), 200);
                        assert!(blocked.candidate.is_none());
                    } else {
                        let reduced = drain(&mut e, &filled);
                        let candidate = reduced.candidate.unwrap();
                        assert_eq!(candidate.remaining_quantity, 6);
                        assert_eq!(candidate.side, Side::Yes);
                    }
                    let next = || AdvanceBatch {
                        target_ms: 1,
                        received_through_ms: 1,
                        coverage: vec![],
                        transactions: vec![],
                        current_admission: Admission::Allowed,
                    };
                    e.begin(next()).unwrap();
                    assert!(drain(&mut e, &objective).candidate.is_none());
                    let mut opposite = filled.clone();
                    opposite.locked_side = Some(Side::No);
                    e.begin(next()).unwrap();
                    assert!(drain(&mut e, &opposite).candidate.is_none());
                    e.begin(next()).unwrap();
                    let recovered = drain(&mut e, &filled);
                    assert_eq!(recovered.candidate.unwrap().remaining_quantity, 6);
                }
            }
        }
    }
    #[test]
    fn processing_maxima_compose_with_deep_priority_equal_times_and_extra_yields() {
        MAX_SLICE_WORK.with(|n| n.set(0));
        let gate = serde_json::json!({"type":"compare","left":{"reference":"ask"},
            "comparison":"less_than","right":{"value":"40","unit":"contract_cents"}});
        let compare = serde_json::json!({"type":"compare","left":{"reference":"measurement_63"},
            "comparison":"less_than","right":{"value":"0","unit":"percent"}});
        let leaves = (0..60)
            .map(|n| {
                serde_json::json!({"id":format!("leaf_{n}"),
            "side":{"type":"unique_side"},"when":compare})
            })
            .collect::<Vec<_>>();
        let mut option = serde_json::json!({"id":"group_6","when":gate,"options":leaves});
        for n in (0..6).rev() {
            option = serde_json::json!({"id":format!("group_{n}"),"when":gate,"options":[option]});
        }
        let mut inputs = (0..31)
            .map(|n| {
                serde_json::json!({"id":format!("usd_{n}"),
            "source":"coinbase","instrument":"btc_usd","field":"last_trade","unit":"usd_per_btc"})
            })
            .collect::<Vec<_>>();
        inputs.push(
            serde_json::json!({"id":"ask","source":"kalshi","instrument":"current_contract",
            "field":"buyable_ask","unit":"contract_cents","side":"selected_side"}),
        );
        let text = serde_json::json!({"format":2,"name":"Combined processing maxima","inputs":inputs,
            "measurements":(0..64).map(|n|serde_json::json!({"id":format!("measurement_{n}"),
                "operation":"percentage_difference","left":{"reference":"usd_0"},
                "reference":{"value":"999999999999.999999","unit":"usd_per_btc"}})).collect::<Vec<_>>(),
            "checkpoints":(0..32).map(|n|serde_json::json!({"id":format!("checkpoint_{n}"),
                "when":{"type":"confirmed_updates","count":1,"count_input":"usd_0","condition":compare}})).collect::<Vec<_>>(),
            "purchase_options":[option]}).to_string();
        let context = RunContext {
            strategy_version: "fixed".into(),
            run_id: "processing".into(),
            go_time: "controlled".into(),
            series_id: "btc15m".into(),
            markets: (0..128)
                .map(|n| MarketDescriptor {
                    series_id: "btc15m".into(),
                    market_id: format!("market_{n:0121}"),
                    contract_id: format!("contract_{n:0119}"),
                    open_ms: 1,
                    close_ms: 900001,
                })
                .collect(),
            bindings: vec![],
        };
        let mut context = context;
        context.bindings = (0..30)
            .map(|n| BindingDescriptor {
                binding_id: n,
                input_id: format!("usd_{n}"),
                scope: BindingScope::Underlying,
            })
            .collect();
        for m in context.markets.iter().take(17) {
            for side in [Side::Yes, Side::No] {
                context.bindings.push(BindingDescriptor {
                    binding_id: context.bindings.len() as u32,
                    input_id: "ask".into(),
                    scope: BindingScope::Contract {
                        market_id: m.market_id.clone(),
                        contract_id: m.contract_id.clone(),
                        side,
                    },
                });
            }
        }
        let strategy = ValidatedStrategy::parse(&text).unwrap();
        assert_eq!(condition_instances(&strategy.document), 1024);
        let make = || {
            let mut e = Evaluator::new(strategy.clone(), context.clone()).unwrap();
            assert_eq!(e.raw.len() + e.series.len(), 128);
            // This test isolates a maximal processing tick; startup clock behavior has public tests.
            e.ready_at = Some(0);
            e
        };
        let mut changes = vec![EvidenceChange::MarketBoundary {
            market_id: context.markets[0].market_id.clone(),
        }];
        for b in &context.bindings {
            changes.push(EvidenceChange::Observation {
                binding_id: b.binding_id,
                observation_number: 1,
                value: Decimal::parse(
                    if matches!(b.scope, BindingScope::Contract { side: Side::No, .. }) {
                        "70"
                    } else {
                        "30"
                    },
                )
                .unwrap(),
            });
        }
        let batch = AdvanceBatch {
            received_through_ms: 2,
            target_ms: 2,
            coverage: context
                .bindings
                .iter()
                .map(|b| CoverageFact {
                    binding_id: b.binding_id,
                    start_ms: 0,
                    end_ms: 2,
                })
                .collect(),
            transactions: vec![
                NormalizedTransaction {
                    number: 1,
                    at_ms: 0,
                    changes: context
                        .bindings
                        .iter()
                        .map(|b| EvidenceChange::Validity {
                            binding_id: b.binding_id,
                            valid_until_ms: 10,
                            reason: None,
                        })
                        .collect(),
                },
                NormalizedTransaction {
                    number: 2,
                    at_ms: 1,
                    changes,
                },
                NormalizedTransaction {
                    number: 3,
                    at_ms: 1,
                    changes: vec![EvidenceChange::Observation {
                        binding_id: 0,
                        observation_number: 2,
                        value: Decimal::parse("20").unwrap(),
                    }],
                },
                NormalizedTransaction {
                    number: 4,
                    at_ms: 1,
                    changes: vec![EvidenceChange::Observation {
                        binding_id: 0,
                        observation_number: 3,
                        value: Decimal::parse("30").unwrap(),
                    }],
                },
            ],
            current_admission: Admission::Allowed,
        };
        let objective = ObjectiveView {
            market_id: context.markets[0].market_id.clone(),
            requested_quantity: 10,
            confirmed_quantity: 0,
            locked_side: None,
            attempt_state: AttemptState::Finished,
            safeguards: Safeguards {
                allowed: true,
                yes: PriceRange {
                    minimum: Decimal::parse("0").unwrap(),
                    maximum: Decimal::parse("100").unwrap(),
                },
                no: PriceRange {
                    minimum: Decimal::parse("0").unwrap(),
                    maximum: Decimal::parse("100").unwrap(),
                },
            },
            position: None,
        };
        let drain = |e: &mut Evaluator| loop {
            match e.process_slice(SliceControl::Continue, Some(objective.clone())) {
                SliceResult::Pending { .. } => (),
                SliceResult::Complete(d) => break d,
                other => panic!("{other:?}"),
            }
        };
        let mut ordinary = make();
        ordinary.begin(batch.clone()).unwrap();
        let expected = drain(&mut ordinary);
        assert_eq!(expected.checkpoints.len(), 32);
        assert_eq!(expected.leaves.len(), 60);
        assert_eq!(expected.candidate.as_ref().unwrap().remaining_quantity, 10);
        let mut extra = make();
        extra.yield_each_step = true;
        extra.begin(batch.clone()).unwrap();
        assert_eq!(drain(&mut extra), expected);
        let mut stopped = make();
        stopped.begin(batch).unwrap();
        assert!(matches!(
            stopped.process_slice(SliceControl::Continue, Some(objective)),
            SliceResult::Pending { .. }
        ));
        assert_eq!(
            stopped.process_slice(SliceControl::Stop, None),
            SliceResult::Stopped
        );
        eprintln!(
            "processing combined128numeric1024condition128market depth8 equal-time max={}",
            MAX_SLICE_WORK.with(|n| n.get())
        );
    }

    #[test]
    fn repeated_registration_resumes_in_validation_and_application() {
        MAX_SLICE_WORK.with(|n| n.set(0));
        let text = serde_json::json!({
            "format":2,"name":"Registration continuation",
            "inputs":[{"id":"ask","source":"kalshi","instrument":"current_contract",
                "field":"buyable_ask","unit":"contract_cents","side":"selected_side"}],
            "purchase_options":[{"id":"buy","side":{"type":"fixed","side":"yes"},
                "when":{"type":"compare","left":{"reference":"ask"},
                    "comparison":"less_than","right":{"value":"40","unit":"contract_cents"}}}]
        })
        .to_string();
        let markets = (0..64)
            .map(|n| MarketDescriptor {
                series_id: "btc15m".into(),
                market_id: format!("market_{n}"),
                contract_id: format!("contract_{n}"),
                open_ms: 1,
                close_ms: 900001,
            })
            .collect::<Vec<_>>();
        let bindings = markets
            .iter()
            .enumerate()
            .flat_map(|(n, m)| {
                [Side::Yes, Side::No]
                    .into_iter()
                    .enumerate()
                    .map(move |(i, side)| BindingDescriptor {
                        binding_id: (n * 2 + i) as u32,
                        input_id: "ask".into(),
                        scope: BindingScope::Contract {
                            market_id: m.market_id.clone(),
                            contract_id: m.contract_id.clone(),
                            side,
                        },
                    })
            })
            .collect::<Vec<_>>();
        let context = RunContext {
            strategy_version: "immutable".into(),
            run_id: "registration".into(),
            go_time: "controlled".into(),
            series_id: "btc15m".into(),
            markets: markets.clone(),
            bindings: bindings.clone(),
        };
        let make =
            || Evaluator::new(ValidatedStrategy::parse(&text).unwrap(), context.clone()).unwrap();
        let batch = |repetitions| AdvanceBatch {
            target_ms: 0,
            received_through_ms: 0,
            coverage: vec![],
            current_admission: Admission::Allowed,
            transactions: vec![NormalizedTransaction {
                number: 1,
                at_ms: 0,
                changes: (0..repetitions)
                    .map(|_| EvidenceChange::RegisterMarket {
                        descriptor: markets[0].clone(),
                        bindings: bindings.clone(),
                    })
                    .collect(),
            }],
        };
        let mut reference = make();
        reference.begin(batch(1)).unwrap();
        let compact = loop {
            match reference.process_slice(SliceControl::Continue, None) {
                SliceResult::Pending { .. } => (),
                SliceResult::Complete(d) => break d,
                other => panic!("{other:?}"),
            }
        };
        let mut e = make();
        let before = e.snapshot().clone();
        let input = batch(100);
        assert!(input.ingress_bytes().unwrap() < RESERVE);
        e.begin(input).unwrap();
        let mut maximum = 0;
        let mut total = 0;
        let mut phases = BTreeSet::new();
        let mut cleanup_total = 0;
        let mut cleanup_maximum = 0;
        loop {
            REGISTRATION_PROBES.with(|n| n.set(0));
            CLEANUP_PROBES.with(|n| n.set(0));
            let result = e.process_slice(SliceControl::Continue, None);
            let probes = REGISTRATION_PROBES.with(|n| n.get());
            let cleanup = CLEANUP_PROBES.with(|n| n.get());
            cleanup_total += cleanup;
            cleanup_maximum = cleanup_maximum.max(cleanup);
            assert!(cleanup <= 256);
            maximum = maximum.max(probes);
            total += probes;
            assert!(
                probes <= 4096,
                "registration scan entries in one slice: {probes}"
            );
            match result {
                SliceResult::Pending { phase, .. } => {
                    assert_eq!(e.snapshot(), &before);
                    if probes > 0 {
                        phases.insert(phase);
                    }
                }
                SliceResult::Complete(d) => {
                    assert_eq!(d, compact);
                    break;
                }
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(phases, BTreeSet::from(["validating", "evaluating"]));
        assert!(total > 1_000_000);
        assert_eq!(cleanup_total, 12_901 + 64 + 128 + 128);
        eprintln!("cleanup entries total={cleanup_total}, maximum per slice={cleanup_maximum}");
        for phase in phases {
            let mut stopped = make();
            stopped.begin(batch(100)).unwrap();
            loop {
                if matches!(stopped.process_slice(SliceControl::Continue,None),
                    SliceResult::Pending {phase:p,..} if p==phase)
                {
                    break;
                }
            }
            assert_eq!(
                stopped.process_slice(SliceControl::Stop, None),
                SliceResult::Stopped
            );
            assert_eq!(stopped.snapshot(), &before);
        }
        eprintln!("registration entries total={total}, maximum per slice={maximum}");
        eprintln!(
            "repeated_registration_resumes_in_validation_and_application maximum observed work plus library bound={}",
            MAX_SLICE_WORK.with(|n| n.get())
        );
    }
    #[test]
    fn admitted_allocation_scans_resume_and_stop_before_publication() {
        let text = serde_json::json!({
            "format": 2, "name": "Allocation budget",
            "inputs": [{"id":"ask","source":"kalshi","instrument":"current_contract",
                "field":"buyable_ask","unit":"contract_cents","side":"selected_side"}],
            "measurements": (0..62).map(|n| serde_json::json!({
                "id":format!("node_{n}"),"operation":"difference",
                "left":{"reference":"ask"},"right":{"value":"1","unit":"contract_cents"}
            })).collect::<Vec<_>>(),
            "purchase_options":[{"id":"buy","side":{"type":"fixed","side":"yes"},
                "when":{"type":"compare","left":{"reference":"ask"},
                    "comparison":"less_than","right":{"value":"40","unit":"contract_cents"}}}]
        })
        .to_string();
        let make = || {
            Evaluator::new(
                ValidatedStrategy::parse(&text).unwrap(),
                RunContext {
                    strategy_version: "immutable".into(),
                    run_id: "allocation".into(),
                    go_time: "controlled".into(),
                    series_id: "btc15m".into(),
                    markets: vec![MarketDescriptor {
                        series_id: "btc15m".into(),
                        market_id: "one".into(),
                        contract_id: "contract_one".into(),
                        open_ms: 1,
                        close_ms: 900001,
                    }],
                    bindings: [Side::Yes, Side::No]
                        .into_iter()
                        .enumerate()
                        .map(|(n, side)| BindingDescriptor {
                            binding_id: n as u32 + 1,
                            input_id: "ask".into(),
                            scope: BindingScope::Contract {
                                market_id: "one".into(),
                                contract_id: "contract_one".into(),
                                side,
                            },
                        })
                        .collect(),
                },
            )
            .unwrap()
        };
        let batch = || AdvanceBatch {
            received_through_ms: 0,
            target_ms: 0,
            transactions: vec![],
            coverage: vec![],
            current_admission: Admission::Allowed,
        };
        let mut stopped = make();
        let before = stopped.snapshot().clone();
        stopped.begin(batch()).unwrap();
        ALLOCATION_PROBES.with(|n| n.set(0));
        assert!(matches!(
            stopped.process_slice(SliceControl::Continue, None),
            SliceResult::Pending {
                phase: "staging",
                ..
            }
        ));
        assert!(ALLOCATION_PROBES.with(|n| n.get()) > 0);
        assert_eq!(
            stopped.process_slice(SliceControl::Stop, None),
            SliceResult::Stopped
        );
        assert_eq!(stopped.snapshot(), &before);

        let mut e = make();
        assert_eq!(e.series.len(), 124);
        e.begin(batch()).unwrap();
        let mut total = 0;
        let mut maximum = 0;
        let compact = loop {
            ALLOCATION_PROBES.with(|n| n.set(0));
            let result = e.process_slice(SliceControl::Continue, None);
            let probes = ALLOCATION_PROBES.with(|n| n.get());
            maximum = maximum.max(probes);
            total += probes;
            assert!(
                probes <= 4096,
                "actual allocation entries inspected: {probes}"
            );
            match result {
                SliceResult::Pending { .. } => assert_eq!(e.snapshot(), &before),
                SliceResult::Complete(d) => {
                    assert!(d.candidate.is_none());
                    assert_eq!(e.series.len(), 124);
                    break d;
                }
                other => panic!("{other:?}"),
            }
        };
        assert!(total > 4096, "fixture must require multiple slices");
        eprintln!(
            "maximum_allocation_entry_probes_per_slice={maximum}, total_allocation_entry_probes={total}"
        );
        let mut e = make();
        let mut dense = batch();
        dense.received_through_ms = 1;
        dense.coverage = (0..4097)
            .map(|_| CoverageFact {
                binding_id: 2,
                start_ms: 0,
                end_ms: 1,
            })
            .collect();
        e.begin(dense).unwrap();
        let mut catalog_total = 0;
        let mut maximum_combined = 0;
        loop {
            CATALOG_PROBES.with(|n| n.set(0));
            ALLOCATION_PROBES.with(|n| n.set(0));
            COVERAGE_PROBES.with(|n| n.set(0));
            let result = e.process_slice(SliceControl::Continue, None);
            let catalog = CATALOG_PROBES.with(|n| n.get());
            catalog_total += catalog;
            let probes =
                catalog + ALLOCATION_PROBES.with(|n| n.get()) + COVERAGE_PROBES.with(|n| n.get());
            maximum_combined = maximum_combined.max(probes);
            assert!(probes <= 4096);
            match result {
                SliceResult::Pending { .. } => assert_eq!(e.snapshot(), &before),
                SliceResult::Complete(d) => {
                    assert_eq!(d, compact);
                    break;
                }
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(catalog_total, 8194);
        let accepted = e.snapshot().clone();
        let mut rejected = batch();
        rejected.received_through_ms = 1;
        rejected.coverage = (0..4097)
            .map(|_| CoverageFact {
                binding_id: 2,
                start_ms: 0,
                end_ms: 1,
            })
            .collect();
        rejected.coverage.push(CoverageFact {
            binding_id: 999,
            start_ms: 0,
            end_ms: 1,
        });
        e.begin(rejected).unwrap();
        loop {
            match e.process_slice(SliceControl::Continue, None) {
                SliceResult::Pending { .. } => assert_eq!(e.snapshot(), &accepted),
                SliceResult::Rejected(error) => {
                    assert_eq!(error.code, "invalid_coverage");
                    break;
                }
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(e.snapshot(), &accepted);
        e.begin(batch()).unwrap();
        loop {
            match e.process_slice(SliceControl::Continue, None) {
                SliceResult::Pending { .. } => (),
                SliceResult::Complete(d) => {
                    assert_eq!(d.progress, accepted.progress);
                    assert_eq!(d.checkpoints, accepted.checkpoints);
                    assert_eq!(d.leaves, accepted.leaves);
                    assert!(d.candidate.is_none());
                    break;
                }
                other => panic!("{other:?}"),
            }
        }
        eprintln!(
            "catalog_entry_probes={catalog_total}, maximum_combined_scan_probes_per_slice={maximum_combined}"
        );
    }
    #[test]
    fn admitted_coverage_scan_must_fit_the_slice_budget() {
        let text = r#"{"format":2,"name":"Coverage budget","inputs":[{"id":"price","source":"coinbase","instrument":"btc_usd","field":"last_trade","unit":"usd_per_btc"}],"purchase_options":[{"id":"buy","side":{"type":"fixed","side":"yes"},"when":{"type":"compare","left":{"reference":"price"},"comparison":"greater_than","right":{"value":"1","unit":"usd_per_btc"}}}]}"#;
        let mut e = Evaluator::new(
            ValidatedStrategy::parse(text).unwrap(),
            RunContext {
                strategy_version: "immutable".into(),
                run_id: "budget".into(),
                go_time: "controlled".into(),
                series_id: "btc15m".into(),
                markets: vec![],
                bindings: vec![BindingDescriptor {
                    binding_id: 1,
                    input_id: "price".into(),
                    scope: BindingScope::Underlying,
                }],
            },
        )
        .unwrap();
        let mut coverage = vec![
            CoverageFact {
                binding_id: 1,
                start_ms: 1,
                end_ms: 2
            };
            4096
        ];
        coverage.push(CoverageFact {
            binding_id: 1,
            start_ms: 0,
            end_ms: 2,
        });
        let b = AdvanceBatch {
            received_through_ms: 2,
            target_ms: 1,
            transactions: vec![
                NormalizedTransaction {
                    number: 1,
                    at_ms: 0,
                    changes: vec![EvidenceChange::Validity {
                        binding_id: 1,
                        valid_until_ms: 3,
                        reason: None,
                    }],
                },
                NormalizedTransaction {
                    number: 2,
                    at_ms: 0,
                    changes: vec![EvidenceChange::Observation {
                        binding_id: 1,
                        observation_number: 1,
                        value: Decimal::parse("100").unwrap(),
                    }],
                },
            ],
            coverage,
            current_admission: Admission::Allowed,
        };
        assert!(b.ingress_bytes().unwrap() < RESERVE);
        let mut reference = Evaluator::new(e.strategy.clone(), e.context.clone()).unwrap();
        let mut stopped = Evaluator::new(e.strategy.clone(), e.context.clone()).unwrap();
        stopped.begin(b.clone()).unwrap();
        loop {
            COVERAGE_PROBES.with(|n| n.set(0));
            assert!(matches!(
                stopped.process_slice(SliceControl::Continue, None),
                SliceResult::Pending { .. }
            ));
            if COVERAGE_PROBES.with(|n| n.get()) != 0 {
                break;
            }
        }
        let published = stopped.snapshot().clone();
        assert_eq!(
            stopped.process_slice(SliceControl::Stop, None),
            SliceResult::Stopped
        );
        assert_eq!(stopped.snapshot(), &published);
        let mut compact = b.clone();
        compact.coverage = vec![compact.coverage.pop().unwrap()];
        reference.begin(compact).unwrap();
        let expected = loop {
            match reference.process_slice(SliceControl::Continue, None) {
                SliceResult::Pending { .. } => (),
                SliceResult::Complete(d) => break d,
                other => panic!("{other:?}"),
            }
        };
        e.begin(b).unwrap();
        let mut maximum = 0;
        loop {
            COVERAGE_PROBES.with(|n| n.set(0));
            let result = e.process_slice(SliceControl::Continue, None);
            let probes = COVERAGE_PROBES.with(|n| n.get());
            maximum = maximum.max(probes);
            assert!(
                probes <= 4096,
                "one slice inspected {probes} coverage/change entries; other primitive work is additional"
            );
            match result {
                SliceResult::Pending { .. } => assert!(e.snapshot().candidate.is_none()),
                SliceResult::Complete(d) => {
                    assert_eq!(d, expected);
                    println!("maximum_coverage_entry_probes_per_slice={maximum}");
                    break;
                }
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn reserved_history_writes_only_arriving_cells_and_matches_dense_oracle() {
        for operation in ["rolling_average", "change", "percentage_change"] {
            let c: Calculation = serde_json::from_value(serde_json::json!({
                "operation": operation, "of": {"reference":"price"}, "lookback_seconds":1
            }))
            .unwrap();
            let mut h = History::new(&c).unwrap();
            let capacity = h.ring.capacity();
            assert!(capacity >= 1000);
            assert!(h.ring.is_empty());
            let mut cells = Vec::new();
            for tick in 0..3000 {
                let value = (i128::from(tick % 7) + 1) * SCALE;
                let before = h.ring.len();
                let mut steps = 0;
                loop {
                    steps += 1;
                    if h.push_step(&c, Some(value), tick).unwrap() {
                        break;
                    }
                }
                assert_eq!(steps, 5);
                assert_eq!(h.ring.capacity(), capacity);
                assert_eq!(h.ring.len(), (before + 1).min(h.ring_len));
                cells.push(value);
                let at = tick + 1;
                let current = 10 * SCALE;
                let expected = if at < 1000 {
                    None
                } else {
                    let window = &cells[cells.len() - 1000..];
                    Some(match operation {
                        "rolling_average" => divide_even(window.iter().sum(), 1000).unwrap(),
                        "change" => current - window[0],
                        _ => divide_even((current - window[0]) * 100 * SCALE, window[0]).unwrap(),
                    })
                };
                assert_eq!(
                    h.result(&c, Some(current), at),
                    expected,
                    "{operation} at {at}"
                );
            }
        }
        let c: Calculation = serde_json::from_value(serde_json::json!({
            "operation":"rolling_average", "of":{"reference":"price"}, "lookback_seconds":3600
        }))
        .unwrap();
        let h = History::new(&c).unwrap();
        assert_eq!(h.ring_len, 3_600_000);
        assert!(h.ring.capacity() >= 3_600_000);
        assert!(h.ring.is_empty());
    }

    #[test]
    fn extrema_mass_removal_resumes_one_entry_at_a_time_and_matches_dense_windows() {
        for operation in ["rolling_minimum", "rolling_maximum", "rolling_range"] {
            let calculation: Calculation = serde_json::from_value(serde_json::json!({
                "operation":operation,"of":{"reference":"price"},"lookback_seconds":1
            }))
            .unwrap();
            let mut history = History::new(&calculation).unwrap();
            let capacities = (history.minimum.capacity(), history.maximum.capacity());
            let mut dense = Vec::new();
            let mut longest_insertion = 0;
            for tick in 0..3000 {
                let value = if tick == 1000 {
                    -1
                } else {
                    i128::from(tick + 1)
                };
                let value = if operation == "rolling_maximum" {
                    -value
                } else {
                    value
                };
                dense.push(value);
                let mut steps = 0;
                loop {
                    let before = history.minimum.len() + history.maximum.len();
                    let done = history.push_step(&calculation, Some(value), tick).unwrap();
                    let after = history.minimum.len() + history.maximum.len();
                    assert!(before.abs_diff(after) <= 1);
                    steps += 1;
                    if done {
                        break;
                    }
                }
                longest_insertion = longest_insertion.max(steps);
                assert_eq!(
                    (history.minimum.capacity(), history.maximum.capacity()),
                    capacities
                );
                let expected = if tick < 999 {
                    None
                } else {
                    let window = &dense[dense.len() - 1000..];
                    let minimum = *window.iter().min().unwrap();
                    let maximum = *window.iter().max().unwrap();
                    Some(match operation {
                        "rolling_minimum" => minimum,
                        "rolling_maximum" => maximum,
                        _ => maximum - minimum,
                    })
                };
                assert_eq!(history.result(&calculation, None, tick + 1), expected);
            }
            assert!(
                longest_insertion >= 1005,
                "{operation}: {longest_insertion}"
            );
        }
    }

    #[test]
    fn terminal_cleanup_drains_catalog_and_coverage_before_returning() {
        MAX_SLICE_WORK.with(|n| n.set(0));
        let text = r#"{"format":2,"name":"Terminal cleanup","inputs":[{"id":"price","source":"coinbase","instrument":"btc_usd","field":"last_trade","unit":"usd_per_btc"}],"purchase_options":[{"id":"buy","side":{"type":"fixed","side":"yes"},"when":{"type":"compare","left":{"reference":"price"},"comparison":"greater_than","right":{"value":"1","unit":"usd_per_btc"}}}]}"#;
        let make = || {
            Evaluator::new(
                ValidatedStrategy::parse(text).unwrap(),
                RunContext {
                    strategy_version: "fixed".into(),
                    run_id: "cleanup".into(),
                    go_time: "controlled".into(),
                    series_id: "btc15m".into(),
                    markets: (0..128)
                        .map(|n| MarketDescriptor {
                            series_id: "btc15m".into(),
                            market_id: format!("{n:0128}"),
                            contract_id: format!("{n:0128}"),
                            open_ms: 1,
                            close_ms: 900001,
                        })
                        .collect(),
                    bindings: vec![BindingDescriptor {
                        binding_id: 1,
                        input_id: "price".into(),
                        scope: BindingScope::Underlying,
                    }],
                },
            )
            .unwrap()
        };
        let batch = |invalid| {
            let mut coverage = vec![
                CoverageFact {
                    binding_id: 1,
                    start_ms: 0,
                    end_ms: 1
                };
                4097
            ];
            if invalid {
                coverage.last_mut().unwrap().binding_id = 2;
            }
            AdvanceBatch {
                received_through_ms: 1,
                target_ms: 0,
                transactions: vec![],
                coverage,
                current_admission: Admission::Allowed,
            }
        };
        for invalid in [false, true] {
            let mut results = vec![];
            for extra_yields in [false, true] {
                let mut e = make();
                e.yield_each_step = extra_yields;
                let before = e.snapshot().clone();
                e.begin(batch(invalid)).unwrap();
                let mut cleanup_total = 0;
                let mut cleanup_slices = 0;
                let result = loop {
                    let before_entries = CLEANUP_PROBES.with(|n| n.get());
                    let result = e.process_slice(SliceControl::Continue, None);
                    let entries = CLEANUP_PROBES.with(|n| n.get()) - before_entries;
                    assert!(entries <= if extra_yields { 1 } else { 256 });
                    cleanup_total += entries;
                    cleanup_slices += usize::from(entries > 0);
                    if matches!(result, SliceResult::Pending { .. }) {
                        assert_eq!(e.snapshot(), &before);
                    } else {
                        break result;
                    }
                };
                assert_eq!(cleanup_total, 4097 + 128 + 1 + 1);
                assert!(cleanup_slices > 1);
                assert!(e.pending.is_none());
                if invalid {
                    assert_eq!(result, SliceResult::Rejected(evidence("invalid_coverage")));
                    assert_eq!(e.snapshot(), &before);
                    e.begin(batch(false)).unwrap();
                    loop {
                        match e.process_slice(SliceControl::Continue, None) {
                            SliceResult::Pending { .. } => (),
                            SliceResult::Complete(_) => break,
                            other => panic!("{other:?}"),
                        }
                    }
                }
                results.push(result);
            }
            assert_eq!(results[0], results[1]);
            let mut stopped = make();
            let before = stopped.snapshot().clone();
            stopped.begin(batch(invalid)).unwrap();
            loop {
                let result = stopped.process_slice(SliceControl::Continue, None);
                assert!(matches!(result, SliceResult::Pending { .. }));
                if stopped
                    .pending
                    .as_ref()
                    .is_some_and(|p| p.cleaning && p.batch.coverage.len() < 4097)
                {
                    break;
                }
            }
            assert_eq!(
                stopped.process_slice(SliceControl::Stop, None),
                SliceResult::Stopped
            );
            assert_eq!(stopped.snapshot(), &before);
        }
        eprintln!(
            "terminal_cleanup_drains_catalog_and_coverage_before_returning maximum observed work plus library bound={}",
            MAX_SLICE_WORK.with(|n| n.get())
        );
    }

    #[test]
    fn unexpected_post_mutation_failure_is_terminal_and_keeps_published_snapshot() {
        let text = r#"{"format":2,"name":"Fault test","inputs":[{"id":"underlying","source":"coinbase","instrument":"btc_usd","field":"last_trade","unit":"usd_per_btc"}],"purchase_options":[{"id":"buy","side":{"type":"fixed","side":"yes"},"when":{"type":"compare","left":{"reference":"underlying"},"comparison":"greater_than","right":{"value":"1","unit":"usd_per_btc"}}}]}"#;
        let strategy = ValidatedStrategy::parse(text).unwrap();
        let context = RunContext {
            strategy_version: "immutable".into(),
            run_id: "fault".into(),
            go_time: "controlled".into(),
            series_id: "btc15m".into(),
            markets: vec![],
            bindings: vec![BindingDescriptor {
                binding_id: 1,
                input_id: "underlying".into(),
                scope: BindingScope::Underlying,
            }],
        };
        let mut e = Evaluator::new(strategy, context).unwrap();
        let old = e.snapshot().clone();
        e.begin(AdvanceBatch {
            received_through_ms: 1000,
            target_ms: 1000,
            transactions: vec![],
            coverage: vec![],
            current_admission: Admission::Allowed,
        })
        .unwrap();
        e.fail_after_mutation = true;
        let failure = SliceResult::Failed {
            code: "internal_evaluation_failure",
        };
        loop {
            let result = e.process_slice(SliceControl::Continue, None);
            if matches!(result, SliceResult::Pending { .. }) {
                continue;
            }
            assert_eq!(result, failure);
            break;
        }
        assert_eq!(e.snapshot(), &old);
        assert_eq!(e.strategy.json(), text);
        assert_eq!(e.process_slice(SliceControl::Continue, None), failure);
        assert_eq!(
            e.begin(AdvanceBatch {
                received_through_ms: 1001,
                target_ms: 1001,
                transactions: vec![],
                coverage: vec![],
                current_admission: Admission::Allowed
            })
            .unwrap_err()
            .code,
            "internal_evaluation_failure"
        );
    }

    #[test]
    fn quiet_span_fast_forward_matches_millisecond_oracle_exactly() {
        let held_strategy = r#"{
            "format": 2,
            "name": "Held for with expiry",
            "inputs": [{
                "id": "ask",
                "source": "kalshi",
                "instrument": "current_contract",
                "field": "buyable_ask",
                "unit": "contract_cents",
                "side": "selected_side"
            }],
            "purchase_options": [{
                "id": "buy_held",
                "during": { "start_seconds": 10, "end_seconds": 60 },
                "side": { "type": "fixed", "side": "yes" },
                "when": {
                    "type": "held_for",
                    "duration_seconds": 5,
                    "condition": {
                        "type": "compare",
                        "left": { "reference": "ask" },
                        "comparison": "at_most",
                        "right": { "value": "35", "unit": "contract_cents" }
                    }
                }
            }]
        }"#;

        let make_run = |json: &str, disable_skip: bool| -> ((Vec<Decision>, String), usize) {
            let strategy = ValidatedStrategy::parse(json).unwrap();
            let has_bid = strategy
                .source_requirements()
                .iter()
                .any(|r| r.field == "bid");
            let market = MarketDescriptor {
                series_id: "btc15m".into(),
                market_id: "M1".into(),
                contract_id: "M1-C".into(),
                open_ms: 1_000,
                close_ms: 901_000,
            };
            let mut bindings = vec![
                BindingDescriptor {
                    binding_id: 1,
                    input_id: strategy
                        .source_requirements()
                        .iter()
                        .find(|r| r.field == "buyable_ask")
                        .unwrap()
                        .input_id
                        .clone(),
                    scope: BindingScope::Contract {
                        market_id: "M1".into(),
                        contract_id: "M1-C".into(),
                        side: Side::Yes,
                    },
                },
                BindingDescriptor {
                    binding_id: 2,
                    input_id: strategy
                        .source_requirements()
                        .iter()
                        .find(|r| r.field == "buyable_ask")
                        .unwrap()
                        .input_id
                        .clone(),
                    scope: BindingScope::Contract {
                        market_id: "M1".into(),
                        contract_id: "M1-C".into(),
                        side: Side::No,
                    },
                },
            ];
            if has_bid {
                bindings.push(BindingDescriptor {
                    binding_id: 3,
                    input_id: "selected_side_bid".into(),
                    scope: BindingScope::Contract {
                        market_id: "M1".into(),
                        contract_id: "M1-C".into(),
                        side: Side::Yes,
                    },
                });
                bindings.push(BindingDescriptor {
                    binding_id: 4,
                    input_id: "selected_side_bid".into(),
                    scope: BindingScope::Contract {
                        market_id: "M1".into(),
                        contract_id: "M1-C".into(),
                        side: Side::No,
                    },
                });
            }
            // A long run carries bindings for many other markets; they must not disable the skip.
            let mut markets = vec![market];
            for n in 2..=17i64 {
                let market_id = format!("M{n}");
                for (input, side) in bindings
                    .iter()
                    .take(if has_bid { 4 } else { 2 })
                    .map(|b| match &b.scope {
                        BindingScope::Contract { side, .. } => (b.input_id.clone(), *side),
                        _ => unreachable!(),
                    })
                    .collect::<Vec<_>>()
                {
                    bindings.push(BindingDescriptor {
                        binding_id: bindings.len() as u32 + 1,
                        input_id: input,
                        scope: BindingScope::Contract {
                            market_id: market_id.clone(),
                            contract_id: format!("{market_id}-C"),
                            side,
                        },
                    });
                }
                markets.push(MarketDescriptor {
                    series_id: "btc15m".into(),
                    contract_id: format!("{market_id}-C"),
                    market_id,
                    open_ms: 1_000 + (n - 1) * 900_000,
                    close_ms: 901_000 + (n - 1) * 900_000,
                });
            }
            // The traded market comes last, so the skip must handle bindings past the 32nd.
            bindings.rotate_left(if has_bid { 4 } else { 2 });
            markets.rotate_left(1);
            assert!(bindings.len() > 32);
            let context = RunContext {
                strategy_version: "v1".into(),
                run_id: "oracle".into(),
                go_time: "controlled".into(),
                series_id: "btc15m".into(),
                markets,
                bindings,
            };
            let has_exits = strategy.exit_bid().is_some();
            let mut eval = Evaluator::new(strategy, context).unwrap();
            eval.disable_quiet_skip = disable_skip;
            let range = PriceRange {
                minimum: Decimal::parse("1").unwrap(),
                maximum: Decimal::parse("99").unwrap(),
            };
            let mut obj = ObjectiveView {
                market_id: "M1".into(),
                requested_quantity: 1,
                confirmed_quantity: 0,
                locked_side: None,
                attempt_state: AttemptState::None,
                safeguards: Safeguards {
                    allowed: true,
                    yes: range.clone(),
                    no: range,
                },
                position: None,
            };
            let cov = |end: u64| -> Vec<CoverageFact> {
                (1..=if has_bid { 4 } else { 2 })
                    .map(|id| CoverageFact {
                        binding_id: id,
                        start_ms: 0,
                        end_ms: end,
                    })
                    .collect()
            };
            let mut tx_num = 1u64;
            let mut obs = 1u64;
            let mut next_tx = |at_ms: u64, changes: Vec<EvidenceChange>| {
                let t = NormalizedTransaction {
                    number: tx_num,
                    at_ms,
                    changes,
                };
                tx_num += 1;
                t
            };
            let mut price_changes = |ya: &str, na: &str, yb: &str, nb: &str, until: u64| {
                let mut ch = vec![
                    EvidenceChange::Observation {
                        binding_id: 1,
                        observation_number: obs,
                        value: Decimal::parse(ya).unwrap(),
                    },
                    EvidenceChange::Validity {
                        binding_id: 1,
                        valid_until_ms: until,
                        reason: None,
                    },
                    EvidenceChange::Observation {
                        binding_id: 2,
                        observation_number: obs,
                        value: Decimal::parse(na).unwrap(),
                    },
                    EvidenceChange::Validity {
                        binding_id: 2,
                        valid_until_ms: until,
                        reason: None,
                    },
                ];
                if has_bid {
                    ch.push(EvidenceChange::Observation {
                        binding_id: 3,
                        observation_number: obs,
                        value: Decimal::parse(yb).unwrap(),
                    });
                    ch.push(EvidenceChange::Validity {
                        binding_id: 3,
                        valid_until_ms: until,
                        reason: None,
                    });
                    ch.push(EvidenceChange::Observation {
                        binding_id: 4,
                        observation_number: obs,
                        value: Decimal::parse(nb).unwrap(),
                    });
                    ch.push(EvidenceChange::Validity {
                        binding_id: 4,
                        valid_until_ms: until,
                        reason: None,
                    });
                }
                obs += 1;
                ch
            };
            let txs = vec![
                next_tx(
                    1_000,
                    vec![EvidenceChange::MarketBoundary {
                        market_id: "M1".into(),
                    }],
                ),
                next_tx(5_000, price_changes("30", "72", "28", "70", 40_000)),
                // Expiry boundary test around 40_000, fresh quote at 45_000, then reversal ticks
                next_tx(45_000, price_changes("52", "50", "50", "48", 90_000)),
                next_tx(62_000, price_changes("28", "74", "52", "46", 125_000)),
            ];
            eval.begin(AdvanceBatch {
                received_through_ms: 70_000,
                target_ms: 70_000,
                transactions: txs,
                coverage: cov(70_000),
                current_admission: Admission::Allowed,
            })
            .unwrap();

            let mut decisions = Vec::new();
            let mut slices = 0usize;
            loop {
                slices += 1;
                let complete = match eval
                    .process_slice_until_actionable(SliceControl::Continue, Some(obj.clone()))
                {
                    SliceResult::Pending { .. } => continue,
                    SliceResult::Actionable(d) => {
                        decisions.push(d);
                        false
                    }
                    SliceResult::Complete(d) => {
                        decisions.push(d);
                        true
                    }
                    other => panic!("unexpected slice result: {other:?}"),
                };
                // Fill each order at once, as the engine's records would show it.
                if let Some(order) = decisions.last().unwrap().candidate.as_ref()
                    && has_exits
                {
                    obj.confirmed_quantity = 1;
                    obj.locked_side = Some(order.side);
                    obj.attempt_state = AttemptState::Finished;
                    obj.safeguards.allowed = false;
                    obj.position = (!order.exit).then_some(Position {
                        quantity: 1,
                        entry_price: order.ask.price,
                    });
                }
                if complete {
                    break;
                }
            }
            let state = format!("{:?} {:?}", eval.raw, eval.continuities);
            ((decisions, state), slices)
        };

        for (json, min_ratio) in [
            (include_str!("../../../examples/learning.json"), 20usize),
            (
                include_str!("../../../examples/reversal-2tick.json"),
                20usize,
            ),
            (held_strategy, 2usize),
        ] {
            let (oracle, oracle_slices) = make_run(json, true);
            let (fast, fast_slices) = make_run(json, false);
            assert_eq!(
                fast, oracle,
                "quiet-span fast-forward must match 1ms oracle bit-for-bit"
            );
            assert!(
                fast_slices * min_ratio < oracle_slices,
                "expected >{min_ratio}x fewer slices (fast={fast_slices}, oracle={oracle_slices})"
            );
        }

        // An open position with an exit is never skipped over: bought at 30 at 11 s, its bid is
        // 28, then 50 at 45 s and 52 at 62 s, and 125 s is past the end.
        let gain = |least: &str| {
            format!(
                r#"{{"type":"compare","left":{{"reference":"position_gain"}},"comparison":"at_least","right":{{"value":"{least}","unit":"contract_cents"}}}}"#
            )
        };
        let any_bid = r#"{"type":"compare","left":{"reference":"selected_side_bid"},"comparison":"at_least","right":{"value":"1","unit":"contract_cents"}}"#;
        let cases: [(String, [u32; 2], Option<u64>); 5] = [
            (gain("20"), [0, 900], Some(45_000)),
            // Time alone fires it, at its window's first millisecond.
            (any_bid.into(), [50, 60], Some(51_000)),
            (
                format!(
                    r#"{{"type":"held_for","duration_seconds":3,"condition":{}}}"#,
                    gain("20")
                ),
                [0, 900],
                Some(48_000),
            ),
            (gain("22"), [0, 900], Some(62_000)),
            (gain("23"), [0, 900], None),
        ];
        let check = |(when, during, sold_at): (String, [u32; 2], Option<u64>)| {
            let input = |id: &str, field: &str| {
                format!(
                    r#"{{"id":"{id}","source":"kalshi","instrument":"current_contract","field":"{field}","unit":"contract_cents","side":"selected_side"}}"#
                )
            };
            let json = format!(
                r#"{{"format":2,"name":"Exit","inputs":[{},{}],"purchase_options":[{{"id":"buy","during":{{"start_seconds":10,"end_seconds":60}},"side":{{"type":"fixed","side":"yes"}},"when":{{"type":"compare","left":{{"reference":"ask"}},"comparison":"at_most","right":{{"value":"35","unit":"contract_cents"}}}}}}],"exits":[{{"id":"out","during":{{"start_seconds":{},"end_seconds":{}}},"when":{when}}}]}}"#,
                input("ask", "buyable_ask"),
                input("selected_side_bid", "bid"),
                during[0],
                during[1]
            );
            let (oracle, oracle_slices) = make_run(&json, true);
            let (fast, fast_slices) = make_run(&json, false);
            assert_eq!(fast, oracle, "{when} {during:?}");
            let orders = |exit: bool| {
                fast.0
                    .iter()
                    .filter(|d| d.candidate.as_ref().is_some_and(|c| c.exit == exit))
                    .map(|d| d.evaluated_through_ms)
                    .collect::<Vec<_>>()
            };
            assert_eq!(orders(false).len(), 1);
            assert_eq!(orders(true), Vec::from_iter(sold_at), "{when} {during:?}");
            assert!(
                fast_slices * 2 < oracle_slices,
                "{fast_slices} {oracle_slices}"
            );
        };
        std::thread::scope(|scope| {
            for case in cases {
                scope.spawn(move || check(case));
            }
        });
    }
}

impl Evaluator {
    fn value_identity(&self, value: &ValueSpec, side: Side) -> Option<ValueIdentity> {
        fixed_work(1);
        let ValueSpec::Reference { reference } = value else {
            return None;
        };
        let raw = self.raw_state(reference, self.market.as_deref(), side)?;
        Some(ValueIdentity {
            binding_id: raw.descriptor.binding_id,
            value_transaction: raw.value_transaction,
            number: raw.number,
        })
    }
    fn witness_truth(&self, path: &str, side: Option<Side>) -> Truth {
        vector_copy_work(path.len());
        tree_work(self.truths.len(), false);
        self.truths
            .get(&(path.to_string(), if side == Some(Side::No) { 1 } else { 0 }))
            .copied()
            .unwrap_or(Truth::Unavailable)
    }
    fn witness_step(&self, out: &mut DecisionCursor) -> bool {
        fixed_work(1);
        if !out.primary_emitted {
            let leaf = out
                .primary_leaf
                .or(out.primary_unavailable_leaf)
                .unwrap_or(0);
            let plan_index = self.strategy.document.checkpoints.len() + leaf;
            let plan = &self.condition_plans[plan_index];
            if !out.primary_initialized {
                let mut side = out
                    .result
                    .leaves
                    .get(leaf)
                    .and_then(|l| l.qualified_side)
                    .or_else(|| plan.selector.as_ref().and_then(|s| self.selected(s)));
                if matches!(plan.selector, Some(Selector::UniqueSide)) && side.is_none() {
                    side = Some(
                        [Side::Yes, Side::No]
                            .into_iter()
                            .find(|side| {
                                plan.nodes.iter().inspect(inspect_entry).any(|n| {
                                    self.witness_truth(&n.path, Some(*side)) == Truth::Unavailable
                                })
                            })
                            .unwrap_or(Side::Yes),
                    );
                }
                out.primary_side = side;
                out.primary_node = plan
                    .nodes
                    .iter()
                    .inspect(inspect_entry)
                    .position(|n| {
                        !self.in_window(n.during)
                            || self.witness_truth(&n.path, side) != Truth::True
                    })
                    .unwrap_or(plan.nodes.len() - 1);
                let node = &plan.nodes[out.primary_node];
                out.primary_initialized = true;
                if !matches!(
                    node.steps.last().unwrap().0,
                    Predicate::All { .. } | Predicate::Any { .. }
                ) || side.is_none()
                {
                    out.primary_candidate = Some(node.steps.len() - 1);
                    out.primary_ready = true;
                }
                return false;
            }
            let node = &plan.nodes[out.primary_node];
            let target = self.witness_truth(&node.path, out.primary_side);
            if !out.primary_ready {
                if let Some(parent) = out.primary_parent.as_ref() {
                    if self.witness_truth(parent, out.primary_side) != target {
                        out.primary_parent = None;
                        out.primary_candidate = None;
                        out.primary_search += 1;
                    } else if *parent == node.path {
                        out.primary_parent = None;
                        out.primary_ready = true;
                    } else {
                        vector_copy_work(parent.len());
                        out.primary_parent = parent.rsplit_once('.').map(|(p, _)| p.to_string());
                    }
                    return false;
                }
                if let Some((predicate, path)) = node.steps.get(out.primary_search) {
                    if !matches!(predicate, Predicate::All { .. } | Predicate::Any { .. })
                        && self.witness_truth(path, out.primary_side) == target
                    {
                        out.primary_candidate = Some(out.primary_search);
                        vector_copy_work(path.len());
                        out.primary_parent = path.rsplit_once('.').map(|(p, _)| p.to_string());
                    } else {
                        out.primary_search += 1;
                    }
                } else {
                    out.primary_candidate = Some(node.steps.len() - 1);
                    out.primary_ready = true;
                }
                return false;
            }
            let (predicate, path) = &node.steps[out.primary_candidate.unwrap()];
            self.push_witness(
                out,
                self.make_witness(plan_index, node, predicate, path, out.primary_side),
            );
            out.primary_emitted = true;
            return false;
        }
        let Some(plan) = self.condition_plans.get(out.witness_plan) else {
            return true;
        };
        // An exit explains nothing until a position is held.
        let idle = matches!(plan.selector, Some(Selector::HeldSide))
            && self.selected(&Selector::HeldSide).is_none();
        let Some(node) = plan.nodes.get(out.witness_node).filter(|_| !idle) else {
            out.witness_plan += 1;
            out.witness_node = 0;
            out.witness_step = 0;
            out.witness_side = 0;
            return false;
        };
        if out.witness_step >= node.steps.len() {
            out.witness_node += 1;
            out.witness_step = 0;
            out.witness_side = 0;
            return false;
        }
        let index = if out.witness_step == 0 {
            node.steps.len() - 1
        } else {
            out.witness_step - 1
        };
        let (predicate, path) = &node.steps[index];
        let side = if matches!(plan.selector, Some(Selector::UniqueSide)) {
            Some(if out.witness_side == 0 {
                Side::Yes
            } else {
                Side::No
            })
        } else {
            plan.selector.as_ref().and_then(|s| self.selected(s))
        };
        out.witness_side += 1;
        if out.witness_side
            >= if matches!(plan.selector, Some(Selector::UniqueSide)) {
                2
            } else {
                1
            }
        {
            out.witness_side = 0;
            out.witness_step += 1;
        }
        if out
            .result
            .witnesses
            .first()
            .is_some_and(|w| w.path == *path && w.side == side)
        {
            return false;
        }
        if out.result.witnesses.len() == 21 {
            out.result.more_evidence = true;
            out.publication.more_evidence = true;
            return true;
        }
        self.push_witness(
            out,
            self.make_witness(out.witness_plan, node, predicate, path, side),
        );
        false
    }
    fn push_witness(&self, out: &mut DecisionCursor, witness: RuleWitness) {
        fixed_work(1);
        vector_growth(&out.result.witnesses);
        vector_growth(&out.publication.witnesses);
        vector_copy_work(witness.heap_bytes());
        let witness = std::sync::Arc::new(witness);
        out.publication.witnesses.push(witness.clone());
        out.result.witnesses.push(witness);
    }
    fn make_witness(
        &self,
        plan_index: usize,
        node: &ConditionNode,
        predicate: &Predicate,
        path: &str,
        side: Option<Side>,
    ) -> RuleWitness {
        fixed_work(1);
        let plan = &self.condition_plans[plan_index];
        let root = &node.steps.last().unwrap().0;
        let kind = |p: &Predicate| match p {
            Predicate::Compare { .. } => "compare",
            Predicate::All { .. } => "all",
            Predicate::Any { .. } => "any",
            Predicate::HeldFor { .. } => "held_for",
            Predicate::ConfirmedUpdates { .. } => "confirmed_updates",
            Predicate::CheckpointReached { .. } => "checkpoint_reached",
            Predicate::AfterCheckpointUpdate { .. } => "after_checkpoint_update",
            Predicate::CrossedBelow { .. } => "crossed_below",
            Predicate::CrossedAbove { .. } => "crossed_above",
        };
        let status = |truth| match truth {
            Truth::True => "true",
            Truth::False => "false",
            Truth::Unavailable => "unavailable",
        };
        let truth = self.witness_truth(path, side);
        let root_truth = self.witness_truth(&node.path, side);
        tree_work(self.samples.len(), false);
        vector_copy_work(path.len());
        let sample = self
            .samples
            .get(&(path.to_string(), if side == Some(Side::No) { 1 } else { 0 }));
        let values = match predicate {
            Predicate::Compare { left, right, .. }
            | Predicate::CrossedBelow { left, right }
            | Predicate::CrossedAbove { left, right } => Some((left, right)),
            _ => None,
        };
        let reference = |value: &ValueSpec| {
            if let ValueSpec::Reference { reference } = value {
                Some(reference.clone())
            } else {
                None
            }
        };
        let unit = values.and_then(|(left, _)| match left {
            ValueSpec::Literal { unit, .. } => Some(*unit),
            ValueSpec::Reference { reference } => {
                tree_work(self.strategy.numeric_info.len(), false);
                self.strategy
                    .numeric_info
                    .get(reference)
                    .map(|info| info.unit)
            }
        });
        let required = sample
            .and_then(|s| s.right)
            .map(|value| Decimal(value).to_string())
            .or_else(|| {
                values.and_then(|(_, value)| {
                    if let ValueSpec::Literal { value, .. } = value {
                        Some(value.clone())
                    } else {
                        None
                    }
                })
            });
        let blocked = match &plan.selector {
            Some(Selector::CheckpointSide { checkpoint, .. }) if side.is_none() => {
                Some(checkpoint.clone())
            }
            _ => None,
        };
        let checkpoint_id = match predicate {
            Predicate::CheckpointReached { checkpoint }
            | Predicate::AfterCheckpointUpdate { checkpoint, .. } => Some(checkpoint.clone()),
            _ => plan.checkpoint.as_ref().map(|c| c.id.clone()),
        };
        let interval = if self.market.is_none() {
            "no_market"
        } else if self.in_window(node.during) {
            "within"
        } else {
            let open = self
                .context
                .markets
                .iter()
                .inspect(inspect_entry)
                .find(|m| Some(m.market_id.as_str()) == self.market.as_deref())
                .map_or(0, |m| m.open_ms);
            if i128::from(self.frontier) - i128::from(open)
                < i128::from(node.during.start_seconds) * 1000
            {
                "before"
            } else {
                "ended"
            }
        };
        let left_identity = sample.and_then(|s| s.left_identity);
        let right_identity = sample.and_then(|s| s.right_identity);
        let witness = RuleWitness {
            path: path.into(),
            parent_path: if path == node.path {
                None
            } else {
                path.rsplit_once('.').map(|(p, _)| p.into())
            },
            root_path: node.path.clone(),
            root_kind: kind(root),
            root_status: status(root_truth),
            // None for an exit too: its path names it.
            option_id: plan_index
                .checked_sub(self.strategy.document.checkpoints.len())
                .and_then(|leaf| self.leaf_plans.get(leaf))
                .map(|plan| plan.leaf.id.clone()),
            checkpoint_id,
            side,
            kind: kind(predicate),
            status: status(truth),
            interval_state: interval,
            interval_start_seconds: node.during.start_seconds.to_string(),
            interval_end_seconds: node.during.end_seconds.to_string(),
            blocked_by_checkpoint: blocked,
            left_reference: values
                .and_then(|(v, _)| reference(v))
                .or_else(|| match predicate {
                    Predicate::ConfirmedUpdates { count_input, .. }
                    | Predicate::AfterCheckpointUpdate { count_input, .. } => {
                        Some(count_input.clone())
                    }
                    _ => None,
                }),
            right_reference: values.and_then(|(_, v)| reference(v)),
            observed: sample.and_then(|s| s.left).map(|v| Decimal(v).to_string()),
            required,
            comparison: match predicate {
                Predicate::Compare { comparison, .. } => Some(match comparison {
                    ComparisonOp::LessThan => "less_than",
                    ComparisonOp::AtMost => "at_most",
                    ComparisonOp::EqualTo => "equal_to",
                    ComparisonOp::AtLeast => "at_least",
                    ComparisonOp::GreaterThan => "greater_than",
                }),
                _ => None,
            },
            unit,
            binding_id: left_identity.map(|v| v.binding_id),
            value_transaction: left_identity.map(|v| v.value_transaction.to_string()),
            observation_number: left_identity.map(|v| v.number.to_string()),
            right_binding_id: right_identity.map(|v| v.binding_id),
            right_value_transaction: right_identity.map(|v| v.value_transaction.to_string()),
            right_observation_number: right_identity.map(|v| v.number.to_string()),
            evaluated_at_ms: sample.map_or(self.frontier, |s| s.at_ms).to_string(),
            transaction: sample
                .map_or(self.last_transaction, |s| s.transaction)
                .to_string(),
        };
        vector_copy_work(witness.heap_bytes());
        witness
    }
}
