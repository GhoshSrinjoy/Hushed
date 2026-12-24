"""Errors raised while another one is being handled, and errors turned into other errors."""
import sys
import unittest

from support import Project, hidden

if sys.version_info < (3, 12):
    raise unittest.SkipTest("hushed needs Python 3.12+")


def report(source, **libraries):
    """Run `source` with these library modules; return the JSON report."""
    with Project(app=source) as p:
        for name, text in libraries.items():
            p.library(name + ".py", text)
        proc = p.run("--exceptions-only", "app.py")
        if proc.returncode:
            raise AssertionError(proc.stderr)
        return p.report()


class ChainTests(unittest.TestCase):
    def test_another_error_in_the_handler_does_not_make_up_for_the_first(self):
        self.assertEqual(hidden(report("""\
            class Lazy:
                def __getattr__(self, name):
                    raise AttributeError(name)

            def save():
                raise ValueError("the data was not saved")

            def notify():
                raise KeyError("no channel")

            def tells_someone():
                try:
                    save()
                except Exception:
                    try:
                        notify()
                    except KeyError:
                        pass

            def looks_for_an_attribute():
                try:
                    save()
                except Exception:
                    hasattr(Lazy(), "close")   # raises an AttributeError, which hasattr catches

            tells_someone()
            looks_for_an_attribute()
            """)), {("tells_someone", "ValueError"): 1, ("looks_for_an_attribute", "ValueError"): 1})

    def test_an_error_that_led_to_the_final_one_is_not_lost(self):
        self.assertEqual(hidden(report("""\
            def step():
                try:
                    try:
                        int("x")
                    except ValueError:
                        {}["y"]
                except KeyError:
                    raise RuntimeError("both failed")

            def raised_from_the_chain():
                try:
                    step()
                except Exception:
                    pass

            def raised_in_a_group():
                errors = []
                for text in "ab":
                    try:
                        int(text)
                    except Exception as e:
                        errors.append(e)
                try:
                    raise ExceptionGroup("all of them", errors)
                except* ValueError:
                    pass

            raised_from_the_chain()
            raised_in_a_group()
            """)), {("raised_from_the_chain", "RuntimeError"): 1})

    def test_raised_again_with_another_traceback(self):
        got = report("""\
            def fail():
                int("x")

            def shorter():
                try:
                    fail()
                except Exception as e:
                    raise e.with_traceback(None)

            def handles_it():
                try:
                    shorter()
                except ValueError as e:
                    return str(e)

            def drops_it():
                try:
                    shorter()
                except Exception:
                    pass

            handles_it()
            drops_it()
            """)
        self.assertEqual(hidden(got), {("drops_it", "ValueError"): 1})
        self.assertEqual([s["raised"]["function"] for s in got["swallowed"]], ["fail", "fail"])

    def test_a_library_that_turns_it_into_another_error(self):
        plugins = """\
            class PluginError(Exception):
                pass

            def call(plugin):
                try:
                    return plugin()
                except Exception as e:
                    raise PluginError("a plugin failed") from e

            def call_all(plugins):
                for plugin in plugins:
                    try:
                        call(plugin)
                    except PluginError:
                        raise
                    except Exception:
                        return None

            def call_quietly(plugin):
                try:
                    call(plugin)
                except (OSError, Exception):
                    pass
            """
        got = report("""\
            import plugins

            def broken():
                raise ValueError("bad")

            def handled():
                try:
                    plugins.call(broken)
                except plugins.PluginError as e:
                    return str(e)

            def dropped():
                try:
                    plugins.call_all([broken])
                except Exception:
                    pass

            handled()
            dropped()
            plugins.call_quietly(broken)
            """, plugins=plugins)
        # in the user's code it's the new error that counts; one that never gets there is not theirs,
        # so what counts is the error they raised, and where the library dropped it
        self.assertEqual(hidden(got), {("dropped", "PluginError"): 1, ("call_quietly", "ValueError"): 1})
        lost = next(s for s in got["swallowed"] if s["type"] == "ValueError")
        self.assertEqual((lost["message"], lost["raised"]["function"]), ("bad", "broken"))
        self.assertEqual(lost["reason"],
                         "caught inside library code: `except (OSError, Exception)` silently ignored")
        turned = next(s for s in got["swallowed"] if s["hidden"] and s["type"] == "PluginError")
        self.assertEqual(turned["raised"]["function"], "dropped")  # the line that called the library


if __name__ == "__main__":
    unittest.main()
