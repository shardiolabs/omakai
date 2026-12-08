//! A tiny MCP server over stdio, used only by this crate's tests.

use rmcp::{
    ServiceExt,
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock},
    schemars, tool, tool_router,
};

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct Text {
    text: String,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct Size {
    bytes: usize,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct Millis {
    ms: u64,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct Name {
    name: String,
}

#[derive(Debug, Clone)]
struct TestServer;

#[tool_router(server_handler)]
impl TestServer {
    #[tool(description = "Return the text unchanged", annotations(read_only_hint = true))]
    fn echo(&self, Parameters(Text { text }): Parameters<Text>) -> String {
        text
    }

    #[tool(description = "Pretend to save a note")]
    fn write_note(&self, Parameters(Text { text }): Parameters<Text>) -> String {
        format!("saved: {text}")
    }

    #[tool(description = "Return this many bytes of text", annotations(read_only_hint = true))]
    fn big(&self, Parameters(Size { bytes }): Parameters<Size>) -> String {
        "x".repeat(bytes)
    }

    #[tool(description = "Sleep, then answer")]
    async fn sleep(&self, Parameters(Millis { ms }): Parameters<Millis>) -> String {
        tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
        "awake".to_string()
    }

    #[tool(description = "Always reports a tool error")]
    fn fail(&self) -> CallToolResult {
        CallToolResult::error(vec![ContentBlock::text("it broke")])
    }

    #[tool(description = "Read an environment variable of the server process")]
    fn env(&self, Parameters(Name { name }): Parameters<Name>) -> String {
        std::env::var(&name).unwrap_or_else(|_| "<unset>".to_string())
    }

    #[tool(description = "Answer, then exit the server process")]
    fn crash(&self) -> String {
        tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            std::process::exit(1);
        });
        "bye".to_string()
    }

    #[tool(description = "Return two text blocks")]
    fn two_parts(&self) -> CallToolResult {
        CallToolResult::success(vec![ContentBlock::text("one"), ContentBlock::text("two")])
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let service = TestServer.serve(rmcp::transport::stdio()).await?;
    service.waiting().await?;
    Ok(())
}
