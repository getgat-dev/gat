#!/usr/bin/env bash
set -euo pipefail

script="$(cd "$(dirname "$0")/.." && pwd)/bump-version.sh"
fixture=$(mktemp -d)
trap 'rm -rf "$fixture"' EXIT
cp "$(dirname "$script")/../rust-toolchain.toml" "$fixture/"
cd "$fixture"
export CARGO_HOME="$fixture/cargo" CARGO_NET_OFFLINE=true
mkdir src
touch src/lib.rs
cat > Cargo.toml <<'MANIFEST'
[package]
name = "gat"
version = "1.2.9"
edition = "2024"

[package.metadata.example]
version = "unchanged"
MANIFEST

check_bump() {
    local expected=$1
    shift
    bash "$script" "$@"
    grep -Fxq "version = \"$expected\"" Cargo.toml
    grep -Fxq 'version = "unchanged"' Cargo.toml
    grep -Fxq "version = \"$expected\"" Cargo.lock
}

check_bump 1.2.10
check_bump 1.3.0 minor
check_bump 2.0.0 major

cp Cargo.toml original
if bash "$script" invalid 2>error; then exit 1; fi
cmp original Cargo.toml
echo invalid > Cargo.lock
if bash "$script" patch 2>error; then exit 1; fi
cmp original Cargo.toml

# A failed update can leave a partially written lockfile.
cp Cargo.lock original.lock
mkdir bin
cat > bin/cargo <<'SH'
#!/usr/bin/env bash
echo partial > Cargo.lock
exit 1
SH
chmod +x bin/cargo
if PATH="$fixture/bin:$PATH" bash "$script" patch 2>error; then exit 1; fi
cmp original Cargo.toml
cmp original.lock Cargo.lock
