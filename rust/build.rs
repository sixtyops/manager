use std::{path::Path, process::ExitCode};

fn main() -> ExitCode {
    println!("cargo:rerun-if-env-changed=MANAGER_DEV_BENCH_BUILD_COMMIT");
    println!("cargo:rerun-if-changed=migrations");
    println!("cargo:rerun-if-changed=../web/build");
    let build = Path::new("../web/build");
    for asset in ["index.html", "start.js", "app.js", "app.css"] {
        if !build.join(asset).is_file() {
            eprintln!(
                "Missing web/build/{asset}. From the repository root, run (cd web && npm ci --ignore-scripts && npm run build) before Cargo."
            );
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}
