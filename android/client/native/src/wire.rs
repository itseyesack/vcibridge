// SPDX-License-Identifier: Apache-2.0
//! The session wire protocol (android/spec/PROTOCOL.md): length-prefixed
//! frames over a stream socket. Shared by clients and implementers, so both
//! sides encode and decode with the same code.
//!
//! Frame: `u32 length` (of everything after it), `u32 request id`,
//! `u16 function`, `u16 flags`, then the body. A reply body starts with an
//! `i32` status (a J2534 status code). Integers are little-endian.

use std::io::{self, Read, Write};

/// Protocol version spoken by this code (sent in `HELLO`).
pub const PROTOCOL_VERSION: u32 = 1;
/// Largest frame either side accepts.
pub const MAX_FRAME: usize = 8 << 20;
/// J2534 `PASSTHRU_MSG` data capacity.
pub const MSG_DATA_MAX: usize = 4128;

/// Function codes (one per J2534 function, plus `HELLO`).
pub mod func {
    pub const HELLO: u16 = 0x00;
    pub const OPEN: u16 = 0x01;
    pub const CLOSE: u16 = 0x02;
    pub const CONNECT: u16 = 0x03;
    pub const DISCONNECT: u16 = 0x04;
    pub const READ_MSGS: u16 = 0x05;
    pub const WRITE_MSGS: u16 = 0x06;
    pub const START_PERIODIC_MSG: u16 = 0x07;
    pub const STOP_PERIODIC_MSG: u16 = 0x08;
    pub const START_MSG_FILTER: u16 = 0x09;
    pub const STOP_MSG_FILTER: u16 = 0x0A;
    pub const SET_PROGRAMMING_VOLTAGE: u16 = 0x0B;
    pub const READ_VERSION: u16 = 0x0C;
    pub const GET_LAST_ERROR: u16 = 0x0D;
    pub const IOCTL: u16 = 0x0E;
}

/// J2534 status codes used by the protocol itself.
pub mod status {
    pub const NOERROR: i32 = 0x00;
    pub const ERR_NOT_SUPPORTED: i32 = 0x01;
    pub const ERR_NULL_PARAMETER: i32 = 0x04;
    pub const ERR_FAILED: i32 = 0x07;
    pub const ERR_DEVICE_NOT_CONNECTED: i32 = 0x08;
    pub const ERR_DEVICE_IN_USE: i32 = 0x0E;
    pub const ERR_INVALID_IOCTL_ID: i32 = 0x0F;
}

/// J2534-1 v04.04 ioctl IDs whose parameter shapes the protocol knows.
pub mod ioctl {
    pub const GET_CONFIG: u32 = 0x01;
    pub const SET_CONFIG: u32 = 0x02;
    pub const READ_VBATT: u32 = 0x03;
    pub const FIVE_BAUD_INIT: u32 = 0x04;
    pub const FAST_INIT: u32 = 0x05;
    pub const CLEAR_TX_BUFFER: u32 = 0x07;
    pub const CLEAR_RX_BUFFER: u32 = 0x08;
    pub const CLEAR_PERIODIC_MSGS: u32 = 0x09;
    pub const CLEAR_MSG_FILTERS: u32 = 0x0A;
    pub const CLEAR_FUNCT_MSG_LOOKUP_TABLE: u32 = 0x0B;
    pub const ADD_TO_FUNCT_MSG_LOOKUP_TABLE: u32 = 0x0C;
    pub const DELETE_FROM_FUNCT_MSG_LOOKUP_TABLE: u32 = 0x0D;
    pub const READ_PROG_VOLTAGE: u32 = 0x0E;
    pub const SW_CAN_HS: u32 = 0x8000;
    pub const SW_CAN_NS: u32 = 0x8001;
    pub const GET_DEVICE_INFO: u32 = 0x800C;
    pub const GET_PROTOCOL_INFO: u32 = 0x800D;
}

/// Shape of an ioctl's input or output parameter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    None,
    /// `SCONFIG_LIST`
    ConfigList,
    /// `SBYTE_ARRAY`
    Bytes,
    /// `PASSTHRU_MSG`
    Msg,
    /// `unsigned long` out-value
    U32,
    /// J2534-2 `SPARAM_LIST` (`Parameter, Value, Supported` triples)
    ParamList,
}

/// `(input, output)` shapes for a known ioctl, `None` for an unknown one.
pub fn ioctl_shapes(id: u32) -> Option<(Shape, Shape)> {
    use ioctl::*;
    Some(match id {
        // J2534 fills the values into the caller's input list; the reply
        // carries the list and the client writes the values back.
        GET_CONFIG => (Shape::ConfigList, Shape::ConfigList),
        SET_CONFIG => (Shape::ConfigList, Shape::None),
        READ_VBATT | READ_PROG_VOLTAGE => (Shape::None, Shape::U32),
        FIVE_BAUD_INIT => (Shape::Bytes, Shape::Bytes),
        FAST_INIT => (Shape::Msg, Shape::Msg),
        CLEAR_TX_BUFFER | CLEAR_RX_BUFFER | CLEAR_PERIODIC_MSGS | CLEAR_MSG_FILTERS
        | CLEAR_FUNCT_MSG_LOOKUP_TABLE | SW_CAN_HS | SW_CAN_NS => (Shape::None, Shape::None),
        ADD_TO_FUNCT_MSG_LOOKUP_TABLE | DELETE_FROM_FUNCT_MSG_LOOKUP_TABLE => (Shape::Bytes, Shape::None),
        GET_DEVICE_INFO | GET_PROTOCOL_INFO => (Shape::ParamList, Shape::ParamList),
        _ => return None,
    })
}

/// A `PASSTHRU_MSG` on the wire: five `u32` header fields, then the data.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WireMsg {
    pub protocol_id: u32,
    pub rx_status: u32,
    pub tx_flags: u32,
    pub timestamp: u32,
    pub extra_data_index: u32,
    pub data: Vec<u8>,
}

/// An ioctl parameter value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Param {
    None,
    ConfigList(Vec<(u32, u32)>),
    Bytes(Vec<u8>),
    Msg(WireMsg),
    U32(u32),
    /// `(Parameter, Value, Supported)` triples (`SPARAM_LIST`).
    ParamList(Vec<(u32, u32, u32)>),
}

/// Malformed or truncated body.
#[derive(Debug, PartialEq, Eq)]
pub struct WireError;

impl From<WireError> for io::Error {
    fn from(_: WireError) -> Self {
        io::Error::new(io::ErrorKind::InvalidData, "malformed session frame")
    }
}

/// Body builder.
#[derive(Default)]
pub struct Writer(pub Vec<u8>);

impl Writer {
    pub fn new() -> Self {
        Writer(Vec::with_capacity(64))
    }
    pub fn u8(&mut self, v: u8) -> &mut Self {
        self.0.push(v);
        self
    }
    pub fn u32(&mut self, v: u32) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn i32(&mut self, v: i32) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn bytes(&mut self, b: &[u8]) -> &mut Self {
        self.u32(b.len() as u32);
        self.0.extend_from_slice(b);
        self
    }
    pub fn str(&mut self, s: &str) -> &mut Self {
        self.bytes(s.as_bytes())
    }
    pub fn msg(&mut self, m: &WireMsg) -> &mut Self {
        self.u32(m.protocol_id)
            .u32(m.rx_status)
            .u32(m.tx_flags)
            .u32(m.timestamp)
            .u32(m.extra_data_index)
            .bytes(&m.data)
    }
    pub fn param(&mut self, p: &Param) -> &mut Self {
        match p {
            Param::None => self.u8(0),
            Param::ConfigList(l) => {
                self.u8(1).u32(l.len() as u32);
                for (k, v) in l {
                    self.u32(*k).u32(*v);
                }
                self
            }
            Param::Bytes(b) => self.u8(2).bytes(b),
            Param::Msg(m) => self.u8(3).msg(m),
            Param::U32(v) => self.u8(4).u32(*v),
            Param::ParamList(l) => {
                self.u8(5).u32(l.len() as u32);
                for (p, v, s) in l {
                    self.u32(*p).u32(*v).u32(*s);
                }
                self
            }
        }
    }
}

/// Body reader.
pub struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Reader { buf, pos: 0 }
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8], WireError> {
        let end = self.pos.checked_add(n).ok_or(WireError)?;
        let s = self.buf.get(self.pos..end).ok_or(WireError)?;
        self.pos = end;
        Ok(s)
    }
    pub fn u8(&mut self) -> Result<u8, WireError> {
        Ok(self.take(1)?[0])
    }
    pub fn u32(&mut self) -> Result<u32, WireError> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    pub fn i32(&mut self) -> Result<i32, WireError> {
        Ok(i32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    pub fn bytes(&mut self) -> Result<Vec<u8>, WireError> {
        let n = self.u32()? as usize;
        Ok(self.take(n)?.to_vec())
    }
    pub fn str(&mut self) -> Result<String, WireError> {
        String::from_utf8(self.bytes()?).map_err(|_| WireError)
    }
    pub fn msg(&mut self) -> Result<WireMsg, WireError> {
        let m = WireMsg {
            protocol_id: self.u32()?,
            rx_status: self.u32()?,
            tx_flags: self.u32()?,
            timestamp: self.u32()?,
            extra_data_index: self.u32()?,
            data: self.bytes()?,
        };
        if m.data.len() > MSG_DATA_MAX {
            return Err(WireError);
        }
        Ok(m)
    }
    pub fn param(&mut self) -> Result<Param, WireError> {
        Ok(match self.u8()? {
            0 => Param::None,
            1 => {
                let n = self.u32()? as usize;
                if n > 4096 {
                    return Err(WireError);
                }
                let mut l = Vec::with_capacity(n);
                for _ in 0..n {
                    l.push((self.u32()?, self.u32()?));
                }
                Param::ConfigList(l)
            }
            2 => Param::Bytes(self.bytes()?),
            3 => Param::Msg(self.msg()?),
            4 => Param::U32(self.u32()?),
            5 => {
                let n = self.u32()? as usize;
                if n > 4096 {
                    return Err(WireError);
                }
                let mut l = Vec::with_capacity(n);
                for _ in 0..n {
                    l.push((self.u32()?, self.u32()?, self.u32()?));
                }
                Param::ParamList(l)
            }
            _ => return Err(WireError),
        })
    }
}

/// One frame: request id, function, body (the flags field is reserved, 0).
#[derive(Debug, PartialEq, Eq)]
pub struct Frame {
    pub id: u32,
    pub func: u16,
    pub body: Vec<u8>,
}

pub fn write_frame(w: &mut impl Write, id: u32, func: u16, body: &[u8]) -> io::Result<()> {
    let mut out = Vec::with_capacity(12 + body.len());
    out.extend_from_slice(&((8 + body.len()) as u32).to_le_bytes());
    out.extend_from_slice(&id.to_le_bytes());
    out.extend_from_slice(&func.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(body);
    w.write_all(&out)?;
    w.flush()
}

pub fn read_frame(r: &mut impl Read) -> io::Result<Frame> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if !(8..=MAX_FRAME).contains(&len) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad session frame length"));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    Ok(Frame {
        id: u32::from_le_bytes(buf[0..4].try_into().unwrap()),
        func: u16::from_le_bytes(buf[4..6].try_into().unwrap()),
        body: buf[8..].to_vec(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_and_body_roundtrip() {
        let m = WireMsg { protocol_id: 6, tx_flags: 0x40, data: vec![0, 0, 7, 0xE0, 0x3E], ..Default::default() };
        let mut w = Writer::new();
        w.u32(7).msg(&m).param(&Param::ConfigList(vec![(1, 500_000), (3, 0)])).str("ok");
        let mut wire = Vec::new();
        write_frame(&mut wire, 42, func::WRITE_MSGS, &w.0).unwrap();
        let f = read_frame(&mut wire.as_slice()).unwrap();
        assert_eq!((f.id, f.func), (42, func::WRITE_MSGS));
        let mut r = Reader::new(&f.body);
        assert_eq!(r.u32().unwrap(), 7);
        assert_eq!(r.msg().unwrap(), m);
        assert_eq!(r.param().unwrap(), Param::ConfigList(vec![(1, 500_000), (3, 0)]));
        assert_eq!(r.str().unwrap(), "ok");
        assert_eq!(r.u8(), Err(WireError));
    }

    #[test]
    fn oversized_and_truncated_input_is_rejected() {
        let mut big = Vec::new();
        big.extend_from_slice(&((MAX_FRAME + 1) as u32).to_le_bytes());
        assert!(read_frame(&mut big.as_slice()).is_err());
        let mut r = Reader::new(&[5, 0, 0, 0, 1]); // claims 5 bytes, has 1
        assert_eq!(r.bytes(), Err(WireError));
        let mut w = Writer::new();
        w.msg(&WireMsg { data: vec![0; MSG_DATA_MAX + 1], ..Default::default() });
        assert_eq!(Reader::new(&w.0).msg(), Err(WireError));
    }
}
