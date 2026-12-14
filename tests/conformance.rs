//! J2534-1 conformance tests driven through the exported C ABI against the
//! mock backend. The engine keeps process-global state, so every test takes
//! this mutex to serialise.
#![allow(non_snake_case)]

use vcibridge::backend::mock::MockBackend;
use vcibridge::engine;
use vcibridge::*;
use j2534_spec::{ioctl, protocol, status, PASSTHRU_MSG, SCONFIG, SCONFIG_LIST};
use std::os::raw::c_ulong;
use std::sync::Mutex;
use std::sync::OnceLock;

fn lock() -> std::sync::MutexGuard<'static, ()> {
    static M: OnceLock<Mutex<()>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// Fresh mock-backed device; returns DeviceID.
fn open_mock() -> c_ulong {
    unsafe { PassThruTerm() }; // reset any leaked global state from other tests
    engine::install_backend(Box::new(MockBackend::new()));
    let mut dev: c_ulong = 0;
    let rc = unsafe { PassThruOpen(std::ptr::null(), &mut dev) };
    assert_eq!(rc, status::STATUS_NOERROR);
    dev
}

fn connect_can(dev: c_ulong) -> c_ulong {
    let mut ch: c_ulong = 0;
    let rc = unsafe { PassThruConnect(dev, protocol::ISO15765 as c_ulong, 0, 500000, &mut ch) };
    assert_eq!(rc, status::STATUS_NOERROR);
    ch
}

fn msg(can_id: u32, data: &[u8]) -> PASSTHRU_MSG {
    let mut m = PASSTHRU_MSG::new(protocol::ISO15765);
    m.ExtraDataIndex = 4;
    let mut b = can_id.to_be_bytes().to_vec();
    b.extend_from_slice(data);
    m.Data[..b.len()].copy_from_slice(&b);
    m.DataSize = b.len() as u32;
    m
}

#[test]
fn open_close_lifecycle() {
    let _g = lock();
    let dev = open_mock();
    assert_eq!(unsafe { PassThruClose(dev) }, status::STATUS_NOERROR);
    // Double close must fail cleanly.
    assert_eq!(unsafe { PassThruClose(dev) }, status::ERR_INVALID_DEVICE_ID);
    // Closing a channel id as a device id must fail too.
    assert_eq!(unsafe { PassThruClose(9999) }, status::ERR_INVALID_DEVICE_ID);
}

#[test]
fn read_version_buffers() {
    let _g = lock();
    let dev = open_mock();
    assert_eq!(j2534_spec::FIRMWARE_VERSION_MAX, 80);
    assert_eq!(j2534_spec::DLL_VERSION_MAX, 80);
    assert_eq!(j2534_spec::API_VERSION_MAX, 80);
    let mut fw = [0 as std::ffi::c_char; 80];
    let mut api = [0 as std::ffi::c_char; 80];
    let mut dll = [0 as std::ffi::c_char; 80];
    let rc = unsafe {
        PassThruReadVersion(dev, fw.as_mut_ptr(), dll.as_mut_ptr(), api.as_mut_ptr())
    };
    assert_eq!(rc, status::STATUS_NOERROR);
    let fwv: Vec<u8> = fw.iter().map(|c| *c as u8).collect();
    let apiv: Vec<u8> = api.iter().map(|c| *c as u8).collect();
    assert!(fwv.starts_with(b"MOCK"));
    assert!(apiv.starts_with(b"04.04"));
    let mut fw2 = [0 as std::ffi::c_char; 80];
    let mut api2 = [0 as std::ffi::c_char; 80];
    let mut dll2 = [b'X' as std::ffi::c_char; 80];
    assert_eq!(
        unsafe { PassThruReadVersion(9999, fw2.as_mut_ptr(), dll2.as_mut_ptr(), api2.as_mut_ptr()) },
        status::ERR_INVALID_DEVICE_ID
    );
    // Error path must not clobber pDLLVersion (audit L-3).
    assert_eq!(dll2[0], b'X' as std::ffi::c_char);

    // Oversized error string must always NUL-terminate at cap - 1 (audit H-3).
    engine::set_last_error("E".repeat(120));
    let mut err_buf = [b'Z' as std::ffi::c_char; 80];
    assert_eq!(unsafe { PassThruGetLastError(err_buf.as_mut_ptr()) }, status::STATUS_NOERROR);
    assert_eq!(err_buf[79], 0);
    assert_eq!(err_buf[78], b'E' as std::ffi::c_char);

    let _ = unsafe { PassThruClose(dev) };
}

#[test]
fn connect_bad_protocol() {
    let _g = lock();
    let dev = open_mock();
    let mut ch: c_ulong = 0;
    let rc = unsafe { PassThruConnect(dev, 0xdead, 0, 500000, &mut ch) };
    assert_eq!(rc, status::ERR_INVALID_PROTOCOL_ID);
    let _ = unsafe { PassThruClose(dev) };
}

#[test]
fn obd2_pid_roundtrip_via_ffi() {
    let _g = lock();
    let dev = open_mock();
    let ch = connect_can(dev);

    // Pass filter: everything (mask 0x00000000, code 0x00000000 on our id space).
    let mut mask: c_ulong = 0;
    let mut code: c_ulong = 0;
    let mut fid: c_ulong = 0;
    let rc = unsafe {
        PassThruStartMsgFilter(ch, j2534_spec::filter::PASS_FILTER as c_ulong, &mut mask, &mut code, std::ptr::null_mut(), &mut fid)
    };
    assert_eq!(rc, status::STATUS_NOERROR);

    // Write 0x7DF 02 01 0C (RPM, functional).
    let mut tx = msg(0x7DF, &[0x02, 0x01, 0x0C]);
    let mut n: c_ulong = 1;
    let rc = unsafe { PassThruWriteMsgs(ch, &mut tx, &mut n, 100) };
    assert_eq!((rc, n), (status::STATUS_NOERROR, 1));

    // Expect 0x7E8 04 41 0C <A> <B>
    let mut rx = [const { PASSTHRU_MSG::new(protocol::ISO15765) }; 4];
    let mut rn: c_ulong = 4;
    let rc = unsafe { PassThruReadMsgs(ch, rx.as_mut_ptr(), &mut rn, 500) };
    assert_eq!(rc, status::STATUS_NOERROR);
    assert!(rn >= 1);
    let d = &rx[0].Data[..rx[0].DataSize as usize];
    assert_eq!(&d[0..4], &[0x00, 0x00, 0x07, 0xE8]);
    assert_eq!(d[4], 0x41); // 0x41 = 0x40|PID
    assert_eq!(d[5], 0x0C);

    // Stop the filter, then a fresh read must time out (no filter => spec says
    // everything passes, so instead verify StopMsgFilter accepts/rejects ids).
    assert_eq!(unsafe { PassThruStopMsgFilter(ch, fid) }, status::STATUS_NOERROR);
    assert_eq!(unsafe { PassThruStopMsgFilter(ch, fid) }, status::ERR_INVALID_FILTER_ID);

    assert_eq!(unsafe { PassThruDisconnect(ch) }, status::STATUS_NOERROR);
    assert_eq!(unsafe { PassThruClose(dev) }, status::STATUS_NOERROR);
}

#[test]
fn read_msgs_timeout_is_buffer_too_small() {
    let _g = lock();
    let dev = open_mock();
    let ch = connect_can(dev);
    let mut rx = [const { PASSTHRU_MSG::new(protocol::ISO15765) }; 1];
    let mut rn: c_ulong = 1;
    // Nothing was written; the mock ECU is silent => 0 messages. An empty read
    // reports ERR_BUFFER_EMPTY (Openport parity; DAS treats ERR_TIMEOUT as a
    // wire fault), so accept any of the three "no data" returns.
    let rc = unsafe { PassThruReadMsgs(ch, rx.as_mut_ptr(), &mut rn, 50) };
    assert!(
        rc == status::STATUS_NOERROR
            || rc == status::ERR_TIMEOUT
            || rc == status::ERR_BUFFER_EMPTY,
        "unexpected rc {rc}"
    );
    let _ = unsafe { PassThruDisconnect(ch) };
    let _ = unsafe { PassThruClose(dev) };
}

#[test]
fn ioctl_get_set_params() {
    let _g = lock();
    let dev = open_mock();
    let ch = connect_can(dev);

    // GET_CONFIG DATA_RATE => 500000
    let mut scs = [SCONFIG { Parameter: j2534_spec::config::DATA_RATE, Value: 0 }];
    let mut list = SCONFIG_LIST {
        NumOfParams: 1,
        ConfigPtr: scs.as_mut_ptr(),
    };
    let rc = unsafe {
        PassThruIoctl(ch, ioctl::GET_CONFIG as c_ulong, &mut list as *mut _ as *mut _, std::ptr::null_mut())
    };
    assert_eq!(rc, status::STATUS_NOERROR);
    assert_eq!(scs[0].Value, 500000);

    // READ_VBATT
    let mut mv: c_ulong = 0;
    let rc = unsafe { PassThruIoctl(ch, ioctl::READ_VBATT as c_ulong, std::ptr::null_mut(), &mut mv as *mut _ as *mut _) };
    assert_eq!(rc, status::STATUS_NOERROR);
    assert!(mv > 10000 && mv < 15000, "vbatt {mv}");

    // Bad ioctl id
    let rc = unsafe { PassThruIoctl(ch, 0x7FFF, std::ptr::null_mut(), std::ptr::null_mut()) };
    assert_eq!(rc, status::ERR_INVALID_IOCTL_ID);

    // SetProgrammingVoltage on a mock channel: either supported or NOT_SUPPORTED, never a crash.
    let rc = unsafe { PassThruSetProgrammingVoltage(dev, 6, 12000) };
    assert!(rc == status::STATUS_NOERROR || rc == status::ERR_NOT_SUPPORTED);

    let _ = unsafe { PassThruDisconnect(ch) };
    let _ = unsafe { PassThruClose(dev) };
}

#[test]
fn periodic_msg_lifecycle() {
    let _g = lock();
    let dev = open_mock();
    let ch = connect_can(dev);
    let mut m = msg(0x7DF, &[0x01, 0x00]);
    let mut pid: c_ulong = 0;
    let rc = unsafe { PassThruStartPeriodicMsg(ch, &mut m, &mut pid, 50) };
    assert_eq!(rc, status::STATUS_NOERROR);
    assert_eq!(unsafe { PassThruStopPeriodicMsg(ch, pid) }, status::STATUS_NOERROR);
    assert_ne!(unsafe { PassThruStopPeriodicMsg(ch, pid) }, status::STATUS_NOERROR);
    let _ = unsafe { PassThruDisconnect(ch) };
    let _ = unsafe { PassThruClose(dev) };
}

#[test]
fn null_pointers_rejected() {
    let _g = lock();
    assert_eq!(unsafe { PassThruOpen(std::ptr::null(), std::ptr::null_mut()) }, status::ERR_NULL_PARAMETER);
    let dev = open_mock();
    assert_eq!(unsafe { PassThruConnect(dev, protocol::ISO15765 as c_ulong, 0, 500000, std::ptr::null_mut()) }, status::ERR_NULL_PARAMETER);
    let _ = unsafe { PassThruClose(dev) };
}

#[test]
fn j2534_2_sw_can_and_can_fd_config_and_ioctls() {
    let _g = lock();
    let dev = open_mock();

    // 1. SW_CAN_PS @ 33.333 kbps: default J1962_PINS = 0x0100 (Pin 1) and SW_CAN_HS / SW_CAN_NS ioctls.
    let mut sw_ch: c_ulong = 0;
    assert_eq!(
        unsafe { PassThruConnect(dev, protocol::SW_CAN_PS as c_ulong, 0, 33_333, &mut sw_ch) },
        status::STATUS_NOERROR
    );
    let mut scs = [SCONFIG {
        Parameter: j2534_spec::config::J1962_PINS,
        Value: 0,
    }];
    let mut list = SCONFIG_LIST {
        NumOfParams: 1,
        ConfigPtr: scs.as_mut_ptr(),
    };
    assert_eq!(
        unsafe {
            PassThruIoctl(
                sw_ch,
                ioctl::GET_CONFIG as c_ulong,
                &mut list as *mut _ as *mut _,
                std::ptr::null_mut(),
            )
        },
        status::STATUS_NOERROR
    );
    assert_eq!(scs[0].Value, 0x0100);
    assert_eq!(
        unsafe {
            PassThruIoctl(
                sw_ch,
                ioctl::SW_CAN_HS as c_ulong,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        },
        status::STATUS_NOERROR
    );
    assert_eq!(
        unsafe {
            PassThruIoctl(
                sw_ch,
                ioctl::SW_CAN_NS as c_ulong,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        },
        status::STATUS_NOERROR
    );
    let _ = unsafe { PassThruDisconnect(sw_ch) };

    // SW_CAN_HS on a standard CAN channel is rejected with ERR_INVALID_IOCTL_ID.
    let can_ch = connect_can(dev);
    assert_eq!(
        unsafe {
            PassThruIoctl(
                can_ch,
                ioctl::SW_CAN_HS as c_ulong,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        },
        status::ERR_INVALID_IOCTL_ID
    );
    let _ = unsafe { PassThruDisconnect(can_ch) };

    // 2. CAN-FD: FD_CAN_DATA_PHASE_RATE (0x805C) mirrors CAN_FD_DATA_PHASE_RATE (0x10010),
    //    and CAN_FD_PS_ALT (0x1000D) accepts messages tagged with FD_CAN_PS (0x8011).
    let mut fd_ch: c_ulong = 0;
    assert_eq!(
        unsafe { PassThruConnect(dev, protocol::CAN_FD_PS_ALT as c_ulong, 0, 500_000, &mut fd_ch) },
        status::STATUS_NOERROR
    );
    let mut set_scs = [
        SCONFIG {
            Parameter: j2534_spec::config::FD_CAN_DATA_PHASE_RATE,
            Value: 4_000_000,
        },
        SCONFIG {
            Parameter: j2534_spec::config::J1962_PINS,
            Value: 0x060E,
        },
    ];
    let mut set_list = SCONFIG_LIST {
        NumOfParams: 2,
        ConfigPtr: set_scs.as_mut_ptr(),
    };
    assert_eq!(
        unsafe {
            PassThruIoctl(
                fd_ch,
                ioctl::SET_CONFIG as c_ulong,
                &mut set_list as *mut _ as *mut _,
                std::ptr::null_mut(),
            )
        },
        status::STATUS_NOERROR
    );
    let mut get_scs = [SCONFIG {
        Parameter: j2534_spec::config::CAN_FD_DATA_PHASE_RATE,
        Value: 0,
    }];
    let mut get_list = SCONFIG_LIST {
        NumOfParams: 1,
        ConfigPtr: get_scs.as_mut_ptr(),
    };
    assert_eq!(
        unsafe {
            PassThruIoctl(
                fd_ch,
                ioctl::GET_CONFIG as c_ulong,
                &mut get_list as *mut _ as *mut _,
                std::ptr::null_mut(),
            )
        },
        status::STATUS_NOERROR
    );
    assert_eq!(get_scs[0].Value, 4_000_000);

    let mut fd_tx = PASSTHRU_MSG::from_bytes(
        protocol::FD_CAN_PS,
        &[0x00, 0x00, 0x07, 0xDF, 0x01, 0x00],
    )
    .unwrap();
    fd_tx.TxFlags = j2534_spec::tx_flags::CAN_FD_FORMAT | j2534_spec::tx_flags::CAN_FD_BRS;
    let mut cnt: c_ulong = 1;
    assert_eq!(
        unsafe { PassThruWriteMsgs(fd_ch, &mut fd_tx, &mut cnt, 500) },
        status::STATUS_NOERROR
    );
    let _ = unsafe { PassThruDisconnect(fd_ch) };
    let _ = unsafe { PassThruClose(dev) };
}

#[test]
fn phase1_cabi_fixes_five_baud_len_prog_volt_baud_pins_and_detach() {
    let _g = lock();
    let dev = open_mock();

    // I-038: PassThruSetProgrammingVoltage must validate DeviceID (not treat it as pin).
    assert_eq!(
        unsafe { PassThruSetProgrammingVoltage(9999, 6, 12_000) },
        status::ERR_INVALID_DEVICE_ID
    );

    // I-039: Rounded CAN baud rate (83_300) is accepted.
    let mut ls_ch: c_ulong = 0;
    assert_eq!(
        unsafe { PassThruConnect(dev, protocol::FT_ISO15765_PS as c_ulong, 0, 83_300, &mut ls_ch) },
        status::STATUS_NOERROR
    );
    let _ = unsafe { PassThruDisconnect(ls_ch) };

    // I-031: FIVE_BAUD_INIT updates outb.NumOfBytes = 2 even when caller supplies an 8-byte buffer.
    let mut k_ch: c_ulong = 0;
    assert_eq!(
        unsafe { PassThruConnect(dev, protocol::ISO9141 as c_ulong, 0, 10_400, &mut k_ch) },
        status::STATUS_NOERROR
    );
    let mut target = [0x33u8; 1];
    let mut inb = j2534_spec::SBYTE_ARRAY {
        NumOfBytes: 1,
        BytePtr: target.as_mut_ptr(),
    };
    let mut out_buf = [0xAAu8; 8];
    let mut outb = j2534_spec::SBYTE_ARRAY {
        NumOfBytes: out_buf.len() as u32,
        BytePtr: out_buf.as_mut_ptr(),
    };
    assert_eq!(
        unsafe {
            PassThruIoctl(
                k_ch,
                ioctl::FIVE_BAUD_INIT as c_ulong,
                &mut inb as *mut _ as *mut _,
                &mut outb as *mut _ as *mut _,
            )
        },
        status::STATUS_NOERROR
    );
    assert_eq!(outb.NumOfBytes, 2);

    // I-034 + Phase 2: Under default strict `standard-j2534-2`, non-zero upper
    // 16 bits on J1962_PINS are rejected with ERR_INVALID_IOCTL_VALUE, while
    // standard 0x0000_0B00 succeeds.
    let mut set_p = [SCONFIG {
        Parameter: j2534_spec::config::J1962_PINS,
        Value: 0xFFFF_0B00,
    }];
    let mut set_l = SCONFIG_LIST { NumOfParams: 1, ConfigPtr: set_p.as_mut_ptr() };
    assert_eq!(
        unsafe {
            PassThruIoctl(
                k_ch,
                ioctl::SET_CONFIG as c_ulong,
                &mut set_l as *mut _ as *mut _,
                std::ptr::null_mut(),
            )
        },
        status::ERR_INVALID_IOCTL_VALUE
    );
    // Under `das-partj` (`AcceptAutelClearMask`), legacy 0xFFFF_0B00 is accepted
    // and normalized to 0x0000_0B00 on GET_CONFIG.
    engine::set_active_persona(vcibridge::profiles::das_partj());
    assert_eq!(
        unsafe {
            PassThruIoctl(
                k_ch,
                ioctl::SET_CONFIG as c_ulong,
                &mut set_l as *mut _ as *mut _,
                std::ptr::null_mut(),
            )
        },
        status::STATUS_NOERROR
    );
    let mut get_p = [SCONFIG {
        Parameter: j2534_spec::config::J1962_PINS,
        Value: 0,
    }];
    let mut get_l = SCONFIG_LIST { NumOfParams: 1, ConfigPtr: get_p.as_mut_ptr() };
    assert_eq!(
        unsafe {
            PassThruIoctl(
                k_ch,
                ioctl::GET_CONFIG as c_ulong,
                &mut get_l as *mut _ as *mut _,
                std::ptr::null_mut(),
            )
        },
        status::STATUS_NOERROR
    );
    assert_eq!(get_p[0].Value, 0x0000_0B00);
    engine::reset_active_persona();

    // I-040: Detaching the backend while handles are open reports ERR_DEVICE_NOT_CONNECTED (0x08).
    engine::uninstall_backend();
    let mut vbatt: c_ulong = 0;
    assert_eq!(
        unsafe {
            PassThruIoctl(
                dev,
                ioctl::READ_VBATT as c_ulong,
                std::ptr::null_mut(),
                &mut vbatt as *mut _ as *mut _,
            )
        },
        status::ERR_DEVICE_NOT_CONNECTED
    );
    let mut fw = [0 as std::ffi::c_char; 80];
    let mut dll = [0 as std::ffi::c_char; 80];
    let mut api = [0 as std::ffi::c_char; 80];
    assert_eq!(
        unsafe { PassThruReadVersion(dev, fw.as_mut_ptr(), dll.as_mut_ptr(), api.as_mut_ptr()) },
        status::ERR_DEVICE_NOT_CONNECTED
    );
    assert_eq!(unsafe { PassThruDisconnect(k_ch) }, status::ERR_DEVICE_NOT_CONNECTED);
    // Closing the valid handle clears detached state; a second close returns ERR_INVALID_DEVICE_ID.
    assert_eq!(unsafe { PassThruClose(dev) }, status::STATUS_NOERROR);
    assert_eq!(unsafe { PassThruClose(dev) }, status::ERR_INVALID_DEVICE_ID);
}

#[test]
fn persona_enforcement_read_msgs_identity_and_protocol_mask() {
    let _g = lock();
    let dev = open_mock();
    let ch = connect_can(dev);

    // 1. Default `standard-j2534-2`: Timeout=0 -> ERR_BUFFER_EMPTY, Timeout>0 -> ERR_TIMEOUT.
    let mut rx = [const { PASSTHRU_MSG::new(protocol::ISO15765) }; 1];
    let mut n: c_ulong = 1;
    assert_eq!(
        unsafe { PassThruReadMsgs(ch, rx.as_mut_ptr(), &mut n, 0) },
        status::ERR_BUFFER_EMPTY
    );
    n = 1;
    assert_eq!(
        unsafe { PassThruReadMsgs(ch, rx.as_mut_ptr(), &mut n, 30) },
        status::ERR_TIMEOUT
    );

    // 2. `das-partj`: Timeout>0 -> ERR_BUFFER_EMPTY (DAS parity).
    engine::set_active_persona(vcibridge::profiles::das_partj());
    n = 1;
    assert_eq!(
        unsafe { PassThruReadMsgs(ch, rx.as_mut_ptr(), &mut n, 30) },
        status::ERR_BUFFER_EMPTY
    );

    // 3. `openport-2.0`: ReadVersion uses persona identity override.
    engine::set_active_persona(vcibridge::profiles::openport_2_0());
    let mut fw = [0 as std::ffi::c_char; 80];
    let mut dll = [0 as std::ffi::c_char; 80];
    let mut api = [0 as std::ffi::c_char; 80];
    assert_eq!(
        unsafe { PassThruReadVersion(dev, fw.as_mut_ptr(), dll.as_mut_ptr(), api.as_mut_ptr()) },
        status::STATUS_NOERROR
    );
    let cstr = |b: &[std::ffi::c_char]| -> String {
        let bytes: Vec<u8> = b.iter().take_while(|&&c| c != 0).map(|&c| c as u8).collect();
        String::from_utf8(bytes).unwrap()
    };
    assert_eq!(cstr(&fw), "1.17.4877");
    assert_eq!(cstr(&dll), "1.02.4877");
    assert_eq!(cstr(&api), "04.04");

    // 4. Protocol mask restricts Connect without fabricating unsupported protocols.
    // Disconnect the ISO15765 channel first so raw CAN does not collide on the single CAN bus.
    assert_eq!(unsafe { PassThruDisconnect(ch) }, status::STATUS_NOERROR);
    let mut masked = vcibridge::profiles::standard_j2534_2();
    masked.protocol_mask = Some(vec![protocol::CAN]);
    engine::set_active_persona(masked);
    let mut blocked_ch: c_ulong = 0;
    assert_eq!(
        unsafe { PassThruConnect(dev, protocol::ISO9141 as c_ulong, 0, 10_400, &mut blocked_ch) },
        status::ERR_INVALID_PROTOCOL_ID
    );
    let mut ok_ch: c_ulong = 0;
    assert_eq!(
        unsafe { PassThruConnect(dev, protocol::CAN as c_ulong, 0, 500_000, &mut ok_ch) },
        status::STATUS_NOERROR
    );

    let _ = unsafe { PassThruDisconnect(ok_ch) };
    let _ = unsafe { PassThruClose(dev) };
    engine::reset_active_persona();
}

#[test]
fn j2534_2_get_device_and_protocol_info_reflect_live_capabilities() {
    let _g = lock();
    let dev = open_mock();
    let can_ch = connect_can(dev);

    let mut dparams = [
        j2534_spec::SPARAM { Parameter: j2534_spec::device_info::ISO15765_MAX_CHANNELS, Value: 0, Supported: 0 },
        j2534_spec::SPARAM { Parameter: j2534_spec::device_info::FD_CAN_PS_MAX_CHANNELS, Value: 0, Supported: 0 },
        j2534_spec::SPARAM { Parameter: j2534_spec::device_info::J1962_PIN_MUX_MASK, Value: 0, Supported: 0 },
        j2534_spec::SPARAM { Parameter: j2534_spec::device_info::PROG_VOLTAGE_J1962, Value: 99, Supported: 0 },
        j2534_spec::SPARAM { Parameter: 0xDEAD, Value: 99, Supported: 99 },
    ];
    let mut dlist = j2534_spec::SPARAM_LIST {
        NumOfParams: dparams.len() as u32,
        ParamPtr: dparams.as_mut_ptr(),
    };
    assert_eq!(
        unsafe {
            PassThruIoctl(
                dev,
                ioctl::GET_DEVICE_INFO as c_ulong,
                std::ptr::null_mut(),
                &mut dlist as *mut _ as *mut _,
            )
        },
        status::STATUS_NOERROR
    );
    assert_eq!(
        (dparams[0].Value, dparams[0].Supported),
        (engine::SAME_BUS_MAX_LOGICAL_CHANNELS, 1)
    );
    assert_eq!(
        (dparams[1].Value, dparams[1].Supported),
        (engine::SAME_BUS_MAX_LOGICAL_CHANNELS, 1)
    );
    assert_eq!((dparams[2].Value, dparams[2].Supported), (0x7FE7_7FE7, 1));
    assert_eq!((dparams[3].Value, dparams[3].Supported), (0, 1));
    assert_eq!((dparams[4].Value, dparams[4].Supported), (0, 0));

    // When a persona masks out FD_CAN_PS, GET_DEVICE_INFO reflects 0 immediately.
    let mut no_fd = vcibridge::profiles::standard_j2534_2();
    no_fd.protocol_mask = Some(vec![protocol::ISO15765, protocol::CAN]);
    engine::set_active_persona(no_fd);
    assert_eq!(
        unsafe {
            PassThruIoctl(
                dev,
                ioctl::GET_DEVICE_INFO as c_ulong,
                std::ptr::null_mut(),
                &mut dlist as *mut _ as *mut _,
            )
        },
        status::STATUS_NOERROR
    );
    assert_eq!((dparams[1].Value, dparams[1].Supported), (0, 1));
    engine::reset_active_persona();

    let mut pparams = [
        j2534_spec::SPARAM { Parameter: j2534_spec::protocol_info::MAX_FLOW_CONTROL_FILTERS, Value: 0, Supported: 0 },
        j2534_spec::SPARAM { Parameter: j2534_spec::protocol_info::MAX_MSG_LENGTH, Value: 0, Supported: 0 },
    ];
    let mut plist = j2534_spec::SPARAM_LIST {
        NumOfParams: pparams.len() as u32,
        ParamPtr: pparams.as_mut_ptr(),
    };
    assert_eq!(
        unsafe {
            PassThruIoctl(
                can_ch,
                ioctl::GET_PROTOCOL_INFO as c_ulong,
                std::ptr::null_mut(),
                &mut plist as *mut _ as *mut _,
            )
        },
        status::STATUS_NOERROR
    );
    assert_eq!((pparams[0].Value, pparams[0].Supported), (16, 1));
    assert_eq!((pparams[1].Value, pparams[1].Supported), (4128, 1));

    // Pre-Connect style query: (DeviceID, GET_PROTOCOL_INFO, &ProtocolID, &SPARAM_LIST)
    // must inspect the requested protocol even when ChannelID == DeviceID is open on ISO15765.
    let mut k_proto: c_ulong = protocol::ISO9141 as c_ulong;
    let mut kparams = [
        j2534_spec::SPARAM { Parameter: j2534_spec::protocol_info::MIN_MSG_LENGTH, Value: 0, Supported: 0 },
        j2534_spec::SPARAM { Parameter: j2534_spec::protocol_info::MAX_FLOW_CONTROL_FILTERS, Value: 99, Supported: 0 },
    ];
    let mut klist = j2534_spec::SPARAM_LIST {
        NumOfParams: kparams.len() as u32,
        ParamPtr: kparams.as_mut_ptr(),
    };
    assert_eq!(
        unsafe {
            PassThruIoctl(
                dev,
                ioctl::GET_PROTOCOL_INFO as c_ulong,
                &mut k_proto as *mut _ as *mut _,
                &mut klist as *mut _ as *mut _,
            )
        },
        status::STATUS_NOERROR
    );
    assert_eq!((kparams[0].Value, kparams[0].Supported), (1, 1));
    assert_eq!((kparams[1].Value, kparams[1].Supported), (0, 1));

    let _ = unsafe { PassThruDisconnect(can_ch) };
    let _ = unsafe { PassThruClose(dev) };
}

#[test]
fn engine_pin_override_applies_on_connect_and_live_update() {
    let _g = lock();
    let dev = open_mock();

    engine::set_pin_override(Some(0x0B00));
    let mut ch: c_ulong = 0;
    assert_eq!(
        unsafe { PassThruConnect(dev, protocol::ISO14230 as c_ulong, 0, 10_400, &mut ch) },
        status::STATUS_NOERROR
    );

    let read_pins = |channel: c_ulong| -> u32 {
        let mut p = [SCONFIG { Parameter: j2534_spec::config::J1962_PINS, Value: 0 }];
        let mut l = SCONFIG_LIST { NumOfParams: 1, ConfigPtr: p.as_mut_ptr() };
        assert_eq!(
            unsafe {
                PassThruIoctl(
                    channel,
                    ioctl::GET_CONFIG as c_ulong,
                    &mut l as *mut _ as *mut _,
                    std::ptr::null_mut(),
                )
            },
            status::STATUS_NOERROR
        );
        p[0].Value
    };
    assert_eq!(read_pins(ch), 0x0B00);

    // Live override change updates the already-open channel immediately.
    engine::set_pin_override(Some(0x0D00));
    assert_eq!(read_pins(ch), 0x0D00);

    // While locked, application SET_CONFIG(J1962_PINS) is overridden.
    let mut set_p = [SCONFIG { Parameter: j2534_spec::config::J1962_PINS, Value: 0x0700 }];
    let mut set_l = SCONFIG_LIST { NumOfParams: 1, ConfigPtr: set_p.as_mut_ptr() };
    assert_eq!(
        unsafe {
            PassThruIoctl(
                ch,
                ioctl::SET_CONFIG as c_ulong,
                &mut set_l as *mut _ as *mut _,
                std::ptr::null_mut(),
            )
        },
        status::STATUS_NOERROR
    );
    assert_eq!(read_pins(ch), 0x0D00);

    // Clearing override returns control to the application.
    engine::set_pin_override(None);
    assert_eq!(
        unsafe {
            PassThruIoctl(
                ch,
                ioctl::SET_CONFIG as c_ulong,
                &mut set_l as *mut _ as *mut _,
                std::ptr::null_mut(),
            )
        },
        status::STATUS_NOERROR
    );
    assert_eq!(read_pins(ch), 0x0700);

    let _ = unsafe { PassThruDisconnect(ch) };
    let _ = unsafe { PassThruClose(dev) };
}
