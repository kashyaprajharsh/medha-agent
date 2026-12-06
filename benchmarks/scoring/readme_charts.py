"""The README's charts: Medha beside the leaderboard's highest-scoring harnesses, as its main table ranks them.

    python scoring/readme_charts.py --tb21 <run> --tb21-keys FILE --deepswe <run> [<rerun>] --deepswe-keys FILE --out DIR

From the numbers board_views.py prints: the score and the time per trial of the ten highest-scoring harnesses, for
the main table (score.svg, time.svg: the macro score over both benchmarks) and for each benchmark alone
(tb21-*.svg, deepswe-*.svg).
"""
import argparse, html, math, os, sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
from board_views import NAMES, decided_fails, leaderboard  # noqa: E402

ME, SHOWN = "Medha", 10
# Each chart is a light card with its own background, so it reads on a page of either colour.
THEMES = {
    "light": {"bg": "#ffffff", "edge": "#e4e7eb", "ink": "#111827", "muted": "#4b5563", "faint": "#8b95a1",
              "track": "#f3f4f6", "bar": "#c9ced6", "rule": "#eceef1", "gold": ("#a2692a", "#d29a45"),
              "accent": "#9a6324"},
}
FONT = "Inter, -apple-system, BlinkMacSystemFont, Segoe UI, Helvetica, Arial, sans-serif"
WIDTH, PAD, LEFT, ROW, BAR, TOP = 860, 32, 172, 34, 20, 132
NUM = 'style="font-variant-numeric: tabular-nums"'


def esc(text):
    return html.escape(str(text))


def nice_step(raw):
    power = 10 ** math.floor(math.log10(raw))
    return next(m * power for m in (1, 2, 2.5, 5, 10) if m * power >= raw)


def bar(x, y, w, h, fill, r=4):
    """A bar anchored at x, its far end rounded."""
    r = min(r, w / 2, h / 2)
    return (f'<path d="M{x:.1f},{y:.1f} H{x + w - r:.1f} A{r},{r} 0 0 1 {x + w:.1f},{y + r:.1f} '
            f'V{y + h - r:.1f} A{r},{r} 0 0 1 {x + w - r:.1f},{y + h:.1f} H{x:.1f} Z" fill="{fill}"/>')


def chart(name, label, title, subtitle, rows, fmt, limit, hero, notes, theme):
    """rows: (harness, value) in display order; bars start at zero. hero: (value text, caption)."""
    t = THEMES[theme]
    right = WIDTH - PAD - 64
    plot = right - LEFT
    step = nice_step((limit or max(v for _, v in rows)) / 4)
    top = limit or step * math.ceil(max(v for _, v in rows) / step)
    x = lambda v: LEFT + plot * v / top
    bottom = TOP + ROW * len(rows)
    height = bottom + 64 + 18 * len(notes)
    out = [f'<svg xmlns="http://www.w3.org/2000/svg" width="{WIDTH}" height="{height}" viewBox="0 0 {WIDTH} {height}" '
           f'font-family="{FONT}" role="img" aria-label="{esc(title)}">',
           f'<defs><linearGradient id="gold-{name}" x1="0" x2="1" y1="0" y2="0">'
           f'<stop offset="0" stop-color="{t["gold"][0]}"/><stop offset="1" stop-color="{t["gold"][1]}"/>'
           '</linearGradient></defs>',
           f'<rect x="0.5" y="0.5" width="{WIDTH - 1}" height="{height - 1}" rx="16" fill="{t["bg"]}" '
           f'stroke="{t["edge"]}"/>',
           f'<text x="{PAD}" y="{PAD + 12}" font-size="11" font-weight="600" letter-spacing="1.4" '
           f'fill="{t["accent"]}">{esc(label)}</text>',
           f'<text x="{PAD}" y="{PAD + 44}" font-size="26" font-weight="700" letter-spacing="-0.4" '
           f'fill="{t["ink"]}">{esc(title)}</text>',
           f'<text x="{PAD}" y="{PAD + 70}" font-size="14" fill="{t["muted"]}">{esc(subtitle)}</text>',
           f'<text x="{WIDTH - PAD}" y="{PAD + 44}" font-size="36" font-weight="700" letter-spacing="-0.8" '
           f'text-anchor="end" {NUM} fill="{t["ink"]}">{esc(hero[0])}</text>',
           f'<text x="{WIDTH - PAD}" y="{PAD + 70}" font-size="13" font-weight="600" text-anchor="end" '
           f'fill="{t["accent"]}">{esc(hero[1])}</text>']
    for i, (harness, value) in enumerate(rows):
        y, me = TOP + ROW * i, harness == ME
        w = max(x(value) - LEFT, 3)
        out.append(bar(LEFT, y, plot, BAR, t["track"]))
        out.append(bar(LEFT, y, w, BAR, f"url(#gold-{name})" if me else t["bar"]))
        out.append(f'<text x="{LEFT - 14}" y="{y + BAR / 2 + 5:.1f}" font-size="14" '
                   f'font-weight="{700 if me else 400}" text-anchor="end" '
                   f'fill="{t["ink"] if me else t["muted"]}">{esc(harness)}</text>')
        out.append(f'<text x="{right + 10}" y="{y + BAR / 2 + 5:.1f}" font-size="14" '
                   f'font-weight="{700 if me else 500}" {NUM} '
                   f'fill="{t["ink"] if me else t["muted"]}">{esc(fmt(value))}</text>')
    v = 0
    while v <= top + 1e-9:
        out.append(f'<text x="{x(v):.1f}" y="{bottom + 8}" font-size="11" text-anchor="middle" {NUM} '
                   f'fill="{t["faint"]}">{esc(fmt(v))}</text>')
        v += step
    out.append(f'<line x1="{PAD}" y1="{bottom + 30}" x2="{WIDTH - PAD}" y2="{bottom + 30}" stroke="{t["rule"]}"/>')
    for i, note in enumerate(notes):
        out.append(f'<text x="{PAD}" y="{bottom + 54 + 18 * i}" font-size="12" fill="{t["faint"]}">{esc(note)}</text>')
    out.append("</svg>")
    return "\n".join(out) + "\n"


def charts(prefix, label, setting, score_title, rows, score_key, out):
    """The score and time charts of one view: rows maps each harness to its score and its mean seconds per trial."""
    fmt_score = lambda v: f"{v:.1f}%" if v % 1 else f"{v:.0f}%"
    fmt_time = lambda v: f"{v:.1f} min" if v % 1 else f"{v:.0f} min"
    by_score = sorted(rows, key=lambda h: -rows[h][score_key])
    by_time = sorted(rows, key=lambda h: rows[h]["agent_s"])
    best = by_score[:SHOWN]
    common = [f"DeepSeek-V4.1-Flash · reasoning effort high · {setting}",
              "Medha: our own runs, scored by the Harness Leaderboard's rules. Others: the leaderboard's published trials."]
    views = {
        "score": (score_title, f"Top {SHOWN} of {len(rows)} harnesses on the same model. Higher is better.",
                  [(h, 100 * rows[h][score_key]) for h in best], fmt_score, 100,
                  (fmt_score(100 * rows[ME][score_key]), f"Highest of {len(rows)} harnesses" if by_score[0] == ME
                   else f"#{by_score.index(ME) + 1} of {len(rows)} harnesses"), common),
        "time": ("Time per trial", f"Average over every attempt, the same {SHOWN} harnesses. Lower is better.",
                 sorted(((h, rows[h]["agent_s"] / 60) for h in best), key=lambda r: r[1]), fmt_time, None,
                 (fmt_time(rows[ME]["agent_s"] / 60), f"Fastest of {len(rows)} harnesses" if by_time[0] == ME
                  else f"#{by_time.index(ME) + 1} fastest of {len(rows)}"),
                 common + ["Medha's model ran on Sarvam's servers, the others' on the leaderboard's providers."]),
    }
    for name, (title, subtitle, data, fmt, limit, hero, notes) in views.items():
        with open(os.path.join(out, f"{prefix}{name}.svg"), "w") as f:
            f.write(chart(f"{prefix}{name}", label, title, subtitle, data, fmt, limit, hero, notes, "light"))


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--tb21", nargs="+", required=True)
    parser.add_argument("--tb21-keys", required=True)
    parser.add_argument("--deepswe", nargs="+", required=True)
    parser.add_argument("--deepswe-keys", required=True)
    parser.add_argument("--out", required=True)
    args = parser.parse_args()
    rows, _ = leaderboard({"terminal-bench-2.1": (args.tb21, decided_fails(args.tb21_keys)),
                           "deep-swe": (args.deepswe, decided_fails(args.deepswe_keys))})
    rows[ME] = rows.pop("MEDHA")
    os.makedirs(args.out, exist_ok=True)
    n = {b: len(rows[ME]["tasks"][b]) for b in NAMES}
    charts("", "TERMINAL-BENCH 2.1 + DEEPSWE V1.1",
           f"{n['terminal-bench-2.1']} + {n['deep-swe']} tasks · 3 attempts each · each benchmark weighs the same",
           "Macro score", rows, "macro", args.out)
    for bench, prefix in (("terminal-bench-2.1", "tb21-"), ("deep-swe", "deepswe-")):
        alone = {h: {"score": r["rate"][bench], "agent_s": r["agent_s_by"][bench]} for h, r in rows.items()}
        charts(prefix, NAMES[bench].upper(), f"{n[bench]} tasks · 3 attempts each", "Tasks solved", alone, "score", args.out)


if __name__ == "__main__":
    main()
