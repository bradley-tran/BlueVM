# Disk and memory

## Disk space

The virtual disk is a sparse file. It takes only the space that the guest has written to. The manager shows that space under **Storage**, and `info` shows it as **used on Windows**. `info --json` and `list --json` contain it as `disk_used_bytes`.

### Give a VM a larger disk

Shut down the guest, open **Settings** and enter a larger **Disk (GiB)**, or use the CLI:

```powershell
.\bluevm.exe set Debian --disk 64
.\bluevm.exe start Debian
```

At the next start, BlueVM extends the guest's root partition, and the guest extends its file system while it boots. `df -h /` then shows the new size. There is nothing to do in the guest, except [in Windows](windows-guests.md#what-works-and-what-differs-from-linux).

- **Supported layouts:** the root has to be on ext4, Btrfs or XFS and has to be the last partition, or be followed only by a swap partition. BlueVM moves that swap partition to the new end of the disk. It keeps its size and UUID. The default installations of Debian, Ubuntu, Fedora, Linux Mint, Arch Linux, openSUSE Tumbleweed, CachyOS and MX Linux fit.
- **Other layouts stay unchanged**, for example with a separate `/home` after the root, or with the root on LVM as in the default installation of AlmaLinux. The disk is larger, but its new space is unused. The manager and `last-error.txt` give the reason. Extend the partitions inside the guest, for example with GParted.
- **A disk cannot shrink**, so choose the size with care. The new space takes nothing on Windows until the guest uses it.
- **With snapshots**, a larger disk starts a new layer. At eight active layers, consolidate first. Snapshots keep their old size. If you restore or clone one, the disk keeps the larger size and the guest is extended again.
- **v0.15 and older refuse to start a VM that has grown while it had snapshots.** They show `disk size mismatch` and leave the disk alone. Do not change the settings of such a VM with them.

[Export](clone-and-back-up.md#back-up-and-move-a-vm) important VMs first. BlueVM writes the changes in an order that survives a crash or power cut at any point, and continues at the next start.

### Give space back to Windows

When a guest deletes files, their space stays allocated on Windows until the guest reports it as unused. Linux does that once a week through `fstrim.timer`, which the supported installers turn on. Windows does it by itself. To do it now, choose **Reclaim space** while the VM runs, or use the CLI:

```powershell
.\bluevm.exe reclaim Debian
```

BlueVM then reports how much space Windows got back. This needs the QEMU guest agent. Fedora Workstation includes it. On Debian, Ubuntu and Pop!_OS, run `sudo apt install qemu-guest-agent` once. Without the agent, run `sudo fstrim -av` in the guest.

Space that a snapshot needs stays allocated until you delete that snapshot. VMs from older versions work without changes. The first time can free several GiB.

## DVD drive

Every installed VM has a DVD drive, for example for drivers, programs or a rescue system. It is usually empty. Choose an ISO under **DVD drive** in **Settings**, while the VM runs or after you have shut it down, or use the CLI:

```powershell
.\bluevm.exe disc insert Debian .\tools.iso
.\bluevm.exe disc eject Debian
.\bluevm.exe start Debian --from-disc
```

- **Change discs while the guest runs.** Windows shows the disc at once. Linux desktops do too, and without a desktop, use `sudo mount /dev/sr0 /mnt`. Ejecting in the guest works as well.
- **If the guest uses the disc**, Windows can refuse to give it back. BlueVM then says so and leaves the disc in. `--force`, or the checkbox in **Settings**, takes it out anyway, and programs get errors. Linux gives up a disc even if it is mounted, so close its files first.
- **Start from the disc once** with **Start from disc** or `--from-disc`, for example to repair a system that does not start. The next start uses the disk again, also after a restart inside the guest. With direct start, this works for the same live systems as [a new VM](linux-guests.md#use-another-linux-iso). With UEFI firmware, it works for each disc that starts with UEFI.
- **BlueVM reads the ISO where it is** and does not copy it. While the VM runs, nothing can change the file. If the file is missing at the next start, the drive is empty and BlueVM says so.
- [Snapshots](suspend-and-snapshots.md#snapshots) do not contain the disc, and a restore leaves the present one in the drive. Clones start with an empty drive.
- A VM that was suspended with v0.23 or older gets the drive when the guest restarts.

## Virtual disk writes

Fresh VMs and independent clones use a sparse RAW system disk. Starting in v0.13, BlueVM gathers guest writes directly into reusable buffers. When the guest submits several writes together, the disk worker combines adjacent ranges and wakes the VM once per batch. Each batch holds up to 32 requests or 1 MiB. Larger requests run individually.

Writes still use Windows file caching. Guest flushes wait for earlier writes across all queues. While an installer ISO is attached, [flushes are deferred](linux-guests.md#ubuntu-installation-speed). On an exclusively opened RAW disk, a successful host flush also covers later flush requests until the next write attempt. A failed flush must be retried. BlueVM always flushes the system disk at shutdown. No configuration or disk conversion is required. VMs with snapshot layers keep their existing VHDX write path.

To inspect disk activity, set `$env:RUST_LOG='bluevm=info,bluevm_vmm::block=debug'` before launching BlueVM. After shutdown, check `runner.log` for request counts, host writes, merges, worker wakeups, queue stalls and total flush time. The system disk has `ro=false`.

## Processors and memory

**VMs created with v0.1 or v0.2 keep one vCPU** until you change it. Shut down the guest, open **Settings**, and choose **Virtual CPUs** and **Memory (MiB)**. The CLI accepts either setting or both together. Omitted values stay unchanged.

```powershell
.\bluevm.exe set Debian --cpus 4
.\bluevm.exe set Debian --cpus 8 --memory 8192
.\bluevm.exe info Debian --json
```

Choose 1–8 vCPUs and 2048–16384 MiB of RAM. BlueVM warns if you select more vCPUs than the logical processors available to BlueVM on the host. You can still save the setting. If WHP rejects a configuration, BlueVM keeps your saved count and reports the error. All 1–8 vCPU configurations run on WHP Local APIC (`xAPIC`) with an emulated 24-pin I/O APIC and MSI-X interrupt delivery.

In the guest, run `nproc` to check the available CPU count and `lscpu -e` to see each core. Multi-CPU guests use one virtual socket with one thread per core. CPU changes take effect at the next start.

## Give memory back to Windows

A running VM takes RAM on Windows, and gives back what its guest does not need. The manager shows how much the VM takes under **Memory**, for example **4096 MiB · 1.9 GiB used on Windows**, and so does `info`. `info --json` and `list --json` contain it as `memory_used_bytes`.

| Guest | By itself | With **Reclaim memory**, or if Windows runs low on RAM |
| --- | --- | --- |
| Linux | Memory that programs have freed, after some seconds | Also most of the memory that caches files |
| Windows | Nothing | Both, while the guest pauses for short moments |

To reclaim memory, choose **Reclaim memory** while the VM runs, or use the CLI. BlueVM then says how much Windows got back.

```powershell
.\bluevm.exe reclaim Debian --memory
```

- **There is nothing to install or to turn on**, also for VMs from older versions. A VM that was suspended with v0.26 or older starts to give memory back once its guest has restarted.
- **The guest keeps a reserve.** A quarter of its RAM, and never less than 512 MiB, stays available to its programs, so part of the cached files stays too. The guest reads the others from its disk when it needs them again.
- **Windows runs low on RAM** when less than 10% is available. One VM after the other then gives memory back, each at most every five minutes, and only until Windows has enough again.
- **Memory that comes back costs time.** If a program in the guest needs memory that Windows has got, this took about 2 seconds per GiB in our tests, instead of 0.15. Linux only gives back what nobody has used for two seconds. Starting the guest, compiling and copying in memory were as fast as with v0.26.
- **The guest still sees all of its RAM**, and Windows still reserves all of it. The Task Manager of the host therefore counts it under **Committed**, and you cannot start more VMs than before.

**Linux guests** need the driver `virtio_balloon` and kernel 5.7 or newer. All [supported installers](../README.md#install-linux) have both, and so do Arch Linux and AlmaLinux. A Debian guest that had used and freed 2 GiB went from 2889 to 849 MiB within 12 seconds. With v0.26, the VM kept all of it until it stopped.

**Windows guests** cannot say which memory is free. BlueVM looks for memory that contains nothing but zeros, because Windows clears what it no longer uses. This takes about 20 seconds. The guest pauses around ten times for 0.1 seconds, and sound has gaps as long. In our tests, a Windows 11 guest with 6 GiB took this much RAM:

| | v0.26 | v0.27, before | After **Reclaim memory** |
| --- | --- | --- | --- |
| After the start | 6.0 GiB | 6.1 GiB | 3.0 GiB |
| After closing a program that had used 2.5 GiB | 6.0 GiB | 5.7 GiB | 3.4 GiB |
| After reading 3 GB of files | 6.0 GiB | 6.0 GiB | 3.8 GiB |

The VM takes more again as Windows uses more.
