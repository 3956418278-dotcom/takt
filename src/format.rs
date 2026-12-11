//! Zero-copy memory-mapped `.takt` binary timetable + OSM street graph format (`TAKT` v2).

use std::fs::File;
use std::io;
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::ptr;
use std::slice;

use crate::geo::{cell_coords, haversine_m, pack_cell_key, GRID_CELL_DEG};

pub const TAKT_MAGIC: [u8; 4] = *b"TAKT";
pub const TAKT_VERSION: u32 = 2;

const PROT_READ: i32 = 1;
const MAP_PRIVATE: i32 = 2;
const MAP_FAILED: *mut u8 = usize::MAX as *mut u8;

extern "C" {
    fn mmap(addr: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, offset: i64) -> *mut u8;
    fn munmap(addr: *mut u8, len: usize) -> i32;
}

/// Packed 4-byte stop time:
/// - bits 0..18  (18 bits): arrival time in seconds (0..=262_143, i.e. 72.8 hours)
/// - bits 18..30 (12 bits): dwell = dep - arr (0..=4094; 4095 => lookup in dwell_overflow)
/// - bit 30: no_pickup (GTFS pickup_type == 1)
/// - bit 31: no_dropoff (GTFS drop_off_type == 1)
pub const DWELL_OVERFLOW_SENTINEL: u32 = 4095;
pub const MAX_PACKED_ARR: u32 = (1 << 18) - 1;

#[inline]
pub fn pack_stop_time(arr_sec: u32, dep_sec: u32, no_pickup: bool, no_dropoff: bool) -> (u32, bool) {
    let arr = arr_sec.min(MAX_PACKED_ARR);
    let dep = dep_sec.max(arr);
    let dwell = dep - arr;
    let (dwell_bits, overflow) = if dwell >= DWELL_OVERFLOW_SENTINEL {
        (DWELL_OVERFLOW_SENTINEL, true)
    } else {
        (dwell, false)
    };
    let word = arr
        | (dwell_bits << 18)
        | ((no_pickup as u32) << 30)
        | ((no_dropoff as u32) << 31);
    (word, overflow)
}

#[inline]
pub fn unpack_arr(word: u32) -> u32 {
    word & MAX_PACKED_ARR
}

#[inline]
pub fn unpack_dwell_raw(word: u32) -> u32 {
    (word >> 18) & DWELL_OVERFLOW_SENTINEL
}

#[inline]
pub fn unpack_no_pickup(word: u32) -> bool {
    (word & (1 << 30)) != 0
}

#[inline]
pub fn unpack_no_dropoff(word: u32) -> bool {
    (word & (1 << 31)) != 0
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Section {
    pub offset: u64,
    pub count: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct TaktHeader {
    pub magic: [u8; 4],
    pub version: u32,
    pub base_date_days: i32,
    pub num_days: u32,
    pub words_per_service: u32,
    pub num_services: u32,
    pub num_feeds: u32,
    pub flags: u32, // bit 0 = has OSM street graph
    pub file_size: u64,

    // Shard geographic bounding box (for fast global multi-shard routing)
    pub min_lat: f32,
    pub max_lat: f32,
    pub min_lon: f32,
    pub max_lon: f32,

    pub strings: Section,            // u8
    pub agencies: Section,           // AgencyRec
    pub stops: Section,              // StopRec
    pub routes: Section,             // RouteRec
    pub patterns: Section,           // PatternRec
    pub pattern_stops: Section,      // u32
    pub trips: Section,              // TripRec
    pub stop_times: Section,         // u32
    pub dwell_overflow: Section,     // DwellOverflowRec
    pub stop_patterns: Section,      // StopPatternRef
    pub transfers: Section,          // TransferRec
    pub service_bits: Section,       // u64
    pub grid_cells: Section,         // GridCellRec (transit stops spatial grid)
    pub grid_stops: Section,         // u32
    pub street_nodes: Section,       // StreetNodeRec (OSM walkable vertices)
    pub street_edges: Section,       // StreetEdgeRec (OSM walkable edges)
    pub street_grid_cells: Section,  // GridCellRec (OSM nodes spatial grid)
    pub street_grid_nodes: Section,  // u32
}

pub const HEADER_FLAG_HAS_OSM: u32 = 1 << 0;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AgencyRec {
    pub id_off: u32,
    pub id_len: u32,
    pub name_off: u32,
    pub name_len: u32,
    pub tz_off: u32,
    pub tz_len: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct StopRec {
    pub lat: f32,
    pub lon: f32,
    pub id_off: u32,
    pub id_len: u32,
    pub name_off: u32,
    pub name_len: u32,
    pub parent_stop: u32,
    pub pattern_start: u32,
    pub pattern_count: u32,
    pub transfer_start: u32,
    pub transfer_count: u32,
    pub street_node: u32,         // Nearest OSM walkable street node (u32::MAX if none)
    pub street_snap_m: u16,       // Distance from stop coordinate to snapped street node (m)
    pub min_self_transfer_sec: u16,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct RouteRec {
    pub id_off: u32,
    pub id_len: u32,
    pub short_name_off: u32,
    pub short_name_len: u32,
    pub long_name_off: u32,
    pub long_name_len: u32,
    pub color_off: u32,
    pub color_len: u32,
    pub agency_idx: u32,
    pub route_type: u16,
    pub _pad: u16,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct PatternRec {
    pub route_idx: u32,
    pub stop_start: u32,
    pub stop_count: u32,
    pub trip_start: u32,
    pub trip_count: u32,
    pub stop_time_start: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct TripRec {
    pub id_off: u32,
    pub id_len: u32,
    pub headsign_off: u32,
    pub headsign_len: u32,
    pub service_idx: u32,
    pub first_dep_sec: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DwellOverflowRec {
    pub stop_time_idx: u32,
    pub dep_sec: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct StopPatternRef {
    pub pattern_idx: u32,
    pub stop_pos: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct TransferRec {
    pub to_stop: u32,
    pub walk_sec: u16,
    pub dist_m: u16,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct GridCellRec {
    pub key: u64,
    pub start: u32,
    pub count: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct StreetNodeRec {
    pub lat: f32,
    pub lon: f32,
    pub edge_start: u32,
    pub edge_count: u16,
    pub _pad: u16,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct StreetEdgeRec {
    pub to_node: u32,
    pub dist_m: u16,
    pub flags: u16, // bit 0 = steps/stairs
}

/// Memory-mapped read-only view of a `.takt` v2 shard file.
pub struct TaktIndex {
    ptr: *mut u8,
    len: usize,
    header: TaktHeader,
    pub name: String,
}

unsafe impl Send for TaktIndex {}
unsafe impl Sync for TaktIndex {}

impl Drop for TaktIndex {
    fn drop(&mut self) {
        if !self.ptr.is_null() && self.len > 0 {
            unsafe {
                munmap(self.ptr, self.len);
            }
        }
    }
}

impl TaktIndex {
    pub fn open<P: AsRef<Path>>(path: P) -> io::Result<Self> {
        let p = path.as_ref();
        let file = File::open(p)?;
        let meta = file.metadata()?;
        let len = meta.len() as usize;
        if len < std::mem::size_of::<TaktHeader>() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "file too small for TaktHeader"));
        }
        let ptr = unsafe { mmap(ptr::null_mut(), len, PROT_READ, MAP_PRIVATE, file.as_raw_fd(), 0) };
        if ptr == MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let header = unsafe { ptr::read_unaligned(ptr as *const TaktHeader) };
        if header.magic != TAKT_MAGIC {
            unsafe { munmap(ptr, len) };
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid TAKT magic"));
        }
        if header.version != TAKT_VERSION {
            unsafe { munmap(ptr, len) };
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unsupported TAKT version {} (expected {})", header.version, TAKT_VERSION),
            ));
        }
        if header.file_size as usize != len {
            unsafe { munmap(ptr, len) };
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("file size mismatch: header={} actual={}", header.file_size, len),
            ));
        }
        let name = p
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("shard")
            .to_string();
        let idx = Self { ptr, len, header, name };
        idx.validate_sections()?;
        Ok(idx)
    }

    fn validate_section<T>(&self, sec: Section) -> io::Result<()> {
        let align = std::mem::align_of::<T>() as u64;
        if sec.offset % align != 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "unaligned section offset"));
        }
        let byte_len = sec
            .count
            .checked_mul(std::mem::size_of::<T>() as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "section size overflow"))?;
        let end = sec
            .offset
            .checked_add(byte_len)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "section end overflow"))?;
        if end as usize > self.len {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "section exceeds file bounds"));
        }
        Ok(())
    }

    fn validate_sections(&self) -> io::Result<()> {
        let h = &self.header;
        self.validate_section::<u8>(h.strings)?;
        self.validate_section::<AgencyRec>(h.agencies)?;
        self.validate_section::<StopRec>(h.stops)?;
        self.validate_section::<RouteRec>(h.routes)?;
        self.validate_section::<PatternRec>(h.patterns)?;
        self.validate_section::<u32>(h.pattern_stops)?;
        self.validate_section::<TripRec>(h.trips)?;
        self.validate_section::<u32>(h.stop_times)?;
        self.validate_section::<DwellOverflowRec>(h.dwell_overflow)?;
        self.validate_section::<StopPatternRef>(h.stop_patterns)?;
        self.validate_section::<TransferRec>(h.transfers)?;
        self.validate_section::<u64>(h.service_bits)?;
        self.validate_section::<GridCellRec>(h.grid_cells)?;
        self.validate_section::<u32>(h.grid_stops)?;
        self.validate_section::<StreetNodeRec>(h.street_nodes)?;
        self.validate_section::<StreetEdgeRec>(h.street_edges)?;
        self.validate_section::<GridCellRec>(h.street_grid_cells)?;
        self.validate_section::<u32>(h.street_grid_nodes)?;
        Ok(())
    }

    #[inline]
    fn slice<T>(&self, sec: Section) -> &[T] {
        if sec.count == 0 {
            return &[];
        }
        unsafe {
            let p = self.ptr.add(sec.offset as usize) as *const T;
            slice::from_raw_parts(p, sec.count as usize)
        }
    }

    #[inline]
    pub fn header(&self) -> &TaktHeader {
        &self.header
    }

    #[inline]
    pub fn has_osm(&self) -> bool {
        (self.header.flags & HEADER_FLAG_HAS_OSM) != 0 && !self.street_nodes().is_empty()
    }

    #[inline]
    pub fn file_size(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn contains_point(&self, lat: f64, lon: f64, pad_deg: f64) -> bool {
        lat >= self.header.min_lat as f64 - pad_deg
            && lat <= self.header.max_lat as f64 + pad_deg
            && lon >= self.header.min_lon as f64 - pad_deg
            && lon <= self.header.max_lon as f64 + pad_deg
    }

    #[inline]
    pub fn strings(&self) -> &[u8] {
        self.slice(self.header.strings)
    }

    #[inline]
    pub fn get_str(&self, off: u32, len: u32) -> &str {
        let bytes = self.strings();
        let s = off as usize;
        let e = s.saturating_add(len as usize).min(bytes.len());
        std::str::from_utf8(&bytes[s..e]).unwrap_or("")
    }

    #[inline]
    pub fn agencies(&self) -> &[AgencyRec] {
        self.slice(self.header.agencies)
    }

    #[inline]
    pub fn stops(&self) -> &[StopRec] {
        self.slice(self.header.stops)
    }

    #[inline]
    pub fn routes(&self) -> &[RouteRec] {
        self.slice(self.header.routes)
    }

    #[inline]
    pub fn patterns(&self) -> &[PatternRec] {
        self.slice(self.header.patterns)
    }

    #[inline]
    pub fn pattern_stops(&self) -> &[u32] {
        self.slice(self.header.pattern_stops)
    }

    #[inline]
    pub fn trips(&self) -> &[TripRec] {
        self.slice(self.header.trips)
    }

    #[inline]
    pub fn stop_times(&self) -> &[u32] {
        self.slice(self.header.stop_times)
    }

    #[inline]
    pub fn dwell_overflow(&self) -> &[DwellOverflowRec] {
        self.slice(self.header.dwell_overflow)
    }

    #[inline]
    pub fn stop_patterns(&self) -> &[StopPatternRef] {
        self.slice(self.header.stop_patterns)
    }

    #[inline]
    pub fn transfers(&self) -> &[TransferRec] {
        self.slice(self.header.transfers)
    }

    #[inline]
    pub fn service_bits(&self) -> &[u64] {
        self.slice(self.header.service_bits)
    }

    #[inline]
    pub fn grid_cells(&self) -> &[GridCellRec] {
        self.slice(self.header.grid_cells)
    }

    #[inline]
    pub fn grid_stops(&self) -> &[u32] {
        self.slice(self.header.grid_stops)
    }

    #[inline]
    pub fn street_nodes(&self) -> &[StreetNodeRec] {
        self.slice(self.header.street_nodes)
    }

    #[inline]
    pub fn street_edges(&self) -> &[StreetEdgeRec] {
        self.slice(self.header.street_edges)
    }

    #[inline]
    pub fn street_grid_cells(&self) -> &[GridCellRec] {
        self.slice(self.header.street_grid_cells)
    }

    #[inline]
    pub fn street_grid_nodes(&self) -> &[u32] {
        self.slice(self.header.street_grid_nodes)
    }

    #[inline]
    pub fn dep_sec_at(&self, st_idx: usize) -> u32 {
        let w = self.stop_times()[st_idx];
        let arr = unpack_arr(w);
        let dwell = unpack_dwell_raw(w);
        if dwell != DWELL_OVERFLOW_SENTINEL {
            arr + dwell
        } else {
            let ov = self.dwell_overflow();
            match ov.binary_search_by_key(&(st_idx as u32), |r| r.stop_time_idx) {
                Ok(i) => ov[i].dep_sec,
                Err(_) => arr + DWELL_OVERFLOW_SENTINEL,
            }
        }
    }

    #[inline]
    pub fn is_service_active(&self, service_idx: u32, date_days: i32) -> bool {
        let rel = date_days - self.header.base_date_days;
        if rel < 0 || rel as u32 >= self.header.num_days {
            return false;
        }
        let d = rel as usize;
        let wps = self.header.words_per_service as usize;
        let bits = self.service_bits();
        let word_idx = (service_idx as usize) * wps + (d >> 6);
        if word_idx >= bits.len() {
            return false;
        }
        ((bits[word_idx] >> (d & 63)) & 1) != 0
    }

    /// Find all transit stops within `max_straight_m` meters of `(lat, lon)`.
    pub fn stops_within(&self, lat: f64, lon: f64, max_straight_m: f64, out: &mut Vec<(u32, f64)>) {
        out.clear();
        let (clat, clon) = cell_coords(lat, lon);
        let lat_deg = max_straight_m / 111_000.0;
        let cos_lat = lat.to_radians().cos().abs().max(0.1);
        let lon_deg = max_straight_m / (111_000.0 * cos_lat);
        let d_clat = (lat_deg / GRID_CELL_DEG).ceil() as i32 + 1;
        let d_clon = (lon_deg / GRID_CELL_DEG).ceil() as i32 + 1;

        let cells = self.grid_cells();
        let gstops = self.grid_stops();
        let stops = self.stops();

        for dy in -d_clat..=d_clat {
            for dx in -d_clon..=d_clon {
                let key = pack_cell_key(clat + dy, clon + dx);
                if let Ok(ci) = cells.binary_search_by_key(&key, |c| c.key) {
                    let cell = cells[ci];
                    let s = cell.start as usize;
                    let e = s + cell.count as usize;
                    for &stop_idx in &gstops[s..e] {
                        let st = &stops[stop_idx as usize];
                        let d = haversine_m(lat, lon, st.lat as f64, st.lon as f64);
                        if d <= max_straight_m {
                            out.push((stop_idx, d));
                        }
                    }
                }
            }
        }
        out.sort_unstable_by(|a, b| a.1.total_cmp(&b.1));
    }

    /// Snap `(lat, lon)` to the nearest OSM walkable street node within `max_snap_m`.
    pub fn nearest_street_node(&self, lat: f64, lon: f64, max_snap_m: f64) -> Option<(u32, f64)> {
        if !self.has_osm() {
            return None;
        }
        let (clat, clon) = cell_coords(lat, lon);
        let lat_deg = max_snap_m / 111_000.0;
        let cos_lat = lat.to_radians().cos().abs().max(0.1);
        let lon_deg = max_snap_m / (111_000.0 * cos_lat);
        let d_clat = (lat_deg / GRID_CELL_DEG).ceil() as i32 + 1;
        let d_clon = (lon_deg / GRID_CELL_DEG).ceil() as i32 + 1;

        let cells = self.street_grid_cells();
        let gnodes = self.street_grid_nodes();
        let snodes = self.street_nodes();

        let mut best: Option<(u32, f64)> = None;
        for dy in -d_clat..=d_clat {
            for dx in -d_clon..=d_clon {
                let key = pack_cell_key(clat + dy, clon + dx);
                if let Ok(ci) = cells.binary_search_by_key(&key, |c| c.key) {
                    let cell = cells[ci];
                    let s = cell.start as usize;
                    let e = s + cell.count as usize;
                    for &nidx in &gnodes[s..e] {
                        let nd = &snodes[nidx as usize];
                        let d = haversine_m(lat, lon, nd.lat as f64, nd.lon as f64);
                        if d <= max_snap_m && best.map_or(true, |b| d < b.1) {
                            best = Some((nidx, d));
                        }
                    }
                }
            }
        }
        best
    }

    pub fn stop_id(&self, stop_idx: u32) -> &str {
        let s = &self.stops()[stop_idx as usize];
        self.get_str(s.id_off, s.id_len)
    }

    pub fn stop_name(&self, stop_idx: u32) -> &str {
        let s = &self.stops()[stop_idx as usize];
        self.get_str(s.name_off, s.name_len)
    }

    pub fn route_short_name(&self, route_idx: u32) -> &str {
        let r = &self.routes()[route_idx as usize];
        self.get_str(r.short_name_off, r.short_name_len)
    }

    pub fn route_long_name(&self, route_idx: u32) -> &str {
        let r = &self.routes()[route_idx as usize];
        self.get_str(r.long_name_off, r.long_name_len)
    }

    pub fn route_id(&self, route_idx: u32) -> &str {
        let r = &self.routes()[route_idx as usize];
        self.get_str(r.id_off, r.id_len)
    }

    pub fn route_color(&self, route_idx: u32) -> &str {
        let r = &self.routes()[route_idx as usize];
        self.get_str(r.color_off, r.color_len)
    }

    pub fn agency_name(&self, agency_idx: u32) -> &str {
        let a = &self.agencies()[agency_idx as usize];
        self.get_str(a.name_off, a.name_len)
    }

    pub fn agency_id(&self, agency_idx: u32) -> &str {
        let a = &self.agencies()[agency_idx as usize];
        self.get_str(a.id_off, a.id_len)
    }

    pub fn agency_tz(&self, agency_idx: u32) -> &str {
        let a = &self.agencies()[agency_idx as usize];
        self.get_str(a.tz_off, a.tz_len)
    }

    pub fn trip_id(&self, trip_idx: u32) -> &str {
        let t = &self.trips()[trip_idx as usize];
        self.get_str(t.id_off, t.id_len)
    }

    pub fn trip_headsign(&self, trip_idx: u32) -> &str {
        let t = &self.trips()[trip_idx as usize];
        self.get_str(t.headsign_off, t.headsign_len)
    }
}

pub fn gtfs_mode_name(route_type: u16) -> &'static str {
    match route_type {
        0 | 5 | 900..=999 => "TRAM",
        1 | 400..=499 => "SUBWAY",
        2 | 100..=199 => "RAIL",
        3 | 700..=799 => "BUS",
        4 | 1000..=1099 => "FERRY",
        6 | 1300..=1399 => "GONDOLA",
        7 | 1400..=1499 => "FUNICULAR",
        _ => "BUS",
    }
}

pub const MODE_WALK: u16 = 1 << 0;
pub const MODE_TRAM: u16 = 1 << 1;
pub const MODE_SUBWAY: u16 = 1 << 2;
pub const MODE_RAIL: u16 = 1 << 3;
pub const MODE_BUS: u16 = 1 << 4;
pub const MODE_FERRY: u16 = 1 << 5;
pub const MODE_GONDOLA: u16 = 1 << 6;
pub const MODE_FUNICULAR: u16 = 1 << 7;
pub const MODE_ALL_TRANSIT: u16 =
    MODE_TRAM | MODE_SUBWAY | MODE_RAIL | MODE_BUS | MODE_FERRY | MODE_GONDOLA | MODE_FUNICULAR;

#[inline]
pub fn route_type_bit(route_type: u16) -> u16 {
    match route_type {
        0 | 5 | 900..=999 => MODE_TRAM,
        1 | 400..=499 => MODE_SUBWAY,
        2 | 100..=199 => MODE_RAIL,
        3 | 700..=799 => MODE_BUS,
        4 | 1000..=1099 => MODE_FERRY,
        6 | 1300..=1399 => MODE_GONDOLA,
        7 | 1400..=1499 => MODE_FUNICULAR,
        _ => MODE_BUS,
    }
}
