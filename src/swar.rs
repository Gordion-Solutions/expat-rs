//! Byte tests eight bytes at a time ("SIMD within a register"), for the
//! scans that every byte of the input goes through.

const ONES: u64 = u64::from_ne_bytes([0x01; 8]);
const HIGHS: u64 = u64::from_ne_bytes([0x80; 8]);

/// The bytes of `bytes` as words of eight, and the bytes left over.
pub(crate) fn words(bytes: &[u8]) -> (impl Iterator<Item = u64> + '_, &[u8]) {
    let chunks = bytes.chunks_exact(8);
    let rest = chunks.remainder();
    (chunks.map(|c| u64::from_ne_bytes(c.try_into().expect("eight bytes"))), rest)
}

/// Non-zero if any byte of `v` is `b`.
pub(crate) fn has_byte(v: u64, b: u8) -> u64 {
    let x = v ^ (ONES * u64::from(b));
    x.wrapping_sub(ONES) & !x & HIGHS
}

/// The top bit of each byte of `v` that is `b`, and no other bits: exact,
/// so the bits can be counted (unlike `has_byte`'s, which may also mark a
/// byte after a match).
pub(crate) fn eq_mask(v: u64, b: u8) -> u64 {
    const LOWS: u64 = !HIGHS;
    let x = v ^ (ONES * u64::from(b));
    // A byte of `x` is zero exactly when adding 0x7F to its low seven bits
    // doesn't reach its top bit and that bit is clear too.
    !(((x & LOWS) + LOWS) | x) & HIGHS
}

/// Non-zero if any byte of `v` is less than `n` (at most 128).
pub(crate) fn has_less(v: u64, n: u8) -> u64 {
    v.wrapping_sub(ONES * u64::from(n)) & !v & HIGHS
}

/// How many bytes of `v` are UTF-8 continuation bytes (`10xxxxxx`).
pub(crate) fn continuation_bytes(v: u64) -> u32 {
    // The high bit of each byte whose top two bits are 1 then 0.
    (v & !(v << 1) & HIGHS).count_ones()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn word(bytes: [u8; 8]) -> u64 {
        u64::from_ne_bytes(bytes)
    }

    #[test]
    fn byte_tests_agree_with_plain_ones() {
        // Every byte value in every lane, with other lanes set to values
        // that could mislead a carry or a borrow.
        for fill in [0x00, 0x01, 0x1F, 0x20, 0x7F, 0x80, 0xBF, 0xC0, 0xEF, 0xFF] {
            for lane in 0..8 {
                for b in 0..=255u8 {
                    let mut bytes = [fill; 8];
                    bytes[lane] = b;
                    let v = word(bytes);
                    for target in [b'\n', b'\r', 0xEF] {
                        assert_eq!(has_byte(v, target) != 0, bytes.contains(&target), "{bytes:?} {target}");
                        let lanes: Vec<u8> = (0..8).map(|i| bytes[i] == target).map(u8::from).collect();
                        let mask = u64::from_ne_bytes(std::array::from_fn(|i| lanes[i] << 7));
                        assert_eq!(eq_mask(v, target), mask, "{bytes:?} {target}");
                    }
                    assert_eq!(has_less(v, 0x20) != 0, bytes.iter().any(|&x| x < 0x20), "{bytes:?}");
                    let cont = bytes.iter().filter(|&&x| x & 0xC0 == 0x80).count() as u32;
                    assert_eq!(continuation_bytes(v), cont, "{bytes:?}");
                }
            }
        }
    }
}
