// The part of The Things Network that a tracker talks to: LoRaWAN 1.0.4
// joins, message checks and decryption, and answers at the right time and
// channel for AU915 (sub-band 2). Nothing here leaves the page.

const SBOX = new Uint8Array(256), INVERSE = new Uint8Array(256);
const times2 = b => b << 1 ^ (b & 0x80 ? 0x11b : 0);
for(let p = 1, q = 1, first = true; first || p !== 1; first = false)
{
    // p runs through every number as a power of 3, q through the inverses
    p ^= times2(p);
    q ^= q << 1; q ^= q << 2; q ^= q << 4; q &= 255;
    if(q & 0x80) q ^= 0x09;
    const s = q ^ (q << 1 | q >> 7) ^ (q << 2 | q >> 6) ^ (q << 3 | q >> 5) ^ (q << 4 | q >> 4);
    SBOX[p] = (s ^ 0x63) & 255;
}
SBOX[0] = 0x63;
SBOX.forEach((s, i) => INVERSE[s] = i);

function round_keys(key)
{
    const w = new Uint8Array(176);
    w.set(key);
    for(let i = 16, rcon = 1; i < 176; i += 4)
    {
        let t = w.slice(i - 4, i);
        if(i % 16 === 0)
        {
            t = [SBOX[t[1]] ^ rcon, SBOX[t[2]], SBOX[t[3]], SBOX[t[0]]];
            rcon = times2(rcon);
        }
        for(let j = 0; j < 4; j++) w[i + j] = w[i - 16 + j] ^ t[j];
    }
    return w;
}

// AES-128 on one block (the browser's own has no such mode)
export function encrypt(key, block)
{
    const w = round_keys(key);
    let s = block.map((b, i) => b ^ w[i]);
    for(let round = 1; round <= 10; round++)
    {
        const t = s.map((_, i) => SBOX[s[(i + 4 * (i & 3)) & 15]]);
        if(round < 10) mix(t, 2, 3, 1, 1);
        s = t.map((b, i) => b ^ w[16 * round + i]);
    }
    return s;
}

export function decrypt(key, block)
{
    const w = round_keys(key);
    let s = block.map((b, i) => b ^ w[160 + i]);
    for(let round = 9; round >= 0; round--)
    {
        const t = s.map((_, i) => INVERSE[s[(i - 4 * (i & 3)) & 15]] ^ w[16 * round + i]);
        if(round > 0) mix(t, 14, 11, 13, 9);
        s = t;
    }
    return s;
}

function mix(t, ...m)
{
    const times = (a, b) =>
    {
        let r = 0;
        for(; b; b >>= 1, a = times2(a)) if(b & 1) r ^= a;
        return r;
    };
    for(let c = 0; c < 16; c += 4)
    {
        const old = t.slice(c, c + 4);
        for(let i = 0; i < 4; i++)
        {
            t[c + i] = times(old[0], m[(4 - i) & 3]) ^ times(old[1], m[(5 - i) & 3]) ^ times(old[2], m[(6 - i) & 3]) ^ times(old[3], m[(7 - i) & 3]);
        }
    }
}

export const join_bytes = (...parts) => Uint8Array.from(parts.flatMap(p => [...p]));
export const to_hex = b => Array.from(b, x => x.toString(16).padStart(2, "0")).join("");
export const from_hex = s => Uint8Array.from(s.match(/../g) || [], x => parseInt(x, 16));
const view = b => new DataView(b.buffer, b.byteOffset, b.byteLength);
const same = (a, b) => a.length === b.length && a.every((x, i) => x === b[i]);

export function cmac(key, message)
{
    const double = b => b.map((x, i) => (x << 1 | (b[i + 1] || 0) >> 7) ^ (i === 15 && b[0] & 0x80 ? 0x87 : 0));
    const k1 = double(encrypt(key, new Uint8Array(16)));
    const whole = message.length > 0 && message.length % 16 === 0;
    const last = whole ? k1 : double(k1);
    const padded = whole ? message.slice() : join_bytes(message, [0x80], new Uint8Array(15 - message.length % 16));
    last.forEach((x, i) => padded[padded.length - 16 + i] ^= x);
    let x = new Uint8Array(16);
    for(let at = 0; at < padded.length; at += 16)
    {
        x = encrypt(key, x.map((b, i) => b ^ padded[at + i]));
    }
    return x.slice(0, 4);
}

export function airtime_ms(sf, khz, bytes)
{
    const symbol = 2 ** sf / khz;
    const symbols = 8 + Math.max(Math.ceil((8 * bytes - 4 * sf + 44) / (4 * (sf - (symbol > 16 ? 2 : 0)))) * 5, 0);
    return (12.25 + symbols) * symbol;
}

export class Network
{
    constructor(key, dev_eui)
    {
        this.key = key;
        this.dev_eui = dev_eui;
        this.covered = true;
        this.joins = 0;
        this.session = null;
        this.nonces = new Set();
    }

    // What becomes of a frame ({ hz, sf, khz, data }): { kind: "join" |
    // "message" | "lost" | "refused", ..., answer: the emulator's line or null }
    hear({ hz, sf, khz, data })
    {
        const result = { sf, hz, bytes: data.length, airtime: airtime_ms(sf, khz, data.length), answer: null };
        const refused = why => ({ ...result, kind: "refused", why });
        const what = data[0] === 0 ? "join" : "message";
        if(!this.covered) return { ...result, kind: "lost", what };
        const channel = Math.round((hz - 915_200_000) / 200_000);
        if(Math.abs(hz - 915_200_000 - channel * 200_000) > 2000 || channel < 8 || channel > 15 || khz !== 125)
        {
            return refused("not one of the network's channels");
        }
        // Five seconds later on the paired channel, at the same rate but 500 kHz
        const answer = d => `rx 5000 ${923_300_000 + channel % 8 * 600_000} ${sf} 500 ${to_hex(d)}`;
        const body = data.slice(0, -4), mic = data.slice(-4), v = view(data);
        if(data[0] === 0)
        {
            const eui = to_hex(data.slice(9, 17).reverse());
            if(data.length !== 23 || eui !== this.dev_eui || !same(cmac(this.key, body), mic)) return refused("a join request that isn't this tracker's");
            const nonce = v.getUint16(17, true);
            if(this.nonces.has(nonce)) return refused("a join request seen before");
            this.nonces.add(nonce);
            this.joins++;
            const address = 0x260d0000 + this.joins;
            const accept = new Uint8Array(28), a = view(accept);
            a.setUint16(0, this.joins, true);
            accept[3] = 0x13;
            a.setUint32(6, address, true);
            accept[10] = 8; // second window: SF12, 500 kHz
            accept[11] = 5;
            a.setUint16(12, 0xff00, true); // channels 8-15
            accept[20] = 2; // channel 65
            accept[27] = 1;
            const derive = kind => encrypt(this.key, join_bytes([kind], accept.slice(0, 6), [nonce & 255, nonce >> 8], new Uint8Array(7)));
            this.session = { address, network: derive(1), app: derive(2), up: -1 };
            const plain = join_bytes(accept, cmac(this.key, join_bytes([0x20], accept)));
            return { ...result, kind: "join", answer: answer(join_bytes([0x20], decrypt(this.key, plain.slice(0, 16)), decrypt(this.key, plain.slice(16)))) };
        }
        const s = this.session;
        if(data[0] !== 0x40 || data.length < 12 || !s || v.getUint32(1, true) !== s.address) return refused("a message from no known session");
        const frame = (Math.max(s.up, 0) & ~0xffff) | v.getUint16(6, true);
        if(!same(cmac(s.network, join_bytes(this.#block(0x49, s, frame, body.length), body)), mic)) return refused("a message that fails its check");
        if(frame <= s.up) return refused("a message number seen before");
        s.up = frame;
        const at = 8 + (data[5] & 15);
        const payload = body.slice(at + 1).map((x, i) => x ^ encrypt(s.app, this.#block(1, s, frame, (i >> 4) + 1))[i & 15]);
        return { ...result, kind: "message", frame, port: at < body.length ? data[at] : 0, payload };
    }

    #block(kind, s, frame, last)
    {
        const b = new Uint8Array(16), v = view(b);
        b[0] = kind;
        v.setUint32(6, s.address, true);
        v.setUint32(10, frame, true);
        b[15] = last;
        return b;
    }
}
