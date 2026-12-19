fn main() {
    println!("cargo:rerun-if-changed=native/nvenc.cpp");
    println!("cargo:rerun-if-changed=native/nvEncodeAPI.h");
    println!("cargo:rerun-if-changed=native/virtual_camera.cpp");
    println!("cargo:rerun-if-changed=../isocast-vcam-dshow/native/camera.h");
    println!("cargo:rerun-if-changed=../isocast-vcam-dshow/native/registration.h");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    cc::Build::new()
        .cpp(true)
        .std("c++17")
        .file("native/nvenc.cpp")
        .warnings_into_errors(true)
        .compile("isocast_nvenc");
    cc::Build::new()
        .cpp(true)
        .std("c++17")
        .define("NOMINMAX", None)
        .include("../isocast-vcam-dshow/native")
        .file("native/virtual_camera.cpp")
        .compile("isocast_camera_component");
    for lib in ["ole32", "strmiids", "advapi32", "wintrust"] {
        println!("cargo:rustc-link-lib={lib}");
    }
}
