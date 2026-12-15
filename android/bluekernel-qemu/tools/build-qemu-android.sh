#!/usr/bin/env bash
#
# Cross-compile qemu-system-{aarch64,riscv64} for Android arm64 and drop the
# executables into the app's jniLibs directory.
#
# Android 10+ forbids exec() from app-writable storage, so the emulator has to
# live in the APK's native library directory. Files there must be named
# lib*.so, hence the rename at the end. Everything is linked statically against
# glib/pixman so the binary has no extra shared-object dependencies beyond
# bionic's libc/libm/libdl/liblog.
#
# Requirements (host):
#   * Android NDK r26+ (ANDROID_NDK_HOME or --ndk)
#   * mesh: meson, ninja, pkg-config, python3, curl, tar
#   * ~8 GiB free disk and a network connection for the source tarballs
#
# Usage:
#   ./build-qemu-android.sh --ndk ~/Android/Sdk/ndk/26.3.11579264
#   ./build-qemu-android.sh --ndk ... --targets aarch64
#   ./build-qemu-android.sh --ndk ... --qemu-version 9.2.2 --jobs 8
#
# This script is the packaging recipe, not a prebuilt bundle: QEMU is GPLv2 and
# the resulting binaries are build artifacts, which is why they are gitignored.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"

NDK="${ANDROID_NDK_HOME:-}"
API=28
QEMU_VERSION=9.2.2
GLIB_VERSION=2.80.5
PIXMAN_VERSION=0.44.2
TARGETS="aarch64,riscv64"
JOBS="$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo 4)"
WORK_DIR="${PROJECT_DIR}/.qemu-build"
OUT_DIR="${PROJECT_DIR}/app/src/main/jniLibs/arm64-v8a"

usage() {
    sed -n '2,40p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
    exit "${1:-0}"
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --ndk) NDK="$2"; shift 2 ;;
        --api) API="$2"; shift 2 ;;
        --qemu-version) QEMU_VERSION="$2"; shift 2 ;;
        --glib-version) GLIB_VERSION="$2"; shift 2 ;;
        --pixman-version) PIXMAN_VERSION="$2"; shift 2 ;;
        --targets) TARGETS="$2"; shift 2 ;;
        --jobs|-j) JOBS="$2"; shift 2 ;;
        --work) WORK_DIR="$2"; shift 2 ;;
        --out) OUT_DIR="$2"; shift 2 ;;
        -h|--help) usage 0 ;;
        *) echo "unknown option: $1" >&2; usage 1 ;;
    esac
done

if [[ -z "${NDK}" || ! -d "${NDK}" ]]; then
    echo "error: set ANDROID_NDK_HOME or pass --ndk <path>" >&2
    exit 1
fi

HOST_TAG="linux-x86_64"
case "$(uname -s)" in
    Darwin) HOST_TAG="darwin-x86_64" ;;
esac
TOOLCHAIN="${NDK}/toolchains/llvm/prebuilt/${HOST_TAG}"
if [[ ! -d "${TOOLCHAIN}" ]]; then
    echo "error: NDK toolchain not found at ${TOOLCHAIN}" >&2
    exit 1
fi

for tool in meson ninja pkg-config python3 curl tar; do
    command -v "${tool}" >/dev/null 2>&1 || {
        echo "error: ${tool} is required on the host" >&2
        exit 1
    }
done

PREFIX="${WORK_DIR}/prefix"
SRC="${WORK_DIR}/src"
BUILD="${WORK_DIR}/build"
WRAP="${WORK_DIR}/toolchain"
STUBS="${WORK_DIR}/pc-stubs"
mkdir -p "${PREFIX}" "${SRC}" "${BUILD}" "${WRAP}" "${STUBS}" "${OUT_DIR}"

# Provide stub pkg-config files for libs that live in bionic libc but don't ship
# their own .pc in the NDK sysroot.
cat > "${STUBS}/iconv.pc" <<'EOF'
prefix=/android
exec_prefix=${prefix}
libdir=${exec_prefix}/lib
includedir=${prefix}/include
Name: iconv
Description: iconv (provided by bionic libc)
Version: 0
Libs: -lc
Cflags:
EOF

# QEMU's configure derives every binutil from --cross-prefix. The NDK only ships
# clang wrappers with an API suffix plus the unsuffixed LLVM binutils, so build a
# stable prefix directory that looks like a traditional GNU cross toolchain.
CLANG="${TOOLCHAIN}/bin/aarch64-linux-android${API}-clang"
CLANGXX="${TOOLCHAIN}/bin/aarch64-linux-android${API}-clang++"
[[ -x "${CLANG}" ]] || { echo "error: ${CLANG} missing" >&2; exit 1; }

ln -sf "${CLANG}"    "${WRAP}/aarch64-linux-android-gcc"
ln -sf "${CLANGXX}"  "${WRAP}/aarch64-linux-android-g++"
ln -sf "${TOOLCHAIN}/bin/llvm-ar"      "${WRAP}/aarch64-linux-android-ar"
ln -sf "${TOOLCHAIN}/bin/llvm-ranlib"  "${WRAP}/aarch64-linux-android-ranlib"
ln -sf "${TOOLCHAIN}/bin/llvm-strip"   "${WRAP}/aarch64-linux-android-strip"
ln -sf "${TOOLCHAIN}/bin/llvm-nm"      "${WRAP}/aarch64-linux-android-nm"
ln -sf "${TOOLCHAIN}/bin/llvm-objcopy" "${WRAP}/aarch64-linux-android-objcopy"
ln -sf "${TOOLCHAIN}/bin/llvm-objdump" "${WRAP}/aarch64-linux-android-objdump"
ln -sf "${TOOLCHAIN}/bin/llvm-readelf" "${WRAP}/aarch64-linux-android-readelf"
ln -sf "/usr/bin/pkg-config" "${WRAP}/aarch64-linux-android-pkg-config"
ln -sf "/usr/bin/pkg-config" "${WRAP}/pkg-config"
CROSS="${WRAP}/aarch64-linux-android-"

CROSS_FILE="${WORK_DIR}/android-aarch64.ini"
cat > "${CROSS_FILE}" <<EOF
[binaries]
c = '${CLANG}'
cpp = '${CLANGXX}'
ar = '${TOOLCHAIN}/bin/llvm-ar'
strip = '${TOOLCHAIN}/bin/llvm-strip'
pkg-config = ['build_machine', '/usr/bin/pkg-config']

[host_machine]
system = 'android'
cpu_family = 'aarch64'
cpu = 'aarch64'
endian = 'little'

[properties]
needs_exe_wrapper = true

[built-in options]
c_args = ['-fPIC', '-O2', '-DANDROID', '-U__ANDROID_API__', '-D__ANDROID_API__=${API}', '-Wno-error=macro-redefined', '-Wno-error=unknown-warning-option', '-Wno-error=unused-command-line-argument', '-Wno-error=ignored-optimization-argument']
cpp_args = ['-fPIC', '-O2', '-DANDROID', '-U__ANDROID_API__', '-D__ANDROID_API__=${API}', '-Wno-error=macro-redefined', '-Wno-error=unknown-warning-option', '-Wno-error=unused-command-line-argument', '-Wno-error=ignored-optimization-argument']
c_link_args = ['-Wl,-z,max-page-size=16384', '-pie']
cpp_link_args = ['-Wl,-z,max-page-size=16384', '-pie']
EOF

download() {
    local url="$1" dest="$2"
    if [[ ! -f "${dest}" ]]; then
        echo "==> downloading ${url}"
        curl -fL --retry 3 -o "${dest}.part" "${url}"
        mv "${dest}.part" "${dest}"
    fi
}

# Android NDK lacks a standalone libiconv/iconv.h; bionic only exposes
# iconv_* via <android/iconv.h> from API 28 and the symbols are available
# through libc. GLib has no meson option to skip iconv, so patch out the
# unconditional dependency('iconv') call.
patch_glib_for_android() {
    local glib_src="${SRC}/glib-${GLIB_VERSION}"
    local patched="${WORK_DIR}/.glib.android_patched"
    if [[ ! -f "${patched}" ]]; then
        echo "==> patching glib for Android iconv stub"
        sed -i "s|^  libiconv = dependency('iconv')|  libiconv = []  # patched for Android|g" \
            "${glib_src}/meson.build"
        touch "${patched}"
    fi
}

export PKG_CONFIG_PATH="${STUBS}:${PREFIX}/lib/pkgconfig"
export PKG_CONFIG_LIBDIR="${STUBS}:${PREFIX}/lib/pkgconfig"
export CC="${CLANG}"
export CXX="${CLANGXX}"
export AR="${TOOLCHAIN}/bin/llvm-ar"
export RANLIB="${TOOLCHAIN}/bin/llvm-ranlib"

# glib and pixman are linked statically: a QEMU binary that depends on a dozen
# versioned .so files cannot be shipped through jniLibs (Android only extracts
# lib*.so, while DT_NEEDED names carry the .so.0 suffix).
build_glib() {
    local tarball glib_src
    tarball="${SRC}/glib-${GLIB_VERSION}.tar.xz"
    glib_src="${SRC}/glib-${GLIB_VERSION}"
    download "https://download.gnome.org/sources/glib/${GLIB_VERSION%.*}/glib-${GLIB_VERSION}.tar.xz" "${tarball}"
    [[ -d "${glib_src}" ]] || tar -C "${SRC}" -xf "${tarball}"
    patch_glib_for_android

    echo "==> building glib ${GLIB_VERSION}"
    meson setup "${BUILD}/glib" "${glib_src}" \
        --cross-file "${CROSS_FILE}" \
        --prefix "${PREFIX}" \
        --libdir lib \
        --default-library static \
        -Dtests=false \
        -Dintrospection=disabled \
        -Dselinux=disabled \
        -Dlibmount=disabled \
        -Dnls=disabled \
        -Dglib_debug=disabled \
        --wrap-mode=default
    ninja -C "${BUILD}/glib" -j "${JOBS}"
    ninja -C "${BUILD}/glib" install
}

build_pixman() {
    local tarball pixman_src
    tarball="${SRC}/pixman-${PIXMAN_VERSION}.tar.gz"
    pixman_src="${SRC}/pixman-${PIXMAN_VERSION}"
    download "https://cairographics.org/releases/pixman-${PIXMAN_VERSION}.tar.gz" "${tarball}"
    [[ -d "${pixman_src}" ]] || tar -C "${SRC}" -xf "${tarball}"

    echo "==> building pixman ${PIXMAN_VERSION}"
    meson setup "${BUILD}/pixman" "${pixman_src}" \
        --cross-file "${CROSS_FILE}" \
        --prefix "${PREFIX}" \
        --libdir lib \
        --default-library static \
        -Dtests=disabled \
        -Ddemos=disabled \
        -Dgtk=disabled \
        -Dopenmp=disabled
    ninja -C "${BUILD}/pixman" -j "${JOBS}"
    ninja -C "${BUILD}/pixman" install
}

TARGET_LIST=""
NINJA_TARGETS=""
case ",${TARGETS}," in
    *,aarch64,*)
        TARGET_LIST="${TARGET_LIST} aarch64-softmmu"
        NINJA_TARGETS="${NINJA_TARGETS} qemu-system-aarch64"
        ;;
esac
case ",${TARGETS}," in
    *,riscv64,*)
        TARGET_LIST="${TARGET_LIST} riscv64-softmmu"
        NINJA_TARGETS="${NINJA_TARGETS} qemu-system-riscv64"
        ;;
esac
TARGET_LIST="${TARGET_LIST# }"
NINJA_TARGETS="${NINJA_TARGETS# }"
if [[ -z "${TARGET_LIST}" ]]; then
    echo "error: --targets must contain aarch64 and/or riscv64" >&2
    exit 1
fi

build_qemu() {
    local tarball qemu_src
    tarball="${SRC}/qemu-${QEMU_VERSION}.tar.xz"
    qemu_src="${SRC}/qemu-${QEMU_VERSION}"
    download "https://download.qemu.org/qemu-${QEMU_VERSION}.tar.xz" "${tarball}"
    [[ -d "${qemu_src}" ]] || tar -C "${SRC}" -xf "${tarball}"

    echo "==> configuring qemu ${QEMU_VERSION} (${TARGET_LIST})"
    mkdir -p "${BUILD}/qemu"
    (
        cd "${BUILD}/qemu"
        BUILD_CC="${BUILD_CC:-$(command -v gcc || command -v cc || echo cc)}"
        HOST_CC="${CLANG}"
        "${qemu_src}/configure" \
            --cc="${HOST_CC}" \
            --cross-prefix="${CROSS}" \
            --host-cc="${BUILD_CC}" \
            --target-list="${TARGET_LIST}" \
            --prefix="${PREFIX}" \
            --enable-tcg \
            --disable-kvm \
            --disable-xen \
            --disable-werror \
            --disable-gtk \
            --disable-sdl \
            --disable-vnc \
            --disable-spice \
            --disable-opengl \
            --disable-docs \
            --disable-tools \
            --disable-guest-agent \
            --disable-capstone \
            --disable-curl \
            --disable-gnutls \
            --disable-nettle \
            --disable-brlapi \
            --disable-seccomp \
            --disable-vhost-kernel \
            --disable-vhost-net \
            --disable-vhost-user \
            --disable-vhost-user-blk-server \
            --disable-vhost-vdpa \
            --disable-vhost-crypto \
            --disable-vfio-user-server \
            --disable-virtfs \
            --extra-cflags="-I${PREFIX}/include -O2 -fPIC" \
            --extra-ldflags="-L${PREFIX}/lib -Wl,-z,max-page-size=16384 -lpixman-1 -lpcre2-8 -pthread -lm -ldl"
        ninja -j "${JOBS}" ${NINJA_TARGETS}
    )
}

verify_and_install() {
    local bin name
    for bin in "${BUILD}/qemu"/qemu-system-*; do
        [[ -x "${bin}" ]] || continue
        name="$(basename "${bin}")"
        "${TOOLCHAIN}/bin/llvm-strip" --strip-all "${bin}"
        cp "${bin}" "${OUT_DIR}/lib${name}.so"
        echo "==> installed ${OUT_DIR}/lib${name}.so"
        echo "    dynamic dependencies:"
        "${TOOLCHAIN}/bin/llvm-readelf" -d "${bin}" |
            awk '/NEEDED/ {print "      " $NF}' || true
    done
}

build_glib
build_pixman
build_qemu
verify_and_install

echo
echo "Done. Rebuild the APK so the new native executables are packaged:"
echo "  (cd ${PROJECT_DIR} && ./gradlew assembleDebug)"
