fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    for file in [
        "native/source.cpp",
        "native/activation.h",
        "../isocast-vcam-receiver/native/receiver.h",
    ] {
        println!("cargo:rerun-if-changed={file}");
    }
    cc::Build::new()
        .cpp(true)
        .std("c++17")
        .define("NOMINMAX", None)
        .file("native/source.cpp")
        .compile("camera_mf");
    for lib in ["mfplat", "mf", "mfuuid", "ole32", "uuid"] {
        println!("cargo:rustc-link-lib={lib}");
    }
}
