use std::path::PathBuf;
use std::process::ExitCode;

use opencrt_convert::{Status, convert_paths};

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let mut json = false;
    let mut out_dir: Option<PathBuf> = None;
    let mut inputs: Vec<PathBuf> = Vec::new();

    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("-h" | "--help") => {
                print_usage();
                return ExitCode::SUCCESS;
            }
            Some("-V" | "--version") => {
                println!("opencrt-convert {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            Some("--json") => json = true,
            Some("-o" | "--output") => match args.next() {
                Some(dir) => out_dir = Some(PathBuf::from(dir)),
                None => {
                    eprintln!("opencrt-convert: -o/--output requires a directory");
                    return ExitCode::from(2);
                }
            },
            Some(flag) if flag.starts_with('-') => {
                eprintln!("opencrt-convert: unknown option {flag}");
                return ExitCode::from(2);
            }
            _ => inputs.push(PathBuf::from(arg)),
        }
    }

    if inputs.is_empty() {
        print_usage();
        return ExitCode::from(2);
    }

    let report = convert_paths(&inputs, out_dir.as_deref());
    if json {
        match serde_json::to_string_pretty(&report) {
            Ok(text) => println!("{text}"),
            Err(e) => {
                eprintln!("opencrt-convert: {e}");
                return ExitCode::from(2);
            }
        }
    } else {
        for file in &report.files {
            match file.status {
                Status::Converted => {
                    println!("OK       {} -> {}", file.input, file.output.as_deref().unwrap_or(""));
                }
                Status::Partial => {
                    println!("PARTIAL  {} -> {} ({} TODO)", file.input, file.output.as_deref().unwrap_or(""), file.todos.len());
                    for todo in &file.todos {
                        println!("         line {}: {}", todo.line, todo.message);
                    }
                }
                Status::Python2 => {
                    println!("PYTHON2  {}: {}", file.input, file.error.as_deref().unwrap_or("Python 2 script"));
                }
                Status::Error => {
                    println!("ERROR    {}: {}", file.input, file.error.as_deref().unwrap_or("failed"));
                }
            }
        }
        println!(
            "\nSummary: {} converted, {} partial, {} Python 2 refused, {} errors ({} files).",
            report.converted,
            report.partial,
            report.python2,
            report.errors,
            report.files.len()
        );
    }

    if report.has_failures() { ExitCode::FAILURE } else { ExitCode::SUCCESS }
}

fn print_usage() {
    println!(
        "Usage: opencrt-convert [--json] [-o <dir>] <file.py | folder>...\n\n\
         Convert SecureCRT Python 3 scripts to OpenCRT Rhai scripts.\n\n\
         Options:\n  \
           -o, --output <dir>  Write .rhai files into <dir> instead of beside each .py file\n  \
           --json              Print the conversion report as JSON\n  \
           -h, --help          Show this help\n  \
           -V, --version       Show version"
    );
}
