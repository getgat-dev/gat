#!/usr/bin/env bash
set -euo pipefail

package_range='/^\[package\][[:space:]]*$/,/^\[/'
version=$(sed -n "$package_range"'s/^version = "\([^"]*\)".*$/\1/p' Cargo.toml)
if [[ ! $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    echo "Expected a stable package version in Cargo.toml" >&2
    exit 1
fi

IFS=. read -r major minor patch <<< "$version"
case ${*:-patch} in
    patch) next="$major.$minor.$((patch + 1))" ;;
    minor) next="$major.$((minor + 1)).0" ;;
    major) next="$((major + 1)).0.0" ;;
    *) echo "Usage: task release:bump -- patch|minor|major" >&2; exit 1 ;;
esac

backup=$(mktemp -d)
trap 'rm -rf "$backup"' EXIT
cp Cargo.toml "$backup/"
if [[ -f Cargo.lock ]]; then cp Cargo.lock "$backup/"; fi

rollback() {
    cp "$backup/Cargo.toml" .
    if [[ -f $backup/Cargo.lock ]]; then cp "$backup/Cargo.lock" .; else rm -f Cargo.lock; fi
    rm -rf "$backup"
}
trap rollback EXIT
sed "${package_range}s/^version = \"[^\"]*\"/version = \"$next\"/" "$backup/Cargo.toml" > Cargo.toml
cargo update --workspace
trap - EXIT
rm -rf "$backup"
echo "gat $version -> $next"
