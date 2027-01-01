# Linux guests

## Use another Linux ISO

BlueVM can start other x86-64 Linux ISOs, but it cannot verify them. Choose the ISO in **New VM** and select **Use this unverified image**, or pass `--allow-unverified`:

```powershell
.\bluevm.exe create Mint --iso .\linuxmint-27-cinnamon-64bit.iso --allow-unverified
.\bluevm.exe info Mint
```

BlueVM records the SHA-256 of the file when you create the VM and shows it in the manager and in `info`. **Compare it with the publisher's checksum before you install.** BlueVM checks the file against the recorded hash before each live boot, so a changed file is refused. A damaged copy of a verified installer is refused too, even with `--allow-unverified`.

By default, BlueVM starts Linux directly, without firmware or a boot menu. If it cannot, or if you want a boot menu, use [UEFI firmware](#uefi-firmware) instead.

With direct start, BlueVM starts the first entry in the ISO's own menu that has a kernel and an initrd. For MX Linux, it takes the entry with systemd. After installation, it starts the entry that the installed system would boot by default. If you change `GRUB_DEFAULT`, use `saved` or the ID or title of an entry, because BlueVM ignores positions such as `1>2`. The default partitions of most installers work, because BlueVM reads:

- **File systems:** ext4, XFS, Btrfs with its subvolumes and snapshots, and FAT for a separate `/boot`. They can be on LVM volumes.
- **Boot menus:** GRUB, Limine, Syslinux and Boot Loader Specification entries.
- **[Encrypted disks](security.md#disk-encryption)** need a separate `/boot` without encryption, because BlueVM cannot unlock the kernel.

If BlueVM cannot start the installed system, it starts the installer again and explains what it found on the disk in the manager and in `last-error.txt`.

| Guest | What to expect |
| --- | --- |
| Linux Mint 27 Cinnamon, Fedora KDE 45 | Tested with the default installation. |
| AlmaLinux 10.3 | Tested with the default installation: XFS on LVM. |
| openSUSE Tumbleweed 20261223 | Tested with the default installation: Btrfs with snapshots. After `snapper rollback`, BlueVM starts the system that you went back to. |
| Arch Linux 2026.12.01 | Tested with `archinstall`, its suggested partitions, Btrfs and GRUB. |
| CachyOS 261123 | Tested with the default installation: Btrfs and Limine. |
| MX Linux 25.4 Fluxbox | Tested with a regular installation on the entire disk. The live session does not mount shared folders by itself. |
| Debian 13.8 network installer | Tested with the default installation. |
| Pop!_OS 26.04 | Tested with the default installation, with and without encryption. Its COSMIC desktop does not follow the [display scaling](display-and-sound.md#display-scaling) or the size of the window. |
| Other distributions | Not tested. Without systemd, [mount shared folders](clipboard-and-files.md#shared-folders) yourself. |
| BSD (FreeBSD, GhostBSD, OpenBSD, NetBSD) | Supported via UEFI or legacy BIOS firmware. See [BSD guests](#bsd-guests). |

For Windows, see [Windows 11 guests](windows-guests.md).

## UEFI firmware

A new VM can also start like a PC. Its UEFI firmware then runs the boot loader of the ISO or the disk, which shows its own menu. Choose **UEFI** under **Firmware** in **New VM**, or use the CLI:

```powershell
.\bluevm.exe create Arch --iso .\archlinux-2026.12.01-x86_64.iso --allow-unverified --firmware uefi
```

| | Direct start (default) | UEFI |
| --- | --- | --- |
| **Boot menu** | None. BlueVM picks the entry. | The guest's own, for example to choose an older kernel. |
| **What can start** | The [layouts that BlueVM reads](#use-another-linux-iso) | Every x86-64 Linux with a boot loader for UEFI, also systemd-boot and unified kernel images |
| **Start** | Nothing waits | The firmware waits 2 seconds, and most boot menus about 5 more |

If an ISO has no menu entry that BlueVM can start directly, **New VM** selects UEFI and says why. The CLI refuses and names the option. **You cannot change the firmware of a VM later.** Clones and snapshots keep it.

- **Firmware menu:** press **Esc** once while the BlueVM console shows the TianoCore logo, for about two seconds after the start. The console passes keys to the firmware and the boot menu without a click if it is the active window. Choose another boot loader there, or **EFI Firmware Setup** to change the order, as on a PC. BlueVM keeps these settings beside the disk. Snapshots and clones have their own copy.
- **Installation:** until the disk has a boot loader, the firmware starts the ISO. From then on, the VM has no ISO. If an installation breaks off after it has written its boot loader, create a new VM. If Ubuntu stops at its logo when it restarts after the installation, press **Enter**.
- **MX Linux** looks for its files only on USB and CD drives. Use direct start for its ISO. Or select an entry in its menu, press **e**, add `from=all` to the end of the line that starts with `linux`, and press **F10**.
- **Shared folders** mount by themselves if the guest has systemd 254 or newer. In older guests, add the line from [Shared folders](clipboard-and-files.md#shared-folders) to `/etc/fstab`.
- **Larger disk:** BlueVM extends the root partition only if it can read the guest's boot menu, and the guest extends the file system only with systemd 256 or newer. Otherwise the manager says what to run in the guest.
- **`serial.log`** contains the messages of the firmware and boot loader, but usually none of the kernel. To see them, start the guest's kernel with `console=ttyS0`.
- **The guest sees KVM.** `systemd-detect-virt` prints `kvm`, because the firmware and Linux only trust the clocks of hypervisors that they know. None of KVM's features are available.
- **Not available:** network boot and systems other than Linux, [Windows](windows-guests.md) and simple real-mode BIOS images. The [faster Ubuntu installation](#ubuntu-installation-speed) needs direct start.

**v0.20 and older stop listing the whole library once it contains a VM with UEFI firmware.** Existing VMs do not change.

BlueVM contains the firmware OVMF from the [TianoCore EDK II](https://github.com/tianocore/edk2) project, built by [build-firmware.sh](../scripts/build-firmware.sh) with one [small change](../scripts/build-firmware.patch). Its [license](../crates/vmm/firmware/LICENSE.txt) is BSD-2-Clause-Patent, and it includes OpenSSL under Apache-2.0.

## Legacy BIOS

A new VM can also start with a legacy PC BIOS (SeaBIOS + SeaVGABIOS), for BIOS-only Linux ISOs (isolinux, GRUB on MBR, or non-hybrid El Torito CDs), MBR-installed disks, or older x64 Windows guests:

```powershell
.\bluevm.exe create Legacy --iso .\legacy.iso --allow-unverified --firmware bios
```

| | Direct start (default) | UEFI | Legacy BIOS |
| --- | --- | --- | --- |
| **Boot menu** | None. BlueVM picks the entry. | The guest's own (GPT/ESP) | SeaBIOS + MBR / El Torito |
| **Early display** | Software / Virtio GPU | GOP / Bochs framebuffer | 80×25 / 80×50 VGA text mode and 16/24/32 bpp VBE |
| **TPM / Secure Boot** | No | Optional | No |

- **Boot menu:** press **Esc** while SeaBIOS waits (about 2 seconds). The console forwards keys without a click until the guest starts its tablet driver.
- **Installation CD-ROM:** Linux BIOS guests attach the installer ISO as a `virtio-scsi` CD-ROM (`/dev/sr0`) so non-hybrid El Torito images boot directly.
- **Legacy PCI-IDE drives (ReactOS / older systems):** pass `--firmware bios --ide on` (or check **Legacy IDE drives** in **New VM**) to emulate an Intel PIIX3 IDE controller (`8086:7010`) with an ATA disk, ATAPI CD-ROM, Bus Master DMA, and Intel HDA audio (`8086:293e`). Unsupported VirtIO devices (tablet, shared folders, console/clipboard, RNG, and memory balloon) are omitted in IDE mode so ReactOS does not prompt for missing drivers. ReactOS ISOs select BIOS, IDE, and the **Software framebuffer** automatically.
- **Windows 7 / 8 / 8.1 / 10:** Windows 7 requires BIOS firmware (pure OVMF has no CSM). See [Windows guests](windows-guests.md).
- **`serial.log`** captures SeaBIOS and SeaVGABIOS messages written to debug port `0x402`, plus any guest output written to `COM1`.
- **v0.28 and older show a note instead of a VM with BIOS firmware.** Existing Direct and UEFI VMs do not change.

BlueVM contains SeaBIOS and SeaVGABIOS `rel-1.17.0` from the [SeaBIOS](https://www.seabios.org) project, built by [build-bios.sh](../scripts/build-bios.sh). Its [license](../crates/vmm/firmware/BIOS-LICENSE.txt) is LGPL-3.0-or-later.

## BSD guests

BlueVM detects x86-64 **FreeBSD / GhostBSD**, **OpenBSD**, and **NetBSD** installation ISOs (including pure El Torito UEFI images):

- **Display and audio:** BSD guests default to the Bochs GOP/VBE **Software framebuffer** (`1234:1111`) and **Intel HD Audio** (`8086:293e`), which work with `vt_efifb`/`scfb`/`efifb`/`wsfb`/`genfb` and `snd_hda`/`azalia`/`hdaudio`.
- **Storage and network:** Installer ISOs attach as a `virtio-scsi` CD-ROM alongside the `virtio-blk` system disk and `virtio-net` adapter.
- **Memory:** GhostBSD LiveCD defaults to **6144 MiB** RAM (its `/init.sh` requires at least 4 GiB usable `hw.realmem` for its ZFS memdisk).
- **Input:** Captured PS/2 mouse mode supports the IntelliMouse scroll-wheel protocol.
- **Clipboard and file copy (FreeBSD / GhostBSD):** Use **Paste** (`Right Ctrl + V`) in the console toolbar for instant host-to-guest text pasting with zero setup. For full bidirectional text/image clipboard and file copy, click **Set up clipboard** in the console toolbar (or run `fetch -qo - http://10.0.2.1/bsd | sudo sh` inside the guest; on FreeBSD without `sudo`, run `su root -c 'fetch -qo - http://10.0.2.1/bsd | sh'`). It installs the zero-dependency X11 VDAgent bridge, loads `virtio_console`, configures `devfs` permissions, and registers XDG autostart.
- **Not built in:** VirtIO shared folders and automatic disk growth.

## Ubuntu installation speed

BlueVM shortens the wait while Ubuntu Desktop installs. There is nothing to configure:

- **Flushes are deferred while the ISO is attached.** BlueVM confirms a guest flush immediately. It forces the data to the drive once the disk has been idle for 30 seconds, and always when the VM stops. If Windows crashes or loses power during installation, delete the VM and install again. Once the system boots from its own disk, every flush is durable again. This applies to every guest.
- **Files are decompressed on every CPU.** A helper in the live session reads the files just ahead of the installer's single-threaded copy. The installer still reads, checks and writes every file itself.
- **Updates are selected faster.** The installer runs Ubuntu's own `unattended-upgrades` with repeated package lookups kept in memory. It chooses and installs the same packages.
- **Startup and shutdown waits are shorter.** BlueVM checks the ISO's SHA-256 before each live boot, so the guest does not check the media again. A live desktop that ignores the shutdown request is stopped after 10 seconds instead of 90.

The helpers are added to the initrd in memory and run only in the live session. The ISO is not modified, and nothing from BlueVM is added to the installed system. Their source is in [crates/vmm/src/live](../crates/vmm/src/live).

Installation also depends on the network and on the drive that holds the VM. An installation with updates downloads about 540 MB. If the default library is on a slow or nearly full drive, [set `BLUEVM_HOME`](../README.md#limits-and-troubleshooting) to a folder on a faster one before creating the VM.
