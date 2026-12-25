//! Static side: parse Python source with tree-sitter and describe its functions and `except` blocks.

use indexmap::IndexMap;
use pyo3::prelude::*;
use pyo3::types::PyBytes;
use serde::Serialize;
use std::collections::{BTreeSet, HashMap, HashSet};
use tree_sitter::{Node, Parser, Tree};

const BROAD: [&str; 2] = ["Exception", "BaseException"];
const TRACEBACK_CALLS: [&str; 6] = [
    "exception",
    "print_exc",
    "format_exc",
    "print_exception",
    "format_exception",
    "capture_exception",
];
const LOG_CALLS: [&str; 8] = ["error", "warning", "warn", "info", "debug", "critical", "fatal", "log"];
const SCOPES: [&str; 4] = [
    "function_definition",
    "class_definition",
    "decorated_definition",
    "lambda",
];
const CONSTANTS: [&str; 8] = [
    "string",
    "concatenated_string",
    "integer",
    "float",
    "true",
    "false",
    "none",
    "ellipsis",
];
const DECISIONS: [&str; 11] = [
    "if_statement",
    "elif_clause",
    "conditional_expression",
    "for_statement",
    "while_statement",
    "except_clause",
    "assert_statement",
    "case_clause",
    "for_in_clause",
    "if_clause",
    "boolean_operator",
];

/// The words the report uses for each verdict.
pub fn verdict_text(verdict: &str) -> &'static str {
    match verdict {
        "ignored" => "silently ignored",
        "printed" => "only printed the message; traceback lost",
        "logged-message" => "logged the message only; traceback lost",
        "logged" => "logged with traceback",
        "fallback" => "took a fallback path",
        _ => "re-raised",
    }
}

/// One `except` clause.
#[derive(Clone, Debug, Serialize)]
pub struct Handler {
    pub line: usize,
    pub scope: String,   // qualified name of the enclosing function, or "<module>"
    pub catches: String, // source text of the caught types; "" for a bare `except:`
    pub broad: bool,     // bare, `Exception` or `BaseException`
    pub verdict: &'static str,
    pub clause: String,
    pub accepts: Vec<String>, // the types its `# hushed: ignore` comment names, or "*" for all
    pub hides_errors: bool,
}

impl Handler {
    /// A handler for specific types expected that error, whatever it does with it. With `strict`
    /// it swallows the error too when it ignores it without a trace.
    pub fn swallows(&self, strict: bool) -> bool {
        match self.verdict {
            "ignored" => self.broad || strict,
            "printed" | "logged-message" | "fallback" => self.broad,
            _ => false,
        }
    }

    /// Did it swallow an error that it caught, and that nobody has seen since then? One with a `raise` can
    /// have gone another way.
    pub fn loses(&self, strict: bool) -> bool {
        self.swallows(strict) || (self.verdict == "reraised" && self.broad)
    }
}

/// Does a `# hushed: ignore` comment naming `types` accept an exception with these classes?
pub fn accepts(types: &[String], bases: &HashSet<&str>) -> bool {
    types.iter().any(|t| t == "*" || bases.contains(t.as_str()))
}

#[derive(Clone, Debug, Serialize)]
pub struct Function {
    pub qualname: String,
    pub line: usize,       // the `def` line
    pub first_line: usize, // first decorator line, which is what code.co_firstlineno reports
    pub is_async: bool,
    pub args: Vec<String>,
    pub complexity: usize, // McCabe cyclomatic complexity of the function's own body
    pub returns: &'static str,
    pub docstring: bool,
    pub decorators: Vec<String>,
}

#[derive(Debug, Default, Serialize)]
pub struct FileReport {
    pub path: String,
    pub functions: Vec<Function>,
    pub handlers: Vec<Handler>,
    pub prints: Vec<(usize, String)>,                  // (line, scope)
    pub variables: IndexMap<String, BTreeSet<String>>, // scope -> assigned names
    pub error: Option<String>,
}

/// `# hushed: ignore` comments: line -> the types they name.
type Ignores = HashMap<usize, Vec<String>>;

pub struct Parsed {
    source: Vec<u8>,
    tree: Tree,
    ignores: Ignores,
    pub report: FileReport,
}

/// Where a runtime exception was caught, read back from the source.
pub enum Site<'p> {
    Except(&'p Handler),
    With { suppress: bool }, // is it `contextlib.suppress`?
    Finally,
    Unknown,
}

pub fn analyze_file(py: Python<'_>, path: &str, strict: bool) -> FileReport {
    let analyze = || {
        let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
        let parsed = parse(path, &bytes, strict)?;
        let error = parsed.tree.root_node().has_error();
        match error.then(|| syntax_error(py, path, &bytes)).flatten() {
            Some(error) => Err(error),
            None => Ok(parsed.report),
        }
    };
    analyze().unwrap_or_else(|error| FileReport {
        path: path.to_owned(),
        error: Some(error),
        ..Default::default()
    })
}

/// What Python says about a file in which the grammar doesn't know everything: nothing, if that is only new syntax.
fn syntax_error(py: Python<'_>, path: &str, bytes: &[u8]) -> Option<String> {
    let parse = || -> PyResult<()> {
        let warnings = py.import("warnings")?;
        let quiet = warnings.call_method0("catch_warnings")?;
        quiet.call_method0("__enter__")?;
        warnings.call_method1("simplefilter", ("ignore",))?;
        let parsed = py.import("ast")?.call_method1("parse", (PyBytes::new(py, bytes), path));
        quiet.call_method1("__exit__", (py.None(), py.None(), py.None()))?;
        parsed.map(drop)
    };
    let error = parse().err()?;
    let value = error.value(py);
    let line = value.getattr("lineno").and_then(|line| line.extract::<usize>());
    let what = value.getattr("msg").and_then(|what| what.extract::<String>());
    Some(match (line, what) {
        (Ok(line), Ok(what)) => format!("syntax error at line {line}: {what}"),
        _ => error.to_string(),
    })
}

/// The source of a module. It can be in a zip file, as `app.zip/module.py`.
pub fn read(py: Python<'_>, path: &str) -> Option<Vec<u8>> {
    let in_zip = || -> PyResult<Vec<u8>> {
        let archive = py.import("zipimport")?.call_method1("zipimporter", (path,))?;
        archive.call_method1("get_data", (path,))?.extract()
    };
    std::fs::read(path).ok().or_else(|| in_zip().ok())
}

/// The grammar can be older than the syntax in a file. It skips what it doesn't know and goes on after that.
pub fn parse(path: &str, bytes: &[u8], strict: bool) -> Result<Parsed, String> {
    let body = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    let source = String::from_utf8_lossy(body).into_owned().into_bytes();
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_python::LANGUAGE.into())
        .map_err(|e| e.to_string())?;
    let tree = parser.parse(&source, None).ok_or("could not parse the file")?;
    let root = tree.root_node();
    let ignores = ignores(root, &source);
    let mut c = Collector {
        src: &source,
        strict,
        ignores: ignores.clone(),
        stack: vec![("module", "<module>".into())],
        ..Collector::default()
    };
    c.visit(root);
    let report = FileReport {
        path: path.to_owned(),
        functions: c.functions,
        handlers: c.handlers,
        prints: c.prints,
        variables: c.variables,
        error: None,
    };
    Ok(Parsed {
        source,
        tree,
        ignores,
        report,
    })
}

impl Parsed {
    /// The types a `# hushed: ignore` comment on this line names.
    pub fn ignored_at(&self, line: usize) -> &[String] {
        self.ignores.get(&line).map_or(&[], Vec::as_slice)
    }

    /// Find the construct that caught an exception. `line` is where its code starts. For a `try`
    /// statement that is the header of its first clause even when a later one matched, so the clause
    /// is picked by matching the exception's class names (`type_names`: every class in its MRO). For
    /// `finally` it is in the first statement of the block. That can be a `with` as well, so `is_with`
    /// has to say if this was the end of one.
    pub fn catch_site(&self, line: usize, is_with: bool, type_names: &HashSet<&str>) -> Site<'_> {
        let mut innermost: Option<Node> = None;
        let mut stack = vec![self.tree.root_node()];
        while let Some(n) = stack.pop() {
            if line < line_of(n) || line > n.end_position().row + 1 {
                continue;
            }
            let children = children(n);
            let in_header = || {
                let colon = children.iter().find(|c| c.kind() == ":");
                colon.is_some_and(|colon| line <= line_of(*colon))
            };
            let can_be = match n.kind() {
                "with_statement" => is_with && in_header(),
                "except_clause" => !is_with && in_header(),
                "finally_clause" => !is_with,
                _ => n.is_error(), // something on this line isn't known
            };
            if can_be && innermost.is_none_or(|i| i.start_byte() < n.start_byte()) {
                innermost = Some(n);
            }
            stack.extend(children);
        }
        match innermost {
            Some(n) if n.is_error() => Site::Unknown,
            Some(n) if n.kind() == "with_statement" => Site::With {
                suppress: is_suppress(n, &self.source),
            },
            Some(n) if n.kind() == "finally_clause" => Site::Finally, // by a return/break/continue in it
            Some(first) => {
                let mut clauses = first.parent().map(named).unwrap_or_default();
                clauses.retain(|c| c.kind() == "except_clause");
                let is_known = |c: &Node| {
                    children(*c)
                        .iter()
                        .all(|part| part.kind() == "block" || !part.has_error())
                };
                if !clauses.iter().all(is_known) {
                    return Site::Unknown;
                }
                let clause = clauses.into_iter().find(|c| self.matches(*c, type_names));
                let clause = clause.unwrap_or(first);
                let handler = self.report.handlers.iter().find(|h| h.line == line_of(clause));
                handler.map_or(Site::Unknown, Site::Except)
            }
            None => Site::Unknown,
        }
    }

    fn matches(&self, clause: Node, type_names: &HashSet<&str>) -> bool {
        let types = caught_types(clause);
        let names = types.iter().flat_map(|t| identifiers(*t, &self.source));
        types.is_empty() || names.into_iter().any(|n| type_names.contains(n.as_str()))
    }
}

// ---------------------------------------------------------------- collecting

#[derive(Default)]
struct Collector<'s> {
    src: &'s [u8],
    strict: bool,
    ignores: Ignores,
    stack: Vec<(&'static str, String)>, // (kind, qualified name)
    functions: Vec<Function>,
    handlers: Vec<Handler>,
    prints: Vec<(usize, String)>,
    variables: IndexMap<String, BTreeSet<String>>,
}

impl Collector<'_> {
    fn scope(&self) -> String {
        self.stack.last().map(|(_, q)| q.clone()).unwrap_or_default()
    }

    fn qualname(&self, name: &str) -> String {
        match self.stack.last() {
            Some(("class", qual)) => format!("{qual}.{name}"),
            Some(("function", qual)) => format!("{qual}.<locals>.{name}"),
            _ => name.to_owned(),
        }
    }

    fn assign(&mut self, name: &str) {
        let scope = self.scope();
        self.variables.entry(scope).or_default().insert(name.to_owned());
    }

    fn field(&mut self, node: Node, name: &str) {
        if let Some(child) = node.child_by_field_name(name) {
            self.visit(child);
        }
    }

    fn visit_children(&mut self, node: Node) {
        for child in children(node) {
            self.visit(child);
        }
    }

    fn visit(&mut self, node: Node) {
        let src = self.src;
        match node.kind() {
            "decorated_definition" => {
                let decorators: Vec<Node> = named(node).into_iter().filter(|n| n.kind() == "decorator").collect();
                for d in &decorators {
                    self.visit_children(*d);
                }
                let texts = decorators
                    .iter()
                    .filter_map(|d| named(*d).first().map(|e| text(*e, src).to_owned()));
                match node.child_by_field_name("definition") {
                    Some(def) if def.kind() == "function_definition" => {
                        self.function(def, texts.collect(), line_of(node))
                    }
                    Some(def) => self.visit(def),
                    None => {}
                }
            }
            "function_definition" => self.function(node, Vec::new(), line_of(node)),
            "class_definition" => {
                self.field(node, "superclasses");
                let qual = self.qualname(node.child_by_field_name("name").map_or("", |n| text(n, src)));
                self.stack.push(("class", qual));
                self.field(node, "body");
                self.stack.pop();
            }
            "lambda" => self.field(node, "body"),
            "call" => {
                if node
                    .child_by_field_name("function")
                    .is_some_and(|f| f.kind() == "identifier" && text(f, src) == "print")
                {
                    self.prints.push((line_of(node), self.scope()));
                }
                self.visit_children(node);
            }
            "except_clause" => {
                self.handlers
                    .push(handler(node, &self.scope(), src, &self.ignores, self.strict));
                if let Some(alias) = node
                    .child_by_field_name("value")
                    .and_then(|v| v.child_by_field_name("alias"))
                {
                    self.targets(alias);
                }
                self.visit_children(node);
            }
            "assignment" | "augmented_assignment" => {
                if let Some(left) = node.child_by_field_name("left") {
                    self.targets(left);
                }
                self.field(node, "right");
            }
            "for_statement" => {
                if let Some(left) = node.child_by_field_name("left") {
                    self.targets(left);
                }
                for f in ["right", "body", "alternative"] {
                    self.field(node, f);
                }
            }
            "with_item" => match node.child_by_field_name("value") {
                Some(v) if v.kind() == "as_pattern" => {
                    if let Some(alias) = v.child_by_field_name("alias") {
                        self.targets(alias);
                    }
                    if let Some(expr) = named(v).first() {
                        self.visit(*expr);
                    }
                }
                Some(v) => self.visit(v),
                None => {}
            },
            "named_expression" => {
                if let Some(n) = node.child_by_field_name("name") {
                    self.assign(text(n, src));
                }
                self.field(node, "value");
            }
            // a comprehension's loop variable lives in the comprehension's own scope
            "for_in_clause" => self.field(node, "right"),
            _ => self.visit_children(node),
        }
    }

    fn targets(&mut self, node: Node) {
        match node.kind() {
            "identifier" => self.assign(text(node, self.src)),
            "attribute" | "subscript" => self.visit(node),
            _ => {
                for child in named(node) {
                    self.targets(child);
                }
            }
        }
    }

    fn function(&mut self, node: Node, decorators: Vec<String>, first_line: usize) {
        let src = self.src;
        let qual = self.qualname(node.child_by_field_name("name").map_or("", |n| text(n, src)));
        let body = node.child_by_field_name("body");
        self.functions.push(Function {
            qualname: qual.clone(),
            line: line_of(node),
            first_line,
            is_async: children(node).iter().any(|c| c.kind() == "async"),
            args: node
                .child_by_field_name("parameters")
                .map_or_else(Vec::new, |p| arg_names(p, src)),
            complexity: body.map_or(1, |b| {
                1 + walk_own(b).iter().filter(|n| DECISIONS.contains(&n.kind())).count()
            }),
            returns: body.map_or("none", returns),
            docstring: body.is_some_and(has_docstring),
            decorators,
        });
        self.stack.push(("function", qual));
        if let Some(b) = body {
            self.visit(b);
        }
        self.stack.pop();
    }
}

// ---------------------------------------------------------------- except blocks

fn handler(node: Node, scope: &str, src: &[u8], ignores: &Ignores, strict: bool) -> Handler {
    let types = caught_types(node);
    let catches: Vec<String> = types.iter().map(|t| one_line(text(*t, src))).collect();
    let catches = catches.join(", ");
    let mut names = types.iter().flat_map(|t| identifiers(*t, src));
    let broad = types.is_empty() || names.any(|n| BROAD.contains(&n.as_str()));
    let verdict = named(node)
        .into_iter()
        .find(|n| n.kind() == "block")
        .map_or("ignored", |b| classify(b, src));
    let star = if children(node).iter().any(|c| c.kind() == "*") {
        "*"
    } else {
        ""
    };
    // the comment can be on any line of the clause itself, up to its colon
    let colon = children(node).iter().find(|c| c.kind() == ":").map(|c| line_of(*c));
    let accepts = (line_of(node)..=colon.unwrap_or(line_of(node))).find_map(|line| ignores.get(&line));
    let mut handler = Handler {
        line: line_of(node),
        scope: scope.to_owned(),
        clause: if catches.is_empty() {
            "except:".into()
        } else {
            format!("except{star} {catches}")
        },
        catches,
        broad,
        verdict,
        accepts: accepts.cloned().unwrap_or_default(),
        hides_errors: false,
    };
    handler.hides_errors = handler.swallows(strict) && !handler.accepts.iter().any(|t| t == "*");
    handler
}

fn ignores(root: Node, src: &[u8]) -> Ignores {
    let mut found = Ignores::new();
    let mut stack = vec![root];
    while let Some(n) = stack.pop() {
        if n.kind() == "comment" {
            if let Some(types) = ignored_types(text(n, src)) {
                found.insert(line_of(n), types);
            }
        }
        stack.extend(children(n));
    }
    found
}

/// The types named by `# hushed: ignore[OSError, json.JSONDecodeError]`, or "*" for a plain
/// `# hushed: ignore`. It can follow another comment (`# noqa: BLE001  # hushed: ignore`).
fn ignored_types(comment: &str) -> Option<Vec<String>> {
    let (before, after) = comment.split_once("hushed:")?;
    let rest = after.trim_start().strip_prefix("ignore")?;
    if !before.trim_end().ends_with('#') || rest.starts_with(|c: char| c.is_alphanumeric() || c == '_') {
        return None;
    }
    Some(match rest.trim_start().strip_prefix('[') {
        Some(list) => list
            .split(']')
            .next()?
            .split(',')
            .filter_map(|name| name.trim().rsplit('.').next())
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect(),
        None => vec!["*".into()],
    })
}

/// A tuple of types written over several lines, as it would look on one.
fn one_line(types: &str) -> String {
    let words: Vec<&str> = types.split_whitespace().collect();
    words
        .join(" ")
        .replace("( ", "(")
        .replace(", )", ")")
        .replace(" )", ")")
}

/// The type expressions of an `except` clause (without its `as name`). A bare `except:` has none, and since
/// Python 3.14 there can be several: `except KeyError, ValueError:`.
fn caught_types(clause: Node) -> Vec<Node> {
    let mut cursor = clause.walk();
    let values = clause.children_by_field_name("value", &mut cursor);
    let types = values.filter_map(|value| match value.kind() {
        "as_pattern" => named(value).first().copied(),
        _ => Some(value),
    });
    types.collect()
}

fn classify(block: Node, src: &[u8]) -> &'static str {
    let own = walk_own(block);
    if own.iter().any(|n| n.kind() == "raise_statement") {
        return "reraised";
    }
    if named(block).iter().all(|s| is_trivial(*s, src)) {
        return "ignored";
    }
    let calls: Vec<Node> = own.into_iter().filter(|n| n.kind() == "call").collect();
    let names: HashSet<&str> = calls.iter().map(|c| call_name(*c, src)).collect();
    let with_traceback = calls.iter().any(|c| {
        c.child_by_field_name("arguments").is_some_and(|args| {
            named(args).iter().any(|k| {
                k.kind() == "keyword_argument"
                    && k.child_by_field_name("name")
                        .is_some_and(|n| text(n, src) == "exc_info")
                    && !k.child_by_field_name("value").is_some_and(|v| is_falsy(v, src))
            })
        })
    });
    if with_traceback || TRACEBACK_CALLS.iter().any(|n| names.contains(n)) {
        "logged"
    } else if LOG_CALLS.iter().any(|n| names.contains(n)) {
        "logged-message"
    } else if names.contains("print") || calls.iter().any(|c| writes_to_stream(*c, src)) {
        "printed"
    } else {
        "fallback"
    }
}

/// A statement that does nothing about the error: it skips it, or goes on with an empty value.
fn is_trivial(stmt: Node, src: &[u8]) -> bool {
    match stmt.kind() {
        "pass_statement" | "continue_statement" | "break_statement" => true,
        "expression_statement" => match named(stmt).as_slice() {
            [only] if only.kind() == "assignment" => assigned(*only).is_some_and(|v| is_empty(v, src)),
            [only] => CONSTANTS.contains(&only.kind()),
            _ => false,
        },
        "return_statement" => named(stmt).iter().all(|v| is_empty(*v, src)),
        _ => false,
    }
}

/// The value of an assignment, also of a chained one (`a = b = None`).
fn assigned(assignment: Node) -> Option<Node> {
    let right = assignment.child_by_field_name("right")?;
    if right.kind() == "assignment" {
        assigned(right)
    } else {
        Some(right)
    }
}

/// A value that says nothing: `None`, `0`, `""`, `[]`, `{}`, `()`, `set()`, or several of them. Not
/// `False`: that is how a check answers "no", and how a function says it failed.
fn is_empty(value: Node, src: &[u8]) -> bool {
    let parts = named(value);
    match value.kind() {
        "none" => true,
        "integer" | "float" | "string" => is_falsy(value, src),
        "list" | "dictionary" => parts.is_empty(),
        "tuple" | "expression_list" | "parenthesized_expression" => parts.iter().all(|v| is_empty(*v, src)),
        "call" => {
            matches!(call_name(value, src), "dict" | "list" | "set" | "tuple" | "frozenset")
                && value
                    .child_by_field_name("arguments")
                    .is_some_and(|args| args.kind() == "argument_list" && named(args).is_empty())
        }
        _ => false,
    }
}

fn is_suppress(with: Node, src: &[u8]) -> bool {
    let clause = named(with).into_iter().find(|n| n.kind() == "with_clause");
    clause.is_some_and(|clause| {
        named(clause)
            .iter()
            .filter_map(|item| item.child_by_field_name("value"))
            .any(|value| value.kind() == "call" && call_name(value, src) == "suppress")
    })
}

fn is_falsy(value: Node, src: &[u8]) -> bool {
    match value.kind() {
        "false" | "none" => true,
        "integer" | "float" => text(value, src).trim_start_matches(['0', '.']).is_empty(),
        "string" => matches!(text(value, src), "\"\"" | "''"),
        _ => false,
    }
}

fn call_name<'s>(call: Node, src: &'s [u8]) -> &'s str {
    match call.child_by_field_name("function") {
        Some(f) if f.kind() == "identifier" => text(f, src),
        Some(f) if f.kind() == "attribute" => f.child_by_field_name("attribute").map_or("", |a| text(a, src)),
        _ => "",
    }
}

fn writes_to_stream(call: Node, src: &[u8]) -> bool {
    let Some(f) = call.child_by_field_name("function").filter(|f| f.kind() == "attribute") else {
        return false;
    };
    f.child_by_field_name("attribute")
        .is_some_and(|a| text(a, src) == "write")
        && f.child_by_field_name("object").is_some_and(|o| {
            o.kind() == "attribute"
                && o.child_by_field_name("attribute")
                    .is_some_and(|a| matches!(text(a, src), "stdout" | "stderr"))
        })
}

// ---------------------------------------------------------------- small helpers

fn returns(body: Node) -> &'static str {
    let own = walk_own(body);
    if own.iter().any(|n| n.kind() == "yield") {
        "yields"
    } else if own
        .iter()
        .any(|n| n.kind() == "return_statement" && !named(*n).is_empty())
    {
        "value"
    } else {
        "none"
    }
}

fn has_docstring(body: Node) -> bool {
    named(body).first().is_some_and(|s| {
        s.kind() == "expression_statement"
            && matches!(named(*s).as_slice(), [only] if matches!(only.kind(), "string" | "concatenated_string"))
    })
}

fn arg_names(params: Node, src: &[u8]) -> Vec<String> {
    let splat = |n: Node| -> String {
        let inner = named(n).first().map_or("", |i| text(*i, src));
        match n.kind() {
            "list_splat_pattern" => format!("*{inner}"),
            "dictionary_splat_pattern" => format!("**{inner}"),
            _ => text(n, src).to_owned(),
        }
    };
    let mut names = Vec::new();
    for p in named(params) {
        match p.kind() {
            "identifier" => names.push(text(p, src).to_owned()),
            "typed_parameter" => names.extend(named(p).first().map(|first| splat(*first))),
            "default_parameter" | "typed_default_parameter" => {
                names.extend(p.child_by_field_name("name").map(|n| text(n, src).to_owned()))
            }
            "list_splat_pattern" | "dictionary_splat_pattern" => names.push(splat(p)),
            "keyword_separator" => names.push("*".into()),
            _ => {} // the positional-only marker `/`
        }
    }
    names
}

fn identifiers(expr: Node, src: &[u8]) -> Vec<String> {
    let mut found = Vec::new();
    let mut stack = vec![expr];
    while let Some(n) = stack.pop() {
        if n.kind() == "identifier" {
            found.push(text(n, src).to_owned());
        }
        stack.extend(children(n));
    }
    found
}

/// Every node below `node`, without entering nested functions, classes or lambdas.
fn walk_own(node: Node) -> Vec<Node> {
    let mut out = Vec::new();
    let mut stack = children(node);
    while let Some(n) = stack.pop() {
        if !SCOPES.contains(&n.kind()) {
            stack.extend(children(n));
        }
        out.push(n);
    }
    out
}

fn children(node: Node) -> Vec<Node> {
    let mut cursor = node.walk();
    node.children(&mut cursor).collect()
}

fn named(node: Node) -> Vec<Node> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .filter(|n| n.kind() != "comment")
        .collect()
}

fn text<'s>(node: Node, src: &'s [u8]) -> &'s str {
    node.utf8_text(src).unwrap_or("")
}

fn line_of(node: Node) -> usize {
    node.start_position().row + 1
}
