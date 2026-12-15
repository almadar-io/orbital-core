// One scheduler (EXEC-CONC-0): only the kernel makes a turn.
use orbital_core_runtime::kernel::{RuntimeKernel, Turn};

fn mint(kernel: &RuntimeKernel) -> Turn<'_> {
    Turn::born(kernel, todo!())
}

fn main() {}
