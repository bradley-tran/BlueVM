#!/bin/bash
# Makes the volumes that volume_tests.rs reads. Run it as root in a disposable
# Debian 13 guest that has the network: bash make.sh OUTPUT_DIRECTORY
set -eux
out=$(realpath "$1")
export DEBIAN_FRONTEND=noninteractive LC_ALL=C
apt-get update > /dev/null
apt-get install -y --no-install-recommends btrfs-progs dosfstools lvm2 python3 xfsprogs zstd > /dev/null
work=$(mktemp -d)
cd "$work"
mkdir mnt

# A file with known contents: fill NAME PATH BYTES
cat > fill.py << 'END'
import os, sys
def data(name, size):
    lines = b"".join(b"%s %08d\n" % (name.encode(), i) for i in range(size // 9 + 1))
    return lines[:size]
if __name__ == "__main__":
    name, path, size = sys.argv[1], sys.argv[2], int(sys.argv[3])
    # Several files that grow in turns end up in several pieces.
    pieces = int(sys.argv[4]) if len(sys.argv) > 4 else 1
    all, step = data(name, size), -(-size // pieces)
    with open(path, "wb") as f, open(path + ".gap", "wb") as gap:
        for at in range(0, size, step):
            for file, part in ((f, all[at:at + step]), (gap, b"gap " * 1024)):
                file.write(part)
                file.flush()
                os.fsync(file.fileno())
    os.remove(path + ".gap")
END
fill() { python3 fill.py "$@"; }

# Only the blocks that are not empty: offset, length, bytes.
cat > pack.py << 'END'
import struct, sys
with open(sys.argv[1], "rb") as f, open(sys.argv[2], "wb") as out:
    at, run, start = 0, [], 0
    def flush():
        if run:
            data = b"".join(run)
            out.write(struct.pack("<QI", start, len(data)) + data)
    while block := f.read(4096):
        if block.count(0) != len(block):
            if not run:
                start = at
            run.append(block)
        else:
            flush()
            run = []
        at += len(block)
    flush()
END
pack() {
    python3 pack.py "$1" "$1.packed"
    zstd -q -19 -f "$1.packed" -o "$out/${1%.img}.zst"
}
image() { truncate -s "$2" "$1"; }

# AlmaLinux: /boot on XFS with Boot Loader Specification entries.
image xfs.img 300M
mkfs.xfs -q -L boot xfs.img
mount -o loop xfs.img mnt
mkdir -p mnt/grub2 mnt/loader/entries mnt/many mnt/a/b
fill kernel mnt/vmlinuz-6.12.0-124.el10.x86_64 300000
fill initramfs mnt/initramfs-6.12.0-124.el10.x86_64.img 900000 40
cat > mnt/loader/entries/0123456789abcdef0123456789abcdef-6.12.0-124.el10.x86_64.conf << 'END'
title AlmaLinux (6.12.0-124.el10.x86_64) 10.3
version 6.12.0-124.el10.x86_64
linux /vmlinuz-6.12.0-124.el10.x86_64
initrd /initramfs-6.12.0-124.el10.x86_64.img $tuned_initrd
options root=/dev/mapper/almalinux-root ro rd.lvm.lv=almalinux/root $tuned_params
grub_users $grub_users
grub_arg --unrestricted
grub_class almalinux
END
printf 'set default="${saved_entry}"\ninsmod blscfg\nblscfg\n' > mnt/grub2/grub.cfg
grub='saved_entry=0123456789abcdef0123456789abcdef-6.12.0-124.el10.x86_64'
printf '# GRUB Environment Block\n%s\n' "$grub" > mnt/grub2/grubenv
# Directories in all of their forms, and links that must not leave the volume.
(cd mnt/many && seq -f 'file-with-a-longer-name-%05g' 3000 | xargs touch)
echo found > mnt/many/last
ln -s ../../../../many/last mnt/a/b/up
ln -s /a/b/up mnt/a/absolute
ln -s "$(printf './%.0s' {1..450})a/absolute" mnt/long
ln -s loop mnt/loop
ln -s /nowhere mnt/dangling
truncate -s 1M mnt/sparse
printf end >> mnt/sparse
truncate -s 600M mnt/huge
umount mnt
pack xfs.img

# The same volume after a crash: the last changes are only in its log.
cp --sparse=always xfs.img xfs-log.img
mount -o loop xfs-log.img mnt
mv mnt/many/last mnt/many/moved
rm mnt/dangling
fill kernel mnt/vmlinuz-new 5000
xfs_io -x -c 'shutdown -f' mnt
umount mnt
pack xfs-log.img

# openSUSE: the default subvolume is a snapshot, the kernel is behind a link.
image btrfs.img 200M
mkfs.btrfs -q btrfs.img
mount -o loop,compress-force=zstd btrfs.img mnt
btrfs -q subvolume create mnt/@
mkdir -p mnt/@/.snapshots/1
btrfs -q subvolume create mnt/@/.snapshots/1/snapshot
root=mnt/@/.snapshots/1/snapshot
modules=usr/lib/modules/7.0.3-1-default
mkdir -p $root/boot/grub2 $root/$modules
fill kernel $root/$modules/vmlinuz 300000
fill initrd $root/boot/initrd-7.0.3-1-default 900000 40
ln -s ../$modules/vmlinuz $root/boot/vmlinuz-7.0.3-1-default
ln -s vmlinuz-7.0.3-1-default $root/boot/vmlinuz
ln -s initrd-7.0.3-1-default $root/boot/initrd
cat > $root/boot/grub2/grub.cfg << 'END'
menuentry 'openSUSE Tumbleweed' --class opensuse --id opensuse-simple {
	load_video
	linux /boot/vmlinuz-7.0.3-1-default root=UUID=0b1c security=selinux quiet
	initrd /boot/initrd-7.0.3-1-default
}
END
for kind in zlib lzo zstd; do
    fill $kind $root/$kind.tmp 200000
    btrfs -q filesystem defragment -c$kind $root/$kind.tmp
    mv $root/$kind.tmp $root/$kind
done
btrfs property set $root/usr compression none || true
echo small > $root/small
truncate -s 1M $root/sparse
printf end >> $root/sparse
btrfs subvolume set-default "$(btrfs inspect-internal rootid $root)" mnt
umount mnt
pack btrfs.img

# Arch or CachyOS: @ is no default subvolume, and GRUB starts at the top level.
image btrfs-at.img 200M
mkfs.btrfs -q btrfs-at.img
mount -o loop btrfs-at.img mnt
btrfs -q subvolume create mnt/@
btrfs -q subvolume create mnt/@home
mkdir -p mnt/@/boot/grub
fill kernel mnt/@/boot/vmlinuz-linux 300000
fill initramfs mnt/@/boot/initramfs-linux.img 900000
cat > mnt/@/boot/grub/grub.cfg << 'END'
menuentry 'Arch Linux' --class arch {
	linux	/@/boot/vmlinuz-linux root=UUID=0b1c rw rootflags=subvol=@ loglevel=3
	initrd	/@/boot/initramfs-linux.img
}
END
umount mnt
pack btrfs-at.img

# Arch: /boot on FAT32.
image fat.img 64M
mkfs.fat -F 32 -s 1 -n BOOT fat.img > /dev/null
mount -o loop fat.img mnt
mkdir -p mnt/grub mnt/EFI/BOOT mnt/many
fill kernel mnt/vmlinuz-linux 300000
fill initramfs mnt/initramfs-linux.img 900000 40
(cd mnt/many && seq -f 'file-with-a-longer-name-%05g' 200 | xargs touch)
cat > mnt/grub/grub.cfg << 'END'
menuentry 'Arch Linux' --class arch {
	linux	/vmlinuz-linux root=PARTUUID=0b1c zswap.enabled=0 rw rootfstype=ext4
	initrd	/initramfs-linux.img
}
END
umount mnt
pack fat.img

# LVM: a root in two pieces, and volumes that cannot hold a /boot.
image lvm.img 96M
loop=$(losetup -f --show lvm.img)
pvcreate -q "$loop"
vgcreate -q -s 1M bluevmtest "$loop"
new() { lvcreate -q -y -Wn -Zn --setautoactivation n "$@"; }
new -L 8M -n first bluevmtest
new -L 8M -n swap bluevmtest
lvcreate -q -y -L 16M -T bluevmtest/pool -V 32M -n thin
lvextend -q -L 24M bluevmtest/first
lvrename -q bluevmtest first root
lvchange -ay bluevmtest/root
vgmknodes
mkfs.ext4 -q -O ^has_journal /dev/bluevmtest/root
mount /dev/bluevmtest/root mnt
mkdir -p mnt/boot/grub
fill kernel mnt/boot/vmlinuz-6.12.1 300000
fill initrd mnt/boot/initrd.img-6.12.1 9000000
cat > mnt/boot/grub/grub.cfg << 'END'
menuentry 'Debian GNU/Linux' {
	linux	/boot/vmlinuz-6.12.1 root=/dev/mapper/bluevmtest-root ro quiet
	initrd	/boot/initrd.img-6.12.1
}
END
lvs -a -o +seg_start_pe,seg_pe_ranges bluevmtest
umount mnt
vgchange -q -an bluevmtest
losetup -d "$loop"
pack lvm.img
ls -l "$out"
