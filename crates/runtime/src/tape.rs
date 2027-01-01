//! Compact observed tapes: how a recording's frames are stored.
//!
//! A segment is gzip-compressed JSON lines. A *key line* is one complete frame
//! (`RecordedFrame` version 1 or 2, as in the older uncompressed tapes). A version 3 *delta line*
//! holds only what the last frame of its series did not already say. Each segment starts with key
//! lines, so it reads without any other.

use crate::{
    paper::{Frame, FrameValue},
    replay::{RecordedFrame, WireMarket, WireMetadata, WireResult, is_false, parse_decimal_opt},
};
use flate2::{Crc, read::MultiGzDecoder};
use metten_engine::{
    sources::Stream,
    strategy::{Decimal, MarketSeries},
};
use serde::{Deserialize, Serialize};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    fs::{self, File},
    io::{BufRead, BufReader, ErrorKind, Read, Take},
    path::PathBuf,
    rc::Rc,
    sync::{Arc, OnceLock},
};

const DELTA_PREFIX: &[u8] = b"{\"v\":3,";
/// The longest line read, so a corrupt or hostile compressed file cannot fill memory.
const MAX_LINE_BYTES: u64 = 16 * 1024 * 1024;
/// The most values one line gives, and the most its shapes list: a short line can repeat them.
const MAX_VALUES: usize = 100_000;

fn is_book(field: &str) -> bool {
    matches!(field, "bid" | "buyable_ask")
}
fn recorded_identity(v: &FrameValue) -> &str {
    if is_book(v.field) { "" } else { &v.identity }
}
fn same_key(a: &FrameValue, b: &FrameValue) -> bool {
    a.source == b.source && a.field == b.field && a.side == b.side && a.market == b.market
}
fn same_value_recorded(known: &FrameValue, raw: &FrameValue) -> bool {
    known.value == raw.value
        && known.quantity == raw.quantity
        && known.identity.as_ref() == recorded_identity(raw)
}
fn seeds(frame: &Frame) -> impl Iterator<Item = &FrameValue> {
    frame.seeds.iter().flat_map(|(_, _, values)| values)
}
/// The latest confirmation per stream, oldest streams first.
fn latest(confirmations: &[(i64, usize)]) -> [Option<i64>; 6] {
    let mut latest = [None; 6];
    for &(utc, stream) in confirmations {
        latest[stream] = latest[stream].max(Some(utc));
    }
    latest
}
fn listed(latest: [Option<i64>; 6]) -> Vec<(i64, usize)> {
    (0..6).filter_map(|s| Some((latest[s]?, s))).collect()
}

/// Per value of the change, in order: price, quantity and identity. `None` is as predicted, and an
/// empty price or quantity is missing.
type Cells = Vec<Option<String>>;

/// A frame as what changed since the last line of its series. Times are ms before `now_utc`.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Delta {
    v: u8,
    /// The series, when it is not the one of the line before.
    #[serde(skip_serializing_if = "Option::is_none")]
    s: Option<String>,
    /// `now_utc` after the line before it, of any series.
    n: i64,
    /// `read_utc` after `now_utc`, when that changed.
    #[serde(skip_serializing_if = "Option::is_none")]
    r: Option<i64>,
    /// New change shapes: a stream, then its values by their number in the series' value list.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    k: Vec<(usize, Vec<usize>)>,
    /// Changes: time, shape and cells.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    c: Vec<(i64, usize, Cells)>,
    /// Latest confirmation by stream, where the changes and the last line do not give it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    h: Vec<(usize, Option<i64>)>,
    /// The confirmations in full, when they are not just the latest of each stream.
    #[serde(skip_serializing_if = "Option::is_none")]
    q: Option<Vec<(i64, usize)>>,
    /// `heard_utc` by stream, where it is not the latest confirmation.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    y: Vec<(usize, Option<i64>)>,
    /// Values that joined or left the seeds unchanged.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    g: Vec<usize>,
    /// Seeds with a value no change gave.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    a: Vec<(usize, Option<String>, Option<String>, String)>,
    /// The order of the seeds, when it is not by last change.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    o: Vec<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    open: Option<[bool; 4]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    epochs: Option<[u64; 6]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lost: Option<[bool; 6]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    markets: Option<Vec<WireMarket>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    metadata: Vec<WireMetadata>,
    #[serde(skip_serializing_if = "Option::is_none")]
    results: Option<Vec<WireResult>>,
    /// The result reader's flag flipped.
    #[serde(skip_serializing_if = "is_false")]
    rotated: bool,
}

/// One value a series has shown since its key line.
#[derive(Clone)]
struct Known {
    stream: usize,
    value: FrameValue,
    /// For an ask, the opposite side's bid: the same resting orders, seen from the other side.
    mirror: Option<usize>,
    seeded: bool,
}
impl Known {
    fn shown(&self) -> bool {
        self.seeded && self.value.value.is_some()
    }
}
fn move_last(order: &mut Vec<usize>, index: usize) {
    order.retain(|&i| i != index);
    order.push(index);
}
fn expected(values: &[Known], index: usize) -> (Option<Decimal>, Option<Decimal>) {
    match values[index].mirror {
        Some(bid) => {
            let bid = &values[bid].value;
            (bid.value.and_then(complement), bid.quantity)
        }
        None => (values[index].value.value, values[index].value.quantity),
    }
}
/// 100 cents minus a price in cents.
fn complement(price: Decimal) -> Option<Decimal> {
    let left = u64::try_from(100_000_000 - price.millionths()).ok()?;
    Decimal::from_millionths(left.into())
}

/// What the lines read so far say about one series.
#[derive(Clone)]
struct SeriesState {
    /// The last frame, without its changes, metadata and losses.
    frame: Frame,
    values: Vec<Known>,
    /// The values as the source owner lists them: the last to change comes last.
    order: Vec<usize>,
    shapes: Vec<(usize, Vec<usize>)>,
    heard: [Option<i64>; 6],
}

/// Reads the lines of one segment in order. After a line it cannot read, it refuses delta lines
/// until each series has a new key line, rather than build on the wrong state.
#[derive(Clone, Default)]
pub(crate) struct Decoder {
    now_utc: i64,
    ticker: &'static str,
    series: BTreeMap<&'static str, SeriesState>,
}

impl Decoder {
    fn read(&mut self, line: &[u8]) -> Result<Frame, String> {
        let result = if line.starts_with(DELTA_PREFIX) {
            serde_json::from_slice(line)
                .map_err(|e| e.to_string())
                .and_then(|delta| self.apply(delta))
        } else {
            serde_json::from_slice::<RecordedFrame>(line)
                .map_err(|e| e.to_string())
                .and_then(RecordedFrame::into_frame)
                .inspect(|frame| self.load(frame))
        };
        if result.is_err() {
            self.series.clear();
        }
        result
    }

    fn load(&mut self, frame: &Frame) {
        let mut values: Vec<Known> = vec![];
        for (seeded, (_, stream, list)) in
            (frame.seeds.iter().map(|s| (true, s))).chain(frame.changes.iter().map(|c| (false, c)))
        {
            for value in list {
                let mut stored = value.clone();
                if is_book(stored.field) {
                    stored.identity = Default::default();
                }
                match values.iter_mut().find(|k| same_key(&k.value, &stored)) {
                    Some(known) if !known.seeded => known.value = stored,
                    Some(_) => {}
                    None => values.push(Known {
                        stream: *stream,
                        value: stored,
                        mirror: None,
                        seeded,
                    }),
                }
            }
        }
        for index in 0..values.len() {
            let ask = values[index].value.clone();
            if ask.field == "buyable_ask" {
                values[index].mirror = values.iter().position(|k| {
                    let bid = &k.value;
                    bid.field == "bid"
                        && bid.source == ask.source
                        && bid.market == ask.market
                        && bid.side.is_some()
                        && ask.side.is_some()
                        && bid.side != ask.side
                });
            }
        }
        self.now_utc = frame.now_utc;
        self.ticker = frame.series.ticker;
        self.series.insert(
            self.ticker,
            SeriesState {
                frame: frame.clone_state_snapshot(),
                order: (0..values.len()).collect(),
                values,
                shapes: vec![],
                heard: latest(&frame.confirmations),
            },
        );
    }

    fn apply(&mut self, delta: Delta) -> Result<Frame, String> {
        let bad = |what: &str| format!("invalid {what} in a recorded delta");
        let ticker = match &delta.s {
            Some(name) => {
                MarketSeries::find(name)
                    .ok_or_else(|| format!("unknown series '{name}'"))?
                    .ticker
            }
            None => self.ticker,
        };
        let known = (self.series.get_mut(ticker)).ok_or("a recorded delta without its key line")?;
        let now = self.now_utc.saturating_add(delta.n);
        let ago = |ms: i64| now.saturating_sub(ms);
        let read = known.frame.read_utc.saturating_sub(known.frame.now_utc);
        known.frame.now_utc = now;
        known.frame.read_utc = now.saturating_add(delta.r.unwrap_or(read));
        self.now_utc = now;
        self.ticker = ticker;

        for (stream, shape) in delta.k {
            if stream >= 6 || shape.iter().any(|&i| i >= known.values.len()) {
                return Err(bad("shape"));
            }
            known.shapes.push((stream, shape));
        }
        let size = |shape: &Vec<usize>| shape.len() + 1;
        if known.shapes.iter().map(|(_, s)| size(s)).sum::<usize>() > MAX_VALUES {
            return Err(bad("number of shapes"));
        }
        let mut given = 0;
        let mut changes = Vec::with_capacity(delta.c.len());
        for (age, shape, cells) in delta.c {
            let (stream, indexes) = known.shapes.get(shape).ok_or_else(|| bad("change"))?;
            given += size(indexes);
            if given > MAX_VALUES {
                return Err(bad("number of values"));
            }
            let mut cells = cells.into_iter();
            let mut values = Vec::with_capacity(indexes.len());
            for &index in indexes {
                let (value, quantity) = expected(&known.values, index);
                let mut number = |expected| match cells.next().flatten() {
                    None => Ok(expected),
                    Some(text) if text.is_empty() => Ok(None),
                    Some(text) => parse_decimal_opt(Some(&text)),
                };
                let (value, quantity) = (number(value)?, number(quantity)?);
                let entry = &mut known.values[index];
                entry.value.value = value;
                entry.value.quantity = quantity;
                if let Some(identity) = cells.next().flatten() {
                    entry.value.identity = identity.into();
                }
                entry.seeded = true;
                values.push(entry.value.clone());
                move_last(&mut known.order, index);
            }
            let utc = ago(age);
            // A Coinbase trade is not a confirmation; only its heartbeat is (decision 7).
            if *stream != Stream::Coinbase as usize {
                known.heard[*stream] = known.heard[*stream].max(Some(utc));
            }
            changes.push((utc, *stream, values));
        }

        for (stream, age) in delta.h {
            *known.heard.get_mut(stream).ok_or_else(|| bad("stream"))? = age.map(ago);
        }
        let confirmations = match delta.q {
            Some(list) => {
                if list.iter().any(|(_, stream)| *stream >= 6) {
                    return Err(bad("stream"));
                }
                let list: Vec<_> = list.into_iter().map(|(age, s)| (ago(age), s)).collect();
                known.heard = latest(&list);
                list
            }
            None => listed(known.heard),
        };
        known.frame.heard_utc = known.heard;
        for (stream, age) in delta.y {
            let heard = known.frame.heard_utc.get_mut(stream);
            *heard.ok_or_else(|| bad("stream"))? = age.map(ago);
        }

        for index in delta.g {
            let value = known.values.get_mut(index).ok_or_else(|| bad("seed"))?;
            value.seeded = !value.shown();
        }
        for (index, value, quantity, identity) in delta.a {
            let entry = known.values.get_mut(index).ok_or_else(|| bad("seed"))?;
            entry.value.value = parse_decimal_opt(value.as_deref())?;
            entry.value.quantity = parse_decimal_opt(quantity.as_deref())?;
            entry.value.identity = identity.into();
            entry.seeded = true;
        }
        for index in delta.o {
            if index >= known.values.len() {
                return Err(bad("seed"));
            }
            move_last(&mut known.order, index);
        }
        known.frame.seeds.clear();
        for entry in (known.order.iter().map(|&i| &known.values[i])).filter(|k| k.shown()) {
            let groups = &mut known.frame.seeds;
            match groups.iter_mut().find(|(_, s, _)| *s == entry.stream) {
                Some((_, _, values)) => values.push(entry.value.clone()),
                None => groups.push((now, entry.stream, vec![entry.value.clone()])),
            }
        }

        if let Some(open) = delta.open {
            known.frame.open = open;
        }
        if let Some(epochs) = delta.epochs {
            known.frame.epochs = epochs;
        }
        if let Some(markets) = delta.markets {
            known.frame.markets = (markets.into_iter())
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?;
        }
        if let Some(results) = delta.results {
            known.frame.results = (results.into_iter())
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?;
        }
        known.frame.rotated ^= delta.rotated;
        let metadata = (delta.metadata.into_iter())
            .map(|m| Ok((m.utc, m.market.try_into()?)))
            .collect::<Result<_, String>>()?;
        Ok(Frame {
            changes,
            confirmations,
            metadata,
            lost: delta.lost.unwrap_or_default(),
            ..known.frame.clone()
        })
    }

    /// Applies a deserialized `Delta` in-place and verifies every field against `frame` without
    /// cloning `known.frame` or building temporary `Vec<FrameValue>` copies. Used by `Encoder` to
    /// verify the actual serialized JSON bytes in release builds.
    fn apply_and_verify(&mut self, delta: Delta, frame: &Frame) -> Result<bool, String> {
        let bad = |what: &str| format!("invalid {what} in a recorded delta");
        let ticker = match &delta.s {
            Some(name) => {
                MarketSeries::find(name)
                    .ok_or_else(|| format!("unknown series '{name}'"))?
                    .ticker
            }
            None => self.ticker,
        };
        if ticker != frame.series.ticker {
            return Ok(false);
        }
        let known = (self.series.get_mut(ticker)).ok_or("a recorded delta without its key line")?;
        let now = self.now_utc.saturating_add(delta.n);
        if now != frame.now_utc {
            return Ok(false);
        }
        let ago = |ms: i64| now.saturating_sub(ms);
        let read = known.frame.read_utc.saturating_sub(known.frame.now_utc);
        known.frame.now_utc = now;
        known.frame.read_utc = now.saturating_add(delta.r.unwrap_or(read));
        if known.frame.read_utc != frame.read_utc {
            return Ok(false);
        }
        self.now_utc = now;
        self.ticker = ticker;

        for (stream, shape) in delta.k {
            if stream >= 6 || shape.iter().any(|&i| i >= known.values.len()) {
                return Err(bad("shape"));
            }
            known.shapes.push((stream, shape));
        }
        let size = |shape: &Vec<usize>| shape.len() + 1;
        if known.shapes.iter().map(|(_, s)| size(s)).sum::<usize>() > MAX_VALUES {
            return Err(bad("number of shapes"));
        }
        if delta.c.len() != frame.changes.len() {
            return Ok(false);
        }
        let mut given = 0;
        for ((age, shape, cells), (exp_utc, exp_stream, exp_values)) in
            delta.c.into_iter().zip(&frame.changes)
        {
            let (stream, indexes) = known.shapes.get(shape).ok_or_else(|| bad("change"))?;
            given += size(indexes);
            if given > MAX_VALUES {
                return Err(bad("number of values"));
            }
            let utc = ago(age);
            if utc != *exp_utc || *stream != *exp_stream || indexes.len() != exp_values.len() {
                return Ok(false);
            }
            let mut cells = cells.into_iter();
            for (&index, exp_val) in indexes.iter().zip(exp_values) {
                let (value, quantity) = expected(&known.values, index);
                let mut number = |expected| match cells.next().flatten() {
                    None => Ok(expected),
                    Some(text) if text.is_empty() => Ok(None),
                    Some(text) => parse_decimal_opt(Some(&text)),
                };
                let (value, quantity) = (number(value)?, number(quantity)?);
                let entry = &mut known.values[index];
                entry.value.value = value;
                entry.value.quantity = quantity;
                if let Some(identity) = cells.next().flatten() {
                    entry.value.identity = identity.into();
                }
                entry.seeded = true;
                if !same_key(&entry.value, exp_val) || !same_value_recorded(&entry.value, exp_val) {
                    return Ok(false);
                }
                move_last(&mut known.order, index);
            }
            if *stream != Stream::Coinbase as usize {
                known.heard[*stream] = known.heard[*stream].max(Some(utc));
            }
        }

        for (stream, age) in delta.h {
            *known.heard.get_mut(stream).ok_or_else(|| bad("stream"))? = age.map(ago);
        }
        match delta.q {
            Some(list) => {
                if list.iter().any(|(_, stream)| *stream >= 6) {
                    return Err(bad("stream"));
                }
                if list.len() != frame.confirmations.len() {
                    return Ok(false);
                }
                let mut new_heard = [None; 6];
                for ((age, s), &(exp_utc, exp_s)) in list.into_iter().zip(&frame.confirmations) {
                    let utc = ago(age);
                    if utc != exp_utc || s != exp_s {
                        return Ok(false);
                    }
                    new_heard[s] = new_heard[s].max(Some(utc));
                }
                known.heard = new_heard;
            }
            None => {
                let mut ci = 0;
                for (s, h) in known.heard.iter().enumerate() {
                    if let Some(utc) = *h {
                        if frame.confirmations.get(ci) != Some(&(utc, s)) {
                            return Ok(false);
                        }
                        ci += 1;
                    }
                }
                if ci != frame.confirmations.len() {
                    return Ok(false);
                }
            }
        }
        known.frame.heard_utc = known.heard;
        for (stream, age) in delta.y {
            let heard = known.frame.heard_utc.get_mut(stream);
            *heard.ok_or_else(|| bad("stream"))? = age.map(ago);
        }
        if known.frame.heard_utc != frame.heard_utc {
            return Ok(false);
        }

        for index in delta.g {
            let value = known.values.get_mut(index).ok_or_else(|| bad("seed"))?;
            value.seeded = !value.shown();
        }
        for (index, value, quantity, identity) in delta.a {
            let entry = known.values.get_mut(index).ok_or_else(|| bad("seed"))?;
            entry.value.value = parse_decimal_opt(value.as_deref())?;
            entry.value.quantity = parse_decimal_opt(quantity.as_deref())?;
            entry.value.identity = identity.into();
            entry.seeded = true;
        }
        for index in delta.o {
            if index >= known.values.len() {
                return Err(bad("seed"));
            }
            move_last(&mut known.order, index);
        }
        // Verify seeds grouped by stream in first-appearance order without cloning `FrameValue`s.
        let mut group_streams: [Option<usize>; 6] = [None; 6];
        let mut group_pos: [usize; 6] = [0; 6];
        let mut num_groups = 0usize;
        for &i in &known.order {
            let entry = &known.values[i];
            if !entry.shown() {
                continue;
            }
            let g = match group_streams[..num_groups]
                .iter()
                .position(|&s| s == Some(entry.stream))
            {
                Some(g) => g,
                None => {
                    if num_groups >= frame.seeds.len() {
                        return Ok(false);
                    }
                    let (exp_utc, exp_stream, _) = &frame.seeds[num_groups];
                    if *exp_utc != now || *exp_stream != entry.stream {
                        return Ok(false);
                    }
                    group_streams[num_groups] = Some(entry.stream);
                    num_groups += 1;
                    num_groups - 1
                }
            };
            let pos = group_pos[g];
            let Some(exp_val) = frame.seeds[g].2.get(pos) else {
                return Ok(false);
            };
            if !same_key(&entry.value, exp_val) || !same_value_recorded(&entry.value, exp_val) {
                return Ok(false);
            }
            group_pos[g] = pos + 1;
        }
        if num_groups != frame.seeds.len() {
            return Ok(false);
        }
        for g in 0..num_groups {
            if group_pos[g] != frame.seeds[g].2.len() {
                return Ok(false);
            }
        }

        if let Some(open) = delta.open {
            known.frame.open = open;
        }
        if known.frame.open != frame.open {
            return Ok(false);
        }
        if let Some(epochs) = delta.epochs {
            known.frame.epochs = epochs;
        }
        if known.frame.epochs != frame.epochs {
            return Ok(false);
        }
        if delta.lost.unwrap_or_default() != frame.lost {
            return Ok(false);
        }
        if let Some(markets) = delta.markets {
            known.frame.markets = (markets.into_iter())
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?;
        }
        if known.frame.markets != frame.markets {
            return Ok(false);
        }
        if let Some(results) = delta.results {
            known.frame.results = (results.into_iter())
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?;
        }
        if known.frame.results != frame.results {
            return Ok(false);
        }
        known.frame.rotated ^= delta.rotated;
        if known.frame.rotated != frame.rotated {
            return Ok(false);
        }
        if delta.metadata.len() != frame.metadata.len() {
            return Ok(false);
        }
        for (m, (exp_utc, exp_market)) in delta.metadata.into_iter().zip(&frame.metadata) {
            let market: crate::paper::FrameMarket = m.market.try_into()?;
            if m.utc != *exp_utc || market != *exp_market {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// `frame` as a delta on what this decoder has read, or `None` where a value is new.
    fn delta(&self, frame: &Frame) -> Option<Delta> {
        let known = self.series.get(frame.series.ticker)?;
        let last = &known.frame;
        let now = frame.now_utc;
        let mut delta = Delta {
            v: 3,
            s: (frame.series.ticker != self.ticker).then(|| frame.series.ticker.into()),
            n: now.saturating_sub(self.now_utc),
            open: (frame.open != last.open).then_some(frame.open),
            epochs: (frame.epochs != last.epochs).then_some(frame.epochs),
            lost: frame.lost.contains(&true).then_some(frame.lost),
            markets: (frame.markets != last.markets)
                .then(|| frame.markets.iter().map(Into::into).collect()),
            metadata: frame.metadata.iter().map(Into::into).collect(),
            results: (frame.results != last.results)
                .then(|| frame.results.iter().map(Into::into).collect()),
            rotated: frame.rotated != last.rotated,
            ..Default::default()
        };
        let read = frame.read_utc.saturating_sub(now);
        if read != last.read_utc.saturating_sub(last.now_utc) {
            delta.r = Some(read);
        }

        let mut owned_values: Option<Vec<Known>> = None;
        let mut order = known.order.clone();
        let mut heard = known.heard;
        if !frame.changes.is_empty() {
            let values = owned_values.insert(known.values.clone());
            for (utc, stream, list) in &frame.changes {
                let indexes = (list.iter())
                    .map(|v| values.iter().position(|k| same_key(&k.value, v)))
                    .collect::<Option<Vec<_>>>()?;
                let shape = (*stream, indexes);
                let number = known
                    .shapes
                    .iter()
                    .position(|s| *s == shape)
                    .or_else(|| {
                        delta
                            .k
                            .iter()
                            .position(|s| *s == shape)
                            .map(|i| known.shapes.len() + i)
                    })
                    .unwrap_or_else(|| {
                        let id = known.shapes.len() + delta.k.len();
                        delta.k.push(shape.clone());
                        id
                    });
                let mut cells: Cells = Vec::with_capacity(shape.1.len() * 3);
                for (&index, value) in shape.1.iter().zip(list) {
                    let (price, quantity) = expected(values, index);
                    let text = |new: Option<Decimal>, expected| {
                        (new != expected).then(|| new.map(|d| d.to_string()).unwrap_or_default())
                    };
                    cells.push(text(value.value, price));
                    cells.push(text(value.quantity, quantity));
                    let rec_id = recorded_identity(value);
                    let same = rec_id == values[index].value.identity.as_ref();
                    cells.push((!same).then(|| rec_id.to_owned()));
                    values[index].value.value = value.value;
                    values[index].value.quantity = value.quantity;
                    if !same {
                        values[index].value.identity = rec_id.into();
                    }
                    values[index].seeded = true;
                    move_last(&mut order, index);
                }
                while cells.last() == Some(&None) {
                    cells.pop();
                }
                delta.c.push((now.saturating_sub(*utc), number, cells));
                if *stream != Stream::Coinbase as usize {
                    heard[*stream] = heard[*stream].max(Some(*utc));
                }
            }
        }
        let values: &[Known] = owned_values.as_deref().unwrap_or(&known.values);

        let age = |utc: Option<i64>| utc.map(|utc| now.saturating_sub(utc));
        let confirmed = latest(&frame.confirmations);
        if frame.confirmations == listed(confirmed) {
            delta.h = (0..6)
                .filter(|&s| confirmed[s] != heard[s])
                .map(|s| (s, age(confirmed[s])))
                .collect();
        } else {
            let ages = frame.confirmations.iter();
            delta.q = Some(ages.map(|&(utc, s)| (now.saturating_sub(utc), s)).collect());
        }
        delta.y = (0..6)
            .filter(|&s| frame.heard_utc[s] != confirmed[s])
            .map(|s| (s, age(frame.heard_utc[s])))
            .collect();

        let listed = seeds(frame)
            .map(|v| values.iter().position(|k| same_key(&k.value, v)))
            .collect::<Option<Vec<_>>>()?;
        // Seeds are grouped by stream, in the order each stream first appears.
        order.retain(|index| listed.contains(index));
        let first = |&i: &usize| {
            order
                .iter()
                .position(|&o| values[o].stream == values[i].stream)
        };
        let mut grouped = order.clone();
        grouped.sort_by_key(first);
        if grouped != listed {
            delta.o = listed;
        }
        for (index, entry) in values.iter().enumerate() {
            match seeds(frame).find(|v| same_key(&entry.value, v)) {
                Some(v) if !same_value_recorded(&entry.value, v) => delta.a.push((
                    index,
                    v.value.map(|d| d.to_string()),
                    v.quantity.map(|d| d.to_string()),
                    recorded_identity(v).to_owned(),
                )),
                seed if seed.is_some() != entry.shown() => delta.g.push(index),
                _ => {}
            }
        }
        Some(delta)
    }
}

/// Writes frames as the lines a [`Decoder`] turns back into exactly those frames, but for the
/// identities of book events: those are compared by price and size only, so nothing reads them.
#[derive(Default)]
pub(crate) struct Encoder {
    decoder: Decoder,
    buf: Vec<u8>,
}

impl Encoder {
    pub(crate) fn line(&mut self, frame: &Frame) -> Result<&[u8], String> {
        // Read every delta back from its serialized JSON bytes before trusting it: a frame it
        // cannot express (or any mismatch) stays a full key line.
        let ok = match self.decoder.delta(frame) {
            Some(delta) => {
                self.buf.clear();
                serde_json::to_writer(&mut self.buf, &delta).map_err(|e| e.to_string())?;
                serde_json::from_slice::<Delta>(&self.buf)
                    .map_err(|e| e.to_string())
                    .and_then(|d| self.decoder.apply_and_verify(d, frame))
                    .unwrap_or(false)
            }
            None => false,
        };
        if !ok {
            // Replaces all a refused delta changed: it touches only its own series.
            self.decoder.load(frame);
            let mut key_frame = frame.clone_payload();
            for (_, _, values) in key_frame.changes.iter_mut().chain(&mut key_frame.seeds) {
                for value in values.iter_mut().filter(|v| is_book(v.field)) {
                    value.identity = Default::default();
                }
            }
            self.buf.clear();
            serde_json::to_writer(&mut self.buf, &RecordedFrame::from_frame(&key_frame))
                .map_err(|e| e.to_string())?;
        }
        self.buf.push(b'\n');
        Ok(&self.buf)
    }
}

/// A recorded file as far as it went when the recording was opened. The recorder may still be adding
/// to it, but every pass of a replay must read the same.
#[derive(Debug)]
pub(crate) struct Segment {
    path: PathBuf,
    bytes: u64,
    /// The checksum of those bytes, from the first pass to read them.
    checksum: OnceLock<u32>,
}
impl Segment {
    pub(crate) fn note(path: PathBuf) -> Result<Self, String> {
        let bytes = fs::metadata(&path)
            .map_err(|e| format!("cannot open recording {}: {e}", path.display()))?
            .len();
        Ok(Self {
            path,
            bytes,
            checksum: OnceLock::new(),
        })
    }
}

/// Reads a segment's noted bytes and no more.
struct Noted {
    file: Take<Box<dyn Read>>,
    crc: Crc,
    /// A read the disk refused. Kept here, because a decompressor reports it like damaged content.
    failed: Option<String>,
}
impl Read for Noted {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let read = self.file.read(buffer).inspect_err(|e| {
            if e.kind() != ErrorKind::Interrupted {
                self.failed.get_or_insert(e.to_string());
            }
        })?;
        self.crc.update(&buffer[..read]);
        Ok(read)
    }
}
/// Shared, so that the check can read on where a decompressor stopped.
struct SharedNoted(Rc<RefCell<Noted>>);
impl Read for SharedNoted {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().read(buffer)
    }
}
impl Noted {
    /// Whether this pass saw what every other did. Damage or a strategy's stop can end a pass early,
    /// so read the rest.
    fn check(&mut self, segment: &Segment) -> Result<(), String> {
        let name = segment.path.display();
        if self.failed.is_none() {
            // A failure is noted by `read`.
            let _ = std::io::copy(self, &mut std::io::sink());
        }
        if let Some(e) = &self.failed {
            return Err(format!("cannot read recording {name}: {e}"));
        }
        let sum = self.crc.sum();
        if self.file.limit() > 0 || *segment.checksum.get_or_init(|| sum) != sum {
            return Err(format!("recording {name} changed while it was replayed"));
        }
        Ok(())
    }
}

/// Where a recording's lines are.
#[derive(Clone, Debug)]
pub(crate) enum Lines {
    Files(Vec<Arc<Segment>>),
    Text(&'static str),
}
impl Lines {
    /// Each file's name and its size when the recording was opened, in reading order.
    pub(crate) fn files(&self) -> impl Iterator<Item = (String, u64)> {
        let files = match self {
            Self::Files(files) => files.as_slice(),
            Self::Text(_) => &[],
        };
        files.iter().map(|segment| {
            let name = segment.path.file_name().unwrap_or_default();
            (name.to_string_lossy().into_owned(), segment.bytes)
        })
    }
    pub(crate) fn frames(&self) -> Frames {
        let (files, text) = match self {
            Self::Files(files) => (files.clone(), None),
            Self::Text(text) => (vec![], Some(*text)),
        };
        Frames {
            files: files.into_iter(),
            segment: None,
            reader: text.map(|t| Box::new(t.as_bytes()) as Box<dyn BufRead>),
            line: vec![],
            decoder: Decoder::default(),
            skipped: 0,
            incomplete_files: vec![],
            error: None,
        }
    }
}

/// Streams a recording's frames from disk, so a tape of any length replays in little memory.
pub(crate) struct Frames {
    files: std::vec::IntoIter<Arc<Segment>>,
    /// The file being read, to check once its lines end.
    segment: Option<(Arc<Segment>, Rc<RefCell<Noted>>)>,
    reader: Option<Box<dyn BufRead>>,
    line: Vec<u8>,
    decoder: Decoder,
    /// Lines that could not be read, such as one cut off by a crash.
    pub(crate) skipped: usize,
    /// The names of files with such lines, without their end, or empty.
    pub(crate) incomplete_files: Vec<String>,
    /// Why the frames ended early, if they did.
    pub(crate) error: Option<String>,
}
impl Frames {
    fn open(&mut self, segment: Arc<Segment>) -> std::io::Result<()> {
        let empty = segment.bytes == 0;
        let noted = Rc::new(RefCell::new(Noted {
            file: (Box::new(File::open(&segment.path)?) as Box<dyn Read>).take(segment.bytes),
            crc: Crc::new(),
            failed: None,
        }));
        self.segment = Some((segment, noted.clone()));
        let mut file = BufReader::new(SharedNoted(noted));
        self.reader = Some(if file.fill_buf()?.starts_with(&[0x1f, 0x8b]) {
            Box::new(BufReader::new(MultiGzDecoder::new(file)))
        } else {
            Box::new(file)
        });
        if empty {
            self.incomplete();
        }
        Ok(())
    }
    fn fail(&mut self, error: String) {
        self.error = Some(error);
        self.files = vec![].into_iter();
    }
    /// Checks the file the frames are in, once they are no longer wanted, and says why they cannot
    /// be trusted, if so. A file not opened yet gave none of them.
    pub(crate) fn finish(&mut self) -> Option<String> {
        self.reader = None;
        if let Some((segment, noted)) = self.segment.take()
            && let Err(error) = noted.borrow_mut().check(&segment)
        {
            self.fail(error);
        }
        self.error.clone()
    }
    /// Names the file being read, once.
    fn incomplete(&mut self) {
        let Some((segment, _)) = &self.segment else {
            return;
        };
        let name = segment.path.file_name().unwrap_or_default();
        let name = name.to_string_lossy();
        if self.incomplete_files.last().is_none_or(|l| *l != name) {
            self.incomplete_files.push(name.into_owned());
        }
    }
    fn skip(&mut self) {
        self.skipped += 1;
        self.incomplete();
    }
}
impl Iterator for Frames {
    type Item = Frame;
    fn next(&mut self) -> Option<Frame> {
        loop {
            let Some(reader) = &mut self.reader else {
                if self.finish().is_some() {
                    return None;
                }
                let segment = self.files.next()?;
                self.decoder = Decoder::default();
                let name = segment.path.display().to_string();
                if let Err(e) = self.open(segment) {
                    self.fail(format!("cannot open recording {name}: {e}"));
                    return None;
                }
                continue;
            };
            self.line.clear();
            let read = (reader.by_ref().take(MAX_LINE_BYTES)).read_until(b'\n', &mut self.line);
            match read {
                Ok(0) => {
                    self.reader = None;
                    continue;
                }
                Ok(_) if self.line.len() as u64 == MAX_LINE_BYTES => {
                    self.reader = None;
                    self.skip();
                    continue;
                }
                Ok(_) => {}
                // A segment still being written, or cut off by a crash, ends without its trailer.
                Err(e) => {
                    self.reader = None;
                    if e.kind() != ErrorKind::UnexpectedEof {
                        self.skip();
                        continue;
                    }
                    self.incomplete();
                }
            }
            let line = self.line.trim_ascii();
            if line.is_empty() {
                continue;
            }
            match self.decoder.read(line) {
                Ok(frame) => return Some(frame),
                Err(_) => self.skip(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        paper::FrameMarket,
        replay::{
            RecorderConfig, RecordingInfo, TickRecorder, open_recording, prune_recordings,
            unix_now_ms,
        },
    };
    use metten_engine::strategy::{Side, Source};
    use std::{fs, io::Write, path::Path, time::Duration};

    struct Random(u64);
    impl Random {
        /// A number from 0 to `n` - 1 (xorshift).
        fn below(&mut self, n: u64) -> i64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n) as i64
        }
        fn one_in(&mut self, n: u64) -> bool {
            self.below(n) == 0
        }
    }

    fn decimal(millionths: i64) -> Option<Decimal> {
        let text = format!("{}.{:06}", millionths / 1_000_000, millionths % 1_000_000);
        Some(Decimal::parse(&text).unwrap())
    }
    fn value(source: Source, field: &'static str, price: i64, identity: String) -> FrameValue {
        FrameValue {
            source,
            field,
            side: None,
            market: None,
            value: decimal(price),
            quantity: None,
            identity: identity.into(),
        }
    }

    const OPEN: i64 = 1_798_326_000_000;
    const QUARTER: i64 = 900_000;
    const BOOK: usize = Stream::Book as usize;
    const TRADES: usize = Stream::Trades as usize;
    const BRTI: usize = Stream::Brti as usize;
    const METADATA: usize = Stream::Metadata as usize;
    const COINBASE: usize = Stream::Coinbase as usize;
    const KRAKEN: usize = Stream::Kraken as usize;

    /// A made-up feed shaped like the source owner's reads: dense and quiet spells, silences,
    /// losses, books without liquidity, seeds and freshness that flicker, late receipts,
    /// reference changes and results, over `markets` quarter hours.
    fn feed(series: &'static MarketSeries, seed: u64, markets: i64) -> Vec<Frame> {
        let mut r = Random(seed);
        let mut out: Vec<Frame> = vec![];
        let mut now = OPEN - 20_000;
        let (mut heard, mut epochs, mut open) = ([None; 6], [1u64; 6], [true; 4]);
        let mut values: Vec<(usize, FrameValue)> = vec![];
        let (mut yes, mut index, mut id) = (50i64, 49_225i64, 0u64);
        let mut results = vec![];
        let (mut silent, mut silent_until, mut dense_until) = (0, 0, 0);
        let mut listed: Vec<FrameMarket> = vec![];
        // How far the wall clock runs ahead of the source clock.
        let lag = [0, 300, 1_900][seed as usize % 3];
        while now < OPEN + markets * QUARTER + 60_000 {
            let before = now;
            if now >= dense_until && r.one_in(80) {
                dense_until = now + 1_000;
            }
            let dense = now < dense_until;
            now += match () {
                () if r.one_in(1_000) => 1_000 + r.below(14_000),
                () if dense => r.below(8),
                () => 400 + r.below(600),
            };
            if r.one_in(300) {
                (silent, silent_until) = (r.below(6) as usize, now + r.below(20_000));
            }
            let mut frame = Frame {
                series,
                read_utc: now + lag + r.below(3),
                now_utc: now,
                ..Default::default()
            };

            // Markets are listed early, get their opening reference late, and leave after closing.
            let quarter = (now - OPEN).div_euclid(QUARTER);
            let mut current = vec![];
            for n in [quarter, quarter + 1] {
                let open_utc = OPEN + n * QUARTER;
                if n < 0 || (n > quarter && open_utc - now > 600_000) {
                    continue;
                }
                current.push(FrameMarket {
                    ticker: format!("{}-{n}", series.ticker),
                    contract: format!("{}-{n}", series.ticker),
                    open_utc,
                    verified: !r.one_in(3_000),
                    opening: (now >= open_utc + 1_500).then(|| decimal(49_225_000_000).unwrap()),
                });
            }
            if quarter > (before - OPEN).div_euclid(QUARTER) {
                // Kalshi revokes its market views just after each opening.
                for stream in [BOOK, TRADES, METADATA] {
                    epochs[stream] += 1;
                }
                values.retain(|(s, _)| *s != BOOK && *s != TRADES);
                if quarter > 0 {
                    let close = OPEN + quarter * QUARTER;
                    let winner = if yes > 50 { Side::Yes } else { Side::No };
                    let ticker = format!("{}-{}", series.ticker, quarter - 1);
                    results.push((ticker, winner, close, close + 3_000 + r.below(9_000)));
                }
            }
            if current != listed {
                for market in current.iter().filter(|m| !listed.contains(m)) {
                    frame.metadata.push((now - r.below(2), market.clone()));
                }
                heard[METADATA] = Some(now);
                listed = current;
            }
            frame.markets = listed.clone();
            frame.results = results.iter().filter(|x| x.3 <= now).cloned().collect();
            frame.rotated = r.one_in(300);

            if r.one_in(1_500) {
                let stream = r.below(6) as usize;
                epochs[stream] += 1;
                frame.lost[stream] = r.one_in(2);
                heard[stream] = None;
                values.retain(|(s, _)| *s != stream);
            }
            if r.one_in(1_500) {
                let source = r.below(4) as usize;
                open[source] = !open[source];
            } else if r.one_in(30) {
                open = [true; 4];
            }

            let mut events = vec![];
            for stream in [BOOK, BOOK, BOOK, TRADES, BRTI, COINBASE, KRAKEN] {
                if (stream == silent && now < silent_until) || !r.one_in(if dense { 40 } else { 2 })
                {
                    continue;
                }
                let utc = (now - r.below((now - before + 2) as u64)).max(before - 1);
                heard[stream] = heard[stream].max(Some(utc));
                if r.one_in(3) {
                    frame.confirmations.push((utc, stream));
                    continue;
                }
                id += 1;
                index += r.below(9) - 4;
                let list = match stream {
                    BOOK | TRADES => {
                        let Some(market) = frame.markets.first() else {
                            continue;
                        };
                        yes = (yes + r.below(7) - 3).clamp(2, 97);
                        let mut list = vec![];
                        for (field, side, cents) in [
                            ("bid", Side::Yes, yes),
                            ("bid", Side::No, 99 - yes),
                            ("buyable_ask", Side::Yes, yes + 1),
                            ("buyable_ask", Side::No, 100 - yes),
                            ("last_trade", Side::Yes, yes),
                            ("last_trade", Side::No, 100 - yes),
                        ] {
                            if (field == "last_trade") != (stream == TRADES) {
                                continue;
                            }
                            let mut v =
                                value(Source::Kalshi, field, cents * 1_000_000, id.to_string());
                            v.side = Some(side);
                            v.market = Some(market.ticker.as_str().into());
                            if is_book(field) {
                                v.quantity = decimal((1 + r.below(40)) * 500_000);
                                if r.one_in(60) {
                                    (v.value, v.quantity) = (None, None);
                                }
                            }
                            list.push(v);
                        }
                        // Usually an ask is the other side's bid.
                        if stream == BOOK && !r.one_in(10) {
                            for (ask, bid) in [(2, 1), (3, 0)] {
                                list[ask].value = list[bid].value.and_then(complement);
                                list[ask].quantity = list[bid].quantity;
                            }
                        }
                        list
                    }
                    _ => {
                        let (source, field) = match stream {
                            BRTI => (Source::Brti, "index_value"),
                            COINBASE => (Source::Coinbase, "last_trade"),
                            _ => (Source::Kraken, "last_trade"),
                        };
                        vec![value(source, field, index * 1_000_000, id.to_string())]
                    }
                };
                if stream != COINBASE {
                    frame.confirmations.push((utc, stream));
                }
                events.push((utc, stream, list));
            }
            events.sort_by_key(|e| e.0);
            for (_, stream, list) in &events {
                for v in list {
                    values.retain(|(_, old)| !same_key(old, v));
                    values.push((*stream, v.clone()));
                }
            }
            frame.changes = events;
            for (stream, v) in &values {
                if v.value.is_none() || r.one_in(2_000) {
                    continue;
                }
                match frame.seeds.iter_mut().find(|(_, s, _)| s == stream) {
                    Some((_, _, list)) => list.push(v.clone()),
                    None => frame.seeds.push((now, *stream, vec![v.clone()])),
                }
            }
            (frame.open, frame.epochs) = (open, epochs);
            frame.heard_utc = heard.map(|h| h.filter(|_| !r.one_in(15)));
            for (stream, heard) in heard.into_iter().enumerate() {
                if let Some(heard) = heard
                    && !frame.confirmations.contains(&(heard, stream))
                {
                    frame.confirmations.push((heard, stream));
                }
            }
            out.push(frame);
        }
        out
    }

    /// Sets the feed's clock back a few seconds at a few reads, half the time losing every stream.
    fn set_back(frames: &mut [Frame], seed: u64) {
        let mut r = Random(seed);
        for _ in 0..3 {
            let at = r.below(frames.len() as u64) as usize;
            let (back, lost) = (500 + r.below(4_000), r.one_in(2));
            for (n, f) in frames[at..].iter_mut().enumerate() {
                if lost {
                    f.epochs.iter_mut().for_each(|epoch| *epoch += 1);
                    if n == 0 {
                        f.lost = [true; 6];
                    }
                }
                f.now_utc -= back;
                f.read_utc -= back;
                f.heard_utc.iter_mut().flatten().for_each(|h| *h -= back);
                f.confirmations.iter_mut().for_each(|c| c.0 -= back);
                f.metadata.iter_mut().for_each(|m| m.0 -= back);
                let values = f.changes.iter_mut().chain(&mut f.seeds);
                values.for_each(|v| v.0 -= back);
            }
        }
    }

    fn whole(frame: &Frame) -> String {
        serde_json::to_string(&RecordedFrame::from_frame(frame)).unwrap()
    }

    fn record(frames: &[Frame], segment_bytes: u64) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        record_in(dir.path(), frames, segment_bytes);
        dir
    }
    fn record_in(dir: &Path, frames: &[Frame], segment_bytes: u64) {
        let recorder = TickRecorder::start(RecorderConfig {
            dir: dir.into(),
            max_total_bytes: 1 << 30,
            max_segment_bytes: segment_bytes,
            max_age: Duration::MAX,
            queue_capacity: frames.len(),
        })
        .unwrap();
        frames
            .iter()
            .for_each(|f| recorder.record(&f.clone().into()));
        assert_eq!(recorder.flush_and_stop().frames_dropped, 0);
    }
    fn load_recording(path: &Path) -> Result<(Vec<Frame>, RecordingInfo), String> {
        let tape = open_recording(path)?;
        Ok((tape.lines.frames().collect(), tape.info(usize::MAX)?))
    }
    fn segments(dir: &Path) -> Vec<PathBuf> {
        let mut files: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        files.sort();
        files
    }

    /// Replay and pruning go by the order of the names, whatever the clock does.
    #[test]
    fn segments_stay_in_the_order_they_were_written() {
        let frames = steady(400, 10);
        for (name, ahead) in [("a minute", 60_000), ("a year", 31_536_000_000)] {
            let dir = record(&frames[..200], 1 << 20);
            // As if the clock had been this far ahead, then put right.
            let ahead = unix_now_ms() + ahead;
            let first = dir
                .path()
                .join(format!("frames-{ahead:016}-000000.jsonl.gz"));
            fs::rename(&segments(dir.path())[0], &first).unwrap();
            for part in frames[200..].chunks(100) {
                record_in(dir.path(), part, 1 << 20);
            }
            let (read, _) = load_recording(dir.path()).unwrap();
            assert!(
                read.iter().map(whole).eq(frames.iter().map(whole)),
                "{name}"
            );
            let files = segments(dir.path());
            let total: u64 = files.iter().map(|f| fs::metadata(f).unwrap().len()).sum();
            prune_recordings(dir.path(), total - 1, Duration::MAX, None);
            assert!(!first.exists() && segments(dir.path()).len() == 2, "{name}");
        }
    }

    #[test]
    fn a_tape_reads_back_as_exactly_the_frames_written_and_a_segment_needs_no_other() {
        for seed in 1..=3 {
            reads_back(seed);
        }
    }
    fn reads_back(seed: u64) {
        let btc = feed(Default::default(), seed, 1);
        let eth = feed(MarketSeries::find("KXETH15M").unwrap(), seed + 10, 1);
        let mut frames: Vec<_> = btc.into_iter().chain(eth).collect();
        frames.sort_by_key(|f| f.now_utc);
        if seed > 1 {
            set_back(&mut frames, seed);
        }
        let mut expected = frames.clone();
        for f in &mut expected {
            for (_, stream, values) in f.changes.iter_mut().chain(&mut f.seeds) {
                if *stream == BOOK {
                    values.iter_mut().for_each(|v| v.identity = "".into());
                }
            }
        }
        let expected: Vec<_> = expected.iter().map(whole).collect();
        let (mut encoder, mut deltas, mut bytes) = (Encoder::default(), 0, 0);
        for frame in &frames {
            let line = encoder.line(frame).unwrap();
            deltas += usize::from(line.starts_with(DELTA_PREFIX));
            bytes += line.len();
        }
        assert!(
            deltas * 10 > frames.len() * 9,
            "{deltas} of {}",
            frames.len()
        );
        let whole_bytes: usize = expected.iter().map(String::len).sum();
        assert!(bytes * 5 < whole_bytes, "{bytes} of {whole_bytes}");

        let dir = record(&frames, 20_000);
        let files = segments(dir.path());
        assert!(files.len() > 2);
        let (all, _) = load_recording(dir.path()).unwrap();
        assert!(all.iter().map(whole).eq(expected.iter().cloned()));
        let mut alone = vec![];
        for file in &files {
            let (frames, info) = load_recording(file).unwrap();
            assert_eq!(info.skipped_corrupt_lines, 0);
            alone.extend(frames.iter().map(whole));
        }
        assert!(alone == expected);
    }

    /// A delta gives every seed the time of its read, so a seed with another time needs a key line.
    #[test]
    fn a_frame_no_delta_can_express_still_reads_back_exactly() {
        let mut brti = value(Source::Brti, "index_value", 49_225_000_000, "1".into());
        let mut encoder = Encoder::default();
        let mut decoder = Decoder::default();
        for (n, seed_age) in [0, 0, 5, 0].into_iter().enumerate() {
            let now = OPEN + n as i64 * 100;
            brti.identity = n.to_string().into();
            let frame = Frame {
                read_utc: now,
                now_utc: now,
                changes: vec![(now, BRTI, vec![brti.clone()])],
                seeds: vec![(now - seed_age, BRTI, vec![brti.clone()])],
                confirmations: vec![(now, BRTI)],
                ..Default::default()
            };
            let line = encoder.line(&frame).unwrap();
            assert_eq!(line.starts_with(DELTA_PREFIX), n == 1 || n == 3, "read {n}");
            assert_eq!(whole(&decoder.read(line).unwrap()), whole(&frame));
        }
    }

    #[test]
    fn a_segment_cut_off_anywhere_reads_up_to_its_last_complete_line() {
        let mut frames = feed(Default::default(), 21, 1);
        frames.truncate(3_000);
        let dir = record(&frames, 1 << 20);
        let [file] = &segments(dir.path())[..] else {
            panic!("one segment expected");
        };
        let bytes = fs::read(file).unwrap();
        let all: Vec<_> = load_recording(file).unwrap().0.iter().map(whole).collect();
        let cut = dir.path().join("cut.jsonl.gz");
        let read = |bytes: &[u8]| {
            fs::write(&cut, bytes).unwrap();
            load_recording(&cut).map_or((vec![], 0), |(frames, info)| {
                (
                    frames.iter().map(whole).collect(),
                    info.skipped_corrupt_lines,
                )
            })
        };
        let mut last = 0;
        for end in (0..bytes.len()).step_by(bytes.len() / 60) {
            let (frames, skipped) = read(&bytes[..end]);
            assert_eq!(frames, all[..frames.len()], "cut at {end}");
            assert!(skipped <= 1, "only the line cut off is unreadable");
            assert!(frames.len() >= last, "a longer file never reads as less");
            last = frames.len();
        }
        // Everything but the last second or so of lines survives losing the end of the file.
        assert!(last * 10 > all.len() * 9, "{last} of {}", all.len());

        // Damage in the middle is reported. Here it also breaks the compression at once; a single
        // changed bit can be misread for a while before the checksum or a line gives it away.
        let mut damaged = bytes.clone();
        for byte in &mut damaged[bytes.len() / 2..][..40] {
            *byte ^= 0x55;
        }
        let (frames, skipped) = read(&damaged);
        assert_eq!(frames, all[..frames.len()]);
        let read = frames.len();
        assert!(
            read > 0 && read < all.len() && skipped > 0,
            "{read}, {skipped}"
        );
    }

    #[test]
    fn a_line_without_end_is_refused_instead_of_filling_memory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bomb.jsonl.gz");
        let file = File::create(&path).unwrap();
        let mut writer = flate2::write::GzEncoder::new(file, flate2::Compression::fast());
        for _ in 0..64 {
            writer.write_all(&vec![b' '; 1 << 20]).unwrap();
        }
        writer.finish().unwrap();
        let mut frames = Lines::Files(vec![Segment::note(path).unwrap().into()]).frames();
        assert!(frames.next().is_none());
        assert_eq!(frames.skipped, 1);
        assert!(frames.line.capacity() <= 2 * MAX_LINE_BYTES as usize);
    }

    #[test]
    fn a_short_line_that_repeats_values_without_end_is_refused() {
        let frame = &feed(Default::default(), 31, 1)[200];
        let mut decoder = Decoder::default();
        decoder.load(frame);
        let line = |changes: usize| {
            let delta = Delta {
                v: 3,
                k: vec![(BOOK, vec![0; 999])],
                c: vec![(0, 0, vec![]); changes],
                ..Default::default()
            };
            serde_json::to_vec(&delta).unwrap()
        };
        assert!(decoder.clone().read(&line(100)).is_ok());
        assert!(decoder.read(&line(101)).is_err());
    }

    /// The dashboard replays the folder the recorder is still writing to.
    #[test]
    fn every_pass_reads_a_recording_as_it_was_when_opened() {
        let frames = steady(3_000, 10);
        let packed = record(&frames, 1 << 20);
        let packed = fs::read(&segments(packed.path())[0]).unwrap();
        let mut encoder = Encoder::default();
        let mut plain = vec![];
        for frame in &frames {
            plain.extend_from_slice(encoder.line(frame).unwrap());
        }
        let half = plain[..plain.len() / 2].iter().rposition(|b| *b == b'\n');
        for (name, bytes, noted) in [
            ("frames-1.jsonl", &plain, half.unwrap() + 1),
            ("frames-1.jsonl.gz", &packed, packed.len() / 2),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(name);
            fs::write(&path, &bytes[..noted]).unwrap();
            let grow = |to: usize| {
                let length = fs::metadata(&path).unwrap().len() as usize;
                let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
                file.write_all(&bytes[length..to]).unwrap();
            };
            let tape = open_recording(dir.path()).unwrap();
            let before = tape.info(usize::MAX).unwrap();
            assert!((1_000..2_900).contains(&before.frames_loaded), "{name}");

            // Between passes, then during one, and with a new segment in the folder.
            grow(noted + 100);
            assert_eq!(tape.lines.frames().count(), before.frames_loaded, "{name}");
            let mut pass = tape.lines.frames();
            assert!(pass.next().is_some());
            grow(bytes.len());
            fs::write(dir.path().join(format!("frames-2{}", &name[8..])), bytes).unwrap();
            assert_eq!(pass.by_ref().count() + 1, before.frames_loaded, "{name}");
            assert_eq!(pass.error, None, "{name}");
            let after = tape.info(usize::MAX).unwrap();
            assert_eq!(after.files_read, 1);
            assert_eq!(after.frames_loaded, before.frames_loaded, "{name}");
            let reopened = open_recording(dir.path()).unwrap();
            assert_eq!(reopened.info(usize::MAX).unwrap().frames_loaded, 6_000);
        }
    }

    #[test]
    fn damaged_cut_and_empty_files_are_named() {
        let dir = record(&steady(900, 10), 1 << 20);
        let whole = fs::read(&segments(dir.path())[0]).unwrap();
        fs::remove_file(&segments(dir.path())[0]).unwrap();
        let mut damaged = whole.clone();
        for byte in &mut damaged[whole.len() / 2..][..40] {
            *byte ^= 0x55;
        }
        let line = Encoder::default().line(&steady(1, 10)[0]).unwrap().to_vec();
        for (name, bytes) in [
            ("frames-1.jsonl.gz", &whole[..]),
            ("frames-2.jsonl.gz", &whole[..whole.len() / 2]),
            ("frames-3.jsonl.gz", &damaged[..]),
            ("frames-4.jsonl.gz", &[][..]),
            ("frames-5.jsonl", &line[..]),
            ("frames-6.jsonl", &line[..line.len() / 2]),
            ("frames-7.jsonl.gz", &whole[..]),
        ] {
            fs::write(dir.path().join(name), bytes).unwrap();
        }
        let info = load_recording(dir.path()).unwrap().1;
        assert_eq!(
            info.incomplete_files,
            [
                "frames-2.jsonl.gz",
                "frames-3.jsonl.gz",
                "frames-4.jsonl.gz",
                "frames-6.jsonl"
            ]
        );
    }

    #[test]
    fn a_recording_that_shrinks_vanishes_or_changes_fails_the_pass() {
        let recorded = record(&steady(3_000, 10), 1 << 20);
        let path = segments(recorded.path()).remove(0);
        let bytes = fs::read(&path).unwrap();
        let mut changed = bytes.clone();
        changed[bytes.len() / 2] ^= 1;
        for (name, now) in [
            ("shorter", Some(&bytes[..bytes.len() - 20])),
            ("empty", Some(&[][..])),
            ("changed", Some(&changed[..])),
            ("gone", None),
        ] {
            fs::write(&path, &bytes).unwrap();
            let tape = open_recording(recorded.path()).unwrap();
            assert_eq!(tape.info(usize::MAX).unwrap().frames_loaded, 3_000);
            match now {
                Some(now) => fs::write(&path, now).unwrap(),
                None => fs::remove_file(&path).unwrap(),
            }
            let mut pass = tape.lines.frames();
            pass.by_ref().for_each(drop);
            let error = pass.error.expect(name);
            assert!(error.contains("frames-"), "{name}: {error}");
            assert!(tape.info(usize::MAX).is_err(), "{name}");
        }
    }

    /// A disk that refuses one read and works again after it.
    struct FailsOnce(bool, Box<dyn Read>);
    impl Read for FailsOnce {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            if !std::mem::replace(&mut self.0, true) {
                return Err(std::io::Error::other("disk fault"));
            }
            self.1.read(buffer)
        }
    }

    /// Damage is in the file for every pass to see; a failed read is one pass's alone.
    #[test]
    fn a_failed_disk_read_fails_the_pass_and_names_the_file() {
        let frames = feed(Default::default(), 31, 1);
        let packed = record(&frames, 1 << 20);
        let packed = fs::read(&segments(packed.path())[0]).unwrap();
        let mut encoder = Encoder::default();
        let mut plain = vec![];
        for frame in &frames {
            plain.extend_from_slice(encoder.line(frame).unwrap());
        }
        for (name, bytes) in [("frames-1.jsonl", plain), ("frames-1.jsonl.gz", packed)] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(name);
            fs::write(&path, bytes).unwrap();
            let tape = open_recording(dir.path()).unwrap();
            for summed_up in [false, true] {
                if summed_up {
                    tape.info(usize::MAX).unwrap();
                }
                let mut pass = tape.lines.frames();
                assert!(pass.next().is_some());
                {
                    let (_, noted) = pass.segment.as_ref().unwrap();
                    let mut noted = noted.borrow_mut();
                    assert!(noted.file.limit() > 0, "{name} fits in the read buffer");
                    let disk = noted.file.get_mut();
                    let works = std::mem::replace(disk, Box::new(std::io::empty()));
                    *disk = Box::new(FailsOnce(false, works));
                }
                let read = 1 + pass.by_ref().count();
                assert!(read < frames.len(), "{name}: {read}");
                let error = pass.error.expect(name);
                assert!(error.contains(name), "{error}");
                assert!(error.contains("disk fault"), "{error}");
            }
        }
    }

    /// Reads `gap` ms apart on one healthy book, each only confirming it.
    fn steady(count: i64, gap: i64) -> Vec<Frame> {
        (0..count)
            .map(|n| {
                let now = OPEN + 60_000 + n * gap;
                Frame {
                    read_utc: now,
                    now_utc: now,
                    open: [true; 4],
                    epochs: [1; 6],
                    heard_utc: [None; 6],
                    confirmations: vec![(now, BOOK)],
                    ..Default::default()
                }
            })
            .collect()
    }

    /// A deliberately broken delta (wrong time, wrong open flag, wrong rotated flag, wrong price)
    /// must still be caught in release builds by `apply_and_verify` after JSON read-back.
    #[test]
    fn deliberately_corrupted_delta_is_caught_in_release_verification() {
        let frames = feed(Default::default(), 7, 1);
        let base = &frames[0];
        let next = &frames[1];
        let mut decoder = Decoder::default();
        decoder.load(base);
        let good = decoder.delta(next).expect("delta produced");

        // Uncorrupted JSON passes read-back verification.
        let good_json = serde_json::to_vec(&good).unwrap();
        let parsed: Delta = serde_json::from_slice(&good_json).unwrap();
        assert_eq!(decoder.clone().apply_and_verify(parsed, next), Ok(true));

        // 1. Corrupted timestamp (`n`).
        let mut bad_time = serde_json::from_slice::<Delta>(&good_json).unwrap();
        bad_time.n += 1;
        assert_eq!(decoder.clone().apply_and_verify(bad_time, next), Ok(false));

        // 2. Corrupted `open` flag.
        let mut bad_open = serde_json::from_slice::<Delta>(&good_json).unwrap();
        bad_open.open = Some([!next.open[0], next.open[1], next.open[2], next.open[3]]);
        assert_eq!(decoder.clone().apply_and_verify(bad_open, next), Ok(false));

        // 3. Corrupted `rotated` flag.
        let mut bad_rot = serde_json::from_slice::<Delta>(&good_json).unwrap();
        bad_rot.rotated = !bad_rot.rotated;
        assert_eq!(decoder.clone().apply_and_verify(bad_rot, next), Ok(false));

        // 4. Corrupted change price cell on a frame with changes.
        let mut d2 = Decoder::default();
        d2.load(&frames[0]);
        let (with_change, delta2) = frames[1..]
            .iter()
            .find_map(|f| {
                if !f.changes.is_empty()
                    && let Some(delta) = d2.delta(f)
                {
                    return Some((f, delta));
                }
                d2.load(f);
                None
            })
            .expect("delta for change frame");
        let json2 = serde_json::to_vec(&delta2).unwrap();
        let mut bad_price: Delta = serde_json::from_slice(&json2).unwrap();
        if let Some((_, _, cells)) = bad_price.c.first_mut() {
            if let Some(first) = cells.first_mut() {
                *first = Some("99.99".into());
            } else {
                cells.push(Some("99.99".into()));
            }
        }
        assert_eq!(
            d2.clone().apply_and_verify(bad_price, with_change),
            Ok(false)
        );

        // 5. Additional field corruptions: read_utc (`r`), `epochs`, `lost`, `heard_utc` (`y`),
        // confirmations (`q`), `markets`, and dropped change (`c`).
        let mut bad_read = serde_json::from_slice::<Delta>(&json2).unwrap();
        bad_read.r = Some(with_change.read_utc.saturating_sub(with_change.now_utc) + 5);
        assert_eq!(
            d2.clone().apply_and_verify(bad_read, with_change),
            Ok(false)
        );

        let mut bad_epochs = serde_json::from_slice::<Delta>(&json2).unwrap();
        let mut ep = with_change.epochs;
        ep[0] = ep[0].wrapping_add(1);
        bad_epochs.epochs = Some(ep);
        assert_eq!(
            d2.clone().apply_and_verify(bad_epochs, with_change),
            Ok(false)
        );

        let mut bad_lost = serde_json::from_slice::<Delta>(&json2).unwrap();
        let mut lost = with_change.lost;
        lost[0] = !lost[0];
        bad_lost.lost = Some(lost);
        assert_eq!(
            d2.clone().apply_and_verify(bad_lost, with_change),
            Ok(false)
        );

        let mut bad_heard = serde_json::from_slice::<Delta>(&json2).unwrap();
        bad_heard.y = vec![(0, Some(999_999))];
        assert_eq!(
            d2.clone().apply_and_verify(bad_heard, with_change),
            Ok(false)
        );

        let mut bad_conf = serde_json::from_slice::<Delta>(&json2).unwrap();
        bad_conf.q = Some(vec![(123_456, 0)]);
        assert_eq!(
            d2.clone().apply_and_verify(bad_conf, with_change),
            Ok(false)
        );

        let mut bad_changes = serde_json::from_slice::<Delta>(&json2).unwrap();
        bad_changes.c.clear();
        assert_eq!(d2.apply_and_verify(bad_changes, with_change), Ok(false));
    }
}
