//! Embedded JSON Registries
//!
//! Source-of-truth registries embedded directly into the orbital-compiler binary
//! at build time via `include_str!`. After Phase 3 of the Lolo v3 plan, the validator
//! reads operators, patterns, and behaviors from these embedded JSON sources rather
//! than hand-maintained Rust constants. Adding a new operator to `operators.json`
//! plus running `cargo build` is enough to update the validator.
//!
//! See `docs/Lolo_Language_Spec_v3_PLAN.md` Section 8 for context.
use crate::json_value::{from_json_str, from_json_value};
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use crate::schema::types::PayloadTypeWhen;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
#[cfg(feature = "std")]
use std::path::PathBuf;
use crate::sync::OnceLock;

// ============================================================================
// 3.1 — canonical-operators.json (installed @almadar/std operator table)
// ============================================================================

/// The raw canonical-operators.json text, from the installed `@almadar/std`.
pub fn operators_json() -> &'static str {
    crate::language_data::operator_data_after_preflight()
        .operators
        .as_str()
}

/// [`operators_json`] for a running kernel: the typed error when no operator table is installed.
pub fn try_operators_json() -> Result<&'static str, crate::language_data::LanguageDataError> {
    Ok(crate::language_data::operator_data()?.operators.as_str())
}

/// The identity of the installed operator table: the hash of its sorted `<op_id>:<name>` lines, which every compiled
/// island set is stamped with. It follows the table's content, not its text, so a re-serialized bundle keeps it.
pub fn operator_table_identity() -> Option<&'static str> {
    static IDENTITY: OnceLock<Option<String>> = OnceLock::new();
    IDENTITY
        .get_or_init(|| {
            try_operators_json().ok()?;
            Some(identity_of(operators()))
        })
        .as_deref()
}

fn identity_of(operators: &HashMap<String, EmbeddedOperator>) -> String {
    let mut lines: Vec<String> = operators.iter().map(|(name, operator)| format!("{}:{name}\n", operator.op_id)).collect();
    lines.sort();
    crate::codec::hex(&crate::codec::sha256(lines.concat().as_bytes()))
}

/// Operator type reference, mirror of `OperatorTypeRef` in `packages/almadar-std/types.ts`.
///
/// A bare string names a concrete type (`"number"`, `"string"`, `"boolean"`, `"void"`, a std struct such as
/// `"tensor"`); everything else is a kind-discriminated object. There are no generic types: polymorphism is by
/// type variables ([`OperatorTypeRefKind::Var`]) bound per call. `#[serde(untagged)]` tries the tagged variants
/// by shape and falls back to `Primitive(String)` for bare strings.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum OperatorTypeRef {
    /// Tagged shape (kind-discriminated object).
    Tagged(OperatorTypeRefKind),
    /// A concrete type named by a bare string, e.g. `"number"`, `"string"`, `"void"`, `"tensor"`.
    Primitive(String),
}

impl OperatorTypeRef {
    /// Whether null is a value of this type: a null literal or `null`, a union with such a member, an unevaluated
    /// expression whose value may be null, a type variable whose bound admits null (an unbounded one does), or a
    /// record's field (the field may be optional).
    pub fn admits_null(&self) -> bool {
        match self {
            OperatorTypeRef::Primitive(name) => matches!(name.as_str(), "null" | "sexpr"),
            OperatorTypeRef::Tagged(kind) => match kind {
                OperatorTypeRefKind::Literal { value } => value.is_null(),
                OperatorTypeRefKind::Union { of } => of.iter().any(OperatorTypeRef::admits_null),
                OperatorTypeRefKind::Var { bound, .. } => bound.as_ref().is_none_or(|b| b.admits_null()),
                OperatorTypeRefKind::Sexpr { of } => of.as_ref().is_none_or(|t| t.admits_null()),
                OperatorTypeRefKind::FieldOf { .. } => true,
                _ => false,
            },
        }
    }

    /// The strings of a closed literal type: a literal string, or a union of them. `None` when the type is anything
    /// else (a union with a non-literal member included).
    pub fn literal_strings(&self) -> Option<Vec<&str>> {
        match self {
            OperatorTypeRef::Tagged(OperatorTypeRefKind::Literal { value }) => value.as_str().map(|text| vec![text]),
            OperatorTypeRef::Tagged(OperatorTypeRefKind::Union { of }) => {
                let mut out = Vec::new();
                for member in of {
                    out.extend(member.literal_strings()?);
                }
                Some(out)
            }
            _ => None,
        }
    }

    /// The coarse kind the signature declares, for readers that only branch on it: a primitive's own name, `array`
    /// (lists and tuples), `object` (records, shapes and maps), `function` (a function type), `union`, `var`,
    /// and the kind tag of everything else.
    pub fn kind_name(&self) -> &str {
        match self {
            OperatorTypeRef::Primitive(name) => name,
            OperatorTypeRef::Tagged(kind) => match kind {
                OperatorTypeRefKind::Union { .. } => "union",
                OperatorTypeRefKind::Literal { .. } => "literal",
                OperatorTypeRefKind::Array { .. } | OperatorTypeRefKind::Tuple { .. } => "array",
                OperatorTypeRefKind::Map { .. }
                | OperatorTypeRefKind::Object { .. }
                | OperatorTypeRefKind::Record
                | OperatorTypeRefKind::PickOf { .. }
                | OperatorTypeRefKind::OmitOf { .. }
                | OperatorTypeRefKind::MergeOf { .. }
                | OperatorTypeRefKind::ChildrenOf { .. } => "object",
                OperatorTypeRefKind::Entity { .. } => "entity",
                OperatorTypeRefKind::EntityRef => "entityRef",
                OperatorTypeRefKind::EventKey { .. } => "eventKey",
                OperatorTypeRefKind::UiSlot => "uiSlot",
                OperatorTypeRefKind::PatternType => "patternType",
                OperatorTypeRefKind::Binding { .. } => "binding",
                OperatorTypeRefKind::Sexpr { .. } => "sexpr",
                OperatorTypeRefKind::Var { .. } => "var",
                OperatorTypeRefKind::Fn { .. } => "function",
                OperatorTypeRefKind::KeyOf { .. } => "keyOf",
                OperatorTypeRefKind::FieldOf { .. } => "fieldOf",
                OperatorTypeRefKind::Shape => "shape",
            },
        }
    }
}

/// Tagged variants of `OperatorTypeRef`. Split from the outer enum so serde's
/// internally-tagged discriminator (`tag = "kind"`) has a fixed shape to match
/// against. The outer `#[serde(untagged)]` enum uses this for tagged input and
/// falls back to `Primitive` for bare strings.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum OperatorTypeRefKind {
    Union {
        of: Vec<OperatorTypeRef>,
    },
    Literal {
        value: serde_json::Value,
    },
    /// `[T]`
    Array {
        of: Box<OperatorTypeRef>,
    },
    /// `[A, B]`: a fixed-length array with a type per slot.
    Tuple {
        items: Vec<OperatorTypeRef>,
    },
    /// `Map K V`
    Map {
        key: Box<OperatorTypeRef>,
        value: Box<OperatorTypeRef>,
    },
    Object {
        #[serde(default)]
        fields: crate::collections::IndexMap<String, OperatorTypeRef>,
        #[serde(default)]
        open: Option<bool>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        optional: Vec<String>,
    },
    Entity {
        #[serde(default)]
        collection: Option<String>,
    },
    #[serde(rename = "entityRef")]
    EntityRef,
    #[serde(rename = "eventKey")]
    EventKey {
        #[serde(default)]
        scope: Option<String>,
    },
    #[serde(rename = "uiSlot")]
    UiSlot,
    #[serde(rename = "patternType")]
    PatternType,
    Binding {
        #[serde(default)]
        shape: Option<Box<OperatorTypeRef>>,
    },
    /// An unevaluated expression; `of` is the type its value has once evaluated.
    Sexpr {
        #[serde(default)]
        of: Option<Box<OperatorTypeRef>>,
    },
    /// A type variable, bound per call. `bound` restricts what it may bind to; `each` binds it afresh at every
    /// argument it covers (a rest parameter).
    Var {
        name: String,
        #[serde(default)]
        bound: Option<Box<OperatorTypeRef>>,
        #[serde(default)]
        each: bool,
    },
    /// The constraint "a record" (a struct, a `Map K V` or an entity row); only valid as a variable `bound`.
    Record,
    /// `(P…) -> R`: a lambda parameter, or the value of `fn`.
    Fn {
        params: Vec<OperatorTypeRef>,
        returns: Box<OperatorTypeRef>,
        /// The lambda must take exactly `params.len()` parameters; absent, it may take fewer (never more).
        #[serde(default)]
        exact: bool,
    },
    /// `key-of R`: an argument naming a field of record variable `of` (a dot path through nested records).
    #[serde(rename = "keyOf")]
    KeyOf {
        of: String,
        /// The type every field the key names must have (`keyOf {of: T, value: string}`); absent, any field is named.
        #[serde(default)]
        value: Option<Box<OperatorTypeRef>>,
    },
    /// `field-of R`: the type of the field of `of` the call's `key-of` argument names.
    #[serde(rename = "fieldOf")]
    FieldOf {
        of: String,
    },
    /// `pick-of R`: `of` restricted to the fields the call's `[key-of R]` argument names.
    #[serde(rename = "pickOf")]
    PickOf {
        of: String,
    },
    /// `omit-of R`: `of` without the fields the call's `[key-of R]` argument names.
    #[serde(rename = "omitOf")]
    OmitOf {
        of: String,
    },
    /// `merge-of R`: the record whose fields are those of every binding of the `each` variable `of`, later winning.
    #[serde(rename = "mergeOf")]
    MergeOf {
        of: String,
    },
    /// The declared target shape of the call: an argument naming a type, which is also the result type.
    Shape,
    /// `children-of T R`: a structural fold's `childResults` over the record `of` (the call's shape): every field of
    /// `of` declared the shape, a list of it or a map of it, with the shape replaced by `result`.
    #[serde(rename = "childrenOf")]
    ChildrenOf {
        of: String,
        result: String,
    },
}

/// Effect-specific metadata on an operator, mirror of `OperatorEffectMeta` in
/// `packages/almadar-std/types.ts:168`. Populated only for operators with
/// `hasSideEffects: true` that opted into v2 effect metadata. `produces`
/// carries the payload the runtime puts on the bus when the operator's
/// `emit.success` fires; the V2 validator (P0.8) uses it to type-check
/// `emit: { success: "X" }` configs against declared event payloads.
#[derive(Debug, Clone, Deserialize)]
pub struct EmbeddedOperatorEffect {
    pub kind: String,
    #[serde(default)]
    pub produces: Option<OperatorTypeRef>,
    /// What each event of a stream puts on the bus (`emit.onMessage`).
    #[serde(default)]
    pub events: Option<OperatorTypeRef>,
    /// What the effect puts on the bus when called with no `onMessage` route, where that differs from `produces`.
    #[serde(default)]
    pub unrouted: Option<OperatorTypeRef>,
    /// The name of the failure answer this effect's `emit.failure` carries (`emit_contract::failure_shape_named`).
    #[serde(default)]
    pub failure: Option<String>,
    /// Its one answer may be cancelled, firing `emit.cancelled` with an empty payload.
    #[serde(default)]
    pub cancelled: bool,
    #[serde(default)]
    pub config: Option<HashMap<String, OperatorTypeRef>>,
}

/// One declared parameter of an operator: the type the evaluators check a present argument against.
#[derive(Debug, Clone, Deserialize)]
pub struct EmbeddedOperatorParam {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: OperatorTypeRef,
}

/// An operand that carries a credential (std `credentialSlots`), by position after the operator; with `whenKeyForm`,
/// only when that operand is the given literal.
#[derive(Debug, Clone, Deserialize)]
pub struct CredentialSlot {
    pub operand: usize,
    #[serde(rename = "whenKeyForm", default)]
    pub when_key_form: Option<CredentialKeyForm>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CredentialKeyForm {
    pub operand: usize,
    pub literal: String,
}

/// An operator's drawing metadata (std `visual`): its glyph as one SVG path in a unit box (-1..1, y down).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct EmbeddedOperatorVisual {
    #[serde(default)]
    pub glyph: Option<String>,
}

/// The glyph `name` is drawn with, from the installed std operator table; `None` when it declares none.
pub fn operator_glyph(name: &str) -> Option<&'static str> {
    operators().get(name)?.visual.as_ref()?.glyph.as_deref()
}

/// `strict`: every operand is evaluated, left to right, before the operator runs. `form`: the operator evaluates its
/// operands itself (a control form, a callback, a raw expression).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OperatorEvaluation {
    Strict,
    /// The operator takes evaluated operands plus what its call site gives it: which operands were literals, and a
    /// callable for each lambda or lazily evaluated operand.
    Site,
    Form,
}

/// The grant needs this orb can read: a need naming a capability variant a newer language added is a typed skip, so a
/// 1.x reader still loads a 1.y table (owner ruling 2026-11-08). The preflight refuses an unreadable need of an
/// operator this orb carries.
#[derive(Debug, Clone, Default)]
pub struct GrantNeeds {
    needs: Vec<crate::os_grants::OsGrantNeed>,
    /// The reading failure of each need this orb cannot read, which `check_operator_entries` refuses on an operator it carries.
    pub unreadable: Vec<String>,
}

impl std::ops::Deref for GrantNeeds {
    type Target = [crate::os_grants::OsGrantNeed];

    fn deref(&self) -> &Self::Target {
        &self.needs
    }
}

impl<'de> Deserialize<'de> for GrantNeeds {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let entries = Vec::<serde_json::Value>::deserialize(deserializer)?;
        let mut grant = GrantNeeds::default();
        for entry in &entries {
            match from_json_value::<crate::os_grants::OsGrantNeed>(entry) {
                Ok(need) => grant.needs.push(need),
                Err(e) => grant.unreadable.push(e.to_string()),
            }
        }
        Ok(grant)
    }
}

/// Metadata for a single operator parsed from `operators.json`.
#[derive(Debug, Clone, Deserialize)]
pub struct EmbeddedOperator {
    /// Stable, append-only numeric id compiled code names the operator by; 0 only before `check_operator_entries` refuses it.
    #[serde(rename = "opId", default)]
    pub op_id: u32,
    pub category: String,
    #[serde(rename = "minArity")]
    pub min_arity: u32,
    #[serde(rename = "maxArity", default)]
    pub max_arity: Option<u32>,
    /// Declared parameters, by argument position; a last parameter named `...x` (or an unbounded `maxArity`) covers every further argument.
    #[serde(default)]
    pub params: Vec<EmbeddedOperatorParam>,
    #[serde(rename = "returnType")]
    pub return_type: OperatorTypeRef,
    #[serde(default)]
    pub description: String,
    #[serde(rename = "hasSideEffects", default)]
    pub has_side_effects: bool,
    /// The answer follows from the operands alone (EXEC-PERF-2): no clock, entropy, locale, memory, host or kernel state.
    #[serde(default)]
    pub pure: bool,
    /// The answer also follows from the viewer's locale and the program's message catalogs.
    #[serde(rename = "readsLocale", default)]
    pub reads_locale: bool,
    /// Two evaluations inside one dispatch can differ: the operator draws entropy.
    #[serde(rename = "drawsEntropy", default)]
    pub draws_entropy: bool,
    /// Input-dependent return-type tag (e.g. `union-of-args`); `None` for
    /// fixed-return operators.
    #[serde(rename = "returnSemantics", default)]
    pub return_semantics: Option<String>,
    /// How the operator is drawn: its glyph, when it has one (std `visual.glyph`).
    #[serde(default)]
    pub visual: Option<EmbeddedOperatorVisual>,
    /// Schema v2 effect metadata. Absent on operators that predate the v2
    /// uplift. The V2 validator consults `effect.produces` at effect call
    /// sites to check `emit: { success: "X" }` compatibility.
    #[serde(default)]
    pub effect: Option<EmbeddedOperatorEffect>,
    /// When true, the validator errors if the effect call site is missing
    /// a trailing options object with `emit.success` populated.
    ///
    /// ⚠️ **Currently set on NO operator**, so
    /// `effect::emit_declaration::validate_required_emit_success` returns
    /// immediately for every call and the pass is inert. This comment used to
    /// claim it was "set on fetch / persist / call-service / ref in
    /// canonical-operators.json" — it never was (verified 2026-08-30: zero
    /// occurrences of `requiresEmitSuccess` in that file).
    ///
    /// **Measured and REJECTED 2026-08-30 — do not enable without new
    /// evidence.** Switched on for fetch/persist/ref/call-service and scanned
    /// the whole corpus: **1,413 findings across 67 of 1,200 files.** Sampling
    /// them showed the flag's premise is simply false for this language. A
    /// bare `(fetch AppSearchTarget {})` — no emit at all, as in
    /// `std-app-search` — is the CORRECT idiom: the fetch loads the store and
    /// the reactive `@entity`-bound render picks it up, so there is no event to
    /// route and nothing is broken. Making that a hard error would force ~1,400
    /// ceremonial events into the corpus to satisfy a rule the language does
    /// not have.
    ///
    /// Kept (rather than deleted) because the field, the pass, and the registry
    /// slot are all still wired and someone may want the constraint for a
    /// narrower operator set later — but it is dormant on purpose, not by
    /// oversight. Tracked in `docs/Almadar_Std_Gaps.md` (B7).
    ///
    /// Generic flag — future "this op requires X" constraints can extend
    /// this struct with sibling booleans without writing new validator
    /// passes.
    #[serde(rename = "requiresEmitSuccess", default)]
    pub requires_emit_success: bool,
    /// The operator can fail on a well-typed value; it answers null then, never raising, so its result is optional
    /// (`T?`) and the program handles the missing value (owner ruling 2026-10-25).
    #[serde(default)]
    pub failable: Option<FailableOperator>,
    /// Arguments the kernel raises on unless their value is provably in range (`rejects` in the operator table).
    #[serde(default)]
    pub rejects: Option<RejectsOperator>,
    /// The sign of a numeric result (`sign` in the operator table): always at least zero (`nonNegative`), or derived
    /// from the arguments' signs (`sum`, `product`, `max`, `min`). The checker proves divisors and roots with it.
    #[serde(default)]
    pub sign: Option<ResultSign>,
    /// The event names the bus never delivers (`busExcluded`, on `emit`): a control or emit naming one fires nothing.
    #[serde(rename = "busExcluded", default)]
    pub bus_excluded: Option<Vec<String>>,
    /// The events the kernel itself emits and the bus delivers (`kernelProduced`, on `emit`).
    #[serde(rename = "kernelProduced", default)]
    pub kernel_produced: Option<Vec<String>>,
    /// The options that name a dispatch's target (`targetOptions`, on `program/dispatch`).
    #[serde(rename = "targetOptions", default)]
    pub target_options: Option<Vec<String>>,
    /// A result selected by a literal option (`resultByOption` in the operator table): `returnType` is the result
    /// when the option is absent, and each declared value of the option answers its own type.
    #[serde(rename = "resultByOption", default)]
    pub result_by_option: Option<ResultByOption>,
    /// The orb release that introduced each option, by path from its parameter (`options/key`, `options/emit/onMessage`);
    /// a path covers everything under it. An option not listed predates the table.
    #[serde(rename = "optionSince", default)]
    pub option_since: std::collections::BTreeMap<String, String>,
    /// 0-indexed argument position of the operator's lambda/callback, when it
    /// takes one. The sexpr validator rejects a `(fn …)` form at any OTHER
    /// argument position — the decidable wrong-arg-order class
    /// (e.g. `(array/reduce arr (fn …) init)`).
    #[serde(rename = "lambdaArgPosition", default)]
    pub lambda_arg_position: Option<u32>,
    /// How the evaluator runs the operator (EXEC-EVAL-3b); absent on operators the evaluator does not dispatch.
    #[serde(default)]
    pub evaluation: Option<OperatorEvaluation>,
    /// The operands a `site` operator evaluates on demand, by position: each reaches it as a callable.
    #[serde(rename = "lazyOperands", default)]
    pub lazy_operands: Vec<u32>,
    /// The regex (shared dialect) a `validate/<semantic type>` operator matches its value against: the one definition,
    /// owned by `@almadar/core` `SEMANTIC_STRING_PATTERNS` and carried by the operator table.
    #[serde(default)]
    pub pattern: Option<String>,
    /// Execution site of an effect operator (`client`/`server`/`any`); absent on pure ones. Pinned to `crate::effects::runs_on` by `tests/it/runs_on_drift.rs`.
    #[serde(rename = "runsOn", default)]
    pub runs_on: Option<String>,
    /// A `client` effect a server kernel ships to the client to carry out (`forwardedToClient` in the operator table). Pinned to `crate::runs_on::FORWARDED_TO_CLIENT` by `tests/it/runs_on_drift.rs`.
    #[serde(rename = "forwardedToClient", default)]
    pub forwarded_to_client: bool,
    /// The operands that carry a credential (`credentialSlots`): a step that calls it so is never client-sendable (G-CROSS-959).
    #[serde(rename = "credentialSlots", default)]
    pub credential_slots: Vec<CredentialSlot>,
    /// Argument naming a data effect's target entity; the effect runs where that entity's rows live. Pinned to `crate::effects::ENTITY_ARGS` by `tests/it/runs_on_drift.rs`.
    #[serde(rename = "entityArgPosition", default)]
    pub entity_arg_position: Option<usize>,
    /// The host that executes the effect (`program`: the shared program host, `runProgramEffect`; `os`: the `os/` family under a declared grant); absent when the runtime executes it.
    #[serde(default)]
    pub host: Option<String>,
    /// What an `os/` or `kv/` call needs from the program's grants (`grant` in the operator table); `Some(vec![])` for
    /// a call on a handle, `None` on every other operator.
    #[serde(default)]
    pub grant: Option<GrantNeeds>,
    /// Set on the host effects (`closedCall` in the operator table): the validator holds the call to its declared
    /// arity, options and request.
    #[serde(rename = "closedCall", default)]
    pub closed_call: Option<EmbeddedClosedCall>,
    /// The argument slots the declared `returnSemantics` draws a call's result from (`valueSourceSlots` in the operator
    /// table). Pinned to `ValueSourceSlots::of_semantics` by `tests/it/runs_on_drift.rs`.
    #[serde(rename = "valueSourceSlots", default)]
    pub value_source_slots: Option<crate::schema::ValueSourceSlots>,
    /// The source, key and default arguments of a field-projecting operator (`fieldProjection` in the operator table).
    /// Pinned to `Signature::field_projection` by `tests/it/runs_on_drift.rs`.
    #[serde(rename = "fieldProjection", default)]
    pub field_projection: Option<crate::signature::FieldProjection>,
}

/// A result type chosen by the literal value of one key of the call's trailing `options` object, as the `http`
/// `presign` request key chooses the signed url over the reply.
#[derive(Debug, Clone, Deserialize)]
pub struct ResultByOption {
    pub option: String,
    pub results: HashMap<String, OperatorTypeRef>,
}

impl EmbeddedOperator {
    /// The result type of the call `args` (the operator name first): `returnType` when the call states no value for
    /// the selecting option, the declared type of the value it states as a literal; `None` when the value is
    /// computed or names no declared result, so no type is claimed.
    pub fn result_for_call(&self, args: &[crate::schema::SExpression]) -> Option<&OperatorTypeRef> {
        use crate::schema::SExpression;
        let Some(selector) = &self.result_by_option else {
            return Some(&self.return_type);
        };
        let at = self.params.iter().position(|param| param.name == "options")?;
        let Some(SExpression::Object(options)) = args.get(at + 1) else {
            return Some(&self.return_type);
        };
        match options.get(selector.option.as_str()) {
            None | Some(SExpression::Null) => Some(&self.return_type),
            Some(SExpression::String(value)) => selector.results.get(value.as_str()),
            Some(_) => None,
        }
    }
}

/// What a host effect's call is held to beyond its parameter types.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct EmbeddedClosedCall {
    /// The first parameter is a request object: a literal one carries only its declared fields, every one not
    /// listed as optional present.
    #[serde(default)]
    pub request: bool,
    /// An integer literal at `arg` lies in `min..=max`.
    #[serde(rename = "intRange", default)]
    pub int_range: Option<EmbeddedIntRange>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
pub struct EmbeddedIntRange {
    pub arg: usize,
    pub min: i64,
    pub max: i64,
}

impl EmbeddedOperator {
    /// The trailing `options` parameter's field names (sorted) and its `emit` entry's field names (sorted): the keys a
    /// closed call may carry.
    pub fn option_keys(&self) -> Option<(Vec<&str>, Vec<&str>)> {
        let param = self.params.last().filter(|param| param.name == "options")?;
        let OperatorTypeRef::Tagged(OperatorTypeRefKind::Object { fields, .. }) = &param.ty else {
            return None;
        };
        let mut keys: Vec<&str> = fields.keys().map(String::as_str).collect();
        keys.sort_unstable();
        let mut emit_keys: Vec<&str> = match fields.get("emit") {
            Some(OperatorTypeRef::Tagged(OperatorTypeRefKind::Object { fields, .. })) => fields.keys().map(String::as_str).collect(),
            _ => Vec::new(),
        };
        emit_keys.sort_unstable();
        Some((keys, emit_keys))
    }

    /// The first parameter's field names (sorted) and those of them that are required: a request object's contract.
    pub fn request_fields(&self) -> Option<(Vec<&str>, Vec<&str>)> {
        let OperatorTypeRef::Tagged(OperatorTypeRefKind::Object { fields, optional, .. }) = &self.params.first()?.ty else {
            return None;
        };
        let mut declared: Vec<&str> = fields.keys().map(String::as_str).collect();
        declared.sort_unstable();
        let required = declared.iter().copied().filter(|name| !optional.iter().any(|o| o == name)).collect();
        Some((declared, required))
    }
}

/// What an operator raises on rather than answering null (the table's `rejects`).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct RejectsOperator {
    /// Argument positions the kernel raises on when the value is negative: a call is refused unless each is shown to
    /// be at least zero.
    #[serde(rename = "unlessNonNegative", default)]
    pub unless_non_negative: Vec<usize>,
}

/// When a failable operator's result is not optional.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct FailableOperator {
    /// Argument positions whose bad value is the only way to fail: with a literal at every one of them the call is
    /// checked when the program is validated, so its result is not optional.
    #[serde(rename = "unlessLiteral", default)]
    pub unless_literal: Vec<usize>,
    /// Argument positions whose value of the named type cannot make the call fail (an `instant` timestamp).
    #[serde(rename = "unlessTyped", default)]
    pub unless_typed: Vec<UnlessTyped>,
    /// Argument positions naming a nominal type (`as`'s `CallKey`): a conversion to it is checked where the program is
    /// validated, so the call cannot fail with a null.
    #[serde(rename = "unlessNominal", default)]
    pub unless_nominal: Vec<usize>,
    /// Argument positions whose value, typed non-optional, cannot make the call fail (`tree/fold` of a present value).
    #[serde(rename = "unlessPresent", default)]
    pub unless_present: Vec<usize>,
    /// Argument positions whose value, proved an object (a Map, a struct, a row or an object literal), cannot make the
    /// call fail (`object/set` of an object).
    #[serde(rename = "unlessObject", default)]
    pub unless_object: Vec<usize>,
    /// Argument positions where a value proved nonzero (a divisor), at least zero (a square root's argument) or above
    /// zero (a logarithm's) cannot make the call fail.
    #[serde(rename = "unlessNonZero", default)]
    pub unless_non_zero: Vec<usize>,
    #[serde(rename = "unlessNonNegative", default)]
    pub unless_non_negative: Vec<usize>,
    #[serde(rename = "unlessPositive", default)]
    pub unless_positive: Vec<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ResultSign {
    NonNegative,
    Sum,
    Product,
    Max,
    Min,
}

/// One argument position and the type that proves it cannot fail there.
#[derive(Debug, Clone, Deserialize)]
pub struct UnlessTyped {
    pub arg: usize,
    #[serde(rename = "type")]
    pub ty: String,
}

/// Metadata for an operator category.
#[derive(Debug, Clone, Deserialize)]
pub struct EmbeddedCategory {
    pub description: String,
    pub target: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct OperatorsSchema {
    pub(crate) categories: HashMap<String, EmbeddedCategory>,
    pub(crate) operators: HashMap<String, EmbeddedOperator>,
}

/// Why an operator table text is not the typed table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TableError {
    Json(String),
    Missing(&'static str),
    Entry { entry: String, reason: String },
}

const ENTRY_MARK: char = '\u{1f}';

trait TableEntry {
    const LABEL: &'static str;
}

impl TableEntry for EmbeddedCategory {
    const LABEL: &'static str = "category";
}

impl TableEntry for EmbeddedOperator {
    const LABEL: &'static str = "operator";
}

/// A table section read entry by entry; an entry that does not read fails with its label and name in front of the reason.
struct Entries<T>(Vec<(String, T)>);

struct EntriesVisitor<T>(std::marker::PhantomData<T>);

impl<'de, T: Deserialize<'de> + TableEntry> serde::de::Visitor<'de> for EntriesVisitor<T> {
    type Value = Entries<T>;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("an object of table entries")
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Entries<T>, A::Error> {
        let mut entries = Vec::with_capacity(map.size_hint().unwrap_or(0));
        while let Some(name) = map.next_key::<String>()? {
            let value = map.next_value::<T>().map_err(|e| {
                <A::Error as serde::de::Error>::custom(format!("{ENTRY_MARK}{}{ENTRY_MARK}{name}{ENTRY_MARK}{e}", T::LABEL))
            })?;
            entries.push((name, value));
        }
        Ok(Entries(entries))
    }
}

impl<'de, T: Deserialize<'de> + TableEntry> Deserialize<'de> for Entries<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(EntriesVisitor(std::marker::PhantomData))
    }
}

#[derive(Deserialize)]
struct RawTable {
    #[serde(default)]
    categories: Option<Entries<EmbeddedCategory>>,
    #[serde(default)]
    operators: Option<Entries<EmbeddedOperator>>,
}

#[cfg(test)]
std::thread_local! {
    pub(crate) static TYPED_PARSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The one typed read of an operator table text.
pub(crate) fn parse_operator_table(text: &str) -> Result<OperatorsSchema, TableError> {
    #[cfg(test)]
    TYPED_PARSES.with(|count| count.set(count.get() + 1));
    let raw: RawTable = from_json_str(text).map_err(|e| {
        let message = e.to_string();
        match message.strip_prefix(ENTRY_MARK).map(|rest| rest.splitn(3, ENTRY_MARK).collect::<Vec<_>>()) {
            Some(parts) if parts.len() == 3 => TableError::Entry {
                entry: format!("{} `{}`", parts[0], parts[1]),
                reason: parts[2].to_string(),
            },
            _ => TableError::Json(message),
        }
    })?;
    let categories = raw.categories.ok_or(TableError::Missing("categories"))?;
    let operators = raw.operators.ok_or(TableError::Missing("operators"))?;
    Ok(OperatorsSchema {
        categories: categories.0.into_iter().collect(),
        operators: operators.0.into_iter().collect(),
    })
}

/// The typed table of the installed operator data: the read `check_operator_entries` made when the data was loaded.
pub fn parsed_operators() -> &'static OperatorsSchema {
    crate::language_data::operator_data_after_preflight()
        .typed()
        .expect("installed canonical-operators.json was validated at load")
}

fn index_by_id(
    operators: &'static HashMap<String, EmbeddedOperator>,
) -> Vec<Option<&'static EmbeddedOperator>> {
    let top = operators.values().map(|o| o.op_id as usize).max().unwrap_or(0);
    let mut by_id = vec![None; top + 1];
    for operator in operators.values() {
        by_id[operator.op_id as usize] = Some(operator);
    }
    by_id
}

/// The stable id of the operator named `name`.
pub fn operator_id(name: &str) -> Option<u32> {
    operators().get(name).map(|o| o.op_id)
}

/// The operator with stable id `id`.
pub fn operator_by_id(id: u32) -> Option<&'static EmbeddedOperator> {
    static BY_ID: OnceLock<Vec<Option<&'static EmbeddedOperator>>> = OnceLock::new();
    BY_ID
        .get_or_init(|| index_by_id(operators()))
        .get(id as usize)
        .copied()
        .flatten()
}

/// All operators keyed by name (e.g. `"+"`, `"render-ui"`, `"behavior/compose"`).
pub fn operators() -> &'static HashMap<String, EmbeddedOperator> {
    &parsed_operators().operators
}

/// [`operators`] for a running kernel (dispatch, wasm or native): the typed language-data error when no operator table
/// is installed, never a panic.
pub fn try_operators() -> Result<&'static HashMap<String, EmbeddedOperator>, crate::language_data::LanguageDataError> {
    crate::language_data::operator_data()?;
    Ok(operators())
}

/// [`get_operator`] for a running kernel: the typed language-data error when no operator table is installed.
pub fn lookup_operator(name: &str) -> Result<Option<&'static EmbeddedOperator>, crate::language_data::LanguageDataError> {
    Ok(try_operators()?.get(name))
}

/// Every slot an effect's `emit` options map declares in the operator table: the names an emit map may route a
/// result to.
pub fn emit_slots() -> &'static HashSet<String> {
    static SLOTS: OnceLock<HashSet<String>> = OnceLock::new();
    SLOTS.get_or_init(|| {
        let mut slots = HashSet::new();
        for op in operators().values() {
            for param in &op.params {
                if let OperatorTypeRef::Tagged(OperatorTypeRefKind::Object { fields, .. }) = &param.ty {
                    if let Some(OperatorTypeRef::Tagged(OperatorTypeRefKind::Object { fields: emit, .. })) = fields.get("emit") {
                        slots.extend(emit.keys().cloned());
                    }
                }
            }
        }
        slots
    })
}

/// The orb release the installed operator table was admitted against; `None` before a table is loaded.
pub fn running_release() -> Option<&'static str> {
    crate::language_data::operator_data_if_loaded().map(|data| data.running.as_str())
}

/// The host effects the installed operator table holds to a closed call shape (`closedCall`).
pub fn closed_call_effects() -> impl Iterator<Item = &'static str> {
    operators().iter().filter(|(_, op)| op.closed_call.is_some()).map(|(name, _)| name.as_str())
}

/// Whether the installed operator table gives `name` an options parameter with an `emit` entry: the operators whose
/// results route to events. `false` for a name the table does not know, or before it is loaded.
pub fn takes_emit_options(name: &str) -> bool {
    try_get_operator(name).is_some_and(|op| {
        op.params.iter().any(|param| {
            matches!(&param.ty, OperatorTypeRef::Tagged(OperatorTypeRefKind::Object { fields, .. }) if fields.contains_key("emit"))
        })
    })
}

/// The events the kernel itself emits and the bus delivers (`emit` `kernelProduced`); empty until the operator table is installed.
pub fn kernel_produced_events() -> &'static [String] {
    try_get_operator("emit").and_then(|op| op.kernel_produced.as_deref()).unwrap_or(&[])
}

/// What a kernel reads at dispatch from the operator table: the events the bus never delivers (`emit` `busExcluded`)
/// and the options that name a dispatch's target (`program/dispatch` `targetOptions`). A browser kernel has no table, so
/// a compiled client program carries them (`_metadata.dispatchFacts`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DispatchFacts {
    pub bus_excluded: Vec<String>,
    pub target_options: Vec<String>,
}

static PROGRAM_DISPATCH_FACTS: OnceLock<DispatchFacts> = OnceLock::new();

/// The dispatch facts of the installed operator table; `None` when no table is installed.
pub fn table_dispatch_facts() -> Option<&'static DispatchFacts> {
    static TABLE: OnceLock<DispatchFacts> = OnceLock::new();
    crate::language_data::operator_data().ok()?;
    Some(TABLE.get_or_init(|| {
        let list = |op: &str, read: fn(&EmbeddedOperator) -> Option<&Vec<String>>| {
            get_operator(op).and_then(read).cloned().expect("the operator table declares its dispatch facts (checked at load)")
        };
        DispatchFacts {
            bus_excluded: list("emit", |op| op.bus_excluded.as_ref()),
            target_options: list("program/dispatch", |op| op.target_options.as_ref()),
        }
    }))
}

/// Install the dispatch facts a compiled program carries; refuses facts that differ from ones already installed.
pub fn install_dispatch_facts(facts: DispatchFacts) -> Result<(), String> {
    match PROGRAM_DISPATCH_FACTS.get() {
        Some(installed) if *installed != facts => Err(format!(
            "dispatchFacts: the program carries {facts:?}, but this kernel already runs a program with {installed:?}"
        )),
        Some(_) => Ok(()),
        None => {
            let _ = PROGRAM_DISPATCH_FACTS.set(facts);
            Ok(())
        }
    }
}

/// The installed operator table's dispatch facts, else those a registered program carried.
pub fn dispatch_facts() -> Option<&'static DispatchFacts> {
    table_dispatch_facts().or_else(|| PROGRAM_DISPATCH_FACTS.get())
}

/// All operator categories.
pub fn categories() -> &'static HashMap<String, EmbeddedCategory> {
    &parsed_operators().categories
}

/// Returns true if `name` is a known operator from `operators.json`.
pub fn is_known_operator(name: &str) -> bool {
    operators().contains_key(name)
}

/// Whether bare `name` is the basename of a namespaced operator (`delete` of `kv/delete`, `join` of `str/join`):
/// a list headed by it reads like a call with its namespace dropped.
pub fn names_operator_basename(name: &str) -> bool {
    !name.contains('/') && operators().keys().any(|op| op.rsplit_once('/').is_some_and(|(_, base)| base == name))
}

/// Look up the metadata for an operator by name.
pub fn get_operator(name: &str) -> Option<&'static EmbeddedOperator> {
    operators().get(name)
}

/// [`get_operator`] for callers that can run before the installed operator table is loaded: `None` until it is.
pub fn try_get_operator(name: &str) -> Option<&'static EmbeddedOperator> {
    crate::language_data::operator_data().ok()?;
    get_operator(name)
}

/// Whether the installed operator table routes `name` to the shared program host (`host: "program"`).
pub fn is_program_host_effect(name: &str) -> bool {
    try_get_operator(name).is_some_and(|op| op.host.as_deref() == Some("program"))
}

/// Every effect the installed operator table routes to the shared program host.
pub fn program_host_effects() -> impl Iterator<Item = &'static str> {
    operators()
        .iter()
        .filter(|(_, op)| op.host.as_deref() == Some("program"))
        .map(|(name, _)| name.as_str())
}

/// Every side-effecting operator the installed operator table routes to the host's own ports (`host: "substrate"`):
/// `audio/*` and `auth/*` answer through the host, the `llm/*` and workspace families through the shared substrate.
pub fn substrate_host_effects() -> impl Iterator<Item = &'static str> {
    operators()
        .iter()
        .filter(|(_, op)| op.host.as_deref() == Some("substrate") && op.has_side_effects)
        .map(|(name, _)| name.as_str())
}

/// Every effect of the `os/*` floor the installed operator table declares: those the OS host answers (`host: "os"`),
/// the `kv/*` family it routes to its kv answerer (`host: "kv"`), and those the kernel answers itself (`host: "kernel"`,
/// EXEC-METAL-1); all take the same call envelope.
pub fn os_host_effects() -> impl Iterator<Item = &'static str> {
    operators()
        .iter()
        .filter(|(_, op)| matches!(op.host.as_deref(), Some("os" | "kv" | "kernel")))
        .map(|(name, _)| name.as_str())
}

/// Returns true if the operator category targets Rust (or if unknown).
pub fn is_rust_target(name: &str) -> bool {
    is_shell_target(name, "rust")
}

/// Returns true if the operator's canonical category targets Python.
pub fn is_python_target(name: &str) -> bool {
    is_shell_target(name, "python")
}

/// Returns true if the operator's canonical category lists `shell` in its
/// `target` set. The single lookup behind the per-shell helpers so the
/// operator→category→target resolution can never drift between shells.
pub fn is_shell_target(name: &str, shell: &str) -> bool {
    if let Some(op) = get_operator(name) {
        if let Some(cat) = categories().get(&op.category) {
            return cat.target.iter().any(|t| t == shell);
        }
    }
    false
}

// ============================================================================
// 3.2 — patterns-registry.json (installed @almadar/core language data)
// ============================================================================

mod patterns;
mod services;
mod binding_contexts;
pub use binding_contexts::{
    allowed_sigils_for_context, binding_context_rules, known_contexts, BindingContextRule,
};
pub use patterns::{
    builtin_theme_names, get_pattern, installed_behavior_index_contains, is_known_behavior,
    is_known_pattern, package_behavior_names, patterns, patterns_json, EmbeddedCallbackArg,
    EmbeddedPattern, EmbeddedPatternProp, EmbeddedPayloadField, PropDecoder, RequiredFlag, PATTERNS,
};
pub use services::{
    baked_service_actions, baked_service_catalog, baked_service_credentials, baked_service_registry, lolo_spelling,
    parse_service_catalog, parse_service_registry_data, response_shape_fields, services_json, EmbeddedParamItems,
    EmbeddedParamMember, EmbeddedService, EmbeddedServiceCredential, EmbeddedServiceParam, ResponseShapeField,
    ServiceRegistryData, EVENT_ADDRESS_TYPE,
};

#[cfg(test)]
mod service_runtimes_tests;

#[cfg(test)]
mod tests;
