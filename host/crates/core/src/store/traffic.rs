//! Traffic over time for the graph (ARCHITECTURE.md §5.6, §5.8).
//!
//! Two series: bytes the runtime captured (10 ms bins, sparse; past an hour's worth of bins the
//! older ones merge into 100 ms bins), and the whole-app `TrafficStats` counters the runtime
//! samples every 500 ms (the default graph source), without what traffic-police itself moved over
//! the app's sockets.

use std::collections::{BTreeMap, HashMap, VecDeque};

use crate::fmt::{NS_PER_SEC, Ts};
use crate::model::SourceId;

pub const BIN_NS: u64 = 10_000_000;
/// The bins older captured bytes merge into.
pub const COARSE_BIN_NS: u64 = 100_000_000;
/// Fine bins kept at most: an hour of traffic in every 10 ms bin. Past it, the older half merges
/// into coarse bins, so a long session costs a tenth as much per hour (ARCHITECTURE.md §5.6).
const FINE_BINS: usize = (3600 * NS_PER_SEC / BIN_NS) as usize;

/// What Android counts for a packet besides what it carries: the headers of IP (20 bytes) and of
/// TCP with its timestamps (32).
const HEADERS: u64 = 52;
/// The most that a packet carries on a device's loopback interface.
const SEGMENT: u64 = 65_484;
/// What a packet of an Ethernet carries. Older versions of Android count a bigger one as so many of
/// these as it would take, each with its headers.
const SMALL: u64 = 1_448;
/// What went may be in a sample that begins this much later. Since Android 15 the counters that an
/// app is given can be a second old, and on some devices two: the system keeps one for a second,
/// and the app what the system told it for another. (Until 2026-12-29 this was 1.2 s.)
const LATE: u64 = 2_500_000_000;
/// The clocks of this computer and of the device agree about that well.
const EARLY: u64 = 10_000_000;
/// Own traffic that waits for its samples, at most (with no samples there is no end to it).
const MAX_OWN: usize = 1000;
/// The samples that it is looked for in, at most: those of the last half minute.
const RECENT: usize = 60;

/// Which numbers the graph draws.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GraphSource {
    /// Whole-app traffic as counted by Android (what Android Studio draws). Default.
    #[default]
    AppTotal,
    /// Bytes of the requests traffic-police captured.
    Captured,
}

impl GraphSource {
    /// `[ui] graph`: `app` (all app traffic) or `requests` (the captured requests).
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "app" => Some(GraphSource::AppTotal),
            "requests" => Some(GraphSource::Captured),
            _ => None,
        }
    }

    /// What [`GraphSource::parse`] reads.
    pub fn name(self) -> &'static str {
        match self {
            GraphSource::AppTotal => "app",
            GraphSource::Captured => "requests",
        }
    }

    pub fn toggled(self) -> Self {
        match self {
            GraphSource::AppTotal => GraphSource::Captured,
            GraphSource::Captured => GraphSource::AppTotal,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            GraphSource::AppTotal => "all app traffic",
            GraphSource::Captured => "captured requests",
        }
    }
}

/// Bytes per second in `n` equal buckets.
#[derive(Debug, Clone, PartialEq)]
pub struct Buckets {
    pub rx: Vec<f64>,
    pub tx: Vec<f64>,
    pub bucket_ns: u64,
    /// The source actually used (whole-app data may be missing).
    pub source: GraphSource,
}

#[derive(Debug, Clone, Copy)]
struct AppInterval {
    from: Ts,
    to: Ts,
    rx: u64,
    tx: u64,
}

/// One way of an exchange between traffic-police and a socket of the app.
#[derive(Debug, Clone, Copy)]
struct Part {
    bytes: u64,
    /// Those that no sample had yet.
    missing: u64,
    /// The headers of its packets and of those that say it arrived, at most, that no sample had yet.
    headers: u64,
}

impl Part {
    /// Takes it out of what a sample counted. When the last of its bytes were there, it gives how
    /// much more there is of it on a device that counts small packets.
    ///
    /// Headers that were not there are looked for in the next samples: it may have gone on after
    /// this one, or after the moment that the counters are of. It may also be that there were
    /// fewer (what says that a packet arrived goes with the next one, if that is soon).
    fn leave(&mut self, counted: &mut u64) -> u64 {
        let taken = self.missing.saturating_add(self.headers).min(*counted);
        *counted -= taken;
        if taken < self.missing {
            self.missing -= taken;
            return 0;
        }
        self.headers -= taken - self.missing;
        self.missing = 0;
        let bytes = std::mem::take(&mut self.bytes);
        let more = |bytes: u64| bytes.div_ceil(SMALL).saturating_sub(1);
        (bytes / SEGMENT * more(SEGMENT) + more(bytes % SEGMENT)) * HEADERS
    }

    fn is_found(&self) -> bool {
        self.missing == 0 && self.headers == 0
    }
}

/// Such an exchange: received and sent by the app.
#[derive(Debug, Clone, Copy)]
struct Own {
    from: Ts,
    to: Ts,
    rx: Part,
    tx: Part,
}

impl Own {
    fn may_be_in(&self, from: Ts, to: Ts) -> bool {
        self.from < to.saturating_add(EARLY) && from < self.to.saturating_add(LATE)
    }

    fn is_found(&self) -> bool {
        self.rx.is_found() && self.tx.is_found()
    }
}

/// How the device counts big packets: how many samples told the one or the other, by what was left
/// of them.
#[derive(Debug, Clone, Copy, Default)]
struct Packets {
    as_one: u32,
    as_small_ones: u32,
}

impl Packets {
    /// What stays of a sample when `left` is left of it, and the exchanges that were taken out are
    /// `more` where small packets are counted. What is no more than two packets without content is
    /// not worth to be drawn.
    fn rest(&mut self, left: u64, more: u64) -> u64 {
        const NOTHING: u64 = 2 * HEADERS;
        // (packets are not all full, so it is about that much)
        let about = more / 10;
        if more >= 2 * NOTHING {
            if left < more - about {
                self.as_one = self.as_one.saturating_add(1);
            } else if left <= more + about + NOTHING {
                self.as_small_ones = self.as_small_ones.saturating_add(1);
            } // else the app had traffic of its own then, and it can be either
        }
        let (left, nothing) = if self.as_small_ones > self.as_one && left >= more - about {
            (left.saturating_sub(more), NOTHING + about)
        } else {
            (left, NOTHING)
        };
        if left <= nothing { 0 } else { left }
    }
}

#[derive(Debug, Clone)]
pub struct TrafficSeries {
    /// bin index (ts / BIN_NS) -> [rx, tx], from `fine_from` on
    captured: BTreeMap<u64, [u64; 2]>,
    /// bin index (ts / COARSE_BIN_NS) -> [rx, tx], before `fine_from`
    coarse: BTreeMap<u64, [u64; 2]>,
    fine_from: Ts,
    fine_limit: usize,
    app: Vec<AppInterval>,
    /// What the whole app has received and sent since its first sample.
    app_total: (u64, u64),
    last_sample: HashMap<SourceId, (Ts, u64, u64)>,
    /// What traffic-police moved over the app's sockets and no sample had yet, oldest first.
    own: VecDeque<Own>,
    /// When it last did.
    own_until: Option<Ts>,
    packets: Packets,
}

impl Default for TrafficSeries {
    fn default() -> Self {
        TrafficSeries::with_fine_limit(FINE_BINS)
    }
}

fn add_to(map: &mut BTreeMap<u64, [u64; 2]>, bin: u64, rx: u64, tx: u64) {
    let b = map.entry(bin).or_insert([0, 0]);
    b[0] = b[0].saturating_add(rx);
    b[1] = b[1].saturating_add(tx);
}

impl TrafficSeries {
    /// A series that keeps at most `fine_limit` 10 ms bins before merging the older half.
    pub fn with_fine_limit(fine_limit: usize) -> Self {
        TrafficSeries {
            captured: BTreeMap::new(),
            coarse: BTreeMap::new(),
            fine_from: 0,
            fine_limit: fine_limit.max(2),
            app: Vec::new(),
            app_total: (0, 0),
            last_sample: HashMap::new(),
            own: VecDeque::new(),
            own_until: None,
            packets: Packets::default(),
        }
    }

    pub fn add_captured(&mut self, at: Ts, rx: u64, tx: u64) {
        if rx == 0 && tx == 0 {
            return;
        }
        if at < self.fine_from {
            return add_to(&mut self.coarse, at / COARSE_BIN_NS, rx, tx);
        }
        add_to(&mut self.captured, at / BIN_NS, rx, tx);
        if self.captured.len() > self.fine_limit {
            self.coarsen();
        }
    }

    /// Merges the older half of the fine bins into coarse bins, cut on a coarse bin's edge.
    fn coarsen(&mut self) {
        let Some((&oldest, _)) = self.captured.first_key_value() else { return };
        let Some((&newest, _)) = self.captured.last_key_value() else { return };
        let middle = oldest + (newest - oldest) / 2;
        let cut = (middle * BIN_NS / COARSE_BIN_NS + 1) * COARSE_BIN_NS;
        let keep = self.captured.split_off(&(cut / BIN_NS));
        for (bin, [rx, tx]) in std::mem::replace(&mut self.captured, keep) {
            add_to(&mut self.coarse, bin * BIN_NS / COARSE_BIN_NS, rx, tx);
        }
        self.fine_from = self.fine_from.max(cut);
    }

    /// How many bins the captured series holds (fine, coarse).
    pub fn bins(&self) -> (usize, usize) {
        (self.captured.len(), self.coarse.len())
    }

    /// A cumulative whole-app sample. The first sample of a source is only a baseline.
    pub fn add_app_sample(&mut self, source: SourceId, at: Ts, since: Option<Ts>, rx: u64, tx: u64) {
        if let Some(&(prev_at, prev_rx, prev_tx)) = self.last_sample.get(&source)
            && at > prev_at
        {
            let from = since.filter(|s| *s >= prev_at && *s < at).unwrap_or(prev_at);
            let (rx, tx) = (rx.saturating_sub(prev_rx), tx.saturating_sub(prev_tx));
            let mut iv = AppInterval { from, to: at, rx, tx };
            self.leave_own(&mut iv);
            self.app_total = (self.app_total.0.saturating_add(iv.rx), self.app_total.1.saturating_add(iv.tx));
            if iv.rx > 0 || iv.tx > 0 {
                let pos = self.app.partition_point(|x| x.to <= iv.to);
                self.app.insert(pos, iv);
            }
        }
        self.last_sample.insert(source, (at, rx, tx));
    }

    /// Takes out of a new sample what is traffic-police's own.
    fn leave_own(&mut self, iv: &mut AppInterval) {
        if self.own_until.is_none_or(|t| t.saturating_add(LATE) <= iv.from) {
            self.own.clear();
            return;
        }
        let (mut rx, mut tx) = (0u64, 0u64);
        for own in self.own.iter_mut().filter(|o| o.may_be_in(iv.from, iv.to)) {
            rx = rx.saturating_add(own.rx.leave(&mut iv.rx));
            tx = tx.saturating_add(own.tx.leave(&mut iv.tx));
        }
        self.own.retain(|o| !o.is_found() && o.to.saturating_add(LATE) > iv.from);
        (iv.rx, iv.tx) = (self.packets.rest(iv.rx, rx), self.packets.rest(iv.tx, tx));
    }

    /// `rx` and `tx` bytes that the app received from traffic-police and sent to it between
    /// `since` and `at`, in so many messages. Its counters have them as the app's own, and they
    /// are taken out of its samples: of those that are here, and of the next ones.
    ///
    /// How much Android counted for them is not known to the byte, so it is done with some
    /// tolerance: nothing is left of an app that did nothing else, and next to traffic of its own
    /// some headers do not matter.
    pub fn add_own(&mut self, since: Ts, at: Ts, rx: u64, tx: u64, messages: u64) {
        let headers = messages.saturating_add(rx.saturating_add(tx) / SEGMENT).saturating_mul(HEADERS);
        let part = |bytes| Part { bytes, missing: bytes, headers };
        let mut own = Own { from: since.min(at), to: at, rx: part(rx), tx: part(tx) };
        self.own_until = self.own_until.max(Some(at));
        let first = self.app.partition_point(|iv| iv.to.saturating_add(EARLY) <= own.from);
        let first = first.max(self.app.len().saturating_sub(RECENT));
        for iv in &mut self.app[first..] {
            if !own.may_be_in(iv.from, iv.to) {
                continue;
            }
            let was = (iv.rx, iv.tx);
            let (rx, tx) = (own.rx.leave(&mut iv.rx), own.tx.leave(&mut iv.tx));
            (iv.rx, iv.tx) = (self.packets.rest(iv.rx, rx), self.packets.rest(iv.tx, tx));
            self.app_total.0 = self.app_total.0.saturating_sub(was.0 - iv.rx);
            self.app_total.1 = self.app_total.1.saturating_sub(was.1 - iv.tx);
            if own.is_found() {
                break;
            }
        }
        let recent = self.app.split_off(first);
        self.app.extend(recent.into_iter().filter(|iv| iv.rx > 0 || iv.tx > 0));
        if !own.is_found() {
            if self.own.len() == MAX_OWN {
                self.own.pop_front();
            }
            self.own.push_back(own);
        }
    }

    pub fn has_app_data(&self) -> bool {
        !self.last_sample.is_empty()
    }

    /// The bytes the whole app has received and sent while it was watched, as Android counts them,
    /// without traffic-police's own.
    pub fn app_total(&self) -> (u64, u64) {
        self.app_total
    }

    /// Rates over `[from, to)` in `n` buckets.
    pub fn buckets(&self, wanted: GraphSource, from: Ts, to: Ts, n: usize) -> Buckets {
        let n = n.max(1);
        let span = to.saturating_sub(from).max(n as u64);
        let bucket_ns = span.div_ceil(n as u64).max(1);
        let mut rx = vec![0.0; n];
        let mut tx = vec![0.0; n];
        let source =
            if wanted == GraphSource::AppTotal && !self.has_app_data() { GraphSource::Captured } else { wanted };
        match source {
            GraphSource::Captured => {
                // a coarse bin is spread over the buckets it covers, as a rate
                for (&bin, &[r, t]) in self.coarse.range(from / COARSE_BIN_NS..to.div_ceil(COARSE_BIN_NS)) {
                    let (lo, hi) = (bin * COARSE_BIN_NS, (bin + 1) * COARSE_BIN_NS);
                    let mut at = lo.max(from);
                    while at < hi.min(to) {
                        let i = (((at - from) / bucket_ns) as usize).min(n - 1);
                        let bucket_end = (from + (i as u64 + 1) * bucket_ns).min(hi).min(to).max(at + 1);
                        let frac = (bucket_end - at) as f64 / COARSE_BIN_NS as f64;
                        rx[i] += r as f64 * frac;
                        tx[i] += t as f64 * frac;
                        at = bucket_end;
                    }
                }
                for (&bin, &[r, t]) in self.captured.range(from / BIN_NS..to.div_ceil(BIN_NS)) {
                    let at = bin * BIN_NS;
                    if at < from || at >= to {
                        continue;
                    }
                    let i = (((at - from) / bucket_ns) as usize).min(n - 1);
                    rx[i] += r as f64;
                    tx[i] += t as f64;
                }
            }
            GraphSource::AppTotal => {
                let first = self.app.partition_point(|iv| iv.to <= from);
                for iv in &self.app[first..] {
                    if iv.from >= to {
                        continue;
                    }
                    let len = (iv.to - iv.from).max(1) as f64;
                    let lo = iv.from.max(from);
                    let hi = iv.to.min(to);
                    let mut t = lo;
                    while t < hi {
                        let i = (((t - from) / bucket_ns) as usize).min(n - 1);
                        let bucket_end = (from + (i as u64 + 1) * bucket_ns).min(hi);
                        let frac = (bucket_end - t) as f64 / len;
                        rx[i] += iv.rx as f64 * frac;
                        tx[i] += iv.tx as f64 * frac;
                        t = bucket_end;
                    }
                }
            }
        }
        let per_sec = NS_PER_SEC as f64 / bucket_ns as f64;
        for v in rx.iter_mut().chain(tx.iter_mut()) {
            *v *= per_sec;
        }
        Buckets { rx, tx, bucket_ns, source }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captured_bins_become_rates() {
        let mut s = TrafficSeries::default();
        s.add_captured(1_000_000_000, 1000, 10); // at 1.0 s
        s.add_captured(1_500_000_000, 1000, 0); // at 1.5 s
        let b = s.buckets(GraphSource::Captured, 0, 2 * NS_PER_SEC, 2);
        assert_eq!(b.source, GraphSource::Captured);
        assert_eq!(b.rx, vec![0.0, 2000.0]);
        assert_eq!(b.tx, vec![0.0, 10.0]);
    }

    #[test]
    fn app_samples_spread_only_over_their_tick() {
        let mut s = TrafficSeries::default();
        s.add_app_sample(0, NS_PER_SEC, None, 100, 0); // baseline
        // quiet for 9 s, then 1000 bytes within the last 500 ms tick
        s.add_app_sample(0, 10 * NS_PER_SEC, Some(9_500_000_000), 1100, 0);
        let b = s.buckets(GraphSource::AppTotal, 0, 10 * NS_PER_SEC, 20);
        assert_eq!(b.source, GraphSource::AppTotal);
        let total: f64 = b.rx.iter().map(|r| r * 0.5).sum();
        assert!((total - 1000.0).abs() < 1e-6);
        assert!(b.rx[..19].iter().all(|&r| r == 0.0));
        assert!((b.rx[19] - 2000.0).abs() < 1e-6);
    }

    /// Past the limit, older bins merge into 100 ms ones: no byte is lost, the newest stay fine,
    /// and a window over the old part still shows the traffic at 100 ms resolution.
    #[test]
    fn old_captured_bins_merge_into_coarse_ones() {
        let mut s = TrafficSeries::with_fine_limit(1000);
        // 30 s of traffic, 1 KB in every 10 ms bin
        for i in 0..3000u64 {
            s.add_captured(i * BIN_NS + 1, 1000, 1);
        }
        let (fine, coarse) = s.bins();
        assert!(fine <= 1000 && coarse > 0, "{fine} fine, {coarse} coarse");
        let all = s.buckets(GraphSource::Captured, 0, 30 * NS_PER_SEC, 30);
        let total: f64 = all.rx.iter().sum::<f64>() * all.bucket_ns as f64 / NS_PER_SEC as f64;
        assert!((total - 3_000_000.0).abs() < 1.0, "{total}");
        // a steady 100 KB/s everywhere, merged or not
        assert!(all.rx.iter().all(|r| (r - 100_000.0).abs() < 1.0), "{:?}", all.rx);
        let old = s.buckets(GraphSource::Captured, 0, NS_PER_SEC, 20);
        assert!(old.rx.iter().all(|r| (r - 100_000.0).abs() < 1.0), "{:?}", old.rx);
        // late bytes for the merged part go to its coarse bins
        s.add_captured(5 * BIN_NS, 1000, 0);
        assert_eq!(s.bins().0, fine);
    }

    /// What a session is told, in the order it comes: since when and until when (in ms), and how
    /// many bytes the app received and sent.
    #[derive(Debug, Clone, Copy)]
    enum Told {
        /// They were traffic-police's own, in so many messages.
        Own(u64, u64, u64, u64, u64),
        /// A sample had them.
        Counted(u64, u64, u64, u64),
    }
    use Told::{Counted, Own};

    /// What is then drawn of the app (bytes received and sent), its total, and how many samples
    /// have something.
    fn app_after(told: &[Told]) -> ((u64, u64), (u64, u64), usize) {
        const MS: u64 = 1_000_000;
        let mut s = TrafficSeries::default();
        let mut counters = (18_000_000, 1_200_000);
        s.add_app_sample(0, NS_PER_SEC, None, counters.0, counters.1);
        let mut until = 2 * NS_PER_SEC;
        for t in told {
            match *t {
                Own(since, at, rx, tx, messages) => {
                    s.add_own(NS_PER_SEC + since * MS, NS_PER_SEC + at * MS, rx, tx, messages)
                }
                Counted(since, at, rx, tx) => {
                    counters = (counters.0 + rx, counters.1 + tx);
                    until = until.max(NS_PER_SEC + at * MS);
                    s.add_app_sample(0, NS_PER_SEC + at * MS, Some(NS_PER_SEC + since * MS), counters.0, counters.1);
                }
            }
        }
        let b = s.buckets(GraphSource::AppTotal, NS_PER_SEC, until, 100);
        let sum = |v: &[f64]| (v.iter().sum::<f64>() * b.bucket_ns as f64 / NS_PER_SEC as f64).round() as u64;
        ((sum(&b.rx), sum(&b.tx)), s.app_total(), s.app.len())
    }

    const NOTHING: ((u64, u64), (u64, u64), usize) = ((0, 0), (0, 0), 0);

    /// An app that did nothing, whose Dart side was asked for new requests once a second. Until
    /// 0.5.3 that was drawn as a flat line of the app's. (The numbers are what devices counted.)
    #[test]
    fn reading_the_dart_side_is_not_the_apps_traffic() {
        // Android 12: the sample that begins before the question has it, now and then with a
        // packet more or less
        let android12 = [
            Own(1321, 1326, 157, 105, 2),
            Counted(1001, 1502, 261, 261),
            Own(2320, 2324, 157, 105, 2),
            Counted(2004, 2505, 261, 261),
            Own(3320, 3323, 158, 106, 2),
            Counted(3005, 3506, 262, 210),
            Own(4320, 4322, 158, 106, 2),
            Counted(4007, 4507, 262, 210),
            Own(5320, 5322, 158, 106, 2),
            Counted(5009, 5509, 314, 210),
            Own(6321, 6324, 158, 106, 2),
            Counted(6010, 6512, 210, 158),
        ];
        assert_eq!(app_after(&android12), NOTHING);
        // Android 16: a sample or two later, and once two in one
        let android16 = [
            Own(1339, 1343, 157, 105, 2),
            Counted(1502, 2003, 261, 209),
            Own(2339, 2341, 157, 105, 2),
            Counted(2503, 3004, 261, 209),
            Own(3340, 3342, 158, 106, 2),
            Own(4339, 4341, 158, 106, 2),
            Counted(4507, 5007, 524, 420),
            Own(5340, 5341, 158, 106, 2),
            Counted(6012, 6516, 262, 210),
        ];
        assert_eq!(app_after(&android16), NOTHING);
        // a sample ends in the middle of the exchange, and has come before its end is known
        let split = [
            Counted(500, 1002, 210, 52),
            Own(1000, 1004, 158, 106, 2),
            Counted(1002, 1504, 52, 158),
            Counted(1504, 2003, 262, 52),
            Own(2000, 2005, 158, 106, 2),
            Counted(2003, 2504, 0, 158),
        ];
        assert_eq!(app_after(&split), NOTHING);
        // the opening of the connection: a sample ends in the middle of it, and has as many bytes
        // as were sent in all, but not yet all the headers (2026-12-29)
        let opening = [
            Counted(0, 502, 916, 2017),
            Own(445, 512, 575, 1820, 14),
            Own(512, 519, 272, 195, 3),
            Own(512, 519, 0, 0, 1),
            Counted(502, 1005, 823, 942),
            Counted(1005, 1506, 208, 0),
            Own(1499, 1507, 156, 105, 2),
            Counted(1506, 2008, 52, 209),
        ];
        assert_eq!(app_after(&opening), NOTHING);
        // counters that are two seconds old, and the one of what was received older than the other:
        // the opening of the connection, with the first question, is in the third and fourth sample
        let late = [
            Own(260, 304, 577, 1822, 14),
            Own(304, 306, 274, 195, 3),
            Own(306, 306, 0, 0, 1),
            Own(1304, 1306, 157, 105, 2),
            Counted(1810, 2311, 0, 2961 + 209),
            Own(2305, 2307, 157, 105, 2),
            Counted(2311, 2812, 1587 + 261, 0),
            Counted(3313, 3815, 261, 209),
        ];
        assert_eq!(app_after(&late), NOTHING);
    }

    /// The same wherever a sample ends, also in the middle of an exchange, and with counters that are
    /// up to two seconds old. (One run in four showed the opening of the connection as the app's
    /// until 2026-12-29: 340 bytes received and 540 sent.)
    #[test]
    fn reading_the_dart_side_is_found_wherever_a_sample_ends() {
        // the opening of the connection with the first questions, then one a second (as on Android
        // 12): since when and until when, received and sent, and the messages
        let mut exchanges = vec![(445, 512, 575, 1820, 14), (512, 519, 272, 195, 3), (512, 519, 0, 0, 1)];
        for s in 1..12 {
            let at = s * 1000 + 499;
            exchanges.push(if s % 5 == 3 { (at, at + 5, 293, 197, 3) } else { (at, at + 4, 156, 105, 2) });
        }
        // the packets of a message: what it carries, one way, and that it arrived, the other way
        let mut packets = Vec::new();
        for &(since, until, rx, tx, messages) in &exchanges {
            let replies = messages / 2;
            for i in 0..messages {
                let at = since as f64 + (until - since) as f64 * (i + 1) as f64 / messages as f64;
                // (the last reply is the longest: it takes what is left)
                let part =
                    |bytes: u64, i: u64, n: u64| if i + 1 == n { bytes - bytes / n * (n - 1) } else { bytes / n };
                packets.push(if i % 2 == 1 {
                    (at, 52, 52 + part(tx, i / 2, replies))
                } else {
                    (at, 52 + part(rx, i / 2, messages - replies), 52 + if replies == 0 { tx } else { 0 })
                });
            }
        }
        let counted = |at: f64| packets.iter().filter(|p| p.0 <= at).fold((0, 0), |sum, p| (sum.0 + p.1, sum.1 + p.2));
        // when the counters that are given at `at` are of: kept for `system` ms by the system, and
        // then for `client` ms by the app
        let kept = |at: f64, ms: f64, phase: f64| if ms == 0.0 { at } else { ((at - phase) / ms).floor() * ms + phase };
        for (system, client) in [(0.0, 0.0), (1000.0, 0.0), (1000.0, 950.0), (1000.0, 1000.0)] {
            for phase in (0..500).step_by(if client == 0.0 { 1 } else { 7 }) {
                for shift in 0..if system == 0.0 { 1 } else { 40 } {
                    let of = |at: f64| kept(kept(at, client, 13.0 * shift as f64), system, 25.0 * shift as f64);
                    let (mut told, mut before, mut next) = (Vec::new(), counted(of(phase as f64)), 0);
                    for k in 1..30u64 {
                        let (since, at) = (phase + (k - 1) * 500, phase + k * 500);
                        while let Some(&(s, u, rx, tx, n)) = exchanges.get(next).filter(|e| e.1 <= at) {
                            told.push(Own(s, u, rx, tx, n));
                            next += 1;
                        }
                        let now = counted(of(at as f64));
                        if now != before {
                            told.push(Counted(since, at, now.0 - before.0, now.1 - before.1));
                        }
                        before = now;
                    }
                    let what = format!("samples from {phase} ms on, counters kept {system} and {client} ms ({shift})");
                    assert_eq!(app_after(&told), NOTHING, "{what}: {:?}", &told[..8]);
                }
            }
        }
    }

    /// A body is fetched as JSON, about 2.7 bytes for each of its own: the app did not send that.
    #[test]
    fn fetching_a_body_is_not_the_apps_traffic() {
        let body = |sent| {
            [
                Counted(5528, 6029, 1_490_805, 40_000),
                Own(6288, 6291, 158, 1508, 2),
                Own(6291, 6448, 150, 5_501_482, 2),
                Counted(6029, 6529, 587_043, sent),
            ]
        };
        // Android 16 counts packets of 64 KB, and Android 12 the same bytes as an Ethernet's
        const BIG: u64 = 5_507_724;
        const SMALL: u64 = 5_704_230;
        let ((rx, tx), total, _) = app_after(&body(BIG));
        assert_eq!((rx, tx), total);
        assert_eq!((rx / 10_000, tx.abs_diff(40_000) < 200), (207, true), "{tx}");
        assert_eq!(app_after(&body(SMALL)).0.1, 40_000);
        // what the app sent meanwhile stays, but for a header or two
        for (counted, much) in [(BIG, 3_000), (BIG, 30_000), (BIG, 900_000), (SMALL, 3_000), (SMALL, 900_000)] {
            let later = body(counted + much).map(|t| match t {
                Own(since, at, rx, tx, n) => Own(since + 9000, at + 9000, rx, tx, n),
                Counted(since, at, rx, tx) => Counted(since + 9000, at + 9000, rx, tx),
            });
            let sent = app_after(&[&body(counted)[..], &later].concat()).0.1;
            let off = if much < 10_000 && counted == SMALL { 3_100 } else { 400 };
            assert!(sent.abs_diff(80_000 + much) < off, "{counted} and {much}: {sent}");
        }
        // the last tenth of the body in the next sample
        let split = [
            Counted(5528, 6029, 1_490_805, 40_000),
            Counted(6029, 6430, 587_043, 1612 + 5_130_000),
            Own(6288, 6291, 158, 1508, 2),
            Own(6291, 6448, 150, 5_501_482, 2),
            Counted(6430, 6931, 52, 572_618),
        ];
        assert_eq!(app_after(&split).0.1, 40_000);

        // over a slow connection: said bit by bit, and the app was ahead of what had come here
        let slow = [
            Counted(1900, 2400, 300, 900_000),
            Counted(2400, 2900, 104, 500_000),
            Own(2000, 3000, 150, 400_000, 1),
            Counted(2900, 3400, 104, 101_200),
            Own(2000, 4000, 0, 600_000, 0),
            Own(2000, 4300, 0, 500_000, 1),
        ];
        assert_eq!(app_after(&slow), NOTHING);
    }

    /// Traffic of the app's own stays as it was counted, but for some headers.
    #[test]
    fn the_apps_traffic_stays_beside_what_is_not() {
        let mut busy = Vec::new();
        for s in 0..60u64 {
            busy.push(Own(s * 1000 + 300, s * 1000 + 304, 158, 106, 2));
            busy.push(Counted(s * 1000, s * 1000 + 500, 262 + 5000, 210 + 700));
            busy.push(Counted(s * 1000 + 500, s * 1000 + 1000, 150, 170));
        }
        let ((rx, tx), total, samples) = app_after(&busy);
        assert_eq!((rx, tx), total);
        assert_eq!((rx, tx, samples), (60 * 5150, 60 * 870, 120));
        // nothing is taken once the Dart side is not read any more
        let quit = [
            Own(300, 304, 158, 106, 2),
            Counted(0, 500, 262, 210),
            Counted(5000, 5500, 52, 52),
            Counted(5500, 6000, 262, 210),
        ];
        assert_eq!(app_after(&quit).1, (314, 262));
        // nor what never was in a sample
        let missing = [Own(300, 304, 900_000, 900_000, 2), Counted(5000, 5500, 9000, 9000)];
        assert_eq!(app_after(&missing).1, (9000, 9000));
        // whatever a file says
        let odd = [Own(900, 100, u64::MAX, u64::MAX, u64::MAX), Counted(500, 1000, 9000, 9000)];
        assert_eq!(app_after(&odd), NOTHING);
    }

    /// Without samples (a device that does not count) what waits for them does not pile up.
    #[test]
    fn own_traffic_without_samples_is_let_go() {
        let mut s = TrafficSeries::default();
        for i in 0..5000 {
            s.add_own(i * NS_PER_SEC, i * NS_PER_SEC + 1, 158, 106, 2);
        }
        assert_eq!(s.own.len(), MAX_OWN);
        assert!(!s.has_app_data());
    }

    #[test]
    fn missing_app_data_falls_back_to_captured() {
        let s = TrafficSeries::default();
        assert_eq!(s.buckets(GraphSource::AppTotal, 0, NS_PER_SEC, 4).source, GraphSource::Captured);
    }
}
