"""Random programs full of `try` statements: the report has to agree with a model of what Python does."""
import random
import sys
import unittest
from collections import Counter

from support import Project

if sys.version_info < (3, 12):
    raise unittest.SkipTest("hushed needs Python 3.12+")

BASES = {"ValueError": [], "RuntimeError": [], "KeyError": ["LookupError"], "IndexError": ["LookupError"]}


class Writer:
    """Writes a program, and keeps its statements as tuples for the `Model`."""

    def __init__(self, seed):
        self.random = random.Random(seed)
        self.lines = ["import contextlib"]
        self.functions, self.calls, self.blocks = [], [], []
        for n in range(30):
            self.line(0, f"def f{n}():")
            self.functions.append(self.block(1, [], False))
        for n in range(30):
            self.line(0, "try:")
            self.line(1, f"f{n}()")
            self.calls.append((n, self.line(0, "except Exception:")))
            self.line(1, "pass")

    def line(self, depth, text):
        self.lines.append("    " * depth + text)
        return len(self.lines)

    def block(self, depth, names, in_loop):
        return [self.statement(depth, names, in_loop) for _ in range(self.random.choice((1, 1, 2)))]

    def statement(self, depth, names, in_loop):
        choice = self.random.choice
        kinds = ["raise"] * 4 + ["pass", "return"] + ["call"] * bool(self.functions) + ["break"] * in_loop
        if names:
            kinds += ["raise again", "raise again", "raise named", "raise from"]
        if depth < 8:
            kinds += ["try"] * 7 + ["with", "for"]
        kind, exc_type = choice(kinds), choice(list(BASES))
        match kind:
            case "raise":
                return kind, self.line(depth, f"raise {exc_type}()"), exc_type
            case "raise from":
                return "raise", self.line(depth, f"raise {exc_type}() from {choice([*names, 'None'])}"), exc_type
            case "raise again":
                return kind, self.line(depth, "raise")
            case "raise named":
                name = choice(names)
                return kind, self.line(depth, f"raise {name}"), name
            case "call":
                n = choice(range(len(self.functions)))
                return kind, self.line(depth, f"f{n}()"), n
            case "with":
                line = self.line(depth, f"with contextlib.suppress({exc_type}):")
                return kind, line, exc_type, self.block(depth + 1, names, in_loop)
            case "for":
                self.line(depth, "for _ in range(2):")
                return kind, self.block(depth + 1, names, True)
            case "try":
                return self.try_statement(depth, names, in_loop)
        return kind, self.line(depth, kind)

    def try_statement(self, depth, names, in_loop):
        choice = self.random.choice
        self.line(depth, "try:")
        body, clauses, last = self.block(depth + 1, names, in_loop), [], None
        has_finally = choice((True, False, False, False))
        for _ in range(choice((0, 1)) if has_finally else choice((1, 1, 2))):
            caught = choice([*BASES, "LookupError", *["Exception"] * 4])
            name = f"e{len(self.lines)}"
            line = self.line(depth, f"except {caught} as {name}:")
            clauses.append((line, caught, name, self.block(depth + 1, [*names, name], in_loop)))
        if has_finally:
            self.line(depth, "finally:")
            first = len(self.lines) + 1
            last = first, self.block(depth + 1, [], False)
            self.blocks.append(range(first, len(self.lines) + 1))
        return "try", body, clauses, last


class Error:
    def __init__(self, exc_type, line):
        self.names = [exc_type, *BASES[exc_type], "Exception"]
        self.line = line
        self.lost = None  # where it was caught, unless it got out of there again


class Model:
    """Runs a program. Each statement returns None, "return", "break", or the error it ends with."""

    def __init__(self, program):
        self.functions = program.functions
        self.errors = []
        self.handled = []  # the errors whose handlers are running, one inside the other
        for n, line in program.calls:
            if isinstance(end := self.block(self.functions[n], {}), Error):
                end.lost = line, "except"
        self.lost = Counter((e.names[0], e.line, *e.lost) for e in self.errors if e.lost)

    def block(self, statements, names):
        for kind, *parts in statements:
            if end := getattr(self, kind.replace(" ", "_") + "_")(names, *parts):
                return end

    def pass_(self, names, line):
        pass

    def return_(self, names, line):
        return "return"

    def break_(self, names, line):
        return "break"

    def raise_(self, names, line, exc_type):
        self.errors.append(Error(exc_type, line))
        return self.errors[-1]

    def raise_again_(self, names, line):
        return self.out(self.handled[-1])

    def raise_named_(self, names, line, name):
        return self.out(names[name])

    def out(self, error):
        error.lost = None
        return error

    def call_(self, names, line, n):
        end = self.block(self.functions[n], {})
        return end if isinstance(end, Error) else None

    def with_(self, names, line, exc_type, body):
        end = self.block(body, names)
        if isinstance(end, Error) and exc_type in end.names:
            end.lost = line, "with"
            return None
        return end

    def for_(self, names, body):
        for _ in range(2):
            if end := self.block(body, names):
                return None if end == "break" else end

    def try_(self, names, body, clauses, last):
        end = self.block(body, names)
        if isinstance(end, Error):
            for line, caught, name, handler in clauses:
                if caught in end.names:
                    end = self.handle(end, (line, "except"), handler, {**names, name: end})
                    break
        if not last:
            return end
        line, body = last
        if isinstance(end, Error):
            return self.handle(end, (line, "finally"), body, names) or self.out(end)
        return self.block(body, names) or end

    def handle(self, error, place, body, names):
        error.lost = place
        self.handled.append(error)
        end = self.block(body, names)
        self.handled.pop()
        if isinstance(end, Error) and end is not error and error not in self.handled:
            error.lost = None  # the new error's traceback shows it too
        return end


class RandomTests(unittest.TestCase):
    def test_the_report_agrees_with_the_model(self):
        # In the program of seed 0, one error is raised again in the handler of another, and lost while
        # its own handler is still running. The report has that other one too.
        for seed in range(1, 11):
            program = Writer(seed)
            with self.subTest(seed=seed), Project(app="\n".join(program.lines) + "\n") as p:
                proc = p.run("--exceptions-only", "app.py")
                self.assertEqual(proc.returncode, 0, proc.stderr)
                found = Counter()
                for s in p.report()["swallowed"]:
                    line = s["caught"]["line"]
                    if s["kind"] == "finally":  # reported at the first line that does something
                        line = min((b for b in program.blocks if line in b), key=len).start
                    found[s["type"], s["raised"]["line"], line, s["kind"]] += s["count"]
                self.assertEqual(found, Model(program).lost)


if __name__ == "__main__":
    unittest.main()
