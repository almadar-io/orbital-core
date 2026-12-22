//! Which `.lolo` tokens are vocabulary, and of which family: the positional grammar over the tolerant token stream,
//! with the head sets the parser shares. A token with no role is an author name or opaque data.

#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use crate::lolo_lexer::{LoloToken, LoloTokenKind};

/// Statement heads whose `{}` declares `name : type` fields.
pub const FIELD_BLOCK_HEADS: &[&str] = &["entity", "type", "config", "params", "variants", "tokens", "event"];
/// Statement heads whose `{}` declares events with payload fields.
pub const EVENT_BLOCK_HEADS: &[&str] = &["listens", "emits"];
/// Reference-body heads whose `{}` maps author names to author names.
pub const NAME_MAP_HEADS: &[&str] = &["entities", "fields", "events", "roles"];
/// Statement heads whose value is an author name.
pub const NAME_VALUE_HEADS: &[&str] = &["initial"];
/// Words the next token names something after.
pub const NAME_INTRODUCING: &[&str] = &["app", "orbital", "entity", "trait", "state", "page", "type", "event", "uses", "theme", "as", "extend"];
/// Words no tick or config knob may be named: either one ends a brace-less block at them.
pub const BLOCK_KEYWORDS: &[&str] = &[
    "app",
    "orbital",
    "uses",
    "expects",
    "entity",
    "type",
    "trait",
    "state",
    "page",
    "emits",
    "listens",
    "ticks",
    "config",
    "initial",
    "from",
    "to",
    "for",
    "when",
    "with",
    "every",
];
/// Heads that end a brace-less trait body.
pub const TRAIT_END_HEADS: &[&str] = &["trait", "page", "orbital", "entity"];
/// Heads that end a state body.
pub const STATE_END_HEADS: &[&str] = &["state", "emits", "listens", "ticks", "config", "trait", "page", "entity", "orbital", "initial"];
/// Heads that end a brace-less orbital body.
pub const ORBITAL_END_HEADS: &[&str] = &["orbital", "app"];
const NAME_PUNCT: &[&str] = &["->", "-->", "→", ".", "--"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenRole {
    Keyword,
    /// A word after `=`: a keyword, or else a shape.
    KeywordOrShape,
    Type,
    Modifier,
    Head,
    Literal,
    Unit,
    ReservedEvent,
    Sigil,
    SigilOrAnnotation,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FrameKind {
    Root,
    Paren,
    Object,
    Array,
    Mods,
    TypeArray,
    BlockFields,
    BlockBody,
    BinderList,
    BinderPair,
    NameMap,
}

struct Frame {
    kind: FrameKind,
    stmt_head: Option<String>,
    block_head: Option<String>,
    after_colon: bool,
    saw_equals: bool,
    paren_head: Option<String>,
    binder_seen: bool,
    ref_body: bool,
}

impl Frame {
    fn new(kind: FrameKind) -> Self {
        Frame { kind, stmt_head: None, block_head: None, after_colon: false, saw_equals: false, paren_head: None, binder_seen: false, ref_body: false }
    }
}

fn is_expression(kind: FrameKind) -> bool {
    matches!(kind, FrameKind::Paren | FrameKind::Object | FrameKind::Array | FrameKind::BinderList | FrameKind::BinderPair)
}

fn paren_frame(frame: &Frame, prev: Option<&LoloToken>) -> FrameKind {
    if frame.kind == FrameKind::BinderList {
        return FrameKind::BinderPair;
    }
    if frame.kind == FrameKind::Paren
        && !frame.binder_seen
        && prev.is_some_and(|p| Some(p.text.as_str()) == frame.paren_head.as_deref())
        && matches!(frame.paren_head.as_deref(), Some("let" | "fn" | "lambda"))
    {
        return FrameKind::BinderList;
    }
    FrameKind::Paren
}

fn brace_frame(frame: &Frame, prev: Option<&LoloToken>) -> FrameKind {
    if is_expression(frame.kind) {
        return FrameKind::Object;
    }
    if frame.kind == FrameKind::NameMap
        || (frame.kind == FrameKind::BlockBody && frame.stmt_head.as_deref().is_some_and(|h| NAME_MAP_HEADS.contains(&h)))
    {
        return FrameKind::NameMap;
    }
    if frame.kind == FrameKind::BlockFields && prev.is_some_and(|p| p.text == "=") {
        return FrameKind::Object;
    }
    if frame.ref_body && frame.stmt_head.as_deref() == Some("config") {
        return FrameKind::Object;
    }
    if frame.block_head.as_deref().is_some_and(|h| EVENT_BLOCK_HEADS.contains(&h)) {
        return FrameKind::BlockFields;
    }
    if frame.kind == FrameKind::TypeArray {
        return FrameKind::BlockFields;
    }
    if frame.kind == FrameKind::BlockFields && frame.after_colon {
        return FrameKind::BlockFields;
    }
    match frame.stmt_head.as_deref() {
        Some(head) if FIELD_BLOCK_HEADS.contains(&head) => FrameKind::BlockFields,
        _ => FrameKind::BlockBody,
    }
}

fn bracket_frame(frame: &Frame, prev: Option<&LoloToken>) -> FrameKind {
    if frame.kind == FrameKind::NameMap {
        return FrameKind::NameMap;
    }
    if is_expression(frame.kind) {
        return FrameKind::Array;
    }
    if prev.is_some_and(|p| p.text == "=") {
        return FrameKind::Array;
    }
    if frame.after_colon {
        return if frame.kind == FrameKind::BlockFields { FrameKind::TypeArray } else { FrameKind::Array };
    }
    FrameKind::Mods
}

/// The role of each token of `source`'s tolerant stream, index for index.
pub fn token_roles(source: &str, tokens: &[LoloToken]) -> Vec<Option<TokenRole>> {
    let mut roles: Vec<Option<TokenRole>> = vec![None; tokens.len()];
    let mut stack: Vec<Frame> = vec![Frame::new(FrameKind::Root)];
    let mut prev: Option<usize> = None;

    for (index, token) in tokens.iter().enumerate() {
        if token.kind == LoloTokenKind::Comment {
            continue;
        }
        let prev_tok = prev.map(|p| &tokens[p]);
        prev = Some(index);
        let fi = stack.len() - 1;
        let starts_statement = match prev_tok {
            None => true,
            Some(p) => p.text == "{" || p.text == "}" || source[p.end..token.start].contains('\n'),
        };
        if starts_statement {
            let frame = &mut stack[fi];
            frame.stmt_head = None;
            frame.after_colon = false;
            frame.saw_equals = false;
        }

        if token.kind == LoloTokenKind::Punct {
            let child = |kind: FrameKind, f: &Frame| Frame {
                kind,
                stmt_head: None,
                block_head: f.stmt_head.clone(),
                after_colon: false,
                saw_equals: false,
                paren_head: None,
                binder_seen: false,
                ref_body: f.ref_body || f.saw_equals,
            };
            match token.text.as_str() {
                "(" | "@(" => {
                    let kind = paren_frame(&stack[fi], prev_tok);
                    let mut next = child(kind, &stack[fi]);
                    next.block_head = None;
                    stack.push(next);
                    if kind == FrameKind::BinderList {
                        stack[fi].binder_seen = true;
                    }
                }
                "{" => {
                    let kind = brace_frame(&stack[fi], prev_tok);
                    let next = child(kind, &stack[fi]);
                    stack.push(next);
                }
                "[" => {
                    let kind = bracket_frame(&stack[fi], prev_tok);
                    let next = child(kind, &stack[fi]);
                    stack.push(next);
                }
                ")" | "}" | "]" => {
                    if stack.len() > 1 {
                        stack.pop();
                    }
                    let top = stack.len() - 1;
                    stack[top].after_colon = false;
                    stack[top].saw_equals = false;
                }
                ":" => stack[fi].after_colon = true,
                "=" => {
                    stack[fi].after_colon = false;
                    stack[fi].saw_equals = true;
                }
                "," => {
                    let frame = &mut stack[fi];
                    frame.after_colon = false;
                    frame.saw_equals = false;
                    frame.stmt_head = None;
                }
                _ => {}
            }
            continue;
        }

        let kind = stack[fi].kind;
        let opaque = matches!(kind, FrameKind::Object | FrameKind::Array | FrameKind::BinderList | FrameKind::NameMap)
            || (kind == FrameKind::BinderPair && prev_tok.is_some_and(|p| p.text == "("));

        match token.kind {
            LoloTokenKind::Sigil => {
                roles[index] = Some(if opaque || kind == FrameKind::Paren { TokenRole::Sigil } else { TokenRole::SigilOrAnnotation });
                continue;
            }
            LoloTokenKind::PayloadSigil | LoloTokenKind::String | LoloTokenKind::Number => continue,
            LoloTokenKind::Literal => {
                if !opaque {
                    roles[index] = Some(TokenRole::Literal);
                }
                continue;
            }
            _ => {}
        }

        let prev_text = prev_tok.map(|p| &source[p.start..p.end]);
        let after_name = prev_text.is_some_and(|t| NAME_INTRODUCING.contains(&t) || NAME_PUNCT.contains(&t));

        if token.text == "INIT" && !opaque && !stack[fi].saw_equals {
            roles[index] = Some(TokenRole::ReservedEvent);
            if stack[fi].stmt_head.is_none() {
                stack[fi].stmt_head = Some(token.text.clone());
            }
            continue;
        }

        if !opaque && !starts_statement && prev_tok.is_some_and(|p| p.kind == LoloTokenKind::Number) {
            roles[index] = Some(TokenRole::Unit);
            continue;
        }

        match kind {
            FrameKind::Paren => {
                if prev_text == Some("(") {
                    stack[fi].paren_head = Some(token.text.clone());
                    roles[index] = Some(TokenRole::Head);
                }
            }
            FrameKind::BinderList | FrameKind::BinderPair | FrameKind::Object | FrameKind::Array | FrameKind::NameMap => {}
            FrameKind::Mods => {
                if !stack[fi].after_colon {
                    roles[index] = Some(TokenRole::Modifier);
                }
            }
            FrameKind::TypeArray => roles[index] = Some(TokenRole::Type),
            FrameKind::BlockFields => {
                if stack[fi].after_colon && !after_name {
                    roles[index] = Some(TokenRole::Type);
                }
            }
            FrameKind::Root | FrameKind::BlockBody => {
                let names_value = stack[fi].stmt_head.as_deref().is_some_and(|h| NAME_VALUE_HEADS.contains(&h));
                if !after_name && !names_value {
                    roles[index] = Some(if stack[fi].after_colon {
                        TokenRole::Type
                    } else if prev_text == Some("=") {
                        TokenRole::KeywordOrShape
                    } else {
                        TokenRole::Keyword
                    });
                }
            }
        }

        if stack[fi].stmt_head.is_none() {
            stack[fi].stmt_head = Some(token.text.clone());
        }
    }
    roles
}
