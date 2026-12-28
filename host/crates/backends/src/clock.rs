//! The device's clocks. Its log and a Flutter app's VM service give wall-clock times, and the
//! network timeline counts the device's boot clock. What is between the two changes when the
//! wall clock is set: by the network, or by someone who tests what happens then. The boot clock
//! begins again when the device is started again; a session goes on all the same
//! ([`SessionTime`]).

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::time::Instant;
use traffic_police_adb::{Adb, Device};
use traffic_police_core::Ts;
use traffic_police_core::event::moved;
use traffic_police_proto::msg::{Clock, MAX_DEVICE_TS};

/// A time this far from where the clock should be, in nanoseconds, says that it was set.
pub(crate) const JUMP: i128 = 2_000_000_000;
/// The clock was set when it moved by more than this (than measurements differ by), in
/// nanoseconds.
pub(crate) const MOVED: i128 = 500_000_000;

/// The device's clocks, read at one moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DeviceClock {
    /// Wall clock minus boot clock, in nanoseconds.
    pub offset: i128,
    /// The wall clock then.
    pub wall: i128,
}

/// Waits for the device's second to change, then the uptime and that second.
const TICK: &str = "a=$(date +%s); while [ \"$(date +%s)\" = \"$a\" ]; do :; done; cat /proc/uptime; date +%s";

impl DeviceClock {
    /// As a runtime's `hello` has them: read back to back, its wall clock in milliseconds.
    pub fn of(c: &Clock) -> DeviceClock {
        let wall = i128::from(c.wall_ms) * 1_000_000;
        DeviceClock { offset: wall - i128::from(c.ts), wall }
    }

    /// Asks the device. `/proc/uptime` has hundredths of a second, so half of one is added to
    /// center the error. Android 8's `date` has no `%N` (it prints a literal N): then the shell
    /// waits for the next second to begin and reads the uptime right away, which puts the wall
    /// clock on that second exactly (Android 8 lines were up to a second off on the timeline
    /// before; found on an API 26 emulator). That keeps a core busy for up to a second: with a
    /// `known` offset it is left out while the seconds agree with it.
    pub async fn read(adb: &Adb, device: &Device, known: Option<i128>) -> Result<DeviceClock, String> {
        let shell = |cmd: &'static str| async move {
            adb.shell(device.transport_id, cmd).await.map(|o| o.stdout_text()).map_err(|e| e.to_string())
        };
        let (clock, exact) = clock_from(&shell("cat /proc/uptime; date +%s%N").await?)?;
        match known {
            _ if exact => Ok(clock),
            Some(known) if (clock.offset - known).abs() < JUMP => Ok(DeviceClock { offset: known, ..clock }),
            _ => Ok(clock_from(&shell(TICK).await?)?.0),
        }
    }

    /// The boot clock then.
    pub fn boot(&self) -> i128 {
        self.wall - self.offset
    }

    /// The boot clock then, as a time of the device.
    pub fn ts(&self) -> Ts {
        self.boot().clamp(0, i128::from(MAX_DEVICE_TS)) as Ts
    }

    /// The clocks with a boot clock that is on the session's line ([`SessionTime`]).
    pub fn moved(self, by: i64) -> DeviceClock {
        DeviceClock { offset: self.offset - i128::from(by), ..self }
    }
}

/// A session's line of time, which the readers of its device share (the capture and the log's):
/// the boot clock of the device. When the device is started again (an emulator, mostly) that
/// clock begins again, and another device has another one. The session goes on, so the times that
/// come from then on are moved, to where the line would be by now. (Until 0.5.3 they were taken
/// as they came: new requests were drawn before the ones captured earlier, off the graph.)
#[derive(Debug, Clone, Default)]
pub struct SessionTime(Arc<Mutex<Option<Boot>>>);

/// The device's present boot.
#[derive(Debug)]
struct Boot {
    serial: String,
    /// The latest time its clock is known to have shown, and when that was.
    shown: (Ts, Instant),
    /// It was as much earlier than that, as an earlier traffic-police saw it.
    away: Duration,
    /// What its times are moved by.
    by: i64,
    /// It is the one in which an earlier traffic-police left the session.
    left: bool,
}

impl SessionTime {
    /// The line of a session that is gone on with. When it was left, `away` ago, the clock of
    /// this device had shown `ts`, and its times were moved by `by`.
    pub(crate) fn left(serial: &str, ts: Ts, by: i64, away: Duration) -> SessionTime {
        let boot = Boot { serial: serial.to_string(), shown: (ts, Instant::now()), away, by, left: true };
        SessionTime(Arc::new(Mutex::new(Some(boot))))
    }

    /// The device's boot clock shows `ts` now: what its times are moved by.
    pub(crate) fn shows(&self, serial: &str, ts: Ts) -> i64 {
        self.shows_at(Instant::now(), serial, ts)
    }

    fn shows_at(&self, at: Instant, serial: &str, ts: Ts) -> i64 {
        let mut boot = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let by = match boot.as_mut() {
            None => 0,
            // (two readers may bring what they read in the other order)
            Some(b) if b.serial == serial && i128::from(b.shown.0) - i128::from(ts) < JUMP => {
                if ts > b.shown.0 {
                    (b.shown, b.away) = ((ts, at), Duration::ZERO);
                }
                return b.by;
            }
            Some(b) => {
                let since = at - b.shown.1 + b.away;
                let line = i128::from(moved(b.shown.0, b.by)) + since.as_nanos() as i128;
                let by = i64::try_from(line - i128::from(ts)).unwrap_or(0);
                tracing::info!(serial, "the device was started again: its times are moved by {by} ns");
                by
            }
        };
        *boot = Some(Boot { serial: serial.to_string(), shown: (ts, at), away: Duration::ZERO, by, left: false });
        by
    }

    /// The device has not been started again since an earlier traffic-police left the session: a
    /// process that has a number from then is the one from then.
    pub(crate) fn same_boot(&self) -> bool {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).as_ref().is_some_and(|b| b.left)
    }

    /// The same boot's clock (its times are moved by `by`) has shown `ts` since.
    pub(crate) fn has_shown(&self, by: i64, ts: Ts) {
        let mut boot = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(b) = boot.as_mut().filter(|b| b.by == by && ts > b.shown.0) {
            (b.shown, b.away) = ((ts, Instant::now()), Duration::ZERO);
        }
    }
}

/// The clocks from `/proc/uptime` and a `date` line, and whether they are exact: a date without
/// nanoseconds (`1791639342N`) is not. A line of whole seconds (from [`TICK`]) is taken as the
/// second's start.
fn clock_from(text: &str) -> Result<(DeviceClock, bool), String> {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let uptime: f64 =
        lines.next().and_then(|l| l.split_whitespace().next()).and_then(|s| s.parse().ok()).ok_or("no /proc/uptime")?;
    let date = lines.next().unwrap_or_default();
    let (date, exact) = date.strip_suffix('N').map_or((date, true), |seconds| (seconds, false));
    let n: i128 = date.parse().map_err(|_| format!("no date: {date:?}"))?;
    let wall = if date.len() >= 18 { n } else { n * 1_000_000_000 };
    let boot = (uptime * 1e9) as i128 + 5_000_000;
    Ok((DeviceClock { offset: wall - boot, wall }, exact))
}

/// A device's wall-clock times on its boot clock, while its wall clock may be set.
#[derive(Debug, Clone)]
pub(crate) struct Timeline {
    /// Wall clock minus boot clock, in nanoseconds: before each change, and now (last).
    offsets: Vec<i128>,
    /// The boot clock at one moment (not this computer's clock, which need not agree with the
    /// device's).
    boot: i128,
    at: Instant,
}

impl Timeline {
    /// Offsets to remember: a time is looked at soon after it was, so only the last changes
    /// matter.
    const CHANGES: usize = 4;

    pub fn new(clock: &DeviceClock) -> Timeline {
        Timeline { offsets: vec![clock.offset], boot: clock.boot(), at: Instant::now() }
    }

    /// The device's boot clock now.
    pub fn now(&self) -> Ts {
        (self.boot + self.at.elapsed().as_nanos() as i128).clamp(0, i128::from(MAX_DEVICE_TS)) as Ts
    }

    /// Both clocks now.
    pub fn sample(&self) -> Clock {
        let ts = self.now();
        let wall = i128::from(ts) + self.offsets.last().copied().unwrap_or_default();
        Clock { ts, wall_ms: (wall / 1_000_000) as i64 }
    }

    /// The boot time of a wall-clock time. After the clock was set there are several: the latest
    /// that has been is the likely one.
    pub fn of(&self, wall: i128) -> Ts {
        let of = |offset: &i128| (wall - offset).clamp(0, i128::from(MAX_DEVICE_TS)) as Ts;
        let [before @ .., last] = &self.offsets[..] else { return 0 };
        if before.is_empty() {
            return of(last);
        }
        let now = self.now().saturating_add(JUMP as Ts / 2);
        self.offsets.iter().map(of).filter(|t| *t <= now).max().unwrap_or_else(|| of(last))
    }

    /// Whether `wall` is about what the device's wall clock shows now.
    pub fn is_near(&self, wall: i128) -> bool {
        let boot = wall - self.offsets.last().copied().unwrap_or_default();
        (boot - i128::from(self.now())).abs() < JUMP
    }

    /// The device's wall clock is `wall` now. False when that is not where it should be: it was
    /// set, or this computer slept. Then the clocks are to be read again.
    pub fn agrees(&mut self, wall: i128) -> bool {
        let near = self.is_near(wall);
        if near {
            let boot = wall - self.offsets.last().copied().unwrap_or_default();
            (self.boot, self.at) = (boot, Instant::now());
        }
        near
    }

    /// The clocks read again; true when the wall clock was set.
    pub fn reset(&mut self, clock: &DeviceClock) -> bool {
        (self.boot, self.at) = (clock.boot(), Instant::now());
        let moved = self.offsets.last().is_none_or(|last| (clock.offset - last).abs() > MOVED);
        if moved {
            self.offsets.push(clock.offset);
            if self.offsets.len() > Self::CHANGES {
                self.offsets.remove(0);
            }
        }
        moved
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: i128 = 1_000_000_000;

    #[test]
    fn clocks_with_nanoseconds_whole_seconds_and_none() {
        let (c, exact) = clock_from("8283.09 18565.22\n1790000000123456789\n").unwrap();
        assert!(exact);
        assert_eq!(c.offset, 1_790_000_000_123_456_789 - 8_283_095_000_000);
        assert_eq!((c.wall, c.boot()), (1_790_000_000_123_456_789, 8_283_095_000_000));
        // Android 8: no %N, so the tick-over command is needed
        let (c, exact) = clock_from("1197.99 4771.40\n1791639342N\n").unwrap();
        assert_eq!((c.offset, exact), (1_791_639_342 * S - 1_197_995_000_000, false));
        // the tick-over command's answer: the uptime at the start of second 1791639343
        let (c, exact) = clock_from("1198.40 4771.80\n1791639343\n").unwrap();
        assert!(exact);
        assert_eq!(c.offset, 1_791_639_343 * S - 1_198_405_000_000);
        assert!(clock_from("").is_err());
    }

    #[test]
    fn a_session_goes_on_when_its_device_is_started_again() {
        const S: u64 = 1_000_000_000;
        let began = Instant::now();
        let at = |s: u64| began + std::time::Duration::from_secs(s);
        let time = SessionTime::default();
        assert_eq!(time.shows_at(at(0), "a", 7_200 * S), 0, "the first boot's times are the line");
        assert_eq!(time.shows_at(at(100), "a", 7_300 * S), 0);
        // the log's reader brings an earlier reading a moment later
        assert_eq!(time.shows_at(at(100), "a", 7_299 * S), 0);
        // started again: 20 s after the boot it is 40 s later than when its clock was read last
        let by = time.shows_at(at(140), "a", 20 * S);
        assert_eq!(moved(20 * S, by), 7_340 * S);
        // the other reader comes to the same
        assert_eq!(time.shows_at(at(150), "a", 30 * S), by);
        // what was still on its way from the boot before says nothing of this one
        time.has_shown(0, 7_301 * S);
        assert_eq!(time.shows_at(at(155), "a", 35 * S), by);
        // once more, before the clock is as far as it was: from where the line is now
        let again = time.shows_at(at(215), "a", 12 * S);
        assert_eq!(moved(12 * S, again), 7_415 * S);
        // another device, which has been on for longer: its times are moved back
        let other = time.shows_at(at(220), "b", 90_000 * S);
        assert_eq!((moved(90_000 * S, other), other < 0), (7_420 * S, true));
        // what it recorded before it was there may be from before the session's line began
        assert_eq!(moved(S, other), 0);
    }

    #[test]
    fn times_from_before_and_after_the_clock_was_set() {
        let clock = |wall: i128, boot: i128| DeviceClock { offset: wall - boot, wall };
        let mut t = Timeline::new(&clock(1_000_000 * S, 500 * S));
        assert!((500 * S as u64..501 * S as u64).contains(&t.now()));
        assert_eq!(t.of(999_990 * S), 490 * S as u64);
        // a time that has not been is not second-guessed while there is one offset
        assert_eq!(t.of(1_000_100 * S), 600 * S as u64);
        assert!(t.agrees(1_000_001 * S), "a second's difference is the way there");
        assert!((501 * S as u64..502 * S as u64).contains(&t.now()), "taken as the time now");
        // an hour back, at boot second 501
        assert!(!t.agrees(996_402 * S));
        assert!(t.reset(&clock(996_402 * S, 502 * S)));
        assert_eq!(t.of(996_402 * S), 502 * S as u64, "after it");
        assert_eq!(t.of(1_000_000 * S), 500 * S as u64, "before it");
        // read again without a change
        assert!(!t.reset(&clock(996_403 * S, 503 * S + 9_000_000)));
        // a day forward
        assert!(t.reset(&clock(1_086_400 * S, 504 * S)));
        assert_eq!(t.of(1_086_399 * S), 503 * S as u64, "after it");
        assert_eq!(t.of(996_402 * S), 502 * S as u64, "before it");
        for i in 0..10 {
            t.reset(&clock((2_000_000 + i * 1_000) * S, 505 * S));
        }
        assert_eq!(t.offsets.len(), Timeline::CHANGES);
    }
}
