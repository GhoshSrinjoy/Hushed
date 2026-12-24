# The report

## Reading `hushed run`

The report has up to seven parts, written to stderr after the script ends.

**Status line.** One of:

- `finished normally in 0.31s`
- `exited with code N in 0.31s`: the script called `sys.exit(N)`
- `crashed in 0.31s: ValueError: ... at function (file.py:12)`: the line in your code nearest to
  where the uncaught error was raised. Python's usual traceback is printed above the report.
- `interrupted after 0.31s`: Ctrl+C

**Swallowed errors.** Errors that were caught and then lost, see [below](#when-an-error-counts-as-swallowed).
The headline counts each error once (the same type, raised and caught at the same lines) and, when
a loop repeated some of them, how often they happened in all: `4 errors were swallowed, 900 times
in all`. It adds "(the run looked fine)" when the script finished with exit code 0, because nothing
outside hushed would have shown a problem. Each entry looks like this:

```text
  ValueError: could not convert string to float: 'N/A'  ×12
      raised  price  pipeline.py:32
      caught  price  pipeline.py:33  ← `except Exception` only printed the message; traceback lost
```

- Errors with the same type, the same **raised** line and the same **caught** line are grouped;
  `×12` means it happened twelve times. The message is the first one.
- **raised** is the line in your code where the error appeared. For an error from a library or
  from C code (`int("x")`, `json.loads(...)`), it's the line in your code that made the call.
- **caught** is the `except` clause that actually matched. Python itself reports the first clause
  of a `try`, so hushed works out which clause applies from the exception's class.
- With [`pytest --hushed`](pytest.md), **in** names the test the error happened in.

**Returned as results.** Errors that your code got as a value and that nothing raised or logged after
that: from `asyncio.gather(..., return_exceptions=True)`, from the `exception()` of a
`concurrent.futures` future, or in the `error_callback` of a `multiprocessing` pool. hushed can't tell what
the code did with them, so it lists them without counting them as swallowed.

**Not watched.** Processes the program started that hushed did not see into: Python programs of yours
started with `subprocess`, and a forked child that was still running at the end. Errors swallowed there
are not in the report, so it doesn't end in a "✓ no swallowed errors". The same goes for a run in which
none of the code that ran was in a [watched folder](commands.md#which-code-is-watched). The workers of
`multiprocessing` and `ProcessPoolExecutor` and other forked children [are watched](how-it-works.md#other-processes),
and what happened there is in this report.

**Caught on purpose.** Errors that were expected or handled visibly (caught by a handler for a
specific type, logged with a traceback, or suppressed), counted on one line. Use `--all` to list
them in the same format.

**Time per function.** The slowest named functions (top 10, or `--top N`). Each time includes the
calls the function makes. A recursive function is counted once, from its outermost call. Time a
generator or coroutine spends suspended doesn't count. The times of several processes are added up.

**Never ran.** Functions defined in the script's own file that were never called. With `--all`,
those in every watched file: a big program rarely uses all of its code, so that list is long.
Functions decorated with `@overload` or `@abstractmethod` are left out.

## When an error counts as swallowed

An error is *swallowed* when it was caught and the program carried on without it. hushed then reads
whatever caught it.

Only a **broad** handler can swallow an error: a bare `except:`, or `except Exception` or
`except BaseException` (alone or in a tuple). A handler for specific types (`except KeyError:`,
`except (OSError, ValueError):`) expected that error, so it counts as caught on purpose, whatever it
does with it. `except FileNotFoundError: return None` is how Python code checks for an optional
file, not a hidden failure.

| What caught it | The report says | Listed as |
| --- | --- | --- |
| a broad `except` that only skips the error (`pass`, `continue`, `break`, a string or `...`) or goes on with an empty value (returns or assigns `None`, `0`, `""`, `[]`, `{}`, `set()`, ...) | silently ignored | swallowed |
| a broad `except` that calls `print(...)`, `sys.stdout.write` or `sys.stderr.write` | only printed the message; traceback lost | swallowed |
| a broad `except` that calls `.error()`, `.warning()`, `.info()`, `.debug()`, `.critical()`, `.log()` or `warnings.warn()` without `exc_info` | logged the message only; traceback lost | swallowed |
| a broad `except` that does anything else (returns a default, appends to a list, ...) | took a fallback path | swallowed |
| any of these for specific exception types (`except KeyError: value = default`) | the same words | caught on purpose, except [with `--strict`](#strict) |
| an `except` that calls `.exception()`, passes `exc_info=...`, or uses `traceback.print_exc()` / `format_exc()` / `print_exception()` / `format_exception()` or `capture_exception()` | logged with traceback | caught on purpose |
| any handler, when a function it called logged or printed the traceback ([more](#logged-by-something-else)) | logged with traceback | caught on purpose |
| an `except` with a `raise` that didn't run this time | did not reach its `raise` this time | swallowed if the clause is broad |
| a `finally` block that runs `return`, `break` or `continue` (which discards the error) | dropped by a `finally` block | swallowed |
| a `with` block whose context manager suppressed it (`contextlib.suppress`, ...) | suppressed by a `with` block | caught on purpose, except `suppress` [with `--strict`](#strict) |
| the thread machinery: the error ended a thread while the rest of the program kept going | killed its thread | swallowed |
| `multiprocessing`: the error ended a worker process | killed its worker process | swallowed; caught on purpose if the program looked at the `exitcode` of the process |
| asyncio: the error ended a task, and nothing awaited the task or logged the error | ended its asyncio task | swallowed |
| a pool (`ThreadPoolExecutor`, `ProcessPoolExecutor`, `multiprocessing.pool`), which keeps the error of a task until someone asks for the result | kept as the result of a pool task; nothing read it | swallowed; not listed if `result()` or `get()` raised it, because then it is followed from there |
| `asyncio.gather(..., return_exceptions=True)`, `exception()` of a future, the `error_callback` of a pool | returned as a result by `gather(return_exceptions=True)`, ... | returned as a result, or swallowed [with `--strict`](#strict); caught on purpose if the code then raised or logged it |
| library code: the standard library, a framework, `concurrent.futures`, ... | caught inside library code, then why | by the same rules, read from the library's source |

Handlers in library code are judged like yours. A library function that calls your code in a
`try: ... except Exception: pass` has swallowed your error. `Mapping.get()` catching your
`__getitem__`'s `KeyError` has not. When a library's source can't be read, the error is listed as caught
on purpose.

An error in a task is often invisible: with `asyncio.create_task(sync())` and no `await`, asyncio at
best prints "Task exception was never retrieved", when it gets around to deleting the task. The same
goes for the second error in `await asyncio.gather(a(), b())`, which only raises the first. These have
no `except` block, so the report shows the last line the error passed as **left** instead of
**caught**.

### Logged by something else

A handler often leaves the logging to a helper, and in a web framework or a test runner the handler
isn't even yours:

```python
except Exception as e:
    report_problem(e)               # calls log.error(..., exc_info=e) somewhere
```

So hushed also looks at what happened. An error counts as logged when its traceback was written by
`logging`, `traceback`, `rich` or `loguru`, or when it was handed to an error tracker's
`capture_exception()`, whichever function did that and also if it was later: after a loop that
collected the errors, for example. A log message that wasn't written, because its level is switched
off, doesn't count.

### Never reported

- an error that is re-raised, or turned into another error (`raise NewError(...) from e`): it is
  still visible, and the new error is followed instead. If a library turned your error into its own
  and dropped that one before your code saw it, your error is the one listed;
- an error that crashes the script: that's the crash on the status line;
- an error that pytest or `unittest` caught: the test failed, was skipped or expected the error
  (`pytest.raises`), and they say so themselves;
- `StopIteration`, `StopAsyncIteration` and `GeneratorExit`, which are control flow, and `sys.exit()` in a
  thread or a worker process, which only ends that one.

### Strict

Naming a type says that the error was expected. It doesn't say that ignoring it was right:

```python
def pay(card):
    try:
        return charge(card)
    except ConnectionError:
        return None                 # the payment failed, and nobody will know
```

Narrowing `except Exception` to `except ConnectionError` satisfies a linter, and the error is lost just the
same. With `--strict` (or `HUSHED_STRICT=1`), an error counts as swallowed whatever its type when your
code

- ignored it silently: the handler only skips it or goes on with an empty value, as in the first row of
  the table above, or
- dropped it with `contextlib.suppress`, or
- got it [as a result](#reading-hushed-run), for example from `asyncio.gather(..., return_exceptions=True)`,
  and never raised or logged it.

A handler that does anything about the error still counts as on purpose: it logs or prints it, returns
or assigns a real default, or returns `False` (that is how a check says no). Library code is judged as
usual, because catching specific errors is part of how it works.

## Accepting errors you know about

Some errors are swallowed for a good reason, and an existing project may swallow many that you can't
fix today. Accepted errors don't count as swallowed: they don't fail a build, and the report only
counts them (`--all` lists them).

**One handler: a comment.** Put `# hushed: ignore` on the line the report names after `caught`:

```python
try:
    settings = json.load(open("settings.json"))
except Exception:  # hushed: ignore[OSError]
    settings = {}
```

- `# hushed: ignore[OSError]` accepts only the types it names and their subclasses. A missing file is
  fine here, but a broken one still shows up. Separate several types with commas.
- `# hushed: ignore` accepts every error.
- It can follow another comment: `# noqa: BLE001  # hushed: ignore`.
- It works on an `except` clause, on the `return` of a `finally` block that drops an error, on a call to
  `gather()` or `exception()`, and on the line where an error left its asyncio task.
  `hushed analyze` leaves out `except` blocks that accept every error.

**Everything there is today: a baseline.** Write the errors of one run to a file, commit it, and only
new ones count from then on:

```bash
hushed run --write-baseline hushed-baseline.json job.py
hushed run --baseline hushed-baseline.json --fail-on-swallowed job.py
```

The file names each error by its type and the functions that raised and caught it. It has no line
numbers or messages, so moving code around doesn't bring an error back. Another type, or the same type
from another function, is a new error. When you have fixed some, write the file again.

The file names are relative to the watched folder, so read a baseline with the same kind of command
that wrote it.

## Reading `hushed analyze`

For each file: a header with counts, a table of functions, and the `except` blocks that can hide
errors. These are judged by the same rules as above, without running anything.

| Column | Meaning |
| --- | --- |
| `line` | where the `def` is |
| `function` | qualified name, e.g. `Shop.total` or `main.<locals>.helper`; `async` is shown in front |
| `args` | parameter names, with `*`, `*args` and `**kwargs` as written |
| `complexity` | McCabe complexity: 1 + each `if`/`elif`, conditional expression, `for`, `while`, `except` clause, `assert`, `match` case, comprehension `for`/`if`, and each `and`/`or`. Above 10 it's highlighted. |
| `returns` | `value` if it returns a value, `yields` for a generator, `none` otherwise |
| `docstring` | whether the function has one |

With `-v` the report also lists the `print()` calls and the assigned variable names of each function.

## JSON format

`--json FILE` writes the same information for tools. Both commands write an object with `tool`
(`"hushed"`), `version`, and then `run` or `files`.

### `hushed run --json`

```json
{
  "tool": "hushed",
  "version": "0.3.0",
  "run": {
    "target": "examples/pipeline.py",
    "status": "ok",
    "exit_code": 0,
    "seconds": 0.0123,
    "timing": true,
    "error": null,
    "error_at": null,
    "swallowed": [
      {
        "type": "ValueError",
        "message": "could not convert string to float: 'N/A'",
        "count": 1,
        "raised": {"file": "pipeline.py", "line": 32, "function": "price"},
        "caught": {"file": "pipeline.py", "line": 33, "function": "price"},
        "kind": "except",
        "hidden": true,
        "logged": false,
        "accepted": null,
        "handler": {
          "line": 33, "scope": "price", "catches": "Exception", "broad": true,
          "verdict": "printed", "clause": "except Exception", "accepts": [], "hides_errors": true
        },
        "reason": "`except Exception` only printed the message; traceback lost"
      }
    ],
    "not_watched": [],
    "processes": 1,
    "functions": [{"function": "main", "file": "pipeline.py", "line": 38, "calls": 1, "seconds": 0.0004}],
    "never_ran": [],
    "files": ["pipeline.py"],
    "summary": {"hidden_errors": 3, "returned_as_results": 0, "accepted": 0, "caught_on_purpose": 0}
  }
}
```

| Field | Meaning |
| --- | --- |
| `status` | `"ok"`, `"exit"`, `"crash"` or `"interrupted"` |
| `exit_code` | the exit code hushed returns, without `--fail-on-swallowed` |
| `timing` | `false` with `--exceptions-only`; `functions` and `never_ran` are then empty |
| `never_ran` | functions that never ran, in the script's own file (in every watched file with `--all`) |
| `error`, `error_at` | for a crash: the error, and where in your code it was raised |
| `swallowed[].kind` | `"except"`, `"with"`, `"finally"`, `"thread"`, `"process"`, `"task"`, `"pool"`, `"gather"`, `"future"`, `"callback"`, `"library"`, or `"unknown"` when the source couldn't be read |
| `swallowed[].caught` | what stopped the error; for a `"task"` the last line it passed, for `"gather"` and `"future"` the call that returned it, for a `"callback"` the function that got it |
| `swallowed[].hidden` | `true` for swallowed errors, `false` for errors that were accepted or caught on purpose |
| `swallowed[].logged` | `true` if its traceback was logged or printed at least once |
| `swallowed[].accepted` | `"comment"` or `"baseline"` for an accepted error, else `null` |
| `swallowed[].handler` | the `except` clause that caught it (also in library code); `verdict`, what its own code does, is one of `ignored`, `printed`, `logged-message`, `logged`, `fallback`, `reraised`, and `accepts` lists the types its `# hushed: ignore` comment names (`"*"` for all) |
| `swallowed[].tests` | only with `pytest --hushed-json`: the tests it happened in, in order; empty when it happened outside a test |
| `not_watched[]` | processes that weren't watched: `what` (a command like `"python job.py"`, `"worker process"` or `"forked process"`, with `", still running"` after it when that is why), `count`, and where they were `started` |
| `processes` | how many processes were watched, with the program's own |
| `files` | the watched files that ran code |
| `summary` | how many errors were swallowed (`hidden_errors`), returned as results and never raised or logged, accepted, and caught on purpose |

Locations use paths relative to the watched folder. Times are in seconds.

### `hushed analyze --json`

```json
{
  "tool": "hushed",
  "version": "0.3.0",
  "files": [
    {
      "path": "examples/pipeline.py",
      "functions": [
        {"qualname": "price", "line": 30, "first_line": 30, "is_async": false, "args": ["record"],
         "complexity": 2, "returns": "value", "docstring": false, "decorators": []}
      ],
      "handlers": [
        {"line": 33, "scope": "price", "catches": "Exception", "broad": true, "verdict": "printed",
         "clause": "except Exception", "accepts": [], "hides_errors": true}
      ],
      "prints": [[34, "price"], [42, "main"]],
      "variables": {"<module>": ["ROWS"], "load_settings": ["f"], "price": ["e"], "main": ["records", "settings", "total"]},
      "error": null
    }
  ]
}
```

`first_line` is the line of the first decorator when there is one. `error` is set, and everything
else is empty, when a file can't be read or has a syntax error.
