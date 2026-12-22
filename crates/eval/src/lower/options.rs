//! Option and emit-config helpers shared by the effect lowerings.

use super::*;

// Where each argument of an effect sits in its source tuple: lowering and `paired_children` both read these.

pub(super) const NAVIGATE_PARAMS_AT: usize = 1;
pub(super) const NAVIGATE_OPTIONS_AT: usize = 2;
/// The options object after the one subject of `random-bytes`, `browser/page-facts`, `browser/embed` and the tab asks.
pub(super) const SUBJECT_OPTIONS_AT: usize = 1;
pub(super) const PROMPT_OPTIONS_AT: usize = 2;

pub(super) fn option_field<'a>(options: Option<&'a SExpression>, name: &str) -> Option<&'a SExpression> {
    match options {
        Some(SExpression::Object(fields)) => fields.get(name),
        _ => None,
    }
}

/// The data argument and the trailing `{ emit }` object of `persist`.
pub(super) fn persist_layout(args: &[SExpression]) -> (Option<&SExpression>, Option<&SObject>) {
    let mut data_end = args.len();
    let mut envelope: Option<&SObject> = None;
    if args.len() > 3 {
        if let Some(SExpression::Object(obj)) = args.last() {
            if obj.contains_key("emit") {
                envelope = Some(obj);
                data_end -= 1;
            }
        }
    }
    let data = if data_end > 2 { args.get(data_end - 1) } else { None };
    (data, envelope)
}

/// The payload argument and the trailing `{ emit, key }` object of `call-service`.
pub(super) fn call_service_layout(args: &[SExpression]) -> (Option<&SExpression>, Option<&SObject>) {
    let mut args_end = args.len();
    let mut envelope: Option<&SObject> = None;
    if args.len() > 3 {
        if let Some(SExpression::Object(obj)) = args.last() {
            if obj.contains_key("emit") || obj.contains_key("key") {
                envelope = Some(obj);
                args_end -= 1;
            }
        }
    }
    let payload = if args_end > 2 { args.get(args_end - 1) } else { None };
    (payload, envelope)
}

/// The watcher's own argument and the `{ emit }` object after the fixed arguments of a watch or a device ask.
pub(super) fn watch_layout(tail: &[SExpression]) -> (Option<&SExpression>, Option<&SObject>) {
    match tail {
        [] => (None, None),
        [SExpression::Object(obj)] if obj.contains_key("emit") => (None, Some(obj)),
        [only] => (Some(only), None),
        [first, SExpression::Object(obj), ..] => (Some(first), Some(obj)),
        [first, ..] => (Some(first), None),
    }
}

/// The form of a `fetch`'s arguments after the entity.
#[derive(Clone, Copy)]
pub(super) enum FetchArgs<'a> {
    Options(&'a SObject),
    Id(&'a SExpression),
    Positional,
}

pub(super) fn fetch_layout(args: &[SExpression]) -> FetchArgs<'_> {
    match args.get(1) {
        Some(SExpression::Object(options)) => FetchArgs::Options(options),
        Some(id @ SExpression::String(s)) if s.starts_with('@') && s.contains('.') && s.ends_with("id") => {
            FetchArgs::Id(id)
        }
        _ => FetchArgs::Positional,
    }
}

/// The filter, order and limit of a positional `fetch`.
pub(super) fn fetch_positional(args: &[SExpression]) -> [Option<&SExpression>; 3] {
    [args.get(1), args.get(2), args.get(3)]
}

impl NodeLowerer {
    /// The one options object a camera host ask takes: `{ facing, … emit }`.
    pub(super) fn camera_options<'a>(
        &self,
        op_name: &str,
        args: &'a [SExpression],
    ) -> Result<&'a orbital_core_base::schema::sexpr::SObject, LowerError> {
        match args {
            [SExpression::Object(options)] => Ok(options),
            _ => Err(LowerError::InvalidSExpr(format!(
                "{op_name} takes one options object: {{ facing, emit }}"
            ))),
        }
    }

    /// The `facing` of a camera host ask: `"user"` or `"environment"` as a literal, or an expression that evaluates to one.
    pub(super) fn camera_facing(
        &self,
        op_name: &str,
        options: &orbital_core_base::schema::sexpr::SObject,
    ) -> Result<OirExpr, LowerError> {
        let Some(facing) = options.get("facing") else {
            return Err(LowerError::InvalidSExpr(format!(
                "{op_name} requires facing: \"user\" or \"environment\""
            )));
        };
        let resolved = self.resolve_sexpr(facing)?;
        if let OirExpr::String { value } = &resolved {
            if value != "user" && value != "environment" {
                return Err(LowerError::InvalidSExpr(format!(
                    "{op_name} facing \"{value}\" is not one of user environment"
                )));
            }
        }
        Ok(resolved)
    }

    /// Extract the `emit:` config from an options object, if present.
    ///
    /// The stream key is spelled `onMessage`, as the runtime routes it. All four keys (with `cancelled`) are optional; the
    /// validator enforces which ones are allowed per operator.
    ///
    /// Returns `None` if no `emit:` key is present, so the caller stores
    /// `emit: None` on the OIR and the field is skipped in serialization.
    pub(super) fn extract_emit_config(
        &self,
        obj: &orbital_core_base::schema::sexpr::SObject,
    ) -> Result<Option<OirEmitConfig>, LowerError> {
        let emit_entry = match obj.get("emit") {
            Some(SExpression::Object(inner)) => inner,
            Some(SExpression::Null) | None => return Ok(None),
            Some(other) => {
                return Err(LowerError::InvalidSExpr(format!(
                    "emit: must be an object, got {:?}",
                    other
                )));
            }
        };

        let read_str = |key: &str| -> Result<Option<String>, LowerError> {
            match emit_entry.get(key) {
                None | Some(SExpression::Null) => Ok(None),
                Some(SExpression::String(s)) => Ok(Some(s.clone().into_inner())),
                Some(other) => Err(LowerError::InvalidSExpr(format!(
                    "emit.{} must be a string event name, got {:?}",
                    key, other
                ))),
            }
        };

        let on_message = read_str("onMessage")?;

        let cfg = OirEmitConfig {
            success: read_str("success")?,
            failure: read_str("failure")?,
            on_message,
            cancelled: read_str("cancelled")?,
        };

        if cfg.is_empty() {
            Ok(None)
        } else {
            Ok(Some(cfg))
        }
    }

    /// Split the trailing args of an `os/watch-*` effect into (options, emit).
    ///
    /// `os/watch-files`, `-process`, `-port`, `-http` take a positional
    /// second arg that is the watcher's own options (glob options,
    /// subcommand, protocol, method). This helper distinguishes:
    /// - `[]`                          → (None, None)
    /// - `[optsObj_with_emit]`         → (None, Some(cfg))
    /// - `[optsObj_without_emit]`      → (Some(opts), None)
    /// - `[positional, emitObj]`       → (Some(positional), Some(cfg))
    pub(super) fn split_watch_trailing(
        &self,
        tail: &[SExpression],
    ) -> Result<(Option<OirExpr>, Option<OirEmitConfig>), LowerError> {
        let (positional, options) = watch_layout(tail);
        let positional = positional.map(|arg| self.resolve_sexpr(arg)).transpose()?;
        let emit_cfg = match options {
            Some(obj) => self.extract_emit_config(obj)?,
            None => None,
        };
        Ok((positional, emit_cfg))
    }

    /// Extract emit config from a single trailing options object for
    /// `os/watch-*` effects that take no positional secondary args
    /// (cron, signal, env).
    /// The `key` and `emit` of a keyed call's trailing options object.
    pub(super) fn resolve_keyed_options(
        &self,
        options: Option<&SExpression>,
    ) -> Result<(Option<OirExpr>, Option<OirEmitConfig>), LowerError> {
        let Some(SExpression::Object(options)) = options else {
            return Ok((None, None));
        };
        let key = match options.get("key") {
            None | Some(SExpression::Null) => None,
            Some(k) => Some(self.resolve_sexpr(k)?),
        };
        Ok((key, self.extract_emit_config(options)?))
    }

    pub(super) fn extract_watch_only_emit(
        &self,
        tail: &[SExpression],
    ) -> Result<Option<OirEmitConfig>, LowerError> {
        if tail.is_empty() {
            return Ok(None);
        }
        if let SExpression::Object(obj) = &tail[0] {
            return self.extract_emit_config(obj);
        }
        Ok(None)
    }

    /// `what` names the operator + argument slot (e.g. "(emit …) argument 1 —
    /// the event name") so a resolve-stage failure is actionable instead of a
    /// bare "Expected string" with no context (T-RESOLVE-OPAQUE).
    pub(super) fn sexpr_as_str(
        &self,
        sexpr: &SExpression,
        what: &str,
    ) -> Result<String, LowerError> {
        match sexpr {
            SExpression::String(s) => Ok(s.clone().into_inner()),
            other => {
                let shape = match other {
                    SExpression::Object(_) => "an object",
                    SExpression::Array(_) => "a list",
                    SExpression::Number(_) => "a number",
                    SExpression::Bool(_) => "a boolean",
                    SExpression::Null => "null",
                    SExpression::String(_) => unreachable!(),
                };
                Err(LowerError::InvalidSExpr(format!(
                    "{what} must be a string, got {shape}"
                )))
            }
        }
    }
}
