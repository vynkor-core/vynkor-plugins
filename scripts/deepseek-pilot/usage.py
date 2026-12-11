#!/usr/bin/env python3
"""Read-only usage reporting. Outputs metadata and counters, never message text."""
import argparse
import datetime as dt
import json
import math
from pathlib import Path
import re
import sqlite3
from collections import defaultdict

DB = Path.home() / ".local/share/vyn"
STEPS = {"goal_step", "pilot_goal_step"}
TOKENS = ("input_tokens", "cached_input_tokens", "uncached_input_tokens", "output_tokens", "reasoning_tokens")


def connection(path):
    db = sqlite3.connect(Path(path).resolve().as_uri() + "?mode=ro", uri=True)
    db.row_factory = sqlite3.Row
    db.execute("PRAGMA query_only=ON")
    return db


def timestamp(text):
    value = dt.datetime.fromisoformat(text)
    if value.tzinfo is None:
        raise argparse.ArgumentTypeError("use ISO 8601 with timezone")
    return int(value.timestamp() * 1000)


def public_id(value):
    return value if value and re.fullmatch(r"[A-Za-z0-9_./:@-]{1,120}", value) else None


def digest(value):
    return value if value and re.fullmatch(r"[a-f0-9]{64}", value) else None


def aggregate(rows):
    pairs = [(r["cached_input_tokens"], r["uncached_input_tokens"]) for r in rows
             if r["cached_input_tokens"] is not None and r["uncached_input_tokens"] is not None]
    hits = sum(x for x, _ in pairs)
    total = hits + sum(y for _, y in pairs)
    costs = [r["cost_usd"] for r in rows if r["cost_usd"] is not None]
    times = sorted(r["latency_ms"] for r in rows if r["latency_ms"] is not None)
    return {
        "attempts": len(rows),
        "requests": len({r["request_group"] or r["request_id"] for r in rows}),
        **{key: sum(v) if (v := [r[key] for r in rows if r[key] is not None]) else None for key in TOKENS},
        "metric_coverage": {key: sum(r[key] is not None for r in rows) for key in TOKENS},
        "weighted_cache_hit_rate": hits / total if total else None,
        "cache_pair_coverage": len(pairs),
        "known_cost_usd": round(sum(costs), 10) if costs else None,
        "unpriced_attempts": len(rows) - len(costs),
        "fallbacks": sum(bool(r["fallback_reason"]) for r in rows),
        "errors": sum(r["status"] == "failed" for r in rows),
        "unfinished_or_cancelled": sum(r["status"] not in ("completed", "failed") for r in rows),
        "latency_ms": {"mean": sum(times) / len(times) if times else None, **{
            f"p{p}": times[math.ceil(len(times) * p / 100) - 1] if times else None for p in (50, 90, 95)
        }},
    }


def model_step(row, first):
    if row["purpose"] not in STEPS or not row["goal_id"]:
        return None
    return "first" if row["logical_order"] == first[row["goal_id"]] else "later"


def report(args):
    db = connection(args.ai_db)
    columns = {row["name"] for row in db.execute("PRAGMA table_info(llm_attempts)")}
    if not columns:
        raise SystemExit("llm_attempts отсутствует. Нужна миграция ai при запуске, исторических cache metrics нет.")
    if args.profile and "profile" not in columns:
        raise SystemExit("profile отсутствует в старой схеме llm_attempts.")
    profile = "profile" if "profile" in columns else "NULL AS profile"
    args_sql = []
    filters = ["1=1"]
    for column in ("model", "profile", "purpose", "goal_id"):
        if (value := getattr(args, column)) is not None:
            filters.append(f"{column} = ?")
            args_sql.append(value)
    for boundary, operator in (("since", ">="), ("until", "<")):
        if (value := getattr(args, boundary)) is not None:
            filters.append(f"started_at {operator} ?")
            args_sql.append(value)
    # Rank before filtering. A retry of step one is still step one even when
    # the primary attempt started before the selected time window.
    rows = list(db.execute(f"""
        WITH evidence AS (
            SELECT rowid AS seq, request_id, request_group, attempt_number, started_at, goal_id,
                   {profile}, model, purpose, status, fallback_reason,
                   prompt_version, static_prefix_hash, tools_hash, latency_ms, http_attempts,
                   input_tokens, cached_input_tokens, uncached_input_tokens, output_tokens,
                   reasoning_tokens, cost_usd
            FROM llm_attempts
        ),
        ordered AS (
            SELECT evidence.*, MIN(seq) OVER (PARTITION BY COALESCE(NULLIF(request_group, ''), request_id)) AS logical_order
            FROM evidence
        ),
        first_step AS (
            SELECT goal_id, MIN(logical_order) AS first_order FROM ordered
            WHERE purpose IN ('goal_step','pilot_goal_step') AND goal_id IS NOT NULL GROUP BY goal_id
        )
        SELECT ordered.*, first_order FROM ordered LEFT JOIN first_step USING(goal_id)
        WHERE {" AND ".join(filters)} ORDER BY seq
    """, args_sql))
    db.close()
    public_statuses = {}
    variants = {}
    unresolved = []
    for path in args.results:
        data = json.loads(Path(path).read_text())
        if (pending := public_id(data.get("pending_group"))):
            unresolved.append(pending)
        for goal in data["goals"]:
            public_statuses[goal["goal_id"]] = goal["status"]
            if goal.get("arm") in ("A", "B", "C"):
                variants[goal["goal_id"]] = goal["arm"]
    goals = defaultdict(list)
    tools = defaultdict(list)
    logical = defaultdict(list)
    first = {}
    for row in rows:
        logical[row["request_group"] or row["request_id"]].append(row)
        if row["goal_id"]:
            goals[row["goal_id"]].append(row)
            first[row["goal_id"]] = row["first_order"]
        if (h := digest(row["tools_hash"])):
            tools[h].append(row)
    if args.agent_db and goals:
        adb = connection(args.agent_db)
        for goal_id in goals.keys() - public_statuses.keys():
            row = adb.execute("SELECT json_extract(value, '$.status') FROM kv WHERE key=?", ("goal:" + goal_id,)).fetchone()
            if row:
                public_statuses[goal_id] = row[0]
        adb.close()

    per_goal = [{"goal_id": public_id(key),
                 "status": public_id(public_statuses.get(key)),
                 **aggregate(values)} for key, values in goals.items()]
    complete = [row for row in per_goal if row["status"] == "completed"]
    priced = [row for row in complete if row["unpriced_attempts"] == 0]
    mean = sum(row["known_cost_usd"] for row in priced) / len(priced) if priced and not unresolved else None

    def request(row, number):
        values = dict(row)
        values["request_number"] = number
        values["strategy"] = variants.get(row["goal_id"])
        hits = row["cached_input_tokens"]
        values["cache_observation"] = "unknown" if hits is None else ("hit" if hits else "zero_hits")
        values.pop("seq")
        values.pop("logical_order")
        values.pop("first_order")
        for key in ("request_id", "request_group", "goal_id", "profile", "model", "purpose", "status", "fallback_reason", "prompt_version"):
            values[key] = public_id(values[key])
        for key in ("static_prefix_hash", "tools_hash"):
            values[key] = digest(values[key])
        values["step"] = model_step(row, first)
        return values

    by_arm = {}
    for arm in sorted(set(variants.values())):
        arm_goals = [row for row in per_goal if variants.get(row["goal_id"]) == arm]
        arm_completed = [row for row in arm_goals if row["status"] == "completed"]
        # For success-normalized experiment cost, include failed goals too.
        measures = aggregate([r for r in rows if variants.get(r["goal_id"]) == arm])
        by_arm[arm] = {
            **measures,
            "goals": len(arm_goals),
            "completed_goals": len(arm_completed),
            "spent_per_success_usd": measures["known_cost_usd"] / len(arm_completed)
                if arm_completed and not unresolved and not measures["unpriced_attempts"] else None,
        }
    return {
        **aggregate(rows),
        "by_arm": by_arm,
        "unresolved_pilot_request_groups": unresolved,
        "completed_goals": len(complete),
        "goal_status_coverage": sum(key in public_statuses for key in goals),
        "completed_goals_with_all_selected_attempts_priced": len(priced),
        "mean_selected_cost_per_completed_goal_usd": mean,
        "selected_cost_per_1000_completed_goals_usd": mean * 1000 if mean is not None else None,
        "cost_scope": "Only filtered ledger rows. Unrecorded or filtered-out attempts are excluded.",
        "static_prefixes": sorted({(public_id(r["prompt_version"]) or "", h) for r in rows if (h := digest(r["static_prefix_hash"]))}),
        "unique_tools_hashes": len(tools),
        "by_tools_hash": {key: aggregate(value) for key, value in sorted(tools.items())},
        "by_step": {stage: aggregate([row for row in rows if model_step(row, first) == stage]) for stage in ("first", "later")},
        "goals": per_goal,
        "request_costs": [{"request_group": public_id(key), "goal_id": public_id(values[0]["goal_id"]),
                           "known_cost_usd": metrics["known_cost_usd"],
                           "unpriced_attempts": metrics["unpriced_attempts"]}
                          for key, values in logical.items() for metrics in (aggregate(values),)],
        "attempt_rows": [request(row, number) for number, row in enumerate(rows, 1)],
        "by_cache_observation": {
            label: aggregate([row for row in rows if predicate(row["cached_input_tokens"])])
            for label, predicate in (
                ("hit", lambda hits: hits is not None and hits > 0),
                ("zero_hits", lambda hits: hits == 0),
                ("unknown", lambda hits: hits is None),
            )
        },
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--ai-db", default=DB / "data/plugins/ai/ai.db")
    parser.add_argument("--agent-db", default=DB / "plugin-data/database/agent.db")
    parser.add_argument("--results", action="append", default=[], help="pilot result JSON containing status-only goals")
    parser.add_argument("--since", type=timestamp)
    parser.add_argument("--until", type=timestamp)
    for key in ("model", "profile", "purpose", "goal-id"):
        parser.add_argument("--" + key)
    print(json.dumps(report(parser.parse_args()), ensure_ascii=False, indent=2))


if __name__ == "__main__":
    main()
