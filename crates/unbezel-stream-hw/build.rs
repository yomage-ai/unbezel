use std::{env, path::PathBuf, process::Command};

fn compile_apple_objc(
    target_os: &str,
    sources: &[(&str, &str)],
    archive_name: &str,
    frameworks: &[&str],
) {
    let manifest_dir =
        PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR must be set"));
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR must be set by Cargo"));
    let arch = env::var("CARGO_CFG_TARGET_ARCH").ok();
    let target_triple = env::var("TARGET").unwrap_or_default();
    let target_abi = env::var("CARGO_CFG_TARGET_ABI").unwrap_or_default();
    let is_ios_sim = target_os == "ios"
        && (target_abi == "sim"
            || target_triple.contains("ios-sim")
            || target_triple.starts_with("x86_64-apple-ios"));

    let ios_sdk = if target_os == "ios" {
        let sdk_name = if is_ios_sim {
            "iphonesimulator"
        } else {
            "iphoneos"
        };
        let output = Command::new("xcrun")
            .args(["--sdk", sdk_name, "--show-sdk-path"])
            .output()
            .expect("failed to execute xcrun to locate iOS SDK");
        assert!(
            output.status.success(),
            "xcrun --sdk {sdk_name} --show-sdk-path failed"
        );
        Some(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    } else {
        None
    };

    let ios_min_ver = env::var("IPHONEOS_DEPLOYMENT_TARGET").unwrap_or_else(|_| "16.0".to_owned());

    let mut obj_paths = Vec::with_capacity(sources.len());
    for &(rel_src, obj_name) in sources {
        println!("cargo:rerun-if-changed={rel_src}");
        let src_path = manifest_dir.join(rel_src);
        let obj_path = out_dir.join(obj_name);

        let mut clang = Command::new("clang");
        clang.args(["-fobjc-arc", "-O2", "-Wall", "-Wextra", "-Werror", "-c"]);

        if let Some(ref sdk) = ios_sdk {
            clang.args(["-isysroot", sdk]);
            if is_ios_sim {
                clang.arg(format!("-mios-simulator-version-min={ios_min_ver}"));
            } else {
                clang.arg(format!("-mios-version-min={ios_min_ver}"));
            }
        }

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
            .arg(&src_path)
            .arg("-o")
            .arg(&obj_path)
            .status()
            .expect("failed to execute clang for Apple native shim");
        assert!(
            clang_status.success(),
            "clang failed to compile {} with status {clang_status}",
            src_path.display()
        );
        obj_paths.push(obj_path);
    }

    let lib_path = out_dir.join(format!("lib{archive_name}.a"));
    let mut ar = Command::new("ar");
    ar.args(["rcs"]).arg(&lib_path);
    for obj in &obj_paths {
        ar.arg(obj);
    }
    let ar_status = ar
        .status()
        .expect("failed to execute ar for Apple native static archive");
    assert!(
        ar_status.success(),
        "ar failed to archive {} with status {ar_status}",
        lib_path.display()
    );

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static={archive_name}");
    for framework in frameworks {
        println!("cargo:rustc-link-lib=framework={framework}");
    }
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=IPHONEOS_DEPLOYMENT_TARGET");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    match target_os.as_str() {
        "macos" => {
            compile_apple_objc(
                "macos",
                &[
                    ("src/mac_vt.m", "mac_vt.o"),
                    ("src/mac_av.m", "mac_av.o"),
                    ("src/apple_audio.m", "apple_audio.o"),
                ],
                "unbezel_mac_vt",
                &[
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
                ],
            );
        }
        "ios" => {
            compile_apple_objc(
                "ios",
                &[
                    ("src/ios_vt_metal.m", "ios_vt_metal.o"),
                    ("src/apple_audio.m", "apple_audio.o"),
                ],
                "unbezel_ios_vt",
                &[
                    "VideoToolbox",
                    "CoreMedia",
                    "CoreVideo",
                    "IOSurface",
                    "CoreFoundation",
                    "Foundation",
                    "CoreGraphics",
                    "AudioToolbox",
                    "QuartzCore",
                    "Metal",
                    "UIKit",
                ],
            );
        }
        "android" => {
            // Link strictly against Android NDK system libraries (API 26+) with zero external C/FFmpeg bloat.
            for lib in ["mediandk", "aaudio", "EGL", "GLESv3", "android", "log"] {
                println!("cargo:rustc-link-lib=dylib={lib}");
            }
        }
        _ => {}
    }
}
