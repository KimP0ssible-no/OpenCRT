//! Saved-session tree for the Session Manager.

use crate::tr;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::config::{BarButton, FlowControl, Parity, Protocol, SerialLine, Session, SessionStore};
use crate::forward::Forward;
use crate::terminal::SCHEMES;

#[derive(Clone, Debug, PartialEq)]
pub enum Node {
    Folder(String),
    /// Index into `SessionStore::sessions`.
    Session(usize),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub node: Node,
    pub label: String,
    pub depth: usize,
    pub expanded: bool,
}

fn parent_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

fn leaf_of(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, leaf)| leaf)
}

/// Clean a user-typed folder path: trimmed segments, no empty parts.
pub fn normalize_folder(path: &str) -> String {
    path.split(['/', '\\']).map(str::trim).filter(|s| !s.is_empty()).collect::<Vec<_>>().join("/")
}

/// Every folder path: listed ones, those holding sessions, and all their parents.
pub fn all_folders(store: &SessionStore) -> BTreeSet<String> {
    let mut folders = BTreeSet::new();
    let listed = store.folders.iter().map(String::as_str);
    for folder in listed.chain(store.sessions.iter().map(|s| s.folder.as_str())) {
        let mut path = folder;
        while !path.is_empty() {
            folders.insert(path.to_string());
            path = parent_of(path);
        }
    }
    folders
}

/// The visible rows in display order: at each level folders first, then
/// sessions, each sorted by name. A filter shows only sessions whose name or
/// host contains it (case-insensitive), with their folders expanded.
pub fn rows(store: &SessionStore, expanded: &HashSet<String>, filter: &str) -> Vec<Row> {
    let filter = filter.trim().to_lowercase();
    let matches = |s: &Session| {
        filter.is_empty() || [&s.name, &s.host, &s.notes].iter().any(|t| t.to_lowercase().contains(&filter))
    };
    let folders = all_folders(store);
    let mut out = Vec::new();
    walk("", 0, store, &folders, expanded, &filter, &matches, &mut out);
    out
}

#[allow(clippy::too_many_arguments)] // shortcut: recursive helper threading read-only context
fn walk(
    parent: &str,
    depth: usize,
    store: &SessionStore,
    folders: &BTreeSet<String>,
    expanded: &HashSet<String>,
    filter: &str,
    matches: &dyn Fn(&Session) -> bool,
    out: &mut Vec<Row>,
) {
    for folder in folders.iter().filter(|f| parent_of(f) == parent) {
        let prefix = format!("{folder}/");
        let has_match = store
            .sessions
            .iter()
            .any(|s| (s.folder == *folder || s.folder.starts_with(&prefix)) && matches(s));
        if !filter.is_empty() && !has_match {
            continue;
        }
        let open = !filter.is_empty() || expanded.contains(folder);
        out.push(Row { node: Node::Folder(folder.clone()), label: leaf_of(folder).to_string(), depth, expanded: open });
        if open {
            walk(folder, depth + 1, store, folders, expanded, filter, matches, out);
        }
    }
    let mut here: Vec<usize> = (0..store.sessions.len())
        .filter(|&i| store.sessions[i].folder == parent && matches(&store.sessions[i]))
        .collect();
    here.sort_by_key(|&i| store.sessions[i].name.to_lowercase());
    for i in here {
        out.push(Row { node: Node::Session(i), label: store.sessions[i].name.clone(), depth, expanded: false });
    }
}

/// `base`, or `base (2)`, `base (3)`... so the name is unused in `folder`.
pub fn unique_name(store: &SessionStore, folder: &str, base: &str) -> String {
    let taken = |name: &str| store.sessions.iter().any(|s| s.folder == folder && s.name == name);
    if !taken(base) {
        return base.to_string();
    }
    (2..).map(|n| format!("{base} ({n})")).find(|name| !taken(name)).unwrap_or_default()
}

/// Copy (with `cut`, move) the sessions at `paths` into `folder`; a name
/// already used there gets a number. Returns each moved session's (old, new) path.
pub fn paste(store: &mut SessionStore, paths: &[String], folder: &str, cut: bool) -> Vec<(String, String)> {
    let mut moved = Vec::new();
    for path in paths {
        let Some(i) = store.sessions.iter().position(|s| s.path() == *path) else { continue };
        if cut && store.sessions[i].folder == folder {
            continue;
        }
        let name = unique_name(store, folder, &store.sessions[i].name);
        if cut {
            let session = &mut store.sessions[i];
            session.folder = folder.to_string();
            session.name = name;
            moved.push((path.clone(), session.path()));
        } else {
            let session = Session { folder: folder.to_string(), name, ..store.sessions[i].clone() };
            store.sessions.push(session);
        }
    }
    moved
}

/// Sessions in `folder` or any folder below it.
pub fn in_folder(session: &Session, folder: &str) -> bool {
    session.folder == folder || session.folder.strip_prefix(folder).is_some_and(|rest| rest.starts_with('/'))
}

/// Delete the sessions at `paths`, or with `folder` that folder with its
/// subfolders and every session in them. Returns the deleted sessions' paths.
pub fn delete(store: &mut SessionStore, paths: &[String], folder: Option<&str>) -> Vec<String> {
    let doomed = |s: &Session| paths.contains(&s.path()) || folder.is_some_and(|f| in_folder(s, f));
    let gone = store.sessions.iter().filter(|s| doomed(s)).map(Session::path).collect();
    store.sessions.retain(|s| !doomed(s));
    if let Some(folder) = folder {
        store.folders.retain(|f| *f != folder && !f.strip_prefix(folder).is_some_and(|rest| rest.starts_with('/')));
    }
    gone
}

/// Give `target` the options that differ between `before` and `after`,
/// keeping its own name and folder (editing several sessions at once).
pub fn apply_changes(before: &Session, after: &Session, target: &mut Session) -> Result<(), String> {
    let table = |s: &Session| toml::Table::try_from(s).map_err(|e| e.to_string());
    let (before, after) = (table(before)?, table(after)?);
    let mut out = table(target)?;
    for key in before.keys().chain(after.keys()) {
        if key == "name" || key == "folder" || before.get(key) == after.get(key) {
            continue;
        }
        match after.get(key) {
            Some(value) => out.insert(key.clone(), value.clone()),
            None => out.remove(key),
        };
    }
    *target = out.try_into().map_err(|e: toml::de::Error| e.to_string())?;
    Ok(())
}

/// Quick Open: the sessions (indexes) holding every word of `query` in their
/// name, folder, host, user or notes. Best first: those whose name holds every
/// word, then by how recently they were opened (`recent`: paths, newest first),
/// then by name. Every session when `query` is blank.
pub fn quick_matches(store: &SessionStore, recent: &[String], query: &str) -> Vec<usize> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let has_all = |text: String| words.iter().all(|w| text.contains(w.as_str()));
    let mut found: Vec<usize> = (0..store.sessions.len())
        .filter(|&i| {
            let s = &store.sessions[i];
            has_all(format!("{} {} {} {} {}", s.name, s.folder, s.host, s.user, s.notes).to_lowercase())
        })
        .collect();
    found.sort_by_cached_key(|&i| {
        let s = &store.sessions[i];
        let recency = recent.iter().position(|p| *p == s.path()).unwrap_or(usize::MAX);
        (words.is_empty() || !has_all(s.name.to_lowercase()), recency, s.name.to_lowercase())
    });
    found
}

/// Fields of a CSV or TSV line (tab, semicolon or comma separated; quotes as in RFC 4180).
fn split_delimited(line: &str, sep: char) -> Vec<String> {
    let (mut fields, mut field, mut quoted) = (Vec::new(), String::new(), false);
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                field.push('"');
                chars.next();
            }
            '"' => quoted = !quoted,
            c if c == sep && !quoted => fields.push(std::mem::take(&mut field).trim().to_string()),
            c => field.push(c),
        }
    }
    fields.push(field.trim().to_string());
    fields
}

/// Text that may be UTF-16LE (with a BOM, as mstsc saves .rdp files, or
/// without one, as `wsl -l -q` prints) or UTF-8.
pub fn decode_text(bytes: &[u8]) -> String {
    let utf16 = |b: &[u8]| String::from_utf16_lossy(&b.as_chunks::<2>().0.iter().map(|p| u16::from_le_bytes(*p)).collect::<Vec<_>>());
    match bytes {
        [0xff, 0xfe, rest @ ..] => utf16(rest),
        _ if bytes.len().is_multiple_of(2) && !bytes.is_empty() && bytes.iter().skip(1).step_by(2).all(|&b| b == 0) => utf16(bytes),
        _ => String::from_utf8_lossy(bytes).trim_start_matches('\u{feff}').to_string(),
    }
}

/// An RDP session named `name` from a Remote Desktop Connection (.rdp) file,
/// starting from `base`. A fixed desktop size is kept only for a windowed
/// connection (screen mode 1); full screen follows the tab instead.
pub fn from_rdp_file(text: &str, name: &str, base: &Session) -> Result<Session, String> {
    let mut s = Session { name: name.into(), folder: String::new(), protocol: Protocol::Rdp, port: 3389, user: String::new(), ..base.clone() };
    let (mut width, mut height, mut windowed) = (0, 0, false);
    for line in text.lines() {
        let mut parts = line.trim().splitn(3, ':');
        let (Some(key), Some(_), Some(value)) = (parts.next(), parts.next(), parts.next()) else { continue };
        let number = value.trim().parse::<u32>().ok();
        match key.to_ascii_lowercase().as_str() {
            "full address" => {
                // host, host:port or [IPv6]:port
                let (host, port) = match value.strip_prefix('[').and_then(|v| v.split_once(']')) {
                    Some((host, rest)) => (host, rest.strip_prefix(':')),
                    None => match value.split_once(':') {
                        Some((host, port)) if !port.contains(':') => (host, Some(port)),
                        _ => (value, None),
                    },
                };
                s.host = host.trim().into();
                s.port = port.and_then(|p| p.trim().parse().ok()).unwrap_or(s.port);
            }
            "server port" => s.port = number.and_then(|n| u16::try_from(n).ok()).unwrap_or(s.port),
            "username" => s.user = value.trim().into(),
            "desktopwidth" => width = number.unwrap_or(0),
            "desktopheight" => height = number.unwrap_or(0),
            "screen mode id" => windowed = number == Some(1),
            "administrative session" => s.rdp_admin = number == Some(1),
            // 0 plays on this computer, 1 on the remote one, 2 nowhere.
            "audiomode" => s.rdp_sound = number == Some(0),
            _ => {}
        }
    }
    if s.host.is_empty() {
        return Err("it has no \"full address\" line".into());
    }
    if windowed && width > 0 && height > 0 {
        (s.rdp_width, s.rdp_height) = (u16::try_from(width).unwrap_or(0), u16::try_from(height).unwrap_or(0));
    }
    Ok(s)
}

/// Sessions from a CSV/TSV file whose first line names the columns (name,
/// host, port, protocol, user, folder, key, emulation; common aliases too),
/// each starting from `base`. Also returns the column names it did not use.
pub fn from_delimited(text: &str, base: &Session) -> Result<(Vec<Session>, Vec<String>), String> {
    let mut lines = text.lines().filter(|l| !l.trim().is_empty());
    let header = lines.next().ok_or(tr!("The file is empty."))?;
    let sep = ['\t', ';', ','].into_iter().max_by_key(|&c| header.matches(c).count()).unwrap_or(',');
    let columns: Vec<String> = split_delimited(header.trim_start_matches('\u{feff}'), sep)
        .into_iter()
        .map(|c| c.to_lowercase().replace([' ', '-'], "_"))
        .collect();
    let field = |c: &str| -> Option<&'static str> {
        Some(match c {
            "name" | "session" | "session_name" | "label" => "name",
            "host" | "hostname" | "address" | "ip" | "host_name" => "host",
            "port" => "port",
            "protocol" | "type" => "protocol",
            "user" | "username" | "login" | "user_name" => "user",
            "folder" | "path" | "group" => "folder",
            "key" | "key_file" | "identity" | "identity_file" | "private_key" => "key",
            "emulation" | "terminal" => "emulation",
            "notes" | "note" | "description" | "comment" | "comments" => "notes",
            _ => return None,
        })
    };
    if !columns.iter().any(|c| field(c) == Some("host")) {
        return Err(tr!("The first line must name the columns, including a host (or hostname) column."));
    }
    let ignored = columns.iter().filter(|c| field(c).is_none()).cloned().collect();
    let mut out = Vec::new();
    for (n, line) in lines.enumerate() {
        let mut session = Session { name: String::new(), folder: String::new(), notes: String::new(), ..base.clone() };
        let mut port = None;
        for (column, value) in columns.iter().zip(split_delimited(line, sep)) {
            match field(column) {
                _ if value.is_empty() => {}
                Some("name") => session.name = value.replace('/', "-"),
                Some("host") => session.host = value,
                Some("user") => session.user = value,
                Some("folder") => session.folder = normalize_folder(&value),
                Some("key") => session.key_path = value,
                Some("notes") => session.notes = value,
                Some("port") => port = Some(value.parse::<u16>().map_err(|_| tr!("Line {}: bad port \"{}\".", n + 2, value))?),
                Some("protocol") => {
                    session.protocol = match value.to_lowercase().as_str() {
                        "ssh" | "ssh2" => Protocol::Ssh2,
                        "telnet" => Protocol::Telnet,
                        "raw" => Protocol::Raw,
                        "serial" => Protocol::Serial,
                        "local" | "local shell" => Protocol::Local,
                        "rdp" => Protocol::Rdp,
                        "rlogin" => Protocol::Rlogin,
                        "vnc" => Protocol::Vnc,
                        _ => return Err(tr!("Line {}: unknown protocol \"{}\".", n + 2, value)),
                    }
                }
                Some(_) => {
                    if let Some(emulation) = crate::input::Emulation::from_securecrt(&value) {
                        session.emulation = emulation;
                    }
                }
                None => {}
            }
        }
        session.port = port.unwrap_or(session.protocol.default_port());
        if session.name.is_empty() {
            session.name = session.host.clone();
        }
        if !session.name.is_empty() {
            out.push(session);
        }
    }
    Ok((out, ignored))
}

/// Add the folders and sessions of `other` that `store` lacks; sessions whose
/// path already exists are left as they are. Returns (added, skipped).
pub fn merge(store: &mut SessionStore, other: SessionStore) -> (usize, usize) {
    for folder in other.folders.iter().chain(other.sessions.iter().map(|s| &s.folder)) {
        if !folder.is_empty() && !store.folders.contains(folder) {
            store.folders.push(folder.clone());
        }
    }
    let (mut added, mut skipped) = (0, 0);
    for session in other.sessions {
        if store.sessions.iter().any(|s| s.path() == session.path()) {
            skipped += 1;
        } else {
            store.sessions.push(session);
            added += 1;
        }
    }
    (added, skipped)
}

/// Rename folder `old` (a full path) to `name` within the same parent, moving
/// its subfolders and sessions with it. Returns the new path.
pub fn rename_folder(store: &mut SessionStore, old: &str, name: &str) -> Result<String, String> {
    let name = normalize_folder(name);
    if name.is_empty() || name.contains('/') {
        return Err(tr!("Enter a folder name (without \"/\")."));
    }
    let new = match old.rsplit_once('/') {
        Some((parent, _)) => format!("{parent}/{name}"),
        None => name,
    };
    move_folder(store, old, &new)?;
    Ok(new)
}

/// Move folder `old` with its subfolders and sessions to the full path `new`.
pub fn move_folder(store: &mut SessionStore, old: &str, new: &str) -> Result<(), String> {
    if new == old {
        return Ok(());
    }
    if new.strip_prefix(old).is_some_and(|rest| rest.starts_with('/')) {
        return Err(format!("\"{old}\" cannot go inside itself."));
    }
    // Folders also exist implicitly through the sessions in them.
    if all_folders(store).contains(new) {
        return Err(format!("A folder \"{new}\" already exists."));
    }
    let moved = |path: &str| -> Option<String> {
        if path == old {
            Some(new.to_string())
        } else {
            path.strip_prefix(old).filter(|rest| rest.starts_with('/')).map(|rest| format!("{new}{rest}"))
        }
    };
    for folder in &mut store.folders {
        if let Some(path) = moved(folder) {
            *folder = path;
        }
    }
    for session in &mut store.sessions {
        if let Some(path) = moved(&session.folder) {
            session.folder = path;
        }
    }
    Ok(())
}

/// Sessions for the concrete `Host` entries of an OpenSSH client config, in
/// `folder`. Wildcard patterns and `Match` blocks are skipped; `~` in
/// IdentityFile becomes `home`; only the first ProxyJump hop is kept.
pub fn from_ssh_config(text: &str, folder: &str, home: &str) -> Vec<Session> {
    let mut sessions: Vec<Session> = Vec::new();
    // Indexes of the sessions the current Host line opened.
    let mut current: Vec<usize> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value) = match line.split_once(|c: char| c.is_whitespace() || c == '=') {
            Some((k, v)) => (k.to_ascii_lowercase(), v.trim_start_matches(|c: char| c.is_whitespace() || c == '=').trim()),
            None => continue,
        };
        let value = value.trim_matches('"');
        match key.as_str() {
            "host" => {
                current.clear();
                for name in value.split_whitespace().filter(|n| !n.contains(['*', '?', '!'])) {
                    current.push(sessions.len());
                    let host = name.to_string();
                    sessions.push(Session { name: name.into(), folder: folder.into(), host, ..Default::default() });
                }
            }
            "match" => current.clear(),
            _ => {
                for &i in &current {
                    let s = &mut sessions[i];
                    match key.as_str() {
                        "hostname" => s.host = value.into(),
                        "user" => s.user = value.into(),
                        "port" => s.port = value.parse().unwrap_or(s.port),
                        "identityfile" if s.key_path.is_empty() => {
                            s.key_path = value.strip_prefix('~').map_or_else(|| value.into(), |rest| format!("{home}{rest}"));
                        }
                        "proxyjump" if value != "none" => {
                            s.jump_host = value.split(',').next().unwrap_or_default().trim().into();
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    sessions
}

/// The values of a SecureCRT `.ini` file (`S:"Name"=text`, `D:"Name"=hex`,
/// ...), and the indented lines that follow a `Z:"Name"=count` list.
fn securecrt_entries(text: &str) -> (HashMap<&str, &str>, HashMap<&str, Vec<&str>>) {
    let (mut values, mut lists) = (HashMap::new(), HashMap::<&str, Vec<&str>>::new());
    let mut last = "";
    for line in text.trim_start_matches('\u{feff}').lines() {
        if let Some(item) = line.strip_prefix(' ') {
            lists.entry(last).or_default().push(item);
        } else if let Some((key, value)) = line.get(2..).and_then(|l| l.strip_prefix('"')).and_then(|l| l.split_once("\"=")) {
            values.insert(key, value);
            last = key;
        }
    }
    (values, lists)
}

/// `${VDS_CONFIG_PATH}` in a SecureCRT path becomes `config_dir`.
fn securecrt_path(path: &str, config_dir: &str) -> String {
    path.replace("${VDS_CONFIG_PATH}", config_dir)
}

/// A keyword set's name and its keyword list lines.
pub type KeywordSet = (String, Vec<String>);

/// What a SecureCRT Config folder holds besides sessions.
pub struct SecureCrtExtras {
    pub buttons: Vec<BarButton>,
    /// Buttons left out: SecureCRT's own menu functions have no OpenCRT counterpart.
    pub left_out: usize,
    /// The named button bars, empty ones included.
    pub bars: Vec<String>,
    pub keyword_sets: Vec<KeywordSet>,
}

/// SecureCRT's button bars (`ButtonBarV5.ini`, else V4 or V3) and keyword
/// lists (`Keywords/*.ini`) in `config_dir`, as OpenCRT buttons, bar names
/// and keyword sets (name, `word = colour` lines).
pub fn securecrt_extras(config_dir: &Path, home: &str) -> SecureCrtExtras {
    let bars = ["ButtonBarV5.ini", "ButtonBarV4.ini", "ButtonBarV3.ini"].iter().find_map(|n| std::fs::read_to_string(config_dir.join(n)).ok());
    let bars = bars.unwrap_or_default();
    let (buttons, left_out) = securecrt_buttons(&bars, &config_dir.display().to_string(), home);
    // From the `Z:"name"=count` lines, so bars without buttons count too.
    let mut names: Vec<String> = bars
        .lines()
        .filter_map(|l| l.trim_start_matches('\u{feff}').strip_prefix("Z:\"")?.split_once("\"=").map(|(n, _)| n.to_string()))
        .filter(|n| n != "Default")
        .collect();
    names.sort();
    let mut files: Vec<PathBuf> = std::fs::read_dir(config_dir.join("Keywords")).into_iter().flatten().flatten().map(|e| e.path()).collect();
    files.retain(|p| p.extension().is_some_and(|e| e == "ini"));
    files.sort();
    let default_session = std::fs::read_to_string(config_dir.join("Sessions").join("Default.ini")).unwrap_or_default();
    let style = securecrt_highlight_style(&default_session);
    let keyword_sets = files
        .iter()
        .filter_map(|p| Some(securecrt_keywords(&std::fs::read_to_string(p).ok()?, &p.file_stem()?.to_string_lossy(), style)))
        .collect();
    SecureCrtExtras { buttons, left_out, bars: names, keyword_sets }
}

/// Buttons from a ButtonBar `.ini`: one `Z:` list per bar, a button per line as
/// `FUNCTION,argument,label` and six more fields, the icon colour third from
/// the end (the argument may hold commas).
fn securecrt_buttons(text: &str, config_dir: &str, home: &str) -> (Vec<BarButton>, usize) {
    let (_, lists) = securecrt_entries(text);
    let mut bars: Vec<_> = lists.into_iter().collect();
    bars.sort();
    let (mut buttons, mut left_out) = (Vec::new(), 0);
    for (bar, lines) in bars {
        for line in lines {
            let fields: Vec<&str> = line.split(',').collect();
            let Some(label) = fields.len().checked_sub(7).filter(|&i| i >= 2).map(|i| fields[i]) else {
                left_out += 1;
                continue;
            };
            let argument = fields[1..fields.len() - 7].join(",");
            let (kind, text) = match fields[0] {
                // SecureCRT doubles the backslash of its \r-style escapes.
                "SEND" => (crate::input::ActionKind::Send, argument.replace("\\\\", "\\")),
                "RUN" => (crate::input::ActionKind::Script, securecrt_path(&argument, config_dir).replace("${VDS_USER_DATA_PATH}", home)),
                _ => {
                    left_out += 1;
                    continue;
                }
            };
            // SecureCRT's colour numbers: 0 black, 1 green, 2 blue, 3 cyan, 4 magenta,
            // 5 orange, 6 purple, 7 red, 8 white, 9 yellow, 10 grey; OpenCRT's nearest.
            let color = match fields[fields.len() - 3] {
                "1" => "green",
                "2" | "3" => "blue",
                "4" | "6" => "purple",
                "5" => "orange",
                "7" => "red",
                "9" => "yellow",
                _ => "",
            };
            let bar = if bar == "Default" { String::new() } else { bar.to_string() };
            buttons.push(BarButton { label: label.into(), text, kind, bar, color: color.into(), ..Default::default() });
        }
    }
    (buttons, left_out)
}

/// A session's keyword highlight style as keyword style bits (2 reverse
/// video, 4 bold, 8 colour); colour when the session sets none.
fn securecrt_highlight_style(session: &str) -> u32 {
    let (values, _) = securecrt_entries(session);
    let on = |key: &str| values.get(key).and_then(|v| u32::from_str_radix(v, 16).ok()).is_some_and(|v| v != 0);
    let style = [("Highlight Reverse Video", 2), ("Highlight Bold", 4), ("Highlight Color", 8)].iter().filter(|(k, _)| on(k)).map(|(_, bit)| bit).sum();
    if style == 0 { 8 } else { style }
}

/// A keyword list (`Keywords/<name>.ini`): its name and `word = colour ...`
/// lines. SecureCRT 9 writes `Keyword List V3` entries `"word",colour,style,flags`:
/// the colour a Windows COLORREF (0x00BBGGRR), kept as `#rrggbb`; the style bits 2 reverse video, 4 bold, 8 colour, or 0 for the
/// session's style. Older versions write `Keyword List V2` entries
/// `"pattern",colour,flags`, flag 1 a regular expression, in the session's
/// style. `session_style` stands for the session's style (see
/// `securecrt_highlight_style`).
fn securecrt_keywords(text: &str, file_stem: &str, session_style: u32) -> KeywordSet {
    let (values, lists) = securecrt_entries(text);
    let name = values.get("List Name").copied().filter(|n| !n.is_empty()).unwrap_or(file_stem).to_string();
    let mut lines = Vec::new();
    let v3 = lists.get("Keyword List V3").into_iter().flatten().map(|e| (e, true));
    for (entry, v3) in v3.chain(lists.get("Keyword List V2").into_iter().flatten().map(|e| (e, false))) {
        let Some((word, rest)) = entry.strip_prefix('"').and_then(|e| e.rsplit_once("\",")) else { continue };
        let mut fields = rest.split(',').map(|f| u32::from_str_radix(f, 16).ok());
        let colour = fields.next().flatten();
        let (style, regex) = match v3 {
            true => (fields.next().flatten().unwrap_or(0), false),
            false => (0, fields.next().flatten().is_some_and(|f| f & 1 != 0)),
        };
        let style = if style == 0 { session_style } else { style };
        let word = if regex { format!("/{word}/") } else { word.to_string() };
        let Some(c) = colour else {
            lines.push(word);
            continue;
        };
        let mut line = format!("{word} = {}", crate::render::hex_text([c as u8, (c >> 8) as u8, (c >> 16) as u8]));
        // Reverse video paints the background, as OpenCRT's plain keywords do;
        // otherwise the colour goes on the letters.
        // shortcut: bold alone (no colour) still colours the letters; OpenCRT has no plain bold.
        if style & 2 == 0 {
            line += " text";
        }
        if style & 4 != 0 {
            line += " bold";
        }
        lines.push(line);
    }
    (name, lines)
}

/// The global public key from SecureCRT's `SSH2.ini`; empty for none.
/// The VanDyke settings folder, where SecureCRT keeps `Config` by default.
pub fn vandyke_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    return std::env::var_os("APPDATA").map(|d| PathBuf::from(d).join("VanDyke"));
    #[cfg(target_os = "macos")]
    return std::env::home_dir().map(|h| h.join("Library/Application Support/VanDyke"));
    #[cfg(all(unix, not(target_os = "macos")))]
    return std::env::home_dir().map(|h| h.join(".vandyke"));
}

/// Read the SecureCRT session files under `picked` (a Config folder, or its
/// Sessions folder), keeping their folder tree under "SecureCRT". Returns the
/// sessions root, the sessions found and how many files could not be imported.
/// Saved session passwords as SecureCRT keeps them: (session path, `Password V2`).
pub type SecureCrtPasswords = Vec<(String, String)>;

/// A SecureCRT `Password V2` value in the `03:` form, decrypted with the
/// Config Passphrase: hex of a 16-byte salt and AES-256-CBC data whose key and
/// IV are bcrypt_pbkdf(passphrase, salt, 16 rounds); the data is the length
/// (u32, little-endian), the password and its SHA-256. None for a wrong
/// passphrase or any other form (`02:` and older ones need SecureCRT's own
/// keys, which a clean-room importer does not have).
pub fn securecrt_password(value: &str, passphrase: &str) -> Option<String> {
    use aes::cipher::{Block, BlockCipherDecrypt, KeyInit};
    use sha2::Digest as _;
    let hex = value.trim().strip_prefix("03:")?;
    let blob: Vec<u8> = (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok()).collect::<Option<_>>()?;
    if passphrase.is_empty() || blob.len() < 32 || !blob.len().is_multiple_of(16) {
        return None;
    }
    let (salt, sealed) = blob.split_at(16);
    let mut derived = [0u8; 48];
    bcrypt_pbkdf::bcrypt_pbkdf(passphrase, salt, 16, &mut derived).ok()?;
    let cipher = aes::Aes256::new_from_slice(&derived[..32]).ok()?;
    let mut previous: [u8; 16] = derived[32..].try_into().ok()?;
    let mut plain = Vec::with_capacity(sealed.len());
    for chunk in sealed.as_chunks::<16>().0 {
        let mut block = Block::<aes::Aes256>::from(*chunk);
        cipher.decrypt_block(&mut block);
        plain.extend(block.iter().zip(previous).map(|(b, p)| b ^ p));
        previous = *chunk;
    }
    let len = u32::from_le_bytes(plain.get(..4)?.try_into().ok()?) as usize;
    let password = plain.get(4..4usize.checked_add(len)?)?;
    let check = plain.get(4 + len..4 + len + 32)?;
    (sha2::Sha256::digest(password).as_slice() == check).then(|| String::from_utf8(password.to_vec()).ok()).flatten()
}

pub fn scan_securecrt(picked: &Path) -> Result<(PathBuf, SessionStore, usize, SecureCrtPasswords), String> {
    let (config_dir, root) = if picked.join("Sessions").is_dir() {
        (picked.to_path_buf(), picked.join("Sessions"))
    } else {
        (picked.parent().map(Path::to_path_buf).unwrap_or_default(), picked.to_path_buf())
    };
    let config_str = config_dir.display().to_string();
    let global_key = std::fs::read_to_string(config_dir.join("SSH2.ini"))
        .map(|text| securecrt_global_key(&text, &config_str))
        .unwrap_or_default();
    let mut found = SessionStore::default();
    let mut not_imported = 0;
    let mut passwords = Vec::new();
    let mut dirs = vec![(root.clone(), "SecureCRT".to_string())];
    while let Some((dir, folder)) = dirs.pop() {
        found.folders.push(folder.clone());
        let entries = std::fs::read_dir(&dir).map_err(|e| tr!("Cannot read {}: {}", dir.display(), e))?;
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if path.is_dir() {
                dirs.push((path, format!("{folder}/{name}")));
                continue;
            }
            // Skip folder settings, the default-session templates and cloud-sync duplicates.
            let Some(stem) = name.strip_suffix(".ini") else { continue };
            let template = dir == root && (stem == "Default" || stem.starts_with("Default_"));
            if stem.starts_with("__FolderData__") || stem.contains("conflicted copy") || template {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            match from_securecrt(&text, &folder, stem, &config_str, &global_key) {
                Some(session) => {
                    if let Some(saved) = securecrt_entries(&text).0.get("Password V2").filter(|p| !p.is_empty()) {
                        passwords.push((session.path(), saved.to_string()));
                    }
                    found.sessions.push(session);
                }
                None => not_imported += 1,
            }
        }
    }
    if found.sessions.is_empty() {
        return Err(tr!("No SecureCRT sessions in {}. Pick the Config folder that contains the Sessions folder.", picked.display()));
    }
    Ok((root, found, not_imported, passwords))
}

pub fn securecrt_global_key(ssh2_ini: &str, config_dir: &str) -> String {
    securecrt_entries(ssh2_ini).0.get("Identity Filename V2").map_or_else(String::new, |k| securecrt_path(k, config_dir))
}

/// A session from one SecureCRT session file, or None when the file is not a
/// session or its protocol is not supported. Sessions set to use the global
/// public key get `global_key`. Passwords are never read.
pub fn from_securecrt(text: &str, folder: &str, name: &str, config_dir: &str, global_key: &str) -> Option<Session> {
    let (values, lists) = securecrt_entries(text);
    let text = |key| values.get(key).copied().unwrap_or_default();
    let dword = |key| values.get(key).and_then(|v| u32::from_str_radix(v, 16).ok());
    let protocol = match text("Protocol Name") {
        "SSH2" => Protocol::Ssh2,
        "Telnet" => Protocol::Telnet,
        p if p.eq_ignore_ascii_case("raw") => Protocol::Raw,
        "Serial" => Protocol::Serial,
        "Local Shell" => Protocol::Local,
        "RDP" => Protocol::Rdp,
        "RLogin" => Protocol::Rlogin,
        _ => return None,
    };
    let port = dword(if protocol == Protocol::Ssh2 { "[SSH2] Port" } else { "Port" });
    let mut s = Session {
        name: name.into(),
        folder: folder.into(),
        protocol,
        host: text("Hostname").into(),
        port: port.and_then(|p| u16::try_from(p).ok()).unwrap_or(protocol.default_port()),
        user: text("Username").into(),
        forward_agent: dword("Enable Agent Forwarding") == Some(1),
        forward_x11: dword("Forward X11") == Some(1),
        // Only when SecureCRT has it switched on: a stale command must not run.
        pre_connect: if dword("Use Shell Command") == Some(1) { text("Local Shell Command Pre-connect V2").into() } else { String::new() },
        encoding: crate::codec::label_for(text("Output Transformer Name")).unwrap_or_default().to_string(),
        notes: lists.get("Description").map(|lines| lines.join("\n").trim().to_string()).unwrap_or_default(),
        // SecureCRT's "Default" bar is OpenCRT's default (unnamed) one.
        button_bar: Some(text("User Button Bar Name")).filter(|b| *b != "Default").unwrap_or_default().into(),
        // SecureCRT writes "<None>" for no keyword list.
        keyword_set: Some(text("Keyword Set")).filter(|k| *k != "<None>").unwrap_or_default().into(),
        ..Default::default()
    };
    if protocol == Protocol::Ssh2 {
        let key = if dword("Use Global Public Key") == Some(1) { global_key.to_string() } else { securecrt_path(text("Identity Filename V2"), config_dir) };
        let auths = text("SSH2 Authentications V2");
        if auths.is_empty() || auths.contains("publickey") {
            // SecureCRT may point at the public half; the private key sits beside it.
            s.key_path = key.strip_suffix(".pub").unwrap_or(&key).into();
        }
        // V3 entries: `flag|name|[bind,]port|1 if a host is given|host|port|...`.
        for entry in lists.get("Port Forward Table V3").into_iter().flatten() {
            let fields: Vec<&str> = entry.split('|').collect();
            if let [_, name, listen, has_host, host, host_port, ..] = fields[..] {
                let (bind, port) = listen.rsplit_once(',').unwrap_or(("", listen));
                let forward = Forward {
                    name: name.into(),
                    bind: bind.into(),
                    port: port.trim().parse().unwrap_or(0),
                    host: if has_host == "1" { host.into() } else { String::new() },
                    host_port: host_port.trim().parse().unwrap_or(0),
                    ..Default::default()
                };
                if forward.problem().is_none() {
                    s.forwards.push(forward);
                }
            }
        }
    }
    if protocol == Protocol::Serial {
        s.serial_port = text("Com Port").into();
        s.baud = dword("Baud Rate").unwrap_or(s.baud);
        // Windows DCB codes: parity 0 none, 1 odd, 2 even; stop bits 0 = 1, 2 = 2.
        s.serial = SerialLine {
            data_bits: dword("Data Bits").and_then(|d| u8::try_from(d).ok()).filter(|d| (5..=8).contains(d)).unwrap_or(8),
            parity: match dword("Parity") {
                Some(1) => Parity::Odd,
                Some(2) => Parity::Even,
                _ => Parity::None,
            },
            stop_bits: if dword("Stop Bits") == Some(2) { 2 } else { 1 },
            flow: if dword("CTS Flow") == Some(1) {
                FlowControl::Hardware
            } else if dword("XON Flow") == Some(1) {
                FlowControl::Software
            } else {
                FlowControl::None
            },
        };
    }
    if let Some(emulation) = crate::input::Emulation::from_securecrt(text("Emulation")) {
        s.emulation = emulation;
    }
    if dword("Start Log Upon Connect") == Some(1) {
        s.log_file = securecrt_path(text("Log Filename V2"), config_dir);
    }
    if dword("Use Script File") == Some(1) {
        s.logon_script = securecrt_path(text("Script Filename V2"), config_dir);
    }
    if let Some(scheme) = SCHEMES.iter().find(|c| c.name.eq_ignore_ascii_case(text("Color Scheme"))) {
        s.scheme = scheme.name.into();
    }
    Some(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn securecrt_passwords_with_the_config_passphrase() {
        // Written by SecureCRT 9.7.2 for test sessions, Config Passphrase "test-passphrase".
        let saved = "03:5562feb2ae4f386aef6db7bc9cfcd3fbbfde307b04cbcd174a9c5999b728522a5ccb800821434c892db1eee1e470e24338daf6f3a879964dda6ebcc0cdaf8fea21b72e31f9bb97954ec1f46136c07a15";
        assert_eq!(securecrt_password(saved, "test-passphrase").as_deref(), Some("Secret-02!"));
        assert_eq!(securecrt_password("03:3c9379f8b747a8025bbc93db20849c4bc3d7186522c349877ef9ca6f492425e444b9c873ce6584a4bea09bfe4bdd053b3a9db019c68a0616105c871e0194c8f7bb08d18574effe5877d51f3a1da85e24", "test-passphrase").as_deref(), Some("Secret-03!"));
        assert_eq!(securecrt_password(saved, "wrong"), None, "a wrong passphrase fails the checksum");
        assert_eq!(securecrt_password(saved, ""), None);
        assert_eq!(securecrt_password("02:00ff", "x"), None);
        assert_eq!(securecrt_password("03:zz", "x"), None);
    }

    #[test]
    fn securecrt_button_bars_and_keyword_lists() {
        // As SecureCRT 9.7 writes them.
        let bars = "\u{feff}Z:\"Default\"=00000003\r\n SEND,echo \"hello world\"\\\\r,Send String,,,0,1,,\r\n MENU_HELP_UPDATE,,menu ,,,0,4,,\r\n RUN,${VDS_USER_DATA_PATH}/test.sh,Run Script,,,0,5,,\r\nZ:\"Lab\"=00000001\r\n SEND,a,b\\\\r,two,,,0,1,,\r\n";
        let (buttons, left_out) = securecrt_buttons(bars, "/cfg", "/home/kim");
        assert_eq!(left_out, 1, "the menu function");
        let shown: Vec<_> = buttons.iter().map(|b| (b.bar.as_str(), b.label.as_str(), b.kind, b.text.as_str(), b.color.as_str())).collect();
        use crate::input::ActionKind::{Script, Send};
        assert_eq!(shown, [
            ("", "Send String", Send, "echo \"hello world\"\\r", "green"),
            ("", "Run Script", Script, "/home/kim/test.sh", "orange"),
            ("Lab", "two", Send, "a,b\\r", "green"),
        ]);
        let dir = std::env::temp_dir().join(format!("opencrt-scrt-bars-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("ButtonBarV5.ini"), format!("{bars}Z:\"Empty\"=00000000\r\n")).unwrap();
        let extras = securecrt_extras(&dir, "/home/kim");
        assert_eq!(extras.bars, ["Empty", "Lab"], "every named bar, empty ones too");
        assert_eq!((extras.buttons.len(), extras.left_out), (3, 1));
        std::fs::remove_dir_all(&dir).unwrap();
        let colours = " SEND,x,c,,,0,3,,\r\n SEND,x,c,,,0,4,,\r\n SEND,x,c,,,0,8,,\r\n SEND,x,c,,,0,9,,\r\n";
        let (buttons, _) = securecrt_buttons(&format!("Z:\"T\"=00000004\r\n{colours}"), "/cfg", "/home/kim");
        assert_eq!(buttons.iter().map(|b| b.color.as_str()).collect::<Vec<_>>(), ["blue", "purple", "", "yellow"], "cyan, magenta, white, yellow");
        // Reverse video only, bold only, bold and colour, and the session's style.
        let list = "\u{feff}S:\"List Name\"=Test\r\nD:\"Regex Line Mode\"=00000001\r\nD:\"Match Case\"=00000000\r\nZ:\"Keyword List V3\"=00000004\r\n \"error\",000000ff,00000002,00000003\r\n \"warning\",00ff4b2b,00000004,00000005\r\n \"whatheheck\",0000ff7b,0000000c,0000000f\r\n \"plain\",0000ff7b,00000000,00000001\r\n";
        let lines = ["error = #ff0000", "warning = #2b4bff text bold", "whatheheck = #7bff00 text bold", "plain = #7bff00 text"].map(String::from);
        assert_eq!(securecrt_keywords(list, "file", 8), ("Test".to_string(), lines.to_vec()));
        // Older SecureCRT: Keyword List V2, flag 1 a regex, in the session's style.
        let v2 = "\u{feff}S:\"Keyword List\"=\r\nD:\"Match Case\"=00000000\r\nZ:\"Keyword List V2\"=00000003\r\n \"(?:yes|permit).?\",0036d700,00000001\r\n \"\\(hitcnt=0\\)\",00808080,00000001\r\n \"plain\",000000ff,00000000\r\n";
        let reverse = securecrt_highlight_style("D:\"Highlight Bold\"=00000000\r\nD:\"Highlight Reverse Video\"=00000001\r\nD:\"Highlight Color\"=00000000\r\n");
        assert_eq!((reverse, securecrt_highlight_style("")), (2, 8));
        let lines = ["/(?:yes|permit).?/ = #00d736", "/\\(hitcnt=0\\)/ = #808080", "plain = #ff0000"].map(String::from);
        assert_eq!(securecrt_keywords(v2, "Cisco Words", reverse), ("Cisco Words".to_string(), lines.to_vec()));
        assert!(crate::render::keyword_sets(&lines).values().map(Vec::len).sum::<usize>() == 3, "the regexes compile");
        let session = "S:\"Protocol Name\"=SSH2\r\nS:\"Hostname\"=web1\r\nS:\"User Button Bar Name\"=Lab\r\nS:\"Keyword Set\"=Test\r\n";
        let s = from_securecrt(session, "SecureCRT", "web1", "/cfg", "").unwrap();
        assert_eq!((s.button_bar.as_str(), s.keyword_set.as_str()), ("Lab", "Test"));
        let s = from_securecrt(&session.replace("=Lab", "=Default"), "SecureCRT", "web1", "/cfg", "").unwrap();
        assert_eq!(s.button_bar, "", "SecureCRT's Default bar is OpenCRT's default");
        let s = from_securecrt(&session.replace("=Test", "=<None>"), "SecureCRT", "web1", "/cfg", "").unwrap();
        assert_eq!(s.keyword_set, "");
        let with_script = "S:\"Protocol Name\"=SSH2\r\nS:\"Hostname\"=web1\r\nD:\"Use Script File\"=00000001\r\nS:\"Script Filename V2\"=${VDS_CONFIG_PATH}/Scripts/login.py\r\n";
        let s = from_securecrt(with_script, "SecureCRT", "web1", "/cfg", "").unwrap();
        assert_eq!(s.logon_script, "/cfg/Scripts/login.py");
        let disabled = with_script.replace("=00000001", "=00000000");
        let s = from_securecrt(&disabled, "SecureCRT", "web1", "/cfg", "").unwrap();
        assert_eq!(s.logon_script, "");
    }

    #[test]
    fn rdp_files() {
        let text = "screen mode id:i:1\r\ndesktopwidth:i:1600\r\ndesktopheight:i:900\r\nfull address:s:win11.lab:3390\r\nusername:s:LAB\\kim\r\naudiomode:i:2\r\nadministrative session:i:1\r\n";
        let mstsc: Vec<u8> = [0xff, 0xfe].into_iter().chain(text.encode_utf16().flat_map(u16::to_le_bytes)).collect();
        let s = from_rdp_file(&decode_text(&mstsc), "Win 11", &Session::default()).unwrap();
        assert_eq!((s.name.as_str(), s.protocol, s.host.as_str(), s.port, s.user.as_str()), ("Win 11", Protocol::Rdp, "win11.lab", 3390, "LAB\\kim"));
        assert_eq!((s.rdp_width, s.rdp_height, s.rdp_sound, s.rdp_admin), (1600, 900, false, true));
        // Full screen (the default) follows the tab; IPv6 with a port.
        let s = from_rdp_file("full address:s:[fd00::5]:3391\ndesktopwidth:i:1920\ndesktopheight:i:1080\n", "v6", &Session::default()).unwrap();
        assert_eq!((s.host.as_str(), s.port, s.rdp_width, s.rdp_sound), ("fd00::5", 3391, 0, true));
        let s = from_rdp_file("full address:s:host\nserver port:i:3392\n", "p", &Session::default()).unwrap();
        assert_eq!((s.host.as_str(), s.port), ("host", 3392));
        assert!(from_rdp_file("username:s:kim\n", "x", &Session::default()).is_err());
        assert_eq!(decode_text(b"\xef\xbb\xbfa:b"), "a:b");
    }

    #[test]
    fn pastes_copies_and_moves() {
        let mut store = SessionStore {
            sessions: vec![session("Prod", "db", "h1"), session("Lab", "db", "h2"), session("Lab", "web", "h3")],
            ..Default::default()
        };
        assert!(paste(&mut store, &["Lab/web".into()], "Prod", false).is_empty());
        assert_eq!(store.sessions.len(), 4);
        assert_eq!(store.sessions[3].path(), "Prod/web");
        let moved = paste(&mut store, &["Lab/db".into(), "Prod/web".into(), "gone".into()], "Prod", true);
        assert_eq!(moved, vec![("Lab/db".to_string(), "Prod/db (2)".to_string())]);
        assert_eq!(store.sessions[1].host, "h2");
        assert_eq!(store.sessions.len(), 4);
    }

    #[test]
    fn deletes_picked_sessions_and_whole_folders() {
        let mut store = SessionStore {
            sessions: vec![session("Lab", "a", "h"), session("Lab/sub", "b", "h"), session("Labs", "c", "h"), session("", "d", "h"), session("", "e", "h")],
            folders: vec!["Lab".into(), "Lab/sub".into(), "Lab/empty".into(), "Labs".into()],
            ..Default::default()
        };
        assert_eq!(delete(&mut store, &["d".into(), "Labs/c".into()], None), ["Labs/c", "d"]);
        assert_eq!(delete(&mut store, &[], Some("Lab")), ["Lab/a", "Lab/sub/b"]);
        assert_eq!(store.sessions.iter().map(Session::path).collect::<Vec<_>>(), ["e"]);
        assert_eq!(store.folders, ["Labs"], "subfolders go with their folder; Labs is not inside Lab");
    }

    #[test]
    fn quick_open_finds_by_any_field_name_matches_first() {
        let mut store = SessionStore::default();
        for (folder, name, host, notes) in [("Prod", "db1", "10.0.0.5", ""), ("Lab", "web", "db-proxy", ""), ("Prod", "edge", "r1", "Oslo dc")] {
            store.sessions.push(Session { notes: notes.into(), ..session(folder, name, host) });
        }
        let names = |found: Vec<usize>| found.iter().map(|&i| store.sessions[i].name.clone()).collect::<Vec<_>>();
        // A name match beats a host match; every word must match somewhere.
        assert_eq!(names(quick_matches(&store, &[], "db")), ["db1", "web"]);
        assert_eq!(names(quick_matches(&store, &[], "prod oslo")), ["edge"]);
        assert!(quick_matches(&store, &[], "nothing").is_empty());
        // Blank: everything, the recently opened first.
        assert_eq!(names(quick_matches(&store, &["Prod/edge".into()], " ")), ["edge", "db1", "web"]);
    }

    #[test]
    fn reads_csv_and_tsv() {
        let base = Session { user: "ops".into(), ..Default::default() };
        let csv = "\u{feff}Session Name,Hostname,Protocol,Port,Folder,Notes\n\
                   web,10.0.0.1,ssh2,,Prod/Web,\"a, \"\"quoted\"\" note\"\n\
                   ,switch1,telnet,2323,,\n";
        let (sessions, ignored) = from_delimited(csv, &base).unwrap();
        assert!(ignored.is_empty(), "{ignored:?}");
        assert_eq!(sessions[0].notes, "a, \"quoted\" note");
        assert_eq!((sessions[0].path().as_str(), sessions[0].port, sessions[0].user.as_str()), ("Prod/Web/web", 22, "ops"));
        assert_eq!((sessions[1].name.as_str(), sessions[1].protocol, sessions[1].port), ("switch1", Protocol::Telnet, 2323));

        let (sessions, _) = from_delimited("host\tuser\nh1\troot\n", &base).unwrap();
        assert_eq!((sessions[0].name.as_str(), sessions[0].user.as_str()), ("h1", "root"));
        assert!(from_delimited("name,port\nx,1\n", &base).is_err());
        assert!(from_delimited("host,port\nx,abc\n", &base).unwrap_err().contains("Line 2"));
    }

    #[test]
    fn applies_only_changed_options() {
        let before = session("Prod", "db", "h1");
        let after = Session { name: "renamed".into(), user: "admin".into(), compression: !before.compression, ..before.clone() };
        let mut target = Session { port: 2222, ..session("Lab", "web", "h3") };
        apply_changes(&before, &after, &mut target).unwrap();
        assert_eq!((target.path().as_str(), target.host.as_str(), target.port), ("Lab/web", "h3", 2222));
        assert_eq!((target.user.as_str(), target.compression), ("admin", after.compression));
    }

    #[test]
    fn merging_adds_only_what_is_missing() {
        let mut store =
            SessionStore { folders: vec!["Prod".into()], sessions: vec![session("Prod", "db", "old-host")], ..Default::default() };
        let other = SessionStore {
            folders: vec!["Prod".into(), "Lab".into()],
            sessions: vec![session("Prod", "db", "new-host"), session("Lab/Bench", "sw1", "h"), session("", "top", "h")],
            ..Default::default()
        };
        assert_eq!(merge(&mut store, other), (2, 1));
        assert_eq!(store.folders, ["Prod", "Lab", "Lab/Bench"]);
        assert_eq!(store.sessions[0].host, "old-host", "existing sessions are kept");
        let paths: Vec<String> = store.sessions.iter().map(Session::path).collect();
        assert_eq!(paths, ["Prod/db", "Lab/Bench/sw1", "top"]);
    }

    #[test]
    fn renaming_a_folder_moves_its_contents() {
        let mut store = SessionStore {
            folders: vec!["Prod".into(), "Prod/Web".into(), "Production".into(), "Lab".into()],
            sessions: vec![
                session("Prod", "db", "h1"),
                session("Prod/Web", "web1", "h2"),
                session("Production", "other", "h3"),
            ],
            ..Default::default()
        };
        assert_eq!(rename_folder(&mut store, "Prod", "Live"), Ok("Live".into()));
        assert_eq!(store.folders, ["Live", "Live/Web", "Production", "Lab"]);
        let paths: Vec<String> = store.sessions.iter().map(Session::path).collect();
        assert_eq!(paths, ["Live/db", "Live/Web/web1", "Production/other"], "only the folder and its subfolders move");

        assert_eq!(rename_folder(&mut store, "Live/Web", "Front"), Ok("Live/Front".into()));
        assert!(rename_folder(&mut store, "Live", "Lab").unwrap_err().contains("already exists"));
        assert!(rename_folder(&mut store, "Live", "a/b").is_err());
        // "Production" exists only through a session in it: still a clash.
        store.folders.retain(|f| f != "Production");
        assert!(rename_folder(&mut store, "Live", "Production").unwrap_err().contains("already exists"));

        assert_eq!(move_folder(&mut store, "Live/Front", "Lab/Front"), Ok(()));
        let paths: Vec<String> = store.sessions.iter().map(Session::path).collect();
        assert_eq!(paths, ["Live/db", "Lab/Front/web1", "Production/other"]);
        assert!(move_folder(&mut store, "Lab", "Lab/Front/Lab").unwrap_err().contains("inside itself"));
    }

    #[test]
    fn imports_concrete_hosts_from_ssh_config() {
        let config = "\
# my hosts
Host web1 web2
    HostName 10.0.0.5
    User deploy
    Port 2200
    IdentityFile ~/.ssh/id_web

Host *.internal
    User nobody

Host=db
  hostname=db.example.com
  ProxyJump ops@bastion:2222,second
  IdentityFile \"C:/keys/db\"
Match host foo
  User ignored
";
        let s = from_ssh_config(config, "Imported", "/home/me");
        let summary: Vec<_> = s.iter().map(|s| (s.path(), s.host.as_str(), s.user.as_str(), s.port)).collect();
        assert_eq!(
            summary,
            [
                ("Imported/web1".to_string(), "10.0.0.5", "deploy", 2200),
                ("Imported/web2".to_string(), "10.0.0.5", "deploy", 2200),
                ("Imported/db".to_string(), "db.example.com", "", 22),
            ]
        );
        assert_eq!(s[0].key_path, "/home/me/.ssh/id_web");
        assert_eq!((s[2].key_path.as_str(), s[2].jump_host.as_str()), ("C:/keys/db", "ops@bastion:2222"));
    }

    #[test]
    fn scans_a_securecrt_config_folder() {
        let config = std::env::temp_dir().join(format!("opencrt-scrt-{}", std::process::id())).join("Config");
        std::fs::create_dir_all(config.join("KnownHosts")).unwrap();
        std::fs::write(config.join("KnownHosts/host.ini"), "S:\"Fingerprint\"=ab:cd\r\n").unwrap();
        // A Config folder without Sessions (a partly synced copy) is an error, not a tree of empty folders.
        assert!(scan_securecrt(&config).unwrap_err().contains("No SecureCRT sessions"));
        std::fs::create_dir_all(config.join("Sessions/Lab")).unwrap();
        std::fs::write(config.join("Sessions/Lab/web1.ini"), "S:\"Protocol Name\"=SSH2\r\nS:\"Hostname\"=web1\r\n").unwrap();
        std::fs::write(config.join("Sessions/Default.ini"), "S:\"Protocol Name\"=SSH2\r\n").unwrap();
        let (root, found, not_imported, passwords) = scan_securecrt(&config).unwrap();
        assert!(passwords.is_empty());
        assert_eq!((root, not_imported), (config.join("Sessions"), 0));
        assert_eq!(found.sessions.iter().map(Session::path).collect::<Vec<_>>(), ["SecureCRT/Lab/web1"]);
        std::fs::remove_dir_all(config.parent().unwrap()).unwrap();
    }

    #[test]
    fn imports_securecrt_session_files() {
        let ssh = "\u{feff}S:\"Username\"=ops\r\nS:\"Password V2\"=02:abcdef\r\nB:\"Normal Font v2\"=00000004\r\n 12 00 00 00\r\n\
S:\"Protocol Name\"=SSH2\r\nS:\"Hostname\"=10.0.0.5\r\nD:\"[SSH2] Port\"=00000016\r\nD:\"Port\"=00000017\r\n\
D:\"Use Global Public Key\"=00000000\r\nS:\"Identity Filename V2\"=${VDS_CONFIG_PATH}\\SSHKeys\\id.pub\r\n\
D:\"Enable Agent Forwarding\"=00000002\r\nD:\"Forward X11\"=00000001\r\nS:\"Emulation\"=VT100\r\n\
S:\"Color Scheme\"=Solarized Dark\r\nZ:\"Description\"=00000002\r\n Rack 3, Oslo\r\n Ask ops before rebooting\r\nZ:\"Port Forward Table V3\"=00000003\r\n 1|db|127.0.0.1,3306|1|10.0.0.9|3306||\r\n\
\x201|web|8080|0||80||\r\n 1|bad|x|0||80||\r\nZ:\"Reverse Forward Table V3\"=00000000\r\n";
        let s = from_securecrt(ssh, "SecureCRT/Lab", "web1", "C:\\crt", "C:\\crt\\global").unwrap();
        assert_eq!((s.path().as_str(), s.host.as_str(), s.port, s.user.as_str()), ("SecureCRT/Lab/web1", "10.0.0.5", 22, "ops"));
        assert_eq!(s.key_path, "C:\\crt\\SSHKeys\\id");
        let forwards: Vec<_> = s.forwards.iter().map(|f| (f.name.as_str(), f.bind.as_str(), f.port, f.host.as_str(), f.host_port)).collect();
        assert_eq!(forwards, [("db", "127.0.0.1", 3306, "10.0.0.9", 3306), ("web", "", 8080, "", 80)]);
        assert_eq!((s.forward_agent, s.forward_x11, s.emulation, s.scheme.as_str()), (false, true, crate::input::Emulation::Vt100, "Solarized dark"));
        assert_eq!(s.notes, "Rack 3, Oslo\nAsk ops before rebooting");

        let global = "S:\"Protocol Name\"=SSH2\nS:\"Hostname\"=h\nD:\"Use Global Public Key\"=00000001\nS:\"SSH2 Authentications V2\"=publickey,password\n";
        assert_eq!(from_securecrt(global, "", "g", "C:\\crt", "C:\\crt\\global").unwrap().key_path, "C:\\crt\\global");
        let password_only = global.replace("publickey,", "");
        assert_eq!(from_securecrt(&password_only, "", "g", "C:\\crt", "C:\\crt\\global").unwrap().key_path, "");
        assert_eq!(securecrt_global_key("S:\"Identity Filename V2\"=${VDS_CONFIG_PATH}\\k\n", "D:\\c"), "D:\\c\\k");

        let serial = "S:\"Protocol Name\"=Serial\nS:\"Com Port\"=COM3\nD:\"Baud Rate\"=0001c200\nD:\"Data Bits\"=00000007\n\
D:\"Parity\"=00000002\nD:\"Stop Bits\"=00000002\nD:\"XON Flow\"=00000001\n";
        let s = from_securecrt(serial, "", "con", "", "").unwrap();
        assert_eq!((s.protocol, s.serial_port.as_str(), s.baud), (Protocol::Serial, "COM3", 115200));
        assert_eq!(s.serial, SerialLine { data_bits: 7, parity: Parity::Even, stop_bits: 2, flow: FlowControl::Software });

        let rdp = "S:\"Protocol Name\"=RDP\nS:\"Hostname\"=10.1.1.1\nD:\"Port\"=00000d3d\nS:\"Username\"=CORP\\admin\n";
        let s = from_securecrt(rdp, "", "desk", "", "").unwrap();
        assert_eq!((s.protocol, s.port, s.user.as_str()), (Protocol::Rdp, 3389, "CORP\\admin"));
        assert!(from_securecrt("S:\"Protocol Name\"=TAPI\n", "", "x", "", "").is_none());
        assert!(from_securecrt("D:\"Is Session\"=00000001\n", "", "x", "", "").is_none());
    }

    fn session(folder: &str, name: &str, host: &str) -> Session {
        Session { folder: folder.into(), name: name.into(), host: host.into(), ..Default::default() }
    }

    fn store() -> SessionStore {
        SessionStore {
            folders: vec!["Empty".into()],
            sessions: vec![
                session("Prod/Web", "web2", "10.0.0.6"),
                session("", "lab", "lab.local"),
                session("Prod/Web", "web1", "10.0.0.5"),
                session("Prod", "db", "db.prod"),
            ],
            ..Default::default()
        }
    }

    fn labels(rows: &[Row]) -> Vec<String> {
        rows.iter().map(|r| format!("{}{}", "  ".repeat(r.depth), r.label)).collect()
    }

    #[test]
    fn tree_rows_follow_expansion() {
        let s = store();
        assert_eq!(labels(&rows(&s, &HashSet::new(), "")), ["Empty", "Prod", "lab"]);

        let expanded: HashSet<String> = ["Prod".to_string(), "Prod/Web".to_string()].into();
        assert_eq!(
            labels(&rows(&s, &expanded, "")),
            ["Empty", "Prod", "  Web", "    web1", "    web2", "  db", "lab"]
        );
        assert_eq!(rows(&s, &expanded, "")[3].node, Node::Session(2));
    }

    #[test]
    fn filter_shows_matches_with_their_folders() {
        let s = store();
        assert_eq!(labels(&rows(&s, &HashSet::new(), "WEB1")), ["Prod", "  Web", "    web1"]);
        assert_eq!(labels(&rows(&s, &HashSet::new(), "db.prod")), ["Prod", "  db"]);
        assert!(rows(&s, &HashSet::new(), "nothing").is_empty());
    }

    #[test]
    fn folder_paths_and_names() {
        assert_eq!(normalize_folder(" Prod / /Web\\Edge "), "Prod/Web/Edge");
        assert_eq!(all_folders(&store()).into_iter().collect::<Vec<_>>(), ["Empty", "Prod", "Prod/Web"]);
        assert_eq!(unique_name(&store(), "Prod/Web", "web1"), "web1 (2)");
        assert_eq!(unique_name(&store(), "", "web1"), "web1");
    }
}
