#!/usr/bin/env bash
# Runs the fuzz targets, each for <seconds> (default 60), from BuildKit's parser test files, the Dockerfile
# fixtures and what earlier runs found (fuzz/corpus, not committed).
# Usage: scripts/fuzz.sh [seconds] [target...]   (default: parse lower archive)
# Needs cargo-fuzz and the nightly toolchain below. A crash is in fuzz/artifacts/<target>: turn it into a unit test.
set -euo pipefail
cd "$(dirname "$0")/.."
nightly=${POTTER_FUZZ_TOOLCHAIN:-nightly-2026-12-20}
seconds=${1:-60}
shift || true
targets=("$@")
[ ${#targets[@]} -gt 0 ] || targets=(parse lower archive)

for target in "${targets[@]}"; do
    mkdir -p "fuzz/corpus/$target"
    case $target in
    archive) seeds=(fixtures/dockerfile/add-archive) options=(-max_len=65536) ;;
    *) seeds=(crates/potter-dockerfile/tests/buildkit fixtures/dockerfile) options=(-dict=fuzz/dockerfile.dict -max_len=8192) ;;
    esac
    echo "+ $target, $seconds s"
    cargo "+$nightly" fuzz run "$target" "fuzz/corpus/$target" "${seeds[@]}" -- \
        "${options[@]}" -timeout=10 -max_total_time="$seconds" -print_final_stats=1
done
