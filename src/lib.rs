//! # tabletcore
//!
//! A cross-platform Rust reimplementation of the *data-integrity core* of the
//! original Wacom TabletIntegration project. It carries over exactly two
//! guarantees from the 2010 Windows/MATLAB original and discards everything
//! else (shared memory, the Windows mutex, the byte-offset layout, the
//! `FILE*`-in-shmem hack, the drain thread, the 11-double row, the `-v4` .mat
//! output, and the `Paradigm_Name.m` polling channel — all artifacts of the
//! old stack).
//!
//! ## Preserved guarantees
//! 1. **Dual-clock timestamps** — every stored sample carries a *source* clock
//!    (from the input backend, e.g. evdev `input_event.time`) and a *host
//!    ingest* clock captured at enqueue relative to a session epoch.
//! 2. **Source-time decimation** — a sample is stored only if its source
//!    timestamp exceeds the last *stored* sample's source timestamp by a
//!    configured interval (default 10 ms, strict), and the reference advances
//!    only on a successful store.

pub mod clock;
pub mod decimate;
pub mod reader;
pub mod recorder;
pub mod ring;
pub mod sample;
pub mod source;

#[cfg(target_os = "linux")]
pub mod evdev_source;

// Compile and run the README's Rust examples as doctests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

#[cfg(test)]
mod tests {
    use crate::clock::{ManualClock, MonotonicClock, Session};
    use crate::decimate::{DEFAULT_MIN_INTERVAL, DecimationGate, Decision};
    use crate::recorder::{Outcome, Recorder};
    use crate::ring::SampleRing;
    use crate::sample::{PenButtons, PenPayload};
    use crate::source::{ReplaySource, Source, SourceFrame};
    use std::time::Duration;

    fn payload() -> PenPayload {
        PenPayload {
            x: 1,
            y: 2,
            pressure: 3,
            tilt_x: None,
            tilt_y: None,
            distance: None,
            buttons: PenButtons::default(),
        }
    }

    fn frame(ms: u64) -> SourceFrame {
        SourceFrame {
            source_time: Duration::from_millis(ms),
            payload: payload(),
        }
    }

    // ----- Guarantee #2: decimation ---------------------------------------

    #[test]
    fn gate_admits_first_sample_always() {
        let mut g = DecimationGate::default_interval();
        assert_eq!(g.admit(Duration::from_millis(0)), Decision::Admit);
    }

    #[test]
    fn gate_is_strict_greater_than_last_plus_interval() {
        let mut g = DecimationGate::new(Duration::from_millis(10));
        assert_eq!(g.admit(Duration::from_millis(0)), Decision::Admit);
        g.commit();
        assert_eq!(g.admit(Duration::from_millis(10)), Decision::Reject);
        assert_eq!(g.admit(Duration::from_millis(11)), Decision::Admit);
    }

    #[test]
    fn gate_reference_advances_only_on_commit() {
        let mut g = DecimationGate::new(Duration::from_millis(10));
        assert_eq!(g.admit(Duration::from_millis(0)), Decision::Admit);
        g.commit();
        assert_eq!(g.last_stored(), Some(Duration::from_millis(0)));

        assert_eq!(g.admit(Duration::from_millis(20)), Decision::Admit);
        g.abort();
        assert_eq!(g.last_stored(), Some(Duration::from_millis(0)));

        assert_eq!(g.admit(Duration::from_millis(11)), Decision::Admit);
    }

    #[test]
    fn gate_uses_source_time_not_call_order() {
        let mut g = DecimationGate::new(Duration::from_millis(10));
        g.admit(Duration::from_millis(100));
        g.commit();
        assert_eq!(g.admit(Duration::from_millis(105)), Decision::Reject);
        assert_eq!(g.admit(Duration::from_millis(111)), Decision::Admit);
    }

    // ----- Guarantee #1: dual-clock stamping ------------------------------

    #[test]
    fn sample_carries_both_clocks_and_ingest_is_epoch_relative() {
        let clock = ManualClock::new();
        clock.set_nanos(5_000_000_000);
        let session = Session::start(clock.clone());
        let mut rec = Recorder::new(
            session,
            DecimationGate::default_interval(),
            SampleRing::new(16),
        );

        clock.set_nanos(5_250_000_000);
        let out = rec.ingest(frame(0));
        assert_eq!(out, Outcome::Stored { overran: false });

        let s = rec.ring_mut().pop().unwrap();
        assert_eq!(s.source_time, Duration::from_millis(0));
        assert_eq!(s.ingest_time, Duration::from_millis(250));
    }

    #[test]
    fn ingest_time_and_source_time_are_independent() {
        let clock = ManualClock::new();
        let session = Session::start(clock.clone());
        let mut rec = Recorder::new(
            session,
            DecimationGate::new(Duration::from_millis(10)),
            SampleRing::new(16),
        );

        clock.set_nanos(1_000_000);
        rec.ingest(frame(1000));
        clock.set_nanos(2_000_000);
        rec.ingest(frame(1020));

        let a = rec.ring_mut().pop().unwrap();
        let b = rec.ring_mut().pop().unwrap();
        assert_eq!(a.source_time, Duration::from_millis(1000));
        assert_eq!(a.ingest_time, Duration::from_millis(1));
        assert_eq!(b.source_time, Duration::from_millis(1020));
        assert_eq!(b.ingest_time, Duration::from_millis(2));
    }

    // ----- Ring overrun ----------------------------------------------------

    #[test]
    fn ring_overwrites_oldest_and_counts_drops() {
        let mut r = SampleRing::new(2);
        let mk = |t| crate::sample::Sample {
            source_time: Duration::from_millis(t),
            ingest_time: Duration::ZERO,
            payload: payload(),
        };
        assert!(!r.push(mk(0)));
        assert!(!r.push(mk(1)));
        assert!(r.push(mk(2)));
        assert_eq!(r.dropped(), 1);
        assert_eq!(r.len(), 2);
        assert_eq!(r.pop().unwrap().source_time, Duration::from_millis(1));
        assert_eq!(r.pop().unwrap().source_time, Duration::from_millis(2));
    }

    // ----- End-to-end via ReplaySource ------------------------------------

    #[test]
    fn pipeline_decimates_a_dense_stream_to_the_interval() {
        let frames: Vec<_> = (0..100).map(frame).collect();
        let mut source = ReplaySource::new(frames);
        let session = Session::start(MonotonicClock::new());
        let mut rec = Recorder::new(
            session,
            DecimationGate::new(DEFAULT_MIN_INTERVAL),
            SampleRing::new(1024),
        );

        let mut stored = 0;
        let mut decimated = 0;
        while let Some(outcome) = rec.run_once(&mut source).unwrap() {
            match outcome {
                Outcome::Stored { .. } => stored += 1,
                Outcome::Decimated => decimated += 1,
            }
        }
        assert_eq!(stored + decimated, 100);
        let mut samples = Vec::new();
        while let Some(s) = rec.ring_mut().pop() {
            samples.push(s.source_time);
        }
        for w in samples.windows(2) {
            assert!(w[1] > w[0] + Duration::from_millis(10));
        }
        assert_eq!(samples[0], Duration::from_millis(0));
    }

    // ----- Source changes and button edges --------------------------------

    fn recorder() -> Recorder<MonotonicClock> {
        Recorder::new(
            Session::start(MonotonicClock::new()),
            DecimationGate::default_interval(),
            SampleRing::new(16),
        )
    }

    fn touching(ms: u64) -> SourceFrame {
        let mut f = frame(ms);
        f.payload.buttons.touch = true;
        f
    }

    #[test]
    fn reset_source_accepts_a_restarted_clock() {
        let mut rec = recorder();
        rec.ingest(frame(5000));
        assert_eq!(rec.ingest(frame(0)), Outcome::Decimated);
        rec.reset_source();
        assert_eq!(rec.ingest(frame(0)), Outcome::Stored { overran: false });
    }

    #[test]
    fn button_changes_are_decimated_unless_asked_for() {
        let mut rec = recorder();
        rec.ingest(frame(0));
        assert_eq!(rec.ingest(touching(1)), Outcome::Decimated);
    }

    #[test]
    fn kept_button_changes_cover_press_and_release() {
        let stored = Outcome::Stored { overran: false };
        let mut rec = recorder().keep_button_changes();
        rec.ingest(frame(0));
        assert_eq!(rec.ingest(touching(1)), stored);
        assert_eq!(rec.ingest(touching(2)), Outcome::Decimated);
        assert_eq!(rec.ingest(frame(3)), stored);
        // The forced store moved the reference: 3 + 10 is still too soon.
        assert_eq!(rec.ingest(frame(13)), Outcome::Decimated);
    }

    // ----- Reader thread ----------------------------------------------------

    #[test]
    fn reader_delivers_everything_then_ends() {
        let source = ReplaySource::new(vec![frame(0), frame(20), frame(40)]);
        let reader = crate::reader::spawn(recorder(), source).unwrap();
        let mut times = Vec::new();
        while let Some(s) = reader.recv().unwrap() {
            times.push(s.source_time.as_millis());
        }
        assert_eq!(times, [0, 20, 40]);
    }

    struct Failing(Option<SourceFrame>);

    impl Source for Failing {
        fn next_frame(&mut self) -> std::io::Result<Option<SourceFrame>> {
            self.0
                .take()
                .map(Some)
                .ok_or_else(|| std::io::Error::other("unplugged"))
        }

        fn overruns(&self) -> u64 {
            2
        }
    }

    #[test]
    fn reader_reports_a_source_error_after_the_samples_and_can_be_reused() {
        let reader = crate::reader::spawn(recorder(), Failing(Some(frame(5000)))).unwrap();
        assert!(reader.recv().unwrap().is_some());
        assert_eq!(reader.recv().unwrap_err().to_string(), "unplugged");
        assert!(reader.recv().unwrap().is_none());
        assert_eq!(reader.source_overruns(), 2);

        let source = ReplaySource::new(vec![frame(0)]);
        let reader = crate::reader::spawn(reader.into_recorder(), source).unwrap();
        assert!(reader.recv().unwrap().is_some());
    }

    struct Panicking;

    impl Source for Panicking {
        fn next_frame(&mut self) -> std::io::Result<Option<SourceFrame>> {
            panic!("source panicked on purpose");
        }
    }

    #[test]
    fn reader_does_not_hang_if_the_source_panics() {
        let reader = crate::reader::spawn(recorder(), Panicking).unwrap();
        assert!(reader.recv().is_err());
    }

    #[test]
    fn replay_source_reports_end_of_stream() {
        let mut source = ReplaySource::new(vec![frame(0)]);
        assert!(source.next_frame().unwrap().is_some());
        assert!(source.next_frame().unwrap().is_none());
    }
}
