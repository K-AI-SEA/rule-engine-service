#!/bin/sh
# Runs cargo in the build image, so no Rust toolchain is needed: ./build.sh cargo test
cd "$(dirname "$0")" && mkdir -p target/home && exec docker run --rm -u "$(id -u):$(id -g)" -v "$PWD:/src" -w /src \
  -e CARGO_HOME=/src/target/home -e HOME=/src/target/home -e RUSTUP_HOME=/usr/local/rustup rust:1.100.1-bookworm \
  sh -c 'rustup component add rustfmt clippy >/dev/null 2>&1; exec "$@"' sh "$@"
