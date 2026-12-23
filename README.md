# BlueVM

BlueVM is an experimental virtual machine manager for Windows. Its Rust engine runs 1–8 x86-64 virtual CPUs on [Windows Hypervisor Platform](https://learn.microsoft.com/en-us/virtualization/api/hypervisor-platform/hypervisor-platform) (WHP). The iced desktop manager and the `bluevm` CLI use the same local VM library.

## Install Debian Xfce or Ubuntu Desktop

1. Enable CPU virtualization in firmware. Run `optionalfeatures.exe`, select **Windows Hypervisor Platform**, then restart Windows if prompted.
2. Extract the Windows x64 ZIP. Keep `bluevm-gui.exe`, `bluevm.exe` and `bluevm-runner.exe` together. From PowerShell in that folder, run `.\bluevm.exe doctor`. This executes a tiny guest and checks its serial output.
3. Choose one of the two supported amd64 installers below. **Download ISO** in the manager opens the publisher's URL in your browser. You can also run `bluevm images --json` to see exact filenames, sizes, SHA-256 hashes, URLs and default memory settings. BlueVM checks the size and SHA-256 of your local file when you create a VM, change the installer path or boot live media. Renamed files work.

| Installer | Default RAM | Official checksums |
| --- | --- | --- |
| [Debian Live 13.8.0 Xfce](https://cdimage.debian.org/debian-cd/13.8.0-live/amd64/iso-hybrid/debian-live-13.8.0-amd64-xfce.iso) | 4096 MiB | [Debian SHA256SUMS](https://cdimage.debian.org/debian-cd/13.8.0-live/amd64/iso-hybrid/SHA256SUMS) |
| [Ubuntu Desktop 26.04.1 LTS](https://releases.ubuntu.com/26.04.1/ubuntu-26.04.1-desktop-amd64.iso) | 6144 MiB | [Ubuntu SHA256SUMS](https://releases.ubuntu.com/26.04.1/SHA256SUMS) |

4. Open **bluevm-gui.exe**, choose **New VM**, name the VM and browse to the ISO or drop it onto the window. Both guests default to 2 vCPUs, a 32 GiB sparse RAW disk on NTFS, a 1280×720 desktop, audio playback, bidirectional shared clipboard and IPv4 NAT. A manual memory choice takes precedence. For Ubuntu, BlueVM warns if you choose fewer than 2 vCPUs, less than 6144 MiB RAM or a disk under 25 GiB. You can still save the configuration. Leave enough free host space for the disk to grow.
5. Choose **Create VM**, then **Start VM**. Click the console to focus the guest keyboard. Press **Right Ctrl** to release input.
6. On Debian's live Xfce desktop, open **Install Debian** and choose **Erase disk**. For Ubuntu, select **Install Ubuntu**, **Interactive installation**, then **Erase disk and install Ubuntu**. In both cases, confirm that the target is the new virtual system disk `/dev/vda`. The read-only installer is `/dev/vdb`. Use unencrypted ext4, keep `/boot` on the root partition and leave LVM disabled.
7. Complete installation and restart. BlueVM reads the installed kernel and matching initrd directly from the system disk, including after updates and snapshot restores. The ISO is no longer needed. Live-session changes are temporary.

Upgrade all three executables together. VMs from v0.1–v0.7 keep their Debian profile, resource settings, storage format and snapshots. Both configuration versions 1 and 2 support the new `installer_id` field. The field identifies the original installer even after guest updates. Older BlueVM versions can lose this field when saving Ubuntu settings.

## CLI

Use a name or UUID. Run `bluevm --help` for options. Add `--json` for machine-readable results. Errors go to stderr with a nonzero exit code.

```powershell
.\bluevm.exe doctor
.\bluevm.exe images --json
.\bluevm.exe create Ubuntu --iso .\ubuntu-26.04.1-desktop-amd64.iso
.\bluevm.exe create Debian --iso .\debian-live-13.8.0-amd64-xfce.iso --cpus 2 --memory 4096 --disk 32
.\bluevm.exe list --json
.\bluevm.exe info Debian
.\bluevm.exe start Debian
.\bluevm.exe console Debian
.\bluevm.exe restart Debian
.\bluevm.exe stop Debian
```

Closing either window or exiting the CLI leaves the VM running in the current Windows session. **Open console** or `console` reconnects. Shutdown and restart simulate the ACPI power button. Confirm shutdown inside the guest if prompted. For a restart, the runner starts a fresh boot after shutdown. Closing Windows ends the runner, so shut down the guest before signing out.

Use `stop Debian --force` only when necessary. It cuts power and can lose guest data. `delete Debian` permanently removes a stopped VM and its disk after name confirmation. `--yes` skips the prompt.

## Clone a VM

Boot the installed system once so BlueVM recognizes it, then shut down the guest. Choose **Clone VM** in the manager to copy its current disk, or open **Snapshots** and choose **Clone** beside a saved state. Pick a unique name, adjust the settings and choose **Clone VM**. The new VM starts out stopped.

```powershell
.\bluevm.exe clone Debian Debian-Dev
.\bluevm.exe clone Debian Debian-Test --snapshot clean-install
.\bluevm.exe clone Ubuntu Ubuntu-Lab --cpus 4 --memory 8192 --network off
.\bluevm.exe clone Debian Debian-Copy --clipboard off --json
```

Use a name or UUID for the source and snapshot. The clone inherits the source's **current settings**, even when copying an older snapshot. Override them with `--cpus`, `--memory`, `--display`, `--resolution`, `--audio`, `--clipboard` and `--network` using the same values as `create`. The installer profile and disk capacity stay the same. You can clone and boot without the ISO.

The clone gets its own VM ID, virtual MAC address and independent sparse RAW disk with no snapshot history. You can delete either VM without affecting the other. BlueVM clears shared folders and TCP forwards. Add them separately after cloning.

**Linux identities are copied.** Both disks contain the same hostname, machine ID, accounts, credentials and SSH host keys. If the clone needs a separate identity, start with networking and clipboard off and change the guest settings before connecting it.

Allow up to the virtual disk capacity in free space. Progress includes empty regions skipped on sparse disks. The source stays busy while the initiating client copies the disk. Use **Cancel** or press **Ctrl+C** in the CLI. Closing the manager asks before canceling. With `--json`, stdout contains the same result as `info --json` on success. Warnings and errors go to stderr.

BlueVM publishes the new VM only after the copy finishes. If the client is forcibly terminated, a partial `.cloning-<uuid>` directory may remain in the library. It stays hidden from the manager and CLI. After confirming no copies are running, inspect the directory and remove only the abandoned staging directory to reclaim space. If a disk needs log recovery, boot the source and shut it down cleanly before trying again.

## Virtual disk writes

Fresh VMs and independent clones use a sparse RAW system disk. Starting in v0.13, BlueVM gathers guest writes directly into reusable buffers. When the guest submits several writes together, the disk worker combines adjacent ranges and wakes the VM once per batch. Each batch holds up to 32 requests or 1 MiB. Larger requests run individually.

Writes still use Windows file caching. Guest flushes wait for earlier writes across all queues. On an exclusively opened RAW disk, a successful host flush also covers later flush requests until the next write attempt. A failed flush must be retried. BlueVM always flushes the system disk at shutdown. No configuration or disk conversion is required. VMs with snapshot layers keep their existing VHDX write path.

To inspect disk activity, set `$env:RUST_LOG='bluevm=info,bluevm_vmm::block=debug'` before launching BlueVM. After shutdown, check `runner.log` for request counts, host writes, merges, worker wakeups, queue stalls and total flush time. The system disk has `ro=false`.

## Disk snapshots

Use a snapshot to undo changes to an installed system. Boot the installed disk once so BlueVM can recognize it, then shut down the guest cleanly. Open **Snapshots** in the manager, enter a name and choose **Create snapshot**. You can list snapshots while running. Creating, restoring, deleting and consolidating require a stopped VM.

**Before the first snapshot**, upgrade all three executables together. The first snapshot changes this VM to configuration version 2. Older versions of BlueVM can fail to list the entire library if it contains a version 2 VM. VMs without snapshots keep the original RAW format until their first snapshot.

```powershell
.\bluevm.exe snapshot create Debian clean-install
.\bluevm.exe snapshot list Debian --json
.\bluevm.exe snapshot restore Debian clean-install
.\bluevm.exe snapshot delete Debian clean-install
```

Select **Restore** to roll back the system disk. **Keep current disk as a snapshot** starts checked. BlueVM saves the previous state as **Before restore** with a UTC timestamp. You can restore that snapshot to undo the rollback. The VM stays stopped. Its processor, RAM, display, network and forward settings stay unchanged. Snapshots do not save RAM or running applications.

Use names or UUIDs. Snapshot names must be unique per VM, ignoring case. Both restore and deletion prompt for confirmation. Supply `--yes` to skip the prompt, which is required with `--json`. Restore still keeps the current state with `--yes`. Clearing the checkbox or passing `--discard-current` **permanently discards changes unique to the current disk**. The CLI returns the automatic snapshot's ID in `kept.id` when using JSON.

### Storage and recovery

BlueVM freezes `disk.raw` as the base and stores changes in copy-on-write layers. Each snapshot starts a new layer. Restoring starts a fresh branch above the chosen snapshot. Deleting a snapshot frees only layers no longer needed by the VM or any other snapshot. Deleting the VM removes all its snapshots. Deleting the last snapshot keeps the VM in version 2.

At eight active layers, choose **Consolidate** or run `bluevm snapshot compact Debian` before saving another snapshot. This combines the active changes into one layer and keeps all snapshots. Allow up to the virtual disk capacity plus metadata in free space for the new layer. Keep the VM stopped until it finishes.

**Back up the entire stopped VM directory** reported by `info`. Keep `vm.json`, `disk.raw` and every `layer-*.vhdx` file together. The layers depend on their parents and BlueVM metadata. Never mount, rename or edit them separately. A local snapshot cannot protect against loss of the host drive.

If an operation is interrupted, reopen the library and check `snapshot list`. BlueVM uses the last published configuration. If a layer is missing or invalid, preserve the directory and recover a matching complete backup. BlueVM refuses to boot an incomplete active chain. An interrupted operation can leave an extra file. BlueVM refuses VM deletion if it finds unexpected files.

## Processors and memory

**VMs created with v0.1 or v0.2 keep one vCPU** until you change it. Shut down the guest, open **Settings**, and choose **Virtual CPUs** and **Memory (MiB)**. The CLI accepts either setting or both together. Omitted values stay unchanged.

```powershell
.\bluevm.exe set Debian --cpus 4
.\bluevm.exe set Debian --cpus 8 --memory 8192
.\bluevm.exe info Debian --json
```

Choose 1–8 vCPUs and 2048–16384 MiB of RAM. BlueVM warns if you select more vCPUs than the logical processors available to BlueVM on the host. You can still save the setting. If WHP rejects a configuration, BlueVM keeps your saved count and reports the error. All 1–8 vCPU configurations run on WHP Local APIC (`xAPIC`) with an emulated 24-pin I/O APIC and MSI-X interrupt delivery.

In either guest, run `nproc` to check the available CPU count and `lscpu -e` to see each core. Multi-CPU guests use one virtual socket with one thread per core. CPU changes take effect at the next start.

## Display and input

New VMs use the modern **`virtio-gpu` 2D** display adapter (`1af4:1050`) by default, unifying Debian and Ubuntu on Linux DRM/KMS with dynamic resizing, flush-driven updates up to 60 fps, and a hardware cursor overlay. **VMs created with v0.1–v0.8 keep the Software framebuffer** until you switch them. Choose **Display → Display adapter** and **Initial resolution** (or **Guest resolution** in framebuffer mode) in **New VM** or **Settings**. Changes require a stopped VM and take effect at the next start.

BlueVM supports 1280×720, 1600×900 and 1920×1080 as initial or fixed resolutions, defaulting to 1280×720. In **Virtio GPU** mode, the guest starts at the selected resolution. When you open or reconnect the console, each guest pixel occupies one physical screen pixel, even with Windows display scaling above 100%. The toolbar takes up additional space. If the console would be too large for the host display, BlueVM scales down the view while keeping the guest resolution.

With **Auto-resize** enabled, BlueVM requests a matching guest resolution shortly after you resize the window, move it to a monitor with different scaling or toggle fullscreen. The request uses the available physical pixels, aligned to 8×2 pixels within 640×480 to 3840×2160. If the guest desktop keeps its old resolution, as Debian Xfce can do, select the new resolution in the guest's display settings. Choose **Fixed size** in the toolbar to pause resize requests.

In **Software framebuffer** mode, guest resolution is fixed at boot and the console scales to fit its window.

```powershell
.\bluevm.exe create Desktop --iso .\debian-live-13.8.0-amd64-xfce.iso --display gpu --resolution 1600x900
.\bluevm.exe set Debian --display gpu --resolution 1920x1080 --cpus 4 --memory 4096
.\bluevm.exe set Debian --display framebuffer
.\bluevm.exe info Debian --json
```

- Select **Fullscreen** or press **Right Ctrl + F** to toggle fullscreen. Hold the pointer at the top edge briefly to reveal the toolbar.
- In **Seamless** mode the pointer moves freely between Windows and Linux. Clicks, dragging, and vertical scrolling work inside the displayed desktop. A click also focuses the guest keyboard. Press **Right Ctrl** to release the keyboard. Changing windows releases held keys and buttons.
- The mouse mode button switches between automatic and captured input. Automatic mode uses **Auto · PS/2** until the guest activates the virtio tablet. For relative mouse movement, select **Captured**, click the guest, and press **Right Ctrl** when finished. Scrolling requires seamless mode. Both reference images include the tablet driver.
- With **Virtio GPU**, Ubuntu shows its first frame when the kernel loads the GPU driver. This keeps GNOME on a single display so the dock and top bar stay visible.
- Once **Virtio GPU** is active, frames are presented only on guest flushes (up to 60 fps visible, once per second when closed) and cursor movement updates an independent overlay. During early Debian boot or in **Software framebuffer** mode, the display samples the linear framebuffer at 30 fps visible and once per second when closed. Click the running VM's preview in the manager to reconnect.

## Audio

New VMs enable **Audio** playback by default using a virtual `virtio-snd` device (`1af4:1059`). **VMs created with v0.1–v0.5 keep audio off** until you enable it. Shut down the guest, open **Settings → Audio**, and choose **On** or **Off**. The CLI also accepts `--audio on|off` on `create` and `set`.

```powershell
.\bluevm.exe create Debian --iso .\debian-live-13.8.0-amd64-xfce.iso --audio on
.\bluevm.exe set Debian --audio off
.\bluevm.exe set Debian --audio on
.\bluevm.exe info Debian --json
```

- Guest audio plays through the Windows default output device over shared-mode WASAPI and appears in the Windows Volume Mixer as **BlueVM — `<VM name>`**. Changing the default Windows output device switches playback automatically.
- Use **Mute** / **Unmute** in the console toolbar or press **Right Ctrl + M** to mute guest audio at runtime. Closing the console leaves audio playing unless muted, and mute state persists across console close and reopen within a VM session.
- If no Windows playback device is available (for example on a headless host), BlueVM falls back to silent real-time pacing so the guest still boots and runs cleanly, then re-attaches when an output device returns.
- Audio is playback-only (mono or stereo PCM). Microphone and audio capture are unavailable.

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
- **Debian 13.8.0 Xfce** requires installing the standard package once inside the guest: `sudo apt update && sudo apt install spice-vdagent`. `systemd`/`udev` starts `spice-vdagentd` automatically when `/dev/virtio-ports/com.redhat.spice.0` is present.
- Text line endings normalize automatically between Windows (`CRLF`) and Linux (`LF`). Images convert between Linux `PNG`/`BMP` and Windows registered `PNG`, `CF_DIB`, and `CF_DIBV5`, with a 16 MiB payload limit. Only the standard `CLIPBOARD` selection is synced; X11 `PRIMARY` / `SECONDARY` mouse-highlight selections are ignored.
- Clipboard sync automatically pauses whenever the console window is closed and resumes when reopened. Use **Clipboard** / **Clipboard paused** in the console toolbar or press **Right Ctrl + B** to pause or resume sync live; the pause state persists across console close/reopen and guest reboots within a VM session.
- Choosing **Off** omits the `virtio-serial` PCI device completely.

## Shared folders

Share Windows directories with either guest using an aggregate `virtio-fs` PCI device (`1af4:105a`, mount tag `bluevm`). **VMs created with v0.1–v0.6 start with no shared folders** until you add them. Changes require a stopped VM and take effect at the next start.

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

- When a VM has at least one shared folder, BlueVM passes `systemd.mount-extra=bluevm:/mnt/shared:virtiofs:defaults,nofail` to the guest so the share root mounts automatically at `/mnt/shared` without editing `/etc/fstab`. Each folder appears at `/mnt/shared/<name>`.
- If you need to mount manually inside the guest, run `sudo mkdir -p /mnt/shared && sudo mount -t virtiofs bluevm /mnt/shared`.
- Read-only folders strip write permission bits and reject writes with `EROFS` on the host, including writes attempted as `root`.
- Host symlinks and NTFS junctions are exposed as symbolic links and are never traversed outside the anchored share directory on Windows. Sharing a VM's own storage directory is disallowed, and a writable share cannot be an ancestor of the VM's storage directory.
- Removing a share only removes the VM mapping; host files are never deleted. If a configured Windows folder is moved or deleted while the VM is stopped, `list` and the manager still open cleanly, while starting the VM reports which folder is missing.

## Networking

New VMs use **NAT** from the first live boot. **VMs created with v0.1 stay offline** until you enable NAT. Shut down the VM before changing **Settings → Network**. **Off** removes the adapter and disables all saved forwards. You can also select `--network nat` or `--network off` during CLI creation.

Each VM has its own virtual Ethernet network. DHCP assigns `10.0.2.2/24` with gateway `10.0.2.1`. [OpenVMM Consomme](https://openvmm.dev/guide/reference/backends/consomme.html) uses Windows sockets for outbound IPv4 traffic and provides DNS. No additional network driver or virtual switch is required. Guests can reach LAN services accessible through the host. Choose **Off** for workloads that should have no network access.

### Connect from Windows over SSH

1. In **New VM** or **Settings**, choose **NAT** and **Add TCP forward**. Enter host port `2222` and guest port `22`. Save and start the VM.
2. In the installed guest, run `sudo apt update`, then `sudo apt install openssh-server`. Check the service with `systemctl status ssh`.
3. From Windows, run `ssh -p 2222 username@127.0.0.1` with your guest login name.

The CLI also accepts repeated `--forward HOST:GUEST` options on `create` and `network`. Supplying rules replaces the entire list. Changing the mode alone preserves the list.

```powershell
.\bluevm.exe network Debian nat --forward 2222:22 --forward 8080:80
.\bluevm.exe info Debian --json
.\bluevm.exe network Debian off
.\bluevm.exe network Debian nat
.\bluevm.exe network Debian nat --clear-forwards
```

Forwards listen only on Windows IPv4 loopback (`127.0.0.1`). Other local processes can connect, so use authentication on guest services. Ports must be 1–65535, with unique host ports and unique guest ports per VM. Choose different host ports for concurrently running VMs. A busy port stops startup and the error identifies the rule to change. The runner keeps its ports across guest restarts and releases them on exit.

## Limits and troubleshooting

- BlueVM directly boots Linux with a `virtio-gpu` 2D display (or optional fixed software framebuffer), PS/2 keyboard and fallback mouse, virtio-input tablet and virtio-pci block devices.
- Use one ext4 root with `/boot` inside it. Separate boot volumes, disk encryption, LVM, other guest systems, firmware boot, 3D GPU acceleration, microphone/audio capture, per-endpoint host audio selection, live shared-folder hotplug, rich-text/HTML or file drag-and-drop clipboard transfers, USB, live snapshots and saved memory are outside v0.13.
- All 1–8 vCPU guests require WHP Local APIC (`xAPIC`) emulation. BlueVM provides a 24-pin Intel `82093AA` I/O APIC (`0xfec0_0000`), ACPI `DSDT` `_PRT` INTx routing (GSIs 16–23), and per-device MSI-X vectors across all vCPUs. All Virtio devices use the modern Virtio 1.0 PCI transport, including multi-queue `virtio-blk` (`1af4:1042`, one queue and vector per vCPU on `/dev/vda`), `virtio-net` (`1af4:1041`, split RX/TX vectors), and `virtio-rng` (`1af4:1044`, host entropy via Windows `BCryptGenRandom`). CPU hotplug and affinity controls are unavailable.
- Networking supports IPv4 NAT and local TCP forwards. IPv6 forwarding, UDP port forwards, bridging and shared VM networks are unavailable. For connection problems check `ip -4 addr`, `ip route` and `getent ahostsv4 deb.debian.org` inside the guest, then check Windows connectivity. A VM can boot without internet access.
- Use trusted images and disposable workloads. This early device implementation has not been audited for hostile guests. Back up important disks while the VM is stopped.
- A first boot can take several minutes on slower hosts. If the display stays blank, check `serial.log` and `last-error.txt` in the directory reported by `info`. Set `RUST_LOG=info` before starting for more detail in `runner.log`.
- The default library is `%LOCALAPPDATA%\BlueVM\VMs\<uuid>`. Set `BLUEVM_HOME` in both clients to use a different parent of `VMs`. Settings and deletion require a stopped VM. Windows releases the runner's file locks on process exit.
- If verification fails, check the exact ISO edition, version and checksum. Before installation you can replace a moved ISO through **Settings** with a copy of the same verified image. Older Debian media may move to the [Debian CD archive](https://cdimage.debian.org/mirror/cdimage/archive/). If an installed disk becomes unreadable, preserve the disk before trying to recover it.

## Development

Use stable Rust 1.97 or later with the x64 MSVC toolchain, Visual Studio C++ Build Tools and the Windows SDK. The first build fetches the pinned [OpenVMM WHP bindings](https://github.com/microsoft/openvmm/tree/79aaf2c142d1b933bbdb91af0512593919ce897e/vm/whp) and Cargo dependencies.

```powershell
cargo build --workspace --locked
.\target\debug\bluevm-gui.exe
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
$env:ICED_TEST_BACKEND = 'tiny-skia'
cargo test --workspace --locked
.\scripts\package.ps1
```

The GUI and CLI start the `bluevm-runner.exe` beside them. After changing VM code, run `cargo build --workspace --locked` and start the VM again. Running `cargo run -p bluevm-gui` alone can leave an older runner in place. The debug profile optimizes the virtual machine monitor while keeping debug assertions enabled.

The package script builds a static MSVC runtime and produces `target\BlueVM-0.13.0-windows-x64.zip` with binaries, source, lockfile, changelog, license and notices. It excludes guest media and VM files.

### Measuring RAW write performance

Use a disposable Debian Xfce installation with 2 vCPUs, 4096 MiB RAM and a 32 GiB disk. Install `fio` and `python3`, and ensure `build-essential`, `cmake` and `ninja-build` are absent. Cache the packages with `sudo apt-get -y --download-only --no-install-recommends install build-essential cmake ninja-build`. Copy [the benchmark script](scripts/bench-raw.sh) into the guest, then shut it down.

For each measurement, clone that stopped guest and run `sudo bash bench-raw.sh` inside the fresh clone. The script times the offline package installation through the final `sync`, then runs four direct-I/O jobs against a temporary 256 MiB file in `/var/tmp`. Use the same host drive, alternate release builds within five pairs, and compare medians. Each measurement installs packages on its clone.

On one Windows host, the initial v0.13 disk changes completed the cached install faster in all five pairs. The table shows medians from release builds before the subsequent guest memory and graphics optimizations. The automated test ran in the installed Debian 13.8 Xfce filesystem before desktop startup. It installed 12 packages from 29.3 MB of cached archives, including G++ 14. One v0.12 `fio` job stalled after the installation completed. We retained the original install timing and repeated the disk measurements on a fresh clone.

| Workload | v0.12 | v0.13 |
| --- | ---: | ---: |
| Offline toolchain installation through sync | 12.021 s | 9.216 s |
| 4 KiB random write, queue depth 16 | 48,309 IOPS | 58,289 IOPS |
| 128 KiB sequential write, queue depth 16 | 1,102 MiB/s | 938 MiB/s |
| 4 KiB random write, queue depth 1, mean latency | 75.03 µs | 74.81 µs |
| Mean fsync latency after each 4 KiB write | 7.81 ms | 7.92 ms |

Sequential throughput after installation fell 15% at the median, ranging from 752–1,126 MiB/s on v0.12 and 885–1,589 MiB/s on v0.13. Running only the sequential job on the same RAW disk in three separate pairs gave medians of 689 and 1,116 MiB/s respectively. The sequential result depends on the test conditions.

### Measuring Ubuntu live media performance

Compare debug runners on the same host drive. Start each run with a fresh disposable RAW disk, 4 vCPUs, 8 GiB of RAM, 1280×720 Virtio GPU and networking off. Boot Ubuntu Desktop 26.04.1 and let GNOME and the installer start. In the live session, mount an empty ext4 filesystem on the test disk at `/mnt`. Use a root Bash shell to time a file copy from the live image and a separate sequential write.

```bash
set -eu
test "$(findmnt -n -o FSTYPE --mountpoint /mnt)" = ext4
work=$(mktemp -d /mnt/bluevm-bench.XXXXXXXX)
sync
time { cp -ax /usr/bin /usr/share/doc "$work/"; sync; }
time dd if=/dev/zero of="$work/data" bs=1M count=512 conv=fdatasync
```

Record both elapsed times separately. The copy includes decompression, file metadata, writes and the final sync. The sequential test measures a large write through the final data flush. Full installation also includes package configuration and may include downloads. Discard the test VM after the measurement.

### Hardware checks

On a WHP host with enough free RAM for a 6 GiB guest, run the hardware tests separately. The live tests boot both installers at all eight CPU counts with **Virtio GPU** + NAT + audio On + bidirectional clipboard + a temporary shared folder and **Software framebuffer** + Off + audio Off + clipboard Off + no shares, rotating through all three resolutions. Each boot runs in a child process with a three-minute Debian or five-minute Ubuntu timeout. Tests check Linux CPU discovery, I/O APIC discovery (`IOAPIC[0]`), modern `virtio-blk` (`1af4:1042`), `virtio-net` (`1af4:1041`), `virtio-rng` (`1af4:1044`), display PCI ID (`1af4:1050` when using Virtio GPU), audio PCI ID, virtio-fs PCI ID, virtio-console PCI ID (`1af4:1043` when clipboard is enabled), both block devices, the tablet PCI ID, the expected display driver, framebuffer dimensions, visible output and systemd startup.

```powershell
$env:BLUEVM_TEST_ISO = (Resolve-Path .\debian-live-13.8.0-amd64-xfce.iso).Path
$env:BLUEVM_TEST_UBUNTU_ISO = (Resolve-Path .\ubuntu-26.04.1-desktop-amd64.iso).Path
cargo test --locked -p bluevm-vmm --lib -- --include-ignored --test-threads=1
```

The boot checks stop at systemd. For release validation, complete each graphical installation and log into the installed desktop. Verify Xfce on Debian and GNOME Wayland on Ubuntu at all three resolutions. Check that the tablet appears in `/proc/bus/input/devices` and verify edge alignment, scrolling, dragging, and clicks near the letterbox bars. Switch between seamless and captured input. Test keyboard focus, Right Ctrl, fullscreen, and moving the console between monitors with different scaling. Close and reopen it from the other client and check the manager preview. Measure frame delivery during continuous movement at 1080p, then check the reduced sampling rate with the console closed.

Use a separate disposable VM for each image. After installation, shut down and make the ISO unavailable. Boot the same disk at 1, 2, 4 and 8 vCPUs. Verify `nproc` and the contents of a persistent file after each boot.

Test an installed v0.4 Debian VM and a fresh Ubuntu VM. For each, create a snapshot, change a persistent file, update the kernel and rebuild its initrd. Boot the modified disk, then restore the original snapshot. Verify the original file and boot image. Restore the automatic snapshot and consolidate. Verify the modified system again. Check both clients and confirm that deleting a shared ancestor leaves the remaining branches usable.

For each installed test guest, clone the current disk and an older snapshot without the ISO. Verify their different file contents and settings. Boot the source and clone together, check their MAC addresses and NAT connectivity, and make distinct persistent changes. Shut down and delete the disposable source and all its snapshots, then reboot the clones. Check cancellation in both clients and confirm the source still boots.

Run CPU-bound workers on all eight cores for 30 minutes while verifying disk writes and transferring checksummed data over SSH. Confirm that the workers execute concurrently and check for stalls, kernel errors or mismatched data. Run ten consecutive restarts, then verify graceful shutdown. Test force-off separately on a disposable VM.

With NAT enabled, check DNS, load an HTTPS page, and follow the SSH example above. Restart and reconnect. Run a second VM with a different host port, then check that reusing a busy port fails cleanly. Verify that a v0.1 VM starts offline and that switching a VM to **Off** removes the adapter.

With audio enabled on each guest, confirm `lspci -nn | grep 1059`, `lsmod | grep virtio_snd`, `aplay -l` and `wpctl status` select the VirtIO Sound sink automatically. Run `speaker-test -t sine -f 440 -c 2 -l 1` and play video to verify clean stereo playback and A/V sync. Toggle **Mute** / **Unmute** in the toolbar and with **Right Ctrl + M**, close and reopen the console while audio is playing, switch the Windows default playback device mid-stream, and confirm **BlueVM — `<VM name>`** appears in the Windows Volume Mixer. Verify a v0.5 VM starts with audio **Off** and enables cleanly via **Settings** or `bluevm set <vm> --audio on`.

With shared folders attached on each guest (one read-only and one read-write), confirm `lspci -nn | grep 105a` and `findmnt /mnt/shared` show `bluevm` mounted automatically. Verify the read-only folder refuses writes even as `root`, and that files created, edited, renamed, `mmap`-ed and deleted in the read-write folder appear immediately on Windows. Restart the VM and confirm `/mnt/shared` remounts cleanly. Move a configured Windows folder while stopped and confirm `bluevm list` still succeeds while `bluevm start` reports the missing folder.

With **Virtio GPU** enabled on each guest (Debian Xfce and Ubuntu GNOME Wayland), confirm `lspci -nn | grep 1050` and `lsmod | grep virtio_gpu`. Verify the guest desktop boots cleanly at the initial resolution, then resize the console window, maximize, and toggle fullscreen (**Right Ctrl + F**); confirm the guest desktop resizes dynamically without black bars and the toolbar updates to the live resolution. Toggle **Auto-resize** / **Fixed size** and verify resizing stops while fixed and resumes when re-enabled. Move the pointer across window edges and check the hardware cursor shape and hotspot alignment. Confirm idle CPU drops once the desktop is still and frame delivery feels smooth up to 60 fps during animation. Verify a v0.8 VM keeps **Software framebuffer** until switched via **Settings** or `bluevm set <vm> --display gpu`.

With **Shared clipboard** enabled on Ubuntu 26.04.1 LTS (out of the box) and Debian 13.8.0 Xfce (after `sudo apt install spice-vdagent`), confirm `lspci -nn | grep 1043`, `/dev/virtio-ports/com.redhat.spice.0`, and `systemctl status spice-vdagentd`. Test bidirectional multiline Unicode text (`CRLF` ↔ `LF`) and images (Windows Snipping Tool ↔ guest apps, guest screenshot ↔ Windows Paint), and confirm selecting text in a Linux terminal (`PRIMARY`) does not overwrite the Windows clipboard. Toggle **Clipboard** / **Clipboard paused** (**Right Ctrl + B**), close and reopen the console, and test `host-to-guest`, `guest-to-host`, and `off` (confirming `1af4:1043` is absent when `off`). Verify a v0.9 VM keeps clipboard **Off** until switched, two running VMs do not ping-pong clipboard updates, and clipboard reconnects cleanly after a guest restart.

To review the manager at the default and minimum window sizes in both themes, run `cargo test --locked -p bluevm-gui render_views -- --ignored` with the tiny-skia backend. The first run writes snapshots under `target/ui`. Later runs compare against those local files.

## Code organization

- `bluevm-core` manages versioned VM metadata, RAW and layered disks, snapshots, file locks, process startup and local named pipes. The [OpenVMM VHDX library](https://github.com/microsoft/openvmm/tree/79aaf2c142d1b933bbdb91af0512593919ce897e/vm/devices/storage/vhdx) manages the differencing layers.
- `bluevm-vmm` owns guest memory, the WHP execution loop, the [Linux x86 boot protocol](https://docs.kernel.org/arch/x86/boot.html) and virtual devices.
- `bluevm-runner` owns a single running VM and its independently reopenable iced console.
- `bluevm-gui` and `bluevm-cli` provide the desktop and command-line controls.

## License

BlueVM is licensed under [GPLv3](LICENSE).
