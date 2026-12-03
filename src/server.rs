use std::{sync::OnceLock, time::Instant};

use rmcp::{
    ErrorData, RoleServer, ServerHandler,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock as Content,
        Implementation, ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig,
        Tool, ToolAnnotations,
    },
    service::RequestContext,
};
use serde_json::{Value, json};

use crate::{auth, client::SlackClient, config::Config, error::Failure, operations};

#[derive(Clone)]
pub struct SlackServer {
    config: Config,
    client: Result<SlackClient, Failure>,
}

impl SlackServer {
    pub fn new(config: Config) -> Self {
        let client = SlackClient::new(config.clone());
        Self { config, client }
    }

    pub async fn execute(&self, name: &str, args: Value) -> Result<Value, Failure> {
        let started = Instant::now();
        let result = tokio::time::timeout(self.config.request_timeout, self.dispatch(name, args))
            .await
            .unwrap_or_else(|_| {
                Err(Failure::new(
                    "TIMEOUT",
                    "The Slack request exceeded its configured deadline.",
                ))
            })
            .map_err(|error| auth::recover(error, &self.config));

        if self.config.log {
            // Diagnostics only: tool name, duration and error code, never content or secrets.
            let code = result
                .as_ref()
                .err()
                .map_or("ok", |error| error.code.as_str());
            eprintln!(
                "slack-mcp: tool={name} ms={} result={code}",
                started.elapsed().as_millis()
            );
        }
        result
    }

    async fn dispatch(&self, name: &str, args: Value) -> Result<Value, Failure> {
        let client = self.client.as_ref().map_err(Clone::clone)?;
        match name {
            "slack_status" | "slack_get_me" => {
                if !args.as_object().is_some_and(|map| map.is_empty()) {
                    return Err(Failure::new(
                        "INVALID_INPUT",
                        "This tool accepts an empty object.",
                    ));
                }
                let (_, source) = auth::load_credentials(&self.config)?;
                let resp = client.call_form("auth.test", &[]).await?;
                let profile = json!({
                    "user": resp["user"].as_str().unwrap_or_default(),
                    "userId": resp["user_id"].as_str().unwrap_or_default(),
                    "team": resp["team"].as_str().unwrap_or_default(),
                    "teamId": resp["team_id"].as_str().unwrap_or_default(),
                    "url": resp["url"].as_str().unwrap_or_default(),
                    "isEnterpriseInstall": resp["is_enterprise_install"].as_bool().unwrap_or(false),
                });
                if name == "slack_get_me" {
                    return Ok(json!({ "profile": profile }));
                }
                let storage = if source == "environment" {
                    "environment"
                } else {
                    "local-credentials-file-0600"
                };
                Ok(json!({
                    "authenticated": true,
                    "authentication": auth::Authentication::verified(),
                    "profile": profile,
                    "authSource": source,
                    "credentialStorage": storage,
                }))
            }
            _ => operations::execute(client, name, args).await,
        }
    }
}

pub fn tools() -> &'static [Tool] {
    static TOOLS: OnceLock<Vec<Tool>> = OnceLock::new();
    TOOLS.get_or_init(build_tools)
}

fn build_tools() -> Vec<Tool> {
    let mut list = Vec::new();
    for (name, description) in [
        (
            "slack_status",
            "Verify the configured Slack xoxc/xoxd session with auth.test and report workspace and user identity. Follow error.recovery when authentication fails.",
        ),
        (
            "slack_get_me",
            "Get the authenticated Slack user ID, username, team, and workspace URL.",
        ),
    ] {
        let schema = json!({"type":"object","properties":{},"additionalProperties":false})
            .as_object()
            .cloned()
            .unwrap_or_default();
        list.push(
            Tool::new(name, description, schema).with_annotations(
                ToolAnnotations::new()
                    .read_only(true)
                    .destructive(false)
                    .idempotent(true)
                    .open_world(true),
            ),
        );
    }
    list.extend(operations::tools());
    list
}

pub fn outcome(result: Result<Value, Failure>) -> Value {
    match result {
        Ok(mut value) => {
            value["success"] = json!(true);
            value
        }
        Err(error) => json!({ "success": false, "error": error }),
    }
}

impl ServerHandler for SlackServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("slack-mcp", env!("CARGO_PKG_VERSION")))
            .with_instructions(auth::INSTRUCTIONS)
    }

    async fn list_tools(
        &self,
        params: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        if params.and_then(|p| p.cursor).is_some() {
            return Err(ErrorData::invalid_params(
                "Invalid pagination cursor.",
                None,
            ));
        }
        Ok(ListToolsResult::with_all_items(tools().to_vec()))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        tools().iter().find(|tool| tool.name == name).cloned()
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        if self.get_tool(&request.name).is_none() {
            return Err(ErrorData::invalid_params(
                format!("Unknown Slack MCP tool: {}.", request.name),
                Some(json!({ "code": "UNKNOWN_TOOL" })),
            ));
        }
        let args = Value::Object(request.arguments.unwrap_or_default());
        let result = tokio::select! {
            biased;
            _ = context.ct.cancelled() => Err(Failure::new("CANCELLED", "The Slack request was cancelled.")),
            result = self.execute(&request.name, args) => result,
        };
        let failed = result.is_err();
        let data = outcome(result);
        let content = Content::json(data.clone())?;
        let mut response = if failed {
            CallToolResult::error(vec![content])
        } else {
            CallToolResult::success(vec![content])
        };
        response.structured_content = Some(data);
        Ok(response.into())
    }
}
