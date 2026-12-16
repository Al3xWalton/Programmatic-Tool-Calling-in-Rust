//! Port of packages/codemode/src/connectors/index.ts (codemode 0.5.9, 4d40001).
//!
//! Connectors: what the sandbox can reach, one named object per source.

pub mod base;
pub mod describe;
pub mod mcp;
pub mod openapi;
pub mod search;
pub mod toolset;
pub mod types;

pub use base::{CodemodeConnector, ConnectorTool, ConnectorTools};
pub use describe::describe_target;
pub use mcp::{McpConnectionLike, McpConnector, McpConnectorHost, McpTool};
pub use openapi::{OpenApiConnector, OpenApiConnectorHost, OpenApiRequestOptions};
pub use search::search_connectors;
pub use types::{
    ConnectorDescription, DescribeKind, DescribeOutput, ExecutionEndStatus, PassEndStatus, Replay,
    SearchKind, SearchOutput, SearchResult, ToolAnnotations, ToolExecuteContext,
};
