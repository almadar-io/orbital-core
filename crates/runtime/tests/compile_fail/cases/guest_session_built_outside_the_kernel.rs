// One process (EXEC-CONC-7): a guest is opened by the kernel's `program/open`, never assembled by a host.
use orbital_core_runtime::kernel::{GuestSession, RuntimeKernel};
use std::sync::Arc;

fn assemble(kernel: Arc<RuntimeKernel>) -> GuestSession {
    GuestSession { kernel, ..todo!() }
}

fn main() {}
