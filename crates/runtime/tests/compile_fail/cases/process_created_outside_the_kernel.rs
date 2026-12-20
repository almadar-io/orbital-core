// One process model (EXEC-CONC-15): only the kernel makes a process or posts into its mailbox; a host hands the kernel
// a message and the kernel delivers it.
use orbital_core_runtime::kernel::owners::{OwnerMessage, OwnerPool};
use std::sync::Arc;

fn post(pool: &Arc<OwnerPool>, message: OwnerMessage) {
    pool.send_past_bound(None, message);
}

fn main() {}
