//! Multi-feed GTFS + OpenStreetMap (`.osm.pbf`) compiler producing `.takt` v2 mmap shards.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::csv::{get_col, header_map, CsvReader, GtfsSource};
use crate::format::{
    pack_stop_time, AgencyRec, DwellOverflowRec, GridCellRec, PatternRec, RouteRec, Section,
    StopPatternRef, StopRec, StreetEdgeRec, StreetNodeRec, TaktHeader, TransferRec, TripRec,
    HEADER_FLAG_HAS_OSM, TAKT_MAGIC, TAKT_VERSION,
};
use crate::geo::{
    cell_coords, haversine_m, pack_cell_key, parse_gtfs_date, parse_gtfs_time, walk_distance_m,
    walk_time_sec, weekday_mon0, DEFAULT_WALK_SPEED_MPS, GRID_CELL_DEG,
};
use crate::osm::{build_osm_street_graph, corridor_cell_key, BuiltStreetGraph};

pub struct BuildConfig {
    pub max_transfer_m: f64,
    pub max_transfers_per_stop: usize,
    pub walk_speed_mps: f64,
    pub default_min_transfer_sec: u16,
    pub sibling_transfer_sec: u16,
    pub osm_pbf: Option<PathBuf>,
}

impl Default for BuildConfig {
    fn default() -> Self {
        Self {
            max_transfer_m: 500.0,
            max_transfers_per_stop: 64,
            walk_speed_mps: DEFAULT_WALK_SPEED_MPS,
            default_min_transfer_sec: 60,
            sibling_transfer_sec: 120,
            osm_pbf: None,
        }
    }
}

struct StringPool {
    buf: Vec<u8>,
    map: HashMap<String, (u32, u32)>,
}

impl StringPool {
    fn new() -> Self {
        Self {
            buf: Vec::with_capacity(1 << 20),
            map: HashMap::with_capacity(1 << 16),
        }
    }

    fn intern(&mut self, s: &str) -> (u32, u32) {
        if let Some(&res) = self.map.get(s) {
            return res;
        }
        let off = self.buf.len() as u32;
        let len = s.len() as u32;
        self.buf.extend_from_slice(s.as_bytes());
        self.map.insert(s.to_string(), (off, len));
        (off, len)
    }
}

struct RawStopTime {
    trip_idx: u32,
    seq: u32,
    stop_idx: u32,
    arr_sec: u32,
    dep_sec: u32,
    flags: u8,
}

struct RawTrip {
    id: (u32, u32),
    headsign: (u32, u32),
    route_idx: u32,
    service_idx: u32,
}

#[derive(Default)]
struct CalendarRule {
    weekdays: u8,
    start_date: Option<i32>,
    end_date: Option<i32>,
    added: Vec<i32>,
    removed: Vec<i32>,
}

struct RawExplicitTransfer {
    from_stop: u32,
    to_stop: u32,
    transfer_type: u8,
    min_time: Option<u16>,
}

struct RawFrequency {
    trip_idx: u32,
    start_sec: u32,
    end_sec: u32,
    headway_sec: u32,
}

pub fn build_takt<P: AsRef<Path>, Q: AsRef<Path>>(
    inputs: &[P],
    output: Q,
    cfg: &BuildConfig,
) -> io::Result<()> {
    let t0 = Instant::now();
    if inputs.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "no GTFS inputs provided"));
    }

    let mut pool = StringPool::new();
    let multi_feed = inputs.len() > 1;

    let mut agencies: Vec<AgencyRec> = Vec::new();
    let mut stops: Vec<StopRec> = Vec::new();
    let mut routes: Vec<RouteRec> = Vec::new();
    let mut services: Vec<CalendarRule> = Vec::new();
    let mut raw_trips: Vec<RawTrip> = Vec::new();
    let mut raw_stop_times: Vec<RawStopTime> = Vec::new();
    let mut raw_transfers: Vec<RawExplicitTransfer> = Vec::new();
    let mut raw_frequencies: Vec<RawFrequency> = Vec::new();
    let mut children_of_parent: HashMap<u32, Vec<u32>> = HashMap::new();

    for (feed_idx, input_path) in inputs.iter().enumerate() {
        let tf = Instant::now();
        let mut src = GtfsSource::open(input_path)?;
        let prefix = |raw: &str| -> String {
            if multi_feed {
                format!("{}:{}", feed_idx, raw)
            } else {
                raw.to_string()
            }
        };

        // 1. agency.txt
        let mut agency_map: HashMap<String, u32> = HashMap::new();
        let default_agency_idx = agencies.len() as u32;
        if let Some(bytes) = src.read_optional("agency.txt")? {
            let mut rdr = CsvReader::new(&bytes);
            let mut row = Vec::new();
            if rdr.next_record(&mut row) {
                let hm = header_map(&row);
                let c_id = hm.get("agency_id").copied();
                let c_name = hm.get("agency_name").copied();
                let c_tz = hm.get("agency_timezone").copied();
                while rdr.next_record(&mut row) {
                    let aid = get_col(&row, c_id);
                    let aname = get_col(&row, c_name);
                    let atz = get_col(&row, c_tz);
                    let idx = agencies.len() as u32;
                    let (id_off, id_len) = pool.intern(&prefix(if aid.is_empty() { "default" } else { aid }));
                    let (name_off, name_len) = pool.intern(if aname.is_empty() { "Transit" } else { aname });
                    let (tz_off, tz_len) = pool.intern(if atz.is_empty() { "UTC" } else { atz });
                    agencies.push(AgencyRec {
                        id_off,
                        id_len,
                        name_off,
                        name_len,
                        tz_off,
                        tz_len,
                    });
                    agency_map.insert(aid.to_string(), idx);
                }
            }
        }
        if agencies.len() as u32 == default_agency_idx {
            let (id_off, id_len) = pool.intern(&prefix("default"));
            let (name_off, name_len) = pool.intern("Transit");
            let (tz_off, tz_len) = pool.intern("UTC");
            agencies.push(AgencyRec {
                id_off,
                id_len,
                name_off,
                name_len,
                tz_off,
                tz_len,
            });
        }

        // 2. calendar.txt & calendar_dates.txt
        let mut service_map: HashMap<String, u32> = HashMap::new();
        let get_or_create_service = |sid: &str,
                                     smap: &mut HashMap<String, u32>,
                                     svec: &mut Vec<CalendarRule>|
         -> u32 {
            if let Some(&idx) = smap.get(sid) {
                return idx;
            }
            let idx = svec.len() as u32;
            svec.push(CalendarRule::default());
            smap.insert(sid.to_string(), idx);
            idx
        };

        if let Some(bytes) = src.read_optional("calendar.txt")? {
            let mut rdr = CsvReader::new(&bytes);
            let mut row = Vec::new();
            if rdr.next_record(&mut row) {
                let hm = header_map(&row);
                let c_sid = hm.get("service_id").copied();
                let c_days = [
                    hm.get("monday").copied(),
                    hm.get("tuesday").copied(),
                    hm.get("wednesday").copied(),
                    hm.get("thursday").copied(),
                    hm.get("friday").copied(),
                    hm.get("saturday").copied(),
                    hm.get("sunday").copied(),
                ];
                let c_start = hm.get("start_date").copied();
                let c_end = hm.get("end_date").copied();
                while rdr.next_record(&mut row) {
                    let sid = get_col(&row, c_sid);
                    if sid.is_empty() {
                        continue;
                    }
                    let idx = get_or_create_service(sid, &mut service_map, &mut services);
                    let mut mask = 0u8;
                    for (bit, &col) in c_days.iter().enumerate() {
                        if get_col(&row, col) == "1" {
                            mask |= 1 << bit;
                        }
                    }
                    let rule = &mut services[idx as usize];
                    rule.weekdays = mask;
                    rule.start_date = parse_gtfs_date(get_col(&row, c_start));
                    rule.end_date = parse_gtfs_date(get_col(&row, c_end));
                }
            }
        }

        if let Some(bytes) = src.read_optional("calendar_dates.txt")? {
            let mut rdr = CsvReader::new(&bytes);
            let mut row = Vec::new();
            if rdr.next_record(&mut row) {
                let hm = header_map(&row);
                let c_sid = hm.get("service_id").copied();
                let c_date = hm.get("date").copied();
                let c_exc = hm.get("exception_type").copied();
                while rdr.next_record(&mut row) {
                    let sid = get_col(&row, c_sid);
                    if sid.is_empty() {
                        continue;
                    }
                    let Some(d) = parse_gtfs_date(get_col(&row, c_date)) else {
                        continue;
                    };
                    let exc = get_col(&row, c_exc);
                    let idx = get_or_create_service(sid, &mut service_map, &mut services);
                    if exc == "1" {
                        services[idx as usize].added.push(d);
                    } else if exc == "2" {
                        services[idx as usize].removed.push(d);
                    }
                }
            }
        }

        // 3. stops.txt
        let mut stop_map: HashMap<String, u32> = HashMap::new();
        let mut pending_parents: Vec<(u32, String)> = Vec::new();
        if let Some(bytes) = src.read_optional("stops.txt")? {
            let mut rdr = CsvReader::new(&bytes);
            let mut row = Vec::new();
            if rdr.next_record(&mut row) {
                let hm = header_map(&row);
                let c_id = hm.get("stop_id").copied();
                let c_name = hm.get("stop_name").copied();
                let c_lat = hm.get("stop_lat").copied();
                let c_lon = hm.get("stop_lon").copied();
                let c_parent = hm.get("parent_station").copied();
                while rdr.next_record(&mut row) {
                    let sid = get_col(&row, c_id);
                    if sid.is_empty() {
                        continue;
                    }
                    let Ok(lat) = get_col(&row, c_lat).parse::<f32>() else {
                        continue;
                    };
                    let Ok(lon) = get_col(&row, c_lon).parse::<f32>() else {
                        continue;
                    };
                    if !lat.is_finite() || !lon.is_finite() || (lat == 0.0 && lon == 0.0) {
                        continue;
                    }
                    let sname = get_col(&row, c_name);
                    let parent = get_col(&row, c_parent);
                    let idx = stops.len() as u32;
                    let (id_off, id_len) = pool.intern(&prefix(sid));
                    let (name_off, name_len) = pool.intern(if sname.is_empty() { sid } else { sname });
                    stops.push(StopRec {
                        lat,
                        lon,
                        id_off,
                        id_len,
                        name_off,
                        name_len,
                        parent_stop: u32::MAX,
                        pattern_start: 0,
                        pattern_count: 0,
                        transfer_start: 0,
                        transfer_count: 0,
                        street_node: u32::MAX,
                        street_snap_m: 0,
                        min_self_transfer_sec: 0,
                    });
                    stop_map.insert(sid.to_string(), idx);
                    if !parent.is_empty() {
                        pending_parents.push((idx, parent.to_string()));
                    }
                }
            }
        }
        for (child_idx, parent_id) in pending_parents {
            if let Some(&p_idx) = stop_map.get(&parent_id) {
                stops[child_idx as usize].parent_stop = p_idx;
                children_of_parent.entry(p_idx).or_default().push(child_idx);
            }
        }

        // 4. routes.txt
        let mut route_map: HashMap<String, u32> = HashMap::new();
        if let Some(bytes) = src.read_optional("routes.txt")? {
            let mut rdr = CsvReader::new(&bytes);
            let mut row = Vec::new();
            if rdr.next_record(&mut row) {
                let hm = header_map(&row);
                let c_id = hm.get("route_id").copied();
                let c_agency = hm.get("agency_id").copied();
                let c_short = hm.get("route_short_name").copied();
                let c_long = hm.get("route_long_name").copied();
                let c_type = hm.get("route_type").copied();
                let c_color = hm.get("route_color").copied();
                while rdr.next_record(&mut row) {
                    let rid = get_col(&row, c_id);
                    if rid.is_empty() {
                        continue;
                    }
                    let aid = get_col(&row, c_agency);
                    let agency_idx = agency_map.get(aid).copied().unwrap_or(default_agency_idx);
                    let rshort = get_col(&row, c_short);
                    let rlong = get_col(&row, c_long);
                    let rtype: u16 = get_col(&row, c_type).parse().unwrap_or(3);
                    let rcolor = get_col(&row, c_color);

                    let idx = routes.len() as u32;
                    let (id_off, id_len) = pool.intern(&prefix(rid));
                    let (short_name_off, short_name_len) = pool.intern(rshort);
                    let (long_name_off, long_name_len) = pool.intern(rlong);
                    let (color_off, color_len) = pool.intern(rcolor);
                    routes.push(RouteRec {
                        id_off,
                        id_len,
                        short_name_off,
                        short_name_len,
                        long_name_off,
                        long_name_len,
                        color_off,
                        color_len,
                        agency_idx,
                        route_type: rtype,
                        _pad: 0,
                    });
                    route_map.insert(rid.to_string(), idx);
                }
            }
        }

        // 5. trips.txt
        let mut trip_map: HashMap<String, u32> = HashMap::new();
        if let Some(bytes) = src.read_optional("trips.txt")? {
            let mut rdr = CsvReader::new(&bytes);
            let mut row = Vec::new();
            if rdr.next_record(&mut row) {
                let hm = header_map(&row);
                let c_rid = hm.get("route_id").copied();
                let c_sid = hm.get("service_id").copied();
                let c_tid = hm.get("trip_id").copied();
                let c_head = hm.get("trip_headsign").copied();
                while rdr.next_record(&mut row) {
                    let tid = get_col(&row, c_tid);
                    let rid = get_col(&row, c_rid);
                    let sid = get_col(&row, c_sid);
                    let Some(&route_idx) = route_map.get(rid) else {
                        continue;
                    };
                    let Some(&service_idx) = service_map.get(sid) else {
                        continue;
                    };
                    let head = get_col(&row, c_head);
                    let idx = raw_trips.len() as u32;
                    let id = pool.intern(&prefix(tid));
                    let headsign = pool.intern(head);
                    raw_trips.push(RawTrip {
                        id,
                        headsign,
                        route_idx,
                        service_idx,
                    });
                    trip_map.insert(tid.to_string(), idx);
                }
            }
        }

        // 6. stop_times.txt
        if let Some(bytes) = src.read_optional("stop_times.txt")? {
            let mut slice = &bytes[..];
            if slice.starts_with(&[0xEF, 0xBB, 0xBF]) {
                slice = &slice[3..];
            }
            let first_nl = slice.iter().position(|&b| b == b'\n').unwrap_or(slice.len());
            let mut hdr_rdr = CsvReader::new(&slice[..first_nl]);
            let mut hdr_row = Vec::new();
            if hdr_rdr.next_record(&mut hdr_row) {
                let hm = header_map(&hdr_row);
                let c_tid = hm.get("trip_id").copied();
                let c_arr = hm.get("arrival_time").copied();
                let c_dep = hm.get("departure_time").copied();
                let c_stop = hm.get("stop_id").copied();
                let c_seq = hm.get("stop_sequence").copied();
                let c_pick = hm.get("pickup_type").copied();
                let c_drop = hm.get("drop_off_type").copied();

                let max_needed = [c_tid, c_arr, c_dep, c_stop, c_seq, c_pick, c_drop]
                    .into_iter()
                    .flatten()
                    .max()
                    .unwrap_or(0);

                let rest = if first_nl < slice.len() { &slice[first_nl + 1..] } else { &[] };
                let mut cols: Vec<&str> = Vec::with_capacity(max_needed + 4);
                let mut fallback_row: Vec<String> = Vec::new();

                for raw_line in rest.split(|&b| b == b'\n') {
                    let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
                    if line.is_empty() {
                        continue;
                    }
                    if !line.contains(&b'"') {
                        let Ok(line_str) = std::str::from_utf8(line) else {
                            continue;
                        };
                        cols.clear();
                        for part in line_str.split(',') {
                            cols.push(part.trim());
                        }
                        let tid = c_tid.and_then(|i| cols.get(i)).copied().unwrap_or("");
                        let Some(&trip_idx) = trip_map.get(tid) else {
                            continue;
                        };
                        let stop_s = c_stop.and_then(|i| cols.get(i)).copied().unwrap_or("");
                        let Some(&stop_idx) = stop_map.get(stop_s) else {
                            continue;
                        };
                        let seq: u32 = c_seq
                            .and_then(|i| cols.get(i))
                            .and_then(|s| s.parse().ok())
                            .unwrap_or(0);
                        let arr_sec = c_arr
                            .and_then(|i| cols.get(i))
                            .and_then(|s| parse_gtfs_time(s))
                            .unwrap_or(u32::MAX);
                        let dep_sec = c_dep
                            .and_then(|i| cols.get(i))
                            .and_then(|s| parse_gtfs_time(s))
                            .unwrap_or(arr_sec);
                        let arr_sec = if arr_sec == u32::MAX { dep_sec } else { arr_sec };
                        let no_pick = c_pick.and_then(|i| cols.get(i)).copied() == Some("1");
                        let no_drop = c_drop.and_then(|i| cols.get(i)).copied() == Some("1");
                        let flags = (no_pick as u8) | ((no_drop as u8) << 1);
                        raw_stop_times.push(RawStopTime {
                            trip_idx,
                            seq,
                            stop_idx,
                            arr_sec,
                            dep_sec,
                            flags,
                        });
                    } else {
                        let mut rdr = CsvReader::new(line);
                        if !rdr.next_record(&mut fallback_row) {
                            continue;
                        }
                        let tid = get_col(&fallback_row, c_tid);
                        let Some(&trip_idx) = trip_map.get(tid) else {
                            continue;
                        };
                        let stop_s = get_col(&fallback_row, c_stop);
                        let Some(&stop_idx) = stop_map.get(stop_s) else {
                            continue;
                        };
                        let seq: u32 = get_col(&fallback_row, c_seq).parse().unwrap_or(0);
                        let arr_sec = parse_gtfs_time(get_col(&fallback_row, c_arr)).unwrap_or(u32::MAX);
                        let dep_sec = parse_gtfs_time(get_col(&fallback_row, c_dep)).unwrap_or(arr_sec);
                        let arr_sec = if arr_sec == u32::MAX { dep_sec } else { arr_sec };
                        let no_pick = get_col(&fallback_row, c_pick) == "1";
                        let no_drop = get_col(&fallback_row, c_drop) == "1";
                        let flags = (no_pick as u8) | ((no_drop as u8) << 1);
                        raw_stop_times.push(RawStopTime {
                            trip_idx,
                            seq,
                            stop_idx,
                            arr_sec,
                            dep_sec,
                            flags,
                        });
                    }
                }
            }
        }

        // 7. frequencies.txt (headway-based schedules, e.g. metros/trams/buses)
        if let Some(bytes) = src.read_optional("frequencies.txt")? {
            let mut rdr = CsvReader::new(&bytes);
            let mut row = Vec::new();
            if rdr.next_record(&mut row) {
                let hm = header_map(&row);
                let c_tid = hm.get("trip_id").copied();
                let c_start = hm.get("start_time").copied();
                let c_end = hm.get("end_time").copied();
                let c_hw = hm.get("headway_secs").copied();
                while rdr.next_record(&mut row) {
                    let tid = get_col(&row, c_tid);
                    let Some(&trip_idx) = trip_map.get(tid) else {
                        continue;
                    };
                    let (Some(start_sec), Some(end_sec)) = (
                        parse_gtfs_time(get_col(&row, c_start)),
                        parse_gtfs_time(get_col(&row, c_end)),
                    ) else {
                        continue;
                    };
                    let headway_sec: u32 = get_col(&row, c_hw).parse().unwrap_or(0);
                    if headway_sec >= 30 && end_sec > start_sec {
                        raw_frequencies.push(RawFrequency {
                            trip_idx,
                            start_sec,
                            end_sec,
                            headway_sec,
                        });
                    }
                }
            }
        }

        // 8. transfers.txt
        if let Some(bytes) = src.read_optional("transfers.txt")? {
            let mut rdr = CsvReader::new(&bytes);
            let mut row = Vec::new();
            if rdr.next_record(&mut row) {
                let hm = header_map(&row);
                let c_from = hm.get("from_stop_id").copied();
                let c_to = hm.get("to_stop_id").copied();
                let c_type = hm.get("transfer_type").copied();
                let c_min = hm.get("min_transfer_time").copied();
                while rdr.next_record(&mut row) {
                    let fs = get_col(&row, c_from);
                    let ts = get_col(&row, c_to);
                    let (Some(&f_idx), Some(&t_idx)) = (stop_map.get(fs), stop_map.get(ts)) else {
                        continue;
                    };
                    let ttype: u8 = get_col(&row, c_type).parse().unwrap_or(0);
                    let min_t: Option<u16> = get_col(&row, c_min)
                        .parse::<u32>()
                        .ok()
                        .map(|v| v.min(u16::MAX as u32) as u16);
                    raw_transfers.push(RawExplicitTransfer {
                        from_stop: f_idx,
                        to_stop: t_idx,
                        transfer_type: ttype,
                        min_time: min_t,
                    });
                }
            }
        }

        eprintln!(
            "  parsed feed #{}: {} ({:.2}s)",
            feed_idx,
            input_path.as_ref().display(),
            tf.elapsed().as_secs_f64()
        );
    }

    // --- Calendar bitset compilation ---
    let mut min_date = i32::MAX;
    let mut max_date = i32::MIN;
    for rule in &services {
        if let Some(s) = rule.start_date {
            min_date = min_date.min(s);
        }
        if let Some(e) = rule.end_date {
            max_date = max_date.max(e);
        }
        for &d in &rule.added {
            min_date = min_date.min(d);
            max_date = max_date.max(d);
        }
        for &d in &rule.removed {
            min_date = min_date.min(d);
            max_date = max_date.max(d);
        }
    }
    if min_date > max_date {
        min_date = 0;
        max_date = 365;
    }
    // If a feed uses sentinel dates (e.g. 20200101..20991231 like Hong Kong),
    // anchor the 3-year bitset window around current date (now - 180d .. now + 915d)
    // instead of anchoring at 2020 and truncating today!
    if max_date - min_date > 1095 {
        let now_days = (std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0)
            / 86400) as i32;
        if min_date < now_days - 180 && max_date >= now_days {
            min_date = now_days - 180;
        }
        if max_date > min_date + 1095 {
            max_date = min_date + 1095;
        }
    }
    let span_days = ((max_date - min_date + 1).clamp(1, 1096)) as u32;
    let words_per_service = ((span_days + 63) / 64).max(1);
    let mut service_bits = vec![0u64; services.len() * words_per_service as usize];

    for (si, rule) in services.iter().enumerate() {
        let base = si * words_per_service as usize;
        if let (Some(sd), Some(ed)) = (rule.start_date, rule.end_date) {
            let lo = sd.max(min_date);
            let hi = ed.min(min_date + span_days as i32 - 1);
            for d in lo..=hi {
                let wd = weekday_mon0(d);
                if (rule.weekdays & (1 << wd)) != 0 {
                    let rel = (d - min_date) as usize;
                    service_bits[base + (rel >> 6)] |= 1u64 << (rel & 63);
                }
            }
        }
        for &d in &rule.added {
            let rel = d - min_date;
            if rel >= 0 && (rel as u32) < span_days {
                let rel = rel as usize;
                service_bits[base + (rel >> 6)] |= 1u64 << (rel & 63);
            }
        }
        for &d in &rule.removed {
            let rel = d - min_date;
            if rel >= 0 && (rel as u32) < span_days {
                let rel = rel as usize;
                service_bits[base + (rel >> 6)] &= !(1u64 << (rel & 63));
            }
        }
    }

    // --- Group stop_times by trip, sort, interpolate, expand frequencies.txt, build FIFO patterns ---
    let t_group = Instant::now();
    raw_stop_times.sort_unstable_by_key(|st| (st.trip_idx, st.seq));

    let mut freq_by_trip: HashMap<u32, Vec<(u32, u32, u32)>> = HashMap::new();
    let mut est_freq_trips: u64 = 0;
    for rf in &raw_frequencies {
        let cnt = ((rf.end_sec.saturating_sub(rf.start_sec)) / rf.headway_sec.max(1)) as u64 + 1;
        est_freq_trips = est_freq_trips.saturating_add(cnt);
        freq_by_trip
            .entry(rf.trip_idx)
            .or_default()
            .push((rf.start_sec, rf.end_sec, rf.headway_sec));
    }
    let avg_stops_per_trip = (raw_stop_times.len() as u64)
        .checked_div(raw_trips.len().max(1) as u64)
        .unwrap_or(10)
        .max(1);
    let est_freq_stop_times = est_freq_trips.saturating_mul(avg_stops_per_trip);
    const MAX_FREQ_EXPANDED_STOP_TIMES: u64 = 12_000_000;
    if est_freq_stop_times > MAX_FREQ_EXPANDED_STOP_TIMES {
        eprintln!(
            "  [warn] frequencies.txt would expand to ~{} trips / ~{} stop_times (> {} cap); keeping base stop_times.txt schedule ({} trips)",
            est_freq_trips,
            est_freq_stop_times,
            MAX_FREQ_EXPANDED_STOP_TIMES,
            raw_trips.len()
        );
        freq_by_trip.clear();
    }

    struct TripTimes {
        raw_trip_idx: u32,
        arr: Vec<u32>,
        dep: Vec<u32>,
        flags: Vec<u8>,
    }

    let mut pattern_groups: HashMap<(u32, Vec<u32>), Vec<TripTimes>> = HashMap::new();
    let mut freq_expanded_count = 0usize;
    let mut freq_expanded_st = 0u64;
    let mut i = 0usize;
    while i < raw_stop_times.len() {
        let tidx = raw_stop_times[i].trip_idx;
        let start = i;
        while i < raw_stop_times.len() && raw_stop_times[i].trip_idx == tidx {
            i += 1;
        }
        let slice = &raw_stop_times[start..i];
        if slice.len() < 2 {
            continue;
        }
        let mut stop_seq = Vec::with_capacity(slice.len());
        let mut arr = Vec::with_capacity(slice.len());
        let mut dep = Vec::with_capacity(slice.len());
        let mut flags = Vec::with_capacity(slice.len());
        for st in slice {
            stop_seq.push(st.stop_idx);
            arr.push(st.arr_sec);
            dep.push(st.dep_sec);
            flags.push(st.flags);
        }
        interpolate_times(&mut arr, &mut dep);
        if arr[0] == u32::MAX || dep[0] == u32::MAX {
            continue;
        }
        for k in 0..arr.len() {
            if dep[k] < arr[k] {
                dep[k] = arr[k];
            }
            if k > 0 && arr[k] < dep[k - 1] {
                arr[k] = dep[k - 1];
                if dep[k] < arr[k] {
                    dep[k] = arr[k];
                }
            }
        }

        let route_idx = raw_trips[tidx as usize].route_idx;
        if let Some(windows) = freq_by_trip.get(&tidx) {
            // Expand headway-based template trip into real concrete departures
            let base_dep = dep[0];
            let rel_arr: Vec<u32> = arr.iter().map(|&t| t.saturating_sub(base_dep)).collect();
            let rel_dep: Vec<u32> = dep.iter().map(|&t| t.saturating_sub(base_dep)).collect();
            let template_rt = &raw_trips[tidx as usize];
            let orig_id = String::from_utf8_lossy(
                &pool.buf[template_rt.id.0 as usize..(template_rt.id.0 + template_rt.id.1) as usize],
            )
            .to_string();
            let headsign = template_rt.headsign;
            let service_idx = template_rt.service_idx;

            let entry = pattern_groups.entry((route_idx, stop_seq)).or_default();
            for &(w_start, w_end, hw) in windows {
                let mut cur = w_start;
                while cur < w_end && cur < 250_000 && freq_expanded_st < MAX_FREQ_EXPANDED_STOP_TIMES {
                    let new_tid = pool.intern(&format!("{}@{:02}{:02}{:02}", orig_id, cur / 3600, (cur % 3600) / 60, cur % 60));
                    let new_raw_idx = raw_trips.len() as u32;
                    raw_trips.push(RawTrip {
                        id: new_tid,
                        headsign,
                        route_idx,
                        service_idx,
                    });
                    let exp_arr: Vec<u32> = rel_arr.iter().map(|&dt| cur + dt).collect();
                    let exp_dep: Vec<u32> = rel_dep.iter().map(|&dt| cur + dt).collect();
                    freq_expanded_st += exp_arr.len() as u64;
                    entry.push(TripTimes {
                        raw_trip_idx: new_raw_idx,
                        arr: exp_arr,
                        dep: exp_dep,
                        flags: flags.clone(),
                    });
                    freq_expanded_count += 1;
                    cur += hw;
                }
            }
        } else {
            pattern_groups
                .entry((route_idx, stop_seq))
                .or_default()
                .push(TripTimes {
                    raw_trip_idx: tidx,
                    arr,
                    dep,
                    flags,
                });
        }
    }
    if freq_expanded_count > 0 {
        eprintln!("  expanded {} trips from frequencies.txt", freq_expanded_count);
    }
    drop(raw_stop_times);

    let mut patterns: Vec<PatternRec> = Vec::new();
    let mut pattern_stops: Vec<u32> = Vec::new();
    let mut trips: Vec<TripRec> = Vec::new();
    let mut stop_times: Vec<u32> = Vec::new();
    let mut dwell_overflow: Vec<DwellOverflowRec> = Vec::new();

    let mut groups: Vec<((u32, Vec<u32>), Vec<TripTimes>)> = pattern_groups.into_iter().collect();
    groups.sort_by(|a, b| (a.0 .0, a.0 .1.len(), &a.0 .1).cmp(&(b.0 .0, b.0 .1.len(), &b.0 .1)));

    for ((route_idx, stop_seq), mut group_trips) in groups {
        group_trips.sort_unstable_by_key(|t| (t.dep[0], *t.arr.last().unwrap(), t.raw_trip_idx));

        let mut buckets: Vec<Vec<TripTimes>> = Vec::new();
        for tt in group_trips {
            let mut target_bucket: Option<usize> = None;
            for (bi, b) in buckets.iter().enumerate() {
                let last = b.last().unwrap();
                let mut ok = true;
                for s in 0..stop_seq.len() {
                    if tt.dep[s] < last.dep[s] || tt.arr[s] < last.arr[s] {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    target_bucket = Some(bi);
                    break;
                }
            }
            if let Some(bi) = target_bucket {
                buckets[bi].push(tt);
            } else {
                buckets.push(vec![tt]);
            }
        }

        for bucket in buckets {
            let stop_start = pattern_stops.len() as u32;
            let stop_count = stop_seq.len() as u32;
            pattern_stops.extend_from_slice(&stop_seq);

            let trip_start = trips.len() as u32;
            let trip_count = bucket.len() as u32;
            let stop_time_start = stop_times.len() as u32;

            for tt in &bucket {
                let rt = &raw_trips[tt.raw_trip_idx as usize];
                trips.push(TripRec {
                    id_off: rt.id.0,
                    id_len: rt.id.1,
                    headsign_off: rt.headsign.0,
                    headsign_len: rt.headsign.1,
                    service_idx: rt.service_idx,
                    first_dep_sec: tt.dep[0],
                });
                for s in 0..stop_seq.len() {
                    let no_pick = (tt.flags[s] & 1) != 0;
                    let no_drop = (tt.flags[s] & 2) != 0;
                    let (word, overflow) = pack_stop_time(tt.arr[s], tt.dep[s], no_pick, no_drop);
                    let idx = stop_times.len() as u32;
                    stop_times.push(word);
                    if overflow {
                        dwell_overflow.push(DwellOverflowRec {
                            stop_time_idx: idx,
                            dep_sec: tt.dep[s],
                        });
                    }
                }
            }

            patterns.push(PatternRec {
                route_idx,
                stop_start,
                stop_count,
                trip_start,
                trip_count,
                stop_time_start,
            });
        }
    }
    drop(raw_trips);
    eprintln!(
        "  compiled {} patterns, {} trips, {} stop_times ({:.2}s)",
        patterns.len(),
        trips.len(),
        stop_times.len(),
        t_group.elapsed().as_secs_f64()
    );

    // --- Stop -> patterns inverted index & geographic bounding box ---
    let mut stop_pat_lists: Vec<Vec<StopPatternRef>> = vec![Vec::new(); stops.len()];
    for (pidx, pat) in patterns.iter().enumerate() {
        let s0 = pat.stop_start as usize;
        let s1 = s0 + pat.stop_count as usize;
        for (pos, &stop_idx) in pattern_stops[s0..s1].iter().enumerate() {
            stop_pat_lists[stop_idx as usize].push(StopPatternRef {
                pattern_idx: pidx as u32,
                stop_pos: pos as u32,
            });
        }
    }
    let mut stop_patterns: Vec<StopPatternRef> = Vec::new();
    let (mut min_lat, mut max_lat, mut min_lon, mut max_lon) =
        (f64::INFINITY, f64::NEG_INFINITY, f64::INFINITY, f64::NEG_INFINITY);

    for (sidx, list) in stop_pat_lists.into_iter().enumerate() {
        stops[sidx].pattern_start = stop_patterns.len() as u32;
        stops[sidx].pattern_count = list.len() as u32;
        if !list.is_empty() {
            let lat = stops[sidx].lat as f64;
            let lon = stops[sidx].lon as f64;
            min_lat = min_lat.min(lat);
            max_lat = max_lat.max(lat);
            min_lon = min_lon.min(lon);
            max_lon = max_lon.max(lon);
        }
        stop_patterns.extend_from_slice(&list);
    }
    if !min_lat.is_finite() {
        min_lat = 0.0;
        max_lat = 0.0;
        min_lon = 0.0;
        max_lon = 0.0;
    }

    // --- Optional OpenStreetMap walkable street graph (pruned to ~2.2 km around transit stops!) ---
    let street_graph = if let Some(ref pbf_path) = cfg.osm_pbf {
        let mut corridor: HashSet<u64> = HashSet::with_capacity(stops.len() * 8);
        for st in &stops {
            if st.pattern_count == 0 {
                continue;
            }
            let lat = st.lat as f64;
            let lon = st.lon as f64;
            let clat = (lat / 0.01).floor() as i32;
            let clon = (lon / 0.01).floor() as i32;
            let cos_lat = lat.to_radians().cos().abs().max(0.2);
            let rx = (2.0 / cos_lat).ceil().min(5.0) as i32;
            for dy in -2..=2 {
                for dx in -rx..=rx {
                    corridor.insert(corridor_cell_key(
                        (clat + dy) as f64 * 0.01 + 0.005,
                        (clon + dx) as f64 * 0.01 + 0.005,
                    ));
                }
            }
        }
        build_osm_street_graph(pbf_path, min_lat, max_lat, min_lon, max_lon, Some(&corridor))?
    } else {
        BuiltStreetGraph::empty()
    };
    let has_osm = !street_graph.nodes.is_empty();

    // Snap active stops to nearest OSM walkable street node
    let mut stops_at_street_node: HashMap<u32, Vec<u32>> = HashMap::new();
    if has_osm {
        let mut snapped = 0usize;
        for (sidx, st) in stops.iter_mut().enumerate() {
            if st.pattern_count == 0 {
                continue;
            }
            if let Some((nidx, d)) = street_graph.nearest_node(st.lat as f64, st.lon as f64, 250.0) {
                st.street_node = nidx;
                st.street_snap_m = d.round().min(u16::MAX as f64) as u16;
                stops_at_street_node.entry(nidx).or_default().push(sidx as u32);
                snapped += 1;
            }
        }
        eprintln!("  snapped {} active stops to OSM street network", snapped);
    }

    // --- Build hashed spatial grid over active stops ---
    let mut cell_map: HashMap<u64, Vec<u32>> = HashMap::new();
    for (sidx, st) in stops.iter().enumerate() {
        if st.pattern_count == 0 {
            continue;
        }
        let (clat, clon) = cell_coords(st.lat as f64, st.lon as f64);
        cell_map
            .entry(pack_cell_key(clat, clon))
            .or_default()
            .push(sidx as u32);
    }
    let mut cell_entries: Vec<(u64, Vec<u32>)> = cell_map.into_iter().collect();
    cell_entries.sort_unstable_by_key(|&(k, _)| k);
    let mut grid_cells: Vec<GridCellRec> = Vec::with_capacity(cell_entries.len());
    let mut grid_stops: Vec<u32> = Vec::new();
    for (key, list) in cell_entries {
        let start = grid_stops.len() as u32;
        let count = list.len() as u32;
        grid_stops.extend_from_slice(&list);
        grid_cells.push(GridCellRec { key, start, count });
    }

    // --- Build footpaths & explicit transfers (using TRUE OSM street Dijkstra when available!) ---
    let t_tr = Instant::now();
    let mut explicit_override: HashMap<(u32, u32), Option<u16>> = HashMap::new();
    let mut forbidden: HashSet<(u32, u32)> = HashSet::new();

    for tr in &raw_transfers {
        let from_list: Vec<u32> = if let Some(ch) = children_of_parent.get(&tr.from_stop) {
            let mut v = ch.clone();
            v.push(tr.from_stop);
            v
        } else {
            vec![tr.from_stop]
        };
        let to_list: Vec<u32> = if let Some(ch) = children_of_parent.get(&tr.to_stop) {
            let mut v = ch.clone();
            v.push(tr.to_stop);
            v
        } else {
            vec![tr.to_stop]
        };

        for &u in &from_list {
            if stops[u as usize].pattern_count == 0 {
                continue;
            }
            for &v in &to_list {
                if stops[v as usize].pattern_count == 0 {
                    continue;
                }
                if u == v {
                    if tr.transfer_type != 3 {
                        if let Some(mt) = tr.min_time {
                            let cur = stops[u as usize].min_self_transfer_sec;
                            stops[u as usize].min_self_transfer_sec = cur.max(mt);
                        }
                    }
                    continue;
                }
                if tr.transfer_type == 3 {
                    forbidden.insert((u, v));
                } else {
                    let entry = explicit_override.entry((u, v)).or_insert(None);
                    if let Some(mt) = tr.min_time {
                        *entry = Some(entry.map_or(mt, |prev| prev.min(mt)));
                    }
                }
            }
        }
    }

    for ch in children_of_parent.values() {
        for &u in ch {
            if stops[u as usize].pattern_count == 0 {
                continue;
            }
            for &v in ch {
                if u != v && stops[v as usize].pattern_count > 0 {
                    explicit_override
                        .entry((u, v))
                        .or_insert(Some(cfg.sibling_transfer_sec));
                }
            }
        }
    }

    let mut explicit_by_from: Vec<Vec<(u32, Option<u16>)>> = vec![Vec::new(); stops.len()];
    for ((u, v), mt) in explicit_override {
        if !forbidden.contains(&(u, v)) {
            explicit_by_from[u as usize].push((v, mt));
        }
    }

    let mut transfers: Vec<TransferRec> = Vec::new();
    let max_transfer_m = cfg.max_transfer_m;
    let lat_deg = max_transfer_m / 111_000.0;
    let d_clat = (lat_deg / GRID_CELL_DEG).ceil() as i32 + 1;

    let mut cand_map: HashMap<u32, TransferRec> = HashMap::new();
    for u in 0..stops.len() {
        if stops[u].pattern_count == 0 {
            continue;
        }
        cand_map.clear();
        let ulat = stops[u].lat as f64;
        let ulon = stops[u].lon as f64;

        if has_osm && stops[u].street_node != u32::MAX {
            // TRUE OSM street-network transfer routing! Bridges/rivers respected!
            let u_snap = stops[u].street_snap_m as u32;
            let budget = (max_transfer_m as u32).saturating_sub(u_snap);
            let reachable = street_graph.dijkstra_radius(stops[u].street_node, budget);
            for (node_id, sdist) in reachable {
                if let Some(vlist) = stops_at_street_node.get(&node_id) {
                    for &v in vlist {
                        if v == u as u32 || forbidden.contains(&(u as u32, v)) {
                            continue;
                        }
                        let total_m = u_snap + sdist + stops[v as usize].street_snap_m as u32;
                        if (total_m as f64) <= max_transfer_m {
                            let wsec = walk_time_sec(total_m as f64, cfg.walk_speed_mps)
                                .max(cfg.default_min_transfer_sec as u32)
                                .min(u16::MAX as u32) as u16;
                            cand_map.insert(
                                v,
                                TransferRec {
                                    to_stop: v,
                                    walk_sec: wsec,
                                    dist_m: total_m.min(u16::MAX as u32) as u16,
                                },
                            );
                        }
                    }
                }
            }
        } else {
            // Fallback when built without --osm
            let (clat, clon) = cell_coords(ulat, ulon);
            let cos_lat = ulat.to_radians().cos().abs().max(0.1);
            let d_clon = ((max_transfer_m / (111_000.0 * cos_lat)) / GRID_CELL_DEG).ceil() as i32 + 1;
            for dy in -d_clat..=d_clat {
                for dx in -d_clon..=d_clon {
                    let key = pack_cell_key(clat + dy, clon + dx);
                    if let Ok(ci) = grid_cells.binary_search_by_key(&key, |c| c.key) {
                        let cell = grid_cells[ci];
                        let s = cell.start as usize;
                        let e = s + cell.count as usize;
                        for &v in &grid_stops[s..e] {
                            if v == u as u32 || forbidden.contains(&(u as u32, v)) {
                                continue;
                            }
                            let straight = haversine_m(
                                ulat,
                                ulon,
                                stops[v as usize].lat as f64,
                                stops[v as usize].lon as f64,
                            );
                            if straight <= max_transfer_m {
                                let wdist = walk_distance_m(
                                    ulat,
                                    ulon,
                                    stops[v as usize].lat as f64,
                                    stops[v as usize].lon as f64,
                                );
                                let wsec = walk_time_sec(wdist, cfg.walk_speed_mps)
                                    .max(cfg.default_min_transfer_sec as u32)
                                    .min(u16::MAX as u32) as u16;
                                cand_map.insert(
                                    v,
                                    TransferRec {
                                        to_stop: v,
                                        walk_sec: wsec,
                                        dist_m: wdist.round().min(u16::MAX as f64) as u16,
                                    },
                                );
                            }
                        }
                    }
                }
            }
        }

        // Apply explicit GTFS transfers.txt & sibling parent-station overrides
        for &(v, mt) in &explicit_by_from[u] {
            let wdist = walk_distance_m(ulat, ulon, stops[v as usize].lat as f64, stops[v as usize].lon as f64);
            let fallback_sec = walk_time_sec(wdist, cfg.walk_speed_mps)
                .max(cfg.default_min_transfer_sec as u32)
                .min(u16::MAX as u32) as u16;
            let wsec = mt.unwrap_or(fallback_sec);
            let dist_m = cand_map
                .get(&v)
                .map(|prev| prev.dist_m)
                .unwrap_or_else(|| wdist.round().min(u16::MAX as f64) as u16);
            cand_map.insert(
                v,
                TransferRec {
                    to_stop: v,
                    walk_sec: wsec,
                    dist_m,
                },
            );
        }

        let mut list: Vec<TransferRec> = cand_map.values().copied().collect();
        list.sort_unstable_by_key(|t| (t.walk_sec, t.dist_m, t.to_stop));
        if list.len() > cfg.max_transfers_per_stop {
            list.truncate(cfg.max_transfers_per_stop);
        }
        stops[u].transfer_start = transfers.len() as u32;
        stops[u].transfer_count = list.len() as u32;
        transfers.extend_from_slice(&list);
    }
    eprintln!(
        "  built {} {} footpaths/transfers across {} stops ({:.2}s)",
        transfers.len(),
        if has_osm { "OSM-routed" } else { "heuristic" },
        stops.len(),
        t_tr.elapsed().as_secs_f64()
    );

    // --- Write `.takt` v2 binary file with 8-byte aligned sections ---
    let out_file = File::create(output.as_ref())?;
    let mut w = BufWriter::with_capacity(1 << 20, out_file);

    let mut cursor = align8(std::mem::size_of::<TaktHeader>() as u64);
    let mut sec_layout = |count: usize, elem_size: usize| -> Section {
        cursor = align8(cursor);
        let sec = Section {
            offset: cursor,
            count: count as u64,
        };
        cursor += (count * elem_size) as u64;
        sec
    };

    let s_strings = sec_layout(pool.buf.len(), 1);
    let s_agencies = sec_layout(agencies.len(), std::mem::size_of::<AgencyRec>());
    let s_stops = sec_layout(stops.len(), std::mem::size_of::<StopRec>());
    let s_routes = sec_layout(routes.len(), std::mem::size_of::<RouteRec>());
    let s_patterns = sec_layout(patterns.len(), std::mem::size_of::<PatternRec>());
    let s_pattern_stops = sec_layout(pattern_stops.len(), 4);
    let s_trips = sec_layout(trips.len(), std::mem::size_of::<TripRec>());
    let s_stop_times = sec_layout(stop_times.len(), 4);
    let s_dwell_overflow = sec_layout(dwell_overflow.len(), std::mem::size_of::<DwellOverflowRec>());
    let s_stop_patterns = sec_layout(stop_patterns.len(), std::mem::size_of::<StopPatternRef>());
    let s_transfers = sec_layout(transfers.len(), std::mem::size_of::<TransferRec>());
    let s_service_bits = sec_layout(service_bits.len(), 8);
    let s_grid_cells = sec_layout(grid_cells.len(), std::mem::size_of::<GridCellRec>());
    let s_grid_stops = sec_layout(grid_stops.len(), 4);
    let s_street_nodes = sec_layout(street_graph.nodes.len(), std::mem::size_of::<StreetNodeRec>());
    let s_street_edges = sec_layout(street_graph.edges.len(), std::mem::size_of::<StreetEdgeRec>());
    let s_street_grid_cells = sec_layout(street_graph.grid_cells.len(), std::mem::size_of::<GridCellRec>());
    let s_street_grid_nodes = sec_layout(street_graph.grid_nodes.len(), 4);
    let total_size = align8(cursor);

    let header = TaktHeader {
        magic: TAKT_MAGIC,
        version: TAKT_VERSION,
        base_date_days: min_date,
        num_days: span_days,
        words_per_service,
        num_services: services.len() as u32,
        num_feeds: inputs.len() as u32,
        flags: if has_osm { HEADER_FLAG_HAS_OSM } else { 0 },
        file_size: total_size,
        min_lat: min_lat as f32,
        max_lat: max_lat as f32,
        min_lon: min_lon as f32,
        max_lon: max_lon as f32,
        strings: s_strings,
        agencies: s_agencies,
        stops: s_stops,
        routes: s_routes,
        patterns: s_patterns,
        pattern_stops: s_pattern_stops,
        trips: s_trips,
        stop_times: s_stop_times,
        dwell_overflow: s_dwell_overflow,
        stop_patterns: s_stop_patterns,
        transfers: s_transfers,
        service_bits: s_service_bits,
        grid_cells: s_grid_cells,
        grid_stops: s_grid_stops,
        street_nodes: s_street_nodes,
        street_edges: s_street_edges,
        street_grid_cells: s_street_grid_cells,
        street_grid_nodes: s_street_grid_nodes,
    };

    let mut written: u64 = 0;
    write_typed(&mut w, &[header], &mut written)?;
    write_padded(&mut w, &pool.buf, s_strings.offset, &mut written)?;
    write_padded(&mut w, &agencies, s_agencies.offset, &mut written)?;
    write_padded(&mut w, &stops, s_stops.offset, &mut written)?;
    write_padded(&mut w, &routes, s_routes.offset, &mut written)?;
    write_padded(&mut w, &patterns, s_patterns.offset, &mut written)?;
    write_padded(&mut w, &pattern_stops, s_pattern_stops.offset, &mut written)?;
    write_padded(&mut w, &trips, s_trips.offset, &mut written)?;
    write_padded(&mut w, &stop_times, s_stop_times.offset, &mut written)?;
    write_padded(&mut w, &dwell_overflow, s_dwell_overflow.offset, &mut written)?;
    write_padded(&mut w, &stop_patterns, s_stop_patterns.offset, &mut written)?;
    write_padded(&mut w, &transfers, s_transfers.offset, &mut written)?;
    write_padded(&mut w, &service_bits, s_service_bits.offset, &mut written)?;
    write_padded(&mut w, &grid_cells, s_grid_cells.offset, &mut written)?;
    write_padded(&mut w, &grid_stops, s_grid_stops.offset, &mut written)?;
    write_padded(&mut w, &street_graph.nodes, s_street_nodes.offset, &mut written)?;
    write_padded(&mut w, &street_graph.edges, s_street_edges.offset, &mut written)?;
    write_padded(&mut w, &street_graph.grid_cells, s_street_grid_cells.offset, &mut written)?;
    write_padded(&mut w, &street_graph.grid_nodes, s_street_grid_nodes.offset, &mut written)?;
    pad_to(&mut w, total_size, &mut written)?;
    w.flush()?;

    eprintln!(
        "wrote {} ({:.2} MiB, osm={}) in {:.2}s",
        output.as_ref().display(),
        total_size as f64 / (1024.0 * 1024.0),
        has_osm,
        t0.elapsed().as_secs_f64()
    );
    Ok(())
}

fn align8(x: u64) -> u64 {
    (x + 7) & !7
}

fn pad_to<W: Write>(w: &mut W, target: u64, written: &mut u64) -> io::Result<()> {
    const ZEROS: [u8; 8] = [0u8; 8];
    while *written < target {
        let chunk = (target - *written).min(8) as usize;
        w.write_all(&ZEROS[..chunk])?;
        *written += chunk as u64;
    }
    Ok(())
}

fn write_typed<W: Write, T>(w: &mut W, slice: &[T], written: &mut u64) -> io::Result<()> {
    let byte_len = std::mem::size_of_val(slice);
    if byte_len == 0 {
        return Ok(());
    }
    let bytes = unsafe { std::slice::from_raw_parts(slice.as_ptr() as *const u8, byte_len) };
    w.write_all(bytes)?;
    *written += byte_len as u64;
    Ok(())
}

fn write_padded<W: Write, T>(
    w: &mut W,
    slice: &[T],
    offset: u64,
    written: &mut u64,
) -> io::Result<()> {
    pad_to(w, offset, written)?;
    write_typed(w, slice, written)
}

fn interpolate_times(arr: &mut [u32], dep: &mut [u32]) {
    let n = arr.len();
    let mut i = 0;
    while i < n {
        if arr[i] != u32::MAX {
            i += 1;
            continue;
        }
        let prev = if i > 0 && dep[i - 1] != u32::MAX {
            Some(i - 1)
        } else {
            None
        };
        let mut j = i + 1;
        while j < n && arr[j] == u32::MAX {
            j += 1;
        }
        if let (Some(p), true) = (prev, j < n) {
            let t0 = dep[p] as f64;
            let t1 = arr[j] as f64;
            let span = (j - p) as f64;
            for k in (p + 1)..j {
                let t = (t0 + (t1 - t0) * ((k - p) as f64 / span)).round() as u32;
                arr[k] = t;
                dep[k] = t;
            }
        }
        i = j;
    }
}
