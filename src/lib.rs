//! ptc is a Rust port of Cloudflare's Code Mode (`@cloudflare/codemode` 0.5.9,
//! cloudflare/agents commit 4d40001), MIT-licensed like the original.
//!
//! Modules are added as they are ported.

pub mod codec;
pub mod connectors;
pub mod executor;
pub mod executor_types;
pub mod js;
pub mod json_schema_types;
pub mod mcp;
pub mod normalize;
pub mod proxy_tool;
pub mod resolve;
pub mod run_code;
pub mod runtime;
pub mod runtime_handle;
pub mod shared;
pub mod snippet;
pub mod tool;
pub mod tool_types;
pub mod truncate;
pub mod utils;

pub use connectors::{
    CodemodeConnector, ConnectorDescription, ConnectorTool, ConnectorTools, DescribeOutput,
    ExecutionEndStatus, McpConnectionLike, McpConnector, McpConnectorHost, McpTool,
    OpenApiConnector, OpenApiConnectorHost, OpenApiRequestOptions, PassEndStatus, SearchOutput,
    SearchResult, ToolAnnotations, ToolExecuteContext,
};
pub use executor::{QuickJsExecutor, QuickJsExecutorOptions, ToolDispatcher, ToolProvider};
pub use executor_types::{
    ConnectorBinding, ExecuteOptions, ExecuteResult, Executor, ResolvedProvider,
};
pub use json_schema_types::{
    JsonSchemaToolDescriptor, JsonSchemaToolDescriptors, generate_types_from_json_schema,
    json_schema_to_type,
};
pub use normalize::normalize_code;
pub use proxy_tool::{ProxyToolInput, ProxyToolOutput, TransformResult};
pub use resolve::resolve_provider;
pub use run_code::run_code;
pub use runtime::{
    CodemodeRuntime, DEFAULT_MAX_EXECUTIONS, DEFAULT_PAUSED_TTL_MS, ExecutionState,
    ExecutionStatus, MAX_DURABLE_VALUE_BYTES, PendingAction, ToolDecision, ToolLogEntry,
};
pub use runtime_handle::{
    CodemodeApproveOptions, CodemodeExpireOptions, CodemodeRejectOptions, CodemodeRollbackOptions,
    CodemodeRuntimeHandle, CodemodeRuntimeToolOptions, CreateCodemodeRuntimeOptions,
    create_codemode_runtime,
};
pub use shared::{CodeInput, CodeOutput, CreateCodeToolOptions};
pub use snippet::{SaveSnippetOptions, Snippet};
// Rust port: `tool::resolve_provider` (ai.ts's schema-validating one) is not
// re-exported: it would clash with `resolve::resolve_provider`, which
// index.ts exports. It stays at `ptc::tool::resolve_provider`.
pub use connectors::toolset::{ToolSetConnector, ToolSetConnectorOptions, tool_set_connector};
pub use tool::{CodeTool, ai_tools, create_code_tool};
pub use tool_types::{ToolDescriptor, ToolDescriptors, generate_types};
pub use truncate::{TruncateOptions, truncate_response, truncate_result};
pub use utils::sanitize_tool_name;
