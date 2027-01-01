# Windows 11 guests

BlueVM can install and run Windows 11 for x64 processors. You need two files:

1. **The Windows 11 ISO.** Download **Windows 11 Disk Image (ISO) for x64 devices** from [Microsoft](https://www.microsoft.com/software-download/windows11), and compare its SHA-256 with the one on that page.
2. **The drivers for BlueVM's devices.** Windows has none of its own for them. Download [virtio-win-0.1.302.iso](https://fedorapeople.org/groups/virt/virtio-win/direct-downloads/archive-virtio/virtio-win-0.1.302-1/virtio-win-0.1.302.iso) (837 MB) from the Fedora project. BlueVM checks its SHA-256.

Before you install:

- **You need your own Windows license.**
- **The VM gets a [TPM and Secure Boot](security.md#tpm-and-secure-boot)**, which Windows 11 asks for. If you turn one of them off, BlueVM skips Setup's check, and Microsoft [does not support such installations](https://support.microsoft.com/windows/ways-to-install-windows-11-e0edbbfb-cfc5-4011-868b-2ce77ac7c70e).
- **v0.22 and older stop listing the whole library once it contains such a VM.** Existing VMs do not change. A Windows VM from v0.22 starts as before, and you can turn both on for it.

## Install Windows

Choose the Windows ISO in **New VM**. BlueVM recognizes it, selects UEFI firmware and suggests 4 vCPUs, 6144 MiB of RAM and a disk of 64 GiB. Choose the ISO with the drivers as well, and allow the unverified image. Or use the CLI, which has the same defaults:

```powershell
.\bluevm.exe create Win11 --iso .\Win11_26H2_English_x64.iso --drivers .\virtio-win-0.1.302.iso --allow-unverified
.\bluevm.exe start Win11
```

1. Windows Setup starts by itself. Choose the language, the edition and the empty disk, as on a PC. Setup restarts the VM several times.
2. BlueVM installs the drivers during Setup, so the network works when Windows asks for an account.
3. At the first login, a script installs the tools for the clipboard, the clock, resizing and **Reclaim space**, and sets the time zone of your PC, which Setup does not ask for. This takes one or two minutes, and the clock shows another time until then. Afterwards, restart Windows once.

The VM has two more DVD drives for this, one with the drivers and one with the answers for Setup. BlueVM removes them once the tools have answered. The Windows ISO is not modified, and the VM does not need it anymore after Setup's first restart.

## What works, and what differs from Linux

- **As with Linux:** port forwards, resizing, the seamless pointer, the clipboard for text and images, copying files [into](clipboard-and-files.md#copy-files-into-the-guest) and [out of](clipboard-and-files.md#copy-files-from-the-guest) the guest, [commands from Windows](commands.md), the [microphone](display-and-sound.md#microphone), [suspend and resume](suspend-and-snapshots.md#suspend-and-resume), [snapshots](suspend-and-snapshots.md#snapshots), clones, **Reclaim space**, **Reclaim memory** and **Shut down**.
- **Shared folders** need [WinFsp](https://winfsp.dev). Install it once in the guest and restart. All folders then appear on one drive, usually `Z:`. It shows the free space of the folder that has the most.
- **Larger disk:** BlueVM does not change the partitions of Windows. Extend the volume in the guest's **Disk Management** after the next start. Setup puts a recovery partition behind it, which you have to remove first.
- **Snapshots grow once a month.** Windows then optimizes its drive and moves many files, which a VM with snapshots stores a second time. In our test, this added more than 15 GB. If you keep snapshots, turn off the schedule in the guest's **Defragment and Optimize Drives**. Deleted files free their space on the host without it.
- **Memory:** Windows only gives RAM back [when you ask for it or the host runs low](disk-and-memory.md#give-memory-back-to-windows), not by itself as Linux does.
- **Display scaling** does not follow the host. Choose it in the guest's display settings.
- **A clone is the same Windows installation**, with the same computer name, accounts and license. Change the name before you connect both to a network.
- **Upgrades:** put the Windows ISO into the [DVD drive](disk-and-memory.md#dvd-drive) and run its `setup.exe`. It checks the PC again, which passes if the VM has a TPM and Secure Boot.
- **Speed:** there is no 3D acceleration, so the guest's processors draw everything.
- **Not tested:** Windows 7, 8, 8.1, 10 and Windows Server. Windows 8 and newer support both UEFI and [legacy BIOS](linux-guests.md#legacy-bios) firmware (defaulting to UEFI). **Windows 7 requires legacy BIOS firmware** because pure OVMF has no CSM. Note that `virtio-win-0.1.302.iso` has no `viogpudo` or `viofs` driver for Windows 7, so Windows 7 uses the Bochs VBE framebuffer and does not support shared folders. Windows for ARM and builds older than Windows 7 are refused.

## BitLocker

**Windows 11 encrypts its disk by itself** if the VM has a TPM and Secure Boot: during the installation, or as soon as you have turned both on for an existing VM. This rewrites all data, so a VM with snapshots stores it a second time. With a local account, the key stays on the disk in the clear, so nothing is protected yet and Windows never asks for a recovery key. Once someone signs in with a Microsoft account, Windows protects the key with the TPM and keeps the recovery key in [that account](https://aka.ms/myrecoverykey). In Windows Pro, you can also turn on BitLocker yourself. BlueVM was tested that way, but not with a Microsoft account. **Keep the recovery key outside the VM.** Windows asks for it:

- after you have turned the TPM off, or copied the VM's folder to another PC,
- after you have turned Secure Boot off or on, or changed the firmware settings.

Suspending, snapshots, restores and clones on the same PC need no recovery key. An [exported VM](clone-and-back-up.md#back-up-and-move-a-vm) takes its TPM along and needs none either.

If the PC's processor or its Windows version lacks what Windows guests need, `bluevm doctor` says so. They use the clock and timers of Hyper-V, which Windows Hypervisor Platform passes on.
