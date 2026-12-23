#!/usr/bin/env bash
# Packs the built Linux binary into an AppImage: packaging/build-appimage.sh <binary> <output>
#
# Nothing is bundled besides the binary. It only links to glibc and libgcc; the window-system and
# OpenGL libraries are loaded at run time and have to be the host's own.
set -euo pipefail

binary=$(realpath "$1")
output=$(realpath -m "$2")
here=$(dirname "$(realpath "$0")")

# Pinned, and checked before use. The runtime (the part that mounts the AppImage when it's opened)
# is statically linked, so users don't need libfuse2.
tool_url=https://github.com/AppImage/appimagetool/releases/download/1.9.1/appimagetool-x86_64.AppImage
tool_sha=ed4ce84f0d9caff66f50bcca6ff6f35aae54ce8135408b3fa33abfc3cb384eb0
runtime_url=https://github.com/AppImage/type2-runtime/releases/download/20251108/runtime-x86_64
runtime_sha=2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

fetch() {
    curl --fail --silent --show-error --location --retry 3 --output "$3" "$1"
    echo "$2  $3" | sha256sum --check --quiet
}
fetch "$tool_url" "$tool_sha" "$work/appimagetool"
fetch "$runtime_url" "$runtime_sha" "$work/runtime"
chmod +x "$work/appimagetool"

app="$work/AppDir"
install -Dm755 "$binary" "$app/usr/bin/bnet-launcher"
install -Dm644 "$here/bnet-launcher.desktop" "$app/bnet-launcher.desktop"
install -Dm644 "$here/../assets/icon.png" "$app/bnet-launcher.png"
ln -s bnet-launcher.png "$app/.DirIcon"
ln -s usr/bin/bnet-launcher "$app/AppRun"

# CI machines have no FUSE, so appimagetool (itself an AppImage) unpacks itself instead.
ARCH=x86_64 APPIMAGE_EXTRACT_AND_RUN=1 "$work/appimagetool" \
    --no-appstream --runtime-file "$work/runtime" "$app" "$output"
