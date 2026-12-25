# Using hushed with pytest

A test checks what the code returns. If the code swallows an error on the way and still returns
something plausible, the test passes and the bug ships. `pytest --hushed` lists those errors after the
tests, each with the test it happened in.

Installing hushed adds the option to pytest. There's nothing to configure:

```bash
pip install hushed
pytest --hushed
```

## Example

[`examples/shop/`](../examples/shop/) has a bug: `send_receipt` adds a number to a string, so it fails
every time.

<!-- file: examples/shop/shop.py -->
```python
"""A small shop. Its tests pass, but no customer ever gets a receipt.

    pytest --hushed examples/shop
"""


def total(cart):
    return sum(price * quantity for price, quantity in cart)


def send_receipt(email, amount):
    text = "Thank you! You paid " + amount + " EUR."
    # ... send the text to the e-mail address here ...
    return text


def checkout(email, cart):
    amount = total(cart)
    try:
        send_receipt(email, amount)
    except Exception:
        pass  # a mail server that is down must not stop the sale
    return amount


def discount(code):
    try:
        return {"WELCOME": 10, "SUMMER": 20}[code]
    except KeyError:
        return 0
```

Its tests don't notice, because `checkout` swallows the error:

<!-- file: examples/shop/test_shop.py -->
```python
from shop import checkout, discount, total


def test_total():
    assert total([(4.5, 2), (1.0, 1)]) == 10.0


def test_checkout():
    assert checkout("ada@example.com", [(4.5, 2)]) == 9.0


def test_unknown_discount():
    assert discount("EXPIRED") == 0
```

<!-- output: pytest -q --hushed examples/shop -->
```text
$ pytest -q --hushed examples/shop
...                                                                      [100%]
=================================== hushed ====================================
✗ 1 error was swallowed (the tests passed)
  TypeError: can only concatenate str (not "float") to str
      raised  send_receipt  shop.py:12
      caught  checkout      shop.py:21  ← `except Exception` silently ignored
      in      test_shop.py::test_checkout
  + 1 error was caught on purpose; show them with --hushed-all
3 passed in 0.01s
```

- Three green tests, and one of them ran into a `TypeError`: **raised** in `send_receipt`, **caught** by
  the `except Exception` in `checkout`, **in** `test_checkout`.
- `except Exception` was meant for a mail server that is down. It hides every other bug as well. Catching
  only the errors the mail library raises, or logging the error with its traceback, would have shown
  this one.
- `discount` caught a `KeyError` with a handler for that type, so it's only counted, as caught on
  purpose. The [rules](report.md#when-an-error-counts-as-swallowed) are the same as everywhere in hushed.

An error that happened outside a test, for example while pytest imported your code, is listed with
`no test: while importing or tidying up`.

## Options

| Option | What it does |
| --- | --- |
| `--hushed` | Report the swallowed errors. Every option below turns the report on too. |
| `--hushed-fail` | Fail the run if errors were swallowed, even when all tests passed. |
| `--hushed-strict` | Also count errors that a handler for a specific type silently ignored ([more](report.md#strict)). |
| `--hushed-all` | Also list the errors that were caught on purpose. |
| `--hushed-baseline FILE` | Accept the errors listed in `FILE`, so only new ones count. |
| `--hushed-write-baseline FILE` | List the errors that this run reports in `FILE`. |
| `--hushed-json FILE` | Also write the report to `FILE` as JSON ([format](report.md#json-format)); each error has a list of its `tests`. |
| `--hushed-include DIR` | Also watch the code in `DIR`, wherever it is. Repeat it for more folders. |

To use some of them in every run, add them to `addopts` in your pytest configuration:

```toml
[tool.pytest.ini_options]
addopts = "--hushed"
```

`pytest -o addopts=""` runs without them once.

## Fail the build on new ones

An existing project usually swallows errors already. Write down the ones there are today, commit the file,
and from then on only new ones fail the run:

```bash
pytest --hushed-write-baseline hushed-baseline.json                 # once
pytest --hushed-fail --hushed-baseline hushed-baseline.json         # in CI
```

A handler that is meant to hide its error can say so with a `# hushed: ignore` comment. Both are described
in [Accepting errors you know about](report.md#accepting-errors-you-know-about).

## Tests of a web app

`raise HTTPException(404)` and `abort(404)` are answers, not swallowed errors: the framework
[expects them](report.md#errors-that-a-library-expects).

`TestClient(app, raise_server_exceptions=False)`, in FastAPI and Starlette, turns an error that your app didn't
handle into a response with status 500 and says nothing else about it. A server would log such an error, but in a
test nothing does, so it's in the report as `kept as the result of a task; nothing read it`. If your tests cause
some of these on purpose, accept them with a [baseline](#fail-the-build-on-new-ones).

## What is watched

- Your code and your tests: everything under pytest's `rootdir`, except installed packages.
- Your project where it is installed. After `pip install .`, or with tox or nox, the tests import the copy in
  `site-packages`. hushed finds that copy and watches it.
- Other folders only when you name them with `--hushed-include`. If nothing but the tests themselves was
  watched, the report says so instead of `✓ no swallowed errors`.
- From the start: pytest imports `conftest.py` and your code before the first test runs, and errors swallowed
  then are reported too.

Failed and skipped tests and errors that a test expects (`pytest.raises`, `xfail`) aren't listed, because
pytest reports them itself. `unittest` test cases that pytest runs are named like any other test.

Errors in worker processes, such as a pool or a server that a fixture starts, are reported with the test
that was running at the time.

It works together with pytest-xdist (`-n auto`): the worker processes send what they saw to the main one,
which prints one report. Each worker imports your code, so an error swallowed during an import counts once
per worker. It also works together with pytest-cov.

Without one of its options the plugin does nothing. With `--hushed` the tests run at full speed, because
only exceptions are watched. For the time per function as well, run the tests under `hushed run`
instead: `hushed run -m pytest`.
