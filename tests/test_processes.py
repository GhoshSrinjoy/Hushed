"""Processes the program starts: the report says what it did not see."""
import multiprocessing
import os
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


class WorkerTests(unittest.TestCase):
    def test_multiprocessing(self):
        with Project(app="""\
                import multiprocessing, sys
                from concurrent.futures import ProcessPoolExecutor

                def work(text):
                    try:
                        return int(text)
                    except Exception:
                        return 0

                def process(context):
                    child = context.Process(target=work, args=["x"])
                    child.start()
                    child.join()

                def pool(context):
                    with context.Pool(2) as pool:
                        pool.map(work, "xyz")

                def executor(context):
                    with ProcessPoolExecutor(1, mp_context=context) as executor:
                        executor.submit(work, "x").result()

                if __name__ == "__main__":
                    context = multiprocessing.get_context(sys.argv[1])
                    process(context)
                    pool(context)
                    executor(context)
                """) as p:
            for method in multiprocessing.get_all_start_methods():
                with self.subTest(method):
                    proc = p.run("--exceptions-only", "app.py", method)
                    self.assertEqual(proc.returncode, 0, proc.stderr)
                    self.assertEqual(not_watched(p.report()), {("worker process", "process"): 1,
                                                               ("worker process", "pool"): 2,
                                                               ("worker process", "executor"): 1})
                    self.assertIn("! 2 worker processes were not watched; started by pool (app.py:", proc.stderr)

    @unittest.skipUnless(hasattr(os, "fork"), "needs os.fork")
    def test_fork(self):
        with Project(app="""\
                import os

                def work():
                    try:
                        int("x")
                    except Exception:
                        pass

                child = os.fork()
                work()
                if child:
                    os.waitpid(child, 0)
                print("parent" if child else "child")
                """) as p:
            for how in "run", "python":
                with self.subTest(how):
                    if how == "python":
                        p.write("app.py", "import hushed\n" + p.read("app.py"))
                    proc = getattr(p, how)("app.py")
                    self.assertEqual((proc.returncode, proc.stdout), (0, "child\nparent\n"), proc.stderr)
                    self.assertEqual(proc.stderr.count("hushed: "), 1, proc.stderr)
                    self.assertEqual(not_watched(p.report()), {("forked process", "<module>"): 1})
                    self.assertEqual(p.report()["summary"]["hidden_errors"], 1)


if __name__ == "__main__":
    unittest.main()
