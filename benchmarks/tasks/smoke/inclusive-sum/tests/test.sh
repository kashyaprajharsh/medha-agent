#!/bin/sh
mkdir -p /logs/verifier
if PYTHONPATH=/app python3 /tests/test_solver.py; then
    echo 1 > /logs/verifier/reward.txt
else
    echo 0 > /logs/verifier/reward.txt
fi
