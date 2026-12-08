#!/usr/bin/env python3
"""Summarize paired valuation errors from market-app logs on standard input."""
import re
import sys
from collections import defaultdict
from decimal import Decimal
from statistics import median

FIELDS = re.compile(
    r"\bcurrency=(\S+).*?\bfloor_error_pct=([0-9.]+).*?\bsales_error_pct=([0-9.]+)"
)
groups = defaultdict(list)
for line in sys.stdin:
    if "valuation comparison" not in line:
        continue
    if match := FIELDS.search(line):
        currency, floor, sales = match.groups()
        groups[currency].append((Decimal(floor), Decimal(sales)))

if not groups:
    print("No paired sales recorded in these logs.")
for currency, pairs in sorted(groups.items()):
    floors, sales = zip(*pairs)
    mark_wins = sum(mark < floor for floor, mark in pairs)
    floor_wins = sum(floor < mark for floor, mark in pairs)
    print(f"{currency} · {len(pairs)} matched sales")
    print(f"  Median absolute error: Gift Floor {median(floors):.2f}% · Sales mark {median(sales):.2f}%")
    print(f"  Closer estimate: Gift Floor {floor_wins} · Sales mark {mark_wins} · Ties {len(pairs) - floor_wins - mark_wins}")
