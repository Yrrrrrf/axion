use super::*;
use crate::contract::{FieldBehavior, IdentityComponent, IdentitySpec, RoutineParameter};
use serde_json::json;

fn field(name: &str, kind: &str, nullable: bool) -> Column {
    Column {
        name: name.into(),
        is_nullable: nullable,
        logical_type: LogicalType::new(kind, nullable),
        ..Default::default()
    }
}

#[test]
fn operation_models_distinguish_defaults_null_and_missing() {
    let mut id = field("id", "integer", false);
    id.generated = true;
    id.is_pk = true;
    let mut quantity = field("quantity", "integer", false);
    quantity.default_value = Some("7".into());
    let mut computed = field("total", "integer", false);
    computed.generated = true;
    computed.read_only = true;
    let note = field("note", "string", true);
    let resource = Resource {
        columns: vec![id, quantity, note, computed],
        ..Default::default()
    };
    assert_eq!(
        normalize_record(&resource, Purpose::Create, json!({})).unwrap(),
        json!({})
    );
    assert_eq!(
        normalize_record(&resource, Purpose::Create, json!({"id":"4","note":null})).unwrap(),
        json!({"id":4,"note":null})
    );
    assert!(matches!(
        normalize_record(&resource, Purpose::Create, json!({"total":4})),
        Err(EngineError::Invalid(_))
    ));
    assert!(normalize_record(&resource, Purpose::Create, json!({"quantity":null})).is_err());
    assert!(normalize_record(&resource, Purpose::Update, json!({"id":3})).is_err());
    assert!(normalize_record(&resource, Purpose::Update, json!({"unknown":"field"})).is_err());
    assert!(matches!(
        normalize_record(
            &resource,
            Purpose::Read,
            json!({"id":1,"quantity":7,"total":7})
        ),
        Err(EngineError::InvalidRecord(_))
    ));
    let full = json!({"id":1,"quantity":7,"note":null,"total":7});
    assert_eq!(
        normalize_record(&resource, Purpose::Read, full.clone()).unwrap(),
        full
    );
}

#[test]
fn strict_native_id_keeps_string_and_int_branches_distinct() {
    let int = LogicalType::new("integer", false);
    let string = LogicalType::new("string", false);
    let union = LogicalType {
        variants: vec![int.clone(), string.clone()],
        ..LogicalType::new("union", false)
    };
    let tuple = LogicalType {
        items: vec![string, union],
        ..LogicalType::new("tuple", false)
    };
    let resource = Resource {
        columns: vec![Column {
            name: "_key".into(),
            logical_type: tuple.clone(),
            ..Default::default()
        }],
        identity_spec: IdentitySpec {
            strategy: "native".into(),
            components: vec![IdentityComponent {
                name: "_key".into(),
                r#type: tuple,
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    };
    for key in [json!(["tenant", 42]), json!(["tenant", "42"])] {
        let record = json!({"_key":key});
        assert_eq!(
            normalize_record(&resource, Purpose::Create, record.clone()).unwrap(),
            record
        );
    }
    assert!(normalize_record(&resource, Purpose::Create, json!({"_key":["tenant",true]})).is_err());
    assert_eq!(normalize_value(&int, json!(true), false).unwrap(), json!(1));
    assert_eq!(
        normalize_value(&int, json!(" 1_234.00 "), false).unwrap(),
        json!(1234)
    );
    assert!(normalize_value(&int, json!(1.0), true).is_err());
}

#[test]
fn nested_optional_fields_are_not_nullable_and_set_elements_are_unique() {
    let text = LogicalType::new("string", false);
    let profile = LogicalType {
        fields: vec![("zip".into(), text.clone())],
        optional_fields: vec!["zip".into()],
        ..LogicalType::new("object", false)
    };
    assert_eq!(
        normalize_value(&profile, json!({}), false).unwrap(),
        json!({})
    );
    assert!(normalize_value(&profile, json!({"zip":null}), false).is_err());
    assert!(normalize_value(&profile, json!({"unknown":"x"}), false).is_err());
    let values = LogicalType {
        element: Some(Box::new(text)),
        min_length: Some(1),
        ..LogicalType::new("set", false)
    };
    assert!(normalize_value(&values, json!(["a", "a"]), false).is_err());
    assert!(normalize_value(&values, json!([]), false).is_err());
    assert_eq!(
        normalize_value(&values, json!(["a", "b"]), false).unwrap(),
        json!(["a", "b"])
    );
}

#[test]
fn decimal_precision_and_temporal_wire_forms_match_reference() {
    let decimal = LogicalType {
        precision: Some(6),
        scale: Some(2),
        ..LogicalType::new("decimal", false)
    };
    assert_eq!(
        normalize_value(&decimal, json!("1.200"), false).unwrap(),
        json!("1.200")
    );
    assert!(normalize_value(&decimal, json!("12345.00"), false).is_err());
    assert!(normalize_value(&decimal, json!("0.0012"), false).is_err());
    let native = LogicalType {
        precision: Some(2),
        scale: Some(-2),
        ..decimal
    };
    assert_eq!(
        normalize_value(&native, json!("100.012"), false).unwrap(),
        json!("100.012")
    );
    let unconstrained = LogicalType::new("decimal", false);
    let float: Value = serde_json::from_str("1e3").unwrap();
    assert_eq!(
        normalize_value(&unconstrained, float, false).unwrap(),
        json!("1000.0")
    );
    assert_eq!(
        normalize_value(&unconstrained, json!(".0000005"), false).unwrap(),
        json!("5E-7")
    );
    assert_eq!(
        normalize_value(&LogicalType::new("binary", false), json!("/w"), false).unwrap(),
        json!("_w==")
    );
    assert_eq!(
        normalize_value(
            &LogicalType::new("datetime", false),
            json!("2024-01-02T12:00:05.07+00:00"),
            false
        )
        .unwrap(),
        json!("2024-01-02T12:00:05.070000Z")
    );
    assert_eq!(
        normalize_value(
            &LogicalType::new("duration", false),
            json!("P366DT0.000001S"),
            false
        )
        .unwrap(),
        json!("P1Y1DT0.000001S")
    );
}

#[test]
fn explicit_unset_requires_field_and_backend_capability() {
    let mut column = field("optional", "string", true);
    column.behavior = Some(FieldBehavior {
        unset_allowed: true,
        ..Default::default()
    });
    let resource = Resource {
        columns: vec![column],
        ..Default::default()
    };
    assert!(validate_unset(&resource, &["optional".into()], true).is_ok());
    assert!(matches!(
        validate_unset(&resource, &["optional".into()], false),
        Err(EngineError::Unsupported(_))
    ));
    assert!(matches!(
        validate_unset(&resource, &["missing".into()], true),
        Err(EngineError::Invalid(_))
    ));
}

#[test]
fn routine_result_errors_are_not_client_argument_errors() {
    let integer = LogicalType::new("integer", false);
    let routine = Routine {
        parameters: vec![
            RoutineParameter {
                name: "input".into(),
                has_default: true,
                logical_type: integer.clone(),
                ..Default::default()
            },
            RoutineParameter {
                name: "output".into(),
                mode: "OUT".into(),
                logical_type: integer.clone(),
                ..Default::default()
            },
        ],
        result_type: integer,
        ..Default::default()
    };
    assert_eq!(
        normalize_routine_args(&routine, json!({})).unwrap(),
        json!({})
    );
    assert!(matches!(
        normalize_routine_args(&routine, json!({"output":3})),
        Err(EngineError::Invalid(_))
    ));
    assert!(matches!(
        normalize_routine_output(&routine, json!({"input":3})),
        Err(EngineError::InvalidRecord(_))
    ));
}
