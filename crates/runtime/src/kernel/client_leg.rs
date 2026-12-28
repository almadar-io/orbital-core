//! The client role: server legs and their residence, seeds, awaiting traits, and folding the server's response.

use super::*;
use super::viewer_dispatch::{DispatchName, DispatchStart, KernelEntry};
use super::viewer_scope::SelfSteps;

/// What a mount runs ([`RuntimeKernel::prepare_mount`]): the seeds whose lifecycle event runs here, and the carried rows
/// of the restored traits, which the mount's frames carry back as they were.
#[derive(Debug, Clone, Default)]
pub struct MountPlan {
    pub unseeded: Vec<crate::effects::MountSeed>,
    pub restored_rows: ValueMap,
    /// The browser-run seeds the browser posted because their step owes this host (EXEC-DIST-2): they run here.
    pub owed: HashSet<String>,
}

/// What a fold's first message leaves for its run.
pub(crate) struct FoldDeliveries(std::collections::VecDeque<CascadeItem>);

/// A client dispatch begun by [`RuntimeKernel::begin_client_dispatch`]: what its cascade and its leg start from.
pub(crate) struct ClientDispatchBegun {
    trait_name: String,
    eid: String,
    entity_id: Option<String>,
    event: String,
    payload: Value,
    client_id: Option<String>,
    mode: DispatchMode,
    seed_row: Value,
    /// The host pushed this event here: it is not raised on this page, and the host's listeners are the host's to tell.
    pushed: bool,
}

impl crate::kernel::Turn<'_> {
    /// Stamp the hops and seal the frames of a response this session's client is pushed ([`RuntimeKernel::completion_push`]); unpushed, the writes are taken but the record stays (G-CROSS-1208).
    pub fn seal_pushed(&self, completing: &str, response: &mut EventResponse, outcomes: &[(String, ProcessEventResult)], client: Option<&str>) {
        self.kernel().stamp_hops(response, outcomes);
        let writes = self.frame_writes(outcomes, None, false);
        if client.is_some() && self.kernel().a_browser_takes(completing, response) {
            self.seal_frames(response, writes);
        }
        self.withhold_hidden(response, outcomes, None);
    }
}

impl RuntimeKernel {
    /// Why a row of `response`'s data does not fit its entity's declaration, when one does not: the one intake check a
    /// client applies to a served response and a guest applies to its own step's answer (G-ORBITAL-CORE-134).
    pub(crate) fn response_rows_misfit(&self, response: &EventResponse) -> Option<String> {
        response.data.iter().flatten().find_map(|(entity_type, rows)| {
            let keyed: Vec<std::borrow::Cow<'_, Value>> = rows.iter().map(keyed_row).collect();
            self.rows_misfit(entity_type, keyed.iter().map(|row| row.as_ref()))
        })
    }


    /// The legs posted, since the process started, only because the host owns the state of the trait they reach: the
    /// browser's own run predicted they needed no server (G-CROSS-862, G-CROSS-851).
    pub fn owner_decided_legs(&self) -> usize {
        OWNER_DECIDED_LEGS.load(core::sync::atomic::Ordering::Relaxed)
    }

    /// The mount seeds this kernel leaves to the browser (EXEC-ENDPOINT-3a): the browser-run traits, except the ones the
    /// browser posted because their step owes this host (EXEC-DIST-2).
    pub fn mount_seeds_left_to_browser(&self, owed: &HashSet<String>) -> HashSet<String> {
        if self.effect_executor.environment().is_client() {
            return HashSet::new();
        }
        let mut left = self.browser_run_traits();
        left.retain(|name| !owed.contains(name));
        left
    }

    fn host_owns(&self, trait_name: &str) -> bool {
        self.trait_dispatch_mode(trait_name) == Some(DispatchMode::PersistedAwaited)
    }

    /// Whether `result` is a step of a server-run trait that a browser-run trait's emit delivered: the host owns its state,
    /// so the host decides it, whatever the browser's copy did.
    fn owner_decides_step(&self, trait_name: &str, result: &ProcessEventResult) -> bool {
        result.executed
            && self.host_owns(trait_name)
            && delivery_emitter(result).is_some_and(|emitter| {
                emitter != trait_name && self.trait_dispatch_mode(&emitter) == Some(DispatchMode::HybridClientOnly)
            })
    }

    /// Where a leg whose own work is the delegated `effects` runs, and whether they mix browser-stored rows with server
    /// work (refused): in the browser only when they reach browser-stored rows alone; a leg with none is posted because
    /// the host decides, and runs where that state is (EXEC-DIST-6, -17): at the server, or with no server in this page's
    /// own kernel, which a leg naming no residence reaches. `step` is the trait and event the leg runs.
    pub(super) fn leg_residence<'e>(&self, step: (&str, &str), effects: impl IntoIterator<Item = &'e Effect>) -> (Option<LegResidence>, bool) {
        let residence = orbital_core_base::runs_on::Residence::of_entities(
            self.program().entity_definitions.values(),
        )
        .with_operator_sites(Arc::clone(&self.program().operator_sites));
        let touch = effects
            .into_iter()
            .fold(orbital_core_base::runs_on::LegTouch::NONE, |acc, e| {
                acc.then(orbital_core_base::runs_on::LegTouch::of_effect(
                    e, &residence,
                ))
            });
        let at = match (touch.browser_rows, touch.server_work) {
            (true, false) => Some(LegResidence::Browser),
            (false, false) if !self.server_runs_a_half() && !self.needs_server(step.0, step.1) => None,
            _ => Some(LegResidence::Server),
        };
        (at, touch.is_mixed())
    }


    /// Each non-local trait a dispatch's local run executed, by its first firing (the web
    /// client kernel's `awaitingEntries`).
    pub(super) fn awaiting_of(
        &self,
        outcomes: &[(String, ProcessEventResult)],
    ) -> Vec<AwaitingTrait> {
        let defs = self.program().trait_definitions.clone();
        let mut out: Vec<AwaitingTrait> = Vec::new();
        for (name, result) in outcomes {
            let Some(event) = result.event.as_ref().filter(|_| result.executed) else {
                continue;
            };
            if out.iter().any(|a| &a.trait_name == name) {
                continue;
            }
            let local = defs.get(name).is_some_and(|def| {
                matches!(self.dispatch_mode_of(def), DispatchMode::HybridClientOnly)
            });
            if local {
                continue;
            }
            out.push(self.awaiting_trait(name, event, result.previous_state.clone()));
        }
        out
    }

    /// The one lookup of what a server leg of `event` from `from` is predicted to render.
    pub(super) fn awaiting_trait(&self, trait_name: &str, event: &str, from: String) -> AwaitingTrait {
        let renders = self
            .program()
            .trait_definitions
            .get(trait_name)
            .into_iter()
            .flat_map(|def| def.state_machine.transitions.iter())
            .filter(|t| t.event == event && (t.from.matches(&from) || t.from.matches("*")))
            .flat_map(|t| t.await_render.iter().flatten().cloned())
            .collect();
        AwaitingTrait { trait_name: trait_name.to_string(), event: event.to_string(), from, renders }
    }

    /// Whether an arm of `trait_name` for `event` guards on the viewer (`@user`).
    pub(super) fn guards_read_viewer(&self, trait_name: &str, event: &str) -> bool {
        self.program()
            .trait_definitions
            .get(trait_name)
            .is_some_and(|def| {
                def.state_machine.transitions.iter().any(|t| {
                    t.event == event
                        && t.guard.as_ref().is_some_and(|g| {
                            g.any_string(|s| s == "@user" || s.starts_with("@user."))
                        })
                })
            })
    }

    /// Downcast the configured [`EffectDelegate`] to the concrete
    /// [`ServerLegCollector`] every client-role kernel is configured with
    /// (`KernelConfig.delegate`) and take everything it collected since the
    /// last drain. Empty when no delegate is configured (e.g. a Server-env
    /// kernel, or a Client-env kernel under test with no delegate wired).
    pub(super) fn drain_server_leg_collector(&self) -> (Vec<Effect>, BTreeSet<String>) {
        self.server_leg_collector()
            .map(ServerLegCollector::drain_attributed)
            .unwrap_or_default()
    }

    pub(super) fn server_leg_collector(&self) -> Option<&ServerLegCollector> {
        self.effect_executor
            .delegate()
            .and_then(|d| d.as_any())
            .and_then(|a| a.downcast_ref::<ServerLegCollector>())
    }

    /// What a stateful host's browser shows of a carried row (EXEC-DIST-8), for the session's view record. `None` is the
    /// whole row (a stateless host, or a trait the table does not narrow).
    fn browser_held(&self, trait_name: &str, row: &Value) -> Option<Value> {
        if !self.settings.stateful.load(std::sync::atomic::Ordering::SeqCst) {
            return None;
        }
        self.narrow_to_browser_held(trait_name, row)
    }

    /// What a stateful host folds of a carried row: the fields a step the browser runs writes in `trait_name`'s frame, since
    /// only the owner of a state decides from it (EXEC-DIST-17). `None` on a stateless host, which folds the whole row.
    fn client_written(&self, trait_name: &str, row: &Value) -> Option<Value> {
        if !self.settings.stateful.load(std::sync::atomic::Ordering::SeqCst) {
            return None;
        }
        let facts = self.browser_facts();
        let key = if self.reads_shared_frame(trait_name) { self.trait_frame_key(trait_name) } else { trait_name.to_string() };
        let written = facts.writes.get(&key);
        Some(Value::Object(
            row.as_object()
                .into_iter()
                .flat_map(|fields| fields.iter())
                .filter(|(field, _)| written.is_some_and(|written| written.names(field.as_str())))
                .map(|(field, value)| (field.clone(), value.clone()))
                .collect(),
        ))
    }

    /// `row` less the fields the browser neither reads nor writes (the table of [`Self::browser_held`]); a leg to a
    /// stateful host carries only these (EXEC-DIST-11). `None` when the table does not narrow `trait_name`.
    pub fn narrow_to_browser_held(&self, trait_name: &str, row: &Value) -> Option<Value> {
        let facts = self.browser_facts();
        // A shared frame holds what every trait reading it holds, not only this trait's share.
        let key = if self.reads_shared_frame(trait_name) { self.trait_frame_key(trait_name) } else { trait_name.to_string() };
        let read = facts.reads.get(&key)?;
        let fields = row.as_object()?;
        Some(Value::Object(
            fields
                .iter()
                .filter(|(field, _)| read.keeps(field.as_str()))
                .map(|(field, value)| (field.clone(), value.clone()))
                .collect(),
        ))
    }

    /// Commit a replayed step's transition from the state it left, in one write, unless another dispatch moved the
    /// trait off the state the step entered (EXEC-QUEUE-11: the moved state stands). Readers never see `from`.
    pub(crate) fn commit_replayed(&self, commit: ProvisionalCommit, new_state: &str, at_millis: i64) {
        let Some(process) = commit.process.as_ref() else { return };
        self.records.commit_replayed_in(process.borrowed(), &commit, new_state, at_millis);
    }

    /// Put a trait whose replayed step ended without its transition back to the state the step left, unless another
    /// dispatch moved it meanwhile.
    pub(crate) fn return_unmoved(&self, commit: &ProvisionalCommit) {
        super::dispatch_run::unmove(&self.records, commit);
    }

    /// The browser's view of `response` (EXEC-DIST-8): the one projection a response takes on its way to a browser. An
    /// emit stays when the browser can use it: a client-run trait listens to it, its emitter is
    /// client-run, its contract is `external`, it carries a persist success, or a pattern prop of some `render-ui`
    /// names it. An emit only server traits hear is dropped. A render of a `client` trait is dropped: the browser runs
    /// that trait and paints it itself (EXEC-DIST-4), so a host's paint of it is stale. In-process consumers keep the
    /// full response; call this after [`stamp_emitted_sources`](Self::stamp_emitted_sources).
    pub fn client_view(&self, mut response: EventResponse) -> EventResponse {
        response.client_view = None;
        if let Some(delta) = response.frames.as_mut() {
            self.browser_frames(delta);
        }
        self.browser_rows(&mut response);
        if let Some(effects) = response.client_effects_by_trait.as_mut() {
            let defs = self.program().trait_definitions.clone();
            effects.retain(|e| {
                let keep = defs.get(&e.trait_name)
                    .is_none_or(|d| self.dispatch_mode_of(d) != DispatchMode::HybridClientOnly);
                if !keep {
                    tracing::trace!(target: "almadar:trace:delivery", trait_name = %e.trait_name, receiver = "browser", reason = "client-only-trait-paints-itself", "host paint dropped");
                }
                keep
            });
        }
        if response.emitted_events.is_empty() {
            return response;
        }
        let mut facts: Option<Arc<super::browser_reads::BrowserFacts>> = None;
        let emitted = std::mem::take(&mut response.emitted_events);
        response.emitted_events = emitted
            .into_iter()
            .filter(|e| {
                let heard = match self.browser_hears(e) {
                    Some(heard) => heard,
                    None => facts
                        .get_or_insert_with(|| self.browser_facts())
                        .pattern_events
                        .contains(&e.event),
                };
                if !heard {
                    tracing::trace!(target: "almadar:trace:delivery", event = %e.event, emitter = ?e.source.as_ref().and_then(|s| s.r#trait.as_deref()), receiver = "browser", reason = "no-browser-listener-or-pattern-prop", "emit dropped");
                }
                heard
            })
            .collect();
        for e in &mut response.emitted_events {
            let Some(keep) = self.browser_payload_reads(e) else { continue };
            if let Some(fields) = e.payload.as_mut().and_then(|p| p.as_object_mut()) {
                if tracing::enabled!(target: "almadar:trace:delivery", tracing::Level::TRACE) {
                    for field in fields.keys().filter(|field| !keep.contains(field.as_str())) {
                        tracing::trace!(target: "almadar:trace:delivery", event = %e.event, field = field.as_str(), receiver = "browser", reason = "payload-field-not-read-by-browser", "payload field dropped");
                    }
                }
                fields.retain(|field, _| keep.contains(field.as_str()));
            }
        }
        response
    }

    /// The fetched rows the browser can use: an entity's rows stay when a browser-run trait fetched them or is bound to
    /// that entity; the rows only server-run traits fetched are the host's, dropped from `data` and from their fetch
    /// results. Rows of an entity with no recorded fetcher stay.
    fn browser_rows(&self, response: &mut EventResponse) {
        let Some(fetched_by) = response.fetched_by.as_deref() else {
            return;
        };
        let defs = self.program().trait_definitions.clone();
        let client_run = |name: &str| {
            defs.get(name)
                .is_some_and(|d| self.dispatch_mode_of(d) != DispatchMode::PersistedAwaited)
        };
        let bound: HashSet<&str> = defs
            .values()
            .filter(|d| self.dispatch_mode_of(d) != DispatchMode::PersistedAwaited)
            .filter_map(|d| d.linked_entity.as_deref())
            .collect();
        let held: HashSet<String> = fetched_by
            .iter()
            .filter(|(entity, fetchers)| {
                !bound.contains(entity.as_str()) && !fetchers.iter().any(|t| client_run(t))
            })
            .map(|(entity, _)| entity.clone())
            .collect();
        if held.is_empty() {
            return;
        }
        if tracing::enabled!(target: "almadar:trace:delivery", tracing::Level::TRACE) {
            for entity in &held {
                tracing::trace!(target: "almadar:trace:delivery", entity = %entity, receiver = "browser", reason = "no-browser-trait-fetches-or-binds-entity", "fetched rows dropped");
            }
        }
        if let Some(data) = response.data.as_mut() {
            data.retain(|entity, _| !held.contains(entity));
            if data.is_empty() {
                response.data = None;
            }
        }
        for result in response.effect_results.iter_mut().flatten() {
            if result.effect == crate::effects::response::ServerEffectKind::Fetch
                && result
                    .entity_type
                    .as_ref()
                    .is_some_and(|entity| held.contains(entity))
            {
                result.data = None;
            }
        }
    }

    /// Whether a browser runs `trait_name`'s own steps, so its `listens` is one a browser hears (EXEC-DIST-8).
    pub(super) fn listens_in_browser(&self, trait_name: &str) -> bool {
        !self.program_wide(trait_name)
            && self.program().trait_definitions.get(trait_name).is_some_and(|d| self.dispatch_mode_of(d) != DispatchMode::PersistedAwaited)
    }

    /// `Some(true)` when the browser hears `emitted` by a rule that needs no program scan, `None` when only a pattern
    /// prop could name it.
    pub(super) fn browser_hears(
        &self,
        emitted: &orbital_core_base::bus_event::EmittedEvent,
    ) -> Option<bool> {
        let Some(source) = emitted.source.as_ref() else {
            return Some(true);
        };
        if source.persist_success == Some(true) {
            return Some(true);
        }
        let Some(emitter) = source.r#trait.as_deref() else {
            return Some(true);
        };
        let defs = self.program().trait_definitions.clone();
        let browser_run = |name: &str| self.listens_in_browser(name);
        let external = defs
            .get(emitter)
            .and_then(|d| d.emits.as_ref())
            .is_some_and(|contracts| {
                contracts.iter().any(|c| {
                    c.event == emitted.event
                        && matches!(
                            c.scope,
                            Some(orbital_core_base::schema::types::EventScope::External)
                        )
                })
            });
        let listeners = self.program().listeners.matching(&emitted.event, source);
        let heard = browser_run(emitter)
            || (external && listeners.is_empty())
            || listeners.iter().any(|l| browser_run(&l.trait_name));
        heard.then_some(true)
    }

    /// The emits of `response` a server step made, session traits included (EXEC-DIST-9): each is a live candidate,
    /// and which client receives it is decided per client by what its page mounts a listen for. A browser-run trait's
    /// emit stays in its browser.
    pub fn server_run_emits(
        &self,
        response: &EventResponse,
    ) -> Vec<orbital_core_base::bus_event::EmittedEvent> {
        response
            .emitted_events
            .iter()
            .filter(|emitted| {
                let server_run = emitted.source.as_ref().is_some_and(|source| {
                    source.r#trait.as_deref().is_some_and(|emitter| {
                        self.program().trait_definitions.contains_key(emitter) && !self.listens_in_browser(emitter)
                    })
                });
                if !server_run {
                    tracing::trace!(target: "almadar:trace:delivery", event = %emitted.event, emitter = ?emitted.source.as_ref().and_then(|s| s.r#trait.as_deref()), receiver = "live", reason = "emitter-unknown-or-browser-run", "not a live candidate");
                }
                server_run
            })
            .cloned()
            .collect()
    }

    /// Whether a browser runs `trait_name`: no browser runs a store driver orbital's trait (EXEC-STORE-4) or a boot-only
    /// program-wide one (EXEC-DIST-9), so a host never pushes their dispatches.
    /// A client-only trait steps only here: the host's report of it is the continuation of this client's state only
    /// when the host ran it from `now` (EXEC-DIST-4).
    fn committed_here(&self, trait_name: &str) -> bool {
        self.program()
            .trait_definitions
            .get(trait_name)
            .is_some_and(|d| self.dispatch_mode_of(d) == DispatchMode::HybridClientOnly)
    }

    fn host_ran_from<'r>(trait_name: &str, response: &'r EventResponse) -> Option<&'r str> {
        response
            .transitions
            .iter()
            .flatten()
            .find(|hop| hop.trait_name == trait_name)
            .map(|hop| hop.from.as_str())
    }

    /// The first of the host's steps of `trait_name`, counted among that trait's own, that it ran from `now`: its
    /// report continues from there. A leg carries the state before the client's own step, so a lifecycle step that
    /// moves the trait puts the host's first step before `now` and a later one at it (EXEC-DIST-4).
    fn host_reached(trait_name: &str, now: Option<&str>, response: &EventResponse) -> Option<usize> {
        let mut hops = response
            .transitions
            .iter()
            .flatten()
            .filter(|hop| hop.trait_name == trait_name);
        match now {
            None => hops.next().map(|_| 0),
            Some(now) => hops.position(|hop| hop.from == now),
        }
    }

    /// Whether the host's report of `trait_name` (its state, its paint) continues from `now`: a host answering from its
    /// own copy of every trait (the in-process browser store) reports traits it never ran, and repaints the render it
    /// holds for them against a carried row (EXEC-RENDER-1), which this kernel repaints itself from the folded frames.
    pub(crate) fn host_report_continues(
        &self,
        trait_name: &str,
        now: Option<&str>,
        response: &EventResponse,
    ) -> bool {
        if !self.committed_here(trait_name) {
            return true;
        }
        let continues = Self::host_reached(trait_name, now, response).is_some();
        if !continues {
            tracing::debug!(target: "almadar:trace:delivery", trait_name, receiver = "browser", reason = "host-report-does-not-continue-client-state", "host report dropped");
        }
        continues
    }

    /// The response a host sends the tab that asked for a deferred completion (EXEC-QUEUE-10, EXEC-DIST-9): `None` when no
    /// browser runs the completing trait or any trait the completion stepped; else the response, less the program-wide
    /// emits the host already sends to every browser on their own, so a browser hears each once.
    pub fn completion_push(&self, completing: &str, mut response: EventResponse) -> Option<EventResponse> {
        if !self.a_browser_takes(completing, &response) {
            tracing::debug!(target: "almadar:trace:delivery", trait_name = completing, receiver = "browser", reason = "no-browser-runs-completer-or-moved-traits", "completion push dropped");
            return None;
        }
        response.emitted_events.retain(|emitted| {
            let program_wide = emitted.source.as_ref().and_then(|source| source.r#trait.as_deref()).is_some_and(|emitter| self.program_wide(emitter));
            if program_wide {
                tracing::trace!(target: "almadar:trace:delivery", event = %emitted.event, emitter = ?emitted.source.as_ref().and_then(|s| s.r#trait.as_deref()), receiver = "asking-tab", reason = "program-wide-emit-sent-on-its-own", "emit dropped from completion push");
            }
            !program_wide
        });
        Some(response)
    }

    pub(super) fn a_browser_takes(&self, completing: &str, response: &EventResponse) -> bool {
        self.browser_runs(completing) || response.transitions.iter().flatten().any(|hop| self.browser_runs(&hop.trait_name))
    }

    pub fn browser_runs(&self, trait_name: &str) -> bool {
        !self.program_wide(trait_name)
            && !self
                .orbital_of_trait(trait_name)
                .is_some_and(|orbital| self.io.is_store_driver(&orbital))
    }

    /// The payload a deferred completion's push carries to the browser (EXEC-QUEUE-10): the payload when the completing
    /// trait runs on the client, `Null` (no payload) when it runs on the server.
    pub fn browser_completion_payload(&self, trait_name: &str, payload: &Value) -> Value {
        let server_run = self
            .program()
            .trait_definitions
            .get(trait_name)
            .is_some_and(|d| self.dispatch_mode_of(d) == DispatchMode::PersistedAwaited);
        if server_run {
            Value::Null
        } else {
            payload.clone()
        }
    }
}

/// What a client dispatch made later answers.
pub(crate) type ClientDispatchDone = Box<dyn FnOnce(Result<ClientDispatch, KernelError>) + Send + 'static>;

/// What a browser kernel's own `$MOUNT` made later answers.
pub(crate) type AnnounceDone = Box<dyn FnOnce(Result<Option<ClientDispatch>, KernelError>) + Send + 'static>;

/// The event [`RuntimeKernel::dispatch_with_server_leg_later`] dispatches.
pub(crate) struct ClientFire<'a> {
    pub(crate) orbital: &'a str,
    pub(crate) trait_name: &'a str,
    pub(crate) entity_id: Option<&'a str>,
    pub(crate) event: &'a str,
    pub(crate) payload: Value,
    pub(crate) client_id: Option<&'a str>,
    /// The operation the dispatch belongs to.
    pub(crate) op: Option<crate::kernel::OpId>,
}

enum ClientCascade {
    /// The host runs the step: the browser posts it and steps nothing.
    HostRuns,
    /// The program's `.lolo` kernel trait runs it.
    Through(String),
    Native,
}

fn kernel_dispatch_request(begun: &ClientDispatchBegun) -> Value {
    let mut request = ValueMap::default();
    request.insert("trait".into(), Value::string(begun.trait_name.as_str()));
    request.insert("event".into(), Value::string(begun.event.as_str()));
    request.insert("payload".into(), begun.payload.clone());
    Value::object(request)
}

/// Post `start` to the program's mailbox from the turn that holds it, addressed to `target`'s row.
fn post_step(
    turn: &crate::kernel::Turn<'_>,
    target: Option<(&str, &str)>,
    start: super::viewer_dispatch::DispatchStart,
) -> super::viewer_dispatch::ViewerReply {
    let mut dispatch = super::viewer_dispatch::ViewerDispatch::new(None, None, start);
    if let Some((trait_name, row)) = target {
        dispatch = dispatch.addressed_to(trait_name, row);
    }
    turn.post_dispatch(dispatch, super::viewer_dispatch::PostTo::Guest { calls_back: false })
}

impl RuntimeKernel {
    /// [`crate::kernel::Turn::dispatch_with_server_leg`] as messages of the program's mailbox, answered through `done`
    /// once the last has run: nothing waits in place for any of them.
    pub(crate) fn dispatch_with_server_leg_later(self: &Arc<Self>, fire: ClientFire<'_>, done: ClientDispatchDone) {
        let ClientFire { orbital, trait_name, entity_id, event, payload, client_id, op } = fire;
        // The wake lives in a parked run the kernel owns: a strong handle would keep both for ever (G-CROSS-632).
        let kernel = Arc::downgrade(self);
        let (orbital, trait_name, event) = (orbital.to_string(), trait_name.to_string(), event.to_string());
        let (entity_id, client_id) = (entity_id.map(str::to_string), client_id.map(str::to_string));
        self.post_host_run(
            None,
            false,
            Box::new(move |turn| {
                let _op = op.map(|op| turn.enter_op(op));
                let begun = match turn.begin_client_dispatch(&orbital, &trait_name, entity_id.as_deref(), &event, payload, client_id.as_deref()) {
                    Ok(begun) => begun,
                    Err(error) => return done(Err(error)),
                };
                let cascade = turn.client_cascade(&begun, true);
                let steps = matches!(cascade, ClientCascade::Through(_)).then(|| SelfSteps::new(orbital_core_base::sync::Mutex::new(Some(Vec::new()))));
                let collecting = steps.clone();
                let op = turn.thread_op();
                // `post_step` copies the turn's context, so the operation travels with the step.
                let reply = match cascade {
                    ClientCascade::HostRuns => return done(Ok(turn.finish_begun_client_dispatch(begun, &[]))),
                    ClientCascade::Native => {
                        let (name, eid, event, payload) = (begun.trait_name.clone(), begun.eid.clone(), begun.event.clone(), begun.payload.clone());
                        post_step(
                            turn,
                            Some((begun.trait_name.as_str(), begun.eid.as_str())),
                            DispatchStart::event(name, event, move |turn, name, event| turn.start_dispatch(&name, Some(&eid), &event, payload, None, None)),
                        )
                    }
                    ClientCascade::Through(kernel_trait) => {
                        let request = kernel_dispatch_request(&begun);
                        post_step(
                            turn,
                            None,
                            DispatchStart::event(kernel_trait, "KERNEL_DISPATCH".into(), move |turn, kernel_trait, event| {
                                let _collecting = collecting.map(|steps| turn.enter_collecting(steps));
                                turn.start_dispatch(&kernel_trait, None, &event, request, None, None)
                            }),
                        )
                    }
                };
                reply.when_ready(move |ran| {
                    let stepped = steps.map(|steps| steps.lock().take().unwrap_or_default());
                    match ran {
                        Err(error) => done(Err(RuntimeKernel::kernel_error(error))),
                        Ok(ran) => {
                            let outcomes = stepped.unwrap_or(ran);
                            let Some(kernel) = kernel.upgrade() else {
                                return done(Err(KernelError::Internal("the kernel closed while its dispatch was parked".into())));
                            };
                            kernel.post_host_run(None, false, Box::new(move |turn| {
                                let _op = op.map(|op| turn.enter_op(op));
                                done(Ok(turn.finish_begun_client_dispatch(begun, &outcomes)))
                            }));
                        }
                    }
                });
            }),
        );
    }

    /// [`crate::kernel::Turn::announce_with_server_leg`] as messages of the program's mailbox, answered through `done`.
    pub(crate) fn announce_with_server_leg_later(self: &Arc<Self>, route: &str, crumb: Option<&str>, client_id: Option<&str>, op: Option<crate::kernel::OpId>, done: AnnounceDone) {
        // The wake lives in a parked run the kernel owns: a strong handle would keep both for ever (G-CROSS-632).
        let kernel = Arc::downgrade(self);
        let (route, crumb, client_id) = (route.to_string(), crumb.map(str::to_string), client_id.map(str::to_string));
        self.post_host_run(
            None,
            false,
            Box::new(move |turn| {
                let _op = op.map(|op| turn.enter_op(op));
                let browser_run = turn.kernel().browser_run_traits();
                let deliveries: std::collections::VecDeque<_> = match turn.route_mount_deliveries(&route, crumb.as_deref()) {
                    Ok(deliveries) => deliveries.into_iter().filter(|d| browser_run.contains(&d.trait_name)).collect(),
                    Err(error) => return done(Err(error)),
                };
                let Some(first) = deliveries.front().map(|d| d.trait_name.clone()) else {
                    return done(Ok(None));
                };
                let lineage = Arc::new(super::mount_barrier::MountLineage::announcing(turn.thread_lineage()));
                let window = super::mount_barrier::AnnounceWindow::of(&lineage);
                let op = turn.thread_op();
                let reply = post_step(turn, None, DispatchStart::new(DispatchName::Announce { route: route.clone() }, move |turn| {
                    let _mount = turn.in_lineage(Some(lineage));
                    turn.start_dispatch_announce(deliveries, None)
                }));
                reply.when_ready(move |ran| {
                    drop(window);
                    match ran {
                        Err(error) => done(Err(RuntimeKernel::kernel_error(error))),
                        Ok(outcomes) => match kernel.upgrade() {
                            Some(kernel) => kernel.post_host_run(
                                None,
                                false,
                                Box::new(move |turn| {
                                    let _op = op.map(|op| turn.enter_op(op));
                                    done(Ok(Some(turn.finish_announced(&first, &outcomes, client_id.as_deref()))))
                                }),
                            ),
                            None => done(Err(KernelError::Internal("the kernel closed while its mount was parked".into()))),
                        },
                    }
                });
            }),
        );
    }

    /// [`crate::kernel::Turn::fold`] with nothing waiting in place: `finish` runs as the program's message when the
    /// fold's run ends, however long it parks, and `done` hears what it made.
    pub(crate) fn fold_later<K: Send + 'static, R: Send + 'static>(
        self: &Arc<Self>,
        op: Option<crate::kernel::OpId>,
        begin: impl for<'t> FnOnce(&crate::kernel::Turn<'t>) -> Result<(FoldDeliveries, K), KernelError> + Send + 'static,
        finish: impl for<'t> FnOnce(&crate::kernel::Turn<'t>, K, Vec<(String, ProcessEventResult)>) -> Result<R, KernelError> + Send + 'static,
        done: Box<dyn FnOnce(Result<R, KernelError>) + Send>,
    ) {
        // The wake lives in a parked run the kernel owns: a strong handle would keep both for ever (G-CROSS-632).
        let kernel = Arc::downgrade(self);
        self.post_host_run(
            None,
            false,
            Box::new(move |turn| {
                let _op = op.map(|op| turn.enter_op(op));
                let (deliveries, kept) = match begin(turn) {
                    Ok(begun) => begun,
                    Err(error) => return done(Err(error)),
                };
                let reply = post_step(turn, None, DispatchStart::new(DispatchName::Kernel(KernelEntry::Fold), move |turn| turn.start_fold_deliveries(deliveries.0)));
                reply.when_ready(move |ran| match ran {
                    Err(error) => done(Err(RuntimeKernel::kernel_error(error))),
                    Ok(outcomes) => match kernel.upgrade() {
                        Some(kernel) => kernel.post_host_run(
                            None,
                            false,
                            Box::new(move |turn| {
                                let _op = op.map(|op| turn.enter_op(op));
                                done(finish(turn, kept, outcomes))
                            }),
                        ),
                        None => done(Err(KernelError::Internal("the kernel closed while its fold was parked".into()))),
                    },
                });
            }),
        );
    }
}

impl crate::kernel::Turn<'_> {
    /// The server-backed traits of the client's mount still awaiting their lifecycle event, as the
    /// `_awaitingInit` a leg carries: a client-only trait's INIT never posts, so the host would hold its
    /// deliveries forever (twin of `withMountedSet`, `almadar-runtime/src/evaluation/client-role.ts`).
    pub fn awaiting_init_value(&self) -> Value {
        let defs = self.program().trait_definitions.clone();
        let mut names: Vec<String> = self
            .mount_awaiting()
            .into_iter()
            .filter(|name| {
                defs.get(name.as_str()).is_none_or(|def| {
                    !matches!(self.kernel().dispatch_mode_of(def), DispatchMode::HybridClientOnly)
                })
            })
            .collect();
        names.sort();
        Value::Array(names.into_iter().map(Value::string).collect())
    }

    /// Dispatch through the SEED trait's declared [`DispatchMode`], collecting
    /// whatever server-only effects (`persist`/`fetch`/`call-service`) the
    /// `EffectExecutor` delegated instead of executing — the `RuntimeEnvironment::
    /// Client` path (`executor.rs` `do_persist`/`do_fetch`/`do_call_service`)
    /// routes those to `self.effect_executor`'s configured [`EffectDelegate`]
    /// (installed from `KernelConfig.delegate` at construction — see
    /// [`RuntimeKernel::new`]), which for every client role is the ONE
    /// [`ServerLegCollector`]. `dispatch_with_server_leg` drains it right after
    /// this call's `dispatch`, so effects from an unrelated concurrent dispatch
    /// on another thread must never land here — see the lock-order note on
    /// [`Self::snapshot_trait`]; this method takes no kernel lock itself besides
    /// what `dispatch`/`process_event` already take internally, so two threads
    /// calling `dispatch_with_server_leg` concurrently race on the SAME
    /// collector and may attribute each other's delegated effects to the wrong
    /// leg — acceptable for now (client-role kernels are driven from one
    /// thread; `kernel_concurrent_dispatch_and_apply_no_deadlock` only proves
    /// the LOCKS never deadlock under concurrency, not per-call attribution).
    ///
    /// `orbital` is carried through for tracing/attribution only (no field on
    /// the wire [`EventRequest`] needs it yet — multiple orbitals sharing one
    /// client kernel is future work).
    pub(crate) fn dispatch_with_server_leg(
        &self,
        orbital: &str,
        trait_name: &str,
        entity_id: Option<&str>,
        event: &str,
        payload: Value,
        client_id: Option<&str>,
    ) -> Result<ClientDispatch, KernelError> {
        self.contain_dispatch(move || self.dispatch_with_server_leg_uncontained(orbital, trait_name, entity_id, event, payload, client_id, false))
    }

    /// [`Self::dispatch_with_server_leg`] of an event the host pushed to this client.
    pub(crate) fn dispatch_pushed_with_server_leg(
        &self,
        orbital: &str,
        trait_name: &str,
        entity_id: Option<&str>,
        event: &str,
        payload: Value,
        client_id: Option<&str>,
    ) -> Result<ClientDispatch, KernelError> {
        self.contain_dispatch(move || self.dispatch_with_server_leg_uncontained(orbital, trait_name, entity_id, event, payload, client_id, true))
    }

    fn dispatch_with_server_leg_uncontained(
        &self,
        orbital: &str,
        trait_name: &str,
        entity_id: Option<&str>,
        event: &str,
        payload: Value,
        client_id: Option<&str>,
        pushed: bool,
    ) -> Result<ClientDispatch, KernelError> {
        let (orbital, trait_name, event) = (orbital.to_string(), trait_name.to_string(), event.to_string());
        let (entity_id, client_id) = (entity_id.map(str::to_string), client_id.map(str::to_string));
        let begun = self.host_entry()?.value_event(trait_name, event, move |kernel, trait_name, event| {
            kernel.begin_client_dispatch(&orbital, &trait_name, entity_id.as_deref(), &event, payload, client_id.as_deref())
        })?;
        let outcomes = match self.client_cascade(&begun, false) {
            ClientCascade::HostRuns => Vec::new(),
            ClientCascade::Through(kernel_trait) => self.run_client_dispatch_through(&begun, &kernel_trait)?,
            ClientCascade::Native => self.run_client_dispatch(&begun)?,
        };
        let mut begun = begun;
        begun.pushed = pushed;
        let (trait_name, event) = (std::mem::take(&mut begun.trait_name), std::mem::take(&mut begun.event));
        self.host_entry()?.value_event(trait_name, event, move |kernel, trait_name, event| {
            (begun.trait_name, begun.event) = (trait_name, event);
            Ok(kernel.finish_begun_client_dispatch(begun, &outcomes))
        })
    }

    /// A begun client dispatch run by the program's `.lolo` kernel (`dispatchKernel`): KERNEL_DISPATCH to `kernel_trait`
    /// as a message of the program's mailbox, which steps this kernel's traits with `kernel/step "self"`. The dispatch's
    /// outcomes are those steps', never the `.lolo` kernel's own.
    pub(crate) fn run_client_dispatch_through(&self, begun: &ClientDispatchBegun, kernel_trait: &str) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        let request = kernel_dispatch_request(begun);
        let steps = SelfSteps::new(orbital_core_base::sync::Mutex::new(Some(Vec::new())));
        let collecting = SelfSteps::clone(&steps);
        let kernel_trait = kernel_trait.to_string();
        let ran = self.contain_dispatch(move || {
            let name = DispatchName::Event { trait_name: kernel_trait.clone(), event: "KERNEL_DISPATCH".into() };
            self.host_entry()?.run(name, move |turn| {
                let _collecting = turn.enter_collecting(collecting);
                turn.start_dispatch(&kernel_trait, None, "KERNEL_DISPATCH", request, None, None)
            })
        });
        let outcomes = steps.lock().take().unwrap_or_default();
        ran.map(|_| outcomes)
    }

    /// A client dispatch up to its cascade: the dispatch mode read and the pre-dispatch row its leg replays from (DIST-2).
    pub(crate) fn begin_client_dispatch(
        &self,
        orbital: &str,
        trait_name: &str,
        entity_id: Option<&str>,
        event: &str,
        payload: Value,
        client_id: Option<&str>,
    ) -> Result<ClientDispatchBegun, KernelError> {
        self.admit_entry()?;
        let eid = entity_id.unwrap_or(RUNTIME_SINGLETON).to_string();
        let trait_def = self.kernel()
            .program()
            .trait_definitions
            .get(trait_name)
            .cloned()
            .ok_or_else(|| KernelError::TraitNotFound(trait_name.to_string()))?;
        let mode = self.kernel().dispatch_mode_of(&trait_def);
        let seed_row = self.snapshot_trait(trait_name, Some(&eid)).entity;
        debug!(
            target: "almadar::kernel",
            orbital = %orbital, trait_name = %trait_name, event = %event, mode = ?mode,
            "dispatch_with_server_leg",
        );
        Ok(ClientDispatchBegun {
            trait_name: trait_name.to_string(),
            eid,
            entity_id: entity_id.map(str::to_string),
            event: event.to_string(),
            payload,
            client_id: client_id.map(str::to_string),
            mode,
            seed_row,
            pushed: false,
        })
    }

    /// A begun client dispatch's cascade, run natively in its turn.
    pub(crate) fn run_client_dispatch(&self, begun: &ClientDispatchBegun) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        self.dispatch(&begun.trait_name, Some(&begun.eid), &begun.event, begun.payload.clone())
    }

    /// A begun client dispatch settled from the outcomes its cascade made: the response, its rerenders and its legs.
    pub(crate) fn finish_begun_client_dispatch(&self, begun: ClientDispatchBegun, outcomes: &[(String, ProcessEventResult)]) -> ClientDispatch {
        let mut response = self.response_for(outcomes, &begun.trait_name, &begun.event);
        response.fold_rerenders(&self.rerender_stale());
        let dispatched = self.finish_client_dispatch(LegSeed {
            trait_name: &begun.trait_name,
            event: &begun.event,
            payload: begun.payload,
            entity_id: begun.entity_id.as_deref(),
            client_id: begun.client_id.as_deref(),
            tick: None,
            mode: begun.mode,
            seed_row: &begun.seed_row,
            outcomes,
            response,
            pushed: begun.pushed,
        });
        dispatched
    }

    /// A browser kernel's own `$MOUNT` for `route` ([`Self::announce_browser_run_mount`]) as one client dispatch: the
    /// server work its listeners' cascades reach leaves as its legs, posted before the mount's (EXEC-SEED-7).
    pub fn announce_with_server_leg(
        &self,
        route: &str,
        crumb: Option<&str>,
        client_id: Option<&str>,
    ) -> Result<Option<ClientDispatch>, KernelError> {
        let Some((first, outcomes)) = self.announce_browser_run_mount(route, crumb)? else {
            return Ok(None);
        };
        Ok(Some(self.finish_announced(&first, &outcomes, client_id)))
    }

    /// The client dispatch a browser kernel's own `$MOUNT` made, from the first listener it served and its outcomes.
    fn finish_announced(&self, first: &str, outcomes: &[(String, ProcessEventResult)], client_id: Option<&str>) -> ClientDispatch {
        let event = crate::effects::response::LifecycleEvent::Mount.as_str();
        let mut response = self.response_for(outcomes, first, event);
        response.fold_rerenders(&self.rerender_stale());
        self.finish_client_dispatch(LegSeed {
            trait_name: first,
            event,
            payload: Value::Null,
            entity_id: None,
            client_id,
            tick: None,
            mode: DispatchMode::HybridClientOnly,
            seed_row: &Value::Null,
            outcomes,
            response,
            pushed: false,
        })
    }

    /// Where a begun client dispatch's cascade runs.
    fn client_cascade(&self, begun: &ClientDispatchBegun, pressed: bool) -> ClientCascade {
        // EXEC-DIST-8: a press a server-run trait only passes on reaches the browser's own listeners here.
        let passed_on = pressed
            && !self.kernel().trait_declares(&begun.trait_name, &begun.event)
            && !orbital_core_base::events::is_bus_excluded_event(&begun.event);
        if self.kernel().effect_executor.environment().is_client() && !matches!(begun.mode, DispatchMode::HybridClientOnly) && !passed_on {
            return ClientCascade::HostRuns;
        }
        self.program()
            .dispatch_kernel
            .as_ref()
            .filter(|kernel| kernel.trait_name != begun.trait_name && !kernel.mount.contains(&begun.trait_name))
            .map_or(ClientCascade::Native, |kernel| ClientCascade::Through(kernel.trait_name.clone()))
    }

    /// Drain the delegated server effects the cascade collected and, for a client-role kernel,
    /// wrap them in the leg that replays `seed.event` on the server. The one body behind
    /// [`Self::dispatch_with_server_leg`] and [`Self::dispatch_tick`].
    pub(super) fn finish_client_dispatch(&self, seed: LegSeed<'_>) -> ClientDispatch {
        let LegSeed {
            trait_name,
            event,
            payload,
            entity_id: raw_entity_id,
            client_id,
            tick,
            mode,
            seed_row,
            outcomes,
            response,
            pushed,
        } = seed;
        let (_, delegating_traits) = self.kernel().drain_server_leg_collector();
        let mut response = response;
        // EXEC-DIST-6: one leg whose own work reaches browser-stored rows and server work refuses the dispatch.
        let mut mixed = false;
        let hybrid = matches!(mode, DispatchMode::HybridClientOnly);
        let client = self.kernel().effect_executor.environment().is_client();
        let mut owner_legs = 0usize;
        // The client's mount rides every leg so the host holds a seed for a trait this client has not initialized yet.
        let awaiting = self.awaiting_init_value();
        let mut unsealed: Option<String> = None;
        let mut with_awaiting = |event: &str, payload: Value| match payload {
            Value::Object(mut map) => {
                map.insert("_awaitingInit".into(), awaiting.clone());
                Some(Value::Object(map))
            }
            Value::Null => Some(Value::object(ValueMap::from_iter([("_awaitingInit".into(), awaiting.clone())]))),
            other if awaiting.as_list().is_some_and(|names| names.iter().next().is_none()) => Some(other),
            _ => {
                unsealed = Some(format!("leg {event}: a payload that is not a record cannot carry the traits still awaiting INIT"));
                None
            }
        };
        let delegated_by = |name: &str| {
            outcomes
                .iter()
                .filter(|(t, r)| r.executed && t == name)
                .flat_map(|(_, r)| r.effect_results.iter())
                .filter(|ran| matches!(ran.outcome, EffectOutcome::Delegated(_)))
                .map(|ran| &ran.effect)
                .collect::<Vec<&Effect>>()
        };
        // EXEC-DIST-1, -2 (P-071): the browser steps only `[client]` traits. A server seed is posted as its event; a
        // `[client]` step's own server work is posted as that step; a delivery a `[client]` step made to a server trait is
        // posted to it. The host holds every server trait's state and answers with frames.
        let mut server_legs: Vec<EventRequest> = Vec::new();
        // The steps posted to the server: its replay delivers what they emitted, so no leg of ours does (EXEC-DIST-2).
        let mut replayed: HashSet<usize> = HashSet::new();
        if client {
            // EXEC-DIST-8: the event itself reaches its listeners, whether or not its trait has an arm for it. One its trait's
            // guard refused is not handed on, and one its arm raises again is handed on as that emit.
            let handed_on = outcomes.iter().find(|(t, _)| t == trait_name).is_none_or(|(_, r)| match r.executed {
                true => !r.effect_results.iter().any(|ran| matches!(&ran.effect, Effect::Emit { event: again, .. } if again == event) && !ran.is_failed()),
                false => r.guards.is_empty(),
            });
            let raised = (tick.is_none() && hybrid && !pushed && handed_on && !orbital_core_base::events::is_bus_excluded_event(event))
                .then(|| self.kernel().emit_source_on(trait_name, raw_entity_id.unwrap_or(RUNTIME_SINGLETON)));
            let raised_off_client = raised.as_ref().is_some_and(|source| self.kernel().heard_off_client(event, source));
            let seed_owes = tick.is_none() && (!hybrid || raised_off_client || delegating_traits.contains(trait_name) || outcomes.iter().any(|(t, r)| t == trait_name && self.kernel().step_owes_host(t, r)));
            if seed_owes {
                let replayed_from = if seed_row.is_null() && self.kernel().reads_shared_frame(trait_name) {
                    outcomes
                        .iter()
                        .find(|(t, r)| t == trait_name && r.executed)
                        .and_then(|(_, r)| r.entry.as_ref())
                        .map(|entry| entry.entity_before.to_value())
                        .unwrap_or(Value::Null)
                } else {
                    seed_row.clone()
                };
                let seed_from = outcomes
                    .iter()
                    .find(|(t, r)| t == trait_name && r.executed)
                    .map(|(_, r)| r.previous_state.clone());
                server_legs.push(EventRequest {
                    event: event.to_string(),
                    tick: tick.map(str::to_string),
                    payload: with_awaiting(event, payload.clone()),
                    entity_id: raw_entity_id.map(str::to_string),
                    target_trait: Some(trait_name.to_string()),
                    client_id: client_id.map(str::to_string),
                    source_trait: Some(trait_name.to_string()),
                    traits: seed_from.map(|from| {
                        vec![TraitFrom { r#trait: trait_name.to_string(), from, event: Some(event.to_string()) }]
                    }),
                    entity_by_trait: (!replayed_from.is_null()).then(|| ValueMap::from_iter([(trait_name.into(), replayed_from)])),
                    ..Default::default()
                });
            }
            let replays = |name: &str, event: &str| self.kernel().leg_residence((name, event), delegated_by(name)).0 != Some(LegResidence::Browser);
            let seed_step = outcomes.iter().position(|(t, r)| r.executed && t == trait_name);
            replayed.extend(seed_step.filter(|_| seed_owes && replays(trait_name, event)));
            for (at, (t, r)) in outcomes.iter().enumerate().filter(|(i, (_, r))| r.executed && Some(*i) != seed_step) {
                let Some(entry) = r.entry.as_ref() else { continue };
                if !self.kernel().step_owes_host(t, r) {
                    continue;
                }
                let Some(delivered) = r.event.clone() else { continue };
                replayed.extend(replays(t, &delivered).then_some(at));
                let delivery = DeliveryRecord::from_value(&entry.view.event);
                let payload = with_awaiting(&delivered, Value::clone(&r.payload));
                server_legs.push(EventRequest {
                    event: delivered,
                    tick: tick.map(str::to_string),
                    payload: payload.clone(),
                    entity_id: raw_entity_id.map(str::to_string),
                    target_trait: Some(t.clone()),
                    client_id: client_id.map(str::to_string),
                    source_trait: delivery.as_ref().and_then(|d| d.source.r#trait.clone()),
                    // The state this step left: the server may hold an older one, moved past here by steps it was never told of.
                    traits: Some(vec![TraitFrom { r#trait: t.clone(), from: r.previous_state.clone(), event: r.event.clone() }]),
                    entity_by_trait: (!entry.entity_before.is_null()).then(|| ValueMap::from_iter([(t.clone().into(), entry.entity_before.to_value())])),
                    dispatch_log: dispatch_log_of(self.kernel(), t, entry),
                    delivery: delivery.map(|delivery| delivery.compacted(payload.as_ref())),
                    ..Default::default()
                });
            }
            // The event's own listeners go before those of each emit (EXEC-QUEUE-2). A posted seed is the host's to hand on.
            if let Some(source) = raised.filter(|_| !(seed_owes && replays(trait_name, event))) {
                let mut unheard = Vec::new();
                self.unheard_of(trait_name, (event, &payload), &source, outcomes, &mut unheard);
                for unheard in unheard {
                    let mut leg = self.unheard_leg(trait_name, unheard, raw_entity_id, client_id);
                    let mapped = leg.payload.take().unwrap_or(Value::Null);
                    leg.payload = with_awaiting(&leg.event, mapped);
                    owner_legs += 1;
                    server_legs.push(leg);
                }
            }
            for (_, (t, r)) in outcomes.iter().enumerate().filter(|(at, _)| !replayed.contains(at)) {
                for unheard in self.unheard_deliveries(t, r, outcomes) {
                    let mut leg = self.unheard_leg(t, unheard, raw_entity_id, client_id);
                    leg.tick = tick.map(str::to_string);
                    let mapped = leg.payload.take().unwrap_or(Value::Null);
                    leg.payload = with_awaiting(&leg.event, mapped);
                    owner_legs += 1;
                    server_legs.push(leg);
                }
            }
            // EXEC-DIST-6: each leg runs where its own work is.
            for leg in &mut server_legs {
                let target = leg.target_trait.clone().unwrap_or_else(|| trait_name.to_string());
                let (at, mixes) = self.kernel().leg_residence((&target, &leg.event), delegated_by(&target));
                leg.residence = at;
                mixed |= mixes;
            }
        }
        // The host holds the circuit state but not a client-side write into a `[shared]` frame: the leg carries the
        // frame the host replays the event from (G-CROSS-260).
        let shared_frame = self.kernel()
            .reads_shared_frame(trait_name)
            .then(|| {
                outcomes
                    .iter()
                    .find(|(t, r)| t == trait_name && r.executed)
                    .and_then(|(_, r)| r.entry.as_ref())
                    .map(|entry| entry.entity_before.to_value())
                    .filter(|row| !row.is_null())
            })
            .flatten();
        let mut stateful_leg =
            (server_legs.is_empty() && !hybrid && self.kernel().effect_executor.environment().is_client())
                .then(|| StatefulLeg {
                    leg: EventRequest {
                        event: event.to_string(),
                        payload: with_awaiting(event, payload.clone()),
                        entity_id: raw_entity_id.map(str::to_string),
                        target_trait: Some(trait_name.to_string()),
                        client_id: client_id.map(str::to_string),
                        source_trait: Some(trait_name.to_string()),
                        entity_by_trait: shared_frame
                            .map(|row| ValueMap::from_iter([(trait_name.into(), row)])),
                        ..Default::default()
                    },
                    awaiting: if tick.is_some() {
                        Vec::new()
                    } else if outcomes.is_empty() {
                        let from = self
                            .get_state(trait_name, raw_entity_id)
                            .map(|held| held.current_state.to_string())
                            .unwrap_or_default();
                        vec![self.kernel().awaiting_trait(trait_name, event, from)]
                    } else {
                        self.kernel().awaiting_of(outcomes)
                    },
                });
        let refusal = if mixed {
            Some(format!(
                "residence: one dispatch of {trait_name} on {event} reaches browser-stored data and server data; split it with an emit and a listen"
            ))
        } else {
            unsealed
        };
        if let Some(refusal) = refusal {
            response.success = false;
            response.error = Some(refusal);
            server_legs.clear();
            stateful_leg = None;
        }
        if !server_legs.is_empty() {
            OWNER_DECIDED_LEGS.fetch_add(owner_legs, core::sync::atomic::Ordering::Relaxed);
        }
        let awaiting = if tick.is_some() || server_legs.is_empty() {
            Vec::new()
        } else if !hybrid {
            let from = self.get_state(trait_name, raw_entity_id).map(|held| held.current_state.to_string()).unwrap_or_default();
            vec![self.kernel().awaiting_trait(trait_name, event, from)]
        } else {
            self.kernel().awaiting_of(outcomes)
        };
        ClientDispatch {
            response,
            server_legs,
            outcomes: outcomes.to_vec(),
            seed: (trait_name.to_string(), event.to_string()),
            mode,
            awaiting,
            stateful_leg,
        }
    }

    /// The deliveries the browser-run step `result` of `trait_name` emitted to server-run traits that the browser did not
    /// step (its copy had no arm, or a guard read it): the host owns their state, so they are the host's to decide.
    /// A delivery held for its listener's lifecycle step (EXEC-SEED-2) stays the browser's.
    fn unheard_deliveries(
        &self,
        trait_name: &str,
        result: &ProcessEventResult,
        outcomes: &[(String, ProcessEventResult)],
    ) -> Vec<UnheardDelivery> {
        if !result.executed || self.kernel().trait_dispatch_mode(trait_name) != Some(DispatchMode::HybridClientOnly) {
            return Vec::new();
        }
        let source = self.kernel().emit_source_on(trait_name, &result.entity_id);
        let mut unheard: Vec<UnheardDelivery> = Vec::new();
        for effect in result.effect_results.iter().filter(|effect| !effect.is_failed()) {
            let Effect::Emit { event, payload } = &effect.effect else {
                continue;
            };
            self.unheard_of(trait_name, (event, payload), &source, outcomes, &mut unheard);
        }
        unheard
    }

    /// The deliveries of one event of `trait_name`, `(event, payload)` from `source`, to the listeners the host owns and
    /// the browser did not step.
    fn unheard_of(
        &self,
        trait_name: &str,
        (event, payload): (&str, &Value),
        source: &BusEventSource,
        outcomes: &[(String, ProcessEventResult)],
        unheard: &mut Vec<UnheardDelivery>,
    ) {
        let of_this_emit = unheard.len();
        for listener in self.kernel().local_only(self.program().listeners.matching(event, source)) {
            let stepped = outcomes.iter().any(|(name, ran)| {
                *name == listener.trait_name
                    && ran.executed
                    && ran.event.as_deref() == Some(listener.triggers.as_str())
                    && delivery_emitter(ran).as_deref() == Some(trait_name)
            });
            // Several listens of one input are one leg: the host delivers it by each of them. A second emit is a second message.
            let repeated = unheard[of_this_emit..].iter().any(|seen| {
                seen.listener.trait_name == listener.trait_name && seen.listener.triggers == listener.triggers
            });
            if self.kernel().host_owns(&listener.trait_name) && !stepped && !repeated {
                unheard.push(UnheardDelivery {
                    listener,
                    event: event.to_string(),
                    payload: payload.clone(),
                    source: source.clone(),
                });
            }
        }
    }

    /// The leg that hands `unheard`, emitted by `emitter`, to the host: its mapped payload, and the browser's copy of
    /// the target, which a host that holds the state ignores.
    fn unheard_leg(
        &self,
        emitter: &str,
        unheard: UnheardDelivery,
        entity_id: Option<&str>,
        client_id: Option<&str>,
    ) -> EventRequest {
        let UnheardDelivery { listener, event, payload, source } = unheard;
        // A failed mapping posts no payload: the host maps again from the delivery record and refuses it (EXEC-QUEUE-3).
        let ctx = self.listen_mapping_context(&payload, None);
        let mapped = self
            .mapped_for_listener(&ctx, &listener.trait_name, listener.payload_mapping.as_deref(), &payload)
            .unwrap_or(Value::Null);
        // A keyed listener's row is the host's to name (EXEC-STEP-1a): the leg names none and carries no copy of it.
        let keyed = listener.key.is_some();
        let entity_id = entity_id.filter(|_| !keyed);
        let held = self.snapshot_trait(&listener.trait_name, entity_id);
        let mapped = (!mapped.is_null()).then_some(mapped);
        EventRequest {
            event: listener.triggers.clone(),
            payload: mapped.clone(),
            entity_id: entity_id.map(str::to_string),
            target_trait: Some(listener.trait_name.clone()),
            client_id: client_id.map(str::to_string),
            source_trait: Some(emitter.to_string()),
            traits: (!keyed && !held.state.is_empty()).then(|| {
                vec![TraitFrom {
                    r#trait: listener.trait_name.clone(),
                    from: held.state.clone(),
                    event: Some(listener.triggers.clone()),
                }]
            }),
            entity_by_trait: (!keyed && !held.entity.is_null())
                .then(|| ValueMap::from_iter([(listener.trait_name.clone().into(), held.entity.clone())])),
            delivery: DeliveryRecord::from_value(&delivery_record_value(&event, &payload, &source)).map(|delivery| delivery.compacted(mapped.as_ref())),
            ..Default::default()
        }
    }

    /// The legs a fold's own arms owe the host, one per trait whose arm delegated an effect: a trait
    /// continuing its own unconsumed emit, one whose delegated data lives in the browser store, or a
    /// listener whose emitter ran in this fold and posts no leg (EXEC-DIST-10). Any other listener's server
    /// work is the host's own cascade (it ran the emitter, or the emitter's own leg fans out there), so it is
    /// dropped. Drains the collector, so the fold's effects never ride a later dispatch.
    /// `pushed`: the outcomes are the listeners of an emit pushed to this client as a live message. The host did not
    /// run them in this client's session (that is why the message was pushed), so a listener of that emit posts the
    /// server work its step reaches.
    pub(crate) fn fold_follow_on_legs(
        &self,
        outcomes: &[(String, ProcessEventResult)],
        client_id: Option<&str>,
        pushed: bool,
        host_left: &[String],
    ) -> Result<Vec<EventRequest>, KernelError> {
        self.admit_entry()?;
        let _ = self.kernel().drain_server_leg_collector();
        let registered = self.program();
        let residence = orbital_core_base::runs_on::Residence::of_entities(
            registered.entity_definitions.values(),
        )
        .with_operator_sites(Arc::clone(&registered.operator_sites));
        let delegates = |result: &ProcessEventResult| {
            result.executed
                && result
                    .effect_results
                    .iter()
                    .any(|r| matches!(r.outcome, EffectOutcome::Delegated(_)))
        };
        let ran_client_side: HashSet<&str> = outcomes
            .iter()
            .filter(|(_, result)| result.executed && !delegates(result))
            .map(|(trait_name, _)| trait_name.as_str())
            .collect();
        let steps: Vec<(
            &String,
            &ProcessEventResult,
            &DeliveryEntry,
            Option<DeliveryRecord>,
        )> = outcomes
            .iter()
            .filter_map(|(trait_name, result)| {
                let entry = result.entry.as_ref().filter(|_| result.executed)?;
                Some((
                    trait_name,
                    result,
                    entry,
                    DeliveryRecord::from_value(&entry.view.event),
                ))
            })
            .collect();
        let chain: Vec<(&str, Option<&str>)> = steps
            .iter()
            .map(|(t, _, _, delivery)| {
                (
                    t.as_str(),
                    delivery.as_ref().and_then(|d| d.source.r#trait.as_deref()),
                )
            })
            .collect();
        let client_only = |name: &str| {
            registered.trait_definitions
                .get(name)
                .is_some_and(|def| {
                    matches!(self.kernel().dispatch_mode_of(def), DispatchMode::HybridClientOnly)
                })
        };
        let unheard_at: Vec<Vec<UnheardDelivery>> =
            steps.iter().map(|(t, r, _, _)| self.unheard_deliveries(t, r, outcomes)).collect();
        let owner_at: Vec<bool> = steps.iter().map(|(t, r, _, _)| self.kernel().owner_decides_step(t, r)).collect();
        let mut owner_legs = 0usize;
        // A server trait a client-run step reaches is the leg when it or a step its emits reach later needs the server;
        // the steps of its cascade are the host's from it, never legs of their own (EXEC-DIST-10).
        let mut covered: HashSet<&str> = HashSet::new();
        // A step posted only for its browser-stored rows is replayed by no server: its messages are ours to post.
        let mut rows_only: HashSet<usize> = HashSet::new();
        let mut legs = Vec::new();
        for (i, (trait_name, result, entry, delivery)) in steps.iter().enumerate() {
            let delegated: Vec<&Effect> = result
                .effect_results
                .iter()
                .filter(|r| matches!(r.outcome, EffectOutcome::Delegated(_)))
                .map(|r| &r.effect)
                .collect();
            let emitter = chain[i].1;
            let browser_data = !delegated.is_empty()
                && delegated.iter().all(|e| browser_data_effect(e, &residence));
            let posts = if browser_data {
                true
            } else if emitter.is_some_and(|e| covered.contains(e)) && !client_only(trait_name) {
                covered.insert(trait_name.as_str());
                false
            } else if emitter == Some(trait_name.as_str()) {
                self.kernel().step_owes_host(trait_name, result)
            } else if emitter.is_some_and(|e| ran_client_side.contains(e)) {
                let before = self.kernel().step_owes_host(trait_name, result)
                    || (!client_only(trait_name)
                        && chain_needs_server(&chain, i, |j| self.kernel().step_owes_host(steps[j].0, steps[j].1)));
                let owned = !client_only(trait_name)
                    && chain_needs_server(&chain, i, |j| owner_at[j] || !unheard_at[j].is_empty());
                owner_legs += usize::from(!before && owned);
                before || owned
            } else if client_only(trait_name) {
                // The host leaves a browser-run listener to the browser (EXEC-ENDPOINT-3a): its server work is the browser's to post.
                self.kernel().step_owes_host(trait_name, result)
            } else if (pushed || host_left.iter().any(|t| t == *trait_name))
                && !emitter.is_some_and(|e| chain.iter().any(|(t, _)| *t == e))
            {
                // The host keeps its own copy of a trait that commits here first: the step is posted so that copy follows.
                self.kernel().committed_here(trait_name) || self.kernel().step_owes_host(trait_name, result)
            } else {
                false
            };
            let Some(event) = result.event.clone().filter(|_| posts) else {
                continue;
            };
            covered.insert(trait_name.as_str());
            rows_only.extend(browser_data.then_some(i));
            let leg_payload = (!result.payload.is_null()).then(|| Value::clone(&result.payload));
            let residence = self.kernel().leg_residence((trait_name, &event), delegated.iter().copied()).0;
            legs.push(EventRequest {
                event: event.clone(),
                payload: leg_payload.clone(),
                target_trait: Some(trait_name.to_string()),
                source_trait: Some(emitter.unwrap_or(trait_name).to_string()),
                client_id: client_id.map(str::to_string),
                traits: Some(vec![TraitFrom {
                    r#trait: trait_name.to_string(),
                    from: result.previous_state.clone(),
                    event: Some(event),
                }]),
                entity_by_trait: (!entry.entity_before.is_null()).then(|| {
                    ValueMap::from_iter([(
                        trait_name.to_string().into(),
                        entry.entity_before.to_value(),
                    )])
                }),
                delivery: delivery.clone().map(|delivery| delivery.compacted(leg_payload.as_ref())),
                dispatch_log: dispatch_log_of(self.kernel(), trait_name, entry),
                residence,
                ..Default::default()
            });
        }
        for (i, (trait_name, _, _, _)) in steps.iter().enumerate() {
            if covered.contains(trait_name.as_str()) && !rows_only.contains(&i) {
                continue;
            }
            for unheard in unheard_at[i].iter().cloned() {
                let mut leg = self.unheard_leg(trait_name, unheard, None, client_id);
                let target = leg.target_trait.as_deref().unwrap_or(trait_name);
                leg.residence = self.kernel().leg_residence((target, &leg.event), core::iter::empty()).0;
                owner_legs += 1;
                legs.push(leg);
            }
        }
        OWNER_DECIDED_LEGS.fetch_add(owner_legs, core::sync::atomic::Ordering::Relaxed);
        Ok(legs)
    }

    /// Fold a server [`EventResponse`] into this kernel: `data`/`entity_by_trait`
    /// merge into the entity source (server wins), `states{}` write through as a
    /// RECONCILE (no guard evaluation — the server already decided the
    /// transition fired), and every `emitted_events` entry NOT in
    /// `already_delivered` fans out through the SAME cascade [`Self::dispatch`]
    /// uses — the Rust twin of `useTraitStateMachine.ts`'s
    /// `stampLocallyDeliveredEchoes`, so a live-push echo of an event this
    /// client already realized locally doesn't re-run it.
    ///
    /// An emit whose source trait has an arm for it from its reconciled state and
    /// that the host did not already run (`source.dispatched`) is delivered to that
    /// trait first; its listeners fan out from that delivery.
    ///
    /// `already_delivered` filters only those reported emits (EXEC-DIST-10): a step the fold runs is a new
    /// delivery even when its pair matches one the dispatch delivered, and the step caps bound its cycles.
    pub fn apply_server_response(
        &self,
        response: &EventResponse,
        already_delivered: &HashSet<(String, String)>,
    ) -> Result<Vec<(String, ProcessEventResult)>, KernelError> {
        self.apply_server_response_with(response, already_delivered)
            .map(|(outcomes, _)| outcomes)
    }

    /// [`Self::apply_server_response`], also reporting what the response's frame delta did to this kernel's frames.
    pub fn apply_server_response_with(
        &self,
        response: &EventResponse,
        already_delivered: &HashSet<(String, String)>,
    ) -> Result<(Vec<(String, ProcessEventResult)>, FramesApplied), KernelError> {
        let (response, already_delivered) = (response.clone(), already_delivered.clone());
        self.fold(
            move |turn| turn.begin_server_fold(&response, &already_delivered, LegResidence::Server),
            |_, frames_applied, outcomes| Ok((outcomes, frames_applied)),
        )
    }

    /// A fold as three messages of the program's mailbox: `begin` applies what needs no step, its deliveries run as one
    /// run that parks like any other (EXEC-CONC-9a), and `finish` seals what the run made.
    pub(crate) fn fold<K: Send + 'static, R: Send + 'static>(
        &self,
        begin: impl for<'t> FnOnce(&crate::kernel::Turn<'t>) -> Result<(FoldDeliveries, K), KernelError> + Send + 'static,
        finish: impl for<'t> FnOnce(&crate::kernel::Turn<'t>, K, Vec<(String, ProcessEventResult)>) -> Result<R, KernelError> + Send + 'static,
    ) -> Result<R, KernelError> {
        self.contain_dispatch(move || {
            let (deliveries, kept) = self.host_entry()?.value(DispatchName::Kernel(KernelEntry::Fold), begin)?;
            let outcomes = self.host_entry()?.run(DispatchName::Kernel(KernelEntry::Fold), move |turn| turn.start_fold_deliveries(deliveries.0))?;
            self.host_entry()?.value(DispatchName::Kernel(KernelEntry::Fold), move |turn| finish(turn, kept, outcomes))
        })
    }

    /// The first message of a server answer's fold, for an answer of the kernel at `from`: its rows, paints, frames and
    /// states land, and its undelivered emits are returned as deliveries.
    pub(crate) fn begin_server_fold(
        &self,
        response: &EventResponse,
        already_delivered: &HashSet<(String, String)>,
        from: LegResidence,
    ) -> Result<(FoldDeliveries, FramesApplied), KernelError> {
        self.admit_entry()?;
        let _restore = self.restore_on_crash();
        if let Some(misfit) = self.kernel().response_rows_misfit(response) {
            return Err(KernelError::InvalidResponse(misfit));
        }
        if let Some(data) = &response.data {
            for (entity_type, rows) in data {
                for row in rows {
                    let id = wire_row_id(row);
                    self.kernel().entity_source
                        .write(entity_type, &id, row)
                        .map_err(KernelError::Internal)?;
                }
                self.kernel().rows.note_write(entity_type);
            }
        }
        for written in response.effect_results.iter().flatten() {
            if written.effect == crate::effects::response::ServerEffectKind::Persist
                && written.success
            {
                match &written.entity_type {
                    Some(entity_type) => {
                        // The host's write replaces the browser's copy of rows it already holds, so a later local fetch is not stale.
                        let written_row = written.data.as_ref().and_then(|row| {
                            row.as_object()
                                .and_then(|o| o.get("id"))
                                .and_then(Value::as_str)
                                .map(|id| (id.to_string(), row))
                        });
                        if let Some((id, row)) = written_row {
                            let held = self.kernel()
                                .entity_source
                                .find(entity_type, &id)
                                .map_err(KernelError::Internal)?
                                .is_some()
                                || !self.kernel()
                                    .entity_source
                                    .list(entity_type)
                                    .map_err(KernelError::Internal)?
                                    .is_empty();
                            if held {
                                self.kernel().entity_source
                                    .write(entity_type, &id, row)
                                    .map_err(KernelError::Internal)?;
                            } else {
                                tracing::debug!(target: "almadar:trace:delivery", entity = %entity_type, receiver = "browser", reason = "client-holds-no-rows-of-entity", "host row write dropped");
                            }
                        }
                        self.kernel().rows.note_write(entity_type)
                    }
                    None => {
                        let operations = written.data.as_ref().and_then(|summary| summary.get_path("operations"));
                        for entity_type in operations
                            .as_deref()
                            .and_then(Value::as_list)
                            .into_iter()
                            .flat_map(|operations| operations.iter())
                            .filter_map(|op| {
                                op.get_path("entityType")?.as_str().map(str::to_string)
                            })
                        {
                            self.kernel().rows.note_write(&entity_type);
                        }
                    }
                }
            }
        }

        // The host's paint of a slot is newer than the kernel's own render of it, unless the client stepped that trait past it.
        let stale = self.stale_host_paints(response);
        {
            for (_, painted) in response
                .client_effects_by_trait
                .iter()
                .flatten()
                .enumerate()
                .filter(|(index, _)| !stale.contains(index))
            {
                if let orbital_core_base::client_effect::ClientEffect::RenderUi { slot, config } =
                    &painted.effect
                {
                    self.keep_host_paint(&painted.trait_name, slot, config.as_ref());
                }
            }
        }

        let client_only: HashSet<String> = {
            let defs: Vec<Arc<TraitDefinition>> = self.kernel()
                .program()
                .trait_definitions
                .values()
                .cloned()
                .collect();
            defs.iter()
                .filter(|d| self.kernel().dispatch_mode_of(d) == DispatchMode::HybridClientOnly)
                .map(|d| d.name.clone())
                .collect()
        };

        let frames_applied = self.apply_server_frames(response.frames.as_ref(), from)?;

        // A host that numbers its record's epoch sends its own traits' states as `state` ops in version order
        // (EXEC-DIST-4); `states` then speaks only for the traits this client commits itself.
        let versioned = self.kernel().inbound_views.versioned();
        let mut moved: Vec<(String, String)> = Vec::new();
        {
            let now_ms = self.entry_ms();
            for (trait_name, state_name) in &response.states {
                if versioned && !self.kernel().committed_here(trait_name) {
                    continue;
                }
                let frame_id = frames_applied.ids.get(&self.kernel().trait_frame_key(trait_name));
                let row = frame_id.map_or(RUNTIME_SINGLETON, String::as_str);
                let now = self.with_held_state(trait_name, row, |s| s.current_state.clone());
                if !self.kernel().host_report_continues(trait_name, now.as_deref(), response) {
                    continue;
                }
                // A step that owed the host nothing ran here; a host that did not run the trait reports its own copy.
                if now.is_some()
                    && response.transitions.is_some()
                    && RuntimeKernel::host_ran_from(trait_name, response).is_none()
                {
                    tracing::trace!(target: "almadar:trace:delivery", trait_name = %trait_name, receiver = "browser", reason = "host-did-not-run-trait", "host state skipped");
                    continue;
                }
                if self
                    .create_instance_then(trait_name, row, now_ms, |state| {
                        if state.current_state != *state_name {
                            moved.push((trait_name.clone(), state_name.clone()));
                        }
                        state.transition_to(state_name, now_ms);
                    })
                    .is_err()
                {
                    tracing::debug!(target: "almadar:trace:delivery", trait_name = %trait_name, receiver = "browser", reason = "instance-not-created", "host state dropped");
                }
            }
        }

        let mut fanned: Vec<CascadeItem> = Vec::new();
        let mut host_left: Vec<String> = Vec::new();
        // A delivered pair is the host's first copy of it, its echo; a later copy came from a step the browser never ran.
        let mut echoes: HashSet<(String, String)> = already_delivered.clone();
        for ev in &response.emitted_events {
            let source = ev.source.clone().unwrap_or_default();
            let source_trait = source.r#trait.clone().unwrap_or_default();
            if echoes.remove(&(source_trait.clone(), ev.event.clone())) {
                continue;
            }
            let payload = ev.payload.clone().unwrap_or(Value::Null);
            let host_ran = source.dispatched == Some(true);
            // A source this client does not hold has no state here and handles nothing; it goes to its listeners.
            if !host_ran
                && self
                    .current_state_of(&source_trait, Some(RUNTIME_SINGLETON))
                    .is_some_and(|state| self.kernel().trait_handles(&source_trait, &state, &ev.event))
            {
                let payload = Arc::new(payload);
                fanned.push(CascadeItem {
                    trait_name: source_trait.clone(),
                    event: ev.event.clone(),
                    delivery: Arc::new(delivery_record_value(&ev.event, &payload, &source)),
                    source_payload: Arc::clone(&payload),
                    payload,
                    listen_guard: None,
                    fans_out: true,
                    on_one_state: false,
                    repaint: None,
                    completion: false,
                    listen_key: None,
                    row: None,
                    asker: None,
                    asker_row: None,
                    own: false,
                    seeded: None,
                    mapping_failed: None,
                });
                continue;
            }
            let before = fanned.len();
            self.collect_listener_targets(
                &source,
                &source_trait,
                &ev.event,
                &payload,
                &[],
                &mut fanned,
            );
            // The host's own fan-out already ran this emit's listeners (their rows and renders are in
            // this response); a client-only listener is the exception, its host run being dropped, and so is a listener
            // the client keeps its own copy of that the host's step list shows it did not run (its copy had no arm
            // for it); a response with no step list is no evidence against the stamp.
            if host_ran {
                let mut reached = fanned.split_off(before);
                reached.retain(|item| {
                    if client_only.contains(&item.trait_name) {
                        return true;
                    }
                    let unrun = self.kernel().committed_here(&item.trait_name)
                        && response.transitions.as_ref().is_some_and(|hops| {
                            !hops.iter().any(|hop| {
                                hop.trait_name == item.trait_name && hop.event.as_deref() == Some(&*item.event)
                            })
                        });
                    if unrun {
                        host_left.push(item.trait_name.clone());
                    }
                    unrun
                });
                fanned.extend(reached);
            }
        }

        let mut frames_applied = frames_applied;
        frames_applied.host_left = host_left;
        frames_applied.states.extend(moved);
        Ok((FoldDeliveries(fanned.into()), frames_applied))
    }

    /// The deliveries an emit's declared listeners are owed.
    pub(crate) fn emit_deliveries(
        &self,
        emitted: &orbital_core_base::bus_event::EmittedEvent,
        emitter_ran: bool,
    ) -> Result<FoldDeliveries, KernelError> {
        self.admit_entry()?;
        let _restore = self.restore_on_crash();
        let source = emitted.source.clone().unwrap_or_default();
        let source_trait = source.r#trait.clone().unwrap_or_default();
        let payload = emitted.payload.clone().unwrap_or(Value::Null);
        let ran: &[String] = if emitter_ran {
            std::slice::from_ref(&source_trait)
        } else {
            &[]
        };
        let mut fanned: Vec<CascadeItem> = Vec::new();
        self.collect_listener_targets(
            &source,
            &source_trait,
            &emitted.event,
            &payload,
            ran,
            &mut fanned,
        );
        Ok(FoldDeliveries(fanned.into()))
    }

    /// A mount's plan (EXEC-DIST-9), the one decision every host runs a mount through: of the traits the request
    /// carries a copy of, only those whose state the ended session held (`restored`) are restored — seeded at their
    /// carried `from` state and row, their lifecycle event not run, unless the ended session left one waiting on a
    /// deferred ask: that one hears its lifecycle event from the restored state. Every other seed runs its lifecycle
    /// event from the trait's own state; a carried copy of it is the client's own step and is ignored.
    pub fn prepare_mount(
        &self,
        restored: &std::collections::BTreeSet<String>,
        seeds: &[crate::effects::MountSeed],
        traits: Option<&[TraitFrom]>,
        entity_by_trait: Option<&ValueMap>,
        entity_id: Option<&str>,
    ) -> MountPlan {
        // EXEC-DIST-9: a host that holds the circuit state takes no client's copy of a server-run trait.
        let holds_state = self.kernel().settings.stateful.load(std::sync::atomic::Ordering::SeqCst);
        let clients_copy = |name: &str| !holds_state || self.kernel().browser_placed(name);
        let carried: HashSet<String> = traits
            .into_iter()
            .flatten()
            .map(|t| t.r#trait.clone())
            .chain(
                entity_by_trait
                    .into_iter()
                    .flat_map(|rows| rows.keys().map(|k| k.to_string())),
            )
            .filter(|name| {
                restored.contains(name) && clients_copy(name) && seeds.iter().any(|seed| &seed.r#trait == name)
            })
            .collect();
        let restored_rows: ValueMap = entity_by_trait
            .iter()
            .flat_map(|rows| rows.iter())
            .filter(|(name, _)| carried.contains(name.as_str()))
            .map(|(name, row)| (name.clone(), row.clone()))
            .collect();
        if !carried.is_empty() {
            let restored_traits: Vec<TraitFrom> = traits
                .into_iter()
                .flatten()
                .filter(|t| carried.contains(&t.r#trait))
                .cloned()
                .collect();
            self.seed_leg(&restored_traits, Some(&restored_rows), entity_id);
        }
        // A browser-run seed's host copy is stale once the browser took its own steps, so its lifecycle event runs from
        // the state and row the mount carries, the browser's (EXEC-DIST-9).
        let registered = self.program();
        let browser_seeds: Vec<TraitFrom> =
            self.kernel().owed_mount_seeds(seeds, traits).into_iter().filter(|t| !carried.contains(&t.r#trait)).collect();
        if !browser_seeds.is_empty() {
            let rows: ValueMap = entity_by_trait
                .iter()
                .flat_map(|rows| rows.iter())
                .filter(|(name, _)| browser_seeds.iter().any(|t| t.r#trait == name.as_str()))
                .map(|(name, row)| (name.clone(), row.clone()))
                .collect();
            self.seed_leg(&browser_seeds, Some(&rows), entity_id);
        }
        // A browser-run trait that is no seed of this mount still runs here when a seed's cascade reaches it
        // (EXEC-DIST-10): the row its lifecycle step wrote in the browser is folded, or it runs over defaults.
        let riders: ValueMap = {
            let defs = &registered.trait_definitions;
            entity_by_trait
                .iter()
                .flat_map(|rows| rows.iter())
                .filter(|(name, _)| {
                    !carried.contains(name.as_str())
                        && (clients_copy(name.as_str()) || restored.is_empty() && self.kernel().reads_shared_frame(name.as_str()))
                        && !seeds.iter().any(|seed| seed.r#trait == name.as_str())
                        && !browser_seeds.iter().any(|t| t.r#trait == name.as_str())
                        && defs.contains_key(name.as_str())
                })
                .map(|(name, row)| (name.clone(), row.clone()))
                .collect()
        };
        if !riders.is_empty() {
            self.seed_leg(&[], Some(&riders), entity_id);
        }
        // A restored trait still waiting on an ask the ended session deferred will never hear its answer: its stale
        // asks are dropped and it hears its lifecycle event from the restored state (owner 2026-11-12, G-CROSS-388).
        let bare_row = entity_id.unwrap_or(RUNTIME_SINGLETON);
        let row = self.session_eid(bare_row);
        let session = self.session_key();
        let orphaned: HashSet<String> = carried
            .iter()
            .filter(|name| {
                let key = ((*name).clone(), row.clone());
                let left_waiting = self.kernel().session_lives.take_left_waiting(&key);
                session.as_ref().is_some_and(|session| self.kernel().records.take_deferred(session, name, bare_row)) || left_waiting
            })
            .cloned()
            .collect();
        MountPlan {
            unseeded: seeds
                .iter()
                .filter(|seed| !carried.contains(&seed.r#trait) || orphaned.contains(&seed.r#trait))
                .cloned()
                .collect(),
            restored_rows,
            owed: browser_seeds.iter().map(|t| t.r#trait.clone()).collect(),
        }
    }

    /// The page a mount request opens: the one its route resolves to, when this session's viewer may open it (a denied page
    /// mounts nothing). Every trait it binds enters with it, the ones no seed names too (EXEC-SEED-8).
    pub(super) fn page_of_mount(&self, request: &EventRequest) -> Option<super::page_circuit::PageCircuit> {
        request.route.as_deref().and_then(|route| self.page_circuit(None, Some(route)).ok()).filter(|circuit| circuit.page.is_some() && !matches!(circuit.access, super::page_circuit::PageAccessVerdict::Denied { .. }))
    }

    /// The seeding every server-role host runs before a request that is no mount (EXEC-DIST-11), in one place: the
    /// entity id the request names, else the row its listen names, with the carried states and rows seeded under it
    /// ([`Self::seed_leg`]). Answers that entity id. A carried row's id names the store row a frame reads, never the
    /// instance that steps (EXEC-DATA-3).
    pub fn seed_carried_request(&self, request: &EventRequest) -> Option<String> {
        let mounting = request
            .mount
            .as_ref()
            .is_some_and(|seeds| !seeds.is_empty());
        let entity_id = request.entity_id.clone().or_else(|| {
            let target = request.target_trait.as_deref()?;
            if mounting || request.delivery.is_some() || request.run_tick.is_some() {
                return None;
            }
            let payload = request.payload.as_ref().unwrap_or(&Value::Null);
            if self.program_request_delivery(target, &request.event, payload).is_some() {
                return None;
            }
            self.listen_row_of_request(target, &request.event, payload)
        });
        if let Some(seeds) = request.mount.as_ref().filter(|_| mounting && request.client_id.is_some()) {
            let entering = match self.page_of_mount(request) {
                Some(circuit) => circuit.traits,
                None => seeds.iter().map(|seed| seed.r#trait.clone()).collect(),
            };
            self.start_from_initial(&entering);
        }
        if (request.traits.is_some() || request.entity_by_trait.is_some()) && !mounting {
            let carried = request.traits.as_deref().unwrap_or_default();
            // A leg carries one entry per step a trait took; its target replays from the entry of the replayed event.
            let replayed = request.target_trait.as_deref().and_then(|target| {
                carried.iter().find(|c| {
                    c.r#trait == target && c.event.as_deref() == Some(request.event.as_str())
                })
            });
            let traits: Vec<TraitFrom> = match replayed {
                Some(entry) => carried
                    .iter()
                    .filter(|c| c.r#trait != entry.r#trait)
                    .cloned()
                    .chain(core::iter::once(entry.clone()))
                    .collect(),
                None => carried.to_vec(),
            };
            // A host that holds the circuit state takes none of a request's say on where a trait stands, but for a trait a
            // route page places in the browser, whose state is the browser's (EXEC-DIST-17).
            let holds_state = self.kernel().settings.stateful.load(std::sync::atomic::Ordering::SeqCst);
            let (own, traits): (Vec<TraitFrom>, Vec<TraitFrom>) =
                traits.into_iter().partition(|carried| holds_state && !self.kernel().browser_placed(&carried.r#trait));
            for carried in &own {
                tracing::debug!(target: "almadar:trace:access", trait_name = carried.r#trait.as_str(), event = %request.event, reason = "host-owned-trait", "carried state not applied");
            }
            // EXEC-DIST-11: beside the target's, a host that holds the state takes only rows a browser step can have written.
            let rows: Option<ValueMap> = request.entity_by_trait.as_ref().map(|rows| {
                rows.iter()
                    .filter(|(name, _)| {
                        !holds_state
                            || request.target_trait.as_deref() == Some(name.as_str())
                            || self.kernel().browser_placed(name.as_str())
                            || self.kernel().reads_shared_frame(name.as_str())
                    })
                    .map(|(name, row)| (name.clone(), row.clone()))
                    .collect()
            });
            self.seed_leg(&traits, rows.as_ref(), entity_id.as_deref());
        }
        entity_id
    }

    /// Seed a delegated server leg with the client's circuit state: each carried trait is held at its
    /// `from` state, and each carried row is folded into its trait's frame (`@entity`), so the leg replays
    /// from where the client was. JS twin: `evaluateOrbitalEvent`'s `manager.seedState` + frame fold.
    pub fn seed_leg(
        &self,
        traits: &[TraitFrom],
        entity_by_trait: Option<&ValueMap>,
        entity_id: Option<&str>,
    ) {
        let registered = self.program();
        let eid = entity_id.unwrap_or(RUNTIME_SINGLETON);
        for carried in traits {
            if !registered.trait_definitions
                .contains_key(&carried.r#trait)
            {
                continue;
            }
            // A row that is a process of its own is never written from one client's copy.
            if self.kernel().a_scheduled_row(&carried.r#trait, eid) {
                continue;
            }
            let now_ms = self.entry_ms();
            let _ = self.create_instance_then(&carried.r#trait, eid, now_ms, |state| state.transition_to(&carried.from, now_ms));
        }
        for (trait_name, row) in entity_by_trait.into_iter().flatten() {
            let entity_type = match registered.trait_definitions
                .get(trait_name.as_str())
            {
                Some(def) => def
                    .linked_entity
                    .clone()
                    .unwrap_or_else(|| trait_name.to_string()),
                None => continue,
            };
            if row.as_object().is_none_or(|o| o.is_empty()) {
                continue;
            }
            let written = self.kernel().client_written(trait_name, row);
            let fold = written.as_ref().unwrap_or(row);
            let id_of = |row: &Value| row.get_path("id").as_deref().and_then(Value::as_str).filter(|id| !id.is_empty()).map(str::to_string);
            let carried_id = id_of(fold);
            // A persisted `[shared]` entity's frame is its one working instance: a detail row's id never addresses it.
            // A `[runtime]` row has no store behind it, so the client's copy is the row and always folds.
            let persisted_shared = registered
                .entity_definitions
                .get(&entity_type)
                .is_some_and(|d| d.shared && d.persistence != Some(Persistence::Runtime));
            if persisted_shared && id_of(row).is_some() {
                continue;
            }
            if self.kernel().a_scheduled_row(trait_name, eid) {
                continue;
            }
            let slot = self.kernel().frame_slot(trait_name, &entity_type, eid);
            // On a host that holds the state, which row a frame reads is the host's unless a browser step writes `id`.
            if written.is_none() || carried_id.is_some() {
                self.set_carried_row(trait_name, slot.clone(), carried_id);
            }
            if fold.as_object().is_some_and(|fields| !fields.is_empty()) {
                self.write_trait_frame(trait_name, &entity_type, eid, &SharedEntity::from_value_ref(fold));
            }
            let shown = self.kernel().browser_held(trait_name, row);
            self.hold_client_copy(&slot, shown.as_ref().unwrap_or(row));
        }
    }

    /// The positions in `response.clientEffectsByTrait` of the host paints that do not continue from this client's
    /// state, read before the response folds: every paint of a trait whose report does not continue, and the paints of
    /// the steps the host ran before it reached the client's state. A paint names its step by `event` and `fromState`;
    /// one that names none belongs to the trait's first step.
    pub fn stale_host_paints(&self, response: &EventResponse) -> HashSet<usize> {
        let mut cursors: HashMap<&str, usize> = HashMap::new();
        let mut stale = HashSet::new();
        for (index, paint) in response.client_effects_by_trait.iter().flatten().enumerate() {
            let trait_name = paint.trait_name.as_str();
            if !self.kernel().committed_here(trait_name) {
                continue;
            }
            let now = self.with_held_state(trait_name, RUNTIME_SINGLETON, |s| s.current_state.clone());
            let Some(reached) = RuntimeKernel::host_reached(trait_name, now.as_deref(), response) else {
                tracing::debug!(target: "almadar:trace:delivery", trait_name, receiver = "browser", reason = "host-report-does-not-continue-client-state", "host paint dropped");
                stale.insert(index);
                continue;
            };
            let cursor = cursors.entry(trait_name).or_insert(0);
            if let (Some(event), Some(from)) = (paint.event.as_deref(), paint.from_state.as_deref()) {
                let step = response
                    .transitions
                    .iter()
                    .flatten()
                    .filter(|hop| hop.trait_name == trait_name)
                    .enumerate()
                    .skip(*cursor)
                    .find(|(_, hop)| hop.event.as_deref() == Some(event) && hop.from == from)
                    .map(|(at, _)| at);
                if let Some(at) = step {
                    *cursor = at;
                }
            }
            if *cursor < reached {
                tracing::debug!(target: "almadar:trace:delivery", trait_name, receiver = "browser", reason = "host-paint-predates-client-state", "host paint dropped");
                stale.insert(index);
            }
        }
        stale
    }
}

static OWNER_DECIDED_LEGS: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// A delivery a browser-run step emitted to a server-run trait that the browser did not step.
#[derive(Clone)]
struct UnheardDelivery {
    listener: crate::listener::ListenerInfo,
    event: String,
    payload: Value,
    source: BusEventSource,
}

/// The trait whose emit delivered the step `result` ran.
fn delivery_emitter(result: &ProcessEventResult) -> Option<String> {
    result
        .entry
        .as_ref()
        .and_then(|entry| DeliveryRecord::from_value(&entry.view.event))
        .and_then(|delivery| delivery.source.r#trait)
}

/// Whether the cascade from `chain[from]`, a `(trait, emitter)` step list in run order, reaches a step that `needs` the
/// server: the step itself, or one its emits reach later (EXEC-DIST-10). A client dispatch and a fold both ask it.
pub(super) fn chain_needs_server(
    chain: &[(&str, Option<&str>)],
    from: usize,
    needs: impl Fn(usize) -> bool,
) -> bool {
    let mut reached: HashSet<&str> = HashSet::from([chain[from].0]);
    (from..chain.len()).any(|j| {
        let (t, emitter) = chain[j];
        let joined = reached.contains(t) || emitter.is_some_and(|e| reached.contains(e));
        if joined {
            reached.insert(t);
        }
        joined && needs(j)
    })
}

/// A row the server sent as it is stored: the wire leaves the runtime singleton's id implicit, so an id-less row is
/// checked with the id the fold gives it.
fn keyed_row(row: &Value) -> std::borrow::Cow<'_, Value> {
    match row {
        Value::Object(fields) if !fields.contains_key("id") => {
            let mut fields = fields.clone();
            fields.insert(
                orbital_core_base::static_key!("id"),
                Value::string(wire_row_id(row)),
            );
            std::borrow::Cow::Owned(Value::Object(fields))
        }
        _ => std::borrow::Cow::Borrowed(row),
    }
}

/// The kernel id of a row the server sent: the wire spells the runtime singleton `singleton`, and a row with no id is it.
fn wire_row_id(row: &Value) -> String {
    match row
        .as_object()
        .and_then(|o| o.get("id"))
        .and_then(Value::as_str)
    {
        Some("singleton") | None => RUNTIME_SINGLETON.to_string(),
        Some(id) => id.to_string(),
    }
}

#[cfg(test)]
mod intake_twin_tests {
    use super::*;
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_base::json_value::from_json_value;
    use serde_json::json;

    fn kernel(environment: RuntimeEnvironment) -> Arc<RuntimeKernel> {
        let schema = from_json_value(&json!({
            "name": "App", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Main",
                "entity": { "name": "Ticket", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number" }] },
                "traits": [{ "name": "Board", "linkedEntity": "Ticket",
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }] } }]
            }]
        }))
        .unwrap();
        let kernel = RuntimeKernel::new(
            environment,
            Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
            crate::config::KernelConfig { environment, ..crate::support::config() },
        );
        kernel.register_schema(schema).unwrap();
        kernel
    }

    fn answering(n: Value) -> EventResponse {
        let mut response = EventResponse::from_process_results(&[], "Board", "INIT");
        let mut row = ValueMap::default();
        row.insert("id".into(), Value::string("t1"));
        row.insert("n".into(), n);
        response.data = Some(HashMap::from([("Ticket".to_string(), vec![Value::object(row)])]));
        response
    }

    #[test]
    fn a_row_the_declaration_refuses_is_a_misfit_for_the_client_fold_and_for_the_guest_alike() {
        let kernel = kernel(RuntimeEnvironment::Client);
        let refused = answering(Value::string("not a number"));
        assert!(kernel.response_rows_misfit(&refused).is_some());
        let folded = kernel.program_turn().apply_server_response(&refused, &HashSet::new());
        assert!(matches!(folded, Err(KernelError::InvalidResponse(_))), "{folded:?}");
    }

    fn posted_while_awaiting(payload: Value) -> ClientDispatch {
        let kernel = kernel(RuntimeEnvironment::Client);
        kernel.program_turn().mount_traits(["Board"]);
        kernel.program_turn().dispatch_with_server_leg("Main", "Board", None, "INIT", payload, Some("tab-1")).unwrap()
    }

    #[test]
    fn a_client_leg_whose_payload_is_not_a_record_refuses_to_drop_the_awaiting_traits() {
        let dispatch = posted_while_awaiting(Value::string("x"));
        assert!(!dispatch.response.success);
        assert_eq!(dispatch.response.error.as_deref(), Some("leg INIT: a payload that is not a record cannot carry the traits still awaiting INIT"));
        assert!(dispatch.server_legs.is_empty() && dispatch.stateful_leg.is_none() && dispatch.awaiting.is_empty());
    }

    #[test]
    fn control_a_client_leg_with_a_record_payload_carries_the_awaiting_traits() {
        let dispatch = posted_while_awaiting(Value::object(ValueMap::from_iter([("n".into(), Value::Number(1.0))])));
        let sidecar = dispatch.server_legs[0].payload.as_ref().and_then(|p| p.get("_awaitingInit")).cloned();
        assert_eq!(sidecar, Some(Value::Array(vec![Value::string("Board")].into())));
    }

    fn split_host() -> Arc<RuntimeKernel> {
        let machine = json!({ "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }] });
        let schema = from_json_value(&json!({
            "name": "Split", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Split",
                "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [
                    { "name": "Face", "linkedEntity": "Cell", "dispatch": "client", "stateMachine": machine.clone() },
                    { "name": "Back", "linkedEntity": "Cell", "stateMachine": machine }
                ],
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Face" }, { "ref": "Back" }] }]
            }]
        }))
        .unwrap();
        let environment = RuntimeEnvironment::Server;
        let kernel = RuntimeKernel::new(
            environment,
            Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
            crate::config::KernelConfig { environment, ..crate::support::config() },
        );
        kernel.register_schema(schema).unwrap();
        kernel
    }

    #[test]
    fn an_awaiting_trait_carries_the_predictions_of_the_arms_on_its_event_from_its_state() {
        let arm = |from: &str, slot: &str| {
            json!({ "from": from, "to": from, "event": "GO", "awaitRender": [{ "trait": "Face", "slot": slot, "skeleton": { "shape": { "variant": "header" } } }] })
        };
        let schema = from_json_value(&json!({
            "name": "Arms", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Arms",
                "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Face", "linkedEntity": "Cell", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "done" }],
                    "transitions": [arm("idle", "main"), arm("idle", "sidebar"), arm("done", "header")]
                } }],
                "pages": []
            }]
        }))
        .unwrap();
        let environment = RuntimeEnvironment::Client;
        let kernel = RuntimeKernel::new(
            environment,
            Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
            crate::config::KernelConfig { environment, ..crate::support::config() },
        );
        kernel.register_schema(schema).unwrap();
        let slots = |from: &str| kernel.awaiting_trait("Face", "GO", from.to_string()).renders.into_iter().map(|r| r.slot).collect::<Vec<_>>();
        assert_eq!(slots("idle"), ["main", "sidebar"]);
        assert_eq!(slots("done"), ["header"]);
    }

    #[test]
    fn a_host_leaves_a_browser_run_mount_seed_to_the_browser() {
        assert_eq!(split_host().mount_seeds_left_to_browser(&HashSet::new()), HashSet::from(["Face".to_string()]));
    }

    #[test]
    fn control_a_browser_run_seed_that_owes_the_host_is_run_here() {
        assert!(split_host().mount_seeds_left_to_browser(&HashSet::from(["Face".to_string()])).is_empty());
    }

    #[test]
    fn control_a_row_the_declaration_admits_is_no_misfit() {
        let kernel = kernel(RuntimeEnvironment::Client);
        let admitted = answering(Value::Number(3.0));
        assert!(kernel.response_rows_misfit(&admitted).is_none());
        assert!(kernel.program_turn().apply_server_response(&admitted, &HashSet::new()).is_ok());
    }
}
