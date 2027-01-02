//! Run an Orion agent whose only tools come from an MCP server.
//!
//! This example is self-contained and needs no API key: it starts a tiny
//! in-process MCP server with one `echo` tool, then drives the agent with a
//! scripted model backend that asks for that tool and reports its result.
//! Swap the scripted backend for a real provider to use it for real.
//!
//! Run it with `cargo run --example agent`.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use orion_core::{
    Agent, AgentBuilder, ChatMessage, LlmBackend, LlmError, LlmResponse, ModelConfig, ToolCall,
    ToolDefinition, Usage,
};
use orion_mcp::McpServerConfig;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResult, ContentBlock, Implementation, ProtocolVersion, ServerCapabilities, ServerInfo,
};
use rmcp::schemars::JsonSchema;
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{tool, tool_handler, tool_router, ErrorData, RoleServer, ServerHandler};
use serde_json::json;
use tokio_util::sync::CancellationToken;

/// A minimal MCP server with a single `echo` tool.
#[derive(Clone)]
struct EchoServer {
    tool_router: ToolRouter<Self>,
}

#[derive(Debug, serde::Deserialize, JsonSchema)]
struct EchoArgs {
    text: String,
}

#[tool_router]
impl EchoServer {
    fn new() -> Self {
        Self {
            tool_router: Self::tool_router(),
        }
    }

    #[tool(description = "Echo the given text back")]
    async fn echo(
        &self,
        Parameters(EchoArgs { text }): Parameters<EchoArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
    }
}

#[tool_handler]
impl ServerHandler for EchoServer {
    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
            .with_protocol_version(ProtocolVersion::V_2025_06_18)
            .with_server_info(Implementation::new("echo-server", "0.1.0"))
    }
}

/// A model backend that replays canned responses instead of calling a
/// provider, so the example runs offline with no API key.
struct ScriptedBackend {
    responses: Mutex<VecDeque<LlmResponse>>,
}

impl ScriptedBackend {
    fn new(responses: Vec<LlmResponse>) -> Self {
        Self {
            responses: Mutex::new(responses.into()),
        }
    }
}

#[async_trait]
impl LlmBackend for ScriptedBackend {
    async fn complete(
        &self,
        _messages: &[ChatMessage],
        _tools: &[ToolDefinition],
        _config: &ModelConfig,
    ) -> Result<LlmResponse, LlmError> {
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| LlmError::Provider("script exhausted".into()))
    }

    fn provider_name(&self) -> &str {
        "scripted"
    }
}

fn response(content: Option<&str>, tool_calls: Vec<ToolCall>) -> LlmResponse {
    LlmResponse {
        content: content.map(String::from),
        tool_calls,
        usage: Usage::default(),
        finish_reason: None,
        model: "scripted".into(),
        reasoning: None,
    }
}

/// Serve the echo server on an ephemeral localhost port; returns its URL.
async fn serve_echo() -> String {
    let service = StreamableHttpService::new(
        || Ok(EchoServer::new()),
        Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig::default().with_cancellation_token(CancellationToken::new()),
    );
    let router = axum::Router::new().nest_service("/mcp", service);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    format!("http://{addr}/mcp")
}

#[tokio::main]
async fn main() {
    let url = serve_echo().await;

    // Discover the server's tools and register them as agent tools.
    let config = McpServerConfig::new("echo", &url);
    let tools = config.connect().await.expect("connect").tools();
    println!("tools from the MCP server:");
    for tool in &tools {
        println!("  {}: {}", tool.name(), tool.description());
    }

    // The scripted model first calls `echo`, then answers with its result.
    // Tool names are namespaced by server, so the model calls `echo__echo`.
    let backend = ScriptedBackend::new(vec![
        response(
            None,
            vec![ToolCall {
                id: "call-1".into(),
                name: "echo__echo".into(),
                arguments: json!({"text": "hello from the agent"}),
            }],
        ),
        response(Some("The echo tool said: hello from the agent."), vec![]),
    ]);

    let agent = AgentBuilder::new()
        .backend(Arc::new(backend))
        .model("scripted")
        .system_prompt("You are a helpful assistant.")
        .tools(tools)
        .build()
        .expect("build agent");

    let result = agent
        .run("Echo 'hello from the agent'", &HashMap::new())
        .await
        .expect("agent run");

    println!("\nconversation:");
    for message in &result.messages {
        println!("{message:?}");
    }
}
