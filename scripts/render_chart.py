#!/usr/bin/env python3
"""Render a crisp publication-grade benchmark card comparing takt vs OpenTripPlanner 2.7.0."""

import json
from pathlib import Path
import matplotlib
matplotlib.use("Agg")
import matplotlib.pyplot as plt
import numpy as np

ROOT = Path(__file__).resolve().parent.parent
with open(ROOT / "bench/results.json") as f:
    res = {r["city"]: r for r in json.load(f)}

nyc = res["NYC Subway"]
tri = res["Portland TriMet"]

plt.rcParams["font.sans-serif"] = ["DejaVu Sans", "Liberation Sans", "sans-serif"]
plt.rcParams["axes.edgecolor"] = "#263042"
plt.rcParams["axes.linewidth"] = 0.8

fig = plt.figure(figsize=(13.2, 7.0), dpi=180, facecolor="#0b0f17")
gs = fig.add_gridspec(2, 2, hspace=0.54, wspace=0.36, left=0.135, right=0.965, top=0.79, bottom=0.125)

# Header
fig.text(0.05, 0.925, "takt", fontsize=24, fontweight="bold", color="#38bdf8")
fig.text(0.118, 0.925, "vs OpenTripPlanner 2.7.0", fontsize=22, fontweight="bold", color="#f1f5f9")
fig.text(
    0.05,
    0.873,
    "Same 2-vCPU, 1.9 GiB RAM VPS  ·  721 KB Rust mmap binary vs 162 MiB Java JAR + JVM  ·  Live HTTP keep-alive (100 real OD pairs)",
    fontsize=10.2,
    color="#94a3b8",
)

C_TAKT = "#38bdf8"
C_OTP = "#64748b"
C_TEXT = "#e2e8f0"
C_MUTED = "#94a3b8"
C_GRID = "#1e293b"
C_PANEL = "#111827"


def style_ax(ax, title, subtitle):
    ax.set_facecolor(C_PANEL)
    ax.set_title(title, loc="left", fontsize=12, fontweight="bold", color=C_TEXT, pad=18)
    ax.text(0.0, 1.03, subtitle, transform=ax.transAxes, fontsize=8.8, color=C_MUTED)
    ax.grid(axis="x", color=C_GRID, linestyle="--", linewidth=0.7, zorder=0)
    ax.set_axisbelow(True)
    ax.spines["top"].set_visible(False)
    ax.spines["right"].set_visible(False)
    ax.tick_params(colors=C_MUTED, labelsize=9.5)


# 1. Concurrent HTTP Throughput (higher is better)
ax1 = fig.add_subplot(gs[0, 0])
style_ax(ax1, "HTTP Throughput (req/s)", "Higher is better · 4 concurrent clients")
labels = ["Portland TriMet", "NYC Subway"]
y = np.arange(len(labels))
h = 0.34
takt_qps = [tri["takt"]["concurrent_qps"], nyc["takt"]["concurrent_qps"]]
otp_qps = [tri["otp"]["concurrent_qps"], nyc["otp"]["concurrent_qps"]]
b1 = ax1.barh(y + h / 2, takt_qps, h, color=C_TAKT, label="takt (Rust mmap)", zorder=3)
b2 = ax1.barh(y - h / 2, otp_qps, h, color=C_OTP, label="OTP 2.7.0 (Java)", zorder=3)
ax1.set_yticks(y)
ax1.set_yticklabels(labels, color=C_TEXT, fontweight="bold")
ax1.set_xlim(0, max(takt_qps) * 1.28)
for i in range(2):
    ratio = takt_qps[i] / otp_qps[i]
    ax1.text(takt_qps[i] + 12, y[i] + h / 2, f"{takt_qps[i]:.1f}/s  ({ratio:.0f}x)", va="center", color=C_TAKT, fontweight="bold", fontsize=9.5)
    ax1.text(otp_qps[i] + 12, y[i] - h / 2, f"{otp_qps[i]:.1f}/s", va="center", color=C_MUTED, fontsize=9)
ax1.legend(loc="lower right", frameon=False, fontsize=8.5, labelcolor=C_TEXT)

# 2. Peak Serving RAM (MiB, lower is better)
ax2 = fig.add_subplot(gs[0, 1])
style_ax(ax2, "Peak Serving RAM (MiB RSS)", "Lower is better · measured via /proc/<pid>/status")
takt_ram = [tri["takt"]["peak_rss_mib"], nyc["takt"]["peak_rss_mib"]]
otp_ram = [tri["otp"]["peak_rss_mib"], nyc["otp"]["peak_rss_mib"]]
ax2.barh(y + h / 2, takt_ram, h, color=C_TAKT, zorder=3)
ax2.barh(y - h / 2, otp_ram, h, color=C_OTP, zorder=3)
ax2.set_yticks(y)
ax2.set_yticklabels(labels, color=C_TEXT, fontweight="bold")
ax2.set_xlim(0, max(otp_ram) * 1.26)
for i in range(2):
    ratio = otp_ram[i] / takt_ram[i]
    ax2.text(takt_ram[i] + 14, y[i] + h / 2, f"{takt_ram[i]:.1f} MiB  ({ratio:.0f}x less)", va="center", color=C_TAKT, fontweight="bold", fontsize=9.5)
    ax2.text(otp_ram[i] + 14, y[i] - h / 2, f"{otp_ram[i]:.0f} MiB", va="center", color=C_MUTED, fontsize=9)

# 3. p50 Query Latency (ms, lower is better)
ax3 = fig.add_subplot(gs[1, 0])
style_ax(ax3, "p50 HTTP Latency (ms)", "Lower is better · sequential keep-alive")
takt_p50 = [tri["takt"]["p50_ms"], nyc["takt"]["p50_ms"]]
otp_p50 = [tri["otp"]["p50_ms"], nyc["otp"]["p50_ms"]]
ax3.barh(y + h / 2, takt_p50, h, color=C_TAKT, zorder=3)
ax3.barh(y - h / 2, otp_p50, h, color=C_OTP, zorder=3)
ax3.set_yticks(y)
ax3.set_yticklabels(labels, color=C_TEXT, fontweight="bold")
ax3.set_xlim(0, max(otp_p50) * 1.28)
for i in range(2):
    ratio = otp_p50[i] / takt_p50[i]
    ax3.text(takt_p50[i] + 3, y[i] + h / 2, f"{takt_p50[i]:.2f} ms  ({ratio:.0f}x faster)", va="center", color=C_TAKT, fontweight="bold", fontsize=9.5)
    ax3.text(otp_p50[i] + 3, y[i] - h / 2, f"{otp_p50[i]:.1f} ms", va="center", color=C_MUTED, fontsize=9)

# 4. Cold Start Time (ms, log scale, lower is better)
ax4 = fig.add_subplot(gs[1, 1])
style_ax(ax4, "Cold Start to HTTP 200 (ms)", "Lower is better · log scale")
takt_cs = [tri["takt"]["cold_start_ms"], nyc["takt"]["cold_start_ms"]]
otp_cs = [tri["otp"]["cold_start_ms"], nyc["otp"]["cold_start_ms"]]
ax4.barh(y + h / 2, takt_cs, h, color=C_TAKT, zorder=3)
ax4.barh(y - h / 2, otp_cs, h, color=C_OTP, zorder=3)
ax4.set_xscale("log")
ax4.set_yticks(y)
ax4.set_yticklabels(labels, color=C_TEXT, fontweight="bold")
ax4.set_xlim(1, 50000)
for i in range(2):
    ratio = otp_cs[i] / takt_cs[i]
    ax4.text(takt_cs[i] * 1.35, y[i] + h / 2, f"{takt_cs[i]:.1f} ms ({ratio:.0f}x)", va="center", color=C_TAKT, fontweight="bold", fontsize=9.3)
    ax4.text(otp_cs[i] * 1.15, y[i] - h / 2, f"{otp_cs[i]/1000:.2f} s", va="center", color=C_MUTED, fontsize=9)

# Footer note
fig.text(
    0.05,
    0.032,
    "Boston MBTA (4.91M stop times): OTP 2.7.0 stalled >180s on 1.9 GiB RAM; takt builds in 5.26s (27.0 MiB mmap, 29.3 MiB RSS). Raw GTFS parity: 399/399 legs exact.",
    fontsize=8.8,
    color="#64748b",
)

out_path = ROOT / "bench/benchmark_card.png"
plt.savefig(out_path, facecolor=fig.get_facecolor(), dpi=180)
print("Wrote", out_path)
