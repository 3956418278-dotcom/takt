//! Pure-Rust streaming `.osm.pbf` walkable street graph compiler and local street-network Dijkstra.
//!
//! Uses a two-pass memory-bounded design (filtered to the transit shard's bounding box)
//! so regional OSM PBFs (50-500 MB) compile comfortably inside < 600 MB RAM on small VPSes.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::fs::File;
use std::io::{self, BufReader, Read};
use std::path::Path;
use std::time::Instant;

use crate::format::{GridCellRec, StreetEdgeRec, StreetNodeRec, TaktIndex};
use crate::geo::{cell_coords, haversine_m, pack_cell_key, GRID_CELL_DEG};
use crate::pb::PbReader;

pub struct BuiltStreetGraph {
    pub nodes: Vec<StreetNodeRec>,
    pub edges: Vec<StreetEdgeRec>,
    pub grid_cells: Vec<GridCellRec>,
    pub grid_nodes: Vec<u32>,
}

impl BuiltStreetGraph {
    pub fn empty() -> Self {
        Self {
            nodes: Vec::new(),
            edges: Vec::new(),
            grid_cells: Vec::new(),
            grid_nodes: Vec::new(),
        }
    }

    /// Snap `(lat, lon)` to nearest walkable street node within `max_snap_m`.
    pub fn nearest_node(&self, lat: f64, lon: f64, max_snap_m: f64) -> Option<(u32, f64)> {
        if self.nodes.is_empty() {
            return None;
        }
        let (clat, clon) = cell_coords(lat, lon);
        let lat_deg = max_snap_m / 111_000.0;
        let cos_lat = lat.to_radians().cos().abs().max(0.1);
        let lon_deg = max_snap_m / (111_000.0 * cos_lat);
        let d_clat = (lat_deg / GRID_CELL_DEG).ceil() as i32 + 1;
        let d_clon = (lon_deg / GRID_CELL_DEG).ceil() as i32 + 1;

        let mut best: Option<(u32, f64)> = None;
        for dy in -d_clat..=d_clat {
            for dx in -d_clon..=d_clon {
                let key = pack_cell_key(clat + dy, clon + dx);
                if let Ok(ci) = self.grid_cells.binary_search_by_key(&key, |c| c.key) {
                    let cell = self.grid_cells[ci];
                    let s = cell.start as usize;
                    let e = s + cell.count as usize;
                    for &nidx in &self.grid_nodes[s..e] {
                        let nd = &self.nodes[nidx as usize];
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

    /// Bounded Dijkstra from `start_node` up to `max_dist_m`, returning reachable `(node_idx, dist_m)`.
    pub fn dijkstra_radius(&self, start_node: u32, max_dist_m: u32) -> HashMap<u32, u32> {
        let mut dist: HashMap<u32, u32> = HashMap::with_capacity(256);
        let mut heap: BinaryHeap<Reverse<(u32, u32)>> = BinaryHeap::with_capacity(256);
        dist.insert(start_node, 0);
        heap.push(Reverse((0, start_node)));

        while let Some(Reverse((d, u))) = heap.pop() {
            if d > *dist.get(&u).unwrap_or(&u32::MAX) {
                continue;
            }
            let nd = &self.nodes[u as usize];
            let e0 = nd.edge_start as usize;
            let e1 = e0 + nd.edge_count as usize;
            for e in &self.edges[e0..e1] {
                let ndist = d + e.dist_m as u32;
                if ndist <= max_dist_m {
                    let cur = dist.get(&e.to_node).copied().unwrap_or(u32::MAX);
                    if ndist < cur {
                        dist.insert(e.to_node, ndist);
                        heap.push(Reverse((ndist, e.to_node)));
                    }
                }
            }
        }
        dist
    }
}

/// Read next OSM PBF `(blob_type, raw_uncompressed_bytes)`.
fn next_pbf_blob<R: Read>(r: &mut R, raw_buf: &mut Vec<u8>) -> io::Result<Option<(String, Vec<u8>)>> {
    let mut len_be = [0u8; 4];
    match r.read_exact(&mut len_be) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let hdr_len = u32::from_be_bytes(len_be) as usize;
    if hdr_len > 64 * 1024 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "OSM PBF header too large"));
    }
    raw_buf.resize(hdr_len, 0);
    r.read_exact(raw_buf)?;

    let mut blob_type = String::new();
    let mut datasize = 0usize;
    let mut hr = PbReader::new(raw_buf);
    while let Some((fnum, wt)) = hr.read_tag() {
        match (fnum, wt) {
            (1, 2) => {
                if let Some(s) = hr.read_str() {
                    blob_type = s.to_string();
                }
            }
            (3, 0) => {
                datasize = hr.read_varint().unwrap_or(0) as usize;
            }
            _ => {
                let _ = hr.skip(wt);
            }
        }
    }

    raw_buf.resize(datasize, 0);
    r.read_exact(raw_buf)?;

    // Decode Blob message: field 1 = raw, field 2 = raw_size, field 3 = zlib_data
    let mut br = PbReader::new(raw_buf);
    let mut raw_slice: Option<&[u8]> = None;
    let mut zlib_slice: Option<&[u8]> = None;
    while let Some((fnum, wt)) = br.read_tag() {
        match (fnum, wt) {
            (1, 2) => raw_slice = br.read_bytes(),
            (3, 2) => zlib_slice = br.read_bytes(),
            _ => {
                let _ = br.skip(wt);
            }
        }
    }

    let payload = if let Some(raw) = raw_slice {
        raw.to_vec()
    } else if let Some(zl) = zlib_slice {
        miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(zl, 64 * 1024 * 1024).map_err(
            |e| io::Error::new(io::ErrorKind::InvalidData, format!("OSM zlib error: {:?}", e)),
        )?
    } else {
        Vec::new()
    };

    Ok(Some((blob_type, payload)))
}

fn is_walkable_highway(hw: &str) -> bool {
    matches!(
        hw,
        "footway"
            | "pedestrian"
            | "path"
            | "steps"
            | "living_street"
            | "residential"
            | "unclassified"
            | "tertiary"
            | "secondary"
            | "primary"
            | "tertiary_link"
            | "secondary_link"
            | "primary_link"
            | "service"
            | "track"
            | "cycleway"
            | "road"
            | "corridor"
            | "crossing"
            | "trunk"
            | "trunk_link"
    )
}

/// Compile a walkable street graph from an `.osm.pbf` file clipped to `[min_lat..max_lat, min_lon..max_lon]`
/// AND pruned to only OSM nodes within ~2.2 km of active transit stops (keeping city streets 100% intact
/// while cutting rural/forest bloat by 4x-6x for planet-scale shards!).
pub fn build_osm_street_graph<P: AsRef<Path>>(
    pbf_path: P,
    min_lat: f64,
    max_lat: f64,
    min_lon: f64,
    max_lon: f64,
    corridor_cells: Option<&std::collections::HashSet<u64>>,
) -> io::Result<BuiltStreetGraph> {
    let t0 = Instant::now();
    // Expand bbox slightly (~2.5 km) so stops near the edge still snap cleanly to streets
    let pad = 0.025;
    let min_lat_e7 = ((min_lat - pad) * 1e7) as i64;
    let max_lat_e7 = ((max_lat + pad) * 1e7) as i64;
    let min_lon_e7 = ((min_lon - pad) * 1e7) as i64;
    let max_lon_e7 = ((max_lon + pad) * 1e7) as i64;

    // --- Pass 1: Collect nodes inside bounding box (and transit corridor if provided) ---
    let mut bbox_nodes: Vec<(i64, i32, i32)> = Vec::with_capacity(1 << 18);
    {
        let mut reader = BufReader::with_capacity(1 << 18, File::open(pbf_path.as_ref())?);
        let mut raw_buf = Vec::new();
        while let Some((btype, payload)) = next_pbf_blob(&mut reader, &mut raw_buf)? {
            if btype != "OSMData" || payload.is_empty() {
                continue;
            }
            parse_block_nodes(
                &payload,
                min_lat_e7,
                max_lat_e7,
                min_lon_e7,
                max_lon_e7,
                corridor_cells,
                &mut bbox_nodes,
            );
        }
    }
    let already_sorted = bbox_nodes.windows(2).all(|w| w[0].0 <= w[1].0);
    if !already_sorted {
        bbox_nodes.sort_unstable_by_key(|&(id, _, _)| id);
    }
    eprintln!(
        "  OSM pass 1: {} bbox nodes loaded ({:.2}s)",
        bbox_nodes.len(),
        t0.elapsed().as_secs_f64()
    );
    if bbox_nodes.is_empty() {
        return Ok(BuiltStreetGraph::empty());
    }

    // --- Pass 2: Extract walkable ways & resolve node indices ---
    // Map bbox_node_pos -> compact walkable node id (u32::MAX if unused)
    let mut compact_id: Vec<u32> = vec![u32::MAX; bbox_nodes.len()];
    let mut walk_coords: Vec<(f32, f32)> = Vec::with_capacity(1 << 17);
    let mut raw_edges: Vec<(u32, u32, u16, u16)> = Vec::with_capacity(1 << 18);

    {
        let mut reader = BufReader::with_capacity(1 << 18, File::open(pbf_path.as_ref())?);
        let mut raw_buf = Vec::new();
        while let Some((btype, payload)) = next_pbf_blob(&mut reader, &mut raw_buf)? {
            if btype != "OSMData" || payload.is_empty() {
                continue;
            }
            parse_block_ways(
                &payload,
                &bbox_nodes,
                &mut compact_id,
                &mut walk_coords,
                &mut raw_edges,
            );
        }
    }
    drop(compact_id);
    drop(bbox_nodes);

    if walk_coords.is_empty() {
        return Ok(BuiltStreetGraph::empty());
    }

    // Build CSR adjacency list (undirected walkable streets)
    let n_nodes = walk_coords.len();
    let mut adj: Vec<Vec<StreetEdgeRec>> = vec![Vec::new(); n_nodes];
    for (u, v, dist_m, flags) in raw_edges {
        if u == v {
            continue;
        }
        adj[u as usize].push(StreetEdgeRec {
            to_node: v,
            dist_m,
            flags,
        });
        adj[v as usize].push(StreetEdgeRec {
            to_node: u,
            dist_m,
            flags,
        });
    }

    let mut nodes = Vec::with_capacity(n_nodes);
    let mut edges = Vec::with_capacity(n_nodes * 3);
    for (i, mut list) in adj.into_iter().enumerate() {
        list.sort_unstable_by_key(|e| (e.to_node, e.dist_m));
        list.dedup_by_key(|e| e.to_node);
        let start = edges.len() as u32;
        let count = list.len().min(u16::MAX as usize) as u16;
        edges.extend_from_slice(&list[..count as usize]);
        let (lat, lon) = walk_coords[i];
        nodes.push(StreetNodeRec {
            lat,
            lon,
            edge_start: start,
            edge_count: count,
            _pad: 0,
        });
    }

    // Build hashed spatial grid over street nodes
    let mut cell_map: HashMap<u64, Vec<u32>> = HashMap::new();
    for (i, nd) in nodes.iter().enumerate() {
        if nd.edge_count == 0 {
            continue;
        }
        let (clat, clon) = cell_coords(nd.lat as f64, nd.lon as f64);
        cell_map
            .entry(pack_cell_key(clat, clon))
            .or_default()
            .push(i as u32);
    }
    let mut cell_entries: Vec<(u64, Vec<u32>)> = cell_map.into_iter().collect();
    cell_entries.sort_unstable_by_key(|&(k, _)| k);
    let mut grid_cells = Vec::with_capacity(cell_entries.len());
    let mut grid_nodes = Vec::with_capacity(nodes.len());
    for (key, list) in cell_entries {
        let start = grid_nodes.len() as u32;
        let count = list.len() as u32;
        grid_nodes.extend_from_slice(&list);
        grid_cells.push(GridCellRec { key, start, count });
    }

    eprintln!(
        "  OSM pass 2: {} walkable nodes, {} directed edges ({:.2}s)",
        nodes.len(),
        edges.len(),
        t0.elapsed().as_secs_f64()
    );

    Ok(BuiltStreetGraph {
        nodes,
        edges,
        grid_cells,
        grid_nodes,
    })
}

/// Coarse ~1 km grid cell key used for fast O(1) transit-corridor pruning during OSM pass 1.
#[inline]
pub fn corridor_cell_key(lat: f64, lon: f64) -> u64 {
    let clat = (lat / 0.01).floor() as i32;
    let clon = (lon / 0.01).floor() as i32;
    pack_cell_key(clat, clon)
}

#[inline]
fn in_corridor(lat_e7: i64, lon_e7: i64, corridor: Option<&std::collections::HashSet<u64>>) -> bool {
    let Some(set) = corridor else { return true };
    let key = corridor_cell_key(lat_e7 as f64 * 1e-7, lon_e7 as f64 * 1e-7);
    set.contains(&key)
}

fn parse_block_nodes(
    payload: &[u8],
    min_lat_e7: i64,
    max_lat_e7: i64,
    min_lon_e7: i64,
    max_lon_e7: i64,
    corridor: Option<&std::collections::HashSet<u64>>,
    out: &mut Vec<(i64, i32, i32)>,
) {
    let mut granularity: i64 = 100;
    let mut lat_offset: i64 = 0;
    let mut lon_offset: i64 = 0;
    let mut groups: Vec<&[u8]> = Vec::new();

    let mut r = PbReader::new(payload);
    while let Some((fnum, wt)) = r.read_tag() {
        match (fnum, wt) {
            (2, 2) => {
                if let Some(g) = r.read_bytes() {
                    groups.push(g);
                }
            }
            (17, 0) => granularity = r.read_varint().unwrap_or(100) as i64,
            (19, 0) => lat_offset = r.read_varint().unwrap_or(0) as i64,
            (20, 0) => lon_offset = r.read_varint().unwrap_or(0) as i64,
            _ => {
                let _ = r.skip(wt);
            }
        }
    }

    for g in groups {
        let mut gr = PbReader::new(g);
        while let Some((fnum, wt)) = gr.read_tag() {
            match (fnum, wt) {
                (2, 2) => {
                    if let Some(dn) = gr.read_bytes() {
                        parse_dense_nodes(
                            dn,
                            granularity,
                            lat_offset,
                            lon_offset,
                            min_lat_e7,
                            max_lat_e7,
                            min_lon_e7,
                            max_lon_e7,
                            corridor,
                            out,
                        );
                    }
                }
                (1, 2) => {
                    if let Some(nb) = gr.read_bytes() {
                        let mut nr = PbReader::new(nb);
                        let (mut id, mut lat, mut lon) = (0i64, 0i64, 0i64);
                        while let Some((nf, nwt)) = nr.read_tag() {
                            match (nf, nwt) {
                                (1, 0) => id = nr.read_sint64().unwrap_or(0),
                                (8, 0) => lat = nr.read_sint64().unwrap_or(0),
                                (9, 0) => lon = nr.read_sint64().unwrap_or(0),
                                _ => {
                                    let _ = nr.skip(nwt);
                                }
                            }
                        }
                        let lat_e7 = (lat_offset + granularity * lat) / 100;
                        let lon_e7 = (lon_offset + granularity * lon) / 100;
                        if lat_e7 >= min_lat_e7
                            && lat_e7 <= max_lat_e7
                            && lon_e7 >= min_lon_e7
                            && lon_e7 <= max_lon_e7
                            && in_corridor(lat_e7, lon_e7, corridor)
                        {
                            out.push((id, lat_e7 as i32, lon_e7 as i32));
                        }
                    }
                }
                _ => {
                    let _ = gr.skip(wt);
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn parse_dense_nodes(
    dn: &[u8],
    granularity: i64,
    lat_offset: i64,
    lon_offset: i64,
    min_lat_e7: i64,
    max_lat_e7: i64,
    min_lon_e7: i64,
    max_lon_e7: i64,
    corridor: Option<&std::collections::HashSet<u64>>,
    out: &mut Vec<(i64, i32, i32)>,
) {
    let mut ids_buf: &[u8] = &[];
    let mut lats_buf: &[u8] = &[];
    let mut lons_buf: &[u8] = &[];

    let mut r = PbReader::new(dn);
    while let Some((fnum, wt)) = r.read_tag() {
        match (fnum, wt) {
            (1, 2) => ids_buf = r.read_bytes().unwrap_or(&[]),
            (8, 2) => lats_buf = r.read_bytes().unwrap_or(&[]),
            (9, 2) => lons_buf = r.read_bytes().unwrap_or(&[]),
            _ => {
                let _ = r.skip(wt);
            }
        }
    }

    let mut r_id = PbReader::new(ids_buf);
    let mut r_lat = PbReader::new(lats_buf);
    let mut r_lon = PbReader::new(lons_buf);
    let (mut id, mut lat, mut lon) = (0i64, 0i64, 0i64);

    while !r_id.eof() && !r_lat.eof() && !r_lon.eof() {
        let Some(did) = r_id.read_sint64() else { break };
        let Some(dlat) = r_lat.read_sint64() else { break };
        let Some(dlon) = r_lon.read_sint64() else { break };
        id += did;
        lat += dlat;
        lon += dlon;
        let lat_e7 = (lat_offset + granularity * lat) / 100;
        let lon_e7 = (lon_offset + granularity * lon) / 100;
        if lat_e7 >= min_lat_e7
            && lat_e7 <= max_lat_e7
            && lon_e7 >= min_lon_e7
            && lon_e7 <= max_lon_e7
            && in_corridor(lat_e7, lon_e7, corridor)
        {
            out.push((id, lat_e7 as i32, lon_e7 as i32));
        }
    }
}

fn parse_block_ways(
    payload: &[u8],
    bbox_nodes: &[(i64, i32, i32)],
    compact_id: &mut [u32],
    walk_coords: &mut Vec<(f32, f32)>,
    raw_edges: &mut Vec<(u32, u32, u16, u16)>,
) {
    let mut strings: Vec<&str> = Vec::new();
    let mut groups: Vec<&[u8]> = Vec::new();

    let mut r = PbReader::new(payload);
    while let Some((fnum, wt)) = r.read_tag() {
        match (fnum, wt) {
            (1, 2) => {
                if let Some(st) = r.read_bytes() {
                    let mut sr = PbReader::new(st);
                    while let Some((sf, swt)) = sr.read_tag() {
                        if sf == 1 && swt == 2 {
                            strings.push(sr.read_str().unwrap_or(""));
                        } else {
                            let _ = sr.skip(swt);
                        }
                    }
                }
            }
            (2, 2) => {
                if let Some(g) = r.read_bytes() {
                    groups.push(g);
                }
            }
            _ => {
                let _ = r.skip(wt);
            }
        }
    }

    let mut keys: Vec<u32> = Vec::new();
    let mut vals: Vec<u32> = Vec::new();
    let mut refs: Vec<i64> = Vec::new();

    for g in groups {
        let mut gr = PbReader::new(g);
        while let Some((fnum, wt)) = gr.read_tag() {
            if fnum != 3 || wt != 2 {
                let _ = gr.skip(wt);
                continue;
            }
            let Some(wb) = gr.read_bytes() else { continue };
            keys.clear();
            vals.clear();
            refs.clear();

            let mut wr = PbReader::new(wb);
            while let Some((wf, wwt)) = wr.read_tag() {
                match (wf, wwt) {
                    (2, 2) => {
                        if let Some(kb) = wr.read_bytes() {
                            let mut kr = PbReader::new(kb);
                            while let Some(v) = kr.read_varint() {
                                keys.push(v as u32);
                            }
                        }
                    }
                    (3, 2) => {
                        if let Some(vb) = wr.read_bytes() {
                            let mut vr = PbReader::new(vb);
                            while let Some(v) = vr.read_varint() {
                                vals.push(v as u32);
                            }
                        }
                    }
                    (8, 2) => {
                        if let Some(rb) = wr.read_bytes() {
                            let mut rr = PbReader::new(rb);
                            let mut acc = 0i64;
                            while let Some(d) = rr.read_sint64() {
                                acc += d;
                                refs.push(acc);
                            }
                        }
                    }
                    _ => {
                        let _ = wr.skip(wwt);
                    }
                }
            }

            if refs.len() < 2 {
                continue;
            }

            let mut highway: Option<&str> = None;
            let mut walkable_override: Option<bool> = None;
            let mut access_private = false;
            for (&ki, &vi) in keys.iter().zip(vals.iter()) {
                let k = strings.get(ki as usize).copied().unwrap_or("");
                let v = strings.get(vi as usize).copied().unwrap_or("");
                match k {
                    "highway" => highway = Some(v),
                    "foot" => match v {
                        "no" | "private" => walkable_override = Some(false),
                        "yes" | "designated" | "permissive" => walkable_override = Some(true),
                        _ => {}
                    },
                    "access" => {
                        if v == "private" || v == "no" {
                            access_private = true;
                        }
                    }
                    _ => {}
                }
            }

            let Some(hw) = highway else { continue };
            let allowed = match walkable_override {
                Some(b) => b,
                None => !access_private && is_walkable_highway(hw),
            };
            if !allowed {
                continue;
            }
            let flags: u16 = if hw == "steps" { 1 } else { 0 };

            let mut prev: Option<(u32, f64, f64)> = None;
            for &nid in &refs {
                if let Ok(pos) = bbox_nodes.binary_search_by_key(&nid, |&(id, _, _)| id) {
                    let (_, lat_e7, lon_e7) = bbox_nodes[pos];
                    let lat = lat_e7 as f64 * 1e-7;
                    let lon = lon_e7 as f64 * 1e-7;
                    let cid = if compact_id[pos] == u32::MAX {
                        let id = walk_coords.len() as u32;
                        compact_id[pos] = id;
                        walk_coords.push((lat as f32, lon as f32));
                        id
                    } else {
                        compact_id[pos]
                    };
                    if let Some((pu, plat, plon)) = prev {
                        let d = haversine_m(plat, plon, lat, lon).round().clamp(1.0, 65000.0) as u16;
                        raw_edges.push((pu, cid, d, flags));
                    }
                    prev = Some((cid, lat, lon));
                } else {
                    prev = None;
                }
            }
        }
    }
}

/// Runtime local street-network Dijkstra over `mmap`ed `TaktIndex` street graph.
pub struct StreetSearchResult {
    pub start_node: u32,
    pub snap_dist_m: f64,
    pub dist_m: HashMap<u32, u32>,
    pub parent: HashMap<u32, u32>,
}

impl StreetSearchResult {
    /// Reconstruct real street polyline from `start_node` to `target_node` (or reversed).
    pub fn polyline_to(
        &self,
        idx: &TaktIndex,
        origin_lat: f64,
        origin_lon: f64,
        target_node: u32,
        dest_lat: f64,
        dest_lon: f64,
        reverse: bool,
    ) -> Vec<(f64, f64)> {
        let snodes = idx.street_nodes();
        let mut chain = Vec::new();
        let mut cur = target_node;
        let mut guard = 0usize;
        while guard < 2048 {
            let nd = &snodes[cur as usize];
            chain.push((nd.lat as f64, nd.lon as f64));
            if cur == self.start_node {
                break;
            }
            match self.parent.get(&cur) {
                Some(&p) if p != cur => cur = p,
                _ => break,
            }
            guard += 1;
        }
        chain.reverse(); // start_node -> target_node

        let mut pts = Vec::with_capacity(chain.len() + 2);
        if !reverse {
            pts.push((origin_lat, origin_lon));
            pts.extend_from_slice(&chain);
            pts.push((dest_lat, dest_lon));
        } else {
            pts.push((dest_lat, dest_lon));
            for &p in chain.iter().rev() {
                pts.push(p);
            }
            pts.push((origin_lat, origin_lon));
        }
        pts
    }
}

/// Run radius-bounded real street-network Dijkstra from `(lat, lon)` up to `max_walk_m`.
pub fn street_dijkstra(idx: &TaktIndex, lat: f64, lon: f64, max_walk_m: f64) -> Option<StreetSearchResult> {
    let (start_node, snap_dist_m) = idx.nearest_street_node(lat, lon, 300.0)?;
    let budget = (max_walk_m - snap_dist_m).max(0.0).ceil() as u32;
    let snodes = idx.street_nodes();
    let sedges = idx.street_edges();

    let mut dist_m: HashMap<u32, u32> = HashMap::with_capacity(512);
    let mut parent: HashMap<u32, u32> = HashMap::with_capacity(512);
    let mut heap: BinaryHeap<Reverse<(u32, u32)>> = BinaryHeap::with_capacity(512);
    dist_m.insert(start_node, 0);
    heap.push(Reverse((0, start_node)));

    while let Some(Reverse((d, u))) = heap.pop() {
        if d > *dist_m.get(&u).unwrap_or(&u32::MAX) {
            continue;
        }
        let nd = &snodes[u as usize];
        let e0 = nd.edge_start as usize;
        let e1 = e0 + nd.edge_count as usize;
        for e in &sedges[e0..e1] {
            let step = if (e.flags & 1) != 0 {
                // Slight stairs penalty (1.2x effective effort)
                ((e.dist_m as u32) * 6) / 5
            } else {
                e.dist_m as u32
            };
            let ndist = d + step;
            if ndist <= budget {
                let cur = dist_m.get(&e.to_node).copied().unwrap_or(u32::MAX);
                if ndist < cur {
                    dist_m.insert(e.to_node, ndist);
                    parent.insert(e.to_node, u);
                    heap.push(Reverse((ndist, e.to_node)));
                }
            }
        }
    }

    Some(StreetSearchResult {
        start_node,
        snap_dist_m,
        dist_m,
        parent,
    })
}

/// Reconstruct a real street path between two street nodes (for final transfer walk polylines).
pub fn street_path_between(
    idx: &TaktIndex,
    from_node: u32,
    to_node: u32,
    max_dist_m: u32,
    from_lat: f64,
    from_lon: f64,
    to_lat: f64,
    to_lon: f64,
) -> Option<Vec<(f64, f64)>> {
    if !idx.has_osm() || from_node == u32::MAX || to_node == u32::MAX {
        return None;
    }
    let snodes = idx.street_nodes();
    let sedges = idx.street_edges();
    let mut dist: HashMap<u32, u32> = HashMap::with_capacity(256);
    let mut parent: HashMap<u32, u32> = HashMap::with_capacity(256);
    let mut heap: BinaryHeap<Reverse<(u32, u32)>> = BinaryHeap::with_capacity(256);
    dist.insert(from_node, 0);
    heap.push(Reverse((0, from_node)));

    while let Some(Reverse((d, u))) = heap.pop() {
        if u == to_node {
            let mut chain = Vec::new();
            let mut cur = to_node;
            let mut guard = 0usize;
            while guard < 1024 {
                let nd = &snodes[cur as usize];
                chain.push((nd.lat as f64, nd.lon as f64));
                if cur == from_node {
                    break;
                }
                match parent.get(&cur) {
                    Some(&p) if p != cur => cur = p,
                    _ => break,
                }
                guard += 1;
            }
            chain.reverse();
            let mut pts = Vec::with_capacity(chain.len() + 2);
            pts.push((from_lat, from_lon));
            pts.extend_from_slice(&chain);
            pts.push((to_lat, to_lon));
            return Some(pts);
        }
        if d > *dist.get(&u).unwrap_or(&u32::MAX) {
            continue;
        }
        let nd = &snodes[u as usize];
        let e0 = nd.edge_start as usize;
        let e1 = e0 + nd.edge_count as usize;
        for e in &sedges[e0..e1] {
            let ndist = d + e.dist_m as u32;
            if ndist <= max_dist_m {
                let cur = dist.get(&e.to_node).copied().unwrap_or(u32::MAX);
                if ndist < cur {
                    dist.insert(e.to_node, ndist);
                    parent.insert(e.to_node, u);
                    heap.push(Reverse((ndist, e.to_node)));
                }
            }
        }
    }
    None
}
