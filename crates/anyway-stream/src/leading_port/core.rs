// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! What all leading ports of one clock have in common: home's word, the time
//! that is given or held, whose it is and how good, and the question about a
//! jump of home's time.
//!
//! It is decided here, once, so that all the networks led have one time. Each
//! port takes it whole, with its number, and says it in its own network. A
//! port that stands still, or has gone, holds up none of the others.

use super::*;

/// How many jumps of home's time within [`LEAPS_NS`] make a person be asked.
const LEAPS: usize = 3;
const LEAPS_NS: i64 = 600 * S;
/// So long in a row a lesser clock has to give the same time until the best
/// one that stood is forgotten.
const FORGOTTEN_NS: i64 = 24 * 3600 * S;
/// So long a clock that jumped again and again has to be steady until it is
/// believed again without an answer.
const STEADY_NS: i64 = 3600 * S;
/// A port that has done no pass for this long stands still.
pub(super) const STANDS_STILL_NS: i64 = 2 * S;
/// timeTraceable (IEEE 1588-2019 Table 37).
const FLAG_TIME_TRACEABLE: u16 = 0x0010;

/// What waits for one network, or for all those that have the time given
/// here: the jump, or would-be jump, and what a person has agreed to: void
/// when the jump is another one or home's clock is lost, once it was had. A
/// figure that only drifts, as two clocks do, is the same jump's.
#[derive(Debug, Clone, Default)]
pub(super) struct Waits {
    pub(super) jump: Option<Jump>,
    /// The figure when it was last weighed.
    pub(super) last: Option<i64>,
    pub(super) had_home: bool,
    pub(super) yes: Option<Yes>,
}

impl Waits {
    /// Which jump waits now: the same one as long as it is within 1 ms of the
    /// figure it was given. `lost`: whether home's clock was, since the last
    /// time. Gives whether there is one to speak of.
    fn weigh(
        &mut self,
        source: Source,
        lost: bool,
        ns: Option<i64>,
        doubt: Option<JumpDoubt>,
        numbers: &mut u64,
    ) -> bool {
        if lost || !matches!(source, Source::Good | Source::Doubted) {
            self.jump = None;
            if std::mem::take(&mut self.had_home) {
                self.yes = None;
            }
        }
        if source != Source::Good {
            return false;
        }
        self.had_home = true;
        let same = self
            .jump
            .is_some_and(|jump| jump.doubt == doubt && jump.near(ns));
        let drifts = self.jump.is_some_and(|jump| jump.doubt == doubt)
            && self.last.zip(ns).is_some_and(|(was, is)| near(was, is));
        self.last = ns;
        if !same {
            *numbers += 1;
            self.jump = Some(Jump {
                number: *numbers,
                ns,
                doubt,
            });
            if self.yes == Some(Yes::Jump) && !drifts {
                self.yes = None;
            }
        }
        true
    }

    /// Home stepped since: a yes to another jump is void. Joining was no yes
    /// to a jump that home made later.
    pub(super) fn stepped(&mut self) {
        if self.had_home {
            self.yes = None;
        }
    }

    pub(super) fn far(&self) -> bool {
        self.jump.is_none_or(|jump| jump.far())
    }
}

/// What a person said yes to at one port, for the others that ask the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Agreed {
    Jump(Jump),
    HomeKnown,
}

/// Home's time as it was last taken without a doubt, and the best that a leader
/// said of it: one that gives the same time in its place, and says less of it,
/// takes nothing from that.
#[derive(Debug, Clone, Copy)]
struct Stood {
    line: ClockModel,
    /// The computer slept since: the local clock may have stood still, and all
    /// that is known of the time is that it did not go back.
    slept: bool,
    said: Said,
    /// When the first doubt about the time since began: what the crystal
    /// drifted counts up to here, or a question would answer itself in time.
    doubted_ns: Option<i64>,
}

impl Stood {
    /// Whether home's time `now` is another one. `None` when nobody can tell.
    fn left_by(&self, now: ClockModel) -> Option<bool> {
        if !self.slept {
            let until = self.doubted_ns.unwrap_or(now.local_ref);
            return Some(left(self.line, now, until));
        }
        let back = now.ptp_ref < self.line.ptp_ref.saturating_sub(APART_NS);
        back.then_some(true)
    }
}

/// What a clock says of its time: whether it is traceable, and its class.
type Said = (bool, u8);

/// Whether a clock that says `now` is worse than one that said `than`.
fn worse(now: Said, than: Said) -> bool {
    (than.0 && !now.0) || now.1 > than.1
}

/// The better of both, each by itself.
fn best(a: Said, b: Said) -> Said {
    (a.0 || b.0, a.1.min(b.1))
}

/// The same for a clock that jumped again and again: class 7 is class 6 in
/// holdover within its limits (IEEE 1588-2019 7.6.2.5), and no worse here.
fn worse_than_steady(now: Said, than: Said) -> bool {
    let class = if now.1 == 7 { 6 } else { now.1 };
    worse((now.0, class), than)
}

/// What the ports need between two words: a copy, so that a flood in one
/// network never holds up another.
#[derive(Debug, Clone, Default)]
pub(super) struct View {
    /// Of which of the computer's sleeps home's word knows.
    pub(super) resumes: Option<u64>,
    /// What would be said of home's time now, if it can be given.
    pub(super) name: Option<Name>,
    pub(super) time: Option<ClockModel>,
    /// The last grandmaster of home whose time was given.
    pub(super) named: Option<ClockIdentity>,
    pub(super) spread_ns: i64,
    /// The numbers of this clock's leading ports.
    pub(super) ports: Arc<[u16]>,
}

/// See the module.
pub(crate) struct Core {
    pub(super) comes_back: ComesBack,
    path_trace: bool,
    step_limit: Option<u16>,
    unattended: bool,
    me: ClockIdentity,
    ports: Arc<[u16]>,

    /// When home's word was last taken, and the word.
    pub(super) now_ns: i64,
    pub(super) word: Option<HomeWord>,
    /// Since when home's time is good without a step, and when it last was.
    good_since: Option<i64>,
    good_last: Option<i64>,
    /// Times home's clock was lost.
    had_home: bool,
    pub(super) losses: u64,
    /// The Sync after which home's leader was given up: it is back with the
    /// next one.
    dead_sync: Option<i64>,
    /// The last grandmaster of home whose time was given, and how long that
    /// name is still good without its clock, once home follows another.
    pub(super) named: Option<ClockIdentity>,
    named_until: i64,
    /// When home's steps from its grandmaster changed: when, whose, how many.
    steps: VecDeque<(i64, ClockIdentity, u16)>,
    circle_ns: Option<i64>,
    pub(super) spread: Spread,
    pub(super) seen: NetworkSeen,
    pub(super) home_known: bool,
    home_unknown_since: Option<i64>,

    /// The time given, with its name; its number, another one each time it is
    /// set; and why it is held, if it is.
    pub(super) given: Option<Given>,
    pub(super) number: u64,
    pub(super) held: Option<LeadWhy>,
    /// The number of the last one that was far from the one before, with a
    /// port that stood still not asked.
    pub(super) unasked: u64,
    pub(super) drift: f64,
    /// The ports that give it, and when each last did a pass.
    givers: Vec<(u16, i64)>,
    pub(super) waits: Waits,
    jumps: u64,
    /// The last yes that is meant for all networks: its number, and to what.
    pub(super) agreed: (u64, Option<Agreed>),

    stood: Option<Stood>,
    /// Since when only lesser clocks than that led home, in a row and with the
    /// same time, and the best that they said.
    lesser: Option<(i64, Said)>,
    /// Home's last good time, and when it jumped lately.
    last_good: Option<ClockModel>,
    leaps: VecDeque<i64>,
    doubt: Option<JumpDoubt>,
    /// Since when home's time is good and has not jumped, and whether it was
    /// then one that this computer's crystal may have left since it stood. Only
    /// then is that known: later on, the drift would explain any time.
    steady: Option<(i64, bool)>,
    /// Since when a clock that is no worse than what stood leads home, while
    /// there is a doubt.
    fit_since: Option<i64>,
}

impl Core {
    pub(crate) fn new(config: &LeadConfig, me: ClockIdentity) -> Core {
        let seen = config.seen.clone().unwrap_or_default();
        let BothSeen { home: seen, .. } = seen;
        Core {
            comes_back: config.comes_back,
            path_trace: config.path_trace,
            step_limit: config.step_limit,
            unattended: config.unattended,
            me,
            ports: Arc::default(),
            now_ns: i64::MIN,
            word: None,
            good_since: None,
            good_last: None,
            had_home: false,
            losses: 0,
            dead_sync: None,
            named: None,
            named_until: 0,
            steps: VecDeque::new(),
            circle_ns: None,
            spread: Spread::default(),
            home_known: seen.is_empty(),
            home_unknown_since: None,
            seen,
            given: None,
            number: 0,
            held: None,
            unasked: 0,
            drift: 0.0,
            givers: Vec::new(),
            waits: Waits::default(),
            jumps: 0,
            agreed: (0, None),
            stood: None,
            lesser: None,
            last_good: None,
            leaps: VecDeque::new(),
            doubt: None,
            steady: None,
            fit_since: None,
        }
    }

    /// Whether `config` says of home what the ports there are were told: what
    /// is decided once for all has one setting.
    pub(crate) fn agrees(&self, config: &LeadConfig) -> bool {
        let of = (config.comes_back, config.path_trace, config.step_limit);
        of == (self.comes_back, self.path_trace, self.step_limit)
            && config.unattended == self.unattended
    }

    pub(super) fn add(&mut self, port: u16, config: &LeadConfig) {
        if let Some(BothSeen { home, .. }) = &config.seen {
            for name in &home.leaders {
                NetworkSeen::learn(&mut self.seen.leaders, *name, true, |_| true);
            }
        }
        self.ports = self.ports.iter().copied().chain([port]).collect();
    }

    /// The port is gone for good: nothing of the others changes.
    pub(super) fn remove(&mut self, port: u16) {
        self.leave(port);
        self.ports = self.ports.iter().copied().filter(|n| *n != port).collect();
    }

    pub(super) fn view(&self) -> View {
        let home = self.word.as_ref();
        View {
            resumes: home.map(|home| home.resumes),
            name: self.name(),
            time: self.time(),
            named: self.named,
            spread_ns: home.map_or(0, |home| home.spread_ns),
            ports: self.ports.clone(),
        }
    }

    // ------------------------------------------------------ home, digested

    /// Takes home's word. One that was given before the last one and comes
    /// after it, as when two ports ask at one moment, changes nothing: taken,
    /// it would make three jumps of one, there, back and there again.
    pub(super) fn take(&mut self, word: HomeWord, now_ns: i64) {
        if self
            .word
            .as_ref()
            .is_some_and(|last| word.number < last.number)
        {
            return;
        }
        // The moment it was asked for is not in the words' order.
        let now_ns = now_ns.max(self.now_ns);
        self.now_ns = now_ns;
        self.me = word.identity;
        let before = self.word.take();
        let mut accepted = None;
        if let Some(before) = &before {
            if before.resumes != word.resumes {
                self.slept();
            }
            if before.returns != word.returns {
                // Its cable may be in another network now.
                self.home_known = self.seen.is_empty();
                self.home_unknown_since = None;
            }
            if before.accepted.0 != word.accepted.0 {
                accepted = Some(word.accepted.1);
            }
            if before.generation != word.generation {
                self.good_since = None;
                self.steady = None;
                self.waits.stepped();
            }
        }
        if word.circle_ns > self.circle_ns {
            self.circle_ns = word.circle_ns;
        }
        self.count_steps(&word, now_ns);
        if !word.serving {
            self.spread.take(word.spread_ns, now_ns);
        }
        if let Some(leader) = &word.leader {
            let until = leader.sync_ns.saturating_add(leader.patience_ns);
            if now_ns >= until {
                self.dead_sync = Some(leader.sync_ns);
            }
            if self.named == Some(leader.announce.grandmaster) {
                self.named_until = until;
            }
        }
        self.word = Some(word);
        let source = self.source(now_ns);
        match source {
            Source::Good => {
                self.had_home = true;
                self.good_since.get_or_insert(now_ns);
                self.good_last = Some(now_ns);
                self.recognise_home(now_ns);
                self.doubt_it(now_ns);
            }
            Source::Doubted => self.not_good(),
            _ => {
                self.not_good();
                self.lesser = None;
                self.losses += u64::from(std::mem::take(&mut self.had_home));
            }
        }
        if self.givers.is_empty() {
            return;
        }
        let ns = self.jump_ns(now_ns);
        let stands = self
            .waits
            .weigh(source, false, ns, self.doubt, &mut self.jumps);
        // The person at home has seen this very jump.
        let seen = accepted.zip(ns).is_some_and(|(a, b)| near(a, b));
        if stands && seen && self.held.is_some() {
            self.waits.yes = Some(Yes::Jump);
        }
    }

    /// Whatever has to be so for a while without a break begins anew.
    fn not_good(&mut self) {
        self.good_since = None;
        self.steady = None;
        self.fit_since = None;
    }

    /// The computer slept: whatever was proven was so before, and the local
    /// clock may have stood still, so no line holds any more. What was known
    /// of home's clock, and a doubt about it, stay.
    fn slept(&mut self) {
        self.good_last = None;
        self.home_known = self.seen.is_empty();
        self.home_unknown_since = None;
        self.given = None;
        self.held = None;
        self.givers.clear();
        self.waits.yes = None;
        if let Some(stood) = &mut self.stood {
            stood.slept = true;
        }
        self.last_good = None;
        self.steady = None;
        self.fit_since = None;
        self.lesser = None;
        self.leaps.clear();
    }

    /// The step rule against circles.
    fn count_steps(&mut self, word: &HomeWord, now_ns: i64) {
        let (Some(leader), Some(limit)) = (&word.leader, self.step_limit) else {
            return;
        };
        let named = (leader.announce.grandmaster, leader.announce.steps_removed);
        if self.steps.back().map(|(_, gm, steps)| (*gm, *steps)) != Some(named) {
            self.steps.push_back((now_ns, named.0, named.1));
        }
        // The last change older than that says what stood then.
        while self.steps.len() > 1 && now_ns - self.steps[1].0 > RISE_NS {
            self.steps.pop_front();
        }
        let same = self.steps.iter().filter(|(_, gm, _)| *gm == named.0);
        let least = same.map(|(_, _, steps)| *steps).min().unwrap_or(named.1);
        if named.1.saturating_add(1) >= limit || named.1 - least >= RISE {
            self.circle_ns = Some(now_ns);
        }
    }

    pub(super) fn source(&self, now_ns: i64) -> Source {
        let Some(home) = &self.word else {
            return Source::Never;
        };
        let lately = |at: Option<i64>| at.is_some_and(|at| now_ns - at < OVER_NS);
        if home.serving {
            return Source::Good;
        }
        if lately(self.circle_ns) {
            return Source::Circle;
        }
        if home.step_held {
            return Source::StepHeld;
        }
        let leader = home.leader.as_ref();
        let leads = leader.is_some_and(|leader| self.dead_sync != Some(leader.sync_ns));
        match self.good_last {
            _ if leads && home.time.is_some() => Source::Good,
            None => Source::Never,
            // Of another grandmaster it has no time yet: for a while the name
            // before is still good.
            Some(last)
                if leads
                    && now_ns - last < DOUBT_NS
                    && (!self.new_name() || now_ns < self.named_until) =>
            {
                Source::Doubted
            }
            _ => Source::Lost,
        }
    }

    /// Whether home's leader names another grandmaster than the last one whose
    /// time was given.
    pub(super) fn new_name(&self) -> bool {
        let leader = self.word.as_ref().and_then(|home| home.leader.as_ref());
        leader.map(|leader| leader.announce.grandmaster) != self.named
    }

    fn recognise_home(&mut self, now_ns: i64) {
        let Some(home) = &self.word else { return };
        let names = home
            .leader
            .as_ref()
            .map(|leader| [leader.port.clock, leader.announce.grandmaster]);
        // Its own clock leads: it gives nobody else's time.
        let Some(names) = names.filter(|_| !home.serving) else {
            return;
        };
        self.home_known |= self.seen.fits(&names, &[]);
        if self.home_known {
            self.home_unknown_since = None;
            for name in names {
                let kept = &mut self.seen.leaders;
                NetworkSeen::learn(kept, name, true, |kept| names.contains(&kept));
            }
        } else {
            self.home_unknown_since.get_or_insert(now_ns);
        }
    }

    pub(super) fn home_unknown_for(&self, now_ns: i64) -> i64 {
        self.home_unknown_since.map_or(0, |since| now_ns - since)
    }

    pub(super) fn serving(&self) -> bool {
        self.word.as_ref().is_some_and(|home| home.serving)
    }

    pub(super) fn lock_stood(&self, now_ns: i64) -> bool {
        let since = self.good_since;
        self.serving() || since.is_some_and(|since| now_ns - since >= PROVEN_NS)
    }

    // ------------------------------------------- a jump that is not believed

    /// Whether home's time jumped, and whether a person has to say that it is
    /// right: when its clock came back worse than it was, or jumps again and
    /// again. A machine that nobody attends takes it all the same.
    fn doubt_it(&mut self, now_ns: i64) {
        let Some(home) = &self.word else { return };
        let Some(time) = home.time else { return };
        let line = ClockModel {
            local_ref: now_ns,
            ptp_ref: time.ptp_ns(now_ns),
            drift: home.drift,
        };
        let leapt = self.last_good.is_some_and(|last| left(last, line, now_ns));
        self.last_good = Some(line);
        if leapt {
            self.leaps.push_back(now_ns);
            self.steady = None;
        }
        let explained = |stood: Stood| !left(stood.line, line, now_ns);
        let explained = self.stood.is_none_or(explained);
        let (steady, at_first) = *self.steady.get_or_insert((now_ns, explained));
        let steady = now_ns - steady >= STEADY_NS && at_first && explained;
        while self.leaps.len() > LEAPS
            || self.leaps.front().is_some_and(|at| now_ns - at >= LEAPS_NS)
        {
            self.leaps.pop_front();
        }
        let said = said(home);
        let away = self.stood.map(|stood| (stood, stood.left_by(line)));
        let stood = match away {
            Some((stood, Some(true))) => stood,
            // A doubt from before a sleep: it ends as any other does.
            Some((stood, None)) if self.doubt.is_some() => stood,
            _ => return self.settle(now_ns, false),
        };
        self.lesser = None;
        if self.unattended {
            return;
        }
        let again = self.doubt == Some(JumpDoubt::Again);
        let worse = if again {
            worse_than_steady(said, stood.said)
        } else {
            worse(said, stood.said)
        };
        if worse || self.doubt.is_none() {
            self.fit_since = None;
        } else {
            self.fit_since.get_or_insert(now_ns);
        }
        // One that shows itself for a moment ends no doubt.
        let fits = self.serving() || self.fit_since.is_some_and(|at| now_ns - at >= PROVEN_NS);
        let fits = !worse && fits && self.lock_stood(now_ns);
        self.doubt = match self.doubt {
            Some(JumpDoubt::Again) if !(fits && steady) => self.doubt,
            None | Some(JumpDoubt::Worse) if self.leaps.len() >= LEAPS => Some(JumpDoubt::Again),
            None if worse => Some(JumpDoubt::Worse),
            Some(JumpDoubt::Worse) if !fits => self.doubt,
            _ => None,
        };
        if let (Some(_), Some(stood)) = (self.doubt, &mut self.stood) {
            stood.doubted_ns.get_or_insert(now_ns);
        }
        if self.doubt.is_none() && self.lock_stood(now_ns) {
            self.settle(now_ns, false);
        }
    }

    /// Home's time is right as it is now. What the best clock said of it is
    /// kept while others have the same time, this computer's own among them,
    /// until they have led for a day in a row; and a better one counts once its
    /// lock has stood. `anew`: a person has said yes to the clock that leads now,
    /// and it is measured by itself from here on.
    fn settle(&mut self, now_ns: i64, anew: bool) {
        self.doubt = None;
        let (Some(line), Some(home)) = (self.last_good, &self.word) else {
            return;
        };
        let now = said(home);
        let kept = !anew || home.serving;
        let before = self.stood.map(|stood| stood.said).filter(|_| kept);
        let said = match before {
            None => {
                self.lesser = None;
                now
            }
            Some(before) if !self.lock_stood(now_ns) => before,
            Some(before) if !worse(now, before) => {
                self.lesser = None;
                best(now, before)
            }
            Some(before) => {
                let (since, day) = self.lesser.unwrap_or((now_ns, now));
                let day = best(day, now);
                let over = now_ns - since >= FORGOTTEN_NS;
                self.lesser = (!over).then_some((since, day));
                if over {
                    day
                } else {
                    best(now, before)
                }
            }
        };
        self.stood = Some(Stood {
            line,
            slept: false,
            said,
            doubted_ns: None,
        });
    }

    // ------------------------------------------------- the time, and its name

    fn time(&self) -> Option<ClockModel> {
        let home = self.word.as_ref()?;
        home.time.filter(|_| !home.step_held)
    }

    /// What is said of home's time now, if that can be given.
    fn name(&self) -> Option<Name> {
        let home = self.word.as_ref()?;
        if home.serving {
            return Some(Name {
                announce: home.own,
                flags: home.own_flags,
                path: self.path(&Path::default()),
            });
        }
        home.time?;
        let leader = home.leader.as_ref().filter(|_| !home.step_held)?;
        Some(Name {
            announce: passed_on(&leader.announce, ACCURACIES[self.spread.class]),
            flags: leader.flags & FLAGS_PASSED_ON,
            path: self.path(&leader.path),
        })
    }

    fn path(&self, before: &Path) -> Path {
        if self.path_trace {
            before.and(self.me)
        } else {
            Path::default()
        }
    }

    /// Its own name, for time that is held: no better than it is.
    fn own_name(&self) -> Name {
        let last = self.given.as_ref().map(|given| &given.name);
        Name {
            announce: Announce {
                origin_ns: 0,
                utc_offset: last.map_or(37, |name| name.announce.utc_offset),
                priority1: HOLDING_PRIORITY1,
                clock_class: quality::CLASS_DEFAULT,
                clock_accuracy: quality::ACCURACY_UNKNOWN,
                variance: quality::VARIANCE_UNKNOWN,
                priority2: 128,
                grandmaster: self.me,
                steps_removed: 0,
                time_source: OSCILLATOR,
            },
            flags: last.map_or(FLAG_PTP_TIMESCALE, |name| name.flags & FLAG_PTP_TIMESCALE),
            path: self.path(&Path::default()),
        }
    }

    /// How far home's time is ahead of the one given.
    pub(super) fn jump_ns(&self, now_ns: i64) -> Option<i64> {
        let given = self.given.as_ref()?;
        let time = self.time()?.ptp_ns(now_ns);
        Some(time.saturating_sub(given.line.ptp_ns(now_ns)))
    }

    /// Whether a port that holds the time has its question about a jump still.
    /// Another port may have gone on just now, or been told yes.
    pub(crate) fn asks_still(&self) -> bool {
        self.held.is_some() && self.waits.yes.is_none()
    }

    /// Whether other ports give a time that home's has left: they hold it, or
    /// will with their next pass. Until they go on, `port` cannot begin with
    /// home's, or it would take them along before their time. One that stands
    /// still keeps nobody waiting.
    pub(super) fn others_wait(&self, port: u16, now_ns: i64) -> bool {
        let moves = |(n, at): &(u16, i64)| *n != port && now_ns - at < STANDS_STILL_NS;
        let far = |ns: i64| ns.abs() > APART_NS;
        self.givers.iter().any(moves) && (self.waits.far() || self.jump_ns(now_ns).is_none_or(far))
    }

    /// `port` gives time, and does a pass now.
    pub(super) fn gives(&mut self, port: u16, now_ns: i64) {
        if let Some(giver) = self.givers.iter_mut().find(|(n, _)| *n == port) {
            giver.1 = now_ns;
        }
    }

    /// Whether `port` and no other gives the time.
    fn alone(&self, port: u16) -> bool {
        self.givers.iter().all(|(n, _)| *n == port)
    }

    /// `port` gives home's time from now on, and so does every other one that
    /// gives time. `yes`: what a person has said there, and to which jump.
    pub(super) fn give(
        &mut self,
        port: u16,
        yes: (Option<Yes>, Option<Jump>),
        now_ns: i64,
    ) -> bool {
        // The others stand still, or they would have been waited for. If they
        // were to ask first, they still do when they wake.
        let moved = !self.alone(port) && self.waits.far();
        let asks = self.comes_back == ComesBack::Ask || self.doubt.is_some();
        let theirs = match (yes, self.waits.jump) {
            ((Some(Yes::Jump), Some(jump)), Some(waits)) => waits.near(jump.ns),
            _ => false,
        };
        if !self.go_on() {
            return false;
        }
        if moved && asks && !theirs {
            self.unasked = self.number;
        }
        if self.alone(port) || self.held.is_some() {
            self.jumps += 1;
            self.waits = Waits {
                jump: Some(Jump {
                    number: self.jumps,
                    ns: Some(0),
                    doubt: None,
                }),
                last: Some(0),
                had_home: true,
                yes: None,
            };
        }
        let doubted = yes.1.is_some_and(|jump| jump.doubt.is_some());
        // A person has seen what home's clock does. One who joined another
        // network, or answered about that alone, has not.
        let seen = theirs || (yes.0 == Some(Yes::Jump) && doubted);
        if seen {
            self.leaps.clear();
        }
        self.held = None;
        if seen || self.doubt.is_none() {
            self.settle(now_ns, seen);
        }
        if self.givers.iter().all(|(n, _)| *n != port) {
            self.givers.push((port, now_ns));
        }
        true
    }

    /// The time given is home's as it is now, with its name, in one go.
    pub(super) fn go_on(&mut self) -> bool {
        let time = self.word.as_ref().and_then(|home| home.time);
        let Some((line, name)) = time.zip(self.name()) else {
            return false;
        };
        if name.announce.grandmaster != self.me {
            self.named = Some(name.announce.grandmaster);
        }
        self.drift = self.word.as_ref().map_or(self.drift, |home| home.drift);
        self.given = Some(Given { line, name });
        self.number += 1;
        true
    }

    /// Goes on with the time given, in its own name: the first port that finds
    /// home's lost does it for all, so that they hold one line.
    pub(super) fn hold(&mut self, why: LeadWhy, now_ns: i64) {
        if self.held.is_none() {
            let Some(given) = &self.given else { return };
            let line = ClockModel {
                local_ref: now_ns,
                ptp_ref: given.line.ptp_ns(now_ns),
                drift: self.drift,
            };
            let name = self.own_name();
            self.given = Some(Given { line, name });
            self.number += 1;
        }
        self.held = Some(why);
    }

    /// `port` gives no time any more. What the others give stays as it is.
    pub(super) fn leave(&mut self, port: u16) {
        self.givers.retain(|(n, _)| *n != port);
        if self.givers.is_empty() {
            self.given = None;
            self.held = None;
        }
    }

    /// Weighs the jump that waits in the network of one port, which has
    /// another time than the one given here.
    pub(super) fn weigh(&mut self, waits: &mut Waits, losses: u64, ns: Option<i64>, now_ns: i64) {
        let source = self.source(now_ns);
        waits.weigh(
            source,
            losses != self.losses,
            ns,
            self.doubt,
            &mut self.jumps,
        );
    }
}

/// What the clock that leads home says of its time.
fn said(home: &HomeWord) -> Said {
    match &home.leader {
        Some(leader) if !home.serving => (
            leader.flags & FLAG_TIME_TRACEABLE != 0,
            leader.announce.clock_class,
        ),
        _ => (false, home.own.clock_class),
    }
}

/// Whether `now` is further from `before` than a line may drift on its own up
/// to `until`.
fn left(before: ClockModel, now: ClockModel, until: i64) -> bool {
    let at = now.local_ref;
    let drifted = until.min(at).saturating_sub(before.local_ref) / ORDINARY_DRIFT;
    now.ptp_ref.saturating_sub(before.ptp_ns(at)).abs() > APART_NS + drifted
}
