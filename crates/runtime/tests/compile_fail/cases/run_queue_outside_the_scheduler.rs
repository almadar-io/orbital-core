// One scheduler (EXEC-CONC-0): only the scheduler queues runnable work; code outside the kernel never reaches a run queue.
use orbital_core_runtime::kernel::scheduler::driven::DrivenLane;

fn drain(queue: &DrivenLane) {
    let _ = queue.drain_until(|| true);
}

fn main() {}
