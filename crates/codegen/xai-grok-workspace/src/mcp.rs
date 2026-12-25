//! Disabled workspace MCP bridge stub (`xai-computer-hub-mcp-adapter` and hub stack removed).

#![allow(dead_code, unused_variables)]

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::BindMcpConfig;
use crate::error::WorkspaceResult;
use crate::session::WorkspaceSession;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceMcpServerStatus {
    pub name: String,
    pub connected: bool,
    pub tool_count: usize,
    pub error: Option<String>,
}

pub(crate) struct WorkspaceMcpManager;

impl WorkspaceMcpManager {
    pub(crate) fn new() -> Self {
        Self
    }

    pub(crate) async fn bind_session(
        &self,
        _session: &Arc<WorkspaceSession>,
        _config: &BindMcpConfig,
    ) -> WorkspaceResult<Vec<WorkspaceMcpServerStatus>> {
        Ok(Vec::new())
    }

    pub(crate) async fn unbind_session(&self, _session_id: &str) {}

    pub(crate) fn statuses(&self) -> HashMap<String, WorkspaceMcpServerStatus> {
        HashMap::new()
    }

    pub(crate) async fn call_tool(
        &self,
        _session_id: &str,
        _tool_name: &str,
        _args: Value,
        _timeout: Option<Duration>,
    ) -> WorkspaceResult<Value> {
        Err(crate::error::WorkspaceError::HubError(
            "MCP is disabled in this build".into(),
        ))
    }
}
