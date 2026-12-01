include!("../../packaging/windows/resources.rs");

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rerun-if-changed=../opencrt/Cargo.toml");
        windows_resources(&package_version("../opencrt/Cargo.toml"), "OpenCRT script converter", None);
    }
}
