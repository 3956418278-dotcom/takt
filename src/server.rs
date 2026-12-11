//! Zero-bloat keep-alive multi-threaded HTTP/1.1 global multi-shard server with live GTFS-RT.

use std::collections::HashMap;
use std::fmt::Write as FmtWrite;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::format::TaktIndex;
use crate::gtfs_rt::{fetch_rt_bytes, parse_gtfs_rt_feeds, RtLookupTables, RtOverlay};
use crate::otp_json::{
    format_date, parse_otp_date, parse_otp_modes, parse_otp_time, render_otp_plan_json,
    write_json_str,
};
use crate::raptor::{compute_isochrone, plan, RaptorScratch, RouteRequest};
use crate::ui::INSPECTOR_HTML;

pub struct ShardRuntime {
    pub index: TaktIndex,
    pub center_lat: f64,
    pub center_lon: f64,
    pub sample_from: (f64, f64),
    pub sample_to: (f64, f64),
    pub rt_urls: Vec<String>,
    pub rt_overlay: RwLock<RtOverlay>,
}

struct SharedState {
    shards: Vec<Arc<ShardRuntime>>,
    queries_served: AtomicU64,
}

/// Load a single `.takt` file or every `*.takt` shard inside a directory.
pub fn load_shards<P: AsRef<Path>>(
    path: P,
    rt_bindings: &[(Option<String>, String)],
) -> io::Result<Vec<Arc<ShardRuntime>>> {
    let p = path.as_ref();
    let mut files = Vec::new();
    if p.is_dir() {
        for ent in fs::read_dir(p)? {
            let ent = ent?;
            let ep = ent.path();
            if ep.extension().and_then(|s| s.to_str()) == Some("takt") {
                files.push(ep);
            }
        }
        files.sort();
    } else {
        files.push(p.to_path_buf());
    }
    if files.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("no .takt files found in {}", p.display()),
        ));
    }

    let mut out = Vec::with_capacity(files.len());
    for f in files {
        let idx = TaktIndex::open(&f)?;
        let stops = idx.stops();
        let (mut sum_lat, mut sum_lon, mut cnt) = (0.0f64, 0.0f64, 0usize);
        let mut active = Vec::new();
        for (i, s) in stops.iter().enumerate() {
            if s.pattern_count > 0 {
                sum_lat += s.lat as f64;
                sum_lon += s.lon as f64;
                cnt += 1;
                active.push(i);
            }
        }
        let center_lat = if cnt > 0 { sum_lat / cnt as f64 } else { 0.0 };
        let center_lon = if cnt > 0 { sum_lon / cnt as f64 } else { 0.0 };
        // Pick two representative stops close to the city center so sample routes are crisp!
        active.sort_by(|&a, &b| {
            let da = (stops[a].lat as f64 - center_lat).hypot(stops[a].lon as f64 - center_lon);
            let db = (stops[b].lat as f64 - center_lat).hypot(stops[b].lon as f64 - center_lon);
            da.total_cmp(&db)
        });
        let sample_from = if active.len() > 20 {
            let s = &stops[active[active.len() / 20]];
            (s.lat as f64, s.lon as f64)
        } else if !active.is_empty() {
            let s = &stops[active[0]];
            (s.lat as f64, s.lon as f64)
        } else {
            (center_lat, center_lon)
        };
        let sample_to = if active.len() > 10 {
            let s = &stops[active[(active.len() / 3).min(active.len() - 1)]];
            (s.lat as f64, s.lon as f64)
        } else if active.len() > 1 {
            let s = &stops[active[1]];
            (s.lat as f64, s.lon as f64)
        } else {
            (center_lat, center_lon)
        };

        let mut rt_urls = Vec::new();
        for (target_shard, url) in rt_bindings {
            match target_shard {
                None => rt_urls.push(url.clone()),
                Some(sname) if sname == &idx.name => rt_urls.push(url.clone()),
                _ => {}
            }
        }

        out.push(Arc::new(ShardRuntime {
            index: idx,
            center_lat,
            center_lon,
            sample_from,
            sample_to,
            rt_urls,
            rt_overlay: RwLock::new(RtOverlay::default()),
        }));
    }
    Ok(out)
}

pub fn serve(
    shards: Vec<Arc<ShardRuntime>>,
    bind_addr: &str,
    num_threads: usize,
    rt_interval_sec: u64,
) -> io::Result<()> {
    // Launch background GTFS-RT pollers for any shards configured with --rt
    for shard in &shards {
        if !shard.rt_urls.is_empty() {
            let sh = Arc::clone(shard);
            let interval = rt_interval_sec.max(5);
            // Initial synchronous fetch so live RT is hot on the very first request
            let lut = RtLookupTables::build(&sh.index);
            sync_rt_once(&sh, &lut);
            thread::spawn(move || loop {
                thread::sleep(Duration::from_secs(interval));
                sync_rt_once(&sh, &lut);
            });
        }
    }

    let total_mib: f64 = shards
        .iter()
        .map(|s| s.index.file_size() as f64 / (1024.0 * 1024.0))
        .sum();
    let total_stops: usize = shards.iter().map(|s| s.index.stops().len()).sum();
    let total_trips: usize = shards.iter().map(|s| s.index.trips().len()).sum();

    let state = Arc::new(SharedState {
        shards,
        queries_served: AtomicU64::new(0),
    });

    let listener = TcpListener::bind(bind_addr)?;
    let workers = num_threads.max(1);
    eprintln!(
        "takt v2 listening on http://{} ({} workers, {} shard(s), {:.2} MiB mmap, {} stops, {} trips, RSS {:.2} MiB)",
        bind_addr,
        workers,
        state.shards.len(),
        total_mib,
        total_stops,
        total_trips,
        read_rss_mib()
    );

    let (tx, rx) = std::sync::mpsc::sync_channel::<TcpStream>(1024);
    let rx = Arc::new(Mutex::new(rx));

    for _ in 0..workers {
        let rx_c = Arc::clone(&rx);
        let st_c = Arc::clone(&state);
        thread::spawn(move || {
            // Lazy per-shard RaptorScratch map (only allocates buffers for shards actually queried!)
            let mut scratches: HashMap<usize, RaptorScratch> = HashMap::new();
            loop {
                let stream = {
                    let guard = rx_c.lock().unwrap();
                    match guard.recv() {
                        Ok(s) => s,
                        Err(_) => break,
                    }
                };
                handle_connection(stream, &st_c, &mut scratches);
            }
        });
    }

    for conn in listener.incoming() {
        match conn {
            Ok(stream) => {
                let _ = stream.set_nodelay(true);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));
                if tx.send(stream).is_err() {
                    break;
                }
            }
            Err(e) => eprintln!("accept error: {}", e),
        }
    }
    Ok(())
}

fn sync_rt_once(shard: &ShardRuntime, lut: &RtLookupTables) {
    let mut payloads = Vec::new();
    for url in &shard.rt_urls {
        match fetch_rt_bytes(url) {
            Ok(b) if !b.is_empty() => payloads.push(b),
            Ok(_) => {}
            Err(e) => eprintln!("  [rt:{}] fetch error: {}", shard.index.name, e),
        }
    }
    if !payloads.is_empty() {
        let ov = parse_gtfs_rt_feeds(&payloads, lut);
        eprintln!(
            "  [rt:{}] synced {} entities -> {} matched trips ({} canceled)",
            shard.index.name,
            ov.raw_entities,
            ov.matched_trips,
            ov.canceled_trips.len()
        );
        if let Ok(mut guard) = shard.rt_overlay.write() {
            *guard = ov;
        }
    }
}

fn handle_connection(
    stream: TcpStream,
    state: &SharedState,
    scratches: &mut HashMap<usize, RaptorScratch>,
) {
    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::with_capacity(4096, stream);
    let mut line = String::with_capacity(512);

    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let req_line = line.trim_end_matches(&['\r', '\n'][..]);
        if req_line.is_empty() {
            continue;
        }
        let mut parts = req_line.split_whitespace();
        let method = parts.next().unwrap_or("");
        let target = parts.next().unwrap_or("/");
        let version = parts.next().unwrap_or("HTTP/1.1");

        let mut keep_alive = version.eq_ignore_ascii_case("HTTP/1.1");
        loop {
            let mut hline = String::new();
            match reader.read_line(&mut hline) {
                Ok(0) | Err(_) => {
                    keep_alive = false;
                    break;
                }
                Ok(_) => {
                    let trimmed = hline.trim();
                    if trimmed.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = trimmed.split_once(':') {
                        if k.eq_ignore_ascii_case("connection") {
                            let vl = v.trim().to_ascii_lowercase();
                            if vl.contains("close") {
                                keep_alive = false;
                            } else if vl.contains("keep-alive") {
                                keep_alive = true;
                            }
                        }
                    }
                }
            }
        }

        if method != "GET" && method != "HEAD" {
            let _ = write_response(
                &mut writer,
                405,
                "Method Not Allowed",
                "application/json",
                b"{\"error\":\"method not allowed\"}",
                keep_alive,
            );
            if !keep_alive {
                break;
            }
            continue;
        }

        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let (status, reason, ctype, body): (u16, &str, &str, Vec<u8>) = match path {
            "/" | "/ui" => (
                200,
                "OK",
                "text/html; charset=utf-8",
                INSPECTOR_HTML.as_bytes().to_vec(),
            ),
            "/health" | "/otp" => (
                200,
                "OK",
                "application/json",
                b"{\"status\":\"ok\",\"engine\":\"takt\",\"version\":\"0.2.0\"}".to_vec(),
            ),
            "/stats" => (200, "OK", "application/json", render_stats_json(state).into_bytes()),
            "/stops/nearby" => {
                let params = parse_query(query);
                match (
                    params.get("lat").and_then(|s| s.parse::<f64>().ok()),
                    params.get("lon").and_then(|s| s.parse::<f64>().ok()),
                ) {
                    (Some(lat), Some(lon)) => {
                        let radius = params
                            .get("radius")
                            .and_then(|s| s.parse::<f64>().ok())
                            .unwrap_or(500.0)
                            .clamp(10.0, 5000.0);
                        let mut out = String::from("{\"stops\":[");
                        let mut emitted = 0usize;
                        let mut found = Vec::new();
                        for sh in &state.shards {
                            if !sh.index.contains_point(lat, lon, 0.05) {
                                continue;
                            }
                            sh.index.stops_within(lat, lon, radius, &mut found);
                            for &(sidx, d) in found.iter().take(50) {
                                if emitted > 0 {
                                    out.push(',');
                                }
                                let st = &sh.index.stops()[sidx as usize];
                                out.push_str("{\"shard\":");
                                write_json_str(&mut out, &sh.index.name);
                                out.push_str(",\"id\":");
                                write_json_str(&mut out, sh.index.stop_id(sidx));
                                out.push_str(",\"name\":");
                                write_json_str(&mut out, sh.index.stop_name(sidx));
                                let _ = write!(
                                    out,
                                    ",\"lat\":{:.6},\"lon\":{:.6},\"dist_m\":{:.1}}}",
                                    st.lat, st.lon, d
                                );
                                emitted += 1;
                                if emitted >= 50 {
                                    break;
                                }
                            }
                            if emitted >= 50 {
                                break;
                            }
                        }
                        out.push_str("]}");
                        (200, "OK", "application/json", out.into_bytes())
                    }
                    _ => (
                        400,
                        "Bad Request",
                        "application/json",
                        b"{\"error\":\"lat and lon required\"}".to_vec(),
                    ),
                }
            }
            "/isochrone" => {
                let params = parse_query(query);
                match select_and_parse_isochrone(state, &params) {
                    Ok((shard_idx, req, max_sec)) => {
                        let sh = &state.shards[shard_idx];
                        let sc = scratches
                            .entry(shard_idx)
                            .or_insert_with(|| RaptorScratch::new(&sh.index, 6));
                        let t0 = Instant::now();
                        let rt_guard = sh.rt_overlay.read().ok();
                        let reached = compute_isochrone(&sh.index, &req, max_sec, sc, rt_guard.as_deref());
                        let elapsed_us = t0.elapsed().as_micros() as u64;
                        state.queries_served.fetch_add(1, Ordering::Relaxed);
                        let body = render_isochrone_json(&sh.index, &req, max_sec, &reached, elapsed_us);
                        (200, "OK", "application/json", body.into_bytes())
                    }
                    Err(msg) => {
                        let mut err = String::from("{\"error\":");
                        write_json_str(&mut err, &msg);
                        err.push('}');
                        (400, "Bad Request", "application/json", err.into_bytes())
                    }
                }
            }
            "/plan" | "/otp/routers/default/plan" => {
                let params = parse_query(query);
                match select_and_parse_plan(state, &params) {
                    Ok((shard_idx, req)) => {
                        let sh = &state.shards[shard_idx];
                        let sc = scratches
                            .entry(shard_idx)
                            .or_insert_with(|| RaptorScratch::new(&sh.index, 6));
                        let t0 = Instant::now();
                        let rt_guard = sh.rt_overlay.read().ok();
                        let itins = plan(&sh.index, &req, sc, rt_guard.as_deref());
                        let elapsed_us = t0.elapsed().as_micros() as u64;
                        state.queries_served.fetch_add(1, Ordering::Relaxed);
                        let body = render_otp_plan_json(&sh.index, &req, &itins, elapsed_us);
                        (200, "OK", "application/json", body.into_bytes())
                    }
                    Err(msg) => {
                        let mut err = String::from("{\"error\":");
                        write_json_str(&mut err, &msg);
                        err.push('}');
                        (400, "Bad Request", "application/json", err.into_bytes())
                    }
                }
            }
            _ => (
                404,
                "Not Found",
                "application/json",
                b"{\"error\":\"not found\"}".to_vec(),
            ),
        };

        let send_body = if method == "HEAD" { &[][..] } else { &body[..] };
        if write_response(&mut writer, status, reason, ctype, send_body, keep_alive).is_err() {
            break;
        }
        if !keep_alive {
            break;
        }
    }
}

fn write_response(
    w: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
    keep_alive: bool,
) -> io::Result<()> {
    let conn = if keep_alive { "keep-alive" } else { "close" };
    let hdr = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nAccess-Control-Allow-Origin: *\r\nConnection: {}\r\n\r\n",
        status,
        reason,
        content_type,
        body.len(),
        conn
    );
    w.write_all(hdr.as_bytes())?;
    if !body.is_empty() {
        w.write_all(body)?;
    }
    w.flush()
}

fn parse_query(q: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in q.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        map.insert(pct_decode(k), pct_decode(v));
    }
    map
}

fn pct_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
            out.push(bytes[i]);
            i += 1;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn parse_lat_lon(s: &str) -> Option<(f64, f64)> {
    let coord = s.rsplit("::").next().unwrap_or(s);
    let (a, b) = coord.split_once(',')?;
    let lat: f64 = a.trim().parse().ok()?;
    let lon: f64 = b.trim().parse().ok()?;
    if lat.is_finite() && lon.is_finite() {
        Some((lat, lon))
    } else {
        None
    }
}

fn find_stop_by_id(idx: &TaktIndex, raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    let bare = trimmed.split_once(':').map(|(_, r)| r).unwrap_or(trimmed);
    for i in 0..idx.stops().len() {
        let sid = idx.stop_id(i as u32);
        if sid == trimmed || sid == bare {
            return Some(i as u32);
        }
    }
    None
}

fn select_and_parse_isochrone(
    state: &SharedState,
    p: &HashMap<String, String>,
) -> Result<(usize, RouteRequest, u32), String> {
    let fp = p
        .get("fromPlace")
        .or_else(|| p.get("from"))
        .and_then(|s| parse_lat_lon(s))
        .ok_or_else(|| "missing fromPlace (expected lat,lon)".to_string())?;
    let max_sec = p
        .get("maxSec")
        .or_else(|| p.get("cutoffSec"))
        .and_then(|s| s.split(',').filter_map(|v| v.trim().parse::<u32>().ok()).max())
        .unwrap_or(3600)
        .clamp(300, 10800);

    let chosen = if let Some(sname) = p.get("shard") {
        state
            .shards
            .iter()
            .position(|s| &s.index.name == sname)
            .unwrap_or(0)
    } else {
        let mut best: Option<(usize, f64)> = None;
        for (i, sh) in state.shards.iter().enumerate() {
            if sh.index.contains_point(fp.0, fp.1, 0.05) {
                let h = sh.index.header();
                let area = ((h.max_lat - h.min_lat) as f64 * (h.max_lon - h.min_lon) as f64).abs();
                if best.map_or(true, |b| area < b.1) {
                    best = Some((i, area));
                }
            }
        }
        best.map(|b| b.0).unwrap_or(0)
    };

    let idx = &state.shards[chosen].index;
    let date_days = p
        .get("date")
        .and_then(|s| parse_otp_date(s))
        .unwrap_or(idx.header().base_date_days);
    let dep_sec = p
        .get("time")
        .and_then(|s| parse_otp_time(s))
        .unwrap_or(8 * 3600 + 30 * 60);
    let max_walk_m = p
        .get("maxWalkDistance")
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(1000.0)
        .clamp(100.0, 3000.0);
    let mode_mask = p
        .get("mode")
        .map(|s| parse_otp_modes(s))
        .unwrap_or_else(|| RouteRequest::default().mode_mask);

    Ok((
        chosen,
        RouteRequest {
            from_lat: fp.0,
            from_lon: fp.1,
            date_days,
            dep_sec,
            max_walk_m,
            mode_mask,
            ..RouteRequest::default()
        },
        max_sec,
    ))
}

fn render_isochrone_json(
    idx: &TaktIndex,
    req: &RouteRequest,
    max_sec: u32,
    reached: &[crate::raptor::ReachableStop],
    elapsed_us: u64,
) -> String {
    let mut c15 = 0usize;
    let mut c30 = 0usize;
    let mut c45 = 0usize;
    let mut c60 = 0usize;
    for r in reached {
        if r.travel_sec <= 900 {
            c15 += 1;
        }
        if r.travel_sec <= 1800 {
            c30 += 1;
        }
        if r.travel_sec <= 2700 {
            c45 += 1;
        }
        if r.travel_sec <= 3600 {
            c60 += 1;
        }
    }

    let mut out = String::with_capacity(reached.len() * 48 + 256);
    out.push_str("{\"shard\":");
    write_json_str(&mut out, &idx.name);
    let _ = write!(
        out,
        ",\"osmStreets\":{},\"origin\":[{:.6},{:.6}],\"maxSec\":{},\"totalTimeMs\":{:.3},\"totalTimeUs\":{},\"totalStops\":{},\"summary\":{{\"within15m\":{},\"within30m\":{},\"within45m\":{},\"within60m\":{}}},\"stops\":[",
        idx.has_osm(),
        req.from_lat,
        req.from_lon,
        max_sec,
        elapsed_us as f64 / 1000.0,
        elapsed_us,
        reached.len(),
        c15,
        c30,
        c45,
        c60
    );
    // Compact [lat, lon, travel_sec, name] tuples for ultra-fast browser rendering
    for (i, r) in reached.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(out, "[{:.5},{:.5},{},", r.lat, r.lon, r.travel_sec);
        write_json_str(&mut out, idx.stop_name(r.stop_idx));
        out.push(']');
    }
    out.push_str("]}");
    out
}

/// Automatically dispatch global `(from, to)` or `fromStopId/toStopId` to the matching `.takt` shard.
fn select_and_parse_plan(
    state: &SharedState,
    p: &HashMap<String, String>,
) -> Result<(usize, RouteRequest), String> {
    // Explicit ?shard=<name> override if provided
    if let Some(sname) = p.get("shard") {
        if let Some(pos) = state.shards.iter().position(|s| &s.index.name == sname) {
            return parse_plan_for_shard(&state.shards[pos].index, p).map(|r| (pos, r));
        }
    }

    // Coordinate-based shard routing (pick tightest bounding-box shard covering both origin & dest)
    let fp_ll = p
        .get("fromPlace")
        .or_else(|| p.get("from"))
        .and_then(|s| parse_lat_lon(s));
    let tp_ll = p
        .get("toPlace")
        .or_else(|| p.get("to"))
        .and_then(|s| parse_lat_lon(s));

    if let (Some((flat, flon)), Some((tlat, tlon))) = (fp_ll, tp_ll) {
        let mut best: Option<(usize, f64)> = None;
        for (i, sh) in state.shards.iter().enumerate() {
            if sh.index.contains_point(flat, flon, 0.05) && sh.index.contains_point(tlat, tlon, 0.05)
            {
                let h = sh.index.header();
                let area = ((h.max_lat - h.min_lat) as f64 * (h.max_lon - h.min_lon) as f64).abs();
                if best.map_or(true, |b| area < b.1) {
                    best = Some((i, area));
                }
            }
        }
        let chosen = best.map(|b| b.0).unwrap_or(0);
        return parse_plan_for_shard(&state.shards[chosen].index, p).map(|r| (chosen, r));
    }

    // Stop-ID-based lookup across shards
    for (i, sh) in state.shards.iter().enumerate() {
        if let Ok(req) = parse_plan_for_shard(&sh.index, p) {
            return Ok((i, req));
        }
    }

    parse_plan_for_shard(&state.shards[0].index, p).map(|r| (0, r))
}

fn parse_plan_for_shard(idx: &TaktIndex, p: &HashMap<String, String>) -> Result<RouteRequest, String> {
    let mut from_stop_idx = p.get("fromStopId").and_then(|s| find_stop_by_id(idx, s));
    let mut to_stop_idx = p.get("toStopId").and_then(|s| find_stop_by_id(idx, s));

    let from = if let Some(si) = from_stop_idx {
        let st = &idx.stops()[si as usize];
        (st.lat as f64, st.lon as f64)
    } else {
        let fp = p
            .get("fromPlace")
            .or_else(|| p.get("from"))
            .ok_or_else(|| "missing fromPlace or fromStopId".to_string())?;
        if let Some(ll) = parse_lat_lon(fp) {
            ll
        } else if let Some(si) = find_stop_by_id(idx, fp) {
            from_stop_idx = Some(si);
            let st = &idx.stops()[si as usize];
            (st.lat as f64, st.lon as f64)
        } else {
            return Err("invalid fromPlace (expected lat,lon or stop_id)".to_string());
        }
    };

    let to = if let Some(si) = to_stop_idx {
        let st = &idx.stops()[si as usize];
        (st.lat as f64, st.lon as f64)
    } else {
        let tp = p
            .get("toPlace")
            .or_else(|| p.get("to"))
            .ok_or_else(|| "missing toPlace or toStopId".to_string())?;
        if let Some(ll) = parse_lat_lon(tp) {
            ll
        } else if let Some(si) = find_stop_by_id(idx, tp) {
            to_stop_idx = Some(si);
            let st = &idx.stops()[si as usize];
            (st.lat as f64, st.lon as f64)
        } else {
            return Err("invalid toPlace (expected lat,lon or stop_id)".to_string());
        }
    };

    let date_days = p
        .get("date")
        .and_then(|s| parse_otp_date(s))
        .unwrap_or(idx.header().base_date_days);
    let dep_sec = p
        .get("time")
        .and_then(|s| parse_otp_time(s))
        .unwrap_or(8 * 3600 + 30 * 60);
    let max_walk_m = p
        .get("maxWalkDistance")
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(1000.0)
        .clamp(50.0, 5000.0);
    let walk_speed_mps = p
        .get("walkSpeed")
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(1.33)
        .clamp(0.4, 3.0);
    let num_itineraries = p
        .get("numItineraries")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(3)
        .clamp(1, 10);
    let max_transfers = p
        .get("maxTransfers")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(4)
        .clamp(0, 6);
    let mode_mask = p
        .get("mode")
        .map(|s| parse_otp_modes(s))
        .unwrap_or_else(|| RouteRequest::default().mode_mask);

    Ok(RouteRequest {
        from_lat: from.0,
        from_lon: from.1,
        to_lat: to.0,
        to_lon: to.1,
        from_stop_idx,
        to_stop_idx,
        date_days,
        dep_sec,
        max_walk_m,
        walk_speed_mps,
        max_transfers,
        num_itineraries,
        mode_mask,
        board_slack_sec: 60,
        search_window_sec: 7200,
    })
}

pub fn read_rss_mib() -> f64 {
    if let Ok(s) = fs::read_to_string("/proc/self/status") {
        for line in s.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                if let Some(kb_str) = rest.split_whitespace().next() {
                    if let Ok(kb) = kb_str.parse::<f64>() {
                        return kb / 1024.0;
                    }
                }
            }
        }
    }
    0.0
}

fn render_stats_json(state: &SharedState) -> String {
    let total_mib: f64 = state
        .shards
        .iter()
        .map(|s| s.index.file_size() as f64 / (1024.0 * 1024.0))
        .sum();
    let total_stops: usize = state.shards.iter().map(|s| s.index.stops().len()).sum();
    let total_trips: usize = state.shards.iter().map(|s| s.index.trips().len()).sum();
    let total_st: usize = state.shards.iter().map(|s| s.index.stop_times().len()).sum();
    let total_street: usize = state.shards.iter().map(|s| s.index.street_nodes().len()).sum();

    let mut out = String::with_capacity(2048);
    let _ = write!(
        out,
        "{{\"engine\":\"takt\",\"version\":\"0.2.0\",\"rss_mib\":{:.2},\"total_index_mib\":{:.2},\"total_stops\":{},\"total_trips\":{},\"total_stop_times\":{},\"total_street_nodes\":{},\"queries_served\":{},\"shards\":[",
        read_rss_mib(),
        total_mib,
        total_stops,
        total_trips,
        total_st,
        total_street,
        state.queries_served.load(Ordering::Relaxed)
    );

    for (i, sh) in state.shards.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let h = sh.index.header();
        let (rt_matched, rt_canceled, rt_ts) = sh
            .rt_overlay
            .read()
            .map(|r| (r.matched_trips, r.canceled_trips.len(), r.feed_timestamp))
            .unwrap_or((0, 0, 0));
        out.push_str("{\"name\":");
        write_json_str(&mut out, &sh.index.name);
        let _ = write!(
            out,
            ",\"index_mib\":{:.2},\"has_osm\":{},\"stops\":{},\"routes\":{},\"trips\":{},\"stop_times\":{},\"street_nodes\":{},\"street_edges\":{},\"date_range\":[\"{}\",\"{}\"],\"bbox\":[{:.4},{:.4},{:.4},{:.4}],\"center_lat\":{:.6},\"center_lon\":{:.6},\"sample_from_lat\":{:.6},\"sample_from_lon\":{:.6},\"sample_to_lat\":{:.6},\"sample_to_lon\":{:.6},\"rt_matched_trips\":{},\"rt_canceled_trips\":{},\"rt_timestamp\":{}}}",
            sh.index.file_size() as f64 / (1024.0 * 1024.0),
            sh.index.has_osm(),
            sh.index.stops().len(),
            sh.index.routes().len(),
            sh.index.trips().len(),
            sh.index.stop_times().len(),
            sh.index.street_nodes().len(),
            sh.index.street_edges().len(),
            format_date(h.base_date_days),
            format_date(h.base_date_days + h.num_days as i32 - 1),
            h.min_lat,
            h.min_lon,
            h.max_lat,
            h.max_lon,
            sh.center_lat,
            sh.center_lon,
            sh.sample_from.0,
            sh.sample_from.1,
            sh.sample_to.0,
            sh.sample_to.1,
            rt_matched,
            rt_canceled,
            rt_ts
        );
    }

    out.push_str("]}");
    out
}
