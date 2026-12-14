//! The vehicle suite: the fixed J2534 call sequence every adapter must pass
//! at the car (`vcibridge-probe run --ap200|--ap2500|--topscan`, and the
//! Android app's "Vehicle test"). One copy, so every front end runs the
//! identical sequence (AGENTS.md hard rule 3). It drives the engine through
//! the same paths the DLL uses.
//!
//! Reference car: Mercedes W211 E320 CDI (OM648, CDI3 on 07E0 over
//! ISO15765; OBD-II on ISO9141-2, five-baud init to 0x33). Install a backend
//! with [`crate::engine::install_backend`] first.

use crate::backend::Msg;
use crate::engine;
use j2534_spec::{connect_flags, filter, protocol, tx_flags};
use std::time::Duration;

fn cstr(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).into_owned()
}

/// Run the suite against the installed backend, reporting each result line
/// through `out`. Returns 0 when it ran to the end, 2 when the device didn't
/// open or the ISO9141 channel didn't connect. Pass/fail is judged from the
/// lines: see [`checks`].
pub fn run(out: &mut dyn FnMut(&str)) -> i32 {
    let mut say = |s: String| out(&s);
    if engine::open(None) != 0 {
        say("open failed (is the adapter powered and bound? VCIBRIDGE_PORT=...)".into());
        return 2;
    }
    let mut api_buf = [0u8; 64];
    let mut fw_buf = [0u8; 64];
    let _ = engine::read_version(1, &mut api_buf, &mut fw_buf);
    say(format!("FW     : {}", cstr(&fw_buf)));

    // Battery voltage via ioctl path.
    let (rc, mv) = engine::ioctl_read_vbatt();
    say(format!("VBATT  : rc={rc} {mv} mV ({:.2} V)", mv as f64 / 1000.0));

    // 1. Test Raw CAN (mapped to CAN_PS = 0x8004 @ 500 kbps on Pins 6 & 14)
    let (crc, cch) = engine::connect(1, protocol::CAN, connect_flags::CAN_ID_BOTH, 500_000);
    say(format!("CAN_PS (0x8004 @ 500k, Pins 6/14): connect rc={crc} ch={cch}"));
    if crc == 0 {
        let (frc, fid) =
            engine::start_msg_filter(cch, filter::PASS_FILTER, &[0, 0, 0, 0], &[0, 0, 0, 0], &[]);
        say(format!("  CAN PASS_FILTER: rc={frc} id=0x{fid:x}"));
        engine::disconnect(cch);
    }

    // 2. Test ISO15765 (mapped to ISO15765_PS = 0x8005 @ 500 kbps on Pins 6 & 14)
    let (irc, ich) = engine::connect(1, protocol::ISO15765, connect_flags::CAN_ID_BOTH, 500_000);
    say(format!("ISO15765_PS (0x8005 @ 500k, Pins 6/14): connect rc={irc} ch={ich}"));
    if irc == 0 {
        let (frc, fid) = engine::start_msg_filter_with_flags(
            ich,
            filter::FLOW_CONTROL_FILTER,
            &[0xFF, 0xFF, 0xFF, 0xFF],
            &0x07E8u32.to_be_bytes(),
            &0x07E0u32.to_be_bytes(),
            tx_flags::ISO15765_FRAME_PAD,
        );
        say(format!("  FLOW_CONTROL_FILTER (7E8->7E0): rc={frc} id=0x{fid:x}"));
        for (name, pdu) in [
            ("OM648 CDI3 07E0 KWP 3E    (TesterPres)", &[0x3Eu8][..]),
            ("OM648 CDI3 07E0 KWP 1A 87 (ECU ID)    ", &[0x1Au8, 0x87][..]),
            ("OM648 CDI3 07E0 KWP 82    (StopComm)  ", &[0x82u8][..]),
        ] {
            for attempt in 0..2 {
                let mut data = 0x07E0u32.to_be_bytes().to_vec();
                data.extend_from_slice(pdu);
                let mut m = Msg::new(protocol::ISO15765, data);
                m.tx_flags = tx_flags::ISO15765_FRAME_PAD;
                let (wrc, _) = engine::write_msgs(ich, &mut [m], Duration::from_millis(500));
                let (rrc, rx) = engine::read_msgs(ich, 1, Duration::from_millis(800));
                let got = rx.first().map(|m| m.data.as_slice()).unwrap_or(&[]);
                say(format!(
                    "  {name} [try {}]: write_rc={wrc} read_rc={rrc} rx={:02X?}",
                    attempt + 1,
                    got
                ));
                if got.len() > 6 && got[4] == 0x5A && got[5] == 0x87 {
                    let ascii: String = got[6..]
                        .iter()
                        .map(|&b| if (0x20..=0x7E).contains(&b) { b as char } else { '.' })
                        .collect();
                    say(format!("    => ASCII: {ascii}"));
                }
                // Retry once if ECU returned NRC 0x21 (busyRepeatRequest)
                if !(got.len() >= 7 && got[4] == 0x7F && got[6] == 0x21) {
                    break;
                }
            }
        }
        engine::disconnect(ich);
    }

    // 3. Live vehicle test (W211 OBD-II on ISO9141-2 @ 10400 baud, 5-baud init to 0x33)
    let (rc, ch) =
        engine::connect(1, protocol::ISO9141, connect_flags::ISO9141_NO_CHECKSUM, 10_400);
    if rc != 0 {
        say(format!("ISO9141 connect failed: rc={rc}"));
        engine::close(1);
        return 2;
    }
    say(format!("channel {ch} up (ISO9141 @10400)"));
    let (frc, fid) = engine::start_msg_filter(ch, filter::PASS_FILTER, &[0x00], &[0x00], &[]);
    say(format!("filter : rc={frc} id=0x{fid:x}"));

    let (irc, kw) = engine::ioctl_five_baud_init(ch, 0x33, Duration::from_secs(5));
    say(format!("5-baud : rc={irc} keybytes={kw:02X?}"));

    // Send Mode 01 PID 00 (supported PIDs), PID 0C (RPM), and PID 05 (Coolant Temp)
    for (label, frame) in [
        ("PID 00 (Supported)", vec![0x68, 0x6A, 0xF1, 0x01, 0x00, 0xC4]),
        ("PID 0C (Engine RPM)", vec![0x68, 0x6A, 0xF1, 0x01, 0x0C, 0xD0]),
        ("PID 05 (Coolant °C)", vec![0x68, 0x6A, 0xF1, 0x01, 0x05, 0xC9]),
    ] {
        let tx = Msg::new(protocol::ISO9141, frame);
        let (wrc, n) = engine::write_msgs(ch, &mut [tx], Duration::from_secs(2));
        let (rrc, rx) = engine::read_msgs(ch, 1, Duration::from_secs(2));
        if rrc == 0 && !rx.is_empty() {
            let d = &rx[0].data;
            say(format!("{label}: write rc={wrc}(n={n}) -> read {:02X?}", d));
            if d.len() >= 7 && d[3] == 0x41 && d[4] == 0x0C {
                let rpm = ((d[5] as u32) << 8 | d[6] as u32) / 4;
                say(format!("  => LIVE ENGINE RPM : {rpm} rpm"));
            } else if d.len() >= 6 && d[3] == 0x41 && d[4] == 0x05 {
                let temp_c = (d[5] as i32) - 40;
                say(format!("  => COOLANT TEMP    : {temp_c} °C"));
            }
        } else {
            say(format!("{label}: write rc={wrc} -> read rc={rrc} (no reply)"));
        }
    }
    engine::disconnect(ch);

    // 4. ISO9141 with the checksum left to the driver/adapter: no
    //    ISO9141_NO_CHECKSUM flag and no checksum byte in the data, as
    //    J2534 applications normally send it. Exercises the K-line TX
    //    checksum path (TopScan: host appends; AP200: firmware appends).
    //    Wait out the ECU's K-line session (P3max 5 s) first.
    std::thread::sleep(Duration::from_millis(5500));
    let (rc, ch) = engine::connect(1, protocol::ISO9141, 0, 10_400);
    say(format!("ISO9141 (driver checksum) connect rc={rc} ch={ch}"));
    if rc == 0 {
        let _ = engine::start_msg_filter(ch, filter::PASS_FILTER, &[0x00], &[0x00], &[]);
        let (irc, kw) = engine::ioctl_five_baud_init(ch, 0x33, Duration::from_secs(5));
        say(format!("5-baud : rc={irc} keybytes={kw:02X?}"));
        let tx = Msg::new(protocol::ISO9141, vec![0x68, 0x6A, 0xF1, 0x01, 0x0C]);
        let (wrc, n) = engine::write_msgs(ch, &mut [tx], Duration::from_secs(2));
        let (rrc, rx) = engine::read_msgs(ch, 1, Duration::from_secs(2));
        match rx.first() {
            Some(m) if rrc == 0 => {
                say(format!("PID 0C (no app checksum): write rc={wrc}(n={n}) -> read {:02X?}", m.data));
                let d = &m.data;
                if d.len() >= 7 && d[3] == 0x41 && d[4] == 0x0C {
                    say(format!(
                        "  => LIVE ENGINE RPM : {} rpm",
                        ((d[5] as u32) << 8 | d[6] as u32) / 4
                    ));
                }
            }
            _ => say(format!("PID 0C (no app checksum): write rc={wrc} -> read rc={rrc} (no reply)")),
        }
        engine::disconnect(ch);
    }
    engine::close(1);
    0
}

/// The pass criteria for a suite run, judged from its output: the same four
/// checks as `suite_verdict` in `scripts/car_session.sh` (keep them in step).
/// Returns `(check, passed)` pairs.
pub fn checks(output: &str) -> Vec<(&'static str, bool)> {
    let count = |needle: &str| output.lines().filter(|l| l.contains(needle)).count();
    vec![
        ("CDI3 part number (1A 87)", output.contains("5A, 87, 01, 03")),
        ("5-baud keybytes 08 08 twice", count("keybytes=[08, 08]") >= 2),
        ("Engine RPM read twice", count("LIVE ENGINE RPM") >= 2),
        (
            "Driver checksum (step 4) answered",
            output
                .lines()
                .any(|l| l.contains("no app checksum)") && l.contains("48, 6B")),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_match_a_passing_run() {
        let ok = "  OM648 CDI3 07E0 KWP 1A 87 (ECU ID)     [try 1]: write_rc=0 read_rc=0 rx=[00, 00, 07, E8, 5A, 87, 01, 03]\n\
                  5-baud : rc=0 keybytes=[08, 08]\n  => LIVE ENGINE RPM : 750 rpm\n\
                  5-baud : rc=0 keybytes=[08, 08]\n\
                  PID 0C (no app checksum): write rc=0(n=1) -> read [48, 6B, 10, 41, 0C, 0B, B8]\n  => LIVE ENGINE RPM : 750 rpm\n";
        assert!(checks(ok).iter().all(|(_, p)| *p), "{:?}", checks(ok));
        assert!(checks("").iter().all(|(_, p)| !*p));
    }
}
