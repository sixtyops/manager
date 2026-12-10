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
    tracing_subscriber::fmt().with_ansi(false).init();
    match sixtyops_manager::serve().await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(error = %error, "manager.failed");
            std::process::ExitCode::FAILURE
        }
    }
}
