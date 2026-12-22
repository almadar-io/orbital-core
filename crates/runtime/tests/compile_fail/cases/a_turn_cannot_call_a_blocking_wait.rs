// Nothing waits in place (EXEC-CONC-9a): a blocking wait is the scheduler's; code outside the kernel never names one.
use orbital_core_runtime::kernel::scheduler::host_wait::drain_here_until;

fn main() {}
