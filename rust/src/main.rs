#[tokio::main]
async fn main() -> std::process::ExitCode {
    tracing_subscriber::fmt().with_ansi(false).init();
    match sixtyops_manager::serve().await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(error = %error, "manager.failed");
            std::process::ExitCode::FAILURE
        }
    }
}
