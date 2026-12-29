//! Where an effect executes — the Rust statement of the registry's `runsOn`
//! (`@almadar/std` `OperatorMeta.runsOn`). It lives here because the executor,
//! the validator and the shells all need it and `orbital-core` is the crate they
//! share; `orbital-compiler/tests/it/runs_on_drift.rs` fails the build when this
//! table and `canonical-operators.json` disagree.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use crate::ir::effects::OirEffect;
use crate::value::{Value, ValueMap};

/// Execution site of an effect operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunsOn {
    /// A client host renders or navigates it; a server ships it back.
    Client,
    /// A client host delegates it to the server.
    Server,
    /// Runs wherever it is dispatched.
    Any,
}

impl RunsOn {
    /// The registry spelling (`"client"`, `"server"`, `"any"`).
    pub fn as_str(self) -> &'static str {
        match self {
            RunsOn::Client => "client",
            RunsOn::Server => "server",
            RunsOn::Any => "any",
        }
    }
}

/// Every effect operator whose site is not `any`, by registry name.
pub const EFFECT_SITES: &[(&str, RunsOn)] = &[
    ("access-check", RunsOn::Server),
    ("browser/camera-capture", RunsOn::Client),
    ("browser/clipboard-read", RunsOn::Client),
    ("browser/clipboard-write", RunsOn::Client),
    ("browser/embed", RunsOn::Client),
    ("browser/geolocation-current", RunsOn::Client),
    ("browser/open-file-picker", RunsOn::Client),
    ("browser/page-facts", RunsOn::Client),
    ("browser/prompt", RunsOn::Client),
    ("browser/push-subscribe", RunsOn::Client),
    ("browser/scan-code", RunsOn::Client),
    ("browser/tab-act", RunsOn::Client),
    ("browser/tab-apply", RunsOn::Client),
    ("browser/tab-apply-many", RunsOn::Client),
    ("browser/tab-capture", RunsOn::Client),
    ("browser/tab-close", RunsOn::Client),
    ("browser/tab-list", RunsOn::Client),
    ("browser/tab-navigate", RunsOn::Client),
    ("browser/tab-open", RunsOn::Client),
    ("browser/tab-query", RunsOn::Client),
    ("browser/tab-unwatch", RunsOn::Client),
    ("browser/tab-watch", RunsOn::Client),
    ("call-service", RunsOn::Server),
    ("cancel-call", RunsOn::Server),
    ("credential-connect", RunsOn::Server),
    ("credential-forget", RunsOn::Server),
    ("credential-list", RunsOn::Server),
    ("credential-mode", RunsOn::Server),
    ("credential-remove", RunsOn::Server),
    ("credential-rotate", RunsOn::Server),
    ("credential-set", RunsOn::Server),
    ("credential-status", RunsOn::Server),
    ("credential-test", RunsOn::Server),
    ("fetch", RunsOn::Server),
    ("identity/sign-in", RunsOn::Server),
    ("identity/sign-out", RunsOn::Server),
    ("navigate", RunsOn::Client),
    ("navigate-back", RunsOn::Client),
    ("os/watch-cron", RunsOn::Server),
    ("os/watch-env", RunsOn::Server),
    ("os/watch-files", RunsOn::Server),
    ("os/watch-port", RunsOn::Server),
    ("os/watch-process", RunsOn::Server),
    ("os/watch-signal", RunsOn::Server),
    ("persist", RunsOn::Server),
    ("random-bytes", RunsOn::Server),
    ("render-ui", RunsOn::Client),
];

/// The `client` effects a server kernel that runs them ships to the client to carry out (EXEC-DIST): exactly the
/// effects [`crate::client_effect::ClientEffect::from_effect`] gives a wire tuple. Every other `client` effect has no
/// one to run it on a server. Twin of the registry's `forwardedToClient`; `runs_on_drift.rs` fails the build when
/// they disagree.
pub const FORWARDED_TO_CLIENT: &[&str] = &["navigate", "navigate-back", "render-ui"];

/// Whether a server kernel ships `operator` to the client instead of running it.
pub fn forwarded_to_client(operator: &str) -> bool {
    FORWARDED_TO_CLIENT.contains(&operator)
}

/// Data effects whose site follows their target entity's residence: the index
/// of the argument naming the entity. Twin of the registry's
/// `entityArgPosition`; `runs_on_drift.rs` fails the build when they disagree.
pub const ENTITY_ARGS: &[(&str, usize)] = &[("fetch", 0), ("persist", 1)];

/// The program's browser-stored entities (`[persistent: x, browser]`), by name: the
/// one input every "where does this data effect run" question needs. A
/// `[runtime]` entity's frame lives in the client, but its rows stay in the
/// server's per-session store (Runtime Spec 9.2), so it is not listed here.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Residence {
    client: std::collections::HashSet<String>,
    /// Services whose only runtime is the browser: a call to one runs there.
    browser_services: std::collections::HashSet<String>,
    /// The program's own `operatorSites`: the placement of an operator the kernel's tables and the registry do not name.
    sites: Option<std::sync::Arc<std::collections::BTreeMap<String, RunsOn>>>,
}

impl Residence {
    /// No browser-stored entities: every data effect is server work.
    pub fn none() -> Self {
        Self::default()
    }

    /// The residence of a program's entities.
    pub fn of_entities<'a, E>(entities: impl IntoIterator<Item = &'a E>) -> Self
    where
        E: core::borrow::Borrow<crate::schema::types::EntityDefinition> + 'a,
    {
        Self {
            client: entities
                .into_iter()
                .map(core::borrow::Borrow::borrow)
                .filter(|e| e.browser)
                .map(|e| e.name.clone())
                .collect(),
            browser_services: Default::default(),
            sites: None,
        }
    }

    /// The residence of an IR module's entities and browser-only services.
    pub fn of_module(module: &crate::ir::types::OirModule) -> Self {
        Self {
            client: module
                .entities
                .iter()
                .filter(|e| e.browser)
                .map(|e| e.name.clone())
                .collect(),
            browser_services: module.browser_services.iter().cloned().collect(),
            sites: None,
        }
    }

    /// The same residence, placing operators by the program's `sites` table.
    pub fn with_operator_sites(mut self, sites: std::sync::Arc<std::collections::BTreeMap<String, RunsOn>>) -> Self {
        self.sites = Some(sites);
        self
    }

    /// The same residence, placing operators by the `operatorSites` a program's `_metadata` carries.
    pub fn with_metadata_operator_sites(
        self,
        sites: Option<&std::collections::BTreeMap<String, String>>,
    ) -> Result<Self, String> {
        match sites {
            Some(sites) => Ok(self.with_operator_sites(std::sync::Arc::new(parse_operator_sites(sites)?))),
            None => Ok(self),
        }
    }

    /// Where `operator` runs for this program: its own sites table, the kernel's tables, then the registry.
    pub fn site_of(&self, operator: &str) -> RunsOn {
        static NO_SITES: std::collections::BTreeMap<String, RunsOn> = std::collections::BTreeMap::new();
        runs_on_known(operator, self.sites.as_deref().unwrap_or(&NO_SITES)).unwrap_or(RunsOn::Any)
    }

    /// The same residence, with `services` declared browser-only.
    pub fn with_browser_services(mut self, services: impl IntoIterator<Item = String>) -> Self {
        self.browser_services.extend(services);
        self
    }

    /// Whether a call to `service` runs in the browser.
    pub fn is_browser_service(&self, service: &str) -> bool {
        self.browser_services.contains(service)
    }

    /// Whether `entity`'s rows live in the browser.
    pub fn is_client(&self, entity: &str) -> bool {
        self.client.contains(entity)
    }
}

/// Whether a service's declared runtimes (services registry `runtimes`)
/// include `runtime` (`node`, `browser`).
pub fn declares_runtime(runtimes: &[String], runtime: &str) -> bool {
    runtimes.iter().any(|r| r == runtime)
}

/// Whether a service's declared runtimes put its calls in the browser: it
/// declares the browser and no server runtime.
pub fn is_browser_only(runtimes: &[String]) -> bool {
    declares_runtime(runtimes, "browser") && !declares_runtime(runtimes, "node")
}

/// The compile error for a `call-service` its target cannot host.
pub const SERVICE_RUNTIME_UNSUPPORTED: &str = "ORB_SHELL_SERVICE_RUNTIME_UNSUPPORTED";

/// The argument position naming a data effect's entity, when it has one.
pub fn entity_arg(operator: &str) -> Option<usize> {
    ENTITY_ARGS
        .iter()
        .find(|(name, _)| *name == operator)
        .map(|(_, i)| *i)
}

/// Where one call runs: its registry site, except a data effect whose target
/// entity (a literal name, never a binding) lives in the client, a
/// `call-service` to a browser-only service runs there.
/// The one owner of placement: the lints read it through `effect_placements` (G-CROSS-755).
pub fn effect_site(
    operator: &str,
    args: &[crate::schema::sexpr::SExpression],
    residence: &Residence,
) -> RunsOn {
    let site = residence.site_of(operator);
    if site != RunsOn::Server {
        return site;
    }
    if is_trace_subscription_sexpr(operator, args)
        || is_mounted_reflection_sexpr(operator, args)
        || is_loaded_reflection_sexpr(operator, args)
        || is_owners_reflection_sexpr(operator, args)
        || is_local_guest_sexpr(operator, args)
        || operator == "cancel-call"
    {
        return RunsOn::Any;
    }
    if operator == "call-service" {
        return match args.first().and_then(|a| a.as_str()) {
            Some(service) if !service.starts_with('@') && residence.is_browser_service(service) => {
                RunsOn::Client
            }
            _ => RunsOn::Server,
        };
    }
    if operator == "persist" {
        if let Some(ops) = crate::persist_batch::batch_ops_arg(args) {
            return match crate::persist_batch::batch_placement(ops, residence) {
                crate::persist_batch::BatchPlacement::Client => RunsOn::Client,
                _ => RunsOn::Server,
            };
        }
    }
    match entity_arg(operator)
        .and_then(|i| args.get(i))
        .and_then(|a| a.as_str())
    {
        Some(entity) if !entity.starts_with('@') && residence.is_client(entity) => RunsOn::Client,
        _ => RunsOn::Server,
    }
}

/// Every call in `program` whose registry site is the server but which [`effect_site`] places elsewhere, keyed by the
/// call's structural key (`value/key` of the whole call), so a reader of the same program value looks a call up by its
/// own key: a call that is absent runs where its registry site says. One walk; a call's arguments are walked too.
pub fn effect_placements(
    program: &Value,
    residence: &Residence,
) -> Result<std::collections::BTreeMap<String, RunsOn>, String> {
    use crate::schema::sexpr::SExpression;
    let mut placed = std::collections::BTreeMap::new();
    let mut stack = vec![program];
    while let Some(node) = stack.pop() {
        match node {
            Value::Array(list) => {
                let items = list.as_boxed().unwrap_or(&[]);
                if let Some(Value::String(head)) = items.first() {
                    if residence.site_of(head.as_str()) == RunsOn::Server {
                        let args = items[1..]
                            .iter()
                            .map(|arg| SExpression::try_from(arg.clone()).map_err(|e| format!("{}: {e}", head.as_str())))
                            .collect::<Result<Vec<SExpression>, String>>()?;
                        let site = effect_site(head.as_str(), &args, residence);
                        if site != RunsOn::Server {
                            placed.insert(crate::value_key::structural_key(node)?, site);
                        }
                    }
                }
                stack.extend(items.iter());
            }
            Value::Object(map) => stack.extend(map.values()),
            _ => {}
        }
    }
    Ok(placed)
}

/// A `program/live` whose options name `kind: "trace"`: a trace subscription, which runs on the site of the traits it
/// observes (EXEC-DIST-14), so the kernel places it when it runs and its declared site is either. So is `cancel-call`'s:
/// a client kernel hands a key its host streams to the host and any other to the server.
pub fn is_trace_subscription_sexpr(operator: &str, args: &[crate::schema::sexpr::SExpression]) -> bool {
    use crate::schema::sexpr::SExpression;
    operator == "program/live"
        && matches!(args.first(), Some(SExpression::Object(options))
            if options.iter().any(|(k, v)| k.as_str() == "kind" && v.as_str() == Some("trace")))
}

/// [`is_trace_subscription_sexpr`] for an effect whose arguments are evaluated.
pub fn is_trace_subscription(operator: &str, args: &[crate::value::Value]) -> bool {
    operator == "program/live"
        && args.first().and_then(|o| o.get_path("kind")).as_deref().and_then(crate::value::Value::as_str) == Some("trace")
}

/// A `program/self` whose options name `mounted: true` and no `guest`: the kernel the step runs on answers it from its
/// session's page (EXEC-DIST-15), so its site is either. A guest's tree is the server's, where guests are opened.
pub fn is_mounted_reflection_sexpr(operator: &str, args: &[crate::schema::sexpr::SExpression]) -> bool {
    use crate::schema::sexpr::SExpression;
    operator == "program/self"
        && matches!(args.first(), Some(SExpression::Object(options))
            if options.iter().any(|(k, v)| k.as_str() == "mounted" && matches!(v, SExpression::Bool(true)))
                && !options.iter().any(|(k, _)| k.as_str() == "guest"))
}

/// A `program/self` naming `loaded: true` and no `guest`: the program the kernel the step runs on loaded, answered by
/// that kernel (a browser's client program in a browser), as `mounted` is.
pub fn is_loaded_reflection_sexpr(operator: &str, args: &[crate::schema::sexpr::SExpression]) -> bool {
    use crate::schema::sexpr::SExpression;
    operator == "program/self"
        && matches!(args.first(), Some(SExpression::Object(options))
            if options.iter().any(|(k, v)| k.as_str() == "loaded" && matches!(v, SExpression::Bool(true)))
                && !options.iter().any(|(k, _)| k.as_str() == "guest"))
}

/// A `program/inputs` asking only `owners: true`: the owners fact of the kernel the step runs on (EXEC-CONC-10), answered
/// by that kernel as `program/self { loaded }` is.
pub fn is_owners_reflection_sexpr(operator: &str, args: &[crate::schema::sexpr::SExpression]) -> bool {
    use crate::schema::sexpr::SExpression;
    operator == "program/inputs"
        && args.len() <= 2
        && matches!(args.first(), Some(SExpression::Object(options))
            if options.len() == 1 && options.iter().all(|(k, v)| k.as_str() == "owners" && matches!(v, SExpression::Bool(true))))
}

/// [`is_owners_reflection_sexpr`] for an effect whose arguments are evaluated.
pub fn is_owners_reflection(operator: &str, args: &[crate::value::Value]) -> bool {
    operator == "program/inputs"
        && matches!(args.first(), Some(crate::value::Value::Object(options))
            if options.len() == 1 && options.get("owners").and_then(crate::value::Value::as_bool) == Some(true))
}

/// [`is_loaded_reflection_sexpr`] for an effect whose arguments are evaluated.
pub fn is_loaded_reflection(operator: &str, args: &[crate::value::Value]) -> bool {
    operator == "program/self"
        && args.first().and_then(|o| o.get_path("loaded")).as_deref().and_then(crate::value::Value::as_bool) == Some(true)
        && args.first().and_then(|o| o.get_path("guest")).is_none()
}

/// A `program/self` whose evaluated options name `mounted: true`, a guest's included.
pub fn is_mounted_reflection(operator: &str, args: &[crate::value::Value]) -> bool {
    operator == "program/self"
        && args.first().and_then(|o| o.get_path("mounted")).as_deref().and_then(crate::value::Value::as_bool) == Some(true)
}

/// Where a guest operator carries its options record.
fn guest_options_index(operator: &str) -> Option<usize> {
    match operator {
        "program/open" | "program/close" => Some(1),
        "program/dispatch" => Some(2),
        "program/navigate" | "program/lazy" => Some(0),
        _ => None,
    }
}

/// A guest operator whose options name `local: true`: the guest lives in the kernel the step runs on, with no grants
/// and no host (EXEC-CONC-7, a mock guest in the viewer's browser), so its site is either.
pub fn is_local_guest_sexpr(operator: &str, args: &[crate::schema::sexpr::SExpression]) -> bool {
    use crate::schema::sexpr::SExpression;
    guest_options_index(operator).is_some_and(|at| {
        matches!(args.get(at), Some(SExpression::Object(options))
            if options.iter().any(|(k, v)| k.as_str() == "local" && matches!(v, SExpression::Bool(true))))
    })
}

/// [`is_local_guest_sexpr`] for an effect whose arguments are evaluated.
pub fn is_local_guest(operator: &str, args: &[crate::value::Value]) -> bool {
    guest_options_index(operator).is_some_and(|at| {
        args.get(at).and_then(|o| o.get_path("local")).as_deref().and_then(crate::value::Value::as_bool) == Some(true)
    })
}

/// [`is_mounted_reflection_sexpr`] for an effect whose arguments are evaluated: answered by the kernel the step runs on.
pub fn is_local_mounted_reflection(operator: &str, args: &[crate::value::Value]) -> bool {
    is_mounted_reflection(operator, args) && args.first().and_then(|o| o.get_path("guest")).is_none()
}

/// Where an IR effect runs: [`effect_site`] for the IR's typed data effects.
pub fn ir_effect_site(effect: &OirEffect, residence: &Residence) -> RunsOn {
    if let OirEffect::CallService { service, .. } = effect {
        return if residence.is_browser_service(service) {
            RunsOn::Client
        } else {
            RunsOn::Server
        };
    }
    let site = effect_runs_on(effect);
    if site != RunsOn::Server || entity_arg(effect_operator(effect)).is_none() {
        return site;
    }
    if let OirEffect::PersistBatch { entities, .. } = effect {
        let all_client = !entities.is_empty() && entities.iter().all(|e| residence.is_client(e));
        return if all_client {
            RunsOn::Client
        } else {
            RunsOn::Server
        };
    }
    let entity = match effect {
        OirEffect::Fetch(fetch) => Some(fetch.entity_type.as_str()),
        OirEffect::Persist { entity_type, .. } => Some(entity_type.as_str()),
        _ => None,
    };
    match entity {
        Some(name) if residence.is_client(name) => RunsOn::Client,
        _ => RunsOn::Server,
    }
}

/// Site of an effect operator by registry name; `Any` for every effect not in
/// [`EFFECT_SITES`] (and for a name that is not an effect at all).
pub fn runs_on(operator: &str) -> RunsOn {
    runs_on_known(operator, &std::collections::BTreeMap::new()).unwrap_or(RunsOn::Any)
}

impl RunsOn {
    /// The site a registry or program table spells `text`.
    pub fn parse(text: &str) -> Option<RunsOn> {
        match text {
            "client" => Some(RunsOn::Client),
            "server" => Some(RunsOn::Server),
            "any" => Some(RunsOn::Any),
            _ => None,
        }
    }
}

/// The site `operator`'s entry in a program's `operatorSites` spells; the one refusal text.
pub fn parse_operator_site(operator: &str, site: &str) -> Result<RunsOn, String> {
    RunsOn::parse(site).ok_or_else(|| format!("operatorSites: {operator}: `{site}` is not client, server or any"))
}

/// The sites a compiled program carries, parsed; refuses a site that is not `client`, `server` or `any`.
pub fn parse_operator_sites(
    sites: &std::collections::BTreeMap<String, String>,
) -> Result<std::collections::BTreeMap<String, RunsOn>, String> {
    sites.iter().map(|(operator, site)| Ok((operator.clone(), parse_operator_site(operator, site)?))).collect()
}

/// Whether `operator` is one of the program's own identity asks (the operator table's `std-auth` category): a guest
/// answers those itself and never hands them to the viewer watching it.
pub fn is_identity_ask(operator: &str) -> bool {
    crate::language_data::operator_data().is_ok()
        && crate::language::registry::get_operator(operator).is_some_and(|op| op.category == "std-auth")
}

/// The site of `operator`, or `None` when neither the kernel's own tables, the program's `sites`
/// (`_metadata.operatorSites`) nor an installed operator table can place it: a client kernel then refuses the effect
/// instead of guessing `Any`.
pub fn runs_on_known(operator: &str, sites: &std::collections::BTreeMap<String, RunsOn>) -> Option<RunsOn> {
    let registry = crate::language::registry::try_get_operator(operator).map(|op| op.runs_on.as_deref());
    known_site(operator, sites, registry)
}

/// `registry`: `None` when no installed operator table lists the operator, else its declared site; a listed operator
/// declaring none is pure.
fn known_site(
    operator: &str,
    installed: &std::collections::BTreeMap<String, RunsOn>,
    registry: Option<Option<&str>>,
) -> Option<RunsOn> {
    if let Some(op) = crate::os::OsOp::from_name(operator) {
        return Some(if op.is_kv() || op.runs_on_any_host() { RunsOn::Any } else { RunsOn::Server });
    }
    if let Some((_, site)) = EFFECT_SITES.iter().find(|(name, _)| *name == operator) {
        return Some(*site);
    }
    if let Some(site) = installed.get(operator) {
        return Some(*site);
    }
    registry.and_then(|declared| match declared {
        Some(site) => RunsOn::parse(site),
        None => Some(RunsOn::Any),
    })
}

/// The sites, from the installed operator table, of each effect operator in `operators` that the kernel's own
/// tables do not place: what a compiled client program carries so its kernel places every effect it runs.
pub fn operator_sites<'a>(operators: impl IntoIterator<Item = &'a str>) -> std::collections::BTreeMap<String, String> {
    operators
        .into_iter()
        .filter(|name| crate::os::OsOp::from_name(name).is_none() && !EFFECT_SITES.iter().any(|(site, _)| site == name))
        .filter_map(|name| {
            let op = crate::language::registry::try_get_operator(name)?;
            op.has_side_effects.then(|| (name.to_string(), op.runs_on.clone().unwrap_or_else(|| "any".to_string())))
        })
        .collect()
}

/// Whether `orbital` is the server's (EXEC-ENDPOINT-5): every page it has is a protocol endpoint and none of its traits
/// is declared `[client]`, so a client program leaves it out and a client session's view record never holds its
/// traits' frames.
pub fn serves_only_protocol_pages(orbital: &Value) -> bool {
    orbital
        .get("pages")
        .and_then(Value::as_boxed_list)
        .is_some_and(|pages| !pages.is_empty() && pages.iter().all(|page| page.get("protocol").is_some()))
        && !orbital
            .get("traits")
            .and_then(Value::as_boxed_list)
            .is_some_and(|traits| traits.iter().any(|t| trait_fact(t, "dispatch").and_then(Value::as_str) == Some("client")))
}

/// A trait's `key` in either wire form: flat, or a bound use's `binding` over its shared `body`.
fn trait_fact<'a>(trait_def: &'a Value, key: &str) -> Option<&'a Value> {
    match (trait_def.get("binding"), trait_def.get("body")) {
        (Some(binding), Some(body)) => binding.get(key).or_else(|| body.get(key)),
        _ => trait_def.get(key),
    }
}

/// [`serves_only_protocol_pages`] read from the typed orbital, for a kernel that holds the schema and builds no value
/// of it.
pub fn orbital_serves_only_protocol_pages(orbital: &crate::schema::Orbital) -> bool {
    use crate::schema::{DispatchMode, PageRef, TraitReference};
    orbital.pages.as_ref().is_some_and(|pages| {
        !pages.is_empty()
            && pages.iter().all(|page| match page {
                PageRef::Inline(page) => page.protocol.is_some(),
                PageRef::Object(page) => page.protocol.is_some(),
                PageRef::Reference(_) => false,
            })
    }) && !orbital.traits.iter().any(|t| match t {
        TraitReference::Inline(def) => def.dispatch == Some(DispatchMode::Client),
        TraitReference::Reference { binding, .. } => binding.dispatch == Some(DispatchMode::Client),
        TraitReference::Bound { body, binding } => binding.dispatch.or(body.dispatch) == Some(DispatchMode::Client),
    })
}

/// The name of the entity an orbital declares, whether it is written as a name or as a record.
fn orbital_entity_name(orbital: &Value) -> Option<&str> {
    match orbital.get("entity")? {
        Value::String(name) => Some(name.as_str()),
        entity => entity.get("name").and_then(Value::as_str),
    }
}

/// What kept route pages list as their traits: a reference's `refId` matches a trait's `id`; only a reference with no id
/// matches by `name` (or a bare string). A page's trait list is the `.lolo` declaration that the client runs them
/// (EXEC-ENDPOINT-5).
#[derive(Default)]
struct ListedTraits {
    ids: std::collections::BTreeSet<String>,
    names: std::collections::BTreeSet<String>,
}

fn listed_page_traits(orbitals: &[Value]) -> ListedTraits {
    let mut listed = ListedTraits::default();
    for orbital in orbitals.iter().filter(|orbital| !serves_only_protocol_pages(orbital)) {
        let pages = orbital.get("pages").and_then(Value::as_boxed_list).into_iter().flatten();
        for page in pages.filter(|page| page.get("protocol").is_none()) {
            for entry in page.get("traits").and_then(Value::as_boxed_list).into_iter().flatten() {
                if let Value::String(text) = entry {
                    listed.names.insert(text.to_string());
                } else if let Some(id) = entry.get("refId").and_then(Value::as_str) {
                    listed.ids.insert(id.to_string());
                } else if let Some(name) = entry.get("ref").or_else(|| entry.get("name")).and_then(Value::as_str) {
                    listed.names.insert(name.to_string());
                }
            }
        }
    }
    listed
}

fn orbital_name(orbital: &Value) -> &str {
    orbital.get("name").and_then(Value::as_str).unwrap_or_default()
}

fn is_listed_trait(owner: &str, trait_def: &Value, listed: &ListedTraits) -> bool {
    trait_fact(trait_def, "id").and_then(Value::as_str).is_some_and(|id| listed.ids.contains(id))
        || trait_fact(trait_def, "name")
            .and_then(Value::as_str)
            .is_some_and(|name| listed.names.contains(name) || listed.names.contains(&format!("{owner}.{name}")))
}

/// The entity names the traits a client runs link to: every trait of a route orbital, and the listed traits of one
/// that serves only protocol pages.
fn client_linked_entities(
    orbitals: &[Value],
    listed: &ListedTraits,
) -> Result<std::collections::HashSet<String>, serde_json::Error> {
    use crate::schema::trait_use::{bound_entity_links, declared_entity_links};
    use crate::schema::TraitReference;
    let mut linked = std::collections::HashSet::new();
    for orbital in orbitals {
        let Some(traits) = orbital.get("traits") else { continue };
        let server_only = serves_only_protocol_pages(orbital);
        let traits = traits
            .as_list()
            .ok_or_else(|| <serde_json::Error as serde::de::Error>::custom("traits: expected a list"))?;
        for value in traits.iter() {
            if server_only && !is_listed_trait(orbital_name(orbital), &value, listed) {
                continue;
            }
            match crate::value_deserialize::from_value::<TraitReference>(&value)? {
                TraitReference::Inline(def) => linked.extend(declared_entity_links(&def)),
                TraitReference::Reference { binding, .. } => linked.extend(binding.linked_entity),
                TraitReference::Bound { body, binding } => linked.extend(bound_entity_links(&body, &binding)),
            }
        }
    }
    Ok(linked)
}

/// Program keys no client reads.
const CLIENT_UNREAD_PROGRAM_KEYS: [&str; 2] = ["_metadata", "ledger"];

/// Per-trait keys no client reads (the kernel's schema types carry them; no client path reads them).
const CLIENT_UNREAD_TRAIT_KEYS: [&str; 2] = ["effectRow", "sourceEntityDefinition"];

/// The resolved program as a client-role kernel runs it (EXEC-ENDPOINT-5): route pages only — an orbital whose every
/// page is a protocol endpoint is the server's and is left out (its listens ride `_metadata.serverListens`, so a client
/// step whose emit one of them hears still posts its leg, EXEC-DIST-2, and its declared inputs ride `_metadata.serverInputs`, so an address
/// naming one still resolves), and protocol pages are dropped — without the
/// keys no client reads, carrying the `_metadata` a kernel without an operator table needs. Every client host (the browser,
/// the native desktop) runs this one projection; what it leaves unchanged stays shared with `program`.
pub fn client_program(mut program: Value) -> Result<Value, serde_json::Error> {
    let Some(root) = program.as_object_mut() else {
        return Ok(program);
    };
    for key in CLIENT_UNREAD_PROGRAM_KEYS {
        root.shift_remove(key);
    }
    let mut server_listens = Vec::new();
    let mut server_inputs = Vec::new();
    let server_origin = root.get("orbitals").and_then(declared_server_origin);
    let mut left_out: Vec<(Value, Option<Value>)> = Vec::new();
    if let Some(orbitals) = root.get_mut("orbitals").and_then(Value::as_boxed_list_mut) {
        let listed = listed_page_traits(orbitals);
        for orbital in orbitals.iter().filter(|orbital| serves_only_protocol_pages(orbital)) {
            let name = orbital.get("name").cloned().unwrap_or(Value::Null);
            let traits = orbital.get("traits").and_then(Value::as_boxed_list).into_iter().flatten().filter(|t| !is_listed_trait(orbital_name(orbital), t, &listed));
            for listen in traits.clone().filter_map(|t| t.get("listens").and_then(Value::as_boxed_list)).flatten() {
                server_listens.push(Value::object(ValueMap::from_iter([
                    ("orbital".into(), name.clone()),
                    ("listen".into(), listen.clone()),
                ])));
            }
            for trait_def in traits {
                let events = trait_def.get("stateMachine").and_then(|sm| sm.get("events")).and_then(Value::as_boxed_list);
                for event in events.into_iter().flatten().filter(|e| e.get("input").and_then(Value::as_bool) == Some(true)) {
                    server_inputs.push(Value::object(ValueMap::from_iter([
                        ("orbital".into(), name.clone()),
                        ("trait".into(), trait_def.get("name").cloned().unwrap_or(Value::Null)),
                        ("event".into(), event.get("key").cloned().unwrap_or(Value::Null)),
                    ])));
                }
            }
        }
        let hosts_listed = |orbital: &Value| {
            orbital.get("traits").and_then(Value::as_boxed_list).is_some_and(|traits| traits.iter().any(|t| is_listed_trait(orbital_name(orbital), t, &listed)))
        };
        let asks_links = orbitals
            .iter()
            .any(|o| serves_only_protocol_pages(o) && !hosts_listed(o) && orbital_entity_name(o).is_some());
        let linked = if asks_links { client_linked_entities(orbitals, &listed)? } else { std::collections::HashSet::new() };
        let keeps_entity: Vec<bool> = orbitals
            .iter()
            .map(|orbital| {
                serves_only_protocol_pages(orbital)
                    && (hosts_listed(orbital) || orbital_entity_name(orbital).is_some_and(|entity| linked.contains(entity)))
            })
            .collect();
        let mut kept_before: Option<Value> = None;
        for (orbital, keeps) in orbitals.iter().zip(&keeps_entity) {
            let name = orbital.get("name").cloned().unwrap_or(Value::Null);
            if !serves_only_protocol_pages(orbital) || *keeps {
                kept_before = Some(name);
            } else {
                left_out.push((name, kept_before.clone()));
            }
        }
        let mut at = 0;
        orbitals.retain(|orbital| {
            at += 1;
            !serves_only_protocol_pages(orbital) || keeps_entity[at - 1]
        });
        for orbital in orbitals {
            if serves_only_protocol_pages(orbital) {
                let owner = orbital_name(orbital).to_string();
                if let Some(fields) = orbital.as_object_mut() {
                    fields.shift_remove("pages");
                    let kept: Vec<Value> = fields
                        .get("traits")
                        .and_then(Value::as_boxed_list)
                        .into_iter()
                        .flatten()
                        .filter(|t| is_listed_trait(&owner, t, &listed))
                        .cloned()
                        .map(|mut trait_def| {
                            if let Some(trait_def) = trait_def.as_object_mut() {
                                for key in CLIENT_UNREAD_TRAIT_KEYS {
                                    trait_def.shift_remove(key);
                                }
                            }
                            trait_def
                        })
                        .collect();
                    fields.insert("traits".into(), Value::array(kept));
                }
                continue;
            }
            if orbital.get("pages").and_then(Value::as_boxed_list).is_some_and(|pages| pages.iter().any(|page| page.get("protocol").is_some())) {
                if let Some(pages) = orbital.get_mut("pages").and_then(Value::as_boxed_list_mut) {
                    pages.retain(|page| page.get("protocol").is_none());
                }
            }
            let reads_unread = |t: &Value| CLIENT_UNREAD_TRAIT_KEYS.iter().any(|key| t.get(key).is_some());
            if orbital.get("traits").and_then(Value::as_boxed_list).is_some_and(|traits| traits.iter().any(reads_unread)) {
                let traits = orbital.get_mut("traits").and_then(Value::as_boxed_list_mut);
                for trait_def in traits.into_iter().flatten().filter(|t| reads_unread(t)) {
                    if let Some(trait_def) = trait_def.as_object_mut() {
                        for key in CLIENT_UNREAD_TRAIT_KEYS {
                            trait_def.shift_remove(key);
                        }
                    }
                }
            }
        }
    }
    lazy_pages_follow_kept_orbitals(root, &left_out);
    let mut metadata = client_program_metadata(root.get("orbitals").unwrap_or(&Value::Null))?;
    if !server_listens.is_empty() {
        metadata.insert("serverListens".into(), Value::array(server_listens));
    }
    if !server_inputs.is_empty() {
        metadata.insert("serverInputs".into(), Value::array(server_inputs));
    }
    if let Some(origin) = server_origin {
        metadata.insert("serverOrigin".into(), Value::String(origin.into()));
    }
    metadata.insert("projection".into(), Value::String("client".into()));
    if !metadata.is_empty() {
        root.insert("_metadata".into(), Value::object(metadata));
    }
    Ok(program)
}

/// A lazy page placed after an orbital in `left_out` follows the nearest earlier orbital the program keeps, or is first.
fn lazy_pages_follow_kept_orbitals(root: &mut ValueMap, left_out: &[(Value, Option<Value>)]) {
    let kept_for = |page: &Value| left_out.iter().find(|(name, _)| page.get("after") == Some(name)).map(|(_, kept)| kept);
    if !root.get("lazyPages").and_then(Value::as_boxed_list).is_some_and(|pages| pages.iter().any(|page| kept_for(page).is_some())) {
        return;
    }
    for page in root.get_mut("lazyPages").and_then(Value::as_boxed_list_mut).into_iter().flatten() {
        let Some(kept) = kept_for(page) else { continue };
        let Some(fields) = page.as_object_mut() else { continue };
        match kept {
            Some(name) => fields.insert("after".into(), name.clone()),
            None => fields.shift_remove("after"),
        };
    }
}

/// The address a browser reaches the program's server at (EXEC-ENDPOINT-5): the `origin` its `page http { …, origin }`
/// declares, when the program declares exactly one. A server that names none is reached on the page's own origin.
pub fn declared_server_origin(orbitals: &Value) -> Option<String> {
    let mut origins = std::collections::BTreeSet::new();
    for page in orbitals.as_boxed_list().into_iter().flatten().filter_map(|o| o.get("pages").and_then(Value::as_boxed_list)).flatten() {
        if page.get("protocol").and_then(Value::as_str) == Some("http") {
            if let Some(origin) = page.get("address").and_then(|a| a.get("origin")).and_then(Value::as_str).filter(|o| !o.is_empty()) {
                origins.insert(origin.trim_end_matches('/').to_string());
            }
        }
    }
    (origins.len() == 1).then(|| origins.into_iter().next()).flatten()
}

/// The environment variable whose value, when the web client is compiled, is that address: the `originFromEnv` a
/// `page http { … }` declares, when the program declares exactly one (a URL that differs per deployment target).
pub fn declared_server_origin_env(orbitals: &Value) -> Option<String> {
    let mut names = std::collections::BTreeSet::new();
    for page in orbitals.as_boxed_list().into_iter().flatten().filter_map(|o| o.get("pages").and_then(Value::as_boxed_list)).flatten() {
        if page.get("protocol").and_then(Value::as_str) == Some("http") {
            if let Some(name) = page.get("address").and_then(|a| a.get("originFromEnv")).and_then(Value::as_str).filter(|n| !n.is_empty()) {
                names.insert(name.to_string());
            }
        }
    }
    (names.len() == 1).then(|| names.into_iter().next()).flatten()
}

/// The `_metadata` a compiled client program carries for a browser kernel, which has no installed core: the sites of
/// the effects its `orbitals` call, the dispatch facts and the endpoint protocol table.
pub fn client_program_metadata(orbitals: &Value) -> Result<ValueMap, serde_json::Error> {
    use serde::ser::Error;
    fn to_value<T: serde::Serialize>(fact: &T) -> Result<Value, serde_json::Error> {
        crate::value_serialize::to_value(fact).map_err(serde_json::Error::custom)
    }
    let mut heads = std::collections::BTreeSet::new();
    collect_call_heads(orbitals, &mut heads);
    let sites = operator_sites(heads.iter().copied());
    let mut metadata = ValueMap::default();
    if !sites.is_empty() {
        metadata.insert("operatorSites".into(), to_value(&sites)?);
    }
    if let Some(facts) = crate::language::registry::table_dispatch_facts() {
        metadata.insert("dispatchFacts".into(), to_value(&facts)?);
    }
    let rows = crate::protocols::table().map_err(serde_json::Error::custom)?;
    metadata.insert("protocols".into(), to_value(&rows)?);
    Ok(metadata)
}

/// Every string at the head of an array under `value`: the operator of each call the program spells.
pub(crate) fn collect_call_heads<'a>(value: &'a Value, heads: &mut std::collections::BTreeSet<&'a str>) {
    match value {
        Value::Array(list) => {
            let items = list.as_boxed().unwrap_or(&[]);
            if let Some(Value::String(head)) = items.first() {
                heads.insert(head.as_str());
            }
            items.iter().for_each(|item| collect_call_heads(item, heads));
        }
        Value::Object(map) => map.values().for_each(|item| collect_call_heads(item, heads)),
        _ => {}
    }
}

/// Registry name of an IR effect (its `kind()` except where the IR spells it differently).
pub fn effect_operator(effect: &OirEffect) -> &'static str {
    match effect.kind() {
        "set-dynamic" => "set",
        kind => kind,
    }
}

/// Site of an IR effect.
pub fn effect_runs_on(effect: &OirEffect) -> RunsOn {
    runs_on(effect_operator(effect))
}

/// True when `expr`'s tree calls an effect whose site is `server`, at any
/// depth — the one predicate the dispatch rule (`runtime::dispatch_mode`) and
/// the validator's local-trait contract share.
///
/// Fold-aware: an `if`/`when` branch whose condition is statically false
/// (`SExpression::is_statically_false` — e.g. `@config.selfFetch` inlined to
/// `false`) can never run, so its effects are not server work.
pub fn sexpr_runs_server_effect(
    expr: &crate::schema::sexpr::SExpression,
    residence: &Residence,
) -> bool {
    use crate::schema::sexpr::SExpression;
    let recur = |e: &SExpression| sexpr_runs_server_effect(e, residence);
    match expr {
        SExpression::Array(arr) => {
            let head = arr.first().and_then(|e| e.as_str());
            if matches!(head, Some("if") | Some("when")) && arr.len() >= 3 {
                let then_live = !arr[1].is_statically_false();
                return (then_live && recur(&arr[2]))
                    || (head == Some("if") && arr.get(3).is_some_and(recur))
                    || (head == Some("when") && then_live && arr[3..].iter().any(recur));
            }
            // Binding positions name values: a `let` pair's name and a
            // `fn`/`lambda` param list are never calls.
            if head == Some("let") && arr.len() >= 2 {
                let bound_live = match &arr[1] {
                    SExpression::Array(pairs) => pairs.iter().any(|pair| match pair {
                        SExpression::Array(p) => p.iter().skip(1).any(recur),
                        other => recur(other),
                    }),
                    other => recur(other),
                };
                return bound_live || arr[2..].iter().any(recur);
            }
            if matches!(head, Some("fn")) && arr.len() >= 3 {
                return arr[2..].iter().any(recur);
            }
            matches!(head, Some(op) if effect_site(op, &arr[1..], residence) == RunsOn::Server)
                || arr.iter().any(recur)
        }
        SExpression::Object(obj) => obj.values().any(recur),
        _ => false,
    }
}

/// What one dispatch's delegated effects reach: browser-stored rows, server work. A client-role kernel refuses a
/// dispatch with both (EXEC-DIST-6 "mixed"); the validator reads the same classification.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct LegTouch {
    pub browser_rows: bool,
    pub server_work: bool,
}

impl LegTouch {
    pub const NONE: LegTouch = LegTouch { browser_rows: false, server_work: false };

    /// Both kinds in one dispatch.
    pub fn is_mixed(self) -> bool {
        self.browser_rows && self.server_work
    }

    /// The touch of running `self` then `other`.
    pub fn then(self, other: LegTouch) -> LegTouch {
        LegTouch {
            browser_rows: self.browser_rows || other.browser_rows,
            server_work: self.server_work || other.server_work,
        }
    }

    /// The touch of one delegated effect: a data effect on a browser-stored entity reaches browser rows, a batch
    /// naming browser and server entities reaches both, anything else is server work.
    pub fn of_effect(effect: &crate::effect_types::Effect, residence: &Residence) -> LegTouch {
        use crate::effect_types::Effect;
        use crate::persist_batch::BatchPlacement;
        let (browser_rows, server_work) = match effect {
            Effect::Persist { entity_type, .. } | Effect::Fetch { entity_type, .. } => {
                let client = residence.is_client(entity_type);
                (client, !client)
            }
            Effect::PersistBatch { ops, .. } => {
                let placement = match crate::schema::sexpr::SExpression::try_from(ops.clone()) {
                    Ok(ops) => crate::persist_batch::batch_placement(&ops, residence),
                    Err(_) => BatchPlacement::Undetermined,
                };
                match placement {
                    BatchPlacement::Client => (true, false),
                    BatchPlacement::Mixed => (true, true),
                    BatchPlacement::Server | BatchPlacement::Undetermined => (false, true),
                }
            }
            _ => (false, true),
        };
        LegTouch { browser_rows, server_work }
    }
}

fn then_each(
    first: &std::collections::BTreeSet<LegTouch>,
    second: &std::collections::BTreeSet<LegTouch>,
) -> std::collections::BTreeSet<LegTouch> {
    first.iter().flat_map(|a| second.iter().map(move |b| a.then(*b))).collect()
}

/// Every touch one run of `expr` can have: a delegated (server-site) call contributes [`LegTouch::of_effect`], the
/// branches of an `if`/`when` are alternatives, a statically false branch never runs.
pub fn expr_leg_touches(
    expr: &crate::schema::sexpr::SExpression,
    residence: &Residence,
) -> Result<std::collections::BTreeSet<LegTouch>, crate::language_data::LanguageDataError> {
    use crate::schema::sexpr::SExpression;
    use std::collections::BTreeSet;
    let none = || BTreeSet::from([LegTouch::NONE]);
    let sequence = |items: &[SExpression]| -> Result<BTreeSet<LegTouch>, crate::language_data::LanguageDataError> {
        items
            .iter()
            .try_fold(none(), |acc, item| Ok(then_each(&acc, &expr_leg_touches(item, residence)?)))
    };
    match expr {
        SExpression::Array(arr) => {
            let head = arr.first().and_then(|e| e.as_str());
            if matches!(head, Some("if") | Some("when")) && arr.len() >= 3 {
                let cond = expr_leg_touches(&arr[1], residence)?;
                let then_live = !arr[1].is_statically_false();
                let mut arms = BTreeSet::new();
                if then_live {
                    arms.extend(sequence(&arr[2..if head == Some("if") { 3 } else { arr.len() }])?);
                }
                if head == Some("if") {
                    arms.extend(match arr.get(3) {
                        Some(e) => expr_leg_touches(e, residence)?,
                        None => none(),
                    });
                } else {
                    arms.insert(LegTouch::NONE);
                }
                return Ok(then_each(&cond, &arms));
            }
            let own = match head {
                Some(op) if residence.site_of(op) == RunsOn::Server => match crate::effect_types::parse_effect(expr)? {
                    Some(e) => LegTouch::of_effect(&e, residence),
                    None => LegTouch { browser_rows: false, server_work: true },
                },
                _ => LegTouch::NONE,
            };
            Ok(then_each(&BTreeSet::from([own]), &sequence(arr.get(1..).unwrap_or_default())?))
        }
        SExpression::Object(obj) => obj
            .values()
            .try_fold(none(), |acc, v| Ok(then_each(&acc, &expr_leg_touches(v, residence)?))),
        _ => Ok(none()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json_value::from_json_value;

    #[test]
    fn an_operator_site_outside_the_three_is_refused_naming_it() {
        assert_eq!(parse_operator_site("x/y", "server"), Ok(RunsOn::Server));
        let err = parse_operator_site("x/y", "cloud").unwrap_err();
        assert!(err.contains("operatorSites: x/y: `cloud` is not client, server or any"), "{err}");
    }

    #[test]
    fn camera_host_asks_run_on_the_client_and_are_never_forwarded() {
        for op in ["browser/camera-capture", "browser/scan-code"] {
            assert!(EFFECT_SITES.contains(&(op, RunsOn::Client)), "{op}");
            assert!(!forwarded_to_client(op), "{op}: the client runs its own camera asks");
        }
        assert!(!EFFECT_SITES.contains(&("browser/camera-capture", RunsOn::Server)), "control");
        assert!(!forwarded_to_client("browser/geolocation-current"), "control: another client ask is not forwarded either");
    }

    #[test]
    fn an_empty_or_one_element_array_expression_touches_nothing() {
        use crate::schema::sexpr::SExpression;
        let none = std::collections::BTreeSet::from([LegTouch::NONE]);
        let residence = Residence::none();
        let empty = SExpression::Array(Vec::new().into());
        let single = SExpression::Array(vec![SExpression::String("math/abs".into())].into());
        assert_eq!(expr_leg_touches(&empty, &residence).expect("table"), none);
        assert_eq!(expr_leg_touches(&single, &residence).expect("table"), none);
    }

    #[test]
    fn a_server_call_the_kernel_places_elsewhere_is_listed_by_its_structural_key() {
        let local = serde_json::json!(["fetch", "LocalNote", {}]);
        let mounted = serde_json::json!(["program/self", { "mounted": true }]);
        let program = v(serde_json::json!({ "orbitals": [{ "traits": [{ "stateMachine": { "transitions": [
            { "event": "A", "effects": [local.clone(), ["when", true, mounted.clone()]] }] } }] }] }));
        let entities: [crate::schema::types::EntityDefinition; 1] = [from_json_value(&serde_json::json!({ "name": "LocalNote", "persistence": "persistent", "browser": true, "fields": [] })).expect("an entity")];
        let placed = effect_placements(&program, &Residence::of_entities(entities.iter())).expect("placements");
        let key = |json: &serde_json::Value| crate::value_key::structural_key(&v(json.clone())).expect("a key");
        assert_eq!(placed.get(&key(&local)), Some(&RunsOn::Client), "{placed:?}");
        assert_eq!(placed.get(&key(&mounted)), Some(&RunsOn::Any), "a call nested in a when body is found: {placed:?}");
        assert_eq!(placed.len(), 2, "{placed:?}");
    }

    #[test]
    fn control_a_call_that_stays_on_the_server_or_runs_anywhere_by_registry_is_not_listed() {
        let program = v(serde_json::json!({ "orbitals": [{ "traits": [{ "stateMachine": { "transitions": [
            { "event": "A", "effects": [["fetch", "Note", {}], ["program/self", { "mounted": true, "guest": "g" }], ["set", "@entity.n", 1], ["fetch", "@config.entity", {}]] }] } }] }] }));
        let entities: [crate::schema::types::EntityDefinition; 1] = [from_json_value(&serde_json::json!({ "name": "Note", "persistence": "persistent", "browser": false, "fields": [] })).expect("an entity")];
        let placed = effect_placements(&program, &Residence::of_entities(entities.iter())).expect("placements");
        assert!(placed.is_empty(), "{placed:?}");
    }

    fn v(json: serde_json::Value) -> Value {
        from_json_value(&json).expect("a core value")
    }

    #[test]
    fn the_typed_orbital_answers_what_its_value_answers() {
        use serde_json::json;
        let orbital = |pages: Option<serde_json::Value>| {
            let mut o = json!({ "name": "O", "entity": { "name": "E", "fields": [] }, "traits": [] });
            if let Some(pages) = pages {
                o["pages"] = pages;
            }
            o
        };
        let with_trait = |mut o: serde_json::Value, dispatch: Option<&str>| {
            let mut t = json!({ "name": "Store", "linkedEntity": "E", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [], "transitions": [] } });
            if let Some(dispatch) = dispatch {
                t["dispatch"] = json!(dispatch);
            }
            o["traits"] = json!([t]);
            o
        };
        let cases = [
            (orbital(Some(json!([{ "name": "Api", "protocol": "http", "path": "/api" }, { "name": "Boot", "protocol": "boot", "path": "boot" }]))), true),
            (orbital(Some(json!([{ "name": "Api", "protocol": "http", "path": "/api" }, { "name": "Home", "path": "/" }]))), false),
            (orbital(Some(json!([{ "ref": "Up.pages.Api", "protocol": "http" }]))), true),
            (orbital(Some(json!([{ "ref": "Up.pages.Home" }]))), false),
            (orbital(Some(json!(["Up.pages.Api"]))), false),
            (orbital(Some(json!([]))), false),
            (orbital(None), false),
            (with_trait(orbital(Some(json!([{ "name": "Boot", "protocol": "boot", "path": "boot" }]))), Some("client")), false),
            (with_trait(orbital(Some(json!([{ "name": "Boot", "protocol": "boot", "path": "boot" }]))), None), true),
        ];
        for (json, expected) in cases {
            let typed: crate::schema::Orbital = from_json_value(&json).expect("an orbital");
            assert_eq!(orbital_serves_only_protocol_pages(&typed), expected, "{json}");
            let value = crate::value_serialize::to_value(&typed).expect("a value");
            assert_eq!(serves_only_protocol_pages(&value), expected, "the value of the same orbital agrees: {json}");
        }
    }

    #[test]
    fn an_orbital_whose_every_page_is_a_protocol_endpoint_is_the_servers() {
        use serde_json::json;
        assert!(serves_only_protocol_pages(&v(json!({ "pages": [{ "name": "Api", "protocol": "http" }, { "name": "Boot", "protocol": "boot" }] }))));
        assert!(!serves_only_protocol_pages(&v(json!({ "pages": [{ "name": "Api", "protocol": "http" }, { "name": "Home", "path": "/" }] }))), "control: one route page keeps it the client's");
        assert!(!serves_only_protocol_pages(&v(json!({ "pages": [] }))), "control: no pages is not an endpoint orbital");
        assert!(!serves_only_protocol_pages(&v(json!({ "name": "Rows" }))), "control: an orbital with no pages field is not one either");
    }

    #[test]
    fn a_client_program_carries_the_sites_of_its_effects_and_the_language_tables_a_browser_kernel_lacks() {
        let program = serde_json::json!([{ "traits": [{ "stateMachine": { "transitions": [
            { "effects": [["behavior/resolve", "@payload.value", {}], ["math/abs", 1]] }
        ] } }] }]);
        let metadata = client_program_metadata(&v(program)).expect("metadata");
        assert_eq!(metadata.get("operatorSites"), Some(&v(serde_json::json!({ "behavior/resolve": "server" }))));
        assert!(metadata.contains_key("dispatchFacts"));
        assert!(metadata.get("protocols").and_then(Value::as_boxed_list).is_some_and(|rows| !rows.is_empty()));
    }

    #[test]
    fn a_client_program_carries_the_listens_of_the_orbitals_it_leaves_out() {
        use serde_json::json;
        let listen = json!({ "event": "SUBMIT", "triggers": "START", "source": { "kind": "trait", "trait": "Page", "orbital": "Ui" } });
        let program = json!({ "name": "App", "orbitals": [
            { "name": "Ui", "pages": [{ "name": "Home", "path": "/" }], "traits": [{ "name": "Page", "listens": [{ "event": "DONE" }] }] },
            { "name": "Jobs", "pages": [{ "name": "Boot", "protocol": "boot" }], "traits": [{ "name": "Runner", "listens": [listen.clone()] }] }
        ] });
        let client = client_program(v(program)).expect("a client program");
        assert_eq!(client.get("orbitals").and_then(Value::as_boxed_list).map(<[Value]>::len), Some(1));
        assert_eq!(client.get("_metadata").and_then(|m| m.get("serverListens")), Some(&v(json!([{ "orbital": "Jobs", "listen": listen }]))));
    }

    #[test]
    fn a_client_program_keeps_the_entity_of_a_boot_only_orbital_that_a_kept_trait_reads() {
        use serde_json::json;
        let program = json!({ "name": "App", "orbitals": [
            { "name": "Ui", "pages": [{ "name": "Home", "path": "/" }], "traits": [{ "name": "Page", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "effects": [["fetch", "LeaveBusyDay"]] }] } }] },
            { "name": "Leave", "entity": { "name": "LeaveBusyDay", "fields": [] }, "pages": [{ "name": "Boot", "protocol": "boot" }], "traits": [{ "name": "Loader" }] }
        ] });
        let client = client_program(v(program)).expect("a client program");
        let orbitals = client.get("orbitals").and_then(Value::as_boxed_list).expect("orbitals");
        assert_eq!(orbitals.len(), 2);
        assert_eq!(client.get("_metadata").and_then(|m| m.get("projection")).and_then(Value::as_str), Some("client"));
        assert_eq!(orbitals[1].get("entity").and_then(|e| e.get("name")).and_then(Value::as_str), Some("LeaveBusyDay"));
        assert!(orbitals[1].get("pages").is_none());
        assert_eq!(orbitals[1].get("traits").and_then(Value::as_boxed_list).map(<[Value]>::len), Some(0), "the schema requires traits, so the kept orbital carries none rather than no key");
        let _: crate::schema::Orbital = from_json_value(&serde_json::to_value(&orbitals[1]).expect("json")).expect("the kept orbital reads back as a schema orbital");
    }

    fn boot_only_entity_beside(page_trait: serde_json::Value) -> usize {
        let program = serde_json::json!({ "name": "App", "orbitals": [
            { "name": "Ui", "pages": [{ "name": "Home", "path": "/" }], "traits": [page_trait] },
            { "name": "Leave", "entity": { "name": "LeaveBusyDay", "fields": [] }, "pages": [{ "name": "Boot", "protocol": "boot" }], "traits": [] }
        ] });
        let client = client_program(v(program)).expect("a client program");
        client.get("orbitals").and_then(Value::as_boxed_list).expect("orbitals").len()
    }

    fn bound_use(body: serde_json::Value, binding: serde_json::Value) -> serde_json::Value {
        let mut full = serde_json::json!({ "name": "Body", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [], "transitions": [] } });
        for (key, value) in body.as_object().expect("body keys") {
            full[key.as_str()] = value.clone();
        }
        serde_json::json!({ "body": full, "binding": binding })
    }

    fn kept_traits_beside(page_entry: serde_json::Value, served: serde_json::Value) -> usize {
        let program = serde_json::json!({ "name": "App", "orbitals": [
            { "name": "Ui", "pages": [{ "name": "Home", "path": "/", "traits": [page_entry] }], "traits": [] },
            { "name": "Creds", "pages": [{ "name": "Boot", "protocol": "boot" }], "traits": [served] }
        ] });
        let client = client_program(v(program)).expect("a client program");
        let orbitals = client.get("orbitals").and_then(Value::as_boxed_list).expect("orbitals");
        orbitals.iter().skip(1).filter_map(|o| o.get("traits").and_then(Value::as_boxed_list)).map(<[Value]>::len).sum()
    }

    #[test]
    fn a_bound_trait_a_page_lists_is_kept_by_the_name_and_id_its_use_states() {
        use serde_json::json;
        let renamed = bound_use(json!({ "id": "atom" }), json!({ "name": "Policy", "id": "t-use" }));
        assert_eq!(kept_traits_beside(json!({ "ref": "Policy" }), renamed.clone()), 1);
        assert_eq!(kept_traits_beside(json!({ "refId": "t-use" }), renamed.clone()), 1);
        assert_eq!(kept_traits_beside(json!({ "ref": "Body" }), renamed.clone()), 0, "control: the use renamed it");
        assert_eq!(kept_traits_beside(json!({ "refId": "atom" }), renamed), 0, "control: the use has its own id");
        assert_eq!(kept_traits_beside(json!({ "ref": "Body" }), bound_use(json!({}), json!({}))), 1, "a use that renames nothing keeps the body's name");
    }

    #[test]
    fn a_bound_traits_dispatch_answers_as_its_typed_orbital_does() {
        use serde_json::json;
        let cases = [
            (json!({}), json!({ "dispatch": "client" }), false),
            (json!({ "dispatch": "client" }), json!({}), false),
            (json!({ "dispatch": "client" }), json!({ "dispatch": "server" }), true),
            (json!({}), json!({}), true),
        ];
        for (body, binding, expected) in cases {
            let json = json!({ "name": "O", "entity": { "name": "E", "fields": [] }, "pages": [{ "name": "Boot", "protocol": "boot", "path": "boot" }], "traits": [bound_use(body, binding)] });
            let typed: crate::schema::Orbital = from_json_value(&json).expect("an orbital");
            assert_eq!(orbital_serves_only_protocol_pages(&typed), expected, "{json}");
            let value = crate::value_serialize::to_value(&typed).expect("a value");
            assert_eq!(serves_only_protocol_pages(&value), expected, "the value of the same orbital agrees: {json}");
        }
    }

    #[test]
    fn a_label_spelling_an_entity_name_does_not_keep_its_orbital() {
        let page = serde_json::json!({ "name": "Page", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
            { "from": "idle", "to": "idle", "event": "GO", "effects": [["render-ui", "main", { "type": "typography", "content": "LeaveBusyDay" }]] }
        ] } });
        assert_eq!(boot_only_entity_beside(page), 1);
    }

    #[test]
    fn a_bound_trait_links_to_the_entity_its_binding_names_not_the_one_its_body_does() {
        let bound = |from: &str, to: &str| {
            serde_json::json!({
                "body": { "name": "Page", "linkedEntity": from, "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "GO", "effects": [["fetch", from]] }
                ] } },
                "binding": { "linkedEntity": to }
            })
        };
        assert_eq!(boot_only_entity_beside(bound("Row", "LeaveBusyDay")), 2);
        assert_eq!(boot_only_entity_beside(bound("LeaveBusyDay", "Row")), 1);
    }

    #[test]
    fn a_trait_linked_to_a_boot_only_orbitals_entity_keeps_it() {
        let page = serde_json::json!({ "name": "Page", "linkedEntity": "LeaveBusyDay", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } });
        assert_eq!(boot_only_entity_beside(page), 2);
    }

    #[test]
    fn a_lazy_page_after_an_orbital_the_client_program_leaves_out_follows_the_nearest_earlier_kept_one() {
        use serde_json::json;
        let served = |name: &str| json!({ "name": name, "pages": [{ "name": "Boot", "protocol": "boot" }], "traits": [{ "name": format!("{name}Runner") }] });
        let program = json!({ "name": "App", "orbitals": [
            served("First"),
            { "name": "Ui", "pages": [{ "name": "Home", "path": "/" }], "traits": [{ "name": "Page" }] },
            served("Numbering"),
            served("Export")
        ], "lazyPages": [
            { "orbital": "Early", "after": "First" },
            { "orbital": "Kept", "after": "Ui" },
            { "orbital": "Departments", "after": "Numbering" },
            { "orbital": "Projects", "after": "Export" },
            { "orbital": "Leading" }
        ] });
        let client = client_program(v(program)).expect("the client program");
        let after: Vec<Option<&str>> = client
            .get("lazyPages")
            .and_then(Value::as_boxed_list)
            .expect("lazy pages")
            .iter()
            .map(|page| page.get("after").and_then(Value::as_str))
            .collect();
        assert_eq!(after, [None, Some("Ui"), Some("Ui"), Some("Ui"), None]);
    }

    #[test]
    fn control_a_boot_only_orbital_a_kept_trait_only_listens_to_is_still_left_out() {
        use serde_json::json;
        let program = json!({ "name": "App", "orbitals": [
            { "name": "Ui", "pages": [{ "name": "Home", "path": "/" }], "traits": [{ "name": "Page", "listens": [{ "event": "TICK", "source": { "kind": "orbital", "orbital": "Window", "trait": "Window" } }], "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }] },
            { "name": "Window", "entity": { "name": "Window", "fields": [] }, "pages": [{ "name": "Boot", "protocol": "boot" }], "traits": [{ "name": "Window" }] }
        ] });
        let client = client_program(v(program)).expect("a client program");
        assert_eq!(client.get("orbitals").and_then(Value::as_boxed_list).map(<[Value]>::len), Some(1), "a listen names the orbital it hears, not an entity the trait reads");
    }

    #[test]
    fn a_client_program_keeps_a_trait_a_kept_page_lists_though_its_orbital_serves_only_endpoints() {
        use serde_json::json;
        let program = json!({ "name": "App", "orbitals": [
            { "name": "Ui", "pages": [{ "name": "Users", "path": "/users", "traits": [{ "refId": "t-browse" }] }], "traits": [{ "name": "Page" }] },
            { "name": "User", "entity": { "name": "UserRow", "fields": [] }, "pages": [{ "name": "Boot", "protocol": "boot" }],
              "traits": [{ "name": "UserBrowseListModel", "id": "t-browse" }, { "name": "Other", "id": "t-other", "listens": [{ "event": "X" }] }] }
        ] });
        let client = client_program(v(program)).expect("a client program");
        let orbitals = client.get("orbitals").and_then(Value::as_boxed_list).expect("orbitals");
        assert_eq!(orbitals.len(), 2);
        assert_eq!(orbitals[1].get("entity").and_then(|e| e.get("name")).and_then(Value::as_str), Some("UserRow"));
        assert!(orbitals[1].get("pages").is_none(), "the boot page stays the server's");
        let traits = orbitals[1].get("traits").and_then(Value::as_boxed_list).expect("traits");
        assert_eq!(traits.len(), 1);
        assert_eq!(traits[0].get("name").and_then(Value::as_str), Some("UserBrowseListModel"));
        assert_eq!(client.get("_metadata").and_then(|m| m.get("serverListens")).and_then(Value::as_boxed_list).map(<[Value]>::len), Some(1), "the unlisted trait's listen stays the server's");
    }

    #[test]
    fn a_client_program_keeps_a_trait_a_page_lists_by_ref_bare_or_qualified() {
        use serde_json::json;
        let program = json!({ "name": "App", "orbitals": [
            { "name": "Ui", "pages": [{ "name": "Users", "path": "/users", "traits": [{ "ref": "UserOptionRows" }, { "ref": "Team.TeamRows" }] }], "traits": [{ "name": "Page" }] },
            { "name": "User", "entity": { "name": "UserRow" }, "pages": [{ "name": "Boot", "protocol": "boot" }], "traits": [{ "name": "UserOptionRows" }, { "name": "TeamRows" }] },
            { "name": "Team", "entity": { "name": "TeamRow" }, "pages": [{ "name": "Boot", "protocol": "boot" }], "traits": [{ "name": "TeamRows" }] }
        ] });
        let client = client_program(v(program)).expect("a client program");
        let orbitals = client.get("orbitals").and_then(Value::as_boxed_list).expect("orbitals");
        let kept: Vec<(String, Vec<String>)> = orbitals
            .iter()
            .map(|o| {
                let traits = o.get("traits").and_then(Value::as_boxed_list).into_iter().flatten().filter_map(|t| t.get("name").and_then(Value::as_str).map(str::to_string)).collect();
                (o.get("name").and_then(Value::as_str).unwrap_or_default().to_string(), traits)
            })
            .collect();
        assert_eq!(kept, [("Ui".to_string(), vec!["Page".to_string()]), ("User".to_string(), vec!["UserOptionRows".to_string()]), ("Team".to_string(), vec!["TeamRows".to_string()])]);
    }

    #[test]
    fn control_a_page_trait_reference_with_an_id_matches_by_id_never_by_a_shared_name() {
        use serde_json::json;
        let program = json!({ "name": "App", "orbitals": [
            { "name": "Ui", "pages": [{ "name": "Users", "path": "/users", "traits": [{ "refId": "id-b", "name": "Shared" }] }], "traits": [{ "name": "Page", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }] },
            { "name": "A", "entity": { "name": "RowA" }, "pages": [{ "name": "Boot", "protocol": "boot" }], "traits": [{ "name": "Shared", "id": "id-a" }] },
            { "name": "B", "entity": { "name": "RowB" }, "pages": [{ "name": "Boot", "protocol": "boot" }], "traits": [{ "name": "Shared", "id": "id-b", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }] }
        ] });
        let client = client_program(v(program)).expect("a client program");
        let orbitals = client.get("orbitals").and_then(Value::as_boxed_list).expect("orbitals");
        let names: Vec<_> = orbitals.iter().filter_map(|o| o.get("name").and_then(Value::as_str)).collect();
        assert_eq!(names, ["Ui", "B"]);
    }

    #[test]
    fn control_a_boot_only_orbital_whose_traits_no_kept_page_lists_is_still_left_out() {
        use serde_json::json;
        let program = json!({ "name": "App", "orbitals": [
            { "name": "Ui", "pages": [{ "name": "Users", "path": "/users", "traits": [{ "name": "Page" }] }], "traits": [{ "name": "Page", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }] },
            { "name": "User", "entity": { "name": "UserRow" }, "pages": [{ "name": "Boot", "protocol": "boot" }], "traits": [{ "name": "UserBrowseListModel" }] }
        ] });
        let client = client_program(v(program)).expect("a client program");
        assert_eq!(client.get("orbitals").and_then(Value::as_boxed_list).map(<[Value]>::len), Some(1));
    }

    #[test]
    fn control_a_boot_only_orbital_no_kept_trait_reads_is_still_left_out() {
        use serde_json::json;
        let program = json!({ "name": "App", "orbitals": [
            { "name": "Ui", "pages": [{ "name": "Home", "path": "/" }], "traits": [{ "name": "Page", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }] },
            { "name": "Leave", "entity": { "name": "LeaveBusyDay" }, "pages": [{ "name": "Boot", "protocol": "boot" }], "traits": [{ "name": "Loader" }] }
        ] });
        let client = client_program(v(program)).expect("a client program");
        assert_eq!(client.get("orbitals").and_then(Value::as_boxed_list).map(<[Value]>::len), Some(1));
    }

    #[test]
    fn a_client_program_carries_a_boot_only_orbital_that_hosts_a_client_trait_without_its_boot_page() {
        use serde_json::json;
        let program = json!({ "name": "App", "orbitals": [
            { "name": "Ui", "pages": [{ "name": "Home", "path": "/" }], "traits": [{ "name": "Page" }] },
            { "name": "Graph", "entity": { "name": "GraphNode" }, "pages": [{ "name": "Boot", "protocol": "boot" }], "traits": [{ "name": "Store", "dispatch": "client" }] }
        ] });
        let client = client_program(v(program)).expect("a client program");
        let orbitals = client.get("orbitals").and_then(Value::as_boxed_list).expect("orbitals");
        assert_eq!(orbitals.len(), 2);
        assert_eq!(orbitals[1].get("traits").and_then(Value::as_boxed_list).map(<[Value]>::len), Some(1), "the client trait runs in the client");
        assert_eq!(orbitals[1].get("pages").and_then(Value::as_boxed_list).map(<[Value]>::len), Some(0), "the boot page stays the server's");
    }

    #[test]
    fn a_client_program_carries_the_server_origin_its_http_endpoint_declares() {
        use serde_json::json;
        let program = json!({ "name": "App", "orbitals": [
            { "name": "Ui", "pages": [{ "name": "Home", "path": "/" }], "traits": [] },
            { "name": "Api", "pages": [{ "name": "Api", "path": "", "protocol": "http",
                "address": { "host": "0.0.0.0", "port": 8080, "path": "/", "origin": "https://api.example.com/apps/notes/" } }], "traits": [] }
        ] });
        let client = client_program(v(program)).expect("a client program");
        assert_eq!(client.get("_metadata").and_then(|m| m.get("serverOrigin")).and_then(Value::as_str), Some("https://api.example.com/apps/notes"));
    }

    #[test]
    fn control_an_http_endpoint_that_declares_no_origin_leaves_the_page_origin() {
        use serde_json::json;
        let program = json!({ "name": "App", "orbitals": [
            { "name": "Ui", "pages": [{ "name": "Home", "path": "/" }], "traits": [] },
            { "name": "Api", "pages": [{ "name": "Api", "path": "", "protocol": "http", "address": { "host": "0.0.0.0", "port": 8080 } }], "traits": [] }
        ] });
        assert!(client_program(v(program)).expect("a client program").get("_metadata").and_then(|m| m.get("serverOrigin")).is_none());
        let two = json!([
            { "name": "A", "pages": [{ "name": "A", "path": "", "protocol": "http", "address": { "origin": "https://a.example.com" } }] },
            { "name": "B", "pages": [{ "name": "B", "path": "", "protocol": "http", "address": { "origin": "https://b.example.com" } }] }
        ]);
        assert_eq!(declared_server_origin(&v(two)), None, "two different origins name no one server");
    }

    #[test]
    fn a_client_program_names_the_external_inputs_of_the_orbitals_it_leaves_out() {
        use serde_json::json;
        let program = json!({ "name": "App", "orbitals": [
            { "name": "Ui", "pages": [{ "name": "Home", "path": "/" }], "traits": [{ "name": "Page", "stateMachine": { "events": [{ "key": "OPEN", "input": true }] } }] },
            { "name": "Paths", "pages": [{ "name": "Boot", "protocol": "boot" }], "traits": [
                { "name": "Lister", "stateMachine": { "events": [{ "key": "LIST", "input": true }, { "key": "LISTED" }] } },
                { "name": "Quiet", "stateMachine": { "events": [{ "key": "TICK", "input": false }] } }
            ] }
        ] });
        let client = client_program(v(program)).expect("a client program");
        assert_eq!(
            client.get("_metadata").and_then(|m| m.get("serverInputs")),
            Some(&v(json!([{ "orbital": "Paths", "trait": "Lister", "event": "LIST" }]))),
            "only the declared inputs of a left-out orbital, never its other events or a kept orbital's inputs"
        );
    }

    #[test]
    fn control_a_client_program_that_leaves_no_orbital_out_names_no_server_inputs() {
        let program = serde_json::json!({ "name": "App", "orbitals": [
            { "name": "Ui", "pages": [{ "name": "Home", "path": "/" }], "traits": [{ "name": "Page", "stateMachine": { "events": [{ "key": "OPEN", "input": true }] } }] }
        ] });
        assert!(client_program(v(program)).expect("a client program").get("_metadata").and_then(|m| m.get("serverInputs")).is_none());
    }

    #[test]
    fn control_a_client_program_that_leaves_no_orbital_out_carries_no_server_listens() {
        let program = serde_json::json!({ "name": "App", "orbitals": [
            { "name": "Ui", "pages": [{ "name": "Home", "path": "/" }], "traits": [{ "name": "Page", "listens": [{ "event": "DONE" }] }] }
        ] });
        assert!(client_program(v(program)).expect("a client program").get("_metadata").and_then(|m| m.get("serverListens")).is_none());
    }

    #[test]
    fn a_client_program_shares_the_orbitals_it_leaves_unchanged() {
        use serde_json::json;
        let program = v(json!({ "name": "App", "orbitals": [
            { "name": "Ui", "pages": [{ "name": "Home", "path": "/" }], "traits": [{ "name": "Page", "listens": [{ "event": "DONE" }] }] },
            { "name": "Mixed", "pages": [{ "name": "Home", "path": "/m" }, { "name": "Api", "protocol": "http" }], "traits": [{ "name": "T", "effectRow": [] }] }
        ] }));
        let orbital = |p: &Value, i: usize| match p.get("orbitals").and_then(Value::as_boxed_list).map(|o| &o[i]) {
            Some(Value::Object(fields)) => fields.clone(),
            other => panic!("an orbital record, got {other:?}"),
        };
        let (untouched, mixed) = (orbital(&program, 0), orbital(&program, 1));
        let client = client_program(program).expect("a client program");
        assert!(crate::value::Shared::ptr_eq(&orbital(&client, 0), &untouched), "an orbital with nothing to drop is the program's own");
        assert!(!crate::value::Shared::ptr_eq(&orbital(&client, 1), &mixed), "control: an orbital that loses a protocol page and a trait key is a new one");
        assert_eq!(client.get("orbitals").and_then(Value::as_boxed_list).map(|o| o[1].get("pages").and_then(Value::as_boxed_list).map(<[Value]>::len)), Some(Some(1)));
        assert!(client.get("orbitals").and_then(Value::as_boxed_list).is_some_and(|o| o[1].get("traits").and_then(Value::as_boxed_list).is_some_and(|t| t[0].get("effectRow").is_none())));
    }

    #[test]
    fn control_a_program_calling_no_effect_carries_no_sites_but_still_the_tables() {
        let metadata = client_program_metadata(&v(serde_json::json!([]))).expect("metadata");
        assert!(!metadata.contains_key("operatorSites"));
        assert!(metadata.contains_key("dispatchFacts") && metadata.contains_key("protocols"));
    }

    #[test]
    fn the_table_is_sorted_and_names_each_operator_once() {
        let names: Vec<&str> = EFFECT_SITES.iter().map(|(n, _)| *n).collect();
        let mut sorted = names.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(names, sorted);
        assert!(EFFECT_SITES.iter().all(|(_, s)| *s != RunsOn::Any));
    }

    #[test]
    fn c31_every_operator_states_where_it_runs() {
        let none = std::collections::BTreeMap::new();
        assert_eq!(runs_on_known("no/such", &none), None, "an operator the table does not list has no site");
        assert_eq!(known_site("x/y", &none, Some(Some("sideways"))), None, "an unreadable site is not `any`");
        for (name, op) in crate::language::registry::operators() {
            assert!(!op.has_side_effects || op.runs_on.as_deref().and_then(RunsOn::parse).is_some(), "{name}: no runsOn");
        }
    }

    #[test]
    fn control_c31_listed_placements_are_unchanged() {
        let none = std::collections::BTreeMap::new();
        assert_eq!(runs_on_known("persist", &none), Some(RunsOn::Server));
        assert_eq!(runs_on_known("auth/sign-in", &none), Some(RunsOn::Client));
        assert_eq!(runs_on_known("math/abs", &none), Some(RunsOn::Any));
    }

    #[test]
    fn unlisted_effects_and_non_effects_run_anywhere() {
        for op in [
            "emit", "set", "spawn", "log", "math/ln", "no/such",
        ] {
            assert_eq!(runs_on(op), RunsOn::Any, "{op}");
        }
        assert_eq!(runs_on("persist"), RunsOn::Server);
        assert_eq!(runs_on("render-ui"), RunsOn::Client);
    }

    #[test]
    fn an_effect_absent_from_the_core_table_takes_its_site_from_the_installed_registry() {
        assert!(!EFFECT_SITES.iter().any(|(n, _)| *n == "behavior/resolve"));
        assert_eq!(runs_on("behavior/resolve"), RunsOn::Server);
        assert_eq!(runs_on("program/eval"), RunsOn::Server);
        assert_eq!(runs_on("program/validate"), RunsOn::Server);
        assert_eq!(runs_on("program/prove"), RunsOn::Server);
        assert_eq!(
            runs_on("math/abs"),
            RunsOn::Any,
            "control: a pure operator runs anywhere"
        );
    }

    #[test]
    fn cancel_call_runs_where_call_service_runs() {
        assert_eq!(runs_on("cancel-call"), runs_on("call-service"));
        assert_eq!(runs_on("cancel-call"), RunsOn::Server);
    }

    fn call(service: &str) -> Vec<crate::schema::sexpr::SExpression> {
        from_json_value(&(serde_json::json!([service, "send", {}]))).expect("args")
    }

    fn rt(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn only_a_service_declaring_the_browser_alone_is_browser_only() {
        assert!(is_browser_only(&rt(&["browser"])));
        assert!(
            !is_browser_only(&rt(&["node", "browser"])),
            "node+browser stays on the server"
        );
        assert!(!is_browser_only(&rt(&["node"])));
        assert!(
            !is_browser_only(&[]),
            "a service declaring no runtime is not browser-only"
        );
    }

    #[test]
    fn every_tab_effect_runs_on_the_client_and_a_neighbouring_name_does_not() {
        for op in crate::tab::TabOp::ALL {
            assert_eq!(
                EFFECT_SITES.iter().find(|(name, _)| *name == op.name()).map(|(_, site)| *site),
                Some(RunsOn::Client),
                "{}",
                op.name()
            );
        }
        assert!(!EFFECT_SITES.iter().any(|(name, _)| name.starts_with("browser/tab-") && crate::tab::TabOp::from_name(name).is_none()));
    }

    #[test]
    fn a_call_to_a_browser_only_service_runs_on_the_client() {
        let residence = Residence::none().with_browser_services(["browser-svc".to_string()]);
        assert_eq!(
            effect_site("call-service", &call("browser-svc"), &residence),
            RunsOn::Client
        );
        assert_eq!(
            effect_site("call-service", &call("webhook"), &residence),
            RunsOn::Server
        );
        assert_eq!(
            effect_site("call-service", &call("browser-svc"), &Residence::none()),
            RunsOn::Server,
            "control: no browser services declared"
        );
        assert_eq!(
            effect_site("call-service", &call("@config.service"), &residence),
            RunsOn::Server,
            "a binding is never a literal service name"
        );
    }

    #[test]
    fn the_ir_call_follows_the_same_rule() {
        use crate::ir::expr::OirExpr;
        let residence = Residence::none().with_browser_services(["browser-svc".to_string()]);
        let page_call = OirEffect::call_service("browser-svc", "openTab", OirExpr::null());
        let webhook_call = OirEffect::call_service("webhook", "send", OirExpr::null());
        assert_eq!(ir_effect_site(&page_call, &residence), RunsOn::Client);
        assert_eq!(ir_effect_site(&webhook_call, &residence), RunsOn::Server);
        assert!(
            OirExpr::effect(page_call.clone()).runs_browser_data_effect(&residence),
            "a browser-only call is a browser leg"
        );
        assert!(!OirExpr::effect(webhook_call).runs_browser_data_effect(&residence));
        assert!(!OirExpr::effect(page_call).runs_browser_data_effect(&Residence::none()));
    }

    #[test]
    fn a_trace_subscription_is_placed_at_run_time_and_any_other_live_feed_stays_on_the_server() {
        use crate::schema::sexpr::SExpression;
        let options = |kind: &str| -> SExpression { from_json_value(&(serde_json::json!({ "kind": kind, "traits": ["Board"] }))).expect("sexpr") };
        assert_eq!(effect_site("program/live", &[options("trace")], &Residence::none()), RunsOn::Any);
        assert_eq!(effect_site("program/live", &[options("bus")], &Residence::none()), RunsOn::Server);
        assert_eq!(effect_site("program/live", &[], &Residence::none()), RunsOn::Server);
        assert_eq!(effect_site("cancel-call", &[], &Residence::none()), RunsOn::Any, "placed by the keys a client host holds");
        assert_eq!(runs_on("cancel-call"), RunsOn::Server, "control: the table keeps it a server call");
        let evaluated: crate::value::Value = from_json_value(&(serde_json::json!({ "kind": "trace" }))).expect("value");
        assert!(is_trace_subscription("program/live", &[evaluated.clone()]));
        assert!(!is_trace_subscription("program/dispatch", &[evaluated]));
    }

    #[test]
    fn a_local_guest_runs_where_its_step_runs() {
        use crate::schema::sexpr::SExpression;
        let sx = |v: serde_json::Value| -> SExpression { from_json_value(&v).expect("sexpr") };
        let local = sx(serde_json::json!({ "local": true }));
        let guest_local = sx(serde_json::json!({ "guest": "@entity.guest", "local": true }));
        assert_eq!(effect_site("program/open", &[sx(serde_json::json!("@payload.program")), local.clone()], &Residence::none()), RunsOn::Any);
        assert_eq!(effect_site("program/dispatch", &[sx(serde_json::json!("A.B.GO")), sx(serde_json::json!({})), guest_local.clone()], &Residence::none()), RunsOn::Any);
        assert_eq!(effect_site("program/navigate", &[guest_local.clone()], &Residence::none()), RunsOn::Any);
        assert_eq!(effect_site("program/close", &[sx(serde_json::json!("@entity.guest")), local.clone()], &Residence::none()), RunsOn::Any);
        assert_eq!(effect_site("program/lazy", &[guest_local], &Residence::none()), RunsOn::Any);
        let evaluated: crate::value::Value = from_json_value(&(serde_json::json!({ "local": true }))).expect("value");
        assert!(is_local_guest("program/close", &[crate::value::Value::String("guest-1".into()), evaluated]));
    }

    #[test]
    fn control_a_guest_without_local_stays_on_the_server() {
        use crate::schema::sexpr::SExpression;
        let sx = |v: serde_json::Value| -> SExpression { from_json_value(&v).expect("sexpr") };
        assert_eq!(effect_site("program/open", &[sx(serde_json::json!("@payload.program")), sx(serde_json::json!({}))], &Residence::none()), RunsOn::Server);
        assert_eq!(effect_site("program/open", &[sx(serde_json::json!("@payload.program")), sx(serde_json::json!({ "local": false }))], &Residence::none()), RunsOn::Server);
        assert_eq!(effect_site("program/dispatch", &[sx(serde_json::json!("A.B.GO")), sx(serde_json::json!({ "local": true }))], &Residence::none()), RunsOn::Server, "a payload naming local is not the options");
        assert_eq!(effect_site("program/eval", &[sx(serde_json::json!({ "local": true }))], &Residence::none()), RunsOn::Server, "only guest operators");
    }

    #[test]
    fn a_mounted_reflection_is_answered_where_it_runs_and_the_whole_program_stays_on_the_server() {
        use crate::schema::sexpr::SExpression;
        let options = |mounted: serde_json::Value| -> SExpression { from_json_value(&(serde_json::json!({ "mounted": mounted }))).expect("sexpr") };
        assert_eq!(effect_site("program/self", &[options(serde_json::json!(true))], &Residence::none()), RunsOn::Any);
        assert_eq!(effect_site("program/self", &[options(serde_json::json!(false))], &Residence::none()), RunsOn::Server);
        assert_eq!(effect_site("program/self", &[], &Residence::none()), RunsOn::Server);
        assert_eq!(effect_site("program/live", &[options(serde_json::json!(true))], &Residence::none()), RunsOn::Server, "control: only program/self");
        let evaluated: crate::value::Value = from_json_value(&(serde_json::json!({ "mounted": true }))).expect("value");
        assert!(is_mounted_reflection("program/self", &[evaluated.clone()]));
        assert!(is_local_mounted_reflection("program/self", &[evaluated.clone()]));
        assert!(!is_mounted_reflection("program/inputs", &[evaluated]));
        let guest = |v: serde_json::Value| -> SExpression { from_json_value(&v).expect("sexpr") };
        assert_eq!(
            effect_site("program/self", &[guest(serde_json::json!({ "mounted": true, "guest": "@entity.guest" }))], &Residence::none()),
            RunsOn::Server,
            "a guest's tree is read where the guest was opened"
        );
        let guest_value: crate::value::Value = from_json_value(&(serde_json::json!({ "mounted": true, "guest": "g1" }))).expect("value");
        assert!(is_mounted_reflection("program/self", &[guest_value.clone()]));
        assert!(!is_local_mounted_reflection("program/self", &[guest_value]));
    }

    #[test]
    fn a_loaded_reflection_is_answered_where_it_runs() {
        use crate::schema::sexpr::SExpression;
        let options = |v: serde_json::Value| -> SExpression { from_json_value(&v).expect("sexpr") };
        assert_eq!(effect_site("program/self", &[options(serde_json::json!({ "loaded": true }))], &Residence::none()), RunsOn::Any);
        assert_eq!(effect_site("program/self", &[options(serde_json::json!({ "loaded": false }))], &Residence::none()), RunsOn::Server, "control");
        assert_eq!(effect_site("program/self", &[options(serde_json::json!({ "loaded": true, "guest": "@entity.g" }))], &Residence::none()), RunsOn::Server, "a guest's program is the server's");
        let evaluated: crate::value::Value = from_json_value(&serde_json::json!({ "loaded": true })).expect("value");
        assert!(is_loaded_reflection("program/self", &[evaluated.clone()]));
        assert!(!is_loaded_reflection("program/inputs", &[evaluated]));
    }

    #[test]
    fn an_owners_reflection_is_answered_where_it_runs() {
        use crate::schema::sexpr::SExpression;
        let options = |v: serde_json::Value| -> SExpression { from_json_value(&v).expect("sexpr") };
        assert_eq!(effect_site("program/inputs", &[options(serde_json::json!({ "owners": true }))], &Residence::none()), RunsOn::Any);
        assert_eq!(effect_site("program/inputs", &[options(serde_json::json!({ "owners": true, "guest": "@entity.g" }))], &Residence::none()), RunsOn::Server, "a guest's owners are the server's");
        assert_eq!(effect_site("program/inputs", &[options(serde_json::json!({ "owners": true, "stats": true }))], &Residence::none()), RunsOn::Server, "control: other reads stay on the server");
        assert_eq!(effect_site("program/inputs", &[options(serde_json::json!({ "owners": false }))], &Residence::none()), RunsOn::Server, "control");
        let evaluated: crate::value::Value = from_json_value(&serde_json::json!({ "owners": true })).expect("value");
        assert!(is_owners_reflection("program/inputs", &[evaluated.clone()]));
        assert!(!is_owners_reflection("program/self", &[evaluated]));
    }

    #[test]
    fn a_browser_only_call_is_not_server_work_for_the_dispatch_rule() {
        let residence = Residence::none().with_browser_services(["browser-svc".to_string()]);
        let expr: crate::schema::sexpr::SExpression =
            from_json_value(&(serde_json::json!(["call-service", "browser-svc", "openTab", {}])))
                .expect("expr");
        assert!(!sexpr_runs_server_effect(&expr, &residence));
        assert!(
            sexpr_runs_server_effect(&expr, &Residence::none()),
            "control: without the declaration it is server work"
        );
    }

    #[test]
    fn the_module_residence_carries_its_stamped_browser_services() {
        let mut module = crate::ir::types::OirModule::new("App", "1.0.0");
        module.browser_services = vec!["browser-svc".to_string()];
        assert!(Residence::of_module(&module).is_browser_service("browser-svc"));
        assert!(!Residence::of_module(&module).is_browser_service("webhook"));
    }

    #[test]
    fn a_program_site_places_an_operator_a_kernel_without_the_operator_table_cannot() {
        let installed = std::collections::BTreeMap::from([("behavior/catalog".to_string(), RunsOn::Server)]);
        assert_eq!(known_site("behavior/catalog", &installed, None), Some(RunsOn::Server));
        assert_eq!(known_site("fetch", &installed, None), Some(RunsOn::Server));
        assert_eq!(known_site("behavior/catalog", &std::collections::BTreeMap::new(), Some(Some("server"))), Some(RunsOn::Server));
    }

    #[test]
    fn the_kernel_owned_mem_ops_run_on_any_side_and_a_host_op_stays_the_servers() {
        let none = std::collections::BTreeMap::new();
        for op in crate::os::OsOp::ALL.iter().filter(|op| op.name().starts_with("mem/")) {
            assert_eq!(known_site(op.name(), &none, None), Some(RunsOn::Any), "{}", op.name());
        }
        assert_eq!(known_site("os/read-file", &none, None), Some(RunsOn::Server), "control: a host-answered op");
    }

    #[test]
    fn control_an_operator_no_table_places_is_unknown_and_an_installed_table_says_any() {
        let none = std::collections::BTreeMap::new();
        assert_eq!(known_site("behavior/catalog", &none, None), None);
        assert_eq!(known_site("program/print", &none, Some(None)), Some(RunsOn::Any));
        let bad = std::collections::BTreeMap::from([("x/y".to_string(), "sideways".to_string())]);
        assert!(parse_operator_sites(&bad).unwrap_err().contains("not client, server or any"));
    }

    #[test]
    fn the_analyser_places_a_custom_operator_as_the_executor_does_by_the_programs_sites() {
        let sites = std::sync::Arc::new(std::collections::BTreeMap::from([("x/y".to_string(), RunsOn::Client)]));
        let mine = Residence::none().with_operator_sites(sites.clone());
        assert_eq!(mine.site_of("x/y"), runs_on_known("x/y", &sites).unwrap_or(RunsOn::Any));
        assert_eq!(effect_site("x/y", &[], &mine), RunsOn::Client);
        assert_eq!(effect_site("x/y", &[], &Residence::none()), RunsOn::Any, "control: another program's residence does not place it");
    }

    #[test]
    fn a_program_site_places_an_operator_for_the_table_it_is_handed_and_no_other() {
        let mine = std::collections::BTreeMap::from([("x/y".to_string(), RunsOn::Client)]);
        let theirs = std::collections::BTreeMap::new();
        assert_eq!(runs_on_known("x/y", &mine), Some(RunsOn::Client));
        assert_ne!(runs_on_known("x/y", &theirs), Some(RunsOn::Client), "control: another program's table does not carry it");
        let parsed = parse_operator_sites(&std::collections::BTreeMap::from([("x/y".to_string(), "client".to_string())])).unwrap();
        assert_eq!(parsed, mine);
    }

    #[test]
    fn the_forwarded_effects_are_the_ones_the_kernel_gives_a_client_tuple() {
        use crate::client_effect::ClientEffect;
        use crate::effect_types::Effect;
        let forwarded = [
            Effect::RenderUi { slot: "main".into(), content: crate::value::Value::Null },
            Effect::Navigate { path: crate::value::Value::string("/a"), params: None, options: None },
            Effect::NavigateBack,
        ];
        let mut names: Vec<&str> = forwarded.iter().map(Effect::operator).collect();
        names.sort_unstable();
        assert_eq!(names, FORWARDED_TO_CLIENT);
        for effect in &forwarded {
            assert!(ClientEffect::from_effect(effect).is_some(), "{} has a client tuple", effect.operator());
            assert_eq!(runs_on(effect.operator()), RunsOn::Client, "a forwarded effect is a client effect");
        }
        let emit = Effect::Emit { event: "X".into(), payload: crate::value::Value::Null };
        assert!(ClientEffect::from_effect(&emit).is_none() && !forwarded_to_client(emit.operator()), "control: emit is not forwarded");
    }

    #[test]
    fn ir_spellings_map_to_registry_names() {
        assert_eq!(effect_operator(&OirEffect::fetch("Task")), "fetch");
        assert_eq!(effect_runs_on(&OirEffect::fetch("Task")), RunsOn::Server);
        assert_eq!(effect_runs_on(&OirEffect::emit("X")), RunsOn::Any);
    }
}
