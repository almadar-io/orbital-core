//! Effects the host answers: access checks, random bytes, http, redis, os, beacons, on-device models, tabs and page facts.

use super::*;
use crate::entity_access::{plan_write, read_gate, Denied, Existing, ReadScope, ReadSite, WriteActor, WriteMode, WritePlan};

impl RuntimeKernel {
    /// The rows a host seeds into `entity_type`, made as a persist create makes them (EXEC-DATA-1): intrinsic fields
    /// left out, declared stamps, `@now` defaults and literal defaults set on the kernel's clock where the row leaves
    /// them blank. An entity the kernel does not know seeds its rows as they are.
    pub(crate) fn new_rows(&self, entity_type: &str, rows: &[Value]) -> Vec<Value> {
        let (rows, table) = {
            let program = self.program();
            let check = super::row_intake::RowCheck { program: &program };
            let rows: Vec<Value> = rows.iter().map(|row| check.canonical_row(entity_type, row).unwrap_or_else(|| row.clone())).collect();
            (rows, program.entity_policies.clone())
        };
        let Some(policies) = table.get(entity_type) else {
            return rows;
        };
        let now = self.clock_now();
        rows.iter()
            .map(|row| crate::entity_access::prepare_new_row(policies, PersistOperation::Create, row, now, crate::entity_access::Blank::NullOrEmpty))
            .collect()
    }

    /// `access-check`: the registered access policy's verdict on `row` for `identity`, through the one plan fetch and
    /// persist enforce (`entity_access::plan_write`, `read_gate`). A policy naming
    /// `@held` reads the memberships as the step `step` belongs to.
    pub(super) fn run_access_check(&self, effect: &Effect, step: &BindingContext) -> EffectResult {
        let Effect::AccessCheck { request, .. } = effect else {
            return EffectResult::failed(
                effect.clone(),
                "access-check: not an access-check effect",
            );
        };
        let field = |name: &str| request.as_object().and_then(|fields| fields.get(name));
        let fail = |message: String| {
            EffectResult::failed(effect.clone(), &format!("access-check: {message}"))
        };
        if field("viewer").is_some() {
            return fail("the request field `viewer` is refused: name the subject row as `identity`".to_string());
        }
        for name in ["entity", "action", "row", "identity"] {
            if field(name).is_none() {
                let hint = if name == "identity" {
                    " (null for nobody)"
                } else {
                    ""
                };
                return fail(format!("the request needs `{name}`{hint}"));
            }
        }
        let Some(entity) = field("entity").and_then(Value::as_str) else {
            return fail("entity must be an entity name".to_string());
        };
        let action = match field("action").and_then(Value::as_str) {
            Some("create") => PersistOperation::Create,
            Some("read") => PersistOperation::Read,
            Some("update") => PersistOperation::Update,
            Some("delete") => PersistOperation::Delete,
            other => {
                let got = other.map_or_else(
                    || {
                        field("action")
                            .map(Value::to_string_value)
                            .unwrap_or_default()
                    },
                    str::to_string,
                );
                return fail(format!(
                    "action must be create, read, update or delete, got `{got}`"
                ));
            }
        };
        let row = field("row").cloned().unwrap_or(Value::Null);
        if !matches!(row, Value::Object(_)) {
            return fail("row must be an object".to_string());
        }
        let Some(policies) = self.program().entity_policies.get(entity).cloned() else {
            return fail(format!("`{entity}` is not an entity of this program"));
        };
        let mut viewer_ctx = BindingContext::new();
        if let Some(meter) = step.step_meter() {
            viewer_ctx.set_step_meter(Arc::clone(meter));
        }
        if let Some(islands) = step.islands() {
            viewer_ctx.set_islands(islands.clone());
        }
        let signed_out = match field("identity") {
            Some(Value::Null) | None => true,
            Some(identity @ Value::Object(_)) => {
                viewer_ctx.set_user(identity.clone());
                false
            }
            Some(_) => return fail("identity must be an [identity] row or null".to_string()),
        };
        let allowed = match action {
            PersistOperation::Read => {
                let site = ReadSite { program_step: false, client_step: ReadSite::of(step).client_step };
                match read_gate(Some(&policies), entity, site) {
                    ReadScope::Refused(_) => false,
                    ReadScope::Unscoped => true,
                    ReadScope::Scoped(policy) => {
                        let mut rows = vec![row];
                        let viewer_ctx = match self.step_held_read_ctx(step, &[policy.value()], &viewer_ctx) {
                            Ok(bound) => bound,
                            Err(fault) => return fail(fault.to_string()),
                        };
                        if let Err(fault) = apply_read_access(&mut rows, Some(&policy), None, &viewer_ctx, entity) {
                            return fail(fault.to_string());
                        }
                        !rows.is_empty()
                    }
                }
            }
            write => {
                // A null identity asks for the signed-out viewer: EXEC-FIELD-4 decides before its predicate, so the
                // question is never the program's own step, whichever step asks.
                let actor = WriteActor {
                    program_step: false,
                    seed_writer: false,
                    unbound: signed_out,
                    roster: self.keeps_roster(),
                    exempt_anonymous: false,
                };
                let (data, existing) = match write {
                    PersistOperation::Create => (row, Existing::Absent),
                    PersistOperation::Update => (Value::object(ValueMap::default()), Existing::Check(&row)),
                    _ => (Value::Null, Existing::Check(&row)),
                };
                let held_rules = crate::entity_access::held_rules_of(&policies, write);
                let mut rules = crate::entity_access::directives_of(&policies, write);
                rules.extend(&held_rules);
                let viewer_ctx = match self.step_held_read_ctx(step, &rules, &viewer_ctx) {
                    Ok(bound) => bound,
                    Err(fault) => return fail(fault.to_string()),
                };
                let asked = WritePlan { policies: Some(&policies), entity, op: write, data: &data, existing, actor, mode: WriteMode::Ask };
                match plan_write(asked, &viewer_ctx) {
                    Ok(_) => true,
                    Err(Denied::Access(_)) => false,
                    Err(unanswered @ (Denied::Unjudged(_) | Denied::Missing(_) | Denied::Derived(_))) => {
                        return fail(unanswered.into_message())
                    }
                }
            }
        };
        EffectResult::executed_with_value(
            effect.clone(),
            Value::object(ValueMap::from_iter([(
                "allowed".into(),
                Value::Bool(allowed),
            )])),
        )
    }

}

impl crate::kernel::Turn<'_> {
    /// `random-bytes`: `count` bytes of host CSPRNG output as base64url, or why none were drawn.
    fn draw_random_bytes(&self, bytes: &Value) -> Result<String, String> {
        let count = match bytes.as_int() {
            Some(n) if (1.0..=RANDOM_BYTES_MAX).contains(&(n as f64)) => n as u32,
            _ => {
                return Err(format!(
                    "random-bytes: the byte count must be an integer from 1 to {RANDOM_BYTES_MAX}, got {}",
                    bytes.to_string_value()
                ))
            }
        };
        let io = self.step_io();
        // A seeded kernel draws these bytes from its one draw stream, journaled as the sealed draws are; unseeded they stay OS entropy.
        let drawn = if io.draws_seeded() {
            io.sealed("random-bytes", &[Value::Number(f64::from(count))], &mut |entropy| {
                let mut raw = vec![0u8; count as usize];
                rand_chacha::rand_core::RngCore::fill_bytes(&mut <rand_chacha::ChaCha20Rng as rand_chacha::rand_core::SeedableRng>::from_seed(entropy), &mut raw);
                Value::String(codec::base64url_encode(&raw).into())
            })
            .and_then(|out| match out {
                Value::String(text) => codec::base64url_decode(&text),
                other => Err(format!("random-bytes: the journaled draw is not text: {}", other.to_string_value())),
            })
        } else {
            io.random(count)
        };
        drawn.map(|raw| codec::base64url_encode(&raw))
    }

    /// Run `random-bytes`, `credential-status`, `credential-forget` or `credential-connect` through one journaled ask.
    pub(super) fn run_host_effect(&self, effect: &Effect, ctx: &BindingContext) -> EffectResult {
        let principal = ServiceCaller::of_user(&ctx.user).map(|caller| caller.principal);
        match effect {
            Effect::RandomBytes { bytes, key, .. } => {
                let drawn = self.draw_random_bytes(bytes);
                let (field, text) = match &drawn {
                    Ok(value) => ("value", value),
                    Err(message) => ("error", message),
                };
                let mut payload = ValueMap::from_iter([(field.into(), Value::String(text.clone().into()))]);
                if let Some(key) = key {
                    payload.insert("key".into(), key.clone());
                }
                match drawn {
                    Ok(_) => EffectResult::executed_with_value(effect.clone(), Value::object(payload)),
                    Err(message) => {
                        let mut result = EffectResult::failed(effect.clone(), &message);
                        result.return_value = key.is_some().then(|| Value::object(payload));
                        result
                    }
                }
            }
            Effect::CredentialStatus { credential, .. }
            | Effect::CredentialForget { credential, .. } => {
                let status = matches!(effect, Effect::CredentialStatus { .. });
                let head = if status {
                    "credential-status"
                } else {
                    "credential-forget"
                };
                if !status || !matches!(credential, Value::Object(_)) {
                    if principal.is_none() {
                        return EffectResult::failed(
                            effect.clone(),
                            &format!("{head}: nobody is signed in"),
                        );
                    }
                    if !matches!(credential, Value::String(_)) {
                        return EffectResult::failed(
                            effect.clone(),
                            &format!("{head}: the credential must be a secret knob's name"),
                        );
                    }
                }
                let slot =
                    match orbital_core_base::http_wire::parse_credential_status_slot(credential) {
                        Ok(slot) => slot,
                        Err(error) => {
                            return EffectResult::failed(effect.clone(), &error.message())
                        }
                    };
                let principal = match slot.scope {
                    orbital_core_base::http_wire::SecretScope::App => None,
                    orbital_core_base::http_wire::SecretScope::User => match principal.as_deref() {
                        Some(principal) => Some(principal),
                        None => {
                            return EffectResult::failed(
                                effect.clone(),
                                &format!("{head}: nobody is signed in"),
                            )
                        }
                    },
                };
                let answer = if status {
                    self.step_io().credential_status(&slot.name, principal)
                } else {
                    self.step_io()
                        .credential_forget(&slot.name, principal)
                        .map(|()| crate::credential_admin::CredentialStanding::of(false))
                };
                match answer {
                    Ok(standing) => EffectResult::executed_with_value(
                        effect.clone(),
                        Value::object(ValueMap::from_iter([
                            ("connected".into(), Value::Bool(standing.connected)),
                            (
                                "label".into(),
                                Value::String(standing.label.unwrap_or_default().into()),
                            ),
                        ])),
                    ),
                    Err(message) => EffectResult::failed(effect.clone(), &message),
                }
            }
            Effect::CredentialConnect { request, .. } => {
                let failure = |failure: crate::credential_admin::ConnectFailure| {
                    http_failure(effect, &failure.message, Some(failure.kind.as_str()))
                };
                match crate::credential_admin::CredentialGrant::from_request(request, principal.as_deref())
                    .and_then(|grant| self.step_io().credential_connect(grant))
                {
                    Ok(standing) => EffectResult::executed_with_value(
                        effect.clone(),
                        Value::object(ValueMap::from_iter([
                            ("connected".into(), Value::Bool(standing.connected)),
                            ("label".into(), Value::String(standing.label.unwrap_or_default().into())),
                        ])),
                    ),
                    Err(error) => failure(error),
                }
            }
            Effect::CredentialAdmin { op, request, .. } => match (if self.kernel().os_grants_of(self.caller_position().0.as_deref()).credentials_allow(orbital_core_base::os_grants::CredentialKind::Admin) {
                Ok(())
            } else {
                Err(format!(
                    "{}: the program declares no `credentials: [admin]` grant",
                    op.name()
                ))
            })
            .and_then(|()| crate::credential_admin::ask(&self.step_io(), *op, request))
            .and_then(|reply| self.with_declared(*op, reply))
            {
                Ok(reply) => EffectResult::executed_with_value(effect.clone(), reply),
                Err(message) => http_failure(effect, &message, None),
            },
            other => EffectResult::noop(other.clone(), "not a host effect"),
        }
    }

    /// Run an `os/<op>` effect through one journaled ask. A streaming op needs a key, so `cancel-call` can end it.
    pub(super) fn run_os(&self, effect: &Effect, ctx: &BindingContext) -> EffectResult {
        let Effect::Os { op, args, key, .. } = effect else {
            return EffectResult::noop(effect.clone(), "not an os effect");
        };
        let key = match key
            .as_ref()
            .map(orbital_core_base::effect_types::call_key_text)
            .transpose()
        {
            Ok(key) => key,
            Err(error) => {
                return os_failure(
                    effect,
                    &OsError::new(OsErrorKind::Invalid, error.to_string()),
                )
            }
        };
        if op.is_stream() && *op != orbital_core_base::os::OsOp::StdinRead && key.is_none() {
            return os_failure(
                effect,
                &OsError::new(
                    OsErrorKind::Invalid,
                    format!("{}: a stream needs a key", op.name()),
                ),
            );
        }
        let shaped = |failed: bool, payload: Value| super::keyed(crate::resumable::CompletionKind::Os, failed, payload, key);
        let caller = ServiceCaller::of_user(&ctx.user).filter(|_| names_a_user_credential(*op, args));
        let principal = caller.as_ref().map(|caller| caller.principal.as_str());
        let (orbital, _) = self.caller_position();
        let host_key = key.map(|key| self.kernel().io.host_key_in(self.naming_session().as_deref(), &self.scratch(), key));
        let host_key = host_key.as_deref();
        #[cfg(feature = "wire-drivers")]
        let outcome = self
            .mem_os(*op, args, orbital.as_deref())
            .or_else(|| self.kernel_os(*op, args, orbital.as_deref(), host_key))
            .or_else(|| self.ffi_os(*op, args, host_key, principal, orbital.as_deref()))
            .or_else(|| self.gpu_os(*op, args, host_key, principal, orbital.as_deref()))
            .or_else(|| self.tls_os(*op, args, host_key, principal, orbital.as_deref()))
            .unwrap_or_else(|| self.step_io().os(*op, args, host_key, principal, orbital.as_deref()));
        #[cfg(not(feature = "wire-drivers"))]
        let outcome = if let Some(outcome) = self.mem_os(*op, args, orbital.as_deref()) {
            outcome
        } else if let Some(outcome) = self.kernel_os(*op, args, orbital.as_deref(), host_key) {
            outcome
        } else if let Some(outcome) = self.ffi_os(*op, args, host_key, principal, orbital.as_deref()) {
            outcome
        } else if let Some(outcome) = self.gpu_os(*op, args, host_key, principal, orbital.as_deref()) {
            outcome
        } else if op.is_kernel_owned() {
            Err(OsError::new(OsErrorKind::Unsupported, format!("{}: TLS is not built into this kernel", op.name())))
        } else {
            self.step_io().os(*op, args, host_key, principal, orbital.as_deref())
        };
        #[cfg(feature = "wire-drivers")]
        self.note_socket_ownership(*op, args, host_key, &outcome);
        match outcome {
            Ok(payload) => EffectResult::executed_with_value(effect.clone(), shaped(false, payload)),
            Err(error) => {
                self.kernel().grants.denials.note(&error);
                let mut result = os_failure(effect, &error);
                result.return_value = result.return_value.take().map(|failure| shaped(true, failure));
                result
            }
        }
    }

    /// Run a `browser/prompt` or `browser/embed`: one journaled ask to the host's on-device model or embedder. The
    /// payload echoes the key (absent unkeyed); a failure names its kind (`unconfigured`, `unavailable`, `failed`).
    pub(super) fn run_on_device_model(&self, effect: &Effect, key: Option<&str>) -> EffectResult {
        use super::resumable::{ModelFailure, ModelFailureKind};
        let failed = |failure: ModelFailure| {
            let mut result = EffectResult::failed(effect.clone(), &failure.message);
            result.return_value = Some(keyed(key, Value::object(ValueMap::from_iter([
                ("error".into(), Value::String(failure.message.into())),
                (
                    "kind".into(),
                    Value::String(failure.kind.as_str().to_string().into()),
                ),
                            ]))));
            result
        };
        let refuse = |message: String| failed(ModelFailure::new(ModelFailureKind::Failed, message));
        match effect {
            Effect::BrowserPrompt { text, schema, .. } => {
                let (Value::String(text), Value::String(schema)) = (text, schema) else {
                    return refuse(
                        "browser/prompt: the text and the response schema must be text".to_string(),
                    );
                };
                match self.step_io().prompt(text, schema, key) {
                    Ok(reply) => EffectResult::executed_with_value(
                        effect.clone(),
                        keyed(key, Value::object(ValueMap::from_iter([
                            ("reply".into(), Value::String(reply.into())),
                                                    ]))),
                    ),
                    Err(failure) => failed(failure),
                }
            }
            Effect::BrowserEmbed { texts, .. } => {
                let Value::Array(items) = texts else {
                    return refuse("browser/embed: the texts must be a list of text".to_string());
                };
                let Some(texts) = items
                    .view()
                    .iter()
                    .map(|t| t.as_str().map(str::to_string))
                    .collect::<Option<Vec<String>>>()
                else {
                    return refuse("browser/embed: the texts must be a list of text".to_string());
                };
                if texts.is_empty() {
                    return EffectResult::executed_with_value(
                        effect.clone(),
                        keyed(key, Value::object(ValueMap::from_iter([
                            ("embeddings".into(), Value::Array(Vec::new().into())),
                                                    ]))),
                    );
                }
                match self.step_io().embed(&texts, key) {
                    Ok(vectors) => EffectResult::executed_with_value(
                        effect.clone(),
                        keyed(key, Value::object(ValueMap::from_iter([
                            (
                                "embeddings".into(),
                                Value::Array(
                                    vectors
                                        .into_iter()
                                        .map(|v| {
                                            Value::Array(v.into_iter().map(Value::Number).collect())
                                        })
                                        .collect(),
                                ),
                            ),
                                                    ]))),
                    ),
                    Err(failure) => failed(failure),
                }
            }
            _ => EffectResult::noop(effect.clone(), "not an on-device model effect"),
        }
    }

    /// A `browser/tab-<op>` effect: the request is validated here; the kernel has no tab driver, so a valid one fails
    /// until a std atom shapes the results of the raw tab asks the host answers.
    pub(super) fn run_browser_tab(&self, effect: &Effect) -> EffectResult {
        use orbital_core_base::tab_call::{parse_tab_call, WatchScope};
        let Effect::BrowserTab { op, request, key, .. } = effect else {
            return EffectResult::noop(effect.clone(), "not a browser tab effect");
        };
        let key = match key.as_ref().map(orbital_core_base::effect_types::call_key_text).transpose() {
            Ok(key) => key.map(str::to_string),
            Err(error) => return EffectResult::failed(effect.clone(), &error.to_string()),
        };
        let (caller_orbital, caller_trait) = self.caller_position();
        let inputs = self.kernel().external_inputs();
        let scope = WatchScope {
            caller_orbital: caller_orbital.as_deref(),
            caller_trait: &caller_trait,
            inputs: &inputs,
        };
        match parse_tab_call(*op, request, Some(&scope), key.as_deref()) {
            Ok(_) => EffectResult::failed(effect.clone(), "browser/tab-*: the kernel has no tab driver"),
            Err(message) => EffectResult::failed(effect.clone(), &message),
        }
    }

    /// Run a `browser/page-facts`: one journaled ask, answered flat, every fact not asked for at its default.
    pub(super) fn run_page_facts(&self, effect: &Effect) -> EffectResult {
        let Effect::BrowserPageFacts { fields, key, .. } = effect else {
            return EffectResult::noop(effect.clone(), "not a page-facts effect");
        };
        let key = key.as_ref().and_then(Value::as_str).map(str::to_string);
        let failed = |message: &str| {
            let mut result = EffectResult::failed(effect.clone(), message);
            if let Some(key) = &key {
                result.return_value = Some(Value::object(ValueMap::from_iter([
                    ("error".into(), Value::String(message.to_string().into())),
                    ("key".into(), Value::String(key.clone().into())),
                ])));
            }
            result
        };
        let fields = match page_fact_fields(fields) {
            Ok(fields) => fields,
            Err(message) => return failed(&message),
        };
        match self.step_io().page_facts(&fields) {
            Ok(facts) => {
                use orbital_core_base::ir::effects::PageFactField;
                let live = facts.available;
                let pick = |field: PageFactField| live && fields.contains(&field);
                let mut payload = ValueMap::from_iter([
                    ("available".into(), Value::Bool(live)),
                    (
                        "hostname".into(),
                        Value::String(if pick(PageFactField::Hostname) {
                            facts.hostname.into()
                        } else {
                            String::new().into()
                        }),
                    ),
                    (
                        "referrer".into(),
                        Value::String(if pick(PageFactField::Referrer) {
                            facts.referrer.into()
                        } else {
                            String::new().into()
                        }),
                    ),
                    (
                        "screenWidth".into(),
                        match facts.screen_width {
                            Some(width) if pick(PageFactField::ScreenWidth) => Value::Number(width),
                            _ => Value::Null,
                        },
                    ),
                    (
                        "href".into(),
                        Value::String(if pick(PageFactField::Href) {
                            facts.href.into()
                        } else {
                            String::new().into()
                        }),
                    ),
                ]);
                if let Some(key) = &key {
                    payload.insert("key".into(), Value::string(key.clone()));
                }
                EffectResult::executed_with_value(effect.clone(), Value::object(payload))
            }
            Err(message) => failed(&message),
        }
    }
}

/// Whether an `os/` ask names a `scope: user` credential, the one case it carries the viewer's id.
fn names_a_user_credential(op: orbital_core_base::os::OsOp, args: &[Value]) -> bool {
    use orbital_core_base::os::{OsOp, SegmentScope};
    let (OsOp::Send, Some(Value::Array(segments))) = (op, args.get(1)) else {
        return false;
    };
    segments.view().iter().any(|segment| {
        matches!(&*segment, Value::Object(fields) if matches!(fields.get("scope"),
            Some(Value::String(scope)) if SegmentScope::from_name(scope.as_str()) == Some(SegmentScope::User)))
    })
}

/// `value` with the call's `key` added when the call had one; an unkeyed call's payload has no `key`.
fn keyed(key: Option<&str>, mut value: Value) -> Value {
    if let (Value::Object(fields), Some(key)) = (&mut value, key) {
        fields.insert("key".into(), Value::string(key.to_string()));
    }
    value
}
