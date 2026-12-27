//! EXEC-CONC-7's host for a guest session: when the opener's host offers one, `program/open` runs the guest under a
//! host of its own, the same host the opener runs under, over a fresh kernel. Its self `program/dispatch`, its keyed
//! asks and its route mounts (EXEC-SEED-7) are then answered as they are for any served program, under the grants the
//! opener passed. Without one, a guest runs in the opener's kernel with no host ports.

#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::resumable::DispatchOutcomes;
use super::RuntimeKernel;
use crate::effects::response::MountSeed;
use crate::tick_clock::{DueTicks, TickRef};
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::sync::Mutex;
use orbital_core_base::value::Value;
use std::sync::Arc;

/// How a guest reaches the world outside it: `Live` with the opener's credentials and its declared store drivers,
/// `Mock` with no credentials and every row in the guest's own store (`program/open { integrations }`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum GuestIntegrations {
    #[default]
    Live,
    Mock,
}

/// Opens a host for each guest program.
pub trait GuestHosting: Send + Sync {
    /// A host whose credential source is the opener's under `Live` and holds none under `Mock`. `cwd`, when given, is the
    /// directory the guest's `cwd` anchor names instead of the opener's (`program/open { cwd }`). Each `env` entry is what
    /// this guest reads for that variable, `None` being unset (`program/open { env }`). With `program`, the guest's
    /// `program/*` and `behavior/*` operators are answered by the opener's program port (`program/open { program }`).
    fn open(&self, integrations: GuestIntegrations, cwd: Option<&str>, env: &[(String, Option<String>)], program: bool) -> Arc<dyn GuestHost>;

    /// The resolved program at `path` and the lazy programs it carries, by the file each lazy page names: how
    /// `program/open { path }` reads its program on the host's worker instead of taking it as a value (EXEC-CONC-7).
    fn read_program(&self, path: &str) -> Result<(OrbitalSchema, std::collections::HashMap<String, OrbitalSchema>), crate::effects::executor::SubstrateFailure> {
        Err(crate::agent_ports::guest_failure(
            orbital_core_base::os::OsErrorKind::Unsupported,
            format!("program/open: this host cannot read the program at {path}"),
        ))
    }

    /// One `uses lazy` program of the installed `behavior`, resolved, by the file its lazy page names: how a guest opened
    /// from a program value naming `lazySource: { behavior }` loads a lazy page when it first needs it (EXEC-LOAD-2).
    fn lazy_program(&self, behavior: &str, file: &str, split_pages: bool) -> Result<OrbitalSchema, crate::effects::executor::SubstrateFailure> {
        let _ = (file, split_pages);
        Err(crate::agent_ports::guest_failure(
            orbital_core_base::os::OsErrorKind::Unsupported,
            format!("program/open: this host resolves no installed behavior, so the lazy pages of `{behavior}` cannot load"),
        ))
    }
}

/// Where one `kernel/step` or a `kernel/submit` commit of a hosted guest begins. It travels with the step into the guest's own
/// message, which sets it up and, on a dry step, puts back what the guest held when the step's run ends.
pub struct IsolatedFrame {
    pub(crate) from: String,
    pub(crate) entity: Option<Value>,
    pub(crate) keep: bool,
    /// A mount's lifecycle seed: the trait enters from its initial state first (EXEC-SEED-8).
    pub(crate) enter: bool,
    /// The row the step began from, for the asker to read back.
    pub(crate) before: Arc<Mutex<Option<Value>>>,
    /// The checks made before a hosted step's run, judged by the turn that runs it.
    pub(crate) admit: Option<Admission>,
}

pub(crate) type Admission = Box<dyn for<'k> FnOnce(&crate::kernel::Turn<'k>) -> Option<Admitted> + Send>;

/// A hosted step that passed its checks; `None` in its place answered without a run.
pub(crate) struct Admitted {
    pub(crate) row: Option<String>,
    pub(crate) payload: Value,
    pub(crate) frame: IsolatedFrame,
    pub(crate) end: StepEnd,
    /// Where the id `end` is kept under is left, for the asker to drop it if the run never concludes.
    pub(crate) registered: Arc<Mutex<Option<u64>>>,
}

/// The tail of an admitted hosted step's run, run by the turn that ends it.
pub(crate) type StepEnd = Box<dyn FnOnce(&crate::kernel::Turn<'_>, Result<DispatchOutcomes, String>) + Send>;

/// What [`GuestHost::mount_later`] is asked.
pub struct GuestMount<'a> {
    pub route: Option<&'a str>,
    pub crumb: Option<&'a str>,
    pub seeds: &'a [MountSeed],
    pub payload: Value,
    pub viewer: Option<&'a super::HostViewer>,
    /// The opener's operation, which the mount's posting turn enters.
    pub op: Option<super::OpId>,
}

/// Where a hosted guest's mount is answered.
pub type MountDone = Box<dyn FnOnce(Result<DispatchOutcomes, String>) + Send + 'static>;

/// Where a split guest's server leg ([`GuestHost::request_later`]) or an inbound delivery ([`GuestHost::inbound_later`])
/// is answered.
pub type GuestLegDone = Box<dyn FnOnce(Result<Value, crate::effects::executor::SubstrateFailure>) + Send + 'static>;

/// Where a hosted guest's single step is answered ([`GuestHost::step_later`]).
pub type StepDone = Box<dyn FnOnce(Result<DispatchOutcomes, String>) + Send + 'static>;

/// Where a hosted guest's dispatch is answered ([`GuestHost::dispatch_later`]).
pub type DispatchDone = Box<dyn FnOnce(Result<DispatchOutcomes, String>) + Send + 'static>;

/// Where a leg's settled completions are answered ([`GuestHost::settle_leg_later`]).
pub type SettleDone = Box<dyn FnOnce(Result<Value, String>) + Send + 'static>;

/// What [`GuestHost::dispatch_later`] is asked.
pub struct GuestDispatch<'a> {
    pub trait_name: &'a str,
    pub row: Option<&'a str>,
    pub event: &'a str,
    pub payload: Value,
    pub viewer: Option<&'a super::HostViewer>,
    pub cost: bool,
    /// The asking step holds program authority (EXEC-BOUND-7).
    pub program: bool,
    /// The opener's operation, which the host's posting turn enters ([`super::Turn::enter_op`]).
    pub op: Option<super::OpId>,
    pub done: DispatchDone,
}

/// `start` as a program step when its dispatch holds program authority.
pub fn under_authority(start: super::viewer_dispatch::DispatchStart, program: bool) -> super::viewer_dispatch::DispatchStart {
    if !program {
        return start;
    }
    start.around(|turn, run| {
        let _program_step = turn.enter_program_step(true);
        run(turn)
    })
}

/// What [`GuestHost::step_later`] is asked.
pub struct GuestStepLater<'a> {
    pub trait_name: &'a str,
    pub row: Option<&'a str>,
    pub event: &'a str,
    pub payload: Value,
    pub tick: Option<&'a str>,
    pub leg: Option<&'a str>,
    pub held: Option<&'a str>,
    pub frame: Option<IsolatedFrame>,
    /// Who the kernel fixed this step to run as; a host passes it through, inside [`Self::into_start`].
    pub asker: StepAsker,
    /// The asking step's operation, which the step's run enters.
    pub op: Option<super::OpId>,
    pub done: StepDone,
}

/// Who a hosted guest's single step runs as, named where the asker is known (EXEC-FIELD-3).
pub enum StepAsker {
    /// The guest program started the step itself.
    Program,
    /// A visitor's step, signed in or not.
    Viewer(super::HostViewer),
    /// The open leg's, fixed when it began; the host posts the step in that leg.
    Leg,
    /// A step of an asking step that holds program authority, as the viewer it names when there is one.
    Authority(Option<super::HostViewer>),
}

impl GuestStepLater<'_> {
    /// The start a host posts for this step, and where its answer goes.
    pub fn into_start(self) -> (super::viewer_dispatch::DispatchStart, StepDone) {
        let GuestStepLater { trait_name, row, event, payload, tick, frame, asker, op, done, .. } = self;
        let mut start = super::viewer_dispatch::isolated_step_start(trait_name.to_string(), row.map(str::to_string), event.to_string(), payload, tick.map(str::to_string), frame);
        if let Some(op) = op {
            start = start.around(move |turn, run| {
                let _op = turn.enter_op(op);
                run(turn)
            });
        }
        match asker {
            StepAsker::Viewer(viewer) => {
                start = start.around(move |turn, run| {
                    let _as_viewer = turn.enter_host_viewer(&viewer);
                    run(turn)
                });
            }
            StepAsker::Program | StepAsker::Leg => {}
            StepAsker::Authority(viewer) => {
                start = start.around(move |turn, run| {
                    let _as_viewer = viewer.as_ref().map(|viewer| turn.enter_host_viewer(viewer));
                    let _program_step = turn.enter_program_step(true);
                    run(turn)
                });
            }
        }
        (start, done)
    }
}

/// One guest's host over its own kernel. A method answered through `done` never waits where it is called.
pub trait GuestHost: Send + Sync {
    fn kernel(&self) -> Arc<RuntimeKernel>;
    /// The value of the environment variable `name` on the host that runs this guest, if it is set.
    fn environment_of(&self, name: &str) -> Option<String>;
    /// The value of the credential `name` as this guest's host resolves it, if it holds one.
    fn credential_of(&self, name: &str) -> Result<Option<String>, String>;
    /// The `denied` answers the host delivered for this guest's deferred work: message and count.
    fn deferred_denials(&self) -> Vec<(String, u64)>;
    fn register(&self, schema: OrbitalSchema) -> Result<(), String>;
    /// The route mount of `route` (`$MOUNT` first, its deferred work settled), then `seeds`, answered through `done` once
    /// the mount lands (G-ORBITAL-CORE-366). Both dispatches step as `viewer` when the mount was asked by one, as work of
    /// the opener's operation `op`.
    fn mount_later(&self, ask: GuestMount<'_>, done: MountDone);
    /// `event` to `trait_name` on the keyed row `row` names (`None`: its default row), answered through `done` once it
    /// lands. With `viewer`, the run steps as the host's viewer that made the dispatch ([`super::Turn::enter_host_viewer`]);
    /// its binding lives in that run only.
    fn dispatch_later(&self, ask: GuestDispatch<'_>);
    /// A split guest's server leg: `payload` with the request `options` a viewer kernel posts, answered as this host
    /// answers a served program's events request (the `EventResponse` wire for `wire: true`), once its dispatch lands
    /// (EXEC-CONC-3). `op` is the opener's operation, here and for the other legs.
    fn request_later(&self, payload: &Value, options: &orbital_core_base::value::ValueMap, op: Option<super::OpId>, done: GuestLegDone);
    /// One inbound delivery `{ inbound, body, headers }` to this guest, answered as this host answers its own
    /// `/api/hooks/<name>`: the handler's `{ status, body }` (EXEC-INBOUND-1).
    fn inbound_later(&self, ask: &orbital_core_base::value::ValueMap, op: Option<super::OpId>, done: GuestLegDone);
    /// One step of `trait_name` on `row` and no cascade (`event` with `payload`, or the tick `tick`), run by this host
    /// with its I/O answered as this host answers a dispatch's, under the guest's grants: what `kernel/step` hands a
    /// hosted guest's step to (EXEC-METAL-7). A host that runs no single step answers a refusal. Answered through `done`
    /// once the step's message lands (G-ORBITAL-CORE-366).
    ///
    /// With `leg` (a leg `begin_leg_later` opened), the step runs in that leg's session and commits: its outcome joins the
    /// leg's, for `finish_leg` to answer. With `held` too, it runs as that held completion of the leg (its tab), which
    /// [`Self::settle_leg_later`] handed out; without, as the leg's own request or completion (P-058 step 11 W9).
    ///
    /// A host posts what [`GuestStepLater::into_start`] builds: the step, its `frame` and who it runs as.
    fn step_later(&self, ask: GuestStepLater<'_>);
    /// A split guest's server leg up to its dispatch, for a `.lolo` kernel to run the dispatch (`program/dispatch
    /// { lolo: "begin" }`): answered `{ answered }` when the request is answered before any dispatch, else
    /// `{ leg, run, states }`, the leg left open in its session. A request that mounts into a session with an end pending
    /// is admitted once that end has run.
    fn begin_leg_later(&self, payload: &Value, options: &orbital_core_base::value::ValueMap, op: Option<super::OpId>, done: GuestLegDone);
    /// A plain guest dispatch of `event` to each of `targets` (`program/dispatch ADDRESS payload { guest, lolo:
    /// "begin", plain: true }`) opened as a leg for a `.lolo` kernel to run: `{ leg, run, states }`, the run being
    /// `{ kind: "discover", traits, event, payload, entityId }`, each target its own seed in the guest's program session.
    /// The leg's steps run as work of the opener's operation `op`.
    fn begin_plain(&self, targets: &[String], event: &str, payload: Value, row: &str, op: Option<super::OpId>) -> Result<Value, crate::effects::executor::SubstrateFailure> {
        let _ = (targets, event, payload, row, op);
        Err(crate::agent_ports::guest_failure(orbital_core_base::os::OsErrorKind::Unsupported, "program/dispatch: this guest's host opens no .lolo leg"))
    }
    /// A plain leg's outcomes, its targets and its event, for the guest's answer; the leg closes.
    fn finish_plain(&self, leg: &str) -> Result<(DispatchOutcomes, Vec<String>, String), String> {
        let _ = leg;
        Err("this guest's host opens no .lolo leg".to_string())
    }
    /// Run `run` in the open leg's session and locale. `run` only posts a step; it never waits on one.
    fn in_leg(&self, leg: &str, run: Box<dyn FnOnce() -> Result<(), String> + '_>) -> Result<(), String> {
        let _ = (leg, run);
        Err("this guest's host opens no .lolo leg".to_string())
    }
    /// Run `step` inside the open leg as the held completion `run` that [`Self::settle_leg_later`] handed it: in that
    /// completion's session and asker.
    fn in_leg_run(&self, leg: &str, run: &str, step: Box<dyn FnOnce() -> Result<(), String> + '_>) -> Result<(), String> {
        let _ = (leg, run, step);
        Err("this guest's host opens no .lolo leg".to_string())
    }
    /// The open leg's `$MOUNT` work settled (EXEC-SEED-7, `program/dispatch { lolo: "settle", leg }`): once every ask the
    /// leg's steps deferred has completed and is held, hand those completions to the leg and answer `done` with
    /// `{ runs: [{ run, trait, event, payload, entityId }] }` for its kernel to step with [`Self::in_leg_run`]; `runs`
    /// is empty once nothing the leg asked is still out.
    fn settle_leg_later(&self, leg: &str, done: SettleDone);
    /// The open leg's answer from the outcomes its steps made, as the host answers a leg it ran itself
    /// (`program/dispatch { lolo: "finish", leg }`); the leg closes.
    fn finish_leg(&self, leg: &str) -> Result<Value, crate::effects::executor::SubstrateFailure> {
        let _ = leg;
        Err(crate::agent_ports::guest_failure(orbital_core_base::os::OsErrorKind::Unsupported, "program/dispatch: this guest's host opens no .lolo leg"))
    }
    /// Close an open leg its `.lolo` kernel failed (`program/dispatch { lolo: "abandon", leg, error }`), as the host
    /// ends a run of its own that failed: a tick is logged and due again, a held completion fails with `error`.
    fn abandon_leg(&self, leg: &str, error: &str) -> Result<(), String> {
        let _ = (leg, error);
        Err("this guest's host opens no .lolo leg".to_string())
    }
    /// Keep what this guest's completions move from now on, for its opener's [`Self::tick_pass`]. The kernel asks for it
    /// only when an opener can read the passes: a record nobody reads grows without end (EXEC-CONC-16).
    fn report_completions(&self) {}
    /// One viewer pass of the guest: what its host's deferred completions moved since the last pass. The due ticks run
    /// in the guest kernel ([`Self::due`]); the kernel adds what they moved while this viewer watched.
    fn tick_pass(&self) -> Result<DispatchOutcomes, String>;
    /// The guest kernel's own clock found `due` (trait, tick) ticks due: each goes to the guest kernel's mailbox as a
    /// message of its own (P-058 L4), and what it moves goes to the guest's own streams, or to its outbox when its opener
    /// paints it. The kernel holds instead the ticks a `.lolo` kernel runs ([`RuntimeKernel::send_due_tick`]).
    fn due(&self, due: DueTicks) {
        let kernel = self.kernel();
        for TickRef { trait_name, tick } in due {
            kernel.send_due_tick(trait_name.as_str(), tick.as_str());
        }
    }
    /// The dispatches this guest's host ran on its own for a viewer since the last call (a completion that ran in a
    /// viewer's session), as its live stream holds them, unjudged: the guest kernel cuts each to the split guest's viewer
    /// before it leaves (EXEC-DIST-8). `None` in an item's place: the reader fell behind.
    fn take_host_dispatches(&self) -> Vec<Option<crate::effects::LiveBroadcastItem>> {
        Vec::new()
    }
    /// Hold this guest's completions from now on for a `.lolo` kernel to run (`program/open { kernel: "lolo" }`)
    /// instead of running them; a host that cannot refuses.
    fn drive_by_lolo(&self) -> Result<(), String> {
        Err("this guest's host cannot hand its completions to a .lolo kernel".to_string())
    }
    /// Every held run no leg has begun yet, ticks first, each in the order it was held: a completion `{ run, trait,
    /// event, payload, entityId, failure, key }` or a tick `{ run, kind: "tick", trait, tick }`. `run` is the handle
    /// `program/dispatch { lolo: "begin", run }` opens a leg for; a run is offered on every pass until it is begun, so a
    /// pass its opener refused loses nothing.
    fn take_parked_runs(&self) -> Vec<Value> {
        Vec::new()
    }
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    /// This guest host's live stream for the viewer `options.clientId`, as its served program's `/api/events` carries
    /// it: what `program/live { clientId, guest }` follows (EXEC-CONC-7). A host with no stream of its own answers none.
    fn live_source(&self, options: &orbital_core_base::value::ValueMap) -> Option<crate::native_host::SubstrateSource> {
        let _ = options;
        None
    }
}

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
impl crate::kernel::Turn<'_> {
    /// The live stream of the hosted guest `handle` for the viewer `options.clientId` (`program/live { clientId, guest }`):
    /// refused unless this turn's session opened the guest (EXEC-CONC-7), `None` when its host keeps no stream.
    pub fn guest_live_source(&self, handle: &str, options: &orbital_core_base::value::ValueMap) -> Result<Option<crate::native_host::SubstrateSource>, String> {
        let session = self.guest(&Value::string(handle.to_string()), "program/live").map_err(|refused| refused.error)?;
        Ok(session.host.and_then(|host| host.live_source(options)))
    }
}

impl RuntimeKernel {
    /// Host the guests this kernel opens with `hosting` from now on.
    pub fn set_guest_hosting(&self, hosting: Arc<dyn GuestHosting>) {
        self.settings.guest_hosting.set(Some(hosting));
    }

    pub(super) fn guest_hosting(&self) -> Option<Arc<dyn GuestHosting>> {
        self.settings.guest_hosting.get()
    }

    /// Run `settle` after each guest open and close: the open builds the program in transient forms and the close drops a
    /// whole kernel, and a host whose allocator keeps freed pages gives them back here.
    pub fn set_memory_settler(&self, settle: Arc<dyn Fn() + Send + Sync>) {
        self.settings.memory_settler.set(Some(settle));
    }

    /// Settle memory (the settler of [`Self::set_memory_settler`]) after every step whose event payload held at least
    /// `bytes`: a step over a file-sized payload leaves large transient frees the allocator would keep mapped. 0 turns it off.
    pub fn set_memory_settle_threshold(&self, bytes: u64) {
        self.settings.memory_settle_threshold.store(bytes, std::sync::atomic::Ordering::Relaxed);
    }

    /// The bytes of value data `payload` holds, counted no further than the declared threshold; 0 when none is declared.
    pub(super) fn payload_weight(&self, payload: &Value) -> u64 {
        let threshold = self.settings.memory_settle_threshold.load(std::sync::atomic::Ordering::Relaxed);
        if threshold == 0 {
            return 0;
        }
        let mut held = orbital_core_base::held::HeldBytes::up_to(threshold);
        held.value(payload);
        held.bytes()
    }

    /// The bytes of value data the step's own effect results held (what its `set`s, emits and answered asks produced and
    /// it then dropped), counted no further than the declared threshold; 0 when none is declared.
    pub(super) fn results_weight(&self, result: Option<&crate::process_result::ProcessEventResult>) -> u64 {
        let threshold = self.settings.memory_settle_threshold.load(std::sync::atomic::Ordering::Relaxed);
        if threshold == 0 {
            return 0;
        }
        let mut held = orbital_core_base::held::HeldBytes::up_to(threshold);
        for effect_result in result.into_iter().flat_map(|r| r.effect_results.iter()) {
            if let Some(returned) = effect_result.return_value.as_ref() {
                held.value(returned);
            }
            if let orbital_core_base::effect_types::Effect::Set { value, .. } = &effect_result.effect {
                held.value(value);
            }
        }
        held.bytes()
    }

    /// Settle memory when a step's payload weighed at least the declared threshold.
    pub(super) fn settle_after_heavy_step(&self, weight: u64) {
        let threshold = self.settings.memory_settle_threshold.load(std::sync::atomic::Ordering::Relaxed);
        if threshold > 0 && weight >= threshold {
            self.settle_memory();
        }
    }

    pub(super) fn settle_memory(&self) {
        let settle = self.settings.memory_settler.get();
        if let Some(settle) = settle {
            settle();
        }
    }
}
