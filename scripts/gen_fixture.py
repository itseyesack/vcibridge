#!/usr/bin/env python3
"""Generate tests/fixtures/ap200_session.hex — a synthetic AP200 wire session.

The fixture is a fully synthetic, readable-hex recording of one diagnostic
session (Open -> Connect -> filter -> UDS request/response -> Ioctl -> Close)
encoded with the exact framing the driver uses (see docs/WIRE_PROTOCOL.md):
16-byte outer header, 20-byte inner RPC header, payload, CRC32-C
trailer over frame[16..len-4].

It exists so the codec tests do not depend on private Bluetooth captures:
every device identifier is a placeholder and every payload is invented.

Regenerate with:
    python3 scripts/gen_fixture.py > tests/fixtures/ap200_session.hex

Fixture format (parsed by tests/wire_fixture.rs):
  - '# tx' / '# rx' / '# corrupt' marker lines precede each frame's hex.
  - Other '#' lines and blank lines are ignored.
  - Hex lines (whitespace-separated bytes) belong to the last marker.
"""

import struct
import sys

MAGIC = b"\x55\x55\xaa\xaa"
MAGIC_U32 = 0xAAAA5555  # little-endian interpretation of the magic
DEVICE_CHANNEL = 0xFFFFFFFF
MIN_FRAME = 40

KIND_J2534 = 0
KIND_IOCTL = 1

# J2534 function opcodes
OP_OPEN, OP_CLOSE, OP_CONNECT, OP_DISCONNECT = 0x00, 0x01, 0x02, 0x03
OP_READ_MSGS, OP_WRITE_MSGS = 0x04, 0x05
OP_START_MSG_FILTER = 0x08
OP_READ_VERSION = 0x0B
# Ioctl opcodes
IOCTL_SET_CONFIG = 0x02
IOCTL_READ_VBATT = 0x03

ISO15765_PS = 0x8005
RX_START_OF_MESSAGE = 0x02
TX_FLAG_FRAME_PAD = 0x40
ERR_BUFFER_EMPTY = 0x10

# PassThruOpen handshake payload (verified constant, no device data).
OPEN_HANDSHAKE = bytes.fromhex("4a323533342d313a4d41584920464c415348000099996666")


def crc32c_ap200(data: bytes) -> int:
    """CRC32-C (poly 0x82F63B78 reflected), init 0, xorout 0."""
    crc = 0
    for b in data:
        crc ^= b
        for _ in range(8):
            crc = (crc >> 1) ^ 0x82F63B78 if crc & 1 else crc >> 1
    return crc


def frame(req_id: int, channel: int, kind: int, opcode: int, payload: bytes = b"") -> bytes:
    total = MIN_FRAME + len(payload)
    hdr_sum = (MAGIC_U32 + total + req_id) & 0xFFFFFFFF
    outer = MAGIC + struct.pack("<III", total, req_id, hdr_sum)
    inner = struct.pack("<IIIII", total - 20, req_id, channel, kind, opcode) + payload
    crc = crc32c_ap200(inner)
    return outer + inner + struct.pack("<I", crc)


def wire_msg(proto: int, data: bytes, rx_status: int = 0, tx_flags: int = 0,
             extra: int | None = None) -> bytes:
    """28-byte PASSTHRU_MSG header + 4-aligned data."""
    padded = (len(data) + 3) // 4 * 4
    rec_len = 28 + padded
    rec = bytearray(rec_len)
    struct.pack_into("<IIIIIII", rec, 0, rec_len, proto, rx_status, tx_flags,
                     0, len(data), rec_len - 28 if extra is None else extra)
    rec[28:28 + len(data)] = data
    return bytes(rec)


def u32(v: int) -> bytes:
    return struct.pack("<I", v)


def pad4(b: bytes) -> bytes:
    return b + b"\x00" * ((-len(b)) % 4)


def build_session() -> list[tuple[str, str, bytes]]:
    """Returns (direction, description, bytes) records."""
    s: list[tuple[str, str, bytes]] = []
    req = 0

    def tx(desc, channel, kind, opcode, payload=b""):
        nonlocal req
        req += 1
        s.append(("tx", f"req {req} — {desc}", frame(req, channel, kind, opcode, payload)))
        return req

    def rx(desc, req_id, status, payload=b"", channel=1):
        s.append(("rx", f"req {req_id} reply — {desc}",
                  frame(req_id, channel, status, 0, payload)))

    # 1. PassThruOpen handshake (device-wide channel).
    r = tx("PassThruOpen handshake (device channel)", DEVICE_CHANNEL, KIND_J2534,
           OP_OPEN, OPEN_HANDSHAKE)
    rx("OK, device id string", r, 0, pad4(b"AP200-DEMO00000000\x00"), DEVICE_CHANNEL)

    # 2. ReadVersion.
    r = tx("PassThruReadVersion (device channel)", DEVICE_CHANNEL, KIND_J2534, OP_READ_VERSION)
    rx("OK, firmware version string", r, 0, pad4(b"AP200-DEMO00000000 V2.31\x00"), DEVICE_CHANNEL)

    # 3. Connect: ISO15765 (wire proto 0x8005), flags 0, 500 kbit/s.
    r = tx("PassThruConnect ISO15765 500k", 1, KIND_J2534, OP_CONNECT,
           u32(ISO15765_PS) + u32(0) + u32(500000))
    rx("OK, channel id 1", r, 0, u32(1))

    # 4. Default J1962 pin routing (Autel SET_CONFIG 0x8001 -> 0x060E).
    r = tx("Ioctl SetConfig J1962_PINS=0x060E", 1, KIND_IOCTL, IOCTL_SET_CONFIG,
           u32(1) + u32(0x8001) + u32(0x060E))
    rx("OK", r, 0)

    # 5. Flow-control filter: pattern 0x07DF, FC origin 0x07EF.
    filt = u32(3)  # FLOW_CONTROL_FILTER
    filt += wire_msg(ISO15765_PS, bytes.fromhex("000007ff"), tx_flags=TX_FLAG_FRAME_PAD)
    filt += wire_msg(ISO15765_PS, bytes.fromhex("000007df"), tx_flags=TX_FLAG_FRAME_PAD)
    filt += wire_msg(ISO15765_PS, bytes.fromhex("000007ef30000000"), tx_flags=TX_FLAG_FRAME_PAD)
    r = tx("PassThruStartMsgFilter flow-control 07DF/07EF", 1, KIND_J2534,
           OP_START_MSG_FILTER, filt)
    rx("OK, hardware filter id 7", r, 0, u32(7))

    # 6. Write a UDS single-frame request: ReadDataByIdentifiers(0xF195).
    req_msg = bytes.fromhex("000007df0322f195")
    r = tx("PassThruWriteMsgs UDS 22 F1 90 (single frame)", 1, KIND_J2534,
           OP_WRITE_MSGS, u32(0x80000001) + u32(2000)
           + wire_msg(ISO15765_PS, req_msg))
    rx("OK, 1 message accepted", r, 0, u32(1))

    # 7. Read the multi-frame response (9-byte payload -> FF + CF).
    r = tx("PassThruReadMsgs (wait 2000 ms)", 1, KIND_J2534, OP_READ_MSGS,
           u32(1) + u32(2000))
    ff = wire_msg(ISO15765_PS, bytes.fromhex("000007ef100962f195414243"),
                  rx_status=RX_START_OF_MESSAGE)
    cf = wire_msg(ISO15765_PS, bytes.fromhex("000007ef2131323300000000"))
    rx("OK, 2 messages (FF + CF)", r, 0, u32(2) + ff + cf)

    # 8. Second read: queue empty.
    r = tx("PassThruReadMsgs (wait 2000 ms)", 1, KIND_J2534, OP_READ_MSGS,
           u32(1) + u32(2000))
    rx("ERR_BUFFER_EMPTY (0x10)", r, ERR_BUFFER_EMPTY)

    # 9. A corrupted frame: same request, one CRC byte flipped. The decoder
    # must reject it and resynchronise.
    bad = bytearray(frame(req + 1, DEVICE_CHANNEL, KIND_J2534, OP_READ_VERSION))
    bad[37] ^= 0xFF
    s.append(("corrupt", "req 9 — ReadVersion with a flipped CRC byte "
              "(decoder must skip and resync)", bytes(bad)))
    req += 1  # the corrupted frame consumed req id 9

    # 10. Retry of the request that was corrupted.
    r = tx("PassThruReadVersion retry (device channel)", DEVICE_CHANNEL, KIND_J2534,
           OP_READ_VERSION)
    rx("OK, firmware version string", r, 0, pad4(b"AP200-DEMO00000000 V2.31\x00"),
       DEVICE_CHANNEL)

    # 11. Battery voltage ioctl.
    r = tx("Ioctl ReadVBatt (device channel)", DEVICE_CHANNEL, KIND_IOCTL,
           IOCTL_READ_VBATT)
    rx("OK, 12400 mV", r, 0, u32(12400), DEVICE_CHANNEL)

    # 12. Disconnect and close.
    r = tx("PassThruDisconnect", 1, KIND_J2534, OP_DISCONNECT)
    rx("OK", r, 0)
    r = tx("PassThruClose (device channel)", DEVICE_CHANNEL, KIND_J2534, OP_CLOSE)
    rx("OK", r, 0, channel=DEVICE_CHANNEL)

    return s


def main() -> None:
    out = [
        "# Autel AP200 synthetic wire fixture — generated by scripts/gen_fixture.py.",
        "# Regenerate: python3 scripts/gen_fixture.py > tests/fixtures/ap200_session.hex",
        "#",
        "# A fully synthetic diagnostic session in readable hex: complete post-RFCOMM",
        "# AP200 frames (16B outer header, 20B inner RPC header, payload, CRC32-C",
        "# over frame[16..len-4]). All identifiers are placeholders; no real capture",
        "# data. See docs/WIRE_PROTOCOL.md for the wire protocol specification.",
        "#",
        "# '# tx' / '# rx' / '# corrupt' markers label the frame(s) that follow;",
        "# all '#' lines and whitespace are ignored by the parser.",
        "",
    ]
    for direction, desc, data in build_session():
        out.append(f"# {direction} {desc}")
        for i in range(0, len(data), 16):
            out.append(" ".join(f"{b:02x}" for b in data[i:i + 16]))
        out.append("")
    sys.stdout.write("\n".join(out))


if __name__ == "__main__":
    main()
