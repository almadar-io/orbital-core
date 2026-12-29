//! The three kernel abilities an LLM tool loop is written with: `program/inputs` (reflection over the
//! running program's declared external inputs), `program/dispatch` (fire one of them AS THE CALLER) and
//! `persist/read-named` (read an entity chosen at run time through its `@read` policy for the caller).
//!
//! This module is the pure half both execution paths share: what an input reflects as, the JSON Schema of a
//! payload, the check of an argument against a stated payload, how an address resolves and what a dispatch
//! plan is before the host is asked. The kernel (`orbital-core-runtime` `kernel/agent_ports`) runs the plan;
//! the host runs the dispatch. Twin of `@almadar/core` `src/access/agentPorts.ts`; one corpus
//! (`crates/runtime/tests/fixtures/agent-ports/vectors.json`) pins both.
use crate::json_value::{from_json_str, from_json_value};
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use crate::external_inputs::ExternalInput;
pub use crate::payload_check::{find_input_by_address, PayloadIssue, PayloadIssueReason};
use crate::schema::types::{OrbitalSchema, PayloadField};
use crate::value::{Value, ValueMap};

pub const AGENT_PORT_OPERATORS: [&str; 9] = [
    "program/inputs",
    "program/dispatch",
    "persist/read-named",
    "store/sample",
    "program/self",
    "program/open",
    "program/navigate",
    "program/lazy",
    "program/close",
];

/// The `errors[].code` of a `persist/read-named` for a name the program does not persist.
pub const UNKNOWN_ENTITY_CODE: &str = "unknown-entity";

const REFUSED_ARGUMENTS: &str = "arguments must be a JSON object";
const MISMATCHED_ARGUMENTS: &str = "the arguments do not match the tool";

/// Whether `name` is one of the agent-port operators.
pub fn is_agent_port_operator(name: &str) -> bool {
    AGENT_PORT_OPERATORS.contains(&name)
}

/// An operator-level failure: the message, and the typed issues (`{ code, message }`) it carries.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentPortFailure {
    pub error: String,
    pub errors: Vec<Value>,
}

impl AgentPortFailure {
    pub fn plain(error: impl Into<String>) -> Self {
        Self {
            error: error.into(),
            errors: Vec::new(),
        }
    }
}

fn text(s: &str) -> Value {
    Value::string(s.to_string())
}

fn object<const N: usize>(pairs: [(&str, Value); N]) -> Value {
    let mut map = ValueMap::default();
    for (key, value) in pairs {
        map.insert(key.to_string().into(), value);
    }
    Value::object(map)
}

fn through_json<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value)
        .ok()
        .and_then(|json| from_json_value::<Value>(&json).ok())
        .unwrap_or(Value::Null)
}

/// A refusal the model is answered with: `{ ok: false, error }`.
fn refusal(error: &str, issues: Option<Vec<Value>>) -> Value {
    let mut map = ValueMap::default();
    map.insert("ok".into(), Value::Bool(false));
    map.insert("error".into(), text(error));
    if let Some(issues) = issues {
        map.insert("issues".into(), Value::array(issues));
    }
    Value::object(map)
}

/// One declared input with its qualified address and the JSON Schema of its payload; `payload` states the
/// payload the model is shown in place of the input's own.
pub fn reflect_input(input: &ExternalInput, payload: Option<&[PayloadField]>) -> Value {
    let payload = payload.unwrap_or(&input.payload_schema);
    let mut map = ValueMap::default();
    map.insert("orbital".into(), text(&input.orbital));
    map.insert("trait".into(), text(&input.trait_name));
    map.insert("event".into(), text(&input.event));
    map.insert(
        "address".into(),
        text(&format!(
            "{}.{}.{}",
            input.orbital, input.trait_name, input.event
        )),
    );
    if let Some(description) = &input.description {
        map.insert("description".into(), text(description));
    }
    if let Some(synonyms) = &input.synonyms {
        map.insert("synonyms".into(), text(synonyms));
    }
    if let Some(tier) = &input.tier {
        map.insert("tier".into(), text(tier));
    }
    map.insert("payloadSchema".into(), through_json(&payload));
    map.insert(
        "parameters".into(),
        payload_schema_to_json_schema(payload),
    );
    Value::object(map)
}

const INPUTS_OPTIONS: [&str; 9] = ["select", "state", "frames", "stats", "held", "trace", "owners", "turns", "ended"];

/// The runtime reads a `program/inputs` also asks for: the running trait states of one orbital with their entity
/// (`state`; with `frames`, each entity is the frame that trait's next step reads), the dispatch counters (`stats`)
/// and the host's last `trace` dispatch steps.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct InputsReads {
    pub state: Option<String>,
    pub frames: bool,
    pub stats: bool,
    /// `held: true` with `stats`: also count the bytes each table holds, which walks every value (EXEC-COST-2).
    pub held: bool,
    pub trace: Option<usize>,
    /// `owners: true`: answer who owns each trait and which listens edges cross owners (P-057).
    pub owners: bool,
    /// `turns: true`: answer what each owner's dispatch turns have cost so far (EXEC-CONC-10), wall-clock measurements.
    pub turns: bool,
    /// `ended: [session]`: answer which of these client sessions the kernel has freed (EXEC-DIST-9).
    pub ended: Option<Vec<String>>,
}

/// The [`InputsReads`] of a `program/inputs`'s options; the options were checked by [`plan_inputs`].
pub fn inputs_reads(args: &[Value]) -> Result<InputsReads, String> {
    let Some(Value::Object(options)) = args.first() else {
        return Ok(InputsReads::default());
    };
    let state = match options.get("state") {
        None => None,
        Some(Value::String(orbital)) if !orbital.is_empty() => Some(orbital.clone()),
        Some(_) => return Err("program/inputs: state must name an orbital".to_string()),
    };
    let frames = match options.get("frames") {
        None => false,
        Some(Value::Bool(on)) => *on,
        Some(_) => return Err("program/inputs: frames must be true or false".to_string()),
    };
    if frames && state.is_none() {
        return Err("program/inputs: frames reads the frames of the orbital state names".to_string());
    }
    let stats = match options.get("stats") {
        None => false,
        Some(Value::Bool(on)) => *on,
        Some(_) => return Err("program/inputs: stats must be true or false".to_string()),
    };
    let held = match options.get("held") {
        None => false,
        Some(Value::Bool(on)) => *on,
        Some(_) => return Err("program/inputs: held must be true or false".to_string()),
    };
    if held && !stats {
        return Err("program/inputs: held adds the held bytes to stats".to_string());
    }
    let owners = match options.get("owners") {
        None => false,
        Some(Value::Bool(on)) => *on,
        Some(_) => return Err("program/inputs: owners must be true or false".to_string()),
    };
    let turns = match options.get("turns") {
        None => false,
        Some(Value::Bool(on)) => *on,
        Some(_) => return Err("program/inputs: turns must be true or false".to_string()),
    };
    let ended = match options.get("ended") {
        None => None,
        Some(Value::Array(ids)) => Some(
            ids.as_boxed_or_empty()
                .ok_or_else(|| "program/inputs: ended lists session ids (strings)".to_string())?
                .iter()
                .map(|id| match id {
                    Value::String(id) => Ok(id.to_string()),
                    _ => Err("program/inputs: ended lists session ids (strings)".to_string()),
                })
                .collect::<Result<Vec<_>, _>>()?,
        ),
        Some(_) => return Err("program/inputs: ended lists session ids (strings)".to_string()),
    };
    let trace = match options.get("trace") {
        None => None,
        Some(read) => match read.as_int().and_then(|n| usize::try_from(n).ok()) {
            Some(steps) => Some(steps),
            None => return Err("program/inputs: trace must be a whole number of steps".to_string()),
        },
    };
    Ok(InputsReads { state: state.map(|v| v.into_inner()), frames, stats, held, trace, owners, turns, ended })
}

const SELECT_SHAPE: &str = "program/inputs: select must be a list of { event, payload? }";

struct Selection {
    event: String,
    payload: Option<Vec<PayloadField>>,
}

fn select_option(raw: Option<&Value>) -> Result<Vec<Selection>, String> {
    let options = match raw {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Object(options)) => options,
        Some(_) => return Err("program/inputs: the options must be an object".to_string()),
    };
    if let Some(key) = options.keys().find(|key| !INPUTS_OPTIONS.contains(&key.as_str())) {
        return Err(format!("program/inputs: unsupported option \"{key}\""));
    }
    let Some(select) = options.get("select") else {
        return Ok(Vec::new());
    };
    let Value::Array(entries) = select else {
        return Err(SELECT_SHAPE.to_string());
    };
    let Some(entries) = entries.as_boxed_or_empty() else {
        return Err(SELECT_SHAPE.to_string());
    };
    let mut chosen = Vec::with_capacity(entries.len());
    for entry in entries {
        let Value::Object(fields) = entry else {
            return Err(SELECT_SHAPE.to_string());
        };
        if fields.keys().any(|key| key != "event" && key != "payload") {
            return Err(SELECT_SHAPE.to_string());
        }
        let Some(Value::String(event)) = fields.get("event") else {
            return Err(SELECT_SHAPE.to_string());
        };
        let payload = match fields.get("payload") {
            None => None,
            Some(declared) => Some(
                serde_json::to_value(declared)
                    .ok()
                    .and_then(|json| from_json_value::<Vec<PayloadField>>(&json).ok())
                    .ok_or_else(|| {
                        "program/inputs: a select payload must be a list of payload fields"
                            .to_string()
                    })?,
            ),
        };
        chosen.push(Selection {
            event: event.clone().into_inner(),
            payload,
        });
    }
    Ok(chosen)
}

/// `program/inputs`: every declared input, the persisted entities `persist/read-named` accepts and, for an
/// optional `{ select: [{ event, payload? }] }`, the inputs those addresses name, in order, each with the stated
/// payload in place of its own. A selected address that is not a declared external input fails the call.
pub fn plan_inputs(
    args: &[Value],
    inputs: &[ExternalInput],
    entities: &[String],
    caller_orbital: Option<&str>,
    caller_trait: &str,
) -> Result<Value, AgentPortFailure> {
    if args.len() > 1 {
        return Err(AgentPortFailure::plain(
            "program/inputs: takes only options",
        ));
    }
    let chosen = select_option(args.first()).map_err(AgentPortFailure::plain)?;
    inputs_reads(args).map_err(AgentPortFailure::plain)?;
    let mut selected = Vec::with_capacity(chosen.len());
    for choice in &chosen {
        let Some(input) =
            find_input_by_address(inputs, &choice.event, caller_orbital, caller_trait)
        else {
            return Err(AgentPortFailure::plain(format!(
                "program/inputs: '{}' is not a declared external input",
                choice.event
            )));
        };
        selected.push(reflect_input(input, choice.payload.as_deref()));
    }
    Ok(object([
        (
            "inputs",
            Value::Array(inputs.iter().map(|i| reflect_input(i, None)).collect()),
        ),
        (
            "entities",
            Value::Array(entities.iter().map(|e| text(e)).collect()),
        ),
        ("selected", Value::array(selected)),
    ]))
}

/// A declared payload as the JSON Schema of one object: what a tool-calling model fills. The schema is the one
/// `payload_check` owns, carried as a kernel value.
pub fn payload_schema_to_json_schema(fields: &[PayloadField]) -> Value {
    through_json(&crate::payload_check::payload_json_schema(fields))
}

/// Check a value against a declared payload; the walker is `payload_check`'s, which reads the kernel value directly.
pub fn payload_issues(fields: &[PayloadField], value: &Value) -> Vec<PayloadIssue> {
    crate::payload_check::payload_issues(fields, value)
}

fn json_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) | Value::Int(_) => "number",
        Value::String(_) | Value::Bytes(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
        Value::Lambda(_) => "function",
        Value::Sealed(_) => "object",
        Value::Blob(_) => "blob",
    }
}

/// A path part split into its key and the trailing `[n]` indexes (`tags[1]` is `tags` and `[1]`).
fn split_path_part(part: &str) -> (&str, Vec<usize>) {
    for (start, _) in part
        .char_indices()
        .chain(std::iter::once((part.len(), ' ')))
    {
        let rest = &part[start..];
        let mut indexes = Vec::new();
        let mut remaining = rest;
        while let Some(open) = remaining.strip_prefix('[') {
            let Some(close) = open.find(']') else { break };
            let digits = &open[..close];
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                break;
            }
            let Ok(index) = digits.parse::<usize>() else {
                break;
            };
            indexes.push(index);
            remaining = &open[close + 1..];
        }
        if remaining.is_empty() {
            return (&part[..start], indexes);
        }
    }
    (part, Vec::new())
}

/// The value at an issue path (`a.b[0]`, `.` for the whole payload).
fn value_at<'v>(root: &'v Value, path: &str) -> Option<&'v Value> {
    if path == "." {
        return Some(root);
    }
    let mut current = root;
    for part in path.split('.') {
        let (key, indexes) = split_path_part(part);
        let Value::Object(map) = current else {
            return None;
        };
        current = map.get(key)?;
        for index in indexes {
            let Value::Array(items) = current else {
                return None;
            };
            current = items.as_boxed()?.get(index)?;
        }
    }
    Some(current)
}

/// The issues as data; each wrong-type issue gains the kind of value that was sent.
pub fn issues_value(issues: &[PayloadIssue], root: &Value) -> Vec<Value> {
    issues
        .iter()
        .map(|found| {
            let mut map = ValueMap::default();
            map.insert("path".into(), text(&found.path));
            map.insert("reason".into(), text(found.reason.as_str()));
            if let Some(expected) = &found.expected {
                map.insert("expected".into(), text(expected));
            }
            if found.reason == PayloadIssueReason::WrongType {
                if let Some(sent) = value_at(root, &found.path) {
                    map.insert("received".into(), text(json_kind(sent)));
                }
            }
            Value::object(map)
        })
        .collect()
}

/// The entities a program offers for reading: [`crate::external_inputs::readable_entities_of`], the one rule.
pub fn readable_entities_of(schema: &OrbitalSchema) -> Vec<String> {
    crate::external_inputs::readable_entities_of(schema)
}

/// What a `program/dispatch` comes to before the host is asked.
#[derive(Debug, Clone, PartialEq)]
pub enum DispatchPlan {
    /// The effect itself is malformed: it fails, and nothing is answered to a model.
    Failed(AgentPortFailure),
    /// The call is refused: this is the answer (`{ ok: false, error, issues? }`), and nothing is dispatched.
    Refused(Value),
    /// Dispatch `input` with `payload`, as the caller, through the host's ordinary input channel.
    Dispatch {
        input: ExternalInput,
        payload: Value,
        /// `options.reply` (EXEC-AGENT-1): the later answer a keyed call waits for, `{ match, timeoutMs, events? }`.
        reply: Option<ValueMap>,
    },
    /// Dispatch `payload` as the event request `options` describe (`DISPATCH_REQUEST_OPTIONS`, checked here): the host
    /// routes each option onto its dispatch seam, and `wire: true` answers the whole `EventResponse`. A checked `reply`
    /// rides in `options` for the host to wait on.
    Request {
        payload: Value,
        options: ValueMap,
    },
    /// Deliver `body` and `headers` to the inbound handler `name` through the kernel's inbound route, credential
    /// and answer path (EXEC-INBOUND-1); the host answers the handler's `{ status, body }`. With `client_id` the
    /// delivery runs as the identity bound to that session, which only a program-session step may name.
    Inbound {
        name: String,
        body: String,
        headers: ValueMap,
        client_id: Option<String>,
    },
}

const INBOUND_SHAPE: &str =
    "program/dispatch: an inbound delivery is { inbound: name, body?: text, headers?: { name: text }, clientId?: text }";

fn inbound_plan(options: &ValueMap) -> Result<DispatchPlan, String> {
    if options.keys().any(|key| !["inbound", "body", "headers", "clientId"].contains(&key.as_str())) {
        return Err(INBOUND_SHAPE.to_string());
    }
    let Some(Value::String(name)) = options.get("inbound").filter(|v| v.as_str().is_some_and(|n| !n.is_empty())) else {
        return Err(INBOUND_SHAPE.to_string());
    };
    let body = match options.get("body") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(body)) => body.clone().into_inner(),
        Some(_) => return Err(INBOUND_SHAPE.to_string()),
    };
    let headers = match options.get("headers") {
        None | Some(Value::Null) => ValueMap::default(),
        Some(Value::Object(headers)) if headers.values().all(|v| v.as_str().is_some()) => headers.clone().into_inner(),
        Some(_) => return Err(INBOUND_SHAPE.to_string()),
    };
    let client_id = match options.get("clientId") {
        None | Some(Value::Null) => None,
        Some(Value::String(client)) if !client.is_empty() => Some(client.clone().into_inner()),
        Some(_) => return Err(INBOUND_SHAPE.to_string()),
    };
    Ok(DispatchPlan::Inbound { name: name.clone().into_inner(), body, headers, client_id })
}

/// The `{ inbound, body, headers }` ask a host delivers (EXEC-INBOUND-1), from a delivery `options` record: the same check
/// `program/dispatch { inbound }` makes, with an absent body or headers given as empty.
pub fn inbound_ask(options: &ValueMap) -> Result<ValueMap, String> {
    match inbound_plan(options)? {
        DispatchPlan::Inbound { name, body, headers, client_id } => Ok(inbound_ask_of(name, body, headers, client_id)),
        _ => Err(INBOUND_SHAPE.to_string()),
    }
}

pub fn inbound_ask_of(name: String, body: String, headers: ValueMap, client_id: Option<String>) -> ValueMap {
    let mut ask = ValueMap::default();
    ask.insert("inbound".into(), Value::string(name));
    ask.insert("body".into(), Value::string(body));
    ask.insert("headers".into(), Value::object(headers));
    if let Some(client_id) = client_id {
        ask.insert("clientId".into(), Value::string(client_id));
    }
    ask
}

enum Arguments {
    Payload(Value),
    Refused,
}

/// The payload a `program/dispatch` names: an object, its JSON text, or nothing (`{}`); text that is not a JSON object is refused.
pub fn dispatch_arguments(raw: Option<&Value>) -> Result<Value, String> {
    match arguments_of(raw)? {
        Arguments::Payload(payload) => Ok(payload),
        Arguments::Refused => Err("program/dispatch: the arguments are not a JSON object".to_string()),
    }
}

fn arguments_of(raw: Option<&Value>) -> Result<Arguments, String> {
    match raw {
        None | Some(Value::Null) => Ok(Arguments::Payload(Value::object(ValueMap::default()))),
        Some(Value::String(source)) => {
            let source = if source.is_empty() {
                "{}"
            } else {
                source.as_str()
            };
            Ok(match from_json_str::<Value>(source) {
                Ok(parsed @ Value::Object(_)) => Arguments::Payload(parsed),
                _ => Arguments::Refused,
            })
        }
        Some(given @ Value::Object(_)) => Ok(Arguments::Payload(given.clone())),
        Some(_) => {
            Err("program/dispatch: the arguments must be an object or JSON text".to_string())
        }
    }
}

/// The event-request options of a `program/dispatch` (owner, 2026-10-21): what the HTTP dispatch routes carry.
pub const DISPATCH_REQUEST_OPTIONS: [&str; 17] = [
    "wire", "stream", "framed", "input", "client", "orbital", "targetTrait", "entityId", "event", "traits", "mount", "route", "clientId",
    "locale", "delivery", "dispatchLog", "viewer",
];

/// The request options that name a dispatch's target (the operator table's `program/dispatch` `targetOptions`); a
/// request naming none of them is addressed at the calling trait.
pub fn request_target_options() -> &'static [String] {
    crate::language::registry::dispatch_facts()
        .map(|facts| facts.target_options.as_slice())
        .expect("a kernel dispatches only after its operator table or a registered program supplied the dispatch facts")
}

/// The event a `program/dispatch` fires on its own calling trait: a bare event address whose options carry a request
/// option and name no target. The kernel plans it so and the validator counts it as fired.
pub fn calling_trait_event<'a, 'k>(address: &'a str, mut option_keys: impl Iterator<Item = &'k str>) -> Option<&'a str> {
    let bare = !address.is_empty() && !address.contains('.') && !address.starts_with('@');
    let mut requested = false;
    for key in option_keys.by_ref() {
        if request_target_options().iter().any(|target| target == key) {
            return None;
        }
        requested |= key != "schema";
    }
    (bare && requested).then_some(address)
}

fn list_of_records(value: &Value, required: &[&str], optional: &[&str]) -> bool {
    let Value::Array(items) = value else { return false };
    items.as_boxed_or_empty().is_some_and(|items| items.iter().all(|item| {
        let Value::Object(fields) = item else { return false };
        required.iter().all(|key| fields.get(*key).and_then(Value::as_str).is_some())
            && fields.iter().all(|(key, v)| {
                required.contains(&key.as_str()) || (optional.contains(&key.as_str()) && v.as_str().is_some())
            })
    }))
}

fn request_option_error(key: &str, value: &Value) -> Option<String> {
    let ok = match key {
        "wire" | "stream" | "framed" | "input" | "client" => matches!(value, Value::Bool(_)),
        "orbital" | "event" => value.as_str().is_some_and(|s| !s.is_empty()),
        "targetTrait" | "entityId" | "clientId" | "locale" | "route" => value.as_str().is_some(),
        "traits" => value.is_null() || list_of_records(value, &["trait", "from"], &["event"]),
        "mount" => list_of_records(value, &["trait", "event"], &[]),
        "delivery" | "dispatchLog" | "viewer" | "entityByTrait" | "order" => matches!(value, Value::Object(_) | Value::Null),
        "framesSince" | "framesProtocol" => value.is_null() || value.as_int().is_some_and(|n| n >= 0),
        "sight" => value.is_null() || value.as_str().is_some_and(|sight| ["hidden", "visible", "closing"].contains(&sight)),
        "tick" | "crumb" => value.is_null() || value.as_str().is_some(),
        "unmount" => value.is_null() || value.as_list().is_some_and(|items| items.iter().all(|item| item.as_str().is_some())),
        _ => return Some(format!("program/dispatch: unsupported option \"{key}\"")),
    };
    (!ok).then(|| format!("program/dispatch: option \"{key}\" has the wrong shape"))
}

type DispatchOptions = (Option<Vec<PayloadField>>, Option<ValueMap>, ValueMap);

/// `options.reply`: `{ match, timeoutMs }` with an optional non-empty `events` list; `None` with the shape's fault.
fn reply_shape_error(reply: &ValueMap) -> Option<String> {
    if reply.get("match").and_then(Value::as_str).is_none_or(|field| field.is_empty()) {
        return Some("program/dispatch: reply.match names the payload field the reply carries back".to_string());
    }
    if !reply.get("timeoutMs").and_then(Value::as_number).is_some_and(|ms| ms > 0.0) {
        return Some("program/dispatch: reply.timeoutMs is how long to wait, in milliseconds".to_string());
    }
    match reply.get("events") {
        None | Some(Value::Null) => None,
        Some(Value::Array(events)) if !events.is_empty() && events.view().iter().all(|e| e.as_str().is_some()) => None,
        Some(_) => Some("program/dispatch: reply.events, when given, names the events that answer the call".to_string()),
    }
}

fn schema_option(raw: Option<&Value>) -> Result<DispatchOptions, String> {
    let Some(raw) = raw else { return Ok((None, None, ValueMap::default())) };
    let Value::Object(options) = raw else {
        return if raw.is_null() {
            Ok((None, None, ValueMap::default()))
        } else {
            Err("program/dispatch: the options must be an object".to_string())
        };
    };
    let mut request = ValueMap::default();
    let reply = match options.get("reply") {
        None | Some(Value::Null) => None,
        Some(Value::Object(reply)) => match reply_shape_error(reply) {
            Some(error) => return Err(error),
            None => Some((**reply).clone()),
        },
        Some(_) => return Err("program/dispatch: options.reply is a record { match, timeoutMs, events? }".to_string()),
    };
    for (key, value) in options.iter().filter(|(key, _)| key.as_str() != "schema" && key.as_str() != "reply") {
        if let Some(error) = request_option_error(key, value) {
            return Err(error);
        }
        request.insert(key.clone(), value.clone());
    }
    if request.get("stream") == Some(&Value::Bool(true)) && request.get("wire") != Some(&Value::Bool(true)) {
        return Err("program/dispatch: stream items are part of the wire answer: stream needs wire".to_string());
    }
    if request.get("framed") == Some(&Value::Bool(true)) && request.get("wire") != Some(&Value::Bool(true)) {
        return Err("program/dispatch: a framed body is the wire answer's (EXEC-DIST-16b): framed needs wire".to_string());
    }
    let Some(schema) = options.get("schema") else {
        return Ok((None, reply, request));
    };
    serde_json::to_value(schema)
        .ok()
        .and_then(|json| from_json_value::<Vec<PayloadField>>(&json).ok())
        .map(|contract| (Some(contract), reply, request))
        .ok_or_else(|| "program/dispatch: schema must be a list of payload fields".to_string())
}

/// Plan a `program/dispatch` from its positional arguments (`address`, `arguments`, `options`) over the
/// program's declared inputs, from the position of the calling trait.
pub fn plan_dispatch(
    args: &[Value],
    inputs: &[ExternalInput],
    caller_orbital: Option<&str>,
    caller_trait: &str,
) -> DispatchPlan {
    let failed = |message: String| DispatchPlan::Failed(AgentPortFailure::plain(message));
    if let [Value::Object(options)] = args {
        if options.contains_key("inbound") {
            return inbound_plan(options).unwrap_or_else(failed);
        }
    }
    if args.is_empty() || args.len() > 3 {
        return failed(
            "program/dispatch: expected an address, its arguments and optional options".to_string(),
        );
    }
    let Value::String(address) = &args[0] else {
        return failed("program/dispatch: the address must be text".to_string());
    };
    let (contract, reply, request) = match schema_option(args.get(2)) {
        Ok(options) => options,
        Err(message) => return failed(message),
    };
    let parsed = match arguments_of(args.get(1)) {
        Ok(parsed) => parsed,
        Err(message) => return failed(message),
    };
    if !request.is_empty() {
        let mut request = request;
        let mut address = address.clone();
        if request_target_options().iter().all(|key| !request.contains_key(key)) {
            if address.contains('.') {
                return failed("program/dispatch: a request addressed at the calling trait names a bare event".to_string());
            }
            let Some(orbital) = caller_orbital else {
                return failed("program/dispatch: a request addressed at the calling trait needs the trait's orbital".to_string());
            };
            request.insert("orbital".into(), Value::string(orbital.to_string()));
            request.insert("targetTrait".into(), Value::string(caller_trait.to_string()));
            request.insert("event".into(), Value::String(address.clone()));
            address = format!("{orbital}.{caller_trait}.{address}").into();
        } else if !(request.contains_key("orbital") && ["event", "route", "sight"].iter().any(|key| request.contains_key(*key))) {
            // A route alone is a mount of the route's seeds (EXEC-SEED-7), and what a page says of itself is no event
            // (EXEC-DIST-9), as `EventRequest::from_dispatch` reads them.
            return failed("program/dispatch: an event request names its orbital and event".to_string());
        }
        let text = |key: &str| request.get(key).and_then(Value::as_str).unwrap_or_default();
        let named = format!("{}.{}.{}", text("orbital"), text("targetTrait"), text("event"));
        if address != named {
            return failed(format!("program/dispatch: the address '{address}' is not the request's '{named}'"));
        }
        let Arguments::Payload(payload) = parsed else {
            return DispatchPlan::Refused(refusal(REFUSED_ARGUMENTS, None));
        };
        if let Some(issues) = contract.map(|c| payload_issues(&c, &payload)).filter(|i| !i.is_empty()) {
            return DispatchPlan::Refused(refusal(MISMATCHED_ARGUMENTS, Some(issues_value(&issues, &payload))));
        }
        if let Some(reply) = reply {
            request.insert("reply".into(), Value::object(reply));
        }
        return DispatchPlan::Request { payload, options: request };
    }
    let Some(input) = find_input_by_address(inputs, address, caller_orbital, caller_trait) else {
        return DispatchPlan::Refused(refusal(
            &format!("'{address}' is not a declared external input"),
            None,
        ));
    };
    if input.client_only {
        return DispatchPlan::Refused(refusal(
            &format!("'{address}' is an input of a [client] trait: its state lives in the viewer's browser, which a server-side dispatch cannot reach (EXEC-DIST-1)"),
            None,
        ));
    }
    let Arguments::Payload(payload) = parsed else {
        return DispatchPlan::Refused(refusal(REFUSED_ARGUMENTS, None));
    };
    if let Some(contract) = contract {
        let issues = payload_issues(&contract, &payload);
        if !issues.is_empty() {
            return DispatchPlan::Refused(refusal(
                MISMATCHED_ARGUMENTS,
                Some(issues_value(&issues, &payload)),
            ));
        }
    }
    DispatchPlan::Dispatch {
        input: input.clone(),
        payload,
        reply,
    }
}

/// The entity a `persist/read-named` names, when it is one of `readable`; otherwise the typed failure.
pub fn read_named_target(args: &[Value], readable: &[String]) -> Result<String, AgentPortFailure> {
    if args.len() != 1 {
        return Err(AgentPortFailure::plain(
            "persist/read-named: expected the entity name",
        ));
    }
    let Value::String(name) = &args[0] else {
        return Err(AgentPortFailure::plain(
            "persist/read-named: the entity name must be text",
        ));
    };
    if readable.contains(name) {
        return Ok(name.clone().into_inner());
    }
    let message = format!("persist/read-named: '{name}' is not a persisted entity of this program");
    Err(AgentPortFailure {
        error: message.clone(),
        errors: vec![object([
            ("code", text(UNKNOWN_ENTITY_CODE)),
            ("message", Value::string(message)),
        ])],
    })
}

/// What a `store/sample { entity, fields, limit }` asks for: the entity, the fields to read of each row and how many rows at most.
#[derive(Debug, Clone, PartialEq)]
pub struct StoreSample {
    pub entity: String,
    pub fields: Vec<String>,
    pub limit: usize,
}

/// The request a `store/sample` names, when its entity is one of `readable` and its fields and limit are well formed; otherwise the typed failure.
pub fn store_sample_target(args: &[Value], readable: &[String]) -> Result<StoreSample, AgentPortFailure> {
    let [Value::Object(options)] = args else {
        return Err(AgentPortFailure::plain("store/sample: expected one record { entity, fields, limit }"));
    };
    let Some(Value::String(name)) = options.get("entity") else {
        return Err(AgentPortFailure::plain("store/sample: the entity name must be text"));
    };
    let name = name.to_string();
    if !readable.contains(&name) {
        let message = format!("store/sample: '{name}' is not a persisted entity of this program");
        return Err(AgentPortFailure {
            error: message.clone(),
            errors: vec![object([("code", text(UNKNOWN_ENTITY_CODE)), ("message", Value::string(message))])],
        });
    }
    let Some(Value::Array(listed)) = options.get("fields") else {
        return Err(AgentPortFailure::plain("store/sample: fields must be a list of field names"));
    };
    let Some(listed) = listed.as_boxed_or_empty() else {
        return Err(AgentPortFailure::plain("store/sample: fields must be a list of field names"));
    };
    let mut fields = Vec::new();
    for field in listed.iter() {
        let Value::String(field) = field else {
            return Err(AgentPortFailure::plain("store/sample: fields must be a list of field names"));
        };
        fields.push(field.to_string());
    }
    let limit = match options.get("limit").and_then(Value::as_number) {
        Some(n) if n >= 1.0 && n.fract() == 0.0 => n as usize,
        _ => return Err(AgentPortFailure::plain("store/sample: limit must be a whole number of at least 1")),
    };
    Ok(StoreSample { entity: name, fields, limit })
}

/// One field of a sampled row the program's declaration does not fit: the row's id, the field and the kernel's reason.
#[derive(Debug, Clone, PartialEq)]
pub struct SampleMisfit {
    pub id: String,
    pub field: String,
    pub reason: String,
}

/// `store/sample`'s result: one cell `{ entity, field, value }` per requested field of each sampled row (a field the row lacks a
/// null value), `misfits`, `{ entity, id, field, reason }` for each field of a sampled row the declaration does not fit (a hidden
/// row's with an empty id and a reason naming no value), `sampled`, how
/// many rows were read, and `hidden`, how many the entity's `@read` withheld.
pub fn store_sample_result(sample: &StoreSample, rows: &[Value], hidden: usize, misfits: &[SampleMisfit]) -> Value {
    let mut cells = Vec::new();
    for row in rows {
        for field in &sample.fields {
            let value = match row {
                Value::Object(map) => map.get(field.as_str()).cloned().unwrap_or(Value::Null),
                _ => Value::Null,
            };
            cells.push(object([("entity", text(&sample.entity)), ("field", text(field)), ("value", value)]));
        }
    }
    let misfits: Vec<Value> = misfits
        .iter()
        .map(|misfit| object([("entity", text(&sample.entity)), ("id", text(&misfit.id)), ("field", text(&misfit.field)), ("reason", text(&misfit.reason))]))
        .collect();
    object([
        ("cells", Value::array(cells)),
        ("misfits", Value::array(misfits)),
        ("sampled", Value::Number(rows.len() as f64)),
        ("hidden", Value::Number(hidden as f64)),
    ])
}

/// `persist/read-named`'s result: the entity, how many rows, and the rows.
pub fn read_named_result(entity: &str, rows: Vec<Value>) -> Value {
    object([
        ("entity", text(entity)),
        ("count", Value::Number(rows.len() as f64)),
        ("rows", Value::array(rows)),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::external_inputs::external_inputs_of;
    use serde_json::Value as Json;

    const VECTORS: &str = include_str!("../../../runtime/tests/fixtures/agent-ports/vectors.json");

    fn fixture() -> Json {
        from_json_str(VECTORS).expect("the shared vectors parse")
    }

    fn norm(json: Json) -> Json {
        match json {
            Json::Number(n) => match n.as_f64() {
                Some(f) if f.fract() == 0.0 && f.abs() < 9.0e15 => Json::from(f as i64),
                _ => Json::Number(n),
            },
            Json::Array(items) => Json::Array(items.into_iter().map(norm).collect()),
            Json::Object(map) => Json::Object(map.into_iter().map(|(k, v)| (k, norm(v))).collect()),
            other => other,
        }
    }

    fn as_json(value: &Value) -> Json {
        norm(serde_json::to_value(value).expect("a value serializes"))
    }

    fn schema_of(fixture: &Json) -> OrbitalSchema {
        from_json_value(&fixture["schema"]).expect("the vectors' schema deserializes")
    }

    fn args_of(case: &Json) -> Vec<Value> {
        case["args"]
            .as_array()
            .expect("args")
            .iter()
            .map(|a| from_json_value::<Value>(&a).expect("an argument"))
            .collect()
    }

    fn cases_of<'a>(fixture: &'a Json, op: &'a str) -> impl Iterator<Item = &'a Json> {
        fixture["cases"]
            .as_array()
            .expect("cases")
            .iter()
            .filter(move |case| case["op"] == op)
    }

    #[test]
    fn inputs_reflect_the_same_way_for_every_shared_vector() {
        let fixture = fixture();
        let schema = schema_of(&fixture);
        let inputs = external_inputs_of(&schema);
        let entities = readable_entities_of(&schema);
        let mut seen = 0;
        for case in cases_of(&fixture, "program/inputs") {
            seen += 1;
            let name = case["name"].as_str().unwrap_or_default();
            let expect = &case["expect"];
            match plan_inputs(&args_of(case), &inputs, &entities, Some("Desk"), "Chat") {
                Ok(result) => {
                    assert_eq!(expect["ok"], true, "{name}");
                    assert_eq!(as_json(&result), norm(expect["result"].clone()), "{name}");
                }
                Err(failure) => {
                    assert_eq!(expect["ok"], false, "{name}");
                    assert_eq!(expect["error"], failure.error.as_str(), "{name}");
                }
            }
        }
        assert!(
            seen > 8,
            "the corpus carries the reflection and its controls"
        );
    }

    #[test]
    fn a_dispatch_plans_the_same_way_for_every_shared_vector() {
        let fixture = fixture();
        let inputs = external_inputs_of(&schema_of(&fixture));
        let mut seen = 0;
        for case in cases_of(&fixture, "program/dispatch") {
            seen += 1;
            let plan = plan_dispatch(&args_of(case), &inputs, Some("Desk"), "Chat");
            let name = case["name"].as_str().unwrap_or_default();
            let expect = &case["expect"];
            match (&case["dispatched"], plan) {
                (Json::Null, DispatchPlan::Failed(failure)) => {
                    assert_eq!(expect["ok"], false, "{name}");
                    assert_eq!(expect["error"], failure.error.as_str(), "{name}");
                }
                (Json::Null, DispatchPlan::Refused(answer)) => {
                    assert_eq!(as_json(&answer), norm(expect["result"].clone()), "{name}");
                }
                (dispatched, DispatchPlan::Dispatch { input, payload, .. }) => {
                    let address = format!("{}.{}.{}", input.orbital, input.trait_name, input.event);
                    assert_eq!(dispatched["address"], address.as_str(), "{name}");
                    assert_eq!(
                        as_json(&payload),
                        norm(dispatched["payload"].clone()),
                        "{name}"
                    );
                }
                (dispatched, plan) => {
                    panic!("{name}: dispatched {dispatched} but planned {plan:?}")
                }
            }
        }
        assert!(seen > 10, "the corpus carries the dispatch cases");
    }

    fn dispatch_schema(dispatch: Option<&str>) -> OrbitalSchema {
        let mut run = serde_json::json!({
            "name": "Run", "linkedEntity": "Note",
            "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "events": [{ "key": "PROPOSE", "name": "Propose", "input": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "PROPOSE" }]
            }
        });
        if let Some(mode) = dispatch {
            run["dispatch"] = Json::from(mode);
        }
        from_json_value(&serde_json::json!({
            "name": "App", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Desk",
                "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [run],
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Run" }] }]
            }]
        }))
        .expect("a program")
    }

    // EXEC-DIST-1, EXEC-AGENT-1 (G-ORBITAL-CORE-188): a server-side dispatch to a [client] trait's input is refused.
    #[test]
    fn a_dispatch_to_an_input_of_a_client_trait_is_refused_with_the_reason() {
        let inputs = external_inputs_of(&dispatch_schema(Some("client")));
        assert!(inputs[0].client_only, "{inputs:?}");
        let args = [from_json_value::<Value>(&Json::from("Desk.Run.PROPOSE")).unwrap()];
        let DispatchPlan::Refused(answer) = plan_dispatch(&args, &inputs, Some("Desk"), "Chat") else {
            panic!("a [client] trait's input was dispatched on the server");
        };
        let answer = as_json(&answer);
        assert_eq!(answer["ok"], false, "{answer}");
        assert!(answer["error"].as_str().unwrap_or_default().contains("input of a [client] trait"), "{answer}");
    }

    #[test]
    fn control_a_dispatch_to_an_input_of_a_server_trait_is_planned() {
        let inputs = external_inputs_of(&dispatch_schema(None));
        assert!(!inputs[0].client_only, "{inputs:?}");
        let args = [from_json_value::<Value>(&Json::from("Desk.Run.PROPOSE")).unwrap()];
        assert!(matches!(plan_dispatch(&args, &inputs, Some("Desk"), "Chat"), DispatchPlan::Dispatch { .. }));
    }

    #[test]
    fn a_read_names_only_a_persisted_entity_of_the_program() {
        let fixture = fixture();
        let readable = readable_entities_of(&schema_of(&fixture));
        assert_eq!(readable, vec!["Note".to_string(), "Tag".to_string()]);
        for case in cases_of(&fixture, "persist/read-named") {
            let name = case["name"].as_str().unwrap_or_default();
            let expect = &case["expect"];
            match read_named_target(&args_of(case), &readable) {
                Ok(entity) => {
                    assert_eq!(expect["ok"], true, "{name}");
                    assert_eq!(expect["result"]["entity"], entity.as_str(), "{name}");
                }
                Err(failure) => {
                    assert_eq!(expect["ok"], false, "{name}");
                    assert_eq!(expect["error"], failure.error.as_str(), "{name}");
                    let errors = Json::Array(failure.errors.iter().map(as_json).collect());
                    let expected = expect
                        .get("errors")
                        .cloned()
                        .unwrap_or(Json::Array(Vec::new()));
                    assert_eq!(errors, expected, "{name}");
                }
            }
        }
    }

    #[test]
    fn a_path_part_splits_into_its_key_and_trailing_indexes() {
        assert_eq!(split_path_part("tags[1]"), ("tags", vec![1]));
        assert_eq!(split_path_part("grid[2][0]"), ("grid", vec![2, 0]));
        assert_eq!(split_path_part("title"), ("title", vec![]));
        assert_eq!(split_path_part("odd[x]"), ("odd[x]", vec![]));
        assert_eq!(split_path_part("[3]"), ("", vec![3]));
    }

    #[test]
    fn a_wrong_type_issue_names_what_was_sent_and_a_missing_one_does_not() {
        let fields = vec![PayloadField {
            nullable: None,
            additional_properties: None,
            name: "n".to_string(),
            field_type: "number".to_string(),
            values: None,
            required: Some(true),
            description: None,
            properties: None,
            type_when: None,
            entity: None,
            projected_from: None,
            items: None,
            relation: None,
        }];
        let sent = from_json_value::<Value>(&(serde_json::json!({ "n": "x" }))).unwrap();
        let issues = issues_value(&payload_issues(&fields, &sent), &sent);
        assert_eq!(
            as_json(&Value::array(issues)),
            serde_json::json!([{ "path": "n", "reason": "wrong-type", "expected": "number", "received": "string" }])
        );
        let empty = Value::object(ValueMap::default());
        let issues = issues_value(&payload_issues(&fields, &empty), &empty);
        assert_eq!(
            as_json(&Value::array(issues)),
            serde_json::json!([{ "path": "n", "reason": "missing" }])
        );
    }

    fn payload_field(name: &str, field_type: &str, relation: Option<crate::schema::types::RelationDefinition>) -> PayloadField {
        PayloadField {
            nullable: None,
            additional_properties: None,
            name: name.to_string(),
            field_type: field_type.to_string(),
            values: None,
            required: None,
            description: None,
            properties: None,
            type_when: None,
            entity: None,
            projected_from: None,
            items: None,
            relation: relation.map(Box::new),
        }
    }

    fn to_one(entity: &str) -> crate::schema::types::RelationDefinition {
        crate::schema::types::RelationDefinition {
            entity: entity.to_string(),
            entity_id: None,
            cardinality: Some(crate::schema::types::Cardinality::One),
            on_delete: None,
            display: None,
        }
    }

    #[test]
    fn g_behaviors_018_a_relation_field_is_advertised_as_its_id_not_an_object() {
        let fields = vec![
            payload_field("assignee", "relation", Some(to_one("TeamMember"))),
            payload_field("title", "string", None),
        ];
        let schema = as_json(&payload_schema_to_json_schema(&fields));
        assert_eq!(schema["properties"]["title"], serde_json::json!({ "type": "string" }), "control: a scalar field's schema is unchanged");
        assert_eq!(schema["properties"]["assignee"], serde_json::json!({ "type": "string" }));
    }

    #[test]
    fn g_behaviors_018_a_relation_field_refuses_an_object_and_accepts_an_id() {
        let fields = vec![payload_field("assignee", "relation", Some(to_one("TeamMember")))];
        let sent = |json: serde_json::Value| from_json_value::<Value>(&json).unwrap();
        assert!(
            payload_issues(&fields, &sent(serde_json::json!({ "assignee": "member-1" }))).is_empty(),
            "control: a valid id string is accepted"
        );
        let issues = payload_issues(&fields, &sent(serde_json::json!({ "assignee": {} })));
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert_eq!((issues[0].path.as_str(), issues[0].reason.as_str()), ("assignee", "wrong-type"));
    }

    #[test]
    fn g_behaviors_018_a_to_many_relation_is_a_list_of_ids() {
        let many = crate::schema::types::RelationDefinition {
            cardinality: Some(crate::schema::types::Cardinality::Many),
            ..to_one("TeamMember")
        };
        let fields = vec![payload_field("members", "relation", Some(many))];
        let schema = as_json(&payload_schema_to_json_schema(&fields));
        assert_eq!(schema["properties"]["members"], serde_json::json!({ "type": "array", "items": { "type": "string" } }));
        let sent = |json: serde_json::Value| from_json_value::<Value>(&json).unwrap();
        assert!(payload_issues(&fields, &sent(serde_json::json!({ "members": ["a", "b"] }))).is_empty());
        assert_eq!(payload_issues(&fields, &sent(serde_json::json!({ "members": {} }))).len(), 1);
        assert_eq!(payload_issues(&fields, &sent(serde_json::json!({ "members": [{}] }))).len(), 1);
    }

    #[test]
    fn g_behaviors_018_the_wire_and_the_evaluator_check_one_fixture_identically() {
        let fields: Vec<PayloadField> = from_json_value(&(serde_json::json!([
            { "name": "title", "type": "string", "required": true },
            { "name": "at", "type": "instant" },
            { "name": "assignee", "type": "relation", "relation": { "entity": "TeamMember", "cardinality": "one" } },
            { "name": "members", "type": "relation", "relation": { "entity": "TeamMember", "cardinality": "many" } },
            { "name": "tags", "type": "[string]", "values": ["new", "sale"] },
            { "name": "rows", "type": "[object]", "properties": [{ "name": "id", "type": "string", "required": true }] },
            { "name": "roles", "type": "object", "properties": [] }
        ])))
        .expect("fields");
        let wire_schema = crate::payload_check::payload_json_schema(&fields);
        assert_eq!(as_json(&payload_schema_to_json_schema(&fields)), norm(wire_schema), "one schema on both paths");
        let sends = [
            serde_json::json!({ "title": "t", "at": "2026-11-07T00:00:00Z", "assignee": "m1", "members": ["a"], "tags": ["new"], "rows": [{ "id": "r" }] }),
            serde_json::json!({ "at": 5, "assignee": {}, "members": [{}], "tags": ["old"], "rows": [{}], "extra": 1 }),
            serde_json::json!({ "title": null, "members": {}, "tags": "new", "rows": {} }),
            serde_json::json!([]),
        ];
        for sent in sends {
            let kernel = from_json_value::<Value>(&sent).unwrap();
            let on_the_wire = serde_json::to_value(crate::payload_check::payload_issues(&fields, &sent)).unwrap();
            let in_the_kernel = serde_json::to_value(payload_issues(&fields, &kernel)).unwrap();
            assert_eq!(on_the_wire, in_the_kernel, "{sent}");
        }
    }

    #[test]
    fn an_instant_is_text_on_the_wire() {
        assert_eq!(crate::payload_check::json_type("instant"), Some("string"));
        assert_eq!(crate::payload_check::json_type("number"), Some("number"));
    }

    #[test]
    fn a_store_sample_names_its_entity_fields_and_limit_and_answers_one_cell_per_field_of_each_row() {
        let readable = vec!["Task".to_string()];
        let request = value(serde_json::json!({ "entity": "Task", "fields": ["due", "gone"], "limit": 2 }));
        let sample = store_sample_target(&[request], &readable).unwrap();
        assert_eq!(sample, StoreSample { entity: "Task".into(), fields: vec!["due".into(), "gone".into()], limit: 2 });
        let rows = [value(serde_json::json!({ "id": "t1", "due": 7 }))];
        let misfit = SampleMisfit { id: "t1".into(), field: "due".into(), reason: "Task.due is a number".into() };
        let answer = norm(crate::json_value::value_to_json(&store_sample_result(&sample, &rows, 1, &[misfit])));
        assert_eq!(
            answer,
            serde_json::json!({ "cells": [
                { "entity": "Task", "field": "due", "value": 7 },
                { "entity": "Task", "field": "gone", "value": null }
            ], "misfits": [{ "entity": "Task", "id": "t1", "field": "due", "reason": "Task.due is a number" }], "sampled": 1, "hidden": 1 })
        );
        let clean = norm(crate::json_value::value_to_json(&store_sample_result(&sample, &rows, 0, &[])));
        assert_eq!(clean["misfits"], serde_json::json!([]), "control: a row that fits names no misfit");
    }

    #[test]
    fn a_store_sample_refuses_an_unknown_entity_a_non_list_of_fields_and_a_limit_below_one() {
        let readable = vec!["Task".to_string()];
        let refused = |request: Json| store_sample_target(&[value(request)], &readable).unwrap_err().error;
        assert!(refused(serde_json::json!({ "entity": "Ghost", "fields": [], "limit": 1 })).contains("'Ghost' is not a persisted entity"));
        assert!(refused(serde_json::json!({ "entity": "Task", "fields": "due", "limit": 1 })).contains("fields"));
        assert!(refused(serde_json::json!({ "entity": "Task", "fields": ["due"], "limit": 0 })).contains("limit"));
        assert!(store_sample_target(&[], &readable).is_err());
    }

    #[test]
    fn only_the_agent_port_operators_are_named() {
        assert!(AGENT_PORT_OPERATORS
            .iter()
            .all(|op| is_agent_port_operator(op)));
        assert!(!is_agent_port_operator("program/eval"));
        assert!(!is_agent_port_operator("persist"));
    }

    fn value(json: Json) -> Value {
        from_json_value(&json).expect("a value")
    }

    #[test]
    fn program_inputs_reads_its_state_stats_and_trace_options() {
        let reads = inputs_reads(&[value(serde_json::json!({ "state": "Desk", "stats": true, "trace": 3 }))]).unwrap();
        assert_eq!(reads, InputsReads { state: Some("Desk".into()), frames: false, stats: true, held: false, trace: Some(3), owners: false, turns: false, ended: None });
        let framed = inputs_reads(&[value(serde_json::json!({ "state": "Desk", "frames": true }))]).unwrap();
        assert_eq!(framed, InputsReads { state: Some("Desk".into()), frames: true, stats: false, held: false, trace: None, owners: false, turns: false, ended: None });
        assert!(inputs_reads(&[value(serde_json::json!({ "owners": true }))]).unwrap().owners);
        assert!(inputs_reads(&[value(serde_json::json!({ "turns": true }))]).unwrap().turns);
        assert_eq!(inputs_reads(&[value(serde_json::json!({ "ended": ["a", "b"] }))]).unwrap().ended, Some(vec!["a".to_string(), "b".to_string()]));
        assert!(inputs_reads(&[value(serde_json::json!({ "frames": true }))]).is_err(), "frames with no state names no orbital");
        assert_eq!(inputs_reads(&[]).unwrap(), InputsReads::default(), "control: no options read nothing");
        let f = fixture();
        let inputs = external_inputs_of(&schema_of(&f));
        assert!(plan_inputs(&[value(serde_json::json!({ "stats": true }))], &inputs, &[], None, "Chat").is_ok());
        for (bad, why) in [
            (serde_json::json!({ "stats": "yes" }), "stats must be true or false"),
            (serde_json::json!({ "stats": true, "held": 1 }), "held must be true or false"),
            (serde_json::json!({ "held": true }), "held adds the held bytes to stats"),
            (serde_json::json!({ "trace": -1 }), "trace must be a whole number"),
            (serde_json::json!({ "owners": "yes" }), "owners must be true or false"),
            (serde_json::json!({ "turns": 1 }), "turns must be true or false"),
            (serde_json::json!({ "ended": [1] }), "ended lists session ids"),
            (serde_json::json!({ "trace": 1.5 }), "trace must be a whole number"),
            (serde_json::json!({ "state": "" }), "state must name an orbital"),
            (serde_json::json!({ "states": "Desk" }), "unsupported option \"states\""),
        ] {
            let failure = plan_inputs(&[value(bad.clone())], &inputs, &[], None, "Chat").unwrap_err();
            assert!(failure.error.contains(why), "{bad}: {}", failure.error);
        }
    }

    #[test]
    fn program_dispatch_plans_an_inbound_delivery_from_its_options() {
        let f = fixture();
        let inputs = external_inputs_of(&schema_of(&f));
        let plan = plan_dispatch(
            &[value(serde_json::json!({ "inbound": "github", "body": "{}", "headers": { "x-sig": "s" } }))],
            &inputs,
            None,
            "Chat",
        );
        let DispatchPlan::Inbound { name, body, headers, .. } = plan else { panic!("{plan:?}") };
        assert_eq!((name.as_str(), body.as_str()), ("github", "{}"));
        assert_eq!(headers.get("x-sig").and_then(Value::as_str), Some("s"));
        let bare = plan_dispatch(&[value(serde_json::json!({ "inbound": "github" }))], &inputs, None, "Chat");
        assert!(matches!(&bare, DispatchPlan::Inbound { body, headers, .. } if body.is_empty() && headers.is_empty()), "{bare:?}");
        let control = plan_dispatch(&[value(serde_json::json!({ "title": "x" }))], &inputs, None, "Chat");
        assert!(matches!(control, DispatchPlan::Failed(_)), "control: an object without inbound is no address");
        for bad in [
            serde_json::json!({ "inbound": "" }),
            serde_json::json!({ "inbound": "github", "body": 3 }),
            serde_json::json!({ "inbound": "github", "headers": { "x": 1 } }),
            serde_json::json!({ "inbound": "github", "verb": "POST" }),
        ] {
            let plan = plan_dispatch(&[value(bad.clone())], &inputs, None, "Chat");
            assert!(matches!(&plan, DispatchPlan::Failed(f) if f.error == INBOUND_SHAPE), "{bad}: {plan:?}");
        }
    }

    #[test]
    fn program_dispatch_refuses_an_input_of_a_client_trait() {
        let schema: OrbitalSchema = from_json_value(&serde_json::json!({
            "name": "App",
            "orbitals": [{
                "name": "Desk",
                "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string", "required": true }] },
                "traits": [
                    { "name": "Browserside", "dispatch": "client", "linkedEntity": "Note",
                      "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "PROPOSE", "name": "Propose", "input": true }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "PROPOSE" }] } },
                    { "name": "Serverside", "linkedEntity": "Note",
                      "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "ADD", "name": "Add", "input": true }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "ADD" }] } }
                ],
                "pages": []
            }]
        }))
        .expect("schema");
        let inputs = external_inputs_of(&schema);
        let refused = plan_dispatch(&[text("Desk.Browserside.PROPOSE"), value(serde_json::json!({}))], &inputs, None, "Chat");
        assert!(matches!(&refused, DispatchPlan::Refused(_)), "{refused:?}");
        let control = plan_dispatch(&[text("Desk.Serverside.ADD"), value(serde_json::json!({}))], &inputs, None, "Chat");
        assert!(matches!(&control, DispatchPlan::Dispatch { .. }), "control: {control:?}");
    }

    fn request(extra: Json) -> Json {
        let mut options = serde_json::json!({ "orbital": "Desk", "targetTrait": "Chat", "event": "ADD_NOTE" });
        for (k, v) in extra.as_object().unwrap() {
            options[k] = v.clone();
        }
        options
    }

    fn plan_request(options: Json) -> DispatchPlan {
        let f = fixture();
        let inputs = external_inputs_of(&schema_of(&f));
        plan_dispatch(&[text("Desk.Chat.ADD_NOTE"), value(serde_json::json!({ "title": "x" })), value(options)], &inputs, None, "Chat")
    }

    fn plan_with(options: Json) -> DispatchPlan {
        let f = fixture();
        let inputs = external_inputs_of(&schema_of(&f));
        plan_dispatch(&[text("Desk.Chat.ADD_NOTE"), value(serde_json::json!({ "title": "x", "key": "k1" })), value(options)], &inputs, None, "Chat")
    }

    #[test]
    fn a_declared_input_dispatch_carries_the_reply_it_waits_for() {
        let plan = plan_with(serde_json::json!({ "reply": { "match": "key", "timeoutMs": 5000 } }));
        let DispatchPlan::Dispatch { reply: Some(reply), .. } = &plan else { panic!("{plan:?}") };
        assert_eq!(reply.get("match").and_then(Value::as_str), Some("key"));
    }

    #[test]
    fn an_event_request_carries_its_checked_reply_in_its_options() {
        let plan = plan_request(request(serde_json::json!({ "reply": { "match": "key", "timeoutMs": 5000 } })));
        let DispatchPlan::Request { options, .. } = &plan else { panic!("{plan:?}") };
        assert!(matches!(options.get("reply"), Some(Value::Object(_))), "{options:?}");
    }

    #[test]
    fn edge_a_reply_with_no_match_field_is_refused() {
        let plan = plan_with(serde_json::json!({ "reply": { "timeoutMs": 5000 } }));
        let DispatchPlan::Failed(failure) = &plan else { panic!("{plan:?}") };
        assert!(failure.error.contains("reply.match"), "{}", failure.error);
    }

    #[test]
    fn program_dispatch_carries_each_request_option_to_the_host() {
        for (key, given) in [
            ("wire", serde_json::json!(true)),
            ("stream", serde_json::json!(false)),
            ("framed", serde_json::json!(false)),
            ("input", serde_json::json!(false)),
            ("client", serde_json::json!(true)),
            ("entityId", serde_json::json!("n1")),
            ("traits", serde_json::json!([{ "trait": "Chat", "from": "idle", "event": "ADD_NOTE" }])),
            ("mount", serde_json::json!([{ "trait": "Chat", "event": "INIT" }])),
            ("route", serde_json::json!("/notes")),
            ("clientId", serde_json::json!("tab-1")),
            ("locale", serde_json::json!("ar")),
            ("delivery", serde_json::json!({ "event": "ADD_NOTE" })),
            ("dispatchLog", serde_json::json!({ "prevEvents": [], "prevStates": [] })),
            ("viewer", serde_json::json!({ "id": "u1" })),
            ("framesSince", serde_json::json!(3)),
            ("framesProtocol", serde_json::json!(2)),
            ("order", serde_json::json!({ "by": "k", "number": 2, "floor": 1 })),
            ("tick", serde_json::json!("t1")),
            ("crumb", serde_json::json!("c1")),
            ("unmount", serde_json::json!(["Chat"])),
            ("entityByTrait", serde_json::json!({ "Chat": { "id": "n1" } })),
        ] {
            let mut extra = serde_json::Map::new();
            extra.insert(key.to_string(), given.clone());
            let plan = plan_request(request(Json::Object(extra)));
            let DispatchPlan::Request { payload, options } = &plan else { panic!("{key}: {plan:?}") };
            assert_eq!(options.get(key).map(as_json), Some(norm(given)), "{key}");
            assert_eq!(as_json(payload), serde_json::json!({ "title": "x" }), "{key}");
            for named in ["orbital", "targetTrait", "event"] {
                assert!(options.contains_key(named), "{key}: {named} travels");
            }
        }
        let control = plan_dispatch(&[text("Desk.Chat.ADD_NOTE"), value(serde_json::json!({ "title": "x" }))], &external_inputs_of(&schema_of(&fixture())), None, "Chat");
        assert!(matches!(control, DispatchPlan::Dispatch { .. }), "control: no request option is the declared-input dispatch: {control:?}");
    }

    // EXEC-SEED-7: the route-only page-open leg names its orbital and route, no trait and no event.
    #[test]
    fn a_request_naming_a_route_and_no_event_is_planned() {
        let inputs = external_inputs_of(&schema_of(&fixture()));
        let leg = serde_json::json!({ "wire": true, "orbital": "Desk", "route": "/notes", "mount": [] });
        let plan = plan_dispatch(&[text("Desk.."), value(serde_json::json!({})), value(leg)], &inputs, None, "Chat");
        let DispatchPlan::Request { options, .. } = &plan else { panic!("{plan:?}") };
        assert_eq!(options.get("route").and_then(Value::as_str), Some("/notes"));
        assert!(!options.contains_key("event"), "no event is made up");
        let neither = serde_json::json!({ "wire": true, "orbital": "Desk" });
        let refused = plan_dispatch(&[text("Desk.."), value(serde_json::json!({})), value(neither)], &inputs, None, "Chat");
        assert!(matches!(&refused, DispatchPlan::Failed(f) if f.error.contains("names its orbital and event")), "control: neither route nor event is refused: {refused:?}");
        let routed_alone = serde_json::json!({ "wire": true, "targetTrait": "Chat", "route": "/notes" });
        let unowned = plan_dispatch(&[text(".Chat."), value(serde_json::json!({})), value(routed_alone)], &inputs, None, "Chat");
        assert!(matches!(&unowned, DispatchPlan::Failed(f) if f.error.contains("names its orbital and event")), "control: a route names no orbital: {unowned:?}");
    }

    #[test]
    fn program_dispatch_refuses_a_malformed_or_unknown_request_option() {
        for (bad, why) in [
            (request(serde_json::json!({ "verb": "POST" })), "unsupported option \"verb\""),
            (request(serde_json::json!({ "stream": true })), "stream needs wire"),
            (request(serde_json::json!({ "framed": true })), "framed needs wire"),
            (request(serde_json::json!({ "wire": true, "framed": "yes" })), "option \"framed\" has the wrong shape"),
            (request(serde_json::json!({ "wire": "yes" })), "option \"wire\" has the wrong shape"),
            (request(serde_json::json!({ "input": 1 })), "option \"input\" has the wrong shape"),
            (request(serde_json::json!({ "client": "yes" })), "option \"client\" has the wrong shape"),
            (request(serde_json::json!({ "entityId": 3 })), "option \"entityId\" has the wrong shape"),
            (request(serde_json::json!({ "traits": [{ "trait": "Chat" }] })), "option \"traits\" has the wrong shape"),
            (request(serde_json::json!({ "mount": [{ "trait": "Chat", "event": "INIT", "extra": "x" }] })), "option \"mount\" has the wrong shape"),
            (request(serde_json::json!({ "clientId": false })), "option \"clientId\" has the wrong shape"),
            (request(serde_json::json!({ "route": 1 })), "option \"route\" has the wrong shape"),
            (request(serde_json::json!({ "locale": [] })), "option \"locale\" has the wrong shape"),
            (request(serde_json::json!({ "delivery": "x" })), "option \"delivery\" has the wrong shape"),
            (request(serde_json::json!({ "dispatchLog": 1 })), "option \"dispatchLog\" has the wrong shape"),
            (request(serde_json::json!({ "viewer": "u1" })), "option \"viewer\" has the wrong shape"),
            (request(serde_json::json!({ "sight": "gone" })), "option \"sight\" has the wrong shape"),
            (request(serde_json::json!({ "framesSince": "3" })), "option \"framesSince\" has the wrong shape"),
            (request(serde_json::json!({ "framesSince": -1 })), "option \"framesSince\" has the wrong shape"),
            (request(serde_json::json!({ "entityByTrait": [] })), "option \"entityByTrait\" has the wrong shape"),
            (serde_json::json!({ "wire": true, "event": "ADD_NOTE" }), "names its orbital and event"),
            (request(serde_json::json!({ "orbital": "" })), "option \"orbital\" has the wrong shape"),
            (request(serde_json::json!({ "targetTrait": "Other" })), "is not the request's 'Desk.Other.ADD_NOTE'"),
        ] {
            let plan = plan_request(bad.clone());
            assert!(matches!(&plan, DispatchPlan::Failed(f) if f.error.contains(why)), "{bad}: {plan:?}");
        }
        assert!(matches!(plan_request(request(serde_json::json!({ "traits": null }))), DispatchPlan::Request { .. }), "control: null traits is discovery");
    }

    #[test]
    fn the_dispatch_target_options_and_the_bus_excluded_events_are_the_operator_table_s() {
        let data = crate::language_data::operator_data().expect("the installed operator table");
        let table: Json = from_json_str(&data.operators).unwrap();
        let listed = |op: &str, field: &str| -> Vec<String> {
            table["operators"][op][field].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect()
        };
        assert_eq!(request_target_options(), listed("program/dispatch", "targetOptions").as_slice());
        assert_eq!(crate::events::bus_excluded_events(), listed("emit", "busExcluded").as_slice());
        assert_eq!(crate::events::kernel_produced_events(), listed("emit", "kernelProduced").as_slice());
        assert!(crate::events::is_bus_excluded_event("$MOUNT"));
        assert!(!crate::events::is_bus_excluded_event("SAVE"), "control: an ordinary event is delivered");
    }

    #[test]
    fn a_program_s_dispatch_facts_install_once_and_conflicting_ones_are_refused() {
        use crate::language::registry::{install_dispatch_facts, DispatchFacts};
        let facts = |excluded: &[&str]| DispatchFacts {
            bus_excluded: excluded.iter().map(|e| e.to_string()).collect(),
            target_options: vec!["orbital".into(), "targetTrait".into(), "event".into()],
        };
        assert_eq!(install_dispatch_facts(facts(&["INIT", "LOAD", "$MOUNT"])), Ok(()));
        assert_eq!(install_dispatch_facts(facts(&["INIT", "LOAD", "$MOUNT"])), Ok(()), "a second program with the same facts");
        let conflict = install_dispatch_facts(facts(&["INIT"]));
        assert!(conflict.is_err_and(|e| e.contains("already runs a program")), "control: different facts are refused");
    }

    #[test]
    fn the_emit_slots_are_every_emit_option_field_the_operator_table_declares() {
        let slots = crate::language::registry::emit_slots();
        for slot in ["success", "failure", "cancelled", "onMessage"] {
            assert!(slots.contains(slot), "{slot}: {slots:?}");
        }
        assert!(!slots.contains("onChange"), "control: the retired `ref` slot is no slot: {slots:?}");
        assert!(!slots.contains("onSave"), "control: a name no emit options declare is no slot: {slots:?}");
    }

    #[test]
    fn an_event_request_naming_no_target_is_addressed_at_the_calling_trait() {
        let inputs = external_inputs_of(&schema_of(&fixture()));
        let viewer = serde_json::json!({ "viewer": { "id": "u1" } });
        let plan = plan_dispatch(&[text("ADD_NOTE"), value(serde_json::json!({ "title": "x" })), value(viewer.clone())], &inputs, Some("Desk"), "Chat");
        let DispatchPlan::Request { payload, options } = &plan else { panic!("{plan:?}") };
        assert_eq!(as_json(payload), serde_json::json!({ "title": "x" }));
        for (key, expected) in [("orbital", "Desk"), ("targetTrait", "Chat"), ("event", "ADD_NOTE")] {
            assert_eq!(options.get(key).and_then(Value::as_str), Some(expected), "{key}");
        }
        assert_eq!(options.get("viewer").map(as_json), Some(serde_json::json!({ "id": "u1" })));
        let undeclared = plan_dispatch(&[text("NOT_AN_INPUT"), value(serde_json::json!({})), value(viewer.clone())], &inputs, Some("Desk"), "Chat");
        assert!(matches!(&undeclared, DispatchPlan::Request { options, .. } if options.get("event").and_then(Value::as_str) == Some("NOT_AN_INPUT")), "the calling trait's own event needs no input declaration: {undeclared:?}");
        for (address, orbital, why) in [
            ("Chat.ADD_NOTE", Some("Desk"), "a request addressed at the calling trait names a bare event"),
            ("ADD_NOTE", None, "a request addressed at the calling trait needs the trait's orbital"),
        ] {
            let plan = plan_dispatch(&[text(address), value(serde_json::json!({})), value(viewer.clone())], &inputs, orbital, "Chat");
            assert!(matches!(&plan, DispatchPlan::Failed(f) if f.error.contains(why)), "{address}: {plan:?}");
        }
        let partial = plan_dispatch(&[text("ADD_NOTE"), value(serde_json::json!({})), value(serde_json::json!({ "event": "ADD_NOTE", "wire": true }))], &inputs, Some("Desk"), "Chat");
        assert!(matches!(&partial, DispatchPlan::Failed(f) if f.error.contains("names its orbital and event")), "control: a partly named target is still refused: {partial:?}");
        let control = plan_dispatch(&[text("ADD_NOTE"), value(serde_json::json!({ "title": "x" }))], &inputs, Some("Desk"), "Chat");
        assert!(matches!(control, DispatchPlan::Dispatch { .. }), "control: no request option is the declared-input dispatch: {control:?}");
    }
}
