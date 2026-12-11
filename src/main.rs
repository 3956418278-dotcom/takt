//! `takt` v2 — Global zero-copy mmap public transit router with OSM street walking & live GTFS-RT.

mod builder;
mod csv;
mod format;
mod geo;
mod gtfs_rt;
mod osm;
mod otp_json;
mod pb;
mod raptor;
mod server;
mod ui;

use std::env;
use std::path::PathBuf;
use std::process;
use std::sync::Arc;
use std::thread;
use std::time::Instant;

use crate::builder::{build_takt, BuildConfig};
use crate::format::TaktIndex;
use crate::gtfs_rt::{fetch_rt_bytes, parse_gtfs_rt_feeds, RtLookupTables};
use crate::otp_json::{
    format_date, format_hms, parse_otp_date, parse_otp_modes, parse_otp_time, render_otp_plan_json,
};
use crate::raptor::{plan, LegKind, RaptorScratch, RouteRequest};
use crate::server::{load_shards, read_rss_mib, serve};

fn print_usage() {
    eprintln!(
        "takt {} — global zero-copy mmap transit router (OSM streets + GTFS-RT + OTP API)\n\n\
         USAGE:\n\
         \ttakt build -o <out.takt> [--osm <region.osm.pbf>] [--max-transfer-m 500] <gtfs1.zip> [gtfs2.zip ...]\n\
         \ttakt info  <file.takt>\n\
         \ttakt route <file.takt> --from lat,lon --to lat,lon --date YYYY-MM-DD --time HH:MM:SS [--rt <url_or_pb>] [--num 3] [--max-walk 1000] [--mode TRANSIT,WALK] [--json]\n\
         \ttakt serve <file.takt|shards_dir/> [--bind 0.0.0.0:8080] [--threads 4] [--rt <url> | --rt <shard=url>] [--rt-interval 30]\n\
         \ttakt bench <file.takt> --date YYYY-MM-DD [--time 08:30:00] [--queries 500] [--threads 2] [--seed 42]",
        env!("CARGO_PKG_VERSION")
    );
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        print_usage();
        process::exit(1);
    }

    let res = match args[1].as_str() {
        "build" => cmd_build(&args[2..]),
        "info" => cmd_info(&args[2..]),
        "route" => cmd_route(&args[2..]),
        "serve" => cmd_serve(&args[2..]),
        "bench" => cmd_bench(&args[2..]),
        "-V" | "--version" => {
            println!("takt {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        "-h" | "--help" | "help" => {
            print_usage();
            Ok(())
        }
        other => Err(format!("unknown subcommand: {}", other)),
    };

    if let Err(e) = res {
        eprintln!("error: {}", e);
        process::exit(1);
    }
}

fn cmd_build(args: &[String]) -> Result<(), String> {
    let mut out_path: Option<String> = None;
    let mut inputs: Vec<String> = Vec::new();
    let mut cfg = BuildConfig::default();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-o" | "--output" => {
                i += 1;
                out_path = Some(args.get(i).ok_or("missing -o path")?.clone());
            }
            "--osm" => {
                i += 1;
                cfg.osm_pbf = Some(PathBuf::from(args.get(i).ok_or("missing --osm path")?));
            }
            "--max-transfer-m" => {
                i += 1;
                cfg.max_transfer_m = args
                    .get(i)
                    .ok_or("missing --max-transfer-m value")?
                    .parse()
                    .map_err(|_| "invalid --max-transfer-m")?;
            }
            a if a.starts_with('-') => return Err(format!("unknown flag: {}", a)),
            p => inputs.push(p.to_string()),
        }
        i += 1;
    }

    let out = out_path.ok_or("missing required -o <out.takt>")?;
    if inputs.is_empty() {
        return Err("provide at least one GTFS .zip or directory".to_string());
    }
    build_takt(&inputs, &out, &cfg).map_err(|e| e.to_string())
}

fn cmd_info(args: &[String]) -> Result<(), String> {
    let path = args.first().ok_or("usage: takt info <file.takt>")?;
    let t0 = Instant::now();
    let idx = TaktIndex::open(path).map_err(|e| e.to_string())?;
    let open_us = t0.elapsed().as_micros();
    let h = idx.header();
    println!("File:          {} (format v{})", path, h.version);
    println!("Size:          {:.2} MiB ({} bytes)", idx.file_size() as f64 / (1024.0 * 1024.0), idx.file_size());
    println!("mmap open:     {} µs | RSS: {:.2} MiB", open_us, read_rss_mib());
    println!("BBox:          [{:.4}, {:.4}] .. [{:.4}, {:.4}]", h.min_lat, h.min_lon, h.max_lat, h.max_lon);
    println!("Date range:    {} .. {} ({} days)", format_date(h.base_date_days), format_date(h.base_date_days + h.num_days as i32 - 1), h.num_days);
    println!("Transit:       {} stops | {} routes | {} patterns | {} trips | {} stop_times", idx.stops().len(), idx.routes().len(), idx.patterns().len(), idx.trips().len(), idx.stop_times().len());
    println!("Transfers:     {} ({})", idx.transfers().len(), if idx.has_osm() { "OSM street-routed" } else { "heuristic" });
    println!("OSM streets:   {} nodes | {} directed edges | {} grid cells", idx.street_nodes().len(), idx.street_edges().len(), idx.street_grid_cells().len());
    Ok(())
}

fn parse_lat_lon_arg(s: &str) -> Result<(f64, f64), String> {
    let (a, b) = s.split_once(',').ok_or("expected lat,lon")?;
    let lat: f64 = a.trim().parse().map_err(|_| "invalid lat")?;
    let lon: f64 = b.trim().parse().map_err(|_| "invalid lon")?;
    Ok((lat, lon))
}

fn cmd_route(args: &[String]) -> Result<(), String> {
    let path = args.first().ok_or("missing <file.takt>")?;
    let idx = TaktIndex::open(path).map_err(|e| e.to_string())?;

    let mut req = RouteRequest::default();
    req.date_days = idx.header().base_date_days;
    let mut from_set = false;
    let mut to_set = false;
    let mut as_json = false;
    let mut rt_sources: Vec<String> = Vec::new();

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--from" => {
                i += 1;
                let (lat, lon) = parse_lat_lon_arg(args.get(i).ok_or("missing --from")?)?;
                req.from_lat = lat;
                req.from_lon = lon;
                from_set = true;
            }
            "--to" => {
                i += 1;
                let (lat, lon) = parse_lat_lon_arg(args.get(i).ok_or("missing --to")?)?;
                req.to_lat = lat;
                req.to_lon = lon;
                to_set = true;
            }
            "--date" => {
                i += 1;
                req.date_days = parse_otp_date(args.get(i).ok_or("missing --date")?)
                    .ok_or("invalid --date (use YYYY-MM-DD)")?;
            }
            "--time" => {
                i += 1;
                req.dep_sec = parse_otp_time(args.get(i).ok_or("missing --time")?)
                    .ok_or("invalid --time (use HH:MM:SS)")?;
            }
            "--num" => {
                i += 1;
                req.num_itineraries = args.get(i).ok_or("missing --num")?.parse().map_err(|_| "invalid --num")?;
            }
            "--max-walk" => {
                i += 1;
                req.max_walk_m = args.get(i).ok_or("missing --max-walk")?.parse().map_err(|_| "invalid --max-walk")?;
            }
            "--mode" => {
                i += 1;
                req.mode_mask = parse_otp_modes(args.get(i).ok_or("missing --mode")?);
            }
            "--rt" => {
                i += 1;
                rt_sources.push(args.get(i).ok_or("missing --rt url/path")?.clone());
            }
            "--json" => as_json = true,
            a => return Err(format!("unknown flag: {}", a)),
        }
        i += 1;
    }

    if !from_set || !to_set {
        return Err("both --from lat,lon and --to lat,lon are required".to_string());
    }

    let rt_overlay = if !rt_sources.is_empty() {
        let mut payloads = Vec::new();
        for src in &rt_sources {
            payloads.push(fetch_rt_bytes(src)?);
        }
        let lut = RtLookupTables::build(&idx);
        let ov = parse_gtfs_rt_feeds(&payloads, &lut);
        if !as_json {
            eprintln!(
                "Loaded GTFS-RT: {} entities -> {} matched trips ({} canceled)",
                ov.raw_entities,
                ov.matched_trips,
                ov.canceled_trips.len()
            );
        }
        Some(ov)
    } else {
        None
    };

    let mut sc = RaptorScratch::new(&idx, req.max_transfers + 1);
    let t0 = Instant::now();
    let itins = plan(&idx, &req, &mut sc, rt_overlay.as_ref());
    let elapsed_us = t0.elapsed().as_micros() as u64;

    if as_json {
        println!("{}", render_otp_plan_json(&idx, &req, &itins, elapsed_us));
        return Ok(());
    }

    println!(
        "Found {} itineraries in {:.2} ms ({} µs) [osm={}, RSS {:.2} MiB]:",
        itins.len(),
        elapsed_us as f64 / 1000.0,
        elapsed_us,
        idx.has_osm(),
        read_rss_mib()
    );
    for (k, it) in itins.iter().enumerate() {
        println!(
            "\n#{}  {} -> {}  ({:.1} min | {} transfers | walk {:.0}m)",
            k + 1,
            format_hms(it.start_sec),
            format_hms(it.end_sec),
            it.duration_sec as f64 / 60.0,
            it.transfers,
            it.walk_distance_m
        );
        for leg in &it.legs {
            match &leg.kind {
                LegKind::Walk { street_routed } => {
                    let from_n = leg.from_stop.map(|s| idx.stop_name(s)).unwrap_or("Origin");
                    let to_n = leg.to_stop.map(|s| idx.stop_name(s)).unwrap_or("Destination");
                    println!(
                        "    WALK    {} -> {}  ({:.0}m, {:.1} min{})  {} -> {}",
                        format_hms(leg.start_sec),
                        format_hms(leg.end_sec),
                        leg.distance_m,
                        leg.end_sec.saturating_sub(leg.start_sec) as f64 / 60.0,
                        if *street_routed { ", OSM" } else { "" },
                        from_n,
                        to_n
                    );
                }
                LegKind::Transit {
                    route_idx,
                    trip_idx,
                    real_time,
                    departure_delay_sec,
                    intermediate_stops,
                    ..
                } => {
                    let rs = idx.route_short_name(*route_idx);
                    let rl = idx.route_long_name(*route_idx);
                    let rlabel = if !rs.is_empty() { rs } else { rl };
                    let from_n = leg.from_stop.map(|s| idx.stop_name(s)).unwrap_or("?");
                    let to_n = leg.to_stop.map(|s| idx.stop_name(s)).unwrap_or("?");
                    let rt_str = if *real_time {
                        format!(" [LIVE {:+}s]", departure_delay_sec)
                    } else {
                        String::new()
                    };
                    println!(
                        "    {:<7} {} -> {}  [{}]{} ({} stops, trip {})  {} -> {}",
                        leg.mode,
                        format_hms(leg.start_sec),
                        format_hms(leg.end_sec),
                        rlabel,
                        rt_str,
                        intermediate_stops.len() + 1,
                        idx.trip_id(*trip_idx),
                        from_n,
                        to_n
                    );
                }
            }
        }
    }
    Ok(())
}

fn cmd_serve(args: &[String]) -> Result<(), String> {
    let path = args
        .first()
        .ok_or("usage: takt serve <file.takt|shards_dir/> [--bind 0.0.0.0:8080] [--threads 4] [--rt shard=url]")?;
    let mut bind = "0.0.0.0:8080".to_string();
    let mut threads = thread::available_parallelism().map(|n| n.get()).unwrap_or(2);
    let mut rt_interval = 30u64;
    let mut rt_bindings: Vec<(Option<String>, String)> = Vec::new();

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--bind" | "-b" => {
                i += 1;
                bind = args.get(i).ok_or("missing --bind")?.clone();
            }
            "--threads" | "-t" => {
                i += 1;
                threads = args.get(i).ok_or("missing --threads")?.parse().map_err(|_| "invalid --threads")?;
            }
            "--rt-interval" => {
                i += 1;
                rt_interval = args.get(i).ok_or("missing --rt-interval")?.parse().map_err(|_| "invalid --rt-interval")?;
            }
            "--rt" => {
                i += 1;
                let spec = args.get(i).ok_or("missing --rt spec")?;
                // Support "shard_name=https://..." or bare "https://..."
                if !spec.starts_with("http://") && !spec.starts_with("https://") && !spec.starts_with("file://") {
                    if let Some((sh, url)) = spec.split_once('=') {
                        rt_bindings.push((Some(sh.to_string()), url.to_string()));
                        i += 1;
                        continue;
                    }
                }
                rt_bindings.push((None, spec.clone()));
            }
            a => return Err(format!("unknown flag: {}", a)),
        }
        i += 1;
    }

    let shards = load_shards(path, &rt_bindings).map_err(|e| e.to_string())?;
    serve(shards, &bind, threads, rt_interval).map_err(|e| e.to_string())
}

fn cmd_bench(args: &[String]) -> Result<(), String> {
    let path = args.first().ok_or("usage: takt bench <file.takt> --date YYYY-MM-DD")?;
    let idx = Arc::new(TaktIndex::open(path).map_err(|e| e.to_string())?);

    let mut date_days = idx.header().base_date_days;
    let mut dep_sec = 8 * 3600 + 30 * 60;
    let mut queries: usize = 500;
    let mut threads: usize = thread::available_parallelism().map(|n| n.get()).unwrap_or(2);
    let mut seed: u64 = 42;
    let mut num_itins: usize = 3;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--date" => {
                i += 1;
                date_days = parse_otp_date(args.get(i).ok_or("missing --date")?).ok_or("invalid --date")?;
            }
            "--time" => {
                i += 1;
                dep_sec = parse_otp_time(args.get(i).ok_or("missing --time")?).ok_or("invalid --time")?;
            }
            "--queries" | "-n" => {
                i += 1;
                queries = args.get(i).ok_or("missing --queries")?.parse().map_err(|_| "invalid --queries")?;
            }
            "--threads" | "-t" => {
                i += 1;
                threads = args.get(i).ok_or("missing --threads")?.parse().map_err(|_| "invalid --threads")?;
            }
            "--seed" => {
                i += 1;
                seed = args.get(i).ok_or("missing --seed")?.parse().map_err(|_| "invalid --seed")?;
            }
            "--num" => {
                i += 1;
                num_itins = args.get(i).ok_or("missing --num")?.parse().map_err(|_| "invalid --num")?;
            }
            a => return Err(format!("unknown flag: {}", a)),
        }
        i += 1;
    }

    let active: Vec<u32> = idx
        .stops()
        .iter()
        .enumerate()
        .filter_map(|(i, s)| if s.pattern_count > 0 { Some(i as u32) } else { None })
        .collect();
    if active.len() < 2 {
        return Err("not enough active stops".to_string());
    }

    let mut rng = seed ^ 0x9E37_79B9_7F4A_7C15;
    let mut next_u64 = || -> u64 {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };

    let stops = idx.stops();
    let mut pairs: Vec<RouteRequest> = Vec::with_capacity(queries);
    let mut attempts = 0;
    while pairs.len() < queries && attempts < queries * 50 {
        attempts += 1;
        let a = active[(next_u64() as usize) % active.len()];
        let b = active[(next_u64() as usize) % active.len()];
        if a == b {
            continue;
        }
        let sa = &stops[a as usize];
        let sb = &stops[b as usize];
        let d = crate::geo::haversine_m(sa.lat as f64, sa.lon as f64, sb.lat as f64, sb.lon as f64);
        if (1500.0..=25000.0).contains(&d) {
            let jitter_sec = (next_u64() % 3600) as u32;
            pairs.push(RouteRequest {
                from_lat: sa.lat as f64,
                from_lon: sa.lon as f64,
                to_lat: sb.lat as f64,
                to_lon: sb.lon as f64,
                date_days,
                dep_sec: dep_sec + jitter_sec,
                num_itineraries: num_itins,
                ..RouteRequest::default()
            });
        }
    }

    let pairs = Arc::new(pairs);
    let n_total = pairs.len();
    let t_start = Instant::now();
    let mut handles = Vec::new();

    for tid in 0..threads.max(1) {
        let idx_c = Arc::clone(&idx);
        let pairs_c = Arc::clone(&pairs);
        handles.push(thread::spawn(move || {
            let mut sc = RaptorScratch::new(&idx_c, 6);
            let mut lats = Vec::new();
            let mut found = 0usize;
            for q in (tid..n_total).step_by(threads.max(1)) {
                let tq = Instant::now();
                let res = plan(&idx_c, &pairs_c[q], &mut sc, None);
                let us = tq.elapsed().as_micros() as u64;
                if !res.is_empty() {
                    found += 1;
                }
                lats.push(us);
            }
            (lats, found)
        }));
    }

    let mut all_lats = Vec::with_capacity(n_total);
    let mut total_found = 0usize;
    for h in handles {
        let (mut l, f) = h.join().unwrap();
        all_lats.append(&mut l);
        total_found += f;
    }
    let wall = t_start.elapsed();
    all_lats.sort_unstable();

    let pct = |p: f64| -> u64 {
        let i = ((all_lats.len() as f64 * p).floor() as usize).min(all_lats.len().saturating_sub(1));
        all_lats[i]
    };
    let qps = n_total as f64 / wall.as_secs_f64();

    println!(
        "Benchmarked {} queries on {} threads in {:.3}s ({:.1} req/s) [osm={}]",
        n_total,
        threads.max(1),
        wall.as_secs_f64(),
        qps,
        idx.has_osm()
    );
    println!("  Routed:    {}/{} ({:.1}%)", total_found, n_total, 100.0 * total_found as f64 / n_total as f64);
    println!(
        "  Latency:   p50 = {:.2} ms | p95 = {:.2} ms | p99 = {:.2} ms | max = {:.2} ms",
        pct(0.50) as f64 / 1000.0,
        pct(0.95) as f64 / 1000.0,
        pct(0.99) as f64 / 1000.0,
        *all_lats.last().unwrap_or(&0) as f64 / 1000.0
    );
    println!("  RSS:       {:.2} MiB | mmap file: {:.2} MiB", read_rss_mib(), idx.file_size() as f64 / (1024.0 * 1024.0));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::{
        pack_stop_time, unpack_arr, unpack_dwell_raw, unpack_no_dropoff, unpack_no_pickup,
        DWELL_OVERFLOW_SENTINEL,
    };
    use crate::geo::{
        civil_from_days, days_from_civil, encode_polyline, parse_gtfs_date, parse_gtfs_time,
        weekday_mon0,
    };
    use crate::gtfs_rt::{RtOverlay, TripRtUpdate};
    use std::fs;

    #[test]
    fn test_packed_stop_time_roundtrip() {
        let (w, ov) = pack_stop_time(30_600, 30_690, false, true);
        assert!(!ov);
        assert_eq!(unpack_arr(w), 30_600);
        assert_eq!(unpack_dwell_raw(w), 90);
        assert!(!unpack_no_pickup(w));
        assert!(unpack_no_dropoff(w));

        let (w2, ov2) = pack_stop_time(95_000, 100_000, true, false);
        assert!(ov2);
        assert_eq!(unpack_arr(w2), 95_000);
        assert_eq!(unpack_dwell_raw(w2), DWELL_OVERFLOW_SENTINEL);
        assert!(unpack_no_pickup(w2));
        assert!(!unpack_no_dropoff(w2));
    }

    #[test]
    fn test_dates_and_times() {
        let d = days_from_civil(2026, 12, 10);
        assert_eq!(civil_from_days(d), (2026, 12, 10));
        assert_eq!(weekday_mon0(d), 3);
        assert_eq!(parse_gtfs_date("20261210"), Some(d));
        assert_eq!(parse_otp_date("2026-12-10"), Some(d));
        assert_eq!(parse_otp_date("12-10-2026"), Some(d));
        assert_eq!(parse_gtfs_time("25:15:30"), Some(25 * 3600 + 15 * 60 + 30));
        assert_eq!(parse_otp_time("8:30am"), Some(8 * 3600 + 30 * 60));
        assert_eq!(parse_otp_time("1:15pm"), Some(13 * 3600 + 15 * 60));
    }

    #[test]
    fn test_polyline_encoding() {
        let enc = encode_polyline(&[(38.5, -120.2), (40.7, -120.95), (43.252, -126.453)]);
        assert_eq!(enc, "_p~iF~ps|U_ulLnnqC_mqNvxq`@");
    }

    #[test]
    fn test_synthetic_gtfs_fifo_transfer_and_rt_delay_cancel() {
        let dir = std::env::temp_dir().join(format!("takt_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        fs::write(
            dir.join("agency.txt"),
            "agency_id,agency_name,agency_timezone\nA1,TestTransit,UTC\n",
        )
        .unwrap();
        fs::write(
            dir.join("calendar.txt"),
            "service_id,monday,tuesday,wednesday,thursday,friday,saturday,sunday,start_date,end_date\nWK,1,1,1,1,1,0,0,20261201,20261231\n",
        )
        .unwrap();
        fs::write(
            dir.join("calendar_dates.txt"),
            "service_id,date,exception_type\nWK,20261211,2\n",
        )
        .unwrap();
        fs::write(
            dir.join("stops.txt"),
            "stop_id,stop_name,stop_lat,stop_lon\nS1,Origin St,40.0000,-70.0000\nS2,Hub A,40.0200,-70.0000\nS3,Hub B,40.0210,-70.0000\nS4,Dest St,40.0500,-70.0000\n",
        )
        .unwrap();
        fs::write(
            dir.join("routes.txt"),
            "route_id,agency_id,route_short_name,route_long_name,route_type\nR1,A1,L1,Line 1,1\nR2,A1,L2,Line 2,3\n",
        )
        .unwrap();
        fs::write(
            dir.join("trips.txt"),
            "route_id,service_id,trip_id,trip_headsign\nR1,WK,T1,Slow\nR1,WK,T2,Express\nR2,WK,T3,Connector\n",
        )
        .unwrap();
        fs::write(
            dir.join("stop_times.txt"),
            "trip_id,arrival_time,departure_time,stop_id,stop_sequence\n\
             T1,08:00:00,08:00:00,S1,1\nT1,08:30:00,08:30:00,S2,2\n\
             T2,08:05:00,08:05:00,S1,1\nT2,08:15:00,08:15:00,S2,2\n\
             T3,08:22:00,08:22:00,S3,1\nT3,08:40:00,08:40:00,S4,2\n",
        )
        .unwrap();

        let out_file = dir.join("test.takt");
        build_takt(&[&dir], &out_file, &BuildConfig::default()).unwrap();
        let idx = TaktIndex::open(&out_file).unwrap();
        assert_eq!(idx.patterns().len(), 3);

        let mut sc = RaptorScratch::new(&idx, 5);
        let req = RouteRequest {
            from_lat: 40.0000,
            from_lon: -70.0000,
            to_lat: 40.0500,
            to_lon: -70.0000,
            date_days: days_from_civil(2026, 12, 10),
            dep_sec: 8 * 3600,
            num_itineraries: 3,
            ..RouteRequest::default()
        };
        let itins = plan(&idx, &req, &mut sc, None);
        assert!(!itins.is_empty());
        assert_eq!(itins[0].end_sec, 8 * 3600 + 40 * 60);

        // Live GTFS-RT test: delay T3 by +300s (5 min) -> arrival shifts to 08:45:00
        let lut = RtLookupTables::build(&idx);
        let t3_idx = lut.resolve_trips("T3").unwrap()[0];
        let t2_idx = lut.resolve_trips("T2").unwrap()[0];
        let mut ov = RtOverlay::default();
        ov.updates.insert(
            t3_idx,
            TripRtUpdate {
                canceled: false,
                trip_delay_sec: Some(300),
                ..TripRtUpdate::default()
            },
        );
        let itins_delayed = plan(&idx, &req, &mut sc, Some(&ov));
        assert_eq!(itins_delayed[0].end_sec, 8 * 3600 + 45 * 60);

        // Isochrone test: S4 reachable within 45 min (2700s), not within 20 min (1200s)
        let iso_45 = crate::raptor::compute_isochrone(&idx, &req, 2700, &mut sc, None);
        assert_eq!(iso_45.len(), 4);
        let iso_20 = crate::raptor::compute_isochrone(&idx, &req, 1200, &mut sc, None);
        assert!(iso_20.len() < 4);

        // Cancel T2 -> T1 arrives at 08:30 (too late for 08:27 delayed T3) -> 0 itineraries!
        ov.canceled_trips.insert(t2_idx);
        assert!(plan(&idx, &req, &mut sc, Some(&ov)).is_empty());

        // Calendar removal on 2026-12-11
        let mut req_off = req.clone();
        req_off.date_days = days_from_civil(2026, 12, 11);
        assert!(plan(&idx, &req_off, &mut sc, None).is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_frequencies_expansion_and_mta_suffix_rt() {
        let dir = std::env::temp_dir().join(format!("takt_freq_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        fs::write(dir.join("agency.txt"), "agency_id,agency_name,agency_timezone\nA1,Metro,UTC\n").unwrap();
        fs::write(dir.join("calendar.txt"), "service_id,monday,tuesday,wednesday,thursday,friday,saturday,sunday,start_date,end_date\nWK,1,1,1,1,1,1,1,20261201,20261231\n").unwrap();
        fs::write(dir.join("stops.txt"), "stop_id,stop_name,stop_lat,stop_lon\nS1,A,31.2300,121.4700\nS2,B,31.2400,121.4800\n").unwrap();
        fs::write(dir.join("routes.txt"), "route_id,agency_id,route_short_name,route_long_name,route_type\nM1,A1,Line 1,Metro 1,1\n").unwrap();
        fs::write(dir.join("trips.txt"), "route_id,service_id,trip_id,trip_headsign\nM1,WK,FREQ_BASE,B\nM1,WK,AFA26GEN-Weekday-00_081150_1..N15R,B\n").unwrap();
        fs::write(
            dir.join("stop_times.txt"),
            "trip_id,arrival_time,departure_time,stop_id,stop_sequence\n\
             FREQ_BASE,07:00:00,07:00:00,S1,1\nFREQ_BASE,07:10:00,07:10:00,S2,2\n\
             AFA26GEN-Weekday-00_081150_1..N15R,08:11:50,08:11:50,S1,1\nAFA26GEN-Weekday-00_081150_1..N15R,08:21:50,08:21:50,S2,2\n",
        ).unwrap();
        fs::write(
            dir.join("frequencies.txt"),
            "trip_id,start_time,end_time,headway_secs\nFREQ_BASE,07:00:00,08:00:00,300\n",
        ).unwrap();

        let out = dir.join("freq.takt");
        build_takt(&[&dir], &out, &BuildConfig::default()).unwrap();
        let idx = TaktIndex::open(&out).unwrap();
        // 12 expanded trips (07:00..07:55 every 5 min) + 1 MTA trip = 13 trips!
        assert_eq!(idx.trips().len(), 13);

        // Verify MTA short-suffix RT resolution
        let lut = RtLookupTables::build(&idx);
        assert!(lut.resolve_trips("081150_1..N15R").is_some());

        let _ = fs::remove_dir_all(&dir);
    }
}
