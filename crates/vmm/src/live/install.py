"""Removes two single-CPU waits from Ubuntu's installer.

First, rsync copies the system one file at a time, which keeps one CPU busy
with squashfs while the others idle. This decompresses the same files on every
CPU just ahead of it. That only fills the page cache: rsync still reads, checks
and writes every byte itself.

Then the installer runs unattended-upgrades in the new system. A bind mount
puts the launcher of the same name first in its PATH. The installed system is
not modified, and the mount goes away with the updater.
"""
import os
import queue
import subprocess
import threading
import time

# Squashfs packs files smaller than its block into shared blocks and caches only
# three of those. More readers than that evict each other's and are slower than
# one, so two leave a place for rsync. Larger files use every CPU.
BLOCK = 128 << 10
SMALL_READERS = 2
SMALL_BATCH = 128
LARGE_PART = 4 << 20
# Stay this far ahead of rsync. Once memory is full, the kernel evicts pages
# that were read further ahead before rsync gets to them. With 6 GiB of RAM,
# 128 MiB was already too far. With 8 GiB, 256 MiB was not.
WINDOW = 256 << 20
SMALL_WINDOW = 64 << 20
LARGE_MEMORY = 7 << 30
# With few CPUs, rsync catches up. Leave it what it reaches next, or both would
# decompress the same blocks.
LEAD = 8 << 20

TARGET = "/target"
# Empty in a new system and searched before /usr/bin.
OVERRIDE = "/usr/local/bin"
LAUNCHERS = "/usr/lib/bluevm/bin"


def processes():
    for pid in filter(str.isdigit, os.listdir("/proc")):
        try:
            with open(f"/proc/{pid}/cmdline", "rb") as f:
                yield pid, f.read().split(b"\0")
        except OSError:
            continue


def find_rsync():
    for pid, args in processes():
        if args[0].endswith(b"rsync") and b"--one-file-system" in args:
            for arg in args:
                if arg.startswith(b"/") and arg.endswith(b"/mount/"):
                    return pid, arg.rstrip(b"/")
    return None


def updating():
    launcher = f"{OVERRIDE}/unattended-upgrades".encode()
    return any(launcher in args for _, args in processes())


def files(top, device, linked):
    """Yields regular files in the order rsync sends them."""
    try:
        # As with --one-file-system. The installer mounts the whole ISO inside
        # its source. Only directories tell: files report their lower layer.
        if os.lstat(top).st_dev != device:
            return
        entries = sorted(os.scandir(top), key=lambda e: e.name)
    except OSError:
        return
    directories = []
    for entry in entries:
        if entry.is_dir(follow_symlinks=False):
            directories.append(entry.path)
        elif entry.is_file(follow_symlinks=False):
            info = entry.stat(follow_symlinks=False)
            if info.st_nlink > 1:
                # rsync reads hard links once, so counting them twice would
                # make it look further behind than it is.
                if info.st_ino in linked:
                    continue
                linked.add(info.st_ino)
            if info.st_size:
                yield entry.path, info.st_size
    for directory in directories:
        yield from files(directory, device, linked)


def parts(top):
    """Yields (is_small, bytes, [(path, offset, length)]) units of work."""
    batch, size = [], 0
    for path, length in files(top, os.lstat(top).st_dev, set()):
        if length >= BLOCK:
            for offset in range(0, length, LARGE_PART):
                part = min(LARGE_PART, length - offset)
                yield False, part, [(path, offset, part)]
            continue
        # One reader takes neighbouring small files, which share blocks.
        batch.append((path, 0, length))
        size += length
        if len(batch) == SMALL_BATCH:
            yield True, size, batch
            batch, size = [], 0
    if batch:
        yield True, size, batch


def window():
    memory = os.sysconf("SC_PAGE_SIZE") * os.sysconf("SC_PHYS_PAGES")
    return WINDOW if memory >= LARGE_MEMORY else SMALL_WINDOW


def consumed(pid):
    """Source bytes rsync has read so far, or None once it has finished."""
    try:
        with open(f"/proc/{pid}/io") as f:
            return int(f.readline().split()[1])
    except OSError:
        return None


def reader(jobs, pid):
    while True:
        end, ranges = jobs.get()
        done = consumed(pid)
        if done is None:
            return
        if end <= done + LEAD:
            continue
        for path, offset, length in ranges:
            try:
                fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW)
            except OSError:
                continue
            try:
                # Advice, unlike a read, does not mark the pages as used, which
                # would make the kernel keep them after rsync is done. Each
                # call loads at most one readahead window, 128 KiB by default.
                for start in range(offset, offset + length, BLOCK):
                    os.posix_fadvise(fd, start, BLOCK, os.POSIX_FADV_WILLNEED)
            except OSError:
                pass  # rsync meets the same error and reports it.
            finally:
                os.close(fd)


def start_readers(count, pid):
    jobs = queue.SimpleQueue()
    for _ in range(count):
        threading.Thread(target=reader, args=(jobs, pid), daemon=True).start()
    return jobs


def read_ahead(pid, top):
    cpus = os.cpu_count() or 1
    small = start_readers(min(SMALL_READERS, cpus), pid)
    large = start_readers(cpus, pid)
    ahead = window()
    queued = 0
    for is_small, size, job in parts(top):
        while True:
            done = consumed(pid)
            if done is None:
                return
            if queued - done <= ahead:
                break
            time.sleep(0.02)
        queued += size
        (small if is_small else large).put((queued, job))
    while consumed(pid) is not None:
        time.sleep(0.5)


def override_updater():
    override = TARGET + OVERRIDE
    if not os.path.isdir(override) or os.listdir(override):
        return
    subprocess.run(["mount", "--bind", LAUNCHERS, override], check=True)
    # Without a network the installer never starts the updater. The mount then
    # stays until the installer unmounts the target or the live session ends.
    while not updating():
        if not os.path.ismount(override):
            return
        time.sleep(1)
    while updating():
        time.sleep(1)
    subprocess.run(["umount", override], check=False)


def main():
    while (found := find_rsync()) is None:
        time.sleep(0.5)
    read_ahead(*found)
    override_updater()


main()
