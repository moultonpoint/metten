//! The sole native source writer and its owned provider service; no financial run.
use super::*;
use std::collections::BTreeMap;

pub(crate) const MARKET_STREAMS: [metten_engine::sources::Stream; 3] = [
    metten_engine::sources::Stream::Book,
    metten_engine::sources::Stream::Trades,
    metten_engine::sources::Stream::Metadata,
];
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct ScheduleLoss {
    pub epoch: Option<i64>,
    pub reason: metten_engine::sources::Unavailable,
    pub terminal: bool,
}
/// Runs only on the existing owned native worker. It owns no financial run.
#[derive(Clone, Copy)]
struct DesiredSources {
    enabled: [bool; 4],
    revocations: [u64; 4],
}
pub struct SourceWorker {
    pub(super) state: metten_engine::sources::SourceState,
    kalshi: kalshi::Kalshi,
    coinbase: coinbase::Coinbase,
    kraken: kraken::Kraken,
    pub(super) memory: memory::Memory,
    tickers: Vec<String>,
    requirements: Arc<[metten_engine::strategy::SourceRequirement]>,
    details: Arc<[Option<wire::Details>; 6]>,
    market_details: Arc<BTreeMap<String, [Option<wire::Details>; 2]>>,
    schedule: watch::Sender<Option<ScheduleLoss>>,
    worker_signal: Option<watch::Sender<bool>>,
    number: u64,
    at: u64,
    epoch: Instant,
    epoch_utc_ms: i64,
    links: [Option<(Fence, u64)>; 3],
    pub(super) controls: [Option<mpsc::Sender<Control>>; 3],
    command_id: u32,
    gates: [Arc<AtomicU64>; 6],
    book_sid: Option<u32>,
    trade_sid: Option<u32>,
    progress: Option<watch::Sender<transport::Progress>>,
    /// Not read: disabled, or stopped by a failure until the next connection.
    blocked: [bool; 6],
    /// Stopped because Kalshi refused access: stays blocked across connections.
    refused: [bool; 6],
    index_requested: bool,
    enabled: [bool; 4],
    failed_links: [Option<Fence>; 3],
    seen_revocations: [u64; 4],
    sids: [Option<u32>; 6],
    #[cfg(test)]
    pub(super) lease: Option<u64>,
    /// How long the worker is held up before it publishes each view.
    #[cfg(test)]
    publish_delay: Duration,
    paper: Arc<std::sync::Mutex<Paper>>,
    _base_charge: Arc<tokio::sync::OwnedSemaphorePermit>,
}
/// Accepted changes a stream may hold for the observed paper run between its reads.
const PAPER_CHANGES: usize = 128;
/// The limit of Kalshi trades and of Kraken, one record per trade: 2.4 times the largest burst
/// measured between two reads, 213 Kalshi trades in 40 ms (issue #99, fourth live run). Kraken's
/// largest was 180 in 58 ms (issue #177).
const PAPER_TRADE_CHANGES: usize = 512;
/// The order book's own limit. A full queue is a feed loss, so it holds the 10-second dead-reader
/// window at 330 changes a second, the top of the observed all-source average (issue #99).
pub const PAPER_BOOK_CHANGES: usize = 3_300;
/// Reserved per buffered book change: four readings with a ticker of at most 128 bytes and a
/// `sid:seq` identity, plus its queue and read slots.
const PAPER_BOOK_CHANGE_BYTES: usize = 1536;
const _: () = assert!(
    4 * (std::mem::size_of::<crate::paper::FrameValue>() + 128 + 48) + 56
        <= PAPER_BOOK_CHANGE_BYTES
);
/// Reserved per buffered change: at most four readings, each with bounded text.
const PAPER_CHANGE_BYTES: usize = 2048;
/// A reader silent this long has stopped: the buffer is released and every stream marked lost.
const PAPER_READER: Duration = Duration::from_secs(10);
/// Quiet book receipts keep one timestamp per millisecond, separately from quote changes.
const PAPER_BOOK_RECEIPTS: usize = PAPER_READER.as_millis() as usize + 1;
/// Quiet receipts allow growth of both their timestamps and the confirmations built from them.
/// About 8.2 MiB in all (each 512-trade queue adds 0.75 MiB); a read briefly holds two, 16.4 MiB of
/// the adapters' 64 MiB. With three sockets and their readers, both books, decoder scratch,
/// discovery and views, every bounded charge at once is 47.9 MiB; eight full raw slots on top (55.9
/// MiB) still fit.
const PAPER_QUEUE_BYTES: usize = (3 * PAPER_CHANGES + 2 * PAPER_TRADE_CHANGES) * PAPER_CHANGE_BYTES
    + PAPER_BOOK_CHANGES * PAPER_BOOK_CHANGE_BYTES
    + 64 * PAPER_BOOK_RECEIPTS;
/// What an observed paper run reads beside the published view, under one lock with the worker.
#[derive(Default)]
pub struct Paper {
    /// Markets whose final results the run wants, in a fair read order, and how many reads were
    /// tried since that list last changed.
    wanted: Vec<(String, i64)>,
    tried: Vec<(String, i64)>,
    /// Final results read after close: (market, winner, provider close UTC ms).
    found: Vec<(String, metten_engine::strategy::Side, i64, i64)>,
    confirmations: Vec<(u64, usize)>,
    quiet_book_receipts: Vec<u64>,
    metadata: Vec<(u64, crate::paper::FrameMarket)>,
    markets: BTreeMap<String, (u64, crate::paper::FrameMarket)>,
    values: Vec<(u64, usize, crate::paper::FrameValue)>,
    pending: BTreeMap<u64, Instant>,
    /// The last published read's time (worker ms): a later read never steps back behind it.
    through: u64,
    receipt_id: u64,
    epoch_utc_ms: Option<i64>,
    reader: std::sync::Weak<PaperReader>,
    reader_id: u64,
    /// Per stream, the last frame proving it connected and in sequence (decision 7), in worker ms;
    /// for Coinbase only a heartbeat naming the last trade counts.
    heard: [Option<u64>; 6],
    /// Every accepted change since the last read, oldest first, with its receipt (worker ms); at
    /// most `PAPER_CHANGES` per stream (`PAPER_BOOK_CHANGES` for the order book and
    /// `PAPER_TRADE_CHANGES` for Kalshi trades and Kraken).
    changes: Vec<(u64, usize, Vec<crate::paper::FrameValue>)>,
    counts: [usize; 6],
    /// Per stream, the records refused since the last read; the next read logs the loss with them.
    refused: [usize; 6],
    /// A stream dropped a change (overflow), the reader stopped or the clock was rebased since the
    /// last read.
    lost: [bool; 6],
    /// Streams the reader's rules do not read: their changes are not queued for it.
    unread: [bool; 6],
    /// Who reads, for the loss lines: the streams a strategy uses, and whether the frames are also
    /// recorded.
    strategy: [bool; 6],
    recorder: bool,
    series: &'static str,
    /// View fences for rollovers or scoped absence, without a lost paper stream.
    view_revocations: [u64; 6],
    /// The stream counters the last read that took changes reported.
    read_epochs: Option<[u64; 6]>,
    /// While an observed run reads changes: the buffer's reservation and the last read.
    listening: Option<(Arc<tokio::sync::OwnedSemaphorePermit>, Instant)>,
    /// Wakes the thread that last read changes as soon as new ones are queued.
    wake: Option<Arc<IntakeWake>>,
    /// How Kalshi last failed its provider task, and whether it had refused anything on its last
    /// connection: together they tell an outage from a refusal (issue #142).
    kalshi_link: Link,
    kalshi_refused: bool,
    /// Kalshi's last list of markets was read and none is open, as in its weekly closure.
    kalshi_closed: bool,
    /// The last read of a wanted result was refused or unreadable, not just early.
    result_unread: bool,
    /// Every loss and connection line logged for this series.
    #[cfg(test)]
    logged: Vec<String>,
    /// Runs once inside the next read, after it checked its view and before it takes anything.
    #[cfg(test)]
    during_read: Option<Box<dyn FnOnce() + Send>>,
}
/// What the Kalshi provider task last met. Only a task that will connect again says other than
/// `Answered`: a wait without a limit must be one that can end.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Link {
    /// Kalshi answered, or no task is asking it.
    #[default]
    Answered,
    /// The network ended an open connection, or Kalshi fell silent on it.
    Lost,
    /// A new connection was tried and got no answer, or a server error.
    Unreachable,
}
/// The playback owns its buffer subscription; final drop releases it even on a quiet feed.
pub struct PaperReader {
    paper: Arc<std::sync::Mutex<Paper>>,
    id: u64,
}
impl PaperReader {
    /// The run reads only these streams. A busy stream it does not read (Kalshi trades, 8 of the
    /// acceptance run's 9 full queues) then takes no queue slot and none of its reader's time.
    pub fn reads(&self, streams: [bool; 6]) {
        if let Ok(mut paper) = self.paper.lock()
            && paper.reader_id == self.id
        {
            paper.unread = streams.map(|read| !read);
            paper.strategy = streams;
        }
    }
    /// A shared reader: strategies use `strategies`, and with `recorder` every stream is recorded.
    pub fn shared(&self, strategies: [bool; 6], recorder: bool) {
        if let Ok(mut paper) = self.paper.lock()
            && paper.reader_id == self.id
        {
            paper.unread = strategies.map(|read| !read && !recorder);
            paper.strategy = strategies;
            paper.recorder = recorder;
        }
    }
    /// What this one run reads is also recorded.
    pub fn recorded(&self) {
        if let Ok(mut paper) = self.paper.lock()
            && paper.reader_id == self.id
        {
            paper.recorder = true;
        }
    }
}
impl Drop for PaperReader {
    fn drop(&mut self) {
        if let Ok(mut paper) = self.paper.lock()
            && paper.reader_id == self.id
        {
            paper.reset_reader();
        }
    }
}
/// Holds back the published paper clock from receipt until decoding (or cancellation) completes.
pub(super) struct PaperReceipt {
    paper: Arc<std::sync::Mutex<Paper>>,
    id: u64,
}
impl PaperReceipt {
    pub(super) fn begin(paper: &Arc<std::sync::Mutex<Paper>>) -> Result<(Self, Instant), Failure> {
        let mut state = paper.lock().map_err(|_| Failure::Stopped)?;
        if state.pending.len() >= RAW_SLOTS + 4 {
            return Err(Failure::Capacity);
        }
        let received = Instant::now();
        state.receipt_id = state.receipt_id.checked_add(1).ok_or(Failure::Capacity)?;
        let id = state.receipt_id;
        state.pending.insert(id, received);
        Ok((
            Self {
                paper: paper.clone(),
                id,
            },
            received,
        ))
    }
}
impl Drop for PaperReceipt {
    fn drop(&mut self) {
        if let Ok(mut state) = self.paper.lock() {
            state.pending.remove(&self.id);
        }
    }
}
impl Paper {
    fn reset_reader(&mut self) {
        self.listening = None;
        self.clear_changes();
        self.lost = [false; 6];
        self.unread = [false; 6];
        self.strategy = [false; 6];
        self.recorder = false;
        self.read_epochs = None;
    }
    /// Who loses what these streams carried.
    fn readers(&self, streams: &[metten_engine::sources::Stream]) -> &'static str {
        let any = |used: &dyn Fn(usize) -> bool| streams.iter().any(|s| used(*s as usize));
        match (
            any(&|s| self.strategy[s]),
            self.recorder && any(&|s| !self.unread[s]),
        ) {
            (true, true) => "strategy and recorder",
            (true, false) => "strategy",
            (false, true) => "recorder",
            (false, false) => "no reader",
        }
    }
    /// Logs one loss of `streams`, naming the series and who was reading them.
    fn log_loss(&self, streams: &[metten_engine::sources::Stream], why: std::fmt::Arguments) {
        print_loss(self.series, self.readers(streams), why);
    }
    /// Kalshi's outage, for a view that shows it disconnected. A lost connection on which Kalshi
    /// refused something is no outage until a new one fails: replacing it is part of the refusal.
    fn outage(&self) -> Option<crate::paper::Outage> {
        use crate::paper::Outage;
        match (self.kalshi_link, self.kalshi_refused) {
            (Link::Lost | Link::Unreachable, false) => Some(Outage::Clean),
            (Link::Unreachable, true) => Some(Outage::AfterRefusal),
            _ => None,
        }
    }
    fn clear_changes(&mut self) {
        self.changes.clear();
        self.confirmations.clear();
        self.quiet_book_receipts = Vec::new();
        self.metadata.clear();
        self.counts = [0; 6];
        self.refused = [0; 6];
    }
    fn record_markets(
        &mut self,
        snapshot: &metten_engine::sources::SourceSnapshot,
        at: u64,
        epoch: i64,
    ) {
        use metten_engine::strategy::BindingScope;
        self.markets.retain(|ticker, _| {
            snapshot
                .markets
                .iter()
                .any(|m| &m.descriptor.market_id == ticker)
        });
        for market in &snapshot.markets {
            let descriptor = &market.descriptor;
            let opening = snapshot.bindings.iter().find_map(|b| {
                (b.requirement.field == "opening_reference"
                    && matches!(&b.binding.scope,
                    BindingScope::Market { market_id } if market_id == &descriptor.market_id))
                .then_some(b.value)
                .flatten()
            });
            let value = crate::paper::FrameMarket {
                ticker: descriptor.market_id.clone(),
                contract: descriptor.contract_id.clone(),
                open_utc: epoch.saturating_add(descriptor.open_ms),
                verified: market.verified,
                opening,
            };
            self.markets
                .insert(descriptor.market_id.clone(), (at, value.clone()));
            if self.claim(metten_engine::sources::Stream::Metadata as usize) {
                self.metadata.push((at, value));
            }
        }
    }
    fn reader_listening(&mut self) -> bool {
        if self
            .listening
            .as_ref()
            .is_some_and(|(_, read)| read.elapsed() > PAPER_READER)
        {
            self.listening = None;
            self.clear_changes();
            self.lose_all("reader silent for 10 s");
        }
        self.listening.is_some()
    }
    /// Every stream is lost for the run's next read; logged once per loss like `overflow`.
    fn lose_all(&mut self, reason: &str) {
        self.mark_lost(
            &metten_engine::sources::STREAMS,
            format_args!("all streams, {reason}"),
        );
    }
    /// `streams` failed at their provider: their last prices are over too. A read before the worker
    /// revokes its view would otherwise still hand them over, as after a mere full queue.
    fn lose(&mut self, streams: &[metten_engine::sources::Stream], why: std::fmt::Arguments) {
        self.forget_values(streams);
        self.mark_lost(streams, why);
    }
    fn forget_values(&mut self, streams: &[metten_engine::sources::Stream]) {
        self.values
            .retain(|(_, stream, _)| !streams.iter().any(|s| *s as usize == *stream));
    }
    /// `streams` are lost for the run's next read, logged once with `why`.
    fn mark_lost(&mut self, streams: &[metten_engine::sources::Stream], why: std::fmt::Arguments) {
        if streams.iter().any(|s| !self.lost[*s as usize]) {
            #[cfg(test)]
            self.logged.push(why.to_string());
            self.log_loss(streams, why);
        }
        for s in streams {
            self.lost[*s as usize] = true;
        }
    }
    /// `streams` are read no more on this connection. Logged even when they were already lost.
    fn stop_streams(
        &mut self,
        streams: &[metten_engine::sources::Stream],
        why: std::fmt::Arguments,
    ) {
        self.forget_values(streams);
        #[cfg(test)]
        self.logged.push(why.to_string());
        self.log_loss(streams, why);
        for s in streams {
            self.lost[*s as usize] = true;
        }
    }
    /// A provider's failure loses its streams, with the adapter's code; a stop is not a failure.
    pub(super) fn lose_provider(&mut self, provider: Provider, at: &str, error: Failure) {
        if error != Failure::Stopped {
            self.lose(
                provider_streams(provider),
                format_args!("{provider:?} disconnected ({at}): {error:?}"),
            );
        }
    }
    /// Called after each publication, so the woken reader's horizon includes what was queued.
    fn wake_reader(&self) {
        if (!self.changes.is_empty() || !self.metadata.is_empty())
            && let Some(wake) = &self.wake
        {
            std::task::Wake::wake_by_ref(wake);
        }
    }
    /// A full queue is a feed loss, never a silent skip: the run's reader sees `lost`, and its next
    /// read logs it with every record that arrived meanwhile.
    fn overflow(&mut self, stream: usize) {
        self.refused[stream] += 1;
        self.lost[stream] = true;
    }
    /// Claims a slot for one accepted change on `stream` while a run reads; overflow is a loss.
    fn claim(&mut self, stream: usize) -> bool {
        if !self.reader_listening() || self.unread[stream] {
            return false;
        }
        let limit = match metten_engine::sources::STREAMS[stream] {
            metten_engine::sources::Stream::Book => PAPER_BOOK_CHANGES,
            metten_engine::sources::Stream::Trades | metten_engine::sources::Stream::Kraken => {
                PAPER_TRADE_CHANGES
            }
            _ => PAPER_CHANGES,
        };
        if self.counts[stream] == limit {
            self.overflow(stream);
            return false;
        }
        self.counts[stream] += 1;
        true
    }
    fn confirm_quiet_book(&mut self, receipt: u64) {
        if !self.reader_listening() || self.quiet_book_receipts.last() == Some(&receipt) {
            return;
        }
        if self.quiet_book_receipts.len() == PAPER_BOOK_RECEIPTS {
            self.overflow(metten_engine::sources::Stream::Book as usize);
            return;
        }
        self.quiet_book_receipts.push(receipt);
    }
}
impl SourceWorker {
    pub fn new(
        state: metten_engine::sources::SourceState,
        memory: memory::Memory,
    ) -> Result<Self, Failure> {
        let base_charge = memory.reserve(64 * 1024)?;
        let _initial_view_charge = memory.reserve(256 * 1024)?;
        let view = state.snapshot(0).map_err(|_| Failure::InvalidRequest)?;
        let requirements = state.requirements().into();
        let asset = state.series().asset;
        let series = state.series().ticker;
        let tickers = view
            .markets
            .iter()
            .map(|m| m.descriptor.market_id.clone())
            .collect();
        Ok(Self {
            state,
            details: Arc::default(),
            market_details: Arc::default(),
            schedule: watch::channel(None).0,
            _base_charge: Arc::new(base_charge),
            worker_signal: None,
            kalshi: kalshi::Kalshi::new(memory.clone(), asset),
            coinbase: coinbase::Coinbase::new(asset),
            kraken: kraken::Kraken::new(asset),
            memory,
            tickers,
            requirements,
            number: 0,
            at: 0,
            epoch: Instant::now(),
            epoch_utc_ms: utc_now_ms()?,
            links: std::array::from_fn(|_| None),
            failed_links: std::array::from_fn(|_| None),
            controls: std::array::from_fn(|_| None),
            command_id: 100,
            gates: std::array::from_fn(|_| Arc::new(AtomicU64::new(1))),
            book_sid: None,
            trade_sid: None,
            progress: None,
            blocked: [false; 6],
            refused: [false; 6],
            index_requested: false,
            enabled: [true; 4],
            seen_revocations: [0; 4],
            sids: [None; 6],
            #[cfg(test)]
            lease: None,
            #[cfg(test)]
            publish_delay: Duration::ZERO,
            paper: Arc::new(std::sync::Mutex::new(Paper {
                series,
                ..Paper::default()
            })),
        })
    }
    /// A frame accepted by transport now and still decoding, until the returned value drops.
    #[cfg(test)]
    pub fn receiving(&self) -> impl Sized + use<> {
        PaperReceipt::begin(&self.paper).unwrap().0
    }
    #[cfg(test)]
    pub fn tokens(&self) -> [metten_engine::sources::StreamToken; 6] {
        metten_engine::sources::STREAMS.map(|s| self.state.token(s))
    }
    pub fn snapshot(&self, at: u64) -> Result<SourceView, Failure> {
        if self.schedule.borrow().is_some() {
            return Err(Failure::Stopped);
        }
        if self
            .gates
            .iter()
            .any(|g| g.load(Ordering::SeqCst) == u64::MAX)
        {
            return Err(Failure::Capacity);
        }
        let charge = self.memory.reserve(256 * 1024)?;
        Ok(SourceView {
            series: self.state.series(),
            requirements: self.requirements.clone(),
            blocked: self.blocked,
            refused: self.refused,
            enabled: self.enabled,
            failures: std::array::from_fn(|i| {
                self.links[i]
                    .as_ref()
                    .map(|(f, _)| f)
                    .or(self.failed_links[i].as_ref())
                    .and_then(|f| f.cause.lock().ok().and_then(|cause| *cause))
            }),
            revocations: self.seen_revocations,
            details: self.details.clone(),
            market_details: self.market_details.clone(),
            schedule: self.schedule.clone(),
            epoch_utc_ms: self.epoch_utc_ms,
            worker_signal: self.worker_signal.clone(),
            snapshot: self
                .state
                .snapshot(at)
                .map_err(|_| Failure::InvalidRequest)?,
            fences: self.links.clone(),
            paper: {
                let mut paper = self.paper.lock().map_err(|_| Failure::Stopped)?;
                paper.epoch_utc_ms = Some(self.epoch_utc_ms);
                self.paper.clone()
            },
            memory: self.memory.clone(),
            epoch: self.epoch,
            epochs: self.gates.each_ref().map(|g| g.load(Ordering::SeqCst)),
            gates: self.gates.clone(),
            _charge: charge,
        })
    }
    pub fn connection(
        &mut self,
        provider: Provider,
        token: metten_engine::sources::StreamToken,
        state: metten_engine::sources::Connection,
        at: u64,
    ) -> Result<metten_engine::sources::SourceEffect, Failure> {
        let stream = match provider {
            Provider::Kalshi => metten_engine::sources::Stream::Book,
            Provider::Coinbase => metten_engine::sources::Stream::Coinbase,
            Provider::Kraken => metten_engine::sources::Stream::Kraken,
        };
        if token != self.state.token(stream) {
            return Err(Failure::Stopped);
        }
        if state == metten_engine::sources::Connection::Open {
            self.failed_links[provider.index()] = None;
            // What stopped a stream may have passed: a new connection subscribes it again, unless
            // it is disabled or access was refused (issue #163).
            for stream in provider_streams(provider) {
                let i = *stream as usize;
                self.blocked[i] = !self.enabled[stream.source() as usize] || self.refused[i];
            }
        } else {
            // Keep the existing fence's cause after active-link cleanup, not a second mutable reason.
            self.failed_links[provider.index()] = self.links[provider.index()]
                .as_ref()
                .filter(|(f, _)| f.cause.lock().is_ok_and(|cause| cause.is_some()))
                .map(|(f, _)| f.clone());
            for stream in provider_streams(provider) {
                self.sids[*stream as usize] = None;
            }
            revoke_gates(&self.gates, provider_streams(provider))?;
            if provider == Provider::Kalshi {
                not_a_notice(&self.gates)?;
            }
            if let Ok(mut paper) = self.paper.lock() {
                if provider == Provider::Kalshi
                    && let Some((session, _)) = &self.links[provider.index()]
                {
                    // Blocked streams stay so until the next connection opens; a cause is set only
                    // when what Kalshi sent ended the session.
                    paper.kalshi_refused = session.cause.lock().is_ok_and(|cause| cause.is_some())
                        || provider_streams(provider).iter().any(|s| {
                            self.enabled[s.source() as usize] && self.blocked[*s as usize]
                        });
                }
                for stream in provider_streams(provider) {
                    paper.heard[*stream as usize] = None;
                }
                paper.values.retain(|(_, stream, _)| {
                    metten_engine::sources::STREAMS[*stream].provider() != engine_provider(provider)
                });
            }
            if let Some((fence, _)) = &self.links[provider.index()] {
                fence.revoke();
            }
            self.links[provider.index()] = None;
            match provider {
                Provider::Kalshi => {
                    self.book_sid = None;
                    self.trade_sid = None;
                    self.progress = None;
                    self.index_requested = false;
                    self.kalshi.reconnect();
                }
                Provider::Coinbase => self.coinbase.reconnect(),
                Provider::Kraken => self.kraken.reconnect(),
            }
        }
        let provider = engine_provider(provider);
        let effect = self
            .state
            .apply(source_envelope(
                at,
                metten_engine::sources::SourceEvent::Connection {
                    provider,
                    token,
                    state,
                },
            ))
            .map_err(|_| Failure::Protocol)?;
        Ok(effect)
    }
    pub fn process(
        &mut self,
        item: Intake,
        at: u64,
        completed_frontier_ms: u64,
        mut consume: impl FnMut(metten_engine::sources::SourceEffect) -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        use metten_engine::sources::{Scope, Unavailable};
        if !self.memory.owns(&item.bytes) {
            return Err(Failure::InvalidRequest);
        }
        let tokens = item.source_tokens.ok_or(Failure::InvalidRequest)?;
        if !item.fence.current(item.generation) {
            item.fence.reject();
            return Err(Failure::Stopped);
        }
        if at < self.at {
            return Err(Failure::InvalidRequest);
        }
        self.at = at;
        let expired = Instant::now().saturating_duration_since(item.received_at) > MAX_INTAKE_AGE;
        if item.provider == Provider::Kalshi
            && !expired
            && self.kalshi.retired_frame(item.bytes.as_slice())
        {
            item.fence.reject();
            return Err(Failure::Stopped);
        }
        let mut message = None;
        let wire_stream = if item.provider == Provider::Kalshi && !expired {
            let disabled = std::array::from_fn(|i| {
                !self.enabled[if i == metten_engine::sources::Stream::Brti as usize {
                    1
                } else {
                    0
                }]
            });
            let read = kalshi::Kalshi::message(item.bytes.as_slice()).and_then(|m| {
                let stream = self.kalshi.stream(&m, &disabled)?;
                message = Some(m);
                Ok(stream)
            });
            match read {
                Ok(stream) => stream,
                Err(error) => {
                    if let Ok(mut paper) = self.paper.lock() {
                        paper.lose_provider(item.provider, "decoding", error);
                    }
                    item.fence.fail(error);
                    revoke_gates(&self.gates, provider_streams(item.provider))?;
                    consume(
                        self.state
                            .invalidate(
                                Scope::Provider(engine_provider(item.provider)),
                                Unavailable::InvalidValue,
                                at,
                                None,
                            )
                            .map_err(|_| Failure::Protocol)?,
                    )?;
                    return Err(error);
                }
            }
        } else {
            None
        };
        if let Some(stream) = wire_stream
            && (self.blocked[stream as usize]
                || tokens[stream as usize] != self.state.token(stream))
        {
            self.kalshi.skip_obsolete(item.bytes.as_slice())?;
            if stream == metten_engine::sources::Stream::Book
                && !self.blocked[stream as usize]
                && self.enabled[0]
                && let (Some(progress), Some(sid)) = (&item.progress, self.book_sid)
            {
                let token = self.state.token(stream);
                let needs_retry = {
                    let p = progress.borrow();
                    p.tokens[stream as usize] == Some(token) && p.recovery[0].is_none()
                };
                if needs_retry && !self.tickers.is_empty() {
                    // A receive begun before recovery cannot certify its first returned frame; retry under the new receive identity.
                    self.command_id = self.command_id.checked_add(1).ok_or(Failure::Capacity)?;
                    progress.send_modify(|p| {
                        p.recover(Control::KalshiBookUpdate {
                            id: self.command_id,
                            sid,
                            action: BookAction::Snapshot,
                            markets: self.tickers.clone(),
                            token: Some(token),
                        })
                    });
                }
            }
            item.fence.reject();
            return Err(Failure::Stopped);
        }
        self.links[item.provider.index()] = Some((item.fence.clone(), item.generation));
        if item.provider == Provider::Kalshi {
            self.progress = item.progress.clone();
            if let Some(progress) = &self.progress {
                transport::Progress::update(progress, |p| {
                    for stream in metten_engine::sources::STREAMS {
                        if self.blocked[stream as usize] {
                            p.disable(stream);
                        }
                    }
                });
            }
        }
        let _scratch = if expired {
            None
        } else {
            Some(match self.memory.reserve(4 * MAX_BYTES) {
                Ok(charge) => charge,
                Err(error) => {
                    item.fence.revoke();
                    consume(
                        self.state
                            .invalidate(
                                Scope::Provider(engine_provider(item.provider)),
                                Unavailable::Overflow,
                                at,
                                None,
                            )
                            .map_err(|_| Failure::Unavailable)?,
                    )?;
                    return Err(error);
                }
            })
        };
        let receipt = u64::try_from(
            item.received_at
                .saturating_duration_since(self.epoch)
                .as_millis(),
        )
        .map_err(|_| Failure::InvalidRequest)?;
        #[cfg(test)]
        let receipt = item.receipt_ms.unwrap_or(receipt);
        let clock = metten_engine::sources::Clock {
            at_ms: at,
            receipt_ms: receipt,
            received_through_ms: at,
            completed_frontier_ms,
        };
        let self_epoch_utc = self.epoch_utc_ms;
        let state = &mut self.state;
        let number = &mut self.number;
        #[cfg(test)]
        let lease = self.lease;
        #[cfg(not(test))]
        let lease = None;
        let outbound = self.controls[item.provider.index()].clone();
        let book_sid = &mut self.book_sid;
        let trade_sid = &mut self.trade_sid;
        let command_id = &mut self.command_id;
        let tickers = &self.tickers;
        let gates = &self.gates;
        let details = &mut self.details;
        let market_details = &mut self.market_details;
        let index_requested = &mut self.index_requested;
        let sids = &mut self.sids;
        let enabled = self.enabled;
        let blocked = &mut self.blocked;
        let refused = &mut self.refused;
        let schedule = self.schedule.clone();
        let paper = &self.paper;
        let mut accepted = None;
        // Kalshi ended or refused a wanted stream with a transient code (issue #99).
        let mut dropped = false;
        let mut emit = |event| {
            if !item.fence.current(item.generation) {
                return Err(Failure::Stopped);
            }
            if let wire::Event::Prices(p) = &event
                && MARKET_STREAMS.contains(&p.stream)
                && schedule.borrow().is_some()
            {
                return Ok(());
            }
            if let wire::Event::Gap(stream, sid) = event {
                if blocked[stream as usize] {
                    return Ok(());
                }
                let scopes = if stream == metten_engine::sources::Stream::Metadata {
                    &MARKET_STREAMS[..]
                } else {
                    std::slice::from_ref(&stream)
                };
                revoke_gates(gates, scopes)?;
                if stream == metten_engine::sources::Stream::Metadata {
                    not_a_notice(gates)?;
                }
                consume(
                    state
                        .invalidate(
                            metten_engine::sources::Scope::Stream(stream),
                            metten_engine::sources::Unavailable::Gap,
                            at,
                            None,
                        )
                        .map_err(|_| Failure::Protocol)?,
                )?;
                if stream == metten_engine::sources::Stream::Book
                    && let Some(outbound) = &outbound
                {
                    *command_id = command_id.checked_add(1).ok_or(Failure::Capacity)?;
                    let control = Control::KalshiBookUpdate {
                        id: *command_id,
                        sid,
                        action: BookAction::Snapshot,
                        markets: tickers.clone(),
                        token: Some(state.token(stream)),
                    };
                    if let Some(progress) = &item.progress {
                        progress.send_modify(|p| p.recover(control.clone()));
                    } else {
                        outbound.try_send(control).map_err(|_| Failure::Capacity)?;
                    }
                }
                if let Some(outbound) = &outbound {
                    *command_id = command_id.checked_add(1).ok_or(Failure::Capacity)?;
                    let token = state.token(stream);
                    let control = match stream {
                        metten_engine::sources::Stream::Brti => Some(Control::KalshiIndexes {
                            id: *command_id,
                            sid,
                            token: Some(token),
                        }),
                        metten_engine::sources::Stream::Trades if !tickers.is_empty() => {
                            Some(Control::KalshiTradeUpdate {
                                id: *command_id,
                                sid,
                                action: BookAction::Add,
                                markets: tickers.clone(),
                                token,
                            })
                        }
                        _ => None,
                    };
                    if let Some(control) = control {
                        if let Some(progress) = &item.progress {
                            progress.send_modify(|p| p.recover(control.clone()));
                        } else {
                            outbound.try_send(control).map_err(|_| Failure::Capacity)?;
                        }
                    }
                }
                return Ok(());
            }
            if let wire::Event::SubscriptionEnded(stream, sid)
            | wire::Event::Unsubscribed(stream, sid) = event
            {
                if matches!(event, wire::Event::Unsubscribed(..))
                    && let Some(progress) = &item.progress
                {
                    progress.send_modify(|p| p.unsubscribed(sid));
                }
                let ended = matches!(event, wire::Event::SubscriptionEnded(..))
                    || sids[stream as usize] == Some(sid);
                if sids[stream as usize] == Some(sid) {
                    sids[stream as usize] = None;
                }
                if stream == metten_engine::sources::Stream::Book && *book_sid == Some(sid) {
                    *book_sid = None;
                }
                if stream == metten_engine::sources::Stream::Trades && *trade_sid == Some(sid) {
                    *trade_sid = None;
                }
                if ended && !blocked[stream as usize] {
                    // Codes 10 (channel error) and 25 (buffer overflow) are transient: drop the
                    // connection so the provider task subscribes again on a new one.
                    if let Ok(mut paper) = paper.lock() {
                        paper.lose(
                            provider_streams(Provider::Kalshi),
                            format_args!("Kalshi {stream:?} subscription ended"),
                        );
                    }
                    dropped = true;
                    return Err(Failure::Transport);
                } else if enabled[if stream == metten_engine::sources::Stream::Brti {
                    1
                } else {
                    0
                }] && !blocked[stream as usize]
                {
                    *command_id = command_id.checked_add(1).ok_or(Failure::Capacity)?;
                    if let Some(control) = subscription(stream, *command_id, tickers)
                        && let Some(outbound) = &outbound
                    {
                        outbound.try_send(control).map_err(|_| Failure::Capacity)?;
                    }
                }
                return Ok(());
            }
            if let wire::Event::ControlRejected(id, code) = event {
                let progress = item.progress.as_ref().ok_or(Failure::Protocol)?;
                if code == 7 {
                    let mut cleanup = false;
                    progress.send_modify(|p| cleanup = p.complete_unsubscribe(id));
                    if cleanup {
                        return Ok(());
                    }
                }
                let stream = { progress.borrow().requested_stream(id) }.ok_or(Failure::Protocol)?;
                if blocked[stream as usize] {
                    return Ok(());
                }
                if code == 10 {
                    if let Ok(mut paper) = paper.lock() {
                        paper.lose(
                            provider_streams(Provider::Kalshi),
                            format_args!("Kalshi {stream:?} subscription refused (code 10)"),
                        );
                    }
                    dropped = true;
                    return Err(Failure::Transport);
                }
                let scopes = if stream == metten_engine::sources::Stream::Metadata {
                    &MARKET_STREAMS[..]
                } else {
                    std::slice::from_ref(&stream)
                };
                if let Ok(mut paper) = paper.lock() {
                    paper.stop_streams(
                        scopes,
                        format_args!("Kalshi {stream:?} subscription refused (code {code})"),
                    );
                }
                revoke_gates(gates, scopes)?;
                for scope in scopes {
                    blocked[*scope as usize] = true;
                    refused[*scope as usize] |= code == 9;
                }
                consume(
                    state
                        .invalidate(
                            metten_engine::sources::Scope::Stream(stream),
                            if code == 9 {
                                Unavailable::Access
                            } else {
                                Unavailable::InvalidValue
                            },
                            at,
                            None,
                        )
                        .map_err(|_| Failure::Protocol)?,
                )?;
                progress.send_modify(|p| {
                    for scope in scopes {
                        p.disable(*scope);
                    }
                });
                return Ok(());
            }
            if let wire::Event::ControlAcknowledged(id) = event {
                if let Some(progress) = &item.progress {
                    progress.send_modify(|p| p.acknowledge(id));
                }
                return Ok(());
            }
            if let wire::Event::Acknowledged(stream, sid) = &event {
                sids[*stream as usize] = Some(*sid);
                if blocked[*stream as usize] {
                    if !enabled[if *stream == metten_engine::sources::Stream::Brti {
                        1
                    } else {
                        0
                    }] && let Some(outbound) = &outbound
                    {
                        *command_id = command_id.checked_add(1).ok_or(Failure::Capacity)?;
                        outbound
                            .try_send(Control::KalshiUnsubscribe {
                                id: *command_id,
                                subscriptions: vec![*sid],
                            })
                            .map_err(|_| Failure::Capacity)?;
                    }
                    sids[*stream as usize] = None;
                    return Ok(());
                }
                match stream {
                    metten_engine::sources::Stream::Book => *book_sid = Some(*sid),
                    metten_engine::sources::Stream::Trades => *trade_sid = Some(*sid),
                    metten_engine::sources::Stream::Brti if !*index_requested => {
                        if let Some(outbound) = &outbound {
                            *command_id = command_id.checked_add(1).ok_or(Failure::Capacity)?;
                            outbound
                                .try_send(Control::KalshiIndexes {
                                    id: *command_id,
                                    sid: *sid,
                                    token: None,
                                })
                                .map_err(|_| Failure::Capacity)?;
                            *index_requested = true;
                        }
                    }
                    _ => (),
                }
            }
            match &event {
                wire::Event::Absent(stream) => {
                    revoke_gates(gates, std::slice::from_ref(stream))?;
                    if let Some(progress) = &item.progress {
                        progress.send_modify(|p| p.received(*stream, None));
                    }
                }
                wire::Event::MetadataChanged => revoke_gates(gates, &MARKET_STREAMS)?,
                wire::Event::Prices(p) if p.readings.iter().any(|r| r.value.is_none()) => {
                    if p.stream == metten_engine::sources::Stream::Book {
                        // Fence stale displays; paper receives the scoped expiry in receipt order.
                        let mut paper = paper.lock().map_err(|_| Failure::Stopped)?;
                        revoke_gates(gates, std::slice::from_ref(&p.stream))?;
                        paper.view_revocations[p.stream as usize] = paper.view_revocations
                            [p.stream as usize]
                            .checked_add(1)
                            .ok_or(Failure::Capacity)?;
                    } else {
                        revoke_gates(gates, std::slice::from_ref(&p.stream))?;
                    }
                }
                _ => (),
            }
            let acknowledged = if let wire::Event::Acknowledged(stream, _) = &event {
                Some(*stream)
            } else {
                None
            };
            if let wire::Event::Prices(prices) = &event {
                if let Some(market) = &prices.market {
                    if !market_details.contains_key(market) && market_details.len() == 2 {
                        return Err(Failure::Capacity);
                    }
                    Arc::make_mut(market_details)
                        .entry(market.clone())
                        .or_insert_with(|| [None, None])
                        [usize::from(prices.stream == metten_engine::sources::Stream::Trades)] =
                        prices.details.clone();
                } else {
                    Arc::make_mut(details)[prices.stream as usize] = prices.details.clone();
                }
            }
            let received = if let wire::Event::Prices(prices) = &event {
                Some((prices.stream, prices.market.clone()))
            } else {
                None
            };
            let heard = match (&event, item.provider) {
                (wire::Event::Heartbeat, Provider::Coinbase) => {
                    Some(metten_engine::sources::Stream::Coinbase as usize)
                }
                (wire::Event::Heartbeat, Provider::Kraken) => {
                    Some(metten_engine::sources::Stream::Kraken as usize)
                }
                (wire::Event::Prices(p), provider) if provider != Provider::Coinbase => {
                    Some(p.stream as usize)
                }
                _ => None,
            };
            let change = paper_change(&event);
            let book = metten_engine::sources::Stream::Book as usize;
            let snapshot = matches!(&event, wire::Event::Prices(p) if p.initialize);
            let metadata_changed = matches!(event, wire::Event::MetadataChanged);
            accepted =
                apply_source_event(state, number, event, &tokens, clock, lease, &mut consume)?
                    .or(accepted);
            if let Ok(mut paper) = paper.lock() {
                if let Some(stream) = heard {
                    paper.heard[stream] = Some(receipt);
                    // A change queued below confirms its own stream when it is read.
                    if stream != book
                        && change.as_ref().is_none_or(|(s, _)| *s != stream)
                        && paper.claim(stream)
                    {
                        paper.confirmations.push((receipt, stream));
                    }
                }
                if let Some((stream, values)) = change {
                    // Book snapshots can seed a new generation even at an unchanged quote.
                    let mut changed = stream != book || snapshot;
                    for value in &values {
                        let mut same_quote = false;
                        paper.values.retain(|(_, s, old)| {
                            let replaces = *s == stream
                                && old.field == value.field
                                && old.side == value.side
                                && old.market == value.market;
                            if replaces {
                                same_quote =
                                    (old.value, old.quantity) == (value.value, value.quantity);
                            }
                            !replaces
                        });
                        changed |= !same_quote;
                        paper.values.push((receipt, stream, value.clone()));
                    }
                    if changed {
                        if paper.claim(stream) {
                            paper.changes.push((receipt, stream, values));
                        }
                    } else {
                        paper.confirm_quiet_book(receipt);
                    }
                } else if heard == Some(metten_engine::sources::Stream::Coinbase as usize) {
                    // A confirming heartbeat also recovers the exact trade it names after an outage.
                    let values = paper
                        .values
                        .iter()
                        .filter(|(_, stream, _)| {
                            *stream == metten_engine::sources::Stream::Coinbase as usize
                        })
                        .map(|(_, _, value)| value.clone())
                        .collect();
                    if paper.claim(metten_engine::sources::Stream::Coinbase as usize) {
                        paper.changes.push((
                            receipt,
                            metten_engine::sources::Stream::Coinbase as usize,
                            values,
                        ));
                    }
                }
                if metadata_changed {
                    let snapshot = state.snapshot(at).map_err(|_| Failure::Protocol)?;
                    paper.record_markets(&snapshot, at, self_epoch_utc);
                }
            }
            if let Some(progress) = &item.progress {
                transport::Progress::update(progress, |p| {
                    if let Some(stream) = acknowledged {
                        p.acknowledged[stream as usize] = true;
                    }
                    if let Some((stream, market)) = &received {
                        p.received(*stream, market.as_deref());
                    }
                });
            }
            Ok(())
        };
        let result = if expired {
            Err(Failure::Deadline)
        } else {
            match item.provider {
                Provider::Kalshi => message
                    .ok_or(Failure::InvalidRequest)
                    .and_then(|m| self.kalshi.accept(m, &self.tickers, &mut emit)),
                Provider::Coinbase => self.coinbase.decode(item.bytes.as_slice(), &mut emit),
                Provider::Kraken => self.kraken.decode(item.bytes.as_slice(), &mut emit),
            }
        };
        for index in 0..2 {
            if !self.enabled[index] {
                for &stream in logical_streams(index) {
                    self.kalshi.retire(stream)?;
                }
            }
        }
        if self.blocked[metten_engine::sources::Stream::Book as usize] {
            self.kalshi.discard_book();
        }
        if let Err(error) = result {
            if let Some(stream) = wire_stream
                .filter(|_| !expired && matches!(error, Failure::Protocol | Failure::Capacity))
            {
                let streams = if stream == metten_engine::sources::Stream::Metadata {
                    &MARKET_STREAMS[..]
                } else {
                    std::slice::from_ref(&stream)
                };
                if let Ok(mut paper) = self.paper.lock() {
                    paper.stop_streams(
                        streams,
                        format_args!("Kalshi {stream:?} stream failed: {error:?}"),
                    );
                }
                for affected in streams {
                    self.blocked[*affected as usize] = true;
                }
                revoke_gates(&self.gates, streams)?;
                consume(
                    self.state
                        .invalidate(
                            Scope::Stream(stream),
                            if error == Failure::Capacity {
                                Unavailable::Overflow
                            } else {
                                Unavailable::InvalidValue
                            },
                            at,
                            None,
                        )
                        .map_err(|_| Failure::Protocol)?,
                )?;
                if streams.contains(&metten_engine::sources::Stream::Book) {
                    self.kalshi.discard_book();
                }
                if let Some(progress) = &item.progress {
                    progress.send_modify(|p| {
                        for affected in streams {
                            p.disable(*affected);
                        }
                    });
                }
                if let (Some(sid), Some(outbound)) = (
                    self.kalshi.sid(stream),
                    &self.controls[item.provider.index()],
                ) {
                    self.command_id = self.command_id.checked_add(1).ok_or(Failure::Capacity)?;
                    outbound
                        .try_send(Control::KalshiUnsubscribe {
                            id: self.command_id,
                            subscriptions: vec![sid],
                        })
                        .map_err(|_| Failure::Capacity)?;
                }
                return Err(error);
            }
            if let Ok(mut paper) = self.paper.lock() {
                paper.lose_provider(item.provider, "decoding", error);
            }
            if error == Failure::Stopped {
                // The session ended while this frame was decoded. That is not why it ended, and
                // the provider task reads the cause to decide whether to reconnect (issue #163).
                item.fence.revoke();
            } else {
                item.fence.fail(error);
            }
            if dropped
                && let Some(retry) = &item.retry
                && let Ok(mut retry) = retry.lock()
            {
                // The provider task reconnects as after a gap, but not at once.
                retry.hold();
            }
            revoke_gates(&self.gates, provider_streams(item.provider))?;
            let reason = match error {
                Failure::Capacity => Unavailable::Overflow,
                Failure::Deadline => Unavailable::OverAge,
                Failure::Transport => Unavailable::Gap,
                Failure::Denied => Unavailable::Access,
                Failure::Stopped => Unavailable::Stopped,
                _ => Unavailable::InvalidValue,
            };
            let effect = self
                .state
                .invalidate(
                    Scope::Provider(engine_provider(item.provider)),
                    reason,
                    at,
                    None,
                )
                .map_err(|_| Failure::Unavailable)?;
            consume(effect)?;
            return Err(error);
        }
        if !item.fence.current(item.generation) {
            consume(
                self.state
                    .invalidate(
                        Scope::Provider(engine_provider(item.provider)),
                        Unavailable::Disconnected,
                        at,
                        None,
                    )
                    .map_err(|_| Failure::Unavailable)?,
            )?;
            return Err(Failure::Stopped);
        }
        if let (Some(accepted), Some(retry)) = (accepted, &item.retry)
            && let Ok(mut retry) = retry.lock()
            // Failure, close and drop revoke the fence before locking, so this credit stays in order with them.
            && item.fence.current(item.generation)
        {
            retry.usable(accepted);
        }
        Ok(())
    }
}
pub struct SourceView {
    series: &'static MarketSeries,
    epoch_utc_ms: i64,
    blocked: [bool; 6],
    refused: [bool; 6],
    enabled: [bool; 4],
    failures: [Option<Failure>; 3],
    revocations: [u64; 4],
    snapshot: metten_engine::sources::SourceSnapshot,
    details: Arc<[Option<wire::Details>; 6]>,
    market_details: Arc<BTreeMap<String, [Option<wire::Details>; 2]>>,
    schedule: watch::Sender<Option<ScheduleLoss>>,
    worker_signal: Option<watch::Sender<bool>>,
    requirements: Arc<[metten_engine::strategy::SourceRequirement]>,
    fences: [Option<(Fence, u64)>; 3],
    epochs: [u64; 6],
    gates: [Arc<AtomicU64>; 6],
    paper: Arc<std::sync::Mutex<Paper>>,
    memory: memory::Memory,
    #[cfg_attr(test, allow(dead_code))]
    epoch: Instant,
    _charge: tokio::sync::OwnedSemaphorePermit,
}
pub fn source_name(source: metten_engine::strategy::Source) -> &'static str {
    use metten_engine::strategy::Source::*;
    match source {
        Kalshi => "kalshi",
        Brti => "brti",
        Coinbase => "coinbase",
        Kraken => "kraken",
    }
}
fn logical_streams(index: usize) -> &'static [metten_engine::sources::Stream] {
    use metten_engine::sources::Stream::*;
    match index {
        0 => &[Book, Trades, Metadata],
        1 => &[Brti],
        2 => &[Coinbase],
        _ => &[Kraken],
    }
}
impl SourceHandle {
    #[cfg(test)]
    pub fn logged(&self) -> Vec<String> {
        self.paper.lock().unwrap().logged.clone()
    }
    pub fn disable(&self, index: usize) -> Result<(), Failure> {
        if index >= 4 {
            return Err(Failure::InvalidRequest);
        }
        revoke_gates(&self.gates, logical_streams(index))?;
        let mut result = Ok(());
        self.desired.send_modify(|set| {
            set.enabled[index] = false;
            if let Some(next) = set.revocations[index].checked_add(1) {
                set.revocations[index] = next;
            } else {
                result = Err(Failure::Capacity);
            }
        });
        result
    }
    pub fn intent_revision(&self, index: usize) -> u64 {
        self.desired.borrow().revocations[index]
    }
    pub fn enable_if_current(&self, index: usize, expected: u64) -> Result<(), Failure> {
        if index >= 4 {
            return Err(Failure::InvalidRequest);
        }
        let mut current = false;
        self.desired.send_modify(|set| {
            if set.revocations[index] == expected {
                set.enabled[index] = true;
                current = true;
            }
        });
        if !current {
            return Err(Failure::Stopped);
        }
        self.wait_membership(index, true, expected)
    }
    pub fn enable(&self, index: usize, enabled: bool) -> Result<(), Failure> {
        if index >= 4 {
            return Err(Failure::InvalidRequest);
        }
        if enabled {
            self.enable_if_current(index, self.intent_revision(index))
        } else {
            self.disable(index)?;
            self.wait_membership(index, false, self.intent_revision(index))
        }
    }
    fn wait_membership(&self, index: usize, enabled: bool, expected: u64) -> Result<(), Failure> {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            if self.intent_revision(index) != expected {
                return Err(Failure::Stopped);
            }
            if self.latest.borrow().as_ref().is_some_and(|view| {
                view.enabled[index] == enabled && view.revocations[index] == expected
            }) {
                return Ok(());
            }
            if std::time::Instant::now() >= deadline {
                return Err(Failure::Deadline);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    pub fn show_connection(
        &self,
        provider: Provider,
        state: metten_engine::sources::Connection,
    ) -> Result<(), Failure> {
        let (reply, received) = tokio::sync::oneshot::channel();
        self.command
            .try_send(SourceCommand::Connection {
                provider,
                state,
                reply,
            })
            .map_err(|_| Failure::Capacity)?;
        crate::block_on(async {
            tokio::time::timeout(Duration::from_secs(2), received)
                .await
                .map_err(|_| Failure::Deadline)?
                .map_err(|_| Failure::Stopped)?
        })
    }
    pub fn prepare_fixture_markets(&self) -> Result<(), Failure> {
        let (reply, received) = tokio::sync::oneshot::channel();
        self.command
            .try_send(SourceCommand::FixtureMarkets { reply })
            .map_err(|_| Failure::Capacity)?;
        crate::block_on(async {
            tokio::time::timeout(Duration::from_secs(2), received)
                .await
                .map_err(|_| Failure::Deadline)?
                .map_err(|_| Failure::Stopped)?
        })
    }
    pub fn dispatch_fixture(&self, provider: Provider, payload: &[u8]) -> Result<(), Failure> {
        let fence = self.fixtures[provider.index()]
            .borrow()
            .clone()
            .ok_or(Failure::Stopped)?;
        if !fence.current(fence.token()) {
            return Err(Failure::Stopped);
        }
        let view = self.latest.borrow().clone().ok_or(Failure::Stopped)?;
        let snapshot = view.snapshot()?;
        let tokens = metten_engine::sources::STREAMS.map(|stream| {
            snapshot
                .streams
                .iter()
                .find(|(s, _, _)| *s == stream)
                .unwrap()
                .2
        });
        let (reply, received) = tokio::sync::oneshot::channel();
        let mut item = Intake::new(provider, &fence, self.memory.copy(payload)?, Instant::now());
        item.source_tokens = Some(tokens);
        item.completion = Some(reply);
        admit(&self.intake, &fence, item)?;
        crate::block_on(async {
            tokio::time::timeout(Duration::from_secs(2), received)
                .await
                .map_err(|_| Failure::Deadline)?
                .map_err(|_| Failure::Stopped)?
        })
    }
    pub fn enabled(&self) -> [bool; 4] {
        self.desired.borrow().enabled
    }
    pub fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.epoch.elapsed().as_millis()).unwrap_or(u64::MAX)
    }
}
impl SourceWorker {
    fn observe_membership(&mut self, desired: DesiredSources, at: u64) -> Result<(), Failure> {
        for i in 0..4 {
            if self.seen_revocations[i] != desired.revocations[i] {
                let mut stopped = self.enabled;
                stopped[i] = false;
                self.membership(stopped, at)?;
                self.seen_revocations[i] = desired.revocations[i];
            }
        }
        self.membership(desired.enabled, at)
    }
    pub(super) fn membership(&mut self, desired: [bool; 4], at: u64) -> Result<(), Failure> {
        use metten_engine::sources::{Scope, Stream, Unavailable};
        use metten_engine::strategy::Source;
        for (index, enabled) in desired.into_iter().enumerate() {
            if enabled == self.enabled[index] {
                continue;
            }
            let streams = logical_streams(index);
            let source = [
                Source::Kalshi,
                Source::Brti,
                Source::Coinbase,
                Source::Kraken,
            ][index];
            revoke_gates(&self.gates, streams)?;
            let effect = self
                .state
                .invalidate(Scope::Source(source), Unavailable::Disconnected, at, None)
                .map_err(|_| Failure::Protocol)?;
            let _ = effect;
            self.enabled[index] = enabled;
            let provider = match index {
                0 | 1 => Provider::Kalshi,
                2 => Provider::Coinbase,
                _ => Provider::Kraken,
            };
            for &stream in streams {
                self.blocked[stream as usize] = !enabled;
                self.refused[stream as usize] = false;
                if let Some(progress) = &self.progress {
                    progress.send_modify(|p| {
                        p.tokens[stream as usize] = Some(self.state.token(stream));
                        if !enabled {
                            p.disable(stream);
                        }
                    });
                }
                if !self.links[provider.index()]
                    .as_ref()
                    .is_some_and(|(f, g)| f.current(*g))
                {
                    continue;
                }
                self.command_id = self.command_id.checked_add(1).ok_or(Failure::Capacity)?;
                let command = if !enabled {
                    self.sids[stream as usize]
                        .take()
                        .map(|sid| Control::KalshiUnsubscribe {
                            id: self.command_id,
                            subscriptions: vec![sid],
                        })
                } else if self.kalshi.retiring(stream) {
                    None
                } else {
                    subscription(stream, self.command_id, &self.tickers)
                };
                if let Some(command) = command {
                    self.controls[provider.index()]
                        .as_ref()
                        .ok_or(Failure::Stopped)?
                        .try_send(command)
                        .map_err(|_| Failure::Capacity)?;
                }
            }
            if !enabled && index < 2 {
                for &stream in streams {
                    self.kalshi.retire(stream)?;
                    if stream == Stream::Book {
                        self.book_sid = None;
                    }
                    if stream == Stream::Trades {
                        self.trade_sid = None;
                    }
                }
            }
            if index == 1 {
                self.index_requested = false;
            }
        }
        Ok(())
    }
}
fn subscription(
    stream: metten_engine::sources::Stream,
    id: u32,
    tickers: &[String],
) -> Option<Control> {
    use metten_engine::sources::Stream;
    let channel = match stream {
        Stream::Book => Channel::Book,
        Stream::Trades => Channel::Trade,
        Stream::Brti => Channel::Brti,
        Stream::Metadata => Channel::Lifecycle,
        _ => return None,
    };
    let scoped = matches!(stream, Stream::Book | Stream::Trades);
    if scoped && tickers.is_empty() {
        return None;
    }
    Some(Control::KalshiSubscribe {
        id,
        channel,
        markets: if scoped { tickers.to_vec() } else { vec![] },
    })
}
fn provider_streams(provider: Provider) -> &'static [metten_engine::sources::Stream] {
    use metten_engine::sources::Stream;
    match provider {
        Provider::Kalshi => &[Stream::Book, Stream::Trades, Stream::Brti, Stream::Metadata],
        Provider::Coinbase => &[Stream::Coinbase],
        Provider::Kraken => &[Stream::Kraken],
    }
}
fn revoke_gates(
    gates: &[Arc<AtomicU64>; 6],
    streams: &[metten_engine::sources::Stream],
) -> Result<(), Failure> {
    for stream in streams {
        gates[*stream as usize]
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |g| g.checked_add(1))
            .map_err(|_| Failure::Capacity)?;
    }
    Ok(())
}
/// Kalshi's lifecycle notice moves the counters of its book, trades and metadata by one each, and an
/// observed run holds that back over an opening. A loss that revokes the same three, and may reach
/// that run in no other way, moves the book's once more, so it is not taken for one (issue #180).
fn not_a_notice(gates: &[Arc<AtomicU64>; 6]) -> Result<(), Failure> {
    revoke_gates(gates, &[metten_engine::sources::Stream::Book])
}
impl SourceView {
    fn schedule_loss(&self, mut loss: ScheduleLoss) {
        self.schedule.send_modify(|pending| {
            if let Some(old) = *pending {
                if old.terminal {
                    loss.terminal = true;
                    loss.reason = old.reason;
                }
                if loss.epoch.is_none() {
                    loss.epoch = old.epoch;
                }
            }
            *pending = Some(loss);
        });
    }
    /// Stops this connection's market streams; refused access stops them on later ones too.
    fn stop_market_data(&self, error: Failure) {
        use metten_engine::sources::Unavailable;
        self.schedule_loss(ScheduleLoss {
            epoch: None,
            reason: match error {
                Failure::Denied => Unavailable::Access,
                Failure::Capacity => Unavailable::Overflow,
                _ => Unavailable::InvalidValue,
            },
            terminal: true,
        });
    }
    fn stream_epoch_current(&self, stream: metten_engine::sources::Stream) -> bool {
        if MARKET_STREAMS.contains(&stream) && self.schedule.borrow().is_some() {
            return false;
        }
        if self.worker_signal.as_ref().is_some_and(|s| *s.borrow()) {
            return false;
        }
        let i = stream as usize;
        let live = self.gates[i].load(Ordering::SeqCst);
        live != u64::MAX && live == self.epochs[i]
    }
    pub fn stream_current(&self, stream: metten_engine::sources::Stream) -> bool {
        let provider = match stream {
            metten_engine::sources::Stream::Coinbase => Provider::Coinbase,
            metten_engine::sources::Stream::Kraken => Provider::Kraken,
            _ => Provider::Kalshi,
        };
        self.current(provider) && self.stream_epoch_current(stream)
    }
    /// Recheck permissions at use, including a stop after this view was constructed.
    pub fn wire_snapshot(&self, now_ms: u64) -> serde_json::Value {
        use metten_engine::{sources::*, strategy::BindingScope};
        use serde_json::json;
        let sources: Vec<_> = self.snapshot.sources.iter().map(|(source, state)| {
            let i = *source as usize;
            json!({"source": source_name(*source), "enabled": self.enabled[i],
                "connection": if !self.enabled[i] || (*state==Connection::Open && !self.current(match i {0|1=>super::Provider::Kalshi,2=>super::Provider::Coinbase,_=>super::Provider::Kraken})) { "disconnected" } else { match state {
                    Connection::Disconnected => "disconnected", Connection::MissingConfiguration => "missing_credentials",
                    Connection::Connecting => "connecting", Connection::Open => "open", Connection::AccessRefused => "access_refused" } }})
        }).collect();
        let bindings: Vec<_> = self.snapshot.bindings.iter().map(|b| {
            let stream = match b.requirement.source { metten_engine::strategy::Source::Kalshi if b.requirement.instrument == "current_market" => Stream::Metadata,
                metten_engine::strategy::Source::Kalshi if b.requirement.field == "last_trade" => Stream::Trades,
                metten_engine::strategy::Source::Kalshi => Stream::Book, metten_engine::strategy::Source::Brti => Stream::Brti,
                metten_engine::strategy::Source::Coinbase => Stream::Coinbase, _ => Stream::Kraken };
            let enabled = self.enabled[b.requirement.source as usize];
            let permitted = enabled && self.stream_current(stream);
            let provider = match b.requirement.source as usize {0|1=>super::Provider::Kalshi,2=>super::Provider::Coinbase,_=>super::Provider::Kraken};
            let failure_reason = self.failures[provider.index()].map(|failure| match failure {
                Failure::Protocol => Unavailable::InvalidValue,
                Failure::Capacity => Unavailable::Overflow,
                Failure::Deadline => Unavailable::OverAge,
                Failure::Transport => Unavailable::Gap,
                Failure::Denied => Unavailable::Access,
                _ => Unavailable::Disconnected,
            });
            let (market, side) = match &b.binding.scope { BindingScope::Underlying => (None, None), BindingScope::Market { market_id } => (Some(market_id), None),
                BindingScope::Contract { market_id, side, .. } => (Some(market_id), Some(match side { metten_engine::strategy::Side::Yes => "yes", _ => "no" })) };
            let market_unexpired = market.is_none_or(|id| self.snapshot.markets.iter().any(|m|
                &m.descriptor.market_id == id && i128::from(now_ms) < i128::from(m.descriptor.close_ms)));
            let reason = if b.requirement.instrument == "current_market" {
                Some("unavailable_reference")
            } else if enabled && self.stream_epoch_current(stream) && failure_reason.is_some() {
                failure_reason.map(Unavailable::code)
            } else if !permitted {
                Some("disconnected")
            } else if b.reason.is_some_and(|reason| reason != Unavailable::Freshness) {
                b.reason.map(Unavailable::code)
            } else if !market_unexpired {
                Some("market_closed")
            } else if b.value.is_some()
                && b.capabilities.current.is_none()
                && now_ms >= b.valid_until_ms
            {
                Some("stale_data")
            } else {
                b.reason.map(Unavailable::code)
            };
            json!({"id":b.binding.binding_id.to_string(), "source":source_name(b.requirement.source),
                "field":b.requirement.field,"unit":b.requirement.unit,
                "market_id":market,"side":side,"value":b.value.map(|v|v.to_string()),"identity":b.provider_identity.as_deref(),
                "provider_time_utc":b.provider_time_utc.as_deref(),"age_ms":b.age_ms.map(|age|age.saturating_add(now_ms.saturating_sub(self.snapshot.at_ms)).to_string()),
                "generation":b.generation.to_string(),"usable":permitted && market_unexpired && b.usable && now_ms < b.valid_until_ms,
                "history_ready":permitted && market_unexpired && b.history_ready && b.capabilities.history.is_none(),
                "reason":reason,
                "capabilities":{"current":b.capabilities.current.map(Unavailable::code),"observations":b.capabilities.observations.map(Unavailable::code),"history":b.capabilities.history.map(Unavailable::code)}})
        }).collect();
        let markets:Vec<_> = self.snapshot.markets.iter().map(|m|json!({"market_id":m.descriptor.market_id,"contract_id":m.descriptor.contract_id,
            "series_id":m.descriptor.series_id,"open_ms":m.descriptor.open_ms.to_string(),"close_ms":m.descriptor.close_ms.to_string(),
            "verified":m.verified && self.stream_current(Stream::Metadata),"preparation":if i128::from(now_ms) >= i128::from(m.descriptor.close_ms) {"expired"} else if !self.stream_current(Stream::Book) {"identified"} else {match m.preparation {Preparation::Unknown=>"unknown",Preparation::Identified=>"identified",Preparation::Collecting=>"collecting",Preparation::Ready=>"ready"}}})).collect();
        let current_market = self.snapshot.current_market.as_ref().filter(|id| {
            // Same verification rule as the market rows; engine current-market meaning is unchanged.
            self.snapshot.markets.iter().any(|m| {
                &m.descriptor.market_id == *id
                    && i128::from(now_ms) < i128::from(m.descriptor.close_ms)
                    && m.verified
                    && self.stream_current(Stream::Metadata)
            })
        });
        json!({"kind":"snapshot","owner":self.snapshot.owner.to_string(),"revision":self.snapshot.revision.to_string(),
            "observed_at_utc_ms":(i128::from(self.epoch_utc_ms)+i128::from(self.snapshot.at_ms)).to_string(),
            "current_market":current_market,"markets":markets,"sources":sources,"bindings":bindings})
    }
    pub fn wire_details(&self, source: usize, now_ms: u64) -> Result<serde_json::Value, Failure> {
        if source >= 4 {
            return Err(Failure::InvalidRequest);
        }
        use metten_engine::sources::Stream;
        use serde_json::json;
        let streams = logical_streams(source);
        let mut values = Vec::new();
        for &stream in streams {
            if !self.enabled[source] || self.blocked[stream as usize] {
                continue;
            }
            let markets: Vec<_> = if matches!(stream, Stream::Book | Stream::Trades) {
                self.snapshot
                    .markets
                    .iter()
                    .map(|m| Some(m.descriptor.market_id.as_str()))
                    .collect()
            } else {
                vec![None]
            };
            for market in markets {
                if let Ok(Some(detail)) = self.details(stream, market) {
                    let detail = match detail {
                        wire::Details::Book {
                            sending_ts_ms,
                            clock,
                            sid,
                            sequence,
                            quantities,
                        } => {
                            json!({"kind":"book","sending_ts_ms":sending_ts_ms.map(|v|v.to_string()),"clock":clock.map(|v|v.to_string()),"sid":sid.to_string(),"sequence":sequence.to_string(),"quantity_unit":"contracts","quantities":{"yes_bid":quantities[0].map(|q|q.to_string()),"no_bid":quantities[1].map(|q|q.to_string()),"yes_ask":quantities[2].map(|q|q.to_string()),"no_ask":quantities[3].map(|q|q.to_string())}})
                        }
                        wire::Details::Trade {
                            sid,
                            sending_ts_ms,
                            quantity,
                            direction,
                            role,
                            sequence,
                            block,
                        } => {
                            json!({"kind":"trade","sid":sid.map(|v|v.to_string()),"sending_ts_ms":sending_ts_ms.map(|v|v.to_string()),"quantity_unit":if source==0 {"contracts".to_owned()}else{self.series.asset.symbol.to_lowercase()},"quantity":quantity,"direction":direction,"role":role,"sequence":sequence.map(|v|v.to_string()),"block":block})
                        }
                        wire::Details::Brti {
                            sid,
                            sequence,
                            received_at,
                            sending_ts_ms,
                            trailing,
                            final_minute,
                        } => {
                            let average = |a: &Option<wire::Average>| {
                                a.as_ref().map(|a|json!({"value":a.value,"unit":self.series.asset.unit,"count":a.count.to_string(),"start":a.start.map(|v|v.to_string()),"end_exclusive":a.end_exclusive.map(|v|v.to_string()),"reference_usable":false}))
                            };
                            json!({"kind":"brti","sid":sid.to_string(),"sequence":sequence.to_string(),"received_at":received_at.map(|v|v.to_string()),"sending_ts_ms":sending_ts_ms.map(|v|v.to_string()),"trailing":average(trailing),"provisional_final_minute":average(final_minute)})
                        }
                    };
                    let binding = self.snapshot.bindings.iter().find(|b| {
                        b.requirement.source as usize == source
                            && match &b.binding.scope {
                                metten_engine::strategy::BindingScope::Underlying => {
                                    market.is_none()
                                }
                                metten_engine::strategy::BindingScope::Contract {
                                    market_id,
                                    ..
                                } => {
                                    market == Some(market_id.as_str())
                                        && (b.requirement.field == "last_trade")
                                            == (stream == Stream::Trades)
                                }
                                _ => false,
                            }
                    });
                    values.push(json!({"market_id":market,"detail":detail,"identity":binding.and_then(|b|b.provider_identity.as_deref()),"provider_time_utc":binding.and_then(|b|b.provider_time_utc.as_deref()),"receipt_age_ms":binding.and_then(|b|b.age_ms).map(|age|age.saturating_add(now_ms.saturating_sub(self.snapshot.at_ms)).to_string())}));
                }
            }
        }
        let projected = self.wire_snapshot(now_ms);
        let name = source_name(
            [
                metten_engine::strategy::Source::Kalshi,
                metten_engine::strategy::Source::Brti,
                metten_engine::strategy::Source::Coinbase,
                metten_engine::strategy::Source::Kraken,
            ][source],
        );
        let bindings: Vec<_> = projected["bindings"]
            .as_array()
            .ok_or(Failure::Protocol)?
            .iter()
            .filter(|b| b["source"] == name)
            .collect();
        Ok(
            json!({"kind":"details","source":name,"owner":projected["owner"],"revision":projected["revision"],"bindings":bindings,"values":values,"notice":"Received details only; capability, history and reference limitations remain."}),
        )
    }
    pub fn current(&self, provider: Provider) -> bool {
        if self.worker_signal.as_ref().is_some_and(|s| *s.borrow()) {
            return false;
        }
        self.fences[provider.index()]
            .as_ref()
            .is_none_or(|(f, g)| f.current(*g))
    }
    pub fn details(
        &self,
        stream: metten_engine::sources::Stream,
        market: Option<&str>,
    ) -> Result<Option<&wire::Details>, Failure> {
        if !self.stream_current(stream) {
            return Err(Failure::Stopped);
        }
        if matches!(
            stream,
            metten_engine::sources::Stream::Book | metten_engine::sources::Stream::Trades
        ) {
            let market = market.ok_or(Failure::InvalidRequest)?;
            Ok(self.market_details.get(market).and_then(|d| {
                d[usize::from(stream == metten_engine::sources::Stream::Trades)].as_ref()
            }))
        } else {
            if market.is_some() {
                return Err(Failure::InvalidRequest);
            }
            Ok(self.details[stream as usize].as_ref())
        }
    }
    fn paper_reader(&self, paper: &mut Paper) -> Result<Arc<PaperReader>, Failure> {
        if let Some(reader) = paper.reader.upgrade() {
            return Ok(reader);
        }
        paper.reader_id = paper.reader_id.checked_add(1).ok_or(Failure::Capacity)?;
        paper.unread = [false; 6];
        let reader = Arc::new(PaperReader {
            paper: self.paper.clone(),
            id: paper.reader_id,
        });
        paper.reader = Arc::downgrade(&reader);
        Ok(reader)
    }
    /// Marks `provider` failed as its connection does, before the worker hears of it.
    #[cfg(test)]
    pub fn fail_provider(&self, provider: Provider) {
        let mut paper = self.paper.lock().unwrap();
        paper.lose_provider(provider, "stream", Failure::Transport);
    }
    /// Marks Kalshi's market streams refused as the worker does, before it revokes its view.
    #[cfg(test)]
    pub fn refuse_market_streams(&self) {
        let mut paper = self.paper.lock().unwrap();
        paper.stop_streams(&MARKET_STREAMS, format_args!("refused"));
    }
    #[cfg(test)]
    pub fn during_next_read(&self, event: impl FnOnce() + Send + 'static) {
        self.paper.lock().unwrap().during_read = Some(Box::new(event));
    }
    /// The published facts an observed paper run translates. Times are UTC ms on the source owner's
    /// clock. With `wanted`, the driver's read: it asks the metadata task to read those markets'
    /// final results after close (markets still wanted keep their place in the read rotation, new
    /// ones join at its end) and takes every accepted change since its last read. Without, a peek
    /// that changes nothing (Go's eligibility check).
    pub fn paper_frame(
        &self,
        wanted: Option<&[(String, i64)]>,
    ) -> Result<crate::paper::Frame, Failure> {
        use metten_engine::sources::{Connection, STREAMS, Stream};
        use metten_engine::strategy::{BindingScope, Source};
        let source_utc = self.epoch_utc_ms.saturating_add(
            i64::try_from(self.epoch.elapsed().as_millis()).map_err(|_| Failure::Unavailable)?,
        );
        let read_utc = utc_now_ms()?;
        if read_utc.abs_diff(source_utc) > MAX_INTAKE_AGE.as_millis() as u64 {
            return Err(Failure::Stopped);
        }
        let mut paper = self.paper.lock().map_err(|_| Failure::Stopped)?;
        if wanted.is_some() && paper.reader.strong_count() == 0 {
            // A new subscription starts from current facts, not the previous reader's loss.
            paper.reset_reader();
        }
        // Each stream's live restart counter, net of view rollovers.
        let live_epochs = |paper: &Paper| {
            STREAMS.map(|s| {
                self.gates[s as usize]
                    .load(Ordering::SeqCst)
                    .wrapping_sub(paper.view_revocations[s as usize])
            })
        };
        let deferred = |paper: &mut Paper| -> Result<crate::paper::Frame, Failure> {
            let mut frame = crate::paper::Frame {
                series: self.series,
                deferred: true,
                ..Default::default()
            };
            if wanted.is_some() {
                // A first read may race publication. Keep listening without claiming any data.
                if paper.listening.is_none() {
                    paper.listening = self
                        .memory
                        .reserve(PAPER_QUEUE_BYTES)
                        .ok()
                        .map(|charge| (Arc::new(charge), Instant::now()));
                    if paper.listening.is_none() {
                        paper.lose_all("no memory for the read queue");
                    }
                    // A restart before the first draining read must still count as one.
                    paper.read_epochs = Some(live_epochs(paper));
                }
                frame.reader = Some(self.paper_reader(paper)?);
            }
            Ok(frame)
        };
        let snapshot = match self.snapshot() {
            Ok(snapshot) => snapshot,
            Err(error) => {
                // A stopped owner never publishes again: that loses every stream.
                if self.worker_signal.as_ref().is_some_and(|s| *s.borrow())
                    || self
                        .gates
                        .iter()
                        .any(|gate| gate.load(Ordering::SeqCst) == u64::MAX)
                {
                    paper.clear_changes();
                    paper.lose_all("source owner failed");
                    return Err(error);
                }
                // Otherwise the owner revoked a view it has yet to replace. Take nothing and keep
                // the queue: the next view's connections and stream counters, with the losses
                // already marked, name exactly the streams that were lost (issue #177).
                return deferred(&mut paper);
            }
        };
        #[cfg(test)]
        if let Some(event) = paper.during_read.take() {
            event();
        }
        // Never pass a frame accepted by transport but still awaiting its decoding slot.
        let mut now = snapshot.at_ms;
        for pending in paper.pending.values() {
            let receipt = u64::try_from(pending.saturating_duration_since(self.epoch).as_millis())
                .map_err(|_| Failure::Unavailable)?;
            let Some(through) = receipt.checked_sub(1) else {
                return deferred(&mut paper);
            };
            now = now.min(through);
        }
        // A frame received in a millisecond the last read already covered stays held at that read:
        // a step back would read as a clock rebase and restart every stream.
        now = now.max(paper.through);
        paper.through = now;
        let utc = |ms: u64| {
            self.epoch_utc_ms
                .saturating_add(i64::try_from(ms).unwrap_or(i64::MAX))
        };
        let open = |source: Source, stream: Stream| {
            self.enabled[source as usize]
                && !self.blocked[stream as usize]
                && snapshot
                    .sources
                    .iter()
                    .any(|(s, c)| *s == source && *c == Connection::Open)
        };
        let current = |value: &crate::paper::FrameValue| {
            snapshot.bindings.iter().any(|b| {
                b.initialized
                    && value.value.is_some()
                    && b.value == value.value
                    && b.requirement.source == value.source
                    && b.requirement.field == value.field
                    && match &b.binding.scope {
                        BindingScope::Underlying => value.market.is_none(),
                        BindingScope::Contract {
                            market_id, side, ..
                        } => {
                            value.market.as_deref() == Some(market_id) && value.side == Some(*side)
                        }
                        BindingScope::Market { market_id } => {
                            value.market.as_deref() == Some(market_id)
                        }
                    }
            })
        };
        let mut seeds: Vec<(i64, usize, Vec<crate::paper::FrameValue>)> = Vec::new();
        for (_, stream, value) in paper
            .values
            .iter()
            .filter(|(receipt, _, value)| *receipt <= now && current(value))
        {
            if let Some((_, _, values)) = seeds.iter_mut().find(|(_, s, _)| s == stream) {
                values.push(value.clone());
            } else {
                seeds.push((utc(now), *stream, vec![value.clone()]));
            }
        }
        let markets: Vec<_> = paper
            .markets
            .values()
            .filter(|(receipt, m)| {
                *receipt <= now
                    && snapshot
                        .markets
                        .iter()
                        .any(|s| s.descriptor.market_id == m.ticker)
            })
            .map(|(_, m)| {
                let mut value = m.clone();
                value.verified &= snapshot
                    .markets
                    .iter()
                    .any(|state| state.descriptor.market_id == value.ticker && state.verified);
                value
            })
            .collect();
        if let Some(tickers) = wanted {
            let previous = paper.wanted.clone();
            paper.wanted.retain(|t| tickers.contains(t));
            for ticker in tickers.iter().take(64) {
                if !paper.wanted.contains(ticker) {
                    paper.wanted.push(ticker.clone());
                }
            }
            if previous.len() != paper.wanted.len()
                || previous.iter().any(|t| !paper.wanted.contains(t))
            {
                paper.tried.clear();
            }
        }
        let mut frame = crate::paper::Frame {
            series: self.series,
            read_utc,
            now_utc: utc(now),
            open: [
                open(Source::Kalshi, Stream::Book),
                open(Source::Brti, Stream::Brti),
                open(Source::Coinbase, Stream::Coinbase),
                open(Source::Kraken, Stream::Kraken),
            ],
            outage: if snapshot
                .sources
                .iter()
                .any(|(s, c)| *s == Source::Kalshi && *c == Connection::Disconnected)
            {
                paper.outage()
            } else {
                let refused = MARKET_STREAMS.iter().any(|s| self.blocked[*s as usize])
                    || (paper.result_unread && !paper.wanted.is_empty());
                (paper.kalshi_closed && !refused && open(Source::Kalshi, Stream::Book))
                    .then_some(crate::paper::Outage::Closed)
            },
            heard_utc: paper.heard.map(|h| h.filter(|ms| *ms <= now).map(utc)),
            // The counters of the view these prices come from, not the live ones: a gap since the
            // check above is the next view's, which no longer shows the prices from before it.
            epochs: STREAMS
                .map(|s| self.epochs[s as usize].wrapping_sub(paper.view_revocations[s as usize])),
            markets,
            seeds,
            results: paper
                .found
                .iter()
                .filter(|(_, _, _, receipt)| *receipt <= utc(now))
                .cloned()
                .collect(),
            rotated: !paper.wanted.is_empty()
                && paper.wanted.iter().all(|request| {
                    paper.tried.contains(request)
                        || paper.found.iter().any(|(ticker, _, close, _)| {
                            ticker == &request.0 && close == &request.1
                        })
                }),
            ..Default::default()
        };
        if wanted.is_none() {
            return Ok(frame);
        }
        let next = self
            .memory
            .reserve(PAPER_QUEUE_BYTES)
            .ok()
            .map(|charge| (Arc::new(charge), Instant::now()));
        let previous = std::mem::replace(&mut paper.listening, next);
        for stream in (0..6).filter(|&s| paper.refused[s] > 0) {
            // Each record is one change or one confirmation; the count is the whole burst.
            paper.log_loss(
                &[STREAMS[stream]],
                format_args!(
                    "{:?} queue full: {} records in {} ms since the last read",
                    STREAMS[stream],
                    paper.counts[stream] + paper.refused[stream],
                    previous
                        .as_ref()
                        .map_or(0, |(_, read)| read.elapsed().as_millis())
                ),
            );
        }
        paper.refused = [0; 6];
        frame.charge = previous.map(|(charge, _)| charge);
        frame.lost = std::mem::take(&mut paper.lost);
        if paper.listening.is_none() {
            // Logged once: a frame already all lost means the reservation failed last read too.
            if frame.lost == [true; 6] {
                paper.lost = [true; 6];
            } else {
                paper.lose_all("no memory for the read queue");
            }
        }
        let mut retained = Vec::new();
        for (receipt, stream, values) in std::mem::take(&mut paper.changes) {
            // A pending receipt must not carry lost prices into the next read after the flag clears.
            if frame.lost[stream] {
                continue;
            }
            // Still held when its stream's counter moved, so it may predate that restart: the run
            // treats the move as a loss and must not take this as a later quote.
            if receipt > now
                && paper
                    .read_epochs
                    .is_some_and(|old| old[stream] != frame.epochs[stream])
            {
                continue;
            }
            if receipt <= now {
                // A Coinbase trade is not a confirmation; only its heartbeat is (decision 7).
                if stream != Stream::Coinbase as usize {
                    frame.confirmations.push((utc(receipt), stream));
                }
                frame.changes.push((utc(receipt), stream, values));
            } else {
                retained.push((receipt, stream, values));
            }
        }
        paper.changes = retained;
        paper.read_epochs = Some(frame.epochs);
        let book = Stream::Book as usize;
        if frame.lost[book] {
            paper.quiet_book_receipts.clear();
        }
        paper.quiet_book_receipts.retain(|&receipt| {
            if receipt > now {
                return true;
            }
            frame.confirmations.push((utc(receipt), book));
            false
        });
        for (receipt, stream) in std::mem::take(&mut paper.confirmations) {
            if receipt <= now {
                frame.confirmations.push((utc(receipt), stream));
            } else {
                paper.confirmations.push((receipt, stream));
            }
        }
        for (receipt, market) in std::mem::take(&mut paper.metadata) {
            if receipt <= now {
                frame.metadata.push((utc(receipt), market));
            } else {
                paper.metadata.push((receipt, market));
            }
        }
        // Initial/recovered epochs may use present evidence, without backdating any price history.
        for (stream, heard) in paper.heard.iter().enumerate() {
            if let Some(heard) = heard.filter(|ms| *ms <= now)
                && !frame.confirmations.contains(&(utc(heard), stream))
            {
                frame.confirmations.push((utc(heard), stream));
            }
        }
        let mut counts = [0; 6];
        for (_, stream, _) in &paper.changes {
            counts[*stream] += 1;
        }
        for (_, stream) in &paper.confirmations {
            counts[*stream] += 1;
        }
        counts[Stream::Metadata as usize] += paper.metadata.len();
        paper.counts = counts;
        frame.reader = Some(self.paper_reader(&mut paper)?);
        if paper.wake.as_ref().is_none_or(|wake| !wake.wakes_caller()) {
            paper.wake = Some(Arc::new(IntakeWake::default()));
        }
        frame.wake = paper.wake.clone();
        Ok(frame)
    }
    pub fn snapshot(&self) -> Result<&metten_engine::sources::SourceSnapshot, Failure> {
        if self.schedule.borrow().is_some() {
            return Err(Failure::Stopped);
        }
        if self.worker_signal.as_ref().is_some_and(|s| *s.borrow()) {
            return Err(Failure::Stopped);
        }
        if self.gates.iter().enumerate().any(|(i, g)| {
            let live = g.load(Ordering::SeqCst);
            live == u64::MAX || live != self.epochs[i]
        }) {
            return Err(Failure::Stopped);
        }
        if self.fences.iter().flatten().any(|(f, g)| !f.current(*g)) {
            return Err(Failure::Stopped);
        }
        Ok(&self.snapshot)
    }
}
impl SourceWorker {
    /// Kalshi's clock check at `at`, `passed` ms after its last look, on a clock that is right.
    #[cfg(test)]
    pub fn clock_check(&mut self, passed: i64, at: u64) {
        if clock_discontinuity(passed, passed, true) {
            self.snapshot(at).unwrap().schedule_loss(ScheduleLoss {
                epoch: Some(self.epoch_utc_ms),
                reason: metten_engine::sources::Unavailable::MetadataChanged,
                terminal: false,
            });
        }
        self.observe_schedule_loss(at).unwrap();
    }
    fn observe_schedule_loss(&mut self, at: u64) -> Result<(), Failure> {
        let pending = { *self.schedule.borrow() };
        let Some(loss) = pending else { return Ok(()) };
        revoke_gates(&self.gates, &MARKET_STREAMS)?;
        not_a_notice(&self.gates)?;
        self.kalshi.discard_book();
        let effect = self
            .state
            .invalidate(metten_engine::sources::Scope::Market, loss.reason, at, None)
            .map_err(|_| Failure::Protocol)?;
        let _ = effect;
        if let Some(epoch) = loss.epoch
            && epoch != self.epoch_utc_ms
        {
            // Preserve UTC schedules; move away from the other slot first to avoid overlap.
            let shift = self
                .epoch_utc_ms
                .checked_sub(epoch)
                .ok_or(Failure::Unavailable)?;
            let mut markets = self
                .state
                .snapshot(at)
                .map_err(|_| Failure::Protocol)?
                .markets;
            markets.sort_by_key(|market| market.descriptor.open_ms);
            if shift > 0 {
                markets.reverse();
            }
            for market in markets {
                let mut replacement = (*market.descriptor).clone();
                replacement.open_ms = replacement
                    .open_ms
                    .checked_add(shift)
                    .ok_or(Failure::Unavailable)?;
                replacement.close_ms = replacement
                    .close_ms
                    .checked_add(shift)
                    .ok_or(Failure::Unavailable)?;
                self.state
                    .apply(source_envelope(
                        at,
                        metten_engine::sources::SourceEvent::ReplaceMarket {
                            token: self.state.token(metten_engine::sources::Stream::Metadata),
                            expected: (*market.descriptor).clone(),
                            replacement,
                        },
                    ))
                    .map_err(|_| Failure::Protocol)?;
            }
            self.state
                .apply(source_envelope(
                    at,
                    metten_engine::sources::SourceEvent::Advance,
                ))
                .map_err(|_| Failure::Protocol)?;
            self.refresh_tickers()?;
            self.epoch_utc_ms = epoch;
            // Rebased receipt times prove nothing: paper freshness and coverage start again.
            if let Ok(mut paper) = self.paper.lock() {
                paper.epoch_utc_ms = Some(epoch);
                paper.heard = [None; 6];
                paper.clear_changes();
                paper.markets.clear();
                paper.values.clear();
                paper.lose_all("clock rebased after sleep or wake");
            }
        }
        if loss.terminal {
            if let Ok(mut paper) = self.paper.lock() {
                paper.stop_streams(
                    &MARKET_STREAMS,
                    format_args!("Kalshi market data stopped: {}", loss.reason.code()),
                );
            }
            for stream in MARKET_STREAMS {
                self.blocked[stream as usize] = true;
                self.refused[stream as usize] |=
                    loss.reason == metten_engine::sources::Unavailable::Access;
            }
            if let Some(progress) = &self.progress {
                progress.send_modify(|p| {
                    for stream in MARKET_STREAMS {
                        p.disable(stream);
                    }
                });
            }
        }
        self.schedule.send_if_modified(|pending| {
            if *pending == Some(loss) {
                *pending = None;
                true
            } else {
                false
            }
        });
        Ok(())
    }
    pub fn observe_stops(&mut self, at: u64) -> Result<(), Failure> {
        for provider in [Provider::Kalshi, Provider::Coinbase, Provider::Kraken] {
            if self.links[provider.index()]
                .as_ref()
                .is_some_and(|(f, g)| !f.current(*g))
            {
                let stream = provider_streams(provider)[0];
                self.connection(
                    provider,
                    self.state.token(stream),
                    metten_engine::sources::Connection::Disconnected,
                    at,
                )?;
            }
        }
        Ok(())
    }
}
pub(super) fn source_envelope(
    at: u64,
    event: metten_engine::sources::SourceEvent,
) -> metten_engine::sources::Envelope {
    metten_engine::sources::Envelope {
        clock: metten_engine::sources::Clock {
            at_ms: at,
            receipt_ms: at,
            received_through_ms: at,
            completed_frontier_ms: 0,
        },
        provider_identity: None,
        provider_time_utc: None,
        event,
    }
}
fn engine_provider(provider: Provider) -> metten_engine::sources::Provider {
    match provider {
        Provider::Kalshi => metten_engine::sources::Provider::Kalshi,
        Provider::Coinbase => metten_engine::sources::Provider::Coinbase,
        Provider::Kraken => metten_engine::sources::Provider::Kraken,
    }
}
/// An accepted price event as the observed paper run reads it: (stream, values), with the
/// quantity shown at each bound book price.
fn paper_change(event: &wire::Event) -> Option<(usize, Vec<crate::paper::FrameValue>)> {
    use metten_engine::strategy::Side;
    let wire::Event::Prices(p) = event else {
        return None;
    };
    let market: Option<Arc<str>> = p.market.as_deref().map(Into::into);
    let identity: Arc<str> = p.identity.as_str().into();
    let values = p
        .readings
        .iter()
        .map(|r| {
            // The quantity at a bound best price: [yes bid, no bid, yes ask, no ask].
            let quantity = match (&p.details, r.field, r.side) {
                (
                    Some(wire::Details::Book { quantities, .. }),
                    "bid" | "buyable_ask",
                    Some(side),
                ) => {
                    quantities
                        [usize::from(r.field == "buyable_ask") * 2 + usize::from(side == Side::No)]
                }
                _ => None,
            };
            crate::paper::FrameValue {
                source: p.stream.source(),
                field: r.field,
                side: r.side,
                market: market.clone(),
                value: r.value,
                quantity,
                identity: identity.clone(),
            }
        })
        .collect();
    Some((p.stream as usize, values))
}
fn apply_source_event(
    state: &mut metten_engine::sources::SourceState,
    number: &mut u64,
    event: wire::Event,
    tokens: &[metten_engine::sources::StreamToken; 6],
    clock: metten_engine::sources::Clock,
    lease: Option<u64>,
    consume: &mut impl FnMut(metten_engine::sources::SourceEffect) -> Result<(), Failure>,
) -> Result<Option<Instant>, Failure> {
    use metten_engine::{sources::*, strategy::BindingScope};
    let at = clock.at_ms;
    match event {
        wire::Event::Heartbeat | wire::Event::ControlAcknowledged(_) => Ok(None),
        wire::Event::Absent(stream) => consume(
            state
                .invalidate(Scope::Stream(stream), Unavailable::Awaiting, at, None)
                .map_err(|_| Failure::Protocol)?,
        )
        .map(|()| None),
        wire::Event::Gap(..)
        | wire::Event::ControlRejected(..)
        | wire::Event::SubscriptionEnded(..)
        | wire::Event::Unsubscribed(..) => Err(Failure::InvalidRequest),
        wire::Event::MetadataChanged => consume(
            state
                .invalidate(Scope::Market, Unavailable::MetadataChanged, at, None)
                .map_err(|_| Failure::Protocol)?,
        )
        .map(|()| None),
        wire::Event::Acknowledged(stream, _) => {
            if tokens[stream as usize] != state.token(stream) {
                return Ok(None);
            }
            consume(
                state
                    .apply(source_envelope(
                        at,
                        SourceEvent::Subscription {
                            stream,
                            token: tokens[stream as usize],
                            state: Subscription::Acknowledged,
                        },
                    ))
                    .map_err(|_| Failure::Protocol)?,
            )
            .map(|()| None)
        }
        wire::Event::Prices(prices) => {
            if tokens[prices.stream as usize] != state.token(prices.stream) {
                return Err(Failure::Stopped);
            }
            let source = prices.stream.source();
            let mut updates = Vec::new();
            for (binding, requirement, initialized) in
                state.bindings(at).map_err(|_| Failure::Protocol)?
            {
                if requirement.source != source {
                    continue;
                }
                let (market, side) = match &binding.scope {
                    BindingScope::Underlying => (None, None),
                    BindingScope::Market { market_id } => (Some(market_id.as_str()), None),
                    BindingScope::Contract {
                        market_id, side, ..
                    } => (Some(market_id.as_str()), Some(*side)),
                };
                if market != prices.market.as_deref() {
                    continue;
                }
                if let Some(reading) = prices
                    .readings
                    .iter()
                    .find(|r| r.field == requirement.field && r.side == side)
                {
                    if let Some(value) = reading.value {
                        let value = if prices.initialize || !initialized {
                            ValueUpdate::Initialize(value)
                        } else {
                            ValueUpdate::Observation {
                                number: number.checked_add(1).ok_or(Failure::Capacity)?,
                                value,
                            }
                        };
                        updates.push(BindingUpdate {
                            binding: (**binding).clone(),
                            unit: requirement.unit,
                            value: Some(value),
                            valid_until_ms: lease,
                        });
                    } else if initialized {
                        // Expire this absent side without changing the live subscription identity.
                        updates.push(BindingUpdate {
                            binding: (**binding).clone(),
                            unit: requirement.unit,
                            value: None,
                            valid_until_ms: Some(0),
                        });
                    }
                }
            }
            let priced = updates.iter().any(|update| update.value.is_some());
            if updates.is_empty() {
                return Ok(None);
            }
            *number = number.checked_add(1).ok_or(Failure::Capacity)?;
            let mut envelope = source_envelope(
                at,
                SourceEvent::Update {
                    stream: prices.stream,
                    token: tokens[prices.stream as usize],
                    updates,
                    coverage: vec![],
                },
            );
            envelope.clock = clock;
            envelope.provider_identity = Some(prices.identity);
            envelope.provider_time_utc = prices.time;
            let effect = state.apply(envelope).map_err(|_| Failure::Protocol)?;
            // Stamped at engine acceptance: later frame handling or the retry lock must not stretch or reorder it.
            let accepted = priced.then(Instant::now);
            consume(effect)?;
            Ok(accepted)
        }
    }
}

/// Native-only handle. Step 5 may expose a finite projection, never this sender or fixtures.
pub(super) enum SourceCommand {
    Connection {
        provider: Provider,
        state: metten_engine::sources::Connection,
        reply: tokio::sync::oneshot::Sender<Result<(), Failure>>,
    },
    FixtureMarkets {
        reply: tokio::sync::oneshot::Sender<Result<(), Failure>>,
    },
    Metadata {
        route: Route,
        bytes: memory::Bytes,
        epoch: i64,
        now: i64,
        token: metten_engine::sources::StreamToken,
        reply: tokio::sync::oneshot::Sender<Result<discovery::Parsed, Failure>>,
    },
    Markets {
        discovered: discovery::Discovered,
        token: metten_engine::sources::StreamToken,
        reply: tokio::sync::oneshot::Sender<Result<(), Failure>>,
    },
}
type Notice = (
    metten_engine::sources::StreamToken,
    metten_engine::sources::Connection,
    Option<Fence>,
);
type ControlSlot = Arc<std::sync::Mutex<Option<mpsc::Receiver<Control>>>>;
struct ControlOwner {
    slot: ControlSlot,
    receiver: Option<mpsc::Receiver<Control>>,
}
impl Drop for ControlOwner {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.slot.lock() {
            *slot = self.receiver.take();
        }
    }
}
#[derive(Clone)]
pub struct SourceHandle {
    pub(super) command: mpsc::Sender<SourceCommand>,
    desired: watch::Sender<DesiredSources>,
    gates: [Arc<AtomicU64>; 6],
    fixtures: [watch::Sender<Option<Fence>>; 3],
    epoch: Instant,
    memory: memory::Memory,
    #[cfg(test)]
    pub(super) schedule: watch::Sender<Option<ScheduleLoss>>,
    controls: [ControlSlot; 3],
    outbound: [mpsc::Sender<Control>; 3],
    notices: [watch::Sender<Option<Notice>>; 3],
    pub intake: mpsc::Sender<Intake>,
    paper: Arc<std::sync::Mutex<Paper>>,
    pub latest: watch::Receiver<Option<Arc<SourceView>>>,
    _base_charge: Arc<tokio::sync::OwnedSemaphorePermit>,
}
impl Coordinator {
    pub fn start_sources(&mut self, mut source: SourceWorker) -> Result<SourceHandle, Failure> {
        if self.stopping || self.worker.is_some() {
            return Err(Failure::Stopped);
        }
        source.worker_signal = Some(self.stop.clone());
        let base_charge = source._base_charge.clone();
        let memory = source.memory.clone();
        let epoch = source.epoch;
        let paper = source.paper.clone();
        #[cfg(test)]
        let schedule = source.schedule.clone();
        let channels: [_; 3] = std::array::from_fn(|_| mpsc::channel(7));
        let mut receivers: [ControlSlot; 3] =
            std::array::from_fn(|_| Arc::new(std::sync::Mutex::new(None)));
        let mut senders = Vec::new();
        for (i, (tx, rx)) in channels.into_iter().enumerate() {
            source.controls[i] = Some(tx.clone());
            senders.push(tx);
            receivers[i] = Arc::new(std::sync::Mutex::new(Some(rx)));
        }
        let outbound: [mpsc::Sender<Control>; 3] =
            senders.try_into().map_err(|_| Failure::Unavailable)?;
        let notices: [watch::Sender<Option<Notice>>; 3] =
            std::array::from_fn(|_| watch::channel(None).0);
        let notice_readers = notices.clone();
        let (desired, membership) = watch::channel(DesiredSources {
            enabled: source.enabled,
            revocations: source.seen_revocations,
        });
        let gates = source.gates.clone();
        let fixtures = std::array::from_fn(|_| watch::channel(None).0);
        let (command, mut command_rx) = mpsc::channel(1);
        #[cfg(test)]
        let (tx, mut rx) = match self.test_intake_capacity {
            Some(cap) => mpsc::channel(cap),
            None => intake(),
        };
        #[cfg(not(test))]
        let (tx, mut rx) = intake();
        let (publish, latest) = watch::channel(None);
        let stop = self.stop.subscribe();
        let lifetime = WorkerLifetime(self.stop.clone());
        self.worker = Some(std::thread::spawn(move || {
            let _lifetime = lifetime;
            let idle = Arc::new(IntakeWake::default());
            let waker = std::task::Waker::from(idle.clone());
            while !*stop.borrow() {
                // Claim the existing processing slot before clock/control work; decoding still follows all checks.
                let received = poll_intake(&mut rx, &waker);
                let mut at = match u64::try_from(epoch.elapsed().as_millis()) {
                    Ok(at) => at,
                    Err(_) => return,
                };
                if source.observe_membership(*membership.borrow(), at).is_err() {
                    return;
                }
                if source.observe_schedule_loss(at).is_err() {
                    return;
                }
                for provider in [Provider::Kalshi, Provider::Coinbase, Provider::Kraken] {
                    let mut notice = None;
                    notice_readers[provider.index()].send_if_modified(|n| {
                        notice = n.take();
                        false // Nothing waits for a notice to be taken.
                    });
                    if let Some((token, state, session)) = notice
                        && source.connection(provider, token, state, at).is_ok()
                        && let Some(session) = session
                    {
                        source.links[provider.index()] = Some((session.clone(), session.token()));
                    }
                }
                if source.observe_stops(at).is_err() || source.advance(at, |_| Ok(())).is_err() {
                    return;
                }
                let mut prepared = None;
                if let Ok(command) = command_rx.try_recv() {
                    match command {
                        SourceCommand::Connection {
                            provider,
                            state,
                            reply,
                        } => {
                            let stream = match provider {
                                Provider::Kalshi => metten_engine::sources::Stream::Book,
                                Provider::Coinbase => metten_engine::sources::Stream::Coinbase,
                                _ => metten_engine::sources::Stream::Kraken,
                            };
                            let token = source.state.token(stream);
                            let result = source.connection(provider, token, state, at).map(|_| ());
                            let _ = reply.send(result);
                        }
                        SourceCommand::FixtureMarkets { reply } => {
                            let result = (|| {
                                let markets: Vec<_> = [0, 900000]
                                    .into_iter()
                                    .enumerate()
                                    .map(|(i, open)| metten_engine::strategy::MarketDescriptor {
                                        series_id: "KXBTC15M".into(),
                                        market_id: format!("KXBTC15M-{i}"),
                                        contract_id: format!("contract-{i}"),
                                        open_ms: open,
                                        close_ms: open + 900000,
                                    })
                                    .collect();
                                let token =
                                    source.state.token(metten_engine::sources::Stream::Metadata);
                                source.install_markets(&markets, token, at, |_| Ok(()))?;
                                for market in markets {
                                    source
                                        .state
                                        .apply(source_envelope(
                                            at,
                                            metten_engine::sources::SourceEvent::Metadata {
                                                token: source.state.token(
                                                    metten_engine::sources::Stream::Metadata,
                                                ),
                                                market_id: market.market_id,
                                                verified: true,
                                            },
                                        ))
                                        .map_err(|_| Failure::Protocol)?;
                                }
                                Ok(())
                            })();
                            prepared = Some((reply, result));
                        }
                        SourceCommand::Markets {
                            discovered,
                            token,
                            reply,
                        } => {
                            let result = if reply.is_closed() {
                                Err(Failure::Stopped)
                            } else {
                                source
                                    .install_markets(&discovered.markets, token, at, |_| Ok(()))
                                    .and_then(|()| {
                                        source.install_references(&discovered.references, at)
                                    })
                            };
                            let _ = reply.send(result);
                        }
                        SourceCommand::Metadata {
                            route,
                            bytes,
                            epoch,
                            now,
                            token,
                            reply,
                        } => {
                            if !reply.is_closed() {
                                let result = if token
                                    != source.state.token(metten_engine::sources::Stream::Metadata)
                                {
                                    Err(Failure::Stopped)
                                } else {
                                    discovery::parse(
                                        &route,
                                        bytes.as_slice(),
                                        epoch,
                                        now,
                                        &source.memory,
                                    )
                                };
                                let _ = reply.send(result);
                            }
                        }
                    }
                }
                let mut dispatched = None;
                let mut processed = false;
                let mut next_item = received;
                let mut burst = 0usize;
                loop {
                    match next_item {
                        Ok(mut item) => {
                            processed = true;
                            burst += 1;
                            dispatched = item.completion.take();
                            at = at.max(
                                u64::try_from(epoch.elapsed().as_millis()).unwrap_or(u64::MAX),
                            );
                            // Apply any pending provider connection notice before decoding this
                            // item so a newly opened connection is never overtaken by its first
                            // message during a burst.
                            for provider in [Provider::Kalshi, Provider::Coinbase, Provider::Kraken]
                            {
                                let mut notice = None;
                                notice_readers[provider.index()].send_if_modified(|n| {
                                    notice = n.take();
                                    false
                                });
                                if let Some((token, state, session)) = notice
                                    && source.connection(provider, token, state, at).is_ok()
                                    && let Some(session) = session
                                {
                                    source.links[provider.index()] =
                                        Some((session.clone(), session.token()));
                                }
                            }
                            if source.observe_schedule_loss(at).is_err()
                                || source.observe_stops(at).is_err()
                                || source.advance(at, |_| Ok(())).is_err()
                            {
                                return;
                            }
                            let result = source.process(item, at, 0, |_| Ok(()));
                            if matches!(result, Err(Failure::Stopped | Failure::InvalidRequest))
                                && let Some(reply) = dispatched.take()
                            {
                                let _ = reply.send(Err(Failure::Stopped));
                            }
                            if dispatched.is_some()
                                || burst >= 64
                                || !command_rx.is_empty()
                                || *stop.borrow()
                            {
                                break;
                            }
                            next_item = rx.try_recv();
                        }
                        Err(mpsc::error::TryRecvError::Disconnected) => return,
                        Err(mpsc::error::TryRecvError::Empty) => break,
                    }
                }
                if source.observe_schedule_loss(at).is_err() {
                    return;
                }
                #[cfg(test)]
                std::thread::sleep(source.publish_delay);
                match source.snapshot(at) {
                    Ok(view) => {
                        publish.send_replace(Some(Arc::new(view)));
                        // Only now does a connection that opens see these markets and subscribe to them.
                        if let Some((reply, result)) = prepared {
                            let _ = reply.send(result);
                        }
                        if let Some(reply) = dispatched {
                            let _ = reply.send(Ok(()));
                        }
                        if let Ok(paper) = source.paper.lock() {
                            paper.wake_reader();
                        }
                    }
                    Err(Failure::Stopped) if source.schedule.borrow().is_some() => (),
                    Err(_) => return,
                }
                if !processed {
                    idle.wait(Duration::from_micros(1500));
                }
            }
            let stopped = source
                .state
                .stop(u64::try_from(epoch.elapsed().as_millis()).unwrap_or(u64::MAX));
            let _ = stopped;
        }));
        Ok(SourceHandle {
            desired,
            gates,
            fixtures,
            intake: tx,
            paper,
            latest,
            memory,
            epoch,
            #[cfg(test)]
            schedule,
            command,
            controls: receivers,
            outbound,
            notices,
            _base_charge: base_charge,
        })
    }
}

impl SourceWorker {
    /// A discovery completion retains the metadata token captured before its request.
    pub fn install_markets(
        &mut self,
        markets: &[metten_engine::strategy::MarketDescriptor],
        token: metten_engine::sources::StreamToken,
        at: u64,
        mut consume: impl FnMut(metten_engine::sources::SourceEffect) -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        use metten_engine::{sources::*, strategy::BindingScope};
        if markets.len() > 2
            || token != self.state.token(Stream::Metadata)
            || markets
                .iter()
                .any(|m| i128::from(m.close_ms) <= i128::from(at))
        {
            return Err(Failure::Stopped);
        }
        // The last guard against one series' markets reaching another's strategies.
        let series = self.state.series().ticker;
        if markets.iter().any(|m| m.series_id != series) {
            return Err(Failure::Protocol);
        }
        if markets.is_empty() {
            self.state.snapshot(at).map_err(|_| Failure::Protocol)?;
        }
        for descriptor in markets {
            let before = self.state.snapshot(at).map_err(|_| Failure::Protocol)?;
            if let Some(old) = before
                .markets
                .iter()
                .find(|m| m.descriptor.market_id == descriptor.market_id)
            {
                if *old.descriptor != *descriptor {
                    self.kalshi.discard_book();
                    revoke_gates(
                        &self.gates,
                        &[Stream::Book, Stream::Trades, Stream::Metadata],
                    )?;
                    not_a_notice(&self.gates)?;
                    let effect = self
                        .state
                        .apply(source_envelope(
                            at,
                            SourceEvent::ReplaceMarket {
                                token,
                                expected: (*old.descriptor).clone(),
                                replacement: descriptor.clone(),
                            },
                        ))
                        .map_err(|_| Failure::Protocol)?;
                    consume(effect)?;
                    // Replacement deliberately needs a new request, not a re-labelled old response.
                    return Err(Failure::Stopped);
                }
            } else {
                let mut next = before
                    .bindings
                    .iter()
                    .map(|b| b.binding.binding_id)
                    .max()
                    .unwrap_or(0);
                let mut bindings = Vec::new();
                for requirement in self.requirements.iter().filter(|r| !r.is_underlying()) {
                    use metten_engine::strategy::{BindingDescriptor, Side, SourceSide};
                    let scopes = if requirement.instrument == "current_market" {
                        vec![BindingScope::Market {
                            market_id: descriptor.market_id.clone(),
                        }]
                    } else {
                        let sides = match requirement.side {
                            Some(SourceSide::Selected) => vec![Side::Yes, Side::No],
                            Some(SourceSide::Fixed(s)) => vec![s],
                            None => return Err(Failure::Protocol),
                        };
                        sides
                            .into_iter()
                            .map(|side| BindingScope::Contract {
                                market_id: descriptor.market_id.clone(),
                                contract_id: descriptor.contract_id.clone(),
                                side,
                            })
                            .collect()
                    };
                    for scope in scopes {
                        next = next.checked_add(1).ok_or(Failure::Capacity)?;
                        bindings.push(BindingDescriptor {
                            binding_id: next,
                            input_id: requirement.input_id.clone(),
                            scope,
                        });
                    }
                }
                #[cfg(test)]
                let capabilities = if self.lease.is_some() {
                    bindings
                        .iter()
                        .map(|b| {
                            (
                                b.binding_id,
                                Capabilities {
                                    current: None,
                                    observations: None,
                                    history: None,
                                },
                            )
                        })
                        .collect()
                } else {
                    vec![]
                };
                #[cfg(not(test))]
                let capabilities = vec![];
                consume(
                    self.state
                        .apply(source_envelope(
                            at,
                            SourceEvent::RegisterMarket {
                                token,
                                descriptor: descriptor.clone(),
                                bindings,
                                capabilities,
                            },
                        ))
                        .map_err(|_| Failure::Protocol)?,
                )?;
            }
            consume(
                self.state
                    .apply(source_envelope(
                        at,
                        SourceEvent::Metadata {
                            token,
                            market_id: descriptor.market_id.clone(),
                            verified: true,
                        },
                    ))
                    .map_err(|_| Failure::Protocol)?,
            )?;
        }
        let snapshot = self.state.snapshot(at).map_err(|_| Failure::Protocol)?;
        self.paper
            .lock()
            .map_err(|_| Failure::Stopped)?
            .record_markets(&snapshot, at, self.epoch_utc_ms);
        self.refresh_tickers()?;
        if let Some(progress) = &self.progress {
            progress.send_modify(|p| {
                p.tokens[Stream::Metadata as usize] = Some(self.state.token(Stream::Metadata))
            });
            let trade_token = self.state.token(Stream::Trades);
            let sent_trade_token = { progress.borrow().tokens[Stream::Trades as usize] };
            if sent_trade_token != Some(trade_token)
                && !self.tickers.is_empty()
                && !self.blocked[Stream::Trades as usize]
                && let Some(sid) = self.trade_sid
            {
                self.command_id = self.command_id.checked_add(1).ok_or(Failure::Capacity)?;
                progress.send_modify(|p| {
                    p.recover(Control::KalshiTradeUpdate {
                        id: self.command_id,
                        sid,
                        action: BookAction::Add,
                        markets: self.tickers.clone(),
                        token: trade_token,
                    })
                });
            }
            let token = self.state.token(Stream::Book);
            let sent_book_token = { progress.borrow().tokens[Stream::Book as usize] };
            if sent_book_token != Some(token)
                && !self.tickers.is_empty()
                && !self.blocked[Stream::Book as usize]
                && let Some(sid) = self.book_sid
            {
                self.command_id = self.command_id.checked_add(1).ok_or(Failure::Capacity)?;
                progress.send_modify(|p| {
                    p.recover(Control::KalshiBookUpdate {
                        id: self.command_id,
                        sid,
                        action: BookAction::Snapshot,
                        markets: self.tickers.clone(),
                        token: Some(token),
                    })
                });
            }
        }
        Ok(())
    }
    /// Shows each market's `floor_strike` as its opening reference (decision 9, pending the
    /// lead's read-only rules check). It stays display evidence until an observed run uses it.
    pub fn install_references(
        &mut self,
        references: &[(String, metten_engine::strategy::Decimal)],
        at: u64,
    ) -> Result<(), Failure> {
        use metten_engine::{sources::*, strategy::BindingScope};
        let view = self.state.snapshot(at).map_err(|_| Failure::Protocol)?;
        let updates: Vec<_> = references
            .iter()
            .filter_map(|(ticker, value)| {
                let b = view.bindings.iter().find(|b| {
                    b.requirement.field == "opening_reference"
                        && matches!(&b.binding.scope, BindingScope::Market { market_id } if market_id == ticker)
                })?;
                Some(BindingUpdate {
                    binding: (*b.binding).clone(),
                    unit: b.requirement.unit,
                    value: Some(ValueUpdate::Initialize(*value)),
                    valid_until_ms: None,
                })
            })
            .collect();
        if updates.is_empty() {
            return Ok(());
        }
        self.state
            .apply(source_envelope(
                at,
                SourceEvent::Update {
                    stream: Stream::Metadata,
                    token: self.state.token(Stream::Metadata),
                    updates,
                    coverage: vec![],
                },
            ))
            .map_err(|_| Failure::Protocol)?;
        let snapshot = self.state.snapshot(at).map_err(|_| Failure::Protocol)?;
        let mut paper = self.paper.lock().map_err(|_| Failure::Stopped)?;
        paper.heard[Stream::Metadata as usize] = Some(at);
        if paper.claim(Stream::Metadata as usize) {
            paper.confirmations.push((at, Stream::Metadata as usize));
        }
        paper.record_markets(&snapshot, at, self.epoch_utc_ms);
        Ok(())
    }
    fn refresh_tickers(&mut self) -> Result<(), Failure> {
        use metten_engine::{sources::Stream, strategy::Source};
        if self
            .state
            .market_ids()
            .eq(self.tickers.iter().map(String::as_str))
        {
            return Ok(());
        }
        let tickers: Vec<_> = self.state.market_ids().map(str::to_owned).collect();
        let added: Vec<_> = tickers
            .iter()
            .filter(|t| !self.tickers.contains(t))
            .cloned()
            .collect();
        let removed: Vec<_> = self
            .tickers
            .iter()
            .filter(|t| !tickers.contains(t))
            .cloned()
            .collect();
        self.kalshi.retain(&tickers);
        Arc::make_mut(&mut self.market_details).retain(|id, _| tickers.contains(id));
        // Queued changes may precede the close; only the latest-price cache retires here.
        self.paper
            .lock()
            .map_err(|_| Failure::Stopped)?
            .values
            .retain(|(_, _, value)| {
                value
                    .market
                    .as_deref()
                    .is_none_or(|id| tickers.iter().any(|t| t == id))
            });
        if let Some(outbound) = &self.controls[0] {
            for (stream, sid, channel) in [
                (Stream::Book, self.book_sid, Channel::Book),
                (Stream::Trades, self.trade_sid, Channel::Trade),
            ] {
                let needed = self.requirements.iter().any(|r| {
                    r.source == Source::Kalshi
                        && r.instrument != "current_market"
                        && (r.field == "last_trade") == (stream == Stream::Trades)
                });
                if !needed || self.blocked[stream as usize] || self.kalshi.retiring(stream) {
                    continue;
                }
                for (markets, action) in [(&removed, BookAction::Delete), (&added, BookAction::Add)]
                {
                    if markets.is_empty() {
                        continue;
                    }
                    self.command_id = self.command_id.checked_add(1).ok_or(Failure::Capacity)?;
                    let token = self.state.token(stream);
                    let control = match sid {
                        Some(sid) if stream == Stream::Book => Control::KalshiBookUpdate {
                            id: self.command_id,
                            sid,
                            action,
                            markets: markets.clone(),
                            token: Some(token),
                        },
                        Some(sid) => Control::KalshiTradeUpdate {
                            id: self.command_id,
                            sid,
                            action,
                            markets: markets.clone(),
                            token,
                        },
                        None if matches!(action, BookAction::Add) => Control::KalshiSubscribe {
                            id: self.command_id,
                            channel,
                            markets: tickers.clone(),
                        },
                        None => continue,
                    };
                    outbound.try_send(control).map_err(|_| Failure::Capacity)?;
                }
            }
        }
        self.tickers = tickers;
        Ok(())
    }
    pub fn advance(
        &mut self,
        at: u64,
        mut consume: impl FnMut(metten_engine::sources::SourceEffect) -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        if at < self.at {
            return Err(Failure::InvalidRequest);
        }
        let mut markets: Vec<_> = (self.state.markets(at))
            .map_err(|_| Failure::Protocol)?
            .map(|(market, verified)| (market.clone(), verified))
            .collect();
        let current = self.state.current_market().map(str::to_owned);
        if markets
            .iter()
            .any(|(m, _)| i128::from(m.close_ms) <= i128::from(at))
        {
            // The rollover fences stale views; for paper it is continuity, not a loss.
            let mut paper = self.paper.lock().map_err(|_| Failure::Stopped)?;
            revoke_gates(&self.gates, &MARKET_STREAMS)?;
            for stream in MARKET_STREAMS {
                paper.view_revocations[stream as usize] =
                    paper.view_revocations[stream as usize].wrapping_add(1);
            }
        }
        markets.sort_by_key(|(m, _)| m.open_ms);
        for (market, _) in &markets {
            let Ok(opening) = u64::try_from(market.open_ms) else {
                continue;
            };
            if self.at <= opening && opening <= at && i128::from(at) < i128::from(market.close_ms) {
                // Never give post-opening readiness or invalidity an earlier source clock.
                let preparation = match self.state.snapshot(opening) {
                    Ok(view) => view,
                    Err(error) if error.code == "invalid_request" => continue,
                    Err(_) => return Err(Failure::Protocol),
                };
                drop(preparation);
                consume(
                    self.state
                        .apply(source_envelope(
                            opening,
                            metten_engine::sources::SourceEvent::Boundary {
                                market_id: market.market_id.clone(),
                            },
                        ))
                        .map_err(|_| Failure::Protocol)?,
                )?;
            }
        }
        if let Some((market, _)) = markets.iter().find(|(m, verified)| {
            *verified
                && i128::from(m.open_ms) < i128::from(at)
                && i128::from(at) < i128::from(m.close_ms)
                && current.as_deref() != Some(m.market_id.as_str())
        }) {
            consume(
                self.state
                    .apply(source_envelope(
                        at,
                        metten_engine::sources::SourceEvent::Metadata {
                            token: self.state.token(metten_engine::sources::Stream::Metadata),
                            market_id: market.market_id.clone(),
                            verified: true,
                        },
                    ))
                    .map_err(|_| Failure::Protocol)?,
            )?;
        }
        consume(
            self.state
                .apply(source_envelope(
                    at,
                    metten_engine::sources::SourceEvent::Advance,
                ))
                .map_err(|_| Failure::Protocol)?,
        )?;
        self.at = at;
        self.refresh_tickers()
    }
}

impl Coordinator {
    /// Explicit native setup only; startup and screen refresh never call this.
    fn start_fixture(&mut self, provider: Provider, handle: &SourceHandle) -> Result<(), Failure> {
        let session = self.fence(provider).session()?;
        let link = handle.fixtures[provider.index()].clone();
        let notice = handle.notices[provider.index()].clone();
        let mut latest = handle.latest.clone();
        let mut stop = self.cancellation(provider);
        let charge = handle.memory.reserve(4 * MAX_BYTES)?;
        let slot = handle.controls[provider.index()].clone();
        let receiver = slot
            .lock()
            .map_err(|_| Failure::Unavailable)?
            .take()
            .ok_or(Failure::StillStopping)?;
        let mut controls = ControlOwner {
            slot,
            receiver: Some(receiver),
        };
        self.spawn(provider,async move {
            let _session_lifetime=ProviderLifetime(session.clone());
            let _charge=charge;
            loop {
                if *stop.borrow() {return}
                let snapshot=latest.borrow().clone();
                if let Some(view)=snapshot
                    && let Ok(snapshot)=view.snapshot() {
                        let stream=match provider {Provider::Kalshi=>metten_engine::sources::Stream::Book,Provider::Coinbase=>metten_engine::sources::Stream::Coinbase,_=>metten_engine::sources::Stream::Kraken};
                        let token=snapshot.streams.iter().find(|(s,_,_)|*s==stream).unwrap().2;
                        notice.send_replace(Some((token,metten_engine::sources::Connection::Open,Some(session.clone()))));
                        link.send_replace(Some(session.clone()));
                        break;
                }
                tokio::select! { _=stop.changed()=>return, _=latest.changed()=>() }
            }
            loop {tokio::select!{biased; _=stop.changed()=>break, command=controls.receiver.as_mut().unwrap().recv()=>{if command.is_none(){break}}}}
            link.send_replace(None);
        })
    }
    pub fn start_provider(
        &mut self,
        provider: Provider,
        transport: Arc<transport::Transport>,
        handle: &mut SourceHandle,
        credential: Option<(String, signing::Key)>,
    ) -> Result<(), Failure> {
        if transport.is_isolated() {
            return self.start_fixture(provider, handle);
        }
        if !handle.memory.same_owner(transport.memory()) {
            return Err(Failure::InvalidRequest);
        }
        let slot = handle.controls[provider.index()].clone();
        let receiver = slot
            .lock()
            .map_err(|_| Failure::Unavailable)?
            .take()
            .ok_or(Failure::InvalidRequest)?;
        let mut controls = ControlOwner {
            slot,
            receiver: Some(receiver),
        };
        let outbound = handle.outbound[provider.index()].clone();
        let intake = handle.intake.clone();
        let paper = handle.paper.clone();
        let mut latest = handle.latest.clone();
        let metadata_command = handle.command.clone();
        let epoch = handle.epoch;
        let notice = handle.notices[provider.index()].clone();
        let parent = self.fence(provider);
        let mut stop = self.cancellation(provider);
        let base_charge = handle._base_charge.clone();
        self.spawn(provider, async move {
            // Made by the task itself: a start that a stop refuses has no end to log.
            let mut end = ProviderEnd {
                series: transport.series().ticker,
                provider,
                why: "cancelled or panicked".into(),
                paper: paper.clone(),
            };
            let _base_charge = base_charge;
            // Failures in a row that the transport does not space out itself.
            let mut failures = 0;
            let mut late = false;
            let mut obsolete = None;
            let mut metadata_validated = false;
            let context_for = |view: &Arc<SourceView>| {
                let v = &view.snapshot;
                let tokens = metten_engine::sources::STREAMS.map(|s| {
                    v.streams
                        .iter()
                        .find(|(stream, _, _)| *stream == s)
                        .unwrap()
                        .2
                });
                let tickers = v
                    .markets
                    .iter()
                    .map(|m| m.descriptor.market_id.clone())
                    .collect::<Vec<_>>();
                let mut streams = Vec::new();
                for requirement in view.requirements.iter() {
                    let stream = match requirement.source {
                        metten_engine::strategy::Source::Kalshi
                            if requirement.instrument == "current_market" =>
                        {
                            metten_engine::sources::Stream::Metadata
                        }
                        metten_engine::strategy::Source::Kalshi
                            if requirement.field == "last_trade" =>
                        {
                            metten_engine::sources::Stream::Trades
                        }
                        metten_engine::strategy::Source::Kalshi => {
                            metten_engine::sources::Stream::Book
                        }
                        metten_engine::strategy::Source::Brti => {
                            metten_engine::sources::Stream::Brti
                        }
                        metten_engine::strategy::Source::Coinbase => {
                            metten_engine::sources::Stream::Coinbase
                        }
                        metten_engine::strategy::Source::Kraken => {
                            metten_engine::sources::Stream::Kraken
                        }
                    };
                    if view.enabled[requirement.source as usize]
                        && !view.refused[stream as usize]
                        && !streams.contains(&stream)
                    {
                        streams.push(stream)
                    }
                }
                (tokens, tickers, streams, view.epoch_utc_ms)
            };
            loop {
                if !parent.current(parent.token()) || *stop.borrow() {
                    return end.stopped(&parent, &stop);
                }
                let context = loop {
                    let context = match connection_view(&mut latest, &mut stop).await {
                        Ok(view) => context_for(&view),
                        Err(Failure::Stopped) => return end.stopped(&parent, &stop),
                        // The source worker is late, not gone: each try waits up to `SHUTDOWN`.
                        Err(error) => {
                            if !std::mem::replace(&mut late, true) {
                                end.log(format_args!("waiting for a current view ({error:?})"));
                            }
                            if error != Failure::Deadline
                                && pause(&parent, &mut stop, &mut failures).await.is_err()
                            {
                                return end.stopped(&parent, &stop);
                            }
                            continue;
                        }
                    };
                    late = false;
                    let stream = match provider {
                        Provider::Kalshi => metten_engine::sources::Stream::Book,
                        Provider::Coinbase => metten_engine::sources::Stream::Coinbase,
                        Provider::Kraken => metten_engine::sources::Stream::Kraken,
                    };
                    if obsolete != Some(context.0[stream as usize]) {
                        break context;
                    }
                    let changed = bounded(&mut stop, Instant::now() + SHUTDOWN, async {
                        latest.changed().await.map_err(|_| Failure::Stopped)
                    });
                    if changed.await == Err(Failure::Stopped) {
                        return end.stopped(&parent, &stop);
                    }
                };
                let (tokens, _, streams, _) = context;
                let connection_stream = match provider {
                    Provider::Kalshi => metten_engine::sources::Stream::Book,
                    Provider::Coinbase => metten_engine::sources::Stream::Coinbase,
                    Provider::Kraken => metten_engine::sources::Stream::Kraken,
                };
                if !provider_streams(provider)
                    .iter()
                    .any(|s| streams.contains(s))
                {
                    return end.because("none of its streams is wanted or allowed");
                }
                let session = match parent.session() {
                    Ok(session) => session,
                    Err(_) => return end.stopped(&parent, &stop),
                };
                while controls.receiver.as_mut().unwrap().try_recv().is_ok() {}
                let material = credential.as_ref().map(|(id, key)| (id.as_str(), key));
                let deadline = Instant::now() + Duration::from_secs(10);
                let handshakes = || transport.counters(provider).map(|c| c[1]);
                let before = handshakes();
                let connected = transport
                    .connect(provider, material, &mut stop, deadline, &session)
                    .await;
                let connection = match connected {
                    Ok(connection) => connection,
                    Err(error) => {
                        use metten_engine::sources::Connection;
                        if error != Failure::Stopped
                            && let Ok(paper) = paper.lock()
                        {
                            paper.log_loss(
                                provider_streams(provider),
                                format_args!("{provider:?} connect failed: {error:?}"),
                            );
                        }
                        match error {
                            // The deadline can pass between tries, which says nothing new.
                            Failure::Deadline if handshakes() == before => (),
                            Failure::Transport | Failure::Deadline => end.link(Link::Unreachable),
                            _ => end.link(Link::Answered),
                        }
                        obsolete = Some(tokens[connection_stream as usize]);
                        notice.send_replace(Some((
                            tokens[connection_stream as usize],
                            match error {
                                Failure::Denied => Connection::AccessRefused,
                                Failure::Missing => Connection::MissingConfiguration,
                                _ => Connection::Disconnected,
                            },
                            None,
                        )));
                        if !parent.current(parent.token()) {
                            return end.stopped(&parent, &stop);
                        }
                        if access_failure(error) {
                            return end.because(format!("not retried: {error:?}"));
                        }
                        if !matches!(error, Failure::Transport | Failure::Deadline)
                            && pause(&parent, &mut stop, &mut failures).await.is_err()
                        {
                            return end.stopped(&parent, &stop);
                        }
                        continue;
                    }
                };
                let fresh = connection_view(&mut latest, &mut stop).await;
                let (fresh_tokens, tickers, streams, epoch_utc_ms) = match fresh {
                    Ok(view) => context_for(&view),
                    Err(Failure::Stopped) => return end.stopped(&parent, &stop),
                    Err(error) => {
                        end.log(format_args!(
                            "no current view for it ({error:?}); reconnecting"
                        ));
                        drop(connection);
                        obsolete = None;
                        if pause(&parent, &mut stop, &mut failures).await.is_err() {
                            return end.stopped(&parent, &stop);
                        }
                        continue;
                    }
                };
                if provider_streams(provider)
                    .iter()
                    .any(|s| fresh_tokens[*s as usize] != tokens[*s as usize])
                {
                    drop(connection);
                    obsolete = None;
                    continue;
                }
                let source_clock = (epoch, epoch_utc_ms);
                let mut commands = Vec::new();
                match provider {
                    Provider::Kalshi => {
                        for (stream, channel) in [
                            (metten_engine::sources::Stream::Book, Channel::Book),
                            (metten_engine::sources::Stream::Trades, Channel::Trade),
                            (metten_engine::sources::Stream::Brti, Channel::Brti),
                        ] {
                            if streams.contains(&stream)
                                && (!matches!(channel, Channel::Book | Channel::Trade)
                                    || !tickers.is_empty())
                            {
                                commands.push(Control::KalshiSubscribe {
                                    id: commands.len() as u32 + 1,
                                    channel,
                                    markets: if matches!(channel, Channel::Book | Channel::Trade) {
                                        tickers.clone()
                                    } else {
                                        vec![]
                                    },
                                })
                            }
                        }
                        if streams.iter().any(|s| {
                            matches!(
                                s,
                                metten_engine::sources::Stream::Book
                                    | metten_engine::sources::Stream::Trades
                                    | metten_engine::sources::Stream::Metadata
                            )
                        }) {
                            commands.push(Control::KalshiSubscribe {
                                id: commands.len() as u32 + 1,
                                channel: Channel::Lifecycle,
                                markets: vec![],
                            })
                        }
                    }
                    Provider::Coinbase if streams.contains(&connection_stream) => {
                        commands.push(Control::Coinbase { subscribe: true })
                    }
                    Provider::Kraken if streams.contains(&connection_stream) => {
                        commands.push(Control::Kraken { subscribe: true })
                    }
                    _ => (),
                }
                if commands.is_empty() {
                    return end.because("nothing to subscribe to");
                }
                end.link(Link::Answered);
                notice.send_replace(Some((
                    tokens[connection_stream as usize],
                    metten_engine::sources::Connection::Open,
                    Some(session.clone()),
                )));
                let opened = Instant::now();
                if commands.into_iter().any(|c| outbound.try_send(c).is_err()) {
                    if let Ok(mut paper) = paper.lock() {
                        paper.lose_provider(provider, "subscribing", Failure::Capacity);
                    }
                    // Ends the service below at once, with this cause.
                    session.fail(Failure::Capacity);
                }
                let service = transport.serve_tracked(
                    connection,
                    controls.receiver.as_mut().unwrap(),
                    intake.clone(),
                    tokens,
                    stop.clone(),
                    Some(watch::channel(transport::Progress::new()).0),
                    Some(paper.clone()),
                );
                let metadata = async {
                    if provider == Provider::Kalshi {
                        run_metadata(
                            &transport,
                            latest.clone(),
                            metadata_command.clone(),
                            session.clone(),
                            stop.clone(),
                            source_clock,
                            &mut metadata_validated,
                        )
                        .await
                        // Logged before the stream it ends is dropped, so the loss has its reason.
                        .inspect_err(|&error| {
                            if let Ok(mut paper) = paper.lock() {
                                paper.lose_provider(provider, "market data", error);
                            }
                        })
                    } else {
                        std::future::pending::<Result<(), Failure>>().await
                    }
                };
                let result = tokio::try_join!(service, metadata).map(|_| ());
                let cause = session.cause.lock().ok().and_then(|cause| *cause);
                let reason = cause.or(result.err()).unwrap_or(Failure::Stopped);
                if !parent.current(parent.token()) || *stop.borrow() {
                    return end.stopped(&parent, &stop);
                }
                obsolete = Some(tokens[connection_stream as usize]);
                // With a cause, what Kalshi sent ended the session, not the network.
                if cause.is_none() && matches!(reason, Failure::Transport | Failure::Deadline) {
                    end.link(Link::Lost);
                }
                notice.send_replace(Some((
                    tokens[connection_stream as usize],
                    if reason == Failure::Denied {
                        metten_engine::sources::Connection::AccessRefused
                    } else {
                        metten_engine::sources::Connection::Disconnected
                    },
                    None,
                )));
                if access_failure(reason) {
                    return end.because(format!("not retried: {reason:?}"));
                }
                if opened.elapsed() >= Duration::from_secs(60) {
                    failures = 0;
                }
                if !matches!(reason, Failure::Transport | Failure::Deadline) {
                    end.log(format_args!("ended ({reason:?}); reconnecting"));
                    if pause(&parent, &mut stop, &mut failures).await.is_err() {
                        return end.stopped(&parent, &stop);
                    }
                }
            }
        })
    }
}

/// Logs why a provider task ended, however it ends; a cancelled or panicked task says so.
struct ProviderEnd {
    series: &'static str,
    provider: Provider,
    why: std::borrow::Cow<'static, str>,
    paper: Arc<std::sync::Mutex<Paper>>,
}
impl ProviderEnd {
    fn link(&self, link: Link) {
        if self.provider == Provider::Kalshi
            && let Ok(mut paper) = self.paper.lock()
        {
            paper.kalshi_link = link;
        }
    }
    fn because(&mut self, why: impl Into<std::borrow::Cow<'static, str>>) {
        self.why = why.into();
    }
    /// Everything that interrupts the task looks the same to it; say which one it was.
    fn stopped(&mut self, parent: &Fence, stop: &watch::Receiver<bool>) {
        self.because(if *stop.borrow() || parent.stopped.load(Ordering::SeqCst) {
            "stop requested"
        } else if stop.has_changed().is_err() {
            "its owner is gone"
        } else {
            "its source worker ended without a stop request"
        });
    }
    fn log(&self, what: std::fmt::Arguments) {
        use std::io::Write;
        let at = utc_now_ms().map_or_else(|_| "an unknown time".into(), utc_text);
        let (series, provider) = (self.series, self.provider);
        #[cfg(test)]
        if let Ok(mut paper) = self.paper.lock() {
            paper.logged.push(what.to_string());
        }
        let _ = writeln!(
            std::io::stderr(),
            "{series} {provider:?} connection at {at}: {what}"
        );
    }
}
impl Drop for ProviderEnd {
    fn drop(&mut self) {
        // Nothing connects again by itself now, so nothing may wait for it as for an outage.
        self.link(Link::Answered);
        self.log(format_args!("task ended: {}", self.why));
    }
}
/// A failure only a person can clear: asking again with the same key would only repeat it.
fn access_failure(error: Failure) -> bool {
    matches!(
        error,
        Failure::Denied | Failure::Missing | Failure::InvalidCredential | Failure::Signing
    )
}
/// Waits before the next try: 5 s, doubling to 60 s with each failure in a row. Only a stop is an
/// error.
async fn pause(
    parent: &Fence,
    stop: &mut watch::Receiver<bool>,
    failures: &mut u32,
) -> Result<(), Failure> {
    let delay = Duration::from_secs((5 << (*failures).min(4)).min(60));
    *failures += 1;
    let deadline = Instant::now() + delay + SHUTDOWN;
    match parent.run(deadline, wait(stop, deadline, delay)).await {
        Err(Failure::Stopped) => Err(Failure::Stopped),
        // Past the deadline the process was frozen, not stopped, and the wait is over.
        _ => Ok(()),
    }
}

impl SourceWorker {
    pub fn prepare_display(
        memory: memory::Memory,
        series: &'static MarketSeries,
    ) -> Result<Self, Failure> {
        let mut source = Self::new(
            metten_engine::sources::SourceState::display(series)
                .map_err(|_| Failure::InvalidRequest)?,
            memory,
        )?;
        source.enabled = [false; 4];
        Ok(source)
    }
    #[cfg(test)]
    pub fn prepare(
        strategy: &metten_engine::strategy::ValidatedStrategy,
        markets: &[metten_engine::strategy::MarketDescriptor],
        memory: memory::Memory,
    ) -> Result<Self, Failure> {
        use metten_engine::strategy::{BindingDescriptor, BindingScope, Side, SourceSide};
        if markets.len() > 2 {
            return Err(Failure::Capacity);
        }
        for market in markets {
            if [&market.series_id, &market.market_id, &market.contract_id]
                .iter()
                .any(|s| s.len() > 128 || s.capacity() > 128)
            {
                return Err(Failure::Capacity);
            }
        }
        let _construction = memory.reserve(64 * 1024)?;
        let requirements = strategy.source_requirements();
        let count: usize = requirements
            .iter()
            .map(|r| {
                if r.is_underlying() {
                    1
                } else {
                    markets.len()
                        * if r.side == Some(SourceSide::Selected) {
                            2
                        } else {
                            1
                        }
                }
            })
            .sum();
        if count > 128 {
            return Err(Failure::Capacity);
        }
        let mut bindings = Vec::with_capacity(count);
        for requirement in requirements {
            if requirement.is_underlying() {
                bindings.push(BindingDescriptor {
                    binding_id: bindings.len() as u32 + 1,
                    input_id: requirement.input_id,
                    scope: BindingScope::Underlying,
                });
                continue;
            }
            for market in markets {
                if requirement.instrument == "current_market" {
                    bindings.push(BindingDescriptor {
                        binding_id: bindings.len() as u32 + 1,
                        input_id: requirement.input_id.clone(),
                        scope: BindingScope::Market {
                            market_id: market.market_id.clone(),
                        },
                    });
                    continue;
                }
                let sides = match requirement.side {
                    Some(SourceSide::Selected) => vec![Side::Yes, Side::No],
                    Some(SourceSide::Fixed(side)) => vec![side],
                    None => return Err(Failure::InvalidRequest),
                };
                for side in sides {
                    bindings.push(BindingDescriptor {
                        binding_id: bindings.len() as u32 + 1,
                        input_id: requirement.input_id.clone(),
                        scope: BindingScope::Contract {
                            market_id: market.market_id.clone(),
                            contract_id: market.contract_id.clone(),
                            side,
                        },
                    })
                }
            }
        }
        let source = metten_engine::sources::SourceState::new(strategy, markets, &bindings, &[])
            .map_err(|_| Failure::InvalidRequest)?;
        let mut worker = Self::new(source, memory)?;
        worker.requirements = strategy.source_requirements().into();
        Ok(worker)
    }
}

async fn run_metadata(
    transport: &transport::Transport,
    mut latest: watch::Receiver<Option<Arc<SourceView>>>,
    command: mpsc::Sender<SourceCommand>,
    fence: Fence,
    mut stop: watch::Receiver<bool>,
    source_clock: (Instant, i64),
    metadata_validated: &mut bool,
) -> Result<(), Failure> {
    use metten_engine::sources::Stream;
    // Only a list read on this connection says that Kalshi is closed.
    if let Some(view) = latest.borrow().as_ref()
        && let Ok(mut paper) = view.paper.lock()
    {
        paper.kalshi_closed = false;
    }
    let mut epoch_utc = source_clock.1;
    let mut initial_attempt = !*metadata_validated;
    let mut previous_count = 0;
    let mut checks: Option<(i64, discovery::PreparationChecks)> = None;
    let mut attempted_metadata = None;
    let mut previous = (Instant::now(), utc_now_ms()?);
    // Set while the last market read failed: without the retry a series stays without Kalshi
    // prices until a minute before the next close.
    let mut retry_at: Option<Instant> = None;
    let mut failure_logged = false;
    // A verified market still without `floor_strike` is read again, at most every 15 s.
    let mut reread_at: Option<Instant> = None;
    loop {
        if *stop.borrow() || !fence.current(fence.token()) {
            return Err(Failure::Stopped);
        }
        let now = utc_now_ms()?;
        let instant = Instant::now();
        let elapsed = i64::try_from(instant.saturating_duration_since(previous.0).as_millis())
            .map_err(|_| Failure::Unavailable)?;
        let wall = now.checked_sub(previous.1).ok_or(Failure::Unavailable)?;
        let at = i64::try_from(
            instant
                .saturating_duration_since(source_clock.0)
                .as_millis(),
        )
        .map_err(|_| Failure::Unavailable)?;
        let discontinuity = clock_discontinuity(elapsed, wall, true)
            || now.abs_diff(epoch_utc.saturating_add(at)) > MAX_INTAKE_AGE.as_millis() as u64;
        previous = (instant, now);
        if latest.borrow().as_ref().is_none_or(|v| !v.enabled[0]) {
            bounded(&mut stop, Instant::now() + Duration::from_secs(60), async {
                latest.changed().await.map_err(|_| Failure::Stopped)
            })
            .await?;
            continue;
        }
        let view = latest.borrow().clone();
        if let Some(view) = view {
            if discontinuity {
                epoch_utc = now.checked_sub(at).ok_or(Failure::Unavailable)?;
                view.schedule_loss(ScheduleLoss {
                    epoch: Some(epoch_utc),
                    reason: metten_engine::sources::Unavailable::MetadataChanged,
                    terminal: false,
                });
                if let Some((_, checks)) = &mut checks {
                    checks.skip_through(now - epoch_utc);
                }
                attempted_metadata = None;
            } else if !view.blocked[Stream::Metadata as usize]
                && let Ok(snapshot) = view.snapshot()
            {
                let token = snapshot
                    .streams
                    .iter()
                    .find(|(s, _, _)| *s == Stream::Metadata)
                    .unwrap()
                    .2;
                let relative = now.checked_sub(epoch_utc).ok_or(Failure::Unavailable)?;
                let open = snapshot
                    .markets
                    .iter()
                    .map(|m| m.descriptor.close_ms)
                    .min()
                    .unwrap_or(0);
                if checks.as_ref().is_none_or(|(o, _)| *o != open) {
                    checks = Some((open, discovery::PreparationChecks::new(open, relative)));
                }
                let missing = snapshot.markets.len() < 2;
                let unverified: Vec<_> = snapshot
                    .markets
                    .iter()
                    .filter(|m| !m.verified)
                    .map(|m| m.descriptor.clone())
                    .collect();
                let lacking: Vec<_> = snapshot
                    .markets
                    .iter()
                    .filter(|m| {
                        m.verified
                            && !snapshot.bindings.iter().any(|b| {
                                b.requirement.field == "opening_reference"
                                    && b.value.is_some()
                                    && matches!(&b.binding.scope, metten_engine::strategy::BindingScope::Market { market_id } if *market_id == m.descriptor.market_id)
                            })
                    })
                    .map(|m| m.descriptor.clone())
                    .collect();
                let reread =
                    !missing && !lacking.is_empty() && reread_at.is_none_or(|t| instant >= t);
                let needs_work = missing || !unverified.is_empty();
                let retired = previous_count == 2 && snapshot.markets.len() < 2;
                previous_count = snapshot.markets.len();
                let due = checks
                    .as_mut()
                    .is_some_and(|(_, c)| c.due(relative, !needs_work, false, false));
                let request = retry_at.is_none_or(|t| instant >= t)
                    && (initial_attempt
                        || (needs_work && (due || retired || retry_at.is_some()))
                        || (!unverified.is_empty() && attempted_metadata != Some(token))
                        || reread);
                if request {
                    initial_attempt = false;
                    let startup = !*metadata_validated;
                    attempted_metadata = Some(token);
                    if reread {
                        reread_at = Some(instant + Duration::from_secs(15));
                    }
                    let revalidated: Vec<_> = unverified
                        .iter()
                        .chain(&lacking)
                        .map(|m| (**m).clone())
                        .collect();
                    let mut closed = false;
                    let result = if !startup && !missing && !revalidated.is_empty() {
                        discovery::revalidate(
                            transport,
                            &mut stop,
                            &fence,
                            &revalidated,
                            epoch_utc,
                            now,
                            &command,
                            token,
                        )
                        .await
                    } else {
                        discovery::pair(
                            transport, &mut stop, &fence, now, epoch_utc, startup, &command, token,
                        )
                        .await
                        .inspect(|found| closed = found.is_none())
                        .and_then(|found| found.ok_or(Failure::Unavailable))
                    };
                    if let Ok(mut paper) = view.paper.lock() {
                        paper.kalshi_closed = closed;
                    }
                    let failed = match result {
                        Ok(discovered) => {
                            *metadata_validated = true;
                            let (reply, receive) = tokio::sync::oneshot::channel();
                            let deadline = Instant::now() + SHUTDOWN;
                            let installed = bounded(&mut stop, deadline, async {
                                command
                                    .send(SourceCommand::Markets {
                                        discovered,
                                        token,
                                        reply,
                                    })
                                    .await
                                    .map_err(|_| Failure::Stopped)?;
                                receive.await.map_err(|_| Failure::Stopped)
                            })
                            .await?;
                            match installed {
                                Ok(()) => None,
                                Err(error @ (Failure::Stopped | Failure::Protocol)) => Some(error),
                                Err(error) => return Err(error),
                            }
                        }
                        Err(
                            error @ (Failure::Budget
                            | Failure::Unavailable
                            | Failure::Deadline
                            | Failure::Stopped),
                        ) => Some(error),
                        Err(error) => {
                            // The next session checks the exchange and series again in full.
                            *metadata_validated = false;
                            view.stop_market_data(error);
                            let mut refused = error == Failure::Denied;
                            let mut pace = Duration::from_secs(5);
                            let mut probe_at = Instant::now() + pace;
                            // Market data is stopped on this connection. Closed holdings still need
                            // their results, read over HTTP, and any other stream stays up.
                            loop {
                                let view = latest.borrow().clone();
                                if let Some(view) = view {
                                    read_one_result(transport, &mut stop, &fence, &view).await?;
                                }
                                wait(
                                    &mut stop,
                                    Instant::now() + Duration::from_secs(2),
                                    Duration::from_secs(1),
                                )
                                .await?;
                                if refused || Instant::now() < probe_at {
                                    continue;
                                }
                                let view = latest.borrow().clone();
                                let Some(view) = view else { continue };
                                let token = view
                                    .snapshot
                                    .streams
                                    .iter()
                                    .find(|(s, _, _)| *s == Stream::Metadata)
                                    .unwrap()
                                    .2;
                                let now = utc_now_ms()?;
                                let at = i64::try_from(source_clock.0.elapsed().as_millis())
                                    .map_err(|_| Failure::Unavailable)?;
                                let epoch = now.checked_sub(at).ok_or(Failure::Unavailable)?;
                                match discovery::pair(
                                    transport, &mut stop, &fence, now, epoch, true, &command, token,
                                )
                                .await
                                {
                                    // A valid answer, even that no market is open: a new connection
                                    // starts market data again.
                                    Ok(_) | Err(Failure::Unavailable) => {
                                        return Err(Failure::Unavailable);
                                    }
                                    Err(Failure::Denied) => {
                                        refused = true;
                                        view.stop_market_data(Failure::Denied);
                                    }
                                    Err(_) => (),
                                }
                                pace = (pace * 2).min(Duration::from_secs(60));
                                probe_at = Instant::now() + pace;
                            }
                        }
                    };
                    // A stop is a newer revocation or shutdown, not a failed read: no line, no wait.
                    let line = match failed {
                        None if failure_logged => Some("confirmed again".to_owned()),
                        Some(error) if error != Failure::Stopped && !failure_logged => {
                            Some(format!("not confirmed ({error:?}); retrying"))
                        }
                        _ => None,
                    };
                    if let Some(line) = line {
                        failure_logged = failed.is_some();
                        use std::io::Write;
                        let at = utc_text(utc_now_ms()?);
                        let series = transport.series().ticker;
                        let _ = writeln!(std::io::stderr(), "{series} market at {at}: {line}");
                    }
                    // shortcut: a fixed 2 s, about one read every 2 s per series while Kalshi is
                    // closed, grow it if Kalshi limits us. Server errors back off on their own.
                    retry_at = failed.map(|error| {
                        let wait = if error == Failure::Stopped { 0 } else { 2 };
                        Instant::now() + Duration::from_secs(wait)
                    });
                }
            }
        }
        // Read before the end-of-pass sample: a slow reply is ordinary work, not sleep, and a
        // wall-clock jump during it is still checked below.
        let view = latest.borrow().clone();
        if let Some(view) = view {
            read_one_result(transport, &mut stop, &fence, &view).await?;
        }
        let end = (Instant::now(), utc_now_ms()?);
        let elapsed = i64::try_from(end.0.saturating_duration_since(previous.0).as_millis())
            .map_err(|_| Failure::Unavailable)?;
        let wall = end.1.checked_sub(previous.1).ok_or(Failure::Unavailable)?;
        let at = i64::try_from(end.0.saturating_duration_since(source_clock.0).as_millis())
            .map_err(|_| Failure::Unavailable)?;
        if (clock_discontinuity(elapsed, wall, false)
            || end.1.abs_diff(epoch_utc.saturating_add(at)) > MAX_INTAKE_AGE.as_millis() as u64)
            && let Some(view) = latest.borrow().as_ref()
        {
            epoch_utc = end.1.checked_sub(at).ok_or(Failure::Unavailable)?;
            view.schedule_loss(ScheduleLoss {
                epoch: Some(epoch_utc),
                reason: metten_engine::sources::Unavailable::MetadataChanged,
                terminal: false,
            });
            attempted_metadata = None;
        }
        previous = end;
        wait(
            &mut stop,
            Instant::now() + Duration::from_secs(2),
            Duration::from_secs(1),
        )
        .await?;
    }
}
/// Reads one wanted market's final result through the read-only Get Market route, cycling the
/// wanted list so each pending market is retried on a later pass. Only stopping is an error.
async fn read_one_result(
    transport: &transport::Transport,
    stop: &mut watch::Receiver<bool>,
    fence: &Fence,
    view: &SourceView,
) -> Result<(), Failure> {
    let wanted = {
        let Ok(mut paper) = view.paper.lock() else {
            return Ok(());
        };
        let Some(index) = paper.wanted.iter().position(|(ticker, close)| {
            paper
                .found
                .iter()
                .all(|(found, _, found_close, _)| found != ticker || found_close != close)
        }) else {
            return Ok(());
        };
        let wanted = paper.wanted.remove(index);
        paper.wanted.push(wanted.clone());
        wanted
    };
    let response = transport
        .get(
            &Route::Market(wanted.0.clone()),
            stop,
            Instant::now() + Duration::from_secs(10),
            fence,
        )
        .await;
    if matches!(response, Err(Failure::Stopped)) {
        return Err(Failure::Stopped);
    }
    let result = response
        .and_then(|bytes| discovery::final_result(bytes.as_slice(), &wanted.0, utc_now_ms()?));
    if let Ok(mut paper) = view.paper.lock() {
        paper.result_unread = result.is_err();
        // A completion only acknowledges the exact page/request that was actually tried.
        if paper.wanted.contains(&wanted) && !paper.tried.contains(&wanted) {
            paper.tried.push(wanted.clone());
        }
        if let Ok(Some((side, close))) = result
            && close == wanted.1
        {
            if paper.found.len() == 64 {
                paper.found.remove(0);
            }
            let accepted = paper
                .epoch_utc_ms
                .unwrap_or(view.epoch_utc_ms)
                .saturating_add(
                    i64::try_from(view.epoch.elapsed().as_millis())
                        .map_err(|_| Failure::Unavailable)?,
                );
            paper.found.push((wanted.0, side, close, accepted));
        }
    }
    Ok(())
}

// Publish a pending clock rebase before it can revoke the reconnect's captured Open token.
async fn connection_view(
    latest: &mut watch::Receiver<Option<Arc<SourceView>>>,
    stop: &mut watch::Receiver<bool>,
) -> Result<Arc<SourceView>, Failure> {
    let deadline = Instant::now() + SHUTDOWN;
    loop {
        if *stop.borrow() {
            return Err(Failure::Stopped);
        }
        let view = latest.borrow().clone();
        if let Some(view) = view {
            let at = i64::try_from(view.epoch.elapsed().as_millis())
                .map_err(|_| Failure::Unavailable)?;
            let now = utc_now_ms()?;
            if now.abs_diff(view.epoch_utc_ms.saturating_add(at))
                > MAX_INTAKE_AGE.as_millis() as u64
            {
                view.schedule_loss(ScheduleLoss {
                    epoch: Some(now.checked_sub(at).ok_or(Failure::Unavailable)?),
                    reason: metten_engine::sources::Unavailable::MetadataChanged,
                    terminal: false,
                });
            }
            if view.snapshot().is_ok() {
                return Ok(view);
            }
        }
        bounded(stop, deadline, async {
            latest.changed().await.map_err(|_| Failure::Stopped)
        })
        .await?;
    }
}

fn clock_discontinuity(monotonic_ms: i64, utc_delta_ms: i64, idle_wait: bool) -> bool {
    let limit = MAX_INTAKE_AGE.as_millis() as u64;
    utc_delta_ms < 0
        || utc_delta_ms.abs_diff(monotonic_ms) > limit
        || (idle_wait && monotonic_ms as u64 > limit)
}

/// `ms` as UTC text to the millisecond, e.g. `2026-12-07T05:15:00.000Z`.
pub(super) fn utc_text(ms: i64) -> String {
    let (days, ms) = (ms.div_euclid(86_400_000), ms.rem_euclid(86_400_000));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}
/// Prints one feed loss: when it was found (UTC), in which series and who was reading.
pub fn print_loss(series: &str, readers: &str, what: std::fmt::Arguments) {
    use std::io::Write;
    let at = utc_now_ms().map_or_else(|_| "an unknown time".into(), utc_text);
    // Runs under the lock every feed read shares: a closed stderr must not panic it.
    let _ = writeln!(
        std::io::stderr(),
        "paper feed lost at {at}: {series} ({readers}): {what}"
    );
}
fn utc_now_ms() -> Result<i64, Failure> {
    i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| Failure::Unavailable)?
            .as_millis(),
    )
    .map_err(|_| Failure::Unavailable)
}

#[cfg(test)]
mod tests {
    use super::*;
    /// A provider task that ends, however it does, takes the outage it reported with it: nothing
    /// connects again, so no start may wait for it.
    #[test]
    fn an_outage_ends_with_the_task_that_reported_it() {
        let paper = Arc::new(std::sync::Mutex::new(Paper::default()));
        for refused in [false, true] {
            paper.lock().unwrap().kalshi_refused = refused;
            let end = ProviderEnd {
                series: "KXBTC15M",
                provider: Provider::Kalshi,
                why: "cancelled or panicked".into(),
                paper: paper.clone(),
            };
            end.link(Link::Unreachable);
            assert!(paper.lock().unwrap().outage().is_some());
            drop(end);
            assert_eq!(paper.lock().unwrap().outage(), None);
        }
    }
    #[test]
    fn a_new_result_page_is_not_already_tried() {
        let worker =
            SourceWorker::prepare_display(memory::Memory::default(), Default::default()).unwrap();
        let frame = worker
            .snapshot(0)
            .unwrap()
            .paper_frame(Some(&[("KXBTC15M-OLD".to_owned(), 0)]))
            .unwrap();
        assert!(
            !frame.rotated,
            "the old empty page cannot acknowledge a new request"
        );
    }
    pub(super) fn paper_worker() -> SourceWorker {
        SourceWorker::prepare(
            &super::super::tests::all_source_strategy(),
            &super::super::tests::source_markets(),
            memory::Memory::default(),
        )
        .unwrap()
    }
    /// A Kalshi message the adapter cannot read fails the provider: the run's next read loses
    /// Kalshi's streams, logged with the adapter's code, and no other provider's.
    #[test]
    fn a_provider_failure_loses_only_its_own_streams() {
        use metten_engine::sources::{Connection, STREAMS, Stream};
        let mut worker = paper_worker();
        worker
            .connection(
                Provider::Kalshi,
                worker.tokens()[Stream::Book as usize],
                Connection::Open,
                0,
            )
            .unwrap();
        let _listening = worker.snapshot(0).unwrap().paper_frame(Some(&[])).unwrap();
        let mut item = Intake::new(
            Provider::Kalshi,
            &Fence::new(),
            worker.memory.copy(b"not json").unwrap(),
            Instant::now(),
        );
        item.source_tokens = Some(worker.tokens());
        item.receipt_ms = Some(1);
        assert_eq!(
            worker.process(item, 1, 0, |_| Ok(())),
            Err(Failure::Protocol)
        );
        let read = worker.snapshot(2).unwrap().paper_frame(Some(&[])).unwrap();
        let kalshi = provider_streams(Provider::Kalshi);
        assert_eq!(read.lost, STREAMS.map(|s| kalshi.contains(&s)));
    }
    /// A loss line names who loses: with the recorder on, a stream no strategy uses costs only the
    /// recording.
    #[test]
    fn a_loss_names_the_strategy_or_the_recorder() {
        use metten_engine::sources::{STREAMS, Stream};
        let worker = paper_worker();
        let kraken = [Stream::Kraken];
        let named = |streams: &[Stream]| worker.paper.lock().unwrap().readers(streams);
        assert_eq!(worker.paper.lock().unwrap().series, "KXBTC15M");
        assert_eq!(named(&STREAMS), "no reader");
        let frame = worker.snapshot(0).unwrap().paper_frame(Some(&[])).unwrap();
        let reader = frame.reader.as_ref().unwrap();
        let book = STREAMS.map(|s| s == Stream::Book);
        reader.shared(book, true);
        assert_eq!(named(&kraken), "recorder");
        assert_eq!(named(&STREAMS), "strategy and recorder");
        assert_eq!(worker.paper.lock().unwrap().unread, [false; 6]);
        reader.shared(book, false);
        assert_eq!(named(&kraken), "no reader");
        assert_eq!(named(&STREAMS), "strategy");
        assert_eq!(
            worker.paper.lock().unwrap().unread,
            book.map(|read| !read),
            "a stream nobody uses takes no queue"
        );
        // One run that is also recorded: only what it reads is on its recording.
        reader.reads(book);
        reader.recorded();
        assert_eq!(named(&kraken), "no reader");
        assert_eq!(named(&STREAMS), "strategy and recorder");
    }
    /// A source owner that has stopped never publishes again: every stream is lost, at once.
    #[test]
    fn a_stopped_source_owner_loses_every_stream() {
        let mut worker = paper_worker();
        let stop = watch::channel(false).0;
        worker.worker_signal = Some(stop.clone());
        let view = worker.snapshot(0).unwrap();
        let _listening = view.paper_frame(Some(&[])).unwrap();
        worker.paper.lock().unwrap().changes.push((0, 0, vec![]));
        stop.send_replace(true);
        assert!(matches!(view.paper_frame(Some(&[])), Err(Failure::Stopped)));
        let paper = worker.paper.lock().unwrap();
        assert_eq!(paper.lost, [true; 6]);
        assert!(paper.changes.is_empty());
    }
    fn paper_feed(worker: &mut SourceWorker, fence: &Fence, bytes: &str, at: u64) {
        let mut item = Intake::new(
            Provider::Coinbase,
            fence,
            worker.memory.copy(bytes.as_bytes()).unwrap(),
            Instant::now(),
        );
        item.source_tokens = Some(worker.tokens());
        item.receipt_ms = Some(at);
        worker.process(item, at, 0, |_| Ok(())).unwrap();
    }
    #[test]
    fn paper_prices_retire_with_their_market_slots() {
        use metten_engine::sources::{Connection, Stream};
        use metten_engine::strategy::Source;
        fn feed(worker: &mut SourceWorker, fence: &Fence, bytes: &str, at: u64) {
            let mut item = Intake::new(
                Provider::Kalshi,
                fence,
                worker.memory.copy(bytes.as_bytes()).unwrap(),
                Instant::now(),
            );
            item.source_tokens = Some(worker.tokens());
            item.receipt_ms = Some(at);
            worker.process(item, at, 0, |_| Ok(())).unwrap();
        }
        let mut worker = paper_worker();
        worker
            .connection(
                Provider::Kalshi,
                worker.tokens()[Stream::Book as usize],
                Connection::Open,
                0,
            )
            .unwrap();
        worker
            .connection(
                Provider::Coinbase,
                worker.tokens()[Stream::Coinbase as usize],
                Connection::Open,
                0,
            )
            .unwrap();
        worker
            .install_markets(
                &super::super::tests::source_markets(),
                worker.tokens()[Stream::Metadata as usize],
                0,
                |_| Ok(()),
            )
            .unwrap();
        let _reader = worker.snapshot(0).unwrap().paper_frame(Some(&[])).unwrap();
        let kalshi = Fence::new();
        feed(
            &mut worker,
            &kalshi,
            r#"{"type":"subscribed","msg":{"sid":1,"channel":"orderbook_delta"}}"#,
            0,
        );
        paper_feed(
            &mut worker,
            &Fence::new(),
            r#"{"type":"last_match","product_id":"BTC-USD","trade_id":1,"price":"97000","time":"2026-11-30T00:00:00Z"}"#,
            0,
        );
        let mut sequence = 0;
        let mut stale_price = false;
        let mut maximum_prices = 0;
        for current in 0..=8 {
            let at = current * 900_000;
            if current > 0 {
                worker.advance(at, |_| Ok(())).unwrap();
                let markets =
                    [current, current + 1].map(|n| metten_engine::strategy::MarketDescriptor {
                        series_id: "KXBTC15M".into(),
                        market_id: format!("KXBTC15M-{n}"),
                        contract_id: format!("contract-{n}"),
                        open_ms: (n * 900_000) as i64,
                        close_ms: ((n + 1) * 900_000) as i64,
                    });
                worker
                    .install_markets(
                        &markets,
                        worker.tokens()[Stream::Metadata as usize],
                        at,
                        |_| Ok(()),
                    )
                    .unwrap();
            }
            for n in [current, current + 1] {
                sequence += 1;
                feed(
                    &mut worker,
                    &kalshi,
                    &format!(
                        r#"{{"type":"orderbook_snapshot","sid":1,"seq":{sequence},"msg":{{"market_ticker":"KXBTC15M-{n}","yes_dollars_fp":[["0.40","100"]],"no_dollars_fp":[["0.60","100"]]}}}}"#
                    ),
                    at,
                );
            }
            let retained = [
                format!("KXBTC15M-{current}"),
                format!("KXBTC15M-{}", current + 1),
            ];
            let paper = worker.paper.lock().unwrap();
            stale_price |= paper.values.iter().any(|(_, _, value)| {
                value
                    .market
                    .as_ref()
                    .is_some_and(|ticker| retained.iter().all(|kept| **kept != **ticker))
            });
            maximum_prices = maximum_prices.max(paper.values.len());
            assert!(paper.values.iter().any(|(_, _, value)| value.market.is_none() && value.source == Source::Coinbase));
            if current > 0 {
                assert!(
                    paper
                        .changes
                        .iter()
                        .any(|(receipt, _, values)| *receipt < at
                            && values
                                .iter()
                                .any(|value| value.market.as_deref() == Some("KXBTC15M-0"))),
                    "queued receipts through the retired close must survive cache pruning"
                );
            }
        }
        assert!(
            !stale_price,
            "a completed rollover retained expired cached prices"
        );
        assert!(
            maximum_prices <= 9,
            "only two four-price books and the underlying value fit the retained slots"
        );
    }
    #[test]
    fn reader_drop_releases_its_reservation_and_keeps_pending_result_requests() {
        let worker = paper_worker();
        let view = worker.snapshot(0).unwrap();
        let before = worker.memory.used();
        let peek = view.paper_frame(None).unwrap();
        assert!(peek.reader.is_none());
        assert_eq!(worker.memory.used(), before);
        let wanted = [("KXBTC15M-OLD".to_owned(), 0)];
        let reading = view.paper_frame(Some(&wanted)).unwrap();
        assert!(worker.memory.used() > before + 1024 * 1024);
        drop(reading);
        assert_eq!(
            worker.memory.used(),
            before,
            "quiet feeds must release a finished reader immediately"
        );
        assert_eq!(worker.paper.lock().unwrap().wanted, wanted);
        assert!(worker.paper.lock().unwrap().listening.is_none());
    }
    #[test]
    fn paper_withholds_an_unrebased_clock_in_either_direction() {
        for shift in [-65_000, 65_000] {
            let mut worker = paper_worker();
            worker.epoch_utc_ms += shift;
            let stale = worker.snapshot(0).unwrap();
            let expected_utc: Vec<_> = stale
                .snapshot
                .markets
                .iter()
                .map(|market| {
                    (
                        market.descriptor.market_id.clone(),
                        stale.epoch_utc_ms + market.descriptor.open_ms,
                        stale.epoch_utc_ms + market.descriptor.close_ms,
                    )
                })
                .collect();
            for wanted in [None, Some(&[][..])] {
                assert!(
                    matches!(stale.paper_frame(wanted), Err(Failure::Stopped)),
                    "unrebased clock exposed evidence: {shift}"
                );
            }
            let at = u64::try_from(worker.epoch.elapsed().as_millis()).unwrap();
            stale.schedule_loss(ScheduleLoss {
                epoch: Some(utc_now_ms().unwrap() - at as i64),
                reason: metten_engine::sources::Unavailable::MetadataChanged,
                terminal: false,
            });
            worker.observe_schedule_loss(at).unwrap();
            let before = utc_now_ms().unwrap();
            let current = worker.snapshot(at).unwrap();
            let actual_utc: Vec<_> = current
                .snapshot
                .markets
                .iter()
                .map(|market| {
                    (
                        market.descriptor.market_id.clone(),
                        current.epoch_utc_ms + market.descriptor.open_ms,
                        current.epoch_utc_ms + market.descriptor.close_ms,
                    )
                })
                .collect();
            assert_eq!(
                actual_utc, expected_utc,
                "clock rebase moved a retained market's UTC times: {shift}"
            );
            let fresh = current.paper_frame(Some(&[])).unwrap();
            assert!((before..=utc_now_ms().unwrap()).contains(&fresh.read_utc));
            assert!(fresh.seeds.is_empty(), "rebase retained old prices");
            assert!(matches!(stale.paper_frame(None), Err(Failure::Stopped)));
        }
    }
    #[test]
    fn pending_receipt_holds_the_clock_before_enqueue_and_while_queued() {
        let mut worker = paper_worker();
        worker.epoch = Instant::now() - Duration::from_secs(1);
        worker.epoch_utc_ms -= 1000;
        let (receipt, at) = PaperReceipt::begin(&worker.paper).unwrap();
        let ms = u64::try_from(at.duration_since(worker.epoch).as_millis()).unwrap();
        let view = worker.snapshot(ms + 100).unwrap();
        let expected = worker.epoch_utc_ms + ms as i64 - 1;
        let frame = view.paper_frame(Some(&[])).unwrap();
        assert_eq!(frame.now_utc, expected);
        assert!(
            frame.read_utc > frame.now_utc,
            "Go must use the read clock while evidence waits behind a pending receipt"
        );
        drop(frame);
        let (send, mut receive) = intake();
        let mut item = Intake::new(
            Provider::Coinbase,
            &Fence::new(),
            worker.memory.copy(b"{}").unwrap(),
            at,
        );
        item.paper_receipt = Some(receipt);
        send.try_send(item).ok().unwrap();
        assert_eq!(view.paper_frame(Some(&[])).unwrap().now_utc, expected);
        drop(receive.try_recv().unwrap());
        assert_eq!(
            view.paper_frame(Some(&[])).unwrap().now_utc,
            worker.epoch_utc_ms + ms as i64 + 100
        );
    }
    #[test]
    fn overflow_does_not_replay_queued_prices_after_a_held_receipt_is_released() {
        use metten_engine::sources::Stream;
        let mut worker = paper_worker();
        worker.epoch = Instant::now() - Duration::from_secs(1);
        worker.epoch_utc_ms -= 1000;
        let (receipt, accepted) = PaperReceipt::begin(&worker.paper).unwrap();
        let at = accepted.duration_since(worker.epoch).as_millis() as u64;
        let view = worker.snapshot(at + 100).unwrap();
        let listening = view.paper_frame(Some(&[])).unwrap();
        let book = Stream::Book as usize;
        let coinbase = Stream::Coinbase as usize;
        {
            let mut paper = worker.paper.lock().unwrap();
            paper.changes.push((at, book, vec![]));
            paper.changes.push((at, coinbase, vec![]));
            paper.confirm_quiet_book(at);
            paper.counts[book] = PAPER_BOOK_CHANGES;
            assert!(!paper.claim(book));
        }
        let held = view.paper_frame(Some(&[])).unwrap();
        assert!(held.lost[book]);
        assert!(held.changes.is_empty());
        drop(receipt);
        let resumed = view.paper_frame(Some(&[])).unwrap();
        assert!(
            resumed
                .confirmations
                .iter()
                .all(|(_, stream)| *stream != book)
        );
        assert_eq!(
            resumed
                .changes
                .iter()
                .map(|(_, stream, _)| *stream)
                .collect::<Vec<_>>(),
            [coinbase]
        );
        drop(listening);
    }
    #[test]
    fn a_change_held_across_a_stream_restart_is_not_delivered_later() {
        use metten_engine::sources::Stream;
        let mut worker = paper_worker();
        worker.epoch = Instant::now() - Duration::from_secs(1);
        worker.epoch_utc_ms -= 1000;
        let (receipt, accepted) = PaperReceipt::begin(&worker.paper).unwrap();
        let at = accepted.duration_since(worker.epoch).as_millis() as u64;
        let view = worker.snapshot(at + 100).unwrap();
        let listening = view.paper_frame(Some(&[])).unwrap();
        let book = Stream::Book as usize;
        let coinbase = Stream::Coinbase as usize;
        {
            let mut paper = worker.paper.lock().unwrap();
            paper.changes.push((at, book, vec![]));
            paper.changes.push((at, coinbase, vec![]));
        }
        let held = view.paper_frame(Some(&[])).unwrap();
        assert!(held.changes.is_empty());
        revoke_gates(&worker.gates, &[Stream::Book]).unwrap();
        let restarted = worker.snapshot(at + 100).unwrap();
        let moved = restarted.paper_frame(Some(&[])).unwrap();
        assert!(!moved.lost[book]);
        assert_ne!(moved.epochs[book], held.epochs[book]);
        drop(receipt);
        let resumed = restarted.paper_frame(Some(&[])).unwrap();
        assert_eq!(
            resumed
                .changes
                .iter()
                .map(|(_, stream, _)| *stream)
                .collect::<Vec<_>>(),
            [coinbase]
        );
        // A rollover moves the gate and its view revocation together: continuity, so a change
        // held across it is still delivered.
        let (receipt, accepted) = PaperReceipt::begin(&worker.paper).unwrap();
        let later = accepted.duration_since(worker.epoch).as_millis() as u64 + 200;
        worker
            .paper
            .lock()
            .unwrap()
            .changes
            .push((later, book, vec![]));
        assert!(restarted.paper_frame(Some(&[])).unwrap().changes.is_empty());
        {
            let mut paper = worker.paper.lock().unwrap();
            revoke_gates(&worker.gates, &MARKET_STREAMS).unwrap();
            for stream in MARKET_STREAMS {
                paper.view_revocations[stream as usize] += 1;
            }
        }
        let rolled = worker.snapshot(later + 100).unwrap();
        assert!(rolled.paper_frame(Some(&[])).unwrap().changes.is_empty());
        drop(receipt);
        let delivered = rolled.paper_frame(Some(&[])).unwrap();
        assert_eq!(
            delivered
                .changes
                .iter()
                .map(|(_, stream, _)| *stream)
                .collect::<Vec<_>>(),
            [book]
        );
        // A finished reader's counters do not carry into the next run's first read, and a deferred
        // first read takes its own: a change held across a restart before the first draining read
        // is dropped, and one held across no restart is delivered.
        drop((listening, held, moved, resumed, delivered));
        // Past the clock the earlier reads reached; the receipt below holds the reads there.
        let next = worker.paper.lock().unwrap().through + 1_000;
        let (receipt, _) = PaperReceipt::begin(&worker.paper).unwrap();
        // A receipt at the worker's first millisecond defers the read.
        worker
            .paper
            .lock()
            .unwrap()
            .pending
            .insert(u64::MAX, worker.epoch);
        let view = worker.snapshot(next + 100).unwrap();
        let first = view.paper_frame(Some(&[])).unwrap();
        assert!(first.deferred);
        {
            let mut paper = worker.paper.lock().unwrap();
            paper.pending.remove(&u64::MAX);
            paper.changes.push((next, book, vec![]));
            paper.changes.push((next, coinbase, vec![]));
        }
        revoke_gates(&worker.gates, &[Stream::Book]).unwrap();
        let view = worker.snapshot(next + 100).unwrap();
        assert!(view.paper_frame(Some(&[])).unwrap().changes.is_empty());
        drop(receipt);
        let drained = view.paper_frame(Some(&[])).unwrap();
        assert_eq!(
            drained
                .changes
                .iter()
                .map(|(_, stream, _)| *stream)
                .collect::<Vec<_>>(),
            [coinbase]
        );
        drop(first);
    }
    /// A connection asks for the prices of the markets it sees when it opens. So the fixture markets
    /// are ready only once they are published, however late the worker is.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fixture_markets_are_published_before_they_are_ready() {
        let mut worker =
            SourceWorker::prepare_display(memory::Memory::default(), Default::default()).unwrap();
        worker.publish_delay = Duration::from_millis(100);
        let mut owner = Coordinator::new();
        let handle = owner.start_sources(worker).unwrap();
        let prepared = handle.clone();
        tokio::task::spawn_blocking(move || prepared.prepare_fixture_markets())
            .await
            .unwrap()
            .unwrap();
        let view = handle.latest.borrow().clone();
        assert_eq!(view.map(|v| v.snapshot.markets.len()), Some(2));
        owner.shutdown(Instant::now() + SHUTDOWN).await.unwrap();
    }
    /// A deferred read takes nothing, so it leaves the counters of the last read that did: a change
    /// held across a restart that a deferred read met is still dropped (issue #180).
    #[test]
    fn a_deferred_read_does_not_take_over_the_stream_counters() {
        use metten_engine::sources::Stream;
        let mut worker = paper_worker();
        worker.epoch = Instant::now() - Duration::from_secs(1);
        worker.epoch_utc_ms -= 1000;
        let (receipt, accepted) = PaperReceipt::begin(&worker.paper).unwrap();
        let at = accepted.duration_since(worker.epoch).as_millis() as u64;
        let view = worker.snapshot(at + 100).unwrap();
        let _reading = view.paper_frame(Some(&[])).unwrap();
        let book = Stream::Book as usize;
        let coinbase = Stream::Coinbase as usize;
        {
            let mut paper = worker.paper.lock().unwrap();
            paper.changes.push((at, book, vec![]));
            paper.changes.push((at, coinbase, vec![]));
        }
        revoke_gates(&worker.gates, &[Stream::Book]).unwrap();
        assert!(view.paper_frame(Some(&[])).unwrap().deferred);
        let restarted = worker.snapshot(at + 100).unwrap();
        assert!(!restarted.paper_frame(Some(&[])).unwrap().deferred);
        drop(receipt);
        let resumed = restarted.paper_frame(Some(&[])).unwrap();
        assert_eq!(
            resumed.changes.iter().map(|c| c.1).collect::<Vec<_>>(),
            [coinbase]
        );
    }
    /// The reader's own read registers its thread; the running source owner's next publication
    /// after a change is queued wakes it before the heartbeat.
    #[tokio::test]
    async fn a_queued_change_wakes_the_thread_that_reads_paper() {
        let worker = paper_worker();
        let paper = worker.paper.clone();
        let mut owner = Coordinator::new();
        let handle = owner.start_sources(worker).unwrap();
        let mut latest = handle.latest.clone();
        let view = latest
            .wait_for(Option::is_some)
            .await
            .unwrap()
            .clone()
            .unwrap();
        let (registered, ready) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let frame = view.paper_frame(Some(&[])).unwrap();
            registered.send(()).unwrap();
            let started = std::time::Instant::now();
            frame.wake.as_ref().unwrap().wait(Duration::from_secs(10));
            started.elapsed()
        });
        ready.recv().unwrap();
        paper.lock().unwrap().changes.push((0, 0, vec![]));
        let waited = tokio::task::spawn_blocking(move || reader.join().unwrap())
            .await
            .unwrap();
        owner.shutdown(Instant::now() + SHUTDOWN).await.unwrap();
        assert!(waited < Duration::from_secs(5));
    }
    /// All three sockets connected with a read pending on each, both Kalshi books, the window's
    /// source read, a decode and a discovery parse, about 43.1 MiB at the parse: a read still holds
    /// two queue reservations without losing any stream, and the parse still fits. It leaves out
    /// the book replacement overlap, HTTP bodies and queued raw frames, which the total at
    /// `PAPER_QUEUE_BYTES` counts.
    #[test]
    fn a_paper_read_fits_beside_every_other_adapter_reservation() {
        let worker = paper_worker();
        let view = worker.snapshot(0).unwrap();
        let memory = &worker.memory;
        let _held: Vec<_> = [4 * MAX_BYTES; 3]
            .into_iter()
            .chain([MAX_BYTES; 3])
            .chain([kalshi::BOOK_BYTES; 2])
            .chain([512 * 1024, 4 * MAX_BYTES, 256 * 1024 + 2 * 512])
            .map(|bytes| memory.reserve(bytes).unwrap())
            .collect();
        let _reader = view.paper_frame(Some(&[])).unwrap();
        // A driver step holds the read's old reservation while the next one is taken.
        let step = view.paper_frame(Some(&[])).unwrap();
        let route = Route::ExchangeStatus;
        assert!(discovery::parse(&route, br#"{"exchange_active":true}"#, 0, 0, memory).is_ok());
        drop(step);
        assert_eq!(view.paper_frame(Some(&[])).unwrap().lost, [false; 6]);
    }
    #[test]
    fn quiet_book_receipts_confirm_only_through_the_processed_horizon() {
        let mut worker = paper_worker();
        worker.epoch = Instant::now() - Duration::from_secs(1);
        worker.epoch_utc_ms -= 1000;
        let (pending, accepted) = PaperReceipt::begin(&worker.paper).unwrap();
        let at = accepted.duration_since(worker.epoch).as_millis() as u64;
        let epoch = worker.epoch_utc_ms;
        let view = worker.snapshot(at + 100).unwrap();
        let _listening = view.paper_frame(Some(&[])).unwrap();
        {
            let mut paper = worker.paper.lock().unwrap();
            paper.confirm_quiet_book(at - 1);
            paper.confirm_quiet_book(at - 1);
            paper.confirm_quiet_book(at);
        }

        let book = metten_engine::sources::Stream::Book as usize;
        let held = view.paper_frame(Some(&[])).unwrap();
        assert_eq!(held.confirmations, [(epoch + at as i64 - 1, book)]);
        assert!(held.changes.is_empty());
        drop(pending);
        let resumed = view.paper_frame(Some(&[])).unwrap();
        assert_eq!(resumed.confirmations, [(epoch + at as i64, book)]);
        assert!(resumed.changes.is_empty());
    }
    #[tokio::test]
    async fn a_real_transport_receipt_holds_back_paper_until_the_worker_processes_it() {
        use futures_util::{SinkExt, StreamExt};
        use metten_engine::sources::{Connection, Stream};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let transport = Arc::new(transport::Transport::controlled(
            listener.local_addr().unwrap(),
        ));
        let peer = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
            socket.send(tokio_tungstenite::tungstenite::Message::Text(r#"{"type":"last_match","product_id":"BTC-USD","trade_id":1,"price":"97000","time":"2026-11-30T00:00:00Z"}"#.into())).await.unwrap();
            let _ = socket.next().await;
        });
        let mut worker = SourceWorker::prepare(
            &super::super::tests::all_source_strategy(),
            &[],
            transport.memory().clone(),
        )
        .unwrap();
        worker.epoch = Instant::now() - Duration::from_secs(1);
        worker.epoch_utc_ms -= 1000;
        worker
            .connection(
                Provider::Coinbase,
                worker.tokens()[Stream::Coinbase as usize],
                Connection::Open,
                0,
            )
            .unwrap();
        let _reading = worker.snapshot(0).unwrap().paper_frame(Some(&[])).unwrap();
        let fence = Fence::new();
        let (stop, mut stopped) = watch::channel(false);
        let connection = transport
            .connect(
                Provider::Coinbase,
                None,
                &mut stopped,
                Instant::now() + SHUTDOWN,
                &fence,
            )
            .await
            .unwrap();
        let (controls, mut control_rx) = mpsc::channel(1);
        let (intake, mut receive) = intake();
        let running = transport.clone();
        let paper = worker.paper.clone();
        let tokens = worker.tokens();
        let task = tokio::spawn(async move {
            let _controls = controls;
            running
                .serve_tracked(
                    connection,
                    &mut control_rx,
                    intake,
                    tokens,
                    stopped,
                    None,
                    Some(paper),
                )
                .await
        });
        let item = tokio::time::timeout(SHUTDOWN, receive.recv())
            .await
            .unwrap()
            .unwrap();
        let receipt =
            u64::try_from(item.received_at.duration_since(worker.epoch).as_millis()).unwrap();
        let held = worker
            .snapshot(receipt + 100)
            .unwrap()
            .paper_frame(Some(&[]))
            .unwrap();
        assert!(held.now_utc < worker.epoch_utc_ms + receipt as i64);
        assert!(held.changes.is_empty());
        worker.process(item, receipt + 100, 0, |_| Ok(())).unwrap();
        let complete = worker
            .snapshot(receipt + 100)
            .unwrap()
            .paper_frame(Some(&[]))
            .unwrap();
        assert_eq!(complete.now_utc, worker.epoch_utc_ms + receipt as i64 + 100);
        assert_eq!(complete.changes[0].0, worker.epoch_utc_ms + receipt as i64);
        assert_eq!(complete.changes[0].2[0].value.unwrap().to_string(), "97000");
        stop.send_replace(true);
        let _ = tokio::time::timeout(SHUTDOWN, task).await.unwrap().unwrap();
        let _ = tokio::time::timeout(SHUTDOWN, peer).await;
    }
    #[test]
    fn coinbase_trade_does_not_confirm_itself_and_heartbeat_recovers_its_price() {
        use metten_engine::sources::{Connection, Stream};
        let mut worker = paper_worker();
        worker
            .connection(
                Provider::Coinbase,
                worker.tokens()[Stream::Coinbase as usize],
                Connection::Open,
                0,
            )
            .unwrap();
        let fence = Fence::new();
        paper_feed(
            &mut worker,
            &fence,
            r#"{"type":"last_match","product_id":"BTC-USD","trade_id":1,"price":"97000","time":"2026-11-30T00:00:00Z"}"#,
            1,
        );
        paper_feed(
            &mut worker,
            &fence,
            r#"{"type":"heartbeat","product_id":"BTC-USD","last_trade_id":1}"#,
            2,
        );
        let first = worker.snapshot(2).unwrap().paper_frame(Some(&[])).unwrap();
        assert!(
            first
                .seeds
                .iter()
                .any(|(_, stream, values)| *stream == Stream::Coinbase as usize
                    && values.iter().any(|v| &*v.identity == "1"))
        );
        paper_feed(
            &mut worker,
            &fence,
            r#"{"type":"match","product_id":"BTC-USD","trade_id":2,"price":"98000","time":"2026-11-30T00:00:01Z"}"#,
            9001,
        );
        let trade = worker
            .snapshot(9001)
            .unwrap()
            .paper_frame(Some(&[]))
            .unwrap();
        let coin = Stream::Coinbase as usize;
        assert_eq!(trade.heard_utc[coin], Some(worker.epoch_utc_ms + 2));
        assert!(
            !trade
                .confirmations
                .contains(&(worker.epoch_utc_ms + 9001, coin))
        );
        assert!(
            trade
                .changes
                .iter()
                .any(|(at, stream, values)| *at == worker.epoch_utc_ms + 9001
                    && *stream == coin
                    && &*values[0].identity == "2")
        );
        paper_feed(
            &mut worker,
            &fence,
            r#"{"type":"heartbeat","product_id":"BTC-USD","last_trade_id":2}"#,
            20_001,
        );
        let recovered = worker
            .snapshot(20_001)
            .unwrap()
            .paper_frame(Some(&[]))
            .unwrap();
        assert!(
            recovered
                .confirmations
                .contains(&(worker.epoch_utc_ms + 20_001, coin))
        );
        assert!(recovered.changes.iter().any(|(at, stream, values)| *at
            == worker.epoch_utc_ms + 20_001
            && *stream == coin
            && &*values[0].identity == "2"
            && values[0].value.unwrap().to_string() == "98000"));
    }
    #[test]
    fn metadata_reference_receipts_are_not_backdated() {
        use metten_engine::sources::Stream;
        let mut worker = SourceWorker::new(
            metten_engine::sources::SourceState::display(Default::default()).unwrap(),
            memory::Memory::default(),
        )
        .unwrap();
        worker
            .connection(
                Provider::Kalshi,
                worker.tokens()[Stream::Book as usize],
                metten_engine::sources::Connection::Open,
                0,
            )
            .unwrap();
        let _reading = worker.snapshot(0).unwrap().paper_frame(Some(&[])).unwrap();
        worker
            .install_markets(
                &super::super::tests::source_markets(),
                worker.tokens()[Stream::Metadata as usize],
                10,
                |_| Ok(()),
            )
            .unwrap();
        worker
            .install_references(
                &[(
                    "KXBTC15M-0".to_owned(),
                    metten_engine::strategy::Decimal::parse("97000").unwrap(),
                )],
                100,
            )
            .unwrap();
        let frame = worker
            .snapshot(100)
            .unwrap()
            .paper_frame(Some(&[]))
            .unwrap();
        assert!(frame.metadata.iter().any(|(at, m)| m.ticker == "KXBTC15M-0"
            && m.opening.is_none()
            && *at == worker.epoch_utc_ms + 10));
        assert!(frame.metadata.iter().any(|(at, m)| m.ticker == "KXBTC15M-0"
            && m.opening.is_some()
            && *at == worker.epoch_utc_ms + 100));
        assert_eq!(
            frame.heard_utc[Stream::Metadata as usize],
            Some(worker.epoch_utc_ms + 100)
        );
    }
    #[test]
    fn a_stale_view_during_owned_rollover_preserves_queued_paper_changes() {
        let mut worker = paper_worker();
        let before = worker.snapshot(899_999).unwrap();
        let _reading = before.paper_frame(Some(&[])).unwrap();
        worker
            .paper
            .lock()
            .unwrap()
            .changes
            .push((899_999, 0, vec![]));
        worker.advance(900_001, |_| Ok(())).unwrap();
        assert!(before.paper_frame(Some(&[])).unwrap().deferred);
        let after = worker
            .snapshot(900_001)
            .unwrap()
            .paper_frame(Some(&[]))
            .unwrap();
        assert!(!after.changes.is_empty());
        assert!(!after.lost.iter().any(|lost| *lost));
    }
    #[tokio::test]
    async fn a_mismatched_result_close_is_retried_and_only_completions_acknowledge_the_page() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let transport = transport::Transport::controlled(listener.local_addr().unwrap());
        let mut worker =
            SourceWorker::prepare_display(transport.memory().clone(), Default::default()).unwrap();
        worker.epoch_utc_ms -= worker.epoch_utc_ms % 1000;
        let expected = worker.epoch_utc_ms - 60_000;
        let wanted = ("KXBTC15M-OLD".to_owned(), expected);
        let view = worker.snapshot(0).unwrap();
        assert!(
            !view
                .paper_frame(Some(std::slice::from_ref(&wanted)))
                .unwrap()
                .rotated
        );
        let (requested, request_seen) = tokio::sync::oneshot::channel();
        let (release, response_allowed) = tokio::sync::oneshot::channel();
        let peer = tokio::spawn(async move {
            let mut requested = Some(requested);
            let mut response_allowed = Some(response_allowed);
            for close in [expected + 1000, expected] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = vec![];
                let mut chunk = [0; 1024];
                while !request.ends_with(b"\r\n\r\n") {
                    let len = socket.read(&mut chunk).await.unwrap();
                    assert!(len > 0 && request.len() < 8192);
                    request.extend_from_slice(&chunk[..len]);
                }
                if close == expected {
                    requested.take().unwrap().send(()).unwrap();
                    response_allowed.take().unwrap().await.unwrap();
                }
                let body = format!(
                    r#"{{"market":{{"ticker":"KXBTC15M-OLD","close_time":"{}","status":"finalized","result":"yes"}}}}"#,
                    iso(close)
                );
                socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            }
        });
        let (_stop, mut stopped) = watch::channel(false);
        let fence = Fence::new();
        read_one_result(&transport, &mut stopped, &fence, &view)
            .await
            .unwrap();
        assert!(
            worker.paper.lock().unwrap().found.is_empty(),
            "wrong close cannot poison the result cache"
        );
        assert!(
            view.paper_frame(Some(std::slice::from_ref(&wanted)))
                .unwrap()
                .rotated
        );
        let reading = read_one_result(&transport, &mut stopped, &fence, &view);
        tokio::pin!(reading);
        tokio::select! {
            result = &mut reading => panic!("the controlled response must still be held: {result:?}"),
            result = tokio::time::timeout(SHUTDOWN, request_seen) => result.unwrap().unwrap(),
        }
        // Rebase while the HTTP response is in flight; the request-time SourceView is now stale.
        let new_epoch = worker.epoch_utc_ms + 1000;
        view.schedule_loss(ScheduleLoss {
            epoch: Some(new_epoch),
            reason: metten_engine::sources::Unavailable::MetadataChanged,
            terminal: false,
        });
        worker.observe_schedule_loss(1).unwrap();
        release.send(()).unwrap();
        reading.await.unwrap();
        assert_eq!(worker.paper.lock().unwrap().found[0].2, expected);
        assert!(worker.paper.lock().unwrap().found[0].3 >= new_epoch);
        peer.await.unwrap();
    }
    #[test]
    fn empty_market_installation_still_rejects_a_backward_clock() {
        let strategy = metten_engine::strategy::ValidatedStrategy::parse(include_str!(
            "../../../../examples/learning.json"
        ))
        .unwrap();
        let mut worker = SourceWorker::prepare(&strategy, &[], memory::Memory::default()).unwrap();
        worker.advance(1, |_| Ok(())).unwrap();
        let token = worker.tokens()[metten_engine::sources::Stream::Metadata as usize];
        assert_eq!(
            worker.install_markets(&[], token, 0, |_| Ok(())),
            Err(Failure::Protocol)
        );
        assert!(worker.install_markets(&[], token, 1, |_| Ok(())).is_ok());
    }

    #[test]
    fn a_series_feed_refuses_another_series_markets() {
        for (ticker, installed) in [("KXBTC15M", true), ("KXETH15M", false)] {
            let series = MarketSeries::find(ticker).unwrap();
            let mut worker =
                SourceWorker::prepare_display(memory::Memory::default(), series).unwrap();
            let token = worker.tokens()[metten_engine::sources::Stream::Metadata as usize];
            let markets = super::super::tests::source_markets();
            let result = worker.install_markets(&markets, token, 0, |_| Ok(()));
            assert_eq!(result.is_ok(), installed, "{ticker}: {result:?}");
            if !installed {
                assert_eq!(result, Err(Failure::Protocol));
            }
        }
    }

    #[test]
    fn exhausted_native_epoch_permanently_revokes_views_without_wrapping() {
        let strategy = metten_engine::strategy::ValidatedStrategy::parse(include_str!(
            "../../../../examples/learning.json"
        ))
        .unwrap();
        let worker = SourceWorker::prepare(&strategy, &[], memory::Memory::default()).unwrap();
        worker.gates[0].store(u64::MAX - 1, Ordering::SeqCst);
        let old = worker.snapshot(0).unwrap();
        revoke_gates(&worker.gates, &metten_engine::sources::STREAMS[..1]).unwrap();
        assert!(!old.stream_current(metten_engine::sources::Stream::Book));
        assert!(old.snapshot().is_err());
        assert!(matches!(worker.snapshot(0), Err(Failure::Capacity)));
        assert_eq!(
            revoke_gates(&worker.gates, &metten_engine::sources::STREAMS[..1]),
            Err(Failure::Capacity)
        );
    }
    #[test]
    fn pending_schedule_loss_cannot_be_relabelled_as_a_current_snapshot() {
        use metten_engine::sources::{Stream, Unavailable};
        let strategy = metten_engine::strategy::ValidatedStrategy::parse(include_str!(
            "../../../../examples/learning.json"
        ))
        .unwrap();
        let mut worker = SourceWorker::prepare(
            &strategy,
            &super::super::tests::source_markets(),
            memory::Memory::default(),
        )
        .unwrap();
        worker
            .install_markets(
                &super::super::tests::source_markets(),
                worker.tokens()[Stream::Metadata as usize],
                0,
                |_| Ok(()),
            )
            .unwrap();
        let before = worker.snapshot(0).unwrap();
        assert!(
            before
                .snapshot()
                .unwrap()
                .markets
                .iter()
                .all(|m| m.verified)
        );
        before.schedule_loss(ScheduleLoss {
            epoch: Some(0),
            reason: Unavailable::MetadataChanged,
            terminal: false,
        });
        assert!(!before.stream_current(Stream::Book));
        assert!(before.stream_current(Stream::Brti));
        assert!(before.snapshot().is_err());
        assert!(
            matches!(worker.snapshot(0), Err(Failure::Stopped)),
            "new publication cannot capture the unapplied permission generation"
        );
        worker.observe_schedule_loss(0).unwrap();
        assert!(!before.stream_current(Stream::Metadata));
        let after = worker.snapshot(0).unwrap();
        assert!(
            after
                .snapshot()
                .unwrap()
                .markets
                .iter()
                .all(|m| !m.verified)
        );
        assert_eq!(after.epoch_utc_ms, 0);
    }
    /// A fatal metadata error stops market data for good, but a closed holding's result is still
    /// read (issue #99: the live run's last result was never seen).
    #[tokio::test]
    async fn a_fatal_metadata_error_still_reads_closed_holdings_results() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let transport = Arc::new(transport::Transport::controlled(
            listener.local_addr().unwrap(),
        ));
        let mut worker =
            SourceWorker::prepare_display(transport.memory().clone(), Default::default()).unwrap();
        worker.epoch_utc_ms -= worker.epoch_utc_ms % 1000;
        let epoch = worker.epoch_utc_ms;
        let clock = (worker.epoch, epoch);
        let peer = tokio::spawn(async move {
            while let Ok(Ok((mut socket, _))) =
                tokio::time::timeout(Duration::from_secs(20), listener.accept()).await
            {
                let mut request = Vec::new();
                let mut chunk = [0; 1024];
                while !request.ends_with(b"\r\n\r\n") {
                    let n = socket.read(&mut chunk).await.unwrap();
                    assert!(n > 0 && request.len() < 8192);
                    request.extend_from_slice(&chunk[..n]);
                }
                let text = String::from_utf8(request).unwrap();
                let body = if text.contains("/markets/KXBTC15M-OLD ") {
                    format!(
                        r#"{{"market":{{"ticker":"KXBTC15M-OLD","close_time":"{}","status":"finalized","result":"yes"}}}}"#,
                        iso(epoch - 60_000)
                    )
                } else {
                    // Every metadata read gets a reply it cannot decode: a fatal error.
                    "{}".to_owned()
                };
                socket
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            }
        });
        let mut owner = Coordinator::new();
        let handle = owner.start_sources(worker).unwrap();
        handle.enable(0, true).unwrap();
        let prepared = handle.clone();
        tokio::task::spawn_blocking(move || {
            prepared.show_connection(Provider::Kalshi, metten_engine::sources::Connection::Open)?;
            prepared.prepare_fixture_markets()
        })
        .await
        .unwrap()
        .unwrap();
        let read = |wanted: Option<&[(String, i64)]>| {
            handle.latest.borrow().clone().unwrap().paper_frame(wanted)
        };
        read(Some(&[("KXBTC15M-OLD".to_owned(), epoch - 60_000)])).unwrap();
        let (latest, command) = (handle.latest.clone(), handle.command.clone());
        let (stop, stopped) = watch::channel(false);
        let task = tokio::spawn(async move {
            let mut validated = false;
            run_metadata(
                &transport,
                latest,
                command,
                Fence::new(),
                stopped,
                clock,
                &mut validated,
            )
            .await
        });
        let deadline = Instant::now() + Duration::from_secs(12);
        while !read(None).is_ok_and(|frame| !frame.results.is_empty()) {
            assert!(Instant::now() < deadline, "the result was not read");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(
            handle.latest.borrow().as_ref().unwrap().blocked
                [metten_engine::sources::Stream::Metadata as usize]
        );
        stop.send_replace(true);
        let _ = tokio::time::timeout(SHUTDOWN, task).await.unwrap();
        owner.shutdown(Instant::now() + SHUTDOWN).await.unwrap();
        peer.abort();
    }
    #[tokio::test]
    async fn startup_checks_survive_recoverable_discovery_failure() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let transport = Arc::new(transport::Transport::controlled(
            listener.local_addr().unwrap(),
        ));
        let (first, received) = tokio::sync::oneshot::channel();
        let peer = tokio::spawn(async move {
            let mut first = Some(first);
            let mut paths = Vec::new();
            for _ in 0..2 {
                let (mut socket, _) = tokio::time::timeout(SHUTDOWN, listener.accept())
                    .await
                    .unwrap()
                    .unwrap();
                let mut request = Vec::new();
                let mut chunk = [0; 1024];
                while !request.ends_with(b"\r\n\r\n") {
                    let n = socket.read(&mut chunk).await.unwrap();
                    assert!(n > 0 && request.len() < 8192);
                    request.extend_from_slice(&chunk[..n]);
                }
                paths.push(
                    std::str::from_utf8(&request)
                        .unwrap()
                        .lines()
                        .next()
                        .unwrap()
                        .split_whitespace()
                        .nth(1)
                        .unwrap()
                        .to_owned(),
                );
                if paths.len() == 2 {
                    break;
                }
                let body = r#"{"exchange_active":false}"#;
                socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
                if let Some(first) = first.take() {
                    first.send(()).unwrap();
                }
            }
            paths
        });
        let worker =
            SourceWorker::prepare_display(transport.memory().clone(), Default::default()).unwrap();
        let clock = (worker.epoch, worker.epoch_utc_ms);
        let mut owner = Coordinator::new();
        let handle = owner.start_sources(worker).unwrap();
        handle.enable(0, true).unwrap();
        let prepared = handle.clone();
        tokio::task::spawn_blocking(move || prepared.prepare_fixture_markets())
            .await
            .unwrap()
            .unwrap();
        let latest = handle.latest.clone();
        let command = handle.command.clone();
        let (stop, stopped) = watch::channel(false);
        let task = tokio::spawn(async move {
            let mut validated = false;
            let result = run_metadata(
                &transport,
                latest,
                command,
                Fence::new(),
                stopped,
                clock,
                &mut validated,
            )
            .await;
            (result, validated)
        });
        received.await.unwrap();
        // Let the first failed attempt finish before triggering a fresh metadata-token check.
        tokio::time::sleep(Duration::from_millis(1100)).await;
        handle.schedule.send_replace(Some(ScheduleLoss {
            epoch: None,
            reason: metten_engine::sources::Unavailable::MetadataChanged,
            terminal: false,
        }));
        let paths = peer.await.unwrap();
        stop.send_replace(true);
        let (_, validated) = tokio::time::timeout(SHUTDOWN, task).await.unwrap().unwrap();
        owner.shutdown(Instant::now() + SHUTDOWN).await.unwrap();
        assert!(!validated);
        assert_eq!(
            paths,
            [
                "/trade-api/v2/exchange/status",
                "/trade-api/v2/exchange/status"
            ]
        );
    }

    #[test]
    fn loss_lines_carry_utc_to_the_millisecond() {
        // Run 2's Go (issue #99) and the leap day before it.
        assert_eq!(utc_text(1_796_619_002_033), "2026-12-07T04:50:02.033Z");
        assert_eq!(utc_text(1_709_164_800_000), "2024-02-29T00:00:00.000Z");
    }
    /// Kalshi's whole-second UTC text for `ms`.
    fn iso(ms: i64) -> String {
        format!("{}Z", &utc_text(ms)[..19])
    }
    /// What Kalshi's market reads do just after a market closes and the next one opens.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Rollover {
        Healthy,
        /// The first read after the close fails once.
        ServerError,
        /// The opened market is still reported `initialized` for three seconds.
        StatusLag,
        /// The next market is listed three seconds after it opened.
        LateListing,
        /// The closing market is read again and already shows `closed`, two seconds early.
        ClosedEarly,
    }
    /// One series' metadata task across a real close; returns how long the opened market stayed
    /// unverified, and so without prices.
    async fn unverified_after_rollover(series: &str, trouble: Rollover) -> Duration {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let series = metten_engine::strategy::MarketSeries::find(series).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut transport = transport::Transport::controlled(listener.local_addr().unwrap());
        transport.serve_series(series);
        let transport = Arc::new(transport);
        let mut worker = SourceWorker::prepare_display(transport.memory().clone(), series).unwrap();
        // Whole seconds: Kalshi's times carry no milliseconds. The first market closes in 7 s.
        worker.epoch_utc_ms -= worker.epoch_utc_ms % 1000 + 893_000;
        worker.epoch -= Duration::from_secs(893);
        let epoch = worker.epoch_utc_ms;
        let clock = (worker.epoch, epoch);
        let close = clock.0 + Duration::from_secs(900);
        let ticker = series.ticker;
        let peer = tokio::spawn(async move {
            let mut failed = false;
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut chunk = [0; 1024];
                while !request.ends_with(b"\r\n\r\n") {
                    let n = socket.read(&mut chunk).await.unwrap();
                    assert!(n > 0 && request.len() < 8192);
                    request.extend_from_slice(&chunk[..n]);
                }
                let text = String::from_utf8(request).unwrap();
                let path = text.split_whitespace().nth(1).unwrap();
                let opened = utc_now_ms().unwrap() - (epoch + 900_000);
                let settling = opened < 3000;
                let row = |n: i64| {
                    let lagging = trouble == Rollover::StatusLag && settling;
                    let status = if n == 2 || n == 1 && (opened < 0 || lagging) {
                        "initialized"
                    } else if n == 0 && trouble == Rollover::ClosedEarly && opened > -2000 {
                        "closed"
                    } else {
                        "active"
                    };
                    format!(
                        r#"{{"ticker":"{ticker}-{n}","event_ticker":"{ticker}-E{n}","open_time":"{}","close_time":"{}","status":"{status}","floor_strike":97000.5}}"#,
                        iso(epoch + n * 900_000),
                        iso(epoch + (n + 1) * 900_000)
                    )
                };
                let body = if path.ends_with("/exchange/status") {
                    r#"{"exchange_active":true}"#.to_owned()
                } else if path.contains("/series/") {
                    format!(r#"{{"series":{{"ticker":"{ticker}"}}}}"#)
                } else if path.contains("/markets?") {
                    let unlisted = trouble == Rollover::LateListing && settling;
                    let rows: Vec<_> = (0..3)
                        .filter(|n| if opened < 0 { *n < 2 } else { *n > 0 })
                        .filter(|n| *n != 1 || !unlisted)
                        .map(row)
                        .collect();
                    format!(r#"{{"markets":[{}]}}"#, rows.join(","))
                } else {
                    let n = path.rsplit('-').next().unwrap().parse().unwrap();
                    format!(r#"{{"market":{}}}"#, row(n))
                };
                let fail = trouble == Rollover::ServerError && opened >= 0 && !failed;
                failed |= fail;
                let status = if fail {
                    "503 Service Unavailable"
                } else {
                    "200 OK"
                };
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(reply.as_bytes()).await;
            }
        });
        let mut owner = Coordinator::new();
        let handle = owner.start_sources(worker).unwrap();
        handle.enable(0, true).unwrap();
        let opened = handle.clone();
        tokio::task::spawn_blocking(move || {
            opened.show_connection(Provider::Kalshi, metten_engine::sources::Connection::Open)
        })
        .await
        .unwrap()
        .unwrap();
        let (latest, command) = (handle.latest.clone(), handle.command.clone());
        let (stop, stopped) = watch::channel(false);
        let task = tokio::spawn(async move {
            let mut validated = false;
            run_metadata(
                &transport,
                latest,
                command,
                Fence::new(),
                stopped,
                clock,
                &mut validated,
            )
            .await
        });
        let verified = |n: i64| {
            handle.latest.borrow().as_ref().is_some_and(|view| {
                view.snapshot().is_ok_and(|snapshot| {
                    snapshot
                        .markets
                        .iter()
                        .any(|m| m.verified && m.descriptor.market_id == format!("{ticker}-{n}"))
                })
            })
        };
        while !verified(0) {
            assert!(Instant::now() < close, "{trouble:?}: not listed at startup");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // Kalshi's lifecycle notice of the opening revokes the market views until they are read again.
        let notice = || {
            handle.schedule.send_replace(Some(ScheduleLoss {
                epoch: None,
                reason: metten_engine::sources::Unavailable::MetadataChanged,
                terminal: false,
            }))
        };
        if trouble == Rollover::ClosedEarly {
            tokio::time::sleep_until(close - Duration::from_millis(1800)).await;
            notice();
        }
        tokio::time::sleep_until(close + Duration::from_millis(600)).await;
        notice();
        while !verified(1) && close.elapsed() < Duration::from_secs(20) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let waited = close.elapsed();
        stop.send_replace(true);
        let _ = tokio::time::timeout(SHUTDOWN, task).await.unwrap();
        owner.shutdown(Instant::now() + SHUTDOWN).await.unwrap();
        peer.abort();
        waited
    }
    /// Series roll over at the same moment. One bad reply costs its own series seconds of the
    /// new market, not all of it, and costs the others nothing.
    #[tokio::test]
    async fn a_failed_market_read_at_a_rollover_is_retried_within_seconds() {
        let (healthy, error, lag, late, closed) = tokio::join!(
            unverified_after_rollover("KXBTC15M", Rollover::Healthy),
            unverified_after_rollover("KXETH15M", Rollover::ServerError),
            unverified_after_rollover("KXSOL15M", Rollover::StatusLag),
            unverified_after_rollover("KXBTC15M", Rollover::LateListing),
            unverified_after_rollover("KXETH15M", Rollover::ClosedEarly),
        );
        let waits = [healthy, error, lag, late, closed];
        assert!(healthy < Duration::from_secs(5), "{waits:?}");
        for wait in [error, lag, late, closed] {
            assert!(wait < Duration::from_secs(12), "{waits:?}");
        }
    }
    #[tokio::test]
    async fn reconnect_publishes_its_clock_before_capturing_the_open_notice() {
        use metten_engine::sources::{Connection, Stream};
        let mut worker =
            SourceWorker::prepare_display(memory::Memory::default(), Default::default()).unwrap();
        worker.epoch_utc_ms -= 65_000;
        let mut owner = Coordinator::new();
        let handle = owner.start_sources(worker).unwrap();
        handle.enable(0, true).unwrap();
        let prepared = handle.clone();
        tokio::task::spawn_blocking(move || prepared.prepare_fixture_markets())
            .await
            .unwrap()
            .unwrap();
        let (_stop, mut stop) = watch::channel(false);
        let mut latest = handle.latest.clone();
        let view = connection_view(&mut latest, &mut stop).await.unwrap();
        let token = view
            .snapshot
            .streams
            .iter()
            .find(|(stream, _, _)| *stream == Stream::Book)
            .unwrap()
            .2;
        // The metadata task can request this rebase before the queued Open is consumed.
        let at = i64::try_from(view.epoch.elapsed().as_millis()).unwrap();
        let epoch = utc_now_ms().unwrap() - at;
        if epoch.abs_diff(view.epoch_utc_ms) > MAX_INTAKE_AGE.as_millis() as u64 {
            view.schedule_loss(ScheduleLoss {
                epoch: Some(epoch),
                reason: metten_engine::sources::Unavailable::MetadataChanged,
                terminal: false,
            });
        }
        handle.notices[0].send_replace(Some((
            token,
            Connection::Open,
            Some(owner.fence(Provider::Kalshi).session().unwrap()),
        )));
        let opened = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if latest
                    .borrow()
                    .as_ref()
                    .is_some_and(|view| view.paper_frame(None).is_ok_and(|frame| frame.open[0]))
                {
                    break true;
                }
                if latest.changed().await.is_err() {
                    break false;
                }
            }
        })
        .await
        .unwrap_or(false);
        owner.shutdown(Instant::now() + SHUTDOWN).await.unwrap();
        assert!(
            opened,
            "the initial metadata rebase discarded the reconnect's Open notice"
        );
    }

    /// The metadata task reads a wanted final result through Get Market: a slow reply (1.5 s, then
    /// the 1 s pause) is ordinary work, not a sleep/wake rebase, and the result keeps the
    /// provider's close. A verified market still without `floor_strike` is read again, and the
    /// reference that read returns is shown.
    #[tokio::test]
    async fn result_reads_and_floor_strike_rereads_are_ordinary_metadata_work() {
        metadata_roundtrip(MetadataTiming::Ordinary).await;
    }
    #[tokio::test]
    async fn metadata_reconnect_rebases_an_already_stale_anchor() {
        metadata_roundtrip(MetadataTiming::StaleAnchor).await;
    }
    #[tokio::test]
    async fn metadata_wake_across_close_retires_the_old_market_before_revalidation() {
        metadata_roundtrip(MetadataTiming::AfterClose).await;
    }
    #[tokio::test]
    async fn metadata_rebase_before_close_keeps_expiry_correct_through_handshake() {
        metadata_roundtrip(MetadataTiming::DuringHandshake).await;
    }
    #[derive(Clone, Copy)]
    enum MetadataTiming {
        Ordinary,
        StaleAnchor,
        AfterClose,
        DuringHandshake,
    }
    async fn metadata_roundtrip(timing: MetadataTiming) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let stale_anchor = !matches!(timing, MetadataTiming::Ordinary);
        let across_close = matches!(
            timing,
            MetadataTiming::AfterClose | MetadataTiming::DuringHandshake
        );
        let before_close = matches!(timing, MetadataTiming::DuringHandshake);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let transport = Arc::new(transport::Transport::controlled(
            listener.local_addr().unwrap(),
        ));
        let mut worker =
            SourceWorker::prepare_display(transport.memory().clone(), Default::default()).unwrap();
        // Whole seconds: Kalshi's times carry no milliseconds.
        worker.epoch_utc_ms -= worker.epoch_utc_ms % 1000;
        if stale_anchor {
            worker.epoch_utc_ms -= 65_000;
        }
        if across_close {
            let elapsed = if before_close { 833_000 } else { 890_000 };
            worker.epoch -= Duration::from_millis(elapsed);
            worker.epoch_utc_ms -= elapsed as i64;
        }
        let epoch = worker.epoch_utc_ms;
        assert_eq!(discovery::utc_ms(&iso(epoch)), Ok(epoch));
        let mut clock = (worker.epoch, epoch);
        let peer = tokio::spawn(async move {
            while let Ok(Ok((mut socket, _))) =
                tokio::time::timeout(Duration::from_secs(20), listener.accept()).await
            {
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut chunk = [0; 1024];
                    while !request.ends_with(b"\r\n\r\n") {
                        let n = socket.read(&mut chunk).await.unwrap();
                        assert!(n > 0 && request.len() < 8192);
                        request.extend_from_slice(&chunk[..n]);
                    }
                    let text = String::from_utf8(request).unwrap();
                    let path = text.split_whitespace().nth(1).unwrap().to_owned();
                    let ticker = path.trim_start_matches("/trade-api/v2/markets/");
                    let row = |n: i64, status: &str| {
                        format!(
                            r#"{{"ticker":"KXBTC15M-{n}","event_ticker":"KXBTC15M-E{n}","market_id":"contract-{n}","open_time":"{}","close_time":"{}","status":"{status}","floor_strike":97000.5}}"#,
                            iso(epoch + n * 900_000),
                            iso(epoch + (n + 1) * 900_000)
                        )
                    };
                    let body = if ticker == "KXBTC15M-OLD" {
                        tokio::time::sleep(Duration::from_millis(1500)).await;
                        format!(
                            r#"{{"market":{{"ticker":"KXBTC15M-OLD","close_time":"{}","status":"finalized","result":"yes"}}}}"#,
                            iso(epoch - 60_000)
                        )
                    } else if path.starts_with("/trade-api/v2/markets?") {
                        assert!(across_close);
                        format!(
                            r#"{{"markets":[{},{}]}}"#,
                            row(1, "active"),
                            row(2, "active")
                        )
                    } else {
                        let n: i64 = ticker.trim_start_matches("KXBTC15M-").parse().unwrap();
                        format!(
                            r#"{{"market":{}}}"#,
                            row(
                                n,
                                if across_close && n == 0 {
                                    "finalized"
                                } else {
                                    "active"
                                }
                            )
                        )
                    };
                    socket
                        .write_all(
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            )
                            .as_bytes(),
                        )
                        .await
                        .unwrap();
                });
            }
        });
        let mut owner = Coordinator::new();
        let handle = owner.start_sources(worker).unwrap();
        handle.enable(0, true).unwrap();
        let prepared = handle.clone();
        tokio::task::spawn_blocking(move || {
            prepared.show_connection(Provider::Kalshi, metten_engine::sources::Connection::Open)?;
            prepared.prepare_fixture_markets()
        })
        .await
        .unwrap()
        .unwrap();
        let read = || handle.latest.borrow().clone().unwrap().paper_frame(None);
        if stale_anchor {
            assert!(matches!(read(), Err(Failure::Stopped)));
        } else {
            handle
                .latest
                .borrow()
                .clone()
                .unwrap()
                .paper_frame(Some(&[("KXBTC15M-OLD".to_owned(), epoch - 60_000)]))
                .unwrap();
        }
        if before_close {
            let mut latest = handle.latest.clone();
            let (_stop, mut stopped) = watch::channel(false);
            let rebased = connection_view(&mut latest, &mut stopped)
                .await
                .unwrap()
                .epoch_utc_ms;
            // The handshake starts before the original close and finishes four seconds later.
            tokio::time::sleep(Duration::from_secs(4)).await;
            let connected = connection_view(&mut latest, &mut stopped).await.unwrap();
            assert_eq!(
                connected.epoch_utc_ms, rebased,
                "the handshake required an unrelated second rebase"
            );
            clock = (connected.epoch, connected.epoch_utc_ms);
        }
        let (latest, command) = (handle.latest.clone(), handle.command.clone());
        let (stop, stopped) = watch::channel(false);
        let task = tokio::spawn(async move {
            let mut validated = true;
            run_metadata(
                &transport,
                latest,
                command,
                Fence::new(),
                stopped,
                clock,
                &mut validated,
            )
            .await
        });
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            if handle
                .latest
                .borrow()
                .as_ref()
                .is_some_and(|view| view.blocked[metten_engine::sources::Stream::Metadata as usize])
            {
                break;
            }
            let ready = if stale_anchor {
                handle.latest.borrow().as_ref().is_some_and(|view| {
                    view.snapshot().is_ok_and(|snapshot| {
                        snapshot
                            .bindings
                            .iter()
                            .filter(|b| {
                                b.requirement.field == "opening_reference" && b.value.is_some()
                            })
                            .count()
                            == 2
                    })
                })
            } else {
                read().is_ok_and(|frame| !frame.results.is_empty())
            };
            if ready {
                break;
            }
            assert!(Instant::now() < deadline, "metadata work did not finish");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        // The next pass compares the clocks; a sleep/wake rebase would unverify the markets.
        tokio::time::sleep(Duration::from_millis(2500)).await;
        let frame = read();
        let after_epoch = handle.latest.borrow().as_ref().unwrap().epoch_utc_ms;
        let blocked = handle.latest.borrow().as_ref().unwrap().blocked
            [metten_engine::sources::Stream::Metadata as usize];
        stop.send_replace(true);
        let _ = tokio::time::timeout(SHUTDOWN, task).await;
        owner.shutdown(Instant::now() + SHUTDOWN).await.unwrap();
        peer.abort();
        assert!(
            !blocked,
            "post-wake metadata terminated on an expired market"
        );
        let frame = frame.expect("metadata task left paper waiting for a clock rebase");
        if stale_anchor {
            assert!(after_epoch.abs_diff(epoch) > MAX_INTAKE_AGE.as_millis() as u64);
        } else {
            assert_eq!(after_epoch, epoch, "ordinary work triggered a clock rebase");
        }
        assert_eq!(
            frame
                .results
                .iter()
                .map(|(ticker, side, close, _)| (ticker.clone(), *side, *close))
                .collect::<Vec<_>>(),
            if stale_anchor {
                vec![]
            } else {
                vec![(
                    "KXBTC15M-OLD".to_owned(),
                    metten_engine::strategy::Side::Yes,
                    epoch - 60_000,
                )]
            }
        );
        assert_eq!(frame.markets.len(), 2);
        if across_close {
            assert_eq!(frame.markets[0].ticker, "KXBTC15M-1");
            assert_eq!(frame.markets[0].open_utc, epoch + 900_000);
            assert!(
                frame.markets[0].open_utc < frame.read_utc,
                "the missed opening moved into the future"
            );
            assert_eq!(frame.markets[1].ticker, "KXBTC15M-2");
            assert_eq!(frame.markets[1].open_utc, epoch + 1_800_000);
        }
        for market in &frame.markets {
            assert!(market.verified, "{}", market.ticker);
            assert_eq!(
                market.opening.map(|o| o.to_string()).as_deref(),
                Some("97000.5"),
                "{}",
                market.ticker
            );
        }
    }

    #[test]
    fn ordinary_metadata_work_is_not_a_sleep_event_and_terminal_facts_are_not_lost() {
        use metten_engine::sources::Unavailable;
        assert!(!clock_discontinuity(6000, 6000, false));
        assert!(clock_discontinuity(6000, 6000, true));
        assert!(clock_discontinuity(100, 10000, false));
        assert!(clock_discontinuity(100, -1, false));
        let strategy = metten_engine::strategy::ValidatedStrategy::parse(include_str!(
            "../../../../examples/learning.json"
        ))
        .unwrap();
        let worker = SourceWorker::prepare(&strategy, &[], memory::Memory::default()).unwrap();
        let view = worker.snapshot(0).unwrap();
        view.schedule_loss(ScheduleLoss {
            epoch: None,
            reason: Unavailable::Access,
            terminal: true,
        });
        view.schedule_loss(ScheduleLoss {
            epoch: Some(123),
            reason: Unavailable::MetadataChanged,
            terminal: false,
        });
        let loss = worker.schedule.borrow().unwrap();
        assert!(loss.terminal);
        assert_eq!(loss.reason, Unavailable::Access);
        assert_eq!(loss.epoch, Some(123));
    }
}

/// Which stopped market streams come back after a drop, and which must not (issue #163).
#[cfg(test)]
mod stopped_stream_tests {
    use super::*;
    use metten_engine::sources::Stream;
    use std::sync::Mutex;

    /// Kalshi for one series: its REST reads and its socket, with two markets listed.
    struct Kalshi {
        /// The status line every REST read gets; only "200 OK" has a body.
        rest: Arc<Mutex<&'static str>>,
        reads: Arc<Mutex<u32>>,
        /// Each subscribe: (connection, channel).
        subscribed: Arc<Mutex<Vec<(u32, String)>>>,
        /// Changing it drops the open connection.
        drops: watch::Sender<u32>,
        owner: Coordinator,
        handle: SourceHandle,
        peer: tokio::task::JoinHandle<()>,
    }
    fn iso(ms: i64) -> String {
        format!("{}Z", &utc_text(ms)[..19])
    }
    fn body(path: &str, start: i64) -> String {
        let row = |n: i64| {
            let status = if n == 0 { "active" } else { "initialized" };
            format!(
                r#"{{"ticker":"KXBTC15M-{n}","event_ticker":"KXBTC15M-E{n}","open_time":"{}","close_time":"{}","status":"{status}","floor_strike":97000.5}}"#,
                iso(start + n * 900_000),
                iso(start + (n + 1) * 900_000)
            )
        };
        if path.ends_with("/exchange/status") {
            r#"{"exchange_active":true}"#.into()
        } else if path.contains("/series/") {
            r#"{"series":{"ticker":"KXBTC15M"}}"#.into()
        } else if path.contains("/markets?") {
            format!(r#"{{"markets":[{},{}]}}"#, row(0), row(1))
        } else {
            let n = path.rsplit('-').next().unwrap().parse().unwrap();
            format!(r#"{{"market":{}}}"#, row(n))
        }
    }
    impl Kalshi {
        /// `first_book` answers the first book subscribe; `ID` in it is that command's id.
        async fn start(rest: &'static str, brti: bool, first_book: Option<&'static str>) -> Self {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let transport = Arc::new(transport::Transport::controlled(
                listener.local_addr().unwrap(),
            ));
            let rest = Arc::new(Mutex::new(rest));
            let reads = Arc::new(Mutex::new(0));
            let subscribed = Arc::new(Mutex::new(Vec::new()));
            let (drops, dropped) = watch::channel(0);
            let now = utc_now_ms().unwrap();
            let start = now - now % 1000 - 60_000;
            let peer = {
                let (rest, reads, subscribed) = (rest.clone(), reads.clone(), subscribed.clone());
                tokio::spawn(async move {
                    let mut connection = 0;
                    loop {
                        let (mut socket, _) = listener.accept().await.unwrap();
                        let mut peek = [0; 4096];
                        let n = socket.peek(&mut peek).await.unwrap();
                        let text = String::from_utf8_lossy(&peek[..n]).into_owned();
                        let path = text.split_whitespace().nth(1).unwrap_or_default();
                        if path == "/trade-api/ws/v2" {
                            connection += 1;
                            let first_book = first_book.filter(|_| connection == 1);
                            tokio::spawn(serve(
                                socket,
                                connection,
                                first_book,
                                subscribed.clone(),
                                dropped.clone(),
                            ));
                            continue;
                        }
                        let _ = socket.read(&mut peek).await;
                        *reads.lock().unwrap() += 1;
                        let status = *rest.lock().unwrap();
                        let body = if status == "200 OK" {
                            body(path, start)
                        } else {
                            String::new()
                        };
                        let reply = format!(
                            "HTTP/1.1 {status}\r\nLocation: /elsewhere\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = socket.write_all(reply.as_bytes()).await;
                    }
                })
            };
            let mut worker =
                SourceWorker::prepare_display(transport.memory().clone(), Default::default())
                    .unwrap();
            // Market times carry no milliseconds.
            worker.epoch_utc_ms -= worker.epoch_utc_ms % 1000;
            let mut owner = Coordinator::new();
            let mut handle = owner.start_sources(worker).unwrap();
            handle.enable(0, true).unwrap();
            if brti {
                handle.enable(1, true).unwrap();
            }
            let key = signing::Key::parse(&super::super::tests::ed_pem()).unwrap();
            owner
                .start_provider(
                    Provider::Kalshi,
                    transport,
                    &mut handle,
                    Some(("synthetic".into(), key)),
                )
                .unwrap();
            Self {
                rest,
                reads,
                subscribed,
                drops,
                owner,
                handle,
                peer,
            }
        }
        fn drop_connection(&self) {
            self.drops.send_modify(|n| *n += 1);
        }
        fn logged(&self, text: &str) -> bool {
            self.handle.logged().iter().any(|line| line.contains(text))
        }
        /// The last connection that subscribed anything, and whether that included `channel`.
        fn last(&self, channel: &str) -> (u32, bool) {
            let subscribed = self.subscribed.lock().unwrap();
            let last = subscribed.last().map_or(0, |(n, _)| *n);
            let found = subscribed.iter().any(|(n, c)| *n == last && c == channel);
            (last, found)
        }
        /// The current market is verified and its order book is live.
        fn book(&self) -> bool {
            self.handle.latest.borrow().as_ref().is_some_and(|view| {
                view.stream_current(Stream::Book)
                    && view.snapshot().is_ok_and(|s| {
                        s.current_market.as_deref() == Some("KXBTC15M-0")
                            && s.markets.iter().any(|m| m.verified)
                            && s.bindings
                                .iter()
                                .any(|b| b.requirement.field == "bid" && b.initialized)
                    })
            })
        }
        async fn until(&self, what: &str, seconds: u64, done: impl Fn(&Self) -> bool) {
            let deadline = Instant::now() + Duration::from_secs(seconds);
            while !done(self) {
                assert!(
                    Instant::now() < deadline,
                    "{what}: not within {seconds} s; subscribed {:?}, logged {:#?}",
                    self.subscribed.lock().unwrap(),
                    self.handle.logged()
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        async fn stop(mut self) {
            self.owner
                .shutdown(Instant::now() + SHUTDOWN)
                .await
                .unwrap();
            self.peer.abort();
        }
    }
    async fn serve(
        socket: tokio::net::TcpStream,
        connection: u32,
        mut first_book: Option<&'static str>,
        subscribed: Arc<Mutex<Vec<(u32, String)>>>,
        mut dropped: watch::Receiver<u32>,
    ) {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;
        dropped.borrow_and_update();
        let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
        let mut seq = [0_u64; 5];
        let mut live = [false; 5];
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            let mut frames = Vec::new();
            let mut next = |sid: usize| {
                seq[sid] += 1;
                seq[sid]
            };
            tokio::select! {
                _ = dropped.changed() => return,
                _ = tick.tick() => {
                    if live[4] {
                        frames.push(format!(r#"{{"type":"event_finalized","sid":4,"seq":{},"msg":{{"event_ticker":"KXOTHER-1","finalized_ts":1}}}}"#, next(4)));
                    }
                    if live[3] {
                        let at = utc_now_ms().unwrap();
                        frames.push(format!(r#"{{"type":"cfbenchmarks_value","sid":3,"seq":{},"msg":{{"index_id":"BRTI","data":"{{\"id\":\"BRTI\",\"time\":{at},\"value\":\"68000.12\"}}"}}}}"#, next(3)));
                    }
                }
                message = socket.next() => {
                    let Some(Ok(message)) = message else { return };
                    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&message.into_data()) else { continue };
                    let params = &value["params"];
                    let mut books = params["market_tickers"].clone();
                    if value["cmd"] == "subscribe" {
                        let channel = params["channels"][0].as_str().unwrap().to_owned();
                        let sid = match channel.as_str() {
                            "orderbook_delta" => 1,
                            "trade" => 2,
                            "cfbenchmarks_value" => 3,
                            _ => 4,
                        };
                        subscribed.lock().unwrap().push((connection, channel.clone()));
                        let refusal = first_book.filter(|_| sid == 1);
                        if let Some(reply) = refusal {
                            first_book = None;
                            if reply.contains("ID") {
                                let reply = reply.replace("ID", &value["id"].to_string());
                                let _ = socket.send(Message::Text(reply.into())).await;
                                continue;
                            }
                        }
                        frames.push(format!(r#"{{"type":"subscribed","msg":{{"sid":{sid},"channel":"{channel}"}}}}"#));
                        if let Some(reply) = refusal {
                            frames.push(reply.to_owned());
                            books = serde_json::Value::Null;
                        }
                        if sid != 1 {
                            books = serde_json::Value::Null;
                        }
                        live[sid] = sid != 3;
                    } else if params["action"] == "indexlist" {
                        frames.push(format!(r#"{{"type":"cfbenchmarks_value_indexlist","sid":3,"seq":{},"msg":{{"index_ids":["BRTI"]}}}}"#, next(3)));
                        live[3] = true;
                    } else if params["sid"] != 1 || params["action"] == "delete_markets" || value["cmd"] == "unsubscribe" {
                        books = serde_json::Value::Null;
                    }
                    for ticker in books.as_array().into_iter().flatten() {
                        frames.push(format!(r#"{{"type":"orderbook_snapshot","sid":1,"seq":{},"msg":{{"market_ticker":{ticker},"yes_dollars_fp":[["0.36","1"]],"no_dollars_fp":[["0.63","1"]]}}}}"#, next(1)));
                    }
                }
            }
            for frame in frames {
                if socket.send(Message::Text(frame.into())).await.is_err() {
                    return;
                }
            }
        }
    }

    /// A 404 or redirect from REST after a drop, and one more drop while REST is still wrong.
    async fn unexpected_reply(rest: &'static str, brti: bool) {
        let what = format!("{rest}, BRTI {brti}");
        let feed = Kalshi::start("200 OK", brti, None).await;
        feed.until(&format!("{what}: first book"), 15, Kalshi::book)
            .await;
        let healthy = *feed.reads.lock().unwrap();
        *feed.rest.lock().unwrap() = rest;
        feed.drop_connection();
        feed.until(&format!("{what}: a wrong reply"), 15, |f| {
            *f.reads.lock().unwrap() > healthy
        })
        .await;
        tokio::time::sleep(Duration::from_secs(2)).await;
        feed.drop_connection();
        feed.until(&format!("{what}: third connection"), 30, |f| {
            f.last("").0 == 3
        })
        .await;
        // Long enough for a retry that is not paced to show.
        tokio::time::sleep(Duration::from_secs(4)).await;
        let reads = *feed.reads.lock().unwrap();
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert!(*feed.reads.lock().unwrap() - reads <= 2, "{what}");
        assert!(!feed.book(), "{what}");
        *feed.rest.lock().unwrap() = "200 OK";
        feed.until(&format!("{what}: book again"), 45, Kalshi::book)
            .await;
        assert!(feed.last("orderbook_delta").1, "{what}");
        // BRTI's subscribe follows the book's, so it may still be on its way.
        feed.until(&format!("{what}: BRTI"), 5, |f| {
            f.last("cfbenchmarks_value").1 == brti
        })
        .await;
        assert!(feed.last("").0 <= 5, "{what}");
        assert!(!feed.logged("task ended"), "{what}");
        assert!(
            feed.logged("Kalshi market data stopped: invalid_value"),
            "{what}: the stop was not logged"
        );
        feed.stop().await;
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_unexpected_rest_reply_without_brti_does_not_end_market_data() {
        tokio::join!(
            unexpected_reply("404 Not Found", false),
            unexpected_reply("302 Found", false)
        );
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_unexpected_rest_reply_with_brti_does_not_end_market_data() {
        tokio::join!(
            unexpected_reply("404 Not Found", true),
            unexpected_reply("302 Found", true)
        );
    }

    /// Access REST refuses stays refused: no more reads, and no new task or connection for it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn refused_rest_access_stays_stopped_after_a_drop() {
        let mut feed = Kalshi::start("401 Unauthorized", false, None).await;
        feed.until("stop logged", 15, |f| {
            f.logged("Kalshi market data stopped: access_refused")
        })
        .await;
        *feed.rest.lock().unwrap() = "200 OK";
        tokio::time::sleep(Duration::from_secs(8)).await;
        assert_eq!(*feed.reads.lock().unwrap(), 1);
        feed.drop_connection();
        let deadline = Instant::now() + Duration::from_secs(15);
        while feed.owner.active(Provider::Kalshi) {
            assert!(Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(feed.logged("task ended: none of its streams is wanted or allowed"));
        assert_eq!(feed.last("").0, 1);
        feed.owner
            .shutdown(Instant::now() + SHUTDOWN)
            .await
            .unwrap();
        feed.peer.abort();
    }

    /// The order book alone is stopped on the first connection. Only refused access (code 9)
    /// keeps it stopped on the next one; each way it stops is logged.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_stopped_book_returns_on_the_next_connection_unless_access_was_refused() {
        async fn case(reply: &'static str, line: &'static str, returns: bool) {
            let feed = Kalshi::start("200 OK", true, Some(reply)).await;
            feed.until(line, 15, |f| f.logged(line)).await;
            // The rest of the connection stays up, and nothing asks for the book again on it.
            tokio::time::sleep(Duration::from_secs(3)).await;
            assert_eq!(feed.last("trade"), (1, true), "{line}");
            feed.drop_connection();
            feed.until(line, 20, |f| f.last("trade") == (2, true)).await;
            if returns {
                feed.until(line, 15, Kalshi::book).await;
            } else {
                tokio::time::sleep(Duration::from_secs(4)).await;
                assert!(!feed.last("orderbook_delta").1, "{line}");
            }
            assert!(!feed.logged("task ended"), "{line}");
            feed.stop().await;
        }
        tokio::join!(
            case(
                r#"{"type":"error","id":ID,"msg":{"code":9,"msg":"Authentication required"}}"#,
                "Kalshi Book subscription refused (code 9)",
                false
            ),
            case(
                r#"{"type":"error","id":ID,"msg":{"code":5,"msg":"Unknown command"}}"#,
                "Kalshi Book subscription refused (code 5)",
                true
            ),
            case(
                r#"{"type":"orderbook_snapshot","sid":1,"seq":1,"msg":{"market_ticker":"KXBTC15M-0","yes_dollars_fp":[["nonsense","1"]]}}"#,
                "Kalshi Book stream failed: Protocol",
                true
            ),
        );
    }

    #[test]
    fn quiet_book_delta_updates_status_age_identity_and_revision() {
        use metten_engine::sources::{Connection, Stream};
        let mut worker = super::tests::paper_worker();
        let fence = Fence::new();
        let book_token = worker.tokens()[Stream::Book as usize];
        worker
            .connection(Provider::Kalshi, book_token, Connection::Open, 0)
            .unwrap();
        let feed = |worker: &mut SourceWorker, msg: &str, at: u64| {
            let mut item = Intake::new(
                Provider::Kalshi,
                &fence,
                worker.memory.copy(msg.as_bytes()).unwrap(),
                Instant::now(),
            );
            item.source_tokens = Some(worker.tokens());
            item.receipt_ms = Some(at);
            worker.process(item, at, 0, |_| Ok(())).unwrap();
        };
        feed(
            &mut worker,
            r#"{"type":"subscribed","msg":{"sid":1,"channel":"orderbook_delta"}}"#,
            0,
        );
        feed(
            &mut worker,
            r#"{"type":"orderbook_snapshot","sid":1,"seq":1,"msg":{"market_ticker":"KXBTC15M-0","yes_dollars_fp":[["0.35","10"],["0.40","5"]],"no_dollars_fp":[["0.55","8"],["0.58","4"]],"ts_ms":1000}}"#,
            0,
        );
        let rev0 = worker.snapshot(0).unwrap().snapshot.revision;
        for step in 1..=29_u64 {
            let at = step * 1_000;
            let seq = step + 1;
            let msg = format!(
                r#"{{"type":"orderbook_delta","sid":1,"seq":{seq},"sending_ts_ms":{at},"msg":{{"market_ticker":"KXBTC15M-0","side":"yes","price_dollars":"0.35","delta_fp":"1","ts_ms":{ts}}}}}"#,
                ts = 1000 + at
            );
            feed(&mut worker, &msg, at);
        }
        let view = worker.snapshot(29_000).unwrap();
        assert!(
            view.snapshot.revision > rev0,
            "snapshot revision must advance on quiet book deltas"
        );
        let book_bindings: Vec<_> = view
            .snapshot
            .bindings
            .iter()
            .filter(|b| {
                b.requirement.source == metten_engine::strategy::Source::Kalshi
                    && matches!(b.requirement.field.as_str(), "bid" | "buyable_ask")
                    && matches!(
                        &b.binding.scope,
                        metten_engine::strategy::BindingScope::Contract { market_id, .. }
                        if market_id == "KXBTC15M-0"
                    )
            })
            .collect();
        assert!(!book_bindings.is_empty());
        for b in book_bindings {
            assert_eq!(b.age_ms, Some(0), "live book must have age_ms == 0");
            assert_eq!(
                b.provider_identity.as_deref(),
                Some("1:30"),
                "live book identity must reflect latest quiet delta"
            );
            assert_eq!(b.provider_time_utc.as_deref(), Some("30000"));
        }
    }

    #[test]
    fn quiet_book_delta_preserves_seed_identity_and_market_order() {
        use metten_engine::sources::{Connection, Stream};
        let mut worker = super::tests::paper_worker();
        let fence = Fence::new();
        let book_token = worker.tokens()[Stream::Book as usize];
        worker
            .connection(Provider::Kalshi, book_token, Connection::Open, 0)
            .unwrap();
        let feed = |worker: &mut SourceWorker, msg: &str, at: u64| {
            let mut item = Intake::new(
                Provider::Kalshi,
                &fence,
                worker.memory.copy(msg.as_bytes()).unwrap(),
                Instant::now(),
            );
            item.source_tokens = Some(worker.tokens());
            item.receipt_ms = Some(at);
            worker.process(item, at, 0, |_| Ok(())).unwrap();
        };
        feed(
            &mut worker,
            r#"{"type":"subscribed","msg":{"sid":1,"channel":"orderbook_delta"}}"#,
            0,
        );
        feed(
            &mut worker,
            r#"{"type":"orderbook_snapshot","sid":1,"seq":1,"msg":{"market_ticker":"KXBTC15M-0","yes_dollars_fp":[["0.35","10"],["0.40","5"]],"no_dollars_fp":[["0.55","8"],["0.58","4"]]}}"#,
            1,
        );
        feed(
            &mut worker,
            r#"{"type":"orderbook_snapshot","sid":1,"seq":2,"msg":{"market_ticker":"KXBTC15M-1","yes_dollars_fp":[["0.35","10"],["0.40","5"]],"no_dollars_fp":[["0.55","8"],["0.58","4"]]}}"#,
            2,
        );
        // Quiet delta on M0: must update M0's seed identity to "1:3" and move M0 after M1 as on main.
        feed(
            &mut worker,
            r#"{"type":"orderbook_delta","sid":1,"seq":3,"msg":{"market_ticker":"KXBTC15M-0","side":"yes","price_dollars":"0.35","delta_fp":"2"}}"#,
            3,
        );
        let frame = worker.snapshot(3).unwrap().paper_frame(Some(&[])).unwrap();
        let book_seeds = frame
            .seeds
            .iter()
            .find(|(_, s, _)| *s == Stream::Book as usize)
            .map(|(_, _, values)| values)
            .expect("book seeds present");
        let markets: Vec<_> = book_seeds
            .iter()
            .map(|v| (v.market.as_deref().unwrap(), v.identity.as_ref()))
            .collect();
        assert_eq!(
            markets,
            vec![
                ("KXBTC15M-1", "1:2"),
                ("KXBTC15M-1", "1:2"),
                ("KXBTC15M-0", "1:3"),
                ("KXBTC15M-0", "1:3"),
            ]
        );
    }

    #[test]
    fn quiet_book_delta_checks_token_schedule_and_clock_rebase_fallback() {
        use metten_engine::sources::{Connection, Stream};
        let mut worker = super::tests::paper_worker();
        let fence = Fence::new();
        let book_token = worker.tokens()[Stream::Book as usize];
        worker
            .connection(Provider::Kalshi, book_token, Connection::Open, 0)
            .unwrap();
        let _listening = worker.snapshot(0).unwrap().paper_frame(Some(&[])).unwrap();
        let make_item = |worker: &SourceWorker, fence: &Fence, msg: &str, at: u64, tokens| {
            let mut item = Intake::new(
                Provider::Kalshi,
                fence,
                worker.memory.copy(msg.as_bytes()).unwrap(),
                Instant::now(),
            );
            item.source_tokens = Some(tokens);
            item.receipt_ms = Some(at);
            item
        };
        let tokens = worker.tokens();
        let item = make_item(
            &worker,
            &fence,
            r#"{"type":"subscribed","msg":{"sid":1,"channel":"orderbook_delta"}}"#,
            1,
            tokens,
        );
        worker.process(item, 1, 0, |_| Ok(())).unwrap();
        let item = make_item(
            &worker,
            &fence,
            r#"{"type":"orderbook_snapshot","sid":1,"seq":1,"msg":{"market_ticker":"KXBTC15M-0","yes_dollars_fp":[["0.35","10"],["0.40","5"]],"no_dollars_fp":[["0.55","8"],["0.58","4"]]}}"#,
            2,
            tokens,
        );
        worker.process(item, 2, 0, |_| Ok(())).unwrap();

        // 1. Stale StreamToken on a quiet delta must fail with Stopped.
        let mut stale_tokens = worker.tokens();
        stale_tokens[Stream::Book as usize] = stale_tokens[Stream::Trades as usize];
        let item = make_item(
            &worker,
            &fence,
            r#"{"type":"orderbook_delta","sid":1,"seq":2,"msg":{"market_ticker":"KXBTC15M-0","side":"yes","price_dollars":"0.35","delta_fp":"1"}}"#,
            3,
            stale_tokens,
        );
        assert_eq!(
            worker.process(item, 3, 0, |_| Ok(())),
            Err(Failure::Stopped)
        );

        // Fresh worker for clock rebase fallback and pending ScheduleLoss checks.
        let mut worker = super::tests::paper_worker();
        let fence2 = Fence::new();
        let book_token = worker.tokens()[Stream::Book as usize];
        worker
            .connection(Provider::Kalshi, book_token, Connection::Open, 0)
            .unwrap();
        let _listening = worker.snapshot(0).unwrap().paper_frame(Some(&[])).unwrap();
        let tokens = worker.tokens();
        for (at, msg) in [
            (
                1,
                r#"{"type":"subscribed","msg":{"sid":1,"channel":"orderbook_delta"}}"#,
            ),
            (
                2,
                r#"{"type":"orderbook_snapshot","sid":1,"seq":1,"msg":{"market_ticker":"KXBTC15M-0","yes_dollars_fp":[["0.35","10"],["0.40","5"]],"no_dollars_fp":[["0.55","8"],["0.58","4"]]}}"#,
            ),
        ] {
            let item = make_item(&worker, &fence2, msg, at, tokens);
            worker.process(item, at, 0, |_| Ok(())).unwrap();
        }

        // 2. Clock rebase fallback: clearing paper.values makes the next quiet delta repopulate it.
        {
            let mut paper = worker.paper.lock().unwrap();
            paper.values.clear();
            paper.changes.clear();
        }
        let item = make_item(
            &worker,
            &fence2,
            r#"{"type":"orderbook_delta","sid":1,"seq":2,"msg":{"market_ticker":"KXBTC15M-0","side":"yes","price_dollars":"0.35","delta_fp":"1"}}"#,
            5,
            tokens,
        );
        worker.process(item, 5, 0, |_| Ok(())).unwrap();
        {
            let paper = worker.paper.lock().unwrap();
            assert_eq!(
                paper.values.len(),
                4,
                "quiet delta after clock rebase must repopulate paper.values"
            );
            assert_eq!(
                paper.changes.len(),
                1,
                "quiet delta after clock rebase must emit a change"
            );
        }

        // 3. Pending ScheduleLoss ignores quiet delta without updating paper.heard.
        worker.schedule.send_replace(Some(ScheduleLoss {
            epoch: None,
            reason: metten_engine::sources::Unavailable::MetadataChanged,
            terminal: false,
        }));
        let heard_before = worker.paper.lock().unwrap().heard[Stream::Book as usize];
        let item = make_item(
            &worker,
            &fence2,
            r#"{"type":"orderbook_delta","sid":1,"seq":3,"msg":{"market_ticker":"KXBTC15M-0","side":"yes","price_dollars":"0.35","delta_fp":"1"}}"#,
            6,
            tokens,
        );
        worker.process(item, 6, 0, |_| Ok(())).unwrap();
        assert_eq!(
            worker.paper.lock().unwrap().heard[Stream::Book as usize],
            heard_before,
            "quiet delta during pending schedule loss must be ignored"
        );
    }

    /// With >64 messages already queued before the burst begins, the 64-message burst cap must
    /// publish a snapshot after at most 64 messages rather than draining the entire queue first.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn saturated_intake_still_publishes_snapshots_at_burst_limit() {
        use metten_engine::sources::Connection;
        use std::io::Write as _;
        let mut coordinator = Coordinator::new();
        coordinator.test_intake_capacity = Some(130);
        let worker = super::tests::paper_worker();
        let k_token = worker.tokens()[metten_engine::sources::Stream::Book as usize];
        let handle = coordinator.start_sources(worker).unwrap();
        let kalshi_fence = Fence::new();
        handle.notices[Provider::Kalshi.index()].send_replace(Some((
            k_token,
            Connection::Open,
            Some(kalshi_fence.clone()),
        )));
        let mut latest = handle.latest.clone();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if latest.borrow().as_ref().is_some_and(|v| {
                v.snapshot.sources.iter().any(|(s, c)| {
                    *s == metten_engine::strategy::Source::Kalshi && *c == Connection::Open
                })
            }) {
                break;
            }
            assert!(Instant::now() < deadline, "Kalshi did not open");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let tokens = {
            let v = latest.borrow().clone().unwrap();
            metten_engine::sources::STREAMS.map(|stream| {
                v.snapshot
                    .streams
                    .iter()
                    .find(|(s, ..)| *s == stream)
                    .map(|(_, _, t)| *t)
                    .unwrap()
            })
        };
        // Subscribe and seed an initial book snapshot, waiting for completion so `rev0` is exact.
        for msg in [
            r#"{"type":"subscribed","msg":{"sid":1,"channel":"orderbook_delta"}}"#,
            r#"{"type":"orderbook_snapshot","sid":1,"seq":1,"msg":{"market_ticker":"KXBTC15M-0","yes_dollars_fp":[["0.35","10"],["0.40","5"]],"no_dollars_fp":[["0.55","8"],["0.58","4"]]}}"#,
        ] {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let mut item = Intake::new(
                Provider::Kalshi,
                &kalshi_fence,
                handle.memory.copy(msg.as_bytes()).unwrap(),
                Instant::now(),
            );
            item.source_tokens = Some(tokens);
            item.completion = Some(tx);
            handle.intake.send(item).await.unwrap();
            rx.await.unwrap().unwrap();
        }

        // Build a 2,000-level snapshot suffix for items 65..=128 so burst #2 takes hundreds of ms,
        // giving `latest.changed()` plenty of room to observe snapshot #1 (at `seq == 65`) even
        // under heavy CPU load before burst #2 completes. Without `burst >= 64`, all 128
        // pre-queued items drain in one burst and the very first published snapshot has `seq == 129`.
        let mut yes_levels = String::with_capacity(40_000);
        for lvl in 101..=2100_u32 {
            if lvl > 101 {
                yes_levels.push(',');
            }
            use std::fmt::Write as _;
            let _ = write!(yes_levels, r#"["0.{lvl:04}","10"]"#);
        }
        let snap_suffix = format!(
            r#","msg":{{"market_ticker":"KXBTC15M-0","yes_dollars_fp":[{yes_levels}],"no_dollars_fp":[["0.49","10"]]}}}}"#
        );

        // Hold `handle.paper` so the worker cannot finish a snapshot or process messages while we
        // pre-queue all 128 items (#1..=#64 small deltas, #65..=#128 2,000-level snapshots).
        let hold = handle.paper.lock().unwrap();
        let mut seq = 1_u64;
        for _ in 1..=64 {
            seq += 1;
            let msg = format!(
                r#"{{"type":"orderbook_delta","sid":1,"seq":{seq},"msg":{{"market_ticker":"KXBTC15M-0","side":"yes","price_dollars":"0.35","delta_fp":"1"}}}}"#
            );
            let mut item = Intake::new(
                Provider::Kalshi,
                &kalshi_fence,
                handle.memory.copy(msg.as_bytes()).unwrap(),
                Instant::now(),
            );
            item.source_tokens = Some(tokens);
            handle.intake.try_send(item).unwrap();
        }
        let mut buf = Vec::with_capacity(snap_suffix.len() + 64);
        for _ in 65..=128 {
            seq += 1;
            buf.clear();
            let _ = write!(buf, r#"{{"type":"orderbook_snapshot","sid":1,"seq":{seq}"#);
            buf.extend_from_slice(snap_suffix.as_bytes());
            let mut item = Intake::new(
                Provider::Kalshi,
                &kalshi_fence,
                handle.memory.copy(&buf).unwrap(),
                Instant::now(),
            );
            item.source_tokens = Some(tokens);
            handle.intake.try_send(item).unwrap();
        }
        latest.borrow_and_update();
        drop(hold);

        // Skip at most one pre-burst idle snapshot (`seq == 1`) if `hold` caught the worker inside
        // `source.snapshot(at)` before it polled `rx`.
        let wait_deadline = Instant::now() + Duration::from_secs(5);
        let seq1 = loop {
            let remaining = wait_deadline.saturating_duration_since(Instant::now());
            tokio::time::timeout(remaining, latest.changed())
                .await
                .expect("timed out waiting for post-burst snapshot")
                .unwrap();
            let s = match latest
                .borrow()
                .as_ref()
                .unwrap()
                .market_details
                .get("KXBTC15M-0")
                .and_then(|slots| slots[0].as_ref())
            {
                Some(wire::Details::Book { sequence, .. }) => *sequence,
                other => panic!(
                    "expected Book details on published snapshot, got {:?}",
                    other.is_some()
                ),
            };
            if s > 1 {
                break s;
            }
        };
        coordinator
            .shutdown(Instant::now() + SHUTDOWN)
            .await
            .unwrap();
        // Initial snapshot was seq=1; items #1..=#64 are seq=2..=65. With `burst >= 64`, the first
        // published snapshot must occur at seq=65 (at most 64 messages processed). Without the cap,
        // all 128 pre-queued items drain first and seq1 is 129.
        assert!(
            (2..=65).contains(&seq1),
            "expected first published snapshot after at most 64 messages (seq <= 65), got seq={seq1}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn open_notice_not_overtaken_by_first_message_during_busy_burst() {
        use metten_engine::sources::Connection;
        let mut coordinator = Coordinator::new();
        let worker = super::tests::paper_worker();
        let k_token = worker.tokens()[metten_engine::sources::Stream::Book as usize];
        let handle = coordinator.start_sources(worker).unwrap();
        let kalshi_fence = Fence::new();
        let k_open = handle.notices[Provider::Kalshi.index()].clone();
        let c_open = handle.notices[Provider::Coinbase.index()].clone();
        // Open Kalshi and wait for the snapshot to reflect it.
        k_open.send_replace(Some((
            k_token,
            Connection::Open,
            Some(kalshi_fence.clone()),
        )));
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if handle.latest.borrow().as_ref().is_some_and(|v| {
                v.snapshot.sources.iter().any(|(s, c)| {
                    *s == metten_engine::strategy::Source::Kalshi && *c == Connection::Open
                })
            }) {
                break;
            }
            assert!(Instant::now() < deadline, "Kalshi did not open");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let current_tokens = |handle: &SourceHandle| -> [metten_engine::sources::StreamToken; 6] {
            let v = handle.latest.borrow().clone().unwrap();
            metten_engine::sources::STREAMS.map(|stream| {
                v.snapshot
                    .streams
                    .iter()
                    .find(|(s, ..)| *s == stream)
                    .map(|(_, _, t)| *t)
                    .unwrap()
            })
        };
        let k_tokens = current_tokens(&handle);
        // Subscribe Kalshi book and seed snapshot so quiet deltas flood the intake queue.
        let send_k = |msg: &str| {
            let mut item = Intake::new(
                Provider::Kalshi,
                &kalshi_fence,
                handle.memory.copy(msg.as_bytes()).unwrap(),
                Instant::now(),
            );
            item.source_tokens = Some(k_tokens);
            handle.intake.try_send(item).ok();
        };
        send_k(r#"{"type":"subscribed","msg":{"sid":1,"channel":"orderbook_delta"}}"#);
        send_k(
            r#"{"type":"orderbook_snapshot","sid":1,"seq":1,"msg":{"market_ticker":"KXBTC15M-0","yes_dollars_fp":[["0.35","10"],["0.40","5"]],"no_dollars_fp":[["0.55","8"],["0.58","4"]]}}"#,
        );
        let mut seq = 1_u64;
        let mut trade_id = 100_u64;
        let mut dropped = 0_usize;
        // Background flooder keeps `handle.intake` busy so the worker stays inside its 64-item burst loop.
        let flood_stop = Arc::new(AtomicBool::new(false));
        let flood_flag = flood_stop.clone();
        let flood_tx = handle.intake.clone();
        let flood_mem = handle.memory.clone();
        let flood_fence = kalshi_fence.clone();
        let flooder = tokio::spawn(async move {
            while !flood_flag.load(Ordering::Relaxed) {
                seq += 1;
                let msg = format!(
                    r#"{{"type":"orderbook_delta","sid":1,"seq":{seq},"msg":{{"market_ticker":"KXBTC15M-0","side":"yes","price_dollars":"0.35","delta_fp":"1"}}}}"#
                );
                if let Ok(bytes) = flood_mem.copy(msg.as_bytes()) {
                    let mut item =
                        Intake::new(Provider::Kalshi, &flood_fence, bytes, Instant::now());
                    item.source_tokens = Some(k_tokens);
                    if flood_tx.send(item).await.is_err() {
                        break;
                    }
                }
            }
        });
        tokio::time::sleep(Duration::from_millis(5)).await;
        for _round in 0..40_u64 {
            // Send Coinbase Open notice followed immediately (0 ms) by subscriptions + last_match.
            let cb_fence = Fence::new();
            let cb_tokens = current_tokens(&handle);
            let token = cb_tokens[metten_engine::sources::Stream::Coinbase as usize];
            c_open.send_replace(Some((token, Connection::Open, Some(cb_fence.clone()))));
            let mut sub_item = Intake::new(
                Provider::Coinbase,
                &cb_fence,
                handle
                    .memory
                    .copy(
                        br#"{"type":"subscriptions","channels":[{"name":"matches","product_ids":["BTC-USD"]},{"name":"heartbeat","product_ids":["BTC-USD"]}]}"#,
                    )
                    .unwrap(),
                Instant::now(),
            );
            sub_item.source_tokens = Some(cb_tokens);
            handle.intake.send(sub_item).await.unwrap();
            trade_id += 1;
            let (tx, rx) = tokio::sync::oneshot::channel();
            let match_msg = format!(
                r#"{{"type":"last_match","trade_id":{trade_id},"product_id":"BTC-USD","price":"68000.00","time":"2026-12-30T00:00:00Z"}}"#
            );
            let mut match_item = Intake::new(
                Provider::Coinbase,
                &cb_fence,
                handle.memory.copy(match_msg.as_bytes()).unwrap(),
                Instant::now(),
            );
            match_item.source_tokens = Some(cb_tokens);
            match_item.completion = Some(tx);
            handle.intake.send(match_item).await.unwrap();
            let _ = rx.await.unwrap();
            if cb_fence.cause.lock().unwrap().is_some() {
                dropped += 1;
            }
            // Disconnect Coinbase cleanly before next round.
            let next_token =
                current_tokens(&handle)[metten_engine::sources::Stream::Coinbase as usize];
            c_open.send_replace(Some((next_token, Connection::Disconnected, None)));
            tokio::time::sleep(Duration::from_millis(3)).await;
        }
        flood_stop.store(true, Ordering::Relaxed);
        let _ = flooder.await;
        coordinator
            .shutdown(Instant::now() + SHUTDOWN)
            .await
            .unwrap();
        assert_eq!(
            dropped, 0,
            "Coinbase Open notice was overtaken by its first message in {dropped}/40 rounds"
        );
    }
}
