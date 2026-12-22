//! English `.lolo` source -> native source, and the tolerant token stream it walks.
//!
//! `lolo_roles` says which tokens are vocabulary; an author's name, a pattern prop and a string are never touched.
//! Edits splice into the original source by byte span, so comments, blank lines and alignment survive byte for byte.
//! Every translation goes through `Lang::localize_*`, whose round-trip guard keeps a word the parser would read back as
//! another word in English.

#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::lang::Lang;
use crate::lolo_roles::{token_roles, TokenRole};
use std::collections::BTreeMap;

/// Tokenize a `.lolo` source without ever failing (the lexer's tolerant mode).
pub use crate::lolo_lexer::{lex_tolerant as lex, LoloToken, LoloTokenKind};

fn is_word_shaped(word: &str) -> bool {
    let mut chars = word.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '/' | '-'))
}

/// Render an English `.lolo` source in `lang`, preserving the original formatting exactly. English returns the source.
pub fn localize_lolo_source(source: &str, lang: &Lang) -> String {
    if lang.code == "en" {
        return source.to_string();
    }
    let tokens = lex(source);
    let mut out = String::with_capacity(source.len());
    let mut cursor = 0;
    for (token, role) in tokens.iter().zip(token_roles(source, &tokens)) {
        let Some(role) = role else { continue };
        let word = match role {
            TokenRole::Sigil | TokenRole::SigilOrAnnotation => token.text.split('.').next().unwrap_or(""),
            _ if is_word_shaped(&token.text) => token.text.as_str(),
            _ => continue,
        };
        let changed = |native: &&str| *native != word;
        let native = match role {
            TokenRole::Keyword => lang.localize_keyword(word),
            TokenRole::KeywordOrShape => lang.localize_keyword(word).filter(changed).or_else(|| lang.localize_shape(word)),
            TokenRole::Type => lang.localize_type(word),
            TokenRole::Modifier => lang
                .localize_tag(word)
                .or_else(|| lang.localize_category(word))
                .or_else(|| lang.localize_capability(word))
                .or_else(|| lang.localize_keyword(word)),
            TokenRole::Head => lang.localize_head(word),
            TokenRole::Literal => lang.localize_literal(word),
            TokenRole::Unit => lang.localize_unit(word),
            TokenRole::ReservedEvent => lang.localize_reserved_event(word),
            TokenRole::Sigil => lang.localize_sigil(word),
            TokenRole::SigilOrAnnotation => lang.localize_sigil_or_annotation(word),
        };
        if let Some(native) = native.filter(changed) {
            out.push_str(&source[cursor..token.text_start]);
            out.push_str(native);
            cursor = token.text_start + word.len();
        }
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
