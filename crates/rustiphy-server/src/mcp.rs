//! MCP over HTTP. Each request is authorized on its own and carries the view
//! its key may see; there is no session to hijack or to outlive a revocation.

use std::sync::Arc;

use axum::http::request::Parts;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig,
};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler};
use serde_json::json;

use crate::App;
use crate::tenant::Usage;
use crate::tools::RustiphyMcp;
use crate::views::SharedView;

pub type McpService = StreamableHttpService<Gateway, NeverSessionManager>;

/// Put in the request by the route once the key is accepted.
#[derive(Clone)]
pub struct Call {
    pub org: String,
    pub key_id: String,
    pub view: SharedView,
}

/// Hands each call to the shared tools with the view of its key.
pub struct Gateway {
    app: Arc<App>,
}

pub fn service(app: &Arc<App>) -> McpService {
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        // Host checks protect servers that trust their callers; here every request needs a key.
        .disable_allowed_hosts()
        .with_max_request_body_bytes(app.config.max_mcp_request_bytes)
        .with_cancellation_token(app.stop.child_token());
    let app = app.clone();
    StreamableHttpService::new(
        move || Ok(Gateway { app: app.clone() }),
        Arc::new(NeverSessionManager::default()),
        config,
    )
}

impl ServerHandler for Gateway {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("rustiphy", env!("CARGO_PKG_VERSION")))
            .with_instructions(
                "Code graph of a workspace of several repositories, updated on push. Start with \
                 get_architecture_map, locate code with search_symbols, read it with \
                 get_symbol_source, get_context_slice or get_file_skeleton, and run find_callers \
                 before changing a signature. For plain text use search_code, list_files and \
                 read_slice. Paths read repo:path, ids repo:path::symbol, HTTP routes \
                 repo:path::GET /x.",
            )
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items(RustiphyMcp::tools()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let call = context
            .extensions
            .get::<Parts>()
            .and_then(|p| p.extensions.get::<Call>())
            .cloned()
            .ok_or_else(|| {
                McpError::internal_error("the request carries no authorization", None)
            })?;
        let tool = request.name.clone();
        let whole_files = {
            let view = call.view.read().unwrap_or_else(|e| e.into_inner());
            request
                .arguments
                .as_ref()
                .map_or(0, |a| view.named_file_tokens(a))
        };
        let answer = RustiphyMcp::new(call.view)
            .call_tool(request, context)
            .await?;
        let (bytes, is_error) = match &answer {
            CallToolResponse::Complete(r) => (
                serde_json::to_string(r).map_or(0, |s| s.len()),
                r.is_error == Some(true),
            ),
            _ => (0, false),
        };
        let too_large = bytes > self.app.config.max_mcp_response_bytes;
        let saved = if is_error || too_large {
            0
        } else {
            whole_files.saturating_sub(bytes as u64 / 4)
        };
        self.app.count(
            &call.org,
            Usage {
                mcp_calls: 1,
                tokens_saved: saved,
            },
        );
        crate::log(
            "mcp",
            json!({ "org": call.org, "key": call.key_id, "tool": tool, "bytes": bytes, "ok": !is_error }),
        );
        if too_large {
            let text = "the answer is larger than this server allows; ask for less";
            return Ok(CallToolResult::error(vec![ContentBlock::text(text)]).into());
        }
        Ok(answer)
    }
}
