use crate::disc_reader::SECTOR_LEN;

use crc_fast::{checksum, CrcAlgorithm};
use fearless_simd::{Bytes, Level, Simd, SimdBase, SimdMask, dispatch};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum EccError {

}


/// Computes the P and Q parity of a sector in place, with the SIMD level
/// `ecc_level` picks.
pub(crate) fn calc_ecc_simd_inplace(sector: &mut [u8; SECTOR_LEN]) {
    calc_ecc_at_level(ecc_level(), sector);
}

/// The best SIMD level the CPU has, except AVX2 where AVX-512 is
/// available. The kernel's time is mostly chains of dependent steps, and at
/// 64 lanes P and Q split into only 2 and 1 chains to overlap, against 3
/// and 2 at 32: AVX-512 measured 388 ns a sector, AVX2 339 ns, on Zen 5.
fn ecc_level() -> Level {
    let level = Level::new();
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    if let Some(avx2) = level.as_avx2() {
        return avx2.level();
    }
    level
}

/// `calc_ecc_simd_inplace` at a given level, so tests can run each level
/// the machine has, not only the best one.
///
/// The sector is an array, not a slice, so its length reaches the kernel
/// as part of the type: `dispatch!` calls the kernel through a separate
/// function per level, and a slice's checked length wouldn't cross that
/// call without whole-program optimisation.
fn calc_ecc_at_level(level: Level, sector: &mut [u8; SECTOR_LEN]) {
    // Without SIMD the kernel would run one lane at a time; the bitwise
    // code does the same work with less bookkeeping.
    if level.is_fallback() {
        calc_ecc_bitwise(sector);
        return;
    }
    dispatch!(level, simd => ecc_kernel(simd, sector));
}


/// Bytes 12..2248 of a sector, as the ECC sees them: 26 rows of 86 bytes
/// (43 little-endian words). Rows 0..24 are the header and user data,
/// rows 24 and 25 the P parity, which Q also covers.
const ROW_START: usize = 12;
const ROW_LEN: usize = 86;
const DATA_ROWS: usize = 24;
const ROWS: usize = DATA_ROWS + 2;
const WORDS_PER_ROW: usize = ROW_LEN / 2;

const P_START: usize = ROW_START + DATA_ROWS * ROW_LEN;
const Q_START: usize = P_START + 2 * ROW_LEN;
/// Q parity bytes per half: 26 diagonals of one word each.
const Q_LEN: usize = 2 * ROWS;

/// Widest vector the kernel supports, in u8 lanes (AVX-512). The scratch
/// buffers are sized for it; `ecc_kernel` fails to build for a wider one.
const MAX_LANES: usize = 64;

/// Length of each Q column buffer: the column's 26 words, then repeated
/// so a load starting anywhere in the first 52 bytes never wraps.
const Q_COL_LEN: usize = Q_LEN + MAX_LANES;
// The repeat after the words is one full copy and part of another.
const _: () = assert!(Q_LEN <= MAX_LANES && MAX_LANES <= 2 * Q_LEN);


/// The P and Q parity of a 2352-byte sector, at SIMD level `simd`.
///
/// Low and high bytes of each word take the same byte-wise math, so every
/// byte is its own lane.
///
/// - P: lane j runs down column j of the 24 data rows. A row's 86 bytes
///   are contiguous, so they load straight from the sector. The last load
///   of a row runs into the next row, or for row 23 into the old P bytes;
///   those lanes are past byte 86 and dropped, and each lane's math only
///   uses that lane.
/// - Q: lane k = 2d + b is byte b of diagonal d, which at word column c
///   reads row (d + c) % 26. Each column's words are copied into a buffer
///   and repeated, so a diagonal's bytes are contiguous there.
#[inline(always)]
#[expect(
    clippy::inline_always,
    reason = "fearless_simd enables the SIMD level's target features in \
              `dispatch!`; code between there and the vector operations must \
              be inlined to compile with them"
)]
fn ecc_kernel<S: Simd>(simd: S, sector: &mut [u8; SECTOR_LEN]) {
    // The vector counts for P (86 lanes) and Q (52) at each width, as
    // const parameters so the arrays of vectors have exact sizes: then the
    // loops over them unroll and the vectors stay in registers. With
    // run-time counts LLVM kept them in memory and AVX2 got 20% slower.
    match S::u8s::LEN {
        64 => ecc_kernel_with::<S, 2, 1>(simd, sector),
        32 => ecc_kernel_with::<S, 3, 2>(simd, sector),
        16 => ecc_kernel_with::<S, 6, 4>(simd, sector),
        // No fearless_simd level has another u8 width.
        _ => calc_ecc_bitwise(sector),
    }
}

/// `ecc_kernel` with `P_VECS` vectors covering a row's 86 bytes and
/// `Q_VECS` covering Q's 52.
#[inline(always)]
#[expect(clippy::inline_always, reason = "see `ecc_kernel`")]
#[expect(
    clippy::indexing_slicing,
    reason = "the sector is a 2352-byte array; \
              the furthest P load ends at 12 + 23 * 86 + 2 * 64 = 2118, \
              and the scratch buffers hold P_VECS and Q_VECS vectors"
)]
fn ecc_kernel_with<S: Simd, const P_VECS: usize, const Q_VECS: usize>(
    simd: S,
    sector: &mut [u8; SECTOR_LEN],
) {
    let lanes = S::u8s::LEN;
    // Plain asserts, not `const` ones: every arm of `ecc_kernel`'s match is
    // compiled for every level, including arms the level never takes. In
    // the arm it takes, each is constant and true, so it compiles away.
    assert!(P_VECS * lanes >= ROW_LEN && P_VECS * lanes <= 2 * MAX_LANES, "P vectors");
    assert!(Q_VECS * lanes >= Q_LEN && Q_VECS * lanes <= MAX_LANES, "Q vectors");
    let zero = S::u8s::splat(simd, 0);

    // Each LFSR step needs the one before it, so one vector's steps run one
    // after another. All of a row's vectors step together, so their chains
    // overlap.
    let mut p1 = [zero; P_VECS];
    let mut p0 = [zero; P_VECS];
    for row in 0..DATA_ROWS {
        let row_start = ROW_START + row * ROW_LEN;
        for i in 0..P_VECS {
            let at = row_start + i * lanes;
            let data = S::u8s::from_slice(simd, &sector[at..at + lanes]);
            let (x2, x3) = gf_mul_2_3::<S>(p1[i] ^ data);
            p1[i] = p0[i] ^ x3;
            p0[i] = x2;
        }
    }
    let mut p1_bytes = [0u8; 2 * MAX_LANES];
    let mut p0_bytes = [0u8; 2 * MAX_LANES];
    for i in 0..P_VECS {
        p1[i].store_slice(&mut p1_bytes[i * lanes..(i + 1) * lanes]);
        p0[i].store_slice(&mut p0_bytes[i * lanes..(i + 1) * lanes]);
    }
    sector[P_START..P_START + ROW_LEN].copy_from_slice(&p1_bytes[..ROW_LEN]);
    sector[P_START + ROW_LEN..Q_START].copy_from_slice(&p0_bytes[..ROW_LEN]);

    // Q the same way. At column c, vector i reads the column's buffer
    // (see `fill_q_column`) from (2c + i * lanes) % 52; the buffer repeats, so
    // `offset` is 2c % 52 and the load never wraps
    // (offset + Q_VECS * lanes <= 50 + 64).
    let mut q1 = [zero; Q_VECS];
    let mut q0 = [zero; Q_VECS];
    let mut offset = 0;
    // The columns are built a tile of 8 at a time into one reused buffer,
    // not all 43 up front: that array was 5 KB, zeroed with a `memset`
    // call and needing stack probes on every sector, and measured 4-11%
    // slower. A tile's columns are all written before any is loaded, so
    // the vector loads don't wait on the small stores that built them.
    let mut tile = [[0u8; Q_COL_LEN]; Q_TILE];
    for tile_start in (0..WORDS_PER_ROW).step_by(Q_TILE) {
        let width = Q_TILE.min(WORDS_PER_ROW - tile_start);
        for (t, col) in tile.iter_mut().take(width).enumerate() {
            fill_q_column(sector, tile_start + t, col);
        }
        for col in tile.iter().take(width) {
            q_step(simd, &mut q1, &mut q0, col, &mut offset);
        }
    }
    let mut q1_bytes = [0u8; MAX_LANES];
    let mut q0_bytes = [0u8; MAX_LANES];
    for i in 0..Q_VECS {
        q1[i].store_slice(&mut q1_bytes[i * lanes..(i + 1) * lanes]);
        q0[i].store_slice(&mut q0_bytes[i * lanes..(i + 1) * lanes]);
    }
    sector[Q_START..Q_START + Q_LEN].copy_from_slice(&q1_bytes[..Q_LEN]);
    sector[Q_START + Q_LEN..].copy_from_slice(&q0_bytes[..Q_LEN]);
}


/// One Q step: every vector takes column `col`'s byte for its diagonals.
/// `offset` is 2c % 52 for column c, and moves on to the next column's.
#[inline(always)]
#[expect(clippy::inline_always, reason = "see `ecc_kernel`")]
#[expect(
    clippy::indexing_slicing,
    reason = "offset <= 50 and Q_VECS * lanes <= 64, so loads end by \
              byte 114 of the 116"
)]
fn q_step<S: Simd, const Q_VECS: usize>(
    simd: S,
    q1: &mut [S::u8s; Q_VECS],
    q0: &mut [S::u8s; Q_VECS],
    col: &[u8; Q_COL_LEN],
    offset: &mut usize,
) {
    let lanes = S::u8s::LEN;
    for i in 0..Q_VECS {
        let at = *offset + i * lanes;
        let data = S::u8s::from_slice(simd, &col[at..at + lanes]);
        let (x2, x3) = gf_mul_2_3::<S>(q1[i] ^ data);
        q1[i] = q0[i] ^ x3;
        q0[i] = x2;
    }
    *offset += 2;
    if *offset == Q_LEN {
        *offset = 0;
    }
}

/// Q columns built at a time: 8 * 116 = 928 bytes of stack.
const Q_TILE: usize = 8;

/// Fills `col` with word column `c` of the sector's 26 rows (P included,
/// so P must be stored first): row r's word at bytes 2r and 2r + 1, then
/// repeated so a diagonal starting at any row reads on without wrapping.
#[inline(always)]
#[expect(clippy::inline_always, reason = "see `ecc_kernel`")]
#[expect(
    clippy::indexing_slicing,
    reason = "c < 43 and r < 26, so the furthest read ends at \
              12 + 25 * 86 + 2 * 42 + 2 = 2248"
)]
fn fill_q_column(sector: &[u8; SECTOR_LEN], c: usize, col: &mut [u8; Q_COL_LEN]) {
    let (words, repeats) = col.split_at_mut(Q_LEN);
    for (r, word) in words.as_chunks_mut::<2>().0.iter_mut().enumerate() {
        let at = ROW_START + r * ROW_LEN + 2 * c;
        word.copy_from_slice(&sector[at..at + 2]);
    }
    // Two block copies: the words again, then as many as fit.
    let (again, partly) = repeats.split_at_mut(Q_LEN);
    again.copy_from_slice(words);
    partly.copy_from_slice(&words[..partly.len()]);
}

/// Which bytes a sector's EDC covers, by layout. Pregap and exception
/// types use these too, so the caller names the layout, not the type.
#[derive(Clone, Copy, Debug)]
pub(crate) enum EdcSpan {
    /// Bytes 0 to 2064: sync, header and user data.
    Mode1,
    /// Bytes 16 to 2072: subheader and user data.
    Mode2Form1,
    /// Bytes 16 to 2348: subheader and user data.
    Mode2Form2,
}

/// The EDC of a sector laid out as `span`: the CD-ROM CRC-32 of the bytes
/// it covers, little-endian.
pub(crate) fn calculate_edc(sector: &[u8; SECTOR_LEN], span: EdcSpan) -> [u8; 4] {
    let covered = match span {
        EdcSpan::Mode1 => &sector[..2064],
        EdcSpan::Mode2Form1 => &sector[16..2072],
        EdcSpan::Mode2Form2 => &sector[16..2348],
    };
    #[expect(
        clippy::cast_possible_truncation,
        reason = "crc-fast returns every CRC as a u64; a CRC-32 fits in u32"
    )]
    let edc = checksum(CrcAlgorithm::Crc32CdRomEdc, covered) as u32;
    edc.to_le_bytes()
}

/// The part of a sector P and Q cover as its `ROWS` rows of two-byte
/// words.
fn parity_rows(sector: &[u8; SECTOR_LEN]) -> &[[[u8; 2]; WORDS_PER_ROW]] {
    sector[ROW_START..Q_START].as_chunks::<2>().0.as_chunks::<WORDS_PER_ROW>().0
}

/// One step of a parity word's two-register shift: feeds `value` in, with
/// `s1` the register whose output is the first parity word and `s0` the
/// second.
#[inline]
fn lfsr_step(s1: &mut u8, s0: &mut u8, value: u8) {
    let (x2, x3) = gf_mul_scalar(*s1 ^ value);
    *s1 = *s0 ^ x3;
    *s0 = x2;
}

/// The P parity of a sector: for each of the 43 word columns, two parity
/// words over the column's first 24 rows. Low and high bytes take the same
/// math, so each row is handled as its 86 bytes, which lets the compiler
/// vectorize the loop.
fn gen_all_p_par_bitwise(sector: &[u8; SECTOR_LEN]) -> [u8; 2 * ROW_LEN] {
    let mut s1 = [0_u8; ROW_LEN];
    let mut s0 = [0_u8; ROW_LEN];

    for row in sector[ROW_START..P_START].as_chunks::<ROW_LEN>().0 {
        for ((&value, s1), s0) in row.iter().zip(&mut s1).zip(&mut s0) {
            lfsr_step(s1, s0, value);
        }
    }

    let mut p_parity = [0_u8; 2 * ROW_LEN];
    p_parity[..ROW_LEN].copy_from_slice(&s1);
    p_parity[ROW_LEN..].copy_from_slice(&s0);
    p_parity
}

/// The Q parity of a sector: for each of the 26 diagonals, two parity
/// words over its 43 words. Diagonal `d` takes word column `c` from row
/// `(d + c) % 26`, so it needs the P parity already in rows 24 and 25.
#[expect(
    clippy::indexing_slicing,
    reason = "row < ROWS and col < WORDS_PER_ROW index the ROWS x WORDS_PER_ROW \
              grid `parity_rows` returns"
)]
fn gen_all_q_par_bitwise(sector: &[u8; SECTOR_LEN]) -> [u8; 2 * Q_LEN] {
    let rows = parity_rows(sector);
    let mut q1_words = [[0_u8; 2]; ROWS];
    let mut q0_words = [[0_u8; 2]; ROWS];

    for (d, (q1_word, q0_word)) in q1_words.iter_mut().zip(&mut q0_words).enumerate() {
        //Locals, so the running parity stays in registers.
        let (mut s1, mut s0) = ([0_u8; 2], [0_u8; 2]);
        for col in 0..WORDS_PER_ROW {
            let word = rows[(d + col) % ROWS][col];
            for ((&value, s1), s0) in word.iter().zip(&mut s1).zip(&mut s0) {
                lfsr_step(s1, s0, value);
            }
        }
        (*q1_word, *q0_word) = (s1, s0);
    }

    let mut q_parity = [0_u8; 2 * Q_LEN];
    q_parity[..Q_LEN].copy_from_slice(q1_words.as_flattened());
    q_parity[Q_LEN..].copy_from_slice(q0_words.as_flattened());
    q_parity
}


/// Computes the P and Q parity of a sector in place, one byte at a time:
/// the fallback without SIMD, and the tests' reference. P is written first
/// because Q covers it.
pub(crate) fn calc_ecc_bitwise(sector: &mut [u8; SECTOR_LEN]) {
    let ecc_p = gen_all_p_par_bitwise(sector);
    sector[P_START..Q_START].copy_from_slice(&ecc_p);

    let ecc_q = gen_all_q_par_bitwise(sector);
    sector[Q_START..].copy_from_slice(&ecc_q);
}


#[inline]
fn gf_mul_scalar(feedback: u8) -> (u8, u8) {
    let mask = if (feedback & 0x80) != 0 { 0x1D } else { 0 };
    let x2 = (feedback << 1) ^ mask;
    (x2, x2 ^ feedback)
}

/// Multiplies each lane by 2 and by 3 in GF(2^8) (polynomial 0x11D), as
/// `gf_mul_scalar` does for one byte.
#[inline(always)]
#[expect(clippy::inline_always, reason = "see `ecc_kernel`")]
fn gf_mul_2_3<S: Simd>(feedback: S::u8s) -> (S::u8s, S::u8s) {
    // As i8, a byte with its top bit set is negative: one signed compare
    // finds the lanes whose doubling overflows and must be reduced.
    let overflows = feedback.bitcast::<S::i8s>().simd_lt(0);
    // A true lane is all ones, so AND keeps 0x1D there. Cheaper than
    // `select`, which SSE4.2 does with `blendv`.
    let reduce = overflows.to_vector().bitcast::<S::u8s>() & 0x1D;
    let times_2 = (feedback + feedback) ^ reduce;
    (times_2, times_2 ^ feedback)
}


#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;


    /// Sectors from a fixed-seed xorshift generator, plus solid fills. The
    /// 0x80 and 0xFF fills set the top bit of every byte, which is the case
    /// where the GF(2^8) multiply has to reduce by 0x1D.
    ///
    /// Miri gets one generated sector instead of 64. It checks memory
    /// accesses, which are the same for any sector, and with all 67 sectors
    /// the kernel tests took it about 6 minutes instead of 20 seconds.
    fn test_sectors() -> Vec<[u8; SECTOR_LEN]> {
        let generated = if cfg!(miri) { 1 } else { 64 };
        let mut sectors = vec![
            [0x00; SECTOR_LEN],
            [0x80; SECTOR_LEN],
            [0xFF; SECTOR_LEN],
        ];

        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        for _ in 0..generated {
            let mut sector = [0_u8; SECTOR_LEN];
            for byte in &mut sector {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                *byte = state.to_be_bytes()[0];
            }
            sectors.push(sector);
        }

        sectors
    }

    /// Every level this machine can run: the best one, each lower x86
    /// level it implies, and the fallback.
    fn levels() -> Vec<(&'static str, Level)> {
        let best = Level::new();
        let mut levels = vec![("best", best), ("fallback", Level::fallback())];
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        levels.extend(
            [
                best.as_sse2().map(|simd| ("sse2", simd.level())),
                best.as_sse4_2().map(|simd| ("sse4.2", simd.level())),
                best.as_avx2().map(|simd| ("avx2", simd.level())),
            ]
            .into_iter()
            .flatten(),
        );
        levels
    }

    #[test]
    fn ecc_kernel_matches_bitwise_at_every_level() {
        for (name, level) in levels() {
            for (i, sector) in test_sectors().iter().enumerate() {
                let mut expected = *sector;
                calc_ecc_bitwise(&mut expected);

                let mut actual = *sector;
                calc_ecc_at_level(level, &mut actual);

                assert!(
                    actual[2076..2248] == expected[2076..2248],
                    "{name}, sector {i}: P parity differs from calc_ecc_bitwise"
                );
                assert!(
                    actual[2248..] == expected[2248..],
                    "{name}, sector {i}: Q parity differs from calc_ecc_bitwise"
                );
            }
        }
    }

    /// The CD-ROM EDC computed one bit at a time: CRC-32 with the reflected
    /// polynomial 0xD8018001 (x^32 + x^31 + x^16 + x^15 + x^4 + x^3 + x + 1),
    /// initial value 0 and no final XOR (ECMA-130 section 14.3). Written
    /// independently of `crc-fast` so `calculate_edc` isn't checked against
    /// itself.
    fn edc_reference(data: &[u8]) -> [u8; 4] {
        let mut crc = 0_u32;
        for &byte in data {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = if crc & 1 == 1 {
                    (crc >> 1) ^ 0xD801_8001
                } else {
                    crc >> 1
                };
            }
        }
        crc.to_le_bytes()
    }

    /// Multiplication in GF(2^8) with the CD-ROM field polynomial
    /// x^8 + x^4 + x^3 + x^2 + 1 (0x11D), by shift and add.
    fn gf_mul_reference(mut a: u8, mut b: u8) -> u8 {
        let mut product = 0_u8;
        while b != 0 {
            if b & 1 == 1 {
                product ^= a;
            }
            let carry = a & 0x80 != 0;
            a <<= 1;
            if carry {
                a ^= 0x1D;
            }
            b >>= 1;
        }
        product
    }

    #[test]
    fn gf_mul_scalar_returns_times_2_and_times_3() {
        for feedback in 0..=u8::MAX {
            assert_eq!(
                gf_mul_scalar(feedback),
                (
                    gf_mul_reference(feedback, 2),
                    gf_mul_reference(feedback, 3)
                ),
                "feedback {feedback:#04x}"
            );
        }
    }

    proptest! {
        #[test]
        fn calculate_edc_matches_the_bitwise_crc(
            body in proptest::collection::vec(any::<u8>(), SECTOR_LEN),
        ) {
            for (span, range) in [
                (EdcSpan::Mode1, 0..2064),
                (EdcSpan::Mode2Form1, 16..2072),
                (EdcSpan::Mode2Form2, 16..2348),
            ] {
                prop_assert_eq!(
                    calculate_edc(body.as_array().unwrap(), span),
                    edc_reference(&body[range]),
                    "{:?}", span
                );
            }
        }
    }
}
