//! Kalshi Trade API V2 IOC order execution and reconciliation adapter (`metten_engine::paper::Venue`).
//!
//! Encodes buy-only IOC orders for Kalshi's V2 single book (`POST /trade-api/v2/portfolio/events/orders`):
//! BUY YES is a `bid` and BUY NO is an `ask`, both priced on the YES side. Confirmed fills are costed
//! from per-fill records (`GET /trade-api/v2/portfolio/fills`), lost replies are reconciled through
//! paginated order lookups (`GET /trade-api/v2/portfolio/orders`), and explicit small-size live
//! safety caps apply before any outbound network call.
//!
//! Only an acknowledged terminal order with nothing filled is a zero fill. Every HTTP error leaves
//! the attempt unresolved, which blocks further purchases.
//!
//! No live credentials, account access, or real-money orders are authorized by this module alone.

use super::{Environment, signing::Key};
use metten_engine::{
    paper::{Charge, DOLLAR, Fill, Order, Venue, charge},
    strategy::{Decimal, Side},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// Current Kalshi Trade API V2 order creation path (legacy `/trade-api/v2/portfolio/orders` POST
/// returns 410 Gone).
pub const CREATE_ORDER_PATH: &str = "/trade-api/v2/portfolio/events/orders";
/// Kalshi Trade API V2 order query path (cursor-paginated).
pub const LIST_ORDERS_PATH: &str = "/trade-api/v2/portfolio/orders";
/// Kalshi Trade API V2 fills query path (cursor-paginated).
pub const LIST_FILLS_PATH: &str = "/trade-api/v2/portfolio/fills";

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_LOOKUP_PAGES: usize = 20;
const LOOKUP_PAGE_LIMIT: usize = 100;
const MAX_RESPONSE_BYTES: usize = 512 * 1024;

/// Explicit small-size training-wheels safety caps checked locally before any outbound order POST.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveSafetyCaps {
    /// Must be explicitly set `true` by owner authority before any order POST can leave the host.
    pub live_authorized: bool,
    /// Hard maximum contracts per individual IOC order (training-wheels default: 1).
    pub max_contracts_per_order: u64,
    /// Hard maximum contract limit price in cents (training-wheels default: 95 cents).
    pub max_price_cents: Decimal,
    /// Hard maximum single-order worst-case debit in 10^-8 USD (training-wheels default: $1.00).
    pub max_order_debit_1e8: i64,
    /// Hard maximum cumulative session spend in 10^-8 USD (training-wheels default: $5.00).
    pub max_session_spend_1e8: i64,
}

impl LiveSafetyCaps {
    /// Conservative training-wheels defaults: unauthorized by default, 1 contract max, <= 95c,
    /// <= $1.00 single-order debit, <= $5.00 cumulative session spend.
    pub fn training_wheels() -> Self {
        Self {
            live_authorized: false,
            max_contracts_per_order: 1,
            max_price_cents: Decimal::parse("95").expect("valid decimal literal"),
            max_order_debit_1e8: DOLLAR,
            max_session_spend_1e8: 5 * DOLLAR,
        }
    }

    /// Validates an outbound order against all local training-wheels safety caps and returns its
    /// conservative worst-case debit in 10^-8 USD.
    pub fn check_order(&self, order: &Order, session_spent_1e8: i64) -> Result<i64, SafetyRefusal> {
        if !self.live_authorized {
            return Err(SafetyRefusal::LiveNotAuthorized);
        }
        if order.quantity == 0 || order.quantity > self.max_contracts_per_order {
            return Err(SafetyRefusal::QuantityExceedsCap {
                requested: order.quantity,
                max: self.max_contracts_per_order,
            });
        }
        if order.price.millionths() > self.max_price_cents.millionths() {
            return Err(SafetyRefusal::PriceExceedsCap {
                price: order.price.to_string(),
                max: self.max_price_cents.to_string(),
            });
        }
        let worst = charge(order.quantity, order.price).map_err(|_| SafetyRefusal::InvalidPrice)?;
        if worst.debit > self.max_order_debit_1e8 {
            return Err(SafetyRefusal::OrderDebitExceedsCap {
                debit_1e8: worst.debit,
                max_1e8: self.max_order_debit_1e8,
            });
        }
        let next_total = session_spent_1e8.checked_add(worst.debit).ok_or(
            SafetyRefusal::SessionSpendExceedsCap {
                projected_1e8: i64::MAX,
                max_1e8: self.max_session_spend_1e8,
            },
        )?;
        if next_total > self.max_session_spend_1e8 {
            return Err(SafetyRefusal::SessionSpendExceedsCap {
                projected_1e8: next_total,
                max_1e8: self.max_session_spend_1e8,
            });
        }
        Ok(worst.debit)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SafetyRefusal {
    LiveNotAuthorized,
    QuantityExceedsCap {
        requested: u64,
        max: u64,
    },
    PriceExceedsCap {
        price: String,
        max: String,
    },
    InvalidPrice,
    OrderDebitExceedsCap {
        debit_1e8: i64,
        max_1e8: i64,
    },
    SessionSpendExceedsCap {
        projected_1e8: i64,
        max_1e8: i64,
    },
    /// Kalshi answered the order POST with an HTTP error; never evidence of missing liquidity.
    ExchangeError {
        status: u16,
        code: String,
    },
}

/// Exact Kalshi Trade API V2 single-book IOC order payload.
///
/// `side` names the YES book: `bid` buys YES, `ask` buys NO. `price` is the YES price for both.
/// Never emits `expiration_time`, which Kalshi rejects alongside `immediate_or_cancel`.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct KalshiOrderRequest {
    pub ticker: String,
    pub client_order_id: String,
    pub side: &'static str,
    pub count: String,
    pub price: String,
    pub time_in_force: &'static str,
    pub self_trade_prevention_type: &'static str,
    pub post_only: bool,
    pub reduce_only: bool,
    pub cancel_order_on_pause: bool,
    pub subaccount: u32,
    pub exchange_index: i32,
}

impl KalshiOrderRequest {
    /// Encodes an engine `Order` with exact fixed-point whole-contract quantity and YES-side price.
    pub fn from_order(order: &Order) -> Result<Self, String> {
        // Kalshi accepts at most 64 characters.
        if !is_safe_token(&order.client_order_id, 64) {
            return Err("invalid client_order_id".into());
        }
        if !is_safe_token(&order.source_market_id, 128) {
            return Err("invalid ticker".into());
        }
        if order.quantity == 0 || order.quantity > 1_000_000 {
            return Err("order quantity out of bounds".into());
        }
        Ok(Self {
            ticker: order.source_market_id.clone(),
            client_order_id: order.client_order_id.clone(),
            side: match order.side {
                Side::Yes => "bid",
                Side::No => "ask",
            },
            count: format!("{}.00", order.quantity),
            price: yes_price_dollars_4dp(order.side, order.price)?,
            time_in_force: "immediate_or_cancel",
            self_trade_prevention_type: "taker_at_cross",
            post_only: false,
            reduce_only: false,
            cancel_order_on_pause: true,
            subaccount: 0,
            // Require Kalshi to route by ticker.
            exchange_index: -1,
        })
    }
}

fn is_safe_token(text: &str, max_len: usize) -> bool {
    !text.is_empty()
        && text.len() <= max_len
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Percent-encodes an opaque pagination cursor for query strings while rejecting empty, oversized,
/// or control-character tokens so base64 cursors containing `=`, `+`, or `/` paginate safely.
fn encode_cursor_param(cursor: &str) -> Option<String> {
    if cursor.is_empty() || cursor.len() > 512 || cursor.bytes().any(|b| b <= 0x20 || b >= 0x7f) {
        return None;
    }
    let mut out = String::with_capacity(cursor.len());
    for b in cursor.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    Some(out)
}

/// Converts the limit price of the contract being bought (`1..=99` cents, exact to $0.0001) to
/// Kalshi's 4-decimal YES price: YES at `35` cents is `"0.3500"`, NO at `35` cents is `"0.6500"`.
pub fn yes_price_dollars_4dp(side: Side, price: Decimal) -> Result<String, String> {
    let p = price.millionths();
    // 1 cent = 1_000_000 (1e-8 USD = 0.01 USD); 99 cents = 99_000_000 ($0.99).
    if !(1_000_000..=99_000_000).contains(&p) {
        return Err(format!(
            "contract price {price} cents outside Kalshi [1, 99] cent bounds"
        ));
    }
    if p % 10_000 != 0 {
        return Err(format!(
            "contract price {price} cents exceeds Kalshi $0.0001 precision"
        ));
    }
    let yes = match side {
        Side::Yes => p,
        Side::No => i128::from(DOLLAR) - p,
    };
    let ten_thousandths = yes / 10_000;
    Ok(format!(
        "{}.{:04}",
        ten_thousandths / 10_000,
        ten_thousandths % 10_000
    ))
}

/// Parses an exact non-negative fixed-point dollar string (up to 8 decimal places) into 10^-8 USD.
pub fn parse_dollars_to_1e8(text: &str) -> Result<i64, String> {
    let s = text.trim();
    if s.is_empty() || s.starts_with('-') || s.starts_with('+') {
        return Err(format!("invalid dollar amount '{text}'"));
    }
    let mut parts = s.split('.');
    let whole_str = parts
        .next()
        .ok_or_else(|| format!("invalid dollar amount '{text}'"))?;
    let frac_str = parts.next();
    if parts.next().is_some()
        || whole_str.is_empty()
        || whole_str.len() > 10
        || !whole_str.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(format!("invalid dollar amount '{text}'"));
    }
    let whole: i128 = whole_str
        .parse()
        .map_err(|_| format!("invalid dollar amount '{text}'"))?;
    let frac: i128 = match frac_str {
        None => 0,
        Some(f) => {
            if f.is_empty() || f.len() > 8 || !f.bytes().all(|b| b.is_ascii_digit()) {
                return Err(format!("invalid dollar fraction '{text}'"));
            }
            let raw: i128 = f
                .parse()
                .map_err(|_| format!("invalid dollar fraction '{text}'"))?;
            raw * 10_i128.pow(8 - f.len() as u32)
        }
    };
    let total = whole
        .checked_mul(i128::from(DOLLAR))
        .and_then(|w| w.checked_add(frac))
        .ok_or_else(|| format!("dollar amount overflow '{text}'"))?;
    i64::try_from(total).map_err(|_| format!("dollar amount overflow '{text}'"))
}

/// Parses a Kalshi V2 fixed-point contract count (`"10.00"`, `"0.00"`, `"1"`) requiring an exact
/// whole-contract integer.
pub fn parse_count_fp_whole(text: &str) -> Result<u64, String> {
    let s = text.trim();
    if s.is_empty() || s.starts_with('-') || s.starts_with('+') {
        return Err(format!("invalid count_fp '{text}'"));
    }
    let mut parts = s.split('.');
    let whole_str = parts
        .next()
        .ok_or_else(|| format!("invalid count_fp '{text}'"))?;
    let frac_str = parts.next();
    if parts.next().is_some()
        || whole_str.is_empty()
        || !whole_str.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(format!("invalid count_fp '{text}'"));
    }
    if let Some(f) = frac_str
        && (f.is_empty() || !f.bytes().all(|b| b == b'0'))
    {
        return Err(format!("fractional contracts unsupported in '{text}'"));
    }
    whole_str
        .parse::<u64>()
        .map_err(|_| format!("count_fp overflow '{text}'"))
}

/// Flat create acknowledgement. It carries no direction or per-fill price.
#[derive(Debug, Deserialize)]
struct CreateOrderAck {
    order_id: String,
    client_order_id: Option<String>,
    fill_count: String,
    remaining_count: String,
    status: Option<String>,
}

/// Returns the exchange order id and filled quantity of a finished IOC, or `None` when the reply
/// does not prove this order finished.
fn parse_terminal_ack(bytes: &[u8], order: &Order) -> Option<(String, u64)> {
    let ack: CreateOrderAck = serde_json::from_slice(bytes).ok()?;
    let filled = parse_count_fp_whole(&ack.fill_count).ok()?;
    let remaining = parse_count_fp_whole(&ack.remaining_count).ok()?;
    // Kalshi reports an IOC's remaining count after canceling the unfilled part, so a finished
    // partial fill also has 0 remaining. Anything else is left for `lookup` to settle by status.
    let finished = remaining == 0
        && filled <= order.quantity
        && ack.status.as_deref().is_none_or(is_terminal_ioc_status);
    let matches = is_safe_token(&ack.order_id, 128)
        && ack
            .client_order_id
            .is_none_or(|id| id == order.client_order_id);
    (finished && matches).then_some((ack.order_id, filled))
}

/// Kalshi's machine-readable error code, for diagnostics only.
fn error_code(bytes: &[u8]) -> String {
    let body: serde_json::Value = serde_json::from_slice(bytes).unwrap_or_default();
    let code = body["error"]["code"].as_str().or(body["code"].as_str());
    code.unwrap_or("unknown").chars().take(128).collect()
}

#[derive(Debug, Deserialize)]
struct ListOrdersEnvelope {
    #[serde(default)]
    orders: Vec<WireOrder>,
    #[serde(default)]
    cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ListFillsEnvelope {
    #[serde(default)]
    fills: Vec<WireFill>,
    #[serde(default)]
    cursor: Option<String>,
}

/// Direction and price fields shared by order and fill records.
#[derive(Debug, Deserialize)]
struct WireContract {
    outcome_side: Option<String>,
    book_side: Option<String>,
    /// Deprecated by Kalshi in favor of `outcome_side`/`book_side`.
    side: Option<String>,
    /// Deprecated by Kalshi in favor of `outcome_side`/`book_side`.
    action: Option<String>,
    yes_price_dollars: Option<String>,
    no_price_dollars: Option<String>,
}

impl WireContract {
    /// The contract bought. Selling YES is buying NO, so an `ask` can read back as `sell`/`yes`.
    fn bought(&self) -> Option<Side> {
        if let Some(direction) = self.outcome_side.as_deref().or(self.book_side.as_deref()) {
            return match direction {
                "yes" | "bid" => Some(Side::Yes),
                "no" | "ask" => Some(Side::No),
                _ => None,
            };
        }
        match (self.side.as_deref()?, self.action.as_deref()) {
            ("bid", _) | ("yes", Some("buy")) | ("no", Some("sell")) => Some(Side::Yes),
            ("ask", _) | ("no", Some("buy")) | ("yes", Some("sell")) => Some(Side::No),
            _ => None,
        }
    }

    /// The bought contract's price in 10^-8 USD, from its own price or the other side's complement.
    fn price_1e8(&self, bought: Side) -> Option<i64> {
        let parse = |text: &Option<String>| text.as_deref().map(parse_dollars_to_1e8).transpose();
        let yes = parse(&self.yes_price_dollars).ok()?;
        let no = parse(&self.no_price_dollars).ok()?;
        let (own, other) = match bought {
            Side::Yes => (yes, no),
            Side::No => (no, yes),
        };
        let price = own.or(other.map(|p| DOLLAR - p))?;
        let consistent = other.is_none_or(|p| p + price == DOLLAR);
        (consistent && (0..=DOLLAR).contains(&price)).then_some(price)
    }
}

#[derive(Debug, Deserialize)]
struct WireOrder {
    order_id: String,
    client_order_id: Option<String>,
    ticker: String,
    status: String,
    initial_count_fp: Option<String>,
    count_fp: Option<String>,
    fill_count_fp: Option<String>,
    fill_count: Option<String>,
    taker_fill_cost_dollars: Option<String>,
    taker_fees_dollars: Option<String>,
    #[serde(flatten)]
    contract: WireContract,
}

#[derive(Debug, Deserialize)]
struct WireFill {
    fill_id: String,
    order_id: String,
    ticker: Option<String>,
    market_ticker: Option<String>,
    count_fp: String,
    fee_cost: String,
    #[serde(flatten)]
    contract: WireContract,
}

fn is_terminal_ioc_status(status: &str) -> bool {
    matches!(status, "executed" | "canceled")
}

/// Configuration for `KalshiIocVenue`.
pub struct KalshiOrderConfig {
    pub base_url: String,
    pub key_id: String,
    pub signing_key: Key,
    pub caps: LiveSafetyCaps,
    pub timeout: Duration,
    /// Only allowed for local deterministic fixture tests bound to `http://127.0.0.1` or `http://[::1]`.
    pub allow_loopback_http: bool,
}

impl KalshiOrderConfig {
    pub fn for_environment(
        env: Environment,
        key_id: String,
        signing_key: Key,
        caps: LiveSafetyCaps,
    ) -> Self {
        Self {
            base_url: env.rest().to_owned(),
            key_id,
            signing_key,
            caps,
            timeout: DEFAULT_TIMEOUT,
            allow_loopback_http: false,
        }
    }

    fn validate_base_url(&self) -> Result<(), String> {
        if self.base_url.starts_with("https://") {
            return Ok(());
        }
        if self.allow_loopback_http
            && (self.base_url.starts_with("http://127.0.0.1:")
                || self.base_url.starts_with("http://[::1]:"))
        {
            return Ok(());
        }
        Err("Kalshi order adapter requires https:// (or explicit loopback http:// fixture)".into())
    }
}

#[derive(Clone, Debug, Default)]
pub struct VenueDiagnostics {
    pub last_refusal: Option<SafetyRefusal>,
    pub spent_1e8: i64,
    pub submit_requests: u64,
    pub lookup_requests: u64,
}

/// Kalshi Trade API V2 IOC execution venue implementing `metten_engine::paper::Venue`.
pub struct KalshiIocVenue {
    config: KalshiOrderConfig,
    client: reqwest::Client,
    diagnostics: Arc<Mutex<VenueDiagnostics>>,
}

impl KalshiIocVenue {
    pub fn new(config: KalshiOrderConfig) -> Result<Self, String> {
        config.validate_base_url()?;
        if config.key_id.trim().is_empty() {
            return Err("Kalshi key ID cannot be empty".into());
        }
        let mut builder = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .http1_only()
            .timeout(config.timeout);
        if !config.allow_loopback_http {
            builder = builder.https_only(true);
        }
        let client = builder
            .build()
            .map_err(|e| format!("cannot initialize Kalshi order HTTP client: {e}"))?;
        Ok(Self {
            config,
            client,
            diagnostics: Arc::new(Mutex::new(VenueDiagnostics::default())),
        })
    }

    pub fn diagnostics(&self) -> Arc<Mutex<VenueDiagnostics>> {
        self.diagnostics.clone()
    }

    fn now_ms() -> Option<u64> {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|d| u64::try_from(d.as_millis()).ok())
    }

    async fn signed_get(&self, path_with_query: &str) -> Option<(reqwest::StatusCode, Vec<u8>)> {
        let ts = Self::now_ms()?;
        let sig = self
            .config
            .signing_key
            .sign_order_route("GET", path_with_query, ts)
            .ok()?;
        let url = format!("{}{}", self.config.base_url, path_with_query);
        let resp = self
            .client
            .get(url)
            .header("KALSHI-ACCESS-KEY", &self.config.key_id)
            .header("KALSHI-ACCESS-TIMESTAMP", ts.to_string())
            .header("KALSHI-ACCESS-SIGNATURE", sig)
            .header("Accept", "application/json")
            .send()
            .await
            .ok()?;
        let status = resp.status();
        let bytes = resp.bytes().await.ok()?;
        if bytes.len() > MAX_RESPONSE_BYTES {
            return None;
        }
        Some((status, bytes.to_vec()))
    }

    async fn signed_post(&self, path: &str, body: &[u8]) -> Option<(reqwest::StatusCode, Vec<u8>)> {
        let ts = Self::now_ms()?;
        let sig = self
            .config
            .signing_key
            .sign_order_route("POST", path, ts)
            .ok()?;
        let url = format!("{}{}", self.config.base_url, path);
        let resp = self
            .client
            .post(url)
            .header("KALSHI-ACCESS-KEY", &self.config.key_id)
            .header("KALSHI-ACCESS-TIMESTAMP", ts.to_string())
            .header("KALSHI-ACCESS-SIGNATURE", sig)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json")
            .body(body.to_vec())
            .send()
            .await
            .ok()?;
        let status = resp.status();
        let bytes = resp.bytes().await.ok()?;
        if bytes.len() > MAX_RESPONSE_BYTES {
            return None;
        }
        Some((status, bytes.to_vec()))
    }

    async fn fetch_order_fills(
        &self,
        order_id: &str,
        expected_ticker: &str,
        expected_side: Side,
    ) -> Option<(u64, Charge)> {
        if !is_safe_token(order_id, 128) {
            return None;
        }
        let mut cursor: Option<String> = None;
        let mut seen_fills = BTreeSet::new();
        let mut total_qty = 0u64;
        let mut total_cost = 0i64;
        let mut total_fee = 0i64;

        for _ in 0..MAX_LOOKUP_PAGES {
            let path = match &cursor {
                Some(c) => {
                    let encoded = encode_cursor_param(c)?;
                    format!(
                        "{LIST_FILLS_PATH}?order_id={order_id}&limit={LOOKUP_PAGE_LIMIT}&cursor={encoded}"
                    )
                }
                None => format!("{LIST_FILLS_PATH}?order_id={order_id}&limit={LOOKUP_PAGE_LIMIT}"),
            };
            let (status, bytes) = self.signed_get(&path).await?;
            if !status.is_success() {
                return None;
            }
            let page: ListFillsEnvelope = serde_json::from_slice(&bytes).ok()?;
            for fill in page.fills {
                if fill.order_id != order_id {
                    continue;
                }
                if !seen_fills.insert(fill.fill_id) {
                    continue;
                }
                let fill_ticker = fill.ticker.as_deref().or(fill.market_ticker.as_deref())?;
                if fill_ticker != expected_ticker || fill.contract.bought()? != expected_side {
                    return None;
                }
                let qty = parse_count_fp_whole(&fill.count_fp).ok()?;
                let unit_cost_1e8 = fill.contract.price_1e8(expected_side)?;
                let fill_cost =
                    i64::try_from(i128::from(qty).checked_mul(i128::from(unit_cost_1e8))?).ok()?;
                let fee_1e8 = parse_dollars_to_1e8(&fill.fee_cost).ok()?;
                total_qty = total_qty.checked_add(qty)?;
                total_cost = total_cost.checked_add(fill_cost)?;
                total_fee = total_fee.checked_add(fee_1e8)?;
            }
            match page.cursor {
                Some(next) if !next.is_empty() => cursor = Some(next),
                _ => break,
            }
        }
        let debit = total_cost.checked_add(total_fee)?;
        Some((
            total_qty,
            Charge {
                cost: total_cost,
                fee: total_fee,
                debit,
            },
        ))
    }

    /// Builds the engine outcome of a finished IOC, costed only from its per-fill records. `None`
    /// until those records account for exactly the `filled` quantity.
    async fn confirmed_fill(&self, order_id: &str, order: &Order, filled: u64) -> Option<Fill> {
        if filled == 0 {
            return Some(Fill::Zero {
                available_millionths: order.available_millionths,
            });
        }
        let (quantity, charge) = self
            .fetch_order_fills(order_id, &order.source_market_id, order.side)
            .await?;
        if quantity != filled || filled > order.quantity {
            return None;
        }
        Some(if filled == order.quantity {
            Fill::Full { quantity, charge }
        } else {
            Fill::Partial { quantity, charge }
        })
    }

    async fn reconcile_wire_order(&self, wire: &WireOrder) -> Option<(Order, Fill)> {
        if !is_terminal_ioc_status(&wire.status) {
            return None;
        }
        let side = wire.contract.bought()?;
        let count = wire.initial_count_fp.as_ref().or(wire.count_fp.as_ref())?;
        let filled = wire.fill_count_fp.as_ref().or(wire.fill_count.as_ref())?;
        let price = wire.contract.price_1e8(side)?;
        let reported = Order {
            client_order_id: wire.client_order_id.clone()?,
            source_market_id: wire.ticker.clone(),
            source_contract_id: String::new(),
            side,
            quantity: parse_count_fp_whole(count).ok()?,
            price: Decimal::parse(&format!("{}.{:06}", price / 1_000_000, price % 1_000_000))
                .ok()?,
            available_millionths: 0,
        };
        let filled = parse_count_fp_whole(filled).ok()?;
        // An executed order that reports no fills contradicts itself; it is not a zero fill.
        if filled == 0 && wire.status == "executed" {
            return None;
        }
        let fill = self
            .confirmed_fill(&wire.order_id, &reported, filled)
            .await?;

        if let Fill::Full { charge, .. } | Fill::Partial { charge, .. } = fill {
            // Kalshi does not document whether an ask's order-level cost is in YES or NO terms, so
            // only a bid's is comparable with the per-fill records.
            if let Some(cost) = wire.taker_fill_cost_dollars.as_deref()
                && side == Side::Yes
                && parse_dollars_to_1e8(cost).ok()? != charge.cost
            {
                return None;
            }
            if let Some(fee) = wire.taker_fees_dollars.as_deref()
                && parse_dollars_to_1e8(fee).ok()? != charge.fee
            {
                return None;
            }
        }
        Some((reported, fill))
    }

    async fn submit_async(&self, order: &Order) -> Option<Fill> {
        let spent = self.diagnostics.lock().ok()?.spent_1e8;
        if let Err(refusal) = self.config.caps.check_order(order, spent) {
            if let Ok(mut d) = self.diagnostics.lock() {
                d.last_refusal = Some(refusal);
            }
            return None;
        }
        let payload = KalshiOrderRequest::from_order(order).ok()?;
        let body = serde_json::to_vec(&payload).ok()?;

        if let Ok(mut d) = self.diagnostics.lock() {
            d.submit_requests += 1;
        }
        let (status, bytes) = self.signed_post(CREATE_ORDER_PATH, &body).await?;

        // Kalshi reports an IOC that found no liquidity as a successful create, so an HTTP error is
        // a refused or uncertain order. Reporting no outcome keeps the engine from buying again.
        if !status.is_success() {
            if let Ok(mut d) = self.diagnostics.lock() {
                d.last_refusal = Some(SafetyRefusal::ExchangeError {
                    status: status.as_u16(),
                    code: error_code(&bytes),
                });
            }
            return None;
        }

        let (order_id, filled) = parse_terminal_ack(&bytes, order)?;
        let fill = self.confirmed_fill(&order_id, order, filled).await?;
        if let Fill::Full { charge, .. } | Fill::Partial { charge, .. } = fill
            && let Ok(mut d) = self.diagnostics.lock()
        {
            d.spent_1e8 = d.spent_1e8.saturating_add(charge.debit);
        }
        Some(fill)
    }

    async fn lookup_async(&self, client_order_id: &str) -> Option<(Order, Fill)> {
        if !is_safe_token(client_order_id, 128) {
            return None;
        }
        if let Ok(mut d) = self.diagnostics.lock() {
            d.lookup_requests += 1;
        }
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_LOOKUP_PAGES {
            let path = match &cursor {
                Some(c) => {
                    let encoded = encode_cursor_param(c)?;
                    format!("{LIST_ORDERS_PATH}?limit={LOOKUP_PAGE_LIMIT}&cursor={encoded}")
                }
                None => format!("{LIST_ORDERS_PATH}?limit={LOOKUP_PAGE_LIMIT}"),
            };
            let (status, bytes) = self.signed_get(&path).await?;
            if !status.is_success() {
                return None;
            }
            let page: ListOrdersEnvelope = serde_json::from_slice(&bytes).ok()?;
            for wire in page.orders {
                if wire.client_order_id.as_deref() == Some(client_order_id) {
                    let (reported, fill) = self.reconcile_wire_order(&wire).await?;
                    if let Fill::Full { charge, .. } | Fill::Partial { charge, .. } = fill
                        && let Ok(mut d) = self.diagnostics.lock()
                    {
                        d.spent_1e8 = d.spent_1e8.saturating_add(charge.debit);
                    }
                    return Some((reported, fill));
                }
            }
            match page.cursor {
                Some(next) if !next.is_empty() => cursor = Some(next),
                _ => break,
            }
        }
        None
    }
}

impl KalshiIocVenue {
    fn run_async<F: std::future::Future + Send>(future: F) -> F::Output
    where
        F::Output: Send,
    {
        if tokio::runtime::Handle::try_current().is_ok() {
            std::thread::scope(|scope| {
                scope
                    .spawn(|| crate::block_on(future))
                    .join()
                    .expect("kalshi venue task panicked")
            })
        } else {
            crate::block_on(future)
        }
    }
}

impl Venue for KalshiIocVenue {
    fn is_exchange(&self) -> bool {
        true
    }

    fn submit(&mut self, order: &Order) -> Option<Fill> {
        Self::run_async(self.submit_async(order))
    }

    fn lookup(&mut self, client_order_id: &str) -> Option<(Order, Fill)> {
        Self::run_async(self.lookup_async(client_order_id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paper::{Frame, FrameMarket, FrameValue, replay_observed_frames};
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use bytes::Bytes;
    use ed25519_dalek::{Signature, SigningKey, Verifier, pkcs8::EncodePrivateKey};
    use http::{Method, Request, Response, StatusCode};
    use http_body_util::{BodyExt, Full};
    use hyper::{body::Incoming, server::conn::http1, service::service_fn};
    use hyper_util::rt::TokioIo;
    use metten_engine::{
        Engine, StrategyRequest, StrategyResponse,
        paper::{Request as PaperRequest, Settings, SettlementManifestEntry, decode_request},
        sources::Stream,
        strategy::Source,
    };
    use serde_json::{Value, json};
    use std::{
        fs,
        net::SocketAddr,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };
    use tokio::{net::TcpListener, sync::oneshot};

    fn test_ed25519_keypair() -> (Key, ed25519_dalek::VerifyingKey) {
        let sk = SigningKey::from_bytes(&[7u8; 32]);
        let vk = sk.verifying_key();
        let pem = sk
            .to_pkcs8_pem(ed25519_dalek::pkcs8::spki::der::pem::LineEnding::LF)
            .unwrap();
        let key = Key::parse(&pem).unwrap();
        (key, vk)
    }

    fn unique_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "metten-kalshi-orders-{label}-{}-{}",
            std::process::id(),
            KalshiIocVenue::now_ms().unwrap_or(0)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    type RecordedPost = (Value, String, String, String);

    #[derive(Clone)]
    struct MockScriptedBehavior {
        /// Queue of POST actions: "full", "partial_1", "partial_1_remaining", "zero",
        /// "fills_missing", "drop_after_exec" or an HTTP error status such as "400"
        post_actions: Arc<Mutex<Vec<&'static str>>>,
        recorded_posts: Arc<Mutex<Vec<RecordedPost>>>,
        orders: Arc<Mutex<Vec<Value>>>,
        fills: Arc<Mutex<Vec<Value>>>,
        next_order_num: Arc<AtomicU64>,
    }

    impl MockScriptedBehavior {
        fn new(actions: Vec<&'static str>) -> Self {
            Self {
                post_actions: Arc::new(Mutex::new(actions)),
                recorded_posts: Arc::new(Mutex::new(Vec::new())),
                orders: Arc::new(Mutex::new(Vec::new())),
                fills: Arc::new(Mutex::new(Vec::new())),
                next_order_num: Arc::new(AtomicU64::new(1)),
            }
        }
    }

    struct MockServer {
        addr: SocketAddr,
        shutdown: Option<oneshot::Sender<()>>,
        state: MockScriptedBehavior,
    }

    impl MockServer {
        fn start(actions: Vec<&'static str>) -> Self {
            let state = MockScriptedBehavior::new(actions);
            let (listener, addr) = crate::block_on(async {
                let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let a = l.local_addr().unwrap();
                (l, a)
            });
            let (tx, mut rx) = oneshot::channel::<()>();
            let srv_state = state.clone();
            crate::runtime().spawn(async move {
                loop {
                    tokio::select! {
                        _ = &mut rx => break,
                        res = listener.accept() => {
                            let Ok((stream, _)) = res else { continue };
                            let st = srv_state.clone();
                            tokio::spawn(async move {
                                let io = TokioIo::new(stream);
                                let svc = service_fn(move |req: Request<Incoming>| {
                                    let st = st.clone();
                                    async move { handle_mock_req(st, req).await }
                                });
                                let _ = http1::Builder::new().serve_connection(io, svc).await;
                            });
                        }
                    }
                }
            });
            Self {
                addr,
                shutdown: Some(tx),
                state,
            }
        }

        fn base_url(&self) -> String {
            format!("http://{}", self.addr)
        }
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            if let Some(tx) = self.shutdown.take() {
                let _ = tx.send(());
            }
        }
    }

    fn dollars(amount_1e8: i64) -> String {
        format!(
            "{}.{:04}",
            amount_1e8 / DOLLAR,
            amount_1e8 % DOLLAR / 10_000
        )
    }

    fn json_response(status: StatusCode, body: &Value) -> Response<Full<Bytes>> {
        Response::builder()
            .status(status)
            .body(Full::new(Bytes::from(serde_json::to_vec(body).unwrap())))
            .unwrap()
    }

    async fn handle_mock_req(
        state: MockScriptedBehavior,
        req: Request<Incoming>,
    ) -> Result<Response<Full<Bytes>>, std::io::Error> {
        let method = req.method().clone();
        let path = req.uri().path().to_owned();
        let query = req.uri().query().unwrap_or_default().to_owned();
        let key_hdr = req
            .headers()
            .get("KALSHI-ACCESS-KEY")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let ts_hdr = req
            .headers()
            .get("KALSHI-ACCESS-TIMESTAMP")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let sig_hdr = req
            .headers()
            .get("KALSHI-ACCESS-SIGNATURE")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();

        if method == Method::POST && path == CREATE_ORDER_PATH {
            let body_bytes = req.into_body().collect().await.unwrap().to_bytes();
            let body: Value = serde_json::from_slice(&body_bytes).unwrap();
            state
                .recorded_posts
                .lock()
                .unwrap()
                .push((body.clone(), key_hdr, ts_hdr, sig_hdr));

            let action = {
                let mut q = state.post_actions.lock().unwrap();
                if q.is_empty() { "full" } else { q.remove(0) }
            };
            let order_id = format!(
                "ord-{}",
                state.next_order_num.fetch_add(1, Ordering::SeqCst)
            );
            if let Ok(status) = action.parse::<u16>() {
                return Ok(json_response(
                    StatusCode::from_u16(status).unwrap(),
                    &json!({"error": {"code": "invalid_parameters", "message": "refused"}}),
                ));
            }

            let quantity = parse_count_fp_whole(body["count"].as_str().unwrap()).unwrap();
            let limit = parse_dollars_to_1e8(body["price"].as_str().unwrap()).unwrap();
            let is_ask = body["side"] == "ask";
            let is_partial = action.starts_with("partial_1");
            let filled = match action {
                "zero" => 0,
                _ if is_partial => 1,
                _ => quantity,
            };
            // Partial fills trade at the limit; full fills improve it by 1 cent for the buyer.
            let improvement = if is_partial { 0 } else { 1_000_000 };
            let yes_fill = if is_ask {
                limit + improvement
            } else {
                limit - improvement
            };
            // Documented read-back shape: an `ask` is a legacy "sell yes" whose outcome is NO.
            let record = |yes_price: i64| {
                json!({
                    "order_id": order_id,
                    "ticker": body["ticker"],
                    "outcome_side": if is_ask { "no" } else { "yes" },
                    "book_side": body["side"],
                    "side": "yes",
                    "action": if is_ask { "sell" } else { "buy" },
                    "yes_price_dollars": dollars(yes_price),
                    "no_price_dollars": dollars(DOLLAR - yes_price),
                })
            };
            let mut order_obj = record(limit);
            order_obj["client_order_id"] = body["client_order_id"].clone();
            order_obj["status"] = json!(if filled == quantity {
                "executed"
            } else {
                "canceled"
            });
            order_obj["initial_count_fp"] = body["count"].clone();
            order_obj["fill_count_fp"] = json!(format!("{filled}.00"));
            order_obj["taker_fill_cost_dollars"] = json!(dollars(filled as i64 * yes_fill));
            order_obj["taker_fees_dollars"] = json!(dollars(filled as i64 * 1_500_000));

            let dropped = action == "drop_after_exec";
            if dropped {
                // Seed an unrelated order on page 1 so lookup MUST follow cursor pagination.
                state.orders.lock().unwrap().push(json!({
                    "order_id": "ord-unrelated",
                    "client_order_id": "unrelated-client-id",
                    "ticker": "KXBTC15M-OTHER",
                    "action": "buy",
                    "side": "yes",
                    "status": "canceled",
                    "initial_count_fp": "1.00",
                    "fill_count_fp": "0.00",
                    "yes_price_dollars": "0.5000"
                }));
            }
            state.orders.lock().unwrap().push(order_obj);
            if action != "fills_missing" {
                // One record per contract, so multi-contract fills MUST follow cursor pagination.
                for n in 0..filled {
                    let mut fill = record(yes_fill);
                    fill["fill_id"] = json!(format!("fill-{order_id}-{n}"));
                    fill["count_fp"] = json!("1.00");
                    fill["fee_cost"] = json!("0.0150");
                    state.fills.lock().unwrap().push(fill);
                }
            }
            if dropped {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    "simulated lost HTTP reply after execution",
                ));
            }
            let remaining = if action == "partial_1_remaining" {
                quantity - filled
            } else {
                0
            };
            return Ok(json_response(
                StatusCode::CREATED,
                &json!({
                    "order_id": order_id,
                    "client_order_id": body["client_order_id"],
                    "fill_count": format!("{filled}.00"),
                    "remaining_count": format!("{remaining}.00"),
                    "ts_ms": 1_700_000_000_000_i64
                }),
            ));
        }

        if method == Method::GET && path == LIST_ORDERS_PATH {
            let orders = state.orders.lock().unwrap().clone();
            // Return 1 order per page to force real cursor pagination across pages!
            let page_idx = query
                .split('&')
                .find_map(|p| p.strip_prefix("cursor=page-"))
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(0);
            let slice = if page_idx < orders.len() {
                vec![orders[page_idx].clone()]
            } else {
                Vec::new()
            };
            let next_cursor = if page_idx + 1 < orders.len() {
                Some(format!("page-{}", page_idx + 1))
            } else {
                None
            };
            return Ok(json_response(
                StatusCode::OK,
                &json!({ "orders": slice, "cursor": next_cursor }),
            ));
        }

        if method == Method::GET && path == LIST_FILLS_PATH {
            let order_id = query
                .split('&')
                .find_map(|p| p.strip_prefix("order_id="))
                .unwrap_or_default();
            let matching: Vec<Value> = state
                .fills
                .lock()
                .unwrap()
                .iter()
                .filter(|f| f["order_id"].as_str() == Some(order_id))
                .cloned()
                .collect();
            let page_idx = query
                .split('&')
                .find_map(|p| p.strip_prefix("cursor=fpage-"))
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(0);
            let slice = if page_idx < matching.len() {
                vec![matching[page_idx].clone()]
            } else {
                Vec::new()
            };
            let next_cursor = if page_idx + 1 < matching.len() {
                Some(format!("fpage-{}", page_idx + 1))
            } else {
                None
            };
            return Ok(json_response(
                StatusCode::OK,
                &json!({ "fills": slice, "cursor": next_cursor }),
            ));
        }

        Ok(Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Full::new(Bytes::new()))
            .unwrap())
    }

    fn make_venue(
        base_url: String,
        caps: LiveSafetyCaps,
    ) -> (KalshiIocVenue, ed25519_dalek::VerifyingKey) {
        let (key, vk) = test_ed25519_keypair();
        let cfg = KalshiOrderConfig {
            base_url,
            key_id: "test-key-id".into(),
            signing_key: key,
            caps,
            timeout: Duration::from_secs(3),
            allow_loopback_http: true,
        };
        (KalshiIocVenue::new(cfg).unwrap(), vk)
    }

    fn save_test_strategy_and_settings(engine: &Engine, quantity: &str) -> (i64, Settings) {
        let strat = serde_json::to_string(&json!({
            "format": 2,
            "name": "Kalshi IOC Fixture Buyer",
            "inputs": [{
                "id": "ask",
                "source": "kalshi",
                "instrument": "current_contract",
                "field": "buyable_ask",
                "unit": "contract_cents",
                "side": "selected_side"
            }],
            "purchase_options": [{
                "id": "buy_yes",
                "side": { "type": "fixed", "side": "yes" },
                "when": {
                    "type": "compare",
                    "left": { "reference": "ask" },
                    "comparison": "less_than",
                    "right": { "value": "40", "unit": "contract_cents" }
                }
            }]
        }))
        .unwrap();
        let version_id: i64 = match engine
            .strategies(StrategyRequest::Save {
                json: strat.clone(),
                reviewed_json: strat,
            })
            .unwrap()
        {
            StrategyResponse::Saved { version } => version.id.parse().unwrap(),
            other => panic!("unexpected save reply: {other:?}"),
        };
        let req_val = json!({
            "operation": "start",
            "origin": "observed",
            "start_uuid": "00000000-0000-4000-8000-000000000123",
            "version_id": version_id.to_string(),
            "settings": {
                "quantity": quantity,
                "minimum_price": "1",
                "maximum_price": "99",
                "starting_balance": "100",
                "maximum_loss": "25",
                "profit_target": null,
                "resume_next_day": true
            }
        });
        let settings = match decode_request(&req_val).unwrap() {
            PaperRequest::Start { settings, .. } => settings,
            _ => unreachable!(),
        };
        (version_id, settings)
    }

    fn make_ask(ticker: &str, side: Side, price: &str, id: &str) -> FrameValue {
        FrameValue {
            source: Source::Kalshi,
            field: "buyable_ask",
            side: Some(side),
            market: Some(ticker.into()),
            value: Some(Decimal::parse(price).unwrap()),
            quantity: Some(Decimal::parse("10").unwrap()),
            identity: id.into(),
        }
    }

    fn test_market(ticker: &str, open_utc: i64) -> FrameMarket {
        FrameMarket {
            ticker: ticker.into(),
            contract: format!("{ticker}-C"),
            open_utc,
            verified: true,
            opening: Some(Decimal::parse("85000").unwrap()),
        }
    }

    /// Two seeded pre-open frames, then one (YES ask, NO ask) book change per second after open.
    fn quote_frames(ticker: &str, open_utc: i64, quotes: &[(&str, &str)]) -> Vec<Frame> {
        let frame = |at: i64| Frame {
            read_utc: at,
            now_utc: at,
            open: [true, false, false, false],
            heard_utc: [Some(at), None, None, None, None, None],
            epochs: [1; 6],
            markets: vec![test_market(ticker, open_utc)],
            confirmations: vec![(at, Stream::Book as usize)],
            ..Default::default()
        };
        let asks = |at: i64, yes: &str, no: &str, id: &str| {
            vec![(
                at,
                Stream::Book as usize,
                vec![
                    make_ask(ticker, Side::Yes, yes, &format!("{id}-y")),
                    make_ask(ticker, Side::No, no, &format!("{id}-n")),
                ],
            )]
        };
        let seeds = [open_utc - 2_000, open_utc - 1_000].map(|at| Frame {
            seeds: asks(at, "55", "45", "s"),
            ..frame(at)
        });
        let changes = quotes.iter().enumerate().map(|(n, (yes, no))| {
            let at = open_utc + 500 + 1_000 * n as i64;
            Frame {
                changes: asks(at, yes, no, &format!("q{n}")),
                ..frame(at)
            }
        });
        seeds.into_iter().chain(changes).collect()
    }

    fn test_order(client_order_id: &str, side: Side, quantity: u64, price: &str) -> Order {
        Order {
            client_order_id: client_order_id.into(),
            source_market_id: "KXBTC15M-TEST-1".into(),
            source_contract_id: "KXBTC15M-TEST-1-C".into(),
            side,
            quantity,
            price: Decimal::parse(price).unwrap(),
            available_millionths: 5_000_000,
        }
    }

    /// Fixture-only authorization with room for two-contract orders.
    fn authorized_caps() -> LiveSafetyCaps {
        LiveSafetyCaps {
            live_authorized: true,
            max_contracts_per_order: 2,
            max_order_debit_1e8: 2 * DOLLAR,
            max_session_spend_1e8: 10 * DOLLAR,
            ..LiveSafetyCaps::training_wheels()
        }
    }

    #[test]
    fn encodes_both_sides_on_the_yes_book_and_costs_fills_in_the_bought_contract() {
        let server = MockServer::start(vec!["full", "full"]);
        let (mut venue, vk) = make_venue(server.base_url(), authorized_caps());
        let yes_order = test_order("metten-yes-1", Side::Yes, 1, "35");
        let no_order = test_order("metten-no-2", Side::No, 2, "35");

        // Each contract fills 1 cent better than its 35 cent limit, plus a $0.0150 fee.
        let yes_fill = Fill::Full {
            quantity: 1,
            charge: Charge {
                cost: 34_000_000,
                fee: 1_500_000,
                debit: 35_500_000,
            },
        };
        let no_fill = Fill::Full {
            quantity: 2,
            charge: Charge {
                cost: 68_000_000,
                fee: 3_000_000,
                debit: 71_000_000,
            },
        };
        assert_eq!(venue.submit(&yes_order), Some(yes_fill));
        assert_eq!(venue.submit(&no_order), Some(no_fill));

        {
            let posts = server.state.recorded_posts.lock().unwrap();
            let expected = |id: &str, side: &str, count: &str, price: &str| {
                json!({
                    "ticker": "KXBTC15M-TEST-1",
                    "client_order_id": id,
                    "side": side,
                    "count": count,
                    "price": price,
                    "time_in_force": "immediate_or_cancel",
                    "self_trade_prevention_type": "taker_at_cross",
                    "post_only": false,
                    "reduce_only": false,
                    "cancel_order_on_pause": true,
                    "subaccount": 0,
                    "exchange_index": -1
                })
            };
            // Whole-body equality also proves that no legacy V1 field is sent.
            assert_eq!(posts.len(), 2);
            assert_eq!(
                posts[0].0,
                expected("metten-yes-1", "bid", "1.00", "0.3500")
            );
            assert_eq!(posts[1].0, expected("metten-no-2", "ask", "2.00", "0.6500"));

            // Cryptographically verify signature header
            let (_, key_id, ts, sig_b64) = &posts[0];
            assert_eq!(key_id, "test-key-id");
            let expected_msg = format!("{ts}POST{CREATE_ORDER_PATH}");
            let sig_bytes = STANDARD.decode(sig_b64).unwrap();
            let sig = Signature::from_slice(&sig_bytes).unwrap();
            vk.verify(expected_msg.as_bytes(), &sig).unwrap();
        }

        // A lookup reports the same NO order and charge from the YES-priced exchange record.
        let (reported, fill) = venue.lookup("metten-no-2").unwrap();
        assert_eq!(fill, no_fill);
        assert_eq!(
            reported,
            Order {
                source_contract_id: String::new(),
                available_millionths: 0,
                ..no_order
            }
        );
    }

    #[test]
    fn yes_side_price_is_an_exact_complement_within_bounds() {
        let price = |side, cents| yes_price_dollars_4dp(side, Decimal::parse(cents).unwrap());
        for (side, cents, expected) in [
            (Side::Yes, "35", "0.3500"),
            (Side::No, "35", "0.6500"),
            (Side::Yes, "35.25", "0.3525"),
            (Side::No, "35.25", "0.6475"),
            (Side::No, "1", "0.9900"),
            (Side::No, "99", "0.0100"),
        ] {
            assert_eq!(price(side, cents).as_deref(), Ok(expected));
        }
        for cents in ["0", "0.99", "99.01", "100", "35.001"] {
            assert!(price(Side::Yes, cents).is_err());
            assert!(price(Side::No, cents).is_err());
        }
    }

    #[test]
    fn exchange_records_map_to_the_bought_contract_or_are_refused() {
        let read = |record: Value| {
            let contract: WireContract = serde_json::from_value(record).unwrap();
            let side = contract.bought()?;
            Some((side, contract.price_1e8(side)?))
        };
        let yes = Some((Side::Yes, 65_000_000));
        let no = Some((Side::No, 35_000_000));
        for (record, expected) in [
            (
                json!({"outcome_side": "yes", "yes_price_dollars": "0.6500"}),
                yes,
            ),
            (
                json!({"book_side": "bid", "no_price_dollars": "0.3500"}),
                yes,
            ),
            (json!({"side": "bid", "yes_price_dollars": "0.6500"}), yes),
            (
                json!({"side": "yes", "action": "buy", "yes_price_dollars": "0.6500"}),
                yes,
            ),
            (
                json!({"outcome_side": "no", "no_price_dollars": "0.3500"}),
                no,
            ),
            (
                json!({"book_side": "ask", "yes_price_dollars": "0.6500"}),
                no,
            ),
            (json!({"side": "ask", "yes_price_dollars": "0.6500"}), no),
            (
                json!({"side": "no", "action": "buy", "no_price_dollars": "0.3500"}),
                no,
            ),
            (
                json!({"side": "yes", "action": "sell", "yes_price_dollars": "0.6500"}),
                no,
            ),
            // No direction, ambiguous direction, no price, contradictory or impossible prices.
            (json!({"yes_price_dollars": "0.6500"}), None),
            (json!({"side": "yes", "yes_price_dollars": "0.6500"}), None),
            (
                json!({"outcome_side": "maybe", "yes_price_dollars": "0.6500"}),
                None,
            ),
            (json!({"outcome_side": "no"}), None),
            (
                json!({"outcome_side": "no", "no_price_dollars": "0.3500", "yes_price_dollars": "0.3500"}),
                None,
            ),
            (
                json!({"outcome_side": "no", "yes_price_dollars": "1.0100"}),
                None,
            ),
        ] {
            assert_eq!(read(record.clone()), expected, "{record}");
        }
    }

    #[test]
    fn only_a_flat_matching_finished_ack_reports_a_filled_quantity() {
        let order = test_order("ack-1", Side::Yes, 2, "35");
        let ack = |change: Value| {
            let mut body = json!({
                "order_id": "ord-1",
                "client_order_id": "ack-1",
                "fill_count": "1.00",
                "remaining_count": "0.00",
                "ts_ms": 1
            });
            for (key, value) in change.as_object().unwrap() {
                body[key] = value.clone();
            }
            parse_terminal_ack(&serde_json::to_vec(&body).unwrap(), &order)
        };
        let filled = |quantity| Some(("ord-1".to_owned(), quantity));
        assert_eq!(ack(json!({})), filled(1));
        assert_eq!(ack(json!({"client_order_id": null})), filled(1));
        assert_eq!(ack(json!({"fill_count": "0.00"})), filled(0));
        assert_eq!(
            ack(json!({"fill_count": "2.00", "status": "executed"})),
            filled(2)
        );
        for refused in [
            json!({"order_id": ""}),
            json!({"client_order_id": "other"}),
            json!({"fill_count": "3.00"}),
            json!({"fill_count": "0.50"}),
            json!({"fill_count": null}),
            json!({"remaining_count": null}),
            json!({"fill_count": "0.00", "remaining_count": "2.00"}),
            json!({"status": "resting"}),
        ] {
            assert_eq!(ack(refused.clone()), None, "{refused}");
        }
        let wrapped = json!({"order": {"order_id": "ord-1", "fill_count": "0.00", "remaining_count": "0.00"}});
        assert_eq!(
            parse_terminal_ack(&serde_json::to_vec(&wrapped).unwrap(), &order),
            None
        );
    }

    #[test]
    fn http_errors_and_unproven_acks_are_never_zero_fills() {
        for status in [
            "400", "401", "403", "404", "409", "410", "422", "429", "500",
        ] {
            let server = MockServer::start(vec![status]);
            let (mut venue, _) = make_venue(server.base_url(), authorized_caps());
            assert_eq!(venue.submit(&test_order("e-1", Side::No, 1, "35")), None);
            let diagnostics = venue.diagnostics();
            let diagnostics = diagnostics.lock().unwrap();
            assert_eq!(
                diagnostics.last_refusal,
                Some(SafetyRefusal::ExchangeError {
                    status: status.parse().unwrap(),
                    code: "invalid_parameters".into()
                })
            );
            assert_eq!((diagnostics.submit_requests, diagnostics.spent_1e8), (1, 0));
        }

        // The ACK reports a fill whose records are not readable yet, so its cost is unknown.
        let server = MockServer::start(vec!["fills_missing"]);
        let (mut venue, _) = make_venue(server.base_url(), authorized_caps());
        assert_eq!(venue.submit(&test_order("e-2", Side::No, 1, "35")), None);
        assert_eq!(venue.lookup("e-2"), None);

        // An ACK that still reports contracts remaining is settled by the order's final status.
        let server = MockServer::start(vec!["partial_1_remaining"]);
        let (mut venue, _) = make_venue(server.base_url(), authorized_caps());
        assert_eq!(venue.submit(&test_order("e-3", Side::No, 2, "35")), None);
        assert!(matches!(
            venue.lookup("e-3"),
            Some((_, Fill::Partial { quantity: 1, charge })) if charge.cost == 35_000_000
        ));

        // A canceled order with no fills is a zero fill; an executed one contradicts itself.
        let server = MockServer::start(vec!["zero"]);
        let (mut venue, _) = make_venue(server.base_url(), authorized_caps());
        let zero = venue.submit(&test_order("e-4", Side::No, 1, "35"));
        assert!(matches!(zero, Some(Fill::Zero { .. })));
        assert!(matches!(venue.lookup("e-4"), Some((_, Fill::Zero { .. }))));
        server.state.orders.lock().unwrap()[0]["status"] = json!("executed");
        assert_eq!(venue.lookup("e-4"), None);
    }

    #[test]
    fn exchange_400_blocks_further_purchases_instead_of_retrying_as_a_liquidity_miss() {
        let dir = unique_dir("refused");
        let server = MockServer::start(vec!["400"]);
        let (venue, _) = make_venue(server.base_url(), authorized_caps());
        let engine = Arc::new(
            Engine::open_with_venue(dir.join("session.sqlite"), |_| Box::new(venue)).unwrap(),
        );
        let (version_id, settings) = save_test_strategy_and_settings(&engine, "2");
        let frames = quote_frames(
            "KXBTC15M-REFUSED1",
            1_700_000_002_000,
            &[("35", "65"), ("34", "66"), ("33", "67")],
        );
        let (summary, _) =
            replay_observed_frames(&engine, version_id, settings, frames.clone()).unwrap();

        // Two later eligible quotes must not send another order.
        assert_eq!(server.state.recorded_posts.lock().unwrap().len(), 1);
        let run_id: i64 = summary.run_id.parse().unwrap();
        let history = engine.paper_history(Some(run_id), None).unwrap();
        assert_eq!(
            history.markets[0].attempt_state.as_deref(),
            Some("dispatched")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn safety_caps_refuse_unauthorized_oversized_and_over_budget_before_network() {
        let server = MockServer::start(vec!["full"]);
        let order_1 = test_order("cap-1", Side::Yes, 1, "35");

        // 1. Default training_wheels has live_authorized = false -> zero HTTP calls
        let (mut unauth_venue, _) =
            make_venue(server.base_url(), LiveSafetyCaps::training_wheels());
        assert!(unauth_venue.submit(&order_1).is_none());
        assert_eq!(
            unauth_venue.diagnostics().lock().unwrap().last_refusal,
            Some(SafetyRefusal::LiveNotAuthorized)
        );
        assert_eq!(server.state.recorded_posts.lock().unwrap().len(), 0);

        // 2. Quantity > 1 training-wheels cap -> zero HTTP calls
        let mut caps = LiveSafetyCaps::training_wheels();
        caps.live_authorized = true;
        let (mut capped_venue, _) = make_venue(server.base_url(), caps);
        let big_qty = Order {
            quantity: 2,
            ..order_1.clone()
        };
        assert!(capped_venue.submit(&big_qty).is_none());
        assert_eq!(
            capped_venue.diagnostics().lock().unwrap().last_refusal,
            Some(SafetyRefusal::QuantityExceedsCap {
                requested: 2,
                max: 1
            })
        );
        assert_eq!(server.state.recorded_posts.lock().unwrap().len(), 0);

        // 3. Price > 95c cap -> zero HTTP calls
        let pricey = Order {
            price: Decimal::parse("96").unwrap(),
            ..order_1
        };
        assert!(capped_venue.submit(&pricey).is_none());
        assert!(matches!(
            capped_venue.diagnostics().lock().unwrap().last_refusal,
            Some(SafetyRefusal::PriceExceedsCap { .. })
        ));
        assert_eq!(server.state.recorded_posts.lock().unwrap().len(), 0);
    }

    #[test]
    fn engine_lifecycle_zero_partial_and_full_fill_never_reuses_client_order_id() {
        let dir = unique_dir("lifecycle");
        let db = dir.join("session.sqlite");
        // Sequence: zero fill -> partial fill (1 of 2) -> remainder full fill (1 of 1)
        let server = MockServer::start(vec!["zero", "partial_1", "full"]);
        let (venue, _) = make_venue(server.base_url(), authorized_caps());

        let engine = Arc::new(Engine::open_with_venue(&db, |_| Box::new(venue)).unwrap());
        let (version_id, settings) = save_test_strategy_and_settings(&engine, "2");

        let base = 1_700_000_000_000i64;
        let open_utc = base + 2_000;
        let close_utc = open_utc + 900_000;
        let ticker = "KXBTC15M-LIFE1";
        // 34c -> zero; 35c -> 1 of 2 @ $0.35; 34c -> last 1 @ $0.33 (1c improvement).
        let mut frames = quote_frames(
            ticker,
            open_utc,
            &[("34", "66"), ("35", "65"), ("34", "66")],
        );
        // Post-close settlement (YES wins)
        frames.push(Frame {
            read_utc: close_utc + 2_000,
            now_utc: close_utc + 2_000,
            open: [true, false, false, false],
            heard_utc: [Some(close_utc + 2_000), None, None, None, None, None],
            epochs: [1; 6],
            markets: vec![],
            confirmations: vec![(close_utc + 2_000, Stream::Book as usize)],
            results: vec![(ticker.into(), Side::Yes, close_utc, close_utc + 1_000)],
            rotated: true,
            ..Default::default()
        });

        let (summary, _) =
            replay_observed_frames(&engine, version_id, settings, frames.clone()).unwrap();
        let run_id: i64 = summary.run_id.parse().unwrap();

        // Verify distinct client_order_ids were sent and the last only requested the 1 remaining contract!
        let posts = server.state.recorded_posts.lock().unwrap();
        let ids: BTreeSet<&str> = posts
            .iter()
            .map(|(b, ..)| b["client_order_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids.len(), 3, "client_order_id must never be reused");
        let counts: Vec<_> = posts.iter().map(|(b, ..)| b["count"].clone()).collect();
        assert_eq!(counts, ["2.00", "2.00", "1.00"]);

        let history = engine.paper_history(Some(run_id), None).unwrap();
        assert_eq!(history.markets.len(), 1);
        let row = &history.markets[0];
        assert_eq!(row.filled_quantity.as_deref(), Some("2"));
        assert_eq!(row.attempt_state.as_deref(), Some("full"));
        // Partial 1 @ $0.35 + $0.0150 fee + Full remainder 1 @ $0.33 (1c improvement on 34c limit) + $0.0150 fee
        // Total cost = $0.68 (68_000_000), total fee = $0.03 (3_000_000), payout = $2.00 -> net = +$1.29
        assert_eq!(row.cost.as_deref(), Some("68000000"));
        assert_eq!(row.fee.as_deref(), Some("3000000"));
        assert_eq!(row.payout.as_deref(), Some("200000000"));
        assert_eq!(row.settled_net.as_deref(), Some("129000000"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lost_reply_reconciles_via_paginated_orders_and_fills_without_duplicate_send() {
        let dir = unique_dir("lost-reply");
        let db = dir.join("session.sqlite");
        let server = MockServer::start(vec!["drop_after_exec"]);
        let caps = authorized_caps();
        let (venue1, _) = make_venue(server.base_url(), caps.clone());
        let engine1 = Arc::new(Engine::open_with_venue(&db, |_| Box::new(venue1)).unwrap());
        let (version_id, settings) = save_test_strategy_and_settings(&engine1, "2");

        let base = 1_700_000_000_000i64;
        let open_utc = base + 2_000;
        let close_utc = open_utc + 900_000;
        let ticker = "KXBTC15M-LOST1";
        // The quote triggers an order: the server executes 2 fills and drops the TCP connection!
        let frames = quote_frames(ticker, open_utc, &[("35", "65")]);

        let (summary, _) =
            replay_observed_frames(&engine1, version_id, settings, frames.clone()).unwrap();
        let run_id: i64 = summary.run_id.parse().unwrap();

        // Must stay dispatched/unresolved (NOT zero!) immediately after the lost reply, with 1 POST!
        assert_eq!(server.state.recorded_posts.lock().unwrap().len(), 1);
        let before_recovery = engine1.paper_history(Some(run_id), None).unwrap();
        assert_eq!(
            before_recovery.markets[0].attempt_state.as_deref(),
            Some("dispatched")
        );
        assert_eq!(
            before_recovery.markets[0]
                .recovery
                .as_ref()
                .and_then(|r| r.interrupted.as_deref()),
            Some("no_outcome")
        );
        drop(engine1);

        // Reopen engine -> crash recovery calls `venue.lookup()` across 2 order pages + 2 fill pages!
        let (venue2, _) = make_venue(server.base_url(), caps);
        let diag2 = venue2.diagnostics();
        let engine2 = Engine::open_with_venue(&db, |_| Box::new(venue2)).unwrap();

        assert_eq!(
            server.state.recorded_posts.lock().unwrap().len(),
            1,
            "recovery must reconcile via lookup without submitting a duplicate order"
        );
        assert_eq!(diag2.lock().unwrap().lookup_requests, 1);

        let after_recovery = engine2.paper_history(Some(run_id), None).unwrap();
        let row = &after_recovery.markets[0];
        assert_eq!(row.attempt_state.as_deref(), Some("full"));
        assert_eq!(row.filled_quantity.as_deref(), Some("2"));
        assert_eq!(row.cost.as_deref(), Some("68000000"));
        assert_eq!(row.fee.as_deref(), Some("3000000"));

        // Settle reconciled holding cleanly!
        engine2
            .paper_check_settlement_with(
                run_id,
                vec![SettlementManifestEntry {
                    source_market_id: ticker.into(),
                    source_contract_id: "KXBTC15M-LOST1-C".into(),
                    close_ms: (close_utc - base) as u64,
                    outcome_id: "settle-lost1".into(),
                    winning_side: Side::Yes,
                    available_ms: (close_utc - base + 1_000) as u64,
                }],
            )
            .unwrap();
        let settled = engine2.paper_history(Some(run_id), None).unwrap();
        assert_eq!(settled.markets[0].payout.as_deref(), Some("200000000"));
        assert_eq!(settled.markets[0].settled_net.as_deref(), Some("129000000"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cursor_param_encodes_base64_and_rejects_control_chars() {
        assert_eq!(
            encode_cursor_param("eyJvcmRlciI6MSwiZCI6ImErYi9jPT0ifQ==").as_deref(),
            Some("eyJvcmRlciI6MSwiZCI6ImErYi9jPT0ifQ%3D%3D")
        );
        assert_eq!(
            encode_cursor_param("a+b/c&evil=1").as_deref(),
            Some("a%2Bb%2Fc%26evil%3D1")
        );
        assert!(encode_cursor_param("").is_none());
        assert!(encode_cursor_param("bad\ncursor").is_none());
        assert!(encode_cursor_param(&"x".repeat(513)).is_none());
    }

    #[test]
    fn kalshi_ioc_venue_submits_from_async_tokio_task() {
        let srv = MockServer::start(vec!["full"]);
        let (mut venue, _vk) = make_venue(srv.base_url(), authorized_caps());
        let order = test_order("async-task-order-1", Side::Yes, 1, "40");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let fill = rt.block_on(async move { venue.submit(&order) });
        assert!(
            matches!(fill, Some(Fill::Full { quantity: 1, .. })),
            "expected fill from async task, got {fill:?}"
        );
        assert_eq!(srv.state.recorded_posts.lock().unwrap().len(), 1);
    }
}
