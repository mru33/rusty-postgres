from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

from perf_compare import bench_query, check_result, run_workload


class FakeConnection:
    def __init__(self, results):
        self.results = iter(results)

    def query(self, _sql):
        return next(self.results)


class PaddedWorkloadConnection:
    def query(self, sql):
        if sql.startswith(("DROP ", "CREATE ")):
            return [], [], "OK"
        if sql.startswith("INSERT INTO bench_groups"):
            return [], [], "INSERT 0 100"
        if sql.startswith("INSERT INTO bench_items"):
            if "'payload-1xxx'" not in sql:
                raise AssertionError("payload padding missing from insert")
            return [], [], "INSERT 0 2"
        if sql.startswith("SELECT id, v, payload"):
            return [], [["1", "7", "payload-1xxx"]], "SELECT 1"
        if sql.startswith(("SELECT count(*), sum(v)", "SELECT count(*), sum(i.v)")):
            return [], [["2", "21"]], "SELECT 1"
        if sql.startswith("UPDATE bench_items"):
            return [], [], "UPDATE 1"
        if sql.startswith("SELECT sum(v)"):
            return [], [["12"]], "SELECT 1"
        if sql.startswith("INSERT INTO bench_delete"):
            return [], [], "INSERT 0 2"
        if sql.startswith("DELETE FROM bench_delete"):
            return [], [], "DELETE 2"
        if sql == "SELECT count(*) FROM bench_delete":
            return [], [["0"]], "SELECT 1"
        raise AssertionError(f"unexpected query: {sql}")


class BenchmarkResultTests(unittest.TestCase):
    def test_check_result_rejects_wrong_rows_and_tags(self):
        check_result("SELECT 1", [["1"]], "SELECT 1", [["1"]], "SELECT 1")
        with self.assertRaisesRegex(RuntimeError, "unexpected result"):
            check_result("SELECT 1", [["2"]], "SELECT 1", [["1"]], "SELECT 1")
        with self.assertRaisesRegex(RuntimeError, "unexpected result"):
            check_result("SELECT 1", [["1"]], "SELECT 0", [["1"]], "SELECT 1")

    def test_bench_query_checks_each_iteration(self):
        conn = FakeConnection([
            (["count"], [["2"]], "SELECT 1"),
            (["count"], [["3"]], "SELECT 1"),
        ])
        with self.assertRaisesRegex(RuntimeError, "unexpected result"):
            bench_query(conn, "count", "SELECT count(*)", [["2"]], "SELECT 1",
                        iters=2, warmup=False)

    def test_workdir_parent_is_preserved_on_failure(self):
        with tempfile.TemporaryDirectory() as directory:
            parent = Path(directory) / "parent"
            parent.mkdir()
            sentinel = parent / "existing-file"
            sentinel.write_text("keep")
            result = subprocess.run(
                [sys.executable, str(Path(__file__).with_name("perf_compare.py")),
                 "--mode", "rusty", "--workdir", str(parent),
                 "--postgres", str(parent / "missing-postgres")],
                capture_output=True, text=True,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(sentinel.read_text(), "keep")
            self.assertEqual(list(parent.iterdir()), [sentinel])

    def test_nonpositive_workload_is_rejected(self):
        script = str(Path(__file__).with_name("perf_compare.py"))
        for option in ("--rows", "--point-selects"):
            with self.subTest(option=option):
                result = subprocess.run(
                    [sys.executable, script, option, "0"],
                    capture_output=True, text=True,
                )
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("must be positive", result.stderr)

    def test_padded_workload_checks_returned_payload(self):
        results = run_workload(PaddedWorkloadConnection(), 2, 1, payload_padding=3)
        self.assertEqual(len(results), 6)

    def test_negative_payload_padding_is_rejected(self):
        script = str(Path(__file__).with_name("perf_compare.py"))
        result = subprocess.run(
            [sys.executable, script, "--payload-padding", "-1"],
            capture_output=True, text=True,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("must be nonnegative", result.stderr)


if __name__ == "__main__":
    unittest.main()
