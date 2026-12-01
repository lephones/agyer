#!/usr/bin/env bash
set -euo pipefail

# Build separate per-architecture macOS .app bundles (never merged into a Universal binary).
# Usage:
#   ./scripts/bundle_macos.sh           # defaults to host arch (arm64 on Apple Silicon, x86_64 on Intel)
#   ./scripts/bundle_macos.sh arm64     # builds dist/arm64/agyer.app (aarch64-apple-darwin)
#   ./scripts/bundle_macos.sh x86_64    # builds dist/x86_64/agyer.app (x86_64-apple-darwin)
#   ./scripts/bundle_macos.sh intel     # alias for x86_64
#   ./scripts/bundle_macos.sh all       # builds both dist/arm64/agyer.app and dist/x86_64/agyer.app separately

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
APP_NAME="agyer"
DIST_DIR="${ROOT_DIR}/dist"

if [ -d "${HOME}/.cargo/bin" ]; then
    export PATH="${HOME}/.cargo/bin:${PATH}"
fi

detect_host_arch() {
    case "$(uname -m)" in
        arm64|aarch64) echo "arm64" ;;
        x86_64) echo "x86_64" ;;
        *)
            echo "ERROR: unsupported macOS host arch: $(uname -m)" >&2
            exit 1
            ;;
    esac
}

ensure_rust_target() {
    local target="$1"
    if ! rustup target list --installed | grep -qx "${target}"; then
        echo "ERROR: Rust target '${target}' is not installed." >&2
        echo "Run: rustup target add ${target}" >&2
        exit 1
    fi
}

bundle_one_arch() {
    local arch="$1"
    local target=""
    local arch_label=""

    case "${arch}" in
        arm64|aarch64)
            arch="arm64"
            target="aarch64-apple-darwin"
            arch_label="Apple Silicon (arm64)"
            ;;
        x86_64|intel)
            arch="x86_64"
            target="x86_64-apple-darwin"
            arch_label="Intel (x86_64)"
            ;;
        *)
            echo "ERROR: unknown architecture '${arch}'. Expected: arm64 | x86_64 | intel | all" >&2
            exit 1
            ;;
    esac

    ensure_rust_target "${target}"

    local app_bundle="${DIST_DIR}/${arch}/${APP_NAME}.app"
    local contents_dir="${app_bundle}/Contents"
    local macos_dir="${contents_dir}/MacOS"
    local resources_dir="${contents_dir}/Resources"

    echo "==> Building release binary for ${arch_label} [${target}]..."
    cd "${ROOT_DIR}"
    cargo build --release --target "${target}" -p agyer-app

    local bin_path="${ROOT_DIR}/target/${target}/release/${APP_NAME}"
    if [ ! -f "${bin_path}" ]; then
        echo "ERROR: expected release binary at ${bin_path}" >&2
        exit 1
    fi

    echo "==> Assembling ${app_bundle}..."
    rm -rf "${app_bundle}"
    mkdir -p "${macos_dir}" "${resources_dir}"

    cp "${bin_path}" "${macos_dir}/${APP_NAME}"
    chmod +x "${macos_dir}/${APP_NAME}"
    cp "${ROOT_DIR}/assets/Info.plist" "${contents_dir}/Info.plist"
    cp "${ROOT_DIR}/assets/AppIcon.icns" "${resources_dir}/AppIcon.icns"
    printf 'APPL????' > "${contents_dir}/PkgInfo"

    echo "==> Validating Info.plist..."
    plutil -lint "${contents_dir}/Info.plist"

    echo "==> Ad-hoc code signing ${app_bundle}..."
    codesign --force --deep --sign - "${app_bundle}"

    echo "==> Verifying single-architecture binary and code signature..."
    local file_desc
    file_desc="$(file "${macos_dir}/${APP_NAME}")"
    echo "${file_desc}"
    if echo "${file_desc}" | grep -qi "universal binary"; then
        echo "ERROR: bundle must be single-architecture (${arch}), not a universal binary!" >&2
        exit 1
    fi
    if ! echo "${file_desc}" | grep -q "${arch}"; then
        echo "ERROR: expected '${arch}' Mach-O binary, got: ${file_desc}" >&2
        exit 1
    fi
    codesign --verify --deep --strict --verbose=2 "${app_bundle}"

    echo "==> Bundle ready (${arch_label}): ${app_bundle}"
}

MODE="${1:-$(detect_host_arch)}"
case "${MODE}" in
    all)
        bundle_one_arch "arm64"
        bundle_one_arch "x86_64"
        ;;
    arm64|aarch64|x86_64|intel)
        bundle_one_arch "${MODE}"
        ;;
    *)
        echo "Usage: $0 [arm64|x86_64|intel|all]" >&2
        exit 1
        ;;
esac
