#!/usr/bin/env python3
"""Derive verification statistics from an AP200 btsnoop capture.

Emits only aggregate numbers (counts, opcode histogram, length ranges, CRC
pass rates) -- never payload bytes -- so the output is safe to publish while
the raw capture is not.

Usage: python3 scripts/capture_stats.py /path/to/capture.btsnoop [...]
"""
import struct
import sys
from collections import Counter, defaultdict

MAGIC = bytes([0x55, 0x55, 0xAA, 0xAA])
CRC_POLY = 0x82F63B78


def crc32c(data: bytes) -> int:
    crc = 0
    for b in data:
        crc ^= b
        for _ in range(8):
            crc = (crc >> 1) ^ (CRC_POLY if crc & 1 else 0)
    return crc


def _rfcomm_split(pkt: bytes):
    """ACL -> L2CAP -> RFCOMM UIH payload, or None."""
    if not pkt or pkt[0] != 0x02 or len(pkt) < 9:
        return None
    acl_len = struct.unpack("<H", pkt[3:5])[0]
    l2 = pkt[5 : 5 + min(acl_len, len(pkt) - 5)]
    if len(l2) < 4:
        return None
    if struct.unpack("<H", l2[2:4])[0] < 0x0040:
        return None
    rf = l2[4:]
    if len(rf) < 3:
        return None
    hdr, info_len = 3, rf[2] >> 1
    if (rf[2] & 1) == 0:
        if len(rf) < 4:
            return None
        info_len = (rf[2] >> 1) | (rf[3] << 7)
        hdr = 4
    if rf[1] & 0x10 and len(rf) > hdr:
        hdr += 1
    if info_len and len(rf) > hdr:
        return rf[hdr : hdr + info_len]
    return None


def _walk(blob: bytes, layout: str):
    """Yield (direction, payload) using one record-header layout.

    layout 'std'    : ts(8) orig(4) incl(4) flags(4) drops(4)  [btsnoop v1]
    layout 'btsnooz': orig(4) incl(4) flags(4) drops(4) ts(8)  [Android dump]
    """
    p = 16
    while p + 24 <= len(blob):
        if layout == "std":
            _ts, orig, incl, flags, _drops = struct.unpack(">qIIii", blob[p : p + 24])
        else:
            orig, incl, flags, _drops, _ts = struct.unpack(">IIiiq", blob[p : p + 24])
        if incl == 0 or incl > max(orig, 0) + 65536 or p + 24 + incl > len(blob):
            return
        pkt = blob[p + 24 : p + 24 + incl]
        p += 24 + incl
        payload = _rfcomm_split(pkt)
        if payload is not None:
            # flags bit0 = direction (0 sent, 1 received) in both layouts;
            # bit1 marks HCI command/event records, which carry no RFCOMM data.
            yield ("rx" if flags & 1 else "tx"), payload


def rfcomm_payloads(blob: bytes):
    """Yield (direction, payload), auto-selecting the record layout that
    actually parses this capture (standard btsnoop vs Android btsnooz)."""
    best, best_score = None, -1
    for layout in ("std", "btsnooz"):
        try:
            cand = list(_walk(blob, layout))
        except (struct.error, IndexError):
            continue
        # Score by how much of the file decoded into RFCOMM payload.
        score = sum(len(p) for _, p in cand)
        if score > best_score:
            best, best_score = cand, score
    if best is None:
        return []
    return best


def decode_frames(stream: bytes):
    """Resync on MAGIC and yield frame byte-strings from a byte stream."""
    i = 0
    while True:
        j = stream.find(MAGIC, i)
        if j < 0:
            return
        if j + 8 > len(stream):
            return
        total = struct.unpack("<I", stream[j + 4 : j + 8])[0]
        if total < 40 or j + total > len(stream):
            i = j + 4
            continue
        yield stream[j : j + total]
        i = j + total


OPCODES = {
    2: "Connect",
    3: "Disconnect",
    4: "ReadMsgs",
    5: "WriteMsgs",
    8: "StartMsgFilter",
    9: "StopMsgFilter",
    0x0B: "ReadVersion",
}
IOCTLS = {
    0x01: "SET_CONFIG",
    0x02: "GET_CONFIG",
    0x03: "READ_VBATT",
    0x05: "READ_PROT_COL_PARAMS",
    0x0A: "SET_PGM_VOLTAGE",
    0x0100: "CLEAR_BUFFER",
    0x0101: "READ_BATTERY",
    0x0200: "START_PERIODIC",
    0x0201: "STOP_PERIODIC",
    0x8001: "SET_PIN_SETTINGS?",
    0x8004: "CAN_RAW",
    0x8005: "CAN_ISOTP",
    0x8007: "GET_DEVICE_INFO",
}


def main(paths):
    for path in paths:
        blob = open(path, "rb").read()
        per_dir = defaultdict(bytearray)
        records = 0
        for direction, payload in rfcomm_payloads(blob):
            per_dir[direction].extend(payload)
            records += 1

        print(f"\n## {path}")
        print(f"RFCOMM payload records: {records}")

        grand = Counter()
        for direction in ("tx", "rx"):
            stream = bytes(per_dir[direction])
            frames = list(decode_frames(stream))
            hdr_ok = crc_ok = 0
            kinds = Counter()
            lens = []
            for f in frames:
                total = struct.unpack("<I", f[4:8])[0]
                req_id = struct.unpack("<I", f[8:12])[0]
                hdr_sum = struct.unpack("<I", f[12:16])[0]
                if hdr_sum == (0xAAAA5555 + total + req_id) & 0xFFFFFFFF:
                    hdr_ok += 1
                if len(f) >= 8 and struct.unpack("<I", f[-4:])[0] == crc32c(f[16:-4]):
                    crc_ok += 1
                if len(f) >= 36:
                    kind = struct.unpack("<I", f[28:32])[0]
                    op = struct.unpack("<I", f[32:36])[0]
                    name = (IOCTLS if kind == 1 else OPCODES).get(op)
                    kinds[f"{'ioctl' if kind == 1 else 'call'}:{op:#x}"
                          + (f" {name}" if name else "")] += 1
                lens.append(total)
            grand[direction] = len(frames)
            print(f"\n{direction.upper()} ({len(stream)} bytes): "
                  f"{len(frames)} frames, header-sum valid {hdr_ok}, CRC32-C valid {crc_ok}")
            if lens:
                print(f"  frame length: min {min(lens)}, max {max(lens)}, "
                      f"mean {sum(lens) // len(lens)}")
            for k, n in kinds.most_common():
                print(f"  {k:34s} x{n}")


if __name__ == "__main__":
    main(sys.argv[1:])
