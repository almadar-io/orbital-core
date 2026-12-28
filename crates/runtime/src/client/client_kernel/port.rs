//! The client port (P-058 step 11 W12): a host drives a client kernel with messages instead of a blocking bridge.
//! [`ClientPort::post`] only enqueues; [`ClientPort::run`] drains on the calling thread until every job waits on an
//! answer; [`ClientPort::take`] hands out what the host must do: register the program, post a leg raw, paint, or wake
//! the kernel later. A leg is posted when it is made, several at once; their numbers, the order their answers fold in and
//! the session revival are the kernel's, so a host keeps no mount record, retry loop, call lock, order or tick timer.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::jobs::{Advance, Ask, Job, Post, Unit};
use super::legs::{Answer, Purpose, Request, Requests, Revival, Sent};
use super::{Beginning, ClientKernel, Flight};
use crate::client::bridge::{plan_reseed, resync_leg, ByTopology, HostTopology, SessionHeld};
use crate::client::feed::{self, Seen};
use crate::client::http::{BridgeError, FeedItem};
use crate::client::refusal::{answer_of_leg, got_no_answer, topology_of_register};
use crate::effects::frame_delta::FrameIdentity;
use crate::effects::response::{EventRequest, EventResponse, LegResidence, MountSeed, PageSight, TransitionRejection};
use orbital_core_base::dispatch_mode::DispatchMode;
use crate::kernel::scheduler::clock::{DeadlineId, Deadlines};
use crate::kernel::scheduler::pick::RunQueue;
use crate::kernel::hop::{DeclaredByRef, DeclaredKind, HopFacts};
use crate::kernel::{AwaitingTrait, ByResidence, FramesResync, HopBatch, HopKind, HopOutcome, HopSubscription, OpId};
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::sync::Mutex;
use orbital_core_base::value::Value;
use serde::{Deserialize, Serialize};
use crate::effects::frame_delta::{frame_trait, FrameOp};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// A host's answer to one request the port asked it to make.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum LegAnswer {
    /// The host answered with an HTTP `status` and `body`; the kernel reads it.
    Answered { status: u16, body: String },
    /// No answer came: the network failed.
    Unreachable { message: String },
    /// This client has no host. Answering [`ClientOut::Register`] (a preview, an offline page): it paints and posts
    /// nothing; every planned leg is dropped. Answering a post: that leg needs a server this page does not have.
    NoHost,
}

/// A host's reading of one lazy file the port asked for ([`ClientOut::ReadLazy`]).
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum LazyAnswer {
    /// The file's text: a resolved program.
    Read {
        text: String,
        /// The compiled islands of the traits the program carries, installed additively.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[cfg_attr(all(test, feature = "ts-export"), ts(optional, as = "Option<Vec<orbital_core_base::ir::step::island::IslandSpec>>"))]
        islands: Vec<orbital_core_base::ir::step::island::IslandSpec>,
    },
    /// The file could not be read.
    Unreadable { message: String },
}

/// Where a host sees one trait's rendered output.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TraitOutput {
    /// Nothing the trait renders is on the page.
    Absent,
    /// Some of it is near the viewport.
    OnScreen,
    /// All of it is away from the viewport.
    OffScreen,
}

/// What a host posts into the port.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ClientIn {
    /// The host's answer to [`ClientOut::Register`]; work posted before it waits.
    Registered { answer: LegAnswer },
    /// An event for a trait of this client's program.
    Dispatch {
        #[serde(rename = "trait")]
        trait_name: String,
        #[serde(rename = "entityId")]
        #[cfg_attr(all(test, feature = "ts-export"), ts(optional))]
        entity_id: Option<String>,
        event: String,
        #[cfg_attr(all(test, feature = "ts-export"), ts(type = "EventPayload", optional))]
        payload: Option<Value>,
    },
    /// A GPU completion's route event, dispatched with the payload the kernel holds as `held` (taken once).
    DispatchHeld {
        #[serde(rename = "trait")]
        trait_name: String,
        #[serde(rename = "entityId")]
        #[cfg_attr(all(test, feature = "ts-export"), ts(optional))]
        entity_id: Option<String>,
        event: String,
        held: u64,
    },
    /// A page's mount: each seed's lifecycle event, then one mount leg per owning orbital.
    Mount {
        #[cfg_attr(all(test, feature = "ts-export"), ts(optional))]
        route: Option<String>,
        #[cfg_attr(all(test, feature = "ts-export"), ts(optional))]
        crumb: Option<String>,
        seeds: Vec<MountSeed>,
        #[cfg_attr(all(test, feature = "ts-export"), ts(type = "EventPayload", optional))]
        payload: Option<Value>,
    },
    /// The answer to [`ClientOut::Post`] `ask`.
    Answer { ask: u64, answer: LegAnswer },
    /// The instant the kernel named in [`ClientOut::NextWake`] came: its due ticks run. `picture`: the host is about to
    /// draw one, so the `"frame"` ticks run too (EXEC-TICK-11).
    Wake { picture: bool },
    /// What the host's views hold: `frames` while one paints ticks, `feed` while one hears a live stream the host can
    /// open. A held stream is asked for again whenever it drops.
    Views { frames: bool, feed: bool },
    /// The stream the port asked for is open.
    FeedOpened,
    /// The stream closed; `refused` when it could not be opened at all (its ticket was refused).
    FeedClosed { refused: bool },
    /// One frame the stream carried: its SSE `id`, when numbered, and its `data` as text.
    FeedFrame {
        #[cfg_attr(all(test, feature = "ts-export"), ts(optional))]
        id: Option<String>,
        data: String,
    },
    /// Whether the page is away: its `[visible]` ticks pause (EXEC-TICK-4), and a stream left away past the away delay
    /// is closed until the page is back. `leaving`: the page is going for good, so its host keeps no session for it.
    Presence {
        away: bool,
        #[serde(default)]
        leaving: bool,
    },
    /// The page `mountKey` holds `traits`, opened at `route` when it has one: answered with [`ClientOut::Entered`], and the
    /// legs that release the traits that left are posted. Another key is a new mount.
    Enter {
        #[cfg_attr(all(test, feature = "ts-export"), ts(optional))]
        route: Option<String>,
        #[serde(rename = "mountKey")]
        mount_key: String,
        traits: Vec<String>,
    },
    /// The page entered under `mountKey` closes (none: whatever page is entered); the legs that release its traits are
    /// posted. A page that closes after another page of this kernel entered leaves nothing.
    Leave {
        #[serde(rename = "mountKey")]
        #[cfg_attr(all(test, feature = "ts-export"), ts(optional))]
        mount_key: Option<String>,
    },
    /// The host is reading its kept store and posts [`ClientIn::Kept`] with the answer: no page opens before it, so none
    /// mounts without the kept identity or in another locale, and none waits past [`KEPT_WAIT_MS`] for a store that
    /// never answers.
    KeptPending,
    /// What the host kept from an earlier start ([`ClientOut::KeepIdentity`], [`ClientOut::KeepLocale`]): taken only
    /// while no server frame set the identity or the locale, and a locale only when the program declares it.
    Kept {
        #[cfg_attr(all(test, feature = "ts-export"), ts(optional))]
        identity: Option<FrameIdentity>,
        #[cfg_attr(all(test, feature = "ts-export"), ts(optional))]
        locale: Option<String>,
        /// The trails kept from [`ClientOut::KeepTrails`]: taken only while no page has opened.
        #[cfg_attr(all(test, feature = "ts-export"), ts(optional))]
        trails: Option<BTreeMap<String, Vec<TrailEntry>>>,
        /// Why the host could not read its kept store, raw. The kernel starts with nothing kept from it and answers
        /// the input failed, naming the reason, so an unreadable store is never read as an empty one.
        #[cfg_attr(all(test, feature = "ts-export"), ts(optional))]
        unread: Option<String>,
    },
    /// Where `trait`'s own output is now. The kernel decides which `[visible]` ticks that pauses (EXEC-TICK-4): a
    /// trait's own, or those of every trait sharing its `[shared]` entity's frame.
    Shown {
        #[serde(rename = "trait")]
        trait_name: String,
        output: TraitOutput,
    },
    /// The page's locale (none: the first declared): every leg of an input posted after this carries it.
    ViewerLocale {
        #[cfg_attr(all(test, feature = "ts-export"), ts(optional))]
        locale: Option<String>,
    },
    /// Open the page at `path` (EXEC-ENDPOINT-3): the kernel resolves it (the `[notFound]` page for an unmatched one),
    /// merges `params` over the route's own, keeps the page left in its history, follows the route's locale, enters the
    /// page and mounts it, answering [`ClientOut::Page`] first. The open page with the same params opens nothing.
    Navigate {
        path: String,
        #[cfg_attr(all(test, feature = "ts-export"), ts(type = "EventPayload", optional))]
        params: Option<Value>,
        #[cfg_attr(all(test, feature = "ts-export"), ts(optional))]
        crumb: Option<String>,
        /// Rewrite the address in place (EXEC-ENDPOINT-7): on the open page it keeps the page mounted. A `path` starting
        /// with `?` is the open page's own path with that query.
        #[serde(default)]
        #[cfg_attr(all(test, feature = "ts-export"), ts(optional))]
        replace: Option<bool>,
    },
    /// Open the program's first page (EXEC-ENDPOINT-3): the `[initial]` page, else the first route page.
    Start,
    /// Open the first page of `orbital` (EXEC-ENDPOINT-3): its `[initial]` route page, else its first route page, as
    /// `Start` picks the program's. Opens as by `Navigate`; an unknown orbital or one with no route page fails the input.
    OpenOrbital { orbital: String },
    /// The viewer changed (signed in, out or as someone else): the open page enters again as a new mount, so every
    /// trait on it runs from the top for that viewer (EXEC-SEED-8).
    ViewerChanged,
    /// Whether the host holds a credential (EXEC-IDENTITY-4): an `access: authenticated` page waiting on it opens.
    Credential {
        credential: crate::kernel::page_circuit::HostCredential,
        /// The auth provider's user id, read only with `held`: another one while held is another viewer.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(all(test, feature = "ts-export"), ts(optional))]
        subject: Option<String>,
    },
    /// Mount the open page again, as a new mount.
    Reopen,
    /// Return to the page visited before the current one, with its params (a system back).
    Back,
    /// Open the entry before the current page in its orbital's trail (`navigate-back`); nothing when there is none.
    NavigateBack,
    /// The open page names itself `label` in its trail (the title of the record it shows).
    NavLabel { label: String },
    /// The app shell's declared navigation items: a trail entry for a page one of them reaches, with no label of its
    /// own or declared, shows the item's label.
    NavItems { items: Vec<NavItem> },
    /// The host's address moved to `path` outside the kernel (an address-bar back or forward): its page opens as by
    /// [`ClientIn::Navigate`], and the host is asked to change nothing in its address.
    Location { path: String },
    /// The host read the lazy files [`ClientOut::ReadLazy`] `ask` named, one answer per file in their order; the navigation
    /// waiting on them continues.
    LazyRead { ask: u64, answers: Vec<LazyAnswer> },
    /// The host finished the `host-ask` of `op`: `succeeded` when it answered `ok`. A success of an operator whose
    /// definition ends the host credential drops the identity the host kept ([`ClientOut::KeepIdentity`]).
    HostAsked { op: String, succeeded: bool },
    /// The viewer is about to open `path` (the pointer reached a link to it): when its page's program is lazy and not
    /// loaded, the kernel asks for the file now, once, so the navigation finds it loaded. A path the kernel already
    /// holds asks for nothing.
    Prefetch { path: String },
    /// An emit raised on this page outside any trait: its source trait, when declared here, runs it as its own event,
    /// then every other listener hears it.
    Emit {
        event: String,
        #[cfg_attr(all(test, feature = "ts-export"), ts(type = "EventPayload", optional))]
        payload: Option<Value>,
        #[cfg_attr(all(test, feature = "ts-export"), ts(optional))]
        source: Option<orbital_core_base::bus_event::BusEventSource>,
    },
}

/// What the port hands a host.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ClientOut {
    /// Register the program this client runs with the host (the same resolved program the host started the kernel
    /// with), and post the answer as [`ClientIn::Registered`].
    Register,
    /// Read the lazy programs `files` (paths beside the program's own), and post them as [`ClientIn::LazyRead`] `ask`: the
    /// page a navigation resolved to lives in them. A host whose kernel reads lazy files itself is never asked.
    ReadLazy { ask: u64, files: Vec<String> },
    /// Post `leg` to `orbital` raw, and post its answer as [`ClientIn::Answer`] `ask`.
    Post { ask: u64, orbital: String, leg: Box<EventRequest> },
    /// What a dispatch or a wake (input `input`) painted before anything was posted, and the traits now awaiting its legs.
    Local { input: u64, responses: Vec<EventResponse>, awaiting: Vec<AwaitingTrait> },
    /// What a mount (input `input`) painted before anything was posted: the route's own `$MOUNT` first, then each seed
    /// in order; and the traits now awaiting its legs.
    /// `embedded` is every loaded trait of the program that some trait embeds, sorted: a host with no page open reads it.
    Mounted { input: u64, seeds: Vec<MountedSeed>, awaiting: Vec<AwaitingTrait>, embedded: Vec<String> },
    /// What input `input`, begun before the host declared its topology, awaits beyond the traits it named: the host
    /// declared it holds the circuit state, so the input's legs are its stateful ones.
    Awaiting { input: u64, awaiting: Vec<AwaitingTrait> },
    /// The page input `input` entered: the seeds to mount (post them as [`ClientIn::Mount`]) and the traits that left.
    Entered { input: u64, seeds: Vec<MountSeed>, left: Vec<String> },
    /// The page input `input` opened: the host shows it and moves its address as `history` says; the page's mount
    /// follows. A denied page (`access`) mounts nothing; when it declares a sign-in page, that page opens next.
    Page {
        input: u64,
        path: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        #[cfg_attr(all(test, feature = "ts-export"), ts(optional))]
        page: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        #[cfg_attr(all(test, feature = "ts-export"), ts(optional))]
        label: Option<String>,
        #[cfg_attr(all(test, feature = "ts-export"), ts(type = "EventPayload"))]
        params: Value,
        #[serde(rename = "notFound")]
        not_found: bool,
        /// The host's own sign-in screen (`HOST_SIGN_IN_ROUTE`): no program page, nothing mounts.
        #[serde(rename = "hostSignIn")]
        host_sign_in: bool,
        access: crate::kernel::page_circuit::PageAccessVerdict,
        ancestors: Vec<crate::kernel::page_circuit::PageAncestor>,
        history: HistoryStep,
        /// The traits of the page left behind that no longer run: the host clears what they painted.
        left: Vec<String>,
        /// The open page's orbital trail, root first, the open page last; empty for a page no orbital owns.
        trail: Vec<Crumb>,
        /// The locale the page reads in: the session's, else the one the address names, else the viewer's or the first
        /// declared; absent when the program declares none.
        #[serde(skip_serializing_if = "Option::is_none")]
        #[cfg_attr(all(test, feature = "ts-export"), ts(optional))]
        locale: Option<String>,
        /// The open page's address was rewritten in place: it stays mounted, and only its path and params change.
        rewritten: bool,
    },
    /// The settled viewer changed (EXEC-IDENTITY-4): the host starts its program afresh at `path`, or at its first page.
    ViewerChanged {
        input: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        #[cfg_attr(all(test, feature = "ts-export"), ts(optional))]
        path: Option<String>,
    },
    /// One answer of input `input` was folded: what it added, to paint now.
    Folded { input: u64, response: Box<EventResponse> },
    /// Input `input` is settled: what it added past its folds, in order, and the rejections its folds surfaced, in fold
    /// order; for a live frame, what it folded.
    Done {
        input: u64,
        responses: Vec<EventResponse>,
        rejections: Vec<TransitionRejection>,
        #[serde(skip_serializing_if = "Option::is_none")]
        #[cfg_attr(all(test, feature = "ts-export"), ts(optional))]
        item: Option<FeedFolded>,
        /// The outside address a [`ClientIn::Navigate`] named, for the host to open outside the app.
        #[serde(skip_serializing_if = "Option::is_none")]
        #[cfg_attr(all(test, feature = "ts-export"), ts(optional))]
        external: Option<String>,
        /// [`ClientOut::Mounted`]'s `embedded`, on the answer to a [`ClientIn::Start`] that opens no page and so
        /// mounts nothing; absent on every other input.
        #[serde(skip_serializing_if = "Option::is_none")]
        #[cfg_attr(all(test, feature = "ts-export"), ts(optional))]
        embedded: Option<Vec<String>>,
    },
    /// Input `input` failed; `orbital` names the orbital whose request failed, when one did; `trait` and `event` the
    /// mount seed whose own lifecycle event failed here, when one did; for a live frame, what it folded.
    Failed {
        input: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        #[cfg_attr(all(test, feature = "ts-export"), ts(optional))]
        orbital: Option<String>,
        #[serde(rename = "trait", skip_serializing_if = "Option::is_none")]
        #[cfg_attr(all(test, feature = "ts-export"), ts(optional))]
        trait_name: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        #[cfg_attr(all(test, feature = "ts-export"), ts(optional))]
        event: Option<String>,
        message: String,
        /// Why a post failed, when one did: the host refused it, or no answer came.
        #[serde(skip_serializing_if = "Option::is_none")]
        #[cfg_attr(all(test, feature = "ts-export"), ts(optional))]
        cause: Option<FailedCause>,
        /// Set when a post got no usable answer: what the person is told, with [`ClientIn::Reopen`] behind its button.
        #[serde(skip_serializing_if = "Option::is_none")]
        #[cfg_attr(all(test, feature = "ts-export"), ts(optional))]
        notice: Option<FailedNotice>,
        #[serde(skip_serializing_if = "Option::is_none")]
        #[cfg_attr(all(test, feature = "ts-export"), ts(optional))]
        item: Option<FeedFolded>,
    },
    /// A request made after a [`FailedNotice`] succeeded: the host takes the notice away.
    NoticeCleared { input: u64 },
    /// How many milliseconds after the last [`ClientPort::run`]'s instant to post [`ClientIn::Wake`]; `None` while
    /// nothing timed is ever due. `picture`: a `"frame"` tick waits, so post one as the host draws its next picture too,
    /// whichever comes first (EXEC-TICK-11).
    NextWake {
        #[serde(rename = "inMs")]
        in_ms: Option<u64>,
        picture: bool,
    },
    /// Open the live stream, resuming after `since` when the host numbered frames before; answer with
    /// [`ClientIn::FeedOpened`] or [`ClientIn::FeedClosed`].
    OpenFeed {
        #[serde(skip_serializing_if = "Option::is_none")]
        #[cfg_attr(all(test, feature = "ts-export"), ts(optional))]
        since: Option<String>,
    },
    /// Close the live stream.
    CloseFeed,
    /// The traits whose output decides a `[visible]` tick: the host posts [`ClientIn::Shown`] for these.
    Watch { traits: Vec<String> },
    /// The session's identity changed: keep `identity` where the next start reads it ([`ClientPort`]'s host seeds it
    /// back), or, absent, drop the kept one (the session signed out).
    KeepIdentity {
        #[serde(skip_serializing_if = "Option::is_none")]
        #[cfg_attr(all(test, feature = "ts-export"), ts(optional))]
        identity: Option<FrameIdentity>,
    },
    /// The trails changed: keep them where the next start reads them ([`ClientIn::Kept`]).
    KeepTrails { trails: BTreeMap<String, Vec<TrailEntry>> },
    /// The open page's trail changed (a label): the host shows `trail`.
    Trail { input: u64, trail: Vec<Crumb> },
    /// The hops this client's kernel traced since the last batch, at most once per the program's `everyMs`.
    Traced { batch: HopBatch },
    /// The session's bound locale changed: keep `locale`, or, absent, drop the kept one.
    KeepLocale {
        #[serde(skip_serializing_if = "Option::is_none")]
        #[cfg_attr(all(test, feature = "ts-export"), ts(optional))]
        locale: Option<String>,
    },
}

impl ClientIn {
    /// Whether this input needs a turn of the program, or changes the page a parked fold's answer is for.
    fn waits_for_fold(&self) -> bool {
        self.waits_for_kept() || matches!(self, ClientIn::Wake { .. } | ClientIn::LazyRead { .. })
    }

    /// Whether this input reads or changes what the kept store seeds (the page, the identity, the locale, the trail).
    fn waits_for_kept(&self) -> bool {
        match self {
            ClientIn::Dispatch { .. }
            | ClientIn::DispatchHeld { .. }
            | ClientIn::Mount { .. }
            | ClientIn::Enter { .. }
            | ClientIn::Leave { .. }
            | ClientIn::ViewerLocale { .. }
            | ClientIn::Navigate { .. }
            | ClientIn::Start
            | ClientIn::OpenOrbital { .. }
            | ClientIn::ViewerChanged
            | ClientIn::Credential { .. }
            | ClientIn::Back
            | ClientIn::NavigateBack
            | ClientIn::NavLabel { .. }
            | ClientIn::NavItems { .. }
            | ClientIn::Location { .. }
            | ClientIn::Reopen
            | ClientIn::HostAsked { .. }
            | ClientIn::Emit { .. } => true,
            ClientIn::Registered { .. }
            | ClientIn::Answer { .. }
            | ClientIn::Wake { .. }
            | ClientIn::Views { .. }
            | ClientIn::FeedOpened
            | ClientIn::FeedClosed { .. }
            | ClientIn::FeedFrame { .. }
            | ClientIn::Presence { .. }
            | ClientIn::KeptPending
            | ClientIn::Kept { .. }
            | ClientIn::Shown { .. }
            | ClientIn::LazyRead { .. }
            | ClientIn::Prefetch { .. } => false,
        }
    }
}

impl ClientOut {
    fn done(input: u64, responses: Vec<EventResponse>, rejections: Vec<TransitionRejection>) -> Self {
        ClientOut::Done { input, responses, rejections, item: None, external: None, embedded: None }
    }

    fn failed(input: u64, orbital: Option<String>, message: String) -> Self {
        ClientOut::Failed { input, orbital, trait_name: None, event: None, message, cause: None, notice: None, item: None }
    }

    /// [`Self::failed`] for `error`, naming the refusal or the missing answer that caused it.
    fn failed_by(input: u64, orbital: Option<String>, error: &BridgeError) -> Self {
        let cause = match error {
            BridgeError::Refused { status, body } => Some(FailedCause::Refused { status: *status, body: body.clone() }),
            BridgeError::Network(message) => Some(FailedCause::Unreachable { message: message.clone() }),
            _ => None,
        };
        ClientOut::Failed { input, orbital, trait_name: None, event: None, message: error.to_string(), cause, notice: None, item: None }
    }

    /// [`Self::failed_by`] for a post's outcome: with the notice when it got no usable answer.
    fn unanswered(input: u64, orbital: Option<String>, error: &BridgeError) -> Self {
        let mut out = Self::failed_by(input, orbital, error);
        if let ClientOut::Failed { notice, .. } = &mut out {
            *notice = got_no_answer(error).then_some(FailedNotice { message_key: "error.noAnswer" });
        }
        out
    }
}

/// What the host does to its address for a page the port opened.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum HistoryStep {
    /// A new entry for the page.
    Push,
    /// The page replaces the current entry (the first page opened).
    Replace,
    /// Back one entry.
    Back,
    /// Nothing: the address already names the page.
    Keep,
}

/// One entry of an orbital's trail: the breadcrumb band reads it and `navigate-back` opens the entry before the last.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrailEntry {
    pub href: String,
    pub page: String,
    /// The entry's own label: the crumb of the navigate that opened it, or the title its page gave it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(all(test, feature = "ts-export"), ts(optional))]
    pub label: Option<String>,
    /// The page's declared nav `@label`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(all(test, feature = "ts-export"), ts(optional))]
    pub page_label: Option<String>,
}

/// A trail entry as the host shows it: its own label, else its page's declared label, else the label of a navigation
/// item reaching it, else its page's name as written.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Crumb {
    pub href: String,
    pub label: String,
}

/// A navigation item the app shell declares; a nested item is sent beside its parent.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NavItem {
    pub href: String,
    pub label: String,
}

/// A trail's address form: one leading slash, no trailing one.
fn trail_href(path: &str) -> String {
    let trimmed = path.trim();
    let mut href = if trimmed.starts_with('/') { trimmed.to_string() } else { format!("/{trimmed}") };
    if href.len() > 1 && href.ends_with('/') {
        href.pop();
    }
    href
}

/// The page `params` name to return to: a path of this program, never an absolute or protocol-relative URL.
fn return_path(params: &orbital_core_base::value::ValueMap) -> Option<String> {
    let Some(Value::String(path)) = params.get("returnTo") else { return None };
    let local = path.starts_with('/')
        && !path.starts_with("//")
        && !path.starts_with("/\\")
        && !path.chars().any(char::is_control)
        && !orbital_core_base::schema::types::is_host_sign_in_route(path);
    local.then(|| path.to_string())
}

/// One page the port opened: its address, its page and its params.
#[derive(Debug, Clone, PartialEq)]
struct Visit {
    path: String,
    page: String,
    params: orbital_core_base::value::ValueMap,
}

/// The last page the port mounted: what its mount key names.
struct Mounted {
    path: String,
    viewer_generation: u64,
    params: orbital_core_base::value::ValueMap,
    number: u64,
}

/// The page the port has open and the pages before it.
#[derive(Default)]
struct Pages {
    current: Option<Visit>,
    history: Vec<Visit>,
    /// Bumped when the viewer changes, so the page it re-enters is a new mount.
    viewer_generation: u64,
    /// What the credential last settled on, held or absent; restoring settles nothing.
    settled: Option<crate::kernel::page_circuit::HostCredential>,
    /// The held credential's user, as the host last named it.
    subject: Option<String>,
    /// Where the host was told to start again after a viewer change; none once a page opened since.
    restart_at: Option<String>,
    mounted: Option<Mounted>,
    /// Each orbital's trail.
    trails: BTreeMap<String, Vec<TrailEntry>>,
    /// The orbital whose trail the open page is on; none for a page no orbital owns.
    trail_orbital: Option<String>,
    /// The navigation items' labels, by the page each one reaches.
    nav_labels: BTreeMap<String, String>,
    /// The session's locale when the open page was entered.
    entered_locale: Option<String>,
    /// The open page has mounted nothing: its access is not decided yet.
    waiting: bool,
}

impl Pages {
    fn crumbs(&self) -> Vec<Crumb> {
        let Some(trail) = self.trail_orbital.as_ref().and_then(|orbital| self.trails.get(orbital)) else { return Vec::new() };
        trail
            .iter()
            .map(|entry| Crumb {
                href: entry.href.clone(),
                label: entry
                    .label
                    .clone()
                    .or_else(|| entry.page_label.clone())
                    .or_else(|| self.nav_labels.get(&entry.page).cloned())
                    .unwrap_or_else(|| entry.page.clone()),
            })
            .collect()
    }
}

/// What a person is told when a post got no usable answer: a UI string key every host translates.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FailedNotice {
    pub message_key: &'static str,
}

/// Why a post failed.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum FailedCause {
    /// The host refused it with HTTP `status` and `body`.
    Refused { status: u16, body: String },
    /// No answer came.
    Unreachable { message: String },
}

/// What one live frame folded: a dispatch the host ran on its own, or an emit that entered from outside the kernel.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum FeedFolded {
    Dispatch {
        orbital: String,
        #[serde(rename = "trait", skip_serializing_if = "Option::is_none")]
        #[cfg_attr(all(test, feature = "ts-export"), ts(optional))]
        trait_name: Option<String>,
        event: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        #[cfg_attr(all(test, feature = "ts-export"), ts(type = "EventPayload", optional))]
        payload: Option<Value>,
    },
    /// `trait` is the caller whose own event ran first, for a live message of this client's running call it shows.
    Peer {
        event: String,
        target: crate::effects::LiveTarget,
        #[serde(rename = "trait", skip_serializing_if = "Option::is_none")]
        #[cfg_attr(all(test, feature = "ts-export"), ts(optional))]
        trait_name: Option<String>,
    },
}

/// What the port last told its host to keep.
#[derive(Default)]
struct Kept {
    identity: Option<FrameIdentity>,
    /// The identity the kernel still held when a sign-out dropped the kept one: not kept again until a frame changes it.
    signed_out: Option<FrameIdentity>,
    /// `None` until the session first names a locale; then the locale kept, `None` when dropped.
    locale: Option<Option<String>>,
}

/// One lifecycle event a mount ran here, and what it painted.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Serialize)]
pub struct MountedSeed {
    #[serde(rename = "trait")]
    pub trait_name: String,
    pub event: String,
    pub mode: DispatchMode,
    pub response: EventResponse,
}

/// How long after a stream drops the port asks for it again.
const FEED_REOPEN_MS: u64 = 1_000;
/// The longest wait between opens the host could not make; the wait doubles from [`FEED_REOPEN_MS`].
const FEED_REOPEN_MAX_MS: u64 = 30_000;
/// How long a page waits for the kept store its host is reading; it opens with nothing kept after that.
pub(super) const KEPT_WAIT_MS: u64 = 2_000;
/// How long a page stays away before its stream is closed: an open stream keeps the host awake.
const FEED_AWAY_CLOSE_MS: u64 = 60_000;

#[derive(Default, PartialEq)]
enum Stream {
    #[default]
    Closed,
    Opening,
    Open,
}

struct HeldItem {
    input: u64,
    /// The next flight's number when the item arrived: a later request cannot answer what the item came after.
    arrived_before: u64,
    item: FeedItem,
}

/// The client's one live stream, as the port drives it.
struct FeedState {
    /// Live items waiting for the answer of an earlier dispatch, or behind one of the same sender, in stream order.
    held: VecDeque<HeldItem>,
    wanted: bool,
    /// The host accepted a leg of this client, so it has the session a stream belongs to (EXEC-DIST-19). Until then a
    /// stream waits for what the opening page still has on its way.
    joined: bool,
    stream: Stream,
    seen: Seen,
    /// The armed deadline to ask for the stream again.
    reopen: Option<DeadlineId>,
    /// The wait after the next open the host could not make.
    refused_delay: u64,
    /// The armed deadline that closes the stream of a page that stays away.
    away: Option<DeadlineId>,
    /// Closed for being away; opened again when the page is back.
    paused: bool,
    /// What the page is: a host that hears it is hidden keeps the session when the stream closes (EXEC-DIST-9). One that is
    /// closing stays so, whatever its host still reports of it.
    sight: PageSight,
    /// What the host was last told, visible until told: an opened stream says that of itself.
    told: PageSight,
}

impl Default for FeedState {
    fn default() -> Self {
        Self { held: VecDeque::new(), wanted: false, joined: false, stream: Stream::Closed, seen: Seen::default(), reopen: None, refused_delay: FEED_REOPEN_MS, away: None, paused: false, sight: PageSight::Visible, told: PageSight::Visible }
    }
}

/// What waits in the port's input list: a host's message, or an answer the host already read under its own scope (a framed
/// answer's blobs, EXEC-DIST-16b).
enum Posted {
    In(Box<ClientIn>),
    Read { ask: u64, answer: Box<Result<EventResponse, BridgeError>> },
    /// A typed host's answer to [`ClientOut::Register`]: the topology its bridge read, or why it could not.
    Registered(Result<crate::client::bridge::HostTopology, BridgeError>),
    /// The session's locale changed under the open page: it enters again (EXEC-SEED-9).
    Reenter,
    /// A job begun before the register answer: it runs once that is in. `flight` is the one it settles.
    Job { flight: Option<u64>, job: Box<Job> },
    /// A leg releasing the traits a page left before the register answer: it is posted once that is in.
    Release(crate::embed::wire::Left),
    /// The answer to request `number`: it runs once every request posted before it has folded.
    Answer { number: u64, answer: Box<Answer> },
}

impl Posted {
    /// The pick rule's rank: what goes on with work already begun, then every new input; each in arrival order, so
    /// requests are posted in the order they were made.
    fn rank(&self) -> u8 {
        match self {
            Posted::Job { .. } | Posted::Release(_) | Posted::Answer { .. } => 0,
            _ => 1,
        }
    }
}

/// The stream's deadlines.
enum FeedDue {
    /// Ask for the stream again after a drop.
    Reopen,
    /// Close it: the page stayed away too long.
    Away,
}

/// The traits `item` speaks for or moves, read from its own fields: live items of one sender fold in stream order.
fn senders(item: &FeedItem) -> BTreeSet<&str> {
    fn source(emitted: &orbital_core_base::bus_event::EmittedEvent) -> Option<&str> {
        emitted.source.as_ref().and_then(|source| source.r#trait.as_deref())
    }
    match item {
        FeedItem::Dispatch(pushed) => pushed
            .request
            .target_trait
            .as_deref()
            .into_iter()
            .chain(pushed.response.states.keys().map(String::as_str))
            .chain(pushed.response.emitted_events.iter().filter_map(source))
            .chain(pushed.response.frames.iter().flat_map(|delta| delta.ops.iter()).flat_map(FrameOp::frames).map(frame_trait))
            .chain(pushed.response.client_effects_by_trait.iter().flatten().map(|effect| effect.trait_name.as_str()))
            .collect(),
        FeedItem::Peer(emitted) | FeedItem::Origin(emitted) => source(emitted).into_iter().collect(),
        FeedItem::Resync => BTreeSet::new(),
    }
}

/// The transition a posted leg's `(trait, event)` target names.
fn leg_transition(target: &Option<(String, String)>) -> DeclaredByRef<'_> {
    target.as_ref().map_or_else(Default::default, |(trait_name, event)| DeclaredByRef { kind: DeclaredKind::Transition, trait_name: Some(trait_name), event: Some(event), ..Default::default() })
}

/// A navigation (none: a prefetch) waiting for the host to read lazy orbital `orbital`'s file; `rest` are the route's other
/// pending ones.
struct LazyWait {
    input: u64,
    /// Each orbital asked for, with its file, in the order the files were named.
    parts: Vec<(String, String)>,
    open: Option<PendingOpen>,
}

/// A navigation [`ClientPort::open_page`] continues once the lazy programs its route needs are loaded.
struct PendingOpen {
    path: String,
    explicit: Option<Value>,
    crumb: Option<String>,
    step: HistoryStep,
    redirected: bool,
}

/// One navigation's resolved circuit, answered as [`ClientOut::Page`].
#[derive(Clone, Copy)]
struct Opening<'a> {
    input: u64,
    path: &'a str,
    circuit: &'a crate::kernel::page_circuit::PageCircuit,
}

impl Opening<'_> {
    fn page(&self, params: &orbital_core_base::value::ValueMap, history: HistoryStep, left: Vec<String>, trail: Vec<Crumb>) -> ClientOut {
        ClientOut::Page {
            input: self.input,
            path: self.path.to_string(),
            page: self.circuit.page.clone(),
            label: self.circuit.label.clone(),
            params: Value::object(params.clone()),
            not_found: self.circuit.not_found,
            host_sign_in: false,
            access: self.circuit.access.clone(),
            ancestors: self.circuit.ancestors.clone(),
            history,
            left,
            trail,
            locale: None,
            rewritten: false,
        }
    }
}

#[derive(Default)]
struct PortState {
    /// Every input, job and answer not yet run; the one that runs next is the pick rule's among those [`Receives`] accepts.
    inputs: RunQueue<(u64, Posted)>,
    outbox: VecDeque<ClientOut>,
    next_input: u64,
    next_ask: u64,
    registered: bool,
    asked: bool,
    /// The lazy reads the host has not answered, by ask.
    lazy: HashMap<u64, LazyWait>,
    /// The requests out, in the order they were posted.
    requests: Requests,
    /// The jobs whose requests are out, by input, each with the flight it settles.
    jobs: HashMap<u64, (Option<u64>, Box<Job>)>,
    /// The input in `jobs` whose job waits on a parked fold.
    folding_job: Option<u64>,
    /// A revival mount whose fold parked, and the kernel it went to.
    reseeding: Option<(crate::embed::FoldSlot, LegResidence)>,
    /// The dispatch input posted and not yet landed.
    beginning: Option<(u64, Beginning)>,
    /// The session being set up again in each kernel that ended this client's.
    revivals: ByResidence<Option<Revival>>,
    /// Lazy orbitals whose file a prefetch asked for and the host has not answered.
    prefetching: std::collections::HashSet<String>,
    /// The instant last named in [`ClientOut::NextWake`], on the host's monotonic clock, and whether it named a picture.
    wake: Option<(Option<u64>, bool)>,
    feed: FeedState,
    due: Deadlines<FeedDue>,
    kept: Kept,
    /// The [`ClientIn::KeptPending`] not yet answered, and the instant its wait ends.
    kept_wait: Option<(u64, u64)>,
    /// What each live frame input folds, until it is settled.
    folding: HashMap<u64, FeedFolded>,
    /// The page's locale when each input's job was queued: its legs carry it.
    locales: HashMap<u64, Option<String>>,
    /// Before the register answer: what each input begun meanwhile awaits beyond the traits it named, by the topology the
    /// host will declare.
    beyond: Vec<(u64, ByTopology<Vec<AwaitingTrait>>)>,
    pages: Pages,
    presence: Presence,
    trace: Option<PortTrace>,
    /// The operation of each input still open, while hops are on.
    ops: HashMap<u64, OpId>,
    /// The notice standing, if one is.
    noticed: Option<Noticed>,
    /// The input of the last mount begun.
    mounting: Option<u64>,
}

/// What takes a standing [`FailedNotice`] away.
#[derive(Clone, Copy)]
enum Noticed {
    /// A mount got no answer: what it left blank is only painted by another mount.
    Mount,
    /// A request from this ask on that succeeds.
    Since(u64),
}

/// Selective receive: which of the inputs waiting may run now.
struct Receives {
    registered: bool,
    /// The host is reading its kept store.
    reading: bool,
    /// The request whose answer folds next.
    folds: Option<u64>,
    /// A fold's run is parked: it holds the program's process, so what folds or needs a turn waits for it (EXEC-DIST-7,
    /// EXEC-CONC-2).
    parked: bool,
}

impl Receives {
    /// What is to be posted waits for the register answer, an answer for those of the requests posted before its own, and
    /// what needs the kept store for that ([`ClientIn::waits_for_kept`]).
    fn now(&self, posted: &Posted) -> bool {
        match posted {
            Posted::Job { .. } | Posted::Release(_) => self.registered,
            Posted::Answer { number, .. } => !self.parked && self.folds == Some(*number),
            Posted::In(message) => {
                !(self.reading && message.waits_for_kept()) && !(self.parked && message.waits_for_fold())
            }
            Posted::Reenter => !self.parked,
            _ => true,
        }
    }
}

/// This client's own subscription to its hop feed, and when what it holds is posted.
struct PortTrace {
    hops: HopSubscription,
    filled: Arc<AtomicBool>,
    every_ms: u64,
    due: Option<u64>,
}

/// Which `[visible]` ticks the reported outputs pause.
#[derive(Default)]
struct Presence {
    /// Each trait with a `[visible]` tick, with the traits whose output decides it; read once per loaded program.
    groups: Option<Vec<(String, Vec<String>)>>,
    /// The last output reported of each trait: absent when none was.
    shown: HashMap<String, TraitOutput>,
}

/// Off screen only when some member of `group` has output and none of it is on screen.
fn group_on_screen(group: &[String], shown: &HashMap<String, TraitOutput>) -> bool {
    let outputs = || group.iter().filter_map(|member| shown.get(member));
    outputs().any(|output| *output == TraitOutput::OnScreen) || !outputs().any(|output| *output == TraitOutput::OffScreen)
}

impl PortState {
    fn queue(&mut self, input: u64, posted: Posted) {
        let rank = posted.rank();
        self.inputs.push((input, posted), rank);
    }

    fn receives(&self, parked: bool) -> Receives {
        Receives { registered: self.registered, reading: self.kept_wait.is_some(), folds: self.requests.folds_next(), parked: parked || self.beginning.is_some() }
    }

    fn cancel_reopen(&mut self) {
        if let Some(id) = self.feed.reopen.take() {
            self.due.cancel(id);
        }
    }
}

pub struct ClientPort {
    kernel: ClientKernel,
    state: Mutex<PortState>,
    draining: AtomicBool,
}

impl ClientPort {
    /// A port over a fresh client kernel for `schema`, whose session the host names `client_id`.
    pub fn new(schema: OrbitalSchema, client_id: impl Into<String>, scheduler: crate::config::HostScheduler) -> Result<Self, crate::kernel::EntryError> {
        Self::reading_lazy(schema, client_id, None, crate::config::ProgramHalves::Whole, scheduler)
    }

    /// A port whose kernel reads the program's lazy files through `lazy` where it stands (a native host's files); with
    /// none, each one is asked of the host ([`ClientOut::ReadLazy`]).
    pub fn reading_lazy(schema: OrbitalSchema, client_id: impl Into<String>, lazy: Option<Arc<dyn crate::LazySource>>, halves: crate::config::ProgramHalves, scheduler: crate::config::HostScheduler) -> Result<Self, crate::kernel::EntryError> {
        Ok(Self { kernel: ClientKernel::new(schema, client_id.into(), lazy, halves, scheduler)?, state: Mutex::new(PortState::default()), draining: AtomicBool::new(false) })
    }

    /// The kernel behind the port, for the direct reads (state, circuits, theme).
    pub fn kernel(&self) -> &ClientKernel {
        &self.kernel
    }

    /// Enqueue `input`; nothing runs until [`Self::run`]. Answers the input's number, which every out it causes carries.
    pub fn post(&self, input: ClientIn) -> u64 {
        self.enqueue_input(Posted::In(Box::new(input)))
    }

    /// Post the answer to [`ClientOut::Post`] `ask` as the host read it: a framed answer read under its blob scope
    /// (EXEC-DIST-16b), where [`ClientIn::Answer`] carries the text for the port to read.
    pub fn post_read_answer(&self, ask: u64, answer: Result<EventResponse, BridgeError>) -> u64 {
        self.enqueue_input(Posted::Read { ask, answer: Box::new(answer) })
    }

    /// Answer [`ClientOut::Register`] from a host whose bridge registers the program itself and reads the topology (a
    /// native host); a web host answers with [`ClientIn::Registered`] and the kernel reads the reply.
    pub fn post_registered(&self, topology: Result<crate::client::bridge::HostTopology, BridgeError>) -> u64 {
        self.enqueue_input(Posted::Registered(topology))
    }

    fn enqueue_input(&self, input: Posted) -> u64 {
        let mut state = self.state.lock();
        let number = state.next_input;
        state.next_input += 1;
        state.queue(number, input);
        number
    }

    /// Drain what was posted on the calling thread, at monotonic `now_ms`, until every job waits on an answer. A run
    /// that finds another thread draining returns at once; that thread drains this run's inputs too.
    pub fn run(&self, now_ms: u64) {
        let _call = self.kernel.embedded.kernel().host_drain();
        loop {
            // The turns landed answers left: this run is the host's only call, so no later one is waited for.
            self.kernel.embedded.kernel().settle_host_work();
            if self.draining.swap(true, Ordering::AcqRel) {
                return;
            }
            self.arm_trace();
            self.ask_register();
            loop {
                if self.resume_fold() {
                    continue;
                }
                if let Some((input, item)) = self.release_held() {
                    self.fold_feed(input, item);
                } else if let Some((input, message)) = self.next_input() {
                    self.handle(input, message, now_ms);
                } else if !self.tell_lost() {
                    break;
                }
            }
            // Deadlines are judged after the drain: an answer already posted is taken first.
            self.kept_due(now_ms);
            self.feed_due(now_ms);
            self.keep();
            self.reenter_on_locale();
            self.open_feed();
            self.flush_trace(now_ms);
            self.name_next_wake(now_ms);
            self.draining.store(false, Ordering::Release);
            if !self.has_runnable_input() {
                return;
            }
        }
    }

    /// Subscribe this client's own hop feed, once, when its program asks for a trace. In a browser it waits for the
    /// cost meter the host installs after the kernel is built: the hop clock reads it.
    fn arm_trace(&self) {
        let Some(asked) = self.kernel.trace else { return };
        let kernel = self.kernel.embedded.kernel();
        #[cfg(target_arch = "wasm32")]
        if kernel.cost_meter().is_none() {
            return;
        }
        let mut state = self.state.lock();
        if state.trace.is_some() {
            return;
        }
        let filled = Arc::new(AtomicBool::new(false));
        let told = Arc::clone(&filled);
        let hops = kernel.hop_feed().subscribe(asked.capacity, Box::new(move || told.store(true, Ordering::Release)));
        state.trace = Some(PortTrace { hops, filled, every_ms: asked.every_ms, due: None });
    }

    /// Post the traced hops once `everyMs` passed since the feed was first seen filled.
    fn flush_trace(&self, now_ms: u64) {
        if self.kernel.trace.is_none() {
            return;
        }
        let mut state = self.state.lock();
        let Some(trace) = state.trace.as_mut() else { return };
        // The feed wakes once per fill, so the flag is set again only after `take_all`.
        if trace.due.is_none() && trace.filled.swap(false, Ordering::AcqRel) {
            trace.due = Some(now_ms.saturating_add(trace.every_ms));
        }
        if trace.due.is_none_or(|due| now_ms < due) {
            return;
        }
        trace.due = None;
        if let Some(batch) = trace.hops.take_all() {
            state.outbox.push_back(ClientOut::Traced { batch });
        }
    }

    /// The open page enters again when the session's locale is no longer the one it was entered under; the kernel's
    /// enter decides whether that is a new mount (EXEC-SEED-9).
    fn reenter_on_locale(&self) {
        let locale = self.session_locale();
        let mut state = self.state.lock();
        if state.pages.current.is_none() || state.pages.entered_locale == locale {
            return;
        }
        state.pages.entered_locale = locale;
        let number = state.next_input;
        state.next_input += 1;
        state.queue(number, Posted::Reenter);
    }

    fn session_locale(&self) -> Option<String> {
        self.kernel.embedded.kernel().program_turn().session_locale().map(|code| code.to_string())
    }

    /// The next thing the host must do, in order.
    /// A request names its place as the host takes it, so its floor counts every answer in by then.
    pub fn take(&self) -> Option<ClientOut> {
        let mut state = self.state.lock();
        let mut out = state.outbox.pop_front()?;
        if let ClientOut::Post { ask, leg, .. } = &mut out {
            leg.order = state.requests.taken(*ask);
        }
        Some(out)
    }

    fn out(&self, mut out: ClientOut) {
        if let ClientOut::Page { path, locale, .. } = &mut out {
            *locale = self.session_locale().or_else(|| self.kernel.route_locale(path));
        }
        let mut state = self.state.lock();
        // "Paint asked" is when the port asked the host to paint, not when pixels appeared.
        let painted = match &out {
            ClientOut::Local { input, .. } | ClientOut::Folded { input, .. } => state.ops.get(input).copied(),
            ClientOut::Done { input, responses, .. } if !responses.is_empty() => state.ops.get(input).copied(),
            _ => None,
        };
        if let ClientOut::Done { input, item, .. } | ClientOut::Failed { input, item, .. } = &mut out {
            *item = state.folding.remove(input);
            state.locales.remove(input);
            state.ops.remove(input);
        }
        if let ClientOut::Failed { input, notice: Some(_), .. } = &out {
            if state.mounting == Some(*input) {
                state.noticed = Some(Noticed::Mount);
            } else if !matches!(state.noticed, Some(Noticed::Mount)) {
                state.noticed = Some(Noticed::Since(state.next_ask));
            }
        }
        state.outbox.push_back(out);
        drop(state);
        self.kernel.hop(HopKind::PaintAsked, painted, HopFacts::default());
    }

    /// Ask the host, once, to register the program, and name the traits it watches: until it answers, every input runs its local half and its posts wait.
    fn ask_register(&self) {
        {
            let mut state = self.state.lock();
            if state.registered || state.asked {
                return;
            }
            state.asked = true;
            state.outbox.push_back(ClientOut::Register);
        }
        if self.kernel.tick_count() == 0 {
            return;
        }
        if let Err(message) = self.watch() {
            tracing::error!(target: "almadar::client", %message, "the traits a [visible] tick follows could not be named");
        }
    }

    fn next_input(&self) -> Option<(u64, Posted)> {
        let parked = self.kernel.fold_parked();
        let mut state = self.state.lock();
        let receives = state.receives(parked);
        state.inputs.take_where(|(_, posted)| receives.now(posted)).map(|entry| entry.item)
    }

    /// Whether a run holds the program's process: a parked fold, or a dispatch not yet painted.
    fn parked(&self) -> bool {
        self.kernel.fold_parked() || self.state.lock().beginning.is_some()
    }

    fn has_runnable_input(&self) -> bool {
        let parked = self.kernel.fold_parked();
        let state = self.state.lock();
        let receives = state.receives(parked);
        (!parked && (state.beginning.is_some() || state.reseeding.is_some() || state.folding_job.is_some())) || state.inputs.any(|(_, posted)| receives.now(posted))
    }

    /// The host answered the register with `topology` (none: it has no host): name what the inputs begun before it
    /// await on such a host beyond what they named; what waited to be posted runs next.
    fn declared(&self, topology: Option<HostTopology>) {
        let beyond = {
            let mut state = self.state.lock();
            state.registered = true;
            std::mem::take(&mut state.beyond)
        };
        if let Some(topology) = topology {
            for (input, awaiting) in beyond {
                let awaiting = awaiting.select(topology);
                if !awaiting.is_empty() {
                    self.out(ClientOut::Awaiting { input, awaiting });
                }
            }
        }
    }

    /// Keep what input `input`, begun before the register answer, awaits beyond what it named on a host of each topology.
    fn note_beyond(&self, input: u64, beyond: ByTopology<Vec<AwaitingTrait>>) {
        let mut state = self.state.lock();
        if !(state.registered || beyond.carries.is_empty() && beyond.holds.is_empty()) {
            state.beyond.push((input, beyond));
        }
    }

    /// Ask the host to read the files of the lazy `parts` (orbital, file); the navigation `open` waits for them.
    fn read_lazy(&self, input: u64, parts: Vec<(String, String)>, open: Option<PendingOpen>) {
        let mut state = self.state.lock();
        let ask = state.next_ask;
        state.next_ask += 1;
        let files = parts.iter().map(|(_, file)| file.clone()).collect();
        state.lazy.insert(ask, LazyWait { input, parts, open });
        state.outbox.push_back(ClientOut::ReadLazy { ask, files });
    }

    /// Ask for the lazy files `path`'s page needs that no prefetch has asked for yet.
    fn prefetch(&self, input: u64, path: &str) {
        let runtime = self.kernel.embedded.kernel();
        if runtime.reads_lazy_files() {
            return self.out(ClientOut::done(input, Vec::new(), Vec::new()));
        }
        let files: Vec<(String, String)> = {
            let mut state = self.state.lock();
            runtime.route_lazy_files(path).into_iter().filter(|(orbital, _)| state.prefetching.insert(orbital.clone())).collect()
        };
        if files.is_empty() {
            return self.out(ClientOut::done(input, Vec::new(), Vec::new()));
        }
        self.read_lazy(input, files, None);
    }

    /// The host's register answer, read: the kernel learns the topology and the posts that waited go out; a refusal is
    /// asked again on the next run.
    fn registered_with(&self, input: u64, declared: Result<crate::client::bridge::HostTopology, BridgeError>) {
        match declared {
            Ok(topology) => {
                self.kernel.registered(topology);
                self.declared(Some(topology));
            }
            Err(e) => {
                // The inputs waiting on the register fail with its refusal, so no page waits on a host that turned the
                // program down; later inputs ask again.
                let unstarted = {
                    let mut state = self.state.lock();
                    state.asked = false;
                    state.beyond.clear();
                    std::iter::from_fn(|| state.inputs.take_where(|(_, posted)| matches!(posted, Posted::Job { .. })))
                        .map(|entry| entry.item)
                        .collect::<Vec<_>>()
                };
                self.out(ClientOut::failed_by(input, None, &e));
                for (waiting, posted) in unstarted {
                    if let Posted::Job { flight: Some(flight), .. } = posted {
                        self.kernel.finish_flight(flight);
                    }
                    self.out(ClientOut::unanswered(waiting, None, &e));
                }
            }
        }
    }

    /// The groups that decide the program's `[visible]` ticks, read when first asked for.
    fn presence_groups(&self) -> Result<Vec<(String, Vec<String>)>, String> {
        if let Some(groups) = &self.state.lock().presence.groups {
            return Ok(groups.clone());
        }
        let traits = self.kernel.embedded.kernel().program_surface()?.traits;
        let groups: Vec<(String, Vec<String>)> = traits
            .iter()
            .filter(|t| t.ticks.iter().any(|tick| tick.while_visible))
            .map(|t| {
                let sharing = traits.iter().filter(|other| if t.shared { other.frame_key == t.frame_key } else { other.name == t.name });
                (t.name.clone(), sharing.map(|other| other.name.clone()).collect())
            })
            .collect();
        self.state.lock().presence.groups = Some(groups.clone());
        Ok(groups)
    }

    /// Name the traits whose output the host reports; a program with no `[visible]` tick names none.
    fn watch(&self) -> Result<(), String> {
        let traits: std::collections::BTreeSet<String> = self.presence_groups()?.into_iter().flat_map(|(_, group)| group).collect();
        if !traits.is_empty() {
            self.out(ClientOut::Watch { traits: traits.into_iter().collect() });
        }
        Ok(())
    }

    /// A lazy program was loaded: its traits join the groups, and a host told what to watch is told again.
    fn watch_loaded(&self) -> Result<(), String> {
        let told = self.state.lock().presence.groups.take().is_some();
        if told { self.watch() } else { Ok(()) }
    }

    /// Take where `trait_name`'s output is now, and pause or resume the `[visible]` ticks it decides (EXEC-TICK-4).
    fn shown(&self, trait_name: String, output: TraitOutput) -> Result<(), String> {
        let groups = self.presence_groups()?;
        let decided: Vec<(String, bool)> = {
            let mut state = self.state.lock();
            state.presence.shown.insert(trait_name.clone(), output);
            let shown = &state.presence.shown;
            groups
                .into_iter()
                .filter(|(_, group)| group.contains(&trait_name))
                .map(|(ticking, group)| (ticking, group_on_screen(&group, shown)))
                .collect()
        };
        for (ticking, on_screen) in decided {
            self.kernel.embedded.set_trait_on_screen(&ticking, on_screen);
        }
        Ok(())
    }

    /// The host read the lazy files: load their programs together and continue the navigation that waited on them. A file
    /// that could not be read or loaded fails alone: the others are loaded.
    fn lazy_read(&self, input: u64, ask: u64, answers: Vec<LazyAnswer>) {
        let Some(LazyWait { input: owner, parts, open }) = self.state.lock().lazy.remove(&ask) else {
            return self.out(ClientOut::failed(input, None, format!("a lazy read came for ask {ask}, which no navigation is waiting on")));
        };
        {
            let mut state = self.state.lock();
            for (orbital, _) in &parts {
                state.prefetching.remove(orbital);
            }
        }
        let runtime = self.kernel.embedded.kernel();
        let mut failures = Vec::new();
        if answers.len() != parts.len() {
            failures.push(format!("the host answered {} of {} lazy files", answers.len(), parts.len()));
        }
        let mut programs = Vec::new();
        let mut more_islands = Vec::new();
        for ((orbital, file), answer) in parts.into_iter().zip(answers) {
            // A prefetch and a navigation can both ask for one file: the answer that comes second finds it loaded.
            if !runtime.lazy_orbital_pending(&orbital) {
                continue;
            }
            match answer {
                LazyAnswer::Read { text, islands } => match orbital_core_base::schema::parse_schema(&text) {
                    Ok(schema) => {
                        programs.push((orbital, schema));
                        more_islands.extend(islands);
                    }
                    Err(e) => failures.push(format!("{file}: {e}")),
                },
                LazyAnswer::Unreadable { message } => failures.push(format!("{file}: {message}")),
            }
        }
        let loaded = self.kernel.embedded.load_lazy_orbitals(programs);
        let installed = runtime.install_more_islands(&more_islands);
        failures.extend([loaded, installed, self.watch_loaded()].into_iter().filter_map(Result::err));
        let failed = (!failures.is_empty()).then(|| failures.join("; "));
        let Some(open) = open else {
            if let Some(reason) = failed {
                tracing::warn!(target: "almadar::client", reason = %reason, "prefetch: a lazy program could not be read; the navigation to it reads it again");
            }
            return self.out(ClientOut::done(owner, Vec::new(), Vec::new()));
        };
        if let Some(reason) = failed {
            return self.out(ClientOut::failed(owner, None, format!("Could not open {}: {reason}", open.path)));
        }
        self.open_page(owner, &open.path, open.explicit.as_ref(), open.crumb.as_deref(), open.step, open.redirected);
    }

    /// Make `visit` the open page, keeping the page it leaves unless going back, and answer the history step the host
    /// applies: the first page opened replaces the host's entry.
    fn record_visit(&self, visit: Visit, step: HistoryStep) -> HistoryStep {
        let mut state = self.state.lock();
        let pages = &mut state.pages;
        pages.restart_at = None;
        pages.waiting = false;
        match pages.current.replace(visit) {
            Some(left) if step != HistoryStep::Back => {
                pages.history.push(left);
                step
            }
            Some(_) => step,
            None if step == HistoryStep::Push => HistoryStep::Replace,
            None => step,
        }
    }

    /// Whether the credential just told changes what the open page may do: it waited for one, it is the host's sign-in
    /// page, or it is now denied. A page already mounted stays as it was opened: entering it again mounts nothing, and
    /// the host would paint that in its place (G-CROSS-1306).
    fn credential_moves_page(&self) -> bool {
        let (path, waiting) = {
            let state = self.state.lock();
            let Some(current) = &state.pages.current else { return false };
            (current.path.clone(), state.pages.waiting)
        };
        waiting
            || orbital_core_base::schema::types::is_host_sign_in_route(&path)
            || !matches!(self.kernel.page_circuit(&path), Ok(circuit) if !matches!(circuit.access, crate::kernel::page_circuit::PageAccessVerdict::Denied { .. }))
    }

    /// Put the opened page on its orbital's trail: a page already on it cuts the trail back to it (taking the crumb when
    /// one is given), and an orbital's first page starts from the page's declared ancestors. Answers the open trail.
    fn follow_trail(&self, circuit: &crate::kernel::page_circuit::PageCircuit, path: &str, crumb: Option<&str>) -> Vec<Crumb> {
        let mut state = self.state.lock();
        let (Some(orbital), Some(page), false) = (circuit.orbital.clone(), circuit.page.clone(), circuit.not_found) else {
            state.pages.trail_orbital = None;
            return Vec::new();
        };
        let href = trail_href(path);
        let crumb = crumb.filter(|crumb| !crumb.is_empty()).map(str::to_string);
        let trail = state.pages.trails.entry(orbital.clone()).or_default();
        if trail.is_empty() {
            trail.extend(circuit.ancestors.iter().map(|ancestor| TrailEntry {
                href: trail_href(&ancestor.path),
                page: ancestor.page.clone(),
                label: None,
                page_label: ancestor.label.clone(),
            }));
        }
        match trail.iter().position(|entry| entry.href == href) {
            Some(at) => {
                trail.truncate(at + 1);
                if crumb.is_some() {
                    trail[at].label = crumb;
                }
            }
            None => trail.push(TrailEntry { href, page, label: crumb, page_label: circuit.label.clone() }),
        }
        state.pages.trail_orbital = Some(orbital);
        let trails = state.pages.trails.clone();
        state.outbox.push_back(ClientOut::KeepTrails { trails });
        state.pages.crumbs()
    }

    /// The page each navigation item reaches, with the item's label; an item reaching no page is skipped.
    fn nav_item_labels(&self, items: &[NavItem], labels: &mut BTreeMap<String, String>) {
        for item in items {
            if !item.label.is_empty() {
                if let Ok(circuit) = self.kernel.embedded.page_circuit(None, Some(&item.href)) {
                    if let (Some(page), false) = (circuit.page, circuit.not_found) {
                        labels.insert(page, item.label.clone());
                    }
                }
            }
        }
    }

    /// Mount `seeds` for `route`: each seed's lifecycle event, then one mount leg per owning orbital ([`ClientIn::Mount`]).
    fn mount(&self, input: u64, route: Option<&str>, crumb: Option<&str>, seeds: &[MountSeed], payload: Value) {
        {
            let mut state = self.state.lock();
            state.mounting = Some(input);
            // A page mounting again paints what a failed mount left blank, so its requests may take the notice away.
            if route.is_some() && state.noticed.is_some() {
                state.noticed = Some(Noticed::Since(state.next_ask));
            }
        }
        match self.kernel.begin_route_mount_seeded(route, crumb, seeds, payload) {
            Ok(begun) => {
                let seeds = begun
                    .begun()
                    .map(|seed| MountedSeed {
                        trait_name: seed.trait_name().to_string(),
                        event: seed.event().to_string(),
                        mode: seed.mode(),
                        response: seed.local.clone(),
                    })
                    .collect();
                self.out(ClientOut::Mounted { input, seeds, awaiting: begun.awaiting().cloned().collect(), embedded: self.embedded_traits() });
                self.note_beyond(input, beyond_of(|topology| begun.awaiting_beyond(topology)));
                self.enqueue(input, begun.flight.as_ref(), ClientKernel::mount_job(&begun));
            }
            Err(failed) => {
                let mut out = ClientOut::failed_by(input, None, &failed.error);
                if let (ClientOut::Failed { trait_name, event, .. }, Some(seed)) = (&mut out, failed.seed) {
                    *trait_name = Some(seed.r#trait);
                    *event = Some(seed.event.as_str().to_string());
                }
                self.out(out);
            }
        }
    }

    /// [`ClientOut::Mounted`]'s `embedded`, by the kernel's embed index.
    fn embedded_traits(&self) -> Vec<String> {
        let program = self.kernel.embedded.kernel().program();
        let mut embedded: Vec<String> = program.trait_definitions.keys().filter(|name| !program.embed_index.ancestors(name).is_empty()).cloned().collect();
        embedded.sort_unstable();
        embedded
    }

    /// Open the page `path` names ([`ClientIn::Navigate`]): answer [`ClientOut::Page`], keep the page left as `step`
    /// says, follow the route's locale, enter the page and mount it. A denied page mounts nothing and opens its
    /// declared sign-in page instead, once.
    fn open_page(&self, input: u64, path: &str, explicit: Option<&Value>, crumb: Option<&str>, step: HistoryStep, redirected: bool) {
        // "/" answered by the opening page takes that page's address: replaced, so Back never passes through "/".
        let address = self.kernel.embedded.kernel().route_address(path);
        let readdressed = address != path;
        let step = if readdressed && step == HistoryStep::Keep { HistoryStep::Replace } else { step };
        let path: &str = &address;
        if !self.load_route_files(input, path, explicit, crumb, step, redirected) {
            return;
        }
        if orbital_core_base::schema::types::is_host_sign_in_route(path) {
            return self.open_sign_in_screen(input, path, explicit, step);
        }
        let circuit = match self.kernel.page_circuit(path) {
            Ok(circuit) => circuit,
            Err(e) => return self.out(ClientOut::failed_by(input, None, &e)),
        };
        let opening = Opening { input, path, circuit: &circuit };
        let Some(page) = circuit.page.clone() else {
            tracing::warn!(target: "almadar::client", path = %path, "navigate: no page matches");
            self.out(opening.page(&Default::default(), HistoryStep::Keep, Vec::new(), Vec::new()));
            return self.out(ClientOut::done(input, Vec::new(), Vec::new()));
        };
        if let crate::kernel::page_circuit::PageAccessVerdict::Denied { sign_in, return_to } = &circuit.access {
            return self.open_denied(&opening, sign_in.as_deref(), return_to.as_str(), step, redirected);
        }
        let mut params = circuit.pattern.as_deref().and_then(|pattern| orbital_core_base::route::route_params(pattern, path)).unwrap_or_default();
        if let Some(Value::Object(explicit)) = explicit {
            params.extend(explicit.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
        let visit = Visit { path: path.to_string(), page, params };
        if step == HistoryStep::Replace && !redirected && self.rewrite_in_place(&opening, &visit) {
            return;
        }
        let already_open = self.state.lock().pages.current.as_ref().is_some_and(|current| current.page == visit.page && current.params == visit.params);
        if already_open {
            // The host's bar still shows "/".
            if readdressed {
                return self.answer_rewritten(&opening, &visit);
            }
            return self.out(ClientOut::done(input, Vec::new(), Vec::new()));
        }
        if circuit.access == crate::kernel::page_circuit::PageAccessVerdict::Pending {
            let history = self.record_visit(visit.clone(), step);
            self.state.lock().pages.waiting = true;
            self.out(opening.page(&visit.params, history, Vec::new(), Vec::new()));
            return self.out(ClientOut::done(input, Vec::new(), Vec::new()));
        }
        self.mount_page(&opening, visit, crumb, step);
    }

    /// Load the lazy programs `path` needs; false when the navigation stops here (it waits on a read, or failed).
    fn load_route_files(&self, input: u64, path: &str, explicit: Option<&Value>, crumb: Option<&str>, step: HistoryStep, redirected: bool) -> bool {
        let runtime = self.kernel.embedded.kernel();
        if !runtime.reads_lazy_files() {
            let files = runtime.route_lazy_files(path);
            if !files.is_empty() {
                let open = PendingOpen {
                    path: path.to_string(),
                    explicit: explicit.cloned(),
                    crumb: crumb.map(str::to_string),
                    step,
                    redirected,
                };
                self.read_lazy(input, files, Some(open));
                return false;
            }
        } else {
            let mut programs = Vec::new();
            let mut failures = Vec::new();
            for (orbital, file) in runtime.route_lazy_files(path) {
                match runtime.read_lazy_in_place(&file) {
                    Ok(program) => programs.push((orbital, program.schema)),
                    Err(e) => failures.push(format!("{file}: {e}")),
                }
            }
            failures.extend(self.kernel.embedded.load_lazy_orbitals(programs).err());
            if !failures.is_empty() {
                self.out(ClientOut::failed(input, None, format!("Could not open {path}: {}", failures.join("; "))));
                return false;
            }
        }
        true
    }

    fn open_sign_in_screen(&self, input: u64, path: &str, explicit: Option<&Value>, step: HistoryStep) {
        // A location post for the open sign-in screen names no params: it keeps the ones the screen has.
        let mut params = orbital_core_base::value::ValueMap::default();
        if explicit.is_none() {
            let state = self.state.lock();
            if let Some(open) = state.pages.current.as_ref().filter(|open| orbital_core_base::schema::types::is_host_sign_in_route(&open.path)) {
                params = open.params.clone();
            }
        }
        let pattern = format!("{}?returnTo", orbital_core_base::schema::types::HOST_SIGN_IN_ROUTE);
        if let Some(query) = orbital_core_base::route::route_params(&pattern, path) {
            params.extend(query.into_iter().filter(|(_, value)| value.as_str() != Some("")));
        }
        if let Some(Value::Object(explicit)) = explicit {
            params.extend(explicit.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
        if self.kernel.embedded.kernel().host_credential() == Some(crate::kernel::page_circuit::HostCredential::Held) {
            return match self.landing(&params) {
                Ok(Some(landing)) => self.open_page(input, &landing, None, None, HistoryStep::Replace, false),
                Ok(None) => self.out(ClientOut::done(input, Vec::new(), Vec::new())),
                Err(e) => self.out(ClientOut::failed(input, None, e)),
            };
        }
        let visit = Visit { path: path.to_string(), page: String::new(), params: params.clone() };
        let history = self.record_visit(visit, step);
        self.out(ClientOut::Page {
            input,
            path: path.to_string(),
            page: None,
            label: None,
            params: Value::object(params),
            not_found: false,
            host_sign_in: true,
            access: crate::kernel::page_circuit::PageAccessVerdict::Admitted { viewer: None },
            ancestors: Vec::new(),
            history,
            left: Vec::new(),
            trail: Vec::new(),
            locale: None,
            rewritten: false,
        });
        self.out(ClientOut::done(input, Vec::new(), Vec::new()));
    }

    /// Answer a denied page, then open its declared sign-in page unless this open is already that redirect.
    fn open_denied(&self, opening: &Opening<'_>, sign_in: Option<&str>, return_to: &str, step: HistoryStep, redirected: bool) {
        let Opening { input, path, .. } = *opening;
        self.out(opening.page(&Default::default(), HistoryStep::Keep, Vec::new(), Vec::new()));
        // The sign-in page reads where to send the viewer back from its `returnTo` param.
        let back = Value::object([("returnTo".to_string().into(), Value::string(return_to))].into_iter().collect::<orbital_core_base::value::ValueMap>());
        match sign_in.filter(|sign_in| !redirected && *sign_in != path) {
            // An address the host already shows is replaced by the sign-in page's; a navigation pushes it.
            Some(sign_in) => {
                // The host's own screen survives a reload only through its address.
                let address = if orbital_core_base::schema::types::is_host_sign_in_route(sign_in) {
                    format!("{sign_in}?returnTo={}", orbital_core_base::codec::encode_uri_component(return_to))
                } else {
                    sign_in.to_string()
                };
                self.open_page(input, &address, Some(&back), None, if step == HistoryStep::Keep { HistoryStep::Replace } else { step }, true)
            }
            None => self.out(ClientOut::done(input, Vec::new(), Vec::new())),
        }
    }

    /// The program's first page (EXEC-ENDPOINT-3).
    fn first_route(&self) -> Result<Option<String>, String> {
        self.kernel.embedded.page_circuit(None, None).map(|circuit| circuit.route)
    }

    /// Where the host's sign-in screen leads: its `returnTo`, else the program's first page.
    fn landing(&self, params: &orbital_core_base::value::ValueMap) -> Result<Option<String>, String> {
        match return_path(params) {
            Some(path) => Ok(Some(path)),
            None => self.first_route(),
        }
    }

    /// A replace that only changes the open page's query is taken without remounting; false when `visit` is not one.
    fn rewrite_in_place(&self, opening: &Opening<'_>, visit: &Visit) -> bool {
        let query_less = |path: &str| path.split(['?', '#']).next().unwrap_or("").to_string();
        let rewritten = self.state.lock().pages.current.as_ref().is_some_and(|current| {
            current.page == visit.page && current.path != visit.path && query_less(&current.path) == query_less(&visit.path)
        });
        if rewritten {
            self.answer_rewritten(opening, visit);
        }
        rewritten
    }

    /// Take `visit` as the open page without remounting, and have the host replace its address.
    fn answer_rewritten(&self, opening: &Opening<'_>, visit: &Visit) {
        let trail = {
            let mut state = self.state.lock();
            state.pages.current = Some(visit.clone());
            state.pages.crumbs()
        };
        let mut page = opening.page(&visit.params, HistoryStep::Replace, Vec::new(), trail);
        if let ClientOut::Page { rewritten, .. } = &mut page {
            *rewritten = true;
        }
        self.out(page);
        self.out(ClientOut::done(opening.input, Vec::new(), Vec::new()));
    }

    /// Enter the admitted page and mount its seeds.
    fn mount_page(&self, opening: &Opening<'_>, visit: Visit, crumb: Option<&str>, step: HistoryStep) {
        let Opening { input, path, circuit } = *opening;
        self.kernel.follow_route_locale(path);
        // New params on the open path are a new mount: the seeds run again with them.
        let mounted = {
            let state = self.state.lock();
            let viewer_generation = state.pages.viewer_generation;
            let number = match &state.pages.mounted {
                Some(last) if last.path == path && last.viewer_generation == viewer_generation && last.params == visit.params => last.number,
                last => last.as_ref().map_or(0, |last| last.number + 1),
            };
            Mounted { path: path.to_string(), viewer_generation, params: visit.params.clone(), number }
        };
        let mount_key = format!("open:{}", mounted.number);
        match self.kernel.embedded.enter(Some(path), &mount_key, circuit.traits.clone()) {
            Ok(entered) => {
                let locale = self.session_locale();
                {
                    let mut state = self.state.lock();
                    state.pages.entered_locale = locale;
                    state.pages.mounted = Some(mounted);
                }
                let history = self.record_visit(visit.clone(), step);
                let trail = self.follow_trail(circuit, path, crumb);
                let left = entered.left.iter().flat_map(|left| left.traits.iter().cloned()).collect();
                self.out(opening.page(&visit.params, history, left, trail));
                self.release(input, entered.left);
                self.mount(input, Some(path), crumb, &entered.seeds, Value::object(visit.params));
            }
            Err(e) => self.out(ClientOut::failed(input, None, e)),
        }
    }

    fn handle(&self, input: u64, message: Posted, now_ms: u64) {
        let message = match message {
            Posted::In(message) => *message,
            Posted::Read { ask, answer } => return self.answered(input, ask, *answer),
            Posted::Registered(declared) => return self.registered_with(input, declared),
            Posted::Job { flight, job } => return self.start(input, flight, job),
            Posted::Release(left) => return self.post_release(left),
            Posted::Answer { number, answer } => return self.settle_request(input, number, *answer),
            Posted::Reenter => return self.enter_again(input),
        };
        match message {
            ClientIn::Registered { answer } => {
                let declared = match answer {
                    LegAnswer::Answered { status, body } => {
                        if matches!(status, 404 | 405) {
                            tracing::warn!(target: orbital_core_base::logging::ns::BRIDGE, status, "the host has no register route and declared no topology: its circuit state is carried on every leg");
                        }
                        topology_of_register(status, &body)
                    }
                    LegAnswer::Unreachable { message } => Err(BridgeError::Network(message)),
                    LegAnswer::NoHost => {
                        self.kernel.registered_hostless();
                        self.declared(None);
                        return;
                    }
                };
                self.registered_with(input, declared);
            }
            ClientIn::Dispatch { trait_name, entity_id, event, payload } => {
                self.dispatch(input, &trait_name, entity_id.as_deref(), &event, payload.unwrap_or(Value::Null));
            }
            ClientIn::DispatchHeld { trait_name, entity_id, event, held } => match self.kernel.embedded.take_held_payload(held) {
                Ok(payload) => self.dispatch(input, &trait_name, entity_id.as_deref(), &event, payload),
                Err(e) => self.out(ClientOut::failed(input, None, e)),
            },
            ClientIn::Mount { route, crumb, seeds, payload } => self.mount(input, route.as_deref(), crumb.as_deref(), &seeds, payload.unwrap_or(Value::Null)),
            ClientIn::Navigate { path, params, crumb, replace } => {
                let step = if replace == Some(true) { HistoryStep::Replace } else { HistoryStep::Push };
                self.navigate(input, path, params.as_ref(), crumb.as_deref(), step)
            }
            ClientIn::Location { path } => self.open_page(input, &path, None, None, HistoryStep::Keep, false),
            ClientIn::LazyRead { ask, answers } => self.lazy_read(input, ask, answers),
            ClientIn::Prefetch { path } => self.prefetch(input, &path),
            ClientIn::HostAsked { op, succeeded } => {
                if succeeded && orbital_core_base::language::registry::try_get_operator(&op).is_some_and(|operator| operator.ends_host_credential) {
                    // The credential the host held is gone with it: gated pages close and the sign-in screen opens again.
                    if self.kernel.embedded.kernel().host_credential() == Some(crate::kernel::page_circuit::HostCredential::Held) {
                        return self.credential_changed(input, crate::kernel::page_circuit::HostCredential::Absent, None);
                    }
                    self.forget_identity();
                }
                self.out(ClientOut::done(input, Vec::new(), Vec::new()));
            }
            ClientIn::Start => match self.first_route() {
                Ok(Some(route)) => self.open_page(input, &route, None, None, HistoryStep::Replace, false),
                Ok(None) => self.out(ClientOut::Done { input, responses: Vec::new(), rejections: Vec::new(), item: None, external: None, embedded: Some(self.embedded_traits()) }),
                Err(e) => self.out(ClientOut::failed(input, None, e)),
            },
            ClientIn::OpenOrbital { orbital } => {
                let first = self.kernel.embedded.kernel().program_turn().first_page_of_orbital(&orbital);
                match first {
                    Some(path) => self.open_page(input, &path, None, None, HistoryStep::Push, false),
                    None => self.out(ClientOut::failed(input, Some(orbital.clone()), format!("orbital {orbital} has no route page to open"))),
                }
            }
            ClientIn::Reopen => self.reopen(input),
            ClientIn::ViewerChanged => self.viewer_changed(input),
            ClientIn::Credential { credential, subject } => self.credential_changed(input, credential, subject),
            ClientIn::NavigateBack => self.navigate_up(input),
            ClientIn::NavLabel { label } => self.label_page(input, label),
            ClientIn::NavItems { items } => self.label_nav_items(input, &items),
            ClientIn::Back => self.back(input),
            ClientIn::Wake { picture } => self.wake(input, picture, now_ms),
            ClientIn::Enter { route, mount_key, traits } => match self.kernel.embedded.enter(route.as_deref(), &mount_key, traits) {
                Ok(entered) => {
                    let left = entered.left.iter().flat_map(|left| left.traits.iter().cloned()).collect();
                    self.out(ClientOut::Entered { input, seeds: entered.seeds, left });
                    self.release(input, entered.left);
                }
                Err(e) => self.out(ClientOut::failed(input, None, e)),
            },
            ClientIn::Leave { mount_key } => {
                let left = match mount_key {
                    Some(key) => self.kernel.embedded.leave_mount(&key),
                    None => self.kernel.embedded.leave(),
                };
                self.release(input, left);
                self.out(ClientOut::done(input, Vec::new(), Vec::new()));
            }
            ClientIn::KeptPending => self.state.lock().kept_wait = Some((input, now_ms.saturating_add(KEPT_WAIT_MS))),
            ClientIn::Kept { identity, locale, trails, unread } => self.restore_kept(input, identity, locale, trails, unread),
            ClientIn::Shown { trait_name, output } => match self.shown(trait_name, output) {
                Ok(()) => self.out(ClientOut::done(input, Vec::new(), Vec::new())),
                Err(message) => self.out(ClientOut::failed(input, None, message)),
            },
            ClientIn::ViewerLocale { locale } => match self.kernel.set_viewer_locale(locale) {
                Ok(()) => self.out(ClientOut::done(input, Vec::new(), Vec::new())),
                Err(e) => self.out(ClientOut::failed(input, None, e.to_string())),
            },
            ClientIn::Emit { event, payload, source } => {
                let emitted = orbital_core_base::bus_event::EmittedEvent { event, payload, source, external: None };
                match self.kernel.page_emit_job(&emitted) {
                    Ok(job) => self.enqueue(input, None, job),
                    Err(e) => self.out(ClientOut::failed_by(input, None, &e)),
                }
            }
            ClientIn::Views { frames, feed } => {
                if frames {
                    self.kernel.embedded.frame_resume();
                } else {
                    self.kernel.embedded.frame_pause();
                }
                if feed {
                    self.state.lock().feed.wanted = true;
                } else {
                    self.feed_stop();
                }
                self.out(ClientOut::done(input, Vec::new(), Vec::new()));
            }
            ClientIn::FeedOpened => {
                let mut state = self.state.lock();
                state.feed.stream = Stream::Open;
                state.feed.refused_delay = FEED_REOPEN_MS;
                state.feed.told = PageSight::Visible;
                state.requests.heard();
                drop(state);
                self.tell_sight();
            }
            ClientIn::FeedClosed { refused } => self.feed_closed(refused, now_ms),
            ClientIn::Presence { away, leaving } => self.presence(away, leaving, now_ms),
            ClientIn::FeedFrame { id, data } => {
                self.state.lock().requests.heard();
                self.feed_frame(input, id.as_deref(), &data);
            }
            ClientIn::Answer { ask, answer } => {
                let answer = match answer {
                    LegAnswer::Answered { status, body } => answer_of_leg(status, &body),
                    LegAnswer::Unreachable { message } => Err(BridgeError::Network(message)),
                    LegAnswer::NoHost => Err(BridgeError::InvalidRequest("this host has no server".into())),
                };
                self.answered(input, ask, answer);
            }
        }
    }

    /// Navigate to `path`; a bare query keeps the open page's path.
    fn navigate(&self, input: u64, path: String, params: Option<&Value>, crumb: Option<&str>, step: HistoryStep) {
        let path = if path.starts_with('?') {
            let open = self.state.lock().pages.current.as_ref().map(|current| current.path.split(['?', '#']).next().unwrap_or("").to_string());
            let Some(open) = open else {
                return self.out(ClientOut::failed(input, None, format!("navigate to {path}: no page is open to take the path from")));
            };
            format!("{open}{}", if path == "?" { "" } else { path.as_str() })
        } else {
            path
        };
        if crate::host_contract::is_outside_address(&path) {
            return self.out(ClientOut::Done { input, responses: Vec::new(), rejections: Vec::new(), item: None, external: Some(path), embedded: None });
        }
        self.open_page(input, &path, params, crumb, step, false)
    }

    /// Drop the identity this client holds and has its host keep: with no credential it admits no page (EXEC-IDENTITY-4).
    fn forget_identity(&self) {
        let held = self.kernel.embedded.session_identity_frame();
        let signed_in = held.as_ref().is_some_and(|frame| frame.user.is_some());
        {
            let mut state = self.state.lock();
            state.kept.identity = None;
            state.kept.signed_out = held;
            state.outbox.push_back(ClientOut::KeepIdentity { identity: None });
        }
        if signed_in && self.kernel.embedded.kernel().host_credential() == Some(crate::kernel::page_circuit::HostCredential::Absent) {
            self.kernel.embedded.mirror_anonymous();
        }
    }

    fn viewer_changed(&self, input: u64) {
        self.state.lock().pages.viewer_generation += 1;
        self.enter_again(input);
    }

    fn reopen(&self, input: u64) {
        if let Some(mounted) = self.state.lock().pages.mounted.as_mut() {
            mounted.number += 1;
        }
        self.enter_again(input);
    }

    fn enter_again(&self, input: u64) {
        let current = self.state.lock().pages.current.take();
        match current {
            Some(visit) => self.open_page(input, &visit.path, Some(&Value::object(visit.params)), None, HistoryStep::Keep, false),
            None => self.out(ClientOut::done(input, Vec::new(), Vec::new())),
        }
    }

    /// The subject of the last held credential: what a client started afresh on this one's credential tells.
    pub fn settled_subject(&self) -> Option<String> {
        self.state.lock().pages.subject.clone()
    }

    fn credential_changed(&self, input: u64, credential: crate::kernel::page_circuit::HostCredential, subject: Option<String>) {
        use crate::kernel::page_circuit::HostCredential::{Absent, Held};
        let changed = self.kernel.embedded.kernel().set_host_credential(credential);
        if changed && credential == Absent {
            let signed_in = self.kernel.embedded.session_identity_frame().is_some_and(|frame| frame.user.is_some());
            let ended = self.state.lock().pages.settled == Some(Held);
            if signed_in || ended {
                self.forget_identity();
            }
        }
        let moves = changed && self.credential_moves_page();
        let moved = {
            let mut state = self.state.lock();
            let subject = subject.filter(|_| credential == Held);
            // Another user while a credential stayed held is another viewer.
            let switched = state.pages.settled == Some(Held) && matches!((&subject, &state.pages.subject), (Some(now), Some(last)) if now != last);
            if credential == Absent || subject.is_some() {
                state.pages.subject = subject;
            }
            (changed || switched).then(|| {
                // The first settle is no change of viewer; one after a restore is, when it settles otherwise than before.
                let settles = matches!(credential, Held | Absent);
                let viewer_changed = switched || (settles && state.pages.settled.is_some_and(|last| last != credential));
                if settles {
                    state.pages.settled = Some(credential);
                }
                if viewer_changed {
                    state.pages.viewer_generation += 1;
                }
                let visit = if viewer_changed || moves { state.pages.current.take() } else { None };
                (viewer_changed, visit)
            })
        };
        let Some((viewer_changed, visit)) = moved else {
            return self.out(ClientOut::done(input, Vec::new(), Vec::new()));
        };
        // The host signed in on its own screen: the viewer goes back to the page it was sent from.
        let landing = match &visit {
            Some(open) if credential == Held && orbital_core_base::schema::types::is_host_sign_in_route(&open.path) => match self.landing(&open.params) {
                Ok(landing) => landing,
                Err(e) => return self.out(ClientOut::failed(input, None, e)),
            },
            open => open.as_ref().map(|open| open.path.clone()),
        };
        // The host restarts before anything opens, so no page mounts twice.
        if viewer_changed {
            // A second change before the restart opened a page lands where the first one would have.
            let path = {
                let mut state = self.state.lock();
                if landing.is_some() {
                    state.pages.restart_at = landing;
                }
                state.pages.restart_at.clone()
            };
            self.out(ClientOut::ViewerChanged { input, path });
            return self.out(ClientOut::done(input, Vec::new(), Vec::new()));
        }
        match (landing, visit) {
            (Some(path), Some(visit)) if path != visit.path => self.open_page(input, &path, None, None, HistoryStep::Replace, false),
            (_, Some(visit)) => self.open_page(input, &visit.path, Some(&Value::object(visit.params)), None, HistoryStep::Keep, false),
            (_, None) => self.out(ClientOut::done(input, Vec::new(), Vec::new())),
        }
    }

    /// Open the page one step up the open trail ([`ClientIn::NavigateBack`]).
    fn navigate_up(&self, input: u64) {
        let target = {
            let state = self.state.lock();
            let pages = &state.pages;
            pages
                .trail_orbital
                .as_ref()
                .and_then(|orbital| pages.trails.get(orbital))
                .filter(|trail| trail.len() >= 2)
                .map(|trail| trail[trail.len() - 2].href.clone())
        };
        match target {
            Some(href) => {
                let visited = {
                    let mut state = self.state.lock();
                    let last = state.pages.history.last().is_some_and(|visit| trail_href(&visit.path) == href);
                    if last { state.pages.history.pop() } else { None }
                };
                match visited {
                    Some(visit) => self.open_page(input, &visit.path, Some(&Value::object(visit.params)), None, HistoryStep::Back, false),
                    None => self.open_page(input, &href, None, None, HistoryStep::Push, false),
                }
            }
            None => self.out(ClientOut::done(input, Vec::new(), Vec::new())),
        }
    }

    fn label_page(&self, input: u64, label: String) {
        let trail = {
            let mut state = self.state.lock();
            let href = state.pages.current.as_ref().map(|visit| trail_href(&visit.path));
            let orbital = state.pages.trail_orbital.clone();
            let entry = match (href, orbital) {
                (Some(href), Some(orbital)) if !label.is_empty() => state
                    .pages
                    .trails
                    .get_mut(&orbital)
                    .and_then(|trail| trail.iter_mut().find(|entry| entry.href == href)),
                _ => None,
            };
            match entry {
                Some(entry) if entry.label.as_deref() != Some(label.as_str()) => {
                    entry.label = Some(label);
                    let trails = state.pages.trails.clone();
                    state.outbox.push_back(ClientOut::KeepTrails { trails });
                    Some(state.pages.crumbs())
                }
                _ => None,
            }
        };
        if let Some(trail) = trail {
            self.out(ClientOut::Trail { input, trail });
        }
        self.out(ClientOut::done(input, Vec::new(), Vec::new()));
    }

    fn label_nav_items(&self, input: u64, items: &[NavItem]) {
        let mut labels = BTreeMap::new();
        self.nav_item_labels(items, &mut labels);
        let trail = {
            let mut state = self.state.lock();
            (state.pages.nav_labels != labels).then(|| {
                state.pages.nav_labels = labels;
                state.pages.crumbs()
            })
        };
        if let Some(trail) = trail {
            self.out(ClientOut::Trail { input, trail });
        }
        self.out(ClientOut::done(input, Vec::new(), Vec::new()));
    }

    fn back(&self, input: u64) {
        let visit = self.state.lock().pages.history.pop();
        match visit {
            Some(visit) => self.open_page(input, &visit.path, Some(&Value::object(visit.params)), None, HistoryStep::Back, false),
            None => self.out(ClientOut::failed(input, None, "navigate-back: no previous page".to_string())),
        }
    }

    fn wake(&self, input: u64, picture: bool, now_ms: u64) {
        self.state.lock().wake = None;
        match self.kernel.begin_frame(now_ms, picture) {
            Ok(Some(begun)) => {
                self.out(ClientOut::Local { input, responses: begun.local().to_vec(), awaiting: begun.awaiting() });
                self.note_beyond(input, beyond_of(|topology| begun.awaiting_beyond(topology)));
                self.enqueue(input, begun.flight.as_ref(), ClientKernel::frame_job(&begun));
            }
            Ok(None) => self.out(ClientOut::done(input, Vec::new(), Vec::new())),
            Err(e) => self.out(ClientOut::failed_by(input, None, &e)),
        }
    }

    /// Take what the host kept from an earlier start ([`ClientIn::Kept`]).
    fn restore_kept(
        &self,
        input: u64,
        identity: Option<FrameIdentity>,
        locale: Option<String>,
        trails: Option<BTreeMap<String, Vec<TrailEntry>>>,
        unread: Option<String>,
    ) {
        let waited = self.state.lock().kept_wait.take();
        if let Some((pending, _)) = waited {
            self.out(ClientOut::done(pending, Vec::new(), Vec::new()));
        }
        if let Some(trails) = trails {
            let mut state = self.state.lock();
            if state.pages.current.is_none() {
                state.pages.trails = trails;
            }
        }
        if let Some(identity) = identity {
            // A kept identity is no credential: a host that already said it holds none has it forgotten.
            if identity.user.is_some() && self.kernel.embedded.kernel().host_credential() == Some(crate::kernel::page_circuit::HostCredential::Absent) {
                self.forget_identity();
            } else {
                self.kernel.embedded.seed_cached_identity(&identity);
            }
        }
        if let Some(locale) = locale {
            self.kernel.embedded.seed_cached_locale(&locale);
        }
        match unread {
            Some(reason) => self.out(ClientOut::failed(input, None, format!("kept store not read ({reason}); started with nothing kept from it"))),
            None => self.out(ClientOut::done(input, Vec::new(), Vec::new())),
        }
    }

    fn feed_stop(&self) {
        let mut state = self.state.lock();
        state.feed.wanted = false;
        state.cancel_reopen();
        if state.feed.stream != Stream::Closed {
            state.feed.stream = Stream::Closed;
            state.outbox.push_back(ClientOut::CloseFeed);
        }
    }

    fn feed_closed(&self, refused: bool, now_ms: u64) {
        let mut state = self.state.lock();
        state.feed.stream = Stream::Closed;
        if state.feed.wanted && !state.feed.paused {
            let wait = if refused {
                let wait = state.feed.refused_delay;
                state.feed.refused_delay = wait.saturating_mul(2).min(FEED_REOPEN_MAX_MS);
                wait
            } else {
                FEED_REOPEN_MS
            };
            state.cancel_reopen();
            let id = state.due.arm(now_ms.saturating_add(wait), FeedDue::Reopen);
            state.feed.reopen = Some(id);
        }
    }

    fn presence(&self, away: bool, leaving: bool, now_ms: u64) {
        self.kernel.embedded.set_away(away);
        {
            let feed = &mut self.state.lock().feed;
            feed.sight = match (leaving || feed.sight == PageSight::Closing, away) {
                (true, _) => PageSight::Closing,
                (false, true) => PageSight::Hidden,
                (false, false) => PageSight::Visible,
            };
        }
        self.tell_sight();
        let mut state = self.state.lock();
        if away {
            if state.feed.away.is_none() {
                let id = state.due.arm(now_ms.saturating_add(FEED_AWAY_CLOSE_MS), FeedDue::Away);
                state.feed.away = Some(id);
            }
        } else {
            if let Some(id) = state.feed.away.take() {
                state.due.cancel(id);
            }
            state.feed.paused = false;
        }
    }

    fn feed_frame(&self, input: u64, id: Option<&str>, data: &str) {
        if !self.state.lock().feed.seen.fresh(id) {
            self.out(ClientOut::done(input, Vec::new(), Vec::new()));
            return;
        }
        match feed::item_of_frame(data) {
            Ok(Some(item)) => {
                let arrived_before = self.kernel.embedded.fold_order().next();
                if self.holds(&item, arrived_before) {
                    self.state.lock().feed.held.push_back(HeldItem { input, arrived_before, item });
                } else {
                    self.fold_feed(input, item);
                }
            }
            Ok(None) => self.out(ClientOut::done(input, Vec::new(), Vec::new())),
            Err(e) => self.out(ClientOut::failed_by(input, None, &BridgeError::Parse(format!("a live frame was not understood: {e}")))),
        }
    }

    /// Whether `item` is a dispatch the host ran after one whose answer is still to fold (EXEC-DIST-9): the client
    /// folds answers and pushes in the order the host sealed them.
    fn awaits_earlier(&self, item: &FeedItem, arrived_before: u64) -> bool {
        match item {
            FeedItem::Dispatch(pushed) => {
                self.kernel.embedded.fold_order().open_before(Some(arrived_before))
                    && pushed.response.frames.as_ref().is_some_and(|delta| self.kernel.embedded.kernel().frames_ahead(delta))
            }
            _ => false,
        }
    }

    /// Whether `item` waits: for an earlier answer, or behind a waiting item of the same sender. A live message of this
    /// client's own running call is part of that call and never waits.
    fn holds(&self, item: &FeedItem, arrived_before: u64) -> bool {
        // Nothing folds over a parked fold, a live message of the running call included.
        if self.parked() {
            return true;
        }
        if let FeedItem::Origin(emitted) = item {
            if self.kernel.origin_caller(emitted).is_some() {
                return false;
            }
        }
        let behind = {
            let state = self.state.lock();
            !state.feed.held.is_empty() && {
                let from = senders(item);
                state.feed.held.iter().any(|held| !senders(&held.item).is_disjoint(&from))
            }
        };
        behind || self.awaits_earlier(item, arrived_before)
    }

    /// The oldest held item, once nothing it waits on is open: a gap still left is the fold's to resync.
    fn release_held(&self) -> Option<(u64, FeedItem)> {
        if self.parked() {
            return None;
        }
        let held = self.state.lock().feed.held.pop_front()?;
        if self.awaits_earlier(&held.item, held.arrived_before) {
            self.state.lock().feed.held.push_front(held);
            return None;
        }
        Some((held.input, held.item))
    }

    fn fold_feed(&self, input: u64, item: FeedItem) {
        let peer = |emitted: &orbital_core_base::bus_event::EmittedEvent, target, trait_name| FeedFolded::Peer { event: emitted.event.clone(), target, trait_name };
        let job = match item {
            FeedItem::Dispatch(pushed) => {
                let folded = FeedFolded::Dispatch {
                    orbital: pushed.orbital_name.clone(),
                    trait_name: pushed.request.target_trait.clone(),
                    event: pushed.request.event.clone(),
                    payload: pushed.request.payload.clone(),
                };
                self.state.lock().folding.insert(input, folded);
                self.kernel.host_dispatch_job(&pushed)
            }
            FeedItem::Peer(emitted) => {
                self.state.lock().folding.insert(input, peer(&emitted, crate::effects::LiveTarget::Peers, None));
                self.kernel.peer_emit_job(&emitted)
            }
            FeedItem::Origin(emitted) => {
                let caller = self.kernel.origin_caller(&emitted);
                self.state.lock().folding.insert(input, peer(&emitted, crate::effects::LiveTarget::Origin, caller.clone()));
                match caller {
                    Some(caller) => self.kernel.origin_emit_job(&caller, &emitted),
                    None => self.kernel.peer_emit_job(&emitted),
                }
            }
            FeedItem::Resync => {
                // The stream is the server's, so what it missed is the server's frames. Holding no versioned record is holding no
                // gap: the fold's own resync asks nothing then either.
                let mut held = self.kernel.embedded.held_frames();
                held.retain(|record| record.at == LegResidence::Server);
                if held.is_empty() {
                    self.out(ClientOut::done(input, Vec::new(), Vec::new()));
                    return;
                }
                let mounted = self.kernel.embedded.reseed_record().mounted;
                let mut units: Vec<Unit> = held
                    .iter()
                    .flat_map(|resync| mounted.iter().map(|mounted| Unit::Resync { orbital: mounted.orbital.clone(), resync: resync.clone() }))
                    .collect();
                units.push(Unit::Rerender);
                Ok(Job::new(Some(EventResponse { success: true, ..Default::default() }), units))
            }
        };
        match job {
            Ok(job) => self.enqueue(input, None, job),
            Err(e) => self.out(ClientOut::failed_by(input, None, &e)),
        }
    }

    fn answered(&self, input: u64, ask: u64, answer: Result<EventResponse, BridgeError>) {
        let lazy = self.state.lock().lazy.remove(&ask);
        if let Some(LazyWait { input: owner, parts, .. }) = lazy {
            let orbitals = parts.iter().map(|(orbital, _)| orbital.as_str()).collect::<Vec<_>>().join(", ");
            return self.out(ClientOut::failed(owner, None, format!("a leg answer came for the lazy read of {orbitals}")));
        }
        let arrived = {
            let mut state = self.state.lock();
            let number = state.requests.arrived(ask, &answer);
            number.and_then(|number| state.requests.out.get(&number).map(|sent| (number, sent.request.op, sent.sent_ns, sent.target.clone())))
        };
        let Some((number, op, sent_ns, target)) = arrived else {
            return self.out(ClientOut::failed(input, None, format!("an answer came for ask {ask}, which nothing is waiting on")));
        };
        let outcome = if matches!(&answer, Ok(response) if response.success) { HopOutcome::Ok } else { HopOutcome::Failed };
        let t_out_ns = sent_ns.and_then(|_| self.kernel.embedded.kernel().hop_clock());
        self.kernel.hop(HopKind::Answer, op, HopFacts { name: Some("leg"), t_in_ns: sent_ns, t_out_ns, outcome, declared_by: leg_transition(&target), ..Default::default() });
        let mut state = self.state.lock();
        let folds = state.requests.out.get(&number).is_some_and(|sent| sent.request.purpose.folds());
        // A release, sight or loss notice is answered without saying the person's request went through.
        if folds && matches!(&answer, Ok(response) if response.success) && matches!(state.noticed, Some(Noticed::Since(from)) if ask >= from) {
            state.noticed = None;
            state.outbox.push_back(ClientOut::NoticeCleared { input });
        }
        // A mount the revival waits for takes its turn when it fails too: one revival covers every request refused before it.
        let revives = state.revivals.each().into_iter().any(|(_, revival)| revival.as_ref().is_some_and(|revival| revival.mounts.contains_key(&number)));
        if folds && (revives || matches!(answer, Ok(_) | Err(BridgeError::SessionEnded(_)))) {
            state.queue(input, Posted::Answer { number, answer: Box::new(answer) });
            return;
        }
        drop(state);
        // It folds nothing, so it has no turn to wait for.
        self.settle_request(input, number, answer);
    }

    /// Request `number` is over with `answer`: its job folds it, a refused session is revived, a failure is reported.
    fn settle_request(&self, input: u64, number: u64, answer: Answer) {
        let removed = self.state.lock().requests.out.remove(&number);
        let Some(Sent { request, .. }) = removed else {
            return self.out(ClientOut::failed(input, None, format!("an answer came for request {number}, which nothing is waiting on")));
        };
        if !request.purpose.folds() {
            let refused = match answer {
                Ok(response) if response.success => None,
                Ok(response) => Some(response.error.unwrap_or_default()),
                Err(e) => Some(e.to_string()),
            };
            match (refused, request.purpose) {
                (Some(error), Purpose::Release { traits }) => {
                    tracing::warn!(target: orbital_core_base::logging::ns::BRIDGE, orbital = %request.orbital, ?traits, %error, "a page's release leg failed");
                }
                (Some(error), Purpose::Sight) => {
                    tracing::warn!(target: orbital_core_base::logging::ns::BRIDGE, orbital = %request.orbital, %error, "the host was not told what the page is");
                }
                (Some(error), _) => {
                    tracing::warn!(target: orbital_core_base::logging::ns::BRIDGE, orbital = %request.orbital, %error, "the host was not told of a lost request");
                }
                (None, _) => {}
            }
            return;
        }
        let to = request.to;
        self.joined_by(to, &answer);
        let mounted = answer.is_ok();
        // A page's own mount the revival counted on: when it fails, the session is mounted by the plan.
        let unmounted = {
            let mut state = self.state.lock();
            state.revivals.get_mut(to).as_mut().is_some_and(|revival| match revival.mounts.remove(&number) {
                Some(orbital) if !mounted && matches!(request.purpose, Purpose::Job { .. }) => revival.orbitals.remove(&orbital),
                _ => false,
            })
        };
        match (answer, request.purpose) {
            (Err(_), purpose) if request.retries.is_some_and(|left| left > 0) => {
                self.send(Request { purpose, retries: request.retries.map(|left| left - 1), ..request });
            }
            (Err(BridgeError::SessionEnded(reason)), purpose @ Purpose::Job { .. }) if request.retries.is_none() => {
                self.revive(vec![(Request { purpose, ..request }, reason)]);
            }
            (answer, Purpose::Job { input, ask }) => self.job_answered(input, to, &request.orbital, ask, answer),
            (Ok(answer), Purpose::Reseed { fold_only_on_success }) => {
                if answer.success || !fold_only_on_success {
                    let slot = self.kernel.holding(self.kernel.embedded.fold_answer_later(request.op, Arc::new(answer), Arc::default(), to, None));
                    let Some(landed) = self.kernel.take_fold(&slot) else {
                        self.state.lock().reseeding = Some((slot, to));
                        return;
                    };
                    self.reseed_landed(to, landed);
                }
            }
            (Err(e), Purpose::Reseed { .. }) => self.revival_failed(to, e),
            (_, Purpose::Release { .. } | Purpose::Tell | Purpose::Sight) => {}
        }
        if unmounted {
            let refused = self.state.lock().revivals.get_mut(to).as_mut().map(|revival| std::mem::take(&mut revival.refused)).unwrap_or_default();
            self.revive(refused);
        }
        self.end_revival(to);
    }

    fn reseed_landed(&self, at: LegResidence, landed: Result<crate::embed::wire::AppliedWire, String>) {
        if let Err(e) = landed {
            self.revival_failed(at, BridgeError::Server(e));
        }
    }

    /// Go on with what waited for a parked fold that has landed.
    fn resume_fold(&self) -> bool {
        if self.kernel.fold_parked() {
            return false;
        }
        if self.resume_begin() {
            return true;
        }
        let reseeding = self.state.lock().reseeding.take();
        if let Some((slot, at)) = reseeding {
            if let Some(landed) = self.kernel.take_fold(&slot) {
                self.reseed_landed(at, landed);
            }
            self.end_revival(at);
            return true;
        }
        let waiting = {
            let mut state = self.state.lock();
            state.folding_job.take().and_then(|input| state.jobs.remove(&input).map(|job| (input, job)))
        };
        let Some((input, (flight, job))) = waiting else { return false };
        self.start(input, flight, job);
        true
    }

    fn revival_failed(&self, at: LegResidence, error: BridgeError) {
        if let Some(revival) = self.state.lock().revivals.get_mut(at) {
            revival.failed.get_or_insert(error);
        }
    }

    /// The kernel each of `refused` went to ended the session it was made under: mount there again what it needs that no
    /// request out mounts already.
    fn revive(&self, refused: Vec<(Request, String)>) {
        for (request, reason) in refused {
            tracing::info!(target: orbital_core_base::logging::ns::BRIDGE, orbital = %request.orbital, %reason, "session refused: mounting again");
            let topology = match self.kernel.topology() {
                Ok(topology) => topology,
                Err(e) => {
                    self.request_failed(request, e);
                    continue;
                }
            };
            let held = SessionHeld { orbital: request.orbital.clone(), entity_id: None, locale: request.leg.locale.clone() };
            let (op, to) = (request.op, request.to);
            let plan = plan_reseed(&self.kernel.embedded, &held, topology, to);
            let mounts: Vec<_> = {
                let mut state = self.state.lock();
                let PortState { requests, revivals, .. } = &mut *state;
                let revival = revivals.get_mut(to).get_or_insert_default();
                revival.retries = plan.retries;
                revival.refused.push((request, reason));
                plan.legs.into_iter().filter(|reseed| revival.needs(requests, to, &reseed.orbital, reseed.leg.mount.as_deref().unwrap_or_default())).collect()
            };
            for reseed in mounts {
                let purpose = Purpose::Reseed { fold_only_on_success: reseed.fold_only_on_success };
                self.send(self.request(reseed.orbital, Box::new(reseed.leg), op, purpose));
            }
        }
    }

    /// Once the session at `at` is set up again, make the refused requests again and then what was made for it meanwhile.
    fn end_revival(&self, at: LegResidence) {
        let ended = {
            let mut state = self.state.lock();
            // A mount whose fold is parked has not mounted yet: [`Self::resume_fold`] ends the revival.
            if state.reseeding.as_ref().is_some_and(|(_, to)| *to == at) {
                return;
            }
            state.revivals.get_mut(at).take_if(|revival| revival.mounts.is_empty())
        };
        let Some(Revival { refused, made, retries, failed, .. }) = ended else { return };
        for (mut request, reason) in refused {
            match (&failed, retries.checked_sub(1)) {
                (None, Some(left)) => {
                    request.retries = Some(left);
                    self.send(request);
                }
                (None, None) => self.request_failed(request, BridgeError::SessionEnded(reason)),
                (Some(e), _) => self.request_failed(request, e.clone()),
            }
        }
        for request in made {
            self.send(request);
        }
    }

    fn request_failed(&self, request: Request, error: BridgeError) {
        if let Purpose::Job { input, ask } = request.purpose {
            self.job_answered(input, request.to, &request.orbital, ask, Err(error));
        }
    }

    /// When a request was lost and later ones wait for it at its kernel, let that kernel know it is not coming. Whether a
    /// request is made for it: it is no input's, so nothing is told of it.
    fn tell_lost(&self) -> bool {
        let Some((at, orbital)) = self.state.lock().requests.untold() else { return false };
        let embedded = &self.kernel.embedded;
        let session = embedded.client_id().to_string();
        let since = embedded.held_frames().into_iter().find(|held| held.session == session && held.at == at).map_or(0, |held| held.since);
        let mut leg = resync_leg(embedded, &FramesResync { session, since, at });
        leg.locale = embedded.kernel().viewer_locale();
        self.send(self.request(orbital, Box::new(leg), None, Purpose::Tell));
        true
    }

    fn request(&self, orbital: String, leg: Box<EventRequest>, op: Option<OpId>, purpose: Purpose) -> Request {
        Request { to: self.kernel.embedded.leg_destination(&leg), orbital, leg, op, purpose, retries: None }
    }

    /// Make the legs that release the traits a page left; their answers fold nothing.
    fn release(&self, input: u64, left: Vec<crate::embed::wire::Left>) {
        let locale = self.kernel.embedded.kernel().viewer_locale();
        for mut left in left {
            if left.leg.locale.is_none() {
                left.leg.locale = locale.clone();
            }
            if self.posts_now() {
                self.post_release(left);
            } else {
                self.state.lock().queue(input, Posted::Release(left));
            }
        }
    }

    /// Post one release leg; a client with no host posts none.
    fn post_release(&self, left: crate::embed::wire::Left) {
        if self.kernel.online() {
            self.send(self.request(left.orbital, Box::new(left.leg), None, Purpose::Release { traits: left.traits }));
        }
    }

    /// Post `request` now, in the next place. While its kernel's session is being set up again it waits for that, unless it
    /// is what sets the session up or what tells the kernel of a loss.
    fn send(&self, mut request: Request) {
        {
            let mut state = self.state.lock();
            let goes_ahead = matches!(request.purpose, Purpose::Reseed { .. } | Purpose::Tell);
            if let Some(revival) = state.revivals.get_mut(request.to).as_mut().filter(|_| !goes_ahead) {
                return revival.made.push(request);
            }
        }
        let sent_ns = self.kernel.embedded.kernel().hop_clock();
        if let Some(op) = request.op {
            request.leg.client_ref = Some(format!("{}:{}", crate::kernel::live_boot_id(), op.number()));
        }
        let target = sent_ns.and_then(|_| request.leg.target_trait.clone().map(|trait_name| (trait_name, request.leg.event.clone())));
        self.kernel.hop(HopKind::Ask, request.op, HopFacts { name: Some("leg"), t_in_ns: sent_ns, declared_by: leg_transition(&target), ..Default::default() });
        let mut state = self.state.lock();
        let ask = state.next_ask;
        state.next_ask += 1;
        let (number, sent) = state.requests.post(ask, request, sent_ns, target);
        let (to, orbital, leg) = (sent.request.to, sent.request.orbital.clone(), sent.request.leg.clone());
        if matches!(sent.request.purpose, Purpose::Reseed { .. }) {
            if let Some(revival) = state.revivals.get_mut(to) {
                revival.mounts.insert(number, orbital.clone());
            }
        }
        state.outbox.push_back(ClientOut::Post { ask, orbital, leg });
    }

    fn dispatch(&self, input: u64, trait_name: &str, entity_id: Option<&str>, event: &str, payload: Value) {
        match self.kernel.post_begin(trait_name, entity_id, event, payload) {
            Ok(beginning) => {
                self.state.lock().beginning = Some((input, beginning));
                self.resume_begin();
            }
            Err(e) => self.out(ClientOut::failed_by(input, None, &e)),
        }
    }

    /// Paint and post what the landed dispatch made.
    fn resume_begin(&self) -> bool {
        let waiting = self.state.lock().beginning.take();
        let Some((input, beginning)) = waiting else { return false };
        let Some(landed) = self.kernel.take_begun(&beginning) else {
            self.state.lock().beginning = Some((input, beginning));
            return false;
        };
        match landed {
            Ok(begun) => {
                if let Some(op) = begun.op {
                    self.state.lock().ops.insert(input, op);
                }
                self.out(ClientOut::Local { input, responses: vec![begun.local.clone()], awaiting: begun.awaiting().to_vec() });
                self.note_beyond(input, beyond_of(|topology| begun.awaiting_beyond(topology)));
                let added = EventResponse { success: true, ..Default::default() };
                self.enqueue(input, begun.flight.as_ref(), ClientKernel::dispatch_job(&begun, added));
            }
            Err(e) => self.out(ClientOut::failed_by(input, None, &e)),
        }
        true
    }

    /// Run `input`'s job, behind those made before it; it settles `flight`.
    fn enqueue(&self, input: u64, flight: Option<&Arc<Flight>>, job: Job) {
        let locale = self.kernel.embedded.kernel().viewer_locale();
        self.state.lock().locales.insert(input, locale);
        if let Some(op) = job.op() {
            self.state.lock().ops.insert(input, op);
        }
        if let Some(flight) = flight {
            if let Err(e) = flight.claim() {
                self.out(ClientOut::failed_by(input, None, &e));
                return;
            }
        }
        let flight = flight.map(|flight| flight.number);
        if self.posts_now() {
            return self.start(input, flight, Box::new(job));
        }
        self.state.lock().queue(input, Posted::Job { flight, job: Box::new(job) });
    }

    /// Whether what is made now is posted now: the register is answered and nothing made before it still waits. What it
    /// already folded paints before any later answer does.
    fn posts_now(&self) -> bool {
        let state = self.state.lock();
        state.registered && !state.inputs.any(|(_, posted)| matches!(posted, Posted::Job { .. } | Posted::Release(_)))
    }

    fn start(&self, input: u64, flight: Option<u64>, mut job: Box<Job>) {
        let advance = job.advance(&self.kernel);
        self.stepped(input, flight, job, advance);
    }

    /// `orbital`'s answer to what `input`'s job asked the kernel at `from`.
    fn job_answered(&self, input: u64, from: LegResidence, orbital: &str, ask: Ask, answer: Answer) {
        let waiting = self.state.lock().jobs.remove(&input);
        let Some((flight, mut job)) = waiting else {
            return self.out(ClientOut::failed(input, None, format!("an answer of {orbital} came for a job that is over")));
        };
        let advance = job.answered(&self.kernel, super::jobs::AnsweredBy { from, flight }, orbital, ask, answer);
        self.stepped(input, flight, job, advance);
    }

    fn stepped(&self, input: u64, flight: Option<u64>, mut job: Box<Job>, advance: Advance) {
        for response in job.take_folded() {
            self.out(ClientOut::Folded { input, response: Box::new(response) });
        }
        match advance {
            Advance::Folding => {
                let mut state = self.state.lock();
                state.folding_job = Some(input);
                state.jobs.insert(input, (flight, job));
            }
            Advance::Post(posts) => {
                let op = job.op();
                let locale = {
                    let mut state = self.state.lock();
                    if job.is_folding() {
                        state.folding_job = Some(input);
                    }
                    state.jobs.insert(input, (flight, job));
                    state.locales.get(&input).cloned().flatten()
                };
                for Post { orbital, mut leg, ask } in posts {
                    if leg.locale.is_none() {
                        leg.locale = locale.clone();
                    }
                    self.send(self.request(orbital, leg, op, Purpose::Job { input, ask }));
                }
            }
            Advance::Done(done) => {
                if let Some(flight) = flight {
                    self.kernel.finish_flight(flight);
                }
                self.out(match done {
                    Ok(responses) => ClientOut::done(input, responses, job.take_surfaced()),
                    Err(e) => {
                        let mut failed = ClientOut::unanswered(input, job.failed_on().map(str::to_string), &e);
                        if let ClientOut::Failed { message, .. } = &mut failed {
                            for (orbital, e) in job.also_failed() {
                                message.push_str("; ");
                                if let Some(orbital) = orbital {
                                    message.push_str(orbital);
                                    message.push_str(": ");
                                }
                                message.push_str(&e.to_string());
                            }
                        }
                        failed
                    }
                });
            }
        }
    }

    /// Tell the host to keep the session's identity and locale when they changed since it was last told.
    fn keep(&self) {
        let identity = self.kernel.embedded.session_identity_frame();
        let locale = self.session_locale();
        let mut state = self.state.lock();
        if let Some(identity) = identity.filter(|identity| state.kept.signed_out.as_ref() != Some(identity)) {
            if identity.user.is_some() {
                state.kept.signed_out = None;
            }
            if state.kept.identity.as_ref() != Some(&identity) {
                state.kept.identity = Some(identity.clone());
                let identity = identity.user.is_some().then_some(identity);
                state.outbox.push_back(ClientOut::KeepIdentity { identity });
            }
        }
        let changed = match &state.kept.locale {
            None => locale.is_some(),
            Some(kept) => *kept != locale,
        };
        if changed {
            state.kept.locale = Some(locale.clone());
            state.outbox.push_back(ClientOut::KeepLocale { locale });
        }
    }

    /// What the answer of the kernel at `from` says of the session the live stream joins, the server's: an accepted one
    /// means the server has it, `SESSION_ENDED` that it does not.
    fn joined_by(&self, from: LegResidence, answer: &Result<EventResponse, BridgeError>) {
        if from != LegResidence::Server {
            return;
        }
        {
            let mut state = self.state.lock();
            match answer {
                Ok(_) => state.feed.joined = true,
                Err(BridgeError::SessionEnded(_)) => state.feed.joined = false,
                Err(_) => {}
            }
        }
        self.tell_sight();
    }

    /// Ask for the stream when the page wants one, none is open, opening or waiting to reopen, and no first leg is on its way.
    fn open_feed(&self) {
        let mut state = self.state.lock();
        let registering = state.asked && !state.registered;
        let on_its_way = registering
            || state.kept_wait.is_some()
            || !state.lazy.is_empty()
            || !state.requests.out.is_empty()
            || state.inputs.any(|(_, posted)| !matches!(posted, Posted::Release(_)));
        let feed = &mut state.feed;
        if !feed.wanted || feed.paused || (!feed.joined && on_its_way) || feed.stream != Stream::Closed || feed.reopen.is_some() {
            return;
        }
        feed.stream = Stream::Opening;
        let since = feed.seen.since();
        state.outbox.push_back(ClientOut::OpenFeed { since });
    }

    /// The kept store did not answer in time: what waited for it runs with nothing kept, and the wait answers failed.
    fn kept_due(&self, now_ms: u64) {
        let due = {
            let mut state = self.state.lock();
            state.kept_wait.take_if(|(_, until)| now_ms >= *until)
        };
        if let Some((input, _)) = due {
            self.out(ClientOut::failed(input, None, format!("kept store did not answer in {KEPT_WAIT_MS} ms; started with nothing kept from it")));
        }
    }

    /// Tell the host what the page is when that changed. Told as it happens: a hidden page may be stopped before its stream
    /// closes. A visible page that closes under an open stream says nothing: its stream closing does.
    fn tell_sight(&self) {
        if !self.kernel.online() {
            return;
        }
        let sight = {
            let feed = &mut self.state.lock().feed;
            if !feed.joined || feed.told == feed.sight || (feed.stream == Stream::Open && (feed.told, feed.sight) == (PageSight::Visible, PageSight::Closing)) {
                return;
            }
            feed.told = feed.sight;
            feed.sight
        };
        let embedded = &self.kernel.embedded;
        let Some(orbital) = embedded.kernel().list_orbitals().into_iter().next() else { return };
        let leg = EventRequest {
            client_id: Some(embedded.client_id().to_string()),
            locale: embedded.kernel().viewer_locale(),
            sight: Some(sight),
            ..Default::default()
        };
        self.send(self.request(orbital.name, Box::new(leg), None, Purpose::Sight));
    }

    /// The stream's deadlines that came by `now_ms`: close it for a page away too long, ask for it again after a drop.
    fn feed_due(&self, now_ms: u64) {
        let mut state = self.state.lock();
        while let Some(due) = state.due.take_due(now_ms) {
            match due {
                FeedDue::Away => {
                    state.feed.away = None;
                    state.feed.paused = true;
                    state.cancel_reopen();
                    if state.feed.stream != Stream::Closed {
                        state.feed.stream = Stream::Closed;
                        state.outbox.push_back(ClientOut::CloseFeed);
                    }
                }
                FeedDue::Reopen => state.feed.reopen = None,
            }
        }
    }

    /// Tell the host when to wake the kernel next, when that instant changed: the kernel's own ticks and deadlines, and
    /// the stream's.
    fn name_next_wake(&self, now_ms: u64) {
        let next = self.kernel.embedded.next_wake(now_ms);
        // A parked fold holds every wake back, so a due tick names none: the host's answer runs the port again.
        let held = self.kernel.fold_parked();
        let picture = next.picture && !held;
        let ticks = next.in_ms.filter(|_| !held).map(|wait| now_ms.saturating_add(wait));
        let mut state = self.state.lock();
        let kept = state.kept_wait.map(|(_, until)| until);
        let traced = state.trace.as_ref().and_then(|trace| trace.due);
        let at = [ticks, state.due.next_due_ms(), kept, traced].into_iter().flatten().min();
        let in_ms = at.map(|at| at.saturating_sub(now_ms));
        let named = (at, picture);
        if state.wake != Some(named) {
            state.wake = Some(named);
            state.outbox.push_back(ClientOut::NextWake { in_ms, picture });
        }
    }
}

/// What an input awaits beyond what it named, on a host of each topology.
fn beyond_of(beyond: impl Fn(HostTopology) -> Vec<AwaitingTrait>) -> ByTopology<Vec<AwaitingTrait>> {
    ByTopology { carries: beyond(HostTopology::CarriesCircuitState), holds: beyond(HostTopology::HoldsCircuitState) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn port() -> ClientPort {
        let schema = orbital_core_base::json_value::from_json_value(&serde_json::json!({
            "name": "queue", "typeContractVersion": 1, "orbitals": [{
                "name": "Items",
                "entity": { "name": "Item", "fields": [{ "name": "id", "type": "string" }] },
                "traits": []
            }]
        }))
        .unwrap();
        ClientPort::new(schema, "t", crate::support::SCHEDULER).unwrap()
    }

    fn job(flight: Option<u64>) -> Posted {
        Posted::Job { flight, job: Box::new(Job::new(None, Vec::new())) }
    }

    fn taken(port: &ClientPort) -> Option<u64> {
        port.next_input().map(|(input, _)| input)
    }

    fn requested(state: &mut PortState, input: u64) -> u64 {
        let purpose = Purpose::Reseed { fold_only_on_success: true };
        let request = Request { to: LegResidence::Server, orbital: "Items".into(), leg: Box::default(), op: None, purpose, retries: None };
        state.requests.post(input, request, None, None).0
    }

    fn answer(number: u64) -> Posted {
        Posted::Answer { number, answer: Box::new(Ok(EventResponse::default())) }
    }

    #[test]
    fn client_inputs_run_by_the_one_pick_rule() {
        let port = port();
        {
            let mut state = port.state.lock();
            state.registered = true;
            state.queue(10, Posted::Reenter);
            state.queue(11, job(Some(2)));
            state.queue(12, job(Some(1)));
            state.queue(13, job(None));
            let ranks: Vec<(String, u8)> = state.inputs.rows(|(input, _)| Some(input.to_string())).into_iter().map(|(name, rank, _)| (name, rank)).collect();
            let expected: Vec<(String, u8)> = [("11", 0), ("12", 0), ("13", 0), ("10", 1)].iter().map(|(name, rank)| (name.to_string(), *rank)).collect();
            assert_eq!(ranks, expected);
        }
        let ran: Vec<u64> = std::iter::from_fn(|| taken(&port)).collect();
        assert_eq!(ran, [11, 12, 13, 10], "jobs in the order they were made, then new inputs");
    }

    #[test]
    fn control_an_answer_waits_for_the_requests_posted_before_its_own() {
        let port = port();
        let first = {
            let mut state = port.state.lock();
            let first = requested(&mut state, 1);
            let second = requested(&mut state, 2);
            state.queue(10, answer(second));
            first
        };
        assert!(!port.has_runnable_input());
        assert_eq!(taken(&port), None);
        port.state.lock().queue(11, answer(first));
        assert_eq!(taken(&port), Some(11));
        port.state.lock().requests.out.remove(&first);
        assert_eq!(taken(&port), Some(10));
    }

    #[test]
    fn control_a_job_waits_for_the_register_answer() {
        let port = port();
        port.state.lock().queue(10, job(None));
        assert!(!port.has_runnable_input());
        port.state.lock().registered = true;
        assert_eq!(taken(&port), Some(10));
    }

    #[test]
    fn feed_reopen_is_named_as_the_next_wake() {
        let port = port();
        port.state.lock().registered = true;
        let outs = |port: &ClientPort| std::iter::from_fn(|| port.take()).collect::<Vec<_>>();
        port.post(ClientIn::Views { frames: true, feed: true });
        port.run(0);
        assert!(outs(&port).iter().any(|out| matches!(out, ClientOut::OpenFeed { .. })));
        port.post(ClientIn::FeedClosed { refused: false });
        port.run(100);
        let dropped = outs(&port);
        assert!(dropped.iter().any(|out| matches!(out, ClientOut::NextWake { in_ms: Some(FEED_REOPEN_MS), .. })), "{dropped:?}");
        port.run(100 + FEED_REOPEN_MS);
        let due = outs(&port);
        assert!(due.iter().any(|out| matches!(out, ClientOut::OpenFeed { .. })), "{due:?}");
    }
}
