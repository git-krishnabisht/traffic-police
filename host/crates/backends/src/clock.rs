//! The device's clocks. Its log and a Flutter app's VM service give wall-clock times, and the
//! network timeline counts the device's boot clock. What is between the two changes when the
//! wall clock is set: by the network, or by someone who tests what happens then.

use tokio::time::Instant;
use traffic_police_adb::{Adb, Device};
use traffic_police_core::Ts;
use traffic_police_proto::msg::MAX_DEVICE_TS;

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
#[derive(Debug)]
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

    /// The device's wall clock is `wall` now. False when that is not where it should be: it was
    /// set, or this computer slept. Then the clocks are to be read again.
    pub fn agrees(&mut self, wall: i128) -> bool {
        let boot = wall - self.offsets.last().copied().unwrap_or_default();
        if (boot - i128::from(self.now())).abs() >= JUMP {
            return false;
        }
        (self.boot, self.at) = (boot, Instant::now());
        true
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
