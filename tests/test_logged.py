"""Errors whose traceback is logged by something the handler calls, not by the handler itself."""
import sys
import textwrap
import unittest

from support import Project, hidden

if sys.version_info < (3, 12):
    raise unittest.SkipTest("hushed needs Python 3.12+")

APP = """\
    import logging, sys, threading, traceback
    import plugins, tracker

    log = logging.getLogger("app")

    def fail(text="x"):
        return int(text)

    def note(error):
        log.error("something failed", exc_info=error)

    def quietly(error):
        logging.getLogger("app.details").debug("something failed", exc_info=error)

    def by_a_helper():
        try:
            fail()
        except Exception as e:
            note(e)

    def by_a_helper_that_is_switched_off():
        try:
            fail()
        except Exception as e:
            quietly(e)

    def by_an_error_tracker():
        try:
            fail()
        except Exception:
            tell_the_tracker()

    def tell_the_tracker():
        tracker.capture_exception()

    def by_an_error_tracker_given_the_error():
        try:
            fail()
        except Exception as e:
            send(e)

    def send(error):
        tracker.capture_exception(error)

    def after_the_loop():
        failed = []
        for text in "ab":
            try:
                fail(text)
            except Exception as e:
                failed.append(e)
        for error in failed:
            traceback.print_exception(error)

    def without_its_traceback():
        try:
            fail()
        except Exception as e:
            show(e)

    def show(error):
        text = traceback.format_exception_only(error)
        assert "ValueError" in text[-1]

    def by_the_library():
        plugins.run(fail)

    def as_the_librarys_own_error():
        plugins.run_wrapped(fail)

    def killed_a_thread():
        thread = threading.Thread(target=fail)
        thread.start()
        thread.join()

    for name, function in list(globals().items()):
        if name.startswith(("by_", "after_", "without_", "as_", "killed_")):
            function()
    """
PLUGINS = """\
    import logging

    class PluginError(Exception):
        pass

    def run(plugin):
        try:
            plugin()
        except Exception as e:
            handle(e)

    def handle(error):
        logging.getLogger("plugins").error("a plugin failed", exc_info=error)

    def run_wrapped(plugin):
        try:
            try:
                plugin()
            except Exception as e:
                raise PluginError("a plugin failed") from e
        except PluginError as e:
            handle(e)
        except Exception:
            pass
    """
TRACKER = """\
    def capture_exception(error=None):
        pass   # sends it somewhere
    """
HIDDEN = {
    ("by_a_helper_that_is_switched_off", "ValueError"): 1,
    ("without_its_traceback", "ValueError"): 1,
    ("Thread._bootstrap_inner", "ValueError"): 1,
}
LOGGED = {"by_a_helper", "by_an_error_tracker", "by_an_error_tracker_given_the_error", "after_the_loop",
          "run", "run_wrapped"}


class LoggedTests(unittest.TestCase):
    def test_every_case(self):
        with Project(app=APP) as p:
            p.library("plugins.py", PLUGINS)
            p.library("tracker.py", TRACKER)
            for options in [], ["--exceptions-only"]:
                with self.subTest(options=options):
                    proc = p.run(*options, "app.py")
                    self.assertEqual(proc.returncode, 0, proc.stderr)
                    self.check(p.report())
            p.write("app.py", "import hushed\n" + textwrap.dedent(APP))
            proc = p.python("app.py")
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.check(p.report())

    def check(self, report):
        self.assertEqual(hidden(report), HIDDEN)
        logged = {s["caught"]["function"]: s for s in report["swallowed"]
                  if s["reason"].endswith("logged with traceback")}
        self.assertEqual(set(logged), LOGGED)
        self.assertEqual({s["type"] for s in logged.values()}, {"ValueError"})
        self.assertEqual(logged["after_the_loop"]["count"], 2)
        self.assertEqual(logged["by_a_helper"]["reason"], "`except Exception` logged with traceback")
        self.assertEqual(logged["by_a_helper"]["handler"]["verdict"], "fallback")  # as the source says

    def test_a_test_runner(self):
        with Project(shop='''\
                def total(prices):
                    return sum(prices)

                def price(text):
                    try:
                        return int(text)
                    except Exception:
                        return 0
                ''', test_shop='''\
                import unittest
                from shop import price, total

                class ShopTests(unittest.TestCase):
                    def test_works(self):
                        self.assertEqual(price("free"), 0)

                    def test_fails(self):
                        self.assertEqual(total([1]), 2)

                    def test_breaks(self):
                        total(["x"])

                    def test_is_skipped(self):
                        self.skipTest("not today")

                    @unittest.expectedFailure
                    def test_is_known_to_fail(self):
                        self.assertEqual(1, 2)

                    def test_has_parts(self):
                        for i in range(3):
                            with self.subTest(i=i):
                                self.assertEqual(i, 0)
                ''') as p:
            proc = p.run("-m", "unittest", "test_shop")
            self.assertEqual(proc.returncode, 1, proc.stderr)
            self.assertIn("FAILED (failures=3, errors=1, skipped=1, expected failures=1)", proc.stderr)
            self.assertEqual(hidden(p.report()), {("price", "ValueError"): 1})

    def test_logged_before_it_was_dropped(self):
        with Project(app="""\
                import logging

                def step():
                    try:
                        int("x")
                    except ValueError:
                        logging.exception("step failed")
                        raise

                try:
                    step()
                except Exception:
                    pass
                """) as p:
            p.run("app.py")
            self.assertEqual(hidden(p.report()), {})


if __name__ == "__main__":
    unittest.main()
