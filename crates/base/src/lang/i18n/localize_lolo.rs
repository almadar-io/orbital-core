//! English `.lolo` source -> native source, and the tolerant token stream it walks.
//!
//! The walk reproduces the parser's positional expectations with a frame stack, so a word is translated only where the
//! grammar says vocabulary belongs; an author's name, a pattern prop and a string are never touched. Edits splice into the
//! original source by byte span, so comments, blank lines and alignment survive byte for byte. Every translation goes
//! through `Lang::localize_*`, whose round-trip guard keeps a word the parser would read back as another word in English.
//! It walks `lolo_lexer::lex_tolerant`, the parser lexer's own scanner in tolerant mode.

#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::lang::Lang;
use std::collections::BTreeMap;

/// Tokenize a `.lolo` source without ever failing (the lexer's tolerant mode).
pub use crate::lolo_lexer::{lex_tolerant as lex, LoloToken, LoloTokenKind};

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

const FIELD_BLOCK_HEADS: &[&str] = &["entity", "type", "config", "params", "variants", "tokens", "event"];
const EVENT_BLOCK_HEADS: &[&str] = &["listens", "emits", "events"];
const NAME_INTRODUCING: &[&str] = &["app", "orbital", "entity", "trait", "state", "page", "type", "event", "uses", "theme", "as", "extend"];
const NAME_PUNCT: &[&str] = &["->", "-->", "→", ".", "--"];

fn is_word_shaped(word: &str) -> bool {
    let mut chars = word.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '/' | '-'))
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

/// Render an English `.lolo` source in `lang`, preserving the original formatting exactly. English returns the source.
pub fn localize_lolo_source(source: &str, lang: &Lang) -> String {
    if lang.code == "en" {
        return source.to_string();
    }
    let keywords = |w: &str| lang.localize_keyword(w).map(str::to_string);
    let shapes = |w: &str| lang.localize_shape(w).map(str::to_string);
    let types = |w: &str| lang.localize_type(w).map(str::to_string);
    let modifiers = |w: &str| {
        lang.localize_tag(w)
            .or_else(|| lang.localize_category(w))
            .or_else(|| lang.localize_capability(w))
            .or_else(|| lang.localize_keyword(w))
            .map(str::to_string)
    };
    let heads = |w: &str| lang.localize_head(w).map(str::to_string);
    let literals = |w: &str| lang.localize_literal(w).map(str::to_string);
    let units = |w: &str| lang.localize_unit(w).map(str::to_string);
    let reserved = |w: &str| lang.localize_reserved_event(w).map(str::to_string);

    let tokens = lex(source);
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    let mut stack: Vec<Frame> = vec![Frame::new(FrameKind::Root)];
    let mut prev: Option<usize> = None;

    let replace = |edits: &mut Vec<(usize, usize, String)>, token: &LoloToken, map: &dyn Fn(&str) -> Option<String>| {
        if !is_word_shaped(&token.text) {
            return;
        }
        if let Some(native) = map(&token.text) {
            if native != token.text {
                edits.push((token.text_start, token.end, native));
            }
        }
    };

    for (index, token) in tokens.iter().enumerate() {
        if token.kind == LoloTokenKind::Comment {
            continue;
        }
        let prev_tok = prev.map(|p| &tokens[p]);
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
            let text = &source[token.start..token.end];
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
            match text {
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
                    let top = stack.last_mut().expect("root frame");
                    top.after_colon = false;
                    top.saw_equals = false;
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
            prev = Some(index);
            continue;
        }

        let kind = stack[fi].kind;
        let opaque = matches!(kind, FrameKind::Object | FrameKind::Array | FrameKind::BinderList)
            || (kind == FrameKind::BinderPair && prev_tok.is_some_and(|p| p.text == "("));

        if token.kind == LoloTokenKind::Sigil {
            let root = token.text.split('.').next().unwrap_or("");
            let native = if opaque || kind == FrameKind::Paren { lang.localize_sigil(root) } else { lang.localize_sigil_or_annotation(root) };
            if let Some(native) = native {
                if native != root {
                    edits.push((token.text_start, token.text_start + root.len(), native.to_string()));
                }
            }
            prev = Some(index);
            continue;
        }
        if matches!(token.kind, LoloTokenKind::PayloadSigil | LoloTokenKind::String | LoloTokenKind::Number) {
            prev = Some(index);
            continue;
        }
        if token.kind == LoloTokenKind::Literal {
            if !opaque {
                replace(&mut edits, token, &literals);
            }
            prev = Some(index);
            continue;
        }

        let prev_text = prev_tok.map(|p| &source[p.start..p.end]);
        let after_name = prev_text.is_some_and(|t| NAME_INTRODUCING.contains(&t) || NAME_PUNCT.contains(&t));

        if token.text == "INIT" && !opaque && !stack[fi].saw_equals {
            replace(&mut edits, token, &reserved);
            if stack[fi].stmt_head.is_none() {
                stack[fi].stmt_head = Some(token.text.clone());
            }
            prev = Some(index);
            continue;
        }

        if !opaque && !starts_statement && prev_tok.is_some_and(|p| p.kind == LoloTokenKind::Number) {
            replace(&mut edits, token, &units);
            prev = Some(index);
            continue;
        }

        match kind {
            FrameKind::Paren => {
                if prev_text == Some("(") {
                    stack[fi].paren_head = Some(token.text.clone());
                    replace(&mut edits, token, &heads);
                }
            }
            FrameKind::BinderList | FrameKind::BinderPair | FrameKind::Object | FrameKind::Array => {}
            FrameKind::Mods => {
                if !stack[fi].after_colon {
                    replace(&mut edits, token, &modifiers);
                }
            }
            FrameKind::TypeArray => replace(&mut edits, token, &types),
            FrameKind::BlockFields => {
                if stack[fi].after_colon && !after_name {
                    replace(&mut edits, token, &types);
                }
            }
            FrameKind::Root | FrameKind::BlockBody => {
                if !after_name {
                    if stack[fi].after_colon {
                        replace(&mut edits, token, &types);
                    } else {
                        replace(&mut edits, token, &keywords);
                    }
                }
            }
        }

        if matches!(kind, FrameKind::Root | FrameKind::BlockBody) && prev_text == Some("=") {
            replace(&mut edits, token, &shapes);
        }
        if stack[fi].stmt_head.is_none() {
            stack[fi].stmt_head = Some(token.text.clone());
        }
        prev = Some(index);
    }

    edits.sort_by_key(|e| e.0);
    let mut out = String::with_capacity(source.len());
    let mut cursor = 0;
    for (start, end, text) in edits {
        if start < cursor {
            continue;
        }
        out.push_str(&source[cursor..start]);
        out.push_str(&text);
        cursor = end;
    }
    out.push_str(&source[cursor..]);
    out
}

/// The flat English -> native map over every `.lolo` vocabulary family: each entry the parser reads back as the same English word.
pub fn localize_map(lang: &Lang) -> BTreeMap<String, String> {
    let def = lang.def;
    let canon = |native: &str| -> Option<String> {
        lang.canon_any(native)
            .map(str::to_string)
            .or_else(|| def.operators.iter().find(|(_, v)| v.as_str() == native).map(|(k, _)| k.clone()))
    };
    let sections = [
        &def.keywords,
        &def.shapes,
        &def.tags,
        &def.categories,
        &def.capabilities,
        &def.annotations,
        &def.sigils,
        &def.effects,
        &def.types,
        &def.units,
        &def.literals,
        &def.reserved_events,
        &def.operators,
    ];
    let mut map = BTreeMap::new();
    for section in sections {
        for (english, native) in section {
            if canon(native).as_deref() == Some(english.as_str()) {
                map.insert(english.clone(), native.clone());
            }
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::lang;

    fn code(code: &str) -> &'static Lang {
        lang::all().iter().find(|l| l.code == code).expect("language")
    }

    const SAMPLE: &str = "app TaskApp \"1.0.0\"\n\norbital TaskManager {\n  entity Task [persistent: tasks] {\n    id : string!\n    title : string\n    completed : boolean = false\n  }\n  trait TaskBrowser -> Task [interaction] {\n    initial: active\n    state active {\n      INIT -> active\n        (fetch Task)\n        (render-ui main { type: \"data-list\", entity: \"Task\", fields: [\"title\", \"completed\"] })\n      COMPLETE -> active\n        (set @entity.completed true)\n    }\n  }\n  page \"/tasks\" -> TaskBrowser\n}\n";

    fn wrap(entity: &str) -> String {
        format!("app A \"1\"\norbital O {{\n{entity}\n}}\n")
    }

    #[test]
    fn lex_keeps_namespaced_operator_and_hyphenated_effect_whole() {
        let words: Vec<String> = lex("(str/upper (render-ui main null))")
            .into_iter()
            .filter(|t| t.kind == LoloTokenKind::Identifier)
            .map(|t| t.text)
            .collect();
        assert_eq!(words, vec!["str/upper", "render-ui", "main"]);
    }

    #[test]
    fn lex_splits_sigils_and_skips_strings_and_comments() {
        let tokens = lex(";; @entity.x\n(set @entity.title \"@entity.nope\")");
        assert_eq!(tokens.iter().filter(|t| t.kind == LoloTokenKind::Comment).count(), 1);
        let sigils: Vec<&str> = tokens.iter().filter(|t| t.kind == LoloTokenKind::Sigil).map(|t| t.text.as_str()).collect();
        assert_eq!(sigils, vec!["entity.title"]);
        let strings: Vec<&str> = tokens.iter().filter(|t| t.kind == LoloTokenKind::String).map(|t| t.text.as_str()).collect();
        assert_eq!(strings, vec!["\"@entity.nope\""]);
    }

    #[test]
    fn lex_reads_payload_sigils_apart_and_never_fails() {
        let kinds: Vec<LoloTokenKind> = lex("(set @entity.id ?row)").into_iter().map(|t| t.kind).collect();
        assert!(kinds.contains(&LoloTokenKind::Sigil) && kinds.contains(&LoloTokenKind::PayloadSigil));
        assert_eq!(lex("\"unterminated").len(), 1);
    }

    #[test]
    fn map_is_the_identity_for_english() {
        for (english, native) in localize_map(lang::english()) {
            assert_eq!(english, native);
        }
    }

    #[test]
    fn map_omits_a_translation_the_parser_would_read_back_as_another_word() {
        let ar = localize_map(code("ar"));
        assert_eq!(ar.get("event"), code("ar").def.keywords.get("event"));
        assert!(!ar.contains_key("Event"));
        let sl = localize_map(code("sl"));
        assert_eq!(sl.get("Event"), code("sl").def.shapes.get("Event"));
    }

    #[test]
    fn english_source_is_unchanged() {
        assert_eq!(localize_lolo_source(SAMPLE, lang::english()), SAMPLE);
    }

    #[test]
    fn vocabulary_is_translated_in_ar_and_sl() {
        for l in [code("ar"), code("sl")] {
            let out = localize_lolo_source(SAMPLE, l);
            let d = l.def;
            for native in [
                &d.keywords["app"], &d.keywords["orbital"], &d.keywords["entity"], &d.keywords["trait"], &d.keywords["state"],
                &d.keywords["page"], &d.tags["persistent"], &d.types["string"], &d.effects["fetch"], &d.effects["render-ui"],
                &d.effects["set"], &d.sigils["entity"], &d.literals["true"], &d.reserved_events["INIT"],
            ] {
                assert!(out.contains(native.as_str()), "{}: {native} missing", l.code);
            }
            for name in ["TaskApp", "TaskManager", "Task", "tasks", "TaskBrowser", "active", "COMPLETE"] {
                assert!(out.contains(name), "{}: author name {name} was translated", l.code);
            }
            assert!(out.contains("{ type: \"data-list\", entity: \"Task\", fields: [\"title\", \"completed\"] }"), "{}: pattern props not opaque", l.code);
        }
    }

    #[test]
    fn author_names_that_spell_vocabulary_survive() {
        for l in [code("ar"), code("sl")] {
            let fields = localize_lolo_source(&wrap("  entity E [runtime] {\n    state : string\n    name : string\n    event : string\n  }"), l);
            for field in ["state : ", "name : ", "event : "] {
                assert!(fields.contains(field), "{}: {field}", l.code);
            }
            let binding = localize_lolo_source(
                &wrap("  entity E [runtime] { id : string }\n  trait T -> E [interaction] {\n    initial: s\n    state s {\n      INIT -> s\n        (let ((match (array/first @items))) (set @entity.id @match))\n    }\n  }"),
                l,
            );
            assert!(binding.contains("(match ") && binding.contains("@match"), "{}: let binding", l.code);
        }
    }

    #[test]
    fn symbolic_operators_and_layout_are_kept() {
        for l in [code("ar"), code("sl")] {
            let ops = localize_lolo_source(
                &wrap("  entity E [runtime] { n : number }\n  trait T -> E [interaction] {\n    initial: s\n    state s {\n      INIT -> s when (>= @entity.n 1)\n        (set @entity.n (+ @entity.n 1))\n    }\n  }"),
                l,
            );
            assert!(ops.contains("(>= ") && ops.contains("(+ "), "{}", l.code);
            let source = ";; a comment about state\napp A \"1\"\n\norbital O {\n  entity E [runtime] {\n    id    : string\n    title : string\n  }\n}\n";
            let out = localize_lolo_source(source, l);
            assert!(out.contains(";; a comment about state"));
            assert_eq!(out.split('\n').count(), source.split('\n').count());
            assert!(out.contains("id    : "), "{}: alignment", l.code);
        }
    }
}
