//! `program/inputs { guest }`: what a hosted guest was given and denied.

#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::*;
use crate::kernel::session_grant::Act;

/// `program/inputs { guest, schedule: true }`: the schedule a served guest ran, as `schedule: [{ mailbox, kind, what, process }]`,
/// one entry per mailbox message started, in order: the owner kernel's mailbox (`program`, `scheduler-<n>`), the
/// message's kind (`dispatch`, `deliver`, `tick`, `completion`, `call`, `continue`, `due-tick`, `tick-pass`,
/// `end-session`), what it names (`<trait>:<event>`, a completion's `<kind>:<key>`, ...) and the process that ran it
/// (`program`, `session:<id>`, `<trait>#<row>`, as the recorded schedule spells it).
fn with_served_schedule(mut answer: Value, session: &GuestSession) -> Result<Value, AgentPortFailure> {
    let Some(passed) = session.kernel.owner_pool().record.passed() else {
        return Err(failure("program/inputs: `schedule` reads the schedule a served guest ran; this guest was not opened with program/open { serve: true }"));
    };
    let points = passed
        .iter()
        .filter_map(|point| match &point.step {
            super::schedule::PointStep::Message { kind, what, process } => {
                let what = match what {
                    Some(what) => what.as_str(),
                    None => "",
                };
                Some(Value::record([("mailbox", Value::string(point.mailbox.as_str())), ("kind", Value::string(*kind)), ("what", Value::string(what)), ("process", Value::string(process.as_str()))]))
            }
            super::schedule::PointStep::Named(_) => None,
        })
        .collect::<Vec<_>>();
    if let Value::Object(fields) = &mut answer {
        fields.insert("schedule".into(), Value::array(points));
    }
    Ok(answer)
}

impl crate::kernel::Turn<'_> {
    /// The opener may read this guest's declared values, and the guest has a host to read them from.
    fn declared_reader<'a>(
        &self,
        session: &'a GuestSession,
    ) -> Result<&'a Arc<dyn super::guest_hosting::GuestHost>, AgentPortFailure> {
        let held = self.may_spawn_guest("program/inputs")?;
        if !held.kernel_allows(KernelKind::Declared, None) {
            return Err(guest_refusal(
                orbital_core_base::os::OsErrorKind::Denied,
                "program/inputs: reading a guest's environment, credentials or denials needs the grant kernel: { guest: [declared] }".to_string(),
            ));
        }
        session
            .host
            .as_ref()
            .ok_or_else(|| failure("program/inputs: this guest has no host to hold them"))
    }

    /// `program/inputs { guest, … }`: the guest's own inputs and runtime reads.
    pub(in crate::kernel) fn inputs_of_guest(
        &self,
        args: &[Value],
        handle: &Value,
    ) -> Result<Value, AgentPortFailure> {
        let session = self.guest(handle, "program/inputs")?;
        let guest = session.kernel.clone();
        let asked = |key: &str| match args.first() {
            Some(Value::Object(map)) => map
                .get(key)
                .filter(|value| !matches!(value, Value::Null))
                .cloned(),
            _ => None,
        };
        let (environment, credentials, denials) =
            (asked("environment"), asked("credentials"), asked("denials"));
        let schedule = asked("schedule");
        let own: Vec<Value> = args
            .iter()
            .enumerate()
            .map(|(at, arg)| match arg {
                Value::Object(map) if at == 0 => {
                    let mut rest = map.clone();
                    rest.shift_remove("guest");
                    rest.shift_remove("environment");
                    rest.shift_remove("credentials");
                    rest.shift_remove("denials");
                    rest.shift_remove("schedule");
                    Value::Object(rest)
                }
                other => other.clone(),
            })
            .collect();
        let (own, viewer) = super::agent_ports::inputs_session(&own)?;
        self.may_name_at_guest_door("program/inputs", viewer.as_deref(), Act::Read)?;
        let reflection = orbital_core_base::agent_ports::plan_inputs(
            &own,
            &guest.external_inputs(),
            &guest.readable_entities(),
            None,
            "",
        )?;
        // What is read of the guest's processes is read in the owning process's turn, the asking turn parked on it; the
        // program's facts, its host's and the scheduler's record are not theirs.
        let reads = orbital_core_base::agent_ports::inputs_reads(&own).map_err(AgentPortFailure::plain)?;
        if reads.trace.is_some() {
            self.may_read_traces_here("program/inputs")?;
        }
        let mut answer = if reads == Default::default() {
            reflection
        } else {
            self.guest_work(
                "program/inputs",
                args,
                Box::new(move |done| {
                    let done = owed(done);
                    in_owner(&guest, viewer.as_deref(), move |turn| done(turn.with_runtime_reads(reflection, &own).map_err(guest_failed)));
                }),
            )?
        };
        if let Some(asked) = environment {
            answer = self.with_guest_environment(answer, &session, &asked)?;
        }
        if let Some(asked) = credentials {
            answer = self.with_guest_credentials(answer, &session, &asked)?;
        }
        if flag_option(denials.as_ref(), "program/inputs", "denials", failure)? == Some(true) {
            answer = self.with_guest_denials(answer, &session)?;
        }
        if flag_option(schedule.as_ref(), "program/inputs", "schedule", failure)? == Some(true) {
            answer = with_served_schedule(answer, &session)?;
        }
        Ok(answer)
    }

    /// `answer` with the credentials the guest's program names: each masked, or the value of the one named.
    fn with_guest_credentials(
        &self,
        answer: Value,
        session: &GuestSession,
        asked: &Value,
    ) -> Result<Value, AgentPortFailure> {
        let host = self.declared_reader(session)?;
        let mut declared = std::collections::BTreeSet::new();
        let mut computed = std::collections::BTreeSet::new();
        for schema in session.kernel.program().schemas.values() {
            for orbital in &schema.orbitals {
                for reference in &orbital.traits {
                    let orbital_core_base::schema::types::TraitReference::Inline(definition) =
                        reference
                    else {
                        computed.insert(format!(
                            "{}.{}",
                            orbital.name,
                            reference.trait_name().unwrap_or_default()
                        ));
                        continue;
                    };
                    let value = serde_json::to_value(definition)
                        .map_err(|error| failure(format!("program/inputs: {error}")))?;
                    let (named, slots) =
                        orbital_core_base::secrets::declared_credentials_in(&value);
                    declared.extend(named);
                    computed.extend(
                        slots
                            .into_iter()
                            .map(|slot| format!("{}.{}", orbital.name, slot)),
                    );
                }
            }
        }
        let read = |name: &str| {
            host.credential_of(name)
                .map_err(|error| failure(format!("program/inputs: reading the credential {name}: {error}")))
        };
        let credentials = match asked {
            Value::Bool(true) => Value::array(
                declared
                    .iter()
                    .map(|name| Ok(masked_entry(name, read(name)?)))
                    .collect::<Result<Vec<Value>, AgentPortFailure>>()?,
            ),
            Value::String(name) if declared.contains(name.as_str()) => Value::record([
                ("name", Value::string(name.to_string())),
                (
                    "value",
                    read(name)?.map_or(Value::Null, Value::string),
                ),
            ]),
            Value::String(name) => {
                return Err(guest_refusal(
                    orbital_core_base::os::OsErrorKind::Denied,
                    format!(
                        "program/inputs: the guest's program does not name the credential {}",
                        name.as_str()
                    ),
                ))
            }
            _ => {
                return Err(failure(
                    "program/inputs: `credentials` is true or a credential's name",
                ))
            }
        };
        let mut fields = fields_of(answer);
        fields.insert("credentials".into(), credentials);
        fields.insert(
            "computedCredentials".into(),
            Value::array(
                computed
                    .into_iter()
                    .map(Value::string)
                    .collect::<Vec<Value>>(),
            ),
        );
        Ok(Value::object(fields))
    }

    /// `answer` with every `denied` answer the guest was given, the ones its program handled included.
    fn with_guest_denials(
        &self,
        answer: Value,
        session: &GuestSession,
    ) -> Result<Value, AgentPortFailure> {
        let host = self.declared_reader(session)?;
        let mut merged = session.kernel.grants.denials.entries();
        for (message, count) in host.deferred_denials() {
            match merged.iter_mut().find(|(seen, _)| *seen == message) {
                Some((_, total)) => *total += count,
                None => merged.push((message, count)),
            }
        }
        let denials = merged
            .into_iter()
            .map(|(message, count)| {
                Value::record([
                    ("message", Value::string(message)),
                    ("count", Value::Number(count as f64)),
                ])
            })
            .collect::<Vec<Value>>();
        let mut fields = fields_of(answer);
        fields.insert("denials".into(), Value::array(denials));
        Ok(Value::object(fields))
    }

    /// `answer` with what the guest really holds (`grants`) and its environment: every declared variable masked, or the
    /// value of the one named. Only an opener holding `kernel: { guest: [declared] }` may read it.
    fn with_guest_environment(
        &self,
        answer: Value,
        session: &GuestSession,
        asked: &Value,
    ) -> Result<Value, AgentPortFailure> {
        let host = self.declared_reader(session)?;
        let declared = session.kernel.program().os_grants.declared();
        let environment =
            match asked {
                Value::Bool(true) => Value::array(
                    declared
                        .env
                        .iter()
                        .map(|name| masked_entry(name, host.environment_of(name)))
                        .collect::<Vec<Value>>(),
                ),
                Value::String(name) if declared.env.iter().any(|n| n.as_str() == name.as_str()) => {
                    Value::record([
                        ("name", Value::string(name.to_string())),
                        (
                            "value",
                            host.environment_of(name).map_or(Value::Null, Value::string),
                        ),
                    ])
                }
                Value::String(name) => return Err(guest_refusal(
                    orbital_core_base::os::OsErrorKind::Denied,
                    format!(
                        "program/inputs: the guest does not declare the environment variable {}",
                        name.as_str()
                    ),
                )),
                _ => {
                    return Err(failure(
                        "program/inputs: `environment` is true or a variable's name",
                    ))
                }
            };
        let grants = serialized("the guest's grants", &declared)?;
        let mut fields = fields_of(answer);
        fields.insert("environment".into(), environment);
        fields.insert("grants".into(), grants);
        Ok(Value::object(fields))
    }
}

fn fields_of(answer: Value) -> ValueMap {
    match answer {
        Value::Object(map) => (*map).clone(),
        _ => ValueMap::default(),
    }
}

/// `{ name, set, tail }`: whether `value` is held and, past 8 characters, its last 4.
fn masked_entry(name: &str, value: Option<String>) -> Value {
    let tail: String = match &value {
        Some(text) if text.chars().count() > 8 => {
            text.chars().skip(text.chars().count() - 4).collect()
        }
        _ => String::new(),
    };
    Value::record([
        ("name", Value::string(name.to_string())),
        ("set", Value::Bool(value.is_some())),
        ("tail", Value::string(tail)),
    ])
}
