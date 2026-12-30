// The vehicle tracker page's simulation (tools/a64-site/tracker/) without the
// page: the real firmware on the emulated board, the page's own radio
// network, car and phone.
//
//   make build/v86-cm.wasm && node tests/cm/tracker-sim.mjs [crypto|day|trouble]
//
// Without a name, runs all three at once, each in its own process.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { createCipheriv, createDecipheriv, randomBytes } from "node:crypto";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import * as lora from "../../tools/a64-site/tracker/lorawan.js";
import { Simulation } from "../../tools/a64-site/tracker/sim.js";

const read = p => readFileSync(new URL("../../" + p, import.meta.url));
const ok = what => console.log("ok  " + what);

async function simulation()
{
    const log = [], messages = [];
    let recorded = null;
    const s = await Simulation.create({
        wasm: read("build/v86-cm.wasm"),
        firmware: read("tools/a64-site/tracker/firmware.bin"),
        routes: JSON.parse(read("tools/a64-site/tracker/routes.json")).routes,
        start: 1_790_000_000,
        emit: (type, d) => type === "log" ? log.push(d) : type === "message" ? messages.push(d) : recorded = d,
    });
    const arrive = each =>
    {
        for(let i = 0; s.trip; i++)
        {
            assert(i < 1200, "still under way after 20 minutes");
            s.advance(1);
            each?.();
        }
    };
    const travel = (to, towed) =>
    {
        const from = s.now;
        s.go(to, towed);
        arrive();
        return s.now - from;
    };
    return { s, log, messages, travel, arrive, recorded: () => recorded };
}

const parts = {
    crypto()
    {
        const node = (make, key, b) => { const c = make("aes-128-ecb", key, null); c.setAutoPadding(false); return Buffer.concat([c.update(b), c.final()]).toString("hex"); };
        for(let i = 0; i < 2000; i++)
        {
            const [key, b] = [randomBytes(16), randomBytes(16)];
            assert.equal(lora.to_hex(lora.encrypt(new Uint8Array(key), new Uint8Array(b))), node(createCipheriv, key, b));
            assert.equal(lora.to_hex(lora.decrypt(new Uint8Array(key), new Uint8Array(b))), node(createDecipheriv, key, b));
        }
        // RFC 4493's examples
        const key = lora.from_hex("2b7e151628aed2a6abf7158809cf4f3c");
        const text = lora.from_hex("6bc1bee22e409f96e93d7e117393172aae2d8a571e03ac9c9eb76fac45af8e5130c81c46a35ce411");
        assert.equal(lora.to_hex(lora.cmac(key, new Uint8Array(0))), "bb1d6929");
        assert.equal(lora.to_hex(lora.cmac(key, text.slice(0, 16))), "070a16b4");
        assert.equal(lora.to_hex(lora.cmac(key, text)), "dfa66747");
        ok("AES and CMAC agree with Node's and RFC 4493");
    },

    async day()
    {
        const { s, log, messages, travel, arrive, recorded } = await simulation();
        s.advance(120);
        assert.equal(messages[0].kind, "join");
        assert.equal(messages[1].status.state, "parked");
        ok("starts, joins and reports");
        assert.equal(s.light(), null);
        s.press();
        s.advance(1);
        assert.deepEqual(s.light(), { colour: "blue", steady: false });
        s.advance(125);
        assert.equal(s.light(), null);
        ok("the button: the light flashes blue for two minutes");

        const wall = performance.now(), from = s.now, lights = new Set();
        s.go("zoo", false);
        arrive(() => lights.add(s.light()?.colour));
        const took = s.now - from;
        assert(lights.has("amber") && lights.has("green") && !lights.has("red") && !lights.has("blue"), [...lights].join());
        ok(`drive: ${took.toFixed()} s in ${((performance.now() - wall) / 1000).toFixed(1)} s (${(took * 1000 / (performance.now() - wall)).toFixed()} times real time)`);
        assert.equal(s.place, "zoo");
        s.advance(300);
        const states = messages.map(m => m.status?.state);
        assert(states.includes("driving") && states.at(-1) === "parked", states.join());
        assert(messages.slice(1).every(m => m.kind === "message"), JSON.stringify(messages.map(m => m.why)));
        await s.sync();
        const { journeys } = recorded();
        assert.equal(journeys.length, 1);
        assert(journeys[0].ended && Math.abs(journeys[0].metres / 4230 - 1) < 0.05, `${journeys[0].metres} m`);
        ok(`${messages.length} messages; phone sync: ${(journeys[0].metres / 1000).toFixed(2)} km, ${journeys[0].line.length} points`);
        assert.equal(await s.sync(), 0);

        const before = { ...s.usage, n: messages.length };
        const w = performance.now();
        s.advance(12 * 3600);
        assert.equal(s.usage.gnss, before.gnss);
        assert(s.usage.awake - before.awake < 60_000);
        const n = messages.length - before.n;
        assert(n >= 1 && n <= 3, `${n} messages overnight`);
        ok(`12 h parked: ${n} messages, GPS off, awake ${s.usage.awake - before.awake} ms; ${(performance.now() - w).toFixed()} ms to emulate`);

        s.bump_car();
        s.advance(600);
        assert(!messages.some(m => m.status?.state === "alarm"));
        ok("a bump: no alarm");
        // The phone may also collect while driving
        s.go("museum", false);
        s.advance(200);
        await s.sync();
        s.advance(12);
        assert.equal(s.light()?.colour, "green");
        arrive();
        s.advance(300);
        await s.sync();
        assert.equal(recorded().journeys.length, 2);
        assert(recorded().journeys[1].ended && recorded().journeys[1].metres > 3900);
        assert.equal(log.filter(l => l.kind === "bad").length, 0);
        ok("sync during a drive and after it: one whole journey");
    },

    async trouble()
    {
        const { s, messages, travel, arrive, recorded } = await simulation();
        s.advance(120);
        s.cover(false);
        s.go("zoo", false);
        s.advance(150);
        assert(messages.slice(2).length > 0 && messages.slice(2).every(m => m.kind === "lost"));
        s.cut_power();
        s.cover(true);
        arrive();
        s.advance(300);
        assert.equal(messages.filter(m => m.kind === "join").length, 1, "joined again");
        assert(messages.at(-1).kind === "message");
        await s.sync();
        const km = recorded().journeys.reduce((n, j) => n + j.metres, 0) / 1000;
        assert(km > 3 && km < 4.4, `${km} km`);
        assert(recorded().events.some(e => e.text === "Restarted"));
        ok(`no coverage, then a power cut: same session, ${km.toFixed(2)} of 4.23 km recorded`);

        s.advance(2 * 3600);
        const from = s.now;
        travel("museum", true);
        const alarm = messages.find(m => m.time > from && m.status?.state === "alarm");
        assert(alarm, "no alarm");
        assert.equal(alarm.status.ignition, false);
        s.advance(900);
        await s.sync();
        assert.equal(s.light(), null);
        ok(`towed: alarm after ${(alarm.time - from).toFixed()} s`);
    },
};

const name = process.argv[2];
if(name) await parts[name]();
else
{
    const codes = await Promise.all(Object.keys(parts).map(p => new Promise(r =>
        spawn(process.execPath, [fileURLToPath(import.meta.url), p], { stdio: "inherit" }).on("exit", r))));
    process.exitCode = codes.every(c => c === 0) ? 0 : 1;
}
