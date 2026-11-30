//! Router assembly, authentication and common middleware.

use std::{sync::Arc, time::Duration};

use axum::extract::{DefaultBodyLimit, MatchedPath, Request};
use axum::http::StatusCode;
use axum::middleware;
use axum::response::Redirect;
use axum::routing::{delete, get, patch, post};
use axum::Router;
use tower_http::timeout::TimeoutLayer;
use tower_http::trace::{DefaultOnResponse, TraceLayer};
use tracing::Level;

use crate::api::{accounts, admin, handlers, upload};
use crate::error::rewrite_status_envelopes;
use crate::identity::IdentityStore;
use crate::management::Management;
use crate::state::{AppState, HttpState};

const SETTINGS_WRITE_TIMEOUT: Duration = Duration::from_secs(1800);

/// Builds the authenticated application with a fixed model configuration.
pub fn build_router(state: AppState, identity: Arc<IdentityStore>) -> Router {
    build(HttpState::new(state, None, identity))
}

/// Enables provider management and uses the configured service snapshots.
pub fn build_managed_router(
    state: AppState,
    management: Arc<Management>,
    identity: Arc<IdentityStore>,
) -> Router {
    build(HttpState::new(state, Some(management), identity))
}

/// Protects every workbench API route with the same account and scope rules.
pub fn build_workbench_api(state: kb_dashboard::AppState, identity: Arc<IdentityStore>) -> Router {
    kb_dashboard::build_api(state)
        .layer(middleware::from_fn(accounts::attach_scope))
        .layer(middleware::from_fn_with_state(
            identity,
            accounts::require_session,
        ))
        .layer(middleware::map_response(admin::prevent_cache))
}

fn build(state: HttpState) -> Router {
    let max_body_bytes = state.max_body_bytes;
    let timeout = state.request_timeout;
    let upload_timeout = state
        .management()
        .map_or(timeout, |manager| manager.upload_timeout());
    let v1 = collection_routes(timeout, upload_timeout)
        .route_layer(middleware::from_fn(accounts::attach_scope))
        .route(
            "/health",
            get(handlers::health).layer(request_timeout(timeout)),
        )
        .route_layer(middleware::from_fn_with_state(
            state.identity.clone(),
            accounts::require_session,
        ))
        .layer(middleware::map_response(admin::prevent_cache));
    let management = collection_routes(timeout, upload_timeout)
        .route_layer(middleware::from_fn(accounts::attach_scope))
        .merge(accounts::management_routes().layer(request_timeout(timeout)));
    let management = if state.management().is_some() {
        management.merge(settings_routes(timeout, upload_timeout))
    } else {
        management
    }
    .route_layer(middleware::from_fn(accounts::require_admin))
    .route_layer(middleware::from_fn_with_state(
        state.identity.clone(),
        accounts::require_session,
    ))
    .layer(middleware::map_response(admin::prevent_cache));

    let router = Router::new()
        .route(
            "/health",
            get(handlers::readiness).layer(request_timeout(timeout)),
        )
        .route("/admin", get(|| async { Redirect::permanent("/admin/") }))
        .route("/admin/", get(admin::index))
        .route("/admin/admin.css", get(admin::stylesheet))
        .route("/admin/admin.js", get(admin::javascript))
        .nest("/admin/api", management)
        .nest(
            "/auth",
            accounts::auth_routes(state.identity.clone()).layer(request_timeout(timeout)),
        )
        .nest("/v1", v1)
        .with_state(state);

    with_observability(router, max_body_bytes)
}

fn settings_routes(timeout: Duration, upload_timeout: Duration) -> Router<HttpState> {
    Router::new()
        .route(
            "/settings",
            get(admin::get_settings)
                .layer(request_timeout(timeout))
                .merge(
                    patch(admin::patch_settings)
                        .layer(request_timeout(timeout.max(SETTINGS_WRITE_TIMEOUT))),
                ),
        )
        .route(
            "/settings/embedding",
            delete(admin::reset_embedding)
                .layer(request_timeout(timeout.max(SETTINGS_WRITE_TIMEOUT))),
        )
        .route(
            "/settings/embedding/probe",
            post(admin::probe_embedding).layer(request_timeout(timeout)),
        )
        .route(
            "/settings/rerank/probe",
            post(admin::probe_rerank).layer(request_timeout(timeout)),
        )
        .route(
            "/settings/parsing/probe",
            post(admin::probe_parsing).layer(request_timeout(upload_timeout)),
        )
}

/// Applies the middleware shared by every route, inner to outer:
/// body limit, request timeout, status-envelope rewriting and tracing.
///
/// Public so tests can exercise the timeout and body-limit behavior on a
/// minimal router.
pub fn with_common_layers(router: Router, max_body_bytes: usize, timeout: Duration) -> Router {
    with_observability(router.layer(request_timeout(timeout)), max_body_bytes)
}

fn request_timeout(timeout: Duration) -> TimeoutLayer {
    TimeoutLayer::with_status_code(StatusCode::REQUEST_TIMEOUT, timeout)
}

fn with_observability(router: Router, max_body_bytes: usize) -> Router {
    router
        .layer(DefaultBodyLimit::max(max_body_bytes))
        .layer(middleware::map_response(rewrite_status_envelopes))
        .layer(
            TraceLayer::new_for_http()
                .make_span_with(|request: &Request| {
                    let route = request
                        .extensions()
                        .get::<MatchedPath>()
                        .map(MatchedPath::as_str);
                    tracing::info_span!("request", method = %request.method(), route)
                })
                .on_response(DefaultOnResponse::new().level(Level::INFO)),
        )
}

/// The public and management APIs share the same scoped collection handlers.
fn collection_routes(timeout: Duration, upload_timeout: Duration) -> Router<HttpState> {
    Router::<HttpState>::new()
        .route(
            "/collections",
            get(handlers::list_collections).post(handlers::create_collection),
        )
        .route(
            "/collections/{name}",
            get(handlers::get_collection).delete(handlers::delete_collection),
        )
        .route(
            "/collections/{name}/documents",
            get(admin::list_documents)
                .post(handlers::ingest_document)
                .delete(handlers::delete_document),
        )
        .route(
            "/collections/{name}/documents/chunks",
            get(admin::document_chunks),
        )
        .route("/collections/{name}/search", post(handlers::search))
        .route_layer(request_timeout(timeout))
        .route(
            "/collections/{name}/documents/upload",
            post(upload::upload_document).layer(request_timeout(upload_timeout)),
        )
}
