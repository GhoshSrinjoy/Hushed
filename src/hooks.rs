//! Library functions that say what became of an error when no exception event does: something
//! formats its traceback, or it is returned as a result. They are recognised by their code object
//! when they start, and their arguments are read from their frame. Nothing is patched.

use pyo3::prelude::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hook {
    /// `TracebackException(type, error, traceback)`: every traceback the standard library prints
    /// or formats goes through it, and so does every one that `logging` writes.
    Traceback,
    /// A logging library or error tracker is given an error, or takes the one being handled.
    Report,
    /// `gather()` makes its future.
    Gather,
    /// One of the awaitables given to `gather()` is done.
    GatherDone,
    /// asyncio logs an error that nobody else took care of ("Task exception was never retrieved").
    Complaint,
    /// Someone calls `exception()` of a `concurrent.futures` future.
    Asked,
    /// Such a future gets an error for its result.
    Failed,
    /// A task of a `multiprocessing` pool is done.
    PoolResult,
    /// `multiprocessing` starts a worker process.
    Worker,
    /// Someone looks at the exit code of such a process.
    ExitCode,
    /// A worker process wraps the error of a task, to send it back as the result.
    SentBack,
    /// A process sends something to another one, for example that result.
    Sends,
    /// A worker process is about to end.
    Ends,
    /// `subprocess` starts a program.
    Subprocess,
    /// A framework looks for the function that the program registered for an error.
    Lookup,
}

/// Functions known by module and name.
const KNOWN: [(&str, &str, Hook); 11] = [
    ("traceback", "TracebackException.__init__", Hook::Traceback),
    ("rich.traceback", "Traceback.extract", Hook::Report),
    // pytest reports every error it makes one of these of: failed tests, skipped ones, ...
    ("_pytest._code.code", "ExceptionInfo.from_exc_info", Hook::Report),
    ("asyncio.tasks", "_GatheringFuture.__init__", Hook::Gather),
    ("asyncio.tasks", "gather.<locals>._done_callback", Hook::GatherDone),
    (
        "asyncio.base_events",
        "BaseEventLoop.default_exception_handler",
        Hook::Complaint,
    ),
    ("concurrent.futures._base", "Future.exception", Hook::Asked),
    ("concurrent.futures._base", "Future.set_exception", Hook::Failed),
    ("multiprocessing.pool", "ApplyResult._set", Hook::PoolResult),
    ("multiprocessing.pool", "MapResult._set", Hook::PoolResult),
    ("subprocess", "Popen._execute_child", Hook::Subprocess),
];
/// Functions known by name in any library: `multiprocessing` has copies and extensions, such as
/// `multiprocess` and `loky`.
const ANYWHERE: [(&str, Hook); 7] = [
    ("BaseProcess.start", Hook::Worker),
    ("BaseProcess.exitcode", Hook::ExitCode),
    ("ExceptionWithTraceback.__init__", Hook::SentBack),
    ("_ExceptionWithTraceback.__init__", Hook::SentBack),
    ("Connection._send_bytes", Hook::Sends),
    ("PipeConnection._send_bytes", Hook::Sends),
    ("_flush_std_streams", Hook::Ends),
];
/// Functions and methods of any library that report an error, whatever class they are in.
const REPORTERS: [&str; 3] = ["capture_exception", "format_exception", "print_exception"];
/// The same for `Hook::Lookup`. Flask, Quart and Falcon have the first one, Starlette (FastAPI) and Django Ninja the
/// second, Litestar the third, and Sanic the last.
const LOOKUPS: [&str; 4] = [
    "_find_error_handler",
    "_lookup_exception_handler",
    "get_exception_handler",
    "_full_lookup",
];

/// The hook for a function that isn't the user's, if it is one of these.
pub fn find(code: &Bound<'_, PyAny>) -> Option<Hook> {
    let qualname: String = code.getattr("co_qualname").ok()?.extract().ok()?;
    let known = KNOWN
        .iter()
        .find(|(module, name, _)| *name == qualname && is_function(code, module, name));
    if let Some((_, _, hook)) = known {
        return Some(*hook);
    }
    if let Some((_, hook)) = ANYWHERE.iter().find(|(name, _)| *name == qualname) {
        return Some(*hook);
    }
    let name = qualname.rsplit('.').next().unwrap_or_default();
    if LOOKUPS.contains(&name) {
        return Some(Hook::Lookup);
    }
    let reports = REPORTERS.contains(&name);
    // those in `traceback` itself end up in `TracebackException`, which knows if there is a traceback
    (reports && !is_function(code, "traceback", &qualname)).then_some(Hook::Report)
}

/// Is this the code of the function with this qualified name in this module?
fn is_function(code: &Bound<'_, PyAny>, module: &str, name: &str) -> bool {
    let check = || -> PyResult<bool> {
        let modules = code.py().import("sys")?.getattr("modules")?;
        let mut found = modules.get_item(module)?;
        let (outer, inner) = match name.split_once(".<locals>.") {
            Some((outer, _)) => (outer, true),
            None => (name, false),
        };
        for part in outer.split('.') {
            found = found.getattr(part)?;
        }
        let found = found.getattr("__code__")?;
        if !inner {
            return Ok(found.is(code));
        }
        // a nested function's code is one of the constants of the function around it
        let mut constants = found.getattr("co_consts")?.try_iter()?;
        Ok(constants.any(|c| c.is_ok_and(|c| c.is(code))))
    };
    check().unwrap_or(false)
}
