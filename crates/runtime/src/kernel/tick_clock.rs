//! The one tick due-computation: decides which declared ticks are due on a host frame.
//!
//! Mirrors `packages/almadar-runtime/src/time/TickScheduler.ts` as `useClientTicks` drives it on
//! web: ONE accumulator pass per host frame; an interval tick fires at most once per pass (missed
//! beats are dropped, the phase remainder is kept, so there is never a catch-up burst); an
//! interval of `"frame"` fires on every pass; a cron tick is checked at most once a second
//! and fires at most once per matching calendar minute; `pause`/`resume` stop the clock and reset
//! every tick's timestamp (not its accumulated phase) so the paused span is never counted.
//!
//! Pure: time comes in as `now_ms`, calendar time as a closure. Every host loop (CADisplayLink /
//! `withFrameNanos` / the egui and dioxus frame hooks) differences its own monotonic clock into
//! `now_ms`; this module never touches the kernel.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use orbital_core_base::value::Shared;
use orbital_core_base::cron::{cron_matches, parse_cron, CronFields};
use orbital_core_base::schema::types::{Orbital, OrbitalSchema, StringOrNumber};
use std::collections::BTreeSet;
use std::sync::Arc;

/// Cron ticks are re-checked at most this often (calendar-minute resolution is enough).
const CRON_CHECK_INTERVAL_MS: u64 = 1000;

/// One tick found due: the trait that runs it and the tick's name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TickRef {
    pub trait_name: Shared<String>,
    pub tick: Shared<String>,
}

pub type DueTicks = Vec<TickRef>;

/// When a clock wants its next pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NextDue {
    /// Milliseconds until the next instant of an interval, cron or deadline tick; `None` while none is ever due.
    pub in_ms: Option<u64>,
    /// A `"frame"` tick waits for the next picture its host draws (EXEC-TICK-11).
    pub picture: bool,
}

impl NextDue {
    /// The wait of a host that draws no pictures: a `"frame"` tick is due on its next pass.
    pub fn next_pass_in_ms(self) -> Option<u64> {
        if self.picture { Some(0) } else { self.in_ms }
    }
}

/// One calendar moment, in the viewer's local time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Calendar {
    pub minute: u32,
    pub hour: u32,
    pub day: u32,
    pub month: u32,
    /// 0 = Sunday .. 6 = Saturday.
    pub weekday: u32,
    /// Unique per calendar minute; dedups a match across the seconds of that minute.
    pub minute_key: i64,
}

impl Calendar {
    /// The host's wall clock in its own zone (`time_util::local_offset_minutes`: the browser's or the OS zone, UTC on a
    /// bare-metal host), the same zone `time/format` reads for `"local"`.
    pub fn local_now() -> Self {
        Self::at(orbital_core_base::time_util::now_millis())
    }

    /// The calendar moment of the instant `ms` (Unix milliseconds) in the host's zone: a kernel's tick pass reads its own
    /// clock here, so a configured or recorded clock moves cron as it moves deadlines.
    pub fn at(ms: i64) -> Self {
        use chrono::{Datelike, Timelike};
        let shifted = ms + i64::from(orbital_core_base::time_util::local_offset_minutes(ms)) * 60_000;
        let now = chrono::DateTime::from_timestamp_millis(shifted)
            .expect("the host clock answers a representable instant")
            .naive_utc();
        Self {
            minute: now.minute(),
            hour: now.hour(),
            day: now.day(),
            month: now.month(),
            weekday: now.weekday().num_days_from_sunday(),
            minute_key: i64::from(now.year()) * 100_000_000
                + i64::from(now.month0()) * 1_000_000
                + i64::from(now.day()) * 10_000
                + i64::from(now.hour()) * 100
                + i64::from(now.minute()),
        }
    }
}

/// What a row of the kernel's clock table is (`clock/table` `kind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClockKind {
    Interval,
    Cron,
    /// An armed row of a declared deadline tick.
    Tick,
    /// An armed event.
    Deadline,
}

impl ClockKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Interval => "interval",
            Self::Cron => "cron",
            Self::Tick => "tick",
            Self::Deadline => "deadline",
        }
    }
}

enum Schedule {
    EveryPass,
    Interval {
        interval_ms: u64,
        accumulated_ms: u64,
    },
    Cron {
        fields: Box<CronFields>,
        accumulated_ms: u64,
        last_fired_minute_key: i64,
    },
}

impl Schedule {
    fn repeats_as(&self, other: &Schedule) -> bool {
        match (self, other) {
            (Schedule::EveryPass, Schedule::EveryPass) => true,
            (Schedule::Interval { interval_ms: a, .. }, Schedule::Interval { interval_ms: b, .. }) => a == b,
            (Schedule::Cron { fields: a, .. }, Schedule::Cron { fields: b, .. }) => a == b,
            _ => false,
        }
    }
}

struct Entry {
    orbital: String,
    trait_name: Shared<String>,
    tick_name: Shared<String>,
    schedule: Schedule,
    last_ms: Option<u64>,
    while_visible: bool,
    /// Went off screen and has not been observed running since: the grid instants up to that observation are dropped.
    hidden: bool,
    /// The last pass or wake question found no instance in a state it runs in (EXEC-TICK-1): no wake is named for it.
    outside: bool,
}

impl Entry {
    /// Whether a pass has taken the start of its grid; a `frame` tick has none.
    fn captured(&self) -> bool {
        matches!(self.schedule, Schedule::EveryPass) || self.last_ms.is_some()
    }

    /// Move the grid to `now_ms`: whether an instant of it has come since it was last moved. The first move only takes
    /// the start.
    fn advance(&mut self, now_ms: u64, calendar: &mut impl FnMut() -> Calendar) -> bool {
        match &mut self.schedule {
            Schedule::EveryPass => true,
            Schedule::Interval { interval_ms, accumulated_ms } => match self.last_ms.replace(now_ms) {
                None => false,
                Some(last) => {
                    *accumulated_ms += now_ms.saturating_sub(last);
                    if *accumulated_ms >= *interval_ms {
                        *accumulated_ms %= *interval_ms;
                        true
                    } else {
                        false
                    }
                }
            },
            Schedule::Cron { fields, accumulated_ms, last_fired_minute_key } => match self.last_ms.replace(now_ms) {
                None => false,
                Some(last) => {
                    *accumulated_ms += now_ms.saturating_sub(last);
                    if *accumulated_ms < CRON_CHECK_INTERVAL_MS {
                        return false;
                    }
                    *accumulated_ms = 0;
                    let at = calendar();
                    if at.minute_key != *last_fired_minute_key && cron_matches(fields, at.minute, at.hour, at.day, at.month, at.weekday) {
                        *last_fired_minute_key = at.minute_key;
                        true
                    } else {
                        false
                    }
                }
            },
        }
    }

    /// Whether this tick is on screen, if it is `[visible]` (EXEC-TICK-4). The due pass and the next wake both read it, so
    /// no wake is named for a tick the pass would skip.
    fn visible(&self, away: bool, off_screen: &BTreeSet<String>) -> bool {
        !(self.while_visible && (away || off_screen.contains(self.trait_name.as_str())))
    }

    fn hide(&mut self) {
        self.hidden |= self.while_visible;
    }

    /// Back on screen at `now_ms`: keep the phase and drop every grid instant up to now, so the next one is strictly
    /// later (EXEC-TICK-4).
    fn rejoin(&mut self, now_ms: u64) {
        if !std::mem::take(&mut self.hidden) {
            return;
        }
        let (period, accumulated) = match &mut self.schedule {
            Schedule::EveryPass => return,
            Schedule::Interval { interval_ms, accumulated_ms } => (*interval_ms, accumulated_ms),
            Schedule::Cron { accumulated_ms, .. } => (CRON_CHECK_INTERVAL_MS, accumulated_ms),
        };
        if let Some(last) = self.last_ms.as_mut() {
            *accumulated = (*accumulated + now_ms.saturating_sub(*last)) % period;
            *last = now_ms;
        }
    }

    /// The kind of its schedule and how many milliseconds after `now_ms` the next pass can fire it.
    fn due_in(&self, now_ms: u64) -> (ClockKind, u64) {
        let left = |period: u64, accumulated: u64| match self.last_ms {
            None => 0,
            // The instants that came while it was out of its states are dropped.
            Some(last) if self.outside => period - (accumulated + now_ms.saturating_sub(last)) % period,
            Some(last) => period.saturating_sub(accumulated + now_ms.saturating_sub(last)),
        };
        match &self.schedule {
            Schedule::EveryPass => (ClockKind::Interval, 0),
            Schedule::Interval { interval_ms, accumulated_ms } => (ClockKind::Interval, left(*interval_ms, *accumulated_ms)),
            Schedule::Cron { accumulated_ms, .. } => (ClockKind::Cron, left(CRON_CHECK_INTERVAL_MS, *accumulated_ms)),
        }
    }
}

/// Every declared tick of a schema plus the phase bookkeeping of its interval.
pub struct TickClock {
    entries: Vec<Entry>,
    /// The deadline ticks (EXEC-TICK-9) its host drives too: the kernel's armed rows say when each is due, never this clock.
    deadlines: BTreeSet<(String, String)>,
    paused: bool,
    /// The client is away (its tab is hidden): `[visible]` ticks are off screen (EXEC-TICK-4).
    away: bool,
    /// Traits the host reports off screen; a trait it never reported counts as on screen.
    off_screen: BTreeSet<String>,
}

impl TickClock {
    /// One entry per `(trait, tick)` declared by an inline trait, in declaration order. A trait
    /// name declared by two orbitals is registered once (first wins), as the kernel keys
    /// trait definitions by name.
    pub fn from_schema(schema: &OrbitalSchema) -> Self {
        Self::from_orbital_iter(schema.orbitals.iter())
    }

    /// [`Self::from_schema`] over a subset of orbitals (a client scoped to its active orbital).
    pub fn from_orbitals(orbitals: &[Orbital]) -> Self {
        Self::from_orbital_iter(orbitals.iter())
    }

    /// [`Self::from_schema`] over every program given: the booted one and the lazy ones loaded with it.
    pub fn from_programs(programs: &[Arc<OrbitalSchema>]) -> Self {
        Self::from_orbital_iter(programs.iter().flat_map(|p| p.orbitals.iter()))
    }

    fn from_orbital_iter<'a>(orbitals: impl Iterator<Item = &'a Orbital>) -> Self {
        let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
        let mut entries = Vec::new();
        let mut deadlines = BTreeSet::new();
        for orbital in orbitals {
            for reference in &orbital.traits {
                let Some(def) = orbital_core_eval::link::linked(reference) else {
                    continue;
                };
                for tick in def.ticks.iter().flatten().filter(|tick| tick.is_deadline()) {
                    deadlines.insert((def.name.clone(), tick.name.to_string()));
                }
                for tick in def.ticks.iter().flatten().filter(|tick| !tick.is_deadline()) {
                    if !seen.insert((def.name.clone(), tick.name.to_string())) {
                        continue;
                    }
                    let cron = match &tick.interval {
                        Some(StringOrNumber::String(s)) if s != "frame" && tick.duration_ms().is_none() => {
                            Some(parse_cron(s).expect("a tick's text interval is checked at the parse (`check_tick_interval_text`)"))
                        }
                        Some(StringOrNumber::String(_) | StringOrNumber::Number(_)) | None => None,
                    };
                    let schedule = match (cron, tick.interval_ms()) {
                        (Some(fields), _) => Schedule::Cron {
                            fields: Box::new(fields),
                            accumulated_ms: CRON_CHECK_INTERVAL_MS,
                            last_fired_minute_key: -1,
                        },
                        (None, None | Some(0)) => Schedule::EveryPass,
                        (None, Some(interval_ms)) => Schedule::Interval {
                            interval_ms,
                            accumulated_ms: 0,
                        },
                    };
                    entries.push(Entry {
                        orbital: orbital.name.clone(),
                        trait_name: Shared::new(def.name.clone()),
                        tick_name: Shared::new(tick.name.to_string()),
                        schedule,
                        last_ms: None,
                        while_visible: tick.while_visible,
                        hidden: false,
                        outside: false,
                    });
                }
            }
        }
        Self {
            entries,
            deadlines,
            paused: false,
            away: false,
            off_screen: BTreeSet::new(),
        }
    }

    /// This clock now declares the ticks of `programs`: one it already ran on the same schedule keeps its phase, and a
    /// paused clock stays paused.
    pub fn redeclare(&mut self, programs: &[Arc<OrbitalSchema>]) {
        let held = std::mem::replace(self, Self::from_programs(programs));
        self.paused = held.paused;
        self.off_screen = held.off_screen;
        self.away = held.away;
        let mut held: std::collections::BTreeMap<(String, String), Entry> =
            held.entries.into_iter().map(|e| ((e.trait_name.to_string(), e.tick_name.to_string()), e)).collect();
        for entry in &mut self.entries {
            let Some(was) = held.remove(&(entry.trait_name.to_string(), entry.tick_name.to_string())) else { continue };
            if was.schedule.repeats_as(&entry.schedule) {
                entry.schedule = was.schedule;
                entry.last_ms = was.last_ms;
            }
            entry.hidden = was.hidden && entry.while_visible;
            entry.outside = was.outside;
        }
    }

    /// The host's report of whether `trait_name`'s rendered output is on screen. A `[visible]`
    /// tick of an off-screen trait does not run and keeps its grid; the firings that fall meanwhile are dropped (EXEC-TICK-4).
    pub fn set_on_screen(&mut self, trait_name: &str, on_screen: bool) {
        if on_screen {
            self.off_screen.remove(trait_name);
        } else {
            self.off_screen.insert(trait_name.to_string());
            self.entries.iter_mut().filter(|entry| entry.trait_name.as_str() == trait_name).for_each(Entry::hide);
        }
    }

    /// Whether the client is away. A `[visible]` tick does not run while it is, every other tick goes on.
    pub fn set_away(&mut self, away: bool) {
        if away {
            self.entries.iter_mut().for_each(Entry::hide);
        }
        self.away = away;
    }

    pub fn away(&self) -> bool {
        self.away
    }

    /// The orbital that declares the tick `tick_name` of `trait_name` (the first, for a trait two orbitals declare).
    pub fn orbital_of(&self, trait_name: &str, tick_name: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|e| e.trait_name.as_str() == trait_name && e.tick_name.as_str() == tick_name)
            .map(|e| e.orbital.as_str())
    }

    /// Every tick its host must drive: the interval ticks this clock schedules and the deadline ticks the kernel arms.
    pub fn len(&self) -> usize {
        self.entries.len() + self.deadlines.len()
    }

    /// [`Self::len`] over the `(trait, tick)` pairs `counts` admits.
    pub fn count_among(&self, counts: impl Fn(&str, &str) -> bool) -> usize {
        self.entries.iter().filter(|e| counts(e.trait_name.as_str(), e.tick_name.as_str())).count()
            + self.deadlines.iter().filter(|(trait_name, tick)| counts(trait_name, tick)).count()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.deadlines.is_empty()
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    /// Stop firing; registered ticks and their phase are kept. A no-op if already paused.
    pub fn pause(&mut self) {
        self.paused = true;
    }

    /// Resume after `pause`: every tick's timestamp is cleared (so the next pass only captures
    /// it), the accumulated phase is kept. A no-op if not paused.
    pub fn resume(&mut self) {
        if !self.paused {
            return;
        }
        self.paused = false;
        for entry in &mut self.entries {
            entry.last_ms = None;
        }
    }

    /// How many milliseconds after `now_ms` the next pass can fire a tick: 0 when one fires on every pass or has not yet
    /// been captured by a pass, the rest of its phase for an interval, the rest of its once-a-second check for a cron;
    /// `None` when paused or nothing is declared. A pass earlier than this fires nothing, so a host need not wake sooner.
    pub fn next_due_in_ms(&mut self, now_ms: u64) -> Option<u64> {
        self.next_due_among(now_ms, Calendar::local_now, |_, _| true, |_, _| true, |_, _| false).next_pass_in_ms()
    }

    /// [`Self::next_due_in_ms`] over the ticks that `runs` admits only, as [`Self::due_among`] passes them: a tick that
    /// cannot fire never asks for a pass. One that `in_state` does not hold of names no wake once its grid has started,
    /// and the question that finds it back drops the instants that came meanwhile, so it names the next of its grid. An
    /// every-pass tick that `held` answers for names no wake, or the pass would be due again at once until the hold ends;
    /// a held interval or cron tick keeps its instant.
    pub fn next_due_among(
        &mut self,
        now_ms: u64,
        mut calendar: impl FnMut() -> Calendar,
        runs: impl Fn(&str, &str) -> bool,
        in_state: impl Fn(&str, &str) -> bool,
        held: impl Fn(&str, &str) -> bool,
    ) -> NextDue {
        let mut next = NextDue { in_ms: None, picture: false };
        if self.paused {
            return next;
        }
        let (away, off_screen) = (self.away, &self.off_screen);
        let waiting = self.entries
            .iter_mut()
            .filter(|entry| runs(entry.trait_name.as_str(), entry.tick_name.as_str()) && entry.visible(away, off_screen))
            .filter(|entry| !(matches!(entry.schedule, Schedule::EveryPass) && held(entry.trait_name.as_str(), entry.tick_name.as_str())))
            .filter_map(|entry| {
                entry.rejoin(now_ms);
                if entry.captured() {
                    if !in_state(entry.trait_name.as_str(), entry.tick_name.as_str()) {
                        entry.outside = true;
                        return None;
                    }
                    if std::mem::take(&mut entry.outside) {
                        entry.advance(now_ms, &mut calendar);
                    }
                }
                Some((matches!(entry.schedule, Schedule::EveryPass), entry.due_in(now_ms).1))
            });
        for (picture, in_ms) in waiting {
            if picture {
                next.picture = true;
            } else {
                next.in_ms = Some(next.in_ms.map_or(in_ms, |least| least.min(in_ms)));
            }
        }
        next
    }

    /// Whether `tick_name` of `trait_name` fires on every pass (`"frame"` or interval 0).
    pub(crate) fn fires_every_pass(&self, trait_name: &str, tick_name: &str) -> bool {
        self.entries
            .iter()
            .any(|entry| matches!(entry.schedule, Schedule::EveryPass) && entry.trait_name.as_str() == trait_name && entry.tick_name.as_str() == tick_name)
    }

    /// Every interval and cron tick that `runs` admits with how many milliseconds after `now_ms` its next pass can fire it, as
    /// [`Self::next_due_among`] reads each: `(trait, tick, kind, in_ms)`, `kind` `Interval` or `Cron`. Empty while paused.
    pub fn rows(&self, now_ms: u64, runs: impl Fn(&str, &str) -> bool) -> Vec<(String, String, ClockKind, u64)> {
        if self.paused {
            return Vec::new();
        }
        self.entries
            .iter()
            .filter(|entry| runs(entry.trait_name.as_str(), entry.tick_name.as_str()) && entry.visible(self.away, &self.off_screen))
            .map(|entry| {
                let (kind, in_ms) = entry.due_in(now_ms);
                (entry.trait_name.to_string(), entry.tick_name.to_string(), kind, in_ms)
            })
            .collect()
    }

    /// Drop the timestamp of every tick `runs` no longer admits, as [`Self::due_among`] does on a pass.
    pub fn forget_phase_of(&mut self, runs: impl Fn(&str, &str) -> bool) {
        for entry in &mut self.entries {
            if !runs(entry.trait_name.as_str(), entry.tick_name.as_str()) {
                entry.last_ms = None;
            }
        }
    }

    /// The ticks due on this pass, in declaration order. `calendar` is read only
    /// when a cron tick reaches its once-a-second check.
    pub fn due(
        &mut self,
        now_ms: u64,
        calendar: impl FnMut() -> Calendar,
    ) -> DueTicks {
        self.due_among(now_ms, true, calendar, |_, _| true, |_, _| true)
    }

    /// [`Self::due`] over the ticks that `runs` admits only. A tick it does not (its trait is unmounted) neither fires
    /// nor accumulates; its timestamp is cleared, so a remount only captures it on the next pass. A `[visible]` tick off
    /// screen does not fire and keeps its grid, and so does one that `in_state` does not hold of: an instant of its grid
    /// that comes while no instance is in a state it runs in is dropped (EXEC-TICK-1).
    /// A `"frame"` tick fires only on a pass made for a `picture` (EXEC-TICK-11).
    pub fn due_among(
        &mut self,
        now_ms: u64,
        picture: bool,
        mut calendar: impl FnMut() -> Calendar,
        runs: impl Fn(&str, &str) -> bool,
        in_state: impl Fn(&str, &str) -> bool,
    ) -> DueTicks {
        if self.paused {
            return Vec::new();
        }
        let mut due = Vec::new();
        for entry in &mut self.entries {
            if !runs(entry.trait_name.as_str(), entry.tick_name.as_str()) {
                entry.last_ms = None;
                continue;
            }
            if !entry.visible(self.away, &self.off_screen) || (!picture && matches!(entry.schedule, Schedule::EveryPass)) {
                continue;
            }
            entry.rejoin(now_ms);
            let instant = entry.advance(now_ms, &mut calendar);
            if instant || entry.outside {
                entry.outside = !in_state(entry.trait_name.as_str(), entry.tick_name.as_str());
            }
            if instant && !entry.outside {
                due.push(TickRef { trait_name: Shared::clone(&entry.trait_name), tick: Shared::clone(&entry.tick_name) });
            }
        }
        due
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbital_core_base::json_value::from_json_value;
    use orbital_core_base::schema::types::TraitReference;
    use serde_json::json;

    fn schema(ticks: serde_json::Value) -> OrbitalSchema {
        from_json_value(&json!({
            "name": "t",
            "version": "1.0.0",
            "typeContractVersion": 1, "orbitals": [{
                "name": "O",
                "entity": { "name": "E", "persistence": "runtime", "fields": [] },
                "traits": [{
                    "name": "T",
                    "linkedEntity": "E",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [],
                        "transitions": []
                    },
                    "ticks": ticks
                }],
                "pages": []
            }]
        }))
        .expect("schema")
    }

    fn cal(minute_key: i64, minute: u32) -> Calendar {
        Calendar {
            minute,
            hour: 9,
            day: 1,
            month: 1,
            weekday: 1,
            minute_key,
        }
    }

    #[test]
    fn the_listed_rows_and_the_next_wake_read_one_phase() {
        let mut c = clock(json!([{ "name": "slow", "interval": 100, "effects": [["log", "tick"]] }, { "name": "fast", "interval": 30, "effects": [["log", "tick"]] }]));
        c.due(1000, || cal(1, 0));
        assert_eq!(c.rows(1010, |_, _| true).iter().map(|row| row.3).collect::<Vec<_>>(), [90, 20]);
        assert_eq!(c.next_due_in_ms(1010), Some(20));
    }

    #[test]
    fn a_calendar_at_an_instant_follows_that_instant() {
        let at = 1_700_000_000_000;
        assert_eq!(Calendar::at(at), Calendar::at(at));
        assert_ne!(Calendar::at(at).minute_key, Calendar::at(at + 60_000).minute_key);
    }

    fn names(due: DueTicks) -> Vec<String> {
        due.into_iter().map(|due| due.tick.to_string()).collect()
    }

    fn clock(ticks: serde_json::Value) -> TickClock {
        TickClock::from_schema(&schema(ticks))
    }

    #[test]
    fn interval_tick_fires_once_per_elapsed_interval_and_not_before() {
        let mut c = clock(json!([{ "name": "beat", "interval": 100, "effects": [["log", "tick"]] }]));
        assert!(
            c.due(1000, || cal(1, 0)).is_empty(),
            "first pass only captures the timestamp"
        );
        assert!(
            c.due(1099, || cal(1, 0)).is_empty(),
            "control: 99ms elapsed is not due"
        );
        assert_eq!(names(c.due(1100, || cal(1, 0))), ["beat"]);
        assert!(
            c.due(1150, || cal(1, 0)).is_empty(),
            "phase restarted after the fire"
        );
        assert_eq!(names(c.due(1200, || cal(1, 0))), ["beat"]);
    }

    // P-058 step 11 W7, one clock: the clock names the next instant a pass can fire, so a host sleeps until then; a pass
    // at that instant fires, and one before it does not.
    #[test]
    fn the_next_due_instant_is_when_the_next_pass_fires() {
        let mut c = clock(json!([{ "name": "beat", "interval": 100, "effects": [["log", "tick"]] }, { "name": "slow", "interval": 1000, "effects": [["log", "tick"]] }]));
        assert_eq!(c.next_due_in_ms(1000), Some(0), "an uncaptured tick asks for a pass now");
        c.due(1000, || cal(1, 0));
        assert_eq!(c.next_due_in_ms(1030), Some(70));
        assert!(c.due(1099, || cal(1, 0)).is_empty(), "a pass before the named instant fires nothing");
        assert_eq!(c.next_due_in_ms(1099), Some(1));
        assert_eq!(names(c.due(1100, || cal(1, 0))), ["beat"]);
        assert_eq!(c.next_due_in_ms(1100), Some(100));
    }

    // Control: a paused clock and a clock with only a frame tick: no instant, and every pass.
    #[test]
    fn control_a_paused_clock_names_no_instant_and_a_frame_tick_every_pass() {
        let mut c = clock(json!([{ "name": "beat", "interval": 100, "effects": [["log", "tick"]] }]));
        c.pause();
        assert_eq!(c.next_due_in_ms(0), None);
        let mut frame = clock(json!([{ "name": "f", "interval": "frame", "effects": [["log", "tick"]] }]));
        assert_eq!(frame.next_due_in_ms(5), Some(0));
        assert_eq!(clock(json!([])).next_due_in_ms(5), None);
    }

    #[test]
    fn an_overloaded_pass_fires_once_and_drops_the_missed_beats() {
        let mut c = clock(json!([{ "name": "beat", "interval": 100, "effects": [["log", "tick"]] }]));
        c.due(0, || cal(1, 0));
        assert_eq!(
            names(c.due(1050, || cal(1, 0))),
            ["beat"],
            "ten beats missed, one fire"
        );
        assert!(
            c.due(1051, || cal(1, 0)).is_empty(),
            "no backlog burst on the next pass"
        );
        assert_eq!(
            names(c.due(1100, || cal(1, 0))),
            ["beat"],
            "50ms phase remainder kept"
        );
    }

    #[test]
    fn frame_and_zero_interval_ticks_fire_on_every_pass_including_the_first() {
        let mut c = clock(json!([
            { "name": "f", "interval": "frame", "effects": [["log", "tick"]] },
            { "name": "z", "interval": "frame", "effects": [["log", "tick"]] },
            { "name": "slow", "interval": 1000, "effects": [["log", "tick"]] }
        ]));
        assert_eq!(names(c.due(10, || cal(1, 0))), ["f", "z"]);
        assert_eq!(names(c.due(11, || cal(1, 0))), ["f", "z"]);
    }

    #[test]
    fn duration_strings_resolve_through_the_schema_interval() {
        let mut c = clock(json!([{ "name": "s", "interval": "2s", "effects": [["log", "tick"]] }]));
        c.due(0, || cal(1, 0));
        assert!(c.due(1999, || cal(1, 0)).is_empty());
        assert_eq!(names(c.due(2000, || cal(1, 0))), ["s"]);
    }

    #[test]
    fn pause_stops_every_tick_and_resume_never_counts_the_paused_span() {
        let mut c = clock(json!([
            { "name": "beat", "interval": 100, "effects": [["log", "tick"]] },
            { "name": "f", "interval": "frame", "effects": [["log", "tick"]] }
        ]));
        c.due(0, || cal(1, 0));
        c.pause();
        assert!(
            c.due(5000, || cal(1, 0)).is_empty(),
            "paused: nothing fires, frame ticks included"
        );
        c.resume();
        assert_eq!(
            names(c.due(10_000, || cal(1, 0))),
            ["f"],
            "resume: interval tick re-captures, no burst"
        );
        assert_eq!(
            names(c.due(10_099, || cal(1, 0))),
            ["f"],
            "only the frame tick"
        );
        assert_eq!(names(c.due(10_100, || cal(1, 0))), ["beat", "f"]);
    }

    #[test]
    fn control_without_a_pause_the_same_gap_fires_the_interval_tick() {
        let mut c = clock(json!([{ "name": "beat", "interval": 100, "effects": [["log", "tick"]] }]));
        c.due(0, || cal(1, 0));
        assert_eq!(names(c.due(10_000, || cal(1, 0))), ["beat"]);
    }

    #[test]
    fn resume_without_a_pause_does_not_reset_phase() {
        let mut c = clock(json!([{ "name": "beat", "interval": 100, "effects": [["log", "tick"]] }]));
        c.due(0, || cal(1, 0));
        c.due(60, || cal(1, 0));
        c.resume();
        assert_eq!(names(c.due(100, || cal(1, 0))), ["beat"]);
    }

    #[test]
    fn cron_tick_checks_once_a_second_and_fires_once_per_matching_minute() {
        let mut c = clock(json!([{ "name": "daily", "interval": "0 9 * * *", "effects": [["log", "tick"]] }]));
        assert!(
            c.due(0, || cal(7, 0)).is_empty(),
            "first pass captures the timestamp"
        );
        assert_eq!(
            names(c.due(10, || cal(7, 0))),
            ["daily"],
            "first check runs at once, minute 0 hour 9 matches"
        );
        assert!(
            c.due(2000, || cal(7, 0)).is_empty(),
            "same calendar minute is deduped"
        );
        assert_eq!(
            names(c.due(4000, || cal(8, 0))),
            ["daily"],
            "a later matching minute fires again"
        );
    }

    #[test]
    fn cron_tick_does_not_fire_off_the_matching_minute_and_throttles_its_check() {
        let mut c = clock(json!([{ "name": "daily", "interval": "0 9 * * *", "effects": [["log", "tick"]] }]));
        c.due(0, || cal(7, 5));
        assert!(
            c.due(10, || cal(7, 5)).is_empty(),
            "minute 5 does not match"
        );
        let mut checks = 0;
        c.due(500, || {
            checks += 1;
            cal(7, 0)
        });
        assert_eq!(
            checks, 0,
            "under a second since the last check: calendar not read"
        );
    }

    #[test]
    fn a_visible_tick_off_screen_drops_its_fires_and_keeps_its_phase() {
        let mut c = clock(
            json!([{ "name": "beat", "interval": 100, "whileVisible": true, "effects": [["log", "tick"]] }]),
        );
        c.due(0, || cal(1, 0));
        c.set_on_screen("T", false);
        assert!(
            c.due(100, || cal(1, 0)).is_empty(),
            "off screen: the due beat is dropped"
        );
        assert!(c.due(250, || cal(1, 0)).is_empty());
        c.set_on_screen("T", true);
        assert!(
            c.due(299, || cal(1, 0)).is_empty(),
            "phase kept: the next beat is at 300, not a catch-up burst"
        );
        assert_eq!(names(c.due(300, || cal(1, 0))), ["beat"]);
    }

    // EXEC-TICK-4: a program landing while the client is away redeclares the clock; away and the kept phase stay.
    #[test]
    fn a_clock_redeclared_while_away_stays_away_and_keeps_its_grid() {
        let ticks = json!([
            { "name": "beat", "interval": 100, "effects": [["log", "tick"]] },
            { "name": "seen", "interval": 100, "whileVisible": true, "effects": [["log", "tick"]] }
        ]);
        let mut c = clock(ticks.clone());
        c.due(0, || cal(1, 0));
        c.set_away(true);
        c.redeclare(&[Arc::new(schema(ticks))]);
        assert!(c.away());
        assert_eq!(names(c.due(100, || cal(1, 0))), ["beat"], "away: the visible tick stays off after the redeclare");
        c.set_away(false);
        assert!(c.due(250, || cal(1, 0)).iter().all(|due| due.tick.as_str() != "seen"), "back: no catch-up burst");
        assert!(names(c.due(300, || cal(1, 0))).contains(&"seen".to_string()));
    }

    #[test]
    fn control_a_redeclared_clock_that_was_never_away_fires_its_visible_tick() {
        let ticks = json!([{ "name": "seen", "interval": 100, "whileVisible": true, "effects": [["log", "tick"]] }]);
        let mut c = clock(ticks.clone());
        c.due(0, || cal(1, 0));
        c.redeclare(&[Arc::new(schema(ticks))]);
        assert_eq!(names(c.due(100, || cal(1, 0))), ["seen"]);
    }

    #[test]
    fn control_a_plain_tick_fires_off_screen() {
        let mut c = clock(json!([
            { "name": "beat", "interval": 100, "effects": [["log", "tick"]] },
            { "name": "seen", "interval": 100, "whileVisible": true, "effects": [["log", "tick"]] }
        ]));
        c.due(0, || cal(1, 0));
        c.set_on_screen("T", false);
        assert_eq!(names(c.due(100, || cal(1, 0))), ["beat"]);
    }

    #[test]
    fn an_off_screen_visible_tick_is_not_listed() {
        let mut c = clock(json!([{ "name": "seen", "interval": 100, "whileVisible": true, "effects": [["log", "tick"]] }]));
        c.due(0, || cal(1, 0));
        c.set_on_screen("T", false);
        assert!(c.rows(100, |_, _| true).is_empty());
    }

    #[test]
    fn control_an_off_screen_plain_tick_is_listed() {
        let mut c = clock(json!([{ "name": "beat", "interval": 100, "effects": [["log", "tick"]] }]));
        c.due(0, || cal(1, 0));
        c.set_on_screen("T", false);
        assert_eq!(c.rows(100, |_, _| true).len(), 1);
    }

    /// A server kernel whose one mount-scoped tick client `c` holds, captured by a pass at 0.
    fn held_tick() -> Arc<crate::kernel::RuntimeKernel> {
        let kernel = crate::kernel::RuntimeKernel::new(
            orbital_core_base::effect_types::RuntimeEnvironment::Server,
            Arc::new(crate::entity_source::InMemoryEntityCache::new()),
            crate::config::KernelConfig::default(),
        );
        kernel.register_schema(schema(json!([{ "name": "beat", "interval": 1000, "effects": [["log", "tick"]] }]))).expect("registers");
        kernel.mount_client("c", "O", ["T"]);
        assert!(kernel.due_ticks_at(0, || cal(1, 0)).is_empty());
        kernel
    }

    // EXEC-TICK-4: an unmounted tick accumulates nothing, whether or not a pass ran while it was unmounted.
    #[test]
    fn a_tick_remounted_with_no_pass_between_waits_one_interval() {
        let unmounted = held_tick();
        unmounted.unmount_client("c", "O", ["T"]);
        let released = held_tick();
        released.release_client("c");
        for kernel in [unmounted, released] {
            kernel.mount_client("c", "O", ["T"]);
            assert!(kernel.due_ticks_at(5000, || cal(1, 0)).is_empty(), "the unmounted span was counted");
            assert!(kernel.due_ticks_at(5999, || cal(1, 0)).is_empty());
            assert_eq!(kernel.due_ticks_at(6000, || cal(1, 0)).len(), 1);
        }
    }

    #[test]
    fn control_a_tick_another_client_still_holds_keeps_its_phase() {
        let kernel = held_tick();
        kernel.mount_client("d", "O", ["T"]);
        kernel.unmount_client("c", "O", ["T"]);
        assert_eq!(kernel.due_ticks_at(5000, || cal(1, 0)).len(), 1);
    }

    #[test]
    fn edge_a_visible_tick_never_reported_counts_as_on_screen() {
        let mut c = clock(
            json!([{ "name": "f", "interval": "frame", "whileVisible": true, "effects": [["log", "tick"]] }]),
        );
        assert_eq!(names(c.due(0, || cal(1, 0))), ["f"]);
        c.set_on_screen("Other", false);
        assert_eq!(
            names(c.due(1, || cal(1, 0))),
            ["f"],
            "another trait's report does not gate it"
        );
    }

    // EXEC-TICK-1: a cron instant that comes while the trait is out of the tick's states is dropped, not kept for later.
    #[test]
    fn a_cron_minute_out_of_its_state_is_dropped_and_control_one_in_its_state_fires() {
        for in_state in [false, true] {
            let mut c = clock(json!([{ "name": "beat", "interval": "* * * * *", "effects": [["log", "tick"]] }]));
            c.due(0, || cal(1, 0));
            let at_minute = c.due_among(1_000, true, || cal(1, 0), |_, _| true, |_, _| in_state);
            assert_eq!(names(at_minute).len(), usize::from(in_state));
            assert!(c.due(2_000, || cal(1, 0)).is_empty(), "the same minute never fires later");
        }
    }

    #[test]
    fn a_trait_tick_declared_twice_is_registered_once() {
        let mut s = schema(json!([{ "name": "beat", "interval": 100, "effects": [["log", "tick"]] }]));
        let dup = s.orbitals[0].traits[0].clone();
        s.orbitals[0].traits.push(dup);
        assert_eq!(TickClock::from_schema(&s).len(), 1);
    }

    #[test]
    fn a_schema_without_ticks_has_an_empty_clock() {
        let mut c = clock(json!([]));
        assert!(c.is_empty());
        assert!(c.due(0, || cal(1, 0)).is_empty());
    }

    #[test]
    fn a_tick_with_an_invalid_cron_is_refused_at_load() {
        let refused = from_json_value::<orbital_core_base::schema::types::TickDefinition>(
            &json!({ "name": "beat", "interval": "61 * * * *", "effects": [["log", "tick"]] }),
        )
        .expect_err("minute 61 is no cron")
        .to_string();
        assert!(refused.contains("\"61 * * * *\""), "{refused}");
    }

    #[test]
    fn control_a_valid_cron_loads_as_a_cron_schedule() {
        let mut c = clock(json!([{ "name": "beat", "interval": "0 9 * * *", "effects": [["log", "tick"]] }]));
        c.due(0, || cal(7, 0));
        assert_eq!(names(c.due(10, || cal(7, 0))), ["beat"]);
    }

    #[test]
    fn from_orbitals_registers_only_the_given_orbitals_ticks() {
        let mut s = schema(json!([{ "name": "beat", "interval": 100, "effects": [["log", "tick"]] }]));
        let mut second = s.orbitals[0].clone();
        second.name = "Other".into();
        if let TraitReference::Inline(def) = &mut second.traits[0] {
            std::sync::Arc::make_mut(def).name = "T2".into();
        }
        s.orbitals.push(second);
        assert_eq!(TickClock::from_schema(&s).len(), 2);
        assert_eq!(TickClock::from_orbitals(&s.orbitals[1..]).len(), 1);
        assert!(
            TickClock::from_orbitals(&[]).is_empty(),
            "control: no orbitals, no ticks"
        );
    }
}
