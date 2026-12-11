//! OpenTripPlanner (OTP2) REST API parameter parsing and zero-dependency JSON serialization.

use std::fmt::Write;

use crate::format::{
    TaktIndex, MODE_ALL_TRANSIT, MODE_BUS, MODE_FERRY, MODE_FUNICULAR, MODE_GONDOLA, MODE_RAIL,
    MODE_SUBWAY, MODE_TRAM, MODE_WALK,
};
use crate::geo::{civil_from_days, days_from_civil, tz_offset_sec_for_date};
use crate::raptor::{Itinerary, LegKind, RouteRequest};

pub fn parse_otp_date(s: &str) -> Option<i32> {
    let s = s.trim();
    let parts: Vec<&str> = s.split(|c| c == '-' || c == '/').collect();
    if parts.len() != 3 {
        return None;
    }
    let a: i32 = parts[0].parse().ok()?;
    let b: u32 = parts[1].parse().ok()?;
    let c: i32 = parts[2].parse().ok()?;
    if parts[0].len() == 4 {
        Some(days_from_civil(a, b, c as u32))
    } else if parts[2].len() == 4 {
        Some(days_from_civil(c, a as u32, b))
    } else {
        None
    }
}

pub fn parse_otp_time(s: &str) -> Option<u32> {
    let mut s = s.trim().to_ascii_lowercase();
    let is_pm = s.ends_with("pm");
    let is_am = s.ends_with("am");
    if is_pm || is_am {
        s.truncate(s.len() - 2);
        s = s.trim().to_string();
    }
    let mut parts = s.split(':');
    let mut h: u32 = parts.next()?.parse().ok()?;
    let m: u32 = parts.next().unwrap_or("0").parse().ok()?;
    let sec: u32 = parts.next().unwrap_or("0").parse().ok()?;
    if m >= 60 || sec >= 60 {
        return None;
    }
    if is_pm && h < 12 {
        h += 12;
    } else if is_am && h == 12 {
        h = 0;
    }
    Some(h * 3600 + m * 60 + sec)
}

pub fn parse_otp_modes(s: &str) -> u16 {
    let mut mask = 0u16;
    for tok in s.split(',') {
        match tok.trim().to_ascii_uppercase().as_str() {
            "WALK" => mask |= MODE_WALK,
            "TRANSIT" => mask |= MODE_ALL_TRANSIT,
            "TRAM" | "STREETCAR" => mask |= MODE_TRAM,
            "SUBWAY" | "METRO" => mask |= MODE_SUBWAY,
            "RAIL" | "TRAIN" => mask |= MODE_RAIL,
            "BUS" => mask |= MODE_BUS,
            "FERRY" => mask |= MODE_FERRY,
            "GONDOLA" | "CABLE_CAR" => mask |= MODE_GONDOLA,
            "FUNICULAR" => mask |= MODE_FUNICULAR,
            _ => {}
        }
    }
    if mask == 0 {
        MODE_WALK | MODE_ALL_TRANSIT
    } else {
        mask
    }
}

pub fn format_date(days: i32) -> String {
    let (y, m, d) = civil_from_days(days);
    format!("{:04}-{:02}-{:02}", y, m, d)
}

pub fn format_hms(sec: u32) -> String {
    let h = sec / 3600;
    let m = (sec % 3600) / 60;
    let s = sec % 60;
    format!("{:02}:{:02}:{:02}", h, m, s)
}

pub fn write_json_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn to_epoch_ms(date_days: i32, sec: u32, tz_offset_sec: i32) -> i64 {
    let utc_sec = (date_days as i64) * 86400 + (sec as i64) - (tz_offset_sec as i64);
    utc_sec * 1000
}

pub fn render_otp_plan_json(
    idx: &TaktIndex,
    req: &RouteRequest,
    itineraries: &[Itinerary],
    elapsed_us: u64,
) -> String {
    let tz_name = itineraries
        .first()
        .and_then(|it| {
            it.legs.iter().find_map(|l| match l.kind {
                LegKind::Transit { route_idx, .. } => {
                    let aidx = idx.routes()[route_idx as usize].agency_idx;
                    Some(idx.agency_tz(aidx))
                }
                LegKind::Walk { .. } => None,
            })
        })
        .or_else(|| idx.agencies().first().map(|_| idx.agency_tz(0)))
        .unwrap_or("UTC");
    let tz_off = tz_offset_sec_for_date(tz_name, req.date_days);
    let plan_epoch_ms = to_epoch_ms(req.date_days, req.dep_sec, tz_off);

    let mut out = String::with_capacity(4096);
    out.push_str("{\"requestParameters\":{");
    let _ = write!(
        out,
        "\"fromPlace\":\"{:.6},{:.6}\",\"toPlace\":\"{:.6},{:.6}\",\"date\":\"{}\",\"time\":\"{}\",\"numItineraries\":\"{}\",\"maxWalkDistance\":\"{:.0}\"",
        req.from_lat,
        req.from_lon,
        req.to_lat,
        req.to_lon,
        format_date(req.date_days),
        format_hms(req.dep_sec),
        req.num_itineraries,
        req.max_walk_m
    );
    out.push_str("},\"plan\":{");
    let _ = write!(
        out,
        "\"date\":{},\"from\":{{\"name\":\"Origin\",\"lon\":{:.6},\"lat\":{:.6},\"vertexType\":\"NORMAL\"}},\"to\":{{\"name\":\"Destination\",\"lon\":{:.6},\"lat\":{:.6},\"vertexType\":\"NORMAL\"}},\"itineraries\":[",
        plan_epoch_ms, req.from_lon, req.from_lat, req.to_lon, req.to_lat
    );

    for (ii, it) in itineraries.iter().enumerate() {
        if ii > 0 {
            out.push(',');
        }
        let s_ms = to_epoch_ms(req.date_days, it.start_sec, tz_off);
        let e_ms = to_epoch_ms(req.date_days, it.end_sec, tz_off);
        let _ = write!(
            out,
            "{{\"duration\":{},\"startTime\":{},\"endTime\":{},\"walkTime\":{},\"transitTime\":{},\"waitingTime\":{},\"walkDistance\":{:.1},\"transfers\":{},\"legs\":[",
            it.duration_sec,
            s_ms,
            e_ms,
            it.walk_time_sec,
            it.transit_time_sec,
            it.waiting_time_sec,
            it.walk_distance_m,
            it.transfers
        );

        for (li, leg) in it.legs.iter().enumerate() {
            if li > 0 {
                out.push(',');
            }
            let ls_ms = to_epoch_ms(req.date_days, leg.start_sec, tz_off);
            let le_ms = to_epoch_ms(req.date_days, leg.end_sec, tz_off);
            let dur = leg.end_sec.saturating_sub(leg.start_sec);

            let _ = write!(
                out,
                "{{\"startTime\":{},\"endTime\":{},\"duration\":{},\"distance\":{:.1},\"mode\":\"{}\",",
                ls_ms, le_ms, dur, leg.distance_m, leg.mode
            );

            match &leg.kind {
                LegKind::Walk { street_routed } => {
                    let _ = write!(
                        out,
                        "\"transitLeg\":false,\"realTime\":false,\"departureDelay\":0,\"arrivalDelay\":0,\"streetRouted\":{},\"route\":\"\",\"routeShortName\":null,\"routeLongName\":null,\"routeColor\":null,\"agencyName\":null,\"agencyId\":null,\"tripId\":null,\"headsign\":null,",
                        street_routed
                    );
                }
                LegKind::Transit {
                    trip_idx,
                    route_idx,
                    real_time,
                    departure_delay_sec,
                    arrival_delay_sec,
                    ..
                } => {
                    let r = &idx.routes()[*route_idx as usize];
                    let rshort = idx.route_short_name(*route_idx);
                    let rlong = idx.route_long_name(*route_idx);
                    let rlabel = if !rshort.is_empty() { rshort } else { rlong };
                    let rcolor = idx.route_color(*route_idx);
                    let aname = idx.agency_name(r.agency_idx);
                    let aid = idx.agency_id(r.agency_idx);
                    let tid = idx.trip_id(*trip_idx);
                    let head = idx.trip_headsign(*trip_idx);

                    let _ = write!(
                        out,
                        "\"transitLeg\":true,\"realTime\":{},\"departureDelay\":{},\"arrivalDelay\":{},\"route\":",
                        real_time, departure_delay_sec, arrival_delay_sec
                    );
                    write_json_str(&mut out, rlabel);
                    out.push_str(",\"routeId\":");
                    write_json_str(&mut out, idx.route_id(*route_idx));
                    out.push_str(",\"routeShortName\":");
                    write_json_str(&mut out, rshort);
                    out.push_str(",\"routeLongName\":");
                    write_json_str(&mut out, rlong);
                    out.push_str(",\"routeColor\":");
                    if rcolor.is_empty() {
                        out.push_str("null");
                    } else {
                        write_json_str(&mut out, rcolor);
                    }
                    out.push_str(",\"agencyName\":");
                    write_json_str(&mut out, aname);
                    out.push_str(",\"agencyId\":");
                    write_json_str(&mut out, aid);
                    out.push_str(",\"tripId\":");
                    write_json_str(&mut out, tid);
                    out.push_str(",\"headsign\":");
                    write_json_str(&mut out, head);
                    out.push(',');
                }
            }

            out.push_str("\"from\":{");
            write_place(&mut out, idx, leg.from_stop, leg.from_lat, leg.from_lon, ls_ms, "Origin");
            out.push_str("},\"to\":{");
            write_place(&mut out, idx, leg.to_stop, leg.to_lat, leg.to_lon, le_ms, "Destination");
            out.push_str("},\"intermediateStops\":[");
            if let LegKind::Transit {
                intermediate_stops, ..
            } = &leg.kind
            {
                for (si, ist) in intermediate_stops.iter().enumerate() {
                    if si > 0 {
                        out.push(',');
                    }
                    let st = &idx.stops()[ist.stop_idx as usize];
                    let ams = to_epoch_ms(req.date_days, ist.arrival_sec, tz_off);
                    let dms = to_epoch_ms(req.date_days, ist.departure_sec, tz_off);
                    out.push_str("{\"name\":");
                    write_json_str(&mut out, idx.stop_name(ist.stop_idx));
                    out.push_str(",\"stopId\":");
                    write_json_str(&mut out, idx.stop_id(ist.stop_idx));
                    let _ = write!(
                        out,
                        ",\"lat\":{:.6},\"lon\":{:.6},\"arrival\":{},\"departure\":{},\"vertexType\":\"TRANSIT\"}}",
                        st.lat, st.lon, ams, dms
                    );
                }
            }
            out.push_str("],\"legGeometry\":{\"points\":");
            write_json_str(&mut out, &leg.polyline);
            let _ = write!(out, ",\"length\":{}}}}}", leg.polyline.len());
        }

        out.push_str("]}");
    }

    let _ = write!(
        out,
        "]}},\"debugOutput\":{{\"totalTime\":{:.3},\"totalTimeUs\":{},\"engine\":\"takt\",\"shard\":",
        elapsed_us as f64 / 1000.0,
        elapsed_us
    );
    write_json_str(&mut out, &idx.name);
    let _ = write!(out, ",\"osmStreets\":{}}}}}", idx.has_osm());
    out
}

fn write_place(
    out: &mut String,
    idx: &TaktIndex,
    stop: Option<u32>,
    lat: f64,
    lon: f64,
    ts_ms: i64,
    fallback_name: &str,
) {
    if let Some(sidx) = stop {
        out.push_str("\"name\":");
        write_json_str(out, idx.stop_name(sidx));
        out.push_str(",\"stopId\":");
        write_json_str(out, idx.stop_id(sidx));
        let _ = write!(
            out,
            ",\"lat\":{:.6},\"lon\":{:.6},\"departure\":{},\"arrival\":{},\"vertexType\":\"TRANSIT\"",
            lat, lon, ts_ms, ts_ms
        );
    } else {
        out.push_str("\"name\":");
        write_json_str(out, fallback_name);
        let _ = write!(
            out,
            ",\"lat\":{:.6},\"lon\":{:.6},\"departure\":{},\"arrival\":{},\"vertexType\":\"NORMAL\"",
            lat, lon, ts_ms, ts_ms
        );
    }
}
