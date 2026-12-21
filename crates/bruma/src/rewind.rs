//! Rewind: a few seconds of the screen kept in memory, so a capture can reach
//! back to something that has already disappeared.
//!
//! A background thread samples the screen twice a second. An unchanged screen
//! costs one frame, however long it stays unchanged. Frames never leave
//! memory and are dropped as soon as they are older than the window.
//!
//! The recorder is meant not to be noticed. It runs below normal priority on
//! one core; it compares the screen with the newest frame before converting
//! anything; when neither the screen nor the user has moved for a while it
//! samples four times less often; and while a game or a film fills the screen,
//! or the machine is locked, it does nothing at all.
//!
//! It reads the screen through Desktop Duplication where that is to be had,
//! which tells it for a tenth of a millisecond that nothing has changed, and
//! hands over a changed screen in three. Because it already holds the screen,
//! it is also who a capture asks for the present moment ([`Rewind::shot`]).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use bruma_core::Image;
use bruma_core::clip::{Area, Clip, Tape};
use bruma_core::session::Frame;

use crate::platform::{Attention, Duplicator, Grabber, Raw};
use crate::{note, platform};

const INTERVAL: Duration = Duration::from_millis(500);
/// How often the recorder wakes to see whether a sample is due.
const TICK: Duration = Duration::from_millis(100);
/// How often it looks while keeping the screen for GIFs: thirty times a
/// second.
const FAST_TICK: Duration = Duration::from_millis(33);
/// Upper bound on memory held for GIFs. Only a screen that changes all over,
/// all the time (a video, full screen) comes near it; it then keeps fewer
/// seconds.
const TAPE_BUDGET: usize = 320 * 1024 * 1024;

/// How often the recorder asks how the machine is powered.
const POWER_EVERY: Duration = Duration::from_secs(5);

/// The GIF tape's beat: thirty a second on mains power, fifteen on battery
/// (waking the processor thirty times a second costs battery), ten with the
/// battery saver on, when the tape is not kept at all.
fn beat_for(power: platform::Power) -> Duration {
    match power {
        platform::Power::Mains => FAST_TICK,
        platform::Power::Battery => FAST_TICK * 2,
        platform::Power::Saving => TICK,
    }
}

/// The memory the GIF tape and the rewind frames may hold, for a desktop of
/// `pixels`, a window of `window` and a machine with `memory` bytes: as set
/// for a 1080p screen, grown with the screen (four times the pixels at 4K)
/// so that the seconds asked for are kept, but never more than a sixteenth
/// of the machine's memory, nor than a fixed ceiling.
fn budgets(pixels: usize, window: Duration, memory: u64) -> (usize, usize) {
    const MB: usize = 1024 * 1024;
    let cap = ((memory / 16) as usize).max(64 * MB);
    let scale = pixels as f64 / (1920.0 * 1080.0);
    let upper = (640 * MB).min(cap);
    let tape = ((TAPE_BUDGET as f64 * scale) as usize).clamp((128 * MB).min(upper), upper);
    // Two frames a second, four bytes a pixel, and two to spare.
    let wanted = (window.as_secs_f64() * 2.0 + 2.0) as usize * pixels * 4;
    let upper = (512 * MB).min(cap);
    let stills = wanted.clamp(BUDGET_BYTES.min(upper), upper);
    (tape, stills)
}

/// [`budgets`] for this machine.
fn budgets_here(pixels: usize, window: Duration) -> (usize, usize) {
    static MEMORY: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    budgets(
        pixels,
        window,
        *MEMORY.get_or_init(platform::installed_memory),
    )
}
/// A screen that has not changed and a user who has touched nothing for this
/// long are sampled at the quiet pace.
const QUIET_AFTER: Duration = Duration::from_secs(2);
const QUIET_INTERVAL: Duration = Duration::from_secs(2);
/// Sampling waits this long after an overlay closes, so the overlay itself is
/// never recorded.
const SETTLE: Duration = Duration::from_millis(400);
/// Upper bound on memory held by recorded frames.
const BUDGET_BYTES: usize = 192 * 1024 * 1024;
/// How long a capture waits for the recorder before reading the screen itself.
const ANSWER_WITHIN: Duration = Duration::from_millis(80);
/// How long a capture waits for the recorder while something fills the
/// screen: setting duplication up was seen to take up to half a second.
const ANSWER_OVER_A_GAME: Duration = Duration::from_millis(1500);
/// A desktop that declined duplication is asked again after this long.
const ASK_AGAIN: Duration = Duration::from_secs(30);

/// The screen as it is now, handed to a capture by the recorder.
pub struct Shot {
    pub image: Arc<Image>,
    /// Desktop coordinates of the image's top-left pixel.
    pub origin: (i32, i32),
}

/// A capture asking for the present moment; the answer goes back through it.
type Request = mpsc::Sender<Option<Shot>>;

struct Recorded {
    image: Arc<Image>,
    origin: (i32, i32),
    /// The last time the screen looked like this.
    last_seen: Instant,
}

struct Shared {
    frames: Mutex<VecDeque<Recorded>>,
    paused: AtomicBool,
    stopped: AtomicBool,
    resume_at: Mutex<Instant>,
    window: Duration,
    /// The screen for GIFs, and the desktop position of its top-left pixel.
    tape: Mutex<Option<(Tape, (i32, i32))>>,
    /// The tape's clock counts milliseconds from here.
    epoch: Instant,
    /// How much the tape keeps; zero for no tape.
    clip: Duration,
    /// When recording stopped for the overlay on screen: where a GIF ends.
    paused_at: Mutex<Option<Instant>>,
    /// Wakes the recorder: for a capture, when the overlay closes, to stop.
    alarm: platform::Alarm,
}

/// How long to wait between two samples. Things appear and vanish because
/// somebody did something, so input brings the full pace back at once.
/// Whether the recorder rests (records nothing, holds nothing) for what has
/// the user's attention: a locked or sleeping screen, or a game or a film
/// filling it unless recording over them was asked for.
fn resting_now(attention: Attention, in_fullscreen: bool) -> bool {
    match attention {
        Attention::Desktop => false,
        Attention::FullScreen => !in_fullscreen,
        Attention::Away => true,
    }
}

/// When the recorder must next wake by itself (a capture, the overlay
/// closing and stopping all wake it at once): never while `paused`; when
/// recording may start again after an overlay, at `resume_at`; on the `beat`
/// while `steady`, keeping the screen for GIFs; twice a second when `slow`
/// (resting under a game or a locked screen, or on battery saver);
/// otherwise often enough to notice the user is back.
fn wake_at(
    now: Instant,
    paused: bool,
    resume_at: Instant,
    steady: bool,
    beat: Instant,
    slow: bool,
) -> Option<Instant> {
    if paused {
        None
    } else if now < resume_at {
        Some(resume_at)
    } else if steady {
        Some(beat)
    } else if slow {
        Some(now + INTERVAL)
    } else {
        Some(now + TICK)
    }
}

fn pace(unchanged_for: Duration, idle_for: Duration, window: Duration) -> Duration {
    if unchanged_for >= QUIET_AFTER && idle_for >= QUIET_AFTER {
        QUIET_INTERVAL.min(window / 2).max(INTERVAL)
    } else {
        INTERVAL
    }
}

pub struct Rewind {
    shared: Arc<Shared>,
    requests: mpsc::Sender<Request>,
    thread: thread::JoinHandle<()>,
}

/// A change smaller than this many pixels (a blinking caret, a ticking
/// digit) is recorded but does not stop the quiet pace.
const TINY: usize = 1000;

/// Whether what changed (`None`: not known) counts as the screen changing,
/// for the pace of sampling.
fn counts_as_change(areas: Option<&[Area]>) -> bool {
    areas.is_none_or(|areas| areas.iter().map(|a| a.w * a.h).sum::<usize>() >= TINY)
}

/// Adds a frame known to differ from the newest, and drops the frames that
/// are now too old or over the budget; returns those.
fn add_new(
    frames: &mut VecDeque<Recorded>,
    image: Image,
    origin: (i32, i32),
    now: Instant,
    window: Duration,
) -> Vec<Recorded> {
    frames.push_back(Recorded {
        image: Arc::new(image),
        origin,
        last_seen: now,
    });
    prune(frames, now, window)
}

/// The memory of a dropped frame nothing else holds, for the next frame.
fn spare_from(dropped: Vec<Recorded>) -> Option<Vec<u8>> {
    dropped
        .into_iter()
        .find_map(|r| Arc::try_unwrap(r.image).ok().map(|image| image.rgba))
}

/// (Tests file samples through this.)
#[cfg(test)]
/// Adds a sample: an unchanged screen refreshes the newest frame instead of
/// adding one; frames older than `window` or over the memory budget are dropped.
fn record(
    frames: &mut VecDeque<Recorded>,
    image: Image,
    origin: (i32, i32),
    now: Instant,
    window: Duration,
) {
    match frames.back_mut() {
        Some(last) if last.origin == origin && *last.image == image => last.last_seen = now,
        _ => frames.push_back(Recorded {
            image: Arc::new(image),
            origin,
            last_seen: now,
        }),
    }
    prune(frames, now, window);
}

/// The screen still looks like the newest frame. (Tests use this.)
#[cfg(test)]
fn seen_again(frames: &mut VecDeque<Recorded>, now: Instant, window: Duration) {
    let _ = prune_after_seen(frames, now, window);
}

/// The screen still looks like the newest frame: it is marked as seen now,
/// and the frames dropped as too old or over the budget are returned.
fn prune_after_seen(
    frames: &mut VecDeque<Recorded>,
    now: Instant,
    window: Duration,
) -> Vec<Recorded> {
    if let Some(last) = frames.back_mut() {
        last.last_seen = now;
    }
    prune(frames, now, window)
}

/// Drops frames older than `window` or over the memory budget; returns them.
fn prune(frames: &mut VecDeque<Recorded>, now: Instant, window: Duration) -> Vec<Recorded> {
    let bytes = |f: &VecDeque<Recorded>| f.iter().map(|r| r.image.rgba.len()).sum::<usize>();
    let pixels = frames.back().map_or(0, |r| r.image.rgba.len() / 4);
    let (_, budget) = budgets_here(pixels, window);
    let mut dropped = Vec::new();
    while frames.len() > 1
        && (now.duration_since(frames[0].last_seen) > window || bytes(frames) > budget)
    {
        dropped.extend(frames.pop_front());
    }
    dropped
}

/// The recorded frames that can precede a capture of `now`, oldest first.
/// Frames last seen longer ago than `window` (the recorder was resting) are
/// history of another kind and are left out.
fn before(
    frames: &VecDeque<Recorded>,
    now: &Image,
    origin: (i32, i32),
    at: Instant,
    window: Duration,
) -> Vec<Frame> {
    let usable = |r: &&Recorded| {
        !window.is_zero()
            && r.origin == origin
            && r.image.width == now.width
            && r.image.height == now.height
            && at.saturating_duration_since(r.last_seen) <= window + QUIET_INTERVAL
    };
    let mut out: Vec<&Recorded> = frames.iter().filter(usable).collect();
    // The newest sample usually is the present; showing it twice helps nobody.
    if out
        .last()
        .is_some_and(|r| std::ptr::eq(&*r.image, now) || *r.image == *now)
    {
        out.pop();
    }
    out.into_iter()
        .map(|r| Frame {
            image: r.image.clone(),
            age_ms: at
                .saturating_duration_since(r.last_seen)
                .as_millis()
                .min(u32::MAX as u128) as u32,
        })
        .collect()
}

/// Where two frames differ, in words: how many pixels, and the box around
/// them.
pub(crate) fn difference(before: &Image, now: &Image) -> String {
    if (before.width, before.height) != (now.width, now.height) {
        return "changed: another size".into();
    }
    let w = now.width.max(1) as usize;
    let (mut left, mut top, mut right, mut bottom, mut count) = (usize::MAX, usize::MAX, 0, 0, 0);
    let pixels = before.rgba.chunks_exact(4).zip(now.rgba.chunks_exact(4));
    for (i, _) in pixels.enumerate().filter(|(_, (a, b))| a != b) {
        let (x, y) = (i % w, i / w);
        (left, top) = (left.min(x), top.min(y));
        (right, bottom) = (right.max(x), bottom.max(y));
        count += 1;
    }
    if count == 0 {
        return "changed: nothing visible".into();
    }
    format!(
        "changed: {count} px in {}x{} at {left},{top}",
        right - left + 1,
        bottom - top + 1
    )
}

/// The recorder's eyes: Desktop Duplication where it is to be had, GDI
/// everywhere else.
struct Eyes {
    /// Whether duplication may be used at all (the `fast_capture` setting).
    fast: bool,
    duplicator: Option<Duplicator>,
    grabber: Option<Grabber>,
    /// Duplication is not asked for again before this moment.
    ask_at: Instant,
    /// The duplicated picture has changed since the last look.
    unseen: bool,
}

impl Eyes {
    fn new(fast: bool) -> Self {
        Self {
            fast,
            duplicator: None,
            grabber: None,
            ask_at: Instant::now(),
            unseen: false,
        }
    }

    /// Sets duplication up if it may be used and is not running. `plain`:
    /// the ordinary desktop, without the mouse cursor in the picture.
    fn get_ready(&mut self, plain: bool) {
        if !(self.fast && plain) {
            self.duplicator = None;
            return;
        }
        let now = Instant::now();
        if self.duplicator.is_none() && now >= self.ask_at {
            self.duplicator = Duplicator::new();
            let started = self.duplicator.is_some();
            if !started {
                self.ask_at = now + ASK_AGAIN;
            }
            note(|| {
                format!(
                    "rewind: desktop duplication {} in {:.1} ms",
                    if started { "started" } else { "declined" },
                    now.elapsed().as_secs_f64() * 1000.0
                )
            });
        }
    }

    /// Brings the duplicated picture up to date. `Some(true)` when something
    /// changed; `None` without duplication.
    fn poll(&mut self) -> Option<bool> {
        match self.duplicator.as_mut()?.refresh() {
            Ok(changed) => {
                self.unseen |= changed;
                Some(changed)
            }
            Err(()) => {
                // Lost: the desktop changed, or something took the monitor.
                self.duplicator = None;
                self.ask_at = Instant::now() + QUIET_INTERVAL;
                note(|| "rewind: desktop duplication lost".into());
                None
            }
        }
    }

    /// With duplication: which duplicator, and every part of the picture that
    /// changed since the last call.
    fn changes(&mut self) -> Option<(u64, Vec<Area>)> {
        let duplicator = self.duplicator.as_mut()?;
        Some((duplicator.id(), duplicator.take_changes()))
    }

    /// Reads the screen. The flag says that the screen is known not to have
    /// changed since the last look. With duplication the picture is the one
    /// [`Eyes::poll`] brought up to date.
    fn look(&mut self) -> Option<(Raw<'_>, bool)> {
        if let Some(duplicator) = &self.duplicator {
            self.grabber = None;
            let same = !std::mem::take(&mut self.unseen);
            return Some((duplicator.raw(), same));
        }
        if self.grabber.is_none() {
            self.grabber = Grabber::new().ok();
        }
        let raw = self.grabber.as_mut()?.grab().ok()?;
        Some((raw, false))
    }

    /// For a capture right after duplication was set up: waits up to `ms`
    /// for a picture that was really drawn, the first one handed over being
    /// possibly empty. Without one, duplication is dropped and the screen is
    /// read the slow way.
    fn settle(&mut self, ms: u64) {
        let Some(duplicator) = self.duplicator.as_mut() else {
            return;
        };
        match duplicator.wait_until_drawn(ms) {
            Ok(true) => self.unseen = true,
            outcome => {
                note(|| format!("rewind: no picture drawn in time ({outcome:?})"));
                self.duplicator = None;
            }
        }
    }

    /// Lets go of everything; `true` if there was anything to let go of.
    fn rest(&mut self) -> bool {
        self.duplicator.take().is_some() | self.grabber.take().is_some()
    }
}

/// The recorder: its eyes, and what it knows about what they last saw.
struct Recorder<'a> {
    shared: &'a Shared,
    eyes: Eyes,
    /// Whether the newest frame shows what duplication last handed over, so
    /// that "nothing changed since" means "the newest frame still holds".
    in_step: bool,
    changed_at: Instant,
    /// The duplicator the newest frame came from, if it came from one.
    built_from: Option<u64>,
    /// An old frame's memory, for the next frame.
    spare: Option<Vec<u8>>,
    /// For the trace: what the beats cost.
    costs: Costs,
}

/// For the trace: what the tape's beats cost, summed and reported now and
/// then.
#[derive(Default)]
struct Costs {
    beats: u32,
    changed: u32,
    poll: Duration,
    tape: Duration,
    area: usize,
    pieces: usize,
}

impl Costs {
    fn add(&mut self, poll: Duration, tape: Duration, area: usize, pieces: usize) {
        self.beats += 1;
        self.changed += (pieces > 0) as u32;
        self.poll += poll;
        self.tape += tape;
        self.area += area;
        self.pieces += pieces;
        if self.beats >= 150 {
            let n = self.changed.max(1) as f64;
            note(|| {
                format!(
                    "rewind: {} beats, {} changed; per beat {:.2} ms reading, per change {:.2} ms taping, {:.0} px in {:.1} pieces",
                    self.beats,
                    self.changed,
                    self.poll.as_secs_f64() * 1000.0 / self.beats as f64,
                    self.tape.as_secs_f64() * 1000.0 / n,
                    self.area as f64 / n,
                    self.pieces as f64 / n
                )
            });
            *self = Self::default();
        }
    }
}

impl Recorder<'_> {
    /// Brings the duplicated picture up to date and puts what changed on
    /// the tape.
    fn refresh(&mut self, now: Instant) {
        let polled = Instant::now();
        let Some(changed) = self.eyes.poll() else {
            return;
        };
        let poll_took = polled.elapsed();
        if self.shared.clip.is_zero() {
            return;
        }
        let Some(duplicator) = self.eyes.duplicator.as_ref() else {
            return;
        };
        let raw = duplicator.raw();
        let (w, h) = (raw.width as usize, raw.height as usize);
        let ms = now.duration_since(self.shared.epoch).as_millis() as u64;
        let Ok(mut tape) = self.shared.tape.lock() else {
            return;
        };
        match tape.as_mut() {
            Some((tape, origin)) if tape.size() == (w, h) && *origin == raw.origin => {
                if changed {
                    let taped = Instant::now();
                    tape.record(raw.bytes, duplicator.dirty(), ms);
                    if crate::tracing() {
                        let area: usize = duplicator.dirty().iter().map(|a| a.w * a.h).sum();
                        self.costs
                            .add(poll_took, taped.elapsed(), area, duplicator.dirty().len());
                    }
                } else {
                    tape.expire(ms);
                    if crate::tracing() {
                        self.costs.add(poll_took, Duration::ZERO, 0, 0);
                    }
                }
            }
            _ => {
                let keep = self.shared.clip.as_millis() as u64 + 1000;
                *tape = Some((
                    Tape::new(
                        raw.bytes,
                        w,
                        h,
                        ms,
                        keep,
                        budgets_here(w * h, self.shared.window).0,
                    ),
                    raw.origin,
                ));
            }
        }
    }

    /// Looks at the screen and files what it sees: a new frame, or the
    /// newest one seen again. Returns that frame, the present moment.
    /// `urgent`: a capture is waiting, so be quick rather than cheap.
    fn sample(&mut self, attention: Attention, urgent: bool) -> Option<Shot> {
        let started = Instant::now();
        let window = self.shared.window;
        let plain = attention == Attention::Desktop && !platform::captures_cursor();
        // A game or a film filling the screen is often drawn where only
        // duplication sees it: the slow way gives black or an old picture.
        // So a capture then sets duplication up, though it takes a moment;
        // the recorder lets go of it again when it next rests.
        let game = urgent && attention == Attention::FullScreen && !platform::captures_cursor();
        // Otherwise setting duplication up takes a moment a waiting capture
        // does not have.
        if game {
            self.eyes.get_ready(true);
        } else if !urgent || !(self.eyes.fast && plain) {
            self.eyes.get_ready(plain);
        }
        self.refresh(started);
        if game {
            self.eyes.settle(400);
        }
        let changes = self.eyes.changes();
        let Some((raw, same)) = self.eyes.look() else {
            self.in_step = false;
            return None;
        };
        // An overlay may have opened while we were looking.
        if !urgent && self.shared.paused.load(Ordering::Relaxed) {
            self.in_step = false;
            return None;
        }
        let newest = self
            .shared
            .frames
            .lock()
            .ok()
            .and_then(|frames| frames.back().map(|r| (r.image.clone(), r.origin)));
        // What changed since the newest frame, when that is known for sure:
        // it came from this same duplicator, which kept count of every part
        // it brought up to date since. Then only those parts are looked at.
        let (w, h) = (raw.width as usize, raw.height as usize);
        let known = match (&changes, &newest) {
            (Some((id, areas)), Some((image, origin)))
                if self.in_step
                    && self.built_from == Some(*id)
                    && *origin == raw.origin
                    && (image.width, image.height) == (raw.width, raw.height)
                    && areas.iter().map(|a| a.w * a.h).sum::<usize>() * 2 < w * h =>
            {
                Some(areas.as_slice())
            }
            _ => None,
        };
        let unchanged = newest.as_ref().is_some_and(|(image, origin)| {
            *origin == raw.origin
                && ((same && self.in_step)
                    || match known {
                        Some(areas) => {
                            image.matches_bgrx_in(raw.width, raw.height, raw.bytes, areas)
                        }
                        None => image.matches_bgrx(raw.width, raw.height, raw.bytes),
                    })
        });
        let spare = if unchanged { None } else { self.spare.take() };
        let fresh = (!unchanged).then(|| {
            let spare = spare.unwrap_or_default();
            match (known, &newest) {
                (Some(areas), Some((image, _))) => {
                    image.patched_from_bgrx(raw.width, raw.height, raw.bytes, areas, spare)
                }
                _ => {
                    let convert =
                        || Image::from_bgrx_reusing(spare, raw.width, raw.height, raw.bytes);
                    if urgent {
                        convert()
                    } else {
                        bruma_core::par::on_this_thread(convert)
                    }
                }
            }
        });
        // In the trace only: a frame built from the changed parts must be the
        // frame a whole conversion gives.
        if crate::tracing() {
            if let (Some(areas), Some(image)) = (known, &fresh) {
                if *image != Image::from_bgrx(raw.width, raw.height, raw.bytes) {
                    note(|| {
                        format!(
                            "rewind: MISMATCH in a frame built from {} parts",
                            areas.len()
                        )
                    });
                }
            }
        }
        let counts = counts_as_change(known);
        let parts = known.filter(|_| !unchanged).map(<[Area]>::len);
        let from = changes.as_ref().map(|(id, _)| *id);
        // For the trace only: what moved on a screen that will not hold still.
        let what = match (&newest, &fresh) {
            // (Not for a capture: describing the change would keep it waiting.)
            (Some((before, _)), Some(now)) if crate::tracing() && !urgent => {
                difference(before, now)
            }
            (_, Some(_)) => "changed".into(),
            _ => "unchanged".into(),
        };
        let origin = raw.origin;
        let mut frames = self.shared.frames.lock().ok()?;
        let at = Instant::now();
        match fresh {
            Some(image) => {
                if counts {
                    self.changed_at = started;
                }
                let dropped = add_new(&mut frames, image, origin, at, window);
                drop(frames);
                if let Some(spare) = spare_from(dropped) {
                    self.spare = Some(spare);
                }
                frames = self.shared.frames.lock().ok()?;
            }
            None => {
                let _ = prune_after_seen(&mut frames, at, window);
            }
        }
        self.in_step = true;
        self.built_from = from;
        note(|| {
            format!(
                "rewind: {} in {:.1} ms, {what}, {} frames held{}",
                if urgent { "shot" } else { "sampled" },
                started.elapsed().as_secs_f64() * 1000.0,
                frames.len(),
                parts
                    .map(|n| format!(", built from {n} parts"))
                    .unwrap_or_default()
            )
        });
        frames.back().map(|r| Shot {
            image: r.image.clone(),
            origin: r.origin,
        })
    }
}

/// The recorder's loop: runs on its own thread until the [`Rewind`] is gone.
fn run(shared: &Shared, requests: mpsc::Receiver<Request>, in_fullscreen: bool, fast: bool) {
    platform::run_this_thread_in_the_background();
    // Without a window of history there is nothing to record; the thread
    // then only keeps its eyes ready for captures.
    let records = !shared.window.is_zero();
    let mut recorder = Recorder {
        shared,
        eyes: Eyes::new(fast),
        in_step: false,
        changed_at: Instant::now(),
        built_from: None,
        spare: None,
        costs: Costs::default(),
    };
    let mut sampled_at = Instant::now();
    // For GIFs the screen is looked at on a steady beat of thirty a second,
    // on a precise timer (the system's coarse clock would turn 33 ms into
    // 47). Otherwise the thread sleeps until something is due, and a capture
    // or the overlay closing wakes it at once.
    let gifs = !shared.clip.is_zero();
    let mut beat = Instant::now();
    let mut power = platform::power();
    let mut power_at = Instant::now();
    let mut resting = false;
    loop {
        let steady = gifs && power != platform::Power::Saving && recorder.eyes.duplicator.is_some();
        let resume_at = shared
            .resume_at
            .lock()
            .map(|t| *t)
            .unwrap_or_else(|_| Instant::now());
        let until = wake_at(
            Instant::now(),
            shared.paused.load(Ordering::Relaxed),
            resume_at,
            steady,
            beat,
            resting || power == platform::Power::Saving,
        );
        let rung = shared.alarm.wait(until);
        let request = match requests.try_recv() {
            Ok(reply) => Ok(reply),
            Err(mpsc::TryRecvError::Empty) => Err(mpsc::RecvTimeoutError::Timeout),
            Err(mpsc::TryRecvError::Disconnected) => Err(mpsc::RecvTimeoutError::Disconnected),
        };
        if steady && !rung {
            beat += beat_for(power);
            let now = Instant::now();
            if beat < now {
                // Fell behind (the machine was busy): start the beat again.
                beat = now + beat_for(power);
            }
        }
        match request {
            Ok(reply) => {
                let shot = recorder.sample(platform::attention(), true);
                let _ = reply.send(shot);
                if !records {
                    if let Ok(mut frames) = shared.frames.lock() {
                        frames.clear();
                    }
                    recorder.in_step = false;
                }
                // The capture hurried this thread up; back to the background.
                platform::run_this_thread_in_the_background();
                continue;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        if shared.stopped.load(Ordering::Relaxed) {
            break;
        }
        // Rung without a capture to answer: the overlay closed or the
        // recorder is to stop; think again about when to wake.
        if rung {
            continue;
        }
        let now = Instant::now();
        let waiting = shared.resume_at.lock().is_ok_and(|t| now < *t);
        if shared.paused.load(Ordering::Relaxed) || waiting {
            continue;
        }
        // The tape, between the samples.
        // How the machine is powered, looked at now and then.
        if now.duration_since(power_at) > POWER_EVERY {
            power = platform::power();
            power_at = now;
        }
        if !shared.clip.is_zero()
            && power != platform::Power::Saving
            && recorder.eyes.duplicator.is_some()
        {
            recorder.refresh(now);
        }
        let since = now.duration_since(sampled_at);
        if since < INTERVAL {
            continue;
        }
        let due = if records {
            let unchanged_for = now.duration_since(recorder.changed_at);
            pace(unchanged_for, platform::idle_for(), shared.window)
        } else {
            QUIET_INTERVAL
        };
        if since < due {
            continue;
        }
        sampled_at = now;
        let attention = platform::attention();
        resting = resting_now(attention, in_fullscreen);
        if resting {
            // Nothing is of use while resting; give the memory back, and
            // leave the monitor to whatever fills it.
            if recorder.eyes.rest() {
                note(|| format!("rewind: resting ({attention:?})"));
            }
            // The past seconds are of no use under a game, and their memory
            // (a few hundred megabytes with GIFs on) is the game's to use.
            // Recording starts afresh when the game is left.
            if let Ok(mut frames) = shared.frames.lock() {
                if !frames.is_empty() {
                    *frames = VecDeque::new();
                }
            }
            if let Ok(mut tape) = shared.tape.lock() {
                *tape = None;
            }
            recorder.spare = None;
            recorder.in_step = false;
        } else if records {
            recorder.sample(attention, false);
        } else {
            let plain = attention == Attention::Desktop && !platform::captures_cursor();
            recorder.eyes.get_ready(plain);
        }
    }
}

impl Rewind {
    /// Starts recording the last `seconds` of the screen; with `in_fullscreen`
    /// also while a game or a film fills it. With `fast`, the screen is read
    /// through Desktop Duplication where possible, and the recorder then
    /// serves captures even when `seconds` is zero and nothing is recorded.
    /// `None` when there is nothing for it to do.
    pub fn start(seconds: f32, in_fullscreen: bool, fast: bool, clip: f32) -> Option<Self> {
        let sane = |v: f32, most: f32| if v.is_nan() { 0.0 } else { v.clamp(0.0, most) };
        let seconds = sane(seconds, 30.0);
        // GIFs need the quick way of reading the screen: it is what says
        // which parts changed.
        let clip = if fast { sane(clip, 10.0) } else { 0.0 };
        if seconds <= 0.0 && !fast {
            return None;
        }
        let shared = Arc::new(Shared {
            frames: Mutex::new(VecDeque::new()),
            paused: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            resume_at: Mutex::new(Instant::now()),
            window: Duration::from_secs_f32(seconds),
            tape: Mutex::new(None),
            epoch: Instant::now(),
            clip: Duration::from_secs_f32(clip),
            paused_at: Mutex::new(None),
            alarm: platform::Alarm::new(),
        });
        let worker = shared.clone();
        let (requests, inbox) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("bruma-rewind".into())
            .spawn(move || run(&worker, inbox, in_fullscreen, fast))
            .ok()?;
        Some(Self {
            shared,
            requests,
            thread,
        })
    }

    /// The screen as it is now, from the recorder, which has it sooner than
    /// a capture made from scratch. `None` when it cannot say in time; the
    /// caller then reads the screen itself.
    pub fn shot(&self) -> Option<Shot> {
        let (reply, answer) = mpsc::channel();
        // The recorder idles below normal priority; a capture must not wait
        // behind whatever else is busy.
        platform::hurry(&self.thread);
        self.requests.send(reply).ok()?;
        self.shared.alarm.ring();
        // Over a game the recorder first sets duplication up, and nothing
        // else sees the game: worth waiting for.
        let within = if platform::attention() == Attention::FullScreen {
            ANSWER_OVER_A_GAME
        } else {
            ANSWER_WITHIN
        };
        answer.recv_timeout(within).ok().flatten()
    }

    /// Stops sampling while an overlay is on screen.
    pub fn pause(&self) {
        if !self.shared.paused.swap(true, Ordering::Relaxed) {
            if let Ok(mut at) = self.shared.paused_at.lock() {
                *at = Some(Instant::now());
            }
        }
    }

    pub fn resume(&self) {
        if let Ok(mut at) = self.shared.resume_at.lock() {
            *at = Instant::now() + SETTLE;
        }
        if let Ok(mut at) = self.shared.paused_at.lock() {
            *at = None;
        }
        self.shared.paused.store(false, Ordering::Relaxed);
        self.shared.alarm.ring();
    }

    /// The last seconds of `area` of the desktop picture whose top-left
    /// pixel is at `origin`, up to when recording stopped for the overlay,
    /// at the pace they were recorded. `None` when nothing was kept for it.
    pub fn clip(&self, area: Area, origin: (i32, i32)) -> Option<Clip> {
        let guard = self.shared.tape.lock().ok()?;
        let (tape, tape_origin) = guard.as_ref()?;
        if *tape_origin != origin {
            return None;
        }
        let end = self
            .shared
            .paused_at
            .lock()
            .ok()
            .and_then(|at| *at)
            .unwrap_or_else(Instant::now);
        let end = end.duration_since(self.shared.epoch).as_millis() as u64;
        let from = end.saturating_sub(self.shared.clip.as_millis() as u64);
        let clip = tape.clip(area, from, end)?;
        (clip.length() > 0).then_some(clip)
    }

    /// Recorded frames that differ from the capture `now`, oldest first.
    pub fn frames_before(&self, now: &Image, origin: (i32, i32), at: Instant) -> Vec<Frame> {
        match self.shared.frames.lock() {
            Ok(frames) => before(&frames, now, origin, at, self.shared.window),
            Err(_) => Vec::new(),
        }
    }
}

impl Drop for Rewind {
    fn drop(&mut self) {
        self.shared.stopped.store(true, Ordering::Relaxed);
        self.shared.alarm.ring();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_kept_grows_with_the_screen_but_stays_within_the_machine() {
        const MB: usize = 1024 * 1024;
        const GB: u64 = 1 << 30;
        let hd = 1920 * 1080;
        let uhd = 3840 * 2160;
        let four = Duration::from_secs(4);
        // 1080p on a 16 GB machine: as before.
        assert_eq!(budgets(hd, four, 16 * GB), (TAPE_BUDGET, BUDGET_BYTES));
        // 4K: room for the four seconds of frames, and a larger tape.
        let (tape, stills) = budgets(uhd, four, 16 * GB);
        assert!(tape > TAPE_BUDGET && tape <= 640 * MB, "{tape}");
        assert!(stills >= 10 * uhd * 4, "{stills}");
        // A 4 GB machine keeps to a sixteenth of it.
        let (tape, stills) = budgets(uhd, four, 4 * GB);
        assert!(tape <= 256 * MB && stills <= 256 * MB, "{tape} {stills}");
    }

    fn image(v: u8) -> Image {
        Image::filled(4, 4, [v, v, v, 255])
    }

    const WINDOW: Duration = Duration::from_secs(4);

    #[test]
    fn an_unchanged_screen_stays_one_frame() {
        let t = Instant::now();
        let mut frames = VecDeque::new();
        for i in 0..10 {
            record(&mut frames, image(7), (0, 0), t + INTERVAL * i, WINDOW);
        }
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].last_seen, t + INTERVAL * 9);
    }

    #[test]
    fn changes_add_frames_and_old_ones_expire() {
        let t = Instant::now();
        let mut frames = VecDeque::new();
        record(&mut frames, image(1), (0, 0), t, WINDOW);
        record(
            &mut frames,
            image(2),
            (0, 0),
            t + Duration::from_secs(1),
            WINDOW,
        );
        record(
            &mut frames,
            image(3),
            (0, 0),
            t + Duration::from_secs(2),
            WINDOW,
        );
        assert_eq!(frames.len(), 3);
        record(
            &mut frames,
            image(4),
            (0, 0),
            t + Duration::from_secs(5),
            WINDOW,
        );
        let left: Vec<u8> = frames.iter().map(|r| r.image.rgba[0]).collect();
        assert_eq!(left, [2, 3, 4], "the frame last seen 5 s ago is gone");
    }

    #[test]
    fn the_newest_frame_always_survives() {
        let t = Instant::now();
        let mut frames = VecDeque::new();
        record(&mut frames, image(1), (0, 0), t, WINDOW);
        record(
            &mut frames,
            image(1),
            (0, 0),
            t + Duration::from_secs(60),
            WINDOW,
        );
        assert_eq!(frames.len(), 1);
    }

    #[test]
    fn history_skips_the_present_and_reports_ages() {
        let t = Instant::now();
        let mut frames = VecDeque::new();
        record(&mut frames, image(1), (0, 0), t, WINDOW);
        record(
            &mut frames,
            image(2),
            (0, 0),
            t + Duration::from_millis(500),
            WINDOW,
        );
        record(
            &mut frames,
            image(3),
            (0, 0),
            t + Duration::from_millis(1000),
            WINDOW,
        );
        let at = t + Duration::from_millis(1200);
        let history = before(&frames, &image(3), (0, 0), at, WINDOW);
        let ages: Vec<u32> = history.iter().map(|f| f.age_ms).collect();
        assert_eq!(
            ages,
            [1200, 700],
            "the frame equal to the present is left out"
        );
        // A present that differs from the newest sample keeps all three.
        assert_eq!(before(&frames, &image(9), (0, 0), at, WINDOW).len(), 3);
    }

    #[test]
    fn history_ignores_another_desktop_layout() {
        let t = Instant::now();
        let mut frames = VecDeque::new();
        record(&mut frames, image(1), (0, 0), t, WINDOW);
        assert!(before(&frames, &image(2), (-1920, 0), t, WINDOW).is_empty());
        let bigger = Image::filled(8, 8, [2, 2, 2, 255]);
        assert!(before(&frames, &bigger, (0, 0), t, WINDOW).is_empty());
    }

    #[test]
    fn a_difference_is_described_by_its_size_and_place() {
        let a = Image::filled(20, 10, [0, 0, 0, 255]);
        let mut b = a.clone();
        b.set_pixel(3, 2, [9, 9, 9, 255]);
        b.set_pixel(7, 5, [9, 9, 9, 255]);
        assert_eq!(difference(&a, &b), "changed: 2 px in 5x4 at 3,2");
        assert_eq!(difference(&a, &a), "changed: nothing visible");
        assert_eq!(difference(&a, &image(1)), "changed: another size");
    }

    #[test]
    fn zero_seconds_switches_rewind_off() {
        assert!(Rewind::start(0.0, false, false, 0.0).is_none());
        assert!(Rewind::start(-1.0, false, false, 5.0).is_none());
        assert!(Rewind::start(f32::NAN, false, false, f32::NAN).is_none());
    }

    #[test]
    fn a_still_screen_and_an_idle_user_are_sampled_less_often() {
        let (long, short) = (Duration::from_secs(10), Duration::from_millis(300));
        assert_eq!(pace(long, long, WINDOW), QUIET_INTERVAL);
        // Either one moving brings the full pace back.
        assert_eq!(pace(short, long, WINDOW), INTERVAL);
        assert_eq!(pace(long, short, WINDOW), INTERVAL);
        // The quiet pace never outruns a short window, nor the normal pace.
        assert_eq!(
            pace(long, long, Duration::from_secs(2)),
            Duration::from_secs(1)
        );
        assert_eq!(pace(long, long, Duration::from_millis(600)), INTERVAL);
    }

    #[test]
    fn seeing_the_same_screen_again_keeps_its_frame_alive() {
        let t = Instant::now();
        let mut frames = VecDeque::new();
        record(&mut frames, image(1), (0, 0), t, WINDOW);
        record(
            &mut frames,
            image(2),
            (0, 0),
            t + Duration::from_secs(1),
            WINDOW,
        );
        seen_again(&mut frames, t + Duration::from_secs(6), WINDOW);
        assert_eq!(frames.len(), 1, "the older frame expired");
        assert_eq!(frames[0].last_seen, t + Duration::from_secs(6));
        seen_again(&mut VecDeque::new(), t, WINDOW);
    }

    #[test]
    fn without_a_window_nothing_is_history() {
        let t = Instant::now();
        let mut frames = VecDeque::new();
        record(&mut frames, image(1), (0, 0), t, Duration::ZERO);
        record(&mut frames, image(2), (0, 0), t, Duration::ZERO);
        assert!(before(&frames, &image(3), (0, 0), t, Duration::ZERO).is_empty());
    }

    #[test]
    fn the_shot_itself_is_not_its_own_past() {
        let t = Instant::now();
        let mut frames = VecDeque::new();
        record(&mut frames, image(1), (0, 0), t, WINDOW);
        record(&mut frames, image(2), (0, 0), t, WINDOW);
        // The capture holds the very frame the recorder filed last.
        let present = frames.back().unwrap().image.clone();
        let history = before(&frames, &present, (0, 0), t, WINDOW);
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].image.rgba[0], 1);
    }

    #[test]
    fn frames_from_before_a_rest_are_not_history() {
        let t = Instant::now();
        let mut frames = VecDeque::new();
        record(&mut frames, image(1), (0, 0), t, WINDOW);
        // The recorder rested (a game was in front) for ten minutes.
        let later = t + Duration::from_secs(600);
        assert!(before(&frames, &image(2), (0, 0), later, WINDOW).is_empty());
        // Within the window, plus the slack of the quiet pace, it still counts.
        let soon = t + WINDOW + QUIET_INTERVAL;
        assert_eq!(before(&frames, &image(2), (0, 0), soon, WINDOW).len(), 1);
    }

    #[test]
    fn the_recorder_sleeps_until_it_has_something_to_do() {
        let now = Instant::now();
        let beat = now + Duration::from_millis(20);
        let wake =
            |paused, resume_at, steady, slow| wake_at(now, paused, resume_at, steady, beat, slow);
        // With the overlay open nothing is due: only resume() wakes it.
        assert_eq!(wake(true, now, true, false), None);
        // Settling after the overlay: until it has settled.
        let settled = now + SETTLE;
        assert_eq!(wake(false, settled, true, false), Some(settled));
        // Keeping the screen for GIFs: on the beat.
        assert_eq!(wake(false, now, true, false), Some(beat));
        // Under a game, locked, or on battery saver: twice a second.
        assert_eq!(wake(false, now, false, true), Some(now + INTERVAL));
        // Otherwise often enough to notice the user is back.
        assert_eq!(wake(false, now, false, false), Some(now + TICK));
    }

    #[test]
    fn a_blinking_caret_does_not_keep_the_recorder_from_its_quiet_pace() {
        let caret = [Area::new(500, 300, 2, 18)];
        assert!(!counts_as_change(Some(&caret)), "a caret");
        let tooltip = [Area::new(500, 300, 200, 30)];
        assert!(counts_as_change(Some(&tooltip)), "a tooltip");
        assert!(counts_as_change(None), "not known: a change");
    }

    #[test]
    fn an_expired_frame_gives_its_memory_to_the_next() {
        let t = Instant::now();
        let mut frames = VecDeque::new();
        record(&mut frames, image(1), (0, 0), t, WINDOW);
        let dropped = add_new(&mut frames, image(2), (0, 0), t + WINDOW * 2, WINDOW);
        assert_eq!(frames.len(), 1);
        let spare = spare_from(dropped).expect("the old frame's buffer");
        assert_eq!(spare.capacity(), image(1).rgba.len());
        // A frame still shared (a session holds it) is not taken.
        let held = frames[0].image.clone();
        let dropped = add_new(&mut frames, image(3), (0, 0), t + WINDOW * 4, WINDOW);
        assert!(spare_from(dropped).is_none());
        drop(held);
    }
}
