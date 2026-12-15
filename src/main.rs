//! ptc: programmatic tool calling for Claude Code and Codex.
//!
//! The model writes JavaScript that chains calls to MCP tools and command-line
//! programs; ptc runs it in an embedded QuickJS engine and returns only the
//! script's result. `ptc serve` is the MCP server the coding agents connect
//! to; the other subcommands run the same machinery from a terminal.

fn main() {}
