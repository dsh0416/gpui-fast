#!/bin/sh
# Build a standalone, import-free HarfBuzz WebAssembly module for the browser.
# Usage: sh build.sh <static-assets-directory> [harfbuzz-15.2.0.tar.xz]
set -eu

out=${1:?provide the destination directory for the web assets}
here=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
tarball=${2:-"$tmp/harfbuzz-15.2.0.tar.xz"}
if [ "$#" -lt 2 ]; then
    curl -fsSL https://github.com/harfbuzz/harfbuzz/releases/download/15.2.0/harfbuzz-15.2.0.tar.xz -o "$tarball"
fi
digest=e2ec49090744383cdbe7df808c1cedaafba06a97be8dc4211fe546ba585f12cb
printf '%s  %s\n' "$digest" "$tarball" | shasum -a 256 -c -
tar -xf "$tarball" -C "$tmp"
src=$tmp/harfbuzz-15.2.0

# The reactor has no entry point or I/O. wasm-ld drops the shaping code and
# retains just the encoder entry points and their dependencies.
set -- c++ -target wasm32-wasi -mexec-model=reactor -std=c++17 -Oz -g0 \
    -fno-exceptions -fno-rtti -DNDEBUG -DHB_HAS_GPU -DHB_NO_MT -DHB_NO_GETENV \
    -DHB_NO_MMAP -DHB_NO_OPEN -DHB_NO_ATEXIT -DHB_NO_SETLOCALE \
    -DHB_NO_BUFFER_SERIALIZE -DHB_NO_BUFFER_VERIFY -DHB_NO_AAT -DHB_NO_OT_FETCH \
    -Wl,-z,stack-size=1048576 "$src/src/harfbuzz-world.cc" -o "$tmp/harfbuzz-gpu.wasm"
for name in malloc free hb_blob_create_or_fail hb_blob_get_data hb_blob_destroy \
    hb_face_create hb_face_get_glyph_count hb_face_destroy hb_font_create \
    hb_font_destroy hb_font_set_scale hb_font_set_variations hb_gpu_shader_source
do
    set -- "$@" "-Wl,--export=$name"
done
for kind in draw paint; do
    for op in create_or_fail clear glyph_or_fail encode recycle_blob destroy shader_source; do
        set -- "$@" "-Wl,--export=hb_gpu_${kind}_$op"
    done
done

if [ "$(zig version 2>/dev/null || true)" = 0.14.1 ]; then
    zig "$@"
else
    uv run --no-project --with ziglang==0.14.1 python -m ziglang "$@"
fi
mkdir -p "$out"
cp "$tmp/harfbuzz-gpu.wasm" "$here/harfbuzz-gpu.mjs" "$out/"
cp "$src/COPYING" "$out/harfbuzz-COPYING.txt"
