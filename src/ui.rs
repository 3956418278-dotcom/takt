//! Embedded global multi-shard interactive route & millisecond isochrone inspector UI.

pub const INSPECTOR_HTML: &str = r##"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>takt.global — Transit Routing & Millisecond City Isochrone</title>
  <link rel="stylesheet" href="https://unpkg.com/leaflet@1.9.4/dist/leaflet.css" />
  <style>
    :root {
      --bg: #0c0f14;
      --panel: #141922;
      --border: #242c3b;
      --text: #e6ecf5;
      --muted: #8b97ad;
      --accent: #38bdf8;
      --ok: #34d399;
      --warn: #fbbf24;
    }
    * { box-sizing: border-box; }
    html, body { margin: 0; height: 100%; background: var(--bg); color: var(--text); font-family: ui-sans-serif, system-ui, -apple-system, sans-serif; }
    .app { display: grid; grid-template-columns: 390px 1fr; height: 100vh; }
    .sidebar { background: var(--panel); border-right: 1px solid var(--border); display: flex; flex-direction: column; overflow: hidden; }
    .hdr { padding: 14px 18px; border-bottom: 1px solid var(--border); display: flex; align-items: baseline; justify-content: space-between; gap: 8px; }
    .brand { font-size: 18px; font-weight: 700; letter-spacing: 0.02em; }
    .brand span { color: var(--accent); }
    .badge { font-family: ui-monospace, monospace; font-size: 11px; color: var(--ok); background: rgba(52,211,153,0.12); padding: 3px 8px; border-radius: 999px; white-space: nowrap; }
    .tabs { display: grid; grid-template-columns: 1fr 1fr; padding: 10px 18px 0; gap: 6px; }
    .tab { padding: 7px 10px; border-radius: 6px; border: 1px solid var(--border); background: #0d1118; color: var(--muted); font-size: 12.5px; font-weight: 600; cursor: pointer; text-align: center; }
    .tab.active { background: rgba(56,189,248,0.16); color: var(--accent); border-color: var(--accent); }
    .form { padding: 12px 18px; border-bottom: 1px solid var(--border); display: grid; gap: 9px; }
    .row { display: grid; grid-template-columns: 1fr 1fr; gap: 8px; }
    label { display: block; font-size: 11px; color: var(--muted); margin-bottom: 3px; text-transform: uppercase; letter-spacing: 0.05em; }
    input, select, button {
      width: 100%; padding: 7px 10px; border-radius: 6px; border: 1px solid var(--border);
      background: #0d1118; color: var(--text); font-size: 13px; font-family: inherit;
    }
    button.primary { background: var(--accent); color: #06131c; font-weight: 700; border: none; cursor: pointer; }
    button.primary:hover { filter: brightness(1.08); }
    .metrics { padding: 9px 18px; border-bottom: 1px solid var(--border); display: flex; flex-wrap: wrap; gap: 10px; font-family: ui-monospace, monospace; font-size: 11.5px; color: var(--muted); }
    .metrics b { color: var(--text); }
    .results { flex: 1; overflow-y: auto; padding: 12px 18px; display: flex; flex-direction: column; gap: 10px; }
    .card { border: 1px solid var(--border); border-radius: 8px; padding: 12px; background: #0f141d; cursor: pointer; transition: border-color .15s; }
    .card.active, .card:hover { border-color: var(--accent); }
    .card-top { display: flex; justify-content: space-between; align-items: baseline; margin-bottom: 7px; }
    .dur { font-size: 16px; font-weight: 700; }
    .times { font-family: ui-monospace, monospace; font-size: 11.5px; color: var(--muted); }
    .chips { display: flex; flex-wrap: wrap; gap: 5px; margin-bottom: 7px; }
    .chip { font-size: 11px; font-weight: 700; padding: 2px 7px; border-radius: 4px; background: #263144; color: #fff; }
    .chip.rt { background: rgba(52,211,153,0.18); color: #34d399; border: 1px solid rgba(52,211,153,0.4); }
    .chip.late { background: rgba(251,191,36,0.18); color: #fbbf24; border: 1px solid rgba(251,191,36,0.45); }
    .legs { display: flex; flex-direction: column; gap: 5px; font-size: 12px; color: var(--muted); border-top: 1px solid var(--border); padding-top: 7px; }
    .leg b { color: var(--text); }
    .iso-grid { display: grid; grid-template-columns: 1fr 1fr; gap: 8px; }
    .iso-box { border: 1px solid var(--border); border-radius: 8px; padding: 10px 12px; background: #0f141d; }
    .iso-box .k { font-size: 11px; text-transform: uppercase; letter-spacing: 0.05em; display: flex; align-items: center; gap: 6px; color: var(--muted); }
    .dot { width: 9px; height: 9px; border-radius: 50%; display: inline-block; }
    .iso-box .v { font-size: 20px; font-weight: 700; margin-top: 4px; }
    .hint { font-size: 12px; color: var(--muted); line-height: 1.45; }
    #map { width: 100%; height: 100%; background: #0d1118; }
    .leaflet-tile-pane { filter: invert(100%) hue-rotate(180deg) brightness(90%) contrast(90%) saturate(85%); }
    .leaflet-control-attribution { background: rgba(12,15,20,0.8) !important; color: #8b97ad !important; }
    .leaflet-control-attribution a { color: #38bdf8 !important; }
  </style>
</head>
<body>
<div class="app">
  <aside class="sidebar">
    <div class="hdr">
      <div class="brand">takt<span>.global</span></div>
      <div class="badge" id="rssBadge">loading...</div>
    </div>
    <div class="tabs">
      <div class="tab active" id="tabRoute">Route A → B</div>
      <div class="tab" id="tabIso">Isochrone 等时圈</div>
    </div>
    <div class="form">
      <div>
        <label>Loaded Shard / Region</label>
        <select id="shardSelect"></select>
      </div>
      <div>
        <label id="fromLabel">Origin (click map to set A)</label>
        <input id="fromInput" placeholder="lat,lon" />
      </div>
      <div id="toGroup">
        <label>Destination (second click sets B)</label>
        <input id="toInput" placeholder="lat,lon" />
      </div>
      <div class="row">
        <div>
          <label>Date</label>
          <input id="dateInput" type="date" value="2026-12-10" />
        </div>
        <div>
          <label>Departure</label>
          <input id="timeInput" type="time" value="08:30" />
        </div>
      </div>
      <div class="row">
        <div>
          <label>Max Walk (m)</label>
          <input id="walkInput" type="number" value="1000" min="100" max="3000" step="100" />
        </div>
        <div id="numGroup">
          <label>Itineraries</label>
          <select id="numInput"><option>3</option><option selected>5</option><option>8</option></select>
        </div>
        <div id="isoCutGroup" style="display:none">
          <label>Max Time (min)</label>
          <select id="isoMaxInput"><option value="1800">30 min</option><option value="2700">45 min</option><option value="3600" selected>60 min</option><option value="5400">90 min</option></select>
        </div>
      </div>
      <button class="primary" id="goBtn">Route (OTP API)</button>
    </div>
    <div class="metrics" id="metrics">
      <span>Query: <b>—</b></span>
      <span>OSM Streets: <b>—</b></span>
    </div>
    <div class="results" id="results"></div>
  </aside>
  <main id="map"></main>
</div>

<script src="https://unpkg.com/leaflet@1.9.4/dist/leaflet.js"></script>
<script>
const canvasRenderer = L.canvas({ padding: 0.5 });
const map = L.map('map', { preferCanvas: true }).setView([42.36, -71.06], 12);
L.tileLayer('https://tile.openstreetmap.org/{z}/{x}/{y}.png', {
  maxZoom: 19, attribution: '&copy; OpenStreetMap contributors'
}).addTo(map);

let mode = 'route';
let markerA = null, markerB = null, clickStage = 0;
let routeLayers = L.layerGroup().addTo(map);
let shardsList = [];

function decodePolyline(str) {
  let index = 0, lat = 0, lng = 0, pts = [];
  while (index < str.length) {
    let b, shift = 0, result = 0;
    do { b = str.charCodeAt(index++) - 63; result |= (b & 0x1f) << shift; shift += 5; } while (b >= 0x20);
    lat += (result & 1) ? ~(result >> 1) : (result >> 1);
    shift = 0; result = 0;
    do { b = str.charCodeAt(index++) - 63; result |= (b & 0x1f) << shift; shift += 5; } while (b >= 0x20);
    lng += (result & 1) ? ~(result >> 1) : (result >> 1);
    pts.push([lat / 1e5, lng / 1e5]);
  }
  return pts;
}

function setMode(m) {
  mode = m;
  document.getElementById('tabRoute').classList.toggle('active', m === 'route');
  document.getElementById('tabIso').classList.toggle('active', m === 'isochrone');
  document.getElementById('toGroup').style.display = m === 'route' ? '' : 'none';
  document.getElementById('numGroup').style.display = m === 'route' ? '' : 'none';
  document.getElementById('isoCutGroup').style.display = m === 'isochrone' ? '' : 'none';
  document.getElementById('fromLabel').textContent = m === 'route' ? 'Origin (click map to set A)' : 'Commute Origin (click anywhere on map)';
  document.getElementById('goBtn').textContent = m === 'route' ? 'Route (OTP API)' : 'Compute City Isochrone';
  if (m === 'isochrone' && markerB) { map.removeLayer(markerB); markerB = null; }
  runActive();
}

function setOrigin(lat, lon) {
  document.getElementById('fromInput').value = `${lat.toFixed(5)},${lon.toFixed(5)}`;
  if (markerA) markerA.setLatLng([lat, lon]);
  else markerA = L.circleMarker([lat, lon], { radius: 8, color: '#ffffff', weight: 2, fillColor: '#10b981', fillOpacity: 1 }).addTo(map).bindTooltip('Origin');
}

function setDest(lat, lon) {
  document.getElementById('toInput').value = `${lat.toFixed(5)},${lon.toFixed(5)}`;
  if (markerB) markerB.setLatLng([lat, lon]);
  else markerB = L.circleMarker([lat, lon], { radius: 8, color: '#ffffff', weight: 2, fillColor: '#f43f5e', fillOpacity: 1 }).addTo(map).bindTooltip('Destination');
}

map.on('click', (e) => {
  if (mode === 'isochrone') {
    setOrigin(e.latlng.lat, e.latlng.lng);
    runIsochrone();
    return;
  }
  if (clickStage % 2 === 0) setOrigin(e.latlng.lat, e.latlng.lng);
  else { setDest(e.latlng.lat, e.latlng.lng); runQuery(); }
  clickStage++;
});

function drawItinerary(it) {
  routeLayers.clearLayers();
  const bounds = [];
  for (const leg of it.legs) {
    const pts = decodePolyline(leg.legGeometry.points);
    pts.forEach(p => bounds.push(p));
    const color = leg.transitLeg ? (leg.routeColor ? '#' + leg.routeColor : '#38bdf8') : '#e2e8f0';
    const opts = leg.transitLeg
      ? { color, weight: 5, opacity: 0.94 }
      : { color, weight: 3.2, dashArray: leg.streetRouted ? '5 5' : '2 6', opacity: 0.9 };
    L.polyline(pts, opts).addTo(routeLayers).bindPopup(`${leg.mode} ${leg.route || ''} (${Math.round(leg.duration / 60)} min, ${Math.round(leg.distance)} m)`);
    if (leg.transitLeg) {
      L.circleMarker([leg.from.lat, leg.from.lon], { radius: 5, color: '#fff', fillColor: color, fillOpacity: 1 }).addTo(routeLayers).bindTooltip(leg.from.name);
      L.circleMarker([leg.to.lat, leg.to.lon], { radius: 5, color: '#fff', fillColor: color, fillOpacity: 1 }).addTo(routeLayers).bindTooltip(leg.to.name);
    }
  }
  if (bounds.length) map.fitBounds(bounds, { padding: [45, 45] });
}

async function runQuery() {
  const from = document.getElementById('fromInput').value.trim();
  const to = document.getElementById('toInput').value.trim();
  if (!from || !to) return;
  const date = document.getElementById('dateInput').value;
  const time = document.getElementById('timeInput').value + ':00';
  const walk = document.getElementById('walkInput').value;
  const num = document.getElementById('numInput').value;
  const url = `/otp/routers/default/plan?fromPlace=${encodeURIComponent(from)}&toPlace=${encodeURIComponent(to)}&date=${date}&time=${time}&maxWalkDistance=${walk}&numItineraries=${num}`;
  const res = await fetch(url);
  const data = await res.json();
  const us = data.debugOutput?.totalTimeUs ?? 0;
  const osm = data.debugOutput?.osmStreets ? 'YES' : 'NO';
  const shard = data.debugOutput?.shard || '—';
  document.getElementById('metrics').innerHTML = `<span>Query: <b>${(us/1000).toFixed(2)} ms</b></span><span>Shard: <b>${shard}</b></span><span>OSM: <b>${osm}</b></span>`;
  const box = document.getElementById('results');
  box.innerHTML = '';
  const itins = data.plan?.itineraries || [];
  if (!itins.length) {
    box.innerHTML = '<div class="hint">No transit itinerary found for this pair/time.</div>';
    routeLayers.clearLayers();
    return;
  }
  itins.forEach((it, i) => {
    const card = document.createElement('div');
    card.className = 'card' + (i === 0 ? ' active' : '');
    const chips = it.legs.map(l => {
      if (!l.transitLeg) return `<span class="chip" style="background:#334155">WALK ${Math.round(l.duration/60)}m${l.streetRouted ? ' · OSM' : ''}</span>`;
      const bg = l.routeColor ? '#' + l.routeColor : '#0284c7';
      let rtTag = '';
      if (l.realTime) {
        const dmin = Math.round((l.departureDelay || 0) / 60);
        rtTag = dmin > 0 ? ` <span class="chip late">LIVE +${dmin}m</span>` : ` <span class="chip rt">LIVE</span>`;
      }
      return `<span class="chip" style="background:${bg}">${l.route || l.mode}</span>${rtTag}`;
    }).join('');
    const legsHtml = it.legs.map(l => {
      if (!l.transitLeg) return `<div class="leg">Walk <b>${Math.round(l.distance)}m</b> (${Math.round(l.duration/60)}m${l.streetRouted ? ', OSM street' : ''}) → ${l.to.name}</div>`;
      const rtStr = l.realTime ? ` <b>[LIVE ${l.departureDelay >= 0 ? '+' : ''}${Math.round(l.departureDelay/60)}m]</b>` : '';
      return `<div class="leg"><b>${l.route || l.mode}</b>${rtStr} ${l.from.name} → ${l.to.name} (${Math.round(l.duration/60)} min)</div>`;
    }).join('');
    card.innerHTML = `
      <div class="card-top">
        <div class="dur">${Math.round(it.duration/60)} min</div>
        <div class="times">${it.transfers} transfer(s) · walk ${Math.round(it.walkDistance)}m</div>
      </div>
      <div class="chips">${chips}</div>
      <div class="legs">${legsHtml}</div>
    `;
    card.onclick = () => {
      document.querySelectorAll('.card').forEach(c => c.classList.remove('active'));
      card.classList.add('active');
      drawItinerary(it);
    };
    box.appendChild(card);
  });
  drawItinerary(itins[0]);
}

async function runIsochrone() {
  const from = document.getElementById('fromInput').value.trim();
  if (!from) return;
  const date = document.getElementById('dateInput').value;
  const time = document.getElementById('timeInput').value + ':00';
  const walk = document.getElementById('walkInput').value;
  const maxSec = document.getElementById('isoMaxInput').value;
  const url = `/isochrone?fromPlace=${encodeURIComponent(from)}&date=${date}&time=${time}&maxWalkDistance=${walk}&maxSec=${maxSec}`;
  const res = await fetch(url);
  const data = await res.json();
  routeLayers.clearLayers();

  document.getElementById('metrics').innerHTML = `<span>Isochrone: <b>${(data.totalTimeMs ?? 0).toFixed(2)} ms</b></span><span>Reached: <b>${data.totalStops ?? 0} stops</b></span><span>OSM: <b>${data.osmStreets ? 'YES' : 'NO'}</b></span>`;

  const stops = data.stops || [];
  const bounds = [];
  // Draw farthest rings first so inner faster rings stay crisp on top
  for (let i = stops.length - 1; i >= 0; i--) {
    const [lat, lon, sec, name] = stops[i];
    let color = '#f43f5e';
    if (sec <= 900) color = '#10b981';
    else if (sec <= 1800) color = '#38bdf8';
    else if (sec <= 2700) color = '#f59e0b';
    L.circleMarker([lat, lon], {
      renderer: canvasRenderer,
      radius: sec <= 900 ? 6 : 4.5,
      stroke: false,
      fillColor: color,
      fillOpacity: sec <= 1800 ? 0.82 : 0.62
    }).addTo(routeLayers).bindTooltip(`${name} (${Math.round(sec/60)} min)`);
    if (i % Math.max(1, Math.floor(stops.length / 80)) === 0) bounds.push([lat, lon]);
  }
  if (bounds.length) map.fitBounds(bounds, { padding: [35, 35], maxZoom: 13 });
  if (markerA) markerA.bringToFront();

  const sm = data.summary || {};
  document.getElementById('results').innerHTML = `
    <div class="iso-grid">
      <div class="iso-box"><div class="k"><span class="dot" style="background:#10b981"></span>≤ 15 min</div><div class="v">${sm.within15m ?? 0}</div></div>
      <div class="iso-box"><div class="k"><span class="dot" style="background:#38bdf8"></span>≤ 30 min</div><div class="v">${sm.within30m ?? 0}</div></div>
      <div class="iso-box"><div class="k"><span class="dot" style="background:#f59e0b"></span>≤ 45 min</div><div class="v">${sm.within45m ?? 0}</div></div>
      <div class="iso-box"><div class="k"><span class="dot" style="background:#f43f5e"></span>≤ 60 min</div><div class="v">${sm.within60m ?? 0}</div></div>
    </div>
    <div class="hint" style="margin-top:6px">
      Full-city reachability computed in a single <b>${(data.totalTimeMs ?? 0).toFixed(2)} ms</b> RAPTOR sweep on shard <b>${data.shard}</b>. Click anywhere on the map to recompute commute zones instantaneously.
    </div>
  `;
}

function runActive() {
  if (mode === 'isochrone') runIsochrone();
  else runQuery();
}

function selectShard(s) {
  map.setView([s.center_lat, s.center_lon], 12);
  setOrigin(s.sample_from_lat, s.sample_from_lon);
  if (mode === 'route') setDest(s.sample_to_lat, s.sample_to_lon);
  runActive();
}

document.getElementById('tabRoute').onclick = () => setMode('route');
document.getElementById('tabIso').onclick = () => setMode('isochrone');
document.getElementById('goBtn').onclick = runActive;
document.getElementById('shardSelect').onchange = (e) => {
  const s = shardsList[parseInt(e.target.value, 10)];
  if (s) selectShard(s);
};

const qs = new URLSearchParams(window.location.search);
if (qs.get('mode') === 'isochrone') {
  mode = 'isochrone';
  document.getElementById('tabRoute').classList.remove('active');
  document.getElementById('tabIso').classList.add('active');
  document.getElementById('toGroup').style.display = 'none';
  document.getElementById('numGroup').style.display = 'none';
  document.getElementById('isoCutGroup').style.display = '';
  document.getElementById('fromLabel').textContent = 'Commute Origin (click anywhere on map)';
  document.getElementById('goBtn').textContent = 'Compute City Isochrone';
}

fetch('/stats').then(r => r.json()).then(st => {
  document.getElementById('rssBadge').textContent = `RSS ${st.rss_mib.toFixed(1)} MiB · ${st.shards.length} shard(s)`;
  shardsList = st.shards || [];
  const sel = document.getElementById('shardSelect');
  sel.innerHTML = '';
  shardsList.forEach((s, idx) => {
    const opt = document.createElement('option');
    opt.value = idx;
    opt.textContent = `${s.name} (${s.index_mib.toFixed(1)} MiB${s.has_osm ? ' · OSM' : ''}${s.rt_matched_trips > 0 ? ' · LIVE ' + s.rt_matched_trips : ''})`;
    sel.appendChild(opt);
  });
  const wantShard = qs.get('shard');
  let pick = 0;
  if (wantShard) {
    const fi = shardsList.findIndex(s => s.name === wantShard);
    if (fi >= 0) pick = fi;
  }
  sel.value = String(pick);
  if (shardsList[pick]) {
    if (qs.get('from')) {
      const [a, b] = qs.get('from').split(',').map(Number);
      map.setView([a, b], 12);
      setOrigin(a, b);
      if (qs.get('to') && mode === 'route') {
        const [c, d] = qs.get('to').split(',').map(Number);
        setDest(c, d);
      }
      runActive();
    } else {
      selectShard(shardsList[pick]);
    }
  }
});
</script>
</body>
</html>
"##;
