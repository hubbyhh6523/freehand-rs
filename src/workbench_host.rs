//! Host capabilities the workbench needs from the server process.
//!
//! The workbench depends on this port instead of the concrete `server::Hub`;
//! `server.rs` implements it for `Hub` and attaches a weak reference.

use std::path::Path;
use std::sync::Arc;

use serde_json::{Map, Value};

use crate::control::{ApiError, Controller};

pub(crate) trait WorkbenchHost: Send + Sync {
    fn cwd(&self) -> &Path;
    fn busy(&self) -> bool;
    fn build(&self) -> String;
    fn controller(&self, sid: &str) -> Result<Arc<Controller>, ApiError>;
    fn controller_opt(&self, sid: &str) -> Option<Arc<Controller>>;
    fn controllers(&self) -> Vec<Arc<Controller>>;
    fn sidebar_projects(&self) -> Vec<Map<String, Value>>;
    fn listed_sessions(&self) -> Vec<Map<String, Value>>;
    fn row(&self, info: &Map<String, Value>) -> Map<String, Value>;
    fn credentials(&self) -> Vec<Map<String, Value>>;
    fn list_project(&self, raw: &Value, listed: bool) -> Result<String, ApiError>;
}
