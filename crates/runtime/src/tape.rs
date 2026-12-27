//! Compact observed tapes: which frames a recording needs, and how they are stored.
//!
//! A segment is gzip-compressed JSON lines. A *key line* is one complete frame
//! (`RecordedFrame` version 1 or 2, as in the older uncompressed tapes). A version 3 *delta line*
//! holds only what the last frame of its series did not already say. Each segment starts with key
//! lines, so it reads without any other.

use crate::{
    paper::{Frame, FrameValue, HEARD_MS, WINDOW_MS},
    replay::{RecordedFrame, WireMarket, WireMetadata, WireResult, is_false, parse_decimal_opt},
};
use flate2::read::MultiGzDecoder;
use metten_engine::{
    sources::Stream,
    strategy::{Decimal, MarketSeries, Side, Source},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{BufRead, BufReader, ErrorKind, Read},
    path::PathBuf,
};

const DELTA_PREFIX: &[u8] = b"{\"v\":3,";
/// Quiet frames are kept at least this often, and no stream's freshness lags further behind.
const QUIET_MS: i64 = 1000;
/// Frames kept whole after a start or an interruption, while a strategy sets up again.
const WHOLE_FRAMES: u32 = 16;
/// Far below the freshness limit: no gap this long is ever summarized.
const HEARD_GAP_MS: i64 = HEARD_MS / 2;
/// The longest line read, so a corrupt or hostile compressed file cannot fill memory.
const MAX_LINE_BYTES: u64 = 16 * 1024 * 1024;
/// The most values one line gives, and the most its shapes list: a short line can repeat them.
const MAX_VALUES: usize = 100_000;

fn is_book(field: &str) -> bool {
    matches!(field, "bid" | "buyable_ask")
}
fn same_key(a: &FrameValue, b: &FrameValue) -> bool {
    a.source == b.source && a.field == b.field && a.side == b.side && a.market == b.market
}
fn same_value(a: &FrameValue, b: &FrameValue) -> bool {
    a.value == b.value && a.quantity == b.quantity && a.identity == b.identity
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

/// Everything Go checks in a frame besides `open`: streams heard and values shown.
type Ready = ([bool; 6], Vec<(Source, &'static str, Option<Side>)>);
fn ready(frame: &Frame) -> Ready {
    (
        std::array::from_fn(|s| frame.heard(s, i64::MIN)),
        seeds(frame).map(|v| (v.source, v.field, v.side)).collect(),
    )
}
fn covers(a: &Ready, b: &Ready) -> bool {
    (0..6).all(|s| a.0[s] || !b.0[s]) && b.1.iter().all(|v| a.1.contains(v))
}

struct Lane {
    /// The last frame kept, and the latest confirmation per stream up to it.
    kept: Frame,
    kept_heard: [Option<i64>; 6],
    /// The last frame seen, if it was dropped: kept after all when the next one is critical.
    held: Option<Frame>,
    now_utc: i64,
    heard: [Option<i64>; 6],
    whole: u32,
    ready: Vec<Ready>,
}

/// What a run may still be waiting for. A new segment does not change it.
struct Clock {
    /// The latest `now_utc` so far. A run ignores reads from before it, after the clock steps
    /// back, then starts over at the first read to reach it again.
    latest: i64,
    /// When runs that could have started so far count from: `read_utc`, which may be ahead.
    starting: Vec<i64>,
}

/// Drops the frames that cannot change a replay: nothing happened in them, and the frame kept
/// before them already says the same. Every price, trade, market, result, gap and loss is kept.
///
/// shortcut: a run renews a value's freshness at whichever read comes first, so dropped reads can
/// move its end by up to a second. That shows only if a series then has no reads at all for 5 to
/// 10 s, upgrade by making `Observed::renew` independent of the reads.
/// shortcut: with over 64 unsettled holdings a run asks for results a page per read, so a settlement
/// can move to a later read, upgrade by keeping every `rotated` read.
#[derive(Default)]
pub(crate) struct Thinner {
    lanes: BTreeMap<&'static str, Lane>,
    clocks: BTreeMap<&'static str, Clock>,
    /// A time earlier segments may have reached.
    after: i64,
}

impl Thinner {
    /// Goes on from segments whose feeds may have reached `after`.
    pub(crate) fn after(after: i64) -> Self {
        Self {
            after,
            ..Default::default()
        }
    }

    /// Returns the frames to write now, in order.
    pub(crate) fn push(&mut self, mut frame: Frame) -> Vec<Frame> {
        // Book events are compared by price and size only, so their identities are never read.
        for (_, _, values) in frame.changes.iter_mut().chain(&mut frame.seeds) {
            for value in values.iter_mut().filter(|v| is_book(v.field)) {
                value.identity.clear();
            }
        }
        let own = latest(&frame.confirmations);
        let now = frame.now_utc;
        let able = ready(&frame);
        let ahead: Vec<_> = (frame.read_utc > now)
            .then_some(frame.read_utc)
            .into_iter()
            .collect();
        let clock = (self.clocks.entry(frame.series.ticker)).or_insert(Clock {
            latest: now.max(self.after),
            starting: vec![],
        });
        let Some(lane) = self.lanes.get_mut(frame.series.ticker) else {
            clock.starting.extend(ahead);
            clock.latest = clock.latest.max(now);
            self.lanes.insert(
                frame.series.ticker,
                Lane {
                    kept: frame.clone(),
                    kept_heard: own,
                    held: None,
                    now_utc: now,
                    heard: own,
                    whole: WHOLE_FRAMES,
                    ready: vec![able],
                },
            );
            return vec![frame];
        };
        let heard: [_; 6] = std::array::from_fn(|s| lane.heard[s].max(own[s]));
        let before = lane.now_utc;
        let fresh = |heard: [Option<i64>; 6], at: i64| {
            heard.map(|h| h.is_some_and(|h| at.saturating_sub(h) < HEARD_MS))
        };
        let (was, is) = (fresh(lane.heard, before), fresh(heard, now));
        let critical = frame.lost.contains(&true)
            || !frame.metadata.is_empty()
            || frame.open != lane.kept.open
            || frame.epochs != lane.kept.epochs
            || frame.markets != lane.kept.markets
            || frame.results != lane.kept.results
            || !(0..QUIET_MS).contains(&now.saturating_sub(before))
            || now.div_euclid(WINDOW_MS as i64) != before.div_euclid(WINDOW_MS as i64)
            || frame.changes.iter().any(|(utc, _, _)| *utc < before)
            || (0..6).filter(|&s| s != Stream::Metadata as usize).any(|s| {
                was[s] != is[s]
                    || lane.heard[s]
                        .zip(heard[s])
                        .is_some_and(|(a, b)| b.saturating_sub(a) >= HEARD_GAP_MS)
            });
        // A run ignores reads from before its start, so it sets up from the first one after.
        // While the clock is behind where it was, every read is kept, up to the one that catches up.
        let waiting = clock.starting.len();
        clock.starting.retain(|start| *start > now);
        let begins = clock.starting.len() < waiting || before < clock.latest;
        clock.latest = clock.latest.max(now);
        let mut out = vec![];
        if critical {
            lane.ready.clear();
        }
        if critical || begins {
            out.extend(lane.held.take());
        } else if let Some(held) = lane.held.take() {
            // What the dropped frames confirmed still counts.
            for (utc, stream) in held.confirmations {
                if own[stream].is_none() {
                    frame.confirmations.push((utc, stream));
                }
            }
        }
        let starts = !lane.ready.iter().any(|old| covers(old, &able));
        let quiet = frame.changes.is_empty() && frame.confirmations.is_empty();
        let keep = critical
            || begins
            || starts
            || !frame.changes.is_empty()
            || (lane.whole > 0 && !quiet)
            || frame.rotated != lane.kept.rotated
            || now.saturating_sub(lane.kept.now_utc) >= QUIET_MS
            || (0..6).any(|s| {
                heard[s].is_some_and(|h| {
                    lane.kept_heard[s].is_none_or(|k| h.saturating_sub(k) >= QUIET_MS)
                })
            })
            || seeds(&frame)
                .any(|v| !seeds(&lane.kept).any(|old| same_key(old, v) && same_value(old, v)));
        if !critical && !begins && lane.whole == 0 {
            frame.confirmations = listed(latest(&frame.confirmations));
        }
        lane.whole = if critical || begins || starts {
            WHOLE_FRAMES
        } else {
            lane.whole.saturating_sub(1)
        };
        if starts {
            lane.ready.push(able);
            clock.starting.extend(ahead);
        }
        lane.now_utc = now;
        // An interruption may have reset what a strategy has heard, so count afresh from here.
        lane.heard = if critical { own } else { heard };
        if keep {
            // Folding leaves every confirmation since the last kept frame in this one.
            let told = latest(&frame.confirmations);
            lane.kept_heard = if critical || begins {
                told
            } else {
                std::array::from_fn(|s| lane.kept_heard[s].max(told[s]))
            };
            lane.kept = frame.clone();
            out.push(frame);
        } else {
            lane.held = Some(frame);
        }
        out
    }

    /// The last frame of each series, where it was dropped: a segment ends where its feed did, and
    /// the next frame of each starts another.
    pub(crate) fn finish(&mut self) -> Vec<Frame> {
        let mut last: Vec<_> = std::mem::take(&mut self.lanes)
            .into_values()
            .filter_map(|lane| lane.held)
            .collect();
        last.sort_by_key(|f| f.now_utc);
        last
    }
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
    Decimal::parse(&format!("{}.{:06}", left / 1_000_000, left % 1_000_000)).ok()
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
                match values.iter_mut().find(|k| same_key(&k.value, value)) {
                    Some(known) if !known.seeded => known.value = value.clone(),
                    Some(_) => {}
                    None => values.push(Known {
                        stream: *stream,
                        value: value.clone(),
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
                    entry.value.identity = identity;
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
            entry.value.identity = identity;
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

        let mut values = known.values.clone();
        let mut order = known.order.clone();
        let mut shapes = known.shapes.clone();
        let mut heard = known.heard;
        for (utc, stream, list) in &frame.changes {
            let indexes = (list.iter())
                .map(|v| values.iter().position(|k| same_key(&k.value, v)))
                .collect::<Option<Vec<_>>>()?;
            let shape = (*stream, indexes);
            let number = shapes.iter().position(|s| *s == shape).unwrap_or_else(|| {
                shapes.push(shape.clone());
                delta.k.push(shape.clone());
                shapes.len() - 1
            });
            let mut cells: Cells = vec![];
            for (&index, value) in shape.1.iter().zip(list) {
                let (price, quantity) = expected(&values, index);
                let text = |new: Option<Decimal>, expected| {
                    (new != expected).then(|| new.map(|d| d.to_string()).unwrap_or_default())
                };
                cells.push(text(value.value, price));
                cells.push(text(value.quantity, quantity));
                let same = value.identity == values[index].value.identity;
                cells.push((!same).then(|| value.identity.clone()));
                values[index].value = value.clone();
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
                Some(v) if !same_value(&entry.value, v) => delta.a.push((
                    index,
                    v.value.map(|d| d.to_string()),
                    v.quantity.map(|d| d.to_string()),
                    v.identity.clone(),
                )),
                seed if seed.is_some() != entry.shown() => delta.g.push(index),
                _ => {}
            }
        }
        Some(delta)
    }
}

/// Writes frames as the lines a [`Decoder`] turns back into exactly those frames.
#[derive(Default)]
pub(crate) struct Encoder(Decoder);

impl Encoder {
    pub(crate) fn line(&mut self, frame: &Frame) -> Result<Vec<u8>, String> {
        let whole = |frame: &Frame| {
            serde_json::to_vec(&RecordedFrame::from_frame(frame)).map_err(|e| e.to_string())
        };
        let mut line = whole(frame)?;
        // Read every delta back before trusting it: a frame it cannot express stays a key line.
        if let Some(delta) = self.0.delta(frame) {
            let short = serde_json::to_vec(&delta).map_err(|e| e.to_string())?;
            let mut next = self.0.clone();
            if next.read(&short).and_then(|f| whole(&f)).as_ref() == Ok(&line) {
                self.0 = next;
                line = short;
            } else {
                self.0.load(frame);
            }
        } else {
            self.0.load(frame);
        }
        line.push(b'\n');
        Ok(line)
    }
}

/// Where a recording's lines are.
#[derive(Clone, Debug)]
pub(crate) enum Lines {
    Files(Vec<PathBuf>),
    Text(&'static str),
}
impl Lines {
    pub(crate) fn frames(&self) -> Frames {
        let (files, text) = match self {
            Self::Files(files) => (files.clone(), None),
            Self::Text(text) => (vec![], Some(*text)),
        };
        Frames {
            files: files.into_iter(),
            reader: text.map(|t| Box::new(t.as_bytes()) as Box<dyn BufRead>),
            line: vec![],
            decoder: Decoder::default(),
            skipped: 0,
            error: None,
        }
    }
}

/// Streams a recording's frames from disk, so a tape of any length replays in little memory.
pub(crate) struct Frames {
    files: std::vec::IntoIter<PathBuf>,
    reader: Option<Box<dyn BufRead>>,
    line: Vec<u8>,
    decoder: Decoder,
    /// Lines that could not be read, such as one cut off by a crash.
    pub(crate) skipped: usize,
    /// Why the frames ended early, if they did.
    pub(crate) error: Option<String>,
}
impl Frames {
    fn open(&mut self, path: PathBuf) -> std::io::Result<()> {
        let mut file = BufReader::new(File::open(path)?);
        self.reader = Some(if file.fill_buf()?.starts_with(&[0x1f, 0x8b]) {
            Box::new(BufReader::new(MultiGzDecoder::new(file)))
        } else {
            Box::new(file)
        });
        Ok(())
    }
}
impl Iterator for Frames {
    type Item = Frame;
    fn next(&mut self) -> Option<Frame> {
        loop {
            let Some(reader) = &mut self.reader else {
                let path = self.files.next()?;
                self.decoder = Decoder::default();
                let name = path.display().to_string();
                if let Err(e) = self.open(path) {
                    self.error = Some(format!("cannot open recording {name}: {e}"));
                    self.files = vec![].into_iter();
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
                    self.skipped += 1;
                    continue;
                }
                Ok(_) => {}
                // A segment still being written, or cut off by a crash, ends without its trailer.
                Err(e) => {
                    self.reader = None;
                    if e.kind() != ErrorKind::UnexpectedEof {
                        self.skipped += 1;
                        continue;
                    }
                }
            }
            let line = self.line.trim_ascii();
            if line.is_empty() {
                continue;
            }
            match self.decoder.read(line) {
                Ok(frame) => return Some(frame),
                Err(_) => self.skipped += 1,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        paper::{EVIDENCE, FrameMarket},
        replay::{
            RecorderConfig, TickRecorder, load_recording, prune_recordings, replay_strategy_json,
            unix_now_ms,
        },
    };
    use serde_json::{Value, json};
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
            identity,
        }
    }

    const OPEN: i64 = 1_798_326_000_000;
    const QUARTER: i64 = WINDOW_MS as i64;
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
                            v.market = Some(market.ticker.clone());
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

    /// Strategies that between them read every feed, wait out durations, average history and count
    /// updates. Each buys in ordinary conditions.
    fn strategies() -> Vec<String> {
        let input = |id: &str, source: &str, field: &str, side: bool| {
            let mut input = json!({ "id": id, "source": source, "field": field,
                "instrument": "btc_usd", "unit": "usd_per_btc" });
            if side {
                input["instrument"] = "current_contract".into();
                input["unit"] = "contract_cents".into();
                input["side"] = "selected_side".into();
            }
            input
        };
        let ask = || input("ask", "kalshi", "buyable_ask", true);
        let below = |cents: &str| {
            json!({ "type": "compare", "left": { "reference": "ask" }, "comparison": "at_most",
                "right": { "value": cents, "unit": "contract_cents" } })
        };
        let strategy = |inputs: Value, measurements: Value, side: &str, when: Value| {
            json!({ "format": 2, "name": "parity", "inputs": inputs, "measurements": measurements,
                "purchase_options": [
                    { "id": "buy", "side": { "type": "fixed", "side": side }, "when": when },
                ] })
            .to_string()
        };
        let mut opening = input("opening", "kalshi", "opening_reference", false);
        opening["instrument"] = "current_market".into();
        let gain = |comparison: &str, cents: &str| {
            json!({ "type": "compare", "left": { "reference": "position_gain" },
                "comparison": comparison, "right": { "value": cents, "unit": "contract_cents" } })
        };
        let selling = strategy(
            json!([ask(), input("bid", "kalshi", "bid", true)]),
            json!([]),
            "yes",
            json!({ "type": "held_for", "condition": below("70"), "duration_seconds": 2 }),
        );
        let mut selling: Value = serde_json::from_str(&selling).unwrap();
        selling["exits"] = json!([
            { "id": "take_profit", "when": { "type": "held_for", "duration_seconds": 3,
                "condition": gain("at_least", "4") } },
            { "id": "stop_loss", "when": gain("at_most", "-12") }]);
        vec![
            selling.to_string(),
            include_str!("../../../examples/learning.json").into(),
            include_str!("../../../examples/reversal-2tick.json").into(),
            strategy(
                json!([ask()]),
                json!([]),
                "yes",
                json!({ "type": "held_for", "condition": below("55"), "duration_seconds": 7 }),
            ),
            strategy(
                json!([
                    ask(),
                    input("coinbase", "coinbase", "last_trade", false),
                    input("index", "brti", "index_value", false)
                ]),
                json!([{ "id": "average", "operation": "rolling_average",
                    "of": { "reference": "coinbase" }, "lookback_seconds": 4 }]),
                "no",
                json!({ "type": "all", "conditions": [below("70"),
                    { "type": "compare", "left": { "reference": "index" },
                        "comparison": "less_than", "right": { "reference": "average" } }] }),
            ),
            strategy(
                json!([
                    ask(),
                    input("trade", "kalshi", "last_trade", true),
                    input("kraken", "kraken", "last_trade", false),
                    opening
                ]),
                json!([]),
                "yes",
                json!({ "type": "all", "conditions": [
                    { "type": "confirmed_updates", "condition": below("60"), "count": 3,
                        "count_input": "trade" },
                    { "type": "compare", "left": { "reference": "kraken" },
                        "comparison": "at_least", "right": { "reference": "opening" } }] }),
            ),
        ]
    }

    /// What a replay told the engine, and all it reports but its own clock and number of reads.
    fn outcome(strategy: &str, frames: &[Frame]) -> Value {
        let settings: Value = serde_json::from_str(include_str!(
            "../../../examples/paper-settings.example.json"
        ))
        .unwrap();
        let (_, outcome) = replay_strategy_json("s", "s", "s", strategy, &settings, frames);
        let mut outcome = serde_json::to_value(outcome).unwrap();
        for speed in ["elapsed_ms", "frames_replayed"] {
            outcome["report"].as_object_mut().unwrap().remove(speed);
        }
        for market in outcome["markets"].as_array_mut().unwrap() {
            let market = market.as_object_mut().unwrap();
            market.remove("settlement_recorded_at");
            if let Some(exit) = market.get_mut("exit").and_then(Value::as_object_mut) {
                exit.remove("recorded_at");
            }
        }
        outcome["evidence"] = EVIDENCE.take().into();
        outcome
    }

    /// Where two outcomes differ, as `path: left | right`.
    fn differences(path: &str, a: &Value, b: &Value, out: &mut Vec<String>) {
        match (a, b) {
            (Value::Object(a), Value::Object(b)) if a.len() == b.len() => {
                for (key, a) in a {
                    differences(&format!("{path}.{key}"), a, &b[key], out);
                }
            }
            (Value::Array(a), Value::Array(b)) if a.len() == b.len() => {
                for (n, (a, b)) in a.iter().zip(b).enumerate() {
                    differences(&format!("{path}[{n}]"), a, b, out);
                }
            }
            // An internal counter that also counts freshness renewals, whose timing may move by up
            // to a second. The observation numbers beside it are compared.
            _ if path.ends_with("transaction") => {}
            _ if a != b => {
                // Where two lists part, rather than all of both.
                let first = (a.as_array().zip(b.as_array())).map_or(0, |(a, b)| {
                    a.iter().zip(b).take_while(|(a, b)| a == b).count()
                });
                let part = |v: &Value| v.get(first).unwrap_or(v).clone();
                out.push(format!("{path} from {first}: {} | {}", part(a), part(b)));
            }
            _ => {}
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
        frames.iter().for_each(|f| recorder.record(f));
        assert_eq!(recorder.flush_and_stop().frames_dropped, 0);
    }
    fn segments(dir: &Path) -> Vec<PathBuf> {
        let mut files: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        files.sort();
        files
    }

    /// `METTEN_PARITY_SEEDS=40` with `--release` compares longer tapes, more seeds and every strategy.
    #[test]
    fn a_compact_tape_replays_exactly_like_every_frame_it_was_made_from() {
        let compare = |seed: u64| {
            let (mut traded, mut sold) = (0, 0);
            let mut differ = vec![];
            // A replay takes the engine seconds, so the ordinary run is a small sample.
            let (markets, picks) = if seed > 3 { (2, 2) } else { (1, 1) };
            let mut full = feed(Default::default(), seed * 7_919, markets);
            if seed % 3 != 1 {
                set_back(&mut full, seed);
            }
            let dir = record(&full, 20_000);
            assert!(segments(dir.path()).len() > 1);
            let (compact, info) = load_recording(dir.path()).unwrap();
            assert_eq!(info.skipped_corrupt_lines, 0);
            println!("seed {seed}: {} frames of {}", compact.len(), full.len());
            assert!(compact.len() < full.len());
            let all = strategies();
            for n in (0..picks).map(|n| (seed as usize - 1 + n) % all.len()) {
                let strategy = &all[n];
                let expected = outcome(strategy, &full);
                assert_eq!(expected["report"]["error"], Value::Null);
                traded += expected["report"]["markets_traded"].as_u64().unwrap();
                let markets = expected["markets"].as_array().unwrap();
                sold += markets.iter().filter(|m| m["reason"] == "exited").count();
                let path = format!("seed {seed} strategy {n}");
                differences(&path, &expected, &outcome(strategy, &compact), &mut differ);
            }
            (traded, sold, differ)
        };
        let seeds = std::env::var("METTEN_PARITY_SEEDS").map_or(3, |n| n.parse().unwrap());
        let (mut traded, mut sold) = (0, 0);
        let mut differ = vec![];
        for seeds in (1..=seeds).collect::<Vec<_>>().chunks(3) {
            std::thread::scope(|scope| {
                let runs: Vec<_> = (seeds.iter())
                    .map(|&seed| scope.spawn(move || compare(seed)))
                    .collect();
                for run in runs {
                    let (bought, exited, mut found) = run.join().unwrap();
                    traded += bought;
                    sold += exited;
                    differ.append(&mut found);
                }
            });
        }
        assert!(
            differ.is_empty(),
            "{} differences:\n{}",
            differ.len(),
            differ.join("\n")
        );
        println!("{traded} purchases and {sold} sales compared");
        assert!(traded >= 2 && sold >= 1, "{traded} purchases, {sold} sales");
    }

    /// Makes reads that only confirm a book and an index, and replays them for a run that buys once its 10 s average
    /// is ready. The ask leaves soon after, so a run set up from a later read buys nothing. Each
    /// read is its time after `OPEN`, how far the wall clock is ahead, and whether the feed was lost
    /// before it. The index is first heard at read `index_from`.
    fn average_run(
        reads: &[(i64, i64, bool)],
        index_from: usize,
        leaves: i64,
    ) -> (Vec<Frame>, impl Fn(&str, &Path) + use<>) {
        let compare = |reference: &str, comparison: &str, right: Value| {
            json!({ "type": "compare", "left": { "reference": reference },
                "comparison": comparison, "right": right })
        };
        let strategy = json!({ "format": 2, "name": "average", "inputs": [
                { "id": "ask", "source": "kalshi", "field": "buyable_ask",
                    "instrument": "current_contract", "unit": "contract_cents",
                    "side": "selected_side" },
                { "id": "index", "source": "brti", "field": "index_value",
                    "instrument": "btc_usd", "unit": "usd_per_btc" }],
            "measurements": [{ "id": "average", "operation": "rolling_average",
                "of": { "reference": "index" }, "lookback_seconds": 10 }],
            "purchase_options": [{ "id": "buy", "side": { "type": "fixed", "side": "yes" },
                "when": { "type": "all", "conditions": [
                    compare("ask", "at_most", json!({ "value": "55", "unit": "contract_cents" })),
                    compare("index", "at_least", json!({ "reference": "average" }))] } }] })
        .to_string();
        let market = FrameMarket {
            ticker: "KXBTC15M-0".into(),
            contract: "KXBTC15M-0".into(),
            open_utc: OPEN,
            verified: true,
            opening: None,
        };
        let left = reads.iter().position(|r| r.0 >= leaves).unwrap();
        let frames: Vec<_> = (reads.iter().enumerate())
            .map(|(n, &(after, ahead, lost))| {
                let now = OPEN + after;
                let cents = if after < leaves { 40 } else { 80 };
                let asks =
                    [(Side::Yes, cents), (Side::No, 101 - cents)].map(|(side, cents)| FrameValue {
                        side: Some(side),
                        market: Some(market.ticker.clone()),
                        quantity: decimal(9_000_000),
                        ..value(
                            Source::Kalshi,
                            "buyable_ask",
                            cents * 1_000_000,
                            String::new(),
                        )
                    });
                let book = (now, BOOK, asks.to_vec());
                let mut frame = Frame {
                    read_utc: now + ahead,
                    now_utc: now,
                    open: [true; 4],
                    epochs: [1; 6],
                    lost: [lost; 6],
                    markets: vec![market.clone()],
                    ..Default::default()
                };
                if n == 0 || lost {
                    frame.metadata = vec![(now, market.clone())];
                }
                if n == left {
                    frame.changes = vec![book.clone()];
                }
                frame.seeds = vec![book];
                frame.confirmations = vec![(now, BOOK)];
                if n >= index_from {
                    let index = value(Source::Brti, "index_value", 49_000_000_000, "1".into());
                    frame.seeds.push((now, BRTI, vec![index]));
                    frame.confirmations.push((now, BRTI));
                }
                for &(utc, stream) in &frame.confirmations {
                    frame.heard_utc[stream] = Some(utc);
                }
                frame
            })
            .collect();
        let expected = outcome(&strategy, &frames);
        assert_eq!(expected["report"]["full_fills"], 1);
        let compare = move |name: &str, dir: &Path| {
            let (compact, _) = load_recording(dir).unwrap();
            let mut differ = vec![];
            differences(name, &expected, &outcome(&strategy, &compact), &mut differ);
            assert!(differ.is_empty(), "{}", differ.join("\n"));
        };
        (frames, compare)
    }
    fn buys_the_same(name: &str, reads: &[(i64, i64, bool)], index_from: usize, leaves: i64) {
        let (frames, compare) = average_run(reads, index_from, leaves);
        // As one segment, and as one for each second.
        for segment_bytes in [1 << 20, 100] {
            let dir = record(&frames, segment_bytes);
            let (compact, _) = load_recording(dir.path()).unwrap();
            assert!(compact.len() * 2 < frames.len(), "{} kept", compact.len());
            compare(name, dir.path());
        }
    }

    /// A run counts from the wall clock, which may be ahead of the reads: it sets up from the first
    /// read to reach that time.
    #[test]
    fn a_run_that_starts_by_a_clock_ahead_buys_the_same() {
        let reads: Vec<_> = (-3_000..8_000).map(|at| (at, 100, false)).collect();
        buys_the_same("ahead", &reads, 0, 7_300);
    }

    /// A clock set back: a run ignores the reads until one reaches its latest time again, and
    /// starts over from that one.
    #[test]
    fn a_run_whose_clock_was_set_back_buys_the_same() {
        let reads = |spans: &[(i64, i64)], lost: bool| {
            let mut reads = vec![];
            for (n, &(from, to)) in spans.iter().enumerate() {
                let times = (from..to).step_by(10);
                reads.extend(times.map(|at| (at, 0, lost && n > 0 && at == from)));
            }
            reads
        };
        let once = [(-8_000, -4_000), (-6_500, 7_500)];
        buys_the_same("lost", &reads(&once, true), 0, 6_300);
        buys_the_same("not lost", &reads(&once, false), 0, 6_300);
        // The run starts while the clock is behind, then the clock is set back again: the run is
        // waiting for a time the feed had passed long before.
        let twice = [(-8_000, -4_000), (-7_500, -5_000), (-5_800, 7_500)];
        buys_the_same("twice", &reads(&twice, true), 430, 5_300);

        // The recorder restarts while the clock is behind.
        let (frames, compare) = average_run(&reads(&once, true), 0, 6_300);
        let dir = record(&frames[..400], 1 << 20);
        let written = Duration::from_millis(frames[399].now_utc as u64);
        date(&segments(dir.path())[0], written);
        record_in(dir.path(), &frames[400..], 1 << 20);
        compare("restarted", dir.path());
    }

    /// Dates a file as last written `at` after 1970.
    fn date(path: &Path, at: Duration) {
        let file = File::options().append(true).open(path).unwrap();
        file.set_modified(std::time::UNIX_EPOCH + at).unwrap();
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
            date(&first, Duration::from_millis(ahead));
            for part in frames[200..].chunks(100) {
                record_in(dir.path(), part, 1 << 20);
            }
            let (read, _) = load_recording(dir.path()).unwrap();
            let read: Vec<_> = read.iter().map(|f| f.now_utc).collect();
            assert!(read.is_sorted() && read[0] == frames[0].now_utc, "{name}");
            // The later segments keep every read until the first one's time, but not for a year.
            assert_eq!(read.len() > 200, name == "a minute", "{}", read.len());
            let files = segments(dir.path());
            let total: u64 = files.iter().map(|f| fs::metadata(f).unwrap().len()).sum();
            prune_recordings(dir.path(), total - 1, Duration::MAX, None);
            assert!(!first.exists() && segments(dir.path()).len() == 2, "{name}");
        }
    }

    #[test]
    fn every_line_reads_back_as_the_frame_written_and_a_segment_needs_no_other() {
        let btc = feed(Default::default(), 11, 1);
        let eth = feed(MarketSeries::find("KXETH15M").unwrap(), 12, 1);
        let mut frames: Vec<_> = btc.into_iter().chain(eth).collect();
        frames.sort_by_key(|f| f.now_utc);
        let (mut encoder, mut decoder) = (Encoder::default(), Decoder::default());
        let (mut deltas, mut bytes, mut whole_bytes) = (0, 0, 0);
        for frame in &frames {
            let line = encoder.line(frame).unwrap();
            let read = decoder.read(line.trim_ascii()).unwrap();
            assert_eq!(whole(&read), whole(frame));
            deltas += usize::from(line.starts_with(DELTA_PREFIX));
            bytes += line.len();
            whole_bytes += whole(frame).len();
        }
        assert!(
            deltas * 10 > frames.len() * 9,
            "{deltas} of {}",
            frames.len()
        );
        assert!(bytes * 5 < whole_bytes, "{bytes} of {whole_bytes}");

        let dir = record(&frames, 20_000);
        let files = segments(dir.path());
        assert!(files.len() > 2);
        let (all, _) = load_recording(dir.path()).unwrap();
        let mut alone = 0;
        for file in &files {
            let (frames, info) = load_recording(file).unwrap();
            assert_eq!(info.skipped_corrupt_lines, 0);
            for (a, b) in frames.iter().zip(&all[alone..]) {
                assert_eq!(whole(a), whole(b));
            }
            alone += frames.len();
        }
        assert_eq!(alone, all.len());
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
        let mut frames = Lines::Files(vec![path]).frames();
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

    #[test]
    fn quiet_reads_are_dropped_but_never_one_beside_an_interruption() {
        let kept = |frames: &[Frame]| {
            let mut thinner = Thinner::default();
            let kept = frames.iter().flat_map(|f| thinner.push(f.clone()));
            let kept: Vec<_> = kept.collect();
            let last = thinner.finish();
            let index = |f: &Frame| frames.iter().position(|x| x.now_utc == f.now_utc).unwrap();
            assert!(last.iter().all(|f| index(f) == frames.len() - 1));
            kept.iter().map(index).collect::<Vec<_>>()
        };
        let quiet = steady(400, 10);
        let start: Vec<_> = (0..=16).collect();
        let once_a_second = [start, vec![116, 216, 316]].concat();
        assert_eq!(kept(&quiet), once_a_second);

        // The first read a strategy could start on is kept, and the reads it sets up in.
        let mut frames = quiet.clone();
        for f in &mut frames[150..] {
            f.heard_utc[BOOK] = Some(f.now_utc);
        }
        let from: Vec<_> = (150..=166).collect();
        assert_eq!(
            kept(&frames),
            [&once_a_second[..18], &from, &[266, 366]].concat()
        );

        // A run counts from the wall clock, so with that ahead it sets up from a later read.
        let mut frames = quiet.clone();
        frames.iter_mut().for_each(|f| f.read_utc += 1_500);
        let begin: Vec<_> = (149..=166).collect();
        assert_eq!(
            kept(&frames),
            [&once_a_second[..18], &begin, &[266, 366]].concat()
        );

        // It may do that in the next segment.
        let mut frames = quiet.clone();
        frames[0].read_utc += 1_500;
        let mut thinner = Thinner::default();
        frames[..100]
            .iter()
            .for_each(|f| drop(thinner.push(f.clone())));
        thinner.finish();
        let mut later = frames[100..].iter().flat_map(|f| thinner.push(f.clone()));
        assert!(later.any(|f| f.now_utc == frames[150].now_utc));

        // A clock set back: every read is kept until one is past where it was, in a new segment too.
        let mut frames = quiet.clone();
        for f in &mut frames[200..] {
            f.now_utc -= 995;
            f.read_utc -= 995;
            f.confirmations[0].0 -= 995;
        }
        let mut thinner = Thinner::default();
        let mut thin = |frames: &[Frame]| {
            let kept = frames.iter().flat_map(|f| thinner.push(f.clone()));
            let mut kept: Vec<_> = kept.collect();
            kept.extend(thinner.finish());
            kept.len()
        };
        thin(&frames[..260]);
        // Read 299 is 1 ms past read 199.
        assert_eq!(thin(&frames[260..300]), 40);
        assert_eq!(thin(&frames[300..400]), 17 + 1);

        // So is one that shows a new value, or that the result reader has been round.
        let mut frames = quiet.clone();
        for f in &mut frames[140..] {
            let trade = value(Source::Kraken, "last_trade", 5, "1".into());
            f.seeds = vec![(f.now_utc, KRAKEN, vec![trade])];
        }
        frames[180..].iter_mut().for_each(|f| f.rotated = true);
        let mut thinner = Thinner::default();
        let compact: Vec<_> = frames
            .iter()
            .flat_map(|f| thinner.push(f.clone()))
            .collect();
        for n in [140, 180] {
            assert!(
                compact.iter().any(|f| f.now_utc == frames[n].now_utc),
                "read {n} dropped"
            );
        }

        // What only a dropped read confirmed is still told, at its own time.
        let mut frames = quiet.clone();
        let told = (frames[190].now_utc, KRAKEN);
        frames[30].confirmations.push((told.0 - 1_600, KRAKEN));
        frames[190].confirmations.push((told.0 - 800, KRAKEN));
        let mut thinner = Thinner::default();
        let mut compact = frames.iter().flat_map(|f| thinner.push(f.clone()));
        let next = compact.find(|f| f.now_utc >= told.0).unwrap();
        assert!(next.now_utc > told.0 && next.confirmations.contains(&(told.0 - 800, KRAKEN)));

        // A stream heard again after most of the freshness limit: both ends of the gap are exact.
        let mut frames = steady(700, 10);
        for (n, f) in frames.iter_mut().enumerate() {
            let heard = if n < 650 { OPEN + 60_000 } else { f.now_utc };
            f.confirmations.push((heard, KRAKEN));
        }
        let ends: Vec<_> = (649..=666).collect();
        assert!(kept(&frames).ends_with(&ends));

        let market = FrameMarket {
            ticker: "KXBTC15M-0".into(),
            contract: "KXBTC15M-0".into(),
            open_utc: OPEN,
            verified: true,
            opening: None,
        };
        // Frame 150 would be dropped, as would 149 before it and those after it.
        let at = 150;
        let now = quiet[at].now_utc;
        type Change = Box<dyn Fn(&mut Frame)>;
        let once: Vec<(&str, Change)> = vec![
            ("lost", Box::new(|f| f.lost[TRADES] = true)),
            ("metadata", {
                let market = market.clone();
                Box::new(move |f| f.metadata = vec![(f.now_utc, market.clone())])
            }),
            (
                "late",
                Box::new(move |f| {
                    let trade = value(Source::Coinbase, "last_trade", 1, "1".into());
                    f.changes = vec![(now - 11, COINBASE, vec![trade])];
                }),
            ),
        ];
        let lasting: Vec<(&str, Change)> = vec![
            ("access", Box::new(|f| f.open[1] = false)),
            ("epoch", Box::new(|f| f.epochs[TRADES] = 2)),
            (
                "market",
                Box::new(move |f| f.markets = vec![market.clone()]),
            ),
            (
                "result",
                Box::new(|f| f.results = vec![("KXBTC15M-0".into(), Side::Yes, OPEN, OPEN)]),
            ),
            (
                "first heard",
                Box::new(|f| f.confirmations.push((f.now_utc, KRAKEN))),
            ),
            (
                "gap",
                Box::new(|f| {
                    f.now_utc += 1_000;
                    f.confirmations[0].0 += 1_000;
                }),
            ),
            ("next quarter", Box::new(|f| f.now_utc += QUARTER - 60_500)),
            (
                "silence",
                Box::new(move |f| f.confirmations[0].0 = now - 10),
            ),
        ];
        let cases = once
            .iter()
            .map(|c| (c, at + 1))
            .chain(lasting.iter().map(|c| (c, 400)));
        for ((name, change), until) in cases {
            let mut frames = quiet.clone();
            if *name == "next quarter" {
                // Crossed by an ordinary step, not a jump.
                for f in &mut frames {
                    let shift = OPEN + QUARTER - now;
                    f.now_utc += shift;
                    f.confirmations[0].0 += shift;
                }
            } else {
                frames[at..until].iter_mut().for_each(change);
            }
            // Silence is an interruption once it reaches the freshness limit.
            let (frames, at) = if *name == "silence" {
                let mut frames = steady(1_400, 10);
                frames[at..].iter_mut().for_each(change);
                (frames, at - 1 + (HEARD_MS / 10) as usize)
            } else {
                (frames, at)
            };
            let kept = kept(&frames);
            for n in at - 1..=at + 16 {
                assert!(
                    kept.contains(&n),
                    "{name}: frame {n} dropped, kept {kept:?}"
                );
            }
            assert!(
                !kept.contains(&(at - 2)) && !kept.contains(&(at + 17)),
                "{name}: {kept:?}"
            );
        }
    }
}
