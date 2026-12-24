#!/usr/bin/env bash
# Build the Cohere Transcribe 2 engine and put it next to the release daemon
# (target/release/libalways_cohere2.so), where the daemon looks for it.
# Needs cmake, a C++ compiler, the Vulkan and SPIR-V headers and glslc:
#   Debian/Ubuntu: sudo apt install cmake g++ libvulkan-dev spirv-headers glslc
#   Arch:          sudo pacman -S cmake gcc vulkan-headers vulkan-icd-loader spirv-headers shaderc
set -euo pipefail
cd "$(dirname "$0")/.."

# Never tune to the build machine: the result runs on other processors.
# src/always/cohere2.rs checks for these x86-64 features before loading it.
flags="-DGGML_NATIVE=OFF"
if [[ "$(uname -m)" == x86_64 ]]; then
  flags+=" -DGGML_SSE42=ON -DGGML_AVX=ON -DGGML_AVX2=ON -DGGML_BMI2=ON -DGGML_FMA=ON -DGGML_F16C=ON"
fi
export TRANSCRIBE_CMAKE_ARGS="$flags ${TRANSCRIBE_CMAKE_ARGS:-}"

target="${CARGO_TARGET_DIR:-$PWD/target}"
cargo build --release --locked --manifest-path crates/cohere2/Cargo.toml --target-dir "$target/cohere2"
install -D -m 644 "$target/cohere2/release/libalways_cohere2.so" "$target/release/libalways_cohere2.so"
ls -l "$target/release/libalways_cohere2.so"
