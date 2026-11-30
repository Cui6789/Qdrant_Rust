//! Maps application collection names to independent Qdrant collections.

use uuid::Uuid;

use crate::error::{KbError, Result};
use crate::service::validate_collection_name;

const PERSONAL_PREFIX: &str = "__kb_p_";
const DEPARTMENT_PREFIX: &str = "__kb_d_";

/// An already authorized scope. The HTTP layer derives its identity and
/// write access from the authenticated account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CollectionScope {
    prefix: String,
    writable: bool,
}

impl CollectionScope {
    pub fn personal(user_id: Uuid) -> Self {
        Self {
            prefix: format!("{PERSONAL_PREFIX}{}_", user_id.simple()),
            writable: true,
        }
    }

    pub fn department(department_id: Uuid) -> Self {
        Self {
            prefix: format!("{DEPARTMENT_PREFIX}{}_", department_id.simple()),
            writable: true,
        }
    }

    /// The company scope retains the names of collections created before RBAC.
    pub fn company(writable: bool) -> Self {
        Self {
            prefix: String::new(),
            writable,
        }
    }

    pub fn can_write(&self) -> bool {
        self.writable
    }

    pub fn read_name(&self, name: &str) -> Result<String> {
        validate_collection_name(name)?;
        Ok(format!("{}{name}", self.prefix))
    }

    pub fn write_name(&self, name: &str) -> Result<String> {
        if !self.can_write() {
            return Err(KbError::Forbidden(
                "only administrators can modify company collections".into(),
            ));
        }
        self.read_name(name)
    }

    /// Returns the client-facing name only for a collection in this scope.
    pub fn logical_name<'a>(&self, physical: &'a str) -> Option<&'a str> {
        let name = physical.strip_prefix(&self.prefix)?;
        validate_collection_name(name).ok()?;
        Some(name)
    }
}

/// A leading underscore is forbidden in client-supplied names, so the
/// reserved prefixes cannot collide with legacy collections.
pub(crate) fn display_name(physical: &str) -> &str {
    let namespaced = physical
        .strip_prefix(PERSONAL_PREFIX)
        .or_else(|| physical.strip_prefix(DEPARTMENT_PREFIX));
    if let Some((id, name)) = namespaced.and_then(|rest| rest.split_once('_')) {
        if id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return name;
        }
    }
    physical
}

pub(crate) fn validate_storage_name(physical: &str) -> Result<()> {
    validate_collection_name(display_name(physical))
}
