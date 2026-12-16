//! `LARP_FRAME_MARKS=<file>` (measurement only; nothing otherwise): the
//! submit path's places and stages ([`crate::submitzones`]) and the
//! title's task-graph join (larp-hle `joinwake`) as timestamps in a ring
//! of fixed size, written once for a window of frames: what each thread
//! spends of each frame in each place, the present's thread and the
//! join's thread apart.
//!
//! `LARP_FRAME_MARKS_AFTER_S` (default 240) is how long after the first
//! mark the window starts, `LARP_FRAME_MARKS_FRAMES` (default 300) how many
//! presents it covers. Then `<file>` gets one line per mark (ns since the
//! first, thread, mark) and `<file>.summary.txt` the time in each place by
//! frame (mean, p50, p95 in ms), thread by thread.
//!
//! A mark is two relaxed atomic stores in a slot taken with one
//! `fetch_add`: no lock, no allocation after the ring is made.

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::time::Instant;

/// The ring's slots: 32 MiB.
const CAPACITY: usize = 1 << 21;

/// Codes below `PLACE_BASE + 64` are the submit path's places
/// (`submitzones::Place as u16 + PLACE_BASE`).
pub(crate) const SUBMISSION: u16 = 1;
pub(crate) const PLACE_BASE: u16 = 16;
/// The title's task-graph join on its main thread.
pub const JOIN: u16 = 100;

const BEGIN: u64 = 1;
const END: u64 = 2;
const STAGE: u64 = 3;

const UNREAD: u8 = 0;
const OFF: u8 = 1;
const WAITING: u8 = 2;
const RECORDING: u8 = 3;
const DONE: u8 = 4;

static STATE: AtomicU8 = AtomicU8::new(UNREAD);
static NEXT: AtomicUsize = AtomicUsize::new(0);
static PRESENTS: AtomicUsize = AtomicUsize::new(0);

struct Setup {
    file: std::path::PathBuf,
    after_s: f64,
    frames: usize,
    since: Instant,
    ring: Box<[[AtomicU64; 2]]>,
}

static SETUP: OnceLock<Option<Setup>> = OnceLock::new();

fn setup() -> Option<&'static Setup> {
    SETUP
        .get_or_init(|| {
            let file = std::env::var_os("LARP_FRAME_MARKS").filter(|v| !v.is_empty())?;
            let num = |key: &str, default: f64| {
                std::env::var(key)
                    .ok()
                    .and_then(|v| v.trim().parse::<f64>().ok())
                    .filter(|v| *v >= 0.0)
                    .unwrap_or(default)
            };
            let after_s = num("LARP_FRAME_MARKS_AFTER_S", 240.0);
            let frames = (num("LARP_FRAME_MARKS_FRAMES", 300.0) as usize).clamp(2, 100_000);
            tracing::info!(
                file = %std::path::Path::new(&file).display(),
                after_s,
                frames,
                "frame marks (LARP_FRAME_MARKS): on; the window starts after_s after the first mark"
            );
            Some(Setup {
                file: file.into(),
                after_s,
                frames,
                since: Instant::now(),
                ring: (0..CAPACITY)
                    .map(|_| [AtomicU64::new(0), AtomicU64::new(0)])
                    .collect(),
            })
        })
        .as_ref()
}

/// Whether marks are taken now (cheap when off: one relaxed load).
#[inline]
pub fn recording() -> bool {
    match STATE.load(Relaxed) {
        RECORDING => true,
        OFF | DONE => false,
        _ => armed(),
    }
}

#[cold]
fn armed() -> bool {
    let Some(s) = setup() else {
        STATE.store(OFF, Relaxed);
        return false;
    };
    if s.since.elapsed().as_secs_f64() < s.after_s {
        let _ = STATE.compare_exchange(UNREAD, WAITING, Relaxed, Relaxed);
        return false;
    }
    STATE
        .compare_exchange(WAITING, RECORDING, Relaxed, Relaxed)
        .is_ok()
        || STATE
            .compare_exchange(UNREAD, RECORDING, Relaxed, Relaxed)
            .is_ok()
        || STATE.load(Relaxed) == RECORDING
}

fn tid() -> u32 {
    thread_local!(static TID: Cell<u32> = const { Cell::new(0) });
    TID.with(|t| {
        if t.get() == 0 {
            // SAFETY: a plain query.
            t.set(unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() });
        }
        t.get()
    })
}

fn put(code: u16, kind: u64) {
    if !recording() {
        return;
    }
    let Some(s) = setup() else { return };
    let at = s.since.elapsed().as_nanos() as u64;
    let i = NEXT.fetch_add(1, Relaxed);
    if i >= CAPACITY {
        finish();
        return;
    }
    s.ring[i][1].store(
        u64::from(tid()) << 32 | u64::from(code) << 4 | kind,
        Relaxed,
    );
    s.ring[i][0].store(at.max(1), Relaxed);
}

/// `code` begins on this thread.
pub fn begin(code: u16) {
    put(code, BEGIN);
}

/// `code` ends on this thread.
pub fn end(code: u16) {
    put(code, END);
}

/// The submission on this thread goes on in stage `code`.
pub(crate) fn stage(code: u16) {
    put(code, STAGE);
}

/// A present begins: counts the window's frames.
pub(crate) fn present_begins(code: u16) {
    if !recording() {
        return;
    }
    begin(code);
    let Some(s) = setup() else { return };
    if PRESENTS.fetch_add(1, Relaxed) + 1 > s.frames {
        finish();
    }
}

fn finish() {
    if STATE.swap(DONE, Relaxed) == DONE {
        return;
    }
    let _ = std::thread::Builder::new().name("larp-frame-marks".into()).spawn(|| {
        // Marks taken before the swap finish their two stores.
        std::thread::sleep(std::time::Duration::from_millis(200));
        let Some(s) = setup() else { return };
        let n = NEXT.load(Relaxed).min(CAPACITY);
        let marks: Vec<Mark> = (0..n)
            .filter_map(|i| {
                let at = s.ring[i][0].load(Relaxed);
                let w = s.ring[i][1].load(Relaxed);
                (at != 0).then(|| Mark { at, tid: (w >> 32) as u32, code: (w >> 4 & 0xffff) as u16, kind: w & 0xf })
            })
            .collect();
        match write(&s.file, &marks) {
            Ok(frames) => tracing::info!(
                marks = marks.len(),
                frames,
                file = %s.file.display(),
                "frame marks (LARP_FRAME_MARKS): written, with .summary.txt"
            ),
            Err(e) => tracing::warn!(file = %s.file.display(), "frame marks (LARP_FRAME_MARKS): not written ({e})"),
        }
    });
}

#[derive(Clone, Copy, Debug)]
struct Mark {
    at: u64,
    tid: u32,
    code: u16,
    kind: u64,
}

fn name(code: u16) -> String {
    match code {
        SUBMISSION => "submit".to_owned(),
        JOIN => "title: task-graph join".to_owned(),
        c if c >= PLACE_BASE && c < PLACE_BASE + 64 => {
            crate::submitzones::short(c - PLACE_BASE).to_owned()
        }
        c => format!("code {c}"),
    }
}

fn write(file: &std::path::Path, marks: &[Mark]) -> std::io::Result<usize> {
    use std::io::Write as _;
    let mut out = std::io::BufWriter::new(std::fs::File::create(file)?);
    writeln!(out, "ns,tid,kind,mark")?;
    for m in marks {
        let kind = ["?", "begin", "end", "stage"][m.kind.min(3) as usize];
        writeln!(out, "{},{},{},{}", m.at, m.tid, kind, name(m.code))?;
    }
    out.flush()?;
    let (frames, text) = summary(marks);
    let mut sum = file.as_os_str().to_owned();
    sum.push(".summary.txt");
    std::fs::write(std::path::PathBuf::from(sum), text)?;
    Ok(frames)
}

/// The time of each thread in each place, by frame: a frame runs from one
/// present's begin on the present's thread to the next. A thread's time
/// goes to its innermost open place (a submission's to its stage); a
/// thread with nothing open has none counted.
fn summary(marks: &[Mark]) -> (usize, String) {
    let present = PLACE_BASE + crate::submitzones::PRESENT;
    let mut sorted = marks.to_vec();
    sorted.sort_by_key(|m| m.at);
    let starts: Vec<(u64, u32)> = sorted
        .iter()
        .filter(|m| m.code == present && m.kind == BEGIN)
        .map(|m| (m.at, m.tid))
        .collect();
    if starts.len() < 2 {
        return (0, "fewer than two presents in the window\n".to_owned());
    }
    let present_tid = starts[0].1;
    let join_tid = sorted.iter().find(|m| m.code == JOIN).map(|m| m.tid);
    let frames = starts.len() - 1;
    // Per thread: the open places (code, stage), the last mark's time.
    let mut open: HashMap<u32, (Vec<(u16, u16)>, u64)> = HashMap::new();
    // (thread role, label) -> ns per frame.
    let mut per: HashMap<(String, String), Vec<u64>> = HashMap::new();
    let role = |tid: u32| {
        if tid == present_tid {
            "the present's thread".to_owned()
        } else if Some(tid) == join_tid {
            "the join's thread (title main)".to_owned()
        } else {
            "other threads (summed)".to_owned()
        }
    };
    let mut frame = 0usize;
    for m in &sorted {
        while frame + 1 < starts.len() && m.at >= starts[frame + 1].0 {
            frame += 1;
        }
        let in_window = m.at >= starts[0].0 && frame < frames;
        let entry = open.entry(m.tid).or_insert((Vec::new(), m.at));
        if in_window {
            if let Some(&(code, stage)) = entry.0.last() {
                let label = if stage != 0 {
                    format!("{} / {}", name(code), name(stage))
                } else {
                    name(code)
                };
                let v = per
                    .entry((role(m.tid), label))
                    .or_insert_with(|| vec![0; frames]);
                v[frame] += m.at.saturating_sub(entry.1);
            }
        }
        entry.1 = m.at;
        match m.kind {
            BEGIN => entry.0.push((m.code, 0)),
            END => {
                if let Some(p) = entry.0.iter().rposition(|&(c, _)| c == m.code) {
                    entry.0.truncate(p);
                }
            }
            STAGE => {
                if let Some(top) = entry.0.iter_mut().rev().find(|(c, _)| *c == SUBMISSION) {
                    top.1 = m.code;
                }
            }
            _ => {}
        }
    }
    let lengths: Vec<u64> = starts.windows(2).map(|w| w[1].0 - w[0].0).collect();
    let stats = |v: &[u64]| {
        let mut s = v.to_vec();
        s.sort_unstable();
        let mean = s.iter().sum::<u64>() as f64 / s.len() as f64 / 1e6;
        (
            mean,
            s[s.len() / 2] as f64 / 1e6,
            s[(s.len() * 95 / 100).min(s.len() - 1)] as f64 / 1e6,
        )
    };
    let mut text = String::new();
    let (m, p50, p95) = stats(&lengths);
    text += &format!("{frames} frames; frame time mean {m:.2} ms, p50 {p50:.2}, p95 {p95:.2}\n");
    text += "ms per frame by thread and place (mean / p50 / p95); time outside any place is not counted\n";
    let mut rows: Vec<_> = per.into_iter().collect();
    rows.sort_by(|a, b| {
        a.0.0
            .cmp(&b.0.0)
            .then(stats(&b.1).0.total_cmp(&stats(&a.1).0))
    });
    let mut last = String::new();
    for ((who, label), v) in rows {
        if who != last {
            text += &format!("\n{who}\n");
            last = who.clone();
        }
        let (m, p50, p95) = stats(&v);
        if m >= 0.005 {
            text += &format!("  {m:7.3} {p50:7.3} {p95:7.3}  {label}\n");
        }
    }
    (frames, text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(at: u64, tid: u32, code: u16, kind: u64) -> Mark {
        Mark {
            at,
            tid,
            code,
            kind,
        }
    }

    #[test]
    fn summary_splits_frames_threads_and_stages() {
        let present = PLACE_BASE + crate::submitzones::PRESENT;
        let steps = PLACE_BASE + 6;
        let marks = vec![
            mk(1_000_000, 1, present, BEGIN),
            mk(1_500_000, 1, present, END),
            mk(2_000_000, 2, JOIN, BEGIN),
            mk(5_000_000, 2, JOIN, END),
            mk(6_000_000, 1, SUBMISSION, BEGIN),
            mk(7_000_000, 1, steps, STAGE),
            mk(9_000_000, 1, SUBMISSION, END),
            mk(11_000_000, 1, present, BEGIN),
            mk(11_200_000, 1, present, END),
            mk(21_000_000, 1, present, BEGIN),
        ];
        let (frames, text) = summary(&marks);
        assert_eq!(frames, 2);
        assert!(text.contains("frame time mean 10.00"), "{text}");
        // Join: 3 ms in frame 0, 0 in frame 1: mean 1.5.
        assert!(
            text.contains("  1.500   3.000   3.000  title: task-graph join"),
            "{text}"
        );
        // The submission's 1 ms before its first stage, then 2 ms in steps.
        assert!(
            text.contains("  1.000   2.000   2.000  submit / steps"),
            "{text}"
        );
        assert!(text.contains("  0.500   1.000   1.000  submit\n"), "{text}");
    }

    #[test]
    fn place_names_line_up_with_places() {
        use crate::submitzones::{Place, short};
        assert_eq!(short(Place::Lock as u16), "lock");
        assert_eq!(
            short(Place::Steps as u16),
            "steps (copies, refreshes, fills)"
        );
        assert_eq!(short(Place::Execute as u16), "execute and signal");
        assert_eq!(
            short(Place::Queue as u16),
            "the title's ExecuteCommandLists"
        );
        assert_eq!(short(crate::submitzones::PRESENT), "the title's present");
        assert_eq!(short(Place::FrameWait as u16), "frame event wait");
    }
}
