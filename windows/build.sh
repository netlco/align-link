#!/bin/sh
# Builds Align Link for Windows, unsigned, and zips it for buyers.
#   sh windows/build.sh <out dir>
# Writes <out dir>/Align Link.exe and <out dir>/Align-Link-windows.zip (the exe and HOW-TO-INSTALL.txt), and prints
# the zip's sha256.
#
# WASAPI ONLY BY DEFAULT: the exe buyers get from Align carries no ASIO SDK code. ALIGN_LINK_ASIO=1 builds with the
# `asio` feature too (ASIO, then WASAPI) and packs HOW-TO-INSTALL-ASIO.txt; since 26 Nov 2026 that build may ship
# under the SDK's GPLv3 licence (README, "ASIO licence"), first as a test version.
#
# Needs, all free and per user (no admin): Rust's x86_64-pc-windows-gnu toolchain (rustup), and WinLibs GCC on the
# MSVCRT runtime that this Rust target links against (its linker; with ASIO also g++ for the SDK's C++, dlltool and
# libclang for bindgen):
#   winget install --id BrechtSanders.WinLibs.POSIX.MSVCRT.LLVM --exact --scope user
# The ASIO SDK, with ALIGN_LINK_ASIO=1 only: cpal's asio-sys downloads Steinberg's own zip (www.steinberg.net/asiosdk)
# into %TEMP%\asio_sdk at the first build, or uses CPAL_ASIO_DIR. It is dual licensed, Steinberg's proprietary licence
# or GPLv3 (its LICENSE.txt); a build that ships with it needs one of the two settled first.
set -eu
out="$1"
here="$(cd "$(dirname "$0")" && pwd)"
crate="$here/.."
winlibs="${WINLIBS_BIN:-$LOCALAPPDATA/Microsoft/WinGet/Packages/BrechtSanders.WinLibs.POSIX.MSVCRT.LLVM_Microsoft.Winget.Source_8wekyb3d8bbwe/mingw64/bin}"
winlibs="$(cygpath -u "$winlibs" 2>/dev/null || echo "$winlibs")"
[ -x "$winlibs/gcc.exe" ] || { echo "no WinLibs gcc in $winlibs (set WINLIBS_BIN)"; exit 1; }
PATH="$winlibs:$HOME/.cargo/bin:$PATH"
LIBCLANG_PATH="$(cygpath -w "$winlibs" 2>/dev/null || echo "$winlibs")"
asio="${ALIGN_LINK_ASIO:-0}"
# Cargo's output outside the repo: a target/ inside it makes every Next dev server in the tree wait (NGC 24 Nov 7:53 AM).
# The ASIO build keeps its own dir, so asio-sys's libasio.a (built once, below) never meets the other build.
if [ "$asio" = 1 ]; then
  CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-C:/GitHub/.cargo-target/align-helper/windows-release}"
  features="--features asio"
else
  CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-C:/GitHub/.cargo-target/align-helper/windows-wasapi}"
  features=""
fi
winpath() { (cygpath -m "$1" 2>/dev/null || echo "$1") | tr '[:upper:]' '[:lower:]'; }
repo="$(winpath "$(cd "$crate/../.." && pwd)")"
case "$(winpath "$CARGO_TARGET_DIR")/" in
  "$repo"/*) echo "CARGO_TARGET_DIR $CARGO_TARGET_DIR is inside the repo; use one outside it"; exit 1 ;;
esac
# With ASIO, the SDK's C++ links libstdc++ into the exe, not as libstdc++-6.dll, which a buyer's PC does not have (cc's
# CXXSTDLIB_STATIC). asio-sys runs cc only while its libasio.a is missing, so a target dir that built without this
# keeps the DLL link: build into a fresh one.
CXXSTDLIB_STATIC=1
export PATH LIBCLANG_PATH CARGO_TARGET_DIR CXXSTDLIB_STATIC
# The target named, so the exe is the GNU one whatever rustup's default host is (code review, 24 Nov 2026).
target=x86_64-pc-windows-gnu
release="$CARGO_TARGET_DIR/$target/release"
# shellcheck disable=SC2086 # $features is empty or one flag and its value
build() { cargo build --release --locked --target "$target" $features --manifest-path "$crate/Cargo.toml"; }
if ! build; then
  [ "$asio" = 1 ] || exit 1
  # On this GNU target bindgen writes AsioDrivers (a class of the SDK's driver list) with C++'s Itanium layout, which
  # puts connID in its base's tail padding at 12; a Rust struct cannot, so the generated offset checks for connID and
  # curIndex fail to compile. No Rust code in asio-sys or cpal reads those fields (the C++ side owns the object), and
  # asio-sys keeps an existing asio_bindings.rs, so the two checks are dropped and the build runs again.
  b="$(ls "$release"/build/asio-sys-*/out/asio_bindings.rs 2>/dev/null | head -1)"
  [ -n "$b" ] || { echo "the build failed before the ASIO bindings were written"; exit 1; }
  sed -e 's/\["Offset of field: AsioDrivers::connID"\] \[[^]]*\] ;//' \
      -e 's/\["Offset of field: AsioDrivers::curIndex"\] \[[^]]*\] ;//' "$b" > "$b.fixed"
  mv "$b.fixed" "$b"
  build
fi
mkdir -p "$out"
cp "$release/align-helper.exe" "$out/Align Link.exe"
# The ASIO build carries its own notes: both entries it lists, and the ASIO notice the SDK's licence asks for (§3).
howto="$here/HOW-TO-INSTALL.txt"
[ "$asio" = 1 ] && howto="$here/HOW-TO-INSTALL-ASIO.txt"
cp "$howto" "$out/HOW-TO-INSTALL.txt"
rm -f "$out/Align-Link-windows.zip"
# Windows' own tar (bsdtar, in System32 since Windows 10 1803) writes the zip, with no extra tool and no console window.
(cd "$out" && /c/Windows/System32/tar.exe -a -c -f Align-Link-windows.zip "Align Link.exe" HOW-TO-INSTALL.txt)
sha256sum "$out/Align-Link-windows.zip"
