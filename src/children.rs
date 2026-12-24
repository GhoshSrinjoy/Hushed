//! Processes the program starts. hushed watches one process, so the report has to say which other
//! Python programs of the user's ran without it.

use crate::paths::{self, Roots};
use pyo3::prelude::*;
use std::path::Path;

/// What a Python command line runs.
#[derive(Debug, PartialEq)]
enum Program {
    Script(String),
    Module(String),
    Code,
}

/// For the arguments of a `subprocess.Popen` call: the command to show when it runs the user's
/// Python code in a process that hushed doesn't see. None for any other program.
pub fn unwatched_python(args: &Bound<'_, PyAny>, roots: &Roots) -> PyResult<Option<String>> {
    let os = args.py().import("os")?;
    let text = |arg: &Bound<'_, PyAny>| -> PyResult<String> { os.call_method1("fsdecode", (arg,))?.extract() };
    let given = |name: &str| args.get_item(name).ok().filter(|v| !v.is_none());
    let Some(command) = given("args") else {
        return Ok(None);
    };
    let mut words = match text(&command) {
        Ok(line) => split(&line),
        Err(_) => command.try_iter()?.map(|w| text(&w?)).collect::<PyResult<Vec<_>>>()?,
    };
    let shell = given("shell").is_some_and(|s| s.is_truthy().unwrap_or(false));
    if let (Some(program), Some(first), false) = (given("executable"), words.first_mut(), shell) {
        *first = text(&program)?;
    }
    let cwd = given("cwd").map_or(Ok(".".into()), |dir| text(&dir))?;
    Ok(program(&words).and_then(|p| match p {
        Program::Code => Some("python -c".into()),
        Program::Script(script) => {
            let path = paths::absolute(&Path::new(&cwd).join(&script).to_string_lossy());
            let main = Path::new(&path).join("__main__.py");
            let file = if main.is_file() { main } else { path.into() };
            is_users(&file, roots).then(|| format!("python {}", script.replace('\\', "/")))
        }
        Program::Module(name) => {
            let path = Path::new(&paths::absolute(&cwd)).join(name.replace('.', "/"));
            let files = [path.with_extension("py"), path.join("__main__.py")];
            let users = files.iter().any(|file| is_users(file, roots));
            users.then(|| format!("python -m {name}"))
        }
    }))
}

/// Is this the user's code, and will it run without telling them about its errors?
fn is_users(file: &Path, roots: &Roots) -> bool {
    let imports_hushed = |source: &str| source.lines().any(|l| l.trim_start().starts_with("import hushed"));
    roots.is_mine(&file.to_string_lossy())
        && std::fs::read(file).is_ok_and(|source| !imports_hushed(&String::from_utf8_lossy(&source)))
}

/// Find the Python interpreter in a command (`env X=1 python -u job.py`) and what it runs.
fn program(words: &[String]) -> Option<Program> {
    let python = words.iter().position(|w| is_python(w))?;
    let mut rest = words[python + 1..].iter();
    while let Some(word) = rest.next() {
        let Some(flags) = word.strip_prefix('-') else {
            return Some(Program::Script(word.clone()));
        };
        if flags.is_empty() {
            return Some(Program::Code); // `python -` reads it from stdin
        }
        if flags.starts_with('-') || flags.starts_with(|c: char| c.is_ascii_digit()) {
            continue; // `--help`, or the `-3.13` of the Windows launcher
        }
        // flags can be joined (`-um job`), and a value can follow its flag directly (`-Xdev`)
        for (i, flag) in flags.char_indices() {
            let value = &flags[i + flag.len_utf8()..];
            let mut value = || match value {
                "" => rest.next().cloned(),
                _ => Some(value.to_owned()),
            };
            match flag {
                'c' => return (python == 0).then_some(Program::Code),
                'm' => return value().filter(|name| name != "hushed").map(Program::Module),
                'X' | 'W' => {
                    value();
                    break;
                }
                _ => {}
            }
        }
    }
    None
}

/// `python`, `python3.13`, `/usr/bin/python3`, `pythonw.exe`, `pypy3`, `py`
fn is_python(word: &str) -> bool {
    let name = word.rsplit(['/', '\\']).next().unwrap_or(word).to_lowercase();
    let name = name.strip_suffix(".exe").unwrap_or(&name);
    let version = ["python", "pypy"].iter().find_map(|p| name.strip_prefix(p));
    name == "py"
        || version.is_some_and(|v| {
            v.chars()
                .all(|c| c.is_ascii_digit() || matches!(c, '.' | 'w' | 't' | 'd'))
        })
}

/// Split a command line into words, minding quotes.
fn split(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quote = None;
    for c in line.chars() {
        match (quote, c) {
            (Some(q), _) if c == q => quote = None,
            (None, '"' | '\'') => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            (None, _) if c.is_whitespace() => words.extend(word.take()),
            _ => word.get_or_insert_default().push(c),
        }
    }
    words.extend(word);
    words
}
