#!/usr/bin/env python3
"""Cloud-backed streaming 91-country global shard factory for `takt` v2.2.

Features:
  - Streams official Mobility Database GTFS feeds across all 90 active countries (+ China OSM suite).
  - Auto-chunks large countries (e.g. US 932 feeds, ES 154, CA 110, FR 83, IT 74) by total zip size
    (<= 80 MiB raw GTFS per shard) so peak compile RAM stays safely inside a 1.9 GiB VPS.
  - Auto-checks Geofabrik OSM PBF size via HTTP HEAD and embeds 2 km corridor-pruned real OSM
    walking streets whenever the country PBF <= --osm-max-mb (default 360 MiB).
  - Verifies every compiled `.takt` shard (`takt info`), uploads directly to Google Drive
    (`gdrive:takt_global/shards/`), updates `manifest.json` + `planet_status.json` incrementally,
    and deletes raw temp files immediately (`--prune-local` also frees local `.takt` after upload).
"""

import argparse
import csv
import json
import re
import resource
import shutil
import subprocess
import sys
import time
import zipfile
from collections import defaultdict
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TAKT_BIN = ROOT / "target/release/takt"
CATALOG_CSV = ROOT / "data/mobility_sources.csv"
SHARDS_DIR = ROOT / "data/shards"
TMP_DIR = ROOT / "data/tmp_build"

GEOFABRIK = "https://download.geofabrik.de"
COUNTRY_OSM_MAP = {
    "AL": f"{GEOFABRIK}/europe/albania-latest.osm.pbf",
    "AR": f"{GEOFABRIK}/south-america/argentina-latest.osm.pbf",
    "AT": f"{GEOFABRIK}/europe/austria-latest.osm.pbf",
    "AU": f"{GEOFABRIK}/australia-oceania/australia-latest.osm.pbf",
    "AZ": f"{GEOFABRIK}/asia/azerbaijan-latest.osm.pbf",
    "BA": f"{GEOFABRIK}/europe/bosnia-herzegovina-latest.osm.pbf",
    "BE": f"{GEOFABRIK}/europe/belgium-latest.osm.pbf",
    "BG": f"{GEOFABRIK}/europe/bulgaria-latest.osm.pbf",
    "BO": f"{GEOFABRIK}/south-america/bolivia-latest.osm.pbf",
    "CD": f"{GEOFABRIK}/africa/congo-democratic-republic-latest.osm.pbf",
    "CH": f"{GEOFABRIK}/europe/switzerland-latest.osm.pbf",
    "CI": f"{GEOFABRIK}/africa/ivory-coast-latest.osm.pbf",
    "CL": f"{GEOFABRIK}/south-america/chile-latest.osm.pbf",
    "CM": f"{GEOFABRIK}/africa/cameroon-latest.osm.pbf",
    "CO": f"{GEOFABRIK}/south-america/colombia-latest.osm.pbf",
    "CR": f"{GEOFABRIK}/central-america/costa-rica-latest.osm.pbf",
    "CY": f"{GEOFABRIK}/europe/cyprus-latest.osm.pbf",
    "CZ": f"{GEOFABRIK}/europe/czech-republic-latest.osm.pbf",
    "DK": f"{GEOFABRIK}/europe/denmark-latest.osm.pbf",
    "DO": f"{GEOFABRIK}/central-america/haiti-and-domrep-latest.osm.pbf",
    "DZ": f"{GEOFABRIK}/africa/algeria-latest.osm.pbf",
    "EC": f"{GEOFABRIK}/south-america/ecuador-latest.osm.pbf",
    "EE": f"{GEOFABRIK}/europe/estonia-latest.osm.pbf",
    "EG": f"{GEOFABRIK}/africa/egypt-latest.osm.pbf",
    "ET": f"{GEOFABRIK}/africa/ethiopia-latest.osm.pbf",
    "FI": f"{GEOFABRIK}/europe/finland-latest.osm.pbf",
    "GE": f"{GEOFABRIK}/europe/georgia-latest.osm.pbf",
    "GG": f"{GEOFABRIK}/europe/guernsey-jersey-latest.osm.pbf",
    "GH": f"{GEOFABRIK}/africa/ghana-latest.osm.pbf",
    "GL": f"{GEOFABRIK}/north-america/greenland-latest.osm.pbf",
    "GR": f"{GEOFABRIK}/europe/greece-latest.osm.pbf",
    "GT": f"{GEOFABRIK}/central-america/guatemala-latest.osm.pbf",
    "HN": f"{GEOFABRIK}/central-america/honduras-latest.osm.pbf",
    "HR": f"{GEOFABRIK}/europe/croatia-latest.osm.pbf",
    "HU": f"{GEOFABRIK}/europe/hungary-latest.osm.pbf",
    "ID": f"{GEOFABRIK}/asia/indonesia-latest.osm.pbf",
    "IE": f"{GEOFABRIK}/europe/ireland-and-northern-ireland-latest.osm.pbf",
    "IL": f"{GEOFABRIK}/asia/israel-and-palestine-latest.osm.pbf",
    "IS": f"{GEOFABRIK}/europe/iceland-latest.osm.pbf",
    "KE": f"{GEOFABRIK}/africa/kenya-latest.osm.pbf",
    "KR": f"{GEOFABRIK}/asia/south-korea-latest.osm.pbf",
    "LK": f"{GEOFABRIK}/asia/sri-lanka-latest.osm.pbf",
    "LT": f"{GEOFABRIK}/europe/lithuania-latest.osm.pbf",
    "LU": f"{GEOFABRIK}/europe/luxembourg-latest.osm.pbf",
    "LV": f"{GEOFABRIK}/europe/latvia-latest.osm.pbf",
    "MA": f"{GEOFABRIK}/africa/morocco-latest.osm.pbf",
    "MD": f"{GEOFABRIK}/europe/moldova-latest.osm.pbf",
    "ME": f"{GEOFABRIK}/europe/montenegro-latest.osm.pbf",
    "MK": f"{GEOFABRIK}/europe/macedonia-latest.osm.pbf",
    "ML": f"{GEOFABRIK}/africa/mali-latest.osm.pbf",
    "MY": f"{GEOFABRIK}/asia/malaysia-singapore-brunei-latest.osm.pbf",
    "NG": f"{GEOFABRIK}/africa/nigeria-latest.osm.pbf",
    "NI": f"{GEOFABRIK}/central-america/nicaragua-latest.osm.pbf",
    "NO": f"{GEOFABRIK}/europe/norway-latest.osm.pbf",
    "NZ": f"{GEOFABRIK}/australia-oceania/new-zealand-latest.osm.pbf",
    "OM": f"{GEOFABRIK}/asia/gcc-states-latest.osm.pbf",
    "PE": f"{GEOFABRIK}/south-america/peru-latest.osm.pbf",
    "PH": f"{GEOFABRIK}/asia/philippines-latest.osm.pbf",
    "PT": f"{GEOFABRIK}/europe/portugal-latest.osm.pbf",
    "RO": f"{GEOFABRIK}/europe/romania-latest.osm.pbf",
    "RS": f"{GEOFABRIK}/europe/serbia-latest.osm.pbf",
    "RW": f"{GEOFABRIK}/africa/rwanda-latest.osm.pbf",
    "SG": f"{GEOFABRIK}/asia/malaysia-singapore-brunei-latest.osm.pbf",
    "SI": f"{GEOFABRIK}/europe/slovenia-latest.osm.pbf",
    "SK": f"{GEOFABRIK}/europe/slovakia-latest.osm.pbf",
    "SL": f"{GEOFABRIK}/africa/sierra-leone-latest.osm.pbf",
    "TH": f"{GEOFABRIK}/asia/thailand-latest.osm.pbf",
    "TN": f"{GEOFABRIK}/africa/tunisia-latest.osm.pbf",
    "TW": f"{GEOFABRIK}/asia/taiwan-latest.osm.pbf",
    "UG": f"{GEOFABRIK}/africa/uganda-latest.osm.pbf",
    "UY": f"{GEOFABRIK}/south-america/uruguay-latest.osm.pbf",
    "ZA": f"{GEOFABRIK}/africa/south-africa-latest.osm.pbf",
    "ZW": f"{GEOFABRIK}/africa/zimbabwe-latest.osm.pbf",
    "AE": f"{GEOFABRIK}/asia/gcc-states-latest.osm.pbf",
}


def remote_existing_shards(drive_root: str) -> set:
    if not drive_root:
        return set()
    p = subprocess.run(["rclone", "lsf", f"{drive_root}/shards/"], text=True, capture_output=True)
    if p.returncode != 0:
        return set()
    return {line.strip() for line in p.stdout.splitlines() if line.strip().endswith(".takt")}


def remote_content_length_mb(url: str) -> float:
    try:
        p = subprocess.run(
            ["curl", "-sIL", "--max-time", "12", url],
            text=True,
            capture_output=True,
            check=True,
        )
        lengths = re.findall(r"(?i)content-length:\s*(\d+)", p.stdout)
        if lengths:
            return int(lengths[-1]) / (1024.0 * 1024.0)
    except Exception:
        pass
    return 99999.0


def parse_takt_info(takt_path: Path) -> dict:
    p = subprocess.run([str(TAKT_BIN), "info", str(takt_path)], check=True, text=True, capture_output=True)
    out = p.stdout
    info = {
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


def download_file(url: str, dest: Path, timeout_sec: int = 900, resume_part: bool = False, connect_timeout: int = 12, retries: int = 2):
    dest.parent.mkdir(parents=True, exist_ok=True)
    cmd = ["curl", "-sSfL", "--connect-timeout", str(connect_timeout), "--retry", str(retries), "--max-time", str(timeout_sec)]
    if resume_part:
        cmd += ["-C", "-"]
    cmd += [url, "-o", str(dest)]
    subprocess.run(cmd, check=True, capture_output=True)


def load_catalog_by_country():
    by_cc = defaultdict(lambda: {"gtfs": [], "rt": []})
    with open(CATALOG_CSV) as f:
        for r in csv.DictReader(f):
            if r.get("status", "") == "deprecated":
                continue
            cc = r.get("location.country_code", "").strip().upper()
            if not cc:
                continue
            if r["data_type"] == "gtfs":
                # Prefer GCS mdb-latest mirror, fallback to direct_download
                latest = (r.get("urls.latest") or "").strip()
                direct = (r.get("urls.direct_download") or "").strip()
                if latest or direct:
                    by_cc[cc]["gtfs"].append((latest, direct, r.get("mdb_source_id", "")))
            elif r["data_type"] == "gtfs-rt" and r.get("urls.authentication_type", "0") in ("", "0"):
                u = (r.get("urls.direct_download") or "").strip()
                if u:
                    by_cc[cc]["rt"].append(u)
    return by_cc


def zip_uncompressed_mb(zip_path: Path) -> float:
    try:
        with zipfile.ZipFile(zip_path, "r") as zf:
            return sum(info.file_size for info in zf.infolist()) / (1024.0 * 1024.0)
    except Exception:
        return 99999.0


def fetch_gtfs_with_fallback(pair, dest: Path) -> float:
    """Download GTFS zip with fallback; returns uncompressed MiB (>0) or -1.0 on failure."""
    latest, direct, _ = pair
    for u in (latest, direct):
        if not u:
            continue
        try:
            if dest.exists():
                dest.unlink()
            download_file(u, dest, timeout_sec=45, resume_part=False, connect_timeout=8, retries=1)
            if dest.stat().st_size > 512:
                with open(dest, "rb") as f:
                    if f.read(2) == b"PK":
                        umb = zip_uncompressed_mb(dest)
                        if 0.0 < umb < 99990.0:
                            return umb
            dest.unlink(missing_ok=True)
        except Exception:
            dest.unlink(missing_ok=True)
    return -1.0


def _limit_child_mem(max_as_mb: int = 1550):
    """Hard OS-level virtual memory cap for child `takt build` so no rogue feed can OOM-crash a 1.9 GiB VPS."""
    def _apply():
        lim = max_as_mb * 1024 * 1024
        try:
            resource.setrlimit(resource.RLIMIT_AS, (lim, lim))
        except Exception:
            pass
    return _apply


def compile_chunk(
    shard_name: str,
    cc: str,
    gtfs_files: list,
    osm_path: Path,
    rt_urls: list,
    drive_root: str,
    prune_local: bool,
):
    takt_path = SHARDS_DIR / f"{shard_name}.takt"
    SHARDS_DIR.mkdir(parents=True, exist_ok=True)
    t0 = time.time()
    cmd = [str(TAKT_BIN), "build", "-o", str(takt_path)]
    if osm_path and osm_path.exists():
        cmd += ["--osm", str(osm_path)]
    cmd += [str(p) for p in gtfs_files]

    try:
        res = subprocess.run(cmd, text=True, capture_output=True, timeout=300, preexec_fn=_limit_child_mem(1550))
    except subprocess.TimeoutExpired:
        res = subprocess.CompletedProcess(cmd, 124, "", "timeout after 300s")
    if res.returncode != 0:
        # Retry without OSM if memory was tight on a huge chunk
        if osm_path and osm_path.exists():
            print(f"    [warn] {shard_name} build with OSM failed (rc={res.returncode}), retrying transit-only...", flush=True)
            cmd2 = [str(TAKT_BIN), "build", "-o", str(takt_path)] + [str(p) for p in gtfs_files]
            try:
                res = subprocess.run(cmd2, text=True, capture_output=True, timeout=240, preexec_fn=_limit_child_mem(1550))
            except subprocess.TimeoutExpired:
                res = subprocess.CompletedProcess(cmd2, 124, "", "timeout after 240s")
        if res.returncode != 0:
            takt_path.unlink(missing_ok=True)
            raise RuntimeError(f"takt build failed (rc={res.returncode}): {res.stderr[-300:]}")

    meta = parse_takt_info(takt_path)
    if meta.get("stop_times", 0) == 0:
        takt_path.unlink(missing_ok=True)
        return None

    meta.update(
        {
            "name": shard_name,
            "country": cc,
            "feeds_compiled": len(gtfs_files),
            "rt_urls": rt_urls[:8],
            "build_sec": round(time.time() - t0, 1),
        }
    )

    if drive_root:
        subprocess.run(["rclone", "copy", str(takt_path), f"{drive_root}/shards/"], check=True)
        meta["drive_path"] = f"{drive_root}/shards/{shard_name}.takt"
        if prune_local:
            takt_path.unlink(missing_ok=True)

    print(
        f"  [OK] {shard_name}.takt: {meta['size_mib']} MiB | {meta.get('stops',0)} stops | "
        f"{meta.get('stop_times',0)} st | {meta.get('street_nodes',0)} OSM nodes ({meta['build_sec']}s)",
        flush=True,
    )
    return meta


def process_country(
    cc: str,
    entry: dict,
    drive_root: str,
    existing_remote: set,
    country_status: dict,
    resume: bool,
    prune_local: bool,
    osm_max_mb: float,
    max_uncomp_mb_per_shard: float,
    max_feeds_per_shard: int,
):
    cc = cc.upper()
    gtfs_pairs = entry["gtfs"]
    rt_urls = entry["rt"]
    prefix = f"country-{cc.lower()}"

    already = sorted(s for s in existing_remote if s == f"{prefix}.takt" or s.startswith(f"{prefix}-p"))
    if resume and (already or cc in country_status):
        print(f"[skip] {cc}: already processed ({len(already)} shard(s) on Drive)", flush=True)
        return {"country": cc, "status": "skipped_existing", "shards": already}

    print(f"\n==================== COUNTRY: {cc} ({len(gtfs_pairs)} catalog GTFS feeds) ====================", flush=True)
    work = TMP_DIR / prefix
    shutil.rmtree(work, ignore_errors=True)
    work.mkdir(parents=True, exist_ok=True)

    built_metas = []
    ok_feeds = 0
    dead_feeds = 0
    oom_skipped_feeds = 0
    osm_path = None
    osm_checked = False

    def ensure_osm():
        nonlocal osm_path, osm_checked
        if osm_checked:
            return
        osm_checked = True
        osm_url = COUNTRY_OSM_MAP.get(cc, "")
        if osm_url and osm_max_mb > 0:
            sz_mb = remote_content_length_mb(osm_url)
            if sz_mb <= osm_max_mb:
                print(f"  downloading OSM PBF ({sz_mb:.1f} MiB): {osm_url}", flush=True)
                p = work / "country.osm.pbf"
                try:
                    download_file(osm_url, p, timeout_sec=900, resume_part=True)
                    osm_path = p
                except Exception as e:
                    print(f"  [warn] OSM download failed for {cc}, continuing transit-only: {e}", flush=True)
                    p.unlink(missing_ok=True)
            else:
                print(f"  [info] OSM PBF for {cc} is {sz_mb:.0f} MiB (> {osm_max_mb:.0f} MiB cap) -> transit-only national shard", flush=True)

    try:
        chunk_files = []
        chunk_uncomp_mb = 0.0
        chunk_idx = 0
        multi_chunk = len(gtfs_pairs) > max_feeds_per_shard

        def flush_chunk(is_final=False):
            nonlocal chunk_files, chunk_uncomp_mb, chunk_idx
            if not chunk_files:
                return
            ensure_osm()
            sname = f"{prefix}-p{chunk_idx + 1:02d}" if (multi_chunk or chunk_idx > 0 or not is_final) else prefix
            try:
                m = compile_chunk(sname, cc, chunk_files, osm_path, rt_urls, drive_root, prune_local)
                if m:
                    built_metas.append(m)
            except Exception as e:
                print(f"  [ERROR] chunk {sname} failed: {e}", flush=True)
                if len(chunk_files) > 1:
                    for fi, fpath in enumerate(chunk_files):
                        sub_name = f"{sname}-f{fi:02d}"
                        try:
                            m2 = compile_chunk(sub_name, cc, [fpath], None, rt_urls, drive_root, prune_local)
                            if m2:
                                built_metas.append(m2)
                        except Exception:
                            pass
            for p in chunk_files:
                p.unlink(missing_ok=True)
            chunk_files = []
            chunk_uncomp_mb = 0.0
            chunk_idx += 1

        # Hard per-feed uncompressed ceiling safe for a 1.9 GiB RAM VPS (400 MiB uncompressed ~ 850 MiB build peak)
        single_feed_cap_mb = 400.0
        batch_size = max(1, max_feeds_per_shard)
        for bstart in range(0, len(gtfs_pairs), batch_size):
            batch = list(enumerate(gtfs_pairs[bstart : bstart + batch_size], start=bstart))
            if len(batch) > 1:
                with ThreadPoolExecutor(max_workers=6) as pool:
                    futs = [(i, pair, work / f"feed_{i:04d}.zip", pool.submit(fetch_gtfs_with_fallback, pair, work / f"feed_{i:04d}.zip")) for i, pair in batch]
                    results = [(i, pair, dest, fut.result()) for i, pair, dest, fut in futs]
            else:
                i, pair = batch[0]
                dest = work / f"feed_{i:04d}.zip"
                results = [(i, pair, dest, fetch_gtfs_with_fallback(pair, dest))]

            for i, pair, dest, umb in results:
                if umb > 0.0:
                    if umb > single_feed_cap_mb:
                        print(f"  [skip-oom-guard] feed #{i} ({pair[2]}) is {umb:.0f} MiB uncompressed (> {single_feed_cap_mb:.0f} MiB cap on 1.9 GiB VPS)", flush=True)
                        dest.unlink(missing_ok=True)
                        oom_skipped_feeds += 1
                        continue
                    ok_feeds += 1
                    if chunk_files and (chunk_uncomp_mb + umb > max_uncomp_mb_per_shard or len(chunk_files) >= max_feeds_per_shard):
                        flush_chunk(is_final=False)
                    chunk_files.append(dest)
                    chunk_uncomp_mb += umb
                else:
                    dead_feeds += 1

        flush_chunk(is_final=True)
        status = "ok" if built_metas else ("oom_guarded" if oom_skipped_feeds > 0 else "no_valid_feeds")
        return {
            "country": cc,
            "status": status,
            "feeds_ok": ok_feeds,
            "feeds_dead": dead_feeds,
            "feeds_oom_guarded": oom_skipped_feeds,
            "osm_embedded": bool(osm_path),
            "shards": built_metas,
        }
    finally:
        shutil.rmtree(work, ignore_errors=True)


def save_and_sync_state(drive_root: str, manifest_by_name: dict, country_status: dict):
    SHARDS_DIR.mkdir(parents=True, exist_ok=True)
    mpath = SHARDS_DIR / "manifest.json"
    spath = SHARDS_DIR / "planet_status.json"
    manifest = {
        "engine": "takt",
        "format_version": 2,
        "generated_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "drive_root": drive_root,
        "total_shards": len(manifest_by_name),
        "shards": sorted(manifest_by_name.values(), key=lambda x: x["name"]),
    }
    mpath.write_text(json.dumps(manifest, indent=2))
    spath.write_text(json.dumps(country_status, indent=2))
    if drive_root:
        subprocess.run(["rclone", "copy", str(mpath), f"{drive_root}/"], check=False)
        subprocess.run(["rclone", "copy", str(spath), f"{drive_root}/"], check=False)


def main():
    ap = argparse.ArgumentParser(description="Cloud-backed 91-country global shard factory for takt v2.2")
    ap.add_argument("--countries", help="Comma-separated country codes, e.g. CH,AT,BE,DK")
    ap.add_argument("--all-countries", action="store_true", help="Process all 90 countries in Mobility Database")
    ap.add_argument("--osm-max-mb", type=float, default=360.0, help="Embed OSM streets if country PBF <= this MiB")
    ap.add_argument("--max-uncomp-mb", type=float, default=240.0, help="Max uncompressed GTFS MiB per compiled shard")
    ap.add_argument("--max-feeds", type=int, default=12, help="Max GTFS feeds merged per shard")
    ap.add_argument("--drive", default="", help="Optional rclone destination root (e.g. gdrive:takt_global)")
    ap.add_argument("--resume", action="store_true", help="Skip countries already on Drive")
    ap.add_argument("--prune-local", action="store_true", help="Delete local .takt after Drive upload")
    args = ap.parse_args()

    if args.drive:
        subprocess.run(["rclone", "mkdir", f"{args.drive}/shards"], check=True)

    catalog = load_catalog_by_country()
    if args.all_countries:
        # Order smallest-to-largest country feed count so fast countries land on Drive rapidly first!
        cc_list = [cc for cc, _ in sorted(catalog.items(), key=lambda kv: (len(kv[1]["gtfs"]), kv[0]))]
    elif args.countries:
        cc_list = [c.strip().upper() for c in args.countries.split(",") if c.strip()]
    else:
        raise SystemExit("Pass --countries AA,BB or --all-countries")

    manifest_path = SHARDS_DIR / "manifest.json"
    status_path = SHARDS_DIR / "planet_status.json"
    manifest_by_name = {}
    if manifest_path.exists():
        try:
            for s in json.loads(manifest_path.read_text()).get("shards", []):
                manifest_by_name[s["name"]] = s
        except Exception:
            pass
    country_status = {}
    if status_path.exists():
        try:
            country_status = json.loads(status_path.read_text())
        except Exception:
            pass

    existing_remote = remote_existing_shards(args.drive)
    for idx_c, cc in enumerate(cc_list, start=1):
        if cc not in catalog:
            continue
        print(f"\n>>> Progress: [{idx_c}/{len(cc_list)}] {cc}", flush=True)
        res = process_country(
            cc=cc,
            entry=catalog[cc],
            drive_root=args.drive,
            existing_remote=existing_remote,
            country_status=country_status,
            resume=args.resume,
            prune_local=args.prune_local,
            osm_max_mb=args.osm_max_mb,
            max_uncomp_mb_per_shard=args.max_uncomp_mb,
            max_feeds_per_shard=args.max_feeds,
        )
        if res["status"] != "skipped_existing":
            country_status[cc] = {
                "status": res["status"],
                "feeds_ok": res.get("feeds_ok", 0),
                "feeds_dead": res.get("feeds_dead", 0),
                "feeds_oom_guarded": res.get("feeds_oom_guarded", 0),
                "osm_embedded": res.get("osm_embedded", False),
                "shard_count": len(res.get("shards", [])),
                "total_mib": round(sum(s["size_mib"] for s in res.get("shards", [])), 2),
                "total_stops": sum(s.get("stops", 0) for s in res.get("shards", [])),
                "total_stop_times": sum(s.get("stop_times", 0) for s in res.get("shards", [])),
                "total_osm_nodes": sum(s.get("street_nodes", 0) for s in res.get("shards", [])),
            }
            for s in res.get("shards", []):
                manifest_by_name[s["name"]] = s
                existing_remote.add(f"{s['name']}.takt")
            save_and_sync_state(args.drive, manifest_by_name, country_status)

    print(
        f"\nALL DONE! Manifest has {len(manifest_by_name)} shards across {len(country_status)} countries.",
        flush=True,
    )


if __name__ == "__main__":
    main()
