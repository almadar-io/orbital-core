//! The step-running methods of a [`Turn`](crate::kernel::Turn), for tests only (G-ORBITAL-CORE-379): a host never runs a
//! step on its own thread, it posts through the scheduler's door (`post_dispatch`, EXEC-CONC-0). The methods are
//! `pub(crate)`; a test that drives a step directly brings this trait into scope (`use …::kernel::TurnSteps as _`), and
//! only the `test-support` feature builds it.

use super::*;
use super::dispatch_run::InboundStart;
use crate::effects::response::MountSeed;
use crate::resumable::{DispatchContinuation, DispatchError, DispatchOutcomes, IoAnswer, IoReply, IoRequest, Progress, ResolveContinuation, ResolveProgress};
use orbital_core_base::envelope::{Envelope, EnvelopeVerdict};

macro_rules! turn_steps {
    ($(fn $name:ident $(<$life:lifetime>)? (&self $(, $arg:ident: $of:ty)*) -> $out:ty;)*) => {
        pub trait TurnSteps {
            $(fn $name $(<$life>)? (&self $(, $arg: $of)*) -> $out;)*
        }

        impl TurnSteps for crate::kernel::Turn<'_> {
            $(fn $name $(<$life>)? (&self $(, $arg: $of)*) -> $out {
                crate::kernel::Turn::$name(self $(, $arg)*)
            })*
        }
    };
}

turn_steps! {
    fn dispatch_with_server_leg(&self, orbital: &str, trait_name: &str, entity_id: Option<&str>, event: &str, payload: Value, client_id: Option<&str>) -> Result<ClientDispatch, KernelError>;
    fn deliver_emit_to_listeners(&self, emitted: &orbital_core_base::bus_event::EmittedEvent) -> Result<Vec<(String, ProcessEventResult)>, KernelError>;
    fn deliver_origin_emit_to_listeners(&self, emitted: &orbital_core_base::bus_event::EmittedEvent) -> Result<Vec<(String, ProcessEventResult)>, KernelError>;
    fn dispatch_route(&self, site: &CallSite, key: &str, event: String, payload: Value, failed: bool, answer: &dyn Fn(&IoRequest) -> IoAnswer) -> DeliveredCompletion;
    fn process_event(&self, trait_name: &str, entity_id: Option<&str>, event_name: &str, payload: Value) -> Result<ProcessEventResult, KernelError>;
    fn dispatch(&self, trait_name: &str, entity_id: Option<&str>, event_name: &str, payload: Value) -> Result<Vec<(String, ProcessEventResult)>, KernelError>;
    fn dispatch_continuing(&self, trait_name: &str, entity_id: Option<&str>, event_name: &str, payload: Value, delivery: Option<&DeliveryRecord>, log: Option<&DispatchLog>) -> Result<Vec<(String, ProcessEventResult)>, KernelError>;
    fn dispatch_each(&self, traits: &[String], entity_id: Option<&str>, event_name: &str, payload: Value) -> Result<Vec<(String, ProcessEventResult)>, KernelError>;
    fn start_dispatch_each(&self, traits: &[String], entity_id: Option<&str>, event_name: &str, payload: Value, delivery: Option<&DeliveryRecord>, log: Option<&DispatchLog>) -> Result<Progress<DispatchOutcomes>, DispatchError>;
    fn dispatch_mount(&self, seeds: &[MountSeed], entity_id: Option<&str>, payload: Value) -> Result<Vec<(String, ProcessEventResult)>, KernelError>;
    fn dispatch_route_mount(&self, route: Option<&str>, seeds: &[MountSeed], entity_id: Option<&str>, payload: Value) -> Result<Vec<(String, ProcessEventResult)>, KernelError>;
    fn dispatch_route_mount_crumbed(&self, route: Option<&str>, crumb: Option<&str>, seeds: &[MountSeed], entity_id: Option<&str>, payload: Value) -> Result<Vec<(String, ProcessEventResult)>, KernelError>;
    fn start_dispatch(&self, trait_name: &str, entity_id: Option<&str>, event_name: &str, payload: Value, delivery: Option<&DeliveryRecord>, log: Option<&DispatchLog>) -> Result<Progress<DispatchOutcomes>, DispatchError>;
    fn start_dispatch_mount(&self, seeds: &[MountSeed], entity_id: Option<&str>, payload: Value) -> Result<Progress<DispatchOutcomes>, DispatchError>;
    fn start_dispatch_route_mount(&self, route: Option<&str>, seeds: &[MountSeed], entity_id: Option<&str>, payload: Value) -> Result<Progress<DispatchOutcomes>, DispatchError>;
    fn start_dispatch_route_mount_crumbed(&self, route: Option<&str>, crumb: Option<&str>, seeds: &[MountSeed], entity_id: Option<&str>, payload: Value) -> Result<Progress<DispatchOutcomes>, DispatchError>;
    fn start_dispatch_route_mount_owed(&self, route: Option<&str>, crumb: Option<&str>, seeds: &[MountSeed], owed: &HashSet<String>, entity_id: Option<&str>, payload: Value) -> Result<Progress<DispatchOutcomes>, DispatchError>;
    fn resume(&self, continuation: DispatchContinuation, replies: Vec<IoReply>) -> Result<Progress<DispatchOutcomes>, DispatchError>;
    fn start_dispatch_tick(&self, trait_name: &str, entity_id: Option<&str>, tick_name: &str) -> Result<Progress<DispatchOutcomes>, DispatchError>;
    fn start_isolated_step(&self, trait_name: &str, row: Option<&str>, event_name: &str, payload: Value, tick: Option<&str>, frame: Option<crate::kernel::guest_hosting::IsolatedFrame>) -> Result<Progress<DispatchOutcomes>, DispatchError>;
    fn dispatch_envelope(&self, envelope: Envelope) -> EnvelopeVerdict;
    fn start_dispatch_envelope(&self, envelope: Envelope) -> InboundStart;
    fn guest_tick_pass(&self, handle: &str) -> Result<GuestTicks, String>;
    fn resume_resolve_rows(&self, continuation: ResolveContinuation, replies: Vec<IoReply>) -> Result<ResolveProgress, DispatchError>;
    fn process_tick(&self, trait_name: &str, entity_id: Option<&str>, tick_name: &str) -> Result<ProcessEventResult, KernelError>;
    fn dispatch_tick(&self, orbital: &str, trait_name: &str, entity_id: Option<&str>, tick_name: &str, client_id: Option<&str>) -> Result<TickDispatch, KernelError>;
    fn dispatch_tick_unrepainted(&self, orbital: &str, trait_name: &str, entity_id: Option<&str>, tick_name: &str, client_id: Option<&str>) -> Result<TickDispatch, KernelError>;
    fn dispatch_tick_own(&self, trait_name: &str, entity_id: Option<&str>, tick_name: &str, client_id: Option<&str>) -> Result<TickDispatch, KernelError>;
    fn dispatch_armed_tick(&self, trait_name: &str, tick_name: &str) -> Result<Vec<(String, ProcessEventResult)>, KernelError>;
    fn dispatch_tick_emits(&self, orbital: &str, trait_name: &str, entity_id: Option<&str>, tick_name: &str, client_id: Option<&str>, outcome: &ProcessEventResult) -> Result<Vec<TickEmit>, KernelError>;
    fn start_inbound<'a>(&self, route: &orbital_core_base::inbound::InboundRoute, headers: impl IntoIterator<Item = (&'a str, &'a str)>, raw_body: &str, credential: Option<&str>) -> Result<Progress<DispatchOutcomes>, DispatchError>;
    fn start_inbound_in_session<'a>(&self, route: &orbital_core_base::inbound::InboundRoute, headers: impl IntoIterator<Item = (&'a str, &'a str)>, raw_body: &str, credential: Option<&str>) -> Result<Progress<DispatchOutcomes>, DispatchError>;
    fn start_inbound_as_session<'a>(&self, session: &str, route: &orbital_core_base::inbound::InboundRoute, headers: impl IntoIterator<Item = (&'a str, &'a str)>, raw_body: &str, credential: Option<&str>) -> Result<Progress<DispatchOutcomes>, DispatchError>;
}
