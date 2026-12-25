"""Errors in the tasks of thread pools: what became of the result."""
import sys
import unittest

from support import Project, hidden

if sys.version_info < (3, 12):
    raise unittest.SkipTest("hushed needs Python 3.12+")

APP = """\
    import logging, sys, threading
    from concurrent.futures import ThreadPoolExecutor
    from multiprocessing.pool import ThreadPool

    def work(text):
        return int(text)

    def submitted(text="x"):
        with ThreadPoolExecutor(1) as executor:
            return executor.submit(work, text)

    # ---- nobody reads the result

    def map_without_reading():
        with ThreadPoolExecutor(2) as executor:
            executor.map(work, "1xy")

    def apply_without_reading():
        with ThreadPool(1) as pool:
            pool.apply_async(work, "x")
            pool.close()
            pool.join()

    # ---- the program gets the error as a value

    def asks():
        return "failed" if submitted().exception() else "ok"

    def asks_before_it_is_done():
        go = threading.Event()
        def later():
            go.wait()
            return int("x")
        with ThreadPoolExecutor(1) as executor:
            future = executor.submit(later)
            threading.Timer(0.05, go.set).start()
            return future.exception()

    def callback():
        errors = []
        with ThreadPool(1) as pool:
            pool.apply_async(work, "x", error_callback=on_error)
            pool.map_async(work, "xy", 1, error_callback=errors.append)
            pool.close()
            pool.join()
        print(len(errors), "errors")

    def on_error(error):
        print("failed:", error)

    # ---- and does something about it

    def reads():
        try:
            submitted().result()
        except ValueError:
            print("no number")

    def asks_and_raises():
        try:
            raise submitted().exception()
        except ValueError:
            print("no number")

    def asks_and_logs():
        logging.error("failed", exc_info=submitted().exception())

    def asks_and_ignores():
        submitted().exception()  # hushed: ignore

    # ---- not an error at all

    def ends_its_thread():
        thread = threading.Thread(target=sys.exit, args=["bye"])
        thread.start()
        thread.join()
        thread = threading.Thread(target=ends)
        thread.start()
        thread.join()

    def ends():
        sys.exit(1)

    for name in sys.argv[1:]:
        globals()[name]()
    """


class ThreadPoolTests(unittest.TestCase):
    def setUp(self):
        self.project = self.enterContext(Project(app=APP))

    def report(self, *names, options=()):
        proc = self.project.run("--exceptions-only", *options, "app.py", *names)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.err = proc.stderr
        return self.project.report()

    def test_nobody_reads_the_result(self):
        report = self.report("map_without_reading", "apply_without_reading")
        self.assertEqual(hidden(report), {("_WorkItem.run", "ValueError"): 2, ("worker", "ValueError"): 1})
        self.assertEqual({(s["kind"], s["reason"], s["raised"]["function"]) for s in report["swallowed"]},
                         {("pool", "kept as the result of a pool task; nothing read it", "work")})

    def test_the_program_gets_it_as_a_value(self):
        names = "asks", "asks_before_it_is_done", "callback"
        report = self.report(*names)
        self.assertEqual({(s["caught"]["function"], s["kind"]): s["count"] for s in report["swallowed"] if not s["hidden"]},
                         {("asks", "future"): 1, ("asks_before_it_is_done", "future"): 1, ("on_error", "callback"): 1,
                          ("worker", "callback"): 1})
        # a map passes only the first error on to its callback
        self.assertEqual(hidden(report), {("worker", "ValueError"): 1})
        self.assertIn("! 4 errors were returned as results, and never raised or logged\n", self.err)
        self.assertEqual(report["summary"], {"hidden_errors": 1, "returned_as_results": 4, "unclear": 0,
                                             "accepted": 0, "caught_on_purpose": 0})
        strict = hidden(self.report("asks", "asks_before_it_is_done", options=["--strict"]))
        self.assertEqual(strict, {("asks", "ValueError"): 1, ("asks_before_it_is_done", "ValueError"): 1})

    def test_the_program_does_something_about_it(self):
        report = self.report("reads", "asks_and_raises", "asks_and_logs", "asks_and_ignores")
        self.assertEqual(hidden(report), {})
        self.assertEqual(report["summary"], {"hidden_errors": 0, "returned_as_results": 0, "unclear": 0,
                                             "accepted": 1, "caught_on_purpose": 3})
        self.assertIn("✓ no new swallowed errors", self.err)

    def test_sys_exit_ends_a_thread(self):
        self.assertEqual(self.report("ends_its_thread")["swallowed"], [])


if __name__ == "__main__":
    unittest.main()
