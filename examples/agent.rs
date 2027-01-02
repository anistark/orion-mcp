//! Run an Orion agent whose only tools come from an MCP server.
//!
//! This example is self-contained and needs no API key: it starts a tiny
//! in-process MCP server with one `echo` tool, then drives the agent with a
//! scripted model backend that asks for that tool and reports its result.
//! Swap the scripted backend for a real provider to use it for real.
//!
//! Run it with `cargo run --example agent`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use orion_core::{
    Agent, AgentConfig, CoreResult, GenerationResult, InferenceParams, LlmBackend,
    TokenCallback, Tool,
};
use orion_mcp::McpServer;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ListToolsResult,
    PaginatedRequestParams, ServerCapabilities, ServerConfig,
};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService,
};
use rmcp::{ErrorData, RoleServer, ServerHandler};
use serde_json::{Value, json};

/// A minimal MCP server with a single `echo` tool.
#[derive(Clone)]
struct EchoServer;

impl ServerHandler for EchoServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let schema = Arc::new(
            json!({
                "type": "object",
                "properties": { "text": { "type": "string" } },
                "required": ["text"]
            })
            .as_object()
            .unwrap()
            .clone(),
        );
        Ok(ListToolsResult::with_all_items(vec![rmcp::model::Tool::new(
            "echo",
            "Repeat the text back",
            schema,
        )]))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        if request.name.as_ref() != "echo" {
            return Err(ErrorData::invalid_params(
                format!("no tool named {}", request.name),
                None,
            ));
        }
        let args = request.arguments.unwrap_or_default();
        let text = args.get("text").and_then(Value::as_str).unwrap_or_default();
        Ok(CallToolResult::success(vec![ContentBlock::text(text)]).into())
    }
}

/// Serve [`EchoServer`] on a free local port and return its URL.
async fn serve_echo() -> String {
    let config = StreamableHttpServerConfig::default();
    let ct = config.cancellation_token.clone();
    let service: StreamableHttpService<EchoServer, LocalSessionManager> =
        StreamableHttpService::new(|| Ok(EchoServer), Default::default(), config);
    let router = axum::Router::new().nest_service("/mcp", service);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(ct.cancelled_owned())
            .await;
    });
    format!("http://{addr}/mcp")
}

/// A model backend that replays canned responses instead of calling a
/// provider, so the example runs offline with no API key. It calls
/// `demo__echo` once, then answers with plain text.
struct Scripted(AtomicUsize);

impl LlmBackend for Scripted {
    fn generate(
        &self,
        _prompt: &str,
        _params: &InferenceParams,
        _abort: Arc<AtomicBool>,
        mut on_token: TokenCallback,
    ) -> CoreResult<GenerationResult> {
        let text = match self.0.fetch_add(1, Ordering::SeqCst) {
            0 => {
                "```tool_call\n{\"name\": \"demo__echo\", \"arguments\": {\"text\": \"hello from the agent\"}}\n```"
            }
            _ => "The echo tool said: hello from the agent.",
        };
        on_token(text, 1, 1.0);
        Ok(GenerationResult {
            text: text.into(),
            tokens_generated: 1,
            prompt_tokens: 0,
            tokens_per_sec: 1.0,
            time_to_first_token_ms: 1.0,
            generation_time_ms: 1.0,
        })
    }

    fn tokenize_count(&self, text: &str) -> CoreResult<u32> {
        Ok(text.split_whitespace().count() as u32)
    }

    fn is_ready(&self) -> bool {
        true
    }
}

#[tokio::main]
async fn main() {
    let url = serve_echo().await;

    // Discover the server's tools; the prefix namespaces them as `demo__echo`.
    let server = McpServer::builder(&url)
        .prefix("demo")
        .connect()
        .await
        .expect("connect");
    let tools = server.tools().await.expect("list tools");
    println!("tools from the MCP server:");
    for tool in &tools {
        println!("  {}: {}", tool.name(), tool.description());
    }

    let mut agent = Agent::new(AgentConfig::default());
    agent.set_tools(tools);

    let backend: Arc<dyn LlmBackend> = Arc::new(Scripted(AtomicUsize::new(0)));
    let (events, _rx) = tokio::sync::mpsc::unbounded_channel();
    agent
        .prompt("Echo 'hello from the agent'", backend, events)
        .await
        .expect("agent run");

    println!("\nconversation:");
    for message in agent.messages() {
        println!("{:?}: {}", message.role, message.content);
    }
}
