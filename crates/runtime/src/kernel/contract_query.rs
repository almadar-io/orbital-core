//! `contractQuery`: the declared-contract facts a host reads off the registered program, one tagged request and one
//! JSON answer. A host asks the kernel which external inputs the program declares, which entities a provider may read,
//! which handler an inbound hook names, what an inbound delivery's payload and answer are, which orbital owns an
//! entity, and which rows a viewer may read: it carries none of these rules itself (EXEC-BOUND).
use orbital_core_base::json_value::from_json_str;
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::*;
use orbital_core_base::external_inputs::{find_external_input, readable_entities_of};
use orbital_core_base::inbound::{
    answer_of_response, dispatch_failed, inbound_begin, inbound_only_message,
    InboundRoute,
};
use orbital_core_base::payload_check::{
    find_input_by_address, payload_issues, payload_json_schema,
};
use orbital_core_base::schema::types::{EntityRef, PageAccess, PageHead, PageIndexing, PageMeta, PayloadField};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// An event a dispatch emitted, as a host reads it off the response.
#[derive(Debug, Clone, Deserialize)]
pub struct EmittedEventQuery {
    pub event: String,
    #[serde(default)]
    pub payload: Option<Value>,
}

/// The trait an address is resolved from.
#[derive(Debug, Deserialize)]
pub struct InputCaller {
    pub orbital: String,
    #[serde(rename = "trait")]
    pub trait_name: String,
}

/// One question about the registered program. Answered by [`RuntimeKernel::contract_query`].
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ContractQuery {
    /// Every declared external input.
    ExternalInputs,
    /// The entities a provider acting as the caller may read.
    ReadableEntities,
    /// The declared input of `trait.event` in `orbital`, or null.
    #[serde(rename_all = "camelCase")]
    FindExternalInput {
        orbital: String,
        #[serde(rename = "trait")]
        trait_name: String,
        event: String,
    },
    /// An outside input to `trait.event` in `orbital`: `{ admitted: EventRequest }`, the request to send, when the
    /// program declares it an external input, else `{ refused: EventResponse }`, the input channel's refusal.
    #[serde(rename_all = "camelCase")]
    AdmitInput {
        orbital: String,
        #[serde(rename = "trait")]
        trait_name: String,
        event: String,
        #[serde(default)]
        payload: Option<Value>,
        #[serde(default)]
        entity_id: Option<String>,
        #[serde(default)]
        asked_under: Option<u64>,
        #[serde(default)]
        client_id: Option<String>,
    },
    /// The declared input a `listens`-addressed event names from the calling trait's position, or null.
    FindInputByAddress {
        address: String,
        caller: InputCaller,
    },
    /// A declared payload as the JSON Schema of one object.
    PayloadSchemaToJsonSchema { fields: Vec<PayloadField> },
    /// The ways `value` misses the declared payload `fields`.
    PayloadIssues {
        fields: Vec<PayloadField>,
        value: serde_json::Value,
    },
    /// `{ route }` for a hook name the program serves, else `{ answer }`.
    FindInbound { name: String },
    /// The trait handling `event` as an inbound hook in `orbital`, with the refusal message, or null.
    #[serde(rename_all = "camelCase")]
    InboundOnly {
        orbital: String,
        #[serde(rename = "trait", default)]
        trait_name: Option<String>,
        event: String,
    },
    /// The refusal for a verifying route whose credential the host holds no value for, else the payload an inbound event is delivered with.
    #[serde(rename_all = "camelCase")]
    InboundBegin {
        route: InboundRoute,
        headers: BTreeMap<String, String>,
        raw_body: String,
        #[serde(default)]
        credential: Option<String>,
    },
    /// The HTTP answer a finished dispatch produced for `route`.
    #[serde(rename_all = "camelCase")]
    InboundAnswer {
        route: InboundRoute,
        emitted: Vec<EmittedEventQuery>,
        #[serde(default)]
        error: Option<String>,
    },
    /// The answer for a delivery whose dispatch failed.
    DispatchFailed { message: String },
    /// The name of the `[identity]` entity, or null.
    IdentityEntity,
    /// The orbital that declares the entity inline, or null.
    EntityOwner { entity: String },
    /// What a host reads of one trait: owner, entity, states, events, listens and transitions.
    TraitSurface {
        #[serde(rename = "trait")]
        trait_name: String,
    },
    /// Where the `UI:` key a host's event bus raised goes, on a page that holds `traits` (EXEC-ENDPOINT-3b).
    BusRoute {
        key: String,
        #[serde(default)]
        source: Option<BusEventSource>,
        /// The guest trait whose paint raised the key.
        #[serde(default)]
        painter: Option<String>,
        traits: Vec<String>,
    },
    /// Every registered trait's surface (transitions without their guards: `TraitSurface` answers those) and the entities
    /// whose rows live in the browser.
    ProgramSurface,
    /// The names of the registered programs, the lazy ones loaded so far included, in name order. Each program a lazy
    /// load registers has a name of its own, so a `ProgramSurface` read under other names is no longer the program's.
    RegisteredPrograms,
    /// The theme `orbital` declares for its pages: its own, else its program's, as `@currentTheme` resolves it under no
    /// session key; null when neither declares one.
    OrbitalTheme { orbital: String },
    /// The store `entity`'s rows live in, which every row ask names (P-058 W19b-4): a host reading rows outside an ask
    /// lists this store, never one it derives.
    StoreOf { entity: String },
    /// Every browser-stored entity and the store its rows live in, a page's not loaded yet included: the object stores a
    /// browser host opens.
    BrowserStores,
    /// The answer a dispatch of `request` to `orbital` is owed by a kernel that holds no such orbital (a host with no
    /// program, or mid-swap): the response `open_request` refuses it with. An orbital the kernel holds is no question
    /// for this query; dispatch it.
    #[serde(rename_all = "camelCase")]
    DispatchRefusal {
        orbital: String,
        request: Box<crate::effects::response::EventRequest>,
        #[serde(default)]
        input: bool,
        #[serde(default)]
        wire: bool,
        #[serde(default)]
        client: Option<bool>,
    },
}

/// What a host does with a key its bus raised: dispatch one trait, hand the kernel the bare emit, or nothing.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum BusRoute {
    Dispatch {
        #[serde(rename = "trait")]
        trait_name: String,
        event: String,
    },
    Deliver { event: String },
    Unheard,
}

/// The `listens` of `def`, a trait of `orbital_name`, with each source's orbital resolved.
fn surface_listens(def: &TraitDefinition, orbital_name: &str) -> Vec<SurfaceListen> {
    def.listens
        .iter()
        .flat_map(|listens| listens.iter())
        .map(|listen| SurfaceListen {
            event: listen.event.to_string(),
            source: match &listen.source {
                None | Some(orbital_core_base::schema::ListenSource::Any) => None,
                Some(orbital_core_base::schema::ListenSource::Trait { trait_name, .. }) => {
                    Some(SurfaceListenSource {
                        orbital: orbital_name.to_string(),
                        trait_name: trait_name.clone(),
                    })
                }
                Some(orbital_core_base::schema::ListenSource::Orbital {
                    orbital,
                    trait_name,
                    ..
                }) => Some(SurfaceListenSource {
                    orbital: orbital.clone(),
                    trait_name: trait_name.clone(),
                }),
            },
        })
        .collect()
}

/// Whether `def` has a transition on `event` that a host may raise: a lifecycle event is not one.
fn takes_event(def: &TraitDefinition, event: &str) -> bool {
    crate::effects::response::LifecycleEvent::parse(event).is_none()
        && def.state_machine.transitions.iter().any(|t| t.event == event)
}

fn paints_guest_views(def: &TraitDefinition) -> Result<bool, orbital_core_base::serde_walk::WalkError> {
    for effect in def.state_machine.transitions.iter().flat_map(|t| t.effects.iter().flatten()) {
        if holds_guest_view(effect)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The event of the qualified key tail `<orbital>.<trait>.<event>` when it names this trait.
fn event_of_key<'a>(tail: &'a str, orbital: &str, trait_name: &str) -> Option<&'a str> {
    tail.strip_prefix(orbital)?.strip_prefix('.')?.strip_prefix(trait_name)?.strip_prefix('.')
}

/// The emitter a listen hears, its orbital resolved: the declared one, else the listening trait's own.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SurfaceListenSource {
    pub orbital: String,
    #[serde(rename = "trait")]
    pub trait_name: String,
}

/// One `listens` entry; `source` is `None` for a listen that hears any emitter.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SurfaceListen {
    pub event: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<SurfaceListenSource>,
}

/// One transition per source state.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SurfaceTransition {
    pub from: String,
    pub to: String,
    pub event: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(all(test, feature = "ts-export"), ts(type = "JsonValue", optional))]
    pub guard: Option<serde_json::Value>,
    #[serde(rename = "awaitRender", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(all(test, feature = "ts-export"), ts(type = "JsonValue", optional))]
    pub await_render: Option<Vec<orbital_core_base::ir::types::AwaitRender>>,
}

/// One declared tick of a trait: its name and the run-mode flags the kernel holds.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SurfaceTick {
    pub name: String,
    pub while_visible: bool,
    pub runs_in_background: bool,
}

/// One event a trait declares it emits, with the id the schema stamps on it.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SurfaceEmit {
    pub event: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_id: Option<String>,
}

/// What a host reads of one registered trait. `events` are the transition event keys without the lifecycle events
/// (`INIT`, `LOAD`, `$MOUNT`), deduplicated in declaration order.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TraitSurface {
    pub name: String,
    pub orbital: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub orbital_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trait_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entity: Option<String>,
    pub shared: bool,
    pub browser: bool,
    pub frame_key: String,
    pub ticks: Vec<SurfaceTick>,
    pub states: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub initial: Option<String>,
    pub events: Vec<String>,
    pub emits: Vec<SurfaceEmit>,
    pub listens: Vec<SurfaceListen>,
    pub transitions: Vec<SurfaceTransition>,
    /// The trait paints a `guest-view` (G-CROSS-400): a host hands it every event raised in its scope, and the kernel
    /// routes one a painted guest control carries or ignores it.
    pub paints_guest_views: bool,
}

/// Whether `value` (an effect) writes a `guest-view` node, read without writing it (G-ORBITAL-CORE-376).
fn holds_guest_view<T: serde::Serialize + ?Sized>(value: &T) -> Result<bool, orbital_core_base::serde_walk::WalkError> {
    use orbital_core_base::serde_walk::{walk, Step};
    let (mut typed, mut found) = (false, false);
    walk(value, &mut |step| {
        found |= typed && step == (Step::Str { at: None, text: "guest-view" });
        typed = step == Step::Key("type");
    })?;
    Ok(found)
}

/// What a host reads of the whole program: every registered trait in name order, the browser-stored entities, and every
/// registered orbital in name order. A lazy orbital with no eager part is listed once the kernel loaded it (EXEC-LOAD-2).
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProgramSurface {
    pub traits: Vec<TraitSurface>,
    pub browser_entities: Vec<String>,
    pub orbitals: Vec<OrbitalSurface>,
    /// Route pages, in program-name then declared order.
    pub pages: Vec<PageSurface>,
}

/// One route page as declared: what a host reads to address it and to write its document head.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PageSurface {
    pub name: String,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<PageMeta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<PageMeta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access: Option<PageAccess>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub indexing: Option<PageIndexing>,
    /// [`PageIndexing::excludes`]: what a host writes as the robots directive.
    pub noindex: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head: Option<PageHead>,
}

/// One registered orbital and the entities it declares inline, the primary one first.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OrbitalSurface {
    pub name: String,
    pub entities: Vec<EntitySurface>,
}

/// An entity as declared: its name, its `collection` if it names one, and whether its rows are browser-stored or
/// `runtime`.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EntitySurface {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub collection: Option<String>,
    pub browser: bool,
    pub runtime: bool,
}

fn json<T: serde::Serialize>(value: &T) -> Result<serde_json::Value, String> {
    serde_json::to_value(value).map_err(|e| format!("serialize: {e}"))
}

impl RuntimeKernel {
    /// The answer to one [`ContractQuery`], as JSON.
    pub fn contract_query(&self, query: ContractQuery) -> Result<serde_json::Value, String> {
        match query {
            ContractQuery::ExternalInputs => json(&self.external_inputs()),
            ContractQuery::ReadableEntities => {
                let mut names: Vec<String> = Vec::new();
                for schema in self.registered_programs() {
                    for name in readable_entities_of(&schema) {
                        if !names.contains(&name) {
                            names.push(name);
                        }
                    }
                }
                json(&names)
            }
            ContractQuery::FindExternalInput {
                orbital,
                trait_name,
                event,
            } => json(
                &self
                    .registered_programs()
                    .iter()
                    .find_map(|schema| find_external_input(schema, &orbital, &trait_name, &event)),
            ),
            ContractQuery::AdmitInput { orbital, trait_name, event, payload, entity_id, asked_under, client_id } => {
                if let Err(error) = self.ensure_orbital_loaded(&orbital) {
                    tracing::debug!(target: "almadar:trace:delivery", orbital, trait_name, event, %error, "admitInput: lazy load failed");
                }
                let declared = self
                    .external_inputs()
                    .iter()
                    .any(|i| i.orbital == orbital && i.trait_name == trait_name && i.event == event);
                if !declared {
                    return json(&serde_json::json!({
                        "refused": crate::effects::response::EventResponse::not_an_external_input(&trait_name, &event)
                    }));
                }
                let admitted = crate::effects::response::EventRequest {
                    event,
                    payload: Some(payload.unwrap_or_else(|| Value::object(orbital_core_base::value::ValueMap::default()))),
                    entity_id,
                    target_trait: Some(trait_name),
                    asked_under,
                    client_id,
                    ..Default::default()
                };
                json(&serde_json::json!({ "admitted": admitted }))
            }
            ContractQuery::DispatchRefusal { orbital, request, input, wire, client } => {
                if self.get_orbital(&orbital).is_some() {
                    return Err(format!("dispatchRefusal: orbital {orbital} is registered"));
                }
                let caller = super::request::RequestCaller { wire, input, client };
                match self.program_turn().open_request(&orbital, &request, caller) {
                    Ok(super::request::Opened::Answered(answer)) => json(&answer),
                    Ok(super::request::Opened::Run(_)) => Err(format!("dispatchRefusal: {orbital} opened to run")),
                    Err(failure) => json(&crate::effects::response::EventResponse::error(failure.message)),
                }
            }
            ContractQuery::FindInputByAddress { address, caller } => {
                let found = self.registered_programs().iter().find_map(|schema| {
                    let inputs = orbital_core_base::external_inputs::external_inputs_of(schema);
                    find_input_by_address(&inputs, &address, Some(caller.orbital.as_str()), &caller.trait_name)
                        .cloned()
                });
                json(&found)
            }
            ContractQuery::PayloadSchemaToJsonSchema { fields } => Ok(payload_json_schema(&fields)),
            ContractQuery::PayloadIssues { fields, value } => {
                json(&payload_issues(&fields, &value))
            }
            ContractQuery::FindInbound { name } => match self.inbound_route(&name) {
                Ok(route) => json(&serde_json::json!({ "route": route })),
                Err(answer) => json(&serde_json::json!({ "answer": answer })),
            },
            ContractQuery::InboundOnly {
                orbital,
                trait_name,
                event,
            } => json(
                &self
                    .inbound_only_trait(&orbital, trait_name.as_deref(), &event)
                    .map(|handler| {
                        let message = inbound_only_message(&handler, &event);
                        serde_json::json!({ "trait": handler, "message": message })
                    }),
            ),
            ContractQuery::InboundBegin {
                route,
                headers,
                raw_body,
                credential,
            } => json(&inbound_begin(
                &route,
                headers.iter().map(|(k, v)| (k.as_str(), v.as_str())),
                &raw_body,
                credential.as_deref(),
            )),
            ContractQuery::InboundAnswer {
                route,
                emitted,
                error,
            } => {
                let empty = Value::object(orbital_core_base::value::ValueMap::default());
                let emits: Vec<(&str, &Value)> = emitted
                    .iter()
                    .map(|e| (e.event.as_str(), e.payload.as_ref().unwrap_or(&empty)))
                    .collect();
                json(&answer_of_response(&route, emits, error.as_deref()))
            }
            ContractQuery::DispatchFailed { message } => json(&dispatch_failed(&message)),
            ContractQuery::IdentityEntity => {
                json(&self.registered_programs().iter().find_map(|schema| {
                    orbital_core_base::policy::identity_entity_name(schema).map(str::to_string)
                }))
            }
            ContractQuery::EntityOwner { entity } => json(&self.entity_owner_orbital(&entity)),
            ContractQuery::TraitSurface { trait_name } => json(&self.trait_surface(&trait_name)?),
            ContractQuery::BusRoute { key, source, painter, traits } => {
                json(&self.bus_route(&key, source.as_ref(), painter.as_deref(), &traits)?)
            }
            ContractQuery::ProgramSurface => json(&self.program_surface()?),
            ContractQuery::RegisteredPrograms => {
                json(&self.registered_programs().iter().map(|program| program.name.as_str()).collect::<Vec<_>>())
            }
            ContractQuery::OrbitalTheme { orbital } => {
                let programs = self.registered_programs();
                let program = programs
                    .iter()
                    .find(|program| program.orbitals.iter().any(|o| o.name == orbital))
                    .ok_or_else(|| format!("orbitalTheme: no registered program declares orbital {orbital}"))?;
                json(&orbital_core_base::theme::declared_theme(program, Some(&orbital)))
            }
            ContractQuery::StoreOf { entity } => json(&self.io.store_of(&entity)),
            ContractQuery::BrowserStores => json(&self.browser_stores()),
        }
    }

    /// Every browser-stored entity with the store its rows live in, those of pages not loaded yet by their stubs.
    fn browser_stores(&self) -> std::collections::BTreeMap<String, String> {
        let program = self.program();
        let mut stores = self.io.stores_of(program.entity_definitions.iter().filter(|(_, d)| d.browser).map(|(name, _)| name.as_str()));
        stores.extend(crate::kernel::lazy::pending_browser_stores(&program).map(|(entity, store)| (entity.clone(), store.clone())));
        stores
    }

    /// `rows` of `entity` narrowed by its declared `@read` (the one read gate), `@user` bound to `viewer` (`None`: no viewer):
    /// the rows a viewer reads, as JSON. The memberships `@held` names are read from `source`: a step passes its own view, so
    /// they park it.
    pub(crate) fn read_rows_through(&self, source: &dyn crate::entity_source::EntitySource, entity: &str, rows: &[Value], viewer: Option<&serde_json::Value>, meter: Option<&Arc<orbital_core_eval::evaluator::steps::StepMeter>>, islands: Option<&orbital_core_eval::evaluator::islands::RunIslands>) -> Result<serde_json::Value, String> {
        let bindings = match viewer.filter(|v| !v.is_null()) {
            None => serde_json::json!({ "state": "idle" }),
            Some(user) => serde_json::json!({ "user": user, "state": "idle" }),
        };
        let policy = match crate::entity_access::read_gate(self.program().entity_policies.get(entity), entity, crate::entity_access::ReadSite::VIEWER) {
            crate::entity_access::ReadScope::Refused(message) => return Err(message),
            crate::entity_access::ReadScope::Scoped(policy) => Some(policy),
            crate::entity_access::ReadScope::Unscoped => None,
        };
        let mut ctx = crate::embed::eval_wire::context_of(&bindings.to_string())?;
        if let Some(meter) = meter {
            ctx.set_step_meter(Arc::clone(meter));
        }
        if let Some(islands) = islands {
            ctx.set_islands(islands.clone());
        }
        let ctx = self.held_read_from(source, &policy.iter().map(crate::entity_access::Policy::value).collect::<Vec<_>>(), &ctx).map_err(|fault| fault.to_string())?;
        let scoped = crate::embed::eval_wire::scope_rows(rows.to_vec(), policy, None, Default::default(), &ctx, entity)?;
        let scoped = orbital_core_base::js_readable::to_js_readable_json(&scoped)?;
        from_json_str(&scoped).map_err(|e| format!("parse scoped rows: {e}"))
    }

    /// [`ContractQuery::BusRoute`]. An echo this kernel dispatched is already delivered. A guest's emit reaches only the
    /// trait in whose scope it was raised that paints guest views, as `<Painter>.<EVENT>`. A qualified key dispatches the
    /// trait it names when that trait takes the event or a page trait listens to it; a bare name is an emit.
    pub fn bus_route(&self, key: &str, source: Option<&BusEventSource>, painter: Option<&str>, traits: &[String]) -> Result<BusRoute, String> {
        let Some(tail) = key.strip_prefix("UI:") else {
            return Ok(BusRoute::Unheard);
        };
        let program = self.program();
        let echo = source.is_some_and(|s| {
            s.dispatched == Some(true) && s.r#trait.as_deref().is_some_and(|t| program.trait_definitions.contains_key(t))
        });
        if echo {
            return Ok(BusRoute::Unheard);
        }
        let mut bare = false;
        for name in traits {
            let def = program.trait_definitions.get(name).ok_or_else(|| format!("unknown trait: {name}"))?;
            let orbital = program
                .trait_homes
                .get(name)
                .and_then(|(schema, index)| program.schemas.get(schema)?.orbitals.get(*index))
                .ok_or_else(|| format!("no orbital declares trait {name}"))?;
            let own = event_of_key(tail, &orbital.name, name);
            if let Some(painter) = painter {
                if let Some(event) = own {
                    if paints_guest_views(def).map_err(|e| format!("effects of {name}: {e}"))? {
                        return Ok(BusRoute::Dispatch { trait_name: name.clone(), event: format!("{painter}.{event}") });
                    }
                }
                continue;
            }
            if let Some(event) = own.filter(|event| takes_event(def, event)) {
                return Ok(BusRoute::Dispatch { trait_name: name.clone(), event: event.to_string() });
            }
            bare |= takes_event(def, tail);
            for listen in surface_listens(def, &orbital.name) {
                if let Some(from) = &listen.source {
                    if event_of_key(tail, &from.orbital, &from.trait_name) == Some(listen.event.as_str()) {
                        return Ok(BusRoute::Dispatch { trait_name: from.trait_name.clone(), event: listen.event.clone() });
                    }
                }
                bare |= listen.event == tail;
            }
        }
        Ok(if bare { BusRoute::Deliver { event: tail.to_string() } } else { BusRoute::Unheard })
    }

    /// The surface of the registered trait `trait_name`; an unknown or ambiguous trait is an error.
    pub fn trait_surface(&self, trait_name: &str) -> Result<TraitSurface, String> {
        let owners = crate::trait_owners::TraitOwners::from_kernel(self);
        let programs = self.registered_programs();
        self.trait_surface_with(&SurfaceScope::of(&owners, &programs), trait_name, true)
    }

    /// [`Self::trait_surface`], its transitions' guards included only when `guards`: the program surface every open
    /// reads leaves them out (a debugger asks one trait's surface for them). `scope` is read once per query.
    fn trait_surface_with(&self, scope: &SurfaceScope<'_>, trait_name: &str, guards: bool) -> Result<TraitSurface, String> {
        use crate::effects::response::LifecycleEvent;
        let orbital_name = scope.owners.owning_orbital(trait_name)?;
        let identity = self.emit_source(trait_name);
        let frame_key = self.trait_frame_key(trait_name);
        let registered = self.program();
        let def = registered
            .trait_definitions
            .get(trait_name)
            .ok_or_else(|| format!("unknown trait: {trait_name}"))?;
        let orbital = scope
            .orbitals
            .get(orbital_name)
            .copied()
            .ok_or_else(|| format!("unknown orbital: {orbital_name}"))?;
        let entity = def.linked_entity.clone().or_else(|| match &orbital.entity {
            EntityRef::Inline(e) => Some(e.name.clone()),
            EntityRef::Reference(r) => Some(r.clone()),
            EntityRef::Extends(e) => Some(e.reference.clone()),
        });
        let shared = entity.as_deref().is_some_and(|name| scope.shared_entities.contains(name));
        let browser = entity.as_deref().is_some_and(|name| {
            registered
                .entity_definitions
                .get(name)
                .is_some_and(|d| d.browser)
        });
        let ticks = def
            .ticks
            .iter()
            .flatten()
            .map(|t| SurfaceTick {
                name: t.name.to_string(),
                while_visible: t.while_visible,
                runs_in_background: t.background,
            })
            .collect();
        let machine = &def.state_machine;
        let mut events: Vec<String> = Vec::new();
        let mut transitions = Vec::new();
        for t in &machine.transitions {
            let guard = t
                .guard
                .as_ref()
                .filter(|_| guards)
                .map(serde_json::to_value)
                .transpose()
                .map_err(|e| format!("guard of {} on {}: {e}", t.event, trait_name))?;
            if LifecycleEvent::parse(&t.event).is_none() && !events.contains(&t.event) {
                events.push(t.event.clone());
            }
            for from in t.from.states() {
                transitions.push(SurfaceTransition {
                    from: from.to_string(),
                    to: t.to.clone(),
                    event: t.event.clone(),
                    guard: guard.clone(),
                    await_render: t.await_render.clone(),
                });
            }
        }
        let paints_guest_views = paints_guest_views(def).map_err(|e| format!("effects of {trait_name}: {e}"))?;
        let listens = surface_listens(def, orbital_name);
        let emits = def
            .emits
            .iter()
            .flatten()
            .map(|e| SurfaceEmit {
                event: e.event.clone(),
                event_id: e.event_id.clone(),
            })
            .collect();
        Ok(TraitSurface {
            name: trait_name.to_string(),
            orbital: orbital_name.to_string(),
            orbital_id: identity.orbital_id.map(String::from),
            trait_id: identity.trait_id.map(String::from),
            entity,
            shared,
            browser,
            frame_key,
            ticks,
            states: machine.states.iter().map(|s| s.name.to_string()).collect(),
            initial: machine
                .states
                .iter()
                .find(|s| s.is_initial == Some(true))
                .map(|s| s.name.to_string()),
            paints_guest_views,
            events,
            emits,
            listens,
            transitions,
        })
    }

    /// Every registered trait's surface in trait-name order; an ambiguous trait is an error.
    pub fn program_surface(&self) -> Result<ProgramSurface, String> {
        let owners = crate::trait_owners::TraitOwners::from_kernel(self);
        let programs = self.registered_programs();
        let scope = SurfaceScope::of(&owners, &programs);
        let traits = owners
            .iter()
            .map(|(name, _)| self.trait_surface_with(&scope, name, false))
            .collect::<Result<Vec<_>, _>>()?;
        let browser_entities: Vec<String> = self.browser_stores().into_keys().collect();
        let orbitals = scope
            .orbitals
            .values()
            .map(|orbital| OrbitalSurface {
                name: orbital.name.clone(),
                entities: orbital
                    .entity_refs()
                    .filter_map(|entity| match entity {
                        EntityRef::Inline(d) => Some(EntitySurface {
                            name: d.name.clone(),
                            collection: d.collection.clone(),
                            browser: d.browser,
                            runtime: d.persistence == Some(orbital_core_base::schema::types::Persistence::Runtime),
                        }),
                        _ => None,
                    })
                    .collect(),
            })
            .collect();
        let mut pages = Vec::new();
        self.program().each_inline_page_of(|_, page| {
            if page.is_route() {
                pages.push(PageSurface {
                    name: page.name.clone(),
                    path: page.path.clone(),
                    title: page.title.clone(),
                    description: page.description.clone(),
                    access: page.access,
                    indexing: page.indexing,
                    noindex: PageIndexing::excludes(page.access, page.indexing),
                    head: page.head.clone(),
                });
            }
        });
        Ok(ProgramSurface {
            traits,
            browser_entities,
            orbitals,
            pages,
        })
    }

    /// The orbital, across every registered program, that declares `entity` inline (its primary entity or an auxiliary).
    pub fn entity_owner_orbital(&self, entity: &str) -> Option<String> {
        self.registered_programs().iter().find_map(|schema| {
            schema.orbitals.iter().find_map(|orbital| {
                orbital
                    .entity_refs()
                    .any(|er| matches!(er, EntityRef::Inline(def) if def.name == entity))
                    .then(|| orbital.name.clone())
            })
        })
    }
}

/// The answer to a [`ContractQuery`] for a host with no registered program: the kernel's own answers on an empty
/// kernel (EXEC-INBOUND-1: an unregistered hook is `unknown_hook`).
pub fn contract_query_without_program(query: ContractQuery) -> Result<serde_json::Value, String> {
    RuntimeKernel::new(
        orbital_core_base::effect_types::RuntimeEnvironment::Server,
        std::sync::Arc::new(crate::entity_source::InMemoryEntityCache::new()),
        crate::config::KernelConfig::new(crate::config::HostScheduler::CallingThread),
    )
    .contract_query(query)
}

/// What every trait surface of one query reads of the registered programs, read once: the trait owners, each orbital
/// by name (its first declaration, as `get_orbital` answers it) and the entities declared inline as `[shared]`.
struct SurfaceScope<'a> {
    owners: &'a crate::trait_owners::TraitOwners,
    orbitals: BTreeMap<&'a str, &'a orbital_core_base::schema::types::Orbital>,
    shared_entities: std::collections::BTreeSet<&'a str>,
}

impl<'a> SurfaceScope<'a> {
    fn of(owners: &'a crate::trait_owners::TraitOwners, programs: &'a [Arc<OrbitalSchema>]) -> Self {
        let mut orbitals = BTreeMap::new();
        let mut shared_entities = std::collections::BTreeSet::new();
        for orbital in programs.iter().flat_map(|schema| schema.orbitals.iter()) {
            orbitals.entry(orbital.name.as_str()).or_insert(orbital);
            for entity in orbital.entity_refs() {
                if let EntityRef::Inline(d) = entity {
                    if d.shared {
                        shared_entities.insert(d.name.as_str());
                    }
                }
            }
        }
        Self { owners, orbitals, shared_entities }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbital_core_base::json_value::from_json_value;
    use crate::entity_source::InMemoryEntityCache;
    use crate::kernel::{KernelConfig, RuntimeEnvironment};
    use serde_json::json;

    fn kernel() -> Arc<RuntimeKernel> {
        let kernel = RuntimeKernel::new(
            RuntimeEnvironment::Server,
            Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
            KernelConfig::new(crate::support::SCHEDULER),
        );
        let schema: OrbitalSchema = from_json_value(&json!({
            "name": "App",
            "inbound": ["hook"],
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "Cal",
                "entity": { "name": "Note", "collection": "notes", "fields": [{ "name": "id", "type": "string" }, { "name": "owner", "type": "string" }],
                            "read_policy": ["=", "@entity.owner", "@user.id"] },
                "auxiliaryEntities": [{ "name": "Scratch", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] }],
                "traits": [{
                    "name": "Push",
                    "linkedEntity": "Note",
                    "emits": [{ "event": "ANSWERED" }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [
                            { "key": "PUSH", "inbound": { "name": "hook", "answers": "ANSWERED" } },
                            { "key": "ADD", "input": true, "payloadSchema": [{ "name": "title", "type": "string", "required": true }] }
                        ],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "PUSH", "effects": [["emit", "ANSWERED", { "status": 200, "body": "ok" }]] },
                            { "from": "idle", "to": "idle", "event": "ADD" }
                        ]
                    }
                }]
            }]
        }))
        .unwrap();
        kernel.register_schema(schema).unwrap();
        kernel
    }

    // G-ORBITAL-SHELL-RUST-051: the reflection is built once per registration and shared by every read between them.
    #[test]
    fn the_inputs_reflection_is_built_once_per_registration() {
        let k = kernel();
        let first = k.program().reflection();
        assert!(Arc::ptr_eq(&first, &k.program().reflection()));
        assert_eq!(first.readable_entities, vec!["Note".to_string()]);
        assert_eq!(k.external_inputs(), k.external_inputs());
        let next = k.program().next();
        assert!(!Arc::ptr_eq(&first, &next.reflection()));
    }

    #[test]
    fn a_dispatch_to_an_orbital_the_kernel_does_not_hold_is_answered_with_the_kernels_404() {
        let answer = contract_query_without_program(
            from_json_value(&json!({ "kind": "dispatchRefusal", "orbital": "Gone", "request": { "event": "INIT" } })).expect("query"),
        )
        .expect("answer");
        assert_eq!(answer["success"], json!(false));
        assert_eq!(answer["error"], json!("Orbital not found: Gone"));
    }

    fn ask(k: &RuntimeKernel, query: serde_json::Value) -> serde_json::Value {
        k.contract_query(from_json_value(&query).expect("query"))
            .expect("answer")
    }

    fn await_render() -> serde_json::Value {
        json!({ "trait": "Panel", "slot": "main", "skeleton": { "shape": { "variant": "list", "rows": 3 } } })
    }

    fn surface_kernel() -> Arc<RuntimeKernel> {
        let kernel = RuntimeKernel::new(
            RuntimeEnvironment::Server,
            Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
            KernelConfig::new(crate::support::SCHEDULER),
        );
        let schema: OrbitalSchema = from_json_value(&json!({
            "name": "App",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "Door",
                "id": "orb_door",
                "entity": { "name": "Lock", "collection": "locks", "shared": true, "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number" }] },
                "traits": [{
                    "name": "Gate",
                    "linkedEntity": "Lock",
                    "ticks": [
                        { "name": "poll", "interval": 1000, "effects": [["log", "tick"]], "whileVisible": true },
                        { "name": "sweep", "interval": "5s", "effects": [["log", "tick"]], "runsInBackground": true }
                    ],
                    "listens": [{ "event": "PING", "triggers": "OPEN", "source": { "kind": "trait", "trait": "Bell" } }],
                    "stateMachine": {
                        "states": [{ "name": "shut", "isInitial": true }, { "name": "open" }],
                        "events": [{ "key": "OPEN" }, { "key": "INIT" }],
                        "transitions": [
                            { "from": "shut", "to": "open", "event": "OPEN", "guard": [">", "@entity.n", 1.0], "awaitRender": [await_render()] },
                            { "from": ["open"], "to": "shut", "event": "INIT" }
                        ]
                    }
                }]
            }]
        }))
        .unwrap();
        kernel.register_schema(schema).unwrap();
        kernel
    }

    #[test]
    fn a_trait_surface_is_what_the_kernel_holds_of_the_trait() {
        let k = surface_kernel();
        assert_eq!(
            ask(&k, json!({ "kind": "traitSurface", "trait": "Gate" })),
            json!({
                "name": "Gate",
                "orbital": "Door",
                "orbitalId": "orb_door",
                "entity": "Lock",
                "shared": true,
                "browser": false,
                "frameKey": "$shared::Lock",
                "ticks": [
                    { "name": "poll", "whileVisible": true, "runsInBackground": false },
                    { "name": "sweep", "whileVisible": false, "runsInBackground": true }
                ],
                "states": ["shut", "open"],
                "initial": "shut",
                "events": ["OPEN"],
                "emits": [],
                "listens": [{ "event": "PING", "source": { "orbital": "Door", "trait": "Bell" } }],
                "transitions": [
                    { "from": "shut", "to": "open", "event": "OPEN", "guard": [">", "@entity.n", 1], "awaitRender": [await_render()] },
                    { "from": "open", "to": "shut", "event": "INIT" }
                ],
                "paintsGuestViews": false
            })
        );
    }

    #[test]
    fn a_trait_that_paints_a_guest_view_says_so_on_its_surface() {
        let kernel = RuntimeKernel::new(
            RuntimeEnvironment::Server,
            Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
            KernelConfig::new(crate::support::SCHEDULER),
        );
        let schema: OrbitalSchema = from_json_value(&json!({
            "name": "App",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "Stage",
                "entity": { "name": "Run", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "Host",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [
                            ["render-ui", "main", { "type": "stack", "children": [
                                { "type": "guest-view", "guest": "guest-1", "source": "List", "deliver": "GUEST_CONTROL", "children": [] }
                            ] }]
                        ] }]
                    }
                }, {
                    "name": "Plain",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [
                            ["render-ui", "main", { "type": "typography", "content": "guest-view" }]
                        ] }]
                    }
                }]
            }]
        }))
        .unwrap();
        kernel.register_schema(schema).unwrap();
        assert_eq!(ask(&kernel, json!({ "kind": "traitSurface", "trait": "Host" }))["paintsGuestViews"], true);
        assert_eq!(
            ask(&kernel, json!({ "kind": "traitSurface", "trait": "Plain" }))["paintsGuestViews"],
            false,
            "control: the words in a paint's text are not a guest-view node"
        );
        let guest = |key: &str| ask(&kernel, json!({ "kind": "busRoute", "key": key, "painter": "Painter", "traits": ["Host", "Plain"] }));
        assert_eq!(guest("UI:Stage.Host.ASK"), json!({ "kind": "dispatch", "trait": "Host", "event": "Painter.ASK" }));
        assert_eq!(guest("UI:Stage.Plain.ASK"), json!({ "kind": "unheard" }));
        assert_eq!(guest("UI:ASK"), json!({ "kind": "unheard" }));
    }

    /// EXEC-ENDPOINT-3b.
    #[test]
    fn a_bus_key_is_routed_by_what_the_page_traits_declare() {
        let k = surface_kernel();
        let route = |key: &str, source: serde_json::Value| ask(&k, json!({ "kind": "busRoute", "key": key, "source": source, "traits": ["Gate"] }));
        let click = |key: &str| route(key, serde_json::Value::Null);
        assert_eq!(click("UI:Door.Gate.OPEN"), json!({ "kind": "dispatch", "trait": "Gate", "event": "OPEN" }));
        assert_eq!(click("UI:Door.Bell.PING"), json!({ "kind": "dispatch", "trait": "Bell", "event": "PING" }));
        assert_eq!(click("UI:OPEN"), json!({ "kind": "deliver", "event": "OPEN" }));
        assert_eq!(click("UI:PING"), json!({ "kind": "deliver", "event": "PING" }));
        for unheard in ["UI:Door.Gate.INIT", "UI:INIT", "UI:UNRELATED", "UI:Door.Other.OPEN", "SERVER:OPEN"] {
            assert_eq!(click(unheard), json!({ "kind": "unheard" }), "{unheard}");
        }
        assert_eq!(route("UI:OPEN", json!({ "trait": "Gate", "dispatched": true })), json!({ "kind": "unheard" }));
        assert_eq!(route("UI:OPEN", json!({ "trait": "Elsewhere", "dispatched": true })), json!({ "kind": "deliver", "event": "OPEN" }));
        assert_eq!(
            ask(&k, json!({ "kind": "busRoute", "key": "UI:Door.Gate.OPEN", "painter": "Guest", "traits": ["Gate"] })),
            json!({ "kind": "unheard" }),
            "control: a guest's emit reaches no trait that paints no guest view"
        );
    }

    #[test]
    fn a_trait_surface_carries_the_trait_id_and_the_declared_emits_with_their_event_ids() {
        let kernel = RuntimeKernel::new(
            RuntimeEnvironment::Server,
            Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
            KernelConfig::new(crate::support::SCHEDULER),
        );
        let schema: OrbitalSchema = from_json_value(&json!({
            "name": "App",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "Bell",
                "entity": { "name": "Ring", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "Ringer",
                    "id": "trt_ringer",
                    "emits": [{ "event": "RUNG", "eventId": "evt_rung" }, { "event": "MUTED" }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "GO" }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "GO" }]
                    }
                }]
            }]
        }))
        .unwrap();
        kernel.register_schema(schema).unwrap();
        let surface = ask(&kernel, json!({ "kind": "traitSurface", "trait": "Ringer" }));
        assert_eq!(surface["traitId"], "trt_ringer");
        assert_eq!(
            surface["emits"],
            json!([{ "event": "RUNG", "eventId": "evt_rung" }, { "event": "MUTED" }])
        );
    }

    #[test]
    fn an_unshared_browser_trait_keys_its_frame_by_its_own_name() {
        let kernel = RuntimeKernel::new(
            RuntimeEnvironment::Server,
            Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
            KernelConfig::new(crate::support::SCHEDULER),
        );
        let schema: OrbitalSchema = from_json_value(&json!({
            "name": "App",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "Shelf",
                "entity": { "name": "Book", "collection": "books", "browser": true, "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "Reader",
                    "linkedEntity": "Book",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "READ" }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "READ" }]
                    }
                }]
            }]
        }))
        .unwrap();
        kernel.register_schema(schema).unwrap();
        let surface = ask(
            &kernel,
            json!({ "kind": "traitSurface", "trait": "Reader" }),
        );
        assert_eq!(surface["frameKey"], "Reader");
        assert_eq!(surface["browser"], true);
        assert_eq!(surface["shared"], false);
        assert_eq!(surface["ticks"], json!([]));
        assert!(surface.get("orbitalId").is_none(), "{surface}");
    }

    #[test]
    fn the_store_of_an_entity_is_its_declared_collection_and_otherwise_its_name() {
        let kernel = surface_kernel();
        let store = |entity: &str| kernel.contract_query(from_json_value(&json!({ "kind": "storeOf", "entity": entity })).expect("query")).unwrap();
        assert_eq!(store("Lock"), json!("locks"));
        assert_eq!(store("Undeclared"), json!("Undeclared"), "control: an entity declaring no collection is stored under its name");
    }

    #[test]
    fn the_browser_stores_are_each_browser_entity_s_store() {
        let kernel = surface_kernel();
        let stores = |kernel: &RuntimeKernel| kernel.contract_query(from_json_value(&json!({ "kind": "browserStores" })).expect("query")).unwrap();
        assert_eq!(stores(&kernel), json!({}), "control: a program with no browser-stored entity names no store");
        let shelf: OrbitalSchema = from_json_value(&json!({
            "name": "Shelves",
            "typeContractVersion": 1,
            "orbitals": [
                {
                    "name": "Shelf",
                    "entity": { "name": "Book", "collection": "books", "browser": true, "fields": [{ "name": "id", "type": "string" }] },
                    "traits": []
                },
                {
                    "name": "Loose",
                    "entity": { "name": "Note", "browser": true, "fields": [{ "name": "id", "type": "string" }] },
                    "traits": []
                }
            ]
        }))
        .unwrap();
        kernel.register_schema(shelf).unwrap();
        assert_eq!(stores(&kernel), json!({ "Book": "books", "Note": "Note" }), "the declared collection, else the entity's name; Lock is not browser-stored");
        let site: OrbitalSchema = from_json_value(&json!({
            "name": "Site", "typeContractVersion": 1, "orbitals": [{ "name": "Home", "entity": { "name": "Greeting", "fields": [{ "name": "id", "type": "string" }] }, "traits": [] }],
            "lazyPages": [{ "path": "/tasks", "name": "Tasks", "orbital": "TaskDemo", "orbRef": "lazy/TaskDemo.orb", "browserStores": { "Task": "docex_tasks" } }]
        }))
        .unwrap();
        kernel.set_lazy_source(Arc::new(crate::HostReadLazy));
        kernel.register_schema(site).unwrap();
        assert_eq!(stores(&kernel), json!({ "Book": "books", "Note": "Note", "Task": "docex_tasks" }), "a page not loaded yet names its own");
    }

    #[test]
    fn a_program_surface_holds_every_trait_and_the_browser_entities() {
        let kernel = surface_kernel();
        let shelf: OrbitalSchema = from_json_value(&json!({
            "name": "Shelves",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "Shelf",
                "entity": { "name": "Book", "collection": "books", "browser": true, "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "Reader",
                    "linkedEntity": "Book",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "READ" }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "READ" }]
                    }
                }]
            }]
        }))
        .unwrap();
        kernel.register_schema(shelf).unwrap();
        let program = ask(&kernel, json!({ "kind": "programSurface" }));
        assert_eq!(program["browserEntities"], json!(["Book"]));
        let traits = program["traits"].as_array().expect("traits");
        let names: Vec<_> = traits.iter().map(|t| t["orbital"].clone()).collect();
        assert_eq!(names, vec![json!("Door"), json!("Shelf")]);
        let mut gate = ask(&kernel, json!({ "kind": "traitSurface", "trait": "Gate" }));
        assert_eq!(gate["transitions"][0]["guard"], json!([">", "@entity.n", 1]), "one trait's surface carries its guards");
        assert!(traits[0]["transitions"][0].get("guard").is_none(), "the program surface every open reads leaves them out");
        for transition in gate["transitions"].as_array_mut().expect("transitions") {
            transition.as_object_mut().expect("transition").remove("guard");
        }
        assert_eq!(traits[0], gate, "control: otherwise the same surface");
        assert_eq!(
            traits[1],
            ask(
                &kernel,
                json!({ "kind": "traitSurface", "trait": "Reader" })
            )
        );
    }

    fn one_trait_program(program: &str, orbital: &str, entity: serde_json::Value, trait_name: &str) -> OrbitalSchema {
        from_json_value(&json!({
            "name": program,
            "typeContractVersion": 1,
            "orbitals": [{
                "name": orbital,
                "entity": entity,
                "traits": [{
                    "name": trait_name,
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "GO" }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "GO" }]
                    }
                }]
            }]
        }))
        .unwrap()
    }

    #[test]
    fn the_trait_owners_read_in_one_pass_are_the_orbitals_the_kernel_lists() {
        let kernel = surface_kernel();
        kernel.register_schema(one_trait_program("Shelves", "Shelf", json!({ "name": "Book", "collection": "books", "fields": [{ "name": "id", "type": "string" }] }), "Reader")).unwrap();
        let mut listed: BTreeMap<String, std::collections::BTreeSet<String>> = BTreeMap::new();
        for info in kernel.list_orbitals() {
            let detail = kernel.get_orbital(&info.name).expect("listed orbital");
            for trait_name in detail.traits {
                listed.entry(trait_name).or_default().insert(detail.name.clone());
            }
        }
        let owners = crate::trait_owners::TraitOwners::from_kernel(&kernel);
        let read: BTreeMap<String, std::collections::BTreeSet<String>> = owners.iter().map(|(t, o)| (t.clone(), o.clone())).collect();
        assert_eq!(read.len(), 2, "{read:?}");
        assert_eq!(read, listed);
    }

    #[test]
    fn a_trait_on_a_shared_entity_is_shared_in_the_program_surface_as_in_its_own() {
        let kernel = surface_kernel();
        kernel.register_schema(one_trait_program("Boards", "Board", json!({ "name": "Pin", "collection": "pins", "fields": [{ "name": "id", "type": "string" }] }), "Pinner")).unwrap();
        let program = ask(&kernel, json!({ "kind": "programSurface" }));
        let traits = program["traits"].as_array().expect("traits");
        let gate = traits.iter().find(|t| t["name"] == "Gate").expect("Gate");
        assert_eq!(gate["shared"], true, "Gate's Lock is declared shared");
        let pinner = traits.iter().find(|t| t["name"] == "Pinner").expect("Pinner");
        assert_eq!(pinner["shared"], false, "control: a trait whose entity is not shared");
        assert_eq!(pinner, &ask(&kernel, json!({ "kind": "traitSurface", "trait": "Pinner" })));
    }


    #[test]
    fn a_program_surface_lists_the_route_pages_in_order_and_control_a_protocol_page_is_not_listed() {
        let kernel = surface_kernel();
        assert_eq!(ask(&kernel, json!({ "kind": "programSurface" }))["pages"], json!([]), "control: no pages, none listed");
        let site: OrbitalSchema = from_json_value(&json!({
            "name": "Site",
            "typeContractVersion": 1,
            "lazyPages": [{ "path": "/about", "name": "AboutPage", "orbital": "About","orbRef": "lazy/About.orb" }],
            "orbitals": [{
                "name": "Items",
                "entity": { "name": "Item", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [],
                "pages": [
                    { "name": "Seed", "path": "", "protocol": "boot" },
                    { "name": "Detail", "path": "/items/:id", "title": ["i18n/t", "items.detail"], "description": "One item" },
                    { "name": "Home", "path": "/", "access": "authenticated", "indexing": "noindex",
                      "head": { "title": "Home", "alternates": [{ "locale": "en", "path": "/" }], "image": "https://example.org/a.png" } }
                ]
            }]
        }))
        .unwrap();
        kernel.set_lazy_source(Arc::new(crate::HostReadLazy));
        kernel.register_schema(site).unwrap();
        let detail = json!({ "name": "Detail", "path": "/items/:id", "title": ["i18n/t", "items.detail"], "description": "One item", "noindex": false });
        let home = json!({ "name": "Home", "path": "/", "access": "authenticated", "indexing": "noindex", "noindex": true,
            "head": { "title": "Home", "alternates": [{ "locale": "en", "path": "/" }], "image": "https://example.org/a.png" } });
        assert_eq!(ask(&kernel, json!({ "kind": "programSurface" }))["pages"], json!([detail, home]), "a lazy page is not listed before it loads");
        let programs = || ask(&kernel, json!({ "kind": "registeredPrograms" }));
        assert_eq!(programs(), json!(["App", "Site"]), "control: a pending lazy page has registered no program");
        let other = one_trait_program("Other", "Other", json!({ "name": "Row", "fields": [{ "name": "id", "type": "string" }] }), "Reader");
        let refused = kernel.load_orbital_from("About", crate::LazyProgram { schema: other }).unwrap_err().to_string();
        assert!(refused.contains("declares no orbital `About`"), "a file without the page's orbital is refused by the kernel: {refused}");
        let about: OrbitalSchema = from_json_value(&json!({
            "name": "About",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "About",
                "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [],
                "pages": [{ "name": "AboutPage", "path": "/about" }]
            }]
        }))
        .unwrap();
        kernel.load_orbital_from("About", crate::LazyProgram { schema: about }).unwrap();
        assert_eq!(programs(), json!(["About", "App", "Site"]), "a loaded lazy page that binds no trait still names its program");
        assert_eq!(
            ask(&kernel, json!({ "kind": "programSurface" }))["pages"],
            json!([{ "name": "AboutPage", "path": "/about", "noindex": false }, detail, home]),
            "in program-name order, whatever order they registered in"
        );
    }

    #[test]
    fn an_orbital_s_theme_is_its_own_else_its_program_s_as_current_theme_resolves_it() {
        let orbital = |name: &str, theme: serde_json::Value| {
            let mut orbital = json!({
                "name": name,
                "entity": { "name": format!("{name}Row"), "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": format!("{name}View"),
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [], "transitions": [] }
                }]
            });
            if !theme.is_null() {
                orbital["theme"] = theme;
            }
            orbital
        };
        let kernel = surface_kernel();
        let themed: OrbitalSchema = from_json_value(&json!({
            "name": "Themed",
            "typeContractVersion": 1,
            "theme": "corporate-light",
            "orbitals": [
                orbital("Own", json!("art-deco-dark")),
                orbital("Inline", json!({ "name": "sand", "tokens": {} })),
                orbital("Plain", json!(null))
            ]
        }))
        .unwrap();
        kernel.register_schema(themed).unwrap();
        let theme = |orbital: &str| ask(&kernel, json!({ "kind": "orbitalTheme", "orbital": orbital }));
        assert_eq!(theme("Own"), json!("art-deco-dark"));
        assert_eq!(theme("Inline")["name"], json!("sand"), "an inline theme is answered as its definition");
        assert_eq!(theme("Plain"), json!("corporate-light"), "an orbital declaring none takes its program's");
        assert_eq!(theme("Door"), json!(null), "control: neither the orbital nor its program declares one");
        for (orbital, key) in [("Own", "art-deco-dark"), ("Inline", "sand-light"), ("Plain", "corporate-light")] {
            assert_eq!(kernel.program_turn().current_theme_key_for_trait(&format!("{orbital}View")), key, "`@currentTheme` agrees");
        }
        let unknown = kernel.contract_query(from_json_value(&json!({ "kind": "orbitalTheme", "orbital": "Nowhere" })).expect("query"));
        assert!(unknown.unwrap_err().contains("Nowhere"), "an orbital no program declares is refused by name");
    }

    #[test]
    fn a_transition_without_await_render_round_trips_unchanged() {
        let transition = json!({ "from": "a", "to": "b", "event": "GO" });
        let parsed: orbital_core_base::schema::TransitionDefinition =
            from_json_value(&transition).expect("transition");
        assert_eq!(parsed.await_render, None);
        assert_eq!(serde_json::to_value(&parsed).expect("json"), transition);
    }

    #[test]
    fn an_unknown_trait_has_no_surface() {
        let k = surface_kernel();
        let err = k
            .contract_query(
                from_json_value(&json!({ "kind": "traitSurface", "trait": "Nope" }))
                    .expect("query"),
            )
            .expect_err("unknown trait");
        assert!(err.contains("unknown trait: Nope"), "{err}");
    }

    #[test]
    fn external_inputs_and_readable_entities_are_the_programs() {
        let k = kernel();
        let inputs = ask(&k, json!({ "kind": "externalInputs" }));
        assert_eq!(inputs[0]["event"], "ADD");
        assert_eq!(
            ask(&k, json!({ "kind": "readableEntities" })),
            json!(["Note"])
        );
        assert_eq!(
            ask(
                &k,
                json!({ "kind": "findExternalInput", "orbital": "Cal", "trait": "Push", "event": "ADD" })
            )["event"],
            "ADD"
        );
        assert!(ask(&k, json!({ "kind": "findExternalInput", "orbital": "Cal", "trait": "Push", "event": "PUSH" })).is_null());
    }

    // G-ORBITAL-SHELL-TYPESCRIPT-214: the kernel admits an outside input or refuses it, so no host builds the refusal.
    #[test]
    fn a_declared_input_is_admitted_as_the_request_to_send() {
        let k = kernel();
        assert_eq!(
            ask(&k, json!({ "kind": "admitInput", "orbital": "Cal", "trait": "Push", "event": "ADD", "payload": { "title": "t" }, "entityId": "n1" })),
            json!({ "admitted": { "event": "ADD", "payload": { "title": "t" }, "entityId": "n1", "targetTrait": "Push" } })
        );
    }

    #[test]
    fn an_admitted_input_carries_the_dispatch_and_client_that_asked_for_it() {
        assert_eq!(
            ask(&kernel(), json!({ "kind": "admitInput", "orbital": "Cal", "trait": "Push", "event": "ADD", "askedUnder": 7, "clientId": "tab-1" })),
            json!({ "admitted": { "event": "ADD", "payload": {}, "targetTrait": "Push", "askedUnder": 7, "clientId": "tab-1" } })
        );
    }

    #[test]
    fn control_an_undeclared_input_is_refused_in_the_kernels_wording() {
        let refused = ask(&kernel(), json!({ "kind": "admitInput", "orbital": "Cal", "trait": "Push", "event": "PUSH" }));
        assert_eq!(refused["refused"]["rejections"][0]["code"], "not-an-external-input", "{refused}");
        assert_eq!(refused["refused"]["error"], "Push.PUSH is not a declared external input");
        assert!(refused.get("admitted").is_none());
    }

    #[test]
    fn edge_a_kernel_with_no_program_refuses_every_input() {
        let refused = contract_query_without_program(
            from_json_value(&json!({ "kind": "admitInput", "orbital": "Cal", "trait": "Push", "event": "ADD" })).expect("query"),
        )
        .expect("answer");
        assert_eq!(refused["refused"]["rejections"][0]["code"], "not-an-external-input", "{refused}");
    }

    #[test]
    fn a_host_with_no_program_gets_the_kernels_empty_answers() {
        assert!(contract_query_without_program(
            from_json_value(&json!({ "kind": "findExternalInput", "orbital": "Cal", "trait": "Push", "event": "ADD" })).expect("query")
        )
        .expect("answer")
        .is_null());
        assert_eq!(
            contract_query_without_program(
                from_json_value(&json!({ "kind": "externalInputs" })).expect("query")
            )
            .expect("answer"),
            json!([])
        );
        let hook = contract_query_without_program(
            from_json_value(&json!({ "kind": "findInbound", "name": "hook" }))
                .expect("query"),
        )
        .expect("answer");
        assert_eq!(hook["answer"]["status"], 404);
        assert_eq!(
            hook,
            ask(
                &RuntimeKernel::new(
                    RuntimeEnvironment::Server,
                    Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
                    KernelConfig::new(crate::support::SCHEDULER)
                ),
                json!({ "kind": "findInbound", "name": "hook" })
            )
        );
    }

    #[test]
    fn payload_and_address_asks_are_the_kernels() {
        let k = kernel();
        let caller = json!({ "orbital": "Cal", "trait": "Push" });
        assert_eq!(
            ask(
                &k,
                json!({ "kind": "findInputByAddress", "address": "ADD", "caller": caller })
            )["event"],
            "ADD"
        );
        assert!(ask(
            &k,
            json!({ "kind": "findInputByAddress", "address": "PUSH", "caller": caller })
        )
        .is_null());
        assert!(ask(
            &k,
            json!({ "kind": "findInputByAddress", "address": "*.ADD", "caller": caller })
        )
        .is_null());
        let fields = json!([{ "name": "title", "type": "string", "required": true }]);
        assert_eq!(
            ask(
                &k,
                json!({ "kind": "payloadSchemaToJsonSchema", "fields": fields })
            ),
            json!({ "type": "object", "additionalProperties": false, "properties": { "title": { "type": "string" } }, "required": ["title"] })
        );
        assert_eq!(
            ask(
                &k,
                json!({ "kind": "payloadIssues", "fields": fields, "value": {} })
            ),
            json!([{ "path": "title", "reason": "missing" }])
        );
        assert_eq!(
            ask(
                &k,
                json!({ "kind": "payloadIssues", "fields": fields, "value": { "title": "x" } })
            ),
            json!([])
        );
    }

    #[test]
    fn an_inbound_hook_resolves_to_its_route_and_an_unserved_name_to_the_404_answer() {
        let k = kernel();
        let found = ask(&k, json!({ "kind": "findInbound", "name": "hook" }));
        assert_eq!(found["route"]["event"], "PUSH");
        assert_eq!(
            ask(&k, json!({ "kind": "findInbound", "name": "other" }))["answer"]["status"],
            404
        );
        let only = ask(
            &k,
            json!({ "kind": "inboundOnly", "orbital": "Cal", "event": "PUSH" }),
        );
        assert_eq!(only["trait"], "Push");
        assert!(only["message"]
            .as_str()
            .unwrap()
            .contains("/api/hooks/<name>"));
        assert!(ask(
            &k,
            json!({ "kind": "inboundOnly", "orbital": "Cal", "event": "ADD" })
        )
        .is_null());
    }

    #[test]
    fn an_inbound_payload_and_answer_are_the_kernels() {
        let k = kernel();
        let route = ask(&k, json!({ "kind": "findInbound", "name": "hook" }))["route"].clone();
        let payload = ask(
            &k,
            json!({ "kind": "inboundBegin", "route": route, "headers": { "X-A": "1" }, "rawBody": "{\"a\":1}" }),
        )["payload"]
            .clone();
        assert_eq!(payload["headers"]["x-a"], "1");
        assert_eq!(payload["body"]["a"].as_f64(), Some(1.0));
        let answered = ask(
            &k,
            json!({ "kind": "inboundAnswer", "route": route, "emitted": [{ "event": "ANSWERED", "payload": { "status": 201, "body": "made" } }] }),
        );
        assert_eq!(
            (answered["status"].as_u64(), answered["body"].as_str()),
            (Some(201), Some("made"))
        );
        let unanswered = ask(
            &k,
            json!({ "kind": "inboundAnswer", "route": route, "emitted": [], "error": "boom" }),
        );
        assert_eq!(
            (unanswered["status"].as_u64(), unanswered["body"].as_str()),
            (Some(500), Some("{\"error\":\"boom\"}"))
        );
        let mut verifying = route.clone();
        verifying["verifies"] = json!({ "header": "x-t", "credential": "T" });
        for credential in [json!(null), json!("")] {
            let mut query = json!({ "kind": "inboundBegin", "route": verifying, "headers": {}, "rawBody": "{}" });
            if let Some(held) = credential.as_str() {
                query["credential"] = json!(held);
            }
            assert_eq!(ask(&k, query)["answer"]["status"], 401, "an unset or empty credential refuses before delivery");
        }
        assert_eq!(
            ask(&k, json!({ "kind": "dispatchFailed", "message": "m" }))["status"],
            500
        );
    }

    #[test]
    fn an_entity_is_owned_by_the_orbital_that_declares_it_inline() {
        let k = kernel();
        assert_eq!(
            ask(&k, json!({ "kind": "entityOwner", "entity": "Note" })),
            json!("Cal")
        );
        assert_eq!(
            ask(&k, json!({ "kind": "entityOwner", "entity": "Scratch" })),
            json!("Cal")
        );
        assert!(ask(&k, json!({ "kind": "entityOwner", "entity": "Ghost" })).is_null());
    }

    #[test]
    fn the_identity_entity_is_named_when_the_program_declares_one() {
        let k = kernel();
        assert!(
            ask(&k, json!({ "kind": "identityEntity" })).is_null(),
            "control: no [identity] entity declared"
        );
        let with_identity = RuntimeKernel::new(
            RuntimeEnvironment::Server,
            Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
            KernelConfig::new(crate::support::SCHEDULER),
        );
        let schema: OrbitalSchema = from_json_value(&json!({
            "name": "App", "typeContractVersion": 1,
            "orbitals": [{
                "name": "People",
                "entity": { "name": "Person", "collection": "people", "identity": true, "fields": [{ "name": "id", "type": "string" }] },
                "traits": [], "pages": []
            }]
        }))
        .unwrap();
        with_identity.register_schema(schema).unwrap();
        assert_eq!(
            ask(&with_identity, json!({ "kind": "identityEntity" })),
            json!("Person")
        );
    }

    #[test]
    fn rows_are_narrowed_by_the_declared_read_policy_for_the_viewer() {
        let k = kernel();
        let rows = json!([{ "id": "1", "owner": "u1" }, { "id": "2", "owner": "u2" }]);
        let typed: Vec<orbital_core_base::value::Value> = from_json_value(&rows).expect("rows");
        let read = |entity: &str, viewer: Option<&serde_json::Value>| k.read_rows_through(&*k.io, entity, &typed, viewer, None, None).expect("read");
        let u1 = json!({ "id": "u1" });
        assert_eq!(read("Note", Some(&u1)), json!([{ "id": "1", "owner": "u1" }]));
        let all = read("Scratch", Some(&u1));
        assert_eq!(
            all.as_array().unwrap().len(),
            2,
            "control: an entity with no @read keeps every row"
        );
        let null_viewer = read("Note", Some(&serde_json::Value::Null));
        let no_viewer = read("Note", None);
        assert_eq!(no_viewer, json!([]), "control: an anonymous read owns no row");
        assert_eq!(null_viewer, no_viewer);
    }

    #[test]
    fn read_rows_of_a_read_server_entity_is_refused_to_every_viewer() {
        let k = RuntimeKernel::new(
            RuntimeEnvironment::Server,
            Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
            KernelConfig::new(crate::support::SCHEDULER),
        );
        let entity = |name: &str, access: serde_json::Value| {
            let mut entity = json!({ "name": name, "persistence": "persistent", "collection": name, "fields": [{ "name": "id", "type": "string" }] });
            entity.as_object_mut().expect("an entity").extend(access.as_object().expect("directives").clone());
            json!({ "name": format!("{name}s"), "entity": entity, "traits": [], "pages": [] })
        };
        let schema: OrbitalSchema = from_json_value(&json!({
            "name": "App", "typeContractVersion": 1,
            "orbitals": [
                entity("Secret", json!({ "access_waivers": { "read_server": "looked up by the server" } })),
                entity("Open", json!({ "read_policy": true })),
            ]
        }))
        .unwrap();
        k.register_schema(schema).unwrap();
        let rows: [orbital_core_base::value::Value; 1] = [from_json_value(&json!({ "id": "n1" })).expect("a row")];
        for viewer in [None, Some(json!({ "id": "u1" }))] {
            let refused = k.read_rows_through(&*k.io, "Secret", &rows, viewer.as_ref(), None, None).unwrap_err();
            assert!(refused.contains("declares `@read server`"), "{refused}");
            assert_eq!(k.read_rows_through(&*k.io, "Open", &rows, viewer.as_ref(), None, None).unwrap(), json!([{ "id": "n1" }]), "control");
        }
    }
}
