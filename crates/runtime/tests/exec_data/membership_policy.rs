//! EXEC-FIELD-5: an entity policy reads the viewer's memberships through `@held.<Entity>.<field>`: the `<field>`
//! values over the viewer's own rows of `<Entity>` (the rows whose relation field to the identity entity is the
//! viewer). A member passes, a non-member and the anonymous viewer do not, and a membership read that fails refuses.

use orbital_core_base::effect_types::PersistOperation;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::row_set::{RowPredicate, RowQuery};
use orbital_core_base::value::Value;
use orbital_core_eval::evaluator::{BindingContext, BindingContextBuilder};
use orbital_core_runtime::entity_access::{apply_read_access, check_mutation_access, resolve_held, Policy};
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache, QueryAnswer};
use orbital_core_runtime::row_query::{compile_predicate, PredicateRole, RowPage};
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;

fn v(value: serde_json::Value) -> Value {
    from_json_value(&value).unwrap()
}

fn member_read() -> Value {
    v(json!(["array/includes", "@held.ChannelMember.channel", ["object/get", "@entity", "channel"]]))
}

fn member_create() -> Value {
    v(json!(["and", ["=", ["object/get", "@entity", "sender"], "@user.id"], ["array/includes", "@held.ChannelMember.channel", ["object/get", "@entity", "channel"]]]))
}

fn owner_only() -> Value {
    v(json!(["=", ["object/get", "@entity", "sender"], "@user.id"]))
}

fn identity_fields() -> HashMap<String, String> {
    HashMap::from([("ChannelMember".to_string(), "member".to_string())])
}

fn viewer(id: &str) -> BindingContext {
    BindingContextBuilder::new().user(v(json!({ "id": id, "role": "member" }))).build()
}

fn anonymous() -> BindingContext {
    BindingContextBuilder::new().user(orbital_core_base::viewer::anonymous_user()).build()
}

fn memberships() -> Arc<InMemoryEntityCache> {
    let cache = Arc::new(InMemoryEntityCache::new());
    for (id, channel, member) in [
        ("m1", "c1", "ann"),
        ("m2", "c2", "ann"),
        ("m3", "c2", "bob"),
        ("m4", "c1", "anonymous"),
        ("m5", "c1", "ann"),
    ] {
        cache.create("ChannelMember", &v(json!({ "id": id, "channel": channel, "member": member }))).unwrap();
    }
    cache
}

fn message(id: &str, channel: &str, sender: &str) -> Value {
    v(json!({ "id": id, "channel": channel, "sender": sender, "body": "hi" }))
}

fn messages() -> Vec<Value> {
    vec![message("a", "c1", "ann"), message("b", "c2", "bob"), message("c", "c3", "cy")]
}

fn ids(rows: &[Value]) -> Vec<String> {
    rows.iter().filter_map(|row| row.get("id").and_then(|id| id.as_str()).map(str::to_string)).collect()
}

fn read_as(source: &dyn EntitySource, ctx: &BindingContext, policy: &Value) -> Vec<String> {
    let bound = resolve_held(policy, &identity_fields(), source, ctx).unwrap();
    let mut rows = messages();
    apply_read_access(&mut rows, Some(&Policy::new(policy.clone())), None, &bound, "ChatMessage").expect("the policy is judged");
    ids(&rows)
}

fn create_as(source: &dyn EntitySource, ctx: &BindingContext, row: &Value) -> Result<(), String> {
    let policy = member_create();
    let bound = resolve_held(&policy, &identity_fields(), source, ctx).unwrap();
    check_mutation_access(PersistOperation::Create, row, Some(&Policy::new(policy.clone())), &bound, "ChatMessage").map_err(|denied| denied.into_message())
}

struct Failing;

impl EntitySource for Failing {
    fn read(&self, _: &str, _: &str) -> Result<Arc<Value>, String> {
        Err("store down".into())
    }
    fn write(&self, _: &str, _: &str, _: &Value) -> Result<Value, String> {
        Err("store down".into())
    }
    fn create(&self, _: &str, _: &Value) -> Result<Value, String> {
        Err("store down".into())
    }
    fn delete(&self, _: &str, _: &str) -> Result<(), String> {
        Err("store down".into())
    }
    fn clear(&self) -> Result<(), String> { Ok(()) }
    fn count(&self) -> Result<usize, String> {
        Ok(0)
    }
    fn list(&self, _: &str) -> Result<Vec<Arc<Value>>, String> {
        Err("store down".into())
    }
    fn query_page(&self, _: &str, _: &RowQuery) -> QueryAnswer<RowPage> {
        QueryAnswer::Failed("store down".into())
    }
}

#[test]
fn a_member_reads_the_rows_of_the_channels_they_hold() {
    let cache = memberships();
    assert_eq!(read_as(&*cache, &viewer("ann"), &member_read()), vec!["a", "b"]);
    assert_eq!(read_as(&*cache, &viewer("bob"), &member_read()), vec!["b"]);
}

#[test]
fn the_membership_policy_compiles_to_one_pushed_member_predicate_without_repeats() {
    let cache = memberships();
    let policy = member_read();
    let bound = resolve_held(&policy, &identity_fields(), &*cache, &viewer("ann")).unwrap();
    let compiled = compile_predicate(&policy, &bound, PredicateRole::Policy, &|_| true).unwrap();
    assert_eq!(compiled, RowPredicate::Member { field: "channel".into(), values: vec![v(json!("c1")), v(json!("c2"))] });
}

#[test]
fn a_non_member_reads_nothing() {
    let cache = memberships();
    assert!(read_as(&*cache, &viewer("cy"), &member_read()).is_empty());
}

#[test]
fn the_anonymous_viewer_holds_nothing_even_where_a_membership_row_names_anonymous() {
    let cache = memberships();
    assert!(read_as(&*cache, &anonymous(), &member_read()).is_empty());
    assert!(create_as(&*cache, &anonymous(), &message("n", "c1", "anonymous")).is_err());
}

#[test]
fn the_anonymous_viewer_reads_without_asking_the_store() {
    let policy = member_read();
    let bound = resolve_held(&policy, &identity_fields(), &Failing, &anonymous()).unwrap();
    let compiled = compile_predicate(&policy, &bound, PredicateRole::Policy, &|_| true).unwrap();
    assert_eq!(compiled, RowPredicate::Const { value: false });
}

#[test]
fn a_failed_membership_read_denies_the_read_and_the_write() {
    let policy = member_read();
    let bound = resolve_held(&policy, &identity_fields(), &Failing, &viewer("ann")).unwrap();
    let mut rows = messages();
    apply_read_access(&mut rows, Some(&Policy::new(policy.clone())), None, &bound, "ChatMessage").expect_err("the read cannot be judged");
    assert!(rows.is_empty());
    assert!(compile_predicate(&policy, &bound, PredicateRole::Policy, &|_| true).is_err());
    assert!(create_as(&Failing, &viewer("ann"), &message("n", "c1", "ann")).is_err());
}

#[test]
fn an_entity_with_no_identity_relation_field_leaves_the_policy_refusing() {
    let cache = memberships();
    let policy = v(json!(["array/includes", "@held.Unrelated.channel", ["object/get", "@entity", "channel"]]));
    let bound = resolve_held(&policy, &identity_fields(), &*cache, &viewer("ann")).unwrap();
    let mut rows = messages();
    apply_read_access(&mut rows, Some(&Policy::new(policy.clone())), None, &bound, "ChatMessage").expect_err("the read cannot be judged");
    assert!(rows.is_empty());
}

#[test]
fn a_member_creates_in_their_channel_and_a_non_member_is_refused() {
    let cache = memberships();
    assert_eq!(create_as(&*cache, &viewer("ann"), &message("n", "c1", "ann")), Ok(()));
    let refused = create_as(&*cache, &viewer("bob"), &message("n", "c1", "bob")).unwrap_err();
    assert!(refused.contains("@Create denied"), "{refused}");
}

#[test]
fn a_membership_written_earlier_in_the_step_counts_for_the_next_write() {
    let cache = memberships();
    assert!(create_as(&*cache, &viewer("bob"), &message("n", "c1", "bob")).is_err());
    cache.create("ChannelMember", &v(json!({ "id": "m6", "channel": "c1", "member": "bob" }))).unwrap();
    assert_eq!(create_as(&*cache, &viewer("bob"), &message("n", "c1", "bob")), Ok(()));
}

#[test]
fn control_a_policy_without_held_is_unchanged_and_never_asks_the_store() {
    let policy = owner_only();
    let bound = resolve_held(&policy, &identity_fields(), &Failing, &viewer("ann")).unwrap();
    assert!(bound.resolve("held").is_none());
    let mut rows = messages();
    apply_read_access(&mut rows, Some(&Policy::new(policy.clone())), None, &bound, "ChatMessage").expect("the policy is judged");
    assert_eq!(ids(&rows), vec!["a"]);
}
