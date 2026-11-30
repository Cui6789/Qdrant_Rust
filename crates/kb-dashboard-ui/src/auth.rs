//! Local authentication and data-scope types for the dashboard UI.
//!
//! These intentionally mirror the same-origin auth contract instead of adding
//! auth fields to the shared dashboard wire-types crate.

use std::collections::HashSet;

use serde::Deserialize;
use serde_json::Value;

/// Session storage key shared with the `/admin/` console.
pub const SESSION_STORAGE_KEY: &str = "kb.session";

/// The authenticated account returned by `/auth/login` and `/auth/me`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Principal {
    #[serde(default)]
    pub id: Value,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub role: Role,
    #[serde(default = "active_default")]
    pub active: bool,
    #[serde(default)]
    pub departments: Vec<Department>,
}

fn active_default() -> bool {
    true
}

impl Principal {
    /// Rejects malformed or disabled principals before opening a session.
    pub fn is_usable(&self) -> bool {
        !self.id.is_null() && !self.username.trim().is_empty() && self.active
    }

    pub fn is_admin(&self) -> bool {
        self.active && self.role == Role::Admin
    }

    pub fn can_write(&self, scope: &Scope) -> bool {
        self.active && (self.role == Role::Admin || !matches!(scope, Scope::Company))
    }

    pub fn initials(&self) -> String {
        let username = self.username.trim();
        if username.is_empty() {
            "?".to_string()
        } else {
            username.chars().take(1).collect::<String>().to_uppercase()
        }
    }

    pub fn role_label(&self) -> &'static str {
        if self.is_admin() {
            "管理员"
        } else {
            "成员"
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    #[default]
    User,
    Admin,
    #[serde(other)]
    Unknown,
}

impl Role {
    pub fn key(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::User => "user",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Department {
    #[serde(default)]
    pub id: Value,
    #[serde(default)]
    pub slug: String,
    #[serde(default)]
    pub name: String,
}

/// Response body from `POST /auth/login`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct LoginResponse {
    pub token: String,
    #[serde(default)]
    pub expires_in: u64,
    pub user: Principal,
}

/// The data boundary applied to every `/api` request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Scope {
    #[default]
    Personal,
    Department {
        slug: String,
        name: String,
    },
    Company,
}

impl Scope {
    pub fn option_value(&self) -> String {
        match self {
            Self::Personal => "personal".to_string(),
            Self::Department { slug, .. } => format!("department:{slug}"),
            Self::Company => "company".to_string(),
        }
    }

    pub fn key(&self) -> String {
        match self {
            Self::Personal => "personal".to_string(),
            Self::Department { slug, .. } => format!("department:{slug}"),
            Self::Company => "company".to_string(),
        }
    }

    pub fn label(&self) -> String {
        match self {
            Self::Personal => "个人空间".to_string(),
            Self::Department { name, .. } => format!("部门 · {name}"),
            Self::Company => "公司范围".to_string(),
        }
    }

    pub fn short_label(&self) -> String {
        match self {
            Self::Personal => "个人".to_string(),
            Self::Department { name, .. } => name.clone(),
            Self::Company => "公司".to_string(),
        }
    }

    pub fn scope_param(&self) -> &'static str {
        match self {
            Self::Personal => "personal",
            Self::Department { .. } => "department",
            Self::Company => "company",
        }
    }

    pub fn department_slug(&self) -> Option<&str> {
        match self {
            Self::Department { slug, .. } => Some(slug.as_str()),
            _ => None,
        }
    }

    pub fn from_option_value(value: &str, departments: &[Department]) -> Option<Self> {
        if value == "personal" {
            return Some(Self::Personal);
        }
        if value == "company" {
            return Some(Self::Company);
        }
        let slug = value.strip_prefix("department:")?;
        departments
            .iter()
            .find(|department| department.slug == slug && !department.slug.is_empty())
            .map(|department| Self::Department {
                slug: department.slug.clone(),
                name: department.name.clone(),
            })
    }
}

/// The personal scope, every assigned department, then company scope.
pub fn scope_options(principal: &Principal) -> Vec<Scope> {
    let mut options = vec![Scope::Personal];
    let mut seen = HashSet::new();
    for department in &principal.departments {
        let slug = department.slug.trim();
        let name = department.name.trim();
        if slug.is_empty() || name.is_empty() || !seen.insert(slug.to_string()) {
            continue;
        }
        options.push(Scope::Department {
            slug: slug.to_string(),
            name: name.to_string(),
        });
    }
    options.push(Scope::Company);
    options
}

#[cfg(target_arch = "wasm32")]
fn session_storage() -> Option<web_sys::Storage> {
    web_sys::window()?.session_storage().ok().flatten()
}

#[cfg(not(target_arch = "wasm32"))]
fn session_storage() -> Option<web_sys::Storage> {
    None
}

pub fn read_session_token() -> Option<String> {
    session_storage()?
        .get_item(SESSION_STORAGE_KEY)
        .ok()
        .flatten()
        .filter(|token| !token.is_empty())
}

pub fn save_session_token(token: &str) {
    if let Some(storage) = session_storage() {
        let _ = storage.set_item(SESSION_STORAGE_KEY, token);
    }
}

pub fn clear_session_token() {
    if let Some(storage) = session_storage() {
        let _ = storage.remove_item(SESSION_STORAGE_KEY);
    }
}
