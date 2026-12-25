"""pytest plugin of hushed: `pytest --hushed` reports the errors that the code swallowed while the
tests ran, and in which test.

It is a package of its own because importing `hushed` starts watching. pytest loads this file every
time, so it only has the options; the rest is in `watching`, for when they are used.
"""
import pytest

STARTED = pytest.StashKey()


def pytest_addoption(parser):
    group = parser.getgroup("hushed", "errors swallowed while the tests ran (hushed)")
    add = group.addoption
    add("--hushed", action="store_true",
        help="report the errors that were swallowed, and in which test; the options below imply it")
    add("--hushed-fail", action="store_true", help="fail the run if errors were swallowed")
    add("--hushed-strict", action="store_true",
        help="also count errors that a handler for specific types silently ignored")
    add("--hushed-all", action="store_true", help="also list the errors that were caught on purpose")
    add("--hushed-include", action="append", default=[], metavar="DIR",
        help="also watch the code in DIR (default: the rootdir, and the project if it is installed)")
    add("--hushed-baseline", metavar="FILE", help="accept the errors listed in FILE, so only new ones count")
    add("--hushed-write-baseline", metavar="FILE",
        help="list the errors swallowed in this run in FILE, for --hushed-baseline")
    add("--hushed-json", metavar="FILE", help="also write the report as JSON to FILE")


@pytest.hookimpl(tryfirst=True)
def pytest_load_initial_conftests(early_config):
    start(early_config, early_config.known_args_namespace)  # before a conftest.py imports the code


def pytest_configure(config):
    start(config, config.option)


def start(config, options):
    if STARTED in config.stash or not any(value for name, value in vars(options).items() if name.startswith("hushed")):
        return
    config.stash[STARTED] = True
    from pytest_hushed import watching

    watching.start(config, options)
