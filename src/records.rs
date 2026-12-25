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
    /// A handler that raised another error. That one showed what it came from, until it was raised again in the
    /// handler of a third one.
    Replaced,
    /// The end of its asyncio task. `caught` is the last line it passed there.
    Task,
    /// `gather(return_exceptions=True)`, which returned it as a result. `caught` is that call.
    Gather,
    /// The `exception()` of a future, which returned it. `caught` is that call.
    Asked,
    /// The `error_callback` of a `multiprocessing` pool. `caught` is that function.
    Callback,
    /// The end of its worker process, whose exit code the program looked at.
    ExitCode,
}

impl Stop {
    /// Was it the code at `caught`? Otherwise that is only where the program was.
    pub fn is_handler(self) -> bool {
        matches!(self, Self::Handler | Self::With | Self::Replaced)
    }
}

/// Errors of one type, raised and caught at the same places, after which the run went on.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Caught {
    pub exc_type: String,
    pub bases: Vec<String>, // all classes of what was caught: this error, or what a library made of it
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<Vec<String>>, // the same for the errors in a group, once for each class
    pub message: String,    // of the first one
    pub count: u64,
    pub logged: bool, // was its traceback logged or printed (at least once)?
    #[serde(default)]
    pub expected: bool, // did a library catch it that knows what to do with this type of error?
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

/// A process that the program started and that leaves its own records, under this id.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Started {
    pub id: String,
    pub process: Unwatched, // what it is if it leaves none
}

/// Errors that a worker process sent back as the result of a task, and that came to light in the
/// process that asked for it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Arrived {
    pub exc_type: String,
    pub raised: Place, // the names of these functions can lack the class
    pub caught: Place, // where the pool caught it in the worker; the line is another one
    pub count: u64,
}

/// What one process left behind for the one that reports.
pub struct Child {
    pub id: String,
    pub running: bool, // it hasn't ended yet
    pub records: Records,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Records {
    pub caught: Vec<Caught>,
    pub ran: Vec<Ran>,
    pub files: BTreeSet<String>, // the user's files that ran code
    pub tests: BTreeSet<String>, // under pytest: the files of the tests that ran, as `normcase` writes them
    pub unwatched: Vec<Unwatched>,
    pub started: Vec<Started>,
    pub checked: BTreeSet<String>, // ids of the processes whose exit code the program looked at
    pub arrived: Vec<Arrived>,
    pub processes: usize, // how many other processes are included
    pub done: bool,       // is this all, or could the process go on?
}

impl Records {
    /// Add what another process recorded, or more of the same one: what happened at the same places
    /// counts together.
    pub fn merge(&mut self, more: Records) {
        let key = |c: &Caught| {
            let what = (c.exc_type.clone(), c.members.clone());
            (what, c.raised.clone(), c.stop, c.caught.clone())
        };
        join(&mut self.caught, more.caught, key, |a, b| {
            a.count += b.count;
            a.logged |= b.logged;
            a.expected |= b.expected;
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
        self.started.extend(more.started);
        self.checked.extend(more.checked);
        self.arrived.extend(more.arrived);
        self.processes += more.processes;
    }

    /// All places in these records.
    pub fn places(&mut self) -> impl Iterator<Item = &mut Place> {
        let caught = self.caught.iter_mut().flat_map(|c| [&mut c.raised, &mut c.caught]);
        let arrived = self.arrived.iter_mut().flat_map(|a| [&mut a.raised, &mut a.caught]);
        let started = self.started.iter_mut().map(|s| &mut s.process.started);
        caught
            .chain(arrived)
            .chain(started)
            .chain(self.ran.iter_mut().map(|r| &mut r.place))
            .chain(self.unwatched.iter_mut().map(|u| &mut u.started))
    }

    /// Add what the processes left behind that this one and its children started.
    pub fn add_children(&mut self, children: Vec<Child>) {
        let mut all = Records::default();
        let mut heard = HashMap::new();
        let checked: BTreeSet<String> = (children.iter().flat_map(|child| &child.records.checked))
            .chain(&self.checked)
            .cloned()
            .collect();
        for Child {
            id,
            running,
            mut records,
        } in children
        {
            for c in records.caught.iter_mut().filter(|c| c.caught.ends_process()) {
                if checked.contains(&id) {
                    c.stop = Stop::ExitCode;
                }
            }
            records.processes += 1;
            all.merge(records);
            heard.insert(id, running);
        }
        all.started.append(&mut self.started);
        all.arrived.append(&mut self.arrived);
        all.name_silent(&heard);
        let names = all.names();
        all.deliver();
        self.merge(all);
        self.rename(&names);
    }

    /// The processes that left nothing weren't watched. But a pool can stop workers before they have
    /// begun: when others of their kind were watched, so would these have been.
    fn name_silent(&mut self, heard: &HashMap<String, bool>) {
        let started = std::mem::take(&mut self.started);
        let known: Vec<String> = (started.iter())
            .filter(|s| heard.contains_key(&s.id))
            .map(|s| s.process.what.clone())
            .collect();
        let mut unwatched = Vec::new();
        for Started { id, mut process } in started {
            match heard.get(&id) {
                Some(true) => process.what += STILL_RUNNING,
                Some(false) => continue,
                None if known.contains(&process.what) => continue,
                None => {}
            }
            unwatched.push(process);
        }
        self.merge(Records {
            unwatched,
            ..Records::default()
        });
    }

    /// An error that a pool's worker sent back isn't lost if it came to light where it went.
    fn deliver(&mut self) {
        for arrived in std::mem::take(&mut self.arrived) {
            let mut left = arrived.count;
            for c in self.caught.iter_mut() {
                if c.exc_type == arrived.exc_type
                    && c.raised.same_line(&arrived.raised)
                    && c.caught.same_function(&arrived.caught)
                {
                    let these = left.min(c.count);
                    c.count -= these;
                    left -= these;
                }
            }
        }
        self.caught.retain(|c| c.count > 0);
    }

    /// The full names of the functions in which errors were raised, by file and line.
    fn names(&self) -> HashMap<(String, usize), String> {
        let named = self.caught.iter().map(|c| &c.raised);
        named.map(|p| ((p.file.clone(), p.line), p.function.clone())).collect()
    }

    /// Give the errors that arrived from other processes the full names of their functions.
    fn rename(&mut self, names: &HashMap<(String, usize), String>) {
        let mut caught = std::mem::take(&mut self.caught);
        for raised in caught.iter_mut().map(|c| &mut c.raised) {
            if let Some(name) = names.get(&(raised.file.clone(), raised.line)) {
                raised.function.clone_from(name);
            }
        }
        self.merge(Records {
            caught,
            ..Records::default()
        });
    }
}

/// Ends `Unwatched::what` for a process that was watched, but went on when the program ended.
pub const STILL_RUNNING: &str = ", still running";

impl Place {
    fn same_line(&self, other: &Place) -> bool {
        self.line == other.line && self.file == other.file
    }

    fn same_function(&self, other: &Place) -> bool {
        let name = |p: &Place| p.function.rsplit('.').next().map(str::to_owned);
        self.file == other.file && name(self) == name(other)
    }

    /// Is this where a pool catches the errors of its tasks, to keep them as their results?
    pub fn is_pool(&self) -> bool {
        let file = self.file.replace('\\', "/");
        match self.function.as_str() {
            "_process_worker" => true, // of concurrent.futures, and of loky
            "_WorkItem.run" => file.ends_with("/concurrent/futures/thread.py"),
            "worker" => file.ends_with("/pool.py"), // of multiprocessing, and its copies
            // anyio runs these for other threads, for example each request of Starlette's `TestClient`
            "BlockingPortal._call_func" => file.ends_with("/anyio/from_thread.py"),
            _ => false,
        }
    }

    /// Is this where an error ends a `multiprocessing` process?
    pub fn ends_process(&self) -> bool {
        self.function == "BaseProcess._bootstrap"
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
