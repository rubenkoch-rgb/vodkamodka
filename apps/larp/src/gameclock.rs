//! Set the title's time of day (`LARP_GAME_CLOCK=HH:MM`, with `,freeze` to
//! hold it there), for daylight checks and measurements at a fixed hour.
//!
//! Only the weather thread writes title memory: [`tick`] runs right after the
//! title's dynamic weather update (`crate::rain`), on the verified 1.0.2.1
//! image whose weather globals `crate::rain` checked at install. The clock is
//! set once the title has kept a valid clock for a few seconds, so a save
//! that loads its own clock (`weather_clock_load`) is not overwritten
//! mid-load. With `freeze` it is put back whenever it moved on.

use std::sync::Mutex;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// How long the clock must read valid before it is set: past a save load.
const SETTLE: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Wanted {
    hour: i32,
    minute: i32,
    freeze: bool,
}

/// `HH:MM`, `HH`, either with `,freeze` or ` freeze`; `None` for anything else.
fn parse(text: &str) -> Option<Wanted> {
    let text = text.trim().to_ascii_lowercase();
    let (time, rest) = match text.split_once([',', ' ']) {
        Some((t, r)) => (t.trim(), r.trim()),
        None => (text.as_str(), ""),
    };
    let freeze = match rest {
        "" => false,
        "freeze" | "fest" | "hold" => true,
        _ => return None,
    };
    let (h, m) = time.split_once(':').unwrap_or((time, "0"));
    let hour: i32 = h.trim().parse().ok()?;
    let minute: i32 = m.trim().parse().ok()?;
    ((0..24).contains(&hour) && (0..60).contains(&minute)).then_some(Wanted { hour, minute, freeze })
}

fn wanted() -> Option<Wanted> {
    static W: OnceLock<Option<Wanted>> = OnceLock::new();
    *W.get_or_init(|| {
        let text = std::env::var("LARP_GAME_CLOCK").ok()?;
        let w = parse(&text);
        match w {
            Some(w) => tracing::info!(hour = w.hour, minute = w.minute, freeze = w.freeze, "game clock: will set the time of day"),
            None => tracing::warn!(%text, "game clock: LARP_GAME_CLOCK not understood (HH:MM or HH:MM,freeze)"),
        }
        w
    })
}

#[derive(Default)]
struct State {
    valid_since: Option<Instant>,
    applied: bool,
    /// The F10 time-of-day counter last seen; the first look only notes it, so a choice
    /// saved from an earlier session does not move the clock at start.
    menu_seen: Option<u32>,
}

static STATE: Mutex<State> = Mutex::new(State { valid_since: None, applied: false, menu_seen: None });

/// The title's clock: weekday, day, month, year, hour, minute, second, ms.
const HOUR: usize = 4 * 4;
const MINUTE: usize = 5 * 4;
const SECOND: usize = 6 * 4;
const MS: usize = 7 * 4;

/// # Safety
/// Only on the title's weather thread right after its dynamic update, with
/// `clock` the address of the title's clock in the verified image.
pub(crate) unsafe fn tick(clock: usize) {
    let read = |off: usize| unsafe { std::ptr::read_volatile((clock + off) as *const i32) };
    let (year, month, day, hour, minute, second) = (read(12), read(8), read(4), read(HOUR), read(MINUTE), read(SECOND));
    let valid = (1970..2600).contains(&year)
        && (0..12).contains(&month)
        && (1..=31).contains(&day)
        && (0..24).contains(&hour)
        && (0..60).contains(&minute)
        && (0..60).contains(&second);
    let mut s = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if !valid {
        s.valid_since = None;
        return;
    }
    let since = *s.valid_since.get_or_insert_with(Instant::now);
    if since.elapsed() < SETTLE {
        return;
    }
    let write = |off: usize, v: i32| unsafe { std::ptr::write_volatile((clock + off) as *mut i32, v) };
    let (menu_hour, asked) = larp_hle::settings::time_of_day();
    let seen = *s.menu_seen.get_or_insert(asked);
    if seen != asked {
        s.menu_seen = Some(asked);
        if let Some(h) = menu_hour {
            write(HOUR, i32::from(h));
            write(MINUTE, 0);
            write(SECOND, 0);
            write(MS, 0);
            tracing::info!(from = format!("{hour:02}:{minute:02}"), to = format!("{h:02}:00"), "game clock: time of day set from F10");
            return;
        }
    }
    let Some(w) = wanted() else { return };
    let off_by = ((hour * 60 + minute) - (w.hour * 60 + w.minute)).rem_euclid(24 * 60);
    let set = !s.applied || (w.freeze && off_by != 0);
    if set {
        write(HOUR, w.hour);
        write(MINUTE, w.minute);
        write(SECOND, 0);
        write(MS, 0);
        if !s.applied {
            tracing::info!(from = format!("{hour:02}:{minute:02}"), to = format!("{:02}:{:02}", w.hour, w.minute), freeze = w.freeze, "game clock: time of day set");
        }
        s.applied = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hours_minutes_and_freeze() {
        assert_eq!(parse("12:00"), Some(Wanted { hour: 12, minute: 0, freeze: false }));
        assert_eq!(parse(" 7:30,freeze "), Some(Wanted { hour: 7, minute: 30, freeze: true }));
        assert_eq!(parse("15 freeze"), Some(Wanted { hour: 15, minute: 0, freeze: true }));
        assert_eq!(parse("24:00"), None);
        assert_eq!(parse("12:60"), None);
        assert_eq!(parse("12:00,later"), None);
        assert_eq!(parse("noon"), None);
    }
}
