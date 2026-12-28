# Display and sound

## Display and input

New VMs use the modern **`virtio-gpu` 2D** display adapter (`1af4:1050`) by default. Linux guests use DRM/KMS with dynamic resizing, flush-driven updates up to 60 fps, and a hardware cursor overlay. In Windows guests, the adapter starts as a plain framebuffer and changes to the same mode when the driver loads. **VMs created with v0.1–v0.8 keep the Software framebuffer** until you switch them. Choose **Display → Display adapter** and **Initial resolution** (or **Guest resolution** in framebuffer mode) in **New VM** or **Settings**. Changes require a stopped VM and take effect at the next start.

BlueVM supports 1280×720, 1600×900 and 1920×1080 as initial or fixed resolutions, defaulting to 1280×720. In **Virtio GPU** mode, the guest starts at the selected resolution. When you open or reconnect the console, each guest pixel occupies one physical screen pixel, even with Windows display scaling above 100%. The toolbar takes up additional space. If the console would be too large for the host display, BlueVM scales down the view while keeping the guest resolution.

With **Auto-resize** enabled, BlueVM requests a matching guest resolution shortly after you resize the window, move it to a monitor with different scaling or toggle fullscreen. The request uses the available physical pixels, aligned to 8×2 pixels within 640×480 to 3840×2160. For GNOME, the steps can be larger, as described under [Display scaling](#display-scaling). If the guest desktop keeps its old resolution, as Debian Xfce can do, select the new resolution in the guest's display settings. Choose **Fixed size** in the toolbar to pause resize requests.

In **Software framebuffer** mode, guest resolution is fixed at boot and the console scales to fit its window.

```powershell
.\bluevm.exe create Desktop --iso .\debian-live-13.8.0-amd64-xfce.iso --display gpu --resolution 1600x900
.\bluevm.exe set Debian --display gpu --resolution 1920x1080 --cpus 4 --memory 4096
.\bluevm.exe set Debian --display framebuffer
.\bluevm.exe info Debian --json
```

- Select **Fullscreen** or press **Right Ctrl + F** to toggle fullscreen. Hold the pointer at the top edge briefly to reveal the toolbar.
- In **Seamless** mode the pointer moves freely between Windows and Linux. Clicks, dragging, and vertical scrolling work inside the displayed desktop. A click also focuses the guest keyboard, which only the boot menus of a VM with [UEFI firmware](linux-guests.md#uefi-firmware) get without one. Press **Right Ctrl** to release the keyboard. Changing windows releases held keys and buttons.
- The mouse mode button switches between automatic and captured input. Automatic mode uses **Auto · PS/2** until the guest activates the virtio tablet. For relative mouse movement, select **Captured**, click the guest, and press **Right Ctrl** when finished. Scrolling requires seamless mode. All three verified images include the tablet driver.
- With **Virtio GPU**, a guest that starts directly shows its first frame when the kernel loads the GPU driver. This keeps the desktop on a single display so the dock and top bar stay visible.
- Once **Virtio GPU** is active, frames are presented only on guest flushes (up to 60 fps visible, once per second when closed) and cursor movement updates an independent overlay. The console draws only when something has changed. The guest's desktop is still rendered by its CPUs, so large animations can stay below 60 fps, especially in GNOME. A monitor whose refresh rate is not a multiple of 60 Hz, such as 144 Hz, shows some frames slightly longer than others. In **Software framebuffer** mode, the display samples the linear framebuffer at 30 fps visible and once per second when closed. Click the running VM's preview in the manager to reconnect.

### Display scaling

With **Virtio GPU**, a guest pixel is as small as a pixel in Windows, so at 125% or more an unscaled desktop looks small. BlueVM therefore tells the guest the scaling of the Windows monitor that shows the console, or of the primary monitor if the console has not been open. What happens then depends on the desktop:

| Desktop | Follows Windows | Limits |
| --- | --- | --- |
| **GNOME** | At once | Only offers scales that divide the size of its screen, and otherwise takes the closest one, such as 133% instead of 150% at 1280×720. |
| **KDE Plasma** | At once | Always keeps room for 800 pixels in each direction. It stays at 100% below 940 pixels in height, and 1920×1080 gets at most 135%. |
| **Xfce** | At the next start | Below 200%, enlarges text and what grows with it, but not icons, title bars and the panel. From 200%, doubles whole windows. |
| **Cinnamon** | No | Choose a scale in the guest's display settings. |
| **COSMIC** | No | Choose a scale and a resolution in **COSMIC Settings → Displays**. COSMIC does not follow the size of the console window either, so the console scales its picture. |

You can always choose another scale in the guest:

- **GNOME**: **Settings → Displays**. GNOME remembers your choice for the current size of its screen. At other sizes, it follows Windows again.
- **KDE Plasma**: **System Settings → Display & Monitor**. Plasma remembers your choice separately for each scale that it would choose itself.
- **Xfce**: **Settings → Appearance**, with **Custom DPI setting** under **Fonts** or **Window Scaling** under **Settings**. Your choice takes precedence from then on.

For GNOME, BlueVM rounds the size of the guest in a window so that the scale of Windows divides it. This can leave narrow black borders. Fullscreen always uses the whole screen.

Plasma only takes a new scale from a monitor that was just connected. When the scale changes, BlueVM disconnects the guest's monitor and connects it again, and the picture stops for a moment. The panel and wallpaper can take a few seconds to return. This works for VMs installed from a KDE edition, such as Fedora KDE or Kubuntu. Plasma on another installation image follows at the next login.

Xfce cannot detect a monitor's DPI. BlueVM passes the setting on the kernel command line, or in the SMBIOS tables with UEFI firmware, and systemd writes it to `/run` in the guest. This needs Xfce 4.20 and systemd 252 or later. In guests with an older Xfce, set the DPI yourself. The login screen is not scaled, and a resumed VM keeps its scaling.

## Audio

New VMs enable **Audio** playback by default using a virtual `virtio-snd` device (`1af4:1059`). Windows guests get an Intel HD Audio device instead, because Windows has a driver for it. **VMs created with v0.1–v0.5 keep audio off** until you enable it. Shut down the guest, open **Settings → Audio**, and choose **On** or **Off**. The CLI also accepts `--audio on|off` on `create` and `set`.

```powershell
.\bluevm.exe create Debian --iso .\debian-live-13.8.0-amd64-xfce.iso --audio on
.\bluevm.exe set Debian --audio off
.\bluevm.exe set Debian --audio on
.\bluevm.exe info Debian --json
```

- Guest audio plays through the Windows default output device over shared-mode WASAPI and appears in the Windows Volume Mixer as **BlueVM — `<VM name>`**. Changing the default Windows output device switches playback automatically.
- Use **Mute** / **Unmute** in the console toolbar or press **Right Ctrl + M** to mute guest audio at runtime. Closing the console leaves audio playing unless muted, and mute state persists across console close and reopen within a VM session.
- If no Windows playback device is available (for example on a headless host), BlueVM falls back to silent real-time pacing so the guest still boots and runs cleanly, then re-attaches when an output device returns.
- BlueVM plays mono and stereo sound.

### Microphone

**The guest cannot record until you allow it.** Shut down the VM, open **Settings → Audio** and check **Microphone**, or use the CLI:

```powershell
.\bluevm.exe set Debian --microphone on
.\bluevm.exe set Debian --microphone off
```

- **BlueVM only opens the microphone while a program in the guest records.** Windows then shows its microphone symbol. The guest gets the default input device of Windows, also if you change it during a recording.
- **Mute it with the button in the console** or with **Right Ctrl + N**. The guest then records silence. The microphone stays muted until the VM stops, also while the console is closed.
- The button also shows the state:

  | Button | Meaning |
  | --- | --- |
  | **Mic** | No program in the guest records. |
  | **Mic in use** | The guest records. |
  | **Mic muted** | The guest gets silence. |
  | **No mic** | Windows has no input device. BlueVM uses one as soon as you connect it. |
  | **Mic blocked** | Windows denies access. Open **Settings → Privacy & security → Microphone** in Windows, and turn on **Microphone access** and **Let desktop apps access your microphone**. |
  | **Mic failed** | Windows reports another error, for example because a program uses the microphone alone. The log of the VM has the reason, and BlueVM keeps trying. |

- The microphone needs **Audio**. If you turn that off, the microphone goes off too.
- A clone keeps the setting. An imported VM starts without a microphone, because the file can come from somebody else.
- With a microphone, Windows guests see another sound device than without. They then use their default volume again.
