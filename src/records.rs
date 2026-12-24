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

/// Errors of one type, raised and caught at the same places, after which the run went on.
#[derive(Clone, Debug)]
pub struct Caught {
    pub exc_type: String,
    pub bases: Vec<String>, // all classes of what was caught: this error, or what a library made of it
    pub message: String,    // of the first one
    pub count: u64,
    pub logged: bool, // was its traceback logged or printed (at least once)?
    pub raised: Place,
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

#[derive(Clone, Debug, Default)]
pub struct Records {
    pub caught: Vec<Caught>,
    pub ran: Vec<Ran>,
    pub files: BTreeSet<String>, // the user's files that ran code
}
