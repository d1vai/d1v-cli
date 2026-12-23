"""Draws the README comparison charts as static SVG, in a light and a dark version.

    python3 bench/charts/make_charts.py            # writes docs/bench/*.svg

The numbers are the medians recorded in bench/RESULTS.md (2026-12-22, Apple M4,
24 GB). Update DATA after a new run, then re-run this script. One measure per panel,
lower is better everywhere, D1V in the accent colour and everything else neutral.
"""

from __future__ import annotations

from pathlib import Path
from xml.sax.saxutils import escape

ROOT = Path(__file__).resolve().parents[2]
OUT = ROOT / "docs" / "bench"

THEMES = {
    "light": {"surface": "#ffffff", "border": "#e7e7e7", "ink": "#191919", "muted": "#666666",
              "accent": "#257de0", "rest": "#c9ced6", "grid": "#eeeeee"},
    "dark": {"surface": "#0d1117", "border": "#30363d", "ink": "#efefef", "muted": "#9c9c9c",
             "accent": "#338ced", "rest": "#4a515b", "grid": "#21262d"},
}
FONT = "-apple-system, BlinkMacSystemFont, 'Segoe UI', Helvetica, Arial, sans-serif"

# (label, value, value text, is D1V)
AGENT_PANELS = [
    ("Agent overhead per question", "ms · model time not included (the test model replies at once)", [
        ("D1V (d1vd)", 20, "20 ms", True),
        ("Claude Code", 247, "247 ms", False),
        ("Codex", 698, "698 ms", False),
        ("pi", 733, "733 ms", False),
        ("OpenCode", 972, "972 ms", False),
        ("CodeBuddy", 2668, "2.7 s", False),
    ]),
    ("Peak memory", "MB, whole process tree", [
        ("D1V (d1vd)", 17, "17 MB", True),
        ("Codex", 134, "134 MB", False),
        ("Claude Code", 135, "135 MB", False),
        ("pi", 185, "185 MB", False),
        ("OpenCode", 439, "439 MB", False),
        ("CodeBuddy", 607, "607 MB", False),
    ]),
    ("Fixed cost of every request", "estimated tokens (bytes / 4) · tools offered", [
        ("pi", 1.4, "1.4k · 4 tools", False),
        ("D1V (d1vd)", 4.0, "4.0k · 11 tools", True),
        ("OpenCode", 5.2, "5.2k · 12 tools", False),
        ("Codex", 9.6, "9.6k · 10 tools", False),
        ("Claude Code", 12.7, "12.7k · 12 tools", False),
        ("CodeBuddy", 25.8, "25.8k · 23 tools", False),
    ]),
    ("Resume a 50,000-event session", "ms to the first request · other CLIs include start-up", [
        ("D1V (d1vd)", 174, "174 ms", True),
        ("Codex", 976, "976 ms", False),
        ("Claude Code", 1028, "1.0 s", False),
        ("pi", 1129, "1.1 s", False),
    ]),
]

APP_PANELS = [
    ("App download size", "MB on disk", [
        ("D1V", 26, "26 MB", True),
        ("OpenCode", 373, "373 MB", False),
        ("Claude", 736, "736 MB", False),
        ("WorkBuddy", 1030, "1.0 GB", False),
        ("ChatGPT", 1589, "1.6 GB", False),
    ]),
    ("Memory with one window open", "MB footprint, all processes · others: running snapshot", [
        ("OpenCode", 87, "87 MB · 2 proc", False),
        ("D1V", 109, "109 MB · 2 proc", True),
        ("ChatGPT", 1158, "1.2 GB · 18 proc", False),
        ("WorkBuddy", 1675, "1.7 GB · 12 proc", False),
        ("Claude", 1853, "1.9 GB · 20 proc", False),
    ]),
]

AGENT_NOTE = ("Apple M4, 24 GB, macOS 27.2 · 2026-12-22 · medians of 5 · d1vd 0.1.55, Claude Code "
              "2.1.353, Codex 0.167.0, pi 0.79.10, OpenCode 2.5.1, CodeBuddy 2.191.3 · "
              "agent overhead only, not answer quality · method: bench/RESULTS.md")
APP_NOTE = ("Apple M4, 24 GB, macOS 27.2 · 2026-12-22 · D1V 2.0.2 just launched; the other apps "
            "were already running, so their memory is a snapshot, not like-for-like · "
            "method: bench/RESULTS.md")

PANEL_W, LABEL_W, VALUE_W = 470, 104, 118
BAR_H, ROW_GAP = 18, 12
PAD = 24


def text(x, y, s, size, fill, weight=400, anchor="start"):
    return (f'<text x="{x:.1f}" y="{y:.1f}" font-size="{size}" font-weight="{weight}" '
            f'fill="{fill}" text-anchor="{anchor}">{escape(s)}</text>')


def bar(x, y, w, h, fill):
    """A bar anchored at the left baseline with a 4 px rounded data end."""
    w = max(w, 3)
    r = min(4, w / 2, h / 2)
    return (f'<path d="M{x:.1f},{y:.1f} H{x + w - r:.1f} Q{x + w:.1f},{y:.1f} {x + w:.1f},'
            f'{y + r:.1f} V{y + h - r:.1f} Q{x + w:.1f},{y + h:.1f} {x + w - r:.1f},{y + h:.1f} '
            f'H{x:.1f} Z" fill="{fill}"/>')


def panel(x0, y0, title, subtitle, rows, t):
    out = [text(x0, y0 + 16, title, 15, t["ink"], 600),
           text(x0, y0 + 34, subtitle, 11.5, t["muted"])]
    top = y0 + 52
    track = PANEL_W - LABEL_W - VALUE_W
    peak = max(value for _, value, _, _ in rows)
    out.append(f'<line x1="{x0 + LABEL_W}" y1="{top - 4}" x2="{x0 + LABEL_W}" '
               f'y2="{top + len(rows) * (BAR_H + ROW_GAP) - ROW_GAP + 4}" stroke="{t["grid"]}" '
               'stroke-width="1"/>')
    for index, (label, value, shown, ours) in enumerate(rows):
        y = top + index * (BAR_H + ROW_GAP)
        w = track * value / peak
        weight = 600 if ours else 400
        out.append(text(x0 + LABEL_W - 10, y + 13, label, 12.5, t["ink"], weight, "end"))
        out.append(f'<g><title>{escape(label)}: {escape(shown)}</title>'
                   + bar(x0 + LABEL_W, y, w, BAR_H, t["accent"] if ours else t["rest"]) + "</g>")
        out.append(text(x0 + LABEL_W + max(w, 3) + 8, y + 13, shown, 12, t["ink"], weight))
    height = 52 + len(rows) * (BAR_H + ROW_GAP) - ROW_GAP
    return out, height


def wrap(note, width_chars):
    words, lines, line = note.split(" "), [], ""
    for word in words:
        if len(line) + len(word) + 1 > width_chars:
            lines.append(line)
            line = word
        else:
            line = f"{line} {word}".strip()
    return lines + [line]


def chart(title, panels, note, t):
    cols = 2
    width = PAD * 2 + PANEL_W * cols + 40
    body, y, heights = [], PAD + 44, []
    for start in range(0, len(panels), cols):
        row_h = 0
        for col, (ptitle, subtitle, rows) in enumerate(panels[start:start + cols]):
            parts, h = panel(PAD + col * (PANEL_W + 40), y, ptitle, subtitle, rows, t)
            body += parts
            row_h = max(row_h, h)
        heights.append(row_h)
        y += row_h + 34
    note_lines = wrap(note, 150)
    for index, line in enumerate(note_lines):
        body.append(text(PAD, y + index * 16, line, 11, t["muted"]))
    height = y + len(note_lines) * 16 + PAD - 10
    head = [text(PAD, PAD + 18, title, 19, t["ink"], 700),
            text(width - PAD, PAD + 18, "lower is better", 12, t["muted"], 400, "end")]
    return (f'<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}" '
            f'viewBox="0 0 {width} {height}" font-family="{FONT}" role="img" '
            f'aria-label="{escape(title)}">'
            f'<rect x="0.5" y="0.5" width="{width - 1}" height="{height - 1}" rx="12" '
            f'fill="{t["surface"]}" stroke="{t["border"]}"/>'
            + "".join(head + body) + "</svg>\n")


def main() -> None:
    OUT.mkdir(parents=True, exist_ok=True)
    for mode, theme in THEMES.items():
        (OUT / f"agents-{mode}.svg").write_text(
            chart("D1V's Rust agent vs other coding agents", AGENT_PANELS, AGENT_NOTE, theme))
        (OUT / f"apps-{mode}.svg").write_text(
            chart("D1V for Mac vs other desktop AI apps", APP_PANELS, APP_NOTE, theme))
    print("wrote", ", ".join(sorted(p.name for p in OUT.glob("*.svg"))))


if __name__ == "__main__":
    main()
