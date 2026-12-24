use std::io::Write;
use std::process::Stdio;

const VULKAN_PROBE: &str = "\
#include <vulkan/vulkan_core.h>
#if !defined(VK_VERSION_1_1) || !defined(VK_EXT_physical_device_drm) || \
    !defined(VK_EXT_image_drm_format_modifier) || !defined(VK_EXT_external_memory_dma_buf) || \
    !defined(VK_EXT_queue_family_foreign)
#error missing required Vulkan 1.1 / DMA-BUF extension headers
#endif
";

fn warn_if_missing_vulkan_headers(build: &cc::Build) {
    let Ok(compiler) = build.try_get_compiler() else {
        return;
    };
    let Ok(mut child) = compiler
        .to_command()
        .args(["-E", "-x", "c", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return;
    };
    if let Some(mut stdin) = child.stdin.take() {
        // Ignore BrokenPipe for stand-in compilers that exit before reading stdin.
        let _ = stdin.write_all(VULKAN_PROBE.as_bytes());
    }
    if let Ok(status) = child.wait()
        && !status.success()
    {
        println!(
            "cargo:warning=vulkan/vulkan_core.h (Vulkan 1.1 + DRM DMA-BUF extensions) not found; \
             tiled DMA-BUF screen capture is disabled in this build (install libvulkan-dev or vulkan-headers)"
        );
    }
}

fn main() {
    println!("cargo:rerun-if-changed=native/nvenc.c");
    println!("cargo:rerun-if-changed=native/nvenc.h");
    println!("cargo:rerun-if-changed=native/tiled.c");
    println!("cargo:rerun-if-changed=../isocast-platform-windows/native/nvEncodeAPI.h");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
        return;
    }
    // Share the existing MIT-licensed NVENC 13.0 ABI, not the Windows backend.
    // CUDA and NVENC are loaded from the driver at runtime, never linked here.
    cc::Build::new()
        .std("c11")
        .flag("-isystem../isocast-platform-windows/native")
        .file("native/nvenc.c")
        .compile("isocast_linux_nvenc");
    let mut tiled = cc::Build::new();
    tiled.std("c11");
    warn_if_missing_vulkan_headers(&tiled);
    tiled.file("native/tiled.c").compile("isocast_linux_tiled");
    println!("cargo:rustc-link-lib=dl");
}
