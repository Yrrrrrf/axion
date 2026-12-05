use axion_codegen::{CodegenError, Target, generate, generate_from_json};
use axion_db::contract::{
    CONTRACT_VERSION, Capabilities, Column, FieldBehavior, IdentityComponent, IdentitySpec,
    LogicalType, Resource, ResourceId, Routine, RoutineParameter, SchemaGraph,
};
use pretty_assertions::assert_eq;
use serde_json::{Value, json};
use std::{
    fs,
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

fn full_capabilities() -> Capabilities {
    Capabilities {
        operations: vec![
            "read".into(),
            "create".into(),
            "update".into(),
            "delete".into(),
            "invoke".into(),
        ],
        ..Capabilities::default()
    }
}

fn col(name: &str, kind: &str, nullable: bool) -> Column {
    Column {
        name: name.into(),
        logical_type: LogicalType::new(kind, nullable),
        is_nullable: nullable,
        ..Column::default()
    }
}

fn billing_invoice_graph() -> SchemaGraph {
    let mut id_col = col("id", "integer", false);
    id_col.is_pk = true;
    id_col.generated = true;

    let amount_col = col("amount", "decimal", false);
    let note_col = col("note", "string", true);

    let mut invoice = Resource {
        name: "invoice".into(),
        schema: "billing".into(),
        columns: vec![id_col, amount_col, note_col],
        primary_key_columns: vec!["id".into()],
        comment: Some("Customer invoice /* safe */ end".into()),
        ..Resource::default()
    };
    invoice.infer_identity().unwrap();

    SchemaGraph {
        source: "postgres".into(),
        namespaces: vec!["billing".into()],
        resources: vec![invoice],
        capabilities: full_capabilities(),
        ..SchemaGraph::default()
    }
}

#[test]
fn programmatic_and_snapshot_wire_inputs_produce_identical_output() {
    let graph = billing_invoice_graph();
    let direct = generate(&graph, Target::TypeScript).unwrap();
    let wire_json = serde_json::to_string_pretty(&graph.to_wire()).unwrap();
    let from_json = generate_from_json(&wire_json, Target::TypeScript).unwrap();

    assert_eq!(direct, from_json);
    assert!(direct.contains("// Contract version: 1.1\n"));
    assert!(direct.contains(&format!("// Graph revision: {}\n", graph.revision())));
    assert!(direct.contains("export interface BillingInvoice {"));
    assert!(direct.contains("export interface BillingInvoiceCreate {"));
    assert!(direct.contains("export interface BillingInvoiceUpdate {"));
    assert!(direct.contains("export interface BillingInvoiceIdentity {"));
    assert!(direct.contains("export interface AxionSchema {"));
    // Comment terminator neutralized
    assert!(direct.contains("/** Customer invoice /* safe *\\/ end */"));
    // No unused helpers emitted
    assert!(!direct.contains("AxionJson"));
    assert!(!direct.contains("AxionRecordRef"));
    assert!(!direct.contains("AxionIdentityValue"));
}

#[test]
fn snapshot_validation_rejects_bad_envelopes_versions_and_metadata_mismatches() {
    let err = generate_from_json("{ not valid json", Target::TypeScript).unwrap_err();
    assert!(matches!(err, CodegenError::InvalidJson { line: 1, .. }));

    // Missing contract_version
    let err = generate_from_json(
        r#"{"source":"s","namespaces":[],"resources":[],"relationships":[],"routines":[],"capabilities":{}}"#,
        Target::TypeScript,
    )
    .unwrap_err();
    assert!(matches!(err, CodegenError::InvalidSnapshot { .. }));

    // Unsupported contract_version
    let err = generate_from_json(
        r#"{"contract_version":"9.9","source":"s","namespaces":[],"resources":[],"relationships":[],"routines":[],"capabilities":{}}"#,
        Target::TypeScript,
    )
    .unwrap_err();
    assert_eq!(
        err,
        CodegenError::UnsupportedContractVersion {
            found: "9.9".into(),
            expected: CONTRACT_VERSION,
        }
    );

    // Missing required top-level collection
    let err = generate_from_json(
        r#"{"contract_version":"1.1","source":"s","namespaces":[],"resources":[],"routines":[],"capabilities":{}}"#,
        Target::TypeScript,
    )
    .unwrap_err();
    assert!(matches!(err, CodegenError::InvalidSnapshot { .. }));

    // Contradictory derived revision
    let graph = billing_invoice_graph();
    let mut wire = graph.to_wire();
    wire["revision"] = Value::String("deadbeef".into());
    let err = generate_from_json(&wire.to_string(), Target::TypeScript).unwrap_err();
    assert!(matches!(err, CodegenError::InconsistentSnapshot { .. }));

    // Contradictory derived resource id
    let mut wire = graph.to_wire();
    wire["resources"][0]["id"]["name"] = Value::String("other".into());
    let err = generate_from_json(&wire.to_string(), Target::TypeScript).unwrap_err();
    assert!(matches!(err, CodegenError::InconsistentSnapshot { .. }));

    // Invalid graph (missing namespace)
    let bad_graph = SchemaGraph {
        source: "s".into(),
        namespaces: vec![],
        resources: vec![billing_invoice_graph().resources.remove(0)],
        ..SchemaGraph::default()
    };
    let err = generate(&bad_graph, Target::TypeScript).unwrap_err();
    assert!(matches!(err, CodegenError::InvalidGraph { .. }));

    // Valid empty graph generates valid importable module
    let empty = SchemaGraph::default();
    let ts = generate(&empty, Target::TypeScript).unwrap();
    assert!(ts.contains("export type AxionSchema = Record<string, never>;"));
}

#[test]
fn lifecycle_model_covers_views_optional_reads_zero_field_mutations_and_composite_identity() {
    // 1. Read-only view: only Row, no Create/Update/Identity
    let view = Resource {
        name: "summary".into(),
        schema: "app".into(),
        is_view: true,
        kind: "view".into(),
        supported_operations: vec!["read".into()],
        columns: vec![
            col("total", "integer", false),
            Column {
                name: "optional_note".into(),
                logical_type: LogicalType::new("string", true),
                is_nullable: true,
                behavior: Some(FieldBehavior {
                    required_on_read: false,
                    create_allowed: false,
                    update_allowed: false,
                    ..FieldBehavior::default()
                }),
                ..Column::default()
            },
        ],
        ..Resource::default()
    };

    // 2. Table with composite PK, zero-field Update (all non-PK columns are read_only),
    // and an explicitly writable generated field on Create.
    let mut tenant_id = col("tenant_id", "uuid", false);
    tenant_id.is_pk = true;
    let mut seq = col("seq", "integer", false);
    seq.is_pk = true;
    seq.generated = true;
    seq.behavior = Some(FieldBehavior {
        create_allowed: true,
        update_allowed: false,
        required_on_create: Some(false),
        immutable: true,
        ..FieldBehavior::default()
    });
    let mut computed = col("computed", "string", false);
    computed.read_only = true;

    let mut composite = Resource {
        name: "audit_entry".into(),
        schema: "app".into(),
        columns: vec![tenant_id, seq, computed],
        primary_key_columns: vec!["tenant_id".into(), "seq".into()],
        ..Resource::default()
    };
    composite.infer_identity().unwrap();

    // 3. Hidden / non-readable resource must be omitted
    let hidden = Resource {
        name: "secret".into(),
        schema: "app".into(),
        supported_operations: vec!["create".into()],
        columns: vec![col("token", "string", false)],
        ..Resource::default()
    };

    let graph = SchemaGraph {
        source: "pg".into(),
        namespaces: vec!["app".into()],
        resources: vec![view, composite, hidden],
        capabilities: full_capabilities(),
        ..SchemaGraph::default()
    };

    let ts = generate(&graph, Target::TypeScript).unwrap();

    // View has Row only, with optional nullable field (no `| undefined`)
    assert!(ts.contains("export interface AppSummary {"));
    assert!(ts.contains("\"optional_note\"?: string | null;"));
    assert!(!ts.contains("AppSummaryCreate"));
    assert!(!ts.contains("AppSummaryUpdate"));
    assert!(!ts.contains("AppSummaryIdentity"));

    // Composite table: Create allows tenant_id (required) and seq (optional generated),
    // Update has zero writable non-PK fields -> Record<string, never>,
    // Identity has both components in order.
    assert!(ts.contains("export interface AppAuditEntryCreate {\n  \"tenant_id\": string;\n  \"seq\"?: number | string;\n}"));
    assert!(ts.contains("export type AppAuditEntryUpdate = Record<string, never>;"));
    assert!(ts.contains("export interface AppAuditEntryIdentity {\n  \"tenant_id\": string;\n  \"seq\": number | string;\n}"));

    // Non-readable resource is omitted
    assert!(!ts.contains("AppSecret"));
}

#[test]
fn recursive_wire_types_and_routines_and_collisions_are_deterministic() {
    let mut open_obj_with_add = LogicalType::new("object", false);
    open_obj_with_add.open = Some(true);
    open_obj_with_add.fields = vec![
        ("required_k".into(), LogicalType::new("integer", false)),
        ("opt_k".into(), LogicalType::new("boolean", true)),
    ];
    open_obj_with_add.optional_fields = vec!["opt_k".into()];
    open_obj_with_add.additional_type = Some(Box::new(LogicalType::new("string", false)));

    let mut closed_empty = LogicalType::new("object", false);
    closed_empty.open = Some(false);

    let mut union_ty = LogicalType::new("union", false);
    union_ty.variants = vec![
        LogicalType {
            kind: "tuple".into(),
            nullable: false,
            items: vec![
                LogicalType::new("string", false),
                LogicalType::new("integer", true),
            ],
            ..LogicalType::default()
        },
        LogicalType {
            kind: "enum".into(),
            nullable: false,
            values: vec!["a\"b".into(), "line\u{2028}sep".into(), "__proto__".into()],
            ..LogicalType::default()
        },
    ];

    let mut rec_ref_ty = LogicalType::new("record", true);
    rec_ref_ty.reference = Some(ResourceId {
        source: "pg".into(),
        namespace: "public".into(),
        name: "users".into(),
        kind: "table".into(),
    });

    let mut complex = Resource {
        name: "events".into(),
        schema: "public".into(),
        columns: vec![
            Column {
                name: "id".into(),
                logical_type: LogicalType::new("string", false),
                is_nullable: false,
                ..Column::default()
            },
            Column {
                name: "meta".into(),
                logical_type: LogicalType::new("json", true),
                is_nullable: true,
                ..Column::default()
            },
            Column {
                name: "payload".into(),
                logical_type: open_obj_with_add,
                is_nullable: false,
                ..Column::default()
            },
            Column {
                name: "empty_closed".into(),
                logical_type: closed_empty,
                is_nullable: false,
                ..Column::default()
            },
            Column {
                name: "choice".into(),
                logical_type: union_ty,
                is_nullable: false,
                ..Column::default()
            },
            Column {
                name: "target".into(),
                logical_type: rec_ref_ty,
                is_nullable: true,
                ..Column::default()
            },
            Column {
                name: "key_val".into(),
                logical_type: LogicalType::new("key", false),
                is_nullable: false,
                ..Column::default()
            },
            Column {
                name: "tags".into(),
                logical_type: LogicalType {
                    kind: "set".into(),
                    nullable: false,
                    element: Some(Box::new(LogicalType::new("string", true))),
                    ..LogicalType::default()
                },
                is_nullable: false,
                ..Column::default()
            },
            Column {
                name: "mystery".into(),
                logical_type: LogicalType::new("custom_vendor_type", false),
                is_nullable: false,
                ..Column::default()
            },
        ],
        identity_spec: IdentitySpec {
            strategy: "native".into(),
            components: vec![IdentityComponent {
                name: "id".into(),
                r#type: LogicalType::new("string", false),
                generated: true,
                native: None,
            }],
            equality: "backend".into(),
        },
        ..Resource::default()
    };

    // Colliding resources: `public.foo_bar` vs `public.foo-bar` vs `public.123items`
    let res_a = Resource {
        name: "foo_bar".into(),
        schema: "public".into(),
        columns: vec![col("v", "integer", false)],
        ..Resource::default()
    };
    let res_b = Resource {
        name: "foo-bar".into(),
        schema: "public".into(),
        columns: vec![col("v", "string", false)],
        ..Resource::default()
    };
    let res_digit = Resource {
        name: "123items".into(),
        schema: "99ns".into(),
        columns: vec![col("__proto__", "boolean", false)],
        ..Resource::default()
    };

    // Overloaded routines + void routine
    let routine_1 = Routine {
        schema: "public".into(),
        name: "calc".into(),
        object_type: "function".into(),
        signature_id: "int4".into(),
        supported: true,
        parameters: vec![
            RoutineParameter {
                name: "x".into(),
                mode: "IN".into(),
                has_default: false,
                logical_type: LogicalType::new("integer", false),
                ..RoutineParameter::default()
            },
            RoutineParameter {
                name: "scale".into(),
                mode: "IN".into(),
                has_default: true,
                logical_type: LogicalType::new("decimal", true),
                ..RoutineParameter::default()
            },
        ],
        result_type: LogicalType::new("decimal", false),
        ..Routine::default()
    };
    let routine_void = Routine {
        schema: "public".into(),
        name: "notify".into(),
        object_type: "procedure".into(),
        signature_id: "void0".into(),
        supported: true,
        return_type: Some("void".into()),
        ..Routine::default()
    };

    let graph1 = SchemaGraph {
        source: "pg".into(),
        namespaces: vec!["public".into(), "99ns".into()],
        resources: vec![
            complex.clone(),
            res_a.clone(),
            res_b.clone(),
            res_digit.clone(),
        ],
        routines: vec![routine_1.clone(), routine_void.clone()],
        capabilities: full_capabilities(),
        ..SchemaGraph::default()
    };

    // Reordered resources must produce the exact same declaration body (only header revision differs)
    complex.comment = None;
    let graph2 = SchemaGraph {
        source: "pg".into(),
        namespaces: vec!["99ns".into(), "public".into()],
        resources: vec![res_digit, res_b, res_a, complex],
        routines: vec![routine_void, routine_1],
        capabilities: full_capabilities(),
        ..SchemaGraph::default()
    };

    let ts1 = generate(&graph1, Target::TypeScript).unwrap();
    let ts2 = generate(&graph2, Target::TypeScript).unwrap();

    // Exact determinism on repeated runs
    assert_eq!(ts1, generate(&graph1, Target::TypeScript).unwrap());

    // Declaration body after 3-line header is byte-identical even when input order is reversed
    let body1 = ts1.lines().skip(3).collect::<Vec<_>>().join("\n");
    let body2 = ts2.lines().skip(3).collect::<Vec<_>>().join("\n");
    assert_eq!(body1, body2);

    // Check helpers, escaping, and routines
    assert!(ts1.contains("export type AxionJson ="));
    assert!(ts1.contains(
        "export interface AxionRecordRef<TResource extends AxionResourceId = AxionResourceId>"
    ));
    assert!(ts1.contains("export type AxionIdentityValue ="));
    assert!(ts1.contains("\"line\\u2028sep\""));
    assert!(ts1.contains("\"_99ns123items\"") || ts1.contains("export interface _99ns123items"));
    assert!(ts1.contains("export interface PublicFunctionCalc_int4Args {"));
    assert!(ts1.contains("export type PublicFunctionCalc_int4Result = string;"));
    assert!(ts1.contains("export type PublicProcedureNotify_void0Args = Record<string, never>;"));
    assert!(ts1.contains("export type PublicProcedureNotify_void0Result = null;"));

    // Duplicate routine declaration identity is rejected
    let mut dup_graph = graph1;
    dup_graph.routines.push(dup_graph.routines[0].clone());
    let err = generate(&dup_graph, Target::TypeScript).unwrap_err();
    assert!(matches!(err, CodegenError::Unrenderable { .. }));
}

#[test]
fn generated_typescript_passes_strict_tsc_with_exact_optional_property_types() {
    // Only run live tsc if available in PATH.
    if Command::new("tsc").arg("--version").output().is_err() {
        return;
    }

    let graph = billing_invoice_graph();
    let dts = generate(&graph, Target::TypeScript).unwrap();

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("axion_codegen_tsc_{nonce}"));
    fs::create_dir_all(&dir).unwrap();

    fs::write(dir.join("axion.d.ts"), &dts).unwrap();
    fs::write(
        dir.join("consumer.ts"),
        r#"
import type {
  AxionSchema,
  BillingInvoiceCreate,
  BillingInvoiceIdentity,
  BillingInvoice,
  BillingInvoiceUpdate,
} from "./axion";

type InvoiceCreateViaRegistry = AxionSchema["billing"]["invoice"]["table"]["Create"];
type InvoiceRowViaRegistry = AxionSchema["billing"]["invoice"]["table"]["Row"];

const draft: InvoiceCreateViaRegistry = { amount: "12.50", note: null };
const draft2 = { amount: "99.00" } satisfies BillingInvoiceCreate;
const patch: BillingInvoiceUpdate = { note: "updated" };
const patchNull: BillingInvoiceUpdate = { note: null };
const id: BillingInvoiceIdentity = { id: 42 };
const idStr: BillingInvoiceIdentity = { id: "9007199254740993" };

export function displayAmount(invoice: BillingInvoice): string {
  const _same: InvoiceRowViaRegistry = invoice;
  void _same;
  void draft;
  void draft2;
  void patch;
  void patchNull;
  void id;
  void idStr;
  return invoice.amount;
}

// Negative checks:
// @ts-expect-error amount must be string (decimal), not number
export const badAmount: BillingInvoiceCreate = { amount: 12.5 };

// @ts-expect-error amount is required on Create
export const missingRequired: BillingInvoiceCreate = { note: "hi" };

// @ts-expect-error id is excluded from Update
export const forbiddenIdentityUpdate: BillingInvoiceUpdate = { id: 1 };

// @ts-expect-error exactOptionalPropertyTypes forbids explicit undefined
export const explicitUndefined: BillingInvoiceUpdate = { note: undefined };
"#,
    )
    .unwrap();
    fs::write(
        dir.join("tsconfig.json"),
        serde_json::to_string_pretty(&json!({
            "compilerOptions": {
                "strict": true,
                "exactOptionalPropertyTypes": true,
                "noEmit": true,
                "skipLibCheck": false,
                "module": "ESNext",
                "target": "ES2022",
                "moduleResolution": "Bundler"
            },
            "include": ["axion.d.ts", "consumer.ts"]
        }))
        .unwrap(),
    )
    .unwrap();

    let output = Command::new("tsc")
        .arg("-p")
        .arg(dir.join("tsconfig.json"))
        .output()
        .unwrap();

    let _ = fs::remove_dir_all(&dir);

    assert!(
        output.status.success(),
        "tsc failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

#[test]
fn typescript_client_binds_supported_operations_and_passes_strict_tsc() {
    let graph = billing_invoice_graph();
    let client = generate(&graph, Target::TypeScriptClient).unwrap();
    assert!(client.contains("export function createAxionClient"));
    assert!(client.contains(r#"axionList<BillingInvoice>(http, "/billing/invoice")"#));

    if Command::new("tsc").arg("--version").output().is_err() {
        return;
    }
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("axion_client_tsc_{nonce}"));
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("axion-client.ts"), &client).unwrap();
    let output = Command::new("tsc")
        .args([
            "--noEmit",
            "--strict",
            "--exactOptionalPropertyTypes",
            "--noUnusedLocals",
            "--noUnusedParameters",
            "--target",
            "es2022",
            "--lib",
            "es2022,dom,dom.iterable",
            "axion-client.ts",
        ])
        .current_dir(&dir)
        .output()
        .unwrap();
    let _ = fs::remove_dir_all(&dir);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn csharp_rows_writes_and_client_follow_the_graph() {
    let graph = serde_json::json!({
        "contract_version": axion_db::contract::CONTRACT_VERSION,
        "source": "default",
        "namespaces": ["dbo"],
        "resources": [{
            "schema": "dbo", "name": "items",
            "columns": [
                {"name": "id", "sql_type": "int", "is_pk": true, "generated": true, "read_only": true},
                {"name": "name", "sql_type": "text"},
                {"name": "note", "sql_type": "text", "is_nullable": true}
            ],
            "primary_key_columns": ["id"],
            "identity_spec": {"strategy": "columns", "equality": "backend", "components": [{"name": "id", "type": {"kind": "integer", "nullable": false}, "generated": true}]},
            "supported_operations": ["read", "create", "update", "delete"]
        }],
        "relationships": [],
        "routines": [],
        "capabilities": {"operations": ["read", "create", "update", "delete"]}
    });
    let out = axion_codegen::generate_from_json(&graph.to_string(), axion_codegen::Target::CSharp)
        .unwrap();
    for expected in [
        "public sealed record DboItems",
        "public required long Id { get; init; }",
        "public string? Note { get; init; }",
        "public required string Name { init => Set(\"name\", value); }",
        "public string? Note { init => Set(\"note\", value); }",
        "public DboSchema Dbo => new(http);",
        "public Task<DboItems> GetAsync(long id,",
        "public Task DeleteAsync(long id,",
        "[JsonSerializable(typeof(List<DboItems>))]",
    ] {
        assert!(out.contains(expected), "missing `{expected}` in:\n{out}");
    }
    // The generated key is never writable.
    assert!(!out.contains("Set(\"id\""));
}

#[test]
fn logged_types_match_the_generated_csharp() {
    let columns = serde_json::json!([
        {"name": "id", "sql_type": "int", "is_pk": true},
        {"name": "label", "sql_type": "text", "is_nullable": true},
        {"name": "price", "sql_type": "decimal"},
        {"name": "active", "sql_type": "boolean", "is_nullable": true},
        {"name": "ratio", "sql_type": "double precision"},
        {"name": "owner", "sql_type": "uuid"},
        {"name": "seen", "sql_type": "timestamp", "is_nullable": true}
    ]);
    let graph = serde_json::json!({
        "contract_version": axion_db::contract::CONTRACT_VERSION,
        "source": "default",
        "namespaces": ["dbo"],
        "resources": [{
            "schema": "dbo", "name": "items", "columns": columns,
            "primary_key_columns": ["id"],
            "identity_spec": {"strategy": "columns", "equality": "backend",
                "components": [{"name": "id", "type": {"kind": "integer", "nullable": false}}]},
            "supported_operations": ["read"]
        }],
        "relationships": [], "routines": [],
        "capabilities": {"operations": ["read"]}
    });
    let out = axion_codegen::generate_from_json(&graph.to_string(), axion_codegen::Target::CSharp)
        .unwrap();
    for raw in columns.as_array().unwrap() {
        let column: axion_db::contract::Column = serde_json::from_value(raw.clone()).unwrap();
        let logged = axion_db::Language::CSharp.column_type_name(&column);
        let mut property = column.name.clone();
        property[..1].make_ascii_uppercase();
        assert!(
            out.contains(&format!(" {logged} {property} {{ get; init; }}")),
            "log says `{logged}` for {property}, generated:\n{out}"
        );
    }
}

#[test]
fn generated_proto_compiles_with_protoc_and_preserves_lockfile() {
    use std::fs;
    use std::process::Command;
    use std::time::{SystemTime, UNIX_EPOCH};

    let graph = serde_json::json!({
        "contract_version": axion_db::contract::CONTRACT_VERSION,
        "source": "default",
        "namespaces": ["dbo"],
        "enums": [{
            "schema": "dbo",
            "name": "order_status",
            "values": ["pending", "paid", "shipped"]
        }],
        "resources": [{
            "schema": "dbo",
            "name": "orders",
            "columns": [
                {"name": "id", "sql_type": "int", "is_pk": true, "generated": true, "read_only": true},
                {"name": "status", "sql_type": "order_status", "logical_type": {"kind": "enum", "nullable": false, "values": ["pending", "paid", "shipped"], "native": "order_status", "native_namespace": "dbo"}},
                {"name": "total", "sql_type": "decimal"},
                {"name": "meta", "sql_type": "jsonb", "is_nullable": true, "logical_type": {"kind": "object", "nullable": true}},
                {"name": "legacy_note", "sql_type": "text", "is_nullable": true}
            ],
            "primary_key_columns": ["id"],
            "identity_spec": {
                "strategy": "columns",
                "equality": "backend",
                "components": [{"name": "id", "type": {"kind": "integer", "bits": 32, "nullable": false}, "generated": true}]
            },
            "supported_operations": ["read", "create", "update", "delete"]
        }],
        "relationships": [],
        "routines": [{
            "schema": "dbo",
            "name": "calc_tax",
            "type": "scalar",
            "object_type": "function",
            "signature_id": "abc123",
            "identity_arguments": "decimal",
            "parameters": [{
                "name": "amount",
                "type": "decimal",
                "mode": "IN",
                "has_default": false,
                "logical_type": {"kind": "decimal", "nullable": false}
            }],
            "return_type": "decimal",
            "result_type": {"kind": "decimal", "nullable": false},
            "supported": true
        }],
        "capabilities": {"operations": ["read", "create", "update", "delete", "invoke"], "unset_fields": true}
    });

    let (proto1, lock1) =
        axion_codegen::generate_proto_from_json_with_lock(&graph.to_string(), None).unwrap();
    assert!(proto1.contains("enum DboOrderStatusEnum"));
    assert!(proto1.contains("service DboService"));
    assert!(proto1.contains("rpc CallFnCalcTax"));

    // Evolve schema: remove `legacy_note` and add `coupon_code` — lockfile must reserve tag 5!
    let mut graph2 = graph.clone();
    let cols = graph2["resources"][0]["columns"].as_array_mut().unwrap();
    cols.pop();
    cols.push(serde_json::json!({"name": "coupon_code", "sql_type": "text", "is_nullable": true}));
    let (proto2, _lock2) =
        axion_codegen::generate_proto_from_json_with_lock(&graph2.to_string(), Some(&lock1))
            .unwrap();
    assert!(proto2.contains("reserved 5;"));
    assert!(proto2.contains("reserved \"legacy_note\";"));
    assert!(proto2.contains("optional string coupon_code = 6;"));

    // Compile both generated `.proto` files + `axion/v1/engine.proto` with real `protoc`!
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("axion_protoc_{nonce}"));
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("v1.proto"), &proto1).unwrap();
    fs::write(dir.join("v2.proto"), &proto2).unwrap();

    let protoc = protoc_bin_vendored::protoc_bin_path().unwrap();
    let include = protoc_bin_vendored::include_path().unwrap();
    for file in ["v1.proto", "v2.proto"] {
        let output = Command::new(&protoc)
            .arg("-I")
            .arg(&dir)
            .arg("-I")
            .arg(&include)
            .arg(format!("--descriptor_set_out={}", dir.join("out.pb").display()))
            .arg(file)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "protoc failed on {file}:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let _ = fs::remove_dir_all(&dir);
}
