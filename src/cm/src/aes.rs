//! AES-128, one way, with the CCM that Bluetooth LE uses.

pub struct Aes([[u8; 16]; 11]);

const fn sbox() -> [u8; 256] {
    let mut s = [0; 256];
    let (mut p, mut q) = (1u8, 1u8);
    loop {
        // p times 3, q divided by 3: they stay each other's inverse
        p = p ^ p << 1 ^ if p & 0x80 != 0 { 0x1b } else { 0 };
        q ^= q << 1;
        q ^= q << 2;
        q ^= q << 4;
        if q & 0x80 != 0 {
            q ^= 0x09;
        }
        s[p as usize] = q ^ q.rotate_left(1) ^ q.rotate_left(2) ^ q.rotate_left(3) ^ q.rotate_left(4) ^ 0x63;
        if p == 1 {
            break;
        }
    }
    s[0] = 0x63;
    s
}
static SBOX: [u8; 256] = sbox();

fn double(x: u8) -> u8 { x << 1 ^ if x & 0x80 != 0 { 0x1b } else { 0 } }

impl Aes {
    pub fn new(key: &[u8; 16]) -> Aes {
        let mut k = [[0; 16]; 11];
        k[0] = *key;
        let mut round = 1;
        for i in 1..11 {
            let p = k[i - 1];
            let mut w = [SBOX[p[13] as usize] ^ round, SBOX[p[14] as usize], SBOX[p[15] as usize], SBOX[p[12] as usize]];
            for c in 0..4 {
                for r in 0..4 {
                    w[r] ^= p[c * 4 + r];
                    k[i][c * 4 + r] = w[r];
                }
            }
            round = double(round);
        }
        Aes(k)
    }

    pub fn encrypt(&self, block: &[u8; 16]) -> [u8; 16] {
        let mut s = *block;
        for i in 0..16 {
            s[i] ^= self.0[0][i];
        }
        for round in 1..11 {
            let mut t = [0; 16];
            for i in 0..16 {
                t[i] = SBOX[s[(i + i % 4 * 4) % 16] as usize];
            }
            if round < 10 {
                for c in t.chunks_mut(4) {
                    let all = c[0] ^ c[1] ^ c[2] ^ c[3];
                    let first = c[0];
                    for r in 0..4 {
                        c[r] ^= all ^ double(c[r] ^ if r < 3 { c[r + 1] } else { first });
                    }
                }
            }
            for i in 0..16 {
                s[i] = t[i] ^ self.0[round][i];
            }
        }
        s
    }

    fn counter(&self, nonce: &[u8; 13], n: u16) -> [u8; 16] {
        let mut a = [0; 16];
        a[0] = 1;
        a[1..14].copy_from_slice(nonce);
        a[14..].copy_from_slice(&n.to_be_bytes());
        self.encrypt(&a)
    }

    /// Encrypts or decrypts
    pub fn ctr(&self, nonce: &[u8; 13], data: &mut [u8]) {
        for (i, c) in data.chunks_mut(16).enumerate() {
            for (b, k) in c.iter_mut().zip(self.counter(nonce, i as u16 + 1)) {
                *b ^= k;
            }
        }
    }

    /// The (encrypted) check of plain `data` and one byte beside it
    pub fn mic(&self, nonce: &[u8; 13], beside: u8, data: &[u8]) -> [u8; 4] {
        let mut b = [0; 16];
        b[0] = 0x49;
        b[1..14].copy_from_slice(nonce);
        b[14..].copy_from_slice(&(data.len() as u16).to_be_bytes());
        let mut x = self.encrypt(&b);
        x[1] ^= 1;
        x[2] ^= beside;
        x = self.encrypt(&x);
        for c in data.chunks(16) {
            for (x, d) in x.iter_mut().zip(c) {
                *x ^= d;
            }
            x = self.encrypt(&x);
        }
        let k = self.counter(nonce, 0);
        [x[0] ^ k[0], x[1] ^ k[1], x[2] ^ k[2], x[3] ^ k[3]]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fips_197() {
        let key: Vec<u8> = (0..16).collect();
        let text: Vec<u8> = (0..16).map(|i| i * 0x11).collect();
        let out = Aes::new(key[..].try_into().unwrap()).encrypt(text[..].try_into().unwrap());
        assert_eq!(out, [0x69, 0xc4, 0xe0, 0xd8, 0x6a, 0x7b, 0x04, 0x30, 0xd8, 0xcd, 0xb7, 0x80, 0x70, 0xb4, 0xc5, 0x5a]);
    }

    /// Core specification, volume 6, part C, 1: LL_START_ENC_RSP, both ways
    #[test]
    fn bluetooth_sample() {
        let key = [0x99, 0xad, 0x1b, 0x52, 0x26, 0xa3, 0x7e, 0x3e, 0x05, 0x8e, 0x3b, 0x8e, 0x27, 0xc2, 0xc6, 0x66];
        let mut nonce = [0, 0, 0, 0, 0x80, 0x24, 0xab, 0xdc, 0xba, 0xbe, 0xba, 0xaf, 0xde];
        let aes = Aes::new(&key);
        let mut data = [6];
        let mic = aes.mic(&nonce, 0x0f & 0xe3, &data);
        aes.ctr(&nonce, &mut data);
        assert_eq!((data, mic), ([0x9f], [0xcd, 0xa7, 0xf4, 0x48]));
        nonce[4] = 0;
        let mut data = [6];
        let mic = aes.mic(&nonce, 0x07 & 0xe3, &data);
        aes.ctr(&nonce, &mut data);
        assert_eq!((data, mic), ([0xa3], [0x4c, 0x13, 0xa4, 0x15]));
    }
}
