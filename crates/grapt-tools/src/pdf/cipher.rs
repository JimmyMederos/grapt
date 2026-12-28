//! Primitives for reading Standard Security Handler revisions 2–6.
//! Kept private to PDF interoperability. No document encryption or password API.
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

// FIPS 180-4 round constants. SHA-256 uses the high half of the first 64.
const SHA2_K: [u64; 80] = [
    0x428a2f98d728ae22,
    0x7137449123ef65cd,
    0xb5c0fbcfec4d3b2f,
    0xe9b5dba58189dbbc,
    0x3956c25bf348b538,
    0x59f111f1b605d019,
    0x923f82a4af194f9b,
    0xab1c5ed5da6d8118,
    0xd807aa98a3030242,
    0x12835b0145706fbe,
    0x243185be4ee4b28c,
    0x550c7dc3d5ffb4e2,
    0x72be5d74f27b896f,
    0x80deb1fe3b1696b1,
    0x9bdc06a725c71235,
    0xc19bf174cf692694,
    0xe49b69c19ef14ad2,
    0xefbe4786384f25e3,
    0x0fc19dc68b8cd5b5,
    0x240ca1cc77ac9c65,
    0x2de92c6f592b0275,
    0x4a7484aa6ea6e483,
    0x5cb0a9dcbd41fbd4,
    0x76f988da831153b5,
    0x983e5152ee66dfab,
    0xa831c66d2db43210,
    0xb00327c898fb213f,
    0xbf597fc7beef0ee4,
    0xc6e00bf33da88fc2,
    0xd5a79147930aa725,
    0x06ca6351e003826f,
    0x142929670a0e6e70,
    0x27b70a8546d22ffc,
    0x2e1b21385c26c926,
    0x4d2c6dfc5ac42aed,
    0x53380d139d95b3df,
    0x650a73548baf63de,
    0x766a0abb3c77b2a8,
    0x81c2c92e47edaee6,
    0x92722c851482353b,
    0xa2bfe8a14cf10364,
    0xa81a664bbc423001,
    0xc24b8b70d0f89791,
    0xc76c51a30654be30,
    0xd192e819d6ef5218,
    0xd69906245565a910,
    0xf40e35855771202a,
    0x106aa07032bbd1b8,
    0x19a4c116b8d2d0c8,
    0x1e376c085141ab53,
    0x2748774cdf8eeb99,
    0x34b0bcb5e19b48a8,
    0x391c0cb3c5c95a63,
    0x4ed8aa4ae3418acb,
    0x5b9cca4f7763e373,
    0x682e6ff3d6b2b8a3,
    0x748f82ee5defb2fc,
    0x78a5636f43172f60,
    0x84c87814a1f0ab72,
    0x8cc702081a6439ec,
    0x90befffa23631e28,
    0xa4506cebde82bde9,
    0xbef9a3f7b2c67915,
    0xc67178f2e372532b,
    0xca273eceea26619c,
    0xd186b8c721c0c207,
    0xeada7dd6cde0eb1e,
    0xf57d4f7fee6ed178,
    0x06f067aa72176fba,
    0x0a637dc5a2c898a6,
    0x113f9804bef90dae,
    0x1b710b35131c471b,
    0x28db77f523047d84,
    0x32caab7b40c72493,
    0x3c9ebe0a15c9bebc,
    0x431d67c49c100d4c,
    0x4cc5d4becb3e42b6,
    0x597f299cfc657e2a,
    0x5fcb6fab3ad6faec,
    0x6c44198c4a475817,
];

macro_rules! sha2 {
    ($name:ident, $word:ty, $length:ty, $block:literal, $rounds:literal,
     $sum0:expr, $sum1:expr, $mix0:expr, $mix1:expr) => {
        fn $name(mut state: [$word; 8], input: &[u8]) -> [u8; $block / 2] {
            const WORD: usize = $block / 16;
            let rotations = |x: $word, [a, b, c]: [u32; 3]| {
                x.rotate_right(a) ^ x.rotate_right(b) ^ x.rotate_right(c)
            };
            let shifted =
                |x: $word, [a, b, c]: [u32; 3]| x.rotate_right(a) ^ x.rotate_right(b) ^ (x >> c);
            let mut padded = input.to_vec();
            padded.push(128);
            while padded.len() % $block != $block - 2 * WORD {
                padded.push(0);
            }
            padded.extend_from_slice(&(input.len() as $length * 8).to_be_bytes());
            for chunk in padded.chunks_exact($block) {
                let mut words = [0; $rounds];
                for (word, bytes) in words.iter_mut().zip(chunk.chunks_exact(WORD)) {
                    *word = bytes
                        .iter()
                        .fold(0, |n, &byte| n << 8 | <$word>::from(byte));
                }
                for i in 16..$rounds {
                    words[i] = shifted(words[i - 2], $mix1)
                        .wrapping_add(words[i - 7])
                        .wrapping_add(shifted(words[i - 15], $mix0))
                        .wrapping_add(words[i - 16]);
                }
                let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
                for (word, constant) in words.into_iter().zip(SHA2_K) {
                    let x = h
                        .wrapping_add(rotations(e, $sum1))
                        .wrapping_add((e & f) ^ (!e & g))
                        .wrapping_add((constant >> (64 - <$word>::BITS)) as $word)
                        .wrapping_add(word);
                    let y = rotations(a, $sum0).wrapping_add((a & b) ^ (a & c) ^ (b & c));
                    (a, b, c, d, e, f, g, h) =
                        (x.wrapping_add(y), a, b, c, d.wrapping_add(x), e, f, g);
                }
                for (word, n) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
                    *word = word.wrapping_add(n);
                }
            }
            let mut digest = [0; $block / 2];
            for (dst, word) in digest.chunks_exact_mut(WORD).zip(state) {
                dst.copy_from_slice(&word.to_be_bytes());
            }
            digest
        }
    };
}

sha2!(
    sha2_32,
    u32,
    u64,
    64,
    64,
    [2, 13, 22],
    [6, 11, 25],
    [7, 18, 3],
    [17, 19, 10]
);
sha2!(
    sha2_64,
    u64,
    u128,
    128,
    80,
    [28, 34, 39],
    [14, 18, 41],
    [1, 8, 7],
    [19, 61, 6]
);

pub(super) fn sha256(input: &[u8]) -> [u8; 32] {
    const INITIAL: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    sha2_32(INITIAL, input)
}

fn sha384(input: &[u8]) -> [u8; 48] {
    const INITIAL: [u64; 8] = [
        0xcbbb9d5dc1059ed8,
        0x629a292a367cd507,
        0x9159015a3070dd17,
        0x152fecd8f70e5939,
        0x67332667ffc00b31,
        0x8eb44a8768581511,
        0xdb0c2e0d64f98fa7,
        0x47b5481dbefa4fa4,
    ];
    let mut digest = [0; 48];
    digest.copy_from_slice(&sha2_64(INITIAL, input)[..48]);
    digest
}

fn sha512(input: &[u8]) -> [u8; 64] {
    const INITIAL: [u64; 8] = [
        0x6a09e667f3bcc908,
        0xbb67ae8584caa73b,
        0x3c6ef372fe94f82b,
        0xa54ff53a5f1d36f1,
        0x510e527fade682d1,
        0x9b05688c2b3e6c1f,
        0x1f83d9abfb41bd6b,
        0x5be0cd19137e2179,
    ];
    sha2_64(INITIAL, input)
}

/// ISO 32000-2 Algorithm 2.B for the empty user password, whose only input is
/// the salt. The last byte is at most 255, so round 287 always terminates.
pub(super) fn hash_revision_6(salt: &[u8]) -> [u8; 32] {
    let mut key = sha256(salt).to_vec();
    for round in 1..=287 {
        let (mut aes_key, mut iv) = ([0; 16], [0; 16]);
        aes_key.copy_from_slice(&key[..16]);
        iv.copy_from_slice(&key[16..32]);
        let mut data = key.repeat(64);
        cbc_encrypt(&aes128_schedule(&aes_key), iv, &mut data);
        // 256 is 1 modulo 3, so the byte sum has the same remainder as the
        // big-endian integer formed by the first 16 bytes.
        key = match data[..16].iter().copied().map(u32::from).sum::<u32>() % 3 {
            0 => sha256(&data).to_vec(),
            1 => sha384(&data).to_vec(),
            _ => sha512(&data).to_vec(),
        };
        if round >= 64 && usize::from(data[data.len() - 1]) <= round - 32 {
            break;
        }
    }
    let mut digest = [0; 32];
    digest.copy_from_slice(&key[..32]);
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

// FIPS 197 key expansion for 16 and 32 byte keys.
fn expand<const KEY: usize, const BLOCKS: usize>(key: &[u8; KEY]) -> [[u8; 16]; BLOCKS] {
    let mut keys = [[0; 16]; BLOCKS];
    let bytes = keys.as_flattened_mut();
    bytes[..KEY].copy_from_slice(key);
    let mut rcon = 1;
    for i in (KEY..bytes.len()).step_by(4) {
        let mut word = [bytes[i - 4], bytes[i - 3], bytes[i - 2], bytes[i - 1]];
        if i % KEY == 0 {
            word.rotate_left(1);
        }
        if i % KEY == 0 || (KEY == 32 && i % KEY == 16) {
            word = word.map(|byte| SBOX.0[usize::from(byte)]);
        }
        if i % KEY == 0 {
            word[0] ^= rcon;
            rcon = xtime(rcon);
        }
        for (n, byte) in word.into_iter().enumerate() {
            bytes[i + n] = byte ^ bytes[i + n - KEY];
        }
    }
    keys
}

pub(super) fn aes128_schedule(key: &[u8; 16]) -> [[u8; 16]; 11] {
    expand(key)
}

pub(super) fn aes256_schedule(key: &[u8; 32]) -> [[u8; 16]; 15] {
    expand(key)
}

fn mix(column: &mut [u8]) {
    let xor = column[0] ^ column[1] ^ column[2] ^ column[3];
    let first = column[0];
    for i in 0..4 {
        let next = column.get(i + 1).copied().unwrap_or(first);
        column[i] ^= xor ^ xtime(column[i] ^ next);
    }
}

fn inverse_mix(column: &mut [u8]) {
    // Precondition a column so the forward mix implements its inverse.
    let even = xtime(xtime(column[0] ^ column[2]));
    let odd = xtime(xtime(column[1] ^ column[3]));
    column[0] ^= even;
    column[2] ^= even;
    column[1] ^= odd;
    column[3] ^= odd;
    mix(column);
}

fn xor(state: &mut [u8; 16], other: &[u8]) {
    for (byte, x) in state.iter_mut().zip(other) {
        *byte ^= x;
    }
}

/// Encrypt whole blocks without padding, as Algorithm 2.B requires.
fn cbc_encrypt(keys: &[[u8; 16]], mut prev: [u8; 16], data: &mut [u8]) {
    for block in data.chunks_exact_mut(16) {
        xor(&mut prev, &keys[0]);
        xor(&mut prev, block);
        for (round, key) in keys.iter().enumerate().skip(1) {
            prev = std::array::from_fn(|i| SBOX.0[usize::from(prev[(i + 4 * (i % 4)) % 16])]);
            if round + 1 != keys.len() {
                for column in prev.chunks_exact_mut(4) {
                    mix(column);
                }
            }
            xor(&mut prev, key);
        }
        block.copy_from_slice(&prev);
    }
}

/// Decrypt whole blocks in place and leave any padding.
pub(super) fn cbc_decrypt(keys: &[[u8; 16]], mut prev: [u8; 16], data: &mut [u8]) {
    for block in data.chunks_exact_mut(16) {
        let mut cipher = [0; 16];
        cipher.copy_from_slice(block);
        let mut state = cipher;
        for (round, key) in keys.iter().enumerate().rev() {
            xor(&mut state, key);
            if round == 0 {
                break;
            }
            if round + 1 != keys.len() {
                for column in state.chunks_exact_mut(4) {
                    inverse_mix(column);
                }
            }
            state =
                std::array::from_fn(|i| SBOX.1[usize::from(state[(i + 16 - 4 * (i % 4)) % 16])]);
        }
        xor(&mut state, &prev);
        block.copy_from_slice(&state);
        prev = cipher;
    }
}

/// Decrypt a string or stream that starts with its IV and ends in PKCS#7 padding.
pub(super) fn aes_cbc(keys: &[[u8; 16]], data: &mut Vec<u8>) -> Result<(), PdfError> {
    if data.len() < 32 || !data.len().is_multiple_of(16) {
        return Err(PdfError::Malformed("invalid AES stream length"));
    }
    let mut iv = [0; 16];
    iv.copy_from_slice(&data[..16]);
    cbc_decrypt(keys, iv, &mut data[16..]);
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

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[test]
    fn sha2_known_answers() {
        // FIPS 180-4 example messages: "abc" and the two-block messages.
        assert_eq!(
            hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex(&sha256(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        assert_eq!(hex(&sha384(b"abc")), "cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed8086072ba1e7cc2358baeca134c825a7");
        assert_eq!(hex(&sha512(b"abc")), "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f");
        let long = b"abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu";
        assert_eq!(hex(&sha384(long)), "09330c33f71147e83d192fc782cd1b4753111b173b3b05d22fa08086e3b0f712fcc7c71a557e2db966c3e9fa91746039");
        assert_eq!(hex(&sha512(long)), "8e959b75dae313da8cf4f72814fc143f8f7779c6eb9f7fa17299aeadb6889018501d289e4900f7e4331b99dec4b5433ac7d329eeb6dd26545e96e55b874be909");
    }

    #[test]
    fn aes_known_answers() {
        // FIPS 197 appendix C.1 and C.3. One block with a zero IV is raw AES.
        let plain: [u8; 16] = std::array::from_fn(|i| 0x11 * i as u8);
        let mut block = plain;
        let keys = aes128_schedule(&std::array::from_fn(|i| i as u8));
        cbc_encrypt(&keys, [0; 16], &mut block);
        assert_eq!(hex(&block), "69c4e0d86a7b0430d8cdb78070b4c55a");
        cbc_decrypt(&keys, [0; 16], &mut block);
        assert_eq!(block, plain);
        let keys = aes256_schedule(&std::array::from_fn(|i| i as u8));
        cbc_encrypt(&keys, [0; 16], &mut block);
        assert_eq!(hex(&block), "8ea2b7ca516745bfeafc49904b496089");
        cbc_decrypt(&keys, [0; 16], &mut block);
        assert_eq!(block, plain);
    }

    #[test]
    fn revision_6_hash_known_answers() {
        // Independent vectors for a real user entry, the earliest exit (64),
        // and equality at the stopping threshold (round 82, last byte 50).
        for (salt, expected) in [
            (
                [0x95, 0x41, 0x64, 0x8b, 0x1c, 0x1b, 0xff, 0x59],
                "45cb39590d895e3f972dc833f6d3ec617cd7a300874eea849a0c6b8bdb0fe203",
            ),
            (
                [0, 0, 0, 0, 0, 0, 0, 0x15],
                "c697e4b1a638b90760356d141d83668118777e9a463df26e3b867d4a664dd8ed",
            ),
            (
                [0, 0, 0, 0, 0, 0, 0, 12],
                "b589371cfa79e651ac4ba5f684ede119012687729cdd94565d0d8171b0955e29",
            ),
        ] {
            assert_eq!(hex(&hash_revision_6(&salt)), expected);
        }
    }
}
