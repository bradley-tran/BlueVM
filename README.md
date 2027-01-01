# BlueVM

BlueVM is an experimental virtual machine manager for Windows. Its Rust engine runs 1-8 x86-64 virtual CPUs on [Windows Hypervisor Platform](https://learn.microsoft.com/en-us/virtualization/api/hypervisor-platform/hypervisor-platform) (WHP). The iced desktop manager and the `bluevm` CLI use the same local VM library.

## Install Linux

1. Enable CPU virtualization in firmware. Run `optionalfeatures.exe`, select **Windows Hypervisor Platform**, then restart Windows if prompted.
2. Extract the Windows x64 ZIP. Keep `bluevm-gui.exe`, `bluevm.exe` and `bluevm-runner.exe` together. From PowerShell in that folder, run `.\bluevm.exe doctor`. This executes a tiny guest and checks its serial output.
3. Choose one of the three verified amd64 installers below, or [use another Linux ISO](docs/linux-guests.md#use-another-linux-iso). **Download ISO** in the manager opens the publisher's URL in your browser. You can also run `bluevm images --json` to see exact filenames, sizes, SHA-256 hashes, URLs and default memory settings. BlueVM checks the size and SHA-256 of your local file when you create a VM, change the installer path or boot live media. Renamed files work.

| Installer | Default RAM | Official checksums |
| --- | --- | --- |
| [Debian Live 13.8.0 Xfce](https://cdimage.debian.org/debian-cd/13.8.0-live/amd64/iso-hybrid/debian-live-13.8.0-amd64-xfce.iso) | 4096 MiB | [Debian SHA256SUMS](https://cdimage.debian.org/debian-cd/13.8.0-live/amd64/iso-hybrid/SHA256SUMS) |
| [Ubuntu Desktop 26.04.1 LTS](https://releases.ubuntu.com/26.04.1/ubuntu-26.04.1-desktop-amd64.iso) | 6144 MiB | [Ubuntu SHA256SUMS](https://releases.ubuntu.com/26.04.1/SHA256SUMS) |
| [Fedora Workstation 45](https://download.fedoraproject.org/pub/fedora/linux/releases/45/Workstation/x86_64/iso/Fedora-Workstation-Live-45-1.4.x86_64.iso) | 4096 MiB | [Fedora CHECKSUM](https://download.fedoraproject.org/pub/fedora/linux/releases/45/Workstation/x86_64/iso/Fedora-Workstation-45-1.4-x86_64-CHECKSUM) |

4. Open **bluevm-gui.exe**, choose **New VM**, name the VM and browse to the ISO or drop it onto the window. All guests default to 2 vCPUs, a 32 GiB sparse RAW disk on NTFS, a 1280×720 desktop, audio playback, bidirectional shared clipboard and IPv4 NAT. A manual memory choice takes precedence. For Ubuntu, BlueVM warns if you choose fewer than 2 vCPUs, less than 6144 MiB RAM or a disk under 25 GiB. You can still save the configuration. Leave enough free host space for the disk to grow.
5. Choose **Create VM**, then **Start VM**. Click the console to focus the guest keyboard. Press **Right Ctrl** to release input.
6. Install to the new virtual system disk `/dev/vda`. The read-only installer is `/dev/vdb`. To encrypt the disk, see [Disk encryption](docs/security.md#disk-encryption).
   - **Debian:** open **Install Debian** and choose **Erase disk**.
   - **Ubuntu:** select **Install Ubuntu**, **Interactive installation**, then **Erase disk and install Ubuntu**. LVM under **Advanced features** works too, but BlueVM cannot [enlarge the root](docs/disk-and-memory.md#give-a-vm-a-larger-disk) later.
   - **Fedora:** select **Install Fedora Linux** and keep **Use entire disk**. The default layout works: an ext4 `/boot` partition and a Btrfs root.
7. Complete installation and restart. BlueVM reads the installed kernel and matching initrd directly from the system disk, including after updates and snapshot restores. The ISO is no longer needed, and the VM gets an empty [DVD drive](docs/disk-and-memory.md#dvd-drive). Live-session changes are temporary.

Upgrade all three executables together. VMs from v0.1–v0.7 keep their Debian profile, resource settings, storage format and snapshots. Both configuration versions 1 and 2 support the `installer_id` field. The field identifies the original installer even after guest updates. BlueVM versions before v0.8 can lose this field when saving Ubuntu settings.

**v0.13 and older cannot list a library that contains a Fedora VM or a VM made from an unverified ISO.** They report an error instead of showing the other VMs. Existing Debian and Ubuntu VMs need no changes.

## Documentation

| Topic | What you find there |
| --- | --- |
| [Linux guests](docs/linux-guests.md) | Other Linux ISOs, which distributions were tested, UEFI and legacy BIOS firmware with boot menus, and how BlueVM shortens the installation of Ubuntu |
| [Windows guests](docs/windows-guests.md) | Which files you need, how to install Windows 11 (and older Windows 7/8/8.1/10 in BIOS mode), what differs from Linux, and BitLocker |
| [Security](docs/security.md) | TPM 2.0, Secure Boot and disk encryption in the guest |
| [Suspend and snapshots](docs/suspend-and-snapshots.md) | Continue a VM later, also after Windows restarts, and go back to an earlier state |
| [Clone and back up](docs/clone-and-back-up.md) | Copy a VM, export it into one file and import it on another PC |
| [Disk and memory](docs/disk-and-memory.md) | Enlarge the disk, use the DVD drive, choose processors and RAM, and give unused disk space and RAM back to Windows |
| [Display and sound](docs/display-and-sound.md) | Display adapters, resolution and scaling, audio and the microphone |
| [Clipboard and files](docs/clipboard-and-files.md) | Share the clipboard, copy files into and out of the guest, and share folders |
| [Commands](docs/commands.md) | Run a command in the guest from a script on Windows |
| [Networking](docs/networking.md) | NAT, port forwards for the PC and the LAN, SSH and networks between VMs |
| [Development](docs/development.md) | Build BlueVM, how it works inside, and its tests |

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
.\bluevm.exe forward add Debian lan:8080:80
.\bluevm.exe network Debian nat --join lab
.\bluevm.exe copy Debian .\report.pdf
.\bluevm.exe copy Debian:/home/me/report.pdf .
.\bluevm.exe exec Debian -- systemctl status ssh
.\bluevm.exe reclaim Debian
.\bluevm.exe reclaim Debian --memory
.\bluevm.exe rename Debian Work
.\bluevm.exe stop Work
.\bluevm.exe set Work --disk 64
.\bluevm.exe export Work D:\Backup\Work.bluevm
.\bluevm.exe disc insert Work .\rescue.iso
```

Closing either window or exiting the CLI leaves the VM running in the current Windows session. **Open console** or `console` reconnects. Shutdown and restart simulate the ACPI power button. Confirm shutdown inside the guest if prompted. GNOME powers off without asking. For a restart, the runner starts a fresh boot after shutdown. When you sign out of Windows, shut down or restart the PC, BlueVM [suspends running VMs](docs/suspend-and-snapshots.md#suspend-and-resume), and [resumes them after you sign in](docs/suspend-and-snapshots.md#resume-after-sign-in) if you turn that on.

Use `stop Debian --force` only when necessary. It cuts power and can lose guest data. `delete Debian` permanently removes a stopped VM and its disk after name confirmation. `--yes` skips the prompt.

You can rename a VM at any time with `rename`, or in **Settings** while it is running or stopped. The name in the Windows volume mixer changes at the next start. The guest keeps its own host name.

## Limits and troubleshooting

- BlueVM boots Linux, directly, with [UEFI firmware](docs/linux-guests.md#uefi-firmware) or with [legacy BIOS firmware](docs/linux-guests.md#legacy-bios), and [Windows](docs/windows-guests.md) (11 on UEFI; 7/8/8.1/10 on BIOS or UEFI), with a `virtio-gpu` 2D display (or Bochs VBE / VGA text mode / fixed software framebuffer), PS/2 keyboard and fallback mouse, virtio-input tablet and virtio-pci or SATA/AHCI block devices.
- Guests other than Linux, Windows and simple real-mode BIOS images, 3D GPU acceleration ([a study of the options](docs/3d-acceleration.md)), choosing a certain audio device of the host, copying files from the guest to Windows by drag-and-drop, rich-text/HTML clipboard transfers and USB are outside v0.29.
- All 1–8 vCPU guests require WHP Local APIC (`xAPIC`) emulation. BlueVM provides a 24-pin Intel `82093AA` I/O APIC (`0xfec0_0000`), ACPI `DSDT` `_PRT` INTx routing (GSIs 16–23), and per-device MSI-X vectors across all vCPUs. All Virtio devices use the modern Virtio 1.0 PCI transport, including multi-queue `virtio-blk` (`1af4:1042`, one queue and vector per vCPU on `/dev/vda`), `virtio-net` (`1af4:1041`, split RX/TX vectors), and `virtio-rng` (`1af4:1044`, host entropy via Windows `BCryptGenRandom`). CPU hotplug and affinity controls are unavailable.
- Networking supports IPv4 NAT, TCP and UDP forwards from the PC or the [LAN](docs/networking.md#open-a-forward-for-the-lan), and [networks between the VMs](docs/networking.md#networks-between-vms) of one PC. IPv6 and bridging to the LAN are unavailable. For connection problems check `ip -4 addr`, `ip route` and `getent ahostsv4 deb.debian.org` inside the guest, then check Windows connectivity. A VM can boot without internet access.
- Use trusted images and disposable workloads. This early device implementation has not been audited for hostile guests. [Export](docs/clone-and-back-up.md#back-up-and-move-a-vm) important VMs regularly.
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
