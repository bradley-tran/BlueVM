# Revision history of BlueVM

## 0.30.0 -- 2027-01-01

- **BSD guests (FreeBSD / GhostBSD, OpenBSD, NetBSD):** auto-detected from installation ISOs (including El Torito UEFI images), booting with a `virtio-scsi` CD-ROM, Bochs GOP/VBE **Software framebuffer**, **Intel HD Audio**, PS/2 IntelliMouse scroll wheel, and 6144 MiB default RAM for GhostBSD LiveCD. See [BSD guests](docs/linux-guests.md#bsd-guests).
- **Console Paste (`Right Ctrl + V` or Paste button):** types Windows clipboard text into the guest as paced PS/2 keystrokes whenever no clipboard agent is connected—works in BSD, ReactOS, login prompts, and BIOS/UEFI menus with no setup.
- **BSD clipboard and file copy (FreeBSD / GhostBSD):** click **Set up clipboard** in the console toolbar (or run `fetch -qo - http://10.0.2.1/bsd | sudo sh`, served directly from the NAT gateway with no ISO) to install BlueVM's zero-dependency X11 SPICE VDAgent bridge. Supports bidirectional UTF-8 text, PNG/BMP images, and drag-and-drop file copy into the guest. See [Shared clipboard](docs/clipboard-and-files.md#shared-clipboard).
- **Configured display resolution for BIOS and BSD guests:** constrained Bochs EDID timings and range limits to the VM's configured resolution, patched SeaVGABIOS to read BAR2 EDID on `virtio-vga` (`1af4:1050`), and enabled the Bochs GOP framebuffer for UEFI BSD guests so guests start at the selected 720p, 900p, or 1080p mode instead of locking to 720p or jumping to 1080p.
- **FreeBSD / GhostBSD VirtIO, MMIO, and SMBIOS compatibility:** handled pre-`DRIVER_OK` `virtio-console` control-queue handshakes and `virtio-rng` notifications without `Q_ENABLE`, raised `virtio-blk` `SIZE_MAX` to 4 MiB for FreeBSD's `maxphys`, added SSE/SSE2 XMM MMIO load/store emulation (`movups`/`movaps`/`movdqu`/`movdqa` and scalar moves) for Xorg VGA planar saves at `0xA0000`, and fixed SMBIOS 3.0 Type 17 `Size` reporting on UEFI so FreeBSD / GhostBSD read actual VM RAM instead of 32767 MiB during installation.
- **OpenBSD BIOS and UEFI boot compatibility:** emulated reads of AMD `MSR_HWCR` (`0xc001_0015`) returning `0` so OpenBSD does not `#GP`-panic and reboot during `tsc_identify()` on AMD Family 10h+ hosts; handled 32-bit PCI configuration writes to `MSIX_CAP_OFF` and allowed VirtIO BAR1 MSI-X table decoding when `PCI_COMMAND_IO` is enabled on I/O-BAR devices so OpenBSD receives MSI-X interrupts on both BIOS and UEFI instead of hanging in `diskconf()` / `softraid0`.
- **NetBSD virtual CD-ROM compatibility:** implemented SCSI `READ(6)` (`0x08`) and no-op `SYNCHRONIZE CACHE(10)` (`0x35`) in the virtual `virtio-scsi` DVD-ROM so NetBSD's `cd(4)` driver mounts `cd0a` cleanly on both UEFI and BIOS.
- VMs that you suspended with v0.16 or newer resume in v0.30. Existing VMs need no changes.

## 0.29.0 -- 2027-01-01

- **Legacy BIOS firmware (SeaBIOS + SeaVGABIOS):** choose **BIOS** under **Firmware** in **New VM**, or pass `--firmware bios` to `bluevm create`. Boots BIOS-only Linux ISOs (isolinux / GRUB-on-MBR / non-hybrid El Torito CDs), MBR-installed Linux disks, real-mode BIOS payloads, and older x64 Windows (**Windows 7, 8, 8.1, and 10**) in legacy BIOS mode. See [Legacy BIOS](docs/linux-guests.md#legacy-bios) and [Windows guests](docs/windows-guests.md).
- **80×25 / 80×50 VGA text mode and Bochs VBE display:** BlueVM renders the VGA text buffer at `0xB8000` with SeaVGABIOS's CP437 8×16 font, CRTC scrolling, and hardware cursor, plus 16/24/32 bpp VBE linear framebuffers before switching to **Virtio GPU** when the guest driver loads.
- **Older Windows guests:** BlueVM now detects Windows 7, 8, 8.1, 10, and Server 2008 R2+ (x64). Windows 7 requires BIOS firmware and uses the Bochs VBE framebuffer (`virtio-win` has no `viogpudo` or `viofs` driver for Windows 7). The driver and guest tool scripts select the matching `w7`/`w8`/`w8.1`/`w10`/`w11` folder automatically.
- **BIOS installation CD-ROM:** Linux VMs with BIOS firmware attach the installer ISO as a `virtio-scsi` CD-ROM (`/dev/sr0`), matching the post-install DVD drive and supporting non-hybrid El Torito ISOs.
- **Legacy PCI-IDE (PIIX3 `8086:7010`):** choose **Legacy IDE drives** in **New VM** (BIOS mode) or pass `--firmware bios --ide on` to `bluevm create` for ReactOS and older BIOS systems lacking VirtIO or AHCI drivers (auto-selected for ReactOS ISOs, with ATA hard disk, ATAPI CD-ROM, Bus Master DMA, and Intel HDA audio; unsupported VirtIO tablet, shared-folder, console, RNG, and memory balloon devices are omitted).
- **Press Esc** during the SeaBIOS startup screen to open its boot menu. The console forwards keys automatically until the guest loads its tablet driver.
- **No TPM or Secure Boot in BIOS mode.** Existing Direct and UEFI VMs keep configuration versions 1–7 untouched.
- **v0.28 and older show a note instead of a VM with BIOS firmware.** They continue to work with all other VMs.
- VMs that you suspended with v0.16 or newer resume in v0.29.

## 0.28.0 -- 2026-12-30

- **Copy files and folders out of the guest**, with **Copy from guest** in the manager or `bluevm copy Debian:/home/me/report.pdf .`. This works in Linux and Windows guests, without a shared folder and without anybody logged in. Nothing on your PC is replaced. See [Copy files from the guest](docs/clipboard-and-files.md#copy-files-from-the-guest).
- **Run commands in the guest from Windows:** `bluevm exec Debian -- systemctl status ssh` prints the output and returns the exit code, so it suits scripts. The commands run as `root` or `SYSTEM`. See [Run commands in a guest](docs/commands.md).
- **Open a port forward for your LAN**, so that your phone or another PC reaches a server in the guest. Check **Open for LAN** in **Settings**, or run `bluevm forward add Debian lan:8080:80`. Forwards stay closed for others until you do this. Windows Firewall can ask for permission. See [Open a forward for the LAN](docs/networking.md#open-a-forward-for-the-lan).
- Copying out and `exec` need the QEMU guest agent, which also corrects the clock. Fedora Workstation and Windows guests have it. On Debian, Ubuntu and Pop!_OS, run `sudo apt install qemu-guest-agent` once.
- **Fedora limits the agent.** BlueVM shows the command that lets it read files. For `exec`, see [Fedora, AlmaLinux and their relatives](docs/commands.md#fedora-almalinux-and-their-relatives).
- Restart a VM that v0.27 still runs before you use these. BlueVM reminds you.
- An imported VM has no forwards open for the LAN. v0.27 opens such forwards for your PC only.
- VMs that you suspended with v0.16 or newer resume in v0.28. Existing VMs need no changes.

## 0.27.0 -- 2026-12-27

- **VMs give unused RAM back to Windows while they run.** Until now, a VM kept all RAM that it had ever used until it stopped. In Linux guests this happens by itself, some seconds after a program has freed its memory. You do not have to install or turn on anything. See [Give memory back to Windows](docs/disk-and-memory.md#give-memory-back-to-windows).
- **Reclaim memory** in the manager, or `bluevm reclaim <vm> --memory`, also gets back the RAM that the guest uses to cache files. `bluevm reclaim <vm>` still frees disk space.
- **If Windows runs low on RAM, BlueVM does this by itself**, one VM after the other. A quarter of its RAM always stays available to the guest.
- **Windows guests** give memory back at these two moments, and pause around ten times for 0.1 seconds. After its start, a Windows 11 guest with 6 GiB went from 6.1 to 3.0 GiB. The guest tools that BlueVM installs already contain the driver.
- If a guest needs memory again that it has given back, it waits about 2 seconds per GiB for it.
- See how much RAM a running VM uses on Windows in the manager, with `bluevm info` and as `memory_used_bytes` in `--json`.
- **Fix a VM that took its whole RAM on Windows after a snapshot.** This affects v0.19 to v0.26 and each snapshot of a running VM. In our test, a VM with 4 GiB went from 2.3 to 4.1 GiB and stayed there. Now it takes no more than before.
- **The README is much shorter.** Its details are now in separate guides under [docs](README.md#documentation).
- v0.26 cannot resume memory that v0.27 has saved. It says so, and the VM can still start without it.
- VMs that you suspended with v0.16 or newer resume in v0.27. They give memory back once the guest has restarted. Existing VMs need no changes.

## 0.26.0 -- 2026-12-27

- **Copy files into the guest: drag them from Explorer onto the console**, or run `bluevm copy Debian .\report.pdf`. This works in Linux and Windows guests and needs only the agent that the clipboard already uses. The files arrive on the desktop or in **Downloads**, and nothing is overwritten. See [Copy files into the guest](docs/clipboard-and-files.md#copy-files-into-the-guest).
- It follows the setting **Clipboard sharing**. For folders and for files from the guest to Windows, use shared folders as before.
- **Use your microphone in the guest**, for calls, dictation and recordings. It is off until you check **Microphone** in **Settings** or run `bluevm set <vm> --microphone on`. BlueVM only opens it while a program in the guest records, and the console has a button to mute it. See [Microphone](docs/display-and-sound.md#microphone).
- An imported VM starts with its microphone off. Clones keep the setting.
- **Fix transfers out of the guest that stopped and never continued.** This affects v0.2 to v0.25, all guests, and uploads as well as downloads from the guest through a port forward. If the guest sent faster than BlueVM could pass on, packets were lost, and the connection could hang after that. In our tests, 9 of 20 transfers of 115 to 300 MB hung. Now none of 30 does.
- **To get this fix, shut down or suspend each running VM, install v0.26 and start the VM again.**
- v0.25 cannot resume memory that v0.26 has saved. It says so, and the VM can still start without it.
- VMs that you suspended with v0.16 or newer resume in v0.26. Existing VMs need no changes and have no microphone.

## 0.25.0 -- 2026-12-26

- **VMs can reach each other over a network.** Enter the same name under **VM network** in **Settings**, or use `bluevm network Web nat --join lab`. The guests find each other by name, for example `web.internal`, and each keeps a fixed address. See [Networks between VMs](docs/networking.md#networks-between-vms).
- **Private keeps a VM away from the internet, your LAN and Windows.** It only reaches the VMs of its network. Port forwards from Windows still work.
- See the name and address of a VM and of the others in its network in **Settings** and with `bluevm info`.
- **Resume VMs after you sign in to Windows**, if BlueVM suspended them because you signed out or restarted the PC. This is off until you choose **Resume after sign-in** in **Settings** or run `bluevm set <vm> --resume-after-sign-in on`. The VMs run without a window. See [Resume after sign-in](docs/suspend-and-snapshots.md#resume-after-sign-in).
- Clones and imports stay in the network of the original and get a free address.
- v0.24 shows a note instead of a VM that is in a network, or has a snapshot from when it was. It works with all other VMs.
- VMs that you suspended with v0.16 or newer resume in v0.25. Existing VMs need no changes and are in no network.

## 0.24.1 -- 2026-12-26

- **Security fix: a guest could reach programs on Windows that only listen on `127.0.0.1`.** This affects v0.2 to v0.24.0. Once a program on Windows had connected through a TCP forward, the guest saw it under the address `10.0.2.254`. Through this address, the guest could connect to any TCP or UDP port of `127.0.0.1`, for example a database or a development server. Without **NAT**, a VM was not affected.
- **To get the fix, shut down or suspend each running VM, install v0.24.1 and start the VM again.** A running VM keeps the old version until then. The settings do not change, and forwards work as before.
- VMs that you suspended with v0.16 or newer resume in v0.24.1.

## 0.24.0 -- 2026-12-26

- **Back up a VM or move it to another PC in one file.** Choose **Export** and **Import** in the manager, or use `bluevm export` and `bluevm import`. The file contains the disk, all snapshots, the UEFI settings and the TPM, so Windows with BitLocker starts without its recovery key. See [Back up and move a VM](docs/clone-and-back-up.md#back-up-and-move-a-vm).
- **A password encrypts the exported file. Nobody can recover a lost one.** Without a TPM in the VM, you can also export without a password.
- Exports contain no saved memory, shared folders or discs. Snapshots with memory become snapshots of the disk only.
- Check a file without importing it, with **Check file** or `bluevm import --check`.
- **Installed VMs have a DVD drive.** Insert and eject an ISO while the VM runs, in **Settings** or with `bluevm disc`. VMs that you suspended with an older version get the drive when the guest restarts. See [DVD drive](docs/disk-and-memory.md#dvd-drive).
- **Start a VM from the disc once**, for example with a rescue system, with **Start from disc** or `bluevm start --from-disc`.
- **Do not copy the folder of a VM as a backup anymore.** Its TPM and saved memory only open under your Windows account on the same PC.
- **Fix a Windows VM that rarely stopped a few seconds after its start** with `MMIO decode failed` and `unsupported 0x0f MMIO opcode 0x11`. Windows drew its start screen while it had switched the memory of the display off for a moment.
- Fix about 44 seconds of extra time at roughly every 30th start of Windows. The firmware rewrote its memory for settings when that was full of old values. BlueVM now removes them before the start.
- v0.23 shows a note instead of an imported VM that has snapshots and a new hardware ID. It works with all other VMs, but cannot resume memory that v0.24 has saved.
- VMs that you suspended with v0.16 or newer resume in v0.24. Existing VMs need no changes.

## 0.23.0 -- 2026-12-26

- **VMs with UEFI firmware can have a TPM 2.0 and Secure Boot.** Both are on for new Windows VMs, so Windows 11 installs without skipping Setup's check. For Linux, turn them on in **New VM** or with `--tpm on` and `--secure-boot on`. See [TPM and Secure Boot](docs/security.md#tpm-and-secure-boot).
- Turn both on or off later for a stopped VM, in **Settings** or with `bluevm set`. This includes VMs from v0.21 and v0.22. **Turning the TPM off deletes the keys in it**, so the CLI asks first.
- **Use disk encryption in the guest:** BitLocker in Windows, and the encryption that the installers of Ubuntu, Fedora, Debian and Pop!_OS offer. **Windows can turn it on by itself**, so keep the recovery key outside the VM. See [Disk encryption](docs/security.md#disk-encryption).
- Show the question for the disk password in the console if the guest cannot do so yet. Ubuntu 26.04, Pop!_OS and Debian from the network installer only load their driver for **Virtio GPU** from the encrypted disk, so the window stayed black.
- **Encrypt saved memory.** This applies to suspended VMs and to snapshots with memory, for all VMs and without a setting. Only your Windows account on the same PC can open it. Memory from older versions stays readable and unencrypted until you delete it, and `bluevm snapshot list` and the manager show it.
- **One VM that BlueVM cannot read no longer hides all others.** The manager and `bluevm list` show it with its name and the reason, for example a newer version of BlueVM or a damaged `vm.json`. With `--json`, its `state` is `Unreadable`.
- An administrator of the guest can change the Secure Boot keys, because Windows Hypervisor Platform lacks the protected mode that prevents it. The TPM has no certificate of a manufacturer.
- **v0.22 and older stop listing the whole library once it contains a VM with a TPM or Secure Boot.** Without such a VM, you can still go back to v0.22.
- Pop!_OS 26.04 is now tested. Like the other distributions outside of the verified images, it stays an unverified image that you have to allow.
- Building BlueVM now needs [Strawberry Perl](https://strawberryperl.com), and the first build takes about ten minutes longer.
- VMs that you suspended with v0.16 or newer resume in v0.23. Existing VMs need no changes.

## 0.22.0 -- 2026-12-25

- **Install and run Windows 11.** Choose its ISO in **New VM**, together with the ISO that has the drivers for BlueVM's devices. BlueVM recognizes Windows, suggests suitable settings, and installs the drivers and guest tools during the installation. See [Windows 11 guests](docs/windows-guests.md).
- Windows guests have the same functions as Linux guests: port forwards, resizing, the seamless pointer, clipboard, sound, suspend, snapshots, clones and **Reclaim space**. Shared folders need WinFsp in the guest.
- **There is no TPM and no Secure Boot. BlueVM skips Setup's check for them, and Microsoft does not support such installations.** You need your own Windows license. Leave BitLocker off, because saved memory would contain the key.
- Pass the drivers to `bluevm create` with `--drivers <iso>`. For a Windows ISO, `--firmware`, `--cpus`, `--memory` and `--disk` have their own defaults. `bluevm images` lists the drivers, and `bluevm doctor` says whether the PC can run Windows guests.
- **Start Debian directly in about 9 seconds instead of 19**, until it answers over the network. The verified Debian image drew its first messages without a cache, which took most of that time. Its text consoles are now also visible with **Virtio GPU**.
- Fix images that arrive in the guest shifted by three pixels, with three colored ones in the lower left corner. This concerned images that a Windows program copies in an older format.
- Fix a VM that stops with `MMIO decode failed` and `truncated MMIO instruction`. The guest had an instruction for a device that began at the end of one memory page and continued on the next. Whether a guest has one depends on its kernel and drivers, so an update could bring it.
- Fix the clock chip of VMs with UEFI firmware, which reported an empty battery. The firmware's time service failed because of that.
- **v0.21 and older stop listing the whole library once it contains a VM with Windows.** Without such a VM, you can still go back to v0.21.
- VMs that you suspended with v0.16 or newer resume in v0.22. Existing VMs need no changes.

## 0.21.0 -- 2026-12-25

- **Start VMs with UEFI firmware.** Choose **UEFI** under **Firmware** in **New VM**, or pass `--firmware uefi` to `bluevm create`. The guest then shows its own boot menu, for example to go back to an older kernel. The console passes keys to it without a click. See [UEFI firmware](docs/linux-guests.md#uefi-firmware).
- Start Linux systems that BlueVM cannot start directly, such as those with systemd-boot or a unified kernel image. For an ISO without a suitable menu entry, **New VM** suggests UEFI and says why.
- Snapshots, restores and clones include the firmware's settings, such as the boot order. Suspend and resume also work in the firmware and in the boot menu.
- Show the firmware of a VM in the manager, in `bluevm info` and as `firmware` with `--json`.
- Direct start stays the default, and existing VMs do not change. You choose the firmware when you create a VM, and cannot change it later.
- There is no Secure Boot and no TPM. **Leave disk encryption off**, because saved memory would contain the key.
- **v0.20 and older stop listing the whole library once it contains a VM with UEFI firmware.** Without such a VM, you can still go back to v0.20.
- Fix a guest clock that ran too fast until the next restart. In rare cases, a guest that started on a busy host measured the speed of the processor wrong.
- VMs that you suspended with v0.16 or newer resume in v0.21. Existing VMs need no changes.

## 0.20.0 -- 2026-12-25

- Start more Linux distributions after their default installation: AlmaLinux 10, openSUSE Tumbleweed, Arch Linux, CachyOS and MX Linux. The Debian network installer is now tested as well. All of them stay unverified images that you have to allow. See [Use another Linux ISO](docs/linux-guests.md#use-another-linux-iso) for the tested versions.
- Read the installed kernel from XFS, Btrfs and FAT as well as ext4, also on LVM volumes. On Btrfs, BlueVM follows subvolumes and snapshots, so `snapper rollback` works.
- Read Limine and Syslinux menus, and GRUB menus that are split into several files.
- Start Ubuntu that was installed with LVM, and Debian or Ubuntu with a separate `/boot`. BlueVM cannot enlarge a root on LVM.
- Start the MX Linux ISO, using its entry with systemd.
- Show the graphical installer of AlmaLinux and related systems. Until now, it started in text mode.
- Follow a fixed `GRUB_DEFAULT` that names a menu entry by its ID or title. Until now, BlueVM started the first entry instead. **An existing VM with such a setting can start another kernel than before.**
- Describe the VM to the guest through SMBIOS tables, as "BlueVM Virtual Machine". Programs such as the CachyOS installer need them. They also appear in existing VMs.
- **Fix guests that rarely stand still for a minute or longer, often while they start.** About one in a million completed disk requests did not wake the guest, which then waited until something else used the disk. Earlier versions have the problem as well. The same fix protects the network, shared folders, display, audio, clipboard and pointer.
- Do not pass a display scaling argument twice if an installer has copied it into the installed system.
- Say what is missing if an installed system cannot start, for example that a Btrfs volume has no boot menu.
- **Leave disk encryption off.** BlueVM cannot unlock the kernel, and saved memory would contain the key.
- **v0.19 and older cannot start VMs with the new file systems and boot menus.** They start the installer again or refuse, and leave the disk alone.
- VMs that you suspended with v0.16 or newer resume in v0.20. Existing VMs need no changes.

## 0.19.0 -- 2026-12-24

- Take snapshots while a VM runs. They include the memory, so a restore brings back all open programs. The guest pauses while its memory is saved, for about 2 seconds per 1.4 GB in our tests, or longer on a slow drive. Its network connections stay open. Use **Snapshots** in the manager or `bluevm snapshot create`. See [Snapshots](docs/suspend-and-snapshots.md#snapshots).
- Go back to a snapshot in one step while the VM runs. BlueVM first keeps the present state as a **Before restore** snapshot, unless you opt out. A VM that was running then runs again.
- Create, restore, delete and consolidate also work while a VM is suspended. You can delete snapshots of a running VM.
- Restoring memory also restores the hardware settings that belong to it, and BlueVM lists them first. Port forwards, shared folders and a larger disk stay as they are now.
- Rename a VM with `bluevm rename <vm> <new name>` in every state, or in **Settings** while it is running or stopped.
- Fix audio that stops when a VM resumes. A program that was playing got an input/output error. It now plays on after a suspend as well as after a snapshot.
- Report the saved memory of each snapshot in `bluevm snapshot list` (`memory_bytes`), and the resulting state after `bluevm snapshot restore` (`state`).
- **The memory in a snapshot is not encrypted**, and stays on the drive until you delete the snapshot.
- **Do not use VMs that have snapshots with memory with v0.18 or older.** Those versions lose the saved memory when they change such a VM.
- VMs that you suspended with v0.16 to v0.18 resume in v0.19. Existing VMs and snapshots need no changes.

## 0.18.0 -- 2026-12-24

- Change port forwards and shared folders while a VM runs. Use **Settings** in the manager, `bluevm share`, `bluevm network` or the new `bluevm forward list|add|remove`. The guest does not have to restart, and the changes also survive a restart. All other settings still need a shutdown. See [Port forwards](docs/networking.md#port-forwards) and [Shared folders](docs/clipboard-and-files.md#shared-folders).
- Removing a TCP forward only stops new connections. Open ones, such as an SSH session, continue. Removing a shared folder takes effect at once. Windows can then rename or eject it, and guest programs with open files there get an error.
- Forward UDP ports, for example with `bluevm forward add <vm> 5353:53/udp`.
- Fix a guest that stops early in its boot with `IO-APIC + timer doesn't work!` while the PC is busy. With all processors under load, 10 of 20 starts of Linux Mint failed before this change. Now all 20 succeed.
- **Every VM now has the folder `/mnt/shared`**, even without shared folders. It is empty until you add one.
- VMs that you suspended with v0.16 or v0.17 resume in v0.18. If such a VM had no shared folders, the first one that you add appears after the guest restarts, and BlueVM says so.
- **Resume and shut down suspended VMs before you go back to an older version.** v0.16 and v0.17 refuse a state that v0.18 has saved. v0.17 and older ignore UDP forwards, and remove them when they save a VM, for example when they suspend it. Existing VMs need no changes.

## 0.17.0 -- 2026-12-24

- Stop the picture from flashing black while something moves. The console skipped the guest's picture until each new frame had reached the graphics card. In captures of a moving picture, up to 44% of the time was black. Now none is.
- Show motion evenly at up to 60 frames per second. The VM dropped some frames of a 60 Hz animation, and the console could miss others. In a Debian test animation at 1920×998, the console now shows 60 different frames per second instead of 44. See [the measurements](docs/development.md#measuring-frame-delivery).
- Draw the console only when there is something new. With a still picture, it used to redraw about 60 times per second.
- Take less processor time from the guest. With **Virtio GPU**, BlueVM no longer compares every frame with the one before.
- Add opt-in counters for the console's frames with `RUST_LOG=bluevm=info,bluevm_runner=debug`.
- VMs that you suspended with v0.16 resume in v0.17. Existing VMs need no changes for the smoother picture.
- Scale GNOME, KDE Plasma and Xfce to match Windows. With **Virtio GPU**, they now use the display scaling of the monitor that shows the console, for example 125%, instead of 100%. GNOME and Plasma also follow while they run, for example when you move the console to another monitor. There is nothing to install in the guest. **Existing VMs change their scale as well.** A DPI that you chose in Xfce stays, but in GNOME and Plasma, you may have to choose your own scale again. See [Display scaling](docs/display-and-sound.md#display-scaling) for the limits of each desktop.
- Keep the picture sharp if the guest is a few pixels smaller than the console. BlueVM used to stretch it, and now leaves a narrow border.

## 0.16.0 -- 2026-12-24

- Give a VM a larger disk with **Disk (GiB)** in **Settings** or `bluevm set <vm> --disk <GiB>`. At the next start, BlueVM extends the guest's root partition and the guest extends its file system. A swap partition behind the root moves to the new end. Layouts that BlueVM does not recognize stay as they are, with an explanation. See [Disk space](docs/disk-and-memory.md#disk-space).
- Give deleted files' space back to Windows. The virtual disk now supports TRIM (discard and write zeroes), so the weekly `fstrim` of the guests frees space on the host drive. This works for existing VMs and above snapshots.
- Free that space immediately with **Reclaim space** in the manager or `bluevm reclaim <vm>`, which report how much Windows got back. This uses the QEMU guest agent. Fedora Workstation includes it. Debian and Ubuntu need the `qemu-guest-agent` package.
- Show how much space a VM takes on Windows in the manager, `info` and `list --json` (`disk_used_bytes`).
- Consolidating layers no longer stores blocks of zeros.
- **Resume and shut down suspended VMs before you upgrade.** v0.16 refuses to resume a state from v0.15, because the virtual disk has new features. The saved state stays, and v0.15 can still resume it.
- **v0.15 and older refuse to start a VM that has grown while it had snapshots.** Other VMs still work with them.

## 0.15.0 -- 2026-12-24

- Suspend a running VM and resume it later, even after Windows has restarted. Use **Suspend** and **Resume** in the manager, or `bluevm suspend` and `bluevm start`. The guest needs no support for this, so it also works during an installation. See [Suspend and resume](docs/suspend-and-snapshots.md#suspend-and-resume).
- Suspend running VMs automatically when you sign out, shut down or restart Windows. Until now they lost power.
- Stop the manager and the console from holding up a sign-out. They now draw with Vulkan or Direct3D 12 only, because OpenGL kept a hidden window that never answered Windows.
- Set the guest's clock after a resume through the QEMU guest agent. Fedora Workstation includes the agent. Debian and Ubuntu need the `qemu-guest-agent` package.
- Give up a saved state with **Discard saved state** or `bluevm discard`. `list`, `info` and `--json` report the new state `suspended`.
- Refuse to resume if the virtual disk has changed, the file is damaged, or the processor is a different one. If a VM cannot be suspended, it continues to run.
- Every VM now has the `virtio-serial` device (`1af4:1043`), because it connects the guest agent. With the clipboard **Off**, the device has no clipboard port.
- **Resume and shut down suspended VMs before you change to another version of BlueVM.** v0.14 and older ignore a saved state and boot the VM normally. Existing VMs need no changes.

## 0.14.0 -- 2026-12-24

- Add Fedora Workstation 45 as a verified installer alongside Debian and Ubuntu. Its default layout works, with `/boot` on a separate ext4 partition and the root on Btrfs.
- Use other Linux ISOs after an explicit opt-in: **Use this unverified image** in the manager or `create --allow-unverified`. BlueVM starts the first usable entry in the ISO's own boot menu. It records the file's SHA-256 and refuses to boot the ISO if the file changes. See [Use another Linux ISO](docs/linux-guests.md#use-another-linux-iso).
- Boot installed Fedora and unverified guests through their Boot Loader Specification entries or `grub.cfg`, following the default entry that the guest has saved.
- Explain why an installed system cannot start, for example because `/boot` is on Btrfs or encrypted, and start the installer again.
- Tell guests that they run in a virtual machine. On GNOME, **Shut down** now powers off the guest. Without this, Fedora suspended and its screen stayed black.
- Report an ISO that is an incomplete download before computing its checksum.
- **v0.13 and older cannot list a library that contains a Fedora VM or a VM made from an unverified ISO.** Upgrade all three executables together. Existing VMs need no changes.

## 0.13.0 -- 2026-12-23

- Improve sparse RAW disk writes on new VMs and independent clones. BlueVM gathers payloads directly into reusable buffers, merges adjacent writes, and wakes the VM once per batch.
- Speed up installer reads and guest writes with aligned 64-bit atomic memory transfers. Optimize device emulation in debug builds and convert graphics updates in place to reduce the time disk requests spend waiting for the device lock.
- Avoid redundant Windows flushes on exclusively opened RAW disks when no write has been attempted since the last successful flush. Shutdown still forces a final sync.
- Bound outstanding block requests to 256 and their payloads to 64 MiB per device. A busy worker now leaves requests on the guest queue until space is available. Guest flushes, snapshot storage and existing VM settings are preserved.
- Add opt-in block I/O counters with `RUST_LOG=bluevm_vmm::block=debug` and a [Debian package installation and disk benchmark](scripts/bench-raw.sh).
- In five paired tests on one Windows host, a cached Debian Xfce toolchain install finished faster in every pair. Median time dropped from 12.02 s to 9.22 s (23%). Sequential throughput varied by workload. See the [test setup and measurements](docs/development.md#measuring-raw-write-performance).
- Install Ubuntu Desktop faster. On one Windows host, three complete installations with updates took 665 to 759 seconds. Two on v0.13.0 took 1,187 and 1,301 seconds. See [what changed](docs/linux-guests.md#ubuntu-installation-speed) and [the measurements](docs/development.md#measuring-a-full-ubuntu-installation).
- Decompress the installer's files on every CPU, just ahead of its single-threaded copy.
- Keep repeated package lookups in memory while the installer selects updates. The same packages are installed.
- Defer guest flushes while an installer ISO is attached. If the host crashes during installation, the VM must be installed again. Installed systems keep durable flushes.
- Skip the guest's second check of an ISO that BlueVM has already verified, and stop an unresponsive live desktop after 10 seconds instead of 90 when the installation ends.

## 0.12.0 -- 2026-12-21

- Clone a stopped, installed VM from its current disk or a snapshot with **Clone VM** in the manager or `bluevm clone <source> <name> [--snapshot <snapshot>]`. Each clone has its own sparse RAW disk, VM ID and MAC address and can boot without the source or its ISO.
- Customize CPU count, memory, display, resolution, audio, clipboard and networking before copying. Shared folders and TCP forwards start empty. Linux identities and credentials remain on the copied disk.
- Track progress and cancel with **Cancel** or **Ctrl+C**. The new VM appears in the library only after the copy finishes.

## 0.11.0 -- 2026-12-21

- Replace the legacy 8259A PIC-only interrupt path with an emulated 24-pin Intel `82093AA` **I/O APIC** (`0xfec0_0000`), ACPI `MADT` + `DSDT` `_PRT` PCI interrupt routing (GSIs 16–23), and **MSI-X** on all Virtio PCI devices, lifting the 16-IRQ ceiling and distributing device interrupts across all vCPUs.
- Unify 1–8 vCPU VMs on WHP **Local APIC** (`xAPIC`) + I/O APIC + MSI-X, removing the 1-vCPU `noapic nolapic` special case and letting all vCPUs handle shared I/O and MMIO directly without forwarding exits through CPU 0.
- Upgrade `virtio-blk` to modern Virtio 1.0 (`1af4:1042`) with **multi-queue** support (one queue and MSI-X vector per vCPU on the system disk, offloaded to a `bluevm-blk` worker thread) and upgrade `virtio-net` to modern Virtio 1.0 (`1af4:1041`) with split RX/TX MSI-X vectors.
- Add **`virtio-rng`** (`1af4:1044`) in PCI slot 9 backed by Windows `BCryptGenRandom`, providing host entropy via `/dev/hwrng` and verifying PCI interrupt routing beyond 8 devices.

## 0.10.0 -- 2026-12-20

- Add host–guest **Shared clipboard** over a modern `virtio-console` (`virtio-serial`) PCI device (`1af4:1043`) exposing `com.redhat.spice.0` with the standard SPICE VDAgent (`qemu-vdagent`) clipboard protocol. Ubuntu Desktop 26.04.1 LTS works out of the box via pre-installed `spice-vdagent`; Debian 13.8.0 Xfce works after `sudo apt install spice-vdagent`.
- Synchronize plain UTF-8 text (Windows CRLF ↔ Linux LF) and images (PNG and BMP ↔ Windows registered `PNG`, `CF_DIB`, and `CF_DIBV5`) up to 16 MiB, ignoring X11 `PRIMARY` / `SECONDARY` selections.
- Automatically pause clipboard sync when the console window is closed and resume when reopened, plus a live **Clipboard** / **Clipboard paused** toolbar toggle (**Right Ctrl + B**) that persists across close/reopen and guest reboots within a VM session.
- Add `--clipboard <bidirectional|host-to-guest|guest-to-host|off>` to `bluevm create` / `set` and a **Clipboard** section in **New VM** / **Settings**. New VMs default to **Bidirectional**; existing v0.1–v0.9 VMs keep clipboard **Off** until enabled.

## 0.9.0 -- 2026-12-20

- Add a modern `virtio-gpu` 2D PCI display device (`1af4:1050`) with synthesized EDID 1.4, unifying Debian 13.8.0 Xfce and Ubuntu 26.04.1 LTS on Linux DRM/KMS with no guest packages required.
- Dynamically resize the guest desktop to match console window and fullscreen changes via `VIRTIO_GPU_EVENT_DISPLAY` (clamped to `640×480`–`3840×2160`), with a runtime **Auto-resize** / **Fixed size** toolbar toggle.
- Switch to flush-driven presentation up to 60 fps once `virtio-gpu` takes over, eliminating idle CPU 0 full-framebuffer polling, and render the guest hardware cursor (`cursorq`) as a clipped overlay without re-uploading the framebuffer.
- Add `--display gpu|framebuffer` to `bluevm create` / `set` and a **Display adapter** selector in **New VM** / **Settings**. New VMs default to **Virtio GPU**; existing v0.1–v0.8 VMs keep **Software framebuffer** until switched.

## 0.8.0 -- 2026-12-20

- Add Ubuntu Desktop 26.04.1 LTS amd64 alongside Debian Live 13.8.0 Xfce. Boot Ubuntu through Casper and use the Linux simpledrm driver for GNOME on the software framebuffer.
- Discover supported images and publisher links in the manager or with `bluevm images [--json]`. Identify local ISOs by size and SHA-256, including renamed files.
- Default Ubuntu to 6144 MiB RAM. Warn when Ubuntu has fewer than 2 vCPUs, less than 6144 MiB RAM or a disk under 25 GiB. Explicit settings are preserved.
- Record `installer_id` in VM metadata and CLI JSON. Existing RAW and snapshot-backed VMs default to Debian. Follow installed kernel links and recover matching versioned kernel and initrd pairs when the links are absent.

## 0.7.0 -- 2026-12-20

- Share Windows host folders with Debian 13.8.0 via an aggregate modern `virtio-fs` PCI device (`1af4:105a`, tag `bluevm`) backed by OpenVMM's `fuse` and `lxutil` crates.
- Auto-mount configured shares at `/mnt/shared/<name>` using `systemd.mount-extra=bluevm:/mnt/shared:virtiofs:defaults,nofail` with no guest disk or `/etc/fstab` edits required.
- Default new shared folders to **Read-only** (host-enforced `EROFS`, even for guest `root`), with explicit opt-in **Read-write** access per folder. Up to 16 folders per VM, edited while stopped.
- Manage shares in **New VM** / **Settings** or with `bluevm share list|add|set|remove` and `create --share` / `--share-rw`. Existing v0.1–v0.6 VMs keep no shared folders until added.

## 0.6.0 -- 2026-12-20

- Play guest audio through Windows WASAPI using a virtual `virtio-snd` PCI device (`1af4:1059`) supported out of the box by Debian 13.8.0 (`virtio_snd`).
- Configure **Audio** on or off in **New VM** / **Settings** or with `create --audio` and `set --audio` while stopped. New VMs default to **On**; existing v0.1–v0.5 VMs stay **Off** until enabled.
- Mute or unmute guest audio live from the console toolbar or with **Right Ctrl + M**. Audio continues playing when the console window is closed unless muted, and mute state persists across console close and reopen.
- Automatically follow Windows default playback device changes, label sessions in Windows Volume Mixer, and fall back to silent real-time pacing when no host audio device is available. Playback-only (no microphone capture).

## 0.5.0 -- 2026-12-20

- Save, list, restore and delete disk snapshots from the manager or with `bluevm snapshot`. Shut down the installed VM before changing snapshots.
- Restore keeps the current disk as a new snapshot by default. Clear **Keep current disk as a snapshot** or supply `--discard-current` to discard it.
- Copy-on-write layers share the original RAW disk. Consolidate active changes into one layer at the eight-layer limit. Boot and guest disk access use the same chain.
- The first snapshot upgrades that VM to configuration version 2. Use v0.5 or newer for the entire library and back up all files in the stopped VM directory.

## 0.4.0 -- 2026-12-20

- Choose a 1280×720, 1600×900 or 1920×1080 desktop in the manager or with `create --resolution` and `set --resolution`. Existing VMs keep 1280×720.
- Move the mouse between Windows and Debian with a virtio-input tablet. Click to focus the keyboard and press Right Ctrl to release it. Captured PS/2 input remains available.
- Toggle fullscreen with Right Ctrl + F. The console targets 30 fps when open and samples once per second when closed.
- Search the redesigned VM library, open a running guest from its preview, and edit grouped settings with inline validation.

## 0.3.0 -- 2026-12-19

- Run Debian with 1–8 vCPUs. New VMs default to two. Existing VMs keep one until edited.
- Choose **Virtual CPUs** in the desktop manager or use `create --cpus`. Change CPU count and RAM together on a stopped VM with `bluevm set Debian --cpus 4 --memory 8192`.
- The CLI and desktop show the configured count and warn when it exceeds the host's available logical processors.
- WHP runs the processors concurrently using local APICs. The boot CPU handles shared devices, and the runner joins all processors before restarting or releasing the disk.

## 0.2.0 -- 2026-12-18

- New VMs use virtio-net and user-mode IPv4 NAT with DHCP and DNS. Existing v0.1 VMs stay offline until enabled.
- Configure networking and saved localhost TCP forwards from the desktop or with `bluevm network`. Change settings while stopped.
- The runner reserves forwarded ports across guest reboots and reports conflicting rules before starting a VM.
- The system disk, installer and network adapter share the legacy virtio PCI transport and checked split queues.

## 0.1.0 -- 2026-12-18

First version:

- BlueVM directly boots Linux with one CPU, a fixed 1280×720 software framebuffer, PS/2 input and virtio-pci block devices. The console scales the display to fit its window.
- Using Windows Hypervisor Platform (WHP) as backend, with OpenVMM's WHP bindings.
- Basic GUI using Iced.
