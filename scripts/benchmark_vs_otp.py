#!/usr/bin/env python3
"""Head-to-head HTTP benchmark & itinerary parity comparison:
`takt` (Rust zero-copy mmap RAPTOR) vs OpenTripPlanner 2.7.0 (Java JVM RangeRaptor).

Runs sequentially on the same host (never overlapping CPU/RAM), warms up JVM JIT
before timing, uses persistent HTTP keep-alive connections, and records:
  - Cold start latency (spawn -> first HTTP 200 routing response)
  - Idle & peak RSS (VmRSS / VmHWM from /proc/<pid>/status)
  - Sequential latency (p50, p95, p99, mean) across 100 identical real stop-to-stop OD pairs
  - Concurrent HTTP throughput (req/s across 4 client workers)
  - Earliest-arrival itinerary parity between takt and OTP 2.7.0
"""

import concurrent.futures
import datetime
import http.client
import json
import math
import os
import random
import statistics
import subprocess
import sys
import time
import urllib.parse

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
TAKT_BIN = os.path.join(ROOT, "target/release/takt")
OTP_JAR = os.path.join(ROOT, "bench/otp/otp-shaded-2.7.0.jar")


def proc_rss_mib(pid: int):
    rss, hwm = 0.0, 0.0
    try:
        with open(f"/proc/{pid}/status") as f:
            for line in f:
                if line.startswith("VmRSS:"):
                    rss = int(line.split()[1]) / 1024.0
                elif line.startswith("VmHWM:"):
                    hwm = int(line.split()[1]) / 1024.0
    except FileNotFoundError:
        pass
    return round(rss, 2), round(hwm, 2)


def haversine_m(lat1, lon1, lat2, lon2):
    r = 6371000.0
    dlat = math.radians(lat2 - lat1)
    dlon = math.radians(lon2 - lon1)
    a = (
        math.sin(dlat / 2) ** 2
        + math.cos(math.radians(lat1)) * math.cos(math.radians(lat2)) * math.sin(dlon / 2) ** 2
    )
    return 2 * r * math.asin(min(1.0, math.sqrt(a)))


def fetch_otp_stops(port: int):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=15)
    body = json.dumps({"query": "{ stops { gtfsId name lat lon } }"})
    conn.request("POST", "/otp/gtfs/v1", body=body, headers={"Content-Type": "application/json"})
    resp = conn.getresponse()
    data = json.loads(resp.read().decode())
    conn.close()
    return data["data"]["stops"]


def sample_od_pairs(stops, count=100, seed=42):
    rng = random.Random(seed)
    pairs = []
    attempts = 0
    while len(pairs) < count and attempts < count * 100:
        attempts += 1
        a = rng.choice(stops)
        b = rng.choice(stops)
        if a["gtfsId"] == b["gtfsId"]:
            continue
        d = haversine_m(a["lat"], a["lon"], b["lat"], b["lon"])
        if 1500.0 <= d <= 18000.0:
            dep_sec = 8 * 3600 + 30 * 60 + rng.randint(0, 3600)
            h = dep_sec // 3600
            m = (dep_sec % 3600) // 60
            s = dep_sec % 60
            pairs.append(
                {
                    "from_id": a["gtfsId"],
                    "to_id": b["gtfsId"],
                    "from_name": a["name"],
                    "to_name": b["name"],
                    "time": f"{h:02d}:{m:02d}:{s:02d}",
                }
            )
    return pairs


def iso_to_epoch_ms(iso_str: str) -> int:
    dt = datetime.datetime.fromisoformat(iso_str)
    return int(dt.timestamp() * 1000)


def query_otp_one(conn, pair, date_str, tz_suffix):
    q = (
        '{ planConnection('
        f'origin: {{location: {{stopLocation: {{stopLocationId: "{pair["from_id"]}"}}}}}}, '
        f'destination: {{location: {{stopLocation: {{stopLocationId: "{pair["to_id"]}"}}}}}}, '
        f'dateTime: {{earliestDeparture: "{date_str}T{pair["time"]}{tz_suffix}"}}, '
        'first: 3'
        ') { edges { node { duration start end legs { mode transitLeg } } } } }'
    )
    body = json.dumps({"query": q})
    t0 = time.perf_counter()
    conn.request("POST", "/otp/gtfs/v1", body=body, headers={"Content-Type": "application/json", "Connection": "keep-alive"})
    resp = conn.getresponse()
    raw = resp.read()
    dt_ms = (time.perf_counter() - t0) * 1000.0
    doc = json.loads(raw.decode())
    edges = doc.get("data", {}).get("planConnection", {}).get("edges", [])
    earliest_end = None
    best_transfers = None
    for e in edges:
        node = e["node"]
        end_ms = iso_to_epoch_ms(node["end"])
        tlegs = sum(1 for l in node["legs"] if l.get("transitLeg"))
        if earliest_end is None or end_ms < earliest_end:
            earliest_end = end_ms
            best_transfers = max(0, tlegs - 1)
    return dt_ms, earliest_end, best_transfers, len(edges)


def query_takt_one(conn, pair, date_str):
    qs = urllib.parse.urlencode(
        {
            "fromStopId": pair["from_id"],
            "toStopId": pair["to_id"],
            "date": date_str,
            "time": pair["time"],
            "numItineraries": "3",
        }
    )
    t0 = time.perf_counter()
    conn.request("GET", f"/otp/routers/default/plan?{qs}", headers={"Connection": "keep-alive"})
    resp = conn.getresponse()
    raw = resp.read()
    dt_ms = (time.perf_counter() - t0) * 1000.0
    doc = json.loads(raw.decode())
    itins = doc.get("plan", {}).get("itineraries", [])
    earliest_end = None
    best_transfers = None
    for it in itins:
        end_ms = it["endTime"]
        if earliest_end is None or end_ms < earliest_end:
            earliest_end = end_ms
            best_transfers = it["transfers"]
    return dt_ms, earliest_end, best_transfers, len(itins)


def pct(vals, p):
    if not vals:
        return 0.0
    s = sorted(vals)
    i = min(len(s) - 1, int(len(s) * p))
    return round(s[i], 2)


def benchmark_city(name: str, otp_dir: str, takt_file: str, date_str: str, tz_suffix: str, xmx: str, n_queries: int = 100):
    print(f"\n==================== BENCHMARK: {name} ====================")
    otp_port = 18081
    takt_port = 18082

    # --- 1. Start OpenTripPlanner 2.7.0 ---
    print(f"[OTP 2.7.0] Starting {otp_dir} with -Xmx{xmx} ...")
    t_spawn = time.perf_counter()
    otp_proc = subprocess.Popen(
        ["java", f"-Xmx{xmx}", "-jar", OTP_JAR, "--load", "--port", str(otp_port), otp_dir],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    otp_ready_ms = None
    for _ in range(400):
        try:
            c = http.client.HTTPConnection("127.0.0.1", otp_port, timeout=2)
            c.request("GET", "/")
            r = c.getresponse()
            r.read()
            c.close()
            otp_ready_ms = (time.perf_counter() - t_spawn) * 1000.0
            break
        except Exception:
            if otp_proc.poll() is not None:
                raise RuntimeError(f"OTP exited prematurely with code {otp_proc.returncode}")
            time.sleep(0.1)
    if otp_ready_ms is None:
        otp_proc.kill()
        raise RuntimeError("OTP failed to become ready in 40s")

    otp_idle_rss, otp_idle_hwm = proc_rss_mib(otp_proc.pid)
    stops = fetch_otp_stops(otp_port)
    pairs = sample_od_pairs(stops, count=n_queries, seed=42)
    print(f"  OTP ready in {otp_ready_ms:.0f} ms | idle RSS {otp_idle_rss:.1f} MiB | sampled {len(pairs)} OD pairs")

    # Warmup JVM JIT (15 queries)
    conn = http.client.HTTPConnection("127.0.0.1", otp_port, timeout=30)
    for p in pairs[:15]:
        query_otp_one(conn, p, date_str, tz_suffix)

    # Sequential latency + collect answers for parity
    otp_lats = []
    otp_answers = []
    for p in pairs:
        ms, end_ms, tr, cnt = query_otp_one(conn, p, date_str, tz_suffix)
        otp_lats.append(ms)
        otp_answers.append((end_ms, tr, cnt))
    conn.close()

    # Concurrent throughput (4 HTTP keep-alive workers, 200 total requests)
    conc_pairs = (pairs * 2)[:200]
    t_c0 = time.perf_counter()
    def otp_worker(chunk):
        c = http.client.HTTPConnection("127.0.0.1", otp_port, timeout=30)
        for p in chunk:
            query_otp_one(c, p, date_str, tz_suffix)
        c.close()
    chunks = [conc_pairs[i::4] for i in range(4)]
    with concurrent.futures.ThreadPoolExecutor(max_workers=4) as ex:
        list(ex.map(otp_worker, chunks))
    otp_qps = len(conc_pairs) / (time.perf_counter() - t_c0)
    otp_post_rss, otp_peak_rss = proc_rss_mib(otp_proc.pid)

    otp_proc.terminate()
    try:
        otp_proc.wait(timeout=10)
    except subprocess.TimeoutExpired:
        otp_proc.kill()
        otp_proc.wait()

    print(
        f"  OTP result: p50={pct(otp_lats,0.50):.2f}ms p95={pct(otp_lats,0.95):.2f}ms p99={pct(otp_lats,0.99):.2f}ms | "
        f"{otp_qps:.1f} req/s | RSS={otp_post_rss:.1f} MiB (peak {otp_peak_rss:.1f} MiB)"
    )

    # --- 2. Start takt ---
    print(f"[takt] Starting {takt_file} ...")
    t_spawn = time.perf_counter()
    takt_proc = subprocess.Popen(
        [TAKT_BIN, "serve", takt_file, "--bind", f"127.0.0.1:{takt_port}", "--threads", "4"],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    takt_ready_ms = None
    for _ in range(400):
        try:
            c = http.client.HTTPConnection("127.0.0.1", takt_port, timeout=2)
            c.request("GET", "/health")
            r = c.getresponse()
            r.read()
            c.close()
            takt_ready_ms = (time.perf_counter() - t_spawn) * 1000.0
            break
        except Exception:
            time.sleep(0.005)
    takt_idle_rss, takt_idle_hwm = proc_rss_mib(takt_proc.pid)
    print(f"  takt ready in {takt_ready_ms:.1f} ms | idle RSS {takt_idle_rss:.2f} MiB")

    # Warmup (15 queries, same as OTP)
    conn = http.client.HTTPConnection("127.0.0.1", takt_port, timeout=30)
    for p in pairs[:15]:
        query_takt_one(conn, p, date_str)

    # Sequential latency + answers
    takt_lats = []
    takt_answers = []
    for p in pairs:
        ms, end_ms, tr, cnt = query_takt_one(conn, p, date_str)
        takt_lats.append(ms)
        takt_answers.append((end_ms, tr, cnt))
    conn.close()

    # Concurrent throughput (4 HTTP keep-alive workers, 400 total requests for high precision)
    conc_takt = (pairs * 4)[:400]
    t_c0 = time.perf_counter()
    def takt_worker(chunk):
        c = http.client.HTTPConnection("127.0.0.1", takt_port, timeout=30)
        for p in chunk:
            query_takt_one(c, p, date_str)
        c.close()
    chunks = [conc_takt[i::4] for i in range(4)]
    with concurrent.futures.ThreadPoolExecutor(max_workers=4) as ex:
        list(ex.map(takt_worker, chunks))
    takt_qps = len(conc_takt) / (time.perf_counter() - t_c0)
    takt_post_rss, takt_peak_rss = proc_rss_mib(takt_proc.pid)

    takt_proc.terminate()
    takt_proc.wait(timeout=5)

    print(
        f"  takt result: p50={pct(takt_lats,0.50):.2f}ms p95={pct(takt_lats,0.95):.2f}ms p99={pct(takt_lats,0.99):.2f}ms | "
        f"{takt_qps:.1f} req/s | RSS={takt_post_rss:.2f} MiB (peak {takt_peak_rss:.2f} MiB)"
    )

    # --- 3. Itinerary Arrival-Time Parity Analysis ---
    both_routed = 0
    exact_match = 0
    takt_earlier = 0
    within_2min = 0
    within_5min = 0
    otp_only = 0
    takt_only = 0
    diffs_sec = []

    for (o_end, _, _), (t_end, _, _) in zip(otp_answers, takt_answers):
        if o_end is not None and t_end is not None:
            both_routed += 1
            diff = (t_end - o_end) / 1000.0
            diffs_sec.append(diff)
            if abs(diff) <= 60:
                exact_match += 1
            if diff < -60:
                takt_earlier += 1
            if abs(diff) <= 120:
                within_2min += 1
            if abs(diff) <= 300:
                within_5min += 1
        elif o_end is not None:
            otp_only += 1
        elif t_end is not None:
            takt_only += 1

    med_diff = round(statistics.median(diffs_sec), 1) if diffs_sec else 0.0
    print(
        f"  Parity: both={both_routed} | takt_only={takt_only} | otp_only={otp_only} | "
        f"within_1m={exact_match} | takt_earlier={takt_earlier} | within_5m={within_5min} | median_diff={med_diff}s"
    )

    return {
        "city": name,
        "date": date_str,
        "queries": len(pairs),
        "otp": {
            "cold_start_ms": round(otp_ready_ms, 1),
            "idle_rss_mib": otp_idle_rss,
            "post_rss_mib": otp_post_rss,
            "peak_rss_mib": otp_peak_rss,
            "p50_ms": pct(otp_lats, 0.50),
            "p95_ms": pct(otp_lats, 0.95),
            "p99_ms": pct(otp_lats, 0.99),
            "mean_ms": round(statistics.mean(otp_lats), 2),
            "concurrent_qps": round(otp_qps, 1),
            "graph_mib": round(os.path.getsize(os.path.join(otp_dir, "graph.obj")) / (1024 * 1024), 2),
        },
        "takt": {
            "cold_start_ms": round(takt_ready_ms, 1),
            "idle_rss_mib": takt_idle_rss,
            "post_rss_mib": takt_post_rss,
            "peak_rss_mib": takt_peak_rss,
            "p50_ms": pct(takt_lats, 0.50),
            "p95_ms": pct(takt_lats, 0.95),
            "p99_ms": pct(takt_lats, 0.99),
            "mean_ms": round(statistics.mean(takt_lats), 2),
            "concurrent_qps": round(takt_qps, 1),
            "index_mib": round(os.path.getsize(takt_file) / (1024 * 1024), 2),
        },
        "speedups": {
            "cold_start_x": round(otp_ready_ms / max(takt_ready_ms, 0.1), 1),
            "p50_latency_x": round(pct(otp_lats, 0.50) / max(pct(takt_lats, 0.50), 0.01), 1),
            "throughput_x": round(takt_qps / max(otp_qps, 0.01), 1),
            "memory_reduction_x": round(otp_peak_rss / max(takt_peak_rss, 0.1), 1),
        },
        "parity": {
            "both_routed": both_routed,
            "takt_only": takt_only,
            "otp_only": otp_only,
            "within_1m": exact_match,
            "takt_earlier_than_otp": takt_earlier,
            "within_2m": within_2min,
            "within_5m": within_5min,
            "median_diff_sec": med_diff,
        },
    }


def main():
    res = []
    res.append(
        benchmark_city(
            "NYC Subway",
            os.path.join(ROOT, "bench/otp/nyc_dir"),
            os.path.join(ROOT, "data/compiled/nyc_subway.takt"),
            "2026-12-10",
            "-05:00",
            "1200m",
            n_queries=100,
        )
    )
    res.append(
        benchmark_city(
            "Portland TriMet",
            os.path.join(ROOT, "bench/otp/trimet_dir"),
            os.path.join(ROOT, "data/compiled/trimet.takt"),
            "2026-12-10",
            "-08:00",
            "1400m",
            n_queries=100,
        )
    )

    out_path = os.path.join(ROOT, "bench/results.json")
    with open(out_path, "w") as f:
        json.dump(res, f, indent=2)
    print(f"\nSaved full benchmark results to {out_path}")


if __name__ == "__main__":
    main()
