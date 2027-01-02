//! `env NAME` as a config value (`{"$env": "NAME"}` in the IR): it is allowed on a string knob of a program that holds
//! the `env:` grant for NAME, and the kernel replaces it with the variable's value when the program is opened.

use super::EnvSnapshot;
use crate::schema::{OrbitalSchema, SExpression, TraitReference};

#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

pub const CONFIG_ENV_KEY: &str = "$env";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigEnvCode {
    Ungranted,
    Unset,
    Unresolved,
}

impl ConfigEnvCode {
    pub fn as_str(self) -> &'static str {
        match self {
            ConfigEnvCode::Ungranted => "ORB_CONFIG_ENV_UNGRANTED",
            ConfigEnvCode::Unset => "ORB_CONFIG_ENV_UNSET",
            ConfigEnvCode::Unresolved => "ORB_CONFIG_ENV_UNRESOLVED",
        }
    }
}

impl core::fmt::Display for ConfigEnvCode {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigEnvFinding {
    pub code: ConfigEnvCode,
    pub orbital: String,
    pub trait_name: String,
    pub knob: String,
    pub variable: String,
}

impl core::fmt::Display for ConfigEnvFinding {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let why = match self.code {
            ConfigEnvCode::Ungranted => "the program holds no env: grant for the variable",
            ConfigEnvCode::Unresolved => "the trait could not be read back after resolving",
            ConfigEnvCode::Unset => "the variable is unset",
        };
        write!(
            f,
            "{}: knob {} of trait {} in orbital {} reads env {}: {why}",
            self.code, self.knob, self.trait_name, self.orbital, self.variable
        )
    }
}

/// Whether `value` writes a `{"$env": …}` record anywhere, read without writing it (G-ORBITAL-CORE-376).
fn holds_env_value<T: serde::Serialize + ?Sized>(value: &T) -> Result<bool, crate::serde_walk::WalkError> {
    let mut found = false;
    crate::serde_walk::walk(value, &mut |step| found |= step == crate::serde_walk::Step::Key(CONFIG_ENV_KEY))?;
    Ok(found)
}

/// The variable a value names, when the value is exactly `{"$env": "NAME"}`.
pub fn is_env_value(value: &SExpression) -> Option<&str> {
    let object = value.as_object()?;
    if object.len() != 1 {
        return None;
    }
    object.get(CONFIG_ENV_KEY)?.as_str()
}

/// `ORB_CONFIG_ENV_UNGRANTED` findings of a finished program.
pub fn config_env_findings(schema: &OrbitalSchema) -> Vec<ConfigEnvFinding> {
    let mut out = Vec::new();
    for orbital in &schema.orbitals {
        let grants = schema.orbital_os_grants(orbital);
        for trait_ref in &orbital.traits {
            let TraitReference::Inline(trait_def) = trait_ref else {
                continue;
            };
            for (knob, field) in trait_def.config.iter().flatten() {
                let Some(variable) = field.default.as_ref().and_then(is_env_value) else {
                    continue;
                };
                let finding = |code| ConfigEnvFinding {
                    code,
                    orbital: orbital.name.clone(),
                    trait_name: trait_def.name.clone(),
                    knob: knob.clone(),
                    variable: variable.to_string(),
                };
                if !grants.env.iter().any(|granted| granted == variable) {
                    out.push(finding(ConfigEnvCode::Ungranted));
                }
            }
        }
    }
    out
}

/// Check `schema`, then replace every `{"$env": NAME}` config value with NAME's value in `env`; the first finding
/// refuses, an unset NAME as `ORB_CONFIG_ENV_UNSET`. Nothing is defaulted.
pub fn resolve_config_env(schema: &mut OrbitalSchema, env: &EnvSnapshot) -> Result<(), ConfigEnvFinding> {
    if let Some(first) = config_env_findings(schema).into_iter().next() {
        return Err(first);
    }
    for orbital in &mut schema.orbitals {
        for trait_ref in &mut orbital.traits {
            let TraitReference::Inline(trait_def) = trait_ref else {
                continue;
            };
            let held = holds_env_value(&**trait_def).map_err(|error| ConfigEnvFinding { code: ConfigEnvCode::Unresolved, orbital: orbital.name.clone(), trait_name: trait_def.name.clone(), knob: String::new(), variable: error.to_string() })?;
            if !held {
                continue;
            }
            let unresolved = |error: serde_json::Error| ConfigEnvFinding { code: ConfigEnvCode::Unresolved, orbital: orbital.name.clone(), trait_name: trait_def.name.clone(), knob: String::new(), variable: error.to_string() };
            let body: SExpression = serde_json::to_value(&**trait_def).and_then(|v| crate::json_value::from_json_value(&v)).map_err(unresolved)?;
            match resolve_body(&body, env) {
                Ok(None) => {}
                Ok(Some(resolved)) => {
                    crate::machine_facts::note_taken();
                    let rebuilt = serde_json::to_value(&resolved).and_then(|v| crate::json_value::from_json_value(&v)).map_err(unresolved)?;
                    *std::sync::Arc::make_mut(trait_def) = rebuilt;
                }
                Err(variable) => {
                    let knob = trait_def
                        .config
                        .iter()
                        .flatten()
                        .find(|(_, field)| field.default.as_ref().and_then(is_env_value) == Some(variable.as_str()))
                        .map(|(knob, _)| knob.clone())
                        .unwrap_or_default();
                    return Err(ConfigEnvFinding { code: ConfigEnvCode::Unset, orbital: orbital.name.clone(), trait_name: trait_def.name.clone(), knob, variable });
                }
            }
        }
    }
    Ok(())
}

/// `expr` with every `{"$env": NAME}` inside it replaced by NAME's value; `None` when it holds none, the unset
/// name when one is missing.
fn resolve_body(expr: &SExpression, env: &EnvSnapshot) -> Result<Option<SExpression>, String> {
    if let Some(variable) = is_env_value(expr) {
        return match env.get(variable) {
            Some(value) => Ok(Some(SExpression::string(value.to_string()))),
            None => Err(variable.to_string()),
        };
    }
    match expr {
        SExpression::Array(items) => {
            let mut out: Option<Vec<SExpression>> = None;
            for (index, item) in items.iter().enumerate() {
                if let Some(changed) = resolve_body(item, env)? {
                    out.get_or_insert_with(|| items.iter().cloned().collect())[index] = changed;
                }
            }
            Ok(out.map(|items| SExpression::Array(items.into())))
        }
        SExpression::Object(fields) => {
            let mut out = None;
            for (key, value) in fields.iter() {
                if let Some(changed) = resolve_body(value, env)? {
                    let object: &mut crate::schema::sexpr::SObject = out.get_or_insert_with(|| (**fields).clone());
                    object.insert(key.clone(), changed);
                }
            }
            Ok(out.map(|fields| SExpression::Object(fields.into())))
        }
        _ => Ok(None),
    }
}
