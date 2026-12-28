//! Several turns of one file have previews of their own, which must agree about the
//! revision of the file. Written by an independent reviewer, who found that they did
//! not.

use std::{sync::atomic::Ordering, time::Duration};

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
