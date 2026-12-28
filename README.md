# BlueVM

BlueVM is an experimental Windows 11 x64 virtual machine manager. Its Rust engine runs a single x86-64 virtual CPU on [Windows Hypervisor Platform](https://learn.microsoft.com/en-us/virtualization/api/hypervisor-platform/hypervisor-platform) (WHP). The iced desktop manager and the `bluevm` CLI use the same local VM library.

## Install Debian Xfce

1. Enable CPU virtualization in firmware. Run `optionalfeatures.exe`, select **Windows Hypervisor Platform**, then restart Windows if prompted.
2. Extract the Windows x64 ZIP. Keep `bluevm-gui.exe`, `bluevm.exe` and `bluevm-runner.exe` together. From PowerShell in that folder, run `.\bluevm.exe doctor`. This executes a tiny guest and checks its serial output.
3. Download [Debian Live 13.8.0 Xfce amd64](https://cdimage.debian.org/debian-cd/13.8.0-live/amd64/iso-hybrid/debian-live-13.8.0-amd64-xfce.iso) from Debian. Older images may move to the [Debian CD archive](https://cdimage.debian.org/mirror/cdimage/archive/). BlueVM checks the file size and SHA-256 before use. This is the only supported installer.
4. Open **bluevm-gui.exe**, choose **New VM**, name the VM, and browse to the ISO. The defaults are 4 GiB RAM and a 32 GiB sparse RAW disk on NTFS. Leave enough free host space for the disk to grow. Choose **Create VM**, then **Start VM**.
5. Wait for the live Xfce desktop. Click inside the console to capture input. Press **Right Ctrl** to release it. Double-click **Install Debian**. In the partitioning step, check that the target is the new virtual disk `/dev/vda`. Choose **Erase disk** on that disk. Keep the default unencrypted ext4 layout. The read-only `/dev/vdb` is the installer.
6. Complete the installer offline and restart or shut down. On the next start, BlueVM reads the installed kernel and initrd from the root partition. The ISO is no longer needed. A file created in the installed system persists across shutdowns. Files in the live session are temporary.

Expected [SHA-256](https://cdimage.debian.org/debian-cd/13.8.0-live/amd64/iso-hybrid/SHA256SUMS) for `debian-live-13.8.0-amd64-xfce.iso`

```text
99e40aa5a1602454f28042a1199852e90c283182f29ba3736cb4f3f0fe174dae
```

## CLI

Use a name or UUID. Run `bluevm --help` for options. Add `--json` for machine-readable results. Errors go to stderr with a nonzero exit code.

```powershell
.\bluevm.exe doctor
.\bluevm.exe create Debian --iso .\debian-live-13.8.0-amd64-xfce.iso --memory 4096 --disk 32
.\bluevm.exe list --json
.\bluevm.exe info Debian
.\bluevm.exe start Debian
.\bluevm.exe console Debian
.\bluevm.exe restart Debian
.\bluevm.exe stop Debian
```

Closing either window or exiting the CLI leaves the VM running in the current Windows session. **Open console** or `console` reconnects. Shutdown and restart simulate the ACPI power button. Confirm shutdown inside Xfce if prompted. For a restart, the runner starts a fresh boot after shutdown. Closing Windows ends the runner, so shut down the guest before signing out.

Use `stop Debian --force` only when necessary. It cuts power and can lose guest data. `delete Debian` permanently removes a stopped VM and its disk after name confirmation. `--yes` skips the prompt.

## Limits and troubleshooting

- BlueVM directly boots Linux with one CPU, a fixed 1280×720 software framebuffer, PS/2 input and virtio-pci block devices. The console scales the display to fit its window.
- Use one ext4 root with `/boot` inside it. Separate boot volumes, disk encryption, LVM, other guest systems, firmware boot, networking, GPU acceleration, audio, USB, snapshots and saved memory are outside v0.1.
- Use trusted images and disposable workloads. This early device implementation has not been audited for hostile guests. Back up important disks while the VM is stopped.
- A first boot can take several minutes on slower hosts. If the display stays blank, check `serial.log` and `last-error.txt` in the directory reported by `info`. Set `RUST_LOG=info` before starting for more detail in `runner.log`.
- The default library is `%LOCALAPPDATA%\BlueVM\VMs\<uuid>`. Set `BLUEVM_HOME` in both clients to use a different parent of `VMs`. Settings and deletion require a stopped VM. Windows releases the runner's file locks on process exit.
- If verification fails, check the exact ISO edition, version and checksum. Replace a moved ISO through **Settings**. If an installed disk becomes unreadable, preserve the disk before trying to recover it.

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

The package script builds a static MSVC runtime and produces `target\BlueVM-0.1.0-windows-x64.zip` with binaries, source, lockfile, license and notices. It excludes guest media and VM files.

On a WHP host with at least 4 GiB free RAM, run the hardware tests separately. The live test uses a temporary sparse disk, verifies that both devices appear, checks framebuffer output, and waits for systemd.

```powershell
$env:BLUEVM_TEST_ISO = (Resolve-Path .\debian-live-13.8.0-amd64-xfce.iso).Path
cargo test --locked -p bluevm-vmm --lib -- --include-ignored
```

For release validation, install the reference ISO, close and reopen the console from the other client, and test keyboard and mouse capture. After installation, shut down and make the ISO unavailable. Start from disk, create a file in the guest, shut down again, and verify its contents on the next boot.

## Code organization

- `bluevm-core` manages versioned VM metadata, disk provisioning, file locks, process startup and local named pipes.
- `bluevm-vmm` owns guest memory, the WHP execution loop, the [Linux x86 boot protocol](https://docs.kernel.org/arch/x86/boot.html) and virtual devices.
- `bluevm-runner` owns a single running VM and its independently reopenable iced console.
- `bluevm-gui` and `bluevm-cli` provide the desktop and command-line controls.

Licensed under [GPLv3](LICENSE).
