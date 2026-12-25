# How it works

## Watching without changing anything

hushed uses `sys.monitoring` (PEP 669), the interpreter's monitoring hooks, added in Python 3.12.
That's why it needs 3.12 or newer. It doesn't use decorators, doesn't rewrite your files and
doesn't create copies of them. The script finds everything the way `python script.py` sets it up, so
`__future__` imports, pickling, `if __name__ == "__main__":` and `sys.argv` all behave as usual. hushed
loads no other modules, because that could hide an import that the program forgot.

It listens to these events:

| Event | Used for |
| --- | --- |
| `PY_START` | a function starting: counts calls, and recognises the library functions below |
| `PY_RESUME`, `PY_THROW` | a generator or coroutine resuming |
| `PY_RETURN`, `PY_YIELD`, `PY_UNWIND` | a function finishing, suspending, or exiting with an exception |
| `RAISE` | an exception being raised, or passing through a frame |
| `EXCEPTION_HANDLED` | an exception landing in a handler |
| `RERAISE` | a handler (or `finally`, or a `with` exit) passing the exception on |

An exception is swallowed if it lands in a handler and isn't raised again before it's forgotten, or if
the last function it left was the coroutine of an asyncio task: asyncio catches it there in C code,
which causes no event. hushed then reads the source of whatever caught it (see [the rules](report.md#when-an-error-counts-as-swallowed)).

## Never holding on to an exception

Keeping a reference to an exception would keep its traceback alive, and with it every frame and
local variable along the way. Files would stay open longer, objects would be freed later, and the
program could behave differently. hushed follows each exception by its address only. It tells a
new exception at a reused address apart from the original by checking where that exception's
traceback starts. One that was only made and never raised, for example for an `ExceptionGroup`, has no
traceback, so it isn't taken for an earlier one either.

An error raised while another one is being handled carries that one along (`__context__`,
`__cause__`), so the first one isn't lost: it shows up in the traceback of the second. That only
holds once the second error leaves the handler. If it is caught inside, like the `KeyError` in
`except Exception: try: notify() except KeyError: pass`, the first error is still swallowed. And if the
handler of the second one raises the first one again (`raise e`), it's the second that shows up in the
traceback of the first. It takes the place of what was there before, which can be
[lost](report.md#lost-behind-another-error) that way.

`except*`, `split()` and `contextlib.suppress` make new groups out of a group, and no event says so. hushed
recognises such a part by the traceback that it shares with the whole, and keeps track of which part has
which error: the one that was raised again, logged or left in a handler.

## Library functions it recognises

Some things that decide what became of an error happen without any exception event. hushed notices
them by the library function that does them. When one of these starts, it reads the function's
arguments from its frame. It doesn't replace or wrap anything.

| Function | What it says |
| --- | --- |
| `traceback.TracebackException` | the traceback is being formatted: by `logging`, `traceback.print_exc()`, `unittest`, ... |
| `capture_exception`, `format_exception` and `print_exception` in any library, and `rich.traceback.Traceback.extract` | an error tracker or a logging library has the error |
| `_pytest`'s `ExceptionInfo.from_exc_info` | pytest is reporting the error: a failed test, a skipped one, ... |
| `asyncio.gather`, a future's `exception()` and `set_exception()`, the results of `multiprocessing.pool` | which errors your code got as a value, and where |
| `_find_error_handler`, `_lookup_exception_handler`, `get_exception_handler` and `_full_lookup` in any library | a web framework looks for the function that your code registered for an error, so hushed can see if there is one for its type |
| the event loop's `default_exception_handler` | asyncio logged an error itself because nobody awaited its task |
| `multiprocessing`'s `start()`, `subprocess.Popen` | the program started another process |
| a `multiprocessing` process's `exitcode`, and the function that packs an error to send it to another process | whether anybody looked how a process ended, and where the error goes |

They are found by their code object, so a function of yours with the same name isn't mistaken for one,
and if a library changes, the worst case is that its handlers are judged by their source alone.

Which types of errors [a library knows by itself](report.md#errors-that-a-library-expects) needs no hook: that is
in its modules, which are still loaded when the report is made.

## Other processes

A process that `multiprocessing` starts, for `ProcessPoolExecutor`, `joblib` or the program itself, gets a
small object along with its work. Unpickling it starts hushed there, whatever the start method. A forked
child has hushed already, and starts with an empty record.

These processes print nothing. Each of them writes what it recorded into a temporary folder that only you
can read. The process that prints the report adds it all up and removes the folder. An error that a
worker sends back with the result of a task is followed on from there, in the process that gets it.

`with multiprocessing.Pool()` kills its workers once it has the results, so a worker can't wait until it
is done. It writes down a new error at once, and counts and times before it sends a result and every now
and then, as long as that takes a small part of its time. When a worker is killed after thousands of tiny
tasks, the count of an error can miss the last few.

## The Rust engine

Everything that runs while your script runs is Rust, compiled with PyO3 into one module that uses
Python's stable ABI. That covers the event hooks, the source analyzer (the tree-sitter Python
grammar), the report and the command line. The Python package is a short launcher that checks the
interpreter version and calls it.

The one module serves every later Python too, so your source can have syntax that the grammar doesn't know yet.
It skips those lines and reads the rest. Only if it can't read a handler that caught an error, the report says
that it [can't tell](report.md#reading-hushed-run) what became of that one.

Per-call hooks are switched off for each code location outside your project after its first event.
After that, library code costs nothing on calls and returns. Only exception events still arrive
from it, and those are rare.

## Overhead

Worst case: a recursive `fib(25)` makes 242,785 tiny calls (Python 3.13, Windows).

| Run | Time | Extra per call |
| --- | --- | --- |
| plain `python` | 0.006 s | – |
| `hushed run` | 0.029 s | 0.09 µs |
| `python -m cProfile` (written in C) | 0.035 s | 0.12 µs |
| `hushed run --exceptions-only` | 0.006 s | none measurable |

Real functions do real work (I/O, network calls, parsing), so in practice the overhead is a
rounding error.

An error that a function raises and catches costs 0.25 µs on top of the 0.4 µs that Python needs for
it. One that passes through six functions first costs 0.75 µs on top of 0.5 µs.

`hushed run` takes 3 ms longer to start than plain `python`, which takes 22 ms here. `import hushed`
takes 2 ms.

## Limitations

- Python programs started with `subprocess` aren't watched. The report names those that ran your code.
  Such a script can report its own errors with `import hushed` as its first line.
- With `import hushed`, code that ran before the import isn't watched. If the program ends with
  `os._exit()` or is killed, no report is printed, because `atexit` handlers don't run.
- An error caught inside C code (for example `hasattr()`, or `getattr()` with a default) never
  reaches a Python handler, so hushed can't see it.
- Code that has no file, as in `exec("...")` or `python -c "..."`, isn't watched.
- hushed uses `sys.monitoring` tool id 3, or 4 if 3 is taken. If something else in the process
  uses both, `hushed run` stops with an error, and `import hushed` prints a warning and lets the
  program run unwatched.
- Time per function counts only time spent running. Time a generator or coroutine spends suspended
  is not included.
