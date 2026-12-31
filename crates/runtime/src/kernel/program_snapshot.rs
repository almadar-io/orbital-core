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
type PayloadShapes = HashMap<String, HashMap<usize, std::sync::OnceLock<crate::payload_validation::FieldShape>>>;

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
    /// The line that chose each trait's owner class, for its hops; a trait no line places has none.
    pub(crate) owner_lines: Arc<HashMap<String, super::hop::OwnerLine>>,
    /// The traits listed on, or embedded by a trait listed on, an `http` endpoint page or a route page that admits the
    /// anonymous viewer.
    pub(crate) visitor_traits: Arc<HashSet<String>>,
    /// Every entity access each trait's steps may perform, set at publish.
    pub(crate) step_accesses: Arc<Vec<super::owners::StepAccess>>,
    /// The traits mounted on a server endpoint and on no client page (EXEC-CONC-10).
    pub(crate) server_endpoint_traits: Arc<HashSet<String>>,
    /// The keyed traits whose rows are each a process of their own, set at publish.
    pub(crate) row_process_traits: Arc<HashSet<String>>,
    /// What names the process of each trait's instances (EXEC-CONC-15), set at publish.
    pub(crate) row_owners: Arc<HashMap<String, Arc<str>>>,
    /// The traits listed on, or embedded by a trait listed on, any protocol endpoint page (EXEC-ENDPOINT-3).
    pub(crate) endpoint_mounted_traits: Arc<HashSet<String>>,
    /// The traits listed on, or embedded by a trait listed on, any page.
    pub(crate) page_listed_traits: Arc<HashSet<String>>,
    pub(crate) trait_definitions: Arc<HashMap<String, Arc<TraitDefinition>>>,
    /// The traits with an interval or cron tick that names the states it runs in (EXEC-TICK-1).
    pub(crate) state_ticks: Arc<super::deadlines::StateTicks>,
    /// Each trait's embedded children (`@trait.X`), read once when it registers; a pending lazy trait's are the ones its
    /// stub records, replaced when its orbital loads.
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
    /// How many registrations this program has taken.
    pub(crate) registrations: u64,
    /// `registrations` when a whole program was last registered: every store call asked before it is ended.
    pub(crate) program_registered: u64,
    /// `registrations` when each orbital was last registered: its store driver answers no ask made before it.
    pub(crate) orbital_registered: Arc<HashMap<String, u64>>,
    /// `server_listens` by event, each row's declared source and orbital, set at publish.
    pub(super) server_listen_index: Arc<super::cascade::ServerListenIndex>,
    /// What these tables derive, shared with every fork of the program.
    pub(crate) facts: Arc<LoadFacts>,
    /// The route pages, built on first use.
    pub(super) route_pages: std::sync::OnceLock<super::page_circuit::RoutePages>,
    /// Set once another snapshot took this one's place in the slot.
    pub(super) superseded: core::sync::atomic::AtomicBool,
}

impl ProgramSnapshot {
    pub(crate) fn is_superseded(&self) -> bool {
        self.superseded.load(core::sync::atomic::Ordering::Acquire)
    }

    pub(crate) fn driver_registration(&self, driver: &str) -> super::store_park::Registration {
        super::store_park::Registration { program: self.program_registered, driver: self.orbital_registered.get(driver).copied().unwrap_or(0) }
    }
}

/// One fact per name the program declares. The names are fixed at publish, so a read takes no lock.
pub(crate) type PerName<V> = HashMap<String, std::sync::OnceLock<V>>;

fn per_name<V>(names: impl Iterator<Item = String>) -> PerName<V> {
    names.map(|name| (name, std::sync::OnceLock::new())).collect()
}

/// The facts one registration's tables derive, each built once on first read.
#[derive(Default)]
pub(crate) struct LoadFacts {
    /// `program/self`'s value per registered program.
    pub(crate) program_values: PerName<Value>,
    /// Each entity's declared row shape.
    pub(crate) row_shapes: PerName<Option<Arc<DeclaredShape>>>,
    /// Each declared payload field's shape by trait, then by the field's place in this program.
    pub(crate) payload_shapes: PayloadShapes,
    /// What makes a stored row of each entity whole (G-ORBITAL-CORE-376).
    pub(crate) whole_rows: PerName<Option<Arc<super::row_intake::WholeRow>>>,
    /// Each entity's field stamps (its fields' meta).
    pub(crate) field_stamps: PerName<Option<Arc<orbital_core_base::language::field_stamp::EntityFieldStamps>>>,
    /// What the browser can use of the program and the client origin table (EXEC-DIST-8, G-CROSS-959).
    pub(super) browser_reads: std::sync::OnceLock<Arc<browser_reads::BrowserFacts>>,
    /// The traits that touch browser-stored rows, built when a page with a browser store first asks.
    pub(super) store_traits: std::sync::OnceLock<Result<HashSet<String>, String>>,
    own: std::sync::OnceLock<Arc<orbital_core_base::client_origin::OwnByTrait>>,
    /// The same of the program this one replaced: a definition both hold is not read again.
    held_own: Option<Arc<orbital_core_base::client_origin::OwnByTrait>>,
    /// The steps that need a server, built when a page with no server first asks ([`super::RuntimeKernel::needs_server`]).
    pub(super) server_steps: std::sync::OnceLock<HashMap<String, HashSet<String>>>,
    /// Each trait's `@config` root with its forwards resolved.
    pub(crate) config_defaults: PerName<Value>,
    /// The program's external inputs and readable entities (G-ORBITAL-SHELL-RUST-051).
    pub(crate) inputs_reflection: std::sync::OnceLock<Arc<InputsReflection>>,
    /// Which route page places each browser-run trait (EXEC-QUEUE-15).
    pub(super) page_placement: std::sync::OnceLock<Arc<super::cascade::PagePlacement>>,
    /// Each trait's emit envelope without an instance key.
    pub(super) emit_sources: PerName<orbital_core_base::bus_event::BusEventSource>,
    /// The fingerprint of each trait's definition, which a trace item names.
    pub(super) fingerprints: PerName<String>,
}

impl LoadFacts {
    /// The fingerprint of `def`, the definition of `trait_name`: serialized and hashed for the first trace item that names it.
    pub(super) fn fingerprint(&self, trait_name: &str, def: &TraitDefinition) -> String {
        let build = || orbital_core_base::schema::trait_execution_fingerprint(def).expect("registered trait definition serializes");
        self.fingerprints.get(trait_name).map_or_else(build, |slot| slot.get_or_init(build).clone())
    }

    /// The empty slots for every name `program` declares.
    fn over(program: &ProgramSnapshot) -> Self {
        let entities = || program.entity_definitions.keys().cloned();
        let traits = || program.trait_definitions.keys().cloned();
        let payload_shapes = program
            .trait_definitions
            .iter()
            .map(|(name, def)| {
                let events = def.state_machine.events.iter().flat_map(|events| events.iter()).filter_map(|event| event.payload_schema.as_deref());
                let emits = def.emits.iter().flat_map(|emits| emits.iter()).filter_map(|emit| emit.payload_schema.as_deref());
                let fields = events
                    .flat_map(|schema| schema.iter())
                    .chain(emits.flat_map(|schema| schema.iter()))
                    .map(|field| (field as *const orbital_core_base::schema::types::PayloadField as usize, std::sync::OnceLock::new()))
                    .collect();
                (name.clone(), fields)
            })
            .collect();
        Self {
            program_values: per_name(program.schemas.keys().cloned()),
            row_shapes: per_name(entities()),
            payload_shapes,
            whole_rows: per_name(entities()),
            field_stamps: per_name(entities()),
            config_defaults: per_name(traits()),
            emit_sources: per_name(traits()),
            fingerprints: per_name(traits()),
            ..Self::default()
        }
    }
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
    /// What each trait's definition says on its own; `residence` is this program's.
    pub(super) fn own_facts(&self, residence: &orbital_core_base::runs_on::Residence) -> &orbital_core_base::client_origin::OwnByTrait {
        self.facts.own.get_or_init(|| Arc::new(orbital_core_base::client_origin::OwnByTrait::of(&self.trait_definitions, residence, self.facts.held_own.as_deref())))
    }

    /// The program registered under `key` as a value: serialized on the first ask, shared by every later one.
    pub(crate) fn program_value(
        &self,
        key: &str,
        schema: &Arc<OrbitalSchema>,
    ) -> Result<orbital_core_base::value::Value, String> {
        // Kept only for the schema this snapshot holds under `key`: another one is serialized for itself.
        let slot = self.facts.program_values.get(key).filter(|_| self.schemas.get(key).is_some_and(|held| Arc::ptr_eq(held, schema)));
        if let Some(value) = slot.and_then(|slot| slot.get()) {
            return Ok(value.clone());
        }
        let value = orbital_core_base::value_serialize::to_value(schema.as_ref()).map_err(|e| e.to_string())?;
        if let Some(slot) = slot {
            return Ok(slot.get_or_init(|| value).clone());
        }
        Ok(value)
    }

    /// The draft a registration builds on: every table of this snapshot, no derived fact.
    pub(crate) fn next(&self) -> Self {
        self.next_with(Default::default())
    }

    fn next_with(&self, facts: Arc<LoadFacts>) -> Self {
        Self {
            schemas: Arc::clone(&self.schemas),
            inbound_events: Arc::clone(&self.inbound_events),
            trait_homes: Arc::clone(&self.trait_homes),
            endpoint_traits: Arc::clone(&self.endpoint_traits),
            boot_traits: Arc::clone(&self.boot_traits),
            owner_classes: Arc::clone(&self.owner_classes),
            owner_lines: Arc::clone(&self.owner_lines),
            visitor_traits: Arc::clone(&self.visitor_traits),
            step_accesses: Arc::clone(&self.step_accesses),
            server_endpoint_traits: Arc::clone(&self.server_endpoint_traits),
            row_process_traits: Arc::clone(&self.row_process_traits),
            row_owners: Arc::clone(&self.row_owners),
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
            registrations: self.registrations,
            program_registered: self.program_registered,
            orbital_registered: Arc::clone(&self.orbital_registered),
            server_listen_index: Arc::clone(&self.server_listen_index),
            facts,
            route_pages: Default::default(),
            superseded: Default::default(),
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
        orbital_core_base::schema::trait_refs_from(roots, |name| self.embedded_trait_refs.get(name).map(|children| children.as_slice()))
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
        Arc::clone(self.facts.inputs_reflection.get_or_init(|| Arc::new(self.build_reflection())))
    }

    fn build_reflection(&self) -> InputsReflection {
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
        InputsReflection { external_inputs, readable_entities }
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
    pub(super) fn publish_program(&self, next: ProgramSnapshot) {
        self.publish_after(next, |_| {});
    }

    /// [`Self::publish_program`], running `before` on the finished program while no turn can see it: what `before` sends
    /// is in its owner's mailbox ahead of anything the program lets a turn do.
    pub(super) fn publish_after(&self, mut next: ProgramSnapshot, before: impl FnOnce(&Arc<ProgramSnapshot>)) {
        if !self.program_ends() {
            next.nav_pages = NavPages(next.nav_pages.0.frozen());
            next.entity_defaults = Arc::new(
                next.entity_defaults.iter().map(|(name, entity)| (name.clone(), SharedEntity::from_value(entity.to_value().frozen()))).collect(),
            );
        }
        next.keeps_roster = next.schemas.values().any(|schema| orbital_core_base::policy::identity_entity_def(schema).is_some());
        let (owner_classes, owner_lines) = self.owner_classes_of(&next);
        next.owner_classes = Arc::new(owner_classes);
        next.owner_lines = Arc::new(owner_lines);
        next.row_process_traits = Arc::new(self.row_process_traits_of(&next));
        next.row_owners = Arc::new(super::keyed_rows::row_owners_of(&next));
        next.step_accesses = Arc::new(super::owners::step_accesses_of(&next));
        let mut inbound_events: HashMap<String, Vec<InboundRoute>> = HashMap::new();
        for route in next.schemas.values().flat_map(|schema| orbital_core_base::inbound::inbound_routes_of(schema)) {
            inbound_events.entry(route.event.clone()).or_default().push(route);
        }
        next.inbound_events = Arc::new(inbound_events);
        next.server_listen_index = Arc::new(super::cascade::server_listen_index_of(&next.server_listens));
        let mut facts = LoadFacts::over(&next);
        let replaced = self.program();
        facts.held_own = replaced.facts.own.get().or(replaced.facts.held_own.as_ref()).cloned();
        next.facts = Arc::new(facts);
        let next = Arc::new(next);
        before(&next);
        self.replace_program(next);
        self.program_memo.forget_plans();
        self.memo_fronts.iter().filter_map(std::sync::OnceLock::get).for_each(|front| front.forget_plans());
    }

    /// Swap `next` into the slot, then mark the snapshot it replaced, so a turn holding that one reads again.
    fn replace_program(&self, next: Arc<ProgramSnapshot>) {
        let replaced = core::mem::replace(&mut *self.registry.program.write(), next);
        replaced.superseded.store(true, core::sync::atomic::Ordering::Release);
    }

    /// Take `published` as this kernel's program as it stands: a fork's program is its template's, so what the
    /// registration derived (owner classes, defaults, pages) is shared and nothing is derived again.
    pub(super) fn adopt_program(&self, published: &ProgramSnapshot) {
        self.replace_program(Arc::new(published.next_with(Arc::clone(&published.facts))));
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
            registrations: 2,
            program_registered: 1,
            ..ProgramSnapshot::default()
        };
        let ProgramSnapshot {
            schemas,
            inbound_events,
            trait_homes,
            endpoint_traits,
            boot_traits,
            owner_classes,
            owner_lines,
            visitor_traits,
            step_accesses,
            server_endpoint_traits,
            row_process_traits,
            row_owners,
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
            registrations,
            program_registered,
            orbital_registered,
            server_listen_index,
            // Derived facts: a draft starts with none.
            facts: _,
            route_pages: _,
            superseded: _,
        } = held.next();

        assert!(Arc::ptr_eq(&server_listen_index, &held.server_listen_index));
        assert!(Arc::ptr_eq(&schemas, &held.schemas));
        assert!(Arc::ptr_eq(&inbound_events, &held.inbound_events));
        assert!(Arc::ptr_eq(&trait_homes, &held.trait_homes));
        assert!(Arc::ptr_eq(&endpoint_traits, &held.endpoint_traits));
        assert!(Arc::ptr_eq(&boot_traits, &held.boot_traits));
        assert!(Arc::ptr_eq(&owner_classes, &held.owner_classes));
        assert!(Arc::ptr_eq(&owner_lines, &held.owner_lines));
        assert!(Arc::ptr_eq(&visitor_traits, &held.visitor_traits));
        assert!(Arc::ptr_eq(&step_accesses, &held.step_accesses));
        assert!(Arc::ptr_eq(&server_endpoint_traits, &held.server_endpoint_traits));
        assert!(Arc::ptr_eq(&row_process_traits, &held.row_process_traits));
        assert!(Arc::ptr_eq(&row_owners, &held.row_owners));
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
        assert_eq!((registrations, program_registered), (held.registrations, held.program_registered));
        assert!(Arc::ptr_eq(&orbital_registered, &held.orbital_registered));
        assert!(Arc::ptr_eq(&locales, &held.locales));
        assert!(Arc::ptr_eq(&catalogs, &held.catalogs));
        assert!(Arc::ptr_eq(&theme_presets, &held.theme_presets));
        assert_eq!(nav_pages.0, held.nav_pages.0);
        assert!(Arc::ptr_eq(&capture_children, &held.capture_children));
        assert!(Arc::ptr_eq(&placement, &held.placement));
        assert!(matches!((&dispatch_kernel, &held.dispatch_kernel), (Some(copy), Some(held)) if Arc::ptr_eq(copy, held)));
    }
}
