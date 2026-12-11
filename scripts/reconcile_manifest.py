#!/usr/bin/env python3
"""Reconcile data/shards/manifest.json against all live .takt shards on Google Drive + local shards.

Ensures every `.takt` shard present in `gdrive:takt_global/shards/` (both curated city shards
like the China 6-city suite and `country-*.takt` national shards) has accurate metadata from
`takt info`, computes planet-wide aggregate totals, and syncs `manifest.json` back to Drive.
"""

import argparse
import json
import re
import subprocess
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TAKT_BIN = ROOT / "target/release/takt"
SHARDS_DIR = ROOT / "data/shards"

CURATED_COUNTRY_MAP = {
    "cn-beijing-metro": "CN",
    "cn-shanghai-metro": "CN",
    "cn-guangzhou-metro": "CN",
    "cn-shenzhen-metro": "CN",
    "hk-hong-kong": "HK",
    "sg-singapore-lta": "SG",
    "jp-tokyo-toei": "JP",
    "de-berlin-vbb": "DE",
    "us-boston-mbta": "US",
    "us-nyc-subway": "US",
    "us-portland-trimet": "US",
}


def parse_takt_info(takt_path: Path) -> dict:
    p = subprocess.run([str(TAKT_BIN), "info", str(takt_path)], check=True, text=True, capture_output=True)
    out = p.stdout
    info = {
        "name": takt_path.stem,
        "file": takt_path.name,
        "size_bytes": takt_path.stat().st_size,
        "size_mib": round(takt_path.stat().st_size / (1024 * 1024), 2),
    }
    m = re.search(r"BBox:\s+\[([-\d.]+),\s*([-\d.]+)\]\s*\.\.\s*\[([-\d.]+),\s*([-\d.]+)\]", out)
    if m:
        info["bbox"] = [float(x) for x in m.groups()]
    m = re.search(r"Date range:\s+(\S+)\s*\.\.\s*(\S+)", out)
    if m:
        info["date_range"] = [m.group(1), m.group(2)]
    m = re.search(r"Transit:\s+(\d+) stops \| (\d+) routes \| (\d+) patterns \| (\d+) trips \| (\d+) stop_times", out)
    if m:
        info["stops"], info["routes"], info["patterns"], info["trips"], info["stop_times"] = [int(x) for x in m.groups()]
    m = re.search(r"OSM streets:\s+(\d+) nodes \| (\d+) directed edges", out)
    if m:
        info["street_nodes"], info["street_edges"] = int(m.group(1)), int(m.group(2))
    return info


def infer_country(shard_name: str) -> str:
    if shard_name in CURATED_COUNTRY_MAP:
        return CURATED_COUNTRY_MAP[shard_name]
    m = re.match(r"^country-([a-z]{2})(?:-|$)", shard_name)
    if m:
        return m.group(1).upper()
    m = re.match(r"^([a-z]{2})-", shard_name)
    if m:
        return m.group(1).upper()
    return "XX"


def list_drive_shards(drive_root: str) -> dict:
    p = subprocess.run(["rclone", "lsjson", f"{drive_root}/shards/"], check=True, text=True, capture_output=True)
    out = {}
    for item in json.loads(p.stdout):
        name = item.get("Name", "")
        if name.endswith(".takt"):
            out[name[:-5]] = int(item.get("Size", 0))
    return out


def main():
    ap = argparse.ArgumentParser(description="Reconcile takt manifest.json against Google Drive shards")
    ap.add_argument("--drive", required=True, help="rclone destination root (e.g. gdrive:takt_global)")
    ap.add_argument("--no-upload", action="store_true", help="Do not upload updated manifest.json to Drive")
    args = ap.parse_args()

    mpath = SHARDS_DIR / "manifest.json"
    existing = {}
    if mpath.exists():
        for s in json.loads(mpath.read_text()).get("shards", []):
            existing[s["name"]] = s

    remote = list_drive_shards(args.drive)
    print(f"Found {len(remote)} .takt shards on {args.drive}/shards/")

    # Ensure every local shard is also on Drive
    for local_p in sorted(SHARDS_DIR.glob("*.takt")):
        if local_p.stem not in remote:
            print(f"  [upload missing local] {local_p.name} -> {args.drive}/shards/")
            subprocess.run(["rclone", "copy", str(local_p), f"{args.drive}/shards/"], check=True)
            remote[local_p.stem] = local_p.stat().st_size

    reconciled = {}
    with tempfile.TemporaryDirectory(prefix="takt_reconcile_") as tmp:
        tmp_dir = Path(tmp)
        for sname, remote_size in sorted(remote.items()):
            cur = existing.get(sname)
            if cur and cur.get("stops") is not None and cur.get("size_bytes") == remote_size:
                cur.setdefault("country", infer_country(sname))
                cur["drive_path"] = f"{args.drive}/shards/{sname}.takt"
                reconciled[sname] = cur
                continue

            local_p = SHARDS_DIR / f"{sname}.takt"
            if local_p.exists():
                info = parse_takt_info(local_p)
            else:
                print(f"  [inspect remote] {sname}.takt ({remote_size / (1024*1024):.1f} MiB)")
                dl = tmp_dir / f"{sname}.takt"
                subprocess.run(["rclone", "copyto", f"{args.drive}/shards/{sname}.takt", str(dl)], check=True)
                info = parse_takt_info(dl)
                dl.unlink(missing_ok=True)

            if cur:
                for k in ("feeds_compiled", "rt_urls", "build_sec"):
                    if k in cur:
                        info[k] = cur[k]
            info["country"] = cur.get("country") if (cur and cur.get("country")) else infer_country(sname)
            info["drive_path"] = f"{args.drive}/shards/{sname}.takt"
            reconciled[sname] = info

    shards_list = sorted(reconciled.values(), key=lambda x: x["name"])
    countries = sorted({s["country"] for s in shards_list if s.get("country") and s["country"] != "XX"})
    total_bytes = sum(s.get("size_bytes", 0) for s in shards_list)
    totals = {
        "total_shards": len(shards_list),
        "total_countries": len(countries),
        "countries": countries,
        "total_bytes": total_bytes,
        "total_gib": round(total_bytes / (1024 ** 3), 3),
        "total_stops": sum(s.get("stops", 0) for s in shards_list),
        "total_routes": sum(s.get("routes", 0) for s in shards_list),
        "total_patterns": sum(s.get("patterns", 0) for s in shards_list),
        "total_trips": sum(s.get("trips", 0) for s in shards_list),
        "total_stop_times": sum(s.get("stop_times", 0) for s in shards_list),
        "total_street_nodes": sum(s.get("street_nodes", 0) for s in shards_list),
        "total_street_edges": sum(s.get("street_edges", 0) for s in shards_list),
        "osm_enabled_shards": sum(1 for s in shards_list if s.get("street_nodes", 0) > 0),
    }

    manifest = {
        "engine": "takt",
        "format_version": 2,
        "generated_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "drive_root": args.drive,
        "totals": totals,
        "total_shards": len(shards_list),
        "shards": shards_list,
    }
    mpath.write_text(json.dumps(manifest, indent=2))
    print("\nReconciled Planet Totals:")
    print(json.dumps(totals, indent=2))

    if not args.no_upload:
        subprocess.run(["rclone", "copy", str(mpath), f"{args.drive}/"], check=True)
        print(f"Uploaded reconciled manifest.json to {args.drive}/manifest.json")


if __name__ == "__main__":
    main()
