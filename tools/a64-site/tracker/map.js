// The map: the car, the positions its messages gave, and recorded journeys.
// The page works without it (no WebGL, or the library or tiles don't load).
const LIBRARY = "https://cdn.jsdelivr.net/npm/maplibre-gl@5.24.2/dist/maplibre-gl";
const JS = "sha384-X6kbdejl82fAIaiA17OIV7LfhWyT6rQvwuUjE6h1+vcrMM+DMjVkzy6lgHDrNksF";
const CSS = "sha384-uTttxo/aOKbdE5RlD/SPzSDoDmNvGlUYPjONi2MN/b7c9HPSvW07OIuyP7uL6jxK";
const STYLE = "https://tiles.openfreemap.org/styles/dark";
const BLANK = { version: 8, sources: {}, layers: [{ id: "bg", type: "background", paint: { "background-color": "#181818" } }] };
const colour = name => getComputedStyle(document.documentElement).getPropertyValue(name).trim();

function load(tag, attributes)
{
    return new Promise((resolve, reject) =>
    {
        const e = Object.assign(document.createElement(tag), { crossOrigin: "anonymous", onload: resolve, onerror: () => reject(new Error("the map library doesn't load")) }, attributes);
        document.head.append(e);
    });
}

const feature = (kind, type, coordinates, id) => ({ type: "Feature", properties: { kind, id }, geometry: { type, coordinates } });

export async function make_map(container, centre)
{
    await Promise.all([
        load("script", { src: LIBRARY + ".js", integrity: JS }),
        load("link", { rel: "stylesheet", href: LIBRARY + ".css", integrity: CSS }),
    ]);
    const { Map, NavigationControl, AttributionControl, LngLatBounds } = window.maplibregl;
    const map = new Map({ container, style: STYLE, center: centre, zoom: 13, attributionControl: false,
        dragRotate: false, pitchWithRotate: false, touchPitch: false, cooperativeGestures: matchMedia("(pointer: coarse)").matches });
    map.touchZoomRotate.disableRotation();
    map.addControl(new NavigationControl({ showCompass: false }), "top-right");
    map.addControl(new AttributionControl({ compact: true, customAttribution: "Routes: © OpenStreetMap contributors" }));

    let car = null, messages = [], journeys = [], chosen = null, ready = false, blank = false, follow = true;
    const draw_car = () => map.getSource("car")?.setData({ type: "FeatureCollection", features: car ? [feature("car", "Point", car)] : [] });
    const draw_rest = () => map.getSource("rest")?.setData({ type: "FeatureCollection", features: [
        ...journeys.map(j => feature(j.id === chosen ? "chosen" : "journey", "LineString", j.line, j.id)),
        ...messages.map(m => feature("message", "Point", m)),
    ] });

    map.on("style.load", () =>
    {
        const empty = { type: "geojson", data: { type: "FeatureCollection", features: [] } };
        map.addSource("rest", empty);
        map.addSource("car", empty);
        const layout = { "line-cap": "round", "line-join": "round" };
        const is = (...kinds) => ["in", ["get", "kind"], ["literal", kinds]];
        map.addLayer({ id: "casing", type: "line", source: "rest", layout, filter: is("journey", "chosen"), paint: { "line-color": "#111", "line-width": 8 } });
        map.addLayer({ id: "journeys", type: "line", source: "rest", layout, filter: is("journey", "chosen"),
            paint: { "line-color": colour("--recorded"), "line-width": ["match", ["get", "kind"], "chosen", 5, 3] } });
        map.addLayer({ id: "messages", type: "circle", source: "rest", filter: is("message"),
            paint: { "circle-radius": 5, "circle-color": "#111", "circle-stroke-color": colour("--sent"), "circle-stroke-width": 2.5 } });
        map.addLayer({ id: "car", type: "circle", source: "car", paint: { "circle-radius": 8, "circle-color": "#fff", "circle-stroke-color": "#111", "circle-stroke-width": 3 } });
        ready = true;
        draw_car();
        draw_rest();
    });
    map.on("error", () =>
    {
        // Without tiles the tracks are still worth showing
        if(ready || blank) return;
        blank = true;
        map.setStyle(BLANK, { diff: false });
    });
    map.on("dragstart", () => follow = false);
    // On a small map the credits fold away, behind their button, after a while
    map.once("load", () => setTimeout(() =>
    {
        const credits = container.querySelector(".maplibregl-ctrl-attrib");
        if(container.clientWidth < 600) credits?.classList.remove("maplibregl-compact-show");
    }, 5000));

    return {
        car(at)
        {
            if(car && car[0] === at[0] && car[1] === at[1]) return;
            car = at;
            draw_car();
            if(follow && !map.isMoving() && !map.getBounds().contains(at)) map.easeTo({ center: at, duration: 400 });
        },
        messages(list) { messages = list; draw_rest(); },
        journeys(list, id) { journeys = list; chosen = id; draw_rest(); },
        follow() { follow = true; },
        show(line)
        {
            follow = false;
            const b = line.reduce((b, p) => b.extend(p), new LngLatBounds(line[0], line[0]));
            map.fitBounds(b, { padding: 40, maxZoom: 16, duration: 400 });
        },
    };
}
