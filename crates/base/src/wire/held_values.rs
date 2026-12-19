//! Held values (EXEC-DIST-16): a browser kernel's answer names a render value it already handed that host by
//! reference. Inside a `render-ui` payload or a state frame's fields, a list or record the kernel also holds elsewhere is written once as
//! `{ "$held": n, "value": … }` and as `{ "$held": n }` after that; the host keeps `n` until it is released. A text of
//! at least [`HELD_TEXT_MIN`] bytes the kernel also holds elsewhere (a shader every node of a scene names) is held the
//! same way. A record with a text `id` (an identified render node, the key a repaint pairs nodes by) is held whether or not
//! another holder shares it yet: its next paint is the same allocation when unchanged (P-086), named by reference.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use crate::array_data::ArrayData;
use crate::value::{Shared, Value, ValueMap};
use core::cell::RefCell;
use serde::ser::{SerializeMap, Serializer};
use std::collections::BTreeMap;
use std::sync::Weak;

/// Key of a held-value leaf (core's `HELD_MARKER`).
pub const HELD_MARKER: &str = "$held";

/// Key of a kept scene's drawables: `{ "$kept": n }` names a list the kernel holds, read in this process by [`kept`].
pub const KEPT_MARKER: &str = "$kept";

/// A `render-ui` whose drawables the host's canvas reads in this process: its `type` and the string props it carries.
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub struct KeepScenes {
    #[serde(rename = "type")]
    pub pattern: String,
    #[serde(default)]
    pub props: BTreeMap<String, String>,
}

/// The shortest shared text written by reference: below it the reference and the host's entry cost about what they save.
pub const HELD_TEXT_MIN: usize = 1024;

#[derive(Clone)]
enum HeldWeak {
    Array(Weak<ArrayData>),
    Object(Weak<ValueMap>),
    Text(Weak<String>),
}

impl HeldWeak {
    fn alive(&self) -> bool {
        match self {
            HeldWeak::Array(w) => w.strong_count() > 0,
            HeldWeak::Object(w) => w.strong_count() > 0,
            HeldWeak::Text(w) => w.strong_count() > 0,
        }
    }
}

/// The table size below which a sweep is never due.
const SWEEP_FLOOR: usize = 64;

/// What one host has been handed: each held allocation's id, and the ids freed since the host last asked.
#[derive(Default)]
pub struct HeldValues {
    sent: BTreeMap<usize, (u64, HeldWeak)>,
    next: u64,
    released: Vec<u64>,
    keep: Vec<KeepScenes>,
    swept_live: usize,
    #[cfg(test)]
    sweeps: usize,
}

impl HeldValues {
    pub fn new() -> Self {
        Self::default()
    }

    /// The ids whose values the kernel no longer holds, oldest first; the host drops them.
    pub fn take_released(&mut self) -> Vec<u64> {
        core::mem::take(&mut self.released)
    }

    /// The `render-ui`s whose drawables this host reads as kept (EXEC-DIST-16): none until the host declares them.
    pub fn keep_scenes(&mut self, keep: Vec<KeepScenes>) {
        self.keep = keep;
    }

    /// How many values the host holds for this kernel.
    pub fn held(&self) -> usize {
        self.sent.len()
    }

    /// Whether the table has doubled (and holds at least 64) since the last sweep.
    fn sweep_due(&self) -> bool {
        self.sent.len() >= SWEEP_FLOOR.max(2 * self.swept_live)
    }

    /// Sweeps now, whatever the table size; the ids freed are then read with `take_released`.
    pub fn sweep_now(&mut self) {
        self.sweep();
    }

    /// Holds `id` at `at`. A dead value an unswept entry still names at that address is freed now, so its id is
    /// reported even though the sweep has not run.
    fn hold(&mut self, at: usize, id: u64, weak: HeldWeak) {
        if let Some((gone, _)) = self.sent.insert(at, (id, weak)).filter(|(gone, w)| *gone != id && !w.alive()) {
            self.released.push(gone);
        }
    }

    fn sweep(&mut self) {
        #[cfg(test)]
        {
            self.sweeps += 1;
        }
        let released = &mut self.released;
        self.sent.retain(|_, (id, w)| {
            let alive = w.alive();
            if !alive {
                released.push(*id);
            }
            alive
        });
        self.swept_live = self.sent.len();
    }
}

struct Scope {
    held: HeldValues,
    pending: Vec<(usize, u64, HeldWeak)>,
    writing: bool,
    render_depth: u32,
    /// The drawables list of the `render-ui` being written, when the host keeps it.
    keep_list: Option<usize>,
}

impl Scope {
    fn id_of(&self, at: usize) -> Option<u64> {
        self.held
            .sent
            .get(&at)
            .filter(|(_, w)| w.alive())
            .map(|(id, _)| *id)
            .or_else(|| {
                if self.writing {
                    self.pending
                        .iter()
                        .find(|(p, _, _)| *p == at)
                        .map(|(_, id, _)| *id)
                } else {
                    None
                }
            })
    }
}

crate::kernel_local! {
    static SCOPE: RefCell<Option<Scope>> = const { RefCell::new(None) };
    static KEPT: RefCell<Kept> = RefCell::new(Kept::default());
}

/// Every kept drawables list handed over in this process, by id and by allocation; an entry lives while the kernel
/// holds its list.
#[derive(Default)]
struct Kept {
    by_id: BTreeMap<u64, KeptList>,
    by_at: BTreeMap<usize, u64>,
    next: u64,
    swept_live: usize,
}

/// A kept list: a counted one is held weakly, a frozen one lives forever.
enum KeptList {
    Live(Weak<ArrayData>),
    Forever(Shared<ArrayData>),
}

impl KeptList {
    fn of(list: &Shared<ArrayData>) -> Self {
        Shared::downgrade(list).map_or_else(|| KeptList::Forever(Shared::clone(list)), KeptList::Live)
    }

    fn alive(&self) -> bool {
        match self {
            KeptList::Live(weak) => weak.strong_count() > 0,
            KeptList::Forever(_) => true,
        }
    }

    fn list(&self) -> Option<Shared<ArrayData>> {
        match self {
            KeptList::Live(weak) => Shared::upgrade(weak),
            KeptList::Forever(list) => Some(Shared::clone(list)),
        }
    }
}

impl Kept {
    fn sweep_due(&self) -> bool {
        self.by_id.len() >= SWEEP_FLOOR.max(2 * self.swept_live)
    }

    fn sweep(&mut self) {
        let before = self.by_id.len();
        self.by_id.retain(|_, held| held.alive());
        if self.by_id.len() != before {
            let by_id = &self.by_id;
            self.by_at.retain(|_, held| by_id.contains_key(held));
        }
        self.swept_live = self.by_id.len();
    }

    fn id_of(&mut self, list: &Shared<ArrayData>) -> u64 {
        let at = Shared::as_ptr(list) as usize;
        if let Some(id) = self.by_at.get(&at).filter(|id| self.by_id.get(id).is_some_and(KeptList::alive)) {
            return *id;
        }
        let id = self.next;
        self.next += 1;
        self.by_id.insert(id, KeptList::of(list));
        self.by_at.insert(at, id);
        id
    }
}

/// The drawables list a `{ "$kept": n }` names, while the kernel that wrote it still holds it.
pub fn kept(id: u64) -> Option<Value> {
    KEPT.with(|k| k.borrow().by_id.get(&id).and_then(KeptList::list)).map(Value::Array)
}

/// Runs `f` (a `render-ui` config's serialization) as [`in_held_region`], with the config's drawables written as kept
/// when the host declared its pattern.
pub fn in_render_ui<R>(config: Option<&Value>, f: impl FnOnce() -> R) -> R {
    let keep = SCOPE.with(|s| {
        let mut slot = s.borrow_mut();
        let scope = slot.as_mut()?;
        if scope.held.keep.is_empty() || scope.render_depth != 0 {
            return None;
        }
        let Some(Value::Object(fields)) = config else {
            return None;
        };
        let text = |key: &str| match fields.get(key) {
            Some(Value::String(t)) => Some(t.as_str()),
            _ => None,
        };
        let declared = scope.held.keep.iter().any(|rule| {
            text("type") == Some(rule.pattern.as_str()) && rule.props.iter().all(|(k, v)| text(k) == Some(v.as_str()))
        });
        match (declared, fields.get("drawables")) {
            (true, Some(Value::Array(list))) => {
                let at = Shared::as_ptr(list) as usize;
                scope.keep_list = Some(at);
                Some(at)
            }
            _ => None,
        }
    });
    let out = in_held_region(f);
    if keep.is_some() {
        SCOPE.with(|s| {
            if let Some(scope) = s.borrow_mut().as_mut() {
                scope.keep_list = None;
            }
        });
    }
    out
}

/// `value` as JSON text a JavaScript host reads exactly, naming each held render value `held` records as handed
/// over by reference. Nothing is recorded when the text cannot be written.
pub fn to_js_readable_json_held<T: serde::Serialize + ?Sized>(
    value: &T,
    held: &mut HeldValues,
) -> Result<String, String> {
    if held.sweep_due() {
        held.sweep();
    }
    KEPT.with(|k| {
        let mut kept = k.borrow_mut();
        if kept.sweep_due() {
            kept.sweep();
        }
    });
    let next = held.next;
    let open = Scope {
        held: core::mem::take(held),
        pending: Vec::new(),
        writing: true,
        render_depth: 0,
        keep_list: None,
    };
    SCOPE.with(|s| *s.borrow_mut() = Some(open));
    let written = crate::js_readable::to_js_exact_json(value).map_err(|refused| {
        SCOPE.with(|s| {
            if let Some(scope) = s.borrow_mut().as_mut() {
                scope.writing = false;
                scope.pending.clear();
                scope.render_depth = 0;
                scope.keep_list = None;
            }
        });
        crate::js_readable::js_readable(value).map_or_else(|beyond| beyond.to_string(), |()| refused)
    });
    let scope = SCOPE.with(|s| s.borrow_mut().take());
    let Some(mut scope) = scope else {
        return Err("held-value scope lost".to_string());
    };
    match &written {
        Ok(_) => {
            for (at, id, weak) in scope.pending.drain(..) {
                scope.held.hold(at, id, weak);
            }
        }
        Err(_) => scope.held.next = next,
    }
    *held = scope.held;
    written
}

/// A field's serde `serialize_with`: the field crosses as a held region, so what it shares crosses once (EXEC-DIST-16).
pub fn serialize_held<T: serde::Serialize + ?Sized, S: serde::Serializer>(value: &T, serializer: S) -> Result<S::Ok, S::Error> {
    in_held_region(|| value.serialize(serializer))
}

/// Runs `f` (a `render-ui` payload's or a state frame's fields' serialization) with held values written by reference
/// when a scope is open.
pub fn in_held_region<R>(f: impl FnOnce() -> R) -> R {
    let entered = SCOPE.with(|s| {
        s.borrow_mut()
            .as_mut()
            .map(|scope| scope.render_depth += 1)
            .is_some()
    });
    let out = f();
    if entered {
        SCOPE.with(|s| {
            if let Some(scope) = s.borrow_mut().as_mut() {
                scope.render_depth -= 1
            }
        });
    }
    out
}

/// The reading half of held values, for a reader the text arrives at (the web scene canvas, written by its page): each
/// `{ "$held": n, "value": … }` is kept as `n`, each `{ "$held": n }` reads the value kept, until the writer releases `n`.
#[derive(Debug, Default)]
pub struct HeldReader {
    values: BTreeMap<u64, serde_json::Value>,
}

impl HeldReader {
    pub fn new() -> Self {
        Self::default()
    }

    /// How many values the reader keeps.
    pub fn held(&self) -> usize {
        self.values.len()
    }

    /// Drops the ids the writer let go of.
    pub fn release(&mut self, ids: &[u64]) {
        for id in ids {
            self.values.remove(id);
        }
    }

    /// `docs`, read together: every value one of them hands over is kept first, then every reference is replaced by
    /// the value it names, so a reference may come before the value it names. A reference to an id never handed over,
    /// or released, is an error and nothing is kept.
    pub fn resolve(&mut self, docs: &mut [&mut serde_json::Value]) -> Result<(), String> {
        let mut handed = BTreeMap::new();
        for doc in docs.iter_mut() {
            take_handed(doc, &mut handed);
        }
        let known = |id: u64| handed.get(&id).or_else(|| self.values.get(&id)).cloned();
        for doc in docs.iter_mut() {
            replace_named(doc, &known)?;
        }
        self.values.extend(handed);
        Ok(())
    }
}

fn held_id(fields: &serde_json::Map<String, serde_json::Value>) -> Option<u64> {
    fields.get(HELD_MARKER).and_then(serde_json::Value::as_u64)
}

fn take_handed(node: &mut serde_json::Value, handed: &mut BTreeMap<u64, serde_json::Value>) {
    match node {
        serde_json::Value::Object(fields) => {
            if let (Some(id), Some(_)) = (held_id(fields), fields.get("value")) {
                let mut value = fields.remove("value").unwrap_or_default();
                take_handed(&mut value, handed);
                handed.insert(id, value.clone());
                *node = value;
            } else {
                fields.values_mut().for_each(|v| take_handed(v, handed));
            }
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(|v| take_handed(v, handed)),
        _ => {}
    }
}

fn replace_named(
    node: &mut serde_json::Value,
    known: &impl Fn(u64) -> Option<serde_json::Value>,
) -> Result<(), String> {
    match node {
        serde_json::Value::Object(fields) => match held_id(fields) {
            Some(id) => {
                *node = known(id).ok_or_else(|| format!("held value {id} was never handed to this reader, or was released"))?;
                Ok(())
            }
            None => fields.values_mut().try_for_each(|v| replace_named(v, known)),
        },
        serde_json::Value::Array(items) => items.iter_mut().try_for_each(|v| replace_named(v, known)),
        _ => Ok(()),
    }
}

pub(crate) enum Held<S: Serializer> {
    Done(Result<S::Ok, S::Error>),
    Inline(S),
}

enum Decision {
    Kept(u64),
    Inline,
    Skip,
    Reference(u64),
    First(u64),
}

fn identified(record: &Shared<ValueMap>) -> bool {
    matches!(record.get("id"), Some(Value::String(_)))
}

fn keeps(at: usize) -> bool {
    SCOPE.with(|s| s.borrow().as_ref().is_some_and(|scope| scope.keep_list == Some(at)))
}

/// `value` written by reference when a scope is open, it sits in a `render-ui` payload and another holder shares it.
pub(crate) fn write<S: Serializer>(value: &Value, serializer: S) -> Held<S> {
    let at = match value {
        Value::Array(a) if Shared::is_shared(a) || keeps(Shared::as_ptr(a) as usize) => Shared::as_ptr(a) as usize,
        Value::Object(o) if Shared::is_shared(o) || identified(o) => Shared::as_ptr(o) as usize,
        Value::String(t) if t.len() >= HELD_TEXT_MIN && Shared::is_shared(t) => Shared::as_ptr(t) as usize,
        _ => return Held::Inline(serializer),
    };
    let decision = SCOPE.with(|s| {
        let mut slot = s.borrow_mut();
        let Some(scope) = slot.as_mut() else {
            return Decision::Inline;
        };
        if scope.render_depth == 0 {
            return Decision::Inline;
        }
        if scope.keep_list == Some(at) {
            if let Value::Array(list) = value {
                scope.keep_list = None;
                return match scope.writing {
                    true => Decision::Kept(KEPT.with(|k| k.borrow_mut().id_of(list))),
                    false => Decision::Skip,
                };
            }
        }
        match (scope.id_of(at), scope.writing) {
            (Some(_), false) => Decision::Skip,
            (Some(id), true) => Decision::Reference(id),
            (None, false) => Decision::Inline,
            (None, true) => {
                let weak = match value {
                    Value::Array(a) => match Shared::downgrade(a) {
                        Some(weak) => HeldWeak::Array(weak),
                        None => return Decision::Inline,
                    },
                    Value::Object(o) => match Shared::downgrade(o) {
                        Some(weak) => HeldWeak::Object(weak),
                        None => return Decision::Inline,
                    },
                    Value::String(t) => match Shared::downgrade(t) {
                        Some(weak) => HeldWeak::Text(weak),
                        None => return Decision::Inline,
                    },
                    _ => return Decision::Inline,
                };
                let id = scope.held.next;
                scope.held.next += 1;
                scope.pending.push((at, id, weak));
                Decision::First(id)
            }
        }
    });
    match decision {
        Decision::Kept(id) => Held::Done((|| {
            let mut map = serializer.serialize_map(Some(1))?;
            map.serialize_entry(KEPT_MARKER, &id)?;
            map.end()
        })()),
        Decision::Inline => Held::Inline(serializer),
        Decision::Skip => Held::Done(serializer.serialize_unit()),
        Decision::Reference(id) => Held::Done((|| {
            let mut map = serializer.serialize_map(Some(1))?;
            map.serialize_entry(HELD_MARKER, &id)?;
            map.end()
        })()),
        Decision::First(id) => Held::Done((|| {
            let mut map = serializer.serialize_map(Some(2))?;
            map.serialize_entry(HELD_MARKER, &id)?;
            match value {
                Value::Array(a) => map.serialize_entry("value", &**a)?,
                Value::Object(o) => map.serialize_entry("value", &**o)?,
                Value::String(t) => map.serialize_entry("value", t.as_str())?,
                _ => {}
            }
            map.end()
        })()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json_value::from_json_str;
    use crate::client_effect::ClientEffect;
    use crate::js_readable::to_js_readable_json;
    use serde_json::json;

    fn program() -> Value {
        let mut m = ValueMap::default();
        m.insert("name".into(), Value::String(Shared::new("crm".to_string())));
        m.insert(
            "traits".into(),
            Value::Array(Shared::from(vec![Value::Int(1), Value::Int(2)])),
        );
        Value::Object(Shared::new(m))
    }

    fn canvas_render(painter: &str, drawables: &Value) -> ClientEffect {
        let mut view = ValueMap::default();
        view.insert("type".into(), Value::String(Shared::new("canvas".to_string())));
        view.insert("painter".into(), Value::String(Shared::new(painter.to_string())));
        view.insert("drawables".into(), drawables.clone());
        ClientEffect::RenderUi { slot: "main".to_string(), config: Some(Value::Object(Shared::new(view))) }
    }

    fn drawables_list() -> Value {
        let mut shape = ValueMap::default();
        shape.insert("type".into(), Value::String(Shared::new("draw-shape".to_string())));
        Value::Array(Shared::from(vec![Value::Object(Shared::new(shape))]))
    }

    fn keep_orbital_canvas(held: &mut HeldValues) {
        held.keep_scenes(vec![KeepScenes {
            pattern: "canvas".to_string(),
            props: BTreeMap::from([("painter".to_string(), "orbital".to_string())]),
        }]);
    }

    fn node(id: Option<&str>) -> Value {
        let mut fields = ValueMap::default();
        fields.insert("type".into(), Value::String(Shared::new("draw-group".to_string())));
        if let Some(id) = id {
            fields.insert("id".into(), Value::String(Shared::new(id.to_string())));
        }
        Value::Object(Shared::new(fields))
    }

    // P-086: an identified node nothing else holds yet crosses held, so the next paint that keeps it names it by id; a
    // new list around the same node (a sibling changed) re-sends only the list.
    #[test]
    fn p_086_an_identified_node_is_held_on_first_paint_and_named_by_reference_in_a_changed_list() {
        let mut held = HeldValues::new();
        let first = Value::Array(Shared::from(vec![node(Some("rasm:in:top")), node(Some("a"))]));
        let text = to_js_readable_json_held(&canvas_render("react", &first), &mut held).expect("written");
        let out: serde_json::Value = crate::json_value::from_json_str(&text).unwrap();
        let id = out[2]["drawables"]["value"][0][HELD_MARKER].as_u64().expect("the identified node is held on first paint");
        let group = match &first {
            Value::Array(items) => items.as_boxed().unwrap()[0].clone(),
            _ => unreachable!(),
        };
        drop(first);
        let changed = Value::Array(Shared::from(vec![group, node(Some("b"))]));
        let text = to_js_readable_json_held(&canvas_render("react", &changed), &mut held).expect("again");
        let out: serde_json::Value = crate::json_value::from_json_str(&text).unwrap();
        assert_eq!(out[2]["drawables"]["value"][0], json!({ HELD_MARKER: id }), "the kept node is named, not re-sent: {out}");
    }

    #[test]
    fn control_a_node_without_an_id_nothing_else_holds_is_written_out() {
        let list = Value::Array(Shared::from(vec![node(None)]));
        let mut held = HeldValues::new();
        let text = to_js_readable_json_held(&canvas_render("react", &list), &mut held).expect("written");
        let out: serde_json::Value = crate::json_value::from_json_str(&text).unwrap();
        assert_eq!(out[2]["drawables"]["value"][0], json!({ "type": "draw-group" }), "{out}");
    }

    #[test]
    fn a_declared_canvas_render_names_its_drawables_as_kept_and_the_list_reads_back_in_process() {
        let list = drawables_list();
        let mut held = HeldValues::new();
        keep_orbital_canvas(&mut held);
        let text = to_js_readable_json_held(&canvas_render("orbital", &list), &mut held).expect("written");
        let out: serde_json::Value = crate::json_value::from_json_str(&text).unwrap();
        let id = out[2]["drawables"][KEPT_MARKER].as_u64().expect("kept marker");
        assert_eq!(out[2]["drawables"].as_object().unwrap().len(), 1, "only the marker crosses: {out}");
        assert_eq!(out[2]["painter"], json!("orbital"));
        assert_eq!(kept(id), Some(list.clone()), "the canvas reads the kernel's own list");
        let again = to_js_readable_json_held(&canvas_render("orbital", &list), &mut held).expect("again");
        let again: serde_json::Value = crate::json_value::from_json_str(&again).unwrap();
        assert_eq!(again[2]["drawables"][KEPT_MARKER].as_u64(), Some(id), "edge: the same list keeps its id");
        drop(list);
        let _ = to_js_readable_json_held(&Value::Null, &mut held);
        assert_eq!(kept(id), None, "edge: a list the kernel let go of is no longer kept");
    }

    #[test]
    fn control_an_undeclared_host_or_another_painter_gets_the_drawables_written_out() {
        let list = drawables_list();
        let mut plain = HeldValues::new();
        let text = to_js_readable_json_held(&canvas_render("orbital", &list), &mut plain).expect("written");
        let out: serde_json::Value = crate::json_value::from_json_str(&text).unwrap();
        assert!(out[2]["drawables"].get(KEPT_MARKER).is_none(), "no declaration: not kept: {out}");
        assert_eq!(out[2]["drawables"]["value"], json!([{ "type": "draw-shape" }]), "no declaration: written as today");
        let mut held = HeldValues::new();
        keep_orbital_canvas(&mut held);
        let text = to_js_readable_json_held(&canvas_render("react", &list), &mut held).expect("written");
        let out: serde_json::Value = crate::json_value::from_json_str(&text).unwrap();
        assert!(out[2]["drawables"].get(KEPT_MARKER).is_none(), "edge: a prop the rule names differs: {out}");
    }

    fn render(program: Value) -> ClientEffect {
        let mut view = ValueMap::default();
        view.insert(
            "type".into(),
            Value::String(Shared::new("guest-view".to_string())),
        );
        view.insert("program".into(), program);
        ClientEffect::RenderUi {
            slot: "main".to_string(),
            config: Some(Value::Object(Shared::new(view))),
        }
    }

    fn resolve(
        v: serde_json::Value,
        cache: &mut BTreeMap<u64, serde_json::Value>,
    ) -> serde_json::Value {
        match v {
            serde_json::Value::Object(m) if m.contains_key(HELD_MARKER) => {
                let id = m[HELD_MARKER].as_u64().expect("id");
                match m.get("value") {
                    Some(inner) => {
                        let full = resolve(inner.clone(), cache);
                        cache.insert(id, full.clone());
                        full
                    }
                    None => cache
                        .get(&id)
                        .cloned()
                        .expect("held id the host was handed"),
                }
            }
            serde_json::Value::Object(m) => serde_json::Value::Object(
                m.into_iter().map(|(k, v)| (k, resolve(v, cache))).collect(),
            ),
            serde_json::Value::Array(a) => {
                serde_json::Value::Array(a.into_iter().map(|v| resolve(v, cache)).collect())
            }
            other => other,
        }
    }

    fn text(s: &str) -> serde_json::Value {
        from_json_str(s).expect("json")
    }

    // EXEC-DIST-16: a render value already handed to the host is named by reference.
    #[test]
    fn a_shared_render_value_is_sent_once_then_by_reference() {
        let row = program();
        let mut held = HeldValues::new();
        let first = to_js_readable_json_held(&render(row.clone()), &mut held).expect("first");
        assert_eq!(
            text(&first)[2]["program"],
            json!({ "$held": 0, "value": { "name": "crm", "traits": [1, 2] } })
        );
        let second = to_js_readable_json_held(&render(row.clone()), &mut held).expect("second");
        assert_eq!(
            text(&second),
            json!(["render-ui", "main", { "type": "guest-view", "program": { "$held": 0 } }])
        );
        assert_eq!(held.held(), 1);
    }

    #[test]
    fn resolving_the_references_gives_the_plain_text() {
        let row = program();
        let mut held = HeldValues::new();
        let mut cache = BTreeMap::new();
        for _ in 0..3 {
            let plain = text(&to_js_readable_json(&render(row.clone())).expect("plain"));
            let by_ref =
                text(&to_js_readable_json_held(&render(row.clone()), &mut held).expect("held"));
            assert_eq!(resolve(by_ref, &mut cache), plain);
        }
    }

    #[test]
    fn a_value_nothing_else_holds_is_written_inline() {
        let mut held = HeldValues::new();
        let out = to_js_readable_json_held(&render(program()), &mut held).expect("inline");
        assert_eq!(
            text(&out)[2]["program"],
            json!({ "name": "crm", "traits": [1, 2] })
        );
        assert_eq!(held.held(), 0);
    }

    #[test]
    fn the_plain_encoder_never_writes_a_reference() {
        let row = program();
        let out = to_js_readable_json(&render(row.clone())).expect("plain");
        assert_eq!(
            text(&out)[2]["program"],
            json!({ "name": "crm", "traits": [1, 2] })
        );
    }

    #[test]
    fn a_shared_value_outside_a_render_is_written_inline() {
        let row = program();
        let effect = ClientEffect::Navigate {
            path: "/x".to_string(),
            params: Some(row.clone()),
            options: None,
        };
        let mut held = HeldValues::new();
        let out = to_js_readable_json_held(&effect, &mut held).expect("navigate");
        assert_eq!(text(&out)[2], json!({ "name": "crm", "traits": [1, 2] }));
        assert_eq!(held.held(), 0);
    }

    #[test]
    fn the_same_value_twice_in_one_answer_is_sent_once() {
        let row = program();
        let mut held = HeldValues::new();
        let out =
            to_js_readable_json_held(&vec![render(row.clone()), render(row.clone())], &mut held)
                .expect("two");
        let out = text(&out);
        assert_eq!(out[0][2]["program"]["$held"], json!(0));
        assert!(out[0][2]["program"].get("value").is_some());
        assert_eq!(out[1][2]["program"], json!({ "$held": 0 }));
    }

    #[test]
    fn the_sweep_runs_a_logarithmic_number_of_times_not_once_per_take() {
        let mut held = HeldValues::new();
        let rows: Vec<Value> = (0..100).map(|_| program()).collect();
        for row in &rows {
            to_js_readable_json_held(&render(row.clone()), &mut held).expect("hand over");
        }
        for _ in 0..1000 {
            to_js_readable_json_held(&serde_json::json!([]), &mut held).expect("empty");
        }
        assert_eq!(held.held(), 100);
        assert!(held.sweeps <= 4, "swept {} times", held.sweeps);
    }

    #[test]
    fn a_dead_value_displaced_from_its_address_is_reported_freed_before_any_sweep() {
        let mut held = HeldValues::new();
        let gone = Shared::new(String::from("gone"));
        let at = Shared::as_ptr(&gone) as usize;
        held.hold(at, 7, HeldWeak::Text(Shared::downgrade(&gone).unwrap()));
        drop(gone);
        let next = Shared::new(String::from("next"));
        held.hold(at, 8, HeldWeak::Text(Shared::downgrade(&next).unwrap()));
        assert_eq!(held.take_released(), vec![7], "the displaced dead id is freed");
        held.hold(at, 8, HeldWeak::Text(Shared::downgrade(&next).unwrap()));
        assert!(held.take_released().is_empty(), "control: re-holding a live value frees nothing");
        assert_eq!(held.held(), 1);
    }

    #[test]
    fn control_freed_values_are_reported_once_the_table_reaches_the_due_size() {
        let mut held = HeldValues::new();
        let rows: Vec<Value> = (0..64).map(|_| program()).collect();
        for row in &rows {
            to_js_readable_json_held(&render(row.clone()), &mut held).expect("hand over");
        }
        drop(rows);
        assert!(held.sweep_due());
        to_js_readable_json_held(&serde_json::json!([]), &mut held).expect("due");
        assert_eq!(held.take_released().len(), 64);
    }

    #[test]
    fn control_a_dead_value_is_never_written_by_id() {
        let mut held = HeldValues::new();
        let row = program();
        to_js_readable_json_held(&render(row.clone()), &mut held).expect("first");
        drop(row);
        let again = program();
        let out = to_js_readable_json_held(&render(again.clone()), &mut held).expect("again");
        assert!(text(&out)[2]["program"].get("value").is_some());
        assert_ne!(text(&out)[2]["program"]["$held"], serde_json::json!(0));
    }

    #[test]
    fn a_value_the_kernel_frees_is_released_and_never_referenced_again() {
        let mut held = HeldValues::new();
        let row = program();
        to_js_readable_json_held(&render(row.clone()), &mut held).expect("first");
        drop(row);
        let other = program();
        held.sweep_now();
        let out = to_js_readable_json_held(&render(other.clone()), &mut held).expect("after free");
        assert_eq!(held.take_released(), vec![0]);
        assert_eq!(text(&out)[2]["program"]["$held"], json!(1));
        assert!(text(&out)[2]["program"].get("value").is_some());
        assert!(held.take_released().is_empty());
    }

    fn render_text(text: &Shared<String>) -> ClientEffect {
        let mut view = ValueMap::default();
        view.insert("type".into(), Value::String(Shared::new("canvas".to_string())));
        view.insert("wgsl".into(), Value::String(Shared::clone(text)));
        ClientEffect::RenderUi {
            slot: "main".to_string(),
            config: Some(Value::Object(Shared::new(view))),
        }
    }

    // EXEC-DIST-16: a long text the kernel holds once (a shader every actor's node names) crosses once.
    #[test]
    fn a_long_shared_text_is_sent_once_then_by_reference() {
        let shader = Shared::new("x".repeat(HELD_TEXT_MIN));
        let mut held = HeldValues::new();
        let mut cache = BTreeMap::new();
        let first = text(&to_js_readable_json_held(&render_text(&shader), &mut held).expect("first"));
        assert_eq!(first[2]["wgsl"], json!({ "$held": 0, "value": "x".repeat(HELD_TEXT_MIN) }));
        let second = text(&to_js_readable_json_held(&render_text(&shader), &mut held).expect("second"));
        assert_eq!(second[2]["wgsl"], json!({ "$held": 0 }));
        resolve(first, &mut cache);
        let plain = text(&to_js_readable_json(&render_text(&shader)).expect("plain"));
        assert_eq!(resolve(second, &mut cache), plain);
    }

    #[test]
    fn a_short_shared_text_is_written_inline() {
        let short = Shared::new("x".repeat(HELD_TEXT_MIN - 1));
        let mut held = HeldValues::new();
        let out = text(&to_js_readable_json_held(&render_text(&short), &mut held).expect("short"));
        assert_eq!(out[2]["wgsl"], json!("x".repeat(HELD_TEXT_MIN - 1)));
        assert_eq!(held.held(), 0);
    }

    #[test]
    fn a_long_text_nothing_else_holds_is_written_inline() {
        let mut held = HeldValues::new();
        let mut view = ValueMap::default();
        view.insert("wgsl".into(), Value::String(Shared::new("x".repeat(HELD_TEXT_MIN))));
        let only = ClientEffect::RenderUi {
            slot: "main".to_string(),
            config: Some(Value::Object(Shared::new(view))),
        };
        let out = text(&to_js_readable_json_held(&only, &mut held).expect("unshared"));
        assert_eq!(out[2]["wgsl"], json!("x".repeat(HELD_TEXT_MIN)));
        assert_eq!(held.held(), 0);
    }

    #[test]
    fn a_long_text_the_kernel_frees_is_released() {
        let shader = Shared::new("x".repeat(HELD_TEXT_MIN));
        let mut held = HeldValues::new();
        to_js_readable_json_held(&render_text(&shader), &mut held).expect("first");
        drop(shader);
        held.sweep_now();
        to_js_readable_json_held(&render_text(&Shared::new("y".repeat(HELD_TEXT_MIN))), &mut held).expect("after");
        assert_eq!(held.take_released(), vec![0]);
    }

    // The reading half: what the writer wrote by reference reads back as the plain text, in any order.
    #[test]
    fn a_reader_reads_references_back_to_the_plain_values() {
        let shader = Shared::new("x".repeat(HELD_TEXT_MIN));
        let mut held = HeldValues::new();
        let mut reader = HeldReader::new();
        let plain = text(&to_js_readable_json(&render_text(&shader)).expect("plain"));
        for _ in 0..2 {
            let mut doc = text(&to_js_readable_json_held(&render_text(&shader), &mut held).expect("held"));
            reader.resolve(&mut [&mut doc]).expect("resolves");
            assert_eq!(doc, plain);
        }
        assert_eq!(reader.held(), 1);
    }

    #[test]
    fn a_reference_may_come_before_the_value_it_names() {
        let mut reader = HeldReader::new();
        let mut frame = json!({ "ground": { "$held": 4 } });
        let mut item = json!({ "wgsl": { "$held": 4, "value": "fn shade() {}" } });
        reader.resolve(&mut [&mut frame, &mut item]).expect("resolves");
        assert_eq!(frame, json!({ "ground": "fn shade() {}" }));
        assert_eq!(item, json!({ "wgsl": "fn shade() {}" }));
    }

    #[test]
    fn a_released_or_unknown_reference_is_an_error_and_keeps_nothing() {
        let mut reader = HeldReader::new();
        let mut first = json!([{ "$held": 1, "value": "a" }]);
        reader.resolve(&mut [&mut first]).expect("first");
        reader.release(&[1]);
        let mut again = json!([{ "$held": 1 }, { "$held": 2, "value": "b" }]);
        assert!(reader.resolve(&mut [&mut again]).is_err());
        assert_eq!(reader.held(), 0);
        let mut control = json!([{ "$held": 3, "value": "c" }, { "$held": 3 }]);
        reader.resolve(&mut [&mut control]).expect("control");
        assert_eq!(control, json!(["c", "c"]));
    }

    #[test]
    fn an_answer_that_cannot_be_written_records_nothing() {
        let row = program();
        let mut held = HeldValues::new();
        let too_big = ClientEffect::Navigate {
            path: "/x".to_string(),
            params: Some(Value::Int(i64::MAX)),
            options: None,
        };
        let failing = (render(row.clone()), too_big);
        assert!(to_js_readable_json_held(&failing, &mut held).is_err());
        assert_eq!(held.held(), 0);
        let out = to_js_readable_json_held(&render(row.clone()), &mut held).expect("after failure");
        assert_eq!(
            text(&out)[2]["program"],
            json!({ "$held": 0, "value": { "name": "crm", "traits": [1, 2] } })
        );
    }
}
