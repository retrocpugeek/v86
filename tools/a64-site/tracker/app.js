// The page: orders to the simulation (worker.js), and what it tells.
import { make_map } from "./map.js";

const $ = id => document.getElementById(id);
const PLACES = {
    museum: "Melbourne Museum",
    zoo: "Melbourne Zoo",
    brighton: "Brighton",
    williamstown: "Williamstown",
    werribee: "Werribee",
};
const STATES = { parked: "Parked", driving: "Driving", stopped: "Stopped", alarm: "Alarm: moving without ignition" };
const LIGHTS = {
    green: "A green flash every 5 seconds: all is well.",
    amber: "An amber flash every 5 seconds: no GPS position yet, or no network.",
    red: "A red flash: something in the tracker doesn't answer.",
    blue: "Flashing blue: for two minutes, a phone can be paired. (This page has no Bluetooth phone to try.)",
    dark: "Dark, as it is when parked and during an alarm.",
};
const LOG_LENGTH = 300;

const format = options => new Intl.DateTimeFormat("en-AU", { timeZone: "Australia/Melbourne", ...options });
const TIME = format({ hour: "2-digit", minute: "2-digit", second: "2-digit", hourCycle: "h23" });
const MINUTE = format({ hour: "2-digit", minute: "2-digit", hourCycle: "h23" });
const DAY = format({ weekday: "short", day: "numeric", month: "short" });
const at = (f, time) => f.format(time * 1000);
const lasting = s => s < 1 ? s.toFixed(1) + " s" : s < 120 ? Math.round(s) + " s" : s < 7200 ? Math.round(s / 60) + " min" : (s / 3600).toFixed(1) + " h";
const place_text = s => s.lat === null ? "No position" : `${s.lat.toFixed(5)}, ${s.lon.toFixed(5)}`;

const worker = new Worker(new URL("worker.js", import.meta.url), { type: "module" });
const order = (order, value) => worker.postMessage({ order, value });

function failed(why)
{
    $("failed").textContent = "The emulator has stopped: " + why + ". Reload the page to start again.";
    $("failed").hidden = false;
    for(const e of document.querySelectorAll("#press, #controls button, #controls input, #controls select")) e.disabled = true;
}
worker.onerror = e => failed(e.message || "it doesn't load");

let map = null, state = null, last_sent = null, last_heard = null, chosen = null, recorded = { journeys: [], events: [] };
const positions = [];

const log_item = (time, kind, text, detail) =>
{
    const li = document.createElement("li"), t = document.createElement("time"), body = document.createElement("div"), strong = document.createElement("strong");
    li.className = kind;
    t.textContent = at(TIME, time);
    t.title = at(DAY, time);
    strong.textContent = text;
    body.append(strong);
    if(detail)
    {
        const small = document.createElement("small");
        small.textContent = detail;
        body.append(small);
    }
    li.append(t, body);
    $("log").prepend(li);
    if($("log").children.length > LOG_LENGTH) $("log").lastChild.remove();
};

const told = {
    failed,

    log: ({ time, kind, text }) => log_item(time, kind, text),

    message(m)
    {
        last_sent = m.time;
        const radio = `${m.bytes} bytes at SF${m.sf} on ${(m.hz / 1e6).toFixed(1)} MHz, ${Math.round(m.airtime)} ms on the air`;
        if(m.kind === "lost") return log_item(m.time, "bad", m.what === "join" ? "Asks to join, unheard" : "Sends a message, unheard", radio);
        if(m.kind === "refused") return log_item(m.time, "bad", "The network drops " + m.why, radio);
        if(m.kind === "join") return log_item(m.time, "message", "Joins the network", radio);
        const s = m.status;
        if(!s) return log_item(m.time, "message", "Answers the network", radio);
        last_heard = m;
        const facts = [
            place_text(s) + (s.old ? " (old)" : ""),
            s.speed === null ? null : s.speed + " km/h",
            s.vehicle_volts && s.vehicle_volts.toFixed(1) + " V from the car",
            "battery " + s.tracker_volts.toFixed(2) + " V",
        ];
        log_item(m.time, s.state === "alarm" ? "message bad" : "message", STATES[s.state], facts.filter(Boolean).join(" · ") + "\n" + radio);
        if(s.lat !== null)
        {
            positions.push([s.lon, s.lat]);
            if(positions.length > 500) positions.shift();
            map?.messages(positions);
        }
    },

    journeys(r)
    {
        const newest = r.journeys.at(-1);
        if(newest && r.journeys.length > recorded.journeys.length) chosen = newest.id;
        recorded = r;
        show_journeys();
        const c = r.journeys.find(j => j.id === chosen);
        if(c && c.line.length > 1) map?.show(c.line);
    },

    state(s)
    {
        state = s;
        const { usage: u, trip } = s;
        const clock = document.createElement("small");
        clock.textContent = s.skipping ? " skipping ahead …" : $speed() ? ` running at ${s.rate < 9.5 ? s.rate.toFixed(1) : Math.round(s.rate)}×` : " paused";
        $("clock").replaceChildren(`${at(DAY, s.now)}, ${at(TIME, s.now)}`, clock);

        if($("to").dataset.place !== s.place)
        {
            $("to").dataset.place = s.place;
            $("to").replaceChildren(...s.destinations.map(d => new Option(PLACES[d] || d, d)));
        }
        for(const id of ["to", "go", "tow", "bump", "ignition", "skip"]) $(id).disabled = !!trip || s.skipping;
        for(const id of ["cut", "sync", "cover", "press"]) $(id).disabled = s.skipping;
        $("ignition").checked = s.ignition;
        $("progress").hidden = !trip;
        if(trip) $("progress").value = trip.part;

        // Shown at its own pace at any speed of time, or it would flicker
        const lamp = s.light ? s.light.colour + (s.light.steady ? " steady" : "") : "dark";
        if($("lamp").className !== lamp)
        {
            $("lamp").className = lamp;
            $("lamp-says").textContent = LIGHTS[s.light?.colour || "dark"];
        }

        $("t-power").textContent = s.ignition ? "The car's socket" : "Its own battery";
        $("t-cpu").textContent = `Awake ${lasting(u.awake / 1000)} of ${lasting(u.ms / 1000)}`;
        $("t-gps").textContent = { off: "Off", searching: "On, searching", fix: "On, position found" }[s.gps] + `; ${lasting(u.gnss / 1000)} in all`;
        $("t-radio").textContent = (last_sent === null ? "Nothing sent yet" : `Last sent ${lasting(Math.max(0, s.now - last_sent))} ago`) + `; ${lasting(u.transmit / 1000)} in all`;
        if(last_heard)
        {
            const h = last_heard.status;
            $("o-state").textContent = STATES[h.state];
            $("o-position").textContent = place_text(h) + (h.old ? " (old)" : "");
            $("o-heard").textContent = lasting(Math.max(0, s.now - last_heard.time)) + " ago";
        }
        map?.car([s.car.lon, s.car.lat]);
    },
};
worker.onmessage = ({ data: { type, data } }) => told[type](data);

function show_journeys()
{
    $("no-journeys").hidden = recorded.journeys.length > 0;
    $("journey-list").replaceChildren(...recorded.journeys.toReversed().map(j =>
    {
        const b = document.createElement("button"), small = document.createElement("small");
        b.type = "button";
        b.className = "journey";
        b.setAttribute("aria-pressed", j.id === chosen);
        b.append(`${(j.metres / 1000).toFixed(1)} km, ${lasting(j.end - j.start)}`, small);
        small.textContent = `${at(DAY, j.start)}, ${at(MINUTE, j.start)}–${at(MINUTE, j.end)} · up to ${j.top} km/h · ${j.line.length} points` + (j.ended ? "" : " · so far");
        b.onclick = () =>
        {
            chosen = j.id;
            show_journeys();
            map?.show(j.line);
        };
        return b;
    }));
    $("events").hidden = !recorded.events.length;
    $("event-list").replaceChildren(...recorded.events.toReversed().map(e =>
    {
        const li = document.createElement("li");
        li.textContent = `${at(DAY, e.time)}, ${at(TIME, e.time)}: ${e.text}`;
        return li;
    }));
    map?.journeys(recorded.journeys, chosen);
}

const $speed = () => +document.querySelector("input[name=speed]:checked").value;
for(const r of document.querySelectorAll("input[name=speed]")) r.onchange = () => order("speed", $speed());
order("speed", $speed()); // (a reload may keep an earlier choice)
$("go").onclick = () => { map?.follow(); order("go", $("to").value); };
$("tow").onclick = () => { map?.follow(); order("tow", $("to").value); };
$("bump").onclick = () => order("bump");
$("cut").onclick = () => order("cut");
$("sync").onclick = () => order("sync");
$("press").onclick = () => order("press");
$("skip").onclick = () => order("skip");
$("ignition").onchange = e => order("ignition", e.target.checked);
$("cover").onchange = e => order("cover", e.target.checked);
document.addEventListener("visibilitychange", () => order("pause", document.hidden));

make_map($("map"), [144.97305, -37.80313]).then(m =>
{
    map = m;
    if(state) map.car([state.car.lon, state.car.lat]);
    map.messages(positions);
    map.journeys(recorded.journeys, chosen);
}, e =>
{
    $("map").hidden = $("legend").hidden = true;
    $("map-note").textContent = "No map here (" + e.message + "). Everything else works without it.";
    $("map-note").hidden = false;
});
