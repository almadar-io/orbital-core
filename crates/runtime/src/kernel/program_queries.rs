//! Reading the registered program: orbitals, pages, mounts, inputs, dispatch modes and trait config.

use super::*;

impl RuntimeKernel {
    /// List all registered orbitals across all schemas.
    pub fn list_orbitals(&self) -> Vec<OrbitalInfo> {
        let schemas = self.program().schemas.clone();
        let mut orbitals = Vec::new();

        for schema in schemas.values() {
            for orbital in &schema.orbitals {
                let entity_name = match &orbital.entity {
                    EntityRef::Inline(e) => e.name.clone(),
                    EntityRef::Reference(r) => r.clone(),
                    EntityRef::Extends(e) => e.reference.clone(),
                };
                orbitals.push(OrbitalInfo {
                    name: orbital.name.clone(),
                    entity_name,
                    trait_count: orbital.traits.len(),
                    page_count: orbital.pages.as_ref().map(|p| p.len()).unwrap_or(0),
                });
            }
        }

        orbitals
    }

    /// Each registered orbital name once with its trait names, in one pass: a name declared again in a later schema
    /// keeps its first declaration, as [`Self::get_orbital`] answers it.
    pub fn orbital_trait_names(&self) -> Vec<(String, Vec<String>)> {
        let program = self.program();
        let schemas = &program.schemas;
        let mut seen: HashSet<&str> = HashSet::new();
        let mut orbitals = Vec::new();
        for schema in schemas.values() {
            for orbital in &schema.orbitals {
                if seen.insert(orbital.name.as_str()) {
                    orbitals.push((orbital.name.clone(), orbital.traits.iter().filter_map(|t| t.trait_name().map(str::to_string)).collect()));
                }
            }
        }
        orbitals
    }

    /// Get detailed information for a single orbital.
    pub fn get_orbital(&self, orbital_name: &str) -> Option<OrbitalDetail> {
        let schemas = self.program().schemas.clone();

        for schema in schemas.values() {
            for orbital in &schema.orbitals {
                if orbital.name == orbital_name {
                    return Some(OrbitalDetail {
                        name: orbital.name.clone(),
                        entity: match &orbital.entity {
                            EntityRef::Inline(entity) => EntitySummary {
                                name: entity.name.clone(),
                                fields: entity.fields.clone(),
                            },
                            EntityRef::Reference(reference) => EntitySummary {
                                name: reference.clone(),
                                fields: Default::default(),
                            },
                            EntityRef::Extends(extends) => EntitySummary {
                                name: extends.reference.clone(),
                                fields: Default::default(),
                            },
                        },
                        traits: orbital
                            .traits
                            .iter()
                            .filter_map(|t| t.trait_name().map(|s| s.to_string()))
                            .collect(),
                        pages: orbital.pages.clone().unwrap_or_default(),
                    });
                }
            }
        }

        None
    }

    /// Declared external inputs across every registered schema.
    pub fn external_inputs(&self) -> Vec<orbital_core_base::external_inputs::ExternalInput> {
        self.program().external_inputs()
    }

    /// Every inline page of every registered schema, in schema-name order.
    pub(super) fn each_inline_page(&self, visit: impl FnMut(&orbital_core_base::schema::types::PageDefinition)) {
        self.program().each_inline_page(visit)
    }

    pub(super) fn each_inline_page_of(&self, visit: impl FnMut(&str, &orbital_core_base::schema::types::PageDefinition)) {
        self.program().each_inline_page_of(visit)
    }

    /// Every trait a route page places, whatever it handles, and every trait those embed through `@trait.X` (a client
    /// frame on that page, EXEC-EVAL-9).
    pub(super) fn route_page_traits(&self) -> HashSet<String> {
        self.program().route_page_traits(self.lazy_routed_traits())
    }

    /// The first trait a host runs that listens for `route`'s `$MOUNT` (EXEC-SEED-7): a listener a browser does not run, so
    /// the route's announcement is the server's. `None` when the route resolves to no page or no such listener exists.
    pub fn route_server_mount_listener(&self, route: &str) -> Result<Option<String>, KernelError> {
        // A browser kernel delivers `$MOUNT` only to its `[client]` listeners (P-071), so the host's are read from the index.
        if self.program_turn().route_mount_announcement(route, None)?.is_none() {
            return Ok(None);
        }
        let browser_run = self.browser_run_traits();
        let mount = crate::effects::response::LifecycleEvent::Mount.as_str();
        Ok(self
            .program()
            .listeners
            .matching(mount, &orbital_core_base::bus_event::BusEventSource::default())
            .into_iter()
            .map(|listener| listener.trait_name)
            .find(|name| !browser_run.contains(name) && self.trait_dispatch_mode(name) != Some(DispatchMode::HybridClientOnly)))
    }

    /// The entity a registered trait is bound to.
    pub fn linked_entity_of(&self, trait_name: &str) -> Option<String> {
        self.program()
            .trait_definitions
            .get(trait_name)
            .and_then(|d| d.linked_entity.clone())
    }

    /// A registered trait's declared dispatch mode (`dispatch_mode::compute`).
    pub fn dispatch_mode_of(&self, trait_def: &TraitDefinition) -> DispatchMode {
        trait_def.dispatch_mode(None, &orbital_core_base::runs_on::Residence::none())
    }

    /// Whether a browser's clock fires the registered trait `trait_name`'s tick `tick` ([`TraitDefinition::browser_fires`]).
    pub fn browser_fires_tick(&self, trait_name: &str, tick: &str) -> bool {
        let defs = self.program().trait_definitions.clone();
        defs.get(trait_name).is_some_and(|def| def.ticks.iter().flatten().any(|t| t.name == tick && def.browser_fires(t)))
    }

    /// The dispatch mode of the registered trait `trait_name`; `None` when no such trait is registered.
    pub fn trait_dispatch_mode(&self, trait_name: &str) -> Option<DispatchMode> {
        let def = self
            .program()
            .trait_definitions
            .get(trait_name)
            .cloned()?;
        Some(self.dispatch_mode_of(&def))
    }

}

impl crate::kernel::Turn<'_> {
    pub(super) fn mounts_of(
        &self,
        keep: impl Fn(&orbital_core_base::schema::types::PageDefinition) -> bool,
    ) -> Vec<crate::effects::response::MountSeed> {
        let mut out: Vec<crate::effects::response::MountSeed> = Vec::new();
        self.each_inline_page(|page| {
            if !keep(page) {
                return;
            }
            let listed: Vec<String> = page
                .traits
                .iter()
                .flatten()
                .filter_map(|t| t.trait_name())
                .map(str::to_string)
                .collect();
            let embedded = self.trait_refs_from(&listed);
            for trait_name in listed.iter().chain(&embedded).map(String::as_str) {
                if out.iter().any(|seed| seed.r#trait == trait_name) {
                    continue;
                }
                if self.awaits_composer(trait_name) {
                    continue;
                }
                if let Some(event) = self.lifecycle_event_of(trait_name) {
                    out.push(crate::effects::response::MountSeed {
                        r#trait: trait_name.to_string(),
                        event,
                    });
                }
            }
        });
        out
    }

    fn mount_state_of(&self, trait_name: &str) -> Option<String> {
        self.get_state(trait_name, None)
            .map(|s| s.current_state)
            .or_else(|| self.get_initial_state(trait_name))
    }

    /// Whether `trait_name` is an embedded child that reads its composer's `@callsitePayload` and only repaints on
    /// mount, and its composer has not composed it yet: the composer's capture pass paints it, as the compiled path
    /// renders it inline, so a mount of its own would paint it without that payload.
    fn awaits_composer(&self, trait_name: &str) -> bool {
        use super::callsite_capture::{
            config_references_callsite_payload, references_callsite_payload,
            repaint_lifecycle_event,
        };
        if self.program().gated_embeds.values().any(|children| children.iter().any(|child| child == trait_name))
            && !self.has_composed(trait_name)
        {
            return true;
        }
        if !self
            .program()
            .capture_children
            .values()
            .any(|children| children.iter().any(|child| child == trait_name))
        {
            return false;
        }
        if self.has_composed(trait_name) {
            return false;
        }
        let Some(def) = self
            .program()
            .trait_definitions
            .get(trait_name)
            .cloned()
        else {
            return false;
        };
        let reads_payload = references_callsite_payload(&def)
            || serde_json::to_value(self.trait_config_defaults(&def))
            .ok()
            .is_some_and(|config| config_references_callsite_payload(&config));
        reads_payload
            && self
                .mount_state_of(trait_name)
                .is_some_and(|state| repaint_lifecycle_event(&def, &state).is_some())
    }

    /// The first lifecycle event (`INIT`, `LOAD`, `$MOUNT`) the trait handles from its current state, or its
    /// initial state when it has none yet; `None` when it handles none, so it is not seeded.
    pub(super) fn lifecycle_event_of(
        &self,
        trait_name: &str,
    ) -> Option<crate::effects::response::LifecycleEvent> {
        use crate::effects::response::LifecycleEvent;
        let def = self
            .program()
            .trait_definitions
            .get(trait_name)
            .cloned()?;
        let state = self.mount_state_of(trait_name)?;
        [
            LifecycleEvent::Init,
            LifecycleEvent::Load,
            LifecycleEvent::Mount,
        ]
        .into_iter()
        .find(|event| {
            def.state_machine
                .transitions
                .iter()
                .any(|t| t.event == event.as_str() && t.from.matches(&state))
        })
    }

    /// What mounts when a host starts (EXEC-ENDPOINT-3): the traits of every endpoint whose
    /// protocol is served by `side`, plus every `boot` endpoint. The client side has no start mounts.
    pub fn boot_mounts(
        &self,
        side: orbital_core_base::protocols::ProtocolSide,
    ) -> Vec<crate::effects::response::MountSeed> {
        use orbital_core_base::protocols::{protocol_after_preflight, ProtocolSide};
        if side == ProtocolSide::Client {
            return Vec::new();
        }
        self.mounts_of(|page| {
            protocol_after_preflight(page.protocol_name())
                .is_some_and(|spec| spec.side == side || spec.side == ProtocolSide::Start)
        })
    }

    /// The `$MOUNT` a route mount opens with (EXEC-SEED-7): one delivery to each registered trait that listens for it, in
    /// listener order, carrying `{ page, route, traits, entities, ancestors }` from the route's [`PageCircuit`], its
    /// declared `label` when the page has one, and the `crumb` of the navigate that opened it. Empty when the route
    /// resolves to no page or nobody listens.
    pub(super) fn route_mount_deliveries(&self, route: &str, crumb: Option<&str>) -> Result<VecDeque<CascadeItem>, KernelError> {
        let (page, deliveries) = self.route_mount_targets(route, crumb)?;
        if let Some(page) = page {
            self.record_session_page(&page, route);
        }
        Ok(deliveries)
    }

    /// The `$MOUNT` deliveries `route` would make, and the page it resolves to, without recording that page.
    fn route_mount_targets(&self, route: &str, crumb: Option<&str>) -> Result<(Option<String>, VecDeque<CascadeItem>), KernelError> {
        let Some((page, payload)) = self.route_mount_announcement(route, crumb)? else {
            return Ok((None, VecDeque::new()));
        };
        let mut out = Vec::new();
        self.collect_listener_targets(
            &BusEventSource::default(),
            "",
            crate::effects::response::LifecycleEvent::Mount.as_str(),
            &payload,
            &[],
            &mut out,
        );
        // Each delivery names the trait it reaches, so a listen can keep to its own page's mounts.
        let with_listener = |value: &Value, name: &str| match value {
            Value::Object(fields) => {
                let mut fields = fields.clone();
                fields.insert("listener".into(), Value::string(name.to_string()));
                Value::Object(fields)
            }
            other => other.clone(),
        };
        for item in &mut out {
            item.payload = Arc::new(with_listener(&item.payload, &item.trait_name));
            item.source_payload = Arc::new(with_listener(&item.source_payload, &item.trait_name));
            item.payload_digest = None;
        }
        Ok((Some(page), out.into()))
    }

    /// The page `route` resolves to and the `$MOUNT` payload announcing it (EXEC-SEED-7); `None` when it resolves to no page.
    pub(super) fn route_mount_announcement(&self, route: &str, crumb: Option<&str>) -> Result<Option<(String, Value)>, KernelError> {
        let circuit = self.page_circuit(None, Some(route)).map_err(KernelError::Internal)?;
        let Some(page) = circuit.page else {
            return Ok(None);
        };
        let names = |list: Vec<String>| Value::array(list.into_iter().map(Value::string).collect::<Vec<_>>());
        let mut payload = ValueMap::default();
        payload.insert("page".into(), Value::string(page.clone()));
        payload.insert("route".into(), Value::string(circuit.route.unwrap_or_else(|| route.to_string())));
        payload.insert("traits".into(), names(circuit.traits));
        payload.insert("entities".into(), names(circuit.entities));
        payload.insert(
            "ancestors".into(),
            Value::array(
                circuit
                    .ancestors
                    .into_iter()
                    .map(|a| {
                        let mut entry = ValueMap::from_iter([("path".into(), Value::string(a.path)), ("page".into(), Value::string(a.page))]);
                        if let Some(label) = a.label {
                            entry.insert("label".into(), Value::string(label));
                        }
                        Value::object(entry)
                    })
                    .collect::<Vec<_>>(),
            ),
        );
        if let Some(label) = circuit.label {
            payload.insert("label".into(), Value::string(label));
        }
        if let Some(crumb) = crumb.filter(|c| !c.is_empty()) {
            payload.insert("crumb".into(), Value::string(crumb));
        }
        Ok(Some((page, Value::object(payload))))
    }

    /// What mounts when a client opens `route_path`: the traits of the route pages its most specific
    /// matching pattern names (EXEC-ENDPOINT-3), and nothing from protocol endpoints.
    pub fn route_mounts(&self, route_path: &str) -> Vec<crate::effects::response::MountSeed> {
        self.resolved_route_pattern(route_path).map_or_else(Vec::new, |best| self.mounts_of_pattern(&best))
    }

    /// What mounts for the route pages declared at exactly `pattern`.
    pub(super) fn mounts_of_pattern(&self, pattern: &str) -> Vec<crate::effects::response::MountSeed> {
        self.mounts_of(|page| page.is_route() && page.path == pattern)
    }

    /// The config a registered trait's steps bind as `@config` (declared defaults, call-site values, `@user`
    /// forwards bound to the session's identity); `None` when no such trait is registered.
    pub fn trait_config(&self, trait_name: &str) -> Result<Option<Value>, KernelError> {
        let user = self.session_viewer()?;
        let def = self.program().trait_definitions.get(trait_name).cloned();
        let Some(def) = def else {
            return Ok(None);
        };
        Ok(Some(self.step_config(&def, &user)))
    }
}
