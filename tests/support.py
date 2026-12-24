"""Shared test helpers: run the `hushed` command the way a user would."""
import glob
import json
import os
import subprocess
import sys
import tempfile
import textwrap

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
FIXTURES = os.path.join(ROOT, "tests", "fixtures")
EXAMPLES = os.path.join(ROOT, "examples")

# Run from an empty folder, so `python -m hushed` imports the installed package rather than the
# source checkout. When the Rust part was built into the checkout (`maturin develop`), use that.
_WORK = tempfile.TemporaryDirectory(prefix="hushed-tests-")
ENV = {**os.environ, "PYTHONIOENCODING": "utf-8", "PYTHONDONTWRITEBYTECODE": "1", "NO_COLOR": "1"}
ENV.pop("FORCE_COLOR", None)
if glob.glob(os.path.join(ROOT, "hushed", "_native*")):
    ENV["PYTHONPATH"] = os.pathsep.join(filter(None, [ROOT, os.environ.get("PYTHONPATH")]))


def hushed(*args, env=None, cwd=None):
    """Run `python -m hushed ARGS...` and return the finished process."""
    return python("-m", "hushed", *args, env=env, cwd=cwd)


def python(*args, env=None, cwd=None):
    """Run `python ARGS...` and return the finished process."""
    return subprocess.run([sys.executable, *args], cwd=cwd or _WORK.name, env={**ENV, **(env or {})},
                          capture_output=True, text=True, encoding="utf-8")


class Project:
    """A temporary folder of Python files to run. Use it as a context manager."""

    def __init__(self, **files):
        self.files = files

    def __enter__(self):
        self._tmp = tempfile.TemporaryDirectory(prefix="hushed-project-")
        self.path = self._tmp.name
        for name, source in self.files.items():
            self.write(name + ".py", source)
        return self

    def __exit__(self, *exc):
        self._tmp.cleanup()

    def write(self, name, source):
        path = os.path.join(self.path, name)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w", encoding="utf-8") as f:
            f.write(textwrap.dedent(source))

    def read(self, name):
        with open(os.path.join(self.path, name), encoding="utf-8") as f:
            return f.read()

    def report(self, name="report.json"):
        return json.loads(self.read(name))["run"]

    def run(self, *args, env=None):
        """`hushed run ARGS...` in the folder, with a JSON report; return the finished process."""
        return hushed("run", "--json", "report.json", *args, env=env, cwd=self.path)

    def python(self, *args, env=None):
        """`python ARGS...` in the folder; `import hushed` writes a JSON report."""
        return python(*args, env={"HUSHED_JSON": "report.json", **(env or {})}, cwd=self.path)


def hidden(report):
    """{(function that caught it, exception type): count} of the swallowed errors in a report."""
    return {(s["caught"]["function"], s["type"]): s["count"] for s in report["swallowed"] if s["hidden"]}


def accepted(report):
    """{(function that caught it, exception type): what accepted it}"""
    return {(s["caught"]["function"], s["type"]): s["accepted"] for s in report["swallowed"] if s["accepted"]}
