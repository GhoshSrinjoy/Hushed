"""Processes the program starts with `multiprocessing` or `os.fork()`: watched like the program."""
import multiprocessing
import os
import sys
import tempfile
import unittest
from collections import Counter

from support import Project, hidden

if sys.version_info < (3, 12):
    raise unittest.SkipTest("hushed needs Python 3.12+")

METHODS = multiprocessing.get_all_start_methods()

APP = """\
    import asyncio, logging, marshal, multiprocessing, os, pickle, sys, time, types
    from concurrent.futures import ProcessPoolExecutor
    from multiprocessing.managers import BaseManager

    class Reader:
        def read(self, text):
            return int(text)

    def guess(text):
        try:
            return Reader().read(text)
        except Exception:
            return 0

    def read(text):
        return Reader().read(text)

    def load(text):
        try:
            read(text)
        except ValueError as e:
            raise LookupError("no number\\\\nTraceback (most recent call last):\\\\n  bad") from e

    # ---- errors swallowed in a worker

    def process(context):
        child = context.Process(target=guess, args=["x"])
        child.start()
        child.join()

    def pool(context):
        with context.Pool(2) as pool:
            assert pool.map(guess, "x1yz") == [0, 1, 0, 0]

    def pool_of_short_lives(context):
        with context.Pool(2, maxtasksperchild=1) as pool:
            assert list(pool.imap_unordered(guess, "xyz", chunksize=1)) == [0, 0, 0]

    def executor(context):
        with ProcessPoolExecutor(1, mp_context=context) as executor:
            assert executor.submit(guess, "x").result() == 0

    def family(context):
        child = context.Process(target=process, args=[context])
        child.start()
        child.join()

    # ---- the results of tasks

    def unread(context):
        with ProcessPoolExecutor(1, mp_context=context) as executor:
            executor.submit(read, "x")
        with context.Pool(1) as pool:
            pool.apply_async(read, ["x"])
            pool.close()
            pool.join()

    def raised(context):
        with ProcessPoolExecutor(1, mp_context=context) as executor:
            for task in read, load:
                try:
                    executor.submit(task, "x").result()
                except (ValueError, LookupError):
                    print("no number")
        with context.Pool(1) as pool:
            try:
                pool.map(read, "1x")
            except ValueError:
                print("no number")

    def asked(context):
        with ProcessPoolExecutor(1, mp_context=context) as executor:
            if executor.submit(read, "x").exception():
                print("no number")
            logging.error("no number", exc_info=executor.submit(read, "x").exception())
            try:
                raise executor.submit(read, "x").exception()
            except ValueError:
                print("no number")
        errors = []
        with context.Pool(1) as pool:
            pool.apply_async(read, ["x"], error_callback=errors.append)
            pool.close()
            pool.join()
        assert len(errors) == 1

    # ---- other ways to get there

    def rebuild(code, name):
        return types.FunctionType(marshal.loads(code), globals(), name)

    class ByValue:  # how cloudpickle sends the functions of a script, for example for joblib
        def __init__(self, function):
            self.function = function

        def __reduce__(self):
            code = self.function.__code__.replace(co_filename="<dynamic-code>")
            return rebuild, (marshal.dumps(code), self.function.__name__)

    def by_value(context):
        with ProcessPoolExecutor(1, mp_context=context) as executor:
            assert executor.submit(ByValue(guess), "x").result() == 0
            executor.submit(ByValue(read), "x")
            assert executor.submit(ByValue(read), "x").exception()

    class Manager(BaseManager):
        pass

    Manager.register("Reader", Reader)

    def manager(context):
        with Manager(ctx=context) as manager:
            try:
                manager.Reader().read("x")
            except ValueError:
                print("no number")

    def cannot_start(context):
        try:
            context.Process(target=read, args=[lambda: None]).start()
        except (AttributeError, pickle.PicklingError):
            guess("x")

    def coroutines(context):
        async def main():
            loop = asyncio.get_running_loop()
            with ProcessPoolExecutor(1, mp_context=context) as executor:
                try:
                    await loop.run_in_executor(executor, read, "x")
                except ValueError:
                    print("no number")
                await asyncio.gather(loop.run_in_executor(executor, read, "x"), return_exceptions=True)
                loop.run_in_executor(executor, read, "x")
                loop.run_in_executor(None, read, "x")
                await loop.run_in_executor(executor, guess, "x")
                await asyncio.sleep(0.01)
        asyncio.run(main())

    # ---- the end of a worker

    def dies(context):
        child = context.Process(target=read, args=["x"])
        child.start()
        child.join()

    def dies_noticed(context):
        child = context.Process(target=read, args=["x"])
        child.start()
        child.join()
        print("exit code", child.exitcode)

    def leaves(context):
        child = context.Process(target=sys.exit, args=[3])
        child.start()
        child.join()

    def serve(ready):
        guess("x")
        wait(ready)

    def wait(ready):
        ready.set()
        time.sleep(60)

    def daemon(context):
        ready = context.Event()
        context.Process(target=serve, args=[ready], daemon=True).start()
        ready.wait()

    if __name__ == "__main__":
        context = multiprocessing.get_context(sys.argv[1])
        for name in sys.argv[2:]:
            globals()[name](context)
    """


def places(report):
    """{(function that raised it, function that caught it, kind): count}"""
    return count(report, lambda s: (s["raised"]["function"], s["caught"]["function"], s["kind"]))


def count(report, key):
    found = Counter()
    for s in report["swallowed"]:
        found[key(s)] += s["count"]
    return dict(found)


class WorkerTests(unittest.TestCase):
    maxDiff = None

    def setUp(self):
        self.project = self.enterContext(Project(app=APP))

    def each(self, *names, how="run", options=("--exceptions-only",), code=0):
        """Run these functions with each way to start a process. Each run is a subtest."""
        runs = []
        for method in METHODS:
            proc = getattr(self.project, how)(*options, "app.py", method, *names)
            runs.append((method, proc, self.project.report()))
        for method, proc, report in runs:
            with self.subTest(method):
                self.assertEqual(proc.returncode, code, proc.stderr)
                self.assertEqual(proc.stderr.count("hushed: "), 1, proc.stderr)
                self.assertEqual(report["not_watched"], [])
                self.stderr = proc.stderr
                self.check(report)

    def test_errors_in_workers(self):
        def check(report):
            self.assertEqual(hidden(report), {("guess", "ValueError"): 5})
            self.assertEqual(places(report), {("Reader.read", "guess", "except"): 5})
            self.assertGreaterEqual(report["processes"], 4)  # a pool can end a worker before it has begun
        self.check = check
        self.each("process", "pool", "executor")

    def test_import_hushed(self):
        def check(report):
            self.assertEqual(hidden(report), {("guess", "ValueError"): 5})
            self.assertEqual({f["function"]: f["calls"] for f in report["functions"]},
                             {"process": 1, "pool": 1, "executor": 1, "guess": 6, "Reader.read": 6})
            self.assertNotIn("guess", {f["function"] for f in report["never_ran"]})
        self.check = check
        self.project.write("app.py", "import hushed\n" + self.project.read("app.py"))
        self.each("process", "pool", "executor", how="python", options=[])

    def test_workers_that_do_one_task_or_start_others(self):
        self.check = lambda report: self.assertEqual(hidden(report), {("guess", "ValueError"): 4})
        self.each("pool_of_short_lives", "family")

    def test_nobody_reads_the_result(self):
        def check(report):
            unread = {(s["raised"]["function"], s["caught"]["function"], s["kind"], s["reason"]): s["count"]
                      for s in report["swallowed"] if s["hidden"]}
            reason = "kept as the result of a pool task; nothing read it"
            self.assertEqual(unread, {("Reader.read", "_process_worker", "pool", reason): 1,
                                      ("Reader.read", "worker", "pool", reason): 1})
        self.check = check
        self.each("unread")
        self.each("raised", "unread", "asked")  # the same errors, some of them read

    def test_the_result_is_raised(self):
        # the ValueError that led to the LookupError is in its traceback
        def key(s):
            return s["type"], s["raised"]["function"], s["caught"]["function"], s["hidden"]
        self.check = lambda report: self.assertEqual(
            count(report, key), {("ValueError", "Reader.read", "raised", False): 2,
                                 ("LookupError", "load", "raised", False): 1})
        self.each("raised")

    def test_the_result_is_an_error_as_a_value(self):
        def check(report):
            self.assertEqual(hidden(report), {})
            self.assertEqual({s["raised"]["function"] for s in report["swallowed"]}, {"Reader.read"})
            self.assertEqual(count(report, lambda s: (s["caught"]["function"], s["kind"], s["logged"])),
                             {("asked", "future", False): 1, ("asked", "future", True): 1,
                              ("asked", "except", False): 1, ("ApplyResult._set", "callback", False): 1})
        self.check = check
        self.each("asked")

    def test_functions_sent_by_value(self):
        def check(report):
            self.assertEqual(places(report), {("Reader.read", "guess", "except"): 1,
                                              ("Reader.read", "_process_worker", "pool"): 1,
                                              ("Reader.read", "by_value", "future"): 1})
            self.assertEqual({s["raised"]["file"] for s in report["swallowed"]}, {"app.py"})
            self.assertEqual(report["files"], ["app.py"])
            self.assertLessEqual({"guess", "read"}, {f["function"] for f in report["functions"]})
        self.check = check
        self.each("by_value", options=[])
        self.project.write("app.py", "import hushed\n" + self.project.read("app.py"))
        self.each("by_value", options=[], how="python")

    def test_futures_of_asyncio(self):
        def check(report):
            main = "coroutines.<locals>.main"
            self.assertEqual(places(report), {("Reader.read", main, "except"): 1,
                                              ("Reader.read", main, "gather"): 1,
                                              ("Reader.read", "_process_worker", "pool"): 1,
                                              ("Reader.read", "_WorkItem.run", "pool"): 1,
                                              ("Reader.read", "guess", "except"): 1})
            self.assertEqual(sum(s["hidden"] for s in report["swallowed"]), 3)
        self.check = check
        self.each("coroutines")

    def test_a_manager_passes_errors_on(self):
        self.check = lambda report: self.assertEqual(places(report), {("manager", "manager", "except"): 1})
        self.each("manager")

    @unittest.skipUnless("spawn" in METHODS, "needs a process that gets its work as a pickle")
    def test_a_process_that_cannot_start(self):
        proc = self.project.run("--exceptions-only", "app.py", "spawn", "cannot_start")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        report = self.project.report()
        self.assertEqual((hidden(report), report["not_watched"]), ({("guess", "ValueError"): 1}, []))

    def test_an_error_ends_the_process(self):
        def check(report):
            self.assertEqual(places(report), {("Reader.read", "BaseProcess._bootstrap", "process"): 1})
            self.assertEqual({(s["hidden"], s["reason"]) for s in report["swallowed"]}, {expected})
        self.check = check
        expected = True, "killed its worker process; the rest of the program kept going"
        self.each("dies")
        expected = False, "killed its worker process; the program looked at its exit code"
        self.each("dies_noticed")

    def test_sys_exit_ends_the_process(self):
        def check(report):
            self.assertEqual(report["swallowed"], [])
            self.assertIn("(1 file watched in 2 processes)", self.stderr)
        self.check = check
        self.each("leaves")

    def test_killed_when_the_program_ends(self):
        def check(report):
            self.assertEqual(hidden(report), {("guess", "ValueError"): 1})
            self.assertLessEqual({"serve", "wait"}, {f["function"] for f in report["functions"]})
        self.check = check
        self.each("daemon", options=[])

    def test_fails_the_build(self):
        self.check = lambda report: self.assertEqual(report["summary"]["hidden_errors"], 1)
        self.each("process", options=["--exceptions-only", "--fail-on-swallowed"], code=3)

    def test_leaves_no_files(self):
        # macOS has long names for temporary folders, but doesn't allow sockets in one that is longer still
        place = "/tmp" if sys.platform == "darwin" else self.project.path
        for method in METHODS:
            with self.subTest(method), tempfile.TemporaryDirectory(dir=place) as temp:
                names = "TMPDIR", "TEMP", "TMP"
                proc = self.project.run("app.py", method, "process", "daemon", env=dict.fromkeys(names, temp))
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertEqual([name for name in os.listdir(temp) if name.startswith("hushed")], [])


class NotWatchedTests(unittest.TestCase):
    def test_hushed_is_missing_or_switched_off(self):
        with Project(app=APP.replace("if __name__ ==", """\
if __name__ == "__mp_main__":
        sys.modules["hushed"] = None

    if __name__ ==""")) as p:
            for method in METHODS:
                for env in {}, {"HUSHED_WORKERS": "0"}:
                    if method == "fork" and not env:
                        continue
                    with self.subTest(method, env=env):
                        proc = p.run("--exceptions-only", "app.py", method, "process", "pool", env=env)
                        self.assertEqual(proc.returncode, 0, proc.stderr)
                        report = p.report()
                        self.assertEqual({(n["what"], n["started"]["function"]): n["count"] for n in report["not_watched"]},
                                         {("worker process", "process"): 1, ("worker process", "pool"): 2})
                        self.assertEqual(report["processes"], 1)
                        self.assertIn("no swallowed errors found, but\n", proc.stderr)
                        self.assertIn("! 2 worker processes were not watched; started by pool (app.py:", proc.stderr)


@unittest.skipUnless(hasattr(os, "fork"), "needs os.fork")
class ForkTests(unittest.TestCase):
    WORK = """\
        import os, sys, time

        def work():
            try:
                int("x")
            except Exception:
                pass

        def only_in_the_child():
            work()

        """

    def reports(self, code):
        """The report of `hushed run`, and that of `import hushed`."""
        found = []
        with Project(app=self.WORK) as p:
            app = p.read("app.py") + code
            for how in "run", "python":
                p.write("app.py", "import hushed\n" * (how == "python") + app)
                proc = getattr(p, how)("app.py")
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertEqual(proc.stderr.count("hushed: "), 1, proc.stderr)
                found.append((p.report(), proc))
        return found

    def test_a_child_that_ends_like_the_program(self):
        for report, proc in self.reports("child = os.fork()\n"
                                         "work()\n"
                                         "if child: os.waitpid(child, 0)\n"
                                         "else: only_in_the_child()\n"
                                         "print('parent' if child else 'child')\n"):
            self.assertEqual(proc.stdout, "child\nparent\n")
            self.assertEqual(hidden(report), {("work", "ValueError"): 3})
            self.assertEqual((report["not_watched"], report["processes"]), ([], 2))
            self.assertEqual(report["never_ran"], [])

    def test_a_child_that_ends_at_once(self):
        for report, _ in self.reports("child = os.fork()\n"
                                      "if not child:\n"
                                      "    only_in_the_child()\n"
                                      "    os._exit(0)\n"
                                      "os.waitpid(child, 0)\n"):
            self.assertEqual(hidden(report), {("work", "ValueError"): 1})
            self.assertEqual((report["not_watched"], report["never_ran"]), ([], []))

    @unittest.skipUnless(hasattr(os, "waitid"), "needs os.waitid")
    def test_a_child_that_nobody_waits_for(self):
        for report, proc in self.reports("if not os.fork():\n"
                                         "    os._exit(0)\n"
                                         "if not os.fork():\n"
                                         "    os.close(1), os.close(2)\n"
                                         "    time.sleep(3)\n"
                                         "    os._exit(0)\n"
                                         "time.sleep(0.3)\n"):
            self.assertEqual([(n["what"], n["count"]) for n in report["not_watched"]],
                             [("forked process, still running", 1)])
            self.assertIn("no swallowed errors found, but\n! 1 forked process was still running; "
                          "started by <module> (app.py:", proc.stderr)


if __name__ == "__main__":
    unittest.main()
