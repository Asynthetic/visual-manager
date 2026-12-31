//! What a poster of each file costs: `measure FILE...`. Files are numbered and not
//! named, so that the output can be shown to others.

#[cfg(target_os = "linux")]
fn main() {
    use std::{sync::atomic::AtomicBool, time::Instant};
    use visual_manager_video_linux::{poster_observed, probe, working_bytes};

    const SIDE: u32 = 256;
    let cancelled = AtomicBool::new(false);
    println!("file size codec probe_ms poster_ms bytes reads seeks packets decoded estimate_mib");
    for (number, path) in std::env::args_os().skip(1).enumerate() {
        let start = Instant::now();
        let probe = probe(path.as_ref(), &cancelled);
        let probed = start.elapsed().as_secs_f64() * 1e3;
        let (poster, cost) = poster_observed(path.as_ref(), SIDE, &cancelled, 128 << 20, |_| {});
        let took = start.elapsed().as_secs_f64() * 1e3 - probed;
        let (what, estimate) = match (&probe, poster) {
            (Ok(probe), Ok(_)) => (
                format!("{}x{} {:?}", probe.width, probe.height, probe.codec),
                working_bytes(probe, SIDE) >> 20,
            ),
            (Err(error), _) => (format!("probe {error:?}"), 0),
            (_, Err(error)) => (format!("poster {error:?}"), 0),
        };
        println!(
            "{number} {what} {probed:.1} {took:.1} {} {} {} {} {} {estimate}",
            cost.bytes, cost.reads, cost.seeks, cost.packets, cost.decoded
        );
    }
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let peak = status.lines().find(|line| line.starts_with("VmHWM"));
    println!("{}", peak.unwrap_or("no peak"));
}

#[cfg(not(target_os = "linux"))]
fn main() {}
