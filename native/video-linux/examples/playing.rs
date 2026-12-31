//! What playing each file costs: `playing FILE...`. The file cache should have them.
//! Files are numbered and not named, so that the output can be shown to others.

#[cfg(target_os = "linux")]
fn main() {
    use std::{
        path::PathBuf,
        thread,
        time::{Duration, Instant},
    };
    use visual_manager_video_linux::player::{Options, Player};

    type Surface = Vec<u8>;
    const ROUNDS: usize = 100;

    fn open(path: PathBuf) -> Player<Surface> {
        // What the app asks for with a display of 1920 x 1080.
        let options = Options {
            max_pixel: 1920,
            turn: 0,
        };
        Player::open(path, options, |_, _, bgra| bgra)
    }

    /// Waits for the frame at the place where the player was sent.
    fn arrive(player: &mut Player<Surface>) -> bool {
        while player.advance(Instant::now()).is_none() {
            if player.failure().is_some() && player.queued() == 0 {
                return false;
            }
            thread::sleep(Duration::from_micros(50));
        }
        true
    }

    /// The median and the 95th of a hundred, in milliseconds.
    fn describe(mut times: Vec<Duration>) -> String {
        times.sort();
        let at = |part: usize| times.get(times.len() * part / 100);
        let of = |part| at(part).map_or(0.0, |time| time.as_secs_f64() * 1e3);
        format!("{:.1} {:.1}", of(50), of(95))
    }

    println!(
        "file size codec first_ms_p50 _p95 seek_ms_p50 _p95 frames_per_second \
         convert_ms_mean _most mib_per_second"
    );
    'files: for (number, path) in std::env::args_os().skip(1).enumerate() {
        let path = PathBuf::from(path);
        let mut first = Vec::new();
        for _ in 0..ROUNDS / 4 {
            let start = Instant::now();
            let mut player = open(path.clone());
            if !arrive(&mut player) {
                println!("{number} {:?}", player.failure());
                continue 'files;
            }
            first.push(start.elapsed());
            player.close().map(|thread| thread.join());
        }
        let mut player = open(path);
        arrive(&mut player);
        let Some(probe) = player.probe() else {
            continue;
        };
        let length = probe.duration.unwrap_or(Duration::from_secs(1));
        let mut seeks = Vec::new();
        for round in 0..ROUNDS {
            // Everywhere, in no order.
            let part = (round * 61 % ROUNDS) as f64 / ROUNDS as f64;
            let start = Instant::now();
            player.seek(length.mul_f64(part));
            arrive(&mut player);
            seeks.push(start.elapsed());
        }
        player.seek(Duration::ZERO);
        arrive(&mut player);
        let (before, start) = (player.stats(), Instant::now());
        // A clock that takes each frame as soon as it is there.
        let mut now = start;
        player.play(now);
        while !player.has_ended() && start.elapsed() < Duration::from_secs(5) {
            // It never runs ahead of the decoder.
            match player.queued() {
                0 => thread::sleep(Duration::from_micros(50)),
                _ => now += Duration::from_millis(1),
            }
            player.advance(now);
        }
        let (stats, took) = (player.stats(), start.elapsed().as_secs_f64());
        let shown = stats.shown - before.shown;
        println!(
            "{number} {}x{} {:?} {} {} {:.0} {:.2} {:.2} {:.0}",
            probe.width,
            probe.height,
            probe.codec,
            describe(first),
            describe(seeks),
            shown as f64 / took,
            (stats.converting - before.converting).as_secs_f64() * 1e3 / shown.max(1) as f64,
            stats.longest_conversion.as_secs_f64() * 1e3,
            (stats.read_bytes - before.read_bytes) as f64 / took / f64::from(1 << 20),
        );
        assert_eq!(stats.dropped, 0);
    }
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let peak = status.lines().find(|line| line.starts_with("VmHWM"));
    println!("{}", peak.unwrap_or("no peak"));
}

#[cfg(not(target_os = "linux"))]
fn main() {}
