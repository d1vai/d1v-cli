"""Draws the README architecture diagram as static SVG, light and dark.

    python3 scripts/diagrams/architecture.py      # writes docs/architecture-{light,dark}.svg

Boxes follow the crate table in docs/local-daemon/ARCHITECTURE.md. Edit BOXES when a
crate's job changes, then re-run.
"""

from __future__ import annotations

from pathlib import Path
from xml.sax.saxutils import escape

ROOT = Path(__file__).resolve().parents[2]
FONT = "-apple-system, BlinkMacSystemFont, 'Segoe UI', Helvetica, Arial, sans-serif"
MONO = "ui-monospace, SFMono-Regular, Menlo, monospace"

THEMES = {
    "light": {"surface": "#ffffff", "border": "#e7e7e7", "ink": "#191919", "muted": "#666666",
              "card": "#f6f8fa", "cardline": "#d8dee4", "accent": "#257de0",
              "accentbg": "#eef5fd", "accentline": "#9dc8f7", "arrow": "#8c959f"},
    "dark": {"surface": "#0d1117", "border": "#30363d", "ink": "#efefef", "muted": "#9c9c9c",
             "card": "#161b22", "cardline": "#30363d", "accent": "#338ced",
             "accentbg": "#0f1d2e", "accentline": "#1b64be", "arrow": "#6e7681"},
}

W = 1040


def text(x, y, s, size, fill, weight=400, anchor="start", family=FONT):
    return (f'<text x="{x:.1f}" y="{y:.1f}" font-size="{size}" font-weight="{weight}" '
            f'font-family="{family}" fill="{fill}" text-anchor="{anchor}">{escape(s)}</text>')


def card(x, y, w, h, title, lines, t, name=None, accent=False):
    fill, line = (t["accentbg"], t["accentline"]) if accent else (t["card"], t["cardline"])
    out = [f'<rect x="{x}" y="{y}" width="{w}" height="{h}" rx="10" fill="{fill}" '
           f'stroke="{line}"/>',
           text(x + 14, y + 24, title, 13.5, t["ink"], 600)]
    if name:
        out.append(text(x + w - 12, y + 24, name, 11, t["accent"], 500, "end", MONO))
    for index, value in enumerate(lines):
        out.append(text(x + 14, y + 44 + index * 17, value, 11.5, t["muted"]))
    return out


def arrow(x1, y1, x2, y2, t, label=None, both=True):
    out = [f'<line x1="{x1}" y1="{y1}" x2="{x2}" y2="{y2}" stroke="{t["arrow"]}" '
           f'stroke-width="1.5" marker-end="url(#a)"' + (' marker-start="url(#a)"' if both else "")
           + "/>"]
    if label:
        out.append(text(x1 + 8, (y1 + y2) / 2 + 4, label, 11, t["muted"]))
    return out


def diagram(t):
    parts = []
    pad = 24
    parts.append(text(pad, 42, "d1v-cli architecture", 19, t["ink"], 700))
    parts.append(text(W - pad, 42, "one Rust workspace · released in lockstep", 12, t["muted"],
                      400, "end"))

    # Clients.
    y = 66
    parts.append(text(pad, y + 4, "CLIENTS", 11, t["muted"], 600))
    clients = [
        ("D1V for Mac", ["SwiftUI app, ships d1vd", "inside its bundle"], None),
        ("d1v CLI", ["deploy, projects, workspaces", "d1v daemon runs d1vd"], "d1v-cli"),
        ("Your Chrome", ["MV3 extension + native", "messaging host"], "d1v-chrome"),
        ("Web and iPhone", ["watch and take over local", "sessions via the cloud relay"], None),
    ]
    cw, gap = (W - 2 * pad - 3 * 16) / 4, 16
    for index, (title, lines, name) in enumerate(clients):
        parts += card(pad + index * (cw + gap), y + 14, cw, 78, title, lines, t, name)

    # Socket arrow.
    parts += arrow(W / 2, y + 96, W / 2, y + 136, t,
                   "Unix socket · JSON-RPC 2.0 · numbered events, resumable after reconnect")

    # Daemon box.
    top = y + 140
    height = 334
    parts.append(f'<rect x="{pad}" y="{top}" width="{W - 2 * pad}" height="{height}" rx="14" '
                 f'fill="none" stroke="{t["accent"]}" stroke-width="1.5"/>')
    parts.append(text(pad + 16, top + 26, "d1vd · local daemon", 15, t["ink"], 700))
    parts.append(text(W - pad - 16, top + 26, "4 MB idle · 0% CPU · outlives the app", 12,
                      t["accent"], 600, "end"))
    inner_x, inner_w = pad + 16, W - 2 * pad - 32
    parts += card(inner_x, top + 40, inner_w, 62, "Server, hub and session runner",
                  ["hello handshake · approvals that fail closed · bounded event queues · "
                   "worktrees · model list · .env merge · external engines (Codex, Claude Code, ACP)"],
                  t, "d1v-daemon", accent=True)
    crates = [
        ("Agent loop", "d1v-agent", ["turn loop, compaction", "subagents as tasks",
                                     "session bus", "deferred tools via more_tools",
                                     "3 wire formats"]),
        ("Tools", "d1v-tools", ["read, edit, apply_patch", "search, shell", "permission engine",
                                "macOS Seatbelt sandbox", "file leases"]),
        ("Task supervisor", "d1v-tasks", ["the only parent of", "long-running processes",
                                          "every task has an origin", "output read by tail",
                                          "no orphans on stop"]),
        ("Store", "d1v-store", ["SQLite sessions + events", "log before effect",
                                "change journal for undo", "paged reads",
                                "crash → interrupted"]),
    ]
    cw = (inner_w - 3 * 14) / 4
    for index, (title, name, lines) in enumerate(crates):
        parts += card(inner_x + index * (cw + 14), top + 116, cw, 132, title, lines, t, name)
    parts += card(inner_x, top + 262, inner_w, 56, "Shared contracts",
                  ["d1v-core: traits the crates meet through (they never depend on each other) · "
                   "d1v-proto: wire types for sessions, events, tasks and methods"],
                  t, "d1v-core · d1v-proto")

    # Outside world.
    y2 = top + height + 44
    parts += arrow(W / 2, top + height + 4, W / 2, y2 - 4, t, None)
    parts.append(text(pad, y2 - 14, "OUTSIDE", 11, t["muted"], 600))
    outside = [
        ("Model providers", ["OpenAI Chat Completions, Responses,", "Anthropic Messages · keys in Keychain"], None),
        ("d1v.ai cloud", ["deploy previews, databases, env,", "payments · remote relay"], "d1v-api"),
        ("Your Mac", ["files and shell inside the sandbox,", "iOS Simulator, the user's Chrome"], None),
    ]
    cw = (W - 2 * pad - 2 * 16) / 3
    for index, (title, lines, name) in enumerate(outside):
        parts += card(pad + index * (cw + 16), y2, cw, 76, title, lines, t, name)

    total = y2 + 76 + pad
    defs = (f'<defs><marker id="a" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" '
            f'markerHeight="7" orient="auto-start-reverse"><path d="M0,0 L10,5 L0,10 z" '
            f'fill="{t["arrow"]}"/></marker></defs>')
    return (f'<svg xmlns="http://www.w3.org/2000/svg" width="{W}" height="{total}" '
            f'viewBox="0 0 {W} {total}" role="img" aria-label="d1v-cli architecture">{defs}'
            f'<rect x="0.5" y="0.5" width="{W - 1}" height="{total - 1}" rx="12" '
            f'fill="{t["surface"]}" stroke="{t["border"]}"/>' + "".join(parts) + "</svg>\n")


def main() -> None:
    out = ROOT / "docs"
    for mode, theme in THEMES.items():
        (out / f"architecture-{mode}.svg").write_text(diagram(theme))
    print("wrote docs/architecture-light.svg, docs/architecture-dark.svg")


if __name__ == "__main__":
    main()
