//! Resolving an effect's bindings against the step's context before it runs.

use super::*;

/// An emit named by a config knob (`emits { @config.<knob> }`) goes out under the knob's value, so listens hear it.
pub(super) fn resolve_emit_event(event: String, ctx: &BindingContext) -> Result<String, EvalError> {
    if orbital_core_base::schema::types::config_ref_event_knob(&event).is_none() {
        return Ok(event);
    }
    match ctx
        .resolve_data_checked(&Value::string(event.clone()))?
        .into_owned()
    {
        Value::String(name)
            if orbital_core_base::schema::types::config_ref_event_knob(&name).is_none() =>
        {
            Ok(name.to_string())
        }
        other => Err(EvalError::InvalidArgument(format!(
            "emit: {event} names no event (the knob holds {})",
            other.to_string_value()
        ))),
    }
}

/// Resolve every `@`-binding in a client-facing effect's content/payload against `ctx`,
/// via the canonical `BindingContext::resolve_value`. Non-client effects pass through.
pub(super) fn resolve_effect_bindings(effect: Effect, ctx: &BindingContext) -> Result<Effect, EvalError> {
    Ok(match effect {
        Effect::RenderUi { slot, content } => {
            let slot = resolve_render_slot(slot, ctx)?;
            let resolved = ctx.resolve_value_checked(&content)?.into_owned();
            debug!(
                target: "almadar::kernel",
                slot = %slot,
                before = %content,
                after = %resolved,
                "kernel: resolve render-ui bindings"
            );
            Effect::RenderUi {
                slot,
                content: resolved,
            }
        }
        Effect::Despawn { entity_id } => Effect::Despawn {
            entity_id: ctx.resolve_data_checked(&entity_id)?.into_owned(),
        },
        Effect::Emit { event, payload } => Effect::Emit {
            event: resolve_emit_event(event, ctx)?,
            payload: ctx.resolve_data_checked(&payload)?.into_owned(),
        },
        Effect::Log { level, message, data } => Effect::Log {
            level,
            message: ctx.resolve_data_checked(&message)?.into_owned(),
            data,
        },
        Effect::Navigate {
            path,
            params,
            options,
        } => {
            let resolved = Effect::Navigate {
            path: match ctx.resolve_data_checked(&path)?.into_owned() {
                route @ Value::String(_) => route,
                other => {
                    return Err(EvalError::InvalidArgument(format!(
                        "navigate: the path is {}, not text",
                        other.to_string_value()
                    )))
                }
            },
            params: params
                .map(|p| {
                    p.iter()
                        .map(|(k, v)| Ok((k.clone(), ctx.resolve_data_checked(v)?.into_owned())))
                        .collect::<Result<_, EvalError>>()
                })
                .transpose()?,
            options: options
                .map(|o| {
                    Ok::<_, EvalError>(orbital_core_base::effect_types::NavigateOperands {
                        crumb: o
                            .crumb
                            .map(|c| Ok::<_, EvalError>(Value::string(ctx.resolve_data_checked(&c)?.into_owned().to_string_value())))
                            .transpose()?,
                        replace: o
                            .replace
                            .map(|r| match ctx.resolve_data_checked(&r)?.into_owned() {
                                Value::Bool(flag) => Ok(Value::Bool(flag)),
                                other => Err(EvalError::InvalidArgument(format!(
                                    "navigate: replace is {}, not a boolean",
                                    other.to_string_value()
                                ))),
                            })
                            .transpose()?,
                        external: o
                            .external
                            .map(|r| match ctx.resolve_data_checked(&r)?.into_owned() {
                                Value::Bool(flag) => Ok(Value::Bool(flag)),
                                other => Err(EvalError::InvalidArgument(format!(
                                    "navigate: external is {}, not a boolean",
                                    other.to_string_value()
                                ))),
                            })
                            .transpose()?,
                    })
                })
                .transpose()?,
            };
            check_navigate_address(&resolved)?;
            resolved
        }
        Effect::CallService {
            service,
            method,
            args,
            key,
            emit,
        } => Effect::CallService {
            service,
            method,
            args: ctx.resolve_data_checked(&args)?.into_owned(),
            key: key.map(|k| resolve_call_key(&k, ctx)).transpose()?,
            emit,
        },
        Effect::BrowserPageFacts { fields, key, emit } => Effect::BrowserPageFacts {
            fields: ctx.resolve_data_checked(&fields)?.into_owned(),
            key: key.map(|k| resolve_call_key(&k, ctx)).transpose()?,
            emit,
        },
        Effect::BrowserTab {
            op,
            request,
            key,
            emit,
        } => Effect::BrowserTab {
            op,
            request: ctx.resolve_data_checked(&request)?.into_owned(),
            key: key.map(|k| resolve_call_key(&k, ctx)).transpose()?,
            emit,
        },
        Effect::BrowserPrompt {
            text,
            schema,
            key,
            emit,
        } => Effect::BrowserPrompt {
            text: ctx.resolve_data_checked(&text)?.into_owned(),
            schema: ctx.resolve_data_checked(&schema)?.into_owned(),
            key: key.map(|k| resolve_call_key(&k, ctx)).transpose()?,
            emit,
        },
        Effect::BrowserEmbed { texts, key, emit } => Effect::BrowserEmbed {
            texts: ctx.resolve_data_checked(&texts)?.into_owned(),
            key: key.map(|k| resolve_call_key(&k, ctx)).transpose()?,
            emit,
        },
        Effect::CancelCall { key } => Effect::CancelCall {
            key: match ctx.resolve_data_checked(&key)?.into_owned() {
                list @ Value::Array(_) => list,
                other => Value::string(other.to_string_value()),
            },
        },
        Effect::Os {
            op,
            args,
            key,
            emit,
        } => Effect::Os {
            op,
            args: args
                .iter()
                .map(|arg| {
                    ctx.resolve_data_checked(arg)
                        .map(std::borrow::Cow::into_owned)
                })
                .collect::<Result<_, EvalError>>()?,
            key: key.map(|k| resolve_call_key(&k, ctx)).transpose()?,
            emit,
        },
        Effect::RandomBytes { bytes, key, emit } => Effect::RandomBytes {
            bytes: ctx.resolve_data_checked(&bytes)?.into_owned(),
            key: key.map(|k| resolve_call_key(&k, ctx)).transpose()?,
            emit,
        },
        Effect::CredentialStatus { credential, emit } => Effect::CredentialStatus {
            credential: ctx.resolve_data_checked(&credential)?.into_owned(),
            emit,
        },
        Effect::CredentialForget { credential, emit } => Effect::CredentialForget {
            credential: ctx.resolve_data_checked(&credential)?.into_owned(),
            emit,
        },
        Effect::CredentialConnect { request, emit } => Effect::CredentialConnect {
            request: ctx.resolve_data_checked(&request)?.into_owned(),
            emit,
        },
        Effect::CredentialAdmin { op, request, emit } => Effect::CredentialAdmin {
            op,
            request: ctx.resolve_data_checked(&request)?.into_owned(),
            emit,
        },
        Effect::AccessCheck { request, emit } => Effect::AccessCheck {
            request: ctx.resolve_data_checked(&request)?.into_owned(),
            emit,
        },
        effect @ (Effect::Set { .. }
        | Effect::Persist { .. }
        | Effect::PersistBatch { .. }
        | Effect::Fetch { .. }
        | Effect::NavigateBack
        | Effect::Spawn { .. }
        | Effect::Custom { .. }) => effect,
    })
}

/// A substrate operator (`Effect::Custom`) with its arguments resolved against the step, as the JS executor resolves
/// every argument before the host sees it; a typed argument mismatch is the effect's failure. Not part of
/// `resolve_effect_bindings`, which also re-reads already-run effects for reporting and must not resolve data twice.
pub(super) fn resolved_custom_or_failed(
    effect: &Effect,
    ctx: &BindingContext,
    effect_results: &mut Vec<EffectResult>,
) -> Option<Effect> {
    let Effect::Custom {
        name,
        args,
        key,
        emit,
    } = effect
    else {
        return Some(effect.clone());
    };
    let resolved = args
        .iter()
        .map(|arg| ctx.resolve_data_checked(arg).map(std::borrow::Cow::into_owned))
        .collect::<Result<Vec<Value>, EvalError>>()
        .and_then(|args| Ok((args, key.as_ref().map(|key| resolve_call_key(key, ctx)).transpose()?)));
    match resolved {
        Ok((args, key)) => Some(Effect::Custom { name: name.clone(), args, key, emit: emit.clone() }),
        Err(fault) => {
            fail_arguments(effect, fault, ctx, effect_results, None);
            None
        }
    }
}

/// `effect` with its bindings resolved, or `None` after recording the typed argument mismatch as the effect's failure.
pub(super) fn resolved_or_failed(
    effect: &Effect,
    ctx: &BindingContext,
    effect_results: &mut Vec<EffectResult>,
    site: impl FnOnce() -> super::step_effects::EffectSite,
) -> Option<Effect> {
    match resolve_effect_bindings(effect.clone(), ctx) {
        Ok(resolved) => Some(resolved),
        Err(fault) => {
            fail_arguments(effect, fault, ctx, effect_results, Some(site()));
            None
        }
    }
}

fn fail_arguments(
    effect: &Effect,
    fault: EvalError,
    ctx: &BindingContext,
    effect_results: &mut Vec<EffectResult>,
    site: Option<super::step_effects::EffectSite>,
) {
    tracing::error!(site = site.map(tracing::field::display), from = ctx.from_state.as_deref().unwrap_or_default(), to = ctx.to_state.as_deref().unwrap_or_default(), effect = %effect.operator(), error = %fault, "kernel: effect arguments failed to evaluate");
    super::step_effects::push_eval_failure(effect, fault, ctx, effect_results);
}

/// The effect with its bindings resolved; a typed argument mismatch in an embedded operator call is the
/// effect's failure, as it is when the JS executor throws.
pub(super) fn resolve_effect_result(result: EffectResult, ctx: &BindingContext) -> EffectResult {
    let mut result = result;
    if resolved_when_run(&result.effect) {
        return result;
    }
    match resolve_effect_bindings(result.effect.clone(), ctx) {
        Ok(effect) => {
            result.effect = effect;
            result
        }
        Err(fault) => {
            let reason = OrbitalError::Eval(fault).to_string();
            tracing::warn!(target: "almadar::kernel", effect = %result.effect.operator(), reason = %reason, "kernel.effect.resolve-failed");
            EffectResult::failed(result.effect, &reason)
        }
    }
}

/// Whether an effect's operands were settled as it ran, so its result is never resolved again: resolving it twice
/// would evaluate its data as code (a `(quote x)` payload's operator-headed lists, a row that holds an expression).
/// Only a `render-ui` runs unresolved and is resolved at the step's end.
pub(super) fn resolved_when_run(effect: &Effect) -> bool {
    match effect {
        Effect::RenderUi { .. } => false,
        Effect::Emit { .. }
        | Effect::Set { .. }
        | Effect::Persist { .. }
        | Effect::PersistBatch { .. }
        | Effect::CallService { .. }
        | Effect::CancelCall { .. }
        | Effect::RandomBytes { .. }
        | Effect::Os { .. }
        | Effect::CredentialStatus { .. }
        | Effect::CredentialForget { .. }
        | Effect::CredentialConnect { .. }
        | Effect::CredentialAdmin { .. }
        | Effect::AccessCheck { .. }
        | Effect::Navigate { .. }
        | Effect::NavigateBack
        | Effect::Spawn { .. }
        | Effect::Despawn { .. }
        | Effect::Log { .. }
        | Effect::Fetch { .. }
        | Effect::BrowserPageFacts { .. }
        | Effect::BrowserPrompt { .. }
        | Effect::BrowserEmbed { .. }
        | Effect::BrowserTab { .. }
        | Effect::Custom { .. } => true,
    }
}

/// A failed `os/` effect: its failure payload (`{ error, kind }`) rides the result's value.
pub(super) fn os_failure(effect: &Effect, error: &OsError) -> EffectResult {
    http_failure(effect, &error.message, Some(error.kind.as_str()))
}

/// A failed `http` whose failure payload (`{ error, kind }`) rides the result's value.
pub(super) fn http_failure(effect: &Effect, message: &str, kind: Option<&str>) -> EffectResult {
    let mut payload = ValueMap::from_iter([("error".into(), Value::String(message.to_string().into()))]);
    if let Some(kind) = kind {
        payload.insert("kind".into(), Value::String(kind.to_string().into()));
    }
    let mut result = EffectResult::failed(effect.clone(), message);
    result.return_value = Some(Value::object(payload));
    result
}

/// The fields a `browser/page-facts` asks for: a non-empty, duplicate-free list of the closed words.
pub(super) fn page_fact_fields(
    value: &Value,
) -> Result<Vec<orbital_core_base::ir::effects::PageFactField>, String> {
    use orbital_core_base::ir::effects::PageFactField;
    let Value::Array(words) = value else {
        return Err(
            "browser/page-facts: the fields must be a list of hostname, referrer, screenWidth, href"
                .to_string(),
        );
    };
    if words.is_empty() {
        return Err("browser/page-facts: the fields must name at least one fact".to_string());
    }
    let mut fields = Vec::with_capacity(words.len());
    for word in words.view().iter() {
        let text = word.to_string_value();
        let field = PageFactField::parse(&text).ok_or_else(|| {
            format!("browser/page-facts: {text} is not one of hostname, referrer, screenWidth, href")
        })?;
        if fields.contains(&field) {
            return Err(format!("browser/page-facts: {text} is listed twice"));
        }
        fields.push(field);
    }
    Ok(fields)
}

/// A `render-ui` slot written as a binding (`@config.detailSlot`) paints into the slot it names, as the JS
/// executor's `interpolateValue` does; one that names no slot is the effect's failure, never a slot of that text.
pub(super) fn resolve_render_slot(slot: String, ctx: &BindingContext) -> Result<String, EvalError> {
    if BindingContext::binding_token_end(&slot, 0) != Some(slot.len()) {
        return Ok(slot);
    }
    match ctx.resolve_binding(&slot) {
        Some(Value::String(name)) if !name.is_empty() => Ok(name.into_inner()),
        other => Err(EvalError::InvalidArgument(format!(
            "render-ui slot {slot} must name a slot, got {}",
            other.map_or_else(|| "nothing".to_string(), |v| v.to_string_value())
        ))),
    }
}

pub(super) fn resolve_call_key(key: &Value, ctx: &BindingContext) -> Result<Value, EvalError> {
    let value = ctx.resolve_data_checked(key)?;
    orbital_core_base::effect_types::call_key_text(&value)
        .map(|text| Value::string(text.to_string()))
}

/// An outside address (http, https, mailto, tel, sms) leaves the app only when the navigate says `external: true`, and an
/// external navigate names nothing else: leaving the app is always declared, and no other scheme is ever opened.
fn check_navigate_address(effect: &Effect) -> Result<(), EvalError> {
    let Effect::Navigate { path, options, .. } = effect else {
        return Ok(());
    };
    let address = path.to_string_value();
    let outside = crate::host_contract::is_outside_address(&address);
    let external = options
        .as_ref()
        .and_then(|o| o.external.as_ref())
        .and_then(Value::as_bool)
        .unwrap_or(false);
    match (external, outside) {
        (true, false) => Err(EvalError::InvalidArgument(format!("navigate: {}", crate::host_contract::outside_address_refusal(&address)))),
        (false, true) => Err(EvalError::InvalidArgument(format!(
            "navigate: {address} is outside the app; say {{ external: true }} to open it"
        ))),
        _ => Ok(()),
    }
}
