use orbital_core_base::ir::effects::OirEffect;
use orbital_core_base::ir::expr::{OirBinaryOp, OirExpr};
use orbital_core_base::schema::sexpr::SExpression;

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
        OirEffect::Set { value, .. } => push(&mut out, args.get(1), value),
        OirEffect::SetDynamic { target, value, .. } => {
            push(&mut out, args.first(), target);
            push(&mut out, args.get(1), value);
        }
        OirEffect::Emit { payload: Some(payload), .. } => push(&mut out, args.get(1), payload),
        OirEffect::Emit { payload: None, .. } => {}
        OirEffect::Fetch { id, filter, order_by, offset, limit, nearest, .. } => match args.get(1) {
            Some(options @ SExpression::Object(_)) => {
                push_opt(&mut out, field(Some(options), "id"), id);
                push_opt(&mut out, field(Some(options), "filter"), filter);
                push_opt(&mut out, field(Some(options), "orderBy"), order_by);
                push_opt(&mut out, field(Some(options), "offset"), offset);
                push_opt(&mut out, field(Some(options), "limit"), limit);
                push_opt(&mut out, field(Some(options), "nearest"), nearest);
            }
            _ if id.is_some() => push_opt(&mut out, args.get(1), id),
            _ => {
                push_opt(&mut out, args.get(1), filter);
                push_opt(&mut out, args.get(2), order_by);
                push_opt(&mut out, args.get(3), limit);
            }
        },
        OirEffect::Persist { data, .. } => {
            let mut data_end = args.len();
            if args.len() > 3 && matches!(args.last(), Some(SExpression::Object(obj)) if obj.contains_key("emit")) {
                data_end -= 1;
            }
            if data_end > 2 {
                push(&mut out, args.get(data_end - 1), data);
            }
        }
        OirEffect::PersistBatch { ops, .. } => batch_pairs(&mut out, args.get(1), ops),
        OirEffect::Navigate { path, params, crumb, replace } => {
            push(&mut out, args.first(), path);
            push_opt(&mut out, args.get(1), params);
            push_opt(&mut out, field(args.get(2), "crumb"), crumb);
            push_opt(&mut out, field(args.get(2), "replace"), replace);
        }
        OirEffect::NavigateBack | OirEffect::RenderUi { .. } => {}
        OirEffect::CallService { args: payload, key, .. } => {
            let mut args_end = args.len();
            let mut envelope = None;
            if args.len() > 3 {
                if let Some(last @ SExpression::Object(obj)) = args.last() {
                    if obj.contains_key("emit") || obj.contains_key("key") {
                        envelope = Some(last);
                        args_end -= 1;
                    }
                }
            }
            if args_end > 2 {
                push(&mut out, args.get(args_end - 1), payload);
            }
            push_opt(&mut out, field(envelope, "key"), key);
        }
        OirEffect::CancelCall { key } => push(&mut out, args.first(), key),
        OirEffect::RandomBytes { bytes, key, .. } => {
            push(&mut out, args.first(), bytes);
            push_opt(&mut out, field(args.get(1), "key"), key);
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
            push(&mut out, args.first(), credential);
        }
        OirEffect::CredentialConnect { request, .. } | OirEffect::AccessCheck { request, .. } => {
            push(&mut out, args.first(), request);
        }
        OirEffect::CredentialAdmin { op, request, .. } => {
            if op.takes_request() {
                push(&mut out, args.first(), request);
            }
        }
        OirEffect::Spawn { .. } | OirEffect::Despawn { .. } => {}
        OirEffect::Log { message, .. } => push(&mut out, args.first(), message),
        OirEffect::Custom { args: lowered_args, .. } => {
            for (index, arg) in args.iter().enumerate() {
                if let Some(lowered) = lowered_args.get(format!("arg{index}").as_str()) {
                    out.push((arg, lowered));
                }
            }
        }
        OirEffect::OsWatchFiles { glob, options, .. } => {
            push(&mut out, args.first(), glob);
            push_opt(&mut out, watch_trailing(args.get(1..).unwrap_or(&[])), options);
        }
        OirEffect::OsWatchProcess { name, subcommand, .. } => {
            push(&mut out, args.first(), name);
            push_opt(&mut out, watch_trailing(args.get(1..).unwrap_or(&[])), subcommand);
        }
        OirEffect::OsWatchPort { port, protocol, .. } => {
            push(&mut out, args.first(), port);
            push_opt(&mut out, watch_trailing(args.get(1..).unwrap_or(&[])), protocol);
        }
        OirEffect::OsWatchCron { expression, .. } => push(&mut out, args.first(), expression),
        OirEffect::OsWatchSignal { signal, .. } => push(&mut out, args.first(), signal),
        OirEffect::OsWatchEnv { variable, .. } => push(&mut out, args.first(), variable),
        OirEffect::BrowserOpenFilePicker { options, .. } | OirEffect::BrowserGeolocationCurrent { options, .. } => {
            push_opt(&mut out, watch_trailing(args), options);
        }
        OirEffect::BrowserClipboardRead { .. } | OirEffect::BrowserPushSubscribe { .. } => {}
        OirEffect::BrowserClipboardWrite { text, .. } => push(&mut out, args.first(), text),
        OirEffect::BrowserPageFacts { key, .. } => push_opt(&mut out, field(args.get(1), "key"), key),
        OirEffect::BrowserPrompt { text, schema, key, .. } => {
            push(&mut out, args.first(), text);
            push(&mut out, args.get(1), schema);
            push_opt(&mut out, field(args.get(2), "key"), key);
        }
        OirEffect::BrowserEmbed { texts, key, .. } => {
            push(&mut out, args.first(), texts);
            push_opt(&mut out, field(args.get(1), "key"), key);
        }
        OirEffect::BrowserTab { request, key, .. } => {
            push(&mut out, args.first(), request);
            push_opt(&mut out, field(args.get(1), "key"), key);
        }
        OirEffect::BrowserCameraCapture { facing, .. } => push(&mut out, field(args.first(), "facing"), facing),
        OirEffect::BrowserScanCode { facing, formats, .. } => {
            push(&mut out, field(args.first(), "facing"), facing);
            push(&mut out, field(args.first(), "formats"), formats);
        }
    }
    out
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

fn field<'a>(options: Option<&'a SExpression>, name: &str) -> Option<&'a SExpression> {
    match options {
        Some(SExpression::Object(fields)) => fields.get(name),
        _ => None,
    }
}

fn watch_trailing(tail: &[SExpression]) -> Option<&SExpression> {
    match tail {
        [] => None,
        [only] if matches!(only, SExpression::Object(obj) if obj.contains_key("emit")) => None,
        [first, ..] => Some(first),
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
