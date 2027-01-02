use std::{env, path::PathBuf, process::Command};

fn main() {
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }

    println!("cargo:rerun-if-changed=build.rs");

    let manifest_dir =
        PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR must be set"));
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR must be set by Cargo"));
    let lib_path = out_dir.join("libunbezel_mac_sck.a");
    let mut objects = Vec::new();
    for name in [
        "mac_sck",
        "mac_file_promise",
        "mac_curtain",
        "mac_virtual",
        "mac_foreground",
        "mac_pasteboard",
    ] {
        println!("cargo:rerun-if-changed=src/{name}.m");
        let src_path = manifest_dir.join("src").join(format!("{name}.m"));
        let obj_path = out_dir.join(format!("{name}.o"));
        let mut clang = Command::new("clang");
        clang.args(["-fobjc-arc", "-O2", "-Wall", "-Wextra", "-c"]);

        if let Ok(arch) = env::var("CARGO_CFG_TARGET_ARCH") {
            match arch.as_str() {
                "aarch64" => {
                    clang.args(["-arch", "arm64"]);
                }
                "x86_64" => {
                    clang.args(["-arch", "x86_64"]);
                }
                _ => {}
            }
        }

        let clang_status = clang
            .arg(&src_path)
            .arg("-o")
            .arg(&obj_path)
            .status()
            .expect("failed to execute clang for {name}.m");
        assert!(
            clang_status.success(),
            "clang failed to compile {name}.m with status {clang_status}"
        );

        objects.push(obj_path);
    }
    let ar_status = Command::new("ar")
        .args(["rcs"])
        .arg(&lib_path)
        .args(objects)
        .status()
        .expect("failed to execute ar for libunbezel_mac_sck.a");
    assert!(
        ar_status.success(),
        "ar failed to archive libunbezel_mac_sck.a with status {ar_status}"
    );

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=unbezel_mac_sck");
    for framework in [
        "AppKit",
        "ApplicationServices",
        "Carbon",
        "ScreenCaptureKit",
        "CoreGraphics",
        "QuartzCore",
        "CoreMedia",
        "CoreVideo",
        "IOSurface",
        "IOKit",
        "ImageIO",
        "CoreFoundation",
        "Foundation",
        "UniformTypeIdentifiers",
    ] {
        println!("cargo:rustc-link-lib=framework={framework}");
    }
}
