use orbital_core_base::ir::effects::{OirEffect, OirFetch};
use orbital_core_base::ir::expr::{OirBinaryOp, OirExpr};
use orbital_core_base::schema::sexpr::SExpression;

use super::options::{
    call_service_layout, fetch_layout, fetch_positional, option_field, persist_layout, watch_layout, FetchArgs,
    NAVIGATE_OPTIONS_AT, NAVIGATE_PARAMS_AT, PROMPT_OPTIONS_AT, SUBJECT_OPTIONS_AT,
};

type Pair<'a> = (&'a SExpression, &'a OirExpr);

/// Each child expression of `source` with the node `lowered` holds for it, read from how lowering builds `lowered`.
/// A variant whose children cannot be matched exactly answers nothing: the lowered fold of three or more
/// `and`/`or` operands is matched along its left spine, the effects other than `set` and `emit` are not
/// matched, and `Map`, `Filter` and `Reduce` are never built from a source list.
pub fn paired_children<'a>(source: &'a SExpression, lowered: &'a OirExpr) -> Vec<Pair<'a>> {
    match lowered {
        OirExpr::Null
        | OirExpr::Bool { .. }
        | OirExpr::Number { .. }
        | OirExpr::String { .. }
        | OirExpr::Binding { .. }
        | OirExpr::Map { .. }
        | OirExpr::Filter { .. }
        | OirExpr::Reduce { .. } => Vec::new(),
        OirExpr::Array { items } => array_pairs(source, items),
        OirExpr::Object { fields } => match source {
            SExpression::Object(source_fields) => source_fields
                .iter()
                .filter_map(|(key, child)| fields.get(key.as_str()).map(|lowered_child| (child, lowered_child)))
                .collect(),
            _ => Vec::new(),
        },
        OirExpr::BinaryOp { op, left, right } => {
            let Some(args) = call_args(source) else {
                return Vec::new();
            };
            match args.len() {
                0 | 1 => Vec::new(),
                2 => vec![(&args[0], &**left), (&args[1], &**right)],
                count if matches!(op, OirBinaryOp::And | OirBinaryOp::Or) => fold_pairs(args, count, left, right),
                _ => vec![(&args[0], &**left), (&args[1], &**right)],
            }
        }
        OirExpr::UnaryOp { operand, .. } => match call_args(source) {
            Some([arg, ..]) => vec![(arg, &**operand)],
            _ => Vec::new(),
        },
        OirExpr::Conditional { condition, then_branch, else_branch } => match call_args(source) {
            Some([cond, then, otherwise, ..]) => {
                vec![(cond, &**condition), (then, &**then_branch), (otherwise, &**else_branch)]
            }
            _ => Vec::new(),
        },
        OirExpr::Call { function, args: lowered_args } => call_pairs(source, function, lowered_args),
        OirExpr::Lambda { body, .. } => match call_args(source) {
            Some([.., last]) => vec![(last, &**body)],
            _ => Vec::new(),
        },
        OirExpr::Effect { effect } => effect_pairs(source, effect),
    }
}

fn call_args(source: &SExpression) -> Option<&[SExpression]> {
    match source {
        SExpression::Array(items) if matches!(items.first(), Some(SExpression::String(_))) => Some(&items[1..]),
        _ => None,
    }
}

fn array_pairs<'a>(source: &'a SExpression, lowered: &'a [OirExpr]) -> Vec<Pair<'a>> {
    let SExpression::Array(items) = source else {
        return Vec::new();
    };
    let elements: &[SExpression] = if items.len() == lowered.len() + 1
        && matches!(items.first(), Some(SExpression::String(head)) if head.as_str() == "list")
    {
        &items[1..]
    } else if items.len() == lowered.len() {
        &items[..]
    } else {
        return Vec::new();
    };
    elements.iter().zip(lowered.iter()).collect()
}

fn fold_pairs<'a>(
    args: &'a [SExpression],
    count: usize,
    left: &'a OirExpr,
    right: &'a OirExpr,
) -> Vec<Pair<'a>> {
    let mut out = Vec::with_capacity(count);
    let mut node_left = left;
    let mut node_right = right;
    for index in (2..count).rev() {
        out.push((&args[index], node_right));
        match node_left {
            OirExpr::BinaryOp { left, right, .. } => {
                node_left = &**left;
                node_right = &**right;
            }
            _ => return Vec::new(),
        }
    }
    out.push((&args[1], node_right));
    out.push((&args[0], node_left));
    out.reverse();
    out
}

fn call_pairs<'a>(source: &'a SExpression, function: &str, lowered_args: &'a [OirExpr]) -> Vec<Pair<'a>> {
    let Some(args) = call_args(source) else {
        return Vec::new();
    };
    if function == "let" {
        return let_pairs(args, lowered_args);
    }
    if args.len() != lowered_args.len() {
        return Vec::new();
    }
    args.iter()
        .zip(lowered_args.iter())
        .map(|(arg, lowered)| match lowered {
            OirExpr::Lambda { body, .. } if !is_fn_form(arg) => (arg, &**body),
            _ => (arg, lowered),
        })
        .collect()
}

fn is_fn_form(source: &SExpression) -> bool {
    matches!(source, SExpression::Array(form) if matches!(form.first(), Some(SExpression::String(head)) if head.as_str() == "fn"))
}

fn let_pairs<'a>(args: &'a [SExpression], lowered_args: &'a [OirExpr]) -> Vec<Pair<'a>> {
    let (Some(SExpression::Array(pairs)), Some(OirExpr::Array { items: lowered_pairs })) =
        (args.first(), lowered_args.first())
    else {
        return Vec::new();
    };
    if pairs.len() != lowered_pairs.len() || args.len() != lowered_args.len() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (pair, lowered_pair) in pairs.iter().zip(lowered_pairs.iter()) {
        if let (SExpression::Array(kv), OirExpr::Array { items }) = (pair, lowered_pair) {
            if let (Some(value), Some(lowered_value)) = (kv.get(1), items.get(1)) {
                out.push((value, lowered_value));
            }
        }
    }
    out.extend(args[1..].iter().zip(lowered_args[1..].iter()));
    out
}

fn effect_pairs<'a>(source: &'a SExpression, effect: &'a OirEffect) -> Vec<Pair<'a>> {
    let Some(args) = call_args(source) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    match effect {
        OirEffect::Set { .. }
        | OirEffect::SetDynamic { .. }
        | OirEffect::Emit { .. }
        | OirEffect::Fetch { .. }
        | OirEffect::Persist { .. }
        | OirEffect::PersistBatch { .. } => data_pairs(&mut out, args, effect),
        OirEffect::Navigate { .. } | OirEffect::Log { .. } | OirEffect::Custom { .. } => {
            app_pairs(&mut out, args, effect)
        }
        OirEffect::CallService { .. }
        | OirEffect::CancelCall { .. }
        | OirEffect::RandomBytes { .. }
        | OirEffect::Os { .. }
        | OirEffect::CredentialStatus { .. }
        | OirEffect::CredentialForget { .. }
        | OirEffect::CredentialConnect { .. }
        | OirEffect::AccessCheck { .. }
        | OirEffect::CredentialAdmin { .. } => host_pairs(&mut out, args, effect),
        OirEffect::OsWatchFiles { .. }
        | OirEffect::OsWatchProcess { .. }
        | OirEffect::OsWatchPort { .. }
        | OirEffect::OsWatchCron { .. }
        | OirEffect::OsWatchSignal { .. }
        | OirEffect::OsWatchEnv { .. } => watch_pairs(&mut out, args, effect),
        OirEffect::BrowserOpenFilePicker { .. }
        | OirEffect::BrowserGeolocationCurrent { .. }
        | OirEffect::BrowserClipboardWrite { .. }
        | OirEffect::BrowserPageFacts { .. }
        | OirEffect::BrowserPrompt { .. }
        | OirEffect::BrowserEmbed { .. }
        | OirEffect::BrowserTab { .. }
        | OirEffect::BrowserCameraCapture { .. }
        | OirEffect::BrowserScanCode { .. } => browser_pairs(&mut out, args, effect),
        OirEffect::NavigateBack
        | OirEffect::RenderUi { .. }
        | OirEffect::Spawn { .. }
        | OirEffect::Despawn { .. }
        | OirEffect::BrowserClipboardRead { .. }
        | OirEffect::BrowserPushSubscribe { .. } => {}
    }
    out
}

fn data_pairs<'a>(out: &mut Vec<Pair<'a>>, args: &'a [SExpression], effect: &'a OirEffect) {
    match effect {
        OirEffect::Set { value, .. } => push(out, args.get(1), value),
        OirEffect::SetDynamic { target, value, .. } => {
            push(out, args.first(), target);
            push(out, args.get(1), value);
        }
        OirEffect::Emit { payload: Some(payload), .. } => push(out, args.get(1), payload),
        OirEffect::Fetch(fetch) => {
            let OirFetch { id, filter, order_by, offset, limit, nearest, .. } = &**fetch;
            match fetch_layout(args) {
                FetchArgs::Options(options) => {
                    push_opt(out, options.get("id"), id);
                    push_opt(out, options.get("filter"), filter);
                    push_opt(out, options.get("orderBy"), order_by);
                    push_opt(out, options.get("offset"), offset);
                    push_opt(out, options.get("limit"), limit);
                    push_opt(out, options.get("nearest"), nearest);
                }
                FetchArgs::Id(source) => push_opt(out, Some(source), id),
                FetchArgs::Positional => {
                    let [filter_source, order_source, limit_source] = fetch_positional(args);
                    push_opt(out, filter_source, filter);
                    push_opt(out, order_source, order_by);
                    push_opt(out, limit_source, limit);
                }
            }
        }
        OirEffect::Persist { data, .. } => push(out, persist_layout(args).0, data),
        OirEffect::PersistBatch { ops, .. } => batch_pairs(out, args.get(1), ops),
        _ => {}
    }
}

fn app_pairs<'a>(out: &mut Vec<Pair<'a>>, args: &'a [SExpression], effect: &'a OirEffect) {
    match effect {
        OirEffect::Navigate { path, params, crumb, replace } => {
            push(out, args.first(), path);
            push_opt(out, args.get(NAVIGATE_PARAMS_AT), params);
            push_opt(out, option_field(args.get(NAVIGATE_OPTIONS_AT), "crumb"), crumb);
            push_opt(out, option_field(args.get(NAVIGATE_OPTIONS_AT), "replace"), replace);
        }
        OirEffect::Log { message, .. } => push(out, args.first(), message),
        OirEffect::Custom { args: lowered_args, .. } => {
            for (index, arg) in args.iter().enumerate() {
                if let Some(lowered) = lowered_args.get(format!("arg{index}").as_str()) {
                    out.push((arg, lowered));
                }
            }
        }
        _ => {}
    }
}

fn host_pairs<'a>(out: &mut Vec<Pair<'a>>, args: &'a [SExpression], effect: &'a OirEffect) {
    match effect {
        OirEffect::CallService { args: payload, key, .. } => {
            let (payload_source, envelope) = call_service_layout(args);
            push(out, payload_source, payload);
            push_opt(out, envelope.and_then(|options| options.get("key")), key);
        }
        OirEffect::CancelCall { key } => push(out, args.first(), key),
        OirEffect::RandomBytes { bytes, key, .. } => {
            push(out, args.first(), bytes);
            push_opt(out, option_field(args.get(SUBJECT_OPTIONS_AT), "key"), key);
        }
        OirEffect::Os { op, args: lowered_args, key, .. } => {
            if let Ok((positional, envelope)) = orbital_core_base::os::split_envelope(*op, args) {
                out.extend(positional.iter().zip(lowered_args.iter()));
                if let (Some(source_key), Some(lowered_key)) = (envelope.and_then(|obj| obj.get("key")), key) {
                    out.push((source_key, lowered_key));
                }
            }
        }
        OirEffect::CredentialStatus { credential, .. } | OirEffect::CredentialForget { credential, .. } => {
            push(out, args.first(), credential);
        }
        OirEffect::CredentialConnect { request, .. } | OirEffect::AccessCheck { request, .. } => {
            push(out, args.first(), request);
        }
        OirEffect::CredentialAdmin { op, request, .. } => {
            if op.takes_request() {
                push(out, args.first(), request);
            }
        }
        _ => {}
    }
}

fn watch_pairs<'a>(out: &mut Vec<Pair<'a>>, args: &'a [SExpression], effect: &'a OirEffect) {
    let tail = args.get(1..).unwrap_or(&[]);
    match effect {
        OirEffect::OsWatchFiles { glob, options, .. } => {
            push(out, args.first(), glob);
            push_opt(out, watch_layout(tail).0, options);
        }
        OirEffect::OsWatchProcess { name, subcommand, .. } => {
            push(out, args.first(), name);
            push_opt(out, watch_layout(tail).0, subcommand);
        }
        OirEffect::OsWatchPort { port, protocol, .. } => {
            push(out, args.first(), port);
            push_opt(out, watch_layout(tail).0, protocol);
        }
        OirEffect::OsWatchCron { expression, .. } => push(out, args.first(), expression),
        OirEffect::OsWatchSignal { signal, .. } => push(out, args.first(), signal),
        OirEffect::OsWatchEnv { variable, .. } => push(out, args.first(), variable),
        _ => {}
    }
}

fn browser_pairs<'a>(out: &mut Vec<Pair<'a>>, args: &'a [SExpression], effect: &'a OirEffect) {
    match effect {
        OirEffect::BrowserOpenFilePicker { options, .. } | OirEffect::BrowserGeolocationCurrent { options, .. } => {
            push_opt(out, watch_layout(args).0, options);
        }
        OirEffect::BrowserClipboardWrite { text, .. } => push(out, args.first(), text),
        OirEffect::BrowserPageFacts { key, .. } => {
            push_opt(out, option_field(args.get(SUBJECT_OPTIONS_AT), "key"), key);
        }
        OirEffect::BrowserPrompt { text, schema, key, .. } => {
            push(out, args.first(), text);
            push(out, args.get(1), schema);
            push_opt(out, option_field(args.get(PROMPT_OPTIONS_AT), "key"), key);
        }
        OirEffect::BrowserEmbed { texts, key, .. } => {
            push(out, args.first(), texts);
            push_opt(out, option_field(args.get(SUBJECT_OPTIONS_AT), "key"), key);
        }
        OirEffect::BrowserTab { request, key, .. } => {
            push(out, args.first(), request);
            push_opt(out, option_field(args.get(SUBJECT_OPTIONS_AT), "key"), key);
        }
        OirEffect::BrowserCameraCapture { facing, .. } => push(out, option_field(args.first(), "facing"), facing),
        OirEffect::BrowserScanCode { facing, formats, .. } => {
            push(out, option_field(args.first(), "facing"), facing);
            push(out, option_field(args.first(), "formats"), formats);
        }
        _ => {}
    }
}

fn push<'a>(out: &mut Vec<Pair<'a>>, source: Option<&'a SExpression>, lowered: &'a OirExpr) {
    if let Some(source) = source {
        out.push((source, lowered));
    }
}

fn push_opt<'a>(out: &mut Vec<Pair<'a>>, source: Option<&'a SExpression>, lowered: &'a Option<OirExpr>) {
    if let (Some(source), Some(lowered)) = (source, lowered) {
        out.push((source, lowered));
    }
}

/// Lowering wraps each op tuple of a batch in `list` (`op_tuple_paths`), so a tuple pairs element by element with the
/// wrapped call's operands.
fn batch_pairs<'a>(out: &mut Vec<Pair<'a>>, source: Option<&'a SExpression>, ops: &'a OirExpr) {
    let (Some(SExpression::Array(tuples)), OirExpr::Array { items }) = (source, ops) else {
        return;
    };
    if tuples.len() != items.len() {
        return;
    }
    for (tuple, lowered) in tuples.iter().zip(items.iter()) {
        match (tuple, lowered) {
            (SExpression::Array(elements), OirExpr::Call { function, args }) if function.as_str() == "list" && elements.len() == args.len() => {
                out.extend(elements.iter().zip(args.iter()));
            }
            _ => out.push((tuple, lowered)),
        }
    }
}
