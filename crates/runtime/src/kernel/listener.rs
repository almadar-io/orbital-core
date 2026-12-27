//! Cross-orbital event listener wiring for the runtime kernel.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use orbital_core_base::bus_event::BusEventSource;
use orbital_core_base::value::ValueMap;
use orbital_core_base::schema::types::ListenSource;
use orbital_core_base::schema::sexpr::SExpression;
use orbital_core_eval::evaluator::context::BindingContextBuilder;
use orbital_core_eval::evaluator::Evaluator;
use orbital_core_base::schema::types::ListenDefinition;
use orbital_core_base::events::bus::SharedEventBus;
use orbital_core_base::events::types::SubscriptionId;
use orbital_core_base::value::Value;
use orbital_core_base::sync::RwLock;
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

/// The event `listen` hears and the source it names, one written inside the event's own text included.
pub(crate) fn heard_address(listen: &ListenDefinition) -> (String, Option<ListenSource>) {
    match &listen.source {
        Some(source) => (listen.event.to_string(), Some(source.clone())),
        None => orbital_core_base::schema::types::split_event_address(&listen.event),
    }
}

impl ListenerInfo {
    /// The listener `listen` declares on `trait_name` of `orbital`.
    fn declared(trait_name: &str, orbital: &str, listen: &ListenDefinition, subscription_id: SubscriptionId) -> Self {
        let (event_pattern, source) = heard_address(listen);
        let triggers = listen.triggers.as_ref().map_or_else(|| event_pattern.clone(), |t| t.to_string());
        Self {
            event_pattern,
            trait_name: trait_name.to_string(),
            orbital: orbital.to_string(),
            triggers,
            source,
            payload_mapping: listen.payload_mapping.clone().map(Arc::new),
            guard: listen.guard.clone().map(Arc::new),
            key: listen.key.clone().map(Arc::new),
            subscription_id,
        }
    }
}

/// A program's cross-orbital listeners by trait, and the trait names in first-registration order: fan-out follows
/// declaration order on every path. Program data: the registered program holds it (P-058 W15).
#[derive(Debug, Clone, Default)]
pub struct ListenerTable {
    listeners: HashMap<String, Vec<ListenerInfo>>,
    order: Vec<String>,
    /// Each event's listeners in fan-out order, built on the first query after the table changed.
    by_event: std::sync::OnceLock<Arc<ListenersByEvent>>,
}

type ListenersByEvent = HashMap<String, Vec<ListenerInfo>>;

impl ListenerTable {
    fn add(&mut self, info: ListenerInfo) {
        if !self.order.contains(&info.trait_name) {
            self.order.push(info.trait_name.clone());
        }
        self.listeners.entry(info.trait_name.clone()).or_default().push(info);
        self.by_event = std::sync::OnceLock::new();
    }

    /// Add the listener `listen` declares on `trait_name` of `orbital`.
    pub fn register(&mut self, trait_name: &str, orbital: &str, listen: &ListenDefinition) {
        self.add(ListenerInfo::declared(trait_name, orbital, listen, SubscriptionId(0)));
    }

    pub(crate) fn remove(&mut self, trait_name: &str) -> Option<Vec<ListenerInfo>> {
        self.order.retain(|name| name != trait_name);
        self.by_event = std::sync::OnceLock::new();
        self.listeners.remove(trait_name)
    }

    /// The listeners of `trait_name`.
    pub fn of(&self, trait_name: &str) -> Vec<ListenerInfo> {
        self.listeners.get(trait_name).cloned().unwrap_or_default()
    }

    /// Every listener by trait.
    pub fn all(&self) -> &HashMap<String, Vec<ListenerInfo>> {
        &self.listeners
    }

    /// Every listener that reacts to `event` emitted by `source`, in declaration order: its `event_pattern` matches
    /// `event` and its source scope matches `source`.
    pub fn matching(&self, event: &str, source: &BusEventSource) -> Vec<ListenerInfo> {
        self.by_event().get(event).into_iter().flatten().filter(|l| l.matches_source(source)).cloned().collect()
    }

    /// Whether a listener [`Self::matching`] would answer satisfies `test`, copying none.
    pub fn any_matching(&self, event: &str, source: &BusEventSource, mut test: impl FnMut(&ListenerInfo) -> bool) -> bool {
        self.by_event().get(event).into_iter().flatten().any(|l| l.matches_source(source) && test(l))
    }

    fn by_event(&self) -> &Arc<ListenersByEvent> {
        self.by_event.get_or_init(|| {
            let mut index = ListenersByEvent::new();
            for info in self.order.iter().filter_map(|name| self.listeners.get(name)).flatten() {
                index.entry(info.event_pattern.clone()).or_default().push(info.clone());
            }
            Arc::new(index)
        })
    }

    /// The distinct `per` clauses of `trait_name`'s listeners that trigger `event`.
    pub fn row_keys_for(&self, trait_name: &str, event: &str) -> Vec<Arc<SExpression>> {
        let mut keys: Vec<Arc<SExpression>> = Vec::new();
        if let Some(ls) = self.listeners.get(trait_name) {
            for key in ls.iter().filter(|l| l.triggers == event).filter_map(|l| l.key.clone()) {
                if !keys.iter().any(|k| **k == *key) {
                    keys.push(key);
                }
            }
        }
        keys
    }

    /// Whether some listener of `trait_name` carries a `per` clause: its rows are addressed by key.
    pub fn is_keyed(&self, trait_name: &str) -> bool {
        self.listeners.get(trait_name).is_some_and(|ls| ls.iter().any(|l| l.key.is_some()))
    }

    /// Whether a `$MOUNT` listen of `trait_name` that triggers `event` carries a `per` clause: it states the row a page
    /// has open (EXEC-STEP-1a).
    pub fn mounts_by_key(&self, trait_name: &str, event: &str) -> bool {
        let mount = crate::effects::response::LifecycleEvent::Mount.as_str();
        self.listeners.get(trait_name).is_some_and(|ls| ls.iter().any(|l| l.event_pattern == mount && l.triggers == event && l.key.is_some()))
    }

    /// The trait names in first-registration order.
    pub fn order(&self) -> &[String] {
        &self.order
    }

    /// Put the registered traits in `order`'s order, those it does not name after them in their own order.
    pub fn follow_order(&mut self, order: &[String]) {
        let mut next: Vec<String> = order.iter().filter(|n| self.order.contains(n)).cloned().collect();
        let rest: Vec<String> = self.order.iter().filter(|n| !next.contains(n)).cloned().collect();
        next.extend(rest);
        self.order = next;
        self.by_event = std::sync::OnceLock::new();
    }

    /// The total count of registered listeners.
    pub fn count(&self) -> usize {
        self.listeners.values().map(Vec::len).sum()
    }
}

/// A [`ListenerTable`] of its own, each listener also subscribed on an event bus when a trigger callback is set.
pub struct ListenerManager {
    event_bus: SharedEventBus,
    table: RwLock<Arc<ListenerTable>>,
    trigger_callback: Option<TriggerCallback>,
}

impl std::fmt::Debug for ListenerManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ListenerManager")
            .field("event_bus", &self.event_bus)
            .field("table", &self.table)
            .field("listener_count", &self.listener_count())
            .finish()
    }
}

impl ListenerManager {
    /// Create a new listener manager attached to the given event bus.
    pub fn new(event_bus: SharedEventBus) -> Self {
        Self {
            event_bus,
            table: RwLock::new(Arc::default()),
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
        let mut info = ListenerInfo::declared(trait_name, orbital, listen, SubscriptionId(0));
        if let Some(trigger_callback) = self.trigger_callback.clone() {
            let guard = info.guard.clone();
            let payload_mapping = info.payload_mapping.clone();
            let triggers = info.triggers.clone();
            let trait_name = info.trait_name.clone();
            info.subscription_id = self.event_bus.on(&info.event_pattern, move |event| {
                let evaluator = Evaluator::new();
                let ctx = BindingContextBuilder::new().payload(event.payload.clone()).build();
                if let Some(ref guard_expr) = guard {
                    match evaluator.evaluate_guard(guard_expr.as_ref(), &ctx) {
                        Ok(true) => {}
                        Ok(false) => {
                            debug!(event = %event.name, trait_name = %trait_name, "Listener guard blocked event");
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
                trigger_callback(&trait_name, &triggers, mapped_payload);
            });
        }
        let subscription_id = info.subscription_id;
        Arc::make_mut(&mut *self.table.write()).add(info);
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
        match Arc::make_mut(&mut *self.table.write()).remove(trait_name) {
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
        self.table.read().of(trait_name)
    }

    /// Get all registered listener info.
    pub fn all_listeners(&self) -> HashMap<String, Vec<ListenerInfo>> {
        self.table.read().all().clone()
    }

    /// Whether this manager subscribes its listeners to the event bus.
    pub fn has_trigger_callback(&self) -> bool {
        self.trigger_callback.is_some()
    }

    /// Every listener that reacts to `event` emitted by `source_trait`, in declaration order ([`ListenerTable::matching`]).
    pub fn matching(&self, event: &str, source: &BusEventSource) -> Vec<ListenerInfo> {
        self.table.read().matching(event, source)
    }

    /// The distinct `per` clauses of `trait_name`'s listeners that trigger `event`.
    pub fn row_keys_for(&self, trait_name: &str, event: &str) -> Vec<Arc<SExpression>> {
        self.table.read().row_keys_for(trait_name, event)
    }

    /// Whether some listener of `trait_name` carries a `per` clause: its rows are addressed by key.
    pub fn is_keyed(&self, trait_name: &str) -> bool {
        self.table.read().is_keyed(trait_name)
    }

    /// The trait names in first-registration order.
    pub fn order(&self) -> Vec<String> {
        self.table.read().order().to_vec()
    }

    /// Get the total count of registered listeners.
    pub fn listener_count(&self) -> usize {
        self.table.read().count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbital_core_base::json_value::from_json_str;
    use {orbital_core_base::schema::types::ListenDefinition, orbital_core_base::schema::sexpr::SExpression};
    use {orbital_core_base::events::bus::shared_bus, orbital_core_base::events::types::Event, orbital_core_base::value::Value};

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn test_register_listener() {
        let bus = shared_bus();
        let manager = ListenerManager::new(bus.clone());

        let listen = ListenDefinition {
            event: orbital_core_base::schema::NonEmptyText::lit("USER_REGISTERED"),
            triggers: Some(orbital_core_base::schema::NonEmptyText::lit("CREATE_PROFILE")),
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

    fn plain_listen() -> ListenDefinition {
        ListenDefinition {
            event: orbital_core_base::schema::NonEmptyText::lit("X"),
            triggers: Some(orbital_core_base::schema::NonEmptyText::lit("GOT")),
            scope: None,
            description: None,
            synonyms: None,
            tier: None,
            payload_mapping: None,
            source: Some(ListenSource::Any),
            guard: None,
            key: None,
            event_id: None,
            triggers_id: None,
        }
    }

    // G-ORBITAL-CORE-248: registering and fanning out on one table take one lock, so neither can wait on the other.
    #[test]
    fn registering_listeners_while_another_thread_fans_out_neither_deadlocks_nor_loses_a_listener() {
        let manager = ListenerManager::new(shared_bus());
        let listen = plain_listen();
        std::thread::scope(|scope| {
            let registrar = scope.spawn(|| {
                for n in 0..200 {
                    manager.register(&format!("T{n}"), "Orb", &listen).unwrap();
                }
            });
            let reader = scope.spawn(|| {
                for _ in 0..200 {
                    manager.matching("X", &BusEventSource::from_trait("Src"));
                }
            });
            registrar.join().unwrap();
            reader.join().unwrap();
        });
        assert_eq!(manager.matching("X", &BusEventSource::from_trait("Src")).len(), 200);
    }

    #[test]
    fn control_a_lone_register_then_fan_out_sees_the_listener() {
        let manager = ListenerManager::new(shared_bus());
        manager.register("T0", "Orb", &plain_listen()).unwrap();
        assert_eq!(manager.matching("X", &BusEventSource::from_trait("Src")).len(), 1);
    }

    #[test]
    fn matching_follows_every_change_to_the_table_after_it_was_queried() {
        let listen = |event: &str| ListenDefinition {
            event: orbital_core_base::schema::NonEmptyText::new(event.to_string()).expect("test event is non-empty"),
            triggers: Some(orbital_core_base::schema::NonEmptyText::lit("GOT")),
            scope: None,
            description: None,
            synonyms: None,
            tier: None,
            payload_mapping: None,
            source: Some(ListenSource::Any),
            guard: None,
            key: None,
            event_id: None,
            triggers_id: None,
        };
        let heard = |table: &ListenerTable, event: &str| -> Vec<String> {
            table.matching(event, &BusEventSource::from_trait("Src")).into_iter().map(|l| l.trait_name).collect()
        };
        let mut table = ListenerTable::default();
        table.register("A", "Orb", &listen("X"));
        table.register("B", "Orb", &listen("X"));
        table.register("C", "Orb", &listen("Y"));
        assert_eq!(heard(&table, "X"), ["A", "B"]);
        assert_eq!(heard(&table, "Y"), ["C"]);
        table.register("C", "Orb", &listen("X"));
        table.register("A", "Orb", &listen("X"));
        assert_eq!(heard(&table, "X"), ["A", "A", "B", "C"], "a trait's later listen keeps its trait's place");
        table.follow_order(&["C".to_string(), "B".to_string()]);
        assert_eq!(heard(&table, "X"), ["C", "B", "A", "A"]);
        table.remove("B");
        assert_eq!(heard(&table, "X"), ["C", "A", "A"]);
        assert!(heard(&table, "Z").is_empty(), "control: an event nobody listens for");
        let mut next = table.clone();
        assert_eq!(heard(&next, "X"), ["C", "A", "A"]);
        next.register("D", "Orb", &listen("X"));
        assert_eq!(heard(&next, "X"), ["C", "A", "A", "D"]);
        assert_eq!(heard(&table, "X"), ["C", "A", "A"], "the next snapshot's registration leaves the published table alone");
    }

    /// Fan-out order is declaration order (Runtime Spec Clause 5.5: the log is canonical across runtimes).
    #[test]
    fn matching_returns_listeners_in_registration_order() {
        let names = [
            "Once", "Twin", "All", "Prov", "Reenter", "Zeta", "Alpha", "Mid",
        ];
        let manager = ListenerManager::new(shared_bus());
        let listen = ListenDefinition {
            event: orbital_core_base::schema::NonEmptyText::lit("X"),
            triggers: Some(orbital_core_base::schema::NonEmptyText::lit("GOT")),
            scope: None,
            description: None,
            synonyms: None,
            tier: None,
            payload_mapping: None,
            source: Some(ListenSource::Any),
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
            event: orbital_core_base::schema::NonEmptyText::lit("USER_REGISTERED"),
            triggers: Some(orbital_core_base::schema::NonEmptyText::lit("CREATE_PROFILE")),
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
            event: orbital_core_base::schema::NonEmptyText::lit("USER_UPDATED"),
            triggers: Some(orbital_core_base::schema::NonEmptyText::lit("SYNC_PROFILE")),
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
            event: orbital_core_base::schema::NonEmptyText::lit("USER_CREATED"),
            triggers: Some(orbital_core_base::schema::NonEmptyText::lit("INIT_PROFILE")),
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
    fn a_listens_guard_and_mapping_are_one_copy_shared_by_the_bus_handler_and_every_listener_info() {
        let manager = ListenerManager::new(shared_bus());
        let mut mapping = orbital_core_base::schema::sexpr::SObject::default();
        mapping.insert("userId".into(), from_json_str::<SExpression>(r#""@payload.id""#).unwrap());
        let listen = ListenDefinition {
            event: orbital_core_base::schema::NonEmptyText::lit("USER_CREATED"),
            triggers: Some(orbital_core_base::schema::NonEmptyText::lit("INIT_PROFILE")),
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
        let (guard, other) = (first.guard.as_ref().unwrap(), second.guard.as_ref().unwrap());
        assert!(Arc::ptr_eq(guard, other), "a listener info clone must share the guard");
        assert!(Arc::ptr_eq(first.payload_mapping.as_ref().unwrap(), second.payload_mapping.as_ref().unwrap()));
        assert_eq!(Arc::strong_count(guard), 3, "manager info + the two clones: no trigger callback, so no bus handler and no private copies");
        let subscribed = ListenerManager::new(shared_bus()).with_trigger_callback(Arc::new(|_, _, _| {}));
        subscribed.register("Profile", "Orb", &listen).unwrap();
        let held = subscribed.get_listeners("Profile").remove(0);
        assert_eq!(Arc::strong_count(held.guard.as_ref().unwrap()), 3, "control: with a callback the bus handler holds the one copy too");
    }

    #[test]
    fn control_a_listen_without_a_guard_or_mapping_holds_neither() {
        let manager = ListenerManager::new(shared_bus());
        let listen = ListenDefinition {
            event: orbital_core_base::schema::NonEmptyText::lit("USER_CREATED"),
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
            event: orbital_core_base::schema::NonEmptyText::lit("EVENT_1"),
            triggers: Some(orbital_core_base::schema::NonEmptyText::lit("TRIGGER_1")),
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
            event: orbital_core_base::schema::NonEmptyText::lit("EVENT_2"),
            triggers: Some(orbital_core_base::schema::NonEmptyText::lit("TRIGGER_2")),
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
                event: orbital_core_base::schema::NonEmptyText::lit("EVENT_1"),
                triggers: Some(orbital_core_base::schema::NonEmptyText::lit("TRIGGER_1")),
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
                event: orbital_core_base::schema::NonEmptyText::lit("EVENT_2"),
                triggers: Some(orbital_core_base::schema::NonEmptyText::lit("TRIGGER_2")),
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
pub use orbital_core_base::listen_match::{matches_listen_source};
