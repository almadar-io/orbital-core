//! The registered program as one immutable value (P-058 W15): a registration builds the next snapshot from the current
//! one and publishes it whole, once, at its end; a registration refused part way publishes nothing. A reader takes the
//! current snapshot and reads every table of it from the same registration.

use super::*;
use orbital_core_base::schema::types::ServerListen;
use orbital_core_base::ir::types::DeclaredShape;

/// The slot holding the program's current snapshot, shared by design with every kernel of the program.
pub(crate) type ProgramSlot = Arc<RwLock<Arc<ProgramSnapshot>>>;

/// Every table the registration of the program builds, and the caches derived from them (dropped with the snapshot).
#[derive(Default)]
pub(crate) struct ProgramSnapshot {
    /// Each registered program by name (EXEC-DIST-5).
    pub(crate) schemas: Arc<HashMap<String, Arc<OrbitalSchema>>>,
    /// Trait name to the schema and orbital index that declare it.
    pub(crate) trait_homes: Arc<HashMap<String, (String, usize)>>,
    /// The traits of orbitals whose every page is a protocol endpoint (EXEC-ENDPOINT-5).
    pub(crate) endpoint_traits: Arc<HashSet<String>>,
    /// The traits mounted on a `boot` endpoint and on no other page (EXEC-DIST-9).
    pub(crate) boot_traits: Arc<HashSet<String>>,
    /// The traits mounted on a server endpoint and on no client page (EXEC-CONC-10).
    pub(crate) server_endpoint_traits: Arc<HashSet<String>>,
    pub(crate) trait_definitions: Arc<HashMap<String, Arc<TraitDefinition>>>,
    /// Each trait's embedded children (`@trait.X`), read once when it registers.
    pub(crate) embedded_trait_refs: Arc<HashMap<String, Arc<Vec<String>>>>,
    /// Every registered inline entity definition, additive across registrations.
    pub(crate) entity_definitions: Arc<HashMap<String, Arc<EntityDefinition>>>,
    /// Each entity type's declared field defaults as one object.
    pub(crate) entity_defaults: Arc<HashMap<String, SharedEntity>>,
    /// The entities' access directives, read by the write and the read side alike.
    pub(crate) entity_policies: Arc<EntityAccessTable>,
    /// Each entity's one relation field to the `[identity]` entity, which `@held` reads a viewer's memberships through.
    pub(crate) identity_fields: Arc<HashMap<String, String>>,
    /// Inverse of every registered trait's embeds (§158), rebuilt over the whole trait set.
    pub(crate) embed_index: Arc<EmbedIndex>,
    /// Per emitting trait and event, the payload fields its contract declares sealed, with the sealed type's name.
    pub(crate) sealed_emit_fields: Arc<HashMap<String, HashMap<String, Vec<(String, String)>>>>,
    /// The listens of the orbitals a client program leaves out (EXEC-DIST-2).
    pub(crate) server_listens: Arc<Vec<ServerListen>>,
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
    /// Each entity's field stamps (its fields' meta), built on its first rendering step.
    pub(crate) field_stamps: RwLock<HashMap<String, Option<Arc<orbital_core_base::language::field_stamp::EntityFieldStamps>>>>,
    /// What the browser can use of the program and the client origin table (EXEC-DIST-8, G-CROSS-959), built on first use.
    pub(super) browser_reads: RwLock<Option<Arc<browser_reads::BrowserFacts>>>,
    /// Each trait's `@config` root with its forwards resolved, built on first use.
    pub(crate) config_defaults: RwLock<HashMap<String, Value>>,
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
    /// The draft a registration builds on: every table of this snapshot, no cache.
    pub(crate) fn next(&self) -> Self {
        Self {
            schemas: Arc::clone(&self.schemas),
            trait_homes: Arc::clone(&self.trait_homes),
            endpoint_traits: Arc::clone(&self.endpoint_traits),
            boot_traits: Arc::clone(&self.boot_traits),
            server_endpoint_traits: Arc::clone(&self.server_endpoint_traits),
            trait_definitions: Arc::clone(&self.trait_definitions),
            embedded_trait_refs: Arc::clone(&self.embedded_trait_refs),
            entity_definitions: Arc::clone(&self.entity_definitions),
            entity_defaults: Arc::clone(&self.entity_defaults),
            entity_policies: Arc::clone(&self.entity_policies),
            identity_fields: Arc::clone(&self.identity_fields),
            embed_index: Arc::clone(&self.embed_index),
            sealed_emit_fields: Arc::clone(&self.sealed_emit_fields),
            server_listens: Arc::clone(&self.server_listens),
            listeners: Arc::clone(&self.listeners),
            lazy_pending: Arc::clone(&self.lazy_pending),
            egress: Arc::clone(&self.egress),
            os_grants: Arc::clone(&self.os_grants),
            kernel_grants: self.kernel_grants,
            locales: Arc::clone(&self.locales),
            catalogs: Arc::clone(&self.catalogs),
            theme_presets: Arc::clone(&self.theme_presets),
            nav_pages: self.nav_pages.clone(),
            capture_children: Arc::clone(&self.capture_children),
            placement: Arc::clone(&self.placement),
            dispatch_kernel: self.dispatch_kernel.clone(),
            ..Self::default()
        }
    }

    /// Every inline page of every registered schema, in schema-name order.
    pub(super) fn each_inline_page(&self, mut visit: impl FnMut(&orbital_core_base::schema::types::PageDefinition)) {
        self.each_inline_page_of(|_, page| visit(page));
    }

    /// Every inline page with the name of the orbital that declares it.
    pub(super) fn each_inline_page_of(&self, mut visit: impl FnMut(&str, &orbital_core_base::schema::types::PageDefinition)) {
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
        self.schemas.values().flat_map(|schema| orbital_core_base::external_inputs::external_inputs_of(schema)).collect()
    }

    /// Every trait a route page places, whatever it handles, plus `lazy_routed` (the traits pending lazy orbitals place),
    /// and every trait those embed through `@trait.X` (a client frame on that page, EXEC-EVAL-9).
    pub(super) fn route_page_traits(&self, lazy_routed: Vec<String>) -> HashSet<String> {
        let mut traits: HashSet<String> = HashSet::new();
        self.each_inline_page(|page| {
            if page.is_route() {
                traits.extend(page.traits.iter().flatten().filter_map(|t| t.trait_name()).map(str::to_string));
            }
        });
        traits.extend(lazy_routed);
        let roots: Vec<String> = traits.iter().cloned().collect();
        traits.extend(self.trait_refs_from(&roots));
        traits
    }

    /// The traits listed on, or embedded by a trait listed on, a page `on_side` picks and on no other page.
    fn traits_only_on(&self, on_side: impl Fn(&orbital_core_base::schema::types::PageDefinition) -> bool) -> HashSet<String> {
        let mut side = HashSet::new();
        let mut other = HashSet::new();
        self.each_inline_page(|page| {
            let listed: Vec<String> = page.traits.iter().flatten().filter_map(|t| t.trait_name()).map(str::to_string).collect();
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

    /// The traits listed on, or embedded by a trait listed on, a server endpoint page and on no client page.
    pub(super) fn server_endpoint_only_traits(&self) -> HashSet<String> {
        use orbital_core_base::protocols::{protocol_after_preflight, ProtocolSide};
        self.traits_only_on(|page| protocol_after_preflight(page.protocol_name()).is_some_and(|spec| spec.side != ProtocolSide::Client))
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

    /// Make `next` the registered program, whole.
    pub(super) fn publish_program(&self, next: ProgramSnapshot) {
        *self.registry.program.write() = Arc::new(next);
    }
}
