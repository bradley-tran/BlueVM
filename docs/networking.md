# Networking

New VMs use **NAT** from the first live boot. **VMs created with v0.1 stay offline** until you enable NAT. You can also select the mode with `--network` during CLI creation.

| Mode | The guest reaches | Port forwards |
| --- | --- | --- |
| **NAT** | The internet, your LAN and the VMs of its network, if it is in one | Yes |
| **Private** | Only the VMs of its [network](#networks-between-vms) | Yes |
| **Off** | Nothing. The VM has no network adapter. | Saved, but disabled |

Shut down the VM before you change the mode or its network.

A VM that is in no network is alone behind its NAT. DHCP assigns `10.0.2.2/24` with gateway `10.0.2.1`. [OpenVMM Consomme](https://openvmm.dev/guide/reference/backends/consomme.html) uses Windows sockets for outbound IPv4 traffic and provides DNS. No additional network driver or virtual switch is required. Guests can reach LAN services accessible through the host. Choose **Private** or **Off** for workloads that should not.

## Connect from Windows over SSH

1. In **New VM** or **Settings**, choose **NAT** and **Add port forward**. Leave the protocol at **TCP** and enter host port `2222` and guest port `22`. Save, and start the VM if it is not running.
2. In the installed guest, turn on the SSH server. On Debian or Ubuntu, run `sudo apt update`, then `sudo apt install openssh-server`, and check it with `systemctl status ssh`. On Fedora, run `sudo systemctl enable --now sshd`.
3. From Windows, run `ssh -p 2222 username@127.0.0.1` with your guest login name.

## Port forwards

You can add and remove forwards while the VM runs or after you have shut it down, but not while it is suspended. Use **Settings** in the manager or the CLI. A forward is for TCP unless it ends in `/udp`:

```powershell
.\bluevm.exe forward add Debian 8080:80
.\bluevm.exe forward add Debian 5300:53/udp
.\bluevm.exe forward list Debian
.\bluevm.exe forward remove Debian 8080:80
```

`create` and `network` accept repeated `--forward [lan:]HOST:GUEST[/udp]` options. Supplying rules replaces the entire list. Changing the mode alone preserves the list.

```powershell
.\bluevm.exe network Debian nat --forward 2222:22 --forward 8080:80
.\bluevm.exe info Debian --json
.\bluevm.exe network Debian off
.\bluevm.exe network Debian nat
.\bluevm.exe network Debian nat --clear-forwards
```

Unless you [open a forward for the LAN](#open-a-forward-for-the-lan), it listens only on Windows IPv4 loopback (`127.0.0.1`). Other local processes can connect, so use authentication on guest services. Ports must be 1–65535, with unique host ports and unique guest ports per VM and protocol. Choose different host ports for concurrently running VMs. If a port is busy, the VM does not start, or a running VM keeps its current settings. The error names the rule to change. The runner keeps its ports across guest restarts and releases them on exit.

- **Removing a TCP forward stops new connections only.** Open connections continue until they end. Until then, Windows may not let another program use the host port.
- **The guest cannot reach `127.0.0.1` of Windows.** It can only answer the programs that connect to it. v0.24.0 and older [did not enforce that](../CHANGELOG.md#0241----2026-12-26).
- **UDP packets can carry up to 1,472 bytes.** BlueVM drops larger ones.
- **With UDP, the Windows program has to send first.** The guest can then answer it until five minutes after its last packet.

### Open a forward for the LAN

By default, only programs on your PC can use a forward. To let your phone or another PC reach a server in the guest, check **Open for LAN** beside the forward in **Settings**, or write `lan:` in front of the ports:

```powershell
.\bluevm.exe forward add Debian lan:8080:80
```

Other devices then connect to the address of your PC, for example `http://192.168.1.20:8080`. Run `ipconfig` to see this address. `127.0.0.1` still works on the PC itself.

- **Everyone in your network can connect**, also in a hotel or café. Use this only for services that ask for a password or show nothing private. To close the forward for others, clear the checkbox, or add it again without `lan:`.
- **Windows Firewall has to allow it.** Windows can ask when the first such forward opens. If you refuse or miss the question, other devices cannot connect. Then allow `bluevm-runner.exe` under **Windows Security → Firewall & network protection → Allow an app through firewall**.
- **You can change this while the VM runs.** Open TCP connections continue. Whoever is connected stays connected, also after you close the forward for others.
- **The guest sees the real address of the other device**, for example in the log of a web server. Programs on your PC that use `127.0.0.1` appear as `10.0.2.254`.
- **It needs the mode NAT.** A **Private** VM has no contact to your LAN, so BlueVM refuses the combination.
- **An exported VM loses this setting.** After an import, its forwards only work on the PC itself.
- **v0.27 and older ignore it** and open such a forward for your PC only.

## Networks between VMs

VMs that are in the same network reach each other. Enter a name under **VM network** in **New VM** or **Settings**, or use `--join`. There is nothing to create first: all VMs with the same name are together, and upper and lower case do not matter.

```powershell
.\bluevm.exe network Web nat --join lab
.\bluevm.exe network Db private --join lab
.\bluevm.exe info Web
.\bluevm.exe network Web nat --leave
```

In this example, *Web* has internet access and *Db* does not. They reach each other on all ports, with TCP, UDP and ping. `create` and `clone` accept `--join` too.

- **Names:** the guests find each other by the name of the VM and `.internal`, here `web.internal` and `db.internal`. In our tests, plain `web` also worked in Debian, Ubuntu, Fedora and Windows 11. Special characters become dashes, so *Web Server 2* is `web-server-2.internal`. If this name is taken or nothing remains of it, the VM is called `vm-` and the last number of its address. Renaming a VM changes its name for the others at once.
- **Addresses:** each VM has a fixed address between `10.0.2.10` and `10.0.2.99` while it is in the network. **Settings** and `bluevm info` show the name and address of the VM and of all others that it reaches.
- **Windows guests block ping and file sharing at first**, because Windows treats a new network as public. To allow both, open PowerShell as administrator in the guest and run `Enable-NetFirewallRule -Group "@FirewallAPI.dll,-28502"`. Changing the network to **Private network** in the guest's settings works too, but in the mode **Private**, Windows forgets that with each restart.
- **Private keeps the guest away from everything else.** It reaches neither the internet nor your LAN nor Windows. Names other than `.internal` fail at once, without a question to a DNS server. Programs on Windows still reach the guest through [port forwards](#port-forwards). Another VM of the network that has NAT can pass on data if you set up a program for it there, such as a proxy. [Shared folders](clipboard-and-files.md#shared-folders) and the clipboard are separate settings, so turn them off too if the guest should be isolated.
- **Snapshots:** a snapshot with memory brings back the network and address from its time. No other VM gets this address while the snapshot exists.
- **Clones have the same host name in the guest**, and the same keys and accounts. `.internal` names stay different, but some services, such as file sharing between Windows guests, need different host names too.
- **A VM cannot act for another address.** BlueVM drops packets with a foreign MAC or IP address, so a VM cannot be the router or firewall of others, or run containers with addresses of their own in the network.
- A VM can be in one network, and a network holds up to 90 VMs. It carries IPv4 only, and does not go beyond this PC, your Windows account and your library.
- **Speed:** in our test, two Debian guests exchanged 2.6 Gbit/s over one connection.
- **v0.24 shows a note instead of a VM that is or was in a network**, if a snapshot still remembers it. It works with all others.
