//! vcibridge-probe: CLI for exercising and debugging the driver stack.
//!
//! Modes:
//! * `probe run`      — talk to a backend (mock by default, `--port` for the
//!   real AP200) through the engine and print what happens.
//! * `probe analyze <btsnoop|log>` — parse a Bluetooth HCI snoop capture,
//!   extract RFCOMM payloads to the AP200, and propose WireSpec constants
//!   (magic/length/opcode/CRC offsets) from frame statistics. This is the
//!   tool that closes the secneo gap once the adapter is powered.
//! * `probe hex <file>` — raw hexdump of extracted candidate frames.

use std::os::raw::c_ulong;
use vcibridge::backend::j2534_rpc::{self, crc32c_ap200, Decoder, WireSpec};
use j2534_spec::{protocol, PASSTHRU_MSG};
use std::io::Read;
use std::path::PathBuf;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = args.first().map(|s| s.as_str()).unwrap_or("run");
    // The native RFCOMM transport (TopScan, or the AP200 with
    // VCIBRIDGE_PORT=rfcomm://...) delivers RX on the main dispatch queue,
    // so the main thread pumps its run loop while the workload runs on a
    // worker thread. Same path for both adapters; harmless for serial.
    if (cmd == "run" || cmd == "info")
        && args.iter().any(|a| a == "--topscan" || a == "--ap200" || a == "--ap2500")
    {
        let cmd_owned = cmd.to_string();
        let work = args[1..].to_vec();
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done2 = done.clone();
        let worker = std::thread::spawn(move || {
            let code = if cmd_owned == "info" {
                cmd_info(&work)
            } else {
                cmd_run(&work)
            };
            done2.store(true, std::sync::atomic::Ordering::SeqCst);
            code
        });
        #[cfg(target_os = "macos")]
        vcibridge::backend::j2534_rpc::rfcomm::pump_main_runloop(&done);
        #[cfg(not(target_os = "macos"))]
        while !done.load(std::sync::atomic::Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        std::process::exit(worker.join().unwrap_or(2));
    }
    let code = match cmd {
        "run" => cmd_run(&args[1..]),
        "info" => cmd_info(&args[1..]),
        "analyze" => cmd_analyze(&args[1..]),
        "hex" => cmd_hex(&args[1..]),
        "selftest" => cmd_selftest(),
        "-h" | "--help" | "help" => {
            println!("usage: vcibridge-probe [run|info|analyze <btsnoop>|hex <file>|selftest] [--json] [--ap200|--ap2500|--topscan]");
            0
        }
        other => {
            eprintln!("unknown mode: {other}");
            1
        }
    };
    std::process::exit(code);
}

fn install_selected_backend(args: &[String]) -> Result<&'static str, String> {
    // Keep probe/CLI runs on strict Standard J2534-2 without registering
    // `vcibridge-probe` in a running manager's client list (audit M-7).
    vcibridge::engine::set_active_persona(vcibridge::profiles::standard_j2534_2());
    let use_ap2500 = args.iter().any(|a| a == "--ap2500");
    let use_port = use_ap2500 || args.iter().any(|a| a == "--ap200");
    let use_topscan = args.iter().any(|a| a == "--topscan");
    if use_topscan {
        let profile = topscan_ab_profile(args)?;
        vcibridge::engine::install_backend(Box::new(
            vcibridge::backend::topscan::TopscanBackend::with_profile(profile),
        ));
        Ok("topscan")
    } else if use_ap2500 {
        vcibridge::engine::install_backend(Box::new(j2534_rpc::J2534RpcBackend::with_profile(
            j2534_rpc::AP2500_PROFILE.clone(),
        )));
        Ok("ap2500")
    } else if use_port {
        vcibridge::engine::install_backend(Box::new(j2534_rpc::J2534RpcBackend::default()));
        Ok("ap200")
    } else {
        vcibridge::engine::install_backend(Box::new(
            vcibridge::backend::mock::MockBackend::new(),
        ));
        Ok("mock")
    }
}

fn probe_capabilities_json(selected: &str) -> (i32, vcibridge::json::Json) {
    use vcibridge::json::Json as J;
    let t0 = std::time::Instant::now();
    let open_rc = vcibridge::engine::open(None);
    let open_ms = t0.elapsed().as_millis() as u64;
    if open_rc != 0 {
        let last_err = vcibridge::engine::LAST_ERROR
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default();
        let bootloader = last_err.to_ascii_lowercase().contains("bootloader");
        return (
            2,
            J::Obj(vec![
                ("ok".into(), J::Bool(false)),
                ("adapter".into(), J::Str(selected.into())),
                ("open_rc".into(), J::Num(open_rc as f64)),
                ("open_ms".into(), J::Num(open_ms as f64)),
                ("bootloader".into(), J::Bool(bootloader)),
                ("error".into(), J::Str(last_err)),
            ]),
        );
    }

    let mut api_buf = [0u8; j2534_spec::API_VERSION_MAX];
    let mut fw_buf = [0u8; j2534_spec::FIRMWARE_VERSION_MAX];
    let _ = vcibridge::engine::read_version(1, &mut api_buf, &mut fw_buf);
    let fw = cstr(&fw_buf);
    let api = cstr(&api_buf);

    let tv = std::time::Instant::now();
    let (vrc, vbatt_mv) = vcibridge::engine::ioctl_read_vbatt();
    let vbatt_ms = tv.elapsed().as_millis() as u64;

    let mut dev_info = [
        (j2534_spec::device_info::J1962_PIN_MUX_MASK, 0, 0),
        (j2534_spec::device_info::FD_CAN_PS_MAX_CHANNELS, 0, 0),
        (j2534_spec::device_info::SW_CAN_PS_MAX_CHANNELS, 0, 0),
        (j2534_spec::device_info::FT_CAN_PS_MAX_CHANNELS, 0, 0),
    ];
    let _ = vcibridge::engine::ioctl_get_device_info(1, &mut dev_info);
    let protos = vcibridge::engine::supported_protocols();
    let (name, _) = vcibridge::engine::active_backend_summary()
        .unwrap_or_else(|| (selected.into(), fw.clone()));
    let persona = vcibridge::engine::active_persona();
    vcibridge::engine::close(1);

    let obj = J::Obj(vec![
        ("ok".into(), J::Bool(true)),
        ("adapter".into(), J::Str(name)),
        ("firmware".into(), J::Str(fw)),
        ("api_version".into(), J::Str(api)),
        ("persona".into(), J::Str(persona.id)),
        ("bootloader".into(), J::Bool(false)),
        ("open_ms".into(), J::Num(open_ms as f64)),
        ("vbatt_rc".into(), J::Num(vrc as f64)),
        ("vbatt_mv".into(), J::Num(vbatt_mv as f64)),
        ("vbatt_ms".into(), J::Num(vbatt_ms as f64)),
        ("pin_mux_mask".into(), J::Str(format!("0x{:08X}", dev_info[0].1))),
        ("can_fd".into(), J::Bool(dev_info[1].1 > 0)),
        ("sw_can".into(), J::Bool(dev_info[2].1 > 0)),
        ("ft_can".into(), J::Bool(dev_info[3].1 > 0)),
        (
            "protocols".into(),
            J::Arr(protos.into_iter().map(|p| J::Num(p as f64)).collect()),
        ),
    ]);
    (0, obj)
}

fn cmd_info(args: &[String]) -> i32 {
    let as_json = args.iter().any(|a| a == "--json");
    let selected = match install_selected_backend(args) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let (code, obj) = probe_capabilities_json(selected);
    if as_json {
        print!("{}", obj.to_pretty());
    } else if code == 0 {
        println!(
            "adapter={} fw={} api={} vbatt={}mV pin_mux={} can_fd={} open={}ms vbatt_rtt={}ms",
            obj.get("adapter").and_then(|v| v.as_str()).unwrap_or("?"),
            obj.get("firmware").and_then(|v| v.as_str()).unwrap_or("?"),
            obj.get("api_version").and_then(|v| v.as_str()).unwrap_or("?"),
            obj.get("vbatt_mv").and_then(|v| v.as_u64()).unwrap_or(0),
            obj.get("pin_mux_mask").and_then(|v| v.as_str()).unwrap_or("0x0"),
            obj.get("can_fd").and_then(|v| v.as_bool()).unwrap_or(false),
            obj.get("open_ms").and_then(|v| v.as_u64()).unwrap_or(0),
            obj.get("vbatt_ms").and_then(|v| v.as_u64()).unwrap_or(0),
        );
    } else {
        eprintln!(
            "open failed: rc={} {}",
            obj.get("open_rc").and_then(|v| v.as_u64()).unwrap_or(0),
            obj.get("error").and_then(|v| v.as_str()).unwrap_or("")
        );
    }
    code
}

// ---------------------------------------------------------------------------
// run
// ---------------------------------------------------------------------------

fn cmd_run(args: &[String]) -> i32 {
    let as_json = args.iter().any(|a| a == "--json");
    let use_ap2500 = args.iter().any(|a| a == "--ap2500");
    let use_port = use_ap2500 || args.iter().any(|a| a == "--ap200");
    let use_topscan = args.iter().any(|a| a == "--topscan");
    if !as_json {
        println!(
            "vcibridge-probe: {}",
            if use_topscan {
                "TopScan backend"
            } else if use_ap2500 {
                "AP200 backend, AP2500 profile"
            } else if use_port {
                "AP200 backend"
            } else {
                "mock backend"
            }
        );
    }

    let selected = match install_selected_backend(args) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    if use_port || use_topscan {
        if as_json {
            use vcibridge::json::Json as J;
            let mut lines = Vec::new();
            let t0 = std::time::Instant::now();
            let rc = vcibridge::suite::run(&mut |line| lines.push(line.to_string()));
            let elapsed_ms = t0.elapsed().as_millis() as u64;
            let full = lines.join("\n");
            let checks = vcibridge::suite::checks(&full)
                .into_iter()
                .map(|(name, passed)| {
                    J::Obj(vec![
                        ("name".into(), J::Str(name.into())),
                        ("passed".into(), J::Bool(passed)),
                    ])
                })
                .collect();
            let out = J::Obj(vec![
                ("adapter".into(), J::Str(selected.into())),
                ("exit_code".into(), J::Num(rc as f64)),
                ("elapsed_ms".into(), J::Num(elapsed_ms as f64)),
                ("checks".into(), J::Arr(checks)),
                ("lines".into(), J::Arr(lines.into_iter().map(J::Str).collect())),
            ]);
            print!("{}", out.to_pretty());
            return rc;
        }
        // The shared vehicle suite (also run by the Android app).
        return vcibridge::suite::run(&mut |line| println!("{line}"));
    }

    if as_json {
        let (code, obj) = probe_capabilities_json(selected);
        print!("{}", obj.to_pretty());
        return code;
    }

    // Mock backend: a short ISO15765 smoke test.
    if vcibridge::engine::open(None) != 0 {
        eprintln!("open failed");
        return 2;
    }
    let mut api_buf = [0u8; j2534_spec::API_VERSION_MAX];
    let mut fw_buf = [0u8; j2534_spec::FIRMWARE_VERSION_MAX];
    let _ = vcibridge::engine::read_version(1, &mut api_buf, &mut fw_buf);
    println!("FW     : {}", cstr(&fw_buf));
    let (rc, mv) = vcibridge::engine::ioctl_read_vbatt();
    println!("VBATT  : rc={rc} {mv} mV ({:.2} V)", mv as f64 / 1000.0);

    let (rc, ch) = vcibridge::engine::connect(1, protocol::ISO15765, 0, 500_000);
    if rc != 0 {
        eprintln!("connect failed: rc={rc}");
        return 2;
    }
    println!("channel {ch} up (ISO15765 @500k)");

    // OBD-II live data: RPM (ISO15765 single-frame PCI 0x02).
    let mut data = (0x7DFu32).to_be_bytes().to_vec();
    data.extend_from_slice(&[0x02, 0x01, 0x0C]);
    let tx = vcibridge::backend::Msg::new(protocol::ISO15765, data);
    let (rc, n) = vcibridge::engine::write_msgs(ch, &mut [tx], std::time::Duration::from_secs(2));
    println!("write: rc={rc} n={n}");
    let (rc, rx) = vcibridge::engine::read_msgs(ch, 1, std::time::Duration::from_millis(300));
    if rc == 0 && !rx.is_empty() {
        let m = &rx[0];
        println!("read : {:02X?}", m.data);
        if m.data.len() >= 8 {
            let rpm = ((m.data[6] as u32) << 8 | m.data[7] as u32) / 4;
            println!("RPM  : {rpm}");
        }
    } else {
        println!("read : rc={rc} (no reply)");
    }

    vcibridge::engine::disconnect(ch);
    vcibridge::engine::close(1);
    0
}

// ---------------------------------------------------------------------------
// selftest — FFI-level smoke test through the real exported symbols
// ---------------------------------------------------------------------------

fn cmd_selftest() -> i32 {
    use std::ffi::CString;
    // Exercise the FFI against the mock backend unless a real one was requested.
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--topscan") {
        vcibridge::engine::install_backend(Box::new(
            vcibridge::backend::topscan::TopscanBackend::default(),
        ));
    } else if !args.iter().any(|a| a == "--ap200") {
        vcibridge::engine::install_backend(Box::new(
            vcibridge::backend::mock::MockBackend::new(),
        ));
    }
    vcibridge::engine::set_active_persona(vcibridge::profiles::standard_j2534_2());
    let mut dev: std::os::raw::c_ulong = 0;
    let name = CString::new("").unwrap();
    let rc = unsafe { vcibridge::PassThruOpen(name.as_ptr(), &mut dev) };
    println!("Open  -> rc={rc} dev={dev}");
    if rc != 0 {
        return 2;
    }
    let mut fw = [0u8; j2534_spec::FIRMWARE_VERSION_MAX];
    let mut api = [0u8; j2534_spec::API_VERSION_MAX];
    let mut dll = [0u8; j2534_spec::DLL_VERSION_MAX];
    let rc = unsafe {
        vcibridge::PassThruReadVersion(
            dev,
            fw.as_mut_ptr() as *mut std::ffi::c_char,
            dll.as_mut_ptr() as *mut std::ffi::c_char,
            api.as_mut_ptr() as *mut std::ffi::c_char,
        )
    };
    println!(
        "Version -> rc={rc} fw={} api={} dll={}",
        cstr(&fw),
        cstr(&api),
        cstr(&dll)
    );
    let mut ch: std::os::raw::c_ulong = 0;
    let rc = unsafe { vcibridge::PassThruConnect(dev, protocol::ISO15765 as c_ulong, 0, 500_000, &mut ch) };
    println!("Connect -> rc={rc} ch={ch}");
    if rc == 0 {
        let mut msg = PASSTHRU_MSG::new(protocol::ISO15765);
        let req: Vec<u8> = (0x7DFu32)
            .to_be_bytes()
            .iter()
            .copied()
            .chain([0x02, 0x01, 0x0D])
            .collect();
        msg.Data[..req.len()].copy_from_slice(&req);
        msg.DataSize = req.len() as u32;
        let mut n: std::os::raw::c_ulong = 1;
        let rc = unsafe { vcibridge::PassThruWriteMsgs(ch, &mut msg, &mut n, 2000) };
        println!("Write   -> rc={rc} n={n}");
        let mut n: std::os::raw::c_ulong = 1;
        let rc = unsafe { vcibridge::PassThruReadMsgs(ch, &mut msg, &mut n, 500) };
        println!("Read    -> rc={rc} n={n} data={:02X?}", &msg.Data[..msg.DataSize as usize]);
        unsafe { vcibridge::PassThruDisconnect(ch) };
    }
    unsafe { vcibridge::PassThruClose(dev) };
    unsafe { vcibridge::PassThruTerm() };
    0
}

fn cstr(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).into_owned()
}

// ---------------------------------------------------------------------------
// analyze — btsnoop -> candidate frames -> WireSpec proposal
// ---------------------------------------------------------------------------

fn cmd_analyze(args: &[String]) -> i32 {
    let Some(path) = args.first() else {
        eprintln!("usage: vcibridge-probe analyze <btsnoop_hci.log>");
        return 1;
    };
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("read {path}: {e}");
            return 1;
        }
    };
    let frames = if bytes.starts_with(b"btsnoop\0") {
        extract_rfcomm_btsnoop(&bytes)
    } else {
        eprintln!("not a btsnoop file (no magic) — treating as raw byte stream");
        vec![bytes]
    };
    if frames.is_empty() {
        eprintln!("no RFCOMM payload found in capture");
        return 2;
    }
    println!("RFCOMM payload segments: {}", frames.len());

    // Concatenate outbound (host->device) payloads: the AP200 protocol is
    // request/reply over one link, so direction separation matters. btsnoop
    // gives us direction; extract_rfcomm_btsnoop returns only host->device
    // for now (TODO: split when a real capture lands).
    let stream: Vec<u8> = frames.concat();
    println!("total bytes: {}", stream.len());

    propose_wirespec(&stream);
    0
}

/// Walk a btsnoop v1 capture and return RFCOMM SDU payloads.
///
/// btsnoop record: ts(8) orig_len(4) incl_len(4) flags(4) drops(4) pkt(…)
/// Inside: HCI ACL (handle/flags 2+2, length 2) -> L2CAP (len 2, cid 2) ->
/// RFCOMM (address 1, control 1, length 1|2, DLCI…) -> I-frame UI payload.
fn extract_rfcomm_btsnoop(b: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut p = 16usize; // file header
    while p + 24 <= b.len() {
        // btsnooz (Android ring-buffer dump) record header is NOT standard
        // btsnoop order: it is ol(4) il(4) flags(4) drops(4) ts(8), then the
        // packet. Payloads are truncated: incl_len < orig_len and the stride
        // is 24 + incl_len.
        let _orig = u32::from_be_bytes(b[p..p + 4].try_into().unwrap()) as usize;
        let incl = u32::from_be_bytes(b[p + 4..p + 8].try_into().unwrap()) as usize;
        let _flags = u32::from_be_bytes(b[p + 8..p + 12].try_into().unwrap());
        if p + 24 + incl > b.len() {
            break; // truncated tail record
        }
        let pkt = &b[p + 24..p + 24 + incl];
        p += 24 + incl;
        // HCI ACL data packet, type byte first.
        if pkt.is_empty() || pkt[0] != 0x02 || pkt.len() < 9 {
            continue;
        }
        let _handle_flags = u16::from_le_bytes([pkt[1], pkt[2]]);
        let acl_len = u16::from_le_bytes([pkt[3], pkt[4]]) as usize;
        let l2 = &pkt[5..5 + acl_len.min(pkt.len() - 5)];
        if l2.len() < 4 {
            continue;
        }
        let _l2_len = u16::from_le_bytes([l2[0], l2[1]]);
        let cid = u16::from_le_bytes([l2[2], l2[3]]);
        if cid < 0x0040 {
            continue; // dynamic CID = RFCOMM
        }
        let rf = &l2[4..];
        if rf.len() < 3 {
            continue;
        }
        // RFCOMM UIH frame: addr(1) ctrl(1) len(1|2) [credit(1) if P/F set]
        // then payload, then FCS(1) at frame end.
        // TS 07.10 length EA bit (bit 0): 1 = 1-byte length, 0 = 2-byte length.
        let _addr = rf[0];
        let _ctl = rf[1];
        let mut hdr = 3usize;
        let mut info_len = (rf[2] >> 1) as usize;
        if (rf[2] & 1) == 0 {
            if rf.len() < 4 {
                continue;
            }
            info_len = ((rf[2] as usize) >> 1) | ((rf[3] as usize) << 7);
            hdr = 4;
        }
        // UIH with P/F set carries one credit byte before the payload.
        if rf[1] & 0x10 != 0 && rf.len() > hdr {
            hdr += 1;
        }
        if info_len > 0 && rf.len() > hdr {
            let end = (hdr + info_len).min(rf.len());
            let payload = &rf[hdr..end];
            out.push(payload.to_vec());
        }
    }
    out
}

/// Decode and summarize AP200 RPC frames from an extracted RFCOMM stream.
fn propose_wirespec(stream: &[u8]) {
    let mut pairs = std::collections::HashMap::<[u8; 2], usize>::new();
    for w in stream.windows(2) {
        *pairs.entry([w[0], w[1]]).or_default() += 1;
    }
    let mut top: Vec<_> = pairs.into_iter().collect();
    top.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    println!("top byte pairs (magic candidates):");
    for (p, n) in top.iter().take(5) {
        println!("  {p:02X?}  x{n}");
    }

    let spec = WireSpec::default();
    let mut d = Decoder::new(spec.clone());
    let frames = d.push(stream);
    let _ = crc32c_ap200;
    println!(
        "AP200 WireSpec (magic {:02X?}, u32-LE total_len@4, req_id@8, hdr_sum@12, CRC32C-zero@end): decoded {} frames, {} bad",
        spec.magic,
        frames.len(),
        d.bad_frames
    );
    for f in frames.iter().take(12) {
        println!(
            "  req={:#010X} ch={:#010X} kind/st={:#04X} op={:#06X} pay({})={}",
            f.req_id,
            f.channel_id,
            f.kind_or_status,
            f.opcode,
            f.payload.len(),
            hex(&f.payload)
        );
    }
}

fn hex(b: &[u8]) -> String {
    let mut s = String::new();
    for x in b.iter().take(32) {
        s.push_str(&format!("{x:02X} "));
    }
    if b.len() > 32 {
        s.push_str("…");
    }
    s
}

// ---------------------------------------------------------------------------
// hex
// ---------------------------------------------------------------------------

fn cmd_hex(args: &[String]) -> i32 {
    let Some(path) = args.first() else {
        eprintln!("usage: vcibridge-probe hex <file>");
        return 1;
    };
    let mut f = std::fs::File::open(PathBuf::from(path)).unwrap_or_else(|e| {
        eprintln!("open: {e}");
        std::process::exit(1);
    });
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).unwrap();
    for (i, chunk) in buf.chunks(16).enumerate() {
        println!("{i:08X}  {:<48} |{}|", hex(chunk), String::from_utf8_lossy(chunk).replace('\n', "."));
    }
    0
}

/// `--ab key=val[,key=val...]`: the TopScan profile with single rows switched
/// to the AP200 value or off, for one-at-a-time A/B tests (T-012). Without
/// `--ab` this is exactly `TOPSCAN_PROFILE`.
fn topscan_ab_profile(args: &[String]) -> Result<vcibridge::backend::j2534_rpc::DeviceProfile, String> {
    use vcibridge::backend::j2534_rpc::{AP200_PROFILE, TOPSCAN_PROFILE};
    let mut p = TOPSCAN_PROFILE.clone();
    let Some(i) = args.iter().position(|a| a == "--ab") else {
        return Ok(p);
    };
    let spec = args.get(i + 1).ok_or("--ab needs key=val[,key=val]")?;
    for kv in spec.split(',') {
        let (k, v) = kv.split_once('=').ok_or(format!("bad --ab item '{kv}'"))?;
        let on = matches!(v, "1" | "on" | "true");
        match k {
            "simplehdr" => p.simple_write_header = on,
            "postconnect" => match v {
                "none" => p.post_connect = vcibridge::backend::j2534_rpc::no_post_connect,
                "ap200" => p.post_connect = AP200_PROFILE.post_connect,
                _ => return Err(format!("postconnect=none|ap200, got '{v}'")),
            },
            "wireproto" if v == "ap200" => p.wire_proto = AP200_PROFILE.wire_proto,
            "handshake" if v == "ap200" => p.open_handshake = AP200_PROFILE.open_handshake,
            _ => return Err(format!("unknown --ab item '{kv}'")),
        }
    }
    println!("A/B profile override: {spec}");
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn info_json_reports_mock_capabilities() {
        vcibridge::engine::term();
        vcibridge::engine::install_backend(Box::new(vcibridge::backend::mock::MockBackend::new()));
        let (code, obj) = probe_capabilities_json("mock");
        assert_eq!(code, 0);
        let reparsed = vcibridge::json::parse(&obj.to_pretty()).unwrap();
        assert_eq!(reparsed.get("ok").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(reparsed.get("adapter").and_then(|v| v.as_str()), Some("mock"));
        assert_eq!(reparsed.get("can_fd").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(reparsed.get("pin_mux_mask").and_then(|v| v.as_str()), Some("0x7FE77FE7"));
        assert!(!reparsed.get("protocols").and_then(|v| v.as_arr()).unwrap().is_empty());
    }
}
