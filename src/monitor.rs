//! The sys.monitoring callbacks that run on every call, return and exception of the watched script.
//!
//! No reference to any exception is kept (only its address while it is in flight), so frames,
//! open files and locals are freed exactly when they would be without the tool. Python code
//! (`str(exc)`) is only ever called without holding the state lock, because running Python
//! code may switch threads.

pub mod workers;

use crate::children;
use crate::hooks::{self, Hook};
use crate::paths::Roots;
use crate::records::{Arrived, Caught, Place, Ran, Records, Started, Stop, Unwatched};
use indexmap::IndexSet;
use pyo3::exceptions::{PyBaseException, PyBaseExceptionGroup, PySystemExit};
use pyo3::intern;
use pyo3::prelude::*;
use pyo3::types::{PyTuple, PyWeakrefReference};
use rustc_hash::{FxHashMap, FxHashSet};
use std::cell::Cell;
use std::collections::hash_map::Entry;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;
use workers::{Diary, Folder, When};

const MAX_PENDING: usize = 10_000;

/// Address of a Python object that `State` keeps alive, so the address stays unique.
type Key = usize;
/// A place in a code object: the code and the offset of an instruction. Or, with `ELSEWHERE` for the
/// offset, one in another process: its number in `State::elsewhere`.
type At = (Key, u32);
const ELSEWHERE: u32 = u32::MAX;
/// (exception class, where it was raised, what stopped it and where, the class that was caught there)
type SwallowKey = (Key, At, Stop, At, Key);
/// What a child process writes down at once: that, if it was logged, and in which test it was.
type News = (SwallowKey, bool, Option<Arc<str>>);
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
    tally: Tally,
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
    tests: FxHashMap<Arc<str>, u64>, // -> when it was first raised there
}

/// What a code object is to hushed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Mine,
    Library,
    Hook(Hook),
}

#[derive(Default)]
struct Frames {
    starts: Vec<Instant>,
    depth: FxHashMap<Key, u32>,
}

/// Where an exception that is being followed has got to.
#[derive(Clone, Copy)]
enum Fate {
    Flying(Flight),                  // on its way up
    Caught { at: At, as_type: Key }, // in a handler, as itself or as the error a library made of it
    Carried,                         // inside another exception, which took it out of its handler
    Returned(Stop, At),              // the program got it as a value: how, and where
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
    origin: Key, // code of the innermost traceback frame: tells reused addresses apart
    sent: Option<Py<PyWeakrefReference>>, // for one from another process, its traceback there does
    raised: At,
    mine: bool, // has it been in the user's code? Not (yet) if a library made it from one that has
    flight: Flight,
    fate: Fate,
    behind: Vec<(usize, u64)>, // the followed exceptions that led to it: address and seq
    message: Option<String>,
    test: Option<Arc<str>>, // the test it was raised in
    logged: bool,           // has something printed or logged its traceback?
    muted: bool,            // if that happens from now on, it's not because the program took care of it
    seq: u64,
}

impl Pending {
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
            _ if !self.mine => return None,
            Fate::Caught { at, as_type } => (Stop::Handler, at, as_type),
            Fate::Flying(Flight { at, coroutine: true }) => (Stop::Task, at, self.exc_type),
            Fate::Returned(how, at) => (how, at, self.exc_type),
            _ => return None,
        };
        Some((self.exc_type, self.raised, stop, at, as_type))
    }

    fn count_in(&self, settled: &mut FxHashMap<SwallowKey, Tally>) {
        let Some(key) = self.outcome() else { return };
        let tally = settled.entry(key).or_insert_with(|| Tally {
            first: u64::MAX,
            count: 0,
            message: String::new(),
            logged: false,
            tests: FxHashMap::default(),
        });
        tally.count += 1;
        tally.logged |= self.logged;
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
    codes: FxHashMap<Key, (Py<PyAny>, Kind)>,
    kept: FxHashMap<Key, Py<PyAny>>, // other objects referred to by address
    calls: FxHashMap<Key, u64>,
    spent: FxHashMap<Key, f64>,
    threads: FxHashMap<u64, Frames>,
    pending: FxHashMap<usize, Pending>,
    settled: FxHashMap<SwallowKey, Tally>,
    gathers: FxHashMap<usize, At>, // address of the future `gather()` returned -> where it was called
    asked: FxHashMap<u64, (usize, At)>, // thread -> the future whose `exception()` it called last, and where
    unwatched: FxHashMap<(String, At), u64>, // processes: what and where started -> how many
    started: Vec<(String, &'static str, At)>, // processes that leave their own records: id, what, where started
    checked: FxHashSet<String>,    // ids of those whose exit code the program looked at
    elsewhere: IndexSet<Place>,    // lines in other processes, where errors from there were raised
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
    fn enter(&mut self, code: Key) {
        let frames = self.threads.entry(thread_key()).or_default();
        *frames.depth.entry(code).or_insert(0) += 1;
        frames.starts.push(Instant::now());
        self.changed = true;
    }

    /// Returns if it is time to write down the records of a child process.
    fn leave(&mut self, code: Key) -> bool {
        let now = Instant::now();
        let due = self.due.is_some_and(|due| now >= due);
        let frames = self.threads.entry(thread_key()).or_default();
        let Some(started) = frames.starts.pop() else { return due };
        let depth = frames.depth.entry(code).or_insert(1);
        *depth = depth.saturating_sub(1);
        if *depth == 0 {
            *self.spent.entry(code).or_insert(0.0) += now.duration_since(started).as_secs_f64();
        }
        due
    }

    fn keep(&mut self, obj: &Bound<'_, PyAny>) -> Key {
        let key = obj.as_ptr() as Key;
        if !self.codes.contains_key(&key) {
            self.kept.entry(key).or_insert_with(|| obj.clone().unbind());
        }
        key
    }

    fn follow(&mut self, key: usize, new: Pending) {
        self.seq += 1;
        self.pending.insert(key, Pending { seq: self.seq, ..new });
        if self.pending.len() > MAX_PENDING {
            let mut oldest: Vec<(u64, usize)> = self.pending.iter().map(|(k, p)| (p.seq, *k)).collect();
            oldest.sort_unstable();
            for (_, k) in oldest.into_iter().take(MAX_PENDING / 2) {
                self.settle(k);
            }
        }
    }

    fn settle(&mut self, key: usize) {
        if let Some(p) = self.pending.remove(&key) {
            p.count_in(&mut self.settled);
        }
    }

    fn object(&self, py: Python<'_>, key: Key) -> Py<PyAny> {
        match (self.codes.get(&key), self.kept.get(&key)) {
            (Some((obj, _)), _) | (None, Some(obj)) => obj.clone_ref(py),
            (None, None) => py.None(),
        }
    }

    fn spot(&self, py: Python<'_>, (key, offset): At) -> Spot {
        match self.elsewhere.get_index(key).filter(|_| offset == ELSEWHERE) {
            Some(place) => Spot::Elsewhere(place.clone()),
            None => Spot::Here(self.object(py, key), offset),
        }
    }
}

fn traceback<'py>(exc: &Bound<'py, PyAny>) -> Option<Bound<'py, PyAny>> {
    exc.getattr(intern!(exc.py(), "__traceback__"))
        .ok()
        .filter(|t| !t.is_none())
}

fn has_next(tb: &Bound<'_, PyAny>) -> bool {
    tb.getattr(intern!(tb.py(), "tb_next")).is_ok_and(|n| !n.is_none())
}

fn innermost_code<'py>(tb: &Bound<'py, PyAny>) -> Option<Bound<'py, PyAny>> {
    let py = tb.py();
    let mut tb = tb.clone();
    while let Ok(next) = tb.getattr(intern!(py, "tb_next")) {
        if next.is_none() {
            break;
        }
        tb = next;
    }
    tb.getattr(intern!(py, "tb_frame"))
        .ok()?
        .getattr(intern!(py, "f_code"))
        .ok()
}

/// The addresses of the exceptions that led to this one: its context, its cause, and the members
/// of a group.
fn led_to(exc: &Bound<'_, PyAny>) -> FxHashSet<usize> {
    let py = exc.py();
    let mut found: FxHashSet<usize> = [intern!(py, "__context__"), intern!(py, "__cause__")]
        .iter()
        .filter_map(|name| exc.getattr(*name).ok().filter(|e| !e.is_none()))
        .map(|e| e.as_ptr() as usize)
        .collect();
    if exc.is_instance_of::<PyBaseExceptionGroup>() {
        let mut groups = vec![exc.clone()];
        while let Some(group) = groups.pop() {
            let members = group.getattr(intern!(py, "exceptions")).and_then(|m| m.try_iter());
            for member in members.into_iter().flatten().flatten() {
                found.insert(member.as_ptr() as usize);
                if member.is_instance_of::<PyBaseExceptionGroup>() {
                    groups.push(member);
                }
            }
        }
    }
    found
}

fn has_flag(code: &Bound<'_, PyAny>, flag: u32) -> bool {
    code.getattr(intern!(code.py(), "co_flags"))
        .and_then(|flags| flags.extract::<u32>())
        .is_ok_and(|flags| flags & flag != 0)
}

/// The address of the exception whose handler is running now, or 0.
fn being_handled(py: Python<'_>) -> usize {
    py.import(intern!(py, "sys"))
        .and_then(|sys| sys.call_method0(intern!(py, "exception")))
        .map_or(0, |e| e.as_ptr() as usize)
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
    control_flow: Py<PyAny>,
    state: Mutex<State>,
    has_tests: AtomicBool,       // does pytest say which test is running?
    folder: Mutex<Folder>,       // where the processes of this run leave their records
    is_child: AtomicBool,        // is this one of them, and not the one that reports?
    diary: Mutex<Option<Diary>>, // then these are its own records. Python code can run while it's locked: only try to
}

impl Monitor {
    pub fn new(tool: u8, roots: Roots, timing: bool, disable: Py<PyAny>, control_flow: Py<PyAny>) -> Self {
        Monitor {
            tool,
            roots,
            timing,
            watching: AtomicBool::new(true),
            disable,
            control_flow,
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

    fn kind(&self, code: &Bound<'_, PyAny>, remember: impl Fn(Kind) -> bool) -> Kind {
        let key = code.as_ptr() as Key;
        if let Some(&(_, kind)) = self.state().codes.get(&key) {
            return kind;
        }
        let file = code.getattr(intern!(code.py(), "co_filename"));
        let kind = if file
            .and_then(|f| f.extract::<String>())
            .is_ok_and(|f| self.roots.is_mine(&f))
        {
            Kind::Mine
        } else {
            hooks::find(code).map_or(Kind::Library, Kind::Hook)
        };
        if remember(kind) {
            let mut st = self.state();
            st.codes.entry(key).or_insert_with(|| (code.clone().unbind(), kind));
        }
        kind
    }

    fn is_mine(&self, code: &Bound<'_, PyAny>) -> bool {
        self.kind(code, |_| true) == Kind::Mine
    }

    /// For events that are switched off in library code: they come only once from there, so its
    /// code objects don't have to be remembered, which would keep them alive.
    fn kind_once(&self, code: &Bound<'_, PyAny>) -> Kind {
        self.kind(code, |kind| kind != Kind::Library)
    }

    fn is_control_flow(&self, exc: &Bound<'_, PyAny>) -> bool {
        exc.is_instance(self.control_flow.bind(exc.py())).unwrap_or(true)
    }

    /// Remember the code of a SystemExit being raised; `exit_code` returns it if nothing catches it.
    fn exiting(&self, exc: &Bound<'_, PyAny>) {
        if exc.is_instance_of::<PySystemExit>() {
            let code = exc
                .getattr(intern!(exc.py(), "code"))
                .map_or_else(|_| exc.py().None(), Bound::unbind);
            self.state().exit = Some((exc.as_ptr() as usize, code));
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

    /// Start following an exception if it is in the user's code, if it comes from their code in
    /// another process, or if a library made it from one that is being followed (`raise
    /// PluginError(...) from e`).
    fn start_following(&self, code: &Bound<'_, PyAny>, offset: u32, exc: &Bound<'_, PyAny>, key: usize) {
        if self.is_control_flow(exc) {
            return;
        }
        let sent = self.sent(exc);
        let mine = sent.is_some() || self.is_mine(code);
        let nothing_else = self.state().pending.is_empty();
        let behind = if nothing_else {
            FxHashSet::default()
        } else {
            led_to(exc)
        };
        let behind: Vec<(usize, u64)> = {
            let st = self.state();
            let followed = behind.iter().filter_map(|k| Some((*k, st.pending.get(k)?.seq)));
            followed.collect()
        };
        if !mine && behind.is_empty() {
            return;
        }
        let origin = traceback(exc).as_ref().and_then(innermost_code);
        let exc_type = exc.get_type().into_any();
        let coroutine = has_flag(code, CO_COROUTINE);
        self.ask_for_test();
        let mut st = self.state();
        let here = (st.keep(code), offset);
        let flight = Flight { at: here, coroutine };
        let exc_type = st.keep(&exc_type);
        let (raised, sent) = match sent {
            Some((places, traceback)) => (st.arrive(exc_type, places), Some(traceback)),
            None => (here, None),
        };
        let new = Pending {
            exc_type,
            origin: origin.as_ref().map_or(here.0, |c| st.keep(c)),
            sent,
            raised,
            mine,
            flight,
            fate: Fate::Flying(flight),
            behind,
            message: None,
            test: st.test.clone(),
            logged: false,
            muted: false,
            seq: 0,
        };
        st.follow(key, new);
    }

    /// The program or a library got hold of this exception without anyone raising it. When it comes
    /// from another process, that is where to start following it. It has arrived, unless that is only
    /// asyncio, which complains that nobody wanted it.
    fn receive(&self, exc: &Bound<'_, PyAny>, arrived: bool) {
        let key = exc.as_ptr() as usize;
        let Some((places, traceback)) = self.sent(exc) else {
            return;
        };
        if self.is_followed(exc) == Some(true) {
            return;
        }
        let (exc_type, message) = (exc.get_type().into_any(), message(exc));
        self.ask_for_test();
        let mut st = self.state();
        st.settle(key); // an earlier exception that had the same address
        let exc_type = st.keep(&exc_type);
        let raised = if arrived { st.arrive(exc_type, places) } else { (0, 0) };
        let new = Pending {
            exc_type,
            origin: 0,
            sent: Some(traceback),
            raised,
            mine: arrived,
            flight: Flight {
                at: raised,
                coroutine: false,
            },
            fate: Fate::Carried,
            behind: Vec::new(),
            message: Some(message),
            test: st.test.clone(),
            logged: false,
            muted: !arrived,
            seq: 0,
        };
        st.follow(key, new);
    }

    /// The exception at `key` is on its way up again, now in this code: `raised` there, or only
    /// passed on by a handler. Then the line where it came into this code says more.
    fn flies(&self, code: &Bound<'_, PyAny>, offset: u32, key: usize, raised: bool) {
        if !self.state().pending.contains_key(&key) {
            return;
        }
        let (mine, coroutine) = (self.is_mine(code), has_flag(code, CO_COROUTINE));
        let mut st = self.state();
        let at = (st.keep(code), offset);
        if let Some(p) = st.pending.get_mut(&key) {
            if raised || at.0 != p.flight.at.0 {
                p.flight = Flight { at, coroutine };
            }
            p.fate = Fate::Flying(p.flight);
            if mine && !p.mine {
                (p.mine, p.raised) = (true, at); // out of the library, into the user's code
            }
        }
    }

    /// `raise e` in the handler of another error, for example when a fallback has failed too: from
    /// now on that one is behind `e`.
    fn takes_along(&self, exc: &Bound<'_, PyAny>, key: usize) {
        if self.state().pending.len() < 2 {
            return;
        }
        let Ok(context) = exc.getattr(intern!(exc.py(), "__context__")) else {
            return;
        };
        let context = context.as_ptr() as usize;
        let mut st = self.state();
        let Some(seq) = st.pending.get(&context).map(|p| p.seq) else {
            return;
        };
        if let Some(p) = st.pending.get_mut(&key).filter(|p| !p.behind.contains(&(context, seq))) {
            p.behind.push((context, seq));
        }
    }

    /// The exception at `key` has moved. The ones that led to it are not lost once it has left the
    /// handlers that caught them, because its traceback shows them too. While such a handler is
    /// still running they are: `except Exception: try: notify() except KeyError: pass`.
    fn hand_on(&self, py: Python<'_>, key: usize) {
        let mut todo: Vec<(usize, u64, Fate)> = match self.state().pending.get(&key) {
            Some(p) if !p.behind.is_empty() => p.behind.iter().map(|&(k, s)| (k, s, p.hands_on())).collect(),
            _ => return,
        };
        let mut handled = vec![being_handled(py)];
        let mut st = self.state();
        let mut done = FxHashSet::default();
        // Those that led to the one being handled can be in handlers around that one's. If they have
        // left theirs, it was when that one did, and nothing has changed for them.
        while let Some(k) = handled.pop() {
            if let Some(p) = st.pending.get(&k).filter(|_| done.insert(k)) {
                handled.extend(p.behind.iter().map(|(k, _)| k));
            }
        }
        done.insert(key); // after `raise e`, `e` can be behind an error that is behind `e`
        while let Some((k, seq, fate)) = todo.pop() {
            let Some(p) = st.pending.get_mut(&k).filter(|p| p.seq == seq) else {
                continue;
            };
            if done.insert(k) {
                p.fate = fate;
                todo.extend(p.behind.iter().map(|&(k, s)| (k, s, p.hands_on())));
            }
        }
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
                let exc = args.get_item("exc_value")?;
                if !args.get_item("exc_traceback")?.is_none() || self.sent(&exc).is_some() {
                    self.logged(&exc);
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
                    if exc.is_instance_of::<PyBaseException>() {
                        given = true;
                        if traceback(&exc).is_some() || self.sent(&exc).is_some() {
                            self.logged(&exc);
                        }
                    }
                }
                let handled = py.import("sys")?.call_method0("exception")?;
                if !given && !handled.is_none() {
                    self.logged(&handled);
                }
            }
            Hook::Gather => {
                let gather = frame.getattr("f_back")?;
                let at = self.at(&self.user_frame(&gather.getattr("f_back")?)?)?;
                let future = args.get_item("self")?.as_ptr() as usize;
                self.state().gathers.insert(future, at);
            }
            Hook::GatherDone => {
                let exc = args.get_item("fut")?.getattr("_exception")?; // .exception() marks it as seen
                if args.get_item("return_exceptions")?.is_truthy()? {
                    let gather = args.get_item("outer")?.as_ptr() as usize;
                    let at = self.state().gathers.get(&gather).copied();
                    self.returned(&exc, Stop::Gather, at);
                }
            }
            Hook::Asked => {
                // when a library asks, for example asyncio for a future of its own, it passes the error on
                let caller = frame.getattr("f_back")?;
                if !caller.is_none() && self.is_mine(&caller.getattr("f_code")?) {
                    let at = self.at(&caller)?;
                    let future = args.get_item("self")?;
                    let asked = (future.as_ptr() as usize, at);
                    self.state().asked.insert(thread_key(), asked); // it may have to wait for the error
                    self.returned(&future.getattr("_exception")?, Stop::Asked, Some(at));
                }
            }
            Hook::Failed => {
                let future = args.get_item("self")?.as_ptr() as usize;
                let asked = self
                    .state()
                    .asked
                    .values()
                    .find(|(f, _)| *f == future)
                    .map(|(_, at)| *at);
                self.returned(&args.get_item("exception")?, Stop::Asked, asked);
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
                    self.receive(&value, true);
                    let at = callback.getattr("__code__").map(|code| (self.state().keep(&code), 0));
                    let at = at.ok().or_else(|| self.caught_at(&value)); // not a Python function
                    self.returned(&value, Stop::Callback, at.or_else(|| self.at(&frame).ok()));
                }
            }
            Hook::Complaint => {
                let exc = args.get_item("context")?.call_method1("get", ("exception",))?;
                self.receive(&exc, false);
                let mut st = self.state();
                let st = &mut *st;
                if let Some(p) = st.pending.get_mut(&(exc.as_ptr() as usize)) {
                    match p.fate {
                        // a handler of the user's put it there, and is judged itself
                        Fate::Caught { at, .. } if matches!(st.codes.get(&at.0), Some((_, Kind::Mine))) => {}
                        Fate::Caught { .. } => p.muted = true, // the future of a pool's task
                        _ if p.flight.coroutine => (p.fate, p.muted) = (Fate::Flying(p.flight), true),
                        _ => {}
                    }
                }
            }
            Hook::SentBack => {
                let exc = args.get_item("exc")?;
                if let Some(p) = self.state().pending.get_mut(&(exc.as_ptr() as usize)) {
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
    fn returned(&self, exc: &Bound<'_, PyAny>, how: Stop, at: Option<At>) {
        if at.is_some() {
            self.receive(exc, true);
        }
        let exc_type = exc.get_type().as_ptr() as Key;
        let mut st = self.state();
        let p = st.pending.get_mut(&(exc.as_ptr() as usize));
        if let (Some(p), Some(at)) = (p.filter(|p| p.exc_type == exc_type), at) {
            p.fate = Fate::Returned(how, at);
        }
    }

    fn caught_at(&self, exc: &Bound<'_, PyAny>) -> Option<At> {
        match self.state().pending.get(&(exc.as_ptr() as usize))?.fate {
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

    /// Someone gets to see the traceback of this exception, and with it those that led to it.
    fn logged(&self, exc: &Bound<'_, PyAny>) {
        self.receive(exc, true);
        let key = exc.as_ptr() as usize;
        let exc_type = exc.get_type().as_ptr() as Key;
        let mut seen = Vec::new();
        {
            let mut st = self.state();
            let mut todo: Vec<(usize, u64)> = match st.pending.get(&key) {
                Some(p) if p.exc_type == exc_type => vec![(key, p.seq)],
                _ => return,
            };
            while let Some((k, seq)) = todo.pop() {
                let p = st.pending.get_mut(&k).filter(|p| p.seq == seq);
                if let Some(p) = p.filter(|p| !p.logged && !p.muted) {
                    p.logged = true;
                    todo.extend(&p.behind);
                    seen.push(k);
                }
            }
        }
        self.write_news(exc.py(), &seen);
    }

    /// What was recorded so far, as plain data. An exception that is still being followed counts as
    /// what has become of it by now.
    pub fn records(&self, py: Python<'_>, lines: &mut Lines) -> PyResult<Records> {
        let (codes, calls, settled, unwatched, started, arrived, checked) = {
            let st = self.state();
            let mut settled = st.settled.clone();
            for p in st.pending.values() {
                p.count_in(&mut settled);
            }
            let mut settled: Vec<_> = settled.into_iter().collect();
            settled.sort_by_key(|(_, tally)| tally.first);
            let codes: Vec<Py<PyAny>> = st
                .codes
                .values()
                .filter(|(_, kind)| *kind == Kind::Mine)
                .map(|(c, _)| c.clone_ref(py))
                .collect();
            let calls: Vec<(Py<PyAny>, u64, f64)> = st
                .calls
                .iter()
                .map(|(k, n)| (st.object(py, *k), *n, st.spent.get(k).copied().unwrap_or(0.0)))
                .collect();
            let settled: Vec<Settled> = settled
                .into_iter()
                .map(|((exc_type, raised, stop, caught, caught_type), tally)| Settled {
                    exc_type: st.object(py, exc_type),
                    raised: st.spot(py, raised),
                    stop,
                    caught: st.spot(py, caught),
                    caught_type: st.object(py, caught_type),
                    tally,
                })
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
            (codes, calls, settled, unwatched, started, arrived, checked)
        };
        let mut records = Records {
            checked,
            ..Records::default()
        };
        for code in &codes {
            records.files.insert(lines.function(code.bind(py))?.file.clone());
        }
        for (what, at, count) in unwatched {
            let started = lines.place(py, at)?;
            records.unwatched.push(Unwatched { what, count, started });
        }
        for (id, what, at) in started {
            let process = Unwatched {
                what: what.to_owned(),
                count: 1,
                started: lines.place(py, at)?,
            };
            records.started.push(Started { id, process });
        }
        for (exc_type, raised, caught, count) in arrived {
            records.arrived.push(Arrived {
                exc_type: exc_type.bind(py).getattr("__name__")?.extract()?,
                raised: lines.place(py, raised)?,
                caught: lines.place(py, caught)?,
                count,
            });
        }
        for (code, calls, seconds) in &calls {
            let code = code.bind(py);
            let place = lines.function(code)?;
            // named functions only: not lambdas, generator expressions, or the bodies of modules and classes
            if !place.function.ends_with('>') && has_flag(code, CO_OPTIMIZED) {
                records.ran.push(Ran {
                    place: place.clone(),
                    calls: *calls,
                    seconds: *seconds,
                });
            }
        }
        for s in settled {
            let mut tests: Vec<_> = s.tally.tests.iter().collect();
            tests.sort_by_key(|(_, first)| **first);
            let is_with = s.stop == Stop::Handler && lines.is_with(py, &s.caught);
            let caught = lines.place(py, s.caught)?;
            let bases: Vec<String> = s
                .caught_type
                .bind(py)
                .getattr("__mro__")?
                .try_iter()?
                .filter_map(|c| c.ok()?.getattr("__name__").ok()?.extract().ok())
                .collect();
            if s.stop != Stop::Handler && bases.iter().any(|b| b == "CancelledError") {
                continue; // that is how a task is cancelled
            }
            records.caught.push(Caught {
                exc_type: s.exc_type.bind(py).getattr("__name__")?.extract()?,
                bases,
                message: s.tally.message,
                count: s.tally.count,
                logged: s.tally.logged,
                raised: lines.place(py, s.raised)?,
                stop: if is_with { Stop::With } else { s.stop },
                source: source_file(py, &caught.file),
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
        match self.kind_once(code) {
            Kind::Mine if self.timing => {
                let key = code.as_ptr() as Key;
                let first = {
                    let mut st = self.state();
                    st.enter(key);
                    let calls = st.calls.entry(key).or_insert(0);
                    *calls += 1;
                    *calls == 1
                };
                if first {
                    self.write(py, When::Soon);
                }
                py.None()
            }
            Kind::Hook(hook) => {
                self.hooked(py, hook);
                py.None()
            }
            kind => {
                if kind == Kind::Mine {
                    self.state().changed = true; // the files that ran
                    self.write(py, When::Soon);
                }
                self.disable.clone_ref(py) // no more of these from this function
            }
        }
    }

    // ---------------------------------------------------------------- timing

    fn on_resume(&self, py: Python<'_>, code: &Bound<'_, PyAny>, _offset: &Bound<'_, PyAny>) -> Py<PyAny> {
        if self.kind_once(code) != Kind::Mine {
            return self.disable.clone_ref(py);
        }
        self.state().enter(code.as_ptr() as Key);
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
        if self.kind_once(code) != Kind::Mine {
            return self.disable.clone_ref(py);
        }
        let due = self.state().leave(code.as_ptr() as Key);
        if due {
            self.write(py, When::Sometime);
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
            self.state().enter(code.as_ptr() as Key);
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
            self.state().leave(code.as_ptr() as Key);
        }
        py.None()
    }

    // ---------------------------------------------------------------- exceptions

    fn on_raise(&self, py: Python<'_>, code: &Bound<'_, PyAny>, offset: u32, exc: &Bound<'_, PyAny>) -> Py<PyAny> {
        self.exiting(exc);
        self.may_not_start(py, code);
        let key = exc.as_ptr() as usize;
        let origin = self.state().pending.get(&key).map(|p| p.origin);
        if let Some(origin) = origin {
            let tb = traceback(exc);
            let innermost = tb.as_ref().and_then(innermost_code);
            let same = self.is_followed(exc).unwrap_or_else(|| {
                tb.as_ref().is_some_and(has_next) && innermost.as_ref().is_some_and(|c| c.as_ptr() as Key == origin)
            });
            // `raise e.with_traceback(None)` starts a new traceback, in the handler that has it
            if same || being_handled(py) == key {
                if let Some(c) = innermost.filter(|_| !same) {
                    let mut st = self.state();
                    let origin = st.keep(&c);
                    st.pending.entry(key).and_modify(|p| p.origin = origin);
                }
                self.takes_along(exc, key);
                self.flies(code, offset, key, true); // same exception, propagating or raised again
                self.hand_on(py, key);
                return py.None();
            }
            self.state().settle(key); // an earlier exception that had the same address
        }
        self.start_following(code, offset, exc, key);
        self.hand_on(py, key);
        py.None()
    }

    fn on_handled(&self, py: Python<'_>, code: &Bound<'_, PyAny>, offset: u32, exc: &Bound<'_, PyAny>) -> Py<PyAny> {
        let key = exc.as_ptr() as usize;
        let known = {
            let mut st = self.state();
            if st.exit.as_ref().is_some_and(|(k, _)| *k == key) {
                st.exit = None; // caught: the program goes on
            }
            st.pending.contains_key(&key)
        };
        if !known {
            self.start_following(code, offset, exc, key);
        }
        let needs_message = {
            let mut st = self.state();
            if !st.pending.contains_key(&key) {
                return py.None();
            }
            let at = (st.keep(code), offset);
            st.pending.get_mut(&key).is_some_and(|p| {
                p.fate = Fate::Caught {
                    at,
                    as_type: p.exc_type,
                };
                p.message.is_none()
            })
        };
        if needs_message {
            let text = message(exc);
            if let Some(p) = self.state().pending.get_mut(&key) {
                p.message.get_or_insert(text);
            }
        }
        self.hand_on(py, key);
        self.write_news(py, &[key]);
        py.None()
    }

    fn on_reraise(&self, py: Python<'_>, code: &Bound<'_, PyAny>, offset: u32, exc: &Bound<'_, PyAny>) -> Py<PyAny> {
        self.exiting(exc);
        let key = exc.as_ptr() as usize;
        self.flies(code, offset, key, false);
        self.hand_on(py, key);
        py.None()
    }
}

// ---------------------------------------------------------------- from Python objects to plain data

/// Reads the code objects that `State` keeps alive, each of them once.
#[derive(Default)]
pub struct Lines {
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

    fn place(&mut self, py: Python<'_>, spot: Spot) -> PyResult<Place> {
        let (code, offset) = match spot {
            Spot::Here(code, offset) => (code.into_bound(py), offset),
            Spot::Elsewhere(place) => return Ok(place),
        };
        let mut place = self.function(&code)?.clone();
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
