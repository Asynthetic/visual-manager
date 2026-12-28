//! Written by a reviewer of the preview scheduler to break it, independently of
//! `revisions.rs`. `play` makes up a history of a file that changes, is put back and
//! fails, with jobs that begin, read and return in any order. Once the file rests,
//! the scheduler has to settle, and not on anything that was there before.
//!
//! Every failure names its seed. To see its history, with `FAULTS` and `GOOD` as in
//! the call of `hunt`:
//!
//! ```sh
//! SEED=1 FAULTS=2 GOOD=1 cargo test --test freshness -- --ignored --nocapture trace
//! ```
//!
//! `OFFSET` makes the tests use other seeds.

use std::{
    collections::{BTreeMap, VecDeque},
    sync::atomic::Ordering,
    time::Duration,
};
use visual_manager_core::{
    geometry::Turn,
    identity::{AssetId, Catalog, Fingerprint, Locator, Observation, Reconciled},
};

const MIB: u64 = 1 << 20;
fn asset() -> AssetId {
    match Catalog::default().observe(Observation {
        locator: Locator::new("/a".into()),
        file_key: None,
        revision: None,
    }) {
        Reconciled::New { id, .. } => id,
        _ => panic!(),
    }
}
fn fp(rev: u64) -> Fingerprint {
    Fingerprint {
        volume: 1,
        file: 1,
        size: 1,
        modified_ns: rev.into(),
        changed_ns: 0,
    }
}

use visual_manager_core::previews::{
    Demand, Failure, Job, Limits, Outcome, Previews, Shown, Source, Work,
};
type P = Previews<Img, Shown>;
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Img {
    rev: u64,
    side: u32,
}
const LIMITS: Limits = Limits {
    held_bytes: 256 * MIB,
    working_bytes: 256 * MIB,
    jobs: 6,
    threads: 12,
    upload_bytes: 80 * MIB,
    parked_bytes: 48 * MIB,
    patience: Duration::from_secs(600),
};
fn source(rev: u64) -> Source {
    Source {
        width: 3000,
        height: 2000,
        fingerprint: fp(rev),
        decode_mib: [1; 9],
    }
}
fn d(asset: Shown, pixels: f64) -> Demand<Shown> {
    Demand {
        asset,
        pixels,
        distance: 0.,
        selected: false,
        visible: true,
    }
}
/// The file at one moment.
#[derive(Clone, Copy, Debug, PartialEq)]
struct World {
    rev: u64,
    probe: Option<Failure>,
    decode: Option<Failure>,
    /// Only from this size on.
    from: u32,
}
const GOOD: fn(u64) -> World = |rev| World {
    rev,
    probe: None,
    decode: None,
    from: 0,
};
fn read(job: &Job<Shown>, w: World, cached: bool) -> Outcome<Img> {
    let image = |side| Img { rev: w.rev, side };
    if let Some(f) = w.probe {
        return Outcome::Failed(f);
    }
    match job.work {
        Work::Probe if job.source.is_some_and(|s| s.fingerprint == fp(w.rev)) => Outcome::Unchanged,
        Work::Probe if cached => {
            let side = job.side.min(256);
            Outcome::Found {
                source: source(w.rev),
                side,
                bytes: 100,
                preview: image(side),
            }
        }
        Work::Probe => Outcome::Probed(source(w.rev)),
        Work::Load(side) if cached => Outcome::Decoded {
            fingerprint: fp(w.rev),
            bytes: 100,
            preview: image(side),
        },
        Work::Load(_) => Outcome::Missing,
        Work::Decode(side) => match w.decode {
            Some(f) if side >= w.from => Outcome::Failed(f),
            _ => Outcome::Decoded {
                fingerprint: fp(w.rev),
                bytes: 100,
                preview: image(side),
            },
        },
    }
}
fn frame(p: &mut P, wanted: &[Demand<Shown>]) {
    let new: Vec<_> = wanted
        .iter()
        .map(|d| d.asset)
        .filter(|&s| !p.knows(s))
        .collect();
    for s in new {
        for o in s.others() {
            p.adopt(s, o, MIB, |i| *i);
        }
    }
    p.want(wanted.iter().copied());
}
fn complete(p: &mut P, job: &Job<Shown>, o: Outcome<Img>) -> bool {
    p.complete(job.id, o)
}
fn pair() -> [Shown; 2] {
    let asset = asset();
    [Turn::None, Turn::Right].map(|turn| Shown { asset, turn })
}

/// Fixed latency: jobs return in the order they began, as many run as may, exactly
/// like `load_previews`: each return dispatches again. Nothing ever changes.
fn steady(
    w: World,
    turns: usize,
    workers: usize,
    pixels: f64,
    first_cached: bool,
    most: usize,
) -> (usize, bool) {
    let asset = asset();
    let wanted: Vec<_> = Turn::ALL
        .into_iter()
        .take(turns)
        .map(|turn| d(Shown { asset, turn }, pixels))
        .collect();
    let mut p = P::new(Limits {
        jobs: workers,
        ..LIMITS
    });
    frame(&mut p, &wanted);
    let mut running: VecDeque<Vec<Job<Shown>>> = VecDeque::new();
    let mut count = 0;
    loop {
        loop {
            let jobs = p.dispatch_batch();
            if jobs.is_empty() {
                break;
            }
            count += jobs.len();
            running.push_back(jobs);
        }
        let Some(batch) = running.pop_front() else {
            break;
        };
        p.pace(batch.len(), Duration::from_micros(20));
        let mut changed = false;
        for job in batch {
            let o = read(&job, w, first_cached);
            changed |= complete(&mut p, &job, o);
        }
        if changed {
            frame(&mut p, &wanted);
        }
        if count > most {
            return (count, false);
        }
    }
    (count, p.is_settled())
}
#[test]
fn steady_files_settle() {
    let mut bad = vec![];
    for (name, w) in [
        ("good", GOOD(1)),
        (
            "probe unavailable",
            World {
                probe: Some(Failure::Unavailable),
                decode: None,
                ..GOOD(1)
            },
        ),
        (
            "probe changing",
            World {
                probe: Some(Failure::Changing),
                decode: None,
                ..GOOD(1)
            },
        ),
        (
            "probe corrupt",
            World {
                probe: Some(Failure::Corrupt),
                decode: None,
                ..GOOD(1)
            },
        ),
        (
            "decode unavailable",
            World {
                probe: None,
                decode: Some(Failure::Unavailable),
                ..GOOD(1)
            },
        ),
        (
            "decode changing",
            World {
                probe: None,
                decode: Some(Failure::Changing),
                ..GOOD(1)
            },
        ),
        (
            "decode crashed",
            World {
                probe: None,
                decode: Some(Failure::Crashed),
                ..GOOD(1)
            },
        ),
        (
            "decode corrupt",
            World {
                probe: None,
                decode: Some(Failure::Corrupt),
                ..GOOD(1)
            },
        ),
    ] {
        for turns in 1..=4 {
            for workers in [1, 2, 3, 6] {
                for cached in [false, true] {
                    let (jobs, settled) = steady(w, turns, workers, 500., cached, 20_000);
                    if !settled || jobs > 100 {
                        bad.push(format!("{name}: turns {turns} workers {workers} cached {cached}: {jobs} jobs, settled {settled}"));
                    }
                }
            }
        }
    }
    println!("{}", bad.join("\n"));
    assert!(bad.is_empty(), "{} never end", bad.len());
}
/// The probe of the corrupt old file, and a later one that is no longer wanted when it returns.
#[test]
fn abandoned_newer_success_after_failure() {
    for failure in [Failure::Corrupt, Failure::Unsupported] {
        let [a, b] = pair();
        let mut p = P::new(LIMITS);
        frame(&mut p, &[d(a, 100.), d(b, 100.)]);
        let old = p.dispatch().unwrap();
        let new = p.dispatch().unwrap();
        // `old` read rev 1, then the file was replaced, then `new` began to read.
        frame(&mut p, &[d(old.asset, 100.)]);
        complete(&mut p, &old, Outcome::Failed(failure));
        complete(&mut p, &new, Outcome::Probed(source(2)));
        assert!(
            !p.is_settled(),
            "settled on {:?} of the old file",
            p.failure(old.asset)
        );
    }
}
/// A -> B -> A: what a decoder made of B counts against A, which a later probe found to be back.
#[test]
fn late_failure_of_b_hides_a() {
    let [a, b] = pair();
    let mut p = P::new(LIMITS);
    frame(&mut p, &[d(a, 100.)]);
    let j = p.dispatch().unwrap();
    complete(&mut p, &j, Outcome::Probed(source(1)));
    let decode = p.dispatch().unwrap();
    assert!(matches!(decode.work, Work::Decode(_)));
    // B is there now, and is corrupt. `decode` reads it. A is put back.
    p.recheck();
    frame(&mut p, &[d(a, 100.), d(b, 100.)]);
    let probe = p.dispatch().unwrap();
    assert_eq!((probe.asset, probe.work), (b, Work::Probe));
    complete(&mut p, &probe, Outcome::Unchanged);
    complete(&mut p, &decode, Outcome::Failed(Failure::Corrupt));
    assert!(
        !p.is_settled() && p.failure(b).is_none(),
        "settled {} on {:?}",
        p.is_settled(),
        p.failure(b)
    );
}
/// One turn needs a size that cannot be made, the other does not.
#[test]
fn failure_of_a_large_size_blocks_the_small_one() {
    let [a, b] = pair();
    let mut p = P::new(LIMITS);
    let wanted = [d(a, 4000.), d(b, 100.)];
    frame(&mut p, &wanted);
    let mut n = 0;
    while let Some(j) = p.dispatch() {
        n += 1;
        assert!(n < 50);
        let o = if j.work == Work::Decode(4096) {
            Outcome::Failed(Failure::Crashed)
        } else {
            read(&j, GOOD(1), false)
        };
        complete(&mut p, &j, o);
    }
    assert!(p.is_settled());
    assert!(
        p.paint(b, 100.).is_some(),
        "blank, failure {:?}",
        p.failure(b)
    );
}

/// A decoder found another revision; the probe that follows takes a while. How often is
/// the small picture turned again meanwhile?
#[test]
fn pictures_are_not_turned_again_in_every_frame() {
    let [a, b] = pair();
    let mut p = P::new(LIMITS);
    let both = [d(a, 100.), d(b, 100.)];
    frame(&mut p, &both);
    while let Some(j) = p.dispatch() {
        let o = read(&j, GOOD(1), false);
        complete(&mut p, &j, o);
    }
    let larger = [d(a, 500.), d(b, 100.)];
    frame(&mut p, &larger);
    let j = p.dispatch().unwrap();
    assert_eq!(j.work, Work::Decode(512));
    let o = read(&j, GOOD(2), false);
    complete(&mut p, &j, o);
    let slow = p.dispatch().unwrap();
    assert_eq!(slow.work, Work::Probe);
    let mut made = 0;
    for _ in 0..100 {
        for (s, o) in [(a, b), (b, a)] {
            if !p.knows(s) {
                p.adopt(s, o, MIB, |i| {
                    made += 1;
                    *i
                });
            }
        }
        p.want(larger);
        p.paint(a, 500.);
        p.paint(b, 100.);
    }
    assert!(made <= 2, "{made} copies in 100 frames");
}

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        ((self.0 >> 20) % n as u64) as usize
    }
}
struct Live {
    job: Job<Shown>,
    begun: usize,
    read: Option<Outcome<Img>>,
}
fn world(r: &mut Rng, faults: usize, old: &[World]) -> World {
    if !old.is_empty() && r.below(4) == 0 {
        return old[r.below(old.len())];
    } // put back
    let rev = old.iter().map(|w| w.rev).max().unwrap_or(0) + 1;
    let fails = [
        Failure::Unavailable,
        Failure::Changing,
        Failure::Corrupt,
        Failure::Unsupported,
        Failure::Crashed,
    ];
    let mut w = GOOD(rev);
    if faults > 0 && r.below(3) == 0 {
        let f = if faults == 1 {
            fails[2 + r.below(3)]
        } else {
            fails[r.below(5)]
        };
        if r.below(2) == 0 {
            w.probe = Some(f)
        } else {
            w.decode = Some(f);
            w.from = [0, 0, 128, 512][r.below(4)];
        }
    }
    w
}
/// Returns what went wrong.
fn play(seed: u64, faults: usize, ends_good: bool, trace: bool) -> Option<String> {
    let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let limits = Limits {
        jobs: 1 + r.below(5),
        threads: 8,
        held_bytes: [256 * MIB, 250][r.below(2)],
        ..LIMITS
    };
    let asset = asset();
    let mut p = P::new(limits);
    let mut worlds = vec![world(&mut r, faults, &[])];
    let (mut time, mut changed_at) = (1usize, 0usize);
    let mut wanted: Vec<Demand<Shown>> = vec![];
    let mut live: Vec<Live> = vec![];
    let mut informed = false; // a job begun after the last change has reported
    let pick = |r: &mut Rng| -> Vec<Demand<Shown>> {
        let px = [60., 100., 500.];
        let t: Vec<_> = Turn::ALL.into_iter().filter(|_| r.below(3) > 0).collect();
        t.into_iter()
            .map(|turn| Demand {
                visible: r.below(5) > 0,
                ..d(Shown { asset, turn }, px[r.below(3)])
            })
            .collect()
    };
    macro_rules! log { ($($t:tt)*) => { if trace { println!($($t)*) } } }
    macro_rules! finish {
        ($i:expr) => {{
            let l = live.swap_remove($i);
            let w = *worlds.last().unwrap();
            let o = l.read.unwrap_or_else(|| read(&l.job, w, r.below(3) == 0));
            let o = if l.job.cancelled.load(Ordering::Relaxed) && r.below(2) == 0 {
                Outcome::Cancelled
            } else if l.job.work == Work::Probe && r.below(12) == 0 {
                Outcome::Skipped
            } else {
                o
            };
            let reports = matches!(
                o,
                Outcome::Probed(_)
                    | Outcome::Found { .. }
                    | Outcome::Unchanged
                    | Outcome::Decoded { .. }
            );
            informed |= reports && l.begun > changed_at;
            log!(
                "  return {:?} {:?} {:?} begun {} abandoned {} -> {:?}",
                l.job.id,
                l.job.asset.turn,
                l.job.work,
                l.begun,
                l.job.cancelled.load(Ordering::Relaxed),
                o
            );
            complete(&mut p, &l.job, o);
        }};
    }
    macro_rules! begin {
        () => {{
            let jobs = p.dispatch_batch();
            let n = jobs.len();
            for job in jobs {
                log!("  begin {:?} {:?} {:?}", job.id, job.asset.turn, job.work);
                live.push(Live {
                    job,
                    begun: time,
                    read: None,
                });
                time += 1;
            }
            n
        }};
    }
    let steps = 20 + r.below(80);
    for _ in 0..steps {
        time += 1;
        match r.below(20) {
            0 => {
                let w = world(&mut r, faults, &worlds);
                if w != *worlds.last().unwrap() {
                    log!("change to {w:?}");
                    worlds.push(w);
                    changed_at = time;
                    informed = false;
                    time += 1;
                }
            }
            1 => {
                log!("recheck");
                p.recheck();
            }
            2 | 3 => {
                wanted = pick(&mut r);
                log!(
                    "want {:?}",
                    wanted
                        .iter()
                        .map(|d| (d.asset.turn, d.pixels, d.visible))
                        .collect::<Vec<_>>()
                );
                frame(&mut p, &wanted);
            }
            4 if r.below(6) == 0 => {
                log!("clear");
                p.clear();
                frame(&mut p, &wanted);
            }
            5..=9 => {
                begin!();
            }
            10..=13 if !live.is_empty() => {
                let i = r.below(live.len());
                let w = *worlds.last().unwrap();
                let c = r.below(3) == 0;
                let l = &mut live[i];
                if l.read.is_none() {
                    l.read = Some(read(&l.job, w, c));
                    log!("  {:?} has read {:?}", l.job.id, w);
                }
            }
            _ if !live.is_empty() => {
                let i = r.below(live.len());
                finish!(i);
                if r.below(2) == 0 {
                    frame(&mut p, &wanted);
                }
            }
            _ => {}
        }
        let s = p.stats();
        assert!(s.held_bytes <= limits.held_bytes.max(100));
        assert_eq!(s.running, live.len(), "seed {seed}");
        if trace {
            log!(
                "  state: source {:?} failure {:?} settled {}",
                p.source(Shown {
                    asset,
                    turn: Turn::None
                })
                .map(|s| s.fingerprint.modified_ns),
                p.failure(Shown {
                    asset,
                    turn: Turn::None
                }),
                p.is_settled()
            );
        }
    }
    if ends_good
        && (worlds.last().unwrap().probe.is_some() || worlds.last().unwrap().decode.is_some())
    {
        let rev = 1000;
        worlds.push(GOOD(rev));
        changed_at = time;
        time += 1;
        informed = false;
        log!("change to good 1000");
    }
    if wanted.is_empty() {
        wanted = vec![d(
            Shown {
                asset,
                turn: Turn::None,
            },
            100.,
        )];
    }
    let w = *worlds.last().unwrap();
    log!("rest at {w:?}");
    frame(&mut p, &wanted);
    // The file rests. Everything goes on in any order.
    let mut count = 0;
    loop {
        if live.is_empty() || r.below(2) == 0 {
            let n = begin!();
            count += n;
            if n == 0 && live.is_empty() {
                frame(&mut p, &wanted);
                if p.is_settled() {
                    break;
                }
                let n = begin!();
                count += n;
                if n == 0 {
                    return Some(format!("lost wakeup at {w:?}"));
                }
            }
        }
        if !live.is_empty() {
            let i = r.below(live.len());
            finish!(i);
            if r.below(3) == 0 {
                frame(&mut p, &wanted);
            }
        }
        if count > 3000 {
            return Some(format!(
                "never settles: probe {:?} decode {:?}",
                w.probe, w.decode
            ));
        }
    }
    let s = p.stats();
    if (s.running, s.working_bytes, s.abandoned, s.waiting) != (0, 0, 0, 0) {
        return Some("not given back".into());
    }
    if !informed {
        return None;
    }
    for it in wanted.iter().filter(|d| d.visible) {
        let expected = w.probe.or(w.decode);
        let image = p.paint(it.asset, it.pixels).map(|i| i.rev);
        let has_tier = p.tiers(it.asset).1.is_some();
        if expected.is_none() {
            if let Some(f) = p.failure(it.asset) {
                return Some(format!("good file settled as {f:?}"));
            }
            if has_tier && image != Some(w.rev) {
                let kind = match image {
                    None => "nothing",
                    Some(_) => "another revision",
                };
                return Some(format!("good file shows {kind}"));
            }
        } else if w.probe.is_some_and(is_permanent) && image.is_some() {
            return Some("a picture of what is no longer a picture".into());
        } else if w.probe.is_none()
            && w.decode.is_some_and(is_permanent)
            && image.is_some_and(|i| i != w.rev)
        {
            return Some(format!(
                "undecodable file shows another revision, failure {:?}",
                p.failure(it.asset)
            ));
        }
    }
    None
}
fn is_permanent(failure: Failure) -> bool {
    !matches!(failure, Failure::Unavailable | Failure::Changing)
}
fn hunt(faults: usize, ends_good: bool, seeds: u64) {
    let offset = std::env::var("OFFSET").map_or(0, |v| v.parse::<u64>().unwrap());
    let seeds = offset + seeds;
    let mut kinds: BTreeMap<String, (usize, u64)> = BTreeMap::new();
    for seed in offset + 1..=seeds {
        if let Some(kind) = play(seed, faults, ends_good, false) {
            let e = kinds.entry(kind).or_insert((0, seed));
            e.0 += 1;
        }
    }
    for (k, (n, s)) in &kinds {
        println!("{n:6} x {k} (first seed {s})");
    }
    assert!(kinds.is_empty());
}
#[test]
fn hunt_good_only() {
    hunt(0, true, 8_000)
}
#[test]
fn hunt_permanent() {
    hunt(1, false, 8_000)
}
#[test]
fn hunt_all_ends_good() {
    hunt(2, true, 8_000)
}
#[test]
fn hunt_all() {
    hunt(2, false, 5_000)
}
#[test]
#[ignore]
fn trace() {
    let v = |n: &str| std::env::var(n).unwrap().parse::<u64>().unwrap();
    println!(
        "{:?}",
        play(v("SEED"), v("FAULTS") as usize, v("GOOD") == 1, true)
    );
}

// From the second review, of the fixes for the first.

/// Lets everything run, one job at a time. Returns how many there were.
fn drain(p: &mut P, wanted: &[Demand<Shown>], w: World) -> usize {
    let mut count = 0;
    for _ in 0..4 {
        frame(p, wanted);
        while let Some(job) = p.dispatch() {
            count += 1;
            assert!(count < 200, "endless");
            let outcome = read(&job, w, false);
            complete(p, &job, outcome);
        }
    }
    count
}
/// The large size is damaged and says so. Then something else takes the place of the file.
#[test]
fn the_picture_of_a_replaced_file_goes_away() {
    for turns in [1, 2] {
        let ab = pair();
        let all = |pixels| ab.map(|shown| d(shown, pixels))[..turns].to_vec();
        let mut p = P::new(LIMITS);
        let damaged = World {
            decode: Some(Failure::Corrupt),
            from: 512,
            ..GOOD(1)
        };
        drain(&mut p, &all(100.), damaged);
        drain(&mut p, &all(1000.), damaged);
        assert_eq!(p.failure(ab[0]), Some(Failure::Corrupt));
        assert!(p.paint(ab[0], 1000.).is_some());
        p.recheck();
        let other = World {
            probe: Some(Failure::Corrupt),
            ..GOOD(2)
        };
        drain(&mut p, &all(1000.), other);
        assert!(p.is_settled());
        assert_eq!(p.paint(ab[0], 1000.), None, "{turns} turns");
        assert_eq!(p.source(ab[0]), None);
    }
}
/// It was unavailable. The next check comes while it is being written for a moment.
#[test]
fn every_check_has_attempts_of_its_own() {
    let [a, _] = pair();
    let wanted = [d(a, 100.)];
    let mut p = P::new(LIMITS);
    let away = World {
        probe: Some(Failure::Unavailable),
        ..GOOD(1)
    };
    drain(&mut p, &wanted, away);
    assert_eq!(p.failure(a), Some(Failure::Unavailable));
    p.recheck();
    frame(&mut p, &wanted);
    let job = p.dispatch().unwrap();
    complete(&mut p, &job, Outcome::Failed(Failure::Changing));
    drain(&mut p, &wanted, GOOD(2));
    assert_eq!(p.paint(a, 100.).map(|image| image.rev), Some(2));
}
/// Each probe finds another revision, and each decoder that the file has changed.
#[test]
fn a_file_that_is_being_written_is_not_decoded_without_end() {
    let [a, b] = pair();
    for wanted in [vec![d(a, 1000.)], vec![d(a, 1000.), d(b, 1000.)]] {
        let mut p = P::new(LIMITS);
        frame(&mut p, &wanted);
        let mut rev = 1;
        while let Some(job) = p.dispatch() {
            rev += 1;
            assert!(rev < 20, "{} turns", wanted.len());
            let world = World {
                decode: Some(Failure::Changing),
                ..GOOD(rev)
            };
            let outcome = read(&job, world, false);
            complete(&mut p, &job, outcome);
        }
        assert_eq!(p.failure(a), Some(Failure::Changing));
    }
}
/// Every second probe gets an answer, and no decoder ever does.
#[test]
fn a_disk_that_answers_now_and_then_is_left_alone() {
    let [a, _] = pair();
    let mut p = P::new(LIMITS);
    frame(&mut p, &[d(a, 100.)]);
    let (mut count, mut probes) = (0, 0);
    while let Some(job) = p.dispatch() {
        count += 1;
        assert!(count < 20);
        probes += usize::from(job.work == Work::Probe);
        let outcome = match job.work == Work::Probe && probes % 2 == 1 {
            true => read(&job, GOOD(1), false),
            false => Outcome::Failed(Failure::Unavailable),
        };
        complete(&mut p, &job, outcome);
    }
}
/// Both have a tiny picture. The large size of one fails before the other gets its turn.
#[test]
fn a_failed_size_does_not_keep_the_other_turn_blurred() {
    let [a, b] = pair();
    let mut p = P::new(LIMITS);
    let damaged = World {
        decode: Some(Failure::Corrupt),
        from: 4096,
        ..GOOD(1)
    };
    drain(&mut p, &[d(a, 16.), d(b, 16.)], damaged);
    let selected = Demand {
        selected: true,
        ..d(a, 4000.)
    };
    drain(&mut p, &[selected, d(b, 250.)], damaged);
    assert!(p.is_settled());
    assert_eq!(p.paint(b, 250.).map(|image| image.side), Some(256));
}
/// Files that never change, each with a fault of its own or none, on disks with steady
/// but different speeds. Returns how many jobs there were and what was wrong.
fn rest(seed: u64) -> (usize, Option<&'static str>) {
    let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut catalog = Catalog::default();
    let mut files = Vec::new();
    for i in 0..1 + r.below(3) {
        let seen = catalog.observe(Observation {
            locator: Locator::new(format!("/{i}").into()),
            file_key: None,
            revision: None,
        });
        let Reconciled::New { id, .. } = seen else {
            panic!()
        };
        let fault = [
            Failure::Unavailable,
            Failure::Changing,
            Failure::Corrupt,
            Failure::Crashed,
        ][r.below(4)];
        let (probe, decode) = match r.below(6) {
            0 => (Some(fault), None),
            1 => (None, None),
            _ => (None, Some(fault)),
        };
        let from = [0, 128, 512, 1024][r.below(4)];
        let world = World {
            probe,
            decode,
            from,
            ..GOOD(1)
        };
        files.push((id, world, r.below(3) == 0));
    }
    let turns = 1 + r.below(4);
    let mut wanted = Vec::new();
    for (asset, ..) in &files {
        for turn in Turn::ALL.into_iter().take(turns) {
            let pixels = [30., 100., 250., 500., 1000., 4000.][r.below(6)];
            let visible = r.below(6) > 0;
            let asset = *asset;
            wanted.push(Demand {
                visible,
                distance: r.below(1000) as f64,
                ..d(Shown { asset, turn }, pixels)
            });
        }
    }
    let mut p = P::new(Limits {
        jobs: 1 + r.below(6),
        ..LIMITS
    });
    let latency: [usize; 12] = std::array::from_fn(|_| [1, 1, 2, 3, 7, 20][r.below(6)]);
    let time = |job: &Job<Shown>| {
        let work = match job.work {
            Work::Probe => 0,
            Work::Load(_) => 1,
            Work::Decode(_) => 2,
        };
        latency[usize::from(job.asset.turn.degrees() / 90) * 3 + work]
    };
    let of = |asset| files.iter().find(|file| file.0 == asset).unwrap();
    let (mut now, mut count) = (0, 0);
    let mut running: Vec<(usize, Vec<Job<Shown>>)> = Vec::new();
    frame(&mut p, &wanted);
    loop {
        loop {
            let jobs = p.dispatch_batch();
            if jobs.is_empty() {
                break;
            }
            count += jobs.len();
            running.push((now + jobs.iter().map(time).sum::<usize>(), jobs));
        }
        if count > 2_000 {
            return (count, Some("endless"));
        }
        // The first of those that return next. `sort` keeps their order.
        running.sort_by_key(|(at, _)| *at);
        if running.is_empty() {
            break;
        }
        let (at, jobs) = running.remove(0);
        now = at;
        p.pace(jobs.len(), Duration::from_micros(200 * jobs.len() as u64));
        for job in jobs {
            let &(_, world, cached) = of(job.asset.asset);
            let outcome = read(&job, world, cached);
            complete(&mut p, &job, outcome);
        }
        frame(&mut p, &wanted);
    }
    if !p.is_settled() {
        return (count, Some("stuck"));
    }
    for demand in wanted.iter().filter(|demand| demand.visible) {
        let &(_, world, _) = of(demand.asset.asset);
        let (held, tier) = p.tiers(demand.asset);
        let tier = tier.unwrap();
        let works = world.probe.is_none() && (world.decode.is_none() || tier < world.from);
        if works && held.last().is_none_or(|&held| held < tier) {
            return (count, Some("blurred or blank"));
        }
    }
    (count, None)
}
#[test]
fn files_at_rest_settle_at_the_best_there_is() {
    let offset = std::env::var("OFFSET").map_or(0, |v| v.parse::<u64>().unwrap());
    let mut most = 0;
    for seed in offset + 1..=offset + 10_000 {
        let (jobs, wrong) = rest(seed);
        assert_eq!(wrong, None, "seed {seed}, {jobs} jobs");
        most = most.max(jobs);
    }
    assert!(most < 400, "{most} jobs");
}
/// From the third review. One turn wants a size that cannot be made. The probes of the
/// others return while it is being decoded, and find the same file as before.
#[test]
fn a_damaged_size_is_not_decoded_again_and_again() {
    let mut most = [0; 2];
    for (failure, most) in [Failure::Crashed, Failure::Unavailable]
        .into_iter()
        .zip(&mut most)
    {
        let world = World {
            decode: Some(failure),
            from: 4096,
            ..GOOD(1)
        };
        // How long the probe of each turn takes, and the decoder.
        for latency in 0..4 * 4 * 4 * 4 * 3 {
            let probes = [0, 1, 2, 3].map(|turn| [1, 2, 5, 9][latency / 4_usize.pow(turn) % 4]);
            let decode = [1, 4, 30][latency / 256];
            let asset = asset();
            let pixels = |turn| if turn == Turn::None { 4000. } else { 100. };
            let wanted = Turn::ALL.map(|turn| d(Shown { asset, turn }, pixels(turn)));
            let mut p = P::new(LIMITS);
            drain(&mut p, &wanted, world);
            p.recheck();
            frame(&mut p, &wanted);
            let (mut now, mut count) = (0, 0);
            let mut running: Vec<(usize, Job<Shown>)> = Vec::new();
            loop {
                while let Some(job) = p.dispatch() {
                    count += usize::from(job.work == Work::Decode(4096));
                    let time = match job.work {
                        Work::Probe => probes[usize::from(job.asset.turn.degrees() / 90)],
                        _ => decode,
                    };
                    running.push((now + time, job));
                }
                running.sort_by_key(|(at, _)| *at);
                if running.is_empty() {
                    break;
                }
                let (at, job) = running.remove(0);
                now = at;
                let outcome = read(&job, world, false);
                complete(&mut p, &job, outcome);
                frame(&mut p, &wanted);
            }
            assert!(p.is_settled());
            assert_eq!(p.failure(wanted[0].asset), Some(failure));
            *most = count.max(*most);
        }
    }
    println!("{most:?}");
    assert!(most[0] <= 2 && most[1] <= 4, "{most:?}");
}
