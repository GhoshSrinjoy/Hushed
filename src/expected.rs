//! Which errors a library expects. The handlers of a framework are broad, but it knows what to do with some types:
//! its own (`raise HTTPException(404)`), and those that the program told it about (`@app.errorhandler(NoSuchItem)`).

use crate::paths::Roots;
use pyo3::exceptions::{PyBaseException, PyException};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyModule, PyTuple, PyType};

/// A class and its bases, without those that every error has.
fn types<'py>(class: &Bound<'py, PyType>) -> Vec<Bound<'py, PyAny>> {
    let py = class.py();
    let is_broad = |class: &Bound<'py, PyAny>| {
        class.is(py.get_type::<PyException>())
            || class.is(py.get_type::<PyBaseException>())
            || class.is(py.get_type::<PyAny>())
    };
    class.mro().iter().filter(|class| !is_broad(class)).collect()
}

fn text(value: Bound<'_, PyAny>) -> Option<String> {
    value.extract().ok()
}

/// `flask` of `flask.sansio.app`
fn top(name: &str) -> &str {
    name.split('.').next().unwrap_or_default()
}

// ------------------------------------------------------------------------- what a library knows by itself

/// What is imported now: names, files and contents.
pub struct Modules<'py>(Vec<(String, Option<String>, Bound<'py, PyDict>)>);

impl<'py> Modules<'py> {
    pub fn new(py: Python<'py>) -> Self {
        let modules = py.import("sys").and_then(|sys| sys.getattr("modules"));
        let modules = modules.and_then(|modules| Ok(modules.cast_into::<PyDict>()?.items()));
        let read = |item: Bound<'py, PyAny>| {
            let (name, module): (String, Bound<'py, PyAny>) = item.extract().ok()?;
            let contents = module.cast::<PyModule>().ok()?.dict();
            let file = contents.get_item("__file__").ok()?.and_then(text);
            Some((name, file, contents))
        };
        Modules(modules.iter().flatten().filter_map(read).collect())
    }

    /// Does the library with this file expect errors of this class? It does if the class, or one of its bases, is the
    /// library's own, or one of another library that it has imported by name: Flask has `HTTPException` from Werkzeug.
    pub fn expect(&self, file: &str, class: &Bound<'py, PyAny>, roots: &Roots) -> bool {
        let Self(modules) = self;
        let has_file = |(name, its_file, _): &&(String, Option<String>, _)| {
            name != "__main__" && its_file.as_deref() == Some(file)
        };
        let Some((name, ..)) = modules.iter().find(has_file) else {
            return false;
        };
        let library = top(name);
        let is_known = |class: &Bound<'py, PyAny>| {
            let named = |name| class.getattr(name).ok().and_then(text);
            let (Some(home), Some(class_name)) = (named("__module__"), named("__name__")) else {
                return false;
            };
            let home_file = modules
                .iter()
                .find(|(name, ..)| *name == home)
                .and_then(|m| m.1.as_deref());
            if home_file.is_some_and(|file| roots.is_mine(file)) {
                return false; // the user's own can be in the same namespace package
            }
            let has_it = |(name, _, contents): &(String, _, Bound<'py, PyDict>)| {
                top(name) == library
                    && contents
                        .get_item(&class_name)
                        .ok()
                        .flatten()
                        .is_some_and(|it| it.is(class))
            };
            top(&home) == library || !is_standard(class.py(), top(&home)) && modules.iter().any(has_it)
        };
        class
            .cast::<PyType>()
            .is_ok_and(|class| types(class).iter().any(is_known))
    }
}

/// Is this a module of the standard library? Many libraries import its errors, for reasons of their own.
fn is_standard(py: Python<'_>, module: &str) -> bool {
    let names = py.import("sys").and_then(|sys| sys.getattr("stdlib_module_names"));
    names.and_then(|names| names.contains(module)).unwrap_or(true)
}

// ---------------------------------------------------------------------- what the program has told a framework

/// A framework looks for the function that the program wants to be called for an error. Returns the error if there is
/// one for its type, not only one for every `Exception`.
///
/// Frameworks keep these functions in a dictionary, by class. Some have another one around it, and some use
/// `(class, route)`. It is an argument, or an attribute that this `code` uses.
pub fn registered<'py>(
    code: &Bound<'py, PyAny>,
    args: &Bound<'py, PyAny>,
) -> PyResult<Option<Bound<'py, PyBaseException>>> {
    let mut error = None;
    let mut handlers = Vec::new();
    for arg in args.call_method0("values")?.try_iter()? {
        match arg?.cast_into::<PyBaseException>() {
            Ok(exc) => error = Some(exc),
            Err(other) => handlers.push(other.into_inner()),
        }
    }
    let Some(error) = error else { return Ok(None) };
    if let Ok(object) = args.get_item("self") {
        for name in code.getattr("co_names")?.try_iter()? {
            let name: String = name?.extract()?;
            handlers.extend(name.contains("handler").then(|| object.getattr(name).ok()).flatten());
        }
    }
    let types = types(&error.get_type());
    let found = handlers
        .iter()
        .any(|it| it.cast().is_ok_and(|it| has_one(it, &types, 2)));
    Ok(found.then_some(error))
}

fn has_one(handlers: &Bound<'_, PyDict>, types: &[Bound<'_, PyAny>], deeper: usize) -> bool {
    let is_type = |key: &Bound<'_, PyAny>| types.iter().any(|class| class.is(key));
    handlers.iter().any(|(key, handler)| {
        let is_for_it = is_type(&key)
            || key
                .cast::<PyTuple>()
                .is_ok_and(|key| key.iter().any(|part| is_type(&part)));
        match handler.cast::<PyDict>() {
            Ok(inner) => deeper > 0 && has_one(inner, types, deeper - 1),
            Err(_) => is_for_it && !handler.is_none(),
        }
    })
}
