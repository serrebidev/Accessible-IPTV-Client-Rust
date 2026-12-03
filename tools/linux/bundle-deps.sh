#!/bin/bash
# Usage: bundle-deps.sh PACKAGE_ROOT LIB_DIR PATH...
#
# Copies into PACKAGE_ROOT/LIB_DIR every shared library that the ELF files under
# each PATH need, directly or through each other, except the libraries every
# desktop Linux host has and that must match it: the C runtime, the graphics,
# display and audio stack, GTK, GStreamer and the TLS libraries. Loaders that
# find their drivers or servers at run time (Vulkan, JACK) and X extension
# libraries are bundled: not every host has them. So are OpenSSL and nettle,
# whose sonames differ between Debian 13 (3, 8) and Fedora 45 (4, 9); both
# version their symbols, so a host copy loaded beside them does not clash. Then points
# the RUNPATH of each of those files, and of each copied library, at LIB_DIR.
#
# The build runs in a Debian 13 container: what this bundles is Debian 13's
# ffmpeg and codec libraries for libVLC's plugins, so the package also plays on
# a distribution whose ffmpeg has another soname (Fedora, newer Ubuntu).
set -euo pipefail

root=$(realpath -e -- "$1")
libdir="$root/$2"
shift 2
mkdir -p "$libdir"

host='^(ld-linux-x86-64|libc|libm|libdl|libpthread|librt|libresolv|libutil|libanl|libmvec|libnsl|libstdc\+\+|libgcc_s|libatomic|libGL|libGLX|libGLX_.*|libGLdispatch|libOpenGL|libGLESv2|libEGL|libEGL_.*|libdrm|libgbm|libX11|libX11-xcb|libXau|libXdmcp|libXext|libXfixes|libXi|libXrender|libXrandr|libXcursor|libXinerama|libXcomposite|libXdamage|libXtst|libxcb|libxkbcommon|libxkbcommon-x11|libwayland-.*|libSM|libICE|libasound|libpulse|libpulse-simple|libpulsecommon-.*|libpipewire-.*|libdbus-1|libsystemd|libudev|libselinux|libcap|libgtk-3|libgdk-3|libgdk_pixbuf-2\.0|libglib-2\.0|libgobject-2\.0|libgio-2\.0|libgmodule-2\.0|libgthread-2\.0|libpango-1\.0|libpangocairo-1\.0|libpangoft2-1\.0|libcairo|libcairo-gobject|libharfbuzz|libfontconfig|libfreetype|libatk-1\.0|libatk-bridge-2\.0|libatspi|libepoxy|libfribidi|libpixman-1|libpng16|libexpat|libz|libuuid|libblkid|libmount|libffi|libpcre2-8|libthai|libdatrie|libgraphite2|libbrotlicommon|libbrotlidec|libbrotlienc|libgst.*|libgnutls|libgmp|libp11-kit|libtasn1|libidn2|libunistring|libsecret-1|libnotify|libwebkit2gtk-4\.1|libjavascriptcoregtk-4\.1|libsoup-3\.0|libSDL2-2\.0)\.so'

is_elf() { [[ -f $1 && ! -L $1 ]] && [[ $(head -c 4 -- "$1" | od -An -c | tr -d ' ') == '177ELF' ]]; }

objects=()
for path in "$@"; do
	while IFS= read -r -d '' f; do
		is_elf "$f" && objects+=("$(realpath -e -- "$f")")
	done < <(find "$(realpath -e -- "$path")" -type f -print0)
done
((${#objects[@]})) || { echo "bundle-deps: no ELF files under $*" >&2; exit 1; }

# ldd prints every library an object loads, its dependencies' dependencies included, each
# resolved the way the loader does it for that object: so only the given files are read.
# A copied library read alone can miss a sibling that its parent's search path finds
# (Samba's private libraries), which is not missing at run time.
declare -A queued=()
for f in "${objects[@]}"; do
	queued[$f]=1
	while read -r name arrow target _; do
		[[ $arrow == '=>' ]] || continue
		if [[ $target == not ]]; then
			echo "bundle-deps: $f needs $name, which the build machine lacks" >&2
			exit 1
		fi
		[[ $name =~ $host ]] && continue
		case $target in "$root"/*) continue ;; esac
		copy="$libdir/$name"
		[[ -e $copy ]] && continue
		cp -L -- "$target" "$copy"
		chmod 644 -- "$copy"
		queued[$copy]=1
	done < <(ldd -- "$f" 2>/dev/null || true)
done

for f in "${!queued[@]}"; do
	rel=$(realpath --relative-to="$(dirname -- "$f")" -- "$libdir")
	if [[ $rel == . ]]; then
		patchelf --set-rpath '$ORIGIN' "$f"
	else
		patchelf --set-rpath "\$ORIGIN:\$ORIGIN/$rel" "$f"
	fi
done
echo "bundle-deps: $(find "$libdir" -maxdepth 1 -type f | wc -l) libraries in $libdir for ${#objects[@]} files"
