//! Library functions that say what became of an error when no exception event does: something
//! formats its traceback, for example. They are recognised by their code object when they start,
//! and their arguments are read from their frame. Nothing is patched.

use pyo3::prelude::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hook {
    /// `TracebackException(type, error, traceback)`: every traceback the standard library prints
    /// or formats goes through it, and so does every one that `logging` writes.
    Traceback,
    /// A logging library or error tracker is given an error, or takes the one being handled.
    Report,
}

/// Functions known by module and name.
const KNOWN: [(&str, &str, Hook); 2] = [
    ("traceback", "TracebackException.__init__", Hook::Traceback),
    ("rich.traceback", "Traceback.extract", Hook::Report),
];
/// Library functions that do this whatever library they are in.
const REPORTERS: [&str; 3] = ["capture_exception", "format_exception", "print_exception"];

/// The hook for a function that isn't the user's, if it is one of these.
pub fn find(code: &Bound<'_, PyAny>) -> Option<Hook> {
    let qualname: String = code.getattr("co_qualname").ok()?.extract().ok()?;
    let known = KNOWN
        .iter()
        .find(|(module, name, _)| *name == qualname && is_function(code, module, name));
    if let Some((_, _, hook)) = known {
        return Some(*hook);
    }
    let reports = qualname
        .rsplit('.')
        .next()
        .is_some_and(|name| REPORTERS.contains(&name));
    // those in `traceback` itself end up in `TracebackException`, which knows if there is a traceback
    (reports && !is_function(code, "traceback", &qualname)).then_some(Hook::Report)
}

/// Is this the code of the function with this name in this module?
fn is_function(code: &Bound<'_, PyAny>, module: &str, name: &str) -> bool {
    let function = || {
        let modules = code.py().import("sys")?.getattr("modules")?;
        let mut found = modules.get_item(module)?;
        for part in name.split('.') {
            found = found.getattr(part)?;
        }
        found.getattr("__code__")
    };
    function().is_ok_and(|c| c.is(code))
}
