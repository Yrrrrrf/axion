//! OpenAPI 3.1 specification builder (`/openapi.json`).
use crate::api::generated::{
    Action, GeneratedOptions, OpenApiSecurityScheme, Route, key_path_name, scalar_key,
};
use axion_db::contract::{LogicalType, Resource, Routine, SchemaGraph};
use serde_json::{Map, Value, json};

fn typed(ty: &LogicalType, output: bool) -> Value {
    let mut schema = match ty.kind.as_str() {
        "integer" | "number" | "boolean" => json!({"type":ty.kind}),
        "decimal" if output => json!({"type":"string"}),
        "decimal" => json!({"anyOf":[{"type":"number"},{"type":"string"}]}),
        "string" | "enum" => {
            let mut s = json!({"type":"string"});
            if ty.kind == "enum" {
                s["enum"] = json!(ty.values);
            }
            if let Some(n) = ty.max_length {
                s["maxLength"] = json!(n);
            }
            if let Some(n) = ty.min_length {
                s["minLength"] = json!(n);
            }
            s
        }
        "uuid" | "date" | "time" | "duration" => json!({"type":"string","format":ty.kind}),
        "datetime" => json!({"type":"string","format":"date-time"}),
        "binary" => json!({"type":"string","format":"base64url"}),
        "array" | "set" => {
            let mut s = json!({"type":"array","items":ty.element.as_deref().map(|t|typed(t,output)).unwrap_or_else(||json!({}))});
            if ty.kind == "set" {
                s["uniqueItems"] = json!(true);
            }
            if let Some(n) = ty.max_length {
                s["maxItems"] = json!(n);
            }
            if let Some(n) = ty.min_length {
                s["minItems"] = json!(n);
            }
            s
        }
        "tuple" => {
            json!({"type":"array","prefixItems":ty.items.iter().map(|t|typed(t,output)).collect::<Vec<_>>(),
            "minItems":ty.items.len(),"maxItems":ty.items.len()})
        }
        "object" => {
            let properties: Map<_, _> = ty
                .fields
                .iter()
                .map(|(n, t)| (n.clone(), typed(t, output)))
                .collect();
            let required: Vec<_> = ty
                .fields
                .iter()
                .filter(|(n, _)| !ty.optional_fields.contains(n))
                .map(|(n, _)| n)
                .collect();
            let extra = ty
                .additional_type
                .as_deref()
                .map(|t| typed(t, output))
                .unwrap_or_else(|| json!(ty.open.unwrap_or(ty.fields.is_empty())));
            json!({"type":"object","properties":properties,"required":required,"additionalProperties":extra})
        }
        "union" => json!({"anyOf":ty.variants.iter().map(|t|typed(t,output)).collect::<Vec<_>>()}),
        "record" => component("RecordRef"),
        "null" => json!({"type":"null"}),
        _ => json!({}),
    };
    if ty.nullable && schema.as_object().is_some_and(|o| !o.is_empty()) && ty.kind != "null" {
        schema = json!({"anyOf":[schema,{"type":"null"}]});
    }
    schema
}
fn record(resource: &Resource, purpose: &str) -> Value {
    let mut properties = Map::new();
    let mut required = Vec::new();
    for c in &resource.columns {
        let b = c.field_behavior();
        let identity = resource
            .identity_spec
            .components
            .iter()
            .any(|k| k.name == c.name);
        if purpose == "create" && !b.create_allowed
            || purpose == "update" && (!b.update_allowed || identity)
        {
            continue;
        }
        if purpose == "read" && b.required_on_read
            || purpose == "create"
                && b.required_on_create
                    .unwrap_or(!c.generated && c.default_value.is_none() && !c.is_nullable)
        {
            required.push(&c.name);
        }
        let mut schema = typed(&axion_db::validation::column_type(c), purpose == "read");
        if let Some(comment) = &c.comment {
            schema["description"] = json!(comment);
        }
        properties.insert(c.name.clone(), schema);
    }
    json!({"type":"object","title":format!("{}_{}_{}",resource.schema,resource.name,purpose),"properties":properties,
        "additionalProperties":false,"required":required})
}
fn procedure(routine: &Routine) -> Value {
    let mut properties = Map::new();
    let mut required = Vec::new();
    for p in &routine.parameters {
        if matches!(p.mode.as_str(), "IN" | "INOUT" | "VARIADIC") {
            properties.insert(p.name.clone(), typed(&p.logical_type, false));
            if !p.has_default {
                required.push(&p.name);
            }
        }
    }
    json!({"type":"object","properties":properties,"additionalProperties":false,"required":required})
}
fn component(name: &str) -> Value {
    json!({"$ref":format!("#/components/schemas/{name}")})
}
fn body(schema: Value, required: bool) -> Value {
    json!({"required":required,"content":{"application/json":{"schema":schema}}})
}
fn response(schema: Option<Value>, description: &str) -> Value {
    let mut r = json!({"description":description});
    if let Some(s) = schema {
        r["content"] = json!({"application/json":{"schema":s}});
    }
    r
}
fn identity_params(resource: &Resource) -> Vec<Value> {
    let single = resource.identity_spec.components.len() == 1;
    resource.identity_spec.components.iter().map(|k|json!({
        "name":if single{key_path_name(resource)}else{&k.name},"in":if single{"path"}else{"query"},
        "required":true,"schema":typed(&k.r#type,false)
    })).collect()
}
fn list_params(resource: &Resource, graph: &SchemaGraph, options: &GeneratedOptions) -> Vec<Value> {
    let mut params = Vec::new();
    if !graph.capabilities.filter_operators.is_empty() {
        for c in &resource.columns {
            params.push(json!({"name":c.name,"in":"query","required":false,"description":"Equality filter; also accepts field[operator].",
                "schema":typed(&axion_db::validation::column_type(c),false)}));
        }
    }
    params.push(json!({"name":"limit","in":"query","schema":{"type":"integer","default":options.default_limit,"minimum":1,"maximum":options.max_limit}}));
    params.push(
        json!({"name":"offset","in":"query","schema":{"type":"integer","default":0,"minimum":0}}),
    );
    if !graph.capabilities.keyset_types.is_empty()
        && !resource.identity_spec.components.is_empty()
        && resource.column("cursor").is_none()
    {
        params.push(
            json!({"name":"cursor","in":"query","schema":{"type":"string"},"description":"Keyset pagination: empty for the first page, then the previous x-next-cursor header. Excludes offset."}),
        );
    }
    if graph.capabilities.sorting {
        params.push(json!({"name":"order_by","in":"query","schema":{"type":"string","enum":resource.columns.iter().map(|c|&c.name).collect::<Vec<_>>()}}));
        params.push(json!({"name":"order_dir","in":"query","schema":{"type":"string","default":"asc","enum":["asc","desc"]}}));
    }
    params
}
pub(crate) fn document(routes: &[Route], graph: &SchemaGraph, options: &GeneratedOptions) -> Value {
    let mut info = json!({"title":options.title,"version":options.version});
    if let Some(d) = &options.description {
        info["description"] = json!(d);
    }
    if let Some(c) = &options.contact {
        let mut contact = Map::new();
        if let Some(name) = &c.name {
            contact.insert("name".into(), json!(name));
        }
        if let Some(email) = &c.email {
            contact.insert("email".into(), json!(email));
        }
        if let Some(url) = &c.url {
            contact.insert("url".into(), json!(url));
        }
        if !contact.is_empty() {
            info["contact"] = Value::Object(contact);
        }
    }
    if let Some(l) = &options.license {
        let mut license = Map::new();
        license.insert("name".into(), json!(l.name));
        if let Some(url) = &l.url {
            license.insert("url".into(), json!(url));
        }
        info["license"] = Value::Object(license);
    }
    let mut schemas = json!({
        "ResourceId":{"type":"object","required":["source","namespace","name","kind"],"additionalProperties":false,
            "properties":{"source":{"type":"string"},"namespace":{"type":"string"},"name":{"type":"string"},"kind":{"type":"string"}}},
        "IdentityValue":{"type":"object","required":["type","value"],"additionalProperties":false,
            "properties":{"type":{"enum":["null","boolean","integer","number","decimal","string","uuid","record","datetime","date","time","duration","binary","tuple","array","object"]},"value":{}}},
        "RecordRef":{"type":"object","required":["resource","identity"],"additionalProperties":false,
            "properties":{"resource":component("ResourceId"),"identity":{"type":"array","minItems":1,"items":{"type":"object","required":["name","value"],"additionalProperties":false,
                "properties":{"name":{"type":"string"},"value":component("IdentityValue")}}}}},
        "Mutation":{"type":"object","required":["ref"],"additionalProperties":false,
            "properties":{"ref":component("RecordRef"),"values":{"type":"object"},"unset":{"type":"array","items":{"type":"string"}}}},
        "Filter":{"type":"object","required":["field","operator","value"],"properties":{"field":{"type":"string"},"operator":{"type":"string"},"value":{}}},
        "Sort":{"type":"object","required":["field"],"properties":{"field":{"type":"string"},"descending":{"type":"boolean","default":false}}},
        "FieldPath":{"anyOf":[{"type":"string"},{"type":"array","minItems":1,"items":{"type":"string"}}]},
        "Expand":{"type":"object","required":["alias","relationship"],"properties":{"alias":{"type":"string"},"relationship":{"type":"string"},
            "direction":{"enum":["out","in"],"default":"out"},"query":component("QuerySpec"),"edge_filters":{"type":"array","items":component("Filter")},
            "with_edge":{"type":"boolean","default":false}}},
        "ResultSpec":{"type":"object","properties":{"cardinality":{"enum":["many","one","scalar"],"default":"many"},"field":component("FieldPath")}},
        "QuerySpec":{"type":"object","properties":{"filters":{"type":"array","items":component("Filter")},"sort":{"type":"array","items":component("Sort")},
            "limit":{"type":"integer","default":100,"minimum":1},"offset":{"type":"integer","default":0,"minimum":0},
            "projection":{"type":"array","items":component("FieldPath")},"expand":{"type":"array","items":component("Expand")},"result":component("ResultSpec")}},
        "HTTPError":{"type":"object","required":["detail"],"properties":{"detail":{}}}
    });
    for (index, r) in graph.resources.iter().enumerate() {
        for purpose in ["read", "create", "update"] {
            schemas[format!("Resource{index}_{purpose}")] = record(r, purpose);
        }
    }
    for (index, r) in graph.routines.iter().enumerate() {
        if r.supported {
            schemas[format!("Routine{index}_args")] = procedure(r);
        }
    }
    let mut paths = json!({});
    for (n, route) in routes.iter().enumerate() {
        let method = route.method.as_str().to_ascii_lowercase();
        let mut op = json!({"operationId":format!("axion_{n}_{method}")});
        let mut params = Vec::new();
        let mut status = "200";
        let mut response_schema = Some(json!({}));
        let mut validate = false;
        let mut tag = if matches!(
            route.action,
            Action::Refresh
                | Action::Cache
                | Action::Health
                | Action::Live
                | Action::Ready
                | Action::Ping
        ) {
            "Health"
        } else {
            "Metadata"
        }
        .to_owned();
        match &route.action {
            Action::Docs
            | Action::Redoc
            | Action::Scalar
            | Action::OpenApi
            | Action::OAuthRedirect => continue,
            Action::Metadata(_) => {
                params.push(
                    json!({"name":"schema","in":"path","required":true,"schema":{"type":"string"}}),
                );
                validate = true;
            }
            Action::Routine(i) => {
                let r = &graph.routines[*i];
                tag = r.schema.to_uppercase();
                response_schema = Some(typed(&r.result_type, true));
                op["requestBody"] = body(
                    json!({"anyOf":[component(&format!("Routine{i}_args")),{"type":"null"}]}),
                    false,
                );
                validate = true;
            }
            Action::Overloaded(_) => {
                status = "409";
                response_schema = Some(component("HTTPError"));
            }
            Action::Collection(id)
            | Action::ItemRead(id)
            | Action::Create(id)
            | Action::Update(id)
            | Action::Delete(id)
            | Action::Query(id)
            | Action::Lookup(id)
            | Action::MutateRef(id)
            | Action::DeleteRef(id) => {
                tag = id.namespace.to_uppercase();
                let Some((i, r)) = graph
                    .resources
                    .iter()
                    .enumerate()
                    .find(|(_, r)| r.resource_id(&graph.source) == *id)
                else {
                    continue;
                };
                let record = component(&format!("Resource{i}_read"));
                response_schema = Some(record.clone());
                validate = true;
                match &route.action {
                    Action::Collection(_) => {
                        let array = json!({"type":"array","items":record});
                        response_schema =
                            Some(if scalar_key(r) && r.identity_spec.components.len() > 1 {
                                json!({"anyOf":[record,array]})
                            } else {
                                array
                            });
                        params = list_params(r, graph, options);
                    }
                    Action::ItemRead(_) => {
                        params = identity_params(r);
                    }
                    Action::Create(_) => {
                        status = "201";
                        op["requestBody"] = body(component(&format!("Resource{i}_create")), true);
                    }
                    Action::Update(_) => {
                        params = identity_params(r);
                        op["requestBody"] = body(component(&format!("Resource{i}_update")), true);
                    }
                    Action::Delete(_) => {
                        status = "204";
                        response_schema = None;
                        params = identity_params(r);
                    }
                    Action::Query(_) => {
                        response_schema = Some(json!({}));
                        op["requestBody"] = body(component("QuerySpec"), true);
                    }
                    Action::Lookup(_) => {
                        op["requestBody"] = body(component("RecordRef"), true);
                    }
                    Action::MutateRef(_) => {
                        op["requestBody"] = body(component("Mutation"), true);
                    }
                    Action::DeleteRef(_) => {
                        status = "204";
                        response_schema = None;
                        op["requestBody"] = body(component("RecordRef"), true);
                    }
                    _ => (),
                }
            }
            _ => (),
        }
        op["summary"] = json!(format!("{} {}", route.method, route.path));
        op["tags"] = json!([tag]);
        if !params.is_empty() {
            op["parameters"] = json!(params);
        }
        let mut responses = json!({status:response(response_schema,if status=="204"{"No Content"}else{"Successful Response"})});
        if validate {
            responses["422"] = response(Some(component("HTTPError")), "Validation Error");
        }
        op["responses"] = responses;
        paths[&route.path][method] = op;
    }
    let mut components = json!({"schemas": schemas});
    let mut doc = json!({
        "openapi": "3.1.0",
        "info": info,
        "paths": paths,
    });
    if !options.security_schemes.is_empty() {
        let mut scheme_map = Map::new();
        let mut security = Vec::with_capacity(options.security_schemes.len());
        for scheme in &options.security_schemes {
            match scheme {
                OpenApiSecurityScheme::Bearer {
                    name,
                    bearer_format,
                } => {
                    let mut entry = json!({"type": "http", "scheme": "bearer"});
                    if let Some(fmt) = bearer_format {
                        entry["bearerFormat"] = json!(fmt);
                    }
                    scheme_map.insert(name.clone(), entry);
                    security.push(json!({ name: [] }));
                }
                OpenApiSecurityScheme::ApiKeyHeader { name, header } => {
                    scheme_map.insert(
                        name.clone(),
                        json!({"type": "apiKey", "in": "header", "name": header}),
                    );
                    security.push(json!({ name: [] }));
                }
            }
        }
        components["securitySchemes"] = Value::Object(scheme_map);
        doc["security"] = Value::Array(security);
    }
    doc["components"] = components;
    doc
}
