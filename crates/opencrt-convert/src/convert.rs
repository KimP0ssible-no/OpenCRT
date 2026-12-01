use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use ruff_python_ast as ast;
use ruff_python_ast::{
    BoolOp, CmpOp, ConversionFlag, ExceptHandler, Expr, FStringPart, InterpolatedStringElement,
    Number, Operator, Stmt, UnaryOp,
};
use ruff_python_parser::parse_module;

use crate::TodoItem;

/// Result of converting one Python 3 source string to Rhai.
#[derive(Debug, Clone)]
pub struct Converted {
    pub code: String,
    pub todos: Vec<TodoItem>,
}

/// Fatal conversion errors where no `.rhai` file should be written.
#[derive(Debug, Clone)]
pub enum ConvertError {
    Python2(String),
    Parse(String),
}

impl std::fmt::Display for ConvertError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Python2(msg) | Self::Parse(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for ConvertError {}

/// Convert a Python 3 SecureCRT script to Rhai.
pub fn convert_source(source: &str) -> Result<Converted, ConvertError> {
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    let parsed = match parse_module(source) {
        Ok(p) => p,
        Err(err) => {
            if let Some(reason) = detect_python2_syntax(source) {
                return Err(ConvertError::Python2(format!(
                    "Python 2 script is not supported ({reason}). Convert it to Python 3 first."
                )));
            }
            let line = line_of_offset(source, err.location.start().to_usize());
            return Err(ConvertError::Parse(format!("Python syntax error on line {line}: {}", err.error)));
        }
    };

    let module = parsed.into_syntax();
    if let Some(reason) = detect_python2_ast(&module.body) {
        return Err(ConvertError::Python2(format!(
            "Python 2 script is not supported ({reason}). Convert it to Python 3 first."
        )));
    }

    let mut conv = Converter::new();
    conv.prescan(&module.body);
    conv.emit_module(&module.body);
    Ok(conv.finish())
}

fn line_of_offset(source: &str, offset: usize) -> usize {
    let end = offset.min(source.len());
    source[..end].bytes().filter(|&b| b == b'\n').count() + 1
}

/// Detect classic Python 2 syntax in source that failed Python 3 parsing.
fn detect_python2_syntax(source: &str) -> Option<&'static str> {
    for raw in source.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // `print "foo"`, `print 'foo'`, `print >>sys.stderr, ...`, `print var`
        if let Some(rest) = line.strip_prefix("print")
            && let Some(first) = rest.chars().next()
            && first.is_ascii_whitespace()
        {
            let after = rest.trim_start();
            if !after.is_empty() && !after.starts_with('(') && !after.starts_with('=') {
                return Some("Python 2 print statement");
            }
        }
        // `except Foo, e:`
        if let Some(rest) = line.strip_prefix("except ")
            && let Some(before_colon) = rest.split(':').next()
            && !before_colon.contains(" as ")
            && before_colon.contains(',')
            && !before_colon.trim_start().starts_with('(')
        {
            return Some("Python 2 except syntax (`except E, e:`)");
        }
        // `<>` inequality operator
        if line.contains(" <> ") {
            return Some("Python 2 `<>` operator");
        }
        // `raise E, "msg"`
        if let Some(rest) = line.strip_prefix("raise ")
            && !rest.contains('(')
            && rest.contains(',')
        {
            return Some("Python 2 raise syntax");
        }
    }
    None
}

/// Detect unambiguous Python 2 builtins/modules in code that happened to parse.
fn detect_python2_ast(body: &[Stmt]) -> Option<&'static str> {
    let mut defined = HashSet::new();
    collect_defined_names(body, &mut defined);
    for stmt in body {
        if let Some(reason) = find_py2_in_stmt(stmt, &defined) {
            return Some(reason);
        }
    }
    None
}

fn collect_defined_names(stmts: &[Stmt], out: &mut HashSet<String>) {
    for stmt in stmts {
        match stmt {
            Stmt::FunctionDef(f) => {
                out.insert(f.name.id.to_string());
            }
            Stmt::ClassDef(c) => {
                out.insert(c.name.id.to_string());
            }
            Stmt::Assign(a) => {
                for t in &a.targets {
                    collect_target_names(t, out);
                }
            }
            Stmt::If(i) => {
                collect_defined_names(&i.body, out);
                for clause in &i.elif_else_clauses {
                    collect_defined_names(&clause.body, out);
                }
            }
            _ => {}
        }
    }
}

fn find_py2_in_stmt(stmt: &Stmt, defined: &HashSet<String>) -> Option<&'static str> {
    match stmt {
        Stmt::Import(i) => {
            for alias in &i.names {
                match alias.name.id.as_str() {
                    "ConfigParser" | "urllib2" | "Queue" | "Tkinter" | "cStringIO" | "StringIO" | "__builtin__" => {
                        return Some("Python 2 standard library module");
                    }
                    _ => {}
                }
            }
            None
        }
        Stmt::ImportFrom(i) => {
            if let Some(m) = &i.module {
                match m.id.as_str() {
                    "ConfigParser" | "urllib2" | "Queue" | "Tkinter" | "cStringIO" | "StringIO" | "__builtin__" => {
                        return Some("Python 2 standard library module");
                    }
                    _ => {}
                }
            }
            None
        }
        Stmt::FunctionDef(f) => f.body.iter().find_map(|s| find_py2_in_stmt(s, defined)),
        Stmt::If(i) => i
            .body
            .iter()
            .chain(i.elif_else_clauses.iter().flat_map(|c| c.body.iter()))
            .find_map(|s| find_py2_in_stmt(s, defined)),
        Stmt::For(f) => find_py2_in_expr(&f.iter, defined)
            .or_else(|| f.body.iter().chain(&f.orelse).find_map(|s| find_py2_in_stmt(s, defined))),
        Stmt::While(w) => find_py2_in_expr(&w.test, defined)
            .or_else(|| w.body.iter().chain(&w.orelse).find_map(|s| find_py2_in_stmt(s, defined))),
        Stmt::With(w) => w.body.iter().find_map(|s| find_py2_in_stmt(s, defined)),
        Stmt::Try(t) => {
            for h in &t.handlers {
                let ExceptHandler::ExceptHandler(e) = h;
                if e.name.is_none()
                    && let Some(Expr::Tuple(tup)) = e.type_.as_deref()
                    && !tup.parenthesized
                    && tup.elts.len() == 2
                    && let Expr::Name(second) = &tup.elts[1]
                    && second.id.as_str().chars().next().is_some_and(char::is_lowercase)
                {
                    return Some("Python 2 except syntax (`except E, e:`)");
                }
            }
            t.body
                .iter()
                .chain(&t.orelse)
                .chain(&t.finalbody)
                .chain(t.handlers.iter().flat_map(|h| match h {
                    ExceptHandler::ExceptHandler(e) => e.body.iter(),
                }))
                .find_map(|s| find_py2_in_stmt(s, defined))
        }
        Stmt::Assign(a) => find_py2_in_expr(&a.value, defined),
        Stmt::AugAssign(a) => find_py2_in_expr(&a.value, defined),
        Stmt::AnnAssign(a) => a.value.as_deref().and_then(|v| find_py2_in_expr(v, defined)),
        Stmt::Return(r) => r.value.as_deref().and_then(|v| find_py2_in_expr(v, defined)),
        Stmt::Expr(e) => find_py2_in_expr(&e.value, defined),
        _ => None,
    }
}

fn find_py2_in_expr(expr: &Expr, defined: &HashSet<String>) -> Option<&'static str> {
    match expr {
        Expr::Call(c) => {
            if let Expr::Name(n) = c.func.as_ref()
                && !defined.contains(n.id.as_str())
            {
                match n.id.as_str() {
                    "raw_input" => return Some("Python 2 `raw_input()`"),
                    "xrange" => return Some("Python 2 `xrange()`"),
                    "execfile" => return Some("Python 2 `execfile()`"),
                    _ => {}
                }
            }
            find_py2_in_expr(&c.func, defined)
                .or_else(|| c.arguments.args.iter().find_map(|a| find_py2_in_expr(a, defined)))
                .or_else(|| c.arguments.keywords.iter().find_map(|k| find_py2_in_expr(&k.value, defined)))
        }
        Expr::Name(n) if !defined.contains(n.id.as_str()) && n.id.as_str() == "basestring" => {
            Some("Python 2 `basestring`")
        }
        Expr::BinOp(b) => find_py2_in_expr(&b.left, defined).or_else(|| find_py2_in_expr(&b.right, defined)),
        Expr::BoolOp(b) => b.values.iter().find_map(|v| find_py2_in_expr(v, defined)),
        Expr::UnaryOp(u) => find_py2_in_expr(&u.operand, defined),
        Expr::Compare(c) => find_py2_in_expr(&c.left, defined)
            .or_else(|| c.comparators.iter().find_map(|v| find_py2_in_expr(v, defined))),
        Expr::If(i) => find_py2_in_expr(&i.test, defined)
            .or_else(|| find_py2_in_expr(&i.body, defined))
            .or_else(|| find_py2_in_expr(&i.orelse, defined)),
        Expr::List(l) => l.elts.iter().find_map(|v| find_py2_in_expr(v, defined)),
        Expr::Tuple(t) => t.elts.iter().find_map(|v| find_py2_in_expr(v, defined)),
        Expr::ListComp(l) => find_py2_in_expr(&l.elt, defined)
            .or_else(|| l.generators.iter().find_map(|g| find_py2_in_expr(&g.iter, defined))),
        Expr::Attribute(a) => find_py2_in_expr(&a.value, defined),
        Expr::Subscript(s) => find_py2_in_expr(&s.value, defined).or_else(|| find_py2_in_expr(&s.slice, defined)),
        _ => None,
    }
}

/// Rhai 1.26 keywords and reserved symbols, plus `G` (the shared globals map).
fn is_rhai_reserved(name: &str) -> bool {
    matches!(
        name,
        "G" | "Fn"
            | "as"
            | "async"
            | "await"
            | "break"
            | "call"
            | "case"
            | "catch"
            | "const"
            | "continue"
            | "curry"
            | "debug"
            | "default"
            | "do"
            | "else"
            | "eval"
            | "exit"
            | "export"
            | "false"
            | "fn"
            | "for"
            | "go"
            | "goto"
            | "if"
            | "import"
            | "in"
            | "is"
            | "is_def_fn"
            | "is_def_var"
            | "is_shared"
            | "let"
            | "loop"
            | "match"
            | "module"
            | "new"
            | "nil"
            | "no_closure"
            | "no_function"
            | "no_index"
            | "no_module"
            | "no_object"
            | "null"
            | "package"
            | "print"
            | "private"
            | "protected"
            | "public"
            | "return"
            | "shared"
            | "spawn"
            | "static"
            | "super"
            | "switch"
            | "sync"
            | "this"
            | "thread"
            | "throw"
            | "true"
            | "try"
            | "type_of"
            | "until"
            | "use"
            | "var"
            | "void"
            | "while"
            | "with"
            | "yield"
    )
}

fn is_crt_constant(name: &str) -> bool {
    matches!(
        name,
        "BUTTON_OK"
            | "BUTTON_CANCEL"
            | "BUTTON_ABORTRETRYIGNORE"
            | "BUTTON_YESNOCANCEL"
            | "BUTTON_YESNO"
            | "BUTTON_RETRYCANCEL"
            | "ICON_STOP"
            | "ICON_QUESTION"
            | "ICON_WARN"
            | "ICON_INFO"
            | "DEFBUTTON1"
            | "DEFBUTTON2"
            | "DEFBUTTON3"
            | "IDOK"
            | "IDCANCEL"
            | "IDABORT"
            | "IDRETRY"
            | "IDIGNORE"
            | "IDYES"
            | "IDNO"
    )
}

fn rhai_ident(name: &str) -> String {
    if is_rhai_reserved(name) { format!("{name}_") } else { name.to_string() }
}

/// How an imported symbol resolves.
#[derive(Debug, Clone)]
enum ImportTarget {
    /// Whole module alias, e.g. `import os.path as osp` -> `"os.path"`.
    Module(String),
    /// Specific symbol from a module, e.g. `from os.path import join as j` -> `("os.path", "join")`.
    Symbol(String, String),
    /// Silently ignored module (e.g. `typing`, `__future__`).
    Ignored,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileMode {
    Read,
    Write,
    Append,
}

#[derive(Debug, Clone)]
struct OpenFile {
    path_expr: String,
    mode: FileMode,
    /// When set, `f.write(...)` appends into this buffer variable (flushed at end of `with`).
    buf_var: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct Scope {
    in_function: bool,
    /// Local variables already declared with `let` (or parameters) in this scope.
    declared: HashSet<String>,
    /// Variables explicitly declared `global` in the current function.
    fn_globals: HashSet<String>,
    /// Variables bound to an open file (`with open(...) as f:` or `f = open(...)`).
    open_files: HashMap<String, OpenFile>,
    /// Variables holding the result of `re.search` / `re.match` (array: empty = no match).
    regex_matches: HashSet<String>,
    /// Variables holding a compiled regex pattern string (`re.compile(...)`).
    regex_patterns: HashSet<String>,
    /// Variables known to hold a string (for `if s:` -> `s != ""`).
    str_vars: HashSet<String>,
    /// Variables known to hold a list/dict (for `if xs:` -> `xs.len() > 0`).
    seq_vars: HashSet<String>,
}

struct Converter {
    out: String,
    line_num: usize,
    indent: usize,
    temp_id: usize,
    todos: Vec<TodoItem>,
    /// Top-level user function names -> positional parameter names.
    top_funcs: HashMap<String, Vec<String>>,
    /// Module-level variables shared with at least one function -> `G.<name>`.
    module_globals: HashSet<String>,
    /// Imported local names -> resolved stdlib target.
    imports: HashMap<String, ImportTarget>,
}

impl Converter {
    fn new() -> Self {
        Self {
            out: String::new(),
            line_num: 1,
            indent: 0,
            temp_id: 0,
            todos: Vec::new(),
            top_funcs: HashMap::new(),
            module_globals: HashSet::new(),
            imports: HashMap::new(),
        }
    }

    fn finish(self) -> Converted {
        Converted { code: self.out, todos: self.todos }
    }

    fn fresh(&mut self, prefix: &str) -> String {
        let id = self.temp_id;
        self.temp_id += 1;
        format!("_{prefix}{id}")
    }

    fn write_line(&mut self, line: &str) {
        if !line.is_empty() {
            for _ in 0..self.indent {
                self.out.push_str("    ");
            }
            self.out.push_str(line);
        }
        self.out.push('\n');
        self.line_num += 1;
    }

    fn emit_todo(&mut self, msg: impl Into<String>) {
        let message = msg.into();
        let line = self.line_num;
        self.todos.push(TodoItem { line, message: message.clone() });
        self.write_line(&format!("// TODO: {message}"));
    }

    fn note_expr_todo(&mut self, msg: impl Into<String>) -> String {
        let message = msg.into();
        let line = self.line_num;
        self.todos.push(TodoItem { line, message: message.clone() });
        format!("() /* TODO: {message} */")
    }

    fn prescan(&mut self, body: &[Stmt]) {
        // 1. Collect top-level functions, imports, and top-level assigned names.
        let mut top_assigned = HashSet::new();
        for stmt in body {
            match stmt {
                Stmt::FunctionDef(f) => {
                    let params: Vec<String> = f
                        .parameters
                        .posonlyargs
                        .iter()
                        .chain(&f.parameters.args)
                        .chain(&f.parameters.kwonlyargs)
                        .map(|p| p.parameter.name.id.to_string())
                        .collect();
                    self.top_funcs.insert(f.name.id.to_string(), params);
                }
                Stmt::Import(i) => {
                    for alias in &i.names {
                        let full = alias.name.id.as_str();
                        let local = alias
                            .asname
                            .as_ref()
                            .map(|a| a.id.as_str())
                            .unwrap_or_else(|| full.split('.').next().unwrap_or(full));
                        let target = if full == "typing" {
                            ImportTarget::Ignored
                        } else if is_known_module(full) {
                            let resolved = if alias.asname.is_some() {
                                full.to_string()
                            } else {
                                full.split('.').next().unwrap_or(full).to_string()
                            };
                            ImportTarget::Module(resolved)
                        } else {
                            continue;
                        };
                        self.imports.insert(local.to_string(), target);
                    }
                }
                Stmt::ImportFrom(i) => {
                    let Some(module) = &i.module else {
                        continue;
                    };
                    let m = module.id.as_str();
                    if m == "__future__" || m == "typing" {
                        for alias in &i.names {
                            let local = alias.asname.as_ref().unwrap_or(&alias.name).id.to_string();
                            self.imports.insert(local, ImportTarget::Ignored);
                        }
                        continue;
                    }
                    if !is_known_module(m) {
                        continue;
                    }
                    for alias in &i.names {
                        let orig = alias.name.id.as_str();
                        if orig == "*" {
                            continue;
                        }
                        let local = alias.asname.as_ref().unwrap_or(&alias.name).id.to_string();
                        if m == "os" && orig == "path" {
                            self.imports.insert(local, ImportTarget::Module("os.path".into()));
                        } else {
                            self.imports.insert(local, ImportTarget::Symbol(m.to_string(), orig.to_string()));
                        }
                    }
                }
                _ => collect_assigned_in_stmt(stmt, &mut top_assigned),
            }
        }

        // 2. Find names declared `global` or referenced free inside any top-level `def`.
        for stmt in body {
            if let Stmt::FunctionDef(f) = stmt {
                let mut fn_locals: HashSet<String> = f
                    .parameters
                    .posonlyargs
                    .iter()
                    .chain(&f.parameters.args)
                    .chain(&f.parameters.kwonlyargs)
                    .map(|p| p.parameter.name.id.to_string())
                    .collect();
                let mut fn_globals = HashSet::new();
                collect_globals_in_stmts(&f.body, &mut fn_globals);
                for g in &fn_globals {
                    self.module_globals.insert(g.clone());
                }
                for s in &f.body {
                    collect_assigned_in_stmt(s, &mut fn_locals);
                }
                for g in &fn_globals {
                    fn_locals.remove(g);
                }
                let mut refs = HashSet::new();
                for s in &f.body {
                    collect_read_names_in_stmt(s, &mut refs);
                }
                for name in refs {
                    if top_assigned.contains(&name)
                        && !fn_locals.contains(&name)
                        && !self.top_funcs.contains_key(&name)
                        && !self.imports.contains_key(&name)
                        && name != "crt"
                        && !is_crt_constant(&name)
                    {
                        self.module_globals.insert(name);
                    }
                }
            }
        }
    }

    fn emit_module(&mut self, body: &[Stmt]) {
        let mut scope = Scope::default();
        self.emit_block(body, &mut scope, true);
    }

    fn emit_block(&mut self, stmts: &[Stmt], scope: &mut Scope, is_module_or_fn_top: bool) {
        for (idx, stmt) in stmts.iter().enumerate() {
            // Turn leading docstrings into comments.
            if is_module_or_fn_top
                && idx == 0
                && let Stmt::Expr(e) = stmt
                && let Expr::StringLiteral(s) = e.value.as_ref()
            {
                let text = s.value.to_str().trim();
                for line in text.lines() {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        self.write_line("//");
                    } else {
                        self.write_line(&format!("// {trimmed}"));
                    }
                }
                continue;
            }

            // Hoist local variables assigned inside a compound statement if they
            // are read by a later sibling statement or assigned across branches.
            if is_compound_stmt(stmt) {
                let later_reads = collect_reads_after(&stmts[idx + 1..]);
                let mut hoist = Vec::new();
                collect_hoist_candidates(stmt, &later_reads, scope, &self.module_globals, &mut hoist);
                for name in hoist {
                    let ident = rhai_ident(&name);
                    self.write_line(&format!("let {ident} = ();"));
                    scope.declared.insert(name);
                }
            }

            self.emit_stmt(stmt, scope);
        }
    }

    fn is_global(&self, name: &str, scope: &Scope) -> bool {
        self.module_globals.contains(name) || scope.fn_globals.contains(name)
    }

    fn var_ref(&self, name: &str, scope: &Scope) -> String {
        if name == "crt" || is_crt_constant(name) {
            return name.to_string();
        }
        if self.is_global(name, scope) {
            format!("G.{}", rhai_ident(name))
        } else {
            rhai_ident(name)
        }
    }

    fn emit_assign_var(&mut self, name: &str, rhs: &str, scope: &mut Scope) {
        if self.is_global(name, scope) {
            self.write_line(&format!("G.{} = {rhs};", rhai_ident(name)));
        } else if scope.declared.contains(name) {
            self.write_line(&format!("{} = {rhs};", rhai_ident(name)));
        } else {
            scope.declared.insert(name.to_string());
            self.write_line(&format!("let {} = {rhs};", rhai_ident(name)));
        }
    }

    fn emit_stmt(&mut self, stmt: &Stmt, scope: &mut Scope) {
        match stmt {
            Stmt::FunctionDef(f) => self.emit_function_def(f, scope),
            Stmt::ClassDef(c) => {
                self.emit_todo(format!("class `{}` is not supported in Rhai", c.name.id));
            }
            Stmt::Return(r) => match &r.value {
                Some(v) => {
                    let expr = self.emit_expr(v, scope);
                    self.write_line(&format!("return {expr};"));
                }
                None => self.write_line("return;"),
            },
            Stmt::Delete(d) => {
                for target in &d.targets {
                    match target {
                        Expr::Subscript(s) => {
                            let container = self.emit_expr(&s.value, scope);
                            let key = self.emit_expr(&s.slice, scope);
                            self.write_line(&format!("{container}.remove({key});"));
                        }
                        Expr::Name(n) => {
                            let v = self.var_ref(n.id.as_str(), scope);
                            self.write_line(&format!("{v} = ();"));
                        }
                        _ => self.emit_todo("unsupported `del` target"),
                    }
                }
            }
            Stmt::TypeAlias(_) => {}
            Stmt::Assign(a) => self.emit_assign(a, scope),
            Stmt::AugAssign(a) => self.emit_aug_assign(a, scope),
            Stmt::AnnAssign(a) => {
                if let Some(v) = &a.value {
                    self.emit_target_assign(&a.target, v, scope);
                } else if let Expr::Name(n) = a.target.as_ref() {
                    self.emit_assign_var(n.id.as_str(), "()", scope);
                }
            }
            Stmt::For(f) => self.emit_for(f, scope),
            Stmt::While(w) => self.emit_while(w, scope),
            Stmt::If(i) => self.emit_if(i, scope),
            Stmt::With(w) => self.emit_with(w, scope),
            Stmt::Match(_) => self.emit_todo("`match` statement is not converted automatically"),
            Stmt::Raise(r) => match &r.exc {
                Some(exc) => {
                    let msg = self.emit_exception_msg(exc, scope);
                    self.write_line(&format!("throw {msg};"));
                }
                None => self.write_line("throw \"error\";"),
            },
            Stmt::Try(t) => self.emit_try(t, scope),
            Stmt::Assert(a) => {
                let test = self.emit_cond(&a.test, scope);
                let msg = a
                    .msg
                    .as_deref()
                    .map(|m| self.emit_expr(m, scope))
                    .unwrap_or_else(|| "\"assertion failed\"".to_string());
                self.write_line(&format!("if !({test}) {{ throw {msg}; }}"));
            }
            Stmt::Import(i) => {
                for alias in &i.names {
                    let name = alias.name.id.as_str();
                    if name == "subprocess" {
                        self.emit_todo("`subprocess` is not supported in Rhai (running programs is disabled)");
                    } else if !is_known_module(name) && name != "typing" {
                        self.emit_todo(format!("unsupported import `{name}`"));
                    }
                }
            }
            Stmt::ImportFrom(i) => {
                let module = i.module.as_ref().map(|m| m.id.as_str()).unwrap_or("");
                if module == "subprocess" {
                    self.emit_todo("`subprocess` is not supported in Rhai (running programs is disabled)");
                } else if module != "__future__" && module != "typing" && !is_known_module(module) {
                    self.emit_todo(format!("unsupported import from `{module}`"));
                }
            }
            Stmt::Global(g) => {
                for name in &g.names {
                    scope.fn_globals.insert(name.id.to_string());
                }
            }
            Stmt::Nonlocal(_) => {
                self.emit_todo("`nonlocal` is not supported in Rhai");
            }
            Stmt::Expr(e) => {
                if self.try_emit_file_stmt(&e.value, scope) {
                    return;
                }
                if self.try_emit_sys_exit(&e.value, scope) {
                    return;
                }
                let expr = self.emit_expr(&e.value, scope);
                if !expr.is_empty() {
                    self.write_line(&format!("{expr};"));
                }
            }
            Stmt::Pass(_) => {}
            Stmt::Break(_) => self.write_line("break;"),
            Stmt::Continue(_) => self.write_line("continue;"),
            Stmt::IpyEscapeCommand(_) => self.emit_todo("IPython escape command"),
        }
    }

    fn emit_function_def(&mut self, f: &ast::StmtFunctionDef, scope: &Scope) {
        if scope.in_function {
            self.emit_todo(format!("nested function `{}` is not supported in Rhai", f.name.id));
            return;
        }
        if f.is_async {
            self.emit_todo(format!("`async def {}` is not supported in Rhai", f.name.id));
            return;
        }
        if !f.decorator_list.is_empty() {
            self.emit_todo(format!("decorators on `{}` are not supported in Rhai", f.name.id));
        }
        if f.parameters.vararg.is_some() || f.parameters.kwarg.is_some() {
            self.emit_todo(format!("`*args`/`**kwargs` in `{}` are not supported in Rhai", f.name.id));
        }

        let fn_name = rhai_ident(f.name.id.as_str());
        let all_params: Vec<&ast::ParameterWithDefault> = f
            .parameters
            .posonlyargs
            .iter()
            .chain(&f.parameters.args)
            .chain(&f.parameters.kwonlyargs)
            .collect();
        let param_names: Vec<String> = all_params.iter().map(|p| rhai_ident(p.parameter.name.id.as_str())).collect();

        // Emit arity-overloaded wrappers for default parameter values.
        let first_default = all_params.iter().position(|p| p.default.is_some());
        if let Some(first_def) = first_default {
            let empty_scope = Scope::default();
            for arity in first_def..all_params.len() {
                let sig = param_names[..arity].join(", ");
                let mut call_args: Vec<String> = param_names[..arity].to_vec();
                for p in &all_params[arity..] {
                    if let Some(def_expr) = &p.default {
                        call_args.push(self.emit_expr(def_expr, &empty_scope));
                    } else {
                        call_args.push("()".to_string());
                    }
                }
                self.write_line(&format!("fn {fn_name}({sig}) {{ {fn_name}({}) }}", call_args.join(", ")));
            }
        }

        self.write_line(&format!("fn {fn_name}({}) {{", param_names.join(", ")));
        let mut fn_scope = Scope {
            in_function: true,
            declared: all_params.iter().map(|p| p.parameter.name.id.to_string()).collect(),
            ..Scope::default()
        };
        collect_globals_in_stmts(&f.body, &mut fn_scope.fn_globals);
        self.indent += 1;
        self.emit_block(&f.body, &mut fn_scope, true);
        self.indent -= 1;
        self.write_line("}");
    }

    fn emit_assign(&mut self, a: &ast::StmtAssign, scope: &mut Scope) {
        if a.targets.len() == 1 {
            // Check for imperative `f = open(...)`.
            if let Expr::Name(n) = &a.targets[0]
                && let Some((path_expr, mode)) = self.try_parse_open(&a.value, scope)
            {
                let name = n.id.to_string();
                match mode {
                    Some(FileMode::Write) => {
                        self.write_line(&format!("write_file({path_expr}, \"\");"));
                        scope.open_files.insert(name, OpenFile { path_expr, mode: FileMode::Write, buf_var: None });
                    }
                    Some(FileMode::Append) => {
                        scope.open_files.insert(name, OpenFile { path_expr, mode: FileMode::Append, buf_var: None });
                    }
                    Some(FileMode::Read) => {
                        scope.open_files.insert(name, OpenFile { path_expr, mode: FileMode::Read, buf_var: None });
                    }
                    None => {
                        self.emit_todo("binary or unsupported `open()` mode");
                    }
                }
                return;
            }
            self.emit_target_assign(&a.targets[0], &a.value, scope);
            return;
        }
        // Chained assignment: `a = b = expr`
        let tmp = self.fresh("v");
        let rhs = self.emit_expr(&a.value, scope);
        self.write_line(&format!("let {tmp} = {rhs};"));
        for target in &a.targets {
            self.emit_target_assign_str(target, &tmp, scope);
        }
    }

    fn emit_target_assign(&mut self, target: &Expr, value: &Expr, scope: &mut Scope) {
        // Track regex match, compiled regex, string, and collection variables.
        if let Expr::Name(n) = target {
            let name = n.id.as_str();
            scope.regex_matches.remove(name);
            scope.regex_patterns.remove(name);
            scope.str_vars.remove(name);
            scope.seq_vars.remove(name);
            if self.is_regex_match_call(value, scope) {
                scope.regex_matches.insert(name.to_string());
            } else if self.is_regex_compile_call(value) {
                scope.regex_patterns.insert(name.to_string());
            } else if self.is_string_expr(value) {
                scope.str_vars.insert(name.to_string());
            } else if is_seq_expr(value) {
                scope.seq_vars.insert(name.to_string());
            }
            scope.open_files.remove(name);
        }

        // Direct tuple unpacking when RHS is a tuple/list of equal length without overlap.
        if let Some(lhs_elts) = unpack_targets(target) {
            if let Some(rhs_elts) = literal_seq(value)
                && lhs_elts.len() == rhs_elts.len()
                && !lhs_elts.iter().any(|e| matches!(e, Expr::Starred(_)))
            {
                let lhs_names: HashSet<String> = lhs_elts
                    .iter()
                    .filter_map(|e| match e {
                        Expr::Name(n) => Some(n.id.to_string()),
                        _ => None,
                    })
                    .collect();
                let mut rhs_reads = HashSet::new();
                for r in rhs_elts {
                    collect_read_names_in_expr(r, &mut rhs_reads);
                }
                if lhs_names.is_disjoint(&rhs_reads) {
                    for (l, r) in lhs_elts.iter().zip(rhs_elts.iter()) {
                        self.emit_target_assign(l, r, scope);
                    }
                    return;
                }
            }
            let tmp = self.fresh("u");
            let rhs = self.emit_expr(value, scope);
            self.write_line(&format!("let {tmp} = {rhs};"));
            self.emit_unpack_from(&tmp, lhs_elts, scope);
            return;
        }

        let rhs = self.emit_expr(value, scope);
        self.emit_target_assign_str(target, &rhs, scope);
    }

    fn emit_target_assign_str(&mut self, target: &Expr, rhs: &str, scope: &mut Scope) {
        match target {
            Expr::Name(n) => {
                if n.id.as_str() == "_" {
                    return;
                }
                self.emit_assign_var(n.id.as_str(), rhs, scope);
            }
            Expr::Attribute(a) => {
                let obj = self.emit_expr(&a.value, scope);
                self.write_line(&format!("{obj}.{} = {rhs};", a.attr.id));
            }
            Expr::Subscript(s) => {
                let obj = self.emit_expr(&s.value, scope);
                let idx = self.emit_expr(&s.slice, scope);
                self.write_line(&format!("{obj}[{idx}] = {rhs};"));
            }
            Expr::Tuple(t) => self.emit_unpack_from(rhs, &t.elts, scope),
            Expr::List(l) => self.emit_unpack_from(rhs, &l.elts, scope),
            _ => self.emit_todo("unsupported assignment target"),
        }
    }

    fn emit_unpack_from(&mut self, seq_var: &str, elts: &[Expr], scope: &mut Scope) {
        let star_pos = elts.iter().position(|e| matches!(e, Expr::Starred(_)));
        for (i, elt) in elts.iter().enumerate() {
            match elt {
                Expr::Starred(st) => {
                    let tail = elts.len() - 1 - i;
                    let rhs = if tail == 0 {
                        format!("slice({seq_var}, {i})")
                    } else {
                        format!("slice({seq_var}, {i}, -{tail})")
                    };
                    self.emit_target_assign_str(&st.value, &rhs, scope);
                }
                other => {
                    let rhs = match star_pos {
                        Some(sp) if i > sp => {
                            let from_end = elts.len() - i;
                            format!("{seq_var}[-{from_end}]")
                        }
                        _ => format!("{seq_var}[{i}]"),
                    };
                    self.emit_target_assign_str(other, &rhs, scope);
                }
            }
        }
    }

    fn emit_aug_assign(&mut self, a: &ast::StmtAugAssign, scope: &mut Scope) {
        let lhs = self.emit_lvalue(&a.target, scope);
        let rhs = self.emit_expr(&a.value, scope);
        match a.op {
            Operator::Add => self.write_line(&format!("{lhs} += {rhs};")),
            Operator::Sub => self.write_line(&format!("{lhs} -= {rhs};")),
            Operator::Mult => self.write_line(&format!("{lhs} *= {rhs};")),
            Operator::Div => self.write_line(&format!("{lhs} /= {rhs};")),
            Operator::Mod => self.write_line(&format!("{lhs} %= {rhs};")),
            Operator::BitAnd => self.write_line(&format!("{lhs} &= {rhs};")),
            Operator::BitOr => self.write_line(&format!("{lhs} |= {rhs};")),
            Operator::BitXor => self.write_line(&format!("{lhs} ^= {rhs};")),
            Operator::LShift => self.write_line(&format!("{lhs} <<= {rhs};")),
            Operator::RShift => self.write_line(&format!("{lhs} >>= {rhs};")),
            Operator::FloorDiv => self.write_line(&format!("{lhs} = {lhs} / ({rhs});")),
            Operator::Pow => self.write_line(&format!("{lhs} = {lhs} ** ({rhs});")),
            Operator::MatMult => self.emit_todo("matrix multiplication operator `@=`"),
        }
    }

    fn emit_lvalue(&mut self, target: &Expr, scope: &Scope) -> String {
        match target {
            Expr::Name(n) => self.var_ref(n.id.as_str(), scope),
            Expr::Attribute(a) => format!("{}.{}", self.emit_expr(&a.value, scope), a.attr.id),
            Expr::Subscript(s) => format!("{}[{}]", self.emit_expr(&s.value, scope), self.emit_expr(&s.slice, scope)),
            _ => self.note_expr_todo("unsupported target"),
        }
    }

    fn emit_if(&mut self, i: &ast::StmtIf, scope: &mut Scope) {
        // Unwrap `if __name__ == "__main__":` and SecureCRT's `if __name__ == "__builtin__":`.
        if is_main_guard(&i.test) && i.elif_else_clauses.is_empty() {
            self.emit_block(&i.body, scope, false);
            return;
        }
        let cond = self.emit_cond(&i.test, scope);
        self.write_line(&format!("if {cond} {{"));
        self.indent += 1;
        let mut branch = scope.clone();
        self.emit_block(&i.body, &mut branch, false);
        self.indent -= 1;

        for clause in &i.elif_else_clauses {
            if let Some(test) = &clause.test {
                let cond = self.emit_cond(test, scope);
                self.write_line(&format!("}} else if {cond} {{"));
            } else {
                self.write_line("} else {");
            }
            self.indent += 1;
            let mut branch = scope.clone();
            self.emit_block(&clause.body, &mut branch, false);
            self.indent -= 1;
        }
        self.write_line("}");
    }

    fn emit_while(&mut self, w: &ast::StmtWhile, scope: &mut Scope) {
        if !w.orelse.is_empty() {
            self.emit_todo("`while ... else:` clause requires review");
        }
        let cond = self.emit_cond(&w.test, scope);
        self.write_line(&format!("while {cond} {{"));
        self.indent += 1;
        let mut branch = scope.clone();
        self.emit_block(&w.body, &mut branch, false);
        self.indent -= 1;
        self.write_line("}");
        if !w.orelse.is_empty() {
            let mut branch = scope.clone();
            self.emit_block(&w.orelse, &mut branch, false);
        }
    }

    fn emit_for(&mut self, f: &ast::StmtFor, scope: &mut Scope) {
        if f.is_async {
            self.emit_todo("`async for` is not supported in Rhai");
            return;
        }
        if !f.orelse.is_empty() {
            self.emit_todo("`for ... else:` clause requires review");
        }

        // Special case: `for i in range(a, b, step):`
        if let Expr::Call(call) = f.iter.as_ref()
            && matches!(call.func.as_ref(), Expr::Name(n) if n.id.as_str() == "range")
            && call.arguments.keywords.is_empty()
        {
            match call.arguments.args.as_ref() {
                [stop] => {
                    let s = self.emit_expr(stop, scope);
                    self.emit_for_header(&f.target, &format!("0..{s}"), &f.body, scope);
                    return;
                }
                [start, stop] => {
                    let a = self.emit_expr(start, scope);
                    let b = self.emit_expr(stop, scope);
                    self.emit_for_header(&f.target, &format!("{a}..{b}"), &f.body, scope);
                    return;
                }
                [start, stop, step] => {
                    if let Expr::Name(n) = f.target.as_ref() {
                        let var = rhai_ident(n.id.as_str());
                        let a = self.emit_expr(start, scope);
                        let b = self.emit_expr(stop, scope);
                        let st = self.emit_expr(step, scope);
                        let neg = is_negative_literal(step);
                        self.write_line(&format!("let {var} = {a};"));
                        let cmp = if neg { ">" } else { "<" };
                        self.write_line(&format!("while {var} {cmp} {b} {{"));
                        self.indent += 1;
                        let mut branch = scope.clone();
                        branch.declared.insert(n.id.to_string());
                        self.emit_block(&f.body, &mut branch, false);
                        self.write_line(&format!("{var} += {st};"));
                        self.indent -= 1;
                        self.write_line("}");
                        return;
                    }
                }
                _ => {}
            }
        }

        // Special case: `for idx, item in enumerate(xs[, start]):`
        if let Expr::Call(call) = f.iter.as_ref()
            && matches!(call.func.as_ref(), Expr::Name(n) if n.id.as_str() == "enumerate")
            && let Some(elts) = unpack_targets(&f.target)
            && elts.len() == 2
            && !call.arguments.args.is_empty()
        {
            let seq = self.emit_expr(&call.arguments.args[0], scope);
            let start = call
                .arguments
                .args
                .get(1)
                .or_else(|| call.arguments.keywords.iter().find(|k| k.arg.as_ref().is_some_and(|a| a.id.as_str() == "start")).map(|k| &k.value))
                .map(|e| self.emit_expr(e, scope));
            let idx_var = match (&elts[0], &start) {
                (Expr::Name(n), None) if !self.is_global(n.id.as_str(), scope) => rhai_ident(n.id.as_str()),
                _ => self.fresh("idx"),
            };
            let item_var = match &elts[1] {
                Expr::Name(n) if !self.is_global(n.id.as_str(), scope) => rhai_ident(n.id.as_str()),
                _ => self.fresh("item"),
            };
            self.write_line(&format!("for ({item_var}, {idx_var}) in {seq} {{"));
            self.indent += 1;
            let mut branch = scope.clone();
            if let Some(start_expr) = start {
                let adj = format!("{idx_var} + {start_expr}");
                self.emit_target_assign_str(&elts[0], &adj, &mut branch);
            } else if let Expr::Name(n) = &elts[0] {
                if self.is_global(n.id.as_str(), scope) {
                    self.emit_target_assign_str(&elts[0], &idx_var, &mut branch);
                } else {
                    branch.declared.insert(n.id.to_string());
                }
            } else {
                self.emit_target_assign_str(&elts[0], &idx_var, &mut branch);
            }
            if let Expr::Name(n) = &elts[1] {
                if self.is_global(n.id.as_str(), scope) {
                    self.emit_target_assign_str(&elts[1], &item_var, &mut branch);
                } else {
                    branch.declared.insert(n.id.to_string());
                }
            } else {
                self.emit_target_assign_str(&elts[1], &item_var, &mut branch);
            }
            self.emit_block(&f.body, &mut branch, false);
            self.indent -= 1;
            self.write_line("}");
            return;
        }

        // Special case: `for k, v in d.items():`
        if let Expr::Call(call) = f.iter.as_ref()
            && call.arguments.args.is_empty()
            && let Expr::Attribute(attr) = call.func.as_ref()
            && attr.attr.id.as_str() == "items"
            && let Some(elts) = unpack_targets(&f.target)
            && elts.len() == 2
        {
            let map_expr = self.emit_expr(&attr.value, scope);
            let k_var = match &elts[0] {
                Expr::Name(n) if !self.is_global(n.id.as_str(), scope) => rhai_ident(n.id.as_str()),
                _ => self.fresh("k"),
            };
            self.write_line(&format!("for {k_var} in {map_expr}.keys() {{"));
            self.indent += 1;
            let mut branch = scope.clone();
            if let Expr::Name(n) = &elts[0] {
                if self.is_global(n.id.as_str(), scope) {
                    self.emit_target_assign_str(&elts[0], &k_var, &mut branch);
                } else {
                    branch.declared.insert(n.id.to_string());
                }
            } else {
                self.emit_target_assign_str(&elts[0], &k_var, &mut branch);
            }
            let val_expr = format!("{map_expr}[{k_var}]");
            self.emit_target_assign_str(&elts[1], &val_expr, &mut branch);
            self.emit_block(&f.body, &mut branch, false);
            self.indent -= 1;
            self.write_line("}");
            return;
        }

        // Special case: `for line in open_file:` -> `for line in read_lines(path)`
        let iter_is_lines = matches!(f.iter.as_ref(), Expr::Name(n) if scope.open_files.contains_key(n.id.as_str()));
        let iter_expr = if let Expr::Name(n) = f.iter.as_ref()
            && let Some(file) = scope.open_files.get(n.id.as_str())
        {
            format!("read_lines({})", file.path_expr)
        } else {
            self.emit_expr(&f.iter, scope)
        };
        let mut for_scope = scope.clone();
        if iter_is_lines && let Expr::Name(n) = f.target.as_ref() {
            for_scope.str_vars.insert(n.id.to_string());
        }
        self.emit_for_header(&f.target, &iter_expr, &f.body, &for_scope);
    }

    fn emit_for_header(&mut self, target: &Expr, iter_expr: &str, body: &[Stmt], scope: &Scope) {
        if let Expr::Name(n) = target
            && !self.is_global(n.id.as_str(), scope)
        {
            let var = rhai_ident(n.id.as_str());
            self.write_line(&format!("for {var} in {iter_expr} {{"));
            self.indent += 1;
            let mut branch = scope.clone();
            branch.declared.insert(n.id.to_string());
            self.emit_block(body, &mut branch, false);
            self.indent -= 1;
            self.write_line("}");
        } else {
            let item = self.fresh("item");
            self.write_line(&format!("for {item} in {iter_expr} {{"));
            self.indent += 1;
            let mut branch = scope.clone();
            self.emit_target_assign_str(target, &item, &mut branch);
            self.emit_block(body, &mut branch, false);
            self.indent -= 1;
            self.write_line("}");
        }
    }

    fn emit_with(&mut self, w: &ast::StmtWith, scope: &mut Scope) {
        if w.is_async {
            self.emit_todo("`async with` is not supported in Rhai");
            return;
        }
        let mut inner = scope.clone();
        let mut flushes: Vec<(String, String, FileMode)> = Vec::new();
        let mut unsupported = false;

        for item in &w.items {
            if let Some((path_expr, mode)) = self.try_parse_open(&item.context_expr, &inner) {
                let var = match item.optional_vars.as_deref() {
                    Some(Expr::Name(n)) => n.id.to_string(),
                    _ => self.fresh("f"),
                };
                match mode {
                    Some(FileMode::Read) => {
                        inner.open_files.insert(var, OpenFile { path_expr, mode: FileMode::Read, buf_var: None });
                    }
                    Some(FileMode::Write) => {
                        let buf = self.fresh("buf");
                        self.write_line(&format!("let {buf} = \"\";"));
                        flushes.push((path_expr.clone(), buf.clone(), FileMode::Write));
                        inner.open_files.insert(var, OpenFile { path_expr, mode: FileMode::Write, buf_var: Some(buf) });
                    }
                    Some(FileMode::Append) => {
                        let buf = self.fresh("buf");
                        self.write_line(&format!("let {buf} = \"\";"));
                        flushes.push((path_expr.clone(), buf.clone(), FileMode::Append));
                        inner.open_files.insert(var, OpenFile { path_expr, mode: FileMode::Append, buf_var: Some(buf) });
                    }
                    None => {
                        self.emit_todo("binary or unsupported `open()` mode");
                        unsupported = true;
                    }
                }
            } else {
                self.emit_todo("unsupported `with` context manager");
                unsupported = true;
            }
        }

        if unsupported {
            self.emit_block(&w.body, &mut inner, false);
            return;
        }

        // Single `f.write(expr)` in a `with open(path, "w"/"a") as f:` can write directly.
        if flushes.len() == 1 && w.body.len() == 1
            && let Stmt::Expr(e) = &w.body[0]
            && let Expr::Call(call) = e.value.as_ref()
            && let Expr::Attribute(attr) = call.func.as_ref()
            && attr.attr.id.as_str() == "write"
            && call.arguments.args.len() == 1
            && let Expr::Name(n) = attr.value.as_ref()
            && let Some(file) = inner.open_files.get(n.id.as_str())
            && file.buf_var.is_some()
        {
            // Pop the `let _buf0 = "";` line we just wrote so the output is clean.
            if let Some(pos) = self.out.trim_end_matches('\n').rfind('\n') {
                self.out.truncate(pos + 1);
                self.line_num -= 1;
            } else {
                self.out.clear();
                self.line_num = 1;
            }
            let data = self.emit_expr(&call.arguments.args[0], &inner);
            let helper = if file.mode == FileMode::Write { "write_file" } else { "append_file" };
            self.write_line(&format!("{helper}({}, {data});", file.path_expr));
            return;
        }

        self.emit_block(&w.body, &mut inner, false);
        // Propagate newly declared non-file variables to outer scope (Python `with` does not create a scope).
        for name in inner.declared {
            if !inner.open_files.contains_key(&name) {
                scope.declared.insert(name);
            }
        }
        for (path_expr, buf, mode) in flushes {
            let helper = if mode == FileMode::Write { "write_file" } else { "append_file" };
            self.write_line(&format!("{helper}({path_expr}, {buf});"));
        }
    }

    fn emit_try(&mut self, t: &ast::StmtTry, scope: &mut Scope) {
        if t.is_star {
            self.emit_todo("`except*` exception groups are not supported in Rhai");
        }
        if t.handlers.len() > 1 {
            self.emit_todo("multiple `except` handlers merged (Rhai has one catch block)");
        }
        let has_finally = !t.finalbody.is_empty();
        let has_else = !t.orelse.is_empty();

        if t.handlers.is_empty() && has_finally {
            // `try: body finally: cleanup` -> catch, run cleanup, rethrow; else run cleanup.
            let err = self.fresh("err");
            self.write_line("try {");
            self.indent += 1;
            let mut try_scope = scope.clone();
            self.emit_block(&t.body, &mut try_scope, false);
            self.indent -= 1;
            self.write_line(&format!("}} catch ({err}) {{"));
            self.indent += 1;
            let mut fin_scope = scope.clone();
            self.emit_block(&t.finalbody, &mut fin_scope, false);
            self.write_line(&format!("throw {err};"));
            self.indent -= 1;
            self.write_line("}");
            let mut fin_scope = scope.clone();
            self.emit_block(&t.finalbody, &mut fin_scope, false);
            return;
        }

        let ok_flag = has_else.then(|| self.fresh("ok"));
        if let Some(flag) = &ok_flag {
            self.write_line(&format!("let {flag} = true;"));
        }

        self.write_line("try {");
        self.indent += 1;
        let mut try_scope = scope.clone();
        self.emit_block(&t.body, &mut try_scope, false);
        self.indent -= 1;

        let err_name = t.handlers.first().and_then(|h| match h {
            ExceptHandler::ExceptHandler(e) => e.name.as_ref().map(|n| rhai_ident(n.id.as_str())),
        });
        if let Some(err) = &err_name {
            self.write_line(&format!("}} catch ({err}) {{"));
        } else {
            self.write_line("} catch {");
        }
        self.indent += 1;
        if let Some(flag) = &ok_flag {
            self.write_line(&format!("{flag} = false;"));
        }
        for (i, handler) in t.handlers.iter().enumerate() {
            let ExceptHandler::ExceptHandler(e) = handler;
            if i > 0 {
                self.write_line("// additional except handler:");
            }
            let mut catch_scope = scope.clone();
            if let Some(name) = &e.name {
                catch_scope.declared.insert(name.id.to_string());
            }
            self.emit_block(&e.body, &mut catch_scope, false);
        }
        self.indent -= 1;
        self.write_line("}");

        if let Some(flag) = ok_flag {
            self.write_line(&format!("if {flag} {{"));
            self.indent += 1;
            let mut else_scope = scope.clone();
            self.emit_block(&t.orelse, &mut else_scope, false);
            self.indent -= 1;
            self.write_line("}");
        }
        if has_finally {
            let mut fin_scope = scope.clone();
            self.emit_block(&t.finalbody, &mut fin_scope, false);
        }
    }

    fn emit_exception_msg(&mut self, exc: &Expr, scope: &Scope) -> String {
        if let Expr::Call(call) = exc {
            if let Some(first) = call.arguments.args.first() {
                return self.emit_expr(first, scope);
            }
            if let Expr::Name(n) = call.func.as_ref() {
                return rhai_string(n.id.as_str());
            }
        }
        self.emit_expr(exc, scope)
    }

    /// Handle statement-level file operations (`f.write(...)`, `f.writelines(...)`, `f.close()`, `f.flush()`).
    fn try_emit_file_stmt(&mut self, expr: &Expr, scope: &Scope) -> bool {
        let Expr::Call(call) = expr else {
            return false;
        };
        let Expr::Attribute(attr) = call.func.as_ref() else {
            return false;
        };
        let Expr::Name(n) = attr.value.as_ref() else {
            return false;
        };
        let Some(file) = scope.open_files.get(n.id.as_str()).cloned() else {
            return false;
        };
        match attr.attr.id.as_str() {
            "write" if call.arguments.args.len() == 1 => {
                let data = self.emit_expr(&call.arguments.args[0], scope);
                if let Some(buf) = &file.buf_var {
                    self.write_line(&format!("{buf} += {data};"));
                } else {
                    self.write_line(&format!("append_file({}, {data});", file.path_expr));
                }
                true
            }
            "writelines" if call.arguments.args.len() == 1 => {
                let lines = self.emit_expr(&call.arguments.args[0], scope);
                let lvar = self.fresh("ln");
                if let Some(buf) = &file.buf_var {
                    self.write_line(&format!("for {lvar} in {lines} {{ {buf} += {lvar}; }}"));
                } else {
                    self.write_line(&format!("for {lvar} in {lines} {{ append_file({}, {lvar}); }}", file.path_expr));
                }
                true
            }
            "close" | "flush" => true,
            _ => false,
        }
    }

    fn try_emit_sys_exit(&mut self, expr: &Expr, scope: &Scope) -> bool {
        let Expr::Call(call) = expr else {
            return false;
        };
        let is_exit = match call.func.as_ref() {
            Expr::Name(n) => n.id.as_str() == "exit" || self.resolves_to_symbol(n.id.as_str(), "sys", "exit"),
            Expr::Attribute(a) => {
                a.attr.id.as_str() == "exit" && self.resolves_to_module(&a.value, "sys")
            }
            _ => false,
        };
        if !is_exit {
            return false;
        }
        if let Some(arg) = call.arguments.args.first() {
            // `sys.exit(0)` / `sys.exit(None)` -> `return;`; non-zero or string -> `throw ...;`
            let zero_or_none = matches!(arg, Expr::NoneLiteral(_))
                || matches!(arg, Expr::NumberLiteral(n) if matches!(&n.value, Number::Int(i) if i.as_i64() == Some(0)));
            if zero_or_none {
                self.write_line("return;");
            } else {
                let v = self.emit_expr(arg, scope);
                self.write_line(&format!("throw {v};"));
            }
        } else {
            self.write_line("return;");
        }
        true
    }

    /// Parse `open(path[, mode][, ...])` / `io.open(...)` / `codecs.open(...)`.
    /// Returns `Some((path_expr, Some(mode)))` for supported text modes,
    /// `Some((path_expr, None))` for binary/unsupported modes, or `None` if not an `open` call.
    fn try_parse_open(&mut self, expr: &Expr, scope: &Scope) -> Option<(String, Option<FileMode>)> {
        let Expr::Call(call) = expr else {
            return None;
        };
        let is_open = match call.func.as_ref() {
            Expr::Name(n) => {
                n.id.as_str() == "open"
                    || self.resolves_to_symbol(n.id.as_str(), "io", "open")
                    || self.resolves_to_symbol(n.id.as_str(), "codecs", "open")
            }
            Expr::Attribute(a) => {
                a.attr.id.as_str() == "open"
                    && (self.resolves_to_module(&a.value, "io") || self.resolves_to_module(&a.value, "codecs"))
            }
            _ => false,
        };
        if !is_open || call.arguments.args.is_empty() {
            return None;
        }
        let path_expr = self.emit_expr(&call.arguments.args[0], scope);
        let mode_expr = call.arguments.args.get(1).or_else(|| {
            call.arguments
                .keywords
                .iter()
                .find(|k| k.arg.as_ref().is_some_and(|a| a.id.as_str() == "mode"))
                .map(|k| &k.value)
        });
        let mode = match mode_expr {
            None => Some(FileMode::Read),
            Some(Expr::StringLiteral(s)) => match s.value.to_str() {
                "r" | "rt" | "rU" | "U" => Some(FileMode::Read),
                "w" | "wt" => Some(FileMode::Write),
                "a" | "at" => Some(FileMode::Append),
                _ => None,
            },
            Some(_) => None,
        };
        Some((path_expr, mode))
    }

    /// Emit a boolean condition (adjusting regex match, string, and collection truthiness).
    fn emit_cond(&mut self, expr: &Expr, scope: &Scope) -> String {
        match expr {
            Expr::Name(n) if scope.regex_matches.contains(n.id.as_str()) || scope.seq_vars.contains(n.id.as_str()) => {
                format!("{}.len() > 0", self.var_ref(n.id.as_str(), scope))
            }
            Expr::Name(n) if scope.str_vars.contains(n.id.as_str()) => {
                format!("{} != \"\"", self.var_ref(n.id.as_str(), scope))
            }
            Expr::UnaryOp(u) if u.op == UnaryOp::Not => {
                if let Expr::Name(n) = u.operand.as_ref() {
                    if scope.regex_matches.contains(n.id.as_str()) || scope.seq_vars.contains(n.id.as_str()) {
                        return format!("{}.len() == 0", self.var_ref(n.id.as_str(), scope));
                    }
                    if scope.str_vars.contains(n.id.as_str()) {
                        return format!("{} == \"\"", self.var_ref(n.id.as_str(), scope));
                    }
                }
                if self.is_regex_match_call(&u.operand, scope) || is_seq_expr(&u.operand) {
                    return format!("{}.len() == 0", self.emit_expr(&u.operand, scope));
                }
                if self.is_string_expr(&u.operand) {
                    return format!("{} == \"\"", self.emit_expr(&u.operand, scope));
                }
                format!("!({})", self.emit_cond(&u.operand, scope))
            }
            Expr::BoolOp(b) => {
                let op = match b.op {
                    BoolOp::And => " && ",
                    BoolOp::Or => " || ",
                };
                b.values
                    .iter()
                    .map(|v| {
                        let s = self.emit_cond(v, scope);
                        if matches!(v, Expr::BoolOp(_)) { format!("({s})") } else { s }
                    })
                    .collect::<Vec<_>>()
                    .join(op)
            }
            _ if self.is_regex_match_call(expr, scope) || is_seq_expr(expr) => {
                format!("{}.len() > 0", self.emit_expr(expr, scope))
            }
            _ if self.is_string_expr(expr) => {
                format!("{} != \"\"", self.emit_expr(expr, scope))
            }
            _ => self.emit_expr(expr, scope),
        }
    }

    fn emit_expr(&mut self, expr: &Expr, scope: &Scope) -> String {
        match expr {
            Expr::BoolOp(b) => {
                let op = match b.op {
                    BoolOp::And => " && ",
                    BoolOp::Or => " || ",
                };
                let parts: Vec<String> = b
                    .values
                    .iter()
                    .map(|v| {
                        let s = self.emit_expr(v, scope);
                        if matches!(v, Expr::BoolOp(_)) { format!("({s})") } else { s }
                    })
                    .collect();
                parts.join(op)
            }
            Expr::Named(_) => self.note_expr_todo("walrus operator `:=` is not supported in Rhai"),
            Expr::BinOp(b) => self.emit_binop(b, scope),
            Expr::UnaryOp(u) => {
                let operand = self.emit_expr(&u.operand, scope);
                let wrap = matches!(u.operand.as_ref(), Expr::BinOp(_) | Expr::BoolOp(_) | Expr::Compare(_) | Expr::If(_));
                let inner = if wrap { format!("({operand})") } else { operand };
                match u.op {
                    UnaryOp::Not => format!("!{inner}"),
                    UnaryOp::USub => format!("-{inner}"),
                    UnaryOp::UAdd => inner,
                    UnaryOp::Invert => format!("(-{inner} - 1)"),
                }
            }
            Expr::Lambda(l) => {
                if l.parameters.as_ref().is_some_and(|p| p.vararg.is_some() || p.kwarg.is_some()) {
                    return self.note_expr_todo("lambda with `*args`/`**kwargs`");
                }
                let params: Vec<String> = l
                    .parameters
                    .as_ref()
                    .map(|p| {
                        p.posonlyargs
                            .iter()
                            .chain(&p.args)
                            .chain(&p.kwonlyargs)
                            .map(|arg| rhai_ident(arg.parameter.name.id.as_str()))
                            .collect()
                    })
                    .unwrap_or_default();
                let mut inner_scope = scope.clone();
                for p in &params {
                    inner_scope.declared.insert(p.clone());
                }
                let body = self.emit_expr(&l.body, &inner_scope);
                format!("|{}| {body}", params.join(", "))
            }
            Expr::If(i) => {
                let cond = self.emit_cond(&i.test, scope);
                let then_e = self.emit_expr(&i.body, scope);
                let else_e = self.emit_expr(&i.orelse, scope);
                format!("if {cond} {{ {then_e} }} else {{ {else_e} }}")
            }
            Expr::Dict(d) => self.emit_dict(d, scope),
            Expr::Set(s) => {
                let elts: Vec<String> = s.elts.iter().map(|e| self.emit_expr(e, scope)).collect();
                format!("[{}]", elts.join(", "))
            }
            Expr::ListComp(lc) => self.emit_list_comp(&lc.elt, &lc.generators, scope),
            Expr::SetComp(sc) => self.emit_list_comp(&sc.elt, &sc.generators, scope),
            Expr::Generator(g) => self.emit_list_comp(&g.elt, &g.generators, scope),
            Expr::DictComp(dc) => self.emit_dict_comp(&dc.key, &dc.value, &dc.generators, scope),
            Expr::Await(_) => self.note_expr_todo("`await` is not supported in Rhai"),
            Expr::Yield(_) | Expr::YieldFrom(_) => self.note_expr_todo("generators (`yield`) are not supported in Rhai"),
            Expr::Compare(c) => self.emit_compare(c, scope),
            Expr::Call(c) => self.emit_call(c, scope),
            Expr::FString(fs) => self.emit_fstring(fs, scope),
            Expr::TString(_) => self.note_expr_todo("template strings (t-strings) are not supported"),
            Expr::StringLiteral(s) => rhai_string(s.value.to_str()),
            Expr::BytesLiteral(b) => {
                let bytes: Vec<u8> = b.value.bytes().collect();
                match std::str::from_utf8(&bytes) {
                    Ok(s) => rhai_string(s),
                    Err(_) => self.note_expr_todo("non-UTF-8 bytes literal"),
                }
            }
            Expr::NumberLiteral(n) => match &n.value {
                Number::Int(i) => i.to_string(),
                Number::Float(f) => {
                    let s = f.to_string();
                    if s.contains('.') || s.contains('e') || s.contains('E') { s } else { format!("{s}.0") }
                }
                Number::Complex { .. } => self.note_expr_todo("complex number literal"),
            },
            Expr::BooleanLiteral(b) => if b.value { "true" } else { "false" }.to_string(),
            Expr::NoneLiteral(_) => "()".to_string(),
            Expr::EllipsisLiteral(_) => "()".to_string(),
            Expr::Attribute(a) => self.emit_attribute(a, scope),
            Expr::Subscript(s) => self.emit_subscript(s, scope),
            Expr::Starred(s) => self.emit_expr(&s.value, scope),
            Expr::Name(n) => self.emit_name(n.id.as_str(), scope),
            Expr::List(l) => {
                let elts: Vec<String> = l.elts.iter().map(|e| self.emit_expr(e, scope)).collect();
                format!("[{}]", elts.join(", "))
            }
            Expr::Tuple(t) => {
                let elts: Vec<String> = t.elts.iter().map(|e| self.emit_expr(e, scope)).collect();
                format!("[{}]", elts.join(", "))
            }
            Expr::Slice(_) => self.note_expr_todo("standalone slice object"),
            Expr::IpyEscapeCommand(_) => self.note_expr_todo("IPython escape"),
        }
    }

    fn emit_name(&mut self, name: &str, scope: &Scope) -> String {
        if let Some(ImportTarget::Symbol(m, sym)) = self.imports.get(name).cloned()
            && let Some(val) = stdlib_constant(&m, &sym)
        {
            return val.to_string();
        }
        self.var_ref(name, scope)
    }

    fn emit_attribute(&mut self, a: &ast::ExprAttribute, scope: &Scope) -> String {
        let attr = a.attr.id.as_str();
        // `crt.BUTTON_YESNO` etc. -> bare MessageBox constant.
        if matches!(a.value.as_ref(), Expr::Name(n) if n.id.as_str() == "crt") && is_crt_constant(attr) {
            return attr.to_string();
        }
        // `sys.argv` -> `ARGS`
        if self.resolves_to_module(&a.value, "sys") && attr == "argv" {
            return "ARGS".to_string();
        }
        // `os.linesep`, `os.sep`, `math.pi`, etc.
        if let Some(module) = self.resolved_module_name(&a.value)
            && let Some(val) = stdlib_constant(&module, attr)
        {
            return val.to_string();
        }
        let obj = self.emit_expr(&a.value, scope);
        format!("{obj}.{attr}")
    }

    fn emit_subscript(&mut self, s: &ast::ExprSubscript, scope: &Scope) -> String {
        // `os.environ["KEY"]` -> `env("KEY")`
        if let Expr::Attribute(a) = s.value.as_ref()
            && a.attr.id.as_str() == "environ"
            && self.resolves_to_module(&a.value, "os")
        {
            let key = self.emit_expr(&s.slice, scope);
            return format!("env({key})");
        }
        if let Expr::Name(n) = s.value.as_ref()
            && self.resolves_to_symbol(n.id.as_str(), "os", "environ")
        {
            let key = self.emit_expr(&s.slice, scope);
            return format!("env({key})");
        }

        let target = self.emit_expr(&s.value, scope);
        if let Expr::Slice(sl) = s.slice.as_ref() {
            if let Some(step) = &sl.step {
                let step_is_one = matches!(step.as_ref(), Expr::NumberLiteral(n) if matches!(&n.value, Number::Int(i) if i.as_i64() == Some(1)));
                if !step_is_one {
                    return self.note_expr_todo("slice with step is not supported by `slice()`");
                }
            }
            let start = sl.lower.as_deref().map(|e| self.emit_expr(e, scope)).unwrap_or_else(|| "0".to_string());
            return match &sl.upper {
                Some(upper) => {
                    let end = self.emit_expr(upper, scope);
                    format!("slice({target}, {start}, {end})")
                }
                None => format!("slice({target}, {start})"),
            };
        }

        let idx = self.emit_expr(&s.slice, scope);
        format!("{target}[{idx}]")
    }

    fn emit_binop(&mut self, b: &ast::ExprBinOp, scope: &Scope) -> String {
        // Python `%` string formatting: `"hello %s" % name`
        if b.op == Operator::Mod
            && let Expr::StringLiteral(s) = b.left.as_ref()
        {
            return self.emit_percent_format(s.value.to_str(), &b.right, scope);
        }
        // Python string repetition: `"-" * 10`
        if b.op == Operator::Mult
            && let Expr::StringLiteral(s) = b.left.as_ref()
        {
            let count = self.emit_expr(&b.right, scope);
            let lit = rhai_string(s.value.to_str());
            let r = self.fresh("rep");
            let i = self.fresh("i");
            return format!("{{ let {r} = \"\"; for {i} in 0..({count}) {{ {r} += {lit}; }} {r} }}");
        }

        let left = self.emit_binop_child(&b.left, b.op, false, scope);
        let right = self.emit_binop_child(&b.right, b.op, true, scope);
        let op = match b.op {
            Operator::Add => "+",
            Operator::Sub => "-",
            Operator::Mult => "*",
            Operator::Div => "/",
            Operator::Mod => "%",
            Operator::Pow => "**",
            Operator::LShift => "<<",
            Operator::RShift => ">>",
            Operator::BitOr => "|",
            Operator::BitXor => "^",
            Operator::BitAnd => "&",
            Operator::FloorDiv => "/",
            Operator::MatMult => return self.note_expr_todo("matrix multiplication operator `@`"),
        };
        format!("{left} {op} {right}")
    }

    fn emit_binop_child(&mut self, child: &Expr, parent_op: Operator, is_right: bool, scope: &Scope) -> String {
        let s = self.emit_expr(child, scope);
        let need_parens = match child {
            Expr::BoolOp(_) | Expr::Compare(_) | Expr::If(_) => true,
            Expr::BinOp(inner) => {
                let p_prec = op_prec(parent_op);
                let c_prec = op_prec(inner.op);
                c_prec < p_prec || (is_right && c_prec == p_prec && matches!(parent_op, Operator::Sub | Operator::Div | Operator::FloorDiv | Operator::Mod))
            }
            _ => false,
        };
        if need_parens { format!("({s})") } else { s }
    }

    fn emit_compare(&mut self, c: &ast::ExprCompare, scope: &Scope) -> String {
        let mut parts = Vec::new();
        let mut left = self.emit_expr(&c.left, scope);
        for (op, right_expr) in c.ops.iter().zip(c.comparators.iter()) {
            let right = self.emit_expr(right_expr, scope);
            let cmp = match op {
                CmpOp::Eq => format!("{left} == {right}"),
                CmpOp::NotEq => format!("{left} != {right}"),
                CmpOp::Lt => format!("{left} < {right}"),
                CmpOp::LtE => format!("{left} <= {right}"),
                CmpOp::Gt => format!("{left} > {right}"),
                CmpOp::GtE => format!("{left} >= {right}"),
                CmpOp::Is => format!("{left} == {right}"),
                CmpOp::IsNot => format!("{left} != {right}"),
                CmpOp::In => format!("{left} in {right}"),
                CmpOp::NotIn => format!("!({left} in {right})"),
            };
            parts.push(cmp);
            left = right;
        }
        if parts.len() == 1 {
            parts.into_iter().next().unwrap()
        } else {
            parts.into_iter().map(|p| format!("({p})")).collect::<Vec<_>>().join(" && ")
        }
    }

    fn emit_dict(&mut self, d: &ast::ExprDict, scope: &Scope) -> String {
        let all_literal_str_keys = d.items.iter().all(|item| matches!(item.key, Some(Expr::StringLiteral(_))));
        if all_literal_str_keys {
            let mut entries = Vec::with_capacity(d.items.len());
            for item in &d.items {
                if let Some(Expr::StringLiteral(k)) = &item.key {
                    let key = rhai_string(k.value.to_str());
                    let val = self.emit_expr(&item.value, scope);
                    entries.push(format!("{key}: {val}"));
                }
            }
            return format!("#{{ {} }}", entries.join(", "));
        }
        // Dynamic keys or `**other` dict unpacking -> block builder.
        let m = self.fresh("m");
        let mut code = format!("{{ let {m} = #{{}}; ");
        for item in &d.items {
            match &item.key {
                Some(k) => {
                    let key = self.emit_expr(k, scope);
                    let val = self.emit_expr(&item.value, scope);
                    let _ = write!(code, "{m}[{key}] = {val}; ");
                }
                None => {
                    let other = self.emit_expr(&item.value, scope);
                    let _ = write!(code, "{m}.mixin({other}); ");
                }
            }
        }
        let _ = write!(code, "{m} }}");
        code
    }

    fn emit_list_comp(&mut self, elt: &Expr, gens: &[ast::Comprehension], scope: &Scope) -> String {
        let res = self.fresh("res");
        let mut code = format!("{{ let {res} = []; ");
        self.emit_comp_loops(gens, 0, scope, &mut code, &|this, inner_scope, out| {
            let v = this.emit_expr(elt, inner_scope);
            let _ = write!(out, "{res}.push({v}); ");
        });
        let _ = write!(code, "{res} }}");
        code
    }

    fn emit_dict_comp(&mut self, key: &Expr, value: &Expr, gens: &[ast::Comprehension], scope: &Scope) -> String {
        let res = self.fresh("res");
        let mut code = format!("{{ let {res} = #{{}}; ");
        self.emit_comp_loops(gens, 0, scope, &mut code, &|this, inner_scope, out| {
            let k = this.emit_expr(key, inner_scope);
            let v = this.emit_expr(value, inner_scope);
            let _ = write!(out, "{res}[{k}] = {v}; ");
        });
        let _ = write!(code, "{res} }}");
        code
    }

    fn emit_comp_loops<F>(&mut self, gens: &[ast::Comprehension], idx: usize, scope: &Scope, out: &mut String, leaf: &F)
    where
        F: Fn(&mut Self, &Scope, &mut String),
    {
        if idx >= gens.len() {
            leaf(self, scope, out);
            return;
        }
        let g = &gens[idx];
        let iter = self.emit_iter_expr(&g.iter, scope);
        let mut inner = scope.clone();
        match &g.target {
            Expr::Name(n) => {
                let var = rhai_ident(n.id.as_str());
                inner.declared.insert(n.id.to_string());
                let _ = write!(out, "for {var} in {iter} {{ ");
            }
            other => {
                let item = self.fresh("it");
                let _ = write!(out, "for {item} in {iter} {{ ");
                if let Some(elts) = unpack_targets(other) {
                    for (i, e) in elts.iter().enumerate() {
                        if let Expr::Name(n) = e {
                            let var = rhai_ident(n.id.as_str());
                            inner.declared.insert(n.id.to_string());
                            let _ = write!(out, "let {var} = {item}[{i}]; ");
                        }
                    }
                }
            }
        }
        for cond in &g.ifs {
            let c = self.emit_cond(cond, &inner);
            let _ = write!(out, "if {c} {{ ");
        }
        self.emit_comp_loops(gens, idx + 1, &inner, out, leaf);
        for _ in &g.ifs {
            out.push_str("} ");
        }
        out.push_str("} ");
    }

    fn emit_iter_expr(&mut self, expr: &Expr, scope: &Scope) -> String {
        if let Expr::Call(call) = expr
            && matches!(call.func.as_ref(), Expr::Name(n) if n.id.as_str() == "range")
            && call.arguments.keywords.is_empty()
        {
            match call.arguments.args.as_ref() {
                [stop] => return format!("0..{}", self.emit_expr(stop, scope)),
                [start, stop] => return format!("{}..{}", self.emit_expr(start, scope), self.emit_expr(stop, scope)),
                _ => {}
            }
        }
        if let Expr::Name(n) = expr
            && let Some(file) = scope.open_files.get(n.id.as_str())
        {
            return format!("read_lines({})", file.path_expr);
        }
        self.emit_expr(expr, scope)
    }

    fn emit_fstring(&mut self, fs: &ast::ExprFString, scope: &Scope) -> String {
        let mut out = String::from("`");
        for part in fs.value.iter() {
            match part {
                FStringPart::Literal(lit) => push_rhai_template_text(&mut out, lit.value.as_ref()),
                FStringPart::FString(fstr) => {
                    for elem in &fstr.elements {
                        match elem {
                            InterpolatedStringElement::Literal(lit) => push_rhai_template_text(&mut out, lit.value.as_ref()),
                            InterpolatedStringElement::Interpolation(interp) => {
                                if let Some(dbg) = &interp.debug_text {
                                    push_rhai_template_text(&mut out, &dbg.leading);
                                }
                                let expr_str = self.emit_expr(&interp.expression, scope);
                                let spec = interp.format_spec.as_deref().and_then(static_format_spec);
                                let formatted = match (spec, interp.conversion) {
                                    (Some(sp), _) if !sp.is_empty() => format!("fmt({expr_str}, {})", rhai_string(&sp)),
                                    (_, ConversionFlag::Repr) => format!("`\"${{{expr_str}}}\"`"),
                                    _ => expr_str,
                                };
                                let _ = write!(out, "${{{formatted}}}");
                                if let Some(dbg) = &interp.debug_text {
                                    push_rhai_template_text(&mut out, &dbg.trailing);
                                }
                            }
                        }
                    }
                }
            }
        }
        out.push('`');
        out
    }

    fn emit_percent_format(&mut self, template: &str, rhs: &Expr, scope: &Scope) -> String {
        let mut out = String::from("`");
        let chars: Vec<char> = template.chars().collect();
        let mut i = 0;
        let mut arg_idx = 0usize;
        let tuple_args: Option<&[Expr]> = match rhs {
            Expr::Tuple(t) => Some(&t.elts),
            _ => None,
        };
        let mut plain_buf = String::new();

        while i < chars.len() {
            if chars[i] != '%' {
                plain_buf.push(chars[i]);
                i += 1;
                continue;
            }
            if i + 1 < chars.len() && chars[i + 1] == '%' {
                plain_buf.push('%');
                i += 2;
                continue;
            }
            push_rhai_template_text(&mut out, &plain_buf);
            plain_buf.clear();
            i += 1;

            // Optional mapping key `%(name)s`
            let key = if i < chars.len() && chars[i] == '(' {
                i += 1;
                let start = i;
                while i < chars.len() && chars[i] != ')' {
                    i += 1;
                }
                let k: String = chars[start..i].iter().collect();
                if i < chars.len() {
                    i += 1;
                }
                Some(k)
            } else {
                None
            };

            // Flags, width, precision
            let spec_start = i;
            while i < chars.len() && "#0- +".contains(chars[i]) {
                i += 1;
            }
            while i < chars.len() && chars[i].is_ascii_digit() {
                i += 1;
            }
            if i < chars.len() && chars[i] == '.' {
                i += 1;
                while i < chars.len() && chars[i].is_ascii_digit() {
                    i += 1;
                }
            }
            if i >= chars.len() {
                break;
            }
            let conv = chars[i];
            let spec_prefix: String = chars[spec_start..i].iter().collect();
            i += 1;

            let val_expr = if let Some(k) = key {
                let d = self.emit_expr(rhs, scope);
                format!("{d}[{}]", rhai_string(&k))
            } else if let Some(elts) = tuple_args {
                let e = elts.get(arg_idx).map(|e| self.emit_expr(e, scope)).unwrap_or_else(|| "()".into());
                arg_idx += 1;
                e
            } else {
                arg_idx += 1;
                self.emit_expr(rhs, scope)
            };

            let rhai_conv = match conv {
                'i' | 'u' => 'd',
                'r' | 's' => 's',
                other => other,
            };
            if spec_prefix.is_empty() && matches!(rhai_conv, 's' | 'd') {
                let _ = write!(out, "${{{val_expr}}}");
            } else {
                // Convert Python `%` left-align `-` to Python format-spec `<`.
                let mut spec = spec_prefix.replace('#', "");
                if let Some(rest) = spec.strip_prefix('-') {
                    spec = format!("<{rest}");
                }
                spec.push(rhai_conv);
                let _ = write!(out, "${{fmt({val_expr}, {})}}", rhai_string(&spec));
            }
        }
        push_rhai_template_text(&mut out, &plain_buf);
        out.push('`');
        out
    }

    fn emit_str_format(&mut self, template: &str, call: &ast::ExprCall, scope: &Scope) -> String {
        let mut out = String::from("`");
        let chars: Vec<char> = template.chars().collect();
        let mut i = 0;
        let mut auto_idx = 0usize;
        let mut plain = String::new();

        while i < chars.len() {
            if chars[i] == '{' {
                if i + 1 < chars.len() && chars[i + 1] == '{' {
                    plain.push('{');
                    i += 2;
                    continue;
                }
                push_rhai_template_text(&mut out, &plain);
                plain.clear();
                i += 1;
                let start = i;
                while i < chars.len() && chars[i] != '}' {
                    i += 1;
                }
                let field: String = chars[start..i].iter().collect();
                if i < chars.len() {
                    i += 1;
                }
                let (key_part, spec) = match field.split_once(':') {
                    Some((k, sp)) => (k, sp),
                    None => (field.as_str(), ""),
                };
                // Strip conversion like `!r` / `!s`
                let key_part = key_part.split('!').next().unwrap_or(key_part);
                let val_expr = if key_part.is_empty() {
                    let e = call.arguments.args.get(auto_idx).map(|e| self.emit_expr(e, scope)).unwrap_or_else(|| "()".into());
                    auto_idx += 1;
                    e
                } else if let Ok(n) = key_part.parse::<usize>() {
                    call.arguments.args.get(n).map(|e| self.emit_expr(e, scope)).unwrap_or_else(|| "()".into())
                } else if let Some(kw) = call.arguments.keywords.iter().find(|k| k.arg.as_ref().is_some_and(|a| a.id.as_str() == key_part)) {
                    self.emit_expr(&kw.value, scope)
                } else {
                    self.note_expr_todo(format!("unresolved format field `{{{field}}}`"))
                };

                if spec.is_empty() {
                    let _ = write!(out, "${{{val_expr}}}");
                } else {
                    let _ = write!(out, "${{fmt({val_expr}, {})}}", rhai_string(spec));
                }
            } else if chars[i] == '}' && i + 1 < chars.len() && chars[i + 1] == '}' {
                plain.push('}');
                i += 2;
            } else {
                plain.push(chars[i]);
                i += 1;
            }
        }
        push_rhai_template_text(&mut out, &plain);
        out.push('`');
        out
    }

    fn emit_call(&mut self, call: &ast::ExprCall, scope: &Scope) -> String {
        // 1. Attribute calls: stdlib modules, methods on values, crt.* normalization.
        if let Expr::Attribute(attr) = call.func.as_ref() {
            let method = attr.attr.id.as_str();

            // Open file reads (`f.read()`, `f.readlines()`, `f.readline()`)
            if let Expr::Name(n) = attr.value.as_ref()
                && let Some(file) = scope.open_files.get(n.id.as_str()).cloned()
            {
                match method {
                    "read" => return format!("read_file({})", file.path_expr),
                    "readlines" => return format!("read_lines({})", file.path_expr),
                    "readline" => return format!("read_lines({})[0]", file.path_expr),
                    _ => {}
                }
            }

            // Compiled regex methods: `pat.search(text)` -> `re_search(pat, text)`
            if let Expr::Name(n) = attr.value.as_ref()
                && scope.regex_patterns.contains(n.id.as_str())
            {
                let pat = self.var_ref(n.id.as_str(), scope);
                if let Some(res) = self.emit_regex_method(&pat, method, call, scope) {
                    return res;
                }
            }

            // Regex match object methods: `m.group()`, `m.group(1)`, `m.groups()`
            if method == "group" && call.arguments.keywords.is_empty() {
                let obj = self.emit_expr(&attr.value, scope);
                let idx = call.arguments.args.first().map(|a| self.emit_expr(a, scope)).unwrap_or_else(|| "0".into());
                return format!("{obj}[{idx}]");
            }
            if method == "groups" && call.arguments.args.is_empty() {
                let obj = self.emit_expr(&attr.value, scope);
                return format!("slice({obj}, 1)");
            }

            // `datetime.datetime.now().strftime(fmt)` / `datetime.now().strftime(fmt)`
            if method == "strftime"
                && call.arguments.args.len() == 1
                && self.is_datetime_now(&attr.value)
            {
                let fmt = self.emit_expr(&call.arguments.args[0], scope);
                return format!("strftime({fmt})");
            }

            // `os.environ.get("K", default)`
            if method == "get"
                && let Expr::Attribute(inner) = attr.value.as_ref()
                && inner.attr.id.as_str() == "environ"
                && self.resolves_to_module(&inner.value, "os")
            {
                return self.emit_env_get(call, scope);
            }
            if method == "get"
                && let Expr::Name(n) = attr.value.as_ref()
                && self.resolves_to_symbol(n.id.as_str(), "os", "environ")
            {
                return self.emit_env_get(call, scope);
            }

            // Stdlib module calls (`re.*`, `os.*`, `os.path.*`, `time.*`, `math.*`, `subprocess.*`)
            if let Some(module) = self.resolved_module_name(&attr.value)
                && let Some(res) = self.emit_stdlib_call(&module, method, call, scope)
            {
                return res;
            }

            // `"..." .format(...)`
            if method == "format"
                && let Expr::StringLiteral(s) = attr.value.as_ref()
            {
                return self.emit_str_format(s.value.to_str(), call, scope);
            }

            // `crt.Screen.WaitForStrings(...)` / `crt.Screen.ReadString(...)` variadic normalization
            if matches!(method, "WaitForStrings" | "ReadString") && call.arguments.args.len() >= 2 {
                return self.emit_wait_for_strings(attr, call, scope);
            }

            // Known Python string / list / dict methods
            if let Some(res) = self.emit_method_call(attr, method, call, scope) {
                return res;
            }

            // General method call (including `crt.*`): normalize known `crt` keyword args if any.
            let obj = self.emit_expr(&attr.value, scope);
            let args = self.emit_call_args(call, crt_param_order(method), scope);
            return format!("{obj}.{method}({args})");
        }

        // 2. Bare function calls: imported stdlib symbols, Python builtins, user functions.
        if let Expr::Name(n) = call.func.as_ref() {
            let name = n.id.as_str();

            if let Some(ImportTarget::Symbol(module, sym)) = self.imports.get(name).cloned()
                && let Some(res) = self.emit_stdlib_call(&module, &sym, call, scope)
            {
                return res;
            }

            if let Some(res) = self.emit_builtin_call(name, call, scope) {
                return res;
            }

            let target_name = self.var_ref(name, scope);
            let param_order = self.top_funcs.get(name).cloned();
            let args = self.emit_call_args_owned(call, param_order.as_deref(), scope);
            return format!("{target_name}({args})");
        }

        // 3. Callable expression (closure / returned fn)
        let callee = self.emit_expr(&call.func, scope);
        let args = self.emit_call_args(call, None, scope);
        format!("{callee}.call({args})")
    }

    fn emit_wait_for_strings(&mut self, attr: &ast::ExprAttribute, call: &ast::ExprCall, scope: &Scope) -> String {
        let obj = self.emit_expr(&attr.value, scope);
        let method = attr.attr.id.as_str();
        // If first arg is already a list/tuple literal, keep normal call.
        if matches!(call.arguments.args.first(), Some(Expr::List(_) | Expr::Tuple(_))) {
            let args = self.emit_call_args(call, crt_param_order(method), scope);
            return format!("{obj}.{method}({args})");
        }
        // Check if multiple string literals are passed variadically: WaitForStrings("a", "b", 5)
        let mut str_count = 0;
        for arg in &call.arguments.args {
            if matches!(arg, Expr::StringLiteral(_) | Expr::FString(_)) {
                str_count += 1;
            } else {
                break;
            }
        }
        if str_count >= 2 {
            let strs: Vec<String> = call.arguments.args[..str_count]
                .iter()
                .map(|a| self.emit_expr(a, scope))
                .collect();
            let mut args = vec![format!("[{}]", strs.join(", "))];
            for rest in &call.arguments.args[str_count..] {
                args.push(self.emit_expr(rest, scope));
            }
            return format!("{obj}.{method}({})", args.join(", "));
        }
        let args = self.emit_call_args(call, crt_param_order(method), scope);
        format!("{obj}.{method}({args})")
    }

    fn emit_env_get(&mut self, call: &ast::ExprCall, scope: &Scope) -> String {
        let key = call.arguments.args.first().map(|a| self.emit_expr(a, scope)).unwrap_or_else(|| "\"\"".into());
        if let Some(default) = call.arguments.args.get(1) {
            let def = self.emit_expr(default, scope);
            let e = self.fresh("e");
            format!("{{ let {e} = env({key}); if {e} != \"\" {{ {e} }} else {{ {def} }} }}")
        } else {
            format!("env({key})")
        }
    }

    fn emit_regex_method(&mut self, pat_expr: &str, method: &str, call: &ast::ExprCall, scope: &Scope) -> Option<String> {
        let helper = match method {
            "search" => "re_search",
            "match" => "re_match",
            "findall" => "re_findall",
            "split" => "re_split",
            "sub" => {
                if call.arguments.args.len() >= 2 {
                    let repl = self.emit_expr(&call.arguments.args[0], scope);
                    let text = self.emit_expr(&call.arguments.args[1], scope);
                    return Some(format!("re_sub({pat_expr}, {repl}, {text})"));
                }
                return None;
            }
            _ => return None,
        };
        let text = call.arguments.args.first().map(|a| self.emit_expr(a, scope)).unwrap_or_else(|| "\"\"".into());
        Some(format!("{helper}({pat_expr}, {text})"))
    }

    fn emit_stdlib_call(&mut self, module: &str, func: &str, call: &ast::ExprCall, scope: &Scope) -> Option<String> {
        match (module, func) {
            ("subprocess", _) => Some(self.note_expr_todo(format!("`subprocess.{func}()` is not supported in Rhai (running programs is disabled)"))),
            ("os", "system" | "popen" | "spawnl" | "spawnv" | "execv" | "execl") => {
                Some(self.note_expr_todo(format!("`os.{func}()` is not supported in Rhai (running programs is disabled)")))
            }
            ("os", "getenv") => Some(self.emit_env_get(call, scope)),
            ("os.path", "join") => {
                if call.arguments.args.is_empty() {
                    return Some("\"\"".into());
                }
                let mut acc = self.emit_expr(&call.arguments.args[0], scope);
                for part in &call.arguments.args[1..] {
                    let p = self.emit_expr(part, scope);
                    acc = format!("path_join({acc}, {p})");
                }
                Some(acc)
            }
            ("os.path", "dirname") if call.arguments.args.len() == 1 => {
                Some(format!("dir_name({})", self.emit_expr(&call.arguments.args[0], scope)))
            }
            ("os.path", "basename") if call.arguments.args.len() == 1 => {
                Some(format!("base_name({})", self.emit_expr(&call.arguments.args[0], scope)))
            }
            ("os.path", "exists" | "isfile") if call.arguments.args.len() == 1 => {
                Some(format!("file_exists({})", self.emit_expr(&call.arguments.args[0], scope)))
            }
            ("os.path", "expanduser") if call.arguments.args.len() == 1 => {
                if let Expr::StringLiteral(s) = &call.arguments.args[0] {
                    let raw = s.value.to_str();
                    if raw == "~" {
                        return Some("{ let _h = env(\"HOME\"); if _h != \"\" { _h } else { env(\"USERPROFILE\") } }".into());
                    }
                    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
                        return Some(format!(
                            "path_join({{ let _h = env(\"HOME\"); if _h != \"\" {{ _h }} else {{ env(\"USERPROFILE\") }} }}, {})",
                            rhai_string(rest)
                        ));
                    }
                }
                Some(self.note_expr_todo("`os.path.expanduser()` with dynamic path"))
            }
            ("os.path", "abspath" | "normpath" | "realpath") if call.arguments.args.len() == 1 => {
                Some(self.emit_expr(&call.arguments.args[0], scope))
            }
            ("re", "search" | "match" | "findall" | "split") if call.arguments.args.len() >= 2 => {
                let helper = match func {
                    "search" => "re_search",
                    "match" => "re_match",
                    "findall" => "re_findall",
                    _ => "re_split",
                };
                let flags = call.arguments.args.get(2).or_else(|| {
                    call.arguments.keywords.iter().find(|k| k.arg.as_ref().is_some_and(|a| a.id.as_str() == "flags")).map(|k| &k.value)
                });
                let pat = self.emit_regex_pattern(&call.arguments.args[0], flags, scope);
                let text = self.emit_expr(&call.arguments.args[1], scope);
                Some(format!("{helper}({pat}, {text})"))
            }
            ("re", "sub") if call.arguments.args.len() >= 3 => {
                let flags = call.arguments.args.get(4).or_else(|| {
                    call.arguments.keywords.iter().find(|k| k.arg.as_ref().is_some_and(|a| a.id.as_str() == "flags")).map(|k| &k.value)
                });
                let pat = self.emit_regex_pattern(&call.arguments.args[0], flags, scope);
                let repl = self.emit_expr(&call.arguments.args[1], scope);
                let text = self.emit_expr(&call.arguments.args[2], scope);
                Some(format!("re_sub({pat}, {repl}, {text})"))
            }
            ("re", "compile") if !call.arguments.args.is_empty() => {
                let flags = call.arguments.args.get(1).or_else(|| {
                    call.arguments.keywords.iter().find(|k| k.arg.as_ref().is_some_and(|a| a.id.as_str() == "flags")).map(|k| &k.value)
                });
                Some(self.emit_regex_pattern(&call.arguments.args[0], flags, scope))
            }
            ("time", "sleep") if call.arguments.args.len() == 1 => {
                let arg = &call.arguments.args[0];
                let ms = match arg {
                    Expr::NumberLiteral(n) => match &n.value {
                        Number::Int(i) => i.as_i64().map(|v| (v * 1000).to_string()),
                        Number::Float(f) => Some(((*f * 1000.0).round() as i64).to_string()),
                        Number::Complex { .. } => None,
                    },
                    _ => None,
                };
                match ms {
                    Some(v) => Some(format!("crt.Sleep({v})")),
                    None => Some(format!("crt.Sleep(round(({}) * 1000.0).to_int())", self.emit_expr(arg, scope))),
                }
            }
            ("time", "time") if call.arguments.args.is_empty() => Some("unix_time()".into()),
            ("time", "strftime") if call.arguments.args.len() == 1 => {
                Some(format!("strftime({})", self.emit_expr(&call.arguments.args[0], scope)))
            }
            ("math", "floor" | "ceil" | "sqrt" | "abs" | "round") if call.arguments.args.len() == 1 => {
                Some(format!("{func}({})", self.emit_expr(&call.arguments.args[0], scope)))
            }
            ("math", "fabs") if call.arguments.args.len() == 1 => {
                Some(format!("abs({})", self.emit_expr(&call.arguments.args[0], scope)))
            }
            _ => None,
        }
    }

    fn emit_regex_pattern(&mut self, pat: &Expr, flags: Option<&Expr>, scope: &Scope) -> String {
        let mut prefix = String::new();
        if let Some(fl) = flags {
            let names = collect_flag_names(fl);
            if names.iter().any(|n| matches!(n.as_str(), "IGNORECASE" | "I")) {
                prefix.push('i');
            }
            if names.iter().any(|n| matches!(n.as_str(), "MULTILINE" | "M")) {
                prefix.push('m');
            }
            if names.iter().any(|n| matches!(n.as_str(), "DOTALL" | "S")) {
                prefix.push('s');
            }
        }
        if prefix.is_empty() {
            return self.emit_expr(pat, scope);
        }
        if let Expr::StringLiteral(s) = pat {
            return rhai_string(&format!("(?{prefix}){}", s.value.to_str()));
        }
        format!("{} + ({})", rhai_string(&format!("(?{prefix})")), self.emit_expr(pat, scope))
    }

    fn emit_builtin_call(&mut self, name: &str, call: &ast::ExprCall, scope: &Scope) -> Option<String> {
        let args = &call.arguments.args;
        match name {
            "len" if args.len() == 1 => Some(format!("{}.len()", self.emit_receiver(&args[0], scope))),
            "str" => match args.first() {
                Some(a) => Some(format!("{}.to_string()", self.emit_receiver(a, scope))),
                None => Some("\"\"".into()),
            },
            "int" => match args.first() {
                Some(a) => {
                    let v = self.emit_expr(a, scope);
                    if let Some(base) = args.get(1) {
                        let b = self.emit_expr(base, scope);
                        Some(format!("parse_int({v}.to_string(), {b})"))
                    } else {
                        Some(format!("parse_int({v}.to_string())"))
                    }
                }
                None => Some("0".into()),
            },
            "float" => match args.first() {
                Some(a) => Some(format!("parse_float({}.to_string())", self.emit_receiver(a, scope))),
                None => Some("0.0".into()),
            },
            "bool" => match args.first() {
                Some(a) => {
                    let v = self.emit_expr(a, scope);
                    let b = self.fresh("b");
                    Some(format!("{{ let {b} = {v}; {b} != () && {b} != false && {b} != 0 && {b} != \"\" }}"))
                }
                None => Some("false".into()),
            },
            "abs" if args.len() == 1 => Some(format!("abs({})", self.emit_expr(&args[0], scope))),
            "round" if args.len() == 1 => Some(format!("round({})", self.emit_expr(&args[0], scope))),
            "min" | "max" if args.len() == 2 => {
                Some(format!("{name}({}, {})", self.emit_expr(&args[0], scope), self.emit_expr(&args[1], scope)))
            }
            "print" => {
                if args.is_empty() {
                    return Some("status(\"\")".into());
                }
                if args.len() == 1 {
                    return Some(format!("status({}.to_string())", self.emit_receiver(&args[0], scope)));
                }
                let sep = call
                    .arguments
                    .keywords
                    .iter()
                    .find(|k| k.arg.as_ref().is_some_and(|a| a.id.as_str() == "sep"))
                    .map(|k| self.emit_expr(&k.value, scope))
                    .unwrap_or_else(|| "\" \"".into());
                let parts: Vec<String> = args.iter().map(|a| format!("{}.to_string()", self.emit_receiver(a, scope))).collect();
                Some(format!("status({})", parts.join(&format!(" + {sep} + "))))
            }
            "input" => match args.first() {
                Some(a) => Some(format!("prompt({})", self.emit_expr(a, scope))),
                None => Some("prompt(\"\")".into()),
            },
            "list" => match args.first() {
                Some(a) => {
                    if let Expr::Call(inner) = a
                        && matches!(inner.func.as_ref(), Expr::Name(n) if n.id.as_str() == "range")
                    {
                        let range = self.emit_iter_expr(a, scope);
                        let r = self.fresh("r");
                        let i = self.fresh("i");
                        return Some(format!("{{ let {r} = []; for {i} in {range} {{ {r}.push({i}); }} {r} }}"));
                    }
                    Some(self.emit_expr(a, scope))
                }
                None => Some("[]".into()),
            },
            "tuple" | "set" => match args.first() {
                Some(a) => Some(self.emit_expr(a, scope)),
                None => Some("[]".into()),
            },
            "dict" if args.is_empty() && call.arguments.keywords.is_empty() => Some("#{}".into()),
            "sorted" if args.len() == 1 && call.arguments.keywords.is_empty() => {
                let v = self.emit_expr(&args[0], scope);
                let s = self.fresh("s");
                Some(format!("{{ let {s} = {v}; {s}.sort(); {s} }}"))
            }
            "reversed" if args.len() == 1 => {
                let v = self.emit_expr(&args[0], scope);
                let r = self.fresh("r");
                Some(format!("{{ let {r} = {v}; {r}.reverse(); {r} }}"))
            }
            "sum" if args.len() == 1 => {
                let v = self.emit_expr(&args[0], scope);
                let s = self.fresh("sum");
                let x = self.fresh("x");
                Some(format!("{{ let {s} = 0; for {x} in {v} {{ {s} += {x}; }} {s} }}"))
            }
            "any" if args.len() == 1 => {
                let v = self.emit_expr(&args[0], scope);
                let ok = self.fresh("ok");
                let x = self.fresh("x");
                Some(format!("{{ let {ok} = false; for {x} in {v} {{ if {x} {{ {ok} = true; break; }} }} {ok} }}"))
            }
            "all" if args.len() == 1 => {
                let v = self.emit_expr(&args[0], scope);
                let ok = self.fresh("ok");
                let x = self.fresh("x");
                Some(format!("{{ let {ok} = true; for {x} in {v} {{ if !({x}) {{ {ok} = false; break; }} }} {ok} }}"))
            }
            "hex" if args.len() == 1 => Some(format!("\"0x\" + fmt({}, \"x\")", self.emit_expr(&args[0], scope))),
            "isinstance" if args.len() == 2 => {
                let v = self.emit_expr(&args[0], scope);
                if let Expr::Name(ty) = &args[1] {
                    let rhai_ty = match ty.id.as_str() {
                        "str" => Some("string"),
                        "int" => Some("i64"),
                        "float" => Some("f64"),
                        "bool" => Some("bool"),
                        "list" | "tuple" => Some("array"),
                        "dict" => Some("map"),
                        _ => None,
                    };
                    if let Some(t) = rhai_ty {
                        return Some(format!("type_of({v}) == \"{t}\""));
                    }
                }
                Some(self.note_expr_todo("`isinstance()` with custom type"))
            }
            "range" => {
                let range = self.emit_iter_expr(&Expr::Call(call.clone()), scope);
                let r = self.fresh("r");
                let i = self.fresh("i");
                Some(format!("{{ let {r} = []; for {i} in {range} {{ {r}.push({i}); }} {r} }}"))
            }
            "open" => Some(self.note_expr_todo("`open()` outside `with` or simple assignment")),
            _ => None,
        }
    }

    fn emit_method_call(&mut self, attr: &ast::ExprAttribute, method: &str, call: &ast::ExprCall, scope: &Scope) -> Option<String> {
        let args = &call.arguments.args;

        match method {
            // String methods (Rhai `trim` and `replace` mutate in place and return `()`, so wrap!)
            "strip" => {
                let r = self.emit_expr(&attr.value, scope);
                if args.is_empty() {
                    let s = self.fresh("s");
                    Some(format!("{{ let {s} = {r}; {s}.trim(); {s} }}"))
                } else {
                    let pat = self.emit_expr(&args[0], scope);
                    if let Expr::StringLiteral(lit) = &args[0] {
                        let esc = escape_regex_class(lit.value.to_str());
                        Some(format!("re_sub({}, \"\", {r})", rhai_string(&format!("^[{esc}]+|[{esc}]+$"))))
                    } else {
                        Some(format!("re_sub(\"^[\" + {pat} + \"]+|[\" + {pat} + \"]+$\", \"\", {r})"))
                    }
                }
            }
            "lstrip" => {
                let r = self.emit_expr(&attr.value, scope);
                if args.is_empty() {
                    Some(format!("re_sub(\"^\\\\s+\", \"\", {r})"))
                } else if let Expr::StringLiteral(lit) = &args[0] {
                    let esc = escape_regex_class(lit.value.to_str());
                    Some(format!("re_sub({}, \"\", {r})", rhai_string(&format!("^[{esc}]+"))))
                } else {
                    let pat = self.emit_expr(&args[0], scope);
                    Some(format!("re_sub(\"^[\" + {pat} + \"]+\", \"\", {r})"))
                }
            }
            "rstrip" => {
                let r = self.emit_expr(&attr.value, scope);
                if args.is_empty() {
                    Some(format!("re_sub(\"\\\\s+$\", \"\", {r})"))
                } else if let Expr::StringLiteral(lit) = &args[0] {
                    let esc = escape_regex_class(lit.value.to_str());
                    Some(format!("re_sub({}, \"\", {r})", rhai_string(&format!("[{esc}]+$"))))
                } else {
                    let pat = self.emit_expr(&args[0], scope);
                    Some(format!("re_sub(\"[\" + {pat} + \"]+$\", \"\", {r})"))
                }
            }
            "lower" if args.is_empty() => Some(format!("{}.to_lower()", self.emit_receiver(&attr.value, scope))),
            "upper" if args.is_empty() => Some(format!("{}.to_upper()", self.emit_receiver(&attr.value, scope))),
            "startswith" if args.len() == 1 => {
                let r = self.emit_receiver(&attr.value, scope);
                Some(format!("{r}.starts_with({})", self.emit_expr(&args[0], scope)))
            }
            "endswith" if args.len() == 1 => {
                let r = self.emit_receiver(&attr.value, scope);
                Some(format!("{r}.ends_with({})", self.emit_expr(&args[0], scope)))
            }
            "find" | "index" if args.len() == 1 => {
                let r = self.emit_receiver(&attr.value, scope);
                Some(format!("{r}.index_of({})", self.emit_expr(&args[0], scope)))
            }
            "replace" if args.len() == 2 => {
                let r = self.emit_expr(&attr.value, scope);
                let a = self.emit_expr(&args[0], scope);
                let b = self.emit_expr(&args[1], scope);
                let s = self.fresh("s");
                Some(format!("{{ let {s} = {r}; {s}.replace({a}, {b}); {s} }}"))
            }
            "split" => {
                let r = self.emit_expr(&attr.value, scope);
                if args.is_empty() {
                    let s = self.fresh("s");
                    Some(format!("{{ let {s} = {r}; {s}.trim(); if {s} == \"\" {{ [] }} else {{ re_split(\"\\\\s+\", {s}) }} }}"))
                } else if args.len() == 1 {
                    let sep = self.emit_expr(&args[0], scope);
                    Some(format!("{}.split({sep})", self.emit_receiver(&attr.value, scope)))
                } else {
                    let sep = self.emit_expr(&args[0], scope);
                    let max = self.emit_expr(&args[1], scope);
                    Some(format!("{}.split({sep}, ({max}) + 1)", self.emit_receiver(&attr.value, scope)))
                }
            }
            "splitlines" if args.is_empty() => {
                let r = self.emit_expr(&attr.value, scope);
                Some(format!("re_split(\"\\\\r?\\\\n\", {r})"))
            }
            "join" if args.len() == 1 => {
                let sep = self.emit_expr(&attr.value, scope);
                let list = self.emit_expr(&args[0], scope);
                let out = self.fresh("j");
                let v = self.fresh("v");
                let i = self.fresh("i");
                Some(format!("{{ let {out} = \"\"; for ({v}, {i}) in {list} {{ if {i} > 0 {{ {out} += {sep}; }} {out} += {v}.to_string(); }} {out} }}"))
            }
            "isdigit" if args.is_empty() => Some(format!("re_match(\"^\\\\d+$\", {}).len() > 0", self.emit_expr(&attr.value, scope))),
            "isalpha" if args.is_empty() => Some(format!("re_match(\"^[A-Za-z]+$\", {}).len() > 0", self.emit_expr(&attr.value, scope))),
            "isalnum" if args.is_empty() => Some(format!("re_match(\"^[A-Za-z0-9]+$\", {}).len() > 0", self.emit_expr(&attr.value, scope))),
            // List methods
            "append" if args.len() == 1 => {
                let r = self.emit_receiver(&attr.value, scope);
                Some(format!("{r}.push({})", self.emit_expr(&args[0], scope)))
            }
            "extend" if args.len() == 1 => {
                let r = self.emit_receiver(&attr.value, scope);
                Some(format!("{r}.append({})", self.emit_expr(&args[0], scope)))
            }
            // Dict methods
            "get" if args.len() == 1 || args.len() == 2 => {
                let d = self.emit_expr(&attr.value, scope);
                let k = self.emit_expr(&args[0], scope);
                let def = args.get(1).map(|a| self.emit_expr(a, scope)).unwrap_or_else(|| "()".into());
                let m = self.fresh("d");
                let kv = self.fresh("k");
                Some(format!("{{ let {m} = {d}; let {kv} = {k}; if {kv} in {m} {{ {m}[{kv}] }} else {{ {def} }} }}"))
            }
            "update" if args.len() == 1 => {
                let r = self.emit_receiver(&attr.value, scope);
                Some(format!("{r}.mixin({})", self.emit_expr(&args[0], scope)))
            }
            _ => None,
        }
    }

    fn emit_receiver(&mut self, expr: &Expr, scope: &Scope) -> String {
        let s = self.emit_expr(expr, scope);
        if matches!(expr, Expr::BinOp(_) | Expr::BoolOp(_) | Expr::Compare(_) | Expr::UnaryOp(_) | Expr::If(_)) {
            format!("({s})")
        } else {
            s
        }
    }

    fn emit_call_args(&mut self, call: &ast::ExprCall, param_order: Option<&[&str]>, scope: &Scope) -> String {
        let owned: Option<Vec<String>> = param_order.map(|s| s.iter().map(|&p| p.to_string()).collect());
        self.emit_call_args_owned(call, owned.as_deref(), scope)
    }

    fn emit_call_args_owned(&mut self, call: &ast::ExprCall, param_order: Option<&[String]>, scope: &Scope) -> String {
        let mut positional: Vec<String> = call.arguments.args.iter().map(|a| self.emit_expr(a, scope)).collect();
        if call.arguments.keywords.is_empty() {
            return positional.join(", ");
        }
        if let Some(params) = param_order {
            let mut kw_map: HashMap<&str, String> = HashMap::new();
            let mut all_known = true;
            for kw in &call.arguments.keywords {
                if let Some(arg) = &kw.arg {
                    if params.iter().any(|p| p == arg.id.as_str()) {
                        kw_map.insert(arg.id.as_str(), self.emit_expr(&kw.value, scope));
                    } else {
                        all_known = false;
                        break;
                    }
                } else {
                    all_known = false;
                    break;
                }
            }
            if all_known {
                let mut slots: Vec<Option<String>> = positional.into_iter().map(Some).collect();
                for (i, pname) in params.iter().enumerate() {
                    if let Some(val) = kw_map.remove(pname.as_str()) {
                        if slots.len() <= i {
                            slots.resize(i + 1, None);
                        }
                        slots[i] = Some(val);
                    }
                }
                let args: Vec<String> = slots.into_iter().map(|s| s.unwrap_or_else(|| "()".into())).collect();
                return args.join(", ");
            }
        }
        for kw in &call.arguments.keywords {
            let v = self.emit_expr(&kw.value, scope);
            let label = kw.arg.as_ref().map(|a| a.id.as_str()).unwrap_or("**kwargs");
            positional.push(format!("{v} /* TODO: keyword argument `{label}` */"));
            self.todos.push(TodoItem {
                line: self.line_num,
                message: format!("keyword argument `{label}` requires positional order in Rhai"),
            });
        }
        positional.join(", ")
    }

    fn resolved_module_name(&self, expr: &Expr) -> Option<String> {
        match expr {
            Expr::Name(n) => match self.imports.get(n.id.as_str()) {
                Some(ImportTarget::Module(m)) => Some(m.clone()),
                _ => {
                    // Allow `subprocess.*` even if imported via unsupported-import TODO.
                    if n.id.as_str() == "subprocess" { Some("subprocess".into()) } else { None }
                }
            },
            Expr::Attribute(a) => {
                let parent = self.resolved_module_name(&a.value)?;
                Some(format!("{parent}.{}", a.attr.id))
            }
            _ => None,
        }
    }

    fn resolves_to_module(&self, expr: &Expr, target: &str) -> bool {
        self.resolved_module_name(expr).as_deref() == Some(target)
    }

    fn resolves_to_symbol(&self, local: &str, module: &str, sym: &str) -> bool {
        matches!(self.imports.get(local), Some(ImportTarget::Symbol(m, s)) if m == module && s == sym)
    }

    fn is_datetime_now(&self, expr: &Expr) -> bool {
        let Expr::Call(call) = expr else {
            return false;
        };
        let Expr::Attribute(attr) = call.func.as_ref() else {
            return false;
        };
        if !matches!(attr.attr.id.as_str(), "now" | "today") {
            return false;
        }
        match attr.value.as_ref() {
            Expr::Name(n) => self.resolves_to_symbol(n.id.as_str(), "datetime", "datetime"),
            Expr::Attribute(a) => a.attr.id.as_str() == "datetime" && self.resolves_to_module(&a.value, "datetime"),
            _ => false,
        }
    }

    fn is_regex_match_call(&self, expr: &Expr, scope: &Scope) -> bool {
        let Expr::Call(call) = expr else {
            return false;
        };
        match call.func.as_ref() {
            Expr::Attribute(a) => {
                let m = a.attr.id.as_str();
                if !matches!(m, "search" | "match") {
                    return false;
                }
                if self.resolves_to_module(&a.value, "re") {
                    return true;
                }
                matches!(a.value.as_ref(), Expr::Name(n) if scope.regex_patterns.contains(n.id.as_str()))
            }
            Expr::Name(n) => {
                self.resolves_to_symbol(n.id.as_str(), "re", "search")
                    || self.resolves_to_symbol(n.id.as_str(), "re", "match")
            }
            _ => false,
        }
    }

    fn is_regex_compile_call(&self, expr: &Expr) -> bool {
        let Expr::Call(call) = expr else {
            return false;
        };
        match call.func.as_ref() {
            Expr::Attribute(a) => a.attr.id.as_str() == "compile" && self.resolves_to_module(&a.value, "re"),
            Expr::Name(n) => self.resolves_to_symbol(n.id.as_str(), "re", "compile"),
            _ => false,
        }
    }

    fn is_string_expr(&self, expr: &Expr) -> bool {
        match expr {
            Expr::StringLiteral(_) | Expr::FString(_) => true,
            Expr::Call(call) => match call.func.as_ref() {
                Expr::Name(n) => matches!(n.id.as_str(), "str" | "input"),
                Expr::Attribute(a) => matches!(
                    a.attr.id.as_str(),
                    "strip"
                        | "lstrip"
                        | "rstrip"
                        | "lower"
                        | "upper"
                        | "replace"
                        | "join"
                        | "format"
                        | "read"
                        | "readline"
                        | "Prompt"
                        | "FileOpenDialog"
                        | "FileSaveDialog"
                        | "ReadString"
                        | "Get"
                        | "Get2"
                        | "GetLastErrorMessage"
                        | "strftime"
                        | "dirname"
                        | "basename"
                ),
                _ => false,
            },
            Expr::Attribute(a) => matches!(a.attr.id.as_str(), "Text" | "Caption" | "Selection" | "ScriptFullName"),
            _ => false,
        }
    }
}

fn is_seq_expr(expr: &Expr) -> bool {
    match expr {
        Expr::List(_) | Expr::Tuple(_) | Expr::Set(_) | Expr::Dict(_) | Expr::ListComp(_) | Expr::SetComp(_) | Expr::DictComp(_) => true,
        Expr::Call(call) => match call.func.as_ref() {
            Expr::Name(n) => matches!(n.id.as_str(), "list" | "tuple" | "set" | "dict" | "sorted" | "reversed"),
            Expr::Attribute(a) => matches!(a.attr.id.as_str(), "split" | "splitlines" | "readlines" | "findall" | "keys" | "values"),
            _ => false,
        },
        _ => false,
    }
}

fn is_known_module(name: &str) -> bool {
    matches!(
        name,
        "os" | "os.path" | "re" | "time" | "datetime" | "sys" | "math" | "io" | "codecs" | "string"
    )
}

fn stdlib_constant(module: &str, name: &str) -> Option<&'static str> {
    match (module, name) {
        ("os", "linesep") => Some("\"\\n\""),
        ("os", "sep") => Some("\"/\""),
        ("math", "pi") => Some("3.141592653589793"),
        ("math", "e") => Some("2.718281828459045"),
        _ => None,
    }
}

fn crt_param_order(method: &str) -> Option<&'static [&'static str]> {
    Some(match method {
        "MessageBox" => &["message", "title", "buttons"],
        "Prompt" => &["message", "title", "default", "isPassword"],
        "FileOpenDialog" => &["title", "buttonLabel", "defaultFilename", "filter"],
        "FileSaveDialog" => &["title", "defaultFilename", "filter"],
        "WaitForString" | "WaitForStrings" | "ReadString" => &["strings", "timeout", "bCaseInsensitive"],
        "ConnectInTab" => &["arg", "bWaitForAuth", "bSuppressErrorPopup"],
        _ => return None,
    })
}

fn op_prec(op: Operator) -> u8 {
    match op {
        Operator::BitOr => 1,
        Operator::BitXor => 2,
        Operator::BitAnd => 3,
        Operator::LShift | Operator::RShift => 4,
        Operator::Add | Operator::Sub => 5,
        Operator::Mult | Operator::Div | Operator::FloorDiv | Operator::Mod | Operator::MatMult => 6,
        Operator::Pow => 7,
    }
}

fn unpack_targets(expr: &Expr) -> Option<&[Expr]> {
    match expr {
        Expr::Tuple(t) => Some(&t.elts),
        Expr::List(l) => Some(&l.elts),
        _ => None,
    }
}

fn literal_seq(expr: &Expr) -> Option<&[Expr]> {
    match expr {
        Expr::Tuple(t) => Some(&t.elts),
        Expr::List(l) => Some(&l.elts),
        _ => None,
    }
}

fn is_negative_literal(expr: &Expr) -> bool {
    matches!(expr, Expr::UnaryOp(u) if u.op == UnaryOp::USub && matches!(u.operand.as_ref(), Expr::NumberLiteral(_)))
}

fn is_main_guard(expr: &Expr) -> bool {
    match expr {
        Expr::Compare(c) if c.ops.len() == 1 && c.comparators.len() == 1 => {
            let is_name = |e: &Expr| matches!(e, Expr::Name(n) if n.id.as_str() == "__name__");
            let is_main = |e: &Expr| matches!(e, Expr::StringLiteral(s) if matches!(s.value.to_str(), "__main__" | "__builtin__"));
            match c.ops[0] {
                CmpOp::Eq => (is_name(&c.left) && is_main(&c.comparators[0])) || (is_main(&c.left) && is_name(&c.comparators[0])),
                CmpOp::In => {
                    is_name(&c.left)
                        && literal_seq(&c.comparators[0]).is_some_and(|elts| !elts.is_empty() && elts.iter().all(is_main))
                }
                _ => false,
            }
        }
        Expr::BoolOp(b) if b.op == BoolOp::Or => b.values.iter().all(is_main_guard),
        _ => false,
    }
}

fn static_format_spec(spec: &ast::InterpolatedStringFormatSpec) -> Option<String> {
    let mut out = String::new();
    for elem in &spec.elements {
        match elem {
            InterpolatedStringElement::Literal(lit) => out.push_str(lit.value.as_ref()),
            InterpolatedStringElement::Interpolation(_) => return None,
        }
    }
    Some(out)
}

fn collect_flag_names(expr: &Expr) -> Vec<String> {
    let mut out = Vec::new();
    match expr {
        Expr::Name(n) => out.push(n.id.to_string()),
        Expr::Attribute(a) => out.push(a.attr.id.to_string()),
        Expr::BinOp(b) if b.op == Operator::BitOr => {
            out.extend(collect_flag_names(&b.left));
            out.extend(collect_flag_names(&b.right));
        }
        _ => {}
    }
    out
}

fn rhai_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\x{:02x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn push_rhai_template_text(out: &mut String, s: &str) {
    let chars: Vec<char> = s.chars().collect();
    for (i, &ch) in chars.iter().enumerate() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '`' => out.push_str("\\`"),
            '$' if chars.get(i + 1) == Some(&'{') => out.push_str("\\$"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\x{:02x}", c as u32);
            }
            c => out.push(c),
        }
    }
}

fn escape_regex_class(s: &str) -> String {
    let mut out = String::new();
    for ch in s.chars() {
        if matches!(ch, '\\' | '[' | ']' | '^' | '-') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

// ---- AST analysis helpers for globals and block-scope hoisting ----

fn is_compound_stmt(stmt: &Stmt) -> bool {
    matches!(stmt, Stmt::If(_) | Stmt::For(_) | Stmt::While(_) | Stmt::Try(_) | Stmt::With(_))
}

fn collect_hoist_candidates(
    stmt: &Stmt,
    later_reads: &HashSet<String>,
    scope: &Scope,
    module_globals: &HashSet<String>,
    out: &mut Vec<String>,
) {
    let mut assigned = Vec::new();
    collect_assigned_ordered(stmt, &mut assigned);
    // Also collect variables assigned in `try` body that are read in `except`/`else`/`finally`.
    let mut sibling_reads = HashSet::new();
    if let Stmt::Try(t) = stmt {
        for h in &t.handlers {
            let ExceptHandler::ExceptHandler(e) = h;
            for s in &e.body {
                collect_read_names_in_stmt(s, &mut sibling_reads);
            }
        }
        for s in t.orelse.iter().chain(&t.finalbody) {
            collect_read_names_in_stmt(s, &mut sibling_reads);
        }
    }

    let mut seen = HashSet::new();
    for name in assigned {
        if name == "_"
            || !seen.insert(name.clone())
            || scope.declared.contains(&name)
            || scope.fn_globals.contains(&name)
            || module_globals.contains(&name)
        {
            continue;
        }
        if later_reads.contains(&name) || sibling_reads.contains(&name) {
            out.push(name);
        }
    }
}

fn collect_reads_after(stmts: &[Stmt]) -> HashSet<String> {
    let mut out = HashSet::new();
    for s in stmts {
        collect_read_names_in_stmt(s, &mut out);
    }
    out
}

fn collect_assigned_ordered(stmt: &Stmt, out: &mut Vec<String>) {
    let mut set = HashSet::new();
    collect_assigned_in_stmt(stmt, &mut set);
    let mut list: Vec<String> = set.into_iter().collect();
    list.sort();
    out.extend(list);
}

fn collect_target_names(expr: &Expr, out: &mut HashSet<String>) {
    match expr {
        Expr::Name(n) => {
            if n.id.as_str() != "_" {
                out.insert(n.id.to_string());
            }
        }
        Expr::Tuple(t) => {
            for e in &t.elts {
                collect_target_names(e, out);
            }
        }
        Expr::List(l) => {
            for e in &l.elts {
                collect_target_names(e, out);
            }
        }
        Expr::Starred(s) => collect_target_names(&s.value, out),
        _ => {}
    }
}

fn collect_assigned_in_stmt(stmt: &Stmt, out: &mut HashSet<String>) {
    match stmt {
        Stmt::Assign(a) => {
            for t in &a.targets {
                collect_target_names(t, out);
            }
        }
        Stmt::AnnAssign(a) => collect_target_names(&a.target, out),
        Stmt::AugAssign(a) => collect_target_names(&a.target, out),
        Stmt::For(f) => {
            collect_target_names(&f.target, out);
            for s in f.body.iter().chain(&f.orelse) {
                collect_assigned_in_stmt(s, out);
            }
        }
        Stmt::While(w) => {
            for s in w.body.iter().chain(&w.orelse) {
                collect_assigned_in_stmt(s, out);
            }
        }
        Stmt::If(i) => {
            for s in &i.body {
                collect_assigned_in_stmt(s, out);
            }
            for clause in &i.elif_else_clauses {
                for s in &clause.body {
                    collect_assigned_in_stmt(s, out);
                }
            }
        }
        Stmt::With(w) => {
            for s in &w.body {
                collect_assigned_in_stmt(s, out);
            }
        }
        Stmt::Try(t) => {
            for s in t.body.iter().chain(&t.orelse).chain(&t.finalbody) {
                collect_assigned_in_stmt(s, out);
            }
            for h in &t.handlers {
                let ExceptHandler::ExceptHandler(e) = h;
                for s in &e.body {
                    collect_assigned_in_stmt(s, out);
                }
            }
        }
        _ => {}
    }
}

fn collect_globals_in_stmts(stmts: &[Stmt], out: &mut HashSet<String>) {
    for stmt in stmts {
        match stmt {
            Stmt::Global(g) => {
                for n in &g.names {
                    out.insert(n.id.to_string());
                }
            }
            Stmt::If(i) => {
                collect_globals_in_stmts(&i.body, out);
                for c in &i.elif_else_clauses {
                    collect_globals_in_stmts(&c.body, out);
                }
            }
            Stmt::For(f) => {
                collect_globals_in_stmts(&f.body, out);
                collect_globals_in_stmts(&f.orelse, out);
            }
            Stmt::While(w) => {
                collect_globals_in_stmts(&w.body, out);
                collect_globals_in_stmts(&w.orelse, out);
            }
            Stmt::With(w) => collect_globals_in_stmts(&w.body, out),
            Stmt::Try(t) => {
                collect_globals_in_stmts(&t.body, out);
                collect_globals_in_stmts(&t.orelse, out);
                collect_globals_in_stmts(&t.finalbody, out);
                for h in &t.handlers {
                    let ExceptHandler::ExceptHandler(e) = h;
                    collect_globals_in_stmts(&e.body, out);
                }
            }
            _ => {}
        }
    }
}

fn collect_read_names_in_stmt(stmt: &Stmt, out: &mut HashSet<String>) {
    match stmt {
        Stmt::Assign(a) => {
            collect_read_names_in_expr(&a.value, out);
            for t in &a.targets {
                collect_lvalue_reads(t, out);
            }
        }
        Stmt::AugAssign(a) => {
            collect_read_names_in_expr(&a.target, out);
            collect_read_names_in_expr(&a.value, out);
        }
        Stmt::AnnAssign(a) => {
            if let Some(v) = &a.value {
                collect_read_names_in_expr(v, out);
            }
            collect_lvalue_reads(&a.target, out);
        }
        Stmt::Return(r) => {
            if let Some(v) = &r.value {
                collect_read_names_in_expr(v, out);
            }
        }
        Stmt::Delete(d) => {
            for t in &d.targets {
                collect_read_names_in_expr(t, out);
            }
        }
        Stmt::For(f) => {
            collect_read_names_in_expr(&f.iter, out);
            for s in f.body.iter().chain(&f.orelse) {
                collect_read_names_in_stmt(s, out);
            }
        }
        Stmt::While(w) => {
            collect_read_names_in_expr(&w.test, out);
            for s in w.body.iter().chain(&w.orelse) {
                collect_read_names_in_stmt(s, out);
            }
        }
        Stmt::If(i) => {
            collect_read_names_in_expr(&i.test, out);
            for s in &i.body {
                collect_read_names_in_stmt(s, out);
            }
            for c in &i.elif_else_clauses {
                if let Some(t) = &c.test {
                    collect_read_names_in_expr(t, out);
                }
                for s in &c.body {
                    collect_read_names_in_stmt(s, out);
                }
            }
        }
        Stmt::With(w) => {
            for item in &w.items {
                collect_read_names_in_expr(&item.context_expr, out);
            }
            for s in &w.body {
                collect_read_names_in_stmt(s, out);
            }
        }
        Stmt::Try(t) => {
            for s in t.body.iter().chain(&t.orelse).chain(&t.finalbody) {
                collect_read_names_in_stmt(s, out);
            }
            for h in &t.handlers {
                let ExceptHandler::ExceptHandler(e) = h;
                for s in &e.body {
                    collect_read_names_in_stmt(s, out);
                }
            }
        }
        Stmt::Raise(r) => {
            if let Some(e) = &r.exc {
                collect_read_names_in_expr(e, out);
            }
        }
        Stmt::Assert(a) => {
            collect_read_names_in_expr(&a.test, out);
            if let Some(m) = &a.msg {
                collect_read_names_in_expr(m, out);
            }
        }
        Stmt::Expr(e) => collect_read_names_in_expr(&e.value, out),
        _ => {}
    }
}

fn collect_lvalue_reads(expr: &Expr, out: &mut HashSet<String>) {
    match expr {
        Expr::Attribute(a) => collect_read_names_in_expr(&a.value, out),
        Expr::Subscript(s) => {
            collect_read_names_in_expr(&s.value, out);
            collect_read_names_in_expr(&s.slice, out);
        }
        Expr::Tuple(t) => {
            for e in &t.elts {
                collect_lvalue_reads(e, out);
            }
        }
        Expr::List(l) => {
            for e in &l.elts {
                collect_lvalue_reads(e, out);
            }
        }
        _ => {}
    }
}

fn collect_read_names_in_expr(expr: &Expr, out: &mut HashSet<String>) {
    match expr {
        Expr::Name(n) => {
            out.insert(n.id.to_string());
        }
        Expr::Attribute(a) => collect_read_names_in_expr(&a.value, out),
        Expr::Subscript(s) => {
            collect_read_names_in_expr(&s.value, out);
            collect_read_names_in_expr(&s.slice, out);
        }
        Expr::Slice(s) => {
            if let Some(e) = &s.lower {
                collect_read_names_in_expr(e, out);
            }
            if let Some(e) = &s.upper {
                collect_read_names_in_expr(e, out);
            }
            if let Some(e) = &s.step {
                collect_read_names_in_expr(e, out);
            }
        }
        Expr::BinOp(b) => {
            collect_read_names_in_expr(&b.left, out);
            collect_read_names_in_expr(&b.right, out);
        }
        Expr::BoolOp(b) => {
            for v in &b.values {
                collect_read_names_in_expr(v, out);
            }
        }
        Expr::UnaryOp(u) => collect_read_names_in_expr(&u.operand, out),
        Expr::Compare(c) => {
            collect_read_names_in_expr(&c.left, out);
            for v in &c.comparators {
                collect_read_names_in_expr(v, out);
            }
        }
        Expr::If(i) => {
            collect_read_names_in_expr(&i.test, out);
            collect_read_names_in_expr(&i.body, out);
            collect_read_names_in_expr(&i.orelse, out);
        }
        Expr::Call(c) => {
            collect_read_names_in_expr(&c.func, out);
            for a in &c.arguments.args {
                collect_read_names_in_expr(a, out);
            }
            for k in &c.arguments.keywords {
                collect_read_names_in_expr(&k.value, out);
            }
        }
        Expr::FString(fs) => {
            for part in fs.value.iter() {
                if let FStringPart::FString(fstr) = part {
                    for elem in &fstr.elements {
                        if let InterpolatedStringElement::Interpolation(interp) = elem {
                            collect_read_names_in_expr(&interp.expression, out);
                        }
                    }
                }
            }
        }
        Expr::List(l) => {
            for e in &l.elts {
                collect_read_names_in_expr(e, out);
            }
        }
        Expr::Tuple(t) => {
            for e in &t.elts {
                collect_read_names_in_expr(e, out);
            }
        }
        Expr::Set(s) => {
            for e in &s.elts {
                collect_read_names_in_expr(e, out);
            }
        }
        Expr::Dict(d) => {
            for item in &d.items {
                if let Some(k) = &item.key {
                    collect_read_names_in_expr(k, out);
                }
                collect_read_names_in_expr(&item.value, out);
            }
        }
        Expr::ListComp(l) => {
            collect_read_names_in_expr(&l.elt, out);
            for g in &l.generators {
                collect_read_names_in_expr(&g.iter, out);
                for c in &g.ifs {
                    collect_read_names_in_expr(c, out);
                }
            }
        }
        Expr::SetComp(s) => {
            collect_read_names_in_expr(&s.elt, out);
            for g in &s.generators {
                collect_read_names_in_expr(&g.iter, out);
                for c in &g.ifs {
                    collect_read_names_in_expr(c, out);
                }
            }
        }
        Expr::Generator(g_expr) => {
            collect_read_names_in_expr(&g_expr.elt, out);
            for g in &g_expr.generators {
                collect_read_names_in_expr(&g.iter, out);
                for c in &g.ifs {
                    collect_read_names_in_expr(c, out);
                }
            }
        }
        Expr::DictComp(d) => {
            collect_read_names_in_expr(&d.key, out);
            collect_read_names_in_expr(&d.value, out);
            for g in &d.generators {
                collect_read_names_in_expr(&g.iter, out);
                for c in &g.ifs {
                    collect_read_names_in_expr(c, out);
                }
            }
        }
        Expr::Lambda(l) => collect_read_names_in_expr(&l.body, out),
        Expr::Starred(s) => collect_read_names_in_expr(&s.value, out),
        _ => {}
    }
}
