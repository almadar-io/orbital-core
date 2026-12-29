//! The live stream's items and frames (EXEC-QUEUE-10, EXEC-DIST-9): which items a response makes, and how a client's
//! items are numbered and replayed after a reopen. A host holds the socket and sends what this hands it.

use orbital_core_base::bus_event::BusEventSource;
use super::drawing::Painted;
use super::hop::{DeclaredByRef, DeclaredKind, HopFacts, HopKind, HopOutcome, HopProcess, HopReason};
use super::process::ProcessId;
use super::request::RequestCaller;
use super::row_gate::RowsCut;
use super::*;
use crate::effects::{EventResponse, LiveBroadcastItem};
use orbital_core_base::client_effect::ClientEffect;
use orbital_core_base::collections::IndexMap;
use orbital_core_base::value_serialize::ValueSerializeError;
use std::collections::VecDeque;

/// Why a connection is not given an item, and the kind of construct that says so.
type Held = (HopReason, DeclaredKind);

/// Frames a connection was already sent that stay for a reopen naming an earlier one: what a dying socket swallowed.
pub const SENT_KEPT: u64 = 256;

/// The rows the run behind a direct answer fixed (EXEC-FIELD-3), when its step had a viewer, and the run's operation. The kernel's own record, never on the wire, which names each by reference ([`RuntimeKernel::run_ref`]).
#[derive(Clone, Default)]
pub struct RunViewer(Option<Arc<super::identity_session::RunIdentity>>, Option<Box<super::OpId>>);

impl std::fmt::Debug for RunViewer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// Not part of what an answer says: two answers that differ only in it are equal.
impl PartialEq for RunViewer {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl RunViewer {
    pub(crate) fn of(identity: Option<Arc<super::identity_session::RunIdentity>>) -> Self {
        RunViewer(identity, None)
    }

    pub(crate) fn is_none(&self) -> bool {
        self.0.is_none()
    }

    /// The run's operation: held only while hops are read, so an untraced answer carries none and allocates nothing.
    pub(crate) fn op(&self) -> Option<super::OpId> {
        self.1.as_deref().copied()
    }
}

impl super::Turn<'_> {
    /// Who the step this turn runs answers as: none for the program's own step, which no session asked for.
    pub(crate) fn run_viewer(&self) -> RunViewer {
        RunViewer(self.step_viewer().and_then(|_| self.run_identity()), self.thread_op().map(Box::new))
    }
}

/// The completion a host ran for a deferred call: which trait stepped, on what, for the tab that asked.
pub struct HostRan<'a> {
    pub orbital: Option<String>,
    pub trait_name: &'a str,
    pub event: &'a str,
    pub payload: &'a Value,
    pub entity_id: Option<&'a str>,
}

impl RuntimeKernel {
    /// The live items a request's `response` makes for the connection `client_id`, whose session stepped it: its
    /// persisted rows, each for every other connection, and nothing else: the rest answers whoever asked (EXEC-DIST-8). Stamps (and so redacts) the emits itself: a caller's response need not be stamped.
    pub fn live_items_of(&self, response: &EventResponse, client_id: Option<&str>) -> Vec<LiveBroadcastItem> {
        self.live_items_stepped_in(response, client_id, client_id)
    }

    /// [`Self::live_items_of`] for a step `session` made that the connection `client_id` did not ask for: the session's
    /// own emits, which no answer carries to it, go to its connection alone.
    pub(crate) fn live_items_stepped_in(&self, response: &EventResponse, client_id: Option<&str>, session: Option<&str>) -> Vec<LiveBroadcastItem> {
        let mut stamped = EventResponse { emitted_events: response.emitted_events.clone(), ..EventResponse::default() };
        self.stamp_emitted_sources(&mut stamped);
        let mut items = LiveBroadcastItem::persisted(&stamped, client_id);
        let emits = unpersisted(self.server_run_emits(&stamped));
        let (own, peers) = if session.is_some() || a_viewers_step(response) { (emits, Vec::new()) } else { (Vec::new(), emits) };
        let peers: Vec<_> = peers.into_iter().filter(|emitted| self.route_row_emit(emitted).is_none()).collect();
        items.extend(LiveBroadcastItem::program_wide(peers, client_id));
        if let Some(session) = session.filter(|session| client_id != Some(*session)) {
            let to_its_own = LiveBroadcastItem::program_wide(own, None).into_iter();
            items.extend(to_its_own.map(|item| LiveBroadcastItem { target: crate::effects::LiveTarget::Origin, origin_client_id: Some(session.to_string()), ..item }));
        }
        let op = self.op_name(response.ran_as.op());
        items.iter_mut().for_each(|item| item.op = op.clone());
        items
    }

    /// The name an item carries for its run's operation: the operation itself as text ([`op_of_name`] reads it back), so
    /// it survives a host handing the item back as JSON however much later.
    fn op_name(&self, op: Option<super::OpId>) -> Option<String> {
        let op = op.filter(|_| self.hop_feed().on())?;
        let untraced = if op.is_untraced() { UNTRACED_OP } else { "" };
        Some(format!("{OP_NAME}{}.{}{untraced}", op.kernel(), op.number()))
    }

    /// [`Self::live_items_of`] across the JSON boundary: `EventResponse` in, `LiveBroadcastItem[]` out.
    pub fn live_items_json(&self, response_json: &str, client_id: Option<&str>) -> Result<String, String> {
        let response: EventResponse = orbital_core_base::json_value::parse_deep_json(response_json, "response_json")?;
        serde_json::to_string(&self.live_items_of(&response, client_id)).map_err(|e| e.to_string())
    }

    /// `item` as a `program/live` stream value, stamped by the dispatch clock ([`LiveBroadcastItem::stream_value`]).
    pub fn live_stream_value(&self, item: &LiveBroadcastItem) -> Value {
        item.stream_value(self.clock_now())
    }

    /// The stream value that tells a client that fell behind to reseed (`{ type: resync }`), stamped by the dispatch clock.
    pub fn live_resync_value(&self) -> Value {
        resync_stream_value(self.clock_now())
    }

    /// [`Self::live_items_of`] for a deferred completion: the asking tab also hears the program-wide emits (a session
    /// trait's reach it in the dispatch), and gets the completion as a dispatch it folds when a browser runs a trait it
    /// stepped ([`Self::completion_push`]).
    pub fn live_items_of_completion(&self, ran: &HostRan<'_>, mut response: EventResponse, client_id: Option<&str>) -> Vec<LiveBroadcastItem> {
        self.stamp_emitted_sources(&mut response);
        self.refer_run(&mut response);
        let mut items = LiveBroadcastItem::persisted(&response, client_id);
        let emits = self.server_run_emits(&response);
        let mut boot = emits.clone();
        boot.retain(|emitted| emitted.source.as_ref().and_then(|source| source.r#trait.as_deref()).is_some_and(|emitter| self.program_wide(emitter)));
        // A completion someone asked for answers them alone; one nobody asked for is for every page that listens.
        if client_id.is_none() && !a_viewers_step(&response) {
            let mut peers = unpersisted(emits);
            peers.retain(|emitted| self.route_row_emit(emitted).is_none());
            items.extend(LiveBroadcastItem::program_wide(peers, None));
        }
        let asked = LiveBroadcastItem::program_wide_completion(boot, client_id);
        items.extend(asked.into_iter().filter(|item| item.target == crate::effects::LiveTarget::Origin));
        let op = self.op_name(response.ran_as.op());
        items.iter_mut().for_each(|item| {
            item.ran_as_ref = response.ran_as_ref.as_deref().map(str::to_string);
            item.op = op.clone();
        });
        items.extend(self.host_dispatch_item(ran, response, client_id));
        items
    }

    /// Everything a finished deferred call sends, from the outcomes the kernel produced: the response stamped and
    /// sealed for `client_id`, then [`Self::live_items_of_completion`], in send order.
    pub fn completion_publish(&self, ran: &HostRan<'_>, outcomes: &[(String, ProcessEventResult)], client_id: Option<&str>) -> Vec<LiveBroadcastItem> {
        let mut response = EventResponse::from_process_results(outcomes, ran.trait_name, ran.event);
        self.stamp_emitted_sources(&mut response);
        self.host_turn(client_id).seal_pushed(ran.trait_name, &mut response, outcomes, client_id);
        self.live_items_of_completion(ran, response, client_id)
    }

    /// Tell the sessions with a fired route row open what a step no session asked for changed (EXEC-DIST-9): each is sent
    /// the change, and judges, seals and publishes it in its own turn ([`crate::kernel::Turn::watched_items`]).
    pub(crate) fn send_to_watchers(&self, ran: &HostRan<'_>, outcomes: &[(String, ProcessEventResult)]) {
        let fired: Vec<&(String, ProcessEventResult)> = outcomes.iter().filter(|(trait_name, result)| result.executed && self.a_shown_row(trait_name, &result.entity_id)).collect();
        let viewers: std::collections::BTreeSet<Arc<str>> = fired.iter().flat_map(|(trait_name, result)| self.watchers_of(trait_name, &result.entity_id)).collect();
        if viewers.is_empty() {
            return;
        }
        if self.owner_runner.read().is_none() {
            return;
        }
        // A host that drives its one lane itself has the mail run, or is told of it, as this call leaves.
        let _door = self.host_drain();
        let stepping = self.host_turn(None);
        let news = Arc::new(RowNews { event: ran.event.to_string(), payload: ran.payload.clone(), steps: fired.into_iter().map(|step| stepping.watched_step(step)).collect() });
        stepping.push_row_news(viewers, news);
    }

    /// The route row that emitted `emitted`: its trait and key. None for any other emit.
    fn route_row_emit<'e>(&self, emitted: &'e orbital_core_base::bus_event::EmittedEvent) -> Option<(&'e str, &'e str)> {
        let source = emitted.source.as_ref()?;
        let (trait_name, row) = (source.r#trait.as_deref()?, source.instance_key.as_deref()?);
        self.a_shown_row(trait_name, row).then_some((trait_name, row))
    }

    /// One live message of a running `call-service` (its site's `emit.onMessage`): `event` stamped as the calling trait
    /// `trait_name`, for the tab that asked only. `ran_as_ref` is the call site's, as the ask carried it.
    pub fn live_message_item(&self, trait_name: &str, event: &str, payload: Value, client_id: Option<&str>, ran_as_ref: Option<&str>) -> LiveBroadcastItem {
        let mut source = self.emit_source(trait_name);
        source.event_id = self.emit_event_id(trait_name, event);
        source.origin_client_id = client_id.map(str::to_string);
        LiveBroadcastItem { source, ran_as_ref: ran_as_ref.map(str::to_string), ..LiveBroadcastItem::call_message(event.to_string(), payload, trait_name.to_string(), client_id.map(str::to_string)) }
    }

    /// Names a response's run for the wire; one read back from JSON keeps the name it carries.
    fn refer_run(&self, response: &mut EventResponse) {
        if let Some(named) = self.run_ref(&response.ran_as) {
            response.ran_as_ref = Some(named.into());
        }
    }

    /// [`Self::live_message_item`] across the JSON boundary: the payload JSON in, the `LiveBroadcastItem` JSON out.
    pub fn live_message_item_json(&self, trait_name: &str, event: &str, payload_json: &str, client_id: Option<&str>, ran_as_ref: Option<&str>) -> Result<String, String> {
        let payload: Value = orbital_core_base::json_value::parse_deep_json(payload_json, "payload_json")?;
        serde_json::to_string(&self.live_message_item(trait_name, event, payload, client_id, ran_as_ref)).map_err(|e| e.to_string())
    }

    /// The dispatch a completion sends the tab that asked: with no asking tab, a trait of no orbital, or a completion
    /// that stepped nothing a browser runs, none.
    pub fn host_dispatch_item(&self, ran: &HostRan<'_>, mut response: EventResponse, client_id: Option<&str>) -> Option<LiveBroadcastItem> {
        self.stamp_emitted_sources(&mut response);
        self.refer_run(&mut response);
        let orbital = ran.orbital.clone().or_else(|| self.orbital_of_trait(ran.trait_name)).or_else(|| {
            tracing::debug!(target: "almadar:trace:delivery", trait_name = ran.trait_name, event = ran.event, receiver = "asking-tab", reason = HopReason::TraitHasNoOrbital.as_str(),"completion dispatch dropped");
            None
        })?;
        let client_id = client_id.or_else(|| {
            tracing::trace!(target: "almadar:trace:delivery", trait_name = ran.trait_name, event = ran.event, receiver = "none", reason = HopReason::NoAskingTab.as_str(),"completion dispatch dropped");
            None
        })?;
        let op = response.ran_as.op();
        let response = self.completion_push(ran.trait_name, response)?;
        let mut response = self.client_view(response);
        self.drop_unmounted(&mut response, client_id);
        let payload = self.browser_completion_payload(ran.trait_name, ran.payload);
        let item = LiveBroadcastItem::dispatched(orbital, ran.trait_name, ran.event, &payload, crate::process_result::public_entity_id(ran.entity_id.unwrap_or(crate::process_result::RUNTIME_SINGLETON)), response, client_id);
        Some(LiveBroadcastItem { op: self.op_name(op), ..item })
    }
}

const OP_NAME: &str = "op:";
const UNTRACED_OP: &str = ".untraced";

/// The operation `name` spells ([`RuntimeKernel::op_name`]); none for any other text.
fn op_of_name(name: &str) -> Option<super::OpId> {
    let digits = |text: &str| text.bytes().all(|b| b.is_ascii_digit());
    let name = name.strip_prefix(OP_NAME)?;
    let (name, untraced) = match name.strip_suffix(UNTRACED_OP) {
        Some(name) => (name, true),
        None => (name, false),
    };
    let (kernel, number) = name.split_once('.').filter(|(kernel, number)| digits(kernel) && digits(number))?;
    let kernel: u32 = kernel.parse().ok()?;
    let number: core::num::NonZeroU64 = number.parse().ok()?;
    let op = super::OpId::of(number.get()).in_kernel(kernel);
    // A number with the untraced bit set names no kernel.
    (op.kernel() == kernel).then(|| if untraced { op.untraced() } else { op })
}

/// What a step on shown rows changed, as the process that ran it reports it to each watching session.
struct RowNews {
    event: String,
    payload: Value,
    steps: Vec<WatchedStep>,
}

impl RowNews {
    fn shares_row(&self, other: &RowNews) -> bool {
        self.steps.iter().any(|told| other.steps.iter().any(|of| told.step.1.entity_id == of.step.1.entity_id))
    }
}

/// The pushes a session's mail took while a membership read was owed, in the order it took them (EXEC-DIST-9). One that
/// shares a row with an earlier one leaves after it, so the page hears a row's steps in the order the row made them.
#[derive(Default)]
pub(super) struct WaitingPushes(Vec<WaitingPush>);

struct WaitingPush {
    news: Arc<RowNews>,
    /// `None` while the store has not answered.
    judged: Option<Vec<Option<Verdicts>>>,
}

impl WaitingPushes {
    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn hold(&mut self, news: Arc<RowNews>) {
        self.0.push(WaitingPush { news, judged: None });
    }

    /// Takes the verdicts on `news` (`None`: it could not be judged, and gives up its place) and returns the pushes that
    /// nothing earlier holds back any more, in order.
    fn judged(&mut self, news: &Arc<RowNews>, judged: Option<Vec<Option<Verdicts>>>) -> Vec<(Arc<RowNews>, Vec<Option<Verdicts>>)> {
        let Some(at) = self.0.iter().position(|push| Arc::ptr_eq(&push.news, news)) else { return Vec::new() };
        match judged {
            Some(judged) => self.0[at].judged = Some(judged),
            None => drop(self.0.remove(at)),
        }
        let mut ready = Vec::new();
        let mut at = 0;
        while at < self.0.len() {
            if self.0[at].judged.is_none() || self.0[..at].iter().any(|earlier| earlier.news.shares_row(&self.0[at].news)) {
                at += 1;
                continue;
            }
            let push = self.0.remove(at);
            ready.extend(push.judged.map(|judged| (push.news, judged)));
        }
        ready
    }
}

struct WatchedStep {
    /// The step, with the row as it left it: what a session judges `@read` on.
    step: (String, ProcessEventResult),
    /// The fields it wrote, by frame key, and the frames of rows it dropped.
    fields: IndexMap<String, ValueMap>,
    gone: Vec<String>,
    /// The row's own sibling instances its saved update refreshed, with the row they now hold.
    siblings: Vec<(String, SharedEntity)>,
}

/// What `@read` is asked of: an entity type and a value.
type Asked = (String, Value);

/// What `@read` is asked for one watched step: its row, the sibling rows it reports, and each row its updates saved,
/// which a session's own sibling copies.
struct RowAsks {
    step: Option<Asked>,
    siblings: Vec<Option<Asked>>,
    saves: Vec<Asked>,
}

/// The verdicts on one [`RowAsks`].
struct Verdicts {
    step_refused: bool,
    siblings_refused: Vec<bool>,
    readable_saves: Vec<Asked>,
}

/// The verdicts on each step `asks` names. A read that fails is the error, never a refusal.
fn judge_watched_rows(kernel: &RuntimeKernel, asks: &[Option<RowAsks>], user: &Value, step: Option<&BindingContext>) -> Result<Vec<Option<Verdicts>>, KernelError> {
    let refuses = |(entity_type, value): &Asked| kernel.read_refuses(entity_type, value.clone(), user, step).map_err(|fault| KernelError::Internal(fault.to_string()));
    let refused = |asked: &Option<Asked>| asked.as_ref().map_or(Ok(false), &refuses);
    asks.iter()
        .map(|asks| {
            let Some(asks) = asks else { return Ok(None) };
            let mut readable_saves = Vec::new();
            for saved in &asks.saves {
                if !refuses(saved)? {
                    readable_saves.push(saved.clone());
                }
            }
            let siblings_refused = asks.siblings.iter().map(&refused).collect::<Result<_, KernelError>>()?;
            Ok(Some(Verdicts { step_refused: refused(&asks.step)?, siblings_refused, readable_saves }))
        })
        .collect()
}

fn unsent(viewer: &str, why: &str) {
    tracing::error!(target: "almadar:trace:access", client = %viewer, why, "a watched row could not be judged; nothing is sent");
}

/// The row `saved` holds, as a frame.
pub(super) fn saved_row(saved: &Value) -> SharedEntity {
    let mut row = SharedEntity::empty_object();
    for (k, v) in saved.as_object().into_iter().flat_map(|fields| fields.iter()) {
        row.set_field(k.clone(), v.clone());
    }
    row
}

impl crate::kernel::Turn<'_> {
    /// The process that stepped a shown row tells its watchers as the step commits, so they hear the row's steps in the
    /// order it made them (EXEC-DIST-9). Nothing for a step a session asked for.
    pub(super) fn tell_row_watchers(&self, trait_name: &str, event: &str, payload: &Value, result: &ProcessEventResult) {
        self.tell_row_siblings(trait_name, result);
        if !result.executed || !result.ran_as.is_none() || !self.kernel().a_shown_row(trait_name, &result.entity_id) {
            return;
        }
        if self.asking_session().is_some() || self.thread_context().host().is_some_and(|host| host.client().is_some()) {
            return;
        }
        // Asked before the result is copied: a row nobody watches costs its step no allocation.
        if self.kernel().watchers_of(trait_name, &result.entity_id).is_empty() {
            return;
        }
        let ran = HostRan { orbital: None, trait_name, event, payload, entity_id: Some(&result.entity_id) };
        self.kernel().send_to_watchers(&ran, &[(trait_name.to_string(), result.clone().released())]);
    }

    /// Sends `news` of a row to each of `viewers`, which judges and publishes it in its own turn.
    fn push_row_news(&self, viewers: impl IntoIterator<Item = Arc<str>>, news: Arc<RowNews>) {
        for viewer in viewers {
            let Some(session) = super::dispatch_scope::table_key(Some(&viewer)) else { continue };
            let news = Arc::clone(&news);
            self.post_render_write(&session, move |turn, session| turn.judge_watched(session.clone(), viewer, news));
        }
    }

    /// This row process read `saved` again: the sessions with its row open are told what it now holds.
    pub(super) fn tell_reread_row(&self, trait_name: &str, row: &str, saved: &Value) {
        let kernel = self.kernel();
        if !kernel.a_shown_row(trait_name, row) || kernel.owner_runner.read().is_none() {
            return;
        }
        let viewers = kernel.watchers_of(trait_name, row);
        if viewers.is_empty() {
            return;
        }
        let state = self.snapshot_trait(trait_name, Some(row)).state;
        let held = saved_row(saved);
        let mut fields: IndexMap<String, ValueMap> = IndexMap::default();
        fields.entry(kernel.row_frame_key(trait_name, row)).or_default().extend(held.fields().into_iter().flatten().map(|(k, v)| (k.clone(), (**v).clone())));
        let result = ProcessEventResult {
            ran_as: self.run_viewer(),
            step: 0,
            cost: None,
            notices: Vec::new(),
            event: None,
            executed: false,
            previous_state: state.clone(),
            new_state: state,
            effects_executed: 0,
            effect_results: Vec::new(),
            entity_data: held,
            linked_entity: kernel.linked_entity_of(trait_name).unwrap_or_else(|| trait_name.to_string()),
            payload: Arc::new(Value::Null),
            entry: None,
            fired_arm: None,
            transition_index: None,
            entity_id: row.to_string(),
            state_entity_id: row.to_string(),
            guards: Vec::new(),
            effect_runs: Vec::new(),
            cascade_dropped: Vec::new(),
            cascade_cut: None,
            consumed_emits: Vec::new(),
            emit_source: kernel.emit_source_on(trait_name, row),
            failure: None,
            written: SharedEntity::null(),
            callsite_payload: None,
            drew: None,
        };
        let told = WatchedStep { step: (trait_name.to_string(), result), fields, gone: Vec::new(), siblings: Vec::new() };
        self.push_row_news(viewers, Arc::new(RowNews { event: String::new(), payload: Value::Null, steps: vec![told] }));
    }

    /// What the stepping process reports of `step`, its values the ones the step wrote and no later ones.
    fn watched_step(&self, step: &(String, ProcessEventResult)) -> WatchedStep {
        let outcomes = std::slice::from_ref(step);
        let (fields, gone) = self.step_writes(outcomes, false);
        let mut siblings = Vec::new();
        let kernel = self.kernel();
        self.sibling_writes(outcomes, |sibling, row| kernel.a_scheduled_row(sibling, row) && !kernel.told_by_notice(&step.0, sibling, row), |sibling, row, saved, by_step| self.session_copy_refused(sibling, row, saved, by_step), |sibling, _, saved| siblings.extend(saved.map(|saved| (sibling.to_string(), saved_row(saved)))));
        WatchedStep { step: step.clone(), fields, gone, siblings }
    }

    /// Judges `@read` on the rows of `news` this session's page has open, then publishes the push from a turn of the
    /// session (EXEC-DIST-7, -21): this one, else, where a membership may be asked of a store that answers later
    /// (EXEC-STORE-4), one posted once the store has, in the place this turn took ([`WaitingPushes`]). A judgement that
    /// fails sends nothing.
    fn judge_watched(&self, session: orbital_core_base::session_key::SessionKey, viewer: Arc<str>, news: Arc<RowNews>) {
        let kernel = self.kernel();
        let asks: Vec<Option<RowAsks>> = news.steps.iter().map(|told| kernel.shows_row(&viewer, &told.step.0, &told.step.1.entity_id).then(|| self.row_asks(told))).collect();
        if asks.iter().all(Option::is_none) {
            return;
        }
        let Ok(user) = self.receiving_viewer() else { return unsent(&viewer, "the viewer could not be read") };
        if !kernel.reads_by_membership() {
            return match judge_watched_rows(kernel, &asks, &user, None) {
                Ok(judged) => self.publish_watched(&viewer, &news, &judged),
                Err(error) => unsent(&viewer, &error.to_string()),
            };
        }
        let Some(own) = kernel.self_ref.read().clone() else { return unsent(&viewer, "no kernel takes the verdict") };
        kernel.records.write(&session, |process| process.waiting_pushes.hold(Arc::clone(&news)));
        kernel.forget_if_ended(&session);
        self.judge_then(
            move |kernel: &RuntimeKernel, step: &BindingContext| judge_watched_rows(kernel, &asks, &user, Some(step)),
            move |judged| {
                let judged = judged.map_err(|error| unsent(&viewer, &error.to_string())).ok();
                let Some(kernel) = own.upgrade() else { return };
                kernel.host_turn(None).post_render_write(&session, move |turn, session| turn.publish_in_place(session, &viewer, &news, judged));
            },
        );
    }

    /// Publishes, from the session's turn, what the verdicts on `news` let go ([`WaitingPushes::judged`]).
    fn publish_in_place(&self, session: &orbital_core_base::session_key::SessionKey, viewer: &str, news: &Arc<RowNews>, judged: Option<Vec<Option<Verdicts>>>) {
        let ready = self.kernel().records.write(session, |process| process.waiting_pushes.judged(news, judged));
        for (news, judged) in ready {
            self.publish_watched(viewer, &news, &judged);
        }
    }

    fn row_asks(&self, told: &WatchedStep) -> RowAsks {
        let (name, result) = &told.step;
        RowAsks {
            step: self.row_asked(name, &result.entity_id, &result.entity_data),
            siblings: told.siblings.iter().map(|(sibling, saved)| self.row_asked(sibling, &result.entity_id, saved)).collect(),
            saves: self
                .saved_updates(std::slice::from_ref(&told.step))
                .into_iter()
                .map(|update| (update.entity_type.to_string(), saved_row(update.saved).to_value()))
                .collect(),
        }
    }

    fn publish_watched(&self, viewer: &str, news: &RowNews, judged: &[Option<Verdicts>]) {
        let items = self.watched_items(viewer, news, judged);
        if items.is_empty() {
            return;
        }
        self.kernel().publish_pushed(items);
    }

    /// `news` as this session's page is sent it under `judged`: sealed and kept by the session's own turn.
    fn watched_items(&self, viewer: &str, news: &RowNews, judged: &[Option<Verdicts>]) -> Vec<LiveBroadcastItem> {
        let kernel = self.kernel();
        // The page may have left a row while it was judged.
        let (open, judged): (Vec<&WatchedStep>, Vec<&Verdicts>) = news
            .steps
            .iter()
            .zip(judged)
            .filter_map(|(told, judged)| judged.as_ref().map(|judged| (told, judged)))
            .filter(|(told, _)| kernel.shows_row(viewer, &told.step.0, &told.step.1.entity_id))
            .unzip();
        let outcomes: Vec<(String, ProcessEventResult)> = open.iter().map(|told| told.step.clone()).collect();
        let Some((trait_name, first)) = outcomes.first() else { return Vec::new() };
        let refused: Vec<bool> = judged.iter().map(|judged| judged.step_refused).collect();
        // A row the viewer may not read gives this push no emit, state, row or paint; the seal still tells the page to
        // drop what it holds of it.
        let mut readable: Vec<(String, ProcessEventResult)> = outcomes.iter().zip(&refused).filter(|(_, refused)| !**refused).map(|(outcome, _)| outcome.clone()).collect();
        // A drawing over rows was cut for the stepping process's reader: this session draws it again for its own.
        let mut drawn_again: Vec<String> = Vec::new();
        for (name, result) in readable.iter_mut() {
            let delivered = result.entry.as_ref().is_some_and(|entry| kernel.delivers_judged_rows(name, result.event.as_deref().unwrap_or(&news.event), &entry.view.event));
            if !delivered && !kernel.holds_judged_rows(name) {
                continue;
            }
            drawn_again.push(name.clone());
            let painted = result.effect_results.iter().any(|er| matches!(er.effect, Effect::RenderUi { .. }));
            result.effect_results.retain(|er| !matches!(er.effect, Effect::RenderUi { .. }));
            if !painted {
                continue;
            }
            match self.redrawn(name, result, &news.event) {
                Ok(drawn) => result.effect_results.extend(drawn),
                Err(_) => tracing::error!(target: "almadar:trace:access", trait_name = %name, row = %result.entity_id, "a watched row could not be drawn; its paint is not sent"),
            }
        }
        let mut seen = EventResponse::from_process_results(&readable, trait_name, &news.event);
        if news.event.is_empty() {
            // A row read again ran no step ([`Self::tell_reread_row`]): no event was refused.
            (seen.guard_failed, seen.rejections) = (None, None);
        }
        kernel.stamp_emitted_sources(&mut seen);
        // Saved rows reach every page as `persisted` items; the dispatch does not raise them a second time.
        seen.emitted_events = unpersisted(std::mem::take(&mut seen.emitted_events));
        kernel.stamp_hops(&mut seen, &readable);
        let writes = self.watched_writes(&open, &judged, &outcomes, &refused);
        if kernel.a_browser_takes(trait_name, &seen) {
            self.seal_frames(&mut seen, writes);
        }
        // A refused viewer with nothing to drop hears nothing of the step: not its event either.
        if readable.is_empty() && seen.frames.as_ref().is_none_or(|delta| delta.ops.is_empty()) {
            return Vec::new();
        }
        let emits = unpersisted(kernel.server_run_emits(&seen));
        // The payload of a step on a row the viewer may not read goes to no page of theirs.
        let payload = if readable.is_empty() { Value::Null } else { self.watched_payload(trait_name, first.event.as_deref().unwrap_or(&news.event), &news.payload) };
        let of_row = HostRan { orbital: None, trait_name, event: &news.event, payload: &payload, entity_id: Some(&first.entity_id) };
        let Some(item) = kernel.host_dispatch_item(&of_row, seen, Some(viewer)) else {
            return LiveBroadcastItem::program_wide(emits, None)
                .into_iter()
                .map(|item| LiveBroadcastItem { target: crate::effects::LiveTarget::Origin, origin_client_id: Some(viewer.to_string()), ..item })
                .collect();
        };
        // What the page is shown replaces what the session had kept of the slot.
        // A redraw over rows is already kept, with its source, as this session's own render.
        for painted in item.dispatch.iter().flat_map(|dispatch| dispatch.response.client_effects_by_trait.iter().flatten()).filter(|painted| !drawn_again.contains(&painted.trait_name)) {
            if let ClientEffect::RenderUi { slot, config } = &painted.effect {
                self.keep_host_paint(&painted.trait_name, slot, config.as_ref());
            }
        }
        vec![item]
    }

    /// `result`'s drawings made again by this session over the row it was told about, cut to what its viewer may read,
    /// and kept as its own renders: the step's payload and the `let`s around each are judged and evaluated for this viewer.
    fn redrawn(&self, trait_name: &str, result: &ProcessEventResult, event: &str) -> Result<Vec<EffectResult>, Fault> {
        let Some(def) = self.program().trait_definitions.get(trait_name).cloned() else { return Ok(Vec::new()) };
        let row = result.entity_id.as_str();
        let user = self.arm_user_value(None, None)?;
        let reader = self.receiving_viewer()?;
        let payload = if result.payload.is_null() { Value::object(ValueMap::default()) } else { Value::clone(&result.payload) };
        let mut ctx = self.step_context(self.step_facts(&def, Some(row), &result.new_state, payload, &user, self.kernel().clock_now()));
        if let Some(entry) = &result.entry {
            entry.view.apply(&mut ctx);
        }
        ctx.set_config(self.config_for(&def, &user, Some(&reader)));
        ctx.set_entity_shared(result.entity_data.clone());
        let drew = result.drew.as_deref().map(|drew| drew.redraws.as_slice()).unwrap_or_default();
        let (drawing, scopes) = self.watched_drawing(trait_name, result.event.as_deref().unwrap_or(event), reader, &ctx, drew)?;
        let unresolved = drew.iter().map(|redraw| EffectResult::executed(Effect::RenderUi { slot: redraw.slot.clone(), content: redraw.content.clone() })).collect();
        let Painted { drawn, sources, mut effect_results, .. } = self.paint((trait_name, event, row), unresolved, scopes, Some(&drawing), &ctx)?;
        self.stamp_render_fields(trait_name, &mut effect_results);
        self.record_renders(trait_name, row, sources, &mut effect_results, drawn.as_ref().unwrap_or(&ctx), Some(&drawing));
        Ok(effect_results)
    }

    /// The frame writes of a push: what each step reports, with this session's own siblings, removals and states.
    fn watched_writes(&self, open: &[&WatchedStep], judged: &[&Verdicts], outcomes: &[(String, ProcessEventResult)], refused: &[bool]) -> Vec<(String, FrameWrite)> {
        let kernel = self.kernel();
        let mut written: IndexMap<String, ValueMap> = IndexMap::default();
        let mut gone: Vec<String> = Vec::new();
        let mut sibling = |name: &str, row: &str, saved: Option<&SharedEntity>| {
            let key = kernel.row_frame_key(name, row);
            let Some(saved) = saved else {
                gone.push(key);
                return;
            };
            if let Some(fields) = saved.fields() {
                written.entry(key).or_default().extend(fields.iter().map(|(k, v)| (k.clone(), (**v).clone())));
            }
        };
        for (told, judged) in open.iter().zip(judged) {
            for ((name, saved), unreadable) in told.siblings.iter().zip(&judged.siblings_refused) {
                sibling(name, &told.step.1.entity_id, Some(saved).filter(|_| !unreadable));
            }
        }
        // A save no judgement found readable is refused.
        let refused_copy = |name: &str, row: &str, saved: &Value, _: Option<bool>| {
            self.session_copy_judged(name, row) && !self.asked_of(name, &saved_row(saved)).is_some_and(|asked| judged.iter().any(|judged| judged.readable_saves.contains(&asked)))
        };
        self.sibling_writes(outcomes, |name, row| !kernel.a_scheduled_row(name, row), refused_copy, |name, row, saved| sibling(name, row, saved.map(saved_row).as_ref()));
        for told in open {
            for (key, fields) in &told.fields {
                written.entry(key.clone()).or_default().extend(fields.clone());
            }
            gone.extend(told.gone.iter().cloned());
        }
        let mut removed = self.take_removed_rows();
        for frame in gone {
            if !removed.contains(&frame) {
                removed.push(frame);
            }
        }
        let mut writes: Vec<(String, FrameWrite)> = written.into_iter().map(|(key, fields)| (key, FrameWrite::Fields(fields))).collect();
        writes.extend(removed.into_iter().map(|frame| (frame, FrameWrite::Removed)));
        self.push_state_writes(outcomes, &|t: &str| kernel.program_wide(t), false, &mut writes);
        for ((trait_name, outcome), _) in outcomes.iter().zip(refused).filter(|(_, refused)| **refused) {
            self.cut_row(trait_name, &outcome.entity_id, &mut writes);
        }
        writes
    }
}

/// `emits` less the persist successes, which peers receive as [`LiveBroadcastItem::persisted`] rows.
/// Whether a viewer's session made the step `response` answers, by what the kernel recorded on it: who it ran as, or
/// that run's name once the response crossed a host as JSON. A request that names no client still steps in a session.
fn a_viewers_step(response: &EventResponse) -> bool {
    !response.ran_as.is_none() || response.ran_as_ref.is_some()
}

fn unpersisted(mut emits: Vec<orbital_core_base::bus_event::EmittedEvent>) -> Vec<orbital_core_base::bus_event::EmittedEvent> {
    emits.retain(|emitted| {
        let persisted = emitted.source.as_ref().is_some_and(|source| source.persist_success == Some(true));
        if persisted {
            tracing::trace!(target: "almadar:trace:delivery", event = %emitted.event, receiver = "peers", reason = HopReason::PersistSuccessResentAsRows.as_str(),"emit dropped");
        }
        !persisted
    });
    emits
}

/// Frames a client's window keeps unsent before the oldest is dropped.
pub const LIVE_FRAME_CAPACITY: usize = 4096;

/// The boot a kernel's frame ids carry: a frame id of another boot names nothing this kernel numbered.
pub fn live_boot_id() -> String {
    static BOOT: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    BOOT.get_or_init(|| format!("{:x}", orbital_core_base::time_util::now_millis())).clone()
}

/// One open live stream of a client (EXEC-DIST-9): while it is open the client's session lives, and it reads the
/// client's numbered frames from after the one it resumed at.
pub struct LiveStream {
    client: Arc<str>,
    cursor: u64,
    _session: session_life::SessionStream,
}

/// The windows of the open streams that name no client; each dies with its stream.
pub(super) type AnonymousWindows = super::rare::Rare<Vec<std::sync::Weak<orbital_core_base::sync::Mutex<LiveFrames>>>>;

/// A live stream naming no client: it opens no route, so no pushed emit reaches it (EXEC-DIST-9); a backlog it fell
/// behind is still answered with a resync.
pub struct AnonymousLiveStream {
    window: Arc<orbital_core_base::sync::Mutex<LiveFrames>>,
    cursor: u64,
}

impl AnonymousLiveStream {
    /// The next `program/live` value; `None` until another is published. A viewer that cannot be read is an error.
    pub fn next(&mut self, kernel: &RuntimeKernel) -> Result<Option<Value>, KernelError> {
        loop {
            let (taken, lagged) = {
                let mut window = self.window.lock();
                let taken = window.next_after("", self.cursor);
                let lagged = taken.as_ref().is_some_and(|(_, _, item)| item.event == LIVE_RESYNC_EVENT && item.dispatch.is_none());
                // A reseed replaces the backlog.
                if lagged {
                    tracing::debug!(target: "almadar:trace:delivery", receiver = "anonymous", reason = HopReason::StreamLaggedResync.as_str(), "backlog dropped");
                    window.frames.clear();
                }
                (taken, lagged)
            };
            let Some((n, _, item)) = taken else { return Ok(None) };
            self.cursor = n;
            let item = if lagged { Some(item) } else { kernel.anonymous_item(item, None)? };
            if let Some(item) = item {
                return Ok(Some(kernel.live_stream_value(&item)));
            }
        }
    }
}

/// One frame a live stream sends: its id (`<boot>-<n>`) and the item.
pub struct LiveFrame {
    pub id: String,
    pub item: LiveBroadcastItem,
}

impl LiveFrame {
    /// The `program/live` frame `client` receives at `now_ms`: the item's [`LiveBroadcastItem::stream_value`] with
    /// its `id`; a dispatch is `{ type, text, id }`, its request and response only in `text`.
    pub fn value(&self, client: &str, now_ms: f64) -> Value {
        let written = self.item.written_session_value(now_ms);
        let frame = or_resync(written, Some(&self.id), Some(client), || resync_stream_value(now_ms));
        let Value::Object(fields) = frame else { return frame };
        let mut fields = orbital_core_base::value::ValueMap::clone(&fields);
        fields.insert("id".to_string().into(), Value::string(self.id.clone()));
        Value::object(fields)
    }
}

impl LiveBroadcastItem {
    /// The item as a `program/live` stream value at `now_ms`: its [`Self::frame_value`] (`{ type: resync }` for a
    /// resync), and `text`, the frame std-live-feed sends: `{ type, …, timestamp }` with `timestamp` the ISO instant
    /// `now_ms`, written by the kernel's one codec, so a list or record it holds more than once is written once
    /// (`$def`, G-CROSS-1204) and the client's feed reader reads it back.
    pub fn stream_value(&self, now_ms: f64) -> Value {
        or_resync(self.written_stream_value(now_ms), None, None, || resync_stream_value(now_ms))
    }

    /// The item as a guest-host wire item ([`Self::written_host_item`]); `{ kind: resync, type: resync }` in its place
    /// when it cannot be written.
    pub fn host_item_value(&self) -> Option<Value> {
        or_resync(self.written_host_item(), None, self.origin_client_id.as_deref(), || Some(Self::host_resync()))
    }

    /// The guest-host wire item that tells the host's reader to reseed: `{ kind: resync, type: resync }`.
    pub fn host_resync() -> Value {
        Value::object(orbital_core_base::value::ValueMap::from_iter([("kind".into(), Value::string("resync")), ("type".into(), Value::string("resync"))]))
    }

    /// What a session's stream carries: a dispatch is written once, as `text`, and not also copied into fields.
    fn written_session_value(&self, now_ms: f64) -> Result<Value, ValueSerializeError> {
        if self.dispatch.is_none() {
            return self.written_stream_value(now_ms);
        }
        let frame = Value::object(orbital_core_base::value::ValueMap::from_iter([("type".into(), Value::string("dispatch"))]));
        Ok(self.with_feed_text(frame, false, now_ms))
    }

    fn written_stream_value(&self, now_ms: f64) -> Result<Value, ValueSerializeError> {
        if self.event == LIVE_RESYNC_EVENT && self.dispatch.is_none() {
            return Ok(resync_stream_value(now_ms));
        }
        Ok(self.with_feed_text(self.frame_value()?, false, now_ms))
    }

    fn with_feed_text(&self, frame: Value, resync: bool, now_ms: f64) -> Value {
        let Value::Object(fields) = frame else { return frame };
        let mut fields = orbital_core_base::value::ValueMap::clone(&fields);
        fields.insert("text".to_string().into(), Value::string(self.feed_text(resync, &crate::mock_random::iso_from_ms(now_ms))));
        Value::object(fields)
    }

    fn feed_text(&self, resync: bool, timestamp: &str) -> String {
        #[derive(serde::Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Dispatch<'a> {
            #[serde(rename = "type")]
            kind: &'static str,
            orbital_name: &'a str,
            request: &'a crate::effects::response::EventRequest,
            response: &'a EventResponse,
            timestamp: &'a str,
        }
        #[derive(serde::Serialize)]
        struct Bus<'a> {
            #[serde(rename = "type")]
            kind: &'static str,
            #[serde(skip_serializing_if = "Option::is_none")]
            event: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            payload: Option<&'a Value>,
            #[serde(skip_serializing_if = "Option::is_none")]
            source: Option<&'a orbital_core_base::bus_event::BusEventSource>,
            timestamp: &'a str,
        }
        let bytes = match &self.dispatch {
            Some(d) => orbital_core_base::json_value::js_json_bytes_with_repeats(&Dispatch {
                kind: "dispatch",
                orbital_name: &d.orbital_name,
                request: &d.request,
                response: &d.response,
                timestamp,
            }),
            None if resync => orbital_core_base::json_value::js_json_bytes_with_repeats(&Bus { kind: "resync", event: None, payload: None, source: None, timestamp }),
            None => orbital_core_base::json_value::js_json_bytes_with_repeats(&Bus {
                kind: "bus",
                event: Some(&self.event),
                payload: self.payload.as_ref().filter(|p| !p.is_null()),
                source: Some(&self.source),
                timestamp,
            }),
        };
        String::from_utf8(bytes).expect("JSON text is UTF-8")
    }
}

impl LiveStream {
    pub fn client(&self) -> &str {
        &self.client
    }

    /// [`Self::client`] for a reader that outlives the stream's borrow.
    pub(crate) fn client_held(&self) -> Arc<str> {
        Arc::clone(&self.client)
    }

    /// The client's next frame after the last this stream sent; `None` until another is published. A viewer that could
    /// not be read when an item was published is an error.
    pub fn next(&mut self, kernel: &RuntimeKernel) -> Result<Option<LiveFrame>, KernelError> {
        let Some((n, id, item)) = kernel.records.next_live(&self.client, self.cursor)? else { return Ok(None) };
        self.cursor = n;
        Ok(Some(LiveFrame { id, item }))
    }
}

impl RuntimeKernel {
    /// Open a live stream of `client`, resumed after the frame `since` names (the last the client applied). The client's
    /// window is made by its first stream or by the first frame addressed to it, and kept beside the session records, so frames published while it has no stream
    /// open are sent on the next one; the session's end drops it, and a stream does not overtake an end already asked
    /// for, as a mount does not (EXEC-DIST-9). Refused for a reserved session id, or when an asked end could not run.
    pub fn open_live_stream(&self, client: &str, since: Option<&str>) -> Result<LiveStream, String> {
        let refused = || format!("{client}: not a session id, or its asked end has not run");
        let key = dispatch_scope::table_key(Some(client)).ok_or_else(refused)?;
        if self.session_lives.end_asked(client) && !self.program_turn().await_session_end(client) {
            return Err(refused());
        }
        let session = self.open_session_stream(client);
        let (now, window) = self.live_window_now();
        let kept = if self.session_ended(client) { None } else { self.records.take_ended_live(client, now, window) };
        let cursor = self.records.resume_live(&key, kept, &live_boot_id(), LIVE_FRAME_CAPACITY, client, since);
        Ok(LiveStream { client: client.into(), cursor, _session: session })
    }

    /// Open the live stream of a connection that names no client.
    pub fn open_anonymous_live_stream(&self) -> AnonymousLiveStream {
        let window = Arc::new(orbital_core_base::sync::Mutex::new(LiveFrames::new(&live_boot_id(), LIVE_FRAME_CAPACITY)));
        let mut open = self.live_anonymous.write();
        open.retain(|window| window.strong_count() > 0);
        open.push(Arc::downgrade(&window));
        AnonymousLiveStream { window, cursor: 0 }
    }

    /// `item` as `client` receives it: `None` when it is not addressed to that connection, its page lacks the item's
    /// trait; else the item with only the rows that
    /// client's viewer may read. An unresolved emitter, viewer or row that cannot be judged is the error.
    pub(crate) fn live_item_to(&self, item: &LiveBroadcastItem, client: &str) -> Result<Option<LiveBroadcastItem>, KernelError> {
        self.live_item_to_minted_by(item, client, self, None)
    }

    /// [`Self::live_item_to`] for an item `minter` built: its run and its client's sign-in are `minter`'s record, the
    /// rows are judged here.
    pub(crate) fn live_item_to_minted_by(&self, item: &LiveBroadcastItem, client: &str, minter: &RuntimeKernel, step: Option<&BindingContext>) -> Result<Option<LiveBroadcastItem>, KernelError> {
        Ok(self.live_item_decided(item, client, minter, None, step)?.ok())
    }

    /// [`Self::live_item_to_minted_by`], naming why a withheld item is and adding the rows cut from a given one to `cut`.
    fn live_item_decided(&self, item: &LiveBroadcastItem, client: &str, minter: &RuntimeKernel, cut: Option<&RowsCut>, step: Option<&BindingContext>) -> Result<Result<LiveBroadcastItem, Held>, KernelError> {
        match self.live_page_item(item, client) {
            Ok(item) => self.judged_item(item, Some(client), minter, cut, step).map(Ok),
            Err(held) => Ok(Err(held)),
        }
    }

    /// `item` cut to what `client`'s page has a use for, its rows not yet judged; else why it is held back.
    fn live_page_item(&self, item: &LiveBroadcastItem, client: &str) -> Result<LiveBroadcastItem, Held> {
        if !item.addressed_to(Some(client)) {
            tracing::trace!(target: "almadar:trace:delivery", event = %item.event, emitter = ?item.source.r#trait, receiver = "client", client, reason = HopReason::NotAddressedToClient.as_str(), "item dropped");
            return Err((HopReason::NotAddressedToClient, DeclaredKind::None));
        }
        self.page_item_for(item, client)
    }

    /// Whether a row leaving this kernel may be judged by a membership another stored record states (`@held`), so its
    /// judging may wait for the store.
    pub(crate) fn reads_by_membership(&self) -> bool {
        self.program().read_by_membership
    }

    /// Judge `item` for `client` as a read that may wait, its frame number reserved so no later frame overtakes it;
    /// whether the client holds a window. A push that cannot be judged is not sent: the stream has the failure to report.
    fn judge_push(&self, item: LiveBroadcastItem, client: &str) -> bool {
        let slot = LIVE_SLOTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if !self.records.reserve_live(client, slot) {
            return false;
        }
        let records = Arc::clone(&self.records);
        let (receiver, client) = (client.to_string(), client.to_string());
        self.program_turn().judge_then(
            move |kernel, step| kernel.judged_item(item.clone(), Some(&receiver), kernel, None, Some(step)),
            move |judged| {
                match judged {
                    Ok(item) => records.fill_live(&client, slot, item),
                    Err(error) => {
                        tracing::debug!(target: "almadar:trace:delivery", receiver = "client", client = %client, reason = HopReason::ViewerOrRowUnjudged.as_str(), %error, "item withheld");
                        records.drop_live_slot(&client, slot);
                        records.fail_live(&client, error);
                    }
                }
                #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
                crate::os_host::stream_pump::wake_streams();
            },
        );
        true
    }

    pub(crate) fn anonymous_item(&self, item: LiveBroadcastItem, step: Option<&BindingContext>) -> Result<Option<LiveBroadcastItem>, KernelError> {
        if !item.addressed_to(None) || self.unheard_push(&item, None) {
            tracing::trace!(target: "almadar:trace:delivery", event = %item.event, emitter = ?item.source.r#trait, receiver = "anonymous", reason = HopReason::NotAddressedOrUnheard.as_str(), "item dropped");
            return Ok(None);
        }
        self.judged_item(item, None, self, None, step).map(Some)
    }

    /// The reference a wire item or answer carries for who `ran_as` stepped as.
    pub(crate) fn run_ref(&self, ran_as: &RunViewer) -> Option<String> {
        ran_as.0.as_ref().and_then(|run| self.run_refs.hold_once(Arc::clone(run))).map(String::from)
    }

    /// Forgets the runs holding a binding of an ended `session`.
    pub(super) fn release_runs(&self, session: &orbital_core_base::session_key::SessionKey) {
        self.run_refs.release(|run| run.holds(session));
    }

    fn judged_item(&self, mut item: LiveBroadcastItem, client: Option<&str>, minter: &RuntimeKernel, cut: Option<&RowsCut>, step: Option<&BindingContext>) -> Result<LiveBroadcastItem, KernelError> {
        let unjudged = |fault: crate::entity_access::ReadFault| KernelError::Internal(fault.to_string());
        let ran_as = RunViewer::of(item.ran_as_ref.as_deref().and_then(|key| minter.run_refs.get(key)));
        self.emitter_resolves(Some(&item.source), &item.event).map_err(unjudged)?;
        let viewer = match client {
            Some(client) if item.origin_client_id.as_deref() == Some(client) => self.direct_viewer(&ran_as, Some(client), minter)?,
            _ => self.connection_viewer(client)?,
        };
        let viewer = crate::entity_access::Judge { user: &viewer, program: false, step };
        if let Some(dispatch) = item.dispatch.as_mut() {
            self.strip_response_counting(&mut dispatch.response, viewer, cut).map_err(unjudged)?;
            self.strip_payload_counting(Some(&item.source), &dispatch.request.event, &mut dispatch.request.payload, viewer, cut).map_err(unjudged)?;
        }
        self.strip_payload_counting(Some(&item.source), &item.event, &mut item.payload, viewer, cut).map_err(unjudged)?;
        Ok(item)
    }

    /// The kernel clock and the reconnect window (ms): what an ended session's kept frames are measured against.
    fn live_window_now(&self) -> (f64, f64) {
        (self.clock_now(), self.config().live_reconnect_window_ms as f64)
    }

    /// Number `item` as the next frame of every client holding a window that it reaches, each holding the item as that
    /// client may read it ([`Self::live_item_to`]). A session whose end is asked holds none, though its record is
    /// dropped only when the end runs (EXEC-DIST-9). Answers those clients, and each whose viewer could not be read or
    /// whose row could not be judged: its stream has the failure to report.
    pub fn live_publish(&self, item: &LiveBroadcastItem) -> Vec<String> {
        let (now, window) = self.live_window_now();
        self.records.sweep_ended_live(now, window);
        if let (crate::effects::LiveTarget::Origin, Some(client)) = (item.target, item.origin_client_id.as_deref()) {
            self.hold_live_window(client);
        }
        let feed = self.hop_feed();
        let traced = feed.on();
        let op = if traced { item.op.as_deref().and_then(op_of_name) } else { None };
        if traced {
            let declared_by = match (&item.dispatch, item.source.r#trait.as_deref()) {
                (None, Some(emitter)) => DeclaredByRef { kind: DeclaredKind::Emit, trait_name: Some(emitter), event: Some(&item.event), ..Default::default() },
                (Some(dispatch), _) => dispatch.request.target_trait.as_deref().map_or_else(Default::default, |t| DeclaredByRef { kind: DeclaredKind::Transition, trait_name: Some(t), event: Some(&dispatch.request.event), ..Default::default() }),
                _ => DeclaredByRef::default(),
            };
            let facts = HopFacts { trait_name: item.source.r#trait.as_deref(), event: Some(&item.event), declared_by, ..Default::default() };
            feed.push(facts.record(HopKind::Published, op, None, HopProcess::of(&ProcessId::Program)));
        }
        // `client` is the receiving session; an anonymous window has none, and all of them share the unnamed mark.
        let decided = |client: &str, held: Option<Held>, cut: Option<RowsCut>| {
            if !traced {
                return;
            }
            let emitter = item.source.r#trait.as_deref();
            let mut facts = HopFacts { trait_name: emitter, event: Some(&item.event), ..Default::default() };
            let page = match held {
                None | Some((_, DeclaredKind::PagePlacement)) => dispatch_scope::table_key(Some(client)).and_then(|key| self.records.page(&key)).map(|opened| opened.page),
                _ => None,
            };
            let kind = match held {
                None => HopKind::Delivered,
                Some((reason, declared)) => {
                    // A frame held back because its viewer or row could not be judged is a failure, not a declared decision.
                    facts.outcome = if reason == HopReason::ViewerOrRowUnjudged { HopOutcome::Failed } else { HopOutcome::Withheld };
                    facts.reason = Some(reason);
                    if declared == DeclaredKind::PagePlacement {
                        if let Some(page) = page.as_deref() {
                            facts.declared_by = DeclaredByRef { kind: declared, page: Some(page), ..Default::default() };
                        }
                    }
                    HopKind::Withheld
                }
            };
            let process = HopProcess::session(client);
            let cut = cut.filter(|_| kind == HopKind::Delivered);
            if cut.as_ref().is_some_and(RowsCut::unheld) {
                facts.reason = Some(HopReason::DeletedRowNotHeld);
            }
            let by_entity = cut.map(RowsCut::by_entity).unwrap_or_default();
            if !by_entity.is_empty() {
                facts.rows_cut = Some(by_entity.iter().fold(0, |sum: u32, (_, rows)| sum.saturating_add(*rows)));
                // The entity is named only when the whole sum is its own.
                let entity = match by_entity.as_slice() {
                    [(entity, _)] => Some(&**entity),
                    _ => None,
                };
                facts.declared_by = DeclaredByRef { kind: DeclaredKind::PolicyRead, entity, ..Default::default() };
            }
            // One hop per frame and connection; `delivered` means queued in that connection's window.
            feed.push(facts.record(kind, op, None, process));
        };
        if item.target == crate::effects::LiveTarget::Peers && !self.live_anonymous.is_empty() {
            let mut gone = 0usize;
            self.live_anonymous.write().retain(|window| {
                let open = window.upgrade().map(|window| window.lock().admit(item.clone())).is_some();
                gone += usize::from(!open);
                open
            });
            for _ in 0..gone {
                tracing::debug!(target: "almadar:trace:delivery", event = %item.event, receiver = "anonymous", reason = HopReason::WindowGone.as_str(), "item dropped");
                decided("", Some((HopReason::WindowGone, DeclaredKind::None)), None);
            }
        }
        let mut holders = self.records.live_clients();
        let waits = self.reads_by_membership();
        holders.retain(|client| {
            if self.session_lives.end_asked(client) {
                tracing::debug!(target: "almadar:trace:delivery", event = %item.event, receiver = "client", client = %client, reason = HopReason::SessionEndAsked.as_str(), "item not published");
                decided(client, Some((HopReason::SessionEndAsked, DeclaredKind::None)), None);
                return false;
            }
            if waits {
                let held = match self.live_page_item(item, client) {
                    Ok(item) => (!self.judge_push(item, client)).then_some((HopReason::WindowGone, DeclaredKind::None)),
                    Err(held) => Some(held),
                };
                let given = held.is_none();
                decided(client, held, None);
                return given;
            }
            let cut = traced.then(RowsCut::default);
            match self.live_item_decided(item, client, self, cut.as_ref(), None) {
                Ok(Ok(item)) => {
                    let admitted = self.records.admit_live(client, item);
                    decided(client, (!admitted).then_some((HopReason::WindowGone, DeclaredKind::None)), cut);
                    admitted
                }
                Ok(Err(held)) => {
                    decided(client, Some(held), None);
                    false
                }
                Err(error) => {
                    tracing::debug!(target: "almadar:trace:delivery", event = %item.event, receiver = "client", client = %client, reason = HopReason::ViewerOrRowUnjudged.as_str(), "item withheld, failure kept for the stream");
                    decided(client, Some((HopReason::ViewerOrRowUnjudged, DeclaredKind::None)), None);
                    self.records.fail_live(client, error)
                }
            }
        });
        holders
    }

    /// Publish `item` in its session's frame-version order (EXEC-DIST-9): answers the items now released, in seal
    /// order, each already published to the clients' windows. A push whose earlier versions are not out yet is held
    /// and answered later, by the release or [`Self::live_direct_answered`] that completes them. An item with no
    /// versioned frames is released at once.
    pub fn live_release(&self, item: LiveBroadcastItem) -> Vec<LiveBroadcastItem> {
        self.live_release_reaching(item).0
    }

    /// [`Self::live_release`] with the clients each released item was published to (every item's, in release order).
    pub fn live_release_reaching(&self, item: LiveBroadcastItem) -> (Vec<LiveBroadcastItem>, Vec<String>) {
        let Some(span) = FrameSpan::of_item(&item) else {
            let clients = self.live_publish(&item);
            return (vec![item], clients);
        };
        self.records.with_live_order(&span.session, true, |order| {
            let released = order.admit(item, &span);
            order.outbound.extend(released);
        });
        self.publish_released(&span.session)
    }

    /// Publish what `session`'s order released, in order, with the order lock free while each item is judged. One
    /// caller publishes at a time: a call that finds another publishing answers nothing, and that one publishes and
    /// answers its items.
    fn publish_released(&self, session: &str) -> (Vec<LiveBroadcastItem>, Vec<String>) {
        let (mut released, mut clients) = (Vec::new(), Vec::new());
        if self.records.with_live_order(session, false, |order| std::mem::replace(&mut order.publishing, true)) != Some(false) {
            return (released, clients);
        }
        loop {
            let next = self.records.with_live_order(session, false, |order| {
                let next = order.outbound.pop_front();
                order.publishing = next.is_some();
                next
            }).flatten();
            let Some(item) = next else { break };
            clients.extend(self.live_publish(&item));
            released.push(item);
        }
        (released, clients)
    }

    /// A response was answered straight to its asking tab: its version span is out, so the session's pushes waiting
    /// behind it go. Answers the items freed, in seal order, each already published to the clients' windows.
    pub fn live_direct_answered(&self, delta: &crate::effects::FrameDelta) -> Vec<LiveBroadcastItem> {
        let Some(span) = FrameSpan::of_delta(delta) else { return Vec::new() };
        self.records.with_live_order(&span.session, true, |order| {
            let freed = order.note_out(span.epoch, span.from, span.to);
            order.outbound.extend(freed);
        });
        self.publish_released(&span.session).0
    }

    /// Whether the page of `client` lacks `trait_name`: a browser-run trait of the program that the client's mount seeds
    /// never named. A client that mounted nothing has told the kernel nothing of its page, so it lacks none.
    fn page_lacks(&self, client: &str, trait_name: &str) -> bool {
        let Some(process) = dispatch_scope::table_key(Some(client)) else { return false };
        let ledger = self.mount_ledger.read();
        ledger.knows_page_of(&process)
            && !ledger.mounted_by(&process, trait_name)
            && self.program().trait_definitions.contains_key(trait_name)
            && self.browser_runs(trait_name)
    }

    /// Whether a browser-run trait the page of `client` mounts listens to `event` from `source`, by a `listens` line or
    /// a literal event-subscription prop it renders: the program's statement that this client hears it, wherever its
    /// emitter is mounted.
    fn page_hears(&self, client: &str, event: &str, source: &BusEventSource) -> bool {
        let Some(process) = dispatch_scope::table_key(Some(client)) else { return false };
        let program = self.program();
        let facts = self.browser_facts();
        let ledger = self.mount_ledger.read();
        program.listeners.any_matching(event, source, |l| ledger.mounted_by(&process, &l.trait_name) && self.listens_in_browser(&l.trait_name))
            || facts.origin.pattern_listeners.get(event).is_some_and(|names| names.iter().any(|name| ledger.mounted_by(&process, name) && self.listens_in_browser(name)))
    }

    /// The one delivery rule (EXEC-DIST-9): a pushed emit reaches another client only when its page hears it
    /// ([`Self::page_hears`]); a connection naming no client opens no route and hears none. No browser runs a
    /// program-wide emitter, so its emit reaches the asking client too only when heard. An emitter that does not
    /// resolve is left to the judgement, which reports it.
    fn unheard_push(&self, item: &LiveBroadcastItem, client: Option<&str>) -> bool {
        let unheard = item.dispatch.is_none()
            && item.source.r#trait.as_deref().is_some_and(|emitter| {
                self.program().trait_definitions.contains_key(emitter)
                    && (item.target == crate::effects::LiveTarget::Peers || self.program_wide(emitter))
            })
            && !client.is_some_and(|client| self.page_hears(client, &item.event, &item.source));
        if unheard {
            tracing::trace!(target: "almadar:trace:delivery", event = %item.event, emitter = ?item.source.r#trait, receiver = if client.is_some() { "client" } else { "anonymous" }, client = ?client, reason = HopReason::PageDoesNotMountListener.as_str(), "pushed emit unheard");
        }
        unheard
    }

    /// Whether the page of `client` has no use for an emit of `event` from `source`: it lacks the emitter and mounts no
    /// listener of it.
    fn page_drops(&self, client: &str, event: &str, source: &BusEventSource) -> bool {
        source.r#trait.as_deref().is_some_and(|emitter| self.page_lacks(client, emitter)) && !self.page_hears(client, event, source)
    }

    /// `response` as the page of `client` can use it: [`Self::client_view`] with the frame entries of traits that page does
    /// not mount dropped (G-ORBITAL-SHELL-TYPESCRIPT-162), and the emits of those traits no mounted trait listens to.
    /// Only the rows the viewer of the answered run may read stay ([`Self::direct_viewer`]); a row that cannot be judged
    /// is the error.
    pub fn client_view_for(&self, response: EventResponse, client: Option<&str>) -> Result<EventResponse, KernelError> {
        self.client_view_in(response, client, None)
    }

    pub(super) fn client_view_in(&self, response: EventResponse, client: Option<&str>, step: Option<&BindingContext>) -> Result<EventResponse, KernelError> {
        let mut response = self.client_view(response);
        if let Some(client) = client {
            self.drop_unmounted(&mut response, client);
        }
        self.judged_answer(response, client, step)
    }

    /// An answer with no dispatch behind it, judged where it is; a finished request's leaves by
    /// [`crate::kernel::Turn::answer_then`]. Always judged: a `wire` request's browser view ([`Self::client_view_for`]); the
    /// program's own request (no client, no session ran it, no client door) judged for the program
    /// (`@user.program`); any other judged for who asked.
    pub(crate) fn answer_for(&self, response: EventResponse, client: Option<&str>, caller: RequestCaller) -> Result<EventResponse, KernelError> {
        self.answer_in(response, client, caller, None)
    }

    /// [`Self::answer_for`], its membership reads asked by `step` when it has one.
    pub(crate) fn answer_in(&self, mut response: EventResponse, client: Option<&str>, caller: RequestCaller, step: Option<&BindingContext>) -> Result<EventResponse, KernelError> {
        use crate::effects::response::RequestChannel;
        if caller.wire {
            return self.client_view_in(response, client, step);
        }
        let program_door = match caller.channel() {
            RequestChannel::Program | RequestChannel::Input => true,
            RequestChannel::Client | RequestChannel::ClientInput => false,
        };
        if !(program_door && client.is_none() && response.ran_as.is_none()) {
            return self.judged_answer(response, client, step);
        }
        let user = self.connection_viewer(None)?;
        let viewer = crate::entity_access::Judge { user: &user, program: true, step };
        self.strip_response(&mut response, viewer).map_err(|fault| KernelError::Internal(fault.to_string()))?;
        Ok(response)
    }

    /// The one rule of a run's direct answer and of each of its stream entries (EXEC-FIELD-3): everything is sent, each
    /// row judged by its `@read` for the receiving client ([`Self::direct_viewer`]).
    pub(super) fn judged_answer(&self, mut response: EventResponse, client: Option<&str>, step: Option<&BindingContext>) -> Result<EventResponse, KernelError> {
        let user = self.direct_viewer(&response.ran_as, client, self)?;
        let viewer = crate::entity_access::Judge { user: &user, program: false, step };
        self.strip_response(&mut response, viewer).map_err(|fault| KernelError::Internal(fault.to_string()))?;
        Ok(response)
    }

    /// The `@user` the receiving `client`'s rows are judged for: the row the run fixed for that client while the client is
    /// still that subject in `signed_in`'s record (EXEC-FIELD-3), else what the client is bound to now.
    pub(super) fn direct_viewer(&self, ran_as: &RunViewer, client: Option<&str>, signed_in: &RuntimeKernel) -> Result<Value, KernelError> {
        if let (Some(run), Some(key)) = (&ran_as.0, client.and_then(|client| dispatch_scope::table_key(Some(client)))) {
            if let Some(receiver) = key.viewer_arc() {
                if run.is_identity_of(&key, signed_in.records.identity(&key)) {
                    let turn = self.program_turn();
                    let _as_run = turn.enter_run_identity(Arc::clone(run));
                    let _as_receiver = turn.enter_asker(Some(Arc::clone(receiver)));
                    return turn.judging_viewer();
                }
            }
        }
        self.connection_viewer(client)
    }

    /// The `@user` a connection's rows are judged for. One naming no client is the anonymous viewer, whatever the
    /// program session binds (EXEC-SEED-5).
    pub(super) fn connection_viewer(&self, client: Option<&str>) -> Result<Value, KernelError> {
        match client {
            Some(_) => self.host_turn(client).judging_viewer(),
            None => Ok(self.sessions.anonymous_stamped[usize::from(self.keeps_roster())].clone()),
        }
    }

    fn drop_unmounted(&self, response: &mut EventResponse, client: &str) {
        use crate::effects::FrameOp;
        let lacks = |frame: &str| {
            let trait_name = crate::effects::frame_delta::frame_trait(frame);
            let lacks = self.page_lacks(client, trait_name);
            if lacks {
                tracing::trace!(target: "almadar:trace:delivery", trait_name, receiver = "client", client, reason = HopReason::PageDoesNotMountTrait.as_str(),"frame op dropped");
            }
            lacks
        };
        if let Some(delta) = response.frames.as_mut() {
            delta.ops.retain_mut(|op| match op {
                FrameOp::Put { frame, .. } | FrameOp::Del { frame } | FrameOp::State { frame, .. } => !lacks(frame),
                FrameOp::Set { frames } => {
                    frames.retain(|(frame, _)| !lacks(frame));
                    !frames.is_empty()
                }
                FrameOp::Clear => true,
            });
        }
        response.emitted_events.retain(|emitted| {
            let drops = emitted.source.as_ref().is_some_and(|source| self.page_drops(client, &emitted.event, source));
            if drops {
                tracing::trace!(target: "almadar:trace:delivery", event = %emitted.event, emitter = ?emitted.source.as_ref().and_then(|s| s.r#trait.as_deref()), receiver = "client", client, reason = HopReason::PageMountsNeitherEmitterNorListener.as_str(),"emit dropped");
            }
            !drops
        });
    }

    /// `item` cut to the page of `client`, its rows not yet judged ([`Self::live_item_to`]): `None` when it is a pushed
    /// emit that page does not hear, or its emitter or the trait it dispatched is not on that page and it carries no emit
    /// a trait of that page listens to, else the item with its response's emits and frames cut to it.
    pub fn live_item_for(&self, item: &LiveBroadcastItem, client: &str) -> Option<LiveBroadcastItem> {
        self.page_item_for(item, client).ok()
    }

    fn page_item_for(&self, item: &LiveBroadcastItem, client: &str) -> Result<LiveBroadcastItem, Held> {
        if self.unheard_push(item, Some(client)) {
            return Err((HopReason::PageDoesNotMountListener, DeclaredKind::PagePlacement));
        }
        let lacks = |name: Option<&str>| name.is_some_and(|name| self.page_lacks(client, name));
        let off_page = lacks(item.source.r#trait.as_deref())
            || item.dispatch.as_ref().is_some_and(|dispatch| lacks(dispatch.request.target_trait.as_deref()));
        let heard = || match item.dispatch.as_ref() {
            Some(dispatch) => dispatch.response.emitted_events.iter().any(|e| e.source.as_ref().is_some_and(|source| self.page_hears(client, &e.event, source))),
            None => self.page_hears(client, &item.event, &item.source),
        };
        if off_page && !heard() {
            tracing::trace!(target: "almadar:trace:delivery", event = %item.event, emitter = ?item.source.r#trait, receiver = "client", client, reason = HopReason::PageDoesNotMountListener.as_str(), "item dropped");
            return Err((HopReason::PageDoesNotMountListener, DeclaredKind::PagePlacement));
        }
        let mut item = item.clone();
        if let Some(dispatch) = item.dispatch.as_mut() {
            self.drop_unmounted(&mut dispatch.response, client);
        }
        Ok(item)
    }

    /// Give a live session its window before it opens a stream: a frame addressed to it (a completion of an ask its
    /// page made) is kept there and sent on the stream it opens next.
    fn hold_live_window(&self, client: &str) {
        let Some(key) = dispatch_scope::table_key(Some(client)) else {
            tracing::debug!(target: "almadar:trace:delivery", receiver = "client", client, reason = HopReason::ClientIdNotATableKey.as_str(),"no live window held");
            return;
        };
        self.records.open_live_window(dispatch_scope::ProcessRef::of(&key), client, &live_boot_id(), LIVE_FRAME_CAPACITY);
    }

    /// Whether `client`'s stream has something to read for `item`: the item was published to its window, or a failure was.
    pub fn live_item_reaches(&self, item: &LiveBroadcastItem, client: &str) -> bool {
        if self.session_lives.end_asked(client) {
            tracing::debug!(target: "almadar:trace:delivery", event = %item.event, receiver = "client", client, reason = HopReason::SessionEndAsked.as_str(), "item does not reach");
            return false;
        }
        if self.reads_by_membership() {
            // Its rows are judged where it was published; the stream is read for whatever that gave.
            return self.records.live_failed(client) || self.live_page_item(item, client).is_ok();
        }
        self.records.live_failed(client)
            || match self.live_item_to(item, client) {
                Ok(item) => item.is_some(),
                Err(_) => {
                    tracing::debug!(target: "almadar:trace:delivery", event = %item.event, receiver = "client", client, reason = HopReason::ViewerOrRowUnjudged.as_str(), "item does not reach");
                    false
                }
            }
    }

    /// How many frames `client`'s window keeps.
    pub fn live_kept(&self, client: &str) -> usize {
        self.records.live_kept(client)
    }
}

/// One client's numbered live frames. It outlives the client's streams, so a frame made while no stream is open, or
/// written to a stream that was already gone, is sent when the client reopens after the last frame it applied.
pub struct LiveFrames {
    boot: String,
    capacity: usize,
    last: u64,
    sent: u64,
    frames: VecDeque<(u64, LiveBroadcastItem)>,
    /// Frame numbers held for a judgement still waiting, as `(number, slot)`: no later frame is read past one.
    judging: Vec<(u64, u64)>,
    /// An unsent frame was dropped to the capacity: the next frame sent is a resync.
    lagged: bool,
    /// An item whose viewer could not be read: the next read is this error.
    failed: Option<KernelError>,
}

/// Names a reserved frame across windows: a session revived under one id numbers its frames from the start again.
static LIVE_SLOTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The versioned frame span a dispatch push or a direct response carries: its session, epoch and `from`/`to`.
pub struct FrameSpan {
    pub session: String,
    pub epoch: Option<(u64, u32)>,
    pub from: u64,
    pub to: u64,
}

impl FrameSpan {
    /// `None` for an unversioned delta (no session).
    pub fn of_delta(delta: &crate::effects::FrameDelta) -> Option<Self> {
        let session = delta.session.clone()?;
        Some(Self { session, epoch: delta.epoch.as_deref().map(|e| (e.boot, e.life)), from: delta.from, to: delta.to })
    }

    /// `None` for an item that is no dispatch or whose frames are unversioned.
    pub fn of_item(item: &LiveBroadcastItem) -> Option<Self> {
        Self::of_delta(item.dispatch.as_ref()?.response.frames.as_ref()?)
    }
}

/// One session's frame-version order: the versions its tab holds through everything released or answered, the spans
/// answered directly ahead of that mark, and the pushes that came ahead of the versions before them. The kernel sealed
/// every version, so a push waits only for a version still to be published to this window.
#[derive(Default)]
pub(super) struct SessionOrder {
    seen: Option<Option<(u64, u32)>>,
    released: u64,
    directs: Vec<(u64, u64)>,
    held: Vec<LiveBroadcastItem>,
    /// Released and not yet published, in order.
    outbound: VecDeque<LiveBroadcastItem>,
    publishing: bool,
}

impl SessionOrder {
    /// `item` with `span` published: it and whatever it frees, in order; or held, and nothing.
    pub(super) fn admit(&mut self, item: LiveBroadcastItem, span: &FrameSpan) -> Vec<LiveBroadcastItem> {
        if !self.ready(span) {
            tracing::debug!(target: "almadar:trace:delivery", event = %item.event, receiver = "client", client = %span.session, from = span.from, released = self.released, reason = HopReason::FrameVersionGap.as_str(),"item held");
            self.held.push(item);
            return Vec::new();
        }
        self.note_push(span.epoch, span.to);
        let mut released = vec![item];
        released.extend(self.drain());
        released
    }

    /// A span of the session's versions went out as a direct response: what it frees, in order.
    pub(super) fn note_out(&mut self, epoch: Option<(u64, u32)>, from: u64, to: u64) -> Vec<LiveBroadcastItem> {
        self.note_span(epoch, from, to);
        self.drain()
    }

    fn drain(&mut self) -> Vec<LiveBroadcastItem> {
        std::iter::from_fn(|| self.take_ready()).collect()
    }

    fn restarts(&self, epoch: Option<(u64, u32)>) -> bool {
        self.seen != Some(epoch)
    }

    fn note_push(&mut self, epoch: Option<(u64, u32)>, to: u64) {
        if self.restarts(epoch) {
            self.seen = Some(epoch);
            self.released = to;
            self.directs.clear();
        } else {
            self.released = self.released.max(to);
        }
    }

    fn note_span(&mut self, epoch: Option<(u64, u32)>, from: u64, to: u64) {
        if self.restarts(epoch) || from <= self.released {
            self.note_push(epoch, to);
        } else {
            self.directs.push((from, to));
        }
    }

    fn ready(&self, span: &FrameSpan) -> bool {
        self.restarts(span.epoch) || span.from <= self.released
    }

    fn take_ready(&mut self) -> Option<LiveBroadcastItem> {
        while let Some(at) = self.directs.iter().position(|(from, _)| *from <= self.released) {
            let (_, to) = self.directs.remove(at);
            self.released = self.released.max(to);
        }
        let at = self
            .held
            .iter()
            .enumerate()
            .filter_map(|(at, item)| FrameSpan::of_item(item).map(|span| (at, span)))
            .filter(|(_, span)| self.ready(span))
            .min_by_key(|(_, span)| span.from)
            .map(|(at, _)| at)?;
        let item = self.held.remove(at);
        if let Some(span) = FrameSpan::of_item(&item) {
            self.note_push(span.epoch, span.to);
        }
        Some(item)
    }
}

/// The event of the frame that tells a client that fell behind to reseed: its `program/live` value is `{ type: resync }`.
pub const LIVE_RESYNC_EVENT: &str = "$RESYNC";

fn resync_item() -> LiveBroadcastItem {
    LiveBroadcastItem {
        event: LIVE_RESYNC_EVENT.to_string(),
        payload: None,
        source: orbital_core_base::bus_event::BusEventSource::default(),
        origin_client_id: None,
        target: crate::effects::LiveTarget::Origin,
        dispatch: None,
        ran_as_ref: None,
        op: None,
    }
}

fn resync_stream_value(now_ms: f64) -> Value {
    let frame = Value::object(orbital_core_base::value::ValueMap::from_iter([("type".into(), Value::string("resync"))]));
    resync_item().with_feed_text(frame, true, now_ms)
}

/// What a host receives: what was written, or the kernel's resync in its place, so no host chooses the recovery.
fn or_resync<T>(written: Result<T, ValueSerializeError>, id: Option<&str>, session: Option<&str>, resync: impl FnOnce() -> T) -> T {
    written.unwrap_or_else(|error| {
        tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, frame = ?id, session = ?session, %error, "live item not written; the reader reseeds");
        resync()
    })
}

impl LiveFrames {
    pub fn new(boot: &str, capacity: usize) -> Self {
        Self { boot: boot.to_string(), capacity, last: 0, sent: 0, frames: VecDeque::new(), judging: Vec::new(), lagged: false, failed: None }
    }

    /// Hold the next frame number for the judgement `slot`.
    pub(super) fn reserve(&mut self, slot: u64) {
        self.last += 1;
        self.judging.push((self.last, slot));
    }

    fn take_slot(&mut self, slot: u64) -> Option<u64> {
        let at = self.judging.iter().position(|(_, held)| *held == slot)?;
        Some(self.judging.remove(at).0)
    }

    /// The judged item of `slot`, at the number it was reserved.
    pub(super) fn fill(&mut self, slot: u64, item: LiveBroadcastItem) {
        let Some(n) = self.take_slot(slot) else { return };
        let at = self.frames.partition_point(|frame| frame.0 < n);
        self.frames.insert(at, (n, item));
        self.trim();
    }

    pub(super) fn drop_slot(&mut self, slot: u64) {
        self.take_slot(slot);
    }

    /// The session ended with judgements waiting: none fills this window any more, and a reopen resyncs.
    pub(super) fn abandon_judging(&mut self) {
        self.lagged |= !self.judging.is_empty();
        self.judging.clear();
    }

    fn trim(&mut self) {
        while self.frames.len() > self.capacity {
            if let Some((n, _)) = self.frames.pop_front() {
                if n > self.sent {
                    tracing::debug!(target: "almadar:trace:delivery", frame = n, capacity = self.capacity, reason = HopReason::WindowOverCapacity.as_str(),"unsent frame dropped");
                    self.lagged = true;
                }
            }
        }
    }

    /// Number `item` as the client's next frame. Past the capacity the oldest frame goes; one never sent marks the
    /// client lagged, and its next frame is a resync.
    pub fn admit(&mut self, item: LiveBroadcastItem) {
        self.last += 1;
        self.frames.push_back((self.last, item));
        self.trim();
    }

    /// Keeps the first failure no stream has read.
    pub(super) fn fail(&mut self, error: KernelError) {
        if self.failed.is_some() {
            tracing::debug!(target: "almadar:trace:delivery", reason = HopReason::EarlierFailureUnread.as_str(),"later failure dropped");
        }
        self.failed.get_or_insert(error);
    }

    pub(super) fn failed(&self) -> bool {
        self.failed.is_some()
    }

    pub(super) fn take_failure(&mut self) -> Option<KernelError> {
        self.failed.take()
    }

    /// The cursor of a stream `client` opens: after the frame `since` names (`<boot>-<n>`, the id of the last frame the
    /// client applied); with none, or one of another boot, after the last frame any of its streams was sent.
    pub fn resume(&mut self, client: &str, since: Option<&str>) -> u64 {
        let named = since.and_then(|since| since.rsplit_once('-')).and_then(|(boot, n)| Some((boot, n.parse::<u64>().ok()?)));
        match named {
            Some((boot, n)) if boot == self.boot && n <= self.last => {
                let oldest = self.frames.front().map_or(self.last + 1, |frame| frame.0);
                if n + 1 < oldest {
                    tracing::error!(target: orbital_core_base::logging::ns::SERVER_DATA, session = client, since = n, oldest, "session live stream resumed past its kept frames: items were dropped");
                }
                while self.frames.front().is_some_and(|frame| frame.0 <= n) {
                    self.frames.pop_front();
                }
                n
            }
            _ => self.sent,
        }
    }

    /// The first frame after `cursor` as `(id, item)`; sending it moves the sent mark and drops the frames sent long ago.
    pub fn next_after(&mut self, _client: &str, cursor: u64) -> Option<(u64, String, LiveBroadcastItem)> {
        if self.lagged {
            tracing::debug!(target: "almadar:trace:delivery", client = _client, cursor, reason = HopReason::StreamLaggedResync.as_str(), "backlog replaced by resync");
            self.lagged = false;
            let before_oldest = self.frames.front().map_or(self.last, |frame| frame.0 - 1);
            let n = cursor.max(before_oldest);
            self.sent = self.sent.max(n);
            return Some((n, format!("{}-{n}", self.boot), resync_item()));
        }
        let at = self.frames.partition_point(|frame| frame.0 <= cursor);
        let (n, item) = self.frames.get(at).cloned()?;
        if self.judging.iter().any(|(held, _)| *held > cursor && *held < n) {
            return None;
        }
        self.sent = self.sent.max(n);
        let sent = self.sent;
        while self.frames.front().is_some_and(|frame| frame.0 + SENT_KEPT <= sent) {
            self.frames.pop_front();
        }
        Some((n, format!("{}-{n}", self.boot), item))
    }

    pub fn kept(&self) -> usize {
        self.frames.len()
    }

    /// Whether a frame or a failure is held that no stream has been given.
    pub fn has_unsent(&self) -> bool {
        self.failed.is_some() || self.lagged || self.frames.back().is_some_and(|frame| frame.0 > self.sent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use orbital_core_base::effect_types::RuntimeEnvironment;

    fn kernel() -> Arc<RuntimeKernel> {
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store, crate::support::config());
        let schema = orbital_core_base::json_value::from_json_value(&serde_json::json!({
            "name": "LiveFixture", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Feeds",
                "entity": { "name": "Entry", "persistence": "runtime", "read_policy": true, "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Feed", "linkedEntity": "Entry", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }],
                "pages": []
            }]
        }))
        .expect("the program parses");
        kernel.register_schema(schema).unwrap();
        kernel
    }

    fn repeating_dispatch() -> (LiveBroadcastItem, EventResponse) {
        let mut record = orbital_core_base::value::ValueMap::default();
        record.insert("orbitals".into(), Value::array((0..2000).map(|n| Value::string(format!("orbital {n}"))).collect::<Vec<_>>()));
        let record = Value::object(record);
        let mut payload = orbital_core_base::value::ValueMap::default();
        payload.insert("program".into(), Value::array(vec![record; 400]));
        let response = EventResponse {
            emitted_events: vec![orbital_core_base::bus_event::EmittedEvent { external: None,
                event: "GUEST_CLIENT".to_string(),
                payload: Some(Value::object(payload)),
                source: Some(orbital_core_base::bus_event::BusEventSource::from_trait("GuestSession")),
            }],
            ..EventResponse::default()
        };
        let item = LiveBroadcastItem::dispatched("Guest".to_string(), "GuestSession", "GUEST_TICKED", &Value::Null, "g1", response.clone(), "tab-1");
        (item, response)
    }

    fn text_of(value: &Value) -> String {
        value.get("text").and_then(Value::as_str).expect("a stream value carries its text").to_string()
    }

    /// G-CROSS-1204: a record a dispatch item holds many times rides the live feed once, so the feed's text stays the
    /// size of what the item holds, and reads back as the plain frame.
    #[test]
    fn a_record_a_dispatch_item_holds_many_times_rides_the_feed_once_and_reads_back_plain() {
        let (item, response) = repeating_dispatch();
        let text = text_of(&item.stream_value(0.0));
        let read: serde_json::Value = orbital_core_base::json_value::program_from_json(text.as_bytes()).unwrap();
        let plain = serde_json::to_string(&read).unwrap();
        assert!(text.len() * 50 < plain.len(), "written once: {} bytes against {} plain", text.len(), plain.len());
        assert_eq!(read["type"], "dispatch");
        assert_eq!(read["orbitalName"], "Guest");
        assert_eq!(read["timestamp"], "1970-01-01T00:00:00.000Z");
        assert_eq!(read["response"], serde_json::to_value(&response).unwrap());
    }

    #[test]
    fn control_a_bus_item_that_repeats_nothing_is_the_text_the_feed_always_sent() {
        let item = LiveBroadcastItem {
            event: "SAVED".to_string(),
            payload: Some(Value::object(orbital_core_base::value::ValueMap::from_iter([("id".into(), Value::string("n1"))]))),
            source: orbital_core_base::bus_event::BusEventSource::from_trait("Saver"),
            origin_client_id: None,
            target: crate::effects::LiveTarget::Peers,
            dispatch: None,
            ran_as_ref: None,
            op: None,
        };
        let source = serde_json::to_string(&item.source).unwrap();
        assert_eq!(
            text_of(&item.stream_value(1_700_000_000_000.0)),
            format!(r#"{{"type":"bus","event":"SAVED","payload":{{"id":"n1"}},"source":{source},"timestamp":"2023-11-14T22:13:20.000Z"}}"#)
        );
    }

    /// The old feed text was `json/stringify` over the item's frame fields; a dispatch that repeats nothing is written the same.
    #[test]
    fn control_a_dispatch_item_that_repeats_nothing_is_the_text_json_stringify_wrote() {
        let response = EventResponse { success: true, ..EventResponse::default() };
        let item = LiveBroadcastItem::dispatched("Desk".to_string(), "Desk", "DONE", &Value::from(1.5), "d1", response, "tab-1");
        let Ok(Value::Object(frame)) = item.frame_value() else { panic!("an object frame") };
        let mut old = orbital_core_base::value::ValueMap::default();
        for key in ["type", "orbitalName", "request", "response"] {
            old.insert(key.into(), frame.get(key).cloned().unwrap_or(Value::Null));
        }
        old.insert("timestamp".into(), Value::string("1970-01-01T00:00:00.000Z"));
        assert_eq!(text_of(&item.stream_value(0.0)), orbital_core_base::json_value::js_json_string(&Value::object(old)));
    }

    #[test]
    fn edge_a_resync_is_written_as_a_resync_the_feed_reader_knows() {
        let text = text_of(&resync_item().stream_value(0.0));
        assert_eq!(text, r#"{"type":"resync","timestamp":"1970-01-01T00:00:00.000Z"}"#);
    }

    #[test]
    fn ending_a_session_drops_its_clients_live_window_and_no_other() {
        let kernel = kernel();
        let ana = kernel.open_live_stream("ana", None).unwrap();
        let mut ben = kernel.open_live_stream("ben", None).unwrap();
        assert_eq!(kernel.live_publish(&LiveBroadcastItem::call_message("ONE".to_string(), Value::Null, "Feed".to_string(), None)).len(), 0, "control: an item for the asking tab with no tab reaches no window");
        for client in ["ana", "ben"] {
            assert_eq!(kernel.live_publish(&item_for("ONE", client)), vec![client.to_string()]);
        }
        assert_eq!((kernel.live_kept("ana"), kernel.live_kept("ben")), (1, 1), "control: both windows hold their frame");
        drop(ana);
        // The drop only mails the end; this host thread's drain runs it.
        kernel.settle_host_work();
        assert!(kernel.session_ended("ana"));
        assert_eq!(kernel.live_kept("ana"), 0);
        assert!(kernel.live_publish(&item_for("TWO", "ana")).is_empty(), "an ended session's window is not made again by a publish");
        assert_eq!(kernel.live_kept("ana"), 0);
        assert_eq!(kernel.live_kept("ben"), 1, "control: another client keeps its own window");
        assert_eq!(ben.next(&kernel).unwrap().map(|frame| frame.item.event).as_deref(), Some("ONE"));
    }

    fn item(event: &str) -> LiveBroadcastItem {
        item_for(event, "c1")
    }

    fn item_for(event: &str, client: &str) -> LiveBroadcastItem {
        LiveBroadcastItem::call_message(event.to_string(), Value::Null, "Feed".to_string(), Some(client.to_string()))
    }

    fn sent(kernel: &RuntimeKernel, stream: &mut LiveStream) -> Option<(String, String)> {
        stream.next(kernel).unwrap().map(|frame| (frame.id, frame.item.event))
    }

    #[test]
    fn a_reserved_session_id_is_refused_a_live_stream_and_told_why() {
        let kernel = kernel();
        let refused = kernel.open_live_stream("$program", None).err();
        assert_eq!(refused.as_deref(), Some("$program: not a session id, or its asked end has not run"));
        assert!(kernel.open_live_stream("c1", None).is_ok(), "control: a viewer's id opens");
    }

    #[test]
    fn g_cross_853_a_frame_made_while_no_stream_is_open_is_sent_when_the_client_reopens() {
        let kernel = kernel();
        let _tab = kernel.open_session_stream("c1");
        let mut first = kernel.open_live_stream("c1", None).unwrap();
        kernel.live_publish(&item("ONE"));
        let (id, event) = sent(&kernel, &mut first).expect("the open stream carries it");
        assert_eq!(event, "ONE");
        drop(first);
        assert_eq!(kernel.live_publish(&item("TWO")), vec!["c1".to_string()], "the window outlives its streams");
        let mut again = kernel.open_live_stream("c1", Some(&id)).unwrap();
        assert_eq!(sent(&kernel, &mut again).map(|f| f.1).as_deref(), Some("TWO"), "the frame made while closed arrives after the reopen");
        assert!(sent(&kernel, &mut again).is_none(), "and the frame the client applied is not sent again");
    }

    #[test]
    fn a_frame_written_to_a_stream_that_was_gone_is_sent_again_after_the_frame_the_client_names() {
        let kernel = kernel();
        let _tab = kernel.open_session_stream("c1");
        let mut first = kernel.open_live_stream("c1", None).unwrap();
        kernel.live_publish(&item("ONE"));
        kernel.live_publish(&item("TWO"));
        let (applied, _) = sent(&kernel, &mut first).expect("one");
        assert_eq!(sent(&kernel, &mut first).map(|f| f.1).as_deref(), Some("TWO"), "written, never applied by the client");
        drop(first);
        let mut again = kernel.open_live_stream("c1", Some(&applied)).unwrap();
        assert_eq!(sent(&kernel, &mut again).map(|f| f.1).as_deref(), Some("TWO"));
    }

    #[test]
    fn control_a_reopen_naming_no_frame_starts_after_the_last_frame_sent() {
        let kernel = kernel();
        let _tab = kernel.open_session_stream("c1");
        let mut first = kernel.open_live_stream("c1", None).unwrap();
        kernel.live_publish(&item("ONE"));
        assert!(sent(&kernel, &mut first).is_some());
        drop(first);
        kernel.live_publish(&item("TWO"));
        let mut again = kernel.open_live_stream("c1", None).unwrap();
        assert_eq!(sent(&kernel, &mut again).map(|f| f.1).as_deref(), Some("TWO"));
        assert!(sent(&kernel, &mut again).is_none());
    }

    #[test]
    fn edge_a_frame_id_of_another_boot_resumes_like_no_id() {
        let kernel = kernel();
        let _tab = kernel.open_session_stream("c1");
        let mut first = kernel.open_live_stream("c1", None).unwrap();
        kernel.live_publish(&item("ONE"));
        assert!(sent(&kernel, &mut first).is_some());
        drop(first);
        kernel.live_publish(&item("TWO"));
        let mut again = kernel.open_live_stream("c1", Some("otherboot-7")).unwrap();
        assert_eq!(sent(&kernel, &mut again).map(|f| f.1).as_deref(), Some("TWO"));
    }

    #[test]
    fn edge_an_item_not_delivered_to_the_client_takes_no_number() {
        let kernel = kernel();
        let mut stream = kernel.open_live_stream("c1", None).unwrap();
        assert!(kernel.live_publish(&item_for("ELSEWHERE", "c2")).is_empty());
        assert_eq!(kernel.live_publish(&item("SHOWN")), vec!["c1".to_string()]);
        let (id, event) = sent(&kernel, &mut stream).expect("a frame");
        assert_eq!(event, "SHOWN");
        assert!(id.ends_with("-1"), "{id}");
    }

    #[test]
    fn a_frame_addressed_to_a_session_with_a_record_makes_its_window_and_the_window_table_makes_no_session() {
        let kernel = kernel();
        let ana = dispatch_scope::table_key(Some("ana")).unwrap();
        kernel.records.set_theme(&ana, Some("dark".into()));
        assert_eq!(kernel.live_publish(&item_for("ONE", "ana")), vec!["ana".to_string()]);
        assert_eq!(kernel.live_kept("ana"), 1);
        assert!(kernel.live_publish(&item_for("ONE", "ben")).is_empty(), "control: no record, no window");
        assert_eq!(kernel.live_kept("ben"), 0);
        assert!(!kernel.records.holds(dispatch_scope::ProcessRef::of(&dispatch_scope::table_key(Some("ben")).unwrap())), "control: and no record");
    }

    #[test]
    fn control_a_client_that_never_opened_a_stream_has_no_window() {
        let kernel = kernel();
        let _tab = kernel.open_session_stream("c1");
        assert!(kernel.live_publish(&item("ONE")).is_empty());
        assert_eq!(kernel.live_kept("c1"), 0);
    }

    #[test]
    fn edge_sent_frames_beyond_the_kept_window_are_dropped_through_the_stream() {
        let kernel = kernel();
        let mut stream = kernel.open_live_stream("c1", None).unwrap();
        for n in 0..(SENT_KEPT + 40) {
            kernel.live_publish(&item(&format!("E{n}")));
            assert!(sent(&kernel, &mut stream).is_some());
        }
        assert_eq!(kernel.live_kept("c1") as u64, SENT_KEPT);
    }

    #[test]
    fn a_stream_frame_value_carries_its_id() {
        let kernel = kernel();
        let mut stream = kernel.open_live_stream("c1", None).unwrap();
        kernel.live_publish(&item("ONE"));
        let frame = stream.next(&kernel).unwrap().unwrap();
        let Value::Object(fields) = frame.value("c1", 0.0) else { panic!("an object frame") };
        assert_eq!(fields.get("id").and_then(Value::as_str), Some(frame.id.as_str()));
        assert_eq!(fields.get("event").and_then(Value::as_str), Some("ONE"));
    }

    #[test]
    fn a_sessions_stream_carries_a_dispatch_once_as_text() {
        let response = orbital_core_base::json_value::from_json_value(&serde_json::json!({ "success": true, "states": { "Board": "shown" } })).unwrap();
        let item = LiveBroadcastItem::dispatched("Shop".into(), "Board", "GO", &Value::Null, "", response, "c1");
        let kept = item.stream_value(0.0);
        assert!(kept.get("request").is_some() && kept.get("response").is_some(), "control: a host's sink still reads both: {kept:?}");
        let Value::Object(fields) = LiveFrame { id: "b-1".into(), item }.value("c1", 0.0) else { panic!("an object frame") };
        let mut names: Vec<&str> = fields.keys().map(|key| key.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, ["id", "text", "type"]);
        let text: serde_json::Value = orbital_core_base::json_value::from_json_str(fields.get("text").and_then(Value::as_str).unwrap()).unwrap();
        assert_eq!(text["response"]["states"]["Board"], "shown", "{text}");
    }

    fn take(frames: &mut LiveFrames, cursor: &mut u64) -> Option<(String, String)> {
        let (n, id, item) = frames.next_after("c1", *cursor)?;
        *cursor = n;
        Some((id, item.event))
    }

    #[test]
    fn a_reopen_naming_the_last_applied_frame_gets_only_what_came_after_it() {
        let mut frames = LiveFrames::new("b", 16);
        frames.admit(item("ONE"));
        let mut cursor = frames.resume("c1", None);
        let (id, _) = take(&mut frames, &mut cursor).unwrap();
        frames.admit(item("TWO"));
        let mut again = frames.resume("c1", Some(&id));
        assert_eq!(take(&mut frames, &mut again).map(|f| f.1).as_deref(), Some("TWO"));
        assert!(take(&mut frames, &mut again).is_none());
    }

    #[test]
    fn control_a_window_resumed_naming_no_frame_starts_after_the_last_frame_sent() {
        let mut frames = LiveFrames::new("b", 16);
        frames.admit(item("ONE"));
        let mut cursor = frames.resume("c1", None);
        take(&mut frames, &mut cursor).unwrap();
        frames.admit(item("TWO"));
        let mut again = frames.resume("c1", None);
        assert_eq!(take(&mut frames, &mut again).map(|f| f.1).as_deref(), Some("TWO"));
    }

    #[test]
    fn edge_a_window_resumed_at_a_frame_id_of_another_boot_resumes_like_no_id() {
        let mut frames = LiveFrames::new("b", 16);
        frames.admit(item("ONE"));
        let mut cursor = frames.resume("c1", None);
        take(&mut frames, &mut cursor).unwrap();
        frames.admit(item("TWO"));
        let mut again = frames.resume("c1", Some("other-7"));
        assert_eq!(take(&mut frames, &mut again).map(|f| f.1).as_deref(), Some("TWO"));
    }

    #[test]
    fn edge_sent_frames_beyond_the_kept_window_are_dropped_and_unsent_ones_stay() {
        let mut frames = LiveFrames::new("b", 1024);
        let mut cursor = 0;
        for n in 0..(SENT_KEPT + 40) {
            frames.admit(item(&format!("E{n}")));
            assert!(take(&mut frames, &mut cursor).is_some());
        }
        assert_eq!(frames.kept() as u64, SENT_KEPT);
        frames.admit(item("UNSENT"));
        assert_eq!(frames.kept() as u64, SENT_KEPT + 1);
    }

    #[test]
    fn a_reader_5000_frames_behind_receives_one_resync_frame_then_the_kept_frames() {
        let mut frames = LiveFrames::new("b", LIVE_FRAME_CAPACITY);
        for n in 0..5000 {
            frames.admit(item(&format!("E{n}")));
        }
        let mut cursor = 0;
        let (n, id, first) = frames.next_after("c1", cursor).expect("a frame");
        assert_eq!(first.event, LIVE_RESYNC_EVENT, "the resync comes before any kept frame");
        assert_eq!(id, format!("b-{n}"));
        cursor = n;
        let mut events = Vec::new();
        while let Some((n, _, kept)) = frames.next_after("c1", cursor) {
            cursor = n;
            events.push(kept.event);
        }
        assert_eq!(events.len(), LIVE_FRAME_CAPACITY, "every kept frame follows");
        assert_eq!(events.first().map(String::as_str), Some("E904"));
        assert_eq!(events.last().map(String::as_str), Some("E4999"));
        assert!(!events.iter().any(|event| event == LIVE_RESYNC_EVENT), "and the resync is sent once");
        assert!(frames.next_after("c1", cursor).is_none());
    }

    #[test]
    fn control_a_reader_inside_the_window_receives_every_frame_and_no_resync() {
        let mut frames = LiveFrames::new("b", 16);
        for n in 0..16 {
            frames.admit(item(&format!("E{n}")));
        }
        let mut cursor = 0;
        let mut events = Vec::new();
        while let Some((n, _, kept)) = frames.next_after("c1", cursor) {
            cursor = n;
            events.push(kept.event);
        }
        assert_eq!(events, (0..16).map(|n| format!("E{n}")).collect::<Vec<_>>());
    }

    #[test]
    fn frames_made_while_the_stream_is_closed_survive_the_sessions_end_inside_the_reconnect_window() {
        let records = dispatch_scope::ProcessRecords::default();
        let mut frames = LiveFrames::new("b", 16);
        frames.admit(item("MADE_WHILE_CLOSED"));
        assert!(frames.has_unsent());
        records.keep_ended_live("c1", frames, 1_000.0);
        let mut kept = records.take_ended_live("c1", 1_000.0 + 29_999.0, 30_000.0).expect("kept inside the window");
        let cursor = kept.resume("c1", None);
        assert_eq!(kept.next_after("c1", cursor).map(|f| f.2.event).as_deref(), Some("MADE_WHILE_CLOSED"));
        assert!(records.take_ended_live("c1", 1_000.0, 30_000.0).is_none(), "adopted once");
    }

    #[test]
    fn control_frames_of_an_ended_session_are_dropped_after_the_window() {
        let records = dispatch_scope::ProcessRecords::default();
        let mut frames = LiveFrames::new("b", 16);
        frames.admit(item("LATE"));
        records.keep_ended_live("c1", frames, 1_000.0);
        assert!(records.take_ended_live("c1", 1_000.0 + 30_001.0, 30_000.0).is_none());
        let mut sent = LiveFrames::new("b", 16);
        sent.admit(item("SENT"));
        let cursor = sent.resume("c1", None);
        sent.next_after("c1", cursor);
        assert!(!sent.has_unsent(), "a session whose frames were all sent keeps none");
    }

    #[test]
    fn a_resync_frame_value_is_a_resync_typed_frame_with_its_id() {
        let mut frames = LiveFrames::new("b", 2);
        for n in 0..3 {
            frames.admit(item(&format!("E{n}")));
        }
        let (_, id, resync) = frames.next_after("c1", 0).expect("the resync");
        let Value::Object(fields) = (LiveFrame { id: id.clone(), item: resync }).value("c1", 0.0) else { panic!("an object frame") };
        assert_eq!(fields.get("type").and_then(Value::as_str), Some("resync"));
        assert_eq!(fields.get("id").and_then(Value::as_str), Some(id.as_str()));
    }

    #[test]
    fn an_unwritable_frame_becomes_the_kernels_resync_with_its_id() {
        let unwritable = Err(<ValueSerializeError as serde::ser::Error>::custom("unwritable"));
        let value = or_resync(unwritable, Some("b-7"), Some("c1"), || resync_stream_value(0.0));
        assert_eq!(value, resync_item().stream_value(0.0));
        assert_eq!(value.get("type").and_then(Value::as_str), Some("resync"));
    }

    #[test]
    fn control_a_written_frame_passes_through_unchanged() {
        let written = Value::string("frame");
        assert_eq!(or_resync(Ok(written.clone()), Some("b-7"), Some("c1"), || resync_stream_value(0.0)), written);
    }

    fn publishing_kernel() -> Arc<RuntimeKernel> {
        let kernel = kernel();
        let schema = orbital_core_base::json_value::from_json_value(&serde_json::json!({
            "name": "App", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Ui",
                "entity": { "name": "View", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "Viewer", "linkedEntity": "View", "dispatch": "client",
                    "listens": [{ "event": "PING", "triggers": "HEARD", "source": { "kind": "orbital", "orbital": "Jobs", "trait": "Worker" } }],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                        { "from": "idle", "to": "idle", "event": "PONG", "effects": [["render-ui", "main", { "type": "typography", "content": "pong" }]] },
                        { "from": "idle", "to": "idle", "event": "HEARD" }] }
                }],
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Viewer" }] }]
            }, {
                "name": "Jobs",
                "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "Worker", "linkedEntity": "Job",
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "PING", { "n": 1 }]] }] },
                    "emits": [{ "event": "PING", "scope": "external" }]
                }],
                "pages": [{ "name": "Bg", "path": "", "protocol": "boot", "traits": [{ "ref": "Worker" }] }]
            }]
        }))
        .expect("the program parses");
        kernel.register_schema(schema).unwrap();
        kernel
    }

    fn outcomes_of(kernel: &RuntimeKernel, trait_name: &str, event: &str) -> Vec<(String, ProcessEventResult)> {
        kernel.program_turn().dispatch(trait_name, None, event, Value::Null).unwrap()
    }

    /// What the host composed itself before the kernel did.
    fn composed_by_hand(kernel: &RuntimeKernel, trait_name: &str, event: &str, outcomes: &[(String, ProcessEventResult)], client: Option<&str>) -> EventResponse {
        let mut response = EventResponse::from_process_results(outcomes, trait_name, event);
        kernel.stamp_emitted_sources(&mut response);
        kernel.host_turn(client).seal_pushed(trait_name, &mut response, outcomes, client);
        response
    }

    fn written(items: &[LiveBroadcastItem]) -> serde_json::Value {
        serde_json::to_value(items).unwrap()
    }

    #[test]
    fn a_completion_publishes_the_items_the_host_composed() {
        for (trait_name, event) in [("Viewer", "PONG"), ("Worker", "GO")] {
            let (ours, theirs) = (publishing_kernel(), publishing_kernel());
            let ran = HostRan { orbital: None, trait_name, event, payload: &Value::Null, entity_id: None };
            let published = ours.completion_publish(&ran, &outcomes_of(&ours, trait_name, event), Some("tab-a"));
            let outcomes = outcomes_of(&theirs, trait_name, event);
            let response = composed_by_hand(&theirs, trait_name, event, &outcomes, Some("tab-a"));
            assert_eq!(written(&published), written(&theirs.live_items_of_completion(&ran, response, Some("tab-a"))));
            assert!(!published.is_empty(), "{trait_name} {event} publishes");
        }
    }

    /// What `tab-a` receives of a completion Ana's step deferred, once its session is `change`d before delivery: the
    /// dispatch's request payload, its `Teller` trait being of an entity no client reads.
    fn delivered_after(change: impl FnOnce(&RuntimeKernel)) -> Option<Value> {
        delivered_through(change, |item| item).request.payload
    }

    /// The JSON door a host that holds items as text releases them through.
    fn through_json(item: LiveBroadcastItem) -> LiveBroadcastItem {
        orbital_core_base::json_value::parse_deep_json(&serde_json::to_string(&item).unwrap(), "item_json").unwrap()
    }

    /// A program whose `Teller` trait is of an entity no client reads.
    fn vault() -> Arc<RuntimeKernel> {
        let kernel = kernel();
        let schema = orbital_core_base::json_value::from_json_value(&serde_json::json!({
            "name": "Vault", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Vaults",
                "entity": { "name": "Vault", "persistence": "runtime", "access_waivers": { "read_server": "read by the server's traits" }, "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Teller", "linkedEntity": "Vault", "dispatch": "client", "emits": [{ "event": "ASK" }],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "TELL", "effects": [["emit", "ASK", {}]] }] } },
                    { "name": "Mover", "linkedEntity": "Vault",
                    "listens": [{ "event": "ASK", "triggers": "MOVE", "source": { "kind": "trait", "trait": "Teller" } }],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "MOVE", "effects": [["navigate", "/ana"]] }] } }],
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Teller" }, { "ref": "Mover" }] }, { "name": "Ana", "path": "/ana", "traits": [{ "ref": "Mover" }] }]
            }]
        }))
        .expect("the program parses");
        kernel.register_schema(schema).unwrap();
        kernel
    }

    /// The dispatch `tab-a` receives of that completion, each item carried to the release by `door`, its response
    /// holding the navigation Ana's run made.
    fn delivered_through(change: impl FnOnce(&RuntimeKernel), door: impl Fn(LiveBroadcastItem) -> LiveBroadcastItem) -> crate::effects::live_push::HostDispatch {
        let kernel = vault();
        let mut stream = kernel.open_live_stream("tab-a", None).unwrap();
        kernel.host_turn(Some("tab-a")).bind_test_identity(identity("ana"));
        let outcomes = kernel.host_turn(Some("tab-a")).dispatch("Teller", None, "TELL", Value::Null).unwrap();
        change(&kernel);
        let payload = identity("ana's note");
        let ran = HostRan { orbital: None, trait_name: "Teller", event: "TELL", payload: &payload, entity_id: None };
        for item in kernel.completion_publish(&ran, &outcomes, Some("tab-a")) {
            kernel.live_release(door(item));
        }
        let item = stream.next(&kernel).unwrap().expect("the dispatch arrives").item;
        item.dispatch.expect("a dispatch item")
    }

    #[test]
    fn after_sign_out_the_tabs_next_user_is_still_sent_the_dispatch_through_the_json_door() {
        let next_user = |kernel: &RuntimeKernel| {
            kernel.host_turn(Some("tab-a")).mirror_identity(&crate::effects::frame_delta::FrameIdentity::default());
            kernel.host_turn(Some("tab-a")).bind_test_identity(identity("bea"));
        };
        let dispatch = delivered_through(next_user, through_json);
        assert_eq!(dispatch.request.payload, Some(identity("ana's note")));
        assert_eq!(dispatch.response.client_effects_by_trait.map(|effects| effects.len()), Some(1));
    }

    #[test]
    fn control_the_same_identity_is_still_causing_through_the_json_door() {
        let dispatch = delivered_through(|_| {}, through_json);
        assert_eq!(dispatch.request.payload, Some(identity("ana's note")));
        assert_eq!(dispatch.response.client_effects_by_trait.map(|effects| effects.len()), Some(1));
    }

    #[test]
    fn a_completion_response_carried_as_json_keeps_its_run_reference_on_every_item() {
        let kernel = vault();
        kernel.host_turn(Some("tab-a")).bind_test_identity(identity("ana"));
        let outcomes = kernel.host_turn(Some("tab-a")).dispatch("Teller", None, "TELL", Value::Null).unwrap();
        let mut response = composed_by_hand(&kernel, "Teller", "TELL", &outcomes, Some("tab-a"));
        let named = kernel.run_ref(&response.ran_as).expect("a signed-in run has a name");
        response.ran_as_ref = Some(named.clone().into());
        let parsed: EventResponse = orbital_core_base::json_value::parse_deep_json(&serde_json::to_string(&response).unwrap(), "response_json").unwrap();
        let ran = HostRan { orbital: None, trait_name: "Teller", event: "TELL", payload: &Value::Null, entity_id: None };
        let items = kernel.live_items_of_completion(&ran, parsed, Some("tab-a"));
        assert!(!items.is_empty());
        assert!(items.iter().all(|item| item.ran_as_ref.as_deref() == Some(named.as_str())), "{items:?}");
    }

    #[test]
    fn an_item_whose_identity_reference_is_unknown_is_still_sent_to_its_causing_client() {
        for unknown in [None, Some("0000000000000000-0".to_string())] {
            let renamed = |item: LiveBroadcastItem| LiveBroadcastItem { ran_as_ref: unknown.clone(), ..through_json(item) };
            let dispatch = delivered_through(|_| {}, renamed);
            assert_eq!(dispatch.request.payload, Some(identity("ana's note")), "{unknown:?}");
            assert_eq!(dispatch.response.client_effects_by_trait.map(|effects| effects.len()), Some(1), "{unknown:?}");
        }
    }

    fn identity(id: &str) -> Value {
        Value::object(orbital_core_base::value::ValueMap::from_iter([("id".into(), Value::string(id.to_string()))]))
    }

    // EXEC-FIELD-3: a deferred push reaches its causing client whoever it is signed in as now; only rows are judged.
    #[test]
    fn a_completion_delivered_after_a_sign_out_still_reaches_its_causing_client() {
        let signed_out = |kernel: &RuntimeKernel| kernel.host_turn(Some("tab-a")).mirror_identity(&crate::effects::frame_delta::FrameIdentity::default());
        assert_eq!(delivered_after(signed_out), Some(identity("ana's note")));
    }

    #[test]
    fn a_completion_delivered_after_another_identity_bound_still_reaches_its_causing_client() {
        assert_eq!(delivered_after(|kernel| kernel.host_turn(Some("tab-a")).bind_test_identity(identity("bea"))), Some(identity("ana's note")));
    }

    #[test]
    fn control_a_completion_delivered_to_the_same_identity_is_its_causing_clients() {
        assert_eq!(delivered_after(|_| {}), Some(identity("ana's note")));
    }

    #[test]
    fn control_a_completion_nobody_asked_for_publishes_no_dispatch() {
        let kernel = publishing_kernel();
        let ran = HostRan { orbital: None, trait_name: "Viewer", event: "PONG", payload: &Value::Null, entity_id: None };
        assert!(kernel.completion_publish(&ran, &outcomes_of(&kernel, "Viewer", "PONG"), None).iter().all(|item| item.dispatch.is_none()));
    }

    fn assigned_notes(before: bool) -> Arc<RuntimeKernel> {
        let kernel = kernel();
        let schema = orbital_core_base::json_value::from_json_value(&serde_json::json!({
            "name": "Desk", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Desk",
                "entity": { "name": "Note", "collection": "notes", "persistence": "persistent",
                    "fields": [{ "name": "id", "type": "string" }, { "name": "assignee", "type": "string" }],
                    "create_policy": true,
                    "read_policy": ["=", ["object/get", "@entity", "assignee"], "@user.id"] },
                "traits": [{
                    "name": "Notes", "linkedEntity": "Note",
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                        { "from": "idle", "to": "idle", "event": "ADD", "effects": [["persist", "create", "Note", "@payload", { "emit": { "success": "NOTE_ASSIGNED_SAVED" }, "before": before }]] }] }
                }, {
                    "name": "Board", "linkedEntity": "Note", "dispatch": "client",
                    "listens": [{ "event": "NOTE_ASSIGNED_SAVED", "triggers": "HEARD", "source": { "kind": "trait", "trait": "Notes" } }],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "HEARD" }] }
                }],
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Notes" }, { "ref": "Board" }] }]
            }]
        }))
        .expect("the program parses");
        kernel.register_schema(schema).unwrap();
        kernel
    }

    /// The payloads `bob`'s and `carol`'s tabs receive for a save of a note assigned to `bob`, in that order.
    fn payloads_of_assigned_note(before: bool) -> Vec<Option<Value>> {
        let kernel = assigned_notes(before);
        let streams: Vec<LiveStream> = ["bob", "carol"]
            .into_iter()
            .map(|viewer| {
                let stream = kernel.open_live_stream(viewer, None).expect("the viewer opens its live stream");
                kernel.host_turn(Some(viewer)).bind_test_identity(Value::object(orbital_core_base::value::ValueMap::from_iter([("id".into(), Value::string(viewer))])));
                kernel.mount_client(viewer, "Desk", ["Board"]);
                stream
            })
            .collect();
        let payload = Value::object(orbital_core_base::value::ValueMap::from_iter([("assignee".into(), Value::string("bob"))]));
        let outcomes = kernel.host_turn(Some("tab-1")).dispatch("Notes", None, "ADD", payload).unwrap();
        let mut response = EventResponse::from_process_results(&outcomes, "Notes", "ADD");
        kernel.stamp_emitted_sources(&mut response);
        let items: Vec<LiveBroadcastItem> = kernel.live_items_of(&response, Some("tab-1")).into_iter().filter(|item| item.event == "NOTE_ASSIGNED_SAVED").collect();
        assert_eq!(items.len(), 1, "{items:?}");
        kernel.live_publish(&items[0]);
        streams
            .into_iter()
            .map(|mut stream| {
                std::iter::from_fn(|| stream.next(&kernel).expect("the stream does not fail"))
                    .find(|frame| frame.item.event == "NOTE_ASSIGNED_SAVED")
                    .expect("the item arrives")
                    .item
                    .payload
            })
            .collect()
    }

    fn assignee(row: Option<&Value>) -> Option<&str> {
        row.and_then(|row| row.get("assignee")).and_then(Value::as_str)
    }

    // P5 live updates: a before: true persist's push carries { data, before }; each is a row the viewer's @read judges.
    #[test]
    fn a_before_persists_push_carries_the_written_row_only_to_a_viewer_who_may_read_it() {
        let [bob, carol]: [Option<Value>; 2] = payloads_of_assigned_note(true).try_into().expect("two viewers");
        assert_eq!(assignee(bob.as_ref().and_then(|payload| payload.get("data"))), Some("bob"));
        assert_eq!(carol.as_ref().and_then(|payload| payload.get("data")), None, "carol may not read the written row: {carol:?}");
    }

    #[test]
    fn control_a_plain_persists_push_is_judged_on_its_payload_row() {
        let [bob, carol]: [Option<Value>; 2] = payloads_of_assigned_note(false).try_into().expect("two viewers");
        assert_eq!(assignee(bob.as_ref()), Some("bob"));
        assert_eq!(carol, None, "the item arrives for carol with the row removed");
    }

    /// The live items of `Asker`'s two addressed dispatches, asked by `tab-a`, each emitting a sealed `title`: `Shared`
    /// is program-wide and a browser trait listens, so peers hear it; `Target`'s answer is the asker's.
    fn items_of_a_sealing_addressed_dispatch() -> Vec<LiveBroadcastItem> {
        let kernel = kernel();
        kernel.serve_here();
        kernel.collect_published_live();
        // Only `jws/verify` makes a `Verified`, and no row field holds one: it travels as a declared payload field.
        let jws: serde_json::Value = orbital_core_base::json_value::from_json_str(include_str!("../../../../tests/fixtures/security/jws-verify.json")).expect("the jws fixture reads");
        let verified = serde_json::json!(["jws/verify", jws["tokens"]["rs256_valid"], jws["keys"], { "issuer": "https://issuer.test", "audience": "app-1" }]);
        let sealing = |name: &str, event: &str| serde_json::json!({
            "name": name, "linkedEntity": "Note",
            "emits": [{ "event": event, "scope": "external", "payloadSchema": [{ "name": "title", "type": "Verified" }] }],
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                "events": [{ "key": "HIT", "input": true, "payloadSchema": [{ "name": "title", "type": "string" }] }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "HIT", "effects": [["let", [["v", verified]], ["emit", event, { "title": "@v" }]]] }] } });
        let ask = |target: &str| serde_json::json!(["program/dispatch", target, { "title": "the-claims" }, { "emit": { "success": "DONE", "failure": "REFUSED" } }]);
        let schema = orbital_core_base::json_value::from_json_value(&serde_json::json!({
            "name": "own", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Desk",
                "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [
                    { "name": "Asker", "linkedEntity": "Note", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                        { "from": "idle", "to": "idle", "event": "GO", "effects": [ask("Desk.Shared.HIT"), ask("Desk.Target.HIT")] },
                        { "from": "idle", "to": "idle", "event": "DONE" },
                        { "from": "idle", "to": "idle", "event": "REFUSED" }] } },
                    sealing("Target", "SEALED"),
                    sealing("Shared", "NOTE_SAVED"),
                    { "name": "Viewer", "linkedEntity": "Note", "dispatch": "client",
                      "listens": [{ "event": "NOTE_SAVED", "triggers": "HEARD", "source": { "kind": "trait", "trait": "Shared" } }],
                      "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "HEARD" }] } }],
                "pages": [
                    { "name": "Home", "path": "/", "traits": [{ "ref": "Asker" }, { "ref": "Target" }, { "ref": "Viewer" }] },
                    { "name": "Bg", "path": "", "protocol": "boot", "traits": [{ "ref": "Shared" }] }]
            }]
        }))
        .expect("the program parses");
        kernel.register_schema(schema).unwrap();
        kernel.host_turn(Some("tab-a")).dispatch("Asker", None, "GO", Value::Null).unwrap();
        kernel.take_published_live()
    }

    #[test]
    fn an_addressed_dispatch_of_a_program_wide_trait_answers_the_asker_alone_and_sealed() {
        let items = items_of_a_sealing_addressed_dispatch();
        let heard: Vec<_> = items.iter().filter(|item| item.event == "NOTE_SAVED" && item.dispatch.is_none()).collect();
        assert_eq!(heard.iter().map(|item| (item.target, item.origin_client_id.as_deref())).collect::<Vec<_>>(), [(crate::effects::LiveTarget::Origin, Some("tab-a"))]);
        let title = heard[0].payload.as_ref().and_then(|payload| payload.get("title")).expect("the answer carries the field");
        assert_eq!(title.get("sealed").and_then(Value::as_str), Some("Verified"), "{heard:?}");
    }

    #[test]
    fn control_an_addressed_dispatch_hands_the_asker_no_sealed_field() {
        let items = items_of_a_sealing_addressed_dispatch();
        let own = items.iter().find(|item| item.dispatch.as_ref().is_some_and(|d| d.request.target_trait.as_deref() == Some("Target"))).expect("the asking tab's dispatch");
        assert_eq!(own.origin_client_id.as_deref(), Some("tab-a"));
        let response = &own.dispatch.as_ref().expect("the dispatch").response;
        let heard = response.emitted_events.iter().find(|emitted| emitted.event == "SEALED").expect("the emit the asker hears");
        let title = heard.payload.as_ref().and_then(|payload| payload.get("title")).expect("the emit carries the field");
        assert_eq!(title.get("sealed").and_then(Value::as_str), Some("Verified"), "{heard:?}");
    }

    /// An unstamped response persisting a `Target` row whose `title` the contract declares as `title_type`.
    fn unstamped_save(title_type: &str) -> (Arc<RuntimeKernel>, EventResponse) {
        let kernel = kernel();
        let schema = orbital_core_base::json_value::from_json_value(&serde_json::json!({
            "name": "own", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Desk",
                "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
                "traits": [{ "name": "Target", "linkedEntity": "Note",
                    "emits": [{ "event": "NOTE_SAVED", "payloadSchema": [{ "name": "title", "type": title_type }] }],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "HIT" }] } }],
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Target" }] }]
            }]
        }))
        .expect("the program parses");
        kernel.register_schema(schema).unwrap();
        let mut source = orbital_core_base::bus_event::BusEventSource::from_trait("Target");
        source.persist_success = Some(true);
        let response = EventResponse {
            emitted_events: vec![orbital_core_base::bus_event::EmittedEvent { external: None,
                event: "NOTE_SAVED".to_string(),
                payload: Some(Value::object(orbital_core_base::value::ValueMap::from_iter([("title".into(), Value::string("the-claims"))]))),
                source: Some(source),
            }],
            ..EventResponse::default()
        };
        (kernel, response)
    }

    fn sealed_title(item: &LiveBroadcastItem) -> Option<&str> {
        item.payload.as_ref()?.get("title")?.get("sealed")?.as_str()
    }

    #[test]
    fn the_live_items_of_an_unstamped_response_hand_a_peer_no_sealed_field() {
        let (kernel, response) = unstamped_save("Verified");
        let items = kernel.live_items_of(&response, Some("tab-1"));
        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(sealed_title(&items[0]), Some("Verified"), "{items:?}");
    }

    #[test]
    fn control_the_live_items_of_an_unsealed_field_carry_it_as_written() {
        let (kernel, response) = unstamped_save("string");
        let items = kernel.live_items_of(&response, Some("tab-1"));
        assert_eq!(items[0].payload.as_ref().and_then(|payload| payload.get("title")).and_then(Value::as_str), Some("the-claims"), "{items:?}");
    }

    #[test]
    fn a_completions_items_of_an_unstamped_response_hand_a_peer_no_sealed_field() {
        let (kernel, response) = unstamped_save("Verified");
        let ran = HostRan { orbital: None, trait_name: "Target", event: "HIT", payload: &Value::Null, entity_id: None };
        let items = kernel.live_items_of_completion(&ran, response, None);
        let peer = items.iter().find(|item| item.event == "NOTE_SAVED").expect("the peers' item");
        assert_eq!(sealed_title(peer), Some("Verified"), "{items:?}");
    }

    fn peers_item(event: &str) -> LiveBroadcastItem {
        LiveBroadcastItem { target: crate::effects::LiveTarget::Peers, ..item_for(event, "c1") }
    }

    fn event_of(value: Option<Value>) -> Option<String> {
        value.and_then(|value| value.get("event").and_then(Value::as_str).map(str::to_string))
    }

    #[test]
    fn an_anonymous_stream_hears_no_pushed_emit_and_no_origin_item() {
        let kernel = kernel();
        let mut stream = kernel.open_anonymous_live_stream();
        kernel.live_publish(&item("MINE"));
        kernel.live_publish(&peers_item("SHARED"));
        assert_eq!(event_of(stream.next(&kernel).unwrap()), None);
    }

    #[test]
    fn edge_an_anonymous_stream_that_lagged_reads_one_resync_and_no_backlog() {
        let kernel = kernel();
        let mut stream = kernel.open_anonymous_live_stream();
        for n in 0..(LIVE_FRAME_CAPACITY + 8) {
            kernel.live_publish(&peers_item(&format!("E{n}")));
        }
        let first = stream.next(&kernel).unwrap().expect("a frame");
        assert_eq!(first.get("type").and_then(Value::as_str), Some("resync"));
        assert!(stream.next(&kernel).unwrap().is_none());
        kernel.live_publish(&peers_item("NEXT"));
        assert_eq!(event_of(stream.next(&kernel).unwrap()), None);
    }

    struct UnreadableStore;

    impl EntitySource for UnreadableStore {
        fn read(&self, _: &str, _: &str) -> Result<Arc<Value>, String> {
            Err("store down".to_string())
        }
        fn write(&self, _: &str, _: &str, _: &Value) -> Result<Value, String> {
            Err("store down".to_string())
        }
        fn create(&self, _: &str, _: &Value) -> Result<Value, String> {
            Err("store down".to_string())
        }
        fn delete(&self, _: &str, _: &str) -> Result<(), String> {
            Err("store down".to_string())
        }
        fn clear(&self) -> Result<(), String> { Ok(()) }
        fn count(&self) -> Result<usize, String> {
            Err("store down".to_string())
        }
        fn list(&self, _: &str) -> Result<Vec<Arc<Value>>, String> {
            Err("store down".to_string())
        }
    }

    /// A kernel whose identity rows cannot be read.
    fn unreadable_identity_kernel() -> Arc<RuntimeKernel> {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(UnreadableStore) as Arc<dyn EntitySource>, crate::support::config());
        let schema = orbital_core_base::json_value::from_json_value(&serde_json::json!({
            "name": "App", "typeContractVersion": 1,
            "orbitals": [{
                "name": "People",
                "entity": { "name": "Person", "identity": true, "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "fields": [{ "name": "id", "type": "string" }] },
                "traits": [
                    { "name": "Feed", "linkedEntity": "Person", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] }, "emits": [{ "event": "SHARED", "scope": "external" }] },
                    { "name": "Reader", "linkedEntity": "Person", "dispatch": "client",
                      "listens": [{ "event": "SHARED", "triggers": "HEARD", "source": { "kind": "trait", "trait": "Feed" } }],
                      "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "HEARD" }] } }
                ], "pages": []
            }]
        }))
        .expect("the program parses");
        kernel.register_schema(schema).unwrap();
        kernel
    }

    /// `SHARED` as `Feed` of `People` stamps it: a listen naming a trait hears only its own orbital's.
    fn shared_from_people() -> LiveBroadcastItem {
        let mut item = peers_item("SHARED");
        item.source.orbital = Some("People".to_string());
        item
    }

    #[test]
    fn a_named_stream_whose_viewer_cannot_be_read_is_an_error_not_a_dropped_item() {
        let kernel = unreadable_identity_kernel();
        let mut stream = kernel.open_live_stream("ben", None).expect("ben opens its live stream");
        kernel.mount_client("ben", "People", ["Reader"]);
        let ben = dispatch_scope::table_key(Some("ben")).expect("ben's session");
        kernel.records.set_identity(&ben, identity_session::IdentityBinding::Subject { subject: "u1".into(), user: None });
        assert_eq!(kernel.live_publish(&shared_from_people()), ["ben"], "the host is told to read the stream");
        assert!(stream.next(&kernel).is_err(), "a viewer that cannot be read is told, never a dropped item");
        assert!(stream.next(&kernel).unwrap().is_none(), "the failure is told once");
    }

    #[test]
    fn control_a_named_stream_whose_viewer_is_read_receives_the_item() {
        let kernel = unreadable_identity_kernel();
        let mut stream = kernel.open_live_stream("ben", None).expect("ben opens its live stream");
        kernel.mount_client("ben", "People", ["Reader"]);
        assert_eq!(kernel.live_publish(&shared_from_people()), ["ben"]);
        assert_eq!(stream.next(&kernel).unwrap().map(|frame| frame.item.event).as_deref(), Some("SHARED"));
    }

    #[test]
    fn an_anonymous_stream_never_reads_the_program_sessions_identity() {
        let kernel = unreadable_identity_kernel();
        let mut stream = kernel.open_anonymous_live_stream();
        kernel.live_publish(&peers_item("SHARED"));
        let program = dispatch_scope::table_key(None).expect("the program session");
        kernel.records.set_identity(&program, identity_session::IdentityBinding::Subject { subject: "u1".into(), user: None });
        assert!(stream.next(&kernel).expect("no identity row is read for it (EXEC-SEED-5)").is_none(), "a connection naming no client hears no pushed emit");
    }

    /// `ben`'s run, whose start read of its identity row failed; `Mine` rows are read by `@user.id`, `Team` rows by a
    /// field of the viewer's row.
    fn unread_run() -> (Arc<RuntimeKernel>, RunViewer) {
        let kernel = unreadable_identity_kernel();
        kernel
            .build_program(|next, _| {
                let policies = Arc::make_mut(&mut next.entity_policies);
                let ruled = |rule: serde_json::Value| crate::entity_access::EntityAccessPolicies {
                    read: Some(crate::entity_access::Policy::new(orbital_core_base::json_value::from_json_value(&rule).unwrap())),
                    ..Default::default()
                };
                policies.insert("Mine".into(), ruled(serde_json::json!(["=", ["object/get", "@entity", "owner"], "@user.id"])));
                policies.insert("Team".into(), ruled(serde_json::json!(["=", ["object/get", "@entity", "role"], "@user.role"])));
                Ok(true)
            })
            .unwrap();
        let ben = dispatch_scope::table_key(Some("ben")).expect("ben's session");
        kernel.records.set_identity(&ben, identity_session::IdentityBinding::Subject { subject: "u1".into(), user: None });
        let run = {
            let turn = kernel.host_turn(Some("ben"));
            let viewer: Arc<str> = Arc::from("ben");
            let run = turn.starting_identity(Some(&viewer));
            let _entered = turn.enter_run_identity(Arc::clone(&run));
            assert!(turn.read_viewer_row(&kernel.io).is_ok(), "the run goes on");
            run
        };
        (kernel, RunViewer::of(Some(run)))
    }

    fn unread_rows() -> Vec<Value> {
        orbital_core_base::json_value::from_json_value(&serde_json::json!([{ "id": "1", "owner": "u1", "role": "admin" }, { "id": "2", "owner": "u2", "role": "admin" }])).unwrap()
    }

    fn unread_answer(entity: Option<&str>) -> Result<EventResponse, KernelError> {
        let (kernel, ran_as) = unread_run();
        let data = entity.map(|entity| [(entity.to_string(), unread_rows())].into_iter().collect());
        kernel.judged_answer(EventResponse { success: true, data, ran_as, ..Default::default() }, Some("ben"), None)
    }

    #[test]
    fn an_unread_runs_answer_with_no_row_to_judge_is_delivered() {
        assert!(unread_answer(None).expect("nothing needs the viewer's row").success);
    }

    #[test]
    fn an_unread_runs_row_judged_by_the_viewers_row_fails_the_answer_with_the_fixed_message() {
        let error = unread_answer(Some("Team")).map(|_| ()).expect_err("the rule needs the viewer's row").to_string();
        assert!(error.contains("the row read failed") && !error.contains("store down"), "{error}");
    }

    #[test]
    fn an_unread_runs_rows_judged_by_the_subject_id_alone_are_judged() {
        let answered = unread_answer(Some("Mine")).expect("the subject id is known without the row");
        assert_eq!(answered.data.and_then(|data| data.get("Mine").cloned()), Some(vec![unread_rows()[0].clone()]));
    }

    /// The causing client's stream item of that run, holding the first row of `entity`.
    fn unread_item(entity: &str) -> Result<Option<LiveBroadcastItem>, KernelError> {
        let (kernel, ran_as) = unread_run();
        let mut item = item_for("SHARED", "ben");
        item.ran_as_ref = kernel.run_ref(&ran_as);
        item.source.rows = Some(orbital_core_base::bus_event::RowTag::Entity(entity.into()));
        item.payload = Some(unread_rows()[0].clone());
        kernel.live_item_to(&item, "ben")
    }

    #[test]
    fn an_unread_runs_stream_item_is_judged_as_its_answer_is() {
        let delivered = unread_item("Mine").expect("the subject id is enough").expect("the causing client's item");
        assert_eq!(delivered.payload, Some(unread_rows()[0].clone()));
        let error = unread_item("Team").map(|_| ()).expect_err("the rule needs the viewer's row").to_string();
        assert!(error.contains("the row read failed") && !error.contains("store down"), "{error}");
    }

    /// `Secret` rows are read by their owner, `Open` rows by all, `Broken`'s rule cannot be judged; `Lister` declares
    /// its `LISTED` rows as `Secret`.
    fn ruled_kernel() -> Arc<RuntimeKernel> {
        let kernel = kernel();
        let schema = orbital_core_base::json_value::from_json_value(&serde_json::json!({
            "name": "Vault", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Vault",
                "entity": { "name": "Secret", "persistence": "runtime", "read_policy": ["=", ["object/get", "@entity", "owner"], "@user.id"], "fields": [{ "name": "id", "type": "string" }, { "name": "owner", "type": "string" }] },
                "traits": [{ "name": "Lister", "linkedEntity": "Secret",
                    "emits": [{ "event": "LISTED", "payloadSchema": [{ "name": "rows", "type": "[object]", "entity": "Secret" }] }],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } },
                    { "name": "Watcher", "linkedEntity": "Secret", "dispatch": "client",
                      "listens": [
                          { "event": "SAVED", "triggers": "HEARD", "source": { "kind": "trait", "trait": "Lister" } },
                          { "event": "LISTED", "triggers": "HEARD", "source": { "kind": "trait", "trait": "Lister" } }],
                      "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "HEARD" }] } }],
                "pages": []
            }]
        }))
        .expect("the program parses");
        kernel.register_schema(schema).unwrap();
        kernel
            .build_program(|next, _| {
                let policies = Arc::make_mut(&mut next.entity_policies);
                let ruled = |rule: serde_json::Value| crate::entity_access::EntityAccessPolicies {
                    read: Some(crate::entity_access::Policy::new(orbital_core_base::json_value::from_json_value(&rule).unwrap())),
                    ..Default::default()
                };
                policies.insert("Open".into(), ruled(serde_json::json!(true)));
                policies.insert("Broken".into(), ruled(serde_json::json!(["+", 1, 1])));
                Ok(true)
            })
            .unwrap();
        kernel
    }

    fn signed_in(kernel: &RuntimeKernel, client: &str) -> LiveStream {
        let stream = kernel.open_live_stream(client, None).expect("the viewer opens its live stream");
        kernel.host_turn(Some(client)).bind_test_identity(Value::object(orbital_core_base::value::ValueMap::from_iter([("id".into(), Value::string(client))])));
        kernel.mount_client(client, "Vault", ["Watcher"]);
        stream
    }

    fn json(value: serde_json::Value) -> Value {
        orbital_core_base::json_value::from_json_value(&value).unwrap()
    }

    fn row_of(owner: &str) -> serde_json::Value {
        serde_json::json!({ "id": owner, "owner": owner })
    }

    fn lister() -> BusEventSource {
        BusEventSource { orbital: Some("Vault".to_string()), ..BusEventSource::from_trait("Lister") }
    }

    fn saved(entity: &str, owner: &str, target: crate::effects::LiveTarget) -> LiveBroadcastItem {
        let mut source = lister();
        source.rows = Some(orbital_core_base::bus_event::RowTag::Entity(entity.into()));
        LiveBroadcastItem { event: "SAVED".to_string(), payload: Some(json(row_of(owner))), source, origin_client_id: Some("writer".to_string()), target, dispatch: None, ran_as_ref: None, op: None }
    }

    fn listed(target: crate::effects::LiveTarget, origin: &str) -> LiveBroadcastItem {
        LiveBroadcastItem {
            event: "LISTED".to_string(),
            payload: Some(json(serde_json::json!({ "rows": [row_of("bob"), row_of("carol")] }))),
            source: lister(),
            origin_client_id: Some(origin.to_string()),
            target,
            dispatch: None,
            ran_as_ref: None,
            op: None,
        }
    }

    fn payload_of(kernel: &RuntimeKernel, stream: &mut LiveStream) -> Option<Value> {
        stream.next(kernel).unwrap().expect("the item arrives").item.payload
    }

    #[test]
    fn a_peers_persisted_row_it_may_not_read_arrives_without_the_row_and_the_owner_gets_it() {
        let kernel = ruled_kernel();
        let mut bob = signed_in(&kernel, "bob");
        let mut carol = signed_in(&kernel, "carol");
        kernel.live_publish(&saved("Secret", "bob", crate::effects::LiveTarget::Peers));
        assert_eq!(payload_of(&kernel, &mut carol), None);
        assert_eq!(payload_of(&kernel, &mut bob), Some(json(row_of("bob"))), "control: the owner's row stays");
    }

    #[test]
    fn a_listed_payload_loses_the_refused_rows_for_a_peer_and_for_the_origin() {
        for (target, origin) in [(crate::effects::LiveTarget::Peers, "writer"), (crate::effects::LiveTarget::Origin, "carol")] {
            let kernel = ruled_kernel();
            let mut carol = signed_in(&kernel, "carol");
            kernel.live_publish(&listed(target, origin));
            assert_eq!(payload_of(&kernel, &mut carol), Some(json(serde_json::json!({ "rows": [row_of("carol")] }))), "{target:?}");
        }
    }

    #[test]
    fn an_anonymous_stream_is_pushed_no_row_at_all() {
        let kernel = ruled_kernel();
        let mut stream = kernel.open_anonymous_live_stream();
        kernel.live_publish(&saved("Secret", "bob", crate::effects::LiveTarget::Peers));
        kernel.live_publish(&saved("Open", "bob", crate::effects::LiveTarget::Peers));
        assert_eq!(stream.next(&kernel).unwrap(), None);
    }

    fn hidden_answer(policy: crate::entity_access::EntityAccessPolicies, client: Option<&str>) -> Vec<Value> {
        let kernel = ruled_kernel();
        kernel
            .build_program(|next, _| {
                Arc::make_mut(&mut next.entity_policies).insert("Hidden".into(), policy);
                Ok(true)
            })
            .unwrap();
        let data = [("Hidden".to_string(), vec![json(row_of("bob"))])].into_iter().collect();
        let response = EventResponse { success: true, data: Some(data), ..Default::default() };
        let answered = kernel.answer_for(response, client, RequestCaller::default()).expect("the answer is judged");
        answered.data.and_then(|data| data.get("Hidden").cloned()).unwrap_or_default()
    }

    #[test]
    fn c48_the_programs_own_answer_is_judged_by_read_server() {
        let policy = crate::entity_access::EntityAccessPolicies { read_server: Some("internal".into()), ..Default::default() };
        assert_eq!(hidden_answer(policy, None), Vec::<Value>::new());
    }

    #[test]
    fn control_c48_a_policy_naming_the_program_keeps_its_rows() {
        let rule = orbital_core_base::json_value::from_json_value(&serde_json::json!(["=", "@user.program", true])).unwrap();
        let policy = crate::entity_access::EntityAccessPolicies { read: Some(crate::entity_access::Policy::new(rule)), ..Default::default() };
        assert_eq!(hidden_answer(policy, None), vec![json(row_of("bob"))]);
    }

    /// `Board` listens, in the browser, to the boot trait `Worker`'s `PING`; `Painter` subscribes to the route trait
    /// `Sender`'s `PING` by a pattern prop alone.
    fn delivery_kernel() -> Arc<RuntimeKernel> {
        let kernel = kernel();
        let states = serde_json::json!([{ "name": "idle", "isInitial": true }]);
        let schema = orbital_core_base::json_value::from_json_value(&serde_json::json!({
            "name": "Delivery", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Ui",
                "entity": { "name": "View", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [
                    { "name": "Board", "linkedEntity": "View", "dispatch": "client",
                      "listens": [{ "event": "PING", "triggers": "HEARD", "source": { "kind": "trait", "trait": "Worker" } }],
                      "stateMachine": { "states": states, "transitions": [{ "from": "idle", "to": "idle", "event": "HEARD" }] } },
                    { "name": "Painter", "linkedEntity": "View", "dispatch": "client",
                      "stateMachine": { "states": states, "transitions": [{ "from": "idle", "to": "idle", "event": "PAINT", "effects": [["render-ui", "main", { "type": "code-block", "code": "x", "onMotion": "PING" }]] }] } },
                    { "name": "Sender", "linkedEntity": "View", "emits": [{ "event": "PING", "scope": "external" }],
                      "stateMachine": { "states": states, "transitions": [] } },
                    { "name": "Worker", "linkedEntity": "View", "emits": [{ "event": "PING", "scope": "external" }, { "event": "NOTE_SAVED", "scope": "external" }],
                      "stateMachine": { "states": states, "transitions": [] } }],
                "pages": [
                    { "name": "Home", "path": "/", "traits": [{ "ref": "Board" }, { "ref": "Painter" }] },
                    { "name": "Send", "path": "/send", "traits": [{ "ref": "Sender" }] },
                    { "name": "Bg", "path": "", "protocol": "boot", "traits": [{ "ref": "Worker" }] }]
            }]
        }))
        .expect("the program parses");
        kernel.register_schema(schema).unwrap();
        kernel
    }

    fn reaches(mounted: &str, emitter: &str, event: &str, target: crate::effects::LiveTarget) -> bool {
        let kernel = delivery_kernel();
        let _stream = kernel.open_live_stream("tab-b", None).unwrap();
        kernel.mount_client("tab-b", "Ui", [mounted]);
        let origin = if target == crate::effects::LiveTarget::Peers { "tab-a" } else { "tab-b" };
        let item = LiveBroadcastItem {
            event: event.to_string(),
            payload: None,
            source: BusEventSource { orbital: Some("Ui".to_string()), ..BusEventSource::from_trait(emitter) },
            origin_client_id: Some(origin.to_string()),
            target,
            dispatch: None,
            ran_as_ref: None,
            op: None,
        };
        kernel.live_item_to(&item, "tab-b").unwrap().is_some()
    }

    #[test]
    fn a_persist_success_reaches_no_peer_whose_page_mounts_no_listener() {
        assert!(!reaches("Painter", "Worker", "NOTE_SAVED", crate::effects::LiveTarget::Peers));
    }

    #[test]
    fn a_boot_emit_is_not_pushed_to_a_peer_that_only_mounted_the_emitter() {
        assert!(!reaches("Worker", "Worker", "PING", crate::effects::LiveTarget::Peers));
    }

    #[test]
    fn control_a_peer_whose_mounted_trait_listens_off_the_emitters_page_receives_it() {
        assert!(reaches("Board", "Worker", "PING", crate::effects::LiveTarget::Peers));
    }

    #[test]
    fn a_literal_event_subscription_prop_is_a_listen_of_the_mounting_trait() {
        assert!(reaches("Painter", "Sender", "PING", crate::effects::LiveTarget::Peers));
    }

    #[test]
    fn a_boot_emit_nobody_listens_to_reaches_no_client_and_not_its_asker() {
        assert!(!reaches("Painter", "Worker", "NOTE_SAVED", crate::effects::LiveTarget::Origin));
        assert!(!reaches("Painter", "Worker", "NOTE_SAVED", crate::effects::LiveTarget::Peers));
    }

    #[test]
    fn control_the_asker_receives_a_boot_emit_its_page_listens_to() {
        assert!(reaches("Board", "Worker", "PING", crate::effects::LiveTarget::Origin));
    }

    #[test]
    fn control_the_asker_receives_its_own_mounted_route_traits_emit() {
        assert!(reaches("Sender", "Sender", "PING", crate::effects::LiveTarget::Origin));
    }

    /// `Speaker` emits `SAID` on `GO`; `Hearer` listens to it in the browser, `Deaf` does not. `Speaker` is on a route
    /// page (a session trait), or on a `boot` page (program-wide) when `boot`.
    fn talk_kernel(boot: bool) -> Arc<RuntimeKernel> {
        let kernel = kernel();
        let say = if boot {
            serde_json::json!({ "name": "Say", "path": "", "protocol": "boot", "traits": [{ "ref": "Speaker" }] })
        } else {
            serde_json::json!({ "name": "Say", "path": "/say", "traits": [{ "ref": "Speaker" }] })
        };
        let states = serde_json::json!([{ "name": "idle", "isInitial": true }]);
        let schema = orbital_core_base::json_value::from_json_value(&serde_json::json!({
            "name": "Talk", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Room",
                "entity": { "name": "Line", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [
                    { "name": "Speaker", "linkedEntity": "Line", "emits": [{ "event": "SAID", "scope": "external" }],
                      "stateMachine": { "states": states, "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "SAID", { "n": 1 }]] }] } },
                    { "name": "Hearer", "linkedEntity": "Line", "dispatch": "client",
                      "listens": [{ "event": "SAID", "triggers": "HEARD", "source": { "kind": "trait", "trait": "Speaker" } }],
                      "stateMachine": { "states": states, "transitions": [{ "from": "idle", "to": "idle", "event": "HEARD" }] } },
                    { "name": "Deaf", "linkedEntity": "Line", "dispatch": "client",
                      "stateMachine": { "states": states, "transitions": [] } }],
                "pages": [say, { "name": "Home", "path": "/", "traits": [{ "ref": "Hearer" }, { "ref": "Deaf" }] }]
            }]
        }))
        .expect("the program parses");
        kernel.register_schema(schema).unwrap();
        kernel
    }

    /// `tab-a`'s step of `Speaker`.
    fn said_by_tab_a(kernel: &RuntimeKernel) -> EventResponse {
        let outcomes = kernel.host_turn(Some("tab-a")).dispatch("Speaker", None, "GO", Value::Null).unwrap();
        EventResponse::from_process_results(&outcomes, "Speaker", "GO")
    }

    /// What `tab-b`, mounting `mounted`, is sent of `items`.
    fn sent_to_tab_b(kernel: &RuntimeKernel, mounted: &str, items: impl FnOnce() -> Vec<LiveBroadcastItem>) -> Option<String> {
        let mut stream = kernel.open_live_stream("tab-b", None).unwrap();
        kernel.mount_client("tab-b", "Room", [mounted]);
        for item in items() {
            kernel.live_publish(&item);
        }
        stream.next(kernel).unwrap().map(|frame| frame.item.event)
    }

    /// What `tab-b`, mounting `mounted`, is sent after `tab-a`'s step of `Speaker` emits `SAID`.
    fn said_to_a_peer_mounting(boot: bool, mounted: &str) -> Option<String> {
        let kernel = talk_kernel(boot);
        sent_to_tab_b(&kernel, mounted, || kernel.live_items_of(&said_by_tab_a(&kernel), Some("tab-a")))
    }

    #[test]
    fn a_session_traits_server_emit_makes_no_item_for_another_connection() {
        let kernel = talk_kernel(false);
        let items = kernel.live_items_of(&said_by_tab_a(&kernel), Some("tab-a"));
        assert!(items.is_empty(), "{items:?}");
        assert_eq!(said_to_a_peer_mounting(false, "Hearer"), None);
    }

    #[test]
    fn a_boot_page_traits_answer_to_one_person_reaches_no_listening_peer() {
        assert_eq!(said_to_a_peer_mounting(true, "Hearer"), None);
    }

    #[test]
    fn control_a_boot_page_traits_step_nobody_asked_for_reaches_a_listening_page() {
        let kernel = talk_kernel(true);
        let outcomes = kernel.host_turn(None).dispatch("Speaker", None, "GO", Value::Null).unwrap();
        let said = EventResponse::from_process_results(&outcomes, "Speaker", "GO");
        assert_eq!(sent_to_tab_b(&kernel, "Hearer", || kernel.live_items_of(&said, None)).as_deref(), Some("SAID"));
    }

    #[test]
    fn a_mailed_messages_emit_reaches_the_host_that_sends_live_items() {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, crate::support::config());
        kernel.serve_here();
        kernel.collect_published_live();
        let schema = orbital_core_base::json_value::from_json_value(&serde_json::json!({
            "name": "own", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Desk",
                "osGrants": { "proc": [{ "target": "mailbox", "kinds": ["post"] }] },
                "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [
                    { "name": "Poster", "linkedEntity": "Note", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                        { "from": "idle", "to": "idle", "event": "GO", "effects": [["proc/submit", [{ "post": { "id": "program", "trait": "Painter", "message": { "event": "PING", "payload": {} } } }]]] }] } },
                    { "name": "Painter", "linkedEntity": "Note", "emits": [{ "event": "PINGED", "scope": "external" }],
                      "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "PING", "effects": [["emit", "PINGED", {}]] }] } },
                    { "name": "Viewer", "linkedEntity": "Note", "dispatch": "client",
                      "listens": [{ "event": "PINGED", "triggers": "HEARD", "source": { "kind": "trait", "trait": "Painter" } }],
                      "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "HEARD" }] } }],
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Poster" }, { "ref": "Viewer" }] },
                    { "name": "Bg", "path": "", "protocol": "boot", "traits": [{ "ref": "Painter" }] }]
            }]
        }))
        .expect("the program parses");
        kernel.register_schema(schema).unwrap();
        kernel.host_turn(Some("tab-a")).dispatch("Poster", None, "GO", Value::Null).unwrap();
        kernel.settle_host_work();
        let items = kernel.take_published_live();
        assert!(items.iter().any(|item| item.event == "PINGED"), "{items:?}");
    }

    #[test]
    fn control_a_boot_page_traits_emit_reaches_no_peer_that_does_not_listen() {
        assert_eq!(said_to_a_peer_mounting(true, "Deaf"), None);
    }

    #[test]
    fn a_session_traits_completion_emit_makes_no_item_for_another_connection() {
        let kernel = talk_kernel(false);
        let ran = HostRan { orbital: None, trait_name: "Speaker", event: "GO", payload: &Value::Null, entity_id: None };
        let items = kernel.live_items_of_completion(&ran, said_by_tab_a(&kernel), Some("tab-a"));
        assert!(items.iter().any(|item| item.dispatch.is_some()), "the asking tab is sent the completion: {items:?}");
        assert!(items.iter().all(|item| item.dispatch.is_some() && item.target == crate::effects::LiveTarget::Origin), "{items:?}");
    }

    #[test]
    fn a_session_traits_emit_from_a_step_its_connection_did_not_ask_goes_to_that_session_alone() {
        let kernel = talk_kernel(false);
        let items = kernel.live_items_stepped_in(&said_by_tab_a(&kernel), None, Some("tab-a"));
        let sent: Vec<_> = items.iter().map(|item| (item.event.as_str(), item.target, item.origin_client_id.as_deref())).collect();
        assert_eq!(sent, [("SAID", crate::effects::LiveTarget::Origin, Some("tab-a"))]);
        assert_eq!(sent_to_tab_b(&kernel, "Hearer", || items), None);
    }

    #[test]
    fn a_client_less_requests_session_traits_emit_makes_no_item_for_another_connection() {
        let kernel = talk_kernel(false);
        let items = kernel.live_items_stepped_in(&said_by_tab_a(&kernel), None, None);
        assert!(items.is_empty(), "{items:?}");
    }

    #[test]
    fn control_a_step_no_session_made_sends_a_session_class_traits_emit_to_the_peers() {
        let kernel = talk_kernel(false);
        let outcomes = kernel.program_turn().dispatch("Speaker", None, "GO", Value::Null).unwrap();
        let response = EventResponse::from_process_results(&outcomes, "Speaker", "GO");
        let items = kernel.live_items_stepped_in(&response, None, None);
        let sent: Vec<_> = items.iter().map(|item| (item.event.as_str(), item.target, item.origin_client_id.as_deref())).collect();
        assert_eq!(sent, [("SAID", crate::effects::LiveTarget::Peers, None)]);
        assert_eq!(sent_to_tab_b(&kernel, "Hearer", || items).as_deref(), Some("SAID"));
    }

    #[test]
    fn control_a_session_traits_persisted_row_still_reaches_a_peer() {
        let kernel = talk_kernel(false);
        let mut response = said_by_tab_a(&kernel);
        kernel.stamp_emitted_sources(&mut response);
        response.emitted_events[0].source.as_mut().unwrap().persist_success = Some(true);
        let items = kernel.live_items_of(&response, Some("tab-a"));
        let sent: Vec<_> = items.iter().map(|item| (item.event.as_str(), item.target)).collect();
        assert_eq!(sent, [("SAID", crate::effects::LiveTarget::Peers)]);
        assert_eq!(sent_to_tab_b(&kernel, "Hearer", || items).as_deref(), Some("SAID"));
    }

    #[test]
    fn a_row_that_cannot_be_judged_is_not_delivered_and_the_stream_reports_it() {
        let kernel = ruled_kernel();
        let mut bob = signed_in(&kernel, "bob");
        assert_eq!(kernel.live_publish(&saved("Broken", "bob", crate::effects::LiveTarget::Peers)), ["bob"]);
        assert!(bob.next(&kernel).is_err());
        assert!(bob.next(&kernel).unwrap().is_none(), "nothing was delivered");
        kernel.live_publish(&saved("Secret", "bob", crate::effects::LiveTarget::Peers));
        assert_eq!(payload_of(&kernel, &mut bob), Some(json(row_of("bob"))), "control: a judged row is delivered");
    }

    /// The hops of one `PING` of the boot trait `Worker` published to two tabs mounting `first` and `second`.
    fn hops_of_a_ping(first: &str, second: &str) -> (super::super::hop::HopBatch, Vec<String>) {
        let kernel = delivery_kernel();
        let _streams = [("tab-ana", first), ("tab-ben", second)].map(|(tab, mounted)| {
            let stream = kernel.open_live_stream(tab, None).unwrap();
            kernel.mount_client(tab, "Ui", [mounted]);
            stream
        });
        let subscription = kernel.hop_feed().subscribe(core::num::NonZeroUsize::new(16).unwrap(), Box::new(|| {}));
        let item = LiveBroadcastItem {
            event: "PING".to_string(),
            payload: None,
            source: BusEventSource { orbital: Some("Ui".to_string()), ..BusEventSource::from_trait("Worker") },
            origin_client_id: Some("tab-writer".to_string()),
            target: crate::effects::LiveTarget::Peers,
            dispatch: None,
            ran_as_ref: None,
            op: None,
        };
        let reached = kernel.live_publish(&item);
        (subscription.take_all().expect("hops"), reached)
    }

    /// The push hops of one `GO` of `Worker` run under `op`, its items handed back by the host as JSON after `others`
    /// more operations were named.
    fn push_hops_of(op: super::super::OpId, kernel: &RuntimeKernel, others: usize) -> Vec<(HopKind, Option<super::super::OpId>)> {
        let subscription = kernel.hop_feed().subscribe(core::num::NonZeroUsize::new(64).unwrap(), Box::new(|| {}));
        let turn = kernel.program_turn();
        let entered = turn.enter_op(op);
        let outcomes = turn.dispatch("Worker", None, "GO", Value::Null).unwrap();
        drop(entered);
        let items = kernel.live_items_of(&EventResponse::from_process_results(&outcomes, "Worker", "GO"), None);
        for _ in 0..others {
            assert!(kernel.op_name(Some(kernel.mint_op())).is_some());
        }
        for item in items {
            kernel.live_publish(&through_json(item));
        }
        let hops = subscription.take_all().map(|batch| batch.hops).unwrap_or_default();
        hops.iter().filter(|hop| matches!(hop.kind, HopKind::Published | HopKind::Delivered)).map(|hop| (hop.kind, hop.op)).collect()
    }

    #[test]
    fn a_push_keeps_its_runs_operation_and_an_untraced_run_writes_no_push_hop() {
        let kernel = publishing_kernel();
        let _stream = kernel.open_live_stream("tab-ana", None).unwrap();
        kernel.mount_client("tab-ana", "Ui", ["Viewer"]);
        let op = kernel.mint_op();
        assert_eq!(push_hops_of(op, &kernel, 0), [(HopKind::Published, Some(op)), (HopKind::Delivered, Some(op))]);
        assert_eq!(push_hops_of(kernel.mint_op().untraced(), &kernel, 0), []);
    }

    #[test]
    fn a_pushs_operation_and_its_untraced_mark_survive_10_000_other_named_items() {
        let kernel = publishing_kernel();
        let _stream = kernel.open_live_stream("tab-ana", None).unwrap();
        kernel.mount_client("tab-ana", "Ui", ["Viewer"]);
        let op = kernel.mint_op();
        assert_eq!(push_hops_of(op, &kernel, 10_000), [(HopKind::Published, Some(op)), (HopKind::Delivered, Some(op))]);
        assert_eq!(push_hops_of(kernel.mint_op().untraced(), &kernel, 10_000), []);
    }

    #[test]
    fn edge_a_malformed_or_foreign_op_name_is_no_operation() {
        for name in ["", "0000000000000000-0", "1.2", "op:1", "op:+1.2", "op:1.0", "op:1.2.x", "op:2147483648.1"] {
            assert_eq!(op_of_name(name), None, "{name}");
        }
        assert!(op_of_name("op:1.2.untraced").is_some_and(|op| op.is_untraced() && (op.kernel(), op.number()) == (1, 2)));
    }

    #[test]
    fn a_push_to_two_connections_is_published_once_and_delivered_to_each_by_its_session() {
        let (batch, reached) = hops_of_a_ping("Board", "Board");
        assert_eq!(reached.len(), 2);
        let kinds: Vec<_> = batch.hops.iter().map(|hop| (hop.kind, hop.process)).collect();
        assert_eq!(
            kinds,
            [
                (HopKind::Published, HopProcess::of(&ProcessId::Program)),
                (HopKind::Delivered, HopProcess::session(&reached[0])),
                (HopKind::Delivered, HopProcess::session(&reached[1])),
            ]
        );
        let wire = serde_json::to_string(&batch).unwrap();
        assert!(!wire.contains("tab-"), "{wire}");
    }

    #[test]
    fn a_withheld_delivery_names_its_reason_and_declaring_construct() {
        let (batch, reached) = hops_of_a_ping("Sender", "Sender");
        assert!(reached.is_empty());
        let withheld: Vec<_> = batch.hops.iter().filter(|hop| hop.kind == HopKind::Withheld).collect();
        assert_eq!(withheld.len(), 2);
        for hop in withheld {
            assert_eq!((hop.outcome, hop.reason), (HopOutcome::Withheld, Some(HopReason::PageDoesNotMountListener)));
            // Neither tab opened a page by a route, so no declaration is named.
            assert_eq!((hop.declared_by.kind, hop.declared_by.trait_name.as_deref()), (DeclaredKind::None, None));
        }
        assert!(!serde_json::to_string(&batch).unwrap().contains("tab-"));
    }

    #[test]
    fn a_frame_delivered_with_rows_cut_names_the_read_policy_and_holds_no_row() {
        let kernel = ruled_kernel();
        let _carol = signed_in(&kernel, "carol");
        let subscription = kernel.hop_feed().subscribe(core::num::NonZeroUsize::new(16).unwrap(), Box::new(|| {}));
        let mut item = listed(crate::effects::LiveTarget::Peers, "writer");
        let row = |id: &str, owner: &str| serde_json::json!({ "id": id, "owner": owner });
        item.payload = Some(json(serde_json::json!({ "rows": [row("row-1", "bob"), row("row-2", "carol"), row("row-3", "dan")] })));
        assert_eq!(kernel.live_publish(&item), ["carol"]);
        let batch = subscription.take_all().expect("hops");
        let delivered: Vec<_> = batch.hops.iter().filter(|hop| hop.kind == HopKind::Delivered).collect();
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].rows_cut, Some(2));
        assert_eq!((delivered[0].declared_by.kind, delivered[0].declared_by.entity.as_deref()), (DeclaredKind::PolicyRead, Some("Secret")));
        let wire = serde_json::to_string(&batch).unwrap();
        for held in ["row-", "bob", "carol", "dan", "writer"] {
            assert!(!wire.contains(held), "{held}: {wire}");
        }
    }

    #[test]
    fn frame_ids_number_from_one_under_the_boot() {
        let mut frames = LiveFrames::new("b", 16);
        frames.admit(item("ONE"));
        assert_eq!(frames.next_after("c1", 0).map(|f| f.1).as_deref(), Some("b-1"));
    }
}
