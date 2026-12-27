//! The one row filter: a row leaving the kernel is judged by its own entity's `@read`. Which values are rows comes
//! only from the program's IR ([`RowSite`]) or the kernel's [`RowTag`], never from a payload's shape.

use super::*;
use super::hop::HopReason;
use crate::effects::live_push::StreamItem;
use crate::effects::response::{response_entry, EventResponse, ServerEffectKind};
use crate::process_result::ProcessEventResult;
use crate::entity_access::{Judge, ReadFault, ReadScope};
use orbital_core_base::bus_event::RowTag;
use orbital_core_base::ir::types::{payload_tuple_slots, payload_type_shape, OirType};
use orbital_core_base::language::program_types::program_type_field;
use orbital_core_base::schema::types::{FieldDefinition, FieldType, ListenSource, PayloadField};
use orbital_core_base::sealed::is_sealed_type;

/// One step from a value towards a position that holds rows.
#[derive(Clone, PartialEq)]
pub(crate) enum Step {
    Field(Box<str>),
    At(usize),
    Each,
    /// Every value of a map; `except` are an open object's declared keys.
    Values(Box<[Box<str>]>),
}

/// The container declared at the end of a site's path.
#[derive(Clone, PartialEq)]
pub(crate) enum Holds {
    One,
    List,
    MapValues(Box<[Box<str>]>),
}

/// A position whose declared type is an entity. The rows' own nested positions are the entity's sites
/// (`row_emit_sites[ENTITY_SITES]`), applied to each row kept.
#[derive(Clone, PartialEq)]
pub(crate) struct RowSite {
    pub path: Box<[Step]>,
    pub entity: Box<str>,
    pub holds: Holds,
}

/// The key of `row_emit_sites` under which each entity's own sites are held; no trait is named empty.
const ENTITY_SITES: &str = "";

type TypeAliases = std::collections::BTreeMap<String, Vec<PayloadField>>;

/// What a strip removed for one viewer, gathered only while hops are read.
#[derive(Default)]
pub(crate) struct RowsCut {
    /// Removals a read policy made, by entity: occurrences in the frame, so a row it carries twice counts twice.
    by_policy: core::cell::RefCell<Vec<(Box<str>, u32)>>,
    /// A delete notice went because its row is no longer held: no policy judged it.
    unheld: core::cell::Cell<bool>,
}

impl RowsCut {
    fn add(&self, entity: &str, rows: usize) {
        let Ok(rows) = u32::try_from(rows) else { return };
        if rows == 0 {
            return;
        }
        let mut cut = self.by_policy.borrow_mut();
        match cut.iter_mut().find(|(held, _)| &**held == entity) {
            Some((_, held)) => *held = held.saturating_add(rows),
            None => cut.push((entity.into(), rows)),
        }
    }

    pub(crate) fn unheld(&self) -> bool {
        self.unheld.get()
    }

    pub(crate) fn by_entity(self) -> Vec<(Box<str>, u32)> {
        self.by_policy.into_inner()
    }
}

/// Why a row is not given to a viewer.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Refused {
    Policy,
    RowNotHeld,
}

/// One strip pass: who reads, and what it removed for them.
#[derive(Clone, Copy)]
struct Reading<'a> {
    viewer: Judge<'a>,
    cut: Option<&'a RowsCut>,
}

impl Reading<'_> {
    fn cut_rows(&self, entity: &str, rows: usize) {
        if let Some(cut) = self.cut {
            cut.add(entity, rows);
        }
    }

    fn refused(&self, entity: &str, refused: Refused) {
        match refused {
            Refused::Policy => self.cut_rows(entity, 1),
            Refused::RowNotHeld => {
                if let Some(cut) = self.cut {
                    cut.unheld.set(true);
                }
            }
        }
    }
}

/// The names a trait's declarations may use: its orbital's type aliases, then its program's, and the entities the
/// programs `expects`.
#[derive(Clone, Copy, Default)]
pub(super) struct Aliases<'a> {
    pub orbital: Option<&'a TypeAliases>,
    pub program: Option<&'a TypeAliases>,
    pub expected: Option<&'a HashSet<String>>,
}

struct SiteWalk<'a> {
    entities: &'a HashMap<String, Arc<EntityDefinition>>,
    policies: &'a EntityAccessTable,
    linked: Option<&'a str>,
    aliases: Aliases<'a>,
    path: Vec<Step>,
    /// The aliases being expanded, each with whether it was reached again inside itself.
    open: Vec<(String, bool)>,
    /// A by-name back reference was met, whose own positions no path can express.
    by_name: bool,
    out: Vec<RowSite>,
}

impl<'a> SiteWalk<'a> {
    fn new(next: &'a super::program_snapshot::ProgramSnapshot, linked: Option<&'a str>, aliases: Aliases<'a>) -> Self {
        SiteWalk {
            entities: &next.entity_definitions,
            policies: &next.entity_policies,
            linked,
            aliases,
            path: Vec::new(),
            open: Vec::new(),
            by_name: false,
            out: Vec::new(),
        }
    }

    fn push(&mut self, entity: &str) {
        let mut path = self.path.clone();
        let holds = match path.last() {
            Some(Step::Each) => {
                path.pop();
                Holds::List
            }
            Some(Step::Values(except)) => {
                let except = except.clone();
                path.pop();
                Holds::MapValues(except)
            }
            _ => Holds::One,
        };
        let site = RowSite { path: path.into_boxed_slice(), entity: Box::from(entity), holds };
        if !self.out.contains(&site) {
            self.out.push(site);
        }
    }

    fn within<T>(&mut self, step: Step, walk: impl FnOnce(&mut Self) -> T) -> T {
        self.path.push(step);
        let out = walk(self);
        self.path.pop();
        out
    }

    fn payload(&mut self, field: &PayloadField) -> Result<(), String> {
        let text = field.field_type.trim();
        let list = text.starts_with('[');
        if text != "union" {
            if let Some(entity) = field.entity.as_deref().filter(|entity| !entity.starts_with('@')) {
                if list {
                    self.within(Step::Each, |walk| walk.push(entity));
                } else {
                    self.push(entity);
                }
                return Ok(());
            }
        }
        // A union's variants and a tuple's slots ride `properties`; a variant's name is a tag, not a key.
        if text == "union" && field.properties.as_ref().is_some_and(|p| !p.is_empty()) {
            return field.properties.iter().flat_map(|p| p.iter()).try_for_each(|variant| self.payload(variant));
        }
        if let Some(slots) = payload_tuple_slots(field) {
            return slots.into_iter().enumerate().try_for_each(|(at, slot)| self.within(Step::At(at), |walk| walk.payload(slot)));
        }
        if let Some(items) = field.items.as_deref() {
            let step = if list || matches!(text, "array" | "list") {
                Some(Step::Each)
            } else if text.starts_with("Map<") || (text == "object" && field.properties.is_none() && field.additional_properties.is_none()) {
                Some(Step::Values(Box::default()))
            } else {
                None
            };
            if let Some(step) = step {
                return self.within(step, |walk| walk.payload(items));
            }
        }
        if let Some(extra) = field.additional_properties.as_deref() {
            let declared = field.properties.iter().flat_map(|p| p.iter()).map(|p| Box::from(p.name.as_str())).collect();
            self.within(Step::Values(declared), |walk| walk.payload(extra))?;
        }
        match &field.properties {
            Some(properties) if properties.is_empty() => {
                if field.additional_properties.is_some() {
                    return Ok(());
                }
                self.text(text)
            }
            Some(properties) => {
                let members = |walk: &mut Self| {
                    properties.iter().try_for_each(|p| walk.within(Step::Field(p.name.as_str().into()), |walk| walk.payload(p)))
                };
                if list {
                    self.within(Step::Each, members)
                } else {
                    members(self)
                }
            }
            None => match &field.relation {
                Some(relation) => {
                    if relation.is_to_many() {
                        self.within(Step::Each, |walk| walk.related(&relation.entity))
                    } else {
                        self.related(&relation.entity)
                    }
                }
                None if field.additional_properties.is_some() => Ok(()),
                None => self.text(text),
            },
        }
    }

    /// A type written only as text.
    fn text(&mut self, text: &str) -> Result<(), String> {
        let text = text.trim().trim_end_matches('?');
        if text.contains("@entity(") {
            return Err(format!("`{text}` names no entity"));
        }
        if let Some(name) = text.strip_suffix(['*', '+']) {
            return self.within(Step::Each, |walk| walk.named(name));
        }
        // A bare `array`, `json` or empty text declares no type at all, so it declares no row position.
        match payload_type_shape(text) {
            Ok(shape) => self.shape(&shape),
            Err(_) => Ok(()),
        }
    }

    fn shape(&mut self, shape: &OirType) -> Result<(), String> {
        match shape {
            OirType::Reference { entity } | OirType::Row { entity } => self.named(entity),
            OirType::TypeRef { name } => self.named(name),
            OirType::Optional { inner } => self.shape(inner),
            OirType::Array { inner } => self.within(Step::Each, |walk| walk.shape(inner)),
            OirType::Map { value, .. } => self.within(Step::Values(Box::default()), |walk| walk.shape(value)),
            OirType::Tuple { items } => {
                items.iter().enumerate().try_for_each(|(at, item)| self.within(Step::At(at), |walk| walk.shape(item)))
            }
            OirType::Var { name } => Err(format!("the type variable `${name}` is unbound")),
            _ => Ok(()),
        }
    }

    /// A declared relation's target is an entity whether or not it is registered yet.
    fn related(&mut self, entity: &str) -> Result<(), String> {
        if entity.starts_with('@') {
            return self.named(entity);
        }
        self.push(entity);
        Ok(())
    }

    fn named(&mut self, name: &str) -> Result<(), String> {
        let name = name.trim_end_matches('?');
        if name == "@entity" {
            let linked = self.linked.ok_or_else(|| "`@entity` in a trait with no linked entity".to_string())?;
            self.push(linked);
            return Ok(());
        }
        // The payload of an event named at run time: no declared type to walk.
        if name.starts_with("@payload(") {
            return Ok(());
        }
        if name == "@user" {
            // With no identity entity the position holds the viewer's id as text.
            let entities = self.entities;
            if let Some(identity) = entities.values().find(|def| def.identity) {
                self.push(&identity.name);
            }
            return Ok(());
        }
        let expected = self.aliases.expected.is_some_and(|names| names.contains(name));
        if expected || self.entities.contains_key(name) || self.policies.contains_key(name) {
            self.push(name);
            return Ok(());
        }
        let aliases = self.aliases;
        let alias = aliases.orbital.and_then(|a| a.get(name)).or_else(|| aliases.program.and_then(|a| a.get(name)));
        let Some(members) = alias else {
            let builtin = matches!(name, "entity" | "field" | "secret" | "EventAddress")
                || FieldType::from_primitive_name(name).is_some()
                || program_type_field(name).is_some()
                || is_sealed_type(name);
            return if builtin { Ok(()) } else { Err(format!("`{name}` is no entity, type alias or built-in type")) };
        };
        if let Some((_, again)) = self.open.iter_mut().find(|(open, _)| open == name) {
            *again = true;
            return Ok(());
        }
        let sites = self.out.len();
        self.open.push((name.to_string(), false));
        let walked = match members.as_slice() {
            [only] if only.name.is_empty() => self.payload(only),
            members => members.iter().try_for_each(|m| self.within(Step::Field(m.name.as_str().into()), |walk| walk.payload(m))),
        };
        let again = self.open.pop().is_some_and(|(_, again)| again);
        walked?;
        if again && self.out.len() > sites {
            return Err(format!("the type `{name}` holds rows and contains itself: its nested rows cannot be judged"));
        }
        Ok(())
    }

    /// An entity's declared field. Its shape is inlined, so no alias is read; an opaque `object` declares no row.
    fn field(&mut self, field: &FieldDefinition) -> Result<(), String> {
        if field.field_type == FieldType::Field {
            return Ok(());
        }
        if let Some(relation) = &field.relation {
            return if relation.is_to_many() {
                self.within(Step::Each, |walk| walk.related(&relation.entity))
            } else {
                self.related(&relation.entity)
            };
        }
        match field.record.as_deref() {
            Some("@entity") => self.named("@entity")?,
            Some(record) if self.entities.contains_key(record) || self.policies.contains_key(record) => self.push(record),
            _ => {}
        }
        if field.field_type == FieldType::Union {
            match &field.properties {
                Some(variants) if !variants.is_empty() => return variants.values().try_for_each(|v| self.field(v)),
                _ => {
                    let named = field.values.iter().flatten().any(|name| !is_sealed_type(name));
                    self.by_name |= named;
                    return Ok(());
                }
            }
        }
        if field.field_type == FieldType::Tuple {
            return field.tuple_slots().into_iter().enumerate().try_for_each(|(at, slot)| self.within(Step::At(at), |walk| walk.field(slot)));
        }
        if let Some(items) = field.items.as_deref() {
            if field.field_type == FieldType::Array {
                return self.within(Step::Each, |walk| walk.field(items));
            }
            if field.properties.is_none() && field.additional_properties.is_none() {
                return self.within(Step::Values(Box::default()), |walk| walk.field(items));
            }
        }
        if let Some(extra) = field.additional_properties.as_deref() {
            let declared = field.properties.iter().flat_map(|p| p.keys()).map(|k| Box::from(k.as_str())).collect();
            self.within(Step::Values(declared), |walk| walk.field(extra))?;
        }
        for (name, property) in field.properties.iter().flat_map(|p| p.iter()) {
            self.within(Step::Field(name.as_str().into()), |walk| walk.field(property))?;
        }
        Ok(())
    }
}

/// Whether `field` of `entity` is one row: the slot left null when its viewer may not read that row.
pub(super) fn holds_one_row(program: &super::program_snapshot::ProgramSnapshot, entity: &str, field: &str) -> bool {
    let sites = program.row_emit_sites.get(ENTITY_SITES).and_then(|by_entity| by_entity.get(entity));
    sites.into_iter().flatten().any(|site| site.holds == Holds::One && matches!(&*site.path, [Step::Field(name)] if &**name == field))
}

/// Where a row of `entity` holds further rows.
fn entity_sites(next: &super::program_snapshot::ProgramSnapshot, entity: &str) -> Result<Vec<RowSite>, KernelError> {
    let mut walk = SiteWalk::new(next, Some(entity), Aliases::default());
    let Some(definition) = next.entity_definitions.get(entity) else { return Ok(walk.out) };
    for field in definition.fields.iter() {
        let Some(name) = field.name.as_deref() else { continue };
        let sites = walk.out.len();
        walk.by_name = false;
        let walked = walk.within(Step::Field(name.into()), |walk| walk.field(field));
        let walked = walked.and_then(|()| {
            if walk.by_name && walk.out.len() > sites {
                Err("it holds rows and contains itself: its nested rows cannot be judged".to_string())
            } else {
                Ok(())
            }
        });
        walked.map_err(|why| KernelError::Internal(format!("entity `{entity}` field `{name}`: {why}")))?;
    }
    Ok(walk.out)
}

/// A persist's `{ id, deleted: true }` delete notice (a batch operation's carries its `action` and `entityType` too),
/// with the key to the removed row when its read is decided by the row.
fn is_tombstone(value: &Value) -> bool {
    let Some(fields) = value.as_object() else { return false };
    matches!(fields.get("deleted"), Some(Value::Bool(true)))
        && ["id", "deleted", "action", "entityType", "deletedRef"].iter().filter(|key| fields.contains_key(**key)).count()
            == fields.len()
}

/// A tombstone the kernel keyed: judged by its kept row wherever a row is judged.
fn is_keyed_tombstone(value: &Value) -> bool {
    value.get("deletedRef").is_some() && is_tombstone(value)
}

/// The trait and event the delivery `record` (`@event`) came from; `None` for a request a host made.
fn delivered_by(record: &Value) -> Option<(&str, &str)> {
    Some((record.get("source")?.get("trait")?.as_str()?, record.get("event")?.as_str()?))
}

impl RuntimeKernel {
    /// Record every entity's own row positions, once per registration, over all registered entities.
    pub(super) fn register_entity_row_sites(next: &mut super::program_snapshot::ProgramSnapshot) -> Result<(), KernelError> {
        let mut by_entity: HashMap<String, Vec<RowSite>> = HashMap::new();
        for entity in next.entity_definitions.keys() {
            let sites = entity_sites(next, entity)?;
            if !sites.is_empty() {
                by_entity.insert(entity.clone(), sites);
            }
        }
        Arc::make_mut(&mut next.row_emit_sites).insert(ENTITY_SITES.to_string(), by_entity);
        Ok(())
    }

    /// Record where the payloads `trait_def` emits or takes and its linked entity's fields hold rows, once at load.
    pub(super) fn register_row_sites(
        next: &mut super::program_snapshot::ProgramSnapshot,
        trait_def: &TraitDefinition,
        aliases: Aliases<'_>,
    ) -> Result<(), KernelError> {
        let linked = trait_def.linked_entity.as_deref();
        let mut by_event: HashMap<String, Vec<RowSite>> = HashMap::new();
        for contract in trait_def.emits.iter().flat_map(|emits| emits.iter()) {
            let mut walk = SiteWalk::new(next, linked, aliases);
            for field in contract.payload_schema.iter().flatten() {
                let walked = if field.name.is_empty() {
                    walk.payload(field)
                } else {
                    walk.within(Step::Field(field.name.as_str().into()), |walk| walk.payload(field))
                };
                walked.map_err(|why| {
                    KernelError::Internal(format!("trait `{}` emit `{}` field `{}`: {why}", trait_def.name, contract.event, field.name))
                })?;
            }
            if !walk.out.is_empty() {
                by_event.insert(contract.event.clone(), walk.out);
            }
        }
        for event in trait_def.state_machine.events.iter().flat_map(|events| events.iter()) {
            if by_event.contains_key(&event.key) || trait_def.emits.iter().flat_map(|emits| emits.iter()).any(|emit| emit.event == event.key) {
                continue;
            }
            let mut walk = SiteWalk::new(next, linked, aliases);
            for field in event.payload_schema.iter().flat_map(|fields| fields.iter()) {
                if let Err(why) = walk.within(Step::Field(field.name.as_str().into()), |walk| walk.payload(field)) {
                    tracing::error!(target: "almadar::kernel", trait_name = %trait_def.name, event = %event.key, field = %field.name, %why, "the rows this event delivers in the field cannot be found, so its drawings are not judged for them");
                }
            }
            if !walk.out.is_empty() {
                by_event.insert(event.key.clone(), walk.out);
            }
        }
        let in_frame = match linked {
            Some(linked) => entity_sites(next, linked)?,
            None => Vec::new(),
        };
        let emit_table = Arc::make_mut(&mut next.row_emit_sites);
        if by_event.is_empty() {
            emit_table.remove(&trait_def.name);
        } else {
            emit_table.insert(trait_def.name.clone(), by_event);
        }
        let frame_table = Arc::make_mut(&mut next.row_frame_sites);
        if in_frame.is_empty() {
            frame_table.remove(&trait_def.name);
        } else {
            frame_table.insert(trait_def.name.clone(), in_frame);
        }
        Ok(())
    }

    /// THE filter: keep only what `viewer` may read of `value`, rows of `entity`. A list loses its refused rows; a
    /// refused single row becomes `Value::Null`. A row that cannot be judged is the fault.
    pub(crate) fn retain_rows(&self, entity: &str, value: &mut Value, viewer: Judge<'_>, cut: Option<&RowsCut>) -> Result<(), ReadFault> {
        self.strip_value(value, &[], entity, &Holds::One, Reading { viewer, cut }, false)?;
        Ok(())
    }

    /// `rows` without the refused ones, each kept row's own nested rows judged; `None` when nothing changes. A
    /// non-object (a relation's id) is no row.
    fn rows_kept(&self, entity: &str, rows: &[Value], to: Reading<'_>) -> Result<Option<Vec<Value>>, ReadFault> {
        let viewer = to.viewer;
        let objects: Vec<Value> = rows.iter().filter(|row| row.is_object()).cloned().collect();
        if objects.is_empty() {
            return Ok(None);
        }
        let mut judged = objects.clone();
        if objects.iter().any(is_keyed_tombstone) {
            judged.clear();
            for object in &objects {
                match self.row_unreadable(entity, object, viewer)? {
                    None => judged.push(object.clone()),
                    Some(refused) => to.refused(entity, refused),
                }
            }
        } else {
            self.retain_readable_by(entity, &mut judged, viewer)?;
            to.cut_rows(entity, objects.len().saturating_sub(judged.len()));
        }
        let mut changed = judged.len() != objects.len();
        if changed {
            tracing::debug!(target: "almadar:trace:access", entity, held = objects.len(), kept = judged.len(), reason = HopReason::ReadRefused.as_str(), "rows cut");
        }
        if !changed && !self.holds_nested(entity) {
            return Ok(None);
        }
        let mut judged = judged.into_iter().peekable();
        let mut kept = Vec::with_capacity(rows.len());
        for row in rows {
            if !row.is_object() {
                kept.push(row.clone());
            } else if judged.next_if(|next| next == row).is_some() {
                let mut row = row.clone();
                changed |= self.strip_nested(entity, &mut row, to)?;
                kept.push(row);
            }
        }
        Ok(changed.then_some(kept))
    }

    /// Whether some viewer may be refused a row of `entity`, or one it holds.
    pub(super) fn judges(&self, entity: &str) -> bool {
        let program = self.program();
        let everyone = program.entity_policies.get(entity).is_none_or(|policies| {
            policies.read_server.is_none()
                && !policies.waives(PersistOperation::Read)
                && policies.states(PersistOperation::Read)
                && policies.read.as_ref().is_none_or(|policy| matches!(policy.value(), Value::Bool(true)))
        });
        !everyone || self.holds_nested(entity)
    }

    /// Whether some viewer may be refused a row at one of `rows`.
    pub(super) fn any_judged(&self, rows: &Option<Arc<[RowSite]>>) -> bool {
        rows.iter().flat_map(|rows| rows.iter()).any(|site| self.judges(&site.entity))
    }

    /// The rows at `rows` under `payload` cut to those `viewer` may read; answers whether one was refused.
    pub(super) fn cut_rows(&self, rows: &Option<Arc<[RowSite]>>, payload: &mut Value, viewer: Judge<'_>) -> Result<bool, ReadFault> {
        let to = Reading { viewer, cut: None };
        let mut changed = false;
        for site in rows.iter().flat_map(|rows| rows.iter()).filter(|site| self.judges(&site.entity)) {
            changed |= self.strip_value(payload, &site.path, &site.entity, &site.holds, to, false)?;
        }
        Ok(changed)
    }

    /// Where the payload `event` steps `def` with holds rows: what `def` declares of it, and what the emitters it
    /// listens to declare of an event it takes as it was sent.
    pub(super) fn composed_rows(&self, def: &TraitDefinition, event: &str) -> Option<Arc<[RowSite]>> {
        let program = self.program();
        let sites = |trait_name: &str, event: &str| program.row_emit_sites.get(trait_name).and_then(|events| events.get(event)).cloned().unwrap_or_default();
        let mut rows = sites(&def.name, event);
        for listen in def.listens.iter().flatten().filter(|listen| listen.payload_mapping.is_none()) {
            let (heard, source) = crate::listener::heard_address(listen);
            if listen.triggers.as_deref().unwrap_or(&heard) != event {
                continue;
            }
            match source {
                Some(ListenSource::Trait { trait_name, .. } | ListenSource::Orbital { trait_name, .. }) => rows.extend(sites(&trait_name, &heard)),
                Some(ListenSource::Any) | None => rows.extend(program.row_emit_sites.values().filter_map(|events| events.get(&heard[..])).flatten().cloned()),
            }
        }
        (!rows.is_empty()).then(|| rows.into())
    }

    /// Whether `trait_name`'s entity has a field declared to hold rows some viewer may be refused.
    pub(super) fn holds_judged_rows(&self, trait_name: &str) -> bool {
        self.program().row_frame_sites.get(trait_name).is_some_and(|sites| sites.iter().any(|site| self.judges(&site.entity)))
    }

    /// Whether the delivery `record` another step sent brought `trait_name` rows some viewer may be refused in `event`.
    pub(super) fn delivers_judged_rows(&self, trait_name: &str, event: &str, record: &Value) -> bool {
        let Some((emitter, emitted)) = delivered_by(record) else { return false };
        let program = self.program();
        let declared = |trait_name: &str, event: &str| {
            program.row_emit_sites.get(trait_name).and_then(|events| events.get(event)).is_some_and(|sites| sites.iter().any(|site| self.judges(&site.entity)))
        };
        declared(emitter, emitted) || declared(trait_name, event)
    }

    /// `entity` with the rows its declared fields hold cut to those `viewer` may read; `None` when that is all of them.
    pub(super) fn drawn_entity(&self, trait_name: &str, entity: &SharedEntity, viewer: Judge<'_>) -> Result<Option<SharedEntity>, ReadFault> {
        let program = self.program();
        let to = Reading { viewer, cut: None };
        let mut drawn: Option<SharedEntity> = None;
        for site in program.row_frame_sites.get(trait_name).into_iter().flatten().filter(|site| self.judges(&site.entity)) {
            let Some((Step::Field(head), rest)) = site.path.split_first() else { continue };
            let Some(mut value) = drawn.as_ref().unwrap_or(entity).get(head).cloned() else { continue };
            if !self.strip_value(&mut value, rest, &site.entity, &site.holds, to, false)? {
                continue;
            }
            let held = drawn.get_or_insert_with(|| entity.clone());
            if !held.set_field(head.to_string(), value.clone()) {
                let mut whole = held.to_value();
                if let Some(slot) = whole.as_object_mut().and_then(|fields| fields.get_mut(&**head)) {
                    *slot = value;
                }
                *held = SharedEntity::from_value(whole);
            }
        }
        Ok(drawn)
    }

    /// The payload and `@event` record `ctx` was delivered, with the rows `viewer` may not read cut; `None` when it may
    /// read them all. A payload the listener mapped is judged where its own event declares rows: a field it copied out
    /// of a row is the program's own.
    pub(super) fn drawn_payload(&self, trait_name: &str, event: &str, ctx: &BindingContext, viewer: Judge<'_>) -> Result<Option<(Value, Value)>, ReadFault> {
        let program = self.program();
        let to = Reading { viewer, cut: None };
        let cut = |trait_name: &str, event: &str, value: &mut Value| -> Result<bool, ReadFault> {
            let mut changed = false;
            for site in program.row_emit_sites.get(trait_name).and_then(|events| events.get(event)).into_iter().flatten().filter(|site| self.judges(&site.entity)) {
                changed |= self.strip_value(value, &site.path, &site.entity, &site.holds, to, false)?;
            }
            Ok(changed)
        };
        let mut record = Value::clone(&ctx.event);
        let sent = record.get("payload").cloned().unwrap_or(Value::Null);
        let mut shown = sent.clone();
        let refused = match delivered_by(&record) {
            Some((emitter, emitted)) => cut(emitter, emitted, &mut shown)?,
            None => false,
        };
        let mut payload = Value::clone(&ctx.payload);
        if refused {
            if payload == sent {
                payload = shown.clone();
            }
            if let Some(slot) = record.as_object_mut().and_then(|fields| fields.get_mut("payload")) {
                *slot = shown;
            }
        }
        let mapped = cut(trait_name, event, &mut payload)?;
        Ok((refused || mapped).then_some((payload, record)))
    }

    fn holds_nested(&self, entity: &str) -> bool {
        self.program().row_emit_sites.get(ENTITY_SITES).is_some_and(|by_entity| by_entity.contains_key(entity))
    }

    /// The rows a kept row of `entity` holds, at the positions its declared fields give. Ends because each site
    /// descends at least one field of a finite value.
    fn strip_nested(&self, entity: &str, row: &mut Value, to: Reading<'_>) -> Result<bool, ReadFault> {
        let program = self.program();
        let sites = program.row_emit_sites.get(ENTITY_SITES).and_then(|by_entity| by_entity.get(entity));
        let mut changed = false;
        for site in sites.into_iter().flatten() {
            changed |= self.strip_value(row, &site.path, &site.entity, &site.holds, to, true)?;
        }
        Ok(changed)
    }

    /// `items` with `strip` applied to each, copied only when one changes.
    fn strip_items(
        value: &mut Value,
        strip: impl Fn(usize, &mut Value) -> Result<bool, ReadFault>,
    ) -> Result<bool, ReadFault> {
        let Some(items) = value.as_boxed_list() else { return Ok(false) };
        let mut next: Option<Vec<Value>> = None;
        for (at, item) in items.iter().enumerate() {
            let mut item = item.clone();
            let changed = strip(at, &mut item)?;
            if changed && next.is_none() {
                next = Some(items[..at].to_vec());
            }
            if let Some(next) = next.as_mut() {
                next.push(item);
            }
        }
        let Some(next) = next else { return Ok(false) };
        *value = Value::array(next);
        Ok(true)
    }

    /// The rows at `path` under `value`, judged; `value` is written only when something is refused. `drop_field`
    /// removes the field a refused single row was in instead of leaving it null. Answers whether `value` changed.
    fn strip_value(
        &self,
        value: &mut Value,
        path: &[Step],
        entity: &str,
        holds: &Holds,
        to: Reading<'_>,
        drop_field: bool,
    ) -> Result<bool, ReadFault> {
        let Some((head, rest)) = path.split_first() else { return self.strip_held(value, entity, holds, to) };
        match head {
            Step::Each if value.as_boxed_list().is_some() => {
                Self::strip_items(value, |_, item| self.strip_value(item, rest, entity, holds, to, drop_field))
            }
            Step::Each => self.strip_value(value, rest, entity, holds, to, drop_field),
            Step::Field(_) if value.as_boxed_list().is_some() => {
                Self::strip_items(value, |_, item| self.strip_value(item, path, entity, holds, to, drop_field))
            }
            Step::At(at) => Self::strip_items(value, |index, item| {
                if index != *at {
                    return Ok(false);
                }
                self.strip_value(item, rest, entity, holds, to, drop_field)
            }),
            Step::Field(name) => {
                let Some(mut child) = value.get(name).cloned() else { return Ok(false) };
                if !self.strip_value(&mut child, rest, entity, holds, to, drop_field)? {
                    return Ok(false);
                }
                if let Some(fields) = value.as_object_mut() {
                    if drop_field && rest.is_empty() && matches!(child, Value::Null) {
                        fields.shift_remove(&**name);
                    } else if let Some(slot) = fields.get_mut(&**name) {
                        *slot = child;
                    }
                }
                Ok(true)
            }
            Step::Values(except) => {
                let mut changed = false;
                for key in Self::map_keys(value, except) {
                    let Some(mut child) = value.get(&key).cloned() else { continue };
                    if !self.strip_value(&mut child, rest, entity, holds, to, drop_field)? {
                        continue;
                    }
                    if let Some(slot) = value.as_object_mut().and_then(|fields| fields.get_mut(key.as_str())) {
                        *slot = child;
                        changed = true;
                    }
                }
                Ok(changed)
            }
        }
    }

    fn map_keys(value: &Value, except: &[Box<str>]) -> Vec<String> {
        let Some(fields) = value.as_object() else { return Vec::new() };
        fields.keys().filter(|key| !except.iter().any(|e| &**e == key.as_str())).map(|key| key.as_str().to_string()).collect()
    }

    /// The end of a site's path: the container `holds` names, whose rows are judged.
    fn strip_held(&self, value: &mut Value, entity: &str, holds: &Holds, to: Reading<'_>) -> Result<bool, ReadFault> {
        let viewer = to.viewer;
        if let Some(rows) = value.as_boxed_list() {
            let Some(kept) = self.rows_kept(entity, rows, to)? else { return Ok(false) };
            *value = Value::array(kept);
            return Ok(true);
        }
        if let Holds::MapValues(except) = holds {
            let mut changed = false;
            for key in Self::map_keys(value, except) {
                let Some(mut row) = value.get(&key).filter(|row| row.is_object()).cloned() else { continue };
                let refused = self.row_unreadable(entity, &row, viewer)?;
                if refused.is_none() && !self.strip_nested(entity, &mut row, to)? {
                    continue;
                }
                let Some(fields) = value.as_object_mut() else { continue };
                if let Some(refused) = refused {
                    to.refused(entity, refused);
                    tracing::debug!(target: "almadar:trace:access", entity, reason = HopReason::ReadRefused.as_str(), "map row removed");
                    fields.shift_remove(key.as_str());
                } else if let Some(slot) = fields.get_mut(key.as_str()) {
                    *slot = row;
                }
                changed = true;
            }
            return Ok(changed);
        }
        if let Some(mut reference) = crate::row_query::as_row_set_marker(value) {
            let entity = reference.entity_type.clone();
            if !self.retain_ids(&entity, &mut reference, to)? {
                return Ok(false);
            }
            *value = orbital_core_base::row_set::row_set_marker(&reference).map_err(|message| ReadFault { entity, message })?;
            return Ok(true);
        }
        if !value.is_object() {
            return Ok(false);
        }
        if let Some(refused) = self.row_unreadable(entity, value, viewer)? {
            tracing::debug!(target: "almadar:trace:access", entity, reason = HopReason::ReadRefused.as_str(), "single row nulled");
            *value = Value::Null;
            to.refused(entity, refused);
            return Ok(true);
        }
        self.strip_nested(entity, value, to)
    }

    /// Why `viewer` may not read the object `row` of `entity`, if it may not.
    fn row_unreadable(&self, entity: &str, row: &Value, viewer: Judge<'_>) -> Result<Option<Refused>, ReadFault> {
        if is_keyed_tombstone(row) {
            return self.notice_unreadable(entity, row, viewer);
        }
        let mut judged = vec![row.clone()];
        self.retain_readable_by(entity, &mut judged, viewer)?;
        Ok(judged.is_empty().then_some(Refused::Policy))
    }

    /// Why `viewer` could not read the row a delete notice of `entity` stands for, if it could not. A row no longer held,
    /// or a key this kernel did not mint, withholds the notice.
    fn notice_unreadable(&self, entity: &str, notice: &Value, viewer: Judge<'_>) -> Result<Option<Refused>, ReadFault> {
        let scope = self.client_read_gate(entity);
        if matches!(scope, ReadScope::Refused(_)) {
            tracing::debug!(target: "almadar:trace:access", entity, reason = HopReason::ReadGateRefused.as_str(), "delete notice withheld");
            return Ok(Some(Refused::Policy));
        }
        if !crate::kernel::deleted_rows::judged_per_row(&scope) {
            return Ok(None);
        }
        let kept = notice.get("deletedRef").and_then(Value::as_str).and_then(|key| self.deleted_rows.row(key));
        let Some(kept) = kept.filter(|kept| &*kept.entity == entity) else {
            tracing::debug!(target: "almadar:trace:access", entity, reason = HopReason::DeletedRowNotHeld.as_str(),"delete notice withheld");
            return Ok(Some(Refused::RowNotHeld));
        };
        let mut judged = vec![kept.row.clone()];
        self.retain_readable_by(entity, &mut judged, viewer)?;
        if judged.is_empty() {
            tracing::debug!(target: "almadar:trace:access", entity, reason = HopReason::ReadRefused.as_str(), "delete notice withheld");
        }
        Ok(judged.is_empty().then_some(Refused::Policy))
    }

    /// Keep the ids of `reference` whose rows `viewer` may read now. Answers whether any was dropped.
    fn retain_ids(&self, entity: &str, reference: &mut orbital_core_base::row_set::RowSetRef, to: Reading<'_>) -> Result<bool, ReadFault> {
        let viewer = to.viewer;
        let before = reference.ids.len();
        match self.client_read_gate(entity) {
            ReadScope::Unscoped => return Ok(false),
            ReadScope::Refused(_) => {
                let changed = before > 0 || reference.total > 0;
                if changed {
                    tracing::debug!(target: "almadar:trace:access", entity, ids = before, total = reference.total, reason = HopReason::ReadGateRefused.as_str(), "row set cleared");
                }
                to.cut_rows(entity, before);
                reference.ids.clear();
                reference.total = 0;
                return Ok(changed);
            }
            ReadScope::Scoped(_) => {}
        }
        let asked = viewer.step.and_then(|step| step.step_role().ledger.as_deref().and_then(|ledger| self.io.view_for(ledger)));
        let io = asked.as_ref().unwrap_or(&self.io);
        let mut ids = Vec::with_capacity(before);
        let mut rows = Vec::with_capacity(before);
        for id in &reference.ids {
            if let Some(row) = io.find(entity, id).map_err(|message| ReadFault::unjudged(entity, crate::entity_access::Unjudged::Rows, &message))? {
                ids.push(id.clone());
                rows.push((*row).clone());
            }
        }
        let mut judged = rows.clone();
        self.retain_readable_by(entity, &mut judged, viewer)?;
        to.cut_rows(entity, rows.len().saturating_sub(judged.len()));
        let mut judged = judged.into_iter().peekable();
        let kept: Vec<String> = ids.into_iter().zip(rows).filter(|(_, row)| judged.next_if(|kept| kept == row).is_some()).map(|(id, _)| id).collect();
        if kept.len() == before {
            return Ok(false);
        }
        tracing::debug!(target: "almadar:trace:access", entity, ids = before, kept = kept.len(), reason = HopReason::ReadRefusedOrMissing.as_str(),"row set ids cut");
        reference.total = reference.total.saturating_sub(before - kept.len());
        reference.ids = kept;
        Ok(true)
    }

    /// One persisted row or delete notice. Answers whether it was refused.
    fn row_refused(&self, entity: &str, row: &Value, to: Reading<'_>) -> Result<bool, ReadFault> {
        let refused = if is_tombstone(row) {
            self.notice_unreadable(entity, row, to.viewer)?
        } else {
            match row.is_object() {
                true => self.row_unreadable(entity, row, to.viewer)?,
                false => None,
            }
        };
        if let Some(refused) = refused {
            to.refused(entity, refused);
        }
        Ok(refused.is_some())
    }

    /// A `{ data, before }` envelope: each is one row, a refused one is removed.
    fn strip_before_envelope(&self, entity: &str, envelope: &mut Value, to: Reading<'_>) -> Result<(), ReadFault> {
        for key in ["data", "before"] {
            let Some(row) = envelope.get(key) else { continue };
            if self.row_refused(entity, row, to)? {
                tracing::debug!(target: "almadar:trace:access", entity, field = key, reason = HopReason::ReadRefused.as_str(), "persist envelope row removed");
                if let Some(fields) = envelope.as_object_mut() {
                    fields.shift_remove(key);
                }
                continue;
            }
            let mut row = row.clone();
            if self.strip_nested(entity, &mut row, to)? {
                if let Some(slot) = envelope.as_object_mut().and_then(|fields| fields.get_mut(key)) {
                    *slot = row;
                }
            }
        }
        Ok(())
    }

    /// A batch summary loses each refused operation; its counts stay.
    fn strip_batch(&self, summary: &mut Value, to: Reading<'_>) -> Result<(), ReadFault> {
        let Some(operations) = summary.get("operations").and_then(Value::as_boxed_list) else { return Ok(()) };
        let mut kept = Vec::with_capacity(operations.len());
        let mut changed = false;
        for operation in operations {
            let Some(entity) = operation.get("entityType").and_then(Value::as_str) else {
                return Err(ReadFault { entity: String::new(), message: "a batch operation names no entityType".to_string() });
            };
            if !self.row_refused(entity, operation, to)? {
                let mut operation = operation.clone();
                changed |= self.strip_nested(entity, &mut operation, to)?;
                kept.push(operation);
            } else {
                tracing::debug!(target: "almadar:trace:access", entity, reason = HopReason::ReadRefused.as_str(), "batch operation removed");
            }
        }
        if changed || kept.len() < operations.len() {
            if let Some(fields) = summary.as_object_mut() {
                if let Some(slot) = fields.get_mut("operations") {
                    *slot = Value::array(kept);
                }
            }
        }
        Ok(())
    }

    /// Strip an emit of `event` for `viewer`: by the source's [`RowTag`], else by the sites its trait's contract declares.
    pub(crate) fn strip_payload(
        &self,
        source: Option<&BusEventSource>,
        event: &str,
        payload: &mut Option<Value>,
        viewer: Judge<'_>,
    ) -> Result<(), ReadFault> {
        self.strip_payload_counting(source, event, payload, viewer, None)
    }

    /// [`Self::strip_payload`], adding the rows it removes to `cut`.
    pub(crate) fn strip_payload_counting(
        &self,
        source: Option<&BusEventSource>,
        event: &str,
        payload: &mut Option<Value>,
        viewer: Judge<'_>,
        cut: Option<&RowsCut>,
    ) -> Result<(), ReadFault> {
        let to = Reading { viewer, cut };
        let Some(value) = payload.as_mut() else { return Ok(()) };
        let Some(source) = source else { return Ok(()) };
        match &source.rows {
            Some(RowTag::Entity(entity)) if source.persist_before == Some(true) => self.strip_before_envelope(entity, value, to)?,
            Some(RowTag::Entity(entity)) => {
                if self.row_refused(entity, value, to)? {
                    tracing::debug!(target: "almadar:trace:access", entity = %entity, event, reason = HopReason::ReadRefused.as_str(), "emit payload removed");
                    *payload = None;
                } else {
                    self.strip_nested(entity, value, to)?;
                }
            }
            Some(RowTag::Batch) => self.strip_batch(value, to)?,
            None => {
                let program = self.program();
                let sites = source.r#trait.as_deref().and_then(|t| program.row_emit_sites.get(t)).and_then(|events| events.get(event));
                for site in sites.into_iter().flatten() {
                    self.strip_value(value, &site.path, &site.entity, &site.holds, to, true)?;
                }
            }
        }
        Ok(())
    }

    /// Strip every row `response` carries to a client viewing as `viewer`.
    pub(crate) fn strip_response(&self, response: &mut EventResponse, viewer: Judge<'_>) -> Result<(), ReadFault> {
        self.strip_response_counting(response, viewer, None)
    }

    /// [`Self::strip_response`], adding the rows it removes to `cut`.
    pub(crate) fn strip_response_counting(&self, response: &mut EventResponse, viewer: Judge<'_>, cut: Option<&RowsCut>) -> Result<(), ReadFault> {
        let to = Reading { viewer, cut };
        if !viewer.program {
            let before = response.rejections.as_ref().map_or(0, Vec::len);
            response.drop_downstream_refusals();
            let kept = response.rejections.as_ref().map_or(0, Vec::len);
            if kept < before {
                tracing::debug!(target: "almadar:trace:access", dropped = before - kept, reason = HopReason::ViewerIsNotProgram.as_str(),"downstream refusals dropped");
            }
        }
        for (entity, rows) in response.data.iter_mut().flatten() {
            if let Some(kept) = self.rows_kept(entity, rows, to)? {
                *rows = kept;
            }
        }
        for (entity, reference) in response.data_refs.iter_mut().flatten() {
            self.retain_ids(entity, reference, to)?;
        }
        for result in response.effect_results.iter_mut().flatten() {
            if !result.success || !matches!(result.effect, ServerEffectKind::Persist | ServerEffectKind::Fetch) {
                continue;
            }
            let Some(data) = result.data.as_mut() else { continue };
            if result.action.as_deref() == Some("batch") {
                self.strip_batch(data, to)?;
                continue;
            }
            let Some(entity) = result.entity_type.as_deref() else { continue };
            if result.effect == ServerEffectKind::Fetch {
                self.retain_rows(entity, data, viewer, cut)?;
            } else if result.persist_before {
                self.strip_before_envelope(entity, data, to)?;
            } else if self.row_refused(entity, data, to)? {
                tracing::debug!(target: "almadar:trace:access", entity, reason = HopReason::ReadRefused.as_str(), "effect result row removed");
                result.data = None;
            } else {
                self.strip_nested(entity, data, to)?;
            }
        }
        for emitted in &mut response.emitted_events {
            self.emitter_resolves(emitted.source.as_ref(), &emitted.event)?;
            self.strip_payload_counting(emitted.source.as_ref(), &emitted.event, &mut emitted.payload, viewer, cut)?;
        }
        if let Some(delta) = response.frames.as_mut() {
            use crate::effects::frame_delta::FrameOp;
            let program = self.program();
            let strip = |frame: &str, fields: &mut ValueMap| -> Result<(), ReadFault> {
                let owner = crate::effects::frame_delta::frame_trait(frame);
                let sites = match owner.strip_prefix(super::frames::SHARED_FRAME_PREFIX) {
                    Some(entity) => program.row_emit_sites.get(ENTITY_SITES).and_then(|by_entity| by_entity.get(entity)),
                    None => program.row_frame_sites.get(owner),
                };
                for site in sites.into_iter().flatten() {
                    let Some((Step::Field(head), rest)) = site.path.split_first() else { continue };
                    let Some(mut value) = fields.get(&**head).cloned() else { continue };
                    if self.strip_value(&mut value, rest, &site.entity, &site.holds, to, true)? {
                        if let Some(slot) = fields.get_mut(&**head) {
                            *slot = value;
                        }
                    }
                }
                Ok(())
            };
            for op in &mut delta.ops {
                match op {
                    FrameOp::Put { frame, fields } => strip(frame, fields)?,
                    FrameOp::Set { frames } => {
                        for (frame, fields) in frames {
                            strip(frame, fields)?;
                        }
                    }
                    FrameOp::Del { .. } | FrameOp::Clear | FrameOp::State { .. } => {}
                }
            }
        }
        Ok(())
    }

    /// The fault of an item pushed or answered to a client whose source names no registered trait: its rows cannot be
    /// found, so no viewer's read of it can be judged.
    pub(crate) fn emitter_resolves(&self, source: Option<&BusEventSource>, event: &str) -> Result<(), ReadFault> {
        let named = source.and_then(|source| source.r#trait.as_deref());
        if named.is_some_and(|name| self.program().trait_definitions.contains_key(name)) {
            return Ok(());
        }
        let named = named.unwrap_or("none named");
        Err(ReadFault {
            entity: String::new(),
            message: format!("item {event}: its emitting trait ({named}) does not resolve, so no viewer's read can be judged"),
        })
    }

    /// [`Self::request_stream_items_in`] judged where it is; a host's entries leave by [`crate::kernel::Turn::answer_then`].
    #[cfg(test)]
    pub(crate) fn request_stream_items(&self, outcomes: &[(String, ProcessEventResult)], response: &EventResponse, client: Option<&str>, wire: bool) -> Vec<StreamItem> {
        self.request_stream_items_in(outcomes, response, client, wire, None)
    }

    /// The stream items of a request, in execution order: each effect the answer is folded from, holding only the rows
    /// the run's viewer may read, through the answer's own browser view ([`Self::client_view_for`]) when `wire`.
    /// `response` is the run's unprojected answer; an item that cannot be judged is the fault. Its membership reads are
    /// asked by `step` when it has one.
    pub(crate) fn request_stream_items_in(&self, outcomes: &[(String, ProcessEventResult)], response: &EventResponse, client: Option<&str>, wire: bool, step: Option<&BindingContext>) -> Vec<StreamItem> {
        self.stream_items_through(outcomes, &response.ran_as, |one| {
            if wire {
                return self.client_view_in(one, client, step);
            }
            self.judged_answer(one, client, step)
        })
    }

    fn stream_items_through(
        &self,
        outcomes: &[(String, ProcessEventResult)],
        ran_as: &RunViewer,
        door: impl Fn(EventResponse) -> Result<EventResponse, KernelError>,
    ) -> Vec<StreamItem> {
        let mut items = Vec::new();
        for (trait_name, result) in outcomes {
            for index in 0..result.effect_results.len() {
                let Some(entry) = response_entry(trait_name, result, index) else {
                    tracing::debug!(target: "almadar:trace:delivery", trait_name = %trait_name, index, reason = HopReason::EffectHasNoResponseEntry.as_str(),"stream item skipped");
                    continue;
                };
                let mut one = EventResponse { ran_as: ran_as.clone(), ..entry.alone() };
                self.stamp_emitted_sources(&mut one);
                match door(one) {
                    Ok(view) => {
                        let before = items.len();
                        items.extend(StreamItem::of_view(view));
                        if items.len() == before {
                            tracing::trace!(target: "almadar:trace:delivery", trait_name = %trait_name, index, reason = HopReason::ViewHoldsNothingForViewer.as_str(),"stream item skipped");
                        }
                    }
                    Err(error) => items.push(StreamItem::error(error.to_string())),
                }
            }
        }
        items
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity_access::Policy;
    use crate::entity_source::InMemoryEntityCache;
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_base::json_value::from_json_value;
    use serde_json::json;

    fn value(json: serde_json::Value) -> Value {
        from_json_value(&json).unwrap()
    }

    fn ruled(rule: serde_json::Value) -> EntityAccessPolicies {
        EntityAccessPolicies { read: Some(Policy::new(value(rule))), ..Default::default() }
    }

    fn kernel() -> Arc<RuntimeKernel> {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, crate::support::config());
        kernel
            .build_program(|next, _| {
                let policies = Arc::make_mut(&mut next.entity_policies);
                policies.insert("Secret".into(), ruled(json!(["=", "@entity.owner", "@user.id"])));
                policies.insert("Open".into(), ruled(json!(true)));
                policies.insert("Broken".into(), ruled(json!(["+", 1, 1])));
                policies.insert("Sealed".into(), EntityAccessPolicies { read_server: Some("internal".into()), ..Default::default() });
                policies.insert("Unstated".into(), EntityAccessPolicies { persistent: true, ..Default::default() });
                let board = from_json_value(&json!({ "name": "Board", "fields": [
                    { "name": "secrets", "type": "relation", "relation": { "entity": "Secret" } }
                ] }))
                .unwrap();
                Arc::make_mut(&mut next.entity_definitions).insert("Board".into(), Arc::new(board));
                Ok(true)
            })
            .unwrap();
        for (name, linked) in [("Boarding", "Board"), ("Closed", "Sealed"), ("Beating", "Secret")] {
            let trait_def = from_json_value(&json!({
                "name": name,
                "linkedEntity": linked,
                "emits": [{ "event": "SENT", "payloadSchema": [{ "name": "rows", "type": "[object]", "entity": "Secret" }, { "name": "one", "type": "object", "entity": "Secret" }] }],
                "stateMachine": { "states": [], "events": [], "transitions": [] }
            }))
            .unwrap();
            kernel.register_trait(Arc::new(trait_def)).unwrap();
        }
        kernel
    }

    fn ana() -> Value {
        value(json!({ "id": "ana" }))
    }

    fn viewing(user: &Value) -> Judge<'_> {
        Judge { user, program: false, step: None }
    }

    fn two_rows() -> serde_json::Value {
        json!([{ "id": "1", "owner": "ana" }, { "id": "2", "owner": "bo" }])
    }

    fn filtered(entity: &str, json: serde_json::Value) -> Value {
        let mut held = value(json);
        kernel().retain_rows(entity, &mut held, viewing(&ana()), None).unwrap();
        held
    }

    #[test]
    fn a_list_loses_its_refused_rows() {
        assert_eq!(filtered("Secret", two_rows()), value(json!([{ "id": "1", "owner": "ana" }])));
    }

    #[test]
    fn control_readable_rows_and_non_rows_are_untouched() {
        assert_eq!(filtered("Open", two_rows()), value(two_rows()));
        assert_eq!(filtered("Secret", json!(["1", "2"])), value(json!(["1", "2"])));
        assert_eq!(filtered("NoSuchEntity", two_rows()), value(two_rows()));
    }

    #[test]
    fn a_refused_single_row_is_no_row() {
        assert_eq!(filtered("Secret", json!({ "id": "2", "owner": "bo" })), Value::Null);
    }

    #[test]
    fn read_server_and_an_unstated_read_withhold_every_row() {
        for entity in ["Sealed", "Unstated"] {
            assert_eq!(filtered(entity, two_rows()), value(json!([])), "{entity}");
        }
    }

    /// The fetched rows of a registered persistent `Note` as an anonymous client receives them.
    fn fetched_view(read: Option<bool>) -> Vec<Value> {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, crate::support::config());
        let mut entity = json!({ "name": "Note", "persistence": "persistent", "fields": [{ "name": "id", "type": "string" }] });
        if let Some(read) = read {
            entity["read_policy"] = json!(read);
        }
        let schema = from_json_value(&json!({
            "name": "Unruled", "typeContractVersion": 1,
            "orbitals": [{ "name": "Desk", "entity": entity, "traits": [], "pages": [] }]
        }))
        .unwrap();
        kernel.register_schema(schema).unwrap();
        let rows = vec![value(json!({ "id": "1" }))];
        let response = EventResponse { data: Some([("Note".to_string(), rows)].into_iter().collect()), ..Default::default() };
        let view = kernel.client_view_for(response, None).unwrap();
        view.data.and_then(|mut data| data.remove("Note")).unwrap()
    }

    #[test]
    fn a_registered_persistent_entity_stating_no_read_sends_a_client_no_fetched_row() {
        assert!(fetched_view(None).is_empty());
        assert_eq!(fetched_view(Some(true)).len(), 1, "control: a stated read");
    }

    #[test]
    fn a_row_that_cannot_be_judged_is_the_fault() {
        let mut held = value(two_rows());
        assert!(kernel().retain_rows("Broken", &mut held, viewing(&ana()), None).is_err());
    }

    fn stripped(source: BusEventSource, json: serde_json::Value) -> Option<Value> {
        let mut payload = Some(value(json));
        kernel().strip_payload(Some(&source), "SENT", &mut payload, viewing(&ana())).unwrap();
        payload
    }

    fn tagged(rows: RowTag, before: bool) -> BusEventSource {
        BusEventSource { rows: Some(rows), persist_before: before.then_some(true), ..BusEventSource::from_trait("Other") }
    }

    #[test]
    fn a_tagged_refused_row_and_before_row_are_removed() {
        let secret = || RowTag::Entity("Secret".into());
        assert_eq!(stripped(tagged(secret(), false), json!({ "id": "2", "owner": "bo" })), None);
        let envelope = json!({ "data": { "id": "1", "owner": "ana" }, "before": { "id": "1", "owner": "bo" } });
        assert_eq!(stripped(tagged(secret(), true), envelope), Some(value(json!({ "data": { "id": "1", "owner": "ana" } }))));
    }

    #[test]
    fn control_a_tagged_readable_row_and_an_open_entitys_tombstone_stay() {
        let row = json!({ "id": "1", "owner": "ana" });
        assert_eq!(stripped(tagged(RowTag::Entity("Secret".into()), false), row.clone()), Some(value(row)));
        let gone = json!({ "id": "2", "deleted": true });
        assert_eq!(stripped(tagged(RowTag::Entity("Open".into()), false), gone.clone()), Some(value(gone)));
    }

    /// The notice of a deleted `Secret` row of `owner`, judged for `ana` after crossing JSON; `evicted` rows are
    /// deleted after it.
    fn notice_for_ana(owner: &str, evicted: usize) -> Option<Value> {
        let kernel = kernel();
        let key = kernel.deleted_rows.keep("Secret", value(json!({ "id": "9", "owner": owner }))).unwrap();
        for _ in 0..evicted {
            kernel.deleted_rows.keep("Secret", value(json!({ "id": "x", "owner": "bo" }))).unwrap();
        }
        let notice = value(json!({ "id": "9", "deleted": true, "deletedRef": &*key }));
        let wire = serde_json::to_string(&notice).unwrap();
        let mut payload = Some(orbital_core_base::json_value::parse_deep_json(&wire, "item").unwrap());
        kernel.strip_payload(Some(&tagged(RowTag::Entity("Secret".into()), false)), "SENT", &mut payload, viewing(&ana())).unwrap();
        payload
    }

    /// EXEC-FETCH-9.
    #[test]
    fn a_delete_notice_is_judged_by_the_row_as_it_was() {
        assert_eq!(notice_for_ana("bo", 0), None);
        assert!(notice_for_ana("ana", 0).is_some(), "control: the owner");
    }

    #[test]
    fn an_evicted_or_unknown_key_withholds_the_notice() {
        let capacity = crate::kernel::deleted_rows::DELETED_ROWS_CAPACITY;
        assert!(notice_for_ana("ana", capacity - 1).is_some(), "control: still held");
        assert_eq!(notice_for_ana("ana", capacity), None);
        let other = kernel().deleted_rows.keep("Secret", value(json!({ "id": "9", "owner": "ana" }))).unwrap();
        for key in [json!({ "id": "9", "deleted": true, "deletedRef": &*other }), json!({ "id": "9", "deleted": true })] {
            assert_eq!(stripped(tagged(RowTag::Entity("Secret".into()), false), key), None);
        }
    }

    #[test]
    fn a_batch_keeps_only_the_delete_notices_of_readable_rows() {
        let kernel = kernel();
        let entry = |id: &str, owner: &str| {
            let key = kernel.deleted_rows.keep("Secret", value(json!({ "id": id, "owner": owner }))).unwrap();
            json!({ "action": "delete", "entityType": "Secret", "id": id, "deleted": true, "deletedRef": &*key })
        };
        let (mine, theirs) = (entry("1", "ana"), entry("2", "bo"));
        let mut payload = Some(value(json!({ "operations": [mine.clone(), theirs] })));
        kernel.strip_payload(Some(&tagged(RowTag::Batch, false)), "SENT", &mut payload, viewing(&ana())).unwrap();
        assert_eq!(payload, Some(value(json!({ "operations": [mine] }))));
    }

    /// `Vault`'s rule is a negation: a row holding no `sealed` flag reads as unsealed, so an envelope judged as
    /// one row would be kept whole.
    fn stripped_before_result(before_sealed: bool) -> Option<Value> {
        stripped_before_response(before_sealed, false)
    }

    /// `crossed`: the response went to a host as JSON and came back before it is stripped.
    fn stripped_before_response(before_sealed: bool, crossed: bool) -> Option<Value> {
        let kernel = kernel();
        kernel
            .build_program(|next, _| {
                Arc::make_mut(&mut next.entity_policies).insert("Vault".into(), ruled(json!(["not", "@entity.sealed"])));
                Ok(true)
            })
            .unwrap();
        let result = crate::effects::response::ServerEffectResult {
            effect: ServerEffectKind::Persist,
            action: Some("update".into()),
            entity_type: Some("Vault".into()),
            name: None,
            data: Some(value(json!({ "data": { "id": "1", "sealed": false }, "before": { "id": "1", "sealed": before_sealed } }))),
            success: true,
            denied: None,
            error: None,
            code: None,
            target: None,
            routed: None,
            persist_before: true,
        };
        let mut response = EventResponse { effect_results: Some(vec![result]), ..Default::default() };
        if crossed {
            let wire = serde_json::to_string(&response).unwrap();
            response = orbital_core_base::json_value::parse_deep_json(&wire, "response_json").unwrap();
        }
        kernel.strip_response(&mut response, viewing(&ana())).unwrap();
        response.effect_results.and_then(|mut results| results.pop()).and_then(|result| result.data)
    }

    #[test]
    fn a_response_that_crossed_json_still_loses_its_refused_before_row() {
        assert_eq!(stripped_before_response(true, true), Some(value(json!({ "data": { "id": "1", "sealed": false } }))));
    }

    #[test]
    fn control_a_response_that_crossed_json_keeps_its_readable_before_row() {
        let both = json!({ "data": { "id": "1", "sealed": false }, "before": { "id": "1", "sealed": false } });
        assert_eq!(stripped_before_response(false, true), Some(value(both)));
    }

    #[test]
    fn a_refused_before_row_is_removed_from_a_persist_result() {
        assert_eq!(stripped_before_result(true), Some(value(json!({ "data": { "id": "1", "sealed": false } }))));
    }

    #[test]
    fn control_a_readable_before_row_is_kept_in_a_persist_result() {
        let both = json!({ "data": { "id": "1", "sealed": false }, "before": { "id": "1", "sealed": false } });
        assert_eq!(stripped_before_result(false), Some(value(both)));
    }

    #[test]
    fn a_batch_loses_only_its_refused_operations() {
        let summary = json!({ "completedCount": 2, "operations": [
            { "action": "create", "entityType": "Secret", "id": "1", "owner": "ana" },
            { "action": "create", "entityType": "Secret", "id": "2", "owner": "bo" }
        ] });
        let kept = json!({ "completedCount": 2, "operations": [{ "action": "create", "entityType": "Secret", "id": "1", "owner": "ana" }] });
        assert_eq!(stripped(tagged(RowTag::Batch, false), summary), Some(value(kept)));
    }

    #[test]
    fn an_untagged_emit_is_stripped_at_the_sites_its_contract_declares() {
        let payload = json!({ "rows": two_rows(), "one": { "id": "2", "owner": "bo" }, "note": { "owner": "bo" } });
        let kept = json!({ "rows": [{ "id": "1", "owner": "ana" }], "note": { "owner": "bo" } });
        assert_eq!(stripped(BusEventSource::from_trait("Boarding"), payload.clone()), Some(value(kept)));
        assert_eq!(stripped(BusEventSource::from_trait("Undeclared"), payload.clone()), Some(value(payload)), "control: no site, untouched");
    }

    #[test]
    fn a_frame_field_of_rows_loses_the_refused_ones() {
        use crate::effects::frame_delta::{FrameDelta, FrameOp};
        let fields = || ValueMap::from_iter([("secrets".into(), value(two_rows())), ("other".into(), value(two_rows()))]);
        let ops = vec![FrameOp::Put { frame: "Boarding".into(), fields: fields() }];
        let mut response = EventResponse { frames: Some(FrameDelta { ops, ..Default::default() }), ..Default::default() };
        kernel().strip_response(&mut response, viewing(&ana())).unwrap();
        let Some(FrameOp::Put { fields, .. }) = response.frames.as_ref().and_then(|d| d.ops.first()) else { panic!("the op stays") };
        assert_eq!(fields.get("secrets"), Some(&value(json!([{ "id": "1", "owner": "ana" }]))));
        assert_eq!(fields.get("other"), Some(&value(two_rows())), "control: a field that is no site");
    }

    fn typed_kernel(payload: serde_json::Value, aliases: serde_json::Value) -> Result<Arc<RuntimeKernel>, KernelError> {
        let kernel = kernel();
        let aliases: TypeAliases = from_json_value(&aliases).unwrap();
        let trait_def: TraitDefinition = from_json_value(&json!({
            "name": "Typed",
            "emits": [{ "event": "SENT", "payloadSchema": payload }],
            "stateMachine": { "states": [], "events": [], "transitions": [] }
        }))
        .unwrap();
        kernel.build_program(|next, _| {
            let policies = Arc::make_mut(&mut next.entity_policies);
            policies.insert("Vault".into(), ruled(json!(["not", "@entity.sealed"])));
            policies.insert("Person".into(), ruled(json!(["=", "@entity.id", "@user.id"])));
            for open in ["Org", "Team", "Node"] {
                policies.insert(open.into(), ruled(json!(true)));
            }
            for definition in [
                json!({ "name": "Person", "identity": true, "fields": [] }),
                json!({ "name": "Org", "fields": [{ "name": "team", "type": "relation", "relation": { "entity": "Team" } }] }),
                json!({ "name": "Team", "fields": [{ "name": "members", "type": "object", "items": { "type": "relation", "relation": { "entity": "Secret" } } }] }),
                json!({ "name": "Node", "fields": [
                    { "name": "next", "type": "relation", "relation": { "entity": "Node" } },
                    { "name": "secret", "type": "relation", "relation": { "entity": "Secret" } }
                ] }),
            ] {
                let definition: EntityDefinition = from_json_value(&definition).unwrap();
                Arc::make_mut(&mut next.entity_definitions).insert(definition.name.clone(), Arc::new(definition));
            }
            RuntimeKernel::register_entity_row_sites(next)?;
            RuntimeKernel::register_row_sites(next, &trait_def, Aliases { orbital: Some(&aliases), ..Default::default() })?;
            Ok(true)
        })?;
        Ok(kernel)
    }

    fn typed(payload: serde_json::Value, aliases: serde_json::Value, sent: serde_json::Value) -> Value {
        let mut held = Some(value(sent));
        let kernel = typed_kernel(payload, aliases).unwrap();
        kernel.strip_payload(Some(&BusEventSource::from_trait("Typed")), "SENT", &mut held, viewing(&ana())).unwrap();
        held.unwrap()
    }

    fn mine() -> serde_json::Value {
        json!({ "id": "1", "owner": "ana" })
    }

    fn theirs() -> serde_json::Value {
        json!({ "id": "2", "owner": "bo" })
    }

    #[test]
    fn a_map_loses_each_refused_value_and_keeps_the_readable_ones() {
        let payload = |entity: &str| json!([{ "name": "m", "type": format!("Map<string,{entity}>"), "items": { "name": "", "type": entity } }]);
        let negated = json!({ "m": { "a": { "sealed": false }, "b": { "sealed": true } } });
        assert_eq!(typed(payload("Vault"), json!({}), negated), value(json!({ "m": { "a": { "sealed": false } } })));
        let owned = json!({ "m": { "a": mine(), "b": theirs() } });
        assert_eq!(typed(payload("Secret"), json!({}), owned.clone()), value(json!({ "m": { "a": mine() } })));
        assert_eq!(typed(payload("Open"), json!({}), owned.clone()), value(owned), "control");
    }

    #[test]
    fn an_open_objects_values_are_rows_and_its_declared_members_are_not() {
        let payload = |entity: &str| {
            json!([{ "name": "o", "type": "object", "properties": [{ "name": "title", "type": "object" }], "additionalProperties": { "name": "", "type": entity } }])
        };
        let sent = json!({ "o": { "title": theirs(), "a": mine(), "b": theirs() } });
        assert_eq!(typed(payload("Secret"), json!({}), sent.clone()), value(json!({ "o": { "title": theirs(), "a": mine() } })));
        assert_eq!(typed(payload("Open"), json!({}), sent.clone()), value(sent), "control");
    }

    #[test]
    fn a_map_of_user_rows_is_judged_by_the_identity_entity() {
        let payload = json!([{ "name": "u", "type": "Map<string,@user>", "items": { "name": "", "type": "@user" } }]);
        let sent = json!({ "u": { "a": { "id": "ana" }, "b": { "id": "bo" }, "c": "bo" } });
        assert_eq!(typed(payload, json!({}), sent), value(json!({ "u": { "a": { "id": "ana" }, "c": "bo" } })));
    }

    #[test]
    fn a_rows_nested_rows_are_judged_two_levels_down() {
        let payload = json!([{ "name": "org", "type": "object", "entity": "Org" }]);
        let sent = |members| json!({ "org": { "id": "o", "team": { "id": "t", "members": members } } });
        let held = typed(payload.clone(), json!({}), sent(json!({ "a": mine(), "b": theirs() })));
        assert_eq!(held, value(sent(json!({ "a": mine() }))));
        assert_eq!(typed(payload, json!({}), sent(json!({ "a": mine() }))), value(sent(json!({ "a": mine() }))), "control");
    }

    #[test]
    fn a_struct_alias_member_that_is_an_entity_is_judged() {
        let payload = json!([{ "name": "env", "type": "Env" }]);
        let aliases = json!({ "Env": [{ "name": "note", "type": "Secret" }] });
        assert_eq!(typed(payload.clone(), aliases.clone(), json!({ "env": { "note": theirs() } })), value(json!({ "env": {} })));
        let readable = json!({ "env": { "note": mine() } });
        assert_eq!(typed(payload, aliases, readable.clone()), value(readable), "control");
    }

    #[test]
    fn a_self_referencing_entity_is_judged_at_every_depth() {
        let payload = json!([{ "name": "node", "type": "object", "entity": "Node" }]);
        let sent = |secret| json!({ "node": { "next": { "next": { "secret": secret } } } });
        assert_eq!(typed(payload.clone(), json!({}), sent(theirs())), value(json!({ "node": { "next": { "next": {} } } })));
        assert_eq!(typed(payload, json!({}), sent(mine())), value(sent(mine())), "control");
    }

    #[test]
    fn a_self_referencing_alias_holding_rows_or_an_unknown_type_is_refused_at_load() {
        let payload = json!([{ "name": "tree", "type": "Tree" }]);
        let tree = |note: &str| json!({ "Tree": [{ "name": "note", "type": note }, { "name": "kids", "type": "[Tree]" }] });
        assert!(typed_kernel(payload.clone(), tree("Secret")).is_err());
        assert!(typed_kernel(payload.clone(), tree("string")).is_ok(), "control: a cycle holding no row");
        assert!(typed_kernel(payload, json!({})).is_err(), "`Tree` names nothing");
    }

    #[test]
    fn an_item_of_an_unresolved_trait_is_the_fault() {
        assert!(kernel().emitter_resolves(Some(&BusEventSource::from_trait("Ghost")), "SAID").is_err());
        assert!(kernel().emitter_resolves(None, "SAID").is_err());
        assert!(kernel().emitter_resolves(Some(&BusEventSource::from_trait("Closed")), "SAID").is_ok(), "control");
    }

    /// An atom alone: `TimeEntry` is only expected, and `before` is typed with `named`.
    fn atom_alone(named: &str) -> Result<Arc<RuntimeKernel>, KernelError> {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, crate::support::config());
        let schema = from_json_value(&json!({
            "name": "Alone", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Logs",
                "entity": { "name": "Log", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "expects": [{ "kind": "entity", "name": "TimeEntry" }],
                "traits": [{
                    "name": "Logger", "linkedEntity": "Log",
                    "emits": [{ "event": "SENT", "payloadSchema": [
                        { "name": "data", "type": "[TimeEntry]", "entity": "TimeEntry" },
                        { "name": "before", "type": format!("{named}?") }
                    ] }],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [], "transitions": [] }
                }],
                "pages": []
            }]
        }))
        .unwrap();
        kernel.register_schema(schema)?;
        Ok(kernel)
    }

    #[test]
    fn an_emit_field_typed_with_an_expected_entity_registers() {
        let kernel = atom_alone("TimeEntry").unwrap();
        let program = kernel.program();
        let sites = &program.row_emit_sites["Logger"]["SENT"];
        assert_eq!(sites.len(), 2);
        assert!(sites.iter().all(|site| &*site.entity == "TimeEntry"));
    }

    #[test]
    fn a_program_whose_alias_shares_an_entitys_name_registers_after_an_orbital_rename() {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, crate::support::config());
        let mut schema: orbital_core_base::schema::OrbitalSchema = from_json_value(&json!({
            "name": "Renamed", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Logs",
                "entity": { "name": "PrefixThing", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "types": { "pkg::Thing": [{ "name": "note", "type": "string" }] },
                "traits": [{
                    "name": "Logger", "linkedEntity": "PrefixThing",
                    "emits": [{ "event": "SENT", "payloadSchema": [
                        { "name": "data", "type": "[Thing]", "entity": "Thing" },
                        { "name": "row", "type": "pkg::Thing" }
                    ] }],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [], "transitions": [] }
                }],
                "pages": []
            }]
        }))
        .unwrap();
        let subs = [("Thing".to_string(), "PrefixThing".to_string())].into_iter().collect();
        for reference in &mut schema.orbitals[0].traits {
            let orbital_core_base::schema::TraitReference::Inline(body) = reference else { panic!("inline trait") };
            orbital_core_base::schema::instantiate::rename_entities_in_trait(Arc::make_mut(body), &subs, &Default::default());
        }
        kernel.register_schema(schema).unwrap();
        let program = kernel.program();
        assert!(program.row_emit_sites["Logger"]["SENT"].iter().all(|site| &*site.entity == "PrefixThing"));
    }

    #[test]
    fn control_an_emit_field_typed_with_an_unknown_name_is_refused() {
        let refused = atom_alone("Nothing").err().map(|error| error.to_string()).unwrap_or_default();
        assert!(refused.contains("`Nothing` is no entity, type alias or built-in type"), "{refused}");
    }

    #[test]
    fn an_expected_entity_row_in_a_typed_emit_field_is_judged_like_its_list_field() {
        let kernel = atom_alone("TimeEntry").unwrap();
        let sent = json!({ "data": [{ "id": "1" }], "before": { "id": "1" } });
        let mut payload = Some(value(sent.clone()));
        kernel.strip_payload(Some(&BusEventSource::from_trait("Logger")), "SENT", &mut payload, viewing(&ana())).unwrap();
        assert_eq!(payload, Some(value(sent)));
    }

    #[test]
    fn control_a_relation_holding_an_id_is_untouched() {
        let payload = json!([{ "name": "org", "type": "object", "entity": "Org" }]);
        let sent = json!({ "org": { "id": "o", "team": "t1" } });
        assert_eq!(typed(payload, json!({}), sent.clone()), value(sent));
    }
}
