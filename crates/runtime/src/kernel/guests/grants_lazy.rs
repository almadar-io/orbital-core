//! A guest's grants, preparation, environment and lazy programs.

#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::*;

/// The os grants `program/open { grants }` passes: the record an os-grants value is, where an `fs` or `exec` entry that is a
/// record with an `anchor` is an anchored entry (`{ anchor: "exe" }`, `{ anchor: "cwd", glob, modes }`), read as a header's
/// anchored entry is and held to the opener's by the same `covers` check.
pub(super) fn passed_grants(asked: Option<&Value>) -> Result<OsGrants, String> {
    let mut json = asked.map_or_else(|| serde_json::json!({}), value_to_json);
    if let Some(fields) = json.as_object_mut() {
        let mut anchored = serde_json::Map::new();
        for kind in ["fs", "exec"] {
            let Some(entries) = fields.get_mut(kind).and_then(serde_json::Value::as_array_mut) else {
                continue;
            };
            let (moved, kept): (Vec<_>, Vec<_>) = entries.drain(..).partition(|entry| entry.as_object().is_some_and(|record| record.contains_key("anchor")));
            *entries = kept;
            if !moved.is_empty() {
                anchored.insert(kind.to_string(), serde_json::Value::Array(moved));
            }
        }
        if !anchored.is_empty() {
            if let Some(held) = fields.get_mut("anchored").and_then(serde_json::Value::as_object_mut) {
                for (kind, moved) in anchored {
                    match held.get_mut(&kind).and_then(serde_json::Value::as_array_mut) {
                        Some(entries) => entries.extend(moved.as_array().cloned().unwrap_or_default()),
                        None => {
                            held.insert(kind, moved);
                        }
                    }
                }
            } else {
                fields.insert("anchored".to_string(), serde_json::Value::Object(anchored));
            }
        }
    }
    from_json_value(&json).map_err(|e| e.to_string())
}

pub(super) fn withhold_grants(grants: &mut OsGrants, withhold: &[GuestWithhold]) {
    if withhold.contains(&GuestWithhold::Listen) {
        for net in grants.net.iter_mut() {
            net.kinds
                .retain(|kind| *kind != orbital_core_base::os_grants::NetKind::Listen);
        }
        grants.net.retain(|net| !net.kinds.is_empty());
    }
    if withhold.contains(&GuestWithhold::SelfSignal) {
        grants
            .sys
            .retain(|kind| *kind != orbital_core_base::os_grants::SysKind::SelfSignal);
    }
}

impl GuestPrepare {
    /// The one way a guest keeps its declared grants and egress unnarrowed: `declared`, live, under an opener holding
    /// `kernel: guest [declared]` (owner 2026-11-09).
    fn keeps_declared_whole(&self) -> bool {
        self.keep_declared && self.live && self.opener_held.as_ref().is_some_and(|held| held.kernel_allows(KernelKind::Declared, None))
    }

    pub(super) fn apply(&self, schema: &mut OrbitalSchema) {
        if self.mock {
            unbind_stores(schema);
        }
        if self.apply_grants {
            self.apply_grants(schema);
        }
        if let (Some(held), false) = (&self.opener_egress, self.keeps_declared_whole()) {
            narrow_program_egress(schema, held);
        }
        if !self.withhold.is_empty() {
            if let Some(grants) = schema.os_grants.as_mut() {
                withhold_grants(grants, &self.withhold);
            }
            for orbital in schema.orbitals.iter_mut() {
                if let Some(grants) = orbital.os_grants.as_mut() {
                    withhold_grants(grants, &self.withhold);
                }
            }
        }
    }

    fn apply_grants(&self, schema: &mut OrbitalSchema) {
        // A guest holds the grants it was passed and, with `declared`, its own declared grants, each narrowed to the
        // opener's, whole when the opener holds `kernel: guest [declared]` and the guest is live: none when neither was
        // asked, even under a host.
        let passed = self.granted.as_ref().zip(self.opener_held.as_ref()).map(|(passed, held)| narrow(held, passed));
        match (self.keep_declared, &self.opener_held) {
            (true, Some(_)) if self.keeps_declared_whole() => {
                schema.os_grants = Some(union(&passed.unwrap_or_default(), &schema.os_grants.clone().unwrap_or_default()));
            }
            (true, Some(held)) => narrow_program_grants(schema, held, &passed.unwrap_or_default()),
            _ => {
                schema.os_grants = passed;
                schema
                    .orbitals
                    .iter_mut()
                    .for_each(|orbital| orbital.os_grants = None);
            }
        }
    }
}

impl GuestLazy {
    pub(super) fn program(
        &self,
        file: &str,
    ) -> Result<OrbitalSchema, crate::effects::executor::SubstrateFailure> {
        if let Some(program) = self.read.lock().get(file) {
            return Ok(program.clone());
        }
        let carried_none = || {
            crate::agent_ports::guest_failure(
                orbital_core_base::os::OsErrorKind::NotFound,
                format!("the guest carries no lazy program `{file}`"),
            )
        };
        let mut program = match &self.from {
            LazyFrom::None => return Err(carried_none()),
            LazyFrom::Carried(programs) => programs.get(file).cloned().ok_or_else(carried_none)?,
            LazyFrom::Behavior(hosting, behavior, split_pages) => hosting.lazy_program(behavior, file, *split_pages)?,
            LazyFrom::Beside(hosting, program) => {
                let beside = match program.rsplit_once('/') {
                    Some((dir, _)) => format!("{dir}/{file}"),
                    None => file.to_string(),
                };
                hosting.read_program(&beside)?.0
            }
        };
        self.prepare.apply(&mut program);
        self.read.lock().insert(file.to_string(), program.clone());
        Ok(program)
    }
}

impl GuestLazy {
    fn held(&self, held: &mut orbital_core_base::held::HeldBytes) -> Result<(), serde_json::Error> {
        if let LazyFrom::Carried(programs) = &self.from {
            for (file, program) in programs {
                held.raw(file.capacity() as u64);
                held.serialized(program)?;
            }
        }
        for (file, program) in self.read.lock().iter() {
            held.raw(file.capacity() as u64);
            held.serialized(program)?;
        }
        Ok(())
    }
}

impl GuestSession {
    /// The lazy programs this guest carries or has read (EXEC-COST-2).
    pub(crate) fn held_lazy(&self, held: &mut orbital_core_base::held::HeldBytes) -> Result<(), serde_json::Error> {
        self.lazy.held(held)
    }
}

impl LazySource for GuestLazySource {
    fn read(&self, file: &str) -> Result<LazyProgram, String> {
        self.0
            .program(file)
            .map(|schema| LazyProgram { schema })
            .map_err(|failure| failure.message)
    }
}

impl LocalGuestEnv {
    pub(super) fn of(env: &[(String, Option<String>)]) -> Self {
        Self(
            env.iter()
                .filter_map(|(name, value)| Some((name.clone(), value.clone()?)))
                .collect(),
        )
    }
}

impl crate::resumable::DirectOs for LocalGuestEnv {
    fn ask(
        &self,
        request: crate::resumable::IoRequest,
        _site: Option<crate::resumable::CallSite>,
    ) -> Option<crate::resumable::IoAnswer> {
        use orbital_core_base::os::OsOp;
        let crate::resumable::IoRequest::Os { op, args, .. } = request else {
            return None;
        };
        let mut fields = ValueMap::default();
        match op {
            OsOp::Getenv => {
                let name = args.first().and_then(Value::as_str)?;
                if let Some(value) = self.0.get(name) {
                    fields.insert("value".into(), Value::string(value.clone()));
                }
            }
            OsOp::Environ => {
                fields.insert(
                    "names".into(),
                    Value::array(
                        self.0
                            .keys()
                            .cloned()
                            .map(Value::string)
                            .collect::<Vec<_>>(),
                    ),
                );
            }
            _ => return None,
        }
        Some(crate::resumable::IoAnswer::Os(Ok(
            Value::object(fields).into()
        )))
    }
}

/// `page` (and every trait it embeds) is now the guest's viewed page: the ledger holds exactly those traits.
/// A guest opened with mocked integrations binds no store driver: every row it reads or writes is its own (EXEC-STORE-4).
/// A mocked guest keeps every row in its own store: its entities name no store, and the orbitals they named as their
/// stores are not opened, so a driver's knobs (its `env` host, its pool) ask nothing of a guest that holds no grant
/// (G-CROSS-1205).
fn unbind_stores(schema: &mut OrbitalSchema) {
    let mut drivers: std::collections::HashSet<String> = schema.store.take().into_iter().map(|s| s.to_string()).collect();
    for orbital in schema.orbitals.iter_mut() {
        for entity in orbital.entity_refs_mut() {
            if let orbital_core_base::schema::types::EntityRef::Inline(def) = entity {
                drivers.extend(def.store.take());
            }
        }
    }
    schema.orbitals.retain(|orbital| !drivers.contains(&orbital.name));
}

/// An `env` entry needs grants of the opener that cover its name.
pub(super) fn check_open_env(env: &[(String, Option<String>)], opener_held: Option<&OsGrants>) -> Result<(), AgentPortFailure> {
    if env.is_empty() {
        return Ok(());
    }
    let held = opener_held.ok_or_else(|| {
        failure("program/open: `env` needs the guest grant `declared` or `grants`")
    })?;
    if let Some((name, _)) = env.iter().find(|(name, _)| !open_refusals(held, None, &[name.as_str()]).is_empty()) {
        return Err(failure(format!(
            "program/open: `env` names {name}, which the opener holds no grant for"
        )));
    }
    Ok(())
}

/// Whether the guest gets the program port: asked outright, or declared by its program and held by its opener.
pub(super) fn gets_program_port(schema: &OrbitalSchema, give_program: bool, program_if_declared: bool, opener_held: Option<&OsGrants>) -> Result<bool, AgentPortFailure> {
    let declares_program = schema.os_grants.as_ref().is_some_and(|grants| grants.kernel_allows(KernelKind::Program, None));
    if program_if_declared && declares_program && !opener_held.is_some_and(|held| held.kernel_allows(KernelKind::Program, None)) {
        return Err(guest_refusal(
            orbital_core_base::os::OsErrorKind::Denied,
            "program/open: the guest declares `kernel: guest [program]`, which needs the opener's grant kernel: { \"guest\": [spawn, program] }",
        ));
    }
    Ok(give_program || (program_if_declared && declares_program))
}

/// Where the opened guest reads its lazy programs.
pub(super) fn lazy_from(
    schema: &OrbitalSchema,
    carried: Option<std::collections::HashMap<String, OrbitalSchema>>,
    lazy_behavior: Option<(String, bool)>,
    opened_from: Option<String>,
    hosting: Option<&Arc<dyn super::guest_hosting::GuestHosting>>,
) -> Result<LazyFrom, AgentPortFailure> {
    Ok(match (carried, lazy_behavior, hosting) {
        (Some(programs), _, _) => LazyFrom::Carried(programs),
        (None, Some((behavior, split_pages)), Some(hosting)) => LazyFrom::Behavior(Arc::clone(hosting), behavior, split_pages),
        (None, Some((behavior, _)), None) => {
            return Err(guest_refusal(
                orbital_core_base::os::OsErrorKind::Unsupported,
                format!("program/open: `lazySource` names `{behavior}`, but this host offers no guest hosting to read its lazy programs"),
            ))
        }
        (None, None, Some(hosting)) if opened_from.is_some() && schema.lazy_pages.as_ref().is_some_and(|pages| !pages.is_empty()) => {
            LazyFrom::Beside(Arc::clone(hosting), opened_from.unwrap_or_default())
        }
        (None, None, _) => LazyFrom::None,
    })
}
