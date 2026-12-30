// The v86-arm site's vehicle tracker page (tracker/) in headless Chrome: the
// tracker must join its network and report, a drive must give messages and,
// after a phone sync, a journey; without coverage its messages must go
// unheard; towing must raise the alarm. No page exceptions, nothing wider
// than the window, and no request to anywhere but the site, the map library
// and the map tiles.
//
//   SITE=http://localhost:8788 node tests/cm/tracker-page.mjs [screenshot-prefix]
//
// WIDTH=390 for a phone's screen; MAP=no blocks the map, which the page must
// do without. Needs google-chrome and the site (build.sh, or
// make build/v86-cm.wasm && tools/a64-site/tracker/build.sh build/a64-site).
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";

const SITE = process.env.SITE || "http://localhost:8788";
const WIDTH = +(process.env.WIDTH || 1280);
const MAP = process.env.MAP !== "no";
const OUT = process.argv[2];
const PORT = +(process.env.PORT || 9361);
const sleep = ms => new Promise(r => setTimeout(r, ms));
const ok = what => console.log(`ok  [${WIDTH}${MAP ? "" : ", no map"}] ${what}`);

const profile = mkdtempSync(path.join(tmpdir(), "v86-tracker-"));
const chrome = spawn("google-chrome", ["--headless=new", "--no-first-run", "--enable-unsafe-swiftshader", "--user-data-dir=" + profile,
    "--remote-debugging-port=" + PORT, "about:blank"], { stdio: "ignore", detached: true });
// (google-chrome is a script: the browser is its child, in its process group)
const cleanup = async () => { try { process.kill(-chrome.pid); } catch(e) {} await sleep(300); try { rmSync(profile, { recursive: true, force: true }); } catch(e) {} };

async function main()
{
    let targets;
    for(let i = 0; i < 50 && !targets; i++)
    {
        await sleep(200);
        try { targets = await (await fetch(`http://127.0.0.1:${PORT}/json/list`)).json(); } catch(e) {}
    }
    const ws = new WebSocket(targets.find(t => t.type === "page").webSocketDebuggerUrl);
    await new Promise(r => ws.addEventListener("open", r));
    let id = 0;
    const pending = new Map(), exceptions = [], hosts = new Set();
    ws.addEventListener("message", e =>
    {
        const m = JSON.parse(e.data);
        if(m.id && pending.has(m.id)) { pending.get(m.id)(m); pending.delete(m.id); }
        else if(m.method === "Runtime.exceptionThrown") exceptions.push(JSON.stringify(m.params.exceptionDetails).slice(0, 400));
        else if(m.method === "Network.requestWillBeSent" && /^http/.test(m.params.request.url)) hosts.add(new URL(m.params.request.url).host);
    });
    const send = (method, params = {}) => new Promise((resolve, reject) =>
    {
        const timer = setTimeout(() => reject(new Error(method + ": no answer from Chrome")), 30000);
        pending.set(++id, m => { clearTimeout(timer); resolve(m); });
        ws.send(JSON.stringify({ id, method, params }));
    });
    const ev = async expr =>
    {
        const r = (await send("Runtime.evaluate", { expression: expr, returnByValue: true })).result;
        if(r.exceptionDetails) throw new Error(expr.slice(0, 80) + ": " + r.exceptionDetails.exception?.description);
        return r.result.value;
    };
    const shot = async name =>
    {
        if(!OUT) return;
        const { cssContentSize: s } = (await send("Page.getLayoutMetrics")).result;
        const r = await send("Page.captureScreenshot", { format: "png", captureBeyondViewport: true, clip: { x: 0, y: 0, width: WIDTH, height: s.height, scale: 1 } });
        writeFileSync(`${OUT}-${WIDTH}-${name}.png`, Buffer.from(r.result.data, "base64"));
    };
    const until = async (what, expr, seconds = 25) =>
    {
        for(let i = 0; i < seconds * 5; i++)
        {
            if(await ev(expr)) return;
            await sleep(200);
        }
        throw new Error(`${what}: not within ${seconds} s; the log: ${await ev(`document.getElementById("log").innerText`)}`);
    };
    const log = `document.getElementById("log").innerText`;
    // A real click, where the button is
    const click = async css =>
    {
        await until(css + " enabled", `!document.querySelector('${css}').disabled`);
        const [x, y] = await ev(`(() => { const e = document.querySelector('${css}'); e.scrollIntoView({ block: "center" });
            const r = e.getBoundingClientRect(); return [r.x + r.width / 2, r.y + r.height / 2]; })()`);
        for(const type of ["mousePressed", "mouseReleased"]) await send("Input.dispatchMouseEvent", { type, x, y, button: "left", clickCount: 1 });
        await sleep(150);
    };

    await send("Runtime.enable");
    await send("Page.enable");
    await send("Network.enable");
    if(!MAP) await send("Network.setBlockedURLs", { urls: ["*jsdelivr*", "*openfreemap*"] });
    await send("Emulation.setDeviceMetricsOverride", { width: WIDTH, height: WIDTH < 600 ? 844 : 900, deviceScaleFactor: 1, mobile: WIDTH < 600 });
    await send("Page.navigate", { url: SITE + "/tracker/" });

    await until("joining", `${log}.includes("Joins the network") && ${log}.includes("Parked")`);
    ok("joins and reports");
    if(MAP) await until("the map", `!!document.querySelector("#map canvas")`);
    else await until("the note", `!document.getElementById("map-note").hidden`);

    const lamp = `document.getElementById("lamp").className`;
    assert.equal(await ev(lamp), "dark");
    await click("#press");
    await until("the light", `${lamp} === "blue" && document.getElementById("lamp-says").innerText.includes("paired")`, 5);
    await shot("pairing");
    await until("the end of pairing", `${lamp} === "dark"`);
    ok("the button: the light flashes blue, then goes dark");

    await click('input[name=speed][value="60"]');
    await click("#go");
    await until("driving", `document.getElementById("o-state").textContent === "Driving"`);
    await until("a green light", `${lamp} === "green"`);
    await sleep(1500);
    await shot("driving");
    await until("arriving", `${log}.includes("Ignition off")`);
    await until("parking", `document.getElementById("o-state").textContent === "Parked"`);
    await until("a dark light", `${lamp} === "dark"`);
    await click("#sync");
    await until("a journey", `document.querySelectorAll(".journey").length === 1`);
    const journey = await ev(`document.querySelector(".journey").innerText`);
    assert.match(journey, /^4\.[123] km/, journey);
    await sleep(2500);
    await shot("synced");
    ok("a drive, and its journey after a phone sync: " + journey.split("\n")[0]);

    await click("#cover");
    await click("#skip");
    await until("an unheard message", `${log}.includes("unheard")`);
    await click("#cover");
    await click("#cut");
    ok("no coverage: unheard");

    await click("#skip");
    await click("#tow");
    const rate = await ev(`document.getElementById("clock").innerText`);
    assert(+/at ([\d.]+)×/.exec(rate)?.[1] < 100, rate);
    await until("the alarm", `document.getElementById("o-state").textContent.startsWith("Alarm")`);
    await shot("alarm");
    ok("towed: alarm");

    const wide = await ev("document.documentElement.scrollWidth");
    assert(wide <= WIDTH, `the page is ${wide} wide`);
    assert.equal(await ev(`document.getElementById("failed").hidden`), true);
    assert.deepEqual(exceptions, []);
    const allowed = [new URL(SITE).host, "cdn.jsdelivr.net", "tiles.openfreemap.org"];
    assert.deepEqual([...hosts].filter(h => !allowed.includes(h)), []);
    ok("fits, no exceptions, no other requests: " + [...hosts].join(", "));
}

try { await main(); }
catch(e) { console.error(`FAILED [${WIDTH}]`, e.message); process.exitCode = 1; }
finally { await cleanup(); }
process.exit();
