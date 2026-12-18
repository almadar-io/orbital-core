//! The commands of `clock/submit` on one kernel's deadline table (EXEC-METAL-9, EXEC-TICK-9). Each acts through the one
//! table the declared deadline ticks use and keeps no timer of its own: an armed event is a row of that table, due at its
//! instant, and the host is told its instant as it is told any deadline's.

use super::proc_submit::ProcFailure;
use super::*;
use orbital_core_base::operator_options::{ClockSubmitArm, ClockSubmitCancel};
use orbital_core_base::os_grants::ClockKind;

fn record<const N: usize>(fields: [(&str, Value); N]) -> Value {
    Value::object(fields.into_iter().map(|(key, value)| (key.into(), value)).collect::<ValueMap>())
}

/// One command of a `clock/submit` list, read and checked.
#[derive(Debug, Clone)]
pub(crate) enum ClockCommand {
    Arm { key: String, at: f64, trait_name: String, event: String },
    Cancel { key: String },
}

impl ClockCommand {
    /// The clock kind the command needs a grant for.
    pub(crate) fn kind(&self) -> ClockKind {
        match self {
            ClockCommand::Arm { .. } => ClockKind::Arm,
            ClockCommand::Cancel { .. } => ClockKind::Cancel,
        }
    }

    /// The command a list entry names, and the guest it names (`None`: the asking kernel).
    pub(crate) fn read(command: &Value) -> Result<(ClockCommand, Option<String>), String> {
        let (name, body) = command
            .as_object()
            .filter(|object| object.len() == 1)
            .and_then(|object| object.get_index(0))
            .ok_or_else(|| "a command is a record with exactly one key".to_string())?;
        let body = Some(body);
        let refused = |error: orbital_core_base::operator_options::OptionError| error.to_string();
        Ok(match name.as_str() {
            "arm" => {
                let read = ClockSubmitArm::read(body).map_err(refused)?;
                if !read.at.is_finite() {
                    return Err("arm: `at` is the epoch millisecond to fire at".to_string());
                }
                (ClockCommand::Arm { key: read.key, at: read.at, trait_name: read.r#trait, event: read.event }, read.guest)
            }
            "cancel" => {
                let read = ClockSubmitCancel::read(body).map_err(refused)?;
                (ClockCommand::Cancel { key: read.key }, read.guest)
            }
            other => return Err(format!("`{other}` is not a command; arm and cancel are")),
        })
    }
}

impl RuntimeKernel {
    /// Run one `clock/submit` command on this kernel's deadline table, held by `session` (the process that asks; `None`
    /// the program's). Grants are the caller's to check.
    pub(crate) fn clock_command(&self, command: &ClockCommand, session: Option<&str>) -> Result<Value, ProcFailure> {
        match command {
            ClockCommand::Arm { key, at, trait_name, event } => {
                if !self.program().trait_definitions.contains_key(trait_name.as_str()) {
                    return Err(ProcFailure::new("not-found", format!("arm: no trait {trait_name}")));
                }
                let replaced = self.arm_event(session, key, trait_name, event, *at).map_err(|message| ProcFailure::new("invalid", format!("arm: {message}")))?;
                Ok(record([("armed", Value::string(key.as_str())), ("replaced", Value::Bool(replaced))]))
            }
            ClockCommand::Cancel { key } => {
                if self.cancel_event(key) {
                    Ok(record([("cancelled", Value::string(key.as_str()))]))
                } else {
                    Err(ProcFailure::new("not-found", format!("cancel: no deadline armed under {key}")))
                }
            }
        }
    }
}
