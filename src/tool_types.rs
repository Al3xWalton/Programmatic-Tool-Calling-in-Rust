//! Port of packages/codemode/src/tool-types.ts (codemode 0.5.9, 4d40001).
//!
//! Only the start of the file (lines 11-18) is ported so far: `ToolDescriptor`
//! and `ToolDescriptors`, which the executor's `ToolProvider` needs. The rest
//! of the file is ported together with the code tool.

use std::fmt;

use indexmap::IndexMap;
use serde_json::Value;

use crate::executor_types::ToolFn;

// Rust port: Zod and AI SDK schemas become JSON Schema values.
#[derive(Clone)]
pub struct ToolDescriptor {
    pub description: Option<String>,
    pub input_schema: Value,
    pub output_schema: Option<Value>,
    // Rust port: optional, as in the TypeScript.
    pub execute: Option<ToolFn>,
    // Rust port: stands in for the AI SDK's `needsApproval` (`true` or a
    // function, which resolve.ts's `hasNeedsApproval` checks). A tool that
    // needs approval sets it.
    pub needs_approval: bool,
}

impl fmt::Debug for ToolDescriptor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolDescriptor")
            .field("description", &self.description)
            .field("input_schema", &self.input_schema)
            .field("output_schema", &self.output_schema)
            .field("execute", &self.execute.as_ref().map(|_| "<fn>"))
            .field("needs_approval", &self.needs_approval)
            .finish()
    }
}

// Rust port: `IndexMap` keeps insertion order, like a JavaScript object.
pub type ToolDescriptors = IndexMap<String, ToolDescriptor>;
