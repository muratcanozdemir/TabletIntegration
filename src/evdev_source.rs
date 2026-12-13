//! evdev-backed [`Source`] — the first real hardware backend.
//!
//! You do not write a tablet driver. The in-tree kernel `wacom` driver (and
//! `input-wacom` for newer hardware) already puts the tablet into its rich mode
//! and exposes pen data as standard evdev events on `/dev/input/eventN`:
//! `ABS_X`, `ABS_Y`, `ABS_PRESSURE`, `ABS_TILT_X/Y`, `ABS_DISTANCE`, and the
//! `BTN_TOOL_PEN` / `BTN_TOUCH` / `BTN_STYLUS` keys. This source consumes that
//! stream.
//!
//! ## Frame assembly
//!
//! evdev delivers one axis/key change per `InputEvent`; a complete "reading" is
//! terminated by `SYN_REPORT`. So we accumulate axis and button state across
//! events and emit a [`SourceFrame`] at each `SYN_REPORT`, timestamped with the
//! kernel event time of the syn event. One read can return several frames, so
//! every frame in a batch is queued and the queue is emptied before the next
//! (blocking) read.
//!
//! The kernel only reports changes, so the current key and axis values are read
//! from the device when the source is created. Without that, a pen already in
//! proximity would be ignored until it left and came back.
//!
//! ## Proximity gate
//!
//! `BTN_TOOL_PEN` is non-zero while a tool is in proximity and 0 when it
//! leaves. While it is 0, `ABS_*` values may be stale, so we suppress frame
//! emission entirely until the pen returns to proximity. This is why the trait
//! contract says a source must not emit out-of-proximity frames — the rule
//! lives here, where the backend semantics are known.
//!
//! Linux-only; the module is compiled out elsewhere.
#![cfg(target_os = "linux")]

use crate::sample::{PenButtons, PenPayload};
use crate::source::{Source, SourceFrame};
use evdev::{AbsoluteAxisCode, Device, EventSummary, InputEvent, KeyCode, SynchronizationCode};
use std::collections::VecDeque;
use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime};

/// Mutable pen state accumulated across evdev events between `SYN_REPORT`s.
#[derive(Debug, Clone, Copy, Default)]
struct PenState {
    x: i32,
    y: i32,
    pressure: i32,
    tilt_x: Option<i32>,
    tilt_y: Option<i32>,
    distance: Option<i32>,
    buttons: PenButtons,
}

impl PenState {
    fn to_payload(self) -> PenPayload {
        PenPayload {
            x: self.x,
            y: self.y,
            pressure: self.pressure,
            tilt_x: self.tilt_x,
            tilt_y: self.tilt_y,
            distance: self.distance,
            buttons: self.buttons,
        }
    }
}

/// Turns a stream of evdev events into pen frames. Kept apart from the device
/// so frame assembly can be tested without hardware.
#[derive(Debug, Default)]
struct FrameAssembler {
    state: PenState,
    /// Source-clock origin: kernel timestamp of the first emitted frame. All
    /// emitted `source_time` values are relative to this, keeping the source
    /// clock's zero at session-ish start rather than the Unix epoch.
    origin: Option<SystemTime>,
    /// Completed frames not yet handed to the caller, oldest first.
    ready: VecDeque<SourceFrame>,
}

impl FrameAssembler {
    fn set_axis(&mut self, code: AbsoluteAxisCode, value: i32) {
        let state = &mut self.state;
        match code {
            AbsoluteAxisCode::ABS_X => state.x = value,
            AbsoluteAxisCode::ABS_Y => state.y = value,
            AbsoluteAxisCode::ABS_PRESSURE => state.pressure = value,
            AbsoluteAxisCode::ABS_TILT_X => state.tilt_x = Some(value),
            AbsoluteAxisCode::ABS_TILT_Y => state.tilt_y = Some(value),
            AbsoluteAxisCode::ABS_DISTANCE => state.distance = Some(value),
            _ => {}
        }
    }

    fn set_key(&mut self, code: KeyCode, down: bool) {
        let buttons = &mut self.state.buttons;
        match code {
            KeyCode::BTN_TOOL_PEN => buttons.tool_pen = down,
            KeyCode::BTN_TOUCH => buttons.touch = down,
            KeyCode::BTN_STYLUS => buttons.stylus = down,
            KeyCode::BTN_STYLUS2 => buttons.stylus2 = down,
            _ => {}
        }
    }

    fn push(&mut self, event: InputEvent) {
        match event.destructure() {
            EventSummary::AbsoluteAxis(_, code, value) => self.set_axis(code, value),
            EventSummary::Key(_, code, value) => self.set_key(code, value != 0),
            EventSummary::Synchronization(_, SynchronizationCode::SYN_REPORT, _) => {
                // Frame boundary. Emit only while the pen is in proximity;
                // otherwise the accumulated ABS values are potentially stale
                // and must be suppressed. The `if` is kept explicit (not folded
                // into the match) so this rationale stays attached to the check.
                #[allow(clippy::collapsible_match)]
                if self.state.buttons.tool_pen {
                    let source_time = self.source_time(event.timestamp());
                    self.ready.push_back(SourceFrame {
                        source_time,
                        payload: self.state.to_payload(),
                    });
                }
            }
            _ => {}
        }
    }

    /// Convert a kernel event timestamp to source-relative time, fixing the
    /// origin on first use.
    fn source_time(&mut self, ts: SystemTime) -> Duration {
        let origin = *self.origin.get_or_insert(ts);
        // Kernel event times are monotonic-ish within a device; if a stamp ever
        // precedes the origin, clamp to zero rather than panic on the SystemTime
        // subtraction.
        ts.duration_since(origin).unwrap_or(Duration::ZERO)
    }
}

/// A [`Source`] reading pen frames from an evdev device.
pub struct EvdevSource {
    device: Device,
    assembler: FrameAssembler,
}

impl EvdevSource {
    /// Open a specific event device, e.g. `/dev/input/event5`. Use
    /// [`find_pen`](Self::find_pen) to locate the pen device automatically.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let device = Device::open(path)?;
        Self::from_device(device)
    }

    /// Wrap an already opened device, reading its current key and axis values.
    pub fn from_device(device: Device) -> io::Result<Self> {
        let mut assembler = FrameAssembler::default();
        for key in device.get_key_state()?.iter() {
            assembler.set_key(key, true);
        }
        if let Some(axes) = device.supported_absolute_axes() {
            let values = device.get_abs_state()?;
            for axis in axes.iter() {
                assembler.set_axis(axis, values[usize::from(axis.0)].value);
            }
        }
        Ok(Self { device, assembler })
    }

    /// Enumerate input devices and return the first that looks like a tablet pen
    /// — i.e. it reports `ABS_X`, `ABS_Y`, `ABS_PRESSURE`, and `BTN_TOOL_PEN`.
    /// Returns `Ok(None)` if no such device is present.
    pub fn find_pen() -> io::Result<Option<Self>> {
        for (_path, device) in evdev::enumerate() {
            if Self::is_pen(&device) {
                return Self::from_device(device).map(Some);
            }
        }
        Ok(None)
    }

    fn is_pen(device: &Device) -> bool {
        let has_axis = |a: AbsoluteAxisCode| {
            device
                .supported_absolute_axes()
                .map(|set| set.contains(a))
                .unwrap_or(false)
        };
        let has_key = device
            .supported_keys()
            .map(|set| set.contains(KeyCode::BTN_TOOL_PEN))
            .unwrap_or(false);
        has_axis(AbsoluteAxisCode::ABS_X)
            && has_axis(AbsoluteAxisCode::ABS_Y)
            && has_axis(AbsoluteAxisCode::ABS_PRESSURE)
            && has_key
    }
}

impl Source for EvdevSource {
    fn next_frame(&mut self) -> io::Result<Option<SourceFrame>> {
        loop {
            if let Some(frame) = self.assembler.ready.pop_front() {
                return Ok(Some(frame));
            }
            // Blocks until events arrive. The whole batch is consumed here:
            // stopping partway would leave frames waiting on the next read.
            for event in self.device.fetch_events()? {
                self.assembler.push(event);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use evdev::{AbsoluteAxisEvent, KeyEvent, SynchronizationEvent};

    fn pressure(value: i32) -> InputEvent {
        *AbsoluteAxisEvent::new(AbsoluteAxisCode::ABS_PRESSURE, value)
    }

    fn proximity(value: i32) -> InputEvent {
        *KeyEvent::new(KeyCode::BTN_TOOL_PEN, value)
    }

    fn report() -> InputEvent {
        *SynchronizationEvent::new(SynchronizationCode::SYN_REPORT, 0)
    }

    fn feed(assembler: &mut FrameAssembler, events: &[InputEvent]) -> Vec<i32> {
        for &event in events {
            assembler.push(event);
        }
        assembler
            .ready
            .drain(..)
            .map(|frame| frame.payload.pressure)
            .collect()
    }

    #[test]
    fn every_frame_in_a_batch_is_queued_in_order() {
        let mut a = FrameAssembler::default();
        let batch = [
            proximity(1),
            pressure(1),
            report(),
            pressure(2),
            report(),
            pressure(3),
            report(),
        ];
        assert_eq!(feed(&mut a, &batch), [1, 2, 3]);
    }

    #[test]
    fn a_frame_split_across_batches_is_emitted_once() {
        let mut a = FrameAssembler::default();
        assert!(feed(&mut a, &[proximity(1), pressure(7)]).is_empty());
        assert_eq!(feed(&mut a, &[report()]), [7]);
    }

    #[test]
    fn nothing_is_emitted_out_of_proximity() {
        let mut a = FrameAssembler::default();
        let batch = [pressure(1), report(), proximity(1), proximity(0), report()];
        assert!(feed(&mut a, &batch).is_empty());
    }

    #[test]
    fn seeded_state_is_used_before_any_change_is_reported() {
        let mut a = FrameAssembler::default();
        a.set_key(KeyCode::BTN_TOOL_PEN, true);
        a.set_axis(AbsoluteAxisCode::ABS_X, 40);
        a.push(pressure(5));
        a.push(report());
        let frame = a.ready.pop_front().unwrap();
        assert_eq!((frame.payload.x, frame.payload.pressure), (40, 5));
        assert_eq!(frame.payload.tilt_x, None);
    }
}
