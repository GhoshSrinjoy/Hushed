"""`pytest --hushed`: which test each error was swallowed in."""
import importlib.metadata
import importlib.util
import json
import os
import sys
import textwrap
import unittest
from pathlib import Path

from support import Project, hidden, python

if sys.version_info < (3, 12):
    raise unittest.SkipTest("hushed needs Python 3.12+")
if not importlib.util.find_spec("pytest"):
    raise unittest.SkipTest("needs pytest")

# an installed hushed registers its plugin; from a source checkout it has to be named
PLUGIN = [] if importlib.metadata.entry_points(group="pytest11", name="hushed") else ["-p", "pytest_hushed"]
SHOP = """\
    import json

    def load_rates():
        try:
            with open("no-such-file.json") as f:
                return json.load(f)
        except Exception:
            return {}

    def price(text):
        try:
            return float(text)
        except Exception as e:
            print("bad price:", e)
            return 0.0

    def total(cart):
        return sum(price(p) for p in cart)

    def lookup(rates, name):
        try:
            return rates[name]
        except KeyError:
            return None

    RATES = load_rates()
    """
TESTS = """\
    import threading
    import unittest

    import pytest
    from shop import RATES, lookup, price, total

    def test_total():
        assert total(["1", "2.5"]) == 3.5

    @pytest.mark.parametrize("text", ["free", "n/a", "1"])
    def test_price(text):
        assert price(text) >= 0

    def test_lookup():
        assert lookup(RATES, "EUR") is None

    def broken():
        raise ValueError("in a thread")

    def test_thread():
        thread = threading.Thread(target=broken)
        thread.start()
        thread.join()

    def test_raises():
        with pytest.raises(TypeError):
            total(5)

    def test_skipped():
        pytest.skip("not today")

    @pytest.mark.xfail
    def test_known_to_fail():
        assert total(["free"]) == 1

    class OldTests(unittest.TestCase):
        def test_skipped(self):
            self.skipTest("not today")

        @unittest.expectedFailure
        def test_known_to_fail(self):
            self.assertEqual(total([]), 1)
    """
FAILING = """\
    import unittest
    from shop import total

    def test_fails():
        assert total(["1"]) == 2

    def test_breaks():
        total(5)

    class OldTests(unittest.TestCase):
        def test_fails(self):
            self.assertEqual(total(["1"]), 2)
    """
KIT = """\
    def price(text):
        try:
            return float(text)
        except Exception:
            return None
    """
HIDDEN = {("price", "ValueError"): 3, ("load_rates", "FileNotFoundError"): 1, ("Thread._bootstrap_inner", "ValueError"): 1}


class PytestTests(unittest.TestCase):
    def setUp(self):
        self.project = self.enterContext(Project(shop=SHOP, test_shop=TESTS))
        self.project.write("pytest.ini", "[pytest]\npythonpath = .\nfilterwarnings = ignore\n")

    def pytest(self, *args, env=None):
        """Run pytest in the project; return its exit code, output and hushed's part of it."""
        env = {"PYTHONPATH": self.project._env["PYTHONPATH"], "PYTEST_ADDOPTS": "", **(env or {})}
        proc = python("-m", "pytest", *PLUGIN, "-q", "-p", "no:cacheprovider", *args, env=env, cwd=self.project.path)
        self.assertNotIn("INTERNALERROR", proc.stdout + proc.stderr)
        _, _, report = proc.stdout.partition("= hushed =")
        return proc.returncode, proc.stdout + proc.stderr, report.split("\n===")[0]

    def report(self, *args, env=None):
        code, out, text = self.pytest("--hushed-json", "report.json", *args, env=env)
        self.assertEqual(code, 0, out)
        return self.project.report(), text

    def test_names_the_tests(self):
        report, text = self.report()
        self.assertEqual(hidden(report), HIDDEN)
        tests = {s["caught"]["function"]: s["tests"] for s in report["swallowed"]}
        self.assertEqual(tests, {
            "price": ["test_shop.py::test_price[free]", "test_shop.py::test_price[n/a]", "test_shop.py::test_known_to_fail"],
            "load_rates": [],
            "Thread._bootstrap_inner": ["test_shop.py::test_thread"],
            "lookup": ["test_shop.py::test_lookup"],
            "test_raises": ["test_shop.py::test_raises"],
        })
        self.assertIn("✗ 3 errors were swallowed, 5 times in all (the tests passed)\n", text)
        self.assertIn("      in      test_shop.py::test_price[free] and 2 more tests\n", text)
        self.assertIn("      in      no test: while importing or tidying up\n", text)
        self.assertIn("  + 2 errors were caught on purpose; show them with --hushed-all", text)

    def test_failing_tests_are_not_swallowed_errors(self):
        self.project.write("test_shop.py", FAILING)
        code, out, text = self.pytest("--hushed", "--hushed-all")
        self.assertEqual(code, 1)
        self.assertIn("3 failed", out)
        self.assertIn("✗ 1 error was swallowed\n  FileNotFoundError", text)
        self.assertNotIn("Caught on purpose", text)
        self.assertNotIn("the tests passed", text)

    def test_does_nothing_unless_asked(self):
        code, out, _ = self.pytest()
        self.assertEqual((code, "hushed" in out), (0, False), out)
        self.project.write("conftest.py", "import sys\n\ndef pytest_unconfigure():\n    assert 'hushed' not in sys.modules\n")
        self.assertEqual(self.pytest()[0], 0)

    def test_fail(self):
        self.assertEqual(self.pytest("--hushed-fail")[0], 1)
        self.project.write("test_shop.py", "def test_nothing():\n    pass\n")
        code, _, text = self.pytest("--hushed-fail")
        self.assertEqual(code, 0)
        self.assertIn("no swallowed errors found, but\n! only the tests were watched, not the code they test; "
                      "name its folder with --hushed-include\n", text)
        self.project.write("test_shop.py", "from shop import total\n\ndef test_nothing():\n    assert total([]) == 0\n")
        self.project.write("shop.py", "def total(cart):\n    return sum(cart)\n")
        code, _, text = self.pytest("--hushed-fail")
        self.assertEqual(code, 0)
        self.assertIn("✓ no swallowed errors  (2 files watched)\n", text)

    def test_strict(self):
        self.assertEqual(hidden(self.report("--hushed-strict")[0]), {**HIDDEN, ("lookup", "KeyError"): 1})

    def test_baseline(self):
        code, out, _ = self.pytest("--hushed-write-baseline", "known.json", "--hushed-fail")
        self.assertEqual(code, 0, out)
        self.assertIn("wrote 3 swallowed errors to ", out)
        options = "--hushed-baseline", "known.json", "--hushed-fail"
        code, _, text = self.pytest(*options)
        self.assertEqual(code, 0)
        self.assertIn("✓ no new swallowed errors", text)
        self.project.write("test_shop.py", textwrap.dedent(TESTS) + textwrap.dedent("""
            def test_something_new():
                try:
                    int("x")
                except Exception:
                    pass
            """))
        code, _, text = self.pytest(*options)
        self.assertEqual(code, 1)
        self.assertIn("✗ 1 error was swallowed (the tests passed)\n", text)
        code, out, _ = self.pytest("--hushed-baseline", "no-such-file.json")
        self.assertEqual(code, 4)
        self.assertIn("ERROR: hushed: can't read the baseline no-such-file.json: ", out)

    def test_code_outside_the_rootdir(self):
        self.project.library("engine.py", """\
            def start():
                try:
                    return 1 / 0
                except Exception:
                    return None
            """)
        self.project.write("test_shop.py", "import engine\n\ndef test_engine():\n    assert engine.start() is None\n")
        self.assertEqual(self.report()[0]["swallowed"], [])
        report, _ = self.report("--hushed-include", self.project._library)
        self.assertEqual(hidden(report), {("start", "ZeroDivisionError"): 1})
        code, out, _ = self.pytest("--hushed-include", "scr")
        self.assertEqual(code, 4)
        self.assertIn("ERROR: hushed: can't watch 'scr': no such folder", out)

    def installed(self, name, origin, broken=False):
        """Run a test of `kit`, which is installed as package `name` from `origin`; return the errors found
        and the report."""
        site = os.path.join(self.project._library, "site-packages")
        info = os.path.join(site, name + "-1.0.dist-info")
        self.project.write(os.path.join(info, "METADATA"), f"Metadata-Version: 2.1\nName: {name}\nVersion: 1.0\n")
        self.project.write(os.path.join(info, "RECORD"), f"kit/__init__.py,,\nkit/price.py,,\n{name}-1.0.dist-info/METADATA,,\n")
        self.project.write(os.path.join(info, "direct_url.json"), "{" if broken else json.dumps(origin))
        self.project.write(os.path.join(site, "kit", "__init__.py"), "from kit.price import price\n")
        self.project.write(os.path.join(site, "kit", "price.py"), KIT)
        self.project.write(os.path.join("tests", "__init__.py"), "")
        self.project.write(os.path.join("tests", "help.py"), "from kit import price\n")
        self.project.write(os.path.join("tests", "test_kit.py"), "from tests.help import price\n\ndef test_price():\n    assert price('x') is None\n")
        path = os.pathsep.join([site, self.project._env["PYTHONPATH"]])
        report, text = self.report("tests", env={"PYTHONPATH": path})
        return hidden(report), text

    def test_the_project_is_installed(self):
        here = Path(self.project.path)
        for origin in {"url": here.as_uri(), "dir_info": {}}, {"url": (here / "dist" / "x.whl").as_uri(), "archive_info": {}}:
            with self.subTest(origin=origin):
                found, text = self.installed("shopkit", origin)
                self.assertEqual(found, {("price", "ValueError"): 1})
                self.assertIn("caught  price  kit/price.py:4", text)
        self.project.write("pyproject.toml", "[project]\nname = 'ShopKit'\nversion = '1.0'\n")
        self.assertEqual(self.installed("shopkit", {})[0], {("price", "ValueError"): 1})

    def test_another_project_is_installed(self):
        elsewhere = Path(self.project._library, "checkout").as_uri()
        note = "! only the tests were watched, not the code they test; name its folder with --hushed-include\n"
        for origin, broken in ({"url": elsewhere, "dir_info": {}}, False), ({"url": "https://example.com/x.whl"}, False), ({}, True):
            with self.subTest(origin=origin, broken=broken):
                found, text = self.installed("other", origin, broken)
                self.assertEqual(found, {})
                self.assertIn("no swallowed errors found, but\n" + note, text)

    def test_editable_install_from_another_folder(self):
        checkout = os.path.join(self.project._library, "checkout")
        self.project.write(os.path.join(checkout, "src", "kit2.py"), KIT)
        self.project.write("pyproject.toml", "[project]\nname = 'shopkit'\nversion = '1.0'\n")
        self.project._env["PYTHONPATH"] = os.pathsep.join([os.path.join(checkout, "src"), self.project._env["PYTHONPATH"]])
        self.project.write("test_shop.py", "from kit2 import price\n\ndef test_price():\n    assert price('x') is None\n")
        self.installed("shopkit", {"url": Path(checkout).as_uri(), "dir_info": {"editable": True}})
        path = os.pathsep.join([os.path.join(self.project._library, "site-packages"), self.project._env["PYTHONPATH"]])
        report, text = self.report("test_shop.py", env={"PYTHONPATH": path})
        self.assertEqual(hidden(report), {("price", "ValueError"): 1})
        self.assertIn("caught  price  src/kit2.py:4", text)

    def test_doctests(self):
        self.project.write("shop.py", 'def double(x):\n    """\n    >>> double(2)\n    4\n    """\n    return x * 2\n')
        code, out, text = self.pytest("--hushed", "--doctest-modules", "shop.py")
        self.assertEqual(code, 0, out)
        self.assertIn("✓ no swallowed errors  (1 file watched)\n", text)

    def test_errors_in_a_conftest(self):
        self.project.write("conftest.py", "import shop\n")  # imported before pytest_configure runs
        self.assertEqual(hidden(self.report()[0]), HIDDEN)

    def test_under_hushed_run(self):
        proc = self.project.run("--exceptions-only", "-m", "pytest", *PLUGIN, "-q", "--hushed")
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertNotIn("= hushed =", proc.stdout)  # one report, not two
        self.assertEqual(hidden(self.project.report()), HIDDEN)

    def test_import_hushed_in_the_code(self):
        self.project.write("shop.py", "import hushed\n" + self.project.read("shop.py"))
        report, text = self.report()
        self.assertEqual(hidden(report), HIDDEN)

    def test_old_code_page(self):
        code, out, text = self.pytest("--hushed", env={"PYTHONIOENCODING": "cp1252"})
        self.assertEqual(code, 0, out)
        self.assertIn("x 3 errors were swallowed, 5 times in all (the tests passed)\n", text)

    def test_worker_processes(self):
        self.project.write("test_shop.py", """\
            import multiprocessing
            from concurrent.futures import ProcessPoolExecutor
            from multiprocessing.connection import Client, Listener

            import pytest
            from shop import price

            def serve(address):
                with Listener(address) as listener:
                    while True:
                        with listener.accept() as connection:
                            text = connection.recv()
                            if text is None:
                                return
                            connection.send(price(text))

            @pytest.fixture(scope="module")
            def server():
                context = multiprocessing.get_context("spawn")
                with Listener(("localhost", 0)) as free:
                    address = free.address
                process = context.Process(target=serve, args=[address])
                process.start()

                def ask(text):
                    while True:
                        try:
                            with Client(address) as connection:
                                connection.send(text)
                                return text and connection.recv()
                        except ConnectionRefusedError:   # it isn't there yet
                            pass
                yield ask
                ask(None)
                process.join()

            def test_first(server):
                assert server("1.5") == 1.5

            def test_second(server):
                assert server("two") == 0

            def test_third(server):
                assert server("three") == 0

            def test_own_pool():
                with ProcessPoolExecutor(1) as executor:
                    assert executor.submit(price, "four").result() == 0
            """)
        report, text = self.report()
        found = next(s for s in report["swallowed"] if s["caught"]["function"] == "price")
        self.assertEqual((found["count"], found["tests"]), (3, [
            "test_shop.py::test_second", "test_shop.py::test_third", "test_shop.py::test_own_pool"]))
        self.assertEqual((report["processes"], report["not_watched"]), (3, []))

    @unittest.skipUnless(importlib.util.find_spec("xdist"), "needs pytest-xdist")
    def test_xdist(self):
        report, text = self.report("-n", "2")
        once = {**hidden(report)}
        workers = once.pop(("load_rates", "FileNotFoundError"))  # every worker process imports the code
        self.assertIn(workers, (1, 2))
        self.assertEqual(once, {k: n for k, n in HIDDEN.items() if k[0] != "load_rates"})
        tests = next(s["tests"] for s in report["swallowed"] if s["caught"]["function"] == "price")
        self.assertEqual(sorted(tests), ["test_shop.py::test_known_to_fail", "test_shop.py::test_price[free]",
                                         "test_shop.py::test_price[n/a]"])
        self.assertEqual(self.pytest("-n", "2", "--hushed-fail")[0], 1)
        self.project.write("test_shop.py", "import os\n\ndef test_crash():\n    os._exit(1)\n")
        code, out, text = self.pytest("-n", "1", "--max-worker-restart", "0", "--hushed")
        self.assertEqual(code, 1, out)
        self.assertIn("no swallowed errors found, but\n! a worker process of pytest-xdist crashed", text)


if __name__ == "__main__":
    unittest.main()
