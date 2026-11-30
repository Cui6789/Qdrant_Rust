//! Typed client for the dashboard API.
//!
//! [`DashboardApp`](crate::DashboardApp) provides an authenticated, scoped
//! [`ApiClient`] through Yew context. A section used on its own falls back to
//! [`ApiClient::default`], preserving the same-origin behavior and recovering
//! the shared `kb.session` bearer token when one is available.

use gloo_net::http::{Request, Response};
use kb_dashboard_types::*;
use serde::de::DeserializeOwned;
use serde::Serialize;
use yew::Callback;

use crate::auth::{read_session_token, LoginResponse, Principal, Scope};

/// A user-presentable API failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiError {
    pub code: String,
    pub message: String,
    pub status: Option<u16>,
}

impl ApiError {
    fn network(message: impl Into<String>) -> Self {
        Self {
            code: "NETWORK".to_string(),
            message: message.into(),
            status: None,
        }
    }

    pub fn is_unauthorized(&self) -> bool {
        self.status == Some(401) || self.code == "UNAUTHORIZED"
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.message)
    }
}

/// Base URL of the dashboard API, including its `/api` suffix.
///
/// The default client uses the current origin, including during `trunk serve`
/// where Trunk proxies `/api` to the workbench listener.
#[derive(Debug, Clone, PartialEq)]
pub struct ApiClient {
    base_url: String,
    token: Option<String>,
    scope: Scope,
    on_unauthorized: Option<Callback<String>>,
}

impl Default for ApiClient {
    fn default() -> Self {
        Self {
            base_url: "/api".to_string(),
            token: read_session_token(),
            scope: Scope::Personal,
            on_unauthorized: None,
        }
    }
}

impl ApiClient {
    /// Creates a client for an explicit API root such as
    /// `http://127.0.0.1:8090/api`. A trailing slash is ignored.
    pub fn new(base_url: impl Into<String>) -> Self {
        let trimmed = base_url.into().trim().trim_end_matches('/').to_string();
        if trimmed.is_empty() {
            return Self::default();
        }
        Self {
            base_url: trimmed,
            token: read_session_token(),
            scope: Scope::Personal,
            on_unauthorized: None,
        }
    }

    /// Returns the configured API root, including `/api`.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Adds or replaces the bearer token. The auth endpoints use this before
    /// restoring or revoking a session.
    pub fn with_token(mut self, token: impl Into<String>) -> Self {
        self.token = Some(token.into());
        self
    }

    /// Applies the selected scope and a callback fired when an authenticated
    /// request receives HTTP 401.
    pub fn with_session(
        mut self,
        token: impl Into<String>,
        scope: Scope,
        on_unauthorized: Callback<String>,
    ) -> Self {
        self.token = Some(token.into());
        self.scope = scope;
        self.on_unauthorized = Some(on_unauthorized);
        self
    }

    pub fn scope(&self) -> &Scope {
        &self.scope
    }

    fn api_url(&self, path: &str) -> String {
        let mut url = format!("{}{}", self.base_url, path);
        url.push(if url.contains('?') { '&' } else { '?' });
        url.push_str("scope=");
        url.push_str(&encode(self.scope.scope_param()));
        if let Some(slug) = self.scope.department_slug() {
            url.push_str("&department=");
            url.push_str(&encode(slug));
        }
        url
    }

    fn auth_url(&self, path: &str) -> String {
        let root = self.base_url.trim_end_matches('/');
        let root = root.strip_suffix("/api").unwrap_or(root);
        format!("{root}/auth{path}")
    }

    fn authorization_header(&self) -> Option<String> {
        self.token
            .as_deref()
            .filter(|token| !token.is_empty())
            .map(|token| format!("Bearer {token}"))
    }

    fn add_authorization(
        &self,
        mut request: gloo_net::http::RequestBuilder,
    ) -> gloo_net::http::RequestBuilder {
        if let Some(header) = self.authorization_header() {
            request = request.header("Authorization", &header);
        }
        request
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, ApiError> {
        let request = self.add_authorization(Request::get(&self.api_url(path)));
        let response = request
            .send()
            .await
            .map_err(|error| ApiError::network(format!("网络请求失败：{error}")))?;
        self.parse(response, true).await
    }

    async fn post<B: Serialize, T: DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T, ApiError> {
        let request = self.add_authorization(Request::post(&self.api_url(path)));
        let request = request
            .json(body)
            .map_err(|error| ApiError::network(format!("构造请求失败：{error}")))?;
        let response = request
            .send()
            .await
            .map_err(|error| ApiError::network(format!("网络请求失败：{error}")))?;
        self.parse(response, true).await
    }

    async fn delete<T: DeserializeOwned>(&self, path: &str) -> Result<T, ApiError> {
        let request = self.add_authorization(Request::delete(&self.api_url(path)));
        let response = request
            .send()
            .await
            .map_err(|error| ApiError::network(format!("网络请求失败：{error}")))?;
        self.parse(response, true).await
    }

    /// `POST /auth/login`.
    pub async fn login(&self, username: &str, password: &str) -> Result<LoginResponse, ApiError> {
        let body = LoginRequest { username, password };
        let request = Request::post(&self.auth_url("/login"))
            .json(&body)
            .map_err(|error| ApiError::network(format!("构造请求失败：{error}")))?;
        let response = request
            .send()
            .await
            .map_err(|error| ApiError::network(format!("网络请求失败：{error}")))?;
        self.parse(response, false).await
    }

    /// `GET /auth/me`.
    pub async fn me(&self) -> Result<Principal, ApiError> {
        let request = self.add_authorization(Request::get(&self.auth_url("/me")));
        let response = request
            .send()
            .await
            .map_err(|error| ApiError::network(format!("网络请求失败：{error}")))?;
        self.parse(response, false).await
    }

    /// `POST /auth/logout`. The server returns 204 on success.
    pub async fn logout(&self) -> Result<(), ApiError> {
        let request = self.add_authorization(Request::post(&self.auth_url("/logout")));
        let response = request
            .send()
            .await
            .map_err(|error| ApiError::network(format!("网络请求失败：{error}")))?;
        if response.ok() {
            return Ok(());
        }
        Err(self.parse_error(response, false).await)
    }

    /// `GET /api/overview`.
    pub async fn overview(&self) -> Result<OverviewResponse, ApiError> {
        self.get("/overview").await
    }

    /// `GET /api/collections/{collection}/documents`.
    pub async fn documents(
        &self,
        collection: &str,
        query: Option<&str>,
        limit: u32,
    ) -> Result<DocumentListResponse, ApiError> {
        let mut path = format!(
            "/collections/{}/documents?limit={}",
            encode(collection),
            limit
        );
        if let Some(query) = query.filter(|value| !value.trim().is_empty()) {
            path.push_str("&q=");
            path.push_str(&encode(query.trim()));
        }
        self.get(&path).await
    }

    /// `GET /api/collections/{collection}/document`.
    pub async fn document_detail(
        &self,
        collection: &str,
        doc_id: &str,
    ) -> Result<DocumentDetailResponse, ApiError> {
        self.get(&format!(
            "/collections/{}/document?doc_id={}",
            encode(collection),
            encode(doc_id)
        ))
        .await
    }

    /// `DELETE /api/collections/{collection}/document`.
    pub async fn delete_document(
        &self,
        collection: &str,
        doc_id: &str,
    ) -> Result<DeleteDocumentResponse, ApiError> {
        self.delete(&format!(
            "/collections/{}/document?doc_id={}",
            encode(collection),
            encode(doc_id)
        ))
        .await
    }

    /// `POST /api/collections/{collection}/search`.
    pub async fn search(
        &self,
        collection: &str,
        query: &str,
        top_k: usize,
    ) -> Result<SearchResponse, ApiError> {
        self.post(
            &format!("/collections/{}/search", encode(collection)),
            &SearchRequest {
                query: query.to_string(),
                top_k: Some(top_k),
                score_threshold: None,
            },
        )
        .await
    }

    /// `POST /api/pipeline/run`.
    pub async fn start_pipeline(
        &self,
        request: &PipelineRequest,
    ) -> Result<PipelineStartResponse, ApiError> {
        self.post("/pipeline/run", request).await
    }

    /// `GET /api/pipeline/jobs/{id}`.
    pub async fn pipeline_job(&self, id: &str) -> Result<PipelineJob, ApiError> {
        self.get(&format!("/pipeline/jobs/{}", encode(id))).await
    }

    async fn parse<T: DeserializeOwned>(
        &self,
        response: Response,
        notify_unauthorized: bool,
    ) -> Result<T, ApiError> {
        if response.ok() {
            return response
                .json::<T>()
                .await
                .map_err(|error| ApiError::network(format!("解析响应失败：{error}")));
        }
        Err(self.parse_error(response, notify_unauthorized).await)
    }

    async fn parse_error(&self, response: Response, notify_unauthorized: bool) -> ApiError {
        let status = response.status();
        if notify_unauthorized && status == 401 {
            if let (Some(token), Some(callback)) = (&self.token, &self.on_unauthorized) {
                callback.emit(token.clone());
            }
        }
        let text = response.text().await.unwrap_or_default();
        if let Ok(body) = serde_json::from_str::<ApiErrorBody>(&text) {
            return ApiError {
                code: body.error.code,
                message: body.error.message,
                status: Some(status),
            };
        }
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
            let message = value
                .pointer("/error/message")
                .and_then(serde_json::Value::as_str)
                .or_else(|| value.get("message").and_then(serde_json::Value::as_str))
                .or_else(|| value.get("detail").and_then(serde_json::Value::as_str))
                .filter(|message| !message.trim().is_empty());
            let code = value
                .pointer("/error/code")
                .and_then(serde_json::Value::as_str)
                .filter(|code| !code.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("HTTP_{status}"));
            if let Some(message) = message {
                return ApiError {
                    code,
                    message: message.to_string(),
                    status: Some(status),
                };
            }
        }
        ApiError {
            code: format!("HTTP_{status}"),
            message: if text.trim().is_empty() {
                format!("请求失败（HTTP {status}）")
            } else {
                text
            },
            status: Some(status),
        }
    }
}

#[derive(Serialize)]
struct LoginRequest<'a> {
    username: &'a str,
    password: &'a str,
}

/// URL-encode a path or query component.
fn encode(value: &str) -> String {
    js_sys::encode_uri_component(value)
        .as_string()
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::ApiClient;

    #[test]
    fn account_routes_use_the_auth_prefix_on_the_api_origin() {
        assert_eq!(ApiClient::default().auth_url("/login"), "/auth/login");
        let client = ApiClient::new("http://127.0.0.1:8090/api/");
        assert_eq!(client.auth_url("/me"), "http://127.0.0.1:8090/auth/me");
        assert_eq!(
            client.auth_url("/logout"),
            "http://127.0.0.1:8090/auth/logout"
        );
    }
}
