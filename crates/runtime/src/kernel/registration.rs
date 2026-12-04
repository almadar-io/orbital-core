//! Registering a program: schema, traits, listeners, stores, credentials, mounts, and the per-request fork.

use orbital_core_base::json_value::from_json_value;
use super::*;
use crate::render_store::Process;

impl RuntimeKernel {
    pub fn mount_traits<I, S>(&self, traits: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.turn_here().mount_traits(traits)
    }

    #[deprecated(note = "P-058 2b: name the turn (program_turn / host_turn(Some))")]
    pub fn seeded_past_lifecycle(&self, trait_name: &str) {
        self.turn_here().seeded_past_lifecycle(trait_name)
    }

    pub fn remount_traits<I, S>(&self, traits: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.turn_here().remount_traits(traits)
    }

    pub fn unmount_traits<I, S>(&self, traits: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.turn_here().unmount_traits(traits)
    }

    /// Create a kernel with a trigger callback for listener events.
    pub fn with_trigger_callback(mut self, callback: TriggerCallback) -> Self {
        self.listener_manager =
            Arc::new(ListenerManager::new(self.event_bus.clone()).with_trigger_callback(callback));
        self
    }

    /// The credentials every registered program declares (`secret` knobs its `http` auth, `credential-status` and `hash/scrypt` salt slots
    /// read), by registered schema name: the program half of the catalog the credential effects check names against.
    pub(super) fn program_credentials(
        &self,
    ) -> Result<Vec<orbital_core_base::secrets::ProgramCredential>, String> {
        let schemas = self.registry.schemas.read();
        let mut names: Vec<&String> = schemas.keys().collect();
        names.sort();
        let mut found: Vec<orbital_core_base::secrets::ProgramCredential> = Vec::new();
        let mut add = |credential: orbital_core_base::secrets::ProgramCredential| {
            if !found
                .iter()
                .any(|c| c.group == credential.group && c.env_var == credential.env_var)
            {
                found.push(credential);
            }
        };
        for name in names {
            let program = serde_json::to_value(schemas[name].as_ref())
                .map_err(|e| format!("schema `{name}`: {e}"))?;
            orbital_core_base::secrets::program_credentials(&program)
                .into_iter()
                .for_each(&mut add);
        }
        self.grants.managed_credentials
            .read()
            .iter()
            .cloned()
            .for_each(add);
        Ok(found)
    }

    /// Name the program whose credentials this kernel's credential effects manage beside its own (an integrations
    /// console serving the app a host shows): its declared credentials join the catalog, replacing the last one named.
    pub fn set_managed_program(&self, program: &serde_json::Value) {
        *self.grants.managed_credentials.write() =
            orbital_core_base::secrets::program_credentials(program);
    }

    /// The program registered under `name`, as the kernel holds it.
    pub fn registered_schema(&self, name: &str) -> Option<Arc<OrbitalSchema>> {
        self.registry.schemas.read().get(name).cloned()
    }

    /// Every registered program, the lazy ones loaded so far included.
    pub fn registered_programs(&self) -> Vec<Arc<OrbitalSchema>> {
        let schemas = self.registry.schemas.read();
        let mut names: Vec<&String> = schemas.keys().collect();
        names.sort();
        names.into_iter().map(|name| schemas[name].clone()).collect()
    }

    /// The `egress` origins every registered program declares, unioned: what a host's transport may reach.
    pub fn egress(&self) -> Vec<String> {
        self.grants.egress.read().clone()
    }

    /// Every `os/` grant any registered program or orbital declares, unioned: for reports, never to answer an ask.
    pub fn os_grants(&self) -> OsGrants {
        self.grants.os_grants.read().declared()
    }

    /// The grants that answer an ask from `orbital`: its own effective set, or the app level when none is named.
    pub(super) fn os_grants_of(&self, orbital: Option<&str>) -> OsGrants {
        self.grants.os_grants.read().for_orbital(orbital).clone()
    }

    /// The `os/` grants held per orbital: what a host builds its `OsHost` from, answering each ask with its orbital's set.
    pub fn os_grant_table(&self) -> OsGrantTable {
        OsGrantTable::clone(&self.grants.os_grants.read())
    }

    /// Register a schema with the kernel.
    pub fn register_schema(&self, schema: OrbitalSchema) -> Result<(), KernelError> {
        self.register_schema_from(schema, "")
    }

    /// Register `schema` in place of the registered program of the same name, as the host asks: every call still open
    /// ends named as re-registered. [`Self::register_schema`] refuses a name already taken.
    pub fn reregister_schema(&self, schema: OrbitalSchema) -> Result<(), KernelError> {
        self.register_program(schema, "", true)
    }

    /// [`Self::register_schema`] for a program read from `file` (relative to the booted `.orb`, empty for the booted one): its
    /// lazy orbitals sit beside it.
    pub(super) fn register_schema_from(&self, schema: OrbitalSchema, file: &str) -> Result<(), KernelError> {
        self.register_program(schema, file, false)
    }

    fn register_program(&self, schema: OrbitalSchema, file: &str, replace: bool) -> Result<(), KernelError> {
        let orbitals: Vec<String> = schema.orbitals.iter().map(|orbital| orbital.name.clone()).collect();
        let schema_name = schema.name.clone();
        self.register_schema_body(schema, file, replace)?;
        // A store driver registered again answers none of the calls its earlier definition had open (EXEC-STORE-4).
        self.store_calls.end_driven_by(&orbitals);
        if file.is_empty() {
            self.end_open_calls_re_registered(&schema_name);
            self.reload_tick_clock();
        }
        Ok(())
    }

    /// The program `name` was registered again: every call still open, of every kind, ends naming that (owner 2026-12-01).
    fn end_open_calls_re_registered(&self, name: &str) {
        let down = super::call::Down::ReRegistered(format!("the program {name} was registered again before the call was answered"));
        self.store_calls.end_all();
        self.end_all_reply_waits(&down);
        self.end_owner_and_viewer_calls(&down);
    }

    fn register_schema_body(&self, mut schema: OrbitalSchema, file: &str, replace: bool) -> Result<(), KernelError> {
        if schema.resolved.is_none() && schema.type_contract_version.is_none() {
            return Err(KernelError::UnresolvedProgram { program: schema.name });
        }
        if !replace && self.registry.schemas.read().contains_key(&schema.name) {
            if file.is_empty() {
                return Err(KernelError::DuplicateProgram { program: schema.name });
            }
            let orbital = schema.orbitals.first().map(|o| o.name.clone()).unwrap_or_default();
            return Err(KernelError::LazyLoad {
                reason: format!("{file} is named {name}, the name of a program already registered; a lazy file takes its orbital's name, so it would replace that program", name = schema.name),
                orbital,
            });
        }
        self.check_at_load(&schema)?;
        self.registry.row_shapes.write().clear();
        schema.bind_unlinked_traits_to_host_entity();
        if let Some(kernel) = &schema.dispatch_kernel {
            *self.settings.dispatch_kernel.write() = Some(kernel.clone());
        }
        if let Some(declared) = &schema.egress {
            let mut egress = self.grants.egress.write();
            for origin in declared {
                if !egress.contains(origin) {
                    egress.push(origin.clone());
                }
            }
        }
        Arc::make_mut(&mut *self.grants.os_grants.write()).register(&schema);
        self.install_messages(&schema);
        self.note_kernel_grants(&schema);
        self.register_placement(&schema);
        let schema_name = schema.name.clone();
        info!(schema = %schema_name, "Registering schema");
        self.presentation.theme_presets
            .write()
            .merge(ThemePresets::from_definitions(
                schema.theme_definitions.iter().flatten(),
            ));
        if let Some(sites) = schema.metadata.as_ref().and_then(|m| m.operator_sites.as_ref()) {
            orbital_core_base::runs_on::install_operator_sites(sites).map_err(KernelError::Internal)?;
        }
        if let Some(listens) = schema.metadata.as_ref().and_then(|m| m.server_listens.as_ref()) {
            Arc::make_mut(&mut *self.registry.server_listens.write()).extend(listens.iter().cloned());
        }
        match schema.metadata.as_ref().and_then(|m| m.protocols.clone()) {
            Some(rows) => orbital_core_base::protocols::install_program_protocols(rows).map_err(KernelError::Internal)?,
            None => {
                if let Err(e) = orbital_core_base::protocols::table() {
                    return Err(KernelError::Internal(format!(
                        "schema '{}': {}: {e}; the program carries no `_metadata.protocols`; compile it as a client program",
                        schema.name,
                        e.code()
                    )));
                }
            }
        }
        match schema.metadata.as_ref().and_then(|m| m.dispatch_facts.clone()) {
            Some(facts) => orbital_core_base::language::registry::install_dispatch_facts(facts).map_err(KernelError::Internal)?,
            None if orbital_core_base::language::registry::dispatch_facts().is_none() => {
                return Err(KernelError::Internal(format!(
                    "schema '{schema_name}': no operator table is installed and the program carries no `_metadata.dispatchFacts`; compile it as a client program"
                )));
            }
            None => {}
        }

        // Populate the entity access table from every declared entity's four
        // directives (additive across registrations — a later schema never
        // clobbers an earlier one's policies for an entity it doesn't itself
        // redeclare).
        {
            let mut table_held = self.registry.entity_policies.write();
            let table = Arc::make_mut(&mut *table_held);

            for orbital in &schema.orbitals {
                for entity_ref in std::iter::once(&orbital.entity)
                    .chain(orbital.auxiliary_entities.iter().flatten())
                {
                    if let EntityRef::Inline(def) = entity_ref {
                        table.insert(
                            def.name.clone(),
                            EntityAccessPolicies {
                                read: def.read_policy.as_ref().map(sexpr_to_value),
                                create: def.create_policy.as_ref().map(sexpr_to_value),
                                update: def.update_policy.as_ref().map(sexpr_to_value),
                                delete: def.delete_policy.as_ref().map(sexpr_to_value),
                                collection: def.collection.clone(),
                                inherited: false,
                                required_create_fields:
                                    crate::entity_access::required_create_field_names(def),
                                required_fields: def
                                    .fields
                                    .iter()
                                    .filter(|f| f.required == Some(true) || f.default.is_some())
                                    .filter_map(|f| f.name.clone())
                                    .collect(),
                                intrinsic_fields: crate::entity_access::intrinsic_field_names(def),
                                derived_fields: crate::entity_access::derived_field_exprs(def),
                                field_updates: crate::entity_access::field_update_rules(def),
                                create_server: def.access_waivers.as_ref().and_then(|w| w.create_server.clone()),
                                read_server: def.access_waivers.as_ref().and_then(|w| w.read_server.clone()),
                                declared_defaults: def
                                    .fields
                                    .iter()
                                    .filter(|f| f.intrinsic != Some(true) && f.derived.is_none())
                                    .filter_map(|f| Some((f.name.clone()?, super::field_default(f)?)))
                                    .collect(),
                                declares_created_at: def.fields.iter().any(|f| f.name.as_deref() == Some("createdAt")),
                                stamps: crate::entity_access::declared_stamps(def),
                                now_defaults: crate::entity_access::now_defaults(def),
                                create_anyone: def.access_waivers.as_ref().is_some_and(|w| w.create_anyone),
                                update_anyone: def.access_waivers.as_ref().is_some_and(|w| w.update_anyone),
                                delete_anyone: def.access_waivers.as_ref().is_some_and(|w| w.delete_anyone),
                                persistent: def.persistence == Some(orbital_core_base::schema::Persistence::Persistent),
                                read_waived: def.access_waivers.as_ref().is_some_and(|w| w.read.is_some()),
                                create_waived: def.access_waivers.as_ref().is_some_and(|w| w.create.is_some()),
                                update_waived: def.access_waivers.as_ref().is_some_and(|w| w.update.is_some()),
                                delete_waived: def.access_waivers.as_ref().is_some_and(|w| w.delete.is_some()),
                            },
                        );
                    }
                }
            }

            // Access is a property of the DATA, so a collection's declared
            // policy governs every entity bound to it. Re-run over the whole
            // accumulated table, not just this schema: an organism's entity and
            // the std-atom entity that shadows it on the same collection arrive
            // in different registrations
            // (`R-SHADOW-ENTITY-SHARES-COLLECTION-DIRECTIVES-DONT-APPLY`).
            crate::entity_access::resolve_collection_inheritance(table);
        }

        // Additive across registrations, same inline-only contract as the access
        // table above. A SEPARATE lock/loop (never nested inside the
        // `entity_policies` write guard above) so `entity_policies` and
        // `entity_definitions` stay two independent leaf locks, not a new
        // nested pair to add to the documented order.
        {
            let mut defs_held = self.registry.entity_definitions.write();
            let defs = Arc::make_mut(&mut *defs_held);
            for orbital in &schema.orbitals {
                for entity_ref in std::iter::once(&orbital.entity)
                    .chain(orbital.auxiliary_entities.iter().flatten())
                {
                    if let EntityRef::Inline(def) = entity_ref {
                        defs.insert(def.name.clone(), Arc::new(def.clone()));
                    }
                }
            }
        }
        self.records.mark_all_frames();
        {
            let defs = self.registry.entity_definitions.read();
            let mut defaults_held = self.registry.entity_defaults.write();
            let defaults = Arc::make_mut(&mut *defaults_held);
            for orbital in &schema.orbitals {
                for entity_ref in std::iter::once(&orbital.entity)
                    .chain(orbital.auxiliary_entities.iter().flatten())
                {
                    if let EntityRef::Inline(def) = entity_ref {
                        if let Some(registered) = defs.get(&def.name) {
                            defaults.insert(
                                def.name.clone(),
                                SharedEntity::from_value(declared_defaults(registered)),
                            );
                        }
                    }
                }
            }
        }

        let boot_lazy = self.register_lazy_stubs(&schema, file)?;
        self.register_stub_listeners(&schema.name, None)?;
        for orbital in &schema.orbitals {
            let mut registered = Vec::new();
            for trait_ref in &orbital.traits {
                if let Some(trait_def) = self.resolve_trait_definition(trait_ref, &schema) {
                    let scan = self.register_trait(Arc::clone(&trait_def))?;
                    if !self.lazy.holds_listeners_of(&trait_def.name) {
                        self.register_trait_listeners(&trait_def, &orbital.name)?;
                    }
                    registered.push((trait_def, scan));
                }
            }
            self.capture_children
                .write()
                .extend(super::callsite_capture::capture_children_scanned(
                    &registered.iter().map(|(def, scan)| (def.name.as_str(), scan)).collect::<Vec<_>>(),
                ));
            self.register_stub_listeners(&schema.name, Some(&orbital.name))?;
        }
        self.require_stub_listeners_placed(&schema.name)?;
        self.bind_program_rows(&schema);
        let nav_items = app_nav_items(&schema);
        self.resolve_lazy_stubs(&schema);

        {
            let mut schemas_held = self.registry.schemas.write();
            let schemas = Arc::make_mut(&mut *schemas_held);
            schemas.insert(schema_name.clone(), Arc::new(schema));
            let mut homes = HashMap::new();
            let mut endpoint_traits = HashSet::new();
            for (name, schema) in schemas.iter() {
                for (index, orbital) in schema.orbitals.iter().enumerate() {
                    let endpoint_only = orbital_core_base::runs_on::orbital_serves_only_protocol_pages(orbital);
                    for trait_ref in &orbital.traits {
                        if let Some(trait_name) = trait_ref.trait_name() {
                            homes
                                .entry(trait_name.to_string())
                                .or_insert_with(|| (name.clone(), index));
                            if endpoint_only {
                                endpoint_traits.insert(trait_name.to_string());
                            }
                        }
                    }
                }
            }
            *self.registry.trait_homes.write() = Arc::new(homes);
            *self.registry.endpoint_traits.write() = Arc::new(endpoint_traits);
        }
        let boot_traits = self.boot_only_traits();
        *self.registry.boot_traits.write() = Arc::new(boot_traits);
        let server_endpoint_traits = self.server_endpoint_only_traits();
        *self.registry.server_endpoint_traits.write() = Arc::new(server_endpoint_traits);
        {
            let mut nav = self.presentation.nav_pages.write();
            *nav = merge_nav_items(&nav, nav_items);
        }

        // Additive rebuild over the FULL accumulated trait set, not just this
        // schema's — an embed spanning two registrations must still resolve
        // (mirrors the entity-policy table's additive re-run above).
        {
            let refs = self.registry.embedded_trait_refs.read();
            *self.registry.embed_index.write() = Arc::new(EmbedIndex::build_with(&self.registry.trait_definitions.read(), |def| {
                match refs.get(&def.name) {
                    Some(kept) => std::borrow::Cow::Owned(kept.to_vec()),
                    None => std::borrow::Cow::Owned(super::callsite_capture::embedded_trait_refs(def)),
                }
            }));
        }

        info!(schema = %schema_name, "Schema registered successfully");
        boot_lazy
            .iter()
            .try_for_each(|orbital| self.ensure_orbital_loaded(orbital))?;
        Ok(())
    }

    /// Resolve a trait reference to its definition.
    pub(super) fn resolve_trait_definition(
        &self,
        trait_ref: &TraitReference,
        schema: &OrbitalSchema,
    ) -> Option<Arc<TraitDefinition>> {
        match trait_ref {
            TraitReference::Inline(def) => Some(Arc::clone(def)),
            TraitReference::Reference {
                reference, name, ..
            } => {
                let lookup_name = reference.as_ref().or(name.as_ref())?;
                for orbital in &schema.orbitals {
                    for other_trait_ref in &orbital.traits {
                        if let TraitReference::Inline(trait_def) = other_trait_ref {
                            if &trait_def.name == lookup_name {
                                return Some(Arc::clone(trait_def));
                            }
                        }
                    }
                }
                None
            }
        }
    }

    /// Register a trait definition with the state manager.
    /// What a program asks of the session's row store: one table per `persistent:` collection (every entity bound
    /// to it reads and writes the same rows, as `MockPersistenceAdapter` and the TS shell do), the `[runtime]`
    /// entities held in the kernel, and each inline entity's declared instances seeded.
    /// The driver orbital's declared `queryCapabilities`/`writeCapabilities` config (EXEC-STORE-4) are what its
    /// bound entity's push-down honours, the same declaration a host store makes.
    pub(super) fn declare_store_capabilities(&self, schema: &OrbitalSchema, entity_type: &str, driver: &str) {
        let Some(orbital) = schema.orbitals.iter().find(|o| o.name == driver) else {
            return;
        };
        // A driver declares its capabilities on the driver orbital or on the trait that answers the row verbs.
        let traits: Vec<Arc<TraitDefinition>> =
            orbital.traits.iter().filter_map(|t| self.resolve_trait_definition(t, schema)).collect();
        let configs: Vec<_> = orbital
            .config
            .iter()
            .chain(traits.iter().filter_map(|def| def.config.as_ref()))
            .collect();
        tracing::debug!(
            target: orbital_core_base::logging::ns::RUNTIME_FETCH,
            driver,
            entity = entity_type,
            traits = orbital.traits.len(),
            resolved = traits.len(),
            declares = configs.iter().any(|c| c.contains_key("queryCapabilities")),
            "kernel: store driver capabilities"
        );
        let declared = |key: &str| {
            configs
                .iter()
                .find_map(|config| config.get(key))
                .and_then(|field| field.default.as_ref())
                .map(|value| serde_json::to_value(sexpr_to_value(value)).map_err(|e| e.to_string()))
        };
        if let Some(value) = declared("queryCapabilities") {
            match value.and_then(|v| {
                from_json_value::<QueryCapabilities>(&v).map_err(|e| e.to_string())
            }) {
                Ok(capabilities) => self.io.set_query_capabilities(entity_type, capabilities),
                Err(e) => {
                    tracing::error!(driver, entity = entity_type, error = %e, "kernel: store driver queryCapabilities malformed")
                }
            }
        }
        if let Some(value) = declared("writeCapabilities") {
            match value.and_then(|v| {
                from_json_value::<WriteCapabilities>(&v).map_err(|e| e.to_string())
            }) {
                Ok(capabilities) => self.io.set_write_capabilities(entity_type, capabilities),
                Err(e) => {
                    tracing::error!(driver, entity = entity_type, error = %e, "kernel: store driver writeCapabilities malformed")
                }
            }
        }
    }

    pub(super) fn bind_program_rows(&self, schema: &OrbitalSchema) {
        let client = self.effect_executor.environment() == RuntimeEnvironment::Client;
        // Each store-kept entity of the program: its driver and declared collection, so a relation to it is a foreign key
        // only when the same driver keeps both ends (EXEC-STORE-6).
        let kept: HashMap<&str, (&str, Option<String>)> = schema
            .orbitals
            .iter()
            .flat_map(|orbital| std::iter::once(&orbital.entity).chain(orbital.auxiliary_entities.iter().flatten()))
            .filter_map(|entity_ref| match entity_ref {
                EntityRef::Inline(def) if def.persistence != Some(Persistence::Runtime) && !def.browser && !client => {
                    def.store.as_ref().or(schema.store.as_ref()).map(|driver| (def.name.as_str(), (driver.as_str(), def.collection.clone())))
                }
                _ => None,
            })
            .collect();
        for orbital in &schema.orbitals {
            for entity_ref in
                std::iter::once(&orbital.entity).chain(orbital.auxiliary_entities.iter().flatten())
            {
                if let EntityRef::Inline(def) = entity_ref {
                    if let Some(collection) = &def.collection {
                        self.entity_source.bind_collection(&def.name, collection);
                    }
                    if let Some(indexes) = def.indexes.as_deref().filter(|i| !i.is_empty()) {
                        self.entity_source.declare_indexes(&def.name, indexes);
                    }
                    if def.persistence == Some(Persistence::Runtime) {
                        self.io.claim_runtime(&def.name);
                    }
                    // A client kernel never runs a store driver: its rows are the copy the server sent (EXEC-STORE-4).
                    if def.persistence != Some(Persistence::Runtime) && !def.browser && !client {
                        if let Some(driver) = def.store.as_ref().or(schema.store.as_ref()) {
                            self.io.bind_store(&def.name, driver);
                            self.declare_store_capabilities(schema, &def.name, driver);
                            let capabilities = self.io.query_capabilities_of(&def.name);
                            let wants = capabilities
                                .as_ref()
                                .and_then(|c| c.indexes)
                                .is_some_and(|realization| realization.wants_paths());
                            let indexes = def.indexes.as_deref().filter(|_| wants).unwrap_or_default();
                            let schema_flag = capabilities.as_ref().and_then(|c| c.schema);
                            let fields = if capabilities.is_some_and(|c| c.schema == Some(true)) {
                                let same_store = |target: &str| kept.get(target).filter(|(other, _)| *other == driver.as_str()).map(|(_, collection)| collection.clone());
                                crate::store_driver::stored_columns(def, &same_store)
                            } else {
                                Vec::new()
                            };
                            tracing::debug!(target: orbital_core_base::logging::ns::RUNTIME_FETCH, entity = %def.name, driver, schema = ?schema_flag, indexes = indexes.len(), fields = fields.len(), "kernel: store ensure");
                            if !indexes.is_empty() || !fields.is_empty() {
                                if let Some(ensure) = self.io.store_ensure(&def.name, indexes.to_vec(), fields) {
                                    self.store_seeds.lock().push_back(ensure);
                                }
                            }
                        }
                    }
                }
            }
        }
        for orbital in &schema.orbitals {
            if let EntityRef::Inline(entity_def) = &orbital.entity {
                if let Some(instances) = &entity_def.instances {
                    let rows = crate::instances::instance_rows(
                        &entity_def.name,
                        &entity_def.fields,
                        instances,
                        self.clock_now(),
                    );
                    if let Some(seed) = self.io.store_seed(&entity_def.name, rows.clone()) {
                        self.store_seeds.lock().push_back(seed);
                        continue;
                    }
                    for entity in rows {
                        let _ = self.entity_source.create(&entity_def.name, &entity);
                    }
                }
            }
        }
    }

    /// A fresh control program with this app's entity metadata, and only the control program's executable routes and grants.
    pub fn program_context(
        &self,
        entity_source: Arc<dyn EntitySource>,
        config: KernelConfig,
        schema: OrbitalSchema,
    ) -> Result<Self, KernelError> {
        let existing = self.registry.schemas.read().clone();
        let definitions = self.registry.entity_definitions.read().clone();
        let traits = self.registry.trait_definitions.read();
        let collision = |kind: &str, name: &str| {
            KernelError::Internal(format!("program context {kind} collision: `{name}`"))
        };
        if existing.contains_key(&schema.name) {
            return Err(collision("schema", &schema.name));
        }
        for orbital in &schema.orbitals {
            if existing
                .values()
                .any(|program| program.orbitals.iter().any(|o| o.name == orbital.name))
            {
                return Err(collision("orbital", &orbital.name));
            }
            for trait_name in orbital.traits.iter().filter_map(|t| t.trait_name()) {
                if traits.contains_key(trait_name) {
                    return Err(collision("trait", trait_name));
                }
            }
            for entity in
                std::iter::once(&orbital.entity).chain(orbital.auxiliary_entities.iter().flatten())
            {
                if let EntityRef::Inline(def) = entity {
                    if definitions.contains_key(&def.name) {
                        return Err(collision("entity", &def.name));
                    }
                    if let Some(collection) = &def.collection {
                        if definitions
                            .values()
                            .any(|old| old.collection.as_ref() == Some(collection))
                        {
                            return Err(collision("collection", collection));
                        }
                    }
                }
            }
        }
        drop(traits);
        let child = Self::new(config.environment, entity_source, config);
        *child.registry.entity_policies.write() = self.registry.entity_policies.read().clone();
        *child.registry.entity_definitions.write() = definitions;
        *child.registry.entity_defaults.write() = self.registry.entity_defaults.read().clone();
        child.register_schema(schema)?;
        Ok(child)
    }

    /// A kernel holding this one's registered program and none of its session: every trait at its initial state,
    /// no frames, rows, deliveries or renders, and the program's declared instances seeded again. A stateless host
    /// registers a program once and serves each request a fork (EXEC-DIST-5). The fork shares the TLS socket table: a
    /// socket is the host's, so a parked operation of a request completes on whichever handle the host holds.
    pub fn fork_session(
        &self,
        entity_source: Arc<dyn EntitySource>,
        config: KernelConfig,
    ) -> Result<RuntimeKernel, KernelError> {
        #[cfg_attr(not(feature = "wire-drivers"), allow(unused_mut))]
        let mut fork = RuntimeKernel::new(config.environment, entity_source, config);
        #[cfg(feature = "wire-drivers")]
        {
            fork.tls = self.tls.clone();
        }
        fork.view_records.keep_none();
        fork.settings.host_fans_out.store(
            self.settings.host_fans_out.load(std::sync::atomic::Ordering::SeqCst),
            std::sync::atomic::Ordering::SeqCst,
        );
        fork.settings.record_entity_after.store(
            self.settings.record_entity_after
                .load(std::sync::atomic::Ordering::SeqCst),
            std::sync::atomic::Ordering::SeqCst,
        );
        fork.settings.hop_effects.store(
            self.settings.hop_effects.load(std::sync::atomic::Ordering::SeqCst),
            std::sync::atomic::Ordering::SeqCst,
        );
        *fork.registry.schemas.write() = self.registry.schemas.read().clone();
        *fork.registry.trait_homes.write() = self.registry.trait_homes.read().clone();
        *fork.registry.endpoint_traits.write() = self.registry.endpoint_traits.read().clone();
        *fork.registry.boot_traits.write() = self.registry.boot_traits.read().clone();
        *fork.registry.server_endpoint_traits.write() = self.registry.server_endpoint_traits.read().clone();
        *fork.registry.trait_definitions.write() = self.registry.trait_definitions.read().clone();
        *fork.registry.embedded_trait_refs.write() = self.registry.embedded_trait_refs.read().clone();
        *fork.registry.sealed_emit_fields.write() = self.registry.sealed_emit_fields.read().clone();
        *fork.registry.server_listens.write() = self.registry.server_listens.read().clone();
        *fork.registry.entity_policies.write() = self.registry.entity_policies.read().clone();
        *fork.registry.embed_index.write() = self.registry.embed_index.read().clone();
        *fork.registry.entity_definitions.write() = self.registry.entity_definitions.read().clone();
        *fork.registry.entity_defaults.write() = self.registry.entity_defaults.read().clone();
        *fork.grants.egress.write() = self.grants.egress.read().clone();
        *fork.grants.os_grants.write() = self.grants.os_grants.read().clone();
        fork.copy_kernel_grants(self);
        fork.presentation.theme_presets = Arc::clone(&self.presentation.theme_presets);
        *fork.presentation.nav_pages.write() = self.presentation.nav_pages.read().clone();
        *fork.capture_children.write() = self.capture_children.read().clone();
        *fork.i18n.write() = self.i18n.read().clone();
        *fork.mount_ledger.write() = self.mount_ledger.read().clone();
        *fork.grants.managed_credentials.write() = self.grants.managed_credentials.read().clone();
        fork.records.copy_identities_from(&self.records);
        fork.deliveries
            .write()
            .copy_placement(&self.deliveries.read());
        let share_listeners = !fork.listener_manager.has_trigger_callback();
        if share_listeners {
            fork.listener_manager.share_from(&self.listener_manager);
        }
        let schemas = self.registry.schemas.read();
        let mut names: Vec<&String> = schemas.keys().collect();
        names.sort();
        let mut seen = std::collections::HashSet::new();
        for orbital in names.iter().flat_map(|name| schemas[*name].orbitals.iter()) {
            for trait_name in orbital.traits.iter().filter_map(|t| t.trait_name()) {
                let Some(def) = self.registry.trait_definitions.read().get(trait_name).cloned() else {
                    continue;
                };
                if !seen.insert(trait_name.to_string()) {
                    continue;
                }
                if !share_listeners {
                    fork.register_trait_listeners(&def, &orbital.name)?;
                }
            }
        }
        let homes = self.registry.trait_homes.read();
        let mut rest: Vec<(String, Arc<TraitDefinition>)> = self
            .registry.trait_definitions
            .read()
            .iter()
            .filter(|(name, _)| !seen.contains(name.as_str()))
            .map(|(name, def)| (name.clone(), def.clone()))
            .collect();
        rest.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, def) in rest {
            let orbital = homes
                .get(&name)
                .and_then(|(schema, index)| schemas.get(schema)?.orbitals.get(*index))
                .map(|o| o.name.clone())
                .unwrap_or_default();
            if !share_listeners {
                fork.register_trait_listeners(&def, &orbital)?;
            }
        }
        for name in names {
            fork.bind_program_rows(&schemas[name]);
        }
        fork.inherit_lazy_stubs(self, share_listeners)?;
        fork.reload_tick_clock();
        Ok(fork)
    }

    /// One definition per trait, held by the registry alone.
    pub(super) fn register_trait(&self, trait_def: Arc<TraitDefinition>) -> Result<super::callsite_capture::TraitScan, KernelError> {
        debug!(trait_name = %trait_def.name, "Registering trait");
        self.register_sealed_emit_fields(&trait_def);
        let scan = super::callsite_capture::scan(&trait_def);
        Arc::make_mut(&mut *self.registry.embedded_trait_refs.write()).insert(trait_def.name.clone(), Arc::new(scan.refs.clone()));
        Arc::make_mut(&mut *self.registry.trait_definitions.write()).insert(trait_def.name.clone(), trait_def);
        *self.registry.browser_reads.write() = None;
        self.registry.config_defaults.write().clear();
        Ok(scan)
    }

    /// Register listeners declared on a trait.
    pub(super) fn register_trait_listeners(
        &self,
        trait_def: &TraitDefinition,
        orbital: &str,
    ) -> Result<(), KernelError> {
        if let Some(listens) = &trait_def.listens {
            for listen in listens {
                self.listener_manager
                    .register(&trait_def.name, orbital, listen)
                    .map_err(KernelError::Internal)?;
            }
        }
        Ok(())
    }
}

impl crate::kernel::Turn<'_> {
    /// Traits entering the mount: routed deliveries to them wait for their own lifecycle event.
    pub fn mount_traits<I, S>(&self, traits: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let traits: Vec<String> = traits.into_iter().map(Into::into).collect();
        self.start_from_initial(&traits);
        let awaiting = self.awaiting_lifecycle(traits);
        self.with_session_mount(|mount| mount.awaiting.extend(awaiting));
    }

    /// `f` over the mount of the session this thread's dispatch runs in: the run's own session, entered on the thread
    /// that drives it, and the program session for a viewer-less one (EXEC-SEED-2).
    fn with_session_mount<R>(&self, f: impl FnOnce(&mut SessionMount) -> R) -> R {
        match self.session_key() {
            Some(session) => self.records.with_mount(&session, f),
            None => f(&mut SessionMount::default()),
        }
    }

    /// Whether a route mount's `$MOUNT` work is running for this turn's session: nothing is held then (EXEC-SEED-7).
    pub(super) fn mount_announcing(&self) -> bool {
        self.session_key().is_some_and(|session| self.records.read(&session, |record| record.mount.announcing > 0).unwrap_or(false))
    }

    pub(super) fn mount_holds(&self, item: &CascadeItem) -> bool {
        !self.mount_announcing()
            && !orbital_core_base::events::is_bus_excluded_event(&item.event)
            && self.session_key().is_some_and(|session| self.records.mount_awaits(&session, &item.trait_name))
    }

    /// Hold `item` for its trait's lifecycle event in this session's mount; answers it back when it is not held.
    pub(super) fn hold_for_mount(&self, item: CascadeItem) -> Option<CascadeItem> {
        if !self.mount_holds(&item) {
            return Some(item);
        }
        match self.session_key() {
            Some(session) => self.records.mount_hold(&session, item),
            None => Some(item),
        }
    }

    /// This session's client posted its mount (`_awaitingInit`): the held deliveries it releases.
    pub(super) fn sync_mount(&self, awaiting: HashSet<String>, lifecycle_targets: &[&str]) -> Vec<CascadeItem> {
        self.with_session_mount(|mount| mount.sync(awaiting, lifecycle_targets))
    }

    /// `trait_name`'s instance `row` just ran `event` in this session: when that is the mount's lifecycle step, its held
    /// deliveries. A keyed row's own `INIT` is the row's, never the trait's mount step.
    pub(super) fn release_mount_after(&self, trait_name: &str, row: &str, event: &str) -> Vec<CascadeItem> {
        if !orbital_core_base::events::is_bus_excluded_event(event) || self.is_keyed_row(trait_name, row) {
            return Vec::new();
        }
        if !self.mount_awaits(trait_name) {
            return Vec::new();
        }
        self.with_session_mount(|mount| mount.release_after(trait_name, event))
    }

    /// Whether `trait_name` awaits its lifecycle event in this session's mount.
    pub(super) fn mount_awaits(&self, trait_name: &str) -> bool {
        self.session_key().is_some_and(|session| self.records.mount_awaits(&session, trait_name))
    }

    /// The traits awaiting their lifecycle event in this session's mount.
    pub(super) fn mount_awaiting(&self) -> Vec<String> {
        self.session_key().map(|session| self.records.mount_awaiting(&session)).unwrap_or_default()
    }

    /// Whether this session's mount holds a delivery for `trait_name` on `row`.
    pub(super) fn mount_holds_row(&self, trait_name: &str, row: &str) -> bool {
        self.session_key().is_some_and(|session| self.records.mount_holds_row(&session, trait_name, row))
    }

    /// EXEC-SEED-8: every instance the current session holds of an entering trait is dropped, so it is made again at its
    /// initial state, with its own frames (what it wrote to its `@entity`; a `[shared]` entity's frame is not its own),
    /// its armed deadlines forgotten (EXEC-TICK-9), and its last paint is forgotten so the lifecycle arm's paint is never
    /// taken for a repeat.
    pub(super) fn start_from_initial(&self, traits: &[String]) {
        let session = self.session_key();
        if let Some(session) = &session {
            self.records.drop_instances_of_traits(session, traits);
        }
        self.with_frames_mut(|frames| frames.retain(|(key, _), _| !traits.contains(key)));
        if let Some(session) = &session {
            self.records.forget_deadlines_of(session, traits);
        }
        self.with_render_viewer(|viewer| self.renders.write().forget_traits(viewer, traits.iter().map(String::as_str)));
    }

    /// `f` for the process this thread's dispatch runs as: the renders it acts on are its own alone. A reserved session
    /// holds none, so `f` does not run for it.
    pub(super) fn with_render_viewer<R: Default>(&self, f: impl FnOnce(&Process) -> R) -> R {
        self.session_key().map(|process| f(&process)).unwrap_or_default()
    }

    /// `trait_name` is held in a state a step seeded (`program/step`'s `from`): it is past its lifecycle event, so a
    /// delivery to it is not held for one (EXEC-SEED-2).
    pub fn seeded_past_lifecycle(&self, trait_name: &str) {
        self.with_session_mount(|mount| mount.awaiting.remove(trait_name));
    }

    /// The traits among `traits` that handle a lifecycle event: only those have one to wait for (a mount seeds
    /// exactly them, `mounts_of`), so a trait with none is ready at once and hears its listens.
    fn awaiting_lifecycle<I, S>(&self, traits: I) -> Vec<String>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        traits
            .into_iter()
            .map(Into::into)
            .filter(|t: &String| self.lifecycle_event_of(t).is_some())
            .collect()
    }

    /// A new mount replacing the previous one (a page switch): nothing held for
    /// the old mount survives, and `traits` await their lifecycle event.
    pub fn remount_traits<I, S>(&self, traits: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let traits: Vec<String> = traits.into_iter().map(Into::into).collect();
        self.start_from_initial(&traits);
        let awaiting = self.awaiting_lifecycle(traits);
        self.with_session_mount(|mount| {
            mount.awaiting.clear();
            mount.held.clear();
            self.with_render_viewer(|viewer| self.renders.write().clear(viewer));
            mount.awaiting.extend(awaiting);
        });
    }

    /// Traits leaving the mount: nothing stays held for them.
    pub fn unmount_traits<I, S>(&self, traits: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.with_session_mount(|mount| {
            self.with_render_viewer(|viewer| {
                let mut renders = self.renders.write();
                for t in traits {
                    let t = t.into();
                    mount.awaiting.remove(&t);
                    mount.held.remove(&t);
                    renders.forget_traits(viewer, [t.as_str()]);
                }
            });
        });
    }

    /// `credential-list`'s raw reply with the credentials the registered programs declare and the installed services registry's catalog beside the store's rows; any
    /// other reply as it is.
    pub(super) fn with_declared(&self, op: orbital_core_base::credential_admin::CredentialAdminOp, reply: Value) -> Result<Value, String> {
        use orbital_core_base::credential_admin::CredentialAdminOp;
        let (CredentialAdminOp::List, Value::Object(mut fields)) = (op, reply.clone()) else {
            return Ok(reply);
        };
        let credentials = self.program_credentials()?;
        let mut names: Vec<String> = Vec::new();
        for credential in &credentials {
            if !names.contains(&credential.env_var) {
                names.push(credential.env_var.clone());
            }
        }
        let held = if names.is_empty() {
            crate::credential_admin::EnvTails::Held { tails: Vec::new() }
        } else {
            self.step_io().credential_env_tails(&names)?
        };
        let env = match held {
            crate::credential_admin::EnvTails::Held { tails } => tails
                .into_iter()
                .map(|tail| {
                    let mut row = ValueMap::from_iter([("name".into(), Value::String(tail.name.into()))]);
                    if let Some(last4) = tail.last4 {
                        row.insert("last4".into(), Value::String(last4.into()));
                    }
                    Value::object(row)
                })
                .collect::<Vec<_>>(),
            crate::credential_admin::EnvTails::Unsupported => Vec::new(),
        };
        fields.insert("env".into(), Value::array(env));
        let declared = credentials
            .into_iter()
            .map(|credential| {
                Value::object(ValueMap::from_iter([
                    ("group".into(), Value::String(credential.group.into())),
                    ("envVar".into(), Value::String(credential.env_var.into())),
                    ("description".into(), Value::String(credential.description.into())),
                ]))
            })
            .collect::<Vec<_>>();
        fields.insert("declared".into(), Value::array(declared));
        let services = orbital_core_base::language::registry::baked_service_catalog()
            .iter()
            .map(|service| {
                let credentials = service
                    .credentials
                    .iter()
                    .map(|credential| {
                        Value::object(ValueMap::from_iter([
                            ("envVar".into(), Value::String(credential.env_var.clone().into())),
                            ("required".into(), Value::Bool(credential.required)),
                            ("description".into(), Value::String(credential.description.clone().into())),
                        ]))
                    })
                    .collect::<Vec<_>>();
                let mut fields = ValueMap::from_iter([
                    ("name".into(), Value::String(service.name.clone().into())),
                    ("credentials".into(), Value::array(credentials)),
                ]);
                if let Some(backend) = &service.backend {
                    fields.insert("backend".into(), Value::String(backend.clone().into()));
                }
                Value::object(fields)
            })
            .collect::<Vec<_>>();
        fields.insert("services".into(), Value::array(services));
        Ok(Value::object(fields))
    }
}

impl RuntimeKernel {
    /// The kernel's policy for an `os/fetch`: the url must be text and its origin one the asking orbital's own program
    /// declares in `egress`. An ask no orbital makes is held to the union the deployment unit declares.
    /// `None` lets the host perform the fetch.
    pub(super) fn fetch_refusal(&self, op: orbital_core_base::os::OsOp, args: &[Value], orbital: Option<&str>) -> Option<orbital_core_base::os::OsError> {
        self.egress_refusal(op.name(), args.get(1), orbital)
    }

    /// The one egress policy of a call that leaves for a url (`os/fetch`, `browser/beacon`): the url is text and its origin
    /// one the asking orbital's program declares in `egress`, else the union the deployment unit declares.
    pub(super) fn egress_refusal(&self, op: &str, url: Option<&Value>, orbital: Option<&str>) -> Option<orbital_core_base::os::OsError> {
        let Some(Value::String(url)) = url else {
            return Some(orbital_core_base::os::OsError::new(orbital_core_base::os::OsErrorKind::Invalid, format!("{op}: the url must be text")));
        };
        let own = orbital.and_then(|name| {
            let schemas = self.registry.schemas.read();
            schemas.values().find(|program| program.orbitals.iter().any(|o| o.name == name)).cloned()
        });
        let allowed = match own {
            Some(program) => orbital_core_base::http_wire::origin_allowed(url, program.egress.as_deref().unwrap_or(&[])),
            None => orbital_core_base::http_wire::origin_allowed(url, &self.grants.egress.read()),
        };
        if allowed {
            return None;
        }
        Some(orbital_core_base::os::OsError::new(orbital_core_base::os::OsErrorKind::Denied, format!("{op}: {url} is not an origin the program declares in egress")))
    }
}

#[cfg(all(test, feature = "std", not(target_arch = "wasm32")))]
mod re_registration_tests {
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use crate::kernel::call::Down;
    use crate::kernel::RuntimeKernel;
    use crate::resumable::GuestReply;
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_base::json_value::from_json_value;
    use orbital_core_base::value::Value;
    use serde_json::json;
    use std::sync::Arc;

    fn program() -> orbital_core_base::schema::types::OrbitalSchema {
        from_json_value(&json!({ "name": "app", "typeContractVersion": 1, "orbitals": [{
            "name": "Things",
            "entity": { "name": "Thing", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [] }] }))
        .unwrap()
    }

    /// EXEC-CONC-9a: a call open when the program is registered again ends at once, named as re-registered.
    #[test]
    fn a_call_open_when_the_program_is_registered_again_ends_named_re_registered() {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, Default::default());
        kernel.register_schema(program()).unwrap();
        let wait = kernel.await_reply(&GuestReply { events: vec!["DONE".into()], field: "id".into(), value: Value::string("1"), timeout_ms: 60_000 });
        kernel.reregister_schema(program()).unwrap();
        let down = wait.wait(std::time::Duration::from_secs(5)).expect_err("the wait ended");
        assert!(matches!(down, Down::ReRegistered(_)), "ended as {down:?}");
        assert!(down.contains("registered again"), "{down}");
    }
}
