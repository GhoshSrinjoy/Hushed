"""Exception groups: what becomes of the errors in them, and errors in them that nobody raised."""
import sys
import textwrap
import unittest

from support import Project, accepted, hidden

if sys.version_info < (3, 12):
    raise unittest.SkipTest("hushed needs Python 3.12+")

WORK = """\
import asyncio
import contextlib
import logging

def work(*errors):
    raise ExceptionGroup("several jobs failed", errors)

def tell(error):
    logging.error("failed", exc_info=error)

def tell_less(error):
    logging.error("failed", exc_info=(type(error), error, None))

def log(*cases):
    for case in cases:
        try:
            case()
        except Exception:
            logging.exception("failed")

"""


def report(source, *options):
    """Run `source` after `WORK`; return the JSON report."""
    with Project(app=WORK + textwrap.dedent(source)) as p:
        proc = p.run("--exceptions-only", *options, "app.py")
        if proc.returncode:
            raise AssertionError(proc.stderr)
        return p.report()


def clauses(report):
    """{the function: the clause that swallowed something there}"""
    return {s["caught"]["function"]: s["handler"]["clause"] for s in report["swallowed"] if s["hidden"]}


# Trio takes its own frames off a traceback, and `split()` copies the groups in a group
NURSERY = """\
    class Cancelled(BaseException):
        pass

    def run_task(task):
        try:
            task()
        except BaseException as e:
            return e.with_traceback(e.__traceback__.tb_next)

    def nursery(*tasks):
        errors = [e for e in map(run_task, tasks) if e]
        if errors:
            _, rest = BaseExceptionGroup("errors in a nursery", errors).split(Cancelled)
            raise rest
    """


class ExceptStarTests(unittest.TestCase):
    def test_each_clause_answers_for_the_errors_it_got(self):
        source = """\
            def drops_the_second():
                try:
                    work(ValueError(1), KeyError(2))
                except* ValueError:
                    logging.exception("bad value")
                except* Exception:
                    pass

            def drops_the_first():
                try:
                    work(ValueError(1), KeyError(2))
                except* ValueError:
                    pass
                except* Exception:
                    logging.exception("failed")

            def drops_one_that_is_deeper_in_it():
                try:
                    work(ValueError(1), ExceptionGroup("a job of several", [OSError(2), KeyError(3)]))
                except* (ValueError, KeyError):
                    logging.exception("bad value")
                except* Exception:
                    pass

            def drops_nothing():
                try:
                    work(ValueError(1), KeyError(2))
                except* ValueError:
                    logging.exception("bad value")
                except* KeyError:
                    logging.exception("no such key")
                except* Exception:
                    pass

            drops_the_second()
            drops_the_first()
            drops_one_that_is_deeper_in_it()
            drops_nothing()
            """
        broad = {"drops_the_second": "except* Exception", "drops_one_that_is_deeper_in_it": "except* Exception"}
        self.assertEqual(clauses(report(source)), broad)
        self.assertEqual(clauses(report(source, "--strict")), {**broad, "drops_the_first": "except* ValueError"})

    def test_raised_again(self):
        self.assertEqual(hidden(report("""\
            def all_of_it():
                try:
                    work(ValueError(1), KeyError(2))
                except* Exception:
                    print("cleaning up")
                    raise

            def by_its_name():
                try:
                    work(ValueError(1), KeyError(2))
                except* Exception as group:
                    raise group

            def the_ones_no_clause_asked_for():
                try:
                    work(ValueError(1), KeyError(2))
                except* ValueError:
                    logging.exception("bad value")

            def as_another_error():
                try:
                    work(ValueError(1), KeyError(2))
                except* ValueError as group:
                    raise RuntimeError("bad value") from group

            async def fails(n):
                raise ValueError(n)

            async def tasks():
                try:
                    async with asyncio.TaskGroup() as group:
                        group.create_task(fails(1))
                        group.create_task(fails(2))
                except* Exception:
                    raise

            for round in range(5):      # Python uses the memory of the first errors for later ones
                log(all_of_it, by_its_name, the_ones_no_clause_asked_for, as_another_error,
                    lambda: asyncio.run(tasks()))
            """)), {})

    def test_what_goes_on_can_still_be_swallowed(self):
        got = report("""\
            def partly():
                try:
                    work(ValueError(1), KeyError(2))
                except* ValueError:
                    logging.exception("bad value")

            def drops_the_rest():
                try:
                    partly()
                except Exception:
                    pass

            for round in range(5):
                log(drops_the_rest)
            """)
        self.assertEqual(hidden(got), {("drops_the_rest", "ExceptionGroup"): 5})

    def test_a_single_error(self):
        got = report("""\
            def logs_it():
                try:
                    int("x")
                except* ValueError as group:
                    logging.error("bad value", exc_info=group)

            def raises_it():
                try:
                    int("x")
                except* Exception as group:
                    raise group

            def drops_it():
                try:
                    int("x")
                except* Exception:
                    pass

            for round in range(5):
                log(logs_it, raises_it, drops_it)
            """)
        self.assertEqual(hidden(got), {("drops_it", "ValueError"): 5})

    def test_accepted_by_a_comment(self):
        got = report("""\
            def every_type():
                try:
                    work(ValueError(1), KeyError(2))
                except* Exception:  # hushed: ignore[ValueError, LookupError]
                    pass

            def only_one_of_them():
                try:
                    work(ValueError(1), KeyError(2))
                except* Exception:  # hushed: ignore[ValueError]
                    pass

            every_type()
            only_one_of_them()
            """)
        self.assertEqual(accepted(got), {("every_type", "ExceptionGroup"): "comment"})
        self.assertEqual(hidden(got), {("only_one_of_them", "ExceptionGroup"): 1})


class PartsTests(unittest.TestCase):
    def test_split(self):
        got = report("""\
            def logs_both():
                try:
                    work(ValueError(1), KeyError(2))
                except Exception as group:
                    for part in group.split(ValueError):
                        tell(part)

            def logs_one():
                try:
                    work(ValueError(1), KeyError(2))
                except Exception as group:
                    tell(group.subgroup(ValueError))

            def raises_one():
                try:
                    work(ValueError(1), KeyError(2))
                except Exception as group:
                    values, others = group.split(ValueError)
                    raise others    # its traceback shows the whole group, as what was being handled

            def raises_one_later():
                try:
                    work(ValueError(1), KeyError(2))
                except Exception as group:
                    values, others = group.split(ValueError)
                raise others        # nothing shows the ValueError

            for round in range(5):
                log(logs_both, logs_one, raises_one, raises_one_later)
            """)
        self.assertEqual(hidden(got), {("logs_one", "ExceptionGroup"): 5, ("raises_one_later", "ExceptionGroup"): 5})

    def test_logged_one_by_one(self):
        self.assertEqual(hidden(report("""\
            def logs_each():
                try:
                    work(ValueError(1), ExceptionGroup("a job of several", [OSError(2), KeyError(3)]))
                except* Exception as group:
                    todo = [*group.exceptions]
                    while todo:
                        error = todo.pop()
                        if isinstance(error, ExceptionGroup):
                            todo.extend(error.exceptions)
                        else:
                            tell(error)

            def logs_the_first():
                try:
                    work(ValueError(1), KeyError(2))
                except* Exception as group:
                    tell(group.exceptions[0])

            def logs_each_without_its_traceback():
                errors = []
                for text in "xy":
                    try:
                        int(text)
                    except Exception as e:
                        errors.append(e)
                try:
                    work(*errors)
                except* Exception as group:
                    for error in group.exceptions:
                        tell_less(error)

            for round in range(5):
                log(logs_each, logs_the_first, logs_each_without_its_traceback)
            """)), {("logs_the_first", "ExceptionGroup"): 5, ("logs_each_without_its_traceback", "ExceptionGroup"): 5})

    def test_suppress(self):
        source = """\
            def one_of_them():
                with contextlib.suppress(ValueError):
                    work(ValueError(1), KeyError(2))    # the traceback of the KeyError shows both

            def all_of_them():
                with contextlib.suppress(ValueError, KeyError):
                    work(ValueError(1), KeyError(2))

            for round in range(5):
                log(one_of_them, all_of_them)
            """
        self.assertEqual(hidden(report(source)), {})
        self.assertEqual(hidden(report(source, "--strict")), {("all_of_them", "ExceptionGroup"): 5})


class NeverRaisedTests(unittest.TestCase):
    def test_an_error_nobody_raised_is_not_an_earlier_one(self):
        """Python likes to put a new error where the last one was that is gone."""
        got = report("""\
            from concurrent.futures import Future

            def parse(text):
                try:
                    return int(text)
                except Exception:
                    return None

            def collects_errors():
                work(*[ValueError(f"bad row {row}") for row in "1xy2" if parse(row) is None])

            def has_a_cause():
                if parse("x") is None:
                    raise RuntimeError("can't load it") from ValueError("not a number")

            def keeps_it():
                if parse("x") is None:
                    future = Future()
                    future.set_exception(ValueError("not a number"))
                    print("failed", future.exception())

            for round in range(5):
                log(collects_errors, has_a_cause, keeps_it)
            """)
        self.assertEqual(hidden(got), {("parse", "ValueError"): 20})

    def test_errors_without_their_tracebacks(self):
        self.assertEqual(hidden(report("""\
            def collects_errors():
                errors = []
                for text in "xyz":
                    try:
                        int(text)
                    except Exception as e:
                        errors.append(e.with_traceback(None))
                work(*errors)

            for round in range(5):
                log(collects_errors)
            """)), {})


class NurseryTests(unittest.TestCase):
    def test_nurseries_in_a_nursery(self):
        with Project(app="""\
            import logging
            from nursery import nursery

            def fails():
                raise ValueError("bad value")

            def fails_too():
                raise KeyError("spam")

            def child():
                nursery(fails, fails_too)

            def deeper():
                nursery(child, fails)

            def logs(task):
                try:
                    nursery(task)
                except* Exception:
                    logging.exception("failed")

            def drops_some():
                try:
                    nursery(deeper)
                except* ValueError:
                    logging.exception("failed")
                except* Exception:
                    pass

            for _ in range(3):
                logs(child)
                logs(deeper)
                drops_some()
            """) as p:
            p.library("nursery.py", NURSERY)
            p.run("app.py")
            self.assertEqual(hidden(p.report()), {("drops_some", "ExceptionGroup"): 3})
            self.assertEqual({s["caught"]["function"] for s in p.report()["swallowed"]}, {"logs", "drops_some"})


if __name__ == "__main__":
    unittest.main()
