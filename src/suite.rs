//! `pytest --hushed`: watch the tests run, and report in which of them each error was swallowed.
//! The plugin that calls this is the Python package `pytest_hushed`.
//!
//! With pytest-xdist the tests run in worker processes. Each of them has a `Suite` of its own and
//! sends what it recorded to the main process, which merges it and reports.

use crate::baseline::Baseline;
use crate::judge::{Judge, Rules, RunResult};
use crate::records::Records;
use crate::tracer::{self, Watch};
use crate::{auto, cli, paths, report};
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Instant;

#[pyclass(frozen, module = "hushed._native")]
pub struct Suite {
    watch: Watch,
    started: Instant,
    rules: Rules,
    show_all: bool,
    json: Option<String>,
    new_baseline: Option<String>,
    others: Mutex<Records>, // of the worker processes, and the tests that ran in this one
}

#[pymethods]
impl Suite {
    /// Start watching the code in `folders`.
    #[new]
    #[pyo3(signature = (folders, *, strict, show_all, json, baseline, write_baseline))]
    fn new(
        py: Python<'_>,
        folders: Vec<String>,
        strict: bool,
        show_all: bool,
        json: Option<String>,
        baseline: Option<String>,
        write_baseline: Option<String>,
    ) -> PyResult<Suite> {
        auto::cancel(py); // importing hushed to get here started watching
        paths::check(&folders).map_err(PyValueError::new_err)?;
        let baseline = baseline.as_deref().map(Baseline::read).transpose();
        let baseline = baseline.map_err(|e| PyValueError::new_err(e.replace("--write", "--hushed-write")))?;
        let watch = Watch::start(py, &folders, false)?;
        watch.monitor.get().set_test(None);
        Ok(Suite {
            watch,
            started: Instant::now(),
            rules: Rules { strict, baseline },
            show_all,
            json: json.map(|f| paths::absolute(&f)),
            new_baseline: write_baseline.map(|f| paths::absolute(&f)),
            others: Mutex::default(),
        })
    }

    /// The test that runs from now on, or None when none does. `file` is the test's own file, unless
    /// that is the code it tests, as for a doctest.
    #[pyo3(signature = (name, file=None))]
    fn test(&self, name: Option<String>, file: Option<&str>) {
        self.watch.monitor.get().set_test(name);
        if let Some(file) = file {
            self.others().tests.insert(paths::normcase(file));
        }
    }

    /// Stop watching without a report.
    fn cancel(&self, py: Python<'_>) {
        self.watch.cancel(py);
    }

    /// Stop watching and return what was recorded, for `merge` in the main process.
    fn export(&self, py: Python<'_>) -> PyResult<String> {
        serde_json::to_string(&self.records(py)?).map_err(|e| PyValueError::new_err(e.to_string()))
    }

    fn merge(&self, records: &str) -> PyResult<()> {
        let records = serde_json::from_str(records).map_err(|e| PyValueError::new_err(e.to_string()))?;
        self.others().merge(records);
        Ok(())
    }

    /// Stop watching, write the files that were asked for, and return how many errors were
    /// swallowed and the lines of the report, each a list of (text, style). `lost` is the number of
    /// worker processes that crashed, `unicode` whether the report can use its symbols.
    fn finish(
        &self,
        py: Python<'_>,
        exit_code: i32,
        lost: usize,
        unicode: bool,
    ) -> PyResult<(usize, Vec<report::Line>)> {
        let records = self.records(py)?;
        let mut result = RunResult::new("pytest", false);
        result.suite = true;
        result.lost_workers = lost;
        result.seconds = self.started.elapsed().as_secs_f64();
        if exit_code != 0 {
            (result.status, result.exit_code) = ("exit", exit_code);
        }
        Judge::new(py, self.watch.roots(), &self.rules).fill(&mut result, &records, None, false);
        let mut lines = report::suite(&result, self.show_all, unicode);
        let written = cli::write_files(&result, self.json.as_deref(), self.new_baseline.as_deref())
            .map_err(PyValueError::new_err)?;
        lines.extend(written.map(|message| vec![(message, "")]));
        let hidden = result.swallowed.iter().filter(|s| s.hidden).count();
        Ok((hidden, lines))
    }
}

impl Suite {
    fn others(&self) -> MutexGuard<'_, Records> {
        self.others.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Stop watching and return everything that was recorded, here and in the worker processes.
    fn records(&self, py: Python<'_>) -> PyResult<Records> {
        self.watch.stop(py);
        let mut records = self.watch.records(py)?;
        records.merge(std::mem::take(&mut *self.others()));
        Ok(records)
    }
}

/// Is `hushed run` watching this process already?
#[pyfunction]
pub fn running() -> bool {
    tracer::RUNNING.load(std::sync::atomic::Ordering::Relaxed)
}
