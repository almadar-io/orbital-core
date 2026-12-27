//! Reading and refusing the option records of the guest ports.

#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::*;
use orbital_core_base::operator_options::ProgramDispatchOptions;

/// The guest handle `op`'s options record names (`{ guest }`), if any: `program/dispatch address payload options`,
/// `persist/read-named entity options`, `program/inputs options` and `program/self options`. A payload is never read for it.
pub(in crate::kernel) fn guest_option<'a>(op: &str, args: &'a [Value]) -> Option<&'a Value> {
    let options = match op {
        "program/dispatch" => args.get(2),
        "persist/read-named" => args.get(1),
        "store/sample" => args.first(),
        "program/inputs" | "program/self" | "program/tick" => args.first(),
        _ => None,
    };
    match options {
        Some(Value::Object(map)) => map.get("guest"),
        _ => None,
    }
}

/// The payload a `program/dispatch` into a guest gives.
pub(super) fn program_payload(args: &[Value]) -> Result<Value, AgentPortFailure> {
    let given = orbital_core_base::agent_ports::dispatch_arguments(args.get(1)).map_err(failure)?;
    refuse_awaiting_sidecar(&given)?;
    Ok(given)
}

pub(super) fn refuse_awaiting_sidecar(payload: &Value) -> Result<(), AgentPortFailure> {
    match super::awaiting_sidecar_refusal(payload) {
        Some(refusal) => Err(failure(format!("program/dispatch: {refusal}"))),
        None => Ok(()),
    }
}

pub(super) fn failure(message: impl Into<String>) -> AgentPortFailure {
    AgentPortFailure {
        error: message.into(),
        errors: Vec::new(),
    }
}

/// A guest refusal carrying its error kind, as the os and guest asks report one.
pub(super) fn guest_refusal(
    kind: orbital_core_base::os::OsErrorKind,
    message: impl Into<String>,
) -> AgentPortFailure {
    let refused = crate::agent_ports::guest_failure(kind, message);
    AgentPortFailure {
        error: refused.message,
        errors: refused.errors,
    }
}

/// The client session a `program/dispatch`, `program/tick` or `program/inputs` names in its options (EXEC-DIST-9):
/// absent, the program session.
pub(in crate::kernel) fn session_option(options: Option<&Value>, op: &str) -> Result<Option<String>, AgentPortFailure> {
    let Some(Value::Object(options)) = options else {
        return Ok(None);
    };
    match options.get("session") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(name)) if !name.is_empty() => Ok(Some(name.to_string())),
        Some(_) => Err(failure(format!("{op}: session names a client session, as non-empty text"))),
    }
}

/// `options.entityId` of a `program/dispatch` into a guest: the keyed row its delivery steps (EXEC-STEP-1a); absent or
/// empty, the target's default row.
pub(super) fn guest_row(args: &[Value]) -> Result<Option<String>, AgentPortFailure> {
    let Some(Value::Object(options)) = args.get(2) else {
        return Ok(None);
    };
    match options.get("entityId") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(row)) if row.is_empty() => Ok(None),
        Some(Value::String(row)) => Ok(Some(row.to_string())),
        Some(_) => Err(failure("program/dispatch: options.entityId names the guest row the delivery steps, as text")),
    }
}

/// Whether a `program/dispatch`'s options give an `entity` seed; an option given as null is not given.
fn gives_entity(args: &[Value]) -> bool {
    matches!(args.get(2), Some(Value::Object(options)) if !matches!(options.get("entity"), None | Some(Value::Null)))
}

/// `options.entity` of a `program/dispatch` into a guest, with the options as read: the fields merged over the addressed
/// trait's `@entity` from its step on. `cross` takes the record across to the guest, as a payload crosses. Absent: none.
pub(super) fn entity_seed(
    args: &[Value],
    cross: impl FnOnce(&Value) -> Result<Value, AgentPortFailure>,
) -> Result<Option<(EntitySeed, ProgramDispatchOptions)>, AgentPortFailure> {
    if !gives_entity(args) {
        return Ok(None);
    }
    let read = ProgramDispatchOptions::read(args.get(2)).map_err(|refused| invalid(&refused.to_string()))?;
    let crossed = read.entity.as_ref().map(cross).transpose()?;
    match crossed.as_ref().map(value_to_json) {
        Some(serde_json::Value::Object(fields)) => Ok(Some((fields, read))),
        _ => Err(invalid("program/dispatch: `entity` is a record of field values")),
    }
}

/// The options of a `.lolo` leg: a `lolo` given as other than null (a native leg says `lolo: null`).
pub(super) fn lolo_leg_options(args: &[Value]) -> Option<&ValueMap> {
    match args.get(2) {
        Some(Value::Object(options)) if options.get("lolo").is_some_and(|lolo| !matches!(lolo, Value::Null)) => Some(options),
        _ => None,
    }
}

/// The options of an events request: they name `orbital`, as a served program/dispatch request does, even as null.
pub(super) fn events_request_options(args: &[Value]) -> Option<&ValueMap> {
    match args.get(2) {
        Some(Value::Object(options)) if options.contains_key("orbital") => Some(options),
        _ => None,
    }
}

/// An `entity` seed frames a step of a guest: a `program/dispatch` naming no guest that gives one is refused.
pub(in crate::kernel) fn refuse_unaddressed_seed(args: &[Value]) -> Option<AgentPortFailure> {
    gives_entity(args).then(|| invalid("program/dispatch: `entity` seeds a step of a guest, named with `{ guest }`"))
}

/// The `crumb` option of a route mount: the crumb of the navigate that opened the route, as text. Absent: none.
pub(super) fn crumb_option(value: Option<&Value>, op: &str) -> Result<Option<String>, AgentPortFailure> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(crumb)) => Ok(Some(crumb.to_string())),
        Some(_) => Err(failure(format!("{op}: `crumb` is the navigate's crumb, as text"))),
    }
}

pub(super) fn guest_ask(options: Option<&Value>, viewer: Option<&str>) -> Result<GuestAsk, AgentPortFailure> {
    let Some(Value::Object(options)) = options else {
        return Ok(GuestAsk::Dispatch);
    };
    // Its opener's session keeps a guest with no host of its own: what a page says of itself runs nothing here.
    if options.get("sight").is_some_and(|sight| !matches!(sight, Value::Null)) {
        return Ok(GuestAsk::Dispatch);
    }
    let flag = |name: &str| flag_option(options.get(name), "program/dispatch", name, failure).map(|flag| flag.unwrap_or(false));
    let (request, end) = (flag("request")?, flag("end")?);
    let route = route_option(options.get("route"), "program/dispatch: a request's")?;
    let mount = match options.get("mount") {
        None | Some(Value::Null) => None,
        Some(Value::Array(seeds)) => Some(
            seeds
                .view()
                .iter()
                .map(|seed| {
                    let named = |field: &str| seed.get(field).and_then(Value::as_str);
                    match (named("trait"), named("event").and_then(crate::effects::response::LifecycleEvent::parse)) {
                        (Some(trait_name), Some(event)) => Ok(MountSeed { r#trait: trait_name.to_string(), event }),
                        _ => Err(failure("program/dispatch: a request's `mount` is a list of { trait, event }, each event INIT, LOAD or $MOUNT")),
                    }
                })
                .collect::<Result<Vec<_>, _>>()?,
        ),
        Some(_) => return Err(failure("program/dispatch: a request's `mount` is a list of { trait, event }")),
    };
    let crumb = crumb_option(options.get("crumb"), "program/dispatch")?;
    if (route.is_some() || mount.is_some() || crumb.is_some()) && !request {
        return Err(failure("program/dispatch: `route`, `crumb` and `mount` name a client request's page; they need `request: true`"));
    }
    crumb_needs_route(crumb.as_deref(), route.as_deref(), "a request")?;
    match (request, end, viewer) {
        (false, false, _) => Ok(GuestAsk::Dispatch),
        (true, true, _) => Err(failure("program/dispatch: a request and a session's end are two calls")),
        (_, _, None) => Err(failure("program/dispatch: `request` and `end` act for a client session: name its `session`")),
        (true, false, Some(_)) => Ok(GuestAsk::Request(RequestPage { route, crumb, mount })),
        (false, true, Some(_)) => Ok(GuestAsk::End),
    }
}

/// A `route` option: the path, as text. Absent: none.
pub(super) fn route_option(value: Option<&Value>, subject: &str) -> Result<Option<String>, AgentPortFailure> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(route)) => Ok(Some(route.to_string())),
        Some(_) => Err(route_refused(subject)),
    }
}

pub(super) fn route_refused(subject: &str) -> AgentPortFailure {
    failure(format!("{subject} `route` is a path string"))
}

pub(super) fn crumb_needs_route(crumb: Option<&str>, route: Option<&str>, opening: &str) -> Result<(), AgentPortFailure> {
    if crumb.is_some() && route.is_none() {
        return Err(failure(format!("program/dispatch: `crumb` is the crumb of the route {opening} opens; it needs `route`")));
    }
    Ok(())
}

/// A true-or-false option. Absent or null: none. `refuse` makes the failure the operation gives.
pub(super) fn flag_option(value: Option<&Value>, op: &str, name: &str, refuse: fn(String) -> AgentPortFailure) -> Result<Option<bool>, AgentPortFailure> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(flag)) => Ok(Some(*flag)),
        Some(_) => Err(refuse(format!("{op}: `{name}` is true or false"))),
    }
}

/// The `drawSeed` option of `program/open`, in either role. Absent or null: none.
pub(super) fn draw_seed_option(value: Option<&Value>) -> Result<Option<String>, AgentPortFailure> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(seed)) if !seed.is_empty() => Ok(Some(seed.to_string())),
        Some(_) => Err(invalid("program/open: `drawSeed` is non-empty text")),
    }
}

/// The `leg` a `.lolo` leg verb names.
pub(super) fn leg_option<'a>(options: &'a ValueMap, verb: &str) -> Result<&'a str, AgentPortFailure> {
    options.get("leg").and_then(Value::as_str).ok_or_else(|| failure(format!("program/dispatch: {{ lolo: \"{verb}\" }} names the leg begin opened")))
}

/// `Orbital.Trait.EVENT`, `Trait.EVENT` or `EVENT` as `(trait, event)`; `None` when it is none of them.
pub(super) fn parse_address(address: &str) -> Option<(Option<&str>, &str)> {
    let parts: Vec<&str> = address.split('.').collect();
    match parts.as_slice() {
        [_, trait_name, event] | [trait_name, event] => Some((Some(*trait_name), *event)),
        [event] => Some((None, *event)),
        _ => None,
    }
}

/// The address a `program/dispatch` into a guest with its own kernel names, parsed.
pub(super) fn guest_address(args: &[Value]) -> Result<(Option<&str>, &str), AgentPortFailure> {
    let Some(Value::String(address)) = args.first() else {
        return Err(failure("program/dispatch: a guest address is `Orbital.Trait.EVENT` or `Trait.EVENT`"));
    };
    parse_address(address.as_str()).ok_or_else(|| {
        failure(format!("program/dispatch: '{}' is not `Orbital.Trait.EVENT`, `Trait.EVENT` or `EVENT`", address.as_str()))
    })
}

/// The handle text of a guest, as `program/open` answered it.
pub(in crate::kernel) fn guest_handle<'a>(handle: &'a Value, op: &str) -> Result<&'a str, AgentPortFailure> {
    let Value::String(name) = handle else {
        return Err(failure(format!("{op}: guest must be the handle program/open answered")));
    };
    Ok(name.as_str())
}

/// The `guest` an operation's options record names.
pub(super) fn named_guest<'a>(options: &'a ValueMap, op: &str) -> Result<&'a Value, AgentPortFailure> {
    options.get("guest").ok_or_else(|| failure(format!("{op}: name the `guest` program/open answered")))
}

pub(super) fn invalid(message: &str) -> AgentPortFailure {
    guest_refusal(orbital_core_base::os::OsErrorKind::Invalid, message)
}

pub(super) fn serve_option(value: Option<&Value>, test_hosts: bool) -> Result<bool, AgentPortFailure> {
    let serve = match value {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) if test_hosts => true,
        Some(Value::Bool(true)) => {
            return Err(guest_refusal(
                orbital_core_base::os::OsErrorKind::Denied,
                "program/open: `serve` opens a test-only served guest, which only a replay kernel (program/step, as orb goldens runs it) may open",
            ))
        }
        Some(_) => return Err(failure("program/open: `serve` is true or false")),
    };
    Ok(serve)
}

pub(super) fn log_option(value: Option<&Value>) -> Result<Option<serde_json::Map<String, serde_json::Value>>, AgentPortFailure> {
    let log_tags = match value {
        None | Some(Value::Null) => None,
        Some(Value::Object(tags)) if tags.values().all(|v| matches!(v, Value::String(_))) => Some(
            tags.iter()
                .filter_map(|(key, value)| match value {
                    Value::String(text) => Some((key.to_string(), serde_json::Value::String(text.to_string()))),
                    _ => None,
                })
                .collect::<serde_json::Map<String, serde_json::Value>>(),
        ),
        Some(_) => return Err(invalid("program/open: `log` is a record of text values")),
    };
    Ok(log_tags)
}

pub(super) fn client_kernel_option(value: Option<&Value>, lolo: bool) -> Result<Option<(orbital_core_base::schema::DispatchKernel, Option<Value>)>, AgentPortFailure> {
    let client_kernel = match value {
        None | Some(Value::Null) => None,
        Some(named) if lolo => Some((
            orbital_core_base::json_value::from_json_value::<orbital_core_base::schema::DispatchKernel>(&orbital_core_base::json_value::value_to_json(named))
                .map_err(|e| guest_refusal(orbital_core_base::os::OsErrorKind::Invalid, format!("program/open: `clientKernel` is {{ trait, mount, program? }}: {e}")))?,
            named.get("program").filter(|program| !matches!(program, Value::Null)).cloned(),
        )),
        Some(_) => return Err(invalid("program/open: `clientKernel` names the .lolo kernel a client program dispatches through; it needs kernel: \"lolo\"")),
    };
    Ok(client_kernel)
}

pub(super) fn withhold_option(value: Option<&Value>) -> Result<Vec<GuestWithhold>, AgentPortFailure> {
    let withhold_refusal = "program/open: `withhold` is a list of \"listen\" and \"self-signal\"";
    let withhold = match value {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(kinds)) => kinds
            .view()
            .iter()
            .map(|kind| match kind.as_ref() {
                Value::String(word) if word.as_str() == "listen" => Ok(GuestWithhold::Listen),
                Value::String(word) if word.as_str() == "self-signal" => Ok(GuestWithhold::SelfSignal),
                _ => Err(invalid(withhold_refusal)),
            })
            .collect::<Result<Vec<_>, _>>()?,
        Some(_) => return Err(invalid(withhold_refusal)),
    };
    Ok(withhold)
}

pub(super) fn env_option(value: Option<&Value>) -> Result<Vec<(String, Option<String>)>, AgentPortFailure> {
    let env = match value {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Object(fields)) => fields
            .iter()
            .map(|(name, value)| match value {
                Value::Null => Ok((name.to_string(), None)),
                Value::String(text) => Ok((name.to_string(), Some(text.to_string()))),
                _ => Err(failure("program/open: an `env` value is text, or null for unset")),
            })
            .collect::<Result<_, _>>()?,
        Some(_) => return Err(failure("program/open: `env` is a record of variable names")),
    };
    Ok(env)
}
