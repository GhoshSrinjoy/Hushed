# Changelog

## 0.3.0 (2026-12-25)

First release as `hushed`.

- `hushed run` runs a script or module unchanged and reports every error that was raised and then
  swallowed: where it was raised, where it was caught, and what the `except` block did with it.
  It also reports time per function and the functions that never ran.
- Only broad handlers (a bare `except:`, `except Exception`, `except BaseException`) count as
  swallowing an error; a handler for specific types expected it, so it counts as caught on purpose.
  Handlers inside libraries are judged by the same rules, read from the library's source (including
  frozen standard library modules).
- Errors that a library expects are on purpose too: a framework's own (`raise HTTPException(404)`,
  `abort(404)`, `Http404`), the types that the program registered a function for
  (`@app.errorhandler(NoSuchItem)`), and the ones that cancel a task in asyncio, Trio or anyio.
- The report counts each swallowed error once, with how often it happened in all, and lists the
  functions that never ran in the script's own file (in every watched file with `--all`).
- `--strict` also counts an error that a handler for a specific type silently ignored
  (`except ConnectionError: return None`) or `contextlib.suppress` dropped. `hushed analyze --strict`
  lists such handlers.
- An error counts as logged when its traceback was really written, also when a helper, a framework
  (Flask, `unittest`, ...) or an error tracker did it for the handler.
- Errors in asyncio tasks and in the tasks of pools: one that ended a task whose result nobody read counts
  as swallowed. One that the code got as a value (`gather(return_exceptions=True)`, `future.exception()`,
  a pool's `error_callback`) is listed when nothing raised or logged it.
- Exception groups: each `except*` clause answers for the errors it got, and a group counts as logged when all
  of its errors were.
- An error that led to another one is listed when no traceback shows it any more: raising the second one again
  in the handler of a third replaces what it came from, unless that was named with `from`.
- `multiprocessing` and `ProcessPoolExecutor` workers and forked children are watched as well, and what
  happened there is in the same report. An error that ended a worker process counts as swallowed when
  nothing looked at its exit code.
- The report names the Python programs that ran your code and weren't watched, because `subprocess` started
  them, instead of ending in "no swallowed errors". The same goes for errors that were caught in code whose
  source can't be read. When it does end that way, it says how many files and processes it watched.
- Reads programs in zip files, and the syntax of Python 3.12 to 3.15.
- `--include` watches any folder, also one in `site-packages`.
- Accept errors you know about: `# hushed: ignore` on an `except` line (or `# hushed: ignore[OSError]`
  for some types only), or a baseline of everything reported today (`--write-baseline`, `--baseline`),
  so that only new errors count.
- `pytest --hushed` reports the errors that the code under test swallowed, and the test each one happened
  in; `--hushed-fail` fails the run. It works with pytest-xdist.
- `import hushed` at the top of a program gives the same report when the program exits, without
  changing how it is started. Options are environment variables (`HUSHED_JSON`, `HUSHED_ALL`, ...),
  and `HUSHED=0` turns it off.
- `hushed analyze` reads source files without running them and lists functions with their
  complexity, and the `except` blocks that can hide errors.
- `--json` writes either report as JSON; `--fail-on-swallowed` turns swallowed errors into a
  failing exit code for CI.
- Written in Rust (PyO3, stable ABI), so one wheel per platform covers Python 3.12 and later.
  No runtime dependencies. A program starts about 3 ms later; a call takes about 0.1 µs longer, an error
  less than 1 µs.
- Replaces the earlier `analyzer.py` and `rich_logger.py` tools.
