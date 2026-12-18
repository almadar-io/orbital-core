//! State Machine Manager
//!
//! Manages multiple trait instances and their states across entities.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::core::StateMachineCore;
use super::types::{TraitInstanceId, TraitState};
use orbital_core_base::error::OrbitalError;
use orbital_core_base::schema::types::TraitDefinition;
use orbital_core_base::value::Value;
use std::collections::HashMap;

/// The state of each trait instance one process holds, by `(trait, row)`. It holds no definitions: the caller passes the
/// definition an instance is created or reset from.
#[derive(Debug)]
pub struct StateMachineManager {
    states: HashMap<TraitInstanceId, TraitState>,
}

impl Default for StateMachineManager {
    fn default() -> Self {
        Self::new()
    }
}

impl StateMachineManager {
    /// Create a new state machine manager
    pub fn new() -> Self {
        Self { states: HashMap::new() }
    }

    /// Get or create a trait state
    ///
    /// If the trait instance doesn't exist, creates it at `trait_def`'s initial state, entered at `now_ms`.
    pub fn get_or_create_state(
        &mut self,
        trait_def: &TraitDefinition,
        entity_id: Option<&str>,
        now_ms: i64,
    ) -> Result<&TraitState, OrbitalError> {
        let trait_name = trait_def.name.as_str();
        let instance_id = TraitInstanceId::new(trait_name, entity_id);

        if !self.states.contains_key(&instance_id) {
            let initial_state =
                StateMachineCore::get_trait_initial_state(trait_def).ok_or_else(|| {
                    OrbitalError::StateMachine(format!(
                        "No initial state for trait: {}",
                        trait_name
                    ))
                })?;

            let state = if let Some(eid) = entity_id {
                TraitState::with_entity(trait_name, initial_state, eid, Value::Null, now_ms)
            } else {
                TraitState::new(trait_name, initial_state, now_ms)
            };

            self.states.insert(instance_id.clone(), state);
        }

        Ok(self.states.get(&instance_id).unwrap())
    }

    /// Get a trait state (read-only)
    pub fn get_state(&self, trait_name: &str, entity_id: Option<&str>) -> Option<&TraitState> {
        let instance_id = TraitInstanceId::new(trait_name, entity_id);
        self.states.get(&instance_id)
    }

    /// Get a mutable trait state
    pub fn get_state_mut(
        &mut self,
        trait_name: &str,
        entity_id: Option<&str>,
    ) -> Option<&mut TraitState> {
        let instance_id = TraitInstanceId::new(trait_name, entity_id);
        self.states.get_mut(&instance_id)
    }

    /// Move an instance of `trait_def` to the state its caller's evaluation chose (P-057).
    pub fn commit_transition(
        &mut self,
        trait_def: &TraitDefinition,
        entity_id: Option<&str>,
        new_state: &str,
        at_millis: i64,
    ) -> Result<(), OrbitalError> {
        self.get_or_create_state(trait_def, entity_id, at_millis)?;
        if let Some(state) = self.states.get_mut(&TraitInstanceId::new(&trait_def.name, entity_id)) {
            state.transition_to(new_state, at_millis);
        }
        Ok(())
    }

    /// Reset a trait instance to `trait_def`'s initial state
    pub fn reset_trait(
        &mut self,
        trait_def: &TraitDefinition,
        entity_id: Option<&str>,
        now_ms: i64,
    ) -> Result<(), OrbitalError> {
        let trait_name = trait_def.name.as_str();
        let initial_state =
            StateMachineCore::get_trait_initial_state(trait_def).ok_or_else(|| {
                OrbitalError::StateMachine(format!("No initial state for trait: {}", trait_name))
            })?;

        let instance_id = TraitInstanceId::new(trait_name, entity_id);
        if let Some(state) = self.states.get_mut(&instance_id) {
            state.transition_to(initial_state, now_ms);
        }

        Ok(())
    }

    /// Remove a trait instance
    pub fn remove_trait_instance(&mut self, trait_name: &str, entity_id: Option<&str>) {
        let instance_id = TraitInstanceId::new(trait_name, entity_id);
        self.states.remove(&instance_id);
    }

    /// Put `state` back as the instance it names, replacing any held under the same id.
    pub fn insert_state(&mut self, state: TraitState) {
        let id = TraitInstanceId::new(&state.trait_name, state.entity_id.as_deref());
        self.states.insert(id, state);
    }

    /// Drop every instance held.
    pub fn clear_instances(&mut self) {
        self.states.clear();
    }

    /// Every instance held, in table order.
    pub fn instances(&self) -> impl Iterator<Item = &TraitState> {
        self.states.values()
    }

    /// Get statistics about the manager
    pub fn stats(&self) -> ManagerStats {
        ManagerStats { active_instances: self.states.len() }
    }
}

/// Statistics about the state machine manager
#[derive(Debug, Clone)]
pub struct ManagerStats {
    pub active_instances: usize,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evaluator::context::BindingContextBuilder;
    use crate::state_machine::types::EventPayload;
    use orbital_core_base::schema::types::{
        StateDefinition, StateMachine, StringOrArray, TransitionDefinition,
    };
    use orbital_core_base::value::ValueMap;
    use std::sync::Arc;

    fn create_user_management_trait() -> TraitDefinition {
        TraitDefinition { dropped_listens: None,
            effect_row: None,
            type_params: None,
            type_args: None,
            name: "UserManagement".to_string(),
            entity_rebindable: None,
            entity_contract: None,
            description: Some("Manages user CRUD operations".to_string()),
            linked_entity: Some("User".to_string()),
            entity_ref_ids: None,
            trait_embed_ids: None,
            emits: None,
            listens: None,
            state_machine: StateMachine {
                states: vec![
                    StateDefinition {
                        name: orbital_core_base::schema::NonEmptyText::lit("browsing"),
                        is_initial: Some(true),
                        is_terminal: None,
                        description: None,
                        time_bound_ms: None,
                        holds: None,
                    },
                    StateDefinition {
                        name: orbital_core_base::schema::NonEmptyText::lit("registering"),
                        is_initial: None,
                        is_terminal: None,
                        description: None,
                        time_bound_ms: None,
                        holds: None,
                    },
                    StateDefinition {
                        name: orbital_core_base::schema::NonEmptyText::lit("viewing"),
                        is_initial: None,
                        is_terminal: None,
                        description: None,
                        time_bound_ms: None,
                        holds: None,
                    },
                    StateDefinition {
                        name: orbital_core_base::schema::NonEmptyText::lit("editing"),
                        is_initial: None,
                        is_terminal: None,
                        description: None,
                        time_bound_ms: None,
                        holds: None,
                    },
                ],
                events: None,
                transitions: vec![
                    TransitionDefinition {
                        from: StringOrArray::Single("browsing".to_string()),
                        to: "registering".to_string(),
                        event: "REGISTER".to_string(),
                        event_id: None,
                        guard: None,
                        effects: Some(vec![
                            orbital_core_base::json_value::from_json_str(r#"["render-ui", "main", {"type": "form-section"}]"#).unwrap(),
                        ]),
                        ensures: None,
                        await_render: None,
                        hot: false,
                    },
                    TransitionDefinition {
                        from: StringOrArray::Single("registering".to_string()),
                        to: "browsing".to_string(),
                        event: "SAVE".to_string(),
                        event_id: None,
                        guard: Some(
                            orbital_core_base::json_value::from_json_str(r#"["and", ["!=", "@payload.data.email", ""], ["!=", "@payload.data.name", ""]]"#).unwrap(),
                        ),
                        effects: Some(vec![
                            orbital_core_base::json_value::from_json_str(r#"["persist", "create", "User", "@payload.data"]"#).unwrap(),
                            orbital_core_base::json_value::from_json_str(r#"["emit", "USER_REGISTERED", {"userId": "@payload.data.id"}]"#).unwrap(),
                        ]),
                        ensures: None,
                        await_render: None,
                        hot: false,
                    },
                    TransitionDefinition {
                        from: StringOrArray::Single("registering".to_string()),
                        to: "browsing".to_string(),
                        event: "CANCEL".to_string(),
                        event_id: None,
                        guard: None,
                        effects: None,
                        ensures: None,
                        await_render: None,
                        hot: false,
                    },
                    TransitionDefinition {
                        from: StringOrArray::Single("browsing".to_string()),
                        to: "viewing".to_string(),
                        event: "VIEW".to_string(),
                        event_id: None,
                        guard: None,
                        effects: Some(vec![
                            orbital_core_base::json_value::from_json_str(r#"["render-ui", "main", {"type": "entity-detail"}]"#).unwrap(),
                        ]),
                        ensures: None,
                        await_render: None,
                        hot: false,
                    },
                    TransitionDefinition {
                        from: StringOrArray::Single("viewing".to_string()),
                        to: "editing".to_string(),
                        event: "EDIT".to_string(),
                        event_id: None,
                        guard: None,
                        effects: Some(vec![
                            orbital_core_base::json_value::from_json_str(r#"["render-ui", "main", {"type": "form-section"}]"#).unwrap(),
                        ]),
                        ensures: None,
                        await_render: None,
                        hot: false,
                    },
                    TransitionDefinition {
                        from: StringOrArray::Single("editing".to_string()),
                        to: "viewing".to_string(),
                        event: "SAVE".to_string(),
                        event_id: None,
                        guard: Some(
                            orbital_core_base::json_value::from_json_str(r#"["!=", "@payload.data.name", ""]"#).unwrap(),
                        ),
                        effects: Some(vec![
                            orbital_core_base::json_value::from_json_str(r#"["persist", "update", "User", "@entity.id", "@payload.data"]"#).unwrap(),
                        ]),
                        ensures: None,
                        await_render: None,
                        hot: false,
                    },
                    TransitionDefinition {
                        from: StringOrArray::Single("editing".to_string()),
                        to: "viewing".to_string(),
                        event: "CANCEL".to_string(),
                        event_id: None,
                        guard: None,
                        effects: None,
                        ensures: None,
                        await_render: None,
                        hot: false,
                    },
                    TransitionDefinition {
                        from: StringOrArray::Single("viewing".to_string()),
                        to: "browsing".to_string(),
                        event: "BACK".to_string(),
                        event_id: None,
                        guard: None,
                        effects: None,
                        ensures: None,
                        await_render: None,
                        hot: false,
                    },
                ],
            }.into(),
            ticks: None,
            config: None,
            data_entities: None,
            dispatch: None,
            source_declaration: None,
            source_behavior: None,
            source_entity_definition: None,
                    id: None,
                    linked_entity_id: None,
}
    }

    #[test]
    fn get_or_create_state_with_the_definition_passed_in_creates_the_initial_state() {
        let mut manager = StateMachineManager::new();
        let trait_def = create_user_management_trait();

        let state = manager.get_or_create_state(&trait_def, None, 0).unwrap();
        assert_eq!(state.current_state, "browsing");
        assert_eq!(state.trait_name, "UserManagement");
    }

    #[test]
    fn control_a_second_get_or_create_state_returns_the_same_instance() {
        let mut manager = StateMachineManager::new();
        let trait_def = create_user_management_trait();
        manager.get_or_create_state(&trait_def, None, 0).unwrap();
        manager.commit_transition(&trait_def, None, "viewing", 5).unwrap();

        let again = manager.get_or_create_state(&trait_def, None, 9).unwrap();
        assert_eq!(again.current_state, "viewing", "the instance already held is returned, not made again");
        assert_eq!(manager.stats().active_instances, 1);
    }

    #[test]
    fn reset_trait_returns_an_instance_to_the_definitions_initial_state() {
        let mut manager = StateMachineManager::new();
        let trait_def = create_user_management_trait();
        manager.get_or_create_state(&trait_def, None, 0).unwrap();
        manager.commit_transition(&trait_def, None, "viewing", 1).unwrap();

        manager.reset_trait(&trait_def, None, 2).unwrap();

        assert_eq!(manager.get_state("UserManagement", None).unwrap().current_state, "browsing");
    }

    #[test]
    fn instances_lists_every_instance_held() {
        let mut manager = StateMachineManager::new();
        let trait_def = create_user_management_trait();

        manager.get_or_create_state(&trait_def, Some("user-1"), 0).unwrap();
        manager.get_or_create_state(&trait_def, Some("user-2"), 0).unwrap();
        manager.get_or_create_state(&trait_def, None, 0).unwrap();

        assert_eq!(manager.instances().count(), 3);
        manager.remove_trait_instance("UserManagement", Some("user-1"));
        assert_eq!(manager.instances().count(), 2, "control: a removed instance is no longer listed");
    }

    #[test]
    fn test_stats() {
        let mut manager = StateMachineManager::new();
        let trait_def = create_user_management_trait();

        manager.get_or_create_state(&trait_def, Some("user-1"), 0).unwrap();
        manager.get_or_create_state(&trait_def, Some("user-2"), 0).unwrap();

        assert_eq!(manager.stats().active_instances, 2);
    }

    fn create_gated_trait() -> TraitDefinition {
        TraitDefinition { dropped_listens: None,
            effect_row: None,
            type_params: None,
            type_args: None,
            name: "TicketOwner".to_string(),
            entity_rebindable: None,
            entity_contract: None,
            description: None,
            linked_entity: Some("Ticket".to_string()),
            entity_ref_ids: None,
            trait_embed_ids: None,
            emits: None,
            listens: None,
            state_machine: StateMachine {
                states: vec![
                    StateDefinition {
                        name: orbital_core_base::schema::NonEmptyText::lit("open"),
                        is_initial: Some(true),
                        is_terminal: None,
                        description: None,
                        time_bound_ms: None,
                        holds: None,
                    },
                    StateDefinition {
                        name: orbital_core_base::schema::NonEmptyText::lit("closed"),
                        is_initial: None,
                        is_terminal: None,
                        description: None,
                        time_bound_ms: None,
                        holds: None,
                    },
                ],
                events: None,
                transitions: vec![TransitionDefinition {
                    from: StringOrArray::Single("open".to_string()),
                    to: "closed".to_string(),
                    event: "CLOSE".to_string(),
                    event_id: None,
                    guard: Some(
                        orbital_core_base::json_value::from_json_str(r#"["=", "@user.role", "clinician"]"#).unwrap(),
                    ),
                    effects: Some(vec![orbital_core_base::json_value::from_json_str(
                        r#"["set", "@entity.limitSeen", "@config.limit"]"#,
                    )
                    .unwrap()]),
                    ensures: None,
                    await_render: None,
                    hot: false,
                }],
            }.into(),
            ticks: None,
            config: None,
            data_entities: None,
            dispatch: None,
            source_declaration: None,
            source_behavior: None,
            source_entity_definition: None,
            id: None,
            linked_entity_id: None,
        }
    }

    /// §157 `identity`: guard/transition evaluation must run against the SAME
    /// `BindingContext` the kernel built for this dispatch — `@user.*` and
    /// `@config.*` must be real values inside `(when ...)`, not resolve to
    /// `Null` because the manager rebuilt a state+entity-only context.
    #[test]
    fn guards_see_user_and_config() {
        let machine = StateMachineCore::new();
        let definition = Arc::new(create_gated_trait());

        let mut user = ValueMap::default();
        user.insert("id".into(), Value::string("u1"));
        user.insert("role".into(), Value::string("clinician"));
        let mut config = ValueMap::default();
        config.insert("limit".into(), Value::Number(10.0));

        let ctx = BindingContextBuilder::new()
            .user(Value::object(user))
            .config(Value::object(config))
            .build();

        let payload = EventPayload::new("CLOSE", Value::Null);
        let result = machine.process_event_shared(&definition, "open", &payload, &ctx).unwrap();

        assert!(
            result.executed,
            "the @user.role guard must pass when the caller-built context carries the real user"
        );
        assert_eq!(result.new_state, Some("closed".to_string()));

        // A different role fails the same guard through the same path.
        let mut other_user = ValueMap::default();
        other_user.insert("id".into(), Value::string("u2"));
        other_user.insert("role".into(), Value::string("member"));
        let other_ctx = BindingContextBuilder::new()
            .user(Value::object(other_user))
            .build();

        let result2 = machine.process_event_shared(&definition, "open", &payload, &other_ctx).unwrap();
        assert!(
            !result2.executed,
            "a non-clinician role must fail the @user.role guard"
        );
    }
}
