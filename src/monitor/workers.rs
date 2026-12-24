//! The processes a program starts. The one that reports has a folder for them, and each of them
//! leaves its records there, under an id it was given.
//!
//! - A `multiprocessing` worker finds its id in the `_config` of its process object. What is in there
//!   is a `Ticket`: when the new process unpickles it, hushed starts watching that process.
//! - A forked child has the monitor already, and starts afresh.
//!
//! A pool kills its workers once it has the results, so the records can't wait for the end of the
//! process. An outcome that wasn't known yet is written down at once. Counts and times follow before
//! a result is sent and every now and then, so that writing takes only a small part of the time.

use super::{info, thread_key, At, Kind, Lines, Monitor, State, ELSEWHERE};
use crate::auto;
use crate::hooks::Hook;
use crate::paths::{self, Roots, BY_VALUE};
use crate::records::{Child, Place, Records};
use crate::tracer::Watch;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyTuple, PyWeakrefMethods, PyWeakrefReference};
use rustc_hash::FxHashSet;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{BufRead, BufReader, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};
use std::{fs, io, process};

const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Where the ticket is in the `_config` of a process object.
const KEY: &str = "hushed";
/// The file in the folder of a run that says which test is running.
const TEST: &str = "test";

/// How long a child process relies on what it read there. Between two tests, pytest itself needs longer
/// than that, but a loop can have many errors in this time.
const TEST_IS_KNOWN: Duration = Duration::from_micros(50);

/// Where the processes of a run leave their records.
#[derive(Default)]
pub(super) struct Folder {
    path: Option<PathBuf>, // made when the first of them starts
    ids: u64,              // how many this process has given
    test: Option<Handy>,   // the file that says which test is running
}

impl Folder {
    fn test(&mut self) -> Option<&mut Handy> {
        let path = self.path.as_ref()?.join(TEST);
        Some(self.test.get_or_insert_with(|| Handy::new(path)))
    }
}

/// A file that is needed again and again.
struct Handy {
    path: PathBuf,
    open: Option<File>,
}

impl Handy {
    fn new(path: PathBuf) -> Self {
        Handy { path, open: None }
    }

    /// Read or write it from the start. Opening and closing take much longer than that on Windows, so
    /// the file stays open there. Elsewhere they take no time, and a program that closes all files, to
    /// become a daemon, would get the number of this one for its own.
    fn with<T>(&mut self, act: impl FnOnce(&mut File) -> io::Result<T>) -> io::Result<T> {
        let mut file = match self.open.take() {
            Some(mut file) => {
                file.rewind()?;
                file
            }
            None => {
                let mut how = File::options();
                how.read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(&self.path)?
            }
        };
        let result = act(&mut file);
        self.open = cfg!(windows).then_some(file);
        result
    }
}

/// The records of a child process, for the one that reports. They are written again and again, over
/// what is in two files that take turns: when the process is killed meanwhile, one of them is whole.
pub(super) struct Diary {
    files: [Handy; 2],
    lines: Lines,
    begun: Instant,
    written: u32,    // how many times
    spent: Duration, // on that
}

impl Diary {
    fn save(&mut self, records: &Records) -> io::Result<()> {
        let mut text = format!("{}\n", self.written).into_bytes();
        serde_json::to_writer(&mut text, records)?;
        writeln!(text, "\n{}", self.written)?;
        self.files[self.written as usize % 2].with(|file| file.write_all(&text))
    }

    /// The last records in these files that are whole.
    fn read(path: &Path) -> Option<Records> {
        let read = |turn| {
            let text = fs::read(numbered(path, turn)).ok()?;
            let mut lines = text.split(|byte| *byte == b'\n');
            let (first, records, last) = (lines.next()?, lines.next()?, lines.next()?);
            let version: u32 = std::str::from_utf8(first).ok()?.parse().ok()?;
            let records = serde_json::from_slice(records).ok()?;
            (first == last).then_some((version, records))
        };
        let versions = [read(0), read(1)].into_iter().flatten();
        versions.max_by_key(|(version, _)| *version).map(|(_, records)| records)
    }
}

fn numbered(path: &Path, turn: usize) -> PathBuf {
    path.with_extension(turn.to_string())
}

/// Why a child process writes down its records.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum When {
    Begin,
    News,     // something had an outcome that wasn't known yet
    Soon,     // it sends something, maybe a result after which it is killed, or a function runs for the first time
    Sometime, // counts and times have changed
    End,
}

/// What a new process needs to know to be watched like the one that starts it.
#[derive(Serialize, Deserialize)]
struct Orders {
    version: String,
    id: String,
    folder: PathBuf,
    roots: Roots,
    timing: bool,
    has_tests: bool,
}

/// Travels to a new process along with its process object.
#[pyclass(frozen, module = "hushed._native")]
pub struct Ticket {
    id: String,
    orders: String, // as JSON
}

#[pymethods]
impl Ticket {
    /// Unpickling it runs this code and leaves None. The new process must not notice if that fails.
    fn __reduce__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyTuple>> {
        let names = PyDict::new(py);
        names.set_item("orders", &self.orders)?;
        let code = "try:\n    from hushed._native import follow\n    follow(orders)\nexcept Exception:\n    pass\n";
        (py.import("builtins")?.getattr("exec")?, (code, names)).into_pyobject(py)
    }
}

/// The id that this `multiprocessing` process was given.
pub(super) fn id_of(process: &Bound<'_, PyAny>) -> PyResult<String> {
    let ticket = process.getattr("_config")?.get_item(KEY)?;
    Ok(ticket.cast::<Ticket>()?.get().id.clone())
}

/// Watch this process too: called by the `Ticket` it was given. When that isn't possible, there are
/// no records of it, and the report says so.
#[pyfunction]
pub fn follow(py: Python<'_>, orders: &str) -> PyResult<()> {
    let Ok(orders) = serde_json::from_str::<Orders>(orders) else {
        return Ok(());
    };
    let copied = orders.id.starts_with(&format!("{}-", process::id())); // the ticket was, in the process that made it
    if copied || orders.version != VERSION {
        return Ok(());
    }
    auto::cancel(py); // importing hushed to get here may have started watching
    let watch = Watch::begin(py, orders.roots, orders.timing)?;
    let monitor = watch.monitor.bind(py);
    monitor.get().has_tests.store(orders.has_tests, Ordering::Relaxed);
    monitor.get().folder().path = Some(orders.folder);
    monitor.get().is_now_child(Some(orders.id));
    py.import("atexit")?
        .call_method1("register", (monitor.getattr("end")?,))?;
    monitor.get().write(py, When::Begin);
    Ok(())
}

impl Monitor {
    fn folder(&self) -> MutexGuard<'_, Folder> {
        self.folder.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// An id for a process that is about to start. None if it can't leave any records.
    fn new_id(&self) -> Option<String> {
        if auto::switched_off("HUSHED_WORKERS") {
            return None;
        }
        let (is_new, ids) = {
            let mut folder = self.folder();
            let is_new = folder.path.is_none();
            if is_new {
                folder.path = Some(new_folder().ok()?);
            }
            folder.ids += 1;
            (is_new, folder.ids)
        };
        if is_new {
            self.tell_test();
        }
        Some(format!("{}-{ids}", process::id()))
    }

    /// Note down which test is running, for the other processes of this run. A server or a pool can
    /// outlive the test that started it.
    pub(super) fn tell_test(&self) {
        if !self.has_tests.load(Ordering::Relaxed) {
            return;
        }
        let name = self.state().test.clone();
        let line = format!("{}\n", name.as_deref().unwrap_or_default());
        if let Some(file) = self.folder().test() {
            // in one go, over what is there: someone may be reading it
            let _ = file.with(|file| file.write_all(line.as_bytes()));
        }
    }

    /// In a child process: look which test is running.
    pub(super) fn ask_for_test(&self) {
        if !self.is_child.load(Ordering::Relaxed) || !self.has_tests.load(Ordering::Relaxed) {
            return;
        }
        let now = Instant::now();
        let seen = self.state().test_seen;
        if seen.is_some_and(|seen| now.duration_since(seen) < TEST_IS_KNOWN) {
            return;
        }
        let mut line = Vec::new();
        if let Some(file) = self.folder().test() {
            let _ = file.with(|file| BufReader::new(file).read_until(b'\n', &mut line));
        }
        let mut st = self.state();
        st.test_seen = Some(now);
        if line.pop() != Some(b'\n') {
            return; // there is no such file, or it isn't complete yet
        }
        let name = String::from_utf8_lossy(&line);
        if st.test.as_deref().unwrap_or_default() != name {
            st.test = Some(name).filter(|name| !name.is_empty()).map(Arc::from);
        }
    }

    /// `multiprocessing` is starting this process.
    pub(super) fn starts_worker(
        &self,
        py: Python<'_>,
        process: &Bound<'_, PyAny>,
        frame: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let config = process.getattr("_config")?;
        let ticket = self.new_id().and_then(|id| {
            let orders = Orders {
                version: VERSION.to_owned(),
                id: id.clone(),
                folder: self.folder().path.clone()?,
                roots: self.roots.clone(),
                timing: self.timing,
                has_tests: self.has_tests.load(Ordering::Relaxed),
            };
            let orders = serde_json::to_string(&orders).ok()?;
            Some(Ticket { id, orders })
        });
        let Some(ticket) = ticket else {
            let _ = config.del_item(KEY); // a process passes its own `_config` on
            return self.unwatched("worker process".into(), frame);
        };
        let id = ticket.id.clone();
        config.set_item(KEY, Bound::new(py, ticket)?)?;
        self.expect(py, id, "worker process", frame)
    }

    /// The program starts a process that will leave its own records.
    fn expect(&self, py: Python<'_>, id: String, what: &'static str, frame: &Bound<'_, PyAny>) -> PyResult<()> {
        let at = self.at(&self.user_frame(frame)?)?;
        self.state().started.push((id, what, at));
        self.write(py, When::News);
        Ok(())
    }

    /// An error was raised in this code. When that is `BaseProcess.start`, there is no process.
    pub(super) fn may_not_start(&self, py: Python<'_>, code: &Bound<'_, PyAny>) {
        let kind = self.state().codes.get(&(code.as_ptr() as usize)).map(|(_, kind)| *kind);
        if kind != Some(Kind::Hook(Hook::Worker)) {
            return;
        }
        let process = py
            .import("sys")
            .and_then(|sys| sys.call_method1("_getframe", (0,)))
            .and_then(|frame| frame.getattr("f_locals")?.get_item("self"));
        if let Ok(id) = process.and_then(|process| id_of(&process)) {
            self.state().started.retain(|(started, ..)| *started != id);
        }
    }

    /// `os.fork()` is about to run. Find an id for the child: `BaseProcess.start` has given one to
    /// those that `multiprocessing` forks.
    pub(super) fn forks(&self, py: Python<'_>) -> PyResult<()> {
        self.state().forking.remove(&thread_key());
        let frame = py.import("sys")?.call_method1("_getframe", (0,))?;
        let mut next = frame.clone();
        while !next.is_none() {
            if self.kind(&next.getattr("f_code")?, |_| true) == Kind::Hook(Hook::Worker) {
                let id = id_of(&next.getattr("f_locals")?.get_item("self")?)?;
                self.state().forking.insert(thread_key(), (id, true));
                return Ok(());
            }
            next = next.getattr("f_back")?;
        }
        let by_user = self.is_mine(&frame.getattr("f_code")?);
        match self.new_id() {
            Some(id) => {
                self.state().forking.insert(thread_key(), (id.clone(), by_user));
                if by_user {
                    self.expect(py, id, "forked process", &frame)?;
                }
            }
            None if by_user => self.unwatched("forked process".into(), &frame)?,
            None => {} // a library's processes are its own business, unless something happens there
        }
        Ok(())
    }

    /// This is a child that was just forked. What was recorded until now is its parent's to tell.
    pub(super) fn is_forked(&self, py: Python<'_>) {
        let (id, before) = {
            let mut st = self.state();
            (st.forking.remove(&thread_key()), st.start_afresh())
        };
        drop(before); // without holding the lock: it has Python objects in it
        let begin = matches!(id, Some((_, true)));
        let watched = id.is_some();
        self.is_now_child(id.map(|(id, _)| id));
        if begin {
            self.write(py, When::Begin);
        }
        if !watched {
            self.stop(py);
        }
    }

    fn is_now_child(&self, id: Option<String>) {
        self.is_child.store(true, Ordering::Relaxed);
        let folder = self.folder().path.clone();
        if let Ok(mut diary) = self.diary.try_lock() {
            *diary = id.zip(folder).map(|(id, folder)| Diary {
                files: [0, 1].map(|turn| Handy::new(numbered(&folder.join(format!("{id}_{}", process::id())), turn))),
                lines: Lines::default(),
                begun: Instant::now(),
                written: 0,
                spent: Duration::ZERO,
            });
        }
    }

    /// In a child process: write down what was recorded so far, if it is worth the time now.
    pub(super) fn write(&self, py: Python<'_>, when: When) {
        if !self.is_child.load(Ordering::Relaxed) {
            return;
        }
        let Ok(mut diary) = self.diary.try_lock() else {
            return; // another thread is doing it
        };
        let Some(diary) = diary.as_mut() else { return };
        let (changed, due) = {
            let st = self.state();
            (st.changed, st.due)
        };
        let (now, age) = (Instant::now(), diary.begun.elapsed());
        // the first ones don't have to be quick: on a busy computer each can take long, but costs little
        let worth_it = match when {
            When::Begin | When::End => true,
            When::News => diary.written < 1000 || diary.spent < age / 4,
            When::Soon => changed && (diary.written < 100 || diary.spent < age / 20),
            When::Sometime => changed && due.is_some_and(|due| now >= due),
        };
        if !worth_it {
            return;
        }
        self.state().changed = false;
        if let Ok(mut records) = self.records(py, &mut diary.lines) {
            records.done = when == When::End;
            let _ = diary.save(&records);
        }
        let took = now.elapsed();
        diary.spent += took;
        diary.written += 1;
        self.state().due = Some(Instant::now() + Duration::from_millis(10).max(took * 20));
    }

    /// In a child process: write down what became of these exceptions, at once if the process that
    /// reports doesn't know yet that such a thing happens.
    pub(super) fn write_news(&self, py: Python<'_>, exceptions: &[usize]) {
        if !self.is_child.load(Ordering::Relaxed) {
            return;
        }
        let mut news = false;
        {
            let mut st = self.state();
            st.changed = true;
            for key in exceptions {
                let found = st
                    .pending
                    .get(key)
                    .and_then(|p| Some((p.outcome()?, p.logged, p.test.clone())));
                news |= found.is_some_and(|found| st.news.insert(found));
            }
        }
        self.write(py, if news { When::News } else { When::Sometime });
    }

    /// What the processes of this run left behind, for the one that reports. This removes the folder.
    pub fn children(&self, py: Python<'_>) -> Vec<Child> {
        if self.is_child.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let folder = {
            let mut folder = self.folder();
            folder.test = None;
            folder.path.take()
        };
        let Some(folder) = folder else { return Vec::new() };
        let files = fs::read_dir(&folder).into_iter().flatten().flatten();
        let names: FxHashSet<PathBuf> = files.map(|file| file.path().with_extension("")).collect();
        let mut found = Vec::new();
        for path in names {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let Some((id, pid)) = name.split_once('_') else {
                continue;
            };
            // one that is still running can write both files while they are read
            let records = (0..5).find_map(|_| Diary::read(&path));
            if let (Some(records), Ok(pid)) = (records, pid.parse()) {
                let order = id.split_once('-').and_then(|(_, n)| n.parse::<u64>().ok());
                found.push(((order, pid), id.to_owned(), records));
            }
        }
        let _ = fs::remove_dir_all(&folder);
        found.sort_by_key(|(order, ..)| *order);
        found
            .into_iter()
            .map(|((_, pid), id, records): (_, _, Records)| Child {
                id,
                running: !records.done && is_running(py, pid),
                records,
            })
            .collect()
    }

    /// Remember the code of the functions that are running. Watching them starts with the next call.
    pub fn know_callers(&self, py: Python<'_>) -> PyResult<()> {
        let mut frame = py.import("sys")?.call_method1("_getframe", (0,))?;
        while !frame.is_none() {
            self.is_mine(&frame.getattr("f_code")?);
            frame = frame.getattr("f_back")?;
        }
        Ok(())
    }

    /// Find the files of the functions that were sent to another process by value. They are inside the
    /// code that ran here. What isn't there doesn't belong to the user.
    pub fn find_files<'r>(&self, py: Python<'_>, all: impl Iterator<Item = &'r mut Records>) -> PyResult<()> {
        let mut functions: Option<Vec<(Place, usize)>> = None; // with their first and last lines
        for records in all {
            for place in records.places().filter(|p| p.file == BY_VALUE) {
                let functions = match &mut functions {
                    Some(functions) => functions,
                    None => functions.insert(self.functions(py)?),
                };
                let found = functions.iter().find(|(f, last)| {
                    let name = f.function.rsplit('.').next();
                    (f.line..=*last).contains(&place.line)
                        && (f.function == place.function || name == Some(place.function.as_str()))
                });
                if let Some((f, _)) = found {
                    (place.file, place.function) = (f.file.clone(), f.function.clone());
                }
            }
            records
                .caught
                .retain(|c| c.raised.file != BY_VALUE && c.caught.file != BY_VALUE);
            records.ran.retain(|r| r.place.file != BY_VALUE);
            if records.files.remove(BY_VALUE) {
                let files = records
                    .ran
                    .iter()
                    .map(|r| &r.place)
                    .chain(records.caught.iter().map(|c| &c.raised));
                records.files.extend(files.map(|p| p.file.clone()));
            }
            for c in records
                .caught
                .iter_mut()
                .filter(|c| c.source.as_deref() == Some(BY_VALUE))
            {
                c.source = Some(c.caught.file.clone());
            }
        }
        Ok(())
    }

    /// Every function in the user's code that ran here, whether it was called or not: where it starts,
    /// and its last line.
    fn functions(&self, py: Python<'_>) -> PyResult<Vec<(Place, usize)>> {
        let mut todo: Vec<Py<PyAny>> = {
            let st = self.state();
            let mine = st.codes.values().filter(|(_, kind)| *kind == Kind::Mine);
            mine.map(|(code, _)| code.clone_ref(py)).collect()
        };
        let mut found = Vec::new();
        while let Some(code) = todo.pop() {
            let code = code.bind(py);
            for constant in code.getattr("co_consts")?.try_iter()? {
                let constant = constant?;
                if constant.get_type().is(code.get_type()) {
                    todo.push(constant.unbind());
                }
            }
            let (file, function, line) = info(code)?;
            let mut last = line;
            for range in code.call_method0("co_lines")?.try_iter()? {
                let (_, _, line): (usize, usize, Option<usize>) = range?.extract()?;
                last = last.max(line.unwrap_or(0));
            }
            if file != BY_VALUE && !function.ends_with("<module>") {
                found.push((Place { file, line, function }, last));
            }
        }
        // the innermost function first, and always in the same order
        found.sort_by(|(a, x), (b, y)| (x - a.line, &a.file, a.line).cmp(&(y - b.line, &b.file, b.line)));
        Ok(found)
    }

    /// For an error that a worker sent back: where it was raised there and which function of the pool
    /// caught it, and the object with the text of its traceback, which the pool adds to it.
    pub(super) fn sent(&self, exc: &Bound<'_, PyAny>) -> Option<((Place, Place), Py<PyWeakrefReference>)> {
        let cause = exc.getattr("__cause__").ok().filter(|cause| !cause.is_none())?;
        let class: String = cause.get_type().getattr("__name__").ok()?.extract().ok()?;
        if !class.ends_with("RemoteTraceback") {
            return None;
        }
        let text: String = cause.getattr("tb").ok()?.extract().ok()?;
        let exc_type: String = exc.get_type().getattr("__name__").ok()?.extract().ok()?;
        let places = ends(&text, &exc_type, |file| self.roots.is_mine(file))?;
        Some((places, PyWeakrefReference::new(&cause).ok()?.unbind()))
    }

    /// When the exception being followed at this address came from another process: is this that one?
    pub(super) fn is_followed(&self, exc: &Bound<'_, PyAny>) -> Option<bool> {
        let py = exc.py();
        let sent = {
            let st = self.state();
            let p = st.pending.get(&(exc.as_ptr() as usize))?;
            p.sent.as_ref()?.clone_ref(py)
        };
        let cause = exc.getattr("__cause__").ok()?;
        Some(sent.bind(py).upgrade().is_some_and(|sent| sent.is(&cause)))
    }
}

impl State {
    /// An error arrives from another process, where it was raised and caught in these places.
    pub(super) fn arrive(&mut self, exc_type: usize, (raised, caught): (Place, Place)) -> At {
        let raised = (self.elsewhere.insert_full(raised).0, ELSEWHERE);
        let caught = (self.elsewhere.insert_full(caught).0, ELSEWHERE);
        *self.arrived.entry((exc_type, raised, caught)).or_insert(0) += 1;
        raised
    }

    /// Forget what happened, but not the objects that are known by their addresses. Returns the rest.
    fn start_afresh(&mut self) -> State {
        let fresh = State {
            codes: std::mem::take(&mut self.codes),
            kept: std::mem::take(&mut self.kept),
            seq: self.seq,
            test: self.test.clone(),
            ..State::default()
        };
        std::mem::replace(self, fresh)
    }
}

/// A new folder for temporary files that nobody else can look into.
fn new_folder() -> io::Result<PathBuf> {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    let temp = paths::absolute(&std::env::temp_dir().to_string_lossy());
    let path = Path::new(&temp).join(format!("hushed-{}-{now}", process::id()));
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut fs::DirBuilder::new(), 0o700).create(&path)?;
    #[cfg(not(unix))]
    fs::create_dir(&path)?;
    Ok(path)
}

/// Has this process not ended yet? Only a fork can still be running when the program ends:
/// `multiprocessing` waits for its processes or kills them.
fn is_running(py: Python<'_>, pid: u32) -> bool {
    let check = || -> PyResult<bool> {
        let os = py.import("os")?;
        if let Ok(waitid) = os.getattr("waitid") {
            // a child that ended still has its pid until someone waits for it
            let flag = |name: &str| os.getattr(name)?.extract::<i32>();
            let options = flag("WEXITED")? | flag("WNOHANG")? | flag("WNOWAIT")?;
            if let Ok(ended) = waitid.call1((os.getattr("P_PID")?, pid, options)) {
                return Ok(ended.is_none());
            }
        }
        os.call_method1("kill", (pid, 0)).map(|_| true)
    };
    cfg!(unix) && check().unwrap_or(false)
}

/// The two ends of the traceback of an error of this type, as Python prints it: the innermost line of
/// the user's code, and the outermost line, where it was caught. The errors that led to it come first.
fn ends(text: &str, exc_type: &str, is_mine: impl Fn(&str) -> bool) -> Option<(Place, Place)> {
    let (mut inner, mut outer) = (None, None);
    let mut inside = false;
    let mut starts = true; // what looks like another traceback can be part of the error's message
    for line in text.lines() {
        // a group has a frame around it
        let line = line
            .strip_prefix("  + Exception Group ")
            .or_else(|| line.strip_prefix("  | "))
            .unwrap_or(line);
        if line.starts_with("Traceback (most recent call last)") && starts {
            (inner, outer, inside, starts) = (None, None, true, false);
        } else if inside && !line.starts_with(' ') {
            inside = false;
            let class = line.split(':').next().unwrap_or(line);
            if class.rsplit('.').next() != Some(exc_type) {
                inner = None;
            }
        } else if inside {
            let frame = line.strip_prefix("  File \"").and_then(|l| l.split_once("\", line "));
            let frame = frame.and_then(|(file, rest)| Some((file, rest.split_once(", in ")?)));
            if let Some((file, (number, function))) = frame {
                let place = number.parse().ok().map(|line| Place {
                    file: file.to_owned(),
                    line,
                    function: function.to_owned(),
                });
                if is_mine(file) {
                    inner.clone_from(&place);
                }
                outer = outer.or(place);
            }
        } else if line.starts_with("The above exception was the direct cause of")
            || line.starts_with("During handling of the above exception")
        {
            starts = true;
        }
    }
    inner.zip(outer)
}
