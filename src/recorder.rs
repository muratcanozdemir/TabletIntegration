//! The recording pipeline: the one place all three guarantees meet.
//!
//! For each frame from the source:
//! 1. Ask the [`DecimationGate`] whether to admit it, gating on the frame's
//!    **source** time (guarantee #2).
//! 2. If admitted, capture the host **ingest** timestamp from the session clock
//!    and build a [`Sample`] carrying both clocks (guarantee #1).
//! 3. Push into the [`SampleRing`]; on success, `commit` the gate so its
//!    reference advances only for stored samples (guarantee #2, property #3).
//!
//! The ingest stamp is taken *after* admission and immediately before the push,
//! which is the closest analog to the original capturing the host time inside
//! the write lock. A rejected sample costs no ingest stamp and does not perturb
//! the gate.

use crate::clock::{Clock, Session};
use crate::decimate::{DecimationGate, Decision};
use crate::ring::SampleRing;
use crate::sample::{PenButtons, Sample};
use crate::source::{Source, SourceFrame};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Sample passed the gate and was stored. `overran` is true if storing it
    /// forced an older unread sample to be dropped.
    Stored { overran: bool },
    /// Sample was decimated (too close to the previous stored sample).
    Decimated,
}

/// Owns the gate, the session clock, and the ring; turns source frames into
/// stored samples.
pub struct Recorder<C: Clock> {
    session: Session<C>,
    gate: DecimationGate,
    ring: SampleRing,
    keep_button_changes: bool,
    /// Buttons of the last stored sample.
    last_buttons: Option<PenButtons>,
}

impl<C: Clock> Recorder<C> {
    pub fn new(session: Session<C>, gate: DecimationGate, ring: SampleRing) -> Self {
        Self {
            session,
            gate,
            ring,
            keep_button_changes: false,
            last_buttons: None,
        }
    }

    /// Also store any frame whose buttons (touch, stylus) differ from the last
    /// stored sample, even inside the decimation interval. Off by default,
    /// which decimates on time alone.
    pub fn keep_button_changes(mut self) -> Self {
        self.keep_button_changes = true;
        self
    }

    /// Call before feeding frames from a different source. A new source's clock
    /// restarts at zero, so without this every frame is rejected until it
    /// passes the old source's last timestamp. Stored samples are kept.
    pub fn reset_source(&mut self) {
        self.gate.reset();
        self.last_buttons = None;
    }

    /// Process one already-obtained frame. Exposed separately from
    /// [`run_once`](Self::run_once) so tests can feed frames directly.
    pub fn ingest(&mut self, frame: SourceFrame) -> Outcome {
        let buttons = frame.payload.buttons;
        if self.gate.admit(frame.source_time) == Decision::Reject {
            let changed = self.last_buttons.is_some_and(|last| last != buttons);
            if !(self.keep_button_changes && changed) {
                return Outcome::Decimated;
            }
            self.gate.force_admit(frame.source_time);
        }
        // Guarantee #1: host ingest stamp captured here, at store time.
        let ingest_time = self.session.ingest_stamp();
        let overran = self.ring.push(Sample {
            source_time: frame.source_time,
            ingest_time,
            payload: frame.payload,
        });
        // The push cannot fail (overwrite-oldest), so the store always succeeds
        // and we always commit. If a future ring can reject a push, this is
        // where we would `abort` instead.
        self.gate.commit();
        self.last_buttons = Some(buttons);
        Outcome::Stored { overran }
    }

    /// Pull one frame from the source and process it. Returns `Ok(Some(outcome))`
    /// per frame, `Ok(None)` at end-of-stream.
    pub fn run_once(&mut self, source: &mut dyn Source) -> std::io::Result<Option<Outcome>> {
        match source.next_frame()? {
            Some(frame) => Ok(Some(self.ingest(frame))),
            None => Ok(None),
        }
    }

    pub fn ring(&self) -> &SampleRing {
        &self.ring
    }

    pub fn ring_mut(&mut self) -> &mut SampleRing {
        &mut self.ring
    }
}
