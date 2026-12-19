//! P-086 B4 (P-085 phase 2): what the step engine refuses in a resolved program. Every guard is prepared whole; an
//! effect's head is counted (effects become host-call ops) and each maximal expression under it is prepared. Run by
//! hand: `P086_PROGRAMS=<a.orb>,<b.orb> cargo test -p orbital-core-eval --test operators step_census -- --ignored --nocapture`.

use orbital_core_base::effect_types::is_known_effect_name;
use orbital_core_base::schema::parse_schema_file;
use orbital_core_base::schema::sexpr::SExpression;
use orbital_core_base::schema::types::TraitReference;
use orbital_core_eval::evaluator::step_engine::Prepared;
use std::collections::BTreeMap;

#[derive(Default)]
struct Census {
    guards: (u64, u64),
    expressions: (u64, u64),
    effects: BTreeMap<String, u64>,
    refusals: BTreeMap<String, u64>,
}

fn reason(refusal: &str) -> String {
    let kind = refusal.split(':').next().unwrap_or(refusal);
    match kind {
        "form operator" | "no evaluation mode" | "effect" => refusal.chars().take(60).collect(),
        _ => kind.chars().take(60).collect(),
    }
}

fn prepare(expr: &SExpression, tally: &mut (u64, u64), refusals: &mut BTreeMap<String, u64>) {
    match Prepared::of(expr) {
        Ok(_) => tally.0 += 1,
        Err(refusal) => {
            tally.1 += 1;
            *refusals.entry(reason(&refusal)).or_default() += 1;
        }
    }
}

fn head(expr: &SExpression) -> Option<&str> {
    match expr {
        SExpression::Array(items) => match items.first() {
            Some(SExpression::String(name)) => Some(name.as_str()),
            _ => None,
        },
        _ => None,
    }
}

fn contains_effect(expr: &SExpression) -> bool {
    match expr {
        SExpression::Array(items) => head(expr).is_some_and(is_known_effect_name) || items.iter().any(contains_effect),
        SExpression::Object(fields) => fields.values().any(contains_effect),
        _ => false,
    }
}

fn walk_effect(expr: &SExpression, census: &mut Census) {
    match expr {
        SExpression::Array(items) => match head(expr) {
            Some(name) if is_known_effect_name(name) || contains_effect(expr) => {
                let label = if is_known_effect_name(name) { name.to_string() } else { format!("control:{name}") };
                *census.effects.entry(label).or_default() += 1;
                for item in items.iter().skip(1) {
                    walk_effect(item, census);
                }
            }
            Some(_) => prepare(expr, &mut census.expressions, &mut census.refusals),
            None => items.iter().for_each(|item| walk_effect(item, census)),
        },
        SExpression::Object(fields) => fields.values().for_each(|value| walk_effect(value, census)),
        SExpression::String(text) if text.starts_with('@') => prepare(expr, &mut census.expressions, &mut census.refusals),
        _ => {}
    }
}

#[test]
#[ignore = "tool: counts steps in resolved programs"]
fn step_census() {
    let programs = std::env::var("P086_PROGRAMS").expect("P086_PROGRAMS names resolved programs, comma-separated");
    for path in programs.split(',') {
        let schema = match parse_schema_file(std::path::Path::new(path)) {
            Ok(schema) => schema,
            Err(error) => {
                println!("CENSUS {path} does not read: {error}");
                continue;
            }
        };
        let mut census = Census::default();
        for orbital in &schema.orbitals {
            for reference in &orbital.traits {
                let TraitReference::Inline(definition) = reference else { continue };
                for transition in &definition.state_machine.transitions {
                    if let Some(guard) = &transition.guard {
                        let Census { guards, refusals, .. } = &mut census;
                        prepare(guard, guards, refusals);
                    }
                    for effect in transition.effects.iter().flatten() {
                        walk_effect(effect, &mut census);
                    }
                }
            }
        }
        println!("CENSUS {path}");
        println!("CENSUS guards prepared={} refused={}", census.guards.0, census.guards.1);
        println!("CENSUS expressions prepared={} refused={}", census.expressions.0, census.expressions.1);
        let mut effects: Vec<_> = census.effects.into_iter().collect();
        effects.sort_by(|a, b| b.1.cmp(&a.1));
        println!("CENSUS effect heads {effects:?}");
        let mut refusals: Vec<_> = census.refusals.into_iter().collect();
        refusals.sort_by(|a, b| b.1.cmp(&a.1));
        for (why, count) in refusals.iter().take(40) {
            println!("CENSUS refused {count} {why}");
        }
    }
}
