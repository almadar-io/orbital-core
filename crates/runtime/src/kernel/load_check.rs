//! The program check at registration (EXEC-LOAD-3): one walk over a program, before any of it is loaded, finds what a
//! step would otherwise find each time it runs. It checks structure, as BEAM's loader does, not types: every effect
//! parses, every call head exists with an operand count the operator table allows, every entity's row shape builds,
//! every declared shape written as text reads, every field default fits its field, and every literal record handed to
//! a closed record parameter has exactly its fields, and every trait's machine marks an initial state.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::*;
use crate::config::LoadCheck;
use orbital_core_base::identity::schema_id_faults;
use orbital_core_base::ir::types::{declared_alias_shape, field_shape, DeclaredShape};
use orbital_core_base::language::registry::{OperatorTypeRef, OperatorTypeRefKind};
use orbital_core_base::schema::types::{ListenDefinition, PayloadField};
use orbital_core_base::signature::{Actual, CallBindings, Mode, Signature};
use orbital_core_base::validation_report::ValidationJsonError;
use orbital_core_eval::evaluator::operators::{arg_types, get_operator};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};

/// An effect the step cannot read: it would be skipped without a word (G-ORBITAL-CORE-169).
pub const EFFECT_UNPARSEABLE: &str = "ORB_LOAD_EFFECT_UNPARSEABLE";
/// A call head no installed operator answers, where the evaluator refuses it (a namespaced head, bare `concat`) or an
/// effect position, where nothing else could run it.
pub const HEAD_UNKNOWN: &str = "ORB_LOAD_HEAD_UNKNOWN";
/// A call whose operand count falls outside the operator's declared `minArity`/`maxArity`.
pub const ARITY: &str = "ORB_LOAD_ARITY";
/// An entity (or a program type an entity may name) whose row shape cannot be built, so its rows cannot be checked.
pub const ROW_SHAPE: &str = "ORB_LOAD_ROW_SHAPE";
/// A shape operand that is not a string literal, or declared-shape text that is not a type (G-ORBITAL-CORE-235).
pub const SHAPE_TEXT: &str = "ORB_LOAD_SHAPE_TEXT";
/// A field default that does not fit its field's type (G-ORBITAL-CORE-214).
pub const DEFAULT_MISFIT: &str = "ORB_LOAD_DEFAULT_MISFIT";
/// A literal record handed to a closed record parameter with a field missing, undeclared or outside a closed set.
pub const OPTION_SHAPE: &str = "ORB_LOAD_OPTION_SHAPE";
/// An orbital, trait or emit id without its kind's prefix. Refuses the program whatever `LoadCheck` says.
pub const ID_MALFORMED: &str = "ORB_LOAD_ID_MALFORMED";
/// A trait whose machine marks no initial state. Refuses the program whatever `LoadCheck` says.
pub const NO_INITIAL_STATE: &str = "ORB_LOAD_NO_INITIAL_STATE";

/// The findings' own namespace, off by default: a sweep turns it on with
/// `ALMADAR_LOG_LEVELS=almadar:runtime:load-check=debug`.
pub const LOG_NS: &str = "almadar:runtime:load-check";

/// A program refused at registration: its name and every finding of its check, in program order.
#[derive(Debug, Clone)]
pub struct LoadRefusal {
    pub program: String,
    pub findings: Vec<ValidationJsonError>,
}

impl std::fmt::Display for LoadRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self.findings.len();
        write!(f, "program '{}' refused at load: {count} finding{}", self.program, if count == 1 { "" } else { "s" })?;
        for finding in &self.findings {
            write!(f, "; {} at {}: {}", finding.code, finding.path, finding.message)?;
        }
        Ok(())
    }
}

fn id_findings(schema: &OrbitalSchema) -> Vec<ValidationJsonError> {
    schema_id_faults(schema)
        .into_iter()
        .map(|(path, fault)| finding(ID_MALFORMED, path, fault.to_string(), None, None))
        .collect()
}

/// Linking has inlined every bound body, and a reference resolves to an inline definition of the same program, so the
/// inline definitions are every definition registration holds.
fn initial_state_findings(schema: &OrbitalSchema) -> Vec<ValidationJsonError> {
    let mut findings = Vec::new();
    for orbital in &schema.orbitals {
        for trait_ref in &orbital.traits {
            let TraitReference::Inline(def) = trait_ref else { continue };
            if orbital_core_eval::state_machine::core::StateMachineCore::get_trait_initial_state(def).is_none() {
                findings.push(finding(
                    NO_INITIAL_STATE,
                    format!("{}.{}", orbital.name, def.name),
                    format!("trait {} of orbital {} marks no initial state", def.name, orbital.name),
                    None,
                    None,
                ));
            }
        }
    }
    findings
}

fn finding(code: &str, path: String, message: String, entity: Option<String>, field: Option<String>) -> ValidationJsonError {
    ValidationJsonError {
        code: code.to_string(),
        path,
        message,
        suggestion: None,
        fix_guidance: None,
        expected_shape: None,
        valid_values: None,
        line: None,
        column: None,
        end_line: None,
        end_column: None,
        approximate: false,
        needs_install: None,
        entity,
        field,
    }
}

/// What this kernel's registrations found: the findings of every check so far, and the last check's wall time.
#[derive(Default)]
pub(super) struct LoadTally {
    findings: AtomicU64,
    micros: AtomicU64,
}

impl RuntimeKernel {
    /// The check at load of `schema`, as `KernelConfig::load_check` says: off, reported (counted, logged at debug in
    /// [`LOG_NS`], the program registers) or enforced (a program with a finding is refused and nothing of it is loaded).
    pub(super) fn check_at_load(&self, schema: &OrbitalSchema) -> Result<(), KernelError> {
        let mut refused = id_findings(schema);
        refused.extend(initial_state_findings(schema));
        if !refused.is_empty() {
            return Err(KernelError::LoadRefused(Box::new(LoadRefusal { program: schema.name.clone(), findings: refused })));
        }
        let mode = self.config.load_check;
        if mode == LoadCheck::Off {
            return Ok(());
        }
        let started = clock_ns();
        let findings = check(schema);
        let micros = clock_ns().saturating_sub(started) / 1_000;
        self.registry.load_tally.micros.store(micros, Ordering::Relaxed);
        self.registry.load_tally.findings.fetch_add(findings.len() as u64, Ordering::Relaxed);
        for finding in &findings {
            tracing::debug!(
                target: LOG_NS,
                program = %schema.name,
                code = %finding.code,
                path = %finding.path,
                entity = ?finding.entity,
                field = ?finding.field,
                finding = %finding.message,
                "load-check finding"
            );
        }
        if mode == LoadCheck::Enforce && !findings.is_empty() {
            return Err(KernelError::LoadRefused(Box::new(LoadRefusal { program: schema.name.clone(), findings })));
        }
        Ok(())
    }

    /// `tables_fact` rows: the findings of every check at load so far, and the last check's microseconds.
    pub(super) fn load_check_tables(&self) -> [(&'static str, usize); 2] {
        let read = |counter: &AtomicU64| usize::try_from(counter.load(Ordering::Relaxed)).unwrap_or(usize::MAX);
        [
            ("loadCheckFindings", read(&self.registry.load_tally.findings)),
            ("loadCheckMicros", read(&self.registry.load_tally.micros)),
        ]
    }
}

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
fn clock_ns() -> u64 {
    orbital_core_base::time_util::monotonic_ns()
}

#[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
fn clock_ns() -> u64 {
    0
}

/// Every finding of `schema`'s check at load, in program order: a function of the program and the installed operator
/// table alone, which registers nothing. One pass; what it allocates is its findings, the parsed effect `parse_effect`
/// builds for each leaf effect, and the field list of each literal record checked against a closed parameter.
pub fn check(schema: &OrbitalSchema) -> Vec<ValidationJsonError> {
    let mut walk = Walk { findings: Vec::new(), at: Vec::new(), table: orbital_core_base::language_data::operator_data().is_ok(), clean: HashSet::new() };
    if let Some(types) = &schema.types {
        walk.aliases(types);
    }
    let mut walked: HashSet<&str> = HashSet::new();
    for orbital in &schema.orbitals {
        walk.within(Seg::Key(orbital.name.as_str()), |walk| {
            if let Some(types) = &orbital.types {
                walk.aliases(types);
            }
            for entity in orbital.entity_refs() {
                if let EntityRef::Inline(def) = entity {
                    walk.entity(def);
                }
            }
            for trait_ref in &orbital.traits {
                if let TraitReference::Inline(def) = trait_ref {
                    if walked.insert(def.name.as_str()) {
                        walk.trait_definition(def);
                    }
                }
            }
            if let Some(listens) = &orbital.listens {
                walk.listens(listens);
            }
        });
    }
    walk.findings.extend(id_findings(schema));
    walk.findings.extend(initial_state_findings(schema));
    walk.findings
}

/// One step of the path to a finding: a name (an orbital, a trait, a record key) or a list position.
#[derive(Clone, Copy)]
enum Seg<'a> {
    Key(&'a str),
    Index(usize),
}

struct Walk<'a> {
    findings: Vec<ValidationJsonError>,
    at: Vec<Seg<'a>>,
    /// An operator table is installed: without one no head can be told unknown.
    table: bool,
    /// Shared expression and effect nodes whose reading found nothing, read once (G-ORBITAL-CORE-376): a node whose
    /// reading found something is read again wherever it is held, so each place is named.
    clean: HashSet<(usize, bool)>,
}

impl<'a> Walk<'a> {
    fn within(&mut self, seg: Seg<'a>, f: impl FnOnce(&mut Self)) {
        self.at.push(seg);
        f(self);
        self.at.pop();
    }

    fn path(&self) -> String {
        let mut path = String::new();
        for seg in &self.at {
            match seg {
                Seg::Key(key) => {
                    if !path.is_empty() {
                        path.push('.');
                    }
                    path.push_str(key);
                }
                Seg::Index(index) => {
                    let _ = write!(path, "[{index}]");
                }
            }
        }
        path
    }

    fn find(&mut self, code: &str, message: String) {
        self.find_on(code, None, None, message);
    }

    fn find_on(&mut self, code: &str, entity: Option<String>, field: Option<String>, message: String) {
        let path = self.path();
        self.findings.push(finding(code, path, message, entity, field));
    }

    fn aliases(&mut self, types: &'a std::collections::BTreeMap<String, Vec<PayloadField>>) {
        for (name, members) in types {
            if let Err(error) = declared_alias_shape(members) {
                self.within(Seg::Key("types"), |walk| {
                    walk.within(Seg::Key(name.as_str()), |walk| {
                        walk.find(ROW_SHAPE, format!("type {name} has {error}; a row that names it cannot be checked"));
                    });
                });
            }
        }
    }

    fn entity(&mut self, def: &'a EntityDefinition) {
        self.within(Seg::Key(def.name.as_str()), |walk| {
            if let Err(error) = orbital_core_base::ir::types::entity_row_type(def) {
                walk.find_on(
                    ROW_SHAPE,
                    Some(def.name.clone()),
                    error.path.first().cloned(),
                    format!("{} has {error}; its rows cannot be checked where they arrive (EXEC-EVAL-10)", def.name),
                );
            }
            for (index, field) in def.fields.iter().enumerate() {
                walk.within(Seg::Key("fields"), |walk| {
                    walk.within(Seg::Index(index), |walk| {
                        if let Some(message) = default_misfit(field) {
                            walk.find_on(DEFAULT_MISFIT, Some(def.name.clone()), field.name.clone(), message);
                        }
                        if let Some(derived) = &field.derived {
                            walk.within(Seg::Key("derived"), |walk| walk.expr(derived));
                        }
                    });
                });
            }
        });
    }

    fn trait_definition(&mut self, def: &'a TraitDefinition) {
        self.within(Seg::Key(def.name.as_str()), |walk| {
            for (index, transition) in def.state_machine.transitions.iter().enumerate() {
                walk.within(Seg::Key("transitions"), |walk| {
                    walk.within(Seg::Index(index), |walk| {
                        if let Some(guard) = &transition.guard {
                            walk.within(Seg::Key("guard"), |walk| walk.expr(guard));
                        }
                        if let Some(effects) = &transition.effects {
                            walk.effects(effects);
                        }
                    });
                });
            }
            for (index, tick) in def.ticks.iter().flatten().enumerate() {
                walk.within(Seg::Key("ticks"), |walk| {
                    walk.within(Seg::Index(index), |walk| {
                        if let Some(guard) = &tick.guard {
                            walk.within(Seg::Key("guard"), |walk| walk.expr(guard));
                        }
                        walk.effects(&tick.effects);
                    });
                });
            }
            for entity in def.data_entities.iter().flatten() {
                walk.entity(entity);
            }
            if let Some(listens) = &def.listens {
                walk.listens(listens);
            }
        });
    }

    fn listens(&mut self, listens: &'a [ListenDefinition]) {
        for (index, listen) in listens.iter().enumerate() {
            if let Some(mapping) = &listen.payload_mapping {
                self.within(Seg::Key("listens"), |walk| {
                    walk.within(Seg::Index(index), |walk| {
                        for (key, value) in mapping.iter() {
                            walk.within(Seg::Key(key.as_str()), |walk| walk.expr(value));
                        }
                    });
                });
            }
        }
    }

    fn effects(&mut self, effects: &'a [SExpression]) {
        self.within(Seg::Key("effects"), |walk| {
            for (index, effect) in effects.iter().enumerate() {
                walk.within(Seg::Index(index), |walk| walk.effect(effect));
            }
        });
    }

    /// An effect position, read as the step reads it (`exec_effect_expr`): `let`, `do`, `if` and `when` are control
    /// flow whose bodies are effects; a literal `null` is a declared no effect (the `(if c x null)` else arm), which
    /// the step and validate both accept; anything else is a leaf effect.
    fn effect(&mut self, effect: &'a SExpression) {
        self.once(effect, true, Self::effect_read);
    }

    fn effect_read(&mut self, effect: &'a SExpression) {
        if matches!(effect, SExpression::Null) {
            return;
        }
        if let SExpression::Array(items) = effect {
            if let Some(SExpression::String(head)) = items.first() {
                match head.as_str() {
                    "let" => {
                        if let Some(SExpression::Array(bindings)) = items.get(1) {
                            self.binding_pairs(bindings);
                        }
                        self.bodies(items, 2);
                        return;
                    }
                    "do" => {
                        self.bodies(items, 1);
                        return;
                    }
                    "if" | "when" => {
                        if let Some(condition) = items.get(1) {
                            self.within(Seg::Index(1), |walk| walk.expr(condition));
                        }
                        self.bodies(items, 2);
                        return;
                    }
                    _ => {}
                }
            }
        }
        self.leaf_effect(effect);
    }

    fn bodies(&mut self, items: &'a [SExpression], from: usize) {
        for (index, body) in items.iter().enumerate().skip(from) {
            self.within(Seg::Index(index), |walk| walk.effect(body));
        }
    }

    /// A `let`'s `[[name, value], …]`: each value is an expression (the step's and `LetOp`'s one reading). A binding
    /// that is not a `[name, value]` or `[name, value, shape]` pair, such as the flat `let [name value]`, is refused.
    fn binding_pairs(&mut self, bindings: &'a [SExpression]) {
        self.within(Seg::Index(1), |walk| {
            for (index, binding) in bindings.iter().enumerate() {
                walk.within(Seg::Index(index), |walk| match binding.as_array().map(|pair| pair.as_slice()) {
                    Some([SExpression::String(_), value]) | Some([SExpression::String(_), value, SExpression::String(_)]) => {
                        walk.within(Seg::Index(1), |walk| walk.expr(value));
                    }
                    _ => walk.find(EFFECT_UNPARSEABLE, "a `let` binding is a `[name, value]` pair inside the bindings list (`let [[name value]] body`); this one is not".to_string()),
                });
            }
        });
    }

    fn leaf_effect(&mut self, effect: &'a SExpression) {
        let parsed = match orbital_core_base::effect_types::parse_effect(effect) {
            Err(fault) => {
                self.find(EFFECT_UNPARSEABLE, format!("the effect cannot be read: {}: {fault}", fault.code()));
                return;
            }
            Ok(None) => {
                let what = match effect.operator() {
                    Some(head) => format!("`{head}` with these operands"),
                    None => "a value that is not a call".to_string(),
                };
                self.find(EFFECT_UNPARSEABLE, format!("{what} is not an effect the kernel can read; the step would skip it"));
                return;
            }
            Ok(Some(parsed)) => parsed,
        };
        if let SExpression::Array(items) = effect {
            if let Some(SExpression::String(head)) = items.first() {
                // The step's own reading of the trailing record: a `Custom` effect takes `emit`/`key` off one whose `emit`
                // parses; an `os/*` effect takes off a record of only `key`/`emit` (`split_envelope`).
                let options = match &parsed {
                    Effect::Custom { emit, .. } => emit.is_some(),
                    Effect::Os { args, .. } => args.len() + 1 < items.len(),
                    _ => false,
                };
                self.call(head.as_str(), items, Some(matches!(parsed, Effect::Custom { .. })), options);
            }
        }
    }

    /// An expression position, read as the evaluator reads it (`eval_node`): a list whose head is a string the
    /// dispatch table answers is a call; a namespaced head no table declares is refused; any other list is a literal
    /// whose items are evaluated; a record's values are evaluated.
    fn expr(&mut self, expr: &'a SExpression) {
        self.once(expr, false, Self::expr_read);
    }

    /// `read` over a node unless it is shared and an earlier reading of it (as an expression, or as an effect: `effect`)
    /// found nothing.
    fn once(&mut self, node: &'a SExpression, effect: bool, read: fn(&mut Self, &'a SExpression)) {
        let key = match node {
            SExpression::Array(items) if orbital_core_base::value::Shared::is_shared(items) => Some((orbital_core_base::value::Shared::as_ptr(items) as usize, effect)),
            SExpression::Object(fields) if orbital_core_base::value::Shared::is_shared(fields) => Some((orbital_core_base::value::Shared::as_ptr(fields) as usize, effect)),
            _ => None,
        };
        if key.is_some_and(|key| self.clean.contains(&key)) {
            return;
        }
        let before = self.findings.len();
        read(self, node);
        if let Some(key) = key.filter(|_| self.findings.len() == before) {
            self.clean.insert(key);
        }
    }

    fn expr_read(&mut self, expr: &'a SExpression) {
        match expr {
            SExpression::Array(items) => match items.first() {
                None => {}
                Some(SExpression::String(head)) => self.call(head.as_str(), items, None, false),
                Some(_) => {
                    for (index, item) in items.iter().enumerate() {
                        self.within(Seg::Index(index), |walk| walk.expr(item));
                    }
                }
            },
            SExpression::Object(fields) => {
                for (key, value) in fields.iter() {
                    self.within(Seg::Key(key.as_str()), |walk| walk.expr(value));
                }
            }
            _ => {}
        }
    }

    /// `items` headed by `op`: in an expression (`effect` is `None`) or as a leaf effect (`Some(custom)`, whether the
    /// step reads it as a `Custom` effect rather than one it names). `options`: the last operand is the effect's own
    /// options record, which the step takes `emit` and `key` off (`parse_effect`).
    fn call(&mut self, op: &'a str, items: &'a [SExpression], effect: Option<bool>, options: bool) {
        let operands = &items[1..];
        if effect.is_none() && op == "concat" {
            self.find(HEAD_UNKNOWN, "`concat` is ambiguous and no operator: write `str/concat` or `array/concat`".to_string());
            return;
        }
        let dispatched = get_operator(op);
        let declared = orbital_core_base::language::registry::try_get_operator(op);
        let signature = dispatched.as_ref().and_then(arg_types::declared_signature).or_else(|| declared.map(Signature::of));
        if let Some(bound) = signature.and_then(|signature| signature.arity_breach(operands)) {
            let side = if operands.len() < bound { "at least" } else { "at most" };
            self.find(ARITY, format!("`{op}` takes {side} {bound} operand(s); this call has {}", operands.len()));
        }
        if dispatched.is_none() && declared.is_none() {
            let unknown = self.table && !orbital_core_base::effect_types::is_known_head(op);
            match effect {
                Some(true) if unknown => {
                    self.find(HEAD_UNKNOWN, format!("`{op}` is no operator or effect the installed operator table declares"));
                    return;
                }
                Some(_) => {}
                None if unknown && op.contains('/') => {
                    self.find(HEAD_UNKNOWN, format!("`{op}` is no operator the installed operator table declares"));
                    return;
                }
                None => {
                    for (index, item) in items.iter().enumerate().skip(1) {
                        self.within(Seg::Index(index), |walk| walk.expr(item));
                    }
                    return;
                }
            }
        }
        let last = operands.len().wrapping_sub(1);
        for (index, operand) in operands.iter().enumerate() {
            self.within(Seg::Index(index + 1), |walk| match operand {
                SExpression::Object(fields) if options && index == last => {
                    walk.effect_options(op, signature.as_ref(), index, fields);
                }
                _ => walk.operand(op, signature.as_ref(), index, operand, effect.is_some()),
            });
        }
    }

    /// An effect's trailing options record: what remains once `emit` and `key` are taken off is, when anything
    /// remains, the operand the step hands the operator at `index`.
    fn effect_options(&mut self, op: &str, signature: Option<&Signature<'static>>, index: usize, fields: &'a orbital_core_base::schema::sexpr::SObject) {
        let rest = || fields.iter().filter(|(key, _)| key.as_str() != "emit" && key.as_str() != "key").map(|(key, value)| (key.as_str(), value));
        if let (Some(signature), Some(_)) = (signature, rest().next()) {
            if matches!(signature.formal(index), Some(OperatorTypeRef::Tagged(OperatorTypeRefKind::Object { .. }))) {
                self.literal_record(op, signature, index, rest());
            }
        }
        let declared = match signature.and_then(|signature| signature.formal(index)) {
            Some(OperatorTypeRef::Tagged(OperatorTypeRefKind::Object { fields, .. })) => Some(fields),
            _ => None,
        };
        for (key, value) in fields.iter() {
            let ty = declared.and_then(|declared| declared.get(key.as_str()));
            self.within(Seg::Key(key.as_str()), |walk| walk.value(value, ty, true));
        }
    }

    /// A value at a position the table declares `ty`. An effect's operands are resolved as data (`resolve_data`), where
    /// only a list headed by an operator is a call: there (`data`) a literal list at a declared list position is data,
    /// its items read by the item type. Anything else is an expression.
    fn value(&mut self, value: &'a SExpression, ty: Option<&'static OperatorTypeRef>, data: bool) {
        use OperatorTypeRefKind as K;
        match (value, ty) {
            (SExpression::Array(items), Some(OperatorTypeRef::Tagged(K::Array { of })))
                if data && !items.first().and_then(SExpression::as_str).is_some_and(|head| get_operator(head).is_some()) =>
            {
                for (index, item) in items.iter().enumerate() {
                    self.within(Seg::Index(index), |walk| walk.value(item, Some(&**of), data));
                }
            }
            (SExpression::Object(fields), Some(OperatorTypeRef::Tagged(K::Object { fields: declared, .. }))) => {
                for (key, item) in fields.iter() {
                    self.within(Seg::Key(key.as_str()), |walk| walk.value(item, declared.get(key.as_str()), data));
                }
            }
            _ => self.expr(value),
        }
    }

    /// Operand `index` of a call of `op`, by what the table declares at that position: a binding name and unevaluated
    /// syntax (a `let`'s bindings excepted) are not expressions, a shape is checked as one, a literal record at a closed
    /// record parameter is checked field by field; anything else is a value of its declared type (`data`: the call is
    /// a leaf effect, whose operands are resolved as data).
    fn operand(&mut self, op: &str, signature: Option<&Signature<'static>>, index: usize, operand: &'a SExpression, data: bool) {
        use OperatorTypeRefKind as K;
        match signature.and_then(|signature| signature.formal(index)) {
            Some(OperatorTypeRef::Tagged(K::Binding { .. })) => {}
            Some(OperatorTypeRef::Tagged(K::Shape)) => self.shape(op, operand),
            Some(OperatorTypeRef::Tagged(K::Sexpr { of: None })) => {
                if op == "let" && index == 0 {
                    if let Some(bindings) = operand.as_array() {
                        for (position, binding) in bindings.iter().enumerate() {
                            if let Some(value) = binding.as_array().and_then(|pair| pair.get(1)) {
                                self.within(Seg::Index(position), |walk| walk.within(Seg::Index(1), |walk| walk.expr(value)));
                            }
                        }
                    }
                }
            }
            formal @ Some(OperatorTypeRef::Tagged(K::Object { .. })) => {
                if let (SExpression::Object(fields), Some(signature)) = (operand, signature) {
                    self.literal_record(op, signature, index, fields.iter().map(|(key, value)| (key.as_str(), value)));
                }
                self.value(operand, formal, data);
            }
            formal => self.value(operand, formal, data),
        }
    }

    /// A shape operand (`as`, `json/parse`, `yaml/parse`, `xml/parse`, `tree/fold`): every reader takes it as a string
    /// literal, and one written as declared-shape text (`{…}`, what `orb resolve` records) must read as a type.
    fn shape(&mut self, op: &str, operand: &SExpression) {
        let SExpression::String(text) = operand else {
            self.find(
                SHAPE_TEXT,
                format!("`{op}` takes its type as a string literal (a type name or a declared shape); this operand is not one, so the call fails when it runs"),
            );
            return;
        };
        if !text.starts_with('{') {
            return;
        }
        match DeclaredShape::read(text) {
            Err(error) => self.find(SHAPE_TEXT, format!("`{op}`: the declared shape is not a type: {error}")),
            Ok(shape) => {
                if let Some(version) = shape.version.filter(|version| *version != 1) {
                    self.find(SHAPE_TEXT, format!("`{op}`: the declared shape is version {version}; this kernel reads version 1"));
                }
            }
        }
    }

    /// A literal record at a record parameter the table declares closed (`bind_shape_literal`, the checker's own field
    /// check, over what is known without evaluating: each field's name, and the text of a literal string).
    fn literal_record<'f>(
        &mut self,
        op: &str,
        signature: &Signature<'static>,
        index: usize,
        fields: impl Iterator<Item = (&'f str, &'f SExpression)>,
    ) {
        let actuals: Vec<(String, Actual<'_>)> = fields
            .map(|(key, value)| {
                let text = value.as_str().filter(|text| !text.starts_with('@')).map(str::to_string);
                (key.to_string(), Actual { known: None, text, texts: None, lambda: None })
            })
            .collect();
        if let Some(Err(mismatch)) = signature.bind_shape_literal(&mut CallBindings::new(), index, &actuals, Mode::Runtime) {
            self.find(OPTION_SHAPE, format!("`{op}` operand {}: {mismatch}", index + 1));
        }
    }
}

/// Why `field`'s declared default does not fit its type, when it does not: the same check a row of the entity meets
/// where it arrives (a field with no declared shape is the row shape's finding). A `@now` default is judged as the
/// instant a create stores for it, in the shape the field's type holds one.
fn default_misfit(field: &orbital_core_base::schema::types::FieldDefinition) -> Option<String> {
    field.default.as_ref()?;
    let ty = field_shape(field).ok()?;
    let value = if crate::entity_access::defaults_to_now(field) {
        crate::entity_access::StampShape::of(&field.field_type).value(0.0)
    } else {
        super::field_default(field)?
    };
    let (path, actual) = arg_types::misfit_of_declared(&value, &ty, &std::collections::BTreeMap::new())?;
    let at = if path.is_empty() { String::new() } else { format!(" at `{path}`") };
    Some(format!("the default is {actual}{at}, where the field is {}", arg_types::declared_text(&ty)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity_source::InMemoryEntityCache;
    use orbital_core_base::json_value::from_json_value;
    use serde_json::json;

    fn program(entity_fields: serde_json::Value, transitions: serde_json::Value) -> OrbitalSchema {
        from_json_value(&json!({
            "name": "Checked", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Main",
                "entity": { "name": "Note", "persistence": "runtime", "fields": entity_fields },
                "traits": [{ "name": "Flow", "linkedEntity": "Note", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": transitions
                } }]
            }]
        }))
        .unwrap()
    }

    fn id_only() -> serde_json::Value {
        json!([{ "name": "id", "type": "string" }])
    }

    fn go(effects: serde_json::Value) -> serde_json::Value {
        json!([{ "from": "idle", "to": "idle", "event": "GO", "effects": effects }])
    }

    fn codes(schema: &OrbitalSchema) -> Vec<String> {
        check(schema).into_iter().map(|finding| finding.code).collect()
    }

    #[test]
    fn a_malformed_schema_id_is_refused_at_load_and_a_well_formed_one_registers() {
        let named = |orbital: &str, traits: &str, event: &str| -> OrbitalSchema {
            from_json_value(&json!({
                "name": "Ids", "typeContractVersion": 1,
                "orbitals": [{
                    "name": "Main", "id": orbital,
                    "entity": { "name": "Note", "persistence": "runtime", "fields": id_only() },
                    "traits": [{ "name": "Flow", "id": traits, "linkedEntity": "Note", "emits": [{ "event": "DONE", "eventId": event }],
                        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }]
                }]
            }))
            .unwrap()
        };
        let kernel = RuntimeKernel::new(
            RuntimeEnvironment::Server,
            std::sync::Arc::new(InMemoryEntityCache::new()) as std::sync::Arc<dyn EntitySource>,
            Default::default(),
        );
        for bad in [named("orb-main", "trt_A", "evt_A"), named("orb_A", "flow-1", "evt_A"), named("orb_A", "trt_A", "DONE")] {
            let refused = kernel.register_schema(bad).expect_err("a malformed id is refused");
            assert!(
                matches!(&refused, KernelError::LoadRefused(refusal) if refusal.findings.len() == 1 && refusal.findings[0].code == ID_MALFORMED),
                "{refused}"
            );
        }
        kernel.register_schema(named("orb_A", "trt_A", "evt_A")).expect("well-formed ids register");
    }

    fn registered_with_states(states: serde_json::Value) -> Result<(), KernelError> {
        let schema: OrbitalSchema = from_json_value(&json!({
            "name": "Checked", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Main",
                "entity": { "name": "Note", "persistence": "runtime", "fields": id_only() },
                "traits": [{ "name": "Flow", "linkedEntity": "Note", "stateMachine": { "states": states, "transitions": [] } }]
            }]
        }))
        .unwrap();
        let config = crate::config::KernelConfig { load_check: LoadCheck::Off, ..Default::default() };
        RuntimeKernel::new(
            RuntimeEnvironment::Server,
            std::sync::Arc::new(InMemoryEntityCache::new()) as std::sync::Arc<dyn EntitySource>,
            config,
        )
        .register_schema(schema)
    }

    #[test]
    fn a_trait_with_no_marked_initial_state_is_refused_at_load() {
        let refused = registered_with_states(json!([{ "name": "idle" }])).expect_err("an unmarked machine is refused");
        assert!(
            matches!(&refused, KernelError::LoadRefused(refusal) if refusal.findings.len() == 1
                && refusal.findings[0].code == NO_INITIAL_STATE
                && refusal.findings[0].path == "Main.Flow"),
            "{refused}"
        );
    }

    #[test]
    fn control_a_trait_with_a_marked_initial_state_registers() {
        registered_with_states(json!([{ "name": "idle", "isInitial": true }])).expect("a marked machine registers");
    }

    #[test]
    fn a_broken_effect_held_in_several_places_is_named_at_each() {
        let broken = json!(["emit"]);
        let transitions: Vec<_> = (0..3).map(|i| json!({ "from": "idle", "to": "idle", "event": format!("E{i}"), "effects": [broken.clone()] })).collect();
        let schema: OrbitalSchema = orbital_core_base::json_value::from_json_str(
            &json!({ "name": "Checked", "typeContractVersion": 1, "orbitals": [{ "name": "Main",
                "entity": { "name": "Note", "persistence": "runtime", "fields": id_only() },
                "traits": [{ "name": "Flow", "linkedEntity": "Note", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": transitions } }] }] })
            .to_string(),
        )
        .unwrap();
        let paths: Vec<String> = check(&schema).into_iter().map(|finding| finding.path).collect();
        assert_eq!(paths, ["Main.Flow.transitions[0].effects[0]", "Main.Flow.transitions[1].effects[0]", "Main.Flow.transitions[2].effects[0]"]);
    }

    #[test]
    fn an_effect_the_step_cannot_read_is_one_finding_at_its_path() {
        let findings = check(&program(id_only(), go(json!([["emit"]]))));
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0].code, EFFECT_UNPARSEABLE);
        assert_eq!(findings[0].path, "Main.Flow.transitions[0].effects[0]");
        assert!(codes(&program(id_only(), go(json!([["emit", "DONE"]])))).is_empty(), "control: a readable emit");
        let persist = codes(&program(id_only(), go(json!([["persist", "Main", { "id": "1" }]]))));
        assert_eq!(persist, vec![EFFECT_UNPARSEABLE.to_string()], "a persist with no operation is one fact, one code");
    }

    #[test]
    fn a_list_whose_head_is_no_operator_is_data_and_a_namespaced_unknown_head_is_not() {
        let data = go(json!([["set", "@entity.tags", ["alpha", "beta"]]]));
        assert!(codes(&program(id_only(), data)).is_empty(), "a literal list of strings is data");
        let unknown = go(json!([["set", "@entity.n", ["nope/never", 1]]]));
        let findings = check(&program(id_only(), unknown));
        assert_eq!(findings.iter().map(|f| f.code.as_str()).collect::<Vec<_>>(), [HEAD_UNKNOWN], "{findings:?}");
        assert_eq!(findings[0].path, "Main.Flow.transitions[0].effects[0][2]");
    }

    #[test]
    fn an_entity_field_with_no_shape_names_the_field() {
        let shapeless = json!([{ "name": "id", "type": "string" }, { "name": "meta", "type": "object" }]);
        let findings = check(&program(shapeless, json!([])));
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!((findings[0].code.as_str(), findings[0].entity.as_deref(), findings[0].field.as_deref()), (ROW_SHAPE, Some("Note"), Some("meta")));
        let shaped = json!([{ "name": "id", "type": "string" }, { "name": "meta", "type": "object", "properties": { "tag": { "type": "string" } } }]);
        assert!(codes(&program(shaped, json!([]))).is_empty(), "control: a declared record has a shape");
    }

    #[test]
    fn a_default_that_does_not_fit_its_field_names_the_field() {
        let numeric = json!([{ "name": "id", "type": "string" }, { "name": "at", "type": "instant", "default": 0 }]);
        let findings = check(&program(numeric, json!([])));
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!((findings[0].code.as_str(), findings[0].field.as_deref()), (DEFAULT_MISFIT, Some("at")));
        let stamped = json!([{ "name": "id", "type": "string" }, { "name": "at", "type": "instant", "default": "1970-01-01T00:00:00Z" }]);
        assert!(codes(&program(stamped, json!([]))).is_empty(), "control: an ISO instant fits");
    }

    #[test]
    fn the_walk_reports_where_it_is_and_nothing_for_a_clean_program() {
        let clean = go(json!([["let", [["x", ["+", 1, 2]]], ["set", "@entity.n", "@x"]], ["if", ["=", "@entity.n", 3], ["emit", "THREE"], ["emit", "OTHER"]]]));
        assert!(codes(&program(id_only(), clean)).is_empty());
        let nested = go(json!([["do", ["set", "@entity.n", 1], ["emit"]]]));
        let findings = check(&program(id_only(), nested));
        assert_eq!(findings.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(), ["Main.Flow.transitions[0].effects[0][2]"], "{findings:?}");
    }
}
