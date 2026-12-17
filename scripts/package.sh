#!/usr/bin/env bash
# Packs target/release/caracal for the system it runs on, into target/packages:
# Linux .deb and .tar.gz, macOS .dmg, Windows installer (needs Inno Setup).
set -euo pipefail
cd "$(dirname "$0")/.."
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)
host=$(rustc -vV | sed -n 's/^host: //p')
arch=${host%%-*}
out=target/packages
rm -rf "$out"
mkdir -p "$out"
python=$(command -v python3 || command -v python)
"$python" scripts/licences.py caracal "$host" "$out/LICENCES.txt"

linux() {
  local root="$out/root" work deps
  install -Dm755 target/release/caracal "$root/usr/bin/caracal"
  install -Dm644 packaging/caracal.desktop "$root/usr/share/applications/caracal.desktop"
  install -Dm644 assets/icon.svg "$root/usr/share/icons/hicolor/scalable/apps/caracal.svg"
  install -Dm644 assets/icon-256.png "$root/usr/share/icons/hicolor/256x256/apps/caracal.png"
  install -Dm644 "$out/LICENCES.txt" "$root/usr/share/doc/caracal/copyright"

  # Debian, Ubuntu and the like.
  work=$(mktemp -d)
  mkdir -p "$work/debian"
  printf 'Source: caracal\n\nPackage: caracal\nArchitecture: any\n' >"$work/debian/control"
  deps=$(cd "$work" && dpkg-shlibdeps -O "$OLDPWD/$root/usr/bin/caracal" | sed -n 's/^shlibs:Depends=//p')
  rm -r "$work"
  [ -n "$deps" ]
  local glibc
  glibc=$(sed -n 's/.*libc6 (>= \([0-9.]*\)).*/\1/p' <<<"$deps")
  if ! dpkg --compare-versions "$glibc" le "${MAX_GLIBC:-999}"; then
    echo "it needs glibc $glibc, newer than $MAX_GLIBC" >&2
    exit 1
  fi
  mkdir "$root/DEBIAN"
  # The second line is loaded while running, so the tool does not see it.
  cat >"$root/DEBIAN/control" <<END
Package: caracal
Version: $version
Architecture: $(dpkg --print-architecture)
Maintainer: equake <equake@users.noreply.github.com>
Section: video
Priority: optional
Homepage: https://github.com/equake/caracal
Depends: $deps, libfontconfig1, libvulkan1, libxkbcommon0, libxkbcommon-x11-0, libxcursor1, libxi6
Recommends: mesa-vulkan-drivers
Description: Light client for DVRs and NVRs
 Shows live video and sound, moves cameras and tells about events of
 XMEye/Sofia recorders and cameras.
END
  dpkg-deb --root-owner-group -Zxz --build "$root" "$out/caracal_${version}_$(dpkg --print-architecture).deb"
  rm -r "$root/DEBIAN"

  # Anything else: to unpack over /usr/local, or run from where it is.
  mv "$root/usr" "$out/caracal-$version"
  tar -C "$out" --owner=0 --group=0 -czf "$out/caracal-$version-linux-$arch.tar.gz" "caracal-$version"
  rm -r "$root" "$out/caracal-$version" "$out/LICENCES.txt"
}

macos() {
  local app="$out/dmg/Caracal.app"
  mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
  cp target/release/caracal "$app/Contents/MacOS/"
  cp assets/icon.icns "$out/LICENCES.txt" "$app/Contents/Resources/"
  sed "s/@VERSION@/$version/" packaging/Info.plist >"$app/Contents/Info.plist"
  plutil -lint "$app/Contents/Info.plist"
  otool -l target/release/caracal | grep -A4 LC_BUILD_VERSION | grep -q 'minos 12\.0' ||
    { echo "it does not run on the macOS that Info.plist promises" >&2; exit 1; }
  # Only so that it runs on Apple silicon: it has no certificate from Apple.
  codesign --force --sign - "$app"
  codesign --verify --strict "$app"
  ln -s /Applications "$out/dmg/Applications"
  hdiutil create -quiet -volname Caracal -srcfolder "$out/dmg" -format UDZO "$out/caracal-$version-macos-$arch.dmg"
  rm -r "$out/dmg" "$out/LICENCES.txt"
}

windows() {
  local iscc
  iscc=$(command -v iscc || ls "/c/Program Files (x86)/Inno Setup 6/ISCC.exe" "$LOCALAPPDATA/Programs/Inno Setup 6/ISCC.exe" 2>/dev/null | head -1)
  # With a dash, as the shell would take a slash for a folder.
  "$iscc" -Qp "-DVersion=$version" packaging/caracal.iss
  rm "$out/LICENCES.txt"
}

case "$(uname -s)" in
  Linux) linux ;;
  Darwin) macos ;;
  MINGW* | MSYS*) windows ;;
  *) echo "nothing for this system" >&2; exit 1 ;;
esac
ls -l "$out"
