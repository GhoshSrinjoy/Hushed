//! Turn what a run recorded into a report: which errors were swallowed, by what, and why.

use crate::baseline::Baseline;
use crate::paths::{self, Roots};
use crate::records::{Caught, Place, Records, Stop};
use crate::source::{self, Handler, Parsed, Site};
use indexmap::IndexSet;
use pyo3::Python;
use serde::Serialize;
use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap, HashSet};

#[derive(Clone, Debug, Serialize)]
pub struct Location {
    pub file: String,
    pub line: usize,
    pub function: String,
}

/// Exceptions with the same type, raise point and catch point, after which the run went on.
#[derive(Debug, Serialize)]
pub struct Swallowed {
    #[serde(rename = "type")]
    pub exc_type: String,
    pub message: String, // of the first occurrence
    pub count: u64,
    pub raised: Location,
    pub caught: Location,
    pub kind: &'static str, // what caught it: see `swallowed` below, and docs/report.md
    pub hidden: bool,       // true: the error vanished; false: accepted, or caught on purpose and handled visibly
    pub logged: bool,       // its traceback was logged or printed, by whatever function
    pub accepted: Option<&'static str>, // what accepted an error that vanished: "comment" or "baseline"
    pub handler: Option<Handler>,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tests: Option<IndexSet<String>>, // under pytest: the tests it happened in; none while importing
}

/// Processes that the program started and this run did not watch.
#[derive(Debug, Serialize)]
pub struct Unwatched {
    pub what: String,
    pub count: u64,
    pub started: Location,
}

#[derive(Debug, Serialize)]
pub struct FunctionStats {
    pub function: String,
    pub file: String,
    pub line: usize,
    pub calls: u64,
    pub seconds: f64, // inclusive; recursive calls are not double counted
}

#[derive(Debug, Serialize)]
pub struct RunResult {
    #[serde(skip)]
    pub suite: bool, // is this a run of pytest, and are its tests known?
    #[serde(skip)]
    pub only_tests: bool, // did only the tests' own code run in the watched folders?
    #[serde(skip)]
    pub lost_workers: usize, // of pytest-xdist: they crashed
    pub target: String,
    pub status: &'static str, // "ok", "exit", "crash" or "interrupted"
    pub exit_code: i32,
    pub seconds: f64,
    pub timing: bool,
    pub error: Option<String>,
    pub error_at: Option<Location>,
    pub swallowed: Vec<Swallowed>,
    pub not_watched: Vec<Unwatched>,
    pub processes: usize, // that were watched: this one and those it started
    pub functions: Vec<FunctionStats>,
    pub never_ran: Vec<Location>,
    pub files: Vec<String>,
}

impl Swallowed {
    /// The program got the error as a value, for example from `gather(return_exceptions=True)`, and
    /// that was the last that was seen of it. It may have looked at the error or not.
    pub fn in_results(&self) -> bool {
        let returned = matches!(self.kind, "gather" | "future" | "callback");
        returned && !self.hidden && !self.logged && self.accepted.is_none()
    }

    /// The user's code caught it, but there is no source to say how: the code was generated, or its file
    /// is gone or has changed.
    pub fn is_unclear(&self) -> bool {
        self.kind == "unknown" && !self.logged && self.accepted.is_none()
    }

    /// Does the report list it without `--all`? Otherwise it was accepted or caught on purpose.
    pub fn is_listed(&self) -> bool {
        self.hidden || self.in_results() || self.is_unclear()
    }
}

impl RunResult {
    pub fn new(target: &str, timing: bool) -> Self {
        RunResult {
            suite: false,
            only_tests: false,
            lost_workers: 0,
            target: target.to_owned(),
            status: "ok",
            exit_code: 0,
            seconds: 0.0,
            timing,
            error: None,
            error_at: None,
            swallowed: Vec::new(),
            not_watched: Vec::new(),
            processes: 1,
            functions: Vec::new(),
            never_ran: Vec::new(),
            files: Vec::new(),
        }
    }
}

/// What the user adds to the rules in docs/report.md.
#[derive(Debug, Default)]
pub struct Rules {
    pub strict: bool, // an error silently ignored in the user's code is swallowed whatever its type
    pub baseline: Option<Baseline>, // errors to accept
}

pub struct Judge<'r> {
    py: Python<'r>,
    roots: &'r Roots,
    rules: &'r Rules,
    parsed: HashMap<String, Option<Parsed>>,
}

impl<'r> Judge<'r> {
    pub fn new(py: Python<'r>, roots: &'r Roots, rules: &'r Rules) -> Self {
        Judge {
            py,
            roots,
            rules,
            parsed: HashMap::new(),
        }
    }

    /// Fill `result` with what was recorded. "Never ran" covers the program's own `entry` file, or
    /// every watched file with `all`: a big program rarely runs all its code.
    pub fn fill(&mut self, result: &mut RunResult, records: &Records, entry: Option<&str>, all: bool) {
        let caught = records.caught.iter().filter(|c| !is_passed_on(c) && !only_ends_it(c));
        let caught = caught.map(|c| self.at_its_clause(c.clone())).collect();
        let mut together = Records::default(); // some that differed end up in the same clause
        together.merge(Records {
            caught,
            ..Records::default()
        });
        for c in &together.caught {
            let mut swallowed = self.swallowed(c);
            swallowed.tests = result.suite.then(|| c.tests.clone());
            result.swallowed.push(swallowed);
        }
        result.swallowed.sort_by_cached_key(|s| {
            (
                !s.hidden,
                s.accepted.is_none(),
                Reverse(s.count),
                s.raised.file.clone(),
                s.raised.line,
                s.caught.file.clone(),
                s.caught.line,
            )
        });
        result.processes = 1 + records.processes;
        result.not_watched = records
            .unwatched
            .iter()
            .map(|u| Unwatched {
                what: u.what.clone(),
                count: u.count,
                started: self.location(&u.started),
            })
            .collect();
        result
            .not_watched
            .sort_by_cached_key(|u| (u.started.file.clone(), u.started.line, u.what.clone()));
        // sorted as shown: one folder can appear under its link and its real path
        let shown: BTreeSet<String> = records.files.iter().map(|f| self.roots.display(f)).collect();
        result.files = shown.into_iter().collect();
        result.only_tests = !records.tests.is_empty() && records.files.iter().all(|f| self.is_for_tests(f, records));
        if result.timing {
            self.functions(result, records);
            let entry = entry.map(|e| paths::normcase(&paths::absolute(e)));
            self.never_ran(result, records, |file| {
                all || entry.as_deref() == Some(paths::normcase(&paths::absolute(file)).as_str())
            });
        }
    }

    /// Is this file one of the tests, or there only to help them?
    fn is_for_tests(&self, file: &str, records: &Records) -> bool {
        let shown = self.roots.display(file);
        let mut parts = shown.rsplit('/');
        let name = parts.next().unwrap_or_default();
        records.tests.contains(&paths::normcase(file))
            || name == "conftest.py"
            || parts.any(|folder| folder == "tests" || folder == "test")
            || name == "__init__.py" && std::fs::read_to_string(file).is_ok_and(|text| text.trim().is_empty())
    }

    fn functions(&self, result: &mut RunResult, records: &Records) {
        result.functions = records
            .ran
            .iter()
            .map(|r| FunctionStats {
                function: r.place.function.clone(),
                file: self.roots.display(&r.place.file),
                line: r.place.line,
                calls: r.calls,
                seconds: r.seconds,
            })
            .collect();
        result.functions.sort_by(|a, b| {
            b.seconds
                .total_cmp(&a.seconds)
                .then_with(|| (&a.file, a.line).cmp(&(&b.file, b.line)))
        });
    }

    fn never_ran(&mut self, result: &mut RunResult, records: &Records, listed: impl Fn(&str) -> bool) {
        let executed: HashSet<(String, &str, usize)> = records
            .ran
            .iter()
            .map(|r| (paths::normcase(&r.place.file), r.place.function.as_str(), r.place.line))
            .collect();
        for file in records.files.iter().filter(|f| listed(f)) {
            let key = paths::normcase(file);
            let shown = self.roots.display(file);
            let Some(parsed) = self.parsed(file, self.rules.strict) else {
                continue;
            };
            let missing = parsed.report.functions.iter().filter(|f| {
                !f.decorators
                    .iter()
                    .any(|d| d.ends_with("overload") || d.ends_with("abstractmethod"))
                    && ![f.line, f.first_line]
                        .iter()
                        .any(|l| executed.contains(&(key.clone(), f.qualname.as_str(), *l)))
            });
            result.never_ran.extend(missing.map(|f| Location {
                file: shown.clone(),
                line: f.line,
                function: f.qualname.clone(),
            }));
        }
        result
            .never_ran
            .sort_by(|a, b| (&a.file, a.line).cmp(&(&b.file, b.line)));
    }

    /// `except*` hands every error in a group to the clause for its type. When there are several of them,
    /// the group is listed with the one that did the least about its errors.
    fn at_its_clause(&mut self, mut c: Caught) -> Caught {
        let members = std::mem::take(&mut c.members);
        let strict = self.rules.strict && self.roots.is_mine(&c.caught.file);
        let source = c
            .source
            .as_ref()
            .filter(|_| matches!(c.stop, Stop::Handler | Stop::Replaced) && !members.is_empty());
        let Some(parsed) = source.and_then(|path| self.parsed(path, strict)) else {
            return c;
        };
        let clauses = members.into_iter().filter_map(|member| {
            let bases: Vec<String> = c.bases.iter().cloned().chain(member).collect();
            let names = bases.iter().map(String::as_str).collect();
            let Site::Except(h) = parsed.catch_site(c.caught.line, false, &names) else {
                return None;
            };
            let accepted = source::accepts(&h.accepts, &names);
            let rank = (h.loses(strict) && !accepted, h.loses(strict), Reverse(h.line));
            h.clause.starts_with("except*").then_some((rank, bases))
        });
        if let Some(((.., Reverse(line)), bases)) = clauses.max_by_key(|(rank, _)| *rank) {
            (c.caught.line, c.bases) = (line, bases);
        }
        c
    }

    fn swallowed(&mut self, c: &Caught) -> Swallowed {
        let raised = self.location(&c.raised);
        let mut caught = self.location(&c.caught);
        let mine = self.roots.is_mine(&c.caught.file);
        if let Some(path) = c.source.as_ref().filter(|p| **p != c.caught.file) {
            caught.file = self.roots.display(path); // a frozen module: show its real file
        }
        // library handlers are judged by the same rules, from the library's source
        let bases: HashSet<&str> = c.bases.iter().map(String::as_str).collect();
        let strict = self.rules.strict && mine;
        let parsed = c.source.as_ref().and_then(|path| self.parsed(path, strict));
        let site = parsed.map(|p| p.catch_site(c.caught.line, c.stop == Stop::With, &bases));
        let (site, hidden, handler) = match site.filter(|_| c.stop.is_handler()) {
            _ if c.stop == Stop::Task => ("task", true, None),
            _ if c.stop == Stop::Gather => ("gather", strict, None),
            _ if c.stop == Stop::Asked => ("future", strict, None),
            _ if c.stop == Stop::Callback => ("callback", strict, None),
            _ if c.stop == Stop::ExitCode => ("process", false, None),
            Some(Site::Finally) => ("finally", true, None),
            Some(Site::With { suppress }) => ("with", strict && suppress, None),
            Some(Site::Except(h)) => ("except", h.loses(strict), Some(h.clone())),
            _ => ("unknown", false, None),
        };
        let kind = if mine || !c.stop.is_handler() {
            site
        } else {
            library_kind(&c.caught)
        };
        // Python prints the traceback of an error that kills a thread or a process, but the program
        // goes on
        let logged = c.logged && !matches!(kind, "thread" | "process");
        let expected = c.expected && kind == "library";
        let hidden = (hidden || kind == "process" && c.stop == Stop::Handler) && !logged && !expected;
        let ignored = match (&handler, parsed) {
            (Some(h), _) => source::accepts(&h.accepts, &bases),
            (None, Some(p)) => source::accepts(p.ignored_at(c.caught.line), &bases),
            _ => false,
        };
        if let Some(h) = &handler {
            caught.line = h.line; // the clause that matched, not the first clause of the try
        }
        let mut swallowed = Swallowed {
            exc_type: c.exc_type.clone(),
            message: c.message.clone(),
            count: c.count,
            reason: if expected && !logged {
                "caught inside library code, which expects this type of error".into()
            } else {
                reason(kind, site, handler.as_ref(), logged, c.stop == Stop::Replaced)
            },
            raised,
            caught,
            kind,
            hidden,
            logged,
            accepted: None,
            handler,
            tests: None,
        };
        if swallowed.is_listed() {
            let baseline = self.rules.baseline.as_ref();
            swallowed.accepted = if mine && ignored {
                Some("comment")
            } else {
                baseline.filter(|b| b.accepts(&swallowed)).map(|_| "baseline")
            };
            swallowed.hidden = hidden && swallowed.accepted.is_none();
        }
        swallowed
    }

    fn location(&self, place: &Place) -> Location {
        Location {
            file: self.roots.display(&place.file),
            line: place.line,
            function: place.function.clone(),
        }
    }

    fn parsed(&mut self, file: &str, strict: bool) -> Option<&Parsed> {
        let read = || source::parse(file, &source::read(self.py, file)?, strict).ok();
        self.parsed.entry(file.to_owned()).or_insert_with(read).as_ref()
    }
}

/// Did something catch it only to pass it on? When pytest or unittest did, the test failed, was skipped
/// or expected the error, and they say so. The server of a `multiprocessing` manager raises it again
/// in the process that called it.
fn is_passed_on(c: &Caught) -> bool {
    let file = c.caught.file.replace('\\', "/");
    file.contains("/_pytest/") || file.ends_with("/unittest/case.py") || c.caught.function == "Server.serve_client"
}

/// `sys.exit()` in a thread or a worker process ends that one, and isn't an error. Ctrl+C ends all
/// processes at once, and the program's own status says so.
fn only_ends_it(c: &Caught) -> bool {
    let is = |name: &str| c.bases.iter().any(|b| b == name);
    match library_kind(&c.caught) {
        "thread" => is("SystemExit"),
        "process" => is("SystemExit") || is("KeyboardInterrupt"),
        "pool" => is("KeyboardInterrupt"),
        _ => false,
    }
}

/// What kind of library code this is, for one that catches errors of the user's code.
fn library_kind(place: &Place) -> &'static str {
    match place {
        p if p.file.replace('\\', "/").ends_with("/threading.py") => "thread",
        p if p.ends_process() => "process",
        p if p.is_pool() => "pool",
        _ => "library",
    }
}

/// Why the error counts as swallowed or not. `site` is what caught it, read from the source;
/// `logged` is what was seen to happen, by whatever function the handler called. For `replaced` see
/// `Stop::Replaced`.
fn reason(kind: &str, site: &str, handler: Option<&Handler>, logged: bool, replaced: bool) -> String {
    const LOST: &str = "it was lost when that one was raised again";
    let judged = match (site, handler) {
        ("except", Some(h)) if logged => format!("`{}` {}", h.clause, source::verdict_text("logged")),
        ("except", Some(h)) if replaced => format!("`{}` raised another error without `from`; {LOST}", h.clause),
        ("finally", _) if replaced => format!("a `finally` block raised another error; {LOST}"),
        ("except", Some(h)) if h.verdict == "reraised" => format!("`{}` did not reach its `raise` this time", h.clause),
        ("except", Some(h)) => format!("`{}` {}", h.clause, source::verdict_text(h.verdict)),
        ("with", _) => "suppressed by a `with` block".into(),
        ("finally", _) => "dropped by a `finally` block (return/break/continue inside it)".into(),
        ("gather", _) => "returned as a result by `gather(return_exceptions=True)`".into(),
        ("future", _) => "returned by the future's `exception()`".into(),
        ("callback", _) => "passed to the pool's `error_callback`".into(),
        ("process", _) => "killed its worker process; the program looked at its exit code".into(),
        ("task", _) if logged => "ended its asyncio task".into(),
        ("task", _) => return "ended its asyncio task; the rest of the program kept going".into(),
        _ if kind == "library" => return "caught inside library code (source not available)".into(),
        _ => "caught (source not available)".into(),
    };
    let judged = match site {
        "except" => judged,
        _ if logged => format!("{judged}; logged with traceback"),
        _ => judged,
    };
    match kind {
        "thread" => "killed its thread; the rest of the program kept going".into(),
        "process" if site != "process" => "killed its worker process; the rest of the program kept going".into(),
        "pool" if !logged => "kept as the result of a task; nothing read it".into(),
        "library" => format!("caught inside library code: {judged}"),
        _ => judged,
    }
}
