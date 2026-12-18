//! K6-3: the option readers generated from the operator table (`src/generated/operator_options.rs`).

use orbital_core_base::json_value::{from_json_str, from_json_value};
use orbital_core_base::operator_options::{
    BehaviorCatalogOptions, KernelSubmitCommit, KernelStepRequest, OptionError, ProgramOpenOptions, ProgramReadInspection, READERS,
};
use orbital_core_base::value::Value;
use serde_json::json;
use std::path::Path;

fn v(json: serde_json::Value) -> Value {
    from_json_value(&json).expect("value json")
}

fn table() -> serde_json::Value {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let path = manifest
        .ancestors()
        .map(|p| p.join("packages/almadar-std/canonical-operators.json"))
        .find(|p| p.exists())
        .expect("packages/almadar-std/canonical-operators.json above the crate");
    from_json_str(&std::fs::read_to_string(&path).unwrap()).unwrap()
}

/// The fields of operand `operand` of `operator` an option reader reads: the declared ones, less `key` and `emit` when
/// the record declares `emit` (the step takes them off), in table order; and whether the record is open.
fn declared(table: &serde_json::Value, operator: &str, operand: usize) -> (Vec<String>, bool) {
    let record = &table["operators"][operator]["params"][operand]["type"];
    let fields = record["fields"].as_object().unwrap_or_else(|| panic!("{operator} operand {operand} is a record"));
    let takes_off = fields.contains_key("emit");
    let names = fields.keys().filter(|k| !(takes_off && (*k == "key" || *k == "emit"))).cloned().collect();
    (names, record["open"] == json!(true))
}

#[test]
fn every_program_open_option_the_table_declares_is_a_field_of_the_reader() {
    let (fields, open) = declared(&table(), "program/open", 1);
    assert!(!open, "program/open's options are a closed record");
    assert_eq!(ProgramOpenOptions::FIELDS, fields.iter().map(String::as_str).collect::<Vec<_>>().as_slice());
    let read = ProgramOpenOptions::read(None).expect("no options is every field absent");
    assert_eq!(read.field_names(), ProgramOpenOptions::FIELDS, "the struct holds exactly those fields");
}

#[test]
fn every_generated_reader_reads_the_fields_the_installed_table_declares() {
    let table = table();
    assert!(!READERS.is_empty());
    for reader in READERS {
        let (fields, open) = declared(&table, reader.operator, reader.operand);
        assert_eq!(reader.fields, fields.iter().map(String::as_str).collect::<Vec<_>>().as_slice(), "{} operand {}", reader.operator, reader.operand);
        assert_eq!(reader.open, open, "{} operand {}", reader.operator, reader.operand);
    }
}

#[test]
fn an_undeclared_option_is_refused_naming_the_operator_and_the_field() {
    let refused = ProgramOpenOptions::read(Some(&v(json!({ "split": true, "bogus": 1 })))).unwrap_err();
    assert_eq!(refused, OptionError::Unknown { operator: "program/open", field: "bogus".into() });
    assert_eq!((refused.operator(), refused.field()), ("program/open", Some("bogus")));
    assert_eq!(refused.to_string(), "program/open: unsupported option \"bogus\"");
    let refused = KernelStepRequest::read(Some(&v(json!({ "trait": "T", "leg": "l1" })))).unwrap_err();
    assert_eq!(refused.field(), Some("leg"), "kernel/step declares no leg; a kernel/submit commit does");
    assert!(KernelSubmitCommit::read(Some(&v(json!({ "trait": "T", "leg": "l1" })))).is_ok(), "control: a kernel/submit commit reads it");
}

#[test]
fn an_option_of_the_wrong_type_is_refused_with_what_it_takes() {
    let refused = ProgramOpenOptions::read(Some(&v(json!({ "split": "yes" })))).unwrap_err();
    assert_eq!(refused, OptionError::Mismatch { operator: "program/open", field: "split", expected: "true or false" });
    assert_eq!(refused.to_string(), "program/open: `split` is true or false");
    let words = ProgramOpenOptions::read(Some(&v(json!({ "kernel": "rust" })))).unwrap_err();
    assert_eq!(words.to_string(), "program/open: `kernel` is \"native\" or \"lolo\"");
    let list = ProgramOpenOptions::read(Some(&v(json!({ "withhold": ["listen", 7] })))).unwrap_err();
    assert_eq!(list.to_string(), "program/open: `withhold` is a list of \"listen\" and \"self-signal\"");
    let map = ProgramOpenOptions::read(Some(&v(json!({ "log": { "app": 5 } })))).unwrap_err();
    assert_eq!(map.to_string(), "program/open: `log` is a record of text values");
    let union = ProgramOpenOptions::read(Some(&v(json!({ "program": "always" })))).unwrap_err();
    assert_eq!(union.to_string(), "program/open: `program` is true, false or \"declared\"");
    let inspection = ProgramReadInspection::read(Some(&v(json!({ "resolve": true, "owners": "yes" })))).unwrap_err();
    assert_eq!(inspection.to_string(), "program/read: `owners` is true or false");
}

#[test]
fn control_a_record_of_declared_fields_reads_into_the_struct() {
    let read = ProgramOpenOptions::read(Some(&v(json!({
        "split": true, "kernel": "lolo", "withhold": ["listen", "self-signal"], "stepBudget": 40,
        "log": { "app": "a" }, "program": "declared", "route": null
    }))))
    .expect("reads");
    assert_eq!(read.split, Some(true));
    assert_eq!(read.kernel.as_deref(), Some("lolo"));
    assert_eq!(read.withhold, Some(vec!["listen".to_string(), "self-signal".to_string()]));
    assert_eq!(read.step_budget, Some(40.0));
    assert_eq!(read.program.as_ref().and_then(Value::as_str), Some("declared"));
    assert_eq!(read.route, None, "null is absent");
    assert!(read.log.is_some() && read.grants.is_none());
}

#[test]
fn a_required_field_is_named_when_missing_and_an_open_record_passes_over_what_it_does_not_declare() {
    let missing = KernelStepRequest::read(Some(&v(json!({ "event": "GO" })))).unwrap_err();
    assert_eq!(missing, OptionError::Missing { operator: "kernel/step", field: "trait", expected: "text" });
    let not_record = KernelStepRequest::read(Some(&v(json!("T")))).unwrap_err();
    assert_eq!((not_record.operator(), not_record.field()), ("kernel/step", None));
    let open = BehaviorCatalogOptions::read(Some(&v(json!({ "traits": false, "anything": 1 })))).expect("open record");
    assert_eq!(open.traits, Some(false));
    assert!(BehaviorCatalogOptions::read(Some(&v(json!({ "traits": "no" })))).is_err(), "control: a declared field is still typed");
}

#[test]
fn an_opaque_field_keeps_null_as_a_value() {
    let read = KernelStepRequest::read(Some(&v(json!({ "trait": "T", "entity": null })))).expect("reads");
    assert_eq!(read.entity, Some(Value::Null), "an explicit null entity is a value, not absent");
    let absent = KernelStepRequest::read(Some(&v(json!({ "trait": "T" })))).expect("reads");
    assert_eq!(absent.entity, None, "control: no entity is absent");
}
