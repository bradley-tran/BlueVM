#!/usr/bin/env bash
# Build the UEFI firmware (OVMF) that BlueVM contains, with the small change in
# build-firmware.patch. Run it on Ubuntu or in WSL. It needs git, make, g++,
# python3 and uuid-dev, and writes
# crates/vmm/firmware/{code.fd,vars.fd,LICENSE.txt}.
#
#   bash scripts/build-firmware.sh [work folder]
#
# The work folder must not exist. By default it is a temporary one, which the
# script removes in the end. nasm and iasl are unpacked there if they are missing,
# so the script does not change the system.
set -euo pipefail

TAG=edk2-stable202611
COMMIT=556dcfb466e9f05affeaff881d738807f8156d3c
SUBMODULES=(
    BaseTools/Source/C/BrotliCompress/brotli
    MdeModulePkg/Library/BrotliCustomDecompressLib/brotli
    MdePkg/Library/BaseFdtLib/libfdt
    MdePkg/Library/MipiSysTLib/mipisyst
    CryptoPkg/Library/OpensslLib/openssl
    CryptoPkg/Library/MbedTlsLib/mbedtls
    SecurityPkg/DeviceSecurity/SpdmLib/libspdm
)
# Only what a VM of BlueVM can use.
OPTIONS=(
    -D FD_SIZE_4MB
    -D BUILD_SHELL=FALSE
    -D NETWORK_ENABLE=FALSE
    -D SECURE_BOOT_ENABLE=TRUE
    -D SMM_REQUIRE=FALSE
    -D TPM1_ENABLE=FALSE
    -D TPM2_ENABLE=TRUE
    -D CC_MEASUREMENT_ENABLE=FALSE
    -D PVSCSI_ENABLE=FALSE
    -D MPT_SCSI_ENABLE=FALSE
    -D LSI_SCSI_ENABLE=FALSE
    -D SDCARD_ENABLE=FALSE
)

target=$(cd "$(dirname "$0")/.." && pwd)/crates/vmm/firmware
patch=$(cd "$(dirname "$0")" && pwd)/build-firmware.patch
if [ $# -gt 0 ]; then
    work=$1
    mkdir "$work"
    work=$(cd "$work" && pwd)
else
    work=$(mktemp -d /var/tmp/bluevm-firmware.XXXXXXXX)
    trap 'rm -rf "$work"' EXIT
fi
cd "$work"

mkdir tools
for package in nasm:nasm iasl:acpica-tools; do
    command -v "${package%%:*}" > /dev/null || (
        cd tools
        apt-get download "${package##*:}"
        dpkg-deb -x "${package##*:}"_*.deb .
    )
done
export PATH="$work/tools/usr/bin:$PATH"

git -c advice.detachedHead=false clone --quiet --depth 1 --branch "$TAG" \
    https://github.com/tianocore/edk2.git
cd edk2
[ "$(git rev-parse HEAD)" = "$COMMIT" ] || { echo "$TAG is another commit" >&2; exit 1; }
git submodule --quiet update --init --depth 1 "${SUBMODULES[@]}"
git apply --ignore-whitespace "$patch"

export PYTHON_COMMAND=python3
# The same sources and tools give the same files.
SOURCE_DATE_EPOCH=$(git log -1 --format=%ct)
export SOURCE_DATE_EPOCH
make -C BaseTools -j"$(nproc)" > ../basetools.log 2>&1 || { tail -40 ../basetools.log >&2; exit 1; }
# This file reads the script's arguments and unset variables.
set --
set +u
. ./edksetup.sh > /dev/null
set -u
build -q -n "$(nproc)" -a X64 -b RELEASE -t GCC -p OvmfPkg/OvmfPkgX64.dsc "${OPTIONS[@]}" \
    > ../build.log 2>&1 || { tail -60 ../build.log >&2; exit 1; }

mkdir -p "$target"
cp Build/OvmfX64/RELEASE_GCC/FV/OVMF_CODE.fd "$target/code.fd"
cp Build/OvmfX64/RELEASE_GCC/FV/OVMF_VARS.fd "$target/vars.fd"
{
    cat License.txt
    printf '\n\nOvmfPkg/License.txt:\n\n'
    cat OvmfPkg/License.txt
    printf '\n\nCryptoPkg/Library/OpensslLib/openssl/LICENSE.txt:\n\n'
    cat CryptoPkg/Library/OpensslLib/openssl/LICENSE.txt
} | tr -d '\r' > "$target/LICENSE.txt"
cd "$target"
sha256sum code.fd vars.fd
