//! Per-expression types for a program: the scope an expression is checked in and the types it resolves to.

pub mod binding_ctx;
pub mod declared_types;
pub mod fired_events;
pub mod guaranteed_payload;
pub mod identity;
pub mod produced_shape;
pub mod trait_scopes;
pub mod value_walk;
pub mod expr_types;
pub mod callback_kinds;
