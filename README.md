# hushed

[![CI](https://github.com/GhoshSrinjoy/Hushed/actions/workflows/ci.yml/badge.svg)](https://github.com/GhoshSrinjoy/Hushed/actions/workflows/ci.yml)
![Python 3.12+](https://img.shields.io/badge/python-3.12%2B-blue)
[![License: MIT](https://img.shields.io/badge/license-MIT-green)](https://github.com/GhoshSrinjoy/Hushed/blob/main/LICENSE)

**Your tests passed. Your script said it worked. Here's what they hid.**

`hushed` watches a Python program or its tests while they run, and reports every error that was raised
and then swallowed: where it was raised, where it was caught, and what the `except` block did with it.
Your code stays as it is.

```bash
pip install hushed

pytest --hushed          # which of your tests hide an error
hushed run job.py        # what a script didn't tell you
```

It needs Python 3.12 or newer, on Linux, macOS or Windows, and has no dependencies.

## Your tests passed

![pytest -q --hushed examples/shop](https://raw.githubusercontent.com/GhoshSrinjoy/Hushed/main/docs/images/pytest.svg)

In this [small shop](https://github.com/GhoshSrinjoy/Hushed/tree/main/examples/shop), `checkout` sends the
receipt inside `try: ... except Exception: pass`, because a mail server that is down must not stop a sale.
That also hides a bug: no customer has ever got a receipt. The tests only look at what `checkout` returns,
so they are green.

```bash
pytest --hushed-fail                                             # fail when an error was swallowed
pytest --hushed-write-baseline baseline.json                     # accept the ones there are today ...
pytest --hushed-fail --hushed-baseline baseline.json             # ... and fail on new ones only
```

More in [Using hushed with pytest](https://github.com/GhoshSrinjoy/Hushed/blob/main/docs/pytest.md).

## Your script said it worked

![hushed run examples/pipeline.py](https://raw.githubusercontent.com/GhoshSrinjoy/Hushed/main/docs/images/run.svg)

The job prints a total and exits with 0. It also ran without its settings, skipped a broken row, and counted
another one with a price of 0. Put `hushed run` in front of a command to see that:

```bash
hushed run job.py --input data.csv      # run a script; the report goes to stderr
hushed run -m mypackage.tool            # run a module, like python -m
hushed run --fail-on-swallowed job.py   # exit with code 3 if errors were swallowed (for CI)
hushed run --json report.json job.py    # also write the report as JSON
hushed analyze src/                     # list except blocks that can hide errors, without running anything
```

## Or put it in the program: `import hushed`

With `import hushed` as the first line, a program prints the report when it exits, however it is started.
For example, [`examples/quickstart.py`](https://github.com/GhoshSrinjoy/Hushed/blob/main/examples/quickstart.py):

<!-- file: examples/quickstart.py -->
```python
"""Quick start: `import hushed` as the first line, then run the program the usual way.

    python examples/quickstart.py
"""
import hushed  # noqa: F401  (first, so everything after it is watched)

import json


def load_config(path="config.json"):
    try:
        with open(path) as f:
            return json.load(f)
    except Exception:
        return {}  # no config file? carry on with defaults, without a word


def retries(config):
    try:
        return int(config["retries"])
    except KeyError:
        return 3  # a specific, expected error: hushed counts this one as caught on purpose


config = load_config()
print(f"job finished with {retries(config)} retries")
```

<!-- output: python examples/quickstart.py -->
```text
$ python examples/quickstart.py
job finished with 3 retries

── hushed: examples/quickstart.py ──────────────────────────────────
finished normally in 0.00s

✗ 1 error was swallowed (the run looked fine)
  FileNotFoundError: [Errno 2] No such file or directory: 'config.json'
      raised  load_config  quickstart.py:12
      caught  load_config  quickstart.py:14  ← `except Exception` silently ignored
  + 1 error was caught on purpose; show them with HUSHED_ALL=1

Time per function  (includes the calls it makes)
      0.000s  load_config  1 call
      0.000s  retries      1 call
```

`config.json` is missing, and `except Exception` silently fell back to defaults. The `KeyError` in
`retries` was caught by a handler for that very type, so it only counts as caught on purpose.

A whole app with modules and threads, a crash whose real cause was swallowed earlier, and every option are
in [`import hushed`](https://github.com/GhoshSrinjoy/Hushed/blob/main/docs/import-hushed.md).

## What it's good for

- **Tests** that pass because an `except` got in between, and a build that fails when a new one does.
- **Data jobs and scripts** that finish with exit code 0 and half of the rows.
- **Getting rid of `except Exception`.** The report has the types that really occur, so you know what to
  catch instead.
- **Threads, asyncio and process pools**, where an error is easily lost because nobody asks for the result.

A linter can flag `except Exception: pass`, but not say which of those blocks fired, or with what error.
An error tracker only knows what it is told, and a swallowed error isn't told to anyone.

## What counts as swallowed

An error counts as swallowed if a broad handler (a bare `except:`, `except Exception` or
`except BaseException`) caught it and the program carried on without it, for example when the
handler:

- only has `pass`, `continue` or `return None`
- only prints or logs the message, so the traceback is lost
- quietly returns a default

Also swallowed: an error dropped by a `finally` block that returns, an error that killed a thread or a
worker process while the rest of the program kept going, an error in a pool task or asyncio task whose
result nobody read, and the cause of another error that
[no traceback shows any more](https://github.com/GhoshSrinjoy/Hushed/blob/main/docs/report.md#lost-behind-another-error).

A handler for a specific type (`except KeyError:`, `except FileNotFoundError: return None`) expected
that error, so it counts as caught on purpose, whatever it does (unless you ask for `--strict`). So do
errors that are logged with their traceback, and those that a web framework expects, like
`raise HTTPException(404)`. An error that is raised again isn't lost, so it isn't listed. The
[full rules](https://github.com/GhoshSrinjoy/Hushed/blob/main/docs/report.md#when-an-error-counts-as-swallowed)
are in the docs.

An error that you know about and accept can have a `# hushed: ignore` comment.

## Good to know

- It reports what happened in this run. An `except` block that nothing reached isn't in the report;
  `hushed analyze` lists those that could hide something.
- The report comes when the program ends, so it suits tests, scripts and jobs better than a server that
  runs for weeks.
- Threads, asyncio tasks, `multiprocessing` workers and forked children are watched too. Python scripts
  started with `subprocess` aren't, but the report names them.
- It's light: a 1 MB download without dependencies that makes a program start 3 ms later. Timing every
  function adds about 0.1 µs to each call. With `--exceptions-only`, and under pytest, only errors are
  watched, for less than 1 µs each.

## Documentation

- [Getting started](https://github.com/GhoshSrinjoy/Hushed/blob/main/docs/getting-started.md): install, first run, reading the report
- [Using hushed with pytest](https://github.com/GhoshSrinjoy/Hushed/blob/main/docs/pytest.md): the errors your tests don't notice, and which test hid each one
- [`import hushed`](https://github.com/GhoshSrinjoy/Hushed/blob/main/docs/import-hushed.md): using it from inside your program, with examples and their output
- [Examples](https://github.com/GhoshSrinjoy/Hushed/tree/main/examples): runnable programs, each with what it prints
- [Commands](https://github.com/GhoshSrinjoy/Hushed/blob/main/docs/commands.md): every option, exit codes, environment variables
- [The report](https://github.com/GhoshSrinjoy/Hushed/blob/main/docs/report.md): how `except` blocks are judged, and the JSON format
- [Using hushed in CI](https://github.com/GhoshSrinjoy/Hushed/blob/main/docs/ci.md): fail a build when errors are swallowed
- [How it works](https://github.com/GhoshSrinjoy/Hushed/blob/main/docs/how-it-works.md): `sys.monitoring`, the Rust engine, overhead, limitations
- [Development](https://github.com/GhoshSrinjoy/Hushed/blob/main/docs/development.md): building, testing and releasing

## License

MIT, see [LICENSE](https://github.com/GhoshSrinjoy/Hushed/blob/main/LICENSE).

More of my work: [projects](https://ghoshsrinjoy.github.io/projects/) and [machine learning playgrounds](https://ghoshsrinjoy.github.io/spaces/) that run in your browser.
