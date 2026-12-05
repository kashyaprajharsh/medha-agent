#!/bin/sh
set -eu
cat > /app/solver.py <<'PY'
def inclusive_sum(n):
    if n < 0:
        raise ValueError("n must be nonnegative")
    return n * (n + 1) // 2
PY
