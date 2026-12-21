//! XML operators.
//!
//! `(xml/parse s Shape)` — pure, deterministic: XML text → `Value`; `Shape` names the type the value has (checked by
//! `orb validate`, never evaluated). The root element's content is the result (its own name is dropped), mapped by
//! one rule set the `@almadar/evaluator` twin (`std/xml.ts`) shares, vector for vector
//! (orbital-core `tests/fixtures/operators/xml-vectors.json`):
//!
//! - namespaces are ignored: names and attribute names are local names, `xmlns` declarations are dropped;
//! - an attribute reads as the field `@name`;
//! - a child element is the field `name`; the same name more than once is a list, once is the value itself;
//! - an element with no attributes and no child elements is its text; so is an element with no attributes
//!   whose own text is not blank (inline markup flattens to the text it holds);
//! - any other element is an object of its attributes and children, plus `#text` when it has text of its own;
//! - text is every descendant text node in document order, whitespace runs collapsed to one space and trimmed.
//!
//! `(xml/parse s Shape paths)` — the compiler rewrites a call whose `Shape` declares list fields into this three-argument
//! form (`bake_list_shapes`): `paths` is `(list (list "a" "b") ...)`, every field path (through nested shapes and list
//! elements) whose declared type is a list. With it, such a path always reads as a list (one child becomes a
//! one-element list, an absent one stays absent); without it the two-argument rules above are unchanged.
//!
//! The five predefined entities, character references and CDATA read as text; the declaration, comments,
//! processing instructions and a doctype are ignored. Malformed XML (no root, a second root, text outside the
//! root, mismatched or unclosed tags, an unknown entity, a duplicate attribute, an invalid name) answers `null`
//! from `xml/parse`. A non-string input (null included) is a type mismatch.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::macros::*;
use super::*;
use orbital_core_base::collections::IndexMap;
use orbital_core_base::schema::instantiate::rewrite_trait_expressions;
use orbital_core_base::schema::types::{
    ConfigField, EntityDefinition, EntityRef, ExpectDeclaration, FieldDefinition, FieldUpdate, ListenDefinition, Orbital,
    OrbitalSchema, PageRef, PayloadField, TraitBinding, TraitDefinition, TraitReference,
};
use orbital_core_base::schema::{RewriteVisit, SExpression, SObject};
use orbital_core_base::value::Shared;
#[cfg(feature = "std")]
use quick_xml::escape::resolve_xml_entity;
#[cfg(feature = "std")]
use quick_xml::events::{BytesStart, Event};
#[cfg(feature = "std")]
use quick_xml::Reader;

#[derive(Default)]
struct Node {
    attrs: Vec<(String, String)>,
    children: Vec<(String, Node)>,
    own: String,
    full: String,
}

fn is_xml_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r')
}

fn collapse(text: &str) -> String {
    text.split(is_xml_space)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(feature = "std")]
fn is_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_alphabetic() || c == '_')
        && chars.all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

fn bad(message: impl std::fmt::Display) -> OrbitalError {
    OrbitalError::Eval(EvalError::InvalidArgument(format!("xml/parse: {message}")))
}

#[cfg(feature = "std")]
fn local_name(raw: &[u8]) -> Result<String, OrbitalError> {
    let name = std::str::from_utf8(raw).map_err(bad)?;
    let local = name.rsplit(':').next().unwrap_or(name);
    if is_name(local) {
        Ok(local.to_string())
    } else {
        Err(bad(format!("invalid name `{name}`")))
    }
}

#[cfg(feature = "std")]
fn open(start: &BytesStart) -> Result<(String, Node), OrbitalError> {
    let name = local_name(start.local_name().as_ref())?;
    let mut node = Node::default();
    for attr in start.attributes() {
        let attr = attr.map_err(bad)?;
        if attr.key.as_namespace_binding().is_some() {
            continue;
        }
        let key = local_name(attr.key.local_name().as_ref())?;
        let value = attr.unescape_value().map_err(bad)?.into_owned();
        match node.attrs.iter_mut().find(|(k, _)| *k == key) {
            Some(slot) => slot.1 = value,
            None => node.attrs.push((key, value)),
        }
    }
    Ok((name, node))
}

#[cfg(feature = "std")]
fn parse_tree(text: &str) -> Result<Node, OrbitalError> {
    let mut reader = Reader::from_str(text);
    let mut stack: Vec<(String, Node)> = Vec::new();
    let mut root: Option<Node> = None;

    fn close(stack: &mut [(String, Node)], root: &mut Option<Node>, name: String, node: Node) {
        match stack.last_mut() {
            Some((_, parent)) => {
                parent.full.push_str(&node.full);
                parent.children.push((name, node));
            }
            None => *root = Some(node),
        }
    }

    fn add_text(
        stack: &mut [(String, Node)],
        root: &Option<Node>,
        piece: &str,
    ) -> Result<(), OrbitalError> {
        match stack.last_mut() {
            Some((_, node)) => {
                node.own.push_str(piece);
                node.full.push_str(piece);
                Ok(())
            }
            None if piece.chars().all(is_xml_space) && !piece.is_empty() => Ok(()),
            None if root.is_some() => Err(bad("text after the root element")),
            None => Err(bad("text before the root element")),
        }
    }

    loop {
        match reader.read_event().map_err(bad)? {
            Event::Start(start) => {
                if root.is_some() && stack.is_empty() {
                    return Err(bad("more than one root element"));
                }
                stack.push(open(&start)?);
            }
            Event::Empty(start) => {
                if root.is_some() && stack.is_empty() {
                    return Err(bad("more than one root element"));
                }
                let (name, node) = open(&start)?;
                close(&mut stack, &mut root, name, node);
            }
            Event::End(_) => {
                let (name, node) = stack.pop().ok_or_else(|| bad("unexpected closing tag"))?;
                close(&mut stack, &mut root, name, node);
            }
            Event::Text(piece) => add_text(&mut stack, &root, &piece.decode().map_err(bad)?)?,
            Event::CData(piece) => {
                if stack.is_empty() {
                    return Err(bad("CDATA outside the root element"));
                }
                add_text(&mut stack, &root, &piece.decode().map_err(bad)?)?;
            }
            Event::GeneralRef(reference) => {
                if stack.is_empty() {
                    return Err(bad("entity outside the root element"));
                }
                let decoded = match reference.resolve_char_ref().map_err(bad)? {
                    Some(c) => c.to_string(),
                    None => {
                        let name = reference.decode().map_err(bad)?;
                        resolve_xml_entity(&name)
                            .ok_or_else(|| bad(format!("unknown entity `&{name};`")))?
                            .to_string()
                    }
                };
                add_text(&mut stack, &root, &decoded)?;
            }
            Event::Comment(_) | Event::Decl(_) | Event::PI(_) | Event::DocType(_) => {}
            Event::Eof => break,
        }
    }
    if !stack.is_empty() {
        return Err(bad("unclosed element"));
    }
    root.ok_or_else(|| bad("no root element"))
}

/// XML parsing runs on `quick-xml`, whose byte search needs the standard library; a bare-metal host has no parser.
#[cfg(not(feature = "std"))]
fn parse_tree(_text: &str) -> Result<Node, OrbitalError> {
    Err(bad("xml is not available on a bare-metal host"))
}

fn to_value(node: Node) -> Value {
    let text = collapse(&node.full);
    let own_has_text = node.own.chars().any(|c| !is_xml_space(c));
    if node.attrs.is_empty() && (node.children.is_empty() || own_has_text) {
        return Value::string(text);
    }
    let mut object = ValueMap::default();
    for (key, value) in node.attrs {
        object.insert(format!("@{key}").into(), Value::string(value));
    }
    let leaf_or_mixed = node.children.is_empty() || own_has_text;
    for (name, child) in node.children {
        let value = to_value(child);
        match object.get_mut(&name) {
            Some(Value::Array(items)) => items.boxed_mut().push(value),
            Some(existing) => {
                let first = std::mem::replace(existing, Value::Null);
                *existing = Value::array(vec![first, value]);
            }
            None => {
                object.insert(name.into(), value);
            }
        }
    }
    if leaf_or_mixed && !text.is_empty() {
        object.insert("#text".into(), Value::string(text));
    }
    Value::object(object)
}

pub fn parse_xml(text: &str) -> Result<Value, OrbitalError> {
    parse_tree(text).map(to_value)
}

/// Make every list-typed path of `paths` (relative to `value`) a list: a lone child is wrapped, an absent one stays
/// absent, and the rest of a path descends into each element of a list.
fn apply_list_paths(value: &mut Value, paths: &[Vec<String>]) {
    match value {
        Value::Array(items) => {
            if let Some(boxed) = items.as_boxed_mut() {
                boxed.iter_mut().for_each(|item| apply_list_paths(item, paths));
            }
        }
        Value::Object(map) => {
            let mut heads: Vec<&str> = paths
                .iter()
                .filter_map(|p| p.first())
                .map(String::as_str)
                .collect();
            heads.dedup();
            for head in heads {
                let Some(child) = map.get_mut(head) else {
                    continue;
                };
                if paths.iter().any(|p| p.len() == 1 && p[0] == head)
                    && !matches!(child, Value::Array(_))
                {
                    *child = Value::array(vec![std::mem::replace(child, Value::Null)]);
                }
                let rest: Vec<Vec<String>> = paths
                    .iter()
                    .filter(|p| p.len() > 1 && p[0] == head)
                    .map(|p| p[1..].to_vec())
                    .collect();
                if !rest.is_empty() {
                    apply_list_paths(child, &rest);
                }
            }
        }
        _ => {}
    }
}

fn list_paths_of(value: Value) -> Result<Vec<Vec<String>>, OrbitalError> {
    let malformed = || bad("the list-path argument must be a list of lists of field names");
    let Value::Array(paths) = value else {
        return Err(malformed());
    };
    paths
        .into_inner()
        .into_vec()
        .into_iter()
        .map(|path| match path {
            Value::Array(segments) => segments
                .into_inner()
                .into_vec()
                .into_iter()
                .map(|s| match s {
                    Value::String(name) => Ok(name.into_inner()),
                    _ => Err(malformed()),
                })
                .collect(),
            _ => Err(malformed()),
        })
        .collect()
}

/// The dotted-path descriptor of a declared shape: every field path whose type is a list, nested shapes and list
/// elements walked through. An attribute (`@name`) is always a string, so a path never runs through one.
pub fn list_paths(fields: &[PayloadField]) -> Vec<Vec<String>> {
    fn walk(fields: &[PayloadField], prefix: &[String], out: &mut Vec<Vec<String>>) {
        for field in fields {
            if field.name.starts_with('@') {
                continue;
            }
            let mut path = prefix.to_vec();
            path.push(field.name.clone());
            if field.field_type.starts_with('[') {
                out.push(path.clone());
            }
            if let Some(children) = &field.properties {
                walk(children, &path, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(fields, &[], &mut out);
    out
}

type ShapeTypes = std::collections::BTreeMap<String, Vec<PayloadField>>;

fn bake_expression(expr: &SExpression, types: &ShapeTypes) -> Option<SExpression> {
    let baked = expr
        .try_rewrite(
            |_| Ok::<_, std::convert::Infallible>(RewriteVisit::Descend),
            |node| {
                let SExpression::Array(items) = &node else {
                    return Ok(node);
                };
                let [SExpression::String(op), _, SExpression::String(shape)] = items.as_slice() else {
                    return Ok(node);
                };
                if op.as_str() != "xml/parse" {
                    return Ok(node);
                }
                let paths = types.get(shape.as_str()).map(|fields| list_paths(fields)).unwrap_or_default();
                if paths.is_empty() {
                    return Ok(node);
                }
                let mut descriptor = vec![SExpression::string("list")];
                descriptor.extend(paths.into_iter().map(|path| {
                    let mut entry = vec![SExpression::string("list")];
                    entry.extend(path.into_iter().map(SExpression::string));
                    SExpression::array(entry)
                }));
                let mut call: Vec<SExpression> = items.iter().cloned().collect();
                call.push(SExpression::array(descriptor));
                Ok(SExpression::array(call))
            },
        )
        .unwrap_or_else(|never| match never {});
    (!baked.same_node(expr)).then_some(baked)
}

/// Walks every typed position of an orbital that holds an expression; a shared handle is replaced only when an edit
/// landed under it, and a trait body shared by several uses is edited once.
struct Baker<'a> {
    types: &'a ShapeTypes,
    changed: bool,
    bodies: std::collections::HashMap<*const TraitDefinition, std::sync::Arc<TraitDefinition>>,
}

impl Baker<'_> {
    fn scoped<T: Clone>(&mut self, current: &T, edit: impl FnOnce(&mut Self, &mut T)) -> Option<T> {
        let outer = std::mem::take(&mut self.changed);
        let mut copy = current.clone();
        edit(self, &mut copy);
        let inner = std::mem::replace(&mut self.changed, outer);
        self.changed |= inner;
        inner.then_some(copy)
    }

    fn shared<T: Clone>(&mut self, slot: &mut Shared<T>, edit: impl FnOnce(&mut Self, &mut T)) {
        if let Some(copy) = self.scoped(&**slot, edit) {
            *slot = Shared::new(copy);
        }
    }

    fn arc<T: Clone>(&mut self, slot: &mut std::sync::Arc<T>, edit: impl FnOnce(&mut Self, &mut T)) {
        if let Some(copy) = self.scoped(&**slot, edit) {
            *slot = std::sync::Arc::new(copy);
        }
    }

    fn expr(&mut self, e: &mut SExpression) {
        if let Some(baked) = bake_expression(e, self.types) {
            *e = baked;
            self.changed = true;
        }
    }

    fn opt(&mut self, e: &mut Option<SExpression>) {
        if let Some(e) = e {
            self.expr(e);
        }
    }

    fn all(&mut self, es: &mut Option<Vec<SExpression>>) {
        for e in es.iter_mut().flatten() {
            self.expr(e);
        }
    }

    fn object(&mut self, object: &mut SObject) {
        for value in object.values_mut() {
            self.expr(value);
        }
    }

    fn field(&mut self, f: &mut FieldDefinition) {
        self.opt(&mut f.default);
        self.opt(&mut f.derived);
        if let Some(FieldUpdate::Policy(e)) = &mut f.update {
            self.expr(e);
        }
        if let Some(slot) = &mut f.items {
            self.shared(slot, |b, v| b.field(v));
        }
        if let Some(slot) = &mut f.additional_properties {
            self.shared(slot, |b, v| b.field(v));
        }
        if let Some(slot) = &mut f.properties {
            self.shared(slot, |b, m| m.values_mut().for_each(|v| b.field(v)));
        }
    }

    fn fields(&mut self, fields: &mut [FieldDefinition]) {
        fields.iter_mut().for_each(|f| self.field(f));
    }

    fn opt_fields(&mut self, fields: &mut Option<Vec<FieldDefinition>>) {
        if let Some(fields) = fields {
            self.fields(fields);
        }
    }

    fn knob(&mut self, knob: &mut ConfigField) {
        self.opt(&mut knob.default);
        if let Some(slot) = &mut knob.additional_properties {
            self.shared(slot, |b, v| b.field(v));
        }
    }

    fn config(&mut self, config: &mut Option<IndexMap<String, ConfigField>>) {
        for knob in config.iter_mut().flat_map(|c| c.values_mut()) {
            self.knob(knob);
        }
    }

    fn listen(&mut self, listen: &mut ListenDefinition) {
        self.opt(&mut listen.guard);
        self.opt(&mut listen.key);
    }

    fn listens(&mut self, listens: &mut [ListenDefinition]) {
        listens.iter_mut().for_each(|l| self.listen(l));
    }

    fn policies(
        &mut self,
        read: &mut Option<SExpression>,
        create: &mut Option<SExpression>,
        update: &mut Option<SExpression>,
        delete: &mut Option<SExpression>,
        invariants: &mut Option<Vec<SExpression>>,
    ) {
        self.opt(read);
        self.opt(create);
        self.opt(update);
        self.opt(delete);
        self.all(invariants);
    }

    fn entity_def(&mut self, e: &mut EntityDefinition) {
        self.shared(&mut e.fields, |b, v| b.fields(v));
        for row in e.instances.iter_mut().flatten() {
            self.object(row);
        }
        for row in e.locale_instances.iter_mut().flat_map(|m| m.values_mut()).flatten() {
            self.object(row);
        }
        self.policies(
            &mut e.read_policy,
            &mut e.create_policy,
            &mut e.update_policy,
            &mut e.delete_policy,
            &mut e.invariants,
        );
    }

    fn entity_ref(&mut self, e: &mut EntityRef) {
        match e {
            EntityRef::Inline(def) => self.entity_def(def),
            EntityRef::Extends(extends) => self.opt_fields(&mut extends.fields),
            EntityRef::Reference(_) => {}
        }
    }

    fn binding(&mut self, binding: &mut TraitBinding) {
        self.config(&mut binding.config);
        if let Some(listens) = &mut binding.listens {
            self.listens(listens);
        }
    }

    fn trait_def(&mut self, td: &mut TraitDefinition) {
        let types = self.types;
        rewrite_trait_expressions(td, |e| bake_expression(e, types).is_some(), &mut |e| self.expr(e));
        self.config(&mut td.config);
        for entity in td.data_entities.iter_mut().flatten() {
            self.entity_def(entity);
        }
        if let Some(slot) = &mut td.dropped_listens {
            self.shared(slot, |b, v| b.listens(v));
        }
        if let Some(slot) = &mut td.source_entity_definition {
            self.arc(slot, |b, v| b.entity_def(v));
        }
    }

    fn trait_body(&mut self, body: &mut std::sync::Arc<TraitDefinition>) {
        let key = std::sync::Arc::as_ptr(body);
        if let Some(edited) = self.bodies.get(&key) {
            *body = edited.clone();
            return;
        }
        self.arc(body, |b, v| b.trait_def(v));
        self.bodies.insert(key, body.clone());
    }

    fn trait_refs(&mut self, refs: &mut [TraitReference]) {
        for reference in refs {
            match reference {
                TraitReference::Inline(body) => self.trait_body(body),
                TraitReference::Bound { body, binding } => {
                    self.trait_body(body);
                    self.arc(binding, |b, v| b.binding(v));
                }
                TraitReference::Reference { binding, .. } => self.binding(binding),
            }
        }
    }

    fn page(&mut self, page: &mut PageRef) {
        match page {
            PageRef::Inline(def) => {
                self.opt(&mut def.address);
                if let Some(refs) = &mut def.traits {
                    self.trait_refs(refs);
                }
                for section in def.sections.iter_mut().flatten() {
                    if let Some(props) = &mut section.props {
                        self.object(props);
                    }
                }
            }
            PageRef::Object(object) => {
                self.opt(&mut object.address);
                if let Some(refs) = &mut object.traits {
                    self.trait_refs(refs);
                }
            }
            PageRef::Reference(_) => {}
        }
    }

    fn expect(&mut self, declaration: &mut ExpectDeclaration) {
        match declaration {
            ExpectDeclaration::Identity { shape, .. } => self.opt_fields(shape),
            ExpectDeclaration::Entity {
                shape,
                read_policy,
                create_policy,
                update_policy,
                delete_policy,
                invariants,
                ..
            } => {
                self.opt_fields(shape);
                self.policies(read_policy, create_policy, update_policy, delete_policy, invariants);
            }
            ExpectDeclaration::State { holds, .. } => self.opt(holds),
            ExpectDeclaration::Transition { ensures, .. } => self.all(ensures),
            ExpectDeclaration::Config { knob, .. } => self.knob(knob),
            ExpectDeclaration::Event { .. } | ExpectDeclaration::Page { .. } => {}
        }
    }

    fn orbital(&mut self, orbital: &mut Orbital) {
        for used in orbital.uses.iter_mut().flatten() {
            self.config(&mut used.config);
        }
        for declaration in orbital.expects.iter_mut().flatten() {
            self.expect(declaration);
        }
        self.entity_ref(&mut orbital.entity);
        for entity in orbital.auxiliary_entities.iter_mut().flatten() {
            self.entity_ref(entity);
        }
        self.trait_refs(&mut orbital.traits);
        for page in orbital.pages.iter_mut().flatten() {
            self.page(page);
        }
        if let Some(listens) = &mut orbital.listens {
            self.listens(listens);
        }
        self.config(&mut orbital.config);
        if let Some(reference) = &mut orbital.reference {
            self.config(&mut reference.config);
            self.opt_fields(&mut reference.extend);
            self.opt_fields(&mut reference.retype);
            for over in reference.traits.iter_mut().flat_map(|t| t.values_mut()) {
                self.binding(&mut over.0);
            }
            for listen in reference.listens.iter_mut().flatten() {
                self.listen(&mut listen.listen);
            }
        }
    }
}

/// Whether the orbital calls `xml/parse` anywhere, read as a stream of steps with each shared expression met once.
fn calls_xml_parse(orbital: &orbital_core_base::schema::Orbital) -> bool {
    let mut found = false;
    orbital_core_base::serde_walk::once_calls(orbital, "xml/parse", 1, &mut |_| found = true);
    found
}

/// Rewrite every `(xml/parse s Shape)` whose `Shape` is one of its orbital's declared struct aliases and declares
/// list fields into `(xml/parse s Shape paths)`. Idempotent: a call that already carries `paths` is left alone, and
/// so is a bare name no orbital declares (the validator reports it).
pub fn bake_list_shapes(schema: &mut OrbitalSchema) -> Result<(), serde_json::Error> {
    for orbital in &mut schema.orbitals {
        let Some(types) = orbital.types.clone().filter(|t| !t.is_empty()) else {
            continue;
        };
        if !calls_xml_parse(orbital) {
            continue;
        }
        let mut baker = Baker { types: &types, changed: false, bodies: std::collections::HashMap::new() };
        baker.orbital(orbital);
    }
    Ok(())
}

pub struct XmlValidOp;
impl StrictOperator for XmlValidOp {
    fn apply(&self, args: &[&Value], _ctx: &BindingContext) -> EvalResult {
        if args.len() != 1 {
            return Err(OrbitalError::Eval(EvalError::InvalidArgument(
                "xml/valid: expected exactly one argument".into(),
            )));
        }
        match args[0] {
            Value::String(text) => Ok(Value::Bool(parse_tree(text).is_ok())),
            other => Err(OrbitalError::Eval(EvalError::TypeMismatch {
                expected: "string".into(),
                actual: other.type_name().into(),
            })),
        }
    }
}

pub struct XmlParseOp;
impl Operator for XmlParseOp {
    fn operand_read(&self, operand: usize) -> orbital_core_base::ir::step::OperandRead {
        if operand == 1 { orbital_core_base::ir::step::OperandRead::Unevaluated } else { orbital_core_base::ir::step::OperandRead::Evaluated }
    }

    fn evaluate(&self, args: &[SExpression], ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "xml/parse", >= 2);
        let paths = match args.get(2) {
            Some(expr) => list_paths_of(eval_expr(expr, ctx)?)?,
            None => Vec::new(),
        };
        super::json::shape_operand(&args[1])?;
        parsed_with_lists(&eval_expr(&args[0], ctx)?, &paths)
    }

    fn evaluation(&self) -> OperatorEvaluation {
        OperatorEvaluation::Site
    }

    fn apply_values(&self, args: &mut [Value], site: &dyn CallSite, _ctx: &BindingContext) -> Option<EvalResult> {
        require_arity_some!(args, "xml/parse", 2);
        let paths = match args.get_mut(2).map(std::mem::take) {
            Some(listed) => list_paths_of(listed),
            None => Ok(Vec::new()),
        };
        let shape = super::json::written_shape(args, site, 1);
        Some(paths.and_then(|paths| {
            super::json::shape_operand(&shape)?;
            parsed_with_lists(&args[0], &paths)
        }))
    }
}

/// The value XML text decodes to, with each of `paths` read as a list; null when the text is not XML.
fn parsed_with_lists(input: &Value, paths: &[Vec<String>]) -> EvalResult {
    let Ok(mut value) = parse_xml(input.text()?) else {
        return Ok(Value::Null);
    };
    apply_list_paths(&mut value, paths);
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn string(value: &Value) -> &str {
        match value {
            Value::String(s) => s,
            other => panic!("expected a string, got {other:?}"),
        }
    }

    #[test]
    fn a_whitespace_only_container_has_no_text_but_a_single_text_node_does() {
        let Value::Object(map) = parse_xml("<a>\n <b>x</b>\n</a>").unwrap() else {
            panic!("object")
        };
        assert!(map.get("#text").is_none());
        assert_eq!(string(map.get("b").unwrap()), "x");
    }

    #[test]
    fn an_xml_space_set_excludes_the_no_break_space() {
        assert_eq!(
            string(&parse_xml("<a>\u{a0}x\u{a0}</a>").unwrap()),
            "\u{a0}x\u{a0}"
        );
    }

    fn field(name: &str, ty: &str, properties: Option<Vec<PayloadField>>) -> PayloadField {
        PayloadField {
            properties: properties.map(Into::into),
            ..orbital_core_base::json_value::from_json_value(&serde_json::json!({ "name": name, "type": ty })).unwrap()
        }
    }

    fn feed() -> Vec<PayloadField> {
        vec![
            field("title", "string", None),
            field("@href", "[string]", None),
            field(
                "entry",
                "[object]",
                Some(vec![
                    field("id", "string", None),
                    field(
                        "author",
                        "[object]",
                        Some(vec![field("name", "string", None)]),
                    ),
                    field(
                        "owner",
                        "object",
                        Some(vec![field("tags", "[string]", None)]),
                    ),
                ]),
            ),
        ]
    }

    #[test]
    fn list_paths_walk_nested_shapes_and_list_elements_but_never_an_attribute() {
        assert_eq!(
            list_paths(&feed()),
            vec![
                vec!["entry".to_string()],
                vec!["entry".to_string(), "author".to_string()],
                vec!["entry".to_string(), "owner".to_string(), "tags".to_string()],
            ]
        );
        assert!(
            list_paths(&[field("a", "string", None)]).is_empty(),
            "control: no list field, no paths"
        );
    }

    #[test]
    fn list_paths_wrap_a_lone_child_at_every_depth_and_leave_the_rest() {
        let paths = list_paths(&feed());
        let mut value = parse_xml(
            "<f><title>t</title><entry><id>1</id><author><name>A</name></author><owner><tags>x</tags></owner></entry></f>",
        )
        .unwrap();
        apply_list_paths(&mut value, &paths);
        let json = serde_json::to_value(&value).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "title": "t",
                "entry": [{ "id": "1", "author": [{ "name": "A" }], "owner": { "tags": ["x"] } }]
            })
        );
        let mut absent = parse_xml("<f><title>t</title></f>").unwrap();
        apply_list_paths(&mut absent, &paths);
        assert_eq!(
            serde_json::to_value(&absent).unwrap(),
            serde_json::json!({ "title": "t" })
        );
        let mut bare = parse_xml("<f><entry><id>1</id></entry></f>").unwrap();
        apply_list_paths(&mut bare, &[]);
        assert_eq!(
            serde_json::to_value(&bare).unwrap(),
            serde_json::json!({ "entry": { "id": "1" } })
        );
    }

    fn schema_with(call: serde_json::Value, types: serde_json::Value) -> OrbitalSchema {
        orbital_core_base::json_value::from_json_value(&serde_json::json!({
            "name": "app",
            "orbitals": [{
                "name": "O",
                "entity": { "name": "E", "persistence": "runtime", "fields": [] },
                "traits": [{
                    "name": "T",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "GO" }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "effects": [["set", "@entity.x", call]] }]
                    }
                }],
                "types": types
            }]
        }))
        .unwrap()
    }

    fn baked_call(schema: &OrbitalSchema) -> serde_json::Value {
        let tree = serde_json::to_value(schema).unwrap();
        tree["orbitals"][0]["traits"][0]["stateMachine"]["transitions"][0]["effects"][0][2].clone()
    }

    #[test]
    fn bake_appends_the_list_paths_to_a_call_naming_a_declared_shape() {
        let types = serde_json::json!({ "Feed": [{ "name": "entry", "type": "[object]", "properties": [{ "name": "id", "type": "string" }] }] });
        let mut schema = schema_with(
            serde_json::json!(["xml/parse", "@payload.body", "Feed"]),
            types,
        );
        bake_list_shapes(&mut schema).unwrap();
        let expected = serde_json::json!([
            "xml/parse",
            "@payload.body",
            "Feed",
            ["list", ["list", "entry"]]
        ]);
        assert_eq!(baked_call(&schema), expected);
        bake_list_shapes(&mut schema).unwrap();
        assert_eq!(baked_call(&schema), expected, "idempotent");
    }

    #[test]
    fn bake_edits_a_nested_call_and_a_shared_trait_body_once() {
        let types = serde_json::json!({ "Feed": [{ "name": "entry", "type": "[object]" }] });
        let mut schema = schema_with(
            serde_json::json!(["if", true, ["xml/parse", "@payload.body", "Feed"], ["xml/parse", "x", "Feed", ["list"]]]),
            types,
        );
        let shared = match &schema.orbitals[0].traits[0] {
            TraitReference::Inline(body) => body.clone(),
            other => panic!("inline expected, got {other:?}"),
        };
        schema.orbitals[0].traits.push(TraitReference::Inline(shared));
        bake_list_shapes(&mut schema).unwrap();
        let TraitReference::Inline(first) = &schema.orbitals[0].traits[0] else { panic!("inline") };
        let TraitReference::Inline(second) = &schema.orbitals[0].traits[1] else { panic!("inline") };
        assert!(std::sync::Arc::ptr_eq(first, second), "one edited body, shared");
        assert_eq!(
            baked_call(&schema),
            serde_json::json!([
                "if",
                true,
                ["xml/parse", "@payload.body", "Feed", ["list", ["list", "entry"]]],
                ["xml/parse", "x", "Feed", ["list"]]
            ])
        );
    }

    #[test]
    fn bake_reaches_entity_fields_and_page_props_not_only_traits() {
        let call = serde_json::json!(["xml/parse", "@entity.raw", "Feed"]);
        let baked = serde_json::json!(["xml/parse", "@entity.raw", "Feed", ["list", ["list", "entry"]]]);
        let mut schema: OrbitalSchema = orbital_core_base::json_value::from_json_value(&serde_json::json!({
            "name": "app",
            "orbitals": [{
                "name": "O",
                "entity": { "name": "E", "persistence": "runtime", "fields": [
                    { "name": "x", "type": "string", "derived": call },
                    { "name": "y", "type": "string", "default": call }
                ], "invariants": [call] },
                "traits": [],
                "pages": [{ "name": "P", "path": "/", "sections": [{ "props": { "v": call } }] }],
                "types": { "Feed": [{ "name": "entry", "type": "[object]" }] }
            }]
        }))
        .unwrap();
        bake_list_shapes(&mut schema).unwrap();
        let tree = serde_json::to_value(&schema).unwrap();
        let o = &tree["orbitals"][0];
        assert_eq!(o["entity"]["fields"][0]["derived"], baked);
        assert_eq!(o["entity"]["fields"][1]["default"], baked);
        assert_eq!(o["entity"]["invariants"][0], baked);
        assert_eq!(o["pages"][0]["sections"][0]["props"]["v"], baked);
    }

    #[test]
    fn bake_leaves_a_shape_without_lists_and_an_undeclared_name_bare() {
        let flat = serde_json::json!({ "Row": [{ "name": "id", "type": "string" }] });
        let mut schema = schema_with(
            serde_json::json!(["xml/parse", "@payload.body", "Row"]),
            flat.clone(),
        );
        bake_list_shapes(&mut schema).unwrap();
        assert_eq!(
            baked_call(&schema),
            serde_json::json!(["xml/parse", "@payload.body", "Row"])
        );
        let mut undeclared = schema_with(
            serde_json::json!(["xml/parse", "@payload.body", "Nope"]),
            flat,
        );
        bake_list_shapes(&mut undeclared).unwrap();
        assert_eq!(
            baked_call(&undeclared),
            serde_json::json!(["xml/parse", "@payload.body", "Nope"])
        );
    }

    #[test]
    fn a_program_is_scanned_for_xml_parse_calls_without_writing_it_out() {
        let types = serde_json::json!({ "Feed": [{ "name": "id", "type": "string" }] });
        let calling = schema_with(serde_json::json!(["xml/parse", "@payload.body", "Feed"]), types.clone());
        assert!(calls_xml_parse(&calling.orbitals[0]));
        let quoting = schema_with(serde_json::json!(["set", "@entity.id", "xml/parse"]), types);
        assert!(!calls_xml_parse(&quoting.orbitals[0]));
    }

    #[test]
    fn a_name_check_accepts_prefixes_dashes_and_digits_after_the_start() {
        assert!(is_name("primary_category") && is_name("a-b.c9") && !is_name("9a") && !is_name(""));
    }

    #[test]
    fn a_null_input_or_shape_is_a_type_mismatch_and_text_parses() {
        let run = |form: serde_json::Value| {
            let expr: SExpression = orbital_core_base::json_value::from_json_value(&form).unwrap();
            eval_expr(&expr, &BindingContext::default())
        };
        assert!(run(serde_json::json!(["xml/parse", null, "Shape"])).is_err());
        assert!(run(serde_json::json!(["xml/parse", "<a>x</a>", null])).is_err());
        assert_eq!(
            run(serde_json::json!(["xml/parse", "<a>x</a>", "Shape"])).unwrap(),
            Value::string("x")
        );
        assert_eq!(
            run(serde_json::json!(["xml/parse", "<a>", "Shape"])).unwrap(),
            Value::Null
        );
    }
}
