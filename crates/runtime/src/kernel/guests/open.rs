//! `program/open`: parsing, building and booting a guest.

#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::*;

/// A `program/open` program value: the resolved program, the lazy programs it carries (`lazyPrograms`) or the installed
/// behavior it names for them (`lazySource`).
pub(super) fn parse_open_program(program: &Value) -> Result<OpenedProgram, AgentPortFailure> {
    use orbital_core_base::value_deserialize::from_value;
    let field = |name: &str| match program {
        Value::Object(fields) => fields.get(name).filter(|v| !matches!(v, Value::Null)),
        _ => None,
    };
    let carried = match field("lazyPrograms") {
        None => None,
        Some(carried) => Some(from_value::<std::collections::HashMap<String, OrbitalSchema>>(carried).map_err(|e| {
            failure(format!("program/open: `lazyPrograms` is a map of file to resolved program: {e}"))
        })?),
    };
    let lazy_behavior = match field("lazySource") {
        None => None,
        Some(source) => match source {
            Value::Object(source) => match source.get("behavior") {
                Some(Value::String(behavior)) => {
                    let split_pages = match source.get("splitPages") {
                        None => false,
                        Some(Value::Bool(split)) => *split,
                        Some(_) => return Err(failure("program/open: `lazySource.splitPages` is a boolean")),
                    };
                    Some((behavior.to_string(), split_pages))
                }
                _ => return Err(failure("program/open: `lazySource` names the installed behavior its lazy programs are read from: `{ behavior }`")),
            },
            _ => return Err(failure("program/open: `lazySource` names the installed behavior its lazy programs are read from: `{ behavior }`")),
        },
    };
    if carried.is_some() && lazy_behavior.is_some() {
        return Err(guest_refusal(
            orbital_core_base::os::OsErrorKind::Invalid,
            "program/open: a program carries its lazy programs (`lazyPrograms`) or names where they are read (`lazySource`), not both",
        ));
    }
    // Read straight from the value: a `serde_json` copy of a resolved program is ~10x the value (P-049).
    let bare = match program {
        Value::Object(fields) => {
            let mut fields = fields.clone();
            fields.shift_remove("lazyPrograms");
            fields.shift_remove("lazySource");
            Value::object(fields)
        }
        other => other.clone(),
    };
    let schema: OrbitalSchema = from_value(&bare).map_err(|e| failure(format!("program/open: the program is not a resolved program: {e}")))?;
    if schema.orbitals.is_empty() {
        return Err(failure("program/open: the program has no orbitals"));
    }
    Ok((schema, carried, lazy_behavior))
}

/// `program/open`'s and `program/navigate`'s `rows`, `[{ entity, rows }]`: each row checked against its entity's declaration (EXEC-EVAL-10) and
/// written into the guest's store before its page mounts. An undeclared entity or a misfit row refuses the open.
pub(super) fn seed_guest_rows(guest: &RuntimeKernel, rows: &Value, op: &str) -> Result<(), AgentPortFailure> {
    let Value::Array(sets) = rows else {
        return Err(failure(format!(
            "{op}: `rows` is a list of {{ entity, rows }}"
        )));
    };
    for set in sets.view().iter() {
        let entity = set
            .get("entity")
            .and_then(Value::as_str)
            .ok_or_else(|| failure(format!("{op}: each `rows` entry names its `entity`")))?;
        let Some(Value::Array(list)) = set.get("rows") else {
            return Err(failure(format!(
                "{op}: the `rows` of {entity} are a list of rows"
            )));
        };
        if !guest
            .program()
            .entity_definitions
            .contains_key(entity)
        {
            return Err(failure(format!(
                "{op}: `rows` names {entity}, which the program does not declare"
            )));
        }
        let list = guest.new_rows(entity, &list.view().to_vec());
        if let Some(misfit) = guest.rows_misfit(entity, list.iter()) {
            return Err(failure(format!(
                "{op}: a seeded row does not fit: {misfit}"
            )));
        }
        judge_seeded_writes(guest, entity, &list, op)?;
        let mut ops = Vec::with_capacity(list.len());
        for row in list.iter() {
            row.get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| failure(format!("{op}: a seeded {entity} row has no string id")))?;
            ops.push(crate::row_query::RowWriteOp::Upsert { entity_type: entity.to_string(), data: row.clone() });
        }
        // A seed states each row whole, so it upserts: a host's `write` may only update an existing row.
        let batch = crate::row_query::RowWriteBatch { ops, on_failure: crate::row_query::RowWriteFailureMode::Stop };
        match guest.entity_source.write_batch(&batch) {
            Some(Ok(outcomes)) => {
                if let Some(bad) = outcomes.iter().find(|o| !matches!(o, crate::row_query::RowWriteOutcome::Created { .. } | crate::row_query::RowWriteOutcome::Updated { .. })) {
                    return Err(failure(format!("{op}: seeding {entity}: the store answered {bad:?}")));
                }
            }
            Some(Err(e)) => return Err(failure(format!("{op}: seeding {entity}: {e}"))),
            None => {
                for row in list.iter() {
                    let id = row.get("id").and_then(Value::as_str).unwrap_or_default();
                    let source = &guest.entity_source;
                    let seeded = match source.find(entity, id) {
                        Ok(Some(_)) => source.write(entity, id, row),
                        Ok(None) => source.create(entity, row),
                        Err(e) => Err(e),
                    };
                    seeded.map_err(|e| failure(format!("{op}: seeding {entity}: {e}")))?;
                }
            }
        }
        guest.rows.note_write(entity);
    }
    Ok(())
}

/// Seeded rows are the opener program's writes, each judged before any is written: a row whose id is free passes
/// `@create`, one whose id is taken (stored, or earlier in the list) passes `@update` of that row.
fn judge_seeded_writes(guest: &RuntimeKernel, entity: &str, rows: &[Value], op: &str) -> Result<(), AgentPortFailure> {
    use crate::entity_access::{directives_of, held_rules_of, plan_write, Denied, Existing, WriteActor, WriteMode, WritePlan};
    use orbital_core_base::effect_types::PersistOperation;
    use orbital_core_eval::evaluator::context::{BindingContext, StepRole};

    let table = guest.program().entity_policies.clone();
    let Some(policies) = table.get(entity) else {
        return Ok(());
    };
    let mut step = BindingContext::new();
    step.set_step_role(StepRole { program_step: true, ..StepRole::default() });
    step.now = Some(guest.clock_now());
    let actor = WriteActor { program_step: true, roster: guest.keeps_roster(), ..WriteActor::default() };
    let mut listed: std::collections::HashMap<&str, &Value> = std::collections::HashMap::new();
    for row in rows {
        let id = row.get("id").and_then(Value::as_str);
        let taken = match id {
            Some(id) => match listed.get(id) {
                Some(earlier) => Some(Arc::new((*earlier).clone())),
                None => guest.entity_source.find(entity, id).map_err(|e| failure(format!("{op}: seeding {entity}: {e}")))?,
            },
            None => None,
        };
        let (write, existing) = match &taken {
            Some(stored) => (PersistOperation::Update, Existing::Check(stored)),
            None => (PersistOperation::Create, Existing::Absent),
        };
        let held_rules = held_rules_of(policies, write);
        let mut rules = directives_of(policies, write);
        rules.extend(&held_rules);
        let judged = guest.held_read_ctx(&rules, &step).map_err(|fault| failure(format!("{op}: {fault}")))?;
        let asked = WritePlan { policies: Some(policies), entity, op: write, data: row, existing, actor, mode: WriteMode::Ask };
        plan_write(asked, &judged).map_err(|denied| match denied {
            Denied::Access(_) | Denied::Unjudged(_) => guest_refusal(orbital_core_base::os::OsErrorKind::Denied, format!("{op}: {}", denied.into_message())),
            Denied::Missing(_) | Denied::Derived(_) => failure(format!("{op}: {}", denied.into_message())),
        })?;
        if let Some(id) = id {
            listed.insert(id, row);
        }
    }
    Ok(())
}

impl RuntimeKernel {
    /// Write `rows`, `[{ entity, rows }]`, into this kernel's store as `program/open { rows }` does a guest's: the one row writer, for a host that boots a program with rows.
    pub fn seed_rows_as_open(&self, rows: &Value) -> Result<(), String> {
        seed_guest_rows(self, rows, "seed").map_err(|failure| failure.error)
    }
}

/// The opener paints this page, so its traits and the traits it embeds hold their ticks while it is the guest's page, and
/// no others (EXEC-TICK-6).
pub(super) fn view_page(guest: &RuntimeKernel, page: &[String], embedded: &std::collections::HashSet<String>) {
    let mut by_orbital: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();
    for name in page.iter().chain(embedded.iter()) {
        if let Some(orbital) = guest.orbital_of_trait(name) {
            by_orbital.entry(orbital).or_default().push(name.clone());
        }
    }
    guest.view_program_page(by_orbital);
}

impl GuestSpec {
    /// `options` of `program/open program`, or the first refusal. `test_hosts` is whether this kernel may open a served guest.
    fn parse(program: &Value, options: Option<&ValueMap>, test_hosts: bool) -> Result<GuestOpen, AgentPortFailure> {
        let get = |name: &str| options.and_then(|o| o.get(name));
        let budget = match get("stepBudget") {
            None | Some(Value::Null) => None,
            Some(Value::Int(steps)) if *steps > 0 => Some(*steps as u64),
            Some(Value::Number(steps)) if *steps > 0.0 && steps.fract() == 0.0 => Some(*steps as u64),
            Some(_) => return Err(failure("program/open: `stepBudget` is a unit's step budget, a whole number above 0")),
        };
        let serve = serve_option(get("serve"), test_hosts)?;
        match get("role") {
            None | Some(Value::Null) => {}
            Some(Value::String(role)) if role.as_str() == "server" => {}
            Some(Value::String(role)) if role.as_str() == "client" => {
                return match trace_option(get("trace"))? {
                    Some(_) => Err(invalid("program/open: `trace` is for a server guest, not `role: \"client\"`")),
                    None => Ok(GuestOpen::Client),
                }
            }
            Some(_) => return Err(invalid("program/open: `role` is \"server\" or \"client\"")),
        }
        let path = match get("path") {
            None | Some(Value::Null) => None,
            Some(Value::String(path)) if matches!(program, Value::Null) => Some(path.to_string()),
            Some(Value::String(_)) => return Err(failure("program/open: name the program or its `path`, not both: the program is null when `path` is given")),
            Some(_) => return Err(failure("program/open: `path` is a file path")),
        };
        // `program: "declared"` gives the program port only to a guest whose own program grants declare `kernel: guest [program]`.
        let (give_program, program_if_declared) = match get("program") {
            None => (false, false),
            Some(Value::Bool(give)) => (*give, false),
            Some(Value::String(word)) if word.as_str() == "declared" => (false, true),
            Some(_) => return Err(invalid("program/open: `program` is true, false or \"declared\"")),
        };
        let flag = |name: &str| flag_option(get(name), "program/open", name, |m| invalid(&m));
        let split = flag("split")?.unwrap_or(false);
        let client = flag("client")?.unwrap_or(true);
        if !client && !split {
            return Err(invalid("program/open: `client: false` withholds a split guest's client program; it needs `split: true`"));
        }
        let mount = flag("mount")?.unwrap_or(true);
        let log_tags = log_option(get("log"))?;
        let draw_seed = draw_seed_option(get("drawSeed"))?;
        let lolo = match get("kernel") {
            None | Some(Value::Null) => false,
            Some(Value::String(kernel)) if kernel.as_str() == "native" => false,
            Some(Value::String(kernel)) if kernel.as_str() == "lolo" => true,
            Some(_) => return Err(invalid("program/open: `kernel` is \"native\" or \"lolo\"")),
        };
        let client_kernel = client_kernel_option(get("clientKernel"), lolo)?;
        let trace = trace_option(get("trace"))?;
        if trace.is_some() && lolo {
            return Err(invalid("program/open: `trace` is for a native guest: a `kernel: \"lolo\"` guest's steps are its .lolo kernel's"));
        }
        if !matches!(get("seed"), None | Some(Value::Null)) {
            return Err(invalid("program/open: `seed` grants nothing; a guest's rows are `rows`, judged by `@create`"));
        }
        let local = flag("local")?.unwrap_or(false);
        if local {
            let held = ["grants", "arenas", "declared", "split", "program", "cwd"]
                .into_iter()
                .filter(|name| get(name).is_some_and(|v| !matches!(v, Value::Null | Value::Bool(false))))
                .collect::<Vec<_>>();
            if !held.is_empty() {
                return Err(guest_refusal(
                    orbital_core_base::os::OsErrorKind::Invalid,
                    format!("program/open: a `local` guest runs in this kernel with no host, so it takes no {}", held.join(", ")),
                ));
            }
        }
        let grants = get("grants").cloned();
        let arenas = get("arenas").cloned();
        let keep_declared = match get("declared") {
            None => false,
            Some(Value::Bool(keep)) => *keep,
            Some(_) => return Err(invalid("program/open: `declared` is true or false")),
        };
        let withhold = withhold_option(get("withhold"))?;
        let integrations = match get("integrations") {
            None | Some(Value::Null) if local => GuestIntegrations::Live,
            None | Some(Value::Null) => return Err(invalid("program/open: name the guest's `integrations`, \"live\" or \"mock\"")),
            Some(Value::String(word)) if word.as_str() == "live" => GuestIntegrations::Live,
            Some(Value::String(word)) if word.as_str() == "mock" => GuestIntegrations::Mock,
            Some(_) => return Err(invalid("program/open: `integrations` is \"live\" or \"mock\"")),
        };
        let cwd = match get("cwd") {
            None | Some(Value::Null) => None,
            Some(Value::String(path)) if integrations == GuestIntegrations::Live => Some(path.to_string()),
            Some(Value::String(_)) => return Err(failure("program/open: `cwd` is for a live guest; a mocked guest has no files of its own")),
            Some(_) => return Err(failure("program/open: `cwd` is a directory path")),
        };
        let env = env_option(get("env"))?;
        let route = route_option(get("route"), "program/open:")?;
        Ok(GuestOpen::Server(Box::new(Self {
            budget,
            serve,
            path,
            give_program,
            program_if_declared,
            split,
            client,
            mount,
            log_tags,
            draw_seed,
            lolo,
            client_kernel,
            local,
            grants,
            arenas,
            keep_declared,
            withhold,
            integrations,
            cwd,
            env,
            rows: get("rows").cloned(),
            route,
            trace,
        })))
    }
}

/// `program/open { trace: { capacity, everyMs } }`. Absent or null: none.
fn trace_option(value: Option<&Value>) -> Result<Option<ProgramTrace>, AgentPortFailure> {
    let refused = || invalid("program/open: `trace` is `{ capacity, everyMs }`, two whole numbers above 0, and nothing else");
    let fields = match value {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Object(fields)) if fields.len() == 2 => fields,
        Some(_) => return Err(refused()),
    };
    let whole = |key: &str| match fields.get(key) {
        Some(Value::Int(n)) if *n > 0 => u64::try_from(*n).ok(),
        Some(Value::Number(n)) if *n > 0.0 && n.fract() == 0.0 => Some(*n as u64),
        _ => None,
    };
    let capacity = whole("capacity").and_then(|n| usize::try_from(n).ok()).and_then(core::num::NonZeroUsize::new).ok_or_else(refused)?;
    let every_ms = whole("everyMs").ok_or_else(refused)?;
    Ok(Some(ProgramTrace { capacity, every_ms }))
}

/// The whole environment a guest starts with (EXEC-CONC-7): the opener's value of each name it grants, under the
/// `env` entries it passes. A name in neither is absent; a `None` entry is unset.
#[cfg(feature = "std")]
fn guest_env(opener: impl Fn(&str) -> Option<String>, granted: Option<&OsGrants>, passed: Vec<(String, Option<String>)>) -> Vec<(String, Option<String>)> {
    let mut env: std::collections::BTreeMap<String, Option<String>> = granted
        .into_iter()
        .flat_map(|grants| grants.env.iter())
        .filter_map(|name| opener(name).map(|value| (name.to_string(), Some(value))))
        .collect();
    env.extend(passed);
    env.into_iter().collect()
}

/// The options that need a guest in this kernel, or a host of its own.
fn check_guest_hosting(hosted: bool, budgeted: bool, serve: bool, split: bool) -> Result<(), AgentPortFailure> {
    if budgeted && hosted {
        return Err(failure("program/open: `stepBudget` is for a guest that runs in this kernel; a hosted guest's budget is its host's"));
    }
    if serve && hosted {
        return Err(failure("program/open: a served guest runs in this kernel; a hosted guest's owners are its host's"));
    }
    if split && !hosted {
        return Err(guest_refusal(
            orbital_core_base::os::OsErrorKind::Unsupported,
            "program/open: a split guest needs a host that offers guest hosting; this one runs guests in its own kernel",
        ));
    }
    Ok(())
}

impl GuestBuild {
    /// The guest's kernel with `schema` registered, and the rest of the open to run as its message.
    fn build(
        self,
        mut schema: OrbitalSchema,
        carried: Option<std::collections::HashMap<String, OrbitalSchema>>,
        lazy_behavior: Option<(String, bool)>,
        opened_from: Option<String>,
    ) -> Result<(Arc<RuntimeKernel>, OpenBody), AgentPortFailure> {
        let _log_tags = self.log_tags.clone().map(orbital_core_base::logging::log_tags);
        let give_program = gets_program_port(&schema, self.give_program, self.program_if_declared, self.opener_held.as_ref())?;
        let host = self.open_host(give_program)?;
        let prepare = GuestPrepare {
            mock: self.integrations == GuestIntegrations::Mock,
            apply_grants: self.granted.is_some() || host.is_some(),
            keep_declared: self.keep_declared,
            live: self.integrations == GuestIntegrations::Live,
            opener_held: self.opener_held.clone(),
            opener_egress: Some(self.opener_egress.clone()),
            granted: self.granted.clone(),
            withhold: self.withhold.clone(),
        };
        prepare.apply(&mut schema);
        let from = lazy_from(&schema, carried, lazy_behavior, opened_from, self.hosting.as_ref())?;
        let has_lazy = !matches!(from, LazyFrom::None);
        let lazy = Arc::new(GuestLazy::new(from, prepare));
        let handle = format!("guest-{}", self.guest_seq.fetch_add(1, Ordering::SeqCst) + 1);
        let (guest, source) = self.guest_kernel_for(host.as_ref(), &handle)?;
        // Before anything registers or mounts, so the guest's first hop is kept.
        let hops = self.trace.map(|trace| open_guest_hops(&guest, trace.capacity));
        let client = match self.split && self.give_client {
            false => None,
            true => Some(split_client_program(&schema, self.client_kernel.as_ref(), self.trace)?),
        };
        let client_islands = client.as_ref().map(|client| client_islands(&schema, client)).transpose()?;
        if has_lazy {
            guest.set_lazy_source(Arc::new(GuestLazySource(Arc::clone(&lazy))));
        }
        match &host {
            Some(host) => host
                .register(schema)
                .map_err(|e| failure(format!("program/open: {e}")))?,
            None => guest
                .register_schema(schema)
                .map_err(|e| failure(format!("program/open: {e}")))?,
        }
        let opening_guest = Arc::clone(&guest);
        let boot = GuestBoot {
            handle,
            guest,
            source,
            host,
            lazy,
            client,
            client_islands,
            granted: self.granted,
            split: self.split,
            own_stream_only: self.split && !self.give_client,
            log_tags: self.log_tags,
            rows: self.rows,
            handed: self.handed,
            route: self.route,
            mount: self.mount,
            asker_now: self.asker_now,
            asked: self.asked,
            opener_session: self.opener_session,
            owner: self.owner,
            guests: self.guests,
            settler: self.settler,
            hops,
        };
        // The guest's kernel may be live already (a host's), so the rest of the open is a message of its process.
        Ok((opening_guest, Box::new(move || boot.run())))
    }

    /// The host a hosted guest runs under, set to report its completions and to be driven as asked.
    fn open_host(&self, give_program: bool) -> Result<Option<Arc<dyn super::guest_hosting::GuestHost>>, AgentPortFailure> {
        let host = self
            .hosting
            .as_ref()
            .map(|hosting| hosting.open(self.integrations, self.cwd.as_deref(), &self.env, give_program));
        let own_stream_only = self.split && !self.give_client;
        if let Some(host) = host.as_ref().filter(|_| !own_stream_only) {
            host.report_completions();
        }
        if self.lolo {
            if let Some(host) = &host {
                host.drive_by_lolo().map_err(|refused| guest_refusal(orbital_core_base::os::OsErrorKind::Unsupported, format!("program/open: {refused}")))?;
            }
        }
        Ok(host)
    }

    /// The host's kernel, or one of this kernel's own over in-memory rows, settled as `handle`'s.
    fn guest_kernel_for(&self, host: Option<&Arc<dyn super::guest_hosting::GuestHost>>, handle: &str) -> Result<GuestKernelRows, AgentPortFailure> {
        let (guest, source) = match host {
            Some(host) => {
                let guest = host.kernel();
                serve_hosted_by_opener(&guest, &self.opener, handle).map_err(|e| failure(format!("program/open: {e}")))?;
                (guest, None)
            }
            None => {
                let source = Arc::new(InMemoryEntityCache::new());
                let guest = RuntimeKernel::new(
                    RuntimeEnvironment::Server,
                    source.clone(),
                    KernelConfig {
                        runtime_rows_in_kernel: true,
                        step_budget: self.step_budget,
                        clock: self.opener_clock.clone(),
                        halves: if self.split { crate::config::ProgramHalves::Split } else { crate::config::ProgramHalves::Whole },
                        ..KernelConfig::new(self.opener.config().scheduler)
                    },
                );
                guest.serve_as_guest_of(&self.opener, handle).map_err(|e| failure(format!("program/open: {e}")))?;
                if self.serve {
                    guest.owner_pool().record.turn_on();
                }
                guest.set_cost_meter(self.cost_meter.clone());
                guest.io.set_no_port_host();
                // Where the guest's commands are looked up is fixed here, from its opener, for every later dispatch.
                #[cfg(feature = "std")]
                {
                    let tools = self.opener.os_anchors().guest_tools();
                    if self.env.iter().any(|(_, value)| value.is_some()) {
                        guest.set_os_anchors(orbital_core_base::os_grants::OsAnchors {
                            env: orbital_core_base::os_grants::EnvSnapshot::default().overlaid(&self.env),
                            tools,
                            ..Default::default()
                        });
                    } else {
                        guest.grants.os_anchors.write().tools = tools;
                    }
                }
                if self.local && !self.env.is_empty() {
                    guest.set_direct_os(Some(Arc::new(LocalGuestEnv::of(&self.env))));
                }
                (guest, Some(source))
            }
        };
        guest.mark_guest();
        guest.number_under(&self.opener);
        guest.set_runs_client_traits(!self.split);
        if self.lolo {
            guest.hold_mail_for_opener();
        }
        guest.set_log_tags(self.log_tags.clone());
        if let Some(seed) = &self.draw_seed {
            guest.seed_draws(seed);
        }
        Ok((guest, source))
    }
}

/// Stores the asked rows and takes the handed arenas, before anything mounts.
fn seed_opened_guest(guest: &RuntimeKernel, rows: Option<&Value>, handed: HandedArenas) -> Result<Vec<(i64, Value)>, AgentPortFailure> {
    if let Some(rows) = rows {
        seed_guest_rows(guest, rows, "program/open")?;
    }
    let mut arenas = Vec::with_capacity(handed.len());
    for (id, shared) in handed {
        let handle = guest
            .adopt_shared_arena(shared)
            .map_err(|e| guest_refusal(e.kind, e.message))?;
        arenas.push((id, handle));
    }
    Ok(arenas)
}

impl GuestBoot {
    fn run(self) -> Result<Opened, AgentPortFailure> {
        let Self {
            handle,
            guest,
            source,
            host,
            lazy,
            client,
            client_islands,
            granted,
            split,
            own_stream_only,
            log_tags,
            rows,
            handed,
            route,
            mount,
            asker_now,
            asked,
            opener_session,
            owner,
            guests,
            settler,
            hops,
        } = self;
        let _log_tags = log_tags.clone().map(orbital_core_base::logging::log_tags);
        let viewer = asked.map(|asked| guest.program_turn().fixed_viewer(&asked));
        let arenas = seed_opened_guest(&guest, rows.as_ref(), handed)?;
        let mut seeds = guest.program_turn().boot_mounts(ProtocolSide::Server);
        let RoutedPage {
            route: resolved,
            mounts: routed,
            embedded,
            access,
        } = routed_mounts_for(&guest, viewer.as_ref(), route.as_deref(), "program/open")?;
        let page: Vec<String> = routed.iter().map(|seed| seed.r#trait.clone()).collect();
        let booted = seeds.len();
        if !split {
            for seed in routed {
                if !seeds.iter().any(|held| held.r#trait == seed.r#trait) {
                    seeds.push(seed);
                }
            }
        }
        let (stamp, later) = {
            let opening = guest.program_turn();
            let stamp = match (host.is_none(), asker_now) {
                (true, Some(now)) => Some(opening.hold_stamp(now)),
                _ => None,
            };
            let mounter = match &host {
                Some(host) => Mounter::Host(Arc::clone(host)),
                None => Mounter::Kernel(Arc::clone(&guest)),
            };
            match mount {
                true => (stamp, Some((mounter, mount_payload(&opening, resolved.as_deref(), &seeds)))),
                false => (stamp, None),
            }
        };
        let (later_route, mut later_seeds) = (resolved.clone(), seeds.clone());
        // Only the routed page is the visitor's: the boot pages' seeds are the program's own.
        let visiting = viewer.clone().filter(|_| resolved.is_some() || seeds.len() > booted);
        let program_seeds: Vec<MountSeed> = match visiting {
            Some(_) => later_seeds.drain(..booted).collect(),
            None => Vec::new(),
        };
        let opened = OpenedGuest {
            stamp,
            handle,
            guest,
            source,
            host,
            lazy,
            client,
            client_islands,
            granted,
            split,
            own_stream_only,
            log_tags,
            mount,
            opener_session,
            owner,
            guests,
            settler,
            arenas,
            seeds,
            page,
            resolved,
            embedded,
            access,
            viewer,
            hops,
        };
        match later {
            Some((mounter, payload)) => Ok(Opened::Mounting {
                mounter,
                route: later_route,
                crumb: None,
                program_seeds,
                seeds: later_seeds,
                viewer: visiting,
                payload,
                op: "program/open",
                then: Box::new(move |outcomes, done| opened.answer(outcomes, done)),
            }),
            None => Ok(Opened::Judging(Box::new(move |outcomes, done| opened.answer(outcomes, done)))),
        }
    }
}

impl OpenedGuest {
    fn answer(self, outcomes: crate::resumable::DispatchOutcomes, done: super::guest_hosting::GuestLegDone) {
        let Self {
            stamp,
            handle,
            guest,
            source,
            host,
            lazy,
            client,
            client_islands,
            granted,
            split,
            own_stream_only,
            log_tags,
            mount,
            opener_session,
            owner,
            guests,
            settler,
            arenas,
            seeds,
            page,
            resolved,
            embedded,
            access,
            viewer,
            hops,
        } = self;
        let _stamp = stamp;
        if !split {
            view_page(&guest, &page, &embedded);
        }
        let orbitals = painter_orbitals(&guest, &outcomes);
        let mounted = seeds.iter().map(|s| s.r#trait.clone()).collect();
        let opened_kernel = guest.clone();
        let mut session = GuestSession::new(GuestSessionParts {
            kernel: guest,
            source,
            host,
            grants: granted,
            opener_session,
            owner,
            split,
            own_stream_only,
            lazy,
            arenas,
            route: GuestRoute {
                embedded: embedded.clone(),
                mounted,
            },
            log_tags,
            client: None,
        });
        session.hops = hops;
        list_opened_guest(&guests, &handle, session, &opened_kernel);
        let seed_trait = seeds.first().map(|s| s.r#trait.clone()).unwrap_or_default();
        let drafted = draft_answer(
            &opened_kernel,
            &orbitals,
            &embedded,
            Stepped { outcomes: &outcomes, seed_trait: &seed_trait, event: "INIT", ran_as: mounted_as(viewer.as_ref()) },
            AnswerContext { guest: Some(&handle), page: Some((&page, resolved.as_deref())), access: Some(&access), ..Default::default() },
        )
        .and_then(|mut drafted| {
            if let Value::Object(fields) = &mut drafted.answer {
                add_opened_fields(fields, &opened_kernel, client.map(|client| (client, client_islands)), split, (!mount).then_some((seeds.as_slice(), resolved)))?;
            }
            Ok(drafted)
        });
        if drafted.is_ok() {
            if let Some(settle) = settler {
                settle();
            }
        }
        deliver_answer(&opened_kernel, drafted, done);
    }
}

/// The fields a guest's open answers beyond its step: its client program, the traits a split client runs, and unmounted seeds.
fn add_opened_fields(
    fields: &mut ValueMap,
    guest: &RuntimeKernel,
    client: Option<(Value, Option<Value>)>,
    split: bool,
    unmounted: Option<(&[MountSeed], Option<String>)>,
) -> Result<(), AgentPortFailure> {
    if let Some((client, client_islands)) = client {
        add_client_fields(fields, client, client_islands)?;
    }
    if split {
        let mut runs: Vec<String> = guest.browser_run_traits().into_iter().collect();
        runs.sort();
        fields.insert("browserRuns".into(), Value::array(runs.into_iter().map(Value::string).collect::<Vec<_>>()));
    }
    if let Some((seeds, route)) = unmounted {
        fields.insert("seeds".into(), Value::array(seed_rows(seeds)));
        fields.insert("route".into(), route.map_or(Value::Null, Value::string));
    }
    Ok(())
}

/// Lists the guest under `handle`, its owner named on it, and starts a hosted guest's clock.
fn list_opened_guest(
    guests: &Arc<GuestTable>,
    handle: &str,
    session: GuestSession,
    kernel: &Arc<RuntimeKernel>,
) {
    // Every hosted guest's kernel keeps its own clock, split or not: no viewer pass runs its ticks.
    let ticker = match &session.host {
        Some(host) => Some((Arc::clone(host), (!session.own_stream_only).then(|| (Arc::clone(&session.viewer_ticked_ms), Arc::clone(&session.outbox))))),
        _ => None,
    };
    guests.write().insert(handle.to_string(), session);
    if let Some((host, outbox)) = ticker {
        keep_guest_clock(kernel, Arc::downgrade(guests), handle.to_string(), &host, outbox);
    }
}

/// The client program a split guest's viewer loads, as finished JSON text (a repeated part once, by `$def`)
/// its opener passes on unread (EXEC-DIST-16), the
/// digest of that program and its compiled islands.
fn add_client_fields(fields: &mut ValueMap, client: Value, client_islands: Option<Value>) -> Result<(), AgentPortFailure> {
    orbital_core_base::js_readable::js_readable(&client).map_err(|e| failure(format!("program/open: {e}")))?;
    let text = orbital_core_base::json_value::program_json_string_with_defs(&client);
    fields.insert("clientDigest".into(), Value::string(orbital_core_base::program_ref::ProgramDigest::of_text(&text).to_hex()));
    if let Some(islands) = client_islands.filter(|islands| !matches!(islands, Value::Null)) {
        fields.insert("islands".into(), islands);
    }
    fields.insert("client".into(), Value::string(text));
    Ok(())
}

impl crate::kernel::Turn<'_> {
    pub(in crate::kernel) fn open_guest(&self, args: &[Value]) -> Result<Value, AgentPortFailure> {
        let opener_clock = self.kernel().config.clock.clone();
        let program = args
            .first()
            .ok_or_else(|| failure("program/open: name the program to open"))?;
        let options = match args.get(1) {
            Some(Value::Object(options)) => Some(&**options),
            _ => None,
        };
        let spec = match GuestSpec::parse(program, options, self.kernel().config.test_hosts)? {
            GuestOpen::Client => return self.open_client_guest(args, program, options),
            GuestOpen::Server(spec) => *spec,
        };
        let GuestSpec {
            budget: asked_budget,
            serve,
            path,
            give_program,
            program_if_declared,
            split,
            client: give_client,
            mount,
            log_tags,
            draw_seed,
            lolo,
            client_kernel,
            local,
            grants: asked_grants,
            arenas: asked_arenas,
            keep_declared,
            withhold,
            integrations,
            cwd,
            env,
            rows,
            route,
            trace,
        } = spec;
        let step_budget = asked_budget.unwrap_or(self.kernel().config.step_budget);
        let asker_now = *self.scratch().dispatch_now.read();
        let _log_tags = log_tags.clone().map(orbital_core_base::logging::log_tags);
        let asks_grants = asked_grants.is_some() || asked_arenas.is_some() || keep_declared || give_program;
        let (granted, mut opener_held) = match asks_grants {
            true => self.open_grants(asked_grants.as_ref(), cwd.as_deref(), give_program)?,
            false => (None, None),
        };
        if local && !env.is_empty() {
            opener_held = Some(self.may_spawn_guest("program/open")?);
        }
        let handed = self.handed_arenas(asked_arenas.as_ref())?;
        check_open_env(&env, opener_held.as_ref())?;
        #[cfg(feature = "std")]
        let env = {
            let own = self.kernel().os_anchors().env;
            let of_this_machine = |name: &str| {
                orbital_core_base::machine_facts::note_taken();
                own.get(name).map(str::to_string)
            };
            guest_env(of_this_machine, granted.as_ref(), env)
        };
        let hosting = if local { None } else { self.kernel().guest_hosting() };
        check_guest_hosting(hosting.is_some(), asked_budget.is_some(), serve, split)?;
        #[cfg(feature = "std")]
        let cwd = match cwd {
            Some(dir) if hosting.is_some() => Some(self.kernel().os_anchors().guest_cwd(&dir).map_err(|why| {
                guest_refusal(orbital_core_base::os::OsErrorKind::NotFound, format!("program/open: {why}"))
            })?),
            other => other,
        };
        let opener_egress = self.kernel().egress();
        let cost_meter = self.kernel().cost_meter();
        let guest_seq = Arc::clone(&self.kernel().guest_seq);
        let opener_session = self.thread_session().map(|session| session.to_string());
        let owner = self.guest_owner();
        let guests = Arc::clone(&self.kernel().guests);
        let settler = self.kernel().settings.memory_settler.get();
        let opener = self
            .kernel().self_ref
            .read()
            .clone()
            .and_then(|own| own.upgrade())
            .ok_or_else(|| failure("program/open: this kernel has ended"))?;
        let hostless = hosting.is_none();
        let asked = self.visitor(opener_session.as_deref());
        let build = GuestBuild {
            asked,
            hosting,
            integrations,
            cwd,
            env,
            give_program,
            program_if_declared,
            split,
            give_client,
            lolo,
            keep_declared,
            withhold,
            granted,
            opener_held,
            opener_egress,
            guest_seq,
            opener,
            step_budget,
            opener_clock,
            serve,
            cost_meter,
            local,
            log_tags,
            draw_seed,
            client_kernel,
            rows,
            handed,
            route,
            mount,
            asker_now,
            opener_session,
            owner,
            guests,
            settler,
            trace,
        };
        let work = self.open_work(path, program, build, self.thread_op())?;
        // A host-less guest runs on this kernel's scheduler, so its open is answered within the asking dispatch.
        if hostless {
            return self.guest_work("program/open", args, work);
        }
        self.step_io()
            .guest_work("program/open", crate::resumable::GuestWorkOnce::later(work), args.to_vec())
            .map(|answer| answer.unwrap_or(Value::Null))
            .map_err(|refused| AgentPortFailure {
                error: refused.message,
                errors: refused.errors,
            })
    }

    /// The work that builds the guest from its program, or reads it at `path` first, and opens it.
    fn open_work(&self, path: Option<String>, program: &Value, build: GuestBuild, op: Option<crate::kernel::OpId>) -> Result<crate::resumable::GuestWorkLaterFn, AgentPortFailure> {
        Ok(match path {
            None => {
                let (schema, carried, lazy_behavior) = parse_open_program(program)?;
                Box::new(move |done| match build.build(schema, carried, lazy_behavior, None) {
                    Ok((guest, body)) => open_in_guest(&guest, body, op, done),
                    Err(refused) => done(Err(guest_failed(refused))),
                })
            }
            Some(path) => {
                let hosting = self.kernel().guest_hosting().ok_or_else(|| guest_refusal(
                    orbital_core_base::os::OsErrorKind::Unsupported,
                    "program/open: `path` needs a host that offers guest hosting to read the program",
                ))?;
                Box::new(move |done| {
                    let opened = hosting.read_program(&path).and_then(|(schema, lazy)| {
                        let carried = (!lazy.is_empty()).then_some(lazy);
                        build.build(schema, carried, None, Some(path)).map_err(guest_failed)
                    });
                    match opened {
                        Ok((guest, body)) => open_in_guest(&guest, body, op, done),
                        Err(failed) => done(Err(failed)),
                    }
                })
            }
        })
    }

    /// The grants an open passes its guest and those its opener holds, once the opener's own cover what was asked.
    fn open_grants(&self, asked: Option<&Value>, cwd: Option<&str>, give_program: bool) -> Result<(Option<OsGrants>, Option<OsGrants>), AgentPortFailure> {
        let held = self.may_spawn_guest("program/open")?;
        if give_program && !held.kernel_allows(KernelKind::Program, None) {
            return Err(guest_refusal(
                orbital_core_base::os::OsErrorKind::Denied,
                "program/open: `program` needs the grant kernel: { \"guest\": [spawn, program] }",
            ));
        }
        let guest = passed_grants(asked)
            .map_err(|e| {
                guest_refusal(
                    orbital_core_base::os::OsErrorKind::Invalid,
                    format!("program/open: the guest's grants are not os grants: {e}"),
                )
            })?;
        let missing = open_refusals(&held, Some(&guest), &[]);
        if !missing.is_empty() {
            return Err(guest_refusal(
                orbital_core_base::os::OsErrorKind::Denied,
                format!("program/open: the guest asks for grants the opening orbital does not hold: {}", missing.join(", ")),
            ));
        }
        if let Some(dir) = cwd {
            let asked: OsGrants = from_json_value(&(serde_json::json!({
                "fs": [{ "glob": format!("{dir}/**"), "modes": ["read", "write", "create", "remove"] }]
            })))
            .map_err(|e| failure(format!("program/open: `cwd` is not a grantable path: {e}")))?;
            covers(&held, &asked).map_err(|missing| {
                guest_refusal(
                    orbital_core_base::os::OsErrorKind::Denied,
                    format!("program/open: the guest's `cwd` needs grants the opening orbital does not hold: {}", missing.join(", ")),
                )
            })?;
        }
        Ok((Some(guest), Some(held)))
    }

    /// The opener's shared arenas `program/open { arenas }` hands over, each with the opener's id for it.
    fn handed_arenas(&self, asked: Option<&Value>) -> Result<HandedArenas, AgentPortFailure> {
        let mut handed = Vec::new();
        match asked {
            None => {}
            Some(Value::Array(arenas)) => {
                for arena in arenas.view().iter() {
                    let id = arena.get("id").and_then(Value::as_int);
                    match (arena.is_sealed_as("Arena"), id, self.shared_arena_for(&arena)) {
                        (true, Some(id), Some(shared)) => handed.push((id, shared)),
                        _ => {
                            return Err(guest_refusal(
                                orbital_core_base::os::OsErrorKind::Invalid,
                                "program/open: `arenas` holds only Arenas of shared arenas of the opener",
                            ))
                        }
                    }
                }
            }
            Some(_) => {
                return Err(guest_refusal(
                    orbital_core_base::os::OsErrorKind::Invalid,
                    "program/open: `arenas` is a list of shared Arenas",
                ))
            }
        }
        Ok(handed)
    }
}
