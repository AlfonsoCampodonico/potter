#!/usr/bin/env bash
# Writes a Dockerfile fixture's buildx snapshots: expected.<os>-<arch>.fs (the filesystem manifest) and
# expected.<os>-<arch>.config.json (the normalised image config), which tests/dockerfile.rs compares
# potter's builds against.
# Usage: scripts/dockerfile-snapshot.sh <fixture-dir> [platform...]   (default: linux/amd64 linux/arm64)
# Needs Docker with buildx, a builder that can export OCI (the docker-container driver, or Docker Desktop's
# containerd image store), and binfmt emulation for the platform that is not this machine's.
set -euo pipefail
if [ $# -lt 1 ] || [ ! -f "$1/Dockerfile" ]; then
    echo "usage: $0 <fixture-dir> [platform...]  (the directory must hold a Dockerfile)" >&2
    exit 2
fi
root=$(cd "$(dirname "$0")/.." && pwd)
fixture=$(cd "$1" && pwd)
shift
platforms=("$@")
[ ${#platforms[@]} -gt 0 ] || platforms=(linux/amd64 linux/arm64)

secret=()
[ -f "$fixture/token.txt" ] && secret=(--secret "id=token,src=$fixture/token.txt")

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cargo build --quiet --manifest-path "$root/Cargo.toml" -p potter --example oci_snapshot
snapshot=${CARGO_TARGET_DIR:-$root/target}/debug/examples/oci_snapshot

for platform in "${platforms[@]}"; do
    name=${platform//\//-}
    tar=$work/$name.tar
    layout=$work/$name
    cmd=(docker buildx build --platform "$platform" --provenance=false --sbom=false --no-cache
        ${secret[@]+"${secret[@]}"} --output "type=oci,dest=$tar" "$fixture")
    echo "+ ${cmd[*]}" >&2
    "${cmd[@]}"
    mkdir -p "$layout"
    tar -xf "$tar" -C "$layout"
    echo "+ oci_snapshot $layout $platform $fixture/expected.$name" >&2
    "$snapshot" "$layout" "$platform" "$fixture/expected.$name"
    # Docker Desktop's Rosetta emulation leaves /root/.cache/rosetta in every RUN layer of a foreign-arch
    # build; a native buildx build has no such entry. Drop it, and /root/.cache when nothing else is in it.
    fs=$fixture/expected.$name.fs
    awk -F'\t' '$1 ~ /^\/root\/\.cache\/rosetta(\/|$)/ { next }
        { lines[NR] = $0; path[NR] = $1; if ($1 ~ /^\/root\/\.cache\//) other = 1 }
        END { for (i = 1; i <= NR; i++) if (i in lines && (path[i] != "/root/.cache" || other)) print lines[i] }' \
        "$fs" >"$work/fs" && cp "$work/fs" "$fs"
done
