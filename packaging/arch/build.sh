#!/usr/bin/env bash
# Builds the pacman package (orbit-launcher-<version>-x86_64.pkg.tar.zst) in an Arch Linux container,
# so it can be made on any distro with Docker or Podman and links against Arch's libraries.
#
#   packaging/arch/build.sh [output folder]        (default: dist/)
#
# To ship Orbit Client jars with it (see PKGBUILD):
#   ORBIT_CLIENT_JARS=/path/to/jars ORBIT_CLIENT_TAG=v1.1.12-linux.1 packaging/arch/build.sh
set -euo pipefail

root="$(cd "$(dirname "$0")/../.." && pwd)"
out="$(mkdir -p "${1:-$root/dist}" && cd "${1:-$root/dist}" && pwd)"
engine="${CONTAINER_ENGINE:-$(command -v docker || command -v podman)}"

args=(--rm -v "$root:/src:ro" -v "$out:/out" -e ORBIT_SOURCE_DIR=/src -e OUT_UID="$(id -u)" -e OUT_GID="$(id -g)")
if [ -n "${ORBIT_CLIENT_JARS:-}" ]; then
  args+=(-v "$(cd "$ORBIT_CLIENT_JARS" && pwd):/client:ro" -e ORBIT_CLIENT_JARS=/client -e ORBIT_CLIENT_TAG="${ORBIT_CLIENT_TAG:?set ORBIT_CLIENT_TAG}")
fi

"$engine" run "${args[@]}" archlinux:base-devel bash -euc '
  pacman -Syu --noconfirm --needed git rust nodejs npm webkit2gtk-4.1 gtk3 dbus xdg-utils hicolor-icon-theme >/dev/null
  # makepkg refuses to run as root.
  useradd -m builder
  install -d -o builder /build /pkg
  # A copy of the tracked files that the build user owns (the checkout is mounted read-only and
  # may belong to someone else, which git refuses to read).
  install -d -o builder /build/tree
  git config --global --add safe.directory /src
  (cd /src && git ls-files -z | xargs -0 cp --parents -t /build/tree)
  chown -R builder /build/tree
  cp /src/packaging/arch/PKGBUILD /build/
  su builder -c "cd /build && ORBIT_SOURCE_DIR=/build/tree PKGDEST=/pkg makepkg --nodeps --noconfirm"
  cp /pkg/*.pkg.tar.zst /out/
  chown "$OUT_UID:$OUT_GID" /out/*.pkg.tar.zst
'
ls -lh "$out"/*.pkg.tar.zst
