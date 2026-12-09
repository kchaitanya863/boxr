fn main() {
    let protoc = protoc_bin_vendored::protoc_bin_path().expect("vendored protoc");
    // Build scripts run in their own process, before any application threads exist.
    unsafe { std::env::set_var("PROTOC", protoc) };
    tonic_build::compile_protos("proto/cri/v1.proto").expect("compile CRI protocol");
    println!("cargo:rerun-if-changed=proto/cri/v1.proto");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        match pkg_config::Config::new().probe("libsystemd") {
            Ok(_) => {
                println!("cargo:rustc-cfg=boxr_has_systemd");
            }
            Err(e) => {
                println!(
                    "cargo:warning=libsystemd not found ({e}); journald native send disabled, using /dev/log fallback"
                );
            }
        }
    }
}
