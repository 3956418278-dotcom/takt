//! Pure-Rust GTFS-Realtime (`TripUpdates.pb`) Protobuf decoder and live overlay.
//!
//! Decodes standard `transit_realtime.FeedMessage` wire format with zero external crates,
//! supporting trip cancellations, skipped stops, absolute time overrides, and downstream
//! delay propagation per the GTFS-RT specification.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::format::TaktIndex;
use crate::geo::tz_offset_sec_for_date;
use crate::pb::PbReader;

#[derive(Clone, Copy, Debug, Default)]
pub struct StopRtUpdate {
    pub arr_delay_sec: Option<i32>,
    pub dep_delay_sec: Option<i32>,
    pub arr_abs_epoch: Option<i64>,
    pub dep_abs_epoch: Option<i64>,
    pub skipped: bool,
}

#[derive(Clone, Debug, Default)]
pub struct TripRtUpdate {
    pub canceled: bool,
    pub trip_delay_sec: Option<i32>,
    /// Keyed by global stop_idx inside this shard (most GTFS-RT feeds give stop_id).
    pub by_stop: HashMap<u32, StopRtUpdate>,
    /// Keyed by 0-based pattern stop_pos (fallback when stop_sequence is given).
    pub by_seq: Vec<(u32, StopRtUpdate)>,
}

/// Fast lookup map from GTFS `trip_id` (exact + NYC MTA `_` suffix) and `stop_id` to shard indices.
pub struct RtLookupTables {
    pub trip_by_id: HashMap<String, Vec<u32>>,
    pub trip_by_suffix: HashMap<String, Vec<u32>>,
    pub stop_by_id: HashMap<String, u32>,
}

impl RtLookupTables {
    pub fn build(idx: &TaktIndex) -> Self {
        let n_trips = idx.trips().len();
        let mut trip_by_id: HashMap<String, Vec<u32>> = HashMap::with_capacity(n_trips);
        let mut trip_by_suffix: HashMap<String, Vec<u32>> = HashMap::with_capacity(n_trips / 4);

        for i in 0..n_trips {
            let tid = idx.trip_id(i as u32);
            trip_by_id.entry(tid.to_string()).or_default().push(i as u32);
            let bare = tid.split_once(':').map(|(_, r)| r).unwrap_or(tid);
            if bare != tid {
                trip_by_id.entry(bare.to_string()).or_default().push(i as u32);
            }
            // NYC MTA style: static "AFA26GEN-1038-Weekday-00_081150_1..N15R" vs live "081150_1..N15R"
            if let Some((_, suffix)) = bare.split_once('_') {
                if !suffix.is_empty() {
                    trip_by_suffix.entry(suffix.to_string()).or_default().push(i as u32);
                }
            }
        }
        let mut stop_by_id = HashMap::with_capacity(idx.stops().len());
        for i in 0..idx.stops().len() {
            let sid = idx.stop_id(i as u32);
            stop_by_id.insert(sid.to_string(), i as u32);
            if let Some((_, bare)) = sid.split_once(':') {
                stop_by_id.entry(bare.to_string()).or_insert(i as u32);
            }
        }
        Self {
            trip_by_id,
            trip_by_suffix,
            stop_by_id,
        }
    }

    pub fn resolve_trips<'a>(&'a self, raw_tid: &str) -> Option<&'a [u32]> {
        if let Some(v) = self.trip_by_id.get(raw_tid) {
            return Some(v.as_slice());
        }
        if let Some(v) = self.trip_by_suffix.get(raw_tid) {
            return Some(v.as_slice());
        }
        if let Some((_, suffix)) = raw_tid.split_once('_') {
            if let Some(v) = self.trip_by_suffix.get(suffix) {
                return Some(v.as_slice());
            }
        }
        None
    }
}

/// Compact live overlay layered on top of a read-only `mmap` `TaktIndex`.
#[derive(Clone, Debug, Default)]
pub struct RtOverlay {
    pub feed_timestamp: u64,
    #[allow(dead_code)]
    pub synced_at_epoch: u64,
    pub matched_trips: usize,
    pub canceled_trips: HashSet<u32>,
    pub updates: HashMap<u32, TripRtUpdate>,
    pub raw_entities: usize,
}

impl RtOverlay {
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.updates.is_empty() && self.canceled_trips.is_empty()
    }

    #[inline]
    pub fn is_canceled(&self, trip_idx: u32) -> bool {
        self.canceled_trips.contains(&trip_idx)
    }

    /// Compute live adjusted `(arr_sec, dep_sec, arr_delay, dep_delay, skipped)` for a stop on `trip_idx`.
    #[inline]
    pub fn apply_stop(
        &self,
        trip_idx: u32,
        stop_idx: u32,
        static_arr: u32,
        static_dep: u32,
        date_days: i32,
        tz_name: &str,
    ) -> (u32, u32, i32, i32, bool) {
        let Some(tu) = self.updates.get(&trip_idx) else {
            return (static_arr, static_dep, 0, 0, false);
        };
        if tu.canceled {
            return (static_arr, static_dep, 0, 0, true);
        }

        let day_midnight_utc = || -> i64 {
            let tz_off = tz_offset_sec_for_date(tz_name, date_days) as i64;
            (date_days as i64) * 86400 - tz_off
        };

        if let Some(su) = tu.by_stop.get(&stop_idx) {
            if su.skipped {
                return (static_arr, static_dep, 0, 0, true);
            }
            let (arr, arr_d) = if let Some(abs) = su.arr_abs_epoch {
                let sec = (abs - day_midnight_utc()).clamp(0, 260_000) as u32;
                (sec, sec as i32 - static_arr as i32)
            } else if let Some(d) = su.arr_delay_sec.or(su.dep_delay_sec).or(tu.trip_delay_sec) {
                let sec = (static_arr as i64 + d as i64).clamp(0, 260_000) as u32;
                (sec, d)
            } else {
                (static_arr, 0)
            };

            let (dep, dep_d) = if let Some(abs) = su.dep_abs_epoch {
                let sec = (abs - day_midnight_utc()).clamp(0, 260_000) as u32;
                (sec.max(arr), sec as i32 - static_dep as i32)
            } else if let Some(d) = su.dep_delay_sec.or(su.arr_delay_sec).or(tu.trip_delay_sec) {
                let sec = (static_dep as i64 + d as i64).clamp(0, 260_000) as u32;
                (sec.max(arr), d)
            } else {
                (static_dep.max(arr), arr_d)
            };
            return (arr, dep, arr_d, dep_d, false);
        }

        // Fallback to trip-level propagated delay
        if let Some(d) = tu.trip_delay_sec {
            let arr = (static_arr as i64 + d as i64).clamp(0, 260_000) as u32;
            let dep = (static_dep as i64 + d as i64).clamp(0, 260_000) as u32;
            return (arr, dep.max(arr), d, d, false);
        }

        (static_arr, static_dep, 0, 0, false)
    }
}

/// Fetch raw GTFS-RT bytes from either an `http(s)://` URL (via `curl`) or a local file path.
pub fn fetch_rt_bytes(source: &str) -> Result<Vec<u8>, String> {
    if source.starts_with("http://") || source.starts_with("https://") {
        let out = Command::new("curl")
            .args(["-sSfL", "--max-time", "15", source])
            .output()
            .map_err(|e| format!("failed to run curl: {}", e))?;
        if !out.status.success() {
            return Err(format!(
                "curl {} failed: {}",
                source,
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        Ok(out.stdout)
    } else {
        let path = source.strip_prefix("file://").unwrap_or(source);
        fs::read(path).map_err(|e| format!("read {}: {}", path, e))
    }
}

/// Parse one or more GTFS-RT `FeedMessage` protobuf payloads into a merged `RtOverlay`.
pub fn parse_gtfs_rt_feeds(payloads: &[Vec<u8>], lut: &RtLookupTables) -> RtOverlay {
    let mut overlay = RtOverlay {
        synced_at_epoch: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        ..RtOverlay::default()
    };

    for bytes in payloads {
        parse_single_feed(bytes, lut, &mut overlay);
    }
    overlay.matched_trips = overlay.updates.len();
    overlay
}

fn parse_single_feed(bytes: &[u8], lut: &RtLookupTables, out: &mut RtOverlay) {
    let mut r = PbReader::new(bytes);
    while let Some((fnum, wt)) = r.read_tag() {
        match (fnum, wt) {
            (1, 2) => {
                // FeedHeader: field 3 = timestamp
                if let Some(hb) = r.read_bytes() {
                    let mut hr = PbReader::new(hb);
                    while let Some((hf, hwt)) = hr.read_tag() {
                        if hf == 3 && hwt == 0 {
                            let ts = hr.read_varint().unwrap_or(0);
                            out.feed_timestamp = out.feed_timestamp.max(ts);
                        } else {
                            let _ = hr.skip(hwt);
                        }
                    }
                }
            }
            (2, 2) => {
                // FeedEntity: field 3 = trip_update
                if let Some(eb) = r.read_bytes() {
                    out.raw_entities += 1;
                    let mut er = PbReader::new(eb);
                    while let Some((ef, ewt)) = er.read_tag() {
                        if ef == 3 && ewt == 2 {
                            if let Some(tub) = er.read_bytes() {
                                parse_trip_update(tub, lut, out);
                            }
                        } else {
                            let _ = er.skip(ewt);
                        }
                    }
                }
            }
            _ => {
                let _ = r.skip(wt);
            }
        }
    }
}

fn parse_trip_update(buf: &[u8], lut: &RtLookupTables, out: &mut RtOverlay) {
    let mut trip_id: Option<&str> = None;
    let mut trip_canceled = false;
    let mut trip_delay: Option<i32> = None;
    let mut raw_stus: Vec<&[u8]> = Vec::new();

    let mut r = PbReader::new(buf);
    while let Some((fnum, wt)) = r.read_tag() {
        match (fnum, wt) {
            (1, 2) => {
                // TripDescriptor: field 1 = trip_id, field 4 = schedule_relationship
                if let Some(tb) = r.read_bytes() {
                    let mut tr = PbReader::new(tb);
                    while let Some((tf, twt)) = tr.read_tag() {
                        match (tf, twt) {
                            (1, 2) => trip_id = tr.read_str(),
                            (4, 0) => {
                                if tr.read_varint().unwrap_or(0) == 3 {
                                    trip_canceled = true;
                                }
                            }
                            _ => {
                                let _ = tr.skip(twt);
                            }
                        }
                    }
                }
            }
            (2, 2) => {
                if let Some(sb) = r.read_bytes() {
                    raw_stus.push(sb);
                }
            }
            (5, 0) => {
                // TripUpdate.delay (int32, two's complement varint)
                trip_delay = Some(r.read_varint().unwrap_or(0) as i32);
            }
            _ => {
                let _ = r.skip(wt);
            }
        }
    }

    let Some(tid) = trip_id else { return };
    let Some(trip_indices) = lut.resolve_trips(tid) else {
        return;
    };

    if trip_canceled {
        for &trip_idx in trip_indices {
            out.canceled_trips.insert(trip_idx);
            out.updates.insert(
                trip_idx,
                TripRtUpdate {
                    canceled: true,
                    ..TripRtUpdate::default()
                },
            );
        }
        return;
    }

    let mut tu = TripRtUpdate {
        canceled: false,
        trip_delay_sec: trip_delay,
        by_stop: HashMap::new(),
        by_seq: Vec::new(),
    };

    let mut last_propagated_delay = trip_delay;
    for sb in raw_stus {
        let mut sr = PbReader::new(sb);
        let mut stop_seq: Option<u32> = None;
        let mut stop_id: Option<&str> = None;
        let mut su = StopRtUpdate::default();

        while let Some((sf, swt)) = sr.read_tag() {
            match (sf, swt) {
                (1, 0) => stop_seq = Some(sr.read_varint().unwrap_or(0) as u32),
                (4, 2) => stop_id = sr.read_str(),
                (2, 2) => {
                    if let Some(ev) = sr.read_bytes() {
                        let (d, t) = parse_stop_time_event(ev);
                        su.arr_delay_sec = d;
                        su.arr_abs_epoch = t;
                    }
                }
                (3, 2) => {
                    if let Some(ev) = sr.read_bytes() {
                        let (d, t) = parse_stop_time_event(ev);
                        su.dep_delay_sec = d;
                        su.dep_abs_epoch = t;
                    }
                }
                (5, 0) => {
                    if sr.read_varint().unwrap_or(0) == 1 {
                        su.skipped = true;
                    }
                }
                _ => {
                    let _ = sr.skip(swt);
                }
            }
        }

        if let Some(d) = su.dep_delay_sec.or(su.arr_delay_sec) {
            last_propagated_delay = Some(d);
        }
        if let Some(sid) = stop_id {
            if let Some(&sidx) = lut.stop_by_id.get(sid) {
                tu.by_stop.insert(sidx, su);
            }
        }
        if let Some(sq) = stop_seq {
            tu.by_seq.push((sq, su));
        }
    }

    if tu.trip_delay_sec.is_none() {
        tu.trip_delay_sec = last_propagated_delay;
    }

    if tu.trip_delay_sec.is_some() || !tu.by_stop.is_empty() {
        for &trip_idx in trip_indices {
            out.updates.insert(trip_idx, tu.clone());
        }
    }
}

fn parse_stop_time_event(buf: &[u8]) -> (Option<i32>, Option<i64>) {
    let mut delay = None;
    let mut time = None;
    let mut r = PbReader::new(buf);
    while let Some((fnum, wt)) = r.read_tag() {
        match (fnum, wt) {
            (1, 0) => delay = Some(r.read_varint().unwrap_or(0) as i32),
            (2, 0) => time = Some(r.read_varint().unwrap_or(0) as i64),
            _ => {
                let _ = r.skip(wt);
            }
        }
    }
    (delay, time)
}
