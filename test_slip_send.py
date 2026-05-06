#!/usr/bin/env python3
"""
Test script that sends SLIP-encoded IP packets to /dev/ttyACM0.
"""

import serial
import struct
import time

# SLIP framing constants
SLIP_END = 0xC0
SLIP_ESC = 0xDB
SLIP_ESC_END = 0xDC
SLIP_ESC_ESC = 0xDD


def slip_encode(data: bytes) -> bytes:
    """SLIP-encode a packet."""
    encoded = bytearray()
    for byte in data:
        if byte == SLIP_END:
            encoded.append(SLIP_ESC)
            encoded.append(SLIP_ESC_END)
        elif byte == SLIP_ESC:
            encoded.append(SLIP_ESC)
            encoded.append(SLIP_ESC_ESC)
        else:
            encoded.append(byte)
    encoded.append(SLIP_END)
    return bytes(encoded)


def slip_decode(data: bytes) -> bytes:
    """SLIP-decode a packet (strips trailing END byte)."""
    decoded = bytearray()
    i = 0
    while i < len(data):
        if data[i] == SLIP_END:
            break
        elif data[i] == SLIP_ESC:
            i += 1
            if i < len(data):
                if data[i] == SLIP_ESC_END:
                    decoded.append(SLIP_END)
                elif data[i] == SLIP_ESC_ESC:
                    decoded.append(SLIP_ESC)
        else:
            decoded.append(data[i])
        i += 1
    return bytes(decoded)


def ipv4_checksum(header: bytes) -> int:
    """Compute IPv4 header checksum."""
    if len(header) % 2 != 0:
        header = header + b'\x00'
    s = 0
    for i in range(0, len(header), 2):
        w = (header[i] << 8) + header[i + 1]
        s += w
    while s >> 16:
        s = (s & 0xFFFF) + (s >> 16)
    return ~s & 0xFFFF


def build_udp_ipv4_packet(src_ip: str, dst_ip: str, src_port: int, dst_port: int, payload: bytes) -> bytes:
    """Build a minimal IPv4/UDP packet."""
    src = bytes(int(x) for x in src_ip.split('.'))
    dst = bytes(int(x) for x in dst_ip.split('.'))

    udp_length = 8 + len(payload)
    ip_total_length = 20 + udp_length

    # IPv4 header (no options)
    ip_header = struct.pack('!BBHHHBBH4s4s',
        0x45,               # version=4, IHL=5
        0x00,               # DSCP/ECN
        ip_total_length,    # total length
        0x0000,             # identification
        0x4000,             # flags=DF, fragment offset=0
        64,                 # TTL
        17,                 # protocol = UDP
        0x0000,             # checksum (placeholder)
        src,                # source IP
        dst,                # dest IP
    )

    # Compute and insert checksum
    chksum = ipv4_checksum(ip_header)
    ip_header = ip_header[:10] + struct.pack('!H', chksum) + ip_header[12:]

    # UDP header (checksum=0, optional for IPv4)
    udp_header = struct.pack('!HHHH',
        src_port,
        dst_port,
        udp_length,
        0x0000,  # checksum (0 = not used)
    )

    return ip_header + udp_header + payload


def main():
    port = '/dev/ttyACM2'
    baud = 115200  # CDC ACM ignores baud rate but serial module requires it

    print(f"Opening {port}...")
    ser = serial.Serial(port, baud, timeout=1)
    time.sleep(0.5)  # let device settle

    # Build a test UDP packet: 10.0.0.100:1234 -> 10.0.0.50:5683 (CoAP port)
    payload = b'Hello from USB!'
    packet = build_udp_ipv4_packet('10.0.0.100', '10.0.0.50', 1234, 5683, payload)

    print(f"IPv4 packet ({len(packet)} bytes): {packet.hex()}")

    # SLIP-encode it
    slip_frame = slip_encode(packet)
    print(f"SLIP frame ({len(slip_frame)} bytes): {slip_frame.hex()}")

    # Send it
    print(f"Sending SLIP frame to {port}...")
    ser.write(slip_frame)
    ser.flush()
    print("Sent!")

    # Try to read any response
    print("Waiting for response...")
    time.sleep(2)
    response = ser.read(4096)
    if response:
        print(f"Received ({len(response)} bytes): {response.hex()}")
        decoded = slip_decode(response)
        print(f"SLIP decoded ({len(decoded)} bytes): {decoded.hex()}")
    else:
        print("No response received.")

    ser.close()


if __name__ == '__main__':
    main()
