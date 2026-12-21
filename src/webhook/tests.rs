use super::{
    handlers::{select_zone, WebhookHandler},
    routes::*,
    types::Endpoint,
};
use crate::{config::test_config, njalla::Client};
use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
    Router,
};
use serde_json::{json, Value};
use std::{
    net::Ipv4Addr,
    sync::{Arc, Mutex},
    time::Duration,
};
use tower::ServiceExt;
use wiremock::{matchers::method, Mock, MockServer, Request as RpcRequest, ResponseTemplate};

fn address(last: u8) -> String {
    Ipv4Addr::new(192, 0, 2, last).to_string()
}

fn endpoint(name: &str, kind: &str, targets: &[String]) -> Value {
    json!({"dnsName": name, "recordType": kind, "targets": targets})
}

fn record(id: &str, name: &str, kind: &str, content: &str) -> Value {
    json!({ "id": id, "name": name, "type": kind, "content": content, "ttl": 300 })
}

fn reply(request: &Value, result: Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "jsonrpc": "2.0", "id": request["id"], "result": result
    }))
}

async fn mock(
    server: &MockServer,
    responder: impl Fn(Value) -> ResponseTemplate + Send + Sync + 'static,
) {
    Mock::given(method("POST"))
        .respond_with(move |request: &RpcRequest| {
            assert_eq!(request.headers["authorization"], "Njalla fixture-secret");
            responder(request.body_json().unwrap())
        })
        .mount(server)
        .await;
}

async fn request(
    app: Router,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> axum::response::Response {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header("accept", WEBHOOK_MEDIA_TYPE);
    let body = body.map_or_else(Body::empty, |body| {
        builder
            .headers_mut()
            .unwrap()
            .insert("content-type", WEBHOOK_MEDIA_TYPE.parse().unwrap());
        Body::from(body.to_string())
    });
    app.oneshot(builder.body(body).unwrap()).await.unwrap()
}

async fn json_body(response: axum::response::Response) -> Value {
    serde_json::from_slice(
        &to_bytes(response.into_body(), 9 * 1024 * 1024)
            .await
            .unwrap(),
    )
    .unwrap()
}

fn app(server: &MockServer, domains: Option<Vec<&str>>) -> Router {
    let config = test_config(&server.uri(), domains);
    create_routes(Client::from_config(&config).unwrap(), config)
}

#[derive(Default)]
struct Zone {
    records: Vec<Value>,
    methods: Vec<String>,
    fail_add: Option<AddFailure>,
    fail_lookup: bool,
    fail_remove: bool,
}

enum AddFailure {
    Reject,
    CommitThenFail,
    CommitThenFailWithUnavailableLookup,
}

impl Zone {
    fn respond(&mut self, request: Value) -> ResponseTemplate {
        let method = request["method"].as_str().unwrap();
        let params = &request["params"];
        self.methods.push(method.into());
        match method {
            "list-domains" => reply(
                &request,
                json!({"domains": [{"name": "EXAMPLE.TEST.", "status": "active"}]}),
            ),
            "list-records" if self.fail_lookup => ResponseTemplate::new(503),
            "list-records" => {
                assert_eq!(params["domain"], "example.test");
                reply(&request, json!({"records": self.records}))
            }
            "add-record" => {
                let failure = self.fail_add.take();
                if matches!(failure, Some(AddFailure::Reject)) {
                    return ResponseTemplate::new(400).set_body_string("fixture-secret");
                }
                let mut new = params.clone();
                new["id"] = json!(format!("added-{}", self.methods.len()));
                self.records.push(new.clone());
                if failure.is_some() {
                    self.fail_lookup = matches!(
                        failure,
                        Some(AddFailure::CommitThenFailWithUnavailableLookup)
                    );
                    return ResponseTemplate::new(503).set_body_string("fixture-secret");
                }
                reply(&request, new)
            }
            "edit-record" => {
                let old = self
                    .records
                    .iter_mut()
                    .find(|record| record["id"] == params["id"])
                    .unwrap();
                *old = params.clone();
                reply(&request, old.clone())
            }
            "remove-record" => {
                self.records.retain(|record| record["id"] != params["id"]);
                if std::mem::take(&mut self.fail_remove) {
                    return ResponseTemplate::new(503);
                }
                if self
                    .methods
                    .iter()
                    .rev()
                    .nth(1)
                    .is_some_and(|last| last == "remove-record")
                {
                    return ResponseTemplate::new(200).set_body_json(json!({
                        "jsonrpc": "2.0", "id": request["id"], "error": {"code": 404, "message": "fixture-secret"}
                    }));
                }
                reply(&request, json!({"status": "removed"}))
            }
            _ => panic!("unexpected RPC method"),
        }
    }
}

async fn stateful(server: &MockServer, zone: Zone) -> Arc<Mutex<Zone>> {
    let zone = Arc::new(Mutex::new(zone));
    let state = zone.clone();
    mock(server, move |request| {
        state.lock().unwrap().respond(request)
    })
    .await;
    zone
}

#[test]
fn zone_selection_preserves_exact_and_affixed_apex_matches() {
    let zones = [
        "example.test",
        "a-example.test",
        "sub.example.test",
        "foo.co.test",
    ]
    .map(String::from);
    for (name, kind, expected) in [
        ("a-example.test", "A", Some("a-example.test")),
        (
            "_registry.a-sub.example.test",
            "TXT",
            Some("sub.example.test"),
        ),
        ("_registry.a-sub.example.test", "A", Some("example.test")),
        ("cname-foo.example.test", "A", Some("example.test")),
        ("_registry.example.test", "TXT", Some("example.test")),
        ("app.foo.co.test", "A", Some("foo.co.test")),
        ("_registry.api-example.test", "TXT", None),
        ("badexample.test", "A", None),
        ("_registry.aaaa-example.test", "AAAA", None),
    ] {
        assert_eq!(select_zone(name, kind, &zones), expected);
    }
}

#[tokio::test]
async fn negotiation_and_webhook_response_types_match_external_dns() {
    let server = MockServer::start().await;
    let app = app(&server, Some(vec!["EXAMPLE.TEST."]));
    let response = request(app.clone(), "GET", "/", None).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], WEBHOOK_MEDIA_TYPE);
    assert_eq!(
        json_body(response).await,
        json!({"include": ["example.test"]})
    );

    for (accept, status) in [
        (
            "application/external.dns.webhook+json;version=2",
            StatusCode::NOT_ACCEPTABLE,
        ),
        (
            "application/external.dns.webhook+json;version=1;q=0, */*",
            StatusCode::NOT_ACCEPTABLE,
        ),
        (
            "application/external.dns.webhook+json; VERSION=\"1\"",
            StatusCode::OK,
        ),
        (
            "application/external.dns.webhook+json;version=1;profile=\"custom\"",
            StatusCode::NOT_ACCEPTABLE,
        ),
        (
            "application/external.dns.webhook+json;version=1;profile=\"custom\", */*;q=0.5",
            StatusCode::OK,
        ),
        (
            "application/external.dns.webhook+json;version=1;profile=\"custom\";q=0, */*;q=0.5",
            StatusCode::OK,
        ),
        (
            "application/external.dns.webhook+json;version=1;profile=\"custom, */*, other\"",
            StatusCode::NOT_ACCEPTABLE,
        ),
        ("text/plain, application/*;q=0.5", StatusCode::OK),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::get("/")
                    .header("accept", accept)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), status);
    }

    let endpoints = json!([endpoint("www.example.test", "A", &[address(1)])]);
    let response = request(
        app.clone(),
        "POST",
        "/adjustendpoints",
        Some(endpoints.clone()),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], WEBHOOK_MEDIA_TYPE);
    assert_eq!(json_body(response).await, endpoints);
    let response = request(app.clone(), "POST", "/adjustendpoints", Some(Value::Null)).await;
    assert_eq!(json_body(response).await, json!([]));
    let response = request(app, "POST", "/records", Some(json!({"Create": null}))).await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert!(to_bytes(response.into_body(), 1).await.unwrap().is_empty());
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn records_and_adjust_negotiate_plain_json() {
    let server = MockServer::start().await;
    stateful(&server, Zone::default()).await;
    let app = app(&server, Some(vec!["example.test"]));
    for (accept, expected_type) in [
        ("application/json", "application/json"),
        (
            "application/json;q=0.8, application/external.dns.webhook+json;version=1;q=0.5",
            "application/json",
        ),
        ("application/json;q=0, */*", WEBHOOK_MEDIA_TYPE),
        (
            "application/json;profile=custom, */*;q=0.5",
            WEBHOOK_MEDIA_TYPE,
        ),
        ("application/json;q=1;profile=custom", "application/json"),
    ] {
        for (method, path) in [("GET", "/records"), ("POST", "/adjustendpoints")] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(path)
                        .header("accept", accept)
                        .header("content-type", "application/json")
                        .body(Body::from("[]"))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()["content-type"], expected_type);
            assert_eq!(json_body(response).await, json!([]));
        }
    }
    let response = app
        .oneshot(
            Request::get("/")
                .header("accept", "application/json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_ACCEPTABLE);
}

#[tokio::test]
async fn accept_ranges_without_matching_media_parameters_are_rejected() {
    let server = MockServer::start().await;
    let app = app(&server, Some(vec!["example.test"]));
    for range in ["application/json", "application/*", "*/*"] {
        let response = app
            .clone()
            .oneshot(
                Request::get("/records")
                    .header("accept", format!("{range};profile=custom"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_ACCEPTABLE);
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn http_rejections_are_bounded_and_hide_payload_details() {
    let server = MockServer::start().await;
    let app = app(&server, Some(vec!["example.test"]));
    for (path, media, body, status) in [
        (
            "/records",
            "application/json",
            r#"{"fixture-secret":[]}"#.into(),
            422,
        ),
        (
            "/records",
            WEBHOOK_MEDIA_TYPE,
            r#"{"changes":{"delete":"fixture-secret"}}"#.into(),
            422,
        ),
        (
            "/records",
            "application/external.dns.webhook+json;version=2",
            "{}".into(),
            415,
        ),
        ("/adjustendpoints", "text/plain", "[]".into(), 415),
        ("/adjustendpoints", WEBHOOK_MEDIA_TYPE, "[".into(), 400),
        (
            "/records",
            WEBHOOK_MEDIA_TYPE,
            " ".repeat(1024 * 1024 + 1),
            413,
        ),
        (
            "/adjustendpoints",
            WEBHOOK_MEDIA_TYPE,
            " ".repeat(1024 * 1024 + 1),
            413,
        ),
    ] {
        let request = Request::post(path)
            .header("content-type", media)
            .body(Body::from(body))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status().as_u16(), status);
        assert!(!json_body(response)
            .await
            .to_string()
            .contains("fixture-secret"));
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn records_group_addresses_and_keep_txt_values_visible_to_the_registry() {
    let server = MockServer::start().await;
    stateful(&server, Zone { records: vec![
        record("1", "@", "A", &address(1)),
        record("2", "EXAMPLE.TEST.", "a", &address(2)),
        record("3", "", "A", &address(1)),
        record("4", "_registry.a-example.test", "TXT", "heritage=external-dns"),
        record("5", "_registry.A-EXAMPLE.TEST.", "TXT", "literal\\text"),
        record("6", "badexample.test", "CNAME", "TARGET.EXAMPLE.TEST."),
        record("7", "@", "NS", "ns.example.test"),
        json!({"id": "8", "name": "mail", "type": "MX", "content": "mx.example.test.", "prio": 10}),
        json!({"id": "9", "name": "_service._tcp", "type": "SRV", "content": "srv.example.test.", "prio": 10, "weight": 20, "port": 443}),
    ], ..Zone::default() }).await;
    for (path, filter) in [
        ("/records", None),
        ("/records", Some(vec!["example.test"])),
        ("/records?zone=EXAMPLE.TEST.", Some(vec!["example.test"])),
    ] {
        let response = request(app(&server, filter), "GET", path, None).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-type"], WEBHOOK_MEDIA_TYPE);
        let records: Vec<Endpoint> = serde_json::from_value(json_body(response).await).unwrap();
        assert_eq!(records.len(), 6);
        let a = records
            .iter()
            .find(|record| record.record_type == "A")
            .unwrap();
        assert_eq!(a.dns_name, "example.test");
        assert_eq!(a.targets, [address(1), address(2)]);
        let cn = records
            .iter()
            .find(|record| record.record_type == "CNAME")
            .unwrap();
        assert_eq!(cn.dns_name, "badexample.test.example.test");
        assert_eq!(cn.targets, ["target.example.test"]);
        let txt: Vec<_> = records
            .iter()
            .filter(|record| record.record_type == "TXT")
            .collect();
        assert_eq!(txt[0].dns_name, "_registry.a-example.test");
        assert_eq!(txt[0].targets, [r#""heritage=external-dns""#]);
        assert_eq!(txt[1].targets, [r#""literal\\text""#]);
        let mx = records
            .iter()
            .find(|record| record.record_type == "MX")
            .unwrap();
        assert_eq!(mx.targets, ["10 mx.example.test"]);
        let srv = records
            .iter()
            .find(|record| record.record_type == "SRV")
            .unwrap();
        assert_eq!(srv.targets, ["10 20 443 srv.example.test"]);
    }
}

#[tokio::test]
async fn upstream_errors_never_look_like_a_partial_inventory() {
    let server = MockServer::start().await;
    mock(&server, |request| match request["params"]["domain"].as_str() {
        Some("first.test") => reply(&request, json!({"records": [record("1", "@", "A", &address(1))]})),
        Some("client-error.test") => ResponseTemplate::new(403).set_body_string("fixture-secret"),
        Some("server-error.test") => ResponseTemplate::new(503).set_body_string("fixture-secret"),
        Some("wrong-status.test") => ResponseTemplate::new(201).set_body_json(json!({
            "jsonrpc": "2.0", "id": request["id"], "result": {"records": []}
        })),
        Some("malformed.test") => reply(&request, json!({"records": [{"name": "fixture-secret"}]})),
        Some("rpc-error.test") => ResponseTemplate::new(200).set_body_json(json!({
            "jsonrpc": "2.0", "id": request["id"], "error": {"code": 403, "message": "fixture-secret"}
        })),
        Some("wrong-id.test") => ResponseTemplate::new(200).set_body_json(json!({
            "jsonrpc": "2.0", "id": 0, "result": {"records": []}
        })),
        _ => panic!("unexpected domain"),
    }).await;
    for failed in [
        "client-error.test",
        "server-error.test",
        "wrong-status.test",
        "malformed.test",
        "rpc-error.test",
        "wrong-id.test",
    ] {
        let app = app(&server, Some(vec!["first.test", failed, "last.test"]));
        for (path, status) in [
            ("/records".to_owned(), 503),
            (format!("/records?zone={failed}"), 502),
        ] {
            let response = request(app.clone(), "GET", &path, None).await;
            assert_eq!(response.status().as_u16(), status);
            let body = json_body(response).await;
            assert_eq!(body["status"], status);
            assert!(!body.to_string().contains("fixture-secret"));
            assert!(!body.to_string().contains("first.test"));
        }
    }
}

#[tokio::test]
async fn invalid_or_disallowed_batches_never_mutate() {
    let server = MockServer::start().await;
    let app = app(&server, Some(vec!["example.test"]));
    let a = endpoint("www.example.test", "A", &[address(1)]);
    for (body, status) in [
        (json!({"updateOld": [a]}), 400),
        (
            json!({"updateOld": [a], "updateNew": [endpoint("other.example.test", "A", &[address(2)])]}),
            400,
        ),
        (
            json!({"delete": [a], "create": [endpoint("unowned.test", "A", &[address(3)])]}),
            403,
        ),
        (
            json!({"delete": [endpoint("www.example.test", "A", &[])]}),
            400,
        ),
        (
            json!({"create": [endpoint("_registry.a-example.test", "A", &[address(1)])]}),
            403,
        ),
        (
            json!({"create": [endpoint("www..example.test", "A", &[address(1)])]}),
            400,
        ),
        (
            json!({"create": [{"dnsName": "www.example.test", "recordType":"A", "targets":[address(1)], "recordTTL":-1}]}),
            400,
        ),
        (
            json!({"create": [endpoint("www.example.test", "AAAA", &[address(1)])]}),
            400,
        ),
        (
            json!({"create": [endpoint("www.example.test", "TXT", &[r#""escaped\"quote""#.into()])]}),
            400,
        ),
        (
            json!({"create": [{"dnsName": "mail.example.test", "recordType":"MX", "targets":["mx.example.test"], "providerSpecific":[{"name":"priority","value":"65536"}]}]}),
            400,
        ),
    ] {
        assert_eq!(
            request(app.clone(), "POST", "/records", Some(body))
                .await
                .status()
                .as_u16(),
            status
        );
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn rejects_incomplete_or_conflicting_snapshots_before_mutations() {
    let server = MockServer::start().await;
    mock(&server, |request| {
        assert_eq!(request["method"], "list-records");
        let records = match request["params"]["domain"].as_str().unwrap() {
            "a.test" => json!([record("id", "www", "A", &address(1))]),
            "b.test" => json!([
                record("same", "www", "A", &address(1)),
                record("same", "unrelated", "A", &address(2))
            ]),
            "c.test" => json!([record("", "www", "A", &address(1))]),
            _ => unreachable!(),
        };
        reply(&request, json!({"records": records}))
    })
    .await;
    let app = app(&server, Some(vec!["a.test", "b.test", "c.test"]));
    for zone in ["b.test", "c.test"] {
        let response = request(
            app.clone(),
            "POST",
            "/records",
            Some(json!({"delete": [
                endpoint("www.a.test", "A", &[address(1)]),
                endpoint(&format!("www.{zone}"), "A", &[address(1)])
            ]})),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    }
    assert_eq!(server.received_requests().await.unwrap().len(), 4);
}

#[tokio::test]
async fn writes_replacements_first_and_retries_only_missing_changes() {
    let server = MockServer::start().await;
    let zone = stateful(
        &server,
        Zone {
            records: vec![
                record("old", "@", "A", &address(1)),
                record("kept", "@", "A", &address(2)),
                record("unrelated", "sub", "A", &address(1)),
            ],
            fail_add: Some(AddFailure::Reject),
            fail_remove: true,
            ..Zone::default()
        },
    )
    .await;
    let app = app(&server, Some(vec!["example.test"]));
    let body = json!({
        "updateOld": [endpoint("EXAMPLE.TEST.", "A", &[address(1), address(2)])],
        "updateNew": [endpoint("example.test", "A", &[address(2), address(3), address(3)])],
    });
    let response = request(app.clone(), "POST", "/records", Some(body.clone())).await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert!(!json_body(response)
        .await
        .to_string()
        .contains("fixture-secret"));
    assert_eq!(zone.lock().unwrap().methods, ["list-records", "add-record"]);
    for _ in 0..2 {
        assert_eq!(
            request(app.clone(), "POST", "/records", Some(body.clone()))
                .await
                .status(),
            StatusCode::NO_CONTENT
        );
    }
    let zone = zone.lock().unwrap();
    assert_eq!(
        zone.methods,
        [
            "list-records",
            "add-record",
            "list-records",
            "add-record",
            "remove-record",
            "remove-record",
            "list-records"
        ]
    );
    assert_eq!(
        zone.records
            .iter()
            .find(|record| record["content"] == address(3))
            .unwrap()["name"],
        "@"
    );
    assert_eq!(zone.records.len(), 3);
    assert!(zone
        .records
        .iter()
        .any(|record| record["id"] == "unrelated"));
}

#[tokio::test]
async fn ambiguous_add_is_verified_or_stops_when_lookup_fails() {
    for (failure, status) in [
        (AddFailure::CommitThenFail, StatusCode::NO_CONTENT),
        (
            AddFailure::CommitThenFailWithUnavailableLookup,
            StatusCode::BAD_GATEWAY,
        ),
    ] {
        let server = MockServer::start().await;
        let zone = stateful(
            &server,
            Zone {
                fail_add: Some(failure),
                ..Zone::default()
            },
        )
        .await;
        let app = app(&server, None);
        let body = json!({"create": [endpoint("_registry.a-example.test", "TXT", &[r#""literal\\text""#.into()])]});
        assert_eq!(
            request(app.clone(), "POST", "/records", Some(body.clone()))
                .await
                .status(),
            status
        );
        {
            let mut zone = zone.lock().unwrap();
            zone.fail_lookup = false;
            assert_eq!(
                zone.methods
                    .iter()
                    .filter(|method| *method == "add-record")
                    .count(),
                1
            );
            assert_eq!(zone.records[0]["name"], "_registry.a-example.test");
            assert_eq!(zone.records[0]["content"], "literal\\text");
        }
        assert_eq!(
            request(app.clone(), "POST", "/records", Some(body))
                .await
                .status(),
            StatusCode::NO_CONTENT
        );
        let remove = json!({"delete": [endpoint("_REGISTRY.A-EXAMPLE.TEST.", "TXT", &["literal\\text".into()])]});
        assert_eq!(
            request(app, "POST", "/records", Some(remove))
                .await
                .status(),
            StatusCode::NO_CONTENT
        );
        assert!(zone.lock().unwrap().records.is_empty());
    }
}

#[tokio::test]
async fn concurrent_reconciliation_does_not_duplicate_records() {
    let server = MockServer::start().await;
    let zone = stateful(&server, Zone::default()).await;
    let app = app(&server, Some(vec!["example.test"]));
    let body = json!({"create": [endpoint("www.example.test", "A", &[address(1)])]});
    let (first, second) = tokio::join!(
        request(app.clone(), "POST", "/records", Some(body.clone())),
        request(app, "POST", "/records", Some(body)),
    );
    assert_eq!(first.status(), StatusCode::NO_CONTENT);
    assert_eq!(second.status(), StatusCode::NO_CONTENT);
    let zone = zone.lock().unwrap();
    assert_eq!(zone.methods, ["list-records", "add-record", "list-records"]);
    assert_eq!(zone.records.len(), 1);
}

#[tokio::test]
async fn retry_after_webhook_timeout_waits_for_the_in_flight_add() {
    use axum::{routing::post, Json};
    use tokio::{net::TcpListener, sync::Notify, time};

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let zone = Arc::new(Mutex::new(Zone::default()));
    let add_started = Arc::new(Notify::new());
    let release_add = Arc::new(Notify::new());
    let upstream = Router::new().route(
        "/",
        post({
            let zone = zone.clone();
            let add_started = add_started.clone();
            let release_add = release_add.clone();
            move |Json(rpc): Json<Value>| async move {
                let method = rpc["method"].as_str().unwrap();
                zone.lock().unwrap().methods.push(method.into());
                let result = match method {
                    "list-records" => json!({"records": zone.lock().unwrap().records}),
                    "add-record" => {
                        add_started.notify_one();
                        release_add.notified().await;
                        let mut record = rpc["params"].clone();
                        record["id"] = json!("added");
                        zone.lock().unwrap().records.push(record.clone());
                        record
                    }
                    _ => panic!("unexpected RPC method"),
                };
                Json(json!({"jsonrpc": "2.0", "id": rpc["id"], "result": result}))
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let mut config = test_config(&url, Some(vec!["example.test"]));
    config.request_timeout = Duration::from_millis(500);
    config.njalla_max_retries = 0;
    let handler = Arc::new(WebhookHandler::new(
        Client::from_config(&config).unwrap(),
        config,
    ));
    let app = webhook_routes(handler.clone());
    let body = json!({"create": [endpoint("www.example.test", "A", &[address(1)])]});
    let first = request(app.clone(), "POST", "/records", Some(body.clone()));
    let (first, started) = tokio::join!(
        first,
        time::timeout(Duration::from_secs(1), add_started.notified()),
    );
    started.unwrap();
    assert_eq!(first.status(), StatusCode::GATEWAY_TIMEOUT);

    let retry = request(app, "POST", "/records", Some(body));
    tokio::pin!(retry);
    tokio::select! {
        _ = &mut retry => panic!("retry finished before the first add settled"),
        _ = handler.wait_for_reconciliation() => panic!("shutdown drain missed the in-flight add"),
        _ = time::sleep(Duration::from_millis(30)) => {}
    }
    assert_eq!(zone.lock().unwrap().methods, ["list-records", "add-record"]);
    release_add.notify_one();
    assert_eq!(retry.await.status(), StatusCode::NO_CONTENT);
    time::timeout(Duration::from_secs(1), handler.wait_for_reconciliation())
        .await
        .unwrap();
    let zone = zone.lock().unwrap();
    assert_eq!(zone.methods, ["list-records", "add-record", "list-records"]);
    assert_eq!(zone.records.len(), 1);
    server.abort();
}

#[tokio::test]
async fn cname_replacements_and_ttl_changes_edit_the_matching_id() {
    let server = MockServer::start().await;
    let zone = stateful(
        &server,
        Zone {
            records: vec![
                record("cname", "WWW.Example.Test.", "CNAME", "FIRST.EXAMPLE.TEST."),
                record("addr", "api", "A", &address(1)),
            ],
            ..Zone::default()
        },
    )
    .await;
    let app = app(&server, Some(vec!["example.test"]));
    let old = endpoint("www.example.test", "CNAME", &["first.example.test".into()]);
    let new = endpoint("www.example.test", "CNAME", &["second.example.test".into()]);
    let addr = endpoint("api.example.test", "A", &[address(1)]);
    let mut updated_addr = addr.clone();
    updated_addr["recordTTL"] = json!(900);
    let body = json!({"updateOld": [old, addr], "updateNew": [updated_addr, new]});
    for _ in 0..2 {
        assert_eq!(
            request(app.clone(), "POST", "/records", Some(body.clone()))
                .await
                .status(),
            StatusCode::NO_CONTENT
        );
    }
    let conflict =
        json!({"create": [endpoint("www.example.test", "CNAME", &["third.example.test".into()])]});
    assert_eq!(
        request(app, "POST", "/records", Some(conflict))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    let zone = zone.lock().unwrap();
    assert_eq!(
        zone.methods,
        [
            "list-records",
            "edit-record",
            "edit-record",
            "list-records",
            "list-records"
        ]
    );
    assert_eq!(zone.records[0]["id"], "cname");
    assert_eq!(zone.records[0]["content"], "second.example.test");
    assert_eq!(zone.records[1]["ttl"], 900);
}

#[tokio::test]
async fn dry_run_plans_like_live_apply_without_mutating() {
    let server = MockServer::start().await;
    let zone = stateful(
        &server,
        Zone {
            records: vec![record("old", "www", "A", &address(1))],
            ..Zone::default()
        },
    )
    .await;
    let cname = endpoint("www.example.test", "CNAME", &["target.example.test".into()]);
    let conflict = json!({"create": [cname]});
    let wrong_zone = json!({"create": [endpoint("elsewhere.test", "A", &[address(1)])]});
    for dry_run in [false, true] {
        let mut config = test_config(&server.uri(), Some(vec!["example.test"]));
        config.dry_run = dry_run;
        let app = create_routes(Client::from_config(&config).unwrap(), config);
        for (body, status) in [
            (&conflict, StatusCode::BAD_REQUEST),
            (&wrong_zone, StatusCode::FORBIDDEN),
        ] {
            assert_eq!(
                request(app.clone(), "POST", "/records", Some(body.clone()))
                    .await
                    .status(),
                status
            );
        }
        if dry_run {
            let replacement = json!({
                "create": [cname],
                "delete": [endpoint("www.example.test", "A", &[address(1)])]
            });
            assert_eq!(
                request(app, "POST", "/records", Some(replacement))
                    .await
                    .status(),
                StatusCode::NO_CONTENT
            );
        }
    }
    assert_eq!(zone.lock().unwrap().methods, ["list-records"; 3]);
}

#[tokio::test]
async fn explicit_cname_address_transitions_remove_only_blockers_before_adding() {
    let server = MockServer::start().await;
    let zone = stateful(
        &server,
        Zone {
            records: vec![
                record("old", "www", "CNAME", "old.example.test"),
                record("unrelated", "other", "A", &address(1)),
            ],
            ..Zone::default()
        },
    )
    .await;
    let app = app(&server, Some(vec!["example.test"]));
    let old = endpoint("www.example.test", "CNAME", &["old.example.test".into()]);
    let a = endpoint("www.example.test", "A", &[address(2)]);
    let aaaa = endpoint("www.example.test", "AAAA", &["2001:db8::1".into()]);
    let new = endpoint("www.example.test", "CNAME", &["new.example.test".into()]);
    let reverse = json!({"delete": [a, aaaa], "create": [new]});
    for (body, reject_add, expected_status, methods) in [
        (
            json!({"delete": [old], "create": [endpoint("www.example.test", "A", &["invalid".into()])]}),
            false,
            400,
            vec![],
        ),
        (
            json!({"delete": [old], "create": [a, aaaa]}),
            false,
            204,
            vec!["list-records", "remove-record", "add-record", "add-record"],
        ),
        (
            json!({"delete": [a], "create": [new]}),
            false,
            400,
            vec!["list-records"],
        ),
        (
            reverse.clone(),
            true,
            502,
            vec![
                "list-records",
                "remove-record",
                "remove-record",
                "add-record",
            ],
        ),
        (
            reverse.clone(),
            false,
            204,
            vec!["list-records", "add-record"],
        ),
        (reverse, false, 204, vec!["list-records"]),
    ] {
        zone.lock().unwrap().fail_add = reject_add.then_some(AddFailure::Reject);
        assert_eq!(
            request(app.clone(), "POST", "/records", Some(body))
                .await
                .status(),
            expected_status
        );
        assert_eq!(std::mem::take(&mut zone.lock().unwrap().methods), methods);
    }
    let zone = zone.lock().unwrap();
    assert_eq!(zone.records.len(), 2);
    assert_eq!(zone.records[0]["id"], "unrelated");
    assert_eq!(zone.records[1]["content"], "new.example.test");
}

#[tokio::test]
async fn rejects_an_apex_cname_transition_before_removing_the_apex_address() {
    let server = MockServer::start().await;
    let apex = record("apex", "@", "A", &address(1));
    let zone = stateful(
        &server,
        Zone {
            records: vec![apex.clone()],
            ..Zone::default()
        },
    )
    .await;
    let app = app(&server, Some(vec!["example.test"]));
    let a = endpoint("example.test", "A", &[address(1)]);
    let cname = endpoint("example.test", "CNAME", &["target.example.test".into()]);
    let body = json!({"delete": [a], "create": [cname]});
    let response = request(app, "POST", "/records", Some(body)).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let zone = zone.lock().unwrap();
    assert!(zone.methods.iter().all(|method| method == "list-records"));
    assert_eq!(zone.records, [apex]);
}

#[tokio::test]
async fn deadlines_and_redirects_are_enforced() {
    let target = MockServer::start().await;
    let server = MockServer::start().await;
    let url = target.uri();
    mock(&server, move |request| {
        if request["params"]["domain"] == "redirect.test" {
            ResponseTemplate::new(307).insert_header("location", url.as_str())
        } else {
            reply(&request, json!({"records": []})).set_delay(Duration::from_secs(2))
        }
    })
    .await;

    let mut config = test_config(&server.uri(), Some(vec!["redirect.test", "slow.test"]));
    config.njalla_max_retries = 0;
    config.njalla_connect_timeout = Duration::from_millis(50);
    config.njalla_request_timeout = Duration::from_millis(100);
    let app = create_routes(Client::from_config(&config).unwrap(), config.clone());
    for zone in ["redirect.test", "slow.test"] {
        let response = request(app.clone(), "GET", &format!("/records?zone={zone}"), None).await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    }
    assert!(target.received_requests().await.unwrap().is_empty());

    config.get_records_timeout = Some(Duration::from_millis(30));
    config.request_timeout = Duration::from_millis(70);
    let app = create_routes(Client::from_config(&config).unwrap(), config);
    let (read, write) = tokio::join!(
        request(app.clone(), "GET", "/records?zone=slow.test", None),
        request(
            app,
            "POST",
            "/records",
            Some(json!({"create": [endpoint("slow.test", "A", &[address(1)])]}))
        ),
    );
    assert_eq!(read.status(), StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(write.status(), StatusCode::GATEWAY_TIMEOUT);
}

#[tokio::test]
async fn oversized_advertised_and_streamed_upstream_responses_are_rejected() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    for chunked in [false, true] {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let upstream = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut request = [0; 4096];
            assert!(stream.read(&mut request).unwrap() > 0);
            let limit = crate::njalla::client::MAX_RESPONSE_BYTES;
            if chunked {
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
                    .unwrap();
                let chunk = vec![b' '; 64 * 1024];
                for _ in 0..=(limit / chunk.len()) {
                    if write!(stream, "{:x}\r\n", chunk.len())
                        .and_then(|_| stream.write_all(&chunk))
                        .and_then(|_| stream.write_all(b"\r\n"))
                        .is_err()
                    {
                        break;
                    }
                }
                let _ = stream.write_all(b"0\r\n\r\n");
            } else {
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                    limit + 1
                )
                .unwrap();
            }
        });
        let config = test_config(&url, Some(vec!["example.test"]));
        let client = Client::from_config(&config).unwrap();
        assert!(matches!(
            client.list_records("example.test").await,
            Err(crate::Error::UpstreamTooLarge)
        ));
        upstream.join().unwrap();
    }
}

#[tokio::test]
async fn mx_and_srv_identity_includes_per_target_fields() {
    let server = MockServer::start().await;
    let zone = stateful(&server, Zone { records: vec![
        json!({"id": "keep", "name": "mail", "type": "MX", "content": "mx.example.test", "prio": 10}),
        json!({"id": "drop", "name": "mail", "type": "MX", "content": "mx.example.test", "prio": 20}),
    ], ..Zone::default() }).await;
    let app = app(&server, Some(vec!["example.test"]));
    let body = json!({
        "create": [
            endpoint("mail.example.test", "MX", &["10 mx.example.test".into(), "30 backup.example.test".into()]),
            endpoint("_service._tcp.example.test", "SRV", &["0 5 443 target.example.test.".into()])
        ],
        "delete": [endpoint("mail.example.test", "MX", &["20 mx.example.test".into()])]
    });
    assert_eq!(
        request(app.clone(), "POST", "/records", Some(body))
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    let records: Vec<Endpoint> =
        serde_json::from_value(json_body(request(app, "GET", "/records", None).await).await)
            .unwrap();
    assert_eq!(
        records
            .iter()
            .find(|record| record.record_type == "MX")
            .unwrap()
            .targets,
        ["10 mx.example.test", "30 backup.example.test"]
    );
    assert_eq!(
        records
            .iter()
            .find(|record| record.record_type == "SRV")
            .unwrap()
            .targets,
        ["0 5 443 target.example.test"]
    );
    let zone = zone.lock().unwrap();
    assert!(zone.records.iter().any(|record| record["id"] == "keep"));
    assert!(!zone.records.iter().any(|record| record["id"] == "drop"));
}

#[tokio::test]
async fn ordinary_zero_preference_mx_round_trips_through_inventory_and_apply() {
    for legacy in [false, true] {
        let server = MockServer::start().await;
        let zone = stateful(&server, Zone::default()).await;
        let app = app(&server, Some(vec!["example.test"]));
        let mx = |priority: u16, target: &str| {
            let name = "mail.example.test";
            if legacy {
                let mut mx = endpoint(name, "MX", &[target.into()]);
                mx["providerSpecific"] =
                    json!([{"name": "priority", "value": priority.to_string()}]);
                mx
            } else {
                endpoint(name, "MX", &[format!("{priority} {target}")])
            }
        };
        let mut desired = mx(0, "mx.example.test");
        let create = json!({"create": [desired]});
        assert_eq!(
            request(app.clone(), "POST", "/records", Some(create))
                .await
                .status(),
            StatusCode::NO_CONTENT
        );
        let inventory = request(app.clone(), "GET", "/records", None).await;
        assert_eq!(inventory.status(), StatusCode::OK);
        let inventory = json_body(inventory).await;
        assert_eq!(inventory[0]["targets"], json!(["0 mx.example.test"]));

        desired["recordTTL"] = json!(600);
        let update = json!({"updateOld": inventory, "updateNew": [desired]});
        assert_eq!(
            request(app.clone(), "POST", "/records", Some(update))
                .await
                .status(),
            StatusCode::NO_CONTENT
        );
        let invalid = json!({"create": [mx(10, ".")]});
        assert_eq!(
            request(app, "POST", "/records", Some(invalid))
                .await
                .status(),
            StatusCode::BAD_REQUEST
        );
        let zone = zone.lock().unwrap();
        assert_eq!(
            zone.methods,
            [
                "list-records",
                "add-record",
                "list-records",
                "list-records",
                "edit-record"
            ]
        );
        assert_eq!(zone.records[0]["prio"], 0);
        assert_eq!(zone.records[0]["ttl"], 600);
    }
}

#[tokio::test]
async fn batch_target_limit_is_checked_before_lookup() {
    let server = MockServer::start().await;
    let app = app(&server, None);
    let record = endpoint("example.test", "TXT", &vec!["x".into(); 10_001]);
    let response = request(app, "POST", "/records", Some(json!({"delete": [record]}))).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn explicitly_empty_domain_filter_allows_reads_and_writes_in_all_account_zones() {
    let server = MockServer::start().await;
    mock(&server, |request| {
        match request["method"].as_str().unwrap() {
            "list-domains" => reply(
                &request,
                json!({"domains": [
                    {"name": "example.test", "status": "active"},
                    {"name": "other.test", "status": "active"}
                ]}),
            ),
            "list-records" => reply(
                &request,
                json!({"records": [record("existing", "@", "A", &address(1))]}),
            ),
            "add-record" => {
                let mut added = request["params"].clone();
                added["id"] = json!("added");
                reply(&request, added)
            }
            _ => panic!("unexpected RPC method"),
        }
    })
    .await;

    let app = app(&server, Some(vec![""]));
    let response = request(app.clone(), "GET", "/records", None).await;
    assert_eq!(response.status(), StatusCode::OK);
    let inventory: Vec<Endpoint> = serde_json::from_value(json_body(response).await).unwrap();
    let names: Vec<_> = inventory
        .iter()
        .map(|record| record.dns_name.as_str())
        .collect();
    assert_eq!(names, ["example.test", "other.test"]);

    let body = json!({"create": [
        endpoint("www.example.test", "A", &[address(2)]),
        endpoint("www.other.test", "A", &[address(2)])
    ]});
    assert_eq!(
        request(app, "POST", "/records", Some(body)).await.status(),
        StatusCode::NO_CONTENT
    );
    let written_zones: Vec<_> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|rpc| rpc.body_json::<Value>().unwrap())
        .filter(|rpc| rpc["method"] == "add-record")
        .map(|rpc| rpc["params"]["domain"].clone())
        .collect();
    assert_eq!(written_zones, ["example.test", "other.test"]);
}

#[tokio::test]
async fn dns_targets_round_trip_underscored_cname_and_null_mx() {
    let server = MockServer::start().await;
    let cname_target = "_acme-challenge.validation.example.test";
    let zone = stateful(
        &server,
        Zone {
            records: vec![record(
                "validation",
                "www",
                "CNAME",
                &format!("{cname_target}."),
            )],
            ..Zone::default()
        },
    )
    .await;
    let app = app(&server, Some(vec!["example.test"]));
    let body = json!({"create": [
        endpoint("new.example.test", "CNAME", &[format!("{cname_target}.")]),
        endpoint("mail.example.test", "MX", &["0 .".into()])
    ]});
    assert_eq!(
        request(app.clone(), "POST", "/records", Some(body))
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    let response = request(app, "GET", "/records", None).await;
    assert_eq!(response.status(), StatusCode::OK);
    let records = json_body(response).await;
    assert_eq!(records[0]["targets"], json!(["0 ."]));
    assert_eq!(records[1]["targets"], json!([cname_target]));
    assert_eq!(records[2]["targets"], json!([cname_target]));
    assert_eq!(zone.lock().unwrap().records.len(), 3);
}

#[tokio::test]
async fn explicit_ttl_mismatches_stop_apply_before_unrelated_deletes() {
    for (write_method, ambiguous, result_ttl) in [
        ("add-record", false, Some(300)),
        ("add-record", false, None),
        ("edit-record", false, Some(300)),
        ("add-record", true, Some(300)),
    ] {
        let server = MockServer::start().await;
        let mut previous = vec![record("obsolete", "old", "A", &address(1))];
        if write_method == "edit-record" {
            previous.push(record("edit", "www", "A", &address(2)));
        }
        let mut actual = record("added", "www", "A", &address(2));
        if write_method == "edit-record" {
            actual["id"] = json!("edit");
        }
        actual["ttl"] = json!(result_ttl);
        let attempted = std::sync::atomic::AtomicBool::new(false);
        mock(&server, move |request| {
            use std::sync::atomic::Ordering::Relaxed;
            match request["method"].as_str().unwrap() {
                "list-records" if attempted.load(Relaxed) => {
                    reply(&request, json!({"records": [actual]}))
                }
                "list-records" => reply(&request, json!({"records": previous})),
                method if method == write_method => {
                    assert_eq!(request["params"]["ttl"], 900);
                    attempted.store(true, Relaxed);
                    if ambiguous {
                        ResponseTemplate::new(503)
                    } else {
                        reply(&request, actual.clone())
                    }
                }
                _ => panic!("unexpected mutation"),
            }
        })
        .await;

        let app = app(&server, Some(vec!["example.test"]));
        let mut desired = endpoint("www.example.test", "A", &[address(2)]);
        desired["recordTTL"] = json!(900);
        let body = json!({
            "create": [desired],
            "delete": [endpoint("old.example.test", "A", &[address(1)])]
        });
        assert_eq!(
            request(app, "POST", "/records", Some(body)).await.status(),
            StatusCode::BAD_GATEWAY
        );
        let requests = server.received_requests().await.unwrap();
        let methods: Vec<Value> = requests
            .iter()
            .map(|rpc| rpc.body_json::<Value>().unwrap()["method"].clone())
            .collect();
        let mut expected = vec!["list-records", write_method];
        if ambiguous {
            expected.push("list-records");
        }
        assert_eq!(methods, expected);
    }
}

#[tokio::test]
async fn overlapping_zone_inventory_exposes_only_records_apply_can_route_back() {
    let server = MockServer::start().await;
    mock(&server, |request| {
        let domain = request["params"]["domain"].as_str().unwrap();
        match request["method"].as_str().unwrap() {
            "list-records" if domain == "example.test" => reply(
                &request,
                json!({"records": [
                    record("parent", "keep", "A", &address(1)),
                    record("shadowed-a", "www.sub", "A", &address(3)),
                    record("shadowed-txt", "_registry.a-sub", "TXT", "registry")
                ]}),
            ),
            "list-records" if domain == "sub.example.test" => reply(
                &request,
                json!({"records": [
                    record("child-a", "www", "A", &address(3)),
                    record("child-txt", "_registry.a-sub.example.test", "TXT", "registry")
                ]}),
            ),
            "remove-record" => {
                let id = request["params"]["id"].as_str().unwrap();
                assert!(matches!(
                    (domain, id),
                    ("example.test", "parent") | ("sub.example.test", "child-a" | "child-txt")
                ));
                reply(&request, json!({"status": "removed"}))
            }
            _ => panic!("unexpected RPC"),
        }
    })
    .await;
    let app = app(&server, Some(vec!["example.test", "sub.example.test"]));
    let response = request(app.clone(), "GET", "/records?zone=example.test", None).await;
    assert_eq!(response.status(), StatusCode::OK);
    let parent = json_body(response).await;
    assert_eq!(parent.as_array().unwrap().len(), 1);
    assert_eq!(parent[0]["dnsName"], "keep.example.test");

    let response = request(app.clone(), "GET", "/records", None).await;
    assert_eq!(response.status(), StatusCode::OK);
    let inventory = json_body(response).await;
    assert_eq!(inventory.as_array().unwrap().len(), 3);
    assert_eq!(
        request(app, "POST", "/records", Some(json!({"delete": inventory})))
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 8);
}
