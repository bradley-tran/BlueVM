# Revision history of BlueVM

## 0.3.0 -- 2026-12-19

- Run Debian with 1–8 vCPUs. New VMs default to two. Existing VMs keep one until edited.
- Choose **Virtual CPUs** in the desktop manager or use `create --cpus`. Change CPU count and RAM together on a stopped VM with `bluevm set Debian --cpus 4 --memory 8192`.
- The CLI and desktop show the configured count and warn when it exceeds the host's available logical processors.
- WHP runs the processors concurrently using local APICs. The boot CPU handles shared devices, and the runner joins all processors before restarting or releasing the disk.

## 0.2.0 -- 2026-12-18

- New VMs use virtio-net and user-mode IPv4 NAT with DHCP and DNS. Existing v0.1 VMs stay offline until enabled.
- Configure networking and saved localhost TCP forwards from the desktop or with `bluevm network`. Change settings while stopped.
- The runner reserves forwarded ports across guest reboots and reports conflicting rules before starting a VM.
- The system disk, installer and network adapter share the legacy virtio PCI transport and checked split queues.

## 0.1.0 -- 2026-12-18

First version:

- BlueVM directly boots Linux with one CPU, a fixed 1280×720 software framebuffer, PS/2 input and virtio-pci block devices. The console scales the display to fit its window.
- Using Windows Hypervisor Platform (WHP) as backend, with OpenVMM's WHP bindings.
- Basic GUI using Iced.
