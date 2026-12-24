//! The sys.monitoring callbacks that run on every call, return and exception of the watched script.
//!
//! No reference to any exception is kept (only its address while it is in flight), so frames,
//! open files and locals are freed exactly when they would be without the tool. Python code
//! (`str(exc)`) is only ever called without holding the state lock, because running Python
//! code may switch threads.

use crate::children;
use crate::hooks::{self, Hook};
use crate::paths::Roots;
use crate::records::{Caught, Place, Ran, Records, Stop, Unwatched};
use pyo3::exceptions::{PyBaseException, PyBaseExceptionGroup, PySystemExit};
use pyo3::intern;
use pyo3::prelude::*;
use pyo3::types::PyTuple;
use rustc_hash::{FxHashMap, FxHashSet};
use std::cell::Cell;
use std::collections::hash_map::Entry;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

const MAX_PENDING: usize = 10_000;

/// Address of a Python object that `State` keeps alive, so the address stays unique.
type Key = usize;
/// A place in a code object: the code and the offset of an instruction.
type At = (Key, u32);
/// (exception class, where it was raised, what stopped it and where, the class that was caught there)
type SwallowKey = (Key, At, Stop, At, Key);
/// In `co_flags` of an `async def` function.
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
    raised: (Py<PyAny>, u32),
    stop: Stop,
    caught: (Py<PyAny>, u32),
    caught_type: Py<PyAny>,
    tally: Tally,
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
    raised: At,
    mine: bool, // has it been in the user's code? Not (yet) if a library made it from one that has
    flight: Flight,
    fate: Fate,
    behind: Vec<(usize, u64)>, // the followed exceptions that led to it: address and seq
    message: Option<String>,
    test: Option<Arc<str>>, // the test it was raised in
    logged: bool,           // has something printed or logged its traceback?
    complained: bool,       // did asyncio log it because nobody else took care of it?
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
    seq: u64,
    test: Option<Arc<str>>,           // the test that is running, under pytest
    exit: Option<(usize, Py<PyAny>)>, // a SystemExit on its way out: its address and its code
}

impl State {
    fn enter(&mut self, code: Key) {
        let frames = self.threads.entry(thread_key()).or_default();
        *frames.depth.entry(code).or_insert(0) += 1;
        frames.starts.push(Instant::now());
    }

    fn leave(&mut self, code: Key) {
        let now = Instant::now();
        let frames = self.threads.entry(thread_key()).or_default();
        let Some(started) = frames.starts.pop() else { return };
        let depth = frames.depth.entry(code).or_insert(1);
        *depth = depth.saturating_sub(1);
        if *depth == 0 {
            *self.spent.entry(code).or_insert(0.0) += now.duration_since(started).as_secs_f64();
        }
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
        let Some(p) = self.pending.remove(&key) else { return };
        let (stop, at, as_type) = match p.fate {
            _ if !p.mine => return,
            Fate::Caught { at, as_type } => (Stop::Handler, at, as_type),
            Fate::Flying(Flight { at, coroutine: true }) => (Stop::Task, at, p.exc_type),
            Fate::Returned(how, at) => (how, at, p.exc_type),
            _ => return,
        };
        let key = (p.exc_type, p.raised, stop, at, as_type);
        let tally = self.settled.entry(key).or_insert_with(|| Tally {
            first: u64::MAX,
            count: 0,
            message: String::new(),
            logged: false,
            tests: FxHashMap::default(),
        });
        tally.count += 1;
        tally.logged |= p.logged;
        if p.seq < tally.first {
            tally.first = p.seq; // they are settled in any order
            tally.message = p.message.unwrap_or_default();
        }
        if let Some(test) = p.test {
            let first = tally.tests.entry(test).or_insert(p.seq);
            *first = p.seq.min(*first);
        }
    }

    fn object(&self, py: Python<'_>, key: Key) -> Py<PyAny> {
        match (self.codes.get(&key), self.kept.get(&key)) {
            (Some((obj, _)), _) | (None, Some(obj)) => obj.clone_ref(py),
            (None, None) => py.None(),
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

fn is_coroutine(code: &Bound<'_, PyAny>) -> bool {
    code.getattr(intern!(code.py(), "co_flags"))
        .and_then(|flags| flags.extract::<u32>())
        .is_ok_and(|flags| flags & CO_COROUTINE != 0)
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
    roots: Roots,
    timing: bool,
    pub watching: AtomicBool,
    disable: Py<PyAny>,
    control_flow: Py<PyAny>,
    state: Mutex<State>,
}

impl Monitor {
    pub fn new(roots: Roots, timing: bool, disable: Py<PyAny>, control_flow: Py<PyAny>) -> Self {
        Monitor {
            roots,
            timing,
            watching: AtomicBool::new(true),
            disable,
            control_flow,
            state: Mutex::new(State::default()),
        }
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
        self.state().test = name.map(Arc::from);
    }

    /// The code of the SystemExit that ended the program, if one did.
    pub fn exit_code(&self, py: Python<'_>) -> Option<Py<PyAny>> {
        self.state().exit.as_ref().map(|(_, code)| code.clone_ref(py))
    }

    /// Start following an exception if it is in the user's code, or if a library made it from one
    /// that is being followed (`raise PluginError(...) from e`).
    fn start_following(&self, code: &Bound<'_, PyAny>, offset: u32, exc: &Bound<'_, PyAny>, key: usize) {
        if self.is_control_flow(exc) {
            return;
        }
        let mine = self.is_mine(code);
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
        let coroutine = is_coroutine(code);
        let mut st = self.state();
        let raised = (st.keep(code), offset);
        let flight = Flight { at: raised, coroutine };
        let new = Pending {
            exc_type: st.keep(&exc_type),
            origin: origin.as_ref().map_or(raised.0, |c| st.keep(c)),
            raised,
            mine,
            flight,
            fate: Fate::Flying(flight),
            behind,
            message: None,
            test: st.test.clone(),
            logged: false,
            complained: false,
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
        let (mine, coroutine) = (self.is_mine(code), is_coroutine(code));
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
        let always = matches!(hook, Hook::Gather | Hook::Asked | Hook::Worker | Hook::Subprocess);
        if always || !self.state().pending.is_empty() {
            let _ = self.notice(py, hook);
        }
    }

    fn notice(&self, py: Python<'_>, hook: Hook) -> PyResult<()> {
        let frame = py.import("sys")?.call_method1("_getframe", (0,))?;
        let args = frame.getattr("f_locals")?;
        match hook {
            Hook::Traceback => {
                if !args.get_item("exc_traceback")?.is_none() {
                    self.logged(&args.get_item("exc_value")?);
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
                        if traceback(&exc).is_some() {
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
                    let at = callback.getattr("__code__").map(|code| (self.state().keep(&code), 0));
                    self.returned(&value, Stop::Callback, at.ok().or_else(|| self.caught_at(&value)));
                }
            }
            Hook::Complaint => {
                let exc = args.get_item("context")?.call_method1("get", ("exception",))?;
                if let Some(p) = self.state().pending.get_mut(&(exc.as_ptr() as usize)) {
                    if p.flight.coroutine && !matches!(p.fate, Fate::Caught { .. }) {
                        (p.fate, p.complained) = (Fate::Flying(p.flight), true);
                    }
                }
            }
            Hook::Worker => self.unwatched("worker process".into(), &frame)?,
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
        let key = exc.as_ptr() as usize;
        let exc_type = exc.get_type().as_ptr() as Key;
        let mut st = self.state();
        let mut todo: Vec<(usize, u64)> = match st.pending.get(&key) {
            Some(p) if p.exc_type == exc_type => vec![(key, p.seq)],
            _ => return,
        };
        while let Some((k, seq)) = todo.pop() {
            let p = st.pending.get_mut(&k).filter(|p| p.seq == seq);
            if let Some(p) = p.filter(|p| !p.logged && !p.complained) {
                p.logged = true;
                todo.extend(&p.behind);
            }
        }
    }

    /// Settle every exception still being followed and return what was recorded, as plain data.
    pub fn take(&self, py: Python<'_>) -> PyResult<Records> {
        let (codes, calls, settled, unwatched) = {
            let mut st = self.state();
            let keys: Vec<usize> = st.pending.keys().copied().collect();
            for key in keys {
                st.settle(key);
            }
            let mut settled: Vec<_> = st.settled.iter().collect();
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
                .map(|(&(exc_type, raised, stop, caught, caught_type), tally)| Settled {
                    exc_type: st.object(py, exc_type),
                    raised: (st.object(py, raised.0), raised.1),
                    stop,
                    caught: (st.object(py, caught.0), caught.1),
                    caught_type: st.object(py, caught_type),
                    tally: tally.clone(),
                })
                .collect();
            let unwatched: Vec<(String, Py<PyAny>, u32, u64)> = st
                .unwatched
                .iter()
                .map(|((what, at), count)| (what.clone(), st.object(py, at.0), at.1, *count))
                .collect();
            (codes, calls, settled, unwatched)
        };
        let mut lines = Lines::default();
        let mut records = Records::default();
        for code in &codes {
            records.files.insert(info(code.bind(py))?.0);
        }
        for (what, code, offset, count) in unwatched {
            let started = lines.place(code.bind(py), offset)?;
            records.unwatched.push(Unwatched { what, count, started });
        }
        for (code, calls, seconds) in &calls {
            let code = code.bind(py);
            // named functions only: not module bodies, lambdas or generator expressions
            if !code.getattr("co_name")?.extract::<String>()?.starts_with('<') {
                let (file, function, line) = info(code)?;
                records.ran.push(Ran {
                    place: Place { file, line, function },
                    calls: *calls,
                    seconds: *seconds,
                });
            }
        }
        for s in settled {
            let mut tests: Vec<_> = s.tally.tests.iter().collect();
            tests.sort_by_key(|(_, first)| **first);
            let caught = lines.place(s.caught.0.bind(py), s.caught.1)?;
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
                raised: lines.place(s.raised.0.bind(py), s.raised.1)?,
                stop: match s.stop {
                    Stop::Handler if is_with(s.caught.0.bind(py), s.caught.1).unwrap_or(false) => Stop::With,
                    stop => stop,
                },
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
    /// `os.fork()` is about to run: the child is a process nobody watches. `multiprocessing` forks
    /// too, but `BaseProcess.start` has counted that one.
    fn before_fork(&self, py: Python<'_>) {
        if !self.watching.load(Ordering::Relaxed) {
            return;
        }
        let _ = py.import("sys").and_then(|sys| {
            let frame = sys.call_method1("_getframe", (0,))?;
            if self.is_mine(&frame.getattr("f_code")?) {
                self.unwatched("forked process".into(), &frame)?;
            }
            Ok(())
        });
    }

    fn on_start(&self, py: Python<'_>, code: &Bound<'_, PyAny>, _offset: &Bound<'_, PyAny>) -> Py<PyAny> {
        match self.kind_once(code) {
            Kind::Mine if self.timing => {
                let key = code.as_ptr() as Key;
                let mut st = self.state();
                *st.calls.entry(key).or_insert(0) += 1;
                st.enter(key);
                py.None()
            }
            Kind::Hook(hook) => {
                self.hooked(py, hook);
                py.None()
            }
            _ => self.disable.clone_ref(py), // no more of these from this function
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
        self.state().leave(code.as_ptr() as Key);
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
        let key = exc.as_ptr() as usize;
        let origin = self.state().pending.get(&key).map(|p| p.origin);
        if let Some(origin) = origin {
            let tb = traceback(exc);
            let innermost = tb.as_ref().and_then(innermost_code);
            let same =
                tb.as_ref().is_some_and(has_next) && innermost.as_ref().is_some_and(|c| c.as_ptr() as Key == origin);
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

/// Is the handler at this offset the end of a `with` block? The first instruction of a handler is
/// always the same, and the second one tells.
fn is_with(code: &Bound<'_, PyAny>, offset: u32) -> PyResult<bool> {
    let codes = code.py().import("opcode")?.getattr("opmap")?;
    let second = code.getattr("co_code")?.get_item(offset + 2)?;
    second.eq(codes.get_item("WITH_EXCEPT_START")?)
}

/// Finds the line of an instruction, with each code object's `co_lines()` read once.
#[derive(Default)]
struct Lines(FxHashMap<Key, Vec<(usize, usize, Option<usize>)>>);

impl Lines {
    fn place(&mut self, code: &Bound<'_, PyAny>, offset: u32) -> PyResult<Place> {
        let (file, function, first) = info(code)?;
        let table = match self.0.entry(code.as_ptr() as Key) {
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
            .find(|(_, end, line)| *end > offset as usize && line.is_some())
            .and_then(|(_, _, line)| *line)
            .unwrap_or(first);
        Ok(Place { file, line, function })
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
