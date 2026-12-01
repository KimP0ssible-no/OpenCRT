//! Convert SecureCRT Python 3 scripts to OpenCRT Rhai scripts.

mod convert;

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub use convert::{ConvertError, Converted, convert_source};

/// One `// TODO:` left in a converted script.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoItem {
    /// 1-based line number in the generated `.rhai` output.
    pub line: usize,
    pub message: String,
}

/// Outcome for one input file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Converted with no TODOs.
    Converted,
    /// Written with `// TODO:` markers that require manual review.
    Partial,
    /// Refused because the script uses Python 2 syntax; no `.rhai` written.
    Python2,
    /// Parse or I/O error; no `.rhai` written.
    Error,
}

/// Result for one `.py` file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileReport {
    pub input: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    pub status: Status,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub todos: Vec<TodoItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Summary of converting one or more files or folders.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Report {
    pub converted: usize,
    pub partial: usize,
    pub python2: usize,
    pub errors: usize,
    pub files: Vec<FileReport>,
}

impl Report {
    fn push(&mut self, item: FileReport) {
        match item.status {
            Status::Converted => self.converted += 1,
            Status::Partial => self.partial += 1,
            Status::Python2 => self.python2 += 1,
            Status::Error => self.errors += 1,
        }
        self.files.push(item);
    }

    pub fn has_failures(&self) -> bool {
        self.python2 > 0 || self.errors > 0
    }
}

/// Convert all given `.py` files and folders (recursively). When `out_dir` is
/// `None`, each `.rhai` file is written beside its `.py` source. When `out_dir`
/// is `Some`, files from folders keep their relative layout under `out_dir` and
/// individual files are written directly into `out_dir`.
pub fn convert_paths(inputs: &[PathBuf], out_dir: Option<&Path>) -> Report {
    let mut report = Report::default();
    let mut jobs: Vec<(PathBuf, PathBuf)> = Vec::new();
    for input in inputs {
        if input.is_dir() {
            let mut found = Vec::new();
            collect_py_files(input, &mut found);
            found.sort();
            for src in found {
                let dst = match out_dir {
                    Some(dir) => {
                        let rel = src.strip_prefix(input).unwrap_or(src.as_path());
                        dir.join(rel).with_extension("rhai")
                    }
                    None => src.with_extension("rhai"),
                };
                jobs.push((src, dst));
            }
        } else {
            let dst = match out_dir {
                Some(dir) => {
                    let name = input.file_name().map(PathBuf::from).unwrap_or_else(|| PathBuf::from("script.py"));
                    dir.join(name).with_extension("rhai")
                }
                None => input.with_extension("rhai"),
            };
            jobs.push((input.clone(), dst));
        }
    }

    for (src, dst) in jobs {
        report.push(convert_file(&src, &dst));
    }
    report
}

/// Convert one `.py` file on disk and write `.rhai` on clean or partial output.
pub fn convert_file(src: &Path, dst: &Path) -> FileReport {
    let input = src.to_string_lossy().into_owned();
    let source = match fs::read_to_string(src) {
        Ok(s) => s,
        Err(e) => {
            return FileReport {
                input,
                output: None,
                status: Status::Error,
                todos: Vec::new(),
                error: Some(format!("cannot read file: {e}")),
            };
        }
    };

    match convert_source(&source) {
        Ok(converted) => {
            if let Some(parent) = dst.parent().filter(|p| !p.as_os_str().is_empty())
                && let Err(e) = fs::create_dir_all(parent)
            {
                return FileReport {
                    input,
                    output: None,
                    status: Status::Error,
                    todos: Vec::new(),
                    error: Some(format!("cannot create {}: {e}", parent.display())),
                };
            }
            if let Err(e) = fs::write(dst, &converted.code) {
                return FileReport {
                    input,
                    output: None,
                    status: Status::Error,
                    todos: Vec::new(),
                    error: Some(format!("cannot write {}: {e}", dst.display())),
                };
            }
            let status = if converted.todos.is_empty() { Status::Converted } else { Status::Partial };
            FileReport {
                input,
                output: Some(dst.to_string_lossy().into_owned()),
                status,
                todos: converted.todos,
                error: None,
            }
        }
        Err(ConvertError::Python2(msg)) => FileReport {
            input,
            output: None,
            status: Status::Python2,
            todos: Vec::new(),
            error: Some(msg),
        },
        Err(ConvertError::Parse(msg)) => FileReport {
            input,
            output: None,
            status: Status::Error,
            todos: Vec::new(),
            error: Some(msg),
        },
    }
}

fn collect_py_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') || name == "__pycache__" {
            continue;
        }
        if path.is_dir() {
            collect_py_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("py")) {
            out.push(path);
        }
    }
}
