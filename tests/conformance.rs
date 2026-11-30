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
    let mut fw = [0 as std::ffi::c_char; 12];
    let mut api = [0 as std::ffi::c_char; 10];
    let mut dll = [0 as std::ffi::c_char; 10];
    let rc = unsafe {
        PassThruReadVersion(dev, fw.as_mut_ptr(), dll.as_mut_ptr(), api.as_mut_ptr())
    };
    assert_eq!(rc, status::STATUS_NOERROR);
    let fwv: Vec<u8> = fw.iter().map(|c| *c as u8).collect();
    let apiv: Vec<u8> = api.iter().map(|c| *c as u8).collect();
    assert!(fwv.starts_with(b"MOCK"));
    assert!(apiv.starts_with(b"04.04"));
    let mut fw2 = [0 as std::ffi::c_char; 12];
    let mut api2 = [0 as std::ffi::c_char; 10];
    let mut dll2 = [0 as std::ffi::c_char; 10];
    assert_eq!(unsafe { PassThruReadVersion(9999, fw2.as_mut_ptr(), dll2.as_mut_ptr(), api2.as_mut_ptr()) }, status::ERR_INVALID_DEVICE_ID);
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
