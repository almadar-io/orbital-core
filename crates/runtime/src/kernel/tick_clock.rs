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
}

/// Every declared tick of a schema plus the phase bookkeeping of its interval.
pub struct TickClock {
    entries: Vec<Entry>,
    /// The deadline ticks (EXEC-TICK-9) its host drives too: the kernel's armed rows say when each is due, never this clock.
    deadlines: BTreeSet<(String, String)>,
    paused: bool,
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
                        Some(StringOrNumber::String(s)) => parse_cron(s).ok(),
                        Some(StringOrNumber::Number(_)) | None => None,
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
                    });
                }
            }
        }
        Self {
            entries,
            deadlines,
            paused: false,
            off_screen: BTreeSet::new(),
        }
    }

    /// This clock now declares the ticks of `programs`: one it already ran on the same schedule keeps its phase, and a
    /// paused clock stays paused.
    pub fn redeclare(&mut self, programs: &[Arc<OrbitalSchema>]) {
        let held = std::mem::replace(self, Self::from_programs(programs));
        self.paused = held.paused;
        self.off_screen = held.off_screen;
        let mut held: std::collections::BTreeMap<(String, String), Entry> =
            held.entries.into_iter().map(|e| ((e.trait_name.to_string(), e.tick_name.to_string()), e)).collect();
        for entry in &mut self.entries {
            let Some(was) = held.remove(&(entry.trait_name.to_string(), entry.tick_name.to_string())) else { continue };
            if was.schedule.repeats_as(&entry.schedule) {
                entry.schedule = was.schedule;
                entry.last_ms = was.last_ms;
            }
        }
    }

    /// The host's report of whether `trait_name`'s rendered output is on screen. A `[visible]`
    /// tick of an off-screen trait keeps its schedule but its fires are dropped (LOLO §11, the
    /// web's `useClientTicks` `offScreen`).
    pub fn set_on_screen(&mut self, trait_name: &str, on_screen: bool) {
        if on_screen {
            self.off_screen.remove(trait_name);
        } else {
            self.off_screen.insert(trait_name.to_string());
        }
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
    pub fn next_due_in_ms(&self, now_ms: u64) -> Option<u64> {
        self.next_due_among(now_ms, |_, _| true)
    }

    /// [`Self::next_due_in_ms`] over the ticks that `runs` admits only, as [`Self::due_among`] passes them: a tick that
    /// cannot fire never asks for a pass.
    pub fn next_due_among(&self, now_ms: u64, runs: impl Fn(&str, &str) -> bool) -> Option<u64> {
        if self.paused {
            return None;
        }
        self.entries
            .iter()
            .filter(|entry| runs(entry.trait_name.as_str(), entry.tick_name.as_str()))
            .map(|entry| {
                let left = |period: u64, accumulated: u64| match entry.last_ms {
                    None => 0,
                    Some(last) => period.saturating_sub(accumulated + now_ms.saturating_sub(last)),
                };
                match &entry.schedule {
                    Schedule::EveryPass => 0,
                    Schedule::Interval { interval_ms, accumulated_ms } => left(*interval_ms, *accumulated_ms),
                    Schedule::Cron { accumulated_ms, .. } => left(CRON_CHECK_INTERVAL_MS, *accumulated_ms),
                }
            })
            .min()
    }

    /// Every interval and cron tick that `runs` admits with how many milliseconds after `now_ms` its next pass can fire it, as
    /// [`Self::next_due_among`] reads each: `(trait, tick, kind, in_ms)`, `kind` `"interval"` or `"cron"`. Empty while paused.
    pub fn rows(&self, now_ms: u64, runs: impl Fn(&str, &str) -> bool) -> Vec<(String, String, &'static str, u64)> {
        if self.paused {
            return Vec::new();
        }
        self.entries
            .iter()
            .filter(|entry| runs(entry.trait_name.as_str(), entry.tick_name.as_str()))
            .map(|entry| {
                let left = |period: u64, accumulated: u64| match entry.last_ms {
                    None => 0,
                    Some(last) => period.saturating_sub(accumulated + now_ms.saturating_sub(last)),
                };
                let (kind, in_ms) = match &entry.schedule {
                    Schedule::EveryPass => ("interval", 0),
                    Schedule::Interval { interval_ms, accumulated_ms } => ("interval", left(*interval_ms, *accumulated_ms)),
                    Schedule::Cron { accumulated_ms, .. } => ("cron", left(CRON_CHECK_INTERVAL_MS, *accumulated_ms)),
                };
                (entry.trait_name.to_string(), entry.tick_name.to_string(), kind, in_ms)
            })
            .collect()
    }

    /// The `(trait, tick)` pairs due on this pass, in declaration order. `calendar` is read only
    /// when a cron tick reaches its once-a-second check.
    pub fn due(
        &mut self,
        now_ms: u64,
        calendar: impl FnMut() -> Calendar,
    ) -> Vec<(Shared<String>, Shared<String>)> {
        self.due_among(now_ms, calendar, |_, _| true)
    }

    /// [`Self::due`] over the ticks that `runs` admits only. A tick it does not (its trait is
    /// unmounted) neither fires nor accumulates; its timestamp is cleared, so a remount only
    /// captures it on the next pass.
    pub fn due_among(
        &mut self,
        now_ms: u64,
        mut calendar: impl FnMut() -> Calendar,
        runs: impl Fn(&str, &str) -> bool,
    ) -> Vec<(Shared<String>, Shared<String>)> {
        if self.paused {
            return Vec::new();
        }
        let mut due = Vec::new();
        for entry in &mut self.entries {
            if !runs(entry.trait_name.as_str(), entry.tick_name.as_str()) {
                entry.last_ms = None;
                continue;
            }
            let fire = match &mut entry.schedule {
                Schedule::EveryPass => true,
                Schedule::Interval {
                    interval_ms,
                    accumulated_ms,
                } => match entry.last_ms.replace(now_ms) {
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
                Schedule::Cron {
                    fields,
                    accumulated_ms,
                    last_fired_minute_key,
                } => match entry.last_ms.replace(now_ms) {
                    None => false,
                    Some(last) => {
                        *accumulated_ms += now_ms.saturating_sub(last);
                        if *accumulated_ms < CRON_CHECK_INTERVAL_MS {
                            false
                        } else {
                            *accumulated_ms = 0;
                            let at = calendar();
                            if at.minute_key != *last_fired_minute_key
                                && cron_matches(
                                    fields, at.minute, at.hour, at.day, at.month, at.weekday,
                                )
                            {
                                *last_fired_minute_key = at.minute_key;
                                true
                            } else {
                                false
                            }
                        }
                    }
                },
            };
            if fire && !(entry.while_visible && self.off_screen.contains(entry.trait_name.as_str())) {
                due.push((Shared::clone(&entry.trait_name), Shared::clone(&entry.tick_name)));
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
    fn a_calendar_at_an_instant_follows_that_instant() {
        let at = 1_700_000_000_000;
        assert_eq!(Calendar::at(at), Calendar::at(at));
        assert_ne!(Calendar::at(at).minute_key, Calendar::at(at + 60_000).minute_key);
    }

    fn names(due: Vec<(Shared<String>, Shared<String>)>) -> Vec<String> {
        due.into_iter().map(|(_, tick)| tick.to_string()).collect()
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
        let frame = clock(json!([{ "name": "f", "interval": "frame", "effects": [["log", "tick"]] }]));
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
