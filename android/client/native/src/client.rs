// SPDX-License-Identifier: Apache-2.0
//! The client side of a session: typed calls over the session socket.
//! One call at a time (a J2534 device serializes calls anyway); the
//! implementer answers every request, so a call only fails early when the
//! socket does.

use crate::wire::{self, func, read_frame, write_frame, Param, Reader, WireMsg, Writer};
use std::io::{Read, Write};
use std::sync::Mutex;

/// A J2534 status code (`0` never appears as an error).
pub type Status = i32;

trait Stream: Read + Write + Send {}
impl<T: Read + Write + Send> Stream for T {}

struct Inner {
    stream: Box<dyn Stream>,
    next_id: u32,
    dead: bool,
}

/// A connected session.
pub struct Session {
    inner: Mutex<Inner>,
    /// The implementer's name from `HELLO`.
    pub implementer: String,
}

impl Session {
    /// Say `HELLO` over `stream` and return the session.
    pub fn handshake<S: Read + Write + Send + 'static>(stream: S, client: &str) -> Result<Session, Status> {
        let s = Session {
            inner: Mutex::new(Inner { stream: Box::new(stream), next_id: 1, dead: false }),
            implementer: String::new(),
        };
        let mut w = Writer::new();
        w.u32(wire::PROTOCOL_VERSION).str(client);
        let body = s.call(func::HELLO, &w.0)?;
        let mut r = Reader::new(&body);
        let version = r.u32().map_err(|_| wire::status::ERR_FAILED)?;
        let implementer = r.str().map_err(|_| wire::status::ERR_FAILED)?;
        if version != wire::PROTOCOL_VERSION {
            return Err(wire::status::ERR_NOT_SUPPORTED);
        }
        Ok(Session { implementer, ..s })
    }

    /// Send one request and return the reply body after its status word,
    /// or the non-zero status.
    pub fn call(&self, f: u16, body: &[u8]) -> Result<Vec<u8>, Status> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.dead {
            return Err(wire::status::ERR_DEVICE_NOT_CONNECTED);
        }
        let id = g.next_id;
        g.next_id = g.next_id.wrapping_add(1);
        let reply = write_frame(&mut g.stream, id, f, body).and_then(|_| loop {
            let fr = read_frame(&mut g.stream)?;
            if fr.id == id {
                break Ok(fr);
            }
        });
        let fr = match reply {
            Ok(fr) => fr,
            Err(_) => {
                g.dead = true;
                return Err(wire::status::ERR_DEVICE_NOT_CONNECTED);
            }
        };
        let mut r = Reader::new(&fr.body);
        match r.i32() {
            Ok(0) => Ok(fr.body[4..].to_vec()),
            Ok(st) => Err(st),
            Err(_) => Err(wire::status::ERR_FAILED),
        }
    }

    pub fn is_dead(&self) -> bool {
        self.inner.lock().map(|g| g.dead).unwrap_or(true)
    }

    fn u32_reply(&self, f: u16, w: &Writer) -> Result<u32, Status> {
        let b = self.call(f, &w.0)?;
        Reader::new(&b).u32().map_err(|_| wire::status::ERR_FAILED)
    }

    pub fn open(&self, name: &str) -> Result<u32, Status> {
        let mut w = Writer::new();
        w.str(name);
        self.u32_reply(func::OPEN, &w)
    }

    pub fn close(&self, device: u32) -> Result<(), Status> {
        let mut w = Writer::new();
        w.u32(device);
        self.call(func::CLOSE, &w.0).map(drop)
    }

    pub fn connect(&self, device: u32, protocol: u32, flags: u32, baud: u32) -> Result<u32, Status> {
        let mut w = Writer::new();
        w.u32(device).u32(protocol).u32(flags).u32(baud);
        self.u32_reply(func::CONNECT, &w)
    }

    pub fn disconnect(&self, channel: u32) -> Result<(), Status> {
        let mut w = Writer::new();
        w.u32(channel);
        self.call(func::DISCONNECT, &w.0).map(drop)
    }

    /// `(status, messages)`: J2534 can return messages with a non-zero status
    /// (a timeout after a partial read).
    pub fn read_msgs(&self, channel: u32, max: u32, timeout_ms: u32) -> (Status, Vec<WireMsg>) {
        let mut w = Writer::new();
        w.u32(channel).u32(max).u32(timeout_ms);
        let b = match self.call(func::READ_MSGS, &w.0) {
            Ok(b) => b,
            Err(st) => return (st, Vec::new()),
        };
        let mut r = Reader::new(&b);
        let parsed = (|| {
            let st = r.i32()?;
            let n = r.u32()?;
            let mut v = Vec::with_capacity(n.min(1024) as usize);
            for _ in 0..n {
                v.push(r.msg()?);
            }
            Ok::<_, wire::WireError>((st, v))
        })();
        parsed.unwrap_or((wire::status::ERR_FAILED, Vec::new()))
    }

    /// `(status, messages written)`.
    pub fn write_msgs(&self, channel: u32, msgs: &[WireMsg], timeout_ms: u32) -> (Status, u32) {
        let mut w = Writer::new();
        w.u32(channel).u32(timeout_ms).u32(msgs.len() as u32);
        for m in msgs {
            w.msg(m);
        }
        match self.call(func::WRITE_MSGS, &w.0) {
            Ok(b) => {
                let mut r = Reader::new(&b);
                match (r.i32(), r.u32()) {
                    (Ok(st), Ok(n)) => (st, n),
                    _ => (wire::status::ERR_FAILED, 0),
                }
            }
            Err(st) => (st, 0),
        }
    }

    pub fn start_periodic(&self, channel: u32, msg: &WireMsg, interval_ms: u32) -> Result<u32, Status> {
        let mut w = Writer::new();
        w.u32(channel).msg(msg).u32(interval_ms);
        self.u32_reply(func::START_PERIODIC_MSG, &w)
    }

    pub fn stop_periodic(&self, channel: u32, id: u32) -> Result<(), Status> {
        let mut w = Writer::new();
        w.u32(channel).u32(id);
        self.call(func::STOP_PERIODIC_MSG, &w.0).map(drop)
    }

    pub fn start_filter(
        &self,
        channel: u32,
        kind: u32,
        mask: &WireMsg,
        pattern: &WireMsg,
        flow: Option<&WireMsg>,
    ) -> Result<u32, Status> {
        let mut w = Writer::new();
        w.u32(channel).u32(kind).msg(mask).msg(pattern);
        match flow {
            Some(f) => w.u8(1).msg(f),
            None => w.u8(0),
        };
        self.u32_reply(func::START_MSG_FILTER, &w)
    }

    pub fn stop_filter(&self, channel: u32, id: u32) -> Result<(), Status> {
        let mut w = Writer::new();
        w.u32(channel).u32(id);
        self.call(func::STOP_MSG_FILTER, &w.0).map(drop)
    }

    pub fn set_programming_voltage(&self, device: u32, pin: u32, voltage: u32) -> Result<(), Status> {
        let mut w = Writer::new();
        w.u32(device).u32(pin).u32(voltage);
        self.call(func::SET_PROGRAMMING_VOLTAGE, &w.0).map(drop)
    }

    /// `(firmware, dll, api)` version strings.
    pub fn read_version(&self, device: u32) -> Result<(String, String, String), Status> {
        let mut w = Writer::new();
        w.u32(device);
        let b = self.call(func::READ_VERSION, &w.0)?;
        let mut r = Reader::new(&b);
        (|| Ok::<_, wire::WireError>((r.str()?, r.str()?, r.str()?)))().map_err(|_| wire::status::ERR_FAILED)
    }

    pub fn last_error(&self) -> Result<String, Status> {
        let b = self.call(func::GET_LAST_ERROR, &[])?;
        Reader::new(&b).str().map_err(|_| wire::status::ERR_FAILED)
    }

    /// An ioctl with a known parameter shape (see [`wire::ioctl_shapes`]).
    pub fn ioctl(&self, handle: u32, id: u32, input: &Param) -> Result<Param, Status> {
        let mut w = Writer::new();
        w.u32(handle).u32(id).param(input);
        let b = self.call(func::IOCTL, &w.0)?;
        Reader::new(&b).param().map_err(|_| wire::status::ERR_FAILED)
    }
}
