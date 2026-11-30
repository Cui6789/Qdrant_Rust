//! Session authentication and administrator account management.

use std::sync::Arc;

use axum::extract::rejection::{JsonRejection, PathRejection};
use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Extension, Json, Router};
use kb_core::error::KbError;
use kb_core::namespace::CollectionScope;
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use super::admin::prevent_cache;
use super::handlers::rejection;
use crate::error::ApiError;
use crate::identity::{
    CreateDepartment, CreateUser, Department, IdentityError, IdentityStore, Principal, Role,
    Session, UpdateUser,
};
use crate::state::HttpState;

const ACCOUNT_BODY_LIMIT: usize = 64 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Login {
    username: String,
    password: String,
}

pub(super) fn auth_routes(identity: Arc<IdentityStore>) -> Router<HttpState> {
    Router::new()
        .route("/me", get(me))
        .route("/logout", post(logout))
        .route_layer(middleware::from_fn_with_state(identity, require_session))
        .route("/login", post(login))
        .layer(DefaultBodyLimit::max(ACCOUNT_BODY_LIMIT))
        .layer(middleware::map_response(prevent_cache))
}

pub(super) fn management_routes() -> Router<HttpState> {
    Router::new()
        .route("/users", get(list_users).post(create_user))
        .route("/users/{id}", patch(update_user))
        .route(
            "/departments",
            get(list_departments).post(create_department),
        )
        .layer(DefaultBodyLimit::max(ACCOUNT_BODY_LIMIT))
}

fn bearer(headers: &HeaderMap) -> Result<&str, IdentityError> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split_once(' '))
        .filter(|(scheme, token)| scheme.eq_ignore_ascii_case("bearer") && !token.is_empty())
        .map(|(_, token)| token)
        .ok_or(IdentityError::Unauthorized)
}

pub(super) async fn require_session(
    State(identity): State<Arc<IdentityStore>>,
    mut request: Request,
    next: Next,
) -> Result<Response, IdentityError> {
    let principal = identity.authenticate(bearer(request.headers())?).await?;
    request.extensions_mut().insert(principal);
    Ok(next.run(request).await)
}

pub(super) async fn require_admin(
    Extension(principal): Extension<Principal>,
    request: Request,
    next: Next,
) -> Result<Response, ApiError> {
    if principal.role != Role::Admin {
        return Err(KbError::Forbidden("administrator access is required".into()).into());
    }
    Ok(next.run(request).await)
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
enum ScopeKind {
    Personal,
    Department,
    #[default]
    Company,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ScopeQuery {
    scope: ScopeKind,
    department: Option<String>,
}

impl ScopeQuery {
    fn resolve(self, principal: &Principal) -> Result<CollectionScope, KbError> {
        if !matches!(self.scope, ScopeKind::Department) && self.department.is_some() {
            return Err(KbError::Validation(
                "department can only be set for the department scope".into(),
            ));
        }
        match self.scope {
            ScopeKind::Personal => Ok(CollectionScope::personal(principal.id)),
            ScopeKind::Company => Ok(CollectionScope::company(principal.role == Role::Admin)),
            ScopeKind::Department => {
                let slug = self
                    .department
                    .filter(|slug| !slug.is_empty())
                    .ok_or_else(|| {
                        KbError::Validation(
                            "department is required for the department scope".into(),
                        )
                    })?;
                let department = principal
                    .departments
                    .iter()
                    .find(|department| department.slug == slug)
                    .ok_or_else(|| {
                        KbError::Forbidden("department membership is required".into())
                    })?;
                Ok(CollectionScope::department(department.id))
            }
        }
    }
}

pub(super) async fn attach_scope(
    Extension(principal): Extension<Principal>,
    mut request: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let Query(query) = Query::<ScopeQuery>::try_from_uri(request.uri()).map_err(rejection)?;
    let scope = query.resolve(&principal)?;
    request.extensions_mut().insert(scope.clone());
    request
        .extensions_mut()
        .insert(kb_dashboard::AccessContext {
            scope,
            actor_id: principal.id,
        });
    Ok(next.run(request).await)
}

async fn login(
    State(state): State<HttpState>,
    payload: Result<Json<Login>, JsonRejection>,
) -> Result<Json<Session>, AccountInputError> {
    let Json(input) = payload.map_err(account_payload_error)?;
    Ok(Json(
        state
            .identity
            .login(&input.username, &input.password)
            .await?,
    ))
}

async fn me(Extension(principal): Extension<Principal>) -> Json<Principal> {
    Json(principal)
}

async fn logout(
    State(state): State<HttpState>,
    headers: HeaderMap,
) -> Result<StatusCode, IdentityError> {
    state.identity.logout(bearer(&headers)?).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn list_users(
    State(state): State<HttpState>,
) -> Result<Json<serde_json::Value>, IdentityError> {
    Ok(Json(json!({ "users": state.identity.list_users().await? })))
}

async fn create_user(
    State(state): State<HttpState>,
    payload: Result<Json<CreateUser>, JsonRejection>,
) -> Result<(StatusCode, Json<Principal>), AccountInputError> {
    let Json(input) = payload.map_err(account_payload_error)?;
    let user = state.identity.create_user(input).await?;
    Ok((StatusCode::CREATED, Json(user)))
}

async fn update_user(
    State(state): State<HttpState>,
    path: Result<Path<Uuid>, PathRejection>,
    payload: Result<Json<UpdateUser>, JsonRejection>,
) -> Result<Json<Principal>, AccountInputError> {
    let Path(id) = path.map_err(|_| IdentityError::Validation("invalid user ID".into()))?;
    let Json(input) = payload.map_err(account_payload_error)?;
    Ok(Json(state.identity.update_user(id, input).await?))
}

async fn list_departments(
    State(state): State<HttpState>,
) -> Result<Json<serde_json::Value>, IdentityError> {
    Ok(Json(
        json!({ "departments": state.identity.list_departments().await? }),
    ))
}

async fn create_department(
    State(state): State<HttpState>,
    payload: Result<Json<CreateDepartment>, JsonRejection>,
) -> Result<(StatusCode, Json<Department>), AccountInputError> {
    let Json(input) = payload.map_err(account_payload_error)?;
    let department = state.identity.create_department(input).await?;
    Ok((StatusCode::CREATED, Json(department)))
}

enum AccountInputError {
    Identity(IdentityError),
    TooLarge,
}

impl From<IdentityError> for AccountInputError {
    fn from(error: IdentityError) -> Self {
        Self::Identity(error)
    }
}

impl IntoResponse for AccountInputError {
    fn into_response(self) -> Response {
        match self {
            Self::Identity(error) => error.into_response(),
            Self::TooLarge => StatusCode::PAYLOAD_TOO_LARGE.into_response(),
        }
    }
}

fn account_payload_error(error: JsonRejection) -> AccountInputError {
    if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
        return AccountInputError::TooLarge;
    }
    IdentityError::Validation("invalid account payload".into()).into()
}

impl IntoResponse for IdentityError {
    fn into_response(self) -> Response {
        let (status, code, message) = match self {
            Self::Unauthorized => (
                StatusCode::UNAUTHORIZED,
                "UNAUTHORIZED",
                "invalid credentials or expired session".into(),
            ),
            Self::Validation(message) => (StatusCode::BAD_REQUEST, "VALIDATION_ERROR", message),
            Self::Conflict(message) => (StatusCode::CONFLICT, "CONFLICT", message),
            Self::NotFound(message) => (StatusCode::NOT_FOUND, "NOT_FOUND", message),
            Self::TooManyRequests => (
                StatusCode::TOO_MANY_REQUESTS,
                "TOO_MANY_REQUESTS",
                "too many login attempts; try again shortly".into(),
            ),
            Self::Internal => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "INTERNAL",
                "identity service unavailable".into(),
            ),
        };
        let mut response = (
            status,
            Json(json!({"error": {"code": code, "message": message}})),
        )
            .into_response();
        if status == StatusCode::UNAUTHORIZED {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        response
    }
}
