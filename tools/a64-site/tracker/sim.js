// The world around the tracker: the emulated board, the car it is in, the
// radio network it reports to, and the phone that collects its journeys. It
// knows nothing of the page (tests/cm/tracker-sim.mjs runs it in Node).
//
// The firmware is the real one; everything it does is its own decision. Only
// its surroundings are played here.
import { Network, from_hex, to_hex } from "./lorawan.js";
import * as f from "./formats.js";

const DEVICE_ID = 1;
const FIX_AFTER = 20; // seconds the GPS receiver takes to a first fix
const COLOURS = { "1 0 0": "red", "0 1 0": "green", "0 0 1": "blue", "1 1 0": "amber" };
const MOVING = { shake: 200 }, STILL = { shake: 0 };

export class Simulation
{
    // emit(type, data) is told what happens: "log", "message", "journeys"
    static async create({ wasm, firmware, routes, start, emit })
    {
        const { exports } = await WebAssembly.instantiate(await WebAssembly.compile(wasm), {});
        const s = new Simulation();
        Object.assign(s, { wasm: exports, routes, start, emit });

        // A new tracker, with keys nobody else has, forgotten with the page
        const random = n => crypto.getRandomValues(new Uint8Array(n));
        const [app_key, block_key, ack_key] = [random(16), random(32), random(32)];
        const dev_eui = "02000000" + to_hex(random(4));
        s.network = new Network(app_key, dev_eui);
        s.keys = await f.import_keys(block_key, ack_key);

        const flash = new Uint8Array(f.CONFIG_ADDRESS + 128).fill(0xff);
        flash.set(firmware, f.FIRMWARE_ADDRESS);
        flash.set(f.encode_config({ device_id: DEVICE_ID, block_key, ack_key, join_eui: "0".repeat(16), dev_eui, app_key,
            passkey: 100_000 + new DataView(random(4).buffer).getUint32(0) % 900_000 }), f.CONFIG_ADDRESS);
        if(s.#pass(flash, (p, n) => exports.cm_tracker_init(p, n, f.FIRMWARE_ADDRESS)) !== 0) throw new Error("the firmware doesn't load");

        s.usage = { ms: 0, awake: 0, gnss: 0, receive: 0, transmit: 0 };
        s.gps_since = null;
        s.serial = new Uint8Array(0);
        s.stored = new Map(); // blocks by number, as on the server
        s.through = 0;
        s.trip = null;
        s.cabled = false;
        s.lit = { ms: 0, colour: null };  // the status light now
        s.flash = null;                   // and when it was last on before that
        s.ignition = false;
        s.place = "museum";
        const [lon, lat] = routes.find(r => r.name.startsWith("museum-")).coords[0];
        s.car = { lat, lon, kmh: 0, heading: 0 };
        s.#command(`env utc ${start} fix_after ${FIX_AFTER} cell_mv 3950 vehicle_mv 0 usb 0 cable 0 light_log 1`);
        s.#surround({ ...s.car, ...STILL });
        return s;
    }

    get now() { return this.start + this.usage.ms / 1000; }

    // ---- The emulator (src/cm/src/tracker.rs) ----

    #pass(bytes, call)
    {
        const p = this.wasm.cm_alloc(bytes.length);
        new Uint8Array(this.wasm.memory.buffer, p, bytes.length).set(bytes);
        const r = call(p, bytes.length);
        this.wasm.cm_free(p, bytes.length);
        return r;
    }

    #line(l)
    {
        if(this.#pass(new TextEncoder().encode(l), this.wasm.cm_tracker_line) !== 0)
        {
            const b = new Uint8Array(this.wasm.memory.buffer, this.wasm.cm_out_ptr());
            throw new Error("emulator: " + new TextDecoder().decode(b.slice(0, b.indexOf(0))));
        }
    }

    #command(line)
    {
        this.#line(line);
        for(let n; (n = this.wasm.cm_tracker_next());)
        {
            const l = new TextDecoder().decode(new Uint8Array(this.wasm.memory.buffer, this.wasm.cm_out_ptr(), n).slice());
            const [word, ...rest] = l.split(" ");
            if(word === "ok")
            {
                const was = this.usage;
                this.usage = Object.fromEntries(rest.map(p => p.split("=")).map(([k, v]) => [k, parseInt(v, 10)]));
                if(this.usage.ms > was.ms)
                {
                    const on = this.usage.gnss > was.gnss;
                    this.gps_since = on ? this.gps_since ?? was.ms : null;
                }
            }
            else if(word === "tx") this.#heard(rest);
            else if(word === "serial")
            {
                const more = from_hex(rest[0]), all = new Uint8Array(this.serial.length + more.length);
                all.set(this.serial);
                all.set(more, this.serial.length);
                this.serial = all;
            }
            else if(word === "light") this.#lights(+rest[0], COLOURS[rest.slice(1).join(" ")] || null);
            else if(word === "reset")
            {
                this.emit("log", { time: this.now, kind: rest[0] === "software" ? "note" : "bad",
                    text: rest[0] === "software" ? "The firmware restarts itself, to apply its hardware settings" : "The watchdog restarted the tracker" });
            }
            else throw new Error("The firmware " + l);
        }
    }

    #heard([end, hz, sf, khz, hex])
    {
        const r = this.network.hear({ hz: +hz, sf: +sf, khz: +khz, data: from_hex(hex) });
        if(r.answer) this.#line(r.answer);
        this.#line("none");
        const { payload, ...told } = r;
        if(r.kind === "message" && r.port === 1) told.status = f.decode_status(payload);
        this.emit("message", { ...told, time: this.start + end / 1000 });
    }

    #lights(ms, colour)
    {
        if(this.cabled) return; // the cable has two of its pins
        const { lit } = this;
        // (two pins don't change at quite the same time)
        if(lit.colour && ms > lit.ms) this.flash = lit;
        this.lit = { ms, colour };
    }

    // What someone looking at it for a while would say: { colour, steady }, or null for dark
    light()
    {
        const { lit, flash } = this, { ms } = this.usage;
        if(lit.colour) return { colour: lit.colour, steady: ms - lit.ms > 300 };
        // It misses a few flashes while a message is sent
        return flash && ms - flash.ms < (flash.colour === "blue" ? 1500 : 12000) ? { colour: flash.colour, steady: false } : null;
    }

    // The button in the lid
    press()
    {
        this.emit("log", { time: this.now, kind: "car", text: "Someone presses the pairing button" });
        this.#surround({ button2: 1 });
        this.advance(0.2);
        this.#surround({ button2: 0 });
    }

    #surround(values)
    {
        this.#command("env " + Object.entries(values).flat().join(" "));
    }

    // ---- Time and the car ----

    // Lets time pass, the car moving meanwhile
    advance(seconds)
    {
        while(seconds > 1e-6)
        {
            const step = Math.min(seconds, this.trip || this.bump ? 1 : 30);
            if(this.trip) this.#move(step);
            this.#command(`run ${Math.round(step * 1e6) / 1e3}`);
            seconds -= step;
            if(this.bump && (this.bump -= step) <= 0)
            {
                this.bump = 0;
                this.#surround(STILL);
            }
        }
    }

    set_ignition(on)
    {
        if(on === this.ignition) return;
        this.ignition = on;
        // The accessory socket is on with the ignition, and powers the tracker
        this.#surround({ usb: +on, vehicle_mv: on ? 14200 : 0 });
        this.emit("log", { time: this.now, kind: "car", text: on ? "Ignition on: the socket powers the tracker" : "Ignition off: the tracker is on its own battery" });
    }

    destinations()
    {
        return this.routes.filter(r => r.name.startsWith(this.place + "-")).map(r => r.name.split("-")[1]);
    }

    // Goes to a place: with the ignition on, or towed
    go(to, towed)
    {
        const route = this.routes.find(r => r.name === this.place + "-" + to);
        if(!route || this.trip) return;
        const points = route.coords.map(([lon, lat]) => ({ lon, lat }));
        const along = [0];
        for(let i = 1; i < points.length; i++) along.push(along[i - 1] + f.metres(points[i - 1], points[i]));
        if(!towed) this.set_ignition(true);
        // Before setting off: the driver settles in, or the tow truck hooks up
        this.trip = { to, towed, points, along, at: 0, i: 1, speeds: route.kmh, wait: towed ? 1 : 40 };
        this.emit("log", { time: this.now, kind: "car", text: towed ? "Towed away, ignition off" : "Setting off" });
    }

    #move(seconds)
    {
        const t = this.trip, length = t.along.at(-1);
        if(t.wait > 0)
        {
            t.wait -= seconds;
            if(t.wait <= 0 && t.at >= length)
            {
                this.trip = null;
                if(!t.towed) this.set_ignition(false);
            }
            return;
        }
        // The usual speed on each stretch, slowing down for the end
        const wanted = Math.min(t.speeds[t.i - 1], t.towed ? 50 : 200, 8 + (length - t.at) / 2);
        const was = this.car.kmh;
        const kmh = Math.max(5, was + Math.max(-15 * seconds, Math.min(8 * seconds, wanted - was)));
        t.at = Math.min(length, t.at + kmh / 3.6 * seconds);
        while(t.i < t.along.length - 1 && t.along[t.i] < t.at) t.i++;
        const [a, b] = [t.points[t.i - 1], t.points[t.i]];
        const k = (t.at - t.along[t.i - 1]) / (t.along[t.i] - t.along[t.i - 1] || 1);
        const east = (b.lon - a.lon) * Math.cos(a.lat * Math.PI / 180);
        this.car = { lat: a.lat + (b.lat - a.lat) * k, lon: a.lon + (b.lon - a.lon) * k, kmh,
            heading: (Math.atan2(east, b.lat - a.lat) * 180 / Math.PI + 360) % 360 };
        if(t.at >= length)
        {
            this.car.kmh = 0;
            this.place = t.to;
            t.wait = t.towed ? 1 : 20;
            this.emit("log", { time: this.now, kind: "car", text: "Arrived" });
        }
        this.#surround({ ...this.car, ...this.car.kmh ? MOVING : STILL });
    }

    bump_car()
    {
        if(this.trip) return;
        this.bump = 2;
        this.#surround({ shake: 300 });
        this.emit("log", { time: this.now, kind: "car", text: "Someone bumps the car" });
    }

    cover(on)
    {
        this.network.covered = on;
        this.emit("log", { time: this.now, kind: "car", text: on ? "A gateway is in range again" : "No gateway in range" });
    }

    cut_power()
    {
        this.emit("log", { time: this.now, kind: "car", text: "The tracker's battery and supply are pulled out, and put back" });
        this.serial = new Uint8Array(0);
        this.#command("cut");
        this.gps_since = null;
    }

    // ---- The phone ----

    // One question to the tracker, as a frame each way
    #ask(type, payload = new Uint8Array(0))
    {
        const frame = new Uint8Array(payload.length + 8), v = new DataView(frame.buffer);
        frame.set([0xa5, type.charCodeAt(0), payload.length & 255, payload.length >> 8]);
        frame.set(payload, 4);
        v.setUint32(payload.length + 4, f.crc32(frame.subarray(0, payload.length + 4)), true);
        this.serial = new Uint8Array(0);
        this.#command("serial " + to_hex(frame));
        for(let waited = 0; waited < 1; waited += 0.05)
        {
            this.advance(0.05);
            const r = this.serial, length = r[2] | r[3] << 8;
            if(r.length < 8 || r.length < length + 8) continue;
            const good = r[0] === 0xa5 && r[1] === type.toLowerCase().charCodeAt(0) &&
                new DataView(r.buffer).getUint32(length + 4, true) === f.crc32(r.subarray(0, length + 4));
            if(good) return r.slice(4, length + 4);
            break;
        }
        throw new Error("the tracker doesn't answer the phone");
    }

    // Collects what the tracker has recorded, checks and stores it as the
    // server would, and tells the tracker what it needn't keep. A trip goes
    // on meanwhile. Throws if the phone can't reach the tracker.
    async sync()
    {
        this.cabled = true;
        this.lit = { ms: this.usage.ms, colour: null };
        this.#surround({ cable: 1 });
        this.advance(0.3);
        try { return await this.#collect(); }
        finally
        {
            this.#surround({ cable: 0 });
            this.advance(0.3);
            this.cabled = false;
        }
    }

    async #collect()
    {
        const u32 = n => Uint8Array.of(n, n >> 8, n >> 16, n >> 24);
        const from = this.now;
        const got = [];
        for(let after = 0;;)
        {
            const b = this.#ask("G", u32(after));
            if(!b.length) break;
            const block = await f.open_block(this.keys.block, b);
            got.push(block);
            this.stored.set(block.sequence, block);
            after = block.sequence;
        }
        if(got.length)
        {
            this.through = Math.max(this.through, ...got.map(b => b.oldest_held - 1));
            while(this.stored.has(this.through + 1)) this.through++;
            const ranges = [];
            for(const n of [...this.stored.keys()].filter(n => n > this.through).sort((a, b) => a - b))
            {
                if(ranges.length && ranges.at(-1)[1] === n - 1) ranges.at(-1)[1] = n;
                else ranges.push([n, n]);
            }
            const ack = await f.seal_ack(this.keys.ack, DEVICE_ID, this.through, ranges.slice(0, 16));
            if(this.#ask("A", ack)[0] !== 1) throw new Error("the tracker refuses the acknowledgement");
        }
        const left = new DataView(this.#ask("S").buffer).getUint32(4, true);
        this.emit("log", { time: this.now, kind: "phone", text: got.length ?
            `The phone collects ${got.length} encrypted ${got.length === 1 ? "block" : "blocks"} in ${Math.max(1, Math.round(this.now - from))} s` +
                (left ? `; ${left} left` : "; the tracker may now reuse the space") :
            "The phone connects; there is nothing new" });
        this.emit("journeys", this.recorded());
        return got.length;
    }

    recorded()
    {
        const blocks = [...this.stored.values()].sort((a, b) => a.sequence - b.sequence);
        const journeys = new Map();
        for(const b of blocks.filter(b => b.type === "points"))
        {
            const j = journeys.get(b.journey) || { id: b.journey, points: [], ended: false };
            j.points.push(...b.records);
            j.ended ||= b.ended;
            journeys.set(b.journey, j);
        }
        return {
            journeys: [...journeys.values()].map(j => ({
                id: j.id,
                ended: j.ended,
                start: j.points[0].time,
                end: j.points.at(-1).time,
                metres: j.points.reduce((m, p, i) => i ? m + f.metres(j.points[i - 1], p) : 0, 0),
                top: Math.max(...j.points.map(p => p.speed ?? 0)),
                line: j.points.map(p => [p.lon, p.lat]),
            })),
            events: blocks.filter(b => b.type === "events").flatMap(b => b.records).map(e => ({ time: e.time, text: f.EVENTS[e.code] || "Event " + e.code })),
        };
    }

    state()
    {
        const t = this.trip;
        return {
            now: this.now,
            usage: this.usage,
            gps: this.gps_since === null ? "off" : this.usage.ms - this.gps_since < FIX_AFTER * 1000 ? "searching" : "fix",
            joined: !!this.network.session,
            covered: this.network.covered,
            ignition: this.ignition,
            light: this.light(),
            car: this.car,
            place: this.place,
            destinations: this.destinations(),
            trip: t && { to: t.to, towed: t.towed, part: t.at / t.along.at(-1) },
        };
    }
}
