# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only

"""bench/method.py's statistics and bookkeeping (PLAN.md §M14.31 P1):
python3 bench/test_method.py."""

import itertools
import os
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import method  # noqa: E402


class Statistics(unittest.TestCase):
    def test_median_and_cv(self):
        self.assertEqual(method.median([3, 1, 2]), 2)
        self.assertEqual(method.median([4, 1, 2, 3]), 2.5)
        self.assertEqual(method.cv([5, 5, 5]), 0)
        self.assertAlmostEqual(method.cv([9, 10, 11]), 0.1)

    def test_the_interval_holds_the_median_and_is_seeded(self):
        xs = [10.0, 10.4, 9.8, 10.1, 30.0, 10.2, 9.9]
        lo, hi = method.bootstrap_ci(xs)
        self.assertLessEqual(lo, method.median(xs))
        self.assertGreaterEqual(hi, method.median(xs))
        self.assertLess(hi, 30.0, "an outlier does not stretch the median's interval to itself")
        self.assertEqual(method.bootstrap_ci(xs), (lo, hi))

    def test_disjoint_intervals_alone_are_a_difference(self):
        a = method.Sample("q", "a", [10, 10.1, 9.9, 10, 10.2])
        b = method.Sample("q", "b", [10.1, 10, 10.3, 9.8, 10])
        c = method.Sample("q", "c", [20, 20.2, 19.9, 20.1, 20])
        self.assertFalse(method.disjoint(a, b))
        self.assertTrue(method.disjoint(a, c))

    def test_a_difference_within_the_noise_is_not_claimed(self):
        # Intervals apart but medians 5 % apart: within NOISE, not a
        # difference (two sessions differ this much); 20 % apart is one.
        a = method.Sample("q", "a", [10, 10.01, 9.99, 10, 10.02])
        b = method.Sample("q", "b", [10.5, 10.51, 10.49, 10.5, 10.52])
        c = method.Sample("q", "c", [12, 12.01, 11.99, 12, 12.02])
        self.assertTrue(method.disjoint(a, b))
        self.assertFalse(method.differ(a, b))
        self.assertTrue(method.differ(a, c))

    def test_other_work_is_measured_without_the_measurement(self):
        seen = method.background()
        self.assertIsNotNone(seen)
        self.assertGreaterEqual(seen, 0)


class Running(unittest.TestCase):
    def test_a_noisy_measurement_is_run_again_then_flagged(self):
        noisy = itertools.cycle([1, 10])
        s = method.repeat(lambda: next(noisy), "q", "x", runs=5, retries=2)
        self.assertTrue(s.flagged)
        self.assertEqual(s.attempts, 3)
        steady = method.repeat(lambda: 5.0, "q", "x")
        self.assertFalse(steady.flagged)
        self.assertEqual((steady.attempts, len(steady.times)), (1, 5))

    def test_systems_interleaved(self):
        order = []
        out = method.interleave({"a": lambda: order.append("a") or 1.0,
                                 "b": lambda: order.append("b") or 2.0}, "q", runs=3)
        self.assertEqual(order, ["a", "b", "b", "a", "a", "b"], "counterbalanced")
        self.assertEqual(out["b"].median, 2.0)

    def test_a_wrong_answer_is_refused(self):
        method.check("q", [["1.000"]], [["1"]], normalize=lambda c: float(c))
        with self.assertRaises(AssertionError):
            method.check("q", [["2"]], [["1"]])

    def test_a_scripts_own_numbers_gathered_run_by_run(self):
        emit = ("import sys; sys.path.insert(0, 'bench'); import method; "
                "method.emit('build', [3.0, 3.1]); method.emit('recall', 0.97, unit='recall', phase='cold'); "
                "method.emit_system('nucleus', {'version': 'x'}); print('chatter')")
        samples, systems = method.run_commands({"nucleus": [sys.executable, "-c", emit]}, runs=3, echo=False)
        by = {(s.name, s.phase): s for s in samples}
        self.assertEqual(len(by[("build", "warm")].times), 6)
        self.assertEqual(by[("recall", "cold")].times, [0.97] * 3)
        self.assertEqual(systems, {"nucleus": {"version": "x"}})
        self.assertIn("build, ms", method.table(samples))

    def test_a_noisy_command_runs_again_unless_its_attempt_was_long(self):
        # Spreads by far: 1, 10, 1, 10, …
        emit = ("import sys, os; sys.path.insert(0, 'bench'); import method; "
                "p = os.environ['NOISE']; n = int(open(p).read() or 0) if os.path.exists(p) else 0; "
                "open(p, 'w').write(str(n + 1)); method.emit('q', [1.0 if n % 2 else 10.0])")
        for budget, attempts in ((1e9, 3), (0, 1)):
            with tempfile.TemporaryDirectory() as d:
                os.environ["NOISE"] = os.path.join(d, "n")
                calls = []
                samples, _ = method.run_commands({"nucleus": [sys.executable, "-c", emit]}, runs=2,
                                                 retries=2, echo=False, budget=budget,
                                                 saved=lambda s, _: calls.append(len(s[0].times)))
            del os.environ["NOISE"]
            self.assertEqual(samples[0].attempts, attempts, f"budget {budget}")
            self.assertTrue(samples[0].flagged)
            self.assertEqual(calls, [2 * (i + 1) for i in range(attempts)], "saved after each attempt")


class Results(unittest.TestCase):
    def test_written_read_shown_and_reproduced(self):
        env = method.environment(systems={"nucleus": {"version": "test"}}, where=".")
        self.assertIn("cpu", env["machine"])
        self.assertTrue(env["nucleus"]["commit"])
        a = [method.Sample("scan", "nucleus", [10, 11, 10.5, 10.2, 10.8]),
             method.Sample("scan", "postgresql", [20, 21, 20.5, 20.2, 20.8])]
        b = [method.Sample("scan", "nucleus", [10.4, 10.9, 10.1, 10.6, 10.3]),
             method.Sample("scan", "postgresql", [30, 31, 30.5, 30.2, 30.8])]
        with tempfile.TemporaryDirectory() as d:
            method.write(os.path.join(d, "a.json"), "t", env, a, {"baseline": "postgresql"})
            method.write(os.path.join(d, "b.json"), "t", env, b)
            first, second = method.read(os.path.join(d, "a.json")), method.read(os.path.join(d, "b.json"))
        self.assertEqual(method.reproduce(first, second), [("scan", "warm", "postgresql")])
        t = method.table(first["samples"], baseline="postgresql")
        self.assertIn("| scan | 10.5 [", t)
        self.assertIn("0.51×", t)
        self.assertIn("ms", method.table(a))
        self.assertIn("logical CPUs", method.describe(env))

    def test_a_plan_kept_tells_whether_it_changed(self):
        import common
        explained = [["Hash Join (rows=40)"], ["  ->  Seq Scan on t (rows=12)"]]

        class System:
            explain = "EXPLAIN "

            def results(self, sql):
                assert sql.startswith("EXPLAIN SELECT"), sql
                return explained

        p = common.plan_of(System(), "SELECT 1;")
        self.assertEqual(p["plan"], "Hash Join\n  ->  Seq Scan on t")
        explained[0] = ["Hash Join (rows=55) or lookups up to 448 rows"]
        self.assertEqual(common.plan_of(System(), "SELECT 1")["plan"].split("\n")[0],
                         "Hash Join or lookups up to N rows")
        explained[0] = ["Hash Join (rows=55)"]  # another sample, the same plan
        self.assertEqual(common.plan_of(System(), "SELECT 1")["hash"], p["hash"])
        explained[0] = ["Nested Loop (rows=55)"]
        q = common.plan_of(System(), "SELECT 1")
        first, second = {"plans": {"pg": {"Q1": p}}}, {"plans": {"pg": {"Q1": q}}}
        self.assertTrue(method.plan_changed(first, second, "Q1", "pg"))
        self.assertFalse(method.plan_changed(first, first, "Q1", "pg"))
        self.assertIsNone(method.plan_changed(first, {}, "Q1", "pg"))


if __name__ == "__main__":
    unittest.main()
