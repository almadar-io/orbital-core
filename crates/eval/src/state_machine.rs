//! State Machine Core
//!
//! This module provides the core state machine functionality for Orbital:
//! - `StateMachineCore`: Processes events through state machine transitions
//! - `StateMachineManager`: Holds the state of each trait instance; it holds no definitions
//! - `TraitState`: Current state of a trait instance
//! - `TransitionResult`: Result of processing an event

pub mod core;
pub mod manager;
pub mod types;

pub use types::{
    ArmGuard, EventPayload, GuardResult, TraitInstanceId, TraitState, TransitionEffects,
    TransitionFailureReason, TransitionResult,
};

pub use core::StateMachineCore;
pub use manager::{ManagerStats, StateMachineManager};
