"""JNY-24 DHCPv4 client on the disposable QEMU LAN. Never configure the host."""
import os
from pathlib import Path
import socket
import struct
import sys
import time

from journey import check


CLIENT = bytes.fromhex("025400240001")
SERVER = socket.inet_aton("192.168.10.1")
ZERO = bytes(4)
BROADCAST = b"\xff" * 4
ALL_MACS = b"\xff" * 6
COOKIE = b"\x63\x82\x53\x63"
DISCOVER, OFFER, REQUEST, ACK, NAK = 1, 2, 3, 5, 6


def request(xid, offered=None, router=None):
    # SELECTING uses options 50/54. RENEWING uses ciaddr and unicast only.
    source = offered if router else ZERO
    destination = SERVER if router else BROADCAST
    bootp = struct.pack("!BBBB4sHH4s12x16s192x", 1, 1, 6, 0, xid, 0,
                        0 if router else 0x8000, source, CLIENT)
    options = bytes([53, 1, REQUEST if offered else DISCOVER, 55, 4, 1, 3, 6, 66])
    if offered and not router:
        options += b"\x32\x04" + offered + b"\x36\x04" + SERVER
    payload = (bootp + COOKIE + options + b"\xff").ljust(300, b"\0")
    # IPv4 permits a zero UDP checksum. Compute the IPv4 header checksum.
    udp = struct.pack("!HHHH", 68, 67, 8 + len(payload), 0) + payload
    header = struct.pack("!BxH4xBBH4s4s", 0x45, 20 + len(udp), 64, 17, 0, source, destination)
    total = sum(struct.unpack("!10H", header))
    while total >> 16:
        total = (total & 0xffff) + (total >> 16)
    ip = header[:10] + struct.pack("!H", total ^ 0xffff) + header[12:]
    return (router or ALL_MACS) + CLIENT + b"\x08\x00" + ip + udp


def options(data):
    result = {}
    while data:
        code, data = data[0], data[1:]
        if code == 255:
            return result
        if code == 0:
            continue
        check(data and len(data) > data[0] and code not in result, f"invalid DHCP option {code}")
        size = data[0]
        result[code], data = data[1:1 + size], data[1 + size:]
    raise AssertionError("missing DHCP end option")


def reply(frame, xid):
    if frame[12:14] != b"\x08\x00" or len(frame) < 42 or frame[23] != 17:
        return None
    ihl = (frame[14] & 15) * 4
    udp = frame[14 + ihl:]
    if len(udp) < 248 or udp[:4] != struct.pack("!HH", 67, 68):
        return None
    data = udp[8:]
    if data[4:8] != xid or data[28:34] != CLIENT:
        return None
    size = int.from_bytes(udp[4:6], "big")
    check(frame[14] >> 4 == 4 and ihl >= 20 and frame[26:30] == SERVER
          and 248 <= size <= len(udp) and ihl + size == int.from_bytes(frame[16:18], "big"),
          "unexpected DHCP reply source or lengths")
    check(data[:3] == b"\x02\x01\x06" and data[236:240] == COOKIE, "invalid BOOTP reply")
    return data[16:20], options(data[240:size - 8])


def exchange(sock, xid, expected, offered=None, router=None):
    packet = request(xid, offered, router)
    kind = OFFER if not offered else ACK
    label = "renewal ACK" if router else "ACK" if offered else "OFFER"
    for _ in range(5):
        sock.send(packet)
        deadline = time.monotonic() + 3
        while (remaining := deadline - time.monotonic()) > 0:
            sock.settimeout(remaining)
            try:
                frame, address = sock.recvfrom(2048)
            except TimeoutError:
                break
            if address[2] == socket.PACKET_OUTGOING:
                continue
            # The guest may need ARP to deliver the unicast renewal ACK.
            # Answer only its query for this lease, without adding a host IP.
            if (router and frame[12:22] == bytes.fromhex("0806 0001 0800 0604 0001")
                    and frame[22:32] == router + SERVER and frame[38:42] == offered):
                sock.send(router + CLIENT + frame[12:20] + b"\x00\x02"
                          + CLIENT + offered + router + SERVER)
                continue
            result = reply(frame, xid)
            if result is None:
                continue
            ip, opts = result
            check(opts.get(53) != bytes([NAK]), f"DHCPNAK while waiting for {label}")
            if offered and not router and opts.get(53) == bytes([OFFER]):
                continue  # A delayed duplicate from the same acquisition.
            check(opts.get(53) == bytes([kind]), f"expected DHCP {label}")
            check(frame[:6] == (CLIENT if router else ALL_MACS)
                  and frame[30:34] == (offered if router else BROADCAST),
                  f"wrong destination for {label}")
            check(not router or frame[6:12] == router, "renewal ACK came from another MAC")
            # Both pinned releases allocate offsets modulo (pool end - start).
            check(socket.inet_aton("192.168.10.140") <= ip < socket.inet_aton("192.168.10.160"),
                  f"{label} outside the configured DHCP pool")
            check(not offered or ip == offered, f"{label} changed the lease address")
            for code, value in expected.items():
                check(opts.get(code) == value, f"{label} DHCP option {code} mismatch")
            return ip, frame[6:12]
    raise AssertionError(f"timed out waiting for DHCP {label}")


def main(pid, tap, stage):
    check(stage in ("installed", "upgraded", "mutated", "pending", "restored"), "unknown stage")
    cmdline = Path(f"/proc/{int(pid)}/cmdline").read_bytes().split(b"\0")
    check(b"lkit-compat-24" in cmdline and b"tap,id=lan,ifname=lkitlan0,script=no,downscript=no" in cmdline,
          "requires the JNY-24 QEMU process")
    link = Path("/sys/class/net/lkitlan0")
    check(tap == link.name and int((link / "tun_flags").read_text(), 0) & 2
          and not (link / "master").exists(), "requires the standalone QEMU LAN TAP")
    lease = 600 if stage == "mutated" else 1800
    expected = {
        1: socket.inet_aton("255.255.255.0"), 3: SERVER, 6: SERVER, 54: SERVER,
        51: struct.pack("!I", lease), 66: None if stage == "mutated" else b"boot.lkit-journey.test",
    }
    print(f"JNY-24 {stage}: acquiring DHCPv4 lease on {tap}", flush=True)
    # Protocol zero disables reception until bind restricts ETH_P_ALL to this TAP.
    with socket.socket(socket.AF_PACKET, socket.SOCK_RAW, 0) as sock:
        sock.bind((tap, 3))
        xid = os.urandom(4)
        ip, _ = exchange(sock, xid, expected)
        _, router = exchange(sock, xid, expected, ip)
        # Landscape records lease start in whole seconds. Advance that clock
        # before forcing a distinct renewal transaction well before T1.
        time.sleep(1)
        renew_xid = bytes([xid[0] ^ 1]) + xid[1:]
        exchange(sock, renew_xid, expected, ip, router)
    print(f"PASS: {stage} DHCPv4 acquired and renewed {socket.inet_ntoa(ip)}/24 "
          f"gateway=DNS=192.168.10.1 lease={lease}s")


if __name__ == "__main__":
    main(*sys.argv[1:])
