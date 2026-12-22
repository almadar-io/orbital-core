//! Tests that hold a step open or read its server leg. Those step functions are private to the kernel, so the tests
//! live inside the crate (G-ORBITAL-CORE-437); a test that needs only an outcome posts through the public door.

mod exec_data_persist_outgoing_row_shape;
mod exec_dist_client_browser_leg;
mod exec_dist_client_fetch_success_emit;
mod exec_dist_client_lazy_server_listen;
mod exec_dist_client_leg_first_step;
mod exec_dist_client_paint_before_fetch;
mod exec_dist_client_routed_event_after_fetch_round_trip;
mod exec_dist_client_seed_leg_carries_trait;
mod exec_dist_client_self_emit_in_fold;
mod exec_dist_client_stateful_leg;
mod exec_dist_client_trace_server_leg;
mod exec_dist_client_wildcard_server_listen;
mod exec_dist_client_wired_config;
mod exec_dist_conformance;
mod exec_dist_leg_dispatch_memory;
mod exec_dist_server_client_reach;
mod exec_dist_server_identity;
mod exec_dist_server_leg_retarget;
mod exec_dist_server_theme;
mod exec_dist_session_route_params;
mod exec_fetch_row_set_delivery;
mod exec_queue_conformance;
mod exec_queue_delivery_payload;
mod exec_render_entity_bound_rerender;
mod exec_render_let_scope_render;
mod exec_step_conformance;
mod exec_store_row_query_pushdown;
