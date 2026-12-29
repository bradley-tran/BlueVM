# Run commands in a guest

`bluevm exec` runs a command in a running guest, prints what it wrote and returns its exit code. This works without SSH and without anybody logged in, so it suits scripts on Windows:

```powershell
.\bluevm.exe exec Debian -- systemctl status ssh
.\bluevm.exe exec Debian -- sh -c "df -h | tail -1"
.\bluevm.exe exec Win11 -- powershell -NoProfile -c "Get-Service | Select-Object -First 5"
.\bluevm.exe exec Debian --json -- uname -r
```

Write `--` before the command. What follows goes to the guest as it is.

**The guest needs the QEMU guest agent.** Fedora Workstation includes it, and BlueVM installs it in Windows guests. On Debian, Ubuntu and Pop!_OS, run `sudo apt install qemu-guest-agent` once.

## What to know

- **Commands run with full rights**, as `root` in Linux and as `SYSTEM` in Windows. Every program under your Windows account can use this for your running VMs. To work as another user in Linux, run `exec Debian -- runuser -u me -- <command>`.
- **No shell takes part unless you name one.** Pipes, `*` and `$HOME` need `sh -c "…"`, and `dir` or `echo` in Windows need `cmd /c …`.
- **The environment is that of a service.** Commands start in `/`, often without `HOME` and the settings of your login. They cannot show windows on the desktop.
- **There is no input, and the output arrives when the command has ended.** For anything interactive, use [SSH](networking.md#connect-from-windows-over-ssh).
- **The output can have up to 16 MiB each for normal output and errors.** BlueVM says if it was longer. **Windows guests can only pass on about 380 KB.** If it is more, the output and exit code can get lost, and BlueVM says so. Write to a file there and [copy it](clipboard-and-files.md#copy-files-from-the-guest).
- **Ctrl+C ends the command in the guest**, together with the programs that it started. If it does not react within 5 seconds, BlueVM forces it. If you close the terminal instead, the command goes on.
- **Do not put passwords into a command.** The guest agent writes each command to the log of the guest.
- Up to 32 commands can run at once in a VM.

## Exit codes

| Code | Meaning |
| --- | --- |
| 255 | BlueVM could not run the command, for example because the VM is off. The reason is on stderr. |
| 127 | The program does not exist (Linux). In Windows, this is 255. |
| 128 + n | Signal n ended the command (Linux), for example 143 after Ctrl+C |
| Others | The exit code of the command |

`--json` prints `exit_code`, `stdout`, `stderr` and `truncated`. Bytes that are not UTF-8 are replaced there, but not in the normal output.

## Fedora, AlmaLinux and their relatives

**Fedora:** SELinux lets the guest agent do very little. Many commands end with `Permission denied` or `Access denied`, also as `root`. Use SSH there. Or lift the limits for the agent, which leaves SELinux on for everything else:

```bash
sudo semanage permissive -a virt_qemu_ga_t
```

`sudo semanage permissive -d virt_qemu_ga_t` takes that back.

**AlmaLinux and other relatives of Red Hat Enterprise Linux** turn off commands and files in the agent. The setting is in `/etc/sysconfig/qemu-ga` in the guest. This was not tested with AlmaLinux itself.

## Git Bash

Git Bash rewrites arguments that look like paths of Linux, so `/etc/hostname` arrives as a path on your PC. Turn that off for the command:

```bash
MSYS_NO_PATHCONV=1 ./bluevm.exe exec Debian -- cat /etc/hostname
```
