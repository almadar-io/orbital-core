//! Row-level entity access — the single owner of every declared `@read`/
//! `@create`/`@update`/`@delete` directive AND the call-site fetch `filter:`.
//!
//! An access directive is an S-expression predicate evaluated once per row
//! with `@entity` rebound to the row under test (or, for `@create`, the
//! incoming data — no row exists yet) and `@user` bound to the viewer.
//! Every `FetchHandler`/persist path applies it through here, so the
//! ownership-scoped result ("only my tickets") narrows identically no matter
//! which handler served it, and every trait-issued mutation is checked no
//! matter which trait issues it — the un-bypassable twin of a call-site
//! `filter:`, which sibling traits can skip simply by not declaring one
//! (R-FETCH-SCOPE-SIBLING-BYPASS).
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use orbital_core_base::effect_types::PersistOperation;
use orbital_core_base::ir::expr::{OirBinding, OirBindingRootRef};
use orbital_core_eval::evaluator::context::BindingContext;
use orbital_core_eval::evaluator::Evaluator;
use orbital_core_base::schema::types::{EntityDefinition, FieldUpdate};
use orbital_core_base::schema::sexpr::SExpression;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::shared_entity::SharedEntity;
use orbital_core_base::value::Value;
use std::collections::HashMap;
use crate::kernel::reads_root;
use crate::row_query::RowWriteOp;

/// Every literal an expression compares against `@user.<field>` (any field),
/// keyed by field name — the `SExpression` twin of `orbital-compiler`'s
/// `validation::user_identity::check_comparison` (which walks the identical
/// shapes over `serde_json::Value`; the two must stay shape-identical) and
/// the JS `collectUserFieldLiterals`
/// (`packages/almadar-core/src/mock/identityOwners.ts`) this function is the
/// Rust twin of: an equality node ([`EQUALITY_OPS`]) or an `array/includes`
/// node, walked transparently through `and`/`or`/`not` and any other
/// combinator.
///
/// `array/includes` is directional, but the sigil can sit on EITHER side:
/// `(array/includes @user.roles "ghost")` checks a literal against a
/// multi-valued field's own vocabulary (field is the haystack, position 0);
/// the Stage-B orbital-import role rewrite instead produces
/// `(array/includes ["owner","project_manager"] @user.role)` — a literal
/// ARRAY haystack with the sigil as the needle, position 1. So the sigil is
/// located BY CONTENT, never position: check position 0 first, fall back to
/// position 1.
///
/// A collected literal is a CANDIDATE a viewer might satisfy the expression
/// with, never a proof — see [`role_satisfying_policy`]'s doc.
pub fn collect_user_field_literals(expr: &SExpression, out: &mut HashMap<String, Vec<String>>) {
    match expr {
        SExpression::Array(items) => {
            if let Some(SExpression::String(op)) = items.first() {
                let args = &items[1..];
                let is_includes = op == "array/includes";
                if args.len() >= 2 && (EQUALITY_OPS.contains(&op.as_str()) || is_includes) {
                    let (sigil_side, literal_side): (&[SExpression], &[SExpression]) =
                        if is_includes {
                            let first_is_sigil = matches!(
                                &args[0],
                                SExpression::String(s) if user_field_of(s).is_some()
                            );
                            if first_is_sigil {
                                (&args[..1], &args[1..2])
                            } else {
                                (&args[1..2], &args[..1])
                            }
                        } else {
                            (args, args)
                        };
                    let field = sigil_side.iter().find_map(|a| match a {
                        SExpression::String(s) => user_field_of(s),
                        _ => None,
                    });
                    if let Some(field) = field {
                        let literals: Vec<&SExpression> = if is_includes {
                            match literal_side.first() {
                                Some(SExpression::Array(items)) => items.iter().collect(),
                                Some(other) => vec![other],
                                None => Vec::new(),
                            }
                        } else {
                            literal_side.iter().collect()
                        };
                        for literal in literals {
                            if let SExpression::String(s) = literal {
                                if !s.starts_with('@') {
                                    let set = out.entry(field.to_string()).or_default();
                                    if !set.contains(s) {
                                        set.push(s.clone().into_inner());
                                    }
                                }
                            }
                        }
                    }
                }
            }
            for item in items {
                collect_user_field_literals(item, out);
            }
        }
        SExpression::Object(map) => {
            for value in map.values() {
                collect_user_field_literals(value, out);
            }
        }
        _ => {}
    }
}

/// `@user.role` field name `role_satisfying_policy` resolves against.
const ROLE_FIELD: &str = "role";

/// The `@user.role` value that satisfies `entity`'s declared `kind`
/// (`create`/`update`/`delete`; `read` carries no mutation directive here)
/// access policy, chosen from the schema's `[identity]` entity's own
/// declared `role` vocabulary — Rust twin of JS `roleSatisfyingPolicy`
/// (`packages/almadar-core/src/mock/identityOwners.ts`). Never a guess: only
/// a literal BOTH (a) compared against `role` somewhere in the policy (see
/// [`collect_user_field_literals`]) AND (b) a declared member of the
/// identity entity's own `role` vocabulary (see [`vocabulary`]) is a
/// candidate. Deterministic — the first vocabulary value, in declaration
/// order, that is also a candidate.
///
/// `None` when: the schema declares no `[identity]` entity, no entity named
/// `entity`, `entity` declares no policy for `kind`, the identity entity
/// declares no `role` vocabulary, or no declared role appears anywhere in
/// the policy — a genuine finding (an unsatisfiable policy), never forced.
/// `orbital-verify`'s `verify_with_harness` calls this per persist step so a
/// role-only policy is walked with a viewer that can actually pass it,
/// instead of being bucketed as an access denial under the roster's default
/// persona.
pub fn role_satisfying_policy(
    schema: &OrbitalSchema,
    entity: &str,
    kind: PersistOperation,
) -> Option<(String, String)> {
    let identity = orbital_core_base::policy::identity_entity_def(schema)?;
    let def = orbital_core_base::policy::inline_entity_defs(schema)
        .into_iter()
        .find(|d| d.name == entity)?;
    let policy = match kind {
        PersistOperation::Create | PersistOperation::Upsert => def.create_policy.as_ref(),
        PersistOperation::Update => def.update_policy.as_ref(),
        PersistOperation::Delete => def.delete_policy.as_ref(),
        PersistOperation::Read => None,
    }?;
    let field = identity_field(identity, ROLE_FIELD)?;
    let vocab = vocabulary(field)?;
    let mut literals: HashMap<String, Vec<String>> = HashMap::new();
    collect_user_field_literals(policy, &mut literals);
    let accepted = literals.get(ROLE_FIELD)?;
    vocab
        .iter()
        .find(|v| accepted.contains(v))
        .map(|v| (ROLE_FIELD.to_string(), v.clone()))
}

/// How a declared `createdAt`/`updatedAt` is written: epoch milliseconds for `number`/`int`, the calendar day for
/// `date`, ISO text otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StampShape {
    Millis,
    Date,
    Iso,
}

impl StampShape {
    pub fn of(field_type: &orbital_core_base::schema::FieldType) -> Self {
        use orbital_core_base::schema::FieldType;
        match field_type {
            FieldType::Number | FieldType::Int => Self::Millis,
            FieldType::Date => Self::Date,
            _ => Self::Iso,
        }
    }

    pub fn value(self, now_ms: f64) -> Value {
        match self {
            Self::Millis => Value::from(now_ms),
            Self::Date => Value::string(crate::mock_random::date_from_ms(now_ms)),
            Self::Iso => Value::string(crate::mock_random::iso_from_ms(now_ms)),
        }
    }
}

/// The entity's declared `createdAt` and `updatedAt` (stored, not `@intrinsic` or `@derived`) with their shapes.
pub fn declared_stamps(def: &EntityDefinition) -> Vec<(String, StampShape)> {
    declared_stamps_of(&def.fields)
}

/// [`declared_stamps`] over a field list.
pub fn declared_stamps_of(fields: &[orbital_core_base::schema::FieldDefinition]) -> Vec<(String, StampShape)> {
    fields
        .iter()
        .filter(|f| f.intrinsic != Some(true) && f.derived.is_none())
        .filter_map(|f| {
            let name = f.name.as_deref()?;
            (name == "createdAt" || name == "updatedAt").then(|| (name.to_string(), StampShape::of(&f.field_type)))
        })
        .collect()
}

/// `indexes` as a store is told them: an `orderBy` stays only on a field every row holds (`id`, a required or defaulted
/// field), so a store that leaves out rows lacking the order field is never handed one; the kernel orders such a read
/// itself (G-STD-395, EXEC-STORE-1). A `createdAt` or `updatedAt` stamp counts only when required with no default:
/// rows written before it was stamped lack it.
pub fn store_index_paths(
    fields: &[orbital_core_base::schema::FieldDefinition],
    indexes: &[orbital_core_base::schema::types::EntityIndex],
) -> Vec<orbital_core_base::schema::types::EntityIndex> {
    let stamps = declared_stamps_of(fields);
    let held = |name: &str| {
        let stamp = stamps.iter().any(|(stamp, _)| stamp == name);
        let holds = |f: &orbital_core_base::schema::FieldDefinition| match stamp {
            true => f.required == Some(true) && f.default.is_none(),
            false => f.required == Some(true) || f.default.is_some(),
        };
        name == "id" || fields.iter().any(|f| f.name.as_deref() == Some(name) && holds(f))
    };
    indexes
        .iter()
        .map(|index| {
            let mut index = index.clone();
            if index.order_by.as_deref().is_some_and(|order| !held(order.split(':').next().unwrap_or(order))) {
                index.order_by = None;
            }
            index
        })
        .collect()
}

/// Whether `field` declares the binding `@now` as its default: the instant of the step that creates the row.
pub fn defaults_to_now(field: &orbital_core_base::schema::FieldDefinition) -> bool {
    field.default.as_ref().and_then(|default| default.as_str()) == Some("@now")
}

/// Whether `field` is one of the `@now` defaults of its kind: `@intrinsic` or stored. Never a `@derived` field.
fn stamps_at_birth(field: &orbital_core_base::schema::FieldDefinition, intrinsic: bool) -> bool {
    (field.intrinsic == Some(true)) == intrinsic && field.derived.is_none() && defaults_to_now(field)
}

/// The fields whose default is `@now`, with the shape their type holds an instant in. Stored (`intrinsic` false): a
/// create that passes no value for one stores the step's instant (owner ruling 2026-12-01). `@intrinsic`: held in the
/// owning trait's own frame, never a stored column.
pub fn now_defaults(fields: &[orbital_core_base::schema::FieldDefinition], intrinsic: bool) -> Vec<(String, StampShape)> {
    fields
        .iter()
        .filter(|f| stamps_at_birth(f, intrinsic))
        .filter_map(|f| Some((f.name.clone()?, StampShape::of(&f.field_type))))
        .collect()
}

/// Whether `def` has an `@intrinsic` [`now_defaults`] field. Allocates nothing.
pub fn has_intrinsic_now_defaults(def: &EntityDefinition) -> bool {
    def.fields.iter().any(|f| stamps_at_birth(f, true))
}

/// An entity's four declared access directives, resolved from its schema
/// definition. Any of the four may be absent — an absent directive means
/// "no restriction" for that operation, exactly like an absent fetch `filter:`.
#[derive(Debug, Clone, Default)]
pub struct EntityAccessPolicies {
    pub read: Option<Policy>,
    pub create: Option<Policy>,
    pub update: Option<Policy>,
    pub delete: Option<Policy>,
    /// The `persistent:` collection this entity binds, when it has one. Access
    /// is a property of the DATA, so this is what policies are ultimately keyed
    /// by — see `resolve_collection_inheritance`.
    pub collection: Option<String>,
    /// True when the directives above were adopted from a sibling entity on the
    /// same collection rather than declared by this entity. Kept distinct so
    /// re-resolution never mistakes an inherited policy for a declared one and
    /// propagates it onward.
    pub inherited: bool,
    /// Names of this entity's `persist create`-required columns — see
    /// [`required_create_field_names`]. A property of the entity's OWN field
    /// declarations, never inherited from a sibling on the same collection.
    pub required_create_fields: Vec<String>,
    /// Names of every field the entity declares required (`!`) or with a default: never missing, so an ordering comparison on one
    /// reads the same in a predicate and in the evaluator.
    pub required_fields: Vec<String>,
    /// Names of this entity's `@intrinsic` fields — the trait's own frame, never a persisted column.
    pub intrinsic_fields: Vec<String>,
    /// This entity's `@derived` fields as (name, expression), in declaration order: the kernel computes each on
    /// every write, from the row being written, before the policies and required-column checks.
    pub derived_fields: Vec<(String, SExpression)>,
    /// This entity's fields that carry their own `@update` (a predicate, or `server`), in declaration order: the
    /// entity's own declaration, never inherited from a sibling on the same collection.
    pub field_updates: Vec<(String, FieldUpdate)>,
    /// `@create server`: the reason only a program-session step creates the entity's rows.
    pub create_server: Option<String>,
    /// `@read server`: the reason only a server trait reads the entity's rows; a step that runs in the client is refused.
    pub read_server: Option<String>,
    /// This entity's stored fields that declare a default, with that default's value: a `persist create` that
    /// passes no value (or `null`) for one stores the default. Never `@intrinsic` or `@derived` fields.
    pub declared_defaults: Vec<(String, Value)>,
    /// Whether the entity declares a `createdAt` field: only then does a row carry the stamp an unordered fetch
    /// orders by (EXEC-FETCH-1); otherwise every row lacks it and the default order is `id`.
    pub declares_created_at: bool,
    /// The entity's declared `createdAt`/`updatedAt`: a create or upsert stamps both and an update refreshes
    /// `updatedAt` when the write passes no value (EXEC-STEP-8); the store keeps a replaced row's `createdAt`.
    pub stamps: Vec<(String, StampShape)>,
    /// The entity's `@now` defaults ([`now_defaults`]): a create sets each it does not pass to the step's instant.
    pub now_defaults: Vec<(String, StampShape)>,
    /// `@create anyone` / `@update anyone` / `@delete anyone`: the anonymous viewer may make that write (EXEC-FIELD-4).
    pub create_anyone: bool,
    pub update_anyone: bool,
    pub delete_anyone: bool,
    /// `[persistent]`: its rows outlive a session, so an operation it states nothing about is refused.
    pub persistent: bool,
    /// `@<op> none "<reason>"`: nobody makes that operation, the program included.
    pub read_waived: bool,
    pub create_waived: bool,
    pub update_waived: bool,
    pub delete_waived: bool,
}

impl EntityAccessPolicies {
    /// What a new row of an entity with these `fields` is made from: the `@intrinsic` names, the stamps, the `@now`
    /// defaults and the literal defaults. No access directive.
    pub fn of_fields(fields: &[orbital_core_base::schema::FieldDefinition]) -> Self {
        Self {
            intrinsic_fields: fields.iter().filter(|f| f.intrinsic == Some(true)).filter_map(|f| f.name.clone()).collect(),
            declared_defaults: fields
                .iter()
                .filter(|f| f.intrinsic != Some(true) && f.derived.is_none())
                .filter_map(|f| Some((f.name.clone()?, crate::kernel::field_default(f)?)))
                .collect(),
            stamps: declared_stamps_of(fields),
            now_defaults: now_defaults(fields, false),
            ..Self::default()
        }
    }

    /// Whether the program states who may make `op`: a policy, a waiver, `server` or `anyone`. A runtime entity's rows
    /// end with their session and state it by being one. An operation the program states nothing about is refused to
    /// every step, the program's included (deny by default).
    pub fn states(&self, op: PersistOperation) -> bool {
        if !self.persistent {
            return true;
        }
        let create = self.create.is_some() || self.create_waived || self.create_server.is_some() || self.create_anyone;
        let update = self.update.is_some() || self.update_waived || self.update_anyone;
        match op {
            PersistOperation::Read => self.read.is_some() || self.read_waived || self.read_server.is_some(),
            PersistOperation::Create => create,
            PersistOperation::Upsert => create && update,
            PersistOperation::Update => update,
            PersistOperation::Delete => self.delete.is_some() || self.delete_waived || self.delete_anyone,
        }
    }

    /// Whether the program declares `@<op> none` for `op` and no predicate: nobody makes it, the program included.
    pub fn waives(&self, op: PersistOperation) -> bool {
        let create = self.create_waived && self.create.is_none();
        let update = self.update_waived && self.update.is_none();
        match op {
            PersistOperation::Read => self.read_waived && self.read.is_none(),
            PersistOperation::Create => create,
            PersistOperation::Upsert => create || update,
            PersistOperation::Update => update,
            PersistOperation::Delete => self.delete_waived && self.delete.is_none(),
        }
    }

    /// Whether **this entity's author** declared any of the four directives (`@read server` included).
    /// An entity that declared none is a candidate to inherit its collection's
    /// policy (`R-SHADOW-ENTITY-SHARES-COLLECTION-DIRECTIVES-DONT-APPLY`); one
    /// that declared even a single directive keeps exactly what it declared.
    pub fn is_declared(&self) -> bool {
        !self.inherited
            && (self.read.is_some()
                || self.read_server.is_some()
                || self.create.is_some()
                || self.create_server.is_some()
                || self.update.is_some()
                || self.delete.is_some()
                || self.create_anyone
                || self.update_anyone
                || self.delete_anyone
                || self.read_waived
                || self.create_waived
                || self.update_waived
                || self.delete_waived)
    }
}

/// Propagate each collection's declared access policy to every other entity
/// bound to that same collection which declares none of its own.
///
/// A `persistent:` collection is one table, and two entity declarations over one
/// table cannot honestly carry different visibility rules. Keying policies by
/// entity NAME alone let an organism declare `@read` on its own entity and still
/// ship an ALLOW-ALL list wherever a page rendered through a std-atom trait that
/// fetched the ATOM's entity on the same collection — authorization theatre on
/// 36 of 54 app organisms (`R-SHADOW-ENTITY-SHARES-COLLECTION-DIRECTIVES-DONT-APPLY`).
///
/// Runs over the WHOLE accumulated table after every registration, not just the
/// schema being registered: the organism's entity and the atom's entity arrive
/// in different `register_schema` calls, so a within-schema pass would never see
/// them together.
///
/// Only ever ADDS a restriction — an entity with its own directives keeps them,
/// and an entity whose collection has no declared policy is left untouched.
/// Conflicting declarations on one collection are rejected at validate time by
/// `ORB_S_COLLECTION_POLICY_CONFLICT`, so at most one declaration per collection
/// reaches here.
pub fn resolve_collection_inheritance(table: &mut EntityAccessTable) {
    let mut by_collection: HashMap<String, EntityAccessPolicies> = HashMap::new();
    for policies in table.values() {
        if !policies.is_declared() {
            continue;
        }
        if let Some(collection) = &policies.collection {
            by_collection
                .entry(collection.clone())
                .or_insert_with(|| policies.clone());
        }
    }

    for (name, policies) in table.iter_mut() {
        if policies.is_declared() {
            continue;
        }
        let Some(source) = policies
            .collection
            .as_ref()
            .and_then(|c| by_collection.get(c))
        else {
            continue;
        };
        tracing::debug!(
            entity = %name,
            collection = ?policies.collection,
            "adopting the access policy declared on this entity's collection",
        );
        policies.read = source.read.clone();
        policies.create = source.create.clone();
        policies.create_server = source.create_server.clone();
        policies.update = source.update.clone();
        policies.delete = source.delete.clone();
        policies.create_anyone = source.create_anyone;
        policies.update_anyone = source.update_anyone;
        policies.delete_anyone = source.delete_anyone;
        policies.read_waived = source.read_waived;
        policies.create_waived = source.create_waived;
        policies.update_waived = source.update_waived;
        policies.delete_waived = source.delete_waived;
        policies.inherited = true;
    }
}

/// The kernel's `@user.roster` fact: the program keeps an `[identity]` roster (P-061).
pub fn keeps_roster(user: &Value) -> bool {
    matches!(user.get("roster"), Some(Value::Bool(true)))
}

/// EXEC-FIELD-4: in a program that keeps an `[identity]` roster, the anonymous viewer's own step makes a write only
/// where `@<op> anyone` opens it; a predicate, `none` or no directive refuses it whatever the predicate says. A
/// program-session step and the declared seed writer are the program acting, not the anonymous viewer. `unbound` is
/// the run's declared fact that no identity is bound for it, never a reading of `@user`.
pub fn check_anonymous_write(
    operation: PersistOperation,
    open_to_anyone: bool,
    roster: bool,
    program_acting: bool,
    unbound: bool,
    entity_type: &str,
) -> Result<(), AccessDenied> {
    if program_acting || !roster || open_to_anyone || !unbound {
        return Ok(());
    }
    let line = match operation {
        PersistOperation::Create => "`@create anyone`",
        PersistOperation::Upsert => "`@create anyone` and `@update anyone`",
        PersistOperation::Update => "`@update anyone`",
        PersistOperation::Delete => "`@delete anyone`",
        PersistOperation::Read => return Ok(()),
    };
    Err(AccessDenied(format!(
        "@{operation:?} denied: the anonymous viewer may not write `{entity_type}` rows; {line} on `{entity_type}` allows it"
    )))
}

/// Schema-derived policy table, `entity name -> its four directives`. Built
/// once at schema registration (`RuntimeKernel::register_schema`) and shared
/// with both the fetch and persist paths.
pub type EntityAccessTable = HashMap<String, EntityAccessPolicies>;

/// A declared access predicate with its expression form, converted once when the program is registered.
#[derive(Debug, Clone)]
pub struct Policy {
    value: Value,
    expression: std::sync::Arc<Result<SExpression, String>>,
}

impl Policy {
    pub fn new(value: Value) -> Self {
        let expression = std::sync::Arc::new(SExpression::try_from(value.clone()).map_err(|err| err.to_string()));
        Self { value, expression }
    }

    pub fn value(&self) -> &Value {
        &self.value
    }

    fn expression(&self) -> Result<&SExpression, String> {
        self.expression.as_ref().as_ref().map_err(Clone::clone)
    }

    /// Whether judging a row needs the viewer's own row: the rule names a `@held` membership, or any `@user` path but
    /// the subject id, which a run knows without the row. An unparsed rule is taken to.
    pub(crate) fn needs_viewer_row(&self) -> bool {
        let Ok(expression) = self.expression() else { return true };
        expression.any_string(|text| {
            text.match_indices('@').any(|(at, _)| {
                let Some(end) = BindingContext::binding_token_end(text, at) else { return false };
                let token = &text[at..end];
                match OirBinding::root_of(token) {
                    Some(OirBindingRootRef::User) => token != "@user.id",
                    Some(OirBindingRootRef::Local(name)) => name.split_once('[').map_or(name, |(name, _)| name) == HELD_ROOT,
                    _ => false,
                }
            })
        })
    }
}

pub(crate) use orbital_core_eval::evaluator::context::UNREAD_VIEWER;

impl PartialEq for Policy {
    fn eq(&self, other: &Self) -> bool {
        self.value == other.value
    }
}

/// One read-access predicate, as the compiled row test when it compiles to one (`row_query::compile_predicate`, the
/// form drivers run, so both answer alike), else the expression the evaluator walks per row.
enum RowCheck<'a> {
    Compiled(orbital_core_base::row_set::RowPredicate),
    Walked(std::borrow::Cow<'a, SExpression>),
}

/// Only an ordering on `id` is taken as safe to compile here: the entity's required fields are not known at this seam.
fn row_check<'a>(
    value: &'a Value,
    declared: Option<&'a Policy>,
    role: crate::row_query::PredicateRole,
    ctx: &BindingContext,
) -> Result<RowCheck<'a>, String> {
    // A compiled test reads an unread viewer as null; the walk refuses it.
    if matches!(value, Value::Array(_) | Value::Bool(_)) && !ctx.viewer_unread() {
        use crate::row_query::NotExpressible;
        match crate::row_query::compile_predicate(value, ctx, role, &|field| field == "id") {
            Ok(predicate) => return Ok(RowCheck::Compiled(predicate)),
            Err(why @ (NotExpressible::Unbound(_) | NotExpressible::Fault(_))) => return Err(why.to_string()),
            Err(NotExpressible::Operator(_) | NotExpressible::Shape(_) | NotExpressible::Binding(_) | NotExpressible::NullSemantics(_)) => {}
        }
    }
    match declared {
        Some(policy) => policy.expression().map(|expression| RowCheck::Walked(std::borrow::Cow::Borrowed(expression))),
        None => SExpression::try_from(value.clone()).map(|expression| RowCheck::Walked(std::borrow::Cow::Owned(expression))).map_err(|err| err.to_string()),
    }
}

/// Retain only the rows BOTH the declared `@read` policy and the call-site
/// `filter:` accept — the policy can only narrow what the call site sees,
/// never widen it. A no-op when neither is declared.
///
/// A predicate that fails to evaluate fails the whole read and leaves no row: a row that could not be judged is
/// never shown, and never read as "not visible".
pub fn apply_read_access(
    rows: &mut Vec<Value>,
    policy: Option<&Policy>,
    filter: Option<&Value>,
    ctx: &BindingContext,
    entity_type: &str,
) -> Result<(), ReadFault> {
    if policy.is_none() && filter.is_none() {
        return Ok(());
    }
    let program_step = ctx.step_role().program_step;
    let before = rows.len();
    let judged = judge_rows(rows, policy, filter, &judged_as(program_step, ctx), entity_type);
    if program_step && policy.is_some() && rows.len() < before {
        tracing::warn!(entity = %entity_type, op = ?PersistOperation::Read, before, after = rows.len(), "access rules dropped rows from the program's read");
    }
    judged
}

fn judge_rows(
    rows: &mut Vec<Value>,
    policy: Option<&Policy>,
    filter: Option<&Value>,
    ctx: &BindingContext,
    entity_type: &str,
) -> Result<(), ReadFault> {
    if let Some(fault) = policy.and_then(|policy| unjudged_policy(policy, ctx)) {
        rows.clear();
        return Err(fault);
    }
    let evaluator = Evaluator::new();
    let before = rows.len();
    let roles = [
        (policy.map(|policy| (policy.value(), Some(policy))), crate::row_query::PredicateRole::Policy),
        (filter.map(|filter| (filter, None)), crate::row_query::PredicateRole::Filter),
    ];
    let checks: Result<Vec<RowCheck>, _> = roles
        .into_iter()
        .filter_map(|(declared, role)| declared.map(|(value, policy)| row_check(value, policy, role, ctx).map_err(|err| (policy.is_some(), err))))
        .collect();
    let checks = match checks {
        Ok(checks) => checks,
        Err((is_rule, err)) => {
            rows.clear();
            return Err(if is_rule {
                ReadFault::unjudged(entity_type, Unjudged::Rule, &err)
            } else {
                ReadFault { entity: entity_type.to_string(), message: format!("the read predicate could not be judged: {err}") }
            });
        }
    };
    if checks.iter().all(|check| matches!(check, RowCheck::Compiled(_))) {
        rows.retain(|row| checks.iter().all(|check| matches!(check, RowCheck::Compiled(predicate) if predicate.matches(row))));
        tracing::debug!(target: orbital_core_base::logging::ns::RUNTIME_FETCH, entity = %entity_type, before, after = rows.len(), "fetch:read-access-applied");
        return Ok(());
    }
    let mut row_ctx = ctx.clone();
    let candidates = std::mem::take(rows);
    for row in candidates {
        let mut keep = checks.iter().all(|check| !matches!(check, RowCheck::Compiled(predicate) if !predicate.matches(&row)));
        row_ctx.entity = SharedEntity::whole(row);
        for (index, check) in checks.iter().enumerate() {
            let RowCheck::Walked(predicate) = check else { continue };
            if !keep {
                break;
            }
            match evaluator.evaluate(predicate, &row_ctx).and_then(|v| Ok(v.boolean()?)) {
                Ok(true) => continue,
                Ok(false) => keep = false,
                Err(err) => {
                    rows.clear();
                    return Err(if policy.is_some() && index == 0 {
                        ReadFault::unjudged(entity_type, Unjudged::Rule, &err)
                    } else {
                        ReadFault { entity: entity_type.to_string(), message: err.to_string() }
                    });
                }
            }
            break;
        }
        let held = std::mem::replace(&mut row_ctx.entity, ctx.entity.clone());
        if keep {
            rows.push(held.into_value());
        }
    }
    tracing::debug!(
        target: orbital_core_base::logging::ns::RUNTIME_FETCH,
        entity = %entity_type,
        before,
        after = rows.len(),
        "fetch:read-access-applied",
    );
    Ok(())
}

/// A read that could not be judged: a predicate that did not evaluate, or a membership read it needs that failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadFault {
    pub entity: String,
    pub message: String,
}

/// What could not be had of an access rule: the outward half of the failure. The cause goes to the log only.
#[derive(Clone, Copy)]
pub(crate) enum Unjudged {
    Memberships,
    Rows,
    Rule,
}

impl Unjudged {
    fn message(self) -> &'static str {
        match self {
            Self::Memberships => "the membership read failed",
            Self::Rows => "the row read failed",
            Self::Rule => "its access rule could not be evaluated",
        }
    }
}

impl ReadFault {
    /// The one outward form of a failure behind an unjudged access rule: `entity` is the program's own name, `cause`
    /// (a store's or the evaluator's text) is logged here and goes nowhere else.
    pub(crate) fn unjudged(entity: &str, what: Unjudged, cause: &dyn std::fmt::Display) -> Self {
        tracing::warn!(entity, error = %cause, "{}; access refused", what.message());
        Self { entity: entity.to_string(), message: what.message().to_string() }
    }
}

impl std::fmt::Display for ReadFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "@Read failed: a read of `{}` could not be judged: {}", self.entity, self.message)
    }
}

/// The one fetch-scoping owner every `FetchHandler` calls: `@read` ∧ `filter:`, then offset, then limit.
/// Returns the row count before offset/limit (the fetch payload's `totalCount`).
pub fn scope_fetched_rows(
    rows: &mut Vec<Value>,
    policy: Option<&Policy>,
    filter: Option<&Value>,
    limit: Option<usize>,
    offset: Option<usize>,
    ctx: &BindingContext,
    entity_type: &str,
) -> Result<usize, ReadFault> {
    apply_read_access(rows, policy, filter, ctx, entity_type)?;
    let total = rows.len();
    if let Some(off) = offset.filter(|o| *o > 0) {
        if off >= rows.len() {
            rows.clear();
        } else {
            rows.drain(..off);
        }
    }
    if let Some(lim) = limit {
        rows.truncate(lim);
    }
    Ok(total)
}

/// A declared access policy refused a mutation: the typed fact a persist failure's `denied` code is set from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessDenied(pub String);

impl AccessDenied {
    pub fn into_message(self) -> String {
        self.0
    }
}

impl std::fmt::Display for AccessDenied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Check a declared `@create`/`@update`/`@delete` directive against the row
/// the operation targets. `row` is the incoming data for `Create` (no row
/// exists yet) or the EXISTING row fetched fresh for `Update`/`Delete`.
/// `Read` is not a valid argument here — reads go through [`apply_read_access`].
///
/// Returns `Ok(())` when no policy is declared (today's behavior, unchanged)
/// or the policy evaluates truthy; `Err` denies the mutation: [`Denied::Access`] when the policy said no,
/// [`Denied::Unjudged`] when it could not be evaluated (fail-closed, same rule as reads).
pub fn check_mutation_access(
    operation: PersistOperation,
    row: &Value,
    policy: Option<&Policy>,
    ctx: &BindingContext,
    entity_type: &str,
) -> Result<(), Denied> {
    let Some(policy) = policy else {
        return Ok(());
    };
    let predicate = policy.expression().map_err(|err| Denied::unevaluated(operation, "access policy", entity_type, &err))?;
    if let Some(fault) = unjudged_held(predicate, ctx) {
        return Err(Denied::Unjudged(AccessDenied(fault.to_string())));
    }
    let mut row_ctx = ctx.clone();
    row_ctx.set_entity(row.clone());
    let evaluator = Evaluator::new();
    match evaluator.evaluate(predicate, &row_ctx).and_then(|v| Ok(v.boolean()?)) {
        Ok(true) => Ok(()),
        Ok(false) => Err(Denied::Access(AccessDenied(format!(
            "@{operation:?} denied: the declared access policy for `{entity_type}` rejected this row"
        )))),
        Err(err) => Err(Denied::unevaluated(operation, "access policy", entity_type, &err)),
    }
}

/// The entity's fields that carry their own `@update`, as (name, rule), in declaration order.
pub fn field_update_rules(entity: &EntityDefinition) -> Vec<(String, FieldUpdate)> {
    entity
        .fields
        .iter()
        .filter_map(|f| Some((f.name.clone()?, f.update.clone()?)))
        .collect()
}

/// The `@update` rules of one entity that a write of `patch` over `existing` is bound by, and the fields it changes.
/// A field whose value the write leaves as it is is not changed: a patch naming a field with its current value
/// (a missing current value reads null) does not ask its rule.
pub fn changed_fields(existing: &Value, patch: &Value) -> Vec<String> {
    let Some(patch) = patch.as_object() else {
        return Vec::new();
    };
    let current = existing.as_object();
    patch
        .iter()
        .filter(|(name, value)| {
            let before = current.and_then(|row| row.get(*name)).unwrap_or(&Value::Null);
            before != *value
        })
        .map(|(name, _)| name.to_string())
        .collect()
}

/// What a create must still pass once `@create server` has been read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreateRule {
    /// A program-session step of an entity declared `@create server` with no predicate.
    Allowed,
    /// The `@create` predicate decides.
    CheckPredicate,
}

/// The create rule of an entity: `@create server` refuses a viewer's step, and a declared `@create` predicate judges
/// every step it admits, the program's included, so beside `server` both must hold.
pub fn create_rule(create_server: Option<&str>, has_predicate: bool, program_step: bool, entity_type: &str) -> Result<CreateRule, AccessDenied> {
    match create_server {
        Some(reason) if !program_step => Err(AccessDenied(format!(
            "@Create denied: `{entity_type}` rows are created only by a program-session step ({reason})"
        ))),
        Some(_) if !has_predicate => Ok(CreateRule::Allowed),
        _ => Ok(CreateRule::CheckPredicate),
    }
}

/// Check the fields a write changes against their own `@update`. `existing` is the row before the write
/// (`@entity`), `changed` the names [`changed_fields`] found. A `server` field is refused unless `program_step` (the
/// write runs in a program-session step); a predicate field is refused when it does not hold. Fail-closed like the
/// entity directive.
pub fn check_field_updates(
    existing: &Value,
    changed: &[String],
    rules: &[(String, FieldUpdate)],
    program_step: bool,
    ctx: &BindingContext,
    entity_type: &str,
) -> Result<(), Denied> {
    for (field, rule) in rules {
        if !changed.contains(field) {
            continue;
        }
        match rule {
            FieldUpdate::Server(reason) => {
                if !program_step {
                    return Err(Denied::Access(AccessDenied(format!(
                        "@Update denied: `{entity_type}.{field}` is written only by a program-session step ({reason})"
                    ))));
                }
            }
            FieldUpdate::Policy(predicate) => {
                if let Some(fault) = unjudged_held(predicate, ctx) {
                    return Err(Denied::Unjudged(AccessDenied(fault.to_string())));
                }
                let mut row_ctx = ctx.clone();
                row_ctx.set_entity(existing.clone());
                match Evaluator::new().evaluate(predicate, &row_ctx).and_then(|v| Ok(v.boolean()?)) {
                    Ok(true) => {}
                    Ok(false) => {
                        return Err(Denied::Access(AccessDenied(format!(
                            "@Update denied: the declared `@update` of `{entity_type}.{field}` rejected this write"
                        ))))
                    }
                    Err(err) => {
                        let named = format!("{entity_type}.{field}");
                        return Err(Denied::unevaluated(PersistOperation::Update, "`@update`", &named, &err));
                    }
                }
            }
        }
    }
    Ok(())
}

/// The entity's `@derived` fields as (name, expression), in declaration order.
pub fn derived_field_exprs(entity: &EntityDefinition) -> Vec<(String, SExpression)> {
    entity
        .fields
        .iter()
        .filter_map(|f| Some((f.name.clone()?, f.derived.clone()?)))
        .collect()
}

/// A `@derived` field whose expression could not be computed: the write fails, nothing is stored as null.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DerivedFailure(pub String);

/// `row` with every `@derived` field computed from it, in declaration order (a later field may read an earlier
/// one). `@entity` is bound to the row as it stands; a value the caller supplied for a derived field is replaced.
/// An expression that fails to evaluate is a [`DerivedFailure`] naming the field.
pub fn apply_derived(
    derived: &[(String, SExpression)],
    row: &Value,
    ctx: &BindingContext,
    operation: PersistOperation,
    entity_type: &str,
) -> Result<Value, DerivedFailure> {
    if derived.is_empty() {
        return Ok(row.clone());
    }
    let mut fields = row.as_object().cloned().unwrap_or_default();
    let evaluator = Evaluator::new();
    for (name, expr) in derived {
        let mut row_ctx = ctx.clone();
        row_ctx.set_entity(Value::object(fields.clone()));
        let value = evaluator.evaluate(expr, &row_ctx).map_err(|err| {
            DerivedFailure(format!(
                "persist {operation:?} {entity_type}: derived field `{name}` could not be computed ({err})"
            ))
        })?;
        fields.insert(name.clone().into(), value);
    }
    Ok(Value::object(fields))
}

/// Names of the entity's `@intrinsic` fields.
pub fn intrinsic_field_names(entity: &EntityDefinition) -> Vec<String> {
    entity
        .fields
        .iter()
        .filter(|f| f.intrinsic == Some(true))
        .filter_map(|f| f.name.clone())
        .collect()
}

/// Names of `entity`'s `persist create`-required columns: a field declaring
/// `required: true`, excluding [`crate::schema::FRAMEWORK_STAMPED_FIELDS`],
/// any `@intrinsic` field, any field declaring a `default` (a create stores
/// it in), and any field carrying `merged_from` (a field the inline phase's
/// rebind merge added from an imported atom's entity, never authored by this
/// entity's own writer — the atom's own effects satisfy its own `!`, and
/// requiring it of every host `persist create` would fail on a column the
/// host never declared) — the definition shared with `@almadar/runtime`'s
/// `missingRequiredFields`.
pub fn required_create_field_names(entity: &EntityDefinition) -> Vec<String> {
    entity.required_create_field_names()
}

/// Which of `required` are missing from `data` — key absent, or `null`/`""`.
/// A no-op (`[]`) when `required` is empty.
pub fn missing_required_fields(required: &[String], data: &Value) -> Vec<String> {
    let obj = data.as_object();
    required
        .iter()
        .filter(|name| {
            let value = obj.and_then(|o| o.get(name.as_str()));
            matches!(value, None | Some(Value::Null)) || matches!(value, Some(Value::String(s)) if s.is_empty())
        })
        .cloned()
        .collect()
}

/// What counts as a blank value in a row being made: `null` (or absent) only, or the empty text as well.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Blank {
    Null,
    NullOrEmpty,
}

impl Blank {
    fn holds(self, value: Option<&Value>) -> bool {
        match value {
            None | Some(Value::Null) => true,
            Some(Value::String(text)) => self == Self::NullOrEmpty && text.is_empty(),
            Some(_) => false,
        }
    }
}

/// `@intrinsic` fields are the trait's frame, never a column: a write leaves them out.
fn without_intrinsic(row: &Value, intrinsic: &[String]) -> Value {
    match row {
        Value::Object(fields) if fields.keys().any(|k| intrinsic.contains(k)) => Value::Object(
            fields
                .iter()
                .filter(|(k, _)| !intrinsic.contains(k))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// The one door every row passes to be written: `row` with the entity's `@intrinsic` fields left out, then the
/// stamps `op` sets, the `@now` defaults and the literal defaults (a create only), each set where the row leaves the
/// field blank. A persist, an authored instance and a host seed make their rows here (EXEC-DATA-1, EXEC-STEP-8).
/// `blank` decides stamps and `@now` defaults; a literal default fills an absent or `null` field only.
pub fn prepare_new_row(
    policies: &EntityAccessPolicies,
    op: PersistOperation,
    row: &Value,
    now_ms: f64,
    blank: Blank,
) -> Value {
    let Value::Object(mut fields) = without_intrinsic(row, &policies.intrinsic_fields) else {
        return row.clone();
    };
    let stamped = |name: &str| match op {
        PersistOperation::Create => policies.now_defaults.iter().all(|(now, _)| now.as_str() != name),
        PersistOperation::Upsert => true,
        PersistOperation::Update => name == "updatedAt",
        PersistOperation::Delete | PersistOperation::Read => false,
    };
    for (name, shape) in policies.stamps.iter().filter(|(name, _)| stamped(name)) {
        if blank.holds(fields.get(name.as_str())) {
            fields.insert(name.clone().into(), shape.value(now_ms));
        }
    }
    if op == PersistOperation::Create {
        for (name, shape) in &policies.now_defaults {
            if blank.holds(fields.get(name.as_str())) {
                fields.insert(name.clone().into(), shape.value(now_ms));
            }
        }
        for (name, value) in &policies.declared_defaults {
            if Blank::Null.holds(fields.get(name.as_str())) {
                fields.insert(name.clone().into(), value.clone());
            }
        }
    }
    Value::Object(fields)
}

/// Who acts in a write, as the facts the access rules read: the program-session step (EXEC-FIELD-1/2), the run with
/// no identity bound and the program's `[identity]` roster (EXEC-FIELD-4). `exempt_anonymous` is the program acting,
/// which EXEC-FIELD-4 does not bind.
#[derive(Debug, Clone, Copy, Default)]
pub struct WriteActor {
    pub program_step: bool,
    pub unbound: bool,
    pub roster: bool,
    pub exempt_anonymous: bool,
}

/// Whether a plan is a write about to happen, or a question about one (`access-check`, a host's check): a question
/// leaves out what is about the row's completeness, not who may write it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteMode {
    Apply,
    Ask,
}

/// The row a write changes, as far as the plan may read it: none, the row `@derived` fields are computed over (the
/// store enforces the directive on it), or the row the directive and the field rules are tested on.
#[derive(Debug, Clone, Copy)]
pub enum Existing<'a> {
    Absent,
    Derive(&'a Value),
    Check(&'a Value),
}

/// Why a write has no plan: an access rule refused it or could not be evaluated, a required column is missing, or a
/// `@derived` field failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Denied {
    Access(AccessDenied),
    /// The rule could not be evaluated: nobody was judged. The write is refused all the same.
    Unjudged(AccessDenied),
    Missing(String),
    Derived(String),
}

impl Denied {
    /// A declared rule that did not evaluate: `rule` and `named` are the program's own, `cause` goes to the log only.
    fn unevaluated(operation: PersistOperation, rule: &str, named: &str, cause: &dyn std::fmt::Display) -> Self {
        tracing::warn!(named, operation = ?operation, error = %cause, "access rule failed to evaluate; write denied");
        let of = if rule == "access policy" { "for" } else { "of" };
        Self::Unjudged(AccessDenied(format!("@{operation:?} denied: the declared {rule} {of} `{named}` could not be evaluated")))
    }

    pub fn into_message(self) -> String {
        match self {
            Self::Access(denied) | Self::Unjudged(denied) => denied.into_message(),
            Self::Missing(message) | Self::Derived(message) => message,
        }
    }
}

/// A write that passed every rule that reads only the data and the row: the data to store, and the row `@derived`
/// fields computed (a create's own row, an update's row as it will stand) when the entity has any.
#[derive(Debug, Clone, PartialEq)]
pub struct Planned {
    pub data: Value,
    pub derived_row: Option<Value>,
}

/// EXEC-FIELD-4: the anonymous viewer's write is refused unless `@<op> anyone` opens it; the first check of any write.
pub fn admit_write(
    policies: &EntityAccessPolicies,
    entity: &str,
    op: PersistOperation,
    actor: WriteActor,
) -> Result<(), AccessDenied> {
    let open = match op {
        PersistOperation::Create => policies.create_anyone,
        PersistOperation::Upsert => policies.create_anyone && policies.update_anyone,
        PersistOperation::Update => policies.update_anyone,
        PersistOperation::Delete => policies.delete_anyone,
        PersistOperation::Read => true,
    };
    check_anonymous_write(op, open, actor.roster, actor.exempt_anonymous, actor.unbound, entity)
}

/// The entity's `@update` on the row as it stands, then the `@update` of each field the write changes. No step skips
/// either.
pub fn check_update_write(
    policies: &EntityAccessPolicies,
    existing: &Value,
    patch: &Value,
    program_step: bool,
    ctx: &BindingContext,
    entity: &str,
) -> Result<(), Denied> {
    // A `@derived` value is the kernel's recomputation of the other fields, never a change the step made.
    let changed: Vec<String> = changed_fields(existing, patch)
        .into_iter()
        .filter(|field| !policies.derived_fields.iter().any(|(name, _)| name == field))
        .collect();
    tracing::debug!(entity, program_step, ?changed, user = ?ctx.resolve("user.id"), "persist update access");
    let ctx = &*judged_as(program_step, ctx);
    if policies.update.is_some() {
        check_mutation_access(PersistOperation::Update, existing, policies.update.as_ref(), ctx, entity)?;
    }
    check_field_updates(existing, &changed, &policies.field_updates, program_step, ctx, entity)
}

/// EXEC-FIELD-1: the step owner travels in the step's context, so a write rule (`@create`, `@update`, `@delete`)
/// reads whether the program acts as `@user.program`; a viewer's step carries no such fact (G-STD-686).
pub(crate) fn write_context(operation: PersistOperation, ctx: &BindingContext) -> std::borrow::Cow<'_, BindingContext> {
    if operation == PersistOperation::Read {
        std::borrow::Cow::Borrowed(ctx)
    } else {
        judged_as(ctx.step_role().program_step, ctx)
    }
}

/// `@user.program` is the kernel's fact: present on a program step, and on no other, whatever the viewer's row holds.
fn judged_as(program_step: bool, ctx: &BindingContext) -> std::borrow::Cow<'_, BindingContext> {
    let fields = match &*ctx.user {
        Value::Object(fields) => Some(fields),
        _ => None,
    };
    if program_step {
        return match fields.and_then(|fields| fields.get("program")) {
            Some(Value::Bool(true)) => std::borrow::Cow::Borrowed(ctx),
            _ => std::borrow::Cow::Owned(with_program_fact(ctx)),
        };
    }
    match fields {
        Some(fields) if fields.contains_key("program") => {
            let mut map = (**fields).clone();
            map.shift_remove("program");
            let mut stripped = ctx.clone();
            stripped.set_user(Value::object(map));
            std::borrow::Cow::Owned(stripped)
        }
        _ => std::borrow::Cow::Borrowed(ctx),
    }
}

pub(crate) fn with_program_fact(ctx: &BindingContext) -> BindingContext {
    let mut stamped = ctx.clone();
    stamped.set_user(user_with_program(&ctx.user));
    stamped
}

/// `user` carrying the kernel's `program: true`.
pub(crate) fn user_with_program(user: &Value) -> Value {
    match user {
        Value::Object(fields) => {
            let mut map = (**fields).clone();
            map.insert("program".into(), Value::Bool(true));
            Value::object(map)
        }
        // A boot or tick step binds no user; it is the program's all the same.
        _ => {
            let mut map = orbital_core_base::value::ValueMap::default();
            map.insert("program".into(), Value::Bool(true));
            Value::object(map)
        }
    }
}

/// The write [`plan_write`] plans.
pub struct WritePlan<'a> {
    pub policies: Option<&'a EntityAccessPolicies>,
    pub entity: &'a str,
    pub op: PersistOperation,
    pub data: &'a Value,
    pub existing: Existing<'a>,
    pub actor: WriteActor,
    pub mode: WriteMode,
}

/// The one plan of a write: the anonymous check, the row made ([`prepare_new_row`]), the `@derived` fields, then the
/// rules that read the data (required columns, `@create server`, `@create`) or the row (`@update`, the field rules,
/// `@delete`). A persist, a batch op, `access-check` and a host's check all plan here. An entity the kernel does not
/// know (`policies` none) has no rules: its data is the plan.
pub fn plan_write(write: WritePlan<'_>, ctx: &BindingContext) -> Result<Planned, Denied> {
    let (entity, op, program_step) = (write.entity, write.op, write.actor.program_step);
    let planned = plan_judged_write(write, ctx);
    if let (true, Err(Denied::Access(denied) | Denied::Unjudged(denied))) = (program_step, &planned) {
        tracing::warn!(entity, ?op, denied = %denied.0, "the program's write was denied");
    }
    planned
}

fn plan_judged_write(write: WritePlan<'_>, ctx: &BindingContext) -> Result<Planned, Denied> {
    let WritePlan { policies, entity, op, data, existing, actor, mode } = write;
    let Some(policies) = policies else {
        return Ok(Planned { data: data.clone(), derived_row: None });
    };
    admit_write(policies, entity, op, actor).map_err(Denied::Access)?;
    if policies.waives(op) {
        return Err(Denied::Access(AccessDenied(format!(
            "@{op:?} denied: `{entity}` declares `@{op:?} none`, so nobody makes this write"
        ))));
    }
    if !policies.states(op) {
        return Err(Denied::Access(AccessDenied(format!(
            "@{op:?} denied: `{entity}` states no @{op:?} rule, so nobody makes this write (deny by default)"
        ))));
    }
    let prepared = prepare_new_row(policies, op, data, ctx.now_millis(), Blank::Null);
    let computes = matches!(op, PersistOperation::Create | PersistOperation::Upsert)
        || (op == PersistOperation::Update && !matches!(existing, Existing::Absent));
    if let Some(fault) = policies.derived_fields.iter().filter(|_| computes).find_map(|(_, expr)| unjudged_held(expr, ctx)) {
        return Err(Denied::Unjudged(AccessDenied(fault.to_string())));
    }
    let (data, derived_row) = if policies.derived_fields.is_empty() {
        (prepared, None)
    } else {
        match op {
            PersistOperation::Create | PersistOperation::Upsert => {
                let computed = apply_derived(&policies.derived_fields, &prepared, ctx, op, entity)
                    .map_err(|failure| Denied::Derived(failure.0))?;
                (computed.clone(), Some(computed))
            }
            PersistOperation::Update => match existing {
                Existing::Derive(row) | Existing::Check(row) => {
                    let mut merged = row.as_object().cloned().unwrap_or_default();
                    for (field, value) in prepared.as_object().cloned().unwrap_or_default() {
                        merged.insert(field, value);
                    }
                    let computed = apply_derived(&policies.derived_fields, &Value::object(merged), ctx, op, entity)
                        .map_err(|failure| Denied::Derived(failure.0))?;
                    let mut patch = prepared.as_object().cloned().unwrap_or_default();
                    for (name, _) in &policies.derived_fields {
                        if let Some(value) = computed.as_object().and_then(|o| o.get(name)) {
                            patch.insert(name.clone().into(), value.clone());
                        }
                    }
                    (Value::object(patch), Some(computed))
                }
                Existing::Absent => (prepared, None),
            },
            PersistOperation::Delete | PersistOperation::Read => (prepared, None),
        }
    };
    match op {
        PersistOperation::Create | PersistOperation::Upsert => {
            if mode == WriteMode::Apply {
                let missing = missing_required_fields(&policies.required_create_fields, &data);
                if !missing.is_empty() {
                    return Err(Denied::Missing(format!(
                        "persist create {entity}: required field(s) {} missing",
                        missing.join(", ")
                    )));
                }
            }
            let policy = policies.create.as_ref();
            match create_rule(policies.create_server.as_deref(), policy.is_some(), actor.program_step, entity).map_err(Denied::Access)? {
                CreateRule::Allowed => {}
                CreateRule::CheckPredicate => {
                    check_mutation_access(PersistOperation::Create, &data, policy, &write_context(op, ctx), entity)?;
                }
            }
        }
        PersistOperation::Update => {
            if let Existing::Check(row) = existing {
                check_update_write(policies, row, &data, actor.program_step, ctx, entity)?;
            }
        }
        PersistOperation::Delete => {
            if let (Existing::Check(row), Some(policy)) = (existing, policies.delete.as_ref()) {
                check_mutation_access(PersistOperation::Delete, row, Some(policy), &write_context(op, ctx), entity)?;
            }
        }
        PersistOperation::Read => {}
    }
    Ok(Planned { data, derived_row })
}

/// Whom a row leaving the kernel is judged for; `program` is the kernel's fact, never read from `user`.
#[derive(Clone, Copy)]
pub(crate) struct Judge<'a> {
    pub user: &'a Value,
    pub program: bool,
    /// The step the judging is part of: what it reads of the store is that step's ask, so it parks with it.
    pub step: Option<&'a BindingContext>,
}

/// Where a read runs. `client_step`: its rows reach a client (a client-run step, or a read on behalf of a viewer),
/// which an `@read server` entity refuses.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReadSite {
    pub client_step: bool,
}

impl ReadSite {
    pub const VIEWER: Self = Self { client_step: true };

    /// The site of the step `ctx` belongs to.
    pub fn of(ctx: &BindingContext) -> Self {
        Self { client_step: ctx.step_role().client_step }
    }
}

/// What the read gate decided for one entity.
#[derive(Debug, Clone, PartialEq)]
pub enum ReadScope {
    /// No `@read` applies to this read.
    Unscoped,
    /// The `@read` policy every row must satisfy.
    Scoped(Policy),
    /// The read is refused with this message.
    Refused(String),
}

/// The one gate of a read: `@read server` refuses a read whose rows reach a client; every read, the program's
/// included, is refused on `@read none` or no statement and scoped by the entity's `@read`. Every door that returns
/// rows asks here.
pub fn read_gate(policies: Option<&EntityAccessPolicies>, entity: &str, site: ReadSite) -> ReadScope {
    let Some(policies) = policies else {
        return ReadScope::Unscoped;
    };
    if site.client_step && policies.read_server.is_some() {
        return ReadScope::Refused(format!(
            "{entity} declares `@read server`, so only a server trait reads it; these rows would reach a client"
        ));
    }
    if policies.waives(PersistOperation::Read) {
        return ReadScope::Refused(format!("{entity} declares `@read none`, so nobody reads it"));
    }
    if !policies.states(PersistOperation::Read) {
        return ReadScope::Refused(format!("{entity} states no @read rule, so nobody reads it (deny by default)"));
    }
    match policies.read.as_ref() {
        Some(policy) => ReadScope::Scoped(policy.clone()),
        None => ReadScope::Unscoped,
    }
}

/// The binding root a policy reads a viewer's memberships through: `@held.<Entity>.<field>`.
const HELD_ROOT: &str = "held";

/// The `(Entity, field)` of every `@held.<Entity>.<field>` binding `policy` names, in document order. A binding of
/// that root with any other shape names nothing here, so it stays unbound and the policy refuses.
fn held_references(policy: &Value, out: &mut Vec<(String, String)>) {
    match policy {
        Value::String(s) => {
            let Some(path) = s.strip_prefix("@held.") else { return };
            if let Some((entity, field)) = path.split_once('.') {
                let named = (entity.to_string(), field.to_string());
                if !entity.is_empty() && !field.is_empty() && !field.contains(['.', '[']) && !out.contains(&named) {
                    out.push(named);
                }
            }
        }
        Value::Array(items) => items.view().iter().for_each(|item| held_references(&item, out)),
        Value::Object(map) => map.values().for_each(|item| held_references(item, out)),
        _ => {}
    }
}

/// The entities whose memberships `directives` read.
pub(crate) fn held_entities(directives: &[&Value]) -> impl Iterator<Item = String> {
    let mut references = Vec::new();
    directives.iter().for_each(|directive| held_references(directive, &mut references));
    references.into_iter().map(|(entity, _)| entity)
}

/// Whether `policy` names an `@held.<Entity>.<field>` binding: a policy only the kernel that holds the store decides.
pub fn names_held(policy: &Value) -> bool {
    let mut references = Vec::new();
    held_references(policy, &mut references);
    !references.is_empty()
}

/// The rows of `entity` whose `identity_field` is `viewer`, read straight from the store: not scoped by `entity`'s own
/// `@read` (the membership relation is the kernel's to read). `Err` when the store failed.
fn memberships_of(source: &dyn crate::entity_source::EntitySource, entity: &str, identity_field: &str, viewer: &Value) -> Result<Vec<Value>, String> {
    use crate::entity_source::QueryAnswer;
    use orbital_core_base::row_set::{row_field, same_value, RowCompareOp, RowPredicate, RowQuery};
    let query = RowQuery {
        filter: Some(RowPredicate::Compare { field: identity_field.to_string(), op: RowCompareOp::Eq, value: viewer.clone() }),
        ..RowQuery::default()
    };
    match source.query_page(entity, &query) {
        QueryAnswer::Rows(page) => Ok(page.rows),
        QueryAnswer::Failed(message) => Err(message),
        QueryAnswer::Declined(_) => {
            let mut held = Vec::new();
            source.scan(entity, &mut |row| {
                if row_field(row, identity_field).as_deref().is_some_and(|value| same_value(value, viewer)) {
                    held.push((**row).clone());
                }
                crate::row_query::ScanControl::Continue
            })?;
            Ok(held)
        }
    }
}

/// `rows`, the viewer's stored rows of an entity, as the `planned` writes not yet landed leave them.
fn after_writes(
    rows: &mut Vec<Value>,
    planned: &[&RowWriteOp],
    source: &dyn crate::entity_source::EntitySource,
    (entity, identity_field, viewer): (&str, &str, &Value),
) -> Result<(), String> {
    use crate::row_query::{apply_write, touched_ids, CreateIds, RowTable};
    use orbital_core_base::row_set::{row_field, same_value};
    let writes = || planned.iter().filter(|op| op.entity_type() == entity);
    if writes().next().is_none() {
        return Ok(());
    }
    let touched: Vec<String> = writes().flat_map(|op| touched_ids(op)).collect();
    let mut table = RowTable::default();
    for id in &touched {
        if let Some(row) = source.find(entity, id)? {
            table.insert(id.clone(), row);
        }
    }
    let mut vocabulary = orbital_core_base::intern::KeyVocabulary::default();
    for op in writes() {
        // A write the store would refuse fails the whole batch there.
        apply_write(&mut table, op, &mut CreateIds::Strict, &mut vocabulary);
    }
    let own = |row: &Value| row_field(row, identity_field).as_deref().is_some_and(|value| same_value(value, viewer));
    rows.retain_mut(|row| {
        let Some(id) = row_field(row, "id").and_then(|id| id.as_str().map(str::to_string)) else { return true };
        if !touched.contains(&id) {
            return true;
        }
        match table.shift_remove(&id).filter(|next| own(next)) {
            Some(next) => {
                *row = (*next).clone();
                true
            }
            None => false,
        }
    });
    rows.extend(table.values().filter(|row| own(row)).map(|row| (**row).clone()));
    Ok(())
}

/// EXEC-FIELD-5: binds `@held.<Entity>.<field>` for the access directive `policy`: the `<field>` values, without
/// repeats and in the store's order, over the viewer's own rows of `<Entity>`, where the viewer's own rows are those
/// whose one relation field to the `[identity]` entity (`identity_fields`, entity name to field name) is `@user.id`.
/// The returned context is `ctx` with that one binding added, so a read compiles `array/includes` over it to a pushed
/// `Member` and a write evaluates it against the incoming data or the existing row. Resolved afresh on every call:
/// a membership written earlier in the same step counts.
///
/// A policy that names no `@held` binding gets `ctx` back and the store is not asked. Anonymous (`@user.id` absent,
/// empty or `anonymous`) holds nothing and the store is not asked. A membership read that fails, or an entity with no
/// declared identity field, leaves its binding unresolved: the policy then refuses (fail closed). A membership read
/// still waiting on the host is neither: it is the `Err`, and the step asks nothing that depends on it.
pub fn resolve_held(
    policy: &Value,
    identity_fields: &HashMap<String, String>,
    source: &dyn crate::entity_source::EntitySource,
    ctx: &BindingContext,
) -> Result<BindingContext, String> {
    resolve_memberships(policy, &[], identity_fields, source, ctx).map(|(bound, _)| bound).map_err(|waiting| waiting.message)
}

/// [`resolve_held`] with the first membership read that failed; `Err` is a membership read still awaited.
fn resolve_memberships(
    policy: &Value,
    planned: &[&RowWriteOp],
    identity_fields: &HashMap<String, String>,
    source: &dyn crate::entity_source::EntitySource,
    ctx: &BindingContext,
) -> Result<(BindingContext, Option<ReadFault>), ReadFault> {
    let mut references = Vec::new();
    held_references(policy, &mut references);
    if references.is_empty() {
        return Ok((ctx.clone(), None));
    }
    let mut fault = None;
    let viewer = ctx.resolve("user.id").filter(|id| id.as_str().is_some_and(|id| !id.is_empty() && id != orbital_core_base::viewer::ANONYMOUS));
    let mut by_entity: Vec<(String, Option<Vec<Value>>)> = Vec::new();
    for (entity, _) in &references {
        if by_entity.iter().any(|(name, _)| name == entity) {
            continue;
        }
        let rows = match (&viewer, identity_fields.get(entity)) {
            (None, _) => Some(Vec::new()),
            (Some(_), None) => {
                tracing::warn!(entity = %entity, "`@held` names an entity with no relation field to the identity entity; policy refuses");
                fault.get_or_insert_with(|| ReadFault { entity: entity.clone(), message: "no relation field to the identity entity".into() });
                None
            }
            (Some(viewer), Some(field)) => match memberships_of(source, entity, field, viewer).and_then(|mut rows| {
                after_writes(&mut rows, planned, source, (entity, field, viewer)).map(|()| rows)
            }) {
                Ok(rows) => Some(rows),
                // A read still awaited is no failure: nothing to log, the step parks.
                Err(_) if source.awaiting() => {
                    return Err(ReadFault { entity: entity.clone(), message: Unjudged::Memberships.message().to_string() })
                }
                Err(message) => {
                    fault.get_or_insert_with(|| ReadFault::unjudged(entity, Unjudged::Memberships, &message));
                    None
                }
            },
        };
        by_entity.push((entity.clone(), rows));
    }
    let mut held = orbital_core_base::value::ValueMap::default();
    for (entity, rows) in &by_entity {
        let Some(rows) = rows else { continue };
        let mut fields = orbital_core_base::value::ValueMap::default();
        for (named, field) in &references {
            if named != entity {
                continue;
            }
            let mut values: Vec<Value> = Vec::new();
            for row in rows {
                if let Some(value) = orbital_core_base::row_set::row_field(row, field).filter(|v| !v.is_null()) {
                    if !values.contains(&*value) {
                        values.push(value.into_owned());
                    }
                }
            }
            fields.insert(field.clone().into(), Value::array(values));
        }
        held.insert(entity.clone().into(), Value::object(fields));
    }
    let mut bound = ctx.clone();
    bound.set_local(HELD_ROOT, Value::object(held));
    Ok((bound, fault))
}

/// Each entity's one relation field to the `[identity]` entity, entity name to field name: an entity with exactly one
/// such field has an entry, one with none or several has none (`@held` then refuses). Built once at registration and
/// read by every site that evaluates an access policy. Over `defs` and over the entities the programs only expect: an `expects entity <Name> { .. }`
/// of a name no definition in `defs` declares contributes its declared shape the same way, and an
/// `expects entity <Name> [identity]` names the identity entity when no definition does. An atom replayed alone
/// declares `Person [identity]` and `ChannelMember` only as expectations, and `@held` reads them all the same.
pub fn identity_fields_expecting<'a>(
    defs: impl Iterator<Item = &'a EntityDefinition> + Clone,
    expects: impl Iterator<Item = &'a orbital_core_base::schema::ExpectDeclaration> + Clone,
) -> HashMap<String, String> {
    use orbital_core_base::schema::ExpectDeclaration;
    let identity = defs
        .clone()
        .find(|def| def.identity)
        .map(|def| def.name.as_str())
        .or_else(|| expects.clone().find_map(|e| match e {
            ExpectDeclaration::Identity { name: Some(name), .. } => Some(name.as_str()),
            _ => None,
        }));
    let Some(identity) = identity else { return HashMap::new() };
    let relation_to_identity = |fields: &[orbital_core_base::schema::types::FieldDefinition]| {
        let mut related = fields.iter().filter(|field| {
            field.intrinsic != Some(true) && field.relation.as_ref().is_some_and(|relation| relation.entity == identity)
        });
        let field = related.next()?;
        if related.next().is_some() {
            return None;
        }
        field.name.clone()
    };
    let mut out: HashMap<String, String> = defs
        .clone()
        .filter_map(|def| Some((def.name.clone(), relation_to_identity(&def.fields)?)))
        .collect();
    for expected in expects {
        let (name, shape) = match expected {
            ExpectDeclaration::Entity { name, shape: Some(shape), .. } => (name, shape),
            ExpectDeclaration::Identity { name: Some(name), shape: Some(shape), .. } => (name, shape),
            _ => continue,
        };
        if defs.clone().any(|def| &def.name == name) {
            continue;
        }
        if let Some(field) = relation_to_identity(shape) {
            out.insert(name.clone(), field);
        }
    }
    out
}

/// The directives of `policies` an `operation` evaluates: `@read` for a read, `@create` for a create, `@update` for an
/// update, both for an upsert, `@delete` for a delete.
pub fn directives_of(policies: &EntityAccessPolicies, operation: PersistOperation) -> Vec<&Value> {
    let named: [Option<&Policy>; 2] = match operation {
        PersistOperation::Read => [policies.read.as_ref(), None],
        PersistOperation::Create => [policies.create.as_ref(), None],
        PersistOperation::Update => [policies.update.as_ref(), None],
        PersistOperation::Upsert => [policies.create.as_ref(), policies.update.as_ref()],
        PersistOperation::Delete => [policies.delete.as_ref(), None],
    };
    named.into_iter().flatten().map(Policy::value).collect()
}

/// The field `@update` predicates and `@derived` expressions an `operation` evaluates that read `@held`: with
/// [`directives_of`] and a persist's `where:`, the rules its memberships are bound for.
pub fn held_rules_of(policies: &EntityAccessPolicies, operation: PersistOperation) -> Vec<Value> {
    let (derives, updates) = match operation {
        PersistOperation::Create => (true, false),
        PersistOperation::Update | PersistOperation::Upsert => (true, true),
        PersistOperation::Read | PersistOperation::Delete => (false, false),
    };
    let fields = policies.field_updates.iter().filter(|_| updates).filter_map(|(_, rule)| match rule {
        FieldUpdate::Policy(predicate) => Some(predicate),
        FieldUpdate::Server(_) => None,
    });
    let derived = policies.derived_fields.iter().filter(|_| derives).map(|(_, expr)| expr);
    fields
        .chain(derived)
        .filter(|rule| reads_root(rule, &|root| root == HELD_ROOT))
        .map(|rule| Value::from(rule.clone()))
        .collect()
}

/// `ctx` with `@held` bound for `directives` ([`resolve_held`]): the one door every site that evaluates or compiles an
/// access policy passes its context through. `ctx` itself, no store read, when no directive names `@held`. A failed or
/// still awaited membership read, or an entity `@held` cannot key by the viewer, comes back as the fault.
pub fn bind_held_read<'a>(
    directives: &[&Value],
    identity_fields: &HashMap<String, String>,
    source: &dyn crate::entity_source::EntitySource,
    ctx: &'a BindingContext,
) -> (std::borrow::Cow<'a, BindingContext>, Option<ReadFault>) {
    bind_memberships(directives, &[], identity_fields, source, ctx)
        .unwrap_or_else(|waiting| (std::borrow::Cow::Borrowed(ctx), Some(waiting)))
}

fn bind_memberships<'a>(
    directives: &[&Value],
    planned: &[&RowWriteOp],
    identity_fields: &HashMap<String, String>,
    source: &dyn crate::entity_source::EntitySource,
    ctx: &'a BindingContext,
) -> Result<(std::borrow::Cow<'a, BindingContext>, Option<ReadFault>), ReadFault> {
    let mut references = Vec::new();
    directives.iter().for_each(|directive| held_references(directive, &mut references));
    if references.is_empty() {
        return Ok((std::borrow::Cow::Borrowed(ctx), None));
    }
    let named = Value::array(directives.iter().map(|directive| (*directive).clone()).collect::<Vec<Value>>());
    let (bound, fault) = resolve_memberships(&named, planned, identity_fields, source, ctx)?;
    Ok((std::borrow::Cow::Owned(bound), fault))
}

/// The local a write's or read's context carries a membership fault in, until a rule that reads `@held` judges it.
/// No `.lolo` name can spell it.
const HELD_FAULT: &str = "held:fault";

/// The membership fault `ctx` carries, when `rule` reads `@held` anywhere: the rule cannot be judged.
fn unjudged_held(rule: &SExpression, ctx: &BindingContext) -> Option<ReadFault> {
    let fault = ctx.resolve(HELD_FAULT)?;
    if !reads_root(rule, &|root| root == HELD_ROOT) {
        return None;
    }
    let text = |key: &str| fault.get_path(key).as_deref().and_then(Value::as_str).unwrap_or_default().to_string();
    Some(ReadFault { entity: text("entity"), message: text("message") })
}

/// [`unjudged_held`] of an expression held as a value, a persist's `where:` body.
pub(crate) fn unjudged_value(rule: &Value, ctx: &BindingContext) -> Option<ReadFault> {
    unjudged_held(&SExpression::try_from(rule.clone()).ok()?, ctx)
}

/// [`unjudged_held`] of a declared directive.
pub(crate) fn unjudged_policy(policy: &Policy, ctx: &BindingContext) -> Option<ReadFault> {
    unjudged_held(policy.expression().ok()?, ctx)
}

fn carrying(mut ctx: BindingContext, fault: ReadFault) -> BindingContext {
    let mut carried = orbital_core_base::value::ValueMap::default();
    carried.insert("entity".into(), Value::string(fault.entity));
    carried.insert("message".into(), Value::string(fault.message));
    ctx.set_local(HELD_FAULT, Value::object(carried));
    ctx
}

/// [`bind_held_read`] for a persist, whose judging rule is not chosen yet: a failed membership read, or an entity
/// `@held` cannot key by the viewer, is carried in the context and leaves only a rule that reads `@held` unjudged.
/// `Err` is a membership read still awaited.
pub fn bind_held_persist<'a>(
    directives: &[&Value],
    identity_fields: &HashMap<String, String>,
    source: &dyn crate::entity_source::EntitySource,
    ctx: &'a BindingContext,
) -> Result<std::borrow::Cow<'a, BindingContext>, ReadFault> {
    bind_held_planned(directives, &[], identity_fields, source, ctx)
}

/// [`bind_held_persist`] with the memberships read as the `planned` writes of an atomic batch leave them.
pub fn bind_held_planned<'a>(
    directives: &[&Value],
    planned: &[&RowWriteOp],
    identity_fields: &HashMap<String, String>,
    source: &dyn crate::entity_source::EntitySource,
    ctx: &'a BindingContext,
) -> Result<std::borrow::Cow<'a, BindingContext>, ReadFault> {
    let (bound, fault) = bind_memberships(directives, planned, identity_fields, source, ctx)?;
    Ok(match fault {
        Some(fault) => std::borrow::Cow::Owned(carrying(bound.into_owned(), fault)),
        None => bound,
    })
}

/// The answer of a persistence handler that holds no store of memberships: a rule that reads `@held` is unjudged.
pub fn without_memberships<'a>(directives: &[&Value], ctx: &'a BindingContext) -> std::borrow::Cow<'a, BindingContext> {
    let mut references = Vec::new();
    directives.iter().for_each(|directive| held_references(directive, &mut references));
    match references.into_iter().next() {
        Some((entity, _)) => {
            let fault = ReadFault { entity, message: "no store of memberships to read".to_string() };
            std::borrow::Cow::Owned(carrying(ctx.clone(), fault))
        }
        None => std::borrow::Cow::Borrowed(ctx),
    }
}

pub use orbital_core_base::entity_vocabulary::{EQUALITY_OPS, vocabulary, identity_field, user_field_of};

/// Whether `def` is a `[runtime]` entity with [`now_defaults`]: an instance that never writes a row holds them in its
/// frame, resolved when the frame first exists (owner ruling 2026-12-01). Allocates nothing.
pub fn has_runtime_now_defaults(def: &EntityDefinition) -> bool {
    def.persistence == Some(orbital_core_base::schema::Persistence::Runtime)
        && def.fields.iter().any(|f| stamps_at_birth(f, false))
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbital_core_eval::evaluator::context::BindingContextBuilder;
    use orbital_core_base::value::ValueMap;

    fn order_fields(fields: serde_json::Value, orders: &[&str]) -> Vec<Option<String>> {
        let fields: Vec<orbital_core_base::schema::FieldDefinition> = serde_json::from_value(fields).unwrap();
        let indexes: Vec<orbital_core_base::schema::types::EntityIndex> = orders
            .iter()
            .map(|order| orbital_core_base::schema::types::EntityIndex { fields: vec!["g".to_string()], order_by: Some(order.to_string()), nearest: None })
            .collect();
        store_index_paths(&fields, &indexes).into_iter().map(|index| index.order_by).collect()
    }

    #[test]
    fn now_defaults_splits_stored_from_intrinsic_and_skips_derived() {
        let def: EntityDefinition = orbital_core_base::json_value::from_json_value(&serde_json::json!({ "name": "Note", "fields": [
            { "name": "at", "type": "number", "default": "@now" },
            { "name": "born", "type": "number", "default": "@now", "intrinsic": true },
            { "name": "computed", "type": "number", "default": "@now", "derived": "@entity.at" },
            { "name": "title", "type": "string", "default": "x" }
        ] }))
        .unwrap();
        let names = |intrinsic| now_defaults(&def.fields, intrinsic).into_iter().map(|(name, _)| name).collect::<Vec<_>>();
        assert_eq!(names(false), vec!["at"]);
        assert_eq!(names(true), vec!["born"]);
        assert!(has_intrinsic_now_defaults(&def));
        let stored: Vec<String> = EntityAccessPolicies::of_fields(&def.fields).now_defaults.into_iter().map(|(name, _)| name).collect();
        assert_eq!(stored, vec!["at"]);
    }

    #[test]
    fn identity_fields_are_the_one_non_intrinsic_relation_to_the_identity_entity() {
        let to_person = |name: &str| serde_json::json!({ "name": name, "type": "relation", "relation": { "entity": "Person", "cardinality": "one" } });
        let mut mine = to_person("mine");
        mine["intrinsic"] = serde_json::json!(true);
        let defs: Vec<EntityDefinition> = orbital_core_base::json_value::from_json_value(&serde_json::json!([
            { "name": "Person", "identity": true, "fields": [] },
            { "name": "Member", "fields": [to_person("who"), mine] },
            { "name": "Pair", "fields": [to_person("a"), to_person("b")] },
            { "name": "Plain", "fields": [] }
        ]))
        .unwrap();
        let expected = HashMap::from([("Member".to_string(), "who".to_string())]);
        assert_eq!(identity_fields_expecting(defs.iter(), std::iter::empty()), expected);
        assert!(identity_fields_expecting(defs.iter().skip(1), std::iter::empty()).is_empty());
    }

    #[test]
    fn an_index_order_on_a_field_a_row_can_lack_is_never_handed_to_the_store() {
        let fields = serde_json::json!([{ "name": "id", "type": "string" }, { "name": "rank", "type": "number" }, { "name": "g", "type": "string" }]);
        assert_eq!(order_fields(fields, &["rank", "rank:desc", "createdAt"]), vec![None, None, None]);
    }

    #[test]
    fn a_stamp_older_rows_can_lack_is_never_handed_to_the_store_as_an_order() {
        let fields = serde_json::json!([
            { "name": "id", "type": "string" },
            { "name": "createdAt", "type": "string" },
            { "name": "updatedAt", "type": "string", "default": "@now" },
            { "name": "g", "type": "string" }
        ]);
        assert_eq!(order_fields(fields, &["createdAt:desc", "updatedAt"]), vec![None, None]);
    }

    #[test]
    fn control_an_index_order_on_a_field_every_row_holds_stays() {
        let fields = serde_json::json!([
            { "name": "id", "type": "string" },
            { "name": "rank", "type": "number", "required": true },
            { "name": "status", "type": "string", "default": "open" },
            { "name": "createdAt", "type": "string", "required": true },
            { "name": "g", "type": "string" }
        ]);
        let kept = order_fields(fields, &["rank", "status:desc", "createdAt", "id"]);
        assert_eq!(kept, vec![Some("rank".into()), Some("status:desc".into()), Some("createdAt".into()), Some("id".into())]);
    }

    fn row(id: &str, owner: &str) -> Value {
        let mut m = ValueMap::default();
        m.insert("id".into(), Value::string(id.to_string()));
        m.insert("memberId".into(), Value::string(owner.to_string()));
        Value::object(m)
    }

    fn viewer(id: &str) -> Value {
        let mut m = ValueMap::default();
        m.insert("id".into(), Value::string(id.to_string()));
        Value::object(m)
    }

    /// `["=", "@entity.memberId", "@user.id"]` — the ownership-scoping shape.
    fn owner_predicate() -> Policy {
        Policy::new(Value::array(vec![
            Value::String(("=".to_string()).into()),
            Value::String(("@entity.memberId".to_string()).into()),
            Value::String(("@user.id".to_string()).into()),
        ]))
    }

    fn needs_viewer_row(rule: serde_json::Value) -> bool {
        Policy::new(orbital_core_base::json_value::from_json_value(&rule).unwrap()).needs_viewer_row()
    }

    #[test]
    fn a_rule_reading_more_of_the_viewer_than_its_id_needs_the_viewers_row() {
        use serde_json::json;
        for rule in [
            json!(["=", "@entity.team", "@held.Member"]),
            json!(["array/includes", "@entity.readers", "@user"]),
            json!(["=", ["object/get", "@user", "id"], "@entity.owner"]),
            json!(["=", "@entity.org", "@user.profile.org"]),
            json!(["=", "@entity.owner", "@user.identity"]),
            json!(["not", ["=", "@user.role", "guest"]]),
            json!(["and", ["=", "@entity.owner", "@user.id"], ["array/includes", "@user.teams", "@entity.team"]]),
        ] {
            assert!(needs_viewer_row(rule.clone()), "{rule}");
        }
    }

    #[test]
    fn control_a_rule_reading_only_the_row_and_the_viewers_id_needs_no_viewer_row() {
        use serde_json::json;
        for rule in [
            json!(true),
            json!(["=", "@entity.owner", "@user.id"]),
            json!(["not", ["=", "@entity.owner", "@user.id"]]),
            json!(["and", ["=", "@entity.status", "open"], ["array/includes", "@entity.readers", "@user.id"]]),
        ] {
            assert!(!needs_viewer_row(rule.clone()), "{rule}");
        }
    }

    fn status_open_predicate() -> Value {
        Value::array(vec![
            Value::String(("=".to_string()).into()),
            Value::String(("@entity.status".to_string()).into()),
            Value::String(("open".to_string()).into()),
        ])
    }

    fn row_with_status(id: &str, owner: &str, status: &str) -> Value {
        let mut m = ValueMap::default();
        m.insert("id".into(), Value::string(id.to_string()));
        m.insert("memberId".into(), Value::string(owner.to_string()));
        m.insert("status".into(), Value::string(status.to_string()));
        Value::object(m)
    }

    fn walked(rows: &[Value], predicates: &[&Value], ctx: &BindingContext) -> Vec<Value> {
        let mut row_ctx = ctx.clone();
        rows.iter()
            .filter(|row| {
                row_ctx.entity = SharedEntity::whole((*row).clone());
                predicates.iter().all(|p| {
                    let expression = SExpression::try_from((*p).clone()).unwrap();
                    Evaluator::new().evaluate(&expression, &row_ctx).and_then(|v| Ok(v.boolean()?)).unwrap_or(false)
                })
            })
            .cloned()
            .collect()
    }

    fn unjudged(rows: &[Value], predicates: &[&Value], ctx: &BindingContext) -> bool {
        let mut row_ctx = ctx.clone();
        rows.iter().any(|row| {
            row_ctx.entity = SharedEntity::whole(row.clone());
            predicates.iter().any(|p| {
                let expression = SExpression::try_from((*p).clone()).unwrap();
                Evaluator::new().evaluate(&expression, &row_ctx).and_then(|v| Ok(v.boolean()?)).is_err()
            })
        })
    }

    // P-086 R5: a read-access predicate that compiles is tested by the compiled row test, and keeps exactly the rows the
    // evaluator's walk keeps: nulls, missing fields, conjunctions, and a predicate that does not compile.
    #[test]
    fn a_compiled_read_access_keeps_the_rows_the_walk_keeps() {
        let json = |v: serde_json::Value| orbital_core_base::json_value::from_json_value(&v).unwrap();
        let rows: Vec<Value> = [
            serde_json::json!({ "id": "a", "memberId": "member-1", "status": "open", "n": 3 }),
            serde_json::json!({ "id": "b", "memberId": "member-2", "status": "archived", "n": 9 }),
            serde_json::json!({ "id": "c", "memberId": null, "status": "open" }),
            serde_json::json!({ "id": "d", "status": "open", "n": "x" }),
            serde_json::json!({ "id": "e", "memberId": "member-1", "status": null, "n": 12 }),
        ]
        .into_iter()
        .map(json)
        .collect();
        let predicates = [
            json(serde_json::json!(["=", "@entity.memberId", "@user.id"])),
            json(serde_json::json!(["and", ["!=", "@entity.status", "archived"], ["=", "@entity.memberId", "@user.id"]])),
            json(serde_json::json!(["or", ["=", "@entity.memberId", null], ["=", "@entity.status", "open"]])),
            json(serde_json::json!(["not", ["=", "@entity.status", "archived"]])),
            json(serde_json::json!([">", "@entity.id", "b"])),
            json(serde_json::json!([">", "@entity.n", 4])),
            json(serde_json::json!(true)),
            json(serde_json::json!(false)),
        ];
        for user in ["member-1", "member-2"] {
            let ctx = BindingContextBuilder::new().user(viewer(user)).build();
            for policy in &predicates {
                let mut kept = rows.clone();
                match apply_read_access(&mut kept, Some(&Policy::new(policy.clone())), None, &ctx, "RosterEntry") {
                    Ok(()) => assert_eq!(kept, walked(&rows, &[policy], &ctx), "policy {policy:?} as {user}"),
                    Err(fault) => assert!(kept.is_empty() && unjudged(&rows, &[policy], &ctx), "policy {policy:?} as {user}: {fault}"),
                }
                for filter in &predicates {
                    let mut kept = rows.clone();
                    match apply_read_access(&mut kept, Some(&Policy::new(policy.clone())), Some(filter), &ctx, "RosterEntry") {
                        Ok(()) => assert_eq!(kept, walked(&rows, &[policy, filter], &ctx), "policy {policy:?} and filter {filter:?} as {user}"),
                        Err(fault) => assert!(kept.is_empty() && unjudged(&rows, &[policy, filter], &ctx), "policy {policy:?} and filter {filter:?} as {user}: {fault}"),
                    }
                }
            }
        }
        let compiled = row_check(&predicates[0], None, crate::row_query::PredicateRole::Policy, &BindingContextBuilder::new().user(viewer("member-1")).build());
        assert!(matches!(compiled, Ok(RowCheck::Compiled(_))), "the viewer's equality compiles");
        let walked_only = row_check(&predicates[5], None, crate::row_query::PredicateRole::Policy, &BindingContextBuilder::new().build());
        assert!(matches!(walked_only, Ok(RowCheck::Walked(_))), "control: an ordering on a field not known required is walked");
    }

    #[test]
    fn scopes_rows_to_the_viewer() {
        let mut rows = vec![
            row("r1", "member-1"),
            row("r2", "member-2"),
            row("r3", "member-1"),
        ];
        let ctx = BindingContextBuilder::new()
            .user(viewer("member-1"))
            .build();
        apply_read_access(
            &mut rows,
            Some(&owner_predicate()),
            None,
            &ctx,
            "RosterEntry",
        ).expect("every row is judged");
        assert_eq!(rows.len(), 2);
    }

    #[test]
    fn a_different_viewer_gets_the_complement() {
        let mut rows = vec![
            row("r1", "member-1"),
            row("r2", "member-2"),
            row("r3", "member-1"),
        ];
        let ctx = BindingContextBuilder::new()
            .user(viewer("member-2"))
            .build();
        apply_read_access(
            &mut rows,
            Some(&owner_predicate()),
            None,
            &ctx,
            "RosterEntry",
        ).expect("every row is judged");
        assert_eq!(rows.len(), 1);
    }

    #[test]
    fn no_viewer_scopes_to_nothing_rather_than_everything() {
        let mut rows = vec![row("r1", "member-1"), row("r2", "member-2")];
        let ctx = BindingContextBuilder::new().build();
        apply_read_access(
            &mut rows,
            Some(&owner_predicate()),
            None,
            &ctx,
            "RosterEntry",
        ).expect("every row is judged");
        assert!(rows.is_empty());
    }

    #[test]
    fn absent_policy_and_filter_keeps_every_row() {
        let mut rows = vec![row("r1", "member-1"), row("r2", "member-2")];
        let ctx = BindingContextBuilder::new()
            .user(viewer("member-1"))
            .build();
        apply_read_access(&mut rows, None, None, &ctx, "RosterEntry").expect("every row is judged");
        assert_eq!(rows.len(), 2);
    }

    /// The policy and the call-site filter both apply — the filter can only
    /// narrow further, never widen past what the policy already allows.
    #[test]
    fn policy_and_filter_and_together() {
        let mut rows = vec![
            row_with_status("r1", "member-1", "open"),
            row_with_status("r2", "member-1", "closed"),
            row_with_status("r3", "member-2", "open"),
        ];
        let ctx = BindingContextBuilder::new()
            .user(viewer("member-1"))
            .build();
        apply_read_access(
            &mut rows,
            Some(&owner_predicate()),
            Some(&status_open_predicate()),
            &ctx,
            "RosterEntry",
        ).expect("every row is judged");
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].get_path("id").as_deref(),
            Some(&Value::string("r1"))
        );
    }

    #[test]
    fn create_against_incoming_data_is_checked() {
        let ctx = BindingContextBuilder::new()
            .user(viewer("member-1"))
            .build();
        let incoming = row("new", "member-1");
        assert!(check_mutation_access(
            PersistOperation::Create,
            &incoming,
            Some(&owner_predicate()),
            &ctx,
            "Ticket"
        )
        .is_ok());

        let incoming_wrong_owner = row("new", "member-2");
        assert!(check_mutation_access(
            PersistOperation::Create,
            &incoming_wrong_owner,
            Some(&owner_predicate()),
            &ctx,
            "Ticket"
        )
        .is_err());
    }

    #[test]
    fn a_server_create_beside_a_predicate_refuses_a_viewer_and_judges_a_program_step_by_the_predicate() {
        assert!(create_rule(Some("sign-in"), true, false, "Person").is_err());
        assert_eq!(create_rule(Some("sign-in"), true, true, "Person"), Ok(CreateRule::CheckPredicate));
    }

    #[test]
    fn control_r3_create_server_admits_the_program_only() {
        assert_eq!(create_rule(Some("sign-in"), false, true, "Person"), Ok(CreateRule::Allowed));
        assert!(create_rule(Some("sign-in"), false, false, "Person").is_err());
    }

    #[test]
    fn control_a_predicate_alone_is_checked_for_every_step() {
        assert_eq!(create_rule(None, true, true, "Person"), Ok(CreateRule::CheckPredicate));
        assert_eq!(create_rule(None, true, false, "Person"), Ok(CreateRule::CheckPredicate));
        assert_eq!(create_rule(None, false, false, "Person"), Ok(CreateRule::CheckPredicate));
    }

    #[test]
    fn update_against_the_existing_row_is_checked() {
        let ctx = BindingContextBuilder::new()
            .user(viewer("member-2"))
            .build();
        let existing = row("r1", "member-1");
        assert!(check_mutation_access(
            PersistOperation::Update,
            &existing,
            Some(&owner_predicate()),
            &ctx,
            "Ticket"
        )
        .is_err());
    }

    #[test]
    fn a_policy_is_judged_the_same_on_any_thread_and_never_by_a_per_thread_memo() {
        let policy = owner_predicate();
        let ctx = BindingContextBuilder::new().user(viewer("member-1")).build();
        let owned = row("r1", "member-1");
        assert!(check_mutation_access(PersistOperation::Update, &owned, Some(&policy), &ctx, "Ticket").is_ok());
        let moved = policy.clone();
        let elsewhere = std::thread::spawn(move || {
            let ctx = BindingContextBuilder::new().user(viewer("member-2")).build();
            check_mutation_access(PersistOperation::Update, &row("r1", "member-1"), Some(&moved), &ctx, "Ticket").is_err()
        })
        .join()
        .unwrap();
        assert!(elsewhere, "the expression travels with the policy, so another thread denies the other viewer");
        assert!(check_mutation_access(PersistOperation::Update, &owned, Some(&policy), &ctx, "Ticket").is_ok(), "control: the owner still passes here");
    }

    #[test]
    fn no_policy_allows_the_mutation() {
        let ctx = BindingContextBuilder::new()
            .user(viewer("member-1"))
            .build();
        let row_data = row("r1", "member-2");
        assert!(
            check_mutation_access(PersistOperation::Delete, &row_data, None, &ctx, "Ticket")
                .is_ok()
        );
    }

    #[test]
    fn a_refused_mutation_is_the_typed_access_denied_error() {
        let ctx = BindingContextBuilder::new()
            .user(viewer("member-2"))
            .build();
        let err = check_mutation_access(
            PersistOperation::Delete,
            &row("r1", "member-1"),
            Some(&owner_predicate()),
            &ctx,
            "Ticket",
        )
        .unwrap_err();
        assert!(matches!(&err, Denied::Access(denied) if denied.0.contains("rejected this row")), "{err:?}");
    }

    #[test]
    fn a_policy_that_cannot_be_evaluated_is_unjudged_and_still_refuses() {
        let ctx = BindingContextBuilder::new().user(viewer("member-1")).build();
        let not_boolean = Policy::new(Value::array(vec![Value::string("+"), Value::Int(1), Value::Int(1)]));
        let err = check_mutation_access(PersistOperation::Delete, &row("r1", "member-1"), Some(&not_boolean), &ctx, "Ticket").unwrap_err();
        assert!(matches!(&err, Denied::Unjudged(denied) if denied.0.contains("could not be evaluated")), "{err:?}");
    }

    fn undeclared() -> EntityAccessPolicies {
        EntityAccessPolicies { persistent: true, ..EntityAccessPolicies::default() }
    }

    fn plan(policies: &EntityAccessPolicies, op: PersistOperation, existing: Existing<'_>, program_step: bool) -> Result<Planned, Denied> {
        let ctx = BindingContextBuilder::new().build();
        let actor = WriteActor { program_step, ..WriteActor::default() };
        let data = row("n1", "member-1");
        plan_write(WritePlan { policies: Some(policies), entity: "Note", op, data: &data, existing, actor, mode: WriteMode::Apply }, &ctx)
    }

    #[test]
    fn a_viewers_write_to_a_persistent_entity_that_states_nothing_for_it_is_refused() {
        let existing = row("n1", "member-1");
        for (op, row) in [
            (PersistOperation::Create, Existing::Absent),
            (PersistOperation::Update, Existing::Check(&existing)),
            (PersistOperation::Delete, Existing::Check(&existing)),
        ] {
            let refused = plan(&undeclared(), op, row, false);
            assert!(matches!(&refused, Err(Denied::Access(denied)) if denied.0.contains("states no")), "{op:?}: {refused:?}");
        }
    }

    #[test]
    fn a_viewers_read_of_a_persistent_entity_that_states_nothing_for_it_is_refused() {
        assert!(matches!(read_gate(Some(&undeclared()), "Note", ReadSite::VIEWER), ReadScope::Refused(_)));
    }

    #[test]
    fn a_read_server_entity_refuses_a_viewer_and_admits_a_server_traits_step() {
        let server_only = EntityAccessPolicies { read_server: Some("looked up by the server".to_string()), ..undeclared() };
        for site in [ReadSite::VIEWER, ReadSite { client_step: true }] {
            assert!(matches!(read_gate(Some(&server_only), "Note", site), ReadScope::Refused(_)), "{site:?}");
        }
        assert_eq!(read_gate(Some(&server_only), "Note", ReadSite { client_step: false }), ReadScope::Unscoped);
    }

    #[test]
    fn a_program_step_is_held_to_an_undeclared_operation_too() {
        let existing = row("n1", "member-1");
        for (op, row_at) in [
            (PersistOperation::Create, Existing::Absent),
            (PersistOperation::Update, Existing::Check(&existing)),
            (PersistOperation::Delete, Existing::Check(&existing)),
        ] {
            let refused = plan(&undeclared(), op, row_at, true);
            assert!(matches!(&refused, Err(Denied::Access(denied)) if denied.0.contains("states no")), "{op:?}: {refused:?}");
        }
        assert!(matches!(read_gate(Some(&undeclared()), "Note", ReadSite { client_step: false }), ReadScope::Refused(_)));
    }

    #[test]
    fn r3_none_refuses_the_program() {
        let existing = row("n1", "member-1");
        let waived = EntityAccessPolicies { read_waived: true, create_waived: true, update_waived: true, delete_waived: true, ..undeclared() };
        for (op, row_at) in [
            (PersistOperation::Create, Existing::Absent),
            (PersistOperation::Update, Existing::Check(&existing)),
            (PersistOperation::Delete, Existing::Check(&existing)),
        ] {
            let refused = plan(&waived, op, row_at, true);
            assert!(matches!(&refused, Err(Denied::Access(denied)) if denied.0.contains("nobody")), "{op:?}: {refused:?}");
        }
        assert!(matches!(read_gate(Some(&waived), "Note", ReadSite { client_step: false }), ReadScope::Refused(_)));
    }

    #[test]
    fn control_r3_none_refuses_a_viewer() {
        let existing = row("n1", "member-1");
        let waived = EntityAccessPolicies { read_waived: true, create_waived: true, update_waived: true, delete_waived: true, ..undeclared() };
        assert!(matches!(plan(&waived, PersistOperation::Create, Existing::Absent, false), Err(Denied::Access(_))));
        assert!(matches!(plan(&waived, PersistOperation::Update, Existing::Check(&existing), false), Err(Denied::Access(_))));
        assert!(matches!(plan(&waived, PersistOperation::Delete, Existing::Check(&existing), false), Err(Denied::Access(_))));
        assert!(matches!(read_gate(Some(&waived), "Note", ReadSite::VIEWER), ReadScope::Refused(_)));
        let runtime_waived = EntityAccessPolicies { update_waived: true, ..EntityAccessPolicies::default() };
        assert!(matches!(plan(&runtime_waived, PersistOperation::Update, Existing::Check(&existing), false), Err(Denied::Access(_))), "a runtime entity's waiver means nobody too");
    }

    #[test]
    fn control_anyone_or_a_runtime_entity_states_the_operation_open() {
        let anyone = EntityAccessPolicies { create_anyone: true, ..undeclared() };
        assert!(plan(&anyone, PersistOperation::Create, Existing::Absent, false).is_ok());
        let runtime = EntityAccessPolicies::default();
        assert!(plan(&runtime, PersistOperation::Create, Existing::Absent, false).is_ok());
        assert_eq!(read_gate(Some(&runtime), "Note", ReadSite::VIEWER), ReadScope::Unscoped);
    }

    fn program_arm_policy() -> Policy {
        let arm = Value::array(vec![
            Value::String("=".to_string().into()),
            Value::String("@user.program".to_string().into()),
            Value::Bool(true),
        ]);
        let viewer_arm = Value::array(vec![
            Value::String("=".to_string().into()),
            Value::String("@user.id".to_string().into()),
            Value::String("member-1".to_string().into()),
        ]);
        Policy::new(Value::array(vec![Value::String("or".to_string().into()), arm, viewer_arm]))
    }

    #[test]
    fn an_update_predicate_reads_the_program_step_owner_as_user_program() {
        let policies = EntityAccessPolicies { persistent: true, update: Some(program_arm_policy()), ..EntityAccessPolicies::default() };
        let ctx = BindingContextBuilder::new().user(viewer("anonymous")).build();
        let (existing, patch) = (row("n1", "member-2"), row("n1", "member-3"));
        let step = check_update_write(&policies, &existing, &patch, true, &ctx, "Note");
        assert!(step.is_ok(), "the program step is admitted by its own arm: {step:?}");
        let refused = check_update_write(&policies, &existing, &patch, false, &ctx, "Note");
        assert!(refused.is_err(), "control: a viewer's step carries no program fact");
    }

    #[test]
    fn a_program_step_with_no_bound_user_carries_the_program_fact() {
        let policies = EntityAccessPolicies { persistent: true, update: Some(program_arm_policy()), ..EntityAccessPolicies::default() };
        let unbound = BindingContextBuilder::new().build();
        let (existing, patch) = (row("n1", "member-2"), row("n1", "member-3"));
        let step = check_update_write(&policies, &existing, &patch, true, &unbound, "Note");
        assert!(step.is_ok(), "a boot or tick step is the program: {step:?}");
        let refused = check_update_write(&policies, &existing, &patch, false, &unbound, "Note");
        assert!(refused.is_err(), "control: an anonymous viewer's step carries no program fact");
    }

    #[test]
    fn control_r3_a_boot_tick_write_carries_the_program_fact() {
        let policies = EntityAccessPolicies {
            persistent: true,
            create: Some(program_arm_policy()),
            update: Some(program_arm_policy()),
            delete: Some(program_arm_policy()),
            ..EntityAccessPolicies::default()
        };
        let boot = BindingContextBuilder::new()
            .step_role(orbital_core_eval::evaluator::context::StepRole { program_step: true, ..Default::default() })
            .build();
        let (existing, data) = (row("n1", "member-2"), row("n1", "member-3"));
        for (op, row_at) in [
            (PersistOperation::Create, Existing::Absent),
            (PersistOperation::Update, Existing::Check(&existing)),
            (PersistOperation::Delete, Existing::Check(&existing)),
        ] {
            let actor = WriteActor { program_step: true, ..WriteActor::default() };
            let write = WritePlan { policies: Some(&policies), entity: "Note", op, data: &data, existing: row_at, actor, mode: WriteMode::Apply };
            let step = plan_write(write, &boot);
            assert!(step.is_ok(), "{op:?}: a boot or tick step is the program: {step:?}");
        }
    }

    #[test]
    fn r3_a_viewer_row_field_named_program_grants_nothing() {
        let policies = EntityAccessPolicies {
            persistent: true,
            create: Some(program_arm_policy()),
            update: Some(program_arm_policy()),
            delete: Some(program_arm_policy()),
            ..EntityAccessPolicies::default()
        };
        let mut fields = orbital_core_base::value::ValueMap::default();
        fields.insert("id".into(), Value::String("member-2".to_string().into()));
        fields.insert("program".into(), Value::Bool(true));
        let forged = BindingContextBuilder::new().user(Value::object(fields)).build();
        let (existing, data) = (row("n1", "member-2"), row("n1", "member-3"));
        for (op, row_at) in [
            (PersistOperation::Create, Existing::Absent),
            (PersistOperation::Update, Existing::Check(&existing)),
            (PersistOperation::Delete, Existing::Check(&existing)),
        ] {
            let actor = WriteActor::default();
            let write = WritePlan { policies: Some(&policies), entity: "Note", op, data: &data, existing: row_at, actor, mode: WriteMode::Apply };
            let refused = plan_write(write, &forged);
            assert!(matches!(refused, Err(Denied::Access(_))), "{op:?}: {refused:?}");
        }
        let mut rows = vec![existing];
        apply_read_access(&mut rows, Some(&program_arm_policy()), None, &forged, "Note").expect("every row is judged");
        assert!(rows.is_empty(), "a forged field reads nothing: {rows:?}");
    }

    #[test]
    fn g_std_686_a_create_or_delete_predicate_reads_the_program_step_owner_as_user_program() {
        let policies = EntityAccessPolicies {
            persistent: true,
            create: Some(program_arm_policy()),
            delete: Some(program_arm_policy()),
            ..EntityAccessPolicies::default()
        };
        let existing = row("n1", "member-2");
        let at = |program_step: bool| {
            BindingContextBuilder::new()
                .user(viewer("anonymous"))
                .step_role(orbital_core_eval::evaluator::context::StepRole { program_step, ..Default::default() })
                .build()
        };
        let actor = |program_step: bool| WriteActor { program_step, ..WriteActor::default() };
        for (op, row_at) in [(PersistOperation::Create, Existing::Absent), (PersistOperation::Delete, Existing::Check(&existing))] {
            let data = row("n1", "member-2");
            let write = |program_step: bool| WritePlan { policies: Some(&policies), entity: "Note", op, data: &data, existing: row_at, actor: actor(program_step), mode: WriteMode::Apply };
            let step = plan_write(write(true), &at(true));
            assert!(step.is_ok(), "{op:?}: an anonymous requester's program step is admitted by the program arm: {step:?}");
            let refused = plan_write(write(false), &at(false));
            assert!(refused.is_err(), "{op:?}: control: an anonymous viewer's own step carries no program fact");
        }
    }

    #[test]
    fn edge_no_writer_creates_where_the_entity_states_nothing() {
        for program_step in [false, true] {
            assert!(plan(&undeclared(), PersistOperation::Create, Existing::Absent, program_step).is_err(), "program_step={program_step}");
        }
    }
}

/// `role_satisfying_policy` — the twin `orbital-verify` calls per persist step
/// so a role-only policy is walked with a viewer that can actually pass it.
/// JS twin: `identity-owner-fields.test.ts`'s `roleSatisfyingPolicy` block.
#[cfg(test)]
mod role_satisfying_policy_tests {
    use super::*;
    use serde_json::json;

    fn schema_with_employee_policy(update_policy: serde_json::Value) -> OrbitalSchema {
        orbital_core_base::json_value::from_json_value(&json!({
            "name": "App",
            "typeContractVersion": 1, "orbitals": [{
                "name": "EmployeeOrbital",
                "entity": {
                    "name": "Employee",
                    "identity": true,
                    "fields": [
                        { "name": "id", "type": "string" },
                        { "name": "role", "type": "string", "values": ["employee", "approver"] }
                    ]
                },
                "traits": []
            }, {
                "name": "TimesheetOrbital",
                "entity": {
                    "name": "Timesheet",
                    "update_policy": update_policy,
                    "fields": [{ "name": "id", "type": "string" }]
                },
                "traits": []
            }]
        }))
        .expect("schema fixture must deserialize")
    }

    #[test]
    fn picks_the_declared_role_literal_for_a_strict_equality_policy() {
        let schema = schema_with_employee_policy(json!(["=", "@user.role", "approver"]));
        assert_eq!(
            role_satisfying_policy(&schema, "Timesheet", PersistOperation::Update),
            Some(("role".to_string(), "approver".to_string()))
        );
    }

    #[test]
    fn picks_deterministically_declaration_order_when_more_than_one_role_satisfies() {
        let schema = schema_with_employee_policy(json!([
            "or",
            ["=", "@user.role", "employee"],
            ["=", "@user.role", "approver"]
        ]));
        assert_eq!(
            role_satisfying_policy(&schema, "Timesheet", PersistOperation::Update),
            Some(("role".to_string(), "employee".to_string()))
        );
    }

    #[test]
    fn returns_none_when_no_roster_role_satisfies_the_policy() {
        let schema = schema_with_employee_policy(json!(["=", "@user.role", "owner"]));
        assert_eq!(
            role_satisfying_policy(&schema, "Timesheet", PersistOperation::Update),
            None
        );
    }

    #[test]
    fn returns_none_when_the_entity_declares_no_policy_for_kind() {
        let schema = schema_with_employee_policy(json!(["=", "@user.role", "approver"]));
        assert_eq!(
            role_satisfying_policy(&schema, "Timesheet", PersistOperation::Delete),
            None
        );
    }

    /// Project Friday's imported `Timesheet.@delete` after `roles { approver:
    /// [owner, project_manager] }`: a reversed `array/includes` — literal-array
    /// haystack first, `@user.role` needle second.
    #[test]
    fn picks_a_role_from_a_reversed_array_includes_literal_array_haystack() {
        let schema: OrbitalSchema = orbital_core_base::json_value::from_json_value(&json!({
            "name": "App",
            "typeContractVersion": 1, "orbitals": [{
                "name": "EmployeeOrbital",
                "entity": {
                    "name": "Employee",
                    "identity": true,
                    "fields": [
                        { "name": "id", "type": "string" },
                        { "name": "role", "type": "string", "values": ["owner", "project_manager"] }
                    ]
                },
                "traits": []
            }, {
                "name": "TimesheetOrbital",
                "entity": {
                    "name": "Timesheet",
                    "delete_policy": ["array/includes", ["owner", "project_manager"], "@user.role"],
                    "fields": [{ "name": "id", "type": "string" }]
                },
                "traits": []
            }]
        }))
        .expect("schema fixture must deserialize");
        assert_eq!(
            role_satisfying_policy(&schema, "Timesheet", PersistOperation::Delete),
            Some(("role".to_string(), "owner".to_string()))
        );
    }
}
