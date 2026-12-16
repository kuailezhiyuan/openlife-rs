fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=proto");
    println!("cargo:rerun-if-env-changed=PROTOC");
    let mut config = prost_build::Config::new();
    if std::env::var_os("PROTOC").is_none() {
        config.protoc_executable(protoc_bin_vendored::protoc_bin_path()?);
    }
    config.compile_protos(
        &[
            "proto/handshake.proto",
            "proto/media.proto",
            "proto/control.proto",
            "proto/navigation.proto",
            "proto/bluetooth.proto",
            "proto/vehicle.proto",
            "proto/input.proto",
            "proto/phone.proto",
        ],
        &["proto"],
    )?;
    Ok(())
}
