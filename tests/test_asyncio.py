"""Errors in asyncio tasks: nothing in Python code catches one that ends a task."""
import sys
import unittest

from support import Project, accepted, hidden

if sys.version_info < (3, 12):
    raise unittest.SkipTest("hushed needs Python 3.12+")

APP = """\
    import asyncio, logging, sys

    async def fetch(i, delay=0):
        await asyncio.sleep(delay)
        if i == 1:
            raise TimeoutError("api timed out")
        return i

    async def worker():
        await fetch(1)

    # ---- nobody hears of the error

    async def forgotten():
        asyncio.create_task(worker())
        await asyncio.sleep(0.05)

    async def kept():
        global task
        task = asyncio.create_task(worker())
        await asyncio.sleep(0.05)

    async def second_of_two():
        try:
            await asyncio.gather(fetch(1), worker())
        except TimeoutError:
            pass

    async def outlived_its_timeout():
        try:
            await asyncio.wait_for(asyncio.shield(fetch(1, 0.05)), 0.001)
        except TimeoutError:
            await asyncio.sleep(0.1)

    # ---- somebody does

    async def awaited():
        task = asyncio.create_task(worker())
        await asyncio.sleep(0.01)
        try:
            await task
        except TimeoutError:
            return "timed out"

    async def logged_by_a_callback():
        task = asyncio.create_task(worker())
        task.add_done_callback(lambda t: logging.error("worker failed", exc_info=t.exception()))
        await asyncio.sleep(0.01)

    async def cancelled():
        task = asyncio.create_task(asyncio.sleep(10))
        await asyncio.sleep(0)
        task.cancel()
        await asyncio.sleep(0)

    async def in_a_group():
        try:
            async with asyncio.TaskGroup() as group:
                group.create_task(worker())
                group.create_task(worker())
        except* TimeoutError:
            print("timed out")

    # ---- gather(return_exceptions=True)

    async def in_results():
        results = await asyncio.gather(
            *(fetch(i) for i in range(3)),
            return_exceptions=True)
        assert len(results) == 3

    async def in_results_and_raised():
        for result in await asyncio.gather(fetch(1), return_exceptions=True):
            try:
                if isinstance(result, Exception):
                    raise result
            except TimeoutError:
                print("timed out")

    async def in_results_and_logged():
        for result in await asyncio.gather(fetch(1), return_exceptions=True):
            logging.error("fetch failed", exc_info=result)

    async def in_results_on_purpose():
        await asyncio.gather(fetch(1), return_exceptions=True)  # hushed: ignore[TimeoutError]

    async def main():
        if "eager" in sys.argv:
            asyncio.get_running_loop().set_task_factory(asyncio.eager_task_factory)
        for name in sys.argv[1:]:
            if name != "eager":
                await globals()[name]()

    asyncio.run(main())
    """


class AsyncioTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.project = cls.enterClassContext(Project(app=APP))

    def report(self, *names, options=(), env=None):
        proc = self.project.run("--exceptions-only", *options, "app.py", *names, env=env)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.err = proc.stderr
        return self.project.report()

    def test_an_error_that_ends_a_task_nobody_awaits(self):
        for env in {}, {"PYTHONASYNCIODEBUG": "1"}:
            for name, function in [("forgotten", "worker"), ("kept", "worker"), ("second_of_two", "worker"),
                                   ("outlived_its_timeout", "fetch")]:
                with self.subTest(name, env=env):
                    report = self.report(name, env=env)
                    self.assertEqual(hidden(report), {(function, "TimeoutError"): 1})
                    task = next(s for s in report["swallowed"] if s["hidden"])
                    self.assertEqual((task["kind"], task["raised"]["function"]), ("task", "fetch"))
                    self.assertEqual(task["reason"], "ended its asyncio task; the rest of the program kept going")

    def test_an_error_that_somebody_hears_of(self):
        report = self.report("awaited", "logged_by_a_callback", "cancelled", "in_a_group")
        self.assertEqual(hidden(report), {})
        self.assertIn("✓ no swallowed errors", self.err)
        logged = [s["reason"] for s in report["swallowed"] if s["logged"]]
        self.assertEqual(logged, ["ended its asyncio task; logged with traceback"])

    def test_a_crash_is_not_a_task(self):
        proc = self.project.run("app.py", "worker")
        self.assertEqual((proc.returncode, self.project.report()["swallowed"]), (1, []), proc.stderr)

    def test_results_of_gather(self):
        report = self.report("in_results", "in_results_and_raised", "in_results_and_logged")
        self.assertEqual(hidden(report), {})
        self.assertEqual(report["summary"]["returned_as_results"], 1)
        self.assertIn("no swallowed errors found, but\n! 1 error was returned as a result, and never raised or logged\n",
                      self.err)
        self.assertNotIn("✓", self.err)
        at = {s["caught"]["function"]: s["caught"]["line"] for s in report["swallowed"] if s["kind"] == "gather"}
        lines = self.project.read("app.py").splitlines()
        self.assertEqual(lines[at["in_results"] - 1].strip(), "results = await asyncio.gather(")
        self.assertEqual(set(at), {"in_results", "in_results_and_logged"})

    def test_results_of_an_eager_gather(self):
        for name in "in_results", "forgotten":
            with self.subTest(name):
                self.assertEqual(self.report("eager", name)["summary"], self.report(name)["summary"])

    def test_results_of_gather_with_strict(self):
        report = self.report("in_results", "in_results_and_raised", "in_results_and_logged", options=["--strict"])
        self.assertEqual(hidden(report), {("in_results", "TimeoutError"): 1})

    def test_accepted_results_of_gather(self):
        for options in [], ["--strict"]:
            report = self.report("in_results_on_purpose", options=options)
            self.assertEqual((hidden(report), report["summary"]["returned_as_results"]), ({}, 0))
            self.assertEqual(accepted(report), {("in_results_on_purpose", "TimeoutError"): "comment"})
            self.assertIn("✓ no new swallowed errors", self.err)

    def test_import_hushed(self):
        self.project.write("imported.py", "import hushed\n" + self.project.read("app.py"))
        proc = self.project.python("imported.py", "forgotten", "in_results")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        report = self.project.report()
        self.assertEqual(hidden(report), {("worker", "TimeoutError"): 1})
        self.assertEqual(report["summary"]["returned_as_results"], 1)
        self.assertIn("Task exception was never retrieved", proc.stderr)  # asyncio's own message still comes


if __name__ == "__main__":
    unittest.main()
