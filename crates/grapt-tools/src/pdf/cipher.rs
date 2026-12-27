//! Legacy primitives for reading Standard Security Handler revisions 2–4.
//! Kept private to PDF interoperability. No encryption or password API.
use super::PdfError;

pub(super) fn md5(input: &[u8]) -> [u8; 16] {
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];
    const SHIFT: [[u32; 4]; 4] = [
        [7, 12, 17, 22],
        [5, 9, 14, 20],
        [4, 11, 16, 23],
        [6, 10, 15, 21],
    ];
    let mut padded = input.to_vec();
    padded.push(128);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&(input.len() as u64 * 8).to_le_bytes());
    let mut state = [0x67452301u32, 0xefcdab89, 0x98badcfe, 0x10325476];
    for chunk in padded.chunks_exact(64) {
        let mut words = [0; 16];
        for (word, x) in words.iter_mut().zip(chunk.chunks_exact(4)) {
            *word = u32::from_le_bytes([x[0], x[1], x[2], x[3]]);
        }
        let [mut a, mut b, mut c, mut d] = state;
        for (i, &constant) in K.iter().enumerate() {
            let (f, g) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((b & d) | (c & !d), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let x = a
                .wrapping_add(f)
                .wrapping_add(constant)
                .wrapping_add(words[g]);
            (a, b, c, d) = (d, b.wrapping_add(x.rotate_left(SHIFT[i / 16][i % 4])), b, c);
        }
        for (word, n) in state.iter_mut().zip([a, b, c, d]) {
            *word = word.wrapping_add(n);
        }
    }
    let mut digest = [0; 16];
    for (dst, word) in digest.chunks_exact_mut(4).zip(state) {
        dst.copy_from_slice(&word.to_le_bytes());
    }
    digest
}

pub(super) fn rc4_schedule(key: &[u8]) -> Result<[u8; 256], PdfError> {
    if key.is_empty() {
        return Err(PdfError::Encrypted);
    }
    let mut s: [u8; 256] = std::array::from_fn(|i| i as u8);
    let mut j = 0usize;
    for i in 0..256 {
        j = (j + usize::from(s[i]) + usize::from(key[i % key.len()])) % 256;
        s.swap(i, j);
    }
    Ok(s)
}

pub(super) fn rc4(mut s: [u8; 256], data: &mut [u8]) {
    let mut j = 0;
    for (n, byte) in data.iter_mut().enumerate() {
        let i = (n + 1) % 256;
        j = (j + usize::from(s[i])) % 256;
        s.swap(i, j);
        *byte ^= s[usize::from(s[i].wrapping_add(s[j]))];
    }
}

const fn xtime(x: u8) -> u8 {
    (x << 1) ^ if x & 128 != 0 { 0x1b } else { 0 }
}

const fn multiply(mut a: u8, mut b: u8) -> u8 {
    let mut product = 0;
    while b != 0 {
        if b & 1 != 0 {
            product ^= a;
        }
        b >>= 1;
        a = xtime(a);
    }
    product
}

// FIPS 197 byte substitution: multiplicative inverse and affine transform.
const SBOX: ([u8; 256], [u8; 256]) = {
    let (mut forward, mut inverse) = ([0; 256], [0; 256]);
    let mut i = 0;
    while i < 256 {
        let mut p = i as u8;
        let mut x = 1;
        let mut n = 254;
        while n != 0 {
            if n & 1 != 0 {
                x = multiply(x, p);
            }
            p = multiply(p, p);
            n >>= 1;
        }
        let y =
            x ^ x.rotate_left(1) ^ x.rotate_left(2) ^ x.rotate_left(3) ^ x.rotate_left(4) ^ 0x63;
        forward[i] = y;
        inverse[y as usize] = i as u8;
        i += 1;
    }
    (forward, inverse)
};

pub(super) fn aes_schedule(key: [u8; 16]) -> [[u8; 16]; 11] {
    let mut keys = [[0; 16]; 11];
    keys[0] = key;
    let mut rcon = 1;
    for round in 1..=10 {
        let prev = keys[round - 1];
        let mut next = prev;
        for i in 0..4 {
            next[i] ^= SBOX.0[usize::from(prev[12 + (i + 1) % 4])];
        }
        next[0] ^= rcon;
        rcon = xtime(rcon);
        for i in 4..16 {
            next[i] ^= next[i - 4];
        }
        keys[round] = next;
    }
    keys
}

fn inverse_mix(column: &mut [u8]) {
    // Precondition a column so the forward mix implements its inverse.
    let even = xtime(xtime(column[0] ^ column[2]));
    let odd = xtime(xtime(column[1] ^ column[3]));
    column[0] ^= even;
    column[2] ^= even;
    column[1] ^= odd;
    column[3] ^= odd;
    let xor = column[0] ^ column[1] ^ column[2] ^ column[3];
    let first = column[0];
    for i in 0..4 {
        let next = column.get(i + 1).copied().unwrap_or(first);
        column[i] ^= xor ^ xtime(column[i] ^ next);
    }
}

pub(super) fn aes_cbc(keys: &[[u8; 16]; 11], data: &mut Vec<u8>) -> Result<(), PdfError> {
    if data.is_empty() {
        return Ok(());
    }
    if data.len() < 32 || !data.len().is_multiple_of(16) {
        return Err(PdfError::Malformed("invalid AES stream length"));
    }
    let mut prev = [0; 16];
    prev.copy_from_slice(&data[..16]);
    for block in data[16..].chunks_exact_mut(16) {
        let mut state = [0; 16];
        state.copy_from_slice(block);
        for round in (0..=10).rev() {
            for (byte, k) in state.iter_mut().zip(keys[round]) {
                *byte ^= k;
            }
            if round == 0 {
                break;
            }
            if round != 10 {
                for column in state.chunks_exact_mut(4) {
                    inverse_mix(column);
                }
            }
            state =
                std::array::from_fn(|i| SBOX.1[usize::from(state[(i + 16 - 4 * (i % 4)) % 16])]);
        }
        for i in 0..16 {
            let cipher = block[i];
            block[i] = state[i] ^ prev[i];
            prev[i] = cipher;
        }
    }
    let pad = usize::from(data[data.len() - 1]);
    if !(1..=16).contains(&pad)
        || !data[data.len() - pad..]
            .iter()
            .all(|&byte| usize::from(byte) == pad)
    {
        return Err(PdfError::Malformed("invalid AES padding"));
    }
    data.copy_within(16.., 0);
    data.truncate(data.len() - 16 - pad);
    Ok(())
}
