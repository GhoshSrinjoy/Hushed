//! What a run recorded, as plain data without any Python objects: `monitor` fills it in, `judge`
//! turns it into a report.

use std::collections::BTreeSet;

/// A line in a function. `file` is the name Python knows it by (`co_filename`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Place {
    pub file: String,
    pub line: usize,
    pub function: String,
}

/// What stopped an error.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Stop {
    /// A handler: `except`, `finally`, or the end of a `with` block.
    Handler,
    /// The end of its asyncio task. `caught` is the last line it passed there.
    Task,
    /// `gather(return_exceptions=True)`, which returned it as a result. `caught` is that call.
    Gather,
}

/// Errors of one type, raised and caught at the same places, after which the run went on.
#[derive(Clone, Debug)]
pub struct Caught {
    pub exc_type: String,
    pub bases: Vec<String>, // all classes of what was caught: this error, or what a library made of it
    pub message: String,    // of the first one
    pub count: u64,
    pub logged: bool, // was its traceback logged or printed (at least once)?
    pub raised: Place,
    pub stop: Stop,
    pub caught: Place,
    pub source: Option<String>, // the file to read the handler's source from, when there is one
}

/// A named function that ran.
#[derive(Clone, Debug)]
pub struct Ran {
    pub place: Place, // its first line
    pub calls: u64,
    pub seconds: f64, // in its outermost activations
}

/// Processes that the program started and this run did not watch.
#[derive(Clone, Debug)]
pub struct Unwatched {
    pub what: String, // "worker process", "forked process", or a Python command
    pub count: u64,
    pub started: Place,
}

#[derive(Clone, Debug, Default)]
pub struct Records {
    pub caught: Vec<Caught>,
    pub ran: Vec<Ran>,
    pub files: BTreeSet<String>, // the user's files that ran code
    pub unwatched: Vec<Unwatched>,
}
