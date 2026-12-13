//! Record from the first tablet pen found and print each stored sample.
//!
//! `cargo run --example record` (needs read access to `/dev/input/event*`).

#[cfg(target_os = "linux")]
fn main() -> std::io::Result<()> {
    use tabletcore::clock::{MonotonicClock, Session};
    use tabletcore::decimate::DecimationGate;
    use tabletcore::evdev_source::EvdevSource;
    use tabletcore::reader;
    use tabletcore::recorder::Recorder;
    use tabletcore::ring::SampleRing;

    let Some(source) = EvdevSource::find_pen()? else {
        eprintln!("no tablet pen found");
        return Ok(());
    };
    let recorder = Recorder::new(
        Session::start(MonotonicClock::new()),
        DecimationGate::default_interval(),
        SampleRing::new(1024),
    )
    .keep_button_changes();

    let reader = reader::spawn(recorder, source)?;
    let mut lost = (0, 0);
    while let Some(sample) = reader.recv()? {
        let pen = sample.payload;
        println!(
            "{:?} x={} y={} pressure={} touch={}",
            sample.source_time, pen.x, pen.y, pen.pressure, pen.buttons.touch
        );
        let now = (reader.dropped(), reader.source_overruns());
        if now != lost {
            eprintln!("lost: {} samples, {} kernel overruns", now.0, now.1);
            lost = now;
        }
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("this example needs Linux (evdev)");
}
