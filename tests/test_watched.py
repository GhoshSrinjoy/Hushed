"""Which code is watched, and what the report says when that is less than the user may think."""
import os
import sys
import unittest

from support import Project, hidden

if sys.version_info < (3, 12):
    raise unittest.SkipTest("hushed needs Python 3.12+")

KIT = """\
    def price(text):
        try:
            return float(text)
        except Exception:
            return None
    """
JOB = "import kit\nkit.price('x')\n"
FOUND = {("price", "ValueError"): 1}


class WatchedTests(unittest.TestCase):
    def setUp(self):
        self.project = self.enterContext(Project(job=JOB))

    def run_job(self, *options, env=None, folder):
        env = {**self.project._env, **(env or {})}
        env["PYTHONPATH"] = os.pathsep.join([folder, env["PYTHONPATH"]])
        proc = self.project.run(*options, "job.py", env=env)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        return hidden(self.project.report()), proc.stderr

    def test_installed_packages_only_when_named(self):
        inside = os.path.join(self.project.path, ".venv", "lib", "site-packages")
        outside = os.path.join(self.project._library, "dist-packages")
        for folder in inside, outside:
            with self.subTest(folder=folder):
                self.project.write(os.path.join(folder, "kit", "__init__.py"), KIT)
                found, err = self.run_job(folder=folder)
                self.assertEqual(found, {})
                self.assertIn("✓ no swallowed errors  (1 file watched)\n", err)
                found, err = self.run_job("--include", os.path.join(folder, "kit"), folder=folder)
                self.assertEqual(found, FOUND)
                self.assertIn("caught  price  kit/__init__.py:4", err)
                self.assertEqual(self.run_job("--include", folder, folder=folder)[0], FOUND)
                self.assertEqual(self.project.report()["files"], ["job.py", "kit/__init__.py"])

    def test_include_one_file(self):
        self.project.library("kit.py", KIT)
        self.project.library("kit2.py", "from kit import price\nprice('y')\n")
        self.project.write("job.py", JOB + "import kit2\n")
        file = os.path.join(self.project._library, "kit.py")
        self.assertEqual(self.run_job("--include", file, folder=self.project._library)[0], {("price", "ValueError"): 2})
        self.assertEqual(self.project.report()["files"], ["job.py", "kit.py"])

    def test_part_of_the_standard_library(self):
        self.project.write("job.py", "import json\ntry:\n    json.loads('?')\nexcept ValueError:\n    pass\n")
        package = os.path.dirname(__import__("json").__file__)
        self.run_job("--include", package, folder=package)
        self.assertIn("decoder.py", self.project.report()["files"])
        self.run_job(folder=package)
        self.assertEqual(self.project.report()["files"], ["job.py"])

    def test_script_in_an_installed_package(self):
        script = os.path.join(self.project._library, "site-packages", "tool", "main.py")
        self.project.write(script, "try:\n    1 / 0\nexcept Exception:\n    pass\n")
        proc = self.project.run(script)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(hidden(self.project.report()), {("<module>", "ZeroDivisionError"): 1})

    def test_no_such_folder(self):
        proc = self.project.run("--include", "scr", "job.py")
        self.assertEqual((proc.returncode, proc.stderr), (2, "hushed: can't watch 'scr': no such folder\n"))
        self.project.write("job.py", "import hushed\nprint('done')\n")
        proc = self.project.python("job.py", env={"HUSHED_INCLUDE": "scr"})
        self.assertEqual((proc.returncode, proc.stdout), (0, "done\n"))
        self.assertIn("hushed: can't watch 'scr': no such folder\n", proc.stderr)
        self.assertIn("✓ no swallowed errors  (1 file watched)\n", proc.stderr)

    def test_nothing_was_watched(self):
        self.project.write("data.json", "{}\n")
        proc = self.project.run("-m", "json.tool", "data.json")
        self.assertEqual(proc.stdout, "{}\n")
        self.assertIn("no swallowed errors found, but\n! none of the code that ran was watched; name its folder "
                      "with --include\n", proc.stderr)
        self.assertEqual(self.project.report()["files"], [])


if __name__ == "__main__":
    unittest.main()
