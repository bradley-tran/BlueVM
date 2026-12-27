# Clone and back up

## Clone a VM

Boot the installed system once so BlueVM recognizes it, then shut down the guest. Choose **Clone VM** in the manager to copy its current disk, or open **Snapshots** and choose **Clone** beside a snapshot. A clone gets the disk of a snapshot, but not its memory. Pick a unique name, adjust the settings and choose **Clone VM**. The new VM starts out stopped.

```powershell
.\bluevm.exe clone Debian Debian-Dev
.\bluevm.exe clone Debian Debian-Test --snapshot clean-install
.\bluevm.exe clone Ubuntu Ubuntu-Lab --cpus 4 --memory 8192 --network off
.\bluevm.exe clone Debian Debian-Copy --clipboard off --json
```

Use a name or UUID for the source and snapshot. The clone inherits the source's **current settings**, even when copying an older snapshot. Override them with `--cpus`, `--memory`, `--display`, `--resolution`, `--audio`, `--microphone`, `--clipboard`, `--network` and `--join` using the same values as `create`. The installer profile and disk capacity stay the same. You can clone and boot without the ISO.

The clone gets its own VM ID, virtual MAC address and independent sparse RAW disk with no snapshot history. You can delete either VM without affecting the other. BlueVM clears shared folders and port forwards. Add them separately after cloning. The clone stays in the [network](networking.md#networks-between-vms) of its source and gets a free address there. Choose another network with `--join`, or take the clone out afterwards with `network Debian-Dev nat --leave`.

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
| UEFI settings and the TPM | [Shared folders](clipboard-and-files.md#shared-folders) and the disc in the [DVD drive](disk-and-memory.md#dvd-drive), because they are paths on your PC |
| Hardware settings, port forwards and the name of the [VM network](networking.md#networks-between-vms) | |

- **The password encrypts the file.** Everything in it is unreadable without the password, also the name of the VM. **Nobody can recover a lost password.** For scripts, `--password-stdin` reads it from the first line of the standard input.
- **Without a password**, everybody who has the file can read the VM's disk. Choose **Export without a password** or `--no-password`. This is not possible if the VM or one of its snapshots has a TPM.
- **Check a backup** with **Check file** or `--check`. This reads the whole file and finds any damage, but creates nothing. An import checks the same.
- **The VM keeps its hardware ID and network address** if the library does not have it yet. Windows then sees the same PC. If the VM still exists, the import gets new ones, and both can run at the same time. As with a [clone](#clone-a-vm), the guests then have the same host name, accounts and keys. In a [VM network](networking.md#networks-between-vms), the import gets another address if its own is taken.
- **BitLocker** and other encryption that uses the TPM keep working without the recovery key. Keep that key anyway.
- **To export only the present disk**, without snapshots, clone the VM and export the clone.
- **The file holds what the disk file holds**, which can include files that the guest has deleted. Run [**Reclaim space**](disk-and-memory.md#give-space-back-to-windows) first to leave them out.
- **Size:** BlueVM compresses the data. In our test, a Debian VM with 10.3 GiB became a file of 4.1 GiB. Disks that the guest encrypts hardly shrink: Windows with BitLocker took 21 GiB, almost as much as in the library. A drive with FAT32 cannot hold files of 4 GiB or more, so use NTFS or exFAT.
- **Each export is complete.** BlueVM does not add to an earlier file, and only replaces one with `--force`, once the new file is finished.
- **Older versions:** v0.23 cannot import. It shows a note instead of an imported VM that has snapshots and a new hardware ID, and works with all others.
