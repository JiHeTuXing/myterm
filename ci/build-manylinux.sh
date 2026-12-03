#!/usr/bin/env bash
set -euo pipefail

ARCH="${1:-}"
case "$ARCH" in
  amd64|arm64) ;;
  *) echo "usage: ci/build-manylinux.sh amd64|arm64" >&2; exit 2 ;;
esac

# manylinux_2_28 is an AlmaLinux 8 based image with glibc 2.28.  Rust and
# winit/egui need a C compiler, and winit's wayland backend links through
# pkg-config: wayland-sys probes for libwayland-client at build time even on a
# machine that will only ever run the X11 path, so the headers have to be
# present or the build fails with a bare "exit code 101".
if command -v dnf >/dev/null 2>&1; then
  dnf install -y --setopt=install_weak_deps=False \
    gcc gcc-c++ make pkgconf-pkg-config tar gzip curl ca-certificates file
fi

export RUSTUP_HOME=/usr/local/rustup
export CARGO_HOME=/usr/local/cargo
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
  | sh -s -- -y --profile minimal --default-toolchain stable --no-modify-path
export PATH="/usr/local/cargo/bin:${PATH}"
rustc -V
cargo -V

# Line tables only: enough for a stall report's raw addresses to be mapped to
# `file:line` with the release `myterm-<arch>.debug`, and small enough that the
# .deb does not grow (the tables are split out in package-deb.sh).
CARGO_PROFILE_RELEASE_DEBUG=line-tables-only \
  cargo build --release --locked 2>&1 | tee /tmp/build.log
status="${PIPESTATUS[0]}"
if [ "$status" -ne 0 ]; then
  # The runner cannot show container logs without admin rights, so keep the
  # tail where the artifact upload step can pick it up.  `dist` is chowned
  # here too: the container runs as root, and a root-owned file would make
  # the upload step fail for a second, unrelated reason.
  mkdir -p dist
  tail -n 200 /tmp/build.log > "dist/build-error-${ARCH}.log" || true
  chown -R "${HOST_UID:-0}:${HOST_GID:-0}" dist || true
  echo "cargo build failed with status ${status}" >&2
  exit "$status"
fi

mkdir -p dist
BIN="dist/myterm-${ARCH}"
install -m 755 target/release/myterm "$BIN"

# Refuse to publish a binary that would not start on Kylin V10 (glibc 2.28).
MAX_GLIBC="$(readelf --version-info "$BIN" \
  | grep -oE 'GLIBC_[0-9.]+' \
  | sed 's/^GLIBC_//' \
  | sort -uV \
  | tail -1)"
echo "max GLIBC symbol: ${MAX_GLIBC}"
if [ "$(printf '%s\n' 2.28 "$MAX_GLIBC" | sort -V | tail -1)" != "2.28" ]; then
  echo "ERROR: ${BIN} requires GLIBC_${MAX_GLIBC}, expected <= 2.28" >&2
  exit 1
fi

# The container runs as root; return the build outputs to the runner user so
# the following host-side packaging step can write into dist/.
chown -R "${HOST_UID:-0}:${HOST_GID:-0}" target dist
