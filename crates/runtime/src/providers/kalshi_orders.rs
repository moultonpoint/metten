//! Kalshi Trade API V2 IOC order execution and reconciliation adapter (`metten_engine::paper::Venue`).
//!
//! Encodes the current Kalshi V2 buy-only IOC order contract (`POST /trade-api/v2/portfolio/events/orders`
//! with exact fixed-point `count_fp` and `yes_price_dollars`/`no_price_dollars`), reconciles lost
//! replies through paginated order and fill lookups (`GET /trade-api/v2/portfolio/orders` and
//! `GET /trade-api/v2/portfolio/fills`), and enforces explicit small-size live safety caps before
//! any outbound network call.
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
    QuantityExceedsCap { requested: u64, max: u64 },
    PriceExceedsCap { price: String, max: String },
    InvalidPrice,
    OrderDebitExceedsCap { debit_1e8: i64, max_1e8: i64 },
    SessionSpendExceedsCap { projected_1e8: i64, max_1e8: i64 },
}

/// Exact Kalshi Trade API V2 buy-only IOC limit order payload.
///
/// Never encodes `action: "sell"`, never encodes resting/GTC time-in-force, and never emits
/// `expiration_time` alongside `immediate_or_cancel`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct KalshiOrderRequest {
    pub client_order_id: String,
    pub ticker: String,
    #[serde(rename = "type")]
    pub order_type: &'static str,
    pub action: &'static str,
    pub side: &'static str,
    pub time_in_force: &'static str,
    pub count_fp: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub yes_price_dollars: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub no_price_dollars: Option<String>,
}

impl KalshiOrderRequest {
    /// Encodes an engine `Order` into the documented Kalshi V2 buy-only IOC schema with exact
    /// fixed-point contract quantity (`count_fp`) and 4-decimal dollar limit price.
    pub fn from_order(order: &Order) -> Result<Self, String> {
        if !is_safe_token(&order.client_order_id, 128) {
            return Err("invalid client_order_id".into());
        }
        if !is_safe_token(&order.source_market_id, 128) {
            return Err("invalid ticker".into());
        }
        if order.quantity == 0 || order.quantity > 1_000_000 {
            return Err("order quantity out of bounds".into());
        }
        let price_dollars = cents_decimal_to_dollars_4dp(order.price)?;
        let (side, yes_price_dollars, no_price_dollars) = match order.side {
            Side::Yes => ("yes", Some(price_dollars), None),
            Side::No => ("no", None, Some(price_dollars)),
        };
        Ok(Self {
            client_order_id: order.client_order_id.clone(),
            ticker: order.source_market_id.clone(),
            order_type: "limit",
            action: "buy",
            side,
            time_in_force: "immediate_or_cancel",
            count_fp: format!("{}.00", order.quantity),
            yes_price_dollars,
            no_price_dollars,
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

/// Converts a contract-cents `Decimal` (`1..=99` cents, exact to $0.0001) to a 4-decimal Kalshi
/// dollar string (e.g., `35` cents -> `"0.3500"`, `35.25` cents -> `"0.3525"`).
pub fn cents_decimal_to_dollars_4dp(price: Decimal) -> Result<String, String> {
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
    let ten_thousandths = p / 10_000;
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

/// Converts a Kalshi dollar string (e.g., `"0.3500"` or `"0.3525"`) into an exact contract-cents
/// `Decimal` (e.g., `35` or `35.25`).
pub fn parse_dollars_to_cents_decimal(text: &str) -> Result<Decimal, String> {
    let raw_1e8 = parse_dollars_to_1e8(text)?;
    let whole_cents = raw_1e8 / 1_000_000;
    let frac_millionths = raw_1e8 % 1_000_000;
    let cents_str = if frac_millionths == 0 {
        whole_cents.to_string()
    } else {
        let frac = format!("{frac_millionths:06}");
        format!("{whole_cents}.{}", frac.trim_end_matches('0'))
    };
    Decimal::parse(&cents_str).map_err(|_| format!("invalid contract price '{text}'"))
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

#[derive(Debug, Deserialize)]
struct CreateOrderEnvelope {
    order: WireOrder,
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

#[derive(Debug, Deserialize)]
struct WireOrder {
    order_id: String,
    #[serde(default)]
    client_order_id: Option<String>,
    ticker: String,
    action: String,
    side: String,
    status: String,
    #[serde(default)]
    initial_count_fp: Option<String>,
    #[serde(default)]
    count_fp: Option<String>,
    #[serde(default)]
    fill_count_fp: Option<String>,
    #[serde(default)]
    yes_price_dollars: Option<String>,
    #[serde(default)]
    no_price_dollars: Option<String>,
    #[serde(default)]
    taker_fill_cost_dollars: Option<String>,
    #[serde(default)]
    taker_fees_dollars: Option<String>,
}

#[derive(Debug, Deserialize)]
struct WireFill {
    fill_id: String,
    order_id: String,
    #[serde(default)]
    ticker: Option<String>,
    #[serde(default)]
    market_ticker: Option<String>,
    action: String,
    side: String,
    count_fp: String,
    #[serde(default)]
    yes_price_dollars: Option<String>,
    #[serde(default)]
    no_price_dollars: Option<String>,
    #[serde(default)]
    fee_cost: Option<String>,
}

fn parse_side(s: &str) -> Result<Side, String> {
    match s {
        "yes" => Ok(Side::Yes),
        "no" => Ok(Side::No),
        other => Err(format!("unknown side '{other}'")),
    }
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
                Some(c) if is_safe_token(c, 256) => {
                    format!(
                        "{LIST_FILLS_PATH}?order_id={order_id}&limit={LOOKUP_PAGE_LIMIT}&cursor={c}"
                    )
                }
                None => format!("{LIST_FILLS_PATH}?order_id={order_id}&limit={LOOKUP_PAGE_LIMIT}"),
                Some(_) => return None,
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
                if fill_ticker != expected_ticker
                    || fill.action != "buy"
                    || parse_side(&fill.side).ok()? != expected_side
                {
                    return None;
                }
                let qty = parse_count_fp_whole(&fill.count_fp).ok()?;
                let price_str = match expected_side {
                    Side::Yes => fill.yes_price_dollars.as_deref()?,
                    Side::No => fill.no_price_dollars.as_deref()?,
                };
                let unit_cost_1e8 = parse_dollars_to_1e8(price_str).ok()?;
                let fill_cost =
                    i64::try_from(i128::from(qty).checked_mul(i128::from(unit_cost_1e8))?).ok()?;
                let fee_1e8 = match fill.fee_cost.as_deref() {
                    Some(f) => parse_dollars_to_1e8(f).ok()?,
                    None => 0,
                };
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

    async fn reconcile_wire_order(
        &self,
        wire: &WireOrder,
        expected_qty: u64,
        available_millionths: u64,
        verify_via_fills: bool,
    ) -> Option<(Order, Fill)> {
        if wire.action != "buy" || !is_terminal_ioc_status(&wire.status) {
            return None;
        }
        let side = parse_side(&wire.side).ok()?;
        let initial_str = wire
            .initial_count_fp
            .as_deref()
            .or(wire.count_fp.as_deref())?;
        let initial_qty = parse_count_fp_whole(initial_str).ok()?;
        if expected_qty > 0 && initial_qty != expected_qty {
            return None;
        }
        let price_str = match side {
            Side::Yes => wire.yes_price_dollars.as_deref()?,
            Side::No => wire.no_price_dollars.as_deref()?,
        };
        let price = parse_dollars_to_cents_decimal(price_str).ok()?;
        let fill_qty = match wire.fill_count_fp.as_deref() {
            Some(s) => parse_count_fp_whole(s).ok()?,
            None => 0,
        };
        if fill_qty > initial_qty {
            return None;
        }

        let reported = Order {
            client_order_id: wire.client_order_id.clone()?,
            source_market_id: wire.ticker.clone(),
            source_contract_id: String::new(),
            side,
            quantity: initial_qty,
            price,
            available_millionths,
        };

        if fill_qty == 0 {
            return Some((
                reported,
                Fill::Zero {
                    available_millionths,
                },
            ));
        }

        let order_charge = match (
            wire.taker_fill_cost_dollars.as_deref(),
            wire.taker_fees_dollars.as_deref(),
        ) {
            (Some(cost_s), Some(fee_s)) => {
                let cost = parse_dollars_to_1e8(cost_s).ok()?;
                let fee = parse_dollars_to_1e8(fee_s).ok()?;
                let debit = cost.checked_add(fee)?;
                Some(Charge { cost, fee, debit })
            }
            _ => None,
        };

        let final_charge = if verify_via_fills || order_charge.is_none() {
            let (fills_qty, fills_charge) = self
                .fetch_order_fills(&wire.order_id, &wire.ticker, side)
                .await?;
            if fills_qty != fill_qty {
                return None;
            }
            if let Some(oc) = order_charge
                && oc != fills_charge
            {
                return None;
            }
            fills_charge
        } else {
            order_charge?
        };

        let fill = if fill_qty == initial_qty {
            Fill::Full {
                quantity: fill_qty,
                charge: final_charge,
            }
        } else {
            Fill::Partial {
                quantity: fill_qty,
                charge: final_charge,
            }
        };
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

        // Explicit exchange pre-execution rejections (never 409 Conflict, which may indicate a
        // prior accepted duplicate, and never 429/5xx which are ambiguous).
        if matches!(status.as_u16(), 400 | 403 | 404 | 422) {
            return Some(Fill::Zero {
                available_millionths: order.available_millionths,
            });
        }
        if !status.is_success() {
            return None;
        }

        let envelope: CreateOrderEnvelope = serde_json::from_slice(&bytes).ok()?;
        let (reported, fill) = self
            .reconcile_wire_order(
                &envelope.order,
                order.quantity,
                order.available_millionths,
                false,
            )
            .await?;
        if reported.client_order_id != order.client_order_id
            || reported.source_market_id != order.source_market_id
            || reported.side != order.side
            || reported.price != order.price
        {
            return None;
        }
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
                Some(c) if is_safe_token(c, 256) => {
                    format!("{LIST_ORDERS_PATH}?limit={LOOKUP_PAGE_LIMIT}&cursor={c}")
                }
                None => format!("{LIST_ORDERS_PATH}?limit={LOOKUP_PAGE_LIMIT}"),
                Some(_) => return None,
            };
            let (status, bytes) = self.signed_get(&path).await?;
            if !status.is_success() {
                return None;
            }
            let page: ListOrdersEnvelope = serde_json::from_slice(&bytes).ok()?;
            for wire in page.orders {
                if wire.client_order_id.as_deref() == Some(client_order_id) {
                    let (reported, fill) = self.reconcile_wire_order(&wire, 0, 0, true).await?;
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

impl Venue for KalshiIocVenue {
    fn is_exchange(&self) -> bool {
        true
    }

    fn submit(&mut self, order: &Order) -> Option<Fill> {
        crate::block_on(self.submit_async(order))
    }

    fn lookup(&mut self, client_order_id: &str) -> Option<(Order, Fill)> {
        crate::block_on(self.lookup_async(client_order_id))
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
        /// Queue of POST actions: "full", "partial_1", "zero", "reject_422", "drop_after_exec_2"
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
            let client_order_id = body["client_order_id"].as_str().unwrap().to_owned();
            let ticker = body["ticker"].as_str().unwrap().to_owned();
            let side = body["side"].as_str().unwrap().to_owned();
            let count_fp = body["count_fp"].as_str().unwrap().to_owned();
            let price_key = if side == "yes" {
                "yes_price_dollars"
            } else {
                "no_price_dollars"
            };
            let price_str = body[price_key].as_str().unwrap().to_owned();

            match action {
                "reject_422" => {
                    return Ok(Response::builder()
                        .status(StatusCode::UNPROCESSABLE_ENTITY)
                        .body(Full::new(Bytes::from_static(
                            br#"{"error":{"code":"invalid_parameters","message":"market closed"}}"#,
                        )))
                        .unwrap());
                }
                "zero" => {
                    let order_obj = json!({
                        "order_id": order_id,
                        "client_order_id": client_order_id,
                        "ticker": ticker,
                        "action": "buy",
                        "side": side,
                        "status": "canceled",
                        "initial_count_fp": count_fp,
                        "fill_count_fp": "0.00",
                        price_key: price_str,
                        "taker_fill_cost_dollars": "0.0000",
                        "taker_fees_dollars": "0.0000"
                    });
                    state.orders.lock().unwrap().push(order_obj.clone());
                    let resp_bytes = serde_json::to_vec(&json!({ "order": order_obj })).unwrap();
                    return Ok(Response::builder()
                        .status(StatusCode::CREATED)
                        .body(Full::new(Bytes::from(resp_bytes)))
                        .unwrap());
                }
                "partial_1" => {
                    // Fill 1 contract at exact limit price with $0.0150 fee
                    let order_obj = json!({
                        "order_id": order_id,
                        "client_order_id": client_order_id,
                        "ticker": ticker,
                        "action": "buy",
                        "side": side,
                        "status": "canceled",
                        "initial_count_fp": count_fp,
                        "fill_count_fp": "1.00",
                        price_key: price_str,
                        "taker_fill_cost_dollars": price_str,
                        "taker_fees_dollars": "0.0150"
                    });
                    state.orders.lock().unwrap().push(order_obj.clone());
                    state.fills.lock().unwrap().push(json!({
                        "fill_id": format!("fill-{order_id}-1"),
                        "order_id": order_id,
                        "ticker": ticker,
                        "action": "buy",
                        "side": side,
                        "count_fp": "1.00",
                        price_key: price_str,
                        "fee_cost": "0.0150"
                    }));
                    let resp_bytes = serde_json::to_vec(&json!({ "order": order_obj })).unwrap();
                    return Ok(Response::builder()
                        .status(StatusCode::CREATED)
                        .body(Full::new(Bytes::from(resp_bytes)))
                        .unwrap());
                }
                "drop_after_exec_2" => {
                    // Execute 2 fills on the server (split across 2 fill records to test pagination!)
                    // AND drop the TCP connection without returning an HTTP response!
                    let order_obj = json!({
                        "order_id": order_id,
                        "client_order_id": client_order_id,
                        "ticker": ticker,
                        "action": "buy",
                        "side": side,
                        "status": "executed",
                        "initial_count_fp": count_fp,
                        "fill_count_fp": "2.00",
                        price_key: price_str,
                        "taker_fill_cost_dollars": "0.6800",
                        "taker_fees_dollars": "0.0300"
                    });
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
                    state.orders.lock().unwrap().push(order_obj);
                    // Fill 1 at 0.3400 ($0.0150 fee) + Fill 2 at 0.3400 ($0.0150 fee) = 0.6800 + 0.0300
                    state.fills.lock().unwrap().push(json!({
                        "fill_id": format!("fill-{order_id}-a"),
                        "order_id": order_id,
                        "ticker": ticker,
                        "action": "buy",
                        "side": side,
                        "count_fp": "1.00",
                        price_key: "0.3400",
                        "fee_cost": "0.0150"
                    }));
                    state.fills.lock().unwrap().push(json!({
                        "fill_id": format!("fill-{order_id}-b"),
                        "order_id": order_id,
                        "ticker": ticker,
                        "action": "buy",
                        "side": side,
                        "count_fp": "1.00",
                        price_key: "0.3400",
                        "fee_cost": "0.0150"
                    }));
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::ConnectionReset,
                        "simulated lost HTTP reply after execution",
                    ));
                }
                _ => {
                    // "full": fill entire quantity with 1 cent price improvement ($0.3400 on a $0.3500 limit!)
                    let qty = parse_count_fp_whole(&count_fp).unwrap();
                    let unit = parse_dollars_to_1e8(&price_str)
                        .unwrap()
                        .saturating_sub(1_000_000)
                        .max(1_000_000);
                    let total_cost_1e8 = (qty as i64) * unit;
                    let total_fee_1e8 = (qty as i64) * 1_500_000; // $0.0150/contract
                    let cost_str = format!(
                        "{}.{:04}",
                        total_cost_1e8 / DOLLAR,
                        (total_cost_1e8 % DOLLAR) / 10_000
                    );
                    let fee_str = format!(
                        "{}.{:04}",
                        total_fee_1e8 / DOLLAR,
                        (total_fee_1e8 % DOLLAR) / 10_000
                    );
                    let order_obj = json!({
                        "order_id": order_id,
                        "client_order_id": client_order_id,
                        "ticker": ticker,
                        "action": "buy",
                        "side": side,
                        "status": "executed",
                        "initial_count_fp": count_fp,
                        "fill_count_fp": count_fp,
                        price_key: price_str,
                        "taker_fill_cost_dollars": cost_str,
                        "taker_fees_dollars": fee_str
                    });
                    state.orders.lock().unwrap().push(order_obj.clone());
                    let resp_bytes = serde_json::to_vec(&json!({ "order": order_obj })).unwrap();
                    return Ok(Response::builder()
                        .status(StatusCode::CREATED)
                        .body(Full::new(Bytes::from(resp_bytes)))
                        .unwrap());
                }
            }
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
            let bytes =
                serde_json::to_vec(&json!({ "orders": slice, "cursor": next_cursor })).unwrap();
            return Ok(Response::builder()
                .status(StatusCode::OK)
                .body(Full::new(Bytes::from(bytes)))
                .unwrap());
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
            let bytes =
                serde_json::to_vec(&json!({ "fills": slice, "cursor": next_cursor })).unwrap();
            return Ok(Response::builder()
                .status(StatusCode::OK)
                .body(Full::new(Bytes::from(bytes)))
                .unwrap());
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

    #[test]
    fn encodes_both_sides_ioc_fixed_point_schema_and_verifies_signed_headers() {
        let server = MockServer::start(vec!["full", "full"]);
        let mut caps = LiveSafetyCaps::training_wheels();
        caps.live_authorized = true;
        caps.max_contracts_per_order = 2;
        caps.max_order_debit_1e8 = 2 * DOLLAR;
        caps.max_session_spend_1e8 = 10 * DOLLAR;

        let (mut venue, vk) = make_venue(server.base_url(), caps);

        let yes_order = Order {
            client_order_id: "metten-yes-1".into(),
            source_market_id: "KXBTC15M-TEST-1".into(),
            source_contract_id: "KXBTC15M-TEST-1-C".into(),
            side: Side::Yes,
            quantity: 1,
            price: Decimal::parse("35").unwrap(),
            available_millionths: 5_000_000,
        };
        let no_order = Order {
            client_order_id: "metten-no-2".into(),
            source_market_id: "KXBTC15M-TEST-1".into(),
            source_contract_id: "KXBTC15M-TEST-1-C".into(),
            side: Side::No,
            quantity: 2,
            price: Decimal::parse("62.5").unwrap(),
            available_millionths: 5_000_000,
        };

        assert!(matches!(
            venue.submit(&yes_order),
            Some(Fill::Full { quantity: 1, .. })
        ));
        assert!(matches!(
            venue.submit(&no_order),
            Some(Fill::Full { quantity: 2, .. })
        ));

        let posts = server.state.recorded_posts.lock().unwrap();
        assert_eq!(posts.len(), 2);

        // Verify YES payload
        let (yes_body, key_id, ts, sig_b64) = &posts[0];
        assert_eq!(key_id, "test-key-id");
        assert_eq!(yes_body["action"], "buy");
        assert_eq!(yes_body["type"], "limit");
        assert_eq!(yes_body["side"], "yes");
        assert_eq!(yes_body["time_in_force"], "immediate_or_cancel");
        assert_eq!(yes_body["count_fp"], "1.00");
        assert_eq!(yes_body["yes_price_dollars"], "0.3500");
        assert!(yes_body.get("no_price_dollars").is_none());
        assert!(yes_body.get("expiration_time").is_none());

        // Cryptographically verify signature header
        let expected_msg = format!("{ts}POST{CREATE_ORDER_PATH}");
        let sig_bytes = STANDARD.decode(sig_b64).unwrap();
        let sig = Signature::from_slice(&sig_bytes).unwrap();
        vk.verify(expected_msg.as_bytes(), &sig).unwrap();

        // Verify NO payload
        let (no_body, ..) = &posts[1];
        assert_eq!(no_body["action"], "buy");
        assert_eq!(no_body["side"], "no");
        assert_eq!(no_body["count_fp"], "2.00");
        assert_eq!(no_body["no_price_dollars"], "0.6250");
        assert!(no_body.get("yes_price_dollars").is_none());
    }

    #[test]
    fn safety_caps_refuse_unauthorized_oversized_and_over_budget_before_network() {
        let server = MockServer::start(vec!["full"]);
        let order_1 = Order {
            client_order_id: "cap-1".into(),
            source_market_id: "KXBTC15M-CAP".into(),
            source_contract_id: "KXBTC15M-CAP-C".into(),
            side: Side::Yes,
            quantity: 1,
            price: Decimal::parse("35").unwrap(),
            available_millionths: 5_000_000,
        };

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
    fn engine_lifecycle_partial_zero_reject_and_full_fill_never_reuses_client_order_id() {
        let dir = unique_dir("lifecycle");
        let db = dir.join("session.sqlite");
        // Sequence: 422 rejection -> zero fill -> partial fill (1 of 2) -> remainder full fill (1 of 1)
        let server = MockServer::start(vec!["reject_422", "zero", "partial_1", "full"]);
        let mut caps = LiveSafetyCaps::training_wheels();
        caps.live_authorized = true;
        caps.max_contracts_per_order = 2;
        caps.max_order_debit_1e8 = 2 * DOLLAR;
        caps.max_session_spend_1e8 = 10 * DOLLAR;
        let (venue, _) = make_venue(server.base_url(), caps);

        let engine = Arc::new(Engine::open_with_venue(&db, |_| Box::new(venue)).unwrap());
        let (version_id, settings) = save_test_strategy_and_settings(&engine, "2");

        let base = 1_700_000_000_000i64;
        let open_utc = base + 2_000;
        let close_utc = open_utc + 900_000;
        let ticker = "KXBTC15M-LIFE1";
        let market = FrameMarket {
            ticker: ticker.into(),
            contract: "KXBTC15M-LIFE1-C".into(),
            open_utc,
            verified: true,
            opening: Some(Decimal::parse("85000").unwrap()),
        };

        let frames = vec![
            Frame {
                read_utc: base,
                now_utc: base,
                open: [true, false, false, false],
                heard_utc: [Some(base), None, None, None, None, None],
                epochs: [1; 6],
                markets: vec![market.clone()],
                seeds: vec![(
                    base,
                    Stream::Book as usize,
                    vec![
                        make_ask(ticker, Side::Yes, "55", "s-y"),
                        make_ask(ticker, Side::No, "45", "s-n"),
                    ],
                )],
                confirmations: vec![(base, Stream::Book as usize)],
                ..Default::default()
            },
            Frame {
                read_utc: base + 1_000,
                now_utc: base + 1_000,
                open: [true, false, false, false],
                heard_utc: [Some(base + 1_000), None, None, None, None, None],
                epochs: [1; 6],
                markets: vec![market.clone()],
                seeds: vec![(
                    base + 1_000,
                    Stream::Book as usize,
                    vec![
                        make_ask(ticker, Side::Yes, "55", "s-y"),
                        make_ask(ticker, Side::No, "45", "s-n"),
                    ],
                )],
                confirmations: vec![(base + 1_000, Stream::Book as usize)],
                ..Default::default()
            },
            // Quote 1: 35c -> 422 rejection (Fill::Zero)
            Frame {
                read_utc: open_utc + 500,
                now_utc: open_utc + 500,
                open: [true, false, false, false],
                heard_utc: [Some(open_utc + 500), None, None, None, None, None],
                epochs: [1; 6],
                markets: vec![market.clone()],
                confirmations: vec![(open_utc + 500, Stream::Book as usize)],
                changes: vec![(
                    open_utc + 500,
                    Stream::Book as usize,
                    vec![
                        make_ask(ticker, Side::Yes, "35", "q1-y"),
                        make_ask(ticker, Side::No, "65", "q1-n"),
                    ],
                )],
                ..Default::default()
            },
            // Quote 2: 34c -> IOC canceled zero fill
            Frame {
                read_utc: open_utc + 1_500,
                now_utc: open_utc + 1_500,
                open: [true, false, false, false],
                heard_utc: [Some(open_utc + 1_500), None, None, None, None, None],
                epochs: [1; 6],
                markets: vec![market.clone()],
                confirmations: vec![(open_utc + 1_500, Stream::Book as usize)],
                changes: vec![(
                    open_utc + 1_500,
                    Stream::Book as usize,
                    vec![
                        make_ask(ticker, Side::Yes, "34", "q2-y"),
                        make_ask(ticker, Side::No, "66", "q2-n"),
                    ],
                )],
                ..Default::default()
            },
            // Quote 3: 35c -> partial fill 1 of 2 @ $0.35 + $0.0150 fee
            Frame {
                read_utc: open_utc + 2_500,
                now_utc: open_utc + 2_500,
                open: [true, false, false, false],
                heard_utc: [Some(open_utc + 2_500), None, None, None, None, None],
                epochs: [1; 6],
                markets: vec![market.clone()],
                confirmations: vec![(open_utc + 2_500, Stream::Book as usize)],
                changes: vec![(
                    open_utc + 2_500,
                    Stream::Book as usize,
                    vec![
                        make_ask(ticker, Side::Yes, "35", "q3-y"),
                        make_ask(ticker, Side::No, "65", "q3-n"),
                    ],
                )],
                ..Default::default()
            },
            // Quote 4: 34c -> remainder 1 of 1 full fill @ $0.33 (1c improvement!) + $0.0150 fee
            Frame {
                read_utc: open_utc + 3_500,
                now_utc: open_utc + 3_500,
                open: [true, false, false, false],
                heard_utc: [Some(open_utc + 3_500), None, None, None, None, None],
                epochs: [1; 6],
                markets: vec![market.clone()],
                confirmations: vec![(open_utc + 3_500, Stream::Book as usize)],
                changes: vec![(
                    open_utc + 3_500,
                    Stream::Book as usize,
                    vec![
                        make_ask(ticker, Side::Yes, "34", "q4-y"),
                        make_ask(ticker, Side::No, "66", "q4-n"),
                    ],
                )],
                ..Default::default()
            },
            // Post-close settlement (YES wins)
            Frame {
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
            },
        ];

        let (summary, _) = replay_observed_frames(&engine, version_id, settings, &frames).unwrap();
        let run_id: i64 = summary.run_id.parse().unwrap();

        // Verify 4 distinct client_order_ids were sent and the 4th only requested the 1 remaining contract!
        let posts = server.state.recorded_posts.lock().unwrap();
        assert_eq!(posts.len(), 4);
        let ids: BTreeSet<&str> = posts
            .iter()
            .map(|(b, ..)| b["client_order_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids.len(), 4, "client_order_id must never be reused");
        assert_eq!(posts[0].0["count_fp"], "2.00");
        assert_eq!(posts[1].0["count_fp"], "2.00");
        assert_eq!(posts[2].0["count_fp"], "2.00");
        assert_eq!(posts[3].0["count_fp"], "1.00");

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
        let server = MockServer::start(vec!["drop_after_exec_2"]);
        let mut caps = LiveSafetyCaps::training_wheels();
        caps.live_authorized = true;
        caps.max_contracts_per_order = 2;
        caps.max_order_debit_1e8 = 2 * DOLLAR;
        caps.max_session_spend_1e8 = 10 * DOLLAR;

        let (venue1, _) = make_venue(server.base_url(), caps.clone());
        let engine1 = Arc::new(Engine::open_with_venue(&db, |_| Box::new(venue1)).unwrap());
        let (version_id, settings) = save_test_strategy_and_settings(&engine1, "2");

        let base = 1_700_000_000_000i64;
        let open_utc = base + 2_000;
        let close_utc = open_utc + 900_000;
        let ticker = "KXBTC15M-LOST1";
        let market = FrameMarket {
            ticker: ticker.into(),
            contract: "KXBTC15M-LOST1-C".into(),
            open_utc,
            verified: true,
            opening: Some(Decimal::parse("85000").unwrap()),
        };

        let frames = vec![
            Frame {
                read_utc: base,
                now_utc: base,
                open: [true, false, false, false],
                heard_utc: [Some(base), None, None, None, None, None],
                epochs: [1; 6],
                markets: vec![market.clone()],
                seeds: vec![(
                    base,
                    Stream::Book as usize,
                    vec![
                        make_ask(ticker, Side::Yes, "55", "s-y"),
                        make_ask(ticker, Side::No, "45", "s-n"),
                    ],
                )],
                confirmations: vec![(base, Stream::Book as usize)],
                ..Default::default()
            },
            Frame {
                read_utc: base + 1_000,
                now_utc: base + 1_000,
                open: [true, false, false, false],
                heard_utc: [Some(base + 1_000), None, None, None, None, None],
                epochs: [1; 6],
                markets: vec![market.clone()],
                seeds: vec![(
                    base + 1_000,
                    Stream::Book as usize,
                    vec![
                        make_ask(ticker, Side::Yes, "55", "s-y"),
                        make_ask(ticker, Side::No, "45", "s-n"),
                    ],
                )],
                confirmations: vec![(base + 1_000, Stream::Book as usize)],
                ..Default::default()
            },
            // Quote triggers order: mock server executes 2 fills and drops the TCP connection!
            Frame {
                read_utc: open_utc + 500,
                now_utc: open_utc + 500,
                open: [true, false, false, false],
                heard_utc: [Some(open_utc + 500), None, None, None, None, None],
                epochs: [1; 6],
                markets: vec![market],
                confirmations: vec![(open_utc + 500, Stream::Book as usize)],
                changes: vec![(
                    open_utc + 500,
                    Stream::Book as usize,
                    vec![
                        make_ask(ticker, Side::Yes, "35", "lost-y"),
                        make_ask(ticker, Side::No, "65", "lost-n"),
                    ],
                )],
                ..Default::default()
            },
        ];

        let (summary, _) = replay_observed_frames(&engine1, version_id, settings, &frames).unwrap();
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
}
