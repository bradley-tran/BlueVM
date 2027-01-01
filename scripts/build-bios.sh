#!/usr/bin/env bash
# Build the legacy BIOS firmware (SeaBIOS) and VGA BIOS (SeaVGABIOS) that
# BlueVM contains, and extract its 8x16 CP437 font. Run it on Ubuntu or in WSL.
# It needs git, make, gcc, binutils and python3, and writes
# crates/vmm/firmware/{bios.bin,vgabios.bin,vgafont16.bin,BIOS-LICENSE.txt}.
#
#   bash scripts/build-bios.sh [work folder]
#
# The work folder must not exist. By default it is a temporary one, which the
# script removes in the end.
set -euo pipefail

TAG=rel-1.17.0
COMMIT=b52ca86e094d19b58e2304417787e96b940e39c6

target=$(cd "$(dirname "$0")/.." && pwd)/crates/vmm/firmware
patch=$(cd "$(dirname "$0")" && pwd)/build-bios.patch
if [ $# -gt 0 ]; then
    work=$1
    mkdir "$work"
    work=$(cd "$work" && pwd)
else
    work=$(mktemp -d /var/tmp/bluevm-bios.XXXXXXXX)
    trap 'rm -rf "$work"' EXIT
fi
cd "$work"

git -c advice.detachedHead=false clone --quiet --depth 1 --branch "$TAG" \
    https://git.seabios.org/seabios.git
cd seabios
[ "$(git rev-parse HEAD)" = "$COMMIT" ] || { echo "$TAG is another commit" >&2; exit 1; }
git apply --ignore-whitespace "$patch"

export PYTHON=python3
mkdir -p "$work/bin"
ln -sf "$(command -v python3)" "$work/bin/python"
export PATH="$work/bin:$PATH"
SOURCE_DATE_EPOCH=$(git log -1 --format=%ct)
export SOURCE_DATE_EPOCH

# Build 256 KiB SeaBIOS image for Q35 + AHCI + Virtio-blk/scsi + fw_cfg.
rm -rf out
cat > .config <<'EOF'
CONFIG_QEMU=y
CONFIG_QEMU_HARDWARE=y
CONFIG_ROM_SIZE=256
CONFIG_ATA=y
CONFIG_ATA_DMA=y
CONFIG_AHCI=y
CONFIG_VIRTIO_BLK=y
CONFIG_VIRTIO_SCSI=y
CONFIG_BOOT=y
CONFIG_BOOTMENU=y
CONFIG_BOOTORDER=y
CONFIG_KEYBOARD=y
CONFIG_MOUSE=y
CONFIG_PS2PORT=y
CONFIG_OPTIONROMS=y
CONFIG_FW_ROMFILE_LOAD=y
CONFIG_PMTIMER=y
CONFIG_DEBUG_IO=y
CONFIG_DEBUG_LEVEL=1
# CONFIG_FLOPPY is not set
# CONFIG_USB is not set
# CONFIG_XEN is not set
# CONFIG_SMM is not set
# CONFIG_S3_RESUME is not set
# CONFIG_TCGBIOS is not set
# CONFIG_LSI_SCSI is not set
# CONFIG_ESP_SCSI is not set
# CONFIG_MEGASAS is not set
# CONFIG_PVSCSI is not set
# CONFIG_MPT_SCSI is not set
# CONFIG_NVME is not set
# CONFIG_BOOTSPLASH is not set
# CONFIG_ACPI_DSDT is not set
EOF
make olddefconfig > ../bios-config.log 2>&1 || { tail -40 ../bios-config.log >&2; exit 1; }
make -j"$(nproc)" EXTRAVERSION="" VERSION="$TAG" out/bios.bin > ../bios-build.log 2>&1 \
    || { tail -60 ../bios-build.log >&2; exit 1; }

bios_size=$(wc -c < out/bios.bin)
[ "$bios_size" -eq 262144 ] || { echo "unexpected bios.bin size: $bios_size" >&2; exit 1; }

mkdir -p "$target"
cp out/bios.bin "$target/bios.bin"

# Build SeaVGABIOS for Bochs VBE display (1234:1111).
rm -rf out
cat > .config <<'EOF'
CONFIG_BUILD_VGABIOS=y
CONFIG_VGA_BOCHS=y
CONFIG_VGA_PCI=y
CONFIG_VGA_PCI_VENDOR=0x1234
CONFIG_VGA_PCI_DEVICE=0x1111
CONFIG_DEBUG_IO=y
CONFIG_DEBUG_LEVEL=1
EOF
make olddefconfig > ../vgabios-config.log 2>&1 || { tail -40 ../vgabios-config.log >&2; exit 1; }
make -j"$(nproc)" EXTRAVERSION="" VERSION="$TAG" out/vgabios.bin > ../vgabios-build.log 2>&1 \
    || { tail -60 ../vgabios-build.log >&2; exit 1; }

cp out/vgabios.bin "$target/vgabios.bin"

# Extract 256 x 16-byte CP437 8x16 glyphs from vgasrc/vgafonts.c.
python3 - vgasrc/vgafonts.c "$target/vgafont16.bin" <<'PY'
import re, sys
src_path, dst_path = sys.argv[1], sys.argv[2]
text = open(src_path, "r", encoding="utf-8").read()
m = re.search(r"u8\s+vgafont16\s*\[[^\]]*\]\s*[^=]*=\s*\{(.*?)\};", text, re.S)
if not m:
    sys.exit("could not find vgafont16 array in " + src_path)
body = re.sub(r"/\*.*?\*/", "", m.group(1), flags=re.S)
body = re.sub(r"//.*", "", body)
vals = [int(x, 0) for x in re.findall(r"0x[0-9a-fA-F]+|\b\d+\b", body)]
if len(vals) != 4096:
    sys.exit(f"expected 4096 bytes in vgafont16, found {len(vals)}")
open(dst_path, "wb").write(bytes(vals))
PY

{
    cat COPYING.LESSER
    printf '\n\nCOPYING:\n\n'
    cat COPYING
} | tr -d '\r' > "$target/BIOS-LICENSE.txt"

cd "$target"
sha256sum bios.bin vgabios.bin vgafont16.bin
