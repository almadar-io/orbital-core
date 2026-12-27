//! Pattern Rendering Helpers
//!
//! Common utilities for extracting and processing pattern properties
//! from orbital schema definitions.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use orbital_core_base::schema::quote::{encode_quote_body, QUOTE_HEAD};
use orbital_core_base::schema::row_route::{parse_route_literal, parse_row_lambda, RowLambda};
use orbital_core_base::schema::sexpr::SExpression;
use orbital_core_base::value::Value;
use orbital_core_base::value::ValueMap;
use orbital_core_eval::evaluator::{BindingContext, BindingContextBuilder, Evaluator};
use orbital_core_eval::lower::recognized_call_head;
use std::collections::HashMap;
use std::sync::Arc;

// Calendar derivation helpers ride the same glob import every generated renderer
// already has (`use crate::client::helpers::*;`).
pub use super::calendar::*;

/// The named-color table both color parsers share — one source of truth so egui
/// and DOM/SVG backends accept the same names and resolve them to identical RGB.
pub const NAMED_COLORS: &[(&str, (u8, u8, u8))] = &[
    ("red", (220, 60, 60)),
    ("green", (60, 180, 90)),
    ("blue", (70, 120, 220)),
    ("yellow", (230, 200, 60)),
    ("orange", (230, 140, 50)),
    ("purple", (150, 90, 200)),
    ("gray", (128, 128, 128)),
    ("grey", (128, 128, 128)),
];

/// The DOM/SVG twin of `parse_css_color`: same acceptance (hex `#rgb`/`#rrggbb` or
/// the shared name table), returning a normalized `#rrggbb` string. `None` for
/// unrecognized input so callers fall back to a palette slot exactly like egui —
/// this is what keeps placeholder junk (e.g. `"color": "Color"` in std sample
/// data) from rendering as SVG's default black.
pub fn parse_color_hex(s: &str) -> Option<String> {
    let s = s.trim();
    if let Some(hex) = s.strip_prefix('#') {
        let all_hex = |h: &str| h.chars().all(|c| c.is_ascii_hexdigit());
        return match hex.len() {
            6 if all_hex(hex) => Some(format!("#{}", hex.to_ascii_uppercase())),
            3 if all_hex(hex) => {
                let b = hex.as_bytes();
                Some(format!(
                    "#{0}{0}{1}{1}{2}{2}",
                    (b[0] as char).to_ascii_uppercase(),
                    (b[1] as char).to_ascii_uppercase(),
                    (b[2] as char).to_ascii_uppercase()
                ))
            }
            _ => None,
        };
    }
    let lower = s.to_ascii_lowercase();
    NAMED_COLORS
        .iter()
        .find(|(n, _)| *n == lower)
        .map(|(_, (r, g, b))| format!("#{:02X}{:02X}{:02X}", r, g, b))
}

/// The shared categorical palette as `#rrggbb` strings — the one source of truth
/// for every backend. `palette_color` (egui) and `palette_hex` (DOM/SVG backends)
/// must stay in lockstep; both index this table.
pub const PALETTE_HEX: [&str; 8] = [
    "#4678DC", "#3CB45A", "#E68C32", "#965AC8", "#DC3C3C", "#28AAB4", "#E6C83C", "#C864A0",
];

/// The same categorical color as a `#rrggbb` string for DOM/SVG backends.
pub fn palette_hex(i: usize) -> &'static str {
    PALETTE_HEX[i % PALETTE_HEX.len()]
}

/// Resolve a datum/series/node color as a hex string: an explicit `color` field
/// if it parses (same rule as egui), else a palette slot by index. DOM/SVG twin
/// of `item_color`.
pub fn item_color_hex(item: &Value, index: usize) -> String {
    get_string(item, "color")
        .and_then(|s| parse_color_hex(&s))
        .unwrap_or_else(|| palette_hex(index).to_string())
}

/// Resolve a color *prop* for DOM/SVG backends: the prop value if it parses under
/// the shared rule (`parse_color_hex`), else `default` (callers keep it a valid
/// `#rrggbb` — palette slots qualify). DOM/SVG twin of the egui idiom
/// `parse_css_color(&get_string_or(props, key, default)).unwrap_or(default)` — one
/// parse rule, one fallback contract, no renderer-specific color drift.
pub fn get_color_or(props: &Value, key: &str, default: &str) -> String {
    get_string(props, key)
        .and_then(|s| parse_color_hex(&s))
        .unwrap_or_else(|| default.to_string())
}

/// Backend-erased "render one child pattern" callback: `(ui_ptr, child, ctx)`.
/// `ui_ptr` is the backend's live `ui`/`frame` type-erased to `*mut ()`; the
/// backend's closure casts it back and dispatches the child through its
/// `PatternRegistry`. Keeps `RenderContext` free of any `egui`/`ratatui` type.
pub type ChildRenderFn<'a> = &'a dyn for<'b> Fn(*mut (), &Value, &mut RenderContext<'b>);

/// Mutable runtime state passed to pattern renderers.
pub struct RenderContext<'a> {
    /// Name of the currently active trait.
    pub trait_name: &'a str,
    /// Name of the currently active orbital.
    pub orbital_name: &'a str,
    /// Name of the current state machine state.
    pub current_state: &'a str,
    /// Cached entity data returned by the server.
    pub entities: &'a HashMap<String, Vec<Arc<Value>>>,
    /// Current form field values.
    pub form_data: &'a mut HashMap<String, String>,
    /// Entity being edited, used for form pre-population.
    pub editing_entity: &'a Option<Value>,
    /// Events queued during rendering to be sent after the frame.
    pub pending_events: &'a mut Vec<(String, Option<String>, Value)>,
    /// Backend recursion hook — lets a layout/container renderer render its
    /// `children`. `None` disables recursion (e.g. leaf-only contexts).
    pub child_render: Option<ChildRenderFn<'a>>,
    /// Per-trait current render output, keyed by trait name. Used to resolve
    /// `@trait.X` child references (matches `@almadar/ui`'s `<TraitFrame>`).
    pub trait_content: &'a ValueMap,
    /// The trait that authored the content currently being rendered — the *source*
    /// of any event a button here queues. Set to a slot's origin trait at the top and
    /// switched per `@trait.X` child as rendering descends, so a button nested under
    /// `@trait.InventoryCatalog` emits with source `InventoryCatalog` (which the modal
    /// trait's `listens` matches). `None` falls back to `trait_name`.
    pub source_trait: Option<String>,
    /// The kernel's `canvasTheme`, handed to every Rust-drawn scene (`None` without a kernel).
    pub canvas_theme: Option<&'a serde_json::Value>,
}

impl<'a> RenderContext<'a> {
    /// Queue a user-initiated event (button/submit). It dispatches with the *source
    /// trait* of the content that rendered this control (the trait whose `listens`/
    /// transitions should route it) — falling back to the active `trait_name`. The
    /// kernel's cross-trait fan-out then reaches the modal/persist traits that listen
    /// for it.
    pub fn queue_event(&mut self, event: impl Into<String>, payload: Value) {
        let event = event.into();
        let source = self
            .source_trait
            .clone()
            .unwrap_or_else(|| self.trait_name.to_string());
        tracing::debug!(
            target: "almadar::client",
            event = %event,
            source = %source,
            active_trait = %self.trait_name,
            "queue_event (component click)"
        );
        self.pending_events.push((event, Some(source), payload));
    }

    /// Get a mutable form entry, creating an empty one if absent.
    pub fn form_entry(&mut self, key: impl Into<String>) -> &mut String {
        self.form_data.entry(key.into()).or_default()
    }

    /// Access the entire form data map.
    pub fn form_data(&self) -> &HashMap<String, String> {
        self.form_data
    }

    /// Access the entire form data map mutably.
    pub fn form_data_mut(&mut self) -> &mut HashMap<String, String> {
        self.form_data
    }

    /// Return cached data for an entity type, if any.
    pub fn entity_data(&self, entity_type: &str) -> Option<&[Arc<Value>]> {
        self.entities.get(entity_type).map(|v| v.as_slice())
    }

    /// Render a layout/container pattern's `children` into the current backend
    /// `ui`. `ui_ptr` is the live `ui`/`frame` type-erased via
    /// `ui as *mut _ as *mut ()`. No-op if the backend set no recursion hook.
    pub fn render_children(&mut self, ui_ptr: *mut (), props: &Value) {
        let Some(render) = self.child_render else {
            return;
        };
        // A `@trait.X` child switches the source trait for its subtree (so a button
        // inside it emits with source X); an inline child inherits the parent source.
        for (child, child_source) in
            crate::client::recurse::child_patterns(props, self.trait_content)
        {
            let prev = self.source_trait.clone();
            if child_source.is_some() {
                self.source_trait = child_source;
            }
            render(ui_ptr, &child, self);
            self.source_trait = prev;
        }
    }

    /// Render a single child pattern spec into the current backend `ui` — for a
    /// named node slot (e.g. `master`/`detail`). No-op if no recursion hook.
    pub fn render_one(&mut self, ui_ptr: *mut (), child: &Value) {
        if let Some(render) = self.child_render {
            render(ui_ptr, child, self);
        }
    }
}

/// A parsed render-ui slot item.
#[derive(Debug, Clone)]
pub struct SlotContent {
    /// Pattern name (e.g. "page-header").
    pub pattern: String,
    /// Pattern props from the server response.
    pub props: Value,
    /// Optional single entity context for the pattern.
    pub entity: Option<Value>,
    /// Trait whose `render-ui` produced this content — the event source for buttons
    /// at the top of this subtree (switched per `@trait.X` child as rendering descends).
    pub source_trait: Option<String>,
}

impl SlotContent {
    /// The entry's identity in `slot`: the slot and the trait that rendered it, so a renderer keyed by it reconciles
    /// the same trait's repaint and gives another trait a fresh subtree (web twin: `useUISlots` `slot-content-{slot}-{source}`).
    pub fn key(&self, slot: &str) -> String {
        format!("slot-content-{slot}-{}", self.source_trait.as_deref().unwrap_or("__default__"))
    }
}

/// A shared empty per-trait content map for contexts without `@trait` support.
pub fn empty_trait_content() -> &'static ValueMap {
    use orbital_core_base::sync::OnceLock;
    static EMPTY: OnceLock<ValueMap> = OnceLock::new();
    EMPTY.get_or_init(ValueMap::default)
}

/// Map an `@almadar/ui` spacing token (`none`..`2xl`) to egui pixels.
pub fn gap_to_px(gap: &str) -> f32 {
    match gap {
        "none" => 0.0,
        "xs" => 4.0,
        "sm" => 8.0,
        "md" => 12.0,
        "lg" => 16.0,
        "xl" => 24.0,
        "2xl" => 32.0,
        _ => 12.0,
    }
}

/// Extract a string property from pattern config
pub fn get_string(props: &Value, key: &str) -> Option<String> {
    props
        .as_object()
        .and_then(|o| o.get(key))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

/// Extract a string with default value
pub fn get_string_or(props: &Value, key: &str, default: &str) -> String {
    get_string(props, key).unwrap_or_else(|| default.to_string())
}

/// Extract a boolean property
pub fn get_bool(props: &Value, key: &str) -> Option<bool> {
    props
        .as_object()
        .and_then(|o| o.get(key))
        .and_then(|v| v.as_bool())
}

/// Extract a boolean with default
pub fn get_bool_or(props: &Value, key: &str, default: bool) -> bool {
    get_bool(props, key).unwrap_or(default)
}

/// Extract a number property
pub fn get_number(props: &Value, key: &str) -> Option<f64> {
    props
        .as_object()
        .and_then(|o| o.get(key))
        .and_then(|v| v.as_number())
}

/// Extract a number with default
pub fn get_number_or(props: &Value, key: &str, default: f64) -> f64 {
    get_number(props, key).unwrap_or(default)
}

/// Extract an array of strings
pub fn get_string_array(props: &Value, key: &str) -> Vec<String> {
    props
        .as_object()
        .and_then(|o| o.get(key))
        .and_then(|v| v.as_list())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default()
}

/// Extract an array of values
pub fn get_array(props: &Value, key: &str) -> Vec<Value> {
    props
        .as_object()
        .and_then(|o| o.get(key))
        .and_then(|v| v.as_list())
        .map(|list| list.to_vec())
        .unwrap_or_default()
}

/// The explicit-rows fallback every backend shares: `rows` → `items` → `data`.
/// One owner for the precedence so egui / dioxus / terminal never drift.
pub fn get_explicit_rows(props: &Value) -> Vec<Value> {
    let mut r = get_array(props, "rows");
    if r.is_empty() {
        r = get_array(props, "items");
    }
    if r.is_empty() {
        r = get_array(props, "data");
    }
    r
}

/// `props` with every row-set marker replaced by the rows `resolve` answers for it, in the reference's order
/// (`resolve` is the kernel's one resolver: [`crate::client::ClientCore::resolve_rows`]). A reference that cannot be
/// resolved is replaced by an empty list, never by a stale copy.
pub fn resolve_row_set_markers(
    props: &Value,
    resolve: &dyn Fn(
        &orbital_core_base::row_set::RowSetRef,
    ) -> Result<crate::row_query::RowPage, String>,
) -> Value {
    resolved_markers(props, resolve).unwrap_or_else(|| props.clone())
}

/// [`resolve_row_set_markers`]'s walk: `None` when `props` holds no marker, so an unchanged subtree keeps its
/// allocation and a renderer can tell its content did not change.
fn resolved_markers(
    props: &Value,
    resolve: &dyn Fn(&orbital_core_base::row_set::RowSetRef) -> Result<crate::row_query::RowPage, String>,
) -> Option<Value> {
    if let Some(reference) = crate::row_query::as_row_set_marker(props) {
        return Some(Value::array(resolve(&reference).map(|page| page.rows).unwrap_or_default()));
    }
    match props {
        Value::Array(items) => {
            let changed: Vec<(usize, Value)> = items
                .view()
                .iter()
                .enumerate()
                .filter_map(|(i, item)| resolved_markers(&item, resolve).map(|v| (i, v)))
                .collect();
            if changed.is_empty() {
                return None;
            }
            let mut out: Vec<Value> = items.view().to_vec();
            for (i, v) in changed {
                out[i] = v;
            }
            Some(Value::array(out))
        }
        Value::Object(map) => {
            let changed: Vec<(usize, Value)> = map
                .values()
                .enumerate()
                .filter_map(|(i, v)| resolved_markers(v, resolve).map(|v| (i, v)))
                .collect();
            if changed.is_empty() {
                return None;
            }
            let mut out = (**map).clone();
            for (i, v) in changed {
                if let Some((_, slot)) = out.get_index_mut(i) {
                    *slot = v;
                }
            }
            Some(Value::Object(out.into()))
        }
        _ => None,
    }
}

fn inline_entity_rows(entity: &Value) -> Option<Vec<Value>> {
    match entity {
        Value::Array(rows) => Some(rows.view().to_vec()),
        Value::Object(_) => Some(vec![entity.clone()]),
        _ => None,
    }
}

/// HashMap-backed variant of [`get_entity_rows`] for backends whose render view
/// holds the entity cache as a plain map (the Dioxus backend's `DioxusView`).
/// Identical precedence: inline `entity` row or array → cache lookup by type name.
pub fn get_entity_rows_from(props: &Value, entities: &HashMap<String, Vec<Arc<Value>>>) -> Vec<Value> {
    if let Some(obj) = props.as_object() {
        if let Some(rows) = obj.get("entity").and_then(inline_entity_rows) {
            return rows;
        }
        match obj.get("entity") {
            Some(Value::String(entity)) if !entity.is_empty() => {
                if let Some(cached) = entities.get(entity.as_str()) {
                    if !cached.is_empty() {
                        return cached.iter().map(|row| (**row).clone()).collect();
                    }
                }
            }
            _ => {}
        }
    }
    Vec::new()
}

/// Resolve the row collection for a data pattern (`data-grid`/`table-view`/`entity-*`).
///
/// The `entity` prop is a resolved binding (the kernel runs every effect through
/// `BindingContext::resolve_value`), so it arrives as: (a) an inline array — the loaded
/// collection (`@payload.data`, `@entity.items`, …) → use it directly; or (b) a type-name
/// string → read the fetch cache by type. A single resolved row is one collection item.
/// The patterns declare no other row prop.
/// One owner for "where do a table's rows come from", instead of inlining it per renderer.
pub fn get_entity_rows(props: &Value, ctx: &RenderContext<'_>) -> Vec<Value> {
    if let Some(obj) = props.as_object() {
        if let Some(rows) = obj.get("entity").and_then(inline_entity_rows) {
            return rows;
        }
        match obj.get("entity") {
            Some(Value::String(entity)) if !entity.is_empty() => {
                if let Some(cached) = ctx.entity_data(entity) {
                    if !cached.is_empty() {
                        return cached.iter().map(|row| (**row).clone()).collect();
                    }
                }
            }
            _ => {}
        }
    }
    Vec::new()
}

/// Resolve a dotted/bracket path (`a.b`, `items[0].id`) against a [`Value`],
/// mirroring the kernel's `@param(.field|[i])*` binding grammar. Returns `None`
/// if any segment misses — callers substitute `Value::Null` so an unresolved
/// row binding renders as the field's empty state rather than the raw token.
fn get_path(v: &Value, path: &str) -> Option<Value> {
    let mut cur = v;
    let segments: Vec<_> = orbital_core_base::value::split_path(path);
    let last = segments.len().saturating_sub(1);
    for (position, seg) in segments.iter().enumerate() {
        let seg = seg.as_ref();
        let (name, idx) = match seg.find('[') {
            Some(i) if seg.ends_with(']') => {
                (&seg[..i], seg[i + 1..seg.len() - 1].parse::<usize>().ok())
            }
            _ => (seg, None),
        };
        cur = cur.as_object().and_then(|o| o.get(name))?;
        if let Some(i) = idx {
            let list = cur.as_list()?;
            match list.as_boxed() {
                Some(items) => cur = items.get(i)?,
                None => return (position == last).then(|| list.get(i).map(|item| item.into_owned())).flatten(),
            }
        }
    }
    Some(cur.clone())
}

/// A childless `stack`/`vstack`/`hstack` with no `className` and no `style` is the authors'
/// "render nothing" idiom: painted, it would still consume the parent's gap. Stacks that
/// carry a class or style stay (they can be spacers). Every host skips such a child.
pub fn is_empty_layout_node(spec: &Value) -> bool {
    let Some(node) = spec.as_object() else {
        return false;
    };
    if !matches!(
        node.get("type").and_then(|v| v.as_str()),
        Some("stack" | "vstack" | "hstack")
    ) {
        return false;
    }
    let props = node
        .get("props")
        .and_then(|v| v.as_object())
        .unwrap_or(node);
    let children = if node.get("props").is_some_and(|p| p.as_object().is_some()) {
        props.get("children")
    } else {
        node.get("children")
    };
    !props.contains_key("className")
        && !props.contains_key("style")
        && match children {
            None | Some(Value::Null) => true,
            Some(Value::Array(items)) => items.is_empty(),
            Some(_) => false,
        }
}

/// A `renderItem` lambda `["fn", "<param>" | ["<param>", "<indexParam>"], <body>]`.
pub struct RenderItemLambda<'a> {
    params: Vec<String>,
    body: &'a Value,
}

/// Parse a renderItem lambda carried by the render-ui spec. `None` for any other shape
/// (the caller then falls back to its field-dump rendering). Shared by every backend.
pub fn render_item_lambda(ri: &Value) -> Option<RenderItemLambda<'_>> {
    let arr = ri.as_boxed_list()?;
    if arr.len() < 3 || arr.first().and_then(|v| v.as_str()) != Some("fn") {
        return None;
    }
    let params: Vec<String> = match &arr[1] {
        Value::String(s) => vec![s.to_string()],
        Value::Array(list) => list
            .view()
            .iter()
            .map(|p| p.as_str().map(str::to_string))
            .collect::<Option<Vec<_>>>()?,
        _ => return None,
    };
    if params.is_empty() || params.len() > 2 {
        return None;
    }
    Some(RenderItemLambda {
        params,
        body: &arr[2],
    })
}

impl RenderItemLambda<'_> {
    /// The lambda body for `item` at `index`: param bindings and operator calls are evaluated by the
    /// kernel evaluator. What reads `@entity` or the locale comes back, outermost first, as a
    /// `$renderBinding` marker with the row written in as data.
    pub fn apply(&self, item: &Value, index: usize) -> Result<Value, String> {
        let index_value = Value::Int(index as i64);
        let mut row = vec![(self.params[0].as_str(), item)];
        if let Some(index_param) = self.params.get(1) {
            row.push((index_param.as_str(), &index_value));
        }
        let mut builder = BindingContextBuilder::new();
        for (name, value) in &row {
            builder = builder.local(name, (*value).clone());
        }
        self.eval_node(self.body, &builder.build(), &row)
    }

    fn mentions_param(&self, s: &str) -> bool {
        let Some(rest) = s.strip_prefix('@') else {
            return false;
        };
        let name = rest.split(['.', '[']).next().unwrap_or(rest);
        self.params.iter().any(|p| p == name)
    }

    fn eval_node(&self, node: &Value, ctx: &BindingContext, row: &[(&str, &Value)]) -> Result<Value, String> {
        match node {
            Value::String(_) if needs_render_context(node) => render_marker(node.clone(), row),
            Value::String(s) if self.mentions_param(s) => eval_row_expr(node, ctx),
            _ if is_authored_lambda(node) => Ok(node.clone()),
            Value::Array(items) => {
                if is_row_call(node) {
                    return if needs_render_context(node) {
                        render_marker(node.clone(), row)
                    } else {
                        eval_row_expr(node, ctx)
                    };
                }
                Ok(Value::array(
                    items
                        .view()
                        .iter()
                        .map(|v| self.eval_node(&v, ctx, row))
                        .collect::<Result<Vec<_>, _>>()?,
                ))
            }
            Value::Object(obj) => {
                if let Some(expression) = marker_expression(node) {
                    return render_marker(expression.clone(), row);
                }
                let mut out = ValueMap::with_capacity_and_hasher(obj.len(), Default::default());
                for (k, v) in obj {
                    out.insert(k.clone(), self.eval_node(v, ctx, row)?);
                }
                Ok(Value::object(out))
            }
            other => Ok(other.clone()),
        }
    }
}

const RENDER_BINDING_KEY: &str = "$renderBinding";

fn is_row_call(node: &Value) -> bool {
    SExpression::try_from(node.clone())
        .ok()
        .and_then(|e| recognized_call_head(&e).map(|head| head != "fn"))
        .unwrap_or(false)
}

/// A `["fn", params, body]` in a prop position: the renderer's own render prop, applied later.
fn is_authored_lambda(node: &Value) -> bool {
    node.as_boxed_list().is_some_and(|arr| {
        arr.len() == 3
            && arr.first().and_then(|v| v.as_str()) == Some("fn")
            && matches!(arr[2], Value::Object(_) | Value::Array(_))
    })
}

fn marker_expression(node: &Value) -> Option<&Value> {
    let fields = node.as_object()?;
    matches!(fields.get(RENDER_BINDING_KEY), Some(Value::Bool(true)))
        .then(|| fields.get("expression"))
        .flatten()
}

/// Whether `node` reads `@entity`, `@locale` or `i18n/t`, none of which a row evaluation holds.
fn needs_render_context(node: &Value) -> bool {
    match node {
        Value::String(s) => {
            let s: &str = s.as_str();
            s == "@locale"
                || s.starts_with("@locale.")
                || s.match_indices("@entity").any(|(at, token)| {
                    matches!(s[at + token.len()..].chars().next(), None | Some('.' | '[' | ']'))
                })
        }
        Value::Array(items) => {
            items.view().iter().next().is_some_and(|head| head.as_str() == Some("i18n/t"))
                || items.view().iter().any(|v| needs_render_context(&v))
        }
        Value::Object(fields) => fields.iter().any(|(_, v)| needs_render_context(v)),
        _ => false,
    }
}

fn render_marker(expression: Value, row: &[(&str, &Value)]) -> Result<Value, String> {
    let mut out = ValueMap::default();
    out.insert(RENDER_BINDING_KEY.into(), Value::Bool(true));
    out.insert("expression".into(), write_row(&expression, row)?);
    Ok(Value::object(out))
}

/// `node` with the row's bindings replaced by their values, quoted wherever the evaluator would
/// otherwise read them as code.
fn write_row(node: &Value, row: &[(&str, &Value)]) -> Result<Value, String> {
    match node {
        Value::String(s) => {
            let Some(rest) = s.as_str().strip_prefix('@') else {
                return Ok(node.clone());
            };
            let (name, path) = match rest.split_once('.') {
                Some((name, path)) => (name, Some(path)),
                None => (rest, None),
            };
            let Some((_, value)) = row.iter().find(|(param, _)| *param == name) else {
                return Ok(node.clone());
            };
            let value = match path {
                Some(path) => get_path(value, path).unwrap_or(Value::Null),
                None => (*value).clone(),
            };
            let is_code = match &value {
                Value::Array(_) | Value::Object(_) => true,
                Value::String(text) => text.as_str().contains('@'),
                _ => false,
            };
            if !is_code {
                return Ok(value);
            }
            let data = SExpression::try_from(value).map_err(|error| error.to_string())?;
            Ok(Value::array(vec![
                Value::string(QUOTE_HEAD.to_string()),
                Value::string(encode_quote_body(&data)),
            ]))
        }
        _ if is_authored_lambda(node) => Ok(node.clone()),
        Value::Array(items) => {
            let is_call = is_row_call(node);
            Ok(Value::array(
                items
                    .view()
                    .iter()
                    .map(|v| match v.as_boxed_list() {
                        Some(lambda) if is_call && is_authored_lambda(&v) => {
                            let shadowed = |name: &str| match &lambda[1] {
                                Value::Array(params) => params.view().iter().any(|p| p.as_str() == Some(name)),
                                param => param.as_str() == Some(name),
                            };
                            let visible: Vec<_> =
                                row.iter().copied().filter(|(name, _)| !shadowed(name)).collect();
                            Ok(Value::array(vec![
                                lambda[0].clone(),
                                lambda[1].clone(),
                                write_row(&lambda[2], &visible)?,
                            ]))
                        }
                        _ => write_row(&v, row),
                    })
                    .collect::<Result<Vec<_>, String>>()?,
            ))
        }
        Value::Object(fields) => {
            let mut out = ValueMap::with_capacity_and_hasher(fields.len(), Default::default());
            for (k, v) in fields {
                out.insert(k.clone(), write_row(v, row)?);
            }
            Ok(Value::object(out))
        }
        other => Ok(other.clone()),
    }
}

fn eval_row_expr(node: &Value, ctx: &BindingContext) -> Result<Value, String> {
    let expr = SExpression::try_from(node.clone()).map_err(|error| error.to_string())?;
    Evaluator::new()
        .evaluate(&expr, ctx)
        .map_err(|error| format!("row expression {node:?}: {error}"))
}

/// Bind a row action's authored lambda to the same evaluator used by the kernel.
pub fn evaluate_row_action_lambda(
    lambda: &Value,
    row: &Value,
    user: Option<&Value>,
    entity: Option<&Value>,
    config: Option<&Value>,
) -> Result<Value, String> {
    let lambda = SExpression::try_from(lambda.clone()).map_err(|error| error.to_string())?;
    let RowLambda { param, body } = parse_row_lambda(&lambda).map_err(|error| error.to_string())?;
    let anonymous = orbital_core_base::viewer::ANONYMOUS;
    let default_user = Value::object(
        [
            ("id".into(), Value::string(anonymous)),
            ("role".into(), Value::string(anonymous)),
        ]
        .into_iter()
        .collect::<ValueMap>(),
    );
    let mut builder = BindingContextBuilder::new()
        .local(&param, row.clone())
        .user(user.unwrap_or(&default_user).clone());
    if let Some(entity) = entity {
        builder = builder.entity(entity.clone());
    }
    if let Some(config) = config {
        builder = builder.config(config.clone());
    }
    Evaluator::new()
        .evaluate(&body, &builder.build())
        .map_err(|error| error.to_string())
}

/// What a row action's lambda may read besides its row: the viewer (anonymous when absent) and the host's `@entity` / `@config`.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct RowActionBindings {
    #[serde(default)]
    pub user: Option<Value>,
    #[serde(default)]
    pub entity: Option<Value>,
    #[serde(default)]
    pub config: Option<Value>,
}

impl RowActionBindings {
    fn evaluate(&self, lambda: &Value, row: &Value) -> Result<Value, String> {
        evaluate_row_action_lambda(lambda, row, self.user.as_ref(), self.entity.as_ref(), self.config.as_ref())
    }
}

/// Resolve a row action destination through the same evaluator as its condition and payload.
pub fn row_action_route(
    action: &Value,
    row: &Value,
    bindings: &RowActionBindings,
) -> Result<Option<String>, String> {
    let Some(destination) = action.get("navigatesTo") else {
        return Ok(None);
    };
    if matches!(destination, Value::Null) {
        return Ok(None);
    }
    let value = if let Some(route) = destination.as_str() {
        Value::string(parse_route_literal(route).map_err(|error| error.to_string())?)
    } else {
        bindings.evaluate(destination, row)?
    };
    value
        .as_str()
        .map(|route| Some(route.to_string()))
        .ok_or_else(|| "row action navigatesTo must evaluate to a string".to_string())
}

/// A malformed or failing authored condition is never treated as permission to show an action.
pub fn row_action_is_shown(action: &Value, row: &Value, bindings: &RowActionBindings) -> bool {
    let Some(when) = action.get("when") else {
        return true;
    };
    matches!(bindings.evaluate(when, row), Ok(Value::Bool(true)))
}

/// The event payload every row action emits, including its authored payload fields.
pub fn row_action_payload(
    action: &Value,
    row: &Value,
    bindings: &RowActionBindings,
) -> Result<Value, String> {
    let mut fields = ValueMap::default();
    if let Some(id) = row.get("id") {
        fields.insert("id".into(), id.clone());
    }
    fields.insert("row".into(), row.clone());
    if let Some(declared) = action.get("payload") {
        let Value::Object(extra) = bindings.evaluate(declared, row)
            .map_err(|error| format!("row action payload: {error}"))?
        else {
            return Err("row action payload must evaluate to an object".into());
        };
        for (key, value) in extra.iter() {
            fields.insert(key.clone(), value.clone());
        }
    }
    Ok(Value::Object(fields.into()))
}

/// Apply a `data-list` / `data-grid` `renderItem` lambda to every row: bind the
/// lambda's row param to each row (structural substitution) and render the
/// resulting child spec through the backend recursion hook. Returns `true` when
/// a renderItem was present and rendered, so the caller can skip its field-dump
/// fallback; `false` when there is no usable renderItem (caller falls back).
pub fn render_item_children(
    ui_ptr: *mut (),
    props: &Value,
    rows: &[Value],
    ctx: &mut RenderContext<'_>,
) -> bool {
    let Some(render) = ctx.child_render else {
        return false;
    };
    let Some(ri) = props.as_object().and_then(|o| o.get("renderItem")) else {
        return false;
    };
    let Some(lambda) = render_item_lambda(ri) else {
        return false;
    };
    for (index, row) in rows.iter().enumerate() {
        match lambda.apply(row, index) {
            Ok(child) => render(ui_ptr, &child, ctx),
            Err(error) => tracing::error!(target: "almadar::client", %error, "a row was not painted"),
        }
    }
    true
}

/// Derive column-spec objects (`{"key":…, "label":…}`) for data-grid / table-view.
/// Resolution order: (a) `props["columns"]`; (b) `props["fields"]` (string or object
/// items); (c) the first non-empty row's object keys (skipping "id"). This is what stops
/// app tables rendering "No columns" when the `.orb` supplies `fields`, not `columns` —
/// the returned objects expose `key`/`label` so existing render loops work unchanged.
pub fn get_columns(props: &Value, rows: &[Value]) -> Vec<Value> {
    let spec = |key: &str, label: &str| -> Value {
        let mut o = ValueMap::default();
        o.insert("key".into(), Value::string(key.to_string()));
        o.insert("label".into(), Value::string(label.to_string()));
        Value::object(o)
    };
    let from_arr = |arr: &[Value]| -> Vec<Value> {
        arr.iter()
            .filter_map(|c| {
                if let Some(s) = c.as_str() {
                    return Some(spec(s, &humanize_field_name(s)));
                }
                let o = c.as_object()?;
                let key = o
                    .get("key")
                    .or_else(|| o.get("field"))
                    .or_else(|| o.get("name"))
                    .and_then(|v| v.as_str())?;
                let label = o
                    .get("label")
                    .or_else(|| o.get("header"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| humanize_field_name(key));
                Some(spec(key, &label))
            })
            .collect()
    };
    for spec_key in ["columns", "fields"] {
        let arr = get_array(props, spec_key);
        if !arr.is_empty() {
            let cols = from_arr(&arr);
            if !cols.is_empty() {
                return cols;
            }
        }
    }
    for row in rows {
        if let Some(obj) = row.as_object() {
            let cols: Vec<Value> = obj
                .keys()
                .filter(|k| k.as_str() != "id")
                .map(|k| spec(k, &humanize_field_name(k)))
                .collect();
            if !cols.is_empty() {
                return cols;
            }
        }
    }
    Vec::new()
}

/// Action button definition extracted from pattern config
#[derive(Debug, Clone)]
pub struct ActionButton {
    /// Button label
    pub label: String,
    /// Event to fire on click
    pub event: String,
    /// Optional icon
    pub icon: Option<String>,
    /// Whether button is primary styled
    pub primary: bool,
    /// Whether button is danger styled
    pub danger: bool,
}

impl ActionButton {
    /// Create from a Value object
    pub fn from_value(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        let label = obj.get("label")?.as_str()?;
        let event = obj.get("event")?.as_str()?;

        Some(Self {
            label: label.to_string(),
            event: event.to_string(),
            icon: obj
                .get("icon")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            primary: obj
                .get("primary")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            danger: obj.get("danger").and_then(|v| v.as_bool()).unwrap_or(false),
        })
    }
}

/// Extract action buttons from pattern config
pub fn get_actions(props: &Value, key: &str) -> Vec<ActionButton> {
    props
        .as_object()
        .and_then(|o| o.get(key))
        .and_then(|v| v.as_list())
        .map(|arr| arr.iter().filter_map(|v| ActionButton::from_value(&v)).collect())
        .unwrap_or_default()
}

/// Form field definition extracted from pattern config
#[derive(Debug, Clone)]
pub struct FormField {
    /// Field name (maps to entity property)
    pub name: String,
    /// Display label
    pub label: String,
    /// Field type (string, number, boolean, enum, etc.)
    pub field_type: String,
    /// Whether field is required
    pub required: bool,
    /// Placeholder text
    pub placeholder: Option<String>,
    /// For enum types, the available options
    pub options: Vec<String>,
    /// Default value
    pub default: Option<Value>,
}

impl FormField {
    /// Create from a Value object
    pub fn from_value(value: &Value) -> Option<Self> {
        // A bare field name (render-ui emits `fields: ["name", ...]`) — no type
        // metadata, so default to a text input.
        if let Some(name) = value.as_str() {
            return Some(Self {
                name: name.to_string(),
                label: humanize_field_name(name),
                field_type: "string".to_string(),
                required: false,
                placeholder: None,
                options: Vec::new(),
                default: None,
            });
        }
        let obj = value.as_object()?;
        let name = obj.get("name")?.as_str()?;

        Some(Self {
            name: name.to_string(),
            label: obj
                .get("label")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| humanize_field_name(name)),
            field_type: obj
                .get("type")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| "string".to_string()),
            required: obj
                .get("required")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            placeholder: obj
                .get("placeholder")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            options: obj
                .get("options")
                .or_else(|| obj.get("values"))
                .and_then(|v| v.as_list())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default(),
            default: obj.get("default").cloned(),
        })
    }
}

/// Extract form fields from pattern config
pub fn get_fields(props: &Value, key: &str) -> Vec<FormField> {
    props
        .as_object()
        .and_then(|o| o.get(key))
        .and_then(|v| v.as_list())
        .map(|arr| arr.iter().filter_map(|v| FormField::from_value(&v)).collect())
        .unwrap_or_default()
}

/// A HUD stat definition (`{source, field}` resolved against the entity cache).
/// Shared by the egui and Dioxus `game-hud` renderers — hoisted from
/// `rendering/game.rs` so both paint backends walk one schema.
#[derive(Debug, Clone)]
pub struct HudStat {
    pub source: String,
    pub field: String,
}

impl HudStat {
    pub fn from_value(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        Some(Self {
            source: obj.get("source")?.as_str()?.to_string(),
            field: obj.get("field")?.as_str()?.to_string(),
        })
    }
}

/// Extract HUD stats from pattern config, supporting `stats`, `items` and `elements` keys.
pub fn get_hud_stats(props: &Value) -> Vec<HudStat> {
    let mut stats = Vec::new();

    for key in ["stats", "items", "elements"] {
        for value in get_array(props, key) {
            if let Some(stat) = HudStat::from_value(&value) {
                stats.push(stat);
            } else if key == "elements" {
                // Support simple { type, bind } schema-style elements.
                if let Some(obj) = value.as_object() {
                    if let (Some(bind), Some(_ty)) =
                        (obj.get("bind").and_then(|v| v.as_str()), obj.get("type"))
                    {
                        let parts: Vec<&str> = bind.split('.').collect();
                        if parts.len() == 2 {
                            stats.push(HudStat {
                                source: parts[0].to_string(),
                                field: parts[1].to_string(),
                            });
                        }
                    }
                }
            }
        }
    }

    stats
}

/// Convert a field name to human-readable label
/// e.g., "firstName" -> "First Name", "user_email" -> "User Email"
pub fn humanize_field_name(name: &str) -> String {
    let mut result = String::new();
    let mut prev_lower = false;
    let mut after_separator = false;

    for (i, c) in name.chars().enumerate() {
        if c == '_' || c == '-' {
            result.push(' ');
            prev_lower = false;
            after_separator = true;
        } else if c.is_uppercase() && prev_lower {
            result.push(' ');
            result.push(c);
            prev_lower = false;
            after_separator = false;
        } else if i == 0 || after_separator {
            result.push(c.to_ascii_uppercase());
            prev_lower = c.is_lowercase();
            after_separator = false;
        } else {
            result.push(c);
            prev_lower = c.is_lowercase();
            after_separator = false;
        }
    }

    result
}

/// Extract value from entity by field name
pub fn get_entity_field(entity: &Value, field: &str) -> Option<Value> {
    entity.as_object().and_then(|o| o.get(field)).cloned()
}

/// Format a value for display
pub fn format_value(value: &Value) -> String {
    match value {
        Value::Null => "-".to_string(),
        Value::Bool(b) => if *b { "Yes" } else { "No" }.to_string(),
        Value::Number(n) => {
            if n.fract() == 0.0 {
                format!("{}", *n as i64)
            } else {
                format!("{:.2}", n)
            }
        }
        Value::Int(i) => i.to_string(),
        Value::Bytes(b) => format!("[{} bytes]", b.len()),
        Value::String(s) => s.clone().into_inner(),
        Value::Array(arr) => format!("[{} items]", arr.len()),
        Value::Object(obj) => format!("{{{} fields}}", obj.len()),
        Value::Lambda(l) => format!("[lambda({} params)]", l.params.len()),
        Value::Sealed(sealed) => format!("{{{} fields}}", sealed.fields().len()),
        Value::Blob(blob) => format!("[blob {}]", blob.id()),
    }
}

/// Inject entity data into pattern props
///
/// Used after receiving server response to populate render-ui patterns
/// with fetched entity data.
pub fn inject_entity_data(pattern: &mut Value, entity_type: &str, data: &[Value]) {
    if let Some(obj) = pattern.as_object_mut() {
        // Check if this pattern references the entity type
        if let Some(pattern_entity) = obj.get("entity").and_then(|v| v.as_str()) {
            if pattern_entity == entity_type {
                obj.insert("data".into(), Value::array(data.to_vec()));
            }
        }
    }
}

/// Convert serde_json::Value to crate::Value
pub fn from_json(json: serde_json::Value) -> Value {
    match json {
        serde_json::Value::Null => Value::Null,
        serde_json::Value::Bool(b) => Value::Bool(b),
        serde_json::Value::Number(n) => match n.as_i64() {
            Some(whole) => Value::Int(whole),
            None => Value::Number(n.as_f64().unwrap_or(0.0)),
        },
        serde_json::Value::String(s) => Value::string(s),
        serde_json::Value::Array(arr) => Value::Array(arr.into_iter().map(from_json).collect()),
        serde_json::Value::Object(obj) => Value::Object(
            obj.into_iter()
                .map(|(k, v)| (k.into(), from_json(v)))
                .collect(),
        ),
    }
}

/// Convert crate::Value to serde_json::Value
pub fn to_json(value: &Value) -> serde_json::Value {
    match value {
        Value::Null => serde_json::Value::Null,
        Value::Bool(b) => serde_json::Value::Bool(*b),
        Value::Number(n)
            if n.is_finite() && n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_991.0 =>
        {
            if *n >= 0.0 {
                serde_json::Value::Number(serde_json::Number::from(*n as u64))
            } else {
                serde_json::Value::Number(serde_json::Number::from(*n as i64))
            }
        }
        Value::Number(n) => serde_json::json!(*n),
        Value::Int(i) => serde_json::json!(*i),
        Value::Bytes(_) | Value::Blob(_) => orbital_core_base::json_value::value_to_json(value),
        Value::String(s) => serde_json::Value::String(s.clone().into_inner()),
        Value::Array(arr) => serde_json::Value::Array(arr.view().iter().map(|item| to_json(&item)).collect()),
        Value::Object(obj) => serde_json::Value::Object(
            obj.iter()
                .map(|(k, v)| (k.to_string(), to_json(v)))
                .collect(),
        ),
        Value::Sealed(sealed) => serde_json::Value::Object(
            sealed
                .fields()
                .iter()
                .map(|(k, v)| (k.to_string(), to_json(v)))
                .collect(),
        ),
        Value::Lambda(l) => {
            // Lambdas can't be serialized to JSON, represent as a string
            serde_json::Value::String(format!("[lambda({} params)]", l.params.len()))
        }
    }
}

/// Map a Lucide/Feather icon name to a legible Unicode glyph renderable by egui's
/// default font. Unknown names fall back to "•" instead of rendering as tofu (□).
pub fn icon_name_to_glyph(name: &str) -> &'static str {
    match name {
        "check" | "check-circle" | "check-square" | "success" => "✓",
        "x" | "x-circle" | "close" | "error" => "✕",
        "alert-triangle" | "warning" | "alert" | "shield-alert" => "⚠",
        "alert-octagon" => "⛔",
        "info" | "help-circle" => "ℹ",
        "shield" | "shield-check" | "lock" | "github" => "◆",
        "zap" | "lightning" => "⚡",
        "search" | "file-search" => "⌕",
        "home" => "⌂",
        "arrow-right" | "external-link" | "trending-up" | "share" => "↗",
        "arrow-left" | "trending-down" => "↙",
        "chevron-right" => "›",
        "chevron-left" => "‹",
        "chevron-up" => "↑",
        "chevron-down" => "↓",
        "repeat" | "refresh-ccw" | "history" | "rotate-cw" | "rotate-ccw" => "↺",
        "user" | "eye" | "bell" | "brain" | "gauge" | "life-buoy" => "◎",
        "user-plus" | "users" => "⊞",
        "mail" | "inbox" => "✉",
        "send" => "➤",
        "message-circle" | "message-square" => "◉",
        "megaphone" | "rss" | "video" | "monitor" | "camera" => "▶",
        "phone" => "☏",
        "file" | "file-text" | "file-signature" | "paperclip" | "copy" | "clipboard"
        | "clipboard-list" | "clipboard-check" | "layers" => "≡",
        "folder" => "▷",
        "list" | "list-ordered" | "list-checks" | "list-todo" | "book" | "book-open" => "☰",
        "database" | "server" | "hard-drive" | "cpu" | "save" | "download" | "image"
        | "package" | "truck" | "warehouse" | "ticket" | "printer" | "qr-code" | "id-card"
        | "briefcase" | "store" => "▣",
        "shopping-cart" | "shopping-bag" => "⊠",
        "clock" | "calendar" | "calendar-check" | "calendar-clock" | "calendar-range" => "⏱",
        "settings" | "gear" | "sliders" => "⚙",
        "layout-dashboard" | "layout-grid" | "layout-rows" | "kanban-square" => "▦",
        "map" | "map-pin" | "location" | "tag" | "bookmark" => "▾",
        "link" | "git-branch" | "git-pull-request" => "↱",
        "git-compare" => "↔",
        "terminal" => ">",
        "hash" => "#",
        "star" | "sparkles" => "★",
        "heart" => "♥",
        "flag" => "⚑",
        "credit-card" | "wallet" | "dollar-sign" | "receipt" => "$",
        "scale" => "⚖",
        "plus" | "plus-circle" | "add" => "+",
        "minus" => "−",
        "edit" | "pencil" => "✎",
        "trash-2" | "trash" => "✗",
        "crosshair" | "target" => "⊕",
        "rocket" => "↑",
        "pie-chart" | "bar-chart-2" => "◑",
        "wrench" | "tool" | "hammer" | "utensils" => "✦",
        "graduation-cap" | "chef-hat" | "hard-hat" => "▲",
        _ => "•",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbital_core_base::json_value::from_json_str;

    /// Helper to create Value from JSON literal
    fn json_value(s: &str) -> Value {
        let json: serde_json::Value = from_json_str(s).unwrap();
        from_json(json)
    }

    fn slot_content(source: Option<&str>, props: &str) -> SlotContent {
        SlotContent { pattern: "canvas".into(), props: json_value(props), entity: None, source_trait: source.map(str::to_string) }
    }

    /// G-ORBITAL-SHELL-RUST-069: a slot entry's identity is its slot and the trait that rendered it (the web's
    /// `slot-content-{slot}-{source}`), so a renderer keyed by it gives another page's trait a fresh subtree.
    #[test]
    fn a_slot_entry_from_another_trait_has_another_key() {
        let library = slot_content(Some("LibraryPageSurface"), r#"{"drawables":[]}"#);
        let prep = slot_content(Some("PrepPageSurface"), r#"{"drawables":[]}"#);
        assert_eq!(library.key("main"), "slot-content-main-LibraryPageSurface");
        assert_ne!(library.key("main"), prep.key("main"));
        assert_ne!(library.key("main"), library.key("floating"));
        assert_eq!(slot_content(None, "{}").key("main"), "slot-content-main-__default__");
    }

    #[test]
    fn control_the_same_trait_repainting_keeps_its_key() {
        let before = slot_content(Some("LibraryPageSurface"), r#"{"drawables":[]}"#);
        let after = slot_content(Some("LibraryPageSurface"), r#"{"drawables":[{"id":"x"}]}"#);
        assert_eq!(before.key("main"), after.key("main"));
    }

    #[test]
    fn empty_layout_node_matches_only_bare_childless_stacks() {
        for spec in [
            r#"{"type":"stack","children":[],"gap":"none"}"#,
            r#"{"type":"vstack"}"#,
            r#"{"type":"hstack","children":null}"#,
            r#"{"type":"stack","props":{"children":[]}}"#,
        ] {
            assert!(is_empty_layout_node(&json_value(spec)), "{spec}");
        }
        for spec in [
            r#"{"type":"stack","children":[],"className":"h-4"}"#,
            r#"{"type":"stack","children":[],"style":{"height":4}}"#,
            r#"{"type":"stack","children":[{"type":"icon"}]}"#,
            r#"{"type":"stack","props":{"children":[],"className":"x"}}"#,
            r#"{"type":"typography","children":[]}"#,
            r#""stack""#,
        ] {
            assert!(!is_empty_layout_node(&json_value(spec)), "{spec}");
        }
    }

    #[test]
    fn render_item_lambda_evaluates_two_param_body_with_kernel_operators() {
        let ri = json_value(
            r#"["fn",["col","colIndex"],{"type":"typography","content":["if",["==",["array/len",[]],0],"@col.label",["array/nth",[],"@colIndex"]],"badge":"@col.count"}]"#,
        );
        let lambda = render_item_lambda(&ri).expect("two-param lambda parses");
        let col = json_value(r#"{"label":"Todo","count":3}"#);
        let out = lambda.apply(&col, 1).unwrap();
        assert_eq!(out.get("content").and_then(|v| v.as_str()), Some("Todo"));
        assert_eq!(out.get("badge").and_then(|v| v.as_int()), Some(3));
    }

    #[test]
    fn render_item_lambda_binds_the_index_param_and_single_param_form() {
        let labels = json_value(
            r#"["fn",["col","colIndex"],{"first":["==","@colIndex",0],"second":["==","@colIndex",1]}]"#,
        );
        let out = render_item_lambda(&labels)
            .unwrap()
            .apply(&json_value("{}"), 1)
            .unwrap();
        assert_eq!(out.get("first"), Some(&Value::Bool(false)));
        assert_eq!(out.get("second"), Some(&Value::Bool(true)));

        let single = json_value(r#"["fn","item",{"type":"typography","content":"@item.name"}]"#);
        let out = render_item_lambda(&single)
            .unwrap()
            .apply(&json_value(r#"{"name":"x"}"#), 0)
            .unwrap();
        assert_eq!(out.get("content").and_then(|v| v.as_str()), Some("x"));
        assert!(render_item_lambda(&json_value(r#"["fn",[],{"type":"x"}]"#)).is_none());
        assert!(render_item_lambda(&json_value(r#"["not-fn","item",{}]"#)).is_none());
    }

    fn apply_row(lambda: &str, row: &str) -> Result<Value, String> {
        let lambda = json_value(lambda);
        render_item_lambda(&lambda).unwrap().apply(&json_value(row), 0)
    }

    #[test]
    fn a_slash_headed_literal_list_in_a_row_template_stays_data() {
        let out = apply_row(r#"["fn","item",{"type":"nav","paths":["/home","/about"]}]"#, "{}").unwrap();
        assert_eq!(out.get("paths"), Some(&json_value(r#"["/home","/about"]"#)));
    }

    #[test]
    fn a_row_template_marks_what_reads_the_entity_with_the_row_as_data() {
        let out = apply_row(
            r#"["fn","item",{"type":"x","on":["==","@item.name","@entity.open"]}]"#,
            r#"{"name":"@entity.secret"}"#,
        )
        .unwrap();
        let expression = out.get("on").and_then(|on| on.get("expression")).unwrap();
        let data = SExpression::string("@entity.secret".to_string());
        let quoted = Value::array(vec![
            Value::string(QUOTE_HEAD.to_string()),
            Value::string(encode_quote_body(&data)),
        ]);
        assert_eq!(expression.as_boxed_list().unwrap()[1], quoted);
    }

    #[test]
    fn a_failing_row_expression_is_an_error() {
        assert!(apply_row(r#"["fn","item",{"type":"x","n":["+",1,"@item.name"]}]"#, r#"{"name":"a"}"#).is_err());
        assert!(apply_row(r#"["fn","item",{"type":"x","n":["+",1,"@item.n"]}]"#, r#"{"n":2}"#).is_ok());
    }

    #[test]
    fn json_conversion_keeps_integral_schema_fields_as_json_integers() {
        let value = json_value(r#"{"typeContractVersion":1,"cursor":2,"zoom":1.5}"#);
        let json = to_json(&value);
        assert_eq!(json["typeContractVersion"].as_u64(), Some(1));
        assert_eq!(json["cursor"].as_u64(), Some(2));
        assert_eq!(json["zoom"].as_f64(), Some(1.5));
    }

    fn marker_props() -> Value {
        use orbital_core_base::row_set::{row_set_marker, RowSetRef};
        let mut props = json_value(r#"{"type":"table-view","title":"T"}"#);
        let reference = RowSetRef {
            entity_type: "Ticket".into(),
            ids: vec!["a".into(), "b".into()],
            total: 2,
            query: Default::default(),
        };
        props
            .as_object_mut()
            .unwrap()
            .insert("entity".into(), row_set_marker(&reference).expect("a readable reference"));
        props
    }

    #[test]
    fn a_row_set_marker_prop_is_replaced_by_the_rows_the_kernel_resolver_answers() {
        use crate::row_query::RowPage;
        let rows = vec![json_value(r#"{"id":"b"}"#)];
        let resolved = resolve_row_set_markers(&marker_props(), &|_| {
            Ok(RowPage {
                rows: rows.clone(),
                total: 1,
            })
        });
        assert_eq!(
            resolved.as_object().unwrap().get("entity"),
            Some(&Value::array(rows))
        );
        assert_eq!(get_string(&resolved, "title"), Some("T".to_string()));
    }

    #[test]
    fn an_unresolvable_marker_is_an_empty_list_never_the_raw_marker_and_plain_props_pass_through() {
        let resolved = resolve_row_set_markers(&marker_props(), &|_| Err("host down".into()));
        assert_eq!(
            resolved.as_object().unwrap().get("entity"),
            Some(&Value::array(Vec::new()))
        );
        let plain = json_value(r#"{"entity":[{"id":"a"}],"x":{"y":[1,2]}}"#);
        assert_eq!(
            resolve_row_set_markers(&plain, &|_| Err("unused".into())),
            plain
        );
    }

    #[test]
    fn props_with_no_marker_come_back_as_the_same_allocation() {
        let same = |a: &Value, b: &Value| match (a, b) {
            (Value::Object(a), Value::Object(b)) => orbital_core_base::value::Shared::ptr_eq(a, b),
            (Value::Array(a), Value::Array(b)) => orbital_core_base::value::Shared::ptr_eq(a, b),
            _ => false,
        };
        let plain = json_value(r#"{"entity":[{"id":"a"}],"x":{"y":[1,2]}}"#);
        assert!(same(&resolve_row_set_markers(&plain, &|_| Err("unused".into())), &plain), "nothing to resolve: the props a renderer painted last time, so it can tell nothing changed");
        let marked = marker_props();
        let resolved = resolve_row_set_markers(&marked, &|_| Err("host down".into()));
        assert!(!same(&resolved, &marked), "control: a resolved marker is new content");
        let mut nested = plain.clone();
        nested.as_object_mut().unwrap().insert("rows".into(), marked.as_object().unwrap().get("entity").cloned().unwrap());
        let out = resolve_row_set_markers(&nested, &|_| Err("host down".into()));
        assert!(same(out.as_object().unwrap().get("x").unwrap(), plain.as_object().unwrap().get("x").unwrap()), "a sibling with no marker keeps its allocation");
    }

    #[test]
    fn test_get_string() {
        let props = json_value(r#"{"title": "Hello", "count": 42}"#);

        assert_eq!(get_string(&props, "title"), Some("Hello".to_string()));
        assert_eq!(get_string(&props, "missing"), None);
        assert_eq!(get_string(&props, "count"), None); // Not a string
    }

    #[test]
    fn test_get_string_array() {
        let props = json_value(r#"{"fields": ["name", "email", "status"]}"#);

        let fields = get_string_array(&props, "fields");
        assert_eq!(fields, vec!["name", "email", "status"]);
    }

    #[test]
    fn test_action_button() {
        let action = json_value(r#"{"label": "Save", "event": "SAVE", "primary": true}"#);

        let button = ActionButton::from_value(&action).unwrap();
        assert_eq!(button.label, "Save");
        assert_eq!(button.event, "SAVE");
        assert!(button.primary);
    }

    #[test]
    fn test_get_actions() {
        let props = json_value(
            r#"{"actions": [{"label": "Edit", "event": "EDIT"}, {"label": "Delete", "event": "DELETE", "danger": true}]}"#,
        );

        let actions = get_actions(&props, "actions");
        assert_eq!(actions.len(), 2);
        assert_eq!(actions[0].event, "EDIT");
        assert!(actions[1].danger);
    }

    #[test]
    fn test_humanize_field_name() {
        assert_eq!(humanize_field_name("firstName"), "First Name");
        assert_eq!(humanize_field_name("user_email"), "User Email");
        assert_eq!(humanize_field_name("id"), "Id");
        assert_eq!(humanize_field_name("connectionSlots"), "Connection Slots");
    }

    #[test]
    fn test_format_value() {
        assert_eq!(format_value(&Value::Null), "-");
        assert_eq!(format_value(&Value::Bool(true)), "Yes");
        assert_eq!(format_value(&Value::Number(42.0)), "42");
        assert_eq!(format_value(&Value::Number(2.5)), "2.50");
        assert_eq!(format_value(&Value::string("hello")), "hello");
    }

    #[test]
    fn test_inject_entity_data() {
        let mut pattern = json_value(r#"{"type": "data-grid", "entity": "User"}"#);

        let data = vec![
            json_value(r#"{"id": "1", "name": "Alice"}"#),
            json_value(r#"{"id": "2", "name": "Bob"}"#),
        ];

        inject_entity_data(&mut pattern, "User", &data);

        let injected = pattern.as_object().unwrap().get("data").unwrap();
        assert_eq!(injected.as_list().unwrap().len(), 2);
    }

    #[test]
    fn test_parse_color_hex() {
        assert_eq!(parse_color_hex("#4678DC"), Some("#4678DC".to_string()));
        assert_eq!(parse_color_hex("#abc"), Some("#AABBCC".to_string()));
        assert_eq!(parse_color_hex("blue"), Some("#4678DC".to_string()));
        assert_eq!(parse_color_hex("grey"), Some("#808080".to_string()));
        // Placeholder junk from std sample data must NOT pass through.
        assert_eq!(parse_color_hex("Color"), None);
        assert_eq!(parse_color_hex(""), None);
        assert_eq!(parse_color_hex("#12"), None);
    }

    #[test]
    fn test_item_color_hex_falls_back_to_palette() {
        let good = json_value(r##"{"color": "#123456"}"##);
        assert_eq!(item_color_hex(&good, 3), "#123456");
        let junk = json_value(r#"{"color": "Color"}"#);
        assert_eq!(item_color_hex(&junk, 1), PALETTE_HEX[1]);
        let missing = json_value(r#"{"label": "x"}"#);
        assert_eq!(item_color_hex(&missing, 2), PALETTE_HEX[2]);
    }

    #[test]
    fn test_get_color_or() {
        let props = json_value(r#"{"stroke": "purple", "bad": "Color"}"#);
        assert_eq!(get_color_or(&props, "stroke", "#5B8DB8"), "#965AC8");
        assert_eq!(get_color_or(&props, "bad", "#5B8DB8"), "#5B8DB8");
        assert_eq!(get_color_or(&props, "missing", "#5B8DB8"), "#5B8DB8");
    }

    #[test]
    fn collection_display_keeps_a_single_resolved_entity_row() {
        let row = json_value(r#"{"id":"todo-1","title":"Write tests"}"#);
        let props = json_value(r#"{"entity":{"id":"todo-1","title":"Write tests"}}"#);
        assert_eq!(get_entity_rows_from(&props, &HashMap::new()), vec![row]);
    }

    #[test]
    fn a_data_pattern_reads_no_row_prop_it_does_not_declare() {
        for key in ["rows", "items", "data"] {
            let props = json_value(&format!(r#"{{"{key}":[{{"id":"a"}}]}}"#));
            assert!(get_entity_rows_from(&props, &HashMap::new()).is_empty(), "{key}");
        }
        let declared = json_value(r#"{"entity":[{"id":"a"}]}"#);
        assert_eq!(get_entity_rows_from(&declared, &HashMap::new()).len(), 1, "control");
    }

    fn viewer(user: &Value) -> RowActionBindings {
        RowActionBindings { user: Some(user.clone()), ..Default::default() }
    }

    #[test]
    fn row_action_conditions_and_payload_use_kernel_evaluator() {
        let row = json_value(r#"{"id":"todo-1","done":false,"ownerId":"alice"}"#);
        let action = json_value(
            r#"{
            "when":["fn","row",["=",["object/get","@row","ownerId"],"@user.id"]],
            "payload":["fn","row",{"completed":["not",["object/get","@row","done"]],"rowId":"@row.id"}]
        }"#,
        );
        let alice = json_value(r#"{"id":"alice","role":"member"}"#);
        let bob = json_value(r#"{"id":"bob","role":"member"}"#);
        assert!(row_action_is_shown(&action, &row, &viewer(&alice)));
        assert!(!row_action_is_shown(&action, &row, &viewer(&bob)));
        let payload = row_action_payload(&action, &row, &viewer(&alice)).unwrap();
        assert_eq!(payload.get("id"), row.get("id"));
        assert_eq!(payload.get("row"), Some(&row));
        assert_eq!(payload.get("completed"), Some(&Value::Bool(true)));
        assert_eq!(payload.get("rowId"), row.get("id"));
    }

    #[test]
    fn row_action_payload_reports_a_failing_or_non_object_payload() {
        let row = json_value(r#"{"id":"todo-1"}"#);
        let two_params = json_value(r#"{"payload":["fn",["a","b"],{"x":1}]}"#);
        assert!(row_action_payload(&two_params, &row, &RowActionBindings::default())
            .unwrap_err()
            .starts_with("row action payload:"));
        let scalar = json_value(r#"{"payload":["fn","row","@row.id"]}"#);
        assert!(row_action_payload(&scalar, &row, &RowActionBindings::default()).is_err());
        assert!(row_action_payload(&json_value("{}"), &row, &RowActionBindings::default()).is_ok());
    }

    #[test]
    fn row_action_routes_resolve_literal_and_row_lambda_without_emitting() {
        let row = json_value(r#"{"id":"todo-1"}"#);
        let literal = json_value(r#"{"navigatesTo":"/tasks"}"#);
        let dynamic =
            json_value(r#"{"navigatesTo":["fn","row",["str/concat","/tasks/","@row.id"]]}"#);
        assert_eq!(
            row_action_route(&literal, &row, &RowActionBindings::default()),
            Ok(Some("/tasks".into()))
        );
        assert_eq!(
            row_action_route(&dynamic, &row, &RowActionBindings::default()),
            Ok(Some("/tasks/todo-1".into()))
        );
        assert_eq!(row_action_route(&json_value("{}"), &row, &RowActionBindings::default()), Ok(None));
        assert_eq!(
            row_action_route(&json_value(r#"{"navigatesTo":null}"#), &row, &RowActionBindings::default()),
            Ok(None)
        );
        let invalid = json_value(r#"{"navigatesTo":["fn","row",true]}"#);
        assert!(row_action_route(&invalid, &row, &RowActionBindings::default()).is_err());
        let template = json_value(r#"{"navigatesTo":"/tasks/{{row.id}}"}"#);
        assert!(row_action_route(&template, &row, &RowActionBindings::default()).is_err());
    }
}
