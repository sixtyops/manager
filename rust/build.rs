fn main() {
    println!("cargo:rerun-if-changed=migrations");
    println!("cargo:rustc-check-cfg=cfg(manager_web)");
    println!("cargo:rerun-if-changed=../web/build");
    if std::path::Path::new("../web/build/start.js").is_file() {
        println!("cargo:rustc-cfg=manager_web");
    }
}
