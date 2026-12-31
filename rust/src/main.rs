#[tokio::main]
async fn main() -> std::process::ExitCode {
    #[cfg(feature = "bench")]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("__rust-peer-poll")) {
        return match sixtyops_manager::bench::run().await {
            Ok(()) => std::process::ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("rust-peer-poll: FAIL: {error}");
                std::process::ExitCode::FAILURE
            }
        };
    }
    if std::env::args_os().nth(1).as_deref()
        == Some(std::ffi::OsStr::new(
            sixtyops_manager::memory_probe::COMMAND,
        ))
    {
        tracing_subscriber::fmt()
            .with_writer(std::io::stderr)
            .with_ansi(false)
            .init();
        return match sixtyops_manager::memory_probe::run().await {
            Ok(()) => std::process::ExitCode::SUCCESS,
            Err(error) => {
                tracing::error!(error = %error, "manager.memory_probe.failed");
                std::process::ExitCode::FAILURE
            }
        };
    }
    // The MCP stdio transport owns stdout for JSON-RPC, so it must start
    // before any tracing subscriber writes there.
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("mcp")) {
        tracing_subscriber::fmt()
            .with_writer(std::io::stderr)
            .with_ansi(false)
            .init();
        return match sixtyops_manager::mcp::run().await {
            Ok(()) => std::process::ExitCode::SUCCESS,
            Err(error) => {
                tracing::error!(error = %error, "manager.mcp.failed");
                std::process::ExitCode::FAILURE
            }
        };
    }
    tracing_subscriber::fmt().with_ansi(false).init();
    match sixtyops_manager::serve().await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(error = %error, "manager.failed");
            std::process::ExitCode::FAILURE
        }
    }
}
