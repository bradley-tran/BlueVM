# Suspend and snapshots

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
- **Network:** open connections to the internet and through port forwards end. The guest keeps its address, and port forwards work again after the resume. Connections to other VMs of its [network](networking.md#networks-between-vms) continue if the suspend was short.
- **Shared folders:** files that the guest had open are opened again. If Windows has deleted, renamed or replaced such a file in the meantime, the guest gets an I/O error for it.
- **Clock:** BlueVM sets the guest's clock after a resume if the guest runs the QEMU guest agent. Fedora Workstation includes it. On Debian, Ubuntu and Pop!_OS, run `sudo apt install qemu-guest-agent` once. Without the agent, the clock is behind until the guest synchronizes it.
- **DVD drive:** if you have changed the disc in the meantime, the guest notices that after the resume. If its ISO is gone, the drive is empty.
- **Same PC:** a saved state only resumes on the same processor, with the disk exactly as it was. BlueVM refuses anything else and keeps the saved state.

**Resume and shut down suspended VMs before you install another version of BlueVM.** v0.14 and older ignore the saved memory and boot the VM normally. v0.15 then refuses the outdated state, and you have to discard it. v0.16 and newer refuse a state from v0.15 and keep it, so you can still resume it with v0.15. v0.27 resumes VMs that were suspended with v0.16 or newer. Do not resume a VM with an older version than the one that suspended it.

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

## Snapshots

Use a snapshot to undo changes to an installed system. Boot the installed disk once so BlueVM can recognize it. Then open **Snapshots** in the manager, enter a name and choose **Create snapshot**. This works in every state of the VM:

| The VM is | The snapshot contains |
| --- | --- |
| Running or suspended | The disk and the memory, with all open programs. |
| Stopped | The disk only. |

**A running guest pauses while BlueVM saves its memory.** How long depends on the drive and on how much memory the guest uses. With 1.4 GB, a busy guest paused for 1.5 to 1.7 seconds on one SSD, and for 4 to 18 seconds on a slower one that was almost full. It then continues where it was, and its network connections stay open. Up to v0.26, the VM took its whole RAM on Windows after the first snapshot. Now it takes no more than before. If the snapshot fails, for example because the drive is full, the guest continues without it.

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
- **The disk keeps its present [size](disk-and-memory.md#give-a-vm-a-larger-disk)** if it has grown since the snapshot.
- **Network and clock** behave as after a [resume](#suspend-and-resume). Connections from the time of the snapshot are closed, and the guest agent corrects the clock.
- **Random numbers:** the guest does not notice that it was restored. If you restore the same snapshot twice, both runs start with the same random state. Do not create keys or passwords right after a restore. Restart the guest first.
- **If the memory cannot be used**, for example with another processor, the disk still works. Restore the snapshot, then choose **Discard saved state** and start the VM. It boots as after a power cut.

Use names or UUIDs. Snapshot names must be unique per VM, ignoring case. Both restore and deletion prompt for confirmation. Supply `--yes` to skip the prompt, which is required with `--json`. Restore still keeps the current state with `--yes`. With `--json`, `restore` returns the ID of the automatic snapshot in `kept.id` and the state of the VM in `state`. `list` returns the size of the saved memory in `memory_bytes`, or `null` for a disk-only snapshot.

### Storage and recovery

BlueVM freezes `disk.raw` as the base and stores changes in copy-on-write layers. Each snapshot starts a new layer. Restoring starts a fresh branch above the chosen snapshot. Deleting a snapshot frees only layers no longer needed by the VM or any other snapshot. Deleting the VM removes all its snapshots. Deleting the last snapshot keeps the VM in version 2.

At eight active layers, choose **Consolidate** or run `bluevm snapshot compact Debian` before saving another snapshot. This combines the active changes into one layer and keeps all snapshots. Allow up to the virtual disk capacity plus metadata in free space for the new layer. The VM has to be stopped or suspended until it finishes.

**Snapshots with memory** also have a file `memory-*.state`, which takes up to the size of the VM's RAM. It holds the guest's memory, which can include passwords and keys, and stays until you delete the snapshot. BlueVM encrypts it, and only your Windows account on this PC can open it. **Files from v0.19 to v0.22 are not encrypted** and stay so until you delete them. The manager and `snapshot list` show which ones they are, and `--json` has them in `memory_encrypted`.

**A snapshot is no backup.** It cannot protect against loss of the host drive, so [export the VM](clone-and-back-up.md#back-up-and-move-a-vm) to another one. A copy of the VM's folder does not replace this: on another PC or after a new installation of Windows, BlueVM can open neither saved memory nor the TPM in it. The layers depend on their parents and BlueVM metadata. Never mount, rename or edit them separately.

If an operation is interrupted, reopen the library and check `snapshot list`. BlueVM uses the last published configuration. If a layer is missing or invalid, preserve the directory and import your latest export. BlueVM refuses to boot an incomplete active chain. An interrupted operation can leave an extra file. BlueVM refuses VM deletion if it finds unexpected files.
