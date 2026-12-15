//! Cross-orbital event listener wiring for the runtime kernel.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use orbital_core_base::bus_event::BusEventSource;
use orbital_core_base::events::bus::SharedEventBus;
use orbital_core_base::events::types::SubscriptionId;
use orbital_core_base::schema::sexpr::SExpression;
use orbital_core_base::schema::types::ListenDefinition;
use orbital_core_base::schema::types::ListenSource;
use orbital_core_base::sync::RwLock;
use orbital_core_base::value::Value;
use orbital_core_base::value::ValueMap;
use orbital_core_eval::evaluator::context::BindingContextBuilder;
use orbital_core_eval::evaluator::Evaluator;
use std::collections::HashMap;
use tracing::debug;

/// Registered listener information.
#[derive(Debug, Clone)]
pub struct ListenerInfo {
    /// Source event pattern.
    pub event_pattern: String,

    /// Target trait name.
    pub trait_name: String,

    /// The orbital that owns the listening trait: a name-only `trait` source hears only this orbital.
    pub orbital: String,

    /// Internal event to trigger.
    pub triggers: String,

    /// Source-trait scope: which emitter this listener reacts to. `None`/`Any`
    /// matches any source; `Trait`/`Orbital` matches only that emitting trait.
    pub source: Option<ListenSource>,

    /// Optional payload remap applied to the source event's payload.
    pub payload_mapping: Option<Arc<orbital_core_base::schema::sexpr::SObject>>,

    /// Optional guard gating whether the listener fires.
    pub guard: Option<Arc<SExpression>>,

    /// The `per` clause: the row of the listening entity the delivery steps (EXEC-STEP-1a).
    pub key: Option<Arc<SExpression>>,

    /// Subscription ID for unsubscribing.
    pub subscription_id: SubscriptionId,
}

impl ListenerInfo {
    /// Whether this listener's declared source matches an event stamped `source`. Id-first: a source that
    /// carries the ids for its scope compares ids only (rename-proof, and an id on one side only is a
    /// mismatch); otherwise names, where a name-only `trait` source is confined to the listener's own orbital
    /// and an `orbital` source names the emitter's orbital. JS twin: `buildSourceMatcher`.
    pub fn matches_source(&self, source: &BusEventSource) -> bool {
        matches_listen_source(self.source.as_ref(), &self.orbital, source)
    }
}

/// Callback invoked when a listener triggers an internal event.
pub type TriggerCallback = Arc<dyn Fn(&str, &str, Value) + Send + Sync>;

use std::sync::Arc;

/// Manager for cross-orbital event listeners.
pub struct ListenerManager {
    event_bus: SharedEventBus,
    /// Program data, shared copy-on-write with every fork ([`Self::share_from`]): a registration on one copies it first.
    listeners: RwLock<Arc<HashMap<String, Vec<ListenerInfo>>>>,
    /// Trait names in first-registration order: fan-out follows declaration order on every path.
    order: RwLock<Arc<Vec<String>>>,
    /// Each event's listeners in fan-out order, built on the first query after the table changed.
    by_event: RwLock<Option<Arc<ListenersByEvent>>>,
    trigger_callback: Option<TriggerCallback>,
}

impl std::fmt::Debug for ListenerManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ListenerManager")
            .field("event_bus", &self.event_bus)
            .field("listeners", &self.listeners)
            .field("listener_count", &self.listener_count())
            .finish()
    }
}

impl ListenerManager {
    /// Create a new listener manager attached to the given event bus.
    pub fn new(event_bus: SharedEventBus) -> Self {
        Self {
            event_bus,
            listeners: RwLock::new(Arc::default()),
            order: RwLock::new(Arc::default()),
            by_event: RwLock::new(None),
            trigger_callback: None,
        }
    }

    /// Set the callback used to trigger internal events.
    pub fn with_trigger_callback(mut self, callback: TriggerCallback) -> Self {
        self.trigger_callback = Some(callback);
        self
    }

    /// Register a listener from a `ListenDefinition`.
    pub fn register(
        &self,
        trait_name: &str,
        orbital: &str,
        listen: &ListenDefinition,
    ) -> Result<SubscriptionId, String> {
        let (event_pattern, source) = match &listen.source {
            Some(source) => (listen.event.clone(), Some(source.clone())),
            None => orbital_core_base::schema::types::split_event_address(&listen.event),
        };
        let triggers = listen
            .triggers
            .clone()
            .unwrap_or_else(|| event_pattern.clone());
        let payload_mapping = listen.payload_mapping.clone().map(Arc::new);
        let guard = listen.guard.clone().map(Arc::new);
        let info_mapping = payload_mapping.clone();
        let info_guard = guard.clone();
        let trait_name_owned = trait_name.to_string();

        let trigger_callback = self.trigger_callback.clone();
        let triggers_clone = triggers.clone();
        let trait_name_clone = trait_name_owned.clone();

        let subscription_id = match trigger_callback {
            None => SubscriptionId(0),
            Some(trigger_callback) => self.event_bus.on(&event_pattern, move |event| {
                let evaluator = Evaluator::new();
                let ctx = BindingContextBuilder::new()
                    .payload(event.payload.clone())
                    .build();

                if let Some(ref guard_expr) = guard {
                    match evaluator.evaluate_guard(guard_expr.as_ref(), &ctx) {
                        Ok(true) => {}
                        Ok(false) => {
                            debug!(
                                event = %event.name,
                                trait_name = %trait_name_clone,
                                "Listener guard blocked event"
                            );
                            return;
                        }
                        Err(_) => return,
                    }
                }

                let mapped_payload = if let Some(ref mapping) = payload_mapping {
                    let mut mapped = ValueMap::default();
                    for (key, expr) in mapping.as_ref() {
                        if let Ok(value) = evaluator.evaluate(expr, &ctx) {
                            mapped.insert(key.to_string().into(), value);
                        }
                    }
                    Value::object(mapped)
                } else {
                    event.payload.clone()
                };

                trigger_callback(&trait_name_clone, &triggers_clone, mapped_payload);
            }),
        };

        let info = ListenerInfo {
            event_pattern: event_pattern.clone(),
            trait_name: trait_name_owned.clone(),
            orbital: orbital.to_string(),
            triggers,
            source,
            payload_mapping: info_mapping,
            guard: info_guard,
            key: listen.key.clone().map(Arc::new),
            subscription_id,
        };

        {
            let mut order = self.order.write();
            if !order.contains(&trait_name_owned) {
                Arc::make_mut(&mut *order).push(trait_name_owned.clone());
            }
            Arc::make_mut(&mut *self.listeners.write())
                .entry(trait_name_owned)
                .or_default()
                .push(info);
        }
        *self.by_event.write() = None;

        Ok(subscription_id)
    }

    /// Register all listeners for a trait.
    pub fn register_all(
        &self,
        trait_name: &str,
        orbital: &str,
        listens: &[ListenDefinition],
    ) -> Vec<Result<SubscriptionId, String>> {
        listens
            .iter()
            .map(|listen| self.register(trait_name, orbital, listen))
            .collect()
    }

    /// Unregister all listeners for a trait.
    pub fn unregister_trait(&self, trait_name: &str) -> usize {
        Arc::make_mut(&mut *self.order.write()).retain(|name| name != trait_name);
        let removed = Arc::make_mut(&mut *self.listeners.write()).remove(trait_name);
        *self.by_event.write() = None;
        match removed {
            Some(infos) => {
                let count = infos.len();
                for info in infos {
                    self.event_bus.off(info.subscription_id);
                }
                count
            }
            None => 0,
        }
    }

    /// Get listener info for a trait.
    pub fn get_listeners(&self, trait_name: &str) -> Vec<ListenerInfo> {
        self.listeners
            .read()
            .get(trait_name)
            .cloned()
            .unwrap_or_default()
    }

    /// Get all registered listener info.
    pub fn all_listeners(&self) -> HashMap<String, Vec<ListenerInfo>> {
        HashMap::clone(&self.listeners.read())
    }

    /// Hold `other`'s listeners as this manager's own, sharing them until either registers more: a fork serves its
    /// parent's program without building the table again. Only a manager with no trigger callback (no bus subscriptions
    /// to make) shares.
    pub fn share_from(&self, other: &ListenerManager) {
        *self.listeners.write() = Arc::clone(&other.listeners.read());
        *self.order.write() = Arc::clone(&other.order.read());
        *self.by_event.write() = other.by_event.read().clone();
    }

    /// Whether this manager subscribes its listeners to the event bus.
    pub fn has_trigger_callback(&self) -> bool {
        self.trigger_callback.is_some()
    }

    /// Every listener that reacts to `event` emitted by `source_trait` — i.e. the
    /// listener's `event_pattern` matches `event` AND its source-scope matches
    /// `source_trait`. This is the synchronous fan-out query the kernel's cascade
    /// dispatch uses (the bus-subscription path needs a `trigger_callback`, which
    /// the wrapping client/server don't set).
    pub fn matching(&self, event: &str, source: &BusEventSource) -> Vec<ListenerInfo> {
        self.by_event()
            .get(event)
            .into_iter()
            .flatten()
            .filter(|l| l.matches_source(source))
            .cloned()
            .collect()
    }

    fn by_event(&self) -> Arc<HashMap<String, Vec<ListenerInfo>>> {
        if let Some(index) = self.by_event.read().as_ref() {
            return Arc::clone(index);
        }
        let mut held = self.by_event.write();
        if let Some(index) = held.as_ref() {
            return Arc::clone(index);
        }
        let order = self.order.read();
        let listeners = self.listeners.read();
        let mut index: HashMap<String, Vec<ListenerInfo>> = HashMap::new();
        for info in order
            .iter()
            .filter_map(|name| listeners.get(name))
            .flatten()
        {
            index
                .entry(info.event_pattern.clone())
                .or_default()
                .push(info.clone());
        }
        let index = Arc::new(index);
        *held = Some(Arc::clone(&index));
        index
    }

    /// The distinct `per` clauses of `trait_name`'s listeners that trigger `event`.
    pub fn row_keys_for(&self, trait_name: &str, event: &str) -> Vec<Arc<SExpression>> {
        let mut keys: Vec<Arc<SExpression>> = Vec::new();
        if let Some(ls) = self.listeners.read().get(trait_name) {
            for key in ls
                .iter()
                .filter(|l| l.triggers == event)
                .filter_map(|l| l.key.clone())
            {
                if !keys.iter().any(|k| **k == *key) {
                    keys.push(key);
                }
            }
        }
        keys
    }

    /// Whether some listener of `trait_name` carries a `per` clause: its rows are addressed by key.
    pub fn is_keyed(&self, trait_name: &str) -> bool {
        self.listeners
            .read()
            .get(trait_name)
            .is_some_and(|ls| ls.iter().any(|l| l.key.is_some()))
    }

    /// The trait names in first-registration order.
    pub fn order(&self) -> Vec<String> {
        Vec::clone(&self.order.read())
    }

    /// Put the registered traits in `order`'s order, those it does not name after them in their own order: a fork's fan-out
    /// follows its parent's however its registrations were made.
    pub fn follow_order(&self, order: &[String]) {
        {
            let mut mine = self.order.write();
            let mut next: Vec<String> =
                order.iter().filter(|n| mine.contains(n)).cloned().collect();
            let rest: Vec<String> = mine.iter().filter(|n| !next.contains(n)).cloned().collect();
            next.extend(rest);
            *mine = Arc::new(next);
        }
        *self.by_event.write() = None;
    }

    /// Get the total count of registered listeners.
    pub fn listener_count(&self) -> usize {
        self.listeners.read().values().map(|v| v.len()).sum()
    }
}

type ListenersByEvent = HashMap<String, Vec<ListenerInfo>>;

#[cfg(test)]
mod tests {
    use super::*;
    use orbital_core_base::json_value::from_json_str;
    use {
        orbital_core_base::events::bus::shared_bus, orbital_core_base::events::types::Event,
        orbital_core_base::value::Value,
    };
    use {
        orbital_core_base::schema::sexpr::SExpression,
        orbital_core_base::schema::types::ListenDefinition,
    };

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn test_register_listener() {
        let bus = shared_bus();
        let manager = ListenerManager::new(bus.clone());

        let listen = ListenDefinition {
            event: "USER_REGISTERED".to_string(),
            triggers: Some("CREATE_PROFILE".to_string()),
            scope: None,
            description: None,
            synonyms: None,
            tier: None,
            payload_mapping: None,
            source: None,
            guard: None,
            key: None,
            event_id: None,
            triggers_id: None,
        };

        let result = manager.register("ProfileManagement", "Orb", &listen);
        assert!(result.is_ok());

        let listeners = manager.get_listeners("ProfileManagement");
        assert_eq!(listeners.len(), 1);
        assert_eq!(listeners[0].event_pattern, "USER_REGISTERED");
        assert_eq!(listeners[0].triggers, "CREATE_PROFILE");
    }

    /// Fan-out order is declaration order (Runtime Spec Clause 5.5: the log is canonical across runtimes).
    #[test]
    fn matching_returns_listeners_in_registration_order() {
        let names = [
            "Once", "Twin", "All", "Prov", "Reenter", "Zeta", "Alpha", "Mid",
        ];
        let manager = ListenerManager::new(shared_bus());
        let listen = ListenDefinition {
            event: "X".to_string(),
            triggers: Some("GOT".to_string()),
            scope: None,
            description: None,
            synonyms: None,
            tier: None,
            payload_mapping: None,
            source: None,
            guard: None,
            key: None,
            event_id: None,
            triggers_id: None,
        };
        for name in names {
            manager.register(name, "Orb", &listen).unwrap();
        }
        for _ in 0..20 {
            let order: Vec<String> = manager
                .matching("X", &BusEventSource::from_trait("Src"))
                .into_iter()
                .map(|l| l.trait_name)
                .collect();
            assert_eq!(order, names);
        }
        manager.unregister_trait("Twin");
        manager.register("Twin", "Orb", &listen).unwrap();
        let order: Vec<String> = manager
            .matching("X", &BusEventSource::from_trait("Src"))
            .into_iter()
            .map(|l| l.trait_name)
            .collect();
        assert_eq!(
            order.last().map(String::as_str),
            Some("Twin"),
            "a re-registered trait goes to the end"
        );
    }

    #[test]
    fn matching_follows_every_change_to_the_table_after_it_was_queried() {
        let listen = |event: &str| ListenDefinition {
            event: event.to_string(),
            triggers: Some("GOT".to_string()),
            scope: None,
            description: None,
            synonyms: None,
            tier: None,
            payload_mapping: None,
            source: None,
            guard: None,
            key: None,
            event_id: None,
            triggers_id: None,
        };
        let heard = |manager: &ListenerManager, event: &str| -> Vec<String> {
            manager
                .matching(event, &BusEventSource::from_trait("Src"))
                .into_iter()
                .map(|l| l.trait_name)
                .collect()
        };
        let manager = ListenerManager::new(shared_bus());
        manager.register("A", "Orb", &listen("X")).unwrap();
        manager.register("B", "Orb", &listen("X")).unwrap();
        manager.register("C", "Orb", &listen("Y")).unwrap();
        assert_eq!(heard(&manager, "X"), ["A", "B"]);
        assert_eq!(heard(&manager, "Y"), ["C"]);
        manager.register("C", "Orb", &listen("X")).unwrap();
        manager.register("A", "Orb", &listen("X")).unwrap();
        assert_eq!(
            heard(&manager, "X"),
            ["A", "A", "B", "C"],
            "a trait's later listen keeps its trait's place"
        );
        manager.follow_order(&["C".to_string(), "B".to_string()]);
        assert_eq!(heard(&manager, "X"), ["C", "B", "A", "A"]);
        manager.unregister_trait("B");
        assert_eq!(heard(&manager, "X"), ["C", "A", "A"]);
        assert!(
            heard(&manager, "Z").is_empty(),
            "control: an event nobody listens for"
        );
        let fork = ListenerManager::new(shared_bus());
        fork.share_from(&manager);
        assert_eq!(heard(&fork, "X"), ["C", "A", "A"]);
        fork.register("D", "Orb", &listen("X")).unwrap();
        assert_eq!(heard(&fork, "X"), ["C", "A", "A", "D"]);
        assert_eq!(
            heard(&manager, "X"),
            ["C", "A", "A"],
            "a fork's registration leaves its parent's table alone"
        );
    }

    #[test]
    fn test_listener_triggers_callback() {
        let bus = shared_bus();
        let triggered = Arc::new(AtomicUsize::new(0));
        let triggered_clone = triggered.clone();

        let manager = ListenerManager::new(bus.clone()).with_trigger_callback(Arc::new(
            move |trait_name, event, _payload| {
                assert_eq!(trait_name, "ProfileManagement");
                assert_eq!(event, "CREATE_PROFILE");
                triggered_clone.fetch_add(1, Ordering::SeqCst);
            },
        ));

        let listen = ListenDefinition {
            event: "USER_REGISTERED".to_string(),
            triggers: Some("CREATE_PROFILE".to_string()),
            scope: None,
            description: None,
            synonyms: None,
            tier: None,
            payload_mapping: None,
            source: None,
            guard: None,
            key: None,
            event_id: None,
            triggers_id: None,
        };

        manager
            .register("ProfileManagement", "Orb", &listen)
            .unwrap();

        bus.emit(Event::new("USER_REGISTERED", Value::Null));

        assert_eq!(triggered.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn test_listener_with_guard() {
        let bus = shared_bus();
        let triggered = Arc::new(AtomicUsize::new(0));
        let triggered_clone = triggered.clone();

        let manager =
            ListenerManager::new(bus.clone()).with_trigger_callback(Arc::new(move |_, _, _| {
                triggered_clone.fetch_add(1, Ordering::SeqCst);
            }));

        let listen = ListenDefinition {
            event: "USER_UPDATED".to_string(),
            triggers: Some("SYNC_PROFILE".to_string()),
            scope: None,
            source: None,
            description: None,
            synonyms: None,
            tier: None,
            payload_mapping: None,
            guard: Some(from_json_str(r#"["=", "@payload.status", "active"]"#).unwrap()),
            key: None,
            event_id: None,
            triggers_id: None,
        };

        manager
            .register("ProfileManagement", "Orb", &listen)
            .unwrap();

        let mut payload1 = ValueMap::default();
        payload1.insert("status".into(), Value::string("pending"));
        bus.emit(Event::new("USER_UPDATED", Value::object(payload1)));

        assert_eq!(triggered.load(Ordering::SeqCst), 0);

        let mut payload2 = ValueMap::default();
        payload2.insert("status".into(), Value::string("active"));
        bus.emit(Event::new("USER_UPDATED", Value::object(payload2)));

        assert_eq!(triggered.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn test_listener_with_payload_mapping() {
        let bus = shared_bus();
        let received_payload = Arc::new(RwLock::new(Value::Null));
        let received_clone = received_payload.clone();

        let manager = ListenerManager::new(bus.clone()).with_trigger_callback(Arc::new(
            move |_, _, payload| {
                *received_clone.write() = payload;
            },
        ));

        let mut mapping = orbital_core_base::schema::sexpr::SObject::default();
        mapping.insert(
            "userId".into(),
            from_json_str::<SExpression>(r#""@payload.id""#).unwrap(),
        );

        let listen = ListenDefinition {
            event: "USER_CREATED".to_string(),
            triggers: Some("INIT_PROFILE".to_string()),
            scope: None,
            description: None,
            synonyms: None,
            tier: None,
            payload_mapping: Some(mapping),
            source: None,
            guard: None,
            key: None,
            event_id: None,
            triggers_id: None,
        };

        manager
            .register("ProfileManagement", "Orb", &listen)
            .unwrap();

        let mut payload = ValueMap::default();
        payload.insert("id".into(), Value::string("user-123"));
        payload.insert("name".into(), Value::string("John"));
        bus.emit(Event::new("USER_CREATED", Value::object(payload)));

        let received = received_payload.read();
        if let Value::Object(obj) = &*received {
            assert!(obj.contains_key("userId"));
        }
    }

    #[test]
    fn a_listens_guard_and_mapping_are_one_copy_shared_by_the_bus_handler_and_every_listener_info()
    {
        let manager = ListenerManager::new(shared_bus());
        let mut mapping = orbital_core_base::schema::sexpr::SObject::default();
        mapping.insert(
            "userId".into(),
            from_json_str::<SExpression>(r#""@payload.id""#).unwrap(),
        );
        let listen = ListenDefinition {
            event: "USER_CREATED".to_string(),
            triggers: Some("INIT_PROFILE".to_string()),
            scope: None,
            description: None,
            synonyms: None,
            tier: None,
            payload_mapping: Some(mapping),
            source: None,
            guard: Some(from_json_str::<SExpression>(r#"["=", "@payload.kind", "new"]"#).unwrap()),
            key: None,
            event_id: None,
            triggers_id: None,
        };
        manager.register("Profile", "Orb", &listen).unwrap();
        let first = manager.get_listeners("Profile").remove(0);
        let second = manager.get_listeners("Profile").remove(0);
        let (guard, other) = (
            first.guard.as_ref().unwrap(),
            second.guard.as_ref().unwrap(),
        );
        assert!(
            Arc::ptr_eq(guard, other),
            "a listener info clone must share the guard"
        );
        assert!(Arc::ptr_eq(
            first.payload_mapping.as_ref().unwrap(),
            second.payload_mapping.as_ref().unwrap()
        ));
        assert_eq!(Arc::strong_count(guard), 3, "manager info + the two clones: no trigger callback, so no bus handler and no private copies");
        let subscribed =
            ListenerManager::new(shared_bus()).with_trigger_callback(Arc::new(|_, _, _| {}));
        subscribed.register("Profile", "Orb", &listen).unwrap();
        let held = subscribed.get_listeners("Profile").remove(0);
        assert_eq!(
            Arc::strong_count(held.guard.as_ref().unwrap()),
            3,
            "control: with a callback the bus handler holds the one copy too"
        );
    }

    #[test]
    fn control_a_listen_without_a_guard_or_mapping_holds_neither() {
        let manager = ListenerManager::new(shared_bus());
        let listen = ListenDefinition {
            event: "USER_CREATED".to_string(),
            triggers: None,
            scope: None,
            description: None,
            synonyms: None,
            tier: None,
            payload_mapping: None,
            source: None,
            guard: None,
            key: None,
            event_id: None,
            triggers_id: None,
        };
        manager.register("Profile", "Orb", &listen).unwrap();
        let info = manager.get_listeners("Profile").remove(0);
        assert!(info.guard.is_none() && info.payload_mapping.is_none());
    }

    #[test]
    fn test_unregister_trait() {
        let bus = shared_bus();
        let manager = ListenerManager::new(bus.clone());

        let listen1 = ListenDefinition {
            event: "EVENT_1".to_string(),
            triggers: Some("TRIGGER_1".to_string()),
            scope: None,
            description: None,
            synonyms: None,
            tier: None,
            payload_mapping: None,
            source: None,
            guard: None,
            key: None,
            event_id: None,
            triggers_id: None,
        };

        let listen2 = ListenDefinition {
            event: "EVENT_2".to_string(),
            triggers: Some("TRIGGER_2".to_string()),
            scope: None,
            description: None,
            synonyms: None,
            tier: None,
            payload_mapping: None,
            source: None,
            guard: None,
            key: None,
            event_id: None,
            triggers_id: None,
        };

        manager.register("TestTrait", "Orb", &listen1).unwrap();
        manager.register("TestTrait", "Orb", &listen2).unwrap();

        assert_eq!(manager.listener_count(), 2);

        let removed = manager.unregister_trait("TestTrait");
        assert_eq!(removed, 2);
        assert_eq!(manager.listener_count(), 0);
    }

    #[test]
    fn test_register_all() {
        let bus = shared_bus();
        let manager = ListenerManager::new(bus.clone());

        let listens = vec![
            ListenDefinition {
                event: "EVENT_1".to_string(),
                triggers: Some("TRIGGER_1".to_string()),
                scope: None,
                source: None,
                description: None,
                synonyms: None,
                tier: None,
                payload_mapping: None,
                guard: None,
                key: None,
                event_id: None,
                triggers_id: None,
            },
            ListenDefinition {
                event: "EVENT_2".to_string(),
                triggers: Some("TRIGGER_2".to_string()),
                scope: None,
                source: None,
                description: None,
                synonyms: None,
                tier: None,
                payload_mapping: None,
                guard: None,
                key: None,
                event_id: None,
                triggers_id: None,
            },
        ];

        let results = manager.register_all("TestTrait", "Orb", &listens);
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|r| r.is_ok()));
        assert_eq!(manager.listener_count(), 2);
    }
}

#[allow(unused_imports)]
pub use orbital_core_base::listen_match::matches_listen_source;
