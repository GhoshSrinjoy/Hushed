//! Turn results into text for people or JSON for tools. Colours are plain ANSI codes, used only when
//! writing to a terminal. Text goes through Python's own sys.stdout/sys.stderr, so it stays in
//! order with the script's output.

use crate::judge::{RunResult, Swallowed, Unwatched};
use crate::records::STILL_RUNNING;
use crate::source::{verdict_text, FileReport, Function};
use indexmap::IndexMap;
use pyo3::prelude::*;
use pyo3::types::PyString;
use serde_json::{json, Value};

const VERSION: &str = env!("CARGO_PKG_VERSION");

type Segment = (String, &'static str); // (text, style)
pub type Line = Vec<Segment>;

fn seg(text: impl Into<String>, style: &'static str) -> Segment {
    (text.into(), style)
}

fn plain(text: impl Into<String>) -> Segment {
    (text.into(), "")
}

/// Collects lines of styled segments.
struct Out {
    unicode: bool, // or plain ASCII symbols
    lines: Vec<Line>,
}

/// Where the lines go: `sys.stdout` or `sys.stderr`.
struct Stream<'py> {
    stream: Bound<'py, PyAny>,
    encoding: String,
}

impl<'py> Stream<'py> {
    fn new(py: Python<'py>, name: &str) -> PyResult<Self> {
        let stream = py.import("sys")?.getattr(name)?;
        let encoding = stream.getattr("encoding").ok().and_then(|e| e.extract::<String>().ok());
        let encoding = encoding.unwrap_or_else(|| "utf-8".into());
        Ok(Stream { stream, encoding })
    }

    fn out(&self) -> Out {
        let symbols = PyString::new(self.stream.py(), "─✗✓←×·");
        Out {
            unicode: symbols.call_method1("encode", (self.encoding.as_str(),)).is_ok(),
            lines: Vec::new(),
        }
    }

    /// Write everything in one go.
    fn write(&self, out: Out) -> PyResult<()> {
        let color = supports_color(&self.stream);
        let mut text = String::new();
        for segments in &out.lines {
            for (t, style) in segments {
                if color && !style.is_empty() && !t.is_empty() {
                    text.push_str(&format!("\x1b[{}m{t}\x1b[0m", ansi(style)));
                } else {
                    text.push_str(t);
                }
            }
            text.push('\n');
        }
        // never crash on a character the stream cannot encode (e.g. cp1252 on Windows)
        let s = PyString::new(self.stream.py(), &text);
        let enc = self.encoding.as_str();
        let safe = match s
            .call_method1("encode", (enc, "backslashreplace"))
            .and_then(|b| b.call_method1("decode", (enc, "replace")))
        {
            Ok(safe) => safe,
            Err(_) => s
                .call_method1("encode", ("ascii", "backslashreplace"))?
                .call_method1("decode", ("ascii",))?,
        };
        self.stream.call_method1("write", (safe,))?;
        self.stream.call_method0("flush")?;
        Ok(())
    }
}

impl Out {
    fn sym(&self, fancy: &'static str, ascii: &'static str) -> &'static str {
        if self.unicode {
            fancy
        } else {
            ascii
        }
    }

    fn line(&mut self, segments: Line) {
        self.lines.push(segments);
    }

    fn blank(&mut self) {
        self.lines.push(Vec::new());
    }

    fn rule(&mut self, title: &str) {
        let bar = self.sym("─", "-");
        let fill = 64usize.saturating_sub(title.chars().count()).max(3);
        self.line(vec![seg(
            format!("{} {title} {}", bar.repeat(2), bar.repeat(fill)),
            "bold",
        )]);
    }
}

fn ansi(style: &str) -> &'static str {
    match style {
        "bold" => "1",
        "dim" => "2",
        "red" => "31",
        "green" => "32",
        "yellow" => "33",
        "cyan" => "36",
        "bold red" => "1;31",
        "bold green" => "1;32",
        "bold yellow" => "1;33",
        _ => "0",
    }
}

fn supports_color(stream: &Bound<'_, PyAny>) -> bool {
    if std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()) || std::env::var("TERM").is_ok_and(|t| t == "dumb") {
        return false;
    }
    if std::env::var_os("FORCE_COLOR").is_some_and(|v| !v.is_empty()) {
        return true;
    }
    if !stream
        .call_method0("isatty")
        .and_then(|r| r.is_truthy())
        .unwrap_or(false)
    {
        return false;
    }
    enable_ansi(stream.call_method0("fileno").and_then(|f| f.extract()).unwrap_or(-1))
}

/// Windows consoles need virtual-terminal processing switched on before they show ANSI colours.
#[cfg(windows)]
fn enable_ansi(fd: i64) -> bool {
    use windows_sys::Win32::System::Console::{
        GetConsoleMode, GetStdHandle, SetConsoleMode, CONSOLE_MODE, ENABLE_VIRTUAL_TERMINAL_PROCESSING,
        STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
    };
    let which = match fd {
        1 => STD_OUTPUT_HANDLE,
        2 => STD_ERROR_HANDLE,
        _ => return false,
    };
    // SAFETY: plain Win32 console calls on this process's own standard handle.
    unsafe {
        let handle = GetStdHandle(which);
        let mut mode: CONSOLE_MODE = 0;
        if GetConsoleMode(handle, &mut mode) == 0 {
            return false;
        }
        mode & ENABLE_VIRTUAL_TERMINAL_PROCESSING != 0
            || SetConsoleMode(handle, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING) != 0
    }
}

#[cfg(not(windows))]
fn enable_ansi(_fd: i64) -> bool {
    true
}

// ---------------------------------------------------------------- run report

/// How the options that the report mentions are spelled.
pub struct Names {
    all: &'static str,
    include: &'static str,
}

pub const OPTIONS: Names = Names {
    all: "--all",
    include: "--include",
};
/// For `import hushed`.
pub const VARIABLES: Names = Names {
    all: "HUSHED_ALL=1",
    include: "HUSHED_INCLUDE",
};
const PYTEST_OPTIONS: Names = Names {
    all: "--hushed-all",
    include: "--hushed-include",
};

pub fn print_run(py: Python<'_>, result: &RunResult, show_all: bool, top: usize, names: &Names) -> PyResult<()> {
    let stderr = Stream::new(py, "stderr")?;
    let mut out = stderr.out();
    out.blank();
    out.rule(&format!("hushed: {}", result.target));
    out.line(status(result));
    out.blank();
    errors(&mut out, result, show_all, names);
    if result.timing {
        functions(&mut out, result, top);
    }
    out.blank();
    stderr.write(out)
}

/// The report of `pytest --hushed`, for pytest to print.
pub fn suite(result: &RunResult, show_all: bool, unicode: bool) -> Vec<Line> {
    let mut out = Out {
        unicode,
        lines: Vec::new(),
    };
    errors(&mut out, result, show_all, &PYTEST_OPTIONS);
    out.lines
}

fn errors(out: &mut Out, result: &RunResult, show_all: bool, names: &Names) {
    let (hidden, visible): (Vec<&Swallowed>, Vec<&Swallowed>) = result.swallowed.iter().partition(|s| s.hidden);
    let (accepted, handled): (Vec<&Swallowed>, Vec<&Swallowed>) = visible.iter().partition(|s| s.accepted.is_some());
    let (in_results, handled): (Vec<&Swallowed>, Vec<&Swallowed>) = handled.iter().partition(|s| s.in_results());
    let (unclear, handled): (Vec<&Swallowed>, Vec<&Swallowed>) = handled.iter().partition(|s| s.is_unclear());
    let looked_fine = match (result.status, result.exit_code) {
        ("ok" | "exit", 0) if result.suite => " (the tests passed)",
        ("ok" | "exit", 0) => " (the run looked fine)",
        _ => "",
    };
    if hidden.is_empty() {
        let tick = out.sym("✓", "+");
        let new = if accepted.is_empty() { "" } else { "new " };
        let files = match result.files.len() {
            1 => "1 file".to_owned(),
            n => format!("{n} files"),
        };
        let processes = match result.processes {
            1 => String::new(),
            n => format!(" in {n} processes"),
        };
        let sure = in_results.is_empty()
            && unclear.is_empty()
            && result.not_watched.is_empty()
            && result.lost_workers == 0
            && !result.files.is_empty()
            && !result.only_tests;
        out.line(if sure {
            vec![
                seg(format!("{tick} no {new}swallowed errors"), "bold green"),
                seg(format!("  ({files} watched{processes})"), "dim"),
            ]
        } else {
            vec![seg(format!("no {new}swallowed errors found, but"), "bold")]
        });
    } else {
        let headline = format!("{} {}", out.sym("✗", "x"), how_many(&hidden, "swallowed"));
        out.line(vec![seg(headline, "bold red"), seg(looked_fine, "red")]);
        for s in &hidden {
            swallowed(out, s);
        }
    }
    if !in_results.is_empty() {
        let what = if in_results.len() == 1 { "a result" } else { "results" };
        let count = how_many(&in_results, &format!("returned as {what}"));
        out.line(vec![seg(
            format!("! {count}, and never raised or logged"),
            "bold yellow",
        )]);
        for s in &in_results {
            swallowed(out, s);
        }
    }
    if !unclear.is_empty() {
        let whose = if unclear.len() == 1 {
            "its handler"
        } else {
            "their handlers"
        };
        let count = how_many(&unclear, "caught");
        out.line(vec![seg(
            format!("! {count}, and the source of {whose} can't be read"),
            "bold yellow",
        )]);
        for s in &unclear {
            swallowed(out, s);
        }
    }
    if (result.files.is_empty() || result.only_tests) && result.lost_workers == 0 {
        let what = if result.files.is_empty() {
            "! none of the code that ran was watched"
        } else {
            "! only the tests were watched, not the code they test"
        };
        let hint = format!("; name its folder with {}", names.include);
        out.line(vec![seg(what, "bold yellow"), plain(hint)]);
    }
    for u in &result.not_watched {
        let started = format!(
            "; started by {} ({}:{})",
            u.started.function, u.started.file, u.started.line
        );
        out.line(vec![
            seg(format!("! {}", not_watched(u)), "bold yellow"),
            plain(started),
        ]);
    }
    let lost = match result.lost_workers {
        0 => None,
        1 => Some("a worker process".to_owned()),
        n => Some(format!("{n} worker processes")),
    };
    if let Some(lost) = lost {
        let text = format!("! {lost} of pytest-xdist crashed; what was swallowed there is missing");
        out.line(vec![seg(text, "bold yellow")]);
    }
    if result.not_watched.iter().any(|u| u.what.starts_with("python")) {
        let hint = "  a script reports its own errors with `import hushed` as its first line";
        out.line(vec![seg(hint, "dim")]);
    }
    let groups = [
        (&accepted, "Accepted", "accepted by a comment or the baseline"),
        (&handled, "Caught on purpose", "caught on purpose"),
    ];
    let mut counted = Vec::new();
    for (errors, title, what) in groups.iter().filter(|(errors, ..)| !errors.is_empty()) {
        if show_all {
            out.blank();
            out.line(vec![seg(format!("{title}: {}", how_many(errors, "")), "bold")]);
            for s in *errors {
                swallowed(out, s);
            }
        } else {
            counted.push(format!("  + {}", how_many(errors, what)));
        }
    }
    if let Some(last) = counted.last_mut() {
        last.push_str(&format!("; show them with {}", names.all));
    }
    for text in counted {
        out.line(vec![seg(text, "dim")]);
    }
}

fn functions(out: &mut Out, result: &RunResult, top: usize) {
    if !result.functions.is_empty() {
        out.blank();
        out.line(vec![
            seg("Time per function", "bold"),
            seg("  (includes the calls it makes)", "dim"),
        ]);
        let shown = &result.functions[..top.min(result.functions.len())];
        let width = shown
            .iter()
            .map(|f| f.function.chars().count())
            .max()
            .unwrap_or(0)
            .min(48);
        for f in shown {
            let calls = format!("{} call{}", f.calls, if f.calls == 1 { "" } else { "s" });
            out.line(vec![
                plain(format!("  {:9.3}s  ", f.seconds)),
                seg(format!("{:<width$}", f.function), "cyan"),
                plain(format!("  {calls}")),
            ]);
        }
        if result.functions.len() > shown.len() {
            out.line(vec![seg(
                format!("  ... {} more", result.functions.len() - shown.len()),
                "dim",
            )]);
        }
    }
    if !result.never_ran.is_empty() {
        let names: Vec<String> = result
            .never_ran
            .iter()
            .take(10)
            .map(|l| format!("{} ({}:{})", l.function, l.file, l.line))
            .collect();
        let more = result.never_ran.len() - names.len();
        let tail = if more > 0 {
            format!(" and {more} more")
        } else {
            String::new()
        };
        out.blank();
        out.line(vec![
            seg(format!("Never ran ({}): ", result.never_ran.len()), "bold"),
            plain(names.join(", ") + &tail),
        ]);
    }
}

/// "3 errors were swallowed", "1 error was swallowed 3 times", "4 errors were swallowed, 900 times
/// in all". An error is one type raised and caught at the same lines; a loop can repeat it.
fn how_many(errors: &[&Swallowed], what: &str) -> String {
    let n = errors.len();
    let times: u64 = errors.iter().map(|s| s.count).sum();
    let (noun, verb) = if n == 1 { ("error", "was") } else { ("errors", "were") };
    let base = if what.is_empty() {
        format!("{n} {noun}")
    } else {
        format!("{n} {noun} {verb} {what}")
    };
    match (n, times) {
        (n, t) if t == n as u64 => base,
        (1, t) => format!("{base} {t} times"),
        (_, t) => format!("{base}, {t} times in all"),
    }
}

fn not_watched(u: &Unwatched) -> String {
    if let Some(process) = u.what.strip_suffix(STILL_RUNNING) {
        return match u.count {
            1 => format!("1 {process} was still running"),
            n => format!("{n} {process}es were still running"),
        };
    }
    match (u.what.as_str(), u.count) {
        (command, 1) if command.starts_with("python") => format!("`{command}` was not watched"),
        (command, n) if command.starts_with("python") => format!("`{command}` ran {n} times and was not watched"),
        (process, 1) => format!("1 {process} was not watched"),
        (process, n) => format!("{n} {process}es were not watched"),
    }
}

fn status(r: &RunResult) -> Vec<Segment> {
    let took = format!(" in {:.2}s", r.seconds);
    match r.status {
        "ok" => vec![seg("finished normally", "green"), plain(took)],
        "exit" => {
            let style = if r.exit_code == 0 { "green" } else { "yellow" };
            vec![seg(format!("exited with code {}", r.exit_code), style), plain(took)]
        }
        "interrupted" => vec![seg("interrupted", "yellow"), plain(format!(" after {:.2}s", r.seconds))],
        _ => {
            let at = r
                .error_at
                .as_ref()
                .map(|a| format!(" at {} ({}:{})", a.function, a.file, a.line));
            let error = r.error.as_deref().unwrap_or("");
            vec![
                seg("crashed", "bold red"),
                plain(took),
                plain(format!(": {error}{}", at.unwrap_or_default())),
            ]
        }
    }
}

fn swallowed(out: &mut Out, s: &Swallowed) {
    let title = if s.message.is_empty() {
        s.exc_type.clone()
    } else {
        format!("{}: {}", s.exc_type, s.message)
    };
    let times = if s.count > 1 {
        format!("  {}{}", out.sym("×", "x"), s.count)
    } else {
        String::new()
    };
    let arrow = out.sym("←", "<-");
    let accepted = match s.accepted {
        Some("baseline") => " (in the baseline)",
        Some(_) => " (# hushed: ignore)",
        None => "",
    };
    let width = s.raised.function.chars().count().max(s.caught.function.chars().count());
    out.line(vec![plain("  "), seg(title, "bold"), seg(times, "yellow")]);
    out.line(vec![
        seg("      raised  ", "dim"),
        plain(format!(
            "{:<width$}  {}:{}",
            s.raised.function, s.raised.file, s.raised.line
        )),
    ]);
    let last = if s.kind == "task" { "left  " } else { "caught" }; // nothing caught it there
    out.line(vec![
        seg(format!("      {last}  "), "dim"),
        plain(format!(
            "{:<width$}  {}:{}",
            s.caught.function, s.caught.file, s.caught.line
        )),
        seg(
            format!("  {arrow} {}{accepted}", s.reason),
            if s.hidden { "yellow" } else { "dim" },
        ),
    ]);
    if let Some(tests) = &s.tests {
        let more = match tests.len() {
            0 | 1 => String::new(),
            2 => " and 1 more test".into(),
            n => format!(" and {} more tests", n - 1),
        };
        let first = tests
            .first()
            .map_or("no test: while importing or tidying up", String::as_str);
        out.line(vec![seg("      in      ", "dim"), plain(format!("{first}{more}"))]);
    }
}

// ---------------------------------------------------------------- static report

pub fn print_analysis(py: Python<'_>, reports: &[FileReport], verbose: bool) -> PyResult<()> {
    let stdout = Stream::new(py, "stdout")?;
    let mut out = stdout.out();
    for r in reports {
        out.blank();
        if let Some(error) = &r.error {
            out.rule(&r.path);
            out.line(vec![seg("  could not analyze: ", "red"), plain(error.clone())]);
            continue;
        }
        let hiding: Vec<_> = r.handlers.iter().filter(|h| h.hides_errors).collect();
        let dot = out.sym("·", "-");
        out.rule(&format!(
            "{} {dot} {} functions {dot} {} except blocks ({} can hide errors) {dot} {} print() calls",
            r.path,
            r.functions.len(),
            r.handlers.len(),
            hiding.len(),
            r.prints.len()
        ));
        if !r.functions.is_empty() {
            functions_table(&mut out, &r.functions);
        }
        if !hiding.is_empty() {
            out.blank();
            out.line(vec![seg("  except blocks that can hide errors", "bold")]);
            let width = hiding.iter().map(|h| h.scope.chars().count()).max().unwrap_or(0);
            for h in hiding {
                out.line(vec![
                    plain(format!("  {:>5}  ", h.line)),
                    seg(format!("{:<width$}", h.scope), "cyan"),
                    plain(format!("  `{}` ", h.clause)),
                    seg(verdict_text(h.verdict), "yellow"),
                ]);
            }
        }
        if verbose {
            let mut prints: IndexMap<&str, Vec<String>> = IndexMap::new();
            for (line, scope) in &r.prints {
                prints.entry(scope).or_default().push(line.to_string());
            }
            by_scope(
                &mut out,
                "print() calls",
                prints.into_iter().map(|(k, v)| (k.to_owned(), v)).collect(),
            );
            let variables = r
                .variables
                .iter()
                .map(|(k, v)| (k.clone(), v.iter().cloned().collect()))
                .collect();
            by_scope(&mut out, "assigned variables", variables);
        }
    }
    out.blank();
    stdout.write(out)
}

fn functions_table(out: &mut Out, functions: &[Function]) {
    let head = ["line", "function", "args", "complexity", "returns", "docstring"].map(String::from);
    let rows: Vec<[String; 6]> = functions
        .iter()
        .map(|f| {
            let args = if f.args.is_empty() {
                "-".to_owned()
            } else {
                f.args.join(", ")
            };
            [
                f.line.to_string(),
                format!("{}{}", if f.is_async { "async " } else { "" }, f.qualname),
                clip(&args, 32),
                f.complexity.to_string(),
                f.returns.to_owned(),
                (if f.docstring { "yes" } else { "no" }).to_owned(),
            ]
        })
        .collect();
    let widths: Vec<usize> = (0..6)
        .map(|i| {
            rows.iter()
                .map(|r| r[i].chars().count())
                .chain([head[i].len()])
                .max()
                .unwrap_or(0)
        })
        .collect();
    out.blank();
    out.line(vec![seg(format!("  {}", cells(&head, &widths)), "dim")]);
    for (row, f) in rows.iter().zip(functions) {
        out.line(vec![
            plain("  "),
            seg(cells(row, &widths), if f.complexity > 10 { "yellow" } else { "" }),
        ]);
    }
}

fn cells(row: &[String; 6], widths: &[usize]) -> String {
    let cells: Vec<String> = row
        .iter()
        .zip(widths)
        .enumerate()
        .map(|(i, (cell, &w))| {
            if i == 0 || i == 3 {
                format!("{cell:>w$}")
            } else {
                format!("{cell:<w$}")
            }
        })
        .collect();
    cells.join("  ").trim_end().to_owned()
}

fn clip(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        text.to_owned()
    } else {
        text.chars().take(width - 3).collect::<String>() + "..."
    }
}

fn by_scope(out: &mut Out, title: &str, items: Vec<(String, Vec<String>)>) {
    if items.is_empty() {
        return;
    }
    out.blank();
    out.line(vec![seg(format!("  {title}"), "bold")]);
    for (scope, values) in items {
        out.line(vec![
            plain("    "),
            seg(scope, "cyan"),
            plain(format!(": {}", values.join(", "))),
        ]);
    }
}

// ---------------------------------------------------------------- JSON

pub fn run_json(result: &RunResult) -> Value {
    let mut run = serde_json::to_value(result).unwrap_or(Value::Null);
    let total = |wanted: fn(&Swallowed) -> bool| -> u64 {
        result.swallowed.iter().filter(|s| wanted(s)).map(|s| s.count).sum()
    };
    let hidden = total(|s| s.hidden);
    let accepted = total(|s| s.accepted.is_some());
    let in_results = total(Swallowed::in_results);
    let unclear = total(Swallowed::is_unclear);
    let on_purpose = total(|s| !s.is_listed() && s.accepted.is_none());
    if let Value::Object(map) = &mut run {
        map.insert(
            "summary".into(),
            json!({
                "hidden_errors": hidden,
                "returned_as_results": in_results,
                "unclear": unclear,
                "accepted": accepted,
                "caught_on_purpose": on_purpose,
            }),
        );
    }
    json!({"tool": "hushed", "version": VERSION, "run": run})
}

pub fn analysis_json(reports: &[FileReport]) -> Value {
    json!({"tool": "hushed", "version": VERSION, "files": reports})
}
