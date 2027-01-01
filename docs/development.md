
# Development

Use stable Rust 1.97 or later with the x64 MSVC toolchain, Visual Studio C++ Build Tools, the Windows SDK and [Strawberry Perl](https://strawberryperl.com). The TPM needs OpenSSL, which the first build of each profile compiles with that Perl. This takes about ten minutes, and later builds use the result. The Perl of Git cannot do it. If it comes first in your `PATH`, set `OPENSSL_SRC_PERL` to the `perl.exe` of Strawberry Perl. The portable version works too. The first build also fetches the pinned [OpenVMM WHP bindings](https://github.com/microsoft/openvmm/tree/79aaf2c142d1b933bbdb91af0512593919ce897e/vm/whp) and Cargo dependencies.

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

The package script builds a static MSVC runtime and produces `target\BlueVM-0.29.0-windows-x64.zip` with binaries, source, documentation, lockfile, changelog, license and notices. It excludes guest media and VM files.

## UEFI firmware

`crates/vmm/firmware` contains OVMF from EDK II `edk2-stable202611` (commit `556dcfb466e9f05affeaff881d738807f8156d3c`), built with one [small change](../scripts/build-firmware.patch). OVMF refuses to run Secure Boot without system management mode, which WHP does not have, because an administrator of the guest can then change the keys. The patch removes this check, and [Security](security.md#tpm-and-secure-boot) states the limit. `code.fd` is the read-only firmware, and `vars.fd` the template for the variables of a new VM. To build it again, run the script on Ubuntu or in WSL with `git`, `make`, `g++`, `python3` and `uuid-dev`. It takes a few minutes, unpacks NASM and ACPICA into its work folder and changes nothing else:

```bash
bash scripts/build-firmware.sh
```

The firmware supports Secure Boot and a TPM 2.0, and contains OpenSSL for them. The script leaves out network boot, the UEFI shell and the drivers of devices that BlueVM does not have. Another build with the same compiler gives the same files:

| File | SHA-256 |
| --- | --- |
| `code.fd` | `460099e24310c0fd78462fb4d24aec792d18dd4bf6ade1369009a7a039749d90` |
| `vars.fd` | `5d2ac383371b408398accee7ec27c8c09ea5b74a0de0ceea6513388b15be5d1e` |

Without firmware, BlueVM passes kernel arguments. UEFI guests get the same information in other ways:

| Kernel argument | With UEFI firmware |
| --- | --- |
| `no_timer_check` | CPUID names KVM as the hypervisor, for which Linux skips this check. No KVM features are offered. |
| `tsc=reliable`, `clocksource=tsc` | CPUID offers the `TSC_ADJUST` register, which always reads as 0, so Linux trusts the TSC. Without it, Linux compares the TSC with its timer ticks and rejects it if a busy host delays them. OVMF reads the frequencies from CPUID leaf `0x40000010`. |
| `pci=conf1,nocrs` | The DSDT lists the address ranges of the PCI bus, and the MCFG table describes the access in memory. |
| `i8042.nopnp`, `reboot=k` | The DSDT lists the PS/2 devices, and the FADT has a reset register. |
| `systemd.mount-extra`, `tmpfiles.extra`, `systemd-growfs-root.service` | systemd credentials in SMBIOS strings of type 11 |

The chipset looks like Intel's Q35 to the firmware, but only has what OVMF needs: the flash chip, `fw_cfg`, PCI configuration in memory and the power management registers. The **Software framebuffer** is QEMU's `bochs-display` in these VMs. Its memory stays in place while the guest has switched it off: Windows does that for a moment at its start, and draws at the same time with SSE instructions that `mmio.rs` does not emulate.

## Legacy BIOS firmware

`crates/vmm/firmware` also contains SeaBIOS (`bios.bin`, 256 KiB), SeaVGABIOS (`vgabios.bin`), and the extracted CP437 8×16 bitmap font (`vgafont16.bin`) from SeaBIOS `rel-1.17.0` (commit `b52ca86e094d19b58e2304417787e96b940e39c6`). Rebuild them on Ubuntu or in WSL:

```bash
bash scripts/build-bios.sh
```

| File | SHA-256 |
| --- | --- |
| `bios.bin` | `879d8d308b2ed4c55d64f52b80c357f4179c84ab257fb67abc5afe1858c872cf` |
| `vgabios.bin` | `b1cbaddb2d7a3d427b7f7496e8a297ce8dc074d405250d801d0e839037eb9e88` |
| `vgafont16.bin` | `c7dd5990fa5401649cf69e9bbb4c8a51f86865939b9318281a27de7f314eda3a` |

Key differences from UEFI VMs:

- **Q35 memory map:** SeaBIOS unconditionally places `PCIEXBAR` (PCIe ECAM) at `0xB000_0000..0xC000_0000` and allocates 32-bit PCI BARs in `0xC000_0000..0xFEC0_0000`. BIOS VMs therefore use `BIOS_LOW_LIMIT = 0xB000_0000` (2816 MiB) while Direct and UEFI VMs keep `0xC000_0000` / `ECAM = 0xE000_0000`.
- **ROM loading:** `bios.bin` is mapped read-only-executable at `0xFFFC_0000..0x1_0000_0000` and pre-copied into shadow RAM at `0x000C_0000..0x0010_0000`.
- **VGA text mode & VBE:** `vga.rs` tracks legacy VGA registers (`0x3B4`/`0x3B5`/`0x3BA`, `0x3C0..=0x3DF`, including 16-bit index+data writes) and renders 80×25 / 80×50 text from `0xB8000` into a 640×400 RGBA frame when VBE is disabled. `video.rs` also exposes Bochs DISPI I/O ports `0x01CE`/`0x01CF` and 16/24/32 bpp linear framebuffers. For `DisplayMode::Gpu`, the `PCIR` vendor/device IDs of `vgabios.bin` are patched to `1af4:1050` with a recomputed checksum and served as `pci1af4,1050.rom` over `fw_cfg`.
- **ACPI & SMBIOS:** FADT clears `VGA_NOT_PRESENT` (`0b011`), `MCFG` and `MEM_` use `0xB000_0000`, and SMBIOS emits a 31-byte SMBIOS 2.8 (`_SM_` + `_DMI_`) entry point for compatibility with Windows 7/8/8.1/10 and Linux.
- **Configuration & saved state:** `vm.json` uses version **8** when `bios: true` (existing Direct and UEFI VMs remain at versions 1–7). Saved memory format is **10** (adding `elcr`, `vga`, `dispi_index`, and optional `SavedFirmware::flash`, all `#[serde(default)]` for v0.16–v0.28 resume compatibility).

## TPM, Secure Boot and encryption

**TPM:** `tpm.rs` contains [Microsoft's reference implementation](https://github.com/microsoft/ms-tpm-20-ref-rs), which OpenVMM uses as well, behind the standard command response buffer at `0xFED40000`. The `TPM2` table and the device `MSFT0101` announce it, only in VMs that have one. Commands run on their own thread, because creating a key can take seconds. The library keeps its state in global variables, so a process can only have one TPM. It has an `assert` where it reports an internal failure, for example a drive that takes no more writes. [`.cargo/config.toml`](../.cargo/config.toml) turns that off, because it would end the whole VM.

The permanent memory of the TPM is in `tpm-<uuid>.bin`, in two encrypted copies. Each change replaces the older one before the guest gets its answer, so a power cut leaves one of them intact. The rest of the TPM's state is in the saved state of the VM, together with the tag of the file that belongs to it.

**UEFI variables:** the firmware only marks a value as old when it writes a new one. Once less than about 33 KiB are free, it rewrites the whole store at its next start, byte by byte with two exits each, which takes 44 seconds. Windows leaves about 6 KiB of old values per start. `keys::tidy` removes them before a start if there are more than 64 KiB.

**Secure Boot:** `keys.rs` writes Microsoft's keys into the file with the UEFI variables before a start, if the setting of the VM differs from the variables. They are the templates of Hyper-V, which OpenVMM includes: one for Windows, and one with the key for the boot loaders of Linux distributions. Existing variables stay as they are. After each run, BlueVM updates the setting from the variables, because the menu of the firmware can change it too. The variables are not protected by system management mode, so a program with full rights in the guest can change them.

**Saved memory:** `state.rs` encrypts each chunk of 4 MiB and the header with AES-256-GCM. The file has its own random key, which Windows protects for the user's account (DPAPI, `secret.rs`). The number of a chunk is its nonce, so chunks cannot change places. Only the first page, with the protected key, is readable. BlueVM still reads the unencrypted formats of v0.16 to v0.22.

**Configuration:** `vm.json` has version 6 if an imported VM has snapshots and a new ID. The link of its first disk layer then still names the ID from before, which is in `origin`. It has version 5 if the VM or one of its snapshots has a TPM or Secure Boot, and the older version otherwise. `Library::list` returns VMs of newer versions and damaged ones separately, with the reason. Nothing changes or deletes them.

**Password questions:** some systems, such as Ubuntu 26.04, Pop!_OS and Debian from the network installer, load their driver for **Virtio GPU** only after they have unlocked the disk. Until then the display is black. With direct start, systemd asks on the serial port as well, and `question.rs` finds the question there: a line without an end, after which the guest is quiet for a second. Nothing arrives there from Debian, which only asks on its invisible console, or with UEFI firmware. The console then gives a general hint after five seconds without a picture. In both cases it passes the keyboard to the guest without a click.

## Exported VMs

`archive.rs` has the format, and `transfer.rs` decides what goes in and what an import accepts.

- **Header:** 112 bytes with the format version, the salt and cost of Argon2id (256 MiB, 3 passes), the key of the file and a checksum. The password's key encrypts the file's key. Without a password, the file's key is in the header, so there is only one path through the code. Reading limits the cost, because a crafted file could ask for any amount of memory.
- **Records:** first the manifest with the cleaned `vm.json` and the list of files, then up to 1 MiB of file data each, and at last the totals. Each is compressed with zstd and encrypted with AES-256-GCM. The number of a record is its nonce, so records cannot be left out, repeated or swapped. File and position are inside.
- **Empty areas** of sparse files are left out. An import leaves them out as well, so the disk stays sparse.
- **An import trusts nothing in the file**, because everybody can write one. File names come from the validated configuration, never from the file. Positions and sizes are checked, and the layers are opened before the VM appears in the library.
- **The TPM's memory** is in the file as such, and the import protects it for the present Windows account.

`pipeline.rs` runs the compression on several threads and keeps the order.

## DVD drive

`disc.rs` has the disc, its tray and the session of the runner that changes them. `cdrom.rs` answers the commands of the guest, for two kinds of drives:

| Guest | Drive |
| --- | --- |
| Windows, and each installer with UEFI firmware | A port of the AHCI controller (`ahci.rs`) |
| Installed Linux | `virtio-scsi` in slot 2 (`scsi.rs`) |

An empty AHCI drive made Debian start 0.9 seconds later: Linux waits for the link, and its `libata` runs an error recovery after each command that fails, as they do without a disc. With `virtio-scsi`, there is no difference to v0.23. Windows, which keeps the AHCI drive, also starts as fast as before, with and without a disc. Its start times differ by 3 seconds from one start to the next, so compare several.

If the guest has locked the tray, BlueVM asks it to eject and waits a few seconds. A saved state (since format 7) contains the tray and identifies the disc by its path, size and time. After a resume with another disc, the guest gets the same message as after a change.

## Networks between VMs

Each VM has its own runner process with its own NAT, so frames between VMs have to pass from one runner to the other. Three modules share the work:

- `crates/core/src/members.rs` assigns addresses and names. It reads the members of a network from the library each time, so there is no list that can become outdated. Addresses are given out under `inventory.lock`, and those in snapshots count as taken.
- `crates/core/src/links.rs` connects the runners through named pipes that only the user can open. A connection carries frames in one direction, each behind its length in two bytes. Whoever accepts a connection opens one back, so the order in which VMs start does not matter. Queues are limited and drop frames when full, so a paused VM never holds up others.
- `crates/vmm/src/switch.rs` stands between the guest and the NAT. ARP never crosses a link: the switch answers for the members that run, because the NAT would claim every address. It drops frames with a foreign MAC or IP address when it sends them and again when it receives them. For private VMs it lets only DHCP, `.internal` names and answers to port forwards through to the NAT.

To measure the links without guests, run `cargo test --release --locked -p bluevm-core links:: -- --ignored --nocapture`.

**Never drop a TCP packet from the guest.** `consomme` remembers at most four gaps in a stream. Once it has four, it also refuses the packet that would close the first gap, so the connection hangs for good. If the NAT is behind, `net.rs` therefore leaves packets in the queue of the guest, and the NAT wakes the device when it has room. To test this, fetch a file of 300 MB from a guest through a forward at least ten times and compare its checksum.

## Files into the guest

`files.rs` has the job and its state, without any calls of Windows. `vdagent.rs` passes on the messages 10 to 12 of the SPICE agent protocol, and `clipboard.rs` runs both on the thread of the clipboard. Each file goes through these steps: BlueVM offers the name and size, waits for the guest to accept, sends messages of 64 KiB and waits for the guest to confirm. The guest cannot ask for a file.

- **Flow control:** more data only follows once less than 128 KiB wait in the serial port (`serial.rs`), so the clipboard gets its turn between whole messages. A thread for each file reads two parts ahead, so a slow drive does not hold up anything.
- **Names:** the Linux agent reads the offer with GLib, which needs `\s` for a space at the start of a name. The Windows agent takes everything literally.
- **Interruptions:** the saved state contains the number of the transfer. After a resume or restore, BlueVM cancels it, and the agent deletes the incomplete file. Each file gets a random number, so a restored guest never takes data of another one.

## Files out of the guest, and commands

Both use the QEMU guest agent. `agent.rs` in `crates/vmm/src` sends its commands one after the other and passes on each reply as it is. `guest.rs` has the jobs, each on a thread of its own, which wait for these replies and decode them, so no vCPU waits for a job. The control protocol in `crates/core/src/control.rs` starts a job, asks for its state and cancels it.

- **Nothing from the guest is trusted.** A path from the guest only counts if the folder that contains it was listed before, and each name becomes a plain name on Windows. Every reply has a largest size.
- **List first, then open.** Opening a named pipe would stop the agent for good. Linux lists with `find`, and Windows with a PowerShell script that writes the same format.
- **Windows drops long replies.** Its serial driver takes a reply in up to 128 pieces of memory. If it needs more, the agent believes that the reply was sent, but nothing arrives. How many it needs depends on the free memory, so a too large reply works most of the time. Read files in parts of `PART_WINDOWS` there, and let scripts write to a file instead of stdout.
- **Windows sends a reply as one chain**, which can be longer than 1 MiB. `serial.rs` disables a queue whose chain is too long, and Windows then hangs when it shuts down.
- **Snapshots:** a restored guest can still send the rest of an old reply. The agent code skips data of any size until its `guest-sync-delimited` is answered. The time that a snapshot pauses the guest does not count toward the time limits.
- **Ending a command:** Linux commands start through `setsid`, so that `kill -TERM -<pid>` reaches all programs. `dash` refuses the form `kill -TERM -- -<pid>`. Windows uses `taskkill /T`.

To test this, copy a file of 5 GiB, a folder with 10,000 files, and names such as `CON`, `a:b` and `dot.` out of Debian and Windows, and compare SHA-256. Take a snapshot during the copy and restore it. Then check the clock and **Reclaim space**, which use the same agent.

## Forwards for the LAN

A forward listens on `127.0.0.1` or on `0.0.0.0`. Windows does not let a program listen on both for the same port, so `net.rs` closes the old listener before it opens the new one. `Prepared` holds what is closed and opens it again if another part of the change fails. Unit tests use `127.0.0.2` in place of `0.0.0.0`, because Windows Firewall would ask about each test program.

Connections from the PC to its own LAN address do not pass through Windows Firewall. Test with another device.

## Microphone

`record.rs` records for both sound devices. A thread waits until the guest starts its input stream, opens the default input device of Windows and closes it at the end of the stream. The devices read at the pace of the host's clock, corrected by up to 2%, and get silence if nothing is there: Linux gives up on a device without progress. About 30 ms of sound wait on average, and at most 200 ms.

- **`sound.rs`** has a second stream with its own state. The guest's buffers stay in the queue until they are full, so a saved state only contains how much of the first one is filled.
- **`hda.rs`** has an input stream, a converter and a pin. Input streams come first in the registers of HD Audio, so with a microphone, the registers, the interrupt bit and the position of the output move by one place.
- Without a microphone, both devices are the same as in v0.25. The saved state has format 8.

## Memory

`memory.rs` is a virtio balloon in PCI slot 10. `pages.rs` allocates the RAM of the guest and returns parts of it with `DiscardVirtualMemory`. The pages stay mapped and reserved, so nothing can fail when the guest uses them again.

- **The RAM consists of allocations of 64 MiB** that lie side by side. A discard in a larger allocation takes longer, and a discard cannot span two of them.
- **Linux reports free blocks** of at least 2 MiB and does not touch them before it has the answer, so the answer only follows after the discard. A thread does that work, because 64 MiB take up to 30 ms. Linux works through its free memory in parts and waits two seconds after each, so 2 GiB take about 12 seconds.
- **Reclaim memory** lets the balloon grow until only the reserve is left, which makes the guest drop its cache, and shrinks it at once. The balloon is otherwise empty.
- **In Windows guests**, the search for zeros runs beside the guest and only collects candidates. `Exit::Trim` then stops the vCPUs for at most 100 ms at a time, and BlueVM discards those pages that still contain only zeros. Without the pause, the guest could write to a page between the check and the discard, and lose that data.
- **Reading a page that nobody has used makes Windows provide memory for it.** The search therefore asks Windows first which pages exist. A snapshot has to read everything, because Windows does not say whether a missing page was never used or is in the page file. It returns the zeros while it writes the rest, so the guest does not pause longer than before.
- `crates/runner/src/memory.rs` watches how much RAM Windows has available. The file `memory.lock` in the library lets one VM act at a time.
- The saved state has format 9. States from formats 2 to 8 have no such device, and the guest gets it when it restarts.

To see each step, set `$env:RUST_LOG='info,bluevm_vmm::memory=debug'` before you start the VM.

## Resume after sign-in

`crates/runner/src/signin.rs` writes the command under `RunOnce` once the memory is saved, and each start of the VM removes it. The command starts a second runner and exits, because Windows can wait for it before it shows the desktop. To test this without signing out, end the runner through the Restart Manager (`RmShutdown`), which sends the same messages, and then run the stored command by hand. The unit tests use a registry key of their own.

## Windows guests

A VM with Windows differs from one with Linux and UEFI firmware in these ways. The tables and devices of Linux VMs do not change, which two tests in `tables.rs` check against older versions.

| Part | In Windows VMs |
| --- | --- |
| Hypervisor | CPUID and the synthetic registers of Hyper-V, passed on from Windows Hypervisor Platform (`SyntheticProcessorFeatures`): the reference clock, synthetic timers, the synthetic interrupt controller and the local APIC registers. |
| Disk and ISOs | One AHCI controller (`ahci.rs`) in slot 1, because Windows has a driver for it. `storage.rs` has the workers, layers and flush policy that it shares with `virtio-blk`. |
| Display | One device that is a VGA adapter with a framebuffer and `virtio-gpu`, like QEMU's `virtio-vga`. Its virtio registers are in a memory window, because the Windows driver ignores I/O windows. |
| Sound | Intel HD Audio (`hda.rs`) in slot 5. With a microphone, the codec has another ID, because Windows remembers the parts of a codec by it. |
| Clock chip | Local time instead of UTC |

`windows::detect` recognizes an ISO by its files, which it reads from UDF (`udf.rs`), and by the description of the editions in `install.wim`. Setup asks for a key press before it starts from a CD. Its ISO also has a boot image without that question, `efisys_noprompt.bin`, and the emulated CD shows this one at the place of the other. The file on Windows does not change.

`setup_cd.rs` generates a small CD from the files in `crates/vmm/src/windows`. `Autounattend.xml` starts the scripts that install the drivers and tools. If the VM has no TPM or no Secure Boot, it also sets the two `LabConfig` values that skip Setup's check for them. The file always needs a `windowsPE` section with some command: without one, Setup ignores the whole file, and Windows then has no network and no pointer at its first start. In the guest, both write to `C:\Windows\Temp\bluevm.log`, which only administrators can read.

**Synthetic timers and halted processors:** WHP does not wake a halted virtual processor for a synthetic timer that expired while its thread was outside `run`. `cpu.rs` looks for such pending interrupts and wakes the processor.

**Synthetic timers and saved state:** A timer can also expire after the virtual processors have stopped and before the guest's time stops. WHP then reports it as expired, but shows no message and no interrupt for it. If this was the timer that drives the clock of Windows, the guest stood still after a resume, within three suspends under load. `vcpu::renew_timers` therefore starts timers again that expired in the last second before the save.

**Clock:** Windows reads local time from the clock chip, and reads it as the time of its own time zone. The guest agent sets the clock once after each start, so it is also right if the zones differ. The script for the tools sets the time zone of the host as its last step, because Windows sets its own guess a second after the first login. `Serial::agent_answered` only counts an answer, because UEFI firmware opens the agent's port as well.

**Shared folders:** The client in `virtio-win` opens the root of its drive by a lookup of `.`, which the `fuse` crate refuses. `share.rs` answers it before the crate sees it. The root also reports the size of the folder with the most free space, because Windows checks it before it copies.

## Measuring RAW write performance

Use a disposable Debian Xfce installation with 2 vCPUs, 4096 MiB RAM and a 32 GiB disk. Install `fio` and `python3`, and ensure `build-essential`, `cmake` and `ninja-build` are absent. Cache the packages with `sudo apt-get -y --download-only --no-install-recommends install build-essential cmake ninja-build`. Copy [the benchmark script](../scripts/bench-raw.sh) into the guest, then shut it down.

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

## Measuring Ubuntu live media performance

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

## Measuring a full Ubuntu installation

Compare debug runners on the same host drive with 6 vCPUs, 8 GiB of RAM, Virtio GPU and NAT. Use a new VM for each run and install Ubuntu with updates enabled. Time each run from starting the VM until it powers off. The installer logs the start and end of each phase in `/var/log/installer/subiquity-server-debug.log`.

These are automated installations on one Windows host, two on v0.13.0 and three on the current build. The first two runs of the current build predate a change to the read-ahead for VMs with less memory. The drive sustained about 40 MB/s and sometimes blocked a write for more than 20 seconds. Every run downloaded 538 MB, which took 117 to 205 seconds.

| Phase | v0.13.0 | Current |
| --- | ---: | ---: |
| Copy files | 244 s, 175 s | 84 s, 91 s, 63 s |
| Configure kernel and boot | 196 s, 142 s | 148 s, 180 s, 170 s |
| Install updates | 602 s, 633 s | 287 s, 334 s, 307 s |
| VM start to power-off | 1,301 s, 1,187 s | 665 s, 759 s, 713 s |
| VM start to power-off, without download time | 1,096 s, 1,070 s | 529 s, 558 s, 543 s |

Kernel and boot configuration did not get faster. Its time follows the download speed. All five installations selected the same 313 updates and ended with the same 1,503 packages and versions. In 12 further boots of each build with 5 GiB of RAM, the installer appeared 83 to 92 seconds after the kernel started on v0.13.0, and 68 to 74 seconds after it on the current build.

With the default 2 vCPUs and 6 GiB of RAM, only the file copy was measured, outside the installer. It took 199 seconds on v0.13.0 and 132 seconds on the current build. Each run included one stall of about 30 seconds on the drive.

## Measuring frame delivery

Set `RUST_LOG=bluevm=info,bluevm_runner=debug` before starting the VM and keep the console open. While the console draws, `runner.log` gets a line `console frames` about every five seconds:

| Field | Meaning |
| --- | --- |
| `guest_frames` | Frames that the VM passed on, at most 60 per second |
| `shown` | Frames that the console drew |
| `unseen` | Frames that a newer one replaced before the console drew them |
| `repeated` | Draws without a new frame, for example for the pointer |
| `median`, `p99`, `longest` | Time between two frames shown |

For a steady source, put [frames.py](../crates/vmm/src/tests/frames.py) into a shared folder. It needs the display for itself, so switch to an unused text console for its duration. In a terminal on the Debian or Ubuntu desktop, this shows numbered frames at 60 Hz for 20 seconds and then returns to the desktop:

```bash
cd /mnt/shared/<folder>
sudo sh -c 'was=$(fgconsole); chvt 5; sleep 1; python3 frames.py 20 60; chvt $was'
```

The table compares release builds on one Windows host with an integrated AMD Ryzen 7 4800H GPU and a 144 Hz monitor. The guests had **Virtio GPU** at 1280×720 unless noted. A separate program captured the console window through Windows Graphics Capture and read the frame numbers. **Black** is the share of the time without a guest picture, and **lost** counts frames that never appeared on the window. Each capture took 7 to 12 seconds.

| Guest and content | Black, v0.16 | Black, v0.17 | Frames per second | Lost | p99 interval |
| --- | ---: | ---: | ---: | ---: | ---: |
| Debian, `frames.py` | 35.6% | 0 | 51.3 → 60.1 | 105 → 0 | 34.7 → 20.8 ms |
| Debian, `frames.py` at 1920×998 | 44.4% | 0 | 44.3 → 60.2 | 186 → 0 | 41.7 → 20.8 ms |
| Ubuntu, `frames.py` | 34.5% | 0 | 49.1 → 60.2 | 88 → 0 | 41.7 → 20.8 ms |
| Ubuntu, scrolling page in Firefox | 28.9% | 0 | | | |
| Fedora KDE, scrolling page in Firefox | 31.3% | 0 | | | |
| Debian, scrolling terminal | 3.5% | 0 | | | |
| Debian with **Software framebuffer**, numbered frames | 24.4% | 0 | 29.4 → 30.1 | | 48.6 → 34.7 ms |

BlueVM samples the **Software framebuffer** 30 times per second, so half of a 60 Hz animation is missing there by design. At 144 Hz, a 60 Hz picture alternates between two and three refreshes, or 13.9 and 20.8 ms. With a still picture, the window was updated about 62 times per second on v0.16 and once in six seconds on v0.17.

Copying the pixels of a full HD frame takes about 6 ms on the vCPU that handles the display. Frames do not get lost because of it, but the time is missing in a guest that renders in software. The Linux kernels of all three verified guests report every update as a change of the whole screen, so passing on only the changed area does not reduce this yet.

## Hardware checks

On a WHP host with enough free RAM for a 6 GiB guest, run the hardware tests separately. The live tests boot all three installers and one unverified ISO at all eight CPU counts with **Virtio GPU** + NAT + audio On + bidirectional clipboard + a temporary shared folder and **Software framebuffer** + Off + audio Off + clipboard Off + no shares (verified installers only), rotating through all three resolutions. Each boot runs in a child process with a timeout of five minutes for Ubuntu and three for the others. Tests check Linux CPU discovery, I/O APIC discovery (`IOAPIC[0]`), modern `virtio-blk` (`1af4:1042`), `virtio-net` (`1af4:1041`), `virtio-rng` (`1af4:1044`), display PCI ID (`1af4:1050` when using Virtio GPU), audio PCI ID, virtio-fs PCI ID, virtio-console PCI ID (`1af4:1043`), both block devices, the tablet PCI ID, the expected display driver, framebuffer dimensions, visible output, systemd startup from the root file system and that systemd detects a virtual machine (`vm-other`). Fedora also runs systemd in its initramfs, before the drivers load.

```powershell
$env:BLUEVM_TEST_ISO = (Resolve-Path .\debian-live-13.8.0-amd64-xfce.iso).Path
$env:BLUEVM_TEST_UBUNTU_ISO = (Resolve-Path .\ubuntu-26.04.1-desktop-amd64.iso).Path
$env:BLUEVM_TEST_FEDORA_ISO = (Resolve-Path .\Fedora-Workstation-Live-45-1.4.x86_64.iso).Path
$env:BLUEVM_TEST_CUSTOM_ISO = (Resolve-Path .\linuxmint-27-cinnamon-64bit.iso).Path
cargo test --locked -p bluevm-vmm --lib -- --include-ignored --test-threads=1
```

`BLUEVM_TEST_CUSTOM_ISO` can be any Linux ISO that is not in the catalog, if its live system starts systemd and shows the messages of its drivers. Arch Linux, Fedora KDE and Linux Mint do. AlmaLinux, CachyOS and MX Linux hide these messages, and the installers of Debian and openSUSE do not use systemd, so start these by hand. On a host with enough free RAM for two guests, build once with `--no-run` and run the test binary twice at the same time with different test names. A complete Fedora or Debian matrix takes about two minutes per display mode. Do not compile or run other heavy work at the same time.

Set `BLUEVM_TEST_FIRMWARE` to `uefi` to run the boot tests and the tests with a Debian live guest with UEFI firmware. A systemd credential then lets the guest copy its kernel messages to the serial port. The first suspend of a boot test happens in the boot loader instead of the kernel. With `BLUEVM_TEST_SECURITY` set to `on` as well, these guests have a TPM and Secure Boot.

The tests that end in `_suspend` cover suspend and resume. The boot tests suspend each guest as the kernel starts, in the initramfs and after systemd starts, at 1, 2, 4 and 8 vCPUs, and resume it with new host sessions. Their first attempt cannot write its file, so they also check that the guest continues after a failed save. `live_workload_suspend` suspends a Debian live guest 20 times while it writes checksummed files to its disk and to a shared folder, then verifies every file and runs `e2fsck`. It takes about four minutes.

`live_snapshots` takes snapshots of a Debian live guest while it writes checksummed files, and restores them in mixed order, with and without keeping the present state. After each step, the guest verifies every file and runs `e2fsck`, and the test checks that it continued from the right moment. Before that, the test blocks each step of a snapshot once: the state file, both changes of `vm.json` and opening the disk again. The guest has to continue, or stay suspended in the last case. It takes two to four minutes and needs 15 GiB of free space. The log shows how long each save took, which mostly depends on the drive.

`live_discard` writes, deletes and trims files in a Debian live guest and checks that the disk file shrinks. It takes about a minute.

`live_memory` uses and frees 1 GiB in a Debian live guest, then fills its file cache and reclaims the memory. It checks both times that the test process needs less RAM on Windows, and that the cached file is intact. It takes about a minute.

`live_frames` shows numbered frames at 60 Hz in a Debian live guest and checks that they arrive complete, in order and evenly spaced, with at most 12 of 1,200 missing. It takes about a minute.

`live_edit` starts a Debian live guest without port forwards and shared folders, then adds, changes and removes them while it runs. It checks each step in the guest and on Windows, with TCP connections and files open, and again after a suspend and resume. It also checks that the guest cannot use a forward to reach other programs on `127.0.0.1`. It takes about a minute.

`live_busy_host` keeps every CPU of the host busy and starts the unverified ISO 20 times with 4 vCPUs. In v0.17, about half of these starts stopped with `IO-APIC + timer doesn't work!`, because the kernel's check of its timer missed ticks. BlueVM now passes `no_timer_check`. The test takes about four minutes.

`live_scaling` checks that Xfce in a Debian live guest takes over a host DPI of 144 and that the user's own choice comes first. It takes about a minute.

`installed_growth` grows the disk of an installed VM, directly and above a snapshot, restores that snapshot on the larger disk and boots a clone of it. After every start, the guest checks its partitions, file system and swap. It also deletes a 1 GiB file and has the guest agent free the space. If the agent is missing, it installs the package from the network. **The test changes the VM**, so set `BLUEVM_TEST_VM` to the directory of a copy, in a library with 15 GiB of free space. Run it for a default installation of each guest.

```powershell
$env:BLUEVM_TEST_VM = 'E:\BlueVM-test\VMs\<uuid>'
cargo test --locked -p bluevm-vmm --lib -- --ignored --exact tests::growth::installed_growth --nocapture
```

The boot checks stop at systemd. For release validation, complete each graphical installation and log into the installed desktop. Verify Xfce on Debian and GNOME Wayland on Ubuntu and Fedora at all three resolutions. Check that the tablet appears in `/proc/bus/input/devices` and verify edge alignment, scrolling, dragging, and clicks near the letterbox bars. Switch between seamless and captured input. Test keyboard focus, Right Ctrl, fullscreen, and moving the console between monitors with different scaling. Close and reopen it from the other client and check the manager preview. [Measure frame delivery](#measuring-frame-delivery) during continuous movement at 1080p, then check the reduced sampling rate with the console closed.

Install Fedora with its default layout and confirm that BlueVM boots it from the separate ext4 `/boot`. Update the kernel, reboot and check `uname -r`. Then choose the older kernel with `sudo grubby --set-default` and confirm that BlueVM follows it. Install Linux Mint and Fedora KDE with `--allow-unverified`. Leave a disk with only a Btrfs partition and confirm that the installer starts again and that `last-error.txt` and the manager explain why. On an installed Fedora and Ubuntu desktop, choose **Shut down** in the manager and confirm that GNOME powers off instead of suspending.

For UEFI firmware, install Debian, Fedora, Ubuntu and a Btrfs distribution with `--firmware uefi`, and Arch Linux with systemd-boot. Start each a second time without its ISO: the firmware then connects all devices, also the shared folder. In a clone of the Arch system, replace the boot loader with a unified kernel image and an entry from `efibootmgr`. In the console, press Esc for the firmware menu, choose an older kernel in GRUB, and suspend and resume in both. Start several VMs while all processors of the host are busy, and check that `current_clocksource` in `/sys/devices/system/clocksource/clocksource0` is `tsc` in each. Fill the variables until `/sys/firmware/efi/efivars` is full, and check after a restart that the firmware cleaned them up and kept the contents. Take a live snapshot, change the boot order and restore the snapshot.

For Windows guests, install Windows 11 with the defaults of `bluevm create`, or in **New VM**. Setup has to start without a key press. Install it once with the TPM and Secure Boot, where Setup has to accept the VM by itself, and once without them. After the first login and a restart, check in the guest:

- No device has a problem (`Get-PnpDevice -PresentOnly | ? Status -ne OK`), and the VM has one empty DVD drive left.
- The time zone is that of the host, and the clock is right after a start, a resume and a restored snapshot.
- The desktop follows the size of the console and fullscreen, the pointer is seamless, and text and images can be copied both ways.
- After the installation of WinFsp and a restart, Explorer shows the shared folders and copies files to them.
- **Reclaim space**, **Shut down** and a port forward work.

Then test starts with 1, 2, 4, 6 and 8 vCPUs, and on a busy host. Suspend and resume 20 times while a script writes files and compares their checksums, take live snapshots, restore them in mixed order, and finish with `chkdsk C: /scan`. Suspend while sound plays. Windows opens its recovery after several forced stops during the start. Press Enter there and choose **Continue**. For quick checks, add OpenSSH Server under **Optional features** in the guest, and forward a port to it.

For the TPM and Secure Boot, continue with this Windows VM:

- `Get-Tpm` says that the TPM is ready, `Confirm-SecureBootUEFI` prints `True`, and the log **System** has no event 15 of the source TPM after the installation.
- Turn BitLocker on with the TPM. `manage-bde -protectors -get C:` has to list the PCRs 7 and 11, not 0, 2, 4 and 11. Otherwise each new version of the firmware asks for the recovery key.
- Windows unlocks its disk by itself after a restart, a cold start, a resume, a restored snapshot, a monthly update and an upgrade with the ISO. It does so in a clone too.
- Turn the TPM off and on again. BitLocker then asks for its recovery key once and accepts it. The next restart unlocks the disk without a question.
- Turn both settings on in a VM from v0.22, and start it.

For Linux, install Ubuntu, Fedora, Debian and Pop!_OS with an encrypted disk and with both kinds of firmware. The console has to show the question for the password or the hint, and the password has to arrive without a click, also after a suspend at that point. On Fedora with a TPM, run `sudo systemd-cryptenroll --tpm2-device=auto /dev/vda3`, add `tpm2-device=auto` to `/etc/crypttab`, rebuild the initramfs, and confirm that the next start asks for nothing. With Secure Boot, `mokutil --sb-state` has to say that it is enabled, and the ISO of Arch Linux has to stop with **Access Denied**.

Install AlmaLinux, openSUSE Tumbleweed, Arch Linux (`archinstall` with Btrfs), CachyOS, MX Linux and Debian from the network installer with their default partitions, and Ubuntu with LVM. They cover `/boot` on XFS, Btrfs, FAT and ext4, roots on LVM, and GRUB, Limine and Boot Loader Specification menus. For each of them:

- Boot without the ISO, use a shared folder in both directions, suspend and resume, restore a snapshot with memory, boot a clone, and shut down from the manager.
- Install another kernel, choose it as the default with the distribution's own tool, and compare `uname -r`. Then go back.
- On Tumbleweed, also run `snapper rollback` and confirm that BlueVM starts the new default snapshot. On MX, set `GRUB_DEFAULT` to the ID of an entry.
- On AlmaLinux and Tumbleweed, copy a kernel, write a menu entry for it, run `sync` and force the VM off at once. BlueVM then has to read the newest files from the file system's log.

The small volumes for `volume_tests.rs` come from [make.sh](../crates/vmm/src/tests/volumes/make.sh), which runs in a disposable Debian guest. Run it again only to add a case, because each run creates different file systems.

To check that no completed disk request gets lost, run this in a guest with 6 vCPUs and `fio`. Each CPU submits two reads and waits for both. The run has to end after 80 seconds. Without the barrier in `virtio::publish`, which v0.19 and older lack, `fio` hung in all three of our runs, because one read waited for an interrupt that did not come. With it, the longest wait in 8.9 million reads was 9 ms:

```bash
sudo fio --name=pairs --filename=/dev/vda --readonly --rw=randread --size=4G --bs=32k --direct=1 --ioengine=libaio --iodepth=2 --iodepth_batch_submit=2 --iodepth_batch_complete_min=2 --iodepth_batch_complete_max=2 --numjobs=6 --cpus_allowed=0-5 --cpus_allowed_policy=split --time_based --runtime=80
```

Use a separate disposable VM for each image. After installation, shut down and make the ISO unavailable. Boot the same disk at 1, 2, 4 and 8 vCPUs. Verify `nproc` and the contents of a persistent file after each boot.

Test an installed v0.4 Debian VM and a fresh Ubuntu VM. For each, create a snapshot, change a persistent file, update the kernel and rebuild its initrd. Boot the modified disk, then restore the original snapshot. Verify the original file and boot image. Restore the automatic snapshot and consolidate. Verify the modified system again. Check both clients and confirm that deleting a shared ancestor leaves the remaining branches usable.

For each installed test guest, clone the current disk and an older snapshot without the ISO. Verify their different file contents and settings. Boot the source and clone together, check their MAC addresses and NAT connectivity, and make distinct persistent changes. Shut down and delete the disposable source and all its snapshots, then reboot the clones. Check cancellation in both clients and confirm the source still boots.

For suspend and resume, use installed guests with the QEMU guest agent. Suspend during a compile job, during audio playback, with an SSH session open and during an installation. After each resume, check `date`, the clipboard, a new SSH connection through a forward, the pointer and a console resize. Then shut down the guest and run `e2fsck -fn` on its disk from another guest. Sign out of Windows, restart it and shut it down with one and with two running VMs, both with the console open and closed, and confirm that all of them resume. Fill the host drive until a suspend fails and confirm that the guest continues. Start a suspended VM with v0.14 and confirm that the current version refuses the outdated state.

For exports, use Windows 11 with BitLocker, a TPM and snapshots, and a Linux guest with each kind of firmware. Export the VM, check the file, delete the VM and import it. Windows has to start without its recovery key and with the same hardware ID (`Get-CimInstance Win32_ComputerSystemProduct`), and each snapshot has to restore. Import a file beside its original, start both, and compare their network addresses. Then take, restore, consolidate and clone snapshots of the import. Cancel an export and an import in both clients, and confirm that no file and no folder is left. If you can, import on another PC and under another Windows account.

For the DVD drive, insert, replace and eject discs in running guests of each distribution and Windows, from both clients and inside the guest, while the guest reads and while it does not. Compare the checksum of a whole ISO. Suspend while the guest reads from the disc, and resume with the same ISO, with another one and with none. Start from a disc with both kinds of firmware, restart, and confirm that the guest starts from its disk again. Compare the boot time and the idle CPU time of an empty drive with the version before.

Run CPU-bound workers on all eight cores for 30 minutes while verifying disk writes and transferring checksummed data over SSH. Confirm that the workers execute concurrently and check for stalls, kernel errors or mismatched data. Run ten consecutive restarts, then verify graceful shutdown. Test force-off separately on a disposable VM.

With NAT enabled, check DNS, load an HTTPS page, and follow the SSH example above. Restart and reconnect. Run a second VM with a different host port, then check that reusing a busy port fails cleanly. Verify that a v0.1 VM starts offline and that switching a VM to **Off** removes the adapter.

For networks between VMs, put a guest of each distribution and Windows in one network, one of them **Private**. Check ping, SSH, the names with and without `.internal`, and checksummed copies in all directions. While they copy, restart, suspend, snapshot and restore one of them, and rename it. Force one off and confirm that the others report it as unreachable within seconds. In the private guest, add a default route by hand and confirm that the internet, the LAN, `10.0.2.1`, `10.0.2.254` and DNS stay out of reach. Give a guest a second address and confirm that its packets do not arrive. Run a second network at the same time and confirm that neither sees the other. Compare the NAT throughput, the boot time and the idle CPU time of a VM without a network with the version before.

For the resume after sign-in, turn the setting on for two VMs, sign out and in again, and restart Windows. Confirm that both resume without a window and one after the other, that a VM that you suspended yourself stays suspended, and that `RunOnce` contains no entry of BlueVM afterwards. Rename a shared folder of a VM while you are signed out, and confirm that the manager shows the reason.

With audio enabled on each guest, confirm `lspci -nn | grep 1059`, `lsmod | grep virtio_snd`, `aplay -l` and `wpctl status` select the VirtIO Sound sink automatically. Run `speaker-test -t sine -f 440 -c 2 -l 1` and play video to verify clean stereo playback and A/V sync. Toggle **Mute** / **Unmute** in the toolbar and with **Right Ctrl + M**, close and reopen the console while audio is playing, switch the Windows default playback device mid-stream, and confirm **BlueVM — `<VM name>`** appears in the Windows Volume Mixer. Verify a v0.5 VM starts with audio **Off** and enables cleanly via **Settings** or `bluevm set <vm> --audio on`.

With a microphone, record in each guest for ten minutes while sound plays, and listen for gaps. Confirm that Windows shows its microphone symbol only during the recording. Mute it in the console, close the console and confirm that the recording has silence. Unplug the microphone, choose another one, and turn off the access in the privacy settings of Windows, each during a recording. Suspend, snapshot and restore the VM meanwhile. Confirm that a VM without the setting has no input device.

For copied files, use each distribution and Windows. Copy an empty file, 200 files at once, one of more than 4 GiB, and names with spaces, brackets and letters outside ASCII, and compare the checksums. Copy with a full disk, a locked screen and nobody logged in. Cancel, suspend, snapshot, restore and restart in the middle, and confirm that no incomplete file is left. Drag files from Explorer, also while others are on their way.

With shared folders attached on each guest (one read-only and one read-write), confirm `lspci -nn | grep 105a` and `findmnt /mnt/shared` show `bluevm` mounted automatically. Verify the read-only folder refuses writes even as `root`, and that files created, edited, renamed, `mmap`-ed and deleted in the read-write folder appear immediately on Windows. Restart the VM and confirm `/mnt/shared` remounts cleanly. While an SSH session through a forward and a file copy run, add and remove other forwards and folders in both clients. Confirm that the session and the copy continue and that the changes survive a guest restart. Move a configured Windows folder while stopped and confirm `bluevm list` still succeeds while `bluevm start` reports the missing folder.

With **Virtio GPU** enabled on each guest (Debian Xfce and Ubuntu GNOME Wayland), confirm `lspci -nn | grep 1050` and `lsmod | grep virtio_gpu`. Verify the guest desktop boots cleanly at the initial resolution, then resize the console window, maximize, and toggle fullscreen (**Right Ctrl + F**); confirm the guest desktop resizes dynamically without black bars and the toolbar updates to the live resolution. Toggle **Auto-resize** / **Fixed size** and verify resizing stops while fixed and resumes when re-enabled. Start Debian Xfce, Ubuntu and Fedora KDE with Windows at 100%, 125% and 200%, and confirm that their text matches Windows within the [limits of each desktop](display-and-sound.md#display-scaling). In Ubuntu and Fedora KDE, change the scaling in Windows and maximize the console, and confirm that the guest follows and that open windows survive. Move the pointer across window edges and check the hardware cursor shape and hotspot alignment. Confirm idle CPU drops once the desktop is still and frame delivery feels smooth up to 60 fps during animation. Verify a v0.8 VM keeps **Software framebuffer** until switched via **Settings** or `bluevm set <vm> --display gpu`.

With **Shared clipboard** enabled on Ubuntu 26.04.1 LTS (out of the box) and Debian 13.8.0 Xfce (after `sudo apt install spice-vdagent`), confirm `lspci -nn | grep 1043`, `/dev/virtio-ports/com.redhat.spice.0`, and `systemctl status spice-vdagentd`. Test bidirectional multiline Unicode text (`CRLF` ↔ `LF`) and images (Windows Snipping Tool ↔ guest apps, guest screenshot ↔ Windows Paint), and confirm selecting text in a Linux terminal (`PRIMARY`) does not overwrite the Windows clipboard. Toggle **Clipboard** / **Clipboard paused** (**Right Ctrl + B**), close and reopen the console, and test `host-to-guest`, `guest-to-host`, and `off` (confirming that only `/dev/virtio-ports/org.qemu.guest_agent.0` remains when `off`). Verify a v0.9 VM keeps clipboard **Off** until switched, two running VMs do not ping-pong clipboard updates, and clipboard reconnects cleanly after a guest restart.

To review the manager at the default and minimum window sizes in both themes, run `cargo test --locked -p bluevm-gui render_views -- --ignored` with the tiny-skia backend. The first run writes snapshots under `target/ui`. Later runs compare against those local files.
