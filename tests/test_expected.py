"""The broad handlers of a framework expect some types of errors: its own, and those that the program registered a
function for. Those aren't swallowed."""
import sys
import unittest

from support import Project, hidden

if sys.version_info < (3, 12):
    raise unittest.SkipTest("hushed needs Python 3.12+")

# another library, that the framework is built on
WIRE = """\
    class HTTPError(Exception):
        pass

    class LineDropped(Exception):  # the framework has never heard of it
        pass

    def abort(code):
        raise HTTPError(code)

    def call():
        raise LineDropped("no answer")
    """
WEB = """\
    from wire import HTTPError

    class Finish(Exception):
        pass

    def answer(view):
        try:
            return view()
        except Exception as e:
            return f"error: {e}"
    """
VIEWS = """\
    import wire
    from web.app import Finish, answer

    class NoSuchItem(wire.HTTPError):
        pass

    class Broken(Exception):
        pass

    def finish():
        raise Finish

    def abort():
        wire.abort(404)

    def no_such_item():
        raise NoSuchItem("spam")

    def several():
        raise ExceptionGroup("several", [Finish(), NoSuchItem("spam")])

    def line_dropped():
        wire.call()

    def broken():
        raise Broken("a bug")

    def divided():
        return 1 / 0

    def several_and_a_bug():
        raise ExceptionGroup("several", [Finish(), Broken("a bug")])

    def get_all():
        for view in finish, abort, no_such_item, several, line_dropped, broken, divided, several_and_a_bug:
            answer(view)
    """
# how frameworks look for the function that the program registered for an error
LOOKUPS = """\
    class Flask:
        def __init__(self, handlers):
            self.error_handler_spec = {"shop": {}, None: {404: {}, None: handlers}}

        def _find_error_handler(self, e, blueprints):
            handlers = self.error_handler_spec[None][None]
            return next((handlers[c] for c in type(e).__mro__ if c in handlers), None)

    class Falcon:
        __slots__ = ("_error_handlers",)

        def __init__(self, handlers):
            self._error_handlers = handlers

        def _find_error_handler(self, ex):
            handlers = self._error_handlers
            return next((handlers[c] for c in type(ex).__mro__ if c in handlers), None)

    class Sanic:
        def __init__(self, handlers):
            self.cached_handlers = {(c, None): handler for c, handler in handlers.items()}

        def _full_lookup(self, exception, route_name=None):
            for c in type(exception).__mro__:
                if handler := self.cached_handlers.get((c, None)):
                    return handler
                self.cached_handlers[c, None] = None

    def _lookup_exception_handler(exc_handlers, exc):  # Starlette
        return next((exc_handlers[c] for c in type(exc).__mro__ if c in exc_handlers), None)

    def answer(view, lookup):
        try:
            return view()
        except Exception as e:
            handler = lookup(e)
            return handler(e) if handler else "error"
    """
REGISTERED = """\
    import sys
    from lookups import Falcon, Flask, Sanic, _lookup_exception_handler, answer

    class NoSuchItem(Exception):
        pass

    class Broken(Exception):
        pass

    def no_such_item():
        raise NoSuchItem("spam")

    def no_such_key():
        return {}["spam"]

    def broken():
        raise Broken("a bug")

    def sorry(e):
        return "sorry"

    handlers = {404: sorry, NoSuchItem: sorry, LookupError: sorry}
    if "everything" in sys.argv:
        handlers[Exception] = sorry
    lookups = {
        "flask": lambda e: Flask(handlers)._find_error_handler(e, ()),
        "falcon": lambda e: Falcon(handlers)._find_error_handler(e),
        "sanic": lambda e: Sanic(handlers)._full_lookup(e),
        "starlette": lambda e: _lookup_exception_handler(handlers, e),
    }
    for view in no_such_item, no_such_key, broken:
        answer(view, lookups[sys.argv[1]])
    """


class ExpectedErrors(unittest.TestCase):
    def project(self, **files):
        p = Project(**files)
        self.enterContext(p)
        p.library("wire.py", WIRE)
        p.library("web/__init__.py", "")
        p.library("web/app.py", WEB)
        p.library("lookups.py", LOOKUPS)
        return p

    def test_the_ones_that_a_library_knows(self):
        in_a_worker = """\
            import multiprocessing, views

            if __name__ == "__main__":
                worker = multiprocessing.Process(target=views.get_all)
                worker.start()
                worker.join()
            """
        p = self.project(views=VIEWS, app="import views\nviews.get_all()\n", worker=in_a_worker)
        for script in "app.py", "worker.py":
            with self.subTest(script):
                p.run(script)
                report = p.report()
                self.assertEqual(hidden(report), {("answer", "LineDropped"): 1, ("answer", "Broken"): 1,
                                                  ("answer", "ZeroDivisionError"): 1, ("answer", "ExceptionGroup"): 1})
                expected = {(s["raised"]["function"], s["type"]): s["reason"]
                            for s in report["swallowed"] if not s["hidden"]}
                why = "caught inside library code, which expects this type of error"
                self.assertEqual(expected, {("finish", "Finish"): why, ("abort", "HTTPError"): why,
                                            ("no_such_item", "NoSuchItem"): why, ("several", "ExceptionGroup"): why})

    def test_the_ones_that_the_program_registered_a_function_for(self):
        p = self.project(app=REGISTERED)
        for how in "flask", "falcon", "sanic", "starlette":
            # a function for every `Exception` can hide any bug
            for more in [], ["everything"]:
                with self.subTest(how, more=more):
                    p.run("app.py", how, *more)
                    self.assertEqual(hidden(p.report()), {("answer", "Broken"): 1})

    def test_what_happens_after_that(self):
        # the registered function raises the error again, and something that doesn't expect it is next
        p = self.project(app="""\
            from lookups import _lookup_exception_handler, answer
            from web.app import answer as answer_too

            class NoSuchItem(Exception):
                pass

            def no_such_item():
                raise NoSuchItem("spam")

            def not_here(e):
                raise e

            def lookup(e):
                return _lookup_exception_handler({NoSuchItem: not_here}, e)

            def mine():
                try:
                    answer(no_such_item, lookup)
                except Exception:
                    pass

            def view():
                answer(no_such_item, lookup)

            mine()
            answer_too(view)
            """)
        p.run("app.py")
        self.assertEqual([(s["caught"]["function"], s["kind"], s["hidden"]) for s in p.report()["swallowed"]],
                         [("answer", "library", True), ("mine", "except", True)])

    def test_the_programs_own_in_the_same_namespace(self):
        p = self.project(app="""\
            import sys
            sys.path.insert(0, "src")
            import company.shop
            """)
        p.library("company/runner.py", """\
            class Finish(Exception):
                pass

            def run(job):
                try:
                    job()
                except Exception:
                    pass
            """)
        p.write("src/company/shop.py", """\
            from company.runner import Finish, run

            class Broken(Exception):
                pass

            def finish():
                raise Finish

            def broken():
                raise Broken

            run(finish)
            run(broken)
            """)
        p.run("app.py")
        self.assertEqual(hidden(p.report()), {("run", "Broken"): 1})

    def test_cancelling(self):
        p = self.project(app="""\
            import asyncio
            from nursery import Cancelled, run, run_async, serve

            def job():
                raise Cancelled

            def cleans_up():
                failed = ValueError("cleaning up failed")
                try:
                    try:
                        job()
                    finally:
                        raise failed
                except ValueError:
                    try:
                        {}["log"]
                    except KeyError:
                        raise failed  # `Cancelled` led to it, but no traceback says so any more

            def several():
                raise BaseExceptionGroup("cancelled", [Cancelled(), asyncio.CancelledError()])

            async def waits():
                try:
                    await asyncio.sleep(9)
                except Exception:
                    pass

            async def view():
                raise KeyError("spam")

            async def cancels():
                for job in waits, lambda: serve(view):
                    task = asyncio.create_task(run_async(job))
                    await asyncio.sleep(0)
                    task.cancel()
                    await task

            run(job)
            run(several)
            asyncio.run(cancels())
            try:
                cleans_up()
            except ValueError as e:
                print(e)
            """)
        p.library("nursery.py", """\
            import asyncio

            class Cancelled(BaseException):
                pass

            def run(job):
                try:
                    job()
                except BaseException as e:
                    outcome = e

            async def run_async(job):
                try:
                    await job()
                except BaseException as e:
                    outcome = e

            async def serve(view):
                try:
                    await view()
                except Exception:
                    await asyncio.sleep(9)  # it was sending an answer when it was cancelled
            """)
        p.run("app.py")
        self.assertEqual(hidden(p.report()), {})
        self.assertEqual({s["type"] for s in p.report()["swallowed"]},
                         {"Cancelled", "CancelledError", "BaseExceptionGroup", "ValueError", "KeyError"})


if __name__ == "__main__":
    unittest.main()
