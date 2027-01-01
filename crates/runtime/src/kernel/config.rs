//! Runtime kernel configuration.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use crate::effects::executor::{EffectDelegate, ServiceHandler, SubstrateHandler};
use orbital_core_base::effect_types::RuntimeEnvironment;
use std::sync::Arc;

/// Configuration for the runtime kernel.
#[derive(Clone)]
pub struct KernelConfig {
    /// Runtime environment.
    pub environment: RuntimeEnvironment,

    /// Cross-environment effect delegate, threaded into the kernel's
    /// `EffectExecutor` at construction (`RuntimeKernel::new`, BEFORE the
    /// `Arc` wrap — `with_delegate` is a consuming builder). Every client-role
    /// kernel is configured with the ONE `runtime::server_leg::
    /// ServerLegCollector`; `None` (the default) for a Server-env kernel,
    /// which never delegates.
    pub delegate: Option<Arc<dyn EffectDelegate>>,

    /// Runs `call-service`; `None` leaves every call a no-op.
    pub service_handler: Option<Arc<dyn ServiceHandler>>,

    /// Runs substrate operators (`program/*`, `behavior/*`, …); `None` fails them.
    pub substrate_handler: Option<Arc<dyn SubstrateHandler>>,

    /// The dispatch stamp source (ms-epoch): every dispatch's one `@now` reads it.
    /// `None` (the default) is the wall clock; a fixture pins it to replay a dispatch.
    pub clock: Option<DispatchClock>,

    /// The deployment unit this kernel runs (a key of the program's `deployment`). `None` is no placement:
    /// every `emit` stays on the local worklist.
    pub unit: Option<String>,

    /// The rows of `[runtime]` entities live in the kernel's own memory and are never a host ask (the server role
    /// that answers its I/O through `Progress::Await`). `false` (the default) leaves them to the entity source.
    pub runtime_rows_in_kernel: bool,

    /// The evaluation steps one unit (a trait's step, a render, a repaint pass) may take before it fails: a serving
    /// host sets [`SERVED_STEP_BUDGET`]; every other run keeps the default, [`COMMAND_LINE_STEP_BUDGET`].
    pub(crate) step_budget: u64,

    /// What registration does with the program check at load (EXEC-LOAD-3); [`LoadCheck::Enforce`] by default.
    pub load_check: LoadCheck,

    /// This kernel replays recorded cases (`program/step`'s replay kernel, under `orb goldens`), so test-only hosts may
    /// open on it: `program/open { serve: true }`, a guest served on owner kernels under a recorded schedule (P-058
    /// parity, owner 2026-12-01: "a test-only host", never used to serve). `false` (the default) refuses them.
    pub test_hosts: bool,

    /// How long (ms) the frames an ended session had not yet sent are kept for a stream it reopens after it mounts again
    /// (EXEC-DIST-9, G-ORBITAL-CORE-291); past it they are dropped and the client reseeds.
    pub live_reconnect_window_ms: u64,

    /// What this program's pure callbacks made in its last run, handed in by a host that keeps it between runs
    /// (EXEC-EVAL-15); `None` (the default) keeps nothing.
    pub kept_results: Option<Arc<orbital_core_eval::evaluator::kept_results::KeptResults>>,

    /// Whether another kernel runs the other half of this program, stated by the host that creates the kernel
    /// (EXEC-TICK-3); the kernel looks it up and never works it out from who asked.
    pub halves: ProgramHalves,

    /// Which threads run this kernel's turns, stated by the host that creates it (EXEC-CONC-2).
    pub scheduler: HostScheduler,
}

/// Where a kernel's turns run. A guest follows its opener.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostScheduler {
    /// One lane the host's calling thread drives.
    CallingThread,
    /// The process's scheduler threads; the host is woken and takes.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    Threads,
}

/// How many kernels run a program on its host (EXEC-TICK-3): what decides which kernel's clock fires a tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProgramHalves {
    /// No other kernel runs any of this program: this one fires every tick its environment fires.
    #[default]
    Whole,
    /// Another kernel runs the other half: a server leaves a browser-run trait's ticks to the browser's kernel, and a
    /// browser's kernel fires only the ticks of the `[client]` traits it runs.
    Split,
    /// The server half that runs in the browser, over the rows the browser stores: it fires what a split server fires, and
    /// runs the write leg a browser's kernel posts for a tick it fired. A serving host never states it.
    Store,
}

/// What registration does with a program's check at load (EXEC-LOAD-3, `kernel/load_check.rs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LoadCheck {
    /// Each finding is logged at debug in `almadar:runtime:load-check` and counted (`loadCheckFindings`); the program registers as before.
    Report,
    /// A program with a finding is refused (`KernelError::LoadRefused`, every finding in it) and nothing of it is loaded.
    #[default]
    Enforce,
}

/// A served program's unit budget (owner 2026-12-01): the heaviest served unit measured took 4,249 steps.
pub const SERVED_STEP_BUDGET: u64 = 10_000_000;

/// The unit budget of every run that is not serving (validate, goldens, lower, compile, test, evaluate) and the
/// default (owner 2026-12-01): the heaviest measured unit, a lint atom under `orb validate`, took 133,278,942 steps.
pub const COMMAND_LINE_STEP_BUDGET: u64 = 3_000_000_000;

/// A host-supplied millisecond clock for dispatch stamps.
pub type DispatchClock = Arc<dyn Fn() -> f64 + Send + Sync>;

impl std::fmt::Debug for KernelConfig {
    // Manual impl: `Arc<dyn EffectDelegate>` isn't `Debug` (no supertrait
    // bound on the trait object), so `#[derive(Debug)]` no longer applies
    // once `delegate` was added.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KernelConfig")
            .field("environment", &self.environment)
            .field("delegate", &self.delegate.is_some())
            .field("service_handler", &self.service_handler.is_some())
            .field("substrate_handler", &self.substrate_handler.is_some())
            .field("clock", &self.clock.is_some())
            .field("unit", &self.unit)
            .field("runtime_rows_in_kernel", &self.runtime_rows_in_kernel)
            .field("step_budget", &self.step_budget)
            .field("load_check", &self.load_check)
            .field("test_hosts", &self.test_hosts)
            .field("live_reconnect_window_ms", &self.live_reconnect_window_ms)
            .field("kept_results", &self.kept_results.is_some())
            .field("halves", &self.halves)
            .field("scheduler", &self.scheduler)
            .finish()
    }
}

impl KernelConfig {
    /// A server-environment config running as the command line, its turns on `scheduler`. There is no default: the host
    /// that makes a kernel states which threads run it (EXEC-CONC-2).
    pub fn new(scheduler: HostScheduler) -> Self {
        Self {
            environment: RuntimeEnvironment::Server,
            delegate: None,
            service_handler: None,
            substrate_handler: None,
            clock: None,
            unit: None,
            runtime_rows_in_kernel: false,
            step_budget: KernelRole::CommandLine.step_budget(),
            load_check: LoadCheck::default(),
            test_hosts: false,
            live_reconnect_window_ms: 30_000,
            kept_results: None,
            halves: ProgramHalves::default(),
            scheduler,
        }
    }
}

/// What a kernel runs as; the kernel derives its unit budget from it, so no host picks a number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum KernelRole {
    /// A program being served: `SERVED_STEP_BUDGET`.
    Served,
    /// Every run that is not serving: `COMMAND_LINE_STEP_BUDGET`.
    #[default]
    CommandLine,
}

impl KernelRole {
    /// The unit budget this role runs under.
    pub const fn step_budget(self) -> u64 {
        match self {
            KernelRole::Served => SERVED_STEP_BUDGET,
            KernelRole::CommandLine => COMMAND_LINE_STEP_BUDGET,
        }
    }
}

impl KernelConfig {
    /// [`Self::new`] running as `role`.
    pub fn for_role(role: KernelRole, scheduler: HostScheduler) -> Self {
        Self {
            step_budget: role.step_budget(),
            ..Self::new(scheduler)
        }
    }

    /// The unit budget this kernel runs under.
    pub fn step_budget(&self) -> u64 {
        self.step_budget
    }

    /// Create a config for the given environment.
    pub fn for_environment(environment: RuntimeEnvironment, scheduler: HostScheduler) -> Self {
        Self {
            environment,
            ..Self::new(scheduler)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_role_yields_its_declared_budget() {
        assert_eq!(KernelConfig::for_role(KernelRole::Served, crate::support::SCHEDULER).step_budget(), SERVED_STEP_BUDGET);
        assert_eq!(KernelConfig::for_role(KernelRole::CommandLine, crate::support::SCHEDULER).step_budget(), COMMAND_LINE_STEP_BUDGET);
    }
}
