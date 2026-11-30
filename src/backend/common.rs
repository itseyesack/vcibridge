//! Codec helpers shared by more than one backend.
//!
//! Both the Autel AP200 and the Topdon TopScan frame their wire traffic with
//! the same CRC32-C variant (Castagnoli reflected polynomial, `init = 0`,
//! `xorout = 0`), so the table and both variants live here once.

/// Shared CRC32-C (Castagnoli, reflected poly `0x82F6_3B78) lookup table.
pub fn crc32c_table() -> &'static [u32; 256] {
    use std::sync::OnceLock;
    static TABLE: OnceLock<[u32; 256]> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut t = [0u32; 256];
        for i in 0..256u32 {
            let mut c = i;
            for _ in 0..8 {
                c = if c & 1 != 0 { (c >> 1) ^ 0x82F6_3B78 } else { c >> 1 };
            }
            t[i as usize] = c;
        }
        t
    })
}

/// Standard RFC 3720 CRC32-C (init `0xFFFFFFFF`, xorout `0xFFFFFFFF`).
pub fn crc32c(data: &[u8]) -> u32 {
    let table = crc32c_table();
    let mut c = 0xFFFF_FFFFu32;
    for &b in data {
        c = table[((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8);
    }
    !c
}

/// CRC32-C with `init = 0, xorout = 0` — the variant both the AP200 RPC
/// trailer and the TopScan envelope trailer use.
pub fn crc32c_zero_init(data: &[u8]) -> u32 {
    let table = crc32c_table();
    let mut c = 0u32;
    for &b in data {
        c = table[((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8);
    }
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32c_known_vector() {
        // RFC 3720 check value.
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
    }

    #[test]
    fn crc32c_zero_init_vector() {
        // crcmod.mkCrcFun(0x11EDC6F41, initCrc=0, xorOut=0) over b"123456789".
        assert_eq!(crc32c_zero_init(b"123456789"), 0x58E3_FA20);
    }
}
