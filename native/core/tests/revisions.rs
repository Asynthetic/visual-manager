//! Several turns of one file have previews of their own, which must agree about the
//! revision of the file. Written by an independent reviewer, who found that they did
//! not.

use std::{
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

use visual_manager_core::{
    geometry::Turn,
    identity::{AssetId, Catalog, Fingerprint, Locator, Observation, Reconciled},
    previews::{Demand, Failure, Job, Limits, Outcome, Previews, Shown, Source, Work},
};
const MIB: u64 = 1 << 20;

const LIMITS: Limits = Limits {
    held_bytes: 256 * MIB,
    working_bytes: 256 * MIB,
    jobs: 6,
    threads: 12,
    upload_bytes: 8 * MIB,
    parked_bytes: 48 * MIB,
    patience: Duration::from_secs(3),
};

#[derive(Clone, Copy, Debug, PartialEq)]
struct Img {
    rev: u64,
    turn: Turn,
    side: u32,
}

fn assets(n: usize) -> Vec<AssetId> {
    let mut c = Catalog::default();
    (0..n)
        .map(|i| {
            match c.observe(Observation {
                locator: Locator::new(format!("/{i}").into()),
                file_key: None,
                revision: None,
            }) {
                Reconciled::New { id, .. } => id,
                _ => panic!(),
            }
        })
        .collect()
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

fn source(rev: u64) -> Source {
    let (width, height) = if rev % 2 == 1 {
        (3000, 2000)
    } else {
        (2000, 3000)
    };
    Source {
        width,
        height,
        fingerprint: fp(rev),
        decode_mib: [1, 1, 1, 1, 1, 2, 8, 32, 96],
    }
}

fn size(side: u32) -> u64 {
    u64::from(side) * u64::from((side * 2).div_ceil(3)) * 4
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

fn read(job: &Job<Shown>, rev: u64) -> Outcome<Img> {
    match job.work {
        Work::Probe if job.source.is_some_and(|s| s.fingerprint == fp(rev)) => Outcome::Unchanged,
        Work::Probe => Outcome::Probed(source(rev)),
        Work::Load(side) | Work::Decode(side) => Outcome::Decoded {
            fingerprint: fp(rev),
            bytes: size(side),
            preview: Img {
                rev,
                turn: job.asset.turn,
                side,
            },
        },
    }
}

/// What `WorkspaceView::demand_previews` does.
fn frame(p: &mut Previews<Img, Shown>, wanted: &[Demand<Shown>]) {
    let new: Vec<_> = wanted
        .iter()
        .map(|d| d.asset)
        .filter(|&s| !p.knows(s))
        .collect();
    let share = MIB / new.len().max(1) as u64;
    for s in new {
        for o in s.others() {
            p.adopt(s, o, share, |i| Img { turn: s.turn, ..*i });
        }
    }
    p.want(wanted.iter().copied());
}

fn work(p: &mut Previews<Img, Shown>, rev: u64) {
    while let Some(j) = p.dispatch() {
        p.complete(j.id, read(&j, rev));
    }
}

#[test]

fn turning_back_after_the_file_changed_does_not_show_the_old_file() {
    let a = assets(1)[0];
    let none = Shown {
        asset: a,
        turn: Turn::None,
    };
    let right = Shown {
        asset: a,
        turn: Turn::Right,
    };
    let mut p = Previews::new(LIMITS);
    frame(&mut p, &[d(none, 100.)]);
    work(&mut p, 1);
    frame(&mut p, &[d(right, 100.)]);
    work(&mut p, 1);
    p.recheck();
    frame(&mut p, &[d(right, 100.)]);
    work(&mut p, 2);
    assert_eq!(p.paint(right, 100.).unwrap().rev, 2);
    // The user turns it back. The current file is known and in memory.
    frame(&mut p, &[d(none, 100.)]);
    assert_eq!(
        p.source(none).unwrap().fingerprint,
        fp(2),
        "source is that of the old file"
    );
}

#[test]

fn turning_back_paint() {
    let a = assets(1)[0];
    let none = Shown {
        asset: a,
        turn: Turn::None,
    };
    let right = Shown {
        asset: a,
        turn: Turn::Right,
    };
    let mut p = Previews::new(LIMITS);
    frame(&mut p, &[d(none, 100.)]);
    work(&mut p, 1);
    frame(&mut p, &[d(right, 100.)]);
    work(&mut p, 1);
    p.recheck();
    frame(&mut p, &[d(right, 100.)]);
    work(&mut p, 2);
    frame(&mut p, &[d(none, 100.)]);
    assert_eq!(p.paint(none, 100.).unwrap().rev, 2, "paints the old file");
}

#[test]

fn both_turns_on_screen_agree_once_settled() {
    let a = assets(1)[0];
    let none = Shown {
        asset: a,
        turn: Turn::None,
    };
    let right = Shown {
        asset: a,
        turn: Turn::Right,
    };
    let mut p = Previews::new(LIMITS);
    let both = [d(none, 100.), d(right, 100.)];
    frame(&mut p, &both);
    work(&mut p, 1);
    // The file changes while the window stays active; the right one is enlarged.
    for _ in 0..5 {
        frame(&mut p, &[d(none, 100.), d(right, 500.)]);
        work(&mut p, 2);
    }
    assert!(p.is_settled());
    let (n, r) = (
        *p.paint(none, 100.).unwrap(),
        *p.paint(right, 500.).unwrap(),
    );
    assert_eq!((n.rev, r.rev), (2, 2));
}
/// None is evicted by browsing, Right stays on screen.
fn browsed() -> (Previews<Img, Shown>, impl Fn(Turn) -> Shown) {
    let ids = assets(40);
    let a = ids[0];
    let s = move |turn| Shown { asset: a, turn };
    let mut p = Previews::new(Limits {
        held_bytes: 100_000,
        ..LIMITS
    });
    frame(&mut p, &[d(s(Turn::None), 30.)]);
    work(&mut p, 1);
    for &b in &ids[1..] {
        frame(
            &mut p,
            &[
                d(s(Turn::Right), 30.),
                d(
                    Shown {
                        asset: b,
                        turn: Turn::None,
                    },
                    30.,
                ),
            ],
        );
        work(&mut p, 1);
    }
    assert!(p.tiers(s(Turn::None)).0.is_empty() && p.tiers(s(Turn::Right)).0 == [32]);
    (p, s)
}

#[test]

fn adopting_finds_the_turn_that_has_a_picture() {
    let (mut p, s) = browsed();
    frame(&mut p, &[d(s(Turn::Half), 30.)]);
    assert!(
        p.paint(s(Turn::Half), 30.).is_some(),
        "blank although Right had a small picture"
    );
}

#[test]

fn turning_back_to_an_evicted_turn_is_not_blank() {
    let (mut p, s) = browsed();
    frame(&mut p, &[d(s(Turn::None), 30.)]);
    assert!(
        p.paint(s(Turn::None), 30.).is_some(),
        "blank although Right had a small picture"
    );
}

#[test]

fn random_turns_respect_limits_and_settle() {
    for seed in 0..200u64 {
        let mut st = seed.wrapping_add(99);
        let mut rnd = |n: u64| {
            st = st
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (st >> 33) % n
        };
        let ids = assets(20);
        let lim = Limits {
            held_bytes: 6 * MIB,
            working_bytes: 64 * MIB,
            jobs: 3,
            threads: 5,
            patience: Duration::from_secs(600),
            ..LIMITS
        };
        let mut p = Previews::new(lim);
        let mut running: Vec<(Job<Shown>, u64)> = vec![];
        let mut rev = 1u64;
        let mut demands: Vec<Demand<Shown>> = vec![];
        for _ in 0..600 {
            match rnd(10) {
                0..3 => {
                    let px = (20u64 << rnd(6)) as f64;
                    demands = (0..rnd(25))
                        .map(|_| Demand {
                            distance: rnd(1000) as f64,
                            visible: rnd(4) != 0,
                            ..d(
                                Shown {
                                    asset: ids[rnd(20) as usize],
                                    turn: Turn::ALL[rnd(4) as usize],
                                },
                                px,
                            )
                        })
                        .collect();
                    frame(&mut p, &demands);
                }
                3..6 => {
                    for j in p.dispatch_batch() {
                        running.push((j, rev));
                    }
                }
                6..9 if !running.is_empty() => {
                    let (j, r) = running.swap_remove(rnd(running.len() as u64) as usize);
                    let near = j.asset.others().find_map(|o| p.held(o, &j).map(|i| i.rev));
                    if let Some(n) = near {
                        assert_eq!(fp(n), j.source.unwrap().fingerprint);
                    }
                    let o = if j.cancelled.load(Ordering::Relaxed) && rnd(2) == 0 {
                        Outcome::Cancelled
                    } else {
                        read(&j, r)
                    };
                    p.complete(j.id, o);
                }
                9 if rnd(10) == 0 => {
                    rev += 1;
                    p.recheck();
                }
                _ => {
                    for d in &demands {
                        if let Some(i) = p.paint(d.asset, d.pixels) {
                            assert_eq!(i.turn, d.asset.turn);
                        }
                    }
                }
            }
            let s = p.stats();
            assert!(s.held_bytes <= lim.held_bytes);
            assert!(s.running == 1 || s.working_bytes <= lim.working_bytes);
        }
        p.recheck();
        for (j, r) in running.drain(..) {
            p.complete(j.id, read(&j, r));
        }
        for _ in 0..5 {
            frame(&mut p, &demands);
            work(&mut p, rev);
        }
        frame(&mut p, &demands);
        assert!(p.is_settled());
        for d in demands.iter().filter(|d| d.visible) {
            if p.tiers(d.asset).1.is_some() {
                let i = loop {
                    if let Some(i) = p.paint(d.asset, d.pixels) {
                        break *i;
                    }
                    frame(&mut p, &demands);
                };
                assert_eq!((i.rev, i.turn), (rev, d.asset.turn));
            }
        }
    }
}

/// Another reviewer found that this went on forever.
#[test]
fn a_file_that_went_away_is_not_read_again_for_every_turn() {
    let a = assets(1)[0];
    let [none, right] = [Turn::None, Turn::Right].map(|turn| Shown { asset: a, turn });
    for recheck in [false, true] {
        let mut p = Previews::new(LIMITS);
        frame(&mut p, &[d(none, 1000.)]);
        work(&mut p, 1);
        if recheck {
            frame(&mut p, &[d(right, 1000.)]);
            work(&mut p, 1);
            p.recheck();
        }
        let mut jobs = 0;
        for _ in 0..100 {
            frame(&mut p, &[d(right, 1000.)]);
            while let Some(job) = p.dispatch() {
                jobs += 1;
                p.complete(job.id, Outcome::Failed(Failure::Unavailable));
            }
        }
        assert!(jobs < 10, "{jobs}");
        assert_eq!(p.failure(right), Some(Failure::Unavailable));
        // It is back.
        p.recheck();
        for _ in 0..3 {
            frame(&mut p, &[d(right, 1000.)]);
            work(&mut p, 2);
        }
        assert_eq!(p.paint(right, 1000.).unwrap().rev, 2);
    }
}

fn turns(asset: AssetId) -> [Shown; 2] {
    [Turn::None, Turn::Right].map(|turn| Shown { asset, turn })
}

/// A probe that finds a stored preview of the file as it was.
fn found(job: &Job<Shown>, rev: u64) -> Outcome<Img> {
    let side = job.side.min(256);
    Outcome::Found {
        source: source(rev),
        side,
        bytes: size(side),
        preview: Img {
            rev,
            turn: job.asset.turn,
            side,
        },
    }
}

fn done(p: &mut Previews<Img, Shown>, job: &Job<Shown>, outcome: Outcome<Img>) -> bool {
    p.complete(job.id, outcome)
}

/// Runs everything that is left against this revision, frame by frame.
fn finish(p: &mut Previews<Img, Shown>, wanted: &[Demand<Shown>], rev: u64) {
    for _ in 0..4 {
        frame(p, wanted);
        work(p, rev);
    }
    frame(p, wanted);
    assert!(p.is_settled());
    let stats = p.stats();
    assert_eq!((stats.running, stats.working_bytes), (0, 0));
}

fn painted(p: &mut Previews<Img, Shown>, shown: Shown) -> Option<u64> {
    p.paint(shown, 100.).map(|image| image.rev)
}

/// As a reviewer of the whole campaign found it. Two workers, a warm cache, and no
/// lack of anything.
#[test]
fn a_late_cache_hit_cannot_bring_back_the_file_as_it_was() {
    let [none, right] = turns(assets(1)[0]);
    let both = [d(none, 100.), d(right, 100.)];
    let mut p = Previews::new(Limits { jobs: 2, ..LIMITS });
    frame(&mut p, &both);
    let (new, old) = (p.dispatch().unwrap(), p.dispatch().unwrap());
    assert_eq!((new.work, old.work), (Work::Probe, Work::Probe));
    let (first, late) = (new.asset, old.asset);
    let outcome = read(&new, 2);
    done(&mut p, &new, outcome);
    let decode = p.dispatch().unwrap();
    assert_eq!((decode.asset, decode.work), (first, Work::Decode(128)));
    let outcome = read(&decode, 2);
    assert!(done(&mut p, &decode, outcome));
    assert_eq!(painted(&mut p, first), Some(2));

    let outcome = found(&old, 1);
    assert!(!done(&mut p, &old, outcome), "nothing new to show");
    assert_eq!(p.source(first), Some(&source(2)));
    assert_eq!(p.source(late), Some(&source(2)));
    frame(&mut p, &both);
    assert_eq!(painted(&mut p, first), Some(2));
    assert_ne!(painted(&mut p, late), Some(1));
    assert!(!p.is_settled(), "one of the two was wrong");
    finish(&mut p, &both, 2);
    assert_eq!([none, right].map(|it| painted(&mut p, it)), [Some(2); 2]);
}

/// The same order of events, but the late one was the last to look at the file.
#[test]
fn a_late_result_that_is_newer_is_not_lost() {
    let [none, right] = turns(assets(1)[0]);
    let both = [d(none, 100.), d(right, 100.)];
    let mut p = Previews::new(Limits { jobs: 2, ..LIMITS });
    frame(&mut p, &both);
    let (a, b) = (p.dispatch().unwrap(), p.dispatch().unwrap());
    let outcome = read(&a, 1);
    done(&mut p, &a, outcome);
    let decode = p.dispatch().unwrap();
    let outcome = read(&decode, 1);
    done(&mut p, &decode, outcome);
    let outcome = found(&b, 2);
    done(&mut p, &b, outcome);
    assert!(!p.is_settled());
    finish(&mut p, &both, 2);
    assert_eq!([none, right].map(|it| painted(&mut p, it)), [Some(2); 2]);
}

/// A decoder that began with the file as it was returns after the replacement is on
/// screen, in either of the two turns.
#[test]
fn a_late_decode_cannot_bring_back_the_file_as_it_was() {
    for index in [0, 1] {
        let both = turns(assets(1)[0]);
        let (slow, quick) = (both[index], both[1 - index]);
        let mut p = Previews::new(LIMITS);
        let small = both.map(|it| d(it, 100.));
        frame(&mut p, &small);
        work(&mut p, 1);
        frame(&mut p, &[d(slow, 500.)]);
        let old = p.dispatch().unwrap();
        assert_eq!((old.asset, old.work), (slow, Work::Decode(512)));

        p.recheck();
        let wanted = [d(slow, 500.), d(quick, 100.)];
        frame(&mut p, &wanted);
        work(&mut p, 2);
        assert_eq!(painted(&mut p, quick), Some(2));
        assert!(!old.cancelled.load(Ordering::Relaxed), "still wanted");
        let outcome = read(&old, 1);
        done(&mut p, &old, outcome);
        frame(&mut p, &wanted);
        assert_eq!(painted(&mut p, quick), Some(2));
        assert_eq!(p.source(slow), Some(&source(2)));
        assert!(!p.is_settled());
        finish(&mut p, &wanted, 2);
        assert_eq!(both.map(|it| painted(&mut p, it)), [Some(2); 2]);
    }
}

/// An answer about the file as it was comes back while the file is checked again.
#[test]
fn a_late_unchanged_does_not_count_for_a_replacement() {
    let [none, right] = turns(assets(1)[0]);
    let both = [d(none, 100.), d(right, 100.)];
    let mut p = Previews::new(LIMITS);
    frame(&mut p, &both);
    work(&mut p, 1);
    p.recheck();
    frame(&mut p, &both);
    let (a, b) = (p.dispatch().unwrap(), p.dispatch().unwrap());
    assert_eq!(b.source, Some(source(1)));
    let outcome = read(&a, 2);
    done(&mut p, &a, outcome);
    done(&mut p, &b, Outcome::Unchanged);
    assert_eq!(p.source(none), Some(&source(2)));
    assert_eq!(p.source(right), Some(&source(2)));
    finish(&mut p, &both, 2);
    assert_eq!([none, right].map(|it| painted(&mut p, it)), [Some(2); 2]);
}

/// What was read before the file went away does not bring it back, and a late
/// failure does not hide the file that came in its place.
#[test]
fn late_failures_and_late_successes_are_looked_into() {
    for failure in [Failure::Unavailable, Failure::Unsupported] {
        let [none, right] = turns(assets(1)[0]);
        let both = [d(none, 100.), d(right, 100.)];
        let mut p = Previews::new(LIMITS);
        frame(&mut p, &both);
        let (a, b) = (p.dispatch().unwrap(), p.dispatch().unwrap());
        done(&mut p, &a, Outcome::Failed(failure));
        while p.failure(a.asset).is_none() {
            let again = p.dispatch().unwrap();
            assert_eq!(again.asset, a.asset);
            done(&mut p, &again, Outcome::Failed(failure));
        }
        let outcome = found(&b, 1);
        done(&mut p, &b, outcome);
        let mut looked = 0;
        while let Some(job) = p.dispatch() {
            assert_eq!(job.work, Work::Probe);
            done(&mut p, &job, Outcome::Failed(failure));
            looked += 1;
            assert!(looked < 10, "never ends");
        }
        assert!(looked > 0);
        for it in [none, right] {
            assert_eq!(p.failure(it), Some(failure));
        }
        assert!(p.is_settled());

        // It is there again, and one job had still looked while it was not.
        p.recheck();
        frame(&mut p, &both);
        let (a, b) = (p.dispatch().unwrap(), p.dispatch().unwrap());
        let outcome = read(&a, 2);
        done(&mut p, &a, outcome);
        done(&mut p, &b, Outcome::Failed(failure));
        assert_eq!(p.failure(a.asset), None);
        finish(&mut p, &both, 2);
        assert_eq!([none, right].map(|it| painted(&mut p, it)), [Some(2); 2]);
    }
}

/// Fingerprints are compared, never ordered: a copy from a backup is older than
/// what it replaces.
#[test]
fn every_later_revision_counts_even_one_with_an_older_date() {
    let [none, right] = turns(assets(1)[0]);
    let both = [d(none, 100.), d(right, 100.)];
    let mut p = Previews::new(LIMITS);
    for rev in [5, 6, 3, 9, 1] {
        p.recheck();
        finish(&mut p, &both, rev);
        assert_eq!([none, right].map(|it| painted(&mut p, it)), [Some(rev); 2]);
    }
}

/// One file in all four turns needs one look, whichever of them asks.
#[test]
fn a_file_that_has_not_changed_is_checked_once_for_all_its_turns() {
    let asset = assets(1)[0];
    let all = Turn::ALL.map(|turn| d(Shown { asset, turn }, 100.));
    let mut p = Previews::new(Limits { jobs: 1, ..LIMITS });
    finish(&mut p, &all, 1);
    let before = p.stats();
    p.recheck();
    finish(&mut p, &all, 1);
    let after = p.stats();
    assert_eq!(after.probes, before.probes + 1);
    assert_eq!((after.decodes, after.loads), (before.decodes, before.loads));
}

/// Jobs that are no longer wanted hold their memory and thread until they return.
/// Whatever they return changes nothing, and everything is free afterwards.
#[test]
fn obsolete_jobs_give_back_what_they_had() {
    let ids = assets(2);
    let [none, right] = turns(ids[0]);
    let mut p = Previews::new(LIMITS);
    let both = [d(none, 100.), d(right, 100.)];
    frame(&mut p, &both);
    work(&mut p, 1);
    frame(&mut p, &[d(none, 1000.), d(right, 1000.)]);
    let old: Vec<_> = std::iter::from_fn(|| p.dispatch()).collect();
    assert_eq!(old.len(), 2);
    let reserved = p.stats().working_bytes;
    assert!(reserved > 0);
    frame(&mut p, &[]);
    assert!(old.iter().all(|job| job.cancelled.load(Ordering::Relaxed)));
    assert_eq!(
        (p.stats().abandoned, p.stats().working_bytes),
        (2, reserved)
    );
    p.recheck();
    frame(&mut p, &both);
    work(&mut p, 2);
    for job in &old {
        let outcome = read(job, 1);
        assert!(!done(&mut p, job, outcome));
    }
    let stats = p.stats();
    assert_eq!(
        (stats.running, stats.abandoned, stats.working_bytes),
        (0, 0, 0)
    );
    finish(&mut p, &both, 2);
    assert_eq!([none, right].map(|it| painted(&mut p, it)), [Some(2); 2]);
}

/// Each job looks at the file at some moment between its start and its return, and
/// returns whenever it likes. Whatever the order: no picture ever becomes older, and
/// when everything is quiet, all turns show the newest revision that any job has
/// seen.
#[test]
fn no_order_of_events_brings_back_an_older_revision() {
    for seed in 1..=4_000_u64 {
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let mut random = |limit: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            ((state >> 20) % limit as u64) as usize
        };
        let asset = assets(1)[0];
        let mut p = Previews::new(Limits {
            jobs: 1 + random(4),
            threads: 6,
            ..LIMITS
        });
        let (mut rev, mut seen) = (1, 0);
        let mut wanted: Vec<Demand<Shown>> = Vec::new();
        let mut shown = [0; 4];
        let mut running: Vec<(Job<Shown>, Option<Outcome<Img>>)> = Vec::new();
        for step in 0..120 {
            // Towards the end nothing new begins, and all jobs return.
            let event = if step < 80 { random(9) } else { 4 + random(3) };
            match event {
                0 => rev += 1,
                1 => p.recheck(),
                2 => {
                    let pixels = [60., 100., 500.][random(3)];
                    let turns = Turn::ALL.into_iter().filter(|_| random(3) > 0);
                    wanted = turns.map(|turn| d(Shown { asset, turn }, pixels)).collect();
                }
                3 | 4 => {
                    if let Some(job) = p.dispatch() {
                        running.push((job, None));
                    }
                }
                5 if !running.is_empty() => {
                    let index = random(running.len());
                    let (job, outcome) = &mut running[index];
                    outcome.get_or_insert_with(|| match (job.work, random(3)) {
                        (Work::Probe, 0) if job.source.is_none() => found(job, rev),
                        _ => read(job, rev),
                    });
                }
                _ if !running.is_empty() => {
                    let index = random(running.len());
                    let (job, outcome) = running.swap_remove(index);
                    let outcome = outcome.unwrap_or_else(|| read(&job, rev));
                    seen = seen.max(match &outcome {
                        Outcome::Probed(source) | Outcome::Found { source, .. } => {
                            source.fingerprint.modified_ns as u64
                        }
                        Outcome::Decoded { fingerprint, .. } => fingerprint.modified_ns as u64,
                        Outcome::Unchanged => job.source.unwrap().fingerprint.modified_ns as u64,
                        _ => 0,
                    });
                    done(&mut p, &job, outcome);
                }
                _ => {}
            }
            frame(&mut p, &wanted);
            let mut now = Vec::new();
            for it in &wanted {
                let index = Turn::ALL.iter().position(|&turn| turn == it.asset.turn);
                let last = &mut shown[index.unwrap()];
                let image = p.paint(it.asset, it.pixels).copied();
                let image = image.map_or(0, |image| image.rev);
                assert!(
                    image >= *last,
                    "seed {seed}, step {step}: {image} after {last}"
                );
                *last = image;
                now.push(image);
            }
            if p.is_settled() {
                let agree = now.iter().all(|&image| image == now[0]);
                assert!(agree, "seed {seed}, step {step}: settled on {now:?}");
            }
        }
        // The file rests now, and nobody asks for another check.
        while let Some((job, outcome)) = running.pop() {
            let outcome = outcome.unwrap_or_else(|| read(&job, rev));
            done(&mut p, &job, outcome);
        }
        finish(&mut p, &wanted, rev);
        for it in &wanted {
            let image = p.paint(it.asset, it.pixels).unwrap().rev;
            assert!(
                (seen..=rev).contains(&image),
                "seed {seed}: {image}, {seen}, {rev}"
            );
        }
    }
}

/// Three jobs overlap. One has seen a newer file, and another that agrees with what
/// is shown returns last. That one is older than the disagreement, so it settles
/// nothing.
#[test]
fn an_older_job_does_not_settle_a_disagreement() {
    let asset = assets(1)[0];
    let all = Turn::ALL.map(|turn| d(Shown { asset, turn }, 100.));
    let mut p = Previews::new(LIMITS);
    frame(&mut p, &all[..3]);
    let jobs: Vec<_> = std::iter::from_fn(|| p.dispatch()).collect();
    assert_eq!(jobs.len(), 3);
    for (job, rev) in jobs.iter().zip([1, 2, 1]) {
        let outcome = found(job, rev);
        done(&mut p, job, outcome);
    }
    assert_eq!(p.source(all[0].asset), Some(&source(1)));
    assert!(!p.is_settled());
    let job = p.dispatch().unwrap();
    assert_eq!(job.work, Work::Probe);
    let outcome = read(&job, 2);
    done(&mut p, &job, outcome);
    finish(&mut p, &all[..3], 2);
    assert_eq!(painted(&mut p, all[2].asset), Some(2));
}

/// An answer to an earlier check neither undoes a later one nor speaks for a file
/// that has been replaced.
#[test]
fn an_answer_counts_for_what_was_asked() {
    let both = turns(assets(1)[0]).map(|it| d(it, 100.));
    let mut p = Previews::new(LIMITS);
    finish(&mut p, &both, 1);
    p.recheck();
    frame(&mut p, &both);
    let early = p.dispatch().unwrap();
    p.recheck();
    let late = p.dispatch().unwrap();
    done(&mut p, &late, Outcome::Unchanged);
    done(&mut p, &early, Outcome::Unchanged);
    assert!(p.is_settled() && p.dispatch().is_none(), "checked already");

    p.recheck();
    frame(&mut p, &both);
    let (a, b) = (p.dispatch().unwrap(), p.dispatch().unwrap());
    let outcome = read(&a, 2);
    done(&mut p, &a, outcome);
    done(&mut p, &b, Outcome::Unchanged);
    let next = p.dispatch().unwrap();
    assert_eq!(next.work, Work::Probe, "one of the two was wrong");
}

/// A decoder has given up on this revision. A probe that overlaps with it may have
/// read the file later, so the decoder tries once more, and no more than that.
#[test]
fn a_late_probe_does_not_forget_a_failure() {
    let both = turns(assets(1)[0]).map(|it| d(it, 100.));
    let mut p = Previews::<Img, Shown>::new(LIMITS);
    frame(&mut p, &both);
    let (a, b) = (p.dispatch().unwrap(), p.dispatch().unwrap());
    let outcome = read(&a, 1);
    done(&mut p, &a, outcome);
    let decode = p.dispatch().unwrap();
    assert_eq!(decode.work, Work::Decode(128));
    done(&mut p, &decode, Outcome::Failed(Failure::Corrupt));
    let outcome = read(&b, 1);
    done(&mut p, &b, outcome);
    assert_eq!(p.failure(b.asset), Some(Failure::Corrupt));
    let mut decoded = 0;
    while let Some(job) = p.dispatch() {
        let outcome = match job.work {
            Work::Probe => Outcome::Unchanged,
            _ => Outcome::Failed(Failure::Corrupt),
        };
        decoded += u8::from(job.work != Work::Probe);
        assert!(decoded <= 2, "one for each turn at the most");
        done(&mut p, &job, outcome);
    }
    assert!(p.is_settled());
    assert_eq!(p.failure(b.asset), Some(Failure::Corrupt));
    p.recheck();
    finish(&mut p, &both, 1);
    assert_eq!(p.failure(b.asset), None);
}

// A file that never stops changing. Nobody asks for another check in any of these.

/// Runs what there is, `lanes` jobs at a time, each against another revision, until
/// nothing begins any more. Returns how many probes and other jobs there were.
fn churn(p: &mut Previews<Img, Shown>, rev: &mut u64, lanes: usize) -> (usize, usize) {
    let (mut probes, mut others) = (0, 0);
    loop {
        let jobs: Vec<_> = std::iter::from_fn(|| p.dispatch()).take(lanes).collect();
        if jobs.is_empty() {
            return (probes, others);
        }
        for job in jobs {
            match job.work {
                Work::Probe => probes += 1,
                _ => others += 1,
            }
            *rev += 1;
            let outcome = read(&job, *rev);
            done(p, &job, outcome);
        }
        assert!(probes + others <= 60, "never ends");
    }
}

/// The file is another one for each job, whether they overlap or not.
#[test]
fn a_photo_in_several_turns_that_is_being_written_is_left_alone_for_a_while() {
    let asset = assets(1)[0];
    for count in 1..=4 {
        let wanted: Vec<_> = Turn::ALL[..count]
            .iter()
            .map(|&turn| d(Shown { asset, turn }, 100.))
            .collect();
        for lanes in 1..=4 {
            let mut p = Previews::new(LIMITS);
            frame(&mut p, &wanted);
            let mut rev = 0;
            churn(&mut p, &mut rev, lanes);
            assert!(p.wakes_at().is_some());
            // Nor does another frame have it read.
            frame(&mut p, &wanted);
            assert!(p.dispatch().is_none());
        }
    }
}

/// Ends the rest of the only file, as the caller does when the time has come.
fn wake(p: &mut Previews<Img, Shown>) {
    let at = p.wakes_at().expect("something rests");
    assert!(!p.wake(at - Duration::from_nanos(1)), "too early");
    assert!(p.wake(at));
    assert_eq!(p.wakes_at(), None);
}

#[test]
fn a_rest_ends_with_a_fresh_look() {
    let both = turns(assets(1)[0]).map(|it| d(it, 100.));
    let mut p = Previews::new(LIMITS);
    frame(&mut p, &both);
    let mut rev = 0;
    churn(&mut p, &mut rev, 2);
    wake(&mut p);
    let before = p.stats().probes;
    // It stands still from now on.
    work(&mut p, rev);
    assert!(p.stats().probes - before <= 2, "one for each turn");
    assert_eq!(p.wakes_at(), None);
    assert!(p.is_settled());
    assert_eq!(both.map(|it| painted(&mut p, it.asset)), [Some(rev); 2]);
}

#[test]
fn a_file_that_changes_during_every_decode_is_tried_once_per_rest() {
    let none = turns(assets(1)[0])[0];
    let mut p = Previews::new(LIMITS);
    frame(&mut p, &[d(none, 100.)]);
    let mut rev = 0;
    // Returns how many probes and decoders there were.
    let mut run = |p: &mut Previews<Img, Shown>| {
        let (mut probes, mut decodes) = (0, 0);
        while let Some(job) = p.dispatch() {
            rev += 1;
            let outcome = match job.work {
                Work::Probe => read(&job, rev),
                _ => Outcome::Failed(Failure::Changing),
            };
            match job.work {
                Work::Probe => probes += 1,
                _ => decodes += 1,
            }
            done(p, &job, outcome);
            assert!(probes + decodes < 20, "never ends");
        }
        (probes, decodes)
    };
    let mut before = Instant::now();
    assert_eq!(run(&mut p), (3, 3));
    for pause in [500, 1_000, 2_000, 4_000, 8_000, 16_000, 16_000] {
        assert_eq!(p.failure(none), Some(Failure::Changing));
        assert!(p.is_settled(), "it says why there is nothing");
        let (at, pause) = (p.wakes_at().unwrap(), Duration::from_millis(pause));
        assert!(at >= before + pause && at <= Instant::now() + pause);
        wake(&mut p);
        before = Instant::now();
        assert_eq!(run(&mut p), (1, 1));
    }
    wake(&mut p);
    work(&mut p, 100);
    assert_eq!((p.failure(none), p.wakes_at()), (None, None));
    assert_eq!(painted(&mut p, none), Some(100));
}

/// Looks that overlap answer in any order, and an older one can use up what makes the
/// file be looked at again. Being written is never the last word all the same.
#[test]
fn a_late_probe_of_another_turn_does_not_make_being_written_final() {
    let asset = assets(1)[0];
    let three = [0, 1, 2].map(|turn| {
        let turn = Turn::ALL[turn];
        d(Shown { asset, turn }, 100.)
    });
    let changing = || Outcome::Failed(Failure::Changing);
    let answers = [
        |job: &Job<Shown>| read(job, 1),
        |_: &Job<Shown>| Outcome::Failed(Failure::Unavailable),
        |_: &Job<Shown>| Outcome::Failed(Failure::Changing),
    ];
    for answer in answers {
        let mut p = Previews::<Img, Shown>::new(LIMITS);
        frame(&mut p, &three[..1]);
        for _ in 0..2 {
            let probe = p.dispatch().unwrap();
            done(&mut p, &probe, read(&probe, 1));
            let decode = p.dispatch().unwrap();
            done(&mut p, &decode, changing());
        }
        frame(&mut p, &three);
        let [a, b, c] = std::array::from_fn(|_| p.dispatch().unwrap());
        done(&mut p, &a, read(&a, 1));
        let decode = p.dispatch().unwrap();
        assert!(matches!(decode.work, Work::Decode(_)));
        done(&mut p, &decode, changing());
        assert_eq!(p.failure(a.asset), Some(Failure::Changing));
        assert!(p.wakes_at().is_some());
        // This one contradicts it, so the file is looked at again at once.
        done(&mut p, &b, read(&b, 1));
        let again = p.dispatch().unwrap();
        assert_eq!(again.work, Work::Probe);
        done(&mut p, &c, read(&c, 1));
        done(&mut p, &again, answer(&again));

        assert_eq!(p.failure(a.asset), Some(Failure::Changing));
        assert!(p.dispatch().is_none());
        wake(&mut p);
        finish(&mut p, &three, 2);
        assert_eq!((p.failure(a.asset), p.wakes_at()), (None, None));
        assert!(three.iter().all(|it| painted(&mut p, it.asset) == Some(2)));
    }
}

/// Not even a probe can read it, neither before nor after a rest.
#[test]
fn a_file_that_changes_during_every_probe_is_probed_once_per_rest() {
    let none = turns(assets(1)[0])[0];
    let mut p = Previews::<Img, Shown>::new(LIMITS);
    frame(&mut p, &[d(none, 100.)]);
    let run = |p: &mut Previews<Img, Shown>| {
        let mut probes = 0;
        while let Some(job) = p.dispatch() {
            assert_eq!(job.work, Work::Probe);
            done(p, &job, Outcome::Failed(Failure::Changing));
            probes += 1;
            assert!(probes < 20, "never ends");
        }
        probes
    };
    assert_eq!(run(&mut p), 3);
    for _ in 0..8 {
        assert_eq!(p.failure(none), Some(Failure::Changing));
        assert!(p.is_settled());
        wake(&mut p);
        assert_eq!(run(&mut p), 1);
    }
    wake(&mut p);
    work(&mut p, 1);
    assert_eq!((p.failure(none), p.wakes_at()), (None, None));
    assert_eq!(painted(&mut p, none), Some(1));
}

/// Jobs that nobody wants any more return while the file rests. They have seen other
/// revisions, which is no news.
#[test]
fn a_late_result_does_not_end_a_rest() {
    let asset = assets(1)[0];
    let three: Vec<_> = Turn::ALL[..3]
        .iter()
        .map(|&turn| d(Shown { asset, turn }, 100.))
        .collect();
    let mut p = Previews::new(LIMITS);
    frame(&mut p, &three);
    let old: Vec<_> = std::iter::from_fn(|| p.dispatch()).collect();
    assert_eq!(old.len(), 3);
    frame(&mut p, &[]);
    frame(&mut p, &three);
    let mut rev = 10;
    churn(&mut p, &mut rev, 3);
    let at = p.wakes_at();
    assert!(at.is_some());
    for (job, rev) in old.iter().zip(1..) {
        assert!(job.cancelled.load(Ordering::Relaxed));
        let outcome = read(job, rev);
        done(&mut p, job, outcome);
        assert_eq!(p.wakes_at(), at);
        assert!(p.dispatch().is_none());
    }
    wake(&mut p);
    finish(&mut p, &three, rev);
}

/// Reading ahead waits for what is on screen, but not for a file that never stops.
#[test]
fn a_file_that_rests_holds_up_others_only_while_it_is_blank() {
    let [none, right] = turns(assets(1)[0]);
    let both = [d(none, 100.), d(right, 100.)];
    let mut p = Previews::<Img, Shown>::new(LIMITS);
    frame(&mut p, &both);
    // No decoder has begun when the probes contradict each other.
    let mut rev = 0;
    while p.wakes_at().is_none() {
        let jobs = [p.dispatch().unwrap(), p.dispatch().unwrap()];
        for job in jobs {
            rev += 1;
            assert!(rev < 60, "never ends");
            let outcome = read(&job, rev);
            done(&mut p, &job, outcome);
        }
    }
    assert!(p.dispatch().is_none() && p.tiers(none).0.is_empty());
    assert!(!p.is_settled() && p.stats().waiting > 0);
    // Each rest ends with one look, which is enough for one of the two.
    for blank in [1, 0] {
        wake(&mut p);
        churn(&mut p, &mut rev, 1);
        assert!(p.wakes_at().is_some());
        let without = |it: &&Shown| p.tiers(**it).0.is_empty();
        assert_eq!([none, right].iter().filter(without).count(), blank);
        assert_eq!(p.is_settled(), blank == 0);
    }
}

/// A download that is given up, for example. It says so at once, but only a few looks
/// in a row that find nothing are the end of it.
#[test]
fn a_file_that_goes_away_while_it_is_written_says_so() {
    let none = turns(assets(1)[0])[0];
    let mut p = Previews::<Img, Shown>::new(LIMITS);
    frame(&mut p, &[d(none, 100.)]);
    let fail = |p: &mut Previews<Img, Shown>, failure| {
        while let Some(job) = p.dispatch() {
            done(p, &job, Outcome::Failed(failure));
        }
    };
    fail(&mut p, Failure::Changing);
    assert_eq!(p.failure(none), Some(Failure::Changing));
    let before = p.stats().probes;
    for _ in 0..3 {
        wake(&mut p);
        fail(&mut p, Failure::Unavailable);
        assert_eq!(p.failure(none), Some(Failure::Unavailable));
        assert!(p.is_settled());
    }
    assert_eq!(p.stats().probes, before + 3);
    assert_eq!(p.wakes_at(), None, "only a check can tell that it is back");

    // One that was not being written is simply not there.
    p.recheck();
    fail(&mut p, Failure::Unavailable);
    assert_eq!(p.wakes_at(), None);
}

/// A preview that was begun before says nothing about whoever writes the file now.
#[test]
fn a_late_preview_does_not_make_a_missing_file_final() {
    let both = turns(assets(1)[0]).map(|it| d(it, 100.));
    let none = both[0].asset;
    let mut p = Previews::<Img, Shown>::new(LIMITS);
    frame(&mut p, &both[..1]);
    let next = |p: &mut Previews<Img, Shown>| {
        let probe = p.dispatch().unwrap();
        done(p, &probe, read(&probe, 1));
        p.dispatch().unwrap()
    };
    for _ in 0..2 {
        let decode = next(&mut p);
        done(&mut p, &decode, Outcome::Failed(Failure::Changing));
    }
    let decode = next(&mut p);
    frame(&mut p, &both);
    let late = p.dispatch().unwrap();
    assert!(matches!(late.work, Work::Decode(_)));
    done(&mut p, &decode, Outcome::Failed(Failure::Changing));
    done(&mut p, &late, read(&late, 1));
    assert_eq!(p.failure(none), Some(Failure::Changing));
    while let Some(look) = p.dispatch() {
        done(&mut p, &look, Outcome::Failed(Failure::Unavailable));
    }
    assert_eq!(p.failure(none), Some(Failure::Unavailable));
    wake(&mut p);
    finish(&mut p, &both, 2);
    assert_eq!(p.failure(none), None);
    assert!(both.iter().all(|it| painted(&mut p, it.asset) == Some(2)));
}

/// The last probe finds the file, but an older one returned just before, so it does not
/// count as news. It is not one of the looks that found nothing either.
#[test]
fn a_look_that_finds_the_file_does_not_make_unavailable_final() {
    let asset = assets(1)[0];
    let three = [0, 1, 2].map(|turn| {
        let turn = Turn::ALL[turn];
        d(Shown { asset, turn }, 100.)
    });
    let one = three[0].asset;
    let missing = || Outcome::Failed(Failure::Unavailable);
    for was_written in [true, false] {
        for is_back in [true, false] {
            let mut p = Previews::<Img, Shown>::new(LIMITS);
            frame(&mut p, &three[..1]);
            let fail = |p: &mut Previews<Img, Shown>, failure| {
                let probe = p.dispatch().unwrap();
                done(p, &probe, read(&probe, 1));
                let decode = p.dispatch().unwrap();
                done(p, &decode, Outcome::Failed(failure));
            };
            if was_written {
                for _ in 0..3 {
                    fail(&mut p, Failure::Changing);
                }
                wake(&mut p);
                fail(&mut p, Failure::Unavailable);
                wake(&mut p);
            } else {
                for _ in 0..2 {
                    fail(&mut p, Failure::Unavailable);
                }
            }
            frame(&mut p, &three);
            let [a, b, c] = std::array::from_fn(|_| p.dispatch().unwrap());
            done(&mut p, &a, read(&a, 1));
            let decode = p.dispatch().unwrap();
            done(&mut p, &decode, missing());
            // This one contradicts it, so the file is looked at again at once.
            done(&mut p, &b, read(&b, 1));
            let again = p.dispatch().unwrap();
            assert_eq!(again.work, Work::Probe);
            done(&mut p, &c, read(&c, 1));
            done(&mut p, &again, read(&again, 1));

            assert_eq!(p.failure(one), Some(Failure::Unavailable));
            assert!(p.dispatch().is_none() && p.is_settled());
            wake(&mut p);
            if is_back {
                finish(&mut p, &three, 1);
                assert_eq!((p.failure(one), p.wakes_at()), (None, None));
                assert!(three.iter().all(|it| painted(&mut p, it.asset) == Some(1)));
            } else {
                // Nothing contradicts this look, so it is the last one.
                while let Some(look) = p.dispatch() {
                    done(&mut p, &look, missing());
                }
                assert_eq!(p.failure(one), Some(Failure::Unavailable));
                assert_eq!(p.wakes_at(), None);
            }
        }
    }
}

/// Runs what there is and ends each rest, until the file is left alone. Every decoder
/// fails, and the probe of one turn returns only after the decoder that the probe of the
/// other has led to. Returns how many rests there were.
fn rests(p: &mut Previews<Img, Shown>, both: &[Demand<Shown>], failure: Failure) -> usize {
    let mut rests = 0;
    loop {
        frame(p, both);
        let Some(first) = p.dispatch() else {
            if p.wakes_at().is_none() {
                return rests;
            }
            rests += 1;
            assert!(rests < 20, "{failure:?}: looked at without end");
            wake(p);
            continue;
        };
        let late = p.dispatch();
        let answer = |p: &mut Previews<Img, Shown>, job: Job<Shown>| {
            let outcome = match job.work {
                Work::Probe => read(&job, 1),
                _ => Outcome::Failed(failure),
            };
            done(p, &job, outcome);
        };
        answer(p, first);
        if let Some(decode) = p.dispatch() {
            answer(p, decode);
        }
        if let Some(late) = late {
            answer(p, late);
        }
    }
}

/// On a failing disk, for example: it can be opened, but its contents cannot be read.
#[test]
fn a_file_that_is_found_but_never_read_is_left_alone_in_the_end() {
    let both = turns(assets(1)[0]).map(|it| d(it, 100.));
    let one = both[0].asset;
    let mut p = Previews::<Img, Shown>::new(LIMITS);
    // Every check has looks of its own.
    for _ in 0..2 {
        assert_eq!(rests(&mut p, &both, Failure::Unavailable), 3);
        assert_eq!(p.failure(one), Some(Failure::Unavailable));
        assert!(p.is_settled());
        p.recheck();
    }
    // Damage does not pass, so there is nothing to wait for.
    assert_eq!(rests(&mut p, &both, Failure::Corrupt), 0);
    assert_eq!(p.failure(one), Some(Failure::Corrupt));
    p.recheck();
    finish(&mut p, &both, 1);
    assert_eq!((p.failure(one), p.wakes_at()), (None, None));
}

/// The probes of one turn miss the file and those of the other find it, over and over,
/// until contradictions do not count any more. A look that found it is still not the last.
#[test]
fn a_file_that_only_some_probes_find_is_looked_at_a_few_times_more() {
    let both = turns(assets(1)[0]).map(|it| d(it, 100.));
    let one = both[0].asset;
    for is_back in [true, false] {
        let mut p = Previews::<Img, Shown>::new(LIMITS);
        frame(&mut p, &both);
        let look = |p: &mut Previews<Img, Shown>, failure| {
            let [a, b] = std::array::from_fn(|_| {
                p.dispatch().unwrap_or_else(|| {
                    wake(p);
                    p.dispatch().unwrap()
                })
            });
            assert_eq!((a.work, b.work), (Work::Probe, Work::Probe));
            done(p, &a, Outcome::Failed(failure));
            done(p, &b, read(&b, 1));
        };
        for _ in 0..20 {
            look(&mut p, Failure::Changing);
        }
        for _ in 0..3 {
            look(&mut p, Failure::Unavailable);
        }
        assert_eq!(p.failure(one), Some(Failure::Unavailable));
        assert!(p.wakes_at().is_some(), "the last look has found it");
        if is_back {
            wake(&mut p);
            finish(&mut p, &both, 1);
            assert_eq!((p.failure(one), p.wakes_at()), (None, None));
        } else {
            // Whenever it is being written again, all of this starts anew.
            for _ in 0..3 {
                look(&mut p, Failure::Changing);
                for _ in 0..5 {
                    look(&mut p, Failure::Unavailable);
                    assert!(p.wakes_at().is_some());
                }
            }
            look(&mut p, Failure::Unavailable);
            assert_eq!(p.failure(one), Some(Failure::Unavailable));
            assert!(p.dispatch().is_none() && p.wakes_at().is_none());
        }
    }
}

/// Some programs delete the file and write it anew, so that it is missing at times.
#[test]
fn a_file_that_is_written_anew_over_and_over_is_shown_in_the_end() {
    let three = [0, 1, 2].map(|turn| {
        let turn = Turn::ALL[turn];
        let asset = assets(1)[0];
        d(Shown { asset, turn }, 100.)
    });
    for count in 1..=3 {
        let wanted = &three[..count];
        let mut p = Previews::<Img, Shown>::new(LIMITS);
        frame(&mut p, wanted);
        // All turns look at the same time.
        let fail = |p: &mut Previews<Img, Shown>, failure| loop {
            let jobs: Vec<_> = std::iter::from_fn(|| p.dispatch()).collect();
            if jobs.is_empty() {
                break;
            }
            for job in jobs {
                done(p, &job, Outcome::Failed(failure));
            }
        };
        fail(&mut p, Failure::Changing);
        for _ in 0..3 {
            for failure in [
                Failure::Unavailable,
                Failure::Unavailable,
                Failure::Changing,
            ] {
                wake(&mut p);
                fail(&mut p, failure);
                assert_eq!(p.failure(wanted[0].asset), Some(failure));
            }
        }
        wake(&mut p);
        fail(&mut p, Failure::Unavailable);
        wake(&mut p);
        finish(&mut p, wanted, 2);
        assert_eq!((p.failure(wanted[0].asset), p.wakes_at()), (None, None));
        assert!(wanted.iter().all(|it| painted(&mut p, it.asset) == Some(2)));
    }
}

#[test]
fn nothing_wakes_up_for_a_workspace_that_was_closed() {
    let none = turns(assets(1)[0])[0];
    let mut p = Previews::new(LIMITS);
    frame(&mut p, &[d(none, 100.)]);
    churn(&mut p, &mut 0, 1);
    p.clear();
    assert_eq!(p.wakes_at(), None);
    assert!(!p.wake(Instant::now() + Duration::from_secs(60)));
}

/// The file changes all the time while the user looks around, and then stops. Whatever
/// the order, reading ends by itself, all turns agree, and a rest is never the end.
#[test]
fn a_file_that_stops_changing_is_shown_as_it_is_in_the_end() {
    let mut rests = 0;
    for seed in 1..=4_000_u64 {
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let mut random = |limit: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            ((state >> 20) % limit as u64) as usize
        };
        let asset = assets(1)[0];
        let mut p = Previews::new(Limits {
            jobs: 1 + random(4),
            threads: 6,
            ..LIMITS
        });
        let all = Turn::ALL.map(|turn| d(Shown { asset, turn }, 100.));
        let mut wanted = all.to_vec();
        frame(&mut p, &wanted);
        let mut running: Vec<(Job<Shown>, Option<Outcome<Img>>)> = Vec::new();
        let mut rev = 1;
        for _ in 0..150 {
            match random(12) {
                0 => wanted = all.into_iter().filter(|_| random(3) > 0).collect(),
                1 if p.wakes_at().is_some() => wake(&mut p),
                2..=6 => running.extend(p.dispatch().map(|job| (job, None))),
                7 | 8 if !running.is_empty() => {
                    let index = random(running.len());
                    let (job, outcome) = &mut running[index];
                    outcome.get_or_insert_with(|| read(job, rev));
                }
                _ if !running.is_empty() => {
                    let index = random(running.len());
                    let (job, outcome) = running.swap_remove(index);
                    let outcome = outcome.unwrap_or_else(|| match (job.work, random(3)) {
                        (Work::Probe | Work::Decode(_), 0) => Outcome::Failed(Failure::Changing),
                        _ => read(&job, rev),
                    });
                    done(&mut p, &job, outcome);
                }
                _ => {}
            }
            rev += u64::from(random(3) > 0);
            frame(&mut p, &wanted);
            rests += u32::from(p.wakes_at().is_some());
        }
        for (job, outcome) in running {
            let outcome = outcome.unwrap_or_else(|| read(&job, rev));
            done(&mut p, &job, outcome);
        }
        // Nobody asks for a check, and every rest that has begun ends.
        frame(&mut p, &all);
        let before = p.stats().probes;
        work(&mut p, rev);
        let rested = p.wakes_at().is_some();
        while p.wakes_at().is_some() {
            wake(&mut p);
            work(&mut p, rev);
        }
        assert!(p.stats().probes - before <= 12, "seed {seed}");
        assert!(p.is_settled(), "seed {seed}");
        let shown = all.map(|it| painted(&mut p, it.asset));
        assert!(
            shown.iter().all(|&it| it == shown[0]),
            "seed {seed}: {shown:?}"
        );
        assert!(shown[0].is_some(), "seed {seed}");
        assert!(!rested || shown[0] == Some(rev), "seed {seed}: an old one");
    }
    assert!(rests > 1_000, "{rests}: hardly any rest was tested");
}

#[test]
fn a_check_of_one_file_leaves_the_others_alone() {
    let ids = assets(100);
    let wanted: Vec<_> = ids.iter().map(|&asset| d(turns(asset)[0], 100.)).collect();
    let mut p = Previews::new(LIMITS);
    finish(&mut p, &wanted, 1);
    let before = p.stats();
    p.recheck_files([ids[7]]);
    assert!(!p.is_settled());
    finish(&mut p, &wanted, 1);
    assert_eq!(p.stats().probes, before.probes + 1);
    // Files that were never asked for have nothing to check.
    p.recheck_files(assets(200)[150..].iter().copied());
    assert!(p.is_settled());

    p.recheck_files([ids[7]]);
    finish(&mut p, &wanted, 2);
    for (index, it) in wanted.iter().enumerate() {
        let rev = if index == 7 { 2 } else { 1 };
        assert_eq!(painted(&mut p, it.asset), Some(rev));
    }
    let before = p.stats();
    p.recheck();
    finish(&mut p, &wanted, 2);
    assert_eq!(p.stats().probes, before.probes + 100);
}

/// A job that began before the check may have read the file before it changed.
#[test]
fn a_check_of_one_file_is_not_answered_by_an_earlier_job() {
    let both = turns(assets(1)[0]).map(|it| d(it, 100.));
    let asset = both[0].asset.asset;
    let mut p = Previews::new(Limits { jobs: 1, ..LIMITS });
    finish(&mut p, &both, 1);
    p.recheck_files([asset]);
    frame(&mut p, &both);
    let early = p.dispatch().unwrap();
    p.recheck_files([asset]);
    done(&mut p, &early, Outcome::Unchanged);
    assert!(!p.is_settled());
    finish(&mut p, &both, 2);
    assert_eq!(both.map(|it| painted(&mut p, it.asset)), [Some(2); 2]);
}

#[test]
fn a_new_check_ends_a_rest() {
    let both = turns(assets(1)[0]).map(|it| d(it, 100.));
    let asset = both[0].asset.asset;
    for is_of_one in [true, false] {
        let mut p = Previews::new(LIMITS);
        frame(&mut p, &both);
        let mut rev = 0;
        for _ in 0..3 {
            churn(&mut p, &mut rev, 2);
            wake(&mut p);
        }
        churn(&mut p, &mut rev, 2);
        assert!(p.wakes_at().is_some() && p.dispatch().is_none());
        match is_of_one {
            true => p.recheck_files([asset]),
            false => p.recheck(),
        }
        finish(&mut p, &both, rev);
        assert_eq!(p.wakes_at(), None);
        assert_eq!(both.map(|it| painted(&mut p, it.asset)), [Some(rev); 2]);

        // It begins again with a short one.
        p.recheck_files([asset]);
        let before = Instant::now();
        churn(&mut p, &mut rev, 2);
        assert!(p.wakes_at().unwrap() < before + Duration::from_secs(2));
    }
}
