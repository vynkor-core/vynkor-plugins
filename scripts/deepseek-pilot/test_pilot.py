import argparse
from decimal import Decimal
import json
from pathlib import Path
import sqlite3
import tempfile
import unittest
from unittest.mock import patch

import run
import usage


class PilotTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.path = Path(self.tmp.name) / "fixture.db"
        self.db = sqlite3.connect(self.path)
        self.addCleanup(self.db.close)
        self.db.executescript("""
            CREATE TABLE llm_attempts(request_id, request_group, attempt_number, started_at, goal_id,
              profile, model, purpose, status, fallback_reason, prompt_version, static_prefix_hash, tools_hash,
              latency_ms, http_attempts, input_tokens, cached_input_tokens, uncached_input_tokens,
              output_tokens, reasoning_tokens, cost_usd, provider);
        """)

    def add(self, request_id, group, attempt, when, hit, miss, reason=None, price=0.001, status="completed"):
        self.db.execute("INSERT INTO llm_attempts VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
            (request_id, group, attempt, when, "g1", run.PROFILE, "deepseek-flash", "pilot_goal_step",
             status, reason, "pilot-fixture-v1", "a" * 64, "b" * 64, 100, 1, hit+miss, hit, miss,
             10, 0, price, "deepseek"))
        self.db.commit()

    def test_filters_do_not_renumber_steps_or_take_average_of_rates(self):
        self.add("one", "round1", 1, 1000, 0, 10)
        self.add("retry", "round1", 2, 2000, 10, 90, "primary_failed")
        self.add("two", "round2", 1, 3000, 90, 0)
        result = usage.report(argparse.Namespace(ai_db=self.path, agent_db=None, results=[],
             since=2000, until=None, model="deepseek-flash", profile=run.PROFILE, goal_id=None, purpose=None))
        self.assertAlmostEqual(result["weighted_cache_hit_rate"], 100/190)
        self.assertEqual(result["by_step"]["first"]["attempts"], 1)
        self.assertEqual(result["by_step"]["later"]["attempts"], 1)
        self.assertEqual(result["fallbacks"], 1)
        self.assertEqual(result["unique_tools_hashes"], 1)
        self.assertEqual(result["requests"], 2)
        self.assertEqual(result["completed_goals"], 0)

    def test_budget_and_spend_stop_conditions(self):
        fixtures = json.loads((run.HERE / "scenarios.json").read_text())
        self.assertLess(Decimal(run.plan(fixtures)["cold_peak_calculated_envelope_usd"]), run.HARD)
        self.add("one", "round1", 1, 1000, 0, 100)
        db = usage.connection(self.path)
        try:
            self.assertEqual(run.known_cost(db, "round1", 300)[1], Decimal(".000042"))
            with self.assertRaises(run.Stop):
                run.known_cost(db, "round1", 99)
            with self.assertRaises(run.Stop):
                run.known_cost(db, "missing", 300)
            self.add("unpriced", "round2", 1, 2000, 0, 100, price=None)
            with self.assertRaises(run.Stop):
                run.known_cost(db, "round2", 300)
        finally:
            db.close()

    def test_pilot_replays_two_turns_without_any_real_action(self):
        self.db.executescript("""
            CREATE TABLE agents(id, model_id, system_prompt);
            CREATE TABLE models(id, provider, base_url);
            INSERT INTO agents VALUES ('deepseek-flash-pilot', 'deepseek-flash', '');
            INSERT INTO models VALUES ('deepseek-flash', 'openai', 'https://api.deepseek.com');
        """)
        fixtures = json.loads((run.HERE / "scenarios.json").read_text())
        fixtures["cases"] = [{**fixtures["cases"][0], "compare": False}]
        seen = []
        def fake_command(argv, **_):
            self.assertEqual(argv[1:3], ["call", "chat_completion"])
            params = json.loads(argv[3])
            seen.append(params)
            self.assertEqual(params["max_retries"], 0)
            self.add("request-" + str(len(seen)), params["request_group"], 1, len(seen), 0, 100)
            reply = ({"content": "", "tool_calls": [{"id": "safe-1", "name": "calendar_list", "arguments_json": "{}"}],
                      "stop_reason": "tool_calls"} if len(seen) == 1 else {"content": "Всего 2 события.", "stop_reason": "stop"})
            return argparse.Namespace(returncode=0, stdout=json.dumps(reply))
        args = argparse.Namespace(ai_db=self.path, report=Path(self.tmp.name)/"report.json", vyn="mock")
        with patch("run.subprocess.run", side_effect=fake_command):
            run.run(fixtures, {"calendar-1": ["calendar_list"]}, args)
        self.assertEqual(len(seen), 2)
        self.assertEqual(seen[0]["messages"], seen[1]["messages"][:2])
        self.assertEqual(seen[1]["messages"][-1]["tool_call_id"], "safe-1")
        self.assertEqual(json.loads(args.report.read_text())["goals"][0]["status"], "completed")
        self.assertEqual((self.path.parent/".deepseek-pilot.lock").read_text(), "")


if __name__ == "__main__":
    unittest.main()
