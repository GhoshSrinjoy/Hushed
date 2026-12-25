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

    def test_errors_that_come_and_go_while_the_first_is_being_handled(self):
        helpers = """\
            def look_up(table, key):
                try:
                    try:
                        return table[key]
                    except TypeError:   # another type, so the KeyError goes on from here
                        return None
                except KeyError:
                    return None
            """
        self.assertEqual(hidden(report("""\
            import helpers

            def own_code():
                try:
                    int("x")
                except Exception:
                    try:
                        try:
                            {}["key"]
                        except TypeError:
                            pass
                    except KeyError:
                        pass

            def library_code():
                try:
                    int("x")
                except Exception:
                    helpers.look_up({}, "key")

            def made_from_it():
                try:
                    int("x")
                except Exception as e:
                    try:
                        {}["key"]
                    except KeyError:
                        try:
                            raise RuntimeError("no default either") from e
                        except RuntimeError:
                            pass

            own_code()
            library_code()
            made_from_it()
            """, helpers=helpers)), {("own_code", "ValueError"): 1, ("library_code", "ValueError"): 1,
                                    ("made_from_it", "ValueError"): 1})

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

    def test_the_first_error_is_raised_when_the_fallback_fails_too(self):
        got = report("""\
            def primary():
                raise ValueError("no such user")

            def fallback():
                raise OSError("the cache is empty")

            def load():
                try:
                    return primary()
                except ValueError as e:
                    try:
                        return fallback()
                    except Exception:
                        raise e     # and the traceback says what happened "during handling"

            def handles_it():
                try:
                    load()
                except ValueError as e:
                    return str(e)

            def drops_it():
                try:
                    load()
                except Exception:
                    pass

            handles_it()
            drops_it()
            """)
        self.assertEqual({(s["type"], s["caught"]["function"], s["hidden"]) for s in got["swallowed"]},
                         {("ValueError", "handles_it", False), ("ValueError", "drops_it", True)})

    def test_what_led_to_an_error_is_lost_when_it_is_raised_again_in_another_handler(self):
        """Python then shows the other error as the one that was being handled, in place of what was there."""
        got = report("""\
            import logging

            def load():
                raise FileNotFoundError("settings.json")

            def broad():
                try:
                    load()
                except Exception:
                    raise RuntimeError("no settings")

            def its_type():
                try:
                    load()
                except FileNotFoundError:
                    raise RuntimeError("no settings")

            def in_the_end():
                try:
                    load()
                finally:
                    raise RuntimeError("no settings")

            def names_the_cause():
                try:
                    load()
                except Exception as e:
                    raise RuntimeError("no settings") from e

            def hides_it():
                try:
                    load()
                except Exception:
                    raise RuntimeError("no settings") from None

            def start(settings):
                try:
                    settings()
                except Exception as first:
                    try:
                        raise TimeoutError("no server either")
                    except Exception:
                        raise first

            for settings in broad, its_type, in_the_end, names_the_cause, hides_it:
                try:
                    start(settings)
                except Exception:
                    logging.exception("could not start")
            """)
        self.assertEqual(hidden(got), {("broad", "FileNotFoundError"): 1, ("in_the_end", "FileNotFoundError"): 1})
        lost = "raised another error{}; it was lost when that one was raised again"
        reasons = {s["caught"]["function"]: s["reason"] for s in got["swallowed"] if s["type"] == "FileNotFoundError"}
        self.assertEqual(reasons, {
            "broad": "`except Exception` " + lost.format(" without `from`"),
            "its_type": "`except FileNotFoundError` " + lost.format(" without `from`"),
            "in_the_end": "a `finally` block " + lost.format("")})

    def test_clean_ups_that_fail_too(self):
        """`ExitStack` raises an error again while it handles others, and puts back what led to it."""
        self.assertEqual(hidden(report("""\
            import contextlib
            import logging

            def close(name):
                raise OSError(f"can't close the {name}")

            def work():
                with contextlib.ExitStack() as stack:
                    stack.callback(close, "file")
                    stack.callback(close, "socket")
                    raise ValueError("the work failed")

            try:
                work()
            except Exception:
                logging.exception("failed")     # shows all three
            """)), {})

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
