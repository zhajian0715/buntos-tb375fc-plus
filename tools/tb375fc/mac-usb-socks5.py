#!/usr/bin/env python3
"""Lightweight, zero-root SOCKS5 (TCP CONNECT + UDP ASSOCIATE) gateway on host Mac for TB375FC USB-NCM.

Listens on 0.0.0.0:10842 (so it survives en10 USB hotplug events without rebinding)
and strictly restricts clients to 172.16.42.0/24 (TB375FC USB-NCM) and 127.0.0.1.
"""

import asyncio
import ipaddress
import logging
import socket
import struct
import sys

LISTEN_HOST = "0.0.0.0"
LISTEN_PORT = 10842
ALLOWED_NETS = (
    ipaddress.ip_network("172.16.42.0/24"),
    ipaddress.ip_network("127.0.0.0/8"),
)

logging.basicConfig(
    level=logging.INFO,
    format="%(asctime)s [tb375fc-usb-socks5] %(levelname)s %(message)s",
)
log = logging.getLogger("tb375fc-usb-socks5")


def is_allowed_peer(ip_str: str) -> bool:
    try:
        addr = ipaddress.ip_address(ip_str)
        if isinstance(addr, ipaddress.IPv6Address) and addr.ipv4_mapped:
            addr = addr.ipv4_mapped
        return any(addr in net for net in ALLOWED_NETS)
    except ValueError:
        return False


async def pipe_stream(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
    try:
        while True:
            data = await reader.read(65536)
            if not data:
                break
            writer.write(data)
            await writer.drain()
    except Exception:
        pass
    finally:
        try:
            writer.close()
        except Exception:
            pass


def parse_socks5_addr(buf: bytes, offset: int = 0):
    if len(buf) < offset + 1:
        raise ValueError("short atyp")
    atyp = buf[offset]
    idx = offset + 1
    if atyp == 1:  # IPv4
        if len(buf) < idx + 6:
            raise ValueError("short ipv4")
        host = socket.inet_ntop(socket.AF_INET, buf[idx : idx + 4])
        idx += 4
    elif atyp == 3:  # Domain
        if len(buf) < idx + 1:
            raise ValueError("short domain len")
        dlen = buf[idx]
        idx += 1
        if len(buf) < idx + dlen + 2:
            raise ValueError("short domain")
        host = buf[idx : idx + dlen].decode("utf-8", errors="ignore")
        idx += dlen
    elif atyp == 4:  # IPv6
        if len(buf) < idx + 18:
            raise ValueError("short ipv6")
        host = socket.inet_ntop(socket.AF_INET6, buf[idx : idx + 16])
        idx += 16
    else:
        raise ValueError(f"unsupported atyp {atyp}")
    port = struct.unpack("!H", buf[idx : idx + 2])[0]
    idx += 2
    return host, port, idx


def pack_socks5_addr(ip_str: str, port: int) -> bytes:
    try:
        raw = socket.inet_pton(socket.AF_INET, ip_str)
        return b"\x01" + raw + struct.pack("!H", port)
    except OSError:
        raw = socket.inet_pton(socket.AF_INET6, ip_str)
        return b"\x04" + raw + struct.pack("!H", port)


class Socks5UdpRelay(asyncio.DatagramProtocol):
    """Per-session SOCKS5 UDP ASSOCIATE relay between TB375FC client and external UDP targets."""

    def __init__(self, client_ip: str, loop: asyncio.AbstractEventLoop):
        self.client_ip = client_ip
        self.loop = loop
        self.client_addr = None
        self.transport = None
        self.ext_transport = None

    def connection_made(self, transport):
        self.transport = transport

    def datagram_received(self, data: bytes, addr):
        if addr[0] != self.client_ip or len(data) < 4:
            return
        if data[2] != 0:  # FRAG != 0 not supported
            return
        self.client_addr = addr
        try:
            dst_host, dst_port, payload_idx = parse_socks5_addr(data, 3)
        except ValueError:
            return
        payload = data[payload_idx:]
        self.loop.create_task(self._forward_out(dst_host, dst_port, payload))

    async def _forward_out(self, dst_host: str, dst_port: int, payload: bytes):
        if self.ext_transport is None:
            return
        try:
            infos = await self.loop.getaddrinfo(dst_host, dst_port, family=socket.AF_INET, type=socket.SOCK_DGRAM)
            if not infos:
                return
            target = infos[0][4]
            self.ext_transport.sendto(payload, target)
        except Exception:
            pass

    def send_back(self, data: bytes, src_addr):
        if self.transport is None or self.client_addr is None:
            return
        try:
            hdr = b"\x00\x00\x00" + pack_socks5_addr(src_addr[0], src_addr[1])
            self.transport.sendto(hdr + data, self.client_addr)
        except Exception:
            pass


class ExternalUdpProtocol(asyncio.DatagramProtocol):
    def __init__(self, relay: Socks5UdpRelay):
        self.relay = relay

    def datagram_received(self, data: bytes, addr):
        self.relay.send_back(data, addr)


async def handle_client(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
    peer = writer.get_extra_info("peername")
    peer_ip = peer[0] if peer else ""
    if not is_allowed_peer(peer_ip):
        log.warning("Rejected unauthorized peer %s", peer)
        writer.close()
        return

    udp_transport = None
    ext_udp_transport = None
    try:
        hdr = await asyncio.wait_for(reader.readexactly(2), timeout=10)
        if hdr[0] != 5:
            return
        nmethods = hdr[1]
        methods = await asyncio.wait_for(reader.readexactly(nmethods), timeout=10)
        if 0 not in methods:
            writer.write(b"\x05\xff")
            await writer.drain()
            return
        writer.write(b"\x05\x00")
        await writer.drain()

        req_head = await asyncio.wait_for(reader.readexactly(4), timeout=15)
        if req_head[0] != 5:
            return
        cmd = req_head[1]
        atyp = req_head[3]
        if atyp == 1:
            rest = await asyncio.wait_for(reader.readexactly(6), timeout=10)
        elif atyp == 3:
            dlen_b = await asyncio.wait_for(reader.readexactly(1), timeout=10)
            rest = dlen_b + await asyncio.wait_for(reader.readexactly(dlen_b[0] + 2), timeout=10)
        elif atyp == 4:
            rest = await asyncio.wait_for(reader.readexactly(18), timeout=10)
        else:
            writer.write(b"\x05\x08\x00\x01\x00\x00\x00\x00\x00\x00")
            await writer.drain()
            return

        dst_host, dst_port, _ = parse_socks5_addr(bytes([atyp]) + rest, 0)

        if cmd == 1:  # TCP CONNECT
            try:
                rem_reader, rem_writer = await asyncio.wait_for(
                    asyncio.open_connection(dst_host, dst_port), timeout=12
                )
            except Exception:
                writer.write(b"\x05\x05\x00\x01\x00\x00\x00\x00\x00\x00")
                await writer.drain()
                return

            sockname = rem_writer.get_extra_info("sockname")
            bind_ip = sockname[0] if sockname and ":" not in sockname[0] else "0.0.0.0"
            bind_port = sockname[1] if sockname else 0
            writer.write(b"\x05\x00\x00" + pack_socks5_addr(bind_ip, bind_port))
            await writer.drain()

            await asyncio.gather(
                pipe_stream(reader, rem_writer),
                pipe_stream(rem_reader, writer),
            )
        elif cmd == 3:  # UDP ASSOCIATE
            loop = asyncio.get_running_loop()
            local_ip = writer.get_extra_info("sockname")[0]
            if ":" in local_ip or local_ip == "0.0.0.0":
                local_ip = "172.16.42.2"
            relay = Socks5UdpRelay(peer_ip, loop)
            udp_transport, _ = await loop.create_datagram_endpoint(
                lambda: relay, local_addr=(local_ip, 0)
            )
            ext_udp_transport, _ = await loop.create_datagram_endpoint(
                lambda: ExternalUdpProtocol(relay), local_addr=("0.0.0.0", 0)
            )
            relay.ext_transport = ext_udp_transport
            udp_port = udp_transport.get_extra_info("sockname")[1]
            writer.write(b"\x05\x00\x00" + pack_socks5_addr(local_ip, udp_port))
            await writer.drain()
            # Keep UDP relay alive until TCP control socket closes
            while await reader.read(1024):
                pass
        else:
            writer.write(b"\x05\x07\x00\x01\x00\x00\x00\x00\x00\x00")
            await writer.drain()
    except Exception:
        pass
    finally:
        if udp_transport is not None:
            udp_transport.close()
        if ext_udp_transport is not None:
            ext_udp_transport.close()
        try:
            writer.close()
        except Exception:
            pass


async def main() -> None:
    server = await asyncio.start_server(
        handle_client, LISTEN_HOST, LISTEN_PORT, reuse_address=True
    )
    log.info("Listening on %s:%d (allowed: 172.16.42.0/24, 127.0.0.0/8)", LISTEN_HOST, LISTEN_PORT)
    async with server:
        await server.serve_forever()


if __name__ == "__main__":
    try:
        asyncio.run(main())
    except KeyboardInterrupt:
        sys.exit(0)
