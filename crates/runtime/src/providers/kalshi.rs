//! Fixed Kalshi channels; books and provider identities never enter strategy code.
use super::{Failure, memory::Memory, wire::*};
use metten_engine::{
    sources::Stream,
    strategy::{Asset, Side},
};
use serde::Deserialize;
use serde_json::value::RawValue;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use tokio::sync::OwnedSemaphorePermit;
pub(super) const BOOK_BYTES: usize = 2 * 8192 * 128 + 65536;
/// Bound per-market retained trade IDs so high-volume candles cannot exhaust the 64 MiB pool.
const MAX_MARKET_TRADES: usize = 4_096;
/// Bound distinct unknown informational metadata message names logged per connection.
const MAX_IGNORED_METADATA_KINDS: usize = 32;
#[derive(Deserialize)]
pub(super) struct Message<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    sid: Option<u64>,
    id: Option<u32>,
    sending_ts_ms: Option<u64>,
    seq: Option<u64>,
    #[serde(borrow)]
    msg: Option<&'a RawValue>,
}
#[derive(Deserialize)]
struct Payload<'a> {
    market_ticker: Option<&'a str>,
    clock: Option<u64>,
    received_at: Option<u64>,
    #[serde(borrow)]
    yes_dollars_fp: Option<&'a RawValue>,
    #[serde(borrow)]
    no_dollars_fp: Option<&'a RawValue>,
    #[serde(borrow)]
    price_dollars: Option<&'a RawValue>,
    #[serde(borrow)]
    delta_fp: Option<&'a RawValue>,
    side: Option<&'a str>,
    trade_id: Option<&'a str>,
    #[serde(borrow)]
    yes_price_dollars: Option<&'a RawValue>,
    #[serde(borrow)]
    no_price_dollars: Option<&'a RawValue>,
    ts_ms: Option<u64>,
    #[serde(borrow)]
    count_fp: Option<&'a RawValue>,
    taker_side: Option<&'a str>,
    is_block_trade: Option<bool>,
    #[serde(borrow)]
    avg_60s_data: Option<&'a RawValue>,
    #[serde(borrow)]
    last_60s_windowed_average_15min: Option<&'a RawValue>,
    index_id: Option<&'a str>,
    #[serde(borrow)]
    data: Option<&'a RawValue>,
}
#[derive(Deserialize)]
struct Index<'a> {
    id: &'a str,
    time: u64,
    #[serde(borrow)]
    value: &'a RawValue,
}
struct Book {
    yes: BTreeMap<i128, i128>,
    no: BTreeMap<i128, i128>,
    _charge: OwnedSemaphorePermit,
}
#[derive(Default)]
struct TradeLedger {
    seen: BTreeMap<String, (i128, i128, OwnedSemaphorePermit)>,
    order: VecDeque<String>,
    initialized: bool,
}
pub struct Kalshi {
    memory: Memory,
    /// The one CF Benchmarks index this connection reads; any other is refused.
    index_id: &'static str,
    books: BTreeMap<String, Book>,
    sequences: BTreeMap<u64, u64>,
    sids: BTreeMap<u64, Stream>,
    retired: BTreeMap<u64, Stream>,
    trades: BTreeMap<String, TradeLedger>,
    ignored_metadata_kinds: BTreeSet<String>,
    index: Trades,
    index_available: Option<bool>,
}
impl Kalshi {
    pub fn new(memory: Memory, asset: &Asset) -> Self {
        Self {
            memory,
            index_id: asset.index_id,
            books: BTreeMap::new(),
            sequences: BTreeMap::new(),
            sids: BTreeMap::new(),
            retired: BTreeMap::new(),
            trades: BTreeMap::new(),
            ignored_metadata_kinds: BTreeSet::new(),
            index: Trades::default(),
            index_available: None,
        }
    }
    pub fn retain(&mut self, tickers: &[String]) {
        self.books.retain(|k, _| tickers.contains(k));
        self.trades.retain(|k, _| tickers.contains(k));
    }
    pub fn reconnect(&mut self) {
        self.books.clear();
        self.sequences.clear();
        self.sids.clear();
        self.retired.clear();
        self.ignored_metadata_kinds.clear();
        self.index_available = None;
        self.index.reconnect()
    }
    fn sequence(&mut self, sid: u64, seq: u64) -> Result<bool, Failure> {
        if sid == 0 {
            return Err(Failure::Protocol);
        }
        if let Some(last) = self.sequences.get(&sid) {
            if seq <= *last {
                return Ok(false);
            }
            if last.checked_add(1) != Some(seq) {
                if self
                    .sids
                    .get(&sid)
                    .is_none_or(|s| matches!(s, Stream::Book | Stream::Metadata))
                {
                    self.books.clear();
                }
                if self.sids.get(&sid) == Some(&Stream::Brti) {
                    self.index.reconnect();
                    self.index_available = None;
                }
                self.sequences.insert(sid, seq);
                return Err(Failure::Transport);
            }
        }
        if !self.sequences.contains_key(&sid) && self.sequences.len() == 4 {
            return Err(Failure::Capacity);
        }
        self.sequences.insert(sid, seq);
        Ok(true)
    }
    fn is_control_kind(kind: &str) -> bool {
        matches!(kind, "subscribed" | "unsubscribed" | "error" | "ok")
    }
    fn stream_kind(kind: &str) -> Option<Stream> {
        match kind {
            "orderbook_snapshot" | "orderbook_delta" => Some(Stream::Book),
            "trade" => Some(Stream::Trades),
            "cfbenchmarks_value" | "cfbenchmarks_value_indexlist" => Some(Stream::Brti),
            "market_lifecycle_v2"
            | "event_lifecycle"
            | "event_fee_update"
            | "event_finalized"
            | "milestone_updated" => Some(Stream::Metadata),
            _ => None,
        }
    }
    fn is_metadata_sid(&self, sid: u64) -> bool {
        self.sids.get(&sid) == Some(&Stream::Metadata)
            || self.retired.get(&sid) == Some(&Stream::Metadata)
    }
    pub fn skip_obsolete(&mut self, bytes: &[u8]) -> Result<(), Failure> {
        let m: Message<'_> = decode(bytes)?;
        if let (Some(sid), Some(seq)) = (m.sid, m.seq)
            && let Some(last) = self.sequences.get_mut(&sid)
        {
            *last = (*last).max(seq)
        }
        Ok(())
    }
    pub fn stream(
        &self,
        message: &Message<'_>,
        disabled: &[bool; 6],
    ) -> Result<Option<Stream>, Failure> {
        let stream = match Self::stream_kind(message.kind) {
            Some(stream) => Some(stream),
            None if !Self::is_control_kind(message.kind)
                && message.sid.is_some_and(|sid| self.is_metadata_sid(sid)) =>
            {
                Some(Stream::Metadata)
            }
            None => None,
        };
        if let Some(stream) = stream
            && !disabled[stream as usize]
            && self.sids.get(&message.sid.ok_or(Failure::Protocol)?) != Some(&stream)
            && self.retired.get(&message.sid.ok_or(Failure::Protocol)?) != Some(&stream)
        {
            return Err(Failure::Protocol);
        }
        Ok(stream)
    }
    pub fn retiring(&self, stream: Stream) -> bool {
        self.retired.values().any(|owned| *owned == stream)
    }
    pub fn retired_frame(&self, bytes: &[u8]) -> bool {
        !self.retired.is_empty()
            && decode::<Message<'_>>(bytes).is_ok_and(|m| {
                m.sid
                    .and_then(|sid| self.retired.get(&sid))
                    .is_some_and(|stream| match Self::stream_kind(m.kind) {
                        Some(kind_stream) => kind_stream == *stream,
                        None => *stream == Stream::Metadata && !Self::is_control_kind(m.kind),
                    })
            })
    }
    pub fn sid(&self, stream: Stream) -> Option<u32> {
        self.sids
            .iter()
            .find(|(_, s)| **s == stream)
            .and_then(|(sid, _)| u32::try_from(*sid).ok())
    }
    pub fn retire(&mut self, stream: Stream) -> Result<(), Failure> {
        if let Some((&sid, _)) = self.sids.iter().find(|(_, owned)| **owned == stream) {
            if self.retired.len() == 4 {
                return Err(Failure::Capacity);
            }
            self.retired.insert(sid, stream);
        }
        self.sequences
            .retain(|sid, _| self.sids.get(sid) != Some(&stream));
        self.sids.retain(|_, owned| *owned != stream);
        if stream == Stream::Book {
            self.books.clear();
        }
        if stream == Stream::Brti {
            self.index.reconnect();
            self.index_available = None;
        }
        Ok(())
    }
    pub fn discard_book(&mut self) {
        self.books.clear();
    }

    pub fn message(bytes: &[u8]) -> Result<Message<'_>, Failure> {
        decode(bytes)
    }
    #[cfg(test)]
    pub fn decode(
        &mut self,
        bytes: &[u8],
        tickers: &[String],
        emit: impl FnMut(Event) -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        self.accept(Self::message(bytes)?, tickers, emit)
    }
    pub fn accept(
        &mut self,
        m: Message<'_>,
        tickers: &[String],
        mut emit: impl FnMut(Event) -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        if m.kind == "unsubscribed" {
            m.seq.ok_or(Failure::Protocol)?;
            let sid = m.sid.ok_or(Failure::Protocol)?;
            let stream = self
                .retired
                .remove(&sid)
                .or_else(|| self.sids.remove(&sid))
                .ok_or(Failure::Protocol)?;
            self.sequences.remove(&sid);
            if let Some(id) = m.id {
                emit(Event::ControlAcknowledged(id))?;
            }
            return emit(Event::Unsubscribed(
                stream,
                u32::try_from(sid).map_err(|_| Failure::Capacity)?,
            ));
        }
        if m.kind == "error" {
            #[derive(Deserialize)]
            struct Rejected {
                code: u32,
            }
            let rejected: Rejected = decode(m.msg.ok_or(Failure::Protocol)?.get().as_bytes())?;
            if matches!(rejected.code, 10 | 25)
                && let Some(sid) = m.sid
            {
                if self.retired.contains_key(&sid) {
                    return Ok(());
                }
                let stream = *self.sids.get(&sid).ok_or(Failure::Protocol)?;
                self.retire(stream)?;
                return emit(Event::SubscriptionEnded(
                    stream,
                    u32::try_from(sid).map_err(|_| Failure::Capacity)?,
                ));
            }
            return emit(Event::ControlRejected(
                m.id.ok_or(Failure::Protocol)?,
                rejected.code,
            ));
        }
        if let Some(sid) = m.sid
            && let Some(&stream) = self.retired.get(&sid)
        {
            if m.kind == "ok" {
                return emit(Event::ControlAcknowledged(m.id.ok_or(Failure::Protocol)?));
            }
            if Self::stream_kind(m.kind) == Some(stream) {
                return Ok(());
            }
            return Err(Failure::Protocol);
        }
        if m.kind == "ok" {
            if let Some(sid) = m.sid {
                let stream = *self.sids.get(&sid).ok_or(Failure::Protocol)?;
                match self.sequence(sid, m.seq.ok_or(Failure::Protocol)?) {
                    Ok(false) => return Ok(()),
                    Ok(true) => (),
                    Err(Failure::Transport) => {
                        return emit(Event::Gap(
                            stream,
                            u32::try_from(sid).map_err(|_| Failure::Capacity)?,
                        ));
                    }
                    Err(error) => return Err(error),
                }
            }
            return emit(Event::ControlAcknowledged(m.id.ok_or(Failure::Protocol)?));
        }
        if m.kind == "subscribed" {
            #[derive(Deserialize)]
            struct Ack<'a> {
                channel: &'a str,
                sid: u64,
            }
            let ack: Ack<'_> = decode(m.msg.ok_or(Failure::Protocol)?.get().as_bytes())?;
            let stream = match ack.channel {
                "orderbook_delta" => Stream::Book,
                "trade" => Stream::Trades,
                "cfbenchmarks_value" => Stream::Brti,
                "market_lifecycle_v2" => Stream::Metadata,
                _ => return Err(Failure::Protocol),
            };
            if ack.sid == 0 || (!self.sids.contains_key(&ack.sid) && self.sids.len() == 4) {
                return Err(Failure::Capacity);
            }
            if let Some((sid, _)) = self.sids.iter().find(|(_, s)| **s == stream) {
                if *sid != ack.sid {
                    return Err(Failure::Protocol);
                }
                return emit(Event::Acknowledged(
                    stream,
                    u32::try_from(ack.sid).map_err(|_| Failure::Capacity)?,
                ));
            }
            self.sequences
                .retain(|sid, _| self.sids.get(sid) != Some(&stream));
            self.sids.retain(|_, s| *s != stream);
            self.sids.insert(ack.sid, stream);
            return emit(Event::Acknowledged(
                stream,
                u32::try_from(ack.sid).map_err(|_| Failure::Capacity)?,
            ));
        }
        let (stream, unknown_metadata) = match Self::stream_kind(m.kind) {
            Some(stream) => (stream, false),
            None => {
                let sid = m.sid.ok_or(Failure::Protocol)?;
                if !Self::is_control_kind(m.kind) && self.sids.get(&sid) == Some(&Stream::Metadata)
                {
                    (Stream::Metadata, true)
                } else {
                    return Err(Failure::Protocol);
                }
            }
        };
        if self.sids.get(&m.sid.ok_or(Failure::Protocol)?) != Some(&stream) {
            return Err(Failure::Protocol);
        }
        match self.sequence(
            m.sid.ok_or(Failure::Protocol)?,
            m.seq.ok_or(Failure::Protocol)?,
        ) {
            Ok(false) => return Ok(()),
            Ok(true) => (),
            Err(Failure::Transport) => {
                return emit(Event::Gap(
                    stream,
                    u32::try_from(m.sid.unwrap()).map_err(|_| Failure::Capacity)?,
                ));
            }
            Err(error) => return Err(error),
        }
        if unknown_metadata {
            // Keep sequence continuity when Kalshi adds informational event types on
            // `market_lifecycle_v2`, while still requiring a JSON object payload.
            let raw = m.msg.ok_or(Failure::Protocol)?.get();
            if !raw.starts_with('{') {
                return Err(Failure::Protocol);
            }
            if self.ignored_metadata_kinds.len() < MAX_IGNORED_METADATA_KINDS
                && self.ignored_metadata_kinds.insert(m.kind.to_owned())
            {
                eprintln!(
                    "kalshi metadata: ignoring unknown informational message type '{}'",
                    m.kind
                );
            }
            return emit(Event::Heartbeat);
        }
        if m.kind == "cfbenchmarks_value_indexlist" {
            #[derive(Deserialize)]
            struct Available<'a> {
                #[serde(borrow)]
                index_ids: List<&'a str>,
            }
            let available: Available<'_> =
                decode(m.msg.ok_or(Failure::Protocol)?.get().as_bytes())?;
            for id in &available.index_ids.0 {
                identity(id)?;
            }
            let found = available.index_ids.0.contains(&self.index_id);
            self.index_available = Some(found);
            return if found {
                emit(Event::Heartbeat)
            } else {
                emit(Event::Absent(Stream::Brti))
            };
        }
        if m.kind == "event_lifecycle" {
            #[derive(Deserialize)]
            struct Created<'a> {
                event_ticker: &'a str,
                series_ticker: &'a str,
                collateral_return_type: &'a str,
                #[serde(rename = "exchange_index")]
                _exchange_index: i32,
                #[serde(rename = "title")]
                _title: String,
                #[serde(rename = "subtitle")]
                _subtitle: String,
                #[serde(rename = "strike_date")]
                _strike_date: Option<i64>,
                #[serde(rename = "strike_period")]
                _strike_period: Option<String>,
            }
            let event: Created<'_> = decode(m.msg.ok_or(Failure::Protocol)?.get().as_bytes())?;
            identity(event.event_ticker)?;
            identity(event.series_ticker)?;
            if !matches!(event.collateral_return_type, "" | "MECNET" | "DIRECNET") {
                return Err(Failure::Protocol);
            }
            // Creation does not change retained market metadata; bounded discovery finds successors.
            return emit(Event::Heartbeat);
        }
        if m.kind == "event_fee_update" {
            #[derive(Deserialize)]
            struct Fees<'a> {
                event_ticker: &'a str,
                #[serde(borrow)]
                fee_type_override: &'a RawValue,
                #[serde(borrow)]
                fee_multiplier_override: &'a RawValue,
            }
            let event: Fees<'_> = decode(m.msg.ok_or(Failure::Protocol)?.get().as_bytes())?;
            identity(event.event_ticker)?;
            let kind: Option<&str> = serde_json::from_str(event.fee_type_override.get())
                .map_err(|_| Failure::Protocol)?;
            if !matches!(
                kind,
                None | Some(
                    "quadratic"
                        | "quadratic_with_maker_fees"
                        | "quadratic_with_combo_maker_fees"
                        | "flat"
                        | "margin_market_maker_program_fees"
                )
            ) || serde_json::from_str::<Option<serde_json::Number>>(
                event.fee_multiplier_override.get(),
            )
            .is_err()
            {
                return Err(Failure::Protocol);
            }
            // The read-only slice does not calculate fees or authorize purchases.
            return emit(Event::Heartbeat);
        }
        if m.kind == "event_finalized" {
            #[derive(Deserialize)]
            struct Finalized<'a> {
                event_ticker: &'a str,
                finalized_ts: u64,
            }
            let event: Finalized<'_> = decode(m.msg.ok_or(Failure::Protocol)?.get().as_bytes())?;
            identity(event.event_ticker)?;
            if event.finalized_ts == 0 {
                return Err(Failure::Protocol);
            }
            // Every market of the event has settled; final results are read separately.
            return emit(Event::Heartbeat);
        }
        if m.kind == "milestone_updated" {
            #[derive(Deserialize)]
            struct Milestone<'a> {
                milestone_id: &'a str,
                last_updated_ts_us: u64,
                #[serde(borrow)]
                milestone: &'a RawValue,
            }
            let raw = m.msg.ok_or(Failure::Protocol)?.get();
            if !raw.starts_with('{') {
                return Err(Failure::Protocol);
            }
            let update: Milestone<'_> = decode(raw.as_bytes())?;
            identity(update.milestone_id)?;
            if update.last_updated_ts_us == 0 || !update.milestone.get().starts_with('{') {
                return Err(Failure::Protocol);
            }
            return emit(Event::Heartbeat);
        }
        if m.kind == "orderbook_delta" {
            // Outer `Message` already passed `wire::decode` bounds; decode full `Payload` so all
            // field type/duplicate checks match `main` identically.
            let raw = m.msg.ok_or(Failure::Protocol)?.get();
            let d: Payload<'_> = serde_json::from_str(raw).map_err(|_| Failure::Protocol)?;
            let ticker = d.market_ticker.ok_or(Failure::Protocol)?;
            identity(ticker)?;
            if !tickers.iter().any(|t| t == ticker) {
                return Ok(());
            }
            let Some(book) = self.books.get_mut(ticker) else {
                return Ok(());
            };
            let before_yes = book.yes.last_key_value().map(|(&p, &q)| (p, q));
            let before_no = book.no.last_key_value().map(|(&p, &q)| (p, q));
            let levels = match d.side {
                Some("yes") => &mut book.yes,
                Some("no") => &mut book.no,
                _ => return Err(Failure::Protocol),
            };
            let price = cents(d.price_dollars.ok_or(Failure::Protocol)?)?.millionths();
            let delta = number(d.delta_fp.ok_or(Failure::Protocol)?)?.millionths();
            let quantity = levels
                .get(&price)
                .copied()
                .unwrap_or(0)
                .checked_add(delta)
                .ok_or(Failure::Protocol)?;
            scaled(quantity)?;
            if quantity < 0 {
                return Err(Failure::Protocol);
            }
            if quantity == 0 {
                levels.remove(&price);
            } else {
                if !levels.contains_key(&price) && levels.len() == 8192 {
                    return Err(Failure::Capacity);
                }
                levels.insert(price, quantity);
            }
            let after_yes = book.yes.last_key_value().map(|(&p, &q)| (p, q));
            let after_no = book.no.last_key_value().map(|(&p, &q)| (p, q));
            if before_yes == after_yes
                && before_no == after_no
                && let (Some((yp, yq)), Some((np, nq))) = (after_yes, after_no)
            {
                return emit(Event::QuietBook(QuietBook {
                    market: ticker.into(),
                    sid: m.sid.unwrap(),
                    sequence: m.seq.unwrap(),
                    sending_ts_ms: m.sending_ts_ms,
                    clock: d.clock,
                    time: d.ts_ms.map(|t| t.to_string()),
                    yes: (scaled(yp)?, scaled(yq)?),
                    no: (scaled(np)?, scaled(nq)?),
                }));
            }
            let yes = after_yes.map(|(p, _)| p);
            let no = after_no.map(|(p, _)| p);
            let yes_qty = after_yes.map(|(_, q)| scaled(q)).transpose()?;
            let no_qty = after_no.map(|(_, q)| scaled(q)).transpose()?;
            let readings = vec![
                Reading {
                    field: "bid",
                    side: Some(Side::Yes),
                    value: yes.map(scaled).transpose()?,
                },
                Reading {
                    field: "bid",
                    side: Some(Side::No),
                    value: no.map(scaled).transpose()?,
                },
                Reading {
                    field: "buyable_ask",
                    side: Some(Side::Yes),
                    value: no.map(|n| scaled(100_000_000 - n)).transpose()?,
                },
                Reading {
                    field: "buyable_ask",
                    side: Some(Side::No),
                    value: yes.map(|n| scaled(100_000_000 - n)).transpose()?,
                },
            ];
            return emit(Event::Prices(Prices {
                stream: Stream::Book,
                market: Some(ticker.into()),
                readings,
                identity: format!("{}:{}", m.sid.unwrap(), m.seq.unwrap()),
                time: d.ts_ms.map(|t| t.to_string()),
                initialize: false,
                details: Some(Details::Book {
                    sending_ts_ms: m.sending_ts_ms,
                    clock: d.clock,
                    sid: m.sid.unwrap(),
                    sequence: m.seq.unwrap(),
                    quantities: [yes_qty, no_qty, no_qty, yes_qty],
                }),
            }));
        }
        let p: Payload<'_> = decode(m.msg.ok_or(Failure::Protocol)?.get().as_bytes())?;
        match m.kind {
            "orderbook_snapshot" => {
                let ticker = p.market_ticker.ok_or(Failure::Protocol)?;
                identity(ticker)?;
                if !tickers.iter().any(|t| t == ticker) {
                    return Ok(());
                }
                if !self.books.contains_key(ticker) && self.books.len() == 2 {
                    return Err(Failure::Capacity);
                }
                let charge = self.memory.reserve(BOOK_BYTES)?;
                let yes = p
                    .yes_dollars_fp
                    .map(levels)
                    .transpose()?
                    .unwrap_or_default();
                let no = p.no_dollars_fp.map(levels).transpose()?.unwrap_or_default();
                self.books.insert(
                    ticker.into(),
                    Book {
                        yes,
                        no,
                        _charge: charge,
                    },
                );
                let book = self.books.get(ticker).unwrap();
                let yes = book.yes.last_key_value().map(|(&p, _)| p);
                let no = book.no.last_key_value().map(|(&p, _)| p);
                let yes_qty = book
                    .yes
                    .last_key_value()
                    .map(|(_, &q)| scaled(q))
                    .transpose()?;
                let no_qty = book
                    .no
                    .last_key_value()
                    .map(|(_, &q)| scaled(q))
                    .transpose()?;
                let readings = vec![
                    Reading {
                        field: "bid",
                        side: Some(Side::Yes),
                        value: yes.map(scaled).transpose()?,
                    },
                    Reading {
                        field: "bid",
                        side: Some(Side::No),
                        value: no.map(scaled).transpose()?,
                    },
                    Reading {
                        field: "buyable_ask",
                        side: Some(Side::Yes),
                        value: no.map(|n| scaled(100_000_000 - n)).transpose()?,
                    },
                    Reading {
                        field: "buyable_ask",
                        side: Some(Side::No),
                        value: yes.map(|n| scaled(100_000_000 - n)).transpose()?,
                    },
                ];
                emit(Event::Prices(Prices {
                    stream: Stream::Book,
                    market: Some(ticker.into()),
                    readings,
                    identity: format!("{}:{}", m.sid.unwrap(), m.seq.unwrap()),
                    time: p.ts_ms.map(|t| t.to_string()),
                    initialize: true,
                    details: Some(Details::Book {
                        sending_ts_ms: m.sending_ts_ms,
                        clock: p.clock,
                        sid: m.sid.unwrap(),
                        sequence: m.seq.unwrap(),
                        quantities: [yes_qty, no_qty, no_qty, yes_qty],
                    }),
                }))
            }
            "trade" => {
                let ticker = p.market_ticker.ok_or(Failure::Protocol)?;
                if !tickers.iter().any(|t| t == ticker) {
                    return Ok(());
                }
                if p.taker_side.is_some_and(|s| !matches!(s, "yes" | "no")) {
                    return Err(Failure::Protocol);
                }
                if let Some(q) = p.count_fp {
                    quantity_text(q)?;
                }
                let id = p.trade_id.ok_or(Failure::Protocol)?;
                identity(id)?;
                let yes = cents(p.yes_price_dollars.ok_or(Failure::Protocol)?)?;
                let no = cents(p.no_price_dollars.ok_or(Failure::Protocol)?)?;
                let ledger = self.trades.entry(ticker.into()).or_default();
                if let Some((y, n, _)) = ledger.seen.get(id) {
                    return if *y == yes.millionths() && *n == no.millionths() {
                        Ok(())
                    } else {
                        Err(Failure::Protocol)
                    };
                }
                let initial = !ledger.initialized;
                if ledger.seen.len() >= MAX_MARKET_TRADES
                    && let Some(oldest) = ledger.order.pop_front()
                {
                    ledger.seen.remove(&oldest);
                }
                // First permit covers the root; later permits cover min-five-key node growth.
                let charge = self
                    .memory
                    .reserve(id.len() + if initial { 2048 } else { 256 })?;
                ledger.initialized = true;
                ledger.order.push_back(id.into());
                ledger
                    .seen
                    .insert(id.into(), (yes.millionths(), no.millionths(), charge));
                emit(Event::Prices(Prices {
                    stream: Stream::Trades,
                    market: Some(ticker.into()),
                    readings: vec![
                        Reading {
                            field: "last_trade",
                            side: Some(Side::Yes),
                            value: Some(yes),
                        },
                        Reading {
                            field: "last_trade",
                            side: Some(Side::No),
                            value: Some(no),
                        },
                    ],
                    identity: id.into(),
                    time: p.ts_ms.map(|t| t.to_string()),
                    initialize: initial,
                    details: Some(Details::Trade {
                        sid: m.sid,
                        sending_ts_ms: m.sending_ts_ms,
                        quantity: p.count_fp.map(quantity_text).transpose()?,
                        direction: p.taker_side.map(str::to_owned),
                        role: "taker",
                        sequence: m.seq,
                        block: p.is_block_trade,
                    }),
                }))
            }
            "cfbenchmarks_value" => {
                if p.index_id != Some(self.index_id) {
                    return Err(Failure::Protocol);
                }
                let raw = p.data.ok_or(Failure::Protocol)?;
                let text: String =
                    serde_json::from_str(raw.get()).map_err(|_| Failure::Protocol)?;
                let tick: Index<'_> = decode(text.as_bytes())?;
                if tick.id != self.index_id {
                    return Err(Failure::Protocol);
                }
                let value = usd(tick.value)?;
                if self.index_available != Some(true) {
                    return emit(Event::Heartbeat);
                }
                if let Some(initialize) = self.index.accept(tick.time, value, false)? {
                    emit(Event::Prices(Prices {
                        stream: Stream::Brti,
                        market: None,
                        readings: vec![Reading {
                            field: "index_value",
                            side: None,
                            value: Some(value),
                        }],
                        identity: tick.time.to_string(),
                        time: Some(tick.time.to_string()),
                        initialize,
                        details: Some(Details::Brti {
                            sid: m.sid.unwrap(),
                            sequence: m.seq.unwrap(),
                            received_at: p.received_at,
                            sending_ts_ms: m.sending_ts_ms,
                            trailing: average(p.avg_60s_data)?,
                            final_minute: average(p.last_60s_windowed_average_15min)?,
                        }),
                    }))?
                }
                Ok(())
            }
            "market_lifecycle_v2" => {
                if p.market_ticker
                    .is_some_and(|ticker| tickers.iter().any(|t| t == ticker))
                {
                    self.books.clear();
                    emit(Event::MetadataChanged)
                } else {
                    emit(Event::Heartbeat)
                }
            }
            _ => Err(Failure::Protocol),
        }
    }
}
fn levels(raw: &RawValue) -> Result<BTreeMap<i128, i128>, Failure> {
    let rows: List<(&RawValue, &RawValue)> = decode(raw.get().as_bytes())?;
    let mut map = BTreeMap::new();
    for (p, q) in rows.0 {
        let price = cents(p)?.millionths();
        let quantity = number(q)?.millionths();
        if quantity <= 0 || map.insert(price, quantity).is_some() {
            return Err(Failure::Protocol);
        }
    }
    Ok(map)
}
#[cfg(test)]
mod tests {
    use super::*;
    use metten_engine::strategy::MarketSeries;
    #[test]
    fn retired_subscription_identity_is_bounded_and_released_by_completion() {
        for channel in ["orderbook_delta", "cfbenchmarks_value"] {
            let mut adapter = Kalshi::new(Memory::default(), <&MarketSeries>::default().asset);
            let stream = if channel == "orderbook_delta" {
                Stream::Book
            } else {
                Stream::Brti
            };
            for sid in 1..=5 {
                let ack = format!(
                    r#"{{"type":"subscribed","msg":{{"sid":{sid},"channel":"{channel}"}}}}"#
                );
                adapter.decode(ack.as_bytes(), &[], |_| Ok(())).unwrap();
                let result = adapter.retire(stream);
                assert_eq!(
                    result,
                    if sid == 5 {
                        Err(Failure::Capacity)
                    } else {
                        Ok(())
                    }
                );
            }
            adapter
                .decode(
                    br#"{"type":"unsubscribed","id":1,"sid":1,"seq":1}"#,
                    &[],
                    |_| Ok(()),
                )
                .unwrap();
            adapter.retire(stream).unwrap();
            assert_eq!(adapter.retired.len(), 4);
            adapter.reconnect();
            assert!(adapter.retired.is_empty());
        }
    }

    #[test]
    fn global_lifecycle_variants_validate_and_share_one_sequence() {
        let mut adapter = Kalshi::new(Memory::default(), <&MarketSeries>::default().asset);
        adapter
            .decode(
                br#"{"type":"subscribed","msg":{"sid":1,"channel":"market_lifecycle_v2"}}"#,
                &[],
                |_| Ok(()),
            )
            .unwrap();
        for bytes in [
            br#"{"type":"event_lifecycle","sid":1,"seq":1,"msg":{"event_ticker":"OTHER-EVENT","exchange_index":0,"title":"Created \"quoted\"","subtitle":"Details","collateral_return_type":"MECNET","series_ticker":"OTHER"}}"#.as_slice(),
            br#"{"type":"event_fee_update","sid":1,"seq":2,"msg":{"event_ticker":"OTHER-EVENT","fee_type_override":null,"fee_multiplier_override":null}}"#,
            br#"{"type":"milestone_updated","sid":1,"seq":3,"msg":{"milestone_id":"other-milestone","last_updated_ts_us":1796140552100001,"milestone":{}}}"#,
            // Added by Kalshi on 10 December 2026; unrecognised, it ended the feed (issue #99).
            br#"{"type":"event_finalized","sid":1,"seq":4,"msg":{"event_ticker":"OTHER-EVENT","finalized_ts":1797089570},"sending_ts_ms":1797089570387}"#,
        ] {
            let mut heartbeat = false;
            adapter.decode(bytes, &[], |event| {heartbeat=matches!(event, Event::Heartbeat); Ok(())}).unwrap();
            assert!(heartbeat);
        }
        assert_eq!(
            adapter.stream(
                &Kalshi::message(br#"{"type":"milestone_updated","sid":1,"seq":3}"#).unwrap(),
                &[false; 6]
            ),
            Ok(Some(Stream::Metadata))
        );
        assert_eq!(
            adapter.decode(
                br#"{"type":"milestone_updated","sid":1,"seq":5,"msg":["other-milestone",1796140552100001,{}]}"#,
                &[],
                |_| Ok(())
            ),
            Err(Failure::Protocol)
        );
        let mut changed = false;
        adapter.decode(br#"{"type":"market_lifecycle_v2","sid":1,"seq":6,"msg":{"market_ticker":"KXBTC15M-M","event_type":"close_date_updated","close_ts":1796140800}}"#, &["KXBTC15M-M".into()], |event| {changed=matches!(event,Event::MetadataChanged);Ok(())}).unwrap();
        assert!(changed);
        for payload in [
            r#"{"event_ticker":"OTHER-EVENT"}"#,
            r#"{"event_ticker":"OTHER-EVENT","fee_type_override":"invented","fee_multiplier_override":1}"#,
            r#"{"event_ticker":"OTHER-EVENT","fee_type_override":null,"fee_multiplier_override":"1"}"#,
        ] {
            let mut adapter = Kalshi::new(Memory::default(), <&MarketSeries>::default().asset);
            adapter
                .decode(
                    br#"{"type":"subscribed","msg":{"sid":1,"channel":"market_lifecycle_v2"}}"#,
                    &[],
                    |_| Ok(()),
                )
                .unwrap();
            let bytes = format!(r#"{{"type":"event_fee_update","sid":1,"seq":1,"msg":{payload}}}"#);
            assert!(adapter.decode(bytes.as_bytes(), &[], |_| Ok(())).is_err());
        }
    }
    #[test]
    fn omitted_snapshot_sides_replace_old_liquidity_without_zero_prices() {
        let mut adapter = Kalshi::new(Memory::default(), <&MarketSeries>::default().asset);
        let tickers = ["KXBTC15M-M".into()];
        adapter
            .decode(
                br#"{"type":"subscribed","msg":{"sid":1,"channel":"orderbook_delta"}}"#,
                &tickers,
                |_| Ok(()),
            )
            .unwrap();
        for (index, (sides, expected)) in [
            (
                r#", "yes_dollars_fp":[["0.36","2"]],"no_dollars_fp":[["0.64","3"]]"#,
                [true, true, true, true],
            ),
            (
                r#", "yes_dollars_fp":[["0.36","2"]]"#,
                [true, false, false, true],
            ),
            (
                r#", "no_dollars_fp":[["0.64","3"]]"#,
                [false, true, true, false],
            ),
            ("", [false, false, false, false]),
        ]
        .into_iter()
        .enumerate()
        {
            let seq = index + 1;
            let bytes = format!(
                r#"{{"type":"orderbook_snapshot","sid":1,"seq":{seq},"msg":{{"market_ticker":"KXBTC15M-M"{sides}}}}}"#
            );
            let mut actual = Vec::new();
            adapter
                .decode(bytes.as_bytes(), &tickers, |event| {
                    if let Event::Prices(p) = event {
                        actual = p.readings.iter().map(|r| r.value.is_some()).collect();
                    }
                    Ok(())
                })
                .unwrap();
            assert_eq!(actual, expected);
        }
    }
    #[test]
    fn books_are_replaced_and_shared_gap_discards_both() {
        let memory = Memory::default();
        let mut p = Kalshi::new(memory.clone(), <&MarketSeries>::default().asset);
        let tickers = vec!["KXBTC15M-M".into(), "KXBTC15M-N".into()];
        let mut asks = vec![];
        p.decode(
            br#"{"type":"subscribed","msg":{"sid":1,"channel":"orderbook_delta"}}"#,
            &tickers,
            |_| Ok(()),
        )
        .unwrap();
        for (seq, ticker) in [(1, "KXBTC15M-M"), (2, "KXBTC15M-N")] {
            let bytes = format!(
                r#"{{"type":"orderbook_snapshot","sid":1,"seq":{seq},"msg":{{"market_ticker":"{ticker}","yes_dollars_fp":[["0.36","2"]],"no_dollars_fp":[["0.64","3"]]}}}}"#
            );
            p.decode(bytes.as_bytes(), &tickers, |e| {
                if let Event::Prices(p) = e {
                    asks.push(p.readings[2].value.unwrap().millionths())
                }
                Ok(())
            })
            .unwrap();
        }
        assert_eq!(asks, vec![36_000_000; 2]);
        let mut gap = false;
        p.decode(br#"{"type":"orderbook_delta","sid":1,"seq":4,"msg":{"market_ticker":"KXBTC15M-M","side":"yes","price_dollars":"0.36","delta_fp":"1"}}"#,&tickers,|event|{gap=matches!(event,Event::Gap(Stream::Book,1));Ok(())}).unwrap();
        assert!(gap);
        assert!(p.books.is_empty());
        assert_eq!(memory.used(), 0);
    }
    #[test]
    fn exact_book_capacity_replacement_overlap_and_refusal_preserve_reservations() {
        let memory = Memory::default();
        let mut p = Kalshi::new(memory.clone(), <&MarketSeries>::default().asset);
        let tickers = vec!["KXBTC15M-M".into()];
        p.decode(
            br#"{"type":"subscribed","msg":{"sid":1,"channel":"orderbook_delta"}}"#,
            &tickers,
            |_| Ok(()),
        )
        .unwrap();
        let rows: Vec<_> = (0..8192).map(|i| format!(r#"["0.{i:06}","1"]"#)).collect();
        let input = format!(
            r#"{{"type":"orderbook_snapshot","sid":1,"seq":1,"msg":{{"market_ticker":"KXBTC15M-M","yes_dollars_fp":[{}],"no_dollars_fp":[]}}}}"#,
            rows.join(",")
        );
        p.decode(input.as_bytes(), &tickers, |_| Ok(())).unwrap();
        assert_eq!(p.books["KXBTC15M-M"].yes.len(), 8192);
        assert_eq!(memory.used(), BOOK_BYTES);
        let held = memory
            .reserve(super::super::memory::ADAPTER_BYTES - 2 * BOOK_BYTES + 1)
            .unwrap();
        let replacement = input.replace("\"seq\":1", "\"seq\":2");
        assert_eq!(
            p.decode(replacement.as_bytes(), &tickers, |_| Ok(())),
            Err(Failure::Capacity)
        );
        assert_eq!(p.books["KXBTC15M-M"].yes.len(), 8192);
        drop(held);
        p.reconnect();
        assert_eq!(memory.used(), 0);
        let too_many = format!("[{},[\"0.9\",\"1\"]]", rows.join(","));
        assert!(matches!(
            levels(decode::<&RawValue>(too_many.as_bytes()).unwrap()),
            Err(Failure::Capacity)
        ));
        const { assert!(3 * BOOK_BYTES < 8 * super::super::MAX_BYTES) };
    }
    #[test]
    fn brti_absence_is_not_denial_and_raw_tick_stays_separate_from_averages() {
        let mut p = Kalshi::new(Memory::default(), <&MarketSeries>::default().asset);
        p.decode(
            br#"{"type":"subscribed","msg":{"sid":3,"channel":"cfbenchmarks_value"}}"#,
            &[],
            |_| Ok(()),
        )
        .unwrap();
        let mut absent = false;
        p.decode(
            br#"{"type":"cfbenchmarks_value_indexlist","sid":3,"seq":1,"msg":{"index_ids":[]}}"#,
            &[],
            |e| {
                absent = matches!(e, Event::Absent(Stream::Brti));
                Ok(())
            },
        )
        .unwrap();
        assert!(absent);
        p.decode(br#"{"type":"cfbenchmarks_value_indexlist","sid":3,"seq":2,"msg":{"index_ids":["BRTI"]}}"#,&[],|_|Ok(())).unwrap();
        let mut raw = None;
        p.decode(br#"{"type":"cfbenchmarks_value","sid":3,"seq":3,"msg":{"index_id":"BRTI","data":"{\"id\":\"BRTI\",\"time\":1,\"value\":\"68000.12\"}","avg_60s_data":{"value":"69000.12345678","window_size":14}}}"#,&[],|e|{if let Event::Prices(p)=e {raw=p.readings[0].value;assert!(matches!(p.details,Some(Details::Brti {trailing:Some(Average{count:14,..}),..})));}Ok(())}).unwrap();
        assert_eq!(raw.unwrap().millionths(), 68000120000);
    }

    #[test]
    fn unknown_informational_metadata_messages_keep_feed_alive_while_other_streams_fail_closed() {
        let mut adapter = Kalshi::new(Memory::default(), <&MarketSeries>::default().asset);
        adapter
            .decode(
                br#"{"type":"subscribed","msg":{"sid":1,"channel":"market_lifecycle_v2"}}"#,
                &[],
                |_| Ok(()),
            )
            .unwrap();
        adapter
            .decode(
                br#"{"type":"subscribed","msg":{"sid":2,"channel":"orderbook_delta"}}"#,
                &["KXBTC15M-M".into()],
                |_| Ok(()),
            )
            .unwrap();
        // Unknown informational frame on active metadata subscription keeps sequence and emits Heartbeat.
        assert_eq!(
            adapter.stream(
                &Kalshi::message(
                br#"{"type":"event_future_notice","sid":1,"seq":1,"msg":{"event_ticker":"E1"}}"#)
                .unwrap(),
                &[false; 6]
            ),
            Ok(Some(Stream::Metadata))
        );
        let mut heartbeat = false;
        adapter
            .decode(
                br#"{"type":"event_future_notice","sid":1,"seq":1,"msg":{"event_ticker":"E1"}}"#,
                &["KXBTC15M-M".into()],
                |event| {
                    heartbeat = matches!(event, Event::Heartbeat);
                    Ok(())
                },
            )
            .unwrap();
        assert!(heartbeat);
        // Subsequent lifecycle message keeps sequence continuity.
        let mut changed = false;
        adapter
            .decode(
                br#"{"type":"market_lifecycle_v2","sid":1,"seq":2,"msg":{"market_ticker":"KXBTC15M-M","event_type":"close_date_updated","close_ts":1796140800}}"#,
                &["KXBTC15M-M".into()],
                |event| {
                    changed = matches!(event, Event::MetadataChanged);
                    Ok(())
                },
            )
            .unwrap();
        assert!(changed);
        // A sequence gap on an unknown metadata message still produces Event::Gap.
        let mut gap = false;
        adapter
            .decode(
                br#"{"type":"event_future_notice","sid":1,"seq":4,"msg":{"event_ticker":"E1"}}"#,
                &[],
                |event| {
                    gap = matches!(event, Event::Gap(Stream::Metadata, 1));
                    Ok(())
                },
            )
            .unwrap();
        assert!(gap);
        // Non-object msg on unknown metadata frame still fails closed.
        assert_eq!(
            adapter.decode(
                br#"{"type":"event_future_notice","sid":1,"seq":5,"msg":["not-object"]}"#,
                &[],
                |_| Ok(())
            ),
            Err(Failure::Protocol)
        );
        // Unknown frame on Book stream still fails closed.
        assert_eq!(
            adapter.decode(
                br#"{"type":"book_future_notice","sid":2,"seq":1,"msg":{"market_ticker":"KXBTC15M-M"}}"#,
                &["KXBTC15M-M".into()],
                |_| Ok(())
            ),
            Err(Failure::Protocol)
        );
    }

    #[test]
    fn trade_ledger_evicts_oldest_entries_to_keep_memory_bounded() {
        let memory = Memory::default();
        let mut adapter = Kalshi::new(memory.clone(), <&MarketSeries>::default().asset);
        let tickers = vec!["KXBTC15M-M".into()];
        adapter
            .decode(
                br#"{"type":"subscribed","msg":{"sid":4,"channel":"trade"}}"#,
                &tickers,
                |_| Ok(()),
            )
            .unwrap();
        let mut init_count = 0usize;
        for i in 1..=(MAX_MARKET_TRADES + 500) {
            let frame = format!(
                r#"{{"type":"trade","sid":4,"seq":{i},"msg":{{"market_ticker":"KXBTC15M-M","trade_id":"t-{i}","yes_price_dollars":"0.51","no_price_dollars":"0.49","ts_ms":{i}}}}}"#
            );
            adapter
                .decode(frame.as_bytes(), &tickers, |event| {
                    if let Event::Prices(p) = event
                        && p.initialize
                    {
                        init_count += 1;
                    }
                    Ok(())
                })
                .unwrap();
        }
        assert_eq!(init_count, 1);
        assert_eq!(adapter.trades["KXBTC15M-M"].seen.len(), MAX_MARKET_TRADES);
        assert!(
            memory.used() < 2 * 1024 * 1024,
            "trade ledger used {} bytes",
            memory.used()
        );
        // Conflicting replay of a recent trade still fails closed.
        let conflict = format!(
            r#"{{"type":"trade","sid":4,"seq":{},"msg":{{"market_ticker":"KXBTC15M-M","trade_id":"t-{}","yes_price_dollars":"0.52","no_price_dollars":"0.48","ts_ms":999999}}}}"#,
            MAX_MARKET_TRADES + 501,
            MAX_MARKET_TRADES + 500
        );
        assert_eq!(
            adapter.decode(conflict.as_bytes(), &tickers, |_| Ok(())),
            Err(Failure::Protocol)
        );
    }

    #[test]
    fn quiet_orderbook_delta_preserves_depth_and_detects_hidden_sequence_gap() {
        let mut adapter = Kalshi::new(Memory::default(), <&MarketSeries>::default().asset);
        let tickers = vec!["KXBTC15M-M".into()];
        adapter
            .decode(
                br#"{"type":"subscribed","msg":{"sid":1,"channel":"orderbook_delta"}}"#,
                &tickers,
                |_| Ok(()),
            )
            .unwrap();
        let mut saw_snapshot = false;
        adapter
            .decode(
                br#"{"type":"orderbook_snapshot","sid":1,"seq":1,"msg":{"market_ticker":"KXBTC15M-M","yes_dollars_fp":[["0.35","10"],["0.40","5"]],"no_dollars_fp":[["0.55","8"],["0.58","4"]]}}"#,
                &tickers,
                |event| {
                    saw_snapshot = matches!(event, Event::Prices(p) if p.initialize);
                    Ok(())
                },
            )
            .unwrap();
        assert!(saw_snapshot);

        // Quiet deltas below top-of-book emit QuietBook while updating deeper levels.
        let mut quiet_seqs = Vec::new();
        for (seq, side, price, delta) in [
            (2, "yes", "0.35", "7"),
            (3, "no", "0.55", "3"),
            (4, "yes", "0.30", "12"),
        ] {
            let msg = format!(
                r#"{{"type":"orderbook_delta","sid":1,"seq":{seq},"sending_ts_ms":1000,"msg":{{"market_ticker":"KXBTC15M-M","side":"{side}","price_dollars":"{price}","delta_fp":"{delta}","clock":{seq}}}}}"#
            );
            adapter
                .decode(msg.as_bytes(), &tickers, |event| {
                    match event {
                        Event::QuietBook(q) => {
                            assert_eq!(q.market, "KXBTC15M-M");
                            assert_eq!(q.yes.0.millionths(), 40_000_000);
                            assert_eq!(q.yes.1.millionths(), 5_000_000);
                            assert_eq!(q.no.0.millionths(), 58_000_000);
                            assert_eq!(q.no.1.millionths(), 4_000_000);
                            assert_eq!(q.clock, Some(seq));
                            quiet_seqs.push(q.sequence);
                        }
                        _ => panic!("expected QuietBook for below-top delta seq {seq}"),
                    }
                    Ok(())
                })
                .unwrap();
        }
        assert_eq!(quiet_seqs, vec![2, 3, 4]);

        // Removing the top yes bid exposes the updated 0.35 level with quantity 17 (10 + 7).
        let mut new_yes_bid = None;
        let mut new_yes_qty = None;
        adapter
            .decode(
                br#"{"type":"orderbook_delta","sid":1,"seq":5,"msg":{"market_ticker":"KXBTC15M-M","side":"yes","price_dollars":"0.40","delta_fp":"-5"}}"#,
                &tickers,
                |event| {
                    if let Event::Prices(p) = event {
                        new_yes_bid = p.readings[0].value.map(|v| v.millionths());
                        if let Some(Details::Book { quantities, .. }) = p.details {
                            new_yes_qty = quantities[0].map(|v| v.millionths());
                        }
                    } else {
                        panic!("expected Prices when top-of-book changed");
                    }
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(new_yes_bid, Some(35_000_000));
        assert_eq!(new_yes_qty, Some(17_000_000));

        // Invalid quiet delta (negative quantity) still fails closed.
        assert_eq!(
            adapter.decode(
                br#"{"type":"orderbook_delta","sid":1,"seq":6,"msg":{"market_ticker":"KXBTC15M-M","side":"yes","price_dollars":"0.30","delta_fp":"-99"}}"#,
                &tickers,
                |_| Ok(()),
            ),
            Err(Failure::Protocol)
        );

        // Missing sequence number hidden in a run of quiet deltas (seq 7 skipped -> seq 8) triggers Gap.
        let mut saw_gap = false;
        adapter
            .decode(
                br#"{"type":"orderbook_delta","sid":1,"seq":8,"msg":{"market_ticker":"KXBTC15M-M","side":"yes","price_dollars":"0.30","delta_fp":"1"}}"#,
                &tickers,
                |event| {
                    saw_gap = matches!(event, Event::Gap(Stream::Book, 1));
                    Ok(())
                },
            )
            .unwrap();
        assert!(
            saw_gap,
            "sequence gap inside quiet deltas must emit Event::Gap"
        );
    }

    #[test]
    fn malformed_fields_in_orderbook_delta_still_fail_closed() {
        let tickers = vec!["KXBTC15M-M".into()];
        let malformed = [
            r#"{"type":"orderbook_delta","sid":1,"seq":2,"msg":{"market_ticker":"KXBTC15M-M","side":"yes","price_dollars":"0.35","delta_fp":"1","trade_id":7}}"#,
            r#"{"type":"orderbook_delta","sid":1,"seq":2,"msg":{"market_ticker":"KXBTC15M-M","side":"yes","price_dollars":"0.35","delta_fp":"1","is_block_trade":"no"}}"#,
            r#"{"type":"orderbook_delta","sid":1,"seq":2,"msg":{"market_ticker":"KXBTC15M-M","side":"yes","price_dollars":"0.35","delta_fp":"1","trade_id":"a","trade_id":"b"}}"#,
        ];
        for bad in malformed {
            let mut adapter = Kalshi::new(Memory::default(), <&MarketSeries>::default().asset);
            adapter
                .decode(
                    br#"{"type":"subscribed","msg":{"sid":1,"channel":"orderbook_delta"}}"#,
                    &tickers,
                    |_| Ok(()),
                )
                .unwrap();
            adapter
                .decode(
                    br#"{"type":"orderbook_snapshot","sid":1,"seq":1,"msg":{"market_ticker":"KXBTC15M-M","yes_dollars_fp":[["0.35","10"],["0.40","5"]],"no_dollars_fp":[["0.55","8"],["0.58","4"]]}}"#,
                    &tickers,
                    |_| Ok(()),
                )
                .unwrap();
            assert_eq!(
                adapter.decode(bad.as_bytes(), &tickers, |_| Ok(())),
                Err(Failure::Protocol),
                "malformed orderbook_delta must fail closed: {bad}"
            );
        }
    }
}
