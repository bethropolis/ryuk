//! The kernel event engine: one `epoll` set for everything a session waits on.
//!
//! Before this module a session slept in 100 ms slices and asked "am I
//! cancelled?" on every slice — ten wakeups a second, forever, to service a
//! question the kernel could answer for free. The profiler was the load.
//!
//! Now every wait is a blocking `epoll_wait` over:
//!
//! | token | descriptor | wakes on | answers |
//! |---|---|---|---|
//! | [`TOKEN_TIMER`] | `timerfd` | cadence elapsed | "sample now" |
//! | [`TOKEN_PIDFD`] | `pidfd` | pinned process exited | "target is gone" |
//! | [`TOKEN_CANCEL`] | `eventfd` | cancellation requested | "stop now" |
//! | [`TOKEN_EBPF`] | ring buffer | kernel events queued | "drain now" |
//!
//! Between ticks the process burns no CPU at all: the wait happens in
//! kernel space, and a signal handler that writes 8 bytes to the
//! cancellation `eventfd` unblocks it immediately instead of up to one
//! slice later (AGENTS.md §3.2, §21).
//!
//! Degradation is explicit, never silent: if the kernel refuses `epoll` or
//! `timerfd` (old kernel, seccomp filter, a container without `timerfd`),
//! the `Sleep` backend restores the sliced-sleep loop so the run still
//! works — slower to notice cancellation, which the session reports
//! through [`EventEngine::is_degraded`] instead of hiding.

use std::mem::MaybeUninit;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rustix::event::epoll::{self, Event, EventData};
use rustix::event::eventfd;
use rustix::io::{Errno, read};
use rustix::time::{
    Itimerspec, TimerfdClockId, TimerfdFlags, TimerfdTimerFlags, Timespec, timerfd_create,
    timerfd_settime,
};

use ryuk_collect::PidFd;

use crate::session::CancelWake;

/// Registered cadence timer.
pub const TOKEN_TIMER: u64 = 1;
/// Registered pidfd: the pinned process exited.
pub const TOKEN_PIDFD: u64 = 2;
/// Registered cancellation eventfd.
pub const TOKEN_CANCEL: u64 = 3;
/// Registered kernel-event ring buffer, when the source exposes one.
pub const TOKEN_EBPF: u64 = 4;

/// How many descriptors one wakeup may report. The set is four wide, so
/// eight slots is headroom, not a queue that can grow.
const MAX_EVENTS: usize = 8;

/// Longest the degraded sleep loop blocks before re-reading the
/// cancellation flag. Same figure the pre-epoll loop used, kept so the
/// fallback's cancellation latency does not silently regress.
const FALLBACK_SLICE: Duration = Duration::from_millis(100);

/// The shortest deadline a timerfd accepts that still means "fire".
///
/// A *zero* `it_value` is `timerfd_settime`'s way of disarming a timer, so
/// "as soon as possible" has to be spelled as something nonzero. One
/// nanosecond is below the timer's resolution and costs nothing.
const IMMEDIATE: Duration = Duration::from_nanos(1);

/// Everything that woke the engine in one pass.
///
/// A struct rather than an enum because the descriptors are independent:
/// a target exit and a due tick can land in the same `epoll_wait`, and
/// collapsing them to one answer would either drop the exit or invent a
/// sample.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Signals {
    /// The cadence timer fired. One wakeup is one sample, never one per
    /// coalesced expiration: a late wakeup records a
    /// [`SamplingGap`][crate::session::SamplingGap] instead of
    /// fabricating the ticks it slept through.
    pub timer: bool,
    /// The pidfd reported the pinned process exited. A hint only — the
    /// session still takes one more sample, because the sample *is* the
    /// liveness check.
    pub target_exited: bool,
    /// Cancellation was requested: a signal, a `detach`, or an explicit
    /// [`CancellationToken::cancel`][crate::session::CancellationToken::cancel].
    pub cancelled: bool,
    /// The kernel-event ring buffer has data ready.
    pub scheduler: bool,
}

/// A shareable end of the cancellation `eventfd`.
///
/// An eventfd's counter is shared across duplicated descriptors, so
/// writing 8 bytes through a dup makes the engine's registered copy
/// readable — that is how a cancellation requested on one thread wakes a
/// wait parked on another.
#[derive(Debug)]
pub struct CancelSignal {
    fd: OwnedFd,
}

impl Clone for CancelSignal {
    /// Another descriptor for the same eventfd counter.
    ///
    /// This is the whole sharing mechanism: a token, a signal handler, and
    /// the engine each hold one, and a write through any of them wakes the
    /// same wait.
    fn clone(&self) -> Self {
        Self {
            fd: self
                .fd
                .try_clone()
                .expect("dup(2) of our own eventfd cannot fail"),
        }
    }
}

impl CancelSignal {
    /// Create a cancellation endpoint, independent of any engine.
    ///
    /// Callers that need to cancel from a signal handler create the signal
    /// first and hand it to [`Session::with_cancel_signal`][crate::session::Session::with_cancel_signal],
    /// so the handler can close over *this* session's endpoint. There is
    /// deliberately no process-global signal sink: with more than one
    /// session in a process, a global would let one session's signal wake
    /// — or worse, cancel — another's.
    pub fn new() -> std::io::Result<Self> {
        let fd = eventfd(
            0,
            rustix::event::EventfdFlags::CLOEXEC | rustix::event::EventfdFlags::NONBLOCK,
        )?;
        Ok(Self { fd })
    }

    /// Make a blocked [`EventEngine::wait`] return.
    ///
    /// Never blocks, and does nothing but one `write(2)`, so it is safe
    /// from a signal handler: an eventfd's 8-byte write is atomic, which
    /// keeps the async-signal-safe rule intact. A saturated counter or a
    /// closed descriptor means the engine is already gone, which is not an
    /// error worth reporting from a signal path.
    pub fn wake(&self) {
        let byte = 1_u64.to_ne_bytes();
        let _ = rustix::io::write(&self.fd, &byte[..]);
    }
}

impl CancelWake for CancelSignal {
    fn wake(&self) {
        Self::wake(self);
    }
}

/// The two wait implementations. `Epoll` is the real one; `Sleep` is the
/// documented fallback for kernels that refuse the fast path.
enum Backend {
    Epoll { set: OwnedFd, timer: OwnedFd },
    Sleep,
}

/// A session's wait multiplexer: cadence, exit, cancellation, and kernel
/// events, all awaited in one blocking call.
pub struct EventEngine {
    backend: Backend,
    interval: Duration,
    /// The next cadence deadline, tracked explicitly so the degraded loop
    /// knows when the periodic timer would have fired.
    next_timer: Instant,
    /// The cancellation flag, read by the degraded loop because that path
    /// has no `eventfd` to wake on.
    cancel_flag: Arc<AtomicBool>,
    /// The engine's end of the cancellation `eventfd`.
    cancel: CancelSignal,
    slots: [MaybeUninit<Event>; MAX_EVENTS],
}

impl EventEngine {
    /// Build an engine for `interval`, watching `pidfd` for an exit,
    /// `cancel_flag` as the fallback-path flag, and `signal` as the
    /// cancellation doorbell.
    ///
    /// The signal is passed in rather than created here so the caller can
    /// hand the matching endpoint to a
    /// [`CancellationToken`][crate::session::CancellationToken] and to a
    /// signal handler. Both ends address the same eventfd counter, so a
    /// write through either wakes this engine.
    ///
    /// Never fails: a refused `epoll`/`timerfd` degrades to
    /// the `Sleep` backend, because a profiler that cannot use the event
    /// multiplexer must still be able to observe a process
    /// (AGENTS.md §18, §26).
    pub fn new(
        interval: Duration,
        pidfd: Option<&PidFd>,
        cancel_flag: Arc<AtomicBool>,
        signal: CancelSignal,
    ) -> Self {
        let interval = interval.max(Duration::from_millis(1));
        let mut engine = Self {
            backend: Backend::Sleep,
            interval,
            next_timer: Instant::now(),
            cancel_flag,
            cancel: signal,
            slots: [const { MaybeUninit::uninit() }; MAX_EVENTS],
        };
        engine.install(interval, pidfd);
        engine
    }

    /// Whether the fast path is unavailable and the session is falling back
    /// to sliced sleeps. Reported, never hidden: degraded cancellation
    /// latency is a profiler-side fact.
    pub fn is_degraded(&self) -> bool {
        matches!(self.backend, Backend::Sleep)
    }

    /// Arm the cadence timer and register the pidfd, or fall back.
    fn install(&mut self, interval: Duration, pidfd: Option<&PidFd>) {
        let setup = || -> std::io::Result<Backend> {
            let set = epoll::create(epoll::CreateFlags::CLOEXEC)?;
            let timer = timerfd_create(
                TimerfdClockId::Monotonic,
                TimerfdFlags::CLOEXEC | TimerfdFlags::NONBLOCK,
            )?;
            // `it_value` must be *nonzero*: a zero initial deadline is how
            // `timerfd_settime` disarms a timer, which would leave the
            // session waiting forever. One nanosecond fires effectively at
            // once while keeping the timer armed, so the first sample lands
            // at t0 and the cadence runs from there — the same shape as the
            // pre-epoll loop's `next_deadline = started`.
            let period = timespec(interval);
            timerfd_settime(
                &timer,
                TimerfdTimerFlags::empty(),
                &Itimerspec {
                    it_interval: period,
                    it_value: timespec(IMMEDIATE),
                },
            )?;
            epoll::add(
                &set,
                &timer,
                EventData::new_u64(TOKEN_TIMER),
                epoll::EventFlags::IN,
            )?;
            epoll::add(
                &set,
                &self.cancel.fd,
                EventData::new_u64(TOKEN_CANCEL),
                epoll::EventFlags::IN,
            )?;
            if let Some(pidfd) = pidfd {
                // `ONESHOT`: a process exits once, and a level-triggered
                // pidfd would keep waking the loop after delivery. Losing
                // the hint costs nothing — the sample's `(pid,
                // start_time)` check is the liveness authority and fires on
                // the next cadence tick regardless.
                epoll::add(
                    &set,
                    pidfd.as_fd(),
                    EventData::new_u64(TOKEN_PIDFD),
                    epoll::EventFlags::IN | epoll::EventFlags::ONESHOT,
                )?;
            }
            Ok(Backend::Epoll { set, timer })
        };

        match setup() {
            Ok(backend) => self.backend = backend,
            Err(error) => {
                // One line, not a per-tick warning: the fallback is a
                // supported mode, not an incident.
                tracing::debug!(%error, "event engine unavailable; using sliced sleeps");
                self.backend = Backend::Sleep;
            }
        }
    }

    /// Register a kernel-event descriptor (an eBPF ring buffer) so its
    /// readiness wakes the engine.
    ///
    /// Ignored in the degraded path, where scheduler data is drained on
    /// cadence ticks instead — a limitation the session reports, never
    /// pretends away.
    pub fn register_event_source(&mut self, fd: BorrowedFd<'_>) -> std::io::Result<()> {
        let Backend::Epoll { set, .. } = &self.backend else {
            return Ok(());
        };
        epoll::add(
            set,
            fd,
            EventData::new_u64(TOKEN_EBPF),
            epoll::EventFlags::IN,
        )
        .map_err(std::io::Error::from)
    }

    /// Re-arm the cadence timer to fire once at `at`.
    ///
    /// Used when a bounded run's end falls sooner than the next periodic
    /// tick, so the wake lands *on* the requested deadline instead of up to
    /// one interval late: `--duration 10s` still means ten seconds.
    pub fn arm_until(&mut self, at: Instant) -> std::io::Result<()> {
        self.next_timer = at;
        let Backend::Epoll { timer, .. } = &self.backend else {
            return Ok(());
        };
        let remaining = at.saturating_duration_since(Instant::now()).max(IMMEDIATE);
        // `it_interval = 0` makes this a one-shot: once it fires the timer
        // is disarmed, and the session's own end check ends the run.
        timerfd_settime(
            timer,
            TimerfdTimerFlags::empty(),
            &Itimerspec {
                it_interval: timespec(Duration::ZERO),
                it_value: timespec(remaining),
            },
        )?;
        Ok(())
    }

    /// Change the cadence for subsequent ticks.
    ///
    /// Unlike [`arm_until`][Self::arm_until] this keeps the timer
    /// *periodic*: a one-shot would fire once and then leave the run
    /// waiting forever. `it_value` restarts from now so the new cadence
    /// takes effect on the very next wake, and the degraded path only
    /// needs its next-deadline moved.
    pub fn set_interval(&mut self, interval: Duration) -> std::io::Result<()> {
        let interval = interval.max(Duration::from_millis(1));
        self.interval = interval;
        self.next_timer = Instant::now() + interval;
        if let Backend::Epoll { timer, .. } = &self.backend {
            let period = timespec(interval);
            timerfd_settime(
                timer,
                TimerfdTimerFlags::empty(),
                &Itimerspec {
                    it_interval: period,
                    it_value: period,
                },
            )?;
        }
        Ok(())
    }

    /// The interval currently driving the cadence timer.
    pub fn interval(&self) -> Duration {
        self.interval
    }

    /// Block until something happens.
    ///
    /// Returns every reason that woke the engine, not just the first: the
    /// session decides priority, because a cancelled run that also had a
    /// due tick should still record the tick it actually observed.
    pub fn wait(&mut self) -> std::io::Result<Signals> {
        match &self.backend {
            Backend::Epoll { set, timer } => {
                // `epoll_wait` returns `EINTR` when a caught signal arrives,
                // which is routine rather than exceptional: a SIGTERM
                // handler that sets a flag instead of writing the eventfd
                // would otherwise turn every `Ctrl-C` into a failed run.
                // Retry, and let the next pass observe whatever the handler
                // did.
                let (ready, _) = loop {
                    match epoll::wait(set, &mut self.slots, None) {
                        Ok(events) => break events,
                        Err(Errno::INTR) => continue,
                        Err(error) => return Err(error.into()),
                    }
                };
                let mut signals = Signals::default();
                for event in ready.iter() {
                    match event.data.u64() {
                        TOKEN_TIMER => {
                            // Drain the expiration count. The timerfd is
                            // level-triggered: an unread one stays readable
                            // and would spin this loop. The count itself is
                            // deliberately discarded — missed expirations
                            // become a sampling gap in the session, never
                            // replayed as invented samples.
                            let mut expirations = [0_u8; 8];
                            let _ = read(timer, &mut expirations[..]);
                            signals.timer = true;
                            self.next_timer = Instant::now() + self.interval;
                        }
                        TOKEN_PIDFD => signals.target_exited = true,
                        TOKEN_CANCEL => {
                            let mut count = [0_u8; 8];
                            let _ = read(&self.cancel.fd, &mut count[..]);
                            signals.cancelled = true;
                        }
                        TOKEN_EBPF => signals.scheduler = true,
                        _ => {}
                    }
                }
                Ok(signals)
            }
            Backend::Sleep => {
                let now = Instant::now();
                if self.next_timer > now {
                    // Cap the slice so cancellation is still noticed: the
                    // flag is the only signal this path has.
                    std::thread::sleep((self.next_timer - now).min(FALLBACK_SLICE));
                }
                let now = Instant::now();
                let timer = now >= self.next_timer;
                if timer {
                    self.next_timer += self.interval;
                }
                Ok(Signals {
                    timer,
                    cancelled: self.cancel_flag.load(Ordering::Acquire),
                    ..Signals::default()
                })
            }
        }
    }

    /// Request cancellation and wake a blocked [`wait`][Self::wait].
    pub fn cancel(&self) {
        self.cancel_flag.store(true, Ordering::Release);
        self.cancel.wake();
    }

    /// The engine's end of the cancellation endpoint, for handing to a
    /// [`CancellationToken`][crate::session::CancellationToken].
    pub fn cancel_signal(&self) -> CancelSignal {
        self.cancel.clone()
    }
}

/// A `Duration` as a `timerfd` timespec. Both halves are exact: whole
/// seconds cannot overflow `i64` (bounded by `u64` seconds, and clamped
/// anyway) and `subsec_nanos` is already < 1e9.
fn timespec(duration: Duration) -> Timespec {
    Timespec {
        tv_sec: duration.as_secs().min(i64::MAX as u64) as i64,
        tv_nsec: i64::from(duration.subsec_nanos()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engine(interval: Duration) -> EventEngine {
        let flag = Arc::new(AtomicBool::new(false));
        EventEngine::new(
            interval,
            None,
            flag,
            CancelSignal::new().expect("cancel signal"),
        )
    }

    /// The cadence timer is the whole point: a 20 ms interval must produce
    /// a timer wakeup with no sleeping thread and no polling.
    #[test]
    fn timer_wakes_on_cadence() {
        let mut engine = engine(Duration::from_millis(20));
        let started = Instant::now();
        let signals = engine.wait().expect("wait");
        assert!(signals.timer, "cadence timer must fire");
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "cadence wake took {:?}",
            started.elapsed()
        );
    }

    /// Cancellation must reach a blocked `epoll_wait` as an eventfd write,
    /// not as a flag the waiter polls — that is the whole reason the
    /// 100 ms slice loop is gone. The end-to-end latency assertion lives
    /// in the session tests, where a real wait is blocked.
    #[test]
    fn cancel_waker_makes_the_eventfd_readable() {
        use rustix::event::{PollFd, PollFlags, poll};

        let signal = CancelSignal::new().expect("cancel signal");
        let engine = EventEngine::new(
            Duration::from_millis(20),
            None,
            Arc::new(AtomicBool::new(false)),
            signal.clone(),
        );
        let mut fds = [PollFd::new(&engine.cancel.fd, PollFlags::IN)];
        let timeout = timespec(Duration::from_millis(500));
        assert_eq!(
            poll(&mut fds, Some(&timeout)).expect("poll"),
            0,
            "an untouched cancellation eventfd must not be readable"
        );

        let started = Instant::now();
        signal.wake();
        assert_eq!(
            poll(&mut fds, Some(&timeout)).expect("poll"),
            1,
            "the waker must make the engine's eventfd readable"
        );
        assert!(
            started.elapsed() < Duration::from_millis(10),
            "cancellation signalling took {:?}",
            started.elapsed()
        );
    }

    /// `arm_until` lands the wakeup on the requested deadline rather than
    /// Switching cadence keeps the timer periodic: a one-shot would fire
    /// once and then leave a run waiting forever. The changed interval
    /// must actually shorten the gap between wakeups.
    #[test]
    fn set_interval_keeps_the_timer_periodic() {
        let signal = CancelSignal::new().expect("eventfd");
        let mut engine = EventEngine::new(
            Duration::from_millis(200),
            None,
            Arc::new(AtomicBool::new(false)),
            signal,
        );
        engine
            .set_interval(Duration::from_millis(20))
            .expect("re-arm");
        assert_eq!(engine.interval(), Duration::from_millis(20));
        let started = Instant::now();
        let first = engine.wait().expect("first tick");
        assert!(first.timer, "the new cadence must still fire");
        assert!(
            started.elapsed() < Duration::from_millis(150),
            "first wake took {:?}",
            started.elapsed()
        );
        let second = engine.wait().expect("second tick");
        assert!(
            second.timer,
            "the second wake proves the timer stayed periodic"
        );
    }

    /// Arming to the run's end keeps a bounded run honest: a one-shot
    /// deadline lands on the requested end rather than a tick late.
    #[test]
    fn arm_until_fires_at_the_deadline() {
        let mut engine = engine(Duration::from_secs(3_600));
        let deadline = Instant::now() + Duration::from_millis(60);
        engine.arm_until(deadline).expect("arm");
        let started = Instant::now();
        let signals = engine.wait().expect("wait");
        assert!(
            signals.timer,
            "a one-shot arm must fire the cadence timer: {signals:?} (degraded: {})",
            engine.is_degraded()
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(40),
            "fired early: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_millis(500),
            "fired late: {elapsed:?}"
        );
    }

    /// Timespec conversion stays exact for both halves of a compound
    /// duration — a rounding bug here silently skews every tick.
    #[test]
    fn timespec_splits_seconds_and_nanos() {
        let spec = timespec(Duration::new(2, 500_000_000));
        assert_eq!(spec.tv_sec, 2);
        assert_eq!(spec.tv_nsec, 500_000_000);
        assert_eq!(timespec(Duration::ZERO).tv_sec, 0);
    }

    /// A signal endpoint outlives the engine that watches it: a signal can
    /// arrive after finalize, and writing to a still-open eventfd must
    /// stay harmless rather than reaching some other session.
    #[test]
    fn cancel_signal_is_safe_after_its_engine_is_gone() {
        let signal = CancelSignal::new().expect("cancel signal");
        let engine = EventEngine::new(
            Duration::from_secs(3_600),
            None,
            Arc::new(AtomicBool::new(false)),
            signal.clone(),
        );
        drop(engine);
        // The dropped engine took its end of the counter with it; this
        // must not panic, hang, or touch anything else.
        signal.wake();
    }
}
