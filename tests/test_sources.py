"""Where hushed finds the source of a handler, and what it says when there is none."""
import json
import sys
import unittest
import zipfile

from support import Project, accepted, hidden, hushed

if sys.version_info < (3, 12):
    raise unittest.SkipTest("hushed needs Python 3.12+")

PARSE = """\
    def parse(text):
        try:
            return int(text)
        except Exception:
            return None
    """

GENERATED = """\
    source = '''
    def parse(text):
        try:
            return int(text)
        except Exception:
            return None
    '''
    module = {}
    exec(compile(source, __file__, "exec"), module)
    module["parse"]("x")
    """


class SourceTests(unittest.TestCase):
    def test_a_program_in_a_zip_file(self):
        with Project(__main__="import helper\nhelper.parse('x')\n", helper=PARSE) as p:
            with zipfile.ZipFile(f"{p.path}/app.pyz", "w") as archive:
                for name in ("__main__.py", "helper.py"):
                    archive.writestr(name, p.read(name))
            p.run("app.pyz")
            report = p.report()
        self.assertEqual(hidden(report), {("parse", "ValueError"): 1})
        self.assertEqual(report["swallowed"][0]["caught"], {"file": "app.pyz/helper.py", "line": 4, "function": "parse"})

    def test_a_file_named_relative_to_the_folder(self):
        source = """\
            import os, sys
            module = {}
            exec(compile(open("helper.py").read(), "helper.py", "exec"), module)
            sys.path.insert(0, "library.zip")
            import packed
            os.chdir("..")
            module["parse"]("x")
            packed.parse("x")
            """
        with Project(app=source, helper=PARSE) as p:
            with zipfile.ZipFile(f"{p.path}/library.zip", "w") as archive:
                archive.writestr("packed.py", p.read("helper.py"))
            proc = p.run("app.py")
            self.assertEqual(proc.returncode, 0, proc.stderr)
            caught = {s["caught"]["file"] for s in p.report()["swallowed"] if s["hidden"]}
        self.assertEqual(caught, {"helper.py", "library.zip/packed.py"})

    def test_generated_code(self):
        no_such_file = GENERATED.replace("__file__", "__file__ + '.generated'")
        with Project(app=GENERATED, other=no_such_file) as p:
            for name in ("app.py", "other.py"):
                with self.subTest(name):
                    proc = p.run("--fail-on-swallowed", name)
                    self.assertEqual(proc.returncode, 0, proc.stderr)
                    self.assertIn("no swallowed errors found, but\n"
                                  "! 1 error was caught, and the source of its handler can't be read\n", proc.stderr)
                    self.assertIn("← caught (source not available)", proc.stderr)
                    self.assertEqual(p.report()["summary"], {"hidden_errors": 0, "returned_as_results": 0,
                                                             "unclear": 1, "accepted": 0, "caught_on_purpose": 0})

    def test_generated_code_in_the_baseline(self):
        with Project(app=GENERATED) as p:
            self.assertIn("wrote 1 error to ", p.run("--write-baseline", "known.json", "app.py").stderr)
            self.assertIn("✓ no new swallowed errors", p.run("--baseline", "known.json", "app.py").stderr)
            self.assertEqual(accepted(p.report()), {("parse", "ValueError"): "baseline"})

    def test_generated_code_that_logs_the_error(self):
        source = GENERATED.replace("return None", "import logging; logging.exception('failed')")
        with Project(app=source) as p:
            self.assertIn("✓ no swallowed errors", p.run("app.py").stderr)


class SyntaxTests(unittest.TestCase):
    TYPES = """\
        def all_types():
            try:
                int("x")
            except KeyError, Exception:
                pass

        def specific():
            try:
                int("x")
            except KeyError, ValueError:
                pass

        def group():
            try:
                int("x")
            except* KeyError, Exception:
                pass

        def the_right_one():
            try:
                int("x")
            except KeyError, OSError:
                raise
            except TypeError, ValueError:
                pass

        all_types(), specific(), group(), the_right_one()
        """

    def test_types_without_parentheses(self):
        with Project(app=self.TYPES) as p:
            hushed("analyze", "--json", "analysis.json", "app.py", cwd=p.path)
            handlers = json.loads(p.read("analysis.json"))["files"][0]["handlers"]
        self.assertEqual([(h["clause"], h["broad"]) for h in handlers], [
            ("except KeyError, Exception", True), ("except KeyError, ValueError", False),
            ("except* KeyError, Exception", True), ("except KeyError, OSError", False),
            ("except TypeError, ValueError", False)])

    @unittest.skipIf(sys.version_info < (3, 14), "a syntax error before Python 3.14")
    def test_run_types_without_parentheses(self):
        with Project(app=self.TYPES) as p:
            p.run("app.py")
            report = p.report()
        self.assertEqual(hidden(report), {("all_types", "ValueError"): 1, ("group", "ValueError"): 1})
        clauses = {s["caught"]["function"]: s["handler"]["clause"] for s in report["swallowed"]}
        self.assertEqual(clauses["the_right_one"], "except TypeError, ValueError")

    @unittest.skipIf(sys.version_info < (3, 15), "a syntax error before Python 3.15")
    def test_lazy_imports_and_unpacking(self):
        with Project(app="""\
                lazy import json
                lazy from os import path, sep

                def flatten(rows):
                    try:
                        merged = {**row for row in rows}
                        return [*row for row in 5]
                    except Exception:
                        return None

                flatten([{}])
                """) as p:
            p.run("app.py")
            self.assertEqual(hidden(p.report()), {("flatten", "TypeError"): 1})
            self.assertEqual(hushed("analyze", "app.py", cwd=p.path).returncode, 0)

    def test_what_hushed_does_not_know_matters_only_where_it_is(self):
        # to run on any Python, the program puts such syntax into its file when it's done
        source = """\
            # something new
            def one():
                try:
                    int("x")
                except Exception:
                    pass

            def other():
                try:
                    int("x")
                except Exception:  # new
                    pass

            one(), other()
            with open(__file__) as f:
                text = f.read()
            with open(__file__, "w") as f:
                f.write(text.replace("# something", "$ something").replace("Exception:  #", "Exception $"))
            """
        with Project(app=source) as p:
            p.run("app.py")
            got = {s["caught"]["function"]: s["kind"] for s in p.report()["swallowed"]}
            self.assertEqual(got, {"one": "except", "other": "unknown"})
            analyzed = hushed("analyze", "app.py", cwd=p.path)
            self.assertEqual(analyzed.returncode, 1)
            self.assertIn("could not analyze: syntax error at line 1: invalid syntax", analyzed.stdout)


if __name__ == "__main__":
    unittest.main()
