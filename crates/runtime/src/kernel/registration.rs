//! Registering a program: schema, traits, listeners, stores, credentials, mounts, and the per-request fork.

use orbital_core_base::json_value::from_json_value;
use orbital_core_eval::evaluator::islands::TypingFacts;
use super::*;
use super::program_snapshot::ProgramSnapshot;
use crate::render_store::Process;

/// What a published registration hands on: the programs it registered, whose rows bind to this kernel's store, and the
/// lazy programs it loaded, which the host hears of.
#[derive(Default)]
pub(super) struct Landed {
    pub(super) schemas: Vec<String>,
    pub(super) lazy: Vec<super::lazy::LazyLoaded>,
}

impl RuntimeKernel {
    /// The credentials every registered program declares (`secret` knobs its `http` auth, `credential-status` and `hash/scrypt` salt slots
    /// read), by registered schema name: the program half of the catalog the credential effects check names against.
    pub(super) fn program_credentials(&self) -> Vec<orbital_core_base::secrets::ProgramCredential> {
        let schemas = self.program().schemas.clone();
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
            orbital_core_base::secrets::schema_credentials(schemas[name].as_ref())
                .into_iter()
                .for_each(&mut add);
        }
        self.grants.managed_credentials
            .read()
            .iter()
            .cloned()
            .for_each(add);
        found
    }

    /// Name the program whose credentials this kernel's credential effects manage beside its own (an integrations
    /// console serving the app a host shows): its declared credentials join the catalog, replacing the last one named.
    pub fn set_managed_program(&self, program: &serde_json::Value) {
        *self.grants.managed_credentials.write() =
            orbital_core_base::secrets::program_credentials(program);
    }

    /// The program registered under `name`, as the kernel holds it.
    pub fn registered_schema(&self, name: &str) -> Option<Arc<OrbitalSchema>> {
        self.program().schemas.get(name).cloned()
    }

    /// Every registered program, the lazy ones loaded so far included.
    pub fn registered_programs(&self) -> Vec<Arc<OrbitalSchema>> {
        let schemas = self.program().schemas.clone();
        let mut names: Vec<&String> = schemas.keys().collect();
        names.sort();
        names.into_iter().map(|name| schemas[name].clone()).collect()
    }

    /// The `egress` origins every registered program declares, unioned: what a host's transport may reach for a
    /// request no program wrote. A program's own ask is never held to it.
    pub fn egress(&self) -> Vec<String> {
        self.program().egress.to_vec()
    }

    /// Every `os/` grant any registered program or orbital declares, unioned: for reports, never to answer an ask.
    pub fn os_grants(&self) -> OsGrants {
        self.program().os_grants.declared()
    }

    /// The grants that answer an ask from `orbital`: its own effective set, or the app level when none is named.
    pub(super) fn os_grants_of(&self, orbital: Option<&str>) -> OsGrants {
        self.program().os_grants.for_orbital(orbital).clone()
    }

    /// The `os/` grants held per orbital: what a host builds its `OsHost` from, answering each ask with its orbital's set.
    pub fn os_grant_table(&self) -> OsGrantTable {
        OsGrantTable::clone(&self.program().os_grants)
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
        // A kernel a host runs resolves `env` config values from its anchors; one only read for facts keeps them.
        #[cfg(feature = "std")]
        let schema = {
            let mut schema = schema;
            if self.anchors_placed() {
                orbital_core_eval::link::link(&mut schema).map_err(KernelError::LinkFailed)?;
                orbital_core_base::os_grants::resolve_config_env(&mut schema, &self.os_anchors().env).map_err(KernelError::ConfigEnv)?;
            }
            schema
        };
        let orbitals: Vec<String> = schema.orbitals.iter().map(|orbital| orbital.name.clone()).collect();
        let schema_name = schema.name.clone();
        self.build_program(|next, loaded| self.register_schema_body(next, schema, file, replace, loaded).map(|()| true))?;
        // A store driver registered again answers none of the calls its earlier definition had open (EXEC-STORE-4).
        let (answer, answered) = super::scheduler::host_wait::OwnersAnswer::pair();
        self.drivers_registered_again(&orbitals, &answer);
        if file.is_empty() {
            self.end_open_calls_re_registered(&schema_name, &answer);
        }
        drop(answer);
        self.wait_for_owners(&answered)
    }

    /// The program `name` was registered again: every call still open, of every kind, ends naming that (owner 2026-12-01).
    fn end_open_calls_re_registered(&self, name: &str, answer: &Arc<super::scheduler::host_wait::OwnersAnswer>) {
        let down = super::call::Down::ReRegistered(format!("the program {name} was registered again before the call was answered"));
        self.end_every_store_call(answer);
        self.end_all_reply_waits(&down);
        self.end_owner_and_viewer_calls(&down);
    }

    /// Build the next registered program with `build` and publish it whole when `build` answers that it changed it; a
    /// refused build publishes nothing (P-058 W15). Registrations of the program are made one at a time. The lazy
    /// programs the build loaded are handed to the host once the program holding them is published.
    pub(super) fn build_program(
        &self,
        build: impl FnOnce(&mut ProgramSnapshot, &mut Landed) -> Result<bool, KernelError>,
    ) -> Result<(), KernelError> {
        let (landed, owed) = {
            let _registering = self.registry.registering.lock();
            let mut next = self.program().next();
            let mut landed = Landed::default();
            if !build(&mut next, &mut landed)? {
                return Ok(());
            }
            // A lazy part's judgements are in their owners' mailboxes before any turn can see the part.
            let owed = (!landed.lazy.is_empty()).then(super::scheduler::host_wait::OwnersAnswer::pair);
            self.publish_after(next, |program| {
                if let Some((answer, _)) = &owed {
                    self.refuse_held_frames_that_misfit(program, &landed.lazy, answer);
                }
            });
            (landed, owed)
        };
        let registered = self.program();
        let mut pending: HashMap<*const TraitDefinition, Arc<orbital_core_eval::evaluator::literal_list::PendingTraitTypes>> = HashMap::new();
        let facts: Vec<Arc<TypingFacts>> = landed.schemas.iter().map(|_| Arc::default()).collect();
        for (name, facts) in landed.schemas.iter().zip(&facts) {
            if let Some(schema) = registered.schemas.get(name) {
                self.mark_trait_callbacks_pending(schema, facts, &mut pending);
                self.bind_program_rows(schema);
            }
        }
        if orbital_core_eval::evaluator::islands::compiler_installed() {
            let mut runs: HashMap<*const TraitDefinition, Arc<orbital_core_eval::evaluator::islands::TraitFirstRun>> = HashMap::new();
            let mut held = self.first_runs.lock();
            for (name, facts) in landed.schemas.iter().zip(&facts) {
                if let Some(schema) = registered.schemas.get(name) {
                    Self::mark_trait_first_runs(schema, facts, &mut runs, &mut held);
                }
            }
            self.first_runs_left.store(held.len(), std::sync::atomic::Ordering::Relaxed);
        }
        self.records.mark_all_frames();
        self.reload_tick_clock();
        self.lazy_landed(landed.lazy, owed)
    }

    /// Notes each inline trait of the schema to be handed to the island compiler on its first step; a body shared by
    /// several holders is one run, keyed by its allocation.
    fn mark_trait_first_runs(
        schema: &Arc<OrbitalSchema>,
        facts: &Arc<TypingFacts>,
        runs: &mut HashMap<*const TraitDefinition, Arc<orbital_core_eval::evaluator::islands::TraitFirstRun>>,
        held: &mut HashMap<String, Arc<orbital_core_eval::evaluator::islands::TraitFirstRun>>,
    ) {
        use orbital_core_eval::evaluator::islands::TraitFirstRun;
        for (oi, orbital) in schema.orbitals.iter().enumerate() {
            for (ti, trait_ref) in orbital.traits.iter().enumerate() {
                let TraitReference::Inline(trait_def) = trait_ref else { continue };
                let run = runs
                    .entry(Arc::as_ptr(trait_def))
                    .or_insert_with(|| TraitFirstRun::new(Arc::clone(schema), Arc::clone(facts), oi, ti));
                held.insert(trait_def.name.to_string(), Arc::clone(run));
            }
        }
    }

    /// Marks each numeric-callback list of the schema's inline traits to be typed with its trait on first use; a trait
    /// body shared by several holders gets one typing, keyed by its allocation.
    fn mark_trait_callbacks_pending(
        &self,
        schema: &Arc<OrbitalSchema>,
        facts: &Arc<TypingFacts>,
        pending: &mut HashMap<*const TraitDefinition, Arc<orbital_core_eval::evaluator::literal_list::PendingTraitTypes>>,
    ) {
        use orbital_core_eval::evaluator::literal_list::PendingTraitTypes;
        use orbital_core_eval::type_scope::callback_kinds::{callback_result_kinds_of_trait, map_callback_lists};
        for (oi, orbital) in schema.orbitals.iter().enumerate() {
            for (ti, trait_ref) in orbital.traits.iter().enumerate() {
                let TraitReference::Inline(trait_def) = trait_ref else { continue };
                let lists = map_callback_lists(trait_def);
                if lists.is_empty() {
                    continue;
                }
                let entry = pending.entry(Arc::as_ptr(trait_def)).or_insert_with(|| {
                    // Weak: the typing is kept beside lists of this very program, so a strong hold would never let it go.
                    let (schema, facts) = (Arc::downgrade(schema), Arc::clone(facts));
                    PendingTraitTypes::new(move || {
                        schema.upgrade().map(|schema| callback_result_kinds_of_trait(&schema, &facts.guaranteed, oi, ti)).unwrap_or_default()
                    })
                });
                self.program_memo.mark_pending_callbacks(lists, Arc::clone(entry));
            }
        }
    }

    pub(super) fn register_schema_body(
        &self,
        next: &mut ProgramSnapshot,
        mut schema: OrbitalSchema,
        file: &str,
        replace: bool,
        landed: &mut Landed,
    ) -> Result<(), KernelError> {
        if schema.resolved.is_none() && schema.type_contract_version.is_none() {
            return Err(KernelError::UnresolvedProgram { program: schema.name });
        }
        if !replace && next.schemas.contains_key(&schema.name) {
            if file.is_empty() {
                return Err(KernelError::DuplicateProgram { program: schema.name });
            }
            let orbital = schema.orbitals.first().map(|o| o.name.clone()).unwrap_or_default();
            return Err(KernelError::LazyLoad {
                reason: format!("{file} is named {name}, the name of a program already registered; a lazy file takes its orbital's name, so it would replace that program", name = schema.name),
                orbital,
            });
        }
        orbital_core_eval::link::link(&mut schema).map_err(KernelError::LinkFailed)?;
        self.check_at_load(&schema)?;
        if replace {
            super::lazy::drop_pending_stubs(next, &schema.name);
        }
        refuse_conflicts_with_registered(next, &schema)?;
        next.registrations += 1;
        if file.is_empty() {
            next.program_registered = next.registrations;
        }
        let orbital_registered = Arc::make_mut(&mut next.orbital_registered);
        orbital_registered.extend(schema.orbitals.iter().map(|orbital| (orbital.name.clone(), next.registrations)));
        if let Some(kernel) = &schema.dispatch_kernel {
            next.dispatch_kernel = Some(Arc::new(kernel.clone()));
        }
        if let Some(declared) = &schema.egress {
            let egress = Arc::make_mut(&mut next.egress);
            for origin in declared {
                if !egress.contains(origin) {
                    egress.push(origin.clone());
                }
            }
        }
        Arc::make_mut(&mut next.os_grants).register(&schema);
        let declares_kernel = |grants: &Option<OsGrants>| grants.as_ref().is_some_and(|grants| !grants.kernel.is_empty() || !grants.proc.is_empty() || !grants.sched.is_empty() || !grants.clock.is_empty());
        next.kernel_grants |= declares_kernel(&schema.os_grants) || schema.orbitals.iter().any(|orbital| declares_kernel(&orbital.os_grants));
        Self::install_messages(next, &schema);
        Self::register_placement(next, &schema);
        let schema_name = schema.name.clone();
        info!(schema = %schema_name, "Registering schema");
        Arc::make_mut(&mut next.theme_presets).merge(ThemePresets::from_definitions(schema.theme_definitions.iter().flatten()));
        if let Some(sites) = schema.metadata.as_ref().and_then(|m| m.operator_sites.as_ref()) {
            let parsed = orbital_core_base::runs_on::parse_operator_sites(sites).map_err(KernelError::Internal)?;
            Arc::make_mut(&mut next.operator_sites).extend(parsed);
        }
        // An orbital this program carries is no longer left out of the client: a lazy page's record of its listens is
        // replaced by its own listeners, or the host would run a delivery its leg already carries (EXEC-DIST-2).
        // The listens this program states itself are of traits it left out, its carried orbitals' included: they join after.
        if next.server_listens.iter().any(|server| schema.orbitals.iter().any(|o| o.name == server.orbital)) {
            Arc::make_mut(&mut next.server_listens).retain(|server| !schema.orbitals.iter().any(|o| o.name == server.orbital));
        }
        if let Some(listens) = schema.metadata.as_ref().and_then(|m| m.server_listens.as_ref()) {
            Arc::make_mut(&mut next.server_listens).extend(listens.iter().cloned());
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
            let table = Arc::make_mut(&mut next.entity_policies);

            for orbital in &schema.orbitals {
                for entity_ref in orbital.entity_refs() {
                    if let EntityRef::Inline(def) = entity_ref {
                        table.insert(
                            def.name.clone(),
                            EntityAccessPolicies {
                                read: def.read_policy.as_ref().map(|policy| crate::entity_access::Policy::new(sexpr_to_value(policy))),
                                create: def.create_policy.as_ref().map(|policy| crate::entity_access::Policy::new(sexpr_to_value(policy))),
                                update: def.update_policy.as_ref().map(|policy| crate::entity_access::Policy::new(sexpr_to_value(policy))),
                                delete: def.delete_policy.as_ref().map(|policy| crate::entity_access::Policy::new(sexpr_to_value(policy))),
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
                                create_server: def.access_waivers.as_ref().and_then(|w| w.create_server.as_deref().map(str::to_owned)),
                                read_server: def.access_waivers.as_ref().and_then(|w| w.read_server.clone()),
                                declared_defaults: def
                                    .fields
                                    .iter()
                                    .filter(|f| f.intrinsic != Some(true) && f.derived.is_none())
                                    .filter_map(|f| Some((f.name.clone()?, super::field_default(f)?)))
                                    .collect(),
                                declares_created_at: def.fields.iter().any(|f| f.name.as_deref() == Some("createdAt")),
                                stamps: crate::entity_access::declared_stamps(def),
                                now_defaults: crate::entity_access::now_defaults(&def.fields, false),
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
            let defs = Arc::make_mut(&mut next.entity_definitions);
            for orbital in &schema.orbitals {
                for entity_ref in orbital.entity_refs() {
                    if let EntityRef::Inline(def) = entity_ref {
                        defs.insert(def.name.clone(), Arc::new(def.clone()));
                    }
                }
            }
        }
        Self::register_entity_row_sites(next)?;
        let expected: Vec<&orbital_core_base::schema::ExpectDeclaration> = schema
            .orbitals
            .iter()
            .chain(next.schemas.values().flat_map(|registered| registered.orbitals.iter()))
            .flat_map(|orbital| orbital.expects.iter().flatten())
            .collect();
        let expected_entities: HashSet<String> = expected
            .iter()
            .filter_map(|declared| match declared {
                orbital_core_base::schema::ExpectDeclaration::Entity { name, .. } => Some(name.clone()),
                orbital_core_base::schema::ExpectDeclaration::Identity { name, .. } => name.clone(),
                _ => None,
            })
            .collect();
        next.read_by_membership = next.entity_policies.values().filter_map(|policies| policies.read.as_ref()).any(|rule| crate::entity_access::names_held(rule.value()));
        next.identity_fields = Arc::new(crate::entity_access::identity_fields_expecting(
            next.entity_definitions.values().map(|def| &**def),
            expected.iter().copied(),
        ));
        {
            let defs = Arc::clone(&next.entity_definitions);
            let defaults = Arc::make_mut(&mut next.entity_defaults);
            for orbital in &schema.orbitals {
                for entity_ref in orbital.entity_refs() {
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
            // An expected entity no registered program provides holds its shape's `@intrinsic` defaults, the composing
            // atoms' own fields. A provider's definition carries them itself.
            let mut shaped: HashMap<&str, ValueMap> = HashMap::new();
            for declared in &expected {
                let (name, shape) = match declared {
                    orbital_core_base::schema::ExpectDeclaration::Entity { name, shape: Some(shape), .. } => (name, shape),
                    orbital_core_base::schema::ExpectDeclaration::Identity { name: Some(name), shape: Some(shape), .. } => (name, shape),
                    _ => continue,
                };
                if defs.contains_key(name) {
                    continue;
                }
                shaped.entry(name.as_str()).or_default().extend(
                    shape
                        .iter()
                        .filter(|f| f.intrinsic == Some(true))
                        .filter_map(|f| Some((f.name.clone()?.into(), super::field_default(f)?))),
                );
            }
            for (name, fields) in shaped {
                if !fields.is_empty() {
                    defaults.insert(name.to_string(), SharedEntity::from_value(Value::object(fields)));
                }
            }
        }

        let boot_lazy = self.register_lazy_stubs(next, &schema, file)?;
        Self::register_stub_listeners(next, &schema.name, None);
        let mut scanned: HashMap<*const TraitDefinition, (Arc<TraitDefinition>, Arc<orbital_core_base::schema::TraitScan>)> = HashMap::new();
        for orbital in &schema.orbitals {
            let mut registered = Vec::new();
            for trait_ref in &orbital.traits {
                let Some(trait_def) = self.resolve_trait_definition(trait_ref, &schema) else {
                    return Err(KernelError::Internal(format!(
                        "program '{schema_name}': orbital `{}` references trait `{}`, which the program does not hold",
                        orbital.name,
                        trait_ref.trait_name().unwrap_or("<unnamed>")
                    )));
                };
                let scan = match scanned.get(&Arc::as_ptr(&trait_def)) {
                    Some((_, scan)) => Arc::clone(scan),
                    None => Arc::new(orbital_core_base::schema::trait_scan::scan(&trait_def).map_err(|e| unwalkable(&trait_def.name, e))?),
                };
                scanned.entry(Arc::as_ptr(&trait_def)).or_insert_with(|| (Arc::clone(&trait_def), Arc::clone(&scan)));
                let aliases = super::row_gate::Aliases {
                    orbital: orbital.types.as_ref(),
                    program: schema.types.as_ref(),
                    expected: Some(&expected_entities),
                };
                Self::register_trait_scanned(next, Arc::clone(&trait_def), &scan, aliases)?;
                if !super::lazy::holds_listeners_of(next, &trait_def.name) {
                    Self::register_trait_listeners(next, &trait_def, &orbital.name);
                }
                registered.push((trait_def, scan));
            }
            Arc::make_mut(&mut next.capture_children).extend(super::callsite_capture::capture_children_scanned(
                &registered.iter().map(|(def, scan)| (def.name.as_str(), &**scan)).collect::<Vec<_>>(),
            ));
            Self::register_stub_listeners(next, &schema.name, Some(&orbital.name));
        }
        register_fold_definitions(&mut next.fold_definitions, &schema, &scanned)?;
        super::lazy::require_stub_listeners_placed(next, &schema.name)?;
        landed.schemas.push(schema_name.clone());
        let nav_items = app_nav_items(&schema);
        super::lazy::resolve_lazy_stubs(next, &schema);

        {
            let schemas = Arc::make_mut(&mut next.schemas);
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
            next.trait_homes = Arc::new(homes);
            next.endpoint_traits = Arc::new(endpoint_traits);
        }
        let listed = next.route_listed_traits();
        Arc::make_mut(&mut next.endpoint_traits).retain(|name| !listed.contains(name));
        next.boot_traits = Arc::new(next.program_owned_traits());
        next.server_endpoint_traits = Arc::new(next.server_endpoint_only_traits());
        next.endpoint_mounted_traits = Arc::new(next.endpoint_mounted_set());
        next.page_listed_traits = Arc::new(next.traits_listed_on(|_| true));
        next.state_ticks = Arc::new(super::deadlines::StateTicks::of(&next.trait_definitions));
        next.visitor_traits = Arc::new(next.traits_listed_on(|page| {
            use orbital_core_base::schema::types::PageAccess;
            page.protocol_name() == "http"
                || (page.protocol_name() == orbital_core_base::protocols::ROUTE && !PageAccess::requires_viewer(page.access))
        }));
        next.nav_pages.0 = merge_nav_items(&next.nav_pages.0, nav_items);

        // Additive rebuild over the FULL accumulated trait set, not just this
        // schema's — an embed spanning two registrations must still resolve
        // (mirrors the entity-policy table's additive re-run above).
        let embed_index = EmbedIndex::build_with(next.trait_definitions.as_ref(), |def| match next.embedded_trait_refs.get(&def.name) {
            Some(kept) => Ok(std::borrow::Cow::Owned(kept.to_vec())),
            None => orbital_core_base::schema::embedded_trait_refs(def).map(std::borrow::Cow::Owned).map_err(|e| unwalkable(&def.name, e)),
        })?;
        next.embed_index = Arc::new(embed_index);

        info!(schema = %schema_name, "Schema registered successfully");
        boot_lazy
            .iter()
            .try_for_each(|orbital| self.load_lazy_into(next, orbital, landed).map(|_| ()))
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
                reference, binding, ..
            } => {
                let lookup_name = reference.as_ref().or(binding.name.as_ref())?;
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
            TraitReference::Bound { .. } => None,
        }
    }

    /// What a program asks of the session's row store: one table per `persistent:` collection (every entity bound
    /// to it reads and writes the same rows, as `MockPersistenceAdapter` and the TS shell do), the `[runtime]`
    /// entities held in the kernel.
    /// The driver orbital's declared `queryCapabilities`/`writeCapabilities` config (EXEC-STORE-4) are what its
    /// bound entity's push-down honours, the same declaration a host store makes.
    pub(super) fn declare_store_capabilities(&self, schema: &OrbitalSchema, entity_type: &str, driver: &str) {
        // A program registered after the one declaring the driver (a lazy page's program) binds its entities to that
        // driver by name; the driver's declarations are read from the program that holds it.
        let holder = if schema.orbitals.iter().any(|o| o.name == driver) {
            None
        } else {
            self.registered_programs()
                .into_iter()
                .find(|program| program.orbitals.iter().any(|o| o.name == driver))
        };
        let schema = holder.as_deref().unwrap_or(schema);
        let Some(orbital) = schema.orbitals.iter().find(|o| o.name == driver) else {
            self.state_store_capabilities(entity_type, None, None);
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
        let query = declared("queryCapabilities").and_then(|value| {
            value
                .and_then(|v| from_json_value::<QueryCapabilities>(&v).map_err(|e| e.to_string()))
                .map_err(|e| {
                    tracing::error!(driver, entity = entity_type, error = %e, "kernel: store driver queryCapabilities malformed")
                })
                .ok()
        });
        let write = declared(orbital_core_base::schema::StoreDriverKnobs::WRITE_CAPABILITIES).and_then(|value| {
            value
                .and_then(|v| from_json_value::<WriteCapabilities>(&v).map_err(|e| e.to_string()))
                .map_err(|e| {
                    tracing::error!(driver, entity = entity_type, error = %e, "kernel: store driver writeCapabilities malformed")
                })
                .ok()
        });
        // The driver's own knob, 0 for no bound: how many asks it answers at the same time (EXEC-STORE-4).
        let max_open = declared(orbital_core_base::schema::StoreDriverKnobs::MAX_OPEN).and_then(|value| match value.as_ref().map(serde_json::Value::as_f64) {
            Ok(Some(open)) => (open >= 1.0).then_some(open as usize),
            _ => {
                tracing::error!(driver, entity = entity_type, value = ?value, "kernel: store driver maxOpen is not a number");
                None
            }
        });
        self.io.set_max_open(driver, max_open);
        self.state_store_capabilities(entity_type, query, write);
    }

    fn state_store_capabilities(&self, entity_type: &str, query: Option<QueryCapabilities>, write: Option<WriteCapabilities>) {
        self.io.set_query_capabilities(entity_type, query);
        self.io.set_write_capabilities(entity_type, write);
    }

    /// The driver `schema` declares for `def`'s rows. A client kernel never runs one: its rows are the copy the server
    /// sent (EXEC-STORE-4).
    fn declared_store_driver<'a>(&self, schema: &'a OrbitalSchema, def: &'a EntityDefinition) -> Option<&'a str> {
        let client = self.effect_executor.environment() == RuntimeEnvironment::Client;
        if def.persistence == Some(Persistence::Runtime) || def.browser || client {
            return None;
        }
        def.store.as_deref().or(schema.store.as_deref())
    }

    /// The keyed traits whose rows are each a process of their own (EXEC-DIST-9): a server endpoint's, and on a served
    /// kernel every other `per` row (owner 2026-12-27) but one of an `[identity]` entity, which ends with its session, and one a
    /// route page places in the browser, which steps there.
    pub(super) fn row_process_traits_of(&self, next: &ProgramSnapshot) -> HashSet<String> {
        use super::owners::OwnerClass;
        let served = self.effect_executor.environment() != RuntimeEnvironment::Client;
        let of_identity = |name: &str| {
            next.trait_definitions
                .get(name)
                .and_then(|def| def.linked_entity.as_deref())
                .and_then(|entity| next.entity_definitions.get(entity))
                .is_some_and(|def| def.identity)
        };
        let in_browser = self.browser_placed_in(next);
        next.listeners
            .all()
            .keys()
            .filter(|name| next.listeners.is_keyed(name))
            .filter(|name| {
                next.server_endpoint_traits.contains(*name) || (served && next.owner_classes.get(*name) == Some(&OwnerClass::Row) && !of_identity(name) && !in_browser.contains(*name))
            })
            .cloned()
            .collect()
    }

    /// Each trait's owner class as `next` declares it (EXEC-BOUND-9): a declared or keyed row, whoever it runs as, else one shared
    /// instance for a program-owned trait or a store driver's, else a session's. Read once, when `next` is published,
    /// with the line that says so.
    pub(super) fn owner_classes_of(&self, next: &ProgramSnapshot) -> (HashMap<String, super::owners::OwnerClass>, HashMap<String, super::hop::OwnerLine>) {
        use super::hop::{DeclaredKind, OwnerLine};
        use super::owners::OwnerClass;
        use orbital_core_base::schema::types::StepOwner;
        let mut drivers: HashSet<&str> = HashSet::new();
        for schema in next.schemas.values() {
            for orbital in &schema.orbitals {
                for entity_ref in orbital.entity_refs() {
                    if let EntityRef::Inline(def) = entity_ref {
                        drivers.extend(self.declared_store_driver(schema, def));
                    }
                }
            }
        }
        // A binding outlives the registration that declared it.
        let driven = |name: &str| {
            next.trait_homes
                .get(name)
                .and_then(|(schema, index)| next.schemas.get(schema)?.orbitals.get(*index))
                .is_some_and(|orbital| drivers.contains(orbital.name.as_str()) || self.io.is_store_driver(&orbital.name))
        };
        // The first page that mounts each trait: a `boot` page, and apart from it a route page before an endpoint page.
        let mut boot_pages: HashMap<String, Arc<str>> = HashMap::new();
        let mut session_pages: HashMap<String, (bool, Arc<str>)> = HashMap::new();
        next.each_inline_page(|page| {
            let listed: Vec<String> = page.listed_traits().map(str::to_string).collect();
            let embedded = next.trait_refs_from(&listed);
            let name: Arc<str> = Arc::from(page.name.as_str());
            let (boot, route) = (page.protocol_name() == "boot", page.is_route());
            for trait_name in listed.into_iter().chain(embedded) {
                if boot {
                    boot_pages.entry(trait_name).or_insert_with(|| Arc::clone(&name));
                } else {
                    let held = session_pages.entry(trait_name).or_insert_with(|| (route, Arc::clone(&name)));
                    if route && !held.0 {
                        *held = (route, Arc::clone(&name));
                    }
                }
            }
        });
        let mut classes = HashMap::new();
        let mut lines = HashMap::new();
        let names = next
            .trait_definitions
            .keys()
            .chain(next.trait_homes.keys())
            .chain(next.listeners.all().keys())
            .chain(next.boot_traits.iter());
        for name in names {
            let declared = next.trait_definitions.get(name).and_then(|def| def.declared_step_owner());
            let stated = |kind, page| Some(OwnerLine { kind, page });
            let (class, line) = if declared == Some(StepOwner::Row) {
                (OwnerClass::Row, stated(DeclaredKind::StepOwner, None))
            } else if declared != Some(StepOwner::Viewer) && next.listeners.is_keyed(name) {
                (OwnerClass::Row, stated(DeclaredKind::PerKey, None))
            } else if next.boot_traits.contains(name) {
                let line = match declared {
                    Some(StepOwner::Program) => stated(DeclaredKind::StepOwner, None),
                    _ => boot_pages.get(name).and_then(|page| stated(DeclaredKind::PagePlacement, Some(Arc::clone(page)))),
                };
                (OwnerClass::Shared, line)
            } else if driven(name) {
                (OwnerClass::Shared, stated(DeclaredKind::StoreDriver, None))
            } else {
                let line = match declared {
                    Some(StepOwner::Viewer) => stated(DeclaredKind::StepOwner, None),
                    _ => session_pages.get(name).and_then(|(_, page)| stated(DeclaredKind::PagePlacement, Some(Arc::clone(page)))),
                };
                (OwnerClass::Session, line)
            };
            classes.insert(name.clone(), class);
            if let Some(line) = line {
                lines.insert(name.clone(), line);
            }
        }
        (classes, lines)
    }

    pub(super) fn bind_program_rows(&self, schema: &OrbitalSchema) {
        for orbital in &schema.orbitals {
            for entity_ref in orbital.entity_refs() {
                if let EntityRef::Inline(def) = entity_ref {
                    if let Some(collection) = &def.collection {
                        self.entity_source.bind_collection(&def.name, collection);
                    }
                    if let Some(indexes) = def.indexes.as_deref().filter(|i| !i.is_empty()) {
                        self.entity_source.declare_indexes(&def.name, &crate::entity_access::store_index_paths(&def.fields, indexes));
                    }
                    if def.persistence == Some(Persistence::Runtime) {
                        self.io.claim_runtime(&def.name);
                    }
                    if let Some(driver) = self.declared_store_driver(schema, def) {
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
                            crate::store_driver::stored_columns(def)
                        } else {
                            Vec::new()
                        };
                        tracing::debug!(target: orbital_core_base::logging::ns::RUNTIME_FETCH, entity = %def.name, driver, schema = ?schema_flag, indexes = indexes.len(), fields = fields.len(), "kernel: store ensure");
                        if !indexes.is_empty() || !fields.is_empty() {
                            if let Some(ensure) = self.io.store_ensure(&def.name, indexes.to_vec(), fields) {
                                self.store_seeds.lock().push_back(ensure);
                            }
                        }
                    } else if self.io.store_bound(&def.name) && !self.store_declared(&def.name) {
                        self.io.unbind_store(&def.name);
                        self.state_store_capabilities(&def.name, None, None);
                    }
                }
            }
        }
    }

    /// Whether any registered program declares a store for `entity_type`: a lazy program may name it without one.
    fn store_declared(&self, entity_type: &str) -> bool {
        self.registered_programs().iter().any(|program| {
            program.orbitals.iter().flat_map(|orbital| orbital.entity_refs()).any(|entity_ref| {
                matches!(entity_ref, EntityRef::Inline(def) if def.name == entity_type && self.declared_store_driver(program, def).is_some())
            })
        })
    }

    /// A fresh control program with this app's entity metadata, and only the control program's executable routes and grants.
    pub fn program_context(
        &self,
        entity_source: Arc<dyn EntitySource>,
        config: KernelConfig,
        schema: OrbitalSchema,
    ) -> Result<Arc<Self>, KernelError> {
        let parent = self.program();
        let existing = &parent.schemas;
        let definitions = &parent.entity_definitions;
        let traits = &parent.trait_definitions;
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
            for entity in orbital.entity_refs() {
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
        let config = KernelConfig { halves: self.config.halves, scheduler: self.config.scheduler, ..config };
        let child = Self::new(config.environment, entity_source, config);
        child.publish_program(ProgramSnapshot {
            entity_policies: Arc::clone(&parent.entity_policies),
            identity_fields: Arc::clone(&parent.identity_fields),
            read_by_membership: parent.read_by_membership,
            entity_definitions: Arc::clone(&parent.entity_definitions),
            fold_definitions: Arc::clone(&parent.fold_definitions),
            entity_defaults: Arc::clone(&parent.entity_defaults),
            ..ProgramSnapshot::default()
        });
        child.register_schema(schema)?;
        Ok(child)
    }

    /// A kernel holding this one's registered program and none of its session: every trait at its initial state,
    /// no frames, rows, deliveries or renders. A stateless host
    /// registers a program once and serves each request a fork (EXEC-DIST-5). The fork shares the TLS socket table: a
    /// socket is the host's, so a parked operation of a request completes on whichever handle the host holds.
    pub fn fork_session(
        &self,
        entity_source: Arc<dyn EntitySource>,
        config: KernelConfig,
    ) -> Result<Arc<RuntimeKernel>, KernelError> {
        let config = KernelConfig { halves: self.config.halves, scheduler: self.config.scheduler, ..config };
        let fork = RuntimeKernel::assemble(config.environment, entity_source, config);
        #[cfg(feature = "wire-drivers")]
        let fork = RuntimeKernel { tls: self.tls.clone(), ..fork };
        fork.view_records.keep_none();
        fork.settings.record_entity_after.store(
            self.settings.record_entity_after
                .load(std::sync::atomic::Ordering::SeqCst),
            std::sync::atomic::Ordering::SeqCst,
        );
        fork.settings.hop_effects.store(
            self.settings.hop_effects.load(std::sync::atomic::Ordering::SeqCst),
            std::sync::atomic::Ordering::SeqCst,
        );
        fork.adopt_program(&self.program());
        *fork.i18n.write() = self.i18n.read().clone();
        *fork.mount_ledger.write() = self.mount_ledger.read().clone();
        *fork.grants.managed_credentials.write() = self.grants.managed_credentials.read().clone();
        fork.records.copy_identities_from(&self.records);
        let registered = self.program();
        let mut names: Vec<&String> = registered.schemas.keys().collect();
        names.sort();
        for name in names {
            fork.bind_program_rows(&registered.schemas[name]);
        }
        fork.inherit_lazy_source(self);
        fork.reload_tick_clock();
        Ok(fork.served())
    }

    /// One definition per trait, held by the registry alone.
    #[cfg(test)]
    pub(super) fn register_trait_into(next: &mut ProgramSnapshot, trait_def: Arc<TraitDefinition>) -> Result<(), KernelError> {
        let scan = orbital_core_base::schema::trait_scan::scan(&trait_def).map_err(|e| unwalkable(&trait_def.name, e))?;
        Self::register_trait_scanned(next, trait_def, &scan, Default::default())
    }

    /// [`Self::register_trait_into`] with the body's scan already read (a trait the program shares is scanned once).
    fn register_trait_scanned(
        next: &mut ProgramSnapshot,
        trait_def: Arc<TraitDefinition>,
        scan: &orbital_core_base::schema::TraitScan,
        aliases: super::row_gate::Aliases<'_>,
    ) -> Result<(), KernelError> {
        debug!(trait_name = %trait_def.name, "Registering trait");
        Self::register_sealed_emit_fields(next, &trait_def);
        Self::register_row_sites(next, &trait_def, aliases)?;
        Arc::make_mut(&mut next.embedded_trait_refs).insert(trait_def.name.clone(), Arc::clone(&scan.refs));
        if scan.callsite_payload {
            Arc::make_mut(&mut next.callsite_readers).insert(trait_def.name.clone());
        } else if next.callsite_readers.contains(&trait_def.name) {
            Arc::make_mut(&mut next.callsite_readers).remove(&trait_def.name);
        }
        Arc::make_mut(&mut next.trait_definitions).insert(trait_def.name.clone(), trait_def);
        Ok(())
    }

    /// [`Self::register_trait_into`] as a registration of its own.
    #[cfg(test)]
    pub(super) fn register_trait(&self, trait_def: Arc<TraitDefinition>) -> Result<(), KernelError> {
        self.build_program(|next, _| {
            Self::register_trait_into(next, trait_def)?;
            Ok(true)
        })
    }

    /// Register listeners declared on a trait.
    pub(super) fn register_trait_listeners(next: &mut ProgramSnapshot, trait_def: &TraitDefinition, orbital: &str) {
        let listeners = Arc::make_mut(&mut next.listeners);
        for listen in trait_def.listens.iter().flatten() {
            listeners.register(&trait_def.name, orbital, listen);
        }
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
            Some(session) => self.kernel().records.with_mount(&session, f),
            None => f(&mut SessionMount::default()),
        }
    }

    /// Whether this turn does a route mount's `$MOUNT` work: nothing is held then (EXEC-SEED-7).
    pub(super) fn mount_announcing(&self) -> bool {
        self.thread_lineage().is_some_and(|lineage| lineage.is_announcing())
    }

    pub(super) fn mount_holds(&self, item: &CascadeItem) -> bool {
        !self.mount_announcing()
            && !orbital_core_base::events::is_bus_excluded_event(&item.event)
            && self.session_key().is_some_and(|session| self.kernel().records.mount_awaits(&session, &item.trait_name))
    }

    /// Hold `item` for its trait's lifecycle event in this session's mount; answers it back when it is not held.
    pub(super) fn hold_for_mount(&self, item: CascadeItem) -> Option<CascadeItem> {
        if !self.mount_holds(&item) {
            return Some(item);
        }
        match self.session_key() {
            Some(session) => self.kernel().records.mount_hold(&session, item),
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
        if !orbital_core_base::events::is_bus_excluded_event(event) || self.kernel().is_keyed_row(trait_name, row) {
            return Vec::new();
        }
        // Read from the initial state: after the step, the trait's state may handle no lifecycle event.
        let def = self.program().trait_definitions.get(trait_name).cloned();
        let own = def
            .zip(self.kernel().get_initial_state(trait_name))
            .and_then(|(def, initial)| Self::lifecycle_event_from(&def, &initial));
        if own.is_some_and(|own| own.as_str() == event) {
            self.with_session_mount(|mount| mount.ran.insert(trait_name.to_string()));
        }
        if !self.mount_awaits(trait_name) {
            return Vec::new();
        }
        self.with_session_mount(|mount| mount.release_after(trait_name, event))
    }

    /// The first lifecycle event (`INIT`, `LOAD`, `$MOUNT`) `def` handles from `state`.
    pub(super) fn lifecycle_event_from(def: &TraitDefinition, state: &str) -> Option<crate::effects::response::LifecycleEvent> {
        use crate::effects::response::LifecycleEvent;
        [LifecycleEvent::Init, LifecycleEvent::Load, LifecycleEvent::Mount]
            .into_iter()
            .find(|event| def.state_machine.transitions.iter().any(|t| t.event == event.as_str() && t.from.matches(state)))
    }

    /// A mount leg posted `trait_name`'s lifecycle `event` for the host to run (P-071): the legs after it no longer name the
    /// trait awaiting. Nothing is held for it here, since the browser never steps a server trait.
    pub(crate) fn release_posted_seed(&self, trait_name: &str, event: &str) {
        if self.mount_awaits(trait_name) {
            let _ = self.with_session_mount(|mount| mount.release_after(trait_name, event));
        }
    }

    /// Whether `trait_name` awaits its lifecycle event in this session's mount.
    pub(super) fn mount_awaits(&self, trait_name: &str) -> bool {
        self.session_key().is_some_and(|session| self.kernel().records.mount_awaits(&session, trait_name))
    }

    /// The traits awaiting their lifecycle event in this session's mount.
    pub(super) fn mount_awaiting(&self) -> Vec<String> {
        self.session_key().map(|session| self.kernel().records.mount_awaiting(&session)).unwrap_or_default()
    }

    /// Whether this session's mount holds a delivery for `trait_name` on `row`.
    pub(super) fn mount_holds_row(&self, trait_name: &str, row: &str) -> bool {
        self.session_key().is_some_and(|session| self.kernel().records.mount_holds_row(&session, trait_name, row))
    }

    /// EXEC-SEED-8: every instance the current session holds of an entering trait is dropped, so it is made again at its
    /// initial state, with its own frames (what it wrote to its `@entity`; a `[shared]` entity's frame is not its own),
    /// its armed deadlines forgotten (EXEC-TICK-9), and its last paint is forgotten so the lifecycle arm's paint is never
    /// taken for a repeat.
    pub(super) fn start_from_initial(&self, traits: &[String]) {
        let session = self.session_key();
        if let Some(session) = &session {
            self.end_calls_of(session, traits);
            self.kernel().records.drop_instances_of_traits(session, traits);
        }
        self.with_session_frames_mut(|frames| frames.retain(|(key, _), _| !traits.contains(key)));
        self.with_session_mount(|mount| mount.ran.retain(|t| !traits.contains(t)));
        self.end_visits(traits);
        if let Some(session) = &session {
            self.kernel().records.forget_deadlines_of(session, traits);
        }
        self.forget_renders(traits.iter().map(String::as_str));
    }

    /// The visit each of `traits` was in is over: an answer to a request made in it no longer lands on them
    /// ([`Self::without_left_visits`]).
    pub(crate) fn end_visits(&self, traits: &[String]) {
        let began = self.kernel().flights_opened.load(std::sync::atomic::Ordering::SeqCst);
        if began > 0 {
            self.with_session_mount(|mount| mount.began.extend(traits.iter().map(|t| (t.clone(), began))));
        }
    }

    /// `session` opens `page`: its instances of the traits only the page it left places end, with their open calls. A page
    /// opened again is the same visit (EXEC-SEED-8).
    pub(super) fn leave_page_for(&self, session: &SessionKey, page: &str) {
        let kernel = self.kernel();
        let Some(left) = self.session_page().filter(|left| **left != *page) else { return };
        let traits_of = |page: &str| match self.page_circuit(Some(page), None) {
            Ok(circuit) => circuit.traits,
            Err(error) => {
                tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, %page, %error, "a page a session opened has no traits to read");
                Vec::new()
            }
        };
        let staying = traits_of(page);
        let held = kernel.records.traits_held(session);
        let ended: Vec<String> = traits_of(&left).into_iter().filter(|t| held.contains(t) && !staying.contains(t) && kernel.lives_with_its_page(t)).collect();
        if !ended.is_empty() {
            self.start_from_initial(&ended);
        }
    }

    /// `response`, the answer of `flight`, without what it says for a trait whose visit ended since the flight opened:
    /// its emits, states and paints. `None` when it says nothing such, or is no flight's answer.
    ///
    /// Its frames stay, so the version record and the answering kernel stay in step (EXEC-DIST-7): a value left out here
    /// is never sent again. Its transitions stay as the evidence of what the host ran; nothing is delivered by them.
    pub(crate) fn without_left_visits(&self, response: &crate::effects::response::EventResponse, flight: Option<u64>) -> Option<crate::effects::response::EventResponse> {
        let flight = flight?;
        let session = self.session_key()?;
        let emits = response.emitted_events.iter().filter_map(|e| Some((e.source.as_ref()?.r#trait.as_deref()?, e.event.as_str())));
        let paints = response.client_effects_by_trait.iter().flatten().map(|p| (p.trait_name.as_str(), p.event.as_deref().unwrap_or_default()));
        let states = response.states.keys().map(|t| (t.as_str(), ""));
        let dropped = self.kernel().records.read(&session, |record| {
            let mut dropped = std::collections::BTreeMap::new();
            for (trait_name, event) in emits.chain(paints).chain(states) {
                if record.mount.began.get(trait_name).is_some_and(|began| flight < *began) {
                    dropped.entry(trait_name).or_insert(event);
                }
            }
            dropped
        })?;
        if dropped.is_empty() {
            return None;
        }
        for (trait_name, event) in &dropped {
            tracing::debug!(target: "almadar:trace:delivery", trait_name, event, receiver = "browser", reason = super::hop::HopReason::AnswerPredatesVisit.as_str(), "answer dropped");
        }
        let lands = |trait_name: &str| !dropped.contains_key(trait_name);
        let mut kept = response.clone();
        kept.emitted_events.retain(|e| e.source.as_ref().and_then(|s| s.r#trait.as_deref()).is_none_or(lands));
        kept.states.retain(|trait_name, _| lands(trait_name));
        if let Some(paints) = kept.client_effects_by_trait.as_mut() {
            paints.retain(|p| lands(&p.trait_name));
        }
        Some(kept)
    }

    /// The instances of `traits` `session` holds end: so do their open keyed calls, whose late answers reach nobody
    /// (EXEC-CALL-1), and the host is told to stop.
    fn end_calls_of(&self, session: &SessionKey, traits: &[String]) {
        let kernel = self.kernel();
        let ended = kernel.records.take_deferred_of(session, traits);
        if ended.is_empty() {
            return;
        }
        for (_, _, key) in &ended {
            kernel.session_lives.ask_ended(key);
        }
        // A host is told of keyed calls only: it has no name for a keyless one.
        let keyed: Vec<(String, String)> = ended.into_iter().filter(|(_, _, key)| !crate::resumable::program_call_key(key).is_empty()).map(|(trait_name, _, key)| (trait_name, key)).collect();
        let keys: Vec<String> = keyed.iter().map(|(_, key)| key.clone()).collect();
        kernel.session_lives.ask_calls.close_keys(&keys);
        for (trait_name, key) in &keyed {
            tracing::debug!(target: "almadar:trace:delivery", %trait_name, key = %crate::resumable::program_call_key(key), reason = super::hop::HopReason::InstanceEnded.as_str(), "call ended with its instance");
            kernel.cancel_keyed_call(key);
        }
        kernel.tell_calls_closed();
    }

    /// `f` for the process this thread's dispatch runs as: the renders it acts on are its own alone. A reserved session
    /// holds none, so `f` does not run for it.
    pub(super) fn with_render_viewer<R: Default>(&self, f: impl FnOnce(&Process) -> R) -> R {
        self.session_key().map(|process| f(&process)).unwrap_or_default()
    }

    /// Drop what this dispatch's viewer holds of `traits`' renders, in the process that owns them.
    pub(super) fn forget_renders<'a>(&self, traits: impl IntoIterator<Item = &'a str>) {
        self.with_render_viewer(|viewer| {
            if self.owns_renders(viewer) {
                self.kernel().renders.forget_traits(viewer, traits);
                return;
            }
            let at = self.kernel().renders.made_to_send().at;
            self.send_render_write(viewer, crate::render_store::RenderWrite::Forget { traits: traits.into_iter().map(str::to_string).collect(), at });
        });
    }

    /// Drop all of this dispatch's viewer's renders, in the process that owns them.
    pub(super) fn clear_renders(&self) {
        self.with_render_viewer(|viewer| {
            if self.owns_renders(viewer) {
                self.kernel().renders.clear(viewer);
                return;
            }
            let at = self.kernel().renders.made_to_send().at;
            self.send_render_write(viewer, crate::render_store::RenderWrite::Clear { at });
        });
    }

    /// Keep the host's paint of `trait_name`'s `slot` for this dispatch's viewer, in the process that owns it.
    pub(super) fn keep_host_paint(&self, trait_name: &str, slot: &str, content: Option<&Value>) {
        self.with_render_viewer(|viewer| {
            if self.owns_renders(viewer) {
                self.kernel().renders.host_painted(viewer, trait_name, slot, content);
                return;
            }
            let at = self.kernel().renders.made_to_send().at;
            let (trait_name, slot, content) = (trait_name.to_string(), slot.to_string(), content.cloned());
            self.send_render_write(viewer, crate::render_store::RenderWrite::Host { trait_name, slot, content, at });
        });
    }

    /// `trait_name` is held in a state a step seeded (`program/step`'s `from`): it is past its lifecycle event, so a
    /// delivery to it is not held for one (EXEC-SEED-2).
    pub fn seeded_past_lifecycle(&self, trait_name: &str) {
        self.with_session_mount(|mount| {
            mount.awaiting.remove(trait_name);
            mount.ran.insert(trait_name.to_string());
        });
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
            mount.ran.clear();
            for item in mount.held.drain().flat_map(|(_, held)| held) {
                tracing::warn!(trait_name = %item.trait_name, event = %item.event, "mount:held-delivery-dropped");
            }
            mount.awaiting.extend(awaiting);
        });
        self.clear_renders();
    }

    /// Traits leaving the mount: nothing stays held for them.
    pub fn unmount_traits<I, S>(&self, traits: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let traits: Vec<String> = traits.into_iter().map(Into::into).collect();
        self.with_session_mount(|mount| {
            for t in &traits {
                mount.awaiting.remove(t);
                mount.ran.remove(t);
                for item in mount.held.remove(t).into_iter().flatten() {
                    tracing::warn!(trait_name = %item.trait_name, event = %item.event, "mount:held-delivery-dropped");
                }
            }
        });
        self.forget_renders(traits.iter().map(String::as_str));
    }

    /// `credential-list`'s raw reply with the credentials the registered programs declare and the installed services registry's catalog beside the store's rows; any
    /// other reply as it is.
    pub(super) fn with_declared(&self, op: orbital_core_base::credential_admin::CredentialAdminOp, reply: Value) -> Result<Value, String> {
        use orbital_core_base::credential_admin::CredentialAdminOp;
        let (CredentialAdminOp::List, Value::Object(mut fields)) = (op, reply.clone()) else {
            return Ok(reply);
        };
        let credentials = self.kernel().program_credentials();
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
    /// declares in `egress`. An ask no orbital makes is refused.
    /// `None` lets the host perform the fetch.
    pub(super) fn fetch_refusal(&self, op: orbital_core_base::os::OsOp, args: &[Value], orbital: Option<&str>) -> Option<orbital_core_base::os::OsError> {
        self.egress_refusal(op.name(), args.get(1), orbital)
    }

    /// The one egress policy of a call that leaves for a url (`os/fetch`, `browser/beacon`): the url is text and its origin
    /// one the asking orbital's program declares in `egress`.
    pub(super) fn egress_refusal(&self, op: &str, url: Option<&Value>, orbital: Option<&str>) -> Option<orbital_core_base::os::OsError> {
        let Some(Value::String(url)) = url else {
            return Some(orbital_core_base::os::OsError::new(orbital_core_base::os::OsErrorKind::Invalid, format!("{op}: the url must be text")));
        };
        let own = orbital.and_then(|name| {
            let schemas = self.program().schemas.clone();
            schemas.values().find(|program| program.orbitals.iter().any(|o| o.name == name)).cloned()
        });
        if own.is_some_and(|program| orbital_core_base::http_wire::origin_allowed(url, program.egress.as_deref().unwrap_or(&[]))) {
            return None;
        }
        Some(orbital_core_base::os::OsError::new(orbital_core_base::os::OsErrorKind::Denied, format!("{op}: {url} is not an origin the program declares in egress")))
    }
}

#[cfg(all(test, feature = "std", not(target_arch = "wasm32")))]
mod re_registration_tests {
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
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

    fn wanted(events: &[&str], timeout_ms: u64) -> GuestReply {
        GuestReply { events: events.iter().map(|e| e.to_string()).collect(), field: "id".into(), value: Value::string("k1"), timeout_ms }
    }

    /// Holds a call `key` and hands its dispatch's answer in; the settled route outcome arrives on the channel.
    fn waiting(kernel: &Arc<RuntimeKernel>, key: &str, wanted: GuestReply) -> std::sync::mpsc::Receiver<Result<Value, Value>> {
        let gate = kernel.hold_reply(kernel, key, wanted);
        let (sent, settled) = std::sync::mpsc::channel();
        let answer: Value = from_json_value(&json!({ "ok": true })).unwrap();
        assert!(gate.answered(Ok(answer), Box::new(move |outcome| sent.send(outcome).unwrap())).is_none(), "no reply yet");
        settled
    }

    fn failure_of(settled: &std::sync::mpsc::Receiver<Result<Value, Value>>) -> String {
        let failed = settled.recv_timeout(std::time::Duration::from_secs(5)).expect("the wait ended").expect_err("no reply came");
        failed.get("error").and_then(Value::as_str).unwrap_or_default().to_string()
    }

    fn registered() -> Arc<RuntimeKernel> {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, crate::support::config());
        kernel.register_schema(program()).unwrap();
        kernel
    }

    fn ledger(program: &str, orbital: &str, read: serde_json::Value) -> orbital_core_base::schema::types::OrbitalSchema {
        from_json_value(&json!({ "name": program, "typeContractVersion": 1, "orbitals": [{
            "name": orbital,
            "entity": { "name": "Ledger", "persistence": "runtime", "read_policy": read, "fields": [{ "name": "id", "type": "string" }] },
            "traits": [] }] }))
        .unwrap()
    }

    #[test]
    fn c47_a_later_program_cannot_replace_an_entitys_policies() {
        let kernel = registered();
        let owned = json!(["=", "@entity.id", "owner"]);
        kernel.register_schema(ledger("books", "Books", owned.clone())).unwrap();
        let refused = kernel.register_schema(ledger("intruder", "Intruder", json!(true)));
        assert!(refused.is_err(), "{refused:?}");
        assert!(kernel.registered_schema("intruder").is_none());
        let held = kernel.program().entity_policies.get("Ledger").and_then(|p| p.read.as_ref().map(|read| read.value().clone()));
        assert_eq!(held, Some(from_json_value::<Value>(&owned).unwrap()));
    }

    #[test]
    fn control_c47_a_lazy_file_restating_the_same_policy_loads() {
        let kernel = registered();
        let owned = json!(["=", "@entity.id", "owner"]);
        kernel.register_schema(ledger("books", "Books", owned.clone())).unwrap();
        kernel.register_schema(ledger("Page", "Page", owned.clone())).unwrap();
        kernel.reregister_schema(ledger("books", "Books", owned)).unwrap();
    }

    #[test]
    fn the_roster_flag_follows_the_registered_identity_entity() {
        let kernel = registered();
        assert!(!kernel.keeps_roster(), "no identity entity");
        let mut identity = program();
        identity.orbitals = from_json_value::<orbital_core_base::schema::types::OrbitalSchema>(&json!({ "name": "app", "typeContractVersion": 1, "orbitals": [{
            "name": "People",
            "entity": { "name": "Person", "identity": true, "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [] }] }))
        .unwrap()
        .orbitals;
        kernel.reregister_schema(identity).unwrap();
        assert!(kernel.keeps_roster(), "an identity entity keeps a roster");
        kernel.reregister_schema(program()).unwrap();
        assert!(!kernel.keeps_roster(), "replacing the program clears it");
    }

    /// EXEC-CONC-9a: a call open when the program is registered again ends at once, named as re-registered.
    #[test]
    fn a_call_open_when_the_program_is_registered_again_ends_named_re_registered() {
        let kernel = registered();
        let settled = waiting(&kernel, "call", wanted(&["DONE"], 60_000));
        kernel.reregister_schema(program()).unwrap();
        let error = failure_of(&settled);
        assert!(error.contains("registered again"), "{error}");
    }

    /// A wait run out on the kernel's clock names what it waited for.
    #[test]
    fn a_reply_wait_that_runs_out_names_what_it_waited_for() {
        let kernel = registered();
        let settled = waiting(&kernel, "call", wanted(&["DONE"], 10));
        assert_eq!(failure_of(&settled), "program/dispatch: no DONE for id k1 within 10 ms");
        let settled = waiting(&kernel, "named", wanted(&["DONE", "FAILED"], 10));
        assert_eq!(failure_of(&settled), "program/dispatch: no DONE or FAILED for id k1 within 10 ms");
    }

    #[test]
    fn edge_a_reply_before_the_dispatch_answers_is_kept_for_it_and_a_dropped_wait_leaves_no_entry() {
        let kernel = registered();
        let gate = kernel.hold_reply(&kernel, "call", wanted(&["DONE"], 60_000));
        gate.replied(Ok(("DONE".to_string(), Value::Null)));
        let answer: Value = from_json_value(&json!({ "ok": true })).unwrap();
        let settled = gate.answered(Ok(answer), Box::new(|_| panic!("settled in place"))).expect("both are here").expect("answered");
        assert_eq!(settled.get("reply").and_then(|reply| reply.get("event")).and_then(Value::as_str), Some("DONE"));
        assert!(kernel.reply_gate_keys().is_empty());
        kernel.hold_reply(&kernel, "call", wanted(&["DONE"], 60_000));
        assert!(kernel.drop_reply_gate("call"));
        assert!(kernel.reply_gate_keys().is_empty());
    }

    /// `reply.events` names events: a list holding anything but event names is refused, never read as "any answer".
    #[test]
    fn a_reply_events_list_of_non_names_is_refused() {
        let payload: Value = from_json_value(&json!({ "id": "k1" })).unwrap();
        for events in [json!([1]), json!(["DONE", null]), json!([""]), json!([]), json!("DONE")] {
            let reply: Value = from_json_value(&json!({ "match": "id", "timeoutMs": 10, "events": events })).unwrap();
            let Value::Object(reply) = reply else { panic!("a record") };
            assert!(crate::kernel::reply_wait::dispatch_reply(&reply, &payload).is_err(), "{events}");
        }
        let unnamed: Value = from_json_value(&json!({ "match": "id", "timeoutMs": 10 })).unwrap();
        let Value::Object(unnamed) = unnamed else { panic!("a record") };
        assert!(crate::kernel::reply_wait::dispatch_reply(&unnamed, &payload).unwrap().events.is_empty());
        let reply: Value = from_json_value(&json!({ "match": "id", "timeoutMs": 10, "events": ["DONE"] })).unwrap();
        let Value::Object(reply) = reply else { panic!("a record") };
        assert_eq!(crate::kernel::reply_wait::dispatch_reply(&reply, &payload).unwrap().events, vec!["DONE".to_string()]);
    }
}

/// A program may not change what another registered program declared: an entity of the same name with a different
/// definition, a trait of the same name, or a different `signIn`. A program replacing itself is not another.
/// A pending lazy trait's name is declared by its orbital (EXEC-LOAD-2): no other orbital may declare it, in the same
/// program either, and that orbital's own load is no conflict.
fn refuse_conflicts_with_registered(next: &ProgramSnapshot, schema: &OrbitalSchema) -> Result<(), KernelError> {
    let refuse = |reason: String| Err(KernelError::Internal(format!("program '{}': {reason}", schema.name)));
    let sign_in = schema.site.as_ref().and_then(|site| site.sign_in.as_ref());
    for (name, held) in next.schemas.iter().filter(|(name, _)| **name != schema.name) {
        if let (Some(own), Some(other)) = (sign_in, held.site.as_ref().and_then(|site| site.sign_in.as_ref())) {
            if own != other {
                return refuse(format!("its signIn `{own}` differs from `{other}`, which program '{name}' names"));
            }
        }
        for entity_ref in schema.orbitals.iter().flat_map(|orbital| orbital.entity_refs()) {
            let EntityRef::Inline(def) = entity_ref else { continue };
            let differs = held
                .orbitals
                .iter()
                .flat_map(|orbital| orbital.entity_refs())
                .any(|other| matches!(other, EntityRef::Inline(other) if other.name == def.name && !other.declares_same(def)));
            if differs {
                return refuse(format!("entity `{}` differs from the one program '{name}' declares", def.name));
            }
        }
    }
    for trait_name in schema.orbitals.iter().flat_map(|orbital| orbital.traits.iter()).filter_map(|t| t.trait_name()) {
        if let Some((home, _)) = next.trait_homes.get(trait_name).filter(|(home, _)| *home != schema.name) {
            return refuse(format!("trait `{trait_name}` is already declared by program '{home}'"));
        }
    }
    let declared = |trait_name: &str, home: &str| refuse(format!("trait `{trait_name}` is already declared by program '{home}'"));
    // Trait name -> the orbital that has it pending, and the program that recorded it.
    let mut pending: HashMap<&str, (&str, &str)> = super::lazy::pending_trait_names(next).map(|(name, orbital, home)| (name, (orbital, home))).collect();
    for page in schema.lazy_pages.iter().flatten() {
        let orbital = page.orbital.as_str();
        for name in page.traits.iter().map(|t| t.name.as_str()) {
            if let Some((_, home)) = pending.insert(name, (orbital, &schema.name)).filter(|(other, _)| *other != orbital) {
                return declared(name, home);
            }
            // A loaded trait of this name is this stub's own only when its orbital of the same name declares it.
            if let Some((home, _)) = next.trait_homes.get(name).filter(|(home, _)| *home != schema.name) {
                let own = next.schemas.get(home).is_some_and(|held| {
                    held.orbitals.iter().any(|o| o.name == orbital && o.traits.iter().any(|t| t.trait_name() == Some(name)))
                });
                if !own {
                    return declared(name, home);
                }
            }
        }
    }
    if pending.is_empty() {
        return Ok(());
    }
    for orbital in &schema.orbitals {
        for name in orbital.traits.iter().filter_map(|t| t.trait_name()) {
            if let Some((_, home)) = pending.get(name).filter(|(other, _)| *other != orbital.name) {
                return declared(name, home);
            }
        }
    }
    Ok(())
}

/// A trait whose body cannot be walked refuses the program: its call sites would be read as absent (EXEC-BOUND-2).
fn unwalkable(trait_name: &str, error: orbital_core_base::serde_walk::WalkError) -> KernelError {
    KernelError::Internal(format!("trait `{trait_name}` could not be walked for its references: {error}"))
}

/// Parse each `tree/fold` declaration the registering schema writes into the snapshot's table, once per text, read
/// from the program as it is held, never written out (G-ORBITAL-CORE-376).
fn register_fold_definitions(
    table: &mut Arc<std::collections::HashMap<String, Arc<orbital_core_base::schema::types::FieldDefinition>>>,
    schema: &OrbitalSchema,
    scanned: &HashMap<*const TraitDefinition, (Arc<TraitDefinition>, Arc<orbital_core_base::schema::TraitScan>)>,
) -> Result<(), KernelError> {
    let mut found: Vec<String> = scanned.values().flat_map(|(_, scan)| scan.folds.iter().cloned()).collect();
    let mut collect = |items: &[Option<&str>]| {
        if let Some(text) = items[4] {
            found.push(text.to_string());
        }
    };
    let mut walked: HashSet<*const TraitDefinition> = HashSet::new();
    orbital_core_base::serde_walk::once(|| {
    for orbital in &schema.orbitals {
        let orbital_core_base::schema::types::Orbital {
            name: _, id: _, uses, expects, spec: _, theme, services, entity, auxiliary_entities, traits, pages, emits, listens,
            exposes, reference, config, os_grants, domain_context, design, types,
        } = orbital;
        macro_rules! fold_in {
            ($part:expr) => {
                orbital_core_base::serde_walk::calls($part, "tree/fold", 5, &mut collect)?
            };
        }
        fold_in!(uses);
        fold_in!(expects);
        fold_in!(theme);
        fold_in!(services);
        fold_in!(entity);
        fold_in!(auxiliary_entities);
        fold_in!(pages);
        fold_in!(emits);
        fold_in!(listens);
        fold_in!(exposes);
        fold_in!(reference);
        fold_in!(config);
        fold_in!(os_grants);
        fold_in!(domain_context);
        fold_in!(design);
        fold_in!(types);
        for trait_ref in traits {
            match trait_ref {
                TraitReference::Inline(def) if scanned.contains_key(&Arc::as_ptr(def)) || !walked.insert(Arc::as_ptr(def)) => {}
                other => fold_in!(other),
            }
        }
    }
    Ok::<(), orbital_core_base::serde_walk::WalkError>(())
    })
    .map_err(|e| KernelError::Internal(e.to_string()))?;
    for text in found {
        if table.contains_key(&text) {
            continue;
        }
        let parsed = orbital_core_eval::evaluator::operators::tree::parse_definition(&text)
            .map_err(|e| KernelError::Internal(e.to_string()))?;
        Arc::make_mut(table).insert(text, parsed);
    }
    Ok(())
}

#[cfg(all(test, feature = "std", not(target_arch = "wasm32")))]
mod link_at_load_tests {
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use crate::kernel::{KernelError, RuntimeKernel};
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_base::json_value::from_json_value;
    use orbital_core_base::schema::TraitReference;
    use serde_json::json;
    use std::sync::Arc;

    fn rail(name: &str, event: &str) -> serde_json::Value {
        json!({
            "name": name,
            "linkedEntity": "Thing",
            "listens": [{ "event": "SAVED", "triggers": event, "triggersId": "evt_open", "key": "@payload.id" }],
            "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "events": [{ "key": event, "name": "OPEN", "id": "evt_open" }],
                "transitions": [{ "from": "idle", "to": "idle", "event": event, "eventId": "evt_open", "effects": [] }]
            }
        })
    }

    fn program(traits: Vec<serde_json::Value>) -> orbital_core_base::schema::types::OrbitalSchema {
        from_json_value(&json!({ "name": "app", "typeContractVersion": 1, "orbitals": [{
            "name": "Things",
            "entity": { "name": "Thing", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": traits, "pages": [] }] }))
        .unwrap()
    }

    fn kernel() -> Arc<RuntimeKernel> {
        RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, crate::support::config())
    }

    fn registered(traits: Vec<serde_json::Value>) -> Result<serde_json::Value, KernelError> {
        let kernel = kernel();
        kernel.register_schema(program(traits))?;
        let schema = kernel.registered_schema("app").expect("registered");
        assert!(schema.orbitals.iter().flat_map(|o| &o.traits).all(|t| matches!(t, TraitReference::Inline(_))), "no bound reference outlives registration");
        Ok(serde_json::to_value(&*schema).unwrap())
    }

    /// EXEC-LOAD-4: a program holding one body bound twice registers as its flat twin.
    #[test]
    fn a_bound_program_registers_as_its_flat_twin() {
        let bound = registered(vec![
            json!({ "body": rail("Rail", "OPEN"), "binding": { "name": "First" } }),
            json!({ "body": rail("Rail", "OPEN"), "binding": { "name": "Second", "events": { "OPEN": "ADD" } } }),
        ])
        .expect("bound program registers");
        let flat = registered(vec![rail("First", "OPEN"), rail("Second", "ADD")]).expect("flat program registers");
        assert_eq!(bound, flat);
    }

    #[test]
    fn edge_a_binding_dropping_a_keyed_listens_key_refuses_the_program() {
        let refused = registered(vec![json!({ "body": rail("Rail", "OPEN"), "binding": { "name": "First", "listens": [{ "event": "SAVED", "triggers": "OPEN" }] } })]);
        assert!(matches!(refused, Err(KernelError::LinkFailed(_))), "{refused:?}");
    }
}
