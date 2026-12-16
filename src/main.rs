//! The `ptc` binary. For now a stub: it only answers `--version`.

use std::process::ExitCode;

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    match (args.next().as_deref(), args.next()) {
        (Some("--version" | "-V"), None) => {
            println!("ptc {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!("ptc: the MCP server is not built yet; try ptc --version");
            ExitCode::from(2)
        }
    }
}
