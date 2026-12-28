"""Shows numbered frames at a fixed rate through page flips on the bare display.

frames.py SECONDS [RATE]
"""
import array, ctypes, fcntl, mmap, os, struct, sys, time

def iowr(nr, size):
    return 3 << 30 | size << 16 | 0x64 << 8 | nr

fd = os.open("/dev/dri/card0", os.O_RDWR | os.O_CLOEXEC)

def call(nr, layout, *values):
    data = bytearray(struct.pack(layout, *values))
    fcntl.ioctl(fd, iowr(nr, len(data)), data)
    return struct.unpack(layout, data)

def address(items):
    return items.buffer_info()[0]

fcntl.ioctl(fd, 0x641E)  # become the display's master
RESOURCES = "=4Q8I"
counts = call(0xA0, RESOURCES, *[0] * 12)[4:8]
crtcs, connectors = array.array("I", [0] * counts[1]), array.array("I", [0] * counts[2])
call(0xA0, RESOURCES, 0, address(crtcs), address(connectors), 0, 0, counts[1], counts[2], 0, 0, 0, 0, 0)
CONNECTOR = "=4Q12I"
count = call(0xA7, CONNECTOR, *[0] * 8, connectors[0], *[0] * 7)[4]
modes = array.array("B", bytes(68 * count))
call(0xA7, CONNECTOR, 0, address(modes), 0, 0, count, 0, 0, 0, connectors[0], *[0] * 7)
mode = modes.tobytes()[:68]
width, height = struct.unpack_from("=H", mode, 4)[0], struct.unpack_from("=H", mode, 14)[0]

buffers = []
for _ in range(2):
    _, _, _, _, handle, pitch, size = call(0xB2, "=6IQ", height, width, 32, 0, 0, 0, 0)
    fb = call(0xAE, "=7I", 0, width, height, pitch, 32, 24, handle)[0]
    offset = call(0xB3, "=2IQ", handle, 0, 0)[2]
    memory = mmap.mmap(fd, size, offset=offset)
    memory[:] = b"\x60\x50\x40\x00" * (size // 4)
    buffers.append((fb, memory, pitch))
call(0xA2, "=Q7I68s", address(connectors), 1, crtcs[0], buffers[0][0], 0, 0, 0, 1, mode)

def draw(memory, pitch, number):
    # 16 bits between two margins, at three heights.
    cell = width // 20
    dark, light = b"\x30\x30\x30\x00" * cell, b"\xe0\xe0\xe0\x00" * cell
    row = dark + b"".join(light if number >> bit & 1 else dark for bit in range(16)) + dark
    for middle in (height // 8, height // 2, height * 7 // 8):
        for y in range(middle - 8, middle + 8):
            memory[y * pitch:y * pitch + len(row)] = row

seconds, rate = float(sys.argv[1]), float(sys.argv[2]) if len(sys.argv) > 2 else 60.0
start, number, late = time.monotonic(), 0, 0
while time.monotonic() - start < seconds:
    number += 1
    fb, memory, pitch = buffers[number % 2]
    draw(memory, pitch, number)
    delay = start + number / rate - time.monotonic()
    if delay > 0:
        time.sleep(delay)
    else:
        late += 1
    call(0xB0, "=4IQ", crtcs[0], fb, 1, 0, 0)
    os.read(fd, 1024)  # until the flip is done
print(f"{number} frames of {width}x{height} in {time.monotonic() - start:.2f} s, {late} late")
