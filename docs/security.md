# Security

## TPM and Secure Boot

VMs with UEFI firmware can have both, like a PC. They are on for new Windows VMs and off for new Linux VMs. Choose them under **Firmware** in **New VM**, or later in **Settings** while the VM is stopped. Or use the CLI:

```powershell
.\bluevm.exe create Fedora --iso .\Fedora-Workstation-Live-45-1.4.x86_64.iso --firmware uefi --tpm on --secure-boot on
.\bluevm.exe set Win11 --tpm on --secure-boot on
```

- **TPM 2.0:** keeps keys for the guest, for example the one that unlocks an encrypted disk without a password. It has its own file beside the disk, which only your Windows account on this PC can open. Snapshots and clones have their own copy.
- **Secure Boot:** the firmware only starts what Microsoft has signed. Debian, Ubuntu, Fedora and Windows are signed. Arch Linux, CachyOS and Pop!_OS are not, and stop with **Access Denied**. The firmware's own menu can change the setting too. BlueVM shows what is true after the VM has stopped.
- **Turning the TPM off deletes its keys.** The CLI asks first, and `--yes` skips the question. A guest that unlocks its disk with the TPM then needs its recovery key or password.
- **If BlueVM cannot open the TPM**, for example because someone copied the VM's folder to another PC, the VM does not start and says why. [Export the VM](clone-and-back-up.md#back-up-and-move-a-vm) instead, which takes the TPM along. Or turn the TPM off and on again to give it an empty one.

What they do not protect against:

- **An administrator of the guest can change the Secure Boot keys.** On a PC, a protected mode of the processor prevents that. Windows Hypervisor Platform does not have it.
- **Nobody can check from outside that the TPM is real.** It has no certificate of a manufacturer, so remote attestation fails.
- **Restoring a snapshot also takes the TPM back**, including its counters against guessed passwords.
- **Programs under your Windows account** can open the files of your VMs and read the memory of a running one. They can also [run commands](commands.md) in it.

**v0.22 and older stop listing the whole library once it contains a VM with a TPM or Secure Boot.** From v0.23 on, BlueVM lists a VM that it cannot read with a note instead, and the others keep working.

## Disk encryption

The guest can encrypt its own disk. Saved memory then contains the key, so BlueVM [encrypts that as well](suspend-and-snapshots.md#suspend-and-resume).

| Guest | How to encrypt |
| --- | --- |
| Ubuntu, Fedora, Pop!_OS | Choose encryption in the installer. Works with both kinds of firmware. |
| Debian | With direct start, use the network installer and its guided partitioning with encrypted LVM. It then fills the disk with random data, which takes its whole capacity on Windows. **Cancel** skips that. The installer on the live desktop also encrypts `/boot`, so it needs UEFI firmware. Its boot loader then takes about 25 seconds to check the password. |
| Windows 11 | See [BitLocker](windows-guests.md#bitlocker). |

- **The password:** type it in the console at each start. Some systems, such as Ubuntu 26.04, Debian and Pop!_OS, ask before they can use the **Virtio GPU** display. The console then shows the question itself, or a hint if it does not know the question. The guest cannot show what you type.
- **Without a password:** in a VM with a TPM and UEFI firmware, Linux can unlock its disk by itself, for example with `systemd-cryptenroll`.
- **A larger disk:** BlueVM cannot enlarge an encrypted root. Use the tools of the guest.
- **BlueVM does not encrypt the virtual disk itself.** Without encryption in the guest, `disk.raw` and the layers are readable like any other file.
