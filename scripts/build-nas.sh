#!/bin/sh
# Build a static Linux dedupe2-hasher for a Synology (or any Linux) NAS,
# inside the official Rust Alpine image, so nothing needs installing besides
# Docker. The result runs on glibc and musl systems alike.
#
#   scripts/build-nas.sh            # x86_64 (most "+" models)
#   scripts/build-nas.sh aarch64    # ARM models
#
# Output: target/linux-<arch>/dedupe2-hasher
set -eu

arch="${1:-x86_64}"
case "$arch" in
  x86_64) platform=linux/amd64 ;;
  aarch64) platform=linux/arm64 ;;
  *) echo "usage: $0 [x86_64|aarch64]" >&2; exit 2 ;;
esac

root="$(cd "$(dirname "$0")/.." && pwd)"
out="$root/target/linux-$arch"
mkdir -p "$out"

docker run --rm --platform "$platform" \
  -v "$root":/src:ro \
  -v "$out":/out \
  -v "dedupe2-cargo-$arch":/usr/local/cargo/registry \
  -v "dedupe2-target-$arch":/target \
  -e CARGO_TARGET_DIR=/target \
  -w /src \
  rust:1.98-alpine \
  sh -c 'apk add -q musl-dev && cargo build -j 2 --release --bin dedupe2-hasher && cp /target/release/dedupe2-hasher /out/'

echo "built $out/dedupe2-hasher"
