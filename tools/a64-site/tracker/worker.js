// Runs the simulation (sim.js) beside the page: keeps its time at the wanted
// multiple of real time, and tells the page what happens.
import { Simulation } from "./sim.js";

const sleep = ms => new Promise(r => setTimeout(r, ms));
const here = name => new URL(name, import.meta.url);
const post = (type, data) => postMessage({ type, data });

let speed = 10, paused = false, skip_until = 0, skipped = false;
const orders = [];

onmessage = ({ data: { order, value } }) =>
{
    if(order === "speed") speed = value;
    else if(order === "pause") paused = value;
    else orders.push([order, value]);
};

async function get(name)
{
    const r = await fetch(here(name));
    if(!r.ok) throw new Error(name + ": " + r.status);
    return r;
}

async function main()
{
    const [wasm, firmware, { routes }] = await Promise.all([
        get("v86-cm.wasm").then(r => r.arrayBuffer()),
        get("firmware.bin").then(r => r.arrayBuffer()).then(b => new Uint8Array(b)),
        get("routes.json").then(r => r.json()),
    ]);
    const emit = (type, data) =>
    {
        if(type === "message" && skip_until) skip_until = 0, skipped = true;
        post(type, data);
    };
    const s = await Simulation.create({ wasm, firmware, routes, emit, start: Math.floor(Date.now() / 1000) });
    const obey = {
        go: to => s.go(to, false),
        tow: to => s.go(to, true),
        ignition: on => { if(!s.trip) s.set_ignition(on); },
        bump: () => s.bump_car(),
        cover: on => s.cover(on),
        cut: () => s.cut_power(),
        press: () => s.press(),
        // To the next message, a day at most (it reports at least that often)
        skip: () => { if(!s.trip) skip_until = s.now + 26 * 3600; },
        sync: () => s.sync().catch(e => emit("log", { time: s.now, kind: "bad", text: "Phone sync failed: " + e.message })),
    };

    let last = performance.now(), rate = 0;
    for(;;)
    {
        while(orders.length)
        {
            const [order, value] = orders.shift();
            await obey[order](value);
        }
        const now = performance.now(), wall = Math.min(0.25, (now - last) / 1000), from = s.now;
        last = now;
        if(!paused)
        {
            // Whole seconds of a drive at a time, and never so long that
            // the page's next order has to wait
            let left = skip_until ? Math.max(0, skip_until - s.now) : wall * speed;
            while(left > 0 && performance.now() - now < 60)
            {
                const step = Math.min(left, skip_until ? 10 : 1);
                s.advance(step);
                left = skip_until ? skip_until - s.now : left - step;
            }
            if(skip_until && s.now >= skip_until) skip_until = 0, skipped = true;
            if(skip_until || skipped) rate = speed;
            else if(wall > 0) rate += ((s.now - from) / wall - rate) * 0.1;
            skipped = false;
        }
        post("state", { ...s.state(), rate, skipping: !!skip_until });
        await sleep(40);
    }
}

main().catch(e => post("failed", e.message));
