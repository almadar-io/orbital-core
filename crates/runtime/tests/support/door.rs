//! The kernel's one public door, as a host uses it: post a start on the scheduler and wait for its reply.

use orbital_core_base::value::Value;
use orbital_core_runtime::kernel::viewer_dispatch::{event_start, DispatchStart, PostTo, ViewerDispatch};
use orbital_core_runtime::kernel::Turn;
use orbital_core_runtime::resumable::{DispatchError, DispatchOutcomes};

/// Run `event` on `trait_name` (its `row`, when named) and wait for the outcomes.
pub fn run(turn: &Turn<'_>, trait_name: &str, row: Option<&str>, event: &str, payload: Value) -> Result<DispatchOutcomes, DispatchError> {
    run_as(turn, None, trait_name, row, event, payload)
}

/// [`run`] for the viewer `client`.
pub fn run_as(turn: &Turn<'_>, client: Option<&str>, trait_name: &str, row: Option<&str>, event: &str, payload: Value) -> Result<DispatchOutcomes, DispatchError> {
    let start = event_start(trait_name.to_string(), row.map(str::to_string), event.to_string(), payload, None, None, None);
    let dispatch = ViewerDispatch::new(client.map(str::to_string), None, start).naming(trait_name, event);
    let dispatch = match row {
        Some(row) => dispatch.addressed_to(trait_name, row),
        None => dispatch,
    };
    turn.post_dispatch(dispatch, PostTo::Viewer).wait()
}

/// Run any other start the kernel publishes (`each_event_start`, `isolated_step_start`, `inbound_start`).
pub fn run_start(turn: &Turn<'_>, client: Option<&str>, start: DispatchStart) -> Result<DispatchOutcomes, DispatchError> {
    turn.post_dispatch(ViewerDispatch::new(client.map(str::to_string), None, start), PostTo::Viewer).wait()
}
