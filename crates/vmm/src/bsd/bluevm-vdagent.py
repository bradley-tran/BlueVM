#!/usr/bin/env python3
"""Zero-dependency SPICE VDAgent clipboard and file-transfer bridge for FreeBSD/GhostBSD.

Connects BlueVM's virtio-console port (/dev/vtcon/com.redhat.spice.0) to the local
X11 CLIPBOARD selection using only Python 3 stdlib and ctypes (libX11, optional libXfixes).
"""

import argparse
import ctypes
import ctypes.util
import errno
import fcntl
import os
import select
import signal
import struct
import sys
import termios
import time

VDP_CLIENT_PORT = 1
VD_AGENT_PROTOCOL = 1
VD_AGENT_MAX_DATA_SIZE = 2048
MAX_CHUNK_SIZE = 64 * 1024
DEFAULT_MAX_CLIPBOARD = 16 << 20
MAX_MESSAGE_SIZE = DEFAULT_MAX_CLIPBOARD + 64
FETCH_TIMEOUT = 5.0
INCR_CHUNK_SIZE = 256 * 1024
INCR_THRESHOLD = 128 * 1024

VDI_CHUNK_HDR_LEN = 8
VDA_MSG_HDR_LEN = 20

VD_AGENT_CLIPBOARD = 4
VD_AGENT_ANNOUNCE_CAPABILITIES = 6
VD_AGENT_CLIPBOARD_GRAB = 7
VD_AGENT_CLIPBOARD_REQUEST = 8
VD_AGENT_CLIPBOARD_RELEASE = 9
VD_AGENT_FILE_XFER_START = 10
VD_AGENT_FILE_XFER_STATUS = 11
VD_AGENT_FILE_XFER_DATA = 12
VD_AGENT_MAX_CLIPBOARD = 14

FILE_CAN_SEND_DATA = 0
FILE_CANCELLED = 1
FILE_ERROR = 2
FILE_SUCCESS = 3
FILE_NOT_ENOUGH_SPACE = 6

CAP_CLIPBOARD_BY_DEMAND = 5
CAP_CLIPBOARD_SELECTION = 6
CAP_GUEST_LINEEND_LF = 8
CAP_MAX_CLIPBOARD = 10
CAP_FILE_XFER_DETAILED_ERRORS = 14
CAP_CLIPBOARD_NO_RELEASE_ON_REGRAB = 16

GUEST_CAPS = (
    (1 << CAP_CLIPBOARD_BY_DEMAND)
    | (1 << CAP_CLIPBOARD_SELECTION)
    | (1 << CAP_GUEST_LINEEND_LF)
    | (1 << CAP_MAX_CLIPBOARD)
    | (1 << CAP_FILE_XFER_DETAILED_ERRORS)
    | (1 << CAP_CLIPBOARD_NO_RELEASE_ON_REGRAB)
)

SELECTION_CLIPBOARD = 0

CLIPBOARD_NONE = 0
CLIPBOARD_UTF8_TEXT = 1
CLIPBOARD_IMAGE_PNG = 2
CLIPBOARD_IMAGE_BMP = 3
SUPPORTED_FORMATS = (CLIPBOARD_UTF8_TEXT, CLIPBOARD_IMAGE_PNG, CLIPBOARD_IMAGE_BMP)

DEFAULT_DEVICES = (
    "/dev/vtcon/com.redhat.spice.0",
    "/dev/virtio-ports/com.redhat.spice.0",
)


def log(msg):
    ts = time.strftime("%Y-%m-%d %H:%M:%S")
    sys.stderr.write(f"[{ts}] bluevm-vdagent: {msg}\n")
    sys.stderr.flush()


def encode_message(msg_type, payload=b"", port=VDP_CLIENT_PORT):
    """Encode a VDAgentMessage split across <= VD_AGENT_MAX_DATA_SIZE VDI chunks."""
    msg = struct.pack("<IIQI", VD_AGENT_PROTOCOL, msg_type, 0, len(payload)) + payload
    out = bytearray()
    for off in range(0, len(msg), VD_AGENT_MAX_DATA_SIZE):
        chunk = msg[off : off + VD_AGENT_MAX_DATA_SIZE]
        out += struct.pack("<II", port, len(chunk))
        out += chunk
    return bytes(out)


class VdaDecoder:
    """Incremental decoder for VDIChunkHeader + VDAgentMessage streams."""

    def __init__(self):
        self.reset()

    def reset(self):
        self._hdr = bytearray()
        self._chunk_port = 0
        self._chunk_rem = 0
        self._reset_message()

    def _reset_message(self):
        self._msg_hdr = bytearray()
        self._msg_type = 0
        self._msg_expected = 0
        self._msg_payload = bytearray()
        self._in_payload = False

    def push(self, data):
        out = []
        mv = memoryview(data)
        pos = 0
        total = len(mv)
        while pos < total:
            if self._chunk_rem == 0:
                need = VDI_CHUNK_HDR_LEN - len(self._hdr)
                take = min(need, total - pos)
                self._hdr += mv[pos : pos + take]
                pos += take
                if len(self._hdr) < VDI_CHUNK_HDR_LEN:
                    break
                port, size = struct.unpack("<II", self._hdr)
                self._hdr.clear()
                if size > MAX_CHUNK_SIZE:
                    log(f"invalid VDI chunk size {size}; resetting decoder")
                    self.reset()
                    break
                self._chunk_port = port
                self._chunk_rem = size
                continue

            take = min(self._chunk_rem, total - pos)
            chunk = mv[pos : pos + take]
            pos += take
            self._chunk_rem -= take
            if self._chunk_port != VDP_CLIENT_PORT:
                continue
            self._push_client(chunk, out)
        return out

    def _push_client(self, chunk, out):
        pos = 0
        total = len(chunk)
        while pos < total:
            if not self._in_payload:
                need = VDA_MSG_HDR_LEN - len(self._msg_hdr)
                take = min(need, total - pos)
                self._msg_hdr += chunk[pos : pos + take]
                pos += take
                if len(self._msg_hdr) < VDA_MSG_HDR_LEN:
                    break
                protocol, msg_type, _opaque, size = struct.unpack("<IIQI", self._msg_hdr)
                if protocol != VD_AGENT_PROTOCOL or size > MAX_MESSAGE_SIZE:
                    log(
                        f"invalid VDAgent header proto={protocol} type={msg_type} size={size}; resetting"
                    )
                    self._reset_message()
                    return
                self._msg_hdr.clear()
                self._msg_type = msg_type
                self._msg_expected = size
                self._msg_payload.clear()
                if size == 0:
                    out.append((msg_type, b""))
                else:
                    self._in_payload = True
            else:
                need = self._msg_expected - len(self._msg_payload)
                take = min(need, total - pos)
                self._msg_payload += chunk[pos : pos + take]
                pos += take
                if len(self._msg_payload) == self._msg_expected:
                    out.append((self._msg_type, bytes(self._msg_payload)))
                    self._reset_message()


def default_xfer_dir():
    home = os.path.expanduser("~")
    for sub in ("Desktop", "Downloads"):
        path = os.path.join(home, sub)
        if os.path.isdir(path):
            return path
    return home


def parse_xfer_metadata(payload):
    """Parse [vdagent-file-xfer] keyfile payload -> (name, size)."""
    text = payload.rstrip(b"\x00").decode("utf-8", "replace")
    name = None
    size = None
    for line in text.splitlines():
        line = line.strip("\r")
        if line.startswith("name="):
            raw = line[5:]
            # GLib escapes leading spaces as \s.
            while raw.startswith("\\s"):
                raw = " " + raw[2:]
            # Never trust directory components from the sender.
            raw = raw.replace("\\", "/").split("/")[-1]
            # Preserve leading spaces on filenames.
            raw = raw.replace("\x00", "")
            if raw not in ("", ".", ".."):
                name = raw
        elif line.startswith("size="):
            try:
                val = int(line[5:].strip())
                if val >= 0:
                    size = val
            except ValueError:
                pass
    return name, size


def unique_path(directory, filename):
    candidate = os.path.join(directory, filename)
    if not os.path.exists(candidate):
        return candidate
    if "." in filename and not filename.startswith("."):
        stem, ext = filename.rsplit(".", 1)
        ext = "." + ext
    else:
        stem, ext = filename, ""
    n = 1
    while True:
        candidate = os.path.join(directory, f"{stem} ({n}){ext}")
        if not os.path.exists(candidate):
            return candidate
        n += 1


class FileTransfer:
    def __init__(self, xfer_id, path, expected_size, fp):
        self.id = xfer_id
        self.path = path
        self.expected = expected_size
        self.written = 0
        self.fp = fp

    def close(self):
        if self.fp is not None:
            try:
                self.fp.close()
            except OSError:
                pass
            self.fp = None

    def abort(self):
        self.close()
        try:
            os.unlink(self.path)
        except OSError:
            pass


class AgentBridge:
    """Protocol state machine decoupled from X11 and I/O transport."""

    def __init__(self, backend, send_bytes, xfer_dir=None):
        self.backend = backend
        self.send_bytes = send_bytes
        self.xfer_dir = xfer_dir or default_xfer_dir()
        self.decoder = VdaDecoder()
        self.host_selection = False
        self.max_clipboard = DEFAULT_MAX_CLIPBOARD
        self.owner = None  # None | "host" | "guest"
        self.host_formats = ()
        self.transfers = {}

    def _send(self, msg_type, payload=b""):
        self.send_bytes(encode_message(msg_type, payload))

    def _selection_hdr(self):
        return bytes((SELECTION_CLIPBOARD, 0, 0, 0)) if self.host_selection else b""

    def _parse_selection(self, payload):
        if self.host_selection:
            if len(payload) < 4:
                return None, b""
            return payload[0], payload[4:]
        return SELECTION_CLIPBOARD, payload

    def start(self):
        self._send(VD_AGENT_ANNOUNCE_CAPABILITIES, struct.pack("<II", 1, GUEST_CAPS))

    def close(self):
        for xfer in list(self.transfers.values()):
            xfer.abort()
        self.transfers.clear()
        if self.owner == "host":
            self.owner = None
            self.host_formats = ()
            self.backend.release_clipboard()

    def on_host_bytes(self, data):
        for msg_type, payload in self.decoder.push(data):
            self._handle_message(msg_type, payload)

    def _handle_message(self, msg_type, payload):
        if msg_type == VD_AGENT_ANNOUNCE_CAPABILITIES:
            self._on_caps(payload)
        elif msg_type == VD_AGENT_MAX_CLIPBOARD:
            if len(payload) >= 4:
                limit = struct.unpack("<i", payload[:4])[0]
                if limit > 0:
                    self.max_clipboard = limit
        elif msg_type == VD_AGENT_CLIPBOARD_GRAB:
            self._on_grab(payload)
        elif msg_type == VD_AGENT_CLIPBOARD_REQUEST:
            self._on_request(payload)
        elif msg_type == VD_AGENT_CLIPBOARD:
            self._on_clipboard(payload)
        elif msg_type == VD_AGENT_CLIPBOARD_RELEASE:
            self._on_release(payload)
        elif msg_type == VD_AGENT_FILE_XFER_START:
            self._on_file_start(payload)
        elif msg_type == VD_AGENT_FILE_XFER_DATA:
            self._on_file_data(payload)
        elif msg_type == VD_AGENT_FILE_XFER_STATUS:
            self._on_file_status(payload)

    def _on_caps(self, payload):
        if len(payload) < 4:
            return
        request = struct.unpack("<I", payload[:4])[0]
        caps = struct.unpack("<I", payload[4:8])[0] if len(payload) >= 8 else 0
        self.host_selection = bool(caps & (1 << CAP_CLIPBOARD_SELECTION))
        if request:
            self._send(VD_AGENT_ANNOUNCE_CAPABILITIES, struct.pack("<II", 0, GUEST_CAPS))

    def _on_grab(self, payload):
        sel, rest = self._parse_selection(payload)
        if sel != SELECTION_CLIPBOARD:
            return
        formats = []
        for off in range(0, len(rest) - (len(rest) % 4), 4):
            fmt = struct.unpack("<I", rest[off : off + 4])[0]
            if fmt in SUPPORTED_FORMATS and fmt not in formats:
                formats.append(fmt)
        if not formats:
            return
        self.owner = "host"
        self.host_formats = tuple(formats)
        self.backend.claim_clipboard(self.host_formats)

    def _on_request(self, payload):
        sel, rest = self._parse_selection(payload)
        if len(rest) < 4:
            return
        req_type = struct.unpack("<I", rest[:4])[0]
        if sel != SELECTION_CLIPBOARD or self.owner != "guest" or req_type not in SUPPORTED_FORMATS:
            self._send(
                VD_AGENT_CLIPBOARD,
                self._selection_hdr() + struct.pack("<I", CLIPBOARD_NONE),
            )
            return
        self.backend.request_guest_data(req_type)

    def _on_clipboard(self, payload):
        sel, rest = self._parse_selection(payload)
        if sel != SELECTION_CLIPBOARD or len(rest) < 4:
            return
        fmt = struct.unpack("<I", rest[:4])[0]
        data = rest[4:]
        if fmt == CLIPBOARD_NONE:
            self.backend.deliver_host_data(CLIPBOARD_NONE, None)
        else:
            self.backend.deliver_host_data(fmt, data)

    def _on_release(self, payload):
        sel, _rest = self._parse_selection(payload)
        if sel != SELECTION_CLIPBOARD:
            return
        if self.owner == "host":
            self.owner = None
            self.host_formats = ()
            self.backend.release_clipboard()

    # Events raised by the X11 backend:

    def on_guest_paste_request(self, fmt):
        if self.owner != "host" or fmt not in self.host_formats:
            self.backend.deliver_host_data(fmt, None)
            return
        self._send(
            VD_AGENT_CLIPBOARD_REQUEST,
            self._selection_hdr() + struct.pack("<I", fmt),
        )

    def on_guest_owner_changed(self, has_owner):
        if has_owner:
            self.owner = "guest"
            self.host_formats = ()
            self.backend.request_guest_targets()
        elif self.owner == "guest":
            self.owner = None
            self._send(VD_AGENT_CLIPBOARD_RELEASE, self._selection_hdr())

    def on_guest_targets(self, formats):
        unique = [f for f in SUPPORTED_FORMATS if f in formats]
        if not unique:
            return
        self.owner = "guest"
        self.host_formats = ()
        payload = self._selection_hdr() + struct.pack(f"<{len(unique)}I", *unique)
        self._send(VD_AGENT_CLIPBOARD_GRAB, payload)

    def on_guest_data_ready(self, req_type, data):
        if data is None or len(data) > self.max_clipboard:
            self._send(
                VD_AGENT_CLIPBOARD,
                self._selection_hdr() + struct.pack("<I", CLIPBOARD_NONE),
            )
            return
        self._send(
            VD_AGENT_CLIPBOARD,
            self._selection_hdr() + struct.pack("<I", req_type) + data,
        )

    # File transfer into guest:

    def _send_file_status(self, xfer_id, result):
        self._send(VD_AGENT_FILE_XFER_STATUS, struct.pack("<II", xfer_id, result))

    def _on_file_start(self, payload):
        if len(payload) < 4:
            return
        xfer_id = struct.unpack("<I", payload[:4])[0]
        name, size = parse_xfer_metadata(payload[4:])
        if not name or size is None:
            self._send_file_status(xfer_id, FILE_ERROR)
            return
        try:
            os.makedirs(self.xfer_dir, exist_ok=True)
            if hasattr(os, "statvfs"):
                st = os.statvfs(self.xfer_dir)
                free = st.f_bavail * st.f_frsize
                if size > free:
                    self._send_file_status(xfer_id, FILE_NOT_ENOUGH_SPACE)
                    return
            path = unique_path(self.xfer_dir, name)
            fp = open(path, "wb")
        except OSError as exc:
            log(f"cannot create transfer file for {name!r}: {exc}")
            self._send_file_status(xfer_id, FILE_ERROR)
            return
        self.transfers[xfer_id] = FileTransfer(xfer_id, path, size, fp)
        self._send_file_status(xfer_id, FILE_CAN_SEND_DATA)

    def _on_file_data(self, payload):
        if len(payload) < 12:
            return
        xfer_id, chunk_size = struct.unpack("<IQ", payload[:12])
        data = payload[12 : 12 + chunk_size]
        xfer = self.transfers.get(xfer_id)
        if xfer is None:
            return
        try:
            if data:
                xfer.fp.write(data)
                xfer.written += len(data)
            if xfer.written >= xfer.expected:
                xfer.close()
                self.transfers.pop(xfer_id, None)
                self._send_file_status(xfer_id, FILE_SUCCESS)
        except OSError as exc:
            log(f"write failed for {xfer.path!r}: {exc}")
            xfer.abort()
            self.transfers.pop(xfer_id, None)
            self._send_file_status(xfer_id, FILE_ERROR)

    def _on_file_status(self, payload):
        if len(payload) < 8:
            return
        xfer_id, _result = struct.unpack("<II", payload[:8])
        xfer = self.transfers.pop(xfer_id, None)
        if xfer is not None:
            xfer.abort()


# --- X11 ctypes definitions (LP64 ABI verified against Xlib.h / Xfixes.h) ---

SELECTION_CLEAR = 29
SELECTION_REQUEST = 30
SELECTION_NOTIFY = 31
PROPERTY_NOTIFY = 28
PROPERTY_NEW_VALUE = 0
PROPERTY_DELETE = 1
PROP_MODE_REPLACE = 0
PROPERTY_CHANGE_MASK = 1 << 22
XFIXES_SET_SELECTION_OWNER_NOTIFY_MASK = 1
XFIXES_SELECTION_NOTIFY = 0
CURRENT_TIME = 0
SUCCESS = 0
ANY_PROPERTY_TYPE = 0
XA_ATOM = 4
XA_INTEGER = 19
XA_STRING = 31

XID = ctypes.c_ulong
Atom = ctypes.c_ulong
Window = ctypes.c_ulong
Time = ctypes.c_ulong
DisplayP = ctypes.c_void_p


class XAnyEvent(ctypes.Structure):
    _fields_ = [
        ("type", ctypes.c_int),
        ("serial", ctypes.c_ulong),
        ("send_event", ctypes.c_int),
        ("display", DisplayP),
        ("window", Window),
    ]


class XSelectionClearEvent(ctypes.Structure):
    _fields_ = [
        ("type", ctypes.c_int),
        ("serial", ctypes.c_ulong),
        ("send_event", ctypes.c_int),
        ("display", DisplayP),
        ("window", Window),
        ("selection", Atom),
        ("time", Time),
    ]


class XSelectionRequestEvent(ctypes.Structure):
    _fields_ = [
        ("type", ctypes.c_int),
        ("serial", ctypes.c_ulong),
        ("send_event", ctypes.c_int),
        ("display", DisplayP),
        ("owner", Window),
        ("requestor", Window),
        ("selection", Atom),
        ("target", Atom),
        ("property", Atom),
        ("time", Time),
    ]


class XSelectionEvent(ctypes.Structure):
    _fields_ = [
        ("type", ctypes.c_int),
        ("serial", ctypes.c_ulong),
        ("send_event", ctypes.c_int),
        ("display", DisplayP),
        ("requestor", Window),
        ("selection", Atom),
        ("target", Atom),
        ("property", Atom),
        ("time", Time),
    ]


class XPropertyEvent(ctypes.Structure):
    _fields_ = [
        ("type", ctypes.c_int),
        ("serial", ctypes.c_ulong),
        ("send_event", ctypes.c_int),
        ("display", DisplayP),
        ("window", Window),
        ("atom", Atom),
        ("time", Time),
        ("state", ctypes.c_int),
    ]


class XFixesSelectionNotifyEvent(ctypes.Structure):
    _fields_ = [
        ("type", ctypes.c_int),
        ("serial", ctypes.c_ulong),
        ("send_event", ctypes.c_int),
        ("display", DisplayP),
        ("window", Window),
        ("subtype", ctypes.c_int),
        ("owner", Window),
        ("selection", Atom),
        ("timestamp", Time),
        ("selection_timestamp", Time),
    ]


class XEvent(ctypes.Union):
    _fields_ = [
        ("type", ctypes.c_int),
        ("xany", XAnyEvent),
        ("xselectionclear", XSelectionClearEvent),
        ("xselectionrequest", XSelectionRequestEvent),
        ("xselection", XSelectionEvent),
        ("xproperty", XPropertyEvent),
        ("xfixesselection", XFixesSelectionNotifyEvent),
        ("pad", ctypes.c_long * 24),
    ]


ERROR_HANDLER_TYPE = ctypes.CFUNCTYPE(ctypes.c_int, DisplayP, ctypes.c_void_p)


def _load_library(name, candidates):
    found = ctypes.util.find_library(name)
    paths = ([found] if found else []) + list(candidates)
    for path in paths:
        try:
            return ctypes.CDLL(path)
        except OSError:
            continue
    return None


class _IncrSend:
    def __init__(self, requestor, prop, target, data):
        self.requestor = requestor
        self.prop = prop
        self.target = target
        self.data = data
        self.offset = 0
        self.updated = time.monotonic()


class X11Clipboard:
    """X11 CLIPBOARD backend using ctypes (libX11 + optional libXfixes)."""

    def __init__(self, display_name=None):
        self.x11 = _load_library(
            "X11",
            ("libX11.so.6", "libX11.so", "/usr/local/lib/libX11.so.6", "/usr/local/lib/libX11.so"),
        )
        if self.x11 is None:
            raise RuntimeError("libX11 not found")
        self._bind_x11()

        self.xfixes = _load_library(
            "Xfixes",
            (
                "libXfixes.so.3",
                "libXfixes.so",
                "/usr/local/lib/libXfixes.so.3",
                "/usr/local/lib/libXfixes.so",
            ),
        )
        if self.xfixes is not None:
            self._bind_xfixes()

        self._err_handler = ERROR_HANDLER_TYPE(lambda _dpy, _ev: 0)
        self.x11.XSetErrorHandler(self._err_handler)

        disp_arg = display_name.encode("utf-8") if display_name else None
        self.dpy = self.x11.XOpenDisplay(disp_arg)
        if not self.dpy:
            raise RuntimeError(f"cannot open X11 display {display_name or os.environ.get('DISPLAY', '')!r}")

        self.root = self.x11.XDefaultRootWindow(self.dpy)
        self.win = self.x11.XCreateSimpleWindow(self.dpy, self.root, 0, 0, 1, 1, 0, 0, 0)
        self.x11.XSelectInput(self.dpy, self.win, PROPERTY_CHANGE_MASK)
        self.fd = self.x11.XConnectionNumber(self.dpy)

        self.a_clipboard = self._intern("CLIPBOARD")
        self.a_targets = self._intern("TARGETS")
        self.a_timestamp = self._intern("TIMESTAMP")
        self.a_incr = self._intern("INCR")
        self.a_utf8 = self._intern("UTF8_STRING")
        self.a_string = XA_STRING
        self.a_text = self._intern("TEXT")
        self.a_text_plain = self._intern("text/plain")
        self.a_text_plain_utf8 = self._intern("text/plain;charset=utf-8")
        self.a_png = self._intern("image/png")
        self.a_bmp = self._intern("image/bmp")
        self.a_prop = self._intern("BLUEVM_SEL")

        self.text_atoms = (
            self.a_utf8,
            self.a_text_plain_utf8,
            self.a_text_plain,
            self.a_string,
            self.a_text,
        )

        self.xfixes_event_base = None
        if self.xfixes is not None:
            ev_base = ctypes.c_int(0)
            err_base = ctypes.c_int(0)
            if self.xfixes.XFixesQueryExtension(self.dpy, ctypes.byref(ev_base), ctypes.byref(err_base)):
                self.xfixes_event_base = ev_base.value
                self.xfixes.XFixesSelectSelectionInput(
                    self.dpy, self.root, self.a_clipboard, XFIXES_SET_SELECTION_OWNER_NOTIFY_MASK
                )

        self.bridge = None
        self.host_formats = ()
        self._own_clipboard = False
        self._last_owner = self.x11.XGetSelectionOwner(self.dpy, self.a_clipboard)
        self._own_timestamp = CURRENT_TIME

        # Pending guest requests waiting for host data: list of (req_event, fmt)
        self._pending_host = []
        # Pending host requests waiting for guest data: (req_type, target_atom, fallback_atoms, started)
        self._pending_guest = None
        self._pending_targets = False
        self._pending_targets_at = 0.0
        # Incoming INCR from a guest app: (req_type, target_atom, bytearray, started)
        self._incr_recv = None
        # Outgoing INCR transfers to guest apps: {(requestor, prop): _IncrSend}
        self._incr_sends = {}
        self.x11.XFlush(self.dpy)

    def _bind_x11(self):
        x = self.x11
        x.XOpenDisplay.argtypes = [ctypes.c_char_p]
        x.XOpenDisplay.restype = DisplayP
        x.XCloseDisplay.argtypes = [DisplayP]
        x.XCloseDisplay.restype = ctypes.c_int
        x.XDefaultRootWindow.argtypes = [DisplayP]
        x.XDefaultRootWindow.restype = Window
        x.XCreateSimpleWindow.argtypes = [
            DisplayP,
            Window,
            ctypes.c_int,
            ctypes.c_int,
            ctypes.c_uint,
            ctypes.c_uint,
            ctypes.c_uint,
            ctypes.c_ulong,
            ctypes.c_ulong,
        ]
        x.XCreateSimpleWindow.restype = Window
        x.XDestroyWindow.argtypes = [DisplayP, Window]
        x.XDestroyWindow.restype = ctypes.c_int
        x.XSelectInput.argtypes = [DisplayP, Window, ctypes.c_long]
        x.XSelectInput.restype = ctypes.c_int
        x.XConnectionNumber.argtypes = [DisplayP]
        x.XConnectionNumber.restype = ctypes.c_int
        x.XInternAtom.argtypes = [DisplayP, ctypes.c_char_p, ctypes.c_int]
        x.XInternAtom.restype = Atom
        x.XSetSelectionOwner.argtypes = [DisplayP, Atom, Window, Time]
        x.XSetSelectionOwner.restype = ctypes.c_int
        x.XGetSelectionOwner.argtypes = [DisplayP, Atom]
        x.XGetSelectionOwner.restype = Window
        x.XConvertSelection.argtypes = [DisplayP, Atom, Atom, Atom, Window, Time]
        x.XConvertSelection.restype = ctypes.c_int
        x.XChangeProperty.argtypes = [
            DisplayP,
            Window,
            Atom,
            Atom,
            ctypes.c_int,
            ctypes.c_int,
            ctypes.c_void_p,
            ctypes.c_int,
        ]
        x.XChangeProperty.restype = ctypes.c_int
        x.XGetWindowProperty.argtypes = [
            DisplayP,
            Window,
            Atom,
            ctypes.c_long,
            ctypes.c_long,
            ctypes.c_int,
            Atom,
            ctypes.POINTER(Atom),
            ctypes.POINTER(ctypes.c_int),
            ctypes.POINTER(ctypes.c_ulong),
            ctypes.POINTER(ctypes.c_ulong),
            ctypes.POINTER(ctypes.c_void_p),
        ]
        x.XGetWindowProperty.restype = ctypes.c_int
        x.XDeleteProperty.argtypes = [DisplayP, Window, Atom]
        x.XDeleteProperty.restype = ctypes.c_int
        x.XSendEvent.argtypes = [DisplayP, Window, ctypes.c_int, ctypes.c_long, ctypes.POINTER(XEvent)]
        x.XSendEvent.restype = ctypes.c_int
        x.XPending.argtypes = [DisplayP]
        x.XPending.restype = ctypes.c_int
        x.XNextEvent.argtypes = [DisplayP, ctypes.POINTER(XEvent)]
        x.XNextEvent.restype = ctypes.c_int
        x.XFlush.argtypes = [DisplayP]
        x.XFlush.restype = ctypes.c_int
        x.XFree.argtypes = [ctypes.c_void_p]
        x.XFree.restype = ctypes.c_int
        x.XSetErrorHandler.argtypes = [ERROR_HANDLER_TYPE]
        x.XSetErrorHandler.restype = ctypes.c_void_p

    def _bind_xfixes(self):
        xf = self.xfixes
        xf.XFixesQueryExtension.argtypes = [
            DisplayP,
            ctypes.POINTER(ctypes.c_int),
            ctypes.POINTER(ctypes.c_int),
        ]
        xf.XFixesQueryExtension.restype = ctypes.c_int
        xf.XFixesSelectSelectionInput.argtypes = [DisplayP, Window, Atom, ctypes.c_ulong]
        xf.XFixesSelectSelectionInput.restype = None

    def _intern(self, name):
        return self.x11.XInternAtom(self.dpy, name.encode("ascii"), 0)

    def close(self):
        if self.dpy:
            self.x11.XDestroyWindow(self.dpy, self.win)
            self.x11.XCloseDisplay(self.dpy)
            self.dpy = None

    def poll_interval(self):
        if self.xfixes_event_base is None:
            return 0.25
        if self._pending_host or self._pending_guest or self._incr_recv or self._incr_sends or self._pending_targets:
            return 0.5
        return 2.0

    # Backend methods invoked by AgentBridge:

    def claim_clipboard(self, formats):
        self.host_formats = tuple(formats)
        self._own_clipboard = True
        self._pending_guest = None
        self._pending_targets = False
        self._incr_recv = None
        self.x11.XSetSelectionOwner(self.dpy, self.a_clipboard, self.win, CURRENT_TIME)
        self.x11.XFlush(self.dpy)

    def release_clipboard(self):
        self.host_formats = ()
        if self._own_clipboard:
            self._own_clipboard = False
            if self.x11.XGetSelectionOwner(self.dpy, self.a_clipboard) == self.win:
                self.x11.XSetSelectionOwner(self.dpy, self.a_clipboard, 0, CURRENT_TIME)
        self._deny_pending_host()
        self.x11.XFlush(self.dpy)

    def request_guest_targets(self):
        self._pending_targets = True
        self._pending_targets_at = time.monotonic()
        self._pending_guest = None
        self._incr_recv = None
        self.x11.XDeleteProperty(self.dpy, self.win, self.a_prop)
        self.x11.XConvertSelection(
            self.dpy, self.a_clipboard, self.a_targets, self.a_prop, self.win, CURRENT_TIME
        )
        self.x11.XFlush(self.dpy)

    def request_guest_data(self, req_type):
        if req_type == CLIPBOARD_UTF8_TEXT:
            targets = [self.a_utf8, self.a_text_plain_utf8, self.a_string]
        elif req_type == CLIPBOARD_IMAGE_PNG:
            targets = [self.a_png]
        elif req_type == CLIPBOARD_IMAGE_BMP:
            targets = [self.a_bmp]
        else:
            self.bridge.on_guest_data_ready(req_type, None)
            return
        self._incr_recv = None
        first = targets[0]
        self._pending_guest = (req_type, first, targets[1:], time.monotonic())
        self.x11.XDeleteProperty(self.dpy, self.win, self.a_prop)
        self.x11.XConvertSelection(
            self.dpy, self.a_clipboard, first, self.a_prop, self.win, CURRENT_TIME
        )
        self.x11.XFlush(self.dpy)

    def deliver_host_data(self, fmt, data):
        remaining = []
        for req_ev, req_fmt, req_at in self._pending_host:
            if req_fmt == fmt or fmt == CLIPBOARD_NONE:
                if data is None or fmt == CLIPBOARD_NONE:
                    self._send_selection_reply(req_ev, 0)
                else:
                    self._fulfill_request(req_ev, data)
            else:
                remaining.append((req_ev, req_fmt, req_at))
        self._pending_host = remaining
        self.x11.XFlush(self.dpy)

    # Event pumping & timeouts:

    def _deny_pending_host(self):
        for req_ev, _fmt, _at in self._pending_host:
            self._send_selection_reply(req_ev, 0)
        self._pending_host.clear()

    def check_timeouts(self):
        now = time.monotonic()
        if self._pending_host:
            keep = []
            for item in self._pending_host:
                if now - item[2] >= FETCH_TIMEOUT:
                    self._send_selection_reply(item[0], 0)
                else:
                    keep.append(item)
            self._pending_host = keep
        if self._pending_targets and now - self._pending_targets_at >= FETCH_TIMEOUT:
            self._pending_targets = False
        if self._pending_guest and now - self._pending_guest[3] >= FETCH_TIMEOUT:
            req_type = self._pending_guest[0]
            self._pending_guest = None
            self.bridge.on_guest_data_ready(req_type, None)
        if self._incr_recv and now - self._incr_recv[3] >= FETCH_TIMEOUT:
            req_type = self._incr_recv[0]
            self._incr_recv = None
            self.x11.XDeleteProperty(self.dpy, self.win, self.a_prop)
            self.bridge.on_guest_data_ready(req_type, None)
        for key in list(self._incr_sends.keys()):
            if now - self._incr_sends[key].updated >= FETCH_TIMEOUT:
                self._incr_sends.pop(key, None)

        if self.xfixes_event_base is None:
            cur = self.x11.XGetSelectionOwner(self.dpy, self.a_clipboard)
            if cur != self._last_owner:
                self._last_owner = cur
                self._on_owner_change(cur)
        self.x11.XFlush(self.dpy)

    def process_events(self):
        ev = XEvent()
        while self.x11.XPending(self.dpy) > 0:
            self.x11.XNextEvent(self.dpy, ctypes.byref(ev))
            etype = ev.type
            if self.xfixes_event_base is not None and etype == self.xfixes_event_base + XFIXES_SELECTION_NOTIFY:
                if ev.xfixesselection.selection == self.a_clipboard:
                    self._on_owner_change(ev.xfixesselection.owner)
            elif etype == SELECTION_CLEAR:
                if ev.xselectionclear.selection == self.a_clipboard:
                    self._own_clipboard = False
                    self.host_formats = ()
                    self._deny_pending_host()
            elif etype == SELECTION_REQUEST:
                self._on_selection_request(ev.xselectionrequest)
            elif etype == SELECTION_NOTIFY:
                self._on_selection_notify(ev.xselection)
            elif etype == PROPERTY_NOTIFY:
                self._on_property_notify(ev.xproperty)
        self.x11.XFlush(self.dpy)

    def _on_owner_change(self, new_owner):
        if new_owner == self.win:
            return
        if new_owner == 0:
            self._own_clipboard = False
            self.bridge.on_guest_owner_changed(False)
        else:
            self._own_clipboard = False
            self.host_formats = ()
            self._deny_pending_host()
            self.bridge.on_guest_owner_changed(True)

    def _target_to_format(self, target):
        if target in self.text_atoms:
            return CLIPBOARD_UTF8_TEXT
        if target == self.a_png:
            return CLIPBOARD_IMAGE_PNG
        if target == self.a_bmp:
            return CLIPBOARD_IMAGE_BMP
        return None

    def _send_selection_reply(self, req_ev, prop):
        reply = XEvent()
        sel = reply.xselection
        sel.type = SELECTION_NOTIFY
        sel.send_event = 1
        sel.display = self.dpy
        sel.requestor = req_ev.requestor
        sel.selection = req_ev.selection
        sel.target = req_ev.target
        sel.property = prop
        sel.time = req_ev.time
        self.x11.XSendEvent(self.dpy, req_ev.requestor, 0, 0, ctypes.byref(reply))

    def _copy_request_event(self, src):
        dst = XSelectionRequestEvent()
        ctypes.memmove(ctypes.byref(dst), ctypes.byref(src), ctypes.sizeof(dst))
        return dst

    def _on_selection_request(self, req):
        if req.selection != self.a_clipboard or not self._own_clipboard:
            self._send_selection_reply(req, 0)
            return
        prop = req.property if req.property != 0 else req.target
        if req.target == self.a_targets:
            atoms = [self.a_targets, self.a_timestamp]
            if CLIPBOARD_UTF8_TEXT in self.host_formats:
                atoms.extend(self.text_atoms)
            if CLIPBOARD_IMAGE_PNG in self.host_formats:
                atoms.append(self.a_png)
            if CLIPBOARD_IMAGE_BMP in self.host_formats:
                atoms.append(self.a_bmp)
            arr = (Atom * len(atoms))(*atoms)
            self.x11.XChangeProperty(
                self.dpy, req.requestor, prop, XA_ATOM, 32, PROP_MODE_REPLACE, arr, len(atoms)
            )
            self._send_selection_reply(req, prop)
            return
        if req.target == self.a_timestamp:
            ts = (ctypes.c_long * 1)(self._own_timestamp)
            self.x11.XChangeProperty(
                self.dpy, req.requestor, prop, XA_INTEGER, 32, PROP_MODE_REPLACE, ts, 1
            )
            self._send_selection_reply(req, prop)
            return

        fmt = self._target_to_format(req.target)
        if fmt is None or fmt not in self.host_formats:
            self._send_selection_reply(req, 0)
            return

        self._pending_host.append((self._copy_request_event(req), fmt, time.monotonic()))
        self.bridge.on_guest_paste_request(fmt)

    def _fulfill_request(self, req, data):
        prop = req.property if req.property != 0 else req.target
        if len(data) > INCR_THRESHOLD:
            self.x11.XSelectInput(self.dpy, req.requestor, PROPERTY_CHANGE_MASK)
            size_val = (ctypes.c_long * 1)(len(data))
            self.x11.XChangeProperty(
                self.dpy, req.requestor, prop, self.a_incr, 32, PROP_MODE_REPLACE, size_val, 1
            )
            self._incr_sends[(req.requestor, prop)] = _IncrSend(req.requestor, prop, req.target, data)
            self._send_selection_reply(req, prop)
            return
        buf = ctypes.create_string_buffer(data, len(data)) if data else None
        self.x11.XChangeProperty(
            self.dpy,
            req.requestor,
            prop,
            req.target,
            8,
            PROP_MODE_REPLACE,
            buf,
            len(data),
        )
        self._send_selection_reply(req, prop)

    def _read_property(self, prop, delete=True):
        actual_type = Atom(0)
        actual_fmt = ctypes.c_int(0)
        nitems = ctypes.c_ulong(0)
        bytes_after = ctypes.c_ulong(0)
        data_ptr = ctypes.c_void_p(0)
        res = self.x11.XGetWindowProperty(
            self.dpy,
            self.win,
            prop,
            0,
            0x0100_0000,
            1 if delete else 0,
            ANY_PROPERTY_TYPE,
            ctypes.byref(actual_type),
            ctypes.byref(actual_fmt),
            ctypes.byref(nitems),
            ctypes.byref(bytes_after),
            ctypes.byref(data_ptr),
        )
        if res != SUCCESS:
            return 0, 0, b""
        try:
            if actual_fmt.value == 8:
                raw = ctypes.string_at(data_ptr.value, nitems.value) if nitems.value and data_ptr.value else b""
            elif actual_fmt.value == 32:
                byte_len = nitems.value * ctypes.sizeof(ctypes.c_long)
                raw = ctypes.string_at(data_ptr.value, byte_len) if nitems.value and data_ptr.value else b""
            else:
                raw = b""
            return actual_type.value, actual_fmt.value, raw
        finally:
            if data_ptr.value:
                self.x11.XFree(data_ptr)

    def _on_selection_notify(self, ev):
        if ev.selection != self.a_clipboard:
            return
        if ev.target == self.a_targets and self._pending_targets:
            self._pending_targets = False
            if ev.property == 0:
                return
            actual_type, actual_fmt, raw = self._read_property(ev.property, delete=True)
            if actual_fmt != 32 or not raw:
                return
            step = ctypes.sizeof(ctypes.c_long)
            atoms = {struct.unpack_from("=L", raw, off)[0] for off in range(0, len(raw), step)}
            formats = []
            if any(a in atoms for a in self.text_atoms):
                formats.append(CLIPBOARD_UTF8_TEXT)
            if self.a_png in atoms:
                formats.append(CLIPBOARD_IMAGE_PNG)
            if self.a_bmp in atoms:
                formats.append(CLIPBOARD_IMAGE_BMP)
            self.bridge.on_guest_targets(formats)
            return

        if self._pending_guest is None:
            return
        req_type, target_atom, fallbacks, _started = self._pending_guest
        if ev.target != target_atom:
            return
        if ev.property == 0:
            if fallbacks:
                nxt = fallbacks[0]
                self._pending_guest = (req_type, nxt, fallbacks[1:], time.monotonic())
                self.x11.XDeleteProperty(self.dpy, self.win, self.a_prop)
                self.x11.XConvertSelection(
                    self.dpy, self.a_clipboard, nxt, self.a_prop, self.win, CURRENT_TIME
                )
            else:
                self._pending_guest = None
                self.bridge.on_guest_data_ready(req_type, None)
            return

        actual_type, actual_fmt, raw = self._read_property(ev.property, delete=True)
        if actual_type == self.a_incr:
            self._pending_guest = None
            self._incr_recv = [req_type, target_atom, bytearray(), time.monotonic()]
            return
        self._pending_guest = None
        if actual_fmt == 8:
            self.bridge.on_guest_data_ready(req_type, raw)
        else:
            self.bridge.on_guest_data_ready(req_type, None)

    def _on_property_notify(self, ev):
        if ev.window == self.win and ev.atom == self.a_prop and ev.state == PROPERTY_NEW_VALUE:
            if self._incr_recv is None:
                return
            _t, _fmt, raw = self._read_property(self.a_prop, delete=True)
            if not raw:
                req_type = self._incr_recv[0]
                data = bytes(self._incr_recv[2])
                self._incr_recv = None
                self.bridge.on_guest_data_ready(req_type, data)
            else:
                self._incr_recv[2] += raw
                self._incr_recv[3] = time.monotonic()
            return

        if ev.state == PROPERTY_DELETE:
            key = (ev.window, ev.atom)
            send = self._incr_sends.get(key)
            if send is None:
                return
            send.updated = time.monotonic()
            if send.offset >= len(send.data):
                self.x11.XChangeProperty(
                    self.dpy, send.requestor, send.prop, send.target, 8, PROP_MODE_REPLACE, None, 0
                )
                self._incr_sends.pop(key, None)
            else:
                chunk = send.data[send.offset : send.offset + INCR_CHUNK_SIZE]
                send.offset += len(chunk)
                buf = ctypes.create_string_buffer(chunk, len(chunk))
                self.x11.XChangeProperty(
                    self.dpy,
                    send.requestor,
                    send.prop,
                    send.target,
                    8,
                    PROP_MODE_REPLACE,
                    buf,
                    len(chunk),
                )


def open_device(explicit=None):
    candidates = (explicit,) if explicit else DEFAULT_DEVICES
    last_err = None
    for path in candidates:
        try:
            fd = os.open(path, os.O_RDWR | os.O_NOCTTY | os.O_NONBLOCK)
        except OSError as exc:
            last_err = exc
            continue
        try:
            attrs = termios.tcgetattr(fd)
            # Raw mode (equivalent to cfmakeraw).
            attrs[0] &= ~(
                termios.IGNBRK
                | termios.BRKINT
                | termios.PARMRK
                | termios.ISTRIP
                | termios.INLCR
                | termios.IGNCR
                | termios.ICRNL
                | termios.IXON
            )
            attrs[1] &= ~termios.OPOST
            attrs[2] &= ~(termios.CSIZE | termios.PARENB)
            attrs[2] |= termios.CS8
            attrs[3] &= ~(
                termios.ECHO | termios.ECHONL | termios.ICANON | termios.ISIG | termios.IEXTEN
            )
            attrs[6][termios.VMIN] = 1
            attrs[6][termios.VTIME] = 0
            termios.tcsetattr(fd, termios.TCSANOW, attrs)
        except termios.error:
            pass
        flags = fcntl.fcntl(fd, fcntl.F_GETFL)
        fcntl.fcntl(fd, fcntl.F_SETFL, flags | os.O_NONBLOCK)
        return fd, path
    raise OSError(errno.ENOENT, f"no virtio-console port found ({last_err})")


def run(args):
    stopping = False

    def handle_signal(_sig, _frame):
        nonlocal stopping
        stopping = True

    signal.signal(signal.SIGTERM, handle_signal)
    signal.signal(signal.SIGINT, handle_signal)

    while not stopping:
        dev_fd = None
        x11 = None
        bridge = None
        try:
            dev_fd, dev_path = open_device(args.device)
            x11 = X11Clipboard(args.display)
            tx_buf = bytearray()

            def send_bytes(data):
                tx_buf.extend(data)

            bridge = AgentBridge(x11, send_bytes, xfer_dir=args.xfer_dir)
            x11.bridge = bridge
            bridge.start()
            log(f"connected on {dev_path} (xfixes={'yes' if x11.xfixes_event_base is not None else 'poll'})")

            while not stopping:
                x11.process_events()
                x11.check_timeouts()

                rlist = [dev_fd, x11.fd]
                wlist = [dev_fd] if tx_buf else []
                readable, writable, _ = select.select(rlist, wlist, [], x11.poll_interval())

                if dev_fd in writable and tx_buf:
                    try:
                        sent = os.write(dev_fd, tx_buf)
                        if sent > 0:
                            del tx_buf[:sent]
                    except BlockingIOError:
                        pass
                    except OSError as exc:
                        if exc.errno not in (errno.EAGAIN, errno.EWOULDBLOCK):
                            raise

                if dev_fd in readable:
                    try:
                        chunk = os.read(dev_fd, 65536)
                    except BlockingIOError:
                        chunk = None
                    except OSError as exc:
                        if exc.errno in (errno.EAGAIN, errno.EWOULDBLOCK):
                            chunk = None
                        else:
                            raise
                    if chunk == b"":
                        raise ConnectionError("virtio-console EOF")
                    if chunk:
                        bridge.on_host_bytes(chunk)

                if x11.fd in readable:
                    x11.process_events()
        except Exception as exc:
            if not stopping:
                log(f"{exc}; retrying in 2s")
                for _ in range(20):
                    if stopping:
                        break
                    time.sleep(0.1)
        finally:
            if bridge is not None:
                bridge.close()
            if x11 is not None:
                x11.close()
            if dev_fd is not None:
                try:
                    os.close(dev_fd)
                except OSError:
                    pass
    return 0


def main():
    parser = argparse.ArgumentParser(description="BlueVM FreeBSD/GhostBSD VDAgent clipboard bridge")
    parser.add_argument("--device", help="Path to virtio-console device")
    parser.add_argument("--display", help="X11 DISPLAY override")
    parser.add_argument("--xfer-dir", help="Destination directory for files copied from host")
    args = parser.parse_args()
    return run(args)


if __name__ == "__main__":
    sys.exit(main())
