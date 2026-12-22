"""Give a program TAP interfaces in a network namespace of their own.

connect PORTS EMULATOR ...   run QEMU with one TAP queue for each local Ethernet peer
host ADDRESS PROGRAM ...     run a program whose standard input is the other end of ADDRESS/16
"""
import ctypes
import fcntl
import os
import selectors
import signal
import socket
import struct
import sys


TUNSETIFF = 0x400454CA
IFF_TAP = 0x0002
IFF_NO_PI = 0x1000
IFF_MULTI_QUEUE = 0x0100
SIOCGIFFLAGS = 0x8913
SIOCSIFFLAGS = 0x8914
SIOCSIFADDR = 0x8916
SIOCSIFNETMASK = 0x891C
IFF_UP = 0x0001
SOL_PACKET = 263
PACKET_IGNORE_OUTGOING = 23
ETHERTYPE = 0x88B5
PR_SET_PDEATHSIG = 1


def open_tap(name, queues):
    request = struct.pack("16sH22x", name.encode(), IFF_TAP | IFF_NO_PI | queues)
    tap = os.open("/dev/net/tun", os.O_RDWR)
    fcntl.ioctl(tap, TUNSETIFF, request)
    ipv6 = f"/proc/sys/net/ipv6/conf/{name}/disable_ipv6"
    if os.path.exists(ipv6):
        with open(ipv6, "w", encoding="ascii") as control:
            control.write("1")
    return tap


def bring_up(name):
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as control:
        request = struct.pack("16sH22x", name.encode(), 0)
        current = fcntl.ioctl(control, SIOCGIFFLAGS, request)
        flags = struct.unpack_from("H", current, 16)[0] | IFF_UP
        fcntl.ioctl(control, SIOCSIFFLAGS, struct.pack("16sH22x", name.encode(), flags))


def set_address(name, address):
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as control:
        for call, value in ((SIOCSIFADDR, address), (SIOCSIFNETMASK, "255.255.0.0")):
            packed = socket.inet_aton(value)
            request = struct.pack("16sH2x4s16x", name.encode(), socket.AF_INET, packed)
            fcntl.ioctl(control, call, request)


def open_lane(lane, peer_fd):
    # Separate interfaces give each lane a deterministic peer without routing host traffic.
    name = f"bedrock{lane}"
    tap = open_tap(name, IFF_MULTI_QUEUE)
    os.set_inheritable(tap, True)
    bring_up(name)
    ethernet = socket.socket(socket.AF_PACKET, socket.SOCK_RAW, 0)
    ethernet.setsockopt(SOL_PACKET, PACKET_IGNORE_OUTGOING, 1)
    ethernet.bind((name, ETHERTYPE))
    peer = socket.socket(fileno=peer_fd)
    peer.set_inheritable(False)
    ethernet.settimeout(1)
    peer.settimeout(1)
    return tap, ethernet, peer


def relay(lanes, parent):
    # Keep the TAP descriptors until the selector stops listening on their interfaces.
    os.close(1)
    with selectors.DefaultSelector() as selector:
        for _, ethernet, peer in lanes:
            selector.register(ethernet, selectors.EVENT_READ, peer)
            selector.register(peer, selectors.EVENT_READ, ethernet)
        while os.getppid() == parent:
            for key, _ in selector.select(timeout=1):
                frame = key.fileobj.recv(2048)
                if key.data.send(frame) != len(frame):
                    raise OSError("incomplete Ethernet frame relay")


def enter_namespace(options, *arguments):
    os.execvp("unshare", [
        "unshare", "--user", "--map-root-user", "--net", *options,
        sys.executable, __file__, *arguments
    ])


def enter_as_host(parent, *arguments):
    # `unshare` ends with the parent, its child with `unshare`, and the namespace with that child.
    if ctypes.CDLL(None, use_errno=True).prctl(PR_SET_PDEATHSIG, signal.SIGKILL, 0, 0, 0) != 0:
        raise OSError(ctypes.get_errno(), "cannot follow the parent's end")
    if os.getppid() != parent:
        raise OSError("the parent has ended")
    enter_namespace(["--pid", "--fork", "--kill-child"], "inside", *arguments)


def run_as_host(address, program):
    tap = open_tap("bedrock0", 0)
    set_address("bedrock0", address)
    bring_up("bedrock0")
    bring_up("lo")
    os.dup2(tap, 0)
    os.execv(program[0], program)


def main():
    parent = os.getppid()
    mode, peers, emulator = sys.argv[1:4]
    if mode == "host":
        enter_as_host(parent, *sys.argv[2:])
    if mode == "inside":
        run_as_host(peers, sys.argv[3:])
    endpoints = [int(value) for value in peers.split(":")]
    if mode == "connect":
        sockets = []
        for port in endpoints:
            peer = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
            peer.connect(("127.0.0.1", port))
            peer.set_inheritable(True)
            sockets.append(peer)
        fds = ":".join(str(peer.fileno()) for peer in sockets)
        enter_namespace([], "relay", fds, emulator, *sys.argv[4:])
    lanes = [open_lane(lane, fd) for lane, fd in enumerate(endpoints)]
    parent = os.getpid()
    if os.fork() == 0:
        try:
            relay(lanes, parent)
        except OSError as error:
            print(f"Ethernet peer failed: {error}", file=sys.stderr)
            os._exit(1)
        os._exit(0)
    fds = ":".join(str(tap) for tap, _, _ in lanes)
    network = f"tap,id=wizardnet,fds={fds},vhost=off"
    args = [network if arg == "BEDROCK_NETWORK_TAP" else arg for arg in sys.argv[4:]]
    os.execv(emulator, [emulator, *args])


if __name__ == "__main__":
    try:
        main()
    except OSError as error:
        sys.exit(f"Cannot start the isolated TAP peer: {error}")
