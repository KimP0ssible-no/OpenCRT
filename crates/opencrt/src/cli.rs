//! `ocrt`: OpenCRT's command-line tools. They use OpenCRT's settings folder
//! (known host keys) and its SSH and SFTP code.
//!
//! ```text
//! ocrt ssh    [-p port] [-l user] [-i key] [user@]host [command ...]
//! ocrt sftp   [-p port] [-l user] [-i key] [-b batch-file] [user@]host
//! ocrt cp     [-O] [-r] [-p port] [-l user] [-i key] source target   (one is [user@]host:path)
//! ocrt scp    [-r] [-p port] [-l user] [-i key] source target        (alias for cp -O)
//! ocrt keygen [-t type] [-f file] [-C comment] [-N passphrase]
//! ocrt pka    [-p port] [-l user] [-i key] [-k public-key] [user@]host
//! ```

use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use crate::ssh::{self, AuthPrompt, Credentials, HostKeyDecision, HostKeyPrompt, Pty, SshEvent, SshHandle};
use crate::{config, scp, sftp};

const USAGE: &str = "\
usage: ocrt [/F settings-folder] COMMAND ...
  ssh    [-p port] [-l user] [-i key] [user@]host [command ...]   log in, or run a command
  sftp   [-p port] [-l user] [-i key] [-b batch-file] [user@]host  file transfer (type help)
  cp     [-O] [-r] [-p port] [-l user] [-i key] source target      copy files (SFTP, or SCP with -O/-r
                                                                    or fallback); one side is [user@]host:path
  scp    [-r] [-p port] [-l user] [-i key] source target           copy files over SCP (same as cp -O)
  keygen [-t type] [-f file] [-C comment] [-N passphrase]          create a key pair; type is
         ed25519 (default), ecdsa, ecdsa384, ecdsa521, rsa, rsa2048, rsa4096, rsa8192
  pka    [-p port] [-l user] [-i key] [-k public-key] [user@]host  add your public key to the
                                                                    host's authorized_keys";

/// Who to log in as, where.
#[derive(Debug, Default, PartialEq)]
struct Login {
    host: String,
    port: u16,
    user: String,
    key: Option<String>,
}

#[derive(Debug, PartialEq)]
enum Command {
    Ssh(Login, String),
    Sftp(Login, Option<PathBuf>),
    /// Copy via SFTP (falling back to SCP if SFTP is unavailable) or directly via SCP (`-O` / `-r`).
    Copy { login: Login, job: scp::Job, sftp_lines: Vec<String>, force_scp: bool },
    Keygen { kind: usize, file: Option<PathBuf>, comment: String, passphrase: Option<String> },
    Pka(Login, Option<PathBuf>),
}

/// `ocrt` itself: run the command line and return the exit code.
pub fn main() -> i32 {
    let args = config::use_dir_from_args(std::env::args().skip(1).collect());
    match parse(&args).and_then(run) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("ocrt: {e}");
            1
        }
    }
}

const KEY_NAMES: [(&str, usize); 10] = [
    ("ed25519", 0),
    ("ecdsa", 1),
    ("ecdsa256", 1),
    ("ecdsa384", 2),
    ("ecdsa521", 3),
    ("rsa", 5),
    ("rsa2048", 4),
    ("rsa3072", 5),
    ("rsa4096", 6),
    ("rsa8192", 7),
];

fn parse(args: &[String]) -> Result<Command, String> {
    let (name, rest) = args.split_first().ok_or(USAGE)?;
    let mut options = std::collections::HashMap::new();
    let mut flags = std::collections::HashSet::new();
    let mut plain: Vec<String> = Vec::new();
    let mut rest = rest.iter();
    while let Some(arg) = rest.next() {
        // After an ssh host, everything is the remote command.
        if !plain.is_empty() && name == "ssh" {
            plain.push(arg.clone());
            continue;
        }
        match arg.as_str() {
            "-p" | "-P" | "-l" | "-i" | "-b" | "-t" | "-f" | "-C" | "-N" | "-k" => {
                let value = rest.next().ok_or_else(|| format!("{arg} needs a value"))?;
                let key = if arg == "-P" { "-p" } else { arg.as_str() };
                options.insert(key.to_string(), value.clone());
            }
            "-O" | "-r" => {
                flags.insert(arg.clone());
            }
            "-h" | "--help" => return Err(USAGE.into()),
            flag if flag.starts_with('-') && flag.len() > 1 => return Err(format!("unknown option {flag}\n{USAGE}")),
            _ => plain.push(arg.clone()),
        }
    }
    let option = |o: &str| options.get(o).cloned();
    let login = |target: &str| -> Result<Login, String> {
        let (user, host, port) = crate::app::parse_target(target).ok_or_else(|| format!("bad host: {target}"))?;
        let port = match option("-p") {
            Some(p) => p.parse().map_err(|_| format!("bad port: {p}"))?,
            None => port.unwrap_or(22),
        };
        let user = option("-l").or(user).unwrap_or_else(local_user);
        Ok(Login { host, port, user, key: option("-i") })
    };
    let one_host = || match plain.as_slice() {
        [target] => login(target),
        _ => Err(format!("give one host\n{USAGE}")),
    };
    match name.as_str() {
        "ssh" => {
            let target = plain.first().ok_or(USAGE)?;
            Ok(Command::Ssh(login(target)?, plain[1..].join(" ")))
        }
        "sftp" => Ok(Command::Sftp(one_host()?, option("-b").map(PathBuf::from))),
        "pka" => Ok(Command::Pka(one_host()?, option("-k").map(PathBuf::from))),
        "cp" | "scp" => {
            let [from, to] = plain.as_slice() else { return Err(format!("give a source and a target\n{USAGE}")) };
            let recursive = flags.contains("-r");
            let force_scp = name == "scp" || flags.contains("-O") || recursive;
            let line = |verb: &str, a: &str, b: &str| format!("{verb} \"{a}\" \"{b}\"");
            match (remote_spec(from), remote_spec(to)) {
                (Some((target, path)), None) => {
                    // Into a folder: under the remote file's own name.
                    let fname = path.rsplit('/').next().unwrap_or(&path).to_string();
                    let local = if Path::new(to).is_dir() { Path::new(to).join(fname).display().to_string() } else { to.clone() };
                    let job = scp::Job::Download { remote: path.clone(), local: PathBuf::from(to), recursive };
                    Ok(Command::Copy { login: login(&target)?, job, sftp_lines: vec![line("get", &path, &local)], force_scp })
                }
                (None, Some((target, path))) => {
                    let fname = Path::new(from).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    let remote = if path.is_empty() || path.ends_with('/') { format!("{path}{fname}") } else { path.clone() };
                    let job = scp::Job::Upload { files: vec![PathBuf::from(from)], remote: path, recursive };
                    Ok(Command::Copy { login: login(&target)?, job, sftp_lines: vec![line("put", from, &remote)], force_scp })
                }
                _ => Err("one side of cp must be [user@]host:path and the other a local file".into()),
            }
        }
        "keygen" => {
            let kind = match option("-t") {
                Some(t) => KEY_NAMES.iter().find(|(n, _)| n.eq_ignore_ascii_case(&t)).map(|(_, k)| *k).ok_or_else(|| format!("unknown key type {t}"))?,
                None => 0,
            };
            let comment = option("-C").unwrap_or_else(|| format!("{}@{}", local_user(), hostname()));
            Ok(Command::Keygen { kind, file: option("-f").map(PathBuf::from), comment, passphrase: option("-N") })
        }
        other => Err(format!("unknown command {other}\n{USAGE}")),
    }
}

/// `[user@]host:path` as (target, path); None for a local path (including
/// Windows drive letters such as `C:\x`).
fn remote_spec(text: &str) -> Option<(String, String)> {
    let (target, path) = text.split_once(':')?;
    let drive = cfg!(windows) && target.len() == 1 && target.chars().all(|c| c.is_ascii_alphabetic());
    (!target.is_empty() && !drive && !target.contains(['/', '\\'])).then(|| (target.to_string(), path.to_string()))
}

fn local_user() -> String {
    std::env::var("USER").or_else(|_| std::env::var("USERNAME")).unwrap_or_default()
}

fn hostname() -> String {
    std::env::var("HOSTNAME").or_else(|_| std::env::var("COMPUTERNAME")).unwrap_or_else(|_| "localhost".into())
}

fn credentials(login: &Login) -> Credentials {
    Credentials {
        user: login.user.clone(),
        password: None,
        key_path: login.key.clone(),
        key_passphrase: None,
        jump: Vec::new(),
        legacy: false,
        forward_agent: false,
        x11_display: None,
        proxy: None,
        compression: false,
        saved: None,
        cert_path: None,
        accept_new_keys: false,
    }
}

fn run(command: Command) -> Result<(), String> {
    run_with(command, config::known_hosts())
}

fn run_with(command: Command, known_hosts: Option<PathBuf>) -> Result<(), String> {
    let (cols, rows) = crossterm::terminal::size().unwrap_or((80, 24));
    let pty = |command: &str| Pty::new("", cols.into(), rows.into()).with_command(command);
    let here = std::env::current_dir().map_err(|e| e.to_string())?;
    match command {
        Command::Ssh(login, command) => {
            let handle = ssh::connect(login.host.clone(), login.port, credentials(&login), known_hosts, pty(&command), Vec::new());
            drive(handle, true, true)
        }
        Command::Sftp(login, batch) => {
            let commands = match batch {
                Some(file) => {
                    let text = std::fs::read_to_string(&file).map_err(|e| format!("cannot read {}: {e}", file.display()))?;
                    sftp::Commands::Batch(text.lines().map(String::from).collect(), here)
                }
                None => sftp::Commands::Typed(Some(here)),
            };
            let typing = matches!(commands, sftp::Commands::Typed(_));
            let handle = sftp::connect_with(login.host.clone(), login.port, credentials(&login), known_hosts, commands);
            drive(handle, typing, true)
        }
        Command::Copy { login, job, sftp_lines, force_scp } => {
            let handle = if force_scp {
                scp::connect(login.host.clone(), login.port, credentials(&login), known_hosts, job)
            } else {
                scp::connect_auto(login.host.clone(), login.port, credentials(&login), known_hosts, job, sftp_lines, here)
            };
            drive(handle, false, false)
        }
        Command::Pka(login, key) => {
            let key = key.or_else(default_public_key).ok_or("no public key found; give one with -k")?;
            let line = std::fs::read_to_string(&key).map_err(|e| format!("cannot read {}: {e}", key.display()))?;
            let command = ssh::authorize_command(&line).ok_or_else(|| format!("{} is not an OpenSSH public key", key.display()))?;
            let handle = ssh::connect(login.host.clone(), login.port, credentials(&login), known_hosts, pty(&command), Vec::new());
            drive(handle, false, true)
        }
        Command::Keygen { kind, file, comment, passphrase } => {
            let file = file.unwrap_or_else(|| std::env::home_dir().unwrap_or_default().join(".ssh").join(ssh::KEY_TYPES[kind].1));
            let passphrase = match passphrase {
                Some(p) => p,
                None if std::io::stdin().is_terminal() => {
                    let first = read_secret("Passphrase (empty for none): ").ok_or("cancelled")?;
                    if read_secret("Same passphrase again: ").ok_or("cancelled")? != first {
                        return Err("the passphrases differ".into());
                    }
                    first
                }
                None => String::new(),
            };
            if let Some(dir) = file.parent().filter(|d| !d.as_os_str().is_empty()) {
                std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
            }
            let public = ssh::generate_key_of(kind, &file, &passphrase, &comment).map_err(|e| format!("{e:#}"))?;
            println!("Created {} ({}) and its .pub file:\n{public}", file.display(), ssh::KEY_TYPES[kind].0);
            Ok(())
        }
    }
}

fn default_public_key() -> Option<PathBuf> {
    let dir = std::env::home_dir()?.join(".ssh");
    ["id_ed25519.pub", "id_ecdsa.pub", "id_rsa.pub"].iter().map(|n| dir.join(n)).find(|p| p.is_file())
}

/// Run a session to its end: host-key and login questions are asked on the
/// terminal; then output goes to stdout (when `show`) and, when `typing`,
/// keys go to the host (raw, when stdin is a terminal).
fn drive(mut handle: SshHandle, typing: bool, show: bool) -> Result<(), String> {
    let mut raw = None;
    let mut keys: Option<mpsc::Receiver<Vec<u8>>> = None;
    let mut size = crossterm::terminal::size().ok();
    let mut out = std::io::stdout();
    loop {
        match handle.try_recv() {
            Ok(SshEvent::Data(bytes)) if show => {
                let _ = out.write_all(&bytes);
                let _ = out.flush();
            }
            Ok(SshEvent::UnknownHostKey(prompt)) => answer_host_key(prompt),
            Ok(SshEvent::AuthPrompt(prompt)) => answer_login(prompt),
            Ok(SshEvent::Connected) if typing => {
                if std::io::stdin().is_terminal() {
                    raw = RawMode::enter();
                }
                keys = Some(read_keys());
            }
            Ok(SshEvent::Error(e)) => {
                drop(raw);
                return Err(e);
            }
            Ok(SshEvent::Closed) | Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => return Ok(()),
            Ok(_) => {}
            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                while let Some(bytes) = keys.as_ref().and_then(|k| k.try_recv().ok()) {
                    handle.send_input(bytes);
                }
                let now = crossterm::terminal::size().ok();
                if raw.is_some() && now != size {
                    size = now;
                    if let Some((cols, rows)) = now {
                        handle.resize(cols.into(), rows.into());
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

/// Keys (stdin) as they arrive, from a thread of their own.
fn read_keys() -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = [0u8; 1024];
        let mut stdin = std::io::stdin();
        while let Ok(n) = stdin.read(&mut buf) {
            if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    rx
}

fn answer_host_key(prompt: HostKeyPrompt) {
    eprintln!("The host key of {}:{} is not known yet.\n  {} {}", prompt.host, prompt.port, prompt.algorithm, prompt.fingerprint);
    let answer = read_line("Accept and save it (y), accept this once (o), or refuse (n)? ").unwrap_or_default();
    let decision = match answer.trim().to_lowercase().as_str() {
        "y" | "yes" => HostKeyDecision::AcceptAndSave,
        "o" | "once" => HostKeyDecision::AcceptOnce,
        _ => HostKeyDecision::Reject,
    };
    let _ = prompt.reply.send(decision);
}

fn answer_login(prompt: AuthPrompt) {
    if !prompt.instructions.trim().is_empty() {
        eprintln!("{}", prompt.instructions.trim());
    }
    let answers: Option<Vec<String>> =
        prompt.prompts.iter().map(|(label, echo)| if *echo { read_line(label) } else { read_secret(label) }).collect();
    let _ = prompt.reply.send(answers);
}

fn read_line(prompt: &str) -> Option<String> {
    eprint!("{prompt}");
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    match std::io::stdin().read_line(&mut line) {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(line.trim_end_matches(['\r', '\n']).to_string()),
    }
}

/// A line typed without echo (a password); None for Ctrl+C or end of input.
fn read_secret(prompt: &str) -> Option<String> {
    if !std::io::stdin().is_terminal() {
        return read_line(prompt);
    }
    eprint!("{prompt}");
    let _ = std::io::stderr().flush();
    let raw = RawMode::enter();
    let mut text: Vec<u8> = Vec::new();
    let mut byte = [0u8; 1];
    let typed = loop {
        match std::io::stdin().read(&mut byte) {
            Ok(1) => match byte[0] {
                b'\r' | b'\n' => break Some(String::from_utf8_lossy(&text).into_owned()),
                0x03 | 0x04 => break None,
                0x08 | 0x7f => {
                    while text.pop().is_some_and(|b| b & 0xc0 == 0x80) {}
                }
                b => text.push(b),
            },
            _ => break None,
        }
    };
    drop(raw);
    eprintln!();
    typed
}

/// The terminal in raw mode (keys go to the host as typed, escape sequences
/// both ways) until dropped.
struct RawMode {
    #[cfg(windows)]
    modes: [(windows_sys::Win32::Foundation::HANDLE, u32); 2],
}

impl RawMode {
    fn enter() -> Option<RawMode> {
        crossterm::terminal::enable_raw_mode().ok()?;
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::Console::*;
            // Keys as VT sequences, and the host's escape sequences interpreted.
            let mut modes = [(std::ptr::null_mut(), 0); 2];
            for (slot, (std, add)) in modes.iter_mut().zip([
                (STD_INPUT_HANDLE, ENABLE_VIRTUAL_TERMINAL_INPUT),
                (STD_OUTPUT_HANDLE, ENABLE_VIRTUAL_TERMINAL_PROCESSING),
            ]) {
                // SAFETY: plain console calls on our own standard handle; `mode`
                // outlives GetConsoleMode, which writes it.
                unsafe {
                    let handle = GetStdHandle(std);
                    let mut mode = 0;
                    if GetConsoleMode(handle, &mut mode) != 0 {
                        SetConsoleMode(handle, mode | add);
                        *slot = (handle, mode);
                    }
                }
            }
            Some(RawMode { modes })
        }
        #[cfg(not(windows))]
        Some(RawMode {})
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        #[cfg(windows)]
        for (handle, mode) in self.modes {
            if !handle.is_null() {
                // SAFETY: the standard handle and the mode it had before.
                unsafe { windows_sys::Win32::System::Console::SetConsoleMode(handle, mode) };
            }
        }
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(text: &str) -> Vec<String> {
        text.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn command_lines() {
        let login = |user: &str, host: &str, port| Login { host: host.into(), port, user: user.into(), key: None };
        assert_eq!(parse(&args("ssh -p 2222 me@h uname -a")), Ok(Command::Ssh(login("me", "h", 2222), "uname -a".into())));
        assert_eq!(parse(&args("ssh -l you h:23")), Ok(Command::Ssh(login("you", "h", 23), String::new())));
        // Options after the host belong to the remote command.
        assert_eq!(parse(&args("ssh me@h ls -l")), Ok(Command::Ssh(login("me", "h", 22), "ls -l".into())));
        assert_eq!(parse(&args("sftp -b jobs.txt me@h")), Ok(Command::Sftp(login("me", "h", 22), Some("jobs.txt".into()))));
        assert_eq!(
            parse(&args("cp me@h:/var/log/syslog out.txt")),
            Ok(Command::Copy {
                login: login("me", "h", 22),
                job: scp::Job::Download { remote: "/var/log/syslog".into(), local: "out.txt".into(), recursive: false },
                sftp_lines: vec![r#"get "/var/log/syslog" "out.txt""#.into()],
                force_scp: false,
            })
        );
        assert_eq!(
            parse(&args("cp a.cfg me@h:conf/")),
            Ok(Command::Copy {
                login: login("me", "h", 22),
                job: scp::Job::Upload { files: vec!["a.cfg".into()], remote: "conf/".into(), recursive: false },
                sftp_lines: vec![r#"put "a.cfg" "conf/a.cfg""#.into()],
                force_scp: false,
            })
        );
        assert_eq!(
            parse(&args("scp -r -P 2222 dir me@h:/tmp/")),
            Ok(Command::Copy {
                login: login("me", "h", 2222),
                job: scp::Job::Upload { files: vec!["dir".into()], remote: "/tmp/".into(), recursive: true },
                sftp_lines: vec![r#"put "dir" "/tmp/dir""#.into()],
                force_scp: true,
            })
        );
        assert!(matches!(parse(&args("cp -O me@h:a.txt .")), Ok(Command::Copy { force_scp: true, .. })));
        assert!(parse(&args("cp a b")).is_err());
        assert!(matches!(parse(&args("keygen -t ecdsa384 -C x")), Ok(Command::Keygen { kind: 2, .. })));
        assert!(parse(&args("keygen -t dsa")).unwrap_err().contains("unknown key type"));
        assert!(parse(&args("ssh -z h")).unwrap_err().contains("unknown option -z"));
        assert!(parse(&[]).unwrap_err().starts_with("usage"));
    }

    #[test]
    fn remote_paths() {
        assert_eq!(remote_spec("me@h:/tmp/x"), Some(("me@h".into(), "/tmp/x".into())));
        assert_eq!(remote_spec("host:"), Some(("host".into(), String::new())));
        if cfg!(windows) {
            assert_eq!(remote_spec(r"C:\temp\x"), None);
        }
        assert_eq!(remote_spec("./a:b"), None);
        assert_eq!(remote_spec("plain.txt"), None);
    }

    #[test]
    fn runs_ssh_sftp_cp_scp_and_pka_against_ssh_server() {
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex};

        use russh::keys::{self, PrivateKey};
        use russh::keys::ssh_key::private::Ed25519Keypair;
        use russh::server::{self, Auth, Msg, Session};
        use russh::{Channel, ChannelId};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        struct CliServer {
            files: crate::memfs::Files,
            ran: Arc<Mutex<Vec<String>>>,
            channels: HashMap<ChannelId, Channel<Msg>>,
        }

        impl server::Handler for CliServer {
            type Error = russh::Error;

            async fn auth_publickey(&mut self, _: &str, _: server::VerifiedPublicKey<'_>) -> Result<Auth, Self::Error> {
                Ok(Auth::Accept)
            }

            async fn channel_open_session(
                &mut self,
                channel: Channel<Msg>,
                reply: server::ChannelOpenHandle,
                _session: &mut Session,
            ) -> Result<(), Self::Error> {
                self.channels.insert(channel.id(), channel);
                reply.accept().await;
                Ok(())
            }

            async fn subsystem_request(&mut self, id: ChannelId, name: &str, session: &mut Session) -> Result<(), Self::Error> {
                if let (Some(channel), "sftp") = (self.channels.remove(&id), name) {
                    session.channel_success(id)?;
                    let fs = crate::memfs::MemFs::new(self.files.clone());
                    tokio::spawn(russh_sftp::server::run(channel.into_stream(), fs));
                    return Ok(());
                }
                self.channels.remove(&id);
                session.channel_failure(id)
            }

            async fn exec_request(&mut self, id: ChannelId, data: &[u8], session: &mut Session) -> Result<(), Self::Error> {
                let cmd = String::from_utf8_lossy(data).into_owned();
                self.ran.lock().unwrap().push(cmd.clone());
                if cmd.starts_with("scp -f ") {
                    let Some(channel) = self.channels.remove(&id) else {
                        return session.channel_failure(id);
                    };
                    session.channel_success(id)?;
                    let payload = self.files.lock().unwrap().get("/home/up.txt").cloned().unwrap_or_default();
                    tokio::spawn(async move {
                        let mut stream = channel.into_stream();
                        let mut ack = [0u8; 1];
                        if stream.read_exact(&mut ack).await.is_ok() {
                            let hdr = format!("C0644 {} up.txt\n", payload.len());
                            let _ = stream.write_all(hdr.as_bytes()).await;
                            let _ = stream.read_exact(&mut ack).await;
                            let _ = stream.write_all(&payload).await;
                            let _ = stream.write_all(&[0]).await;
                            let _ = stream.read_exact(&mut ack).await;
                        }
                        let _ = stream.shutdown().await;
                    });
                    return Ok(());
                }
                self.channels.remove(&id);
                session.channel_success(id)?;
                let reply = if cmd.contains("authorized_keys") { b"added\n".as_slice() } else { b"ok\n".as_slice() };
                session.data(id, reply.to_vec())?;
                session.exit_status_request(id, 0)?;
                session.eof(id)?;
                session.close(id)
            }
        }

        let tmp = std::env::temp_dir().join(format!("opencrt-cli-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let host_key = PrivateKey::from(Ed25519Keypair::from_seed(&[13; 32]));
        let host_pub = host_key.public_key().clone();
        let files: crate::memfs::Files = Default::default();
        let ran: Arc<Mutex<Vec<String>>> = Default::default();
        let config = Arc::new(server::Config {
            keys: vec![host_key],
            auth_rejection_time: Duration::ZERO,
            auth_rejection_time_initial: Some(Duration::ZERO),
            ..Default::default()
        });
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let (srv_files, srv_ran) = (files.clone(), ran.clone());
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
            rt.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                loop {
                    let (stream, _) = listener.accept().await.unwrap();
                    let handler = CliServer { files: srv_files.clone(), ran: srv_ran.clone(), channels: HashMap::new() };
                    let config = config.clone();
                    tokio::spawn(async move {
                        if let Ok(session) = server::run_stream(config, stream, handler).await {
                            let _ = session.await;
                        }
                    });
                }
            });
        });

        // Pre-populate known_hosts and generate an unencrypted Ed25519 key pair.
        let kh = tmp.join("known_hosts");
        keys::known_hosts::learn_known_hosts_path("127.0.0.1", port, &host_pub, &kh).unwrap();
        let key_path = tmp.join("id_test");
        let pub_path = tmp.join("id_test.pub");
        let key_s = key_path.to_string_lossy().into_owned();
        let pub_s = pub_path.to_string_lossy().into_owned();
        let port_s = port.to_string();

        // 1. `ocrt keygen`
        run_with(parse(&["keygen", "-t", "ed25519", "-f", &key_s, "-N", "", "-C", "cli@test"].map(String::from)).unwrap(), Some(kh.clone())).unwrap();
        assert!(key_path.is_file() && pub_path.is_file());

        // 2. `ocrt ssh` running a command
        run_with(parse(&["ssh", "-p", &port_s, "-i", &key_s, "u@127.0.0.1", "uname", "-a"].map(String::from)).unwrap(), Some(kh.clone())).unwrap();
        assert!(ran.lock().unwrap().iter().any(|c| c == "uname -a"));

        // 3. `ocrt cp` uploading via SFTP
        let src = tmp.join("local.txt");
        std::fs::write(&src, b"cli payload").unwrap();
        run_with(parse(&["cp", "-p", &port_s, "-i", &key_s, &src.to_string_lossy(), "u@127.0.0.1:up.txt"].map(String::from)).unwrap(), Some(kh.clone())).unwrap();
        assert_eq!(files.lock().unwrap().get("/home/up.txt").map(Vec::as_slice), Some(&b"cli payload"[..]));

        // 4. `ocrt scp` downloading via SCP
        let dst = tmp.join("from-scp.txt");
        run_with(parse(&["scp", "-P", &port_s, "-i", &key_s, "u@127.0.0.1:up.txt", &dst.to_string_lossy()].map(String::from)).unwrap(), Some(kh.clone())).unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), b"cli payload");

        // 5. `ocrt sftp -b` batch download
        let batch = tmp.join("jobs.sftp");
        let batch_out = tmp.join("from-sftp.txt");
        std::fs::write(&batch, format!("get \"up.txt\" \"{}\"\n", batch_out.display())).unwrap();
        run_with(parse(&["sftp", "-p", &port_s, "-i", &key_s, "-b", &batch.to_string_lossy(), "u@127.0.0.1"].map(String::from)).unwrap(), Some(kh.clone())).unwrap();
        assert_eq!(std::fs::read(&batch_out).unwrap(), b"cli payload");

        // 6. `ocrt pka` uploading public key
        run_with(parse(&["pka", "-p", &port_s, "-i", &key_s, "-k", &pub_s, "u@127.0.0.1"].map(String::from)).unwrap(), Some(kh)).unwrap();
        assert!(ran.lock().unwrap().iter().any(|c| c.contains("authorized_keys") && c.contains("ssh-ed25519 ")));

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
