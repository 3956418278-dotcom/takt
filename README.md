# takt

A single-binary (~943 KB) zero-copy `mmap` public transit router and city-wide isochrone engine written in Rust.

`takt` compiles static GTFS schedules (including `frequencies.txt`) and OpenStreetMap `.osm.pbf` walking networks into compact `.takt` v2 memory-mapped shards, serves OpenTripPlanner-compatible HTTP endpoints, overlays live GTFS-Realtime delays and cancellations, and includes a zero-dependency stdio MCP server for AI agents.

![takt vs OpenTripPlanner 2.7.0 Benchmark](bench/benchmark_card.png)

## Why takt

OpenTripPlanner (Java) is the standard open-source transit router, but it requires a JVM, hundreds of megabytes to gigabytes of heap, and multi-second cold starts. `takt` replaces the runtime graph with a flat binary layout mapped directly from disk via `mmap`, using one Rust crate dependency (`miniz_oxide`) and no external database or runtime.

### Head-to-head vs OpenTripPlanner 2.7.0

Measured sequentially on a 2-vCPU, 1.9 GiB RAM Linux VPS (`scripts/benchmark_vs_otp.py`, raw data in `bench/results.json`). All 399 sampled transit legs across NYC, Portland, and Boston matched raw GTFS `stop_times.txt` to the exact second (`scripts/verify_gtfs.py`).

| Dataset | Engine | Build Time | Cold Start to HTTP 200 | Peak Serving RSS | p50 Latency | Concurrent QPS |
|---|---|---:|---:|---:|---:|---:|
| **NYC Subway** | OTP 2.7.0 (Java) | 17.69 s | 9,732 ms | 560.1 MiB | 175.86 ms | 8.1 req/s |
| | **takt** | **0.60 s** (`29.5x`) | **6.9 ms** (`1,410x`) | **9.43 MiB** (`59.4x` less) | **1.99 ms** (`88.4x`) | **752.1 req/s** (`92.9x`) |
| **Portland TriMet** | OTP 2.7.0 (Java) | 86.45 s | 8,541 ms | 888.6 MiB | 119.17 ms | 9.6 req/s |
| | **takt** | **2.84 s** (`30.4x`) | **21.7 ms** (`394x`) | **23.77 MiB** (`37.4x` less) | **6.23 ms** (`19.1x`) | **223.6 req/s** (`23.3x`) |
| **Boston MBTA** | OTP 2.7.0 (Java) | Stalled >180 s (swap thrash) | — | >1,500 MiB | — | — |
| | **takt (+5.38M OSM nodes)** | **32.55 s** | **< 25 ms** | **177.5 MiB** | **27.30 ms** | **70.0 req/s** |

Mounting 10 curated city shards (~700 MiB on disk across China, Japan, Europe, and the US) simultaneously in `takt serve` uses 8.4 MiB RSS via `mmap`.

## Planet-Scale Build Verification

Using `scripts/global_pipeline.py`, the compiler processed the Mobility Database catalog plus offline OSM metro builds on the same 1.9 GiB RAM VPS:

- **85 countries and regions** across 6 continents
- **398 compiled `.takt` v2 shards** (38 with embedded 2 km corridor-pruned OSM walking streets)
- **2,554,626 stops**, **219,914 routes**, **17,503,637 trips**, **503,801,421 packed stop times** (4 bytes each)
- **31,596,303 OSM walkable street nodes** and **69,319,052 directed street edges**
- **4.36 GiB total footprint** across all 398 shards

![takt Global Transit Atlas](bench/global_planet_card.png)

## Quick Start

### 1. Build and test

Requires Rust 1.75+ (2021 edition).

```bash
cargo build --release
cargo test
./target/release/takt --version
```

### 2. Compile a `.takt` shard

```bash
# Transit-only shard from one or more GTFS zips
./target/release/takt build -o city.takt gtfs.zip

# Transit + 2 km corridor-pruned walkable OpenStreetMap streets
./target/release/takt build -o city.takt --osm region-latest.osm.pbf gtfs.zip

# Inspect shard metadata, bbox, date range, and mmap RSS
./target/release/takt info city.takt
```

### 3. Route from the CLI

```bash
./target/release/takt route city.takt \
  --from 42.3564,-71.0624 \
  --to 42.3736,-71.1190 \
  --date 2026-12-10 \
  --time 08:30:00 \
  --num 3
```

### 4. Serve HTTP API, live GTFS-RT, and embedded UI

Pass either a single `.takt` file or a directory of `.takt` shards. Requests are routed automatically to matching shards by bounding box.

```bash
./target/release/takt serve shards/ --bind 0.0.0.0:8080 --threads 4 \
  --rt us-boston-mbta=https://cdn.mbta.com/realtime/TripUpdates.pb \
  --rt "us-nyc-subway=https://api-endpoint.mta.info/Dataservice/mtagtfsfeeds/nyct%2Fgtfs"
```

HTTP endpoints:

| Endpoint | Purpose |
|---|---|
| `GET /` | Embedded Leaflet UI with Route A → B and Isochrone heatmap tabs |
| `GET /otp/routers/default/plan` | OpenTripPlanner-compatible routing JSON (alias: `GET /plan`) |
| `GET /isochrone` | Single-sweep city-wide reachability JSON (`fromPlace`, `date`, `time`, `maxSec`, `maxWalkDistance`) |
| `GET /stops/nearby` | Nearest stops within radius (`lat`, `lon`, `radius`) |
| `GET /stats` | Loaded shards, bounding boxes, live GTFS-RT match counts, and process RSS |
| `GET /health` | Liveness check (`200 OK`) |

Example isochrone query:

```bash
curl "http://127.0.0.1:8080/isochrone?fromPlace=22.2819,114.1580&date=2026-12-10&time=08:30:00&maxSec=3600"
```

![Hong Kong Central 60-minute Commute Isochrone](bench/iso_hongkong.png)
![Multi-shard Route UI](bench/ui_global_v2.png)

## AI Agent MCP Server

`scripts/takt_mcp.py` exposes a zero-dependency JSON-RPC 2.0 stdio MCP server backed by any running `takt serve` instance.

Tools exposed: `list_shards`, `plan_transit`, `city_isochrone`, `nearby_stops`.

```json
{
  "mcpServers": {
    "takt": {
      "command": "python3",
      "args": ["/path/to/takt/scripts/takt_mcp.py"],
      "env": {
        "TAKT_URL": "http://127.0.0.1:8080"
      }
    }
  }
}
```

## Architecture

```text
src/
├── main.rs      CLI entrypoints (build, info, route, serve, bench)
├── format.rs    .takt v2 zero-copy mmap binary layout (4-byte packed StopTime)
├── builder.rs   GTFS + frequencies.txt compiler, FIFO sub-pattern splitter, transfers
├── osm.rs       Pure-Rust two-pass .osm.pbf street parser, 2 km corridor pruning, Dijkstra
├── pb.rs        Minimal zero-dependency Protobuf wire decoder (shared by OSM & GTFS-RT)
├── csv.rs       Minimal ZIP (miniz_oxide) and RFC-4180 CSV parser
├── geo.rs       Spatial grid index and geodesic helpers
├── gtfs_rt.rs   GTFS-Realtime TripUpdate overlay (exact + MTA suffix matching)
├── raptor.rs    Generation-stamped RAPTOR Pareto router and city-wide isochrone sweep
├── otp_json.rs  OpenTripPlanner JSON response formatter and Google polyline encoder
├── server.rs    Multi-threaded HTTP/1.1 keep-alive multi-shard server and RT poller
└── ui.rs        Embedded dark-OSM Leaflet web UI

scripts/
├── takt_mcp.py          Zero-dependency stdio MCP server
├── global_pipeline.py   Resumable multi-country GTFS + OSM shard compiler
├── osm_metro_to_gtfs.py Offline .osm.pbf subway extractor (for regions lacking public GTFS)
├── verify_gtfs.py       Independent raw-GTFS leg-by-leg verifier
├── benchmark_vs_otp.py  Sequential HTTP benchmark harness against OpenTripPlanner 2.7.0
├── reconcile_manifest.py Shard catalog reconciler for remote storage
├── render_chart.py      Generates bench/benchmark_card.png
└── render_planet_card.py Generates bench/global_planet_card.png
```

## Data Accuracy and Scope Notes

- **Official GTFS regions (North America, Europe, Japan, Hong Kong, Taiwan, etc.)**: Timetable routing reflects the upstream GTFS schedules verbatim, and live GTFS-Realtime overlays were verified against Boston MBTA (809 matched trips) and NYC MTA (259 matched trips).
- **Regions without public GTFS (e.g., Mainland China)**: `scripts/osm_metro_to_gtfs.py` extracts real subway/light-rail station topology, line colors, and walkable OSM streets offline from `.osm.pbf`, but generates **synthetic headway schedules** (uniform peak/off-peak frequencies and distance-estimated inter-station run times, metro/rail only, WGS-84 coordinates). These shards are useful for network reachability and structural testing, not as exact bus-and-rail commuter timetables.
- **Build-host guardrails**: `src/builder.rs` caps `frequencies.txt` expansion at 12,000,000 stop times (falling back to the base `stop_times.txt` schedule when a malformed feed duplicates concrete trips into `frequencies.txt`). `scripts/global_pipeline.py` enforces per-feed uncompressed limits (400 MiB default) and OS `RLIMIT_AS` caps so a single large national feed (such as Austria or Sweden) or corrupt archive cannot OOM-crash a 2 GiB VPS.

## License

MIT — see [LICENSE](LICENSE).
