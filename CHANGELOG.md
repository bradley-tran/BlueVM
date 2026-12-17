# Revision history of BlueVM

## 0.1.0 -- 2026-12-18

First version:

- BlueVM directly boots Linux with one CPU, a fixed 1280×720 software framebuffer, PS/2 input and virtio-pci block devices. The console scales the display to fit its window.
- Using Windows Hypervisor Platform (WHP) as backend, with OpenVMM's WHP bindings.
- Basic GUI using Iced.
