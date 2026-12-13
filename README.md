# tabletcore

A cross-platform Rust library for the data-integrity core of tablet sample
recording. It is a reimplementation of the recording guarantees from an older
Windows/MATLAB Wacom integration, keeping the two properties that mattered and
discarding the platform machinery that carried them.

This crate does **not** implement a tablet driver. On Linux the kernel's
`wacom` / `input-wacom` drivers already expose pen data through evdev; this
library consumes that stream. The input side is abstracted behind a trait, so
other backends (a replay log, a future Windows or macOS shim) plug in without
touching the core.

## What it guarantees

Two properties are preserved verbatim from the original design. Everything else
about the original — shared memory, a Windows mutex, a hand-computed byte-offset
layout, a `FILE*` smuggled through shared memory, a background drain thread, a
fixed 11-double row, `-v4` `.mat` output, and a filesystem-polling control
channel — was an artifact of the 2010 stack and is gone.

### 1. Dual-clock timestamps

Every stored sample carries two independent timestamps:

- **Source time** — supplied by the input backend at sample origin. For the
  evdev backend this derives from the kernel's `input_event` timestamp, i.e.
  when the kernel observed the event. It is expressed relative to the source's
  own origin (the first event seen).
- **Ingest time** — captured by *this* recorder at the moment the sample is
  enqueued, from a monotonic host clock, expressed relative to a session epoch
  fixed at recording start.

The two are kept distinct on purpose. Source time reflects hardware/kernel
observation; ingest time reflects when the recorder saw it. Clock skew,
buffering latency, and dropped-frame gaps are only recoverable if both are
retained. See `sample.rs` and `clock.rs`.

### 2. Source-time decimation

A sample is stored only if its **source** timestamp exceeds the last *stored*
sample's source timestamp by at least a configured interval (default 10 ms,
strict `>`). Three details are load-bearing and reproduced exactly:

1. The comparison is on the source clock, never the host clock.
2. It is strict: exactly `last + interval` is rejected.
3. The reference advances **only when a sample is actually stored**. A sample
   that passes the gate but fails to store must not move the reference forward.

This mirrors the original's `pkTime > LastWacomTimestamp + MIN_INTERVAL` with
`LastWacomTimestamp` advancing only on a successful write. The gate exposes
`admit` / `commit` / `abort` so the caller stores between admit and commit,
keeping property 3 intact without the gate needing to know about the buffer.
See `decimate.rs`.

## Architecture

```text
Source ──frames──▶ Recorder ──▶ DecimationGate (source-time admission)
                       │
                       ├─ Session/Clock  (host ingest timestamp at enqueue)
                       │
                       └──▶ SampleRing   (bounded, overwrite-oldest, counted)
```

| Module            | Responsibility                                              |
|-------------------|-------------------------------------------------------------|
| `clock`           | Host monotonic clock trait; session epoch; a manual test clock |
| `sample`          | The stored sample and its pen payload                       |
| `ring`            | Bounded ring buffer, overwrite-oldest with a drop counter   |
| `decimate`        | Source-time decimation gate (`admit`/`commit`/`abort`)      |
| `source`          | The `Source` trait seam + an in-memory `ReplaySource`       |
| `evdev_source`    | Real evdev backend (Linux only, compiled out elsewhere)     |
| `recorder`        | Wires source → gate → dual-clock stamp → ring               |
| `reader`          | Runs a source on its own thread and hands samples out       |

### Ring overrun policy

When the ring is full, the oldest unread sample is overwritten and a drop
counter is incremented. This keeps the input path non-blocking (matching the
original's intent) but makes loss visible: a non-zero `dropped()` means the
consumer fell behind. It is the in-process analog of evdev's own `SYN_DROPPED`.

### Cross-platform boundary

The core (clock, sample, ring, decimate, recorder, source) is pure `std` and
builds everywhere. `evdev` is declared as a Linux-only dependency, so on macOS
and Windows the evdev backend and its entire dependency tree are absent from the
build — the same `cargo test` invocation exercises core-only there and the full
core-plus-evdev build on Linux. The CI matrix checks all three.

## Using it

```rust
use tabletcore::clock::{MonotonicClock, Session};
use tabletcore::decimate::DecimationGate;
use tabletcore::reader;
use tabletcore::recorder::Recorder;
use tabletcore::ring::SampleRing;
use tabletcore::source::ReplaySource;

fn main() -> std::io::Result<()> {
    let recorder = Recorder::new(
        Session::start(MonotonicClock::new()),
        DecimationGate::default_interval(), // 10 ms
        SampleRing::new(1024),
    );

    // Any `Source` works; on Linux, `EvdevSource::find_pen` locates a tablet.
    let reader = reader::spawn(recorder, ReplaySource::new(Vec::new()))?;
    while let Some(sample) = reader.recv()? {
        println!("{sample:?}");
    }
    Ok(())
}
```

[`examples/record.rs`](examples/record.rs) records from a real pen:

```sh
cargo run --example record
```

`Recorder::keep_button_changes` additionally stores any frame whose touch or
stylus buttons changed, even inside the decimation interval. It is off by
default. After a device reconnects, call `reader::spawn` again with the recorder
from `into_recorder`, or call `Recorder::reset_source` if you drive the recorder
yourself. Source timestamps restart at zero; ingest timestamps carry on.

## Status

- The core modules and the decimation/timestamp guarantees are covered by unit
  tests and an end-to-end pipeline test (`cargo test`).
- The evdev backend's frame assembly (accumulating `EV_ABS`/`EV_KEY` events and
  emitting at `SYN_REPORT`, gated on `BTN_TOOL_PEN`) is unit tested on Linux.
  Reading from a device is not covered by `cargo test`, and the backend has not
  been exercised against physical hardware.
- Kernel-side event loss (`SYN_DROPPED`) is counted in
  `EvdevSource::kernel_overruns()`. The partial packet is discarded and state is
  read back from the device; no samples are synthesised.
- Source timestamps come from `CLOCK_MONOTONIC`.

### Deferred by scope

Persistence format (the original `.mat` output is not reimplemented) and the
consumer/experiment loop and its IPC are open. Stopping a reader thread takes
effect only when its source next returns.

The original Windows/MATLAB implementation is kept at the
[`legacy-windows-impl`](https://github.com/muratcanozdemir/TabletIntegration/tree/legacy-windows-impl)
tag.

## Building

```sh
cargo build          # core + evdev on Linux; core-only on macOS/Windows
cargo test           # unit tests and the README example
cargo clippy --all-targets -- -D warnings
cargo fmt --all -- --check
```

MSRV is 1.85 (the floor for the 2024 edition).

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your
option.
