//! Building a `BindingContext` field by field.

use super::*;

/// What every step of the circuit reads, whichever site builds it: a transition, a tick, a listener's `when` guard, a
/// `per` key or a payload mapping (EXEC-STEP-1a). A site that needs less leaves the rest unread.
#[derive(Debug, Clone)]
pub struct StepFacts {
    /// The dispatch stamp `@now` reads.
    pub now: f64,
    pub payload: Value,
    pub state: Value,
    pub user: Value,
    pub current_theme: Value,
    pub pages: Value,
    pub config: Value,
}

impl BindingContext {
    /// The one recipe for a step's context; the caller adds what only it holds (locale and catalogs, entity, hooks).
    pub fn for_step(facts: StepFacts) -> BindingContextBuilder {
        BindingContextBuilder::new()
            .payload(facts.payload)
            .state(facts.state)
            .user(facts.user)
            .now(facts.now)
            .current_theme(facts.current_theme)
            .pages(facts.pages)
            .config(facts.config)
    }
}

/// Builder for creating binding contexts
#[derive(Debug, Default)]
pub struct BindingContextBuilder {
    pub(super) context: BindingContext,
}

impl BindingContextBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn now(mut self, now: f64) -> Self {
        self.context.now = Some(now);
        self
    }

    pub fn entity(mut self, entity: Value) -> Self {
        self.context.entity = SharedEntity::whole(entity);
        self
    }

    pub fn payload(mut self, payload: Value) -> Self {
        self.context.payload = Arc::new(payload);
        self
    }

    pub fn state(mut self, state: Value) -> Self {
        self.context.state = Arc::new(state);
        self
    }

    pub fn config(mut self, config: Value) -> Self {
        self.context.config = Arc::new(config);
        self
    }

    pub fn user(mut self, user: Value) -> Self {
        self.context.user = Arc::new(user);
        self
    }

    pub fn current_theme(mut self, current_theme: Value) -> Self {
        self.context.current_theme = Arc::new(current_theme);
        self
    }

    pub fn pages(mut self, pages: Value) -> Self {
        self.context.pages = Arc::new(pages);
        self
    }

    pub fn step_role(mut self, role: StepRole) -> Self {
        self.context.step_role = role;
        self
    }

    pub fn locale(mut self, locale: Value) -> Self {
        self.context.locale = Arc::new(locale);
        self
    }

    pub fn messages(mut self, messages: HashMap<String, String>) -> Self {
        self.context.messages = Arc::new(messages);
        self
    }

    /// The active locale's catalog as the kernel holds it: shared, never copied into the step.
    pub fn messages_shared(mut self, messages: Arc<HashMap<String, String>>) -> Self {
        self.context.messages = messages;
        self
    }

    pub fn catalogs(
        mut self,
        catalogs: Arc<HashMap<String, Arc<HashMap<String, String>>>>,
    ) -> Self {
        self.context.catalogs = catalogs;
        self
    }

    /// The `tree/fold` declarations the program wrote, parsed when it registered.
    pub fn fold_definitions(
        mut self,
        definitions: Arc<HashMap<String, Arc<orbital_core_base::schema::types::FieldDefinition>>>,
    ) -> Self {
        self.context.fold_definitions = definitions;
        self
    }

    /// The program's declared entities, which `entity/relations` reads.
    pub fn entity_definitions(
        mut self,
        entities: Arc<HashMap<String, Arc<orbital_core_base::schema::types::EntityDefinition>>>,
    ) -> Self {
        self.context.entity_definitions = entities;
        self
    }

    pub fn local(mut self, name: &str, value: Value) -> Self {
        self.context.set_local(name, value);
        self
    }

    pub fn build(self) -> BindingContext {
        self.context
    }
}
