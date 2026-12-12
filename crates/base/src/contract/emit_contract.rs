//! What an effect puts on the bus when its `emit.success` fires.
//!
//! **The payload invariant:** an event's declared payload type IS its access
//! path. Declare `Survey` and the payload is the row, read as `?name`; declare
//! `{ row : Survey }` and it is read as `?row.name`. Wrapping that is not in
//! the type is a lie, and a field in the type that is not in the payload reads
//! `undefined`. Reading FEWER fields than are emitted is fine, so the relation
//! is `declared ⊆ produced`.
//!
//! This module is the ONE place that answers "what does operator X emit?" for
//! both compiler layers. It lives in `orbital-core` because
//! `orbital-lolo` (L1) and `orbital-compiler` (L2) are siblings — L1 dev-depends
//! on L2, so it cannot reach the baked operator registry, and CLAUDE.md's rule
//! is that a check both layers need lives in the crate they share.
//!
//! The two layers see different amounts of the program, and the split is
//! deliberate:
//!
//! - **L1** knows one file. It can decide a call site whose entity is a literal
//!   in the same file, and it catches the common authoring mistake at parse
//!   time.
//! - **L2** knows the whole program post-inline, including `@rebindable` traits
//!   whose entity is only fixed once a consumer binds it. Those are inherently
//!   L2 and L1 stays silent on them.
//!
//! The contracts below are LANGUAGE invariants, not registry trivia, but the
//! registry (`canonical-operators.json`) states them too. To keep the two from
//! drifting, `orbital-compiler` carries a test that asserts this table agrees
//! with the baked registry — drift fails a build rather than waiting to be
//! noticed in a corpus sweep.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use std::collections::HashMap;

use crate::language::registry::{get_operator, OperatorTypeRef, OperatorTypeRefKind};
use crate::os::OsOp;
use crate::sync::OnceLock;

/// The shape an operator's success emit carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProducedPayload {
    /// The persisted row itself, FLAT — its own fields at the payload root.
    /// `persist create` / `persist update`: both executors emit the row with
    /// no wrapper (`EffectExecutor.ts`'s `successPayload = persisted ?? data`;
    /// `orbital-core`'s `do_persist` → `executed_with_value`).
    EntityRow,
    /// A fixed set of field names, e.g. `persist delete`'s `{ id, deleted }`
    /// or `fetch`'s `{ data, totalCount }` wrapper.
    Fields(&'static [&'static str]),
    /// A fixed set of typed fields (a host call's reply and failure),
    /// each possibly carrying nested typed fields.
    Shape(&'static [ShapeField]),
    /// Not decidable here — no contract, an opaque `any`, or a call site this
    /// layer cannot narrow. Callers MUST treat this as "do not check" rather
    /// than as "produces nothing".
    Opaque,
}

/// One typed field of a [`ProducedPayload::Shape`]. `field_type` speaks the
/// payload-declaration vocabulary (`string`, `number`, `object`, `array`);
/// `fields` types an object's members, empty when it has none to state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShapeField {
    pub name: &'static str,
    pub field_type: &'static str,
    pub fields: &'static [ShapeField],
    /// The object may carry keys beyond `fields` (the table's `open`).
    pub open: bool,
    /// The producer always sets this field; a consumer may read it as present.
    pub required: bool,
    /// The producer may leave this field out; a consumer declaring it `!` is refused the delivery that lacks it. A
    /// field neither `required` nor `omittable` states nothing about its presence.
    pub omittable: bool,
    /// The closed set of strings the field holds; empty when the field is not a literal union.
    pub values: &'static [&'static str],
}

const fn field(name: &'static str, field_type: &'static str) -> ShapeField {
    ShapeField { name, field_type, fields: &[], open: false, required: false, omittable: false, values: &[] }
}

const fn required_field(name: &'static str, field_type: &'static str) -> ShapeField {
    ShapeField { name, field_type, fields: &[], open: false, required: true, omittable: false, values: &[] }
}

const fn omittable_field(name: &'static str, field_type: &'static str) -> ShapeField {
    ShapeField { name, field_type, fields: &[], open: false, required: false, omittable: true, values: &[] }
}

/// What distinguishes a call site within one operator's contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallVariant<'a> {
    /// The operator has one contract, or the call site carries no literal
    /// action (the legacy 3-element `persist`).
    Plain,
    /// A keyed stdin read with an onMessage route completes after streaming its chunks.
    StdinStream,
    /// `persist`'s literal action keyword (`create`, `update`, `delete`, ...).
    PersistAction(&'a str),
    /// A single `persist` declaring `before: true`: its success carries the outcome and the row as it was.
    PersistBefore(&'a str),
    /// An `os/spawn` call and the standard streams its literal stdio modes pipe.
    Spawn(SpawnPiped),
}

/// Which of a spawn's standard streams the call site pipes by a literal `"pipe"` mode. The host answers a stream's
/// handle exactly when its mode is `"pipe"`; an absent, other or computed mode leaves it out or may.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SpawnPiped {
    pub stdin: bool,
    pub stdout: bool,
    pub stderr: bool,
}

impl SpawnPiped {
    /// The streams an `os/spawn` call's positional arguments (`command`, `args`, `config`) pipe by a literal mode.
    pub fn of_call(positional: &[crate::schema::sexpr::SExpression]) -> Self {
        let config = positional.get(2).and_then(|c| c.as_object());
        let piped = |stream: &str| {
            config
                .and_then(|o| o.get(stream))
                .is_some_and(|mode| matches!(mode, crate::schema::sexpr::SExpression::String(s) if s.as_str() == "pipe"))
        };
        Self { stdin: piped("stdin"), stdout: piped("stdout"), stderr: piped("stderr") }
    }

    fn index(self) -> usize {
        usize::from(self.stdin) | usize::from(self.stdout) << 1 | usize::from(self.stderr) << 2
    }

    fn pipes(self, stream: &str) -> bool {
        match stream {
            "stdin" => self.stdin,
            "stdout" => self.stdout,
            "stderr" => self.stderr,
            _ => false,
        }
    }
}

/// `persist delete` hands back the deleted row's id plus a tombstone flag —
/// never the row.
pub const PERSIST_DELETE_FIELDS: &[&str] = &["id", "deleted"];

/// `persist … { before: true }` hands back `{ data, before }`: the outcome (`persist delete`'s `{ id, deleted }`,
/// else the row) and the row as it was, absent when there was none.
pub const PERSIST_BEFORE_FIELDS: &[&str] = &["data", "before"];

/// Whether a `persist` call's trailing options object declares `before: true`.
pub fn persist_declares_before(args: &[crate::schema::sexpr::SExpression]) -> bool {
    args.last()
        .and_then(|a| a.as_object())
        .and_then(|o| o.get("before"))
        .is_some_and(|b| matches!(b, crate::schema::sexpr::SExpression::Bool(true)))
}

/// `fetch` wraps its rows: authors read `?data`, and `totalCount` is
/// the pre-pagination count so a paginating consumer needs no second call.
pub const FETCH_WRAPPER_FIELDS: &[&str] = &["data", "totalCount"];

/// `browser/page-facts` hands back the page facts flat: whether there is a page, and each fact (a fact that was
/// not requested keeps its default and is not readable).
pub const PAGE_FACTS_SHAPE: &[ShapeField] = &[
    field("available", "boolean"),
    field("hostname", "string"),
    field("referrer", "string"),
    field("screenWidth", "number"),
    field("href", "string"),
];

/// `browser/tab-list` hands back the open tabs (`{ tab, url, title, active }` each) and the call's key.
pub const TAB_LIST_SHAPE: &[ShapeField] = &[field("tabs", "array"), field("key", "string")];

/// `browser/tab-open` hands back the new tab's number and the call's key.
pub const TAB_OPEN_SHAPE: &[ShapeField] = &[field("tab", "number"), field("key", "string")];

/// `browser/tab-close` hands back `closed` and the call's key.
pub const TAB_CLOSE_SHAPE: &[ShapeField] = &[field("closed", "boolean"), field("key", "string")];

/// `browser/tab-navigate` hands back the URL the tab was pointed at and the call's key.
pub const TAB_NAVIGATE_SHAPE: &[ShapeField] = &[field("url", "string"), field("key", "string")];

/// `browser/tab-query` hands back the tab and its elements (`{ elementId, fields }` each) and the call's key.
pub const TAB_QUERY_SHAPE: &[ShapeField] =
    &[field("tab", "number"), field("elements", "array"), field("key", "string")];

/// `browser/tab-capture` hands back the tab, the image format, the image as bytes, and the call's key.
pub const TAB_CAPTURE_SHAPE: &[ShapeField] =
    &[field("tab", "number"), field("format", "string"), field("image", "bytes"), field("key", "string")];

/// `browser/tab-watch` hands back the watch's id and the call's key.
pub const TAB_WATCH_SHAPE: &[ShapeField] = &[field("watchId", "string"), field("key", "string")];

/// `browser/tab-unwatch` hands back whether the watch was kept and the call's key.
pub const TAB_UNWATCH_SHAPE: &[ShapeField] = &[field("stopped", "boolean"), field("key", "string")];

/// The treatments `browser/tab-apply` takes and hands back.
pub const TAB_TREATMENTS: &[&str] = &["hide", "blur", "highlight", "label", "restore"];

/// `browser/tab-apply` hands back whether the element took the treatment, where, and the call's key.
pub const TAB_APPLY_SHAPE: &[ShapeField] = &[
    field("applied", "boolean"),
    field("tab", "number"),
    field("elementId", "string"),
    ShapeField { values: TAB_TREATMENTS, ..field("treatment", "string") },
    field("key", "string"),
];

/// `browser/tab-apply-many` hands back the treated and the missing elements (`{ tab, elementId }` each) and the key.
pub const TAB_APPLY_MANY_SHAPE: &[ShapeField] =
    &[field("applied", "array"), field("missing", "array"), field("key", "string")];

/// `browser/tab-act` hands back whether the interaction was done, where, and the call's key.
pub const TAB_ACT_SHAPE: &[ShapeField] = &[
    field("done", "boolean"),
    field("tab", "number"),
    field("elementId", "string"),
    field("key", "string"),
];

/// A `browser/tab-*` failure: the message, its kind (`invalid`: the request was refused before any ask; `unavailable`:
/// the host has no browser tabs; `not-ready`: the tab has no page script running; `not-found`: the element left the
/// page; `failed`) and the call's key (absent unkeyed).
pub const TAB_FAILURE_SHAPE: &[ShapeField] =
    &[field("error", "string"), field("kind", "string"), field("key", "string")];

/// The success shape of a `browser/tab-<op>` effect.
pub fn tab_success_shape(op: crate::tab::TabOp) -> &'static [ShapeField] {
    use crate::tab::TabOp;
    match op {
        TabOp::List => TAB_LIST_SHAPE,
        TabOp::Open => TAB_OPEN_SHAPE,
        TabOp::Close => TAB_CLOSE_SHAPE,
        TabOp::Navigate => TAB_NAVIGATE_SHAPE,
        TabOp::Query => TAB_QUERY_SHAPE,
        TabOp::Watch => TAB_WATCH_SHAPE,
        TabOp::Unwatch => TAB_UNWATCH_SHAPE,
        TabOp::Apply => TAB_APPLY_SHAPE,
        TabOp::ApplyMany => TAB_APPLY_MANY_SHAPE,
        TabOp::Act => TAB_ACT_SHAPE,
        TabOp::Capture => TAB_CAPTURE_SHAPE,
    }
}

/// `browser/prompt` hands back the on-device model's reply text (JSON satisfying the schema the call gave) and the
/// call's key (absent unkeyed).
pub const PROMPT_SHAPE: &[ShapeField] = &[field("reply", "string"), field("key", "string")];

/// `browser/embed` hands back one vector per text, in input order, and the call's key (absent unkeyed).
pub const EMBED_SHAPE: &[ShapeField] = &[field("embeddings", "array"), field("key", "string")];

/// A `browser/prompt` or `browser/embed` failure: the message, its kind (`unconfigured`: the host wires no model or
/// embedder; `unavailable`: it has one that cannot answer now; `failed`: it answered with an error) and the call's key.
pub const MODEL_FAILURE_SHAPE: &[ShapeField] =
    &[field("error", "string"), field("kind", "string"), field("key", "string")];

/// `browser/camera-capture` hands back the photo as a data URL with its mime type and pixel size.
pub const CAMERA_CAPTURE_SHAPE: &[ShapeField] =
    &[field("dataUrl", "string"), field("mime", "string"), field("width", "number"), field("height", "number")];

/// `browser/scan-code` hands back the decoded text and the format the code was read as.
pub const SCAN_CODE_SHAPE: &[ShapeField] = &[field("text", "string"), field("format", "string")];

/// A camera host ask failure: the message and its kind, one of `unavailable` (no camera or detector), `denied` (the
/// person refused permission) or `failed`. A dismissed camera is not a failure: `cancelled` fires with `{}`.
pub const CAMERA_FAILURE_SHAPE: &[ShapeField] = &[
    field("error", "string"),
    ShapeField {
        name: "kind",
        field_type: "string",
        fields: &[],
        open: false,
        required: false,
        omittable: false,
        values: &["unavailable", "denied", "failed"],
    },
];

/// `random-bytes` hands back the bytes as base64url without padding; a keyed call adds its `key`.
pub const RANDOM_BYTES_SHAPE: &[ShapeField] = &[field("value", "string")];

/// `access-check` hands back the kernel's verdict on one access policy.
pub const ACCESS_CHECK_SHAPE: &[ShapeField] = &[field("allowed", "boolean")];

/// A credential store failure: the host's message.
pub const CREDENTIAL_ADMIN_FAILURE_SHAPE: &[ShapeField] = &[field("error", "string")];

/// What `identity/sign-in` and `identity/sign-out` emit on success: the subject now bound (or signed out) and the session
/// it was for ("" for the program session).
pub const IDENTITY_SHAPE: &[ShapeField] = &[field("subject", "string"), field("session", "string")];

/// What `identity/sign-in` and `identity/sign-out` emit on failure: the message, its kind and the session it was for.
pub const IDENTITY_FAILURE_SHAPE: &[ShapeField] = &[field("error", "string"), field("kind", "string"), field("session", "string")];

/// What `theme/set` and `theme/clear` emit on success: the theme key now in effect for the session.
pub const THEME_SHAPE: &[ShapeField] = &[field("theme", "string")];

/// `locale/set` hands back the locale it bound.
pub const LOCALE_SHAPE: &[ShapeField] = &[field("locale", "string")];

/// What a `program/*` or `behavior/*` effect emits on success (EXEC-QUEUE-10): the host's answer under `value`, typed
/// as the operator table's return kind, beside the call's `key` (absent unkeyed). Never a `result` member.
pub const PROGRAM_UNION_SHAPE: &[ShapeField] = &[field("value", "union"), field("key", "string")];
pub const PROGRAM_OBJECT_SHAPE: &[ShapeField] = &[field("value", "object"), field("key", "string")];
pub const PROGRAM_ARRAY_SHAPE: &[ShapeField] = &[field("value", "array"), field("key", "string")];
pub const PROGRAM_SEXPR_SHAPE: &[ShapeField] = &[field("value", "sexpr"), field("key", "string")];

/// The success shape of a `program/*` or `behavior/*` effect the native program host answers, `None` for any other op.
fn program_success(operator: &str) -> Option<&'static [ShapeField]> {
    Some(match operator {
        "program/read" | "program/print" | "program/eval" | "program/validate" | "behavior/source" | "behavior/resolve" => PROGRAM_UNION_SHAPE,
        "behavior/describe" | "behavior/dependencies" | "program/prove" | "program/os-grants" => PROGRAM_OBJECT_SHAPE,
        "behavior/catalog" | "behavior/packages" | "program/step" => PROGRAM_ARRAY_SHAPE,
        "program/compose" => PROGRAM_SEXPR_SHAPE,
        _ => return None,
    })
}

/// A host effect's failure: the message.
pub const HOST_FAILURE_SHAPE: &[ShapeField] = &[field("error", "string")];

/// A keyed `call-service` failure: the message and the call's key.
pub const KEYED_CALL_FAILURE_SHAPE: &[ShapeField] = &[field("error", "string"), field("key", "string")];

/// A `persist` failure: the message and the store's code (`duplicate-id`, `not-found`, `no-row-key`; absent for
/// any other cause, such as an access denial).
pub const PERSIST_FAILURE_SHAPE: &[ShapeField] = &[required_field("error", "string"), omittable_field("code", "string")];

/// A `fetch` failure: the message and the code (`not-found` for a by-id miss; absent for any other cause, until
/// the read contract gains a typed refusal, `G-ORB-334`).
pub const FETCH_FAILURE_SHAPE: &[ShapeField] = &[required_field("error", "string"), omittable_field("code", "string")];

/// A keyed `fetch` failure: the unkeyed failure with the call's `key` beside it (EXEC-FETCH-3).
pub const KEYED_FETCH_FAILURE_SHAPE: &[ShapeField] =
    &[required_field("error", "string"), omittable_field("code", "string"), field("key", "string")];

/// One typed issue of a failure's `errors`, whatever made it: the kernel's own refusals (`{ kind, message }`, a closed
/// session `{ code, status, trait, event }`, a refused key `{ code, trait, event }`), a payload misfit
/// (`{ path, reason, expected, received }`), a validator finding (`{ code, message, path, suggestion, line, column }`)
/// and a host's coded refusal. Every
/// member is optional because no one member is on every producer.
pub const FAILURE_ISSUE_SHAPE: &[ShapeField] = &[
    omittable_field("code", "string"),
    omittable_field("column", "number"),
    omittable_field("event", "string"),
    omittable_field("expected", "string"),
    omittable_field("kind", "string"),
    omittable_field("line", "number"),
    omittable_field("message", "string"),
    omittable_field("path", "string"),
    omittable_field("reason", "string"),
    omittable_field("received", "string"),
    omittable_field("status", "number"),
    omittable_field("suggestion", "string"),
    omittable_field("trait", "string"),
];

const ISSUES_FIELD: ShapeField = ShapeField { fields: FAILURE_ISSUE_SHAPE, ..omittable_field("errors", "array") };

/// An agent-port or program-host failure, keyed or not: the message, its typed issues when it has any, and the first
/// issue's `kind` (`crashed` when the host's work for the call panicked, EXEC-CONC-3).
pub const SUBSTRATE_FAILURE_SHAPE: &[ShapeField] =
    &[required_field("error", "string"), ISSUES_FIELD, omittable_field("kind", "string")];

/// A keyed agent-port or program op's failure: the substrate failure with the call's `key` beside it.
pub const KEYED_SUBSTRATE_FAILURE_SHAPE: &[ShapeField] =
    &[required_field("error", "string"), ISSUES_FIELD, omittable_field("kind", "string"), field("key", "string")];

/// A `persist batch` failure: the persist failure (message and the failing operation's store code, absent for a cause
/// that has none), the failing operation's position in the batch (absent when no single operation is at fault, such
/// as operations that do not evaluate) and the number of operations that completed before it (rolled back by a store
/// that runs the batch atomically).
pub const PERSIST_BATCH_FAILURE_SHAPE: &[ShapeField] = &[
    required_field("error", "string"),
    omittable_field("code", "string"),
    omittable_field("index", "number"),
    field("completedCount", "number"),
];

/// `persist batch` hands back a summary of the attempted operations.
pub const PERSIST_BATCH_FIELDS: &[&str] = &["operations", "completedCount", "totalCount"];

/// An `os/` failure: the message and its closed kind (`denied`, `not-found`, `exists`, `invalid`, `io`,
/// `timeout`, `unsupported`, `closed`). Both are always set: the kernel builds every os failure from an `OsError`.
pub const OS_FAILURE_SHAPE: &[ShapeField] = &[required_field("error", "string"), required_field("kind", "string")];

/// A host effect's failure that names its kind (`credential-connect`, `theme/*`, `locale/set`).
pub const KIND_FAILURE_SHAPE: &[ShapeField] = &[field("error", "string"), field("kind", "string")];

/// What one `os/` or `kv/` operation emits, read from the operator table's `effect` (`produces`, `events`,
/// `unrouted`) and wrapped as `{ value, key }` by [`answered`]: its final answer on `emit.success`, each event of a stream on `emit.onMessage` and, for a stream op,
/// its answer when called with no `onMessage` route. A payload the table does not declare is opaque.
struct OsContract {
    success: ProducedPayload,
    event: ProducedPayload,
    unrouted: ProducedPayload,
}

fn table_payload(op: &str, declared: Option<&OperatorTypeRef>) -> ProducedPayload {
    let Some(declared) = declared else {
        return ProducedPayload::Opaque;
    };
    let OperatorTypeRef::Tagged(OperatorTypeRefKind::Object { fields, optional, .. }) = declared else {
        panic!("the operator table declares a payload for `{op}` that is not an object");
    };
    ProducedPayload::Shape(shape_of_fields(fields, optional))
}

/// The table's object fields as a shape: a field the table does not list as `optional` is always produced.
fn shape_of_fields(fields: &HashMap<String, OperatorTypeRef>, optional: &[String]) -> &'static [ShapeField] {
    let mut names: Vec<&String> = fields.keys().collect();
    names.sort_unstable();
    let shape: Vec<ShapeField> = names
        .into_iter()
        .map(|name| ShapeField {
            name: Box::leak(name.clone().into_boxed_str()),
            field_type: Box::leak(fields[name].kind_name().to_string().into_boxed_str()),
            fields: nested_shape(&fields[name]),
            open: nested_open(&fields[name]),
            required: !optional.contains(name),
            omittable: optional.contains(name),
            values: &[],
        })
        .collect();
    Box::leak(shape.into_boxed_slice())
}

fn nested_open(declared: &OperatorTypeRef) -> bool {
    match declared {
        OperatorTypeRef::Tagged(OperatorTypeRefKind::Object { open, .. }) => open.unwrap_or(false),
        OperatorTypeRef::Tagged(OperatorTypeRefKind::Array { of }) => nested_open(of),
        _ => false,
    }
}

fn nested_shape(declared: &OperatorTypeRef) -> &'static [ShapeField] {
    match declared {
        OperatorTypeRef::Tagged(OperatorTypeRefKind::Object { fields, optional, .. }) => shape_of_fields(fields, optional),
        OperatorTypeRef::Tagged(OperatorTypeRefKind::Array { of }) => nested_shape(of),
        _ => &[],
    }
}

const CREDENTIAL_OPS: [&str; 9] = [
    "credential-status",
    "credential-forget",
    "credential-connect",
    "credential-list",
    "credential-set",
    "credential-remove",
    "credential-test",
    "credential-mode",
    "credential-rotate",
];

fn credential_success(operator: &str) -> Option<ProducedPayload> {
    static PAYLOADS: OnceLock<Vec<ProducedPayload>> = OnceLock::new();
    let payloads = PAYLOADS.get_or_init(|| {
        CREDENTIAL_OPS
            .iter()
            .map(|op| table_payload(op, get_operator(op).and_then(|o| o.effect.as_ref()).and_then(|e| e.produces.as_ref())))
            .collect()
    });
    CREDENTIAL_OPS.iter().position(|op| *op == operator).map(|at| payloads[at].clone())
}

/// The field a host-answered call's success payload carries the answer in (EXEC-QUEUE-10): the kernel's completion,
/// this contract and the compiler's build-time answers all write it.
pub const ANSWER_FIELD: &str = "value";

/// A host answer as its route reads it (EXEC-QUEUE-10): the op's record under `value`, beside the call's `key`. An op
/// whose table record is only the key answers nothing, so its payload is `{ key }`.
fn answered(declared: ProducedPayload) -> ProducedPayload {
    let ProducedPayload::Shape(fields) = declared else { return declared };
    let record: Vec<ShapeField> = fields.iter().filter(|f| f.name != "key").copied().collect();
    let mut shape = Vec::with_capacity(2);
    if !record.is_empty() {
        shape.push(ShapeField { name: ANSWER_FIELD, field_type: "object", fields: Box::leak(record.into_boxed_slice()), open: false, required: true, omittable: false, values: &[] });
    }
    shape.push(field("key", "string"));
    ProducedPayload::Shape(Box::leak(shape.into_boxed_slice()))
}

fn os_contract(op: OsOp) -> &'static OsContract {
    static CONTRACTS: OnceLock<Vec<OsContract>> = OnceLock::new();
    let contracts = CONTRACTS.get_or_init(|| {
        OsOp::ALL
            .iter()
            .map(|op| {
                let effect = get_operator(op.name()).and_then(|operator| operator.effect.as_ref());
                OsContract {
                    success: answered(table_payload(op.name(), effect.and_then(|e| e.produces.as_ref()))),
                    event: answered(table_payload(op.name(), effect.and_then(|e| e.events.as_ref()))),
                    unrouted: answered(match effect.and_then(|e| e.unrouted.as_ref()) {
                        Some(unrouted) => table_payload(op.name(), Some(unrouted)),
                        None => table_payload(op.name(), effect.and_then(|e| e.produces.as_ref())),
                    }),
                }
            })
            .collect()
    });
    let at = OsOp::ALL.iter().position(|candidate| *candidate == op).expect("every OsOp is in ALL");
    &contracts[at]
}

/// `os/spawn`'s answer at a call site: each stream the call pipes is always in `value`.
fn spawn_success(piped: SpawnPiped) -> ProducedPayload {
    static PAYLOADS: OnceLock<Vec<ProducedPayload>> = OnceLock::new();
    let payloads = PAYLOADS.get_or_init(|| {
        (0..8)
            .map(|at| {
                let piped = SpawnPiped { stdin: at & 1 != 0, stdout: at & 2 != 0, stderr: at & 4 != 0 };
                let ProducedPayload::Shape(shape) = os_contract(OsOp::Spawn).unrouted.clone() else {
                    return ProducedPayload::Opaque;
                };
                let narrowed: Vec<ShapeField> = shape
                    .iter()
                    .map(|outer| {
                        if outer.name != "value" {
                            return *outer;
                        }
                        let members: Vec<ShapeField> = outer
                            .fields
                            .iter()
                            .map(|m| if piped.pipes(m.name) { ShapeField { required: true, omittable: false, ..*m } } else { *m })
                            .collect();
                        ShapeField { fields: Box::leak(members.into_boxed_slice()), ..*outer }
                    })
                    .collect();
                ProducedPayload::Shape(Box::leak(narrowed.into_boxed_slice()))
            })
            .collect()
    });
    payloads[piped.index()].clone()
}

/// What `operator` emits on success at a call site.
///
/// `variant` carries what the call site adds to the operator's contract:
/// `persist`'s literal action keyword (the legacy 3-element form has no action
/// keyword; pass [`CallVariant::Plain`] and this returns
/// [`ProducedPayload::Opaque`] rather than guessing "create" -- a wrong guess
/// would report against the wrong contract).
pub fn success_payload(operator: &str, variant: CallVariant) -> ProducedPayload {
    if let Some(op) = OsOp::from_name(operator) {
        if let (OsOp::Spawn, CallVariant::Spawn(piped)) = (op, variant) {
            return spawn_success(piped);
        }
        let contract = os_contract(op);
        return if variant == CallVariant::StdinStream { contract.success.clone() } else { contract.unrouted.clone() };
    }
    if let Some(op) = crate::tab::TabOp::from_name(operator) {
        return ProducedPayload::Shape(tab_success_shape(op));
    }
    if let Some(payload) = credential_success(operator) {
        return payload;
    }
    if let Some(shape) = program_success(operator) {
        return ProducedPayload::Shape(shape);
    }
    match operator {
        "persist" => match variant {
            CallVariant::PersistAction("create" | "upsert" | "update") => ProducedPayload::EntityRow,
            CallVariant::PersistAction("delete") => ProducedPayload::Fields(PERSIST_DELETE_FIELDS),
            CallVariant::PersistAction("batch") => ProducedPayload::Fields(PERSIST_BATCH_FIELDS),
            CallVariant::PersistBefore("create" | "upsert" | "update" | "delete") => ProducedPayload::Fields(PERSIST_BEFORE_FIELDS),
            _ => ProducedPayload::Opaque,
        },
        "fetch" => ProducedPayload::Fields(FETCH_WRAPPER_FIELDS),
        "browser/page-facts" => ProducedPayload::Shape(PAGE_FACTS_SHAPE),
        "browser/prompt" => ProducedPayload::Shape(PROMPT_SHAPE),
        "browser/embed" => ProducedPayload::Shape(EMBED_SHAPE),
        "browser/camera-capture" => ProducedPayload::Shape(CAMERA_CAPTURE_SHAPE),
        "browser/scan-code" => ProducedPayload::Shape(SCAN_CODE_SHAPE),
        "random-bytes" => ProducedPayload::Shape(RANDOM_BYTES_SHAPE),
        "access-check" => ProducedPayload::Shape(ACCESS_CHECK_SHAPE),
        "identity/sign-in" | "identity/sign-out" => ProducedPayload::Shape(IDENTITY_SHAPE),
        "theme/set" | "theme/clear" => ProducedPayload::Shape(THEME_SHAPE),
        "locale/set" => ProducedPayload::Shape(LOCALE_SHAPE),
        // `call-service` and `set` declare `any`; nothing to compare against.
        _ => ProducedPayload::Opaque,
    }
}

/// The failure answer the operator table names for `operator` (`effect.failure`), if it names one.
fn declared_failure(operator: &str) -> Option<&'static str> {
    crate::language::registry::try_get_operator(operator)?.effect.as_ref()?.failure.as_deref()
}

/// The failure answer a table name stands for. `None` for a name this contract does not know.
pub fn failure_shape_named(name: &str, variant: CallVariant, keyed: bool) -> Option<ProducedPayload> {
    let shape = match name {
        "os" => OS_FAILURE_SHAPE,
        "tab" => TAB_FAILURE_SHAPE,
        "model" => MODEL_FAILURE_SHAPE,
        "host" => HOST_FAILURE_SHAPE,
        "host-keyed" if keyed => KEYED_CALL_FAILURE_SHAPE,
        "host-keyed" => HOST_FAILURE_SHAPE,
        "identity" => IDENTITY_FAILURE_SHAPE,
        "kind" => KIND_FAILURE_SHAPE,
        "camera" => CAMERA_FAILURE_SHAPE,
        "credential-admin" => CREDENTIAL_ADMIN_FAILURE_SHAPE,
        "persist" => match variant {
            CallVariant::PersistAction("batch") => PERSIST_BATCH_FAILURE_SHAPE,
            _ => PERSIST_FAILURE_SHAPE,
        },
        "fetch" if keyed => KEYED_FETCH_FAILURE_SHAPE,
        "fetch" => FETCH_FAILURE_SHAPE,
        "substrate" if keyed => KEYED_SUBSTRATE_FAILURE_SHAPE,
        "substrate" => SUBSTRATE_FAILURE_SHAPE,
        _ => return None,
    };
    Some(ProducedPayload::Shape(shape))
}

/// What `operator` emits on `emit.failure`. The operator table's `effect.failure` names the answer; an operator the
/// table does not yet name keeps the predicates below. `keyed` = the call site carries a `key`: only a keyed
/// `call-service` failure has a known shape (`{ error, key }`); an unkeyed one stays opaque.
pub fn failure_payload(operator: &str, variant: CallVariant, keyed: bool) -> ProducedPayload {
    if let Some(declared) = declared_failure(operator) {
        return failure_shape_named(declared, variant, keyed).unwrap_or(ProducedPayload::Opaque);
    }
    if OsOp::from_name(operator).is_some() {
        return ProducedPayload::Shape(OS_FAILURE_SHAPE);
    }
    if crate::tab::TabOp::is_tab_effect(operator) {
        return ProducedPayload::Shape(TAB_FAILURE_SHAPE);
    }
    match operator {
        "browser/prompt" | "browser/embed" => ProducedPayload::Shape(MODEL_FAILURE_SHAPE),
        "browser/camera-capture" | "browser/scan-code" => ProducedPayload::Shape(CAMERA_FAILURE_SHAPE),
        "browser/page-facts" | "random-bytes" if keyed => ProducedPayload::Shape(KEYED_CALL_FAILURE_SHAPE),
        "random-bytes" | "credential-status" | "credential-forget" | "access-check" | "browser/page-facts" => {
            ProducedPayload::Shape(HOST_FAILURE_SHAPE)
        }
        "identity/sign-in" | "identity/sign-out" => ProducedPayload::Shape(IDENTITY_FAILURE_SHAPE),
        "credential-connect" | "theme/set" | "theme/clear" | "locale/set" => ProducedPayload::Shape(KIND_FAILURE_SHAPE),
        "credential-list" | "credential-set" | "credential-remove" | "credential-test" | "credential-mode"
        | "credential-rotate" => ProducedPayload::Shape(CREDENTIAL_ADMIN_FAILURE_SHAPE),
        "persist" => match variant {
            CallVariant::PersistAction("batch") => ProducedPayload::Shape(PERSIST_BATCH_FAILURE_SHAPE),
            _ => ProducedPayload::Shape(PERSIST_FAILURE_SHAPE),
        },
        "fetch" if keyed => ProducedPayload::Shape(KEYED_FETCH_FAILURE_SHAPE),
        "fetch" => ProducedPayload::Shape(FETCH_FAILURE_SHAPE),
        _ if crate::agent_ports::is_agent_port_operator(operator)
            || crate::ir::is_substrate_operator(operator) =>
        {
            ProducedPayload::Shape(if keyed { KEYED_SUBSTRATE_FAILURE_SHAPE } else { SUBSTRATE_FAILURE_SHAPE })
        }
        "call-service" if keyed => ProducedPayload::Shape(KEYED_CALL_FAILURE_SHAPE),
        _ => ProducedPayload::Opaque,
    }
}

/// What `operator` emits on `emit.onMessage`: each event of a streaming `os/` op.
pub fn message_payload(operator: &str) -> ProducedPayload {
    if let Some(op) = OsOp::from_name(operator) {
        return os_contract(op).event.clone();
    }
    match operator {
        _ => ProducedPayload::Opaque,
    }
}

/// The declared field names that the produced payload does NOT carry — i.e.
/// every field whose read would be `undefined` at runtime.
///
/// This is the whole rule, and it is width subtyping on purpose: declaring
/// FEWER fields than are emitted is legal (you only read what you declared),
/// so only the declared side is walked. Equality would reject the many corpus
/// fetch events that legitimately omit `totalCount`.
///
/// `entity_field_names` supplies the row's own fields for
/// [`ProducedPayload::EntityRow`]; pass an empty slice when the entity cannot
/// be resolved, which yields no findings rather than false ones.
pub fn undeclared_reads<'a>(
    declared_field_names: &[&'a str],
    produced: &ProducedPayload,
    entity_field_names: &[&str],
) -> Vec<&'a str> {
    let shape_names: Vec<&str>;
    let produced_names: &[&str] = match produced {
        ProducedPayload::Opaque => return Vec::new(),
        ProducedPayload::Fields(f) => f,
        ProducedPayload::Shape(fields) => {
            shape_names = fields.iter().map(|f| f.name).collect();
            &shape_names
        }
        ProducedPayload::EntityRow => {
            if entity_field_names.is_empty() {
                return Vec::new();
            }
            entity_field_names
        }
    };
    declared_field_names
        .iter()
        .copied()
        .filter(|d| !produced_names.contains(d))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq)]
    struct Pairs(&'static [(&'static str, &'static str)]);

    fn pairs(payload: ProducedPayload) -> Pairs {
        let ProducedPayload::Shape(shape) = payload else { panic!("a shape: {payload:?}") };
        Pairs(Box::leak(shape.iter().map(|f| (f.name, f.field_type)).collect::<Vec<_>>().into_boxed_slice()))
    }

    #[test]
    fn os_binary_reads_declare_bytes_while_text_facts_stay_strings() {
        for operator in ["os/read-file", "os/read", "os/recv", "os/recvfrom"] {
            let ProducedPayload::Shape(shape) = success_payload(operator, CallVariant::Plain) else {
                panic!("{operator} must declare its payload");
            };
            let record = shape.iter().find(|f| f.name == "value").unwrap();
            assert_eq!(record.fields.iter().find(|f| f.name == "data").unwrap().field_type, "bytes", "{operator}");
        }
        let ProducedPayload::Shape(shape) = message_payload("os/stdin-read") else {
            panic!("stdin chunks must declare their payload");
        };
        assert_eq!(pairs(ProducedPayload::Shape(shape)), Pairs(&[("value", "object"), ("key", "string")]));
        assert_eq!(pairs(success_payload("os/getenv", CallVariant::Plain)), Pairs(&[("value", "object"), ("key", "string")]));
        let ProducedPayload::Shape(shape) = success_payload("os/read-file", CallVariant::Plain) else { panic!("a shape") };
        assert_eq!(undeclared_reads(&["data"], &ProducedPayload::Shape(shape), &[]), vec!["data"], "a read of a record field at the payload root is refused");
    }

    #[test]
    fn device_calls_declare_an_int_register_value_and_an_irq_line() {
        assert_eq!(pairs(success_payload("os/mmio-read", CallVariant::Plain)), Pairs(&[("value", "object"), ("key", "string")]));
        assert_eq!(pairs(success_payload("os/irq-wait", CallVariant::Plain)), Pairs(&[("value", "object"), ("key", "string")]));
        for operator in ["os/mmio-write", "os/irq-ack"] {
            assert_eq!(pairs(success_payload(operator, CallVariant::Plain)), Pairs(&[("key", "string")]), "{operator}");
        }
        assert_eq!(message_payload("os/irq-wait"), ProducedPayload::Opaque, "control: a single answer has no stream event");
    }

    #[test]
    fn stdin_success_is_narrowed_between_single_read_and_stream_end() {
        assert_eq!(pairs(success_payload("os/stdin-read", CallVariant::Plain)), pairs(success_payload("os/read", CallVariant::Plain)));
        assert_eq!(pairs(success_payload("os/stdin-read", CallVariant::StdinStream)), Pairs(&[("value", "object"), ("key", "string")]));
        assert_eq!(pairs(message_payload("os/stdin-read")), Pairs(&[("value", "object"), ("key", "string")]));
    }

    #[test]
    fn every_tab_effect_emits_its_shape_and_the_one_typed_failure() {
        for op in crate::tab::TabOp::ALL {
            let shape = tab_success_shape(op);
            assert_eq!(success_payload(op.name(), CallVariant::Plain), ProducedPayload::Shape(shape), "{}", op.name());
            assert!(shape.iter().any(|f| f.name == "key"), "{} echoes the key", op.name());
            for keyed in [false, true] {
                assert_eq!(failure_payload(op.name(), CallVariant::Plain, keyed), ProducedPayload::Shape(TAB_FAILURE_SHAPE));
            }
        }
        assert_eq!(undeclared_reads(&["tab", "elements", "key"], &success_payload("browser/tab-query", CallVariant::Plain), &[]), Vec::<&str>::new());
        assert_eq!(undeclared_reads(&["tabs"], &success_payload("browser/tab-query", CallVariant::Plain), &[]), vec!["tabs"]);
        assert_eq!(undeclared_reads(&["tab", "format", "image", "key"], &success_payload("browser/tab-capture", CallVariant::Plain), &[]), Vec::<&str>::new());
        assert_eq!(undeclared_reads(&["elements"], &success_payload("browser/tab-capture", CallVariant::Plain), &[]), vec!["elements"]);
        assert_eq!(success_payload("browser/tab-nope", CallVariant::Plain), ProducedPayload::Opaque);
    }

    #[test]
    fn keyed_socket_answers_and_accepted_connections_declare_the_call_key() {
        for (operator, event) in [("os/send", false), ("os/recv", false), ("os/tcp-listen", false), ("os/tcp-listen", true)] {
            let payload = if event { message_payload(operator) } else { success_payload(operator, CallVariant::Plain) };
            let ProducedPayload::Shape(shape) = payload else { panic!("{operator} declares its payload") };
            assert!(shape.iter().any(|f| f.name == "key" && f.field_type == "string"), "{operator} event={event}");
        }
        assert_eq!(message_payload("os/send"), ProducedPayload::Opaque, "control: a single answer has no event");
    }

    #[test]
    fn a_file_event_carries_its_instant_as_text() {
        let ProducedPayload::Shape(shape) = message_payload("os/watch-files") else { panic!("file events declare a payload") };
        let record = shape.iter().find(|f| f.name == "value").expect("the event record");
        assert_eq!(record.fields.iter().find(|f| f.name == "timestamp").map(|f| f.field_type), Some("string"));
    }

    #[test]
    fn every_os_payload_is_the_one_the_table_declares() {
        for op in OsOp::ALL {
            let declared = get_operator(op.name()).and_then(|o| o.effect.as_ref()).and_then(|e| e.produces.as_ref());
            match (declared, success_payload(op.name(), CallVariant::StdinStream)) {
                (None, payload) => assert_eq!(payload, ProducedPayload::Opaque, "{}", op.name()),
                (Some(_), ProducedPayload::Shape(shape)) => assert!(shape.iter().any(|f| f.name == "key"), "{}", op.name()),
                (Some(_), other) => panic!("{}: {other:?}", op.name()),
            }
        }
    }

    #[test]
    fn current_exe_answers_a_path_like_cwd() {
        assert_eq!(pairs(success_payload("os/current-exe", CallVariant::Plain)), pairs(success_payload("os/cwd", CallVariant::Plain)));
        assert_eq!(undeclared_reads(&["value"], &success_payload("os/current-exe", CallVariant::Plain), &[]), Vec::<&str>::new());
        assert_eq!(undeclared_reads(&["path"], &success_payload("os/current-exe", CallVariant::Plain), &[]), vec!["path"]);
    }

    #[test]
    fn identity_effects_emit_the_subject_and_fail_with_a_kind() {
        for op in ["identity/sign-in", "identity/sign-out"] {
            assert_eq!(success_payload(op, CallVariant::Plain), ProducedPayload::Shape(IDENTITY_SHAPE), "{op}");
            assert_eq!(failure_payload(op, CallVariant::Plain, false), ProducedPayload::Shape(IDENTITY_FAILURE_SHAPE), "{op}");
            assert!(IDENTITY_SHAPE.iter().chain(IDENTITY_FAILURE_SHAPE.iter()).filter(|f| f.name == "session").count() == 2, "{op}: both outcomes name the session");
        }
        assert_eq!(success_payload("identity/other", CallVariant::Plain), ProducedPayload::Opaque, "control: another name is not an identity effect");
    }

    #[test]
    fn theme_effects_emit_the_theme_in_effect_and_fail_with_a_kind() {
        for op in ["theme/set", "theme/clear"] {
            assert_eq!(success_payload(op, CallVariant::Plain), ProducedPayload::Shape(THEME_SHAPE), "{op}");
            assert_eq!(failure_payload(op, CallVariant::Plain, false), ProducedPayload::Shape(KIND_FAILURE_SHAPE), "{op}");
        }
        assert_eq!(success_payload("theme/other", CallVariant::Plain), ProducedPayload::Opaque, "control: another name is not a theme effect");
    }

    #[test]
    fn locale_set_emits_the_bound_locale_and_fails_with_a_kind() {
        assert_eq!(success_payload("locale/set", CallVariant::Plain), ProducedPayload::Shape(LOCALE_SHAPE));
        assert_eq!(failure_payload("locale/set", CallVariant::Plain, false), ProducedPayload::Shape(KIND_FAILURE_SHAPE));
        assert_eq!(success_payload("locale/clear", CallVariant::Plain), ProducedPayload::Opaque, "control: no other locale effect exists");
    }

    #[test]
    fn program_and_behavior_effects_emit_their_answer_under_value_and_never_a_result() {
        let kinds = |op: &str| match success_payload(op, CallVariant::Plain) {
            ProducedPayload::Shape(shape) => shape.iter().map(|f| (f.name, f.field_type, f.required)).collect::<Vec<_>>(),
            other => panic!("{op}: {other:?}"),
        };
        for op in ["program/read", "program/print", "program/eval", "behavior/source", "behavior/resolve"] {
            assert_eq!(kinds(op), vec![("value", "union", false), ("key", "string", false)], "{op}");
        }
        assert_eq!(kinds("program/compose")[0], ("value", "sexpr", false));
        assert_eq!(kinds("behavior/catalog")[0], ("value", "array", false));
        assert_eq!(kinds("behavior/describe")[0], ("value", "object", false));
        assert_eq!(undeclared_reads(&["behavior"], &success_payload("program/eval", CallVariant::Plain), &[]), vec!["behavior"]);
        assert_eq!(undeclared_reads(&["result"], &success_payload("program/eval", CallVariant::Plain), &[]), vec!["result"]);
        assert!(undeclared_reads(&["value", "key"], &success_payload("program/eval", CallVariant::Plain), &[]).is_empty());
        assert_eq!(success_payload("program/dispatch", CallVariant::Plain), ProducedPayload::Opaque, "control: an agent port keeps its own answer");
    }

    #[test]
    fn host_effects_emit_their_closed_payloads() {
        assert_eq!(
            success_payload("random-bytes", CallVariant::Plain),
            ProducedPayload::Shape(RANDOM_BYTES_SHAPE)
        );
        assert_eq!(success_payload("access-check", CallVariant::Plain), ProducedPayload::Shape(ACCESS_CHECK_SHAPE));
        assert_eq!(failure_payload("access-check", CallVariant::Plain, false), ProducedPayload::Shape(HOST_FAILURE_SHAPE));
        for op in ["credential-status", "credential-forget"] {
            assert_eq!(failure_payload(op, CallVariant::Plain, false), ProducedPayload::Shape(HOST_FAILURE_SHAPE));
        }
        assert_eq!(failure_payload("credential-connect", CallVariant::Plain, false), ProducedPayload::Shape(KIND_FAILURE_SHAPE), "a connect failure names its kind");
        for op in ["credential-list", "credential-set", "credential-remove", "credential-test", "credential-mode", "credential-rotate"] {
            assert_eq!(failure_payload(op, CallVariant::Plain, false), ProducedPayload::Shape(CREDENTIAL_ADMIN_FAILURE_SHAPE), "{op}");
        }
        assert_eq!(undeclared_reads(&["saved"], &success_payload("credential-set", CallVariant::Plain), &[]), Vec::<&str>::new());
        assert_eq!(undeclared_reads(&["last4"], &success_payload("credential-set", CallVariant::Plain), &[]), vec!["last4"], "control: the masked tail is std's, not the operator's");
        assert_eq!(undeclared_reads(&["value"], &success_payload("credential-set", CallVariant::Plain), &[]), vec!["value"]);
        assert_eq!(failure_payload("random-bytes", CallVariant::Plain, false), ProducedPayload::Shape(HOST_FAILURE_SHAPE));
        assert_eq!(failure_payload("random-bytes", CallVariant::Plain, true), ProducedPayload::Shape(KEYED_CALL_FAILURE_SHAPE));
        assert_eq!(
            undeclared_reads(&["value", "bytes"], &success_payload("random-bytes", CallVariant::Plain), &[]),
            vec!["bytes"]
        );
        assert_eq!(
            undeclared_reads(&["connected", "label"], &success_payload("credential-status", CallVariant::Plain), &[]),
            Vec::<&str>::new()
        );
        assert_eq!(
            undeclared_reads(&["connected", "value"], &success_payload("credential-status", CallVariant::Plain), &[]),
            vec!["value"],
            "the credential value is never a field of the status"
        );
    }

    #[test]
    fn every_credential_payload_is_the_one_the_table_declares() {
        for op in [
            "credential-status", "credential-forget", "credential-list", "credential-set", "credential-remove",
            "credential-test", "credential-mode", "credential-rotate",
        ] {
            let declared = get_operator(op).and_then(|o| o.effect.as_ref()).and_then(|e| e.produces.as_ref());
            let Some(OperatorTypeRef::Tagged(OperatorTypeRefKind::Object { fields, .. })) = declared else {
                panic!("{op}: the table declares no object payload");
            };
            let mut table: Vec<(&str, &str)> = fields.iter().map(|(name, ty)| (name.as_str(), ty.kind_name())).collect();
            table.sort_unstable();
            let ProducedPayload::Shape(shape) = success_payload(op, CallVariant::Plain) else { panic!("{op}: no shape") };
            let mut emitted: Vec<(&str, &str)> = shape.iter().map(|f| (f.name, f.field_type)).collect();
            emitted.sort_unstable();
            assert_eq!(emitted, table, "{op}");
        }
    }

    #[test]
    fn camera_host_asks_emit_their_closed_payloads() {
        assert_eq!(success_payload("browser/camera-capture", CallVariant::Plain), ProducedPayload::Shape(CAMERA_CAPTURE_SHAPE));
        assert_eq!(success_payload("browser/scan-code", CallVariant::Plain), ProducedPayload::Shape(SCAN_CODE_SHAPE));
        for op in ["browser/camera-capture", "browser/scan-code"] {
            assert_eq!(failure_payload(op, CallVariant::Plain, false), ProducedPayload::Shape(CAMERA_FAILURE_SHAPE), "{op}");
        }
        assert!(undeclared_reads(&["dataUrl", "mime", "width", "height"], &success_payload("browser/camera-capture", CallVariant::Plain), &[]).is_empty());
        assert_eq!(undeclared_reads(&["text", "dataUrl"], &success_payload("browser/scan-code", CallVariant::Plain), &[]), vec!["dataUrl"]);
        assert_eq!(undeclared_reads(&["error", "key"], &failure_payload("browser/scan-code", CallVariant::Plain, false), &[]), vec!["key"]);
        assert_eq!(failure_payload("browser/push-subscribe", CallVariant::Plain, false), ProducedPayload::Opaque, "control: another host ask keeps its opaque failure");
    }

    #[test]
    fn on_device_model_effects_emit_their_closed_payloads() {
        assert_eq!(success_payload("browser/prompt", CallVariant::Plain), ProducedPayload::Shape(PROMPT_SHAPE));
        assert_eq!(success_payload("browser/embed", CallVariant::Plain), ProducedPayload::Shape(EMBED_SHAPE));
        for keyed in [false, true] {
            for op in ["browser/prompt", "browser/embed"] {
                assert_eq!(failure_payload(op, CallVariant::Plain, keyed), ProducedPayload::Shape(MODEL_FAILURE_SHAPE));
            }
        }
        assert!(undeclared_reads(&["reply", "key"], &success_payload("browser/prompt", CallVariant::Plain), &[]).is_empty());
        assert_eq!(undeclared_reads(&["embeddings", "reply"], &success_payload("browser/embed", CallVariant::Plain), &[]), vec!["reply"]);
        assert_eq!(undeclared_reads(&["kind", "status"], &failure_payload("browser/prompt", CallVariant::Plain, false), &[]), vec!["status"]);
    }

    #[test]
    fn persist_create_and_update_emit_the_row_flat() {
        assert_eq!(
            success_payload("persist", CallVariant::PersistAction("create")),
            ProducedPayload::EntityRow
        );
        assert_eq!(
            success_payload("persist", CallVariant::PersistAction("update")),
            ProducedPayload::EntityRow
        );
    }

    #[test]
    fn a_persist_declaring_before_emits_the_outcome_and_the_row_as_it_was() {
        for action in ["create", "upsert", "update", "delete"] {
            assert_eq!(success_payload("persist", CallVariant::PersistBefore(action)), ProducedPayload::Fields(PERSIST_BEFORE_FIELDS));
        }
        assert_eq!(success_payload("persist", CallVariant::PersistBefore("batch")), ProducedPayload::Opaque, "control: a batch has no single row");
    }

    #[test]
    fn persist_delete_emits_a_tombstone_not_the_row() {
        assert_eq!(
            success_payload("persist", CallVariant::PersistAction("delete")),
            ProducedPayload::Fields(PERSIST_DELETE_FIELDS)
        );
    }

    /// The legacy 3-element persist form carries no action keyword. Guessing
    /// "create" there would compare against the wrong contract.
    #[test]
    fn an_actionless_persist_is_not_guessed_at() {
        assert_eq!(success_payload("persist", CallVariant::Plain), ProducedPayload::Opaque);
    }

    #[test]
    fn fetch_emits_the_data_wrapper() {
        assert_eq!(
            success_payload("fetch", CallVariant::Plain),
            ProducedPayload::Fields(FETCH_WRAPPER_FIELDS)
        );
    }

    /// The defect that started this: `persist create` emits the row flat, so a
    /// declared `row` wrapper names a field nothing emits.
    #[test]
    fn a_row_wrapper_on_a_created_entity_is_reported() {
        let found = undeclared_reads(
            &["row"],
            &ProducedPayload::EntityRow,
            &["id", "title", "content"],
        );
        assert_eq!(found, vec!["row"]);
    }

    /// Omission is legal — the rule is `declared ⊆ produced`.
    #[test]
    fn declaring_a_subset_is_legal() {
        assert!(undeclared_reads(
            &["data"],
            &ProducedPayload::Fields(FETCH_WRAPPER_FIELDS),
            &[]
        )
        .is_empty());
        assert!(
            undeclared_reads(&["id"], &ProducedPayload::EntityRow, &["id", "title"]).is_empty()
        );
    }

    /// An unresolvable entity must produce NO finding rather than claim every
    /// declared field is missing.
    #[test]
    fn an_unresolvable_entity_yields_no_findings() {
        assert!(undeclared_reads(&["anything"], &ProducedPayload::EntityRow, &[]).is_empty());
    }

    #[test]
    fn a_persist_failure_carries_the_message_and_the_store_code_and_nothing_else() {
        let failure = failure_payload("persist", CallVariant::Plain, false);
        assert_eq!(failure, ProducedPayload::Shape(PERSIST_FAILURE_SHAPE));
        assert!(undeclared_reads(&["error", "code"], &failure, &[]).is_empty());
        assert_eq!(undeclared_reads(&["entityType", "id"], &failure, &[]), vec!["entityType", "id"]);
    }

    #[test]
    fn a_persist_batch_failure_names_the_failing_operation() {
        let failure = failure_payload("persist", CallVariant::PersistAction("batch"), false);
        assert_eq!(failure, ProducedPayload::Shape(PERSIST_BATCH_FAILURE_SHAPE));
        assert!(undeclared_reads(&["error", "code", "index", "completedCount"], &failure, &[]).is_empty());
        assert_eq!(undeclared_reads(&["totalCount"], &failure, &[]), vec!["totalCount"]);
        assert_eq!(
            failure_payload("persist", CallVariant::PersistAction("update"), false),
            ProducedPayload::Shape(PERSIST_FAILURE_SHAPE),
            "control: a single persist keeps the two-field failure"
        );
        assert_eq!(undeclared_reads(&["index"], &failure_payload("persist", CallVariant::Plain, false), &[]), vec!["index"]);
    }

    #[test]
    fn a_fetch_failure_carries_no_payload_and_an_agent_port_failure_carries_error_and_errors() {
        let fetch = failure_payload("fetch", CallVariant::Plain, false);
        assert_eq!(fetch, ProducedPayload::Shape(FETCH_FAILURE_SHAPE));
        assert_eq!(undeclared_reads(&["message", "requestId"], &fetch, &[]), vec!["message", "requestId"]);
        assert!(undeclared_reads(&["error", "code"], &fetch, &[]).is_empty());
        for op in crate::agent_ports::AGENT_PORT_OPERATORS.iter().copied().chain(["program/eval", "program/validate"]) {
            let failure = failure_payload(op, CallVariant::Plain, false);
            assert_eq!(failure, ProducedPayload::Shape(SUBSTRATE_FAILURE_SHAPE), "{op}");
            assert!(undeclared_reads(&["error", "errors"], &failure, &[]).is_empty());
            assert_eq!(undeclared_reads(&["message"], &failure, &[]), vec!["message"]);
        }
    }

    #[test]
    fn every_failure_the_operator_table_names_is_a_shape_this_contract_knows() {
        for (name, operator) in crate::language::registry::operators().iter() {
            let Some(declared) = operator.effect.as_ref().and_then(|e| e.failure.as_deref()) else { continue };
            assert!(failure_shape_named(declared, CallVariant::Plain, false).is_some(), "{name} names `{declared}`");
        }
    }

    #[test]
    fn a_substrate_op_failure_carries_the_substrate_shape_and_its_issues_are_one_closed_record() {
        let failure = failure_payload("audio/clock", CallVariant::Plain, false);
        assert_eq!(failure, ProducedPayload::Shape(SUBSTRATE_FAILURE_SHAPE));
        let ProducedPayload::Shape(shape) = failure else { unreachable!() };
        let issues = shape.iter().find(|f| f.name == "errors").map(|f| f.fields.iter().map(|m| m.name).collect::<Vec<_>>());
        assert_eq!(issues, Some(vec!["code", "column", "event", "expected", "kind", "line", "message", "path", "reason", "received", "status", "suggestion", "trait"]));
        assert_eq!(failure_payload("kernel/commit", CallVariant::Plain, false), ProducedPayload::Shape(OS_FAILURE_SHAPE), "control: an os op keeps its own failure");
    }

    #[test]
    fn a_keyed_agent_port_or_program_failure_echoes_its_key() {
        for op in crate::agent_ports::AGENT_PORT_OPERATORS.iter().copied().chain(["program/eval", "program/validate"]) {
            let keyed = failure_payload(op, CallVariant::Plain, true);
            assert_eq!(keyed, ProducedPayload::Shape(KEYED_SUBSTRATE_FAILURE_SHAPE), "{op}");
            assert!(undeclared_reads(&["error", "errors", "key"], &keyed, &[]).is_empty(), "{op}");
            assert_eq!(
                undeclared_reads(&["key"], &failure_payload(op, CallVariant::Plain, false), &[]),
                vec!["key"],
                "control: an unkeyed {op} failure carries no key"
            );
        }
    }

    #[test]
    fn a_keyed_call_service_failure_is_error_and_key_and_an_unkeyed_one_is_opaque() {
        assert_eq!(
            failure_payload("call-service", CallVariant::Plain, true),
            ProducedPayload::Shape(KEYED_CALL_FAILURE_SHAPE)
        );
        assert_eq!(failure_payload("call-service", CallVariant::Plain, false), ProducedPayload::Opaque);
        assert_eq!(message_payload("call-service"), ProducedPayload::Opaque);
        assert_eq!(failure_payload("fetch", CallVariant::Plain, true), ProducedPayload::Shape(KEYED_FETCH_FAILURE_SHAPE));
        assert_eq!(failure_payload("fetch", CallVariant::Plain, false), ProducedPayload::Shape(FETCH_FAILURE_SHAPE));
    }

    #[test]
    fn opaque_operators_are_never_checked() {
        assert_eq!(
            success_payload("call-service", CallVariant::Plain),
            ProducedPayload::Opaque
        );
        assert!(undeclared_reads(&["whatever"], &ProducedPayload::Opaque, &[]).is_empty());
    }

    #[test]
    fn only_failures_whose_kernel_builder_always_sets_error_mark_it_required() {
        let required = |shape: &[ShapeField]| shape.iter().filter(|f| f.required).map(|f| f.name).collect::<Vec<_>>();
        for shape in [
            PERSIST_FAILURE_SHAPE,
            PERSIST_BATCH_FAILURE_SHAPE,
            FETCH_FAILURE_SHAPE,
            KEYED_FETCH_FAILURE_SHAPE,
            SUBSTRATE_FAILURE_SHAPE,
            KEYED_SUBSTRATE_FAILURE_SHAPE,
        ] {
            assert_eq!(required(shape), vec!["error"]);
        }
        for shape in [HOST_FAILURE_SHAPE, KEYED_CALL_FAILURE_SHAPE, KIND_FAILURE_SHAPE, TAB_FAILURE_SHAPE, MODEL_FAILURE_SHAPE] {
            assert!(required(shape).is_empty(), "control: an unproven builder stays optional");
        }
        assert_eq!(required(OS_FAILURE_SHAPE), vec!["error", "kind"], "every os failure is built from an OsError");
    }

    #[test]
    fn a_spawn_answers_the_handle_of_each_stream_its_literal_mode_pipes() {
        use crate::schema::sexpr::SExpression;
        let call = |config: &str| -> Vec<SExpression> {
            let json: serde_json::Value = serde_json::from_str(&format!(r#"["git",[],{config}]"#)).expect("a call");
            match crate::json_value::from_json_value::<SExpression>(&json).expect("an s-expression") {
                SExpression::Array(items) => items.into_iter().collect(),
                other => panic!("a call is an array, got {other:?}"),
            }
        };
        let streams = |config: &str| -> Vec<(&'static str, bool, bool)> {
            let ProducedPayload::Shape(shape) = success_payload("os/spawn", CallVariant::Spawn(SpawnPiped::of_call(&call(config)))) else {
                panic!("a shape")
            };
            let value = shape.iter().find(|f| f.name == "value").expect("value");
            value.fields.iter().filter(|m| m.name.starts_with("std")).map(|m| (m.name, m.required, m.omittable)).collect()
        };
        assert_eq!(
            streams(r#"{"stdout":"pipe","stderr":"pipe"}"#),
            vec![("stderr", true, false), ("stdin", false, true), ("stdout", true, false)]
        );
        assert_eq!(
            streams(r#"{"stdout":"inherit","stdin":"null"}"#),
            vec![("stderr", false, true), ("stdin", false, true), ("stdout", false, true)],
            "control: a stream not piped may be left out"
        );
        assert_eq!(
            streams(r#"{"stdout":"@payload.mode"}"#),
            vec![("stderr", false, true), ("stdin", false, true), ("stdout", false, true)],
            "edge: a computed mode may not pipe"
        );
        assert_eq!(
            success_payload("os/spawn", CallVariant::Spawn(SpawnPiped::default())),
            success_payload("os/spawn", CallVariant::Plain),
            "control: no piped stream is the table's answer"
        );
    }
}
