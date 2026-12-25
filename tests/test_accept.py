"""Accepting swallowed errors: the `# hushed: ignore` comment and the baseline."""
import json
import os
import sys
import textwrap
import unittest

from support import Project, accepted, hidden, hushed

if sys.version_info < (3, 12):
    raise unittest.SkipTest("hushed needs Python 3.12+")

COMMENTS = """\
    def fail(kind=ValueError):
        raise kind("bad")

    def everything():
        try:
            fail()
        except Exception:  # hushed: ignore
            pass

    def named_type():
        try:
            fail(FileNotFoundError)
        except Exception:  # hushed: ignore[KeyError, OSError]
            pass

    def other_type():
        try:
            fail(TypeError)
        except Exception:  # hushed: ignore[KeyError, OSError]
            pass

    def dotted_after_noqa():
        try:
            fail(FileNotFoundError)
        except Exception:  # noqa: BLE001  # hushed: ignore[builtins.OSError]  (optional file)
            pass

    def several_lines():
        try:
            fail()
        except (
            KeyError, Exception,
        ):  # hushed: ignore
            pass

    def dropped():
        try:
            fail()
        finally:
            return "dropped"  # hushed: ignore

    def in_the_body():
        try:
            fail()
        except Exception:
            pass  # hushed: ignore

    def in_a_string():
        try:
            fail()
        except Exception: "# hushed: ignore"

    def misspelled():
        try:
            fail()
        except Exception:  # hushed: ignored
            pass

    for case in (everything, named_type, other_type, dotted_after_noqa, several_lines, dropped,
                 in_the_body, in_a_string, misspelled):
        case()
    """

JOB = """\
    from concurrent.futures import ThreadPoolExecutor

    def parse(row):
        try:
            return int(row)
        except Exception:
            return -1

    def fail():
        raise RuntimeError("lost")

    parse("x")
    with ThreadPoolExecutor(1) as pool:
        pool.submit(fail)
    """


class CommentTests(unittest.TestCase):
    def test_comment_on_the_line_the_report_names(self):
        with Project(app=COMMENTS) as p:
            proc = p.run("--all", "app.py")
            report = p.report()
        self.assertEqual(set(accepted(report)), {
            ("everything", "ValueError"), ("named_type", "FileNotFoundError"),
            ("dotted_after_noqa", "FileNotFoundError"), ("several_lines", "ValueError"), ("dropped", "ValueError")})
        self.assertEqual(set(accepted(report).values()), {"comment"})
        self.assertEqual(set(hidden(report)), {("other_type", "TypeError"), ("in_the_body", "ValueError"),
                                               ("in_a_string", "ValueError"), ("misspelled", "ValueError")})
        self.assertEqual(report["summary"], {"hidden_errors": 4, "returned_as_results": 0, "unclear": 0,
                                             "accepted": 5, "caught_on_purpose": 0})
        self.assertIn("Accepted: 5 errors", proc.stderr)
        self.assertIn("`except (KeyError, Exception)` silently ignored (# hushed: ignore)", proc.stderr)

    def test_accepted_errors_do_not_fail_the_run(self):
        with Project(app="try:\n    int('x')\nexcept Exception:  # hushed: ignore\n    pass\n") as p:
            proc = p.run("--fail-on-swallowed", "app.py")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("no new swallowed errors", proc.stderr)
        self.assertIn("+ 1 error was accepted by a comment or the baseline; show them with --all", proc.stderr)

    def test_analyze_leaves_accepted_blocks_out(self):
        with Project(app=COMMENTS) as p:
            hushed("analyze", "--json", "analysis.json", "app.py", cwd=p.path)
            handlers = json.loads(p.read("analysis.json"))["files"][0]["handlers"]
        hiding = {h["scope"]: h["accepts"] for h in handlers if h["hides_errors"]}
        self.assertEqual(hiding, {  # a comment that names types accepts only those, so the block can still hide others
            "named_type": ["KeyError", "OSError"], "other_type": ["KeyError", "OSError"],
            "dotted_after_noqa": ["OSError"], "in_the_body": [], "in_a_string": [], "misspelled": []})


class BaselineTests(unittest.TestCase):
    def test_accepts_what_it_lists_and_nothing_new(self):
        with Project(app=JOB) as p:
            first = p.run("--fail-on-swallowed", "--write-baseline", "known.json", "app.py")
            self.assertEqual(first.returncode, 0, first.stderr)  # what was just written is accepted
            self.assertIn("2 errors were swallowed", first.stderr)  # but still shown, so you see what you accept
            self.assertIn("hushed: wrote 2 errors to ", first.stderr)

            again = p.run("--fail-on-swallowed", "--baseline", "known.json", "app.py")
            self.assertEqual(again.returncode, 0, again.stderr)
            self.assertEqual(accepted(p.report()), {("parse", "ValueError"): "baseline",
                                                    ("_WorkItem.run", "RuntimeError"): "baseline"})

            # moved, with another message: still the same error. A new type at the same place: not.
            job = textwrap.dedent(JOB).replace('parse("x")', 'parse("y"); parse(None)').replace('"lost"', '"gone"')
            p.write("app.py", "# a new first line\n" + job)
            moved = p.run("--fail-on-swallowed", "--baseline", "known.json", "app.py")
            self.assertEqual(moved.returncode, 3, moved.stderr)
            self.assertEqual(hidden(p.report()), {("parse", "TypeError"): 1})
            self.assertEqual(len(accepted(p.report())), 2)

    def test_the_file_reads_the_same_on_every_system(self):
        with Project(app=JOB) as p:
            p.run("--write-baseline", "known.json", "app.py")
            known = json.loads(p.read("known.json"))
        self.assertEqual(known, {"tool": "hushed", "baseline": [
            {"caught": {"file": "app.py", "function": "parse"}, "raised": {"file": "app.py", "function": "parse"},
             "type": "ValueError"},
            {"caught": {"file": "concurrent/futures/thread.py", "function": "_WorkItem.run"},
             "raised": {"file": "app.py", "function": "fail"}, "type": "RuntimeError"}]})

    def test_a_baseline_that_cannot_be_read_stops_the_run(self):
        with Project(app="print('ran')\n") as p:
            p.write("other.json", '{"run": {}}')
            for name in ("missing.json", "other.json"):
                with self.subTest(name):
                    proc = p.run("--baseline", name, "app.py")
                    self.assertEqual((proc.returncode, proc.stdout), (2, ""), proc.stderr)
                    self.assertIn("write one with --write-baseline", proc.stderr)
            both = p.run("--baseline", "a.json", "--write-baseline", "b.json", "app.py")
            self.assertEqual((both.returncode, both.stdout), (2, ""))

    def test_files_are_relative_to_where_the_run_started(self):
        with Project(app="import os, tempfile\nos.chdir(tempfile.gettempdir())\n") as p:
            proc = p.run("--write-baseline", "known.json", "app.py")
            self.assertEqual(sorted(os.listdir(p.path)), ["app.py", "known.json", "report.json"], proc.stderr)

    def test_import_hushed(self):
        with Project(app="import hushed\ntry:\n    int('x')\nexcept Exception:\n    pass\n") as p:
            p.python("app.py", env={"HUSHED_WRITE_BASELINE": "known.json"})
            self.assertEqual(p.report()["summary"]["hidden_errors"], 1)
            p.python("app.py", env={"HUSHED_BASELINE": "known.json"})
            self.assertEqual(p.report()["summary"], {"hidden_errors": 0, "returned_as_results": 0, "unclear": 0,
                                                     "accepted": 1, "caught_on_purpose": 0})
            missing = p.python("app.py", env={"HUSHED_BASELINE": "missing.json"})  # never stops the program
            self.assertEqual(missing.returncode, 0)
            self.assertIn("write one with HUSHED_WRITE_BASELINE", missing.stderr)
            self.assertEqual(p.report()["summary"]["hidden_errors"], 1)


if __name__ == "__main__":
    unittest.main()
