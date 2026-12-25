//! Run a script under sys.monitoring, from `sys.argv` to its exit code.

use crate::judge::{Judge, Location, Rules, RunResult};
use crate::monitor::{self, Lines, Monitor};
use crate::paths::{self, Roots};
use crate::records::Records;
use pyo3::exceptions::{PyKeyboardInterrupt, PyRuntimeError, PySystemExit};
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict, PyList};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

const HOOKS: [(&str, &str); 4] = [
    ("PY_START", "on_start"),
    ("RAISE", "on_raise"),
    ("EXCEPTION_HANDLED", "on_handled"),
    ("RERAISE", "on_reraise"),
];
const TIMING_HOOKS: [(&str, &str); 5] = [
    ("PY_RESUME", "on_resume"),
    ("PY_THROW", "on_throw"),
    ("PY_RETURN", "on_leave"),
    ("PY_YIELD", "on_leave"),
    ("PY_UNWIND", "on_unwind"),
];

/// Is `run` running a program?
pub static RUNNING: AtomicBool = AtomicBool::new(false);

/// What `python` can run besides `-c`.
pub enum Program {
    Module,        // `python -m name`
    Main,          // the `__main__.py` in a folder or a zip file
    File(Vec<u8>), // a script, or compiled code: what is in the file
}

impl Program {
    /// What there is to run at this path.
    pub fn at(path: &str) -> std::io::Result<Program> {
        if Path::new(path).is_dir() {
            return Ok(Program::Main);
        }
        let content = std::fs::read(path)?;
        // a zip file ends with a table of contents, whose last part can hold a comment
        let end = content.len().saturating_sub(22 + 65_535);
        let is_zip = content[end..].windows(4).any(|bytes| bytes == b"PK\x05\x06");
        Ok(if is_zip { Program::Main } else { Program::File(content) })
    }
}

pub struct Options {
    pub target: String,
    pub args: Vec<String>,
    pub program: Program,
    pub roots: Vec<String>,
    pub timing: bool,
    pub all: bool, // list functions that never ran in every watched file, not only the script's
    pub rules: Rules,
}

/// `sys.monitoring` switched on for one `Monitor`, until `stop`.
pub struct Watch {
    pid: u32,
    events: Vec<i64>,
    pub timing: bool,
    pub monitor: Py<Monitor>,
}

impl Watch {
    /// Start watching the code under `roots`, except the standard library and installed packages.
    pub fn start(py: Python<'_>, roots: &[String], timing: bool) -> PyResult<Watch> {
        Watch::begin(py, Roots::new(roots, &skip_dirs(py)), timing)
    }

    pub fn begin(py: Python<'_>, roots: Roots, timing: bool) -> PyResult<Watch> {
        let mon = py.import("sys")?.getattr("monitoring")?;
        let tool = (3..=4u8) // the tool ids with no assigned role
            .find(|i| mon.call_method1("get_tool", (*i,)).is_ok_and(|t| t.is_none()))
            .ok_or_else(|| PyRuntimeError::new_err("no free sys.monitoring tool id (another tool is using 3 and 4)"))?;
        let disable = mon.getattr("DISABLE")?.unbind();
        let monitor = Bound::new(py, Monitor::new(tool, roots, timing, disable))?;

        let events = mon.getattr("events")?;
        let timing_hooks: &[(&str, &str)] = if timing { &TIMING_HOOKS } else { &[] };
        let mut hooks: Vec<(i64, Bound<PyAny>)> = Vec::new();
        for (event, method) in HOOKS.iter().chain(timing_hooks) {
            hooks.push((events.getattr(*event)?.extract()?, monitor.getattr(*method)?));
        }
        mon.call_method1("use_tool_id", (tool, "hushed"))?;
        let watch = Watch {
            pid: std::process::id(),
            events: hooks.iter().map(|(id, _)| *id).collect(),
            timing,
            monitor: monitor.unbind(),
        };
        let started = hooks
            .iter()
            .try_for_each(|(id, hook)| mon.call_method1("register_callback", (tool, *id, hook)).map(drop))
            .and_then(|_| mon.call_method1("set_events", (tool, watch.events.iter().sum::<i64>())));
        let started = started.and_then(|_| {
            let os = py.import("os")?;
            if os.hasattr("register_at_fork")? {
                let kwargs = PyDict::new(py);
                kwargs.set_item("before", watch.monitor.getattr(py, "before_fork")?)?;
                kwargs.set_item("after_in_child", watch.monitor.getattr(py, "after_fork_in_child")?)?;
                os.call_method("register_at_fork", (), Some(&kwargs))?;
            }
            Ok(())
        });
        if let Err(e) = started {
            watch.stop(py);
            return Err(e);
        }
        Ok(watch)
    }

    /// Is this a child that the program forked? It leaves its records to its parent, which reports.
    pub fn in_fork(&self) -> bool {
        std::process::id() != self.pid
    }

    pub fn stop(&self, py: Python<'_>) {
        let monitor = self.monitor.get();
        monitor.stop(py);
        let Ok(mon) = py.import("sys").and_then(|sys| sys.getattr("monitoring")) else {
            return;
        };
        for id in &self.events {
            let _ = mon.call_method1("register_callback", (monitor.tool, *id, py.None()));
        }
        let _ = mon.call_method1("free_tool_id", (monitor.tool,));
    }

    /// Stop, and forget what was recorded.
    pub fn cancel(&self, py: Python<'_>) {
        self.stop(py);
        self.monitor.get().children(py); // removes what they left behind
    }

    /// What was recorded, here and in the processes that the program started. Call it after `stop`.
    pub fn records(&self, py: Python<'_>) -> PyResult<Records> {
        let monitor = self.monitor.get();
        let mut records = monitor.records(py, &mut Lines::default())?;
        let mut children = monitor.children(py);
        monitor.find_files(py, children.iter_mut().map(|c| &mut c.records).chain([&mut records]))?;
        records.add_children(children);
        Ok(records)
    }

    pub fn roots(&self) -> &Roots {
        self.monitor.get().roots()
    }

    /// Fill `result` with what was recorded. Call it after `stop`.
    pub fn fill(
        &self,
        py: Python<'_>,
        result: &mut RunResult,
        rules: &Rules,
        entry: Option<&str>,
        all: bool,
    ) -> PyResult<()> {
        Judge::new(py, self.roots(), rules).fill(result, &self.records(py)?, entry, all);
        Ok(())
    }
}

impl RunResult {
    /// The run ended with an uncaught exception, whose traceback Python has printed.
    pub fn crashed(&mut self, exc: &Bound<'_, PyAny>, tb: &Bound<'_, PyAny>, roots: &Roots) -> PyResult<()> {
        let interrupted = exc.is_instance_of::<PyKeyboardInterrupt>();
        (self.status, self.exit_code) = if interrupted {
            ("interrupted", 130)
        } else {
            ("crash", 1)
        };
        let name: String = exc.get_type().getattr("__name__")?.extract()?;
        let text = monitor::message(exc);
        self.error = Some(if text.is_empty() {
            name
        } else {
            format!("{name}: {text}")
        });
        self.error_at = crash_location(tb, roots)?;
        Ok(())
    }

    /// The run ended with `sys.exit(code)`; Python's rules turn the code into an exit status.
    pub fn exited(&mut self, code: &Bound<'_, PyAny>) {
        self.status = "exit";
        self.exit_code = if code.is_none() {
            0
        } else {
            code.extract::<i64>().map_or(1, |n| n as i32)
        };
    }
}

/// Run the program. In a child it forked, which gets here as well, there is no report.
pub fn run(py: Python<'_>, opts: &Options) -> PyResult<(RunResult, bool)> {
    let path = paths::absolute(&opts.target);
    let sys = py.import("sys")?;
    let modules = sys.getattr("modules")?;
    let (own_argv, own_path, own_main) = (
        sys.getattr("argv")?,
        sys.getattr("path")?,
        modules.get_item("__main__")?,
    );
    let watch = Watch::start(py, &opts.roots, opts.timing)?;
    RUNNING.store(true, Ordering::Relaxed);

    let mut argv = vec![match opts.program {
        Program::Module => "-m", // until its file is found
        _ => &opts.target,
    }];
    argv.extend(opts.args.iter().map(String::as_str));
    sys.setattr("argv", PyList::new(py, argv)?)?;
    sys.setattr("path", import_path(&own_path, &opts.program, &path)?)?;
    let main = new_main(py)?;
    modules.set_item("__main__", &main)?;
    let clock = Instant::now();
    let outcome = match &opts.program {
        Program::Module => run_main_of(py, &opts.target, true),
        Program::Main => run_main_of(py, "__main__", false),
        Program::File(content) => run_file(&main, &path, content),
    };

    let mut result = RunResult::new(&opts.target, opts.timing);
    if let Err(err) = outcome {
        let value = err.value(py).clone().into_any();
        if err.is_instance_of::<PySystemExit>(py) {
            let code = value.getattr("code")?;
            if !code.is_none() && code.extract::<i64>().is_err() {
                // like Python, print a code that isn't a number (usually a message) to stderr
                let kwargs = PyDict::new(py);
                kwargs.set_item("file", sys.getattr("stderr")?)?;
                py.import("builtins")?.getattr("print")?.call((&code,), Some(&kwargs))?;
            }
            result.exited(&code);
        } else {
            let tb = user_traceback(py, &value)?;
            value.setattr("__traceback__", &tb)?; // 3.12's hook ignores its tb argument when one is attached
            sys.getattr("excepthook")?.call1((value.get_type(), &value, &tb))?; // print it the way Python would
            result.crashed(&value, &tb, watch.roots())?;
        }
    }
    finish(py);
    result.seconds = clock.elapsed().as_secs_f64();
    let entry: Option<String> = main.getattr("__file__").and_then(|file| file.extract()).ok();
    sys.setattr("argv", own_argv)?;
    sys.setattr("path", own_path)?;
    modules.set_item("__main__", own_main)?;
    drop(main); // what the program still has goes now, while it is watched
    watch.stop(py);
    let report = !watch.in_fork();
    if report {
        watch.fill(py, &mut result, &opts.rules, entry.as_deref(), opts.all)?;
    } else {
        watch.monitor.get().end(py);
    }
    Ok((result, report))
}

// The program has to find everything the way `python` sets it up, so the following does what `python` does.

/// `sys.path` for the program, from hushed's own.
fn import_path<'py>(own: &Bound<'py, PyAny>, program: &Program, path: &str) -> PyResult<Bound<'py, PyList>> {
    let py = own.py();
    let sys_path = own.call_method0("copy")?.cast_into::<PyList>()?;
    let is_safe: bool = py.import("sys")?.getattr("flags")?.getattr("safe_path")?.extract()?; // `python -P`
    if !is_safe {
        sys_path.del_item(0)?; // where hushed's own command is
    }
    let first = match program {
        Program::Main => Some(path.to_owned()),
        _ if is_safe => None,
        Program::Module => Some(paths::absolute(".")),
        Program::File(_) => paths::import_folder(path),
    };
    if let Some(first) = first {
        sys_path.insert(0, first)?;
    }
    Ok(sys_path)
}

/// The `__main__` module, before anything runs in it.
fn new_main(py: Python<'_>) -> PyResult<Bound<'_, PyModule>> {
    let main = PyModule::new(py, "__main__")?;
    main.setattr("__builtins__", py.import("builtins")?)?;
    if py.version_info() < (3, 14) {
        main.setattr("__annotations__", PyDict::new(py))?;
    }
    Ok(main)
}

fn run_file(main: &Bound<'_, PyModule>, path: &str, content: &[u8]) -> PyResult<()> {
    let py = main.py();
    let (builtins, importlib) = (py.import("builtins")?, py.import("_frozen_importlib_external")?);
    let is_compiled = content.starts_with(importlib.getattr("MAGIC_NUMBER")?.extract()?);
    let (loader, code) = if is_compiled {
        let code = PyBytes::new(py, content.get(16..).unwrap_or_default()); // after the header
        let code = py.import("marshal")?.call_method1("loads", (code,))?;
        ("SourcelessFileLoader", code)
    } else {
        let source = PyBytes::new(py, content);
        let code = builtins.call_method1("compile", (source, path, "exec", 0, true))?;
        ("SourceFileLoader", code)
    };
    main.setattr("__loader__", importlib.getattr(loader)?.call1(("__main__", path))?)?;
    main.setattr("__file__", path)?;
    if py.version_info() < (3, 15) {
        main.setattr("__cached__", py.None())?;
    }
    builtins.call_method1("exec", (code, main.dict()))?;
    Ok(())
}

/// Run a module, or the `__main__` in the first folder of `sys.path`, in the `__main__` module. This is
/// the function that `python` itself calls.
fn run_main_of(py: Python<'_>, module: &str, is_module: bool) -> PyResult<()> {
    py.import("runpy")?
        .call_method1("_run_module_as_main", (module, is_module))?;
    Ok(())
}

/// What Python does between the end of the script and the end of the process: wait for its threads
/// and executors, then call its `atexit` handlers. Errors there belong in the report too.
fn finish(py: Python<'_>) {
    let call = |module: &str, function: &str| -> PyResult<()> {
        if let Ok(module) = py.import("sys")?.getattr("modules")?.get_item(module) {
            module.call_method0(function)?;
        }
        Ok(())
    };
    for (module, function) in [("threading", "_shutdown"), ("atexit", "_run_exitfuncs")] {
        if let Err(e) = call(module, function) {
            e.write_unraisable(py, None); // Ctrl+C while waiting, for one: Python carries on as well
        }
    }
}

/// The standard library and hushed itself: never watched. Nor are installed packages, but `Roots` knows
/// those by the names of their folders.
fn skip_dirs(py: Python<'_>) -> Vec<String> {
    ["os", "hushed"].iter().filter_map(|name| folder_of(py, name)).collect()
}

fn folder_of(py: Python<'_>, module: &str) -> Option<String> {
    let file: String = py.import(module).ok()?.getattr("__file__").ok()?.extract().ok()?;
    paths::folder(&file)
}

/// The exception's traceback without the frames of runpy and hushed at the top.
fn user_traceback<'py>(py: Python<'py>, exc: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    let runpy = py.import("sys")?.getattr("modules")?.get_item("runpy").ok(); // if it was needed
    let runpy_file = runpy.and_then(|runpy| runpy.getattr("__file__").ok()?.extract::<String>().ok());
    let runpy_file = runpy_file.map(|f| paths::normcase(&f));
    let package = folder_of(py, "hushed").map(|d| paths::normcase(&d));
    let mut tb = exc.getattr("__traceback__")?;
    while !tb.is_none() {
        let file = paths::normcase(
            &tb.getattr("tb_frame")?
                .getattr("f_code")?
                .getattr("co_filename")?
                .extract::<String>()?,
        );
        let ours = runpy_file.as_deref() == Some(file.as_str())
            || file.starts_with("<frozen")
            || package.as_ref().is_some_and(|p| Path::new(&file).starts_with(p));
        if !ours {
            break;
        }
        tb = tb.getattr("tb_next")?;
    }
    Ok(tb)
}

fn crash_location(tb: &Bound<'_, PyAny>, roots: &Roots) -> PyResult<Option<Location>> {
    let mut found = None;
    let mut tb = tb.clone();
    while !tb.is_none() {
        let code = tb.getattr("tb_frame")?.getattr("f_code")?;
        let (file, function, _) = monitor::info(&code)?;
        let file = paths::find(&file).unwrap_or(file);
        if roots.is_mine(&file) {
            found = Some(Location {
                file: roots.display(&file),
                line: tb.getattr("tb_lineno")?.extract()?,
                function,
            });
        }
        tb = tb.getattr("tb_next")?;
    }
    Ok(found)
}
