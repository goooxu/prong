#!/bin/sh
# Prong installer — https://github.com/goooxu/prong
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/goooxu/prong/main/install.sh | sh
#
# Optional environment variables:
#   PRONG_VERSION      Release tag to install (default: latest, e.g. v0.1.5)
#   PRONG_INSTALL_DIR  Destination directory (default: $HOME/.local/bin)
#   PRONG_REPO         GitHub repo slug (default: goooxu/prong)

set -eu

REPO="${PRONG_REPO:-goooxu/prong}"
VERSION="${PRONG_VERSION:-latest}"
if [ -n "${PRONG_INSTALL_DIR:-}" ]; then
    INSTALL_DIR="$PRONG_INSTALL_DIR"
elif [ -n "${HOME:-}" ]; then
    INSTALL_DIR="${HOME}/.local/bin"
else
    printf 'prong install: %s\n' "HOME is not set; specify PRONG_INSTALL_DIR" >&2
    exit 1
fi

say() {
    printf '%s\n' "$*"
}

err() {
    printf 'prong install: %s\n' "$*" >&2
    exit 1
}

need_cmd() {
    command -v "$1" >/dev/null 2>&1 || err "required command not found: $1"
}

download() {
    url="$1"
    dest="$2"
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL --retry 3 "$url" -o "$dest"
    elif command -v wget >/dev/null 2>&1; then
        wget -qO "$dest" "$url"
    else
        err "either 'curl' or 'wget' is required to download Prong"
    fi
}

sha256_file() {
    file="$1"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$file" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$file" | awk '{print $1}'
    else
        return 1
    fi
}

detect_target() {
    os="$(uname -s)"
    arch="$(uname -m)"

    case "$os" in
        Linux) ;;
        *)
            err "unsupported OS '$os' for prebuilt binaries; build from source with: cargo build -p xai-grok-pager-bin --release"
            ;;
    esac

    case "$arch" in
        x86_64|amd64)
            printf '%s\n' "x86_64-unknown-linux-musl"
            ;;
        *)
            err "unsupported architecture '$arch' for prebuilt binaries; build from source with: cargo build -p xai-grok-pager-bin --release"
            ;;
    esac
}

main() {
    need_cmd tar
    need_cmd awk
    need_cmd mktemp

    target="$(detect_target)"
    archive="prong-${target}.tar.gz"

    if [ -n "${PRONG_BASE_URL:-}" ]; then
        base_url="${PRONG_BASE_URL%/}"
    elif [ "$VERSION" = "latest" ]; then
        base_url="https://github.com/${REPO}/releases/latest/download"
    else
        case "$VERSION" in
            v*) tag="$VERSION" ;;
            *)  tag="v${VERSION}" ;;
        esac
        base_url="https://github.com/${REPO}/releases/download/${tag}"
    fi

    tmp_dir="$(mktemp -d)"
    stage=""
    trap 'rm -rf "$tmp_dir" "${stage:-}"' EXIT INT TERM

    say "Downloading ${archive} (${VERSION})..."
    download "${base_url}/${archive}" "${tmp_dir}/${archive}"

    say "Verifying SHA-256 checksum..."
    if download "${base_url}/SHA256SUMS" "${tmp_dir}/SHA256SUMS" 2>/dev/null; then
        expected="$(awk -v f="$archive" '$2 == f || $2 == "*" f { print $1; exit }' "${tmp_dir}/SHA256SUMS")"
        [ -n "$expected" ] || err "checksum entry for '${archive}' not found in SHA256SUMS"
        actual="$(sha256_file "${tmp_dir}/${archive}")" || err "neither 'sha256sum' nor 'shasum' found to verify checksum"
        if [ "$actual" != "$expected" ]; then
            err "SHA-256 mismatch for ${archive}: expected ${expected}, got ${actual}"
        fi
    else
        err "failed to download SHA256SUMS from ${base_url}/SHA256SUMS"
    fi

    tar -xzf "${tmp_dir}/${archive}" -C "$tmp_dir" prong
    [ -f "${tmp_dir}/prong" ] || err "archive did not contain expected 'prong' binary"

    mkdir -p "$INSTALL_DIR"
    stage="${INSTALL_DIR}/.prong.tmp.$$"
    cp "${tmp_dir}/prong" "$stage"
    chmod 0755 "$stage"
    mv -f "$stage" "${INSTALL_DIR}/prong"

    installed_ver="$("${INSTALL_DIR}/prong" --version 2>/dev/null || printf 'prong')"
    say "Installed ${installed_ver} to ${INSTALL_DIR}/prong"

    case ":${PATH:-}:" in
        *":${INSTALL_DIR}:"*) ;;
        *)
            say ""
            say "Add ${INSTALL_DIR} to your PATH:"
            say "  export PATH=\"${INSTALL_DIR}:\$PATH\""
            ;;
    esac

    say ""
    say "Next steps:"
    say "  prong --setup     # show ~/.prong/config.toml endpoint examples"
    say "  prong             # start in default mode (~/.prong/sessions/, 17 tools + Auto-review)"
    say "  prong --grok      # start in Grok-compatible mode (~/.grok/sessions/)"
    say "  prong --freehand  # start in FreeHand-compatible mode (~/.freehand/sessions/)"
}

main "$@"
