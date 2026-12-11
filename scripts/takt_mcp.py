#!/usr/bin/env python3
"""Minimal zero-dependency MCP Server (JSON-RPC 2.0 over stdio) for `takt`.

Exposes global public transit routing, millisecond city-wide commute isochrones,
nearby stop lookup, and loaded shard inspection directly to AI agents.

Usage:
  # Point to a running `takt serve` (default http://127.0.0.1:8080)
  TAKT_URL=http://127.0.0.1:8080 python3 scripts/takt_mcp.py
"""

import json
import os
import sys
import urllib.parse
import urllib.request

TAKT_URL = os.environ.get("TAKT_URL", "http://127.0.0.1:8080").rstrip("/")

TOOLS = [
    {
        "name": "list_shards",
        "description": "List all loaded global transit shards (cities/countries), bounding boxes, OSM street support, live GTFS-RT match counts, and server memory RSS.",
        "inputSchema": {"type": "object", "properties": {}},
    },
    {
        "name": "plan_transit",
        "description": "Plan Pareto-optimal public transit + walking itineraries between two global coordinates using takt (OpenTripPlanner compatible, with real OSM streets and live GTFS-RT delays when available).",
        "inputSchema": {
            "type": "object",
            "properties": {
                "from_lat": {"type": "number"},
                "from_lon": {"type": "number"},
                "to_lat": {"type": "number"},
                "to_lon": {"type": "number"},
                "date": {"type": "string", "description": "YYYY-MM-DD"},
                "time": {"type": "string", "description": "HH:MM:SS (24h local time)"},
                "max_walk_m": {"type": "number", "default": 1000},
                "num_itineraries": {"type": "integer", "default": 3},
                "mode": {"type": "string", "default": "TRANSIT,WALK"},
            },
            "required": ["from_lat", "from_lon", "to_lat", "to_lon", "date", "time"],
        },
    },
    {
        "name": "city_isochrone",
        "description": "Compute a millisecond city-wide public transit commute isochrone (15/30/45/60-min reachable stop counts and sample reachable areas) from an origin coordinate.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "from_lat": {"type": "number"},
                "from_lon": {"type": "number"},
                "date": {"type": "string", "description": "YYYY-MM-DD"},
                "time": {"type": "string", "description": "HH:MM:SS"},
                "max_sec": {"type": "integer", "default": 3600},
                "max_walk_m": {"type": "number", "default": 1000},
            },
            "required": ["from_lat", "from_lon", "date", "time"],
        },
    },
    {
        "name": "nearby_stops",
        "description": "Find nearest public transit stops around a global coordinate.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "lat": {"type": "number"},
                "lon": {"type": "number"},
                "radius_m": {"type": "number", "default": 500},
            },
            "required": ["lat", "lon"],
        },
    },
]


def http_get_json(path: str, params: dict = None) -> dict:
    url = TAKT_URL + path
    if params:
        url += "?" + urllib.parse.urlencode(params)
    with urllib.request.urlopen(url, timeout=30) as resp:
        return json.loads(resp.read().decode("utf-8"))


def call_tool(name: str, args: dict) -> dict:
    if name == "list_shards":
        return http_get_json("/stats")
    if name == "nearby_stops":
        return http_get_json(
            "/stops/nearby",
            {"lat": args["lat"], "lon": args["lon"], "radius": args.get("radius_m", 500)},
        )
    if name == "plan_transit":
        raw = http_get_json(
            "/otp/routers/default/plan",
            {
                "fromPlace": f"{args['from_lat']},{args['from_lon']}",
                "toPlace": f"{args['to_lat']},{args['to_lon']}",
                "date": args["date"],
                "time": args["time"],
                "maxWalkDistance": args.get("max_walk_m", 1000),
                "numItineraries": args.get("num_itineraries", 3),
                "mode": args.get("mode", "TRANSIT,WALK"),
            },
        )
        # Strip verbose polylines & intermediate stops to keep agent context compact
        compact_itins = []
        for it in raw.get("plan", {}).get("itineraries", []):
            legs = []
            for l in it.get("legs", []):
                legs.append(
                    {
                        "mode": l["mode"],
                        "route": l.get("route") or None,
                        "from": l["from"]["name"],
                        "to": l["to"]["name"],
                        "duration_min": round(l["duration"] / 60.0, 1),
                        "distance_m": round(l["distance"]),
                        "realTime": l.get("realTime", False),
                        "departureDelaySec": l.get("departureDelay", 0),
                        "streetRouted": l.get("streetRouted", False),
                    }
                )
            compact_itins.append(
                {
                    "duration_min": round(it["duration"] / 60.0, 1),
                    "transfers": it["transfers"],
                    "walk_distance_m": round(it["walkDistance"]),
                    "legs": legs,
                }
            )
        return {"debug": raw.get("debugOutput"), "itineraries": compact_itins}
    if name == "city_isochrone":
        raw = http_get_json(
            "/isochrone",
            {
                "fromPlace": f"{args['from_lat']},{args['from_lon']}",
                "date": args["date"],
                "time": args["time"],
                "maxSec": args.get("max_sec", 3600),
                "maxWalkDistance": args.get("max_walk_m", 1000),
            },
        )
        # Return crisp summary + sample stops per time band (avoid flooding LLM context with 8,000 stops)
        samples = {"within15m": [], "within30m": [], "within45m": [], "within60m": []}
        for lat, lon, sec, sname in raw.get("stops", []):
            key = (
                "within15m"
                if sec <= 900
                else ("within30m" if sec <= 1800 else ("within45m" if sec <= 2700 else "within60m"))
            )
            if len(samples[key]) < 8 and sname not in samples[key]:
                samples[key].append(sname)
        return {
            "shard": raw.get("shard"),
            "osmStreets": raw.get("osmStreets"),
            "totalTimeMs": raw.get("totalTimeMs"),
            "totalStops": raw.get("totalStops"),
            "summary": raw.get("summary"),
            "sample_stops": samples,
        }
    raise ValueError(f"Unknown tool: {name}")


def send(msg: dict):
    sys.stdout.write(json.dumps(msg, ensure_ascii=False) + "\n")
    sys.stdout.flush()


def main():
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            req = json.loads(line)
        except Exception:
            continue
        mid = req.get("id")
        method = req.get("method", "")
        if method == "initialize":
            send(
                {
                    "jsonrpc": "2.0",
                    "id": mid,
                    "result": {
                        "protocolVersion": "2024-11-05",
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "takt-mcp", "version": "0.2.0"},
                    },
                }
            )
        elif method == "notifications/initialized":
            continue
        elif method == "tools/list":
            send({"jsonrpc": "2.0", "id": mid, "result": {"tools": TOOLS}})
        elif method == "tools/call":
            params = req.get("params", {})
            tname = params.get("name", "")
            targs = params.get("arguments", {}) or {}
            try:
                res = call_tool(tname, targs)
                send(
                    {
                        "jsonrpc": "2.0",
                        "id": mid,
                        "result": {
                            "content": [{"type": "text", "text": json.dumps(res, ensure_ascii=False, indent=2)}]
                        },
                    }
                )
            except Exception as e:
                send(
                    {
                        "jsonrpc": "2.0",
                        "id": mid,
                        "result": {
                            "isError": True,
                            "content": [{"type": "text", "text": f"Error: {e}"}],
                        },
                    }
                )
        elif mid is not None:
            send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": f"Method not found: {method}"}})


if __name__ == "__main__":
    main()
