"""Random programs full of `try` statements: the report has to agree with a model of what Python does."""
import random
import sys
import unittest
from collections import Counter, defaultdict
from itertools import count

from support import Project

if sys.version_info < (3, 12):
    raise unittest.SkipTest("hushed needs Python 3.12+")

BASES = {"ValueError": [], "RuntimeError": [], "KeyError": ["LookupError"], "IndexError": ["LookupError"]}
DEPTH = 6


class Writer:
    """Writes a program, and keeps its statements as tuples for the `Model`. No two errors have the same text."""

    def __init__(self, seed):
        self.random = random.Random(seed)
        self.lines = ["import contextlib"]
        self.functions, self.calls, self.blocks = [], [], []
        for n in range(30):
            self.line(0, f"def f{n}():")
            self.functions.append(self.block(1, [], False, True))
        for n in range(30):
            self.line(0, "try:")
            self.line(1, f"f{n}()")
            self.calls.append((n, self.line(0, "except Exception:")))
            self.line(1, "pass")

    def line(self, depth, text):
        self.lines.append("    " * depth + text)
        return len(self.lines)

    def block(self, depth, names, in_loop, may_return):
        return [self.statement(depth, names, in_loop, may_return) for _ in range(self.random.choice((1, 1, 2)))]

    def statement(self, depth, names, in_loop, may_return):
        choice = self.random.choice
        kinds = ["raise"] * 3 + ["raise group"] * 2 + ["pass"] + ["return"] * may_return
        kinds += ["call"] * bool(self.functions) + ["break"] * in_loop
        if names:
            kinds += ["raise again", "raise again", "raise named", "raise from"]
        if depth < DEPTH:
            kinds += ["try"] * 5 + ["try star"] * 3 + ["with", "for"]
        kind, exc_type, text = choice(kinds), choice(list(BASES)), f"line {len(self.lines) + 1}"
        match kind:
            case "raise":
                return kind, self.line(depth, f"raise {exc_type}('{text}')"), exc_type, None
            case "raise from":
                cause = choice([*names, "None"])
                return "raise", self.line(depth, f"raise {exc_type}('{text}') from {cause}"), exc_type, cause
            case "raise group":  # of errors that were caught, and of new ones that nobody raises
                members = [choice([*names, *BASES, *BASES]) for _ in range(choice((1, 2, 3)))]
                made = [f"{m}('{text}, {i}')" if m in BASES else m for i, m in enumerate(members)]
                return kind, self.line(depth, f"raise ExceptionGroup('{text}', [{', '.join(made)}])"), members
            case "raise again":
                return kind, self.line(depth, "raise")
            case "raise named":
                name = choice(names)
                return kind, self.line(depth, f"raise {name}"), name
            case "call":
                n = choice(range(len(self.functions)))
                return kind, self.line(depth, f"f{n}()"), n
            case "with":
                exc_type = choice([*BASES, "Exception"])
                line = self.line(depth, f"with contextlib.suppress({exc_type}):")
                return kind, line, exc_type, self.block(depth + 1, names, in_loop, may_return)
            case "for":
                self.line(depth, "for _ in range(2):")
                return kind, self.block(depth + 1, names, True, may_return)
            case "try" | "try star":
                return kind, *self.try_statement(depth, names, in_loop, may_return, "*" if "star" in kind else "")
        return kind, self.line(depth, kind)

    def try_statement(self, depth, names, in_loop, may_return, star):
        choice = self.random.choice
        self.line(depth, "try:")
        body, clauses, last = self.block(depth + 1, names, in_loop, may_return), [], None
        has_finally = choice((True, False, False, False))
        for _ in range(choice((0, 1)) if has_finally and not star else choice((1, 1, 2))):
            caught = choice([*BASES, "LookupError", *["Exception"] * 4])
            name = f"e{len(self.lines)}"
            line = self.line(depth, f"except{star} {caught} as {name}:")
            # Python doesn't allow `return` and `break` in the clauses of an `except*`
            handler = self.block(depth + 1, [*names, name], in_loop and not star, may_return and not star)
            clauses.append((line, caught, name, handler))
        if has_finally:
            self.line(depth, "finally:")
            first = len(self.lines) + 1
            last = first, self.block(depth + 1, [], False, may_return)
            self.blocks.append(range(first, len(self.lines) + 1))
        return body, clauses, last


class Fate:
    """What has become of an error, or of one of those in a group."""

    def __init__(self):
        self.caught = None  # where a handler caught it last
        self.lost = None  # the same, unless it got out of there
        self.taken_by = None  # the error that took it out of there


class Error:
    """An error, which was raised or only made. Its fate says where it was lost, if it was."""

    numbers = count()

    def __init__(self, exc_type, line=None):
        self.names = [exc_type, *BASES.get(exc_type, ()), "Exception"]
        self.line = line
        self.number = next(self.numbers)
        self.traceback = object()  # another one whenever it gets longer
        self.context = self.cause = self.wraps = None
        self.hides_context = False
        self.members = []
        self.fate = Fate()

    errors = property(lambda self: [self])
    fates = property(lambda self: [self.fate])

    def inside(self):
        for member in self.members:
            yield member
            yield from member.inside()

    def led_to(self):
        """The errors that led to this one. Nobody sees the group that `except*` puts a single error in."""
        found = []
        for error in (self.context, self.cause, *self.inside()):
            if error:
                found += error.led_to() if error.wraps else [error]
        return found

    def stops(self, *place):
        for fate in self.fates:
            fate.caught = fate.lost = place
            fate.taken_by = None

    def goes(self, along_with=None, but_not=()):
        for fate in self.fates:
            if fate not in but_not:
                fate.lost, fate.taken_by = None, along_with

    def is_dropped_by(self, error):
        """This one led to that error. But its traceback doesn't show it any more: then it's lost where it was."""
        for fate in self.fates:
            if not fate.taken_by or fate.taken_by is error:
                fate.lost, fate.taken_by = fate.caught, None


class Group(Error):
    """A group, or a part that `except*` or `suppress()` made of one. Every error in it has its own fate."""

    def __init__(self, members, line, whole=None):
        super().__init__("ExceptionGroup", line)
        self.members = members
        self.all_fates = whole.all_fates if whole else defaultdict(Fate)
        if whole:
            self.number, self.traceback, self.hides_context = whole.number, whole.traceback, whole.hides_context
            self.context, self.cause = whole.context, whole.cause

    errors = property(lambda self: list(dict.fromkeys(e for member in self.members for e in member.errors)))
    fates = property(lambda self: [self.all_fates[error] for error in self.errors])

    def part(self, errors):
        members = [m.part(errors) if isinstance(m, Group) else m for m in self.members if {*m.errors} & {*errors}]
        return Group(members, self.line, whole=self)

    def split(self, exc_type):
        """The part with the errors of this type, and the one with all others."""
        mine = [e for e in self.errors if exc_type in e.names]
        others = [e for e in self.errors if exc_type not in e.names]
        return mine and self.part(mine), others and self.part(others)


class Model:
    """Runs a program. Each statement returns None, "return", "break", or the error it ends with."""

    def __init__(self, program):
        self.functions = program.functions
        self.errors, self.groups = [], []  # those that were raised
        self.handled = []  # the errors whose handlers are running, one inside the other
        self.python_drops_errors = False
        for n, line in program.calls:
            if isinstance(end := self.block(self.functions[n], {}), Error):
                end.stops(line, "except", True)
        self.lost = Counter((e.names[0], e.line, *e.fate.lost) for e in self.errors if e.fate.lost)
        for group in self.groups:  # listed once for each place where errors in it were swallowed
            places = {fate.lost for fate in group.all_fates.values() if fate.lost}
            self.lost.update(("ExceptionGroup", group.line, *place) for place in places if place[-1])

    def block(self, statements, names):
        for kind, *parts in statements:
            if end := getattr(self, kind.replace(" ", "_") + "_")(names, *parts):
                return end

    def shown_by(self, *errors):
        """These errors and all others in their tracebacks."""
        found = set()
        while errors:
            error, *errors = errors
            if error and error not in found:
                found.add(error)
                errors += error.context, error.cause, *error.members
        return found

    def leaves_handler(self, error):
        """What its traceback shows isn't lost, unless that has a handler that is still running."""
        seen, moved = self.shown_by(*self.handled), set()

        def goes(error, along_with=None):
            error.goes(along_with, but_not=moved)
            seen.add(error)
            moved.update(error.fates)  # another part of the same group can have been there before
            for other in error.led_to():
                if other not in seen:
                    goes(other, along_with=error)

        goes(error)
        return error

    def raises(self, error):
        """`raise error`: the error whose handler is running becomes its context."""
        self.goes_on(error)
        error.traceback = object()
        if self.handled and self.handled[-1] is not error:
            before = error.led_to()
            last = self.handled[-1]
            while last.context and last.context is not error:
                last = last.context
            last.context, error.context = None, self.handled[-1]  # Python makes no circles
            shown = self.shown_by(error)
            for other in before:
                if other not in shown and not error.hides_context:
                    other.is_dropped_by(error)
        return error

    def goes_on(self, error):
        """An error is raised, or raised again. One that `except*` has put in a group is now in there."""
        if error.wraps:
            error.wraps.goes(along_with=error)
            error.wraps, error.number = None, next(Error.numbers)
            self.groups.append(error)
        error.goes()
        return error

    def pass_(self, names, line):
        pass

    def return_(self, names, line):
        return "return"

    def break_(self, names, line):
        return "break"

    def raise_(self, names, line, exc_type, cause):
        error = Error(exc_type, line)
        self.errors.append(error)
        error.cause = names.get(cause)
        self.raises(error)
        error.hides_context = bool(cause) and error.cause is not error.context
        return error

    def raise_group_(self, names, line, members):
        self.groups.append(Group([Error(m) if m in BASES else names[m] for m in members], line))
        return self.raises(self.groups[-1])

    def raise_again_(self, names, line):
        return self.goes_on(self.handled[-1])

    def raise_named_(self, names, line, name):
        return self.raises(names[name])

    def call_(self, names, line, n):
        end = self.block(self.functions[n], {})
        if isinstance(end, Error):
            end.traceback = object()
            return end

    def with_(self, names, line, exc_type, body):
        end = self.block(body, names)
        if not isinstance(end, Error) or exc_type not in end.names and not isinstance(end, Group):
            return end
        end.stops(line, "with", False)
        if exc_type not in end.names and (rest := end.split(exc_type)[1]):  # `suppress()` raises that one
            self.handled.append(end)
            self.raises(rest)
            self.handled.pop()
            return self.leaves_handler(rest)

    def for_(self, names, body):
        for _ in range(2):
            if end := self.block(body, names):
                return None if end == "break" else end

    def try_(self, names, body, clauses, last):
        end = self.block(body, names)
        if isinstance(end, Error):
            for line, caught, name, handler in clauses:
                if caught in end.names:
                    end.stops(line, "except", caught == "Exception")
                    end = self.handle(end, handler, {**names, name: end})
                    break
        return self.finally_(names, last, end)

    def handle(self, error, body, names):
        self.handled.append(error)
        end = self.block(body, names)
        self.handled.pop()
        return self.leaves_handler(end) if isinstance(end, Error) else end

    def finally_(self, names, last, end):
        if not last:
            return end
        line, body = last
        if not isinstance(end, Error):
            return self.block(body, names) or end
        end.stops(line, "finally", True)
        return self.handle(end, body, names) or self.leaves_handler(end)

    def try_star_(self, names, body, clauses, last):
        end = self.block(body, names)
        if isinstance(end, Group):
            end = self.group_in_clauses(end, clauses, names)
        elif isinstance(end, Error):
            end = self.error_in_clauses(end, clauses, names)
        return self.finally_(names, last, end)

    def error_in_clauses(self, error, clauses, names):
        for line, caught, name, handler in clauses:
            if caught in error.names:
                error.stops(line, "except", caught == "Exception")
                group = Group([error], error.line)
                group.traceback, group.wraps = None, error
                return self.handle(group, handler, {**names, name: group})
        return self.leaves_handler(error)

    def group_in_clauses(self, group, clauses, names):
        """Every clause gets the errors that it asks for. In the end, `except*` raises all that are left over, and
        those that the clauses raised."""
        rest, raised = group, []
        for line, caught, name, handler in clauses:
            if rest:
                mine, rest = (rest, None) if caught in rest.names else rest.split(caught)
                if mine:
                    mine.stops(line, "except", caught == "Exception")
                    raised.append(self.handle(mine, handler, {**names, name: mine}))
        ends = [end for end in (*raised, rest) if end]
        raised, again = [], set()  # again: the errors that are still in a part of the same group
        for end in ends:
            if (end.traceback, end.context, end.cause) != (group.traceback, group.context, group.cause):
                raised.append(end)
            else:
                again.update(end.errors)
        self.python_drops_errors |= not again <= {*group.errors}  # it took a new group for such a part
        if again:
            raised.append(group.part(again))
        if len(raised) > 1:
            self.groups.append(Group(raised, max(raised, key=lambda error: error.number).line))
            self.groups[-1].traceback = None
            raised = self.groups[-1:]
        return self.leaves_handler(raised[0]) if raised else None


class RandomTests(unittest.TestCase):
    def test_the_report_agrees_with_the_model(self):
        for seed in range(12):
            program = Writer(seed)
            model = Model(program)
            if model.python_drops_errors:
                continue
            with self.subTest(seed=seed), Project(app="\n".join(program.lines) + "\n") as p:
                proc = p.run("--exceptions-only", "app.py")
                self.assertEqual(proc.returncode, 0, proc.stderr)
                found = Counter()
                for s in p.report()["swallowed"]:
                    line = s["caught"]["line"]
                    if s["kind"] == "finally":  # reported at the first line that does something
                        line = min((b for b in program.blocks if line in b), key=len).start
                    if s["type"] != "ExceptionGroup" or s["hidden"]:
                        found[s["type"], s["raised"]["line"], line, s["kind"], s["hidden"]] += s["count"]
                self.assertEqual(found, model.lost)


if __name__ == "__main__":
    unittest.main()
