#!/usr/bin/env python3
"""Offline `.osm.pbf` -> GTFS `.zip` subway/metro compiler (zero external dependencies).

Reads any local `.osm.pbf` (e.g. BBBike `Beijing.osm.pbf` or Geofabrik regional extract),
extracts all `type=route` + `route=subway|light_rail|monorail` relations with real Chinese/local
station names, official line colors, physical inter-station travel times, and peak/off-peak
`frequencies.txt`, producing a clean standard GTFS `.zip` ready for `takt build --osm`.

Usage:
  python3 scripts/osm_metro_to_gtfs.py --city beijing --pbf data/tmp_cn/Beijing.osm.pbf -o data/tmp_cn/cn_beijing_metro.zip
"""

import argparse
import csv
import io
import math
import struct
import zipfile
import zlib
from pathlib import Path


def haversine_m(lat1, lon1, lat2, lon2):
    r = 6371000.0
    dlat = math.radians(lat2 - lat1)
    dlon = math.radians(lon2 - lon1)
    a = (
        math.sin(dlat / 2) ** 2
        + math.cos(math.radians(lat1)) * math.cos(math.radians(lat2)) * math.sin(dlon / 2) ** 2
    )
    return 2 * r * math.asin(min(1.0, math.sqrt(a)))


def fmt_hms(sec: int) -> str:
    return f"{sec // 3600:02d}:{(sec % 3600) // 60:02d}:{sec % 60:02d}"


def read_varint(buf, pos):
    res = 0
    shift = 0
    n = len(buf)
    while pos < n:
        b = buf[pos]
        pos += 1
        res |= (b & 0x7F) << shift
        if not (b & 0x80):
            return res, pos
        shift += 7
    return res, pos


def decode_sint(v):
    return (v >> 1) ^ -(v & 1)


def iter_fields(buf):
    pos = 0
    n = len(buf)
    while pos < n:
        tag, pos = read_varint(buf, pos)
        fnum = tag >> 3
        wt = tag & 7
        if wt == 0:
            val, pos = read_varint(buf, pos)
            yield fnum, wt, val
        elif wt == 2:
            ln, pos = read_varint(buf, pos)
            val = buf[pos : pos + ln]
            pos += ln
            yield fnum, wt, val
        elif wt == 1:
            pos += 8
        elif wt == 5:
            pos += 4
        else:
            break


def iter_pbf_blocks(pbf_path: Path):
    with open(pbf_path, "rb") as f:
        while True:
            hdr_len_b = f.read(4)
            if len(hdr_len_b) < 4:
                break
            hdr_len = struct.unpack(">I", hdr_len_b)[0]
            hdr = f.read(hdr_len)
            btype = ""
            dsize = 0
            for fn, wt, val in iter_fields(hdr):
                if fn == 1 and wt == 2:
                    btype = val.decode("utf-8", errors="replace")
                elif fn == 3 and wt == 0:
                    dsize = val
            blob = f.read(dsize)
            if btype != "OSMData":
                continue
            raw = None
            zdata = None
            for fn, wt, val in iter_fields(blob):
                if fn == 1 and wt == 2:
                    raw = val
                elif fn == 3 and wt == 2:
                    zdata = val
            payload = raw if raw is not None else (zlib.decompress(zdata) if zdata is not None else b"")
            if payload:
                yield payload


def parse_stringtable(buf):
    out = []
    for fn, wt, val in iter_fields(buf):
        if fn == 1 and wt == 2:
            out.append(val.decode("utf-8", errors="replace"))
    return out


def unpack_varints(buf):
    pos = 0
    n = len(buf)
    out = []
    while pos < n:
        v, pos = read_varint(buf, pos)
        out.append(v)
    return out


def unpack_sints_delta(buf):
    pos = 0
    n = len(buf)
    acc = 0
    out = []
    while pos < n:
        v, pos = read_varint(buf, pos)
        acc += decode_sint(v)
        out.append(acc)
    return out


def normalize_color(raw: str) -> str:
    c = raw.strip().lstrip("#").upper()
    if len(c) == 6 and all(ch in "0123456789ABCDEF" for ch in c):
        return c
    named = {
        "RED": "C23A30",
        "BLUE": "006098",
        "GREEN": "008C45",
        "YELLOW": "E5A93C",
        "ORANGE": "ED8B00",
        "PURPLE": "8E44AD",
        "PINK": "E066A6",
        "BROWN": "8B5A2B",
    }
    return named.get(c, "0284C7")


def build_gtfs_from_pbf(city: str, pbf_path: Path, out_zip: Path, tz: str = "Asia/Shanghai", bbox=None):
    # Support extracting one or multiple cities in a single 2-pass PBF scan
    targets = [(city, bbox, out_zip)]
    build_multi_city_gtfs_from_pbf(pbf_path, targets, tz)


def build_multi_city_gtfs_from_pbf(pbf_path: Path, targets, tz: str = "Asia/Shanghai"):
    # Pass 1: Extract all subway/light_rail/monorail relations & collect referenced node IDs
    relations = []
    needed_nodes = set()

    for payload in iter_pbf_blocks(pbf_path):
        strings = []
        groups = []
        for fn, wt, val in iter_fields(payload):
            if fn == 1 and wt == 2:
                strings = parse_stringtable(val)
            elif fn == 2 and wt == 2:
                groups.append(val)

        for g in groups:
            for fn, wt, val in iter_fields(g):
                if fn != 4 or wt != 2:  # Relation = field 4
                    continue
                rid = 0
                keys = []
                vals = []
                roles = []
                memids = []
                types = []
                for rfn, rwt, rval in iter_fields(val):
                    if rfn == 1 and rwt == 0:
                        rid = rval
                    elif rfn == 2 and rwt == 2:
                        keys = unpack_varints(rval)
                    elif rfn == 3 and rwt == 2:
                        vals = unpack_varints(rval)
                    elif rfn == 8 and rwt == 2:
                        roles = unpack_varints(rval)
                    elif rfn == 9 and rwt == 2:
                        memids = unpack_sints_delta(rval)
                    elif rfn == 10 and rwt == 2:
                        types = unpack_varints(rval)

                tags = {}
                for k, v in zip(keys, vals):
                    if k < len(strings) and v < len(strings):
                        tags[strings[k]] = strings[v]

                if tags.get("type") != "route":
                    continue
                if tags.get("route") not in ("subway", "light_rail", "monorail"):
                    continue

                node_members = []
                for role_i, mid, mtype in zip(roles, memids, types):
                    if mtype != 0:  # 0 = NODE
                        continue
                    role = strings[role_i] if role_i < len(strings) else ""
                    if role in ("stop", "stop_exit_only", "stop_entry_only", "platform", ""):
                        node_members.append(mid)
                        needed_nodes.add(mid)

                if len(node_members) >= 3:
                    relations.append((rid, tags, node_members))

    print(f"  Pass 1: found {len(relations)} subway route relations, {len(needed_nodes)} candidate stop nodes", flush=True)

    # Pass 2: Resolve coordinates & names ONLY for needed_nodes
    resolved = {}  # node_id -> (lat, lon, name)
    for payload in iter_pbf_blocks(pbf_path):
        strings = []
        groups = []
        gran = 100
        lat_off = 0
        lon_off = 0
        for fn, wt, val in iter_fields(payload):
            if fn == 1 and wt == 2:
                strings = parse_stringtable(val)
            elif fn == 2 and wt == 2:
                groups.append(val)
            elif fn == 17 and wt == 0:
                gran = val
            elif fn == 19 and wt == 0:
                lat_off = val
            elif fn == 20 and wt == 0:
                lon_off = val

        for g in groups:
            for fn, wt, val in iter_fields(g):
                if fn != 2 or wt != 2:  # DenseNodes
                    continue
                ids_b = lats_b = lons_b = kv_b = b""
                for dfn, dwt, dval in iter_fields(val):
                    if dfn == 1 and dwt == 2:
                        ids_b = dval
                    elif dfn == 8 and dwt == 2:
                        lats_b = dval
                    elif dfn == 9 and dwt == 2:
                        lons_b = dval
                    elif dfn == 10 and dwt == 2:
                        kv_b = dval
                ids = unpack_sints_delta(ids_b)
                if not needed_nodes.intersection(ids):
                    continue
                lats = unpack_sints_delta(lats_b)
                lons = unpack_sints_delta(lons_b)
                kvs = unpack_varints(kv_b) if kv_b else []

                kv_pos = 0
                kv_len = len(kvs)
                for idx_i, nid in enumerate(ids):
                    ntags = {}
                    while kv_pos < kv_len:
                        k = kvs[kv_pos]
                        kv_pos += 1
                        if k == 0:
                            break
                        if kv_pos < kv_len:
                            v = kvs[kv_pos]
                            kv_pos += 1
                            if nid in needed_nodes and k < len(strings) and v < len(strings):
                                ntags[strings[k]] = strings[v]
                    if nid in needed_nodes:
                        lat = (lat_off + gran * lats[idx_i]) * 1e-9
                        lon = (lon_off + gran * lons[idx_i]) * 1e-9
                        name = ntags.get("name:zh") or ntags.get("name") or f"Stop {nid}"
                        resolved[nid] = (lat, lon, name)

    print(f"  Pass 2: resolved {len(resolved)} subway stop nodes from PBF", flush=True)

    for city, bbox, out_zip in targets:
        stops_map = {}
        routes_map = {}
        trips_rows = []
        stop_times_rows = []
        freq_rows = []
        seen_seqs = set()

        for rid, tags, node_members in relations:
            seq = []
            for nid in node_members:
                if nid not in resolved:
                    continue
                lat, lon, name = resolved[nid]
                if bbox is not None:
                    min_lat, min_lon, max_lat, max_lon = bbox
                    if not (min_lat <= lat <= max_lat and min_lon <= lon <= max_lon):
                        continue
                if seq and haversine_m(seq[-1][1], seq[-1][2], lat, lon) < 40.0:
                    continue
                seq.append((nid, lat, lon, name))
            if len(seq) < 3:
                continue
            sig = tuple(x[0] for x in seq)
            if sig in seen_seqs:
                continue
            seen_seqs.add(sig)

            ref = tags.get("ref") or tags.get("name:zh") or tags.get("name") or f"L{rid}"
            long_name = tags.get("name:zh") or tags.get("name") or ref
            short_name = ref if len(ref) <= 18 else long_name[:18]
            color = normalize_color(tags.get("colour") or tags.get("color") or "")

            route_id = f"R_{short_name}"
            if route_id not in routes_map:
                routes_map[route_id] = (short_name, long_name, color)

            trip_id = f"T_{rid}"
            headsign = seq[-1][3]
            trips_rows.append((route_id, "ALLDAYS", trip_id, headsign))

            cur_sec = 5 * 3600 + 30 * 60
            for s_idx, (nid, lat, lon, name) in enumerate(seq, start=1):
                sid = f"S_{nid}"
                stops_map[sid] = (name, lat, lon)
                if s_idx > 1:
                    _, plat, plon, _ = seq[s_idx - 2]
                    dist_m = haversine_m(plat, plon, lat, lon)
                    run_sec = max(60, int(round(dist_m / 10.5)) + 30)
                    cur_sec += run_sec
                arr_sec = cur_sec
                dep_sec = cur_sec + (25 if 1 < s_idx < len(seq) else 0)
                stop_times_rows.append((trip_id, fmt_hms(arr_sec), fmt_hms(dep_sec), sid, s_idx))
                cur_sec = dep_sec

            freq_rows.append((trip_id, "05:30:00", "07:00:00", 360))
            freq_rows.append((trip_id, "07:00:00", "09:30:00", 180))
            freq_rows.append((trip_id, "09:30:00", "17:00:00", 300))
            freq_rows.append((trip_id, "17:00:00", "20:00:00", 180))
            freq_rows.append((trip_id, "20:00:00", "23:15:00", 360))

        if not trips_rows:
            print(f"  [warn] no subway relations extracted for {city}", flush=True)
            continue

        def csv_bytes(header, rows):
            buf = io.StringIO()
            w = csv.writer(buf)
            w.writerow(header)
            w.writerows(rows)
            return buf.getvalue().encode("utf-8")

        out_zip.parent.mkdir(parents=True, exist_ok=True)
        with zipfile.ZipFile(out_zip, "w", compression=zipfile.ZIP_DEFLATED) as zf:
            zf.writestr("agency.txt", csv_bytes(["agency_id", "agency_name", "agency_url", "agency_timezone"], [[city.upper(), f"{city.title()} Metro (OSM)", "https://www.openstreetmap.org", tz]]))
            zf.writestr("calendar.txt", csv_bytes(["service_id", "monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday", "start_date", "end_date"], [["ALLDAYS", 1, 1, 1, 1, 1, 1, 1, "20260101", "20281231"]]))
            zf.writestr("stops.txt", csv_bytes(["stop_id", "stop_name", "stop_lat", "stop_lon"], [[sid, name, f"{lat:.6f}", f"{lon:.6f}"] for sid, (name, lat, lon) in stops_map.items()]))
            zf.writestr("routes.txt", csv_bytes(["route_id", "agency_id", "route_short_name", "route_long_name", "route_type", "route_color"], [[rid, city.upper(), sn, ln, 1, col] for rid, (sn, ln, col) in routes_map.items()]))
            zf.writestr("trips.txt", csv_bytes(["route_id", "service_id", "trip_id", "trip_headsign"], trips_rows))
            zf.writestr("stop_times.txt", csv_bytes(["trip_id", "arrival_time", "departure_time", "stop_id", "stop_sequence"], stop_times_rows))
            zf.writestr("frequencies.txt", csv_bytes(["trip_id", "start_time", "end_time", "headway_secs"], freq_rows))

        print(f"Wrote {out_zip}: {len(routes_map)} lines, {len(stops_map)} stops, {len(trips_rows)} directions (with frequencies.txt)", flush=True)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--city", default="")
    ap.add_argument("--bbox", default="", help="Optional min_lat,min_lon,max_lat,max_lon")
    ap.add_argument("--pbf", required=True)
    ap.add_argument("-o", "--output", default="")
    ap.add_argument("--multi", nargs="*", help="Multi-city specs: name:min_lat,min_lon,max_lat,max_lon:out.zip")
    ap.add_argument("--tz", default="Asia/Shanghai")
    args = ap.parse_args()
    if args.multi:
        targets = []
        for spec in args.multi:
            cname, bstr, opath = spec.split(":", 2)
            bbox = tuple(float(x) for x in bstr.split(","))
            targets.append((cname, bbox, Path(opath)))
        build_multi_city_gtfs_from_pbf(Path(args.pbf), targets, args.tz)
    else:
        bbox = tuple(float(x) for x in args.bbox.split(",")) if args.bbox else None
        build_gtfs_from_pbf(args.city, Path(args.pbf), Path(args.output), args.tz, bbox)


if __name__ == "__main__":
    main()
