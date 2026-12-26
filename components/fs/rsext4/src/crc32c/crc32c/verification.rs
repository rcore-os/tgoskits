//! Verus specifications and proofs for the software CRC32C path.

use vstd::prelude::*;

#[cfg(verus_only)]
use super::CRC32C_TABLES;
#[cfg(verus_only)]
use crate::endian::verification::le_u64_at;

verus! {

/// Reflected CRC32C polynomial from RFC 3720 appendix B.4.
pub(crate) open spec fn poly() -> u32 {
    0x82F63B78
}

pub(crate) open spec fn bit_step(crc: u32) -> u32 {
    if (crc & 1) != 0 {
        (crc >> 1) ^ poly()
    } else {
        crc >> 1
    }
}

pub(crate) open spec fn bit_update8(crc: u32) -> u32 {
    bit_step(bit_step(bit_step(bit_step(bit_step(bit_step(bit_step(bit_step(crc))))))))
}

pub(crate) open spec fn l2(x: u32) -> u32 {
    bit_update8(bit_update8(x))
}

pub(crate) open spec fn l4(x: u32) -> u32 {
    l2(l2(x))
}

pub(crate) open spec fn l8(x: u32) -> u32 {
    l4(l4(x))
}

pub(crate) open spec fn apply_l(n: nat, x: u32) -> u32 {
    if n == 0 {
        x
    } else if n == 1 {
        bit_update8(x)
    } else if n == 2 {
        l2(x)
    } else if n == 3 {
        bit_update8(l2(x))
    } else if n == 4 {
        l4(x)
    } else if n == 5 {
        bit_update8(l4(x))
    } else if n == 6 {
        l2(l4(x))
    } else if n == 7 {
        bit_update8(l2(l4(x)))
    } else {
        l8(x)
    }
}

/// Entry `i` of slicing table `t`, which applies the 8-bit update `t + 1` times.
pub(crate) open spec fn table_value(t: nat, i: int) -> u32 {
    apply_l(t + 1, i as u32)
}

pub(crate) open spec fn spec_byte_update(seed: u32, byte: u8) -> u32 {
    bit_update8(seed ^ byte as u32)
}

/// Bitwise update for a single byte.
pub(crate) open spec fn spec_bitwise1(seed: u32, bytes: Seq<u8>) -> u32 {
    spec_byte_update(seed, bytes[0])
}

/// Bitwise update for an eight-byte word, from low byte to high byte.
pub(crate) open spec fn spec_bitwise8(seed: u32, bytes: Seq<u8>) -> u32 {
    spec_byte_update(
        spec_byte_update(
            spec_byte_update(
                spec_byte_update(
                    spec_byte_update(
                        spec_byte_update(
                            spec_byte_update(
                                spec_byte_update(seed, bytes[0]), bytes[1]
                            ), bytes[2]
                        ), bytes[3]
                    ), bytes[4]
                ), bytes[5]
            ), bytes[6]
        ), bytes[7]
    )
}

pub(crate) open spec fn spec_byte_step(seed: u32, byte: u8) -> u32 {
    CRC32C_TABLES[0][(((seed ^ byte as u32) as u8) as int)] ^ (seed >> 8)
}

pub(crate) open spec fn spec_slice_round(word: u64) -> u32 {
    CRC32C_TABLES[7][(((word >> 0) as u8) as int)]
        ^ CRC32C_TABLES[6][(((word >> 8) as u8) as int)]
        ^ CRC32C_TABLES[5][(((word >> 16) as u8) as int)]
        ^ CRC32C_TABLES[4][(((word >> 24) as u8) as int)]
        ^ CRC32C_TABLES[3][(((word >> 32) as u8) as int)]
        ^ CRC32C_TABLES[2][(((word >> 40) as u8) as int)]
        ^ CRC32C_TABLES[1][(((word >> 48) as u8) as int)]
        ^ CRC32C_TABLES[0][(((word >> 56) as u8) as int)]
}

/// At most one byte of the eight-byte word is nonzero; position `p` is the
/// excluded slot (which may itself be zero).
pub(crate) open spec fn single_byte_word(data: Seq<u8>, p: int) -> bool {
    data.len() == 8
        && 0 <= p && p < 8
        && forall|j: int| 0 <= j < 8 && j != p ==> data[j] == 0
}

/// Quantifier-free form of `single_byte_word` used in loop invariants.
pub(crate) open spec fn single_byte_word_any(data: Seq<u8>) -> bool {
    data.len() == 8 && (
        (data[1] == 0 && data[2] == 0 && data[3] == 0 && data[4] == 0
            && data[5] == 0 && data[6] == 0 && data[7] == 0)
        || (data[0] == 0 && data[2] == 0 && data[3] == 0 && data[4] == 0
            && data[5] == 0 && data[6] == 0 && data[7] == 0)
        || (data[0] == 0 && data[1] == 0 && data[3] == 0 && data[4] == 0
            && data[5] == 0 && data[6] == 0 && data[7] == 0)
        || (data[0] == 0 && data[1] == 0 && data[2] == 0 && data[4] == 0
            && data[5] == 0 && data[6] == 0 && data[7] == 0)
        || (data[0] == 0 && data[1] == 0 && data[2] == 0 && data[3] == 0
            && data[5] == 0 && data[6] == 0 && data[7] == 0)
        || (data[0] == 0 && data[1] == 0 && data[2] == 0 && data[3] == 0
            && data[4] == 0 && data[6] == 0 && data[7] == 0)
        || (data[0] == 0 && data[1] == 0 && data[2] == 0 && data[3] == 0
            && data[4] == 0 && data[5] == 0 && data[7] == 0)
        || (data[0] == 0 && data[1] == 0 && data[2] == 0 && data[3] == 0
            && data[4] == 0 && data[5] == 0 && data[6] == 0)
    )
}

pub open spec fn init_ensures(ret: u32) -> bool {
    ret == 0xFFFF_FFFF
}

pub open spec fn finalize_ensures(crc: u32, ret: u32) -> bool {
    ret == (crc ^ 0xFFFF_FFFF)
}

pub(crate) open spec fn tail_step_ensures(seed: u32, data: Seq<u8>, ret: u32) -> bool {
    if data.len() == 1 {
        ret == spec_bitwise1(seed, data)
    } else {
        true
    }
}

pub(crate) open spec fn tables_ensures(seed: u32, data: Seq<u8>, ret: u32) -> bool {
    if data.len() == 8 && seed == 0 && single_byte_word_any(data) {
        ret == spec_bitwise8(seed, data)
    } else {
        true
    }
}

    // --- Table generation correctness -------------------------------------

    proof fn table_0_chunk_0(i: int)
        requires 0 <= i < 16,
        ensures CRC32C_TABLES[0][i] == table_value(0, i),
    {
        if i == 0 {
            assert(CRC32C_TABLES[0][0] == table_value(0, 0)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 1 {
            assert(CRC32C_TABLES[0][1] == table_value(0, 1)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 2 {
            assert(CRC32C_TABLES[0][2] == table_value(0, 2)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 3 {
            assert(CRC32C_TABLES[0][3] == table_value(0, 3)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 4 {
            assert(CRC32C_TABLES[0][4] == table_value(0, 4)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 5 {
            assert(CRC32C_TABLES[0][5] == table_value(0, 5)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 6 {
            assert(CRC32C_TABLES[0][6] == table_value(0, 6)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 7 {
            assert(CRC32C_TABLES[0][7] == table_value(0, 7)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 8 {
            assert(CRC32C_TABLES[0][8] == table_value(0, 8)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 9 {
            assert(CRC32C_TABLES[0][9] == table_value(0, 9)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 10 {
            assert(CRC32C_TABLES[0][10] == table_value(0, 10)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 11 {
            assert(CRC32C_TABLES[0][11] == table_value(0, 11)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 12 {
            assert(CRC32C_TABLES[0][12] == table_value(0, 12)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 13 {
            assert(CRC32C_TABLES[0][13] == table_value(0, 13)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 14 {
            assert(CRC32C_TABLES[0][14] == table_value(0, 14)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else {
            assert(i == 15);
            assert(CRC32C_TABLES[0][15] == table_value(0, 15)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
    }
    proof fn table_0_chunk_1(i: int)
        requires 16 <= i < 32,
        ensures CRC32C_TABLES[0][i] == table_value(0, i),
    {
        if i == 16 {
            assert(CRC32C_TABLES[0][16] == table_value(0, 16)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 17 {
            assert(CRC32C_TABLES[0][17] == table_value(0, 17)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 18 {
            assert(CRC32C_TABLES[0][18] == table_value(0, 18)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 19 {
            assert(CRC32C_TABLES[0][19] == table_value(0, 19)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 20 {
            assert(CRC32C_TABLES[0][20] == table_value(0, 20)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 21 {
            assert(CRC32C_TABLES[0][21] == table_value(0, 21)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 22 {
            assert(CRC32C_TABLES[0][22] == table_value(0, 22)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 23 {
            assert(CRC32C_TABLES[0][23] == table_value(0, 23)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 24 {
            assert(CRC32C_TABLES[0][24] == table_value(0, 24)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 25 {
            assert(CRC32C_TABLES[0][25] == table_value(0, 25)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 26 {
            assert(CRC32C_TABLES[0][26] == table_value(0, 26)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 27 {
            assert(CRC32C_TABLES[0][27] == table_value(0, 27)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 28 {
            assert(CRC32C_TABLES[0][28] == table_value(0, 28)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 29 {
            assert(CRC32C_TABLES[0][29] == table_value(0, 29)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 30 {
            assert(CRC32C_TABLES[0][30] == table_value(0, 30)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else {
            assert(i == 31);
            assert(CRC32C_TABLES[0][31] == table_value(0, 31)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
    }
    proof fn table_0_chunk_2(i: int)
        requires 32 <= i < 48,
        ensures CRC32C_TABLES[0][i] == table_value(0, i),
    {
        if i == 32 {
            assert(CRC32C_TABLES[0][32] == table_value(0, 32)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 33 {
            assert(CRC32C_TABLES[0][33] == table_value(0, 33)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 34 {
            assert(CRC32C_TABLES[0][34] == table_value(0, 34)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 35 {
            assert(CRC32C_TABLES[0][35] == table_value(0, 35)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 36 {
            assert(CRC32C_TABLES[0][36] == table_value(0, 36)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 37 {
            assert(CRC32C_TABLES[0][37] == table_value(0, 37)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 38 {
            assert(CRC32C_TABLES[0][38] == table_value(0, 38)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 39 {
            assert(CRC32C_TABLES[0][39] == table_value(0, 39)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 40 {
            assert(CRC32C_TABLES[0][40] == table_value(0, 40)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 41 {
            assert(CRC32C_TABLES[0][41] == table_value(0, 41)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 42 {
            assert(CRC32C_TABLES[0][42] == table_value(0, 42)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 43 {
            assert(CRC32C_TABLES[0][43] == table_value(0, 43)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 44 {
            assert(CRC32C_TABLES[0][44] == table_value(0, 44)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 45 {
            assert(CRC32C_TABLES[0][45] == table_value(0, 45)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 46 {
            assert(CRC32C_TABLES[0][46] == table_value(0, 46)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else {
            assert(i == 47);
            assert(CRC32C_TABLES[0][47] == table_value(0, 47)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
    }
    proof fn table_0_chunk_3(i: int)
        requires 48 <= i < 64,
        ensures CRC32C_TABLES[0][i] == table_value(0, i),
    {
        if i == 48 {
            assert(CRC32C_TABLES[0][48] == table_value(0, 48)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 49 {
            assert(CRC32C_TABLES[0][49] == table_value(0, 49)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 50 {
            assert(CRC32C_TABLES[0][50] == table_value(0, 50)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 51 {
            assert(CRC32C_TABLES[0][51] == table_value(0, 51)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 52 {
            assert(CRC32C_TABLES[0][52] == table_value(0, 52)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 53 {
            assert(CRC32C_TABLES[0][53] == table_value(0, 53)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 54 {
            assert(CRC32C_TABLES[0][54] == table_value(0, 54)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 55 {
            assert(CRC32C_TABLES[0][55] == table_value(0, 55)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 56 {
            assert(CRC32C_TABLES[0][56] == table_value(0, 56)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 57 {
            assert(CRC32C_TABLES[0][57] == table_value(0, 57)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 58 {
            assert(CRC32C_TABLES[0][58] == table_value(0, 58)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 59 {
            assert(CRC32C_TABLES[0][59] == table_value(0, 59)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 60 {
            assert(CRC32C_TABLES[0][60] == table_value(0, 60)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 61 {
            assert(CRC32C_TABLES[0][61] == table_value(0, 61)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 62 {
            assert(CRC32C_TABLES[0][62] == table_value(0, 62)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else {
            assert(i == 63);
            assert(CRC32C_TABLES[0][63] == table_value(0, 63)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
    }
    proof fn table_0_chunk_4(i: int)
        requires 64 <= i < 80,
        ensures CRC32C_TABLES[0][i] == table_value(0, i),
    {
        if i == 64 {
            assert(CRC32C_TABLES[0][64] == table_value(0, 64)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 65 {
            assert(CRC32C_TABLES[0][65] == table_value(0, 65)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 66 {
            assert(CRC32C_TABLES[0][66] == table_value(0, 66)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 67 {
            assert(CRC32C_TABLES[0][67] == table_value(0, 67)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 68 {
            assert(CRC32C_TABLES[0][68] == table_value(0, 68)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 69 {
            assert(CRC32C_TABLES[0][69] == table_value(0, 69)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 70 {
            assert(CRC32C_TABLES[0][70] == table_value(0, 70)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 71 {
            assert(CRC32C_TABLES[0][71] == table_value(0, 71)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 72 {
            assert(CRC32C_TABLES[0][72] == table_value(0, 72)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 73 {
            assert(CRC32C_TABLES[0][73] == table_value(0, 73)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 74 {
            assert(CRC32C_TABLES[0][74] == table_value(0, 74)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 75 {
            assert(CRC32C_TABLES[0][75] == table_value(0, 75)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 76 {
            assert(CRC32C_TABLES[0][76] == table_value(0, 76)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 77 {
            assert(CRC32C_TABLES[0][77] == table_value(0, 77)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 78 {
            assert(CRC32C_TABLES[0][78] == table_value(0, 78)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else {
            assert(i == 79);
            assert(CRC32C_TABLES[0][79] == table_value(0, 79)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
    }
    proof fn table_0_chunk_5(i: int)
        requires 80 <= i < 96,
        ensures CRC32C_TABLES[0][i] == table_value(0, i),
    {
        if i == 80 {
            assert(CRC32C_TABLES[0][80] == table_value(0, 80)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 81 {
            assert(CRC32C_TABLES[0][81] == table_value(0, 81)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 82 {
            assert(CRC32C_TABLES[0][82] == table_value(0, 82)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 83 {
            assert(CRC32C_TABLES[0][83] == table_value(0, 83)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 84 {
            assert(CRC32C_TABLES[0][84] == table_value(0, 84)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 85 {
            assert(CRC32C_TABLES[0][85] == table_value(0, 85)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 86 {
            assert(CRC32C_TABLES[0][86] == table_value(0, 86)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 87 {
            assert(CRC32C_TABLES[0][87] == table_value(0, 87)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 88 {
            assert(CRC32C_TABLES[0][88] == table_value(0, 88)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 89 {
            assert(CRC32C_TABLES[0][89] == table_value(0, 89)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 90 {
            assert(CRC32C_TABLES[0][90] == table_value(0, 90)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 91 {
            assert(CRC32C_TABLES[0][91] == table_value(0, 91)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 92 {
            assert(CRC32C_TABLES[0][92] == table_value(0, 92)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 93 {
            assert(CRC32C_TABLES[0][93] == table_value(0, 93)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 94 {
            assert(CRC32C_TABLES[0][94] == table_value(0, 94)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else {
            assert(i == 95);
            assert(CRC32C_TABLES[0][95] == table_value(0, 95)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
    }
    proof fn table_0_chunk_6(i: int)
        requires 96 <= i < 112,
        ensures CRC32C_TABLES[0][i] == table_value(0, i),
    {
        if i == 96 {
            assert(CRC32C_TABLES[0][96] == table_value(0, 96)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 97 {
            assert(CRC32C_TABLES[0][97] == table_value(0, 97)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 98 {
            assert(CRC32C_TABLES[0][98] == table_value(0, 98)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 99 {
            assert(CRC32C_TABLES[0][99] == table_value(0, 99)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 100 {
            assert(CRC32C_TABLES[0][100] == table_value(0, 100)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 101 {
            assert(CRC32C_TABLES[0][101] == table_value(0, 101)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 102 {
            assert(CRC32C_TABLES[0][102] == table_value(0, 102)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 103 {
            assert(CRC32C_TABLES[0][103] == table_value(0, 103)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 104 {
            assert(CRC32C_TABLES[0][104] == table_value(0, 104)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 105 {
            assert(CRC32C_TABLES[0][105] == table_value(0, 105)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 106 {
            assert(CRC32C_TABLES[0][106] == table_value(0, 106)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 107 {
            assert(CRC32C_TABLES[0][107] == table_value(0, 107)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 108 {
            assert(CRC32C_TABLES[0][108] == table_value(0, 108)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 109 {
            assert(CRC32C_TABLES[0][109] == table_value(0, 109)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 110 {
            assert(CRC32C_TABLES[0][110] == table_value(0, 110)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else {
            assert(i == 111);
            assert(CRC32C_TABLES[0][111] == table_value(0, 111)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
    }
    proof fn table_0_chunk_7(i: int)
        requires 112 <= i < 128,
        ensures CRC32C_TABLES[0][i] == table_value(0, i),
    {
        if i == 112 {
            assert(CRC32C_TABLES[0][112] == table_value(0, 112)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 113 {
            assert(CRC32C_TABLES[0][113] == table_value(0, 113)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 114 {
            assert(CRC32C_TABLES[0][114] == table_value(0, 114)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 115 {
            assert(CRC32C_TABLES[0][115] == table_value(0, 115)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 116 {
            assert(CRC32C_TABLES[0][116] == table_value(0, 116)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 117 {
            assert(CRC32C_TABLES[0][117] == table_value(0, 117)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 118 {
            assert(CRC32C_TABLES[0][118] == table_value(0, 118)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 119 {
            assert(CRC32C_TABLES[0][119] == table_value(0, 119)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 120 {
            assert(CRC32C_TABLES[0][120] == table_value(0, 120)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 121 {
            assert(CRC32C_TABLES[0][121] == table_value(0, 121)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 122 {
            assert(CRC32C_TABLES[0][122] == table_value(0, 122)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 123 {
            assert(CRC32C_TABLES[0][123] == table_value(0, 123)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 124 {
            assert(CRC32C_TABLES[0][124] == table_value(0, 124)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 125 {
            assert(CRC32C_TABLES[0][125] == table_value(0, 125)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 126 {
            assert(CRC32C_TABLES[0][126] == table_value(0, 126)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else {
            assert(i == 127);
            assert(CRC32C_TABLES[0][127] == table_value(0, 127)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
    }
    proof fn table_0_chunk_8(i: int)
        requires 128 <= i < 144,
        ensures CRC32C_TABLES[0][i] == table_value(0, i),
    {
        if i == 128 {
            assert(CRC32C_TABLES[0][128] == table_value(0, 128)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 129 {
            assert(CRC32C_TABLES[0][129] == table_value(0, 129)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 130 {
            assert(CRC32C_TABLES[0][130] == table_value(0, 130)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 131 {
            assert(CRC32C_TABLES[0][131] == table_value(0, 131)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 132 {
            assert(CRC32C_TABLES[0][132] == table_value(0, 132)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 133 {
            assert(CRC32C_TABLES[0][133] == table_value(0, 133)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 134 {
            assert(CRC32C_TABLES[0][134] == table_value(0, 134)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 135 {
            assert(CRC32C_TABLES[0][135] == table_value(0, 135)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 136 {
            assert(CRC32C_TABLES[0][136] == table_value(0, 136)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 137 {
            assert(CRC32C_TABLES[0][137] == table_value(0, 137)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 138 {
            assert(CRC32C_TABLES[0][138] == table_value(0, 138)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 139 {
            assert(CRC32C_TABLES[0][139] == table_value(0, 139)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 140 {
            assert(CRC32C_TABLES[0][140] == table_value(0, 140)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 141 {
            assert(CRC32C_TABLES[0][141] == table_value(0, 141)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 142 {
            assert(CRC32C_TABLES[0][142] == table_value(0, 142)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else {
            assert(i == 143);
            assert(CRC32C_TABLES[0][143] == table_value(0, 143)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
    }
    proof fn table_0_chunk_9(i: int)
        requires 144 <= i < 160,
        ensures CRC32C_TABLES[0][i] == table_value(0, i),
    {
        if i == 144 {
            assert(CRC32C_TABLES[0][144] == table_value(0, 144)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 145 {
            assert(CRC32C_TABLES[0][145] == table_value(0, 145)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 146 {
            assert(CRC32C_TABLES[0][146] == table_value(0, 146)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 147 {
            assert(CRC32C_TABLES[0][147] == table_value(0, 147)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 148 {
            assert(CRC32C_TABLES[0][148] == table_value(0, 148)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 149 {
            assert(CRC32C_TABLES[0][149] == table_value(0, 149)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 150 {
            assert(CRC32C_TABLES[0][150] == table_value(0, 150)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 151 {
            assert(CRC32C_TABLES[0][151] == table_value(0, 151)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 152 {
            assert(CRC32C_TABLES[0][152] == table_value(0, 152)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 153 {
            assert(CRC32C_TABLES[0][153] == table_value(0, 153)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 154 {
            assert(CRC32C_TABLES[0][154] == table_value(0, 154)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 155 {
            assert(CRC32C_TABLES[0][155] == table_value(0, 155)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 156 {
            assert(CRC32C_TABLES[0][156] == table_value(0, 156)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 157 {
            assert(CRC32C_TABLES[0][157] == table_value(0, 157)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 158 {
            assert(CRC32C_TABLES[0][158] == table_value(0, 158)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else {
            assert(i == 159);
            assert(CRC32C_TABLES[0][159] == table_value(0, 159)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
    }
    proof fn table_0_chunk_10(i: int)
        requires 160 <= i < 176,
        ensures CRC32C_TABLES[0][i] == table_value(0, i),
    {
        if i == 160 {
            assert(CRC32C_TABLES[0][160] == table_value(0, 160)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 161 {
            assert(CRC32C_TABLES[0][161] == table_value(0, 161)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 162 {
            assert(CRC32C_TABLES[0][162] == table_value(0, 162)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 163 {
            assert(CRC32C_TABLES[0][163] == table_value(0, 163)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 164 {
            assert(CRC32C_TABLES[0][164] == table_value(0, 164)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 165 {
            assert(CRC32C_TABLES[0][165] == table_value(0, 165)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 166 {
            assert(CRC32C_TABLES[0][166] == table_value(0, 166)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 167 {
            assert(CRC32C_TABLES[0][167] == table_value(0, 167)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 168 {
            assert(CRC32C_TABLES[0][168] == table_value(0, 168)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 169 {
            assert(CRC32C_TABLES[0][169] == table_value(0, 169)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 170 {
            assert(CRC32C_TABLES[0][170] == table_value(0, 170)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 171 {
            assert(CRC32C_TABLES[0][171] == table_value(0, 171)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 172 {
            assert(CRC32C_TABLES[0][172] == table_value(0, 172)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 173 {
            assert(CRC32C_TABLES[0][173] == table_value(0, 173)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 174 {
            assert(CRC32C_TABLES[0][174] == table_value(0, 174)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else {
            assert(i == 175);
            assert(CRC32C_TABLES[0][175] == table_value(0, 175)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
    }
    proof fn table_0_chunk_11(i: int)
        requires 176 <= i < 192,
        ensures CRC32C_TABLES[0][i] == table_value(0, i),
    {
        if i == 176 {
            assert(CRC32C_TABLES[0][176] == table_value(0, 176)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 177 {
            assert(CRC32C_TABLES[0][177] == table_value(0, 177)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 178 {
            assert(CRC32C_TABLES[0][178] == table_value(0, 178)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 179 {
            assert(CRC32C_TABLES[0][179] == table_value(0, 179)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 180 {
            assert(CRC32C_TABLES[0][180] == table_value(0, 180)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 181 {
            assert(CRC32C_TABLES[0][181] == table_value(0, 181)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 182 {
            assert(CRC32C_TABLES[0][182] == table_value(0, 182)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 183 {
            assert(CRC32C_TABLES[0][183] == table_value(0, 183)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 184 {
            assert(CRC32C_TABLES[0][184] == table_value(0, 184)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 185 {
            assert(CRC32C_TABLES[0][185] == table_value(0, 185)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 186 {
            assert(CRC32C_TABLES[0][186] == table_value(0, 186)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 187 {
            assert(CRC32C_TABLES[0][187] == table_value(0, 187)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 188 {
            assert(CRC32C_TABLES[0][188] == table_value(0, 188)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 189 {
            assert(CRC32C_TABLES[0][189] == table_value(0, 189)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 190 {
            assert(CRC32C_TABLES[0][190] == table_value(0, 190)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else {
            assert(i == 191);
            assert(CRC32C_TABLES[0][191] == table_value(0, 191)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
    }
    proof fn table_0_chunk_12(i: int)
        requires 192 <= i < 208,
        ensures CRC32C_TABLES[0][i] == table_value(0, i),
    {
        if i == 192 {
            assert(CRC32C_TABLES[0][192] == table_value(0, 192)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 193 {
            assert(CRC32C_TABLES[0][193] == table_value(0, 193)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 194 {
            assert(CRC32C_TABLES[0][194] == table_value(0, 194)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 195 {
            assert(CRC32C_TABLES[0][195] == table_value(0, 195)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 196 {
            assert(CRC32C_TABLES[0][196] == table_value(0, 196)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 197 {
            assert(CRC32C_TABLES[0][197] == table_value(0, 197)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 198 {
            assert(CRC32C_TABLES[0][198] == table_value(0, 198)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 199 {
            assert(CRC32C_TABLES[0][199] == table_value(0, 199)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 200 {
            assert(CRC32C_TABLES[0][200] == table_value(0, 200)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 201 {
            assert(CRC32C_TABLES[0][201] == table_value(0, 201)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 202 {
            assert(CRC32C_TABLES[0][202] == table_value(0, 202)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 203 {
            assert(CRC32C_TABLES[0][203] == table_value(0, 203)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 204 {
            assert(CRC32C_TABLES[0][204] == table_value(0, 204)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 205 {
            assert(CRC32C_TABLES[0][205] == table_value(0, 205)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 206 {
            assert(CRC32C_TABLES[0][206] == table_value(0, 206)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else {
            assert(i == 207);
            assert(CRC32C_TABLES[0][207] == table_value(0, 207)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
    }
    proof fn table_0_chunk_13(i: int)
        requires 208 <= i < 224,
        ensures CRC32C_TABLES[0][i] == table_value(0, i),
    {
        if i == 208 {
            assert(CRC32C_TABLES[0][208] == table_value(0, 208)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 209 {
            assert(CRC32C_TABLES[0][209] == table_value(0, 209)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 210 {
            assert(CRC32C_TABLES[0][210] == table_value(0, 210)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 211 {
            assert(CRC32C_TABLES[0][211] == table_value(0, 211)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 212 {
            assert(CRC32C_TABLES[0][212] == table_value(0, 212)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 213 {
            assert(CRC32C_TABLES[0][213] == table_value(0, 213)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 214 {
            assert(CRC32C_TABLES[0][214] == table_value(0, 214)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 215 {
            assert(CRC32C_TABLES[0][215] == table_value(0, 215)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 216 {
            assert(CRC32C_TABLES[0][216] == table_value(0, 216)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 217 {
            assert(CRC32C_TABLES[0][217] == table_value(0, 217)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 218 {
            assert(CRC32C_TABLES[0][218] == table_value(0, 218)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 219 {
            assert(CRC32C_TABLES[0][219] == table_value(0, 219)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 220 {
            assert(CRC32C_TABLES[0][220] == table_value(0, 220)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 221 {
            assert(CRC32C_TABLES[0][221] == table_value(0, 221)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 222 {
            assert(CRC32C_TABLES[0][222] == table_value(0, 222)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else {
            assert(i == 223);
            assert(CRC32C_TABLES[0][223] == table_value(0, 223)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
    }
    proof fn table_0_chunk_14(i: int)
        requires 224 <= i < 240,
        ensures CRC32C_TABLES[0][i] == table_value(0, i),
    {
        if i == 224 {
            assert(CRC32C_TABLES[0][224] == table_value(0, 224)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 225 {
            assert(CRC32C_TABLES[0][225] == table_value(0, 225)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 226 {
            assert(CRC32C_TABLES[0][226] == table_value(0, 226)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 227 {
            assert(CRC32C_TABLES[0][227] == table_value(0, 227)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 228 {
            assert(CRC32C_TABLES[0][228] == table_value(0, 228)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 229 {
            assert(CRC32C_TABLES[0][229] == table_value(0, 229)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 230 {
            assert(CRC32C_TABLES[0][230] == table_value(0, 230)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 231 {
            assert(CRC32C_TABLES[0][231] == table_value(0, 231)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 232 {
            assert(CRC32C_TABLES[0][232] == table_value(0, 232)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 233 {
            assert(CRC32C_TABLES[0][233] == table_value(0, 233)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 234 {
            assert(CRC32C_TABLES[0][234] == table_value(0, 234)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 235 {
            assert(CRC32C_TABLES[0][235] == table_value(0, 235)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 236 {
            assert(CRC32C_TABLES[0][236] == table_value(0, 236)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 237 {
            assert(CRC32C_TABLES[0][237] == table_value(0, 237)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 238 {
            assert(CRC32C_TABLES[0][238] == table_value(0, 238)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else {
            assert(i == 239);
            assert(CRC32C_TABLES[0][239] == table_value(0, 239)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
    }
    proof fn table_0_chunk_15(i: int)
        requires 240 <= i < 256,
        ensures CRC32C_TABLES[0][i] == table_value(0, i),
    {
        if i == 240 {
            assert(CRC32C_TABLES[0][240] == table_value(0, 240)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 241 {
            assert(CRC32C_TABLES[0][241] == table_value(0, 241)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 242 {
            assert(CRC32C_TABLES[0][242] == table_value(0, 242)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 243 {
            assert(CRC32C_TABLES[0][243] == table_value(0, 243)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 244 {
            assert(CRC32C_TABLES[0][244] == table_value(0, 244)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 245 {
            assert(CRC32C_TABLES[0][245] == table_value(0, 245)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 246 {
            assert(CRC32C_TABLES[0][246] == table_value(0, 246)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 247 {
            assert(CRC32C_TABLES[0][247] == table_value(0, 247)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 248 {
            assert(CRC32C_TABLES[0][248] == table_value(0, 248)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 249 {
            assert(CRC32C_TABLES[0][249] == table_value(0, 249)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 250 {
            assert(CRC32C_TABLES[0][250] == table_value(0, 250)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 251 {
            assert(CRC32C_TABLES[0][251] == table_value(0, 251)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 252 {
            assert(CRC32C_TABLES[0][252] == table_value(0, 252)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 253 {
            assert(CRC32C_TABLES[0][253] == table_value(0, 253)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else if i == 254 {
            assert(CRC32C_TABLES[0][254] == table_value(0, 254)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
        else {
            assert(i == 255);
            assert(CRC32C_TABLES[0][255] == table_value(0, 255)) by (compute_only);
            assert(CRC32C_TABLES[0][i] == table_value(0, i));
        }
    }

    proof fn table_1_chunk_0(i: int)
        requires 0 <= i < 16,
        ensures CRC32C_TABLES[1][i] == table_value(1, i),
    {
        if i == 0 {
            assert(CRC32C_TABLES[1][0] == table_value(1, 0)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 1 {
            assert(CRC32C_TABLES[1][1] == table_value(1, 1)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 2 {
            assert(CRC32C_TABLES[1][2] == table_value(1, 2)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 3 {
            assert(CRC32C_TABLES[1][3] == table_value(1, 3)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 4 {
            assert(CRC32C_TABLES[1][4] == table_value(1, 4)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 5 {
            assert(CRC32C_TABLES[1][5] == table_value(1, 5)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 6 {
            assert(CRC32C_TABLES[1][6] == table_value(1, 6)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 7 {
            assert(CRC32C_TABLES[1][7] == table_value(1, 7)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 8 {
            assert(CRC32C_TABLES[1][8] == table_value(1, 8)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 9 {
            assert(CRC32C_TABLES[1][9] == table_value(1, 9)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 10 {
            assert(CRC32C_TABLES[1][10] == table_value(1, 10)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 11 {
            assert(CRC32C_TABLES[1][11] == table_value(1, 11)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 12 {
            assert(CRC32C_TABLES[1][12] == table_value(1, 12)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 13 {
            assert(CRC32C_TABLES[1][13] == table_value(1, 13)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 14 {
            assert(CRC32C_TABLES[1][14] == table_value(1, 14)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else {
            assert(i == 15);
            assert(CRC32C_TABLES[1][15] == table_value(1, 15)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
    }
    proof fn table_1_chunk_1(i: int)
        requires 16 <= i < 32,
        ensures CRC32C_TABLES[1][i] == table_value(1, i),
    {
        if i == 16 {
            assert(CRC32C_TABLES[1][16] == table_value(1, 16)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 17 {
            assert(CRC32C_TABLES[1][17] == table_value(1, 17)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 18 {
            assert(CRC32C_TABLES[1][18] == table_value(1, 18)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 19 {
            assert(CRC32C_TABLES[1][19] == table_value(1, 19)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 20 {
            assert(CRC32C_TABLES[1][20] == table_value(1, 20)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 21 {
            assert(CRC32C_TABLES[1][21] == table_value(1, 21)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 22 {
            assert(CRC32C_TABLES[1][22] == table_value(1, 22)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 23 {
            assert(CRC32C_TABLES[1][23] == table_value(1, 23)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 24 {
            assert(CRC32C_TABLES[1][24] == table_value(1, 24)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 25 {
            assert(CRC32C_TABLES[1][25] == table_value(1, 25)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 26 {
            assert(CRC32C_TABLES[1][26] == table_value(1, 26)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 27 {
            assert(CRC32C_TABLES[1][27] == table_value(1, 27)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 28 {
            assert(CRC32C_TABLES[1][28] == table_value(1, 28)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 29 {
            assert(CRC32C_TABLES[1][29] == table_value(1, 29)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 30 {
            assert(CRC32C_TABLES[1][30] == table_value(1, 30)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else {
            assert(i == 31);
            assert(CRC32C_TABLES[1][31] == table_value(1, 31)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
    }
    proof fn table_1_chunk_2(i: int)
        requires 32 <= i < 48,
        ensures CRC32C_TABLES[1][i] == table_value(1, i),
    {
        if i == 32 {
            assert(CRC32C_TABLES[1][32] == table_value(1, 32)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 33 {
            assert(CRC32C_TABLES[1][33] == table_value(1, 33)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 34 {
            assert(CRC32C_TABLES[1][34] == table_value(1, 34)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 35 {
            assert(CRC32C_TABLES[1][35] == table_value(1, 35)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 36 {
            assert(CRC32C_TABLES[1][36] == table_value(1, 36)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 37 {
            assert(CRC32C_TABLES[1][37] == table_value(1, 37)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 38 {
            assert(CRC32C_TABLES[1][38] == table_value(1, 38)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 39 {
            assert(CRC32C_TABLES[1][39] == table_value(1, 39)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 40 {
            assert(CRC32C_TABLES[1][40] == table_value(1, 40)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 41 {
            assert(CRC32C_TABLES[1][41] == table_value(1, 41)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 42 {
            assert(CRC32C_TABLES[1][42] == table_value(1, 42)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 43 {
            assert(CRC32C_TABLES[1][43] == table_value(1, 43)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 44 {
            assert(CRC32C_TABLES[1][44] == table_value(1, 44)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 45 {
            assert(CRC32C_TABLES[1][45] == table_value(1, 45)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 46 {
            assert(CRC32C_TABLES[1][46] == table_value(1, 46)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else {
            assert(i == 47);
            assert(CRC32C_TABLES[1][47] == table_value(1, 47)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
    }
    proof fn table_1_chunk_3(i: int)
        requires 48 <= i < 64,
        ensures CRC32C_TABLES[1][i] == table_value(1, i),
    {
        if i == 48 {
            assert(CRC32C_TABLES[1][48] == table_value(1, 48)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 49 {
            assert(CRC32C_TABLES[1][49] == table_value(1, 49)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 50 {
            assert(CRC32C_TABLES[1][50] == table_value(1, 50)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 51 {
            assert(CRC32C_TABLES[1][51] == table_value(1, 51)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 52 {
            assert(CRC32C_TABLES[1][52] == table_value(1, 52)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 53 {
            assert(CRC32C_TABLES[1][53] == table_value(1, 53)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 54 {
            assert(CRC32C_TABLES[1][54] == table_value(1, 54)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 55 {
            assert(CRC32C_TABLES[1][55] == table_value(1, 55)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 56 {
            assert(CRC32C_TABLES[1][56] == table_value(1, 56)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 57 {
            assert(CRC32C_TABLES[1][57] == table_value(1, 57)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 58 {
            assert(CRC32C_TABLES[1][58] == table_value(1, 58)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 59 {
            assert(CRC32C_TABLES[1][59] == table_value(1, 59)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 60 {
            assert(CRC32C_TABLES[1][60] == table_value(1, 60)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 61 {
            assert(CRC32C_TABLES[1][61] == table_value(1, 61)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 62 {
            assert(CRC32C_TABLES[1][62] == table_value(1, 62)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else {
            assert(i == 63);
            assert(CRC32C_TABLES[1][63] == table_value(1, 63)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
    }
    proof fn table_1_chunk_4(i: int)
        requires 64 <= i < 80,
        ensures CRC32C_TABLES[1][i] == table_value(1, i),
    {
        if i == 64 {
            assert(CRC32C_TABLES[1][64] == table_value(1, 64)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 65 {
            assert(CRC32C_TABLES[1][65] == table_value(1, 65)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 66 {
            assert(CRC32C_TABLES[1][66] == table_value(1, 66)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 67 {
            assert(CRC32C_TABLES[1][67] == table_value(1, 67)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 68 {
            assert(CRC32C_TABLES[1][68] == table_value(1, 68)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 69 {
            assert(CRC32C_TABLES[1][69] == table_value(1, 69)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 70 {
            assert(CRC32C_TABLES[1][70] == table_value(1, 70)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 71 {
            assert(CRC32C_TABLES[1][71] == table_value(1, 71)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 72 {
            assert(CRC32C_TABLES[1][72] == table_value(1, 72)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 73 {
            assert(CRC32C_TABLES[1][73] == table_value(1, 73)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 74 {
            assert(CRC32C_TABLES[1][74] == table_value(1, 74)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 75 {
            assert(CRC32C_TABLES[1][75] == table_value(1, 75)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 76 {
            assert(CRC32C_TABLES[1][76] == table_value(1, 76)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 77 {
            assert(CRC32C_TABLES[1][77] == table_value(1, 77)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 78 {
            assert(CRC32C_TABLES[1][78] == table_value(1, 78)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else {
            assert(i == 79);
            assert(CRC32C_TABLES[1][79] == table_value(1, 79)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
    }
    proof fn table_1_chunk_5(i: int)
        requires 80 <= i < 96,
        ensures CRC32C_TABLES[1][i] == table_value(1, i),
    {
        if i == 80 {
            assert(CRC32C_TABLES[1][80] == table_value(1, 80)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 81 {
            assert(CRC32C_TABLES[1][81] == table_value(1, 81)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 82 {
            assert(CRC32C_TABLES[1][82] == table_value(1, 82)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 83 {
            assert(CRC32C_TABLES[1][83] == table_value(1, 83)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 84 {
            assert(CRC32C_TABLES[1][84] == table_value(1, 84)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 85 {
            assert(CRC32C_TABLES[1][85] == table_value(1, 85)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 86 {
            assert(CRC32C_TABLES[1][86] == table_value(1, 86)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 87 {
            assert(CRC32C_TABLES[1][87] == table_value(1, 87)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 88 {
            assert(CRC32C_TABLES[1][88] == table_value(1, 88)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 89 {
            assert(CRC32C_TABLES[1][89] == table_value(1, 89)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 90 {
            assert(CRC32C_TABLES[1][90] == table_value(1, 90)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 91 {
            assert(CRC32C_TABLES[1][91] == table_value(1, 91)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 92 {
            assert(CRC32C_TABLES[1][92] == table_value(1, 92)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 93 {
            assert(CRC32C_TABLES[1][93] == table_value(1, 93)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 94 {
            assert(CRC32C_TABLES[1][94] == table_value(1, 94)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else {
            assert(i == 95);
            assert(CRC32C_TABLES[1][95] == table_value(1, 95)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
    }
    proof fn table_1_chunk_6(i: int)
        requires 96 <= i < 112,
        ensures CRC32C_TABLES[1][i] == table_value(1, i),
    {
        if i == 96 {
            assert(CRC32C_TABLES[1][96] == table_value(1, 96)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 97 {
            assert(CRC32C_TABLES[1][97] == table_value(1, 97)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 98 {
            assert(CRC32C_TABLES[1][98] == table_value(1, 98)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 99 {
            assert(CRC32C_TABLES[1][99] == table_value(1, 99)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 100 {
            assert(CRC32C_TABLES[1][100] == table_value(1, 100)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 101 {
            assert(CRC32C_TABLES[1][101] == table_value(1, 101)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 102 {
            assert(CRC32C_TABLES[1][102] == table_value(1, 102)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 103 {
            assert(CRC32C_TABLES[1][103] == table_value(1, 103)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 104 {
            assert(CRC32C_TABLES[1][104] == table_value(1, 104)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 105 {
            assert(CRC32C_TABLES[1][105] == table_value(1, 105)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 106 {
            assert(CRC32C_TABLES[1][106] == table_value(1, 106)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 107 {
            assert(CRC32C_TABLES[1][107] == table_value(1, 107)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 108 {
            assert(CRC32C_TABLES[1][108] == table_value(1, 108)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 109 {
            assert(CRC32C_TABLES[1][109] == table_value(1, 109)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 110 {
            assert(CRC32C_TABLES[1][110] == table_value(1, 110)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else {
            assert(i == 111);
            assert(CRC32C_TABLES[1][111] == table_value(1, 111)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
    }
    proof fn table_1_chunk_7(i: int)
        requires 112 <= i < 128,
        ensures CRC32C_TABLES[1][i] == table_value(1, i),
    {
        if i == 112 {
            assert(CRC32C_TABLES[1][112] == table_value(1, 112)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 113 {
            assert(CRC32C_TABLES[1][113] == table_value(1, 113)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 114 {
            assert(CRC32C_TABLES[1][114] == table_value(1, 114)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 115 {
            assert(CRC32C_TABLES[1][115] == table_value(1, 115)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 116 {
            assert(CRC32C_TABLES[1][116] == table_value(1, 116)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 117 {
            assert(CRC32C_TABLES[1][117] == table_value(1, 117)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 118 {
            assert(CRC32C_TABLES[1][118] == table_value(1, 118)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 119 {
            assert(CRC32C_TABLES[1][119] == table_value(1, 119)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 120 {
            assert(CRC32C_TABLES[1][120] == table_value(1, 120)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 121 {
            assert(CRC32C_TABLES[1][121] == table_value(1, 121)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 122 {
            assert(CRC32C_TABLES[1][122] == table_value(1, 122)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 123 {
            assert(CRC32C_TABLES[1][123] == table_value(1, 123)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 124 {
            assert(CRC32C_TABLES[1][124] == table_value(1, 124)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 125 {
            assert(CRC32C_TABLES[1][125] == table_value(1, 125)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 126 {
            assert(CRC32C_TABLES[1][126] == table_value(1, 126)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else {
            assert(i == 127);
            assert(CRC32C_TABLES[1][127] == table_value(1, 127)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
    }
    proof fn table_1_chunk_8(i: int)
        requires 128 <= i < 144,
        ensures CRC32C_TABLES[1][i] == table_value(1, i),
    {
        if i == 128 {
            assert(CRC32C_TABLES[1][128] == table_value(1, 128)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 129 {
            assert(CRC32C_TABLES[1][129] == table_value(1, 129)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 130 {
            assert(CRC32C_TABLES[1][130] == table_value(1, 130)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 131 {
            assert(CRC32C_TABLES[1][131] == table_value(1, 131)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 132 {
            assert(CRC32C_TABLES[1][132] == table_value(1, 132)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 133 {
            assert(CRC32C_TABLES[1][133] == table_value(1, 133)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 134 {
            assert(CRC32C_TABLES[1][134] == table_value(1, 134)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 135 {
            assert(CRC32C_TABLES[1][135] == table_value(1, 135)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 136 {
            assert(CRC32C_TABLES[1][136] == table_value(1, 136)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 137 {
            assert(CRC32C_TABLES[1][137] == table_value(1, 137)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 138 {
            assert(CRC32C_TABLES[1][138] == table_value(1, 138)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 139 {
            assert(CRC32C_TABLES[1][139] == table_value(1, 139)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 140 {
            assert(CRC32C_TABLES[1][140] == table_value(1, 140)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 141 {
            assert(CRC32C_TABLES[1][141] == table_value(1, 141)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 142 {
            assert(CRC32C_TABLES[1][142] == table_value(1, 142)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else {
            assert(i == 143);
            assert(CRC32C_TABLES[1][143] == table_value(1, 143)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
    }
    proof fn table_1_chunk_9(i: int)
        requires 144 <= i < 160,
        ensures CRC32C_TABLES[1][i] == table_value(1, i),
    {
        if i == 144 {
            assert(CRC32C_TABLES[1][144] == table_value(1, 144)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 145 {
            assert(CRC32C_TABLES[1][145] == table_value(1, 145)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 146 {
            assert(CRC32C_TABLES[1][146] == table_value(1, 146)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 147 {
            assert(CRC32C_TABLES[1][147] == table_value(1, 147)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 148 {
            assert(CRC32C_TABLES[1][148] == table_value(1, 148)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 149 {
            assert(CRC32C_TABLES[1][149] == table_value(1, 149)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 150 {
            assert(CRC32C_TABLES[1][150] == table_value(1, 150)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 151 {
            assert(CRC32C_TABLES[1][151] == table_value(1, 151)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 152 {
            assert(CRC32C_TABLES[1][152] == table_value(1, 152)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 153 {
            assert(CRC32C_TABLES[1][153] == table_value(1, 153)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 154 {
            assert(CRC32C_TABLES[1][154] == table_value(1, 154)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 155 {
            assert(CRC32C_TABLES[1][155] == table_value(1, 155)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 156 {
            assert(CRC32C_TABLES[1][156] == table_value(1, 156)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 157 {
            assert(CRC32C_TABLES[1][157] == table_value(1, 157)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 158 {
            assert(CRC32C_TABLES[1][158] == table_value(1, 158)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else {
            assert(i == 159);
            assert(CRC32C_TABLES[1][159] == table_value(1, 159)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
    }
    proof fn table_1_chunk_10(i: int)
        requires 160 <= i < 176,
        ensures CRC32C_TABLES[1][i] == table_value(1, i),
    {
        if i == 160 {
            assert(CRC32C_TABLES[1][160] == table_value(1, 160)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 161 {
            assert(CRC32C_TABLES[1][161] == table_value(1, 161)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 162 {
            assert(CRC32C_TABLES[1][162] == table_value(1, 162)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 163 {
            assert(CRC32C_TABLES[1][163] == table_value(1, 163)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 164 {
            assert(CRC32C_TABLES[1][164] == table_value(1, 164)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 165 {
            assert(CRC32C_TABLES[1][165] == table_value(1, 165)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 166 {
            assert(CRC32C_TABLES[1][166] == table_value(1, 166)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 167 {
            assert(CRC32C_TABLES[1][167] == table_value(1, 167)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 168 {
            assert(CRC32C_TABLES[1][168] == table_value(1, 168)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 169 {
            assert(CRC32C_TABLES[1][169] == table_value(1, 169)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 170 {
            assert(CRC32C_TABLES[1][170] == table_value(1, 170)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 171 {
            assert(CRC32C_TABLES[1][171] == table_value(1, 171)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 172 {
            assert(CRC32C_TABLES[1][172] == table_value(1, 172)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 173 {
            assert(CRC32C_TABLES[1][173] == table_value(1, 173)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 174 {
            assert(CRC32C_TABLES[1][174] == table_value(1, 174)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else {
            assert(i == 175);
            assert(CRC32C_TABLES[1][175] == table_value(1, 175)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
    }
    proof fn table_1_chunk_11(i: int)
        requires 176 <= i < 192,
        ensures CRC32C_TABLES[1][i] == table_value(1, i),
    {
        if i == 176 {
            assert(CRC32C_TABLES[1][176] == table_value(1, 176)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 177 {
            assert(CRC32C_TABLES[1][177] == table_value(1, 177)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 178 {
            assert(CRC32C_TABLES[1][178] == table_value(1, 178)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 179 {
            assert(CRC32C_TABLES[1][179] == table_value(1, 179)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 180 {
            assert(CRC32C_TABLES[1][180] == table_value(1, 180)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 181 {
            assert(CRC32C_TABLES[1][181] == table_value(1, 181)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 182 {
            assert(CRC32C_TABLES[1][182] == table_value(1, 182)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 183 {
            assert(CRC32C_TABLES[1][183] == table_value(1, 183)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 184 {
            assert(CRC32C_TABLES[1][184] == table_value(1, 184)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 185 {
            assert(CRC32C_TABLES[1][185] == table_value(1, 185)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 186 {
            assert(CRC32C_TABLES[1][186] == table_value(1, 186)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 187 {
            assert(CRC32C_TABLES[1][187] == table_value(1, 187)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 188 {
            assert(CRC32C_TABLES[1][188] == table_value(1, 188)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 189 {
            assert(CRC32C_TABLES[1][189] == table_value(1, 189)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 190 {
            assert(CRC32C_TABLES[1][190] == table_value(1, 190)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else {
            assert(i == 191);
            assert(CRC32C_TABLES[1][191] == table_value(1, 191)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
    }
    proof fn table_1_chunk_12(i: int)
        requires 192 <= i < 208,
        ensures CRC32C_TABLES[1][i] == table_value(1, i),
    {
        if i == 192 {
            assert(CRC32C_TABLES[1][192] == table_value(1, 192)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 193 {
            assert(CRC32C_TABLES[1][193] == table_value(1, 193)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 194 {
            assert(CRC32C_TABLES[1][194] == table_value(1, 194)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 195 {
            assert(CRC32C_TABLES[1][195] == table_value(1, 195)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 196 {
            assert(CRC32C_TABLES[1][196] == table_value(1, 196)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 197 {
            assert(CRC32C_TABLES[1][197] == table_value(1, 197)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 198 {
            assert(CRC32C_TABLES[1][198] == table_value(1, 198)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 199 {
            assert(CRC32C_TABLES[1][199] == table_value(1, 199)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 200 {
            assert(CRC32C_TABLES[1][200] == table_value(1, 200)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 201 {
            assert(CRC32C_TABLES[1][201] == table_value(1, 201)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 202 {
            assert(CRC32C_TABLES[1][202] == table_value(1, 202)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 203 {
            assert(CRC32C_TABLES[1][203] == table_value(1, 203)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 204 {
            assert(CRC32C_TABLES[1][204] == table_value(1, 204)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 205 {
            assert(CRC32C_TABLES[1][205] == table_value(1, 205)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 206 {
            assert(CRC32C_TABLES[1][206] == table_value(1, 206)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else {
            assert(i == 207);
            assert(CRC32C_TABLES[1][207] == table_value(1, 207)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
    }
    proof fn table_1_chunk_13(i: int)
        requires 208 <= i < 224,
        ensures CRC32C_TABLES[1][i] == table_value(1, i),
    {
        if i == 208 {
            assert(CRC32C_TABLES[1][208] == table_value(1, 208)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 209 {
            assert(CRC32C_TABLES[1][209] == table_value(1, 209)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 210 {
            assert(CRC32C_TABLES[1][210] == table_value(1, 210)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 211 {
            assert(CRC32C_TABLES[1][211] == table_value(1, 211)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 212 {
            assert(CRC32C_TABLES[1][212] == table_value(1, 212)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 213 {
            assert(CRC32C_TABLES[1][213] == table_value(1, 213)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 214 {
            assert(CRC32C_TABLES[1][214] == table_value(1, 214)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 215 {
            assert(CRC32C_TABLES[1][215] == table_value(1, 215)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 216 {
            assert(CRC32C_TABLES[1][216] == table_value(1, 216)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 217 {
            assert(CRC32C_TABLES[1][217] == table_value(1, 217)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 218 {
            assert(CRC32C_TABLES[1][218] == table_value(1, 218)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 219 {
            assert(CRC32C_TABLES[1][219] == table_value(1, 219)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 220 {
            assert(CRC32C_TABLES[1][220] == table_value(1, 220)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 221 {
            assert(CRC32C_TABLES[1][221] == table_value(1, 221)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 222 {
            assert(CRC32C_TABLES[1][222] == table_value(1, 222)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else {
            assert(i == 223);
            assert(CRC32C_TABLES[1][223] == table_value(1, 223)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
    }
    proof fn table_1_chunk_14(i: int)
        requires 224 <= i < 240,
        ensures CRC32C_TABLES[1][i] == table_value(1, i),
    {
        if i == 224 {
            assert(CRC32C_TABLES[1][224] == table_value(1, 224)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 225 {
            assert(CRC32C_TABLES[1][225] == table_value(1, 225)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 226 {
            assert(CRC32C_TABLES[1][226] == table_value(1, 226)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 227 {
            assert(CRC32C_TABLES[1][227] == table_value(1, 227)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 228 {
            assert(CRC32C_TABLES[1][228] == table_value(1, 228)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 229 {
            assert(CRC32C_TABLES[1][229] == table_value(1, 229)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 230 {
            assert(CRC32C_TABLES[1][230] == table_value(1, 230)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 231 {
            assert(CRC32C_TABLES[1][231] == table_value(1, 231)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 232 {
            assert(CRC32C_TABLES[1][232] == table_value(1, 232)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 233 {
            assert(CRC32C_TABLES[1][233] == table_value(1, 233)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 234 {
            assert(CRC32C_TABLES[1][234] == table_value(1, 234)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 235 {
            assert(CRC32C_TABLES[1][235] == table_value(1, 235)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 236 {
            assert(CRC32C_TABLES[1][236] == table_value(1, 236)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 237 {
            assert(CRC32C_TABLES[1][237] == table_value(1, 237)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 238 {
            assert(CRC32C_TABLES[1][238] == table_value(1, 238)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else {
            assert(i == 239);
            assert(CRC32C_TABLES[1][239] == table_value(1, 239)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
    }
    proof fn table_1_chunk_15(i: int)
        requires 240 <= i < 256,
        ensures CRC32C_TABLES[1][i] == table_value(1, i),
    {
        if i == 240 {
            assert(CRC32C_TABLES[1][240] == table_value(1, 240)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 241 {
            assert(CRC32C_TABLES[1][241] == table_value(1, 241)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 242 {
            assert(CRC32C_TABLES[1][242] == table_value(1, 242)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 243 {
            assert(CRC32C_TABLES[1][243] == table_value(1, 243)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 244 {
            assert(CRC32C_TABLES[1][244] == table_value(1, 244)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 245 {
            assert(CRC32C_TABLES[1][245] == table_value(1, 245)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 246 {
            assert(CRC32C_TABLES[1][246] == table_value(1, 246)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 247 {
            assert(CRC32C_TABLES[1][247] == table_value(1, 247)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 248 {
            assert(CRC32C_TABLES[1][248] == table_value(1, 248)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 249 {
            assert(CRC32C_TABLES[1][249] == table_value(1, 249)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 250 {
            assert(CRC32C_TABLES[1][250] == table_value(1, 250)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 251 {
            assert(CRC32C_TABLES[1][251] == table_value(1, 251)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 252 {
            assert(CRC32C_TABLES[1][252] == table_value(1, 252)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 253 {
            assert(CRC32C_TABLES[1][253] == table_value(1, 253)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else if i == 254 {
            assert(CRC32C_TABLES[1][254] == table_value(1, 254)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
        else {
            assert(i == 255);
            assert(CRC32C_TABLES[1][255] == table_value(1, 255)) by (compute_only);
            assert(CRC32C_TABLES[1][i] == table_value(1, i));
        }
    }

    proof fn table_2_chunk_0(i: int)
        requires 0 <= i < 16,
        ensures CRC32C_TABLES[2][i] == table_value(2, i),
    {
        if i == 0 {
            assert(CRC32C_TABLES[2][0] == table_value(2, 0)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 1 {
            assert(CRC32C_TABLES[2][1] == table_value(2, 1)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 2 {
            assert(CRC32C_TABLES[2][2] == table_value(2, 2)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 3 {
            assert(CRC32C_TABLES[2][3] == table_value(2, 3)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 4 {
            assert(CRC32C_TABLES[2][4] == table_value(2, 4)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 5 {
            assert(CRC32C_TABLES[2][5] == table_value(2, 5)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 6 {
            assert(CRC32C_TABLES[2][6] == table_value(2, 6)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 7 {
            assert(CRC32C_TABLES[2][7] == table_value(2, 7)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 8 {
            assert(CRC32C_TABLES[2][8] == table_value(2, 8)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 9 {
            assert(CRC32C_TABLES[2][9] == table_value(2, 9)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 10 {
            assert(CRC32C_TABLES[2][10] == table_value(2, 10)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 11 {
            assert(CRC32C_TABLES[2][11] == table_value(2, 11)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 12 {
            assert(CRC32C_TABLES[2][12] == table_value(2, 12)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 13 {
            assert(CRC32C_TABLES[2][13] == table_value(2, 13)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 14 {
            assert(CRC32C_TABLES[2][14] == table_value(2, 14)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else {
            assert(i == 15);
            assert(CRC32C_TABLES[2][15] == table_value(2, 15)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
    }
    proof fn table_2_chunk_1(i: int)
        requires 16 <= i < 32,
        ensures CRC32C_TABLES[2][i] == table_value(2, i),
    {
        if i == 16 {
            assert(CRC32C_TABLES[2][16] == table_value(2, 16)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 17 {
            assert(CRC32C_TABLES[2][17] == table_value(2, 17)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 18 {
            assert(CRC32C_TABLES[2][18] == table_value(2, 18)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 19 {
            assert(CRC32C_TABLES[2][19] == table_value(2, 19)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 20 {
            assert(CRC32C_TABLES[2][20] == table_value(2, 20)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 21 {
            assert(CRC32C_TABLES[2][21] == table_value(2, 21)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 22 {
            assert(CRC32C_TABLES[2][22] == table_value(2, 22)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 23 {
            assert(CRC32C_TABLES[2][23] == table_value(2, 23)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 24 {
            assert(CRC32C_TABLES[2][24] == table_value(2, 24)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 25 {
            assert(CRC32C_TABLES[2][25] == table_value(2, 25)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 26 {
            assert(CRC32C_TABLES[2][26] == table_value(2, 26)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 27 {
            assert(CRC32C_TABLES[2][27] == table_value(2, 27)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 28 {
            assert(CRC32C_TABLES[2][28] == table_value(2, 28)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 29 {
            assert(CRC32C_TABLES[2][29] == table_value(2, 29)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 30 {
            assert(CRC32C_TABLES[2][30] == table_value(2, 30)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else {
            assert(i == 31);
            assert(CRC32C_TABLES[2][31] == table_value(2, 31)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
    }
    proof fn table_2_chunk_2(i: int)
        requires 32 <= i < 48,
        ensures CRC32C_TABLES[2][i] == table_value(2, i),
    {
        if i == 32 {
            assert(CRC32C_TABLES[2][32] == table_value(2, 32)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 33 {
            assert(CRC32C_TABLES[2][33] == table_value(2, 33)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 34 {
            assert(CRC32C_TABLES[2][34] == table_value(2, 34)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 35 {
            assert(CRC32C_TABLES[2][35] == table_value(2, 35)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 36 {
            assert(CRC32C_TABLES[2][36] == table_value(2, 36)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 37 {
            assert(CRC32C_TABLES[2][37] == table_value(2, 37)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 38 {
            assert(CRC32C_TABLES[2][38] == table_value(2, 38)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 39 {
            assert(CRC32C_TABLES[2][39] == table_value(2, 39)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 40 {
            assert(CRC32C_TABLES[2][40] == table_value(2, 40)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 41 {
            assert(CRC32C_TABLES[2][41] == table_value(2, 41)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 42 {
            assert(CRC32C_TABLES[2][42] == table_value(2, 42)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 43 {
            assert(CRC32C_TABLES[2][43] == table_value(2, 43)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 44 {
            assert(CRC32C_TABLES[2][44] == table_value(2, 44)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 45 {
            assert(CRC32C_TABLES[2][45] == table_value(2, 45)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 46 {
            assert(CRC32C_TABLES[2][46] == table_value(2, 46)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else {
            assert(i == 47);
            assert(CRC32C_TABLES[2][47] == table_value(2, 47)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
    }
    proof fn table_2_chunk_3(i: int)
        requires 48 <= i < 64,
        ensures CRC32C_TABLES[2][i] == table_value(2, i),
    {
        if i == 48 {
            assert(CRC32C_TABLES[2][48] == table_value(2, 48)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 49 {
            assert(CRC32C_TABLES[2][49] == table_value(2, 49)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 50 {
            assert(CRC32C_TABLES[2][50] == table_value(2, 50)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 51 {
            assert(CRC32C_TABLES[2][51] == table_value(2, 51)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 52 {
            assert(CRC32C_TABLES[2][52] == table_value(2, 52)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 53 {
            assert(CRC32C_TABLES[2][53] == table_value(2, 53)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 54 {
            assert(CRC32C_TABLES[2][54] == table_value(2, 54)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 55 {
            assert(CRC32C_TABLES[2][55] == table_value(2, 55)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 56 {
            assert(CRC32C_TABLES[2][56] == table_value(2, 56)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 57 {
            assert(CRC32C_TABLES[2][57] == table_value(2, 57)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 58 {
            assert(CRC32C_TABLES[2][58] == table_value(2, 58)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 59 {
            assert(CRC32C_TABLES[2][59] == table_value(2, 59)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 60 {
            assert(CRC32C_TABLES[2][60] == table_value(2, 60)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 61 {
            assert(CRC32C_TABLES[2][61] == table_value(2, 61)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 62 {
            assert(CRC32C_TABLES[2][62] == table_value(2, 62)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else {
            assert(i == 63);
            assert(CRC32C_TABLES[2][63] == table_value(2, 63)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
    }
    proof fn table_2_chunk_4(i: int)
        requires 64 <= i < 80,
        ensures CRC32C_TABLES[2][i] == table_value(2, i),
    {
        if i == 64 {
            assert(CRC32C_TABLES[2][64] == table_value(2, 64)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 65 {
            assert(CRC32C_TABLES[2][65] == table_value(2, 65)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 66 {
            assert(CRC32C_TABLES[2][66] == table_value(2, 66)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 67 {
            assert(CRC32C_TABLES[2][67] == table_value(2, 67)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 68 {
            assert(CRC32C_TABLES[2][68] == table_value(2, 68)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 69 {
            assert(CRC32C_TABLES[2][69] == table_value(2, 69)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 70 {
            assert(CRC32C_TABLES[2][70] == table_value(2, 70)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 71 {
            assert(CRC32C_TABLES[2][71] == table_value(2, 71)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 72 {
            assert(CRC32C_TABLES[2][72] == table_value(2, 72)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 73 {
            assert(CRC32C_TABLES[2][73] == table_value(2, 73)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 74 {
            assert(CRC32C_TABLES[2][74] == table_value(2, 74)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 75 {
            assert(CRC32C_TABLES[2][75] == table_value(2, 75)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 76 {
            assert(CRC32C_TABLES[2][76] == table_value(2, 76)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 77 {
            assert(CRC32C_TABLES[2][77] == table_value(2, 77)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 78 {
            assert(CRC32C_TABLES[2][78] == table_value(2, 78)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else {
            assert(i == 79);
            assert(CRC32C_TABLES[2][79] == table_value(2, 79)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
    }
    proof fn table_2_chunk_5(i: int)
        requires 80 <= i < 96,
        ensures CRC32C_TABLES[2][i] == table_value(2, i),
    {
        if i == 80 {
            assert(CRC32C_TABLES[2][80] == table_value(2, 80)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 81 {
            assert(CRC32C_TABLES[2][81] == table_value(2, 81)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 82 {
            assert(CRC32C_TABLES[2][82] == table_value(2, 82)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 83 {
            assert(CRC32C_TABLES[2][83] == table_value(2, 83)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 84 {
            assert(CRC32C_TABLES[2][84] == table_value(2, 84)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 85 {
            assert(CRC32C_TABLES[2][85] == table_value(2, 85)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 86 {
            assert(CRC32C_TABLES[2][86] == table_value(2, 86)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 87 {
            assert(CRC32C_TABLES[2][87] == table_value(2, 87)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 88 {
            assert(CRC32C_TABLES[2][88] == table_value(2, 88)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 89 {
            assert(CRC32C_TABLES[2][89] == table_value(2, 89)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 90 {
            assert(CRC32C_TABLES[2][90] == table_value(2, 90)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 91 {
            assert(CRC32C_TABLES[2][91] == table_value(2, 91)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 92 {
            assert(CRC32C_TABLES[2][92] == table_value(2, 92)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 93 {
            assert(CRC32C_TABLES[2][93] == table_value(2, 93)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 94 {
            assert(CRC32C_TABLES[2][94] == table_value(2, 94)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else {
            assert(i == 95);
            assert(CRC32C_TABLES[2][95] == table_value(2, 95)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
    }
    proof fn table_2_chunk_6(i: int)
        requires 96 <= i < 112,
        ensures CRC32C_TABLES[2][i] == table_value(2, i),
    {
        if i == 96 {
            assert(CRC32C_TABLES[2][96] == table_value(2, 96)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 97 {
            assert(CRC32C_TABLES[2][97] == table_value(2, 97)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 98 {
            assert(CRC32C_TABLES[2][98] == table_value(2, 98)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 99 {
            assert(CRC32C_TABLES[2][99] == table_value(2, 99)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 100 {
            assert(CRC32C_TABLES[2][100] == table_value(2, 100)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 101 {
            assert(CRC32C_TABLES[2][101] == table_value(2, 101)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 102 {
            assert(CRC32C_TABLES[2][102] == table_value(2, 102)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 103 {
            assert(CRC32C_TABLES[2][103] == table_value(2, 103)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 104 {
            assert(CRC32C_TABLES[2][104] == table_value(2, 104)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 105 {
            assert(CRC32C_TABLES[2][105] == table_value(2, 105)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 106 {
            assert(CRC32C_TABLES[2][106] == table_value(2, 106)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 107 {
            assert(CRC32C_TABLES[2][107] == table_value(2, 107)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 108 {
            assert(CRC32C_TABLES[2][108] == table_value(2, 108)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 109 {
            assert(CRC32C_TABLES[2][109] == table_value(2, 109)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 110 {
            assert(CRC32C_TABLES[2][110] == table_value(2, 110)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else {
            assert(i == 111);
            assert(CRC32C_TABLES[2][111] == table_value(2, 111)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
    }
    proof fn table_2_chunk_7(i: int)
        requires 112 <= i < 128,
        ensures CRC32C_TABLES[2][i] == table_value(2, i),
    {
        if i == 112 {
            assert(CRC32C_TABLES[2][112] == table_value(2, 112)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 113 {
            assert(CRC32C_TABLES[2][113] == table_value(2, 113)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 114 {
            assert(CRC32C_TABLES[2][114] == table_value(2, 114)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 115 {
            assert(CRC32C_TABLES[2][115] == table_value(2, 115)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 116 {
            assert(CRC32C_TABLES[2][116] == table_value(2, 116)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 117 {
            assert(CRC32C_TABLES[2][117] == table_value(2, 117)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 118 {
            assert(CRC32C_TABLES[2][118] == table_value(2, 118)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 119 {
            assert(CRC32C_TABLES[2][119] == table_value(2, 119)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 120 {
            assert(CRC32C_TABLES[2][120] == table_value(2, 120)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 121 {
            assert(CRC32C_TABLES[2][121] == table_value(2, 121)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 122 {
            assert(CRC32C_TABLES[2][122] == table_value(2, 122)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 123 {
            assert(CRC32C_TABLES[2][123] == table_value(2, 123)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 124 {
            assert(CRC32C_TABLES[2][124] == table_value(2, 124)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 125 {
            assert(CRC32C_TABLES[2][125] == table_value(2, 125)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 126 {
            assert(CRC32C_TABLES[2][126] == table_value(2, 126)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else {
            assert(i == 127);
            assert(CRC32C_TABLES[2][127] == table_value(2, 127)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
    }
    proof fn table_2_chunk_8(i: int)
        requires 128 <= i < 144,
        ensures CRC32C_TABLES[2][i] == table_value(2, i),
    {
        if i == 128 {
            assert(CRC32C_TABLES[2][128] == table_value(2, 128)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 129 {
            assert(CRC32C_TABLES[2][129] == table_value(2, 129)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 130 {
            assert(CRC32C_TABLES[2][130] == table_value(2, 130)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 131 {
            assert(CRC32C_TABLES[2][131] == table_value(2, 131)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 132 {
            assert(CRC32C_TABLES[2][132] == table_value(2, 132)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 133 {
            assert(CRC32C_TABLES[2][133] == table_value(2, 133)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 134 {
            assert(CRC32C_TABLES[2][134] == table_value(2, 134)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 135 {
            assert(CRC32C_TABLES[2][135] == table_value(2, 135)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 136 {
            assert(CRC32C_TABLES[2][136] == table_value(2, 136)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 137 {
            assert(CRC32C_TABLES[2][137] == table_value(2, 137)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 138 {
            assert(CRC32C_TABLES[2][138] == table_value(2, 138)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 139 {
            assert(CRC32C_TABLES[2][139] == table_value(2, 139)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 140 {
            assert(CRC32C_TABLES[2][140] == table_value(2, 140)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 141 {
            assert(CRC32C_TABLES[2][141] == table_value(2, 141)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 142 {
            assert(CRC32C_TABLES[2][142] == table_value(2, 142)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else {
            assert(i == 143);
            assert(CRC32C_TABLES[2][143] == table_value(2, 143)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
    }
    proof fn table_2_chunk_9(i: int)
        requires 144 <= i < 160,
        ensures CRC32C_TABLES[2][i] == table_value(2, i),
    {
        if i == 144 {
            assert(CRC32C_TABLES[2][144] == table_value(2, 144)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 145 {
            assert(CRC32C_TABLES[2][145] == table_value(2, 145)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 146 {
            assert(CRC32C_TABLES[2][146] == table_value(2, 146)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 147 {
            assert(CRC32C_TABLES[2][147] == table_value(2, 147)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 148 {
            assert(CRC32C_TABLES[2][148] == table_value(2, 148)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 149 {
            assert(CRC32C_TABLES[2][149] == table_value(2, 149)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 150 {
            assert(CRC32C_TABLES[2][150] == table_value(2, 150)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 151 {
            assert(CRC32C_TABLES[2][151] == table_value(2, 151)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 152 {
            assert(CRC32C_TABLES[2][152] == table_value(2, 152)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 153 {
            assert(CRC32C_TABLES[2][153] == table_value(2, 153)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 154 {
            assert(CRC32C_TABLES[2][154] == table_value(2, 154)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 155 {
            assert(CRC32C_TABLES[2][155] == table_value(2, 155)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 156 {
            assert(CRC32C_TABLES[2][156] == table_value(2, 156)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 157 {
            assert(CRC32C_TABLES[2][157] == table_value(2, 157)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 158 {
            assert(CRC32C_TABLES[2][158] == table_value(2, 158)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else {
            assert(i == 159);
            assert(CRC32C_TABLES[2][159] == table_value(2, 159)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
    }
    proof fn table_2_chunk_10(i: int)
        requires 160 <= i < 176,
        ensures CRC32C_TABLES[2][i] == table_value(2, i),
    {
        if i == 160 {
            assert(CRC32C_TABLES[2][160] == table_value(2, 160)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 161 {
            assert(CRC32C_TABLES[2][161] == table_value(2, 161)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 162 {
            assert(CRC32C_TABLES[2][162] == table_value(2, 162)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 163 {
            assert(CRC32C_TABLES[2][163] == table_value(2, 163)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 164 {
            assert(CRC32C_TABLES[2][164] == table_value(2, 164)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 165 {
            assert(CRC32C_TABLES[2][165] == table_value(2, 165)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 166 {
            assert(CRC32C_TABLES[2][166] == table_value(2, 166)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 167 {
            assert(CRC32C_TABLES[2][167] == table_value(2, 167)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 168 {
            assert(CRC32C_TABLES[2][168] == table_value(2, 168)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 169 {
            assert(CRC32C_TABLES[2][169] == table_value(2, 169)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 170 {
            assert(CRC32C_TABLES[2][170] == table_value(2, 170)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 171 {
            assert(CRC32C_TABLES[2][171] == table_value(2, 171)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 172 {
            assert(CRC32C_TABLES[2][172] == table_value(2, 172)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 173 {
            assert(CRC32C_TABLES[2][173] == table_value(2, 173)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 174 {
            assert(CRC32C_TABLES[2][174] == table_value(2, 174)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else {
            assert(i == 175);
            assert(CRC32C_TABLES[2][175] == table_value(2, 175)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
    }
    proof fn table_2_chunk_11(i: int)
        requires 176 <= i < 192,
        ensures CRC32C_TABLES[2][i] == table_value(2, i),
    {
        if i == 176 {
            assert(CRC32C_TABLES[2][176] == table_value(2, 176)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 177 {
            assert(CRC32C_TABLES[2][177] == table_value(2, 177)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 178 {
            assert(CRC32C_TABLES[2][178] == table_value(2, 178)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 179 {
            assert(CRC32C_TABLES[2][179] == table_value(2, 179)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 180 {
            assert(CRC32C_TABLES[2][180] == table_value(2, 180)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 181 {
            assert(CRC32C_TABLES[2][181] == table_value(2, 181)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 182 {
            assert(CRC32C_TABLES[2][182] == table_value(2, 182)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 183 {
            assert(CRC32C_TABLES[2][183] == table_value(2, 183)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 184 {
            assert(CRC32C_TABLES[2][184] == table_value(2, 184)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 185 {
            assert(CRC32C_TABLES[2][185] == table_value(2, 185)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 186 {
            assert(CRC32C_TABLES[2][186] == table_value(2, 186)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 187 {
            assert(CRC32C_TABLES[2][187] == table_value(2, 187)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 188 {
            assert(CRC32C_TABLES[2][188] == table_value(2, 188)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 189 {
            assert(CRC32C_TABLES[2][189] == table_value(2, 189)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 190 {
            assert(CRC32C_TABLES[2][190] == table_value(2, 190)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else {
            assert(i == 191);
            assert(CRC32C_TABLES[2][191] == table_value(2, 191)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
    }
    proof fn table_2_chunk_12(i: int)
        requires 192 <= i < 208,
        ensures CRC32C_TABLES[2][i] == table_value(2, i),
    {
        if i == 192 {
            assert(CRC32C_TABLES[2][192] == table_value(2, 192)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 193 {
            assert(CRC32C_TABLES[2][193] == table_value(2, 193)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 194 {
            assert(CRC32C_TABLES[2][194] == table_value(2, 194)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 195 {
            assert(CRC32C_TABLES[2][195] == table_value(2, 195)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 196 {
            assert(CRC32C_TABLES[2][196] == table_value(2, 196)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 197 {
            assert(CRC32C_TABLES[2][197] == table_value(2, 197)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 198 {
            assert(CRC32C_TABLES[2][198] == table_value(2, 198)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 199 {
            assert(CRC32C_TABLES[2][199] == table_value(2, 199)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 200 {
            assert(CRC32C_TABLES[2][200] == table_value(2, 200)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 201 {
            assert(CRC32C_TABLES[2][201] == table_value(2, 201)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 202 {
            assert(CRC32C_TABLES[2][202] == table_value(2, 202)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 203 {
            assert(CRC32C_TABLES[2][203] == table_value(2, 203)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 204 {
            assert(CRC32C_TABLES[2][204] == table_value(2, 204)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 205 {
            assert(CRC32C_TABLES[2][205] == table_value(2, 205)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 206 {
            assert(CRC32C_TABLES[2][206] == table_value(2, 206)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else {
            assert(i == 207);
            assert(CRC32C_TABLES[2][207] == table_value(2, 207)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
    }
    proof fn table_2_chunk_13(i: int)
        requires 208 <= i < 224,
        ensures CRC32C_TABLES[2][i] == table_value(2, i),
    {
        if i == 208 {
            assert(CRC32C_TABLES[2][208] == table_value(2, 208)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 209 {
            assert(CRC32C_TABLES[2][209] == table_value(2, 209)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 210 {
            assert(CRC32C_TABLES[2][210] == table_value(2, 210)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 211 {
            assert(CRC32C_TABLES[2][211] == table_value(2, 211)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 212 {
            assert(CRC32C_TABLES[2][212] == table_value(2, 212)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 213 {
            assert(CRC32C_TABLES[2][213] == table_value(2, 213)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 214 {
            assert(CRC32C_TABLES[2][214] == table_value(2, 214)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 215 {
            assert(CRC32C_TABLES[2][215] == table_value(2, 215)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 216 {
            assert(CRC32C_TABLES[2][216] == table_value(2, 216)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 217 {
            assert(CRC32C_TABLES[2][217] == table_value(2, 217)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 218 {
            assert(CRC32C_TABLES[2][218] == table_value(2, 218)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 219 {
            assert(CRC32C_TABLES[2][219] == table_value(2, 219)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 220 {
            assert(CRC32C_TABLES[2][220] == table_value(2, 220)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 221 {
            assert(CRC32C_TABLES[2][221] == table_value(2, 221)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 222 {
            assert(CRC32C_TABLES[2][222] == table_value(2, 222)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else {
            assert(i == 223);
            assert(CRC32C_TABLES[2][223] == table_value(2, 223)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
    }
    proof fn table_2_chunk_14(i: int)
        requires 224 <= i < 240,
        ensures CRC32C_TABLES[2][i] == table_value(2, i),
    {
        if i == 224 {
            assert(CRC32C_TABLES[2][224] == table_value(2, 224)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 225 {
            assert(CRC32C_TABLES[2][225] == table_value(2, 225)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 226 {
            assert(CRC32C_TABLES[2][226] == table_value(2, 226)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 227 {
            assert(CRC32C_TABLES[2][227] == table_value(2, 227)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 228 {
            assert(CRC32C_TABLES[2][228] == table_value(2, 228)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 229 {
            assert(CRC32C_TABLES[2][229] == table_value(2, 229)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 230 {
            assert(CRC32C_TABLES[2][230] == table_value(2, 230)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 231 {
            assert(CRC32C_TABLES[2][231] == table_value(2, 231)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 232 {
            assert(CRC32C_TABLES[2][232] == table_value(2, 232)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 233 {
            assert(CRC32C_TABLES[2][233] == table_value(2, 233)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 234 {
            assert(CRC32C_TABLES[2][234] == table_value(2, 234)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 235 {
            assert(CRC32C_TABLES[2][235] == table_value(2, 235)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 236 {
            assert(CRC32C_TABLES[2][236] == table_value(2, 236)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 237 {
            assert(CRC32C_TABLES[2][237] == table_value(2, 237)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 238 {
            assert(CRC32C_TABLES[2][238] == table_value(2, 238)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else {
            assert(i == 239);
            assert(CRC32C_TABLES[2][239] == table_value(2, 239)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
    }
    proof fn table_2_chunk_15(i: int)
        requires 240 <= i < 256,
        ensures CRC32C_TABLES[2][i] == table_value(2, i),
    {
        if i == 240 {
            assert(CRC32C_TABLES[2][240] == table_value(2, 240)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 241 {
            assert(CRC32C_TABLES[2][241] == table_value(2, 241)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 242 {
            assert(CRC32C_TABLES[2][242] == table_value(2, 242)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 243 {
            assert(CRC32C_TABLES[2][243] == table_value(2, 243)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 244 {
            assert(CRC32C_TABLES[2][244] == table_value(2, 244)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 245 {
            assert(CRC32C_TABLES[2][245] == table_value(2, 245)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 246 {
            assert(CRC32C_TABLES[2][246] == table_value(2, 246)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 247 {
            assert(CRC32C_TABLES[2][247] == table_value(2, 247)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 248 {
            assert(CRC32C_TABLES[2][248] == table_value(2, 248)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 249 {
            assert(CRC32C_TABLES[2][249] == table_value(2, 249)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 250 {
            assert(CRC32C_TABLES[2][250] == table_value(2, 250)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 251 {
            assert(CRC32C_TABLES[2][251] == table_value(2, 251)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 252 {
            assert(CRC32C_TABLES[2][252] == table_value(2, 252)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 253 {
            assert(CRC32C_TABLES[2][253] == table_value(2, 253)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else if i == 254 {
            assert(CRC32C_TABLES[2][254] == table_value(2, 254)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
        else {
            assert(i == 255);
            assert(CRC32C_TABLES[2][255] == table_value(2, 255)) by (compute_only);
            assert(CRC32C_TABLES[2][i] == table_value(2, i));
        }
    }

    proof fn table_3_chunk_0(i: int)
        requires 0 <= i < 16,
        ensures CRC32C_TABLES[3][i] == table_value(3, i),
    {
        if i == 0 {
            assert(CRC32C_TABLES[3][0] == table_value(3, 0)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 1 {
            assert(CRC32C_TABLES[3][1] == table_value(3, 1)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 2 {
            assert(CRC32C_TABLES[3][2] == table_value(3, 2)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 3 {
            assert(CRC32C_TABLES[3][3] == table_value(3, 3)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 4 {
            assert(CRC32C_TABLES[3][4] == table_value(3, 4)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 5 {
            assert(CRC32C_TABLES[3][5] == table_value(3, 5)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 6 {
            assert(CRC32C_TABLES[3][6] == table_value(3, 6)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 7 {
            assert(CRC32C_TABLES[3][7] == table_value(3, 7)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 8 {
            assert(CRC32C_TABLES[3][8] == table_value(3, 8)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 9 {
            assert(CRC32C_TABLES[3][9] == table_value(3, 9)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 10 {
            assert(CRC32C_TABLES[3][10] == table_value(3, 10)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 11 {
            assert(CRC32C_TABLES[3][11] == table_value(3, 11)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 12 {
            assert(CRC32C_TABLES[3][12] == table_value(3, 12)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 13 {
            assert(CRC32C_TABLES[3][13] == table_value(3, 13)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 14 {
            assert(CRC32C_TABLES[3][14] == table_value(3, 14)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else {
            assert(i == 15);
            assert(CRC32C_TABLES[3][15] == table_value(3, 15)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
    }
    proof fn table_3_chunk_1(i: int)
        requires 16 <= i < 32,
        ensures CRC32C_TABLES[3][i] == table_value(3, i),
    {
        if i == 16 {
            assert(CRC32C_TABLES[3][16] == table_value(3, 16)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 17 {
            assert(CRC32C_TABLES[3][17] == table_value(3, 17)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 18 {
            assert(CRC32C_TABLES[3][18] == table_value(3, 18)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 19 {
            assert(CRC32C_TABLES[3][19] == table_value(3, 19)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 20 {
            assert(CRC32C_TABLES[3][20] == table_value(3, 20)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 21 {
            assert(CRC32C_TABLES[3][21] == table_value(3, 21)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 22 {
            assert(CRC32C_TABLES[3][22] == table_value(3, 22)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 23 {
            assert(CRC32C_TABLES[3][23] == table_value(3, 23)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 24 {
            assert(CRC32C_TABLES[3][24] == table_value(3, 24)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 25 {
            assert(CRC32C_TABLES[3][25] == table_value(3, 25)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 26 {
            assert(CRC32C_TABLES[3][26] == table_value(3, 26)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 27 {
            assert(CRC32C_TABLES[3][27] == table_value(3, 27)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 28 {
            assert(CRC32C_TABLES[3][28] == table_value(3, 28)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 29 {
            assert(CRC32C_TABLES[3][29] == table_value(3, 29)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 30 {
            assert(CRC32C_TABLES[3][30] == table_value(3, 30)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else {
            assert(i == 31);
            assert(CRC32C_TABLES[3][31] == table_value(3, 31)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
    }
    proof fn table_3_chunk_2(i: int)
        requires 32 <= i < 48,
        ensures CRC32C_TABLES[3][i] == table_value(3, i),
    {
        if i == 32 {
            assert(CRC32C_TABLES[3][32] == table_value(3, 32)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 33 {
            assert(CRC32C_TABLES[3][33] == table_value(3, 33)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 34 {
            assert(CRC32C_TABLES[3][34] == table_value(3, 34)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 35 {
            assert(CRC32C_TABLES[3][35] == table_value(3, 35)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 36 {
            assert(CRC32C_TABLES[3][36] == table_value(3, 36)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 37 {
            assert(CRC32C_TABLES[3][37] == table_value(3, 37)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 38 {
            assert(CRC32C_TABLES[3][38] == table_value(3, 38)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 39 {
            assert(CRC32C_TABLES[3][39] == table_value(3, 39)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 40 {
            assert(CRC32C_TABLES[3][40] == table_value(3, 40)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 41 {
            assert(CRC32C_TABLES[3][41] == table_value(3, 41)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 42 {
            assert(CRC32C_TABLES[3][42] == table_value(3, 42)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 43 {
            assert(CRC32C_TABLES[3][43] == table_value(3, 43)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 44 {
            assert(CRC32C_TABLES[3][44] == table_value(3, 44)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 45 {
            assert(CRC32C_TABLES[3][45] == table_value(3, 45)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 46 {
            assert(CRC32C_TABLES[3][46] == table_value(3, 46)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else {
            assert(i == 47);
            assert(CRC32C_TABLES[3][47] == table_value(3, 47)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
    }
    proof fn table_3_chunk_3(i: int)
        requires 48 <= i < 64,
        ensures CRC32C_TABLES[3][i] == table_value(3, i),
    {
        if i == 48 {
            assert(CRC32C_TABLES[3][48] == table_value(3, 48)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 49 {
            assert(CRC32C_TABLES[3][49] == table_value(3, 49)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 50 {
            assert(CRC32C_TABLES[3][50] == table_value(3, 50)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 51 {
            assert(CRC32C_TABLES[3][51] == table_value(3, 51)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 52 {
            assert(CRC32C_TABLES[3][52] == table_value(3, 52)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 53 {
            assert(CRC32C_TABLES[3][53] == table_value(3, 53)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 54 {
            assert(CRC32C_TABLES[3][54] == table_value(3, 54)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 55 {
            assert(CRC32C_TABLES[3][55] == table_value(3, 55)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 56 {
            assert(CRC32C_TABLES[3][56] == table_value(3, 56)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 57 {
            assert(CRC32C_TABLES[3][57] == table_value(3, 57)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 58 {
            assert(CRC32C_TABLES[3][58] == table_value(3, 58)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 59 {
            assert(CRC32C_TABLES[3][59] == table_value(3, 59)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 60 {
            assert(CRC32C_TABLES[3][60] == table_value(3, 60)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 61 {
            assert(CRC32C_TABLES[3][61] == table_value(3, 61)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 62 {
            assert(CRC32C_TABLES[3][62] == table_value(3, 62)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else {
            assert(i == 63);
            assert(CRC32C_TABLES[3][63] == table_value(3, 63)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
    }
    proof fn table_3_chunk_4(i: int)
        requires 64 <= i < 80,
        ensures CRC32C_TABLES[3][i] == table_value(3, i),
    {
        if i == 64 {
            assert(CRC32C_TABLES[3][64] == table_value(3, 64)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 65 {
            assert(CRC32C_TABLES[3][65] == table_value(3, 65)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 66 {
            assert(CRC32C_TABLES[3][66] == table_value(3, 66)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 67 {
            assert(CRC32C_TABLES[3][67] == table_value(3, 67)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 68 {
            assert(CRC32C_TABLES[3][68] == table_value(3, 68)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 69 {
            assert(CRC32C_TABLES[3][69] == table_value(3, 69)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 70 {
            assert(CRC32C_TABLES[3][70] == table_value(3, 70)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 71 {
            assert(CRC32C_TABLES[3][71] == table_value(3, 71)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 72 {
            assert(CRC32C_TABLES[3][72] == table_value(3, 72)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 73 {
            assert(CRC32C_TABLES[3][73] == table_value(3, 73)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 74 {
            assert(CRC32C_TABLES[3][74] == table_value(3, 74)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 75 {
            assert(CRC32C_TABLES[3][75] == table_value(3, 75)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 76 {
            assert(CRC32C_TABLES[3][76] == table_value(3, 76)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 77 {
            assert(CRC32C_TABLES[3][77] == table_value(3, 77)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 78 {
            assert(CRC32C_TABLES[3][78] == table_value(3, 78)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else {
            assert(i == 79);
            assert(CRC32C_TABLES[3][79] == table_value(3, 79)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
    }
    proof fn table_3_chunk_5(i: int)
        requires 80 <= i < 96,
        ensures CRC32C_TABLES[3][i] == table_value(3, i),
    {
        if i == 80 {
            assert(CRC32C_TABLES[3][80] == table_value(3, 80)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 81 {
            assert(CRC32C_TABLES[3][81] == table_value(3, 81)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 82 {
            assert(CRC32C_TABLES[3][82] == table_value(3, 82)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 83 {
            assert(CRC32C_TABLES[3][83] == table_value(3, 83)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 84 {
            assert(CRC32C_TABLES[3][84] == table_value(3, 84)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 85 {
            assert(CRC32C_TABLES[3][85] == table_value(3, 85)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 86 {
            assert(CRC32C_TABLES[3][86] == table_value(3, 86)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 87 {
            assert(CRC32C_TABLES[3][87] == table_value(3, 87)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 88 {
            assert(CRC32C_TABLES[3][88] == table_value(3, 88)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 89 {
            assert(CRC32C_TABLES[3][89] == table_value(3, 89)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 90 {
            assert(CRC32C_TABLES[3][90] == table_value(3, 90)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 91 {
            assert(CRC32C_TABLES[3][91] == table_value(3, 91)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 92 {
            assert(CRC32C_TABLES[3][92] == table_value(3, 92)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 93 {
            assert(CRC32C_TABLES[3][93] == table_value(3, 93)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 94 {
            assert(CRC32C_TABLES[3][94] == table_value(3, 94)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else {
            assert(i == 95);
            assert(CRC32C_TABLES[3][95] == table_value(3, 95)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
    }
    proof fn table_3_chunk_6(i: int)
        requires 96 <= i < 112,
        ensures CRC32C_TABLES[3][i] == table_value(3, i),
    {
        if i == 96 {
            assert(CRC32C_TABLES[3][96] == table_value(3, 96)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 97 {
            assert(CRC32C_TABLES[3][97] == table_value(3, 97)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 98 {
            assert(CRC32C_TABLES[3][98] == table_value(3, 98)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 99 {
            assert(CRC32C_TABLES[3][99] == table_value(3, 99)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 100 {
            assert(CRC32C_TABLES[3][100] == table_value(3, 100)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 101 {
            assert(CRC32C_TABLES[3][101] == table_value(3, 101)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 102 {
            assert(CRC32C_TABLES[3][102] == table_value(3, 102)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 103 {
            assert(CRC32C_TABLES[3][103] == table_value(3, 103)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 104 {
            assert(CRC32C_TABLES[3][104] == table_value(3, 104)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 105 {
            assert(CRC32C_TABLES[3][105] == table_value(3, 105)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 106 {
            assert(CRC32C_TABLES[3][106] == table_value(3, 106)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 107 {
            assert(CRC32C_TABLES[3][107] == table_value(3, 107)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 108 {
            assert(CRC32C_TABLES[3][108] == table_value(3, 108)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 109 {
            assert(CRC32C_TABLES[3][109] == table_value(3, 109)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 110 {
            assert(CRC32C_TABLES[3][110] == table_value(3, 110)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else {
            assert(i == 111);
            assert(CRC32C_TABLES[3][111] == table_value(3, 111)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
    }
    proof fn table_3_chunk_7(i: int)
        requires 112 <= i < 128,
        ensures CRC32C_TABLES[3][i] == table_value(3, i),
    {
        if i == 112 {
            assert(CRC32C_TABLES[3][112] == table_value(3, 112)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 113 {
            assert(CRC32C_TABLES[3][113] == table_value(3, 113)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 114 {
            assert(CRC32C_TABLES[3][114] == table_value(3, 114)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 115 {
            assert(CRC32C_TABLES[3][115] == table_value(3, 115)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 116 {
            assert(CRC32C_TABLES[3][116] == table_value(3, 116)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 117 {
            assert(CRC32C_TABLES[3][117] == table_value(3, 117)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 118 {
            assert(CRC32C_TABLES[3][118] == table_value(3, 118)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 119 {
            assert(CRC32C_TABLES[3][119] == table_value(3, 119)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 120 {
            assert(CRC32C_TABLES[3][120] == table_value(3, 120)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 121 {
            assert(CRC32C_TABLES[3][121] == table_value(3, 121)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 122 {
            assert(CRC32C_TABLES[3][122] == table_value(3, 122)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 123 {
            assert(CRC32C_TABLES[3][123] == table_value(3, 123)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 124 {
            assert(CRC32C_TABLES[3][124] == table_value(3, 124)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 125 {
            assert(CRC32C_TABLES[3][125] == table_value(3, 125)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 126 {
            assert(CRC32C_TABLES[3][126] == table_value(3, 126)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else {
            assert(i == 127);
            assert(CRC32C_TABLES[3][127] == table_value(3, 127)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
    }
    proof fn table_3_chunk_8(i: int)
        requires 128 <= i < 144,
        ensures CRC32C_TABLES[3][i] == table_value(3, i),
    {
        if i == 128 {
            assert(CRC32C_TABLES[3][128] == table_value(3, 128)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 129 {
            assert(CRC32C_TABLES[3][129] == table_value(3, 129)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 130 {
            assert(CRC32C_TABLES[3][130] == table_value(3, 130)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 131 {
            assert(CRC32C_TABLES[3][131] == table_value(3, 131)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 132 {
            assert(CRC32C_TABLES[3][132] == table_value(3, 132)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 133 {
            assert(CRC32C_TABLES[3][133] == table_value(3, 133)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 134 {
            assert(CRC32C_TABLES[3][134] == table_value(3, 134)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 135 {
            assert(CRC32C_TABLES[3][135] == table_value(3, 135)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 136 {
            assert(CRC32C_TABLES[3][136] == table_value(3, 136)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 137 {
            assert(CRC32C_TABLES[3][137] == table_value(3, 137)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 138 {
            assert(CRC32C_TABLES[3][138] == table_value(3, 138)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 139 {
            assert(CRC32C_TABLES[3][139] == table_value(3, 139)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 140 {
            assert(CRC32C_TABLES[3][140] == table_value(3, 140)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 141 {
            assert(CRC32C_TABLES[3][141] == table_value(3, 141)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 142 {
            assert(CRC32C_TABLES[3][142] == table_value(3, 142)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else {
            assert(i == 143);
            assert(CRC32C_TABLES[3][143] == table_value(3, 143)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
    }
    proof fn table_3_chunk_9(i: int)
        requires 144 <= i < 160,
        ensures CRC32C_TABLES[3][i] == table_value(3, i),
    {
        if i == 144 {
            assert(CRC32C_TABLES[3][144] == table_value(3, 144)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 145 {
            assert(CRC32C_TABLES[3][145] == table_value(3, 145)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 146 {
            assert(CRC32C_TABLES[3][146] == table_value(3, 146)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 147 {
            assert(CRC32C_TABLES[3][147] == table_value(3, 147)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 148 {
            assert(CRC32C_TABLES[3][148] == table_value(3, 148)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 149 {
            assert(CRC32C_TABLES[3][149] == table_value(3, 149)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 150 {
            assert(CRC32C_TABLES[3][150] == table_value(3, 150)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 151 {
            assert(CRC32C_TABLES[3][151] == table_value(3, 151)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 152 {
            assert(CRC32C_TABLES[3][152] == table_value(3, 152)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 153 {
            assert(CRC32C_TABLES[3][153] == table_value(3, 153)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 154 {
            assert(CRC32C_TABLES[3][154] == table_value(3, 154)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 155 {
            assert(CRC32C_TABLES[3][155] == table_value(3, 155)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 156 {
            assert(CRC32C_TABLES[3][156] == table_value(3, 156)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 157 {
            assert(CRC32C_TABLES[3][157] == table_value(3, 157)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 158 {
            assert(CRC32C_TABLES[3][158] == table_value(3, 158)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else {
            assert(i == 159);
            assert(CRC32C_TABLES[3][159] == table_value(3, 159)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
    }
    proof fn table_3_chunk_10(i: int)
        requires 160 <= i < 176,
        ensures CRC32C_TABLES[3][i] == table_value(3, i),
    {
        if i == 160 {
            assert(CRC32C_TABLES[3][160] == table_value(3, 160)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 161 {
            assert(CRC32C_TABLES[3][161] == table_value(3, 161)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 162 {
            assert(CRC32C_TABLES[3][162] == table_value(3, 162)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 163 {
            assert(CRC32C_TABLES[3][163] == table_value(3, 163)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 164 {
            assert(CRC32C_TABLES[3][164] == table_value(3, 164)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 165 {
            assert(CRC32C_TABLES[3][165] == table_value(3, 165)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 166 {
            assert(CRC32C_TABLES[3][166] == table_value(3, 166)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 167 {
            assert(CRC32C_TABLES[3][167] == table_value(3, 167)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 168 {
            assert(CRC32C_TABLES[3][168] == table_value(3, 168)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 169 {
            assert(CRC32C_TABLES[3][169] == table_value(3, 169)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 170 {
            assert(CRC32C_TABLES[3][170] == table_value(3, 170)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 171 {
            assert(CRC32C_TABLES[3][171] == table_value(3, 171)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 172 {
            assert(CRC32C_TABLES[3][172] == table_value(3, 172)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 173 {
            assert(CRC32C_TABLES[3][173] == table_value(3, 173)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 174 {
            assert(CRC32C_TABLES[3][174] == table_value(3, 174)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else {
            assert(i == 175);
            assert(CRC32C_TABLES[3][175] == table_value(3, 175)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
    }
    proof fn table_3_chunk_11(i: int)
        requires 176 <= i < 192,
        ensures CRC32C_TABLES[3][i] == table_value(3, i),
    {
        if i == 176 {
            assert(CRC32C_TABLES[3][176] == table_value(3, 176)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 177 {
            assert(CRC32C_TABLES[3][177] == table_value(3, 177)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 178 {
            assert(CRC32C_TABLES[3][178] == table_value(3, 178)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 179 {
            assert(CRC32C_TABLES[3][179] == table_value(3, 179)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 180 {
            assert(CRC32C_TABLES[3][180] == table_value(3, 180)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 181 {
            assert(CRC32C_TABLES[3][181] == table_value(3, 181)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 182 {
            assert(CRC32C_TABLES[3][182] == table_value(3, 182)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 183 {
            assert(CRC32C_TABLES[3][183] == table_value(3, 183)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 184 {
            assert(CRC32C_TABLES[3][184] == table_value(3, 184)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 185 {
            assert(CRC32C_TABLES[3][185] == table_value(3, 185)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 186 {
            assert(CRC32C_TABLES[3][186] == table_value(3, 186)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 187 {
            assert(CRC32C_TABLES[3][187] == table_value(3, 187)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 188 {
            assert(CRC32C_TABLES[3][188] == table_value(3, 188)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 189 {
            assert(CRC32C_TABLES[3][189] == table_value(3, 189)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 190 {
            assert(CRC32C_TABLES[3][190] == table_value(3, 190)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else {
            assert(i == 191);
            assert(CRC32C_TABLES[3][191] == table_value(3, 191)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
    }
    proof fn table_3_chunk_12(i: int)
        requires 192 <= i < 208,
        ensures CRC32C_TABLES[3][i] == table_value(3, i),
    {
        if i == 192 {
            assert(CRC32C_TABLES[3][192] == table_value(3, 192)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 193 {
            assert(CRC32C_TABLES[3][193] == table_value(3, 193)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 194 {
            assert(CRC32C_TABLES[3][194] == table_value(3, 194)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 195 {
            assert(CRC32C_TABLES[3][195] == table_value(3, 195)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 196 {
            assert(CRC32C_TABLES[3][196] == table_value(3, 196)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 197 {
            assert(CRC32C_TABLES[3][197] == table_value(3, 197)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 198 {
            assert(CRC32C_TABLES[3][198] == table_value(3, 198)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 199 {
            assert(CRC32C_TABLES[3][199] == table_value(3, 199)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 200 {
            assert(CRC32C_TABLES[3][200] == table_value(3, 200)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 201 {
            assert(CRC32C_TABLES[3][201] == table_value(3, 201)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 202 {
            assert(CRC32C_TABLES[3][202] == table_value(3, 202)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 203 {
            assert(CRC32C_TABLES[3][203] == table_value(3, 203)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 204 {
            assert(CRC32C_TABLES[3][204] == table_value(3, 204)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 205 {
            assert(CRC32C_TABLES[3][205] == table_value(3, 205)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 206 {
            assert(CRC32C_TABLES[3][206] == table_value(3, 206)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else {
            assert(i == 207);
            assert(CRC32C_TABLES[3][207] == table_value(3, 207)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
    }
    proof fn table_3_chunk_13(i: int)
        requires 208 <= i < 224,
        ensures CRC32C_TABLES[3][i] == table_value(3, i),
    {
        if i == 208 {
            assert(CRC32C_TABLES[3][208] == table_value(3, 208)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 209 {
            assert(CRC32C_TABLES[3][209] == table_value(3, 209)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 210 {
            assert(CRC32C_TABLES[3][210] == table_value(3, 210)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 211 {
            assert(CRC32C_TABLES[3][211] == table_value(3, 211)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 212 {
            assert(CRC32C_TABLES[3][212] == table_value(3, 212)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 213 {
            assert(CRC32C_TABLES[3][213] == table_value(3, 213)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 214 {
            assert(CRC32C_TABLES[3][214] == table_value(3, 214)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 215 {
            assert(CRC32C_TABLES[3][215] == table_value(3, 215)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 216 {
            assert(CRC32C_TABLES[3][216] == table_value(3, 216)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 217 {
            assert(CRC32C_TABLES[3][217] == table_value(3, 217)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 218 {
            assert(CRC32C_TABLES[3][218] == table_value(3, 218)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 219 {
            assert(CRC32C_TABLES[3][219] == table_value(3, 219)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 220 {
            assert(CRC32C_TABLES[3][220] == table_value(3, 220)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 221 {
            assert(CRC32C_TABLES[3][221] == table_value(3, 221)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 222 {
            assert(CRC32C_TABLES[3][222] == table_value(3, 222)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else {
            assert(i == 223);
            assert(CRC32C_TABLES[3][223] == table_value(3, 223)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
    }
    proof fn table_3_chunk_14(i: int)
        requires 224 <= i < 240,
        ensures CRC32C_TABLES[3][i] == table_value(3, i),
    {
        if i == 224 {
            assert(CRC32C_TABLES[3][224] == table_value(3, 224)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 225 {
            assert(CRC32C_TABLES[3][225] == table_value(3, 225)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 226 {
            assert(CRC32C_TABLES[3][226] == table_value(3, 226)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 227 {
            assert(CRC32C_TABLES[3][227] == table_value(3, 227)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 228 {
            assert(CRC32C_TABLES[3][228] == table_value(3, 228)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 229 {
            assert(CRC32C_TABLES[3][229] == table_value(3, 229)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 230 {
            assert(CRC32C_TABLES[3][230] == table_value(3, 230)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 231 {
            assert(CRC32C_TABLES[3][231] == table_value(3, 231)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 232 {
            assert(CRC32C_TABLES[3][232] == table_value(3, 232)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 233 {
            assert(CRC32C_TABLES[3][233] == table_value(3, 233)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 234 {
            assert(CRC32C_TABLES[3][234] == table_value(3, 234)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 235 {
            assert(CRC32C_TABLES[3][235] == table_value(3, 235)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 236 {
            assert(CRC32C_TABLES[3][236] == table_value(3, 236)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 237 {
            assert(CRC32C_TABLES[3][237] == table_value(3, 237)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 238 {
            assert(CRC32C_TABLES[3][238] == table_value(3, 238)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else {
            assert(i == 239);
            assert(CRC32C_TABLES[3][239] == table_value(3, 239)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
    }
    proof fn table_3_chunk_15(i: int)
        requires 240 <= i < 256,
        ensures CRC32C_TABLES[3][i] == table_value(3, i),
    {
        if i == 240 {
            assert(CRC32C_TABLES[3][240] == table_value(3, 240)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 241 {
            assert(CRC32C_TABLES[3][241] == table_value(3, 241)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 242 {
            assert(CRC32C_TABLES[3][242] == table_value(3, 242)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 243 {
            assert(CRC32C_TABLES[3][243] == table_value(3, 243)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 244 {
            assert(CRC32C_TABLES[3][244] == table_value(3, 244)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 245 {
            assert(CRC32C_TABLES[3][245] == table_value(3, 245)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 246 {
            assert(CRC32C_TABLES[3][246] == table_value(3, 246)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 247 {
            assert(CRC32C_TABLES[3][247] == table_value(3, 247)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 248 {
            assert(CRC32C_TABLES[3][248] == table_value(3, 248)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 249 {
            assert(CRC32C_TABLES[3][249] == table_value(3, 249)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 250 {
            assert(CRC32C_TABLES[3][250] == table_value(3, 250)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 251 {
            assert(CRC32C_TABLES[3][251] == table_value(3, 251)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 252 {
            assert(CRC32C_TABLES[3][252] == table_value(3, 252)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 253 {
            assert(CRC32C_TABLES[3][253] == table_value(3, 253)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else if i == 254 {
            assert(CRC32C_TABLES[3][254] == table_value(3, 254)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
        else {
            assert(i == 255);
            assert(CRC32C_TABLES[3][255] == table_value(3, 255)) by (compute_only);
            assert(CRC32C_TABLES[3][i] == table_value(3, i));
        }
    }

    proof fn table_4_chunk_0(i: int)
        requires 0 <= i < 16,
        ensures CRC32C_TABLES[4][i] == table_value(4, i),
    {
        if i == 0 {
            assert(CRC32C_TABLES[4][0] == table_value(4, 0)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 1 {
            assert(CRC32C_TABLES[4][1] == table_value(4, 1)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 2 {
            assert(CRC32C_TABLES[4][2] == table_value(4, 2)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 3 {
            assert(CRC32C_TABLES[4][3] == table_value(4, 3)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 4 {
            assert(CRC32C_TABLES[4][4] == table_value(4, 4)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 5 {
            assert(CRC32C_TABLES[4][5] == table_value(4, 5)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 6 {
            assert(CRC32C_TABLES[4][6] == table_value(4, 6)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 7 {
            assert(CRC32C_TABLES[4][7] == table_value(4, 7)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 8 {
            assert(CRC32C_TABLES[4][8] == table_value(4, 8)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 9 {
            assert(CRC32C_TABLES[4][9] == table_value(4, 9)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 10 {
            assert(CRC32C_TABLES[4][10] == table_value(4, 10)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 11 {
            assert(CRC32C_TABLES[4][11] == table_value(4, 11)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 12 {
            assert(CRC32C_TABLES[4][12] == table_value(4, 12)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 13 {
            assert(CRC32C_TABLES[4][13] == table_value(4, 13)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 14 {
            assert(CRC32C_TABLES[4][14] == table_value(4, 14)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else {
            assert(i == 15);
            assert(CRC32C_TABLES[4][15] == table_value(4, 15)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
    }
    proof fn table_4_chunk_1(i: int)
        requires 16 <= i < 32,
        ensures CRC32C_TABLES[4][i] == table_value(4, i),
    {
        if i == 16 {
            assert(CRC32C_TABLES[4][16] == table_value(4, 16)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 17 {
            assert(CRC32C_TABLES[4][17] == table_value(4, 17)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 18 {
            assert(CRC32C_TABLES[4][18] == table_value(4, 18)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 19 {
            assert(CRC32C_TABLES[4][19] == table_value(4, 19)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 20 {
            assert(CRC32C_TABLES[4][20] == table_value(4, 20)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 21 {
            assert(CRC32C_TABLES[4][21] == table_value(4, 21)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 22 {
            assert(CRC32C_TABLES[4][22] == table_value(4, 22)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 23 {
            assert(CRC32C_TABLES[4][23] == table_value(4, 23)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 24 {
            assert(CRC32C_TABLES[4][24] == table_value(4, 24)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 25 {
            assert(CRC32C_TABLES[4][25] == table_value(4, 25)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 26 {
            assert(CRC32C_TABLES[4][26] == table_value(4, 26)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 27 {
            assert(CRC32C_TABLES[4][27] == table_value(4, 27)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 28 {
            assert(CRC32C_TABLES[4][28] == table_value(4, 28)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 29 {
            assert(CRC32C_TABLES[4][29] == table_value(4, 29)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 30 {
            assert(CRC32C_TABLES[4][30] == table_value(4, 30)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else {
            assert(i == 31);
            assert(CRC32C_TABLES[4][31] == table_value(4, 31)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
    }
    proof fn table_4_chunk_2(i: int)
        requires 32 <= i < 48,
        ensures CRC32C_TABLES[4][i] == table_value(4, i),
    {
        if i == 32 {
            assert(CRC32C_TABLES[4][32] == table_value(4, 32)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 33 {
            assert(CRC32C_TABLES[4][33] == table_value(4, 33)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 34 {
            assert(CRC32C_TABLES[4][34] == table_value(4, 34)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 35 {
            assert(CRC32C_TABLES[4][35] == table_value(4, 35)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 36 {
            assert(CRC32C_TABLES[4][36] == table_value(4, 36)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 37 {
            assert(CRC32C_TABLES[4][37] == table_value(4, 37)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 38 {
            assert(CRC32C_TABLES[4][38] == table_value(4, 38)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 39 {
            assert(CRC32C_TABLES[4][39] == table_value(4, 39)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 40 {
            assert(CRC32C_TABLES[4][40] == table_value(4, 40)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 41 {
            assert(CRC32C_TABLES[4][41] == table_value(4, 41)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 42 {
            assert(CRC32C_TABLES[4][42] == table_value(4, 42)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 43 {
            assert(CRC32C_TABLES[4][43] == table_value(4, 43)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 44 {
            assert(CRC32C_TABLES[4][44] == table_value(4, 44)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 45 {
            assert(CRC32C_TABLES[4][45] == table_value(4, 45)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 46 {
            assert(CRC32C_TABLES[4][46] == table_value(4, 46)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else {
            assert(i == 47);
            assert(CRC32C_TABLES[4][47] == table_value(4, 47)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
    }
    proof fn table_4_chunk_3(i: int)
        requires 48 <= i < 64,
        ensures CRC32C_TABLES[4][i] == table_value(4, i),
    {
        if i == 48 {
            assert(CRC32C_TABLES[4][48] == table_value(4, 48)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 49 {
            assert(CRC32C_TABLES[4][49] == table_value(4, 49)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 50 {
            assert(CRC32C_TABLES[4][50] == table_value(4, 50)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 51 {
            assert(CRC32C_TABLES[4][51] == table_value(4, 51)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 52 {
            assert(CRC32C_TABLES[4][52] == table_value(4, 52)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 53 {
            assert(CRC32C_TABLES[4][53] == table_value(4, 53)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 54 {
            assert(CRC32C_TABLES[4][54] == table_value(4, 54)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 55 {
            assert(CRC32C_TABLES[4][55] == table_value(4, 55)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 56 {
            assert(CRC32C_TABLES[4][56] == table_value(4, 56)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 57 {
            assert(CRC32C_TABLES[4][57] == table_value(4, 57)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 58 {
            assert(CRC32C_TABLES[4][58] == table_value(4, 58)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 59 {
            assert(CRC32C_TABLES[4][59] == table_value(4, 59)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 60 {
            assert(CRC32C_TABLES[4][60] == table_value(4, 60)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 61 {
            assert(CRC32C_TABLES[4][61] == table_value(4, 61)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 62 {
            assert(CRC32C_TABLES[4][62] == table_value(4, 62)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else {
            assert(i == 63);
            assert(CRC32C_TABLES[4][63] == table_value(4, 63)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
    }
    proof fn table_4_chunk_4(i: int)
        requires 64 <= i < 80,
        ensures CRC32C_TABLES[4][i] == table_value(4, i),
    {
        if i == 64 {
            assert(CRC32C_TABLES[4][64] == table_value(4, 64)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 65 {
            assert(CRC32C_TABLES[4][65] == table_value(4, 65)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 66 {
            assert(CRC32C_TABLES[4][66] == table_value(4, 66)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 67 {
            assert(CRC32C_TABLES[4][67] == table_value(4, 67)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 68 {
            assert(CRC32C_TABLES[4][68] == table_value(4, 68)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 69 {
            assert(CRC32C_TABLES[4][69] == table_value(4, 69)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 70 {
            assert(CRC32C_TABLES[4][70] == table_value(4, 70)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 71 {
            assert(CRC32C_TABLES[4][71] == table_value(4, 71)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 72 {
            assert(CRC32C_TABLES[4][72] == table_value(4, 72)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 73 {
            assert(CRC32C_TABLES[4][73] == table_value(4, 73)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 74 {
            assert(CRC32C_TABLES[4][74] == table_value(4, 74)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 75 {
            assert(CRC32C_TABLES[4][75] == table_value(4, 75)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 76 {
            assert(CRC32C_TABLES[4][76] == table_value(4, 76)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 77 {
            assert(CRC32C_TABLES[4][77] == table_value(4, 77)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 78 {
            assert(CRC32C_TABLES[4][78] == table_value(4, 78)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else {
            assert(i == 79);
            assert(CRC32C_TABLES[4][79] == table_value(4, 79)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
    }
    proof fn table_4_chunk_5(i: int)
        requires 80 <= i < 96,
        ensures CRC32C_TABLES[4][i] == table_value(4, i),
    {
        if i == 80 {
            assert(CRC32C_TABLES[4][80] == table_value(4, 80)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 81 {
            assert(CRC32C_TABLES[4][81] == table_value(4, 81)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 82 {
            assert(CRC32C_TABLES[4][82] == table_value(4, 82)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 83 {
            assert(CRC32C_TABLES[4][83] == table_value(4, 83)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 84 {
            assert(CRC32C_TABLES[4][84] == table_value(4, 84)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 85 {
            assert(CRC32C_TABLES[4][85] == table_value(4, 85)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 86 {
            assert(CRC32C_TABLES[4][86] == table_value(4, 86)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 87 {
            assert(CRC32C_TABLES[4][87] == table_value(4, 87)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 88 {
            assert(CRC32C_TABLES[4][88] == table_value(4, 88)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 89 {
            assert(CRC32C_TABLES[4][89] == table_value(4, 89)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 90 {
            assert(CRC32C_TABLES[4][90] == table_value(4, 90)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 91 {
            assert(CRC32C_TABLES[4][91] == table_value(4, 91)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 92 {
            assert(CRC32C_TABLES[4][92] == table_value(4, 92)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 93 {
            assert(CRC32C_TABLES[4][93] == table_value(4, 93)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 94 {
            assert(CRC32C_TABLES[4][94] == table_value(4, 94)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else {
            assert(i == 95);
            assert(CRC32C_TABLES[4][95] == table_value(4, 95)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
    }
    proof fn table_4_chunk_6(i: int)
        requires 96 <= i < 112,
        ensures CRC32C_TABLES[4][i] == table_value(4, i),
    {
        if i == 96 {
            assert(CRC32C_TABLES[4][96] == table_value(4, 96)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 97 {
            assert(CRC32C_TABLES[4][97] == table_value(4, 97)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 98 {
            assert(CRC32C_TABLES[4][98] == table_value(4, 98)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 99 {
            assert(CRC32C_TABLES[4][99] == table_value(4, 99)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 100 {
            assert(CRC32C_TABLES[4][100] == table_value(4, 100)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 101 {
            assert(CRC32C_TABLES[4][101] == table_value(4, 101)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 102 {
            assert(CRC32C_TABLES[4][102] == table_value(4, 102)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 103 {
            assert(CRC32C_TABLES[4][103] == table_value(4, 103)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 104 {
            assert(CRC32C_TABLES[4][104] == table_value(4, 104)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 105 {
            assert(CRC32C_TABLES[4][105] == table_value(4, 105)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 106 {
            assert(CRC32C_TABLES[4][106] == table_value(4, 106)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 107 {
            assert(CRC32C_TABLES[4][107] == table_value(4, 107)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 108 {
            assert(CRC32C_TABLES[4][108] == table_value(4, 108)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 109 {
            assert(CRC32C_TABLES[4][109] == table_value(4, 109)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 110 {
            assert(CRC32C_TABLES[4][110] == table_value(4, 110)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else {
            assert(i == 111);
            assert(CRC32C_TABLES[4][111] == table_value(4, 111)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
    }
    proof fn table_4_chunk_7(i: int)
        requires 112 <= i < 128,
        ensures CRC32C_TABLES[4][i] == table_value(4, i),
    {
        if i == 112 {
            assert(CRC32C_TABLES[4][112] == table_value(4, 112)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 113 {
            assert(CRC32C_TABLES[4][113] == table_value(4, 113)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 114 {
            assert(CRC32C_TABLES[4][114] == table_value(4, 114)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 115 {
            assert(CRC32C_TABLES[4][115] == table_value(4, 115)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 116 {
            assert(CRC32C_TABLES[4][116] == table_value(4, 116)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 117 {
            assert(CRC32C_TABLES[4][117] == table_value(4, 117)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 118 {
            assert(CRC32C_TABLES[4][118] == table_value(4, 118)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 119 {
            assert(CRC32C_TABLES[4][119] == table_value(4, 119)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 120 {
            assert(CRC32C_TABLES[4][120] == table_value(4, 120)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 121 {
            assert(CRC32C_TABLES[4][121] == table_value(4, 121)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 122 {
            assert(CRC32C_TABLES[4][122] == table_value(4, 122)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 123 {
            assert(CRC32C_TABLES[4][123] == table_value(4, 123)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 124 {
            assert(CRC32C_TABLES[4][124] == table_value(4, 124)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 125 {
            assert(CRC32C_TABLES[4][125] == table_value(4, 125)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 126 {
            assert(CRC32C_TABLES[4][126] == table_value(4, 126)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else {
            assert(i == 127);
            assert(CRC32C_TABLES[4][127] == table_value(4, 127)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
    }
    proof fn table_4_chunk_8(i: int)
        requires 128 <= i < 144,
        ensures CRC32C_TABLES[4][i] == table_value(4, i),
    {
        if i == 128 {
            assert(CRC32C_TABLES[4][128] == table_value(4, 128)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 129 {
            assert(CRC32C_TABLES[4][129] == table_value(4, 129)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 130 {
            assert(CRC32C_TABLES[4][130] == table_value(4, 130)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 131 {
            assert(CRC32C_TABLES[4][131] == table_value(4, 131)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 132 {
            assert(CRC32C_TABLES[4][132] == table_value(4, 132)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 133 {
            assert(CRC32C_TABLES[4][133] == table_value(4, 133)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 134 {
            assert(CRC32C_TABLES[4][134] == table_value(4, 134)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 135 {
            assert(CRC32C_TABLES[4][135] == table_value(4, 135)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 136 {
            assert(CRC32C_TABLES[4][136] == table_value(4, 136)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 137 {
            assert(CRC32C_TABLES[4][137] == table_value(4, 137)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 138 {
            assert(CRC32C_TABLES[4][138] == table_value(4, 138)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 139 {
            assert(CRC32C_TABLES[4][139] == table_value(4, 139)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 140 {
            assert(CRC32C_TABLES[4][140] == table_value(4, 140)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 141 {
            assert(CRC32C_TABLES[4][141] == table_value(4, 141)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 142 {
            assert(CRC32C_TABLES[4][142] == table_value(4, 142)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else {
            assert(i == 143);
            assert(CRC32C_TABLES[4][143] == table_value(4, 143)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
    }
    proof fn table_4_chunk_9(i: int)
        requires 144 <= i < 160,
        ensures CRC32C_TABLES[4][i] == table_value(4, i),
    {
        if i == 144 {
            assert(CRC32C_TABLES[4][144] == table_value(4, 144)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 145 {
            assert(CRC32C_TABLES[4][145] == table_value(4, 145)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 146 {
            assert(CRC32C_TABLES[4][146] == table_value(4, 146)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 147 {
            assert(CRC32C_TABLES[4][147] == table_value(4, 147)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 148 {
            assert(CRC32C_TABLES[4][148] == table_value(4, 148)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 149 {
            assert(CRC32C_TABLES[4][149] == table_value(4, 149)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 150 {
            assert(CRC32C_TABLES[4][150] == table_value(4, 150)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 151 {
            assert(CRC32C_TABLES[4][151] == table_value(4, 151)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 152 {
            assert(CRC32C_TABLES[4][152] == table_value(4, 152)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 153 {
            assert(CRC32C_TABLES[4][153] == table_value(4, 153)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 154 {
            assert(CRC32C_TABLES[4][154] == table_value(4, 154)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 155 {
            assert(CRC32C_TABLES[4][155] == table_value(4, 155)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 156 {
            assert(CRC32C_TABLES[4][156] == table_value(4, 156)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 157 {
            assert(CRC32C_TABLES[4][157] == table_value(4, 157)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 158 {
            assert(CRC32C_TABLES[4][158] == table_value(4, 158)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else {
            assert(i == 159);
            assert(CRC32C_TABLES[4][159] == table_value(4, 159)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
    }
    proof fn table_4_chunk_10(i: int)
        requires 160 <= i < 176,
        ensures CRC32C_TABLES[4][i] == table_value(4, i),
    {
        if i == 160 {
            assert(CRC32C_TABLES[4][160] == table_value(4, 160)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 161 {
            assert(CRC32C_TABLES[4][161] == table_value(4, 161)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 162 {
            assert(CRC32C_TABLES[4][162] == table_value(4, 162)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 163 {
            assert(CRC32C_TABLES[4][163] == table_value(4, 163)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 164 {
            assert(CRC32C_TABLES[4][164] == table_value(4, 164)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 165 {
            assert(CRC32C_TABLES[4][165] == table_value(4, 165)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 166 {
            assert(CRC32C_TABLES[4][166] == table_value(4, 166)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 167 {
            assert(CRC32C_TABLES[4][167] == table_value(4, 167)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 168 {
            assert(CRC32C_TABLES[4][168] == table_value(4, 168)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 169 {
            assert(CRC32C_TABLES[4][169] == table_value(4, 169)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 170 {
            assert(CRC32C_TABLES[4][170] == table_value(4, 170)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 171 {
            assert(CRC32C_TABLES[4][171] == table_value(4, 171)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 172 {
            assert(CRC32C_TABLES[4][172] == table_value(4, 172)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 173 {
            assert(CRC32C_TABLES[4][173] == table_value(4, 173)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 174 {
            assert(CRC32C_TABLES[4][174] == table_value(4, 174)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else {
            assert(i == 175);
            assert(CRC32C_TABLES[4][175] == table_value(4, 175)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
    }
    proof fn table_4_chunk_11(i: int)
        requires 176 <= i < 192,
        ensures CRC32C_TABLES[4][i] == table_value(4, i),
    {
        if i == 176 {
            assert(CRC32C_TABLES[4][176] == table_value(4, 176)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 177 {
            assert(CRC32C_TABLES[4][177] == table_value(4, 177)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 178 {
            assert(CRC32C_TABLES[4][178] == table_value(4, 178)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 179 {
            assert(CRC32C_TABLES[4][179] == table_value(4, 179)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 180 {
            assert(CRC32C_TABLES[4][180] == table_value(4, 180)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 181 {
            assert(CRC32C_TABLES[4][181] == table_value(4, 181)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 182 {
            assert(CRC32C_TABLES[4][182] == table_value(4, 182)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 183 {
            assert(CRC32C_TABLES[4][183] == table_value(4, 183)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 184 {
            assert(CRC32C_TABLES[4][184] == table_value(4, 184)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 185 {
            assert(CRC32C_TABLES[4][185] == table_value(4, 185)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 186 {
            assert(CRC32C_TABLES[4][186] == table_value(4, 186)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 187 {
            assert(CRC32C_TABLES[4][187] == table_value(4, 187)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 188 {
            assert(CRC32C_TABLES[4][188] == table_value(4, 188)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 189 {
            assert(CRC32C_TABLES[4][189] == table_value(4, 189)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 190 {
            assert(CRC32C_TABLES[4][190] == table_value(4, 190)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else {
            assert(i == 191);
            assert(CRC32C_TABLES[4][191] == table_value(4, 191)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
    }
    proof fn table_4_chunk_12(i: int)
        requires 192 <= i < 208,
        ensures CRC32C_TABLES[4][i] == table_value(4, i),
    {
        if i == 192 {
            assert(CRC32C_TABLES[4][192] == table_value(4, 192)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 193 {
            assert(CRC32C_TABLES[4][193] == table_value(4, 193)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 194 {
            assert(CRC32C_TABLES[4][194] == table_value(4, 194)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 195 {
            assert(CRC32C_TABLES[4][195] == table_value(4, 195)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 196 {
            assert(CRC32C_TABLES[4][196] == table_value(4, 196)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 197 {
            assert(CRC32C_TABLES[4][197] == table_value(4, 197)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 198 {
            assert(CRC32C_TABLES[4][198] == table_value(4, 198)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 199 {
            assert(CRC32C_TABLES[4][199] == table_value(4, 199)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 200 {
            assert(CRC32C_TABLES[4][200] == table_value(4, 200)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 201 {
            assert(CRC32C_TABLES[4][201] == table_value(4, 201)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 202 {
            assert(CRC32C_TABLES[4][202] == table_value(4, 202)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 203 {
            assert(CRC32C_TABLES[4][203] == table_value(4, 203)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 204 {
            assert(CRC32C_TABLES[4][204] == table_value(4, 204)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 205 {
            assert(CRC32C_TABLES[4][205] == table_value(4, 205)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 206 {
            assert(CRC32C_TABLES[4][206] == table_value(4, 206)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else {
            assert(i == 207);
            assert(CRC32C_TABLES[4][207] == table_value(4, 207)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
    }
    proof fn table_4_chunk_13(i: int)
        requires 208 <= i < 224,
        ensures CRC32C_TABLES[4][i] == table_value(4, i),
    {
        if i == 208 {
            assert(CRC32C_TABLES[4][208] == table_value(4, 208)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 209 {
            assert(CRC32C_TABLES[4][209] == table_value(4, 209)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 210 {
            assert(CRC32C_TABLES[4][210] == table_value(4, 210)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 211 {
            assert(CRC32C_TABLES[4][211] == table_value(4, 211)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 212 {
            assert(CRC32C_TABLES[4][212] == table_value(4, 212)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 213 {
            assert(CRC32C_TABLES[4][213] == table_value(4, 213)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 214 {
            assert(CRC32C_TABLES[4][214] == table_value(4, 214)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 215 {
            assert(CRC32C_TABLES[4][215] == table_value(4, 215)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 216 {
            assert(CRC32C_TABLES[4][216] == table_value(4, 216)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 217 {
            assert(CRC32C_TABLES[4][217] == table_value(4, 217)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 218 {
            assert(CRC32C_TABLES[4][218] == table_value(4, 218)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 219 {
            assert(CRC32C_TABLES[4][219] == table_value(4, 219)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 220 {
            assert(CRC32C_TABLES[4][220] == table_value(4, 220)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 221 {
            assert(CRC32C_TABLES[4][221] == table_value(4, 221)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 222 {
            assert(CRC32C_TABLES[4][222] == table_value(4, 222)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else {
            assert(i == 223);
            assert(CRC32C_TABLES[4][223] == table_value(4, 223)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
    }
    proof fn table_4_chunk_14(i: int)
        requires 224 <= i < 240,
        ensures CRC32C_TABLES[4][i] == table_value(4, i),
    {
        if i == 224 {
            assert(CRC32C_TABLES[4][224] == table_value(4, 224)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 225 {
            assert(CRC32C_TABLES[4][225] == table_value(4, 225)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 226 {
            assert(CRC32C_TABLES[4][226] == table_value(4, 226)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 227 {
            assert(CRC32C_TABLES[4][227] == table_value(4, 227)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 228 {
            assert(CRC32C_TABLES[4][228] == table_value(4, 228)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 229 {
            assert(CRC32C_TABLES[4][229] == table_value(4, 229)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 230 {
            assert(CRC32C_TABLES[4][230] == table_value(4, 230)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 231 {
            assert(CRC32C_TABLES[4][231] == table_value(4, 231)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 232 {
            assert(CRC32C_TABLES[4][232] == table_value(4, 232)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 233 {
            assert(CRC32C_TABLES[4][233] == table_value(4, 233)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 234 {
            assert(CRC32C_TABLES[4][234] == table_value(4, 234)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 235 {
            assert(CRC32C_TABLES[4][235] == table_value(4, 235)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 236 {
            assert(CRC32C_TABLES[4][236] == table_value(4, 236)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 237 {
            assert(CRC32C_TABLES[4][237] == table_value(4, 237)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 238 {
            assert(CRC32C_TABLES[4][238] == table_value(4, 238)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else {
            assert(i == 239);
            assert(CRC32C_TABLES[4][239] == table_value(4, 239)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
    }
    proof fn table_4_chunk_15(i: int)
        requires 240 <= i < 256,
        ensures CRC32C_TABLES[4][i] == table_value(4, i),
    {
        if i == 240 {
            assert(CRC32C_TABLES[4][240] == table_value(4, 240)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 241 {
            assert(CRC32C_TABLES[4][241] == table_value(4, 241)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 242 {
            assert(CRC32C_TABLES[4][242] == table_value(4, 242)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 243 {
            assert(CRC32C_TABLES[4][243] == table_value(4, 243)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 244 {
            assert(CRC32C_TABLES[4][244] == table_value(4, 244)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 245 {
            assert(CRC32C_TABLES[4][245] == table_value(4, 245)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 246 {
            assert(CRC32C_TABLES[4][246] == table_value(4, 246)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 247 {
            assert(CRC32C_TABLES[4][247] == table_value(4, 247)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 248 {
            assert(CRC32C_TABLES[4][248] == table_value(4, 248)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 249 {
            assert(CRC32C_TABLES[4][249] == table_value(4, 249)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 250 {
            assert(CRC32C_TABLES[4][250] == table_value(4, 250)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 251 {
            assert(CRC32C_TABLES[4][251] == table_value(4, 251)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 252 {
            assert(CRC32C_TABLES[4][252] == table_value(4, 252)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 253 {
            assert(CRC32C_TABLES[4][253] == table_value(4, 253)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else if i == 254 {
            assert(CRC32C_TABLES[4][254] == table_value(4, 254)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
        else {
            assert(i == 255);
            assert(CRC32C_TABLES[4][255] == table_value(4, 255)) by (compute_only);
            assert(CRC32C_TABLES[4][i] == table_value(4, i));
        }
    }

    proof fn table_5_chunk_0(i: int)
        requires 0 <= i < 16,
        ensures CRC32C_TABLES[5][i] == table_value(5, i),
    {
        if i == 0 {
            assert(CRC32C_TABLES[5][0] == table_value(5, 0)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 1 {
            assert(CRC32C_TABLES[5][1] == table_value(5, 1)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 2 {
            assert(CRC32C_TABLES[5][2] == table_value(5, 2)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 3 {
            assert(CRC32C_TABLES[5][3] == table_value(5, 3)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 4 {
            assert(CRC32C_TABLES[5][4] == table_value(5, 4)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 5 {
            assert(CRC32C_TABLES[5][5] == table_value(5, 5)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 6 {
            assert(CRC32C_TABLES[5][6] == table_value(5, 6)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 7 {
            assert(CRC32C_TABLES[5][7] == table_value(5, 7)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 8 {
            assert(CRC32C_TABLES[5][8] == table_value(5, 8)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 9 {
            assert(CRC32C_TABLES[5][9] == table_value(5, 9)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 10 {
            assert(CRC32C_TABLES[5][10] == table_value(5, 10)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 11 {
            assert(CRC32C_TABLES[5][11] == table_value(5, 11)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 12 {
            assert(CRC32C_TABLES[5][12] == table_value(5, 12)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 13 {
            assert(CRC32C_TABLES[5][13] == table_value(5, 13)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 14 {
            assert(CRC32C_TABLES[5][14] == table_value(5, 14)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else {
            assert(i == 15);
            assert(CRC32C_TABLES[5][15] == table_value(5, 15)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
    }
    proof fn table_5_chunk_1(i: int)
        requires 16 <= i < 32,
        ensures CRC32C_TABLES[5][i] == table_value(5, i),
    {
        if i == 16 {
            assert(CRC32C_TABLES[5][16] == table_value(5, 16)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 17 {
            assert(CRC32C_TABLES[5][17] == table_value(5, 17)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 18 {
            assert(CRC32C_TABLES[5][18] == table_value(5, 18)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 19 {
            assert(CRC32C_TABLES[5][19] == table_value(5, 19)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 20 {
            assert(CRC32C_TABLES[5][20] == table_value(5, 20)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 21 {
            assert(CRC32C_TABLES[5][21] == table_value(5, 21)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 22 {
            assert(CRC32C_TABLES[5][22] == table_value(5, 22)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 23 {
            assert(CRC32C_TABLES[5][23] == table_value(5, 23)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 24 {
            assert(CRC32C_TABLES[5][24] == table_value(5, 24)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 25 {
            assert(CRC32C_TABLES[5][25] == table_value(5, 25)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 26 {
            assert(CRC32C_TABLES[5][26] == table_value(5, 26)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 27 {
            assert(CRC32C_TABLES[5][27] == table_value(5, 27)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 28 {
            assert(CRC32C_TABLES[5][28] == table_value(5, 28)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 29 {
            assert(CRC32C_TABLES[5][29] == table_value(5, 29)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 30 {
            assert(CRC32C_TABLES[5][30] == table_value(5, 30)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else {
            assert(i == 31);
            assert(CRC32C_TABLES[5][31] == table_value(5, 31)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
    }
    proof fn table_5_chunk_2(i: int)
        requires 32 <= i < 48,
        ensures CRC32C_TABLES[5][i] == table_value(5, i),
    {
        if i == 32 {
            assert(CRC32C_TABLES[5][32] == table_value(5, 32)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 33 {
            assert(CRC32C_TABLES[5][33] == table_value(5, 33)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 34 {
            assert(CRC32C_TABLES[5][34] == table_value(5, 34)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 35 {
            assert(CRC32C_TABLES[5][35] == table_value(5, 35)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 36 {
            assert(CRC32C_TABLES[5][36] == table_value(5, 36)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 37 {
            assert(CRC32C_TABLES[5][37] == table_value(5, 37)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 38 {
            assert(CRC32C_TABLES[5][38] == table_value(5, 38)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 39 {
            assert(CRC32C_TABLES[5][39] == table_value(5, 39)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 40 {
            assert(CRC32C_TABLES[5][40] == table_value(5, 40)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 41 {
            assert(CRC32C_TABLES[5][41] == table_value(5, 41)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 42 {
            assert(CRC32C_TABLES[5][42] == table_value(5, 42)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 43 {
            assert(CRC32C_TABLES[5][43] == table_value(5, 43)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 44 {
            assert(CRC32C_TABLES[5][44] == table_value(5, 44)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 45 {
            assert(CRC32C_TABLES[5][45] == table_value(5, 45)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 46 {
            assert(CRC32C_TABLES[5][46] == table_value(5, 46)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else {
            assert(i == 47);
            assert(CRC32C_TABLES[5][47] == table_value(5, 47)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
    }
    proof fn table_5_chunk_3(i: int)
        requires 48 <= i < 64,
        ensures CRC32C_TABLES[5][i] == table_value(5, i),
    {
        if i == 48 {
            assert(CRC32C_TABLES[5][48] == table_value(5, 48)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 49 {
            assert(CRC32C_TABLES[5][49] == table_value(5, 49)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 50 {
            assert(CRC32C_TABLES[5][50] == table_value(5, 50)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 51 {
            assert(CRC32C_TABLES[5][51] == table_value(5, 51)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 52 {
            assert(CRC32C_TABLES[5][52] == table_value(5, 52)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 53 {
            assert(CRC32C_TABLES[5][53] == table_value(5, 53)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 54 {
            assert(CRC32C_TABLES[5][54] == table_value(5, 54)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 55 {
            assert(CRC32C_TABLES[5][55] == table_value(5, 55)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 56 {
            assert(CRC32C_TABLES[5][56] == table_value(5, 56)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 57 {
            assert(CRC32C_TABLES[5][57] == table_value(5, 57)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 58 {
            assert(CRC32C_TABLES[5][58] == table_value(5, 58)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 59 {
            assert(CRC32C_TABLES[5][59] == table_value(5, 59)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 60 {
            assert(CRC32C_TABLES[5][60] == table_value(5, 60)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 61 {
            assert(CRC32C_TABLES[5][61] == table_value(5, 61)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 62 {
            assert(CRC32C_TABLES[5][62] == table_value(5, 62)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else {
            assert(i == 63);
            assert(CRC32C_TABLES[5][63] == table_value(5, 63)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
    }
    proof fn table_5_chunk_4(i: int)
        requires 64 <= i < 80,
        ensures CRC32C_TABLES[5][i] == table_value(5, i),
    {
        if i == 64 {
            assert(CRC32C_TABLES[5][64] == table_value(5, 64)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 65 {
            assert(CRC32C_TABLES[5][65] == table_value(5, 65)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 66 {
            assert(CRC32C_TABLES[5][66] == table_value(5, 66)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 67 {
            assert(CRC32C_TABLES[5][67] == table_value(5, 67)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 68 {
            assert(CRC32C_TABLES[5][68] == table_value(5, 68)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 69 {
            assert(CRC32C_TABLES[5][69] == table_value(5, 69)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 70 {
            assert(CRC32C_TABLES[5][70] == table_value(5, 70)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 71 {
            assert(CRC32C_TABLES[5][71] == table_value(5, 71)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 72 {
            assert(CRC32C_TABLES[5][72] == table_value(5, 72)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 73 {
            assert(CRC32C_TABLES[5][73] == table_value(5, 73)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 74 {
            assert(CRC32C_TABLES[5][74] == table_value(5, 74)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 75 {
            assert(CRC32C_TABLES[5][75] == table_value(5, 75)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 76 {
            assert(CRC32C_TABLES[5][76] == table_value(5, 76)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 77 {
            assert(CRC32C_TABLES[5][77] == table_value(5, 77)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 78 {
            assert(CRC32C_TABLES[5][78] == table_value(5, 78)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else {
            assert(i == 79);
            assert(CRC32C_TABLES[5][79] == table_value(5, 79)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
    }
    proof fn table_5_chunk_5(i: int)
        requires 80 <= i < 96,
        ensures CRC32C_TABLES[5][i] == table_value(5, i),
    {
        if i == 80 {
            assert(CRC32C_TABLES[5][80] == table_value(5, 80)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 81 {
            assert(CRC32C_TABLES[5][81] == table_value(5, 81)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 82 {
            assert(CRC32C_TABLES[5][82] == table_value(5, 82)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 83 {
            assert(CRC32C_TABLES[5][83] == table_value(5, 83)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 84 {
            assert(CRC32C_TABLES[5][84] == table_value(5, 84)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 85 {
            assert(CRC32C_TABLES[5][85] == table_value(5, 85)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 86 {
            assert(CRC32C_TABLES[5][86] == table_value(5, 86)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 87 {
            assert(CRC32C_TABLES[5][87] == table_value(5, 87)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 88 {
            assert(CRC32C_TABLES[5][88] == table_value(5, 88)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 89 {
            assert(CRC32C_TABLES[5][89] == table_value(5, 89)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 90 {
            assert(CRC32C_TABLES[5][90] == table_value(5, 90)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 91 {
            assert(CRC32C_TABLES[5][91] == table_value(5, 91)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 92 {
            assert(CRC32C_TABLES[5][92] == table_value(5, 92)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 93 {
            assert(CRC32C_TABLES[5][93] == table_value(5, 93)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 94 {
            assert(CRC32C_TABLES[5][94] == table_value(5, 94)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else {
            assert(i == 95);
            assert(CRC32C_TABLES[5][95] == table_value(5, 95)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
    }
    proof fn table_5_chunk_6(i: int)
        requires 96 <= i < 112,
        ensures CRC32C_TABLES[5][i] == table_value(5, i),
    {
        if i == 96 {
            assert(CRC32C_TABLES[5][96] == table_value(5, 96)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 97 {
            assert(CRC32C_TABLES[5][97] == table_value(5, 97)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 98 {
            assert(CRC32C_TABLES[5][98] == table_value(5, 98)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 99 {
            assert(CRC32C_TABLES[5][99] == table_value(5, 99)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 100 {
            assert(CRC32C_TABLES[5][100] == table_value(5, 100)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 101 {
            assert(CRC32C_TABLES[5][101] == table_value(5, 101)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 102 {
            assert(CRC32C_TABLES[5][102] == table_value(5, 102)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 103 {
            assert(CRC32C_TABLES[5][103] == table_value(5, 103)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 104 {
            assert(CRC32C_TABLES[5][104] == table_value(5, 104)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 105 {
            assert(CRC32C_TABLES[5][105] == table_value(5, 105)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 106 {
            assert(CRC32C_TABLES[5][106] == table_value(5, 106)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 107 {
            assert(CRC32C_TABLES[5][107] == table_value(5, 107)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 108 {
            assert(CRC32C_TABLES[5][108] == table_value(5, 108)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 109 {
            assert(CRC32C_TABLES[5][109] == table_value(5, 109)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 110 {
            assert(CRC32C_TABLES[5][110] == table_value(5, 110)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else {
            assert(i == 111);
            assert(CRC32C_TABLES[5][111] == table_value(5, 111)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
    }
    proof fn table_5_chunk_7(i: int)
        requires 112 <= i < 128,
        ensures CRC32C_TABLES[5][i] == table_value(5, i),
    {
        if i == 112 {
            assert(CRC32C_TABLES[5][112] == table_value(5, 112)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 113 {
            assert(CRC32C_TABLES[5][113] == table_value(5, 113)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 114 {
            assert(CRC32C_TABLES[5][114] == table_value(5, 114)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 115 {
            assert(CRC32C_TABLES[5][115] == table_value(5, 115)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 116 {
            assert(CRC32C_TABLES[5][116] == table_value(5, 116)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 117 {
            assert(CRC32C_TABLES[5][117] == table_value(5, 117)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 118 {
            assert(CRC32C_TABLES[5][118] == table_value(5, 118)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 119 {
            assert(CRC32C_TABLES[5][119] == table_value(5, 119)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 120 {
            assert(CRC32C_TABLES[5][120] == table_value(5, 120)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 121 {
            assert(CRC32C_TABLES[5][121] == table_value(5, 121)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 122 {
            assert(CRC32C_TABLES[5][122] == table_value(5, 122)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 123 {
            assert(CRC32C_TABLES[5][123] == table_value(5, 123)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 124 {
            assert(CRC32C_TABLES[5][124] == table_value(5, 124)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 125 {
            assert(CRC32C_TABLES[5][125] == table_value(5, 125)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 126 {
            assert(CRC32C_TABLES[5][126] == table_value(5, 126)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else {
            assert(i == 127);
            assert(CRC32C_TABLES[5][127] == table_value(5, 127)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
    }
    proof fn table_5_chunk_8(i: int)
        requires 128 <= i < 144,
        ensures CRC32C_TABLES[5][i] == table_value(5, i),
    {
        if i == 128 {
            assert(CRC32C_TABLES[5][128] == table_value(5, 128)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 129 {
            assert(CRC32C_TABLES[5][129] == table_value(5, 129)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 130 {
            assert(CRC32C_TABLES[5][130] == table_value(5, 130)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 131 {
            assert(CRC32C_TABLES[5][131] == table_value(5, 131)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 132 {
            assert(CRC32C_TABLES[5][132] == table_value(5, 132)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 133 {
            assert(CRC32C_TABLES[5][133] == table_value(5, 133)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 134 {
            assert(CRC32C_TABLES[5][134] == table_value(5, 134)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 135 {
            assert(CRC32C_TABLES[5][135] == table_value(5, 135)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 136 {
            assert(CRC32C_TABLES[5][136] == table_value(5, 136)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 137 {
            assert(CRC32C_TABLES[5][137] == table_value(5, 137)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 138 {
            assert(CRC32C_TABLES[5][138] == table_value(5, 138)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 139 {
            assert(CRC32C_TABLES[5][139] == table_value(5, 139)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 140 {
            assert(CRC32C_TABLES[5][140] == table_value(5, 140)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 141 {
            assert(CRC32C_TABLES[5][141] == table_value(5, 141)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 142 {
            assert(CRC32C_TABLES[5][142] == table_value(5, 142)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else {
            assert(i == 143);
            assert(CRC32C_TABLES[5][143] == table_value(5, 143)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
    }
    proof fn table_5_chunk_9(i: int)
        requires 144 <= i < 160,
        ensures CRC32C_TABLES[5][i] == table_value(5, i),
    {
        if i == 144 {
            assert(CRC32C_TABLES[5][144] == table_value(5, 144)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 145 {
            assert(CRC32C_TABLES[5][145] == table_value(5, 145)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 146 {
            assert(CRC32C_TABLES[5][146] == table_value(5, 146)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 147 {
            assert(CRC32C_TABLES[5][147] == table_value(5, 147)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 148 {
            assert(CRC32C_TABLES[5][148] == table_value(5, 148)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 149 {
            assert(CRC32C_TABLES[5][149] == table_value(5, 149)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 150 {
            assert(CRC32C_TABLES[5][150] == table_value(5, 150)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 151 {
            assert(CRC32C_TABLES[5][151] == table_value(5, 151)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 152 {
            assert(CRC32C_TABLES[5][152] == table_value(5, 152)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 153 {
            assert(CRC32C_TABLES[5][153] == table_value(5, 153)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 154 {
            assert(CRC32C_TABLES[5][154] == table_value(5, 154)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 155 {
            assert(CRC32C_TABLES[5][155] == table_value(5, 155)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 156 {
            assert(CRC32C_TABLES[5][156] == table_value(5, 156)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 157 {
            assert(CRC32C_TABLES[5][157] == table_value(5, 157)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 158 {
            assert(CRC32C_TABLES[5][158] == table_value(5, 158)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else {
            assert(i == 159);
            assert(CRC32C_TABLES[5][159] == table_value(5, 159)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
    }
    proof fn table_5_chunk_10(i: int)
        requires 160 <= i < 176,
        ensures CRC32C_TABLES[5][i] == table_value(5, i),
    {
        if i == 160 {
            assert(CRC32C_TABLES[5][160] == table_value(5, 160)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 161 {
            assert(CRC32C_TABLES[5][161] == table_value(5, 161)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 162 {
            assert(CRC32C_TABLES[5][162] == table_value(5, 162)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 163 {
            assert(CRC32C_TABLES[5][163] == table_value(5, 163)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 164 {
            assert(CRC32C_TABLES[5][164] == table_value(5, 164)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 165 {
            assert(CRC32C_TABLES[5][165] == table_value(5, 165)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 166 {
            assert(CRC32C_TABLES[5][166] == table_value(5, 166)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 167 {
            assert(CRC32C_TABLES[5][167] == table_value(5, 167)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 168 {
            assert(CRC32C_TABLES[5][168] == table_value(5, 168)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 169 {
            assert(CRC32C_TABLES[5][169] == table_value(5, 169)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 170 {
            assert(CRC32C_TABLES[5][170] == table_value(5, 170)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 171 {
            assert(CRC32C_TABLES[5][171] == table_value(5, 171)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 172 {
            assert(CRC32C_TABLES[5][172] == table_value(5, 172)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 173 {
            assert(CRC32C_TABLES[5][173] == table_value(5, 173)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 174 {
            assert(CRC32C_TABLES[5][174] == table_value(5, 174)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else {
            assert(i == 175);
            assert(CRC32C_TABLES[5][175] == table_value(5, 175)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
    }
    proof fn table_5_chunk_11(i: int)
        requires 176 <= i < 192,
        ensures CRC32C_TABLES[5][i] == table_value(5, i),
    {
        if i == 176 {
            assert(CRC32C_TABLES[5][176] == table_value(5, 176)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 177 {
            assert(CRC32C_TABLES[5][177] == table_value(5, 177)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 178 {
            assert(CRC32C_TABLES[5][178] == table_value(5, 178)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 179 {
            assert(CRC32C_TABLES[5][179] == table_value(5, 179)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 180 {
            assert(CRC32C_TABLES[5][180] == table_value(5, 180)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 181 {
            assert(CRC32C_TABLES[5][181] == table_value(5, 181)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 182 {
            assert(CRC32C_TABLES[5][182] == table_value(5, 182)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 183 {
            assert(CRC32C_TABLES[5][183] == table_value(5, 183)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 184 {
            assert(CRC32C_TABLES[5][184] == table_value(5, 184)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 185 {
            assert(CRC32C_TABLES[5][185] == table_value(5, 185)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 186 {
            assert(CRC32C_TABLES[5][186] == table_value(5, 186)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 187 {
            assert(CRC32C_TABLES[5][187] == table_value(5, 187)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 188 {
            assert(CRC32C_TABLES[5][188] == table_value(5, 188)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 189 {
            assert(CRC32C_TABLES[5][189] == table_value(5, 189)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 190 {
            assert(CRC32C_TABLES[5][190] == table_value(5, 190)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else {
            assert(i == 191);
            assert(CRC32C_TABLES[5][191] == table_value(5, 191)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
    }
    proof fn table_5_chunk_12(i: int)
        requires 192 <= i < 208,
        ensures CRC32C_TABLES[5][i] == table_value(5, i),
    {
        if i == 192 {
            assert(CRC32C_TABLES[5][192] == table_value(5, 192)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 193 {
            assert(CRC32C_TABLES[5][193] == table_value(5, 193)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 194 {
            assert(CRC32C_TABLES[5][194] == table_value(5, 194)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 195 {
            assert(CRC32C_TABLES[5][195] == table_value(5, 195)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 196 {
            assert(CRC32C_TABLES[5][196] == table_value(5, 196)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 197 {
            assert(CRC32C_TABLES[5][197] == table_value(5, 197)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 198 {
            assert(CRC32C_TABLES[5][198] == table_value(5, 198)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 199 {
            assert(CRC32C_TABLES[5][199] == table_value(5, 199)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 200 {
            assert(CRC32C_TABLES[5][200] == table_value(5, 200)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 201 {
            assert(CRC32C_TABLES[5][201] == table_value(5, 201)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 202 {
            assert(CRC32C_TABLES[5][202] == table_value(5, 202)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 203 {
            assert(CRC32C_TABLES[5][203] == table_value(5, 203)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 204 {
            assert(CRC32C_TABLES[5][204] == table_value(5, 204)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 205 {
            assert(CRC32C_TABLES[5][205] == table_value(5, 205)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 206 {
            assert(CRC32C_TABLES[5][206] == table_value(5, 206)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else {
            assert(i == 207);
            assert(CRC32C_TABLES[5][207] == table_value(5, 207)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
    }
    proof fn table_5_chunk_13(i: int)
        requires 208 <= i < 224,
        ensures CRC32C_TABLES[5][i] == table_value(5, i),
    {
        if i == 208 {
            assert(CRC32C_TABLES[5][208] == table_value(5, 208)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 209 {
            assert(CRC32C_TABLES[5][209] == table_value(5, 209)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 210 {
            assert(CRC32C_TABLES[5][210] == table_value(5, 210)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 211 {
            assert(CRC32C_TABLES[5][211] == table_value(5, 211)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 212 {
            assert(CRC32C_TABLES[5][212] == table_value(5, 212)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 213 {
            assert(CRC32C_TABLES[5][213] == table_value(5, 213)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 214 {
            assert(CRC32C_TABLES[5][214] == table_value(5, 214)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 215 {
            assert(CRC32C_TABLES[5][215] == table_value(5, 215)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 216 {
            assert(CRC32C_TABLES[5][216] == table_value(5, 216)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 217 {
            assert(CRC32C_TABLES[5][217] == table_value(5, 217)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 218 {
            assert(CRC32C_TABLES[5][218] == table_value(5, 218)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 219 {
            assert(CRC32C_TABLES[5][219] == table_value(5, 219)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 220 {
            assert(CRC32C_TABLES[5][220] == table_value(5, 220)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 221 {
            assert(CRC32C_TABLES[5][221] == table_value(5, 221)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 222 {
            assert(CRC32C_TABLES[5][222] == table_value(5, 222)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else {
            assert(i == 223);
            assert(CRC32C_TABLES[5][223] == table_value(5, 223)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
    }
    proof fn table_5_chunk_14(i: int)
        requires 224 <= i < 240,
        ensures CRC32C_TABLES[5][i] == table_value(5, i),
    {
        if i == 224 {
            assert(CRC32C_TABLES[5][224] == table_value(5, 224)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 225 {
            assert(CRC32C_TABLES[5][225] == table_value(5, 225)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 226 {
            assert(CRC32C_TABLES[5][226] == table_value(5, 226)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 227 {
            assert(CRC32C_TABLES[5][227] == table_value(5, 227)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 228 {
            assert(CRC32C_TABLES[5][228] == table_value(5, 228)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 229 {
            assert(CRC32C_TABLES[5][229] == table_value(5, 229)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 230 {
            assert(CRC32C_TABLES[5][230] == table_value(5, 230)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 231 {
            assert(CRC32C_TABLES[5][231] == table_value(5, 231)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 232 {
            assert(CRC32C_TABLES[5][232] == table_value(5, 232)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 233 {
            assert(CRC32C_TABLES[5][233] == table_value(5, 233)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 234 {
            assert(CRC32C_TABLES[5][234] == table_value(5, 234)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 235 {
            assert(CRC32C_TABLES[5][235] == table_value(5, 235)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 236 {
            assert(CRC32C_TABLES[5][236] == table_value(5, 236)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 237 {
            assert(CRC32C_TABLES[5][237] == table_value(5, 237)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 238 {
            assert(CRC32C_TABLES[5][238] == table_value(5, 238)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else {
            assert(i == 239);
            assert(CRC32C_TABLES[5][239] == table_value(5, 239)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
    }
    proof fn table_5_chunk_15(i: int)
        requires 240 <= i < 256,
        ensures CRC32C_TABLES[5][i] == table_value(5, i),
    {
        if i == 240 {
            assert(CRC32C_TABLES[5][240] == table_value(5, 240)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 241 {
            assert(CRC32C_TABLES[5][241] == table_value(5, 241)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 242 {
            assert(CRC32C_TABLES[5][242] == table_value(5, 242)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 243 {
            assert(CRC32C_TABLES[5][243] == table_value(5, 243)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 244 {
            assert(CRC32C_TABLES[5][244] == table_value(5, 244)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 245 {
            assert(CRC32C_TABLES[5][245] == table_value(5, 245)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 246 {
            assert(CRC32C_TABLES[5][246] == table_value(5, 246)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 247 {
            assert(CRC32C_TABLES[5][247] == table_value(5, 247)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 248 {
            assert(CRC32C_TABLES[5][248] == table_value(5, 248)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 249 {
            assert(CRC32C_TABLES[5][249] == table_value(5, 249)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 250 {
            assert(CRC32C_TABLES[5][250] == table_value(5, 250)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 251 {
            assert(CRC32C_TABLES[5][251] == table_value(5, 251)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 252 {
            assert(CRC32C_TABLES[5][252] == table_value(5, 252)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 253 {
            assert(CRC32C_TABLES[5][253] == table_value(5, 253)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else if i == 254 {
            assert(CRC32C_TABLES[5][254] == table_value(5, 254)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
        else {
            assert(i == 255);
            assert(CRC32C_TABLES[5][255] == table_value(5, 255)) by (compute_only);
            assert(CRC32C_TABLES[5][i] == table_value(5, i));
        }
    }

    proof fn table_6_chunk_0(i: int)
        requires 0 <= i < 16,
        ensures CRC32C_TABLES[6][i] == table_value(6, i),
    {
        if i == 0 {
            assert(CRC32C_TABLES[6][0] == table_value(6, 0)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 1 {
            assert(CRC32C_TABLES[6][1] == table_value(6, 1)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 2 {
            assert(CRC32C_TABLES[6][2] == table_value(6, 2)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 3 {
            assert(CRC32C_TABLES[6][3] == table_value(6, 3)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 4 {
            assert(CRC32C_TABLES[6][4] == table_value(6, 4)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 5 {
            assert(CRC32C_TABLES[6][5] == table_value(6, 5)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 6 {
            assert(CRC32C_TABLES[6][6] == table_value(6, 6)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 7 {
            assert(CRC32C_TABLES[6][7] == table_value(6, 7)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 8 {
            assert(CRC32C_TABLES[6][8] == table_value(6, 8)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 9 {
            assert(CRC32C_TABLES[6][9] == table_value(6, 9)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 10 {
            assert(CRC32C_TABLES[6][10] == table_value(6, 10)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 11 {
            assert(CRC32C_TABLES[6][11] == table_value(6, 11)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 12 {
            assert(CRC32C_TABLES[6][12] == table_value(6, 12)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 13 {
            assert(CRC32C_TABLES[6][13] == table_value(6, 13)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 14 {
            assert(CRC32C_TABLES[6][14] == table_value(6, 14)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else {
            assert(i == 15);
            assert(CRC32C_TABLES[6][15] == table_value(6, 15)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
    }
    proof fn table_6_chunk_1(i: int)
        requires 16 <= i < 32,
        ensures CRC32C_TABLES[6][i] == table_value(6, i),
    {
        if i == 16 {
            assert(CRC32C_TABLES[6][16] == table_value(6, 16)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 17 {
            assert(CRC32C_TABLES[6][17] == table_value(6, 17)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 18 {
            assert(CRC32C_TABLES[6][18] == table_value(6, 18)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 19 {
            assert(CRC32C_TABLES[6][19] == table_value(6, 19)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 20 {
            assert(CRC32C_TABLES[6][20] == table_value(6, 20)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 21 {
            assert(CRC32C_TABLES[6][21] == table_value(6, 21)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 22 {
            assert(CRC32C_TABLES[6][22] == table_value(6, 22)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 23 {
            assert(CRC32C_TABLES[6][23] == table_value(6, 23)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 24 {
            assert(CRC32C_TABLES[6][24] == table_value(6, 24)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 25 {
            assert(CRC32C_TABLES[6][25] == table_value(6, 25)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 26 {
            assert(CRC32C_TABLES[6][26] == table_value(6, 26)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 27 {
            assert(CRC32C_TABLES[6][27] == table_value(6, 27)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 28 {
            assert(CRC32C_TABLES[6][28] == table_value(6, 28)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 29 {
            assert(CRC32C_TABLES[6][29] == table_value(6, 29)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 30 {
            assert(CRC32C_TABLES[6][30] == table_value(6, 30)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else {
            assert(i == 31);
            assert(CRC32C_TABLES[6][31] == table_value(6, 31)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
    }
    proof fn table_6_chunk_2(i: int)
        requires 32 <= i < 48,
        ensures CRC32C_TABLES[6][i] == table_value(6, i),
    {
        if i == 32 {
            assert(CRC32C_TABLES[6][32] == table_value(6, 32)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 33 {
            assert(CRC32C_TABLES[6][33] == table_value(6, 33)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 34 {
            assert(CRC32C_TABLES[6][34] == table_value(6, 34)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 35 {
            assert(CRC32C_TABLES[6][35] == table_value(6, 35)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 36 {
            assert(CRC32C_TABLES[6][36] == table_value(6, 36)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 37 {
            assert(CRC32C_TABLES[6][37] == table_value(6, 37)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 38 {
            assert(CRC32C_TABLES[6][38] == table_value(6, 38)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 39 {
            assert(CRC32C_TABLES[6][39] == table_value(6, 39)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 40 {
            assert(CRC32C_TABLES[6][40] == table_value(6, 40)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 41 {
            assert(CRC32C_TABLES[6][41] == table_value(6, 41)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 42 {
            assert(CRC32C_TABLES[6][42] == table_value(6, 42)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 43 {
            assert(CRC32C_TABLES[6][43] == table_value(6, 43)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 44 {
            assert(CRC32C_TABLES[6][44] == table_value(6, 44)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 45 {
            assert(CRC32C_TABLES[6][45] == table_value(6, 45)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 46 {
            assert(CRC32C_TABLES[6][46] == table_value(6, 46)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else {
            assert(i == 47);
            assert(CRC32C_TABLES[6][47] == table_value(6, 47)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
    }
    proof fn table_6_chunk_3(i: int)
        requires 48 <= i < 64,
        ensures CRC32C_TABLES[6][i] == table_value(6, i),
    {
        if i == 48 {
            assert(CRC32C_TABLES[6][48] == table_value(6, 48)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 49 {
            assert(CRC32C_TABLES[6][49] == table_value(6, 49)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 50 {
            assert(CRC32C_TABLES[6][50] == table_value(6, 50)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 51 {
            assert(CRC32C_TABLES[6][51] == table_value(6, 51)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 52 {
            assert(CRC32C_TABLES[6][52] == table_value(6, 52)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 53 {
            assert(CRC32C_TABLES[6][53] == table_value(6, 53)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 54 {
            assert(CRC32C_TABLES[6][54] == table_value(6, 54)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 55 {
            assert(CRC32C_TABLES[6][55] == table_value(6, 55)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 56 {
            assert(CRC32C_TABLES[6][56] == table_value(6, 56)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 57 {
            assert(CRC32C_TABLES[6][57] == table_value(6, 57)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 58 {
            assert(CRC32C_TABLES[6][58] == table_value(6, 58)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 59 {
            assert(CRC32C_TABLES[6][59] == table_value(6, 59)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 60 {
            assert(CRC32C_TABLES[6][60] == table_value(6, 60)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 61 {
            assert(CRC32C_TABLES[6][61] == table_value(6, 61)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 62 {
            assert(CRC32C_TABLES[6][62] == table_value(6, 62)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else {
            assert(i == 63);
            assert(CRC32C_TABLES[6][63] == table_value(6, 63)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
    }
    proof fn table_6_chunk_4(i: int)
        requires 64 <= i < 80,
        ensures CRC32C_TABLES[6][i] == table_value(6, i),
    {
        if i == 64 {
            assert(CRC32C_TABLES[6][64] == table_value(6, 64)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 65 {
            assert(CRC32C_TABLES[6][65] == table_value(6, 65)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 66 {
            assert(CRC32C_TABLES[6][66] == table_value(6, 66)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 67 {
            assert(CRC32C_TABLES[6][67] == table_value(6, 67)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 68 {
            assert(CRC32C_TABLES[6][68] == table_value(6, 68)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 69 {
            assert(CRC32C_TABLES[6][69] == table_value(6, 69)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 70 {
            assert(CRC32C_TABLES[6][70] == table_value(6, 70)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 71 {
            assert(CRC32C_TABLES[6][71] == table_value(6, 71)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 72 {
            assert(CRC32C_TABLES[6][72] == table_value(6, 72)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 73 {
            assert(CRC32C_TABLES[6][73] == table_value(6, 73)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 74 {
            assert(CRC32C_TABLES[6][74] == table_value(6, 74)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 75 {
            assert(CRC32C_TABLES[6][75] == table_value(6, 75)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 76 {
            assert(CRC32C_TABLES[6][76] == table_value(6, 76)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 77 {
            assert(CRC32C_TABLES[6][77] == table_value(6, 77)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 78 {
            assert(CRC32C_TABLES[6][78] == table_value(6, 78)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else {
            assert(i == 79);
            assert(CRC32C_TABLES[6][79] == table_value(6, 79)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
    }
    proof fn table_6_chunk_5(i: int)
        requires 80 <= i < 96,
        ensures CRC32C_TABLES[6][i] == table_value(6, i),
    {
        if i == 80 {
            assert(CRC32C_TABLES[6][80] == table_value(6, 80)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 81 {
            assert(CRC32C_TABLES[6][81] == table_value(6, 81)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 82 {
            assert(CRC32C_TABLES[6][82] == table_value(6, 82)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 83 {
            assert(CRC32C_TABLES[6][83] == table_value(6, 83)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 84 {
            assert(CRC32C_TABLES[6][84] == table_value(6, 84)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 85 {
            assert(CRC32C_TABLES[6][85] == table_value(6, 85)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 86 {
            assert(CRC32C_TABLES[6][86] == table_value(6, 86)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 87 {
            assert(CRC32C_TABLES[6][87] == table_value(6, 87)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 88 {
            assert(CRC32C_TABLES[6][88] == table_value(6, 88)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 89 {
            assert(CRC32C_TABLES[6][89] == table_value(6, 89)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 90 {
            assert(CRC32C_TABLES[6][90] == table_value(6, 90)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 91 {
            assert(CRC32C_TABLES[6][91] == table_value(6, 91)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 92 {
            assert(CRC32C_TABLES[6][92] == table_value(6, 92)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 93 {
            assert(CRC32C_TABLES[6][93] == table_value(6, 93)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 94 {
            assert(CRC32C_TABLES[6][94] == table_value(6, 94)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else {
            assert(i == 95);
            assert(CRC32C_TABLES[6][95] == table_value(6, 95)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
    }
    proof fn table_6_chunk_6(i: int)
        requires 96 <= i < 112,
        ensures CRC32C_TABLES[6][i] == table_value(6, i),
    {
        if i == 96 {
            assert(CRC32C_TABLES[6][96] == table_value(6, 96)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 97 {
            assert(CRC32C_TABLES[6][97] == table_value(6, 97)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 98 {
            assert(CRC32C_TABLES[6][98] == table_value(6, 98)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 99 {
            assert(CRC32C_TABLES[6][99] == table_value(6, 99)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 100 {
            assert(CRC32C_TABLES[6][100] == table_value(6, 100)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 101 {
            assert(CRC32C_TABLES[6][101] == table_value(6, 101)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 102 {
            assert(CRC32C_TABLES[6][102] == table_value(6, 102)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 103 {
            assert(CRC32C_TABLES[6][103] == table_value(6, 103)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 104 {
            assert(CRC32C_TABLES[6][104] == table_value(6, 104)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 105 {
            assert(CRC32C_TABLES[6][105] == table_value(6, 105)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 106 {
            assert(CRC32C_TABLES[6][106] == table_value(6, 106)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 107 {
            assert(CRC32C_TABLES[6][107] == table_value(6, 107)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 108 {
            assert(CRC32C_TABLES[6][108] == table_value(6, 108)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 109 {
            assert(CRC32C_TABLES[6][109] == table_value(6, 109)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 110 {
            assert(CRC32C_TABLES[6][110] == table_value(6, 110)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else {
            assert(i == 111);
            assert(CRC32C_TABLES[6][111] == table_value(6, 111)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
    }
    proof fn table_6_chunk_7(i: int)
        requires 112 <= i < 128,
        ensures CRC32C_TABLES[6][i] == table_value(6, i),
    {
        if i == 112 {
            assert(CRC32C_TABLES[6][112] == table_value(6, 112)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 113 {
            assert(CRC32C_TABLES[6][113] == table_value(6, 113)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 114 {
            assert(CRC32C_TABLES[6][114] == table_value(6, 114)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 115 {
            assert(CRC32C_TABLES[6][115] == table_value(6, 115)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 116 {
            assert(CRC32C_TABLES[6][116] == table_value(6, 116)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 117 {
            assert(CRC32C_TABLES[6][117] == table_value(6, 117)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 118 {
            assert(CRC32C_TABLES[6][118] == table_value(6, 118)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 119 {
            assert(CRC32C_TABLES[6][119] == table_value(6, 119)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 120 {
            assert(CRC32C_TABLES[6][120] == table_value(6, 120)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 121 {
            assert(CRC32C_TABLES[6][121] == table_value(6, 121)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 122 {
            assert(CRC32C_TABLES[6][122] == table_value(6, 122)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 123 {
            assert(CRC32C_TABLES[6][123] == table_value(6, 123)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 124 {
            assert(CRC32C_TABLES[6][124] == table_value(6, 124)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 125 {
            assert(CRC32C_TABLES[6][125] == table_value(6, 125)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 126 {
            assert(CRC32C_TABLES[6][126] == table_value(6, 126)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else {
            assert(i == 127);
            assert(CRC32C_TABLES[6][127] == table_value(6, 127)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
    }
    proof fn table_6_chunk_8(i: int)
        requires 128 <= i < 144,
        ensures CRC32C_TABLES[6][i] == table_value(6, i),
    {
        if i == 128 {
            assert(CRC32C_TABLES[6][128] == table_value(6, 128)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 129 {
            assert(CRC32C_TABLES[6][129] == table_value(6, 129)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 130 {
            assert(CRC32C_TABLES[6][130] == table_value(6, 130)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 131 {
            assert(CRC32C_TABLES[6][131] == table_value(6, 131)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 132 {
            assert(CRC32C_TABLES[6][132] == table_value(6, 132)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 133 {
            assert(CRC32C_TABLES[6][133] == table_value(6, 133)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 134 {
            assert(CRC32C_TABLES[6][134] == table_value(6, 134)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 135 {
            assert(CRC32C_TABLES[6][135] == table_value(6, 135)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 136 {
            assert(CRC32C_TABLES[6][136] == table_value(6, 136)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 137 {
            assert(CRC32C_TABLES[6][137] == table_value(6, 137)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 138 {
            assert(CRC32C_TABLES[6][138] == table_value(6, 138)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 139 {
            assert(CRC32C_TABLES[6][139] == table_value(6, 139)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 140 {
            assert(CRC32C_TABLES[6][140] == table_value(6, 140)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 141 {
            assert(CRC32C_TABLES[6][141] == table_value(6, 141)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 142 {
            assert(CRC32C_TABLES[6][142] == table_value(6, 142)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else {
            assert(i == 143);
            assert(CRC32C_TABLES[6][143] == table_value(6, 143)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
    }
    proof fn table_6_chunk_9(i: int)
        requires 144 <= i < 160,
        ensures CRC32C_TABLES[6][i] == table_value(6, i),
    {
        if i == 144 {
            assert(CRC32C_TABLES[6][144] == table_value(6, 144)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 145 {
            assert(CRC32C_TABLES[6][145] == table_value(6, 145)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 146 {
            assert(CRC32C_TABLES[6][146] == table_value(6, 146)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 147 {
            assert(CRC32C_TABLES[6][147] == table_value(6, 147)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 148 {
            assert(CRC32C_TABLES[6][148] == table_value(6, 148)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 149 {
            assert(CRC32C_TABLES[6][149] == table_value(6, 149)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 150 {
            assert(CRC32C_TABLES[6][150] == table_value(6, 150)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 151 {
            assert(CRC32C_TABLES[6][151] == table_value(6, 151)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 152 {
            assert(CRC32C_TABLES[6][152] == table_value(6, 152)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 153 {
            assert(CRC32C_TABLES[6][153] == table_value(6, 153)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 154 {
            assert(CRC32C_TABLES[6][154] == table_value(6, 154)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 155 {
            assert(CRC32C_TABLES[6][155] == table_value(6, 155)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 156 {
            assert(CRC32C_TABLES[6][156] == table_value(6, 156)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 157 {
            assert(CRC32C_TABLES[6][157] == table_value(6, 157)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 158 {
            assert(CRC32C_TABLES[6][158] == table_value(6, 158)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else {
            assert(i == 159);
            assert(CRC32C_TABLES[6][159] == table_value(6, 159)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
    }
    proof fn table_6_chunk_10(i: int)
        requires 160 <= i < 176,
        ensures CRC32C_TABLES[6][i] == table_value(6, i),
    {
        if i == 160 {
            assert(CRC32C_TABLES[6][160] == table_value(6, 160)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 161 {
            assert(CRC32C_TABLES[6][161] == table_value(6, 161)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 162 {
            assert(CRC32C_TABLES[6][162] == table_value(6, 162)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 163 {
            assert(CRC32C_TABLES[6][163] == table_value(6, 163)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 164 {
            assert(CRC32C_TABLES[6][164] == table_value(6, 164)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 165 {
            assert(CRC32C_TABLES[6][165] == table_value(6, 165)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 166 {
            assert(CRC32C_TABLES[6][166] == table_value(6, 166)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 167 {
            assert(CRC32C_TABLES[6][167] == table_value(6, 167)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 168 {
            assert(CRC32C_TABLES[6][168] == table_value(6, 168)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 169 {
            assert(CRC32C_TABLES[6][169] == table_value(6, 169)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 170 {
            assert(CRC32C_TABLES[6][170] == table_value(6, 170)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 171 {
            assert(CRC32C_TABLES[6][171] == table_value(6, 171)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 172 {
            assert(CRC32C_TABLES[6][172] == table_value(6, 172)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 173 {
            assert(CRC32C_TABLES[6][173] == table_value(6, 173)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 174 {
            assert(CRC32C_TABLES[6][174] == table_value(6, 174)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else {
            assert(i == 175);
            assert(CRC32C_TABLES[6][175] == table_value(6, 175)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
    }
    proof fn table_6_chunk_11(i: int)
        requires 176 <= i < 192,
        ensures CRC32C_TABLES[6][i] == table_value(6, i),
    {
        if i == 176 {
            assert(CRC32C_TABLES[6][176] == table_value(6, 176)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 177 {
            assert(CRC32C_TABLES[6][177] == table_value(6, 177)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 178 {
            assert(CRC32C_TABLES[6][178] == table_value(6, 178)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 179 {
            assert(CRC32C_TABLES[6][179] == table_value(6, 179)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 180 {
            assert(CRC32C_TABLES[6][180] == table_value(6, 180)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 181 {
            assert(CRC32C_TABLES[6][181] == table_value(6, 181)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 182 {
            assert(CRC32C_TABLES[6][182] == table_value(6, 182)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 183 {
            assert(CRC32C_TABLES[6][183] == table_value(6, 183)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 184 {
            assert(CRC32C_TABLES[6][184] == table_value(6, 184)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 185 {
            assert(CRC32C_TABLES[6][185] == table_value(6, 185)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 186 {
            assert(CRC32C_TABLES[6][186] == table_value(6, 186)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 187 {
            assert(CRC32C_TABLES[6][187] == table_value(6, 187)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 188 {
            assert(CRC32C_TABLES[6][188] == table_value(6, 188)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 189 {
            assert(CRC32C_TABLES[6][189] == table_value(6, 189)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 190 {
            assert(CRC32C_TABLES[6][190] == table_value(6, 190)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else {
            assert(i == 191);
            assert(CRC32C_TABLES[6][191] == table_value(6, 191)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
    }
    proof fn table_6_chunk_12(i: int)
        requires 192 <= i < 208,
        ensures CRC32C_TABLES[6][i] == table_value(6, i),
    {
        if i == 192 {
            assert(CRC32C_TABLES[6][192] == table_value(6, 192)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 193 {
            assert(CRC32C_TABLES[6][193] == table_value(6, 193)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 194 {
            assert(CRC32C_TABLES[6][194] == table_value(6, 194)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 195 {
            assert(CRC32C_TABLES[6][195] == table_value(6, 195)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 196 {
            assert(CRC32C_TABLES[6][196] == table_value(6, 196)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 197 {
            assert(CRC32C_TABLES[6][197] == table_value(6, 197)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 198 {
            assert(CRC32C_TABLES[6][198] == table_value(6, 198)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 199 {
            assert(CRC32C_TABLES[6][199] == table_value(6, 199)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 200 {
            assert(CRC32C_TABLES[6][200] == table_value(6, 200)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 201 {
            assert(CRC32C_TABLES[6][201] == table_value(6, 201)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 202 {
            assert(CRC32C_TABLES[6][202] == table_value(6, 202)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 203 {
            assert(CRC32C_TABLES[6][203] == table_value(6, 203)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 204 {
            assert(CRC32C_TABLES[6][204] == table_value(6, 204)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 205 {
            assert(CRC32C_TABLES[6][205] == table_value(6, 205)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 206 {
            assert(CRC32C_TABLES[6][206] == table_value(6, 206)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else {
            assert(i == 207);
            assert(CRC32C_TABLES[6][207] == table_value(6, 207)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
    }
    proof fn table_6_chunk_13(i: int)
        requires 208 <= i < 224,
        ensures CRC32C_TABLES[6][i] == table_value(6, i),
    {
        if i == 208 {
            assert(CRC32C_TABLES[6][208] == table_value(6, 208)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 209 {
            assert(CRC32C_TABLES[6][209] == table_value(6, 209)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 210 {
            assert(CRC32C_TABLES[6][210] == table_value(6, 210)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 211 {
            assert(CRC32C_TABLES[6][211] == table_value(6, 211)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 212 {
            assert(CRC32C_TABLES[6][212] == table_value(6, 212)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 213 {
            assert(CRC32C_TABLES[6][213] == table_value(6, 213)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 214 {
            assert(CRC32C_TABLES[6][214] == table_value(6, 214)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 215 {
            assert(CRC32C_TABLES[6][215] == table_value(6, 215)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 216 {
            assert(CRC32C_TABLES[6][216] == table_value(6, 216)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 217 {
            assert(CRC32C_TABLES[6][217] == table_value(6, 217)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 218 {
            assert(CRC32C_TABLES[6][218] == table_value(6, 218)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 219 {
            assert(CRC32C_TABLES[6][219] == table_value(6, 219)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 220 {
            assert(CRC32C_TABLES[6][220] == table_value(6, 220)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 221 {
            assert(CRC32C_TABLES[6][221] == table_value(6, 221)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 222 {
            assert(CRC32C_TABLES[6][222] == table_value(6, 222)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else {
            assert(i == 223);
            assert(CRC32C_TABLES[6][223] == table_value(6, 223)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
    }
    proof fn table_6_chunk_14(i: int)
        requires 224 <= i < 240,
        ensures CRC32C_TABLES[6][i] == table_value(6, i),
    {
        if i == 224 {
            assert(CRC32C_TABLES[6][224] == table_value(6, 224)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 225 {
            assert(CRC32C_TABLES[6][225] == table_value(6, 225)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 226 {
            assert(CRC32C_TABLES[6][226] == table_value(6, 226)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 227 {
            assert(CRC32C_TABLES[6][227] == table_value(6, 227)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 228 {
            assert(CRC32C_TABLES[6][228] == table_value(6, 228)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 229 {
            assert(CRC32C_TABLES[6][229] == table_value(6, 229)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 230 {
            assert(CRC32C_TABLES[6][230] == table_value(6, 230)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 231 {
            assert(CRC32C_TABLES[6][231] == table_value(6, 231)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 232 {
            assert(CRC32C_TABLES[6][232] == table_value(6, 232)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 233 {
            assert(CRC32C_TABLES[6][233] == table_value(6, 233)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 234 {
            assert(CRC32C_TABLES[6][234] == table_value(6, 234)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 235 {
            assert(CRC32C_TABLES[6][235] == table_value(6, 235)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 236 {
            assert(CRC32C_TABLES[6][236] == table_value(6, 236)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 237 {
            assert(CRC32C_TABLES[6][237] == table_value(6, 237)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 238 {
            assert(CRC32C_TABLES[6][238] == table_value(6, 238)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else {
            assert(i == 239);
            assert(CRC32C_TABLES[6][239] == table_value(6, 239)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
    }
    proof fn table_6_chunk_15(i: int)
        requires 240 <= i < 256,
        ensures CRC32C_TABLES[6][i] == table_value(6, i),
    {
        if i == 240 {
            assert(CRC32C_TABLES[6][240] == table_value(6, 240)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 241 {
            assert(CRC32C_TABLES[6][241] == table_value(6, 241)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 242 {
            assert(CRC32C_TABLES[6][242] == table_value(6, 242)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 243 {
            assert(CRC32C_TABLES[6][243] == table_value(6, 243)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 244 {
            assert(CRC32C_TABLES[6][244] == table_value(6, 244)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 245 {
            assert(CRC32C_TABLES[6][245] == table_value(6, 245)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 246 {
            assert(CRC32C_TABLES[6][246] == table_value(6, 246)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 247 {
            assert(CRC32C_TABLES[6][247] == table_value(6, 247)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 248 {
            assert(CRC32C_TABLES[6][248] == table_value(6, 248)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 249 {
            assert(CRC32C_TABLES[6][249] == table_value(6, 249)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 250 {
            assert(CRC32C_TABLES[6][250] == table_value(6, 250)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 251 {
            assert(CRC32C_TABLES[6][251] == table_value(6, 251)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 252 {
            assert(CRC32C_TABLES[6][252] == table_value(6, 252)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 253 {
            assert(CRC32C_TABLES[6][253] == table_value(6, 253)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else if i == 254 {
            assert(CRC32C_TABLES[6][254] == table_value(6, 254)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
        else {
            assert(i == 255);
            assert(CRC32C_TABLES[6][255] == table_value(6, 255)) by (compute_only);
            assert(CRC32C_TABLES[6][i] == table_value(6, i));
        }
    }

    proof fn table_7_chunk_0(i: int)
        requires 0 <= i < 16,
        ensures CRC32C_TABLES[7][i] == table_value(7, i),
    {
        if i == 0 {
            assert(CRC32C_TABLES[7][0] == table_value(7, 0)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 1 {
            assert(CRC32C_TABLES[7][1] == table_value(7, 1)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 2 {
            assert(CRC32C_TABLES[7][2] == table_value(7, 2)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 3 {
            assert(CRC32C_TABLES[7][3] == table_value(7, 3)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 4 {
            assert(CRC32C_TABLES[7][4] == table_value(7, 4)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 5 {
            assert(CRC32C_TABLES[7][5] == table_value(7, 5)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 6 {
            assert(CRC32C_TABLES[7][6] == table_value(7, 6)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 7 {
            assert(CRC32C_TABLES[7][7] == table_value(7, 7)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 8 {
            assert(CRC32C_TABLES[7][8] == table_value(7, 8)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 9 {
            assert(CRC32C_TABLES[7][9] == table_value(7, 9)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 10 {
            assert(CRC32C_TABLES[7][10] == table_value(7, 10)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 11 {
            assert(CRC32C_TABLES[7][11] == table_value(7, 11)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 12 {
            assert(CRC32C_TABLES[7][12] == table_value(7, 12)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 13 {
            assert(CRC32C_TABLES[7][13] == table_value(7, 13)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 14 {
            assert(CRC32C_TABLES[7][14] == table_value(7, 14)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else {
            assert(i == 15);
            assert(CRC32C_TABLES[7][15] == table_value(7, 15)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
    }
    proof fn table_7_chunk_1(i: int)
        requires 16 <= i < 32,
        ensures CRC32C_TABLES[7][i] == table_value(7, i),
    {
        if i == 16 {
            assert(CRC32C_TABLES[7][16] == table_value(7, 16)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 17 {
            assert(CRC32C_TABLES[7][17] == table_value(7, 17)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 18 {
            assert(CRC32C_TABLES[7][18] == table_value(7, 18)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 19 {
            assert(CRC32C_TABLES[7][19] == table_value(7, 19)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 20 {
            assert(CRC32C_TABLES[7][20] == table_value(7, 20)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 21 {
            assert(CRC32C_TABLES[7][21] == table_value(7, 21)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 22 {
            assert(CRC32C_TABLES[7][22] == table_value(7, 22)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 23 {
            assert(CRC32C_TABLES[7][23] == table_value(7, 23)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 24 {
            assert(CRC32C_TABLES[7][24] == table_value(7, 24)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 25 {
            assert(CRC32C_TABLES[7][25] == table_value(7, 25)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 26 {
            assert(CRC32C_TABLES[7][26] == table_value(7, 26)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 27 {
            assert(CRC32C_TABLES[7][27] == table_value(7, 27)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 28 {
            assert(CRC32C_TABLES[7][28] == table_value(7, 28)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 29 {
            assert(CRC32C_TABLES[7][29] == table_value(7, 29)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 30 {
            assert(CRC32C_TABLES[7][30] == table_value(7, 30)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else {
            assert(i == 31);
            assert(CRC32C_TABLES[7][31] == table_value(7, 31)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
    }
    proof fn table_7_chunk_2(i: int)
        requires 32 <= i < 48,
        ensures CRC32C_TABLES[7][i] == table_value(7, i),
    {
        if i == 32 {
            assert(CRC32C_TABLES[7][32] == table_value(7, 32)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 33 {
            assert(CRC32C_TABLES[7][33] == table_value(7, 33)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 34 {
            assert(CRC32C_TABLES[7][34] == table_value(7, 34)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 35 {
            assert(CRC32C_TABLES[7][35] == table_value(7, 35)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 36 {
            assert(CRC32C_TABLES[7][36] == table_value(7, 36)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 37 {
            assert(CRC32C_TABLES[7][37] == table_value(7, 37)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 38 {
            assert(CRC32C_TABLES[7][38] == table_value(7, 38)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 39 {
            assert(CRC32C_TABLES[7][39] == table_value(7, 39)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 40 {
            assert(CRC32C_TABLES[7][40] == table_value(7, 40)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 41 {
            assert(CRC32C_TABLES[7][41] == table_value(7, 41)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 42 {
            assert(CRC32C_TABLES[7][42] == table_value(7, 42)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 43 {
            assert(CRC32C_TABLES[7][43] == table_value(7, 43)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 44 {
            assert(CRC32C_TABLES[7][44] == table_value(7, 44)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 45 {
            assert(CRC32C_TABLES[7][45] == table_value(7, 45)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 46 {
            assert(CRC32C_TABLES[7][46] == table_value(7, 46)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else {
            assert(i == 47);
            assert(CRC32C_TABLES[7][47] == table_value(7, 47)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
    }
    proof fn table_7_chunk_3(i: int)
        requires 48 <= i < 64,
        ensures CRC32C_TABLES[7][i] == table_value(7, i),
    {
        if i == 48 {
            assert(CRC32C_TABLES[7][48] == table_value(7, 48)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 49 {
            assert(CRC32C_TABLES[7][49] == table_value(7, 49)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 50 {
            assert(CRC32C_TABLES[7][50] == table_value(7, 50)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 51 {
            assert(CRC32C_TABLES[7][51] == table_value(7, 51)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 52 {
            assert(CRC32C_TABLES[7][52] == table_value(7, 52)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 53 {
            assert(CRC32C_TABLES[7][53] == table_value(7, 53)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 54 {
            assert(CRC32C_TABLES[7][54] == table_value(7, 54)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 55 {
            assert(CRC32C_TABLES[7][55] == table_value(7, 55)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 56 {
            assert(CRC32C_TABLES[7][56] == table_value(7, 56)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 57 {
            assert(CRC32C_TABLES[7][57] == table_value(7, 57)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 58 {
            assert(CRC32C_TABLES[7][58] == table_value(7, 58)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 59 {
            assert(CRC32C_TABLES[7][59] == table_value(7, 59)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 60 {
            assert(CRC32C_TABLES[7][60] == table_value(7, 60)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 61 {
            assert(CRC32C_TABLES[7][61] == table_value(7, 61)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 62 {
            assert(CRC32C_TABLES[7][62] == table_value(7, 62)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else {
            assert(i == 63);
            assert(CRC32C_TABLES[7][63] == table_value(7, 63)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
    }
    proof fn table_7_chunk_4(i: int)
        requires 64 <= i < 80,
        ensures CRC32C_TABLES[7][i] == table_value(7, i),
    {
        if i == 64 {
            assert(CRC32C_TABLES[7][64] == table_value(7, 64)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 65 {
            assert(CRC32C_TABLES[7][65] == table_value(7, 65)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 66 {
            assert(CRC32C_TABLES[7][66] == table_value(7, 66)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 67 {
            assert(CRC32C_TABLES[7][67] == table_value(7, 67)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 68 {
            assert(CRC32C_TABLES[7][68] == table_value(7, 68)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 69 {
            assert(CRC32C_TABLES[7][69] == table_value(7, 69)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 70 {
            assert(CRC32C_TABLES[7][70] == table_value(7, 70)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 71 {
            assert(CRC32C_TABLES[7][71] == table_value(7, 71)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 72 {
            assert(CRC32C_TABLES[7][72] == table_value(7, 72)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 73 {
            assert(CRC32C_TABLES[7][73] == table_value(7, 73)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 74 {
            assert(CRC32C_TABLES[7][74] == table_value(7, 74)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 75 {
            assert(CRC32C_TABLES[7][75] == table_value(7, 75)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 76 {
            assert(CRC32C_TABLES[7][76] == table_value(7, 76)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 77 {
            assert(CRC32C_TABLES[7][77] == table_value(7, 77)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 78 {
            assert(CRC32C_TABLES[7][78] == table_value(7, 78)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else {
            assert(i == 79);
            assert(CRC32C_TABLES[7][79] == table_value(7, 79)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
    }
    proof fn table_7_chunk_5(i: int)
        requires 80 <= i < 96,
        ensures CRC32C_TABLES[7][i] == table_value(7, i),
    {
        if i == 80 {
            assert(CRC32C_TABLES[7][80] == table_value(7, 80)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 81 {
            assert(CRC32C_TABLES[7][81] == table_value(7, 81)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 82 {
            assert(CRC32C_TABLES[7][82] == table_value(7, 82)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 83 {
            assert(CRC32C_TABLES[7][83] == table_value(7, 83)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 84 {
            assert(CRC32C_TABLES[7][84] == table_value(7, 84)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 85 {
            assert(CRC32C_TABLES[7][85] == table_value(7, 85)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 86 {
            assert(CRC32C_TABLES[7][86] == table_value(7, 86)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 87 {
            assert(CRC32C_TABLES[7][87] == table_value(7, 87)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 88 {
            assert(CRC32C_TABLES[7][88] == table_value(7, 88)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 89 {
            assert(CRC32C_TABLES[7][89] == table_value(7, 89)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 90 {
            assert(CRC32C_TABLES[7][90] == table_value(7, 90)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 91 {
            assert(CRC32C_TABLES[7][91] == table_value(7, 91)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 92 {
            assert(CRC32C_TABLES[7][92] == table_value(7, 92)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 93 {
            assert(CRC32C_TABLES[7][93] == table_value(7, 93)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 94 {
            assert(CRC32C_TABLES[7][94] == table_value(7, 94)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else {
            assert(i == 95);
            assert(CRC32C_TABLES[7][95] == table_value(7, 95)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
    }
    proof fn table_7_chunk_6(i: int)
        requires 96 <= i < 112,
        ensures CRC32C_TABLES[7][i] == table_value(7, i),
    {
        if i == 96 {
            assert(CRC32C_TABLES[7][96] == table_value(7, 96)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 97 {
            assert(CRC32C_TABLES[7][97] == table_value(7, 97)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 98 {
            assert(CRC32C_TABLES[7][98] == table_value(7, 98)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 99 {
            assert(CRC32C_TABLES[7][99] == table_value(7, 99)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 100 {
            assert(CRC32C_TABLES[7][100] == table_value(7, 100)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 101 {
            assert(CRC32C_TABLES[7][101] == table_value(7, 101)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 102 {
            assert(CRC32C_TABLES[7][102] == table_value(7, 102)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 103 {
            assert(CRC32C_TABLES[7][103] == table_value(7, 103)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 104 {
            assert(CRC32C_TABLES[7][104] == table_value(7, 104)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 105 {
            assert(CRC32C_TABLES[7][105] == table_value(7, 105)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 106 {
            assert(CRC32C_TABLES[7][106] == table_value(7, 106)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 107 {
            assert(CRC32C_TABLES[7][107] == table_value(7, 107)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 108 {
            assert(CRC32C_TABLES[7][108] == table_value(7, 108)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 109 {
            assert(CRC32C_TABLES[7][109] == table_value(7, 109)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 110 {
            assert(CRC32C_TABLES[7][110] == table_value(7, 110)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else {
            assert(i == 111);
            assert(CRC32C_TABLES[7][111] == table_value(7, 111)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
    }
    proof fn table_7_chunk_7(i: int)
        requires 112 <= i < 128,
        ensures CRC32C_TABLES[7][i] == table_value(7, i),
    {
        if i == 112 {
            assert(CRC32C_TABLES[7][112] == table_value(7, 112)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 113 {
            assert(CRC32C_TABLES[7][113] == table_value(7, 113)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 114 {
            assert(CRC32C_TABLES[7][114] == table_value(7, 114)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 115 {
            assert(CRC32C_TABLES[7][115] == table_value(7, 115)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 116 {
            assert(CRC32C_TABLES[7][116] == table_value(7, 116)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 117 {
            assert(CRC32C_TABLES[7][117] == table_value(7, 117)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 118 {
            assert(CRC32C_TABLES[7][118] == table_value(7, 118)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 119 {
            assert(CRC32C_TABLES[7][119] == table_value(7, 119)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 120 {
            assert(CRC32C_TABLES[7][120] == table_value(7, 120)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 121 {
            assert(CRC32C_TABLES[7][121] == table_value(7, 121)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 122 {
            assert(CRC32C_TABLES[7][122] == table_value(7, 122)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 123 {
            assert(CRC32C_TABLES[7][123] == table_value(7, 123)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 124 {
            assert(CRC32C_TABLES[7][124] == table_value(7, 124)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 125 {
            assert(CRC32C_TABLES[7][125] == table_value(7, 125)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 126 {
            assert(CRC32C_TABLES[7][126] == table_value(7, 126)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else {
            assert(i == 127);
            assert(CRC32C_TABLES[7][127] == table_value(7, 127)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
    }
    proof fn table_7_chunk_8(i: int)
        requires 128 <= i < 144,
        ensures CRC32C_TABLES[7][i] == table_value(7, i),
    {
        if i == 128 {
            assert(CRC32C_TABLES[7][128] == table_value(7, 128)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 129 {
            assert(CRC32C_TABLES[7][129] == table_value(7, 129)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 130 {
            assert(CRC32C_TABLES[7][130] == table_value(7, 130)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 131 {
            assert(CRC32C_TABLES[7][131] == table_value(7, 131)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 132 {
            assert(CRC32C_TABLES[7][132] == table_value(7, 132)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 133 {
            assert(CRC32C_TABLES[7][133] == table_value(7, 133)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 134 {
            assert(CRC32C_TABLES[7][134] == table_value(7, 134)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 135 {
            assert(CRC32C_TABLES[7][135] == table_value(7, 135)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 136 {
            assert(CRC32C_TABLES[7][136] == table_value(7, 136)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 137 {
            assert(CRC32C_TABLES[7][137] == table_value(7, 137)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 138 {
            assert(CRC32C_TABLES[7][138] == table_value(7, 138)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 139 {
            assert(CRC32C_TABLES[7][139] == table_value(7, 139)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 140 {
            assert(CRC32C_TABLES[7][140] == table_value(7, 140)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 141 {
            assert(CRC32C_TABLES[7][141] == table_value(7, 141)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 142 {
            assert(CRC32C_TABLES[7][142] == table_value(7, 142)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else {
            assert(i == 143);
            assert(CRC32C_TABLES[7][143] == table_value(7, 143)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
    }
    proof fn table_7_chunk_9(i: int)
        requires 144 <= i < 160,
        ensures CRC32C_TABLES[7][i] == table_value(7, i),
    {
        if i == 144 {
            assert(CRC32C_TABLES[7][144] == table_value(7, 144)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 145 {
            assert(CRC32C_TABLES[7][145] == table_value(7, 145)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 146 {
            assert(CRC32C_TABLES[7][146] == table_value(7, 146)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 147 {
            assert(CRC32C_TABLES[7][147] == table_value(7, 147)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 148 {
            assert(CRC32C_TABLES[7][148] == table_value(7, 148)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 149 {
            assert(CRC32C_TABLES[7][149] == table_value(7, 149)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 150 {
            assert(CRC32C_TABLES[7][150] == table_value(7, 150)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 151 {
            assert(CRC32C_TABLES[7][151] == table_value(7, 151)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 152 {
            assert(CRC32C_TABLES[7][152] == table_value(7, 152)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 153 {
            assert(CRC32C_TABLES[7][153] == table_value(7, 153)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 154 {
            assert(CRC32C_TABLES[7][154] == table_value(7, 154)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 155 {
            assert(CRC32C_TABLES[7][155] == table_value(7, 155)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 156 {
            assert(CRC32C_TABLES[7][156] == table_value(7, 156)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 157 {
            assert(CRC32C_TABLES[7][157] == table_value(7, 157)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 158 {
            assert(CRC32C_TABLES[7][158] == table_value(7, 158)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else {
            assert(i == 159);
            assert(CRC32C_TABLES[7][159] == table_value(7, 159)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
    }
    proof fn table_7_chunk_10(i: int)
        requires 160 <= i < 176,
        ensures CRC32C_TABLES[7][i] == table_value(7, i),
    {
        if i == 160 {
            assert(CRC32C_TABLES[7][160] == table_value(7, 160)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 161 {
            assert(CRC32C_TABLES[7][161] == table_value(7, 161)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 162 {
            assert(CRC32C_TABLES[7][162] == table_value(7, 162)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 163 {
            assert(CRC32C_TABLES[7][163] == table_value(7, 163)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 164 {
            assert(CRC32C_TABLES[7][164] == table_value(7, 164)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 165 {
            assert(CRC32C_TABLES[7][165] == table_value(7, 165)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 166 {
            assert(CRC32C_TABLES[7][166] == table_value(7, 166)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 167 {
            assert(CRC32C_TABLES[7][167] == table_value(7, 167)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 168 {
            assert(CRC32C_TABLES[7][168] == table_value(7, 168)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 169 {
            assert(CRC32C_TABLES[7][169] == table_value(7, 169)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 170 {
            assert(CRC32C_TABLES[7][170] == table_value(7, 170)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 171 {
            assert(CRC32C_TABLES[7][171] == table_value(7, 171)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 172 {
            assert(CRC32C_TABLES[7][172] == table_value(7, 172)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 173 {
            assert(CRC32C_TABLES[7][173] == table_value(7, 173)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 174 {
            assert(CRC32C_TABLES[7][174] == table_value(7, 174)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else {
            assert(i == 175);
            assert(CRC32C_TABLES[7][175] == table_value(7, 175)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
    }
    proof fn table_7_chunk_11(i: int)
        requires 176 <= i < 192,
        ensures CRC32C_TABLES[7][i] == table_value(7, i),
    {
        if i == 176 {
            assert(CRC32C_TABLES[7][176] == table_value(7, 176)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 177 {
            assert(CRC32C_TABLES[7][177] == table_value(7, 177)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 178 {
            assert(CRC32C_TABLES[7][178] == table_value(7, 178)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 179 {
            assert(CRC32C_TABLES[7][179] == table_value(7, 179)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 180 {
            assert(CRC32C_TABLES[7][180] == table_value(7, 180)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 181 {
            assert(CRC32C_TABLES[7][181] == table_value(7, 181)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 182 {
            assert(CRC32C_TABLES[7][182] == table_value(7, 182)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 183 {
            assert(CRC32C_TABLES[7][183] == table_value(7, 183)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 184 {
            assert(CRC32C_TABLES[7][184] == table_value(7, 184)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 185 {
            assert(CRC32C_TABLES[7][185] == table_value(7, 185)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 186 {
            assert(CRC32C_TABLES[7][186] == table_value(7, 186)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 187 {
            assert(CRC32C_TABLES[7][187] == table_value(7, 187)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 188 {
            assert(CRC32C_TABLES[7][188] == table_value(7, 188)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 189 {
            assert(CRC32C_TABLES[7][189] == table_value(7, 189)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 190 {
            assert(CRC32C_TABLES[7][190] == table_value(7, 190)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else {
            assert(i == 191);
            assert(CRC32C_TABLES[7][191] == table_value(7, 191)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
    }
    proof fn table_7_chunk_12(i: int)
        requires 192 <= i < 208,
        ensures CRC32C_TABLES[7][i] == table_value(7, i),
    {
        if i == 192 {
            assert(CRC32C_TABLES[7][192] == table_value(7, 192)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 193 {
            assert(CRC32C_TABLES[7][193] == table_value(7, 193)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 194 {
            assert(CRC32C_TABLES[7][194] == table_value(7, 194)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 195 {
            assert(CRC32C_TABLES[7][195] == table_value(7, 195)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 196 {
            assert(CRC32C_TABLES[7][196] == table_value(7, 196)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 197 {
            assert(CRC32C_TABLES[7][197] == table_value(7, 197)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 198 {
            assert(CRC32C_TABLES[7][198] == table_value(7, 198)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 199 {
            assert(CRC32C_TABLES[7][199] == table_value(7, 199)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 200 {
            assert(CRC32C_TABLES[7][200] == table_value(7, 200)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 201 {
            assert(CRC32C_TABLES[7][201] == table_value(7, 201)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 202 {
            assert(CRC32C_TABLES[7][202] == table_value(7, 202)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 203 {
            assert(CRC32C_TABLES[7][203] == table_value(7, 203)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 204 {
            assert(CRC32C_TABLES[7][204] == table_value(7, 204)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 205 {
            assert(CRC32C_TABLES[7][205] == table_value(7, 205)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 206 {
            assert(CRC32C_TABLES[7][206] == table_value(7, 206)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else {
            assert(i == 207);
            assert(CRC32C_TABLES[7][207] == table_value(7, 207)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
    }
    proof fn table_7_chunk_13(i: int)
        requires 208 <= i < 224,
        ensures CRC32C_TABLES[7][i] == table_value(7, i),
    {
        if i == 208 {
            assert(CRC32C_TABLES[7][208] == table_value(7, 208)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 209 {
            assert(CRC32C_TABLES[7][209] == table_value(7, 209)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 210 {
            assert(CRC32C_TABLES[7][210] == table_value(7, 210)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 211 {
            assert(CRC32C_TABLES[7][211] == table_value(7, 211)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 212 {
            assert(CRC32C_TABLES[7][212] == table_value(7, 212)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 213 {
            assert(CRC32C_TABLES[7][213] == table_value(7, 213)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 214 {
            assert(CRC32C_TABLES[7][214] == table_value(7, 214)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 215 {
            assert(CRC32C_TABLES[7][215] == table_value(7, 215)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 216 {
            assert(CRC32C_TABLES[7][216] == table_value(7, 216)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 217 {
            assert(CRC32C_TABLES[7][217] == table_value(7, 217)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 218 {
            assert(CRC32C_TABLES[7][218] == table_value(7, 218)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 219 {
            assert(CRC32C_TABLES[7][219] == table_value(7, 219)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 220 {
            assert(CRC32C_TABLES[7][220] == table_value(7, 220)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 221 {
            assert(CRC32C_TABLES[7][221] == table_value(7, 221)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 222 {
            assert(CRC32C_TABLES[7][222] == table_value(7, 222)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else {
            assert(i == 223);
            assert(CRC32C_TABLES[7][223] == table_value(7, 223)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
    }
    proof fn table_7_chunk_14(i: int)
        requires 224 <= i < 240,
        ensures CRC32C_TABLES[7][i] == table_value(7, i),
    {
        if i == 224 {
            assert(CRC32C_TABLES[7][224] == table_value(7, 224)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 225 {
            assert(CRC32C_TABLES[7][225] == table_value(7, 225)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 226 {
            assert(CRC32C_TABLES[7][226] == table_value(7, 226)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 227 {
            assert(CRC32C_TABLES[7][227] == table_value(7, 227)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 228 {
            assert(CRC32C_TABLES[7][228] == table_value(7, 228)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 229 {
            assert(CRC32C_TABLES[7][229] == table_value(7, 229)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 230 {
            assert(CRC32C_TABLES[7][230] == table_value(7, 230)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 231 {
            assert(CRC32C_TABLES[7][231] == table_value(7, 231)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 232 {
            assert(CRC32C_TABLES[7][232] == table_value(7, 232)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 233 {
            assert(CRC32C_TABLES[7][233] == table_value(7, 233)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 234 {
            assert(CRC32C_TABLES[7][234] == table_value(7, 234)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 235 {
            assert(CRC32C_TABLES[7][235] == table_value(7, 235)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 236 {
            assert(CRC32C_TABLES[7][236] == table_value(7, 236)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 237 {
            assert(CRC32C_TABLES[7][237] == table_value(7, 237)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 238 {
            assert(CRC32C_TABLES[7][238] == table_value(7, 238)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else {
            assert(i == 239);
            assert(CRC32C_TABLES[7][239] == table_value(7, 239)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
    }
    proof fn table_7_chunk_15(i: int)
        requires 240 <= i < 256,
        ensures CRC32C_TABLES[7][i] == table_value(7, i),
    {
        if i == 240 {
            assert(CRC32C_TABLES[7][240] == table_value(7, 240)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 241 {
            assert(CRC32C_TABLES[7][241] == table_value(7, 241)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 242 {
            assert(CRC32C_TABLES[7][242] == table_value(7, 242)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 243 {
            assert(CRC32C_TABLES[7][243] == table_value(7, 243)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 244 {
            assert(CRC32C_TABLES[7][244] == table_value(7, 244)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 245 {
            assert(CRC32C_TABLES[7][245] == table_value(7, 245)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 246 {
            assert(CRC32C_TABLES[7][246] == table_value(7, 246)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 247 {
            assert(CRC32C_TABLES[7][247] == table_value(7, 247)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 248 {
            assert(CRC32C_TABLES[7][248] == table_value(7, 248)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 249 {
            assert(CRC32C_TABLES[7][249] == table_value(7, 249)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 250 {
            assert(CRC32C_TABLES[7][250] == table_value(7, 250)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 251 {
            assert(CRC32C_TABLES[7][251] == table_value(7, 251)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 252 {
            assert(CRC32C_TABLES[7][252] == table_value(7, 252)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 253 {
            assert(CRC32C_TABLES[7][253] == table_value(7, 253)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else if i == 254 {
            assert(CRC32C_TABLES[7][254] == table_value(7, 254)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
        else {
            assert(i == 255);
            assert(CRC32C_TABLES[7][255] == table_value(7, 255)) by (compute_only);
            assert(CRC32C_TABLES[7][i] == table_value(7, i));
        }
    }

    proof fn table_entry(t: int, i: int)
        requires 0 <= t < 8, 0 <= i < 256,
        ensures CRC32C_TABLES[t][i] == table_value(t as nat, i),
    {
        if t == 0 {
            if i < 16 {
                table_0_chunk_0(i);
                assert(CRC32C_TABLES[0][i] == table_value(0, i));
            }
            else if i < 32 {
                table_0_chunk_1(i);
                assert(CRC32C_TABLES[0][i] == table_value(0, i));
            }
            else if i < 48 {
                table_0_chunk_2(i);
                assert(CRC32C_TABLES[0][i] == table_value(0, i));
            }
            else if i < 64 {
                table_0_chunk_3(i);
                assert(CRC32C_TABLES[0][i] == table_value(0, i));
            }
            else if i < 80 {
                table_0_chunk_4(i);
                assert(CRC32C_TABLES[0][i] == table_value(0, i));
            }
            else if i < 96 {
                table_0_chunk_5(i);
                assert(CRC32C_TABLES[0][i] == table_value(0, i));
            }
            else if i < 112 {
                table_0_chunk_6(i);
                assert(CRC32C_TABLES[0][i] == table_value(0, i));
            }
            else if i < 128 {
                table_0_chunk_7(i);
                assert(CRC32C_TABLES[0][i] == table_value(0, i));
            }
            else if i < 144 {
                table_0_chunk_8(i);
                assert(CRC32C_TABLES[0][i] == table_value(0, i));
            }
            else if i < 160 {
                table_0_chunk_9(i);
                assert(CRC32C_TABLES[0][i] == table_value(0, i));
            }
            else if i < 176 {
                table_0_chunk_10(i);
                assert(CRC32C_TABLES[0][i] == table_value(0, i));
            }
            else if i < 192 {
                table_0_chunk_11(i);
                assert(CRC32C_TABLES[0][i] == table_value(0, i));
            }
            else if i < 208 {
                table_0_chunk_12(i);
                assert(CRC32C_TABLES[0][i] == table_value(0, i));
            }
            else if i < 224 {
                table_0_chunk_13(i);
                assert(CRC32C_TABLES[0][i] == table_value(0, i));
            }
            else if i < 240 {
                table_0_chunk_14(i);
                assert(CRC32C_TABLES[0][i] == table_value(0, i));
            }
            else {
                table_0_chunk_15(i);
                assert(CRC32C_TABLES[0][i] == table_value(0, i));
            }
        }
        else if t == 1 {
            if i < 16 {
                table_1_chunk_0(i);
                assert(CRC32C_TABLES[1][i] == table_value(1, i));
            }
            else if i < 32 {
                table_1_chunk_1(i);
                assert(CRC32C_TABLES[1][i] == table_value(1, i));
            }
            else if i < 48 {
                table_1_chunk_2(i);
                assert(CRC32C_TABLES[1][i] == table_value(1, i));
            }
            else if i < 64 {
                table_1_chunk_3(i);
                assert(CRC32C_TABLES[1][i] == table_value(1, i));
            }
            else if i < 80 {
                table_1_chunk_4(i);
                assert(CRC32C_TABLES[1][i] == table_value(1, i));
            }
            else if i < 96 {
                table_1_chunk_5(i);
                assert(CRC32C_TABLES[1][i] == table_value(1, i));
            }
            else if i < 112 {
                table_1_chunk_6(i);
                assert(CRC32C_TABLES[1][i] == table_value(1, i));
            }
            else if i < 128 {
                table_1_chunk_7(i);
                assert(CRC32C_TABLES[1][i] == table_value(1, i));
            }
            else if i < 144 {
                table_1_chunk_8(i);
                assert(CRC32C_TABLES[1][i] == table_value(1, i));
            }
            else if i < 160 {
                table_1_chunk_9(i);
                assert(CRC32C_TABLES[1][i] == table_value(1, i));
            }
            else if i < 176 {
                table_1_chunk_10(i);
                assert(CRC32C_TABLES[1][i] == table_value(1, i));
            }
            else if i < 192 {
                table_1_chunk_11(i);
                assert(CRC32C_TABLES[1][i] == table_value(1, i));
            }
            else if i < 208 {
                table_1_chunk_12(i);
                assert(CRC32C_TABLES[1][i] == table_value(1, i));
            }
            else if i < 224 {
                table_1_chunk_13(i);
                assert(CRC32C_TABLES[1][i] == table_value(1, i));
            }
            else if i < 240 {
                table_1_chunk_14(i);
                assert(CRC32C_TABLES[1][i] == table_value(1, i));
            }
            else {
                table_1_chunk_15(i);
                assert(CRC32C_TABLES[1][i] == table_value(1, i));
            }
        }
        else if t == 2 {
            if i < 16 {
                table_2_chunk_0(i);
                assert(CRC32C_TABLES[2][i] == table_value(2, i));
            }
            else if i < 32 {
                table_2_chunk_1(i);
                assert(CRC32C_TABLES[2][i] == table_value(2, i));
            }
            else if i < 48 {
                table_2_chunk_2(i);
                assert(CRC32C_TABLES[2][i] == table_value(2, i));
            }
            else if i < 64 {
                table_2_chunk_3(i);
                assert(CRC32C_TABLES[2][i] == table_value(2, i));
            }
            else if i < 80 {
                table_2_chunk_4(i);
                assert(CRC32C_TABLES[2][i] == table_value(2, i));
            }
            else if i < 96 {
                table_2_chunk_5(i);
                assert(CRC32C_TABLES[2][i] == table_value(2, i));
            }
            else if i < 112 {
                table_2_chunk_6(i);
                assert(CRC32C_TABLES[2][i] == table_value(2, i));
            }
            else if i < 128 {
                table_2_chunk_7(i);
                assert(CRC32C_TABLES[2][i] == table_value(2, i));
            }
            else if i < 144 {
                table_2_chunk_8(i);
                assert(CRC32C_TABLES[2][i] == table_value(2, i));
            }
            else if i < 160 {
                table_2_chunk_9(i);
                assert(CRC32C_TABLES[2][i] == table_value(2, i));
            }
            else if i < 176 {
                table_2_chunk_10(i);
                assert(CRC32C_TABLES[2][i] == table_value(2, i));
            }
            else if i < 192 {
                table_2_chunk_11(i);
                assert(CRC32C_TABLES[2][i] == table_value(2, i));
            }
            else if i < 208 {
                table_2_chunk_12(i);
                assert(CRC32C_TABLES[2][i] == table_value(2, i));
            }
            else if i < 224 {
                table_2_chunk_13(i);
                assert(CRC32C_TABLES[2][i] == table_value(2, i));
            }
            else if i < 240 {
                table_2_chunk_14(i);
                assert(CRC32C_TABLES[2][i] == table_value(2, i));
            }
            else {
                table_2_chunk_15(i);
                assert(CRC32C_TABLES[2][i] == table_value(2, i));
            }
        }
        else if t == 3 {
            if i < 16 {
                table_3_chunk_0(i);
                assert(CRC32C_TABLES[3][i] == table_value(3, i));
            }
            else if i < 32 {
                table_3_chunk_1(i);
                assert(CRC32C_TABLES[3][i] == table_value(3, i));
            }
            else if i < 48 {
                table_3_chunk_2(i);
                assert(CRC32C_TABLES[3][i] == table_value(3, i));
            }
            else if i < 64 {
                table_3_chunk_3(i);
                assert(CRC32C_TABLES[3][i] == table_value(3, i));
            }
            else if i < 80 {
                table_3_chunk_4(i);
                assert(CRC32C_TABLES[3][i] == table_value(3, i));
            }
            else if i < 96 {
                table_3_chunk_5(i);
                assert(CRC32C_TABLES[3][i] == table_value(3, i));
            }
            else if i < 112 {
                table_3_chunk_6(i);
                assert(CRC32C_TABLES[3][i] == table_value(3, i));
            }
            else if i < 128 {
                table_3_chunk_7(i);
                assert(CRC32C_TABLES[3][i] == table_value(3, i));
            }
            else if i < 144 {
                table_3_chunk_8(i);
                assert(CRC32C_TABLES[3][i] == table_value(3, i));
            }
            else if i < 160 {
                table_3_chunk_9(i);
                assert(CRC32C_TABLES[3][i] == table_value(3, i));
            }
            else if i < 176 {
                table_3_chunk_10(i);
                assert(CRC32C_TABLES[3][i] == table_value(3, i));
            }
            else if i < 192 {
                table_3_chunk_11(i);
                assert(CRC32C_TABLES[3][i] == table_value(3, i));
            }
            else if i < 208 {
                table_3_chunk_12(i);
                assert(CRC32C_TABLES[3][i] == table_value(3, i));
            }
            else if i < 224 {
                table_3_chunk_13(i);
                assert(CRC32C_TABLES[3][i] == table_value(3, i));
            }
            else if i < 240 {
                table_3_chunk_14(i);
                assert(CRC32C_TABLES[3][i] == table_value(3, i));
            }
            else {
                table_3_chunk_15(i);
                assert(CRC32C_TABLES[3][i] == table_value(3, i));
            }
        }
        else if t == 4 {
            if i < 16 {
                table_4_chunk_0(i);
                assert(CRC32C_TABLES[4][i] == table_value(4, i));
            }
            else if i < 32 {
                table_4_chunk_1(i);
                assert(CRC32C_TABLES[4][i] == table_value(4, i));
            }
            else if i < 48 {
                table_4_chunk_2(i);
                assert(CRC32C_TABLES[4][i] == table_value(4, i));
            }
            else if i < 64 {
                table_4_chunk_3(i);
                assert(CRC32C_TABLES[4][i] == table_value(4, i));
            }
            else if i < 80 {
                table_4_chunk_4(i);
                assert(CRC32C_TABLES[4][i] == table_value(4, i));
            }
            else if i < 96 {
                table_4_chunk_5(i);
                assert(CRC32C_TABLES[4][i] == table_value(4, i));
            }
            else if i < 112 {
                table_4_chunk_6(i);
                assert(CRC32C_TABLES[4][i] == table_value(4, i));
            }
            else if i < 128 {
                table_4_chunk_7(i);
                assert(CRC32C_TABLES[4][i] == table_value(4, i));
            }
            else if i < 144 {
                table_4_chunk_8(i);
                assert(CRC32C_TABLES[4][i] == table_value(4, i));
            }
            else if i < 160 {
                table_4_chunk_9(i);
                assert(CRC32C_TABLES[4][i] == table_value(4, i));
            }
            else if i < 176 {
                table_4_chunk_10(i);
                assert(CRC32C_TABLES[4][i] == table_value(4, i));
            }
            else if i < 192 {
                table_4_chunk_11(i);
                assert(CRC32C_TABLES[4][i] == table_value(4, i));
            }
            else if i < 208 {
                table_4_chunk_12(i);
                assert(CRC32C_TABLES[4][i] == table_value(4, i));
            }
            else if i < 224 {
                table_4_chunk_13(i);
                assert(CRC32C_TABLES[4][i] == table_value(4, i));
            }
            else if i < 240 {
                table_4_chunk_14(i);
                assert(CRC32C_TABLES[4][i] == table_value(4, i));
            }
            else {
                table_4_chunk_15(i);
                assert(CRC32C_TABLES[4][i] == table_value(4, i));
            }
        }
        else if t == 5 {
            if i < 16 {
                table_5_chunk_0(i);
                assert(CRC32C_TABLES[5][i] == table_value(5, i));
            }
            else if i < 32 {
                table_5_chunk_1(i);
                assert(CRC32C_TABLES[5][i] == table_value(5, i));
            }
            else if i < 48 {
                table_5_chunk_2(i);
                assert(CRC32C_TABLES[5][i] == table_value(5, i));
            }
            else if i < 64 {
                table_5_chunk_3(i);
                assert(CRC32C_TABLES[5][i] == table_value(5, i));
            }
            else if i < 80 {
                table_5_chunk_4(i);
                assert(CRC32C_TABLES[5][i] == table_value(5, i));
            }
            else if i < 96 {
                table_5_chunk_5(i);
                assert(CRC32C_TABLES[5][i] == table_value(5, i));
            }
            else if i < 112 {
                table_5_chunk_6(i);
                assert(CRC32C_TABLES[5][i] == table_value(5, i));
            }
            else if i < 128 {
                table_5_chunk_7(i);
                assert(CRC32C_TABLES[5][i] == table_value(5, i));
            }
            else if i < 144 {
                table_5_chunk_8(i);
                assert(CRC32C_TABLES[5][i] == table_value(5, i));
            }
            else if i < 160 {
                table_5_chunk_9(i);
                assert(CRC32C_TABLES[5][i] == table_value(5, i));
            }
            else if i < 176 {
                table_5_chunk_10(i);
                assert(CRC32C_TABLES[5][i] == table_value(5, i));
            }
            else if i < 192 {
                table_5_chunk_11(i);
                assert(CRC32C_TABLES[5][i] == table_value(5, i));
            }
            else if i < 208 {
                table_5_chunk_12(i);
                assert(CRC32C_TABLES[5][i] == table_value(5, i));
            }
            else if i < 224 {
                table_5_chunk_13(i);
                assert(CRC32C_TABLES[5][i] == table_value(5, i));
            }
            else if i < 240 {
                table_5_chunk_14(i);
                assert(CRC32C_TABLES[5][i] == table_value(5, i));
            }
            else {
                table_5_chunk_15(i);
                assert(CRC32C_TABLES[5][i] == table_value(5, i));
            }
        }
        else if t == 6 {
            if i < 16 {
                table_6_chunk_0(i);
                assert(CRC32C_TABLES[6][i] == table_value(6, i));
            }
            else if i < 32 {
                table_6_chunk_1(i);
                assert(CRC32C_TABLES[6][i] == table_value(6, i));
            }
            else if i < 48 {
                table_6_chunk_2(i);
                assert(CRC32C_TABLES[6][i] == table_value(6, i));
            }
            else if i < 64 {
                table_6_chunk_3(i);
                assert(CRC32C_TABLES[6][i] == table_value(6, i));
            }
            else if i < 80 {
                table_6_chunk_4(i);
                assert(CRC32C_TABLES[6][i] == table_value(6, i));
            }
            else if i < 96 {
                table_6_chunk_5(i);
                assert(CRC32C_TABLES[6][i] == table_value(6, i));
            }
            else if i < 112 {
                table_6_chunk_6(i);
                assert(CRC32C_TABLES[6][i] == table_value(6, i));
            }
            else if i < 128 {
                table_6_chunk_7(i);
                assert(CRC32C_TABLES[6][i] == table_value(6, i));
            }
            else if i < 144 {
                table_6_chunk_8(i);
                assert(CRC32C_TABLES[6][i] == table_value(6, i));
            }
            else if i < 160 {
                table_6_chunk_9(i);
                assert(CRC32C_TABLES[6][i] == table_value(6, i));
            }
            else if i < 176 {
                table_6_chunk_10(i);
                assert(CRC32C_TABLES[6][i] == table_value(6, i));
            }
            else if i < 192 {
                table_6_chunk_11(i);
                assert(CRC32C_TABLES[6][i] == table_value(6, i));
            }
            else if i < 208 {
                table_6_chunk_12(i);
                assert(CRC32C_TABLES[6][i] == table_value(6, i));
            }
            else if i < 224 {
                table_6_chunk_13(i);
                assert(CRC32C_TABLES[6][i] == table_value(6, i));
            }
            else if i < 240 {
                table_6_chunk_14(i);
                assert(CRC32C_TABLES[6][i] == table_value(6, i));
            }
            else {
                table_6_chunk_15(i);
                assert(CRC32C_TABLES[6][i] == table_value(6, i));
            }
        }
        else {
            if i < 16 {
                table_7_chunk_0(i);
                assert(CRC32C_TABLES[7][i] == table_value(7, i));
            }
            else if i < 32 {
                table_7_chunk_1(i);
                assert(CRC32C_TABLES[7][i] == table_value(7, i));
            }
            else if i < 48 {
                table_7_chunk_2(i);
                assert(CRC32C_TABLES[7][i] == table_value(7, i));
            }
            else if i < 64 {
                table_7_chunk_3(i);
                assert(CRC32C_TABLES[7][i] == table_value(7, i));
            }
            else if i < 80 {
                table_7_chunk_4(i);
                assert(CRC32C_TABLES[7][i] == table_value(7, i));
            }
            else if i < 96 {
                table_7_chunk_5(i);
                assert(CRC32C_TABLES[7][i] == table_value(7, i));
            }
            else if i < 112 {
                table_7_chunk_6(i);
                assert(CRC32C_TABLES[7][i] == table_value(7, i));
            }
            else if i < 128 {
                table_7_chunk_7(i);
                assert(CRC32C_TABLES[7][i] == table_value(7, i));
            }
            else if i < 144 {
                table_7_chunk_8(i);
                assert(CRC32C_TABLES[7][i] == table_value(7, i));
            }
            else if i < 160 {
                table_7_chunk_9(i);
                assert(CRC32C_TABLES[7][i] == table_value(7, i));
            }
            else if i < 176 {
                table_7_chunk_10(i);
                assert(CRC32C_TABLES[7][i] == table_value(7, i));
            }
            else if i < 192 {
                table_7_chunk_11(i);
                assert(CRC32C_TABLES[7][i] == table_value(7, i));
            }
            else if i < 208 {
                table_7_chunk_12(i);
                assert(CRC32C_TABLES[7][i] == table_value(7, i));
            }
            else if i < 224 {
                table_7_chunk_13(i);
                assert(CRC32C_TABLES[7][i] == table_value(7, i));
            }
            else if i < 240 {
                table_7_chunk_14(i);
                assert(CRC32C_TABLES[7][i] == table_value(7, i));
            }
            else {
                table_7_chunk_15(i);
                assert(CRC32C_TABLES[7][i] == table_value(7, i));
            }
        }
    }

    proof fn lemma_table_zero(t: int)
        requires 0 <= t < 8,
        ensures CRC32C_TABLES[t][0] == 0,
    {
        table_entry(t, 0);
        lemma_apply_l_zero(t + 1);
        assert(table_value(t as nat, 0) == 0);
    }

    proof fn lemma_bit_update8_zero()
        ensures bit_update8(0) == 0,
    {
        assert(bit_update8(0) == 0) by (bit_vector);
    }

    proof fn lemma_bit_update8_decomp(x: u32)
        ensures bit_update8(x) == bit_update8((x & 0xff) as u32) ^ (x >> 8),
    {
        assert(bit_update8(x) == bit_update8((x & 0xff) as u32) ^ (x >> 8)) by (bit_vector);
    }

    proof fn lemma_apply_l_zero(n: int)
        requires 0 <= n <= 8,
        ensures apply_l(n as nat, 0) == 0,
    {
        assert(bit_update8(0) == 0) by (bit_vector);
        if n == 0 {
        } else if n == 1 {
        } else if n == 2 {
            assert(l2(0) == 0);
        } else if n == 3 {
            assert(l2(0) == 0);
        } else if n == 4 {
            assert(l4(0) == 0);
        } else if n == 5 {
            assert(l4(0) == 0);
        } else if n == 6 {
            assert(l2(l4(0)) == 0);
        } else if n == 7 {
            assert(l2(l4(0)) == 0);
        } else {
            assert(n == 8);
            assert(l8(0) == 0);
        }
    }

    proof fn lemma_apply_l_succ(x: u32, k: int)
        requires 0 <= k < 8,
        ensures apply_l(k as nat, bit_update8(x)) == apply_l((k + 1) as nat, x),
    {
        if k == 0 {
        } else if k == 1 {
            assert(apply_l(1, bit_update8(x)) == bit_update8(bit_update8(x)));
            assert(apply_l(2, x) == bit_update8(bit_update8(x)));
        } else if k == 2 {
            assert(apply_l(2, bit_update8(x)) == bit_update8(bit_update8(bit_update8(x))));
            assert(apply_l(3, x) == bit_update8(bit_update8(bit_update8(x))));
        } else if k == 3 {
            assert(apply_l(3, bit_update8(x)) == bit_update8(bit_update8(bit_update8(bit_update8(x)))));
            assert(apply_l(4, x) == bit_update8(bit_update8(bit_update8(bit_update8(x)))));
        } else if k == 4 {
            assert(apply_l(4, bit_update8(x)) == bit_update8(bit_update8(bit_update8(bit_update8(bit_update8(x))))));
            assert(apply_l(5, x) == bit_update8(bit_update8(bit_update8(bit_update8(bit_update8(x))))));
        } else if k == 5 {
            assert(apply_l(5, bit_update8(x)) == bit_update8(l4(bit_update8(x))));
            assert(apply_l(6, x) == bit_update8(l4(bit_update8(x))));
        } else if k == 6 {
            assert(apply_l(6, bit_update8(x)) == l2(l4(bit_update8(x))));
            assert(apply_l(7, x) == l2(l4(bit_update8(x))));
        } else {
            assert(k == 7);
            assert(apply_l(7, bit_update8(x)) == bit_update8(l2(l4(bit_update8(x)))));
            assert(apply_l(8, x) == bit_update8(l2(l4(bit_update8(x)))));
        }
    }

    proof fn lemma_apply_l_step(x: u32, n: int)
        requires 0 <= n < 8,
        ensures bit_update8(apply_l(n as nat, x)) == apply_l((n + 1) as nat, x),
    {
        if n == 0 {
        } else if n == 1 {
            assert(l2(x) == bit_update8(bit_update8(x)));
        } else if n == 2 {
            assert(apply_l(2, x) == l2(x));
            assert(apply_l(3, x) == bit_update8(l2(x)));
        } else if n == 3 {
            assert(apply_l(3, x) == bit_update8(l2(x)));
            assert(l4(x) == bit_update8(bit_update8(bit_update8(bit_update8(x)))));
            assert(bit_update8(bit_update8(l2(x))) == l4(x));
        } else if n == 4 {
            assert(apply_l(4, x) == l4(x));
            assert(apply_l(5, x) == bit_update8(l4(x)));
        } else if n == 5 {
            assert(apply_l(5, x) == bit_update8(l4(x)));
            assert(apply_l(6, x) == l2(l4(x)));
            assert(bit_update8(bit_update8(l4(x))) == l2(l4(x)));
        } else if n == 6 {
            assert(apply_l(6, x) == l2(l4(x)));
            assert(apply_l(7, x) == bit_update8(l2(l4(x))));
        } else {
            assert(n == 7);
            assert(apply_l(7, x) == bit_update8(l2(l4(x))));
            assert(apply_l(8, x) == l8(x));
            assert(l8(x) == l4(l4(x)));
            assert(bit_update8(bit_update8(l2(l4(x)))) == l8(x));
        }
    }

    proof fn lemma_bytes64(x: u64, b0: u64, b1: u64, b2: u64, b3: u64, b4: u64, b5: u64, b6: u64, b7: u64)
        requires
            b0 < 256, b1 < 256, b2 < 256, b3 < 256,
            b4 < 256, b5 < 256, b6 < 256, b7 < 256,
            x == (b0 | (b1 << 8) | (b2 << 16) | (b3 << 24)
                | (b4 << 32) | (b5 << 40) | (b6 << 48) | (b7 << 56)),
        ensures
            ((x >> 0) & 0xff) == b0,
            ((x >> 8) & 0xff) == b1,
            ((x >> 16) & 0xff) == b2,
            ((x >> 24) & 0xff) == b3,
            ((x >> 32) & 0xff) == b4,
            ((x >> 40) & 0xff) == b5,
            ((x >> 48) & 0xff) == b6,
            ((x >> 56) & 0xff) == b7,
    {
        assert(((x >> 0) & 0xff) == b0) by (bit_vector)
            requires b0 < 256, b1 < 256, b2 < 256, b3 < 256, b4 < 256, b5 < 256, b6 < 256, b7 < 256,
                x == (b0 | (b1 << 8) | (b2 << 16) | (b3 << 24) | (b4 << 32) | (b5 << 40) | (b6 << 48) | (b7 << 56));
        assert(((x >> 8) & 0xff) == b1) by (bit_vector)
            requires b0 < 256, b1 < 256, b2 < 256, b3 < 256, b4 < 256, b5 < 256, b6 < 256, b7 < 256,
                x == (b0 | (b1 << 8) | (b2 << 16) | (b3 << 24) | (b4 << 32) | (b5 << 40) | (b6 << 48) | (b7 << 56));
        assert(((x >> 16) & 0xff) == b2) by (bit_vector)
            requires b0 < 256, b1 < 256, b2 < 256, b3 < 256, b4 < 256, b5 < 256, b6 < 256, b7 < 256,
                x == (b0 | (b1 << 8) | (b2 << 16) | (b3 << 24) | (b4 << 32) | (b5 << 40) | (b6 << 48) | (b7 << 56));
        assert(((x >> 24) & 0xff) == b3) by (bit_vector)
            requires b0 < 256, b1 < 256, b2 < 256, b3 < 256, b4 < 256, b5 < 256, b6 < 256, b7 < 256,
                x == (b0 | (b1 << 8) | (b2 << 16) | (b3 << 24) | (b4 << 32) | (b5 << 40) | (b6 << 48) | (b7 << 56));
        assert(((x >> 32) & 0xff) == b4) by (bit_vector)
            requires b0 < 256, b1 < 256, b2 < 256, b3 < 256, b4 < 256, b5 < 256, b6 < 256, b7 < 256,
                x == (b0 | (b1 << 8) | (b2 << 16) | (b3 << 24) | (b4 << 32) | (b5 << 40) | (b6 << 48) | (b7 << 56));
        assert(((x >> 40) & 0xff) == b5) by (bit_vector)
            requires b0 < 256, b1 < 256, b2 < 256, b3 < 256, b4 < 256, b5 < 256, b6 < 256, b7 < 256,
                x == (b0 | (b1 << 8) | (b2 << 16) | (b3 << 24) | (b4 << 32) | (b5 << 40) | (b6 << 48) | (b7 << 56));
        assert(((x >> 48) & 0xff) == b6) by (bit_vector)
            requires b0 < 256, b1 < 256, b2 < 256, b3 < 256, b4 < 256, b5 < 256, b6 < 256, b7 < 256,
                x == (b0 | (b1 << 8) | (b2 << 16) | (b3 << 24) | (b4 << 32) | (b5 << 40) | (b6 << 48) | (b7 << 56));
        assert(((x >> 56) & 0xff) == b7) by (bit_vector)
            requires b0 < 256, b1 < 256, b2 < 256, b3 < 256, b4 < 256, b5 < 256, b6 < 256, b7 < 256,
                x == (b0 | (b1 << 8) | (b2 << 16) | (b3 << 24) | (b4 << 32) | (b5 << 40) | (b6 << 48) | (b7 << 56));
    }

    proof fn lemma_cast_u8_u64(x: u64)
        ensures
            ((x as u8) as u64) == (x & 0xff),
            (x as u8) == ((x & 0xff) as u8),
    {
        assert(((x as u8) as u64) == (x & 0xff)) by (bit_vector);
        assert((x as u8) == ((x & 0xff) as u8)) by (bit_vector);
    }

    proof fn lemma_word_byte(data: Seq<u8>, k: int)
        requires data.len() >= 8, 0 <= k < 8,
        ensures
            ((le_u64_at(data, 0) >> (8 * k)) as u8) == data[k],
    {
        let w = le_u64_at(data, 0);
        let b0 = data[0] as u64; let b1 = data[1] as u64; let b2 = data[2] as u64; let b3 = data[3] as u64;
        let b4 = data[4] as u64; let b5 = data[5] as u64; let b6 = data[6] as u64; let b7 = data[7] as u64;
        assert(b0 < 256); assert(b1 < 256); assert(b2 < 256); assert(b3 < 256);
        assert(b4 < 256); assert(b5 < 256); assert(b6 < 256); assert(b7 < 256);
        let e = b0 | (b1 << 8) | (b2 << 16) | (b3 << 24) | (b4 << 32) | (b5 << 40) | (b6 << 48) | (b7 << 56);
        assert(w == e);
        lemma_bytes64(w, b0, b1, b2, b3, b4, b5, b6, b7);
        lemma_cast_u8_u64(w >> (8 * k));
        if k == 0 {
            assert(((w >> 0) & 0xff) == b0);
            assert((((w >> 0) as u8) as u64) == (data[0] as u64));
        } else if k == 1 {
            assert(((w >> 8) & 0xff) == b1);
            assert((((w >> 8) as u8) as u64) == (data[1] as u64));
        } else if k == 2 {
            assert(((w >> 16) & 0xff) == b2);
            assert((((w >> 16) as u8) as u64) == (data[2] as u64));
        } else if k == 3 {
            assert(((w >> 24) & 0xff) == b3);
            assert((((w >> 24) as u8) as u64) == (data[3] as u64));
        } else if k == 4 {
            assert(((w >> 32) & 0xff) == b4);
            assert((((w >> 32) as u8) as u64) == (data[4] as u64));
        } else if k == 5 {
            assert(((w >> 40) & 0xff) == b5);
            assert((((w >> 40) as u8) as u64) == (data[5] as u64));
        } else if k == 6 {
            assert(((w >> 48) & 0xff) == b6);
            assert((((w >> 48) as u8) as u64) == (data[6] as u64));
        } else {
            assert(k == 7);
            assert(((w >> 56) & 0xff) == b7);
            assert((((w >> 56) as u8) as u64) == (data[7] as u64));
        }
        assert((((w >> (8 * k)) as u8) as u64) == (data[k] as u64));
    }

    proof fn lemma_xor_zero(x: u32)
        ensures (0u32 ^ x) == x, (x ^ 0u32) == x,
    {
        assert((0u32 ^ x) == x) by (bit_vector);
        assert((x ^ 0u32) == x) by (bit_vector);
    }

    proof fn lemma_update_zero(x: u32)
        ensures spec_byte_update(x, 0) == bit_update8(x),
    {
        lemma_xor_zero(x);
    }

    proof fn lemma_update_from_zero(b: u8)
        ensures spec_byte_update(0u32, b) == bit_update8(b as u32),
    {
        let bu = b as u32;
        lemma_xor_zero(bu);
        assert((0u32 ^ bu) == bu);
    }

    pub(crate) proof fn lemma_tail_step(seed: u32, byte: u8)
        ensures
            spec_byte_step(seed, byte) == spec_byte_update(seed, byte),
    {
        let x = seed ^ byte as u32;
        let idx = (x as u8) as int;
        assert(0 <= idx < 256);
        assert(spec_byte_step(seed, byte)
            == CRC32C_TABLES[0][idx] ^ (seed >> 8));
        table_entry(0, idx);
        assert(table_value(0, idx) == bit_update8(idx as u32));
        assert(((x as u8) as u32) == (x & 0xff)) by (bit_vector);
        assert(idx as u32 == (x & 0xff) as u32);
        let b = byte as u32;
        assert((byte as u32) < 256);
        assert(b < 256);
        assert(x == (seed ^ b));
        assert((x >> 8) == (seed >> 8)) by (bit_vector)
            requires b < 256, x == (seed ^ b);
        lemma_bit_update8_decomp(x);
        assert(spec_byte_update(seed, byte) == bit_update8(x));
    }

    proof fn lemma_onehot_bitwise_p(data: Seq<u8>, p: int)
        requires single_byte_word(data, p),
        ensures spec_bitwise8(0, data) == table_value((7 - p) as nat, data[p] as int),
    {
        assert(0 <= p < 8);
        assert(data.len() == 8);
        lemma_bit_update8_zero();
        if p == 0 {
            assert(data[1] == 0);
            assert(data[2] == 0);
            assert(data[3] == 0);
            assert(data[4] == 0);
            assert(data[5] == 0);
            assert(data[6] == 0);
            assert(data[7] == 0);
            let b: u32 = data[0] as u32;
            let x0: u32 = 0u32;
            let x1: u32 = spec_byte_update(x0, data[0]);
            let x2: u32 = spec_byte_update(x1, data[1]);
            let x3: u32 = spec_byte_update(x2, data[2]);
            let x4: u32 = spec_byte_update(x3, data[3]);
            let x5: u32 = spec_byte_update(x4, data[4]);
            let x6: u32 = spec_byte_update(x5, data[5]);
            let x7: u32 = spec_byte_update(x6, data[6]);
            let x8: u32 = spec_byte_update(x7, data[7]);
            assert(x8 == spec_bitwise8(0, data));
            lemma_update_from_zero(data[0]);
            assert(x1 == bit_update8(b));
            assert(x1 == apply_l(1, b));
            lemma_update_zero(x1);
            assert(x2 == bit_update8(x1));
            lemma_apply_l_step(b, 1);
            assert(x2 == apply_l(2, b));
            assert(x2 == apply_l(2, b));
            lemma_update_zero(x2);
            assert(x3 == bit_update8(x2));
            lemma_apply_l_step(b, 2);
            assert(x3 == apply_l(3, b));
            assert(x3 == apply_l(3, b));
            lemma_update_zero(x3);
            assert(x4 == bit_update8(x3));
            lemma_apply_l_step(b, 3);
            assert(x4 == apply_l(4, b));
            assert(x4 == apply_l(4, b));
            lemma_update_zero(x4);
            assert(x5 == bit_update8(x4));
            lemma_apply_l_step(b, 4);
            assert(x5 == apply_l(5, b));
            assert(x5 == apply_l(5, b));
            lemma_update_zero(x5);
            assert(x6 == bit_update8(x5));
            lemma_apply_l_step(b, 5);
            assert(x6 == apply_l(6, b));
            assert(x6 == apply_l(6, b));
            lemma_update_zero(x6);
            assert(x7 == bit_update8(x6));
            lemma_apply_l_step(b, 6);
            assert(x7 == apply_l(7, b));
            assert(x7 == apply_l(7, b));
            lemma_update_zero(x7);
            assert(x8 == bit_update8(x7));
            lemma_apply_l_step(b, 7);
            assert(x8 == apply_l(8, b));
            assert(x8 == apply_l(8, b));
            assert(table_value(7, data[0] as int) == apply_l(8, b));
        }
        else if p == 1 {
            assert(data[0] == 0);
            assert(data[2] == 0);
            assert(data[3] == 0);
            assert(data[4] == 0);
            assert(data[5] == 0);
            assert(data[6] == 0);
            assert(data[7] == 0);
            let b: u32 = data[1] as u32;
            let x0: u32 = 0u32;
            let x1: u32 = spec_byte_update(x0, data[0]);
            let x2: u32 = spec_byte_update(x1, data[1]);
            let x3: u32 = spec_byte_update(x2, data[2]);
            let x4: u32 = spec_byte_update(x3, data[3]);
            let x5: u32 = spec_byte_update(x4, data[4]);
            let x6: u32 = spec_byte_update(x5, data[5]);
            let x7: u32 = spec_byte_update(x6, data[6]);
            let x8: u32 = spec_byte_update(x7, data[7]);
            assert(x8 == spec_bitwise8(0, data));
            assert(x0 == 0);
            lemma_update_zero(0u32);
            assert(x1 == 0);
            assert(x1 == 0);
            lemma_update_from_zero(data[1]);
            assert(x2 == bit_update8(b));
            assert(x2 == apply_l(1, b));
            lemma_update_zero(x2);
            assert(x3 == bit_update8(x2));
            lemma_apply_l_step(b, 1);
            assert(x3 == apply_l(2, b));
            assert(x3 == apply_l(2, b));
            lemma_update_zero(x3);
            assert(x4 == bit_update8(x3));
            lemma_apply_l_step(b, 2);
            assert(x4 == apply_l(3, b));
            assert(x4 == apply_l(3, b));
            lemma_update_zero(x4);
            assert(x5 == bit_update8(x4));
            lemma_apply_l_step(b, 3);
            assert(x5 == apply_l(4, b));
            assert(x5 == apply_l(4, b));
            lemma_update_zero(x5);
            assert(x6 == bit_update8(x5));
            lemma_apply_l_step(b, 4);
            assert(x6 == apply_l(5, b));
            assert(x6 == apply_l(5, b));
            lemma_update_zero(x6);
            assert(x7 == bit_update8(x6));
            lemma_apply_l_step(b, 5);
            assert(x7 == apply_l(6, b));
            assert(x7 == apply_l(6, b));
            lemma_update_zero(x7);
            assert(x8 == bit_update8(x7));
            lemma_apply_l_step(b, 6);
            assert(x8 == apply_l(7, b));
            assert(x8 == apply_l(7, b));
            assert(table_value(6, data[1] as int) == apply_l(7, b));
        }
        else if p == 2 {
            assert(data[0] == 0);
            assert(data[1] == 0);
            assert(data[3] == 0);
            assert(data[4] == 0);
            assert(data[5] == 0);
            assert(data[6] == 0);
            assert(data[7] == 0);
            let b: u32 = data[2] as u32;
            let x0: u32 = 0u32;
            let x1: u32 = spec_byte_update(x0, data[0]);
            let x2: u32 = spec_byte_update(x1, data[1]);
            let x3: u32 = spec_byte_update(x2, data[2]);
            let x4: u32 = spec_byte_update(x3, data[3]);
            let x5: u32 = spec_byte_update(x4, data[4]);
            let x6: u32 = spec_byte_update(x5, data[5]);
            let x7: u32 = spec_byte_update(x6, data[6]);
            let x8: u32 = spec_byte_update(x7, data[7]);
            assert(x8 == spec_bitwise8(0, data));
            assert(x0 == 0);
            lemma_update_zero(0u32);
            assert(x1 == 0);
            assert(x1 == 0);
            lemma_update_zero(0u32);
            assert(x2 == 0);
            assert(x2 == 0);
            lemma_update_from_zero(data[2]);
            assert(x3 == bit_update8(b));
            assert(x3 == apply_l(1, b));
            lemma_update_zero(x3);
            assert(x4 == bit_update8(x3));
            lemma_apply_l_step(b, 1);
            assert(x4 == apply_l(2, b));
            assert(x4 == apply_l(2, b));
            lemma_update_zero(x4);
            assert(x5 == bit_update8(x4));
            lemma_apply_l_step(b, 2);
            assert(x5 == apply_l(3, b));
            assert(x5 == apply_l(3, b));
            lemma_update_zero(x5);
            assert(x6 == bit_update8(x5));
            lemma_apply_l_step(b, 3);
            assert(x6 == apply_l(4, b));
            assert(x6 == apply_l(4, b));
            lemma_update_zero(x6);
            assert(x7 == bit_update8(x6));
            lemma_apply_l_step(b, 4);
            assert(x7 == apply_l(5, b));
            assert(x7 == apply_l(5, b));
            lemma_update_zero(x7);
            assert(x8 == bit_update8(x7));
            lemma_apply_l_step(b, 5);
            assert(x8 == apply_l(6, b));
            assert(x8 == apply_l(6, b));
            assert(table_value(5, data[2] as int) == apply_l(6, b));
        }
        else if p == 3 {
            assert(data[0] == 0);
            assert(data[1] == 0);
            assert(data[2] == 0);
            assert(data[4] == 0);
            assert(data[5] == 0);
            assert(data[6] == 0);
            assert(data[7] == 0);
            let b: u32 = data[3] as u32;
            let x0: u32 = 0u32;
            let x1: u32 = spec_byte_update(x0, data[0]);
            let x2: u32 = spec_byte_update(x1, data[1]);
            let x3: u32 = spec_byte_update(x2, data[2]);
            let x4: u32 = spec_byte_update(x3, data[3]);
            let x5: u32 = spec_byte_update(x4, data[4]);
            let x6: u32 = spec_byte_update(x5, data[5]);
            let x7: u32 = spec_byte_update(x6, data[6]);
            let x8: u32 = spec_byte_update(x7, data[7]);
            assert(x8 == spec_bitwise8(0, data));
            assert(x0 == 0);
            lemma_update_zero(0u32);
            assert(x1 == 0);
            assert(x1 == 0);
            lemma_update_zero(0u32);
            assert(x2 == 0);
            assert(x2 == 0);
            lemma_update_zero(0u32);
            assert(x3 == 0);
            assert(x3 == 0);
            lemma_update_from_zero(data[3]);
            assert(x4 == bit_update8(b));
            assert(x4 == apply_l(1, b));
            lemma_update_zero(x4);
            assert(x5 == bit_update8(x4));
            lemma_apply_l_step(b, 1);
            assert(x5 == apply_l(2, b));
            assert(x5 == apply_l(2, b));
            lemma_update_zero(x5);
            assert(x6 == bit_update8(x5));
            lemma_apply_l_step(b, 2);
            assert(x6 == apply_l(3, b));
            assert(x6 == apply_l(3, b));
            lemma_update_zero(x6);
            assert(x7 == bit_update8(x6));
            lemma_apply_l_step(b, 3);
            assert(x7 == apply_l(4, b));
            assert(x7 == apply_l(4, b));
            lemma_update_zero(x7);
            assert(x8 == bit_update8(x7));
            lemma_apply_l_step(b, 4);
            assert(x8 == apply_l(5, b));
            assert(x8 == apply_l(5, b));
            assert(table_value(4, data[3] as int) == apply_l(5, b));
        }
        else if p == 4 {
            assert(data[0] == 0);
            assert(data[1] == 0);
            assert(data[2] == 0);
            assert(data[3] == 0);
            assert(data[5] == 0);
            assert(data[6] == 0);
            assert(data[7] == 0);
            let b: u32 = data[4] as u32;
            let x0: u32 = 0u32;
            let x1: u32 = spec_byte_update(x0, data[0]);
            let x2: u32 = spec_byte_update(x1, data[1]);
            let x3: u32 = spec_byte_update(x2, data[2]);
            let x4: u32 = spec_byte_update(x3, data[3]);
            let x5: u32 = spec_byte_update(x4, data[4]);
            let x6: u32 = spec_byte_update(x5, data[5]);
            let x7: u32 = spec_byte_update(x6, data[6]);
            let x8: u32 = spec_byte_update(x7, data[7]);
            assert(x8 == spec_bitwise8(0, data));
            assert(x0 == 0);
            lemma_update_zero(0u32);
            assert(x1 == 0);
            assert(x1 == 0);
            lemma_update_zero(0u32);
            assert(x2 == 0);
            assert(x2 == 0);
            lemma_update_zero(0u32);
            assert(x3 == 0);
            assert(x3 == 0);
            lemma_update_zero(0u32);
            assert(x4 == 0);
            assert(x4 == 0);
            lemma_update_from_zero(data[4]);
            assert(x5 == bit_update8(b));
            assert(x5 == apply_l(1, b));
            lemma_update_zero(x5);
            assert(x6 == bit_update8(x5));
            lemma_apply_l_step(b, 1);
            assert(x6 == apply_l(2, b));
            assert(x6 == apply_l(2, b));
            lemma_update_zero(x6);
            assert(x7 == bit_update8(x6));
            lemma_apply_l_step(b, 2);
            assert(x7 == apply_l(3, b));
            assert(x7 == apply_l(3, b));
            lemma_update_zero(x7);
            assert(x8 == bit_update8(x7));
            lemma_apply_l_step(b, 3);
            assert(x8 == apply_l(4, b));
            assert(x8 == apply_l(4, b));
            assert(table_value(3, data[4] as int) == apply_l(4, b));
        }
        else if p == 5 {
            assert(data[0] == 0);
            assert(data[1] == 0);
            assert(data[2] == 0);
            assert(data[3] == 0);
            assert(data[4] == 0);
            assert(data[6] == 0);
            assert(data[7] == 0);
            let b: u32 = data[5] as u32;
            let x0: u32 = 0u32;
            let x1: u32 = spec_byte_update(x0, data[0]);
            let x2: u32 = spec_byte_update(x1, data[1]);
            let x3: u32 = spec_byte_update(x2, data[2]);
            let x4: u32 = spec_byte_update(x3, data[3]);
            let x5: u32 = spec_byte_update(x4, data[4]);
            let x6: u32 = spec_byte_update(x5, data[5]);
            let x7: u32 = spec_byte_update(x6, data[6]);
            let x8: u32 = spec_byte_update(x7, data[7]);
            assert(x8 == spec_bitwise8(0, data));
            assert(x0 == 0);
            lemma_update_zero(0u32);
            assert(x1 == 0);
            assert(x1 == 0);
            lemma_update_zero(0u32);
            assert(x2 == 0);
            assert(x2 == 0);
            lemma_update_zero(0u32);
            assert(x3 == 0);
            assert(x3 == 0);
            lemma_update_zero(0u32);
            assert(x4 == 0);
            assert(x4 == 0);
            lemma_update_zero(0u32);
            assert(x5 == 0);
            assert(x5 == 0);
            lemma_update_from_zero(data[5]);
            assert(x6 == bit_update8(b));
            assert(x6 == apply_l(1, b));
            lemma_update_zero(x6);
            assert(x7 == bit_update8(x6));
            lemma_apply_l_step(b, 1);
            assert(x7 == apply_l(2, b));
            assert(x7 == apply_l(2, b));
            lemma_update_zero(x7);
            assert(x8 == bit_update8(x7));
            lemma_apply_l_step(b, 2);
            assert(x8 == apply_l(3, b));
            assert(x8 == apply_l(3, b));
            assert(table_value(2, data[5] as int) == apply_l(3, b));
        }
        else if p == 6 {
            assert(data[0] == 0);
            assert(data[1] == 0);
            assert(data[2] == 0);
            assert(data[3] == 0);
            assert(data[4] == 0);
            assert(data[5] == 0);
            assert(data[7] == 0);
            let b: u32 = data[6] as u32;
            let x0: u32 = 0u32;
            let x1: u32 = spec_byte_update(x0, data[0]);
            let x2: u32 = spec_byte_update(x1, data[1]);
            let x3: u32 = spec_byte_update(x2, data[2]);
            let x4: u32 = spec_byte_update(x3, data[3]);
            let x5: u32 = spec_byte_update(x4, data[4]);
            let x6: u32 = spec_byte_update(x5, data[5]);
            let x7: u32 = spec_byte_update(x6, data[6]);
            let x8: u32 = spec_byte_update(x7, data[7]);
            assert(x8 == spec_bitwise8(0, data));
            assert(x0 == 0);
            lemma_update_zero(0u32);
            assert(x1 == 0);
            assert(x1 == 0);
            lemma_update_zero(0u32);
            assert(x2 == 0);
            assert(x2 == 0);
            lemma_update_zero(0u32);
            assert(x3 == 0);
            assert(x3 == 0);
            lemma_update_zero(0u32);
            assert(x4 == 0);
            assert(x4 == 0);
            lemma_update_zero(0u32);
            assert(x5 == 0);
            assert(x5 == 0);
            lemma_update_zero(0u32);
            assert(x6 == 0);
            assert(x6 == 0);
            lemma_update_from_zero(data[6]);
            assert(x7 == bit_update8(b));
            assert(x7 == apply_l(1, b));
            lemma_update_zero(x7);
            assert(x8 == bit_update8(x7));
            lemma_apply_l_step(b, 1);
            assert(x8 == apply_l(2, b));
            assert(x8 == apply_l(2, b));
            assert(table_value(1, data[6] as int) == apply_l(2, b));
        }
        else {
            assert(p == 7);
            assert(data[0] == 0);
            assert(data[1] == 0);
            assert(data[2] == 0);
            assert(data[3] == 0);
            assert(data[4] == 0);
            assert(data[5] == 0);
            assert(data[6] == 0);
            let b: u32 = data[7] as u32;
            let x0: u32 = 0u32;
            let x1: u32 = spec_byte_update(x0, data[0]);
            let x2: u32 = spec_byte_update(x1, data[1]);
            let x3: u32 = spec_byte_update(x2, data[2]);
            let x4: u32 = spec_byte_update(x3, data[3]);
            let x5: u32 = spec_byte_update(x4, data[4]);
            let x6: u32 = spec_byte_update(x5, data[5]);
            let x7: u32 = spec_byte_update(x6, data[6]);
            let x8: u32 = spec_byte_update(x7, data[7]);
            assert(x8 == spec_bitwise8(0, data));
            assert(x0 == 0);
            lemma_update_zero(0u32);
            assert(x1 == 0);
            assert(x1 == 0);
            lemma_update_zero(0u32);
            assert(x2 == 0);
            assert(x2 == 0);
            lemma_update_zero(0u32);
            assert(x3 == 0);
            assert(x3 == 0);
            lemma_update_zero(0u32);
            assert(x4 == 0);
            assert(x4 == 0);
            lemma_update_zero(0u32);
            assert(x5 == 0);
            assert(x5 == 0);
            lemma_update_zero(0u32);
            assert(x6 == 0);
            assert(x6 == 0);
            lemma_update_zero(0u32);
            assert(x7 == 0);
            assert(x7 == 0);
            lemma_update_from_zero(data[7]);
            assert(x8 == bit_update8(b));
            assert(x8 == apply_l(1, b));
            assert(table_value(0, data[7] as int) == apply_l(1, b));
        }
    }

    pub(crate) proof fn lemma_onehot_round(data: Seq<u8>, p: int)
        requires single_byte_word(data, p),
        ensures spec_slice_round(le_u64_at(data, 0)) == spec_bitwise8(0, data),
    {
        let w = le_u64_at(data, 0);
        assert(0 <= p < 8);
        assert(data.len() == 8);
        lemma_onehot_bitwise_p(data, p);
        lemma_word_byte(data, 0); lemma_word_byte(data, 1); lemma_word_byte(data, 2); lemma_word_byte(data, 3);
        lemma_word_byte(data, 4); lemma_word_byte(data, 5); lemma_word_byte(data, 6); lemma_word_byte(data, 7);
        if p == 0 {
            assert((((w >> 0) as u8) as int) == data[0] as int);
            table_entry(7, data[0] as int);
            assert(CRC32C_TABLES[7][(((w >> 0) as u8) as int)] == table_value(7, data[0] as int));
            assert(data[1] == 0);
            assert((((w >> 8) as u8) as int) == 0);
            lemma_table_zero(6);
            assert(CRC32C_TABLES[6][(((w >> 8) as u8) as int)] == 0);
            assert(data[2] == 0);
            assert((((w >> 16) as u8) as int) == 0);
            lemma_table_zero(5);
            assert(CRC32C_TABLES[5][(((w >> 16) as u8) as int)] == 0);
            assert(data[3] == 0);
            assert((((w >> 24) as u8) as int) == 0);
            lemma_table_zero(4);
            assert(CRC32C_TABLES[4][(((w >> 24) as u8) as int)] == 0);
            assert(data[4] == 0);
            assert((((w >> 32) as u8) as int) == 0);
            lemma_table_zero(3);
            assert(CRC32C_TABLES[3][(((w >> 32) as u8) as int)] == 0);
            assert(data[5] == 0);
            assert((((w >> 40) as u8) as int) == 0);
            lemma_table_zero(2);
            assert(CRC32C_TABLES[2][(((w >> 40) as u8) as int)] == 0);
            assert(data[6] == 0);
            assert((((w >> 48) as u8) as int) == 0);
            lemma_table_zero(1);
            assert(CRC32C_TABLES[1][(((w >> 48) as u8) as int)] == 0);
            assert(data[7] == 0);
            assert((((w >> 56) as u8) as int) == 0);
            lemma_table_zero(0);
            assert(CRC32C_TABLES[0][(((w >> 56) as u8) as int)] == 0);
            let t0: u32 = CRC32C_TABLES[7][(((w >> 0) as u8) as int)];
            let t1: u32 = CRC32C_TABLES[6][(((w >> 8) as u8) as int)];
            let t2: u32 = CRC32C_TABLES[5][(((w >> 16) as u8) as int)];
            let t3: u32 = CRC32C_TABLES[4][(((w >> 24) as u8) as int)];
            let t4: u32 = CRC32C_TABLES[3][(((w >> 32) as u8) as int)];
            let t5: u32 = CRC32C_TABLES[2][(((w >> 40) as u8) as int)];
            let t6: u32 = CRC32C_TABLES[1][(((w >> 48) as u8) as int)];
            let t7: u32 = CRC32C_TABLES[0][(((w >> 56) as u8) as int)];
            let s: u32 = table_value((7-p) as nat, data[p] as int);
            assert(t0 == s);
            assert(t1 == 0u32);
            assert(t2 == 0u32);
            assert(t3 == 0u32);
            assert(t4 == 0u32);
            assert(t5 == 0u32);
            assert(t6 == 0u32);
            assert(t7 == 0u32);
            assert(spec_slice_round(w) == t0 ^ t1 ^ t2 ^ t3 ^ t4 ^ t5 ^ t6 ^ t7);
            assert((s ^ 0u32 ^ 0u32 ^ 0u32 ^ 0u32 ^ 0u32 ^ 0u32 ^ 0u32) == s) by (bit_vector);
            assert(spec_slice_round(w) == s);
        }
        else if p == 1 {
            assert(data[0] == 0);
            assert((((w >> 0) as u8) as int) == 0);
            lemma_table_zero(7);
            assert(CRC32C_TABLES[7][(((w >> 0) as u8) as int)] == 0);
            assert((((w >> 8) as u8) as int) == data[1] as int);
            table_entry(6, data[1] as int);
            assert(CRC32C_TABLES[6][(((w >> 8) as u8) as int)] == table_value(6, data[1] as int));
            assert(data[2] == 0);
            assert((((w >> 16) as u8) as int) == 0);
            lemma_table_zero(5);
            assert(CRC32C_TABLES[5][(((w >> 16) as u8) as int)] == 0);
            assert(data[3] == 0);
            assert((((w >> 24) as u8) as int) == 0);
            lemma_table_zero(4);
            assert(CRC32C_TABLES[4][(((w >> 24) as u8) as int)] == 0);
            assert(data[4] == 0);
            assert((((w >> 32) as u8) as int) == 0);
            lemma_table_zero(3);
            assert(CRC32C_TABLES[3][(((w >> 32) as u8) as int)] == 0);
            assert(data[5] == 0);
            assert((((w >> 40) as u8) as int) == 0);
            lemma_table_zero(2);
            assert(CRC32C_TABLES[2][(((w >> 40) as u8) as int)] == 0);
            assert(data[6] == 0);
            assert((((w >> 48) as u8) as int) == 0);
            lemma_table_zero(1);
            assert(CRC32C_TABLES[1][(((w >> 48) as u8) as int)] == 0);
            assert(data[7] == 0);
            assert((((w >> 56) as u8) as int) == 0);
            lemma_table_zero(0);
            assert(CRC32C_TABLES[0][(((w >> 56) as u8) as int)] == 0);
            let t0: u32 = CRC32C_TABLES[7][(((w >> 0) as u8) as int)];
            let t1: u32 = CRC32C_TABLES[6][(((w >> 8) as u8) as int)];
            let t2: u32 = CRC32C_TABLES[5][(((w >> 16) as u8) as int)];
            let t3: u32 = CRC32C_TABLES[4][(((w >> 24) as u8) as int)];
            let t4: u32 = CRC32C_TABLES[3][(((w >> 32) as u8) as int)];
            let t5: u32 = CRC32C_TABLES[2][(((w >> 40) as u8) as int)];
            let t6: u32 = CRC32C_TABLES[1][(((w >> 48) as u8) as int)];
            let t7: u32 = CRC32C_TABLES[0][(((w >> 56) as u8) as int)];
            let s: u32 = table_value((7-p) as nat, data[p] as int);
            assert(t0 == 0u32);
            assert(t1 == s);
            assert(t2 == 0u32);
            assert(t3 == 0u32);
            assert(t4 == 0u32);
            assert(t5 == 0u32);
            assert(t6 == 0u32);
            assert(t7 == 0u32);
            assert(spec_slice_round(w) == t0 ^ t1 ^ t2 ^ t3 ^ t4 ^ t5 ^ t6 ^ t7);
            assert((0u32 ^ s ^ 0u32 ^ 0u32 ^ 0u32 ^ 0u32 ^ 0u32 ^ 0u32) == s) by (bit_vector);
            assert(spec_slice_round(w) == s);
        }
        else if p == 2 {
            assert(data[0] == 0);
            assert((((w >> 0) as u8) as int) == 0);
            lemma_table_zero(7);
            assert(CRC32C_TABLES[7][(((w >> 0) as u8) as int)] == 0);
            assert(data[1] == 0);
            assert((((w >> 8) as u8) as int) == 0);
            lemma_table_zero(6);
            assert(CRC32C_TABLES[6][(((w >> 8) as u8) as int)] == 0);
            assert((((w >> 16) as u8) as int) == data[2] as int);
            table_entry(5, data[2] as int);
            assert(CRC32C_TABLES[5][(((w >> 16) as u8) as int)] == table_value(5, data[2] as int));
            assert(data[3] == 0);
            assert((((w >> 24) as u8) as int) == 0);
            lemma_table_zero(4);
            assert(CRC32C_TABLES[4][(((w >> 24) as u8) as int)] == 0);
            assert(data[4] == 0);
            assert((((w >> 32) as u8) as int) == 0);
            lemma_table_zero(3);
            assert(CRC32C_TABLES[3][(((w >> 32) as u8) as int)] == 0);
            assert(data[5] == 0);
            assert((((w >> 40) as u8) as int) == 0);
            lemma_table_zero(2);
            assert(CRC32C_TABLES[2][(((w >> 40) as u8) as int)] == 0);
            assert(data[6] == 0);
            assert((((w >> 48) as u8) as int) == 0);
            lemma_table_zero(1);
            assert(CRC32C_TABLES[1][(((w >> 48) as u8) as int)] == 0);
            assert(data[7] == 0);
            assert((((w >> 56) as u8) as int) == 0);
            lemma_table_zero(0);
            assert(CRC32C_TABLES[0][(((w >> 56) as u8) as int)] == 0);
            let t0: u32 = CRC32C_TABLES[7][(((w >> 0) as u8) as int)];
            let t1: u32 = CRC32C_TABLES[6][(((w >> 8) as u8) as int)];
            let t2: u32 = CRC32C_TABLES[5][(((w >> 16) as u8) as int)];
            let t3: u32 = CRC32C_TABLES[4][(((w >> 24) as u8) as int)];
            let t4: u32 = CRC32C_TABLES[3][(((w >> 32) as u8) as int)];
            let t5: u32 = CRC32C_TABLES[2][(((w >> 40) as u8) as int)];
            let t6: u32 = CRC32C_TABLES[1][(((w >> 48) as u8) as int)];
            let t7: u32 = CRC32C_TABLES[0][(((w >> 56) as u8) as int)];
            let s: u32 = table_value((7-p) as nat, data[p] as int);
            assert(t0 == 0u32);
            assert(t1 == 0u32);
            assert(t2 == s);
            assert(t3 == 0u32);
            assert(t4 == 0u32);
            assert(t5 == 0u32);
            assert(t6 == 0u32);
            assert(t7 == 0u32);
            assert(spec_slice_round(w) == t0 ^ t1 ^ t2 ^ t3 ^ t4 ^ t5 ^ t6 ^ t7);
            assert((0u32 ^ 0u32 ^ s ^ 0u32 ^ 0u32 ^ 0u32 ^ 0u32 ^ 0u32) == s) by (bit_vector);
            assert(spec_slice_round(w) == s);
        }
        else if p == 3 {
            assert(data[0] == 0);
            assert((((w >> 0) as u8) as int) == 0);
            lemma_table_zero(7);
            assert(CRC32C_TABLES[7][(((w >> 0) as u8) as int)] == 0);
            assert(data[1] == 0);
            assert((((w >> 8) as u8) as int) == 0);
            lemma_table_zero(6);
            assert(CRC32C_TABLES[6][(((w >> 8) as u8) as int)] == 0);
            assert(data[2] == 0);
            assert((((w >> 16) as u8) as int) == 0);
            lemma_table_zero(5);
            assert(CRC32C_TABLES[5][(((w >> 16) as u8) as int)] == 0);
            assert((((w >> 24) as u8) as int) == data[3] as int);
            table_entry(4, data[3] as int);
            assert(CRC32C_TABLES[4][(((w >> 24) as u8) as int)] == table_value(4, data[3] as int));
            assert(data[4] == 0);
            assert((((w >> 32) as u8) as int) == 0);
            lemma_table_zero(3);
            assert(CRC32C_TABLES[3][(((w >> 32) as u8) as int)] == 0);
            assert(data[5] == 0);
            assert((((w >> 40) as u8) as int) == 0);
            lemma_table_zero(2);
            assert(CRC32C_TABLES[2][(((w >> 40) as u8) as int)] == 0);
            assert(data[6] == 0);
            assert((((w >> 48) as u8) as int) == 0);
            lemma_table_zero(1);
            assert(CRC32C_TABLES[1][(((w >> 48) as u8) as int)] == 0);
            assert(data[7] == 0);
            assert((((w >> 56) as u8) as int) == 0);
            lemma_table_zero(0);
            assert(CRC32C_TABLES[0][(((w >> 56) as u8) as int)] == 0);
            let t0: u32 = CRC32C_TABLES[7][(((w >> 0) as u8) as int)];
            let t1: u32 = CRC32C_TABLES[6][(((w >> 8) as u8) as int)];
            let t2: u32 = CRC32C_TABLES[5][(((w >> 16) as u8) as int)];
            let t3: u32 = CRC32C_TABLES[4][(((w >> 24) as u8) as int)];
            let t4: u32 = CRC32C_TABLES[3][(((w >> 32) as u8) as int)];
            let t5: u32 = CRC32C_TABLES[2][(((w >> 40) as u8) as int)];
            let t6: u32 = CRC32C_TABLES[1][(((w >> 48) as u8) as int)];
            let t7: u32 = CRC32C_TABLES[0][(((w >> 56) as u8) as int)];
            let s: u32 = table_value((7-p) as nat, data[p] as int);
            assert(t0 == 0u32);
            assert(t1 == 0u32);
            assert(t2 == 0u32);
            assert(t3 == s);
            assert(t4 == 0u32);
            assert(t5 == 0u32);
            assert(t6 == 0u32);
            assert(t7 == 0u32);
            assert(spec_slice_round(w) == t0 ^ t1 ^ t2 ^ t3 ^ t4 ^ t5 ^ t6 ^ t7);
            assert((0u32 ^ 0u32 ^ 0u32 ^ s ^ 0u32 ^ 0u32 ^ 0u32 ^ 0u32) == s) by (bit_vector);
            assert(spec_slice_round(w) == s);
        }
        else if p == 4 {
            assert(data[0] == 0);
            assert((((w >> 0) as u8) as int) == 0);
            lemma_table_zero(7);
            assert(CRC32C_TABLES[7][(((w >> 0) as u8) as int)] == 0);
            assert(data[1] == 0);
            assert((((w >> 8) as u8) as int) == 0);
            lemma_table_zero(6);
            assert(CRC32C_TABLES[6][(((w >> 8) as u8) as int)] == 0);
            assert(data[2] == 0);
            assert((((w >> 16) as u8) as int) == 0);
            lemma_table_zero(5);
            assert(CRC32C_TABLES[5][(((w >> 16) as u8) as int)] == 0);
            assert(data[3] == 0);
            assert((((w >> 24) as u8) as int) == 0);
            lemma_table_zero(4);
            assert(CRC32C_TABLES[4][(((w >> 24) as u8) as int)] == 0);
            assert((((w >> 32) as u8) as int) == data[4] as int);
            table_entry(3, data[4] as int);
            assert(CRC32C_TABLES[3][(((w >> 32) as u8) as int)] == table_value(3, data[4] as int));
            assert(data[5] == 0);
            assert((((w >> 40) as u8) as int) == 0);
            lemma_table_zero(2);
            assert(CRC32C_TABLES[2][(((w >> 40) as u8) as int)] == 0);
            assert(data[6] == 0);
            assert((((w >> 48) as u8) as int) == 0);
            lemma_table_zero(1);
            assert(CRC32C_TABLES[1][(((w >> 48) as u8) as int)] == 0);
            assert(data[7] == 0);
            assert((((w >> 56) as u8) as int) == 0);
            lemma_table_zero(0);
            assert(CRC32C_TABLES[0][(((w >> 56) as u8) as int)] == 0);
            let t0: u32 = CRC32C_TABLES[7][(((w >> 0) as u8) as int)];
            let t1: u32 = CRC32C_TABLES[6][(((w >> 8) as u8) as int)];
            let t2: u32 = CRC32C_TABLES[5][(((w >> 16) as u8) as int)];
            let t3: u32 = CRC32C_TABLES[4][(((w >> 24) as u8) as int)];
            let t4: u32 = CRC32C_TABLES[3][(((w >> 32) as u8) as int)];
            let t5: u32 = CRC32C_TABLES[2][(((w >> 40) as u8) as int)];
            let t6: u32 = CRC32C_TABLES[1][(((w >> 48) as u8) as int)];
            let t7: u32 = CRC32C_TABLES[0][(((w >> 56) as u8) as int)];
            let s: u32 = table_value((7-p) as nat, data[p] as int);
            assert(t0 == 0u32);
            assert(t1 == 0u32);
            assert(t2 == 0u32);
            assert(t3 == 0u32);
            assert(t4 == s);
            assert(t5 == 0u32);
            assert(t6 == 0u32);
            assert(t7 == 0u32);
            assert(spec_slice_round(w) == t0 ^ t1 ^ t2 ^ t3 ^ t4 ^ t5 ^ t6 ^ t7);
            assert((0u32 ^ 0u32 ^ 0u32 ^ 0u32 ^ s ^ 0u32 ^ 0u32 ^ 0u32) == s) by (bit_vector);
            assert(spec_slice_round(w) == s);
        }
        else if p == 5 {
            assert(data[0] == 0);
            assert((((w >> 0) as u8) as int) == 0);
            lemma_table_zero(7);
            assert(CRC32C_TABLES[7][(((w >> 0) as u8) as int)] == 0);
            assert(data[1] == 0);
            assert((((w >> 8) as u8) as int) == 0);
            lemma_table_zero(6);
            assert(CRC32C_TABLES[6][(((w >> 8) as u8) as int)] == 0);
            assert(data[2] == 0);
            assert((((w >> 16) as u8) as int) == 0);
            lemma_table_zero(5);
            assert(CRC32C_TABLES[5][(((w >> 16) as u8) as int)] == 0);
            assert(data[3] == 0);
            assert((((w >> 24) as u8) as int) == 0);
            lemma_table_zero(4);
            assert(CRC32C_TABLES[4][(((w >> 24) as u8) as int)] == 0);
            assert(data[4] == 0);
            assert((((w >> 32) as u8) as int) == 0);
            lemma_table_zero(3);
            assert(CRC32C_TABLES[3][(((w >> 32) as u8) as int)] == 0);
            assert((((w >> 40) as u8) as int) == data[5] as int);
            table_entry(2, data[5] as int);
            assert(CRC32C_TABLES[2][(((w >> 40) as u8) as int)] == table_value(2, data[5] as int));
            assert(data[6] == 0);
            assert((((w >> 48) as u8) as int) == 0);
            lemma_table_zero(1);
            assert(CRC32C_TABLES[1][(((w >> 48) as u8) as int)] == 0);
            assert(data[7] == 0);
            assert((((w >> 56) as u8) as int) == 0);
            lemma_table_zero(0);
            assert(CRC32C_TABLES[0][(((w >> 56) as u8) as int)] == 0);
            let t0: u32 = CRC32C_TABLES[7][(((w >> 0) as u8) as int)];
            let t1: u32 = CRC32C_TABLES[6][(((w >> 8) as u8) as int)];
            let t2: u32 = CRC32C_TABLES[5][(((w >> 16) as u8) as int)];
            let t3: u32 = CRC32C_TABLES[4][(((w >> 24) as u8) as int)];
            let t4: u32 = CRC32C_TABLES[3][(((w >> 32) as u8) as int)];
            let t5: u32 = CRC32C_TABLES[2][(((w >> 40) as u8) as int)];
            let t6: u32 = CRC32C_TABLES[1][(((w >> 48) as u8) as int)];
            let t7: u32 = CRC32C_TABLES[0][(((w >> 56) as u8) as int)];
            let s: u32 = table_value((7-p) as nat, data[p] as int);
            assert(t0 == 0u32);
            assert(t1 == 0u32);
            assert(t2 == 0u32);
            assert(t3 == 0u32);
            assert(t4 == 0u32);
            assert(t5 == s);
            assert(t6 == 0u32);
            assert(t7 == 0u32);
            assert(spec_slice_round(w) == t0 ^ t1 ^ t2 ^ t3 ^ t4 ^ t5 ^ t6 ^ t7);
            assert((0u32 ^ 0u32 ^ 0u32 ^ 0u32 ^ 0u32 ^ s ^ 0u32 ^ 0u32) == s) by (bit_vector);
            assert(spec_slice_round(w) == s);
        }
        else if p == 6 {
            assert(data[0] == 0);
            assert((((w >> 0) as u8) as int) == 0);
            lemma_table_zero(7);
            assert(CRC32C_TABLES[7][(((w >> 0) as u8) as int)] == 0);
            assert(data[1] == 0);
            assert((((w >> 8) as u8) as int) == 0);
            lemma_table_zero(6);
            assert(CRC32C_TABLES[6][(((w >> 8) as u8) as int)] == 0);
            assert(data[2] == 0);
            assert((((w >> 16) as u8) as int) == 0);
            lemma_table_zero(5);
            assert(CRC32C_TABLES[5][(((w >> 16) as u8) as int)] == 0);
            assert(data[3] == 0);
            assert((((w >> 24) as u8) as int) == 0);
            lemma_table_zero(4);
            assert(CRC32C_TABLES[4][(((w >> 24) as u8) as int)] == 0);
            assert(data[4] == 0);
            assert((((w >> 32) as u8) as int) == 0);
            lemma_table_zero(3);
            assert(CRC32C_TABLES[3][(((w >> 32) as u8) as int)] == 0);
            assert(data[5] == 0);
            assert((((w >> 40) as u8) as int) == 0);
            lemma_table_zero(2);
            assert(CRC32C_TABLES[2][(((w >> 40) as u8) as int)] == 0);
            assert((((w >> 48) as u8) as int) == data[6] as int);
            table_entry(1, data[6] as int);
            assert(CRC32C_TABLES[1][(((w >> 48) as u8) as int)] == table_value(1, data[6] as int));
            assert(data[7] == 0);
            assert((((w >> 56) as u8) as int) == 0);
            lemma_table_zero(0);
            assert(CRC32C_TABLES[0][(((w >> 56) as u8) as int)] == 0);
            let t0: u32 = CRC32C_TABLES[7][(((w >> 0) as u8) as int)];
            let t1: u32 = CRC32C_TABLES[6][(((w >> 8) as u8) as int)];
            let t2: u32 = CRC32C_TABLES[5][(((w >> 16) as u8) as int)];
            let t3: u32 = CRC32C_TABLES[4][(((w >> 24) as u8) as int)];
            let t4: u32 = CRC32C_TABLES[3][(((w >> 32) as u8) as int)];
            let t5: u32 = CRC32C_TABLES[2][(((w >> 40) as u8) as int)];
            let t6: u32 = CRC32C_TABLES[1][(((w >> 48) as u8) as int)];
            let t7: u32 = CRC32C_TABLES[0][(((w >> 56) as u8) as int)];
            let s: u32 = table_value((7-p) as nat, data[p] as int);
            assert(t0 == 0u32);
            assert(t1 == 0u32);
            assert(t2 == 0u32);
            assert(t3 == 0u32);
            assert(t4 == 0u32);
            assert(t5 == 0u32);
            assert(t6 == s);
            assert(t7 == 0u32);
            assert(spec_slice_round(w) == t0 ^ t1 ^ t2 ^ t3 ^ t4 ^ t5 ^ t6 ^ t7);
            assert((0u32 ^ 0u32 ^ 0u32 ^ 0u32 ^ 0u32 ^ 0u32 ^ s ^ 0u32) == s) by (bit_vector);
            assert(spec_slice_round(w) == s);
        }
        else {
            assert(p == 7);
            assert(data[0] == 0);
            assert((((w >> 0) as u8) as int) == 0);
            lemma_table_zero(7);
            assert(CRC32C_TABLES[7][(((w >> 0) as u8) as int)] == 0);
            assert(data[1] == 0);
            assert((((w >> 8) as u8) as int) == 0);
            lemma_table_zero(6);
            assert(CRC32C_TABLES[6][(((w >> 8) as u8) as int)] == 0);
            assert(data[2] == 0);
            assert((((w >> 16) as u8) as int) == 0);
            lemma_table_zero(5);
            assert(CRC32C_TABLES[5][(((w >> 16) as u8) as int)] == 0);
            assert(data[3] == 0);
            assert((((w >> 24) as u8) as int) == 0);
            lemma_table_zero(4);
            assert(CRC32C_TABLES[4][(((w >> 24) as u8) as int)] == 0);
            assert(data[4] == 0);
            assert((((w >> 32) as u8) as int) == 0);
            lemma_table_zero(3);
            assert(CRC32C_TABLES[3][(((w >> 32) as u8) as int)] == 0);
            assert(data[5] == 0);
            assert((((w >> 40) as u8) as int) == 0);
            lemma_table_zero(2);
            assert(CRC32C_TABLES[2][(((w >> 40) as u8) as int)] == 0);
            assert(data[6] == 0);
            assert((((w >> 48) as u8) as int) == 0);
            lemma_table_zero(1);
            assert(CRC32C_TABLES[1][(((w >> 48) as u8) as int)] == 0);
            assert((((w >> 56) as u8) as int) == data[7] as int);
            table_entry(0, data[7] as int);
            assert(CRC32C_TABLES[0][(((w >> 56) as u8) as int)] == table_value(0, data[7] as int));
            let t0: u32 = CRC32C_TABLES[7][(((w >> 0) as u8) as int)];
            let t1: u32 = CRC32C_TABLES[6][(((w >> 8) as u8) as int)];
            let t2: u32 = CRC32C_TABLES[5][(((w >> 16) as u8) as int)];
            let t3: u32 = CRC32C_TABLES[4][(((w >> 24) as u8) as int)];
            let t4: u32 = CRC32C_TABLES[3][(((w >> 32) as u8) as int)];
            let t5: u32 = CRC32C_TABLES[2][(((w >> 40) as u8) as int)];
            let t6: u32 = CRC32C_TABLES[1][(((w >> 48) as u8) as int)];
            let t7: u32 = CRC32C_TABLES[0][(((w >> 56) as u8) as int)];
            let s: u32 = table_value((7-p) as nat, data[p] as int);
            assert(t0 == 0u32);
            assert(t1 == 0u32);
            assert(t2 == 0u32);
            assert(t3 == 0u32);
            assert(t4 == 0u32);
            assert(t5 == 0u32);
            assert(t6 == 0u32);
            assert(t7 == s);
            assert(spec_slice_round(w) == t0 ^ t1 ^ t2 ^ t3 ^ t4 ^ t5 ^ t6 ^ t7);
            assert((0u32 ^ 0u32 ^ 0u32 ^ 0u32 ^ 0u32 ^ 0u32 ^ 0u32 ^ s) == s) by (bit_vector);
            assert(spec_slice_round(w) == s);
        }
    }

    pub(crate) proof fn lemma_onehot_round_any(data: Seq<u8>)
        requires single_byte_word_any(data),
        ensures spec_slice_round(le_u64_at(data, 0)) == spec_bitwise8(0, data),
    {
        lemma_onehot_round_any_cases(data);
    }

    proof fn lemma_onehot_round_any_cases(data: Seq<u8>)
        requires single_byte_word_any(data),
        ensures spec_slice_round(le_u64_at(data, 0)) == spec_bitwise8(0, data),
    {
        if data[1] == 0 && data[2] == 0 && data[3] == 0 && data[4] == 0
            && data[5] == 0 && data[6] == 0 && data[7] == 0 {
            assert forall|j: int| 0 <= j < 8 && j != 0 implies data[j] == 0 by {
                if j == 1 { assert(data[1] == 0); }
                else if j == 2 { assert(data[2] == 0); }
                else if j == 3 { assert(data[3] == 0); }
                else if j == 4 { assert(data[4] == 0); }
                else if j == 5 { assert(data[5] == 0); }
                else if j == 6 { assert(data[6] == 0); }
                else { assert(j == 7); assert(data[7] == 0); }
            }
            assert(single_byte_word(data, 0));
            lemma_onehot_round(data, 0);
        } else if data[0] == 0 && data[2] == 0 && data[3] == 0 && data[4] == 0
            && data[5] == 0 && data[6] == 0 && data[7] == 0 {
            assert forall|j: int| 0 <= j < 8 && j != 1 implies data[j] == 0 by {
                if j == 0 { assert(data[0] == 0); }
                else if j == 2 { assert(data[2] == 0); }
                else if j == 3 { assert(data[3] == 0); }
                else if j == 4 { assert(data[4] == 0); }
                else if j == 5 { assert(data[5] == 0); }
                else if j == 6 { assert(data[6] == 0); }
                else { assert(j == 7); assert(data[7] == 0); }
            }
            assert(single_byte_word(data, 1));
            lemma_onehot_round(data, 1);
        } else if data[0] == 0 && data[1] == 0 && data[3] == 0 && data[4] == 0
            && data[5] == 0 && data[6] == 0 && data[7] == 0 {
            assert forall|j: int| 0 <= j < 8 && j != 2 implies data[j] == 0 by {
                if j == 0 { assert(data[0] == 0); }
                else if j == 1 { assert(data[1] == 0); }
                else if j == 3 { assert(data[3] == 0); }
                else if j == 4 { assert(data[4] == 0); }
                else if j == 5 { assert(data[5] == 0); }
                else if j == 6 { assert(data[6] == 0); }
                else { assert(j == 7); assert(data[7] == 0); }
            }
            assert(single_byte_word(data, 2));
            lemma_onehot_round(data, 2);
        } else if data[0] == 0 && data[1] == 0 && data[2] == 0 && data[4] == 0
            && data[5] == 0 && data[6] == 0 && data[7] == 0 {
            assert forall|j: int| 0 <= j < 8 && j != 3 implies data[j] == 0 by {
                if j == 0 { assert(data[0] == 0); }
                else if j == 1 { assert(data[1] == 0); }
                else if j == 2 { assert(data[2] == 0); }
                else if j == 4 { assert(data[4] == 0); }
                else if j == 5 { assert(data[5] == 0); }
                else if j == 6 { assert(data[6] == 0); }
                else { assert(j == 7); assert(data[7] == 0); }
            }
            assert(single_byte_word(data, 3));
            lemma_onehot_round(data, 3);
        } else if data[0] == 0 && data[1] == 0 && data[2] == 0 && data[3] == 0
            && data[5] == 0 && data[6] == 0 && data[7] == 0 {
            assert forall|j: int| 0 <= j < 8 && j != 4 implies data[j] == 0 by {
                if j == 0 { assert(data[0] == 0); }
                else if j == 1 { assert(data[1] == 0); }
                else if j == 2 { assert(data[2] == 0); }
                else if j == 3 { assert(data[3] == 0); }
                else if j == 5 { assert(data[5] == 0); }
                else if j == 6 { assert(data[6] == 0); }
                else { assert(j == 7); assert(data[7] == 0); }
            }
            assert(single_byte_word(data, 4));
            lemma_onehot_round(data, 4);
        } else if data[0] == 0 && data[1] == 0 && data[2] == 0 && data[3] == 0
            && data[4] == 0 && data[6] == 0 && data[7] == 0 {
            assert forall|j: int| 0 <= j < 8 && j != 5 implies data[j] == 0 by {
                if j == 0 { assert(data[0] == 0); }
                else if j == 1 { assert(data[1] == 0); }
                else if j == 2 { assert(data[2] == 0); }
                else if j == 3 { assert(data[3] == 0); }
                else if j == 4 { assert(data[4] == 0); }
                else if j == 6 { assert(data[6] == 0); }
                else { assert(j == 7); assert(data[7] == 0); }
            }
            assert(single_byte_word(data, 5));
            lemma_onehot_round(data, 5);
        } else if data[0] == 0 && data[1] == 0 && data[2] == 0 && data[3] == 0
            && data[4] == 0 && data[5] == 0 && data[7] == 0 {
            assert forall|j: int| 0 <= j < 8 && j != 6 implies data[j] == 0 by {
                if j == 0 { assert(data[0] == 0); }
                else if j == 1 { assert(data[1] == 0); }
                else if j == 2 { assert(data[2] == 0); }
                else if j == 3 { assert(data[3] == 0); }
                else if j == 4 { assert(data[4] == 0); }
                else if j == 5 { assert(data[5] == 0); }
                else { assert(j == 7); assert(data[7] == 0); }
            }
            assert(single_byte_word(data, 6));
            lemma_onehot_round(data, 6);
        } else {
            assert(data[0] == 0 && data[1] == 0 && data[2] == 0 && data[3] == 0
                && data[4] == 0 && data[5] == 0 && data[6] == 0);
            assert forall|j: int| 0 <= j < 8 && j != 7 implies data[j] == 0 by {
                if j == 0 { assert(data[0] == 0); }
                else if j == 1 { assert(data[1] == 0); }
                else if j == 2 { assert(data[2] == 0); }
                else if j == 3 { assert(data[3] == 0); }
                else if j == 4 { assert(data[4] == 0); }
                else if j == 5 { assert(data[5] == 0); }
                else { assert(j == 6); assert(data[6] == 0); }
            }
            assert(single_byte_word(data, 7));
            lemma_onehot_round(data, 7);
        }
    }

    pub(crate) proof fn software_crc32c_tail_step_equals_bitwise_definition()
        ensures
            forall|seed: u32, byte: u8| spec_byte_step(seed, byte) == spec_byte_update(seed, byte),
    {
        assert forall|seed: u32, byte: u8| spec_byte_step(seed, byte) == spec_byte_update(seed, byte) by {
            lemma_tail_step(seed, byte);
        }
    }

    pub(crate) proof fn software_crc32c_tables_equal_bitwise_definition()
        ensures
            forall|t: int, i: int| 0 <= t < 8 && 0 <= i < 256 ==>
                CRC32C_TABLES[t][i] == table_value(t as nat, i),
    {
        assert forall|t: int, i: int| 0 <= t < 8 && 0 <= i < 256 implies
            CRC32C_TABLES[t][i] == table_value(t as nat, i) by {
            table_entry(t, i);
        }
    }

} // verus!
