//! Geospatial math, spatial grid keys, date utilities, and Google polyline encoding.

pub const EARTH_RADIUS_M: f64 = 6_371_000.0;
pub const DEFAULT_WALK_SPEED_MPS: f64 = 1.33; // Matches OpenTripPlanner default
pub const STREET_DETOUR_FACTOR: f64 = 1.25;   // Realistic walking detour over straight-line

/// Fast Haversine distance in meters.
#[inline]
pub fn haversine_m(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let dlat = (lat2 - lat1).to_radians();
    let dlon = (lon2 - lon1).to_radians();
    let rlat1 = lat1.to_radians();
    let rlat2 = lat2.to_radians();
    let sin_dlat = (dlat * 0.5).sin();
    let sin_dlon = (dlon * 0.5).sin();
    let a = sin_dlat * sin_dlat + rlat1.cos() * rlat2.cos() * sin_dlon * sin_dlon;
    let c = 2.0 * a.sqrt().min(1.0).asin();
    EARTH_RADIUS_M * c
}

/// Estimated walking distance in meters accounting for street network detour.
#[inline]
pub fn walk_distance_m(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    haversine_m(lat1, lon1, lat2, lon2) * STREET_DETOUR_FACTOR
}

/// Estimated walking time in seconds at the given speed (m/s).
#[inline]
pub fn walk_time_sec(dist_m: f64, speed_mps: f64) -> u32 {
    if dist_m <= 0.0 {
        return 0;
    }
    (dist_m / speed_mps.max(0.2)).ceil() as u32
}

/// Spatial grid cell size in degrees (~500 m in latitude).
pub const GRID_CELL_DEG: f64 = 0.0045;

#[inline]
pub fn cell_coords(lat: f64, lon: f64) -> (i32, i32) {
    (
        (lat / GRID_CELL_DEG).floor() as i32,
        (lon / GRID_CELL_DEG).floor() as i32,
    )
}

#[inline]
pub fn pack_cell_key(clat: i32, clon: i32) -> u64 {
    (((clat as u32) as u64) << 32) | ((clon as u32) as u64)
}

/// Convert Gregorian calendar date (year, month 1..=12, day 1..=31) to days since 1970-01-01.
/// Howard Hinnant's civil_from_days / days_from_civil algorithm.
pub fn days_from_civil(y: i32, m: u32, d: u32) -> i32 {
    let y = y - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u32;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe as i32 - 719468
}

/// Convert days since 1970-01-01 to (year, month, day).
pub fn civil_from_days(z: i32) -> (i32, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i32 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (y + if m <= 2 { 1 } else { 0 }, m, d)
}

/// Day of week for days since 1970-01-01: 0=Monday .. 6=Sunday.
/// 1970-01-01 was Thursday (3).
#[inline]
pub fn weekday_mon0(days: i32) -> u8 {
    ((days + 3).rem_euclid(7)) as u8
}

/// Parse GTFS date `YYYYMMDD` into days since 1970-01-01.
pub fn parse_gtfs_date(s: &str) -> Option<i32> {
    let s = s.trim();
    if s.len() != 8 {
        return None;
    }
    let y: i32 = s[0..4].parse().ok()?;
    let m: u32 = s[4..6].parse().ok()?;
    let d: u32 = s[6..8].parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    Some(days_from_civil(y, m, d))
}

/// Parse GTFS time `H:MM:SS` or `HH:MM:SS` (supports >= 24:00:00) into seconds since midnight.
pub fn parse_gtfs_time(s: &str) -> Option<u32> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let mut parts = s.split(':');
    let h: u32 = parts.next()?.parse().ok()?;
    let m: u32 = parts.next()?.parse().ok()?;
    let sec: u32 = parts.next().unwrap_or("0").parse().ok()?;
    if m >= 60 || sec >= 60 {
        return None;
    }
    Some(h * 3600 + m * 60 + sec)
}

/// Approximate standard UTC offset in seconds for common IANA transit timezones,
/// plus US/EU DST adjustment for a given civil date.
pub fn tz_offset_sec_for_date(tz_name: &str, days: i32) -> i32 {
    let (y, m, d) = civil_from_days(days);
    let is_us_dst = || -> bool {
        if m < 3 || m > 11 {
            return false;
        }
        if m > 3 && m < 11 {
            return true;
        }
        if m == 3 {
            // Second Sunday in March
            let mar1_wd = weekday_mon0(days_from_civil(y, 3, 1)); // 0=Mon..6=Sun
            let first_sun = 1 + (6 + 7 - mar1_wd) % 7;
            let second_sun = first_sun + 7;
            d >= second_sun as u32
        } else {
            // First Sunday in November
            let nov1_wd = weekday_mon0(days_from_civil(y, 11, 1));
            let first_sun = 1 + (6 + 7 - nov1_wd) % 7;
            d < first_sun as u32
        }
    };
    let is_eu_dst = || -> bool {
        if m < 3 || m > 10 {
            return false;
        }
        if m > 3 && m < 10 {
            return true;
        }
        if m == 3 {
            let mar31_wd = weekday_mon0(days_from_civil(y, 3, 31));
            let last_sun = 31 - ((mar31_wd + 1) % 7);
            d >= last_sun as u32
        } else {
            let oct31_wd = weekday_mon0(days_from_civil(y, 10, 31));
            let last_sun = 31 - ((oct31_wd + 1) % 7);
            d < last_sun as u32
        }
    };

    match tz_name.trim() {
        "America/New_York" | "America/Toronto" | "America/Montreal" | "America/Detroit" | "US/Eastern" => {
            if is_us_dst() { -4 * 3600 } else { -5 * 3600 }
        }
        "America/Chicago" | "US/Central" => {
            if is_us_dst() { -5 * 3600 } else { -6 * 3600 }
        }
        "America/Denver" | "US/Mountain" => {
            if is_us_dst() { -6 * 3600 } else { -7 * 3600 }
        }
        "America/Los_Angeles" | "America/Vancouver" | "US/Pacific" => {
            if is_us_dst() { -7 * 3600 } else { -8 * 3600 }
        }
        "Europe/London" => {
            if is_eu_dst() { 3600 } else { 0 }
        }
        "Europe/Berlin" | "Europe/Paris" | "Europe/Zurich" | "Europe/Amsterdam" | "Europe/Rome" | "Europe/Madrid" => {
            if is_eu_dst() { 2 * 3600 } else { 3600 }
        }
        "Asia/Tokyo" => 9 * 3600,
        "Asia/Shanghai" | "Asia/Singapore" | "Asia/Hong_Kong" => 8 * 3600,
        _ => 0,
    }
}

/// Encode a sequence of `(lat, lon)` points into a Google Encoded Polyline string (precision 1e5).
pub fn encode_polyline(points: &[(f64, f64)]) -> String {
    let mut out = String::with_capacity(points.len() * 6);
    let mut prev_lat: i64 = 0;
    let mut prev_lon: i64 = 0;
    for &(lat, lon) in points {
        let ilat = (lat * 1e5).round() as i64;
        let ilon = (lon * 1e5).round() as i64;
        encode_signed(ilat - prev_lat, &mut out);
        encode_signed(ilon - prev_lon, &mut out);
        prev_lat = ilat;
        prev_lon = ilon;
    }
    out
}

fn encode_signed(v: i64, out: &mut String) {
    let mut s = if v < 0 { !((v as u64) << 1) } else { (v as u64) << 1 };
    while s >= 0x20 {
        out.push((((0x20 | (s & 0x1f)) + 63) as u8) as char);
        s >>= 5;
    }
    out.push(((s + 63) as u8) as char);
}
