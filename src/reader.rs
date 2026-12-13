//! Reads a [`Source`] on its own thread so samples can be consumed while the
//! source blocks.
//!
//! The thread feeds a [`Recorder`] behind a mutex that is held only while a
//! frame is ingested or a sample is taken out, never while waiting for input.
//! A slow consumer therefore does not stall the input: the ring overwrites its
//! oldest sample and counts it, as it does without threads.

use crate::clock::Clock;
use crate::recorder::Recorder;
use crate::sample::Sample;
use crate::source::Source;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};

struct State<C: Clock> {
    recorder: Recorder<C>,
    source_overruns: u64,
    error: Option<io::Error>,
    finished: bool,
}

struct Shared<C: Clock> {
    state: Mutex<State<C>>,
    changed: Condvar,
    stop: AtomicBool,
}

impl<C: Clock> Shared<C> {
    fn lock(&self) -> MutexGuard<'_, State<C>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Marks the stream finished when the reader thread ends, including by panic,
/// so a waiting consumer is always woken.
struct Finish<C: Clock>(Arc<Shared<C>>);

impl<C: Clock> Drop for Finish<C> {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        if thread::panicking() {
            state.error = Some(io::Error::other("reader thread panicked"));
        }
        state.finished = true;
        self.0.changed.notify_all();
    }
}

/// Consumer handle for a recording running on a reader thread.
///
/// Dropping it asks the thread to stop. The thread notices when its source next
/// returns, so a thread waiting on an idle device stays blocked until then.
pub struct Reader<C: Clock> {
    shared: Arc<Shared<C>>,
    thread: Option<JoinHandle<()>>,
}

/// Start reading `source` into `recorder` on a new thread. The recorder is
/// [reset](Recorder::reset_source) first, so one returned by
/// [`Reader::into_recorder`] can be reused with a reconnected device.
pub fn spawn<C, S>(mut recorder: Recorder<C>, mut source: S) -> io::Result<Reader<C>>
where
    C: Clock + Send + 'static,
    S: Source + Send + 'static,
{
    recorder.reset_source();
    let shared = Arc::new(Shared {
        state: Mutex::new(State {
            recorder,
            source_overruns: 0,
            error: None,
            finished: false,
        }),
        changed: Condvar::new(),
        stop: AtomicBool::new(false),
    });
    let finish = Finish(Arc::clone(&shared));
    let thread = thread::Builder::new()
        .name("tabletcore-reader".into())
        .spawn(move || {
            let shared = &finish.0;
            while !shared.stop.load(Ordering::SeqCst) {
                let next = source.next_frame();
                let mut state = shared.lock();
                state.source_overruns = source.overruns();
                if shared.stop.load(Ordering::SeqCst) {
                    break;
                }
                match next {
                    Ok(Some(frame)) => {
                        state.recorder.ingest(frame);
                        shared.changed.notify_all();
                    }
                    Ok(None) => break,
                    Err(error) => {
                        state.error = Some(error);
                        break;
                    }
                }
            }
        })?;
    Ok(Reader {
        shared,
        thread: Some(thread),
    })
}

impl<C: Clock> Reader<C> {
    /// Wait for the next stored sample. Returns `Ok(None)` once the source has
    /// ended and the ring is empty. A source error is returned once, after the
    /// samples recorded before it.
    pub fn recv(&self) -> io::Result<Option<Sample>> {
        let mut state = self.shared.lock();
        loop {
            if let Some(sample) = state.recorder.ring_mut().pop() {
                return Ok(Some(sample));
            }
            if let Some(error) = state.error.take() {
                return Err(error);
            }
            if state.finished {
                return Ok(None);
            }
            state = self
                .shared
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Take the next stored sample if one is waiting.
    pub fn try_recv(&self) -> Option<Sample> {
        self.shared.lock().recorder.ring_mut().pop()
    }

    /// Samples overwritten because they were not consumed in time.
    pub fn dropped(&self) -> u64 {
        self.shared.lock().recorder.ring().dropped()
    }

    /// The source's [`overruns`](Source::overruns) as of its last frame.
    pub fn source_overruns(&self) -> u64 {
        self.shared.lock().source_overruns
    }

    /// Stop reading and take the recorder back, with any unread samples. Blocks
    /// until the source next returns.
    pub fn into_recorder(mut self) -> Recorder<C> {
        let shared = Arc::clone(&self.shared);
        let thread = self.thread.take();
        drop(self);
        if let Some(thread) = thread {
            // A panic has already been recorded by `Finish`.
            let _ = thread.join();
        }
        let shared = Arc::into_inner(shared).expect("reader thread has exited");
        shared
            .state
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
            .recorder
    }
}

impl<C: Clock> Drop for Reader<C> {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
    }
}
