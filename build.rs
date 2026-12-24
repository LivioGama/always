//! Stamp the daemon binary with the current git short SHA so
//! `always --version` and runtime tracing logs both report the exact
//! revision a user is running. The Mac app reads `--version` at startup
//! and compares against its bundled `Info.plist` to detect drift.
//!
//! On macOS ARM64 we also compile the Apple Intelligence / Apple STT
//! Swift bridges into static libraries and link them into the daemon.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn main() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let sha = Command::new("git")
        .args(["rev-parse", "--short=12", "HEAD"])
        .current_dir(&manifest_dir)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| "unknown".to_string());
    println!("cargo:rustc-env=ALWAYS_BUILD_SHA={sha}");
    let build_nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let features = ["CPAL", "MACOS", "LINUX", "WINDOWS", "OVERLAY", "LOCAL_STT"]
        .into_iter()
        .filter(|feature| std::env::var_os(format!("CARGO_FEATURE_{feature}")).is_some())
        .collect::<Vec<_>>()
        .join(",");
    println!("cargo:rustc-env=ALWAYS_BUILD_ID={sha}-{features}-{build_nanos}");

    // Worktrees use a `.git` file pointing at a per-worktree gitdir; branch
    // refs and packed refs live in the common gitdir. Watch both so a branch
    // commit invalidates Cargo's cached build script in either layout.
    watch_git_revision(&manifest_dir);
    // Refresh the embedded artifact identity when the daemon source changes.
    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed=swift");
    println!("cargo:rerun-if-changed=resources");
    println!("cargo:rerun-if-changed=Always");
    println!("cargo:rerun-if-changed=Cargo.toml");
    for env in [
        "CARGO_FEATURE_CPAL",
        "CARGO_FEATURE_MACOS",
        "CARGO_FEATURE_LINUX",
        "CARGO_FEATURE_WINDOWS",
        "CARGO_FEATURE_OVERLAY",
        "CARGO_FEATURE_LOCAL_STT",
        "ALWAYS_FORCE_AI_STUB",
        "ALWAYS_FORCE_STT_STUB",
        "SDKROOT",
        "SWIFTC",
    ] {
        println!("cargo:rerun-if-env-changed={env}");
    }

    // Embed an Info.plist in the daemon binary so TCC can find the
    // NSSpeechRecognitionUsageDescription / NSMicrophoneUsageDescription
    // keys when the binary runs outside the app bundle. Without this,
    // TCC crashes the process on Speech framework access.
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    if target_os == "macos" && target_arch == "aarch64" {
        let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
        let info_plist = manifest_dir.join("Always/Info.plist");
        if info_plist.exists() {
            println!(
                "cargo:rustc-link-arg=-Wl,-sectcreate,__TEXT,__info_plist,{}",
                info_plist.display()
            );
        }
    }

    // Compile Apple Intelligence and Apple STT Swift bridges on macOS ARM64.
    if target_os == "macos" && target_arch == "aarch64" {
        build_apple_intelligence_bridge();
        build_apple_stt_bridge();
        build_status_sound_bridge();
    }

    // Cohere Transcribe 2: Linux builds with local models can open its engine
    // (src/always/cohere2.rs).
    println!("cargo:rustc-check-cfg=cfg(cohere2)");
    if std::env::var_os("CARGO_FEATURE_LOCAL_STT").is_some() && target_os == "linux" {
        println!("cargo:rustc-cfg=cohere2");
    }

    // Cactus runtime for the Whistle local model. `cfg(cactus)` is set only
    // when libcactus.a is actually linked, so a failed download degrades to
    // "Whistle not offered" instead of a broken build.
    println!("cargo:rustc-check-cfg=cfg(cactus)");
    println!("cargo:rerun-if-env-changed=ALWAYS_REQUIRE_CACTUS");
    if std::env::var_os("CARGO_FEATURE_LOCAL_STT").is_some()
        && target_os == "macos"
        && target_arch == "aarch64"
    {
        match fetch_cactus_runtime() {
            Ok(dir) => {
                println!("cargo:rustc-link-search=native={}", dir.display());
                println!("cargo:rustc-link-lib=static=cactus");
                println!("cargo:rustc-link-lib=dylib=c++");
                println!("cargo:rustc-cfg=cactus");
            }
            // Release builds set ALWAYS_REQUIRE_CACTUS=1: a release that
            // silently lost Whistle must fail, not publish.
            Err(e) if std::env::var_os("ALWAYS_REQUIRE_CACTUS").is_some() => {
                panic!("Cactus runtime required but unavailable: {e}")
            }
            Err(e) => println!("cargo:warning=Whistle disabled: Cactus runtime unavailable ({e})"),
        }
    }
}

/// Cactus engine release pinned for Whistle (Apache-2.0,
/// huggingface.co/Cactus-Compute/cactus). Checksum from the release manifest.
const CACTUS_VERSION: &str = "4.1.4";
const CACTUS_REVISION: &str = "f4ab2741203a282c6e7b89983de2b5e5b2e805a8";
const CACTUS_MACOS_ARM64_SHA256: &str =
    "f00c3cf43e31db9399b7b1739146fa8ab293b6f3e71d7c7ab9c8a91042f8c5ef";

/// Return a directory holding a verified `libcactus.a`. Order:
/// `ALWAYS_CACTUS_LIB_DIR` (offline override) → user cache → download.
fn fetch_cactus_runtime() -> Result<PathBuf, String> {
    use sha2::{Digest, Sha256};
    println!("cargo:rerun-if-env-changed=ALWAYS_CACTUS_LIB_DIR");
    let verify = |path: &Path| -> bool {
        std::fs::read(path)
            .map(|bytes| {
                let digest = Sha256::digest(&bytes);
                let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
                hex == CACTUS_MACOS_ARM64_SHA256
            })
            .unwrap_or(false)
    };
    if let Some(dir) = std::env::var_os("ALWAYS_CACTUS_LIB_DIR").map(PathBuf::from) {
        // A missing path counts as changed, so a broken override retries.
        println!(
            "cargo:rerun-if-changed={}",
            dir.join("libcactus.a").display()
        );
        return if verify(&dir.join("libcactus.a")) {
            Ok(dir)
        } else {
            Err(format!(
                "{}/libcactus.a missing or checksum mismatch",
                dir.display()
            ))
        };
    }
    let home = std::env::var_os("HOME").ok_or("HOME not set")?;
    let dir = PathBuf::from(home)
        .join(".cache/always-build/cactus")
        .join(CACTUS_VERSION)
        .join("macos-arm64");
    let lib = dir.join("libcactus.a");
    // Rerun when the cached library changes or disappears; while it is
    // absent (failed download) every build retries the fetch.
    println!("cargo:rerun-if-changed={}", lib.display());
    if verify(&lib) {
        return Ok(dir);
    }
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let url = format!(
        "https://huggingface.co/Cactus-Compute/cactus/resolve/{CACTUS_REVISION}/releases/{CACTUS_VERSION}/macos-arm64/libcactus.a"
    );
    // Per-process name: concurrent builds must not share a partial file.
    let tmp = dir.join(format!("libcactus.a.{}.part", std::process::id()));
    let status = Command::new("curl")
        .args([
            "-sfL",
            "--retry",
            "3",
            "--connect-timeout",
            "15",
            "--max-time",
            "300",
            "--speed-limit",
            "1024",
            "--speed-time",
            "30",
            "-o",
        ])
        .arg(&tmp)
        .arg(&url)
        .status()
        .map_err(|e| format!("curl: {e}"))?;
    if !status.success() {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("download failed: {url}"));
    }
    if !verify(&tmp) {
        let _ = std::fs::remove_file(&tmp);
        return Err("downloaded libcactus.a checksum mismatch".into());
    }
    // Atomic on one filesystem; a concurrent winner left identical bytes.
    if let Err(e) = std::fs::rename(&tmp, &lib) {
        let _ = std::fs::remove_file(&tmp);
        if !verify(&lib) {
            return Err(e.to_string());
        }
    }
    Ok(dir)
}

fn watch_git_revision(manifest_dir: &Path) {
    let dot_git = manifest_dir.join(".git");
    println!("cargo:rerun-if-changed={}", dot_git.display());

    let git_dir = if dot_git.is_dir() {
        dot_git
    } else {
        let Ok(contents) = std::fs::read_to_string(&dot_git) else {
            return;
        };
        let Some(path) = contents.trim().strip_prefix("gitdir:") else {
            return;
        };
        let path = PathBuf::from(path.trim());
        if path.is_absolute() {
            path
        } else {
            manifest_dir.join(path)
        }
    };
    println!("cargo:rerun-if-changed={}", git_dir.join("HEAD").display());
    println!(
        "cargo:rerun-if-changed={}",
        git_dir.join("packed-refs").display()
    );

    let common_dir = std::fs::read_to_string(git_dir.join("commondir"))
        .ok()
        .map(|path| {
            let path = PathBuf::from(path.trim());
            if path.is_absolute() {
                path
            } else {
                git_dir.join(path)
            }
        })
        .unwrap_or_else(|| git_dir.clone());
    if let Ok(head) = std::fs::read_to_string(git_dir.join("HEAD"))
        && let Some(reference) = head.trim().strip_prefix("ref:")
    {
        println!(
            "cargo:rerun-if-changed={}",
            common_dir.join(reference.trim()).display()
        );
    }
    println!(
        "cargo:rerun-if-changed={}",
        common_dir.join("packed-refs").display()
    );
}

fn build_apple_intelligence_bridge() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let swift_dir = manifest_dir.join("swift");
    let real_swift_path = swift_dir.join("apple_intelligence.swift");
    let stub_swift_path = swift_dir.join("apple_intelligence_stub.swift");
    let bridge_header_path = swift_dir.join("apple_intelligence_bridge.h");
    let real_swift_file = real_swift_path.to_str().unwrap();
    let stub_swift_file = stub_swift_path.to_str().unwrap();
    let bridge_header = bridge_header_path.to_str().unwrap();

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR not set"));
    let object_path = out_dir.join("apple_intelligence.o");

    // SDKROOT override for non-Xcode toolchains.
    let sdk_path = std::env::var("SDKROOT").unwrap_or_else(|_| {
        String::from_utf8(
            Command::new("xcrun")
                .args(["--sdk", "macosx", "--show-sdk-path"])
                .output()
                .expect("Failed to locate macOS SDK")
                .stdout,
        )
        .expect("SDK path is not valid UTF-8")
        .trim()
        .to_string()
    });

    // Check if the SDK supports FoundationModels.
    let framework_path =
        Path::new(&sdk_path).join("System/Library/Frameworks/FoundationModels.framework");
    let force_stub = std::env::var("ALWAYS_FORCE_AI_STUB").as_deref() == Ok("1");

    // Auto-detect Command-Line-Tools-only toolchain — CLT has the framework
    // but no FoundationModelsMacros plugin (full Xcode only).
    let command_line_tools_only = std::env::var("SWIFTC").is_err() && is_command_line_tools_only();
    if command_line_tools_only && !force_stub {
        println!(
            "cargo:warning=Command Line Tools-only toolchain detected; Apple Intelligence \
             (FoundationModels) needs full Xcode. Falling back to stubs."
        );
    }

    let has_foundation_models = framework_path.exists() && !force_stub && !command_line_tools_only;

    let source_file = if has_foundation_models {
        println!("cargo:warning=Building with Apple Intelligence support.");
        real_swift_file
    } else {
        if framework_path.exists() {
            println!("cargo:warning=Building Apple Intelligence with stubs.");
        } else {
            println!("cargo:warning=Apple Intelligence SDK not found. Building with stubs.");
        }
        stub_swift_file
    };

    println!("cargo:rerun-if-changed={source_file}");
    println!("cargo:rerun-if-changed={bridge_header}");

    let swiftc_path = std::env::var("SWIFTC").unwrap_or_else(|_| {
        String::from_utf8(
            Command::new("xcrun")
                .args(["--find", "swiftc"])
                .output()
                .expect("Failed to locate swiftc")
                .stdout,
        )
        .expect("swiftc path is not valid UTF-8")
        .trim()
        .to_string()
    });

    let toolchain_swift_lib = Path::new(&swiftc_path)
        .parent()
        .and_then(|p| p.parent())
        .map(|root| root.join("lib/swift/macosx"))
        .expect("Unable to determine Swift toolchain lib directory");
    let sdk_swift_lib = Path::new(&sdk_path).join("usr/lib/swift");

    let status = Command::new(&swiftc_path)
        .args([
            "-parse-as-library",
            "-target",
            "arm64-apple-macosx11.0",
            "-sdk",
            &sdk_path,
            "-O",
            "-import-objc-header",
            bridge_header,
            "-c",
            source_file,
            "-o",
            object_path.to_str().expect("Failed to convert object path"),
        ])
        .status()
        .expect("Failed to invoke swiftc for Apple Intelligence bridge");

    if !status.success() {
        panic!("swiftc failed to compile {source_file}");
    }

    let static_lib_path = out_dir.join("libapple_intelligence.a");
    let status = Command::new("libtool")
        .args([
            "-static",
            "-o",
            static_lib_path
                .to_str()
                .expect("Failed to convert static lib path"),
            object_path.to_str().expect("Failed to convert object path"),
        ])
        .status()
        .expect("Failed to create static library for Apple Intelligence bridge");

    if !status.success() {
        panic!("libtool failed for Apple Intelligence bridge");
    }

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=apple_intelligence");
    println!(
        "cargo:rustc-link-search=native={}",
        toolchain_swift_lib.display()
    );
    println!("cargo:rustc-link-search=native={}", sdk_swift_lib.display());
    println!("cargo:rustc-link-lib=framework=Foundation");

    if has_foundation_models {
        // Weak link so the app launches on systems without FoundationModels.
        println!("cargo:rustc-link-arg=-weak_framework");
        println!("cargo:rustc-link-arg=FoundationModels");
    }

    println!("cargo:rustc-link-arg=-Wl,-rpath,/usr/lib/swift");
}

fn build_apple_stt_bridge() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let swift_dir = manifest_dir.join("swift");
    let real_swift_path = swift_dir.join("apple_stt.swift");
    let stub_swift_path = swift_dir.join("apple_stt_stub.swift");
    let bridge_header_path = swift_dir.join("apple_stt_bridge.h");
    let bridge_header = bridge_header_path.to_str().unwrap();

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR not set"));
    let object_path = out_dir.join("apple_stt.o");

    let sdk_path = std::env::var("SDKROOT").unwrap_or_else(|_| {
        String::from_utf8(
            Command::new("xcrun")
                .args(["--sdk", "macosx", "--show-sdk-path"])
                .output()
                .expect("Failed to locate macOS SDK")
                .stdout,
        )
        .expect("SDK path is not valid UTF-8")
        .trim()
        .to_string()
    });

    let speech_framework = Path::new(&sdk_path).join("System/Library/Frameworks/Speech.framework");

    // SpeechTranscriber, SpeechAnalyzer, etc. require the macOS 26 SDK.
    // Older SDKs have Speech.framework but not these types.
    let sdk_version_output = Command::new("xcrun")
        .args(["--show-sdk-version"])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|v| v.trim().to_string());

    let has_newer_speech_types = sdk_version_output
        .as_deref()
        .map(|v| {
            let major: u32 = v
                .split('.')
                .next()
                .and_then(|m| m.parse().ok())
                .unwrap_or(0);
            major >= 26
        })
        .unwrap_or(false);

    let force_stub = std::env::var("ALWAYS_FORCE_STT_STUB").as_deref() == Ok("1");

    let source_file = if has_newer_speech_types && speech_framework.exists() && !force_stub {
        real_swift_path.to_str().unwrap()
    } else {
        if let Some(ref v) = sdk_version_output {
            println!(
                "cargo:warning=SDK version {} detected; SpeechTranscriber requires the macOS 26 SDK.",
                v
            );
        }
        stub_swift_path.to_str().unwrap()
    };

    println!("cargo:rerun-if-changed={}", real_swift_path.display());
    println!("cargo:rerun-if-changed={}", stub_swift_path.display());
    println!("cargo:rerun-if-changed={bridge_header}");

    let swiftc_path = std::env::var("SWIFTC").unwrap_or_else(|_| {
        String::from_utf8(
            Command::new("xcrun")
                .args(["--find", "swiftc"])
                .output()
                .expect("Failed to locate swiftc")
                .stdout,
        )
        .expect("swiftc path is not valid UTF-8")
        .trim()
        .to_string()
    });

    let status = Command::new(&swiftc_path)
        .args([
            "-parse-as-library",
            "-target",
            "arm64-apple-macosx11.0",
            "-sdk",
            &sdk_path,
            "-O",
            "-import-objc-header",
            bridge_header,
            "-c",
            source_file,
            "-o",
            object_path.to_str().expect("Failed to convert object path"),
        ])
        .status()
        .expect("Failed to invoke swiftc for Apple STT bridge");

    if !status.success() {
        panic!("swiftc failed to compile {source_file}");
    }

    let static_lib_path = out_dir.join("libapple_stt.a");
    let status = Command::new("libtool")
        .args([
            "-static",
            "-o",
            static_lib_path
                .to_str()
                .expect("Failed to convert static lib path"),
            object_path.to_str().expect("Failed to convert object path"),
        ])
        .status()
        .expect("Failed to create static library for Apple STT bridge");

    if !status.success() {
        panic!("libtool failed for Apple STT bridge");
    }

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=apple_stt");
    println!("cargo:rustc-link-lib=framework=Speech");
}

/// In-process status-cue playback (AVAudioPlayer pools). Replaces the
/// `afplay` subprocess so cues start without a process launch and never
/// drop each other. See `src/always/status_sound.rs`.
fn build_status_sound_bridge() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let swift_dir = manifest_dir.join("swift");
    let real_swift_path = swift_dir.join("status_sound.swift");
    let stub_swift_path = swift_dir.join("status_sound_stub.swift");
    let bridge_header_path = swift_dir.join("status_sound_bridge.h");
    let bridge_header = bridge_header_path.to_str().unwrap();

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR not set"));
    let object_path = out_dir.join("status_sound.o");
    let static_lib_path = out_dir.join("libstatus_sound.a");

    let sdk_path = std::env::var("SDKROOT").unwrap_or_else(|_| {
        String::from_utf8(
            Command::new("xcrun")
                .args(["--sdk", "macosx", "--show-sdk-path"])
                .output()
                .expect("Failed to locate macOS SDK")
                .stdout,
        )
        .expect("SDK path is not valid UTF-8")
        .trim()
        .to_string()
    });

    let avfoundation =
        Path::new(&sdk_path).join("System/Library/Frameworks/AVFoundation.framework");
    let has_avfoundation = avfoundation.exists();
    let source_file = if has_avfoundation {
        real_swift_path.to_str().unwrap()
    } else {
        stub_swift_path.to_str().unwrap()
    };

    println!("cargo:rerun-if-changed={}", real_swift_path.display());
    println!("cargo:rerun-if-changed={}", stub_swift_path.display());
    println!("cargo:rerun-if-changed={bridge_header}");

    let swiftc_path = std::env::var("SWIFTC").unwrap_or_else(|_| {
        String::from_utf8(
            Command::new("xcrun")
                .args(["--find", "swiftc"])
                .output()
                .expect("Failed to locate swiftc")
                .stdout,
        )
        .expect("swiftc path is not valid UTF-8")
        .trim()
        .to_string()
    });

    let status = Command::new(&swiftc_path)
        .args([
            "-parse-as-library",
            "-target",
            "arm64-apple-macosx11.0",
            "-sdk",
            &sdk_path,
            "-O",
            "-import-objc-header",
            bridge_header,
            "-c",
            source_file,
            "-o",
            object_path.to_str().expect("Failed to convert object path"),
        ])
        .status()
        .expect("Failed to invoke swiftc for status sound bridge");
    if !status.success() {
        panic!("swiftc failed to compile {source_file}");
    }

    let status = Command::new("libtool")
        .args([
            "-static",
            "-o",
            static_lib_path
                .to_str()
                .expect("Failed to convert static lib path"),
            object_path.to_str().expect("Failed to convert object path"),
        ])
        .status()
        .expect("Failed to create static library for status sound bridge");
    if !status.success() {
        panic!("libtool failed for status sound bridge");
    }

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=status_sound");
    if has_avfoundation {
        println!("cargo:rustc-link-lib=framework=AVFoundation");
        println!("cargo:rustc-link-lib=framework=CoreAudio");
    }
}

fn is_command_line_tools_only() -> bool {
    Command::new("xcode-select")
        .arg("-p")
        .output()
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .map(|path| path.trim().ends_with("CommandLineTools"))
        .unwrap_or(false)
}
