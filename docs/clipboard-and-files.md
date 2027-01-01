# Clipboard and files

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
- **Fedora Workstation 45** also ships `spice-vdagent`. It starts when you log in.
- **Windows** gets the agent at the first login.
- **Debian 13.8.0 Xfce** requires installing the standard package once inside the guest: `sudo apt update && sudo apt install spice-vdagent`. `systemd`/`udev` starts `spice-vdagentd` automatically when `/dev/virtio-ports/com.redhat.spice.0` is present.
- **FreeBSD / GhostBSD** have no native `spice-vdagent` package. Use **Paste** (`Right Ctrl + V`) in the console toolbar for instant host-to-guest text pasting, or click **Set up clipboard** in the console toolbar to run `fetch -qo - http://10.0.2.1/bsd | sudo sh` (on FreeBSD without `sudo`, `su root -c 'fetch -qo - http://10.0.2.1/bsd | sh'`), which installs BlueVM's zero-dependency X11 VDAgent bridge directly from the NAT gateway with no ISO required.
- Text line endings normalize automatically between Windows (`CRLF`) and Linux (`LF`). Images convert between Linux `PNG`/`BMP` and Windows registered `PNG`, `CF_DIB`, and `CF_DIBV5`, with a 16 MiB payload limit. Only the standard `CLIPBOARD` selection is synced; X11 `PRIMARY` / `SECONDARY` mouse-highlight selections are ignored.
- Clipboard sync automatically pauses whenever the console window is closed and resumes when reopened. Use **Clipboard** / **Clipboard paused** in the console toolbar or press **Right Ctrl + B** to pause or resume sync live; the pause state persists across console close/reopen and guest reboots within a VM session.
- Choosing **Off** removes the clipboard port from the guest. The `virtio-serial` device stays, because it also connects the [guest agent](suspend-and-snapshots.md#suspend-and-resume).

## Copy files into the guest

Drag files from Explorer onto the console, or use the CLI:

```powershell
.\bluevm.exe copy Debian .\report.pdf .\photo.jpg
```

The console shows the progress and has a button to cancel. In the CLI, press **Ctrl+C**. Drop more files at any time, they follow the others.

- **The guest needs the same agent as for the [clipboard](#shared-clipboard)**, and somebody has to be logged in to its desktop. The setting **Clipboard sharing** has to be **Bidirectional** or **Host to guest**. Pausing the clipboard does not stop files.
- **The guest decides where files go:** Windows and Xfce put them on the desktop, GNOME and KDE in **Downloads**. A file whose name exists gets a number, so nothing is overwritten.
- **Unlock the screen of a Linux guest first.** Windows also takes files while it is locked.
- A canceled copy leaves no incomplete file in the guest. The same applies if you suspend the VM or restore a snapshot during the copy. **An incomplete file can remain if the guest restarts or loses power**, so delete it and copy again. Taking a snapshot does not interrupt a copy.
- **For whole folders, or files that both sides change, use [shared folders](#shared-folders).**
- **Speed:** in our test, a file of 5 GiB took 110 seconds into Debian and 85 seconds into Windows 11.

## Copy files from the guest

Choose **Copy from guest** on the page of a running VM, or use the CLI. Write the name of the VM, a colon and the whole path in the guest. The last argument is a folder on your PC that exists:

```powershell
.\bluevm.exe copy Debian:/home/me/report.pdf .
.\bluevm.exe copy Debian:/home/me/photos Debian:/etc/hosts D:\Backup
.\bluevm.exe copy Win11:C:\Users\me\Documents D:\Backup
```

- **The guest needs the QEMU guest agent.** Fedora Workstation includes it, and BlueVM installs it in Windows guests. On Debian, Ubuntu and Pop!_OS, run `sudo apt install qemu-guest-agent` once. Nobody has to be logged in, and the setting **Clipboard sharing** does not matter.
- **The agent works as `root` or `SYSTEM`.** So it also reads the files of other users, and `~` has no meaning.
- **Folders** arrive with everything in them. Links, devices and pipes inside are left out, and BlueVM says how many. If you name a link itself, you get what it points to.
- **Nothing on your PC is replaced.** A name that exists gets a number. This includes names that only differ in upper and lower case, such as `Makefile` and `makefile`. Characters that Windows does not allow in names become `_`.
- **If single files fail**, for example because a program in Windows has them open, BlueVM copies the others and lists what is missing.
- A file keeps its time of change, but not its owner or permissions.
- **Canceling leaves no incomplete file.** The same applies if you suspend or restart the VM during the copy. Files that are already complete stay. Taking a snapshot does not interrupt a copy.
- **Fedora:** SELinux first keeps the agent away from most files, including `/home`. BlueVM shows the command that allows it to read them: `sudo setsebool -P virt_qemu_ga_read_nonsecurity_files on`. Some files, such as `/etc/shadow`, stay closed.
- **AlmaLinux and other relatives of Red Hat Enterprise Linux** turn this off in `/etc/sysconfig/qemu-ga`. Use a shared folder or `scp` there.
- **Speed:** in our test, a file of 5 GiB took 113 seconds out of Debian and 81 seconds out of Windows 11. 10,000 small files took 22 and 57 seconds.

## Shared folders

Share Windows directories with a guest using an aggregate `virtio-fs` PCI device (`1af4:105a`, mount tag `bluevm`). **VMs created with v0.1–v0.6 start with no shared folders** until you add them. You can add, change and remove folders while the VM runs or after you have shut it down, but not while it is suspended.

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

- BlueVM passes `systemd.mount-extra=bluevm:/mnt/shared:virtiofs:defaults,nofail` to every guest, so the share root mounts automatically at `/mnt/shared` without editing `/etc/fstab`. With [UEFI firmware](linux-guests.md#uefi-firmware), it passes the same as the systemd credential `fstab.extra`. Each folder appears at `/mnt/shared/<name>`. Without shared folders, `/mnt/shared` is empty.
- **Windows guests** need [WinFsp](https://winfsp.dev) and show the folders on a drive of their own.
- **In a running guest, changes take effect at once.** An open file manager may only show them after a refresh. If you remove a folder or choose another Windows path for it, programs with open files there get the error `Stale file handle`. If you make a folder read-only, programs can no longer write to files that they had open. Close files in the guest first, so that nothing unsaved is lost.
- A VM that was suspended with v0.17 or older while it had no shared folders gets its first one after the guest restarts.
- **A guest without systemd**, for example Void or Alpine, does not mount the folders by itself. Neither does the live session of MX Linux. Run `sudo mkdir -p /mnt/shared && sudo mount -t virtiofs bluevm /mnt/shared`. To repeat that at every start, add the line `bluevm /mnt/shared virtiofs defaults,nofail 0 0` to `/etc/fstab`.
- Read-only folders strip write permission bits and reject writes with `EROFS` on the host, including writes attempted as `root`.
- Host symlinks and NTFS junctions are exposed as symbolic links and are never traversed outside the anchored share directory on Windows. Sharing a VM's own storage directory is disallowed, and a writable share cannot be an ancestor of the VM's storage directory.
- Removing a share only removes the VM mapping; host files are never deleted. If a configured Windows folder is moved or deleted while the VM is stopped, `list` and the manager still open cleanly, while starting the VM reports which folder is missing.
