//! The sys.monitoring callbacks that run on every call, return and exception of the watched script.
//!
//! No reference to any exception is kept (only its address while it is in flight), so frames,
//! open files and locals are freed exactly when they would be without the tool. Python code
//! (`str(exc)`) is only ever called without holding the state lock, because running Python
//! code may switch threads.

mod groups;
pub mod workers;

use crate::children;
use crate::expected::{self, Modules};
use crate::hooks::{self, Hook};
use crate::paths::{self, Roots};
use crate::records::{Arrived, Caught, Place, Ran, Records, Started, Stop, Unwatched};
use groups::{addresses_in, is_group, is_made_by_python, led_to, members, MadeOf, Member};
use indexmap::IndexSet;
use pyo3::exceptions::{
    PyBaseException, PyBaseExceptionGroup, PyGeneratorExit, PyStopAsyncIteration, PyStopIteration, PySystemExit,
};
use pyo3::ffi;
use pyo3::intern;
use pyo3::prelude::*;
use pyo3::types::{PyTuple, PyType, PyWeakrefReference};
use rustc_hash::{FxHashMap, FxHashSet};
use std::cell::Cell;
use std::collections::hash_map::Entry;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;
use workers::{Diary, Folder, When};

const MAX_PENDING: usize = 10_000;

type Exception<'py> = Bound<'py, PyBaseException>;
/// Address of a Python object that `State` keeps alive, so the address stays unique.
type Key = usize;
/// A place in a code object: the code and the offset of an instruction. Or, with `ELSEWHERE` for the
/// offset, one in another process: its number in `State::elsewhere`.
type At = (Key, u32);
const ELSEWHERE: u32 = u32::MAX;
/// (exception class, where it was raised, what stopped it and where, the class that was caught there, and for a
/// group the number of its members' classes)
type SwallowKey = (Key, At, Stop, At, Key, usize);
/// What a child process writes down at once: that, if it was logged, if it was expected, and in which test it was.
type News = (SwallowKey, bool, bool, Option<Arc<str>>);
/// In `co_flags`: a function, and one that is an `async def`.
const CO_OPTIMIZED: u32 = 0x1;
const CO_COROUTINE: u32 = 0x80;

static NEXT_THREAD: AtomicU64 = AtomicU64::new(1);
thread_local! {
    static THREAD: Cell<u64> = const { Cell::new(0) };
}

/// A small id for the current OS thread (Python threads are OS threads).
fn thread_key() -> u64 {
    THREAD.with(|t| {
        if t.get() == 0 {
            t.set(NEXT_THREAD.fetch_add(1, Ordering::Relaxed));
        }
        t.get()
    })
}

/// Exceptions with the same class, raise point and catch point, after which the run went on.
struct Settled {
    exc_type: Py<PyAny>,
    raised: Spot,
    stop: Stop,
    caught: Spot,
    caught_type: Py<PyAny>,
    members: Vec<Py<PyAny>>, // the classes of the exceptions in a group
    tally: Tally,
}

impl Settled {
    /// Is this true for all the errors that its handler got: this one or those in this group, and what a library
    /// made of it?
    fn all<'py>(&self, py: Python<'py>, is_true: impl Fn(&Bound<'py, PyAny>) -> bool) -> bool {
        let is_group = |class: &Bound<'py, PyAny>| {
            let class = class.cast::<PyType>();
            class.is_ok_and(|class| class.is_subclass_of::<PyBaseExceptionGroup>().unwrap_or(false))
        };
        let classes = self.members.iter().chain([&self.exc_type, &self.caught_type]);
        let mut errors = classes
            .map(|class| class.bind(py))
            .filter(|class| !is_group(class))
            .peekable();
        errors.peek().is_some() && errors.all(is_true)
    }
}

/// The place an `At` stands for.
enum Spot {
    Here(Py<PyAny>, u32),
    Elsewhere(Place),
}

#[derive(Clone)]
struct Tally {
    first: u64, // when it was first raised
    count: u64,
    message: String, // of the first one
    logged: bool,
    expected: bool,
    tests: FxHashMap<Arc<str>, u64>, // -> when it was first raised there
}

/// What a code object is to hushed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Mine,
    Library,
    Hook(Hook),
}

/// A code object that has run or raised something.
struct Code {
    object: Py<PyAny>,
    kind: Kind,
    coroutine: bool, // is it an `async def`?
    calls: u64,
    spent: f64,               // seconds, with the calls it makes
    running: Vec<(u64, u32)>, // the threads that are in it now, and how many times each
}

/// Where an exception that is being followed has got to.
#[derive(Clone, Copy)]
enum Fate {
    Flying(Flight), // on its way up
    /// In a handler, as itself or as the error a library made of it. `expected`: the program registered a function
    /// for its type there. Or `replaced`: that handler raised another exception, which has lost this one since then.
    Caught {
        at: At,
        as_type: Key,
        expected: bool,
        replaced: bool,
    },
    Carried,            // inside another exception, which took it out of its handler
    Returned(Stop, At), // the program got it as a value: how, and where
}

/// The last line an exception passed on its way up. When that is in a coroutine and nothing catches
/// the exception after that, it ended the coroutine's asyncio task.
#[derive(Clone, Copy)]
struct Flight {
    at: At,
    coroutine: bool,
}

/// An exception being followed: its address, class and code objects, never the exception.
struct Pending {
    exc_type: Key,
    origin: Key,   // code of the innermost traceback frame: tells reused addresses apart
    newest: usize, // address of its newest traceback entry: the next one refers to it
    oldest: usize, // of a group: the address of the entry where it was raised
    moved: u64,    // the seq that came last when it got that one
    sent: Option<Py<PyWeakrefReference>>, // for one from another process, its traceback there tells them apart
    raised: At,
    mine: bool, // has it been in the user's code? Not (yet) if a library made it from one that has
    flight: Flight,
    fate: Fate,
    caught: Option<(At, Key)>,      // the last handler that it was in, and as what
    taken_by: Option<(usize, u64)>, // what took it out of there: address and seq
    context: usize,                 // the address of its `__context__`, when `behind` was read
    hides_context: bool,            // did the program want that?
    behind: Vec<(usize, u64)>,      // the followed exceptions that led to it: address and seq
    within: Vec<(usize, u64)>,      // those in whose handlers its own handler started
    made_of: MadeOf,                // of a group
    members: Vec<Member>,           // those that it still has: a part of it can have taken them along
    classes: usize,                 // the number of their classes: the index in `State::classes` + 1, or 0
    family: u64,                    // the seq of the group that this one is a part of, or its own
    message: Option<String>,
    test: Option<Arc<str>>, // the test it was raised in
    logged: bool,           // has something printed or logged its traceback?
    muted: bool,            // if that happens from now on, it's not because the program took care of it
    seq: u64,
}

impl Pending {
    fn is_group(&self) -> bool {
        !self.made_of.is_empty()
    }

    fn is_expected(&self) -> bool {
        matches!(self.fate, Fate::Caught { expected: true, .. })
    }

    /// What becomes of the exceptions that led to this one: they are inside it, but one that the
    /// user's code never saw doesn't count. Then they are where it is.
    fn hands_on(&self) -> Fate {
        match self.fate {
            Fate::Caught { .. } | Fate::Flying(_) if !self.mine => self.fate,
            _ => Fate::Carried,
        }
    }

    /// What the report has to say about it, if anything: where it has ended up so far.
    fn outcome(&self) -> Option<SwallowKey> {
        let (stop, at, as_type) = match self.fate {
            _ if !self.mine || (self.is_group() && self.members.is_empty()) => return None,
            Fate::Caught {
                at,
                as_type,
                replaced: false,
                ..
            } => (Stop::Handler, at, as_type),
            Fate::Caught { at, as_type, .. } => (Stop::Replaced, at, as_type),
            Fate::Flying(Flight { at, coroutine: true }) => (Stop::Task, at, self.exc_type),
            Fate::Returned(how, at) => (how, at, self.exc_type),
            _ => return None,
        };
        Some((self.exc_type, self.raised, stop, at, as_type, self.classes))
    }

    fn count_in(&self, settled: &mut FxHashMap<SwallowKey, Tally>) {
        if let Some(key) = self.outcome() {
            self.count_as(key, self.logged, settled);
        }
    }

    fn count_as(&self, key: SwallowKey, logged: bool, settled: &mut FxHashMap<SwallowKey, Tally>) {
        let tally = settled.entry(key).or_insert_with(|| Tally {
            first: u64::MAX,
            count: 0,
            message: String::new(),
            logged: false,
            expected: false,
            tests: FxHashMap::default(),
        });
        tally.count += 1;
        tally.logged |= logged;
        tally.expected |= self.is_expected();
        if self.seq < tally.first {
            tally.first = self.seq; // they are counted in any order
            tally.message = self.message.clone().unwrap_or_default();
        }
        if let Some(test) = &self.test {
            let first = tally.tests.entry(test.clone()).or_insert(self.seq);
            *first = self.seq.min(*first);
        }
    }
}

#[derive(Default)]
struct State {
    codes: FxHashMap<Key, Code>,
    paths: FxHashMap<Key, String>, // the user's code that has a relative `co_filename` -> its path
    kept: FxHashMap<Key, Py<PyAny>>, // other objects referred to by address
    starts: FxHashMap<u64, Vec<Instant>>, // thread -> when each of the functions it is in was called or resumed
    pending: FxHashMap<usize, Pending>,
    settled: FxHashMap<SwallowKey, Tally>,
    gathers: FxHashMap<usize, At>, // address of the future `gather()` returned -> where it was called
    asked: FxHashMap<u64, (usize, At)>, // thread -> the future whose `exception()` it called last, and where
    unwatched: FxHashMap<(String, At), u64>, // processes: what and where started -> how many
    started: Vec<(String, &'static str, At)>, // processes that leave their own records: id, what, where started
    checked: FxHashSet<String>,    // ids of those whose exit code the program looked at
    elsewhere: IndexSet<Place>,    // lines in other processes, where errors from there were raised
    classes: IndexSet<Vec<Key>>,   // the classes of the members of groups
    arrived: FxHashMap<(Key, At, At), u64>, // errors from other processes: class, raised, caught there -> how many
    forking: FxHashMap<u64, (String, bool)>, // thread -> the id of the child it forks, and if that has to report
    news: FxHashSet<News>,         // in a child process: what it wrote down
    changed: bool,                 // has anything happened since it wrote down its records?
    due: Option<Instant>,          // when it may do so again
    seq: u64,
    test: Option<Arc<str>>,           // the test that is running, under pytest
    test_seen: Option<Instant>,       // when a child process last looked which one that is
    exit: Option<(usize, Py<PyAny>)>, // a SystemExit on its way out: its address and its code
}

impl State {
    /// This thread enters a function: `calls` it, or resumes it. Returns if that is its first call, or
    /// None if this isn't known to be the user's code.
    fn enter(&mut self, code: Key, calls: bool) -> Option<bool> {
        let code = self.codes.get_mut(&code).filter(|code| code.kind == Kind::Mine)?;
        self.changed = true;
        let thread = thread_key();
        match code.running.iter_mut().find(|(t, _)| *t == thread) {
            Some((_, times)) => *times += 1,
            None => code.running.push((thread, 1)),
        }
        code.calls += u64::from(calls);
        let first = calls && code.calls == 1;
        self.starts.entry(thread).or_default().push(Instant::now());
        Some(first)
    }

    /// This thread leaves it. Returns if it is time to write down the records of a child process, or
    /// None if this isn't known to be the user's code.
    fn leave(&mut self, code: Key) -> Option<bool> {
        let now = Instant::now();
        let code = self.codes.get_mut(&code).filter(|code| code.kind == Kind::Mine)?;
        let due = Some(self.due.is_some_and(|due| now >= due));
        let thread = thread_key();
        let Some(i) = code.running.iter().position(|(t, _)| *t == thread) else {
            return due; // it was running before hushed was
        };
        let started = self.starts.get_mut(&thread).and_then(Vec::pop);
        code.running[i].1 -= 1;
        if code.running[i].1 == 0 {
            code.running.swap_remove(i);
            code.spent += started.map_or(0.0, |started| now.duration_since(started).as_secs_f64());
        }
        due
    }

    fn keep(&mut self, obj: &Bound<'_, PyAny>) -> Key {
        let key = address(obj);
        if !self.codes.contains_key(&key) {
            self.kept.entry(key).or_insert_with(|| obj.clone().unbind());
        }
        key
    }

    fn follow(&mut self, key: usize, new: Pending) {
        self.seq += 1;
        let seq = self.seq;
        let family = if new.family == 0 { seq } else { new.family };
        self.pending.insert(
            key,
            Pending {
                seq,
                family,
                moved: seq,
                ..new
            },
        );
        if self.pending.len() > MAX_PENDING {
            let mut oldest: Vec<(u64, usize)> = self.pending.iter().map(|(k, p)| (p.seq, *k)).collect();
            oldest.sort_unstable();
            for (_, k) in oldest.into_iter().take(MAX_PENDING / 2) {
                if let Some(p) = self.pending.remove(&k) {
                    p.count_in(&mut self.settled);
                }
            }
        }
    }

    /// The exception that had this address is gone.
    fn settle(&mut self, key: usize) {
        match self.pending.remove(&key) {
            Some(p) if p.is_group() => self.settle_group(p),
            Some(p) => p.count_in(&mut self.settled),
            None => {}
        }
    }

    /// `behind` led to this one now, not what did so before. If it had taken one of those out of its handler,
    /// that one is lost again: no traceback shows it any more.
    fn set_behind(&mut self, this: (usize, u64), behind: Vec<(usize, u64)>) {
        let same = |p: &&mut Pending| p.seq == this.1;
        let Some(p) = self.pending.get_mut(&this.0).filter(same) else {
            return;
        };
        let before = std::mem::replace(&mut p.behind, behind);
        if p.hides_context {
            return;
        }
        let mut shown = FxHashSet::default();
        let mut todo = vec![this];
        while let Some((k, seq)) = todo.pop() {
            if let Some(p) = self.pending.get(&k).filter(|p| p.seq == seq && shown.insert((k, seq))) {
                todo.extend(&p.behind);
            }
        }
        for (k, seq) in before.into_iter().filter(|one| !shown.contains(one)) {
            let Some(p) = self.pending.get_mut(&k).filter(|p| p.seq == seq) else {
                continue;
            };
            let was_caught = matches!(p.fate, Fate::Caught { .. });
            let is_lost = p.taken_by.map_or(was_caught, |by| by == this);
            if let Some((at, as_type)) = p.caught.filter(|_| is_lost) {
                p.taken_by = None;
                p.fate = Fate::Caught {
                    at,
                    as_type,
                    expected: false,
                    replaced: true,
                };
            }
        }
    }

    fn object(&self, py: Python<'_>, key: Key) -> Py<PyAny> {
        match (self.codes.get(&key), self.kept.get(&key)) {
            (Some(Code { object, .. }), _) | (None, Some(object)) => object.clone_ref(py),
            (None, None) => py.None(),
        }
    }

    /// The report shows the message of the first of several exceptions that ended up in the same way.
    /// Can that be this one? Then it's time to read it, unless that has been done.
    fn needs_message(&self, key: usize) -> bool {
        let Some(p) = self.pending.get(&key).filter(|p| p.message.is_none()) else {
            return false;
        };
        let earlier = |outcome| self.settled.get(&outcome).is_some_and(|tally| tally.first < p.seq);
        p.outcome().is_some_and(|outcome| !earlier(outcome))
    }

    fn spot(&self, py: Python<'_>, (key, offset): At) -> Spot {
        match self.elsewhere.get_index(key).filter(|_| offset == ELSEWHERE) {
            Some(place) => Spot::Elsewhere(place.clone()),
            None => Spot::Here(self.object(py, key), offset),
        }
    }
}

fn address<T>(object: &Bound<'_, T>) -> usize {
    object.as_ptr() as usize
}

// These run whenever an exception is raised or handled, in any library too. Asking for the attributes by
// their names would take several times as long.

fn traceback<'py>(exc: &Exception<'py>) -> Option<Bound<'py, PyAny>> {
    // SAFETY: takes an exception, and returns a new reference or null
    unsafe { Bound::from_owned_ptr_or_opt(exc.py(), ffi::PyException_GetTraceback(exc.as_ptr())) }
}

fn context<'py>(exc: &Exception<'py>) -> Option<Exception<'py>> {
    // SAFETY: takes an exception, and returns a new reference or null
    let context = unsafe { Bound::from_owned_ptr_or_opt(exc.py(), ffi::PyException_GetContext(exc.as_ptr())) };
    context?.cast_into().ok()
}

fn cause<'py>(exc: &Exception<'py>) -> Option<Exception<'py>> {
    // SAFETY: takes an exception, and returns a new reference or null
    let cause = unsafe { Bound::from_owned_ptr_or_opt(exc.py(), ffi::PyException_GetCause(exc.as_ptr())) };
    cause?.cast_into().ok()
}

/// `raise e from None`, or from another one than its context: the traceback of `e` doesn't show the context.
fn hides_context(exc: &Exception<'_>) -> bool {
    let is_context = |cause: Exception<'_>| context(exc).is_some_and(|context| context.is(&cause));
    let suppressed = exc.getattr(intern!(exc.py(), "__suppress_context__"));
    suppressed.is_ok_and(|value| value.is_truthy().unwrap_or(false)) && !cause(exc).is_some_and(is_context)
}

/// The exception whose handler is running now: `sys.exception()`.
fn handled(py: Python<'_>) -> Option<Bound<'_, PyAny>> {
    // SAFETY: returns a new reference or null
    unsafe { Bound::from_owned_ptr_or_opt(py, ffi::PyErr_GetHandledException()) }
}

fn is_handled(exc: &Exception<'_>) -> bool {
    handled(exc.py()).is_some_and(|handled| handled.is(exc))
}

/// Exceptions that say how an iterator or a generator ended, not that something went wrong.
fn is_control_flow(exc: &Exception<'_>) -> bool {
    exc.is_instance_of::<PyStopIteration>()
        || exc.is_instance_of::<PyStopAsyncIteration>()
        || exc.is_instance_of::<PyGeneratorExit>()
}

/// The entry of a traceback after this one, for the function that was called there.
fn next_entry<'py>(tb: &Bound<'py, PyAny>) -> Option<Bound<'py, PyAny>> {
    let next = tb.getattr(intern!(tb.py(), "tb_next")).ok();
    next.filter(|next| !next.is_none())
}

/// The entry for the function that raised it.
fn oldest_entry<'py>(tb: &Bound<'py, PyAny>) -> Bound<'py, PyAny> {
    let mut tb = tb.clone();
    while let Some(next) = next_entry(&tb) {
        tb = next;
    }
    tb
}

fn innermost_code<'py>(tb: &Bound<'py, PyAny>) -> Option<Bound<'py, PyAny>> {
    let frame = oldest_entry(tb).getattr(intern!(tb.py(), "tb_frame")).ok()?;
    frame.getattr(intern!(tb.py(), "f_code")).ok()
}

/// This code object and all those in it.
fn with_nested<'py>(code: &Bound<'py, PyAny>) -> Vec<Bound<'py, PyAny>> {
    let mut found = vec![code.clone()];
    let mut next = 0;
    while let Some(code) = found.get(next).cloned() {
        let constants = code.getattr(intern!(code.py(), "co_consts"));
        let constants = constants.and_then(|c| c.try_iter()).into_iter().flatten().flatten();
        found.extend(constants.filter(|c| c.get_type().is(code.get_type())));
        next += 1;
    }
    found
}

fn has_flag(code: &Bound<'_, PyAny>, flag: u32) -> bool {
    code.getattr(intern!(code.py(), "co_flags"))
        .and_then(|flags| flags.extract::<u32>())
        .is_ok_and(|flags| flags & flag != 0)
}

/// `str(exc)` on one line, at most 160 characters.
pub fn message(exc: &Bound<'_, PyAny>) -> String {
    let Ok(text) = exc.str() else {
        return "<unprintable>".into();
    };
    let text = text.to_string_lossy().split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= 160 {
        text
    } else {
        text.chars().take(157).chain("...".chars()).collect()
    }
}

#[pyclass(frozen, module = "hushed._native")]
pub struct Monitor {
    pub tool: u8, // the id sys.monitoring knows it by
    roots: Roots,
    timing: bool,
    watching: AtomicBool,
    disable: Py<PyAny>,
    state: Mutex<State>,
    has_tests: AtomicBool,       // does pytest say which test is running?
    folder: Mutex<Folder>,       // where the processes of this run leave their records
    is_child: AtomicBool,        // is this one of them, and not the one that reports?
    diary: Mutex<Option<Diary>>, // then these are its own records. Python code can run while it's locked: only try to
}

impl Monitor {
    pub fn new(tool: u8, roots: Roots, timing: bool, disable: Py<PyAny>) -> Self {
        Monitor {
            tool,
            roots,
            timing,
            watching: AtomicBool::new(true),
            disable,
            state: Mutex::default(),
            has_tests: AtomicBool::new(false),
            folder: Mutex::default(),
            is_child: AtomicBool::new(false),
            diary: Mutex::default(),
        }
    }

    /// Switch off all events.
    pub fn stop(&self, py: Python<'_>) {
        self.watching.store(false, Ordering::Relaxed);
        let _ = py
            .import("sys")
            .and_then(|sys| sys.getattr("monitoring")?.call_method1("set_events", (self.tool, 0)));
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// What this code object is to hushed, and is it an `async def`?
    fn look_up(&self, code: &Bound<'_, PyAny>, remember: impl Fn(Kind) -> bool) -> (Kind, bool) {
        let key = address(code);
        if let Some(code) = self.state().codes.get(&key) {
            return (code.kind, code.coroutine);
        }
        let file = code.getattr(intern!(code.py(), "co_filename"));
        let file: String = file.and_then(|f| f.extract()).unwrap_or_default();
        let is_mine = if paths::is_relative(&file) {
            self.find_file(code, &file)
        } else {
            self.roots.is_mine(&file)
        };
        let kind = if is_mine {
            Kind::Mine
        } else {
            hooks::find(code).map_or(Kind::Library, Kind::Hook)
        };
        let coroutine = has_flag(code, CO_COROUTINE);
        if remember(kind) {
            self.state().codes.entry(key).or_insert_with(|| Code {
                object: code.clone().unbind(),
                kind,
                coroutine,
                calls: 0,
                spent: 0.0,
                running: Vec::new(),
            });
        }
        (kind, coroutine)
    }

    /// Is this code in a file of the user's? The program named it relative to the folder that it was in when this
    /// code was new. It can go to another one before it calls the functions in there, so find them all now.
    fn find_file(&self, code: &Bound<'_, PyAny>, file: &str) -> bool {
        if self.state().paths.contains_key(&address(code)) {
            return true;
        }
        let Some(path) = paths::find(file).filter(|path| self.roots.is_mine(path)) else {
            return false;
        };
        let codes = with_nested(code);
        let paths = codes.iter().map(|code| (address(code), path.clone()));
        self.state().paths.extend(paths);
        true
    }

    fn is_mine(&self, code: &Bound<'_, PyAny>) -> bool {
        self.look_up(code, |_| true).0 == Kind::Mine
    }

    /// Where an exception event happens.
    fn here(&self, code: &Bound<'_, PyAny>, offset: u32) -> (Kind, Flight) {
        let (kind, coroutine) = self.look_up(code, |_| true);
        let at = (address(code), offset);
        (kind, Flight { at, coroutine })
    }

    /// For events that are switched off in library code: they come only once from there, so its
    /// code objects don't have to be remembered, which would keep them alive.
    fn kind_once(&self, code: &Bound<'_, PyAny>) -> Kind {
        self.look_up(code, |kind| kind != Kind::Library).0
    }

    /// Remember the code of a SystemExit being raised; `exit_code` returns it if nothing catches it.
    fn exiting(&self, exc: &Exception<'_>) {
        if exc.is_instance_of::<PySystemExit>() {
            let code = exc
                .getattr(intern!(exc.py(), "code"))
                .map_or_else(|_| exc.py().None(), Bound::unbind);
            self.state().exit = Some((address(exc), code));
        }
    }

    pub fn roots(&self) -> &Roots {
        &self.roots
    }

    /// The test that runs from now on, or None when none does.
    pub fn set_test(&self, name: Option<String>) {
        self.has_tests.store(true, Ordering::Relaxed);
        self.state().test = name.map(Arc::from);
        self.tell_test();
    }

    /// The code of the SystemExit that ended the program, if one did.
    pub fn exit_code(&self, py: Python<'_>) -> Option<Py<PyAny>> {
        self.state().exit.as_ref().map(|(_, code)| code.clone_ref(py))
    }

    /// Is this exception being followed? Then these are its address and its number. For `gather` see
    /// `find_group`: something happens to this exception now.
    ///
    /// Another one can have had the address before. Raising an exception replaces that one. But one that was
    /// only made, as the cause of another one or for a group, was never raised, and has no traceback.
    fn find(&self, exc: &Exception<'_>, gather: bool) -> Option<(usize, u64)> {
        let (key, tb) = (address(exc), traceback(exc));
        let group = is_group(exc);
        if group {
            let found = self.find_group(exc, tb.as_ref(), gather);
            if found.is_some() {
                return found;
            }
        }
        let (seq, exc_type, text) = {
            let st = self.state();
            let p = st.pending.get(&key)?;
            (p.seq, p.exc_type, p.message.clone())
        };
        // the program can have dropped the traceback of one that was raised
        let looks_like_it = || {
            exc_type == address(&exc.get_type())
                && !is_made_by_python(exc)
                && text.is_some_and(|text| text == message(exc))
        };
        let same = tb.is_some() && !group || self.is_followed(exc).unwrap_or_else(looks_like_it);
        same.then_some((key, seq))
    }

    /// The exceptions being followed that led to this one.
    fn behind(&self, exc: &Exception<'_>) -> Vec<(usize, u64)> {
        let mut found = Vec::new();
        let mut todo = led_to(exc);
        let mut seen = FxHashSet::default(); // they can go round in circles
        while let Some(exc) = todo.pop() {
            match self.find(&exc, false) {
                Some(this) if found.contains(&this) => {}
                Some(this) => found.push(this),
                // nobody has seen it being raised, and looked what led to it
                None if (is_group(&exc) || traceback(&exc).is_none()) && seen.insert(address(&exc)) => {
                    todo.extend(led_to(&exc));
                }
                None => {}
            }
        }
        found
    }

    /// This exception, if it is being followed, or else those that led to it.
    fn followed(&self, exc: &Exception<'_>) -> Vec<(usize, u64)> {
        let this = self.find(exc, false);
        this.map_or_else(|| self.behind(exc), |this| vec![this])
    }

    /// Is this the exception that is being followed at this address, on its way up or raised again?
    /// If it isn't, that one is gone, and this one got its address.
    fn goes_on(&self, exc: &Exception<'_>, is_group: bool) -> bool {
        let key = address(exc);
        let is_part = is_group && {
            let before = traceback(exc).as_ref().and_then(next_entry);
            self.find_group(exc, before.as_ref(), true).is_some()
        };
        let look = |p: &Pending| (p.origin, p.newest, matches!(p.fate, Fate::Flying(_)), p.sent.is_some());
        let Some((origin, newest, flying, was_sent)) = self.state().pending.get(&key).map(look) else {
            return false;
        };
        let tb = traceback(exc);
        let next = tb.as_ref().and_then(next_entry);
        // Every function that an exception passes adds an entry to its traceback. It has none yet when Python
        // made and raised it, or when the function hadn't really started: `(x for x in 5)` since Python 3.15.
        let has_grown = next.as_ref().map_or(0, address) == newest;
        let innermost = || tb.as_ref().and_then(innermost_code);
        let mut is_new = newest == 0;
        let same = if is_part || (is_group && is_made_by_python(exc)) {
            is_part // nobody sees when Python makes a group for a handler
        } else if is_handled(exc) {
            is_new |= !has_grown; // `raise e.with_traceback(None)`, in the handler that has it
            true
        } else if was_sent {
            (flying && has_grown) || self.is_followed(exc) == Some(true)
        } else {
            let same_origin = || innermost().is_some_and(|code| address(&code) == origin);
            (flying && has_grown) || (next.is_some() && same_origin())
        };
        let new_origin = is_new.then(innermost).flatten();
        let oldest = tb
            .as_ref()
            .filter(|_| is_group)
            .map_or(0, |tb| address(&oldest_entry(tb)));
        let mut st = self.state();
        if !same {
            st.settle(key);
            return false;
        }
        let new_origin = new_origin.map(|code| st.keep(&code));
        st.seq += 1;
        let now = st.seq;
        if let Some(p) = st.pending.get_mut(&key) {
            (p.newest, p.oldest, p.moved) = (tb.as_ref().map_or(0, address), oldest, now);
            p.origin = new_origin.unwrap_or(p.origin);
        }
        true
    }

    /// Remember the message of this exception, if it is being followed. Reading it can run code of the
    /// program, which can take long, so do this only for one that the report may need.
    fn read_message(&self, exc: &Bound<'_, PyAny>) {
        let key = address(exc);
        let unread = self.state().pending.get(&key).is_some_and(|p| p.message.is_none());
        if unread {
            let text = message(exc);
            if let Some(p) = self.state().pending.get_mut(&key) {
                p.message.get_or_insert(text);
            }
        }
    }

    /// Start following an exception if it is in the user's code, if it comes from their code in
    /// another process, or if a library made it from one that is being followed (`raise
    /// PluginError(...) from e`). Returns if any led to this one.
    fn start_following(&self, (kind, flight): (Kind, Flight), exc: &Exception<'_>, is_group: bool) -> bool {
        let sent = self.sent(exc);
        let mine = sent.is_some() || kind == Kind::Mine;
        let nothing_else = self.state().pending.is_empty();
        let behind = if nothing_else { Vec::new() } else { self.behind(exc) };
        if (!mine && behind.is_empty()) || is_control_flow(exc) {
            return false;
        }
        if !mine {
            // from now on, they are where this one is
            let followed = |exc: &Exception<'_>| behind.iter().any(|(key, _)| *key == address(exc));
            led_to(exc)
                .iter()
                .filter(|exc| followed(exc))
                .for_each(|exc| self.read_message(exc));
        }
        let tb = traceback(exc);
        let origin = tb
            .as_ref()
            .filter(|tb| next_entry(tb).is_some())
            .and_then(innermost_code);
        let exc_type = exc.get_type().into_any();
        let (members, made_of) = if is_group {
            (members(exc), MadeOf::new(exc))
        } else {
            Default::default()
        };
        let by_python = (is_group && is_made_by_python(exc)).then(|| addresses_in(exc));
        self.ask_for_test();
        let mut st = self.state();
        let exc_type = st.keep(&exc_type);
        let (kept, classes) = st.keep_members(&members, &behind);
        let (raised, sent) = match sent {
            Some((places, traceback)) => (st.arrive(exc_type, places), Some(traceback)),
            None => (flight.at, None),
        };
        let key = address(exc);
        let new = Pending {
            exc_type,
            origin: origin.as_ref().map_or(flight.at.0, |c| st.keep(c)),
            newest: tb.as_ref().map_or(0, address),
            oldest: tb
                .as_ref()
                .filter(|_| is_group)
                .map_or(0, |tb| address(&oldest_entry(tb))),
            moved: 0,
            sent,
            raised,
            mine,
            flight,
            fate: Fate::Flying(flight),
            caught: None,
            taken_by: None,
            context: context(exc).as_ref().map_or(0, address),
            hides_context: is_group && hides_context(exc), // of another one it is read when it matters
            behind,
            within: Vec::new(),
            made_of,
            logged: !kept.is_empty() && kept.iter().all(|m| m.logged),
            members: kept,
            classes,
            family: 0,
            message: None,
            test: st.test.clone(),
            muted: false,
            seq: 0,
        };
        let led = !new.behind.is_empty();
        st.follow(key, new);
        if let Some(errors) = by_python {
            st.takes_over(key, &errors);
        }
        led
    }

    /// The program or a library got hold of this exception without anyone raising it. When it comes
    /// from another process, that is where to start following it. It has arrived, unless that is only
    /// asyncio, which complains that nobody wanted it.
    fn receive(&self, exc: &Exception<'_>, arrived: bool) {
        let key = address(exc);
        let Some((places, traceback)) = self.sent(exc) else {
            return;
        };
        if self.is_followed(exc) == Some(true) {
            return;
        }
        let (exc_type, message) = (exc.get_type().into_any(), message(exc));
        let (members, made_of) = (members(exc), MadeOf::new(exc));
        self.ask_for_test();
        let mut st = self.state();
        st.settle(key); // an earlier exception that had the same address
        let exc_type = st.keep(&exc_type);
        let (kept, classes) = st.keep_members(&members, &[]);
        let raised = if arrived { st.arrive(exc_type, places) } else { (0, 0) };
        let new = Pending {
            exc_type,
            origin: 0,
            newest: 0,
            oldest: 0,
            moved: 0,
            sent: Some(traceback),
            raised,
            mine: arrived,
            flight: Flight {
                at: raised,
                coroutine: false,
            },
            fate: Fate::Carried,
            caught: None,
            taken_by: None,
            context: 0,
            hides_context: false,
            behind: Vec::new(),
            within: Vec::new(),
            made_of,
            members: kept,
            classes,
            family: 0,
            message: Some(message),
            test: st.test.clone(),
            logged: false,
            muted: !arrived,
            seq: 0,
        };
        st.follow(key, new);
    }

    /// The exception at `key` is on its way up again, now in this code: `raised` there, or only
    /// passed on by a handler. Then the line where it came into this code says more. Returns if any led to it.
    fn flies(&self, (kind, here): (Kind, Flight), key: usize, raised: bool) -> bool {
        let mut st = self.state();
        let Some(p) = st.pending.get_mut(&key) else {
            return false;
        };
        if raised || here.at.0 != p.flight.at.0 {
            p.flight = here;
        }
        (p.fate, p.taken_by) = (Fate::Flying(p.flight), None);
        if kind == Kind::Mine && !p.mine {
            (p.mine, p.raised) = (true, here.at); // out of the library, into the user's code
        }
        !p.behind.is_empty()
    }

    /// `raise e` in the handler of another error, for example when a fallback has failed too: from now on
    /// that one is behind `e`, instead of the one in whose handler `e` was raised before. Some libraries put
    /// the first one back, and pass `e` on.
    fn takes_along(&self, exc: &Exception<'_>, key: usize, raised: bool) {
        let mut next = context(exc);
        let now = next.as_ref().map_or(0, address);
        let nothing_new = |p: &Pending| p.context == now && (!raised || matches!(p.fate, Fate::Flying(_)));
        if self.state().pending.get(&key).is_none_or(nothing_new) {
            return;
        }
        self.look_behind(exc);
        // when `e` was the context of one of them, Python has taken it away there: that is the last one now
        let mut last = None;
        for _ in 0..1000 {
            let Some(exc) = next else { break };
            next = context(&exc);
            last = Some(exc);
        }
        last.iter().for_each(|exc| self.look_behind(exc));
    }

    /// Look again which exceptions led to this one, if it is being followed.
    fn look_behind(&self, exc: &Exception<'_>) {
        let Some(this) = self.find(exc, false) else { return };
        let (behind, context) = (self.behind(exc), context(exc).as_ref().map_or(0, address));
        // Python says this about every part of a group
        let hides_context = (!is_group(exc)).then(|| hides_context(exc));
        let mut st = self.state();
        if let Some(p) = st.pending.get_mut(&this.0) {
            p.context = context;
            p.hides_context = hides_context.unwrap_or(p.hides_context);
        }
        st.set_behind(this, behind);
    }

    /// The exception at `key` has moved. The ones that led to it are not lost once it has left the
    /// handlers that caught them, because its traceback shows them too. While such a handler is
    /// still running they are: `except Exception: try: notify() except KeyError: pass`.
    fn hand_on(&self, py: Python<'_>, key: usize) {
        let led_to = |k: usize, p: &Pending| {
            let (by, fate) = ((k, p.seq), p.hands_on());
            let those = p.behind.iter().map(|this| (*this, by, fate));
            those.collect::<Vec<_>>()
        };
        let mut todo = match self.state().pending.get(&key) {
            Some(p) if !p.behind.is_empty() => led_to(key, p),
            _ => return,
        };
        let mut handled = self.being_handled(py);
        let mut st = self.state();
        let mut done = FxHashSet::default();
        // nothing changes for those in handlers that are still running, nor for the ones that led to them
        while let Some((k, seq)) = handled.pop() {
            if let Some(p) = st.pending.get(&k).filter(|p| p.seq == seq && done.insert(k)) {
                handled.extend(p.within.iter().chain(&p.behind));
            }
        }
        done.insert(key); // after `raise e`, `e` can be behind an error that is behind `e`
        while let Some(((k, seq), by, fate)) = todo.pop() {
            let Some(p) = st.pending.get_mut(&k).filter(|p| p.seq == seq) else {
                continue;
            };
            if done.insert(k) {
                (p.fate, p.taken_by) = (fate, Some(by));
                todo.extend(led_to(k, p));
                st.gather(k, &done);
            }
        }
    }

    /// The followed exception in whose handler the program is. `within` tells in which other handlers that is.
    fn being_handled(&self, py: Python<'_>) -> Vec<(usize, u64)> {
        let mut handled = self::handled(py).and_then(|exc| exc.cast_into().ok());
        for _ in 0..1000 {
            let Some(exc) = handled else { break };
            let found = self.followed(&exc);
            if !found.is_empty() {
                return found;
            }
            handled = context(&exc); // it can be one that isn't followed, for example a StopIteration
        }
        Vec::new()
    }

    /// A function from `hooks` has started. Reading its arguments must never disturb the program.
    fn hooked(&self, py: Python<'_>, hook: Hook) {
        let worth_it = match hook {
            Hook::Sends => return self.write(py, When::Soon),
            Hook::Ends => return self.write(py, When::End),
            Hook::Gather | Hook::Asked | Hook::Worker | Hook::ExitCode | Hook::Subprocess => true,
            _ => {
                let st = self.state();
                !st.pending.is_empty() || !st.started.is_empty()
            }
        };
        if worth_it {
            let _ = self.notice(py, hook);
        }
    }

    fn notice(&self, py: Python<'_>, hook: Hook) -> PyResult<()> {
        let frame = py.import("sys")?.call_method1("_getframe", (0,))?;
        let args = frame.getattr("f_locals")?;
        match hook {
            Hook::Traceback => {
                let exc = args.get_item("exc_value")?.cast_into()?;
                if !args.get_item("exc_traceback")?.is_none() || self.sent(&exc).is_some() {
                    self.logged(&exc);
                } else {
                    self.logged_without_traceback(&exc);
                }
            }
            Hook::Report => {
                let mut given = false;
                for arg in args.call_method0("values")?.try_iter()? {
                    let arg = arg?;
                    let exc = match arg.cast::<PyTuple>() {
                        Ok(info) if info.len() == 3 => info.get_item(1)?, // what sys.exc_info() returns
                        _ => arg,
                    };
                    if let Ok(exc) = exc.cast() {
                        given = true;
                        if traceback(exc).is_some() || self.sent(exc).is_some() {
                            self.logged(exc);
                        } else {
                            self.mark_logged(py, self.behind(exc)); // `ExceptionGroup("all failed", errors)`
                            self.logged_without_traceback(exc);
                        }
                    }
                }
                if let Some(exc) = handled(py).filter(|_| !given) {
                    self.logged(exc.cast()?);
                }
            }
            Hook::Gather => {
                let gather = frame.getattr("f_back")?;
                let at = self.at(&self.user_frame(&gather.getattr("f_back")?)?)?;
                let future = address(&args.get_item("self")?);
                self.state().gathers.insert(future, at);
            }
            Hook::GatherDone => {
                let exc = args.get_item("fut")?.getattr("_exception")?; // .exception() marks it as seen
                if args.get_item("return_exceptions")?.is_truthy()? {
                    let gather = address(&args.get_item("outer")?);
                    let at = self.state().gathers.get(&gather).copied();
                    self.returned(exc.cast()?, Stop::Gather, at);
                }
            }
            Hook::Asked => {
                // when a library asks, for example asyncio for a future of its own, it passes the error on
                let caller = frame.getattr("f_back")?;
                if !caller.is_none() && self.is_mine(&caller.getattr("f_code")?) {
                    let at = self.at(&caller)?;
                    let future = args.get_item("self")?;
                    let asked = (address(&future), at);
                    self.state().asked.insert(thread_key(), asked); // it may have to wait for the error
                    self.returned(future.getattr("_exception")?.cast()?, Stop::Asked, Some(at));
                }
            }
            Hook::Failed => {
                let future = address(&args.get_item("self")?);
                let asked = self
                    .state()
                    .asked
                    .values()
                    .find(|(f, _)| *f == future)
                    .map(|(_, at)| *at);
                self.returned(args.get_item("exception")?.cast()?, Stop::Asked, asked);
            }
            Hook::PoolResult => {
                let result = args.get_item("self")?;
                let callback = result.getattr("_error_callback")?;
                let (done, first) = match args.get_item("success_result") {
                    Ok(chunk) => (chunk, result.getattr("_success")?.is_truthy()?), // only the first is passed on
                    Err(_) => (args.get_item("obj")?, true),
                };
                let (success, value): (bool, Bound<'_, PyAny>) = done.extract()?;
                if !success && first && !callback.is_none() {
                    let exc = value.cast()?;
                    self.receive(exc, true);
                    let at = callback.getattr("__code__").map(|code| (self.state().keep(&code), 0));
                    let at = at.ok().or_else(|| self.caught_at(exc)); // not a Python function
                    self.returned(exc, Stop::Callback, at.or_else(|| self.at(&frame).ok()));
                }
            }
            Hook::Complaint => {
                let exc = args
                    .get_item("context")?
                    .call_method1("get", ("exception",))?
                    .cast_into()?;
                self.receive(&exc, false);
                let found = self.find(&exc, false);
                let mut st = self.state();
                let st = &mut *st;
                if let Some(p) = found.and_then(|(key, _)| st.pending.get_mut(&key)) {
                    match p.fate {
                        // a handler of the user's put it there, and is judged itself
                        Fate::Caught { at, .. } if st.codes.get(&at.0).is_some_and(|c| c.kind == Kind::Mine) => {}
                        Fate::Caught { .. } => p.muted = true, // the future of a pool's task
                        _ if p.flight.coroutine => (p.fate, p.muted) = (Fate::Flying(p.flight), true),
                        _ => {}
                    }
                }
            }
            Hook::SentBack => {
                let found = self.find(args.get_item("exc")?.cast()?, false);
                let mut st = self.state();
                if let Some(p) = found.and_then(|(key, _)| st.pending.get_mut(&key)) {
                    p.muted = true; // it is about to be formatted for the other process
                }
            }
            Hook::Worker => self.starts_worker(py, &args.get_item("self")?, &frame)?,
            Hook::ExitCode => {
                let caller = frame.getattr("f_back")?;
                if !caller.is_none() && self.is_mine(&caller.getattr("f_code")?) {
                    let id = workers::id_of(&args.get_item("self")?)?;
                    self.state().checked.insert(id);
                }
            }
            Hook::Lookup => {
                if let Some(exc) = expected::registered(&frame.getattr("f_code")?, &args)? {
                    let Some((key, _)) = self.find(&exc, false) else {
                        return Ok(());
                    };
                    if let Some(p) = self.state().pending.get_mut(&key) {
                        if let Fate::Caught { expected, .. } = &mut p.fate {
                            *expected = true;
                        }
                    }
                    self.hand_on(py, key);
                    self.write_news(py, &[key]);
                }
            }
            Hook::Sends | Hook::Ends => {}
            Hook::Subprocess => {
                if let Some(command) = children::unwatched_python(&args, &self.roots)? {
                    // a library's own `python -c` is its own business
                    if command != "python -c" || self.is_mine(&self.user_frame(&frame)?.getattr("f_code")?) {
                        self.unwatched(command, &frame)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// The program gets this error as a value, there. It may look at it or not.
    fn returned(&self, exc: &Exception<'_>, how: Stop, at: Option<At>) {
        let Some(at) = at else { return };
        self.receive(exc, true);
        let Some((key, _)) = self.find(exc, false) else { return };
        let needs_message = {
            let mut st = self.state();
            if let Some(p) = st.pending.get_mut(&key) {
                p.fate = Fate::Returned(how, at);
            }
            st.needs_message(key)
        };
        if needs_message {
            self.read_message(exc);
        }
    }

    fn caught_at(&self, exc: &Exception<'_>) -> Option<At> {
        match self.state().pending.get(&address(exc))?.fate {
            Fate::Caught { at, .. } => Some(at),
            _ => None,
        }
    }

    /// A process was started from this frame, and nobody watches it.
    fn unwatched(&self, what: String, frame: &Bound<'_, PyAny>) -> PyResult<()> {
        let at = self.at(&self.user_frame(frame)?)?;
        *self.state().unwatched.entry((what, at)).or_insert(0) += 1;
        Ok(())
    }

    /// The innermost of this frame and its callers that runs the user's code, or else this one.
    fn user_frame<'py>(&self, frame: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
        let mut next = frame.clone();
        while !next.is_none() {
            if self.is_mine(&next.getattr("f_code")?) {
                return Ok(next);
            }
            next = next.getattr("f_back")?;
        }
        Ok(frame.clone())
    }

    /// Where this frame is.
    fn at(&self, frame: &Bound<'_, PyAny>) -> PyResult<At> {
        let offset = frame.getattr("f_lasti")?.extract::<i64>()?;
        let code = self.state().keep(&frame.getattr("f_code")?);
        Ok((code, u32::try_from(offset).unwrap_or(0)))
    }

    /// Someone gets to see the traceback of this exception.
    fn logged(&self, exc: &Exception<'_>) {
        self.receive(exc, true);
        if let Some(this) = self.find(exc, false) {
            self.takes_along(exc, this.0, false);
            if is_group(exc) {
                let parts = self.state().log_in_parts(this, true, &addresses_in(exc));
                self.write_news(exc.py(), &parts);
            }
        }
        self.mark_logged(exc.py(), self.followed(exc));
    }

    /// Someone gets to see the tracebacks of these exceptions, and with them those that led to them.
    fn mark_logged(&self, py: Python<'_>, mut todo: Vec<(usize, u64)>) {
        let mut seen = Vec::new();
        {
            let mut st = self.state();
            while let Some((k, seq)) = todo.pop() {
                let p = st.pending.get_mut(&k).filter(|p| p.seq == seq);
                if let Some(p) = p.filter(|p| !p.logged && !p.muted) {
                    p.logged = true;
                    todo.extend(&p.behind);
                    seen.push((k, seq));
                }
            }
            st.log_members(&mut seen);
        }
        let seen: Vec<usize> = seen.iter().map(|(key, _)| *key).collect();
        self.write_news(py, &seen);
    }

    /// What was recorded so far, as plain data. An exception that is still being followed counts as
    /// what has become of it by now.
    pub fn records(&self, py: Python<'_>, lines: &mut Lines) -> PyResult<Records> {
        let (codes, settled, unwatched, started, arrived, checked) = {
            let mut st = self.state();
            lines.paths.clone_from(&st.paths);
            let mut settled = st.settled.clone();
            st.count_pending(&mut settled);
            let mut settled: Vec<_> = settled.into_iter().collect();
            settled.sort_by_key(|(_, tally)| tally.first);
            let codes: Vec<(Py<PyAny>, u64, f64)> = st
                .codes
                .values()
                .filter(|code| code.kind == Kind::Mine)
                .map(|code| (code.object.clone_ref(py), code.calls, code.spent))
                .collect();
            let settled: Vec<Settled> = settled
                .into_iter()
                .map(
                    |((exc_type, raised, stop, caught, caught_type, classes), tally)| Settled {
                        exc_type: st.object(py, exc_type),
                        raised: st.spot(py, raised),
                        stop,
                        caught: st.spot(py, caught),
                        caught_type: st.object(py, caught_type),
                        members: st.classes_of(py, classes),
                        tally,
                    },
                )
                .collect();
            let unwatched: Vec<(String, Spot, u64)> = st
                .unwatched
                .iter()
                .map(|((what, at), count)| (what.clone(), st.spot(py, *at), *count))
                .collect();
            let started: Vec<(String, &str, Spot)> = st
                .started
                .iter()
                .map(|(id, what, at)| (id.clone(), *what, st.spot(py, *at)))
                .collect();
            let arrived: Vec<(Py<PyAny>, Spot, Spot, u64)> = st
                .arrived
                .iter()
                .map(|((exc_type, raised, caught), count)| {
                    (
                        st.object(py, *exc_type),
                        st.spot(py, *raised),
                        st.spot(py, *caught),
                        *count,
                    )
                })
                .collect();
            let checked = st.checked.iter().cloned().collect();
            (codes, settled, unwatched, started, arrived, checked)
        };
        let mut records = Records {
            checked,
            ..Records::default()
        };
        for (code, calls, seconds) in &codes {
            let code = code.bind(py);
            let place = lines.function(code)?;
            records.files.insert(place.file.clone());
            // named functions only: not lambdas, generator expressions, or the bodies of modules and classes
            if *calls > 0 && !place.function.ends_with('>') && has_flag(code, CO_OPTIMIZED) {
                records.ran.push(Ran {
                    place: place.clone(),
                    calls: *calls,
                    seconds: *seconds,
                });
            }
        }
        for (what, at, count) in unwatched {
            let started = lines.place(py, &at)?;
            records.unwatched.push(Unwatched { what, count, started });
        }
        for (id, what, at) in started {
            let process = Unwatched {
                what: what.to_owned(),
                count: 1,
                started: lines.place(py, &at)?,
            };
            records.started.push(Started { id, process });
        }
        for (exc_type, raised, caught, count) in arrived {
            records.arrived.push(Arrived {
                exc_type: exc_type.bind(py).getattr("__name__")?.extract()?,
                raised: lines.place(py, &raised)?,
                caught: lines.place(py, &caught)?,
                count,
            });
        }
        let mut modules = None;
        for s in settled {
            let mut tests: Vec<_> = s.tally.tests.iter().collect();
            tests.sort_by_key(|(_, first)| **first);
            let is_with = s.stop.is_handler() && lines.is_with(py, &s.caught);
            // or it was being handled when its task was cancelled
            let cancelled = is_cancelled(s.caught_type.bind(py)) || s.all(py, is_cancelled);
            let caught = lines.place(py, &s.caught)?;
            let bases = names(s.caught_type.bind(py))?;
            let mut members: Vec<_> = s.members.iter().map(|c| names(c.bind(py))).collect::<PyResult<_>>()?;
            members.sort();
            if cancelled && s.stop != Stop::Handler {
                continue;
            }
            let source = source_file(py, &caught.file);
            let library = source
                .as_deref()
                .filter(|_| s.stop.is_handler() && !self.roots.is_mine(&caught.file));
            let expected = cancelled
                || s.tally.expected
                || library.is_some_and(|file| {
                    let modules = modules.get_or_insert_with(|| Modules::new(py));
                    s.all(py, |class| modules.expect(file, class, &self.roots))
                });
            records.caught.push(Caught {
                exc_type: s.exc_type.bind(py).getattr("__name__")?.extract()?,
                bases,
                members,
                message: s.tally.message,
                count: s.tally.count,
                logged: s.tally.logged,
                expected,
                raised: lines.place(py, &s.raised)?,
                stop: if is_with { Stop::With } else { s.stop },
                source,
                caught,
                tests: tests.into_iter().map(|(name, _)| name.to_string()).collect(),
            });
        }
        // two places in the same line are the same place in the report
        let mut grouped = Records::default();
        grouped.merge(records);
        Ok(grouped)
    }
}

#[pymethods]
impl Monitor {
    fn before_fork(&self, py: Python<'_>) {
        if self.watching.load(Ordering::Relaxed) {
            let _ = self.forks(py);
        }
    }

    fn after_fork_in_child(&self, py: Python<'_>) {
        if self.watching.load(Ordering::Relaxed) {
            self.is_forked(py);
        }
    }

    /// A child process ends: stop watching it, and leave its records.
    pub fn end(&self, py: Python<'_>) {
        self.stop(py);
        self.write(py, When::End);
    }

    fn on_start(&self, py: Python<'_>, code: &Bound<'_, PyAny>, _offset: &Bound<'_, PyAny>) -> Py<PyAny> {
        let key = address(code);
        let mut first = None;
        if self.timing {
            first = self.state().enter(key, true);
        }
        if first.is_none() {
            match self.kind_once(code) {
                Kind::Mine if self.timing => first = self.state().enter(key, true),
                Kind::Mine => {
                    self.state().changed = true; // the files that ran
                    self.write(py, When::Soon);
                    return self.disable.clone_ref(py); // no more of these from this function
                }
                Kind::Hook(hook) => self.hooked(py, hook),
                Kind::Library => return self.disable.clone_ref(py),
            }
        }
        if first == Some(true) {
            self.write(py, When::Soon);
        }
        py.None()
    }

    // ---------------------------------------------------------------- timing

    fn on_resume(&self, py: Python<'_>, code: &Bound<'_, PyAny>, _offset: &Bound<'_, PyAny>) -> Py<PyAny> {
        let key = address(code);
        let known = self.state().enter(key, false).is_some();
        if !known {
            if self.kind_once(code) != Kind::Mine {
                return self.disable.clone_ref(py);
            }
            self.state().enter(key, false);
        }
        py.None()
    }

    /// PY_RETURN and PY_YIELD
    fn on_leave(
        &self,
        py: Python<'_>,
        code: &Bound<'_, PyAny>,
        _offset: &Bound<'_, PyAny>,
        _value: &Bound<'_, PyAny>,
    ) -> Py<PyAny> {
        let due = self.state().leave(address(code));
        match due {
            Some(true) => self.write(py, When::Sometime),
            None if self.kind_once(code) != Kind::Mine => return self.disable.clone_ref(py),
            _ => {}
        }
        py.None()
    }

    /// PY_THROW (cannot be disabled)
    fn on_throw(
        &self,
        py: Python<'_>,
        code: &Bound<'_, PyAny>,
        _offset: &Bound<'_, PyAny>,
        _exc: &Bound<'_, PyAny>,
    ) -> Py<PyAny> {
        if self.is_mine(code) {
            self.state().enter(address(code), false);
        }
        py.None()
    }

    /// PY_UNWIND (cannot be disabled)
    fn on_unwind(
        &self,
        py: Python<'_>,
        code: &Bound<'_, PyAny>,
        _offset: &Bound<'_, PyAny>,
        _exc: &Bound<'_, PyAny>,
    ) -> Py<PyAny> {
        if self.is_mine(code) {
            self.state().leave(address(code));
        }
        py.None()
    }

    // ---------------------------------------------------------------- exceptions

    fn on_raise(&self, py: Python<'_>, code: &Bound<'_, PyAny>, offset: u32, exc: &Exception<'_>) -> Py<PyAny> {
        self.exiting(exc);
        let here = self.here(code, offset);
        if here.0 == Kind::Hook(Hook::Worker) {
            self.may_not_start(py);
        }
        let (key, is_group) = (address(exc), is_group(exc));
        let led = if self.goes_on(exc, is_group) {
            self.takes_along(exc, key, true);
            self.flies(here, key, true)
        } else {
            self.start_following(here, exc, is_group)
        };
        if led {
            self.hand_on(py, key);
        }
        py.None()
    }

    fn on_handled(&self, py: Python<'_>, code: &Bound<'_, PyAny>, offset: u32, exc: &Exception<'_>) -> Py<PyAny> {
        let here = self.here(code, offset);
        let key = address(exc);
        let known = {
            let mut st = self.state();
            if st.exit.as_ref().is_some_and(|(k, _)| *k == key) {
                st.exit = None; // caught: the program goes on
            }
            st.pending.contains_key(&key)
        };
        if !known {
            self.start_following(here, exc, is_group(exc));
            if !self.state().pending.contains_key(&key) {
                return py.None();
            }
        }
        let around = self.being_handled(py);
        let (needs_message, led) = {
            let mut st = self.state();
            let Some(p) = st.pending.get_mut(&key) else {
                return py.None();
            };
            let (at, as_type) = (here.1.at, p.exc_type);
            p.fate = Fate::Caught {
                at,
                as_type,
                expected: false,
                replaced: false,
            };
            (p.caught, p.taken_by) = (Some((at, as_type)), None);
            if around.iter().any(|(k, _)| *k == key) {
                p.within.extend(around); // raised again in its own handler, which is still running
            } else {
                p.within = around;
            }
            let led = !p.behind.is_empty();
            (st.needs_message(key), led)
        };
        if needs_message {
            self.read_message(exc);
        }
        if led {
            self.hand_on(py, key);
        }
        self.write_news(py, &[key]);
        py.None()
    }

    fn on_reraise(&self, py: Python<'_>, code: &Bound<'_, PyAny>, offset: u32, exc: &Exception<'_>) -> Py<PyAny> {
        self.exiting(exc);
        let key = address(exc);
        if is_group(exc) && self.find(exc, true).is_none() {
            self.state().settle(key); // an earlier exception that had the same address
            self.start_following(self.here(code, offset), exc, true);
        }
        let followed = self.state().pending.contains_key(&key);
        if followed {
            self.takes_along(exc, key, false);
            if self.flies(self.here(code, offset), key, false) {
                self.hand_on(py, key);
            }
        }
        py.None()
    }
}

// ---------------------------------------------------------------- from Python objects to plain data

/// Reads the code objects that `State` keeps alive, each of them once.
#[derive(Default)]
pub struct Lines {
    paths: FxHashMap<Key, String>,                              // see `State`
    functions: FxHashMap<Key, Place>,                           // with their first lines
    tables: FxHashMap<Key, Vec<(usize, usize, Option<usize>)>>, // what `co_lines()` returns
    withs: FxHashMap<At, bool>,                                 // is this handler the end of a `with` block?
}

impl Lines {
    fn function(&mut self, code: &Bound<'_, PyAny>) -> PyResult<&Place> {
        Ok(match self.functions.entry(code.as_ptr() as Key) {
            Entry::Occupied(e) => e.into_mut(),
            Entry::Vacant(e) => {
                let (file, function, line) = info(code)?;
                let file = self.paths.get(&address(code)).cloned().unwrap_or(file);
                e.insert(Place { file, line, function })
            }
        })
    }

    /// Is this handler the end of a `with` block? The first instruction of a handler is always the
    /// same, and the second one tells.
    fn is_with(&mut self, py: Python<'_>, handler: &Spot) -> bool {
        let Spot::Here(code, offset) = handler else {
            return false;
        };
        let look = || {
            let with = py.import("opcode")?.getattr("opmap")?.get_item("WITH_EXCEPT_START")?;
            code.bind(py).getattr("co_code")?.get_item(offset + 2)?.eq(with)
        };
        let known = self.withs.entry((code.as_ptr() as Key, *offset));
        *known.or_insert_with(|| look().unwrap_or(false))
    }

    fn place(&mut self, py: Python<'_>, spot: &Spot) -> PyResult<Place> {
        let (code, offset) = match spot {
            Spot::Here(code, offset) => (code.bind(py), *offset),
            Spot::Elsewhere(place) => return Ok(place.clone()),
        };
        let mut place = self.function(code)?.clone();
        let table = match self.tables.entry(code.as_ptr() as Key) {
            Entry::Occupied(e) => e.into_mut(),
            Entry::Vacant(e) => {
                let mut table = Vec::new();
                for item in code.call_method0("co_lines")?.try_iter()? {
                    table.push(item?.extract()?);
                }
                e.insert(table)
            }
        };
        let line = table
            .iter()
            .find(|(_, end, line)| *end > offset as usize && line.is_some());
        if let Some((_, _, Some(line))) = line {
            place.line = *line;
        }
        Ok(place)
    }
}

/// The names of a class and all its bases.
fn names(class: &Bound<'_, PyAny>) -> PyResult<Vec<String>> {
    let classes = class.getattr("__mro__")?.try_iter()?;
    let names = classes.filter_map(|c| c.ok()?.getattr("__name__").ok()?.extract().ok());
    Ok(names.collect())
}

/// Is this how a task is cancelled? The second one is Trio's.
fn is_cancelled(class: &Bound<'_, PyAny>) -> bool {
    let names = names(class).unwrap_or_default();
    let is = |name: &str| names.iter().any(|n| n == name);
    is("CancelledError") || is("Cancelled") && !is("Exception")
}

/// (co_filename, co_qualname, co_firstlineno)
pub fn info(code: &Bound<'_, PyAny>) -> PyResult<(String, String, usize)> {
    Ok((
        code.getattr("co_filename")?.extract()?,
        code.getattr("co_qualname")?.extract()?,
        code.getattr("co_firstlineno")?.extract()?,
    ))
}

/// The source file of a code object: its own or, for a frozen standard library module
/// (`<frozen _collections_abc>`), the module's `__file__`.
fn source_file(py: Python<'_>, file: &str) -> Option<String> {
    let Some(name) = file.strip_prefix("<frozen ").and_then(|n| n.strip_suffix('>')) else {
        return Some(file.to_owned());
    };
    let module = py.import("sys").ok()?.getattr("modules").ok()?.get_item(name).ok()?;
    module.getattr("__file__").ok()?.extract().ok()
}
