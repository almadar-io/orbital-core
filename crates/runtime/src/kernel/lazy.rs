//! Lazy orbitals (EXEC-LOAD-2): a stub per `uses lazy` orbital, loaded by the first request or event that reaches it.

use super::*;
use super::program_snapshot::ProgramSnapshot;
use orbital_core_base::schema::types::LazyPage;

/// A lazy orbital's program as its host read it: the resolved schema, which carries its own messages.
pub struct LazyProgram {
    pub schema: OrbitalSchema,
}

/// Where a lazy orbital's file is read from. A host installs one to declare that it loads lazy orbitals through the kernel;
/// a kernel without one registers no stubs (a browser client opens lazy pages through its own loader).
pub trait LazySource: Send + Sync {
    /// The program at `file`, a path relative to the folder of the resolved `.orb` the program was booted from.
    fn read(&self, file: &str) -> Result<LazyProgram, String>;

    /// Whether the kernel reads through this source where it stands; `false` for a host that reads files only
    /// asynchronously and is asked for each one ([`HostReadLazy`]).
    fn reads_in_place(&self) -> bool {
        true
    }
}

/// The lazy source of a client port's kernel: the program's lazy orbitals stay stubs, and the port asks its host to
/// read each file a navigation needs (`ClientOut::ReadLazy`), then loads it with [`RuntimeKernel::load_orbital_from`].
/// A browser's server kernel has it too: its host loads the files it read (`EmbeddedServer::load_lazy_files`).
pub struct HostReadLazy;

impl LazySource for HostReadLazy {
    fn read(&self, file: &str) -> Result<LazyProgram, String> {
        Err(format!("{file} is read by the host when a page needs it; nothing opened that page yet"))
    }

    fn reads_in_place(&self) -> bool {
        false
    }
}

/// A resolved program's lazy orbitals read from the files `orb resolve` (or a shell) wrote beside it (EXEC-LOAD-1).
pub struct FileLazySource {
    dir: std::path::PathBuf,
}

impl FileLazySource {
    /// The lazy files in the folder holding `program`.
    pub fn beside(program: &std::path::Path) -> Self {
        Self { dir: program.parent().unwrap_or(std::path::Path::new("")).to_path_buf() }
    }
}

impl LazySource for FileLazySource {
    fn read(&self, file: &str) -> Result<LazyProgram, String> {
        let path = self.dir.join(file);
        let schema = orbital_core_base::schema::parse_schema_file(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(LazyProgram { schema })
    }
}

#[derive(Clone)]
pub(super) struct Stub {
    schema: String,
    after: Option<String>,
    listeners_registered: bool,
    orbital: String,
    file: String,
    pages: Vec<StubPage>,
    pub(super) traits: Vec<orbital_core_base::schema::types::LazyTrait>,
    browser_stores: std::collections::BTreeMap<String, String>,
}

/// One page of a pending lazy orbital, as its importer records it.
#[derive(Clone)]
pub(super) struct StubPage {
    pub(super) path: String,
    protocol: Option<String>,
    pub(super) name: String,
    pub(super) access: Option<orbital_core_base::schema::types::PageAccess>,
    /// The traits the page lists.
    pub(super) places: Vec<String>,
}

impl StubPage {
    fn of(page: &LazyPage) -> Self {
        Self {
            path: page.path.clone(),
            protocol: page.protocol.as_ref().map(|p| p.to_string()),
            name: page.name.to_string(),
            access: page.access,
            places: page.places.iter().map(|p| p.to_string()).collect(),
        }
    }
}

impl Stub {
    /// This orbital's route pages, protocol endpoints left out.
    fn route_pages(&self) -> impl Iterator<Item = &StubPage> {
        self.pages.iter().filter(|page| page.protocol.is_none())
    }

    /// The route patterns those pages declare.
    fn route_patterns(&self) -> impl Iterator<Item = &str> {
        self.route_pages().map(|page| page.path.as_str())
    }
}

/// Every route page of the lazy orbitals not loaded yet, with its orbital.
pub(super) fn pending_route_pages(program: &ProgramSnapshot) -> impl Iterator<Item = (&str, &StubPage)> {
    program.lazy_pending.iter().flat_map(|stub| stub.route_pages().map(move |page| (stub.orbital.as_str(), page)))
}

/// The browser-stored entities of the lazy orbitals not loaded yet, with the store each one's rows live in.
pub(super) fn pending_browser_stores(program: &ProgramSnapshot) -> impl Iterator<Item = (&String, &String)> {
    program.lazy_pending.iter().flat_map(|stub| &stub.browser_stores)
}

/// Every trait name a pending stub declares, with its orbital and the program that recorded it.
pub(super) fn pending_trait_names(program: &ProgramSnapshot) -> impl Iterator<Item = (&str, &str, &str)> {
    program
        .lazy_pending
        .iter()
        .flat_map(|stub| stub.traits.iter().map(move |t| (t.name.as_str(), stub.orbital.as_str(), stub.schema.as_str())))
}

/// Drop the pending stubs `schema` recorded, with their embeds and listeners: it is being registered again.
pub(super) fn drop_pending_stubs(next: &mut ProgramSnapshot, schema: &str) {
    if !next.lazy_pending.iter().any(|s| s.schema == schema) {
        return;
    }
    let pending = Arc::clone(&next.lazy_pending);
    let embeds = Arc::make_mut(&mut next.embedded_trait_refs);
    let listeners = Arc::make_mut(&mut next.listeners);
    for name in pending.iter().filter(|s| s.schema == schema).flat_map(|s| s.traits.iter()).map(|t| t.name.as_str()) {
        embeds.remove(name);
        listeners.remove(name);
    }
    Arc::make_mut(&mut next.lazy_pending).retain(|s| s.schema != schema);
}

/// A lazy program a registration loaded: handed to the host once the program holding it is published.
pub(super) struct LazyLoaded {
    schema: String,
    orbitals: Vec<String>,
    orbital: String,
    file: String,
    traits: Vec<String>,
}

/// What a host does with a lazy program the kernel has just registered (its per-schema declarations).
pub type LazyObserver = dyn Fn(&RuntimeKernel, &OrbitalSchema) + Send + Sync;

/// The source that loads the lazy orbitals the registered program holds stubs of, and who hears of each load.
#[derive(Default)]
pub(super) struct LazyOrbitals {
    source: super::handle_slot::HandleSlot<dyn LazySource>,
    observer: super::handle_slot::HandleSlot<LazyObserver>,
}

fn joined(importer_file: &str, orb_ref: &str) -> String {
    match importer_file.rsplit_once('/') {
        Some((dir, _)) => format!("{dir}/{orb_ref}"),
        None => orb_ref.to_string(),
    }
}

/// The listens of every trait of an orbital not loaded yet.
pub(super) fn pending_listens(program: &ProgramSnapshot) -> impl Iterator<Item = &orbital_core_base::schema::ListenDefinition> {
    program.lazy_pending.iter().flat_map(|stub| &stub.traits).flat_map(|t| &t.listens)
}

/// The listens of the host-run traits this kernel does not hold: of an orbital not loaded yet, or left out of a client's
/// program.
pub(super) fn unheld_host_listens(program: &ProgramSnapshot) -> impl Iterator<Item = &orbital_core_base::schema::ListenDefinition> {
    let pending = program.lazy_pending.iter().flat_map(|stub| &stub.traits).filter(|t| t.dispatch_mode != DispatchMode::HybridClientOnly);
    pending.flat_map(|t| &t.listens).chain(program.server_listens.iter().map(|server| &server.listen))
}

/// Whether a pending stub of `program` holds `trait_name`'s listeners.
pub(super) fn holds_listeners_of(program: &ProgramSnapshot, trait_name: &str) -> bool {
    program.lazy_pending.iter().any(|s| s.traits.iter().any(|t| t.name == trait_name))
}

/// Refuse a program whose lazy orbital follows an orbital the program does not hold.
pub(super) fn require_stub_listeners_placed(program: &ProgramSnapshot, schema: &str) -> Result<(), KernelError> {
    match program.lazy_pending.iter().find(|s| !s.listeners_registered && s.schema == schema) {
        Some(stub) => Err(KernelError::LazyLoad {
            orbital: stub.orbital.clone(),
            reason: format!("program '{schema}': it follows `{}`, which the program does not hold", stub.after.as_deref().unwrap_or("")),
        }),
        None => Ok(()),
    }
}

/// A kernel that loads no lazy orbital itself (the browser) holds only each lazy page's record: the listens of its
/// host-run traits join the snapshot's `server_listens`, so a step whose emit one of them hears is posted to the host as
/// when the orbital is eager (EXEC-DIST-2).
fn hear_lazy_server_listens(next: &mut ProgramSnapshot, schema: &OrbitalSchema) {
    let listens: Vec<orbital_core_base::schema::types::ServerListen> = schema
        .lazy_pages
        .iter()
        .flatten()
        .flat_map(|page| {
            page.traits
                .iter()
                .filter(|t| t.dispatch_mode != DispatchMode::HybridClientOnly)
                .flat_map(|t| t.listens.iter())
                .map(|listen| orbital_core_base::schema::types::ServerListen { orbital: page.orbital.to_string(), listen: listen.clone() })
        })
        .collect();
    if !listens.is_empty() {
        Arc::make_mut(&mut next.server_listens).extend(listens);
    }
}

/// Drop the stubs `schema` resolves: its orbitals are registered now. An importer never resolves its own stubs: the
/// orbital it holds of that name is the eager stub of a page split, and the part still has to load.
pub(super) fn resolve_lazy_stubs(next: &mut ProgramSnapshot, schema: &OrbitalSchema) {
    let resolves = |s: &Stub| s.schema != schema.name && schema.orbitals.iter().any(|o| o.name == s.orbital);
    if next.lazy_pending.iter().any(resolves) {
        Arc::make_mut(&mut next.lazy_pending).retain(|s| !resolves(s));
    }
}

impl RuntimeKernel {
    /// Declare that this kernel loads its program's lazy orbitals from `source` (EXEC-LOAD-2). Install it before the program is
    /// registered: only a registration made after it records stubs.
    pub fn set_lazy_source(&self, source: Arc<dyn LazySource>) {
        self.lazy.source.set(Some(source));
    }

    /// Run `observer` on each lazy program this kernel registers after the booted one.
    pub fn on_lazy_loaded(&self, observer: Arc<LazyObserver>) {
        self.lazy.observer.set(Some(observer));
    }

    /// The lazy orbitals not loaded yet, in declaration order.
    pub fn lazy_pending(&self) -> Vec<String> {
        self.program().lazy_pending.iter().map(|s| s.orbital.clone()).collect()
    }

    /// Record a stub for each lazy orbital `schema` lists; its listeners register in the registration loop, where the orbital's
    /// traits would have registered them ([`Self::register_stub_listeners`]). Returns the orbitals that must be loaded now: a lazy orbital that ticks or serves an endpoint.
    pub(super) fn register_lazy_stubs(
        &self,
        next: &mut ProgramSnapshot,
        schema: &OrbitalSchema,
        importer_file: &str,
    ) -> Result<Vec<String>, KernelError> {
        if self.lazy.source.get().is_none() {
            hear_lazy_server_listens(next, schema);
            return Ok(Vec::new());
        }
        let mut boot = Vec::new();
        let mut stubs: Vec<Stub> = Vec::new();
        for page in schema.lazy_pages.iter().flatten() {
            self.add_stub_page(next, &mut stubs, &mut boot, page, &schema.name, importer_file)?;
        }
        Arc::make_mut(&mut next.lazy_pending).extend(stubs);
        Ok(boot)
    }

    fn add_stub_page(
        &self,
        next: &mut ProgramSnapshot,
        stubs: &mut Vec<Stub>,
        boot: &mut Vec<String>,
        page: &LazyPage,
        schema_name: &str,
        importer_file: &str,
    ) -> Result<(), KernelError> {
        if let Some(stub) = stubs.iter_mut().find(|s| s.orbital == page.orbital) {
            stub.pages.push(StubPage::of(page));
            return Ok(());
        }
        if next.lazy_pending.iter().any(|s| s.orbital == page.orbital) || next.schemas.contains_key(page.orbital.as_str())
        {
            return Ok(());
        }
        let serves_endpoint = page.protocol.as_deref().is_some_and(orbital_core_base::schema::types::PageDefinition::protocol_serves_on_server);
        // A host that reads each lazy file when its page opens (a client port) has none to boot: the server runs it.
        let host_reads = self.lazy.source.get().is_some_and(|source| !source.reads_in_place());
        if !host_reads && (serves_endpoint || page.traits.iter().any(|t| t.background_ticks)) {
            boot.push(page.orbital.to_string());
        }
        // What a pending trait embeds joins the program's one embed map, so a walk goes through it; its own
        // registration replaces the entry.
        for lazy_trait in page.traits.iter().filter(|t| !t.embeds.is_empty()) {
            let embeds = Arc::new(lazy_trait.embeds.iter().map(|e| e.to_string()).collect());
            Arc::make_mut(&mut next.embedded_trait_refs).insert(lazy_trait.name.to_string(), embeds);
        }
        stubs.push(Stub {
            schema: schema_name.to_string(),
            after: page.after.as_ref().map(|a| a.to_string()),
            listeners_registered: false,
            orbital: page.orbital.to_string(),
            file: joined(importer_file, &page.orb_ref),
            pages: vec![StubPage::of(page)],
            traits: page.traits.clone(),
            browser_stores: page.browser_stores.clone(),
        });
        Ok(())
    }

    /// Register the listeners of the pending stubs of `schema` that follow orbital `after` (`None`: those that were first),
    /// so a lazy orbital's listeners hold the position its eager twin's would.
    pub(super) fn register_stub_listeners(next: &mut ProgramSnapshot, schema: &str, after: Option<&str>) {
        if !next.lazy_pending.iter().any(|s| !s.listeners_registered && s.schema == schema && s.after.as_deref() == after) {
            return;
        }
        let mut pending = Arc::clone(&next.lazy_pending);
        let listeners = Arc::make_mut(&mut next.listeners);
        for stub in Arc::make_mut(&mut pending).iter_mut().filter(|s| {
            !s.listeners_registered && s.schema == schema && s.after.as_deref() == after
        }) {
            for lazy_trait in &stub.traits {
                for listen in &lazy_trait.listens {
                    listeners.register(&lazy_trait.name, &stub.orbital, listen);
                }
            }
            stub.listeners_registered = true;
        }
        next.lazy_pending = pending;
    }

    /// The dispatch mode a pending lazy trait declared, `None` for a trait no pending stub owns.
    pub(crate) fn lazy_trait_mode(&self, trait_name: &str) -> Option<DispatchMode> {
        Self::lazy_trait_mode_in(&self.program(), trait_name)
    }

    pub(super) fn lazy_trait_mode_in(program: &ProgramSnapshot, trait_name: &str) -> Option<DispatchMode> {
        program.lazy_pending.iter().find_map(|s| {
            s.traits
                .iter()
                .find(|t| t.name == trait_name)
                .map(|t| t.dispatch_mode)
        })
    }

    /// The orbital a pending lazy trait belongs to, `None` for a trait no pending stub owns.
    pub(crate) fn lazy_trait_orbital(&self, trait_name: &str) -> Option<String> {
        self.program().lazy_pending.iter().find(|s| s.traits.iter().any(|t| t.name == trait_name)).map(|s| s.orbital.clone())
    }

    /// The traits pending lazy orbitals list on a route page.
    pub(super) fn lazy_routed_traits(&self) -> Vec<String> {
        Self::lazy_routed_traits_of(&self.program())
    }

    pub(super) fn lazy_routed_traits_of(program: &ProgramSnapshot) -> Vec<String> {
        pending_route_pages(program).flat_map(|(_, page)| page.places.iter().cloned()).collect()
    }

    /// The lazy source and observer of `parent` (a fork's); the stubs come with its program.
    pub(super) fn inherit_lazy_source(&self, parent: &RuntimeKernel) {
        self.lazy.source.set(parent.lazy.source.get());
        self.lazy.observer.set(parent.lazy.observer.get());
    }

    /// Load the lazy orbital `orbital` if it is still pending: read its file and register it as any program. A
    /// registration of the program, so one at a time: a process that needed it meanwhile finds it loaded.
    pub fn ensure_orbital_loaded(&self, orbital: &str) -> Result<(), KernelError> {
        if !self.program().lazy_pending.iter().any(|s| s.orbital == orbital) {
            return Ok(());
        }
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        self.schedule_point_at(None, "lazy-load");
        self.build_program(|next, landed| self.load_lazy_into(next, orbital, landed))
    }

    /// Load every orbital of `orbitals` still pending as one registration: publishing works out facts of the whole program,
    /// so parts needed together are published once. When one cannot be loaded each is tried alone: every other part is loaded
    /// and each failure is that part's.
    pub(super) fn ensure_orbitals_loaded(&self, orbitals: &[String]) -> Result<(), KernelError> {
        let read_in_place = !self.host_reads_lazy_files();
        if read_in_place && orbitals.iter().filter(|orbital| self.lazy_orbital_pending(orbital)).nth(1).is_some() {
            let together = self.build_program(|next, landed| {
                let mut changed = false;
                for orbital in orbitals {
                    changed |= self.load_lazy_into(next, orbital, landed)?;
                }
                Ok(changed)
            });
            // Nothing pending is left: the parts were published, and what failed came after it.
            if together.is_ok() || !orbitals.iter().any(|orbital| self.lazy_orbital_pending(orbital)) {
                return together;
            }
        }
        let mut failed: Vec<KernelError> = orbitals.iter().filter_map(|orbital| self.ensure_orbital_loaded(orbital).err()).collect();
        match failed.len() {
            0 => Ok(()),
            1 => Err(failed.remove(0)),
            _ => Err(KernelError::LazyParts(failed)),
        }
    }

    /// Load the still pending lazy orbital `orbital` from `program`, which the host read from the stub's file: the path for a
    /// host that reads files only asynchronously, so it installs no [`LazySource`] (the client port's `readLazy` ask).
    pub fn load_orbital_from(&self, orbital: &str, program: LazyProgram) -> Result<(), KernelError> {
        if !self.program().lazy_pending.iter().any(|s| s.orbital == orbital) {
            return Ok(());
        }
        self.build_program(|next, landed| self.load_lazy_given(next, orbital, landed, Some(program)))
    }

    /// [`Self::ensure_orbitals_loaded`] from the programs the host read: the parts still pending are one registration, in
    /// the order the program declares their stubs. When one cannot be loaded each is tried alone; answers each orbital not
    /// taken with its failure. `Err` is a failure after the parts were published, which is no one part's.
    pub fn load_orbitals_from(&self, mut parts: Vec<(String, LazyProgram)>) -> Result<Vec<(String, KernelError)>, KernelError> {
        let program = self.program();
        parts.retain(|(orbital, _)| program.lazy_pending.iter().any(|s| s.orbital == *orbital));
        parts.sort_by_key(|(orbital, _)| program.lazy_pending.iter().position(|s| s.orbital == *orbital));
        drop(program);
        if parts.len() > 1 {
            let together = self.build_program(|next, landed| {
                let mut changed = false;
                for (orbital, part) in &parts {
                    changed |= self.load_lazy_given(next, orbital, landed, Some(LazyProgram { schema: part.schema.clone() }))?;
                }
                Ok(changed)
            });
            // Nothing pending is left: the parts were published, and what failed came after it.
            if together.is_ok() || !parts.iter().any(|(orbital, _)| self.lazy_orbital_pending(orbital)) {
                return together.map(|()| Vec::new());
            }
        }
        Ok(parts
            .into_iter()
            .filter_map(|(orbital, part)| self.load_orbital_from(&orbital, part).err().map(|e| (orbital, e)))
            .collect())
    }

    /// Load the programs the host read, each from the `file` a pending stub names ([`Self::load_orbitals_from`]). A program
    /// whose orbitals are all registered is loaded already; any other file no pending orbital names is refused, alone.
    /// Answers each file not taken with its failure.
    pub(crate) fn load_lazy_files(&self, files: Vec<(String, LazyProgram)>) -> Result<Vec<(String, KernelError)>, KernelError> {
        let mut parts = Vec::new();
        let mut named = Vec::new();
        let mut refused = Vec::new();
        for (file, program) in files {
            let orbital = self.program().lazy_pending.iter().find(|s| s.file == file).map(|s| s.orbital.clone());
            match orbital {
                Some(orbital) => {
                    named.push((orbital.clone(), file));
                    parts.push((orbital, program));
                }
                None if program.schema.orbitals.iter().all(|o| self.get_orbital(&o.name).is_some()) => {}
                None => refused.push((file.clone(), KernelError::LazyLoad { orbital: file, reason: "no page of the program names this file".to_string() })),
            }
        }
        for (orbital, error) in self.load_orbitals_from(parts)? {
            refused.extend(named.iter().find(|(part, _)| *part == orbital).map(|(_, file)| (file.clone(), error)));
        }
        Ok(refused)
    }

    /// Read lazy `file` through the installed source, where it stands ([`Self::reads_lazy_files`]).
    pub fn read_lazy_in_place(&self, file: &str) -> Result<LazyProgram, String> {
        match self.lazy.source.get() {
            Some(source) => source.read(file),
            None => Err(format!("no lazy source reads {file}")),
        }
    }

    /// Whether a host installed a [`LazySource`], so the kernel reads lazy files itself.
    pub fn reads_lazy_files(&self) -> bool {
        self.lazy.source.get().is_some_and(|source| source.reads_in_place())
    }

    /// A lazy source is installed and its host reads a page's file only when that page opens (the browser).
    pub fn host_reads_lazy_files(&self) -> bool {
        self.lazy.source.get().is_some_and(|source| !source.reads_in_place())
    }

    /// Read the still pending lazy orbital `orbital`'s file and register its program into `next`; `false` when it is
    /// no longer pending.
    pub(super) fn load_lazy_into(&self, next: &mut ProgramSnapshot, orbital: &str, landed: &mut super::registration::Landed) -> Result<bool, KernelError> {
        self.load_lazy_given(next, orbital, landed, None)
    }

    /// [`Self::load_lazy_into`] from `given` when the host read the file, else from the kernel's lazy source.
    fn load_lazy_given(&self, next: &mut ProgramSnapshot, orbital: &str, landed: &mut super::registration::Landed, given: Option<LazyProgram>) -> Result<bool, KernelError> {
        let Some(stub) = next.lazy_pending.iter().find(|s| s.orbital == orbital).cloned() else {
            return Ok(false);
        };
        let failed = |reason: String| KernelError::LazyLoad {
            orbital: stub.orbital.clone(),
            reason,
        };
        let program = match given {
            Some(program) => program,
            None => {
                let source = self
                    .lazy
                    .source
                    .get()
                    .ok_or_else(|| failed("the kernel has no lazy source".into()))?;
                source.read(&stub.file).map_err(&failed)?
            }
        };
        if !program
            .schema
            .orbitals
            .iter()
            .any(|o| o.name == stub.orbital)
        {
            return Err(failed(format!(
                "{} declares no orbital `{}`; it holds [{}]",
                stub.file,
                stub.orbital,
                program
                    .schema
                    .orbitals
                    .iter()
                    .map(|o| o.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
        let mut program = program;
        Self::merge_into_eager_stub(next, &mut program.schema, &stub.orbital).map_err(&failed)?;
        let schema = program.schema.name.clone();
        let orbitals = program.schema.orbitals.iter().map(|o| o.name.clone()).collect();
        self.register_schema_body(next, program.schema, &stub.file, false, landed)?;
        let traits = stub.traits.iter().map(|t| t.name.to_string()).collect();
        landed.lazy.push(LazyLoaded { schema, orbitals, orbital: stub.orbital, file: stub.file, traits });
        Ok(true)
    }

    /// A page split keeps a lazy orbital's entity in an eager stub of the same orbital (no traits, no pages) and the part
    /// names it `<orbital>.entity`: the stub leaves the importer and its entity moves into the part, so one orbital holds it.
    fn merge_into_eager_stub(next: &mut ProgramSnapshot, part: &mut OrbitalSchema, orbital: &str) -> Result<(), String> {
        let Some(importer) = next.schemas.iter().find(|(_, s)| s.orbitals.iter().any(|o| o.name == orbital)).map(|(k, _)| k.clone()) else {
            return Ok(());
        };
        let Some(into) = part.orbitals.iter_mut().find(|o| o.name == orbital) else {
            return Ok(());
        };
        let expected = format!("{orbital}.entity");
        match &into.entity {
            EntityRef::Reference(reference) if *reference == expected => {}
            other => return Err(format!("the part's `{orbital}` holds {other:?} as its entity; its eager stub holds the entity, named `{expected}`")),
        }
        let schemas = Arc::make_mut(&mut next.schemas);
        let held = Arc::make_mut(schemas.get_mut(&importer).expect("found above"));
        let at = held.orbitals.iter().position(|o| o.name == orbital).expect("found above");
        let stub = held.orbitals.remove(at);
        into.entity = stub.entity;
        into.auxiliary_entities = stub.auxiliary_entities;
        Ok(())
    }

    /// The lazy programs a published registration loaded: a store driver among them answers none of its earlier
    /// definition's open calls (EXEC-STORE-4), and the host hears of each.
    pub(super) fn lazy_landed(&self, loaded: Vec<LazyLoaded>, owed: Option<(Arc<super::scheduler::host_wait::OwnersAnswer>, Arc<super::call::CallSlot<()>>)>) -> Result<(), KernelError> {
        let Some((answer, answered)) = owed else { return Ok(()) };
        let observer = self.lazy.observer.get();
        for lazy in loaded {
            self.show_waiting_states(&lazy.traits);
            self.drivers_registered_again(&lazy.orbitals, &answer);
            if let (Some(observer), Some(schema)) = (&observer, self.registered_schema(&lazy.schema)) {
                observer(self, &schema);
            }
            info!(orbital = %lazy.orbital, file = %lazy.file, "loaded lazy orbital");
        }
        drop(answer);
        self.wait_for_owners(&answered)
    }

    /// Every session's frames held for `traits` while their orbital was pending (EXEC-LOAD-2) meet the entity they now
    /// have: a frame whose row does not fit it is refused, as `check_server_delta` refuses a declared frame's, and its removal is owed to the session's painter as a frame removal on the session's next seal (`removed_rows`).
    /// Each record is read and written by its owner, in a judgement of its mailbox. Posted before `program` is visible
    /// (`publish_after`), so a judgement reads `program`, never the registered one.
    pub(super) fn refuse_held_frames_that_misfit(&self, program: &Arc<ProgramSnapshot>, loaded: &[LazyLoaded], answer: &Arc<super::scheduler::host_wait::OwnersAnswer>) {
        let traits: Arc<Vec<String>> = Arc::new(loaded.iter().flat_map(|lazy| lazy.traits.iter().cloned()).collect());
        for key in self.records.keys() {
            if key.is_store_call() {
                continue;
            }
            let (answer, traits, program) = (Arc::clone(answer), Arc::clone(&traits), Arc::clone(program));
            self.post_judgement(
                key.clone(),
                Box::new(move |turn| {
                    turn.kernel().refuse_own_held_frames(&program, &key, &traits);
                    drop(answer);
                }),
            );
        }
    }

    /// [`Self::refuse_held_frames_that_misfit`] for the record of `key`, in a turn of its owner.
    fn refuse_own_held_frames(&self, program: &ProgramSnapshot, key: &ProcessId, traits: &[String]) {
        let held: Vec<(String, String, Value)> = self
            .records
            .read_at(key.borrowed(), |record| record.frames.iter().filter(|(slot, _)| traits.contains(&slot.0)).map(|(slot, frame)| (slot.0.clone(), slot.1.clone(), frame.to_value())).collect())
            .unwrap_or_default();
        for (trait_name, row, value) in held {
            let Some((_, entity_type)) = Self::frame_home_of(program, &trait_name) else { continue };
            let keyed = match value {
                Value::Object(mut map) => {
                    for field in Self::fields_unset_in(program, &entity_type, &map) {
                        map.shift_remove(field.as_str());
                    }
                    if !map.contains_key("id") {
                        map.insert(orbital_core_base::static_key!("id"), Value::string(RUNTIME_SINGLETON.to_string()));
                    }
                    Value::Object(map)
                }
                other => other,
            };
            if let Some(misfit) = (super::row_intake::RowCheck { program }).misfit(&entity_type, super::row_intake::row_id(&keyed), &keyed) {
                tracing::warn!(trait_name = %trait_name, %misfit, "refused a frame held for a lazy page: it does not fit the page's entity");
                let frame = if row == RUNTIME_SINGLETON { trait_name.clone() } else { format!("{trait_name}{}{row}", super::keyed_rows::ROW_FRAME_SEPARATOR) };
                self.records.drop_refused_frame(key, &trait_name, &row, frame);
            }
        }
    }

    /// Whether `listener` hears an event whose payload is `payload`, without loading its part: false only when its trait
    /// is in a still-pending lazy orbital and a guard that reads just the payload refuses.
    pub(super) fn pending_listener_guard_admits(&self, listener: &crate::listener::ListenerInfo, payload: &Value, meter: &Arc<orbital_core_eval::evaluator::steps::StepMeter>, islands: Option<&orbital_core_eval::evaluator::islands::RunIslands>) -> bool {
        let Some(guard) = listener.guard.as_deref() else {
            return true;
        };
        let pending = self.program().lazy_pending.iter().any(|s| s.traits.iter().any(|t| t.name == listener.trait_name));
        if !pending || !reads_only_payload(guard) {
            return true;
        }
        let mut ctx = BindingContext::new();
        ctx.set_step_meter(Arc::clone(meter));
        if let Some(islands) = islands {
            ctx.set_islands(islands.clone());
        }
        ctx.set_payload(payload.clone());
        matches!(Evaluator::new().evaluate_guard(guard, &ctx), Ok(true))
    }

    /// Load the lazy orbital that owns `trait_name`, when there is one still pending.
    pub fn ensure_trait_loaded(&self, trait_name: &str) -> Result<(), KernelError> {
        let owner = self
            .program()
            .lazy_pending
            .iter()
            .find(|s| s.traits.iter().any(|t| t.name == trait_name))
            .map(|s| s.orbital.clone());
        match owner {
            Some(orbital) => self.ensure_orbital_loaded(&orbital),
            None => Ok(()),
        }
    }

    /// Load the pending orbitals that own a trait `needed` names, together.
    pub(super) fn ensure_owners_loaded(&self, needed: impl Fn(&str) -> bool) -> Result<(), KernelError> {
        let program = self.program();
        if program.lazy_pending.is_empty() {
            return Ok(());
        }
        let owners: Vec<String> = program.lazy_pending.iter().filter(|stub| stub.traits.iter().any(|t| needed(&t.name))).map(|stub| stub.orbital.clone()).collect();
        self.ensure_orbitals_loaded(&owners)
    }

    /// Open `route_path`: load the pending lazy orbitals that declare the route page it resolves to, the most specific
    /// pattern among the loaded and the pending route pages (EXEC-ENDPOINT-3), so [`Self::route_mounts`] lists their traits.
    pub fn ensure_route_loaded(&self, route_path: &str) -> Result<(), KernelError> {
        let orbitals: Vec<String> = self.route_lazy_files(route_path).into_iter().map(|(orbital, _)| orbital).collect();
        self.ensure_orbitals_loaded(&orbitals)
    }

    /// Whether lazy orbital `orbital` is declared and its program not loaded yet.
    pub fn lazy_orbital_pending(&self, orbital: &str) -> bool {
        self.program().lazy_pending.iter().any(|stub| stub.orbital == orbital)
    }

    /// Whether a route page of a lazy orbital not loaded yet matches `route`.
    pub(super) fn pending_route_matches(&self, route: &str) -> bool {
        self.program().lazy_pending.iter().flat_map(Stub::route_patterns).any(|pattern| orbital_core_base::route::path_matches_pattern(route, pattern))
    }

    /// The pending lazy orbitals the route page `route_path` resolves to, with the file each is read from: the most
    /// specific pattern among the loaded and the pending route pages (EXEC-ENDPOINT-3). Empty when it resolves to a
    /// loaded page whose traits are all held, or to none. A page may list a trait another lazy orbital owns: that
    /// orbital's file is needed too.
    pub fn route_lazy_files(&self, route_path: &str) -> Vec<(String, String)> {
        let registered = self.program();
        let pending = &registered.lazy_pending;
        if pending.is_empty() {
            return Vec::new();
        }
        let loaded = self.route_patterns();
        let patterns = loaded.iter().map(String::as_str).chain(pending.iter().flat_map(Stub::route_patterns));
        let matched = orbital_core_base::route::best_path_match(route_path, patterns).map(str::to_string);
        let Some(best) = matched.or_else(|| self.resolved_route_pattern(route_path)) else { return Vec::new() };
        let best = best.as_str();
        let mut bound = self.route_binds(best);
        bound.extend(pending.iter().flat_map(Stub::route_pages).filter(|page| page.path == best).flat_map(|page| page.places.iter().cloned()));
        let mut at = 0;
        while at < bound.len() {
            let embeds = pending.iter().flat_map(|stub| &stub.traits).filter(|t| t.name == bound[at].as_str()).flat_map(|t| &t.embeds);
            let found: Vec<String> = embeds.map(|e| e.to_string()).filter(|e| !bound.contains(e)).collect();
            bound.extend(found);
            at += 1;
        }
        let declares = |stub: &Stub| stub.route_patterns().any(|path| path == best);
        let owns = |stub: &Stub| stub.traits.iter().any(|t| bound.iter().any(|name| t.name == name.as_str()));
        pending.iter().filter(|stub| declares(stub) || owns(stub)).map(|s| (s.orbital.clone(), s.file.clone())).collect()
    }
}

impl crate::kernel::Turn<'_> {
    /// Load `trait_name`'s pending orbital, then run the judgements this turn's own mailbox holds, before it steps: a
    /// load by this turn, an earlier one of it or another thread's is judged the same way.
    pub(super) fn load_trait(&self, trait_name: &str) -> Result<(), KernelError> {
        self.kernel().ensure_trait_loaded(trait_name)?;
        self.run_own_judgements();
        Ok(())
    }

    /// Load every part the page `route` opens needs (EXEC-LOAD-2). A browser's host reads the files itself, before it opens
    /// the page.
    pub(super) fn load_route(&self, route: &str) -> Result<(), KernelError> {
        if self.kernel().reads_lazy_files() {
            self.kernel().ensure_route_loaded(route)?;
            self.run_own_judgements();
        }
        Ok(())
    }

    /// [`Self::load_trait`] by the orbital's name.
    pub(super) fn load_orbital(&self, orbital: &str) -> Result<(), KernelError> {
        self.kernel().ensure_orbital_loaded(orbital)?;
        self.run_own_judgements();
        Ok(())
    }

    fn run_own_judgements(&self) {
        if self.own_mailbox().is_none() {
            return;
        }
        for judgement in self.kernel().owner_pool().take_judgements(&self.running_process()) {
            judgement(self);
        }
    }
}

/// Whether `expr` binds nothing but the event payload: every `@` token is `@payload` or `@payload.<path>`.
fn reads_only_payload(expr: &SExpression) -> bool {
    match expr {
        SExpression::String(text) => !text.starts_with('@') || text.as_str() == "@payload" || text.starts_with("@payload."),
        SExpression::Array(items) => items.iter().all(reads_only_payload),
        SExpression::Object(map) => map.values().all(reads_only_payload),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbital_core_base::json_value::from_json_value;
    use crate::entity_source::InMemoryEntityCache;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn emitter() -> serde_json::Value {
        serde_json::json!({
            "name": "Emitter",
            "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "PING", {}]] }]
            },
            "emits": [{ "event": "PING" }]
        })
    }

    fn hear(ticks: bool) -> serde_json::Value {
        let mut def = serde_json::json!({
            "name": "Hear",
            "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }, { "name": "heard" }],
                "transitions": [{ "from": "idle", "to": "heard", "event": "HEARD", "effects": [] }]
            },
            "listens": [{ "event": "PING", "triggers": "HEARD", "source": { "kind": "any" } }]
        });
        if ticks {
            def["ticks"] = serde_json::json!([{ "name": "beat", "interval": 1000, "runsInBackground": true, "effects": [["log", "tick"]] }]);
        }
        def
    }

    fn orbital(
        name: &str,
        entity: &str,
        trait_def: serde_json::Value,
        pages: serde_json::Value,
    ) -> serde_json::Value {
        serde_json::json!({
            "name": name,
            "entity": { "name": entity, "fields": [{ "name": "id", "type": "string" }] },
            "traits": [trait_def],
            "pages": pages
        })
    }

    fn program(orbitals: Vec<serde_json::Value>, lazy_pages: serde_json::Value) -> OrbitalSchema {
        from_json_value(&(serde_json::json!({
            "name": "App", "typeContractVersion": 1, "orbitals": orbitals, "lazyPages": lazy_pages
        })))
        .unwrap()
    }

    fn late_page(ticks: bool) -> serde_json::Value {
        let listens = serde_json::json!([{ "event": "PING", "triggers": "HEARD", "source": { "kind": "any" } }]);
        serde_json::json!([{
            "path": "/late", "name": "LatePage", "orbital": "Late", "orbRef": "lazy/Late.orb",
            "traits": [{ "name": "Hear", "dispatchMode": "persistedAwaited", "listens": listens, "backgroundTicks": ticks, "embeds": [] }]
        }])
    }

    fn late_program(ticks: bool) -> OrbitalSchema {
        from_json_value(&(serde_json::json!({
            "name": "Late", "typeContractVersion": 1,
            "orbitals": [orbital("Late", "Memo", hear(ticks), serde_json::json!([{ "name": "LatePage", "path": "/late", "traits": [{ "ref": "Hear" }] }]))]
        })))
        .unwrap()
    }

    struct Files {
        reads: AtomicUsize,
        ticks: bool,
        missing: bool,
    }

    impl LazySource for Files {
        fn read(&self, file: &str) -> Result<LazyProgram, String> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            if self.missing {
                return Err(format!("{file}: no such file"));
            }
            assert_eq!(file, "lazy/Late.orb");
            Ok(LazyProgram {
                schema: late_program(self.ticks),
            })
        }
    }

    fn bare_kernel() -> Arc<RuntimeKernel> {
        RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER))
    }

    fn kernel_with(source: Option<Arc<Files>>, ticks: bool) -> Arc<RuntimeKernel> {
        kernel_on(source.map(|s| s as Arc<dyn LazySource>), ticks)
    }

    fn kernel_on(source: Option<Arc<dyn LazySource>>, ticks: bool) -> Arc<RuntimeKernel> {
        let kernel = bare_kernel();
        if let Some(source) = source {
            kernel.set_lazy_source(source);
        }
        let main = orbital(
            "Main",
            "Note",
            emitter(),
            serde_json::json!([{ "name": "Home", "path": "/", "traits": [{ "ref": "Emitter" }] }]),
        );
        kernel
            .register_schema(program(vec![main], late_page(ticks)))
            .unwrap();
        kernel
    }

    fn files(ticks: bool, missing: bool) -> Arc<Files> {
        Arc::new(Files {
            reads: AtomicUsize::new(0),
            ticks,
            missing,
        })
    }

    struct SlowFiles(AtomicUsize);

    impl LazySource for SlowFiles {
        fn read(&self, _file: &str) -> Result<LazyProgram, String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(30));
            Ok(LazyProgram { schema: late_program(false) })
        }
    }

    #[test]
    fn concurrent_requests_for_a_lazy_orbital_load_it_once_and_each_finds_it() {
        let source = Arc::new(SlowFiles(AtomicUsize::new(0)));
        let kernel = kernel_on(Some(source.clone() as Arc<dyn LazySource>), false);
        let gate = Arc::new(std::sync::Barrier::new(6));
        let found: Vec<bool> = (0..6)
            .map(|_| {
                let (kernel, gate) = (kernel.clone(), gate.clone());
                std::thread::spawn(move || {
                    gate.wait();
                    kernel.ensure_orbital_loaded("Late").unwrap();
                    kernel.get_orbital("Late").is_some()
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect();
        assert_eq!(source.0.load(Ordering::SeqCst), 1, "the file is read once");
        assert_eq!(found, vec![true; 6], "every request finds the orbital once its load returns");
    }

    #[test]
    fn control_one_request_for_a_lazy_orbital_loads_it_and_finds_it() {
        let source = Arc::new(SlowFiles(AtomicUsize::new(0)));
        let kernel = kernel_on(Some(source.clone() as Arc<dyn LazySource>), false);
        kernel.ensure_orbital_loaded("Late").unwrap();
        assert!(kernel.get_orbital("Late").is_some());
        assert_eq!(source.0.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_stub_stands_for_the_orbital_until_something_reaches_it() {
        let source = files(false, false);
        let kernel = kernel_with(Some(source.clone()), false);
        assert_eq!(kernel.lazy_pending(), ["Late"]);
        assert!(kernel.registered_schema("Late").is_none());
        assert_eq!(
            source.reads.load(Ordering::SeqCst),
            0,
            "boot reads no lazy file"
        );
        let control = kernel_with(None, false);
        assert!(
            control.lazy_pending().is_empty(),
            "control: a kernel with no lazy source records no stub"
        );
    }

    #[test]
    fn the_first_request_for_a_lazy_route_loads_the_orbital_and_mounts_its_traits() {
        let source = files(false, false);
        let kernel = kernel_with(Some(source.clone()), false);
        kernel.ensure_route_loaded("/other").unwrap();
        assert_eq!(
            source.reads.load(Ordering::SeqCst),
            0,
            "control: a route no lazy page declares loads nothing"
        );
        assert!(
            kernel.program_turn().route_mounts("/late").is_empty(),
            "before the load the route lists nothing"
        );
        kernel.ensure_route_loaded("/late").unwrap();
        kernel.ensure_route_loaded("/late").unwrap();
        assert_eq!(source.reads.load(Ordering::SeqCst), 1, "loaded once");
        assert!(kernel.lazy_pending().is_empty());
        assert_eq!(
            kernel.program_turn().route_mounts("/late").len(),
            0,
            "Hear handles no lifecycle event, so it is not seeded"
        );
        assert!(kernel.program_turn().trait_snapshot(None).contains_key("Hear"));
    }

    #[test]
    fn a_route_loads_only_the_lazy_orbital_whose_page_is_its_most_specific_match() {
        let source = files(false, false);
        let kernel = RuntimeKernel::new(
            RuntimeEnvironment::Server,
            Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
            KernelConfig::new(crate::support::SCHEDULER),
        );
        kernel.set_lazy_source(source.clone());
        let main = orbital(
            "Main",
            "Note",
            emitter(),
            serde_json::json!([{ "name": "Fresh", "path": "/items/new", "traits": [{ "ref": "Emitter" }] }]),
        );
        let lazy_pages = serde_json::json!([{
            "path": "/items/:id", "name": "Item", "orbital": "Late", "orbRef": "lazy/Late.orb",
            "traits": [{ "name": "Hear", "dispatchMode": "persistedAwaited", "embeds": [], "listens": [{ "event": "PING", "triggers": "HEARD", "source": { "kind": "any" } }], "backgroundTicks": false }]
        }]);
        kernel.register_schema(program(vec![main], lazy_pages)).unwrap();
        kernel.ensure_route_loaded("/items/new").unwrap();
        assert_eq!(source.reads.load(Ordering::SeqCst), 0, "the loaded /items/new page is the more specific match: the lazy /items/:id stays unloaded");
        assert_eq!(kernel.lazy_pending(), ["Late"]);
        kernel.ensure_route_loaded("/items/7").unwrap();
        assert_eq!(source.reads.load(Ordering::SeqCst), 1, "control: a route only the lazy page matches loads it");
    }

    /// A route's page and the traits it lists, one of them owned by another lazy orbital.
    #[test]
    fn a_route_whose_page_lists_a_trait_of_another_lazy_orbital_needs_both_files() {
        let kernel = bare_kernel();
        kernel.set_lazy_source(Arc::new(HostReadLazy));
        let main = orbital("Main", "Note", emitter(), serde_json::json!([{ "name": "Home", "path": "/", "traits": [{ "ref": "Emitter" }] }]));
        let part = |orbital: &str, name: &str, path: &str, own: &str, places: serde_json::Value, embeds: serde_json::Value| {
            serde_json::json!({
                "path": path, "name": name, "orbital": orbital, "orbRef": format!("lazy/{orbital}.orb"), "places": places,
                "traits": [{ "name": own, "dispatchMode": "persistedAwaited", "embeds": embeds }]
            })
        };
        let pages = serde_json::json!([
            part("Late", "LatePage", "/late", "Hear", serde_json::json!(["Hear", "Bridge"]), serde_json::json!([])),
            part("People", "PeoplePage", "/people", "Bridge", serde_json::json!(["Bridge"]), serde_json::json!([])),
            part("Wide", "WidePage", "/wide", "Frame", serde_json::json!(["Frame"]), serde_json::json!(["Bridge"])),
        ]);
        kernel.register_schema(program(vec![main], pages)).unwrap();
        let needed = |route: &str| kernel.route_lazy_files(route).into_iter().map(|(orbital, _)| orbital).collect::<Vec<_>>();
        assert_eq!(needed("/late"), ["Late", "People"]);
        assert_eq!(needed("/wide"), ["People", "Wide"], "a listed trait embeds one another part owns");
        assert_eq!(needed("/people"), ["People"], "control: its own page needs no other file");
        let mut late = program(
            vec![orbital("Late", "Late", hear(false), serde_json::json!([{ "name": "LatePage", "path": "/late", "traits": [{ "ref": "Hear" }, { "ref": "Bridge" }] }]))],
            serde_json::json!([]),
        );
        late.name = "Late".into();
        kernel.load_orbital_from("Late", LazyProgram { schema: late }).unwrap();
        assert_eq!(needed("/late"), ["People"], "the page is held, what it lists is not yet");
        assert!(needed("/").is_empty(), "control: a page whose traits are all held needs nothing");
    }

    /// A server reads the parts of a page before it announces the page: the first visit after a start finds none loaded.
    #[test]
    fn the_first_visit_of_a_page_loads_every_part_the_page_lists_a_trait_of() {
        struct Parts;
        impl LazySource for Parts {
            fn read(&self, file: &str) -> Result<LazyProgram, String> {
                let named = |name: &str| {
                    let mut def = hear(false);
                    def["name"] = name.into();
                    def
                };
                let (name, part) = match file {
                    "lazy/Late.orb" => ("Late", orbital("Late", "Memo", named("Hear"), serde_json::json!([{ "name": "LatePage", "path": "/late", "traits": [{ "ref": "Hear" }, { "ref": "Bridge" }] }]))),
                    "lazy/People.orb" => ("People", orbital("People", "Human", named("Bridge"), serde_json::json!([{ "name": "PeoplePage", "path": "/people", "traits": [{ "ref": "Bridge" }] }]))),
                    other => return Err(format!("{other}: no such file")),
                };
                let mut schema = program(vec![part], serde_json::json!([]));
                schema.name = name.into();
                Ok(LazyProgram { schema })
            }
        }
        let started = || {
            let kernel = bare_kernel();
            kernel.set_lazy_source(Arc::new(Parts));
            let main = orbital("Main", "Note", emitter(), serde_json::json!([{ "name": "Home", "path": "/", "traits": [{ "ref": "Emitter" }] }]));
            let page = |orbital: &str, name: &str, path: &str, own: &str, places: serde_json::Value| {
                serde_json::json!({
                    "path": path, "name": name, "orbital": orbital, "orbRef": format!("lazy/{orbital}.orb"), "places": places,
                    "traits": [{ "name": own, "dispatchMode": "persistedAwaited", "embeds": [] }]
                })
            };
            let pages = serde_json::json!([
                page("Late", "LatePage", "/late", "Hear", serde_json::json!(["Hear", "Bridge"])),
                page("People", "PeoplePage", "/people", "Bridge", serde_json::json!(["Bridge"])),
            ]);
            kernel.register_schema(program(vec![main], pages)).unwrap();
            kernel
        };
        let announced = |kernel: &Arc<RuntimeKernel>, route: &str| {
            let (page, payload) = kernel.program_turn().route_mount_announcement(route, None).unwrap().expect("the route has a page");
            (page, payload.get("traits").cloned())
        };
        let kernel = started();
        // The request names the page's own orbital: that part alone is loaded when the page is announced.
        kernel.ensure_orbital_loaded("Late").unwrap();
        let (page, traits) = announced(&kernel, "/late");
        assert_eq!(page, "LatePage");
        assert_eq!(traits, Some(Value::array(vec![Value::string("Hear"), Value::string("Bridge")])));
        assert!(kernel.lazy_pending().is_empty());

        let kernel = started();
        kernel.ensure_orbital_loaded("Late").unwrap();
        let request: crate::effects::response::EventRequest = from_json_value(&serde_json::json!({ "event": "INIT", "clientId": "page-1", "route": "/late", "mount": [{ "trait": "Hear", "event": "INIT" }] })).unwrap();
        kernel.host_turn(Some("page-1")).record_request_mount("Late", &request);
        assert!(kernel.trait_mounted("Hear") && kernel.trait_mounted("Bridge"), "the client holds every trait of the page it opened");

        let control = started();
        assert_eq!(announced(&control, "/people").0, "PeoplePage");
        assert_eq!(control.lazy_pending(), ["Late"], "control: a part the page needs nothing of stays unloaded");
    }

    #[test]
    fn an_event_a_lazy_orbital_listens_to_loads_it_and_is_delivered_like_an_eager_one() {
        let source = files(false, false);
        let lazy = kernel_with(Some(source.clone()), false);
        let delivered = lazy.program_turn().dispatch("Emitter", None, "GO", Value::Null).unwrap();
        assert_eq!(source.reads.load(Ordering::SeqCst), 1);
        assert_eq!(lazy.program_turn().get_state("Hear", None).unwrap().current_state, "heard");

        let eager = RuntimeKernel::new(
            RuntimeEnvironment::Server,
            Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
            KernelConfig::new(crate::support::SCHEDULER),
        );
        let main = orbital(
            "Main",
            "Note",
            emitter(),
            serde_json::json!([{ "name": "Home", "path": "/", "traits": [{ "ref": "Emitter" }] }]),
        );
        let late = orbital("Late", "Memo", hear(false), serde_json::json!([]));
        eager
            .register_schema(program(vec![main, late], serde_json::json!([])))
            .unwrap();
        let expected = eager.program_turn().dispatch("Emitter", None, "GO", Value::Null).unwrap();
        assert_eq!(
            eager.program_turn().get_state("Hear", None).unwrap().current_state,
            "heard"
        );
        let names = |outcomes: &[(String, ProcessEventResult)]| {
            outcomes.iter().map(|(t, _)| t.clone()).collect::<Vec<_>>()
        };
        assert_eq!(
            names(&delivered),
            names(&expected),
            "the same traits step in the same order"
        );
    }

    /// Two lazy parts, each with one trait that hears PING; keeps the registration that was published as each file was read.
    struct LateParts {
        kernel: std::sync::OnceLock<std::sync::Weak<RuntimeKernel>>,
        read_at: std::sync::Mutex<Vec<u64>>,
        missing: Option<&'static str>,
    }

    impl LazySource for LateParts {
        fn read(&self, file: &str) -> Result<LazyProgram, String> {
            if self.missing == Some(file) {
                return Err(format!("{file}: no such file"));
            }
            let kernel = self.kernel.get().and_then(std::sync::Weak::upgrade).expect("the kernel reads it");
            self.read_at.lock().unwrap().push(kernel.program().registrations);
            let schema = if file == "lazy/Late.orb" { late_program(false) } else { renamed(&late_program(false)) };
            Ok(LazyProgram { schema })
        }
    }

    /// The second part: the first one under other names.
    fn renamed<T: serde::Serialize + serde::de::DeserializeOwned>(part: &T) -> T {
        let text = serde_json::to_string(part).unwrap().replace("Late", "Later").replace("Hear\"", "Hark\"").replace("Memo", "Jot").replace("/late", "/later");
        orbital_core_base::json_value::from_json_str(&text).unwrap()
    }

    fn late_parts(missing: Option<&'static str>) -> (Arc<RuntimeKernel>, Arc<LateParts>) {
        let source = Arc::new(LateParts { kernel: std::sync::OnceLock::new(), read_at: std::sync::Mutex::default(), missing });
        let kernel = bare_kernel();
        source.kernel.set(Arc::downgrade(&kernel)).unwrap();
        kernel.set_lazy_source(source.clone() as Arc<dyn LazySource>);
        let main = orbital("Main", "Note", emitter(), serde_json::json!([{ "name": "Home", "path": "/", "traits": [{ "ref": "Emitter" }] }]));
        let first = late_page(false);
        let pages = serde_json::json!([first[0], renamed(&first[0])]);
        kernel.register_schema(program(vec![main], pages)).unwrap();
        (kernel, source)
    }

    // Each publication works out facts of the whole program again, so parts needed together are published together.
    #[test]
    fn the_parts_that_hear_one_event_are_loaded_in_one_registration() {
        let (kernel, source) = late_parts(None);
        kernel.program_turn().dispatch("Emitter", None, "GO", Value::Null).unwrap();
        for name in ["Hear", "Hark"] {
            assert_eq!(kernel.program_turn().get_state(name, None).unwrap().current_state, "heard");
        }
        let read_at = source.read_at.lock().unwrap().clone();
        assert_eq!(read_at.len(), 2, "each file is read once");
        assert_eq!(read_at[0], read_at[1], "the first part was published before the second was read");
    }

    #[test]
    fn a_part_that_cannot_be_read_does_not_keep_the_part_loaded_with_it_out() {
        let (kernel, _source) = late_parts(Some("lazy/Later.orb"));
        let refused = kernel.ensure_orbitals_loaded(&["Late".to_string(), "Later".to_string()]).unwrap_err();
        assert!(matches!(&refused, KernelError::LazyLoad { orbital, .. } if orbital == "Later"), "{refused:?}");
        assert!(kernel.get_orbital("Late").is_some());
    }

    #[test]
    fn a_first_part_that_cannot_be_read_does_not_keep_the_second_out() {
        let (kernel, _source) = late_parts(Some("lazy/Late.orb"));
        let refused = kernel.ensure_orbitals_loaded(&["Late".to_string(), "Later".to_string()]).unwrap_err();
        assert!(matches!(&refused, KernelError::LazyLoad { orbital, .. } if orbital == "Late"), "{refused:?}");
        assert!(kernel.get_orbital("Later").is_some());
    }

    #[test]
    fn two_parts_that_cannot_be_loaded_are_each_named() {
        let (kernel, _pending) = two_read_parts();
        let files = vec![
            ("lazy/Late.orb".to_string(), LazyProgram { schema: renamed(&late_program(false)) }),
            ("lazy/Later.orb".to_string(), LazyProgram { schema: late_program(false) }),
        ];
        let refused = kernel.load_lazy_files(files).unwrap();
        assert_eq!(refused.iter().map(|(file, _)| file.as_str()).collect::<Vec<_>>(), ["lazy/Late.orb", "lazy/Later.orb"], "{refused:?}");
        let unread = kernel.ensure_orbitals_loaded(&["Late".to_string(), "Later".to_string()]).unwrap_err();
        assert!(matches!(&unread, KernelError::LazyParts(each) if each.len() == 2), "{unread:?}");
        assert_eq!(kernel.lazy_pending(), ["Late", "Later"]);
    }

    /// A kernel whose host reads files, holding two pending parts; answers how many were pending as each part landed.
    fn two_read_parts() -> (Arc<RuntimeKernel>, Arc<std::sync::Mutex<Vec<usize>>>) {
        let kernel = bare_kernel();
        kernel.set_lazy_source(Arc::new(HostReadLazy));
        let main = orbital("Main", "Note", emitter(), serde_json::json!([{ "name": "Home", "path": "/", "traits": [{ "ref": "Emitter" }] }]));
        let first = late_page(false);
        kernel.register_schema(program(vec![main], serde_json::json!([first[0], renamed(&first[0])]))).unwrap();
        let pending = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = Arc::clone(&pending);
        kernel.on_lazy_loaded(Arc::new(move |kernel: &RuntimeKernel, _: &OrbitalSchema| seen.lock().unwrap().push(kernel.lazy_pending().len())));
        (kernel, pending)
    }

    #[test]
    fn the_files_a_host_read_together_are_published_once() {
        let (kernel, pending) = two_read_parts();
        let files = vec![
            ("lazy/Late.orb".to_string(), LazyProgram { schema: late_program(false) }),
            ("lazy/Later.orb".to_string(), LazyProgram { schema: renamed(&late_program(false)) }),
        ];
        let refused = kernel.load_lazy_files(files).unwrap();
        assert!(refused.is_empty(), "control: both are taken: {refused:?}");
        assert_eq!(*pending.lock().unwrap(), [0, 0], "a part was published without the other");
    }

    #[test]
    fn a_file_that_does_not_hold_its_part_fails_alone() {
        let (kernel, _pending) = two_read_parts();
        let files = vec![
            ("lazy/Late.orb".to_string(), LazyProgram { schema: late_program(false) }),
            ("lazy/Later.orb".to_string(), LazyProgram { schema: late_program(false) }),
        ];
        let refused = kernel.load_lazy_files(files).unwrap();
        assert!(matches!(&refused[..], [(file, KernelError::LazyLoad { orbital, .. })] if file == "lazy/Later.orb" && orbital == "Later"), "{refused:?}");
        assert_eq!(kernel.lazy_pending(), ["Later"]);
    }

    /// Two owners that need the lazy trait at the same moment, each held after it saw the orbital still pending;
    /// answers how many times the file was read.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    fn reads_when_two_owners_load_at_once() -> usize {
        let source = files(false, false);
        let kernel = kernel_with(Some(source.clone()), false);
        let kernel = Arc::new(kernel);
        let schedule = crate::kernel::schedule::Schedule::new();
        kernel.follow_schedule(schedule.clone(), "program");
        let load = || {
            let kernel = kernel.clone();
            std::thread::spawn(move || kernel.ensure_trait_loaded("Hear").unwrap())
        };
        let (loading_a, loading_b) = (load(), load());
        assert_eq!(schedule.await_parked(2), ["program:lazy-load", "program:lazy-load"], "both owners are held where they saw the orbital pending");
        schedule.run_free();
        loading_a.join().unwrap();
        loading_b.join().unwrap();
        source.reads.load(Ordering::SeqCst)
    }

    // G-ORBITAL-CORE-248: a lazy orbital is loaded by one kernel; another that needs it meanwhile waits and finds it loaded.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    #[test]
    fn a_lazy_orbital_two_owners_need_at_once_is_loaded_once() {
        assert_eq!(reads_when_two_owners_load_at_once(), 1, "two owners each loaded and registered the lazy orbital");
    }

    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    #[test]
    fn control_a_lazy_orbital_two_owners_need_one_after_the_other_is_loaded_once() {
        let source = files(false, false);
        let kernel = kernel_with(Some(source.clone()), false);
        kernel.ensure_trait_loaded("Hear").unwrap();
        kernel.ensure_trait_loaded("Hear").unwrap();
        assert_eq!(source.reads.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_direct_dispatch_to_a_lazy_trait_loads_it() {
        let source = files(false, false);
        let kernel = kernel_with(Some(source.clone()), false);
        kernel.program_turn().dispatch("Hear", None, "HEARD", Value::Null).unwrap();
        assert_eq!(
            kernel.program_turn().get_state("Hear", None).unwrap().current_state,
            "heard"
        );
        let nobody = kernel.program_turn().dispatch("Nobody", None, "HEARD", Value::Null);
        assert!(
            !matches!(nobody, Err(KernelError::LazyLoad { .. })),
            "control: a trait no stub owns loads nothing"
        );
        assert_eq!(source.reads.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_lazy_orbital_that_ticks_is_loaded_when_the_program_registers() {
        let source = files(true, false);
        let kernel = kernel_with(Some(source.clone()), true);
        assert!(kernel.lazy_pending().is_empty());
        assert_eq!(source.reads.load(Ordering::SeqCst), 1);
        let quiet = files(false, false);
        let control = kernel_with(Some(quiet.clone()), false);
        assert_eq!(
            control.lazy_pending(),
            ["Late"],
            "control: one that does not tick stays pending"
        );
    }

    #[test]
    fn a_lazy_file_that_cannot_be_read_fails_naming_the_orbital() {
        let kernel = kernel_with(Some(files(false, true)), false);
        let error = kernel
            .program_turn()
            .dispatch("Hear", None, "HEARD", Value::Null)
            .unwrap_err();
        match error {
            KernelError::LazyLoad { orbital, reason } => {
                assert_eq!(orbital, "Late");
                assert!(reason.contains("lazy/Late.orb"), "{reason}");
            }
            other => panic!("expected LazyLoad, got {other}"),
        }
        assert_eq!(
            kernel.lazy_pending(),
            ["Late"],
            "a failed load leaves the stub in place"
        );
        assert!(
            kernel.program_turn().dispatch("Emitter", None, "GO", Value::Null).is_err(),
            "the delivery to the lazy listener fails, it is not dropped"
        );
    }

    #[test]
    fn a_fork_inherits_the_stubs_and_loads_on_its_own() {
        let source = files(false, false);
        let kernel = kernel_with(Some(source.clone()), false);
        let fork = kernel
            .fork_session(
                Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
                KernelConfig::new(crate::support::SCHEDULER),
            )
            .unwrap();
        assert_eq!(fork.lazy_pending(), ["Late"]);
        fork.program_turn().dispatch("Emitter", None, "GO", Value::Null).unwrap();
        assert_eq!(fork.program_turn().get_state("Hear", None).unwrap().current_state, "heard");
        assert_eq!(
            kernel.lazy_pending(),
            ["Late"],
            "the parent is not changed by its fork"
        );
    }

    fn listener_orbital(name: &str, trait_name: &str) -> serde_json::Value {
        let mut def = hear(false);
        def["name"] = serde_json::json!(trait_name);
        orbital(name, &format!("{name}Row"), def, serde_json::json!([]))
    }

    fn fan_out(kernel: &RuntimeKernel) -> Vec<String> {
        let outcomes = kernel.program_turn().dispatch("Emitter", None, "GO", Value::Null).unwrap();
        outcomes.into_iter().map(|(trait_name, _)| trait_name).collect()
    }

    #[test]
    fn a_lazy_orbitals_listener_keeps_the_place_its_eager_twin_has_in_the_fan_out() {
        let main = || orbital("Main", "Note", emitter(), serde_json::json!([{ "name": "Home", "path": "/", "traits": [{ "ref": "Emitter" }] }]));
        let others = || [listener_orbital("Before", "Pre"), listener_orbital("After", "Post")];
        for (index, after) in [(0usize, None), (1, Some("Main")), (2, Some("Before")), (3, Some("After"))] {
            let mut eager_order = vec![main(), others()[0].clone(), others()[1].clone()];
            eager_order.insert(index, orbital("Late", "Memo", hear(false), serde_json::json!([])));
            let eager = RuntimeKernel::new(
                RuntimeEnvironment::Server,
                Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
                KernelConfig::new(crate::support::SCHEDULER),
            );
            eager.register_schema(program(eager_order, serde_json::json!([]))).unwrap();
            let expected = fan_out(&eager);
            assert_eq!(expected.len(), 4, "the emitter and three listeners step: {expected:?}");

            let lazy = RuntimeKernel::new(
                RuntimeEnvironment::Server,
                Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
                KernelConfig::new(crate::support::SCHEDULER),
            );
            lazy.set_lazy_source(files(false, false));
            let mut page = late_page(false);
            if let Some(after) = after {
                page[0]["after"] = serde_json::json!(after);
            }
            lazy.register_schema(program(vec![main(), others()[0].clone(), others()[1].clone()], page)).unwrap();
            assert_eq!(fan_out(&lazy), expected, "lazy orbital at position {index}");
        }
    }

    #[test]
    fn a_lazy_orbital_that_follows_an_orbital_the_program_lacks_is_refused() {
        let kernel = RuntimeKernel::new(
            RuntimeEnvironment::Server,
            Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
            KernelConfig::new(crate::support::SCHEDULER),
        );
        kernel.set_lazy_source(files(false, false));
        let mut page = late_page(false);
        page[0]["after"] = serde_json::json!("Ghost");
        let main = orbital("Main", "Note", emitter(), serde_json::json!([]));
        let refused = kernel.register_schema(program(vec![main], page)).unwrap_err();
        assert!(refused.to_string().contains("Ghost"), "{refused}");
    }

    #[test]
    fn a_client_only_lazy_trait_on_a_route_never_triggers_a_server_load() {
        let source = files(false, false);
        let kernel = kernel_with(Some(source.clone()), false);
        let mut client = late_page(false);
        client[0]["traits"][0]["dispatchMode"] = serde_json::json!("hybridClientOnly");
        client[0]["places"] = serde_json::json!(["Hear"]);
        let main = orbital("Main", "Note", emitter(), serde_json::json!([]));
        let fresh = RuntimeKernel::new(
            RuntimeEnvironment::Server,
            Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
            KernelConfig::new(crate::support::SCHEDULER),
        );
        fresh.set_lazy_source(source.clone());
        fresh.register_schema(program(vec![main], client)).unwrap();
        fresh.program_turn().dispatch("Emitter", None, "GO", Value::Null).unwrap();
        assert_eq!(source.reads.load(Ordering::SeqCst), 0, "a [client] trait on a route is the browser's, not the server's");
        assert_eq!(fresh.lazy_pending(), ["Late"]);

        let mut unrouted = late_page(false);
        unrouted[0]["traits"][0]["dispatchMode"] = serde_json::json!("hybridClientOnly");
        let main = orbital("Main", "Note", emitter(), serde_json::json!([]));
        let boot = RuntimeKernel::new(
            RuntimeEnvironment::Server,
            Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
            KernelConfig::new(crate::support::SCHEDULER),
        );
        boot.set_lazy_source(source.clone());
        boot.register_schema(program(vec![main], unrouted)).unwrap();
        boot.program_turn().dispatch("Emitter", None, "GO", Value::Null).unwrap();
        assert_eq!(source.reads.load(Ordering::SeqCst), 1, "control: a [client] trait no route places is the host's, so it loads");

        kernel.program_turn().dispatch("Emitter", None, "GO", Value::Null).unwrap();
        assert_eq!(source.reads.load(Ordering::SeqCst), 2, "control: a server trait loads");
    }

    /// What a kernel holds of the registered program: its schemas, traits and entity definitions, by name.
    fn registered(kernel: &RuntimeKernel) -> (Vec<String>, Vec<String>, Vec<String>) {
        let registered = kernel.program();
        let mut schemas: Vec<String> = registered.schemas.keys().cloned().collect();
        let mut traits: Vec<String> = registered.trait_definitions.keys().cloned().collect();
        let mut entities: Vec<String> = registered.entity_definitions.keys().cloned().collect();
        schemas.sort();
        traits.sort();
        entities.sort();
        (schemas, traits, entities)
    }

    // P-058 W15: the registered program is one value replaced whole; a registration refused part way publishes nothing.
    #[test]
    fn w15_a_registration_refused_part_way_leaves_the_registered_program_as_it_was() {
        let kernel = bare_kernel();
        kernel.set_lazy_source(files(true, true));
        let before = registered(&kernel);
        let main = orbital("Main", "Note", emitter(), serde_json::json!([{ "name": "Home", "path": "/", "traits": [{ "ref": "Emitter" }] }]));
        let refused = kernel.register_schema(program(vec![main], late_page(true)));
        assert!(matches!(refused, Err(KernelError::LazyLoad { .. })), "the boot-loaded lazy file is missing: {refused:?}");
        assert_eq!(registered(&kernel), before, "a refused registration published part of its program");
    }

    /// What a kernel holds of the registered program beside its tables: egress, lazy stubs, os grants, the dispatch
    /// kernel, locales, nav pages and listeners.
    fn program_state(kernel: &RuntimeKernel) -> String {
        format!(
            "{:?} {:?} {:?} {:?} {:?} {:?} {}",
            kernel.egress(),
            kernel.lazy_pending(),
            kernel.os_grants(),
            kernel.dispatch_kernel_mounts(),
            kernel.locale_refusal(Some("xx")),
            kernel.program().nav_pages.0,
            kernel.program().listeners.count(),
        )
    }

    fn declaring(mut schema: OrbitalSchema) -> OrbitalSchema {
        let declared: OrbitalSchema = from_json_value(&serde_json::json!({
            "name": "App", "typeContractVersion": 1, "orbitals": [],
            "egress": ["https://a.example"], "locales": ["en", "ar"], "messages": { "en": { "hi": "Hi" } },
            "osGrants": { "exec": ["git"] }, "dispatchKernel": { "trait": "Emitter", "mount": ["Emitter"] },
            "deployment": { "unit-a": ["Main"] }
        }))
        .unwrap();
        schema.egress = declared.egress;
        schema.locales = declared.locales;
        schema.messages = declared.messages;
        schema.os_grants = declared.os_grants;
        schema.dispatch_kernel = declared.dispatch_kernel;
        schema.deployment = declared.deployment;
        schema
    }

    #[test]
    fn w15_a_refused_registration_leaves_no_program_state_outside_the_snapshot() {
        let kernel = bare_kernel();
        kernel.set_lazy_source(files(true, true));
        let before = program_state(&kernel);
        let main = orbital("Main", "Note", emitter(), serde_json::json!([{ "name": "Home", "path": "/", "label": "Home", "traits": [{ "ref": "Emitter" }] }]));
        let refused = kernel.register_schema(declaring(program(vec![main], late_page(true))));
        assert!(matches!(refused, Err(KernelError::LazyLoad { .. })), "the boot-loaded lazy file is missing: {refused:?}");
        assert_eq!(program_state(&kernel), before, "a refused registration left program state written");
    }

    #[test]
    fn w15_control_a_registration_that_succeeds_writes_its_program_state() {
        let kernel = bare_kernel();
        kernel.set_lazy_source(files(true, false));
        let before = program_state(&kernel);
        let main = orbital("Main", "Note", emitter(), serde_json::json!([{ "name": "Home", "path": "/", "label": "Home", "traits": [{ "ref": "Emitter" }] }]));
        kernel.register_schema(declaring(program(vec![main], late_page(true)))).unwrap();
        let after = program_state(&kernel);
        assert_ne!(after, before);
        assert!(after.contains("https://a.example") && after.contains("Emitter") && after.contains("Home"), "{after}");
    }

    #[test]
    fn w15_control_a_registration_that_succeeds_is_seen_whole() {
        let kernel = bare_kernel();
        kernel.set_lazy_source(files(true, false));
        let main = orbital("Main", "Note", emitter(), serde_json::json!([{ "name": "Home", "path": "/", "traits": [{ "ref": "Emitter" }] }]));
        kernel.register_schema(program(vec![main], late_page(true))).unwrap();
        let (schemas, traits, _) = registered(&kernel);
        assert!(schemas.contains(&"App".to_string()), "{schemas:?}");
        assert!(traits.contains(&"Emitter".to_string()) && traits.contains(&"Hear".to_string()), "{traits:?}");
    }

    #[test]
    fn a_fork_fans_out_in_its_parents_order() {
        let main = orbital("Main", "Note", emitter(), serde_json::json!([]));
        let mut page = late_page(false);
        page[0]["after"] = serde_json::json!("Before");
        let parent = RuntimeKernel::new(
            RuntimeEnvironment::Server,
            Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
            KernelConfig::new(crate::support::SCHEDULER),
        );
        parent.set_lazy_source(files(false, false));
        parent.register_schema(program(vec![main, listener_orbital("Before", "Pre"), listener_orbital("After", "Post")], page)).unwrap();
        let fork = parent
            .fork_session(Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER))
            .unwrap();
        assert_eq!(fan_out(&fork), fan_out(&parent));
    }

    #[test]
    fn a_client_port_registers_a_program_whose_lazy_page_ticks_in_the_background_and_keeps_it_pending() {
        let kernel = bare_kernel();
        kernel.set_lazy_source(Arc::new(HostReadLazy));
        let main = orbital("Main", "Note", emitter(), serde_json::json!([{ "name": "Home", "path": "/", "traits": [{ "ref": "Emitter" }] }]));
        kernel.register_schema(program(vec![main], late_page(true))).expect("the host reads the page's file when it opens");
        assert_eq!(kernel.lazy_pending(), ["Late"]);
    }

    #[test]
    fn a_listener_of_a_lazy_page_the_host_has_not_opened_gets_nothing_and_one_opened_gets_the_event() {
        let kernel = bare_kernel();
        kernel.set_lazy_source(Arc::new(HostReadLazy));
        let main = orbital("Main", "Note", emitter(), serde_json::json!([{ "name": "Home", "path": "/", "traits": [{ "ref": "Emitter" }] }]));
        kernel.register_schema(program(vec![main], late_page(false))).unwrap();
        assert_eq!(fan_out(&kernel), ["Emitter"], "no page opened: the host-read stub is skipped, not delivered to");
        assert_eq!(kernel.lazy_pending(), ["Late"]);
        kernel.load_orbital_from("Late", LazyProgram { schema: late_program(false) }).unwrap();
        assert_eq!(fan_out(&kernel), ["Emitter", "Hear"], "once the host opened the page the listener is delivered to");
        assert_eq!(kernel.program_turn().get_state("Hear", None).unwrap().current_state, "heard");
    }

    struct MemoHeard;

    impl LazySource for MemoHeard {
        fn read(&self, _file: &str) -> Result<LazyProgram, String> {
            let mut def = hear(false);
            def["linkedEntity"] = serde_json::json!("Memo");
            let schema = serde_json::json!({ "name": "Late", "typeContractVersion": 1, "orbitals": [orbital("Late", "Memo", def, serde_json::json!([]))] });
            Ok(LazyProgram { schema: from_json_value(&schema).map_err(|e| e.to_string())? })
        }
    }

    fn holding_a_frame(row: serde_json::Value) -> (Arc<RuntimeKernel>, crate::kernel::process::ProcessId) {
        let kernel = bare_kernel();
        kernel.set_lazy_source(Arc::new(MemoHeard));
        kernel.register_schema(program(vec![orbital("Main", "Note", emitter(), serde_json::json!([]))], late_page(false))).unwrap();
        let key = crate::kernel::process::ProcessId::viewer("ana");
        kernel.records.write_states_with(&key, |_| {});
        let row: Value = from_json_value(&row).unwrap();
        kernel.records.write_frames_with(key.borrowed(), |frames| frames.insert(("Hear".to_string(), RUNTIME_SINGLETON.to_string()), crate::shared_entity::SharedEntity::from_value(row)));
        (kernel, key)
    }

    fn holds_the_frame(kernel: &RuntimeKernel, key: &crate::kernel::process::ProcessId) -> bool {
        kernel.records.read_at(key.borrowed(), |record| record.frames.get_at("Hear", RUNTIME_SINGLETON).is_some()) == Some(true)
    }

    fn answers_within_bound<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
        let (told, done) = std::sync::mpsc::channel();
        std::thread::spawn(move || told.send(work()));
        done.recv_timeout(std::time::Duration::from_secs(5)).expect("the wait never ended")
    }

    #[test]
    fn a_lazy_load_has_a_held_owner_refuse_its_misfit_frame_and_returns() {
        use crate::kernel::owners::ProcCommand;
        use crate::kernel::process::ProcessId;
        let (kernel, key) = holding_a_frame(serde_json::json!({ "id": 5 }));
        kernel.proc_command(&ProcCommand::Hold { id: key.clone() }, &ProcessId::Program).expect("held");
        let loading = Arc::clone(&kernel);
        answers_within_bound(move || loading.ensure_orbital_loaded("Late")).unwrap();
        assert!(!holds_the_frame(&kernel, &key));
    }

    #[test]
    fn a_judgement_runs_before_the_mail_queued_ahead_of_it() {
        let (kernel, key) = holding_a_frame(serde_json::json!({ "id": 5 }));
        let seen = Arc::new(std::sync::Mutex::new(None));
        let (put, own) = (Arc::clone(&seen), key.clone());
        kernel.post_process_run(key.clone(), Box::new(move |turn| *put.lock().unwrap() = Some(holds_the_frame(turn.kernel(), &own))));
        kernel.ensure_orbital_loaded("Late").unwrap();
        kernel.settle_host_work();
        assert_eq!(*seen.lock().unwrap(), Some(false));
    }

    #[test]
    fn control_a_lazy_load_refuses_a_misfit_frame_and_keeps_a_fitting_one() {
        for (row, kept) in [(serde_json::json!({ "id": 5 }), false), (serde_json::json!({ "id": "a" }), true)] {
            let (kernel, key) = holding_a_frame(row);
            kernel.ensure_orbital_loaded("Late").unwrap();
            assert_eq!(holds_the_frame(&kernel, &key), kept);
        }
    }

    /// A store that stops a load where it binds `Memo`'s collection: the part is published, the loader has done nothing
    /// more.
    struct StopsAtBind {
        inner: InMemoryEntityCache,
        reached: std::sync::Mutex<std::sync::mpsc::Sender<()>>,
        release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl EntitySource for StopsAtBind {
        fn read(&self, entity_type: &str, id: &str) -> Result<Arc<Value>, String> {
            self.inner.read(entity_type, id)
        }
        fn write(&self, entity_type: &str, id: &str, data: &Value) -> Result<Value, String> {
            self.inner.write(entity_type, id, data)
        }
        fn create(&self, entity_type: &str, data: &Value) -> Result<Value, String> {
            self.inner.create(entity_type, data)
        }
        fn delete(&self, entity_type: &str, id: &str) -> Result<(), String> {
            self.inner.delete(entity_type, id)
        }
        fn clear(&self) -> Result<(), String> {
            self.inner.clear()
        }
        fn count(&self) -> Result<usize, String> {
            self.inner.count()
        }
        fn list(&self, entity_type: &str) -> Result<Vec<Arc<Value>>, String> {
            self.inner.list(entity_type)
        }
        fn bind_collection(&self, entity_type: &str, collection: &str) {
            self.inner.bind_collection(entity_type, collection);
            if entity_type == "Memo" {
                self.reached.lock().unwrap().send(()).unwrap();
                self.release.lock().unwrap().recv_timeout(std::time::Duration::from_secs(5)).expect("never released");
            }
        }
    }

    struct StoredMemoHeard;

    impl LazySource for StoredMemoHeard {
        fn read(&self, _file: &str) -> Result<LazyProgram, String> {
            let mut def = hear(false);
            def["linkedEntity"] = serde_json::json!("Memo");
            let mut part = orbital("Late", "Memo", def, serde_json::json!([]));
            part["entity"]["collection"] = serde_json::json!("memos");
            let schema = serde_json::json!({ "name": "Late", "typeContractVersion": 1, "orbitals": [part] });
            Ok(LazyProgram { schema: from_json_value(&schema).map_err(|e| e.to_string())? })
        }
    }

    #[test]
    fn a_lazy_parts_judgement_is_in_its_owners_mailbox_when_the_part_becomes_visible() {
        let (reached, at_bind) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        let store = StopsAtBind { inner: InMemoryEntityCache::new(), reached: std::sync::Mutex::new(reached), release: std::sync::Mutex::new(released) };
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(store) as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
        kernel.set_lazy_source(Arc::new(StoredMemoHeard));
        kernel.register_schema(program(vec![orbital("Main", "Note", emitter(), serde_json::json!([]))], late_page(false))).unwrap();
        let key = crate::kernel::process::ProcessId::viewer("ana");
        kernel.records.write_states_with(&key, |_| {});
        assert!(kernel.owner_pool().take_judgements(&key).is_empty(), "control: nothing to judge before the load");
        let loading = Arc::clone(&kernel);
        let load = std::thread::spawn(move || loading.ensure_orbital_loaded("Late"));
        at_bind.recv_timeout(std::time::Duration::from_secs(5)).expect("the load never bound the part's store");
        assert!(kernel.lazy_pending().is_empty(), "a turn can see the part");
        assert_eq!(kernel.owner_pool().take_judgements(&key).len(), 1, "and its owner's judgement is already there");
        release.send(()).unwrap();
        load.join().unwrap().unwrap();
    }

    #[test]
    fn control_a_refused_lazy_load_posts_no_judgement() {
        let kernel = kernel_with(Some(files(false, true)), false);
        let key = crate::kernel::process::ProcessId::viewer("ana");
        kernel.records.write_states_with(&key, |_| {});
        kernel.ensure_orbital_loaded("Late").unwrap_err();
        assert!(kernel.owner_pool().take_judgements(&key).is_empty());
    }

    #[test]
    fn a_judgement_reads_the_program_it_was_posted_with_not_the_registered_one() {
        let (loaded, _) = holding_a_frame(serde_json::json!({ "id": "a" }));
        loaded.ensure_orbital_loaded("Late").unwrap();
        for (row, kept) in [(serde_json::json!({ "id": 5 }), false), (serde_json::json!({ "id": "a" }), true)] {
            let (pending, key) = holding_a_frame(row);
            pending.refuse_own_held_frames(&loaded.program(), &key, &["Hear".to_string()]);
            assert_eq!(holds_the_frame(&pending, &key), kept);
            assert_eq!(pending.lazy_pending(), ["Late"]);
        }
    }

    #[test]
    fn a_turn_judges_its_own_frames_before_it_steps_even_when_the_load_came_earlier() {
        for (row, kept) in [(serde_json::json!({ "id": 5 }), false), (serde_json::json!({ "id": "a" }), true)] {
            let (kernel, key) = holding_a_frame(row);
            let seen = Arc::new(std::sync::Mutex::new(None));
            let (put, own) = (Arc::clone(&seen), key.clone());
            kernel.post_process_run(
                key.clone(),
                Box::new(move |turn| {
                    turn.kernel().ensure_trait_loaded("Hear").expect("loaded");
                    turn.load_trait("Hear").expect("loaded");
                    *put.lock().unwrap() = Some(holds_the_frame(turn.kernel(), &own));
                }),
            );
            kernel.settle_host_work();
            assert_eq!(*seen.lock().unwrap(), Some(kept));
        }
    }

    #[test]
    fn a_reregistration_has_a_held_driver_take_its_end_and_returns() {
        use crate::kernel::owners::ProcCommand;
        use crate::kernel::process::ProcessId;
        use crate::kernel::scheduler::host_wait::OwnersAnswer;
        let kernel = kernel_with(None, false);
        let driver = ProcessId::driver("Memo");
        // Mail makes the driver's process, which a hold needs to exist.
        kernel.owner_pool().tell_driver(driver.clone(), crate::kernel::store_park::DriverMail::Registered(OwnersAnswer::pair().0));
        kernel.proc_command(&ProcCommand::Hold { id: driver }, &ProcessId::Program).expect("held");
        let again = Arc::clone(&kernel);
        answers_within_bound(move || again.reregister_schema(program(vec![orbital("Main", "Note", emitter(), serde_json::json!([]))], late_page(false)))).unwrap();
    }

    #[test]
    fn a_wait_for_owners_that_nothing_runnable_can_end_is_refused_not_slept_on() {
        use crate::kernel::scheduler::host_wait::OwnersAnswer;
        let kernel = bare_kernel();
        let (answer, answered) = OwnersAnswer::pair();
        let (waiting, slot) = (Arc::clone(&kernel), Arc::clone(&answered));
        let refused = answers_within_bound(move || waiting.wait_for_owners(&slot));
        assert!(matches!(refused, Err(KernelError::SelfWait(_))));
        drop(answer);
        kernel.wait_for_owners(&answered).unwrap();
    }

    struct Named(&'static str);

    impl LazySource for Named {
        fn read(&self, _file: &str) -> Result<LazyProgram, String> {
            let mut schema = late_program(false);
            schema.name = self.0.into();
            Ok(LazyProgram { schema })
        }
    }

    #[test]
    fn a_lazy_file_named_like_the_host_program_is_refused_and_the_hosts_pages_stay() {
        let kernel = bare_kernel();
        kernel.set_lazy_source(Arc::new(Named("App")));
        let main = orbital("Main", "Note", emitter(), serde_json::json!([{ "name": "Home", "path": "/", "traits": [{ "ref": "Emitter" }] }]));
        kernel.register_schema(program(vec![main], late_page(false))).unwrap();
        let refused = kernel.ensure_orbital_loaded("Late").unwrap_err();
        assert!(matches!(refused, KernelError::LazyLoad { .. }), "{refused}");
        let text = refused.to_string();
        assert!(text.contains("App") && text.contains("Late"), "{text}");
        let host = kernel.registered_schema("App").unwrap();
        assert_eq!(host.orbitals.len(), 1);
        assert_eq!(host.orbitals[0].name, "Main");
    }

    #[test]
    fn a_lazy_file_with_its_own_name_loads_and_the_host_registering_again_is_refused() {
        let kernel = bare_kernel();
        kernel.set_lazy_source(Arc::new(Named("Late")));
        let main = || orbital("Main", "Note", emitter(), serde_json::json!([]));
        kernel.register_schema(program(vec![main()], late_page(false))).unwrap();
        kernel.ensure_orbital_loaded("Late").unwrap();
        assert!(kernel.registered_schema("Late").is_some(), "control: its own name loads");
        assert!(kernel.registered_schema("App").is_some());
        let again = kernel.register_schema(program(vec![main(), listener_orbital("Extra", "Pre")], serde_json::json!([]))).unwrap_err();
        assert!(matches!(&again, KernelError::DuplicateProgram { program } if program == "App"), "{again}");
        assert_eq!(kernel.registered_schema("App").unwrap().orbitals.len(), 1, "the first program stays");
    }

    fn main_app() -> OrbitalSchema {
        program(vec![orbital("Main", "Note", emitter(), serde_json::json!([]))], serde_json::json!([]))
    }

    fn second_app(entity: &str, trait_name: &str) -> OrbitalSchema {
        let mut schema = program(vec![listener_orbital("Side", trait_name)], serde_json::json!([]));
        schema.name = "Other".into();
        let EntityRef::Inline(def) = &mut schema.orbitals[0].entity else { panic!("inline entity") };
        def.name = entity.into();
        schema
    }

    fn registered_main() -> Arc<RuntimeKernel> {
        let kernel = bare_kernel();
        kernel.register_schema(main_app()).unwrap();
        kernel
    }

    #[test]
    fn c47_a_later_program_cannot_replace_an_entitys_policies() {
        let kernel = bare_kernel();
        let mut first = main_app();
        let EntityRef::Inline(def) = &mut first.orbitals[0].entity else { panic!("inline entity") };
        def.read_policy = Some(from_json_value(&serde_json::json!(["=", "@entity.id", "@user.id"])).unwrap());
        kernel.register_schema(first).unwrap();
        let refused = kernel.register_schema(second_app("Note", "Pre")).unwrap_err().to_string();
        assert!(refused.contains("Note") && refused.contains("App"), "{refused}");
        assert!(kernel.registered_schema("Other").is_none());
    }

    #[test]
    fn c82_two_programs_sharing_a_trait_name_refuse() {
        let kernel = registered_main();
        let refused = kernel.register_schema(second_app("Memo", "Emitter")).unwrap_err().to_string();
        assert!(refused.contains("Emitter"), "{refused}");
        assert!(kernel.registered_schema("Other").is_none());
    }

    #[test]
    fn control_c82_two_distinct_programs_register() {
        let kernel = registered_main();
        kernel.register_schema(second_app("Memo", "Pre")).unwrap();
        assert!(kernel.registered_schema("Other").is_some());
    }

    #[test]
    fn c82_an_unresolved_trait_reference_refuses() {
        let mut schema = main_app();
        schema.orbitals[0].traits.push(from_json_value(&serde_json::json!({ "ref": "Ghost" })).unwrap());
        let refused = bare_kernel().register_schema(schema).unwrap_err().to_string();
        assert!(refused.contains("Ghost"), "{refused}");
    }

    fn egress_app() -> Arc<RuntimeKernel> {
        let kernel = bare_kernel();
        let mut schema = main_app();
        schema.egress = Some(vec!["https://a.example".to_string()]);
        kernel.register_schema(schema).unwrap();
        kernel
    }

    #[test]
    fn c82_an_ask_with_no_orbital_reaches_no_origin() {
        let url = Value::string("https://a.example/x");
        assert!(egress_app().egress_refusal("browser/beacon", Some(&url), None).is_some());
    }

    #[test]
    fn control_c82_an_orbitals_own_egress_is_allowed() {
        let url = Value::string("https://a.example/x");
        assert!(egress_app().egress_refusal("browser/beacon", Some(&url), Some("Main")).is_none());
    }

    fn signing_in_at(mut schema: OrbitalSchema, route: &str) -> OrbitalSchema {
        schema.site = Some(from_json_value(&serde_json::json!({ "signIn": route })).unwrap());
        schema
    }

    #[test]
    fn c32_two_programs_naming_different_sign_in_routes_refuse() {
        let kernel = bare_kernel();
        kernel.register_schema(signing_in_at(main_app(), "/login")).unwrap();
        let refused = kernel.register_schema(signing_in_at(second_app("Memo", "Pre"), "/enter")).unwrap_err().to_string();
        assert!(refused.contains("/enter") && refused.contains("/login"), "{refused}");
    }

    #[test]
    fn control_c32_two_programs_naming_one_sign_in_route_register() {
        let kernel = bare_kernel();
        kernel.register_schema(signing_in_at(main_app(), "/login")).unwrap();
        kernel.register_schema(signing_in_at(second_app("Memo", "Pre"), "/login")).unwrap();
    }

    /// A source or observer whose destructor records whether its slot could be read while it ran.
    struct DropProbe {
        kernel: Arc<RuntimeKernel>,
        free: Arc<std::sync::OnceLock<bool>>,
        slot: fn(&LazyOrbitals),
    }

    impl LazySource for DropProbe {
        fn read(&self, file: &str) -> Result<LazyProgram, String> {
            Err(format!("{file}: the probe reads nothing"))
        }
    }

    impl Drop for DropProbe {
        fn drop(&mut self) {
            let (kernel, slot) = (Arc::clone(&self.kernel), self.slot);
            let (read, done) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                slot(&kernel.lazy);
                let _ = read.send(());
            });
            let _ = self.free.set(done.recv_timeout(std::time::Duration::from_secs(1)).is_ok());
        }
    }

    #[test]
    fn set_lazy_source_drops_the_replaced_source_outside_the_lock() {
        let kernel = bare_kernel();
        let free = Arc::new(std::sync::OnceLock::new());
        kernel.set_lazy_source(Arc::new(DropProbe {
            kernel: Arc::clone(&kernel),
            free: Arc::clone(&free),
            slot: |lazy| drop(lazy.source.get()),
        }));
        kernel.set_lazy_source(Arc::new(HostReadLazy));
        assert_eq!(free.get(), Some(&true));
    }

    #[test]
    fn on_lazy_loaded_drops_the_replaced_observer_outside_the_lock() {
        let kernel = bare_kernel();
        let free = Arc::new(std::sync::OnceLock::new());
        let probe = DropProbe {
            kernel: Arc::clone(&kernel),
            free: Arc::clone(&free),
            slot: |lazy| drop(lazy.observer.get()),
        };
        kernel.on_lazy_loaded(Arc::new(move |_: &RuntimeKernel, _: &OrbitalSchema| {
            let _ = &probe;
        }));
        kernel.on_lazy_loaded(Arc::new(|_: &RuntimeKernel, _: &OrbitalSchema| {}));
        assert_eq!(free.get(), Some(&true));
    }

    #[test]
    fn a_nested_lazy_file_sits_beside_the_file_that_lists_it() {
        assert_eq!(joined("", "lazy/A.orb"), "lazy/A.orb");
        assert_eq!(joined("lazy/A.orb", "lazy/B.orb"), "lazy/lazy/B.orb");
    }

    #[test]
    fn a_file_lazy_source_reads_the_lazy_program_beside_the_booted_one() {
        let dir = std::env::temp_dir().join(format!("orbital-file-lazy-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("lazy")).unwrap();
        std::fs::write(
            dir.join("lazy/BlogEN.orb"),
            r#"{"name":"App","typeContractVersion":1,"orbitals":[{"name":"Blog","entity":{"name":"Post","fields":[{"name":"id","type":"string"}]},"traits":[],"pages":[{"name":"BlogPage","path":"/blog","traits":[]}]}]}"#,
        )
        .unwrap();
        let source = FileLazySource::beside(&dir.join("program.orb"));
        let read = source.read("lazy/BlogEN.orb").unwrap();
        assert_eq!(read.schema.orbitals.len(), 1);
        assert!(source.read("lazy/Missing.orb").is_err(), "control: a file that is not there is an error, never an empty program");
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn stub_orbital(entity_ref: serde_json::Value) -> OrbitalSchema {
        from_json_value(&serde_json::json!({
            "name": "XPart", "typeContractVersion": 1,
            "orbitals": [{
                "name": "X", "entity": entity_ref, "traits": [hear(false)],
                "pages": [{ "name": "XPage", "path": "/x", "traits": [{ "ref": "Hear" }] }]
            }]
        }))
        .unwrap()
    }

    struct XPart(serde_json::Value, AtomicUsize);

    impl LazySource for XPart {
        fn read(&self, _file: &str) -> Result<LazyProgram, String> {
            self.1.fetch_add(1, Ordering::SeqCst);
            Ok(LazyProgram { schema: stub_orbital(self.0.clone()) })
        }
    }

    fn split_importer(source: Arc<dyn LazySource>) -> Arc<RuntimeKernel> {
        let kernel = bare_kernel();
        kernel.set_lazy_source(source);
        let entry = orbital("R", "E", emitter(), serde_json::json!([{ "name": "Home", "path": "/", "traits": [{ "ref": "Emitter" }] }]));
        let stub = serde_json::json!({ "name": "X", "entity": { "name": "E2", "fields": [{ "name": "id", "type": "string" }] }, "traits": [] });
        let lazy = serde_json::json!([{
            "path": "/x", "name": "XPage", "orbital": "X", "orbRef": "lazy/X.orb",
            "traits": [{ "name": "Hear", "dispatchMode": "persistedAwaited", "embeds": [], "listens": [{ "event": "PING", "triggers": "HEARD", "source": { "kind": "any" } }] }]
        }]);
        kernel.register_schema(program(vec![entry, stub], lazy)).unwrap();
        kernel
    }

    #[test]
    fn a_lazy_part_merges_into_its_eager_entity_stub_once() {
        let source = Arc::new(XPart(serde_json::json!("X.entity"), AtomicUsize::new(0)));
        let kernel = split_importer(source.clone());
        assert_eq!(kernel.lazy_pending(), ["X"]);
        assert!(kernel.program().entity_definitions.contains_key("E2"), "the stub's entity is known before the part loads");
        kernel.ensure_orbital_loaded("X").unwrap();
        assert!(kernel.lazy_pending().is_empty());
        assert!(kernel.program().trait_definitions.contains_key("Hear"), "the part's trait registered");
        assert_eq!(kernel.program().entity_definitions.len(), 2, "the entity is held once (R's E and the stub's E2)");
        let holders: Vec<_> = kernel.program().schemas.values().flat_map(|s| s.orbitals.iter().filter(|o| o.name == "X").map(|o| (o.traits.len(), matches!(&o.entity, EntityRef::Inline(e) if e.name == "E2")))).collect();
        assert_eq!(holders, [(1, true)], "one orbital X after the merge: the part's traits with the stub's entity");
        kernel.ensure_orbital_loaded("X").unwrap();
        assert_eq!(source.1.load(Ordering::SeqCst), 1, "a second load is a no-op");
    }

    #[test]
    fn a_lazy_part_whose_entity_reference_misses_its_stub_fails_to_load() {
        let source = Arc::new(XPart(serde_json::json!("Y.entity"), AtomicUsize::new(0)));
        let kernel = split_importer(source);
        assert!(matches!(kernel.ensure_orbital_loaded("X"), Err(KernelError::LazyLoad { .. })));
    }

    struct BoundPart;

    impl LazySource for BoundPart {
        fn read(&self, _file: &str) -> Result<LazyProgram, String> {
            let mut body = hear(false);
            body["name"] = "HearBody".into();
            Ok(LazyProgram {
                schema: from_json_value(&serde_json::json!({
                    "name": "XPart", "typeContractVersion": 1,
                    "orbitals": [{
                        "name": "X", "entity": "X.entity",
                        "traits": [{ "body": body, "binding": { "name": "Hear" } }],
                        "pages": [{ "name": "XPage", "path": "/x", "traits": [{ "ref": "Hear" }] }]
                    }]
                }))
                .unwrap(),
            })
        }
    }

    fn registered_x(kernel: &RuntimeKernel) -> serde_json::Value {
        let program = kernel.program();
        let x = program.schemas.values().flat_map(|s| s.orbitals.iter()).find(|o| o.name == "X").unwrap();
        serde_json::to_value(x).unwrap()
    }

    #[test]
    fn a_lazy_part_with_a_bound_trait_registers_as_its_flat_twin() {
        let bound = split_importer(Arc::new(BoundPart));
        bound.ensure_orbital_loaded("X").unwrap();
        let flat = split_importer(Arc::new(XPart(serde_json::json!("X.entity"), AtomicUsize::new(0))));
        flat.ensure_orbital_loaded("X").unwrap();
        assert_eq!(registered_x(&bound), registered_x(&flat));
    }

    struct TwoParts(AtomicUsize);

    impl LazySource for TwoParts {
        fn read(&self, file: &str) -> Result<LazyProgram, String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            let name = file.trim_start_matches("lazy/").trim_end_matches(".orb");
            let trait_def = serde_json::json!({
                "name": format!("Hear{name}"),
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "heard" }],
                    "transitions": [{ "from": "idle", "to": "heard", "event": "HEARD", "effects": [] }]
                }
            });
            Ok(LazyProgram {
                schema: from_json_value(&serde_json::json!({
                    "name": format!("{name}Part"), "typeContractVersion": 1,
                    "orbitals": [orbital(name, &format!("{name}Row"), trait_def, serde_json::json!([]))]
                }))
                .unwrap(),
            })
        }
    }

    fn guarded_parts(guard: serde_json::Value) -> (Arc<TwoParts>, Arc<RuntimeKernel>) {
        let source = Arc::new(TwoParts(AtomicUsize::new(0)));
        let kernel = bare_kernel();
        kernel.set_lazy_source(source.clone() as Arc<dyn LazySource>);
        let mut emitting = emitter();
        emitting["stateMachine"]["transitions"][0]["effects"] = serde_json::json!([["emit", "PING", { "target": "A" }]]);
        let entry = orbital("R", "E", emitting, serde_json::json!([{ "name": "Home", "path": "/", "traits": [{ "ref": "Emitter" }] }]));
        let orbitals = vec![entry];
        let mut lazy = Vec::new();
        for name in ["A", "B"] {
            let mut g = guard.clone();
            g[2] = serde_json::json!(name);
            lazy.push(serde_json::json!({
                "path": format!("/{name}"), "name": format!("{name}Page"), "orbital": name, "orbRef": format!("lazy/{name}.orb"),
                "traits": [{ "name": format!("Hear{name}"), "dispatchMode": "persistedAwaited", "embeds": [],
                    "listens": [{ "event": "PING", "triggers": "HEARD", "guard": g, "source": { "kind": "any" } }] }]
            }));
        }
        kernel.register_schema(program(orbitals, serde_json::json!(lazy))).unwrap();
        (source, kernel)
    }

    #[test]
    fn a_stub_listener_whose_payload_guard_refuses_leaves_its_part_unloaded() {
        let (source, kernel) = guarded_parts(serde_json::json!(["=", "@payload.target", ""]));
        kernel.program_turn().dispatch("Emitter", None, "GO", Value::Null).unwrap();
        assert_eq!(source.0.load(Ordering::SeqCst), 1, "only the part the payload names loads");
        assert_eq!(kernel.lazy_pending(), ["B"]);
    }

    #[test]
    fn control_a_stub_listener_whose_guard_reads_its_entity_loads_its_part() {
        let (source, kernel) = guarded_parts(serde_json::json!(["=", "@entity.id", ""]));
        kernel.program_turn().dispatch("Emitter", None, "GO", Value::Null).unwrap();
        assert_eq!(source.0.load(Ordering::SeqCst), 2, "a guard that reads the entity loads both parts first");
        assert!(kernel.lazy_pending().is_empty());
    }
}
