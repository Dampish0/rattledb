#!/usr/bin/env python3
"""Draws the README's banner and charts into docs/assets, light and dark: python3 tools/charts.py

Every number is copied from docs/performance.md or docs/compat.md. Change it there first, then here.
Needs only Python's standard library."""
import base64
import math
import os

OUT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "docs", "assets")
FONT = "-apple-system,BlinkMacSystemFont,'Segoe UI','Noto Sans',Helvetica,Arial,sans-serif"
THEMES = {
    "light": dict(ink="#1f2328", soft="#59636e", line="#d1d9e0", rattle="#0a9c8d", pg="#8a96a3", rust="#c3cad1", col="#e3a008", glow="#0a9c8d"),
    "dark": dict(ink="#f0f6fc", soft="#9198a1", line="#2b323b", rattle="#2ee6d0", pg="#7d8794", rust="#4a535e", col="#d9a441", glow="#2ee6d0"),
}
NAMES = ["PostgreSQL 17", "pgrust 0.4", "rattleDB"]


def text(x, y, s, size, fill, weight=400, anchor="start", extra=""):
    s = str(s).replace("&", "&amp;").replace("<", "&lt;")
    return f'<text x="{x:.1f}" y="{y:.1f}" font-size="{size}" fill="{fill}" font-weight="{weight}" text-anchor="{anchor}" {extra}>{s}</text>'


def bar(x, y, w, h, fill, r=3):
    return f'<rect x="{x:.1f}" y="{y:.1f}" width="{max(w, 1.5):.1f}" height="{max(h, 1.5):.1f}" rx="{r}" fill="{fill}"/>'


def rule(x1, y1, x2, y2, color, extra=""):
    return f'<line x1="{x1:.1f}" y1="{y1:.1f}" x2="{x2:.1f}" y2="{y2:.1f}" stroke="{color}" {extra}/>'


def svg(name, w, h, title, body):
    with open(os.path.join(OUT, name), "w", encoding="utf-8", newline="\n") as f:
        f.write(f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {w} {h}" width="{w}" height="{h}" role="img" font-family="{FONT}">\n'
                f"<title>{title}</title>\n" + "\n".join(body) + "\n</svg>\n")


def legend(c, x, y, names, colors):
    out = []
    for n, k in zip(names, colors):
        out += [bar(x, y - 12, 14, 14, k), text(x + 21, y, n, 16, c["ink"] if n == "rattleDB" else c["soft"], 600 if n == "rattleDB" else 400)]
        x += 21 + len(n) * 8.6 + 26
    return out


def short(v):
    return f"{v / 1000:.0f}k" if v >= 10000 else f"{v / 1000:.1f}k" if v >= 1000 else f"{v:g}"


def banner():
    logo = base64.b64encode(open(os.path.join(OUT, "rattledb-logo.png"), "rb").read()).decode()
    stats = [("99.6×", "as fast as PostgreSQL", "15 analytic queries in memory"),
             ("9.4×", "the new connections", "per second, 16 clients"),
             ("2.1×", "the reads by key", "per second, 64 clients"),
             ("99.97%", "of ORM tests pass", "Django, Rails, Prisma, SQLAlchemy")]
    b = ['<defs><linearGradient id="g" x1="0" y1="0" x2="1" y2="1"><stop offset="0" stop-color="#0c1017"/><stop offset="1" stop-color="#111b26"/></linearGradient>'
         '<radialGradient id="r" cx="0.16" cy="0.3" r="0.55"><stop offset="0" stop-color="#2ee6d0" stop-opacity="0.20"/><stop offset="1" stop-color="#2ee6d0" stop-opacity="0"/></radialGradient></defs>',
         '<rect x="1" y="1" width="1278" height="478" rx="22" fill="url(#g)" stroke="#2b323b" stroke-width="2"/>',
         '<rect x="1" y="1" width="1278" height="478" rx="22" fill="url(#r)"/>',
         f'<image x="62" y="46" width="236" height="236" href="data:image/png;base64,{logo}"/>',
         '<text x="344" y="150" font-size="104" font-weight="700" fill="#f0f6fc" letter-spacing="-3">rattle<tspan fill="#2ee6d0">DB</tspan></text>',
         text(350, 206, "The PostgreSQL-compatible database, proved memory safe.", 31, "#d5dde6", 500),
         text(350, 250, "Written from scratch in Rattle. One static binary, no dependencies.", 25, "#9aa6b2"),
         rule(62, 318, 1218, 318, "#2b323b", 'stroke-width="2"')]
    for i, (big, what, how) in enumerate(stats):
        x = 62 + i * 296
        b += [text(x, 382, big, 54, "#2ee6d0", 700, extra='letter-spacing="-1"'), text(x, 416, what, 22, "#f0f6fc", 600), text(x, 444, how, 17, "#9aa6b2")]
    svg("banner.svg", 1280, 480, "rattleDB, the PostgreSQL-compatible database, proved memory safe", b)


def throughput(theme, c):
    colors = [c["pg"], c["rust"], c["rattle"]]
    clients = ["1 client", "16", "64", "256"]
    panels = [("Reads by primary key per second", 200000, 50000, [(19325, 17562, 36434), (92645, 56401, 190916), (91156, 114639, 187191), (60033, 89105, 169879)]),
              ("Transactions per second, synced to disk", 10000, 2500, [(256, 181, 194), (2609, 2795, 2714), (6067, 5768, 8578), (5165, 6192, 8854)])]
    b = legend(c, 0, 18, NAMES, colors)
    for i, (title, top, step, rows) in enumerate(panels):
        x0, x1, y0, y1 = i * 490, i * 490 + 470, 330, 100
        b.append(text(x0, 66, title, 19, c["ink"], 600))
        for v in range(0, top + 1, step):
            y = y0 - (y0 - y1) * v / top
            b.append(rule(x0 + 44, y, x1, y, c["line"]))
            b.append(text(x0 + 36, y + 5, "0" if v == 0 else f"{v / 1000:g}k", 14, c["soft"], anchor="end"))
        for k, row in enumerate(rows):
            x = x0 + 56 + k * 105
            for j, v in enumerate(row):
                h = (y0 - y1) * v / top
                b.append(bar(x + j * 30, y0 - h, 27, h, colors[j]))
                if j == 2:
                    b.append(text(x + j * 30 + 13.5, y0 - h - 7, short(v), 15, c["rattle"], 700, "middle"))
            b.append(text(x + 43, y0 + 24, clients[k], 15, c["soft"], anchor="middle"))
    svg(f"throughput-{theme}.svg", 960, 364, "Reads and transactions per second with 1, 16, 64 and 256 clients", b)


ANALYTIC = [("Median", 1853, 1085, 985, 40.2), ("Rows ranked per customer, first 3", 3475, 2235, 3031, 351), ("COUNT(DISTINCT)", 1137, 55.5, 37.2, 2.29),
            ("Join, grouped", 758, 73.7, 38.8, 10.5), ("Top 10 of 50,000 groups", 690, 154, 96.2, 5.74), ("Grouped by month", 475, 135, 92.9, 4.85),
            ("Group by, 40 values", 285, 51.8, 29.1, 3.06), ("Date range by day", 245, 28.0, 16.6, 4.10), ("Group by text, top 10", 242, 114, 5.10, 0.98),
            ("ORDER BY, LIMIT 20", 205, 29.2, 8.46, 2.59), ("Whole-table sum, average", 181, 26.0, 13.6, 0.47), ("Min, max, deviation", 155, 20.1, 6.84, 2.19),
            ("Filter on two columns", 153, 27.9, 1.00, 1.47), ("LIKE '%77%'", 129, 41.0, 1.12, 0.43), ("NOT EXISTS", 111, 20.4, 5.56, 2.12)]


def analytics(theme, c):
    names, colors = ["PostgreSQL 17", "pgrust 0.4", "pgrust, columnar", "rattleDB"], [c["pg"], c["rust"], c["col"], c["rattle"]]
    x0, x1, y = 270, 850, 74
    at = lambda v: x0 + (x1 - x0) * (math.log10(v) - math.log10(0.3)) / (math.log10(5000) - math.log10(0.3))
    end = y + len(ANALYTIC) * 29
    b = legend(c, 0, 18, names, colors)
    for v, l in (1, "1 ms"), (10, "10 ms"), (100, "100 ms"), (1000, "1 s"):
        b += [rule(at(v), y - 14, at(v), end - 8, c["line"]), text(at(v), end + 14, l, 15, c["soft"], anchor="middle")]
    b.append(text(x0, y - 24, "Time for each query, logarithmic: further left is faster", 14, c["soft"]))
    b.append(text(960, y - 24, "vs PostgreSQL", 14, c["soft"], anchor="end"))
    for i, (q, *v) in enumerate(sorted(ANALYTIC, key=lambda a: a[4] / a[1])):
        yy = y + i * 29 + 4
        b += [text(0, yy + 5, q, 16, c["ink"]), rule(at(v[3]), yy, at(v[0]), yy, c["glow"], 'stroke-width="5" stroke-opacity="0.18" stroke-linecap="round"')]
        for j in range(4):
            b.append(f'<circle cx="{at(v[j]):.1f}" cy="{yy}" r="{8 if j == 3 else 6}" fill="{colors[j]}"/>')
        times = v[0] / v[3]
        b.append(text(960, yy + 6, f"{times:.0f}×", 17, c["rattle"], 700, "end"))
    svg(f"analytics-{theme}.svg", 960, end + 24, "Time of 15 analytic queries over 4,000,000 rows, logarithmic scale", b)


def everyday(theme, c):
    colors = [c["pg"], c["rust"], c["rattle"]]
    panels = [("New connections per second", "more is better", [1247, 2287, 11684], ["1,247", "2,287", "11,684"]),
              ("p99 of a transaction", "64 clients, less is better", [46.5, 43.7, 14.8], ["41–52 ms", "43–45 ms", "12–18 ms"]),
              ("UPDATE of 1,000,000 rows", "less is better", [8.65, 8.74, 1.43], ["8.7 s", "8.7 s", "1.4 s"]),
              ("CREATE INDEX, 5,000,000 rows", "less is better", [1380, 1169, 483], ["1.4 s", "1.2 s", "0.5 s"]),
              ("COPY of 5,000,000 rows in", "less is better", [11.2, 10.4, 4.6], ["11.2 s", "10.4 s", "4.6 s"]),
              ("Ready again after a crash", "less is better", [5.95, 6.2, 2.75], ["5.2–6.7 s", "6.1–6.3 s", "2.7–2.8 s"])]
    b = legend(c, 0, 18, NAMES, colors)
    for i, (title, note, v, labels) in enumerate(panels):
        x, y = (i % 3) * 330, 66 + (i // 3) * 156
        b += [text(x, y, title, 17, c["ink"], 600), text(x, y + 20, note, 14, c["soft"])]
        for j in range(3):
            w = 205 * v[j] / max(v)
            yy = y + 34 + j * 28
            b += [bar(x, yy, w, 20, colors[j]), text(x + w + 8, yy + 15.5, labels[j], 15, c["rattle"] if j == 2 else c["soft"], 700 if j == 2 else 400)]
    svg(f"everyday-{theme}.svg", 960, 342, "Connections, latency, updates, index builds, loads and crash recovery", b)


if __name__ == "__main__":
    banner()
    for theme, c in THEMES.items():
        throughput(theme, c)
        analytics(theme, c)
        everyday(theme, c)
