"""Where the leaderboard publishes its trials, and the one price it costs every DeepSeek-V4.1-Flash trial at."""

BUCKET = "https://huggingface.co/buckets/harness-hub/harness-leaderboard/resolve/"
TRIALS = BUCKET + "results/trials.csv.gz"
# USD per M tokens: uncached input, cached input, output. The board prices every trial of the model at its
# cheapest admitted provider (hlb/config.py board_pricing); it reproduces the board's cost_usd column.
PRICE = (0.13, 0.002, 0.59)


def cost(inp, cached, out):
    return ((inp - cached) * PRICE[0] + cached * PRICE[1] + out * PRICE[2]) / 1e6
