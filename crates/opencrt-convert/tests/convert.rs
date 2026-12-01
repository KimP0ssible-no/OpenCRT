use std::fs;

use opencrt_convert::{ConvertError, Status, convert_paths, convert_source};
use rhai::{Array, Dynamic, Engine, Map};

fn compile_rhai(code: &str) {
    if let Err(err) = Engine::new().compile(code) {
        panic!("Rhai compile failed: {err}\n--- generated code ---\n{code}");
    }
}

fn convert_clean(py: &str) -> String {
    let converted = convert_source(py).expect("conversion failed");
    assert!(
        converted.todos.is_empty(),
        "unexpected TODOs: {:?}\n--- generated code ---\n{}",
        converted.todos,
        converted.code
    );
    compile_rhai(&converted.code);
    converted.code
}

fn eval_rhai(code: &str) -> Dynamic {
    let mut engine = Engine::new();
    let globals = Dynamic::from(Map::new()).into_shared();
    #[allow(deprecated)]
    engine.on_var(move |name, _, _| Ok((name == "G").then(|| globals.clone())));
    engine.register_fn("slice", |value: Dynamic, start: i64| slice_helper(value, start, i64::MAX));
    engine.register_fn("slice", |value: Dynamic, start: i64, end: i64| slice_helper(value, start, end));
    engine.register_fn("fmt", |value: Dynamic, spec: &str| {
        if spec == "02d" {
            format!("{:02}", value.as_int().unwrap_or(0))
        } else if spec == ".2f" {
            format!("{:.2}", value.as_float().unwrap_or(0.0))
        } else {
            value.to_string()
        }
    });
    engine.eval(code).unwrap_or_else(|e| panic!("Rhai eval failed: {e}\n--- code ---\n{code}"))
}

fn slice_helper(value: Dynamic, start: i64, end: i64) -> Dynamic {
    let range = |len: usize| {
        let at = |i: i64| if i < 0 { (len as i64 + i).max(0) as usize } else { (i as usize).min(len) };
        let (a, b) = (at(start), at(end));
        a..b.max(a)
    };
    if value.is_string() {
        let chars: Vec<char> = value.into_string().unwrap().chars().collect();
        return Dynamic::from(chars[range(chars.len())].iter().collect::<String>());
    }
    let arr = value.cast::<Array>();
    Dynamic::from(arr[range(arr.len())].to_vec())
}

#[test]
fn securecrt_header_and_basic_crt_script() {
    let py = r##"
# $language = "python3"
# $interface = "1.0"

def main():
    crt.Screen.Synchronous = True
    crt.Screen.Send("show version\r")
    if crt.Screen.WaitForString("#", 10):
        out = crt.Screen.ReadString("#", 5)
        crt.Dialog.MessageBox(out, "Version", crt.BUTTON_OK | ICON_INFO)
    idx = crt.Screen.WaitForStrings("login:", "Password:", "#", 15)
    if idx == 1:
        crt.Screen.Send("admin\r")

if __name__ == "__builtin__":
    main()
"##;
    let out = convert_clean(py);
    assert!(out.contains("crt.Screen.Synchronous = true;"), "{out}");
    assert!(out.contains("BUTTON_OK | ICON_INFO"), "{out}");
    assert!(out.contains(r##"crt.Screen.WaitForStrings(["login:", "Password:", "#"], 15)"##), "{out}");
    assert!(out.contains("main();"), "{out}");
}

#[test]
fn module_globals_use_shared_g_map() {
    let py = r##"
PROMPT = "#"
counter = 0

def bump(n):
    global counter
    counter += n
    return f"{PROMPT}:{counter}"

bump(2)
bump(3)
result = bump(1)
"##;
    let out = convert_clean(py);
    assert!(out.contains("G.PROMPT = \"#\";"), "{out}");
    assert!(out.contains("G.counter = 0;"), "{out}");
    assert!(out.contains("G.counter += n;"), "{out}");

    let val = eval_rhai(&format!("{out}\nresult"));
    assert_eq!(val.into_string().unwrap(), "#:6");
}

#[test]
fn rhai_reserved_words_renamed_except_members() {
    let py = r#"
def process(match, default="ok"):
    new = match + ":" + default
    case = new.upper()
    return case

result = process("hit")
"#;
    let out = convert_clean(py);
    assert!(out.contains("fn process(match_)"), "{out}");
    assert!(out.contains("fn process(match_, default_)"), "{out}");
    assert!(out.contains("let new_ ="), "{out}");
    assert!(out.contains("let case_ = new_.to_upper();"), "{out}");

    let val = eval_rhai(&format!("{out}\nresult"));
    assert_eq!(val.into_string().unwrap(), "HIT:OK");
}

#[test]
fn block_scoped_locals_hoisted_for_python_semantics() {
    let py = r#"
def pick(flag):
    if flag:
        msg = "yes"
    else:
        msg = "no"
    return msg

res = [pick(True), pick(False)]
"#;
    let out = convert_clean(py);
    let val = eval_rhai(&format!("{out}\nres")).cast::<Array>();
    assert_eq!(val[0].clone().into_string().unwrap(), "yes");
    assert_eq!(val[1].clone().into_string().unwrap(), "no");
}

#[test]
fn formatting_fstring_percent_and_str_format() {
    let py = r#"
host = "sw01"
port = 7
rate = 1.25
a = f"{host}:{port:02d} ({rate:.2f})"
b = "%s:%02d (%.2f)" % (host, port, rate)
c = "{}:{:02d} ({:.2f})".format(host, port, rate)
d = "{h}:{p:02d}".format(h=host, p=port)
result = [a, b, c, d]
"#;
    let out = convert_clean(py);
    let arr = eval_rhai(&format!("{out}\nresult")).cast::<Array>();
    assert_eq!(arr[0].clone().into_string().unwrap(), "sw01:07 (1.25)");
    assert_eq!(arr[1].clone().into_string().unwrap(), "sw01:07 (1.25)");
    assert_eq!(arr[2].clone().into_string().unwrap(), "sw01:07 (1.25)");
    assert_eq!(arr[3].clone().into_string().unwrap(), "sw01:07");
}

#[test]
fn comprehensions_unpacking_and_slicing() {
    let py = r#"
nums = [1, 2, 3, 4, 5]
evens = [n * 10 for n in nums if n % 2 == 0]
first, *middle, last = nums
a, b = 10, 20
a, b = b, a
sub = "abcdef"[1:4]
tail = nums[-2:]
squares = {str(n): n * n for n in range(1, 4)}
result = [evens, first, middle, last, a, b, sub, tail, squares["3"]]
"#;
    let out = convert_clean(py);
    let arr = eval_rhai(&format!("{out}\nresult")).cast::<Array>();
    let evens: Vec<i64> = arr[0].clone().cast::<Array>().into_iter().map(|v| v.as_int().unwrap()).collect();
    assert_eq!(evens, vec![20, 40]);
    assert_eq!(arr[1].as_int().unwrap(), 1);
    let mid: Vec<i64> = arr[2].clone().cast::<Array>().into_iter().map(|v| v.as_int().unwrap()).collect();
    assert_eq!(mid, vec![2, 3, 4]);
    assert_eq!(arr[3].as_int().unwrap(), 5);
    assert_eq!(arr[4].as_int().unwrap(), 20);
    assert_eq!(arr[5].as_int().unwrap(), 10);
    assert_eq!(arr[6].clone().into_string().unwrap(), "bcd");
    let tail: Vec<i64> = arr[7].clone().cast::<Array>().into_iter().map(|v| v.as_int().unwrap()).collect();
    assert_eq!(tail, vec![4, 5]);
    assert_eq!(arr[8].as_int().unwrap(), 9);
}

#[test]
fn string_methods_return_values_not_unit() {
    let py = r#"
raw = "  Hello World  "
s = raw.strip().replace("World", "OpenCRT").lower()
parts = "a,b,c".split(",")
joined = "-".join(parts)
result = [s, joined, s.startswith("hello"), s.endswith("crt")]
"#;
    let out = convert_clean(py);
    let arr = eval_rhai(&format!("{out}\nresult")).cast::<Array>();
    assert_eq!(arr[0].clone().into_string().unwrap(), "hello opencrt");
    assert_eq!(arr[1].clone().into_string().unwrap(), "a-b-c");
    assert!(arr[2].as_bool().unwrap());
    assert!(arr[3].as_bool().unwrap());
}

#[test]
fn with_open_and_imperative_file_io() {
    let py = r#"
import os

path = os.path.join("logs", "hosts.txt")
if os.path.exists(path):
    with open(path, "r") as f:
        for line in f:
            host = line.strip()
            if host:
                crt.Screen.Send(host + "\r")

with open("out.txt", "w") as out:
    out.write("header\n")
    out.write("done\n")

with open("quick.txt", "a") as q:
    q.write("line\n")
"#;
    let out = convert_clean(py);
    assert!(out.contains(r#"path_join("logs", "hosts.txt")"#), "{out}");
    assert!(out.contains("file_exists(path)"), "{out}");
    assert!(out.contains("for line in read_lines(path)"), "{out}");
    assert!(out.contains("if host != \"\""), "{out}");
    assert!(out.contains(r#"write_file("out.txt""#), "{out}");
    assert!(out.contains(r#"append_file("quick.txt", "line\n");"#), "{out}");
}

#[test]
fn string_and_collection_truthiness_in_conditions() {
    let py = r#"
s = "  hello  ".strip()
empty = "".strip()
items = [1, 2]
none_items = []
out = []
if s and not empty:
    out.append(s)
if items and not none_items:
    out.append("has_items")
"#;
    let code = convert_clean(py);
    let arr = eval_rhai(&format!("{code}\nout")).cast::<Array>();
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0].clone().into_string().unwrap(), "hello");
    assert_eq!(arr[1].clone().into_string().unwrap(), "has_items");
}

#[test]
fn regex_dates_time_and_try_finally() {
    let py = r#"
import re
import time
from datetime import datetime

stamp = datetime.now().strftime("%Y%m%d")
t0 = time.time()
time.sleep(0.5)

pat = re.compile(r"host=(\S+)", re.IGNORECASE)
m = pat.search("HOST=core-rtr1")
if m:
    hostname = m.group(1)

try:
    crt.Screen.Synchronous = True
    crt.Screen.Send(hostname + "\r")
except Exception as err:
    crt.Dialog.MessageBox(str(err))
finally:
    crt.Screen.Synchronous = False
"#;
    let out = convert_clean(py);
    assert!(out.contains(r#"strftime("%Y%m%d")"#), "{out}");
    assert!(out.contains("unix_time()"), "{out}");
    assert!(out.contains("crt.Sleep(500);"), "{out}");
    assert!(out.contains(r#"(?i)host=(\\S+)"#), "{out}");
    assert!(out.contains("if m.len() > 0"), "{out}");
    assert!(out.contains("m[1]"), "{out}");
    assert!(out.contains("catch (err)"), "{out}");
    assert!(out.contains("crt.Screen.Synchronous = false;"), "{out}");
}

#[test]
fn python2_is_refused_without_writing_file() {
    let dir = std::env::temp_dir().join(format!("opencrt-convert-py2-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let py2_print = dir.join("old_print.py");
    fs::write(&py2_print, "print \"hello\"\n").unwrap();
    let py2_raw = dir.join("old_raw.py");
    fs::write(&py2_raw, "name = raw_input('Name: ')\n").unwrap();

    let err1 = convert_source("print \"hello\"\n").unwrap_err();
    assert!(matches!(err1, ConvertError::Python2(_)), "{err1}");
    let err2 = convert_source("try:\n    x = 1\nexcept ValueError, e:\n    pass\n").unwrap_err();
    assert!(matches!(err2, ConvertError::Python2(_)), "{err2}");
    let err3 = convert_source("for i in xrange(5):\n    pass\n").unwrap_err();
    assert!(matches!(err3, ConvertError::Python2(_)), "{err3}");

    let report = convert_paths(&[py2_print.clone(), py2_raw.clone()], None);
    assert_eq!(report.python2, 2);
    assert_eq!(report.converted, 0);
    assert!(!py2_print.with_extension("rhai").exists());
    assert!(!py2_raw.with_extension("rhai").exists());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn unsupported_constructs_emit_todos_and_bulk_folder_report() {
    let dir = std::env::temp_dir().join(format!("opencrt-convert-bulk-{}", std::process::id()));
    let out_dir = dir.join("out");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("in/sub")).unwrap();

    fs::write(
        dir.join("in/clean.py"),
        "crt.Screen.Send(\"uname -a\\r\")\ncrt.Screen.WaitForString(\"$\", 5)\n",
    )
    .unwrap();
    fs::write(
        dir.join("in/sub/partial.py"),
        "import subprocess\nimport os\n\nclass Helper:\n    pass\n\nos.system(\"ping 1.1.1.1\")\n",
    )
    .unwrap();
    fs::write(dir.join("in/legacy.py"), "print 'py2'\n").unwrap();

    let report = convert_paths(&[dir.join("in")], Some(&out_dir));
    assert_eq!(report.converted, 1);
    assert_eq!(report.partial, 1);
    assert_eq!(report.python2, 1);
    assert_eq!(report.errors, 0);

    assert!(out_dir.join("clean.rhai").is_file());
    assert!(out_dir.join("sub/partial.rhai").is_file());
    assert!(!out_dir.join("legacy.rhai").exists());

    let partial = report.files.iter().find(|f| f.status == Status::Partial).unwrap();
    assert!(partial.todos.len() >= 3, "expected TODOs for subprocess, class, os.system: {:?}", partial.todos);

    let partial_code = fs::read_to_string(out_dir.join("sub/partial.rhai")).unwrap();
    assert!(partial_code.contains("// TODO:"));
    // Even the partial file should remain syntactically valid Rhai!
    compile_rhai(&partial_code);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn loops_enumerate_dict_items_and_stepped_range() {
    let py = r#"
items = ["a", "b", "c"]
indexed = []
for idx, val in enumerate(items, 1):
    indexed.append(f"{idx}:{val}")

pairs = {"x": 1, "y": 2}
total = 0
for k, v in pairs.items():
    total += v

countdown = []
for n in range(6, 0, -2):
    countdown.append(n)

result = [indexed, total, countdown]
"#;
    let out = convert_clean(py);
    let arr = eval_rhai(&format!("{out}\nresult")).cast::<Array>();
    let indexed: Vec<String> = arr[0].clone().cast::<Array>().into_iter().map(|v| v.into_string().unwrap()).collect();
    assert_eq!(indexed, vec!["1:a", "2:b", "3:c"]);
    assert_eq!(arr[1].as_int().unwrap(), 3);
    let countdown: Vec<i64> = arr[2].clone().cast::<Array>().into_iter().map(|v| v.as_int().unwrap()).collect();
    assert_eq!(countdown, vec![6, 4, 2]);
}

#[test]
fn multi_tab_and_cli_json_report() {
    let py = r##"
def run_all(sessions):
    for name in sessions:
        tab = crt.Session.ConnectInTab(f"/S {name}")
        if tab.Session.Connected:
            tab.Screen.Synchronous = True
            tab.Screen.Send("hostname\r")
            tab.Screen.WaitForString("#", 10)
            tab.Session.Disconnect()

run_all(["core-1", "core-2"])
"##;
    let out = convert_clean(py);
    assert!(out.contains("crt.Session.ConnectInTab"), "{out}");
    assert!(out.contains("tab.Session.Connected"), "{out}");

    // Exercise the actual `opencrt-convert --json` CLI binary.
    let dir = std::env::temp_dir().join(format!("opencrt-convert-cli-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let src = dir.join("multi.py");
    fs::write(&src, py).unwrap();

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_opencrt-convert"))
        .arg("--json")
        .arg(&src)
        .output()
        .expect("run opencrt-convert");
    assert!(output.status.success(), "stderr: {}", String::from_utf8_lossy(&output.stderr));
    let report: opencrt_convert::Report = serde_json::from_slice(&output.stdout).expect("valid JSON report");
    assert_eq!(report.converted, 1);
    assert_eq!(report.partial, 0);
    assert!(src.with_extension("rhai").is_file());

    let _ = fs::remove_dir_all(&dir);
}

