"""End-to-end tests: run fixtures through `python -m hushed run`."""
import json
import os
import subprocess
import sys
import tempfile
import textwrap
import unittest
import zipfile

from support import FIXTURES, Project, hidden, hushed

if sys.version_info < (3, 12):
    raise unittest.SkipTest("hushed needs Python 3.12+")

# (function that caught it, exception type) -> (count, kind, hidden)
EXPECTED = {
    ("broad_print", "ValueError"): (1, "except", True),
    ("bare_pass", "ValueError"): (1, "except", True),
    ("logged_message_only", "ValueError"): (1, "except", True),
    ("finally_return", "ValueError"): (1, "finally", True),
    ("Thread._bootstrap_inner", "ValueError"): (1, "thread", True),
    ("_WorkItem.run", "ValueError"): (1, "pool", True),
    # a handler for a specific type expected the error, so whatever it does, it's on purpose
    ("reraised_then_caught", "ValueError"): (1, "except", False),
    ("second_clause", "TypeError"): (1, "except", False),
    ("caller_of_converted", "RuntimeError"): (1, "except", False),
    ("from_library", "JSONDecodeError"): (1, "except", False),
    ("from_c", "ValueError"): (1, "except", False),
    ("in_loop", "ValueError"): (50, "except", False),
    ("generator", "ValueError"): (1, "except", False),
    ("Mapping.get", "KeyError"): (1, "library", False),
    ("logged_with_traceback", "ValueError"): (1, "except", False),
    ("suppressed", "TypeError"): (1, "with", False),
    ("specific_fallback", "KeyError"): (1, "except", False),
}


def run(fixture, *options, args=()):
    """Run a fixture under hushed; return (exit code, stdout, stderr, JSON report)."""
    with tempfile.TemporaryDirectory() as tmp:
        report_path = os.path.join(tmp, "report.json")
        proc = hushed("run", "--json", report_path, *options, os.path.join(FIXTURES, fixture), *args)
        with open(report_path, encoding="utf-8") as f:
            report = json.load(f)["run"]
    return proc.returncode, proc.stdout, proc.stderr, report


def swallowed(report):
    return {(s["caught"]["function"], s["type"]): (s["count"], s["kind"], s["hidden"])
            for s in report["swallowed"]}


def write(path, source):
    with open(path, "w", encoding="utf-8") as f:
        f.write(textwrap.dedent(source))


def fixture_line(fixture, text):
    with open(os.path.join(FIXTURES, fixture), encoding="utf-8") as f:
        return next(n for n, line in enumerate(f, 1) if line.strip() == text)


class RunTests(unittest.TestCase):
    def test_every_case(self):
        code, out, err, report = run("cases.py")
        self.assertEqual(code, 0, err)
        self.assertEqual(out.splitlines()[-1], "done")
        self.assertEqual(swallowed(report), EXPECTED)
        self.assertEqual(report["summary"], {"hidden_errors": 6, "returned_as_results": 0, "unclear": 0,
                                             "accepted": 0, "caught_on_purpose": 60})
        self.assertIn("6 errors were swallowed (the run looked fine)", err)
        self.assertIn("+ 11 errors were caught on purpose, 60 times in all; show them with --all", err)
        self.assertEqual([n["function"] for n in report["never_ran"]], ["never_called"])
        self.assertIn("in_loop", {f["function"] for f in report["functions"]})

    def test_exceptions_only(self):
        _, _, _, report = run("cases.py", "--exceptions-only")
        self.assertEqual(swallowed(report), EXPECTED)
        self.assertEqual(report["functions"], [])

    def test_points_at_the_clause_that_matched(self):
        _, _, _, report = run("cases.py")
        caught = next(s["caught"] for s in report["swallowed"] if s["caught"]["function"] == "second_clause")
        self.assertEqual(caught["line"], fixture_line("cases.py", "except TypeError:"))

    def test_report_is_stable(self):
        self.assertEqual(run("cases.py")[3]["swallowed"], run("cases.py")[3]["swallowed"])

    def test_script_output_is_unchanged(self):
        direct = subprocess.run([sys.executable, os.path.join(FIXTURES, "cases.py")],
                                capture_output=True, text=True, encoding="utf-8")
        self.assertEqual(run("cases.py")[1], direct.stdout)

    def test_crash_keeps_pythons_traceback(self):
        code, _, err, report = run("crash.py")
        self.assertEqual(code, 1)
        self.assertEqual(report["status"], "crash")
        self.assertEqual(report["error"], "RuntimeError: boom")
        self.assertEqual(report["error_at"]["function"], "explode")
        self.assertIn('crash.py", line 2, in explode', err)
        self.assertNotIn("runpy", err)

    def test_modern_script_runs_like_plain_python(self):
        code, out, _, report = run("modern.py", args=("a", "--flag"))
        self.assertEqual(code, 4)
        self.assertEqual(report["status"], "exit")
        self.assertEqual(json.loads(out), {"args": ["a", "--flag"], "pickled": True, "frame_freed": True})

    def test_program_sees_what_plain_python_shows(self):
        source = """\
            import atexit, inspect, pickle, sys, threading

            class Local:
                pass

            def pickles(when):
                print(when, len(pickle.dumps(Local())))

            def late():
                threading.main_thread().join()
                pickles("after the main thread")

            names = {name: str(value) for name, value in globals().items() if name.startswith("__")}
            names["__loader__"] = type(__loader__).__name__  # as text they contain an address
            names["__spec__"] = [getattr(__spec__, name, None) for name in ("name", "origin", "parent")]
            print(sorted(names.items()), sys.argv, sys.path)
            print(inspect.getsource(late), sys.modules["__main__"].__dict__ is globals())
            atexit.register(pickles, "at exit")
            threading.Thread(target=late).start()
            """
        with Project(script=source) as project:
            project.write("tool", source)
            project.write("folder/__main__.py", source)
            with zipfile.ZipFile(os.path.join(project.path, "app.zip"), "w") as z:
                z.write(os.path.join(project.path, "script.py"), "__main__.py")
            # -P: don't put the folder of a script into sys.path
            for flag, program in (("", "script.py"), ("-P", "script.py"), ("", "tool"), ("", "folder"),
                                  ("-P", "folder"), ("", "app.zip"), ("", "-m folder")):
                with self.subTest(flag=flag, program=program):
                    plain = project.python(*flag.split(), *program.split(), "a", "--flag")
                    watched = project.python(*flag.split(), "-m", "hushed", "run", *program.split(), "a", "--flag")
                    self.assertIn("at exit", plain.stdout, plain.stderr)
                    self.assertEqual(watched.stdout, plain.stdout, watched.stderr)

    def test_loads_nothing_but_itself(self):
        # so a program starts as fast, and still notices when it forgot to import something
        script = "import sys\nprint(*(n for n, m in sys.modules.items() if getattr(m, '__file__', None)))\n"
        command = "import sys\nfrom hushed.__main__ import main\n\nsys.exit(main())\n"  # what pip installs
        with Project(script=script, command=command, imports="import hushed\n" + script) as project:
            plain = project.python("script.py").stdout.split()
            run = project.python("command.py", "run", "script.py").stdout.split()
            imported = project.python("imports.py").stdout.split()
        self.assertEqual(set(run) - set(plain), {"hushed", "hushed.__main__", "hushed._native"})
        self.assertEqual(set(imported) - set(plain), {"hushed", "hushed._native"})

    @unittest.skipIf(os.name == "nt", "Python follows links to scripts on Unix only")
    def test_script_behind_a_link(self):
        helper = """\
            def work():
                try:
                    int("x")
                except Exception:
                    pass
            """
        with Project(tool="import helper\n\nhelper.work()\n", helper=helper) as project:
            os.mkdir(os.path.join(project.path, "bin"))
            os.symlink("../tool.py", os.path.join(project.path, "bin", "tool"))
            proc = project.run("bin/tool")
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertEqual(hidden(project.report()), {("work", "ValueError"): 1})

    def test_tells_except_finally_and_with_apart(self):
        source = """\
            import contextlib, threading

            lock = threading.Lock()

            def fail():
                raise ValueError("bad row")

            def finally_closes(file):
                try:
                    fail()
                finally:
                    try:
                        file.close()
                    except OSError:
                        pass
                    return

            def finally_tries_twice():
                try:
                    fail()
                finally:
                    try:
                        try:
                            return
                        except KeyError:
                            pass
                    except ValueError:
                        raise

            def finally_locks():
                try:
                    fail()
                finally:
                    with lock:
                        pass
                    return

            def with_in_finally():
                try:
                    pass
                finally:
                    with contextlib.suppress(ValueError):
                        fail()

            def with_over_lines():
                with (
                    lock,
                    contextlib.suppress(ValueError),
                ):
                    fail()

            def bare():
                try:
                    fail()
                except KeyError:
                    raise
                except:
                    pass

            def types_over_lines():
                try:
                    fail()
                except (
                    KeyError,
                    Exception,
                ):
                    pass

            finally_closes(open(__file__))
            finally_tries_twice()
            finally_locks()
            with_in_finally()
            with_over_lines()
            bare()
            types_over_lines()
            """
        with Project(app=source) as p:
            proc = p.run("app.py")
            self.assertEqual(proc.returncode, 0, proc.stderr)
            found = {function: (kind, hidden)
                     for (function, _), (_, kind, hidden) in swallowed(p.report()).items()}
        self.assertEqual(found, {
            "finally_closes": ("finally", True), "finally_tries_twice": ("finally", True),
            "finally_locks": ("finally", True), "with_in_finally": ("with", False),
            "with_over_lines": ("with", False), "bare": ("except", True), "types_over_lines": ("except", True)})

    def test_library_handlers_are_judged_by_the_same_rules(self):
        with tempfile.TemporaryDirectory() as tmp:
            lib, app = os.path.join(tmp, "lib"), os.path.join(tmp, "app")
            os.mkdir(lib)
            os.mkdir(app)
            write(os.path.join(lib, "catcher.py"), """\
                def fallback(fn):
                    try:
                        return fn()
                    except ValueError:
                        return None

                def swallow(fn):
                    try:
                        return fn()
                    except Exception:
                        pass
                """)
            write(os.path.join(app, "main.py"), f"""\
                import sys
                sys.path.insert(0, {lib!r})  # outside the watched folder, so it's library code
                import catcher

                def fail():
                    raise ValueError("bad")

                catcher.fallback(fail)
                catcher.swallow(fail)
                """)
            report_path = os.path.join(tmp, "report.json")
            hushed("run", "--json", report_path, os.path.join(app, "main.py"))
            with open(report_path, encoding="utf-8") as f:
                report = json.load(f)["run"]
        self.assertEqual(swallowed(report), {("fallback", "ValueError"): (1, "library", False),
                                             ("swallow", "ValueError"): (1, "library", True)})

    def test_what_happens_after_the_last_line_counts_too(self):
        source = '''\
            import atexit, sys, threading, time
            from concurrent.futures import ThreadPoolExecutor

            def tidy():
                try:
                    int("x")
                except Exception:
                    pass
                print("tidied")

            def late(text):
                time.sleep(0.2)
                int(text)

            def after_the_main_thread(text):
                threading.main_thread().join()
                int(text)

            atexit.register(tidy)
            threading.Thread(target=after_the_main_thread, args=["y"]).start()
            ThreadPoolExecutor().submit(late, "z")
            print("last line")
            if len(sys.argv) > 1:
                raise RuntimeError(sys.argv[1])
            '''
        lost = {("tidy", "ValueError"): 1, ("Thread._bootstrap_inner", "ValueError"): 1,
                ("_WorkItem.run", "ValueError"): 1}
        for how in "run", "python":
            with self.subTest(how), Project(app=source) as p:
                if how == "python":
                    p.write("app.py", "import hushed\n" + textwrap.dedent(source))
                proc = getattr(p, how)("app.py")
                self.assertEqual((proc.returncode, proc.stdout), (0, "last line\ntidied\n"), proc.stderr)
                self.assertEqual(hidden(p.report()), lost)
                proc = getattr(p, how)("app.py", "boom")
                self.assertEqual((proc.returncode, proc.stdout), (1, "last line\ntidied\n"), proc.stderr)
                self.assertEqual((p.report()["status"], hidden(p.report())), ("crash", lost))
                self.assertEqual(proc.stderr.count("RuntimeError: boom\n"), 1)
                self.assertLess(proc.stderr.index("RuntimeError: boom\n"), proc.stderr.index("Exception in thread"))

    def test_fail_on_swallowed(self):
        self.assertEqual(run("cases.py", "--fail-on-swallowed")[0], 3)

    def test_command_line_errors(self):
        self.assertEqual(hushed("run", "no_such_script.py").returncode, 2)
        missing = hushed("run", "-m", "no_such_module")
        self.assertEqual(missing.returncode, 1)
        self.assertIn(f"{sys.executable}: No module named no_such_module\n", missing.stderr)  # as Python says it
        self.assertEqual(hushed("run").returncode, 2)
        self.assertEqual(hushed("--help").returncode, 0)


if __name__ == "__main__":
    unittest.main()
