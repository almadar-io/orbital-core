use crate::json_value::{from_json_str, from_json_value};
use super::*;

#[test]
fn a_payload_field_of_a_std_value_type_has_the_type_an_entity_field_of_it_has() {
    for (word, ty) in [("orbital", OirType::Orbital), ("behavior", OirType::Behavior), ("trait", OirType::Trait)] {
        assert_eq!(payload_type_shape(word).unwrap(), ty, "{word}");
        assert_eq!(payload_type_shape(&format!("[{word}]")).unwrap(), OirType::array(ty.clone()), "[{word}]");
        let field: crate::schema::FieldDefinition =
            from_json_value(&(serde_json::json!({ "name": "f", "type": word }))).unwrap();
        assert_eq!(payload_type_shape(word).unwrap(), field_shape(&field).unwrap(), "payload and entity agree on {word}");
    }
    assert_eq!(
        payload_type_shape("Order").unwrap(),
        OirType::Reference { entity: "Order".to_string() },
        "control: a program name stays a reference"
    );
}

#[test]
fn a_program_type_spelled_like_a_builtin_in_another_case_stays_the_programs_type() {
    for name in ["Orbital", "Trait", "Node", "File", "String", "Event"] {
        assert_eq!(payload_type_shape(name).unwrap(), OirType::Reference { entity: name.to_string() }, "{name}");
    }
    assert_eq!(payload_type_shape("CallKey").unwrap(), OirType::CallKey, "control: a mixed-case builtin is spelled as the language spells it");
    assert_eq!(payload_type_shape("SExpr").unwrap(), OirType::SExpr, "control");
    assert_eq!(payload_type_shape("orbital").unwrap(), OirType::Orbital, "control: the builtin itself");
}

#[test]
fn payload_array_item_type_distinguishes_lists_from_tuples() {
    assert_eq!(payload_array_item_type(" [ string ] "), Some(" string "));
    assert_eq!(payload_array_item_type("[Map<string,number>]"), Some("Map<string,number>"));
    assert_eq!(payload_array_item_type("[[string,number]]"), Some("[string,number]"));
    for non_array in ["[string,number]", "[string,[number]]", "Map<string,number>", "string"] {
        assert_eq!(payload_array_item_type(non_array), None, "{non_array}");
    }
    assert_eq!(payload_type_shape("[string]").unwrap(), OirType::array(OirType::String));
    let tuple = OirType::Tuple { items: vec![OirType::String, OirType::Number] };
    assert_eq!(payload_type_shape("[string,number]").unwrap(), tuple);
    assert_eq!(payload_type_shape("[[string,number]]").unwrap(), OirType::array(tuple));
}

#[test]
fn declared_shape_resolver_keeps_nullable_recursive_aliases_and_excludes_unrelated_types() {
    let reference = |name: &str| OirType::TypeRef { name: name.into() };
    let definitions = std::collections::BTreeMap::from([
        ("Alias", reference("V")),
        ("V", OirType::array(OirType::optional(reference("V")))),
        ("Unused", OirType::Boolean),
    ]);
    let shape = DeclaredShape::with_resolver(Some("Alias".into()), reference("Alias"), |name| {
        Ok(definitions.get(name).cloned())
    }).unwrap();
    assert_eq!(
        shape.named.keys().map(String::as_str).collect::<Vec<_>>(),
        vec!["Alias", "V"]
    );
    assert_eq!(
        shape.named["V"],
        OirType::array(OirType::optional(reference("V")))
    );
    assert_eq!(
        DeclaredShape::parse(&serde_json::to_string(&shape).unwrap()),
        Some(shape)
    );
}

#[test]
fn type_var_substitution_visits_nested_types_once_and_preserves_metadata() {
    let var = |name: &str| OirType::Var { name: name.into() };
    let mut field = OirField::new("slot", OirType::optional(var("t")));
    field.required = false;
    field.description = Some("keep".into());
    let mut shape = OirType::Tuple { items: vec![
        OirType::map(var("t"), OirType::array(var("t"))),
        OirType::Struct { fields: vec![field.clone()].into(), additional: None },
        OirType::Union { variants: vec![OirField::new("case", var("t"))].into() },
        OirType::TypeRef { name: "t".into() },
        OirType::reference("t"),
        var("unbound"),
    ] };
    let bindings = std::collections::BTreeMap::from([
        ("t".into(), var("next")),
        ("next".into(), OirType::Number),
    ]);
    assert!(shape.substitute_type_vars(&bindings));
    let OirType::Tuple { items } = &shape else { panic!("tuple preserved") };
    assert_eq!(items[0], OirType::map(var("next"), OirType::array(var("next"))));
    let OirType::Struct { fields, .. } = &items[1] else { panic!("record preserved") };
    field.field_type = OirType::optional(var("next"));
    assert_eq!(&fields[..], &[field]);
    assert_eq!(items[2], OirType::Union { variants: vec![OirField::new("case", var("next"))].into() });
    assert_eq!(items[3], OirType::TypeRef { name: "t".into() });
    assert_eq!(items[4], OirType::reference("t"));
    assert_eq!(items[5], var("unbound"));
    assert!(!shape.substitute_type_vars(&std::collections::BTreeMap::new()));
    let mut cycle = var("t");
    assert!(cycle.substitute_type_vars(&std::collections::BTreeMap::from([
        ("t".into(), OirType::array(var("t"))),
    ])));
    assert_eq!(cycle, OirType::array(var("t")), "new nodes are not revisited");
    let mut explicit = OirType::map(OirType::String, OirType::reference("Before"));
    assert!(explicit.rewrite(&|ty| match ty {
        OirType::Reference { entity } if entity == "Before" => Some(OirType::reference("After")),
        _ => None,
    }));
    assert_eq!(explicit, OirType::map(OirType::String, OirType::reference("After")));
    assert!(!explicit.rewrite(&|ty| Some(ty.clone())));
}

#[test]
fn declared_shape_contract_version_is_explicit_and_legacy_remains_unmarked() {
    let old = DeclaredShape::parse(r#"{"type":{"kind":"string"}}"#).unwrap();
    assert!(serde_json::to_value(&old).unwrap().get("version").is_none());
    let current = DeclaredShape::parse(r#"{"version":1,"type":{"kind":"string"}}"#).unwrap();
    assert_eq!(serde_json::to_value(&current).unwrap()["version"], 1);
    assert!(DeclaredShape::parse(r#"{"version":2,"type":{"kind":"string"}}"#).is_none());
    let aliases = std::collections::BTreeMap::new();
    let built = DeclaredShape::with_named(None, OirType::String, &aliases).unwrap();
    assert!(serde_json::to_value(&built).unwrap().get("version").is_none());
    let legacy: crate::schema::OrbitalSchema = from_json_value(&(serde_json::json!({"name":"old","orbitals":[]}))).unwrap();
    assert!(serde_json::to_value(legacy).unwrap().get("typeContractVersion").is_none());
    let current: crate::schema::OrbitalSchema = from_json_value(&(serde_json::json!({
        "name":"new","orbitals":[],"typeContractVersion":1,
        "types":{"Row":[{"name":"", "type":"object", "nullable":false, "additionalProperties":{"type":"string","nullable":false}}]}
    }))).unwrap();
    assert_eq!(current.type_contract_version, Some(1));
    assert!(current.types.as_ref().unwrap().contains_key("Row"));
    assert!(from_json_value::<crate::schema::OrbitalSchema>(&(serde_json::json!({"name":"bad","orbitals":[],"typeContractVersion":2}))).is_err());
}

#[test]
fn payload_container_items_preserve_explicit_nullable_value_contract() {
    for (container, key) in [("Map<string,string>", "value"), ("[string]", "inner")] {
        let field: crate::schema::PayloadField = from_json_value(&(serde_json::json!({
            "type":container, "nullable":false,
            "items":{"type":"string","nullable":true}
        }))).unwrap();
        let shape = serde_json::to_value(payload_field_shape(&field).unwrap()).unwrap();
        assert_eq!(shape[key]["kind"], "optional", "{container}: {shape}");
        assert_eq!(shape[key]["inner"]["kind"], "string");
        if key == "value" { assert_eq!(shape["key"]["kind"], "string"); }
    }
}

#[test]
fn explicit_nullable_and_additional_values_survive_schema_and_shape_readers() {
    let value = serde_json::json!({
        "type": "object", "nullable": false,
        "properties": {
            "id": {"type":"string", "required":false, "nullable":false},
            "token": {"type":"string", "required":true, "nullable":true}
        },
        "additionalProperties": {"type":"number", "nullable":true}
    });
    let field: FieldDefinition = from_json_value(&value).unwrap();
    let wire = serde_json::to_value(&field).unwrap();
    assert_eq!(wire["nullable"], false);
    assert_eq!(wire["additionalProperties"]["nullable"], true);
    let shape = serde_json::to_value(field_shape(&field).unwrap()).unwrap();
    assert_eq!(shape["kind"], "struct");
    assert_eq!(shape["additional"]["kind"], "optional");
    assert_eq!(shape["additional"]["inner"]["kind"], "number");
    let fields = shape["fields"].as_array().unwrap();
    assert_eq!(fields[0]["required"], false);
    assert_eq!(fields[0]["fieldType"]["kind"], "string");
    assert_eq!(fields[1]["required"], true);
    assert_eq!(fields[1]["fieldType"]["kind"], "optional");
    let payload: crate::schema::PayloadField = from_json_value(&(serde_json::json!({
        "name":"row", "type":"object", "nullable":false,
        "properties":[{"name":"id", "type":"string", "required":false, "nullable":false}],
        "additionalProperties":{"type":"number", "nullable":true}
    }))).unwrap();
    let payload_wire = serde_json::to_value(&payload).unwrap();
    assert_eq!(payload_wire["nullable"], false);
    assert_eq!(payload_wire["additionalProperties"]["nullable"], true);
    let payload_shape = serde_json::to_value(payload_field_shape(&payload).unwrap()).unwrap();
    assert_eq!(payload_shape["additional"]["kind"], "optional");
    let catchall = OirType::Struct { fields: Default::default(), additional: Some(Box::new(OirType::TypeRef { name: "Cell".into() })) };
    let closed = DeclaredShape::with_resolver(None, catchall, |name| Ok((name == "Cell").then_some(OirType::String))).unwrap();
    assert_eq!(closed.named.get("Cell"), Some(&OirType::String));
    let mut variable = OirType::Struct { fields: Default::default(), additional: Some(Box::new(OirType::Var { name: "cell".into() })) };
    assert!(variable.substitute_type_vars(&std::collections::BTreeMap::from([("cell".into(), OirType::String)])));
    assert_eq!(serde_json::to_value(variable).unwrap()["additional"]["kind"], "string");
}

fn transition(
    from: OirTransitionFrom,
    event: &str,
    renders: Vec<AwaitRender>,
) -> OirTransition {
    OirTransition {
        from,
        to: "done".into(),
        event: event.into(),
        guard: None,
        effects: vec![],
        await_render: renders,
    }
}

fn render(trait_name: &str, variant: &str) -> AwaitRender {
    AwaitRender {
        trait_name: trait_name.into(),
        slot: "main".into(),
        skeleton: SkeletonNode::Shape {
            shape: SkeletonShape {
                variant: variant.into(),
                rows: Some(3),
                columns: None,
                fields: None,
            },
        },
    }
}

#[test]
fn resolved_schema_rows_read_each_transitions_await_render() {
    let list = serde_json::json!({ "shape": { "variant": "list", "rows": 3 } });
    let resolved = serde_json::json!({ "orbitals": [{ "traits": [{
        "name": "Browse",
        "stateMachine": { "transitions": [
            { "from": "idle", "event": "LOAD", "awaitRender": [{ "trait": "Browse", "slot": "main", "skeleton": list }] },
            { "from": ["a", "b"], "event": "SAVE", "awaitRender": [{ "trait": "Browse", "slot": "drawer", "skeleton": list }] },
            { "from": "*", "event": "REFRESH", "awaitRender": [{ "trait": "Browse", "slot": "main", "skeleton": list }] },
            { "from": "idle", "event": "CLOSE" },
            { "from": "idle", "event": "BROKEN", "awaitRender": [{ "slot": "main" }] }
        ] }
    }] }] });
    let rows = await_render_rows_from_resolved(&resolved);
    let keys: Vec<(&str, Option<Vec<String>>, &str)> = rows
        .iter()
        .map(|r| (r.event.as_str(), r.from.clone(), r.slot.as_str()))
        .collect();
    assert_eq!(
        keys,
        vec![
            ("LOAD", Some(vec!["idle".to_string()]), "main"),
            (
                "SAVE",
                Some(vec!["a".to_string(), "b".to_string()]),
                "drawer"
            ),
            ("REFRESH", None, "main"),
        ],
        "control: a transition with no predictions, or an unreadable one, adds no row"
    );
    assert!(rows.iter().all(|r| r.request_trait == "Browse"));
    assert!(await_render_rows_from_resolved(&serde_json::json!({})).is_empty());
}

#[test]
fn await_render_rows_key_each_prediction_by_the_dispatch_that_leads_to_it() {
    let mut module = OirModule::new("App", "1.0.0");
    let mut browse = OirTrait::new("Browse");
    browse.transitions = vec![
        transition(
            OirTransitionFrom::Single("idle".into()),
            "LOAD",
            vec![render("Browse", "list")],
        ),
        transition(
            OirTransitionFrom::Any,
            "SAVE",
            vec![render("Detail", "detail"), render("Browse", "list")],
        ),
        transition(OirTransitionFrom::Single("idle".into()), "CLOSE", vec![]),
    ];
    module.traits.push(browse);
    let rows = module.await_render_rows();
    let keys: Vec<(&str, &str, Option<Vec<String>>, &str)> = rows
        .iter()
        .map(|r| {
            (
                r.request_trait.as_str(),
                r.event.as_str(),
                r.from.clone(),
                r.trait_name.as_str(),
            )
        })
        .collect();
    assert_eq!(
        keys,
        vec![
            ("Browse", "LOAD", Some(vec!["idle".to_string()]), "Browse"),
            ("Browse", "SAVE", None, "Detail"),
            ("Browse", "SAVE", None, "Browse"),
        ],
        "control: a transition with no prediction contributes no row"
    );
    let json = serde_json::to_value(&rows[0]).unwrap();
    assert_eq!(json["requestTrait"], "Browse");
    assert_eq!(json["trait"], "Browse");
    assert_eq!(json["skeleton"]["shape"]["variant"], "list");
}

#[test]
fn test_oir_module_new() {
    let module = OirModule::new("TestApp", "1.0.0");
    assert_eq!(module.name, "TestApp");
    assert_eq!(module.version, "1.0.0");
    assert!(module.entities.is_empty());
}

#[test]
fn test_oir_entity_new() {
    let entity = OirEntity::new("Task");
    assert_eq!(entity.name, "Task");
    assert_eq!(entity.collection, "Task");
    assert_eq!(entity.persistence, OirPersistence::Persistent);
}

fn module_of(pages: &[(&str, bool)]) -> OirModule {
    let mut module = OirModule::new("App", "1.0.0");
    for (name, initial) in pages {
        let mut page = OirPage::new(*name, format!("/{name}"));
        page.is_initial = *initial;
        module.pages.push(page);
    }
    module
}

#[test]
fn initial_page_is_the_marked_one_else_the_first() {
    let marked = module_of(&[("A", false), ("B", true), ("C", false)]);
    assert_eq!(marked.initial_page().map(|p| p.name.as_str()), Some("B"));
    let none_marked = module_of(&[("A", false), ("B", false)]);
    assert_eq!(none_marked.initial_page().map(|p| p.name.as_str()), Some("A"));
    let two_marked = module_of(&[("A", false), ("B", true), ("C", true)]);
    assert_eq!(two_marked.initial_page().map(|p| p.name.as_str()), Some("B"));
    assert!(module_of(&[]).initial_page().is_none());
}

#[test]
fn page_initial_marker_round_trips_and_is_omitted_when_unset() {
    let mut page = OirPage::new("Home", "/");
    assert!(!serde_json::to_string(&page).unwrap().contains("isInitial"));
    page.is_initial = true;
    let json = serde_json::to_string(&page).unwrap();
    assert!(json.contains("\"isInitial\":true"));
    assert!(from_json_str::<OirPage>(&json).unwrap().is_initial);
}

#[test]
fn page_not_found_marker_round_trips_is_omitted_when_unset_and_selects_the_declared_page() {
    let mut page = OirPage::new("Gone", "/gone");
    assert!(!serde_json::to_string(&page).unwrap().contains("isNotFound"));
    page.is_not_found = true;
    let json = serde_json::to_string(&page).unwrap();
    assert!(json.contains("\"isNotFound\":true"));
    assert!(from_json_str::<OirPage>(&json).unwrap().is_not_found);
    let mut module = module_of(&[("A", false), ("B", false)]);
    assert!(module.not_found_page().is_none(), "control: none declared");
    module.pages[1].is_not_found = true;
    assert_eq!(module.not_found_page().map(|p| p.name.as_str()), Some("B"));
}

#[test]
fn test_oir_type_array() {
    let arr_type = OirType::array(OirType::String);
    assert!(matches!(arr_type, OirType::Array { .. }));
    assert_eq!(arr_type.inner_type(), Some(&OirType::String));
}

fn bare_field(field_type: FieldType) -> FieldDefinition {
    FieldDefinition {
        nullable: None,
        additional_properties: None,
        name: None,
        field_type,
        required: None,
        primary_key: None,
        unique: None,
        default: None,
        values: None,
        relation: None,
        items: None,
        properties: None,
        intrinsic: None,
        description: None,
        synonyms: None,
        mock: None,
        merged_from: None,
        projected_from: None,
        record: None,
        derived: None,
        update: None,
    }
}

#[test]
fn distinct_entities_keeps_first_of_each_name_in_order() {
    let mut m = OirModule::new("M", "1.0.0".to_string());
    let mut first = OirEntity::new("A");
    first.fields.push(OirField::new("x", OirType::String));
    m.entities.push(first);
    m.entities.push(OirEntity::new("B"));
    m.entities.push(OirEntity::new("A"));
    let names: Vec<_> = m.distinct_entities().into_iter().map(|e| e.name).collect();
    assert_eq!(names, ["A", "B"]);
    assert_eq!(m.distinct_entities()[0].fields.len(), 1);
}

#[test]
fn distinct_entities_leaves_unique_names_untouched() {
    let mut m = OirModule::new("M", "1.0.0".to_string());
    m.entities.push(OirEntity::new("A"));
    m.entities.push(OirEntity::new("B"));
    assert_eq!(m.distinct_entities().len(), 2);
    assert_eq!(m.entities.len(), 2);
}

#[test]
fn a_field_knob_shapes_as_a_field_ref_of_its_value_type() {
    let mut typed = bare_field(FieldType::Field);
    typed.record = Some("@entity".to_string());
    typed.items = Some(crate::value::Shared::new(bare_field(FieldType::String)));
    let entity = OirType::Reference { entity: "@entity".to_string() };
    assert_eq!(
        field_shape(&typed).unwrap(),
        OirType::FieldRef { record: Box::new(entity.clone()), value: Some(Box::new(OirType::String)) }
    );
    // control: a field knob that names any field has no value type.
    typed.items = None;
    assert_eq!(
        field_shape(&typed).unwrap(),
        OirType::FieldRef { record: Box::new(entity), value: None }
    );
    // a type variable record is a variable; an alias record is its shape.
    typed.record = Some("$r".to_string());
    assert_eq!(
        field_shape(&typed).unwrap(),
        OirType::FieldRef { record: Box::new(OirType::Var { name: "r".into() }), value: None }
    );
    let mut alias = bare_field(FieldType::Field);
    alias.record = Some("Point".to_string());
    alias.properties = Some(<crate::collections::IndexMap<_, _>>::from_iter([("x".to_string(), bare_field(FieldType::Number))]).into());
    let OirType::FieldRef { record, .. } = field_shape(&alias).unwrap() else { panic!("a field reference") };
    assert!(matches!(*record, OirType::Struct { ref fields, .. } if fields.len() == 1 && fields[0].name == "x"));
    assert_eq!(serde_json::to_string(&FieldType::Field).unwrap(), "\"field\"");
    assert_eq!(from_json_str::<FieldType>("\"field\"").unwrap(), FieldType::Field);
    // control: the neighbouring name-carrying tag keeps its own spelling.
    assert_eq!(serde_json::to_string(&FieldType::Event).unwrap(), "\"event\"");
}

#[test]
fn a_bare_payload_object_has_a_record_shape_while_json_has_no_shape() {
    let object: crate::schema::types::PayloadField = from_json_value(&(serde_json::json!({"name": "data", "type": "object"}))).unwrap();
    let json: crate::schema::types::PayloadField = from_json_value(&(serde_json::json!({"name": "data", "type": "json"}))).unwrap();
    assert_eq!(payload_field_shape(&object).unwrap(), OirType::Struct { fields: Default::default(), additional: None });
    assert_eq!(
        payload_field_shape(&json),
        Err(ShapeError::at(ShapeGap::GenericText("json".into()))),
        "json is not a type"
    );
}

#[test]
fn field_shape_retains_closed_string_and_enum_values_through_nullable_containers() {
    let expected = OirType::enum_type("\"ready\" | \"done\"");
    for kind in [FieldType::String, FieldType::Enum] {
        let mut field = bare_field(kind);
        field.values = Some(vec!["ready".into(), "done".into()]);
        field.nullable = Some(false);
        assert_eq!(field_shape(&field).unwrap(), expected);
        let OirType::Enum { name } = field_shape(&field).unwrap() else { panic!("closed values retained") };
        let members = crate::type_compat::literal_union_members(&name).unwrap();
        assert!(members.iter().any(|member| member == "ready"));
        assert!(!members.iter().any(|member| member == "wrong"));
        field.nullable = Some(true);
        let nullable = OirType::optional(expected.clone());
        assert_eq!(field_shape(&field).unwrap(), nullable);
        let mut map = bare_field(FieldType::Object);
        map.items = Some(crate::value::Shared::new(field.clone()));
        assert_eq!(field_shape(&map).unwrap(), OirType::map(OirType::String, nullable.clone()));
        let mut record = bare_field(FieldType::Object);
        record.properties = Some(crate::collections::IndexMap::default().into());
        record.additional_properties = Some(crate::value::Shared::new(field));
        assert_eq!(field_shape(&record).unwrap(), OirType::Struct { fields: Default::default(), additional: Some(Box::new(nullable)) });
    }
    assert_eq!(field_shape(&bare_field(FieldType::String)).unwrap(), OirType::String);
    assert_eq!(field_shape(&bare_field(FieldType::Enum)).unwrap(), OirType::enum_type("Enum"));
}

#[test]
fn field_shape_primitive() {
    assert_eq!(field_shape(&bare_field(FieldType::String)).unwrap(), OirType::String);
    assert_eq!(field_shape(&bare_field(FieldType::Number)).unwrap(), OirType::Number);
    assert_eq!(field_shape(&bare_field(FieldType::Money)).unwrap(), OirType::Money);
}

#[test]
fn field_shape_int_is_integer_and_number_stays_number() {
    assert_eq!(field_shape(&bare_field(FieldType::Int)).unwrap(), OirType::Integer);
    let mut nullable = bare_field(FieldType::Int);
    nullable.nullable = Some(true);
    assert_eq!(field_shape(&nullable).unwrap(), OirType::optional(OirType::Integer));
    assert_eq!(field_shape(&bare_field(FieldType::Number)).unwrap(), OirType::Number);
}

#[test]
fn field_shape_array_recurses_into_items() {
    let mut f = bare_field(FieldType::Array);
    f.items = Some(crate::value::Shared::new(bare_field(FieldType::String)));
    assert_eq!(
        field_shape(&f).unwrap(),
        OirType::Array {
            inner: Box::new(OirType::String)
        }
    );
}

#[test]
fn field_shape_bare_array_has_no_shape() {
    assert_eq!(
        field_shape(&bare_field(FieldType::Array)),
        Err(ShapeError::at(ShapeGap::ArrayWithoutItems))
    );
}

#[test]
fn field_shape_object_with_properties_is_the_struct_of_them() {
    let mut f = bare_field(FieldType::Object);
    let mut props = crate::collections::IndexMap::default();
    props.insert("label".to_string(), bare_field(FieldType::String));
    props.insert("count".to_string(), bare_field(FieldType::Number));
    f.properties = Some(props.into());
    let OirType::Struct { fields, .. } = field_shape(&f).unwrap() else {
        panic!("an object with properties is a struct");
    };
    let named: Vec<(&str, &OirType)> = fields.iter().map(|f| (f.name.as_str(), &f.field_type)).collect();
    assert_eq!(named, vec![("count", &OirType::Number), ("label", &OirType::String)]);
}

#[test]
fn field_shape_object_with_items_is_a_map_of_the_item_type() {
    let mut f = bare_field(FieldType::Object);
    f.items = Some(crate::value::Shared::new(bare_field(FieldType::Number)));
    assert_eq!(field_shape(&f).unwrap(), OirType::map(OirType::String, OirType::Number));
}

#[test]
fn field_shape_keeps_a_recursive_back_reference_as_the_type_it_names() {
    // `type Node = { children : [Node] }`: the inner `Node` is the by-name form.
    let mut back = bare_field(FieldType::Union);
    back.values = Some(vec!["Node".to_string()]);
    let mut children = bare_field(FieldType::Array);
    children.items = Some(crate::value::Shared::new(back.clone()));
    assert_eq!(back.by_name_reference(), Some("Node"));
    assert_eq!(
        field_shape(&children).unwrap(),
        OirType::array(OirType::TypeRef { name: "Node".to_string() })
    );
}

#[test]
fn field_shape_of_a_union_carries_its_variants_sorted() {
    let mut union = bare_field(FieldType::Union);
    let mut props = crate::collections::IndexMap::default();
    props.insert("string".to_string(), bare_field(FieldType::String));
    props.insert("number".to_string(), bare_field(FieldType::Number));
    union.properties = Some(props.into());
    let OirType::Union { variants } = field_shape(&union).unwrap() else {
        panic!("a union with variants is a union");
    };
    let named: Vec<(&str, &OirType)> = variants.iter().map(|v| (v.name.as_str(), &v.field_type)).collect();
    assert_eq!(named, vec![("number", &OirType::Number), ("string", &OirType::String)]);
    assert_eq!(
        field_shape(&bare_field(FieldType::Union)),
        Err(ShapeError::at(ShapeGap::UnionWithoutVariants)),
        "no variants, no shape"
    );
}

#[test]
fn a_union_with_variant_shapes_is_not_a_by_name_reference() {
    let mut tagged = bare_field(FieldType::Union);
    tagged.values = Some(vec!["A".to_string()]);
    let mut props = crate::collections::IndexMap::default();
    props.insert("A".to_string(), bare_field(FieldType::Object));
    tagged.properties = Some(props.into());
    assert_eq!(tagged.by_name_reference(), None);
    assert_eq!(bare_field(FieldType::Union).by_name_reference(), None);
    let mut two = bare_field(FieldType::Union);
    two.values = Some(vec!["A".to_string(), "B".to_string()]);
    assert_eq!(two.by_name_reference(), None, "a name list is not one reference");
}

#[test]
fn field_shape_relation_with_definition_is_reference() {
    let mut f = bare_field(FieldType::Relation);
    f.relation = Some(Box::new(crate::schema::types::RelationDefinition {
        entity: "Article".to_string(),
        entity_id: None,
        cardinality: None,
        on_delete: None,
        display: None,
    }));
    assert_eq!(
        field_shape(&f).unwrap(),
        OirType::Reference {
            entity: "Article".to_string()
        }
    );
}

fn relation_field(cardinality: Option<crate::schema::types::Cardinality>) -> FieldDefinition {
    let mut f = bare_field(FieldType::Relation);
    f.relation = Some(Box::new(crate::schema::types::RelationDefinition {
        entity: "Revision".to_string(),
        entity_id: None,
        cardinality,
        on_delete: None,
        display: None,
    }));
    f
}

#[test]
fn field_shape_to_many_relation_is_array_of_reference() {
    use crate::schema::types::Cardinality::*;
    for c in [Many, OneToMany, ManyToMany] {
        assert_eq!(
            field_shape(&relation_field(Some(c))).unwrap(),
            OirType::array(OirType::reference("Revision"))
        );
    }
}

#[test]
fn field_shape_intrinsic_to_many_relation_is_array_of_row() {
    use crate::schema::types::Cardinality::*;
    for c in [Many, OneToMany, ManyToMany] {
        let mut f = relation_field(Some(c));
        f.intrinsic = Some(true);
        assert_eq!(field_shape(&f).unwrap(), OirType::array(OirType::row("Revision")));
    }
}

#[test]
fn field_shape_explicitly_non_intrinsic_to_many_relation_stays_ids() {
    let mut f = relation_field(Some(crate::schema::types::Cardinality::OneToMany));
    f.intrinsic = Some(false);
    assert_eq!(
        field_shape(&f).unwrap(),
        OirType::array(OirType::reference("Revision"))
    );
}

/// `loadedRow : RecordItem @intrinsic` holds the fetched row (LOLO reference), not its id.
#[test]
fn field_shape_intrinsic_to_one_relation_is_a_row() {
    let mut f = relation_field(Some(crate::schema::types::Cardinality::ManyToOne));
    f.intrinsic = Some(true);
    assert_eq!(field_shape(&f).unwrap(), OirType::row("Revision"));
}

#[test]
fn row_serializes_under_its_own_kind() {
    let v = serde_json::to_value(OirType::row("Revision")).unwrap();
    assert_eq!(
        v,
        serde_json::json!({ "kind": "row", "entity": "Revision" })
    );
    assert_ne!(
        v,
        serde_json::to_value(OirType::reference("Revision")).unwrap()
    );
}

#[test]
fn field_shape_to_one_relation_stays_reference() {
    use crate::schema::types::Cardinality::*;
    for c in [None, Some(One), Some(ManyToOne)] {
        assert_eq!(
            field_shape(&relation_field(c)).unwrap(),
            OirType::reference("Revision")
        );
    }
}

#[test]
fn field_shape_relation_without_definition_has_no_shape() {
    assert_eq!(field_shape(&bare_field(FieldType::Relation)), Err(ShapeError::at(ShapeGap::RelationWithoutEntity)));
}

#[test]
fn a_position_without_a_shape_is_a_typed_error_naming_where() {
    let field = |json: serde_json::Value| -> FieldDefinition { from_json_value(&json).unwrap() };
    let bare_object = field(serde_json::json!({ "type": "object" }));
    assert_eq!(field_shape(&bare_object), Err(ShapeError::at(ShapeGap::ObjectWithoutShape)));
    let bare_array = field(serde_json::json!({ "type": "array" }));
    assert_eq!(field_shape(&bare_array), Err(ShapeError::at(ShapeGap::ArrayWithoutItems)));
    let nested = field(serde_json::json!({
        "type": "object",
        "properties": { "rows": { "type": "array", "items": { "type": "object", "properties": { "cell": { "type": "object" } } } } }
    }));
    let error = field_shape(&nested).unwrap_err();
    assert_eq!(error.gap, ShapeGap::ObjectWithoutShape);
    assert_eq!(error.path, vec!["rows".to_string(), "[]".to_string(), "cell".to_string()]);
    assert_eq!(error.to_string(), "no declared shape at `rows.[].cell`: an object with no properties, items or additionalProperties");
    let control = field(serde_json::json!({
        "type": "object",
        "properties": { "rows": { "type": "array", "items": { "type": "object", "properties": { "cell": { "type": "string" } } } } }
    }));
    assert!(field_shape(&control).is_ok(), "control: every position declares its shape");
    for text in ["array", "list", "json", "tensor", ""] {
        assert!(payload_type_shape(text).is_err(), "{text:?}");
    }
    assert_eq!(payload_type_shape("[array]").unwrap_err().path, vec!["[]".to_string()]);
    assert!(payload_type_shape("[string]").is_ok(), "control: a typed list has a shape");
}

#[test]
fn test_oir_value_conversions() {
    let v: OirValue = true.into();
    assert_eq!(v.as_bool(), Some(true));

    let v: OirValue = 42.0.into();
    assert_eq!(v.as_number(), Some(42.0));

    let v: OirValue = "hello".into();
    assert_eq!(v.as_str(), Some("hello"));
}

#[test]
fn test_transition_from_matches() {
    let single = OirTransitionFrom::Single("idle".to_string());
    assert!(single.matches("idle"));
    assert!(!single.matches("running"));

    let multiple = OirTransitionFrom::Multiple(vec!["a".to_string(), "b".to_string()]);
    assert!(multiple.matches("a"));
    assert!(multiple.matches("b"));
    assert!(!multiple.matches("c"));

    let any = OirTransitionFrom::Any;
    assert!(any.matches("anything"));
}

#[test]
fn test_oir_entity_shared_round_trips_true() {
    let mut entity = OirEntity::new("Session");
    entity.shared = true;

    let serialized = serde_json::to_string(&entity).unwrap();
    assert!(serialized.contains("\"shared\":true"));

    let deserialized: OirEntity = from_json_str(&serialized).unwrap();
    assert!(deserialized.shared);
}

#[test]
fn test_oir_entity_shared_defaults_false_when_absent() {
    let json = r#"{
            "name": "Task",
            "collection": "task",
            "persistence": "persistent",
            "fields": []
        }"#;
    let entity: OirEntity = from_json_str(json).unwrap();
    assert!(!entity.shared);
}

#[test]
fn test_oir_entity_shared_false_omitted_from_serialization() {
    let entity = OirEntity::new("Task");
    assert!(!entity.shared);
    let serialized = serde_json::to_string(&entity).unwrap();
    assert!(!serialized.contains("shared"));
}

#[test]
fn test_oir_field_intrinsic_round_trips_true() {
    let mut field = OirField::new("viewState", OirType::String);
    field.intrinsic = true;
    let serialized = serde_json::to_string(&field).unwrap();
    assert!(serialized.contains("\"intrinsic\":true"));
    let deserialized: OirField = from_json_str(&serialized).unwrap();
    assert!(deserialized.intrinsic);
}

#[test]
fn test_oir_field_intrinsic_defaults_false_when_absent() {
    let json = r#"{ "name": "x", "fieldType": { "kind": "string" } }"#;
    let field: OirField = from_json_str(json).unwrap();
    assert!(!field.intrinsic);
}

#[test]
fn test_oir_field_intrinsic_false_omitted_from_serialization() {
    let field = OirField::new("x", OirType::String);
    let serialized = serde_json::to_string(&field).unwrap();
    assert!(!serialized.contains("intrinsic"));
}

#[test]
fn test_oir_entity_frame_fields_lists_only_intrinsic_names() {
    let mut entity = OirEntity::new("Wizard");
    entity.fields.push(OirField::new("id", OirType::String));
    let mut frame_field = OirField::new("currentStepIndex", OirType::Integer);
    frame_field.intrinsic = true;
    entity.fields.push(frame_field);
    assert_eq!(entity.frame_fields(), vec!["currentStepIndex"]);
}

#[test]
fn test_oir_entity_required_create_field_names_excludes_stamped_intrinsic_and_defaulted() {
    let mut entity = OirEntity::new("Note");
    entity.fields.push(OirField::new("id", OirType::String)); // FRAMEWORK_STAMPED_FIELDS
    entity
        .fields
        .push(OirField::new("content", OirType::String)); // the real required column
    entity
        .fields
        .push(OirField::optional("summary", OirType::String)); // not required at all
    let mut frame_field = OirField::new("workingCopy", OirType::String);
    frame_field.intrinsic = true;
    entity.fields.push(frame_field); // required but @intrinsic
    let mut defaulted = OirField::new("priority", OirType::String);
    defaulted.default = Some(OirValue::String("normal".to_string()));
    entity.fields.push(defaulted); // required but declares a default
    assert_eq!(entity.required_create_field_names(), vec!["content"]);
}

#[test]
fn test_oir_entity_required_create_field_names_excludes_merged_from() {
    // ChatMessage.content is host-authored and required; ChatMessage.name
    // was added by the inline phase's rebind merge from BrowseItem and
    // must NOT count as a required create column — BrowseItem's `!` is
    // its own write contract, never ChatMessage's.
    let mut entity = OirEntity::new("ChatMessage");
    entity
        .fields
        .push(OirField::new("content", OirType::String));
    let mut merged = OirField::new("name", OirType::String);
    merged.merged_from = Some("BrowseItem".to_string());
    entity.fields.push(merged);
    assert_eq!(entity.required_create_field_names(), vec!["content"]);
}

#[test]
fn test_oir_trait_dispatch_round_trips_declared_mode() {
    let mut t = OirTrait::new("Toggle");
    t.dispatch = Some(crate::schema::types::DispatchMode::Client);
    let serialized = serde_json::to_string(&t).unwrap();
    assert!(serialized.contains("\"dispatch\":\"client\""));
    let deserialized: OirTrait = from_json_str(&serialized).unwrap();
    assert_eq!(deserialized.dispatch, Some(crate::schema::types::DispatchMode::Client));
}

#[test]
fn test_oir_trait_dispatch_defaults_absent() {
    let t = OirTrait::new("Toggle");
    assert_eq!(t.dispatch, None);
    let serialized = serde_json::to_string(&t).unwrap();
    assert!(!serialized.contains("\"dispatch\""));
    let deserialized: OirTrait = from_json_str(&serialized).unwrap();
    assert_eq!(deserialized.dispatch, None);
}

#[test]
fn test_dispatch_mode_runtime_entity_without_declaration_is_server() {
    let mut entity = OirEntity::new("Cursor");
    entity.persistence = OirPersistence::Runtime;
    let t = OirTrait::new("Move");
    assert_eq!(
        t.dispatch_mode(Some(&entity), &crate::runs_on::Residence::none()),
        OirDispatchMode::PersistedAwaited
    );
}

#[test]
fn test_dispatch_mode_client_is_client_only_whatever_the_entity() {
    let mut runtime = OirEntity::new("Cursor");
    runtime.persistence = OirPersistence::Runtime;
    let persistent = OirEntity::new("Draft");
    let mut t = OirTrait::new("Move");
    t.dispatch = Some(crate::schema::types::DispatchMode::Client);
    for entity in [Some(&runtime), Some(&persistent), None] {
        assert_eq!(
            t.dispatch_mode(entity, &crate::runs_on::Residence::none()),
            OirDispatchMode::HybridClientOnly
        );
    }
}

#[test]
fn test_oir_trait_optimistic_dispatch_is_refused_and_client_accepted() {
    let refused = from_json_str::<OirTrait>(r#"{"name":"Edit","dispatch":"optimistic"}"#).unwrap_err().to_string();
    assert!(refused.contains("`[optimistic]` retired (P-071)"), "{refused}");
    let mut value = serde_json::to_value(OirTrait::new("Edit")).unwrap();
    value["dispatch"] = serde_json::json!("client");
    let accepted: OirTrait = serde_json::from_value(value).unwrap();
    assert_eq!(accepted.dispatch, Some(crate::schema::types::DispatchMode::Client));
}

#[test]
fn test_dispatch_mode_persisted_awaited_by_default() {
    let entity = OirEntity::new("Order");
    let t = OirTrait::new("Checkout");
    assert_eq!(
        t.dispatch_mode(Some(&entity), &crate::runs_on::Residence::none()),
        OirDispatchMode::PersistedAwaited
    );
    assert_eq!(
        t.dispatch_mode(None, &crate::runs_on::Residence::none()),
        OirDispatchMode::PersistedAwaited
    );
}

#[test]
fn optional_constructor_is_idempotent() {
    let once = OirType::optional(OirType::String);
    let twice = OirType::optional(once.clone());
    assert_eq!(once, twice);
    assert_eq!(
        twice,
        OirType::Optional {
            inner: Box::new(OirType::String)
        }
    );
}

#[test]
fn effective_type_unwraps_exactly_one_optional_layer() {
    // Via the `OirField::optional` constructor (required:false + Optional wrapper).
    let via_constructor = OirField::optional("x", OirType::String);
    assert_eq!(via_constructor.effective_type(), (&OirType::String, true));

    // Via a struct literal recording optionality only as `required:false`
    // (the shape an event-payload field carries).
    let via_required_flag = OirField {
        declared: None,
        field_type: OirType::String,
        required: false,
        ..OirField::new("x", OirType::String)
    };
    assert_eq!(via_required_flag.effective_type(), (&OirType::String, true));

    let required = OirField::new("x", OirType::String);
    assert_eq!(required.effective_type(), (&OirType::String, false));
}

#[test]
fn an_optional_field_over_an_already_nullable_type_wraps_once() {
    let field = OirField::optional("v", OirType::optional(OirType::Number));
    assert_eq!(field.field_type, OirType::optional(OirType::Number));
    assert_eq!(field.effective_type(), (&OirType::Number, true));
}

#[test]
fn control_an_optional_field_over_a_plain_type_wraps_once() {
    let field = OirField::optional("v", OirType::Number);
    assert_eq!(field.field_type, OirType::optional(OirType::Number));
    assert_eq!(field.effective_type(), (&OirType::Number, true));
}

#[test]
fn a_sealed_type_name_in_a_payload_is_that_nominal_type_never_an_entity_reference() {
    assert_eq!(payload_type_shape("Verified").unwrap(), OirType::TypeRef { name: "Verified".to_string() });
    assert_eq!(payload_type_shape("[Verified]").unwrap(), OirType::array(OirType::TypeRef { name: "Verified".to_string() }));
    assert_eq!(payload_type_shape("Note").unwrap(), OirType::Reference { entity: "Note".to_string() }, "control: another name is an entity");
}

#[test]
fn config_fields_carry_each_knobs_type_and_declared_default_sorted_by_name() {
    let mut t = OirTrait::new("Game");
    assert!(t.config_fields().is_empty(), "control: a trait with no config has no config fields");
    let schema: OirConfigSchema = [
        ("running", OirType::Boolean),
        ("pointsPerKill", OirType::Number),
        ("label", OirType::String),
        ("forwarded", OirType::String),
    ]
    .into_iter()
    .map(|(k, ty)| (k.to_string(), OirConfigFieldType { field_type: ty, values: None }))
    .collect();
    t.declared_config_schema = Some(schema);
    t.declared_config_defaults = Some(
        [
            ("running", OirValue::Bool(true)),
            ("pointsPerKill", OirValue::Number(10.0)),
            ("forwarded", OirValue::String("@config.title".to_string())),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect(),
    );
    let fields = t.config_fields();
    let names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, ["forwarded", "label", "pointsPerKill", "running"]);
    let by = |n: &str| fields.iter().find(|f| f.name == n).expect(n);
    assert_eq!(by("running").default, Some(OirValue::Bool(true)));
    assert_eq!(by("pointsPerKill").default, Some(OirValue::Number(10.0)));
    assert!(by("running").required);
    assert!(by("label").default.is_none() && !by("label").required, "no default: optional");
    assert!(by("forwarded").default.is_none() && !by("forwarded").required, "a forward is not a default");
}

#[test]
fn payload_fields_are_required_only_where_the_author_marked_them_sorted_by_name() {
    let mut e = OirEvent::new("UNITS_CHANGED");
    assert!(e.payload_fields().is_empty(), "control: an event with no payload has no payload fields");
    let mut schema = OirTypeMap::default();
    schema.insert("playersAlive".to_string(), OirType::Number);
    schema.insert("enemiesAlive".to_string(), OirType::Number);
    schema.insert("label".to_string(), OirType::String);
    e.payload_schema = Some(schema);
    e.payload_required_fields.insert("label".to_string());
    let fields = e.payload_fields();
    let shape: Vec<(&str, bool, &OirType)> = fields.iter().map(|f| (f.name.as_str(), f.required, &f.field_type)).collect();
    assert_eq!(
        shape,
        [("enemiesAlive", false, &OirType::Number), ("label", true, &OirType::String), ("playersAlive", false, &OirType::Number)]
    );
    assert_eq!(fields[0].effective_type(), (&OirType::Number, true), "an unmarked key reads as optional");
    assert_eq!(fields[1].effective_type(), (&OirType::String, false), "control: a `!` key stays required");
}

#[test]
fn a_named_payload_shape_references_declared_aliases_by_name_and_the_structural_shape_is_unchanged() {
    let matched: crate::schema::types::PayloadField = from_json_value(&(serde_json::json!({
        "name": "matched", "type": "union", "required": true, "projectedFrom": { "type": "Matched" },
        "properties": [
            { "name": "MatchedText", "type": "object", "projectedFrom": { "type": "MatchedText" },
              "properties": [{ "name": "text", "type": "string", "required": true }] },
            { "name": "MatchedIndex", "type": "object", "projectedFrom": { "type": "MatchedIndex" },
              "properties": [{ "name": "index", "type": "int", "required": true }] }
        ]
    })))
    .unwrap();
    let declared = |n: &str| ["Matched", "MatchedText", "MatchedIndex"].contains(&n);
    assert_eq!(
        payload_field_shape_named(&matched, &|_| false, &declared).unwrap(),
        OirType::TypeRef { name: "Matched".to_string() }
    );
    let OirType::Union { variants } = declared_alias_shape_named(std::slice::from_ref(&{
        let mut body = matched.clone();
        body.name = String::new();
        body
    }), &declared)
    .unwrap() else {
        panic!("the alias body is the union itself")
    };
    let arms: Vec<(&str, &OirType)> = variants.iter().map(|v| (v.name.as_str(), &v.field_type)).collect();
    assert_eq!(
        arms,
        [
            ("MatchedText", &OirType::TypeRef { name: "MatchedText".to_string() }),
            ("MatchedIndex", &OirType::TypeRef { name: "MatchedIndex".to_string() })
        ]
    );
    assert!(
        matches!(payload_field_shape_named(&matched, &|_| false, &|_| false).unwrap(), OirType::Union { .. }),
        "control: a name that is not a declared alias stays structural"
    );
    assert!(
        matches!(payload_field_shape(&matched).unwrap(), OirType::Union { .. }),
        "control: the structural shape the kernel checks with is unchanged"
    );
    let mut list = matched.clone();
    list.field_type = "[union]".to_string();
    assert_eq!(
        payload_field_shape_named(&list, &|_| false, &declared).unwrap(),
        OirType::array(OirType::TypeRef { name: "Matched".to_string() }),
        "a list of a declared alias is a list of its name"
    );
}

#[test]
fn a_named_record_lists_its_fields_in_name_order_and_a_union_keeps_its_arm_order() {
    let record: Vec<crate::schema::types::PayloadField> = from_json_value(&(serde_json::json!([
        { "name": "type", "type": "string" }, { "name": "text", "type": "string", "required": true }
    ])))
    .unwrap();
    let OirType::Struct { fields, .. } = declared_alias_shape_named(&record, &|_| false).unwrap() else { panic!("a record") };
    assert_eq!(fields.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["text", "type"]);
    let OirType::Struct { fields, .. } = declared_alias_shape(&record).unwrap() else { panic!("a record") };
    assert_eq!(fields.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["type", "text"], "control: the structural shape keeps declared order");
    let union: crate::schema::types::PayloadField = from_json_value(&(serde_json::json!({
        "name": "", "type": "union", "properties": [
            { "name": "Zed", "type": "object", "properties": [{ "name": "z", "type": "string" }] },
            { "name": "Alpha", "type": "object", "properties": [{ "name": "a", "type": "string" }] } ] })))
    .unwrap();
    let OirType::Union { variants } = declared_alias_shape_named(std::slice::from_ref(&union), &|_| false).unwrap() else { panic!("a union") };
    assert_eq!(variants.iter().map(|v| v.name.as_str()).collect::<Vec<_>>(), ["Zed", "Alpha"], "union arms keep declared order");
}

#[test]
fn config_fields_give_an_evaluated_knob_default_no_static_value() {
    let mut t = OirTrait::new("Chrome");
    let schema: OirConfigSchema = [
        ("path", OirType::String),
        ("viewer", OirType::String),
        ("tags", OirType::Array { inner: Box::new(OirType::String) }),
        ("links", OirType::Array { inner: Box::new(OirType::Node) }),
        ("content", OirType::SExpr),
        ("label", OirType::Node),
    ]
    .into_iter()
    .map(|(k, ty)| (k.to_string(), OirConfigFieldType { field_type: ty, values: None }))
    .collect();
    t.declared_config_schema = Some(schema);
    let s = |v: &str| OirValue::String(v.to_string());
    let link = |href: OirValue| {
        OirValue::Object([("href".to_string(), href)].into_iter().collect())
    };
    t.declared_config_defaults = Some(
        [
            ("path", OirValue::Array(vec![s("str/concat"), s("a"), s("b")])),
            ("viewer", s("@user.name")),
            ("tags", OirValue::Array(vec![s("a"), s("b")])),
            ("links", OirValue::Array(vec![link(OirValue::Array(vec![s("str/concat"), s("/"), s("x")]))])),
            ("content", OirValue::Object([("type".to_string(), s("typography"))].into_iter().collect())),
            ("label", s("Loading")),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect(),
    );
    let fields = t.config_fields();
    let by = |n: &str| fields.iter().find(|f| f.name == n).expect(n);
    for evaluated in ["path", "viewer", "links", "content", "label"] {
        assert!(by(evaluated).default.is_none() && !by(evaluated).required, "{evaluated}");
    }
    assert_eq!(by("tags").default, Some(OirValue::Array(vec![s("a"), s("b")])), "control: a list literal stays");
}

#[test]
fn close_named_types_registers_an_alias_reached_only_through_a_union_or_map() {
    let wire_ref = || OirType::TypeRef { name: "Wire".into() };
    let wire = OirType::Union {
        variants: vec![
            OirField::new("string", OirType::String),
            OirField::new("map", OirType::map(OirType::String, OirType::optional(wire_ref()))),
        ]
        .into(),
    };
    let mut module = OirModule::new("App", "1.0.0");
    let mut doc = OirEntity::new("Doc");
    doc.fields.push(OirField::new(
        "fields",
        OirType::Union { variants: vec![OirField::new("array", OirType::array(OirType::optional(wire_ref())))].into() },
    ));
    module.entities.push(doc);
    let table = wire.clone();
    module
        .close_named_types(|name| Ok::<_, ()>((name == "Wire").then(|| table.clone())))
        .unwrap();
    assert_eq!(module.named_types.get("Wire"), Some(&wire));
    let mut control = OirModule::new("App", "1.0.0");
    control.entities.push(OirEntity::new("Plain"));
    control.close_named_types(|_| Ok::<_, ()>(Some(OirType::String))).unwrap();
    assert!(control.named_types.is_empty(), "control: nothing referenced, nothing registered");
}

#[test]
fn the_exact_version_helper_refuses_the_wrong_version_and_accepts_the_right_one() {
    #[derive(serde::Deserialize)]
    struct Declared {
        #[serde(default, deserialize_with = "deserialize_type_contract_version")]
        v: Option<u32>,
    }
    #[derive(serde::Deserialize)]
    struct Resolved {
        #[serde(deserialize_with = "deserialize_resolved_contract_version")]
        v: u32,
    }
    assert_eq!(from_json_str::<Declared>(r#"{"v":1}"#).unwrap().v, Some(1));
    assert_eq!(from_json_str::<Declared>("{}").unwrap().v, None);
    let err = from_json_str::<Declared>(r#"{"v":2}"#).err().map(|e| e.to_string()).unwrap_or_default();
    assert!(err.contains("unsupported type contract version 2; this build reads 1"), "{err}");
    assert_eq!(from_json_str::<Resolved>(r#"{"v":2}"#).unwrap().v, 2);
    assert!(from_json_str::<Resolved>(r#"{"v":1}"#).is_err());
}

#[test]
fn a_guard_with_an_empty_name_is_refused_naming_the_value() {
    let expression = r#""expression":{"type":"bool","value":true}"#;
    let guard = from_json_str::<OirGuard>(&format!(r#"{{"name":"g",{expression}}}"#)).unwrap();
    assert_eq!(guard.name, "g");
    let err = from_json_str::<OirGuard>(&format!(r#"{{"name":"",{expression}}}"#));
    assert!(err.unwrap_err().to_string().contains(r#"string "", expected a non-empty string"#));
}
