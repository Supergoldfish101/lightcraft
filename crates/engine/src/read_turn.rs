//! Whose file read goes first. A network share or a USB drive gives all reads together one speed: an import that reads
//! five raws at once leaves the photo the user just opened a sixth of it. So a read somebody waits for is announced
//! ([`Turns::urgent`]), and the reads nobody waits for (import probes, the preview build, the face scan, prepared
//! neighbours) go a [`PIECE`] at a time and pause before the next one while such a read runs.
//!
//! [`crate::memory::work_gate`] is about memory: it decides whether a photo may be loaded, not how fast its bytes come,
//! and a read that has started never stops for it.

use std::io::{self, Read};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// How much a read that gives way reads before it looks again whether somebody waits.
const PIECE: usize = 1 << 20;

/// Which reads are waited for, and how long the others make room for them.
pub(crate) struct Turns {
    waited_for: Mutex<Vec<(u64, Instant)>>,
    ended: Condvar,
    next: AtomicU64,
    /// The longest pause before one piece: an import still goes on while the user steps from photo to photo.
    pause: Duration,
    /// A waited-for read older than this is made no more room for: its drive has stopped answering, and the other
    /// reads may be on another one.
    stalled: Duration,
}

static TURNS: Turns = Turns::new(Duration::from_secs(1), Duration::from_secs(10));

/// The process-wide turns.
pub(crate) fn turns() -> &'static Turns {
    &TURNS
}

/// A read somebody waits for, until dropped.
pub(crate) struct Urgent<'a> {
    turns: &'a Turns,
    id: u64,
}

impl Turns {
    const fn new(pause: Duration, stalled: Duration) -> Turns {
        Turns { waited_for: Mutex::new(Vec::new()), ended: Condvar::new(), next: AtomicU64::new(0), pause, stalled }
    }

    fn lock(&self) -> MutexGuard<'_, Vec<(u64, Instant)>> {
        self.waited_for.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Announce a read somebody waits for. It never waits itself.
    pub(crate) fn urgent(&self) -> Urgent<'_> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        self.lock().push((id, Instant::now()));
        Urgent { turns: self, id }
    }

    /// Wait until no read is waited for, or [`Turns::pause`] is over.
    pub(crate) fn give_way(&self) {
        let start = Instant::now();
        let mut reads = self.lock();
        loop {
            let left = self.pause.saturating_sub(start.elapsed());
            if left.is_zero() || !reads.iter().any(|(_, since)| since.elapsed() < self.stalled) {
                return;
            }
            reads = self.ended.wait_timeout(reads, left).unwrap_or_else(PoisonError::into_inner).0;
        }
    }
}

impl Drop for Urgent<'_> {
    fn drop(&mut self) {
        self.turns.lock().retain(|(id, _)| *id != self.id);
        self.turns.ended.notify_all();
    }
}

/// Reads from `inner` a [`PIECE`] at a time, giving way before each.
pub(crate) struct GivingWay<'a, R> {
    inner: R,
    turns: &'a Turns,
}

impl<'a, R> GivingWay<'a, R> {
    pub(crate) fn new(inner: R, turns: &'a Turns) -> Self {
        GivingWay { inner, turns }
    }
}

impl<R: Read> Read for GivingWay<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.turns.give_way();
        let n = buf.len().min(PIECE);
        self.inner.read(buf.get_mut(..n).unwrap_or_default())
    }
}

thread_local! {
    static UNHURRIED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `f`, whose photo reads nobody waits for. Unlike [`crate::memory::in_background`] its decodes don't wait at the
/// memory gate, which work on a render pool must not do (a pause here always ends by itself).
pub(crate) fn unhurried<R>(f: impl FnOnce() -> R) -> R {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            UNHURRIED.with(|u| u.set(self.0));
        }
    }
    let _restore = Restore(UNHURRIED.with(|u| u.replace(true)));
    f()
}

/// Do this thread's photo reads give way?
pub(crate) fn gives_way() -> bool {
    UNHURRIED.with(std::cell::Cell::get) || crate::memory::is_background()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};

    const LONG: Duration = Duration::from_secs(600);

    /// Reads `bytes` giving way on a thread of its own; what it read arrives when it is done.
    fn read_giving_way(turns: &Arc<Turns>, bytes: Vec<u8>) -> Receiver<Vec<u8>> {
        let (tx, rx) = channel();
        let turns = turns.clone();
        std::thread::spawn(move || {
            let mut out = Vec::new();
            GivingWay::new(bytes.as_slice(), &turns).read_to_end(&mut out).unwrap();
            let _ = tx.send(out);
        });
        rx
    }

    #[test]
    fn a_background_read_pauses_until_the_reads_waited_for_are_done() {
        let turns = Arc::new(Turns::new(LONG, LONG));
        let bytes: Vec<u8> = (0..PIECE * 2 + 5).map(|i| i as u8).collect();
        let (first, second) = (turns.urgent(), turns.urgent());
        let done = read_giving_way(&turns, bytes.clone());
        drop(first);
        assert_eq!(done.recv_timeout(Duration::from_millis(100)), Err(RecvTimeoutError::Timeout), "one is still waited for");
        drop(second);
        assert!(done.recv_timeout(LONG).unwrap() == bytes, "every byte, in order");
    }

    #[test]
    fn a_background_read_goes_on_beside_a_waited_for_read_that_does_not_end() {
        for (pause, stalled) in [(Duration::from_millis(1), LONG), (LONG, Duration::ZERO)] {
            let turns = Arc::new(Turns::new(pause, stalled));
            let _stuck = turns.urgent();
            assert_eq!(read_giving_way(&turns, vec![7; 9]).recv_timeout(Duration::from_secs(60)).unwrap(), [7; 9]);
        }
    }
}
