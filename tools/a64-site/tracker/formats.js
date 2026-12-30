// The tracker's own formats: its configuration page, the message it sends by
// LoRaWAN, and what it hands to a phone (encrypted blocks of records).

const view = b => new DataView(b.buffer, b.byteOffset, b.byteLength);

const CRC = Uint32Array.from({ length: 256 }, (_, n) =>
{
    for(let i = 0; i < 8; i++) n = n & 1 ? n >>> 1 ^ 0xedb88320 : n >>> 1;
    return n;
});
export const crc32 = b => ~b.reduce((c, x) => CRC[(c ^ x) & 255] ^ c >>> 8, ~0) >>> 0;

export const CONFIG_ADDRESS = 0xac000;
export const FIRMWARE_ADDRESS = 0x26000;

// Which tracker this is: written next to the firmware
export function encode_config({ device_id, block_key, ack_key, join_eui, dev_eui, app_key, passkey })
{
    const out = new Uint8Array(128), v = view(out);
    out.set([0x56, 0x54, 0x43, 0x31]); // "VTC1"
    v.setUint32(4, device_id, true);
    out.set(block_key, 8);
    out.set(ack_key, 40);
    v.setBigUint64(72, BigInt("0x" + join_eui), true);
    v.setBigUint64(80, BigInt("0x" + dev_eui), true);
    out.set(app_key, 88);
    out[104] = 0; // power from a socket that is on with the ignition
    out[105] = 2; // AU915 sub-band
    out[106] = 1; // sync by cable too
    v.setUint16(108, 7800, true); // voltage dividers
    v.setUint16(110, 7800, true);
    v.setUint32(112, passkey, true); // without one, Bluetooth and the button do nothing
    v.setUint32(124, crc32(out.subarray(0, 124)), true);
    return out;
}

const STATES = ["parked", "driving", "stopped", "alarm"];
export function decode_status(b)
{
    if(b.length !== 11 || !STATES[b[0] & 7]) return null;
    const int24 = at => (b[at] << 24 | b[at + 1] << 16 | b[at + 2] << 8) >> 8;
    const fix = b[0] & 8;
    return {
        state: STATES[b[0] & 7],
        lat: fix ? int24(1) * 90 / 2 ** 23 : null,
        lon: fix ? int24(4) * 180 / 2 ** 23 : null,
        old: !!(b[0] & 0x40),
        ignition: b[0] & 0x80 ? !!(b[0] & 0x10) : null,
        external_power: !!(b[0] & 0x20),
        vehicle_volts: b[7] ? 5 + b[7] * 0.05 : null,
        tracker_volts: 2.5 + b[8] * 0.01,
        speed: b[9] === 255 ? null : b[9],
        unsynced_days: b[10] >> 4,
    };
}

export const EVENTS = {
    1: "Restarted",
    2: "No GPS fix",
    3: "Movement alarm",
    4: "Movement check, nothing found",
    5: "Storage error",
    6: "Oldest data overwritten",
    7: "Radio fault",
};

const HEADER = 32, RECORD = 16, PAYLOAD = 252 * RECORD, TAG = 16;
export const BLOCK = 4096;

export async function import_keys(block, ack)
{
    return {
        block: await crypto.subtle.importKey("raw", block, "AES-GCM", false, ["decrypt"]),
        ack: await crypto.subtle.importKey("raw", ack, { name: "HMAC", hash: "SHA-256" }, false, ["sign"]),
    };
}

// Checks and decrypts a block. Throws if anything about it is wrong.
export async function open_block(key, b)
{
    const v = view(b);
    if(b.length !== BLOCK || v.getUint16(0, true) !== 0x5456 || b[2] !== 1) throw new Error("not a block");
    const h = {
        type: ["", "points", "samples", "events"][b[3]],
        sequence: v.getUint32(8, true),
        journey: v.getUint32(12, true),
        count: v.getUint16(16, true),
        index: v.getUint16(18, true),
        oldest_held: v.getUint32(20, true),
        ended: !!(b[24] & 1),
    };
    const iv = new Uint8Array(12);
    view(iv).setUint32(8, h.sequence, true);
    const plain = new Uint8Array(await crypto.subtle.decrypt(
        { name: "AES-GCM", iv, additionalData: b.slice(0, HEADER) }, key, b.slice(HEADER, HEADER + PAYLOAD + TAG)));
    const r = view(plain);
    const read = {
        points: at => ({ time: r.getUint32(at, true), lat: r.getInt32(at + 4, true) / 1e7, lon: r.getInt32(at + 8, true) / 1e7,
            speed: plain[at + 14] === 255 ? null : plain[at + 14] }),
        samples: at => ({ time: r.getUint32(at, true), vehicle_volts: r.getUint16(at + 4, true) / 1000 || null }),
        events: at => ({ time: r.getUint32(at, true), code: plain[at + 4], value: r.getInt32(at + 8, true) }),
    }[h.type];
    h.records = Array.from({ length: h.count }, (_, i) => read(i * RECORD));
    return h;
}

// What the server answers: everything up to `through` is stored, and later
// `ranges` of [first, last], so the tracker may use the space again
export async function seal_ack(key, device_id, through, ranges)
{
    const body = new Uint8Array(12 + 8 * ranges.length), v = view(body);
    v.setUint16(0, 0x4156, true);
    body[2] = 1;
    body[3] = ranges.length;
    v.setUint32(4, device_id, true);
    v.setUint32(8, through, true);
    ranges.flat().forEach((n, i) => v.setUint32(12 + 4 * i, n, true));
    const out = new Uint8Array(body.length + 16);
    out.set(body);
    out.set(new Uint8Array(await crypto.subtle.sign("HMAC", key, body)).subarray(0, 16), body.length);
    return out;
}

export function metres(a, b)
{
    const rad = Math.PI / 180;
    const h = Math.sin((b.lat - a.lat) * rad / 2) ** 2 +
        Math.cos(a.lat * rad) * Math.cos(b.lat * rad) * Math.sin((b.lon - a.lon) * rad / 2) ** 2;
    return 12742000 * Math.asin(Math.min(1, Math.sqrt(h)));
}
