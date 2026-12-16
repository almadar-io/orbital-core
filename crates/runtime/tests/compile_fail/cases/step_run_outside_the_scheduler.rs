// One scheduler (EXEC-CONC-0, G-ORBITAL-CORE-379): code outside the kernel never runs a step on its own thread; it posts
// the dispatch through the scheduler's door (`post_dispatch`).
use orbital_core_base::value::Value;
use orbital_core_runtime::kernel::RuntimeKernel;

fn step(kernel: &RuntimeKernel) {
    let _ = kernel.program_turn().dispatch("Trait", None, "GO", Value::Null);
}

fn main() {}
