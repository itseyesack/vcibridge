#!/usr/bin/env python3
"""
Mercedes-Benz W211 (OM648 CDI3) & Sprinter (T1N K-Line Pin-Mux) J2534 Client
============================================================================
Loads the compiled `vcibridge` shared library (`libvcibridge.dylib`,
`libvcibridge.so`, or `vcibridge.dll`) via `ctypes` and exercises the
complete SAE J2534-1 + J2534-2 electronic pin-switching workflow through
the `vcibridge-manager` bridge (`127.0.0.1:25340`) or direct serial link:

  1. PassThruOpen + PassThruReadVersion + PassThruIoctl(READ_VBATT)
  2. W211.026 OM648 CDI3 (ISO15765_PS 0x8005 @ 500 kbps, Pins 6 & 14):
     - FLOW_CONTROL_FILTER (0x07E8 -> 0x07E0)
     - Hardware-offloaded PassThruStartPeriodicMsg (3E TesterPresent)
     - KWP-on-CAN 1A 87 (ReadEcuIdentification -> A 002 446 14 40)
  3. Sprinter Engine CDI (ISO14230_PS 0x8003 @ 10416 bps, OBD Pin 7 = 0x0700):
     - SET_CONFIG(J1962_PINS = 0x8001, 0x0700)
     - FAST_INIT (81 12 F3 81 0A)
  4. Sprinter ESP/ABS (ISO14230_PS 0x8003 @ 10416 bps, OBD Pin 11 = 0x0B00):
     - SET_CONFIG(J1962_PINS = 0x8001, 0x0B00)
     - FAST_INIT (81 20 F3 81 15)
"""

import ctypes
import os
import platform
import struct
import sys

# J2534-1 / J2534-2 constants
ISO9141_PS = 0x8002
ISO14230_PS = 0x8003
CAN_PS = 0x8004
ISO15765_PS = 0x8005

PASS_FILTER = 0x01
FLOW_CONTROL_FILTER = 0x03

SET_CONFIG = 0x02
READ_VBATT = 0x03
FAST_INIT = 0x05

J1962_PINS = 0x8001
ISO15765_FRAME_PAD = 0x00000040
CAN_ID_BOTH = 0x00000800
ISO9141_K_LINE_ONLY = 0x00001000
ISO9141_NO_CHECKSUM = 0x00000200


class PASSTHRU_MSG(ctypes.Structure):
    _fields_ = [
        ("ProtocolID", ctypes.c_uint32),
        ("RxStatus", ctypes.c_uint32),
        ("TxFlags", ctypes.c_uint32),
        ("Timestamp", ctypes.c_uint32),
        ("DataSize", ctypes.c_uint32),
        ("ExtraDataIndex", ctypes.c_uint32),
        ("Data", ctypes.c_uint8 * 4128),
    ]

    @classmethod
    def from_bytes(cls, proto: int, payload: bytes, tx_flags: int = 0) -> "PASSTHRU_MSG":
        msg = cls()
        msg.ProtocolID = proto
        msg.TxFlags = tx_flags
        msg.DataSize = len(payload)
        for i, b in enumerate(payload):
            msg.Data[i] = b
        return msg

    def to_bytes(self) -> bytes:
        return bytes(self.Data[: self.DataSize])


class SCONFIG(ctypes.Structure):
    _fields_ = [
        ("Parameter", ctypes.c_uint32),
        ("Value", ctypes.c_uint32),
    ]


class SCONFIG_LIST(ctypes.Structure):
    _fields_ = [
        ("NumOfParams", ctypes.c_uint32),
        ("ConfigPtr", ctypes.POINTER(SCONFIG)),
    ]


def load_j2534_lib() -> ctypes.CDLL:
    root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    sysname = platform.system().lower()
    if sysname == "darwin":
        libname = "libvcibridge.dylib"
    elif sysname == "windows":
        libname = "vcibridge.dll"
    else:
        libname = "libvcibridge.so"
    path = os.path.join(root, "target", "debug", libname)
    if not os.path.exists(path):
        raise FileNotFoundError(f"Build the library first (`cargo build`): {path}")
    return ctypes.CDLL(path)


def set_j1962_pins(lib: ctypes.CDLL, ch: int, pins_value: int) -> int:
    cfg = SCONFIG(Parameter=J1962_PINS, Value=pins_value)
    cfg_list = SCONFIG_LIST(NumOfParams=1, ConfigPtr=ctypes.pointer(cfg))
    return lib.PassThruIoctl(
        ctypes.c_ulong(ch),
        ctypes.c_ulong(SET_CONFIG),
        ctypes.byref(cfg_list),
        None,
    )


def main() -> int:
    lib = load_j2534_lib()

    # 1. PassThruOpen
    dev_id = ctypes.c_ulong(0)
    rc = lib.PassThruOpen(None, ctypes.byref(dev_id))
    assert rc == 0, f"PassThruOpen failed: rc={rc}"

    # 2. PassThruReadVersion
    fw = ctypes.create_string_buffer(80)
    dll = ctypes.create_string_buffer(80)
    api = ctypes.create_string_buffer(80)
    rc = lib.PassThruReadVersion(dev_id, fw, dll, api)
    assert rc == 0, f"PassThruReadVersion failed: rc={rc}"
    print(f"[J2534] Opened dev={dev_id.value} | FW={fw.value.decode()} | API={api.value.decode()}")

    # 3. READ_VBATT
    mv = ctypes.c_ulong(0)
    rc = lib.PassThruIoctl(dev_id, ctypes.c_ulong(READ_VBATT), None, ctypes.byref(mv))
    assert rc == 0, f"READ_VBATT failed: rc={rc}"
    print(f"[J2534] Battery Voltage: {mv.value} mV ({mv.value / 1000.0:.2f} V)")

    # 4. W211.026 OM648 CDI3 over ISO15765_PS (0x8005 @ 500 kbps, Pins 6 & 14)
    ch_can = ctypes.c_ulong(0)
    rc = lib.PassThruConnect(
        dev_id,
        ctypes.c_ulong(ISO15765_PS),
        ctypes.c_ulong(CAN_ID_BOTH),
        ctypes.c_ulong(500000),
        ctypes.byref(ch_can),
    )
    assert rc == 0, f"ISO15765_PS connect failed: rc={rc}"
    set_j1962_pins(lib, ch_can.value, 0x060E)

    # Note: In our FFI layer, PassThruStartMsgFilter takes dword pointers (Mask, Pattern, FlowControl)
    mask_dw = ctypes.c_ulong(0xFFFFFFFF)
    pat_dw = ctypes.c_ulong(0x000007E8)
    fc_dw = ctypes.c_ulong(0x000007E0)
    filt_id = ctypes.c_ulong(0)
    rc = lib.PassThruStartMsgFilter(
        ch_can,
        ctypes.c_ulong(FLOW_CONTROL_FILTER),
        ctypes.byref(mask_dw),
        ctypes.byref(pat_dw),
        ctypes.byref(fc_dw),
        ctypes.byref(filt_id),
    )
    assert rc == 0, f"StartMsgFilter failed: rc={rc}"

    # Start & stop hardware-offloaded periodic TesterPresent (07E0 3E)
    tp_msg = PASSTHRU_MSG.from_bytes(ISO15765_PS, b"\x00\x00\x07\xE0\x3E", ISO15765_FRAME_PAD)
    per_id = ctypes.c_ulong(0)
    rc = lib.PassThruStartPeriodicMsg(
        ch_can, ctypes.byref(tp_msg), ctypes.byref(per_id), ctypes.c_ulong(2000)
    )
    assert rc == 0, f"StartPeriodicMsg failed: rc={rc}"
    rc = lib.PassThruStopPeriodicMsg(ch_can, per_id)
    assert rc == 0, f"StopPeriodicMsg failed: rc={rc}"

    # Send 1A 87 (ReadEcuIdentification)
    tx_msg = PASSTHRU_MSG.from_bytes(ISO15765_PS, b"\x00\x00\x07\xE0\x1A\x87", ISO15765_FRAME_PAD)
    n_msgs = ctypes.c_ulong(1)
    rc = lib.PassThruWriteMsgs(ch_can, ctypes.byref(tx_msg), ctypes.byref(n_msgs), ctypes.c_ulong(500))
    assert rc == 0, f"WriteMsgs failed: rc={rc}"

    rx_msg = PASSTHRU_MSG()
    n_rx = ctypes.c_ulong(1)
    rc = lib.PassThruReadMsgs(ch_can, ctypes.byref(rx_msg), ctypes.byref(n_rx), ctypes.c_ulong(800))
    assert rc == 0, f"ReadMsgs failed: rc={rc}"
    rx_bytes = rx_msg.to_bytes()
    ascii_part = "".join(chr(b) if 0x20 <= b <= 0x7E else "." for b in rx_bytes[6:])
    print(f"[W211 CAN 07E0->07E8] 1A 87 reply ({len(rx_bytes)}B): {rx_bytes.hex()} | ASCII='{ascii_part}'")
    lib.PassThruDisconnect(ch_can)

    # 5. Sprinter T1N Engine CDI (Pin 7 = 0x0700) & ESP/ABS (Pin 11 = 0x0B00) via ISO14230_PS
    for label, pins_val, req_pdu in [
        ("Sprinter CDI (Pin 7)", 0x0700, b"\x81\x12\xF3\x81\x0A"),
        ("Sprinter ESP (Pin 11)", 0x0B00, b"\x81\x20\xF3\x81\x15"),
    ]:
        ch_k = ctypes.c_ulong(0)
        rc = lib.PassThruConnect(
            dev_id,
            ctypes.c_ulong(ISO14230_PS),
            ctypes.c_ulong(ISO9141_K_LINE_ONLY | ISO9141_NO_CHECKSUM),
            ctypes.c_ulong(10416),
            ctypes.byref(ch_k),
        )
        assert rc == 0, f"{label} connect failed: rc={rc}"
        rc = set_j1962_pins(lib, ch_k.value, pins_val)
        assert rc == 0, f"{label} SET_CONFIG(J1962_PINS=0x{pins_val:04X}) failed: rc={rc}"

        fi_in = PASSTHRU_MSG.from_bytes(ISO14230_PS, req_pdu)
        fi_out = PASSTHRU_MSG()
        rc = lib.PassThruIoctl(
            ch_k,
            ctypes.c_ulong(FAST_INIT),
            ctypes.byref(fi_in),
            ctypes.byref(fi_out),
        )
        assert rc == 0, f"{label} FAST_INIT failed: rc={rc}"
        print(
            f"[{label} 0x{pins_val:04X}] FAST_INIT {req_pdu.hex()} -> {fi_out.to_bytes().hex()}"
        )
        lib.PassThruDisconnect(ch_k)

    lib.PassThruClose(dev_id)
    print("[J2534] All W211 CAN + Sprinter Pin-Switched K-Line tests passed!")
    return 0


if __name__ == "__main__":
    sys.exit(main())
