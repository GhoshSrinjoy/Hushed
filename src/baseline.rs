//! A baseline: the errors you know about and accept for now, so that only new ones count.
//!
//! It names an error by its type and the functions that raised and caught it. Line numbers and
//! messages are left out, because every edit moves the first and every run can change the second.

use crate::judge::{Location, Swallowed};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct Function {
    file: String,
    function: String,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct Known {
    caught: Function, // first, so the file is sorted by the code to fix
    raised: Function,
    #[serde(rename = "type")]
    exc_type: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Baseline {
    tool: String,
    baseline: BTreeSet<Known>,
}

impl Function {
    fn of(at: &Location) -> Self {
        Function {
            file: at.file.clone(),
            function: at.function.clone(),
        }
    }
}

impl Known {
    fn of(s: &Swallowed) -> Self {
        Known {
            caught: Function::of(&s.caught),
            raised: Function::of(&s.raised),
            exc_type: s.exc_type.clone(),
        }
    }
}

impl Baseline {
    /// Every error that this report lists: swallowed, returned as a result, or caught by code that can't be read.
    pub fn of(swallowed: &[Swallowed]) -> Self {
        Baseline {
            tool: "hushed".into(),
            baseline: swallowed.iter().filter(|s| s.is_listed()).map(Known::of).collect(),
        }
    }

    pub fn read(file: &str) -> Result<Self, String> {
        let hint = "write one with --write-baseline";
        let text = std::fs::read_to_string(file).map_err(|e| format!("can't read the baseline {file}: {e}; {hint}"))?;
        serde_json::from_str(&text).map_err(|e| format!("{file} is not a hushed baseline ({e}); {hint}"))
    }

    pub fn write(&self, file: &str) -> Result<(), String> {
        let text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(file, text + "\n").map_err(|e| format!("can't write {file}: {e}"))
    }

    pub fn len(&self) -> usize {
        self.baseline.len()
    }

    pub fn accepts(&self, s: &Swallowed) -> bool {
        self.baseline.contains(&Known::of(s))
    }
}
