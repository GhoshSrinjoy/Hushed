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

pub struct Options {
    pub target: String,
    pub args: Vec<String>,
    pub module: bool,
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
        Judge::new(self.roots(), rules).fill(result, &self.records(py)?, entry, all);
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
    // like `python script.py` (or `python folder/`, or `python -m module`)
    let script = paths::absolute(&opts.target);
    let path0 = if opts.module {
        paths::absolute(".")
    } else if Path::new(&script).is_dir() {
        script.clone()
    } else {
        paths::import_folder(&script).unwrap_or_default()
    };
    let sys = py.import("sys")?;
    let safe: bool = sys.getattr("flags")?.getattr("safe_path")?.extract()?; // `python -P` adds no folder
    let watch = Watch::start(py, &opts.roots, opts.timing)?;
    RUNNING.store(true, Ordering::Relaxed);
    let (sys_path, saved_argv) = (sys.getattr("path")?, sys.getattr("argv")?);
    let saved_path0 = sys_path.get_item(0)?;
    let modules = sys.getattr("modules")?;
    let own_main = modules.get_item("__main__")?;
    sys.setattr(
        "argv",
        PyList::new(py, std::iter::once(&opts.target).chain(&opts.args))?,
    )?;
    if !safe {
        sys_path.set_item(0, path0)?;
    }
    let clock = Instant::now();
    let extension = Path::new(&script).extension().unwrap_or_default();
    let is_source = !opts.module && (extension == "py" || extension == "pyw") && Path::new(&script).is_file();
    let outcome = if is_source {
        run_file(py, &script)
    } else {
        run_other(py, if opts.module { &opts.target } else { &script }, opts.module)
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
    modules.set_item("__main__", own_main)?; // what the program still has goes now, while it is watched
    watch.stop(py);
    let entry = if opts.module {
        module_file(py, &opts.target) // while sys.path[0] still finds it
    } else if Path::new(&script).is_dir() {
        Some(Path::new(&script).join("__main__.py").to_string_lossy().into_owned())
    } else {
        Some(script.clone())
    };
    sys.setattr("argv", saved_argv)?;
    if !safe {
        sys_path.set_item(0, saved_path0)?;
    }
    let report = !watch.in_fork();
    if report {
        watch.fill(py, &mut result, &opts.rules, entry.as_deref(), opts.all)?;
    } else {
        watch.monitor.get().end(py);
    }
    Ok((result, report))
}

/// Run a file like `python script.py` does. It finds everything there that it would find without hushed.
fn run_file(py: Python<'_>, script: &str) -> PyResult<()> {
    let builtins = py.import("builtins")?;
    let loader = py.import("_frozen_importlib_external")?.getattr("SourceFileLoader")?;
    let main = PyModule::new(py, "__main__")?;
    main.setattr("__builtins__", &builtins)?;
    main.setattr("__loader__", loader.call1(("__main__", script))?)?;
    main.setattr("__file__", script)?;
    if py.version_info() < (3, 14) {
        main.setattr("__annotations__", PyDict::new(py))?;
    }
    if py.version_info() < (3, 15) {
        main.setattr("__cached__", py.None())?;
    }
    py.import("sys")?.getattr("modules")?.set_item("__main__", &main)?;
    let source = PyBytes::new(py, &std::fs::read(script)?);
    let code = builtins.call_method1("compile", (source, script, "exec", 0, true))?;
    builtins.call_method1("exec", (code, main.dict()))?;
    Ok(())
}

/// Run a module like `python -m` does, or a folder, a zip file or compiled code like `python path`. That
/// imports more modules than the program itself may need.
fn run_other(py: Python<'_>, target: &str, is_module: bool) -> PyResult<()> {
    let kwargs = PyDict::new(py);
    kwargs.set_item("run_name", "__main__")?;
    if is_module {
        kwargs.set_item("alter_sys", true)?;
    }
    let function = if is_module { "run_module" } else { "run_path" };
    py.import("runpy")?.call_method(function, (target,), Some(&kwargs))?;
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

/// The file `python -m name` runs: the module's own, or its `__main__` for a package.
fn module_file(py: Python<'_>, name: &str) -> Option<String> {
    let util = py.import("importlib.util").ok()?;
    let find = |name: &str| util.call_method1("find_spec", (name,)).ok().filter(|s| !s.is_none());
    let spec = find(name)?;
    let spec = if spec.getattr("submodule_search_locations").ok()?.is_none() {
        spec
    } else {
        find(&format!("{name}.__main__"))?
    };
    spec.getattr("origin").ok()?.extract().ok()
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
