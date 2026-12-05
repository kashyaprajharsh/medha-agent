"""The README's charts: Medha beside the leaderboard's highest-scoring harnesses on Terminal-Bench 2.1.

    python scoring/readme_charts.py <run> --answer-keys FILE --out DIR

Two charts, from the same numbers board_views.py prints: tasks solved, and
time per task, for the ten harnesses with the highest score.
"""
import argparse, html, math, os, sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
from board_views import decided_fails, medha, peer_trials, summary  # noqa: E402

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


def chart(name, title, subtitle, rows, fmt, limit, hero, theme):
    """rows: (harness, value) in display order; bars start at zero. hero: (value text, caption)."""
    t = THEMES[theme]
    right = WIDTH - PAD - 64
    plot = right - LEFT
    step = nice_step((limit or max(v for _, v in rows)) / 4)
    top = limit or step * math.ceil(max(v for _, v in rows) / step)
    x = lambda v: LEFT + plot * v / top
    bottom = TOP + ROW * len(rows)
    notes = ["DeepSeek-V4.1-Flash · reasoning effort high · 87 tasks × 3 attempts · "
             "scored by the Harness Leaderboard's rules"] + (["Medha's model ran on Sarvam's servers, the others' on "
                                                            "the leaderboard's providers."] if name == "time" else [])
    height = bottom + 64 + 18 * len(notes)
    out = [f'<svg xmlns="http://www.w3.org/2000/svg" width="{WIDTH}" height="{height}" viewBox="0 0 {WIDTH} {height}" '
           f'font-family="{FONT}" role="img" aria-label="{esc(title)}">',
           f'<defs><linearGradient id="gold-{name}" x1="0" x2="1" y1="0" y2="0">'
           f'<stop offset="0" stop-color="{t["gold"][0]}"/><stop offset="1" stop-color="{t["gold"][1]}"/>'
           '</linearGradient></defs>',
           f'<rect x="0.5" y="0.5" width="{WIDTH - 1}" height="{height - 1}" rx="16" fill="{t["bg"]}" '
           f'stroke="{t["edge"]}"/>',
           f'<text x="{PAD}" y="{PAD + 12}" font-size="11" font-weight="600" letter-spacing="1.4" '
           f'fill="{t["accent"]}">TERMINAL-BENCH 2.1</text>',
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


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("runs", nargs="+")
    parser.add_argument("--answer-keys", required=True)
    parser.add_argument("--out", required=True)
    args = parser.parse_args()
    trials = peer_trials()
    trials[ME] = medha(args.runs, decided_fails(args.answer_keys))
    s = {h: summary(ts) for h, ts in trials.items()}
    best = sorted(s, key=lambda h: -s[h]["score"])[:SHOWN]
    charts = {
        "score": ("Tasks solved", f"The {SHOWN} highest-scoring of 21 harnesses on the same model. Higher is better.",
                  [(h, 100 * s[h]["score"]) for h in best], lambda v: f"{v:.1f}%" if v % 1 else f"{v:.0f}%", 100),
        "time": ("Time per task", f"Average time per attempt, the same {SHOWN} harnesses. Lower is better.", sorted(((h, s[h]["agent_s"]) for h in best), key=lambda r: r[1]),
                 lambda v: f"{v:.0f} s", None),
    }
    by_score = sorted(s, key=lambda h: -s[h]["score"])
    by_time = sorted(s, key=lambda h: s[h]["agent_s"])
    heroes = {
        "score": (charts["score"][3](100 * s[ME]["score"]), "Highest score of {} harnesses".format(len(s)) if by_score[0] == ME
                  else f"#{by_score.index(ME) + 1} of {len(s)} harnesses"),
        "time": (charts["time"][3](s[ME]["agent_s"]), "Fastest of {} harnesses".format(len(s)) if by_time[0] == ME
                 else f"#{by_time.index(ME) + 1} fastest of {len(s)}"),
    }
    os.makedirs(args.out, exist_ok=True)
    for name, (title, subtitle, rows, fmt, limit) in charts.items():
        with open(os.path.join(args.out, f"{name}.svg"), "w") as f:
            f.write(chart(name, title, subtitle, rows, fmt, limit, heroes[name], "light"))


if __name__ == "__main__":
    main()
