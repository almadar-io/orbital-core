//! Substitution, sorts and labels shared by the prover's passes.

use super::*;

// ---------------------------------------------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------------------------------------------

/// `expr` with each `@config.<knob>` read as the trait's resolved config holds it for the run (call-site overrides
/// are folded in): a scalar default is that constant, a closed call (`(> 30 0)`, a call site's folded forward) is that
/// call, no default reads null, and a default bound at run time (`@user.…`, a forward) or a structured one is
/// unresolved. A knob the trait does not declare is left as written.
pub(super) fn config_read(td: &TraitDefinition, expr: &SExpression) -> SExpression {
    config_read_in(td, expr, false)
}

/// [`config_read`], or with `at_configured` every knob read as its configured value: a config-only claim and the
/// guards that reach it are judged in that one configured world.
fn config_read_in(td: &TraitDefinition, expr: &SExpression, at_configured: bool) -> SExpression {
    let Some(config) = td.config.as_ref() else {
        return expr.clone();
    };
    subst_fields(expr, "@config", &|knob| {
        let field = config.get(knob)?;
        if !at_configured && kept_free(field) {
            return None;
        }
        Some(match &field.default {
            None | Some(SExpression::Null) => SExpression::Null,
            Some(v @ (SExpression::Number(_) | SExpression::Bool(_))) => v.clone(),
            Some(SExpression::String(s)) if !s.starts_with('@') => SExpression::String(s.clone()),
            Some(call @ SExpression::Array(_)) if closed(call) => call.clone(),
            Some(other) => unresolved(&format!("@config.{knob} = {}", canonical(other))),
        })
    })
}

/// The claim as written, before effects rewrite it.
fn authored(p: &Proposition) -> &SExpression {
    match p {
        Proposition::Row { expr, .. } | Proposition::State { expr, .. } | Proposition::Transition { expr, .. } => expr,
    }
}

/// Whether `expr` reads only `@config`: a claim about the configured values, decided over them.
fn reads_only_config(expr: &SExpression) -> bool {
    config_reads(expr, &mut Vec::new(), &mut BTreeSet::new()).is_some()
}

/// Whether `expr` reads no binding: every string leaf is a literal.
fn closed(expr: &SExpression) -> bool {
    match expr {
        SExpression::String(s) => !s.starts_with('@'),
        SExpression::Array(items) => items.iter().all(closed),
        SExpression::Object(map) => map.values().all(closed),
        _ => true,
    }
}

pub(super) fn configured(td: &TraitDefinition, mut o: Obligation) -> Obligation {
    let correlations: Vec<SExpression> = td.config.iter().flatten().flat_map(|(k, f)| union_correlations("@config", k, f)).collect();
    let at_configured = reads_only_config(authored(&o.proposition));
    o.assumptions = o.assumptions.iter().map(|a| config_decided(td, a, at_configured).unwrap_or_else(|| config_read_in(td, a, at_configured))).collect();
    o.goal = config_decided(td, &o.goal, at_configured).unwrap_or_else(|| config_read_in(td, &o.goal, at_configured));
    o.assumptions.extend(correlations);
    o
}

/// The free `@config.<knob>` reads of `expr`, or `None` when it also reads another binding. A `fn` parameter's reads
/// inside its body are bound, not free.
fn config_reads(expr: &SExpression, bound: &mut Vec<String>, out: &mut BTreeSet<String>) -> Option<()> {
    match expr {
        SExpression::String(s) if s.starts_with('@') => {
            if bound.iter().any(|b| s == b || s.strip_prefix(b.as_str()).is_some_and(|r| r.starts_with('.'))) {
                return Some(());
            }
            let knob = s.strip_prefix("@config.")?;
            out.insert(knob.split('.').next().unwrap_or(knob).to_string());
            Some(())
        }
        SExpression::Array(items) => {
            if let [SExpression::String(op), SExpression::String(param), body] = &items[..] {
                if op == "fn" {
                    bound.push(format!("@{param}"));
                    let r = config_reads(body, bound, out);
                    bound.pop();
                    return r;
                }
            }
            items.iter().try_for_each(|i| config_reads(i, bound, out))
        }
        SExpression::Object(map) => map.values().try_for_each(|v| config_reads(v, bound, out)),
        _ => Some(()),
    }
}

/// A goal whose only free reads are `@config` is closed once the config is folded: the kernel's own evaluator decides
/// it over the resolved defaults, and the verdict is a constant goal. A config-only goal is a claim about the configured values, so its knobs fold even where they are free elsewhere; an assumption never does. `None` leaves the goal to the usual path (it
/// reads something else, a knob is undeclared or bound at run time, or the evaluator raises).
fn config_decided(td: &TraitDefinition, goal: &SExpression, goal_only: bool) -> Option<SExpression> {
    let config = td.config.as_ref()?;
    let mut knobs = BTreeSet::new();
    config_reads(goal, &mut Vec::new(), &mut knobs)?;
    if knobs.is_empty() {
        return None;
    }
    let evaluator = crate::evaluator::Evaluator::new();
    let empty = crate::evaluator::context::BindingContextBuilder::new().build();
    let open = |knob: &str| config.get(knob).and_then(|f| f.default.as_ref()).is_some_and(|d| !closed(d));
    let mut keys = BTreeSet::new();
    knobs.iter().filter(|k| open(k)).filter_map(|k| config.get(k)?.default.as_ref()).for_each(|d| open_keys(d, &mut keys));
    if knobs.iter().any(|k| open(k)) && !key_only(goal, &mut Vec::new(), &keys, &open) {
        return None;
    }
    let mut folded = orbital_core_base::value::ValueMap::default();
    for knob in &knobs {
        let field = config.get(knob)?;
        if !goal_only && kept_free(field) {
            return None;
        }
        let default = match &field.default {
            None => SExpression::Null,
            Some(d) if closed(d) => d.clone(),
            Some(d) => keys_skeleton(d)?,
        };
        let value = evaluator.evaluate(&default, &empty).unwrap_or_else(|_| orbital_core_base::schema::sexpr::sexpr_to_value(&default));
        folded.insert(knob.clone().into(), value);
    }
    let ctx = crate::evaluator::context::BindingContextBuilder::new()
        .config(orbital_core_base::value::Value::object(folded))
        .build();
    Some(SExpression::Bool(evaluator.evaluate_guard(goal, &ctx).ok()?))
}

/// A record literal (or a list of them) with its keys fixed and some values bound at run time; those values are
/// nulled, which is sound only for a claim `key_only` accepts.
fn keys_skeleton(expr: &SExpression) -> Option<SExpression> {
    match expr {
        SExpression::Object(map) => Some(SExpression::object(
            map.iter().map(|(k, v)| (k.clone(), if closed(v) { v.clone() } else { SExpression::Null })).collect(),
        )),
        SExpression::Array(items) if items.iter().all(|i| matches!(i, SExpression::Object(_))) => Some(SExpression::Array(
            items.iter().map(keys_skeleton).collect::<Option<Vec<_>>>()?.into_iter().collect(),
        )),
        _ => None,
    }
}

/// The keys of an open knob's records whose value is bound at run time in at least one record.
fn open_keys(expr: &SExpression, out: &mut BTreeSet<String>) {
    match expr {
        SExpression::Object(map) => {
            out.extend(map.iter().filter(|(_, v)| !closed(v)).map(|(k, _)| k.to_string()));
        }
        SExpression::Array(items) => items.iter().for_each(|i| open_keys(i, out)),
        _ => {}
    }
}

/// Whether a claim never reads a run-time value of an open knob: an element of the knob's list (the `fn` parameter of
/// a walk over it) is used only as `(object/has @t <literal>)` or `(object/get @t <closed literal key> [default])`,
/// and the list itself only as the walked list. Every other operator then sees closed values only.
fn key_only(expr: &SExpression, params: &mut Vec<String>, open_keys: &BTreeSet<String>, open: &dyn Fn(&str) -> bool) -> bool {
    let literal = |e: &SExpression| matches!(e, SExpression::String(s) if !s.starts_with('@'));
    let is_open_list = |e: &SExpression| matches!(e, SExpression::String(s) if s.strip_prefix("@config.").is_some_and(|k| open(k.split('.').next().unwrap_or(k))));
    match expr {
        SExpression::String(s) => {
            !is_open_list(expr) && !params.iter().any(|p| s.strip_prefix('@').is_some_and(|n| n == p || n.starts_with(&format!("{p}."))))
        }
        SExpression::Object(map) => map.values().all(|v| key_only(v, params, open_keys, open)),
        SExpression::Array(items) => {
            let Some(SExpression::String(op)) = items.first() else {
                return items.iter().all(|i| key_only(i, params, open_keys, open));
            };
            let args = &items[1..];
            let param_ref = |e: &SExpression| match e {
                SExpression::String(s) => s.strip_prefix('@').filter(|n| params.iter().any(|p| p == n)).is_some(),
                _ => false,
            };
            match (op.as_str(), args) {
                ("object/has", [rec, k]) if param_ref(rec) => literal(k),
                ("object/get", [rec, SExpression::String(k), rest @ ..]) if param_ref(rec) && rest.len() <= 1 => {
                    !k.starts_with('@') && !open_keys.contains(k.as_str()) && rest.iter().all(|r| key_only(r, params, open_keys, open))
                }
                ("fn", [SExpression::String(_), body]) => key_only(body, params, open_keys, open),
                (_, [list, SExpression::Array(f)]) if is_open_list(list) && f.first().and_then(SExpression::as_str) == Some("fn") => {
                    let Some(p) = f.get(1).and_then(SExpression::as_str) else { return false };
                    params.push(p.to_string());
                    let ok = f.len() == 3 && key_only(&f[2], params, open_keys, open);
                    params.pop();
                    ok
                }
                ("array/len", [list]) if is_open_list(list) => true,
                _ => args.iter().all(|a| key_only(a, params, open_keys, open)),
            }
        }
        _ => true,
    }
}

pub(super) fn bind(root: &str, field: &str) -> SExpression {
    SExpression::string(format!("{root}.{field}"))
}

pub fn unresolved(what: &str) -> SExpression {
    SExpression::Array(vec![
        SExpression::string(UNRESOLVED.to_string()),
        SExpression::string(what.to_string()),
    ].into())
}

pub(super) fn canonical(e: &SExpression) -> String {
    serde_json::to_string(e).unwrap_or_default()
}

pub(super) fn join(notes: &[String]) -> Option<String> {
    (!notes.is_empty()).then(|| notes.join("; "))
}

pub(super) fn path_label(paths: &[Path], i: usize) -> String {
    if paths.len() > 1 {
        format!(" [branch {}]", i + 1)
    } else {
        String::new()
    }
}

pub(super) fn unbuildable(prop: &Proposition, site: &str, reason: String) -> Obligation {
    Obligation {
        proposition: prop.clone(),
        site: site.to_string(),
        assumptions: Vec::new(),
        goal: SExpression::Bool(true),
        vars: Vars::new(),
        inexact: None,
        unbuildable: Some(reason),
        evaluated: Vec::new(),
    }
}

/// `expr` with each read `<root>.<field>[.rest]` replaced by `value(field)` when it gives one: a binding is
/// re-rooted (keeping `.rest`), any other value replaces a bare field read, and a nested read of a non-binding value
/// is unresolved. Exact whole-record replacement uses the same traversal separately.
pub fn subst_fields(
    expr: &SExpression,
    root: &str,
    value: &dyn Fn(&str) -> Option<SExpression>,
) -> SExpression {
    subst_record(expr, root, value, &SExpression::string(root.to_string()))
}

pub(super) fn subst_record(
    expr: &SExpression,
    root: &str,
    value: &dyn Fn(&str) -> Option<SExpression>,
    whole: &SExpression,
) -> SExpression {
    match expr {
        SExpression::String(s) => {
            let Some(rest) = s.strip_prefix(root) else {
                return expr.clone();
            };
            if rest.is_empty() {
                return whole.clone();
            }
            let Some(path) = rest.strip_prefix('.') else {
                return expr.clone();
            };
            let (field, tail) = match path.split_once('.') {
                Some((f, t)) => (f, Some(t)),
                None => (path, None),
            };
            match (value(field), tail) {
                (None, _) => expr.clone(),
                (Some(v), None) => v,
                (Some(SExpression::String(b)), Some(t)) if b.starts_with('@') => {
                    SExpression::string(format!("{b}.{t}"))
                }
                (Some(_), Some(_)) => unresolved(s),
            }
        }
        SExpression::Array(items) => SExpression::Array(
            items
                .iter()
                .map(|i| subst_record(i, root, value, whole))
                .collect(),
        ),
        SExpression::Object(map) => SExpression::object(
            map.iter()
                .map(|(k, v)| (k.clone(), subst_record(v, root, value, whole)))
                .collect(),
        ),
        other => other.clone(),
    }
}

pub(super) fn default_of(def: &EntityDefinition, field: &str) -> SExpression {
    def.fields
        .iter()
        .find(|f| f.name.as_deref() == Some(field))
        .and_then(|f| f.default.clone())
        .unwrap_or(SExpression::Null)
}

pub fn field_sort(f: &FieldDefinition) -> Option<Sort> {
    match f.field_type {
        FieldType::Number | FieldType::Int | FieldType::Sized(_) | FieldType::Money => Some(Sort::Num),
        FieldType::Boolean => Some(Sort::Bool),
        FieldType::Enum => Some(Sort::Str(f.values.clone())),
        FieldType::Datetime | FieldType::Timestamp | FieldType::Instant => Some(Sort::Instant),
        FieldType::String
        | FieldType::Date
        | FieldType::Email
        | FieldType::Url
        | FieldType::Phone
        | FieldType::Uuid
        | FieldType::Image => Some(Sort::Str(f.values.clone())),
        _ => None,
    }
}

pub(super) fn payload_sort(f: &PayloadField) -> Option<Sort> {
    match f.field_type.as_str() {
        "number" | "money" => Some(Sort::Num),
        "boolean" => Some(Sort::Bool),
        "datetime" | "timestamp" | "instant" => Some(Sort::Instant),
        "string" | "enum" | "date" | "email" | "url" | "phone" | "uuid" | "image" => {
            Some(Sort::Str(f.values.clone()))
        }
        _ => None,
    }
}

/// `<root>.<field>` for every typed field of `def`; `id` is never null in a stored row.
pub(super) fn add_entity_vars(vars: &mut Vars, root: &str, def: &EntityDefinition, all_nullable: bool) {
    for f in &def.fields {
        let (Some(name), Some(sort)) = (f.name.as_deref(), field_sort(f)) else {
            continue;
        };
        let nullable =
            all_nullable || f.nullable == Some(true) || (f.required != Some(true) && name != "id");
        vars.insert(format!("{root}.{name}"), VarInfo { sort, nullable });
    }
    if !all_nullable {
        vars.entry(format!("{root}.id")).or_insert(VarInfo {
            sort: Sort::Str(None),
            nullable: false,
        });
    }
}

/// The sort a config knob ranges over when the prover treats it as a free variable: a scalar of its declared type
/// (an enum ranges over its values). Structured, record, union and map knobs are read through [`record_vars`] or
/// stay opaque.
pub(super) fn free_knob(field: &orbital_core_base::schema::types::ConfigField) -> Option<Sort> {
    if field.record.is_some() || field.union == Some(true) || field.additional_properties.is_some() {
        return None;
    }
    match field.field_type.as_str() {
        "number" | "int" | "money" => Some(Sort::Num),
        "boolean" => Some(Sort::Bool),
        "datetime" | "timestamp" | "instant" => Some(Sort::Instant),
        "string" | "enum" | "date" | "email" | "url" | "phone" | "uuid" | "image" => Some(Sort::Str(field.values.clone())),
        _ => None,
    }
}

/// A knob whose value is a structure (record, union, map, array) the prover has no sort for as a whole: a read of it
/// is one unknown value, never its default.
fn opaque_knob(field: &orbital_core_base::schema::types::ConfigField) -> bool {
    field.record.is_some()
        || field.union == Some(true)
        || field.additional_properties.is_some()
        || field.properties.is_some()
        || field.items.is_some()
        || matches!(field.field_type.as_str(), "array" | "object" | "map" | "tuple" | "union")
        || field.field_type.starts_with('[')
}

/// Whether a read of the knob stays free (a scalar, a record's fields, or one unknown structure) instead of folding
/// to its default.
pub(super) fn kept_free(field: &orbital_core_base::schema::types::ConfigField) -> bool {
    free_knob(field).is_some() || !record_vars(field).is_empty() || opaque_knob(field)
}

type Props = orbital_core_base::collections::IndexMap<String, FieldDefinition>;

fn merge_var(out: &mut Vec<(String, Sort, bool)>, name: String, sort: Sort, nullable: bool) {
    let Some(at) = out.iter().position(|(n, ..)| *n == name) else {
        out.push((name, sort, nullable));
        return;
    };
    let (_, have, was) = &mut out[at];
    if let (Sort::Str(a), Sort::Str(b)) = (&mut *have, &sort) {
        *a = match (a.take(), b) {
            (Some(mut x), Some(y)) => {
                for v in y {
                    if !x.contains(v) {
                        x.push(v.clone());
                    }
                }
                Some(x)
            }
            _ => None,
        };
    }
    *was |= nullable;
}

fn union_vars(variants: &Props, prefix: &str, out: &mut Vec<(String, Sort, bool)>) {
    for variant in variants.values() {
        if let Some(props) = variant.properties.as_deref() {
            collect_vars(props, prefix, true, out);
        }
    }
}

fn collect_vars(props: &Props, prefix: &str, nullable: bool, out: &mut Vec<(String, Sort, bool)>) {
    for (name, f) in props.iter() {
        let path = format!("{prefix}{name}");
        let optional = nullable || f.nullable == Some(true) || f.required != Some(true);
        if f.additional_properties.is_some() {
            continue;
        }
        if f.field_type == FieldType::Union {
            if let Some(variants) = f.properties.as_deref() {
                union_vars(variants, &format!("{path}."), out);
            }
        } else if let Some(sort) = field_sort(f) {
            merge_var(out, path, sort, optional);
        } else if let Some(inner) = f.properties.as_deref() {
            collect_vars(inner, &format!("{path}."), optional, out);
        }
    }
}

/// The free `<knob>.<path>` scalars of a structured knob: a record's fields (nested records by dotted path), and for
/// a union knob every variant's fields, nullable because a value carries one variant. A tag field's sort ranges over
/// every variant's tag. An array or map field has no sort and stays an unknown read.
pub(super) fn record_vars(field: &orbital_core_base::schema::types::ConfigField) -> Vec<(String, Sort, bool)> {
    let mut out = Vec::new();
    if field.additional_properties.is_some() {
        return out;
    }
    let Some(props) = field.properties.as_deref() else { return out };
    if field.union == Some(true) {
        union_vars(props, "", &mut out);
    } else {
        collect_vars(props, "", false, &mut out);
    }
    out
}

/// `<root>.<knob>` for every free knob of `td`; a knob whose default is null or absent can be null.
pub(super) fn add_config_vars(vars: &mut Vars, root: &str, td: &TraitDefinition) {
    for (knob, field) in td.config.iter().flatten() {
        for (name, sort, nullable) in record_vars(field) {
            vars.insert(format!("{root}.{knob}.{name}"), VarInfo { sort, nullable });
        }
        let Some(sort) = free_knob(field) else { continue };
        let nullable = field.nullable == Some(true)
            || matches!(&field.default, None | Some(SExpression::Null));
        vars.insert(format!("{root}.{knob}"), VarInfo { sort, nullable });
    }
}

/// `expr` with the free knobs of `other` read as `OTHER_CONFIG`, so they stay apart from the proposition trait's own.
pub(super) fn other_config(other: &TraitDefinition, expr: &SExpression) -> SExpression {
    let Some(config) = other.config.as_ref() else {
        return expr.clone();
    };
    subst_fields(expr, "@config", &|knob| {
        let field = config.get(knob)?;
        kept_free(field).then(|| bind(OTHER_CONFIG, knob))
    })
}

/// The row invariants of each entity-typed payload record of `event`, read over the record the kernel checked at
/// intake.
pub(super) fn payload_row_invariants(
    program: &Program<'_>,
    td: &TraitDefinition,
    event: Option<&str>,
) -> Vec<SExpression> {
    let mut out = Vec::new();
    for f in program.payload_fields(td, event) {
        if payload_sort(f).is_some() {
            continue;
        }
        let Some(def) = f
            .entity
            .as_deref()
            .or(Some(f.field_type.as_str()))
            .and_then(|e| program.entity(e))
        else {
            continue;
        };
        let name = format!("@payload.{}", f.name);
        for inv in def.invariants.iter().flatten() {
            out.push(subst_fields(inv, "@entity", &|field| Some(bind(&name, field))));
        }
    }
    out
}

/// The correlation a union knob's value carries: the variant its tag names has its own required fields present and
/// every field only other variants declare null.
pub(super) fn union_correlations(root: &str, knob: &str, field: &orbital_core_base::schema::types::ConfigField) -> Vec<SExpression> {
    let mut out = Vec::new();
    let (true, Some(variants)) = (field.union == Some(true), field.properties.as_deref()) else { return out };
    let own = |v: &FieldDefinition| -> Vec<(String, bool)> {
        let mut vars = Vec::new();
        if let Some(props) = v.properties.as_deref() {
            collect_vars(props, "", true, &mut vars);
        }
        let required: Vec<String> = v
            .properties
            .as_deref()
            .into_iter()
            .flat_map(|p| p.iter())
            .filter(|(_, f)| f.required == Some(true) && f.nullable != Some(true))
            .map(|(n, _)| n.clone())
            .collect();
        vars.into_iter().map(|(n, ..)| (n.clone(), required.contains(&n))).collect()
    };
    let all: Vec<Vec<(String, bool)>> = variants.values().map(&own).collect();
    let read = |n: &str| SExpression::string(format!("{root}.{knob}.{n}"));
    let is_null = |n: &str| SExpression::Array(vec![SExpression::string("="), read(n), SExpression::Null].into());
    for (variant, mine) in variants.values().zip(&all) {
        let Some(props) = variant.properties.as_deref() else { continue };
        let Some((tag, value)) = props.iter().find_map(|(n, f)| match f.values.as_deref() {
            Some([only]) if f.by_name_reference().is_none() => Some((n.as_str(), only.clone())),
            _ => None,
        }) else {
            continue;
        };
        let off = SExpression::Array(vec![
            SExpression::string("not"),
            SExpression::Array(vec![SExpression::string("="), read(tag), SExpression::string(value)].into()),
        ].into());
        let mut facts = Vec::new();
        for (name, required) in mine {
            if *required {
                facts.push(SExpression::Array(vec![SExpression::string("not"), is_null(name)].into()));
            }
        }
        for other in all.iter().flatten().map(|(n, _)| n) {
            if !mine.iter().any(|(n, _)| n == other) && !facts.iter().any(|f| *f == is_null(other)) {
                facts.push(is_null(other));
            }
        }
        for fact in facts {
            out.push(SExpression::Array(vec![SExpression::string("or"), off.clone(), fact].into()));
        }
    }
    out
}
