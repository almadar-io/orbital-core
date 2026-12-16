//! EXEC-STORE-4 across deferred asks: a store driver's keyed I/O settles in later dispatches, so the ask parks without
//! the lane until a dispatch of the driver's work replies or that work settles with no reply.

use super::resumable::DispatchOutcomes;
use crate::store_driver::{reply_key, REPLY_EVENTS, ROWS_IDS, ROWS_LISTED, ROWS_PAGE, ROW_FOUND};
use orbital_core_base::effect_types::Effect;

/// Whether `outcomes` carry the driver's reply to the ask `key`.
pub(crate) fn carries_reply(key: &str, outcomes: &DispatchOutcomes) -> bool {
    outcomes.iter().flat_map(|(_, r)| r.effect_results.iter()).any(|er| {
        matches!(&er.effect, Effect::Emit { event, payload } if REPLY_EVENTS.contains(&event.as_str()) && reply_key(payload) == Some(key))
    })
}

/// EXEC-STORE-8: the most landed reads the store seam keeps; a new one past it drops the oldest.
pub(crate) const READ_CACHE_ENTRIES: usize = 1024;

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
mod native {
    use super::*;
    use crate::kernel::mount_barrier::{enter_lineage, LineageScope, MountLineage};
    use crate::resumable::{IoRequest, StoreAsk};
    use orbital_core_base::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    #[derive(Clone, Debug)]
    enum Role {
        Own,
        Lead(Arc<ReadLead>),
        /// Set once the follower has parked: driven again with no reply, it runs its own driver.
        Follow(Arc<AtomicBool>),
    }

    #[derive(Clone, Debug)]
    pub(crate) struct LegWait {
        lineage: Arc<MountLineage>,
        role: Role,
    }

    impl LegWait {
        fn new(key: &str) -> Self {
            Self {
                lineage: MountLineage::for_store_ask(key),
                role: Role::Own,
            }
        }

        /// Deferred asks and their completions on this thread are the leg's work until the scope drops.
        pub(crate) fn enter(&self) -> LineageScope {
            enter_lineage(Some(self.lineage.clone()))
        }

        pub(crate) fn has_open_work(&self) -> bool {
            !matches!(self.role, Role::Follow(_)) && self.lineage.open_tickets() > 0
        }

        /// The reply has come, or the driver's work has settled without one: waiting would not block. A follower
        /// is ready only once the read it shares has a reply.
        pub(crate) fn ready(&self) -> bool {
            match self.role {
                Role::Follow(_) => self.lineage.has_reply(),
                _ => self.lineage.has_reply() || self.lineage.open_tickets() == 0,
            }
        }

        pub(crate) fn wait(&self) {
            match self.role {
                Role::Follow(_) => self.lineage.wait_offered(),
                _ => self.lineage.wait_reply(),
            }
        }

        /// Wait as a nested holder of `lane`: the lane is lent to this ask's driver work until the wait ends.
        pub(crate) fn wait_lent(&self, lane: &crate::kernel::lane::LaneGuard) {
            let _lent = lane.lend(self.lineage.clone());
            self.wait();
        }

        pub(crate) fn take_reply(&self) -> Option<DispatchOutcomes> {
            self.lineage.take_reply()
        }

        /// For a follower, the key of the read it shares; `None` for a leg that runs its own driver.
        pub(crate) fn shared_key(&self) -> Option<&str> {
            match self.role {
                Role::Follow(_) => self.lineage.store_ask(),
                _ => None,
            }
        }

        /// A follower driven before its read replied: true the first time (it parks), false after.
        pub(crate) fn park_follower(&self) -> bool {
            match &self.role {
                Role::Follow(parked) => !parked.swap(true, Ordering::SeqCst),
                _ => false,
            }
        }

        /// A leading read has its reply: every follower takes it, and the read stops taking followers. A read reply
        /// that carries `maxAgeMs` is kept that long, unless a write to its entity started while it was in flight
        /// (EXEC-STORE-8).
        pub(crate) fn landed(&self, outcomes: &DispatchOutcomes) {
            if let Role::Lead(lead) = &self.role {
                if !self.lineage.has_reply() {
                    self.lineage.offer_reply(outcomes.clone());
                }
                lead.keep(outcomes);
                lead.close();
            }
        }
    }

    struct InFlight {
        driver: String,
        request: IoRequest,
        lineage: Arc<MountLineage>,
    }

    /// A landed read kept until `until` (EXEC-STORE-8), answered under its leader's `key`.
    struct Landed {
        driver: String,
        request: IoRequest,
        key: String,
        reply: DispatchOutcomes,
        until: std::time::Instant,
    }

    /// EXEC-STORE-7: the row reads in flight that an identical read may share, and every store ask awaiting its
    /// driver's reply, by key: a reply names its ask, so it reaches it from whichever dispatch emits it (EXEC-STORE-4).
    #[derive(Clone, Default)]
    pub(crate) struct SharedReads {
        in_flight: Arc<Mutex<Vec<InFlight>>>,
        landed: Arc<Mutex<std::collections::VecDeque<Landed>>>,
        awaiting: Arc<Mutex<std::collections::HashMap<String, std::sync::Weak<MountLineage>>>>,
    }

    impl std::fmt::Debug for SharedReads {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("SharedReads")
                .field("in_flight", &self.in_flight.lock().len())
                .finish()
        }
    }

    /// The leader of a shared read; dropped before its reply came, it ends every follower with no reply.
    pub(crate) struct ReadLead {
        reads: SharedReads,
        lineage: Arc<MountLineage>,
        driver: String,
        request: IoRequest,
        key: String,
    }

    impl std::fmt::Debug for ReadLead {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("ReadLead").finish()
        }
    }

    impl ReadLead {
        fn keep(&self, outcomes: &DispatchOutcomes) {
            const KEPT: [&str; 4] = [ROW_FOUND, ROWS_LISTED, ROWS_PAGE, ROWS_IDS];
            let max_age = outcomes.iter().flat_map(|(_, r)| r.effect_results.iter()).find_map(|er| match &er.effect {
                Effect::Emit { event, payload } if KEPT.contains(&event.as_str()) && reply_key(payload) == Some(self.key.as_str()) => {
                    payload.get_path("maxAgeMs").and_then(|v| v.as_number())
                }
                _ => None,
            });
            let Some(ms) = max_age.filter(|ms| *ms >= 1.0 && ms.fract() == 0.0).map(|ms| ms as u64) else {
                return;
            };
            if !self.reads.in_flight.lock().iter().any(|read| Arc::ptr_eq(&read.lineage, &self.lineage)) {
                return;
            }
            let mut landed = self.reads.landed.lock();
            landed.retain(|kept| !(kept.driver == self.driver && kept.request == self.request));
            if landed.len() >= READ_CACHE_ENTRIES {
                landed.pop_front();
            }
            landed.push_back(Landed {
                driver: self.driver.clone(),
                request: self.request.clone(),
                key: self.key.clone(),
                reply: outcomes.clone(),
                until: std::time::Instant::now() + std::time::Duration::from_millis(ms),
            });
        }

        fn close(&self) {
            self.reads
                .in_flight
                .lock()
                .retain(|read| !Arc::ptr_eq(&read.lineage, &self.lineage));
        }
    }

    impl Drop for ReadLead {
        fn drop(&mut self) {
            self.close();
            if !self.lineage.has_reply() {
                self.lineage.offer_reply(DispatchOutcomes::default());
            }
        }
    }

    fn entity_of(request: &IoRequest) -> Option<&str> {
        match request {
            IoRequest::ReadRow { entity_type, .. }
            | IoRequest::ListRows { entity_type }
            | IoRequest::QueryRows { entity_type, .. } => Some(entity_type),
            _ => None,
        }
    }

    impl SharedReads {
        /// The wait for `ask`: a follower of an identical read in flight, a leader others may follow, or a leg of
        /// its own. A write stops every read in flight of the entities it writes from taking followers.
        pub(crate) fn wait_for(&self, ask: &StoreAsk) -> LegWait {
            self.wait_for_at(ask, std::time::Instant::now())
        }

        pub(crate) fn wait_for_at(&self, ask: &StoreAsk, now: std::time::Instant) -> LegWait {
            let mut in_flight = self.in_flight.lock();
            if let IoRequest::WriteRows { batch } = &ask.request {
                let written = |request: &IoRequest| {
                    entity_of(request).is_some_and(|entity| batch.ops.iter().any(|op| op.entity_type() == entity))
                };
                in_flight.retain(|read| !written(&read.request));
                self.landed.lock().retain(|kept| !written(&kept.request));
            }
            if ask.ensure.is_some() || entity_of(&ask.request).is_none() {
                drop(in_flight);
                return self.own(&ask.key);
            }
            {
                let mut landed = self.landed.lock();
                landed.retain(|kept| kept.until > now);
                if let Some(kept) = landed.iter().find(|kept| kept.driver == ask.driver && kept.request == ask.request) {
                    let lineage = MountLineage::for_store_ask(&kept.key);
                    lineage.offer_reply(kept.reply.clone());
                    return LegWait {
                        lineage,
                        role: Role::Follow(Arc::new(AtomicBool::new(true))),
                    };
                }
            }
            if let Some(read) = in_flight
                .iter()
                .find(|read| read.driver == ask.driver && read.request == ask.request)
            {
                return LegWait {
                    lineage: read.lineage.clone(),
                    role: Role::Follow(Arc::new(AtomicBool::new(false))),
                };
            }
            let lineage = MountLineage::for_store_ask(&ask.key);
            self.await_reply(&ask.key, &lineage);
            in_flight.push(InFlight {
                driver: ask.driver.clone(),
                request: ask.request.clone(),
                lineage: lineage.clone(),
            });
            LegWait {
                lineage: lineage.clone(),
                role: Role::Lead(Arc::new(ReadLead {
                    reads: self.clone(),
                    lineage,
                    driver: ask.driver.clone(),
                    request: ask.request.clone(),
                    key: ask.key.clone(),
                })),
            }
        }

        /// The wait for an ask that runs its own driver and is shared with no other.
        pub(crate) fn own(&self, key: &str) -> LegWait {
            let wait = LegWait::new(key);
            self.await_reply(key, &wait.lineage);
            wait
        }

        fn await_reply(&self, key: &str, lineage: &Arc<MountLineage>) {
            let mut awaiting = self.awaiting.lock();
            awaiting.retain(|_, held| held.strong_count() > 0);
            awaiting.insert(key.to_string(), Arc::downgrade(lineage));
        }

        /// Hand a finished dispatch's outcomes to each store ask a reply in them names; the first reply an ask gets
        /// stands.
        pub(crate) fn offer_reply(&self, outcomes: &DispatchOutcomes) {
            let replies: Vec<&str> = outcomes
                .iter()
                .flat_map(|(_, r)| r.effect_results.iter())
                .filter_map(|er| match &er.effect {
                    Effect::Emit { event, payload } if REPLY_EVENTS.contains(&event.as_str()) => reply_key(payload),
                    _ => None,
                })
                .collect();
            for key in replies {
                let lineage = self.awaiting.lock().get(key).and_then(std::sync::Weak::upgrade);
                match lineage {
                    Some(lineage) if !lineage.has_reply() => {
                        tracing::debug!(key, "store-leg: reply offered");
                        lineage.offer_reply(outcomes.clone());
                    }
                    Some(_) => tracing::debug!(key, "store-leg: a later reply for an answered ask is dropped"),
                    None => tracing::debug!(key, "store-leg: reply for no awaiting ask"),
                }
            }
        }
    }
}

#[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
mod native {
    use super::*;

    /// A kernel with no completion sink: a driver's asks are answered in its own dispatch and nothing parks.
    #[derive(Clone, Debug)]
    pub(crate) struct LegWait;

    impl LegWait {
        pub(crate) fn new(_key: &str) -> Self {
            Self
        }

        pub(crate) fn enter(&self) {}

        pub(crate) fn has_open_work(&self) -> bool {
            false
        }

        pub(crate) fn ready(&self) -> bool {
            true
        }

        pub(crate) fn wait(&self) {}

        pub(crate) fn wait_lent(&self, _lane: &crate::kernel::lane::LaneGuard) {}

        pub(crate) fn take_reply(&self) -> Option<DispatchOutcomes> {
            None
        }
    }

    impl LegWait {
        pub(crate) fn shared_key(&self) -> Option<&str> {
            None
        }

        pub(crate) fn park_follower(&self) -> bool {
            false
        }

        pub(crate) fn landed(&self, _outcomes: &DispatchOutcomes) {}
    }

    /// A kernel with no completion sink answers each read in its own dispatch: no two are in flight together.
    #[derive(Clone, Debug, Default)]
    pub(crate) struct SharedReads;

    impl SharedReads {
        pub(crate) fn wait_for(&self, ask: &crate::resumable::StoreAsk) -> LegWait {
            LegWait::new(&ask.key)
        }

        pub(crate) fn own(&self, key: &str) -> LegWait {
            LegWait::new(key)
        }

        pub(crate) fn offer_reply(&self, _outcomes: &DispatchOutcomes) {}
    }
}

pub(crate) use native::{LegWait, SharedReads};

#[cfg(all(test, feature = "std", not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::resumable::{IoRequest, StoreAsk};
    use crate::row_query::{RowWriteBatch, RowWriteFailureMode, RowWriteOp};
    use orbital_core_base::value::Value;

    fn ask(key: &str, request: IoRequest) -> StoreAsk {
        StoreAsk {
            driver: "Rows".into(),
            key: key.into(),
            request,
            ensure: None,
        }
    }

    fn read(entity: &str, id: &str) -> IoRequest {
        IoRequest::ReadRow {
            entity_type: entity.into(),
            id: id.into(),
        }
    }

    fn write(entity: &str) -> IoRequest {
        IoRequest::WriteRows {
            batch: RowWriteBatch {
                ops: vec![RowWriteOp::Upsert {
                    entity_type: entity.into(),
                    data: Value::Null,
                }],
                on_failure: RowWriteFailureMode::Atomic,
            },
        }
    }

    #[test]
    fn an_identical_read_in_flight_is_followed_and_answered_by_the_leaders_reply() {
        let reads = SharedReads::default();
        let lead = reads.wait_for(&ask("s1", read("Project", "p1")));
        let follow = reads.wait_for(&ask("s2", read("Project", "p1")));
        assert_eq!(lead.shared_key(), None);
        assert_eq!(follow.shared_key(), Some("s1"));
        assert!(!follow.ready());
        lead.landed(&DispatchOutcomes::default());
        assert!(follow.ready());
        assert!(follow.take_reply().is_some());
    }

    #[test]
    fn control_a_different_read_leads_its_own() {
        let reads = SharedReads::default();
        let _first = reads.wait_for(&ask("s1", read("Project", "p1")));
        assert_eq!(
            reads
                .wait_for(&ask("s2", read("Project", "p2")))
                .shared_key(),
            None
        );
        assert_eq!(
            reads.wait_for(&ask("s3", read("Task", "p1"))).shared_key(),
            None
        );
    }

    #[test]
    fn a_landed_read_takes_no_more_followers() {
        let reads = SharedReads::default();
        let lead = reads.wait_for(&ask("s1", read("Project", "p1")));
        lead.landed(&DispatchOutcomes::default());
        assert_eq!(
            reads
                .wait_for(&ask("s2", read("Project", "p1")))
                .shared_key(),
            None
        );
    }

    #[test]
    fn a_write_to_the_entity_stops_a_read_in_flight_from_taking_followers() {
        let reads = SharedReads::default();
        let _lead = reads.wait_for(&ask("s1", read("Project", "p1")));
        let _write = reads.wait_for(&ask("w1", write("Project")));
        assert_eq!(
            reads
                .wait_for(&ask("s2", read("Project", "p1")))
                .shared_key(),
            None
        );
    }

    #[test]
    fn control_a_write_to_another_entity_keeps_the_read_shared() {
        let reads = SharedReads::default();
        let _lead = reads.wait_for(&ask("s1", read("Project", "p1")));
        let _write = reads.wait_for(&ask("w1", write("Task")));
        assert_eq!(
            reads
                .wait_for(&ask("s2", read("Project", "p1")))
                .shared_key(),
            Some("s1")
        );
    }

    #[test]
    fn a_leader_dropped_before_its_reply_ends_its_followers_with_none() {
        let reads = SharedReads::default();
        let lead = reads.wait_for(&ask("s1", read("Project", "p1")));
        let follow = reads.wait_for(&ask("s2", read("Project", "p1")));
        drop(lead);
        assert!(follow.ready());
        assert_eq!(follow.take_reply().map(|o| o.len()), Some(0));
        assert_eq!(
            reads
                .wait_for(&ask("s3", read("Project", "p1")))
                .shared_key(),
            None
        );
    }

    fn reply(key: &str) -> DispatchOutcomes {
        reply_as(crate::store_driver::STORE_FAILED, key)
    }

    fn reply_as(event: &str, key: &str) -> DispatchOutcomes {
        use orbital_core_base::effect_types::{Effect, EffectResult};
        let payload = Value::object(orbital_core_base::value::ValueMap::from_iter([("key".into(), Value::String(key.into()))]));
        let emit = EffectResult::executed(Effect::Emit { event: event.to_string(), payload });
        let result = crate::process_result::ProcessEventResult {
            cost: None,
            event: Some("TIMER_DUE".to_string()),
            executed: true,
            previous_state: "running".to_string(),
            new_state: "idle".to_string(),
            effects_executed: 1,
            effect_results: vec![emit],
            entity_data: crate::shared_entity::SharedEntity::null(),
            linked_entity: "Rows".to_string(),
            payload: std::sync::Arc::new(Value::Null),
            entry: None,
            fired_arm: None,
            transition_index: None,
            entity_id: key.into(),
            state_entity_id: key.into(),
            guards: Vec::new(),
            effect_runs: Vec::new(),
            cascade_dropped: Vec::new(),
            cascade_cut: None,
            collapsed: Vec::new(),
            consumed_emits: Vec::new(),
            emit_source: Default::default(),
            failure: None,
            callsite_payload: None,
            written: crate::shared_entity::SharedEntity::null(),
        };
        vec![("RowsDriver".to_string(), result)]
    }

    // G-CROSS-922: a deadline tick runs outside the ask's lineage; the reply it emits still answers the ask by key.
    #[test]
    fn a_reply_emitted_outside_the_asks_lineage_reaches_the_ask_by_its_key() {
        let reads = SharedReads::default();
        let leg = reads.wait_for(&ask("s1", read("Person", "p1")));
        reads.offer_reply(&reply("s1"));
        assert!(leg.take_reply().is_some());
    }

    #[test]
    fn a_reply_outside_the_lineage_reaches_an_unshared_ask_and_its_followers() {
        let reads = SharedReads::default();
        let own = reads.own("w1");
        let lead = reads.wait_for(&ask("s1", read("Person", "p1")));
        let follow = reads.wait_for(&ask("s2", read("Person", "p1")));
        reads.offer_reply(&reply("w1"));
        reads.offer_reply(&reply("s1"));
        assert!(own.take_reply().is_some());
        assert!(follow.ready());
        drop(lead);
        assert!(follow.take_reply().is_some_and(|outcomes| outcomes.len() == 1));
    }

    #[test]
    fn control_a_reply_naming_another_ask_leaves_the_ask_waiting() {
        let reads = SharedReads::default();
        let leg = reads.wait_for(&ask("s1", read("Person", "p1")));
        reads.offer_reply(&reply("s9"));
        assert!(leg.take_reply().is_none());
    }

    #[test]
    fn edge_a_reply_for_an_ask_already_ended_is_dropped() {
        let reads = SharedReads::default();
        drop(reads.own("w1"));
        reads.offer_reply(&reply("w1"));
        assert!(reads.own("w2").take_reply().is_none());
    }

    #[test]
    fn edge_the_first_reply_stands_when_the_lineage_and_the_key_both_offer() {
        let reads = SharedReads::default();
        let leg = reads.own("w1");
        let _in = leg.enter();
        reads.offer_reply(&reply("w1"));
        reads.offer_reply(&reply("w1"));
        assert!(leg.take_reply().is_some_and(|outcomes| outcomes.len() == 1));
    }

    #[test]
    fn a_write_never_shares() {
        let reads = SharedReads::default();
        let _first = reads.wait_for(&ask("w1", write("Project")));
        assert_eq!(
            reads.wait_for(&ask("w2", write("Project"))).shared_key(),
            None
        );
    }

    fn cached() -> SharedReads {
        SharedReads::default()
    }

    /// A `ROW_FOUND` reply to `key` that says it stays good for 30 s.
    fn found(key: &str) -> DispatchOutcomes {
        found_for(key, Some(30_000.0))
    }

    fn found_for(key: &str, max_age_ms: Option<f64>) -> DispatchOutcomes {
        use orbital_core_base::effect_types::{Effect, EffectResult};
        let mut outcomes = reply_as(crate::store_driver::ROW_FOUND, key);
        let mut fields = orbital_core_base::value::ValueMap::from_iter([("key".into(), Value::String(key.into()))]);
        if let Some(ms) = max_age_ms {
            fields.insert("maxAgeMs".into(), Value::from(ms));
        }
        outcomes[0].1.effect_results = vec![EffectResult::executed(Effect::Emit {
            event: crate::store_driver::ROW_FOUND.to_string(),
            payload: Value::object(fields),
        })];
        outcomes
    }

    // EXEC-STORE-8: a landed read is kept for the maxAgeMs its reply carries and answers an identical read.
    #[test]
    fn a_landed_read_answers_an_identical_read_within_its_replys_max_age() {
        let reads = cached();
        let lead = reads.wait_for(&ask("s1", read("Project", "p1")));
        lead.landed(&found("s1"));
        drop(lead);
        let again = reads.wait_for(&ask("s2", read("Project", "p1")));
        assert_eq!(again.shared_key(), Some("s1"));
        assert!(again.ready());
        assert!(again.take_reply().is_some_and(|o| o.len() == 1));
    }

    #[test]
    fn control_a_reply_with_no_max_age_is_not_kept() {
        let reads = SharedReads::default();
        reads.wait_for(&ask("s1", read("Project", "p1"))).landed(&found_for("s1", None));
        assert_eq!(reads.wait_for(&ask("s2", read("Project", "p1"))).shared_key(), None);
    }

    #[test]
    fn edge_a_reply_whose_max_age_is_zero_is_not_kept() {
        let reads = SharedReads::default();
        reads.wait_for(&ask("s1", read("Project", "p1"))).landed(&found_for("s1", Some(0.0)));
        assert_eq!(reads.wait_for(&ask("s2", read("Project", "p1"))).shared_key(), None);
    }

    #[test]
    fn control_a_cached_read_answers_no_different_read() {
        let reads = cached();
        reads.wait_for(&ask("s1", read("Project", "p1"))).landed(&found("s1"));
        assert_eq!(reads.wait_for(&ask("s2", read("Project", "p2"))).shared_key(), None);
        assert_eq!(
            reads.wait_for(&StoreAsk { driver: "Other".into(), ..ask("s3", read("Project", "p1")) }).shared_key(),
            None
        );
    }

    #[test]
    fn a_write_to_the_entity_drops_its_cached_reads() {
        let reads = cached();
        reads.wait_for(&ask("s1", read("Project", "p1"))).landed(&found("s1"));
        let _write = reads.wait_for(&ask("w1", write("Project")));
        assert_eq!(reads.wait_for(&ask("s2", read("Project", "p1"))).shared_key(), None);
    }

    #[test]
    fn control_a_write_to_another_entity_keeps_the_cached_read() {
        let reads = cached();
        reads.wait_for(&ask("s1", read("Project", "p1"))).landed(&found("s1"));
        let _write = reads.wait_for(&ask("w1", write("Task")));
        assert_eq!(reads.wait_for(&ask("s2", read("Project", "p1"))).shared_key(), Some("s1"));
    }

    #[test]
    fn a_cached_read_expires_after_the_cache_time() {
        let reads = cached();
        reads.wait_for(&ask("s1", read("Project", "p1"))).landed(&found("s1"));
        let later = std::time::Instant::now() + std::time::Duration::from_millis(30_001);
        assert_eq!(reads.wait_for_at(&ask("s2", read("Project", "p1")), later).shared_key(), None);
    }

    #[test]
    fn a_read_whose_entity_was_written_while_it_was_in_flight_is_not_kept() {
        let reads = cached();
        let lead = reads.wait_for(&ask("s1", read("Project", "p1")));
        let _write = reads.wait_for(&ask("w1", write("Project")));
        lead.landed(&found("s1"));
        assert_eq!(reads.wait_for(&ask("s2", read("Project", "p1"))).shared_key(), None);
    }

    #[test]
    fn a_failed_read_is_not_kept() {
        let reads = cached();
        reads.wait_for(&ask("s1", read("Project", "p1"))).landed(&reply("s1"));
        assert_eq!(reads.wait_for(&ask("s2", read("Project", "p1"))).shared_key(), None);
    }

    #[test]
    fn edge_the_cache_holds_at_most_its_entry_limit_and_drops_the_oldest() {
        let reads = cached();
        for n in 0..=READ_CACHE_ENTRIES {
            let key = format!("s{n}");
            reads.wait_for(&ask(&key, read("Project", &format!("p{n}")))).landed(&found(&key));
        }
        assert_eq!(reads.wait_for(&ask("x0", read("Project", "p0"))).shared_key(), None);
        let last = format!("p{READ_CACHE_ENTRIES}");
        assert!(reads.wait_for(&ask("x1", read("Project", &last))).shared_key().is_some());
    }

}
