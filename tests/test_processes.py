"""Programs that the program starts: the report says what it did not see."""
import sys
import unittest

from support import Project

if sys.version_info < (3, 12):
    raise unittest.SkipTest("hushed needs Python 3.12+")


def not_watched(report):
    return {(n["what"], n["started"]["function"]): n["count"] for n in report["not_watched"]}


class SubprocessTests(unittest.TestCase):
    def test_python_programs_of_the_user(self):
        with Project(app="""\
                import os, subprocess, sys

                HERE = os.path.dirname(os.path.abspath(__file__))
                PYTHON = sys.executable

                def run(*command, **options):
                    subprocess.run(command, check=True, stdout=subprocess.DEVNULL, **options)

                def script():
                    for _ in range(2):
                        subprocess.run([PYTHON, "-u", "job.py", "--fast"], cwd=HERE)

                def script_in_a_shell():
                    subprocess.run(f'"{PYTHON}" -X utf8 job.py', shell=True, cwd=HERE)

                def script_in_a_folder():
                    subprocess.check_output([PYTHON, os.path.join("tools", "report.py")], cwd=HERE)

                def module():
                    subprocess.run([PYTHON, "-um", "tools.report"], cwd=HERE)

                def package():
                    subprocess.run([PYTHON, "-m", "tools"], cwd=HERE)

                def code():
                    subprocess.run([PYTHON, "-c", "pass"])

                def others():
                    run(PYTHON, "--version")
                    run(PYTHON, "-m", "json.tool", "data.json", cwd=HERE)
                    run(PYTHON, "watches_itself.py", cwd=HERE, stderr=subprocess.DEVNULL)
                    run(PYTHON, "-m", "hushed", "run", "job.py", cwd=HERE, stderr=subprocess.DEVNULL)

                script()
                script_in_a_shell()
                script_in_a_folder()
                module()
                package()
                code()
                others()
                """, job="", watches_itself="import hushed\n") as p:
            p.write("tools/report.py", "")
            p.write("tools/__main__.py", "")
            p.write("data.json", "{}")
            for how in "run", "python":
                with self.subTest(how):
                    if how == "python":
                        p.write("app.py", "import hushed\n" + p.read("app.py"))
                    proc = getattr(p, how)("app.py")
                    self.assertEqual(proc.returncode, 0, proc.stderr)
                    self.assertEqual(not_watched(p.report()), {
                        ("python job.py", "script"): 2,
                        ("python job.py", "script_in_a_shell"): 1,
                        ("python tools/report.py", "script_in_a_folder"): 1,
                        ("python -m tools.report", "module"): 1,
                        ("python -m tools", "package"): 1,
                        ("python -c", "code"): 1,
                    })
                    self.assertIn("no swallowed errors found, but\n! `python job.py` ran 2 times and was not watched; "
                                  "started by script (app.py:", proc.stderr)
                    self.assertNotIn("✓", proc.stderr)


if __name__ == "__main__":
    unittest.main()
