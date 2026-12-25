//! File paths: which files are the user's code, and short names to show for them.

use serde::{Deserialize, Serialize};
use std::path::{Component, Path};

/// Python's `os.path.normcase`: lower case with backslashes on Windows, unchanged elsewhere.
pub fn normcase(path: &str) -> String {
    if cfg!(windows) {
        path.replace('/', "\\").to_lowercase()
    } else {
        path.to_owned()
    }
}

/// `path` made absolute against the current directory, like `os.path.abspath`.
pub fn absolute(path: &str) -> String {
    std::path::absolute(path)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| path.to_owned())
}

/// Can this be a file that the program named relative to the folder it was in, as in `compile(text, "config.py",
/// "exec")`? Code can also have a name that isn't one: `<string>`.
pub fn is_relative(name: &str) -> bool {
    !name.starts_with('<') && Path::new(name).is_relative()
}

/// The path of such a file, or of a module in such a zip file, if it is there.
pub fn find(name: &str) -> Option<String> {
    let is_there = is_relative(name) && Path::new(name).ancestors().any(Path::is_file);
    is_there.then(|| absolute(name))
}

/// `path` with all links followed. On Windows Python doesn't follow them, so there it's `None`.
fn real(path: &str) -> Option<String> {
    let real = cfg!(unix).then(|| std::fs::canonicalize(path).ok())??;
    Some(real.to_string_lossy().into_owned())
}

/// The folder that holds a file.
pub fn folder(file: &str) -> Option<String> {
    Path::new(file).parent().map(|p| p.to_string_lossy().into_owned())
}

/// Where `python script.py` first looks for what the script imports: next to the script, or next to
/// the file it links to.
pub fn import_folder(script: &str) -> Option<String> {
    folder(real(script).as_deref().unwrap_or(script))
}

/// The folders whose code is watched when a script runs: its own, and the one it imports from.
pub fn folders(script: &str) -> Vec<String> {
    folder(script).into_iter().chain(import_folder(script)).collect()
}

fn components(path: &str) -> Vec<String> {
    Path::new(path)
        .components()
        .filter(|c| !matches!(c, Component::CurDir))
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect()
}

/// A folder, or a single file, as the prefix of the paths in it.
fn as_prefix(path: &str) -> String {
    let mut p = normcase(&absolute(path));
    if !p.ends_with(std::path::MAIN_SEPARATOR) && !Path::new(path).is_file() {
        p.push(std::path::MAIN_SEPARATOR);
    }
    p
}

/// Folders the user named have to exist: a typo would leave code unwatched without a word.
pub fn check(folders: &[String]) -> Result<(), String> {
    match folders.iter().find(|f| !Path::new(f).exists()) {
        Some(folder) => Err(format!("can't watch '{folder}': no such folder")),
        None => Ok(()),
    }
}

/// What cloudpickle, and with it joblib, calls the file of a function that it sends to another process
/// by value: one of the script itself, or one that is inside another function.
pub const BY_VALUE: &str = "<dynamic-code>";

/// The folders whose code is watched (`mine`) and the ones that are not (`skip`: the standard
/// library and hushed itself). Installed packages aren't either: they are in a folder with a known name.
#[derive(Clone, Serialize, Deserialize)]
pub struct Roots {
    mine: Vec<String>,
    skip: Vec<String>,
}

/// Folders as path prefixes, each under its own name and, if it differs, its real one. On Unix Python
/// resolves symlinks in the script's folder for `sys.path[0]`, so the modules a script imports can
/// carry a path the script itself doesn't (`/var/...` and `/private/var/...` on macOS).
fn as_prefixes(folders: &[String]) -> Vec<String> {
    let mut prefixes = Vec::new();
    for folder in folders {
        for path in [Some(folder.clone()), real(folder)].into_iter().flatten() {
            let prefix = as_prefix(&path);
            if !prefixes.contains(&prefix) {
                prefixes.push(prefix);
            }
        }
    }
    prefixes
}

impl Roots {
    pub fn new(mine: &[String], skip: &[String]) -> Self {
        Roots {
            mine: as_prefixes(mine),
            skip: as_prefixes(skip),
        }
    }

    /// The innermost folder decides: a virtual environment can be inside a watched folder, and a
    /// folder that is watched because the user named it can be inside `site-packages`.
    pub fn is_mine(&self, filename: &str) -> bool {
        if filename == BY_VALUE {
            return true; // `Monitor::find_files` finds out whose it really is
        }
        let path = normcase(filename);
        self.mine.iter().any(|root| {
            path.strip_prefix(root.as_str())
                .is_some_and(|rest| !rest.contains("site-packages") && !rest.contains("dist-packages"))
                && !self
                    .skip
                    .iter()
                    .any(|s| s.len() > root.len() && path.starts_with(s.as_str()))
        })
    }

    /// The path relative to the first watched or library folder that holds it, else the file name.
    /// Installed packages start at the package's name, so they read the same on every system.
    pub fn display(&self, filename: &str) -> String {
        let parts = components(&absolute(filename));
        let installed = parts.iter().rposition(|p| p == "site-packages" || p == "dist-packages");
        if let Some(i) = installed.filter(|i| i + 1 < parts.len()) {
            return parts[i + 1..].join("/");
        }
        for root in self.mine.iter().chain(&self.skip) {
            let root = components(root);
            if parts.len() > root.len() && parts.iter().zip(&root).all(|(a, b)| normcase(a) == normcase(b)) {
                return parts[root.len()..].join("/");
            }
        }
        Path::new(filename)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| filename.to_owned())
    }
}
