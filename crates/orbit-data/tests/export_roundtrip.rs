//! Lossless export -> import roundtrip tests for full request definitions and global variables.

use std::collections::HashMap;

use orbit_config::{Check, CheckKind, RequestAction};
use orbit_data::model::{
    ApiRequest, AuthConfig, BodyMode, CookieItem, FileSpec, HttpRequest, KeyValue, MockCondition,
    MockExpectation, MockInterface, MockIpCondition, ResponseDef,
};
use orbit_data::{
    Collection, CollectionItem, DataModel, Environment, ExportRange, PersistedData, SchemaField,
    Snapshot, SyncInfo,
};

fn full_request() -> HttpRequest {
    let body =
        "{\n  \"z\": 1,\n  \"a\": [2, 3],\n  \"note\": \"保留原始空白与顺序\"\n}".to_string();
    HttpRequest {
        id: "req-full".into(),
        name: "Create order (full)".into(),
        protocol: Some("http".into()),
        method: "POST".into(),
        url: "https://api.example.com/v1/orders?existing=1".into(),
        headers: vec![
            KeyValue {
                id: "h1".into(),
                key: "Content-Type".into(),
                value: "application/json; charset=utf-8".into(),
                enabled: true,
                description: Some("json content type".into()),
                auto: Some(false),
                file: None,
                r#type: None,
            },
            KeyValue {
                id: "h2".into(),
                key: "X-Disabled".into(),
                value: "keep-me-disabled".into(),
                enabled: false,
                description: Some("disabled header".into()),
                auto: None,
                file: None,
                r#type: None,
            },
        ],
        query_params: vec![
            KeyValue {
                id: "q1".into(),
                key: "page".into(),
                value: "2".into(),
                enabled: true,
                ..Default::default()
            },
            KeyValue {
                id: "q2".into(),
                key: "disabledQuery".into(),
                value: "1".into(),
                enabled: false,
                ..Default::default()
            },
        ],
        path_params: vec![KeyValue {
            id: "p1".into(),
            key: "id".into(),
            value: "42".into(),
            enabled: true,
            ..Default::default()
        }],
        body: body.clone(),
        body_mode: BodyMode::Json,
        body_by_mode: Some(HashMap::from([
            ("json".to_string(), body),
            (
                "raw".to_string(),
                "raw-unformatted\n  keep spaces".to_string(),
            ),
            ("xml".to_string(), "<order><id>1</id></order>".to_string()),
        ])),
        content_type: "application/json; charset=utf-8".into(),
        request_format: Some("json".into()),
        response_format: Some("json".into()),
        form_params: vec![KeyValue {
            id: "fp1".into(),
            key: "field".into(),
            value: "value".into(),
            enabled: true,
            r#type: Some("text".into()),
            ..Default::default()
        }],
        binary_file: Some(FileSpec {
            name: "upload.bin".into(),
            r#type: "application/octet-stream".into(),
            path: Some("/tmp/upload.bin".into()),
            data: Some("AQID".into()),
        }),
        auth: AuthConfig {
            r#type: "bearer".into(),
            token: Some("{{global_token}}".into()),
            username: Some("user".into()),
            password: Some("pass".into()),
            key: Some("X-Api-Key".into()),
            value: Some("key-value".into()),
            add_to: Some("header".into()),
        },
        cookies: vec![CookieItem {
            id: "c1".into(),
            name: "session".into(),
            value: "abc123".into(),
            domain: "api.example.com".into(),
            path: "/".into(),
            enabled: true,
        }],
        prereq_script: Some(
            "pm.environment.set(\"request_id\", \"r-1\");\nconsole.log(\"pre\");".into(),
        ),
        postreq_script: Some(
            "pm.test(\"status is 201\", () => {\n  pm.response.to.have.status(201);\n});".into(),
        ),
        pre_resolve_actions: vec![],
        pre_actions: vec![
            RequestAction::Script {
                name: "pre-sign".into(),
                enabled: true,
                language: Some("js".into()),
                code: "pm.variables.set('pre_action', '1');".into(),
            },
            RequestAction::Interpolate,
            RequestAction::Ref {
                library_id: "lib-sign".into(),
                name: Some("sign ref".into()),
                enabled: true,
            },
        ],
        post_actions: vec![RequestAction::Script {
            name: "post-extract".into(),
            enabled: true,
            language: Some("js".into()),
            code: "pm.variables.set('order_id', '999');".into(),
        }],
        responses: Some(vec![ResponseDef {
            id: "resp1".into(),
            name: "Created".into(),
            status: 201,
            content_type: "application/json".into(),
            body: "{ \"id\": 1 }".into(),
            description: Some("created response".into()),
            schema: Some(serde_json::json!({
                "type": "object",
                "properties": { "id": { "type": "integer" } }
            })),
        }]),
        model_id: Some("m1".into()),
        assertions: vec![
            Check {
                kind: CheckKind::Status { value: 201 },
                meta: None,
            },
            Check {
                kind: CheckKind::BodyContains { value: "id".into() },
                meta: None,
            },
        ],
    }
}

fn full_snapshot() -> (Snapshot, HttpRequest, HashMap<String, String>) {
    let request = full_request();
    let mut globals = HashMap::new();
    globals.insert("global_token".into(), "secret-token".into());
    globals.insert("base_url".into(), "https://api.example.com".into());
    globals.insert("locale".into(), "zh-CN".into());

    let data = PersistedData {
        global_variables_by_workspace: HashMap::from([("ws-default".to_string(), globals.clone())]),
        environments: vec![
            Environment {
                id: "env-dev".into(),
                name: "Dev".into(),
                workspace_id: "ws-default".into(),
                variables: HashMap::from([
                    ("base_url".into(), "https://dev.example.com".into()),
                    ("token".into(), "dev-token".into()),
                ]),
                secrets: HashMap::from([("api_secret".into(), "s3cr3t".into())]),
            },
            Environment {
                id: "env-prod".into(),
                name: "Prod".into(),
                workspace_id: "ws-default".into(),
                variables: HashMap::from([("base_url".into(), "https://api.example.com".into())]),
                secrets: HashMap::new(),
            },
        ],
        collections: vec![Collection {
            id: "c1".into(),
            name: "Orders".into(),
            workspace_id: "ws-default".into(),
            kind: None,
            grpc: None,
            connection: None,
            items: vec![CollectionItem::Folder {
                id: "f1".into(),
                name: "Orders folder".into(),
                items: vec![CollectionItem::Request {
                    id: "i1".into(),
                    request_id: "req-full".into(),
                }],
            }],
        }],
        requests: HashMap::from([("req-full".to_string(), ApiRequest::Http(request.clone()))]),
        models: vec![DataModel {
            id: "m1".into(),
            name: "Order".into(),
            workspace_id: "ws-default".into(),
            description: Some("Order payload".into()),
            fields: vec![
                SchemaField {
                    id: "mf1".into(),
                    name: "id".into(),
                    r#type: "integer".into(),
                    required: Some(true),
                    description: Some("Order id".into()),
                    example: Some("1".into()),
                    ..Default::default()
                },
                SchemaField {
                    id: "mf2".into(),
                    name: "note".into(),
                    r#type: "string".into(),
                    description: Some("Note text".into()),
                    example: Some("保留原始空白与顺序".into()),
                    ..Default::default()
                },
            ],
        }],
        mock_rules: vec![MockInterface {
            request_id: Some("req-full".into()),
            workspace_id: "ws-default".into(),
            method: "POST".into(),
            path: "/v1/orders".into(),
            enabled: true,
            expectations: vec![MockExpectation {
                id: "exp-1".into(),
                name: "success".into(),
                enabled: true,
                conditions: vec![
                    MockCondition {
                        location: "query".into(),
                        name: "page".into(),
                        op: "equals".into(),
                        value: "2".into(),
                    },
                    MockCondition {
                        location: "body".into(),
                        name: "note".into(),
                        op: "contains".into(),
                        value: "保留".into(),
                    },
                ],
                ip_condition: MockIpCondition {
                    enabled: true,
                    ip: "127.0.0.1".into(),
                },
                status: 201,
                headers: HashMap::from([("X-Mock".to_string(), "orbit".to_string())]),
                body: "{\n  \"id\": 1\n}".into(),
                delay_ms: 250,
            }],
        }],
        ..Default::default()
    };
    let snapshot = Snapshot {
        schema_version: 2,
        saved_at: 0,
        source: "test".into(),
        sync: SyncInfo {
            remote_url: None,
            last_synced_at: None,
        },
        data,
    };
    (snapshot, request, globals)
}

fn expected_environments(snapshot: &Snapshot) -> Vec<orbit_config::exchange::EnvironmentSpec> {
    snapshot
        .data
        .environments
        .iter()
        .map(|e| orbit_config::exchange::EnvironmentSpec {
            name: e.name.clone(),
            variables: e.variables.clone(),
            secrets: e.secrets.clone(),
        })
        .collect()
}

#[test]
fn export_import_restores_complete_endpoint_and_global_variables() {
    let (snapshot, expected_request, expected_globals) = full_snapshot();
    let range = ExportRange {
        workspace_id: None,
        collection_id: "c1".into(),
        item_id: None,
    };
    let expected_json = serde_json::to_value(&expected_request).unwrap();
    let expected_mocks = serde_json::to_value(&snapshot.data.mock_rules[0]).unwrap();
    let expected_envs = expected_environments(&snapshot);

    for (export_format, import_format) in [
        ("openapi", "openapi"),
        ("swagger", "openapi"),
        ("postman", "postman"),
    ] {
        let format = export_format;
        let out = orbit_data::export_document(&snapshot, export_format, "Orders", &range)
            .unwrap_or_else(|e| panic!("{format} export failed: {e}"));

        // The exported document itself carries global variables and the lossless request extension.
        let doc: serde_json::Value = serde_json::from_str(&out)
            .unwrap_or_else(|e| panic!("{format} export is not valid JSON: {e}"));
        assert!(
            doc.get("x-orbit-export").is_some(),
            "{format} missing x-orbit-export"
        );
        assert!(
            out.contains("x-orbit-request"),
            "{format} missing x-orbit-request"
        );
        assert!(
            out.contains("x-orbit-mocks"),
            "{format} missing x-orbit-mocks"
        );
        // The standard document shape of each supported format stays intact.
        match export_format {
            "openapi" => {
                assert!(
                    doc["openapi"].as_str().is_some_and(|v| v.starts_with("3.")),
                    "openapi version marker missing"
                );
                assert!(doc["paths"].is_object(), "openapi paths missing");
            }
            "swagger" => {
                assert_eq!(doc["swagger"], "2.0", "swagger 2.0 version marker missing");
                assert!(doc["paths"].is_object(), "swagger paths missing");
            }
            "postman" => {
                assert!(doc["info"]["name"].is_string(), "postman info.name missing");
                assert!(doc["item"].is_array(), "postman item tree missing");
                assert!(
                    doc["variable"].is_array(),
                    "postman variables should be written as standard variable entries"
                );
            }
            _ => unreachable!(),
        }
        for (k, v) in &expected_globals {
            assert!(
                out.contains(k) && out.contains(v),
                "{format} missing global variable {k}={v}"
            );
        }

        let imported = orbit_config::exchange::import_endpoints(import_format, &out)
            .unwrap_or_else(|e| panic!("{format} import failed: {e}"));
        assert_eq!(
            imported.global_variables, expected_globals,
            "{format} global variables not restored"
        );
        assert_eq!(
            imported.environments, expected_envs,
            "{format} environments not restored"
        );
        assert!(
            imported.variables.is_empty(),
            "{format} global variables must not leak into collection variables"
        );
        assert_eq!(imported.endpoints.len(), 1, "{format} endpoint count");
        let ep = &imported.endpoints[0];
        assert_eq!(ep.name, expected_request.name, "{format} name");
        assert_eq!(ep.group, "Orders folder", "{format} group");
        assert_eq!(ep.model_ref, "Order", "{format} model reference lost");
        assert_eq!(ep.mocks.len(), 1, "{format} mock interface count");
        assert_eq!(
            ep.mocks[0], expected_mocks,
            "{format} mock interface changed during roundtrip"
        );

        // The complete definition must be byte-for-byte semantically identical after export + import.
        let def = ep
            .definition
            .clone()
            .unwrap_or_else(|| panic!("{format} definition missing"));
        let restored: HttpRequest = serde_json::from_value(def)
            .unwrap_or_else(|e| panic!("{format} definition deserialize failed: {e}"));
        assert_eq!(
            serde_json::to_value(&restored).unwrap(),
            expected_json,
            "{format} full request definition changed during roundtrip"
        );

        // Flat preview fields used by the import dialog also reflect the exact definition.
        assert_eq!(
            ep.headers.get("Content-Type").map(String::as_str),
            Some("application/json; charset=utf-8"),
            "{format} headers changed"
        );
        assert!(
            !ep.headers.contains_key("X-Disabled"),
            "{format} disabled header leaked"
        );
        assert_eq!(ep.body, expected_request.body, "{format} body changed");
        assert_eq!(
            ep.pre_script,
            expected_request.prereq_script.clone().unwrap(),
            "{format} pre script changed"
        );
        assert_eq!(
            ep.post_script,
            expected_request.postreq_script.clone().unwrap(),
            "{format} post script changed"
        );
        assert_eq!(
            ep.content_type, expected_request.content_type,
            "{format} content type changed"
        );

        // Referenced data models also survive the roundtrip in every format (incl. Postman).
        assert_eq!(imported.schemas.len(), 1, "{format} schema count");
        assert_eq!(imported.schemas[0].name, "Order", "{format} schema name");
        assert_eq!(
            imported.schemas[0].schema_json["properties"]["id"]["example"],
            serde_json::json!("1"),
            "{format} schema field example changed"
        );
    }
}

#[test]
fn workspace_export_includes_workspace_global_variables() {
    let (snapshot, _request, expected_globals) = full_snapshot();
    let expected_envs = expected_environments(&snapshot);
    let range = ExportRange {
        workspace_id: Some("ws-default".into()),
        collection_id: String::new(),
        item_id: None,
    };
    for (export_format, import_format) in [
        ("openapi", "openapi"),
        ("swagger", "openapi"),
        ("postman", "postman"),
    ] {
        let format = export_format;
        let out =
            orbit_data::export_document(&snapshot, export_format, "Workspace", &range).unwrap();
        let imported = orbit_config::exchange::import_endpoints(import_format, &out).unwrap();
        assert_eq!(
            imported.global_variables, expected_globals,
            "{format} workspace-level export global variables not restored"
        );
        assert_eq!(
            imported.environments, expected_envs,
            "{format} workspace-level export environments not restored"
        );
        assert_eq!(imported.endpoints.len(), 1, "{format}");
    }
}

#[test]
fn single_request_export_restores_complete_definition_and_global_variables() {
    let (snapshot, expected_request, expected_globals) = full_snapshot();
    let expected_envs = expected_environments(&snapshot);
    // Single request export: collection + tree item id ("i1" points at the request node).
    let range = ExportRange {
        workspace_id: None,
        collection_id: "c1".into(),
        item_id: Some("i1".into()),
    };
    let expected_json = serde_json::to_value(&expected_request).unwrap();
    let expected_mocks = serde_json::to_value(&snapshot.data.mock_rules[0]).unwrap();

    for (export_format, import_format) in [
        ("openapi", "openapi"),
        ("swagger", "openapi"),
        ("postman", "postman"),
    ] {
        let format = export_format;
        let out = orbit_data::export_document(&snapshot, export_format, "Create order", &range)
            .unwrap_or_else(|e| panic!("{format} single request export failed: {e}"));
        let imported = orbit_config::exchange::import_endpoints(import_format, &out)
            .unwrap_or_else(|e| panic!("{format} single request import failed: {e}"));
        assert_eq!(
            imported.global_variables, expected_globals,
            "{format} single request export missing global variables"
        );
        assert_eq!(
            imported.environments, expected_envs,
            "{format} single request export missing environments"
        );
        assert_eq!(imported.endpoints.len(), 1, "{format} endpoint count");
        let ep = &imported.endpoints[0];
        assert_eq!(ep.group, "Orders folder", "{format} group");
        assert_eq!(ep.model_ref, "Order", "{format} model reference lost");
        assert_eq!(ep.mocks.len(), 1, "{format} mock interface count");
        assert_eq!(
            ep.mocks[0], expected_mocks,
            "{format} mock interface changed during roundtrip"
        );
        let def = ep
            .definition
            .clone()
            .unwrap_or_else(|| panic!("{format} definition missing"));
        let restored: HttpRequest = serde_json::from_value(def).unwrap();
        assert_eq!(
            serde_json::to_value(&restored).unwrap(),
            expected_json,
            "{format} single request definition changed during roundtrip"
        );
    }
}

#[test]
fn exchange_roundtrip_keeps_collection_and_global_variables_separate() {
    use orbit_config::exchange::{ApiSpec, EndpointSpec};
    use orbit_config::{HttpRequestConfig, RequestSpec};

    let mut spec = ApiSpec::new("Vars API");
    spec.variables.insert("collection_var".into(), "c".into());
    spec.variables
        .insert("shared".into(), "from-collection".into());
    spec.global_variables
        .insert("global_var".into(), "g".into());
    spec.global_variables
        .insert("shared".into(), "from-global".into());
    spec.endpoints.push(EndpointSpec::new(
        "Ping",
        RequestSpec::Http(Box::new(HttpRequestConfig {
            method: "GET".into(),
            url: "https://api.example.com/ping".into(),
            headers: HashMap::new(),
            body: None,
            timeout: "30s".into(),
            payload_format: None,
            grpc_service: None,
            grpc_use_reflection: false,
            response_format: None,
        })),
    ));

    for (export_format, import_format) in [
        ("openapi", "openapi"),
        ("swagger", "openapi"),
        ("postman", "postman"),
    ] {
        let format = export_format;
        let out = orbit_config::exchange::export(export_format, &spec)
            .unwrap_or_else(|e| panic!("{format} export failed: {e}"));
        let doc: serde_json::Value = serde_json::from_str(&out).unwrap();
        if export_format == "postman" {
            // Standard Postman variable list exposes both, while the extension preserves the split.
            let keys: Vec<&str> = doc["variable"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|v| v["key"].as_str())
                .collect();
            for key in ["collection_var", "global_var", "shared"] {
                assert!(
                    keys.contains(&key),
                    "{format} standard variable missing {key}"
                );
            }
        }
        let imported = orbit_config::exchange::import_endpoints(import_format, &out).unwrap();
        assert_eq!(
            imported.variables, spec.variables,
            "{format} collection variables not restored"
        );
        assert_eq!(
            imported.global_variables, spec.global_variables,
            "{format} global variables not restored"
        );
        assert_eq!(
            imported.environments, spec.environments,
            "{format} environments not restored"
        );
    }
}
