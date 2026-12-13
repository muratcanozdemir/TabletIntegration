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
//! ## Kernel overruns
//!
//! If events are not read fast enough the kernel discards them and sends
//! `SYN_DROPPED`. Following the kernel's input documentation, everything up to
//! and including the next `SYN_REPORT` is thrown away and the current state is
//! read back from the device. No frame is made up to fill the gap; each overrun
//! is counted in [`EvdevSource::kernel_overruns`].
//!
//! The device is read through `RawDevice` for this reason: `evdev::Device`
//! handles `SYN_DROPPED` itself and inserts synthetic events.
//!
//! ## Clock
//!
//! Event timestamps are switched to `CLOCK_MONOTONIC`, so that setting the wall
//! clock cannot move source time backwards.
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
use evdev::raw_stream::RawDevice;
use evdev::{
    AbsoluteAxisCode, AttributeSetRef, EventSummary, InputEvent, KeyCode, SynchronizationCode,
};
use nix::libc;
use std::collections::VecDeque;
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

// EVIOCSCLOCKID from <linux/input.h>; `evdev` does not expose it.
nix::ioctl_write_ptr!(eviocsclockid, b'E', 0xa0, libc::c_int);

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
    /// Set from `SYN_DROPPED` until the next `SYN_REPORT`.
    discarding: bool,
    /// Number of `SYN_DROPPED` events seen.
    overruns: u64,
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

    /// Replace the pen state with values read from the device.
    fn seed(
        &mut self,
        keys: impl IntoIterator<Item = KeyCode>,
        axes: impl IntoIterator<Item = (AbsoluteAxisCode, i32)>,
    ) {
        self.state = PenState::default();
        for key in keys {
            self.set_key(key, true);
        }
        for (axis, value) in axes {
            self.set_axis(axis, value);
        }
    }

    /// Process one event. Returns `true` when an overrun has just been skipped
    /// past and the caller must [`seed`](Self::seed) from the device before
    /// pushing anything else.
    #[must_use]
    fn push(&mut self, event: InputEvent) -> bool {
        if let EventSummary::Synchronization(_, SynchronizationCode::SYN_DROPPED, _) =
            event.destructure()
        {
            self.overruns += 1;
            self.discarding = true;
            return false;
        }
        if self.discarding {
            let done = matches!(
                event.destructure(),
                EventSummary::Synchronization(_, SynchronizationCode::SYN_REPORT, _)
            );
            self.discarding = !done;
            return done;
        }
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
        false
    }

    /// Convert a kernel event timestamp to source-relative time, fixing the
    /// origin on first use.
    fn source_time(&mut self, ts: SystemTime) -> Duration {
        let origin = *self.origin.get_or_insert(ts);
        // `ts` is a monotonic reading that `evdev` wraps in a `SystemTime`; only
        // differences mean anything. Clamp rather than panic if one ever
        // precedes the origin.
        ts.duration_since(origin).unwrap_or(Duration::ZERO)
    }
}

/// An input device that looks like a tablet pen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PenDevice {
    pub path: PathBuf,
    pub name: Option<String>,
}

/// A [`Source`] reading pen frames from an evdev device.
pub struct EvdevSource {
    device: RawDevice,
    assembler: FrameAssembler,
}

impl EvdevSource {
    /// Open a specific event device, e.g. `/dev/input/event5`. Use
    /// [`find_pen`](Self::find_pen) to locate the pen device automatically.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let device = RawDevice::open(path)?;
        Self::from_device(device)
    }

    /// Wrap an already opened device: switch its timestamps to the monotonic
    /// clock and read its current key and axis values.
    pub fn from_device(device: RawDevice) -> io::Result<Self> {
        let clock: libc::c_int = libc::CLOCK_MONOTONIC;
        // SAFETY: the descriptor is open for the lifetime of `device`, and the
        // kernel only reads one `int` through the pointer.
        unsafe { eviocsclockid(device.as_raw_fd(), &clock) }?;
        let mut assembler = FrameAssembler::default();
        seed_from(&device, &mut assembler)?;
        Ok(Self { device, assembler })
    }

    /// Times the kernel reported discarding events because they were not read
    /// fast enough. Each one is a gap of unknown length in the frames.
    pub fn kernel_overruns(&self) -> u64 {
        self.assembler.overruns
    }

    /// List every device that looks like a tablet pen — i.e. it reports
    /// `ABS_X`, `ABS_Y`, `ABS_PRESSURE`, and `BTN_TOOL_PEN` — ordered by event
    /// number.
    ///
    /// Fails with `PermissionDenied` if no pen was found but some devices could
    /// not be opened, since one of those may be the tablet.
    pub fn list_pens() -> io::Result<Vec<PenDevice>> {
        let mut nodes = Vec::new();
        for entry in std::fs::read_dir("/dev/input")? {
            let path = entry?.path();
            if let Some(number) = event_number(&path) {
                nodes.push((number, path));
            }
        }
        nodes.sort();
        collect_pens(nodes.into_iter().map(|(_, path)| path), |path| {
            let device = RawDevice::open(path)?;
            Ok(Self::is_pen(&device).then(|| PenDevice {
                path: path.to_owned(),
                name: device.name().map(str::to_owned),
            }))
        })
    }

    /// Open the first of [`list_pens`](Self::list_pens). Returns `Ok(None)` if
    /// there is no pen device.
    pub fn find_pen() -> io::Result<Option<Self>> {
        match Self::list_pens()?.first() {
            Some(pen) => Self::open(&pen.path).map(Some),
            None => Ok(None),
        }
    }

    fn is_pen(device: &RawDevice) -> bool {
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

/// The `N` of an `eventN` device node.
fn event_number(path: &Path) -> Option<u32> {
    path.file_name()?
        .to_str()?
        .strip_prefix("event")?
        .parse()
        .ok()
}

/// Probe each node, skipping ones that fail, but report permission failures
/// when they may be the reason nothing was found.
fn collect_pens(
    paths: impl Iterator<Item = PathBuf>,
    mut probe: impl FnMut(&Path) -> io::Result<Option<PenDevice>>,
) -> io::Result<Vec<PenDevice>> {
    let mut pens = Vec::new();
    let mut denied = 0;
    for path in paths {
        match probe(&path) {
            Ok(pen) => pens.extend(pen),
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => denied += 1,
            Err(_) => {}
        }
    }
    if pens.is_empty() && denied > 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("no readable pen device; {denied} input devices could not be opened"),
        ));
    }
    Ok(pens)
}

/// Load the device's current key and axis values into the assembler.
fn seed_from(device: &RawDevice, assembler: &mut FrameAssembler) -> io::Result<()> {
    let keys = device.get_key_state()?;
    let values = device.get_abs_state()?;
    let axes = device
        .supported_absolute_axes()
        .into_iter()
        .flat_map(AttributeSetRef::iter)
        .map(|axis| (axis, values[usize::from(axis.0)].value));
    assembler.seed(keys.iter(), axes);
    Ok(())
}

impl Source for EvdevSource {
    fn overruns(&self) -> u64 {
        self.kernel_overruns()
    }

    fn next_frame(&mut self) -> io::Result<Option<SourceFrame>> {
        loop {
            if let Some(frame) = self.assembler.ready.pop_front() {
                return Ok(Some(frame));
            }
            // Blocks until events arrive. The whole batch is consumed here:
            // stopping partway would leave frames waiting on the next read.
            let events: Vec<InputEvent> = self.device.fetch_events()?.collect();
            for event in events {
                if self.assembler.push(event) {
                    seed_from(&self.device, &mut self.assembler)?;
                }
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
            assert!(!assembler.push(event), "unexpected resync request");
        }
        assembler
            .ready
            .drain(..)
            .map(|frame| frame.payload.pressure)
            .collect()
    }

    #[test]
    fn permission_errors_surface_only_when_no_pen_is_found() {
        let denied = || io::Error::from(io::ErrorKind::PermissionDenied);
        let pen = PenDevice {
            path: "b".into(),
            name: None,
        };
        let paths = || ["a", "b"].into_iter().map(PathBuf::from);

        let found = collect_pens(paths(), |path| match path.to_str() {
            Some("a") => Err(denied()),
            _ => Ok(Some(pen.clone())),
        });
        assert_eq!(found.unwrap(), std::slice::from_ref(&pen));

        let none = collect_pens(paths(), |_| Err(denied()));
        assert_eq!(none.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert!(collect_pens(paths(), |_| Ok(None)).unwrap().is_empty());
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
        a.seed([KeyCode::BTN_TOOL_PEN], [(AbsoluteAxisCode::ABS_X, 40)]);
        assert!(!a.push(pressure(5)));
        assert!(!a.push(report()));
        let frame = a.ready.pop_front().unwrap();
        assert_eq!((frame.payload.x, frame.payload.pressure), (40, 5));
        assert_eq!(frame.payload.tilt_x, None);
    }

    #[test]
    fn an_overrun_discards_the_partial_packet_and_asks_for_a_resync() {
        let mut a = FrameAssembler::default();
        assert_eq!(feed(&mut a, &[proximity(1), pressure(1), report()]), [1]);

        let dropped = *SynchronizationEvent::new(SynchronizationCode::SYN_DROPPED, 0);
        assert!(!a.push(dropped));
        assert!(!a.push(pressure(99)));
        assert!(a.push(report()));
        assert!(a.ready.is_empty());
        assert_eq!(a.overruns, 1);

        a.seed(
            [KeyCode::BTN_TOOL_PEN],
            [(AbsoluteAxisCode::ABS_PRESSURE, 3)],
        );
        assert_eq!(feed(&mut a, &[report()]), [3]);
    }
}
