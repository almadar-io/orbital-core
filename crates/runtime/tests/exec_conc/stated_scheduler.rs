//! A host states which threads run a kernel when it makes it (EXEC-CONC-2): no constructor states it for the host.

use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_runtime::client::bridge::{KernelBridge, ServerBridge};
use orbital_core_runtime::client::client_core::ClientCore;
use orbital_core_runtime::client::runtime::OrbitalClientRuntime;
use orbital_core_runtime::client::ClientPort;
use orbital_core_runtime::config::{HostScheduler, KernelConfig, KernelRole, ProgramHalves};
use orbital_core_runtime::embed::{EmbeddedKernel, EmbeddedServer};
use orbital_core_runtime::kernel::EntryError;
use serde_json::json;
use std::marker::PhantomData;
use std::sync::Arc;

struct Of<T>(PhantomData<T>);

trait Lacking {
    const DEFAULTS: bool = false;
}

impl<T> Lacking for Of<T> {}

/// Shadows [`Lacking::DEFAULTS`] only where `T` has a default.
impl<T: Default> Of<T> {
    const DEFAULTS: bool = true;
}

#[test]
fn a_kernel_config_has_no_default() {
    let defaults = [Of::<KernelConfig>::DEFAULTS, Of::<OrbitalClientRuntime>::DEFAULTS, Of::<ProgramHalves>::DEFAULTS];
    assert_eq!(defaults, [false, false, true], "no kernel has a default; the control type does");
}

/// Each line stops compiling if its constructor picks a scheduler itself.
#[test]
fn every_kernel_constructor_takes_the_scheduler_from_its_host() {
    let _: fn(HostScheduler) -> KernelConfig = KernelConfig::new;
    let _: fn(KernelRole, HostScheduler) -> KernelConfig = KernelConfig::for_role;
    let _: fn(RuntimeEnvironment, HostScheduler) -> KernelConfig = KernelConfig::for_environment;
    let _: fn(OrbitalSchema, HostScheduler) -> Result<EmbeddedServer, EntryError> = EmbeddedServer::new;
    let _: fn(OrbitalSchema, String, HostScheduler) -> Result<EmbeddedKernel, EntryError> = EmbeddedKernel::new;
    let _: fn(OrbitalSchema, HostScheduler) -> Result<KernelBridge, EntryError> = KernelBridge::new;
    let _: fn(OrbitalSchema, String, HostScheduler) -> Result<ClientPort, EntryError> = ClientPort::new;
    let _: fn(HostScheduler) -> OrbitalClientRuntime = OrbitalClientRuntime::new;
    let _: fn(OrbitalSchema, Option<Arc<dyn ServerBridge>>, HostScheduler) -> ClientCore = ClientCore::new;
}

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
#[test]
fn a_server_runs_on_the_scheduler_its_host_states() {
    let program = || {
        crate::support::schema(json!({ "name": "App", "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "pages": [],
            "traits": [{ "name": "Idle", "linkedEntity": "Note", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }] }] }))
    };
    let runs_on = |scheduler| EmbeddedServer::new(program(), scheduler).unwrap().kernel().config().scheduler;
    assert_eq!(runs_on(HostScheduler::Threads), HostScheduler::Threads);
    assert_eq!(runs_on(HostScheduler::CallingThread), HostScheduler::CallingThread, "control");
}
