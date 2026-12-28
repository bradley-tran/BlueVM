# 3D acceleration: study for a later version

**Recommendation: not yet.** As of December 2026, nothing rules out 3D acceleration in BlueVM. But every option today would cost users the reliable suspend at sign-out, and it would pass input from the guest to a large C or C++ library on Windows. The next step should be a prototype outside this repository, with [gfxstream](https://github.com/google/gfxstream) and a fixed time limit. [Going ahead](#what-would-change-the-answer) should depend on what that prototype shows.

## What 3D would improve

Since v0.17, the console shows every frame that the guest delivers, up to 60 per second. The guest draws these frames on its own CPUs, and that is now the limit. In our measurements, Ubuntu's GNOME drew a scrolling page at 30 to 56 frames per second at 1280×720. Larger screens, video, games and 3D applications ask for more.

With 3D acceleration, the guest passes its drawing commands to the host's GPU. Linux guests can do this in three ways:

| | VirGL | Venus | gfxstream |
| --- | --- | --- | --- |
| Passes on | OpenGL | Vulkan | Vulkan (OpenGL only for Android) |
| Host library | virglrenderer, C, MIT | virglrenderer, C, MIT | gfxstream, C++, Apache 2.0 |
| OpenGL in the guest | Directly | Through Mesa's Zink | Through Mesa's Zink |

Desktops such as GNOME and Plasma draw with OpenGL, so they need VirGL or Zink.

## Findings

### Do they run on a Windows host?

- **gfxstream: yes.** The project [documents a Windows build](https://github.com/google/gfxstream#windows) with Visual Studio and Clang and builds it in its own CI. It needs a Vulkan driver on the host. **We built it and started it** on an integrated AMD GPU. From a small Rust program, the library offered its Vulkan interface and created a context for a guest. We have not run it with a real guest.
- **virglrenderer: only as a fork.** [MSYS2 packages virglrenderer 1.3.0](https://packages.msys2.org/base/mingw-w64-virglrenderer) for Windows, but its build does not turn on Venus. [WINQ-EMU](https://github.com/cmspam/winq-emu), an alpha version of QEMU for Windows, runs Venus and VirGL on WHP. It relies on [its own patches](https://github.com/cmspam/winq-emu-virglrenderer) for Windows memory handles, threads and crashes in host drivers. BlueVM would have to maintain such patches. We read the documentation but did not run this software.

### Do they fit BlueVM's build?

BlueVM ships three executables with a static MSVC runtime. gfxstream fits: we built it with the same static runtime as an 8.6 MB DLL that needs only libraries from Windows, and called its C interface from Rust. The virglrenderer fork needs MinGW, a second toolchain, and BlueVM would have to ship its DLL. VirGL also needs OpenGL on the host. BlueVM [stopped using OpenGL](../CHANGELOG.md#0150----2026-12-24) in the console because its hidden window held up signing out of Windows, although WINQ-EMU avoids native OpenGL with ANGLE.

### Do the guests have the drivers?

Yes. All three verified guests include the drivers for VirGL, Venus and gfxstream in their standard Mesa packages:

| Guest | Mesa |
| --- | --- |
| Debian 13.8 | 25.0.7, on the installer image |
| Ubuntu 26.04.1 | 26.0.8, on the installer image |
| Fedora 45 | 26.3.3, in the current package source |

It is open whether a desktop uses them without help. In [a report from 2024](https://www.mail-archive.com/mesa-dev@lists.freedesktop.org/msg224801.html), Mesa chose its VirGL driver in a guest that only offered gfxstream. Forcing Zink failed there as well. The [instructions for gfxstream](https://crates.io/crates/rutabaga_gfx) set environment variables to select Zink. BlueVM would have to do the same from outside, because its guests need nothing installed.

### Can the guest use the GPU's memory?

**Yes, we tested it.** Venus and gfxstream need this. A small program allocated memory through Vulkan, mapped it into a WHP guest, and let the guest read and write it. It worked for all 12 memory types that the CPU can access, with 64 KiB and 16 KiB allocations.

It also worked when **another process** owned the memory, through [`WHvMapGpaRange2`](https://learn.microsoft.com/en-us/virtualization/api/hypervisor-platform/funcs/whvmapgparange2). The 3D library can therefore run in a process of its own. We only tested one integrated AMD GPU. NVIDIA and Intel are open.

### What about security?

The library would process commands that the guest controls completely. Four vulnerabilities in virglrenderer became public in November and December 2026. Red Hat rates all of them as important:

| Vulnerability | A guest can | Would affect BlueVM |
| --- | --- | --- |
| [CVE-2026-130505](https://access.redhat.com/security/cve/CVE-2026-130505) | Read and write host memory through Venus | With Venus |
| [CVE-2026-130506](https://access.redhat.com/security/cve/CVE-2026-130506) | Write host memory through shaders | With VirGL |
| [CVE-2026-130507](https://access.redhat.com/security/cve/CVE-2026-130507) | Read and write host memory through GBM buffers | No, GBM is a Linux interface |
| [CVE-2026-147193](https://access.redhat.com/security/cve/CVE-2026-147193) | Overflow the stack through video decoding | Only with this optional feature |

On 24 December 2026, [Debian's tracker](https://security-tracker.debian.org/tracker/source-package/virglrenderer) had no fixed version for any of them. We did not look for vulnerabilities in gfxstream, so this is not a point in its favor.

Behind the library is the host's GPU driver, which also receives input from the guest. BlueVM's own devices are written in Rust and [have not been audited for hostile guests](../README.md#limits-and-troubleshooting) either, but memory errors like these are much less likely there. 3D would need a separate process with few permissions, a setting that is off by default, and quick updates after each vulnerability.

### What happens to suspend and resume?

**This is the main obstacle.** BlueVM saves the complete state of every device. With 3D, part of the state is in the host's GPU driver.

- **virglrenderer**: we found no way to save it, and QEMU [refuses to migrate](https://raw.githubusercontent.com/qemu/qemu/master/hw/display/virtio-gpu-base.c) a VM with VirGL.
- **gfxstream** can save Vulkan state by [recording the calls and repeating them](https://github.com/google/gfxstream/blob/main/docs/snapshot.md). It was built for the Android Emulator and has gaps. The Windows build above leaves out the functions for virtual machine monitors, and our attempt to save returned an error. Only the Android build turns them on. Images with multisampling lose their content, some calls make the emulator skip the snapshot, and some errors end the process. We do not know how it copes with a Linux desktop.

If a VM with 3D cannot be suspended, it loses power when the user signs out, as all VMs did before v0.15. Two ways around this are worth trying:

1. Remove the 3D device's contexts before the suspend. The guest's kernel and applications would have to cope with losing them, and we do not know which desktops can.
2. Shut down VMs with 3D at sign-out instead of suspending them. Windows may not wait long enough.

## What BlueVM would need

The current device handles 2D only and completes every command immediately. 3D with gfxstream would need:

- About 15 more `virtio-gpu` commands, for contexts, command streams and shared memory objects.
- Completion of commands in the background when the GPU has finished, with interrupts at that point.
- A large memory window on the PCI device. Today, each device has 4 KiB. Its mappings would change while the VM runs.
- A separate, restricted process for the library, with access to the guest's memory.
- A way to bring finished images to the console. Copying them through main memory fits the current code. Sharing the texture is faster, but depends on the graphics API.
- Settings, tests on GPUs from several manufacturers, and a fallback if the driver fails.

## What would change the answer

Build a prototype outside this repository, with gfxstream in a process of its own, Debian and Ubuntu as guests, and images copied through main memory. Stop at the first condition that has no workaround. Plan 3D for a version if **all** of these hold:

1. GNOME and Xfce start with 3D acceleration, with nothing installed in the guest.
2. GNOME scrolls a page at 1920×1080 at close to 60 frames per second and uses clearly less CPU time than today.
3. A VM with a running desktop can be suspended and resumed 20 times in a row, or there is another way to keep its work at sign-out.
4. If the library crashes, the VM continues or stops in an orderly way, and Windows and other VMs are not affected.
5. It works on GPUs from AMD, Intel and NVIDIA.

If condition 1 fails, repeat it with Venus and VirGL from virglrenderer. If condition 3 fails, 3D could still become an option for single VMs that is off by default and says clearly that such a VM cannot be suspended.

Until then, drawing in the guest can become faster in simpler ways. Moving BlueVM's copies of each frame off the guest's CPU would give back [about 6 ms per full HD frame](development.md#measuring-frame-delivery).
