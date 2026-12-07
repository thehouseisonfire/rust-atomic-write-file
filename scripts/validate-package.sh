#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."
root=$(mktemp -d)
trap 'python3 -c "import shutil, sys; shutil.rmtree(sys.argv[1])" "$root"' EXIT
cargo package --locked
cargo package --locked --list
package_id=$(cargo pkgid --locked -p atomic-write-file-xplat)
package="atomic-write-file-xplat-${package_id##*[@#]}"
archive="target/package/${package}.crate"
test -f "$archive"
mkdir -p "$root/consumer/src" "$root/package"
tar -xzf "$archive" -C "$root/package"
cp scripts/checkpoint-consumer.rs "$root/consumer/src/main.rs"
cat > "$root/consumer/Cargo.toml" <<TOML
[package]
name = "checkpoint-consumer"
version = "0.0.0"
edition = "2024"

[dependencies]
atomic-write-file-xplat = { path = "../package/${package}" }
TOML
cargo run --manifest-path "$root/consumer/Cargo.toml" -- "$root/checkpoint-root"
