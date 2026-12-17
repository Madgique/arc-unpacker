//! Hot pause/resume for an extraction: external decoder processes are suspended with Win32,
//! worker threads wait at checkpoints, timers/speeds use active time, and stall checks ignore
//! paused time.

use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Shared pause control. Clones refer to the same state.
#[derive(Clone)]
pub struct Pause {
    inner: Arc<Inner>,
}

struct Inner {
    state: Mutex<State>,
    changed: Condvar,
    /// Fast, lock-free mirror of `state.paused` for the loops that only check it.
    paused: AtomicBool,
    /// Whether toggling pause should suspend child processes (off only in unit tests that don't
    /// want to touch the test runner's other children).
    suspend_processes: bool,
    created: Instant,
}

struct State {
    paused: bool,
    since: Option<Instant>,
    /// Finished pause intervals, oldest first.
    intervals: Vec<(Instant, Instant)>,
    suspension: Option<crate::guard::ProcessSuspension>,
}

impl Default for Pause {
    fn default() -> Self {
        Self::new()
    }
}

impl Pause {
    pub fn new() -> Self {
        Pause {
            inner: Arc::new(Inner {
                state: Mutex::new(State { paused: false, since: None, intervals: Vec::new(), suspension: None }),
                changed: Condvar::new(),
                paused: AtomicBool::new(false),
                suspend_processes: true,
                created: Instant::now(),
            }),
        }
    }

    #[cfg(test)]
    pub(crate) fn local() -> Self {
        Pause {
            inner: Arc::new(Inner {
                state: Mutex::new(State { paused: false, since: None, intervals: Vec::new(), suspension: None }),
                changed: Condvar::new(),
                paused: AtomicBool::new(false),
                suspend_processes: false,
                created: Instant::now(),
            }),
        }
    }

    pub fn is_paused(&self) -> bool {
        self.inner.paused.load(Ordering::Acquire)
    }

    /// Pauses or resumes. Resuming wakes workers waiting on [`Pause::wait_while_paused`] and
    /// resumes suspended child processes; pausing suspends the process tree first.
    pub fn set_paused(&self, paused: bool) {
        let mut st = self.inner.state.lock().unwrap();
        if st.paused == paused {
            return;
        }
        if paused {
            let now = Instant::now();
            st.paused = true;
            st.since = Some(now);
            self.inner.paused.store(true, Ordering::Release);
            if self.inner.suspend_processes {
                // Hold the state lock while suspending: a thread that spawns a process and calls
                // `after_process_spawn` either sees the suspension already or gets suspended by
                // it once it acquires the lock.
                let mut suspension = crate::guard::ProcessSuspension::new();
                suspension.suspend_descendants();
                st.suspension = Some(suspension);
            }
        } else {
            let now = Instant::now();
            if let Some(since) = st.since.take() {
                st.intervals.push((since, now));
            }
            if let Some(mut suspension) = st.suspension.take() {
                suspension.resume();
            }
            st.paused = false;
            self.inner.paused.store(false, Ordering::Release);
            self.inner.changed.notify_all();
        }
    }

    pub fn toggle(&self) -> bool {
        self.set_paused(!self.is_paused());
        self.is_paused()
    }

    /// Call right after spawning a child process with `pid`: if the run is paused now (perhaps
    /// the pause started between the pre-spawn check and `spawn` returning), suspend it too.
    pub fn after_process_spawn(&self, pid: u32) {
        if !self.is_paused() {
            return;
        }
        let mut st = self.inner.state.lock().unwrap();
        if st.paused && let Some(suspension) = st.suspension.as_mut() {
            suspension.suspend_pid(pid);
        }
    }

    /// Blocks while paused. Returns false if `cancelled` became true (then the caller should
    /// stop rather than start work after a resume).
    pub fn wait_while_paused_checked(&self, cancelled: impl Fn() -> bool) -> bool {
        if cancelled() {
            return false;
        }
        if !self.is_paused() {
            return true;
        }
        let mut st = self.inner.state.lock().unwrap();
        loop {
            if cancelled() {
                return false;
            }
            if !st.paused {
                return !cancelled();
            }
            let (guard, _) = self.inner.changed.wait_timeout(st, Duration::from_millis(50)).unwrap();
            st = guard;
        }
    }

    pub fn wait_while_paused_cancelled(&self, cancel: &AtomicBool) -> bool {
        self.wait_while_paused_checked(|| cancel.load(Ordering::Relaxed))
    }

    /// Blocks while paused, without a cancellation check (tests, callers with no cancel flag).
    pub fn wait_while_paused(&self) {
        self.wait_while_paused_checked(|| false);
    }

    fn paused_overlap(st: &State, start: Instant, end: Instant) -> Duration {
        if end <= start {
            return Duration::ZERO;
        }
        let mut paused = Duration::ZERO;
        for &(a, b) in &st.intervals {
            let s = a.max(start);
            let e = b.min(end);
            if e > s {
                paused += e - s;
            }
        }
        if let Some(since) = st.since {
            let s = since.max(start);
            if end > s {
                paused += end - s;
            }
        }
        paused
    }

    /// Active (not paused) time between `start` and `end`, excluding every pause interval that
    /// overlaps that span, including one still in progress.
    pub fn active_between(&self, start: Instant, end: Instant) -> Duration {
        if end <= start {
            return Duration::ZERO;
        }
        let st = self.inner.state.lock().unwrap();
        end.saturating_duration_since(start).saturating_sub(Self::paused_overlap(&st, start, end))
    }

    pub fn active_elapsed_since(&self, start: Instant) -> Duration {
        self.active_between(start, Instant::now())
    }

    pub fn active_secs_since(&self, start: Instant) -> f64 {
        self.active_elapsed_since(start).as_secs_f64()
    }

    /// Active time since this control was created.
    pub fn active_elapsed(&self) -> Duration {
        self.active_elapsed_since(self.inner.created)
    }
}

fn cancelled_error() -> io::Error {
    io::Error::new(io::ErrorKind::Other, "cancelled")
}

/// A `Read` that waits while paused before handing out data, so stage workers stop consuming
/// buffers even when the source is in memory or another native stage.
pub struct PauseRead<R> {
    inner: R,
    pause: Pause,
    cancel: Arc<AtomicBool>,
    abort: Option<Arc<AtomicBool>>,
}

impl<R> PauseRead<R> {
    pub fn new(inner: R, pause: Pause, cancel: Arc<AtomicBool>) -> Self {
        PauseRead { inner, pause, cancel, abort: None }
    }

    pub fn with_abort(mut self, abort: Arc<AtomicBool>) -> Self {
        self.abort = Some(abort);
        self
    }

    fn wait_ok(&self) -> bool {
        self.pause.wait_while_paused_checked(|| {
            self.cancel.load(Ordering::Relaxed) || self.abort.as_ref().is_some_and(|a| a.load(Ordering::Relaxed))
        })
    }
}

impl<R: Read> Read for PauseRead<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if !self.wait_ok() {
            return Err(cancelled_error());
        }
        let n = self.inner.read(buf)?;
        if self.pause.is_paused() && !self.wait_ok() {
            return Err(cancelled_error());
        }
        Ok(n)
    }
}

/// The write-side counterpart of [`PauseRead`].
pub struct PauseWrite<W> {
    inner: W,
    pause: Pause,
    cancel: Arc<AtomicBool>,
    abort: Option<Arc<AtomicBool>>,
}

impl<W> PauseWrite<W> {
    pub fn new(inner: W, pause: Pause, cancel: Arc<AtomicBool>) -> Self {
        PauseWrite { inner, pause, cancel, abort: None }
    }

    pub fn with_abort(mut self, abort: Arc<AtomicBool>) -> Self {
        self.abort = Some(abort);
        self
    }

    fn wait_ok(&self) -> bool {
        self.pause.wait_while_paused_checked(|| {
            self.cancel.load(Ordering::Relaxed) || self.abort.as_ref().is_some_and(|a| a.load(Ordering::Relaxed))
        })
    }
}

impl<W: Write> Write for PauseWrite<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if !self.wait_ok() {
            return Err(cancelled_error());
        }
        let n = self.inner.write(buf)?;
        if self.pause.is_paused() && !self.wait_ok() {
            return Err(cancelled_error());
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.wait_ok() {
            return Err(cancelled_error());
        }
        let r = self.inner.flush();
        if self.pause.is_paused() && !self.wait_ok() {
            return Err(cancelled_error());
        }
        r
    }

    fn write_vectored(&mut self, bufs: &[io::IoSlice<'_>]) -> io::Result<usize> {
        if !self.wait_ok() {
            return Err(cancelled_error());
        }
        let n = self.inner.write_vectored(bufs)?;
        if self.pause.is_paused() && !self.wait_ok() {
            return Err(cancelled_error());
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn active_elapsed_excludes_pause_intervals() {
        let pause = Pause::local();
        let start = Instant::now();
        std::thread::sleep(Duration::from_millis(60));
        pause.set_paused(true);
        assert!(pause.is_paused());
        std::thread::sleep(Duration::from_millis(100));
        // While paused, active time does not move.
        let frozen = pause.active_elapsed_since(start);
        std::thread::sleep(Duration::from_millis(40));
        let still = pause.active_elapsed_since(start);
        assert!(still.saturating_sub(frozen) < Duration::from_millis(25), "{frozen:?} -> {still:?}");
        pause.set_paused(false);
        assert!(!pause.is_paused());
        std::thread::sleep(Duration::from_millis(60));
        let end = Instant::now();
        let total = end.duration_since(start);
        let active = pause.active_between(start, end);
        // Two 60 ms active spans around a 140 ms pause: active is near 120 ms, and the pause
        // itself is fully excluded.
        assert!(total >= Duration::from_millis(250), "total {total:?}");
        assert!(active >= Duration::from_millis(90), "active {active:?}");
        assert!(active < Duration::from_millis(220), "active {active:?} (total {total:?})");
        assert!(total - active >= Duration::from_millis(130), "paused {} not excluded", (total - active).as_millis());

        // A second pause adds a second interval; timers started before both exclude both.
        pause.set_paused(true);
        std::thread::sleep(Duration::from_millis(50));
        pause.set_paused(false);
        let total = Instant::now().duration_since(start);
        let active2 = pause.active_elapsed_since(start);
        assert!(total - active2 >= Duration::from_millis(180));
    }

    #[test]
    fn waiting_wakes_on_resume_and_cancel() {
        let pause = Pause::local();
        pause.set_paused(true);
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let p2 = pause.clone();
        let c2 = cancel.clone();
        let t = std::thread::spawn(move || {
            let ok = p2.wait_while_paused_cancelled(&c2);
            let _ = tx.send(ok);
        });
        assert!(rx.recv_timeout(Duration::from_millis(80)).is_err(), "waiter returned while paused");
        cancel.store(true, Ordering::Relaxed);
        assert!(!rx.recv_timeout(Duration::from_secs(2)).unwrap(), "cancel didn't interrupt wait");
        t.join().unwrap();

        cancel.store(false, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        let p2 = pause.clone();
        let c2 = cancel.clone();
        let t = std::thread::spawn(move || {
            let _ = tx.send(p2.wait_while_paused_cancelled(&c2));
        });
        assert!(rx.recv_timeout(Duration::from_millis(80)).is_err(), "waiter returned while paused");
        pause.set_paused(false);
        assert!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), "resume didn't wake waiter");
        t.join().unwrap();
    }

    #[test]
    fn pause_read_blocks_and_cancel_errors_while_paused() {
        let pause = Pause::local();
        let cancel = Arc::new(AtomicBool::new(false));
        let mut reader = PauseRead::new(io::Cursor::new(b"hello".to_vec()), pause.clone(), cancel.clone());
        pause.set_paused(true);
        let (tx, rx) = mpsc::channel();
        let t = std::thread::spawn(move || {
            let mut buf = [0u8; 5];
            let r = reader.read(&mut buf).map(|n| buf[..n].to_vec());
            let _ = tx.send(r);
        });
        assert!(rx.recv_timeout(Duration::from_millis(80)).is_err(), "read returned while paused");
        pause.set_paused(false);
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap().unwrap(), b"hello");
        t.join().unwrap();

        let mut reader = PauseRead::new(io::Cursor::new(vec![1u8]), pause.clone(), cancel.clone());
        pause.set_paused(true);
        cancel.store(true, Ordering::Relaxed);
        let err = reader.read(&mut [0u8; 1]).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Other);
    }
}
