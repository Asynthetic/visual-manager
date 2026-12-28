//! What a measured playback session may claim, for [`crate::watch`].
//!
//! A round counts only for what it has seen. One without a player says nothing about
//! dropped frames, which is not the same as none. One that somebody interfered with
//! is set aside. One during which another app was in front counts, but separately,
//! because GPUI draws at 30 frames per second then.
//!
//! What is counted, in the order in which a frame gets there:
//!
//! 1. *decoded*: it came out of the decoder,
//! 2. *advanced*: the player took it as the present one, or *dropped* it because a
//!    later one was due as well,
//! 3. *submitted*: GPUI committed a frame of the window to the GPU, which is not
//!    always a new frame of the video.
//!
//! Whether and when the display *presented* it is not known here. Instruments and
//! `scripts/display-trace.py` tell.

use std::time::{Duration, Instant};

/// Frames of the display come far more often. The window was covered, minimized or
/// on another desktop, or the app was stuck.
const STILL: Duration = Duration::from_millis(500);

/// What the player of a round has counted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub decoded: u64,
    pub advanced: u64,
    pub dropped: u64,
    /// Times that the player set its clock back, because nothing came for so long
    /// that dropping frames would not have helped.
    pub stalls: u64,
    /// Frames that could not be decoded, and those that came out too late for their
    /// place.
    pub failed: u64,
    pub unordered: u64,
}

/// How a round ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    /// Everything that was to be measured has been.
    Done,
    /// Something other than the session has changed what plays.
    Interrupted(&'static str),
    /// It could not be measured.
    Invalid(&'static str),
}

/// What a round counts for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    Front,
    Back,
    Interrupted,
    Invalid,
}

impl Class {
    pub const ALL: [Self; 4] = [Self::Front, Self::Back, Self::Interrupted, Self::Invalid];

    pub fn name(self) -> &'static str {
        match self {
            Self::Front => "front",
            Self::Back => "back",
            Self::Interrupted => "interrupted",
            Self::Invalid => "invalid",
        }
    }
}

/// Times that were measured.
#[derive(Clone, Default)]
pub struct Samples {
    /// Until the first frame, and until that of each jump.
    pub first: Vec<Duration>,
    pub seeks: Vec<Duration>,
    pub jitter: Vec<Duration>,
    pub draws: Vec<Duration>,
    /// Nothing if GPUI does not know the display's refresh rate.
    pub late_draws: Option<usize>,
    pub submitted: usize,
    /// The longest time between two frames of the display.
    pub gap: Duration,
}

impl Samples {
    fn add(&mut self, mut other: Self) {
        self.first.append(&mut other.first);
        self.seeks.append(&mut other.seeks);
        self.jitter.append(&mut other.jitter);
        self.draws.append(&mut other.draws);
        if let Some(late) = other.late_draws {
            *self.late_draws.get_or_insert_default() += late;
        }
        self.submitted += other.submitted;
        self.gap = self.gap.max(other.gap);
    }
}

#[derive(Clone, Default)]
pub struct Round {
    pub samples: Samples,
    /// Nothing until there is a player. They stay when it goes away.
    pub counts: Option<Counts>,
    /// Time with another app in front.
    pub away: Duration,
    /// Time without any frame of the display.
    pub still: Duration,
}

impl Round {
    /// Why it is not one in front although it was completed, if so.
    pub fn remark(&self) -> &'static str {
        match (self.away.is_zero(), self.still.is_zero()) {
            (true, true) => "",
            (false, _) => "another app was in front",
            (true, false) => "no frames of the display for a while",
        }
    }

    /// Forgets frames of the window from before there was a video to see.
    pub fn settle(&mut self) {
        if self.counts.is_none() {
            let samples = std::mem::take(&mut self.samples);
            self.samples.first = samples.first;
            self.samples.gap = samples.gap;
        }
    }

    fn class(&self, end: End) -> Class {
        match end {
            End::Interrupted(_) => Class::Interrupted,
            End::Invalid(_) => Class::Invalid,
            // Nothing has been measured, whatever the session believes.
            End::Done if self.counts.is_none() || self.samples.first.is_empty() => Class::Invalid,
            End::Done if self.away.is_zero() && self.still.is_zero() => Class::Front,
            End::Done => Class::Back,
        }
    }
}

/// Rounds of one class together.
#[derive(Clone, Default)]
pub struct Sum {
    pub rounds: usize,
    pub samples: Samples,
    pub counts: Option<Counts>,
}

pub struct Tally {
    wanted: Duration,
    /// There is a window on a screen. Without one, nothing is in front.
    pub has_screen: bool,
    started: Instant,
    /// The last frame of the display, and since when the window has been in front.
    last: Instant,
    front: Option<Instant>,
    longest: Duration,
    /// It has not been in front all the time.
    broken: bool,
    /// GPUI keeps the log that tells how many frames were submitted.
    pub is_traced: bool,
    requested: usize,
    /// Rounds that had a first frame.
    opened: usize,
    sums: [Sum; Class::ALL.len()],
}

impl Tally {
    /// A session that is to take this long.
    pub fn new(wanted: Duration, now: Instant) -> Self {
        Self {
            wanted,
            has_screen: true,
            started: now,
            last: now,
            front: None,
            longest: Duration::ZERO,
            broken: false,
            is_traced: true,
            requested: 0,
            opened: 0,
            sums: Default::default(),
        }
    }

    /// The first round begins, which is where the session starts to count.
    pub fn begin(&mut self, now: Instant) {
        (self.started, self.last) = (now, now);
    }

    /// The session was busy with itself, such as with asking for the footprint, which
    /// takes a while. No frame could come. That is no time in front, because nobody
    /// saw it, and if it was long, anything may have happened.
    pub fn resume(&mut self, now: Instant) {
        let gap = now - std::mem::replace(&mut self.last, now);
        self.front = match self.front {
            Some(since) if gap <= STILL => Some(since + gap),
            _ => None,
        };
        self.broken |= gap > STILL;
    }

    /// Something has happened between two rounds.
    pub fn interrupt(&mut self) {
        (self.front, self.broken) = (None, true);
    }

    pub fn elapsed(&self, now: Instant) -> Duration {
        now - self.started
    }

    /// Whether nothing is to be gained by another round. Time in front is shorter
    /// than all the time that has passed, and is what was asked for.
    pub fn is_over(&self, now: Instant) -> bool {
        match self.broken {
            true => self.elapsed(now) >= self.wanted,
            false => self.longest >= self.wanted,
        }
    }

    /// Takes note of a frame of the display during a round.
    pub fn frame(&mut self, round: &mut Round, in_front: bool, now: Instant) {
        let gap = now - std::mem::replace(&mut self.last, now);
        let stood_still = gap > STILL;
        round.samples.gap = round.samples.gap.max(gap);
        if stood_still {
            round.still += gap;
        }
        if !in_front {
            round.away += gap;
        }
        if !in_front || stood_still {
            self.front = None;
            self.broken = true;
        }
        if in_front {
            let since = *self.front.get_or_insert(now);
            self.longest = self.longest.max(now - since);
        }
    }

    /// Adds a round to those of its class.
    pub fn end(&mut self, mut round: Round, end: End) -> Class {
        round.settle();
        let class = round.class(end);
        self.broken |= class != Class::Front;
        self.requested += 1;
        self.opened += usize::from(!round.samples.first.is_empty());
        let sum = &mut self.sums[class as usize];
        sum.rounds += 1;
        sum.samples.add(round.samples);
        if let Some(counts) = round.counts {
            let all = sum.counts.get_or_insert_default();
            all.decoded += counts.decoded;
            all.advanced += counts.advanced;
            all.dropped += counts.dropped;
            all.stalls += counts.stalls;
            all.failed += counts.failed;
            all.unordered += counts.unordered;
        }
        class
    }

    pub fn sum(&mut self, class: Class) -> &mut Sum {
        &mut self.sums[class as usize]
    }

    /// Why this was not a session in front from its beginning to its end, if so.
    pub fn shortfall(&self) -> Option<String> {
        let rounds = |class: Class| self.sums[class as usize].rounds;
        let mut reasons = Vec::new();
        if !self.has_screen {
            reasons.push("nothing was drawn on a screen".into());
        }
        if rounds(Class::Front) == 0 {
            reasons.push("no round was completed in front".into());
        }
        for class in [Class::Back, Class::Interrupted, Class::Invalid] {
            if let count @ 1.. = rounds(class) {
                reasons.push(format!("{count} {}", class.name()));
            }
        }
        if self.longest < self.wanted {
            reasons.push(format!(
                "in front for {} s at a time instead of {} s",
                self.longest.as_secs(),
                self.wanted.as_secs()
            ));
        }
        (!reasons.is_empty()).then(|| reasons.join(", "))
    }

    /// What the numbers come from, and what they may be called.
    pub fn verdict(&self) -> String {
        let rounds = Class::ALL.map(|class| {
            let count = self.sums[class as usize].rounds;
            format!("{count} {}", class.name())
        });
        let session = match self.shortfall() {
            None => "completed foreground session".into(),
            Some(reasons) => format!("NOT a completed foreground session: {reasons}"),
        };
        let front = self.sums[Class::Front as usize].counts;
        let front = front.map_or("not measured".into(), |it| {
            format!(
                "{} advanced, {} dropped, {} stalls, {} failed",
                it.advanced, it.dropped, it.stalls, it.failed
            )
        });
        let submitted = match self.is_traced {
            true => "",
            false => "submitted: not measured\n",
        };
        format!(
            "rounds: {} requested, {} with a first frame, {}\n\
             frames in front: {front}\n\
             longest time in front: {} s of {} s\n\
             {submitted}presented: not measured\n\
             {session}",
            self.requested,
            self.opened,
            rounds.join(", "),
            self.longest.as_secs(),
            self.wanted.as_secs(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TICK: Duration = Duration::from_millis(8);
    const COUNTS: Counts = Counts {
        decoded: 200,
        advanced: 180,
        dropped: 3,
        stalls: 1,
        failed: 0,
        unordered: 0,
    };

    /// A session with a clock that the test moves.
    struct Session {
        tally: Tally,
        now: Instant,
    }

    impl Session {
        fn new(seconds: u64) -> Self {
            let now = Instant::now();
            let mut tally = Tally::new(Duration::from_secs(seconds), now);
            tally.begin(now);
            Self { tally, now }
        }

        fn watch(&mut self, round: &mut Round, seconds: u64, in_front: bool) {
            let end = self.now + Duration::from_secs(seconds);
            while self.now < end {
                self.now += TICK;
                self.tally.frame(round, in_front, self.now);
            }
        }

        /// A round as it should be.
        fn good(&mut self, seconds: u64, in_front: bool) -> Round {
            let mut round = Round {
                counts: Some(COUNTS),
                ..Round::default()
            };
            round.samples.first.push(Duration::from_millis(20));
            self.watch(&mut round, seconds, in_front);
            round
        }
    }

    fn rounds(tally: &mut Tally) -> [usize; 4] {
        Class::ALL.map(|class| tally.sum(class).rounds)
    }

    #[test]
    fn a_session_in_front_all_the_time_is_complete() {
        let mut session = Session::new(20);
        for _ in 0..5 {
            let round = session.good(5, true);
            assert_eq!(session.tally.end(round, End::Done), Class::Front);
        }
        assert!(session.tally.is_over(session.now));
        assert_eq!(session.tally.shortfall(), None);
        let front = session.tally.sum(Class::Front);
        assert_eq!((front.rounds, front.samples.first.len()), (5, 5));
        assert_eq!(front.counts.unwrap().dropped, 15);
        let verdict = session.tally.verdict();
        assert!(verdict.starts_with("rounds: 5 requested, 5 with a first frame, 5 front, 0 back"));
        assert!(verdict.ends_with("\ncompleted foreground session"));
    }

    /// The first version of the measurement wrote zeros for these.
    #[test]
    fn a_round_without_a_player_is_not_one_without_dropped_frames() {
        let mut session = Session::new(1);
        for end in [End::Invalid("no poster"), End::Done] {
            let mut round = Round::default();
            session.watch(&mut round, 1, true);
            assert_eq!(session.tally.end(round, end), Class::Invalid);
        }
        assert_eq!(rounds(&mut session.tally), [0, 0, 0, 2]);
        assert_eq!(session.tally.sum(Class::Invalid).counts, None);
        assert_eq!(session.tally.sum(Class::Front).counts, None);
        assert_eq!((session.tally.requested, session.tally.opened), (2, 0));
        let shortfall = session.tally.shortfall().unwrap();
        assert!(shortfall.starts_with("no round was completed in front, 2 invalid"));
    }

    #[test]
    fn what_an_interrupted_round_has_seen_stays_out_of_the_others() {
        let mut session = Session::new(4);
        let good = session.good(4, true);
        session.tally.end(good, End::Done);
        let lost = session.good(4, true);
        let class = session
            .tally
            .end(lost, End::Interrupted("the player is gone"));
        assert_eq!(class, Class::Interrupted);
        assert_eq!(session.tally.sum(Class::Front).counts, Some(COUNTS));
        assert_eq!(session.tally.sum(Class::Interrupted).counts, Some(COUNTS));
        // Long enough in front, but not undisturbed.
        assert_eq!(session.tally.shortfall().unwrap(), "1 interrupted");
    }

    #[test]
    fn a_moment_behind_another_app_is_enough_to_count_separately() {
        let mut session = Session::new(9);
        let mut round = session.good(4, true);
        session.watch(&mut round, 1, false);
        session.watch(&mut round, 4, true);
        assert!(round.still.is_zero() && round.away >= Duration::from_millis(990));
        assert_eq!(session.tally.end(round, End::Done), Class::Back);
        let shortfall = session.tally.shortfall().unwrap();
        assert!(shortfall.contains("1 back"));
        assert!(
            shortfall.ends_with("in front for 3 s at a time instead of 9 s"),
            "{shortfall}"
        );
    }

    /// Without frames of the display there is nobody to notice who is in front.
    #[test]
    fn a_window_that_was_covered_was_not_in_front() {
        let mut session = Session::new(8);
        let mut round = session.good(4, true);
        session.now += Duration::from_secs(12);
        session.watch(&mut round, 4, true);
        assert!(round.away.is_zero() && round.still > Duration::from_secs(12));
        assert_eq!(session.tally.end(round, End::Done), Class::Back);
        assert!(session.tally.longest < Duration::from_secs(5));
        assert!(session.tally.shortfall().is_some());
    }

    #[test]
    fn a_round_without_a_player_adds_no_frames_of_the_window() {
        let mut session = Session::new(1);
        let mut round = Round::default();
        round.samples.submitted = 500;
        round.samples.draws.push(TICK);
        session.tally.end(round, End::Invalid("no poster"));
        let sum = &session.tally.sum(Class::Invalid).samples;
        assert_eq!((sum.submitted, sum.draws.len()), (0, 0));
    }

    #[test]
    fn work_between_rounds_is_not_a_covered_window() {
        let mut session = Session::new(7);
        let round = session.good(4, true);
        session.tally.end(round, End::Done);
        session.now += Duration::from_millis(400);
        session.tally.resume(session.now);
        let round = session.good(4, true);
        assert_eq!(session.tally.end(round, End::Done), Class::Front);
        assert_eq!(session.tally.shortfall(), None);
    }

    /// A slow frame is not a covered window.
    #[test]
    fn a_slow_frame_does_not_end_the_time_in_front() {
        let mut session = Session::new(8);
        let mut round = session.good(4, true);
        session.now += STILL - TICK;
        session.watch(&mut round, 4, true);
        assert_eq!(session.tally.end(round, End::Done), Class::Front);
        assert_eq!(session.tally.shortfall(), None);
    }

    #[test]
    fn a_session_without_a_screen_is_none_in_front() {
        let mut session = Session::new(4);
        session.tally.has_screen = false;
        let round = session.good(5, true);
        session.tally.end(round, End::Done);
        let shortfall = session.tally.shortfall();
        assert_eq!(shortfall.unwrap(), "nothing was drawn on a screen");
    }

    #[test]
    fn time_that_nobody_saw_is_no_time_in_front() {
        let mut session = Session::new(3600);
        for _ in 0..2 {
            let round = session.good(4, true);
            session.tally.end(round, End::Done);
            session.now += Duration::from_secs(3600);
            session.tally.resume(session.now);
        }
        assert!(session.tally.longest < Duration::from_secs(5));
        assert!(session.tally.is_over(session.now));
        assert!(session.tally.shortfall().is_some());
    }

    /// Otherwise a session could end a moment before it has what it claims.
    #[test]
    fn a_session_in_front_goes_on_until_it_was_long_enough() {
        let mut session = Session::new(10);
        let round = session.good(9, true);
        session.tally.end(round, End::Done);
        session.now += Duration::from_millis(400);
        session.tally.resume(session.now);
        let mut round = session.good(0, true);
        while session.now - session.tally.started < Duration::from_secs(10) {
            session.now += TICK;
            session.tally.frame(&mut round, true, session.now);
        }
        assert!(!session.tally.is_over(session.now), "only 9.6 s in front");
        session.watch(&mut round, 1, true);
        session.tally.end(round, End::Done);
        assert!(session.tally.is_over(session.now));
        assert_eq!(session.tally.shortfall(), None);
    }

    /// Rounds that fail at once hardly add to the time in front.
    #[test]
    fn a_session_that_cannot_be_complete_ends_on_time() {
        let mut session = Session::new(5);
        while !session.tally.is_over(session.now) {
            let mut round = Round::default();
            session.now += TICK;
            session.tally.frame(&mut round, true, session.now);
            session.tally.end(round, End::Invalid("no poster"));
            session.now += 4 * TICK;
            session.tally.resume(session.now);
        }
        assert!(session.tally.elapsed(session.now) < Duration::from_millis(5_100));
    }

    #[test]
    fn stopping_early_is_not_completing() {
        let mut session = Session::new(1800);
        let round = session.good(60, true);
        session.tally.end(round, End::Done);
        assert!(!session.tally.is_over(session.now));
        let shortfall = session.tally.shortfall().unwrap();
        assert!(shortfall.ends_with("in front for 59 s at a time instead of 1800 s"));
    }
}
