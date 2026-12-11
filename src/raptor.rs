//! Zero-allocation-per-query RAPTOR + multi-departure Pareto public transit router
//! with real OpenStreetMap street-network walking and live GTFS-RT delay/cancellation overlay.

use crate::format::{
    gtfs_mode_name, route_type_bit, unpack_arr, unpack_no_dropoff, unpack_no_pickup, TaktIndex,
    MODE_ALL_TRANSIT, MODE_WALK,
};
use crate::geo::{
    encode_polyline, walk_distance_m, walk_time_sec, DEFAULT_WALK_SPEED_MPS, STREET_DETOUR_FACTOR,
};
use crate::gtfs_rt::RtOverlay;
use crate::osm::{street_dijkstra, street_path_between, StreetSearchResult};

pub const INF_TIME: u32 = u32::MAX / 2;

#[derive(Clone, Debug)]
pub struct RouteRequest {
    pub from_lat: f64,
    pub from_lon: f64,
    pub to_lat: f64,
    pub to_lon: f64,
    pub from_stop_idx: Option<u32>,
    pub to_stop_idx: Option<u32>,
    pub date_days: i32,
    pub dep_sec: u32,
    pub max_walk_m: f64,
    pub walk_speed_mps: f64,
    pub max_transfers: usize,
    pub num_itineraries: usize,
    pub mode_mask: u16,
    pub board_slack_sec: u32,
    pub search_window_sec: u32,
}

impl Default for RouteRequest {
    fn default() -> Self {
        Self {
            from_lat: 0.0,
            from_lon: 0.0,
            to_lat: 0.0,
            to_lon: 0.0,
            from_stop_idx: None,
            to_stop_idx: None,
            date_days: 0,
            dep_sec: 8 * 3600,
            max_walk_m: 1000.0,
            walk_speed_mps: DEFAULT_WALK_SPEED_MPS,
            max_transfers: 4,
            num_itineraries: 3,
            mode_mask: MODE_WALK | MODE_ALL_TRANSIT,
            board_slack_sec: 60,
            search_window_sec: 7200,
        }
    }
}

#[derive(Clone, Debug)]
pub struct LegStop {
    pub stop_idx: u32,
    pub arrival_sec: u32,
    pub departure_sec: u32,
}

#[derive(Clone, Debug)]
pub enum LegKind {
    Walk {
        street_routed: bool,
    },
    Transit {
        trip_idx: u32,
        route_idx: u32,
        real_time: bool,
        departure_delay_sec: i32,
        arrival_delay_sec: i32,
        intermediate_stops: Vec<LegStop>,
    },
}

#[derive(Clone, Debug)]
pub struct Leg {
    pub kind: LegKind,
    pub from_stop: Option<u32>,
    pub to_stop: Option<u32>,
    pub from_lat: f64,
    pub from_lon: f64,
    pub to_lat: f64,
    pub to_lon: f64,
    pub start_sec: u32,
    pub end_sec: u32,
    pub distance_m: f64,
    pub polyline: String,
    pub mode: &'static str,
}

#[derive(Clone, Debug)]
pub struct Itinerary {
    pub start_sec: u32,
    pub end_sec: u32,
    pub duration_sec: u32,
    pub walk_time_sec: u32,
    pub transit_time_sec: u32,
    pub waiting_time_sec: u32,
    pub walk_distance_m: f64,
    pub transfers: u32,
    pub legs: Vec<Leg>,
}

#[derive(Clone, Copy, Default)]
struct TransitParent {
    board_stop: u32,
    pattern_idx: u32,
    trip_idx: u32,
    board_pos: u32,
    alight_pos: u32,
    board_sec: u32,
    alight_sec: u32,
    board_delay: i32,
    alight_delay: i32,
    real_time: bool,
    prev_was_transfer: bool,
}

#[derive(Clone, Copy, Default)]
struct TransferParent {
    from_stop: u32,
    walk_sec: u16,
    dist_m: u16,
}

/// Reusable per-thread RAPTOR working buffers with O(visited) generation stamps.
pub struct RaptorScratch {
    num_stops: usize,
    max_rounds: usize,
    gen_id: u32,

    tau_transit: Vec<u32>,
    tau_transit_gen: Vec<u32>,
    tau_post: Vec<u32>,
    tau_post_gen: Vec<u32>,
    parent_transit: Vec<TransitParent>,
    parent_transfer: Vec<TransferParent>,
    reached_via_transfer: Vec<u8>,

    best_any: Vec<u32>,
    best_any_gen: Vec<u32>,

    egress_walk: Vec<u32>,
    egress_dist: Vec<f32>,
    access_walk: Vec<u32>,
    access_dist: Vec<f32>,

    marked_curr: Vec<u32>,
    marked_next: Vec<u32>,
    marked_bits: Vec<u64>,
    transfer_marked: Vec<u32>,
    transfer_bits: Vec<u64>,

    pat_earliest_pos: Vec<u32>,
    queued_patterns: Vec<u32>,

    cached_date_days: i32,
    active_svc_today: Vec<u64>,
    active_svc_prev: Vec<u64>,

    access_stops: Vec<(u32, f64)>,
    egress_stops: Vec<(u32, f64)>,
}

impl RaptorScratch {
    pub fn new(idx: &TaktIndex, max_rounds: usize) -> Self {
        let num_stops = idx.stops().len();
        let num_patterns = idx.patterns().len();
        let num_services = idx.header().num_services as usize;
        let cap_rounds = max_rounds.max(6);
        let total = (cap_rounds + 1) * num_stops;
        let bit_words = (num_stops + 63) / 64;
        let svc_words = (num_services + 63) / 64;

        Self {
            num_stops,
            max_rounds: cap_rounds,
            gen_id: 0,
            tau_transit: vec![INF_TIME; total],
            tau_transit_gen: vec![0; total],
            tau_post: vec![INF_TIME; total],
            tau_post_gen: vec![0; total],
            parent_transit: vec![TransitParent::default(); total],
            parent_transfer: vec![TransferParent::default(); total],
            reached_via_transfer: vec![0u8; total],
            best_any: vec![INF_TIME; num_stops],
            best_any_gen: vec![0; num_stops],
            egress_walk: vec![INF_TIME; num_stops],
            egress_dist: vec![0.0; num_stops],
            access_walk: vec![INF_TIME; num_stops],
            access_dist: vec![0.0; num_stops],
            marked_curr: Vec::with_capacity(1024),
            marked_next: Vec::with_capacity(1024),
            marked_bits: vec![0u64; bit_words],
            transfer_marked: Vec::with_capacity(1024),
            transfer_bits: vec![0u64; bit_words],
            pat_earliest_pos: vec![u32::MAX; num_patterns],
            queued_patterns: Vec::with_capacity(1024),
            cached_date_days: i32::MIN,
            active_svc_today: vec![0u64; svc_words],
            active_svc_prev: vec![0u64; svc_words],
            access_stops: Vec::with_capacity(128),
            egress_stops: Vec::with_capacity(128),
        }
    }

    #[inline]
    fn next_generation(&mut self) -> u32 {
        self.gen_id = self.gen_id.wrapping_add(1);
        if self.gen_id == 0 {
            self.tau_transit_gen.fill(0);
            self.tau_post_gen.fill(0);
            self.best_any_gen.fill(0);
            self.gen_id = 1;
        }
        self.gen_id
    }

    fn ensure_service_cache(&mut self, idx: &TaktIndex, date_days: i32) {
        if self.cached_date_days == date_days {
            return;
        }
        self.cached_date_days = date_days;
        self.active_svc_today.fill(0);
        self.active_svc_prev.fill(0);
        let n_svc = idx.header().num_services;
        for si in 0..n_svc {
            if idx.is_service_active(si, date_days) {
                self.active_svc_today[(si as usize) >> 6] |= 1u64 << ((si as usize) & 63);
            }
            if idx.is_service_active(si, date_days - 1) {
                self.active_svc_prev[(si as usize) >> 6] |= 1u64 << ((si as usize) & 63);
            }
        }
    }

    #[inline]
    fn get_best(&self, s: usize, g: u32) -> u32 {
        if self.best_any_gen[s] == g {
            self.best_any[s]
        } else {
            INF_TIME
        }
    }

    #[inline]
    fn set_best(&mut self, s: usize, g: u32, v: u32) {
        self.best_any_gen[s] = g;
        self.best_any[s] = v;
    }

    #[inline]
    fn get_transit(&self, idx: usize, g: u32) -> u32 {
        if self.tau_transit_gen[idx] == g {
            self.tau_transit[idx]
        } else {
            INF_TIME
        }
    }

    #[inline]
    fn set_transit(&mut self, idx: usize, g: u32, v: u32) {
        self.tau_transit_gen[idx] = g;
        self.tau_transit[idx] = v;
    }

    #[inline]
    fn get_post(&self, idx: usize, g: u32) -> u32 {
        if self.tau_post_gen[idx] == g {
            self.tau_post[idx]
        } else {
            INF_TIME
        }
    }

    #[inline]
    fn set_post(&mut self, idx: usize, g: u32, v: u32) {
        self.tau_post_gen[idx] = g;
        self.tau_post[idx] = v;
    }

    #[inline]
    fn mark_stop(bits: &mut [u64], list: &mut Vec<u32>, s: u32) {
        let w = (s as usize) >> 6;
        let m = 1u64 << ((s as usize) & 63);
        if (bits[w] & m) == 0 {
            bits[w] |= m;
            list.push(s);
        }
    }

    #[inline]
    fn clear_marks(bits: &mut [u64], list: &mut Vec<u32>) {
        for &s in list.iter() {
            bits[(s as usize) >> 6] = 0;
        }
        list.clear();
    }
}

#[inline]
fn svc_active(mask: &[u64], service_idx: u32) -> bool {
    let w = (service_idx as usize) >> 6;
    ((mask[w] >> ((service_idx as usize) & 63)) & 1) != 0
}

/// Plan multiple Pareto-optimal itineraries using RAPTOR + real OSM street walking + live GTFS-RT.
pub fn plan(
    idx: &TaktIndex,
    req: &RouteRequest,
    sc: &mut RaptorScratch,
    rt: Option<&RtOverlay>,
) -> Vec<Itinerary> {
    let mut results: Vec<Itinerary> = Vec::new();
    let max_rounds = (req.max_transfers + 1).min(sc.max_rounds);
    let allow_walk = (req.mode_mask & MODE_WALK) != 0;
    let allow_transit = (req.mode_mask & MODE_ALL_TRANSIT) != 0;
    let rt_active = rt.filter(|r| !r.is_empty());

    // 1. Optional OSM street-network Dijkstra from origin and destination
    let osm_origin = if idx.has_osm() && req.from_stop_idx.is_none() {
        street_dijkstra(idx, req.from_lat, req.from_lon, req.max_walk_m)
    } else {
        None
    };
    let osm_dest = if idx.has_osm() && req.to_stop_idx.is_none() {
        street_dijkstra(idx, req.to_lat, req.to_lon, req.max_walk_m)
    } else {
        None
    };

    // 2. Direct walk option (uses TRUE OSM street path when available!)
    if allow_walk {
        let mut direct_opt: Option<(f64, String, bool)> = None;
        if let (Some(ref orig), Some((dest_node, dest_snap))) = (
            &osm_origin,
            idx.nearest_street_node(req.to_lat, req.to_lon, 300.0),
        ) {
            if let Some(&sdist) = orig.dist_m.get(&dest_node) {
                let total_m = orig.snap_dist_m + sdist as f64 + dest_snap;
                if total_m <= req.max_walk_m {
                    let pts = orig.polyline_to(
                        idx,
                        req.from_lat,
                        req.from_lon,
                        dest_node,
                        req.to_lat,
                        req.to_lon,
                        false,
                    );
                    direct_opt = Some((total_m, encode_polyline(&pts), true));
                }
            }
        } else if !idx.has_osm() {
            let direct_wdist = walk_distance_m(req.from_lat, req.from_lon, req.to_lat, req.to_lon);
            if direct_wdist <= req.max_walk_m {
                let poly = encode_polyline(&[(req.from_lat, req.from_lon), (req.to_lat, req.to_lon)]);
                direct_opt = Some((direct_wdist, poly, false));
            }
        }

        if let Some((wdist, poly, street_routed)) = direct_opt {
            let wsec = walk_time_sec(wdist, req.walk_speed_mps);
            results.push(Itinerary {
                start_sec: req.dep_sec,
                end_sec: req.dep_sec + wsec,
                duration_sec: wsec,
                walk_time_sec: wsec,
                transit_time_sec: 0,
                waiting_time_sec: 0,
                walk_distance_m: wdist,
                transfers: 0,
                legs: vec![Leg {
                    kind: LegKind::Walk { street_routed },
                    from_stop: None,
                    to_stop: None,
                    from_lat: req.from_lat,
                    from_lon: req.from_lon,
                    to_lat: req.to_lat,
                    to_lon: req.to_lon,
                    start_sec: req.dep_sec,
                    end_sec: req.dep_sec + wsec,
                    distance_m: wdist,
                    polyline: poly,
                    mode: "WALK",
                }],
            });
        }
    }

    if !allow_transit {
        return results;
    }

    // 3. Locate access & egress stops (with TRUE OSM walking distances when OSM graph is embedded!)
    let stops = idx.stops();
    if let Some(fs) = req.from_stop_idx {
        let max_straight = req.max_walk_m.min(500.0) / STREET_DETOUR_FACTOR;
        idx.stops_within(req.from_lat, req.from_lon, max_straight, &mut sc.access_stops);
        for item in &mut sc.access_stops {
            item.1 = if item.0 == fs {
                0.0
            } else {
                item.1 * STREET_DETOUR_FACTOR
            };
        }
        if !sc.access_stops.iter().any(|&(s, _)| s == fs) {
            sc.access_stops.push((fs, 0.0));
        }
        let st = &stops[fs as usize];
        let t0 = st.transfer_start as usize;
        let t1 = t0 + st.transfer_count as usize;
        for tr in &idx.transfers()[t0..t1] {
            if !sc.access_stops.iter().any(|&(s, _)| s == tr.to_stop) {
                sc.access_stops.push((tr.to_stop, tr.dist_m as f64));
            }
        }
    } else if let Some(ref orig) = osm_origin {
        // Check all stops within straight-line max_walk_m and keep ONLY those reachable on real streets!
        let mut raw_cands = Vec::new();
        idx.stops_within(req.from_lat, req.from_lon, req.max_walk_m, &mut raw_cands);
        sc.access_stops.clear();
        for (s, straight_d) in raw_cands {
            let st = &stops[s as usize];
            if st.street_node != u32::MAX {
                if let Some(&sdist) = orig.dist_m.get(&st.street_node) {
                    let real_m = orig.snap_dist_m + sdist as f64 + st.street_snap_m as f64;
                    if real_m <= req.max_walk_m {
                        sc.access_stops.push((s, real_m));
                    }
                }
            } else if straight_d * STREET_DETOUR_FACTOR <= req.max_walk_m {
                sc.access_stops.push((s, straight_d * STREET_DETOUR_FACTOR));
            }
        }
    } else {
        let max_straight = req.max_walk_m / STREET_DETOUR_FACTOR;
        idx.stops_within(req.from_lat, req.from_lon, max_straight, &mut sc.access_stops);
        for item in &mut sc.access_stops {
            item.1 *= STREET_DETOUR_FACTOR;
        }
    }

    if let Some(ts) = req.to_stop_idx {
        let max_straight = req.max_walk_m.min(500.0) / STREET_DETOUR_FACTOR;
        idx.stops_within(req.to_lat, req.to_lon, max_straight, &mut sc.egress_stops);
        for item in &mut sc.egress_stops {
            item.1 = if item.0 == ts {
                0.0
            } else {
                item.1 * STREET_DETOUR_FACTOR
            };
        }
        if !sc.egress_stops.iter().any(|&(s, _)| s == ts) {
            sc.egress_stops.push((ts, 0.0));
        }
        let st = &stops[ts as usize];
        let t0 = st.transfer_start as usize;
        let t1 = t0 + st.transfer_count as usize;
        for tr in &idx.transfers()[t0..t1] {
            if !sc.egress_stops.iter().any(|&(s, _)| s == tr.to_stop) {
                sc.egress_stops.push((tr.to_stop, tr.dist_m as f64));
            }
        }
    } else if let Some(ref dest) = osm_dest {
        let mut raw_cands = Vec::new();
        idx.stops_within(req.to_lat, req.to_lon, req.max_walk_m, &mut raw_cands);
        sc.egress_stops.clear();
        for (s, straight_d) in raw_cands {
            let st = &stops[s as usize];
            if st.street_node != u32::MAX {
                if let Some(&sdist) = dest.dist_m.get(&st.street_node) {
                    let real_m = dest.snap_dist_m + sdist as f64 + st.street_snap_m as f64;
                    if real_m <= req.max_walk_m {
                        sc.egress_stops.push((s, real_m));
                    }
                }
            } else if straight_d * STREET_DETOUR_FACTOR <= req.max_walk_m {
                sc.egress_stops.push((s, straight_d * STREET_DETOUR_FACTOR));
            }
        }
    } else {
        let max_straight = req.max_walk_m / STREET_DETOUR_FACTOR;
        idx.stops_within(req.to_lat, req.to_lon, max_straight, &mut sc.egress_stops);
        for item in &mut sc.egress_stops {
            item.1 *= STREET_DETOUR_FACTOR;
        }
    }

    if sc.access_stops.is_empty() || sc.egress_stops.is_empty() {
        return results;
    }

    sc.ensure_service_cache(idx, req.date_days);

    for &(s, wdist) in &sc.egress_stops {
        let wsec = walk_time_sec(wdist, req.walk_speed_mps);
        sc.egress_walk[s as usize] = wsec;
        sc.egress_dist[s as usize] = wdist as f32;
    }
    for &(s, wdist) in &sc.access_stops {
        let wsec = walk_time_sec(wdist, req.walk_speed_mps);
        sc.access_walk[s as usize] = wsec;
        sc.access_dist[s as usize] = wdist as f32;
    }

    // 4. Multi-departure probing
    let max_probes = if req.num_itineraries <= 1 {
        1
    } else {
        req.num_itineraries.min(4)
    };
    let window_end = req.dep_sec.saturating_add(req.search_window_sec);
    let mut probe_dep = req.dep_sec;
    let mut best_seen_dur = INF_TIME;

    let mut seen_sigs: Vec<Vec<(u32, u32, u32)>> = Vec::new();
    for probe in 0..max_probes {
        if probe_dep > window_end {
            break;
        }
        let upper_bound = if probe == 0 || best_seen_dur == INF_TIME {
            probe_dep.saturating_add(8 * 3600)
        } else {
            probe_dep.saturating_add(best_seen_dur).saturating_add(2400)
        };

        let batch = run_raptor_once(
            idx,
            req,
            probe_dep,
            upper_bound,
            max_rounds,
            sc,
            rt_active,
            osm_origin.as_ref(),
            osm_dest.as_ref(),
        );
        if batch.is_empty() {
            break;
        }

        let mut earliest_next_probe = u32::MAX;
        for itin in batch {
            best_seen_dur = best_seen_dur.min(itin.duration_sec);
            let sig: Vec<(u32, u32, u32)> = itin
                .legs
                .iter()
                .filter_map(|l| match l.kind {
                    LegKind::Transit { trip_idx, .. } => {
                        Some((trip_idx, l.from_stop.unwrap_or(0), l.to_stop.unwrap_or(0)))
                    }
                    LegKind::Walk { .. } => None,
                })
                .collect();
            if let Some(first_transit) =
                itin.legs.iter().find(|l| matches!(l.kind, LegKind::Transit { .. }))
            {
                let ac = first_transit
                    .from_stop
                    .map(|s| sc.access_walk[s as usize])
                    .unwrap_or(0);
                let ideal_start = first_transit.start_sec.saturating_sub(ac);
                earliest_next_probe = earliest_next_probe.min(ideal_start.saturating_add(60));
            }
            if !sig.is_empty() && !seen_sigs.contains(&sig) {
                seen_sigs.push(sig);
                results.push(itin);
            }
        }

        if results.len() >= req.num_itineraries * 2 || earliest_next_probe == u32::MAX {
            break;
        }
        if earliest_next_probe <= probe_dep {
            probe_dep += 180;
        } else {
            probe_dep = earliest_next_probe;
        }
    }

    for &(s, _) in &sc.egress_stops {
        sc.egress_walk[s as usize] = INF_TIME;
    }
    for &(s, _) in &sc.access_stops {
        sc.access_walk[s as usize] = INF_TIME;
    }

    // 5. Pareto filter & rank itineraries
    let mut kept: Vec<Itinerary> = Vec::with_capacity(results.len());
    for (i, cand) in results.iter().enumerate() {
        let mut dominated = false;
        for (j, other) in results.iter().enumerate() {
            if i == j {
                continue;
            }
            let better_or_eq = other.start_sec >= cand.start_sec
                && other.end_sec <= cand.end_sec
                && other.transfers <= cand.transfers;
            let strictly_better = other.start_sec > cand.start_sec
                || other.end_sec < cand.end_sec
                || other.transfers < cand.transfers
                || (other.start_sec == cand.start_sec
                    && other.end_sec == cand.end_sec
                    && other.transfers == cand.transfers
                    && other.walk_distance_m + 20.0 < cand.walk_distance_m);
            if better_or_eq && strictly_better {
                dominated = true;
                break;
            }
        }
        if !dominated {
            kept.push(cand.clone());
        }
    }

    kept.sort_by_key(|it| {
        (
            it.end_sec,
            it.duration_sec,
            it.transfers,
            it.walk_distance_m.round() as u32,
        )
    });
    kept.truncate(req.num_itineraries.max(1));
    kept
}

#[allow(clippy::too_many_arguments)]
fn run_raptor_once(
    idx: &TaktIndex,
    req: &RouteRequest,
    dep_sec: u32,
    initial_upper_bound: u32,
    max_rounds: usize,
    sc: &mut RaptorScratch,
    rt: Option<&RtOverlay>,
    osm_origin: Option<&StreetSearchResult>,
    osm_dest: Option<&StreetSearchResult>,
) -> Vec<Itinerary> {
    let n = sc.num_stops;
    let g = sc.next_generation();
    RaptorScratch::clear_marks(&mut sc.marked_bits, &mut sc.marked_curr);
    RaptorScratch::clear_marks(&mut sc.transfer_bits, &mut sc.transfer_marked);
    sc.marked_next.clear();

    for i in 0..sc.access_stops.len() {
        let s = sc.access_stops[i].0;
        let arr = dep_sec + sc.access_walk[s as usize];
        if arr < sc.get_post(s as usize, g) {
            sc.set_post(s as usize, g, arr);
            sc.set_transit(s as usize, g, arr);
            sc.set_best(s as usize, g, arr);
            sc.reached_via_transfer[s as usize] = 0;
            RaptorScratch::mark_stop(&mut sc.marked_bits, &mut sc.marked_curr, s);
        }
    }

    let stops = idx.stops();
    let routes = idx.routes();
    let patterns = idx.patterns();
    let pattern_stops = idx.pattern_stops();
    let stop_patterns = idx.stop_patterns();
    let trips = idx.trips();
    let stop_times = idx.stop_times();
    let transfers = idx.transfers();

    let mut best_target_arr = initial_upper_bound;
    let check_prev_day = dep_sec < 4 * 3600;
    let mode_mask = req.mode_mask;
    let board_slack = req.board_slack_sec;

    let mut round_best_target: Vec<(usize, u32, u32)> = Vec::new();

    for k in 1..=max_rounds {
        if sc.marked_curr.is_empty() {
            break;
        }
        let prev_off = (k - 1) * n;
        let curr_off = k * n;

        sc.queued_patterns.clear();
        for i in 0..sc.marked_curr.len() {
            let s = sc.marked_curr[i];
            let st = &stops[s as usize];
            let p0 = st.pattern_start as usize;
            let p1 = p0 + st.pattern_count as usize;
            for sp in &stop_patterns[p0..p1] {
                let pidx = sp.pattern_idx as usize;
                let r = &routes[patterns[pidx].route_idx as usize];
                if (route_type_bit(r.route_type) & mode_mask) == 0 {
                    continue;
                }
                let prev_pos = sc.pat_earliest_pos[pidx];
                if prev_pos == u32::MAX {
                    sc.pat_earliest_pos[pidx] = sp.stop_pos;
                    sc.queued_patterns.push(sp.pattern_idx);
                } else if sp.stop_pos < prev_pos {
                    sc.pat_earliest_pos[pidx] = sp.stop_pos;
                }
            }
        }

        RaptorScratch::clear_marks(&mut sc.marked_bits, &mut sc.marked_curr);
        sc.marked_next.clear();

        for qi in 0..sc.queued_patterns.len() {
            let pidx_u32 = sc.queued_patterns[qi];
            let pidx = pidx_u32 as usize;
            let start_pos = sc.pat_earliest_pos[pidx] as usize;
            sc.pat_earliest_pos[pidx] = u32::MAX;

            let pat = &patterns[pidx];
            let scount = pat.stop_count as usize;
            let tstart = pat.trip_start as usize;
            let tcount = pat.trip_count as usize;
            if tcount == 0 {
                continue;
            }
            let st_base = pat.stop_time_start as usize;
            let pstops = &pattern_stops[pat.stop_start as usize..pat.stop_start as usize + scount];
            let tz_name = idx.agency_tz(routes[pat.route_idx as usize].agency_idx);

            let pass_count = if check_prev_day { 2 } else { 1 };
            for pass in 0..pass_count {
                let shift_sec: u32 = if pass == 0 { 0 } else { 86400 };
                let service_day = if pass == 0 { req.date_days } else { req.date_days - 1 };
                // (local_trip, board_pos, board_stop, board_sec_norm, board_delay, is_rt)
                let mut active_trip: Option<(usize, usize, u32, u32, i32, bool)> = None;

                for pos in start_pos..scount {
                    let stop_u32 = pstops[pos];
                    let stop = stop_u32 as usize;

                    // A. Try alighting from currently boarded trip
                    if let Some((lt, bpos, bstop, bsec, bdelay, is_rt)) = active_trip {
                        let st_idx = st_base + lt * scount + pos;
                        let word = stop_times[st_idx];
                        if !unpack_no_dropoff(word) {
                            let mut raw_arr = unpack_arr(word);
                            let mut arr_delay = 0i32;
                            let mut skipped = false;
                            let mut leg_rt = is_rt;
                            if let Some(rto) = rt {
                                let g_tid = (tstart + lt) as u32;
                                if rto.updates.contains_key(&g_tid) {
                                    let static_dep = idx.dep_sec_at(st_idx);
                                    let (la, _, ad, _, sk) = rto.apply_stop(
                                        g_tid,
                                        stop_u32,
                                        raw_arr,
                                        static_dep,
                                        service_day,
                                        tz_name,
                                    );
                                    raw_arr = la;
                                    arr_delay = ad;
                                    skipped = sk;
                                    leg_rt = true;
                                }
                            }
                            if !skipped && raw_arr >= shift_sec {
                                let arr = raw_arr - shift_sec;
                                if arr >= bsec && arr < sc.get_best(stop, g) && arr < best_target_arr
                                {
                                    sc.set_transit(curr_off + stop, g, arr);
                                    sc.set_post(curr_off + stop, g, arr);
                                    sc.set_best(stop, g, arr);
                                    sc.reached_via_transfer[curr_off + stop] = 0;
                                    sc.parent_transit[curr_off + stop] = TransitParent {
                                        board_stop: bstop,
                                        pattern_idx: pidx_u32,
                                        trip_idx: (tstart + lt) as u32,
                                        board_pos: bpos as u32,
                                        alight_pos: pos as u32,
                                        board_sec: bsec,
                                        alight_sec: arr,
                                        board_delay: bdelay,
                                        alight_delay: arr_delay,
                                        real_time: leg_rt,
                                        prev_was_transfer: sc.reached_via_transfer
                                            [prev_off + bstop as usize]
                                            != 0,
                                    };
                                    RaptorScratch::mark_stop(
                                        &mut sc.marked_bits,
                                        &mut sc.marked_next,
                                        stop_u32,
                                    );
                                    let eg = sc.egress_walk[stop];
                                    if eg != INF_TIME {
                                        let targ = arr + eg;
                                        if targ < best_target_arr {
                                            best_target_arr = targ;
                                        }
                                    }
                                }
                            }
                        }
                    }

                    // B. Try boarding an earlier trip at `stop` from previous round
                    let prev_arr = sc.get_post(prev_off + stop, g);
                    if prev_arr < best_target_arr && pos + 1 < scount {
                        let slack = if k > 1 && sc.reached_via_transfer[prev_off + stop] == 0 {
                            board_slack.max(stops[stop].min_self_transfer_sec as u32)
                        } else {
                            0
                        };
                        let need_dep_raw = prev_arr + slack + shift_sec;

                        let search_hi = if let Some((lt, _, _, _, _, _)) = active_trip {
                            if lt == 0 {
                                continue;
                            }
                            if rt.is_none() {
                                let cur_dep = idx.dep_sec_at(st_base + lt * scount + pos);
                                if need_dep_raw >= cur_dep {
                                    continue;
                                }
                            }
                            lt
                        } else {
                            if rt.is_none()
                                && idx.dep_sec_at(st_base + (tcount - 1) * scount + pos)
                                    < need_dep_raw
                            {
                                continue;
                            }
                            tcount
                        };

                        let mut lo = 0usize;
                        let mut hi = search_hi;
                        while lo < hi {
                            let mid = (lo + hi) >> 1;
                            let d = idx.dep_sec_at(st_base + mid * scount + pos);
                            if d < need_dep_raw {
                                lo = mid + 1;
                            } else {
                                hi = mid;
                            }
                        }
                        // When live RT delays are active, back up slightly in case a delayed earlier trip is now catchable!
                        let scan_lo = if rt.is_some() {
                            lo.saturating_sub(4)
                        } else {
                            lo
                        };

                        let svc_mask = if pass == 0 {
                            &sc.active_svc_today
                        } else {
                            &sc.active_svc_prev
                        };
                        let max_raw_dep = best_target_arr + shift_sec;
                        let mut best_cand: Option<(usize, u32, i32, bool)> = None;

                        for lt in scan_lo..search_hi {
                            let st_idx = st_base + lt * scount + pos;
                            let static_dep = idx.dep_sec_at(st_idx);
                            if rt.is_none() && static_dep >= max_raw_dep {
                                break;
                            }
                            let tr = &trips[tstart + lt];
                            if !svc_active(svc_mask, tr.service_idx) {
                                continue;
                            }
                            let word = stop_times[st_idx];
                            if unpack_no_pickup(word) {
                                continue;
                            }
                            let g_tid = (tstart + lt) as u32;
                            if let Some(rto) = rt {
                                if rto.is_canceled(g_tid) {
                                    continue;
                                }
                                let (raw_dep, dep_d, is_rt) = if rto.updates.contains_key(&g_tid) {
                                    let static_arr = unpack_arr(word);
                                    let (_, ld, _, dd, sk) = rto.apply_stop(
                                        g_tid,
                                        stop_u32,
                                        static_arr,
                                        static_dep,
                                        service_day,
                                        tz_name,
                                    );
                                    if sk {
                                        continue;
                                    }
                                    (ld, dd, true)
                                } else {
                                    (static_dep, 0, false)
                                };
                                if raw_dep >= need_dep_raw && raw_dep < max_raw_dep {
                                    if best_cand.map_or(true, |b| raw_dep < b.1) {
                                        best_cand = Some((lt, raw_dep, dep_d, is_rt));
                                    }
                                    // Stop scanning once static_dep is far beyond best candidate
                                    if static_dep > best_cand.unwrap().1 + 1800 {
                                        break;
                                    }
                                }
                            } else {
                                best_cand = Some((lt, static_dep, 0, false));
                                break;
                            }
                        }

                        if let Some((lt, raw_dep, dep_d, is_rt)) = best_cand {
                            let norm_dep = raw_dep - shift_sec;
                            // Only replace active_trip if strictly earlier departure at `pos`
                            let take = match active_trip {
                                None => true,
                                Some((cur_lt, _, _, _, _, _)) => lt < cur_lt,
                            };
                            if take {
                                active_trip = Some((lt, pos, stop_u32, norm_dep, dep_d, is_rt));
                            }
                        }
                    }
                }
            }
        }

        // 3. Relax footpaths / transfers
        RaptorScratch::clear_marks(&mut sc.transfer_bits, &mut sc.transfer_marked);
        for i in 0..sc.marked_next.len() {
            let u = sc.marked_next[i];
            let arr_u = sc.get_transit(curr_off + u as usize, g);
            if arr_u >= best_target_arr {
                continue;
            }
            let st = &stops[u as usize];
            let t0 = st.transfer_start as usize;
            let t1 = t0 + st.transfer_count as usize;
            for tr in &transfers[t0..t1] {
                let arr_v = arr_u + tr.walk_sec as u32;
                if arr_v >= best_target_arr {
                    break;
                }
                let v = tr.to_stop;
                if arr_v < sc.get_best(v as usize, g) && arr_v < sc.get_post(curr_off + v as usize, g)
                {
                    sc.set_post(curr_off + v as usize, g, arr_v);
                    sc.set_best(v as usize, g, arr_v);
                    sc.reached_via_transfer[curr_off + v as usize] = 1;
                    sc.parent_transfer[curr_off + v as usize] = TransferParent {
                        from_stop: u,
                        walk_sec: tr.walk_sec,
                        dist_m: tr.dist_m,
                    };
                    RaptorScratch::mark_stop(&mut sc.transfer_bits, &mut sc.transfer_marked, v);
                }
            }
        }

        let mut best_k_arr = INF_TIME;
        let mut best_k_walk = u32::MAX;
        let mut best_k_stop = u32::MAX;
        for &(es, _) in &sc.egress_stops {
            let a = sc.get_transit(curr_off + es as usize, g);
            if a < INF_TIME {
                let eg_w = sc.egress_walk[es as usize];
                let total = a + eg_w;
                if total < best_k_arr || (total == best_k_arr && eg_w < best_k_walk) {
                    best_k_arr = total;
                    best_k_walk = eg_w;
                    best_k_stop = es;
                }
            }
        }
        if best_k_stop != u32::MAX {
            round_best_target.push((k, best_k_stop, best_k_arr));
        }

        std::mem::swap(&mut sc.marked_curr, &mut sc.marked_next);
        for i in 0..sc.transfer_marked.len() {
            let s = sc.transfer_marked[i];
            RaptorScratch::mark_stop(&mut sc.marked_bits, &mut sc.marked_curr, s);
        }
        RaptorScratch::clear_marks(&mut sc.transfer_bits, &mut sc.transfer_marked);
    }

    let mut out = Vec::new();
    let mut prev_best = INF_TIME;
    for (k, egress_stop, total_arr) in round_best_target {
        if total_arr >= prev_best {
            continue;
        }
        prev_best = total_arr;
        if let Some(itin) = reconstruct_itinerary(
            idx,
            req,
            sc,
            g,
            k,
            egress_stop,
            total_arr,
            osm_origin,
            osm_dest,
        ) {
            out.push(itin);
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn reconstruct_itinerary(
    idx: &TaktIndex,
    req: &RouteRequest,
    sc: &RaptorScratch,
    g: u32,
    rounds: usize,
    egress_stop: u32,
    total_arr: u32,
    osm_origin: Option<&StreetSearchResult>,
    osm_dest: Option<&StreetSearchResult>,
) -> Option<Itinerary> {
    let n = sc.num_stops;
    let stops = idx.stops();
    let patterns = idx.patterns();
    let pattern_stops = idx.pattern_stops();
    let routes = idx.routes();
    let stop_times = idx.stop_times();

    let mut legs: Vec<Leg> = Vec::new();

    // Egress walk leg (egress_stop -> destination)
    let eg_walk_sec = sc.egress_walk[egress_stop as usize];
    let eg_dist = sc.egress_dist[egress_stop as usize] as f64;
    let es_rec = &stops[egress_stop as usize];
    let last_alight_sec = total_arr.saturating_sub(eg_walk_sec);
    if eg_dist > 1.0 {
        let (poly, street_routed) = if let (Some(dest), true) = (osm_dest, es_rec.street_node != u32::MAX) {
            let pts = dest.polyline_to(
                idx,
                req.to_lat,
                req.to_lon,
                es_rec.street_node,
                es_rec.lat as f64,
                es_rec.lon as f64,
                true,
            );
            (encode_polyline(&pts), true)
        } else {
            (
                encode_polyline(&[
                    (es_rec.lat as f64, es_rec.lon as f64),
                    (req.to_lat, req.to_lon),
                ]),
                false,
            )
        };
        legs.push(Leg {
            kind: LegKind::Walk { street_routed },
            from_stop: Some(egress_stop),
            to_stop: None,
            from_lat: es_rec.lat as f64,
            from_lon: es_rec.lon as f64,
            to_lat: req.to_lat,
            to_lon: req.to_lon,
            start_sec: last_alight_sec,
            end_sec: total_arr,
            distance_m: eg_dist,
            polyline: poly,
            mode: "WALK",
        });
    }

    let mut curr_stop = egress_stop;
    let mut curr_was_transfer = false;
    for k in (1..=rounds).rev() {
        let off = k * n;
        if curr_was_transfer {
            let tp = sc.parent_transfer[off + curr_stop as usize];
            let from_rec = &stops[tp.from_stop as usize];
            let to_rec = &stops[curr_stop as usize];
            let end_t = sc.get_post(off + curr_stop as usize, g);
            let start_t = end_t.saturating_sub(tp.walk_sec as u32);
            let (poly, street_routed) = if let Some(pts) = street_path_between(
                idx,
                from_rec.street_node,
                to_rec.street_node,
                (tp.dist_m as u32).saturating_add(120),
                from_rec.lat as f64,
                from_rec.lon as f64,
                to_rec.lat as f64,
                to_rec.lon as f64,
            ) {
                (encode_polyline(&pts), true)
            } else {
                (
                    encode_polyline(&[
                        (from_rec.lat as f64, from_rec.lon as f64),
                        (to_rec.lat as f64, to_rec.lon as f64),
                    ]),
                    false,
                )
            };
            legs.push(Leg {
                kind: LegKind::Walk { street_routed },
                from_stop: Some(tp.from_stop),
                to_stop: Some(curr_stop),
                from_lat: from_rec.lat as f64,
                from_lon: from_rec.lon as f64,
                to_lat: to_rec.lat as f64,
                to_lon: to_rec.lon as f64,
                start_sec: start_t,
                end_sec: end_t,
                distance_m: tp.dist_m as f64,
                polyline: poly,
                mode: "WALK",
            });
            curr_stop = tp.from_stop;
        }

        let p = sc.parent_transit[off + curr_stop as usize];
        let pat = &patterns[p.pattern_idx as usize];
        let route_idx = pat.route_idx;
        let scount = pat.stop_count as usize;
        let lt = (p.trip_idx - pat.trip_start) as usize;
        let st_base = pat.stop_time_start as usize + lt * scount;
        let pstops = &pattern_stops[pat.stop_start as usize..pat.stop_start as usize + scount];

        let mut pts: Vec<(f64, f64)> = Vec::with_capacity((p.alight_pos - p.board_pos + 1) as usize);
        let mut inter: Vec<LegStop> = Vec::new();
        let mut leg_dist = 0.0f64;

        let raw_bdep = idx.dep_sec_at(st_base + p.board_pos as usize);
        let shift = if raw_bdep > p.board_sec + 43200 { 86400 } else { 0 };

        for pos in p.board_pos..=p.alight_pos {
            let sid = pstops[pos as usize];
            let sr = &stops[sid as usize];
            let pt = (sr.lat as f64, sr.lon as f64);
            if let Some(&prev_pt) = pts.last() {
                leg_dist += crate::geo::haversine_m(prev_pt.0, prev_pt.1, pt.0, pt.1);
            }
            pts.push(pt);
            if pos > p.board_pos && pos < p.alight_pos {
                let st_i = st_base + pos as usize;
                let a = unpack_arr(stop_times[st_i]).saturating_sub(shift);
                let d = idx.dep_sec_at(st_i).saturating_sub(shift);
                inter.push(LegStop {
                    stop_idx: sid,
                    arrival_sec: a,
                    departure_sec: d,
                });
            }
        }

        let b_rec = &stops[p.board_stop as usize];
        let a_rec = &stops[curr_stop as usize];
        legs.push(Leg {
            kind: LegKind::Transit {
                trip_idx: p.trip_idx,
                route_idx,
                real_time: p.real_time,
                departure_delay_sec: p.board_delay,
                arrival_delay_sec: p.alight_delay,
                intermediate_stops: inter,
            },
            from_stop: Some(p.board_stop),
            to_stop: Some(curr_stop),
            from_lat: b_rec.lat as f64,
            from_lon: b_rec.lon as f64,
            to_lat: a_rec.lat as f64,
            to_lon: a_rec.lon as f64,
            start_sec: p.board_sec,
            end_sec: p.alight_sec,
            distance_m: leg_dist,
            polyline: encode_polyline(&pts),
            mode: gtfs_mode_name(routes[route_idx as usize].route_type),
        });

        curr_stop = p.board_stop;
        curr_was_transfer = p.prev_was_transfer;
    }

    let first_transit_start = legs.last()?.start_sec;
    let ac_walk_sec = sc.access_walk[curr_stop as usize];
    if ac_walk_sec == INF_TIME {
        return None;
    }
    let ac_dist = sc.access_dist[curr_stop as usize] as f64;
    let first_stop_rec = &stops[curr_stop as usize];
    let trip_start_sec = first_transit_start.saturating_sub(ac_walk_sec);

    if ac_dist > 1.0 {
        let (poly, street_routed) =
            if let (Some(orig), true) = (osm_origin, first_stop_rec.street_node != u32::MAX) {
                let pts = orig.polyline_to(
                    idx,
                    req.from_lat,
                    req.from_lon,
                    first_stop_rec.street_node,
                    first_stop_rec.lat as f64,
                    first_stop_rec.lon as f64,
                    false,
                );
                (encode_polyline(&pts), true)
            } else {
                (
                    encode_polyline(&[
                        (req.from_lat, req.from_lon),
                        (first_stop_rec.lat as f64, first_stop_rec.lon as f64),
                    ]),
                    false,
                )
            };
        legs.push(Leg {
            kind: LegKind::Walk { street_routed },
            from_stop: None,
            to_stop: Some(curr_stop),
            from_lat: req.from_lat,
            from_lon: req.from_lon,
            to_lat: first_stop_rec.lat as f64,
            to_lon: first_stop_rec.lon as f64,
            start_sec: trip_start_sec,
            end_sec: first_transit_start,
            distance_m: ac_dist,
            polyline: poly,
            mode: "WALK",
        });
    }

    legs.reverse();

    let mut walk_time = 0u32;
    let mut transit_time = 0u32;
    let mut walk_dist = 0.0f64;
    let mut transit_legs = 0u32;

    for l in &legs {
        let dur = l.end_sec.saturating_sub(l.start_sec);
        match l.kind {
            LegKind::Walk { .. } => {
                walk_time += dur;
                walk_dist += l.distance_m;
            }
            LegKind::Transit { .. } => {
                transit_time += dur;
                transit_legs += 1;
            }
        }
    }

    let start_sec = legs.first().map(|l| l.start_sec).unwrap_or(trip_start_sec);
    let end_sec = legs.last().map(|l| l.end_sec).unwrap_or(total_arr);
    let duration_sec = end_sec.saturating_sub(start_sec);
    let waiting_time_sec = duration_sec.saturating_sub(walk_time + transit_time);

    Some(Itinerary {
        start_sec,
        end_sec,
        duration_sec,
        walk_time_sec: walk_time,
        transit_time_sec: transit_time,
        waiting_time_sec,
        walk_distance_m: walk_dist,
        transfers: transit_legs.saturating_sub(1),
        legs,
    })
}

#[derive(Clone, Debug)]
pub struct ReachableStop {
    pub stop_idx: u32,
    pub lat: f32,
    pub lon: f32,
    pub travel_sec: u32,
}

/// Compute a city-wide transit + OSM walking isochrone in a single RAPTOR sweep!
/// Returns every transit stop reachable from `(from_lat, from_lon)` within `max_sec`.
pub fn compute_isochrone(
    idx: &TaktIndex,
    req: &RouteRequest,
    max_sec: u32,
    sc: &mut RaptorScratch,
    rt: Option<&RtOverlay>,
) -> Vec<ReachableStop> {
    let stops = idx.stops();
    let rt_active = rt.filter(|r| !r.is_empty());

    // 1. Access stops via real OSM street Dijkstra (or heuristic fallback)
    if idx.has_osm() {
        if let Some(orig) = street_dijkstra(idx, req.from_lat, req.from_lon, req.max_walk_m) {
            let mut raw_cands = Vec::new();
            idx.stops_within(req.from_lat, req.from_lon, req.max_walk_m, &mut raw_cands);
            sc.access_stops.clear();
            for (s, straight_d) in raw_cands {
                let st = &stops[s as usize];
                if st.street_node != u32::MAX {
                    if let Some(&sdist) = orig.dist_m.get(&st.street_node) {
                        let real_m = orig.snap_dist_m + sdist as f64 + st.street_snap_m as f64;
                        if real_m <= req.max_walk_m {
                            sc.access_stops.push((s, real_m));
                        }
                    }
                } else if straight_d * STREET_DETOUR_FACTOR <= req.max_walk_m {
                    sc.access_stops.push((s, straight_d * STREET_DETOUR_FACTOR));
                }
            }
        } else {
            return Vec::new();
        }
    } else {
        let max_straight = req.max_walk_m / STREET_DETOUR_FACTOR;
        idx.stops_within(req.from_lat, req.from_lon, max_straight, &mut sc.access_stops);
        for item in &mut sc.access_stops {
            item.1 *= STREET_DETOUR_FACTOR;
        }
    }

    if sc.access_stops.is_empty() {
        return Vec::new();
    }

    sc.ensure_service_cache(idx, req.date_days);
    for &(s, wdist) in &sc.access_stops {
        sc.access_walk[s as usize] = walk_time_sec(wdist, req.walk_speed_mps);
    }

    let max_rounds = (req.max_transfers + 1).min(sc.max_rounds);
    let cutoff_abs = req.dep_sec.saturating_add(max_sec);

    // Run a single full-city RAPTOR sweep bounded by `cutoff_abs`!
    let g = sc.next_generation();
    let n = sc.num_stops;
    RaptorScratch::clear_marks(&mut sc.marked_bits, &mut sc.marked_curr);
    RaptorScratch::clear_marks(&mut sc.transfer_bits, &mut sc.transfer_marked);
    sc.marked_next.clear();

    for i in 0..sc.access_stops.len() {
        let s = sc.access_stops[i].0;
        let arr = req.dep_sec + sc.access_walk[s as usize];
        if arr <= cutoff_abs && arr < sc.get_post(s as usize, g) {
            sc.set_post(s as usize, g, arr);
            sc.set_transit(s as usize, g, arr);
            sc.set_best(s as usize, g, arr);
            sc.reached_via_transfer[s as usize] = 0;
            RaptorScratch::mark_stop(&mut sc.marked_bits, &mut sc.marked_curr, s);
        }
    }

    let routes = idx.routes();
    let patterns = idx.patterns();
    let pattern_stops = idx.pattern_stops();
    let stop_patterns = idx.stop_patterns();
    let trips = idx.trips();
    let stop_times = idx.stop_times();
    let transfers = idx.transfers();
    let mode_mask = req.mode_mask;
    let board_slack = req.board_slack_sec;

    for k in 1..=max_rounds {
        if sc.marked_curr.is_empty() {
            break;
        }
        let prev_off = (k - 1) * n;
        let curr_off = k * n;

        sc.queued_patterns.clear();
        for i in 0..sc.marked_curr.len() {
            let s = sc.marked_curr[i];
            let st = &stops[s as usize];
            let p0 = st.pattern_start as usize;
            let p1 = p0 + st.pattern_count as usize;
            for sp in &stop_patterns[p0..p1] {
                let pidx = sp.pattern_idx as usize;
                let r = &routes[patterns[pidx].route_idx as usize];
                if (route_type_bit(r.route_type) & mode_mask) == 0 {
                    continue;
                }
                let prev_pos = sc.pat_earliest_pos[pidx];
                if prev_pos == u32::MAX {
                    sc.pat_earliest_pos[pidx] = sp.stop_pos;
                    sc.queued_patterns.push(sp.pattern_idx);
                } else if sp.stop_pos < prev_pos {
                    sc.pat_earliest_pos[pidx] = sp.stop_pos;
                }
            }
        }
        RaptorScratch::clear_marks(&mut sc.marked_bits, &mut sc.marked_curr);
        sc.marked_next.clear();

        for qi in 0..sc.queued_patterns.len() {
            let pidx = sc.queued_patterns[qi] as usize;
            let start_pos = sc.pat_earliest_pos[pidx] as usize;
            sc.pat_earliest_pos[pidx] = u32::MAX;

            let pat = &patterns[pidx];
            let scount = pat.stop_count as usize;
            let tstart = pat.trip_start as usize;
            let tcount = pat.trip_count as usize;
            if tcount == 0 {
                continue;
            }
            let st_base = pat.stop_time_start as usize;
            let pstops = &pattern_stops[pat.stop_start as usize..pat.stop_start as usize + scount];
            let tz_name = idx.agency_tz(routes[pat.route_idx as usize].agency_idx);

            let mut active_lt: Option<usize> = None;
            for pos in start_pos..scount {
                let stop_u32 = pstops[pos];
                let stop = stop_u32 as usize;

                if let Some(lt) = active_lt {
                    let st_idx = st_base + lt * scount + pos;
                    let word = stop_times[st_idx];
                    if !unpack_no_dropoff(word) {
                        let mut arr = unpack_arr(word);
                        let mut skipped = false;
                        if let Some(rto) = rt_active {
                            let g_tid = (tstart + lt) as u32;
                            if rto.updates.contains_key(&g_tid) {
                                let (la, _, _, _, sk) = rto.apply_stop(
                                    g_tid,
                                    stop_u32,
                                    arr,
                                    idx.dep_sec_at(st_idx),
                                    req.date_days,
                                    tz_name,
                                );
                                arr = la;
                                skipped = sk;
                            }
                        }
                        if !skipped && arr <= cutoff_abs && arr < sc.get_best(stop, g) {
                            sc.set_transit(curr_off + stop, g, arr);
                            sc.set_post(curr_off + stop, g, arr);
                            sc.set_best(stop, g, arr);
                            sc.reached_via_transfer[curr_off + stop] = 0;
                            RaptorScratch::mark_stop(&mut sc.marked_bits, &mut sc.marked_next, stop_u32);
                        }
                    }
                }

                let prev_arr = sc.get_post(prev_off + stop, g);
                if prev_arr < cutoff_abs && pos + 1 < scount {
                    let slack = if k > 1 && sc.reached_via_transfer[prev_off + stop] == 0 {
                        board_slack.max(stops[stop].min_self_transfer_sec as u32)
                    } else {
                        0
                    };
                    let need_dep = prev_arr + slack;
                    let search_hi = if let Some(lt) = active_lt {
                        if lt == 0 {
                            continue;
                        }
                        if rt_active.is_none() && need_dep >= idx.dep_sec_at(st_base + lt * scount + pos) {
                            continue;
                        }
                        lt
                    } else {
                        if rt_active.is_none() && idx.dep_sec_at(st_base + (tcount - 1) * scount + pos) < need_dep {
                            continue;
                        }
                        tcount
                    };
                    let mut lo = 0usize;
                    let mut hi = search_hi;
                    while lo < hi {
                        let mid = (lo + hi) >> 1;
                        if idx.dep_sec_at(st_base + mid * scount + pos) < need_dep {
                            lo = mid + 1;
                        } else {
                            hi = mid;
                        }
                    }
                    let scan_lo = if rt_active.is_some() { lo.saturating_sub(3) } else { lo };
                    for lt in scan_lo..search_hi {
                        let st_idx = st_base + lt * scount + pos;
                        let sdep = idx.dep_sec_at(st_idx);
                        if rt_active.is_none() && sdep > cutoff_abs {
                            break;
                        }
                        let tr = &trips[tstart + lt];
                        if !svc_active(&sc.active_svc_today, tr.service_idx) {
                            continue;
                        }
                        if unpack_no_pickup(stop_times[st_idx]) {
                            continue;
                        }
                        let g_tid = (tstart + lt) as u32;
                        if let Some(rto) = rt_active {
                            if rto.is_canceled(g_tid) {
                                continue;
                            }
                            let (_, ld, _, _, sk) = rto.apply_stop(
                                g_tid,
                                stop_u32,
                                unpack_arr(stop_times[st_idx]),
                                sdep,
                                req.date_days,
                                tz_name,
                            );
                            if sk || ld < need_dep || ld > cutoff_abs {
                                continue;
                            }
                        }
                        active_lt = Some(lt);
                        break;
                    }
                }
            }
        }

        RaptorScratch::clear_marks(&mut sc.transfer_bits, &mut sc.transfer_marked);
        for i in 0..sc.marked_next.len() {
            let u = sc.marked_next[i];
            let arr_u = sc.get_transit(curr_off + u as usize, g);
            if arr_u >= cutoff_abs {
                continue;
            }
            let st = &stops[u as usize];
            let t0 = st.transfer_start as usize;
            let t1 = t0 + st.transfer_count as usize;
            for tr in &transfers[t0..t1] {
                let arr_v = arr_u + tr.walk_sec as u32;
                if arr_v > cutoff_abs {
                    break;
                }
                let v = tr.to_stop;
                if arr_v < sc.get_best(v as usize, g) && arr_v < sc.get_post(curr_off + v as usize, g) {
                    sc.set_post(curr_off + v as usize, g, arr_v);
                    sc.set_best(v as usize, g, arr_v);
                    sc.reached_via_transfer[curr_off + v as usize] = 1;
                    RaptorScratch::mark_stop(&mut sc.transfer_bits, &mut sc.transfer_marked, v);
                }
            }
        }

        std::mem::swap(&mut sc.marked_curr, &mut sc.marked_next);
        for i in 0..sc.transfer_marked.len() {
            let s = sc.transfer_marked[i];
            RaptorScratch::mark_stop(&mut sc.marked_bits, &mut sc.marked_curr, s);
        }
        RaptorScratch::clear_marks(&mut sc.transfer_bits, &mut sc.transfer_marked);
    }

    for &(s, _) in &sc.access_stops {
        sc.access_walk[s as usize] = INF_TIME;
    }

    let mut reached = Vec::with_capacity(2048);
    for (s, st) in stops.iter().enumerate() {
        let arr = sc.get_best(s, g);
        if arr <= cutoff_abs {
            reached.push(ReachableStop {
                stop_idx: s as u32,
                lat: st.lat,
                lon: st.lon,
                travel_sec: arr.saturating_sub(req.dep_sec),
            });
        }
    }
    reached.sort_unstable_by_key(|r| r.travel_sec);
    reached
}
