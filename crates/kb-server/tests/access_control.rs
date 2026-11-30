use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use kb_core::config::{AppConfig, ProviderKind};
use kb_core::models::EmbeddingInfo;
use kb_core::store::QdrantStore;
use kb_server::api::{build_managed_router, build_workbench_api};
use kb_server::identity::IdentityStore;
use kb_server::management::Management;
use kb_server::AppState;
use serde_json::{json, Value};
use tempfile::TempDir;
use tower::ServiceExt;
use uuid::Uuid;

const ADMIN_PASSWORD: &str = "qa-admin-credential-390";
const USER_PASSWORD: &str = "qa-reader-credential-873";
const PERSONAL: &str = "scope=personal";
const ENGINEERING: &str = "scope=department&department=engineering";
const FINANCE: &str = "scope=department&department=finance";
const COMPANY: &str = "scope=company";

struct Fixture {
    app: Router,
    store: Arc<QdrantStore>,
    _data: TempDir,
}

impl Fixture {
    async fn new(qdrant_url: &str) -> Self {
        let data = tempfile::tempdir().unwrap();
        let mut config = AppConfig::default();
        config.admin.settings_path = data.path().join("runtime.json");
        config.embedding.provider = ProviderKind::Mock;
        config.embedding.mock_dimensions = 16;
        config.qdrant.url = qdrant_url.into();
        let store = Arc::new(QdrantStore::new(&config.qdrant).unwrap());
        let identity = Arc::new(
            IdentityStore::open(
                &data.path().join("identity.sqlite3"),
                "admin",
                ADMIN_PASSWORD,
            )
            .await
            .unwrap(),
        );
        let manager = Arc::new(Management::new(config, store.clone()).await.unwrap());
        let state = AppState {
            service: manager.service(),
            max_body_bytes: 1024 * 1024,
            request_timeout: Duration::from_secs(10),
            embedding: EmbeddingInfo {
                provider: "mock".into(),
                model: "mock".into(),
                dimension: 16,
            },
        };
        let app = build_managed_router(state, manager.clone(), identity.clone());
        let dashboard = kb_dashboard::AppState::new(store.clone(), qdrant_url.into(), move || {
            manager.snapshot()
        });
        Self {
            app: app.nest("/api", build_workbench_api(dashboard, identity)),
            store,
            _data: data,
        }
    }

    async fn send(
        &self,
        method: Method,
        uri: &str,
        token: Option<&str>,
        json: Value,
        expected: StatusCode,
    ) -> Value {
        let mut request = Request::builder().method(method).uri(uri);
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let request = if json.is_null() {
            request.body(Body::empty()).unwrap()
        } else {
            request
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json.to_string()))
                .unwrap()
        };
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        if uri.starts_with("/auth")
            || uri.starts_with("/v1")
            || uri.starts_with("/api")
            || uri.starts_with("/admin/api")
        {
            assert_eq!(
                response.headers()[header::CACHE_CONTROL],
                "no-store",
                "{uri}"
            );
        }
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: Value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap()
        };
        assert_eq!(status, expected, "{uri}: {:?}", body.get("error"));
        body
    }

    async fn login(&self, username: &str, password: &str) -> String {
        self.send(
            Method::POST,
            "/auth/login",
            None,
            json!({ "username": username, "password": password }),
            StatusCode::OK,
        )
        .await["token"]
            .as_str()
            .unwrap()
            .into()
    }

    async fn create_user(&self, admin: &str, username: &str, departments: &[&str]) -> Value {
        self.send(
            Method::POST,
            "/admin/api/users",
            Some(admin),
            json!({ "username": username, "password": USER_PASSWORD, "departments": departments }),
            StatusCode::CREATED,
        )
        .await
    }
}

#[tokio::test]
async fn account_sessions_gate_data_admin_and_model_endpoints() {
    let fixture = Fixture::new("http://127.0.0.1:1").await;
    for uri in [
        "/v1/collections",
        "/v1/health",
        "/api/overview",
        "/auth/me",
        "/admin/api/users",
        "/admin/api/departments",
        "/admin/api/settings",
    ] {
        for token in [None, Some("legacy-shared-key")] {
            fixture
                .send(
                    Method::GET,
                    uri,
                    token,
                    Value::Null,
                    StatusCode::UNAUTHORIZED,
                )
                .await;
        }
    }
    fixture
        .send(
            Method::POST,
            "/auth/login",
            None,
            json!({ "username": "admin", "password": "invalid-password" }),
            StatusCode::UNAUTHORIZED,
        )
        .await;
    let admin = fixture.login("admin", ADMIN_PASSWORD).await;
    let user = fixture.create_user(&admin, "reader", &[]).await;
    let reader = fixture.login("reader", USER_PASSWORD).await;
    let user_endpoint = format!("/admin/api/users/{}", user["id"].as_str().unwrap());

    for (method, uri, body) in [
        (
            Method::PATCH,
            "/admin/api/settings",
            json!({ "embedding_mock_dimensions": 64, "rerank_provider": "api" }),
        ),
        (Method::DELETE, "/admin/api/settings/embedding", Value::Null),
        (
            Method::POST,
            "/admin/api/settings/rerank/probe",
            Value::Null,
        ),
        (Method::GET, "/admin/api/users", Value::Null),
        (
            Method::POST,
            "/admin/api/departments",
            json!({ "slug": "unauthorized", "name": "Denied" }),
        ),
        (
            Method::PATCH,
            user_endpoint.as_str(),
            json!({ "role": "admin" }),
        ),
    ] {
        fixture
            .send(method, uri, Some(&reader), body, StatusCode::FORBIDDEN)
            .await;
    }

    let updated = fixture
        .send(
            Method::PATCH,
            "/admin/api/settings",
            Some(&admin),
            json!({ "embedding_mock_dimensions": 64, "rerank_candidate_limit": 42 }),
            StatusCode::OK,
        )
        .await;
    assert_eq!(updated["embedding_mock_dimensions"], 64);
    assert_eq!(updated["rerank_candidate_limit"], 42);

    fixture
        .send(
            Method::POST,
            "/auth/logout",
            Some(&reader),
            Value::Null,
            StatusCode::NO_CONTENT,
        )
        .await;
    fixture
        .send(
            Method::GET,
            "/auth/me",
            Some(&reader),
            Value::Null,
            StatusCode::UNAUTHORIZED,
        )
        .await;

    let reader = fixture.login("reader", USER_PASSWORD).await;
    fixture
        .send(
            Method::PATCH,
            &user_endpoint,
            Some(&admin),
            json!({ "password": "new-reader-credential-615" }),
            StatusCode::OK,
        )
        .await;
    fixture
        .send(
            Method::GET,
            "/auth/me",
            Some(&reader),
            Value::Null,
            StatusCode::UNAUTHORIZED,
        )
        .await;
    let reader = fixture.login("reader", "new-reader-credential-615").await;
    fixture
        .send(
            Method::PATCH,
            &user_endpoint,
            Some(&admin),
            json!({ "active": false }),
            StatusCode::OK,
        )
        .await;
    fixture
        .send(
            Method::GET,
            "/auth/me",
            Some(&reader),
            Value::Null,
            StatusCode::UNAUTHORIZED,
        )
        .await;
    fixture
        .send(
            Method::POST,
            "/auth/login",
            None,
            json!({ "username": "reader", "password": "new-reader-credential-615" }),
            StatusCode::UNAUTHORIZED,
        )
        .await;
}

#[tokio::test]
async fn three_scopes_isolate_same_named_collections_in_rest_and_workbench() {
    let Ok(url) = std::env::var("KB_TEST_QDRANT_URL") else {
        eprintln!("set KB_TEST_QDRANT_URL to run the three-scope Qdrant integration test");
        return;
    };
    let fixture = Fixture::new(&url).await;
    let admin = fixture.login("admin", ADMIN_PASSWORD).await;
    for slug in ["engineering", "finance"] {
        fixture
            .send(
                Method::POST,
                "/admin/api/departments",
                Some(&admin),
                json!({ "slug": slug, "name": slug }),
                StatusCode::CREATED,
            )
            .await;
    }
    let alice_id = fixture.create_user(&admin, "alice", &["engineering"]).await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let bob_id = fixture
        .create_user(&admin, "bob", &["engineering", "finance"])
        .await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let alice = fixture.login("alice", USER_PASSWORD).await;
    let bob = fixture.login("bob", USER_PASSWORD).await;

    let name = format!("scope-{}-{}", Uuid::new_v4().simple(), "n".repeat(25));
    assert_eq!(name.len(), 64);
    let collection = format!("/v1/collections/{name}");
    // A collection from before account authentication still belongs to the company.
    fixture.store.create_collection(&name, 16).await.unwrap();
    for (token, scope, text) in [
        (&alice, PERSONAL, "Alice private document"),
        (&bob, PERSONAL, "Bob private document"),
        (&alice, ENGINEERING, "Engineering document"),
        (&bob, FINANCE, "Finance document"),
        (&admin, COMPANY, "Company document"),
    ] {
        if scope != COMPANY {
            let created = fixture
                .send(
                    Method::POST,
                    &format!("/v1/collections?{scope}"),
                    Some(token),
                    json!({ "name": name }),
                    StatusCode::CREATED,
                )
                .await;
            assert_eq!(created["name"], name);
        }
        fixture
            .send(
                Method::POST,
                &format!("{collection}/documents?{scope}"),
                Some(token),
                json!({ "doc_id": "same-id", "text": text }),
                StatusCode::OK,
            )
            .await;
    }

    for (token, scope, text) in [
        (&alice, PERSONAL, "Alice private document"),
        (&bob, PERSONAL, "Bob private document"),
        (&bob, ENGINEERING, "Engineering document"),
        (&bob, FINANCE, "Finance document"),
        (&alice, COMPANY, "Company document"),
    ] {
        let hits = fixture
            .send(
                Method::POST,
                &format!("{collection}/search?{scope}"),
                Some(token),
                json!({ "query": text, "top_k": 3 }),
                StatusCode::OK,
            )
            .await;
        assert_eq!(hits["results"].as_array().unwrap().len(), 1);
        assert_eq!(hits["results"][0]["text"], text);
        let docs = fixture
            .send(
                Method::GET,
                &format!("{collection}/documents?{scope}"),
                Some(token),
                Value::Null,
                StatusCode::OK,
            )
            .await;
        assert_eq!(docs["items"].as_array().unwrap().len(), 1);
        let chunks = fixture
            .send(
                Method::GET,
                &format!("{collection}/documents/chunks?doc_id=same-id&{scope}"),
                Some(token),
                Value::Null,
                StatusCode::OK,
            )
            .await;
        assert_eq!(chunks["items"][0]["text"], text);
        let overview = fixture
            .send(
                Method::GET,
                &format!("/api/overview?{scope}"),
                Some(token),
                Value::Null,
                StatusCode::OK,
            )
            .await;
        let visible = overview["collections"].as_array().unwrap();
        assert!(visible
            .iter()
            .any(|item| item["name"] == name && item["points_count"] == 1));
        assert!(visible
            .iter()
            .all(|item| !item["name"].as_str().unwrap().starts_with('_')));
        if scope != COMPANY {
            assert_eq!(visible.len(), 1);
        }
    }

    for (uri, token, expected) in [
        (
            format!("{collection}?{FINANCE}"),
            &alice,
            StatusCode::FORBIDDEN,
        ),
        (
            format!("{collection}?{ENGINEERING}"),
            &admin,
            StatusCode::FORBIDDEN,
        ),
        (
            format!("/admin/api/collections/{name}?{PERSONAL}"),
            &admin,
            StatusCode::NOT_FOUND,
        ),
        (
            format!(
                "/v1/collections/__kb_p_{}_{name}",
                alice_id.replace('-', "")
            ),
            &bob,
            StatusCode::BAD_REQUEST,
        ),
    ] {
        fixture
            .send(Method::GET, &uri, Some(token), Value::Null, expected)
            .await;
    }
    for (method, uri, body) in [
        (
            Method::POST,
            "/v1/collections".into(),
            json!({ "name": name }),
        ),
        (Method::DELETE, collection.clone(), Value::Null),
        (
            Method::POST,
            format!("{collection}/documents"),
            json!({ "text": "denied" }),
        ),
        (
            Method::POST,
            format!("{collection}/documents/upload"),
            Value::Null,
        ),
        (
            Method::DELETE,
            format!("{collection}/documents?doc_id=same-id"),
            Value::Null,
        ),
        (
            Method::POST,
            "/api/collections".into(),
            json!({ "name": name }),
        ),
        (
            Method::DELETE,
            format!("/api/collections/{name}"),
            Value::Null,
        ),
        (
            Method::DELETE,
            format!("/api/collections/{name}/document?doc_id=same-id"),
            Value::Null,
        ),
        (
            Method::POST,
            "/api/pipeline/run".into(),
            json!({ "collection": name, "text": "denied" }),
        ),
    ] {
        fixture
            .send(method, &uri, Some(&alice), body, StatusCode::FORBIDDEN)
            .await;
    }

    // A different department member can write documents, but pipeline logs belong to the submitter.
    let job = fixture
        .send(
            Method::POST,
            &format!("/api/pipeline/run?{ENGINEERING}"),
            Some(&bob),
            json!({ "collection": name, "text": "Shared update by Bob", "doc_id": "same-id" }),
            StatusCode::ACCEPTED,
        )
        .await;
    let job = format!("/api/pipeline/jobs/{}", job["job_id"].as_str().unwrap());
    for (token, scope) in [(&alice, ENGINEERING), (&bob, PERSONAL)] {
        fixture
            .send(
                Method::GET,
                &format!("{job}?{scope}"),
                Some(token),
                Value::Null,
                StatusCode::NOT_FOUND,
            )
            .await;
    }
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let job = fixture
                .send(
                    Method::GET,
                    &format!("{job}?{ENGINEERING}"),
                    Some(&bob),
                    Value::Null,
                    StatusCode::OK,
                )
                .await;
            match job["status"].as_str() {
                Some("succeeded") => break,
                Some("failed") => panic!("ingest failed: {job}"),
                _ => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
    })
    .await
    .unwrap();
    let detail = fixture
        .send(
            Method::GET,
            &format!("/api/collections/{name}/document?doc_id=same-id&{ENGINEERING}"),
            Some(&alice),
            Value::Null,
            StatusCode::OK,
        )
        .await;
    assert_eq!(detail["collection"], name);
    assert_eq!(detail["chunks"][0]["text"], "Shared update by Bob");

    fixture
        .send(
            Method::PATCH,
            &format!("/admin/api/users/{bob_id}"),
            Some(&admin),
            json!({ "departments": ["finance"] }),
            StatusCode::OK,
        )
        .await;
    for uri in [
        format!("{collection}?{ENGINEERING}"),
        format!("{job}?{ENGINEERING}"),
    ] {
        fixture
            .send(
                Method::GET,
                &uri,
                Some(&bob),
                Value::Null,
                StatusCode::FORBIDDEN,
            )
            .await;
    }

    for (token, scope) in [
        (&alice, PERSONAL),
        (&bob, PERSONAL),
        (&alice, ENGINEERING),
        (&bob, FINANCE),
        (&admin, COMPANY),
    ] {
        fixture
            .send(
                Method::DELETE,
                &format!("{collection}?{scope}"),
                Some(token),
                Value::Null,
                StatusCode::NO_CONTENT,
            )
            .await;
    }
}
