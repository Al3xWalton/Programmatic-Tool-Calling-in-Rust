//! Port of packages/codemode/src/connectors/index.ts (codemode 0.5.9, 4d40001).
//!
//! Connectors: what the sandbox can reach, one named object per source.

pub mod types;

pub use types::{
    ConnectorDescription, DescribeKind, DescribeOutput, ExecutionEndStatus, PassEndStatus, Replay,
    SearchKind, SearchOutput, SearchResult, ToolAnnotations, ToolExecuteContext,
};
