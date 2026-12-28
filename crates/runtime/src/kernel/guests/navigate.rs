//! Mounting and navigating a guest.

#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::*;

/// The page `route` resolves to in `guest` (`page_circuit`: the `[initial]` or first route page for none).
pub(super) fn routed_mounts(
    guest: &crate::kernel::Turn<'_>,
    route: Option<&str>,
    op: &str,
) -> Result<RoutedPage, AgentPortFailure> {
    let circuit = guest
        .page_circuit(None, route)
        .map_err(|e| failure(format!("{op}: {e}")))?;
    let denied = matches!(
        circuit.access,
        super::page_circuit::PageAccessVerdict::Denied { .. }
    );
    Ok(RoutedPage {
        route: if denied {
            None
        } else {
            circuit.page.as_ref().and(circuit.route)
        },
        access: circuit.access,
        mounts: circuit.mounts,
        embedded: circuit.embedded_by.into_iter().collect(),
    })
}

/// [`routed_mounts`] in `guest`, its page's access decided for `viewer` when one asked.
pub(super) fn routed_mounts_for(guest: &RuntimeKernel, viewer: Option<&crate::kernel::HostViewer>, route: Option<&str>, op: &str) -> Result<RoutedPage, AgentPortFailure> {
    let turn = guest.program_turn();
    let _as_viewer = viewer.map(|viewer| turn.enter_host_viewer(viewer));
    routed_mounts(&turn, route, op)
}

/// Who a mount's answer is judged for: the visitor who asked it, else the program.
pub(super) fn mounted_as(viewer: Option<&crate::kernel::HostViewer>) -> RanAs<'_> {
    viewer.map_or(RanAs::PROGRAM, |viewer| RanAs::Session { entered: Some(viewer), held: None, session: None })
}

/// Who asked a mount and the operation it continues.
#[derive(Clone, Copy)]
struct MountAsker<'a> {
    viewer: Option<&'a crate::kernel::HostViewer>,
    op: Option<crate::kernel::OpId>,
}

impl Mounter {
    fn mount_later(&self, route: Option<&str>, crumb: Option<&str>, seeds: &[MountSeed], payload: Value, asker: MountAsker<'_>, done: super::guest_hosting::MountDone) {
        let MountAsker { viewer, op } = asker;
        match self {
            Mounter::Host(host) => {
                let guest = host.kernel();
                let ask = super::guest_hosting::GuestMount { route, crumb, seeds, payload, viewer, op };
                host.mount_later(ask, Box::new(move |mounted| in_guest(&guest, move |_| done(mounted))));
            }
            Mounter::Kernel(kernel) => {
                let mount = super::viewer_dispatch::RouteMount { owed: Default::default(), route: route.map(str::to_string), crumb: crumb.map(str::to_string), seeds: seeds.to_vec(), entity_id: None, payload, locale: None, viewer: viewer.cloned() };
                let guest = Arc::clone(kernel);
                let reply = {
                    let turn = kernel.program_turn();
                    let _op = op.map(|op| turn.enter_op(op));
                    kernel.post_route_mount(&turn, mount, None, None, PostTo::Guest { calls_back: false })
                };
                reply.when_ready(move |mounted| in_guest(&guest, move |_| done(mounted.map_err(|e| e.to_string()))));
            }
        }
    }
}

/// The route mount's payload, with the seeds declared as mounted: the guest declares what it mounts, as a browser kernel
/// does, so a delivery to a page trait waits for its lifecycle event (EXEC-SEED-2).
pub(super) fn mount_payload(guest: &crate::kernel::Turn<'_>, route: Option<&str>, seeds: &[MountSeed]) -> Value {
    let payload = route.map_or(Value::Null, |route| guest.kernel().route_mount_payload(route));
    guest.mount_traits(seeds.iter().map(|seed| seed.r#trait.clone()));
    payload
}

fn mount_failure(op: &str, route: Option<&str>, error: String) -> AgentPortFailure {
    failure(format!("{op}: mounting {}: {error}", route.unwrap_or_default()))
}

/// The `seeds` of an answer whose page was not mounted.
pub(super) fn seed_rows(seeds: &[MountSeed]) -> Vec<Value> {
    seeds
        .iter()
        .map(|seed| {
            Value::object(ValueMap::from_iter([
                ("trait".to_string().into(), Value::string(seed.r#trait.clone())),
                ("event".to_string().into(), Value::string(seed.event.as_str())),
            ]))
        })
        .collect()
}

/// A remount enters the page afresh: each of its mounted traits starts again from its initial state with no
/// frame, so its lifecycle event is the one it handles there.
fn restart_mounted_traits(session: &GuestSession, route: &str) -> Result<(), AgentPortFailure> {
    let guest = &session.kernel;
    let traits = guest.program_turn()
        .page_circuit(None, Some(route))
        .map_err(|e| failure(format!("program/navigate: {e}")))?
        .traits;
    let held = session.route.read();
    for name in traits.iter().filter(|name| held.mounted.contains(*name)) {
        let state = guest
            .get_initial_state(name)
            .ok_or_else(|| failure(format!("program/navigate: trait {name} has no initial state")))?;
        guest.program_turn().restore_trait(
            name,
            None,
            super::TraitSnapshot {
                state,
                entity: Value::Null,
            },
        );
    }
    Ok(())
}

impl Navigation {
    fn start(self, mounter: Mounter, op: Option<crate::kernel::OpId>, done: super::guest_hosting::GuestLegDone) {
        match self.opened(mounter) {
            Ok(opened) => opened.start(op, done),
            Err(refused) => done(Err(guest_failed(refused))),
        }
    }

    pub(super) fn opened(self, mounter: Mounter) -> Result<Opened, AgentPortFailure> {
        let Navigation { session, handle, route, rows, remount, mount, crumb, now, asked } = self;
        let guest = &session.kernel;
        let viewer = asked.map(|asked| guest.program_turn().fixed_viewer(&asked));
        guest
            .ensure_route_loaded(&route)
            .map_err(|e| failure(format!("program/navigate: {e}")))?;
        if let Some(rows) = &rows {
            seed_guest_rows(guest, rows, "program/navigate")?;
        }
        if remount {
            restart_mounted_traits(&session, &route)?;
        }
        let RoutedPage {
            route: resolved,
            mounts: routed,
            embedded,
            access,
        } = routed_mounts_for(guest, viewer.as_ref(), Some(route.as_str()), "program/navigate")?;
        if matches!(
            access,
            super::page_circuit::PageAccessVerdict::Denied { .. }
        ) {
            return idle_answer(
                guest,
                &embedded,
                AnswerContext { guest: Some(&handle), page: Some((&[], None)), access: Some(&access), ..Default::default() },
            )
            .map(Opened::Answer);
        }
        let page: Vec<String> = routed.iter().map(|seed| seed.r#trait.clone()).collect();
        let fresh: Vec<MountSeed> = {
            let held = session.route.read();
            routed
                .into_iter()
                .filter(|seed| remount || !held.mounted.contains(&seed.r#trait))
                .collect()
        };
        let (mounting, mount_route, mount_seeds_of) = (Arc::clone(&session.kernel), resolved.clone(), fresh.clone());
        let stamp = mount.then(|| now.map(|now| mounting.program_turn().hold_stamp(now))).flatten();
        let judged = viewer.clone();
        let answer_mounted = move |outcomes: crate::resumable::DispatchOutcomes, done: super::guest_hosting::GuestLegDone| {
            let _stamp = stamp;
            let guest = &session.kernel;
            view_page(guest, &page, &embedded);
            let orbitals = painter_orbitals(guest, &outcomes);
            {
                let mut held = session.route.write();
                held.mounted.extend(fresh.iter().map(|s| s.r#trait.clone()));
                held.embedded = embedded.clone();
            }
            let seed_trait = fresh.first().map(|s| s.r#trait.clone()).unwrap_or_default();
            let drafted = draft_answer(
                guest,
                &orbitals,
                &embedded,
                Stepped { outcomes: &outcomes, seed_trait: &seed_trait, event: "INIT", ran_as: mounted_as(judged.as_ref()) },
                AnswerContext { guest: Some(&handle), page: Some((&page, resolved.as_deref())), access: Some(&access), ..Default::default() },
            )
            .map(|mut drafted| {
                if let (false, Value::Object(fields)) = (mount, &mut drafted.answer) {
                    let unmounted = seed_rows(&fresh);
                    fields.insert("seeds".into(), Value::array(unmounted));
                }
                drafted
            });
            deliver_answer(guest, drafted, done);
        };
        if !mount {
            return Ok(Opened::Judging(Box::new(answer_mounted)));
        }
        let payload = mount_payload(&mounting.program_turn(), mount_route.as_deref(), &mount_seeds_of);
        Ok(Opened::Mounting { mounter, route: mount_route, crumb, program_seeds: Vec::new(), seeds: mount_seeds_of, viewer, payload, op: "program/navigate", then: Box::new(answer_mounted) })
    }
}

impl Opened {
    /// The answer through `done`: the mount lands through its mounter's later form, and no thread waits on it.
    fn start(self, carried: Option<crate::kernel::OpId>, done: super::guest_hosting::GuestLegDone) {
        match self {
            Opened::Answer(answer) => done(Ok(answer)),
            Opened::Judging(then) => then(Vec::new(), done),
            Opened::Mounting { mounter, route, crumb, program_seeds, seeds, viewer, payload, op, then } => {
                let named = route.clone();
                let done = owed(done);
                let finish: super::guest_hosting::MountDone =
                    Box::new(move |mounted| match mounted.map_err(|e| mount_failure(op, named.as_deref(), e)) {
                        Ok(outcomes) => then(outcomes, done),
                        Err(refused) => done(Err(guest_failed(refused))),
                    });
                if program_seeds.is_empty() {
                    return mounter.mount_later(route.as_deref(), crumb.as_deref(), &seeds, payload, MountAsker { viewer: viewer.as_ref(), op: carried }, finish);
                }
                // The program's own seeds run in a mount of their own, ahead of the visitor's: each has one identity.
                mounter.clone().mount_later(
                    None,
                    None,
                    &program_seeds,
                    payload.clone(),
                    MountAsker { viewer: None, op: carried },
                    Box::new(move |booted| match booted {
                        Err(refused) => finish(Err(refused)),
                        Ok(mut outcomes) => mounter.mount_later(
                            route.as_deref(),
                            crumb.as_deref(),
                            &seeds,
                            payload,
                            MountAsker { viewer: viewer.as_ref(), op: carried },
                            Box::new(move |mounted| {
                                finish(mounted.map(|page| {
                                    outcomes.extend(page);
                                    outcomes
                                }))
                            }),
                        ),
                    }),
                );
            }
        }
    }
}

pub(super) fn open_in_guest(guest: &Arc<RuntimeKernel>, body: OpenBody, op: Option<crate::kernel::OpId>, done: super::guest_hosting::GuestLegDone) {
    let done = owed(done);
    in_guest(guest, move |_| match body() {
        Ok(opened) => opened.start(op, done),
        Err(refused) => done(Err(guest_failed(refused))),
    });
}

impl crate::kernel::Turn<'_> {
    /// `program/lazy { guest, file }`: the client program of the lazy program the split guest carries under `file`, for
    /// its viewer's kernel to load when a route first needs it (EXEC-CONC-7, EXEC-LOAD-2).
    pub(in crate::kernel) fn lazy_guest_page(&self, args: &[Value]) -> Result<Value, AgentPortFailure> {
        let Some(Value::Object(options)) = args.first() else {
            return Err(failure("program/lazy: name `{ guest, file }`"));
        };
        let handle = named_guest(options, "program/lazy")?;
        let Some(Value::String(file)) = options.get("file") else {
            return Err(failure("program/lazy: `file` is the lazy page's file"));
        };
        let session = self.guest(handle, "program/lazy")?;
        if !session.split {
            return Err(guest_refusal(
                orbital_core_base::os::OsErrorKind::Invalid,
                "program/lazy: the guest is not split, so its viewer loads no page",
            ));
        }
        let child = session
            .lazy
            .program(file.as_str())
            .map_err(|refused| AgentPortFailure {
                error: format!("program/lazy: {}", refused.message),
                errors: refused.errors,
            })?;
        let program = client_program_of(&child)?;
        let islands = client_islands(&child, &program)?;
        let mut answer = orbital_core_base::value::ValueMap::from_iter([
            ("file".into(), Value::String(file.as_str().into())),
            ("program".into(), program),
        ]);
        if !matches!(islands, Value::Null) {
            answer.insert("islands".into(), islands);
        }
        Ok(Value::object(answer))
    }

    /// `program/navigate { guest, route, rows?, remount?, crumb? }` (`crumb`: the navigate's crumb, delivered in `$MOUNT`): load the lazy page `route` names, seed its `rows`, mount the
    /// traits of the route the guest has not mounted yet (every trait of it with `remount: true`) and answer as
    /// `program/open` does.
    pub(in crate::kernel) fn navigate_guest(&self, args: &[Value]) -> Result<Value, AgentPortFailure> {
        let Some(Value::Object(options)) = args.first() else {
            return Err(failure("program/navigate: name `{ guest, route }`"));
        };
        let handle = named_guest(options, "program/navigate")?;
        let route = route_option(options.get("route"), "program/navigate:")?.ok_or_else(|| route_refused("program/navigate:"))?;
        let session = self.guest(handle, "program/navigate")?;
        let rows = options.get("rows").filter(|rows| !matches!(rows, Value::Null)).cloned();
        let remount = matches!(options.get("remount"), Some(Value::Bool(true)));
        let mount = flag_option(options.get("mount"), "program/navigate", "mount", failure)?.unwrap_or(true);
        let crumb = crumb_option(options.get("crumb"), "program/navigate")?;
        let name = guest_handle(handle, "program/navigate")?;
        let hosted = session.host.clone();
        let asking = self.thread_op();
        let navigation = Navigation {
            asked: self.visitor(session.opener_session.as_deref()),
            now: self.guest_now(hosted.is_some()),
            handle: name.to_string(),
            route,
            session,
            rows,
            remount,
            mount,
            crumb,
        };
        // Everything that reads or writes the guest is the work's, so a resumed step reads the answer from the journal and
        // repeats none of it (EXEC-CONC-2, EXEC-CONC-14).
        let work: crate::resumable::GuestWorkLaterFn = match hosted {
            Some(host) => Box::new(move |done| {
                let guest = Arc::clone(&navigation.session.kernel);
                let done = owed(done);
                in_guest(&guest, move |_| navigation.start(Mounter::Host(host), asking, done));
            }),
            None => Box::new(move |done| {
                let guest = Arc::clone(&navigation.session.kernel);
                let done = owed(done);
                in_guest(&Arc::clone(&guest), move |_| navigation.start(Mounter::Kernel(guest), asking, done));
            }),
        };
        self.guest_work("program/navigate", args, work)
    }
}
