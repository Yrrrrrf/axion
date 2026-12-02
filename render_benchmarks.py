# /// script
# requires-python = ">=3.11"
# dependencies = [
#   "plotly>=5.24",
#   "kaleido>=0.2.1",
#   "pypdf>=5.0",
# ]
# ///
"""Render Axion v0.0.5 BENCHMARK.md results to standalone benchmarks.html and benchmarks.pdf."""

from __future__ import annotations

import io
from pathlib import Path

import plotly.graph_objects as go
from plotly.subplots import make_subplots

COLORS = {
    "pgsql": "#38bdf8",
    "sqlserver": "#fb923c",
    "sqlite": "#34d399",
    "prism-py": "#c084fc",
}
LABELS = {
    "pgsql": "PostgreSQL (axion-postgres)",
    "sqlserver": "SQL Server (axion-mssql)",
    "sqlite": "SQLite (axion-sqlite)",
    "prism-py": "prism-py (PG ref)",
}
BG_PAPER = "#0d1117"
BG_PLOT = "#161b22"
GRID_COLOR = "rgba(148, 163, 184, 0.15)"
TEXT_COLOR = "#e2e8f0"
SUBTEXT_COLOR = "#94a3b8"


def apply_theme(fig: go.Figure, title: str, subtitle: str = "", height: int = 560) -> go.Figure:
    full_title = (
        f"<b>{title}</b><br><span style='font-size:12px;color:{SUBTEXT_COLOR}'>{subtitle}</span>"
        if subtitle
        else f"<b>{title}</b>"
    )
    fig.update_layout(
        title=dict(text=full_title, x=0.02, xanchor="left", font=dict(size=18, color=TEXT_COLOR)),
        paper_bgcolor=BG_PAPER,
        plot_bgcolor=BG_PLOT,
        font=dict(family="Inter, JetBrains Mono, system-ui, sans-serif", color=TEXT_COLOR, size=12),
        width=1180,
        height=height,
        margin=dict(l=65, r=45, t=95, b=65),
        legend=dict(
            orientation="h",
            yanchor="bottom",
            y=1.02,
            xanchor="right",
            x=1.0,
            bgcolor="rgba(0,0,0,0)",
        ),
        hoverlabel=dict(bgcolor="#1e293b", bordercolor="#334155", font=dict(color=TEXT_COLOR)),
    )
    fig.update_xaxes(gridcolor=GRID_COLOR, zerolinecolor=GRID_COLOR)
    fig.update_yaxes(gridcolor=GRID_COLOR, zerolinecolor=GRID_COLOR)
    return fig


def build_figures() -> list[tuple[str, go.Figure]]:
    boot_ms = {"pgsql": 67, "sqlite": 89, "sqlserver": 1500, "prism-py": 1535}
    rss_mib = {
        "pgsql": (66.5, 76.2),
        "sqlserver": (57.6, 63.1),
        "sqlite": (80.2, 84.0),
        "prism-py": (119.1, 119.1),
    }
    static_rps = {
        "GET /health/ping": {"pgsql": 260593, "sqlserver": 248983, "sqlite": 249037, "prism-py": 6892},
        "GET /openapi.json": {"pgsql": 39264, "sqlserver": 52883, "sqlite": 49015, "prism-py": 417},
        "GET /dt/schemas": {"pgsql": 35363, "sqlserver": 63357, "sqlite": 52890, "prism-py": 30.5},
    }
    db_workloads = [
        "UUID PK Lookup<br>(course/{id})",
        "Reporting View<br>(9 rows)",
        "Projected Page<br>(144 rooms, 3 cols)",
        "Full Page<br>(144 rooms)",
        "Refresh Under Load<br>(clear-cache x2)",
        "Decimal Page<br>(123 courses)",
        "Expand Depth 1<br>(11 bldgs -> rooms)",
    ]
    db_rps = {
        "pgsql": [19319, 25503, 19809, 15679, 15648, 6496, 5567],
        "sqlserver": [19200, 14909, 8593, 8929, 8871, 6217, 2180],
        "sqlite": [86117, 46421, 3103, 3002, 3037, 2681, 4029],
    }
    db_latency = {
        "pgsql": [(0.82, 1.08), (0.62, 0.83), (0.80, 1.10), (1.00, 1.42), (1.00, 1.50), (2.39, 3.85), (2.81, 4.19)],
        "sqlserver": [(0.82, 1.56), (1.02, 2.29), (1.79, 3.69), (1.72, 3.45), (1.72, 3.57), (2.47, 5.14), (6.96, 15.52)],
        "sqlite": [(0.17, 0.46), (0.33, 0.56), (5.17, 7.10), (5.26, 7.87), (5.26, 7.00), (5.99, 7.80), (3.99, 5.04)],
    }

    figs: list[tuple[str, go.Figure]] = []

    # 1. Axion (PG) vs prism-py Speedup Multipliers
    speedups = list(
        reversed(
            [
                ("GET /dt/schemas", 35363 / 30.5, "35,363 vs 30.5 req/s"),
                ("GET /openapi.json", 39264 / 417, "39,264 vs 417 req/s"),
                ("GET /health/ping", 260593 / 6892, "260,593 vs 6,892 req/s"),
                ("Cold Boot + 40-Table Discovery", 1535 / 67, "67 ms vs 1,535 ms"),
                ("GET /academic/course (123 decimal rows)", 6496 / 322, "6,496 vs 322 req/s"),
                ("Resident Memory Efficiency (RSS)", 119.1 / 66.5, "66.5 MiB vs 119.1 MiB"),
            ]
        )
    )
    f1 = go.Figure(
        go.Bar(
            y=[m[0] for m in speedups],
            x=[m[1] for m in speedups],
            orientation="h",
            marker=dict(color=[m[1] for m in speedups], colorscale=[[0.0, "#38bdf8"], [0.5, "#818cf8"], [1.0, "#f472b6"]]),
            text=[f"<b>{m[1]:,.1f}x</b> ({m[2]})" for m in speedups],
            textposition="outside",
        )
    )
    apply_theme(f1, "1. Axion v0.0.5 (PostgreSQL) vs. prism-py 0.1.0", "Log-scale speedup multiplier on the same 40-table / 20-view a_hub DB (C = 16)", 480)
    f1.update_xaxes(type="log", title="Multiplier (log scale, higher is better)", range=[0, 3.8])
    f1.update_yaxes(automargin=True)
    figs.append(("speedup", f1))

    # 2. Cross-DB Throughput
    f2 = go.Figure()
    for engine in ("pgsql", "sqlserver", "sqlite"):
        vals = db_rps[engine]
        f2.add_trace(
            go.Bar(
                name=LABELS[engine],
                x=db_workloads,
                y=vals,
                marker_color=COLORS[engine],
                text=[f"{v:,}" for v in vals],
                textposition="outside",
                textfont=dict(size=10),
            )
        )
    apply_theme(f2, "2. Cross-Database Throughput Across Live a_hub Workloads", "SQLite leads point/small-view reads (86k req/s); PostgreSQL RawJson + traverse_batch leads wide pages & expansions", 540)
    f2.update_layout(barmode="group", bargap=0.22, bargroupgap=0.08)
    f2.update_yaxes(title="Requests / sec (higher is better)", range=[0, 98000])
    figs.append(("throughput", f2))

    # 3. Latency Dumbbell (p50 -> p99)
    f3 = make_subplots(
        rows=1,
        cols=3,
        shared_yaxes=True,
        subplot_titles=["PostgreSQL (axion-postgres)", "SQL Server (axion-mssql)", "SQLite (axion-sqlite)"],
        horizontal_spacing=0.06,
    )
    clean_labels = [w.replace("<br>", " ") for w in db_workloads]
    for col_idx, engine in enumerate(("pgsql", "sqlserver", "sqlite"), start=1):
        p50s = [x[0] for x in db_latency[engine]]
        p99s = [x[1] for x in db_latency[engine]]
        color = COLORS[engine]
        for label, lo, hi in zip(clean_labels, p50s, p99s):
            f3.add_trace(go.Scatter(x=[lo, hi], y=[label, label], mode="lines", line=dict(color=color, width=3), showlegend=False), row=1, col=col_idx)
        f3.add_trace(
            go.Scatter(x=p50s, y=clean_labels, mode="markers", name="p50 (median)" if col_idx == 1 else None, showlegend=(col_idx == 1), marker=dict(color=color, size=10)),
            row=1,
            col=col_idx,
        )
        f3.add_trace(
            go.Scatter(
                x=p99s,
                y=clean_labels,
                mode="markers+text",
                name="p99 (tail)" if col_idx == 1 else None,
                showlegend=(col_idx == 1),
                marker=dict(color=BG_PLOT, size=10, symbol="diamond", line=dict(color=color, width=2.5)),
                text=[f" {hi:.2f}ms" for hi in p99s],
                textposition="middle right",
                textfont=dict(size=10, color=SUBTEXT_COLOR),
            ),
            row=1,
            col=col_idx,
        )
    apply_theme(f3, "3. Tail Latency Dumbbell: p50 (●) → p99 (◇) in Milliseconds", "Lower and tighter is better — PostgreSQL stays under 4.2 ms p99 across all workloads", 500)
    for col_idx in (1, 2, 3):
        f3.update_xaxes(title_text="ms (lower is better)", range=[0, 18.5], row=1, col=col_idx)
    f3.update_yaxes(autorange="reversed", row=1, col=1)
    figs.append(("latency", f3))

    # 4. Projection Pushdown
    engine_names = ["PostgreSQL", "SQL Server", "SQLite"]
    f4 = make_subplots(rows=1, cols=2, subplot_titles=["Wire Payload Size (KB — ~49.5% smaller)", "Throughput (req/s — PG +26.3% faster)"], horizontal_spacing=0.12)
    f4.add_trace(go.Bar(name="Full 144 rows", x=engine_names, y=[22.1, 21.7, 21.7], marker_color="#64748b", text=["22.1 KB", "21.7 KB", "21.7 KB"], textposition="outside"), row=1, col=1)
    f4.add_trace(go.Bar(name="3-col Projection", x=engine_names, y=[11.2, 10.8, 10.8], marker_color="#38bdf8", text=["11.2 KB", "10.8 KB", "10.8 KB"], textposition="outside"), row=1, col=1)
    f4.add_trace(go.Bar(name="Full 144 rows", x=engine_names, y=[15679, 8929, 3002], marker_color="#64748b", text=["15,679", "8,929", "3,002"], textposition="outside", showlegend=False), row=1, col=2)
    f4.add_trace(go.Bar(name="3-col Projection", x=engine_names, y=[19809, 8593, 3103], marker_color="#34d399", text=["19,809", "8,593", "3,103"], textposition="outside", showlegend=False), row=1, col=2)
    apply_theme(f4, "4. SQL Projection Pushdown: Bandwidth vs. Throughput", "GET /.../room?limit=144 vs. POST /.../room/$prism/query (id, name, capacity)", 470)
    f4.update_layout(barmode="group")
    f4.update_yaxes(title_text="Payload (KB)", range=[0, 27], row=1, col=1)
    f4.update_yaxes(title_text="req/s", range=[0, 23500], row=1, col=2)
    figs.append(("projection", f4))

    # 5. Cold Boot & RSS
    order = ["pgsql", "sqlite", "sqlserver", "prism-py"]
    x_labels = ["PostgreSQL<br>(Axion)", "SQLite<br>(Axion)", "SQL Server<br>(Axion)", "prism-py<br>(PG ref)"]
    f5 = make_subplots(rows=1, cols=2, subplot_titles=["Cold Boot + 40-Table Discovery (ms)", "Resident Memory: Post-Warmup vs. Peak RSS (MiB)"], horizontal_spacing=0.12)
    f5.add_trace(go.Bar(x=x_labels, y=[boot_ms[k] for k in order], marker_color=[COLORS[k] for k in order], text=[f"{boot_ms[k]:,} ms" for k in order], textposition="outside", showlegend=False), row=1, col=1)
    f5.add_trace(go.Bar(name="Post-warmup RSS", x=x_labels, y=[rss_mib[k][0] for k in order], marker_color="#38bdf8", text=[f"{rss_mib[k][0]:.1f} MiB" for k in order], textposition="outside"), row=1, col=2)
    f5.add_trace(go.Bar(name="Peak RSS", x=x_labels, y=[rss_mib[k][1] for k in order], marker_color="#818cf8", text=[f"{rss_mib[k][1]:.1f} MiB" for k in order], textposition="outside"), row=1, col=2)
    apply_theme(f5, "5. Startup Speed & Memory Efficiency", "Axion boots 22.9x faster on PostgreSQL (67 ms vs 1,535 ms) and uses 33–52% less RAM than prism-py", 470)
    f5.update_layout(barmode="group")
    f5.update_yaxes(title_text="Milliseconds", range=[0, 1800], row=1, col=1)
    f5.update_yaxes(title_text="MiB", range=[0, 140], row=1, col=2)
    figs.append(("boot_rss", f5))

    # 6. Static Zero-Copy Ceiling & Atomic Refresh
    f6 = make_subplots(rows=1, cols=2, subplot_titles=["Static Zero-Copy Endpoints (req/s, log scale)", "Refresh Under Traffic: Baseline vs. clear-cache x2 p99 (0 errs)"], horizontal_spacing=0.12)
    static_eps = list(static_rps.keys())
    for engine in ("pgsql", "sqlserver", "sqlite", "prism-py"):
        vals = [static_rps[ep][engine] for ep in static_eps]
        f6.add_trace(go.Bar(name=LABELS[engine], x=static_eps, y=vals, marker_color=COLORS[engine], text=[f"{v:,.0f}" if v >= 100 else f"{v:.1f}" for v in vals], textposition="outside", textfont=dict(size=9)), row=1, col=1)
    f6.add_trace(go.Bar(name="Baseline p99 (ms)", x=engine_names, y=[1.42, 3.45, 7.87], marker_color="#64748b", text=["1.42 ms", "3.45 ms", "7.87 ms"], textposition="outside"), row=1, col=2)
    f6.add_trace(go.Bar(name="During clear-cache x2 p99 (ms)", x=engine_names, y=[1.50, 3.57, 7.00], marker_color="#f472b6", text=["1.50 ms (0 errs)", "3.57 ms (0 errs)", "7.00 ms (0 errs)"], textposition="outside"), row=1, col=2)
    apply_theme(f6, "6. HTTP Runtime Ceiling & Zero-Downtime Atomic Schema Refresh", "Pre-serialized Bytes hit 260k req/s; arc-swap handles live schema reloads with 0 dropped requests", 480)
    f6.update_layout(barmode="group")
    f6.update_yaxes(type="log", title_text="req/s (log scale)", range=[1, 6], row=1, col=1)
    f6.update_yaxes(title_text="p99 Latency (ms)", range=[0, 9.5], row=1, col=2)
    figs.append(("static_refresh", f6))

    return figs


def main() -> None:
    out_dir = Path(__file__).resolve().parent
    figs = build_figures()

    # 1. Always write standalone dark-mode HTML dashboard
    html_parts = [
        f"""<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <title>Axion v0.0.5 — Cross-Database Benchmarks</title>
  <style>
    body {{ background: {BG_PAPER}; color: {TEXT_COLOR}; font-family: Inter, system-ui, sans-serif; margin: 0; padding: 28px; }}
    .wrap {{ max-width: 1220px; margin: 0 auto; }}
    h1 {{ margin: 0 0 6px; font-size: 26px; }}
    p.sub {{ color: {SUBTEXT_COLOR}; margin: 0 0 28px; font-size: 14px; }}
    .card {{ background: {BG_PAPER}; border: 1px solid #30363d; border-radius: 12px; padding: 12px; margin-bottom: 24px; page-break-inside: avoid; }}
  </style>
</head>
<body>
  <div class="wrap">
    <h1>Axion v0.0.5 — Cross-Database Benchmark Report</h1>
    <p class="sub">C = 16 · --release · commit 83e1276 · 40-table / 20-view a_hub database · PostgreSQL vs. SQL Server vs. SQLite vs. prism-py</p>
"""
    ]
    for idx, (_, fig) in enumerate(figs):
        snippet = fig.to_html(full_html=False, include_plotlyjs="cdn" if idx == 0 else False)
        html_parts.append(f'    <div class="card">{snippet}</div>\n')
    html_parts.append("  </div>\n</body>\n</html>\n")

    html_path = out_dir / "benchmarks.html"
    html_path.write_text("".join(html_parts), encoding="utf-8")
    print(f"Wrote {html_path}")

    # 2. Export vector PDF pages via Kaleido + merge with pypdf
    pdf_path = out_dir / "benchmarks.pdf"
    try:
        from pypdf import PdfWriter

        writer = PdfWriter()
        for name, fig in figs:
            raw_pdf = fig.to_image(format="pdf", width=1180, height=fig.layout.height or 520, scale=2)
            writer.append(io.BytesIO(raw_pdf))
            print(f"  rendered PDF page: {name}")
        with pdf_path.open("wb") as f:
            writer.write(f)
        print(f"Wrote {pdf_path}")
    except Exception as exc:
        print(f"PDF export via kaleido skipped ({exc}).")
        print(f"Open {html_path} in your browser and press Ctrl+P -> Save as PDF.")


if __name__ == "__main__":
    main()
