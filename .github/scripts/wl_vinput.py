#!/usr/bin/env python3
"""Persistent virtual pointer + keyboard for wlroots compositors (CI helper).

Speaks the Wayland wire protocol directly (no libraries): binds wl_seat,
zwlr_virtual_pointer_manager_v1 and zwp_virtual_keyboard_manager_v1, creates
one virtual pointer and one virtual keyboard (with the XKB keymap file given
on the command line) and keeps them in the seat, so clients see a stable
pointer/keyboard. Commands are read line by line from a FIFO:

    abs X Y              absolute pointer motion (output of 1280x1024)
    button CODE 1|0      pointer button (evdev code, 272 = BTN_LEFT)
    key CODE 1|0         keyboard key (evdev code)
    mods DEP LAT LOCK G  keyboard modifier state
    keymap PATH          upload a new XKB keymap (the compositor sends it
                         to the clients: a runtime layout change)
    quit

Usage: wl_vinput.py FIFO KEYMAP_FILE
"""
import array
import os
import socket
import struct
import sys
import time

WIDTH, HEIGHT = 1280, 1024


class Wayland:
    def __init__(self):
        path = os.path.join(os.environ["XDG_RUNTIME_DIR"], os.environ["WAYLAND_DISPLAY"])
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.connect(path)
        self.next_id = 2
        self.buf = b""
        self.globals = {}

    def new_id(self):
        i = self.next_id
        self.next_id += 1
        return i

    def send(self, obj, opcode, payload=b"", fds=()):
        msg = struct.pack("<IHH", obj, opcode, 8 + len(payload)) + payload
        if fds:
            self.sock.sendmsg(
                [msg], [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array.array("i", fds))]
            )
        else:
            self.sock.sendall(msg)

    @staticmethod
    def string(s):
        b = s.encode() + b"\0"
        return struct.pack("<I", len(b)) + b + b"\0" * (-len(b) % 4)

    def read_messages(self):
        data = self.sock.recv(65536)
        if not data:
            sys.exit("wl_vinput: compositor closed the connection")
        self.buf += data
        out = []
        while len(self.buf) >= 8:
            obj, opcode, size = struct.unpack("<IHH", self.buf[:8])
            if len(self.buf) < size:
                break
            out.append((obj, opcode, self.buf[8:size]))
            self.buf = self.buf[size:]
        return out

    def roundtrip(self, registry=None):
        cb = self.new_id()
        self.send(1, 0, struct.pack("<I", cb))  # wl_display.sync
        while True:
            for obj, opcode, body in self.read_messages():
                if obj == 1 and opcode == 0:  # wl_display.error
                    oid, code = struct.unpack("<II", body[:8])
                    msg = body[12:].split(b"\0")[0].decode(errors="replace")
                    sys.exit(f"wl_vinput: protocol error on {oid} code {code}: {msg}")
                if obj == registry and opcode == 0:  # wl_registry.global
                    name, n = struct.unpack("<II", body[:8])
                    iface = body[8 : 8 + n - 1].decode()
                    off = 8 + n + (-n % 4)
                    (version,) = struct.unpack("<I", body[off : off + 4])
                    self.globals[iface] = (name, version)
                if obj == cb and opcode == 0:
                    return

    def bind(self, registry, iface, version):
        if iface not in self.globals:
            sys.exit(f"wl_vinput: compositor has no {iface}")
        name, _ = self.globals[iface]
        oid = self.new_id()
        self.send(
            registry,
            0,
            struct.pack("<I", name) + self.string(iface) + struct.pack("<II", version, oid),
        )
        return oid


def main():
    fifo, keymap_path = sys.argv[1], sys.argv[2]
    wl = Wayland()
    registry = wl.new_id()
    wl.send(1, 1, struct.pack("<I", registry))  # wl_display.get_registry
    wl.roundtrip(registry)
    seat = wl.bind(registry, "wl_seat", 1)
    pmgr = wl.bind(registry, "zwlr_virtual_pointer_manager_v1", 1)
    kmgr = wl.bind(registry, "zwp_virtual_keyboard_manager_v1", 1)
    pointer = wl.new_id()
    wl.send(pmgr, 0, struct.pack("<II", seat, pointer))
    keyboard = wl.new_id()
    wl.send(kmgr, 0, struct.pack("<II", seat, keyboard))
    def upload_keymap(path):
        keymap = open(path, "rb").read() + b"\0"
        fd = os.memfd_create("keymap")
        os.write(fd, keymap)
        wl.send(keyboard, 0, struct.pack("<II", 1, len(keymap)), fds=[fd])  # xkb_v1
        os.close(fd)

    upload_keymap(keymap_path)
    wl.roundtrip()
    print("wl_vinput: virtual pointer and keyboard ready", flush=True)

    def now():
        return int(time.monotonic() * 1000) & 0xFFFFFFFF

    while True:
        with open(fifo) as f:
            for line in f:
                cmd = line.split()
                if not cmd:
                    continue
                if cmd[0] == "quit":
                    return
                if cmd[0] == "abs":
                    x, y = int(cmd[1]), int(cmd[2])
                    wl.send(pointer, 1, struct.pack("<IIIII", now(), x, y, WIDTH, HEIGHT))
                    wl.send(pointer, 4)  # frame
                elif cmd[0] == "button":
                    wl.send(pointer, 2, struct.pack("<III", now(), int(cmd[1]), int(cmd[2])))
                    wl.send(pointer, 4)
                elif cmd[0] == "key":
                    wl.send(keyboard, 1, struct.pack("<III", now(), int(cmd[1]), int(cmd[2])))
                elif cmd[0] == "mods":
                    wl.send(keyboard, 2, struct.pack("<IIII", *(int(v) for v in cmd[1:5])))
                elif cmd[0] == "keymap":
                    upload_keymap(cmd[1])
                else:
                    print(f"wl_vinput: unknown command {line.strip()}", flush=True)
                    continue
                wl.roundtrip()
                print(f"wl_vinput: {line.strip()}", flush=True)


if __name__ == "__main__":
    main()
