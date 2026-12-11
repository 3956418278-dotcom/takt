#!/usr/bin/env python3
"""Render a clean global rollout summary card (`bench/global_planet_card.png`) from manifest.json."""

import json
from collections import defaultdict
from pathlib import Path
import matplotlib

matplotlib.use("Agg")
import matplotlib.pyplot as plt
import matplotlib.patches as patches

ROOT = Path(__file__).resolve().parent.parent
MANIFEST = ROOT / "data/shards/manifest.json"
OUT_PNG = ROOT / "bench/global_planet_card.png"

CONTINENT = {
    # Europe
    **{c: "Europe" for c in [
        "AL", "AT", "BE", "BG", "BA", "CH", "CY", "CZ", "DE", "DK", "EE", "ES", "FI", "FR", "GB",
        "GE", "GG", "GR", "HR", "HU", "IE", "IS", "IT", "LT", "LU", "LV", "MD", "ME", "MK", "NL",
        "NO", "PL", "PT", "RO", "RS", "RU", "SE", "SI", "SK", "UA", "AZ",
    ]},
    # North & Central America
    **{c: "North America" for c in ["US", "CA", "MX", "CR", "DO", "GL", "GT", "HN", "NI", "PA", "PR", "SV"]},
    # Asia
    **{c: "Asia" for c in ["CN", "HK", "TW", "JP", "KR", "SG", "MY", "TH", "ID", "PH", "VN", "IN", "IL", "AE", "OM", "LK", "TR", "KZ"]},
    # South America
    **{c: "South America" for c in ["AR", "BO", "BR", "CL", "CO", "EC", "PE", "UY", "PY", "VE"]},
    # Oceania
    **{c: "Oceania" for c in ["AU", "NZ"]},
    # Africa
    **{c: "Africa" for c in ["CD", "CI", "CM", "DZ", "EG", "ET", "GH", "KE", "MA", "ML", "NG", "RW", "SL", "TN", "UG", "ZA", "ZW"]},
}

COUNTRY_NAMES = {
    "US": "United States", "FR": "France", "DE": "Germany", "ES": "Spain", "CA": "Canada",
    "IT": "Italy", "NL": "Netherlands", "PL": "Poland", "SE": "Sweden", "GB": "United Kingdom",
    "AU": "Australia", "CN": "China (Mainland)", "HK": "Hong Kong", "TW": "Taiwan",
    "JP": "Japan", "CH": "Switzerland", "NO": "Norway", "FI": "Finland", "BE": "Belgium",
    "CZ": "Czechia", "BR": "Brazil", "NZ": "New Zealand", "RU": "Russia", "PE": "Peru",
    "DK": "Denmark", "PT": "Portugal", "HU": "Hungary", "RO": "Romania", "IE": "Ireland",
    "CL": "Chile", "AR": "Argentina", "CO": "Colombia", "SG": "Singapore", "KR": "South Korea",
    "ZA": "South Africa", "MX": "Mexico", "GR": "Greece", "AT": "Austria", "SK": "Slovakia",
    "BO": "Bolivia", "TR": "Turkey", "UA": "Ukraine", "IN": "India", "MY": "Malaysia",
}


def fmt_num(n: int) -> str:
    if n >= 1_000_000_000:
        return f"{n / 1e9:.2f}B"
    if n >= 1_000_000:
        return f"{n / 1e6:.1f}M"
    if n >= 1_000:
        return f"{n / 1e3:.1f}K"
    return str(n)


def main():
    m = json.loads(MANIFEST.read_text())
    shards = m["shards"]
    totals = m.get("totals", {})

    total_shards = totals.get("total_shards", len(shards))
    total_countries = totals.get("total_countries", len({s.get("country") for s in shards}))
    total_gib = totals.get("total_gib", sum(s.get("size_bytes", 0) for s in shards) / (1024 ** 3))
    total_stops = totals.get("total_stops", sum(s.get("stops", 0) for s in shards))
    total_st = totals.get("total_stop_times", sum(s.get("stop_times", 0) for s in shards))
    total_osm = totals.get("total_street_nodes", sum(s.get("street_nodes", 0) for s in shards))
    osm_shards = totals.get("osm_enabled_shards", sum(1 for s in shards if s.get("street_nodes", 0) > 0))

    by_cont = defaultdict(lambda: {"countries": set(), "shards": 0, "stops": 0, "st": 0, "mib": 0.0, "osm": 0})
    by_cc = defaultdict(lambda: {"shards": 0, "stops": 0, "st": 0, "mib": 0.0, "osm": 0})

    for s in shards:
        cc = s.get("country", "XX")
        cont = CONTINENT.get(cc, "Other")
        by_cont[cont]["countries"].add(cc)
        by_cont[cont]["shards"] += 1
        by_cont[cont]["stops"] += s.get("stops", 0)
        by_cont[cont]["st"] += s.get("stop_times", 0)
        by_cont[cont]["mib"] += s.get("size_mib", 0.0)
        by_cont[cont]["osm"] += s.get("street_nodes", 0)

        by_cc[cc]["shards"] += 1
        by_cc[cc]["stops"] += s.get("stops", 0)
        by_cc[cc]["st"] += s.get("stop_times", 0)
        by_cc[cc]["mib"] += s.get("size_mib", 0.0)
        by_cc[cc]["osm"] += s.get("street_nodes", 0)

    BG = "#0b101b"
    PANEL = "#131b2c"
    BORDER = "#24314a"
    TEXT = "#e6edf7"
    MUTED = "#8fa2c0"
    CYAN = "#38bdf8"
    EMERALD = "#34d399"
    AMBER = "#fbbf24"
    VIOLET = "#a78bfa"

    fig = plt.figure(figsize=(15.5, 9.2), dpi=160, facecolor=BG)
    fig.subplots_adjust(left=0.05, right=0.96, top=0.93, bottom=0.06)

    # Header
    fig.text(0.05, 0.945, "takt Global Transit Atlas", fontsize=22, fontweight="bold", color=TEXT, family="DejaVu Sans")
    fig.text(
        0.05,
        0.912,
        "Zero-copy mmap Rust engine compiled across 6 continents on a 1.9 GiB RAM VPS and streamed to Google Drive",
        fontsize=11.5,
        color=MUTED,
        family="DejaVu Sans",
    )

    # Top KPI cards (6 cards)
    kpis = [
        ("COUNTRIES / REGIONS", f"{total_countries}", "6 continents + CN suite", CYAN),
        ("COMPILED SHARDS", f"{total_shards}", f"{osm_shards} with OSM streets", EMERALD),
        ("TRANSIT STOPS", fmt_num(total_stops), "Global indexed stops", CYAN),
        ("STOP TIMES", fmt_num(total_st), "4-byte packed RAPTOR", AMBER),
        ("OSM STREET NODES", fmt_num(total_osm), "2 km corridor-pruned", VIOLET),
        ("CLOUD FOOTPRINT", f"{total_gib:.2f} GiB", "Compiled .takt v2", EMERALD),
    ]
    card_w = 0.141
    gap = 0.0128
    start_x = 0.05
    for idx, (label, val, sub, accent) in enumerate(kpis):
        x = start_x + idx * (card_w + gap)
        rect = patches.FancyBboxPatch(
            (x, 0.772),
            card_w,
            0.112,
            boxstyle="round,pad=0.0,rounding_size=0.010",
            facecolor=PANEL,
            edgecolor=BORDER,
            linewidth=1.1,
            transform=fig.transFigure,
        )
        fig.patches.append(rect)
        fig.text(x + 0.011, 0.858, label, fontsize=8.2, fontweight="bold", color=MUTED)
        fig.text(x + 0.011, 0.812, val, fontsize=19, fontweight="bold", color=accent)
        fig.text(x + 0.011, 0.785, sub, fontsize=8.5, color=MUTED)

    # Bottom-left: Continent stop_times & country counts
    ax1 = fig.add_axes([0.145, 0.14, 0.34, 0.56], facecolor=PANEL)
    cont_order = sorted(by_cont.items(), key=lambda kv: kv[1]["st"])
    labels1 = [f"{k}\n({len(v['countries'])} ctry, {v['shards']} sh)" for k, v in cont_order]
    vals1 = [v["st"] / 1e6 for _, v in cont_order]
    colors1 = [CYAN if k in ("Europe", "North America") else (EMERALD if k == "Asia" else VIOLET) for k, _ in cont_order]

    bars1 = ax1.barh(range(len(labels1)), vals1, color=colors1, height=0.58, alpha=0.92)
    ax1.set_yticks(range(len(labels1)))
    ax1.set_yticklabels(labels1, color=TEXT, fontsize=9.5)
    ax1.set_xlabel("Scheduled Stop Times (Millions)", color=MUTED, fontsize=9.5, labelpad=8)
    ax1.set_title("Coverage by Continent", color=TEXT, fontsize=12.5, fontweight="bold", loc="left", pad=12)
    ax1.grid(axis="x", color=BORDER, linestyle="--", linewidth=0.7, alpha=0.65)
    ax1.set_axisbelow(True)
    ax1.tick_params(colors=MUTED, labelsize=8.8)
    for sp in ("top", "right"):
        ax1.spines[sp].set_visible(False)
    for sp in ("left", "bottom"):
        ax1.spines[sp].set_color(BORDER)
    max_v1 = max(vals1) if vals1 else 1.0
    ax1.set_xlim(0, max_v1 * 1.44)
    for bar, (_, v) in zip(bars1, cont_order):
        w = bar.get_width()
        ax1.text(
            w + max_v1 * 0.02,
            bar.get_y() + bar.get_height() / 2,
            f"{fmt_num(v['st'])}  ({v['mib']/1024:.2f} GiB)",
            va="center",
            ha="left",
            color=TEXT,
            fontsize=8.6,
            fontweight="bold",
        )

    # Bottom-right: Top 12 Countries by Stop Times + China Highlight
    ax2 = fig.add_axes([0.61, 0.14, 0.34, 0.56], facecolor=PANEL)
    top_cc = sorted(by_cc.items(), key=lambda kv: kv[1]["st"], reverse=True)[:12]
    # Ensure CN / HK / TW are visible if close, or show top 12 cleanly
    top_cc = list(reversed(top_cc))
    labels2 = [f"{COUNTRY_NAMES.get(cc, cc)} ({cc})" for cc, _ in top_cc]
    vals2 = [v["st"] / 1e6 for _, v in top_cc]
    colors2 = [AMBER if cc in ("CN", "HK", "TW") else (EMERALD if v["osm"] > 0 else CYAN) for cc, v in top_cc]

    bars2 = ax2.barh(range(len(labels2)), vals2, color=colors2, height=0.62, alpha=0.92)
    ax2.set_yticks(range(len(labels2)))
    ax2.set_yticklabels(labels2, color=TEXT, fontsize=9.2)
    ax2.set_xlabel("Scheduled Stop Times (Millions)", color=MUTED, fontsize=9.5, labelpad=8)
    ax2.set_title("Top 12 Countries by Schedule Density", color=TEXT, fontsize=12.5, fontweight="bold", loc="left", pad=12)
    ax2.grid(axis="x", color=BORDER, linestyle="--", linewidth=0.7, alpha=0.65)
    ax2.set_axisbelow(True)
    ax2.tick_params(colors=MUTED, labelsize=8.8)
    for sp in ("top", "right"):
        ax2.spines[sp].set_visible(False)
    for sp in ("left", "bottom"):
        ax2.spines[sp].set_color(BORDER)
    max_v2 = max(vals2) if vals2 else 1.0
    ax2.set_xlim(0, max_v2 * 1.45)
    for bar, (cc, v) in zip(bars2, top_cc):
        w = bar.get_width()
        osm_tag = " +OSM" if v["osm"] > 0 else ""
        ax2.text(
            w + max_v2 * 0.02,
            bar.get_y() + bar.get_height() / 2,
            f"{fmt_num(v['st'])} | {v['mib']:.0f} MiB{osm_tag}",
            va="center",
            ha="left",
            color=TEXT,
            fontsize=8.3,
        )

    # Legend & Footer
    cn_shards = [s for s in shards if s.get("country") in ("CN", "HK", "TW")]
    cn_stops = sum(s.get("stops", 0) for s in cn_shards)
    cn_osm = sum(s.get("street_nodes", 0) for s in cn_shards)
    cn_mib = sum(s.get("size_mib", 0.0) for s in cn_shards)
    fig.text(
        0.05,
        0.032,
        f"Greater China Suite (Beijing / Shanghai / Guangzhou / Shenzhen + Hong Kong + Taiwan): {len(cn_shards)} shards | {fmt_num(cn_stops)} stops | {fmt_num(cn_osm)} OSM walk nodes | {cn_mib:.1f} MiB  •  "
        f"Right chart: Green = Embedded OSM Streets  |  Cyan = Transit-only",
        fontsize=9.0,
        color=MUTED,
    )

    OUT_PNG.parent.mkdir(parents=True, exist_ok=True)
    fig.savefig(OUT_PNG, dpi=160, facecolor=BG)
    print(f"Saved {OUT_PNG} ({OUT_PNG.stat().st_size / 1024:.1f} KiB)")


if __name__ == "__main__":
    main()
