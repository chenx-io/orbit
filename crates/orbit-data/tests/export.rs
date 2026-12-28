//! Export orchestration tests: scope collection (collection/folder/single request), model transitive references, ApiSpec assembly, document generation.

use orbit_data::model::{ApiRequest, AuthConfig, BodyMode, HttpRequest};
use orbit_data::{DataModel, SchemaField, Snapshot};

fn sample_snapshot() -> Snapshot {
    let req1 = ApiRequest::Http(HttpRequest {
        id: "r1".into(),
        name: "Create user".into(),
        protocol: Some("http".into()),
        method: "POST".into(),
        url: "https://api.example.com/users".into(),
        headers: vec![
            orbit_data::KeyValue {
                id: "h1".into(),
                key: "Content-Type".into(),
                value: "application/json".into(),
                enabled: true,
                ..Default::default()
            },
            orbit_data::KeyValue {
                id: "h2".into(),
                key: "X-Disabled".into(),
                value: "no".into(),
                enabled: false,
                ..Default::default()
            },
        ],
        query_params: vec![],
        body: "{\"name\":\"a\"}".into(),
        body_mode: BodyMode::Json,
        content_type: "application/json".into(),
        form_params: vec![],
        binary_file: None,
        auth: AuthConfig {
            r#type: "none".into(),
            ..Default::default()
        },
        cookies: vec![],
        prereq_script: Some("pm.environment.set('t','1');".into()),
        postreq_script: Some("pm.test('ok',()=>{});".into()),
        model_id: Some("m1".into()),
        responses: Some(vec![orbit_data::ResponseDef {
            id: "resp1".into(),
            name: "OK".into(),
            status: 200,
            content_type: "application/json".into(),
            body: "{\"id\":1}".into(),
            description: None,
            schema: None,
        }]),
        ..Default::default()
    });
    let req2 = ApiRequest::Http(HttpRequest {
        id: "r2".into(),
        name: "WS not exported".into(),
        protocol: Some("http".into()),
        method: "GET".into(),
        url: "https://api.example.com/ws".into(),
        ..Default::default()
    });

    let data = orbit_data::PersistedData {
        collections: vec![orbit_data::Collection {
            id: "c1".into(),
            name: "Demo".into(),
            workspace_id: "ws-default".into(),
            kind: None,
            grpc: None,
            connection: None,
            items: vec![
                orbit_data::CollectionItem::Folder {
                    id: "f1".into(),
                    name: "Users".into(),
                    items: vec![
                        orbit_data::CollectionItem::Request {
                            id: "i1".into(),
                            request_id: "r1".into(),
                        },
                        orbit_data::CollectionItem::Request {
                            id: "i2".into(),
                            request_id: "r2".into(),
                        },
                    ],
                },
                orbit_data::CollectionItem::Request {
                    id: "i3".into(),
                    request_id: "r3".into(),
                },
            ],
        }],
        requests: {
            let mut m = std::collections::HashMap::new();
            m.insert("r1".into(), req1);
            m.insert("r2".into(), req2);
            // Non-HTTP protocol request (ws): should not enter export collection
            m.insert(
                "r3".into(),
                ApiRequest::Ws(orbit_data::WsRequest {
                    id: "r3".into(),
                    name: "WS connection".into(),
                    protocol: "websocket".into(),
                    url: "ws://localhost".into(),
                    headers: vec![],
                    messages: vec![],
                    close_after: None,
                    prereq_script: None,
                    postreq_script: None,
                    pre_resolve_actions: vec![],
                    pre_actions: vec![],
                    post_actions: vec![],
                }),
            );
            m
        },
        models: vec![
            DataModel {
                id: "m1".into(),
                name: "CreateUserRequest".into(),
                workspace_id: "ws-default".into(),
                description: Some("Create user".into()),
                fields: vec![
                    SchemaField {
                        id: "f1".into(),
                        name: "name".into(),
                        r#type: "string".into(),
                        required: Some(true),
                        description: Some("Username".into()),
                        example: Some("admin".into()),
                        ..Default::default()
                    },
                    SchemaField {
                        id: "f2".into(),
                        name: "tags".into(),
                        r#type: "array".into(),
                        ref_model_id: Some("m2".into()),
                        ..Default::default()
                    },
                ],
            },
            DataModel {
                id: "m2".into(),
                name: "Tag".into(),
                workspace_id: "ws-default".into(),
                description: None,
                fields: vec![],
            },
        ],
        ..Default::default()
    };
    Snapshot {
        schema_version: 1,
        saved_at: 0,
        source: "test".into(),
        sync: orbit_data::SyncInfo {
            remote_url: None,
            last_synced_at: None,
        },
        data,
    }
}

#[test]
fn collect_whole_collection() {
    let snap = sample_snapshot();
    let range = orbit_data::ExportRange {
        collection_id: "c1".into(),
        workspace_id: None,
        item_id: None,
    };
    let items = orbit_data::collect_export_requests(&snap.data, &range);

    // Only r1 (HTTP); r2 is also collected but... wait, r2 is http so it goes in. r3 is ws, so it does not.
    // Actual: r1 (inside folder Users), r2 (inside folder Users), r3 is ws, not exported -> 2 entries
    assert_eq!(
        items.len(),
        2,
        "should collect 2 HTTP requests (r3 is ws, not exported)"
    );
    assert_eq!(items[0].breadcrumb, vec!["Users"]);
    assert_eq!(items[1].breadcrumb, vec!["Users"]);
}

#[test]
fn collect_folder() {
    let snap = sample_snapshot();
    let range = orbit_data::ExportRange {
        collection_id: "c1".into(),
        workspace_id: None,
        item_id: Some("f1".into()),
    };
    let items = orbit_data::collect_export_requests(&snap.data, &range);
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].breadcrumb, vec!["Users"]);
}

#[test]
fn collect_single_request() {
    let snap = sample_snapshot();
    let range = orbit_data::ExportRange {
        collection_id: "c1".into(),
        workspace_id: None,
        item_id: Some("i1".into()),
    };
    let items = orbit_data::collect_export_requests(&snap.data, &range);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].request.name(), "Create user");
    assert_eq!(
        items[0].breadcrumb,
        vec!["Users"],
        "single-request export breadcrumb should be the ancestor folder"
    );
}

#[test]
fn referenced_models_with_transitive_ref() {
    let snap = sample_snapshot();
    let range = orbit_data::ExportRange {
        collection_id: "c1".into(),
        workspace_id: None,
        item_id: Some("i1".into()),
    };
    let items = orbit_data::collect_export_requests(&snap.data, &range);
    let models = orbit_data::collect_referenced_models(&items, &snap.data.models);
    let names: Vec<&str> = models.iter().map(|m| m.name.as_str()).collect();
    // m1 (modelId) + m2 (transitive reference via m1's field refModelId)
    assert_eq!(names, vec!["CreateUserRequest", "Tag"]);
}

#[test]
fn build_api_spec_maps_fields() {
    let snap = sample_snapshot();
    let range = orbit_data::ExportRange {
        collection_id: "c1".into(),
        workspace_id: None,
        item_id: Some("i1".into()),
    };
    let items = orbit_data::collect_export_requests(&snap.data, &range);
    let models = orbit_data::collect_referenced_models(&items, &snap.data.models);
    let spec = orbit_data::build_api_spec("Demo", &items, &models);

    assert_eq!(spec.endpoints.len(), 1);
    let ep = &spec.endpoints[0];
    assert_eq!(ep.model_ref.as_deref(), Some("CreateUserRequest"));
    assert!(ep
        .pre_script
        .as_deref()
        .unwrap()
        .contains("pm.environment.set"));
    assert!(ep.post_script.as_deref().unwrap().contains("pm.test"));
    assert_eq!(ep.responses.len(), 1);
    assert_eq!(ep.responses[0].status, 200);
    // Disabled headers are filtered out
    let headers = match &ep.request {
        orbit_config::RequestSpec::Http(h) => &h.headers,
        _ => unreachable!(),
    };
    assert_eq!(headers.len(), 1);
    assert!(headers.contains_key("Content-Type"));
    assert!(!headers.contains_key("X-Disabled"));

    // Model schema: array + refModelId -> items.$ref (bug fix)
    assert_eq!(spec.models.len(), 2);
    let m1 = spec
        .models
        .iter()
        .find(|m| m.name == "CreateUserRequest")
        .unwrap();
    let tags = m1.schema["properties"]["tags"].clone();
    assert_eq!(tags["type"], serde_json::json!("array"));
    assert_eq!(
        tags["items"]["$ref"],
        serde_json::json!("#/components/schemas/Tag")
    );
}

#[test]
fn export_document_openapi_contains_model_ref_and_scripts() {
    let snap = sample_snapshot();
    let range = orbit_data::ExportRange {
        collection_id: "c1".into(),
        workspace_id: None,
        item_id: Some("i1".into()),
    };
    let out = orbit_data::export_document(&snap, "openapi", "Demo", &range).unwrap();

    // requestBody-linked model: schema.$ref (not example, so roundtrip restores model_ref)
    assert!(
        out.contains("\"$ref\": \"#/components/schemas/CreateUserRequest\""),
        "requestBody model $ref missing: {out}"
    );
    assert!(
        out.contains("x-orbit-prerequest"),
        "pre-request script missing: {out}"
    );
    assert!(
        out.contains("x-orbit-postrequest"),
        "post-request script missing: {out}"
    );
    assert!(
        out.contains("\"tags\"") || out.contains("Users"),
        "folder grouping (tags) missing: {out}"
    );
    // Model field examples are preserved (field-level example inside the schema is valid output)
    assert!(
        out.contains("\"example\": \"admin\""),
        "model field example missing: {out}"
    );
    // Response example preserved
    assert!(out.contains("\"id\": 1"), "response example missing: {out}");
}

fn http_req(id: &str, name: &str, method: &str, url: &str) -> ApiRequest {
    ApiRequest::Http(HttpRequest {
        id: id.into(),
        name: name.into(),
        protocol: Some("http".into()),
        method: method.into(),
        url: url.into(),
        ..Default::default()
    })
}

#[test]
fn preview_flags_problematic_endpoints_per_format() {
    let mut requests = std::collections::HashMap::new();
    requests.insert(
        "r1".into(),
        http_req("r1", "normal", "GET", "https://api.example.com/a"),
    );
    requests.insert(
        "r2".into(),
        http_req("r2", "dup-1", "GET", "https://api.example.com/dup"),
    );
    requests.insert(
        "r3".into(),
        http_req("r3", "dup-2", "GET", "https://api.example.com/dup"),
    );
    requests.insert(
        "r4".into(),
        http_req("r4", "with-query", "GET", "https://api.example.com/q?x=1"),
    );
    requests.insert(
        "r5".into(),
        http_req(
            "r5",
            "custom-method",
            "PURGE",
            "https://api.example.com/custom",
        ),
    );
    requests.insert(
        "r6".into(),
        http_req("r6", "relative-url", "GET", "{{base_url}}/rel"),
    );
    requests.insert("r7".into(), http_req("r7", "empty-url", "GET", ""));
    requests.insert(
        "r9".into(),
        http_req("r9", "plain-relative", "GET", "api/login"),
    );
    requests.insert(
        "r8".into(),
        ApiRequest::Ws(orbit_data::WsRequest {
            id: "r8".into(),
            name: "ws skip".into(),
            protocol: "websocket".into(),
            url: "ws://localhost/ws".into(),
            headers: vec![],
            messages: vec![],
            close_after: None,
            prereq_script: None,
            postreq_script: None,
            pre_resolve_actions: vec![],
            pre_actions: vec![],
            post_actions: vec![],
        }),
    );
    let mut items = vec![];
    for (node, req) in [
        ("i1", "r1"),
        ("i2", "r2"),
        ("i3", "r3"),
        ("i4", "r4"),
        ("i5", "r5"),
        ("i6", "r6"),
        ("i7", "r7"),
        ("i8", "r8"),
        ("i9", "missing"),
        ("i10", "r9"),
    ] {
        items.push(orbit_data::CollectionItem::Request {
            id: node.into(),
            request_id: req.into(),
        });
    }
    let data = orbit_data::PersistedData {
        collections: vec![orbit_data::Collection {
            id: "c1".into(),
            name: "Demo".into(),
            workspace_id: "ws-default".into(),
            kind: None,
            grpc: None,
            connection: None,
            items,
        }],
        requests,
        ..Default::default()
    };
    let snap = Snapshot {
        schema_version: 1,
        saved_at: 0,
        source: "test".into(),
        sync: orbit_data::SyncInfo {
            remote_url: None,
            last_synced_at: None,
        },
        data,
    };
    let range = orbit_data::ExportRange {
        collection_id: "c1".into(),
        workspace_id: None,
        item_id: None,
    };

    // OpenAPI: detects duplicate path+method, query path, non-standard method, invalid path,
    // empty URL, non-HTTP protocol and dangling request references.
    let preview = orbit_data::preview_document(&snap, "openapi", "Demo", &range).unwrap();
    assert_eq!(preview.total, 10);
    assert_eq!(preview.exportable, 8);
    let by_name = |name: &str| {
        preview
            .endpoints
            .iter()
            .find(|ep| ep.name == name)
            .unwrap_or_else(|| panic!("missing endpoint {name}"))
    };
    let codes = |name: &str| -> Vec<String> {
        by_name(name)
            .issues
            .iter()
            .map(|i| i.code.clone())
            .collect()
    };
    assert!(codes("normal").is_empty());
    assert!(codes("dup-1").contains(&"duplicate_operation".to_string()));
    assert!(codes("dup-2").contains(&"duplicate_operation".to_string()));
    assert!(codes("with-query").contains(&"path_with_query".to_string()));
    assert!(codes("custom-method").contains(&"non_standard_method".to_string()));
    // `{{base_url}}/rel` is a valid variable-origin URL; only a path without any origin
    // and without a leading slash is flagged.
    assert!(codes("relative-url").is_empty());
    assert!(codes("plain-relative").contains(&"invalid_path".to_string()));
    assert!(codes("empty-url").contains(&"empty_url".to_string()));
    assert!(codes("ws skip").contains(&"unsupported_protocol".to_string()));
    assert!(!by_name("ws skip").included);
    let missing = preview
        .endpoints
        .iter()
        .find(|ep| !ep.included && ep.protocol == "unknown")
        .unwrap();
    assert_eq!(missing.issues[0].code, "missing_request");
    assert_eq!(preview.error_count, 4);
    assert_eq!(preview.warning_count, 4);

    // Postman keeps duplicate paths/query/custom methods/relative URLs; only skipped endpoints
    // (non-HTTP + missing request) are flagged.
    let postman = orbit_data::preview_document(&snap, "postman", "Demo", &range).unwrap();
    assert_eq!(postman.total, 10);
    assert_eq!(postman.exportable, 8);
    let p_ep = |name: &str| postman.endpoints.iter().find(|ep| ep.name == name).unwrap();
    assert!(p_ep("dup-1").issues.is_empty());
    assert!(p_ep("with-query").issues.is_empty());
    assert!(p_ep("custom-method").issues.is_empty());
    assert!(p_ep("relative-url").issues.is_empty());
    assert!(p_ep("plain-relative").issues.is_empty());
    assert_eq!(postman.error_count, 2);
    assert_eq!(postman.warning_count, 1); // empty URL only

    // Unsupported preview format is rejected.
    assert!(orbit_data::preview_document(&snap, "curl", "Demo", &range).is_err());
}

#[test]
fn export_variable_base_url_as_server_and_no_warning() {
    let data = orbit_data::PersistedData {
        global_variables_by_workspace: std::collections::HashMap::from([(
            "ws-default".to_string(),
            std::collections::HashMap::from([(
                "base_url".to_string(),
                "https://api.example.com".to_string(),
            )]),
        )]),
        collections: vec![orbit_data::Collection {
            id: "c1".into(),
            name: "Demo".into(),
            workspace_id: "ws-default".into(),
            kind: None,
            grpc: None,
            connection: None,
            items: vec![orbit_data::CollectionItem::Request {
                id: "i1".into(),
                request_id: "r1".into(),
            }],
        }],
        requests: std::collections::HashMap::from([(
            "r1".to_string(),
            http_req("r1", "Login", "POST", "{{base_url}}/api/login"),
        )]),
        ..Default::default()
    };
    let snap = Snapshot {
        schema_version: 1,
        saved_at: 0,
        source: "test".into(),
        sync: orbit_data::SyncInfo {
            remote_url: None,
            last_synced_at: None,
        },
        data,
    };
    let range = orbit_data::ExportRange {
        collection_id: "c1".into(),
        workspace_id: None,
        item_id: None,
    };

    // Preview: a variable-origin URL is NOT flagged.
    let preview = orbit_data::preview_document(&snap, "openapi", "Demo", &range).unwrap();
    assert!(
        preview.endpoints[0].issues.is_empty(),
        "{:?}",
        preview.endpoints[0].issues
    );

    // OpenAPI 3: variable becomes a server URL variable, path is /api/login.
    let out = orbit_data::export_document(&snap, "openapi", "Demo", &range).unwrap();
    let doc: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(doc["servers"][0]["url"], "{base_url}");
    assert_eq!(
        doc["servers"][0]["variables"]["base_url"]["default"],
        "https://api.example.com"
    );
    assert!(doc["paths"]["/api/login"].is_object(), "{out}");
    // Import roundtrip restores the original variable URL.
    let imported = orbit_config::exchange::import_endpoints("openapi", &out).unwrap();
    assert_eq!(imported.endpoints[0].url, "{{base_url}}/api/login");

    // Swagger 2: host keeps the variable and path is /api/login.
    let sw = orbit_data::export_document(&snap, "swagger", "Demo", &range).unwrap();
    let sw_doc: serde_json::Value = serde_json::from_str(&sw).unwrap();
    assert_eq!(sw_doc["host"], "{{base_url}}");
    assert!(sw_doc["paths"]["/api/login"].is_object(), "{sw}");
    let sw_imported = orbit_config::exchange::import_endpoints("openapi", &sw).unwrap();
    assert_eq!(sw_imported.endpoints[0].url, "{{base_url}}/api/login");
}
