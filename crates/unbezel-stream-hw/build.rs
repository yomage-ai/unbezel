use std::{env, path::PathBuf, process::Command};

fn main() {
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }

    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/mac_vt.m");
    println!("cargo:rerun-if-changed=src/mac_av.m");

    let manifest_dir =
        PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR must be set"));
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR must be set by Cargo"));
    let vt_src = manifest_dir.join("src").join("mac_vt.m");
    let av_src = manifest_dir.join("src").join("mac_av.m");
    let vt_obj = out_dir.join("mac_vt.o");
    let av_obj = out_dir.join("mac_av.o");
    let lib_path = out_dir.join("libunbezel_mac_vt.a");

    let arch = env::var("CARGO_CFG_TARGET_ARCH").ok();
    for (src_path, obj_path) in [(&vt_src, &vt_obj), (&av_src, &av_obj)] {
        let mut clang = Command::new("clang");
        clang.args(["-fobjc-arc", "-O2", "-Wall", "-Wextra", "-Werror", "-c"]);
        if let Some(ref a) = arch {
            match a.as_str() {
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
            .arg(src_path)
            .arg("-o")
            .arg(obj_path)
            .status()
            .expect("failed to execute clang for macOS native shim");
        assert!(
            clang_status.success(),
            "clang failed to compile {} with status {clang_status}",
            src_path.display()
        );
    }

    let ar_status = Command::new("ar")
        .args(["rcs"])
        .arg(&lib_path)
        .arg(&vt_obj)
        .arg(&av_obj)
        .status()
        .expect("failed to execute ar for libunbezel_mac_vt.a");
    assert!(
        ar_status.success(),
        "ar failed to archive libunbezel_mac_vt.a with status {ar_status}"
    );

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=unbezel_mac_vt");
    for framework in [
        "VideoToolbox",
        "CoreMedia",
        "CoreVideo",
        "IOSurface",
        "CoreFoundation",
        "Foundation",
        "CoreGraphics",
        "ScreenCaptureKit",
        "AudioToolbox",
        "AppKit",
        "QuartzCore",
        "Metal",
    ] {
        println!("cargo:rustc-link-lib=framework={framework}");
    }
}
