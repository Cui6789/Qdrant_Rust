//! HTTP API: routing, handlers and middleware.

mod accounts;
mod admin;
pub mod handlers;
pub mod routes;
mod upload;

pub use routes::{build_managed_router, build_router, build_workbench_api, with_common_layers};
