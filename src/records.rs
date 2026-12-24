//! What a run recorded, as plain data without any Python objects: `monitor` fills it in, `judge`
//! turns it into a report. Records of several processes can be sent as JSON and merged.

use indexmap::IndexSet;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};

/// A line in a function. `file` is the name Python knows it by (`co_filename`).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Place {
    pub file: String,
    pub line: usize,
    pub function: String,
}

/// What stopped an error.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Stop {
    /// A handler: `except` or `finally`.
    Handler,
    /// The end of a `with` block.
    With,
    /// The end of its asyncio task. `caught` is the last line it passed there.
    Task,
    /// `gather(return_exceptions=True)`, which returned it as a result. `caught` is that call.
    Gather,
    /// The `exception()` of a future, which returned it. `caught` is that call.
    Asked,
    /// The `error_callback` of a `multiprocessing` pool. `caught` is that function.
    Callback,
}

impl Stop {
    /// Was it the code at `caught`? Otherwise that is only where the program was.
    pub fn is_handler(self) -> bool {
        matches!(self, Self::Handler | Self::With)
    }
}

/// Errors of one type, raised and caught at the same places, after which the run went on.
#[derive(Clone, Debug, Serialize, Deserialize)]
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
    pub tests: IndexSet<String>, // the tests that were running, under pytest
}

/// A named function that ran.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Ran {
    pub place: Place, // its first line
    pub calls: u64,
    pub seconds: f64, // in its outermost activations
}

/// Processes that the program started and this run did not watch.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Unwatched {
    pub what: String, // "worker process", "forked process", or a Python command
    pub count: u64,
    pub started: Place,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Records {
    pub caught: Vec<Caught>,
    pub ran: Vec<Ran>,
    pub files: BTreeSet<String>, // the user's files that ran code
    pub tests: BTreeSet<String>, // under pytest: the files of the tests that ran, as `normcase` writes them
    pub unwatched: Vec<Unwatched>,
}

impl Records {
    /// Add what another process recorded, or more of the same one: what happened at the same places
    /// counts together.
    pub fn merge(&mut self, more: Records) {
        let key = |c: &Caught| (c.exc_type.clone(), c.raised.clone(), c.stop, c.caught.clone());
        join(&mut self.caught, more.caught, key, |a, b| {
            a.count += b.count;
            a.logged |= b.logged;
            a.tests.extend(b.tests);
        });
        join(
            &mut self.ran,
            more.ran,
            |r| r.place.clone(),
            |a, b| {
                a.calls += b.calls;
                a.seconds += b.seconds;
            },
        );
        let key = |u: &Unwatched| (u.what.clone(), u.started.clone());
        join(&mut self.unwatched, more.unwatched, key, |a, b| a.count += b.count);
        self.files.extend(more.files);
        self.tests.extend(more.tests);
    }
}

/// Append `more` to `list`, but `add` an item to the one with the same key if there is one.
fn join<T, K: Eq + std::hash::Hash>(list: &mut Vec<T>, more: Vec<T>, key: impl Fn(&T) -> K, add: impl Fn(&mut T, T)) {
    let mut index: HashMap<K, usize> = list.iter().enumerate().map(|(i, item)| (key(item), i)).collect();
    for item in more {
        match index.get(&key(&item)) {
            Some(&i) => add(&mut list[i], item),
            None => {
                index.insert(key(&item), list.len());
                list.push(item);
            }
        }
    }
}
