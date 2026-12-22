//! Building an executor: its environment, delegate and handlers.

use super::*;

impl EffectExecutor {
    /// Create a new effect executor for the given environment
    pub fn new(environment: RuntimeEnvironment) -> Self {
        Self {
            environment,
            persistence: None,
            fetch_handler: None,
            service_handler: None,
            call_canceller: None,
            substrate_handler: None,
            delegate: None,
            entity_policies: None,
            operator_sites: None,
            trait_modes: None,
            host_streams: Arc::default(),
            asks_viewer: Arc::default(),
            host_contracts: None,
            deleted_rows: Arc::default(),
        }
    }

    /// Set the table the kernel judges delete notices from.
    pub(crate) fn with_deleted_rows(mut self, rows: Arc<crate::kernel::deleted_rows::DeletedRows>) -> Self {
        self.deleted_rows = rows;
        self
    }

    /// This executor as the step `step` names it sees the host: every handler that asks the host asks it for that step.
    pub(super) fn in_step(&self, step: &dyn StepLedgerRef) -> Self {
        fn stepped<T: ?Sized>(slot: &Option<Arc<T>>, ask: impl FnOnce(&T) -> Option<Arc<T>>) -> Option<Arc<T>> {
            slot.as_ref().map(|handler| ask(handler).unwrap_or_else(|| Arc::clone(handler)))
        }
        let Self {
            environment,
            persistence,
            fetch_handler,
            service_handler,
            call_canceller,
            substrate_handler,
            delegate,
            entity_policies,
            operator_sites,
            trait_modes,
            host_streams,
            asks_viewer,
            host_contracts,
            deleted_rows,
        } = self;
        Self {
            environment: *environment,
            persistence: stepped(persistence, |handler| handler.in_step(step)),
            fetch_handler: stepped(fetch_handler, |handler| handler.in_step(step)),
            service_handler: stepped(service_handler, |handler| handler.in_step(step)),
            call_canceller: stepped(call_canceller, |handler| handler.in_step(step)),
            substrate_handler: stepped(substrate_handler, |handler| handler.in_step(step)),
            delegate: delegate.clone(),
            entity_policies: entity_policies.clone(),
            operator_sites: operator_sites.clone(),
            trait_modes: trait_modes.clone(),
            host_streams: Arc::clone(host_streams),
            asks_viewer: Arc::clone(asks_viewer),
            host_contracts: host_contracts.clone(),
            deleted_rows: Arc::clone(deleted_rows),
        }
    }

    /// List this kernel's client host asks for the opener's viewer instead of running them as substrate asks (a guest).
    pub fn set_asks_viewer(&self, asks: bool) {
        self.asks_viewer.store(asks, std::sync::atomic::Ordering::SeqCst);
    }

    /// Share the program's `asks_viewer` flag and host-held stream keys: every kernel of one program reads one of each.
    pub(crate) fn with_program_streams(mut self, asks_viewer: Arc<std::sync::atomic::AtomicBool>, host_streams: Arc<orbital_core_base::sync::Mutex<std::collections::HashSet<String>>>) -> Self {
        self.asks_viewer = asks_viewer;
        self.host_streams = host_streams;
        self
    }

    /// Set where the host contracts a generic `host/ask` is checked against are read.
    pub fn with_host_contracts(mut self, check: Arc<super::HostContractCheck>) -> Self {
        self.host_contracts = Some(check);
        self
    }

    /// Set where a trait name's dispatch mode is read, which places a trace subscription (EXEC-DIST-14).
    pub fn with_trait_modes(mut self, modes: Arc<TraitModes>) -> Self {
        self.trait_modes = Some(modes);
        self
    }

    /// Create a server-side executor
    pub fn server() -> Self {
        Self::new(RuntimeEnvironment::Server)
    }

    /// Create a client-side executor
    pub fn client() -> Self {
        Self::new(RuntimeEnvironment::Client)
    }

    /// Set the persistence handler
    pub fn with_persistence(mut self, handler: Arc<dyn PersistenceHandler>) -> Self {
        self.persistence = Some(handler);
        self
    }

    /// The raw bounded read of `entity_type` through the persistence handler as the step `ctx` belongs to sees the host, when it
    /// belongs to one (`store/sample`).
    pub fn sample_rows(&self, entity_type: &str, limit: usize, ctx: Option<&BindingContext>) -> Result<Vec<Value>, String> {
        match ctx.and_then(|ctx| ctx.step_role().ledger.as_ref()) {
            Some(step) => self.in_step(step.as_ref()).sample_here(entity_type, limit),
            None => self.sample_here(entity_type, limit),
        }
    }

    fn sample_here(&self, entity_type: &str, limit: usize) -> Result<Vec<Value>, String> {
        match &self.persistence {
            Some(store) => store.sample(entity_type, limit),
            None => Err("no store is configured".to_string()),
        }
    }

    /// Set the fetch handler
    pub fn with_fetch_handler(mut self, handler: Arc<dyn FetchHandler>) -> Self {
        self.fetch_handler = Some(handler);
        self
    }

    pub fn with_substrate_handler(mut self, handler: Arc<dyn SubstrateHandler>) -> Self {
        self.substrate_handler = Some(handler);
        self
    }

    /// Set the service handler
    pub fn with_service_handler(mut self, handler: Arc<dyn ServiceHandler>) -> Self {
        self.service_handler = Some(handler);
        self
    }

    /// Set where `cancel-call` goes when no service handler is set.
    pub fn with_call_canceller(mut self, canceller: Arc<dyn ServiceHandler>) -> Self {
        self.call_canceller = Some(canceller);
        self
    }

    /// Set the delegate for cross-environment effects
    pub fn with_delegate(mut self, delegate: Arc<dyn EffectDelegate>) -> Self {
        self.delegate = Some(delegate);
        self
    }

    /// Set the schema-derived entity access policy table, shared with the
    /// kernel's `FetchHandler` so both the read and write sides check the
    /// same declared directives.
    pub fn with_entity_policies(self, table: Arc<RwLock<Arc<EntityAccessTable>>>) -> Self {
        self.with_policy_view(crate::kernel::program_snapshot::TableView::cell(table))
    }

    /// [`Self::with_entity_policies`] read through a view: the kernel's is the registered program's table.
    pub(crate) fn with_policy_view(mut self, table: crate::kernel::program_snapshot::TableView<EntityAccessTable>) -> Self {
        self.entity_policies = Some(table);
        self
    }

    /// The operator sites the kernel's registered program carries.
    pub(crate) fn with_operator_sites(
        mut self,
        sites: crate::kernel::program_snapshot::TableView<std::collections::BTreeMap<String, orbital_core_base::runs_on::RunsOn>>,
    ) -> Self {
        self.operator_sites = Some(sites);
        self
    }

    /// Get the current environment
    pub fn environment(&self) -> RuntimeEnvironment {
        self.environment
    }

    /// The configured cross-environment delegate, if any. `RuntimeKernel::
    /// dispatch_with_server_leg` downcasts this (via `EffectDelegate::as_any`)
    /// to the concrete `ServerLegCollector` every client-role kernel installs.
    pub fn delegate(&self) -> Option<&Arc<dyn EffectDelegate>> {
        self.delegate.as_ref()
    }
}

#[cfg(test)]
mod in_step_copy_tests {
    use super::*;

    struct Inert;

    impl ServiceHandler for Inert {
        fn call(&self, _service: &str, _method: &str, _args: &Value, _key: Option<&str>, _caller: Option<&ServiceCaller>) -> Result<Value, String> {
            Ok(Value::Null)
        }

        fn cancel(&self, _key: &str) -> Result<(), String> {
            Ok(())
        }
    }

    impl SubstrateHandler for Inert {
        fn run(&self, _op: &str, _args: &[Value]) -> Result<Value, SubstrateFailure> {
            Ok(Value::Null)
        }
    }

    impl EffectDelegate for Inert {
        fn delegate(&self, _effect: &Effect, _target: RuntimeEnvironment) -> Result<(), String> {
            Ok(())
        }
    }

    #[derive(Debug)]
    struct NoLedger;

    impl StepLedgerRef for NoLedger {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    #[test]
    fn in_step_copies_every_field_of_a_fully_set_executor() {
        let store = Arc::new(InMemoryPersistence::new());
        let held = EffectExecutor::client()
            .with_persistence(store.clone())
            .with_fetch_handler(store)
            .with_service_handler(Arc::new(Inert))
            .with_call_canceller(Arc::new(Inert))
            .with_substrate_handler(Arc::new(Inert))
            .with_delegate(Arc::new(Inert))
            .with_entity_policies(Arc::new(RwLock::new(Arc::new(EntityAccessTable::default()))))
            .with_operator_sites(crate::kernel::program_snapshot::TableView::cell(Arc::new(RwLock::new(Arc::new(Default::default())))))
            .with_trait_modes(Arc::new(|_: &str| None))
            .with_host_contracts(Arc::new(|_: &[Value]| Ok(String::new())));
        held.host_streams.lock().insert("stream".to_string());
        held.set_asks_viewer(true);

        let EffectExecutor {
            environment,
            persistence,
            fetch_handler,
            service_handler,
            call_canceller,
            substrate_handler,
            delegate,
            entity_policies,
            operator_sites,
            trait_modes,
            host_streams,
            asks_viewer,
            host_contracts,
            deleted_rows,
        } = held.in_step(&NoLedger);
        assert!(Arc::ptr_eq(&deleted_rows, &held.deleted_rows));

        fn same<T: ?Sized>(copy: &Option<Arc<T>>, held: &Option<Arc<T>>) -> bool {
            matches!((copy, held), (Some(copy), Some(held)) if Arc::ptr_eq(copy, held))
        }
        assert_eq!(environment, held.environment);
        assert!(same(&persistence, &held.persistence));
        assert!(same(&fetch_handler, &held.fetch_handler));
        assert!(same(&service_handler, &held.service_handler));
        assert!(same(&call_canceller, &held.call_canceller));
        assert!(same(&substrate_handler, &held.substrate_handler));
        assert!(same(&delegate, &held.delegate));
        assert!(same(&entity_policies.map(|view| view.read()), &held.entity_policies.as_ref().map(|view| view.read())));
        assert!(same(&operator_sites.map(|view| view.read()), &held.operator_sites.as_ref().map(|view| view.read())));
        assert!(same(&trait_modes, &held.trait_modes));
        assert!(Arc::ptr_eq(&host_streams, &held.host_streams));
        assert!(Arc::ptr_eq(&asks_viewer, &held.asks_viewer));
        assert!(same(&host_contracts, &held.host_contracts));
    }
}
