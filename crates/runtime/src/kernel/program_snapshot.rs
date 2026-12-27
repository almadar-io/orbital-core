//! The registered program as one immutable value (P-058 W15): a registration builds the next snapshot from the current
//! one and publishes it whole, once, at its end; a registration refused part way publishes nothing. A reader takes the
//! current snapshot and reads every table of it from the same registration.

use super::*;
use orbital_core_base::schema::types::{PageDefinition, ServerListen};
use orbital_core_base::ir::types::DeclaredShape;
use orbital_core_base::inbound::InboundRoute;

/// The slot holding the program's current snapshot, shared by design with every kernel of the program.
pub(crate) type ProgramSlot = Arc<RwLock<Arc<ProgramSnapshot>>>;

type SealedEmitFields = HashMap<String, HashMap<String, Vec<(String, String)>>>;
type RowEmitSites = HashMap<String, HashMap<String, Vec<super::row_gate::RowSite>>>;
type RowFrameSites = HashMap<String, Vec<super::row_gate::RowSite>>;
type PayloadShapes = HashMap<String, HashMap<usize, (orbital_core_base::schema::types::PayloadField, crate::payload_validation::FieldShape)>>;

/// Every table the registration of the program builds, and the caches derived from them (dropped with the snapshot).
#[derive(Default)]
pub(crate) struct ProgramSnapshot {
    /// Each registered program by name (EXEC-DIST-5).
    pub(crate) schemas: Arc<HashMap<String, Arc<OrbitalSchema>>>,
    /// The inbound hook handlers by event (EXEC-INBOUND-1), set at publish.
    pub(crate) inbound_events: Arc<HashMap<String, Vec<InboundRoute>>>,
    /// Trait name to the schema and orbital index that declare it.
    pub(crate) trait_homes: Arc<HashMap<String, (String, usize)>>,
    /// The traits the client's program leaves out (EXEC-ENDPOINT-5): those of orbitals whose every page is a protocol
    /// endpoint, but one a route page lists.
    pub(crate) endpoint_traits: Arc<HashSet<String>>,
    /// The traits the program session steps: `stepOwner` where a trait states it, else the traits mounted on a `boot` endpoint
    /// and on no other page (EXEC-DIST-9, EXEC-OWNER-1).
    pub(crate) boot_traits: Arc<HashSet<String>>,
    /// Each trait's owner class (EXEC-BOUND-9), set at publish.
    pub(crate) owner_classes: Arc<HashMap<String, super::owners::OwnerClass>>,
    /// The traits listed on, or embedded by a trait listed on, an `http` endpoint page or a route page that admits the
    /// anonymous viewer.
    pub(crate) visitor_traits: Arc<HashSet<String>>,
    /// Every entity access each trait's steps may perform, set at publish.
    pub(crate) step_accesses: Arc<Vec<super::owners::StepAccess>>,
    /// The traits mounted on a server endpoint and on no client page (EXEC-CONC-10).
    pub(crate) server_endpoint_traits: Arc<HashSet<String>>,
    /// The traits listed on, or embedded by a trait listed on, any protocol endpoint page (EXEC-ENDPOINT-3).
    pub(crate) endpoint_mounted_traits: Arc<HashSet<String>>,
    /// The traits listed on, or embedded by a trait listed on, any page.
    pub(crate) page_listed_traits: Arc<HashSet<String>>,
    pub(crate) trait_definitions: Arc<HashMap<String, Arc<TraitDefinition>>>,
    /// The traits with an interval or cron tick that names the states it runs in (EXEC-TICK-1).
    pub(crate) state_ticks: Arc<super::deadlines::StateTicks>,
    /// Each trait's embedded children (`@trait.X`), read once when it registers.
    pub(crate) embedded_trait_refs: Arc<HashMap<String, Arc<Vec<String>>>>,
    /// The traits whose own config or state machine reads `@callsitePayload`, read once when each registers.
    pub(crate) callsite_readers: Arc<HashSet<String>>,
    /// Every registered inline entity definition, additive across registrations.
    pub(crate) entity_definitions: Arc<HashMap<String, Arc<EntityDefinition>>>,
    /// Every `tree/fold` declaration the registered programs write, parsed once when each registered, by its text.
    pub(crate) fold_definitions: Arc<HashMap<String, Arc<orbital_core_base::schema::types::FieldDefinition>>>,
    /// Each entity type's declared field defaults as one object.
    pub(crate) entity_defaults: Arc<HashMap<String, SharedEntity>>,
    /// The entities' access directives, read by the write and the read side alike.
    pub(crate) entity_policies: Arc<EntityAccessTable>,
    /// Each entity's one relation field to the `[identity]` entity, which `@held` reads a viewer's memberships through.
    pub(crate) identity_fields: Arc<HashMap<String, String>>,
    /// Some entity's `@read` names `@held`: judging a row that leaves reads another stored record, so it may wait.
    pub(crate) read_by_membership: bool,
    /// Inverse of every registered trait's embeds (§158), rebuilt over the whole trait set.
    pub(crate) embed_index: Arc<EmbedIndex>,
    /// Per emitting trait and event, the payload fields its contract declares sealed, with the sealed type's name.
    pub(crate) sealed_emit_fields: Arc<SealedEmitFields>,
    /// Per emitting trait and event, where the payload its contract declares holds rows.
    pub(crate) row_emit_sites: Arc<RowEmitSites>,
    /// Per trait, where its linked entity's frame fields hold rows.
    pub(crate) row_frame_sites: Arc<RowFrameSites>,
    /// The listens of the orbitals a client program leaves out (EXEC-DIST-2).
    pub(crate) server_listens: Arc<Vec<ServerListen>>,
    /// The operator sites the registered programs carry (`_metadata.operatorSites`), additive across registrations: what
    /// places an effect on a kernel with no operator table (a browser).
    pub(crate) operator_sites: Arc<std::collections::BTreeMap<String, orbital_core_base::runs_on::RunsOn>>,
    /// The cross-orbital listeners, in first-registration order.
    pub(crate) listeners: Arc<crate::listener::ListenerTable>,
    /// The lazy orbitals not loaded yet, in declaration order (EXEC-LOAD-2).
    pub(super) lazy_pending: Arc<Vec<super::lazy::Stub>>,
    /// The `egress` origins the registered programs declare, unioned: the only hosts the `http` effect may reach.
    pub(crate) egress: Arc<Vec<String>>,
    /// The `os/` grants the registered programs declare, held per orbital.
    pub(crate) os_grants: Arc<OsGrantTable>,
    /// Some registered program declares a `kernel` grant: each step records the position its reads answer from.
    pub(crate) kernel_grants: bool,
    /// Some registered program declares an `[identity]` entity (the `@user.roster` fact), set at publish.
    pub(crate) keeps_roster: bool,
    /// The declared locales, the first registered the default.
    pub(crate) locales: Arc<Vec<String>>,
    /// The merged message catalogs by locale.
    pub(crate) catalogs: Arc<HashMap<String, Arc<HashMap<String, String>>>>,
    /// The theme presets the registered programs carry (`themeDefinitions`, written by `orb` when it compiles a
    /// program; the kernel has no filesystem access at runtime).
    pub(crate) theme_presets: Arc<ThemePresets>,
    /// `@pages`: the app's root nav entries over every registered program.
    pub(crate) nav_pages: NavPages,
    /// Referrer trait -> the embedded children to re-render under its payload (`callsite_capture`).
    pub(crate) capture_children: Arc<HashMap<String, Vec<String>>>,
    /// The unit each placed orbital runs in (`deployment`, EXEC-QUEUE-9).
    pub(crate) placement: Arc<HashMap<String, String>>,
    /// The last registered program's `dispatchKernel`.
    pub(crate) dispatch_kernel: Option<Arc<orbital_core_base::schema::DispatchKernel>>,
    /// `program/self`'s value per registered program, built on first read.
    pub(crate) program_values: RwLock<HashMap<String, (Arc<OrbitalSchema>, Value)>>,
    /// Each entity's declared row shape, built on its first row check.
    pub(crate) row_shapes: RwLock<HashMap<String, Option<Arc<DeclaredShape>>>>,
    /// Each declared payload field's shape by trait, then by the field's place in this program, built on its first check.
    pub(crate) payload_shapes: RwLock<PayloadShapes>,
    /// What makes a stored row of each entity whole, built on its first row check (G-ORBITAL-CORE-376).
    pub(crate) whole_rows: RwLock<HashMap<String, Option<Arc<super::row_intake::WholeRow>>>>,
    /// Each entity's field stamps (its fields' meta), built on its first rendering step.
    pub(crate) field_stamps: RwLock<HashMap<String, Option<Arc<orbital_core_base::language::field_stamp::EntityFieldStamps>>>>,
    /// What the browser can use of the program and the client origin table (EXEC-DIST-8, G-CROSS-959), built on first use.
    pub(super) browser_reads: RwLock<Option<Arc<browser_reads::BrowserFacts>>>,
    /// Each trait's `@config` root with its forwards resolved, built on first use.
    pub(crate) config_defaults: RwLock<HashMap<String, Value>>,
    /// The program's external inputs and readable entities, built on first read (G-ORBITAL-SHELL-RUST-051).
    pub(crate) inputs_reflection: RwLock<Option<Arc<InputsReflection>>>,
    /// Which route page places each browser-run trait (EXEC-QUEUE-15), built on first use.
    pub(super) page_placement: RwLock<Option<Arc<super::cascade::PagePlacement>>>,
    /// `server_listens` by event, each row's declared source and orbital, built on first use.
    pub(super) server_listen_index: RwLock<Option<Arc<super::cascade::ServerListenIndex>>>,
    /// Each trait's emit envelope without an instance key, built on first use per trait.
    pub(super) emit_sources: RwLock<HashMap<String, orbital_core_base::bus_event::BusEventSource>>,
    /// The route pages, built on first use.
    pub(super) route_pages: std::sync::OnceLock<Arc<[super::page_circuit::RoutePage]>>,
}

/// What `program/inputs` reflects of the program, which only a registration changes.
pub(crate) struct InputsReflection {
    pub(crate) external_inputs: Vec<orbital_core_base::external_inputs::ExternalInput>,
    pub(crate) readable_entities: Vec<String>,
}

/// `@pages`, the empty list while no registered program declares a labeled root page (LOLO "Nav entries").
#[derive(Clone)]
pub(crate) struct NavPages(pub(crate) Value);

impl Default for NavPages {
    fn default() -> Self {
        Self(Value::array(Vec::new()))
    }
}

impl ProgramSnapshot {
    /// The program registered under `key` as a value: serialized on the first ask, shared by every later one.
    pub(crate) fn program_value(
        &self,
        key: &str,
        schema: &Arc<OrbitalSchema>,
    ) -> Result<orbital_core_base::value::Value, String> {
        if let Some((held, value)) = self.program_values.read().get(key) {
            if Arc::ptr_eq(held, schema) {
                return Ok(value.clone());
            }
        }
        let value = orbital_core_base::value_serialize::to_value(schema.as_ref()).map_err(|e| e.to_string())?;
        self.program_values.write().insert(key.to_string(), (Arc::clone(schema), value.clone()));
        Ok(value)
    }

    /// The draft a registration builds on: every table of this snapshot, no cache.
    pub(crate) fn next(&self) -> Self {
        Self {
            schemas: Arc::clone(&self.schemas),
            inbound_events: Arc::clone(&self.inbound_events),
            trait_homes: Arc::clone(&self.trait_homes),
            endpoint_traits: Arc::clone(&self.endpoint_traits),
            boot_traits: Arc::clone(&self.boot_traits),
            owner_classes: Arc::clone(&self.owner_classes),
            visitor_traits: Arc::clone(&self.visitor_traits),
            step_accesses: Arc::clone(&self.step_accesses),
            server_endpoint_traits: Arc::clone(&self.server_endpoint_traits),
            endpoint_mounted_traits: Arc::clone(&self.endpoint_mounted_traits),
            page_listed_traits: Arc::clone(&self.page_listed_traits),
            trait_definitions: Arc::clone(&self.trait_definitions),
            state_ticks: Arc::clone(&self.state_ticks),
            embedded_trait_refs: Arc::clone(&self.embedded_trait_refs),
            callsite_readers: Arc::clone(&self.callsite_readers),
            entity_definitions: Arc::clone(&self.entity_definitions),
            fold_definitions: Arc::clone(&self.fold_definitions),
            entity_defaults: Arc::clone(&self.entity_defaults),
            entity_policies: Arc::clone(&self.entity_policies),
            identity_fields: Arc::clone(&self.identity_fields),
            read_by_membership: self.read_by_membership,
            embed_index: Arc::clone(&self.embed_index),
            sealed_emit_fields: Arc::clone(&self.sealed_emit_fields),
            row_emit_sites: Arc::clone(&self.row_emit_sites),
            row_frame_sites: Arc::clone(&self.row_frame_sites),
            server_listens: Arc::clone(&self.server_listens),
            operator_sites: Arc::clone(&self.operator_sites),
            listeners: Arc::clone(&self.listeners),
            lazy_pending: Arc::clone(&self.lazy_pending),
            egress: Arc::clone(&self.egress),
            os_grants: Arc::clone(&self.os_grants),
            kernel_grants: self.kernel_grants,
            keeps_roster: self.keeps_roster,
            locales: Arc::clone(&self.locales),
            catalogs: Arc::clone(&self.catalogs),
            theme_presets: Arc::clone(&self.theme_presets),
            nav_pages: self.nav_pages.clone(),
            capture_children: Arc::clone(&self.capture_children),
            placement: Arc::clone(&self.placement),
            dispatch_kernel: self.dispatch_kernel.clone(),
            program_values: Default::default(),
            row_shapes: Default::default(),
            payload_shapes: Default::default(),
            whole_rows: Default::default(),
            field_stamps: Default::default(),
            browser_reads: Default::default(),
            config_defaults: Default::default(),
            inputs_reflection: Default::default(),
            page_placement: Default::default(),
            server_listen_index: Default::default(),
            emit_sources: Default::default(),
            route_pages: Default::default(),
        }
    }

    /// The trait of `orbital` that takes `event` as an inbound hook, `trait_name`'s alone when it names one.
    pub(super) fn inbound_only_trait(&self, orbital: &str, trait_name: Option<&str>, event: &str) -> Option<&str> {
        self.inbound_events
            .get(event)?
            .iter()
            .find(|route| route.orbital == orbital && trait_name.is_none_or(|named| named == route.trait_name))
            .map(|route| route.trait_name.as_str())
    }

    /// Every inline page of every registered schema, in schema-name order.
    pub(super) fn each_inline_page(&self, mut visit: impl FnMut(&PageDefinition)) {
        self.each_inline_page_of(|_, page| visit(page));
    }

    /// Every inline page with the name of the orbital that declares it.
    pub(super) fn each_inline_page_of(&self, mut visit: impl FnMut(&str, &PageDefinition)) {
        let mut names: Vec<&String> = self.schemas.keys().collect();
        names.sort();
        for name in names {
            for orbital in &self.schemas[name].orbitals {
                orbital.pages.iter().flatten().filter_map(|p| p.as_inline()).for_each(|page| visit(&orbital.name, page));
            }
        }
    }

    /// Every trait reachable from `roots` through `@trait.X` (EXEC-EVAL-9), transitively, in first-met order;
    /// a root appears only when some trait in the walk references it.
    pub(super) fn trait_refs_from(&self, roots: &[String]) -> Vec<String> {
        let mut walked: Vec<String> = roots.to_vec();
        let mut seen: HashSet<String> = walked.iter().cloned().collect();
        let mut referenced: Vec<String> = Vec::new();
        let mut named: HashSet<String> = HashSet::new();
        let mut at = 0;
        while at < walked.len() {
            if let Some(children) = self.embedded_trait_refs.get(walked[at].as_str()).map(Arc::clone) {
                for child in children.iter() {
                    if named.insert(child.clone()) {
                        referenced.push(child.clone());
                    }
                    if seen.insert(child.clone()) {
                        walked.push(child.clone());
                    }
                }
            }
            at += 1;
        }
        referenced
    }

    /// The external inputs every registered program declares.
    pub(super) fn external_inputs(&self) -> Vec<orbital_core_base::external_inputs::ExternalInput> {
        self.reflection().external_inputs.clone()
    }

    /// The persisted entities of every registered program, once, in schema order.
    pub(super) fn readable_entities(&self) -> Vec<String> {
        self.reflection().readable_entities.clone()
    }

    /// Both lists, computed once per snapshot: `next()` starts every registration with none.
    pub(crate) fn reflection(&self) -> Arc<InputsReflection> {
        if let Some(held) = self.inputs_reflection.read().as_ref() {
            return Arc::clone(held);
        }
        let external_inputs = self
            .schemas
            .values()
            .flat_map(|schema| orbital_core_base::external_inputs::external_inputs_of(schema))
            .collect();
        let mut readable_entities: Vec<String> = Vec::new();
        for schema in self.schemas.values() {
            for name in orbital_core_base::external_inputs::readable_entities_of(schema) {
                if !readable_entities.contains(&name) {
                    readable_entities.push(name);
                }
            }
        }
        let built = Arc::new(InputsReflection { external_inputs, readable_entities });
        *self.inputs_reflection.write() = Some(Arc::clone(&built));
        built
    }

    /// The traits route pages list, by name.
    pub(super) fn route_listed_traits(&self) -> HashSet<String> {
        let mut listed = HashSet::new();
        self.each_inline_page(|page| {
            if page.is_route() {
                listed.extend(page.listed_traits().map(str::to_string));
            }
        });
        listed
    }

    /// Every trait a route page places, whatever it handles, plus `lazy_routed` (the traits pending lazy orbitals place),
    /// and every trait those embed through `@trait.X` (a client frame on that page, EXEC-EVAL-9).
    pub(super) fn route_page_traits(&self, lazy_routed: Vec<String>) -> HashSet<String> {
        let mut traits: HashSet<String> = HashSet::new();
        self.each_inline_page(|page| {
            if page.is_route() {
                traits.extend(page.listed_traits().map(str::to_string));
            }
        });
        traits.extend(lazy_routed);
        let roots: Vec<String> = traits.iter().cloned().collect();
        traits.extend(self.trait_refs_from(&roots));
        traits
    }

    /// The traits listed on, or embedded by a trait listed on, a page `on_side` picks and on no other page.
    fn traits_only_on(&self, on_side: impl Fn(&PageDefinition) -> bool) -> HashSet<String> {
        let mut side = HashSet::new();
        let mut other = HashSet::new();
        self.each_inline_page(|page| {
            let listed: Vec<String> = page.listed_traits().map(str::to_string).collect();
            let embedded = self.trait_refs_from(&listed);
            let into = if on_side(page) { &mut side } else { &mut other };
            into.extend(listed.into_iter().chain(embedded));
        });
        side.retain(|name| !other.contains(name));
        side
    }

    /// The traits listed on, or embedded by a trait listed on, a `boot` page and on no other page (EXEC-ENDPOINT-3).
    pub(super) fn boot_only_traits(&self) -> HashSet<String> {
        self.traits_only_on(|page| page.protocol_name() == "boot")
    }

    /// The traits stepped by the program session (EXEC-OWNER-1): a trait's `stepOwner` knob decides first (`program` is in,
    /// `viewer` and `row` are out), and a trait that states none is in when only a `boot` page mounts it.
    pub(super) fn program_owned_traits(&self) -> HashSet<String> {
        use orbital_core_base::schema::types::StepOwner;
        let mut owned = self.boot_only_traits();
        for (name, def) in self.trait_definitions.iter() {
            match def.declared_step_owner() {
                Some(StepOwner::Program) => {
                    owned.insert(name.clone());
                }
                Some(StepOwner::Viewer | StepOwner::Row) => {
                    owned.remove(name);
                }
                None => {}
            }
        }
        owned
    }

    /// The traits listed on, or embedded by a trait listed on, a server endpoint page and on no client page.
    pub(super) fn endpoint_mounted_set(&self) -> HashSet<String> {
        self.traits_listed_on(PageDefinition::serves_on_server)
    }

    /// The traits listed on, or embedded by a trait listed on, any page `on_page` admits.
    pub(super) fn traits_listed_on(&self, on_page: impl Fn(&PageDefinition) -> bool) -> HashSet<String> {
        let mut mounted = HashSet::new();
        self.each_inline_page(|page| {
            if on_page(page) {
                let listed: Vec<String> = page.listed_traits().map(str::to_string).collect();
                mounted.extend(self.trait_refs_from(&listed));
                mounted.extend(listed);
            }
        });
        mounted
    }

    pub(super) fn server_endpoint_only_traits(&self) -> HashSet<String> {
        self.traits_only_on(PageDefinition::serves_on_server)
    }
}

/// A read of one table of the program: the current snapshot's, or a table held apart (a plain executor, a test).
pub(crate) struct TableView<T: ?Sized>(Arc<dyn Fn() -> Arc<T> + Send + Sync>);

impl<T: ?Sized> Clone for TableView<T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<T: ?Sized + Send + Sync + 'static> TableView<T> {
    /// `pick`'s table of whichever snapshot `program` holds when read.
    pub(crate) fn of(program: &ProgramSlot, pick: fn(&ProgramSnapshot) -> &Arc<T>) -> Self {
        let program = Arc::clone(program);
        Self(Arc::new(move || Arc::clone(pick(&program.read()))))
    }

    /// The table `cell` holds when read.
    pub(crate) fn cell(cell: Arc<RwLock<Arc<T>>>) -> Self {
        Self(Arc::new(move || Arc::clone(&cell.read())))
    }

    pub(crate) fn read(&self) -> Arc<T> {
        (self.0)()
    }
}

impl<T: ?Sized> core::fmt::Debug for TableView<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("TableView")
    }
}

impl RuntimeKernel {
    /// The registered program as it stands: every table from one registration.
    pub(crate) fn program(&self) -> Arc<ProgramSnapshot> {
        Arc::clone(&self.registry.program.read())
    }

    fn program_ends(&self) -> bool {
        self.settings.ends_with_opener.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Program data every process reads and none writes: frozen when the program lives as long as the process, so a read
    /// touches no shared counter; counted for a guest's, so closing it frees it.
    pub(super) fn read_only(&self, data: Value) -> Value {
        if self.program_ends() { data } else { data.frozen() }
    }

    /// Make `next` the registered program, whole.
    pub(super) fn publish_program(&self, mut next: ProgramSnapshot) {
        if !self.program_ends() {
            next.nav_pages = NavPages(next.nav_pages.0.frozen());
            next.entity_defaults = Arc::new(
                next.entity_defaults.iter().map(|(name, entity)| (name.clone(), SharedEntity::from_value(entity.to_value().frozen()))).collect(),
            );
        }
        next.keeps_roster = next.schemas.values().any(|schema| orbital_core_base::policy::identity_entity_def(schema).is_some());
        next.owner_classes = Arc::new(self.owner_classes_of(&next));
        next.step_accesses = Arc::new(super::owners::step_accesses_of(&next));
        let mut inbound_events: HashMap<String, Vec<InboundRoute>> = HashMap::new();
        for route in next.schemas.values().flat_map(|schema| orbital_core_base::inbound::inbound_routes_of(schema)) {
            inbound_events.entry(route.event.clone()).or_default().push(route);
        }
        next.inbound_events = Arc::new(inbound_events);
        *self.registry.program.write() = Arc::new(next);
        self.program_memo.forget_plans();
    }

    /// Take `published` as this kernel's program as it stands: a fork's program is its template's, so what the
    /// registration derived (owner classes, defaults, pages) is shared and nothing is derived again.
    pub(super) fn adopt_program(&self, published: &ProgramSnapshot) {
        *self.registry.program.write() = Arc::new(published.next());
    }
}

#[cfg(test)]
mod next_copy_tests {
    use super::*;

    #[test]
    fn the_next_draft_keeps_every_table_of_the_snapshot() {
        let held = ProgramSnapshot {
            kernel_grants: true,
            keeps_roster: true,
            read_by_membership: true,
            nav_pages: NavPages(Value::array(vec![Value::Null])),
            dispatch_kernel: Some(Arc::new(Default::default())),
            ..ProgramSnapshot::default()
        };
        let ProgramSnapshot {
            schemas,
            inbound_events,
            trait_homes,
            endpoint_traits,
            boot_traits,
            owner_classes,
            visitor_traits,
            step_accesses,
            server_endpoint_traits,
            endpoint_mounted_traits,
            page_listed_traits,
            trait_definitions,
            state_ticks,
            embedded_trait_refs,
            callsite_readers,
            entity_definitions,
            fold_definitions,
            entity_defaults,
            entity_policies,
            identity_fields,
            read_by_membership,
            embed_index,
            sealed_emit_fields,
            row_emit_sites,
            row_frame_sites,
            server_listens,
            operator_sites,
            listeners,
            lazy_pending,
            egress,
            os_grants,
            kernel_grants,
            keeps_roster,
            locales,
            catalogs,
            theme_presets,
            nav_pages,
            capture_children,
            placement,
            dispatch_kernel,
            // Caches: a draft starts with none.
            program_values: _,
            row_shapes: _,
            payload_shapes: _,
            whole_rows: _,
            field_stamps: _,
            browser_reads: _,
            config_defaults: _,
            inputs_reflection: _,
            page_placement: _,
            server_listen_index: _,
            emit_sources: _,
            route_pages: _,
        } = held.next();

        assert!(Arc::ptr_eq(&schemas, &held.schemas));
        assert!(Arc::ptr_eq(&inbound_events, &held.inbound_events));
        assert!(Arc::ptr_eq(&trait_homes, &held.trait_homes));
        assert!(Arc::ptr_eq(&endpoint_traits, &held.endpoint_traits));
        assert!(Arc::ptr_eq(&boot_traits, &held.boot_traits));
        assert!(Arc::ptr_eq(&owner_classes, &held.owner_classes));
        assert!(Arc::ptr_eq(&visitor_traits, &held.visitor_traits));
        assert!(Arc::ptr_eq(&step_accesses, &held.step_accesses));
        assert!(Arc::ptr_eq(&server_endpoint_traits, &held.server_endpoint_traits));
        assert!(Arc::ptr_eq(&endpoint_mounted_traits, &held.endpoint_mounted_traits));
        assert!(Arc::ptr_eq(&page_listed_traits, &held.page_listed_traits));
        assert!(Arc::ptr_eq(&trait_definitions, &held.trait_definitions));
        assert!(Arc::ptr_eq(&state_ticks, &held.state_ticks));
        assert!(Arc::ptr_eq(&embedded_trait_refs, &held.embedded_trait_refs));
        assert!(Arc::ptr_eq(&callsite_readers, &held.callsite_readers));
        assert!(Arc::ptr_eq(&entity_definitions, &held.entity_definitions));
        assert!(Arc::ptr_eq(&fold_definitions, &held.fold_definitions));
        assert!(Arc::ptr_eq(&entity_defaults, &held.entity_defaults));
        assert!(Arc::ptr_eq(&entity_policies, &held.entity_policies));
        assert!(Arc::ptr_eq(&identity_fields, &held.identity_fields));
        assert_eq!(read_by_membership, held.read_by_membership);
        assert!(Arc::ptr_eq(&embed_index, &held.embed_index));
        assert!(Arc::ptr_eq(&sealed_emit_fields, &held.sealed_emit_fields));
        assert!(Arc::ptr_eq(&row_emit_sites, &held.row_emit_sites));
        assert!(Arc::ptr_eq(&row_frame_sites, &held.row_frame_sites));
        assert!(Arc::ptr_eq(&server_listens, &held.server_listens));
        assert!(Arc::ptr_eq(&operator_sites, &held.operator_sites));
        assert!(Arc::ptr_eq(&listeners, &held.listeners));
        assert!(Arc::ptr_eq(&lazy_pending, &held.lazy_pending));
        assert!(Arc::ptr_eq(&egress, &held.egress));
        assert!(Arc::ptr_eq(&os_grants, &held.os_grants));
        assert_eq!(kernel_grants, held.kernel_grants);
        assert_eq!(keeps_roster, held.keeps_roster);
        assert!(Arc::ptr_eq(&locales, &held.locales));
        assert!(Arc::ptr_eq(&catalogs, &held.catalogs));
        assert!(Arc::ptr_eq(&theme_presets, &held.theme_presets));
        assert_eq!(nav_pages.0, held.nav_pages.0);
        assert!(Arc::ptr_eq(&capture_children, &held.capture_children));
        assert!(Arc::ptr_eq(&placement, &held.placement));
        assert!(matches!((&dispatch_kernel, &held.dispatch_kernel), (Some(copy), Some(held)) if Arc::ptr_eq(copy, held)));
    }
}
