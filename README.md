# BlueVM

BlueVM is an experimental virtual machine manager for Windows. Its Rust engine runs 1-8 x86-64 virtual CPUs on [Windows Hypervisor Platform](https://learn.microsoft.com/en-us/virtualization/api/hypervisor-platform/hypervisor-platform) (WHP). The iced desktop manager and the `bluevm` CLI use the same local VM library.

## Install Linux

1. Enable CPU virtualization in firmware. Run `optionalfeatures.exe`, select **Windows Hypervisor Platform**, then restart Windows if prompted.
2. Extract the Windows x64 ZIP. Keep `bluevm-gui.exe`, `bluevm.exe` and `bluevm-runner.exe` together. From PowerShell in that folder, run `.\bluevm.exe doctor`. This executes a tiny guest and checks its serial output.
3. Choose one of the three verified amd64 installers below, or [use another Linux ISO](#use-another-linux-iso). **Download ISO** in the manager opens the publisher's URL in your browser. You can also run `bluevm images --json` to see exact filenames, sizes, SHA-256 hashes, URLs and default memory settings. BlueVM checks the size and SHA-256 of your local file when you create a VM, change the installer path or boot live media. Renamed files work.

| Installer | Default RAM | Official checksums |
| --- | --- | --- |
| [Debian Live 13.8.0 Xfce](https://cdimage.debian.org/debian-cd/13.8.0-live/amd64/iso-hybrid/debian-live-13.8.0-amd64-xfce.iso) | 4096 MiB | [Debian SHA256SUMS](https://cdimage.debian.org/debian-cd/13.8.0-live/amd64/iso-hybrid/SHA256SUMS) |
| [Ubuntu Desktop 26.04.1 LTS](https://releases.ubuntu.com/26.04.1/ubuntu-26.04.1-desktop-amd64.iso) | 6144 MiB | [Ubuntu SHA256SUMS](https://releases.ubuntu.com/26.04.1/SHA256SUMS) |
| [Fedora Workstation 45](https://download.fedoraproject.org/pub/fedora/linux/releases/45/Workstation/x86_64/iso/Fedora-Workstation-Live-45-1.4.x86_64.iso) | 4096 MiB | [Fedora CHECKSUM](https://download.fedoraproject.org/pub/fedora/linux/releases/45/Workstation/x86_64/iso/Fedora-Workstation-45-1.4-x86_64-CHECKSUM) |

4. Open **bluevm-gui.exe**, choose **New VM**, name the VM and browse to the ISO or drop it onto the window. All guests default to 2 vCPUs, a 32 GiB sparse RAW disk on NTFS, a 1280×720 desktop, audio playback, bidirectional shared clipboard and IPv4 NAT. A manual memory choice takes precedence. For Ubuntu, BlueVM warns if you choose fewer than 2 vCPUs, less than 6144 MiB RAM or a disk under 25 GiB. You can still save the configuration. Leave enough free host space for the disk to grow.
5. Choose **Create VM**, then **Start VM**. Click the console to focus the guest keyboard. Press **Right Ctrl** to release input.
6. Install to the new virtual system disk `/dev/vda`. The read-only installer is `/dev/vdb`. To encrypt the disk, see [Disk encryption](#disk-encryption).
   - **Debian:** open **Install Debian** and choose **Erase disk**.
   - **Ubuntu:** select **Install Ubuntu**, **Interactive installation**, then **Erase disk and install Ubuntu**. LVM under **Advanced features** works too, but BlueVM cannot [enlarge the root](#give-a-vm-a-larger-disk) later.
   - **Fedora:** select **Install Fedora Linux** and keep **Use entire disk**. The default layout works: an ext4 `/boot` partition and a Btrfs root.
7. Complete installation and restart. BlueVM reads the installed kernel and matching initrd directly from the system disk, including after updates and snapshot restores. The ISO is no longer needed, and the VM gets an empty [DVD drive](#dvd-drive). Live-session changes are temporary.

Upgrade all three executables together. VMs from v0.1–v0.7 keep their Debian profile, resource settings, storage format and snapshots. Both configuration versions 1 and 2 support the `installer_id` field. The field identifies the original installer even after guest updates. BlueVM versions before v0.8 can lose this field when saving Ubuntu settings.

**v0.13 and older cannot list a library that contains a Fedora VM or a VM made from an unverified ISO.** They report an error instead of showing the other VMs. Existing Debian and Ubuntu VMs need no changes.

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
- **[Encrypted disks](#disk-encryption)** need a separate `/boot` without encryption, because BlueVM cannot unlock the kernel.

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
| Pop!_OS 26.04 | Tested with the default installation, with and without encryption. Its COSMIC desktop does not follow the [display scaling](#display-scaling) or the size of the window. |
| Other distributions | Not tested. Without systemd, [mount shared folders](#shared-folders) yourself. |
| BSD | Not supported. |

For Windows, see [Windows 11 guests](#windows-11-guests).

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
- **Shared folders** mount by themselves if the guest has systemd 254 or newer. In older guests, add the line from [Shared folders](#shared-folders) to `/etc/fstab`.
- **Larger disk:** BlueVM extends the root partition only if it can read the guest's boot menu, and the guest extends the file system only with systemd 256 or newer. Otherwise the manager says what to run in the guest.
- **`serial.log`** contains the messages of the firmware and boot loader, but usually none of the kernel. To see them, start the guest's kernel with `console=ttyS0`.
- **The guest sees KVM.** `systemd-detect-virt` prints `kvm`, because the firmware and Linux only trust the clocks of hypervisors that they know. None of KVM's features are available.
- **Not available:** network boot, legacy BIOS and systems other than Linux and [Windows](#windows-11-guests). The [faster Ubuntu installation](#ubuntu-installation-speed) needs direct start.

**v0.20 and older stop listing the whole library once it contains a VM with UEFI firmware.** Existing VMs do not change.

BlueVM contains the firmware OVMF from the [TianoCore EDK II](https://github.com/tianocore/edk2) project, built by [build-firmware.sh](scripts/build-firmware.sh) with one [small change](scripts/build-firmware.patch). Its [license](crates/vmm/firmware/LICENSE.txt) is BSD-2-Clause-Patent, and it includes OpenSSL under Apache-2.0.

## TPM and Secure Boot

VMs with UEFI firmware can have both, like a PC. They are on for new Windows VMs and off for new Linux VMs. Choose them under **Firmware** in **New VM**, or later in **Settings** while the VM is stopped. Or use the CLI:

```powershell
.\bluevm.exe create Fedora --iso .\Fedora-Workstation-Live-45-1.4.x86_64.iso --firmware uefi --tpm on --secure-boot on
.\bluevm.exe set Win11 --tpm on --secure-boot on
```

- **TPM 2.0:** keeps keys for the guest, for example the one that unlocks an encrypted disk without a password. It has its own file beside the disk, which only your Windows account on this PC can open. Snapshots and clones have their own copy.
- **Secure Boot:** the firmware only starts what Microsoft has signed. Debian, Ubuntu, Fedora and Windows are signed. Arch Linux, CachyOS and Pop!_OS are not, and stop with **Access Denied**. The firmware's own menu can change the setting too. BlueVM shows what is true after the VM has stopped.
- **Turning the TPM off deletes its keys.** The CLI asks first, and `--yes` skips the question. A guest that unlocks its disk with the TPM then needs its recovery key or password.
- **If BlueVM cannot open the TPM**, for example because someone copied the VM's folder to another PC, the VM does not start and says why. [Export the VM](#back-up-and-move-a-vm) instead, which takes the TPM along. Or turn the TPM off and on again to give it an empty one.

What they do not protect against:

- **An administrator of the guest can change the Secure Boot keys.** On a PC, a protected mode of the processor prevents that. Windows Hypervisor Platform does not have it.
- **Nobody can check from outside that the TPM is real.** It has no certificate of a manufacturer, so remote attestation fails.
- **Restoring a snapshot also takes the TPM back**, including its counters against guessed passwords.
- **Programs under your Windows account** can open the files of your VMs and read the memory of a running one.

**v0.22 and older stop listing the whole library once it contains a VM with a TPM or Secure Boot.** From v0.23 on, BlueVM lists a VM that it cannot read with a note instead, and the others keep working.

## Disk encryption

The guest can encrypt its own disk. Saved memory then contains the key, so BlueVM [encrypts that as well](#suspend-and-resume).

| Guest | How to encrypt |
| --- | --- |
| Ubuntu, Fedora, Pop!_OS | Choose encryption in the installer. Works with both kinds of firmware. |
| Debian | With direct start, use the network installer and its guided partitioning with encrypted LVM. It then fills the disk with random data, which takes its whole capacity on Windows. **Cancel** skips that. The installer on the live desktop also encrypts `/boot`, so it needs UEFI firmware. Its boot loader then takes about 25 seconds to check the password. |
| Windows 11 | See [BitLocker](#bitlocker). |

- **The password:** type it in the console at each start. Some systems, such as Ubuntu 26.04, Debian and Pop!_OS, ask before they can use the **Virtio GPU** display. The console then shows the question itself, or a hint if it does not know the question. The guest cannot show what you type.
- **Without a password:** in a VM with a TPM and UEFI firmware, Linux can unlock its disk by itself, for example with `systemd-cryptenroll`.
- **A larger disk:** BlueVM cannot enlarge an encrypted root. Use the tools of the guest.
- **BlueVM does not encrypt the virtual disk itself.** Without encryption in the guest, `disk.raw` and the layers are readable like any other file.

## CLI

Use a name or UUID. Run `bluevm --help` for options. Add `--json` for machine-readable results. Errors go to stderr with a nonzero exit code.

```powershell
.\bluevm.exe doctor
.\bluevm.exe images --json
.\bluevm.exe create Ubuntu --iso .\ubuntu-26.04.1-desktop-amd64.iso
.\bluevm.exe create Debian --iso .\debian-live-13.8.0-amd64-xfce.iso --cpus 2 --memory 4096 --disk 32
.\bluevm.exe create Fedora --iso .\Fedora-Workstation-Live-45-1.4.x86_64.iso
.\bluevm.exe list --json
.\bluevm.exe info Debian
.\bluevm.exe start Debian
.\bluevm.exe console Debian
.\bluevm.exe restart Debian
.\bluevm.exe suspend Debian
.\bluevm.exe forward add Debian 2222:22
.\bluevm.exe network Debian nat --join lab
.\bluevm.exe reclaim Debian
.\bluevm.exe rename Debian Work
.\bluevm.exe stop Work
.\bluevm.exe set Work --disk 64
.\bluevm.exe export Work D:\Backup\Work.bluevm
.\bluevm.exe disc insert Work .\rescue.iso
```

Closing either window or exiting the CLI leaves the VM running in the current Windows session. **Open console** or `console` reconnects. Shutdown and restart simulate the ACPI power button. Confirm shutdown inside the guest if prompted. GNOME powers off without asking. For a restart, the runner starts a fresh boot after shutdown. When you sign out of Windows, shut down or restart the PC, BlueVM [suspends running VMs](#suspend-and-resume), and [resumes them after you sign in](#resume-after-sign-in) if you turn that on.

Use `stop Debian --force` only when necessary. It cuts power and can lose guest data. `delete Debian` permanently removes a stopped VM and its disk after name confirmation. `--yes` skips the prompt.

You can rename a VM at any time with `rename`, or in **Settings** while it is running or stopped. The name in the Windows volume mixer changes at the next start. The guest keeps its own host name.

## Suspend and resume

Suspend saves the memory of a running VM to disk and stops it. Resume continues exactly where the guest left off, even after Windows has restarted. This works at any time, including during an installation. Choose **Suspend** and later **Resume** in the manager, or use the CLI:

```powershell
.\bluevm.exe suspend Debian
.\bluevm.exe start Debian
.\bluevm.exe discard Debian
```

`suspend` returns when everything is saved. `start` resumes a suspended VM. `discard` deletes the saved memory after confirmation, and `--yes` skips the prompt. The guest then loses everything it had not written to its disk, as after a power cut.

**BlueVM also suspends running VMs when you sign out, shut down or restart Windows.** Windows shows **Suspending `<VM name>`** until the VM is saved. If you choose to continue anyway, or Windows forces the shutdown, the guest loses power.

- **Disk space:** the saved memory is stored beside the virtual disk and needs up to the size of the VM's RAM. Memory that the guest never used takes no space. If there is not enough space, the VM continues to run, and the manager and `last-error.txt` give the reason.
- **Privacy:** the file `saved.state` holds the guest's memory, which can include passwords and keys. BlueVM encrypts it with a new key each time, and only your Windows account on this PC can open it. BlueVM deletes the file when the VM resumes. The memory of a running VM is not encrypted, and Windows can move parts of it to its page file.
- **Settings and clones** need a VM that is shut down, not suspended. Resume it and shut it down first, or discard its saved state. [Snapshots](#snapshots) also work while it is suspended.
- **Network:** open connections to the internet and through port forwards end. The guest keeps its address, and port forwards work again after the resume. Connections to other VMs of its [network](#networks-between-vms) continue if the suspend was short.
- **Shared folders:** files that the guest had open are opened again. If Windows has deleted, renamed or replaced such a file in the meantime, the guest gets an I/O error for it.
- **Clock:** BlueVM sets the guest's clock after a resume if the guest runs the QEMU guest agent. Fedora Workstation includes it. On Debian, Ubuntu and Pop!_OS, run `sudo apt install qemu-guest-agent` once. Without the agent, the clock is behind until the guest synchronizes it.
- **DVD drive:** if you have changed the disc in the meantime, the guest notices that after the resume. If its ISO is gone, the drive is empty.
- **Same PC:** a saved state only resumes on the same processor, with the disk exactly as it was. BlueVM refuses anything else and keeps the saved state.

**Resume and shut down suspended VMs before you install another version of BlueVM.** v0.14 and older ignore the saved memory and boot the VM normally. v0.15 then refuses the outdated state, and you have to discard it. v0.16 and newer refuse a state from v0.15 and keep it, so you can still resume it with v0.15. v0.26 resumes VMs that were suspended with v0.16 or newer. Do not resume a VM with an older version than the one that suspended it.

### Resume after sign-in

Suspended VMs stay suspended after you sign in to Windows again. To change that for a VM, choose **Resume after sign-in** in its **Settings**, or use the CLI. This also works while the VM runs:

```powershell
.\bluevm.exe set Debian --resume-after-sign-in on
```

- **It applies to VMs that BlueVM suspended because you signed out, shut down or restarted Windows.** A VM that you suspended or shut down yourself stays as it is.
- **The VM runs without a window.** Choose **Open console** to see it.
- Several VMs load one after the other. If one cannot resume, for example because a shared folder is missing, it stays suspended, and the manager shows the reason.
- BlueVM has no program that starts with Windows. It leaves a command for the next sign-in under `RunOnce` in the registry of your account, and Windows removes it when it runs. An administrator can turn `RunOnce` off. The VMs then stay suspended.
- Do not move the folder with the BlueVM programs between signing out and signing in.
- VMs do not start before you sign in. Clones and imports begin with the setting off.

## Windows 11 guests

BlueVM can install and run Windows 11 for x64 processors. You need two files:

1. **The Windows 11 ISO.** Download **Windows 11 Disk Image (ISO) for x64 devices** from [Microsoft](https://www.microsoft.com/software-download/windows11), and compare its SHA-256 with the one on that page.
2. **The drivers for BlueVM's devices.** Windows has none of its own for them. Download [virtio-win-0.1.302.iso](https://fedorapeople.org/groups/virt/virtio-win/direct-downloads/archive-virtio/virtio-win-0.1.302-1/virtio-win-0.1.302.iso) (837 MB) from the Fedora project. BlueVM checks its SHA-256.

Before you install:

- **You need your own Windows license.**
- **The VM gets a [TPM and Secure Boot](#tpm-and-secure-boot)**, which Windows 11 asks for. If you turn one of them off, BlueVM skips Setup's check, and Microsoft [does not support such installations](https://support.microsoft.com/windows/ways-to-install-windows-11-e0edbbfb-cfc5-4011-868b-2ce77ac7c70e).
- **v0.22 and older stop listing the whole library once it contains such a VM.** Existing VMs do not change. A Windows VM from v0.22 starts as before, and you can turn both on for it.

### Install Windows

Choose the Windows ISO in **New VM**. BlueVM recognizes it, selects UEFI firmware and suggests 4 vCPUs, 6144 MiB of RAM and a disk of 64 GiB. Choose the ISO with the drivers as well, and allow the unverified image. Or use the CLI, which has the same defaults:

```powershell
.\bluevm.exe create Win11 --iso .\Win11_26H2_English_x64.iso --drivers .\virtio-win-0.1.302.iso --allow-unverified
.\bluevm.exe start Win11
```

1. Windows Setup starts by itself. Choose the language, the edition and the empty disk, as on a PC. Setup restarts the VM several times.
2. BlueVM installs the drivers during Setup, so the network works when Windows asks for an account.
3. At the first login, a script installs the tools for the clipboard, the clock, resizing and **Reclaim space**, and sets the time zone of your PC, which Setup does not ask for. This takes one or two minutes, and the clock shows another time until then. Afterwards, restart Windows once.

The VM has two more DVD drives for this, one with the drivers and one with the answers for Setup. BlueVM removes them once the tools have answered. The Windows ISO is not modified, and the VM does not need it anymore after Setup's first restart.

### What works, and what differs from Linux

- **As with Linux:** port forwards, resizing, the seamless pointer, the clipboard for text and images, [copying files into the guest](#copy-files-into-the-guest), the [microphone](#microphone), [suspend and resume](#suspend-and-resume), [snapshots](#snapshots), clones, **Reclaim space** and **Shut down**.
- **Shared folders** need [WinFsp](https://winfsp.dev). Install it once in the guest and restart. All folders then appear on one drive, usually `Z:`. It shows the free space of the folder that has the most.
- **Larger disk:** BlueVM does not change the partitions of Windows. Extend the volume in the guest's **Disk Management** after the next start. Setup puts a recovery partition behind it, which you have to remove first.
- **Snapshots grow once a month.** Windows then optimizes its drive and moves many files, which a VM with snapshots stores a second time. In our test, this added more than 15 GB. If you keep snapshots, turn off the schedule in the guest's **Defragment and Optimize Drives**. Deleted files free their space on the host without it.
- **Display scaling** does not follow the host. Choose it in the guest's display settings.
- **A clone is the same Windows installation**, with the same computer name, accounts and license. Change the name before you connect both to a network.
- **Upgrades:** put the Windows ISO into the [DVD drive](#dvd-drive) and run its `setup.exe`. It checks the PC again, which passes if the VM has a TPM and Secure Boot.
- **Speed:** there is no 3D acceleration, so the guest's processors draw everything.
- **Not tested:** Windows 10 and Windows Server. Their ISOs take the same path, and BlueVM says so. Windows for ARM is refused.

### BitLocker

**Windows 11 encrypts its disk by itself** if the VM has a TPM and Secure Boot: during the installation, or as soon as you have turned both on for an existing VM. This rewrites all data, so a VM with snapshots stores it a second time. With a local account, the key stays on the disk in the clear, so nothing is protected yet and Windows never asks for a recovery key. Once someone signs in with a Microsoft account, Windows protects the key with the TPM and keeps the recovery key in [that account](https://aka.ms/myrecoverykey). In Windows Pro, you can also turn on BitLocker yourself. BlueVM was tested that way, but not with a Microsoft account. **Keep the recovery key outside the VM.** Windows asks for it:

- after you have turned the TPM off, or copied the VM's folder to another PC,
- after you have turned Secure Boot off or on, or changed the firmware settings.

Suspending, snapshots, restores and clones on the same PC need no recovery key. An [exported VM](#back-up-and-move-a-vm) takes its TPM along and needs none either.

If the PC's processor or its Windows version lacks what Windows guests need, `bluevm doctor` says so. They use the clock and timers of Hyper-V, which Windows Hypervisor Platform passes on.

## Clone a VM

Boot the installed system once so BlueVM recognizes it, then shut down the guest. Choose **Clone VM** in the manager to copy its current disk, or open **Snapshots** and choose **Clone** beside a snapshot. A clone gets the disk of a snapshot, but not its memory. Pick a unique name, adjust the settings and choose **Clone VM**. The new VM starts out stopped.

```powershell
.\bluevm.exe clone Debian Debian-Dev
.\bluevm.exe clone Debian Debian-Test --snapshot clean-install
.\bluevm.exe clone Ubuntu Ubuntu-Lab --cpus 4 --memory 8192 --network off
.\bluevm.exe clone Debian Debian-Copy --clipboard off --json
```

Use a name or UUID for the source and snapshot. The clone inherits the source's **current settings**, even when copying an older snapshot. Override them with `--cpus`, `--memory`, `--display`, `--resolution`, `--audio`, `--microphone`, `--clipboard`, `--network` and `--join` using the same values as `create`. The installer profile and disk capacity stay the same. You can clone and boot without the ISO.

The clone gets its own VM ID, virtual MAC address and independent sparse RAW disk with no snapshot history. You can delete either VM without affecting the other. BlueVM clears shared folders and port forwards. Add them separately after cloning. The clone stays in the [network](#networks-between-vms) of its source and gets a free address there. Choose another network with `--join`, or take the clone out afterwards with `network Debian-Dev nat --leave`.

**Identities are copied.** Both disks contain the same hostname, machine ID, accounts, credentials and SSH host keys. If the clone needs a separate identity, start with networking and clipboard off and change the guest settings before connecting it.

Allow up to the virtual disk capacity in free space. Progress includes empty regions skipped on sparse disks. The source stays busy while the initiating client copies the disk. Use **Cancel** or press **Ctrl+C** in the CLI. Closing the manager asks before canceling. With `--json`, stdout contains the same result as `info --json` on success. Warnings and errors go to stderr.

BlueVM publishes the new VM only after the copy finishes. If the client is forcibly terminated, a partial `.cloning-<uuid>` directory may remain in the library. It stays hidden from the manager and CLI. After confirming no copies are running, inspect the directory and remove only the abandoned staging directory to reclaim space. If a disk needs log recovery, boot the source and shut it down cleanly before trying again.

## Back up and move a VM

**Export** writes a whole VM into one file, as a backup or for another PC. **Import** creates the VM from this file. The guest has to be shut down, and its system has to be installed. In the manager, choose **Export** beside **Clone VM**, and **Import** beside **New VM**. You can also drop the file onto the window. Or use the CLI, which asks for the password without showing it:

```powershell
.\bluevm.exe export Debian D:\Backup\Debian.bluevm
.\bluevm.exe import D:\Backup\Debian.bluevm --check
.\bluevm.exe import D:\Backup\Debian.bluevm
.\bluevm.exe import D:\Backup\Debian.bluevm --name Debian-Old
```

| In the file | Not in the file |
| --- | --- |
| The disk with all snapshots | Saved memory. Snapshots with memory become snapshots of the disk only, and start as after a power cut. |
| UEFI settings and the TPM | [Shared folders](#shared-folders) and the disc in the [DVD drive](#dvd-drive), because they are paths on your PC |
| Hardware settings, port forwards and the name of the [VM network](#networks-between-vms) | |

- **The password encrypts the file.** Everything in it is unreadable without the password, also the name of the VM. **Nobody can recover a lost password.** For scripts, `--password-stdin` reads it from the first line of the standard input.
- **Without a password**, everybody who has the file can read the VM's disk. Choose **Export without a password** or `--no-password`. This is not possible if the VM or one of its snapshots has a TPM.
- **Check a backup** with **Check file** or `--check`. This reads the whole file and finds any damage, but creates nothing. An import checks the same.
- **The VM keeps its hardware ID and network address** if the library does not have it yet. Windows then sees the same PC. If the VM still exists, the import gets new ones, and both can run at the same time. As with a [clone](#clone-a-vm), the guests then have the same host name, accounts and keys. In a [VM network](#networks-between-vms), the import gets another address if its own is taken.
- **BitLocker** and other encryption that uses the TPM keep working without the recovery key. Keep that key anyway.
- **To export only the present disk**, without snapshots, clone the VM and export the clone.
- **The file holds what the disk file holds**, which can include files that the guest has deleted. Run [**Reclaim space**](#give-space-back-to-windows) first to leave them out.
- **Size:** BlueVM compresses the data. In our test, a Debian VM with 10.3 GiB became a file of 4.1 GiB. Disks that the guest encrypts hardly shrink: Windows with BitLocker took 21 GiB, almost as much as in the library. A drive with FAT32 cannot hold files of 4 GiB or more, so use NTFS or exFAT.
- **Each export is complete.** BlueVM does not add to an earlier file, and only replaces one with `--force`, once the new file is finished.
- **Older versions:** v0.23 cannot import. It shows a note instead of an imported VM that has snapshots and a new hardware ID, and works with all others.

## DVD drive

Every installed VM has a DVD drive, for example for drivers, programs or a rescue system. It is usually empty. Choose an ISO under **DVD drive** in **Settings**, while the VM runs or after you have shut it down, or use the CLI:

```powershell
.\bluevm.exe disc insert Debian .\tools.iso
.\bluevm.exe disc eject Debian
.\bluevm.exe start Debian --from-disc
```

- **Change discs while the guest runs.** Windows shows the disc at once. Linux desktops do too, and without a desktop, use `sudo mount /dev/sr0 /mnt`. Ejecting in the guest works as well.
- **If the guest uses the disc**, Windows can refuse to give it back. BlueVM then says so and leaves the disc in. `--force`, or the checkbox in **Settings**, takes it out anyway, and programs get errors. Linux gives up a disc even if it is mounted, so close its files first.
- **Start from the disc once** with **Start from disc** or `--from-disc`, for example to repair a system that does not start. The next start uses the disk again, also after a restart inside the guest. With direct start, this works for the same live systems as [a new VM](#use-another-linux-iso). With UEFI firmware, it works for each disc that starts with UEFI.
- **BlueVM reads the ISO where it is** and does not copy it. While the VM runs, nothing can change the file. If the file is missing at the next start, the drive is empty and BlueVM says so.
- [Snapshots](#snapshots) do not contain the disc, and a restore leaves the present one in the drive. Clones start with an empty drive.
- A VM that was suspended with v0.23 or older gets the drive when the guest restarts.

## Disk space

The virtual disk is a sparse file. It takes only the space that the guest has written to. The manager shows that space under **Storage**, and `info` shows it as **used on Windows**. `info --json` and `list --json` contain it as `disk_used_bytes`.

### Give a VM a larger disk

Shut down the guest, open **Settings** and enter a larger **Disk (GiB)**, or use the CLI:

```powershell
.\bluevm.exe set Debian --disk 64
.\bluevm.exe start Debian
```

At the next start, BlueVM extends the guest's root partition, and the guest extends its file system while it boots. `df -h /` then shows the new size. There is nothing to do in the guest, except [in Windows](#what-works-and-what-differs-from-linux).

- **Supported layouts:** the root has to be on ext4, Btrfs or XFS and has to be the last partition, or be followed only by a swap partition. BlueVM moves that swap partition to the new end of the disk. It keeps its size and UUID. The default installations of Debian, Ubuntu, Fedora, Linux Mint, Arch Linux, openSUSE Tumbleweed, CachyOS and MX Linux fit.
- **Other layouts stay unchanged**, for example with a separate `/home` after the root, or with the root on LVM as in the default installation of AlmaLinux. The disk is larger, but its new space is unused. The manager and `last-error.txt` give the reason. Extend the partitions inside the guest, for example with GParted.
- **A disk cannot shrink**, so choose the size with care. The new space takes nothing on Windows until the guest uses it.
- **With snapshots**, a larger disk starts a new layer. At eight active layers, consolidate first. Snapshots keep their old size. If you restore or clone one, the disk keeps the larger size and the guest is extended again.
- **v0.15 and older refuse to start a VM that has grown while it had snapshots.** They show `disk size mismatch` and leave the disk alone. Do not change the settings of such a VM with them.

[Export](#back-up-and-move-a-vm) important VMs first. BlueVM writes the changes in an order that survives a crash or power cut at any point, and continues at the next start.

### Give space back to Windows

When a guest deletes files, their space stays allocated on Windows until the guest reports it as unused. Linux does that once a week through `fstrim.timer`, which the supported installers turn on. Windows does it by itself. To do it now, choose **Reclaim space** while the VM runs, or use the CLI:

```powershell
.\bluevm.exe reclaim Debian
```

BlueVM then reports how much space Windows got back. This needs the QEMU guest agent. Fedora Workstation includes it. On Debian, Ubuntu and Pop!_OS, run `sudo apt install qemu-guest-agent` once. Without the agent, run `sudo fstrim -av` in the guest.

Space that a snapshot needs stays allocated until you delete that snapshot. VMs from older versions work without changes. The first time can free several GiB.

## Virtual disk writes

Fresh VMs and independent clones use a sparse RAW system disk. Starting in v0.13, BlueVM gathers guest writes directly into reusable buffers. When the guest submits several writes together, the disk worker combines adjacent ranges and wakes the VM once per batch. Each batch holds up to 32 requests or 1 MiB. Larger requests run individually.

Writes still use Windows file caching. Guest flushes wait for earlier writes across all queues. While an installer ISO is attached, [flushes are deferred](#ubuntu-installation-speed). On an exclusively opened RAW disk, a successful host flush also covers later flush requests until the next write attempt. A failed flush must be retried. BlueVM always flushes the system disk at shutdown. No configuration or disk conversion is required. VMs with snapshot layers keep their existing VHDX write path.

To inspect disk activity, set `$env:RUST_LOG='bluevm=info,bluevm_vmm::block=debug'` before launching BlueVM. After shutdown, check `runner.log` for request counts, host writes, merges, worker wakeups, queue stalls and total flush time. The system disk has `ro=false`.

## Ubuntu installation speed

BlueVM shortens the wait while Ubuntu Desktop installs. There is nothing to configure:

- **Flushes are deferred while the ISO is attached.** BlueVM confirms a guest flush immediately. It forces the data to the drive once the disk has been idle for 30 seconds, and always when the VM stops. If Windows crashes or loses power during installation, delete the VM and install again. Once the system boots from its own disk, every flush is durable again. This applies to every guest.
- **Files are decompressed on every CPU.** A helper in the live session reads the files just ahead of the installer's single-threaded copy. The installer still reads, checks and writes every file itself.
- **Updates are selected faster.** The installer runs Ubuntu's own `unattended-upgrades` with repeated package lookups kept in memory. It chooses and installs the same packages.
- **Startup and shutdown waits are shorter.** BlueVM checks the ISO's SHA-256 before each live boot, so the guest does not check the media again. A live desktop that ignores the shutdown request is stopped after 10 seconds instead of 90.

The helpers are added to the initrd in memory and run only in the live session. The ISO is not modified, and nothing from BlueVM is added to the installed system. Their source is in [crates/vmm/src/live](crates/vmm/src/live).

Installation also depends on the network and on the drive that holds the VM. An installation with updates downloads about 540 MB. If the default library is on a slow or nearly full drive, [set `BLUEVM_HOME`](#limits-and-troubleshooting) to a folder on a faster one before creating the VM.

## Snapshots

Use a snapshot to undo changes to an installed system. Boot the installed disk once so BlueVM can recognize it. Then open **Snapshots** in the manager, enter a name and choose **Create snapshot**. This works in every state of the VM:

| The VM is | The snapshot contains |
| --- | --- |
| Running or suspended | The disk and the memory, with all open programs. |
| Stopped | The disk only. |

**A running guest pauses while BlueVM saves its memory.** How long depends on the drive and on how much memory the guest uses. With 1.4 GB, a busy guest paused for 1.5 to 1.7 seconds on one SSD, and for 4 to 18 seconds on a slower one that was almost full. It then continues where it was, and its network connections stay open. If the snapshot fails, for example because the drive is full, the guest continues without it.

**Before the first snapshot**, upgrade all three executables together. The first snapshot changes this VM to configuration version 2. VMs without snapshots keep the original RAW format until their first snapshot. **Do not use a VM that has snapshots with memory with BlueVM v0.18 or older.** Those versions show such snapshots as disk only, and lose the saved memory when they change the VM. Versions before v0.5 can fail to list the entire library.

```powershell
.\bluevm.exe snapshot create Debian clean-install
.\bluevm.exe snapshot list Debian --json
.\bluevm.exe snapshot restore Debian clean-install
.\bluevm.exe snapshot delete Debian clean-install
```

### Restore a snapshot

Select **Restore** to go back to a snapshot, also while the VM runs. What happens next depends on the snapshot:

| Snapshot | VM was running | VM was suspended or stopped |
| --- | --- | --- |
| With memory | It continues from the moment of the snapshot. | It is suspended at that moment. **Resume** continues. |
| Disk only | It boots from the restored disk. | It is stopped. |

**Keep current disk and memory as a snapshot** starts checked. BlueVM saves the present state as **Before restore** with a UTC timestamp. You can restore that snapshot to undo the rollback. Clearing the checkbox or passing `--discard-current` **permanently discards the present state**, and a running VM loses its power.

- **Hardware settings go back together with the memory:** processors, RAM, display adapter, resolution, audio, microphone, clipboard, and whether the network is on. The dialog and the CLI list what changes. A disk-only snapshot leaves the settings alone.
- **Port forwards, shared folders and the disc in the DVD drive stay as they are now.** A restore never shares a folder again that you have removed. The files in shared folders do not go back either.
- **The disk keeps its present [size](#give-a-vm-a-larger-disk)** if it has grown since the snapshot.
- **Network and clock** behave as after a [resume](#suspend-and-resume). Connections from the time of the snapshot are closed, and the guest agent corrects the clock.
- **Random numbers:** the guest does not notice that it was restored. If you restore the same snapshot twice, both runs start with the same random state. Do not create keys or passwords right after a restore. Restart the guest first.
- **If the memory cannot be used**, for example with another processor, the disk still works. Restore the snapshot, then choose **Discard saved state** and start the VM. It boots as after a power cut.

Use names or UUIDs. Snapshot names must be unique per VM, ignoring case. Both restore and deletion prompt for confirmation. Supply `--yes` to skip the prompt, which is required with `--json`. Restore still keeps the current state with `--yes`. With `--json`, `restore` returns the ID of the automatic snapshot in `kept.id` and the state of the VM in `state`. `list` returns the size of the saved memory in `memory_bytes`, or `null` for a disk-only snapshot.

### Storage and recovery

BlueVM freezes `disk.raw` as the base and stores changes in copy-on-write layers. Each snapshot starts a new layer. Restoring starts a fresh branch above the chosen snapshot. Deleting a snapshot frees only layers no longer needed by the VM or any other snapshot. Deleting the VM removes all its snapshots. Deleting the last snapshot keeps the VM in version 2.

At eight active layers, choose **Consolidate** or run `bluevm snapshot compact Debian` before saving another snapshot. This combines the active changes into one layer and keeps all snapshots. Allow up to the virtual disk capacity plus metadata in free space for the new layer. The VM has to be stopped or suspended until it finishes.

**Snapshots with memory** also have a file `memory-*.state`, which takes up to the size of the VM's RAM. It holds the guest's memory, which can include passwords and keys, and stays until you delete the snapshot. BlueVM encrypts it, and only your Windows account on this PC can open it. **Files from v0.19 to v0.22 are not encrypted** and stay so until you delete them. The manager and `snapshot list` show which ones they are, and `--json` has them in `memory_encrypted`.

**A snapshot is no backup.** It cannot protect against loss of the host drive, so [export the VM](#back-up-and-move-a-vm) to another one. A copy of the VM's folder does not replace this: on another PC or after a new installation of Windows, BlueVM can open neither saved memory nor the TPM in it. The layers depend on their parents and BlueVM metadata. Never mount, rename or edit them separately.

If an operation is interrupted, reopen the library and check `snapshot list`. BlueVM uses the last published configuration. If a layer is missing or invalid, preserve the directory and import your latest export. BlueVM refuses to boot an incomplete active chain. An interrupted operation can leave an extra file. BlueVM refuses VM deletion if it finds unexpected files.

## Processors and memory

**VMs created with v0.1 or v0.2 keep one vCPU** until you change it. Shut down the guest, open **Settings**, and choose **Virtual CPUs** and **Memory (MiB)**. The CLI accepts either setting or both together. Omitted values stay unchanged.

```powershell
.\bluevm.exe set Debian --cpus 4
.\bluevm.exe set Debian --cpus 8 --memory 8192
.\bluevm.exe info Debian --json
```

Choose 1–8 vCPUs and 2048–16384 MiB of RAM. BlueVM warns if you select more vCPUs than the logical processors available to BlueVM on the host. You can still save the setting. If WHP rejects a configuration, BlueVM keeps your saved count and reports the error. All 1–8 vCPU configurations run on WHP Local APIC (`xAPIC`) with an emulated 24-pin I/O APIC and MSI-X interrupt delivery.

In the guest, run `nproc` to check the available CPU count and `lscpu -e` to see each core. Multi-CPU guests use one virtual socket with one thread per core. CPU changes take effect at the next start.

## Display and input

New VMs use the modern **`virtio-gpu` 2D** display adapter (`1af4:1050`) by default. Linux guests use DRM/KMS with dynamic resizing, flush-driven updates up to 60 fps, and a hardware cursor overlay. In Windows guests, the adapter starts as a plain framebuffer and changes to the same mode when the driver loads. **VMs created with v0.1–v0.8 keep the Software framebuffer** until you switch them. Choose **Display → Display adapter** and **Initial resolution** (or **Guest resolution** in framebuffer mode) in **New VM** or **Settings**. Changes require a stopped VM and take effect at the next start.

BlueVM supports 1280×720, 1600×900 and 1920×1080 as initial or fixed resolutions, defaulting to 1280×720. In **Virtio GPU** mode, the guest starts at the selected resolution. When you open or reconnect the console, each guest pixel occupies one physical screen pixel, even with Windows display scaling above 100%. The toolbar takes up additional space. If the console would be too large for the host display, BlueVM scales down the view while keeping the guest resolution.

With **Auto-resize** enabled, BlueVM requests a matching guest resolution shortly after you resize the window, move it to a monitor with different scaling or toggle fullscreen. The request uses the available physical pixels, aligned to 8×2 pixels within 640×480 to 3840×2160. For GNOME, the steps can be larger, as described under [Display scaling](#display-scaling). If the guest desktop keeps its old resolution, as Debian Xfce can do, select the new resolution in the guest's display settings. Choose **Fixed size** in the toolbar to pause resize requests.

In **Software framebuffer** mode, guest resolution is fixed at boot and the console scales to fit its window.

```powershell
.\bluevm.exe create Desktop --iso .\debian-live-13.8.0-amd64-xfce.iso --display gpu --resolution 1600x900
.\bluevm.exe set Debian --display gpu --resolution 1920x1080 --cpus 4 --memory 4096
.\bluevm.exe set Debian --display framebuffer
.\bluevm.exe info Debian --json
```

- Select **Fullscreen** or press **Right Ctrl + F** to toggle fullscreen. Hold the pointer at the top edge briefly to reveal the toolbar.
- In **Seamless** mode the pointer moves freely between Windows and Linux. Clicks, dragging, and vertical scrolling work inside the displayed desktop. A click also focuses the guest keyboard, which only the boot menus of a VM with [UEFI firmware](#uefi-firmware) get without one. Press **Right Ctrl** to release the keyboard. Changing windows releases held keys and buttons.
- The mouse mode button switches between automatic and captured input. Automatic mode uses **Auto · PS/2** until the guest activates the virtio tablet. For relative mouse movement, select **Captured**, click the guest, and press **Right Ctrl** when finished. Scrolling requires seamless mode. All three verified images include the tablet driver.
- With **Virtio GPU**, a guest that starts directly shows its first frame when the kernel loads the GPU driver. This keeps the desktop on a single display so the dock and top bar stay visible.
- Once **Virtio GPU** is active, frames are presented only on guest flushes (up to 60 fps visible, once per second when closed) and cursor movement updates an independent overlay. The console draws only when something has changed. The guest's desktop is still rendered by its CPUs, so large animations can stay below 60 fps, especially in GNOME. A monitor whose refresh rate is not a multiple of 60 Hz, such as 144 Hz, shows some frames slightly longer than others. In **Software framebuffer** mode, the display samples the linear framebuffer at 30 fps visible and once per second when closed. Click the running VM's preview in the manager to reconnect.

### Display scaling

With **Virtio GPU**, a guest pixel is as small as a pixel in Windows, so at 125% or more an unscaled desktop looks small. BlueVM therefore tells the guest the scaling of the Windows monitor that shows the console, or of the primary monitor if the console has not been open. What happens then depends on the desktop:

| Desktop | Follows Windows | Limits |
| --- | --- | --- |
| **GNOME** | At once | Only offers scales that divide the size of its screen, and otherwise takes the closest one, such as 133% instead of 150% at 1280×720. |
| **KDE Plasma** | At once | Always keeps room for 800 pixels in each direction. It stays at 100% below 940 pixels in height, and 1920×1080 gets at most 135%. |
| **Xfce** | At the next start | Below 200%, enlarges text and what grows with it, but not icons, title bars and the panel. From 200%, doubles whole windows. |
| **Cinnamon** | No | Choose a scale in the guest's display settings. |
| **COSMIC** | No | Choose a scale and a resolution in **COSMIC Settings → Displays**. COSMIC does not follow the size of the console window either, so the console scales its picture. |

You can always choose another scale in the guest:

- **GNOME**: **Settings → Displays**. GNOME remembers your choice for the current size of its screen. At other sizes, it follows Windows again.
- **KDE Plasma**: **System Settings → Display & Monitor**. Plasma remembers your choice separately for each scale that it would choose itself.
- **Xfce**: **Settings → Appearance**, with **Custom DPI setting** under **Fonts** or **Window Scaling** under **Settings**. Your choice takes precedence from then on.

For GNOME, BlueVM rounds the size of the guest in a window so that the scale of Windows divides it. This can leave narrow black borders. Fullscreen always uses the whole screen.

Plasma only takes a new scale from a monitor that was just connected. When the scale changes, BlueVM disconnects the guest's monitor and connects it again, and the picture stops for a moment. The panel and wallpaper can take a few seconds to return. This works for VMs installed from a KDE edition, such as Fedora KDE or Kubuntu. Plasma on another installation image follows at the next login.

Xfce cannot detect a monitor's DPI. BlueVM passes the setting on the kernel command line, or in the SMBIOS tables with UEFI firmware, and systemd writes it to `/run` in the guest. This needs Xfce 4.20 and systemd 252 or later. In guests with an older Xfce, set the DPI yourself. The login screen is not scaled, and a resumed VM keeps its scaling.

## Audio

New VMs enable **Audio** playback by default using a virtual `virtio-snd` device (`1af4:1059`). Windows guests get an Intel HD Audio device instead, because Windows has a driver for it. **VMs created with v0.1–v0.5 keep audio off** until you enable it. Shut down the guest, open **Settings → Audio**, and choose **On** or **Off**. The CLI also accepts `--audio on|off` on `create` and `set`.

```powershell
.\bluevm.exe create Debian --iso .\debian-live-13.8.0-amd64-xfce.iso --audio on
.\bluevm.exe set Debian --audio off
.\bluevm.exe set Debian --audio on
.\bluevm.exe info Debian --json
```

- Guest audio plays through the Windows default output device over shared-mode WASAPI and appears in the Windows Volume Mixer as **BlueVM — `<VM name>`**. Changing the default Windows output device switches playback automatically.
- Use **Mute** / **Unmute** in the console toolbar or press **Right Ctrl + M** to mute guest audio at runtime. Closing the console leaves audio playing unless muted, and mute state persists across console close and reopen within a VM session.
- If no Windows playback device is available (for example on a headless host), BlueVM falls back to silent real-time pacing so the guest still boots and runs cleanly, then re-attaches when an output device returns.
- BlueVM plays mono and stereo sound.

### Microphone

**The guest cannot record until you allow it.** Shut down the VM, open **Settings → Audio** and check **Microphone**, or use the CLI:

```powershell
.\bluevm.exe set Debian --microphone on
.\bluevm.exe set Debian --microphone off
```

- **BlueVM only opens the microphone while a program in the guest records.** Windows then shows its microphone symbol. The guest gets the default input device of Windows, also if you change it during a recording.
- **Mute it with the button in the console** or with **Right Ctrl + N**. The guest then records silence. The microphone stays muted until the VM stops, also while the console is closed.
- The button also shows the state:

  | Button | Meaning |
  | --- | --- |
  | **Mic** | No program in the guest records. |
  | **Mic in use** | The guest records. |
  | **Mic muted** | The guest gets silence. |
  | **No mic** | Windows has no input device. BlueVM uses one as soon as you connect it. |
  | **Mic blocked** | Windows denies access. Open **Settings → Privacy & security → Microphone** in Windows, and turn on **Microphone access** and **Let desktop apps access your microphone**. |
  | **Mic failed** | Windows reports another error, for example because a program uses the microphone alone. The log of the VM has the reason, and BlueVM keeps trying. |

- The microphone needs **Audio**. If you turn that off, the microphone goes off too.
- A clone keeps the setting. An imported VM starts without a microphone, because the file can come from somebody else.
- With a microphone, Windows guests see another sound device than without. They then use their default volume again.

## Shared clipboard

Share plain UTF-8 text and PNG/BMP images between Windows and Linux using a modern `virtio-console` (`virtio-serial`) PCI device (`1af4:1043`, port `com.redhat.spice.0`) speaking the standard SPICE VDAgent (`qemu-vdagent`) clipboard protocol. New VMs default to **Bidirectional**. **VMs created with v0.1–v0.9 keep shared clipboard Off** until you enable it. Changes require a stopped VM and take effect at the next start.

Choose **Settings → Clipboard** in the manager or pass `--clipboard <bidirectional|host-to-guest|guest-to-host|off>` to `create` and `set`:

```powershell
.\bluevm.exe create Ubuntu --iso .\ubuntu-26.04.1-desktop-amd64.iso --clipboard bidirectional
.\bluevm.exe set Debian --clipboard host-to-guest
.\bluevm.exe set Debian --clipboard guest-to-host
.\bluevm.exe set Debian --clipboard off
.\bluevm.exe info Debian --json
```

- **Ubuntu Desktop 26.04.1 LTS** ships `spice-vdagent` pre-installed and works out of the box (including GNOME Wayland via Mutter's XWayland clipboard mirroring).
- **Fedora Workstation 45** also ships `spice-vdagent`. It starts when you log in.
- **Windows** gets the agent at the first login.
- **Debian 13.8.0 Xfce** requires installing the standard package once inside the guest: `sudo apt update && sudo apt install spice-vdagent`. `systemd`/`udev` starts `spice-vdagentd` automatically when `/dev/virtio-ports/com.redhat.spice.0` is present.
- Text line endings normalize automatically between Windows (`CRLF`) and Linux (`LF`). Images convert between Linux `PNG`/`BMP` and Windows registered `PNG`, `CF_DIB`, and `CF_DIBV5`, with a 16 MiB payload limit. Only the standard `CLIPBOARD` selection is synced; X11 `PRIMARY` / `SECONDARY` mouse-highlight selections are ignored.
- Clipboard sync automatically pauses whenever the console window is closed and resumes when reopened. Use **Clipboard** / **Clipboard paused** in the console toolbar or press **Right Ctrl + B** to pause or resume sync live; the pause state persists across console close/reopen and guest reboots within a VM session.
- Choosing **Off** removes the clipboard port from the guest. The `virtio-serial` device stays, because it also connects the [guest agent](#suspend-and-resume).

## Copy files into the guest

Drag files from Explorer onto the console, or use the CLI:

```powershell
.\bluevm.exe copy Debian .\report.pdf .\photo.jpg
```

The console shows the progress and has a button to cancel. In the CLI, press **Ctrl+C**. Drop more files at any time, they follow the others.

- **The guest needs the same agent as for the [clipboard](#shared-clipboard)**, and somebody has to be logged in to its desktop. The setting **Clipboard sharing** has to be **Bidirectional** or **Host to guest**. Pausing the clipboard does not stop files.
- **The guest decides where files go:** Windows and Xfce put them on the desktop, GNOME and KDE in **Downloads**. A file whose name exists gets a number, so nothing is overwritten.
- **Unlock the screen of a Linux guest first.** Windows also takes files while it is locked.
- A canceled copy leaves no incomplete file in the guest. The same applies if you suspend the VM or restore a snapshot during the copy. **An incomplete file can remain if the guest restarts or loses power**, so delete it and copy again. Taking a snapshot does not interrupt a copy.
- **For whole folders, files from the guest to Windows, or files that both sides change, use [shared folders](#shared-folders).**
- **Speed:** in our test, a file of 5 GiB took 110 seconds into Debian and 85 seconds into Windows 11.

## Shared folders

Share Windows directories with a guest using an aggregate `virtio-fs` PCI device (`1af4:105a`, mount tag `bluevm`). **VMs created with v0.1–v0.6 start with no shared folders** until you add them. You can add, change and remove folders while the VM runs or after you have shut it down, but not while it is suspended.

New shared folders default to **Read-only**. Switch a folder to **Read-write** explicitly when the guest needs to modify or delete Windows files. Up to 16 folders can be attached per VM.

In **New VM** or **Settings**, open **Shared folders**, choose **Add shared folder**, browse to a Windows directory, choose **Read-only** or **Read-write**, and save. You can also manage shares from the CLI:

```powershell
.\bluevm.exe create Debian --iso .\debian-live-13.8.0-amd64-xfce.iso --share docs="C:\Users\me\Docs" --share-rw work="D:\Work"
.\bluevm.exe share list Debian --json
.\bluevm.exe share add Debian docs "C:\Users\me\Docs"
.\bluevm.exe share add Debian work "D:\Work" --read-write
.\bluevm.exe share set Debian docs --rw
.\bluevm.exe share set Debian docs --ro --path "D:\Archive\Docs"
.\bluevm.exe share remove Debian docs
```

- BlueVM passes `systemd.mount-extra=bluevm:/mnt/shared:virtiofs:defaults,nofail` to every guest, so the share root mounts automatically at `/mnt/shared` without editing `/etc/fstab`. With [UEFI firmware](#uefi-firmware), it passes the same as the systemd credential `fstab.extra`. Each folder appears at `/mnt/shared/<name>`. Without shared folders, `/mnt/shared` is empty.
- **Windows guests** need [WinFsp](https://winfsp.dev) and show the folders on a drive of their own.
- **In a running guest, changes take effect at once.** An open file manager may only show them after a refresh. If you remove a folder or choose another Windows path for it, programs with open files there get the error `Stale file handle`. If you make a folder read-only, programs can no longer write to files that they had open. Close files in the guest first, so that nothing unsaved is lost.
- A VM that was suspended with v0.17 or older while it had no shared folders gets its first one after the guest restarts.
- **A guest without systemd**, for example Void or Alpine, does not mount the folders by itself. Neither does the live session of MX Linux. Run `sudo mkdir -p /mnt/shared && sudo mount -t virtiofs bluevm /mnt/shared`. To repeat that at every start, add the line `bluevm /mnt/shared virtiofs defaults,nofail 0 0` to `/etc/fstab`.
- Read-only folders strip write permission bits and reject writes with `EROFS` on the host, including writes attempted as `root`.
- Host symlinks and NTFS junctions are exposed as symbolic links and are never traversed outside the anchored share directory on Windows. Sharing a VM's own storage directory is disallowed, and a writable share cannot be an ancestor of the VM's storage directory.
- Removing a share only removes the VM mapping; host files are never deleted. If a configured Windows folder is moved or deleted while the VM is stopped, `list` and the manager still open cleanly, while starting the VM reports which folder is missing.

## Networking

New VMs use **NAT** from the first live boot. **VMs created with v0.1 stay offline** until you enable NAT. You can also select the mode with `--network` during CLI creation.

| Mode | The guest reaches | Port forwards |
| --- | --- | --- |
| **NAT** | The internet, your LAN and the VMs of its network, if it is in one | Yes |
| **Private** | Only the VMs of its [network](#networks-between-vms) | Yes |
| **Off** | Nothing. The VM has no network adapter. | Saved, but disabled |

Shut down the VM before you change the mode or its network.

A VM that is in no network is alone behind its NAT. DHCP assigns `10.0.2.2/24` with gateway `10.0.2.1`. [OpenVMM Consomme](https://openvmm.dev/guide/reference/backends/consomme.html) uses Windows sockets for outbound IPv4 traffic and provides DNS. No additional network driver or virtual switch is required. Guests can reach LAN services accessible through the host. Choose **Private** or **Off** for workloads that should not.

### Connect from Windows over SSH

1. In **New VM** or **Settings**, choose **NAT** and **Add port forward**. Leave the protocol at **TCP** and enter host port `2222` and guest port `22`. Save, and start the VM if it is not running.
2. In the installed guest, turn on the SSH server. On Debian or Ubuntu, run `sudo apt update`, then `sudo apt install openssh-server`, and check it with `systemctl status ssh`. On Fedora, run `sudo systemctl enable --now sshd`.
3. From Windows, run `ssh -p 2222 username@127.0.0.1` with your guest login name.

### Port forwards

You can add and remove forwards while the VM runs or after you have shut it down, but not while it is suspended. Use **Settings** in the manager or the CLI. A forward is for TCP unless it ends in `/udp`:

```powershell
.\bluevm.exe forward add Debian 8080:80
.\bluevm.exe forward add Debian 5353:53/udp
.\bluevm.exe forward list Debian
.\bluevm.exe forward remove Debian 8080:80
```

`create` and `network` accept repeated `--forward HOST:GUEST[/udp]` options. Supplying rules replaces the entire list. Changing the mode alone preserves the list.

```powershell
.\bluevm.exe network Debian nat --forward 2222:22 --forward 8080:80
.\bluevm.exe info Debian --json
.\bluevm.exe network Debian off
.\bluevm.exe network Debian nat
.\bluevm.exe network Debian nat --clear-forwards
```

Forwards listen only on Windows IPv4 loopback (`127.0.0.1`). Other local processes can connect, so use authentication on guest services. Ports must be 1–65535, with unique host ports and unique guest ports per VM and protocol. Choose different host ports for concurrently running VMs. If a port is busy, the VM does not start, or a running VM keeps its current settings. The error names the rule to change. The runner keeps its ports across guest restarts and releases them on exit.

- **Removing a TCP forward stops new connections only.** Open connections continue until they end. Until then, Windows may not let another program use the host port.
- **The guest cannot reach `127.0.0.1` of Windows.** It can only answer the programs that connect to it. v0.24.0 and older [did not enforce that](CHANGELOG.md#0241----2026-12-26).
- **UDP packets can carry up to 1,472 bytes.** BlueVM drops larger ones.
- **With UDP, the Windows program has to send first.** The guest can then answer it until five minutes after its last packet.

### Networks between VMs

VMs that are in the same network reach each other. Enter a name under **VM network** in **New VM** or **Settings**, or use `--join`. There is nothing to create first: all VMs with the same name are together, and upper and lower case do not matter.

```powershell
.\bluevm.exe network Web nat --join lab
.\bluevm.exe network Db private --join lab
.\bluevm.exe info Web
.\bluevm.exe network Web nat --leave
```

In this example, *Web* has internet access and *Db* does not. They reach each other on all ports, with TCP, UDP and ping. `create` and `clone` accept `--join` too.

- **Names:** the guests find each other by the name of the VM and `.internal`, here `web.internal` and `db.internal`. In our tests, plain `web` also worked in Debian, Ubuntu, Fedora and Windows 11. Special characters become dashes, so *Web Server 2* is `web-server-2.internal`. If this name is taken or nothing remains of it, the VM is called `vm-` and the last number of its address. Renaming a VM changes its name for the others at once.
- **Addresses:** each VM has a fixed address between `10.0.2.10` and `10.0.2.99` while it is in the network. **Settings** and `bluevm info` show the name and address of the VM and of all others that it reaches.
- **Windows guests block ping and file sharing at first**, because Windows treats a new network as public. To allow both, open PowerShell as administrator in the guest and run `Enable-NetFirewallRule -Group "@FirewallAPI.dll,-28502"`. Changing the network to **Private network** in the guest's settings works too, but in the mode **Private**, Windows forgets that with each restart.
- **Private keeps the guest away from everything else.** It reaches neither the internet nor your LAN nor Windows. Names other than `.internal` fail at once, without a question to a DNS server. Programs on Windows still reach the guest through [port forwards](#port-forwards). Another VM of the network that has NAT can pass on data if you set up a program for it there, such as a proxy. [Shared folders](#shared-folders) and the clipboard are separate settings, so turn them off too if the guest should be isolated.
- **Snapshots:** a snapshot with memory brings back the network and address from its time. No other VM gets this address while the snapshot exists.
- **Clones have the same host name in the guest**, and the same keys and accounts. `.internal` names stay different, but some services, such as file sharing between Windows guests, need different host names too.
- **A VM cannot act for another address.** BlueVM drops packets with a foreign MAC or IP address, so a VM cannot be the router or firewall of others, or run containers with addresses of their own in the network.
- A VM can be in one network, and a network holds up to 90 VMs. It carries IPv4 only, and does not go beyond this PC, your Windows account and your library.
- **Speed:** in our test, two Debian guests exchanged 2.6 Gbit/s over one connection.
- **v0.24 shows a note instead of a VM that is or was in a network**, if a snapshot still remembers it. It works with all others.

## Limits and troubleshooting

- BlueVM boots Linux, directly or with [UEFI firmware](#uefi-firmware), and [Windows 11](#windows-11-guests), with a `virtio-gpu` 2D display (or optional fixed software framebuffer), PS/2 keyboard and fallback mouse, virtio-input tablet and virtio-pci block devices.
- Guests other than Linux and Windows, 3D GPU acceleration ([a study of the options](docs/3d-acceleration.md)), choosing a certain audio device of the host, copying files from the guest to Windows by drag-and-drop, rich-text/HTML clipboard transfers and USB are outside v0.26.
- All 1–8 vCPU guests require WHP Local APIC (`xAPIC`) emulation. BlueVM provides a 24-pin Intel `82093AA` I/O APIC (`0xfec0_0000`), ACPI `DSDT` `_PRT` INTx routing (GSIs 16–23), and per-device MSI-X vectors across all vCPUs. All Virtio devices use the modern Virtio 1.0 PCI transport, including multi-queue `virtio-blk` (`1af4:1042`, one queue and vector per vCPU on `/dev/vda`), `virtio-net` (`1af4:1041`, split RX/TX vectors), and `virtio-rng` (`1af4:1044`, host entropy via Windows `BCryptGenRandom`). CPU hotplug and affinity controls are unavailable.
- Networking supports IPv4 NAT, local TCP and UDP forwards, and [networks between the VMs](#networks-between-vms) of one PC. IPv6 and bridging to the LAN are unavailable. For connection problems check `ip -4 addr`, `ip route` and `getent ahostsv4 deb.debian.org` inside the guest, then check Windows connectivity. A VM can boot without internet access.
- Use trusted images and disposable workloads. This early device implementation has not been audited for hostile guests. [Export](#back-up-and-move-a-vm) important VMs regularly.
- A first boot can take several minutes on slower hosts. If the display stays blank, check `serial.log` and `last-error.txt` in the directory reported by `info`. Set `RUST_LOG=info` before starting for more detail in `runner.log`.
- The default library is `%LOCALAPPDATA%\BlueVM\VMs\<uuid>`. Set `BLUEVM_HOME` in both clients to use a different parent of `VMs`. Deletion and all settings except the name, port forwards, shared folders, the disc and **Resume after sign-in** require a stopped VM. Windows releases the runner's file locks on process exit.
- If verification fails, check the exact ISO edition, version and checksum. Before installation you can replace a moved ISO through **Settings** with a copy of the same image. Older Debian media may move to the [Debian CD archive](https://cdimage.debian.org/mirror/cdimage/archive/). If an installed disk becomes unreadable, preserve the disk before trying to recover it.

## Code organization

- `bluevm-core` manages versioned VM metadata, RAW and layered disks, snapshots, file locks, process startup and local named pipes. The [OpenVMM VHDX library](https://github.com/microsoft/openvmm/tree/79aaf2c142d1b933bbdb91af0512593919ce897e/vm/devices/storage/vhdx) manages the differencing layers.
- `bluevm-vmm` owns guest memory, the WHP execution loop, the [Linux x86 boot protocol](https://docs.kernel.org/arch/x86/boot.html) and virtual devices.
- `bluevm-runner` owns a single running VM and its independently reopenable iced console.
- `bluevm-gui` and `bluevm-cli` provide the desktop and command-line controls.

## License

BlueVM is licensed under [GPLv3](LICENSE).
