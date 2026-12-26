//! Trait config defaults and the forwards that resolve one knob from another.

use super::*;
use super::callsite_capture::{config_keys, config_references_callsite_payload};
use orbital_core_base::schema::Names;

/// Build the `@config` root for the live render context from the trait's declared
/// config field defaults. Mirrors the JS runtime, where `@config.X` resolves against
/// the trait's config defaults (and instance overrides). Std behaviors rendered
/// standalone rely on defaults only — instance/call-site overrides are a deeper
/// composition concern (follow-up). A field with no `default` is left out: its `@config.<knob>` is unset.
pub(super) fn config_defaults_value<T: std::borrow::Borrow<TraitDefinition>>(
    trait_def: &TraitDefinition,
    all_traits: &HashMap<String, T>,
) -> Value {
    let mut map: ValueMap = ValueMap::default();
    if let Some(cfg) = &trait_def.config {
        for (k, field) in cfg {
            if let Some(default) = field.default.as_ref() {
                map.insert(k.clone().into(), sexpr_to_value(default));
            }
        }
    }
    resolve_config_forwards(&mut map, all_traits);
    Value::object(map)
}

impl RuntimeKernel {
    /// [`config_defaults_value`] of a registered trait, built once per registered program.
    pub(super) fn trait_config_defaults(&self, trait_def: &TraitDefinition) -> Value {
        let program = self.program();
        if let Some(built) = program.config_defaults.read().get(&trait_def.name) {
            return built.clone();
        }
        let built = self.read_only(config_defaults_value(trait_def, &program.trait_definitions));
        program.config_defaults.write().insert(trait_def.name.clone(), built.clone());
        built
    }
}

impl crate::kernel::Turn<'_> {
    /// The `@config` a step of `trait_def` binds: its defaults, each wired field whose knobs the trait that composes it
    /// (its direct embedding host) declares evaluated with that trait's config as `@config` and the payload that
    /// composed this one as `@callsitePayload`; then `@user` forwards bound. `row` is the instance's, when the caller
    /// works on one.
    pub(super) fn step_config(&self, trait_def: &TraitDefinition, user: &Value, row: Option<&str>) -> Value {
        let Ok(config) = self.composed_config(trait_def, user, row, 0, &|composed| Ok::<_, std::convert::Infallible>(composed.payload));
        bind_user_forwards(config, user)
    }

    /// [`Self::step_config`] with every payload it was composed over cut to the rows `viewer` may read.
    pub(super) fn drawn_config(&self, trait_def: &TraitDefinition, user: &Value, row: Option<&str>, viewer: crate::entity_access::Judge<'_>) -> Result<Value, crate::entity_access::ReadFault> {
        let config = self.composed_config(trait_def, user, row, 0, &|mut composed| {
            self.kernel().cut_rows(&composed.rows, &mut composed.payload, viewer)?;
            Ok(composed.payload)
        })?;
        Ok(bind_user_forwards(config, user))
    }

    /// `read`: what a step may see of the payload a trait was composed with.
    fn composed_config<E>(&self, trait_def: &TraitDefinition, user: &Value, row: Option<&str>, depth: usize, read: &impl Fn(super::dispatch_scope::Composed) -> Result<Value, E>) -> Result<Value, E> {
        let defaults = self.kernel().trait_config_defaults(trait_def);
        let wired: Vec<(&String, &SExpression)> = trait_def
            .config
            .iter()
            .flatten()
            .filter(|(_, field)| field.wired)
            .filter_map(|(name, field)| field.default.as_ref().map(|d| (name, d)))
            .collect();
        if wired.is_empty() || depth >= MAX_COMPOSER_DEPTH {
            return Ok(defaults);
        }
        let Some(composer) = self.composer_of(&trait_def.name) else {
            return Ok(defaults);
        };
        let composer_config = bind_user_forwards(self.composed_config(&composer, user, row, depth + 1, read)?, user);
        let ctx_config = composer_config.clone();
        let mut ctx = BindingContextBuilder::new().config(composer_config).user(user.clone()).build();
        let callsite = match row {
            Some(row) => self.composed_of(trait_def.name.as_str(), row),
            None => self.session_composed_of(trait_def.name.as_str()),
        };
        let callsite = match callsite {
            Some(composed) => read(composed)?,
            None => Value::object(ValueMap::default()),
        };
        self.meter(&mut ctx);
        ctx.set_callsite_payload(callsite);
        let Value::Object(mut map) = defaults else {
            return Ok(defaults);
        };
        let declared = |key: &str| matches!(&ctx_config, Value::Object(c) if c.contains_key(key));
        let evaluator = Evaluator::new();
        for (name, default) in wired {
            let reads = config_reads(default);
            if (reads.is_empty() && !config_references_callsite_payload(default)) || !reads.iter().all(|key| declared(key)) {
                continue;
            }
            match evaluator.evaluate(default, &ctx) {
                Ok(value) => {
                    map.insert(name.clone().into(), value);
                }
                Err(error) => tracing::warn!(
                    trait_name = %trait_def.name, knob = %name, %error,
                    "a wired config default did not evaluate against its composer",
                ),
            }
        }
        Ok(Value::Object(map))
    }

    /// The trait that composes `child`: its direct embedding host ([`EmbedIndex::ancestors`]).
    fn composer_of(&self, child: &str) -> Option<Arc<TraitDefinition>> {
        let program = self.kernel().program();
        let host = program.embed_index.ancestors(child).first().cloned()?;
        program.trait_definitions.get(&host).cloned()
    }
}

/// The knobs a wired default reads (`@config.<key>`, first segment): it is read against its composer only when the
/// composer declares all of them; otherwise it keeps the value the orbital resolves.
fn config_reads(default: &SExpression) -> Names {
    let mut keys = Names::new();
    config_keys(default, &mut keys);
    keys
}

/// How many composers up a wired default is followed.
const MAX_COMPOSER_DEPTH: usize = 8;

/// A config value that is exactly a `@user.<path>` binding reads the viewer one hop; a field the viewer
/// lacks, or one that is not a string, number or boolean, becomes `""`, never the sigil (twin of
/// `buildConfigBinding`, `almadar-runtime/src/traits/config-defaults.ts`).
pub(super) fn bind_user_forwards(config: Value, user: &Value) -> Value {
    let Value::Object(mut map) = config else {
        return config;
    };
    if !map.values().any(|v| matches!(v, Value::String(s) if s.starts_with("@user."))) {
        return Value::Object(map);
    }
    for value in map.values_mut() {
        let Value::String(s) = value else { continue };
        let Some(path) = s.strip_prefix("@user.") else {
            continue;
        };
        if path.is_empty()
            || !path.split('.').all(|seg| {
                !seg.is_empty() && seg.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            })
        {
            continue;
        }
        *value = match user.get_path(path).as_deref() {
            Some(read @ (Value::String(_) | Value::Number(_) | Value::Int(_) | Value::Bytes(_) | Value::Bool(_))) => read.clone(),
            _ => Value::string(String::new()),
        };
    }
    Value::Object(map)
}

/// Chain wrapper-forward config defaults to the enclosing/host trait's knob.
///
/// A peer trait inlined from a wrapper (e.g. `std-export`'s `Button1`, inlined
/// from `ui-button`) can carry a config default that is itself a `@config.<key>`
/// forward — `Button1.label = @config.buttonLabel` — where `<key>` is a knob on
/// the HOST trait that composes it (`ExportMenu.buttonLabel = "Export"`), not a
/// knob of the peer. The inline phase collapses the peer's own `@config.label`
/// render binding to the forward token `@config.buttonLabel`, so the peer's
/// render-ui reads `buttonLabel` — a key ABSENT from its own config root, which
/// would otherwise paint the literal token.
///
/// For each of the trait's config fields whose default is a `@config.<key>`
/// forward, expose `<key>` in the live config root, resolved against the host
/// trait that declares it (its `default` already carries any folded call-site
/// override, so a host-level override flows to the child). The local field is
/// collapsed too, so both `@config.<key>` and `@config.<field>` resolve. The
/// forward stays in the trait's declared config + render-ui; only the LIVE render
/// context is chained, so the knob remains overridable.
pub(super) fn resolve_config_forwards<T: std::borrow::Borrow<TraitDefinition>>(
    map: &mut ValueMap,
    all_traits: &HashMap<String, T>,
) {
    let forwards: Vec<(String, String)> = map
        .iter()
        .filter_map(|(k, v)| match v {
            Value::String(s) => forward_key(s).map(|fk| (k.to_string(), fk)),
            _ => None,
        })
        .collect();
    for (field, fwd_key) in forwards {
        let mut visited: HashSet<String> = HashSet::new();
        visited.insert(field.clone());
        if let Some(resolved) = resolve_forward_key(&fwd_key, all_traits, &mut visited) {
            // Expose the host knob under its own name (the token the render-ui
            // reads) without clobbering a same-named local concrete knob…
            map.entry(fwd_key.into()).or_insert_with(|| resolved.clone());
            // …and collapse the forwarding field itself.
            map.insert(field.into(), resolved);
        }
    }
}

/// The single-segment key of a `@config.<key>` wrapper-forward string. Nested
/// paths (`@config.x.y`) are not host-knob forwards and return `None`.
pub(super) fn forward_key(s: &str) -> Option<String> {
    s.strip_prefix("@config.")
        .filter(|rest| !rest.contains('.'))
        .map(|rest| rest.to_string())
}

/// Resolve a host-knob `key` to its effective value by searching the orbital's
/// traits (deterministic name order) for the one that declares it. Prefers a
/// concrete default; if the only declarations are themselves forwards, chains
/// transitively. `visited` guards against forward cycles.
pub(super) fn resolve_forward_key<T: std::borrow::Borrow<TraitDefinition>>(
    key: &str,
    all_traits: &HashMap<String, T>,
    visited: &mut HashSet<String>,
) -> Option<Value> {
    if !visited.insert(key.to_string()) {
        return None;
    }
    let mut names: Vec<&String> = all_traits.keys().collect();
    names.sort();
    let mut chained_next: Option<String> = None;
    for name in names {
        let Some(cfg) = &all_traits[name].borrow().config else {
            continue;
        };
        let Some(field) = cfg.get(key) else { continue };
        let Some(default) = &field.default else {
            continue;
        };
        let v = sexpr_to_value(default);
        if let Value::String(s) = &v {
            if let Some(next) = forward_key(s) {
                if next != key {
                    chained_next.get_or_insert(next);
                }
                continue;
            }
        }
        return Some(v);
    }
    chained_next.and_then(|next| resolve_forward_key(&next, all_traits, visited))
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbital_core_base::json_value::from_json_value;

    #[test]
    fn control_a_wired_default_names_the_knobs_and_callsite_fields_it_reads() {
        let default: SExpression = from_json_value(&serde_json::json!(
            ["concat", [1, 2], { "a": "@config.title.text", "b": ["@config.title", "@config.size"] }]
        ))
        .unwrap();
        let mut keys = config_reads(&default);
        keys.sort();
        assert_eq!(keys, ["size", "title"]);
        assert!(!config_references_callsite_payload(&default));
        let callsite: SExpression = from_json_value(&serde_json::json!({ "a": ["@callsitePayload.id"] })).unwrap();
        assert!(config_references_callsite_payload(&callsite));
    }

    #[test]
    fn a_default_reads_each_knob_once_in_the_order_the_capture_owner_meets_it() {
        let default: SExpression = from_json_value(&serde_json::json!(
            ["concat", "@config.b.x", "@config.a", "@config.b", "@config.", "@callsitePayload"]
        ))
        .unwrap();
        assert_eq!(config_reads(&default), ["b", "a"]);
        assert!(!config_references_callsite_payload(&default));
    }
}
