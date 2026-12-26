//! Client-role guests and the client half of a split guest.

#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::*;

/// The programs client-role guests were opened with, by content hash: an open naming `{ digest }` resolves here, and a
/// hash not held is refused `program-not-held` so the opener sends the program whole (G-ORBITAL-CORE-083).
fn held_client_programs() -> &'static orbital_core_base::program_ref::HeldPrograms {
    orbital_core_base::program_ref::held_programs()
}

/// The part of `program` a split guest's viewer runs: its `[client]` traits and pages.
pub(super) fn client_program_of(program: &OrbitalSchema) -> Result<Value, AgentPortFailure> {
    let program = orbital_core_base::value_serialize::to_canonical_value(program)
        .map_err(|e| failure(format!("the guest's program does not serialize: {e}")))?;
    orbital_core_base::runs_on::client_program(program).map_err(|e| failure(format!("the guest's client program: {e}")))
}

/// The compiled islands of the traits of `schema` the client program `client` carries (matched by trait name), each
/// island once; `Value::Null` when none is compiled yet.
pub(in crate::kernel) fn client_islands(schema: &OrbitalSchema, client: &Value) -> Result<Value, AgentPortFailure> {
    let carried: std::collections::HashSet<&str> = client
        .get("orbitals")
        .and_then(Value::as_boxed_list)
        .into_iter()
        .flatten()
        .flat_map(|orbital| orbital.get("traits").and_then(Value::as_boxed_list).unwrap_or_default())
        .filter_map(|t| t.get("name").and_then(Value::as_str))
        .collect();
    let facts = orbital_core_eval::evaluator::islands::TypingFacts::default();
    let mut islands: Vec<orbital_core_base::ir::step::island::IslandSpec> = Vec::new();
    // One scope for every trait's key: an expression the traits share is hashed once.
    orbital_core_base::def_refs::digest_scope(|| {
        for (orbital, held) in schema.orbitals.iter().enumerate() {
            for (index, reference) in held.traits.iter().enumerate() {
                if !reference.trait_name().is_some_and(|name| carried.contains(name)) {
                    continue;
                }
                for spec in orbital_core_eval::evaluator::islands::compiled_islands_of(schema, &facts, orbital, index) {
                    if islands.iter().all(|kept| kept.key != spec.key) {
                        islands.push(spec);
                    }
                }
            }
        }
    });
    match islands.is_empty() {
        true => Ok(Value::Null),
        false => orbital_core_base::value_serialize::to_canonical_value(&islands)
            .map_err(|e| failure(format!("the guest's islands do not serialize: {e}"))),
    }
}

/// `client` with the orbitals of the resolved client-kernel `program` added (EXEC-ENDPOINT-3a): each holds only the grants
/// it states itself, its protocol pages stay behind (the browser mounts its traits from `dispatchKernel`), and
/// its named types join `client`'s. A trait or type name `client` already holds otherwise is refused.
fn with_client_kernel(client: &mut Value, program: &Value) -> Result<(), String> {
    let taken: std::collections::HashSet<String> = client
        .get("orbitals")
        .and_then(Value::as_boxed_list)
        .into_iter()
        .flatten()
        .flat_map(|orbital| orbital.get("traits").and_then(Value::as_boxed_list).map(<[Value]>::to_vec).unwrap_or_default())
        .filter_map(|t| t.get("name").and_then(Value::as_str).map(str::to_string))
        .collect();
    let mut joined = Vec::new();
    for orbital in program.get("orbitals").and_then(Value::as_boxed_list).map(<[Value]>::to_vec).unwrap_or_default() {
        let Value::Object(mut fields) = orbital else {
            return Err("an orbital is not a record".to_string());
        };
        for t in fields.get("traits").and_then(Value::as_boxed_list).map(<[Value]>::to_vec).unwrap_or_default() {
            if let Some(name) = t.get("name").and_then(Value::as_str) {
                if taken.contains(name) {
                    return Err(format!("trait {name} is already the program's"));
                }
            }
        }
        if let Some(Value::Array(pages)) = fields.get("pages").cloned() {
            if let Some(items) = pages.as_boxed_or_empty() {
                let kept: Vec<Value> = items.iter().filter(|page| page.get("protocol").is_none()).cloned().collect();
                fields.insert("pages".into(), Value::array(kept));
            }
        }
        joined.push(Value::object(fields));
    }
    let Value::Object(root) = client else {
        return Err("the client program is not a record".to_string());
    };
    if let Some(Value::Object(types)) = program.get("types") {
        let mut held = match root.get("types") {
            Some(Value::Object(held)) => (**held).clone(),
            _ => ValueMap::default(),
        };
        for (name, shape) in types.iter() {
            match held.get(name.as_str()) {
                Some(existing) if existing != shape => return Err(format!("type {name} is already the program's, with another shape")),
                _ => {
                    held.insert(name.clone(), shape.clone());
                }
            }
        }
        root.insert("types".into(), Value::object(held));
    }
    let mut orbitals = match root.get("orbitals") {
        Some(Value::Array(orbitals)) => orbitals.as_boxed_or_empty().map(<[Value]>::to_vec).unwrap_or_default(),
        _ => Vec::new(),
    };
    orbitals.extend(joined);
    root.insert("orbitals".into(), Value::array(orbitals));
    Ok(())
}

#[cfg(feature = "std")]
fn client_topology(holds: bool) -> crate::client::bridge::HostTopology {
    use crate::client::bridge::HostTopology;
    if holds { HostTopology::HoldsCircuitState } else { HostTopology::CarriesCircuitState }
}

#[cfg(feature = "std")]
fn client_leg_record(kind: &str, orbital: &str, request: &crate::effects::response::EventRequest) -> Result<Value, AgentPortFailure> {
    Ok(Value::object(ValueMap::from_iter([
        ("kind".into(), Value::string(kind)),
        ("orbital".into(), Value::string(orbital)),
        ("request".into(), serialized("a leg's request", request)?),
    ])))
}

#[cfg(feature = "std")]
fn client_planned(embedded: &crate::embed::EmbeddedKernel, holds: bool, wire: &crate::embed::wire::DispatchWire) -> Result<(Vec<Value>, Vec<Value>), AgentPortFailure> {
    let topology = client_topology(holds);
    let kind = if wire.server_legs.is_empty() { "stateful" } else { "leg" };
    let plan = topology.dispatch_legs(wire);
    let legs = plan
        .legs
        .into_iter()
        .map(|posted| {
            let request = embedded.posted_leg(std::sync::Arc::unwrap_or_clone(posted.leg), posted.keeps_state, topology);
            client_leg_record(kind, &posted.orbital, &request)
        })
        .collect::<Result<Vec<Value>, _>>()?;
    let awaiting = plan.awaiting.iter().map(|a| serialized("an awaited trait", a)).collect::<Result<Vec<Value>, _>>()?;
    Ok((legs, awaiting))
}

#[cfg(feature = "std")]
fn client_mount_answer(embedded: &crate::embed::EmbeddedKernel, holds: bool, wire: crate::embed::wire::MountWire) -> Result<ClientParts, AgentPortFailure> {
    if let Some(failed) = &wire.failed {
        return Err(failure(format!("program/dispatch: the mount's seed {}.{} failed: {}", failed.trait_name, failed.event, failed.message)));
    }
    let outcomes = wire
        .announced
        .iter()
        .chain(wire.seeds.iter())
        .flat_map(|dispatched| dispatched.response.transitions.iter().flatten())
        .map(|hop| {
            Value::object(ValueMap::from_iter([
                ("trait".into(), Value::string(hop.trait_name.as_str())),
                ("event".into(), hop.event.as_deref().map_or(Value::Null, Value::string)),
                ("from".into(), Value::string(hop.from.as_str())),
                ("to".into(), Value::string(hop.to.as_str())),
                ("fired".into(), Value::Bool(true)),
                ("owner".into(), Value::string(hop.owner.as_str())),
                ("crossing".into(), Value::Bool(hop.crossing)),
            ]))
        })
        .collect::<Vec<Value>>();
    let (mut legs, mut awaiting) = match &wire.announced {
        Some(announced) => client_planned(embedded, holds, announced)?,
        None => (Vec::new(), Vec::new()),
    };
    for group in client_topology(holds).mount_legs(wire.legs.clone(), wire.stateful_legs.clone()) {
        for a in group.awaiting.iter() {
            awaiting.push(serialized("an awaited trait", a)?);
        }
        legs.push(client_leg_record("leg", &group.orbital, &group.leg)?);
    }
    for hop in &wire.hops {
        legs.push(client_leg_record("hop", &hop.orbital, &hop.leg)?);
    }
    let answer = Value::object(ValueMap::from_iter([("outcomes".into(), Value::array(outcomes))]));
    Ok((answer, legs, awaiting))
}

#[cfg(feature = "std")]
fn client_dispatch_answer(
    embedded: &crate::embed::EmbeddedKernel,
    holds: bool,
    step: ClientStep,
    dispatch: crate::kernel::ClientDispatch,
) -> Result<ClientParts, AgentPortFailure> {
    let ran = dispatch.outcomes.clone();
    let wire = embedded.unflown_wire(&step.orbital, dispatch).map_err(|e| failure(format!("program/dispatch: {e}")))?;
    let (legs, awaiting) = client_planned(embedded, holds, &wire)?;
    let kernel = embedded.kernel();
    let orbitals = painter_orbitals(kernel, &ran);
    let embeds = step.route.read().embedded.clone();
    let mut answer = guest_answer(kernel, &orbitals, &embeds, Stepped { outcomes: &ran, seed_trait: &step.trait_name, event: &step.event, ran_as: RanAs::PROGRAM }, AnswerContext::default())?;
    if let Value::Object(fields) = &mut answer {
        fields.insert("seedRow".into(), step.seed_row);
    }
    Ok((answer, legs, awaiting))
}

#[cfg(feature = "std")]
fn client_answer(embedded: &crate::embed::EmbeddedKernel, (mut answer, legs, awaiting): ClientParts) -> Result<Value, AgentPortFailure> {
    let turn = embedded.kernel().program_turn();
    if let Value::Object(fields) = &mut answer {
        fields.insert("states".into(), client_states(&turn)?);
        fields.insert("legs".into(), Value::array(legs));
        fields.insert("awaiting".into(), Value::array(awaiting));
        fields.insert("awaitingInit".into(), turn.awaiting_init_value());
    }
    Ok(answer)
}

/// Every trait of a client-role guest's kernel and the state it is in now.
fn client_states(kernel: &crate::kernel::Turn<'_>) -> Result<Value, AgentPortFailure> {
    let mut names: Vec<String> = kernel.kernel().program().trait_definitions.keys().cloned().collect();
    names.sort();
    let states = names
        .into_iter()
        .map(|name| {
            let state = kernel
                .current_state_of(&name, Some(crate::process_result::RUNTIME_SINGLETON))
                .ok_or_else(|| failure(format!("trait {name} has no initial state")))?;
            Ok((name.into(), Value::string(state)))
        })
        .collect::<Result<ValueMap, AgentPortFailure>>()?;
    Ok(Value::object(states))
}

impl ClientOpen {
    fn parse(options: Option<&ValueMap>) -> Result<Self, AgentPortFailure> {
        const TAKEN: [&str; 6] = ["role", "topology", "route", "mount", "drawSeed", "clientId"];
        let invalid = |message: String| guest_refusal(orbital_core_base::os::OsErrorKind::Invalid, message);
        if let Some(name) = options.into_iter().flat_map(|o| o.keys()).find(|name| !TAKEN.contains(&name.as_str())) {
            return Err(invalid(format!(
                "program/open: a client-role guest is the kernel a browser host embeds, so it takes no `{}`",
                name.as_str()
            )));
        }
        let option = |name: &str| options.and_then(|o| o.get(name)).filter(|v| !matches!(v, Value::Null));
        let holds = match option("topology") {
            None => false,
            Some(Value::String(topology)) if topology.as_str() == "carries" => false,
            Some(Value::String(topology)) if topology.as_str() == "holds" => true,
            Some(_) => return Err(invalid("program/open: `topology` is \"carries\" or \"holds\"".to_string())),
        };
        if !matches!(option("mount"), None | Some(Value::Bool(false))) {
            return Err(invalid(
                "program/open: a client-role guest mounts with program/dispatch \"\" {} { guest, mount, route }; open it with mount false".to_string(),
            ));
        }
        let route = route_option(option("route"), "program/open:")?;
        let client_id = match option("clientId") {
            None => return Err(invalid("program/open: a client-role guest names its `clientId`".to_string())),
            Some(Value::String(id)) if !id.is_empty() => id.to_string(),
            Some(_) => return Err(invalid("program/open: `clientId` is non-empty text".to_string())),
        };
        Ok(Self { holds, route, client_id })
    }
}

/// The program a client-role guest opens: one resolved program, given whole or as the digest of a held one.
fn client_guest_schema(program: &Value) -> Result<OrbitalSchema, AgentPortFailure> {
    let invalid = |message: String| guest_refusal(orbital_core_base::os::OsErrorKind::Invalid, message);
    let held_form = match program {
        Value::Object(fields) if fields.len() == 1 => fields.get("digest"),
        _ => None,
    };
    Ok(if let Some(digest) = held_form {
        use orbital_core_base::program_ref::{ProgramDigest, ProgramRef};
        let digest = match digest {
            Value::String(text) => ProgramDigest::from_hex(text.as_str()),
            _ => None,
        }
        .ok_or_else(|| invalid("program/open: `digest` is the 64-digit lowercase hex hash of a program".to_string()))?;
        let held = ProgramRef::Held(digest).resolve(held_client_programs()).map_err(|e| invalid(e.to_string()))?;
        (*held).clone()
    } else {
        let (schema, carried, lazy) = parse_open_program(program)?;
        if carried.is_some() || lazy.is_some() {
            return Err(invalid("program/open: a client-role guest opens one resolved program, with no lazy programs".to_string()));
        }
        held_client_programs().hold(Arc::new(schema.clone())).map_err(|e| failure(format!("program/open: {e}")))?;
        schema
    })
}

fn client_guest_session(
    embedded: Arc<crate::embed::EmbeddedKernel>,
    kernel: &Arc<RuntimeKernel>,
    holds: bool,
    opener_session: Option<String>,
    owner: super::dispatch_scope::ProcessId,
    embeds: &std::collections::HashSet<String>,
    seeds: &[MountSeed],
) -> GuestSession {
    GuestSession::new(GuestSessionParts {
        kernel: Arc::clone(kernel),
        source: Some(Arc::clone(embedded.entities())),
        host: None,
        grants: None,
        opener_session,
        owner,
        split: false,
        own_stream_only: false,
        lazy: Arc::new(GuestLazy::new(
            LazyFrom::None,
            GuestPrepare {
                mock: false,
                apply_grants: false,
                keep_declared: false,
                live: false,
                opener_held: None,
                opener_egress: None,
                granted: None,
                withhold: Vec::new(),
            },
        )),
        arenas: Vec::new(),
        route: GuestRoute {
            embedded: embeds.clone(),
            mounted: seeds.iter().map(|seed| seed.r#trait.clone()).collect(),
        },
        log_tags: None,
        client: Some(ClientGuest { embedded, holds }),
    })
}

fn add_client_role_fields(fields: &mut ValueMap, turn: &crate::kernel::Turn<'_>, seeds: &[MountSeed], resolved: Option<String>) -> Result<(), AgentPortFailure> {
    let seeds = seed_rows(seeds);
    fields.insert("role".into(), Value::string("client"));
    fields.insert("states".into(), client_states(turn)?);
    fields.insert("seeds".into(), Value::array(seeds));
    fields.insert("route".into(), resolved.map_or(Value::Null, Value::string));
    fields.insert("framesProtocol".into(), Value::Int(i64::from(crate::kernel::FRAMES_PROTOCOL_LOG)));
    Ok(())
}

impl RuntimeKernel {
    /// `program/dispatch` into a client-role guest: `"Trait.EVENT" payload` runs as the browser host's dispatch and
    /// `"" payload { mount, route? }` as its mount batch. Either answers `{ states, outcomes, legs, awaiting }`: every
    /// trait's state, the steps that ran, and each request the host is posted, in order, as `{ kind, orbital, request }`:
    /// `leg` or the `stateful` leg as `HostTopology::dispatch_legs` selects them (a leg the topology does not keep shaped
    /// by `EmbeddedKernel::stateful_leg`), a mount's legs as `HostTopology::mount_legs` selects them after the legs of the
    /// browser's own route `$MOUNT`, then each `hop` (EXEC-DIST-2, EXEC-SEED-7). `awaitingInit` is the `_awaitingInit` the
    /// legs carry, and a dispatch's `seedRow` the row its seed held before it ran. The work
    /// answers once the guest's own messages have run: the asking turn parks on it (EXEC-CONC-7).
    #[cfg(feature = "std")]
    pub(super) fn client_guest_work(&self, session: &GuestSession, client: &ClientGuest, args: &[Value], op: Option<crate::kernel::OpId>) -> Result<crate::resumable::GuestWorkLaterFn, AgentPortFailure> {
        let option = |name: &str| match args.get(2) {
            Some(Value::Object(options)) => options.get(name).filter(|v| !matches!(v, Value::Null)).cloned(),
            _ => None,
        };
        let embedded = Arc::clone(&client.embedded);
        let holds = client.holds;
        let given = program_payload(args)?;
        let payload = self.copy_into(session, &given)?;
        match args.first() {
            Some(Value::String(address)) if address.is_empty() => {
                let mount = option("mount").ok_or_else(|| failure("program/dispatch: a client-role guest's \"\" dispatch is a mount: name `mount`, a list of { trait, event }"))?;
                let seeds: Vec<MountSeed> = from_json_value(&value_to_json(&mount))
                    .map_err(|e| failure(format!("program/dispatch: `mount` is a list of {{ trait, event }}: {e}")))?;
                let route = route_option(option("route").as_ref(), "program/dispatch:")?;
                let crumb = crumb_option(option("crumb").as_ref(), "program/dispatch")?;
                crumb_needs_route(crumb.as_deref(), route.as_deref(), "a mount")?;
                Ok(Box::new(move |done| {
                    let done = owed(done);
                    let planning = Arc::clone(&embedded);
                    embedded.dispatch_route_mount_later(
                        crate::embed::MountAsk { route: route.as_deref(), crumb: crumb.as_deref(), seeds: &seeds, entity_id: None, payload, op },
                        Box::new(move |wire| {
                            let answered = wire
                                .map_err(|e| failure(format!("program/dispatch: {e}")))
                                .and_then(|wire| client_mount_answer(&planning, holds, wire))
                                .and_then(|parts| client_answer(&planning, parts));
                            done(answered.map_err(guest_failed))
                        }),
                    );
                }))
            }
            Some(Value::String(address)) => {
                let Some((Some(trait_name), event)) = parse_address(address.as_str()) else {
                    return Err(failure(format!("program/dispatch: a client-role guest's address is `Trait.EVENT`, not '{}'", address.as_str())));
                };
                let (trait_name, event) = (trait_name.to_string(), event.to_string());
                let orbital = embedded.owning_orbital(&trait_name).map_err(|e| failure(format!("program/dispatch: {e}")))?;
                let route = Arc::clone(&session.route);
                Ok(Box::new(move |done| {
                    let done = owed(done);
                    in_guest(&embedded.kernel_arc(), move |turn| {
                        let seed_row = turn.snapshot_trait(&trait_name, None).entity;
                        let step = ClientStep { route, orbital: orbital.clone(), trait_name: trait_name.clone(), event: event.clone(), seed_row };
                        let planning = Arc::clone(&embedded);
                        embedded.kernel_arc().dispatch_with_server_leg_later(
                            super::ClientFire { orbital: &orbital, trait_name: &trait_name, entity_id: None, event: &event, payload, client_id: Some(embedded.client_id()), op },
                            Box::new(move |dispatch| {
                                let answered = dispatch
                                    .map_err(|e| failure(format!("program/dispatch: {e}")))
                                    .and_then(|dispatch| client_dispatch_answer(&planning, holds, step, dispatch))
                                    .and_then(|parts| client_answer(&planning, parts));
                                done(answered.map_err(guest_failed))
                            }),
                        );
                    });
                }))
            }
            _ => Err(failure("program/dispatch: a client-role guest's address is `Trait.EVENT`, or \"\" for a mount")),
        }
    }

    #[cfg(not(feature = "std"))]
    pub(super) fn client_guest_work(&self, _: &GuestSession, _: &ClientGuest, _: &[Value], _: Option<crate::kernel::OpId>) ->Result<crate::resumable::GuestWorkLaterFn, AgentPortFailure> {
        Err(failure("program/dispatch: a client-role guest plans legs for a host topology, and this build carries no client host"))
    }
}

/// The client program a split guest's viewer runs, with the `.lolo` kernel it dispatches through when one was named
/// and the trace its opener asked for.
pub(super) fn split_client_program(schema: &OrbitalSchema, client_kernel: Option<&(orbital_core_base::schema::DispatchKernel, Option<Value>)>, trace: Option<ProgramTrace>) -> Result<Value, AgentPortFailure> {
    let mut client = client_program_of(schema)?;
    if let Some((kernel, program)) = client_kernel {
        if let Some(program) = program {
            with_client_kernel(&mut client, program).map_err(|e| guest_refusal(orbital_core_base::os::OsErrorKind::Invalid, format!("program/open: `clientKernel.program`: {e}")))?;
        }
        if let Value::Object(fields) = &mut client {
            let kernel = orbital_core_base::value_serialize::to_canonical_value(kernel)
                .map_err(|e| failure(format!("program/open: `clientKernel` does not serialize: {e}")))?;
            fields.insert("dispatchKernel".into(), kernel);
        }
    }
    if let Some(trace) = trace {
        if let Value::Object(fields) = &mut client {
            let trace = orbital_core_base::value_serialize::to_canonical_value(&trace)
                .map_err(|e| failure(format!("program/open: `trace` does not serialize: {e}")))?;
            fields.insert("trace".into(), trace);
        }
    }
    Ok(client)
}

impl crate::kernel::Turn<'_> {
    /// `program/open program { role: "client", topology?, route?, drawSeed?, clientId? }`: the program opened as the kernel
    /// a browser host embeds (`EmbeddedKernel::new`), posting to a host that carries the circuit state (`topology:
    /// "carries"`, the default) or holds it (`"holds"`). Nothing mounts: the answer names the seeds and route a host mounts
    /// with `program/dispatch "" {} { guest, mount, route }`, and `framesProtocol`, the frame protocol its legs declare.
    pub(super) fn open_client_guest(&self, args: &[Value], program: &Value, options: Option<&ValueMap>) -> Result<Value, AgentPortFailure> {
        let ClientOpen { holds, route, client_id } = ClientOpen::parse(options)?;
        let mut schema = client_guest_schema(program)?;
        let (asker, _) = self.caller_position();
        GuestPrepare {
            mock: false,
            apply_grants: true,
            keep_declared: true,
            live: false,
            opener_held: Some(self.kernel().program().os_grants.for_orbital(asker.as_deref()).clone()),
            opener_egress: Some(self.kernel().egress()),
            granted: None,
            withhold: Vec::new(),
        }
        .apply(&mut schema);
        let draw_seed = draw_seed_option(options.and_then(|o| o.get("drawSeed")).filter(|v| !matches!(v, Value::Null)))?;
        let guest_seq = Arc::clone(&self.kernel().guest_seq);
        let guests = Arc::clone(&self.kernel().guests);
        let lives = Arc::clone(&self.kernel().session_lives);
        let opener_session = self.thread_session().map(|session| session.to_string());
        let owner = self.guest_owner();
        let opener = self
            .kernel().self_ref
            .read()
            .clone()
            .and_then(|own| own.upgrade())
            .ok_or_else(|| failure("program/open: this kernel has ended"))?;
        let work: crate::resumable::GuestWorkLaterFn = Box::new(move |done| {
            let done = owed(done);
            let handle = format!("guest-{}", guest_seq.fetch_add(1, Ordering::SeqCst) + 1);
            let made = crate::embed::EmbeddedKernel::with_halves(schema, client_id, None, crate::config::ProgramHalves::Split)
                .map_err(|e| failure(format!("program/open: {e}")))
                .and_then(|embedded| {
                    embedded.kernel_arc().serve_as_guest_of(&opener, &handle).map_err(|e| failure(format!("program/open: {e}")))?;
                    Ok(Arc::new(embedded))
                });
            let embedded = match made {
                Ok(embedded) => embedded,
                Err(refused) => return done(Err(guest_failed(refused))),
            };
            let kernel = embedded.kernel_arc();
            kernel.mark_guest();
            kernel.number_under(&opener);
            if let Some(seed) = &draw_seed {
                kernel.seed_draws(seed);
            }
            in_guest(&Arc::clone(&kernel), move |turn| {
                let opened = (move || -> Result<Value, AgentPortFailure> {
                    let mut seeds = turn.boot_mounts(ProtocolSide::Client);
                    let RoutedPage { route: resolved, mounts: routed, embedded: embeds, access } = routed_mounts(turn, route.as_deref(), "program/open")?;
                    let page: Vec<String> = routed.iter().map(|seed| seed.r#trait.clone()).collect();
                    for seed in routed {
                        if !seeds.iter().any(|held| held.r#trait == seed.r#trait) {
                            seeds.push(seed);
                        }
                    }
                    let session = client_guest_session(embedded, &kernel, holds, opener_session, owner, &embeds, &seeds);
                    lives.link_guest(&session.owner, &handle);
                    guests.write().insert(handle.clone(), session);
                    let mut answer = guest_answer(
                        &kernel,
                        &std::collections::HashMap::new(),
                        &embeds,
                        Stepped { outcomes: &[], seed_trait: "", event: "INIT", ran_as: RanAs::PROGRAM },
                        AnswerContext { guest: Some(&handle), page: Some((&page, resolved.as_deref())), access: Some(&access), ..Default::default() },
                    )?;
                    if let Value::Object(fields) = &mut answer {
                        add_client_role_fields(fields, turn, &seeds, resolved)?;
                    }
                    Ok(answer)
                })();
                done(opened.map_err(guest_failed));
            });
        });
        self.guest_work("program/open", args, work)
    }
}
