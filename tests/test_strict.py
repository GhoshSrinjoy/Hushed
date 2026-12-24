"""`--strict`: errors that a handler for a specific type silently ignored count as swallowed too."""
import json
import os
import sys
import unittest

from support import FIXTURES, Project, accepted, hidden, hushed

if sys.version_info < (3, 12):
    raise unittest.SkipTest("hushed needs Python 3.12+")

# what the handler does -> does it ignore the error without a trace?
BODIES = {
    "pass": True,
    "return": True,
    "return None": True,
    "return []": True,
    "return {}": True,
    "return ()": True,
    "return ''": True,
    "return 0": True,
    "return set()": True,
    "return None, []": True,
    "value = None": True,
    "a = b = []": True,
    "return False": False,  # an answer: `except ValueError: return False` in a check
    "return DEFAULT": False,
    "return 3": False,
    "return [1]": False,
    "return dict(a=1)": False,
    "value = DEFAULT": False,
    "print('failed')": False,
    "log.warning('failed')": False,
    "errors.append(1)": False,
}


def program(catches):
    functions = [f"def case{i}():\n    try:\n        int('x')\n    except {catches}:\n        {body}\n"
                 for i, body in enumerate(BODIES)]
    return ("import logging\nlog = logging.getLogger()\nlog.disabled = True\nDEFAULT, errors = 1, []\n"
            + "".join(functions) + "".join(f"case{i}()\n" for i in range(len(BODIES))))


class StrictTests(unittest.TestCase):
    def test_what_counts_as_silent(self):
        with Project(app=program("ValueError")) as p:
            p.run("--strict", "app.py")
            strict = hidden(p.report())
            p.run("app.py")
            default = hidden(p.report())
        for i, (body, silent) in enumerate(BODIES.items()):
            with self.subTest(body):
                self.assertEqual((f"case{i}", "ValueError") in strict, silent)
        self.assertEqual(default, {})  # expected errors, unless you ask

    def test_a_broad_handler_swallows_either_way(self):
        with Project(app=program("Exception")) as p:
            p.run("app.py")
            default = p.report()
            p.run("--strict", "app.py")
            self.assertEqual(hidden(p.report()), hidden(default))
        self.assertEqual(len(hidden(default)), len(BODIES))
        verdicts = {s["caught"]["function"]: s["handler"]["verdict"] for s in default["swallowed"]}
        for i, (body, silent) in enumerate(BODIES.items()):
            with self.subTest(body):
                self.assertEqual(verdicts[f"case{i}"] == "ignored", silent)

    def test_every_case(self):
        with Project() as p:
            p.run("--strict", os.path.join(FIXTURES, "cases.py"))
            report = p.report()
        strict_only = {name for name, _ in hidden(report)} - {
            "broad_print", "bare_pass", "logged_message_only", "finally_return", "Thread._bootstrap_inner",
            "_WorkItem.run"}
        self.assertEqual(strict_only, {"reraised_then_caught", "second_clause", "caller_of_converted",
                                       "from_library", "from_c", "in_loop", "generator", "suppressed"})
        # libraries catch specific errors as part of how they work, so strict leaves them alone
        self.assertIn(("Mapping.get", "KeyError"),
                      {(s["caught"]["function"], s["type"]) for s in report["swallowed"] if not s["hidden"]})

    def test_only_suppress_is_silent_among_with_blocks(self):
        with Project(app="""\
                import unittest
                from contextlib import suppress

                class Test(unittest.TestCase):
                    def test_raises(self):
                        with self.assertRaises(ValueError):
                            int("x")

                def quiet():
                    with suppress(ValueError):
                        int("x")

                Test("test_raises").debug()
                quiet()
                """) as p:
            p.run("--strict", "app.py")
            self.assertEqual(hidden(p.report()), {("quiet", "ValueError"): 1})

    def test_can_be_accepted_and_fails_the_run_otherwise(self):
        source = "def f():\n    try:\n        int('x')\n    except ValueError:{}\n        pass\nf()\n"
        with Project(app=source.format("")) as p:
            self.assertEqual(p.run("--fail-on-swallowed", "app.py").returncode, 0)
            self.assertEqual(p.run("--fail-on-swallowed", "--strict", "app.py").returncode, 3)
            p.write("app.py", source.format("  # hushed: ignore"))
            self.assertEqual(p.run("--fail-on-swallowed", "--strict", "app.py").returncode, 0)
            self.assertEqual(accepted(p.report()), {("f", "ValueError"): "comment"})

    def test_import_hushed(self):
        with Project(app="import hushed\ntry:\n    int('x')\nexcept ValueError:\n    pass\n") as p:
            p.python("app.py", env={"HUSHED_STRICT": "1"})
            self.assertEqual(p.report()["summary"]["hidden_errors"], 1)

    def test_analyze(self):
        with Project(app=program("ValueError")) as p:
            for options, expected in (([], 0), (["--strict"], sum(BODIES.values()))):
                hushed("analyze", *options, "--json", "analysis.json", "app.py", cwd=p.path)
                handlers = json.loads(p.read("analysis.json"))["files"][0]["handlers"]
                self.assertEqual(sum(h["hides_errors"] for h in handlers), expected)


if __name__ == "__main__":
    unittest.main()
