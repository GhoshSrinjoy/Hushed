"""What `pytest --hushed` does: watch the tests, and report after them."""
import importlib.metadata
import json
import os
import tomllib
from pathlib import Path

import pytest


def start(config, options):
    try:
        from hushed._native import Suite, running
    except ImportError:
        raise pytest.UsageError("hushed: the compiled part is missing") from None
    if running():
        return  # under `hushed run -m pytest`, which reports
    try:
        suite = Suite(
            [str(config.rootpath), *installed(config.rootpath), *options.hushed_include],
            strict=options.hushed_strict,
            show_all=options.hushed_all,
            json=options.hushed_json,
            baseline=None if options.hushed_write_baseline else options.hushed_baseline,
            write_baseline=options.hushed_write_baseline,
        )
    except (ValueError, RuntimeError) as e:
        raise pytest.UsageError(f"hushed: {e}") from None
    fail = options.hushed_fail and not options.hushed_write_baseline  # what was written is accepted
    config.pluginmanager.register(Watching(config, suite, fail), "hushed-suite")


def installed(project):
    """Where the project's own code is when it is installed, because that is what the tests import then: in
    site-packages after `pip install .` or with tox, or the source folder of an editable install. A project
    is found by its name, or because the installer wrote down (in direct_url.json) where it came from."""
    try:
        with open(project / "pyproject.toml", "rb") as f:
            named = [importlib.metadata.distribution(tomllib.load(f)["project"]["name"])]
    except (OSError, ValueError, LookupError, TypeError, ImportError):
        named = []
    found = set()
    for dist in [*named, *importlib.metadata.distributions()]:
        try:
            origin = json.loads(dist.read_text("direct_url.json") or "{}")
        except ValueError:
            continue
        source = path_of(origin.get("url", ""))
        if dist not in named and not (source and overlap(source, project)):
            continue
        if source and origin.get("dir_info", {}).get("editable"):
            found.add(source)
            continue
        files = [f for f in dist.files or () if f.suffix == ".py" and f.parts[0] != ".."]
        packages = {f.parent for f in files if f.name == "__init__.py"}
        for f in files:  # its outermost package, or the file itself if it isn't in one
            found.add(Path(dist.locate_file(next((p for p in reversed(f.parents) if p in packages), f))))
    return [str(p) for p in sorted(found) if p.exists()]


def path_of(url):
    """The path in a file: URL, or None if it's another one."""
    if not url.startswith("file:"):
        return None
    from urllib.parse import unquote, urlsplit  # takes a while to load, and is rarely needed

    server, path = urlsplit(url).netloc, unquote(urlsplit(url).path)
    if os.name == "nt":
        path = f"//{server}{path}" if server else path.lstrip("/")  # not /C:/src
    return Path(path)


def overlap(a, b):
    """Is one of these paths inside the other?"""
    a, b = Path(os.path.realpath(a)), Path(os.path.realpath(b))
    return a.is_relative_to(b) or b.is_relative_to(a)


class Watching:
    """Watches a test run and reports. With pytest-xdist, the tests run in worker processes, which send
    what they saw to the main one."""

    def __init__(self, config, suite, fail):
        self.config = config
        self.suite = suite
        self.fail = fail
        self.lines = []
        self.lost_workers = 0

    @pytest.hookimpl(hookwrapper=True, tryfirst=True)
    def pytest_runtest_protocol(self, item):
        # the file of a doctest is the code itself, not a test
        self.suite.test(item.nodeid, str(item.path) if isinstance(item, pytest.Function) else None)
        yield
        self.suite.test(None)

    @pytest.hookimpl(optionalhook=True)
    def pytest_testnodedown(self, node):
        records = getattr(node, "workeroutput", {}).get("hushed")
        if records:
            self.suite.merge(records)
        else:
            self.lost_workers += 1

    @pytest.hookimpl(trylast=True)  # after the fixtures were torn down
    def pytest_sessionfinish(self, session, exitstatus):
        if hasattr(self.config, "workeroutput"):
            self.config.workeroutput["hushed"] = self.suite.export()
            return
        try:
            swallowed, self.lines = self.suite.finish(int(exitstatus), self.lost_workers, self.shows_symbols())
        except ValueError as e:  # a file that can't be written
            swallowed, self.lines = 1, [[(f"hushed: {e}", "red")]]
        if self.fail and swallowed and session.exitstatus == pytest.ExitCode.OK:
            session.exitstatus = pytest.ExitCode.TESTS_FAILED

    def pytest_terminal_summary(self, terminalreporter):
        terminalreporter.section("hushed")
        for line in self.lines:
            for text, style in line:
                markup = {name.replace("dim", "light"): True for name in style.split()}
                terminalreporter.write(text, **markup)
            terminalreporter.write_line("")

    def shows_symbols(self):
        """Can the terminal show the report's symbols? An old Windows code page can't."""
        reporter = self.config.pluginmanager.get_plugin("terminalreporter")
        stream = getattr(getattr(reporter, "_tw", None), "_file", None)
        try:
            "─✗✓←×·".encode(getattr(stream, "encoding", None) or "utf-8")
        except (UnicodeError, LookupError):
            return False
        return True
