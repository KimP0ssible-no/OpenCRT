//! SCP file transfers over an SSH `exec` channel (`scp -t` / `scp -f`), used
//! by `ocrt cp` (with `-O`, `-r`, or when the host has no SFTP subsystem) and
//! by the GUI's Transfer > Send/Receive SCP and drag-and-drop.

use std::path::{Path, PathBuf};
use std::sync::mpsc;

use anyhow::{Context, anyhow, bail};
use russh::client;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};

use crate::ssh::{self, Credentials, SshEvent, SshHandle};

const CHUNK: usize = 64 * 1024;
const MAX_LINE: usize = 4096;

/// One SCP transfer job.
#[derive(Clone, Debug, PartialEq)]
pub enum Job {
    Upload { files: Vec<PathBuf>, remote: String, recursive: bool },
    Download { remote: String, local: PathBuf, recursive: bool },
}

/// Live status from a GUI SCP transfer running on a tab's SSH connection.
pub enum Progress {
    Status(String),
    Done(Result<String, String>),
}

/// POSIX single-quote `path` for the remote `scp` command. An empty path
/// becomes `'.'`, and a leading `-` gets `./` so minimal SCP servers without
/// `--` support never parse it as a flag.
pub(crate) fn shell_quote(path: &str) -> String {
    let path = if path.is_empty() { "." } else { path };
    let prefixed;
    let path = if path.starts_with('-') {
        prefixed = format!("./{path}");
        prefixed.as_str()
    } else {
        path
    };
    format!("'{}'", path.replace('\'', "'\\''"))
}

/// Reject server-supplied names that could escape the destination directory.
pub(crate) fn validate_name(name: &str) -> anyhow::Result<()> {
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\', '\0']) {
        bail!("unsafe file name from remote SCP server: \"{name}\"");
    }
    Ok(())
}

/// Open a standalone SSH connection for an SCP job (used by `ocrt cp -O`/`-r` and `ocrt scp`).
pub fn connect(host: String, port: u16, creds: Credentials, known_hosts: Option<PathBuf>, job: Job) -> SshHandle {
    let creds = Credentials { forward_agent: false, x11_display: None, ..creds };
    ssh::spawn(move |io| {
        let creds = ssh::with_saved_password(creds, io);
        ssh::runtime()?.block_on(async {
            let session = ssh::open(&host, port, &creds, known_hosts, Default::default(), io).await?;
            let _ = io.output.send(SshEvent::Connected);
            run_on(&session, &job, &mut |_, _, _| {}).await
        })
    })
}

/// Open one SSH connection for `ocrt cp`: try SFTP first, and fall back to SCP
/// on the same connection if the host has no SFTP subsystem (e.g. routers or Dropbear).
pub fn connect_auto(
    host: String,
    port: u16,
    creds: Credentials,
    known_hosts: Option<PathBuf>,
    job: Job,
    sftp_lines: Vec<String>,
    cwd: PathBuf,
) -> SshHandle {
    let creds = Credentials { forward_agent: false, x11_display: None, ..creds };
    ssh::spawn(move |io| {
        let creds = ssh::with_saved_password(creds, io);
        ssh::runtime()?.block_on(async {
            let session = ssh::open(&host, port, &creds, known_hosts, Default::default(), io).await?;
            let mut channel = session.channel_open_session().await?;
            let mut has_sftp = false;
            if channel.request_subsystem(true, "sftp").await.is_ok() {
                while let Some(msg) = channel.wait().await {
                    match msg {
                        russh::ChannelMsg::Success => {
                            has_sftp = true;
                            break;
                        }
                        russh::ChannelMsg::Failure | russh::ChannelMsg::Eof | russh::ChannelMsg::Close => break,
                        _ => {}
                    }
                }
            }
            if has_sftp {
                return crate::sftp::run_batch_channel(channel, &sftp_lines, cwd, io).await;
            }
            let _ = channel.close().await;
            let _ = io.output.send(SshEvent::Connected);
            run_on(&session, &job, &mut |_, _, _| {}).await
        })
    })
}

/// Run an SCP job in the background on an already-open SSH tab connection.
pub fn run_shared(session: ssh::Shared, job: Job) -> mpsc::Receiver<Progress> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let result = ssh::runtime().and_then(|rt| {
            rt.block_on(async {
                let mut last = String::new();
                let res = run_on(&session, &job, &mut |name, done, total| {
                    let msg = if total > 0 {
                        format!("SCP: {name} ({done} of {total} bytes)")
                    } else {
                        format!("SCP: {name} ({done} bytes)")
                    };
                    if msg != last {
                        last = msg.clone();
                        let _ = tx.send(Progress::Status(msg));
                    }
                })
                .await;
                ssh::settle().await;
                res
            })
        });
        let summary = result
            .map(|()| match &job {
                Job::Upload { files, .. } if files.len() == 1 => {
                    let name = files[0].file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    format!("SCP: sent {name}.")
                }
                Job::Upload { files, .. } => format!("SCP: sent {} files.", files.len()),
                Job::Download { remote, local, .. } => format!("SCP: received {remote} into {}.", local.display()),
            })
            .map_err(|e| format!("SCP: {e:#}"));
        let _ = tx.send(Progress::Done(summary));
    });
    rx
}

/// Execute `job` over an open SSH session.
pub async fn run_on(
    session: &client::Handle<ssh::SshHandler>,
    job: &Job,
    progress: &mut (dyn FnMut(&str, u64, u64) + Send),
) -> anyhow::Result<()> {
    let (cmd, is_upload) = match job {
        Job::Upload { files, remote, recursive } => {
            if files.is_empty() {
                bail!("no files to upload");
            }
            let dir_flag = if *recursive { "-r " } else { "" };
            let target = if files.len() > 1 && remote.is_empty() { "." } else { remote.as_str() };
            (format!("scp {dir_flag}-t {}", shell_quote(target)), true)
        }
        Job::Download { remote, recursive, .. } => {
            let dir_flag = if *recursive { "-r " } else { "" };
            (format!("scp {dir_flag}-f {}", shell_quote(remote)), false)
        }
    };
    let channel = session.channel_open_session().await?;
    channel.exec(true, cmd.as_bytes()).await?;
    let stream = channel.into_stream();
    let (r, w) = tokio::io::split(stream);
    let mut reader = BufReader::new(r);
    let mut writer = w;
    if is_upload {
        let Job::Upload { files, recursive, .. } = job else { unreachable!() };
        upload_stream(&mut reader, &mut writer, files, *recursive, progress).await
    } else {
        let Job::Download { local, recursive, .. } = job else { unreachable!() };
        download_stream(&mut reader, &mut writer, local, *recursive, progress).await
    }
}

async fn read_line_limited<R: AsyncRead + Unpin>(reader: &mut BufReader<R>) -> anyhow::Result<String> {
    let mut buf = Vec::new();
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            bail!("unexpected end of SCP stream");
        }
        if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
            if buf.len() + pos > MAX_LINE {
                bail!("SCP response line too long");
            }
            buf.extend_from_slice(&chunk[..pos]);
            reader.consume(pos + 1);
            return Ok(String::from_utf8_lossy(&buf).trim_end_matches('\r').to_string());
        }
        let len = chunk.len();
        if buf.len() + len > MAX_LINE {
            bail!("SCP response line too long");
        }
        buf.extend_from_slice(chunk);
        reader.consume(len);
    }
}

async fn read_ack<R: AsyncRead + Unpin>(reader: &mut BufReader<R>) -> anyhow::Result<()> {
    let code = reader.read_u8().await.context("SCP stream closed while waiting for acknowledgement")?;
    match code {
        0 => Ok(()),
        1 | 2 => {
            let msg = read_line_limited(reader).await.unwrap_or_else(|_| "remote SCP error".into());
            bail!("{msg}");
        }
        other => bail!("unexpected SCP status byte {other:#x}"),
    }
}

fn file_mode(meta: &std::fs::Metadata, default: u32) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = default;
        meta.permissions().mode() & 0o777
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        default
    }
}

async fn send_file<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    reader: &mut BufReader<R>,
    writer: &mut W,
    path: &Path,
    progress: &mut (dyn FnMut(&str, u64, u64) + Send),
) -> anyhow::Result<()> {
    let meta = tokio::fs::metadata(path).await.with_context(|| format!("cannot read {}", path.display()))?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| anyhow!("invalid file name: {}", path.display()))?;
    if name.contains(['/', '\\', '\n', '\r', '\0']) {
        bail!("invalid file name for SCP: {name}");
    }
    let size = meta.len();
    let mode = file_mode(&meta, 0o644);
    let header = format!("C{mode:04o} {size} {name}\n");
    writer.write_all(header.as_bytes()).await?;
    writer.flush().await?;
    read_ack(reader).await?;

    let mut file = tokio::fs::File::open(path).await.with_context(|| format!("cannot open {}", path.display()))?;
    let mut buf = vec![0u8; CHUNK];
    let mut sent: u64 = 0;
    while sent < size {
        let want = ((size - sent) as usize).min(buf.len());
        let n = file.read(&mut buf[..want]).await?;
        if n == 0 {
            bail!("{} shrank while reading", path.display());
        }
        writer.write_all(&buf[..n]).await?;
        sent += n as u64;
        progress(name, sent, size);
    }
    writer.write_all(&[0]).await?;
    writer.flush().await?;
    read_ack(reader).await
}

fn send_dir<'a, R: AsyncRead + Unpin + Send, W: AsyncWrite + Unpin + Send>(
    reader: &'a mut BufReader<R>,
    writer: &'a mut W,
    path: &'a Path,
    progress: &'a mut (dyn FnMut(&str, u64, u64) + Send),
) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + 'a>> {
    Box::pin(async move {
        let meta = tokio::fs::metadata(path).await.with_context(|| format!("cannot read {}", path.display()))?;
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| anyhow!("invalid directory name: {}", path.display()))?;
        if name.contains(['/', '\\', '\n', '\r', '\0']) {
            bail!("invalid directory name for SCP: {name}");
        }
        let mode = file_mode(&meta, 0o755);
        writer.write_all(format!("D{mode:04o} 0 {name}\n").as_bytes()).await?;
        writer.flush().await?;
        read_ack(reader).await?;

        let mut entries = Vec::new();
        let mut dir = tokio::fs::read_dir(path).await.with_context(|| format!("cannot list {}", path.display()))?;
        while let Some(entry) = dir.next_entry().await? {
            entries.push(entry.path());
        }
        entries.sort();
        for entry in entries {
            let ft = tokio::fs::symlink_metadata(&entry).await?.file_type();
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                send_dir(reader, writer, &entry, progress).await?;
            } else if ft.is_file() {
                send_file(reader, writer, &entry, progress).await?;
            }
        }
        writer.write_all(b"E\n").await?;
        writer.flush().await?;
        read_ack(reader).await
    })
}

async fn upload_stream<R: AsyncRead + Unpin + Send, W: AsyncWrite + Unpin + Send>(
    reader: &mut BufReader<R>,
    writer: &mut W,
    files: &[PathBuf],
    recursive: bool,
    progress: &mut (dyn FnMut(&str, u64, u64) + Send),
) -> anyhow::Result<()> {
    read_ack(reader).await?;
    for path in files {
        let meta = tokio::fs::metadata(path).await.with_context(|| format!("cannot read {}", path.display()))?;
        if meta.is_dir() {
            if !recursive {
                bail!("{} is a directory (use -r for recursive copy)", path.display());
            }
            send_dir(reader, writer, path, progress).await?;
        } else {
            send_file(reader, writer, path, progress).await?;
        }
    }
    Ok(())
}

async fn download_stream<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    reader: &mut BufReader<R>,
    writer: &mut W,
    local: &Path,
    recursive: bool,
    progress: &mut (dyn FnMut(&str, u64, u64) + Send),
) -> anyhow::Result<()> {
    writer.write_all(&[0]).await?;
    writer.flush().await?;

    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut received_any = false;
    loop {
        let code = match reader.read_u8().await {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e.into()),
        };
        match code {
            1 | 2 => {
                let msg = read_line_limited(reader).await.unwrap_or_else(|_| "remote SCP error".into());
                bail!("{msg}");
            }
            b'T' => {
                let _ = read_line_limited(reader).await?;
                writer.write_all(&[0]).await?;
                writer.flush().await?;
            }
            b'E' => {
                let _ = read_line_limited(reader).await?;
                if dirs.pop().is_none() {
                    bail!("unexpected end of directory from SCP server");
                }
                writer.write_all(&[0]).await?;
                writer.flush().await?;
            }
            b'D' => {
                if !recursive {
                    bail!("remote sent a directory without -r");
                }
                let line = read_line_limited(reader).await?;
                let mut parts = line.splitn(3, ' ');
                let _mode = parts.next().ok_or_else(|| anyhow!("bad SCP directory header"))?;
                let _zero = parts.next().ok_or_else(|| anyhow!("bad SCP directory header"))?;
                let name = parts.next().ok_or_else(|| anyhow!("bad SCP directory header"))?;
                validate_name(name)?;
                let target = match dirs.last() {
                    Some(parent) => parent.join(name),
                    None if local.exists() && local.is_dir() => local.join(name),
                    None => local.to_path_buf(),
                };
                tokio::fs::create_dir_all(&target).await.with_context(|| format!("cannot create {}", target.display()))?;
                dirs.push(target);
                received_any = true;
                writer.write_all(&[0]).await?;
                writer.flush().await?;
            }
            b'C' => {
                let line = read_line_limited(reader).await?;
                let mut parts = line.splitn(3, ' ');
                let mode_str = parts.next().ok_or_else(|| anyhow!("bad SCP file header"))?;
                let size_str = parts.next().ok_or_else(|| anyhow!("bad SCP file header"))?;
                let name = parts.next().ok_or_else(|| anyhow!("bad SCP file header"))?;
                let mode = u32::from_str_radix(mode_str, 8).context("bad SCP file mode")?;
                let size: u64 = size_str.parse().context("bad SCP file size")?;
                validate_name(name)?;
                let target = match dirs.last() {
                    Some(parent) => parent.join(name),
                    None if local.is_dir() => local.join(name),
                    None => local.to_path_buf(),
                };
                writer.write_all(&[0]).await?;
                writer.flush().await?;

                let mut file = tokio::fs::File::create(&target).await.with_context(|| format!("cannot create {}", target.display()))?;
                let mut buf = vec![0u8; CHUNK];
                let mut got: u64 = 0;
                while got < size {
                    let want = ((size - got) as usize).min(buf.len());
                    let n = reader.read(&mut buf[..want]).await?;
                    if n == 0 {
                        bail!("SCP stream ended early ({got} of {size} bytes)");
                    }
                    file.write_all(&buf[..n]).await?;
                    got += n as u64;
                    progress(name, got, size);
                }
                file.flush().await?;
                drop(file);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(&target, std::fs::Permissions::from_mode(mode & 0o777));
                }
                #[cfg(not(unix))]
                let _ = mode;

                read_ack(reader).await?;
                writer.write_all(&[0]).await?;
                writer.flush().await?;
                received_any = true;
            }
            other => bail!("unexpected SCP response byte {other:#x}"),
        }
    }
    if !dirs.is_empty() {
        bail!("SCP stream ended with unclosed directories");
    }
    if !received_any {
        bail!("remote SCP server sent no files");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting_and_name_validation() {
        assert_eq!(shell_quote(""), "'.'");
        assert_eq!(shell_quote("a/b c.txt"), "'a/b c.txt'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        assert_eq!(shell_quote("-weird"), "'./-weird'");

        assert!(validate_name("report.txt").is_ok());
        for bad in ["", ".", "..", "../x", "a/b", "a\\b", "a\0b"] {
            assert!(validate_name(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn upload_and_download_round_trip_files_and_dirs() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let tmp = std::env::temp_dir().join(format!("opencrt-scp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let src_dir = tmp.join("src");
        let sub = src_dir.join("nested");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(src_dir.join("hello.txt"), b"hello scp").unwrap();
        std::fs::write(sub.join("deep.bin"), [0u8, 1, 2, 255]).unwrap();
        let dst_dir = tmp.join("dst");
        std::fs::create_dir_all(&dst_dir).unwrap();

        // Pipe upload directly into download over an in-memory duplex stream.
        rt.block_on(async {
            let (client_side, server_side) = tokio::io::duplex(64 * 1024);
            let (cr, mut cw) = tokio::io::split(client_side);
            let (sr, mut sw) = tokio::io::split(server_side);
            let mut cr = BufReader::new(cr);
            let mut sr = BufReader::new(sr);

            let up_files = vec![src_dir.clone()];
            let up = async {
                let mut seen = Vec::new();
                upload_stream(&mut cr, &mut cw, &up_files, true, &mut |n, d, t| seen.push((n.to_string(), d, t))).await?;
                cw.shutdown().await?;
                Ok::<_, anyhow::Error>(seen)
            };
            let down = async {
                let mut seen = Vec::new();
                download_stream(&mut sr, &mut sw, &dst_dir, true, &mut |n, d, t| seen.push((n.to_string(), d, t))).await?;
                Ok::<_, anyhow::Error>(seen)
            };
            let (up_res, down_res) = tokio::join!(up, down);
            assert!(!up_res.unwrap().is_empty());
            assert!(!down_res.unwrap().is_empty());
        });

        assert_eq!(std::fs::read(dst_dir.join("src/hello.txt")).unwrap(), b"hello scp");
        assert_eq!(std::fs::read(dst_dir.join("src/nested/deep.bin")).unwrap(), &[0u8, 1, 2, 255]);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn download_rejects_path_traversal_and_remote_errors() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let tmp = std::env::temp_dir().join(format!("opencrt-scp-sec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        rt.block_on(async {
            // Path traversal attempt:
            let (client_side, mut server_side) = tokio::io::duplex(4096);
            let (cr, mut cw) = tokio::io::split(client_side);
            let mut cr = BufReader::new(cr);
            let server = async {
                let mut ack = [0u8; 1];
                let _ = server_side.read_exact(&mut ack).await;
                let _ = server_side.write_all(b"C0644 4 ../escape.txt\n").await;
            };
            let mut noop = |_: &str, _: u64, _: u64| {};
            let client = download_stream(&mut cr, &mut cw, &tmp, true, &mut noop);
            let (_, res) = tokio::join!(server, client);
            assert!(res.unwrap_err().to_string().contains("unsafe file name"));
            assert!(!tmp.join("../escape.txt").exists());

            // Server error byte:
            let (client_side, mut server_side) = tokio::io::duplex(4096);
            let (cr, mut cw) = tokio::io::split(client_side);
            let mut cr = BufReader::new(cr);
            let server = async {
                let mut ack = [0u8; 1];
                let _ = server_side.read_exact(&mut ack).await;
                let _ = server_side.write_all(b"\x01scp: /no/such: No such file or directory\n").await;
            };
            let mut noop = |_: &str, _: u64, _: u64| {};
            let client = download_stream(&mut cr, &mut cw, &tmp, false, &mut noop);
            let (_, res) = tokio::join!(server, client);
            assert!(res.unwrap_err().to_string().contains("No such file or directory"));
        });

        let _ = std::fs::remove_dir_all(&tmp);
    }

    // --- end-to-end tests over an in-process russh SSH2 server ---

    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use russh::keys::PrivateKey;
    use russh::keys::ssh_key::private::Ed25519Keypair;
    use russh::server::{self, Auth, Msg, Session};
    use russh::{Channel, ChannelId};

    #[derive(Clone)]
    enum ServerMode {
        /// Pure-Rust SCP responder (runs on every OS, including Windows).
        BuiltIn,
        /// SFTP-only responder (rejects `exec`), proving `connect_auto` prefers SFTP.
        Sftp(crate::memfs::Files),
        /// Spawns `/bin/sh -c <cmd>` so real system OpenSSH `scp` handles the wire.
        #[cfg(unix)]
        SystemScp,
    }

    struct ScpServer {
        root: PathBuf,
        mode: ServerMode,
        channels: HashMap<ChannelId, Channel<Msg>>,
    }

    /// Undo `shell_quote`: strip outer `'...'` and unescape `'\''`.
    fn unquote(s: &str) -> String {
        let s = s.trim();
        let inner = s.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')).unwrap_or(s);
        inner.replace("'\\''", "'")
    }

    impl server::Handler for ScpServer {
        type Error = russh::Error;

        async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, Self::Error> {
            Ok(if user == "u" && password == "p" { Auth::Accept } else { Auth::reject() })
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

        /// Serve SFTP in `Sftp` mode; reject it otherwise so `connect_auto` falls back to SCP.
        async fn subsystem_request(&mut self, id: ChannelId, name: &str, session: &mut Session) -> Result<(), Self::Error> {
            if let (ServerMode::Sftp(files), "sftp", Some(channel)) = (&self.mode, name, self.channels.remove(&id)) {
                session.channel_success(id)?;
                let fs = crate::memfs::MemFs::new(files.clone());
                tokio::spawn(russh_sftp::server::run(channel.into_stream(), fs));
                return Ok(());
            }
            self.channels.remove(&id);
            session.channel_failure(id)
        }

        /// Shell session, used to test `run_shared` on an existing tab's SSH connection.
        async fn shell_request(&mut self, id: ChannelId, session: &mut Session) -> Result<(), Self::Error> {
            self.channels.remove(&id);
            session.channel_success(id)
        }

        async fn exec_request(&mut self, id: ChannelId, data: &[u8], session: &mut Session) -> Result<(), Self::Error> {
            if matches!(self.mode, ServerMode::Sftp(_)) {
                self.channels.remove(&id);
                return session.channel_failure(id);
            }
            let Some(channel) = self.channels.remove(&id) else {
                return session.channel_failure(id);
            };
            session.channel_success(id)?;
            let cmd = String::from_utf8_lossy(data).into_owned();
            let root = self.root.clone();
            let mode = self.mode.clone();
            tokio::spawn(async move {
                let stream = channel.into_stream();
                match mode {
                    ServerMode::Sftp(_) => unreachable!(),
                    ServerMode::BuiltIn => {
                        let (r, mut w) = tokio::io::split(stream);
                        let mut reader = BufReader::new(r);
                        let rest = cmd.strip_prefix("scp ").unwrap_or(&cmd).trim();
                        let (recursive, rest) = match rest.strip_prefix("-r ") {
                            Some(r) => (true, r.trim()),
                            None => (false, rest),
                        };
                        let mut noop = |_: &str, _: u64, _: u64| {};
                        let res = if let Some(target) = rest.strip_prefix("-t ") {
                            let dest = root.join(unquote(target));
                            download_stream(&mut reader, &mut w, &dest, recursive, &mut noop).await
                        } else if let Some(target) = rest.strip_prefix("-f ") {
                            let src = root.join(unquote(target));
                            upload_stream(&mut reader, &mut w, &[src], recursive, &mut noop).await
                        } else {
                            Err(anyhow!("unsupported test command: {cmd}"))
                        };
                        if let Err(e) = res {
                            let _ = w.write_all(format!("\x01{e}\n").as_bytes()).await;
                        }
                        let _ = w.shutdown().await;
                    }
                    #[cfg(unix)]
                    ServerMode::SystemScp => {
                        let Ok(mut child) = tokio::process::Command::new("/bin/sh")
                            .arg("-c")
                            .arg(&cmd)
                            .current_dir(&root)
                            .stdin(std::process::Stdio::piped())
                            .stdout(std::process::Stdio::piped())
                            .stderr(std::process::Stdio::piped())
                            .spawn()
                        else {
                            return;
                        };
                        let (mut ch_r, mut ch_w) = tokio::io::split(stream);
                        let mut stdin = child.stdin.take().unwrap();
                        let mut stdout = child.stdout.take().unwrap();
                        let to_child = async {
                            let _ = tokio::io::copy(&mut ch_r, &mut stdin).await;
                            let _ = stdin.shutdown().await;
                        };
                        let from_child = async {
                            let _ = tokio::io::copy(&mut stdout, &mut ch_w).await;
                            let _ = ch_w.shutdown().await;
                        };
                        let _ = tokio::join!(to_child, from_child);
                        let _ = child.wait().await;
                    }
                }
            });
            Ok(())
        }
    }

    fn start_scp_server(root: PathBuf, mode: ServerMode) -> u16 {
        let key = PrivateKey::from(Ed25519Keypair::from_seed(&[11; 32]));
        let config = Arc::new(server::Config {
            keys: vec![key],
            auth_rejection_time: Duration::ZERO,
            auth_rejection_time_initial: Some(Duration::ZERO),
            ..Default::default()
        });
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
            rt.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                loop {
                    let (stream, _) = listener.accept().await.unwrap();
                    let handler = ScpServer { root: root.clone(), mode: mode.clone(), channels: HashMap::new() };
                    let config = config.clone();
                    tokio::spawn(async move {
                        if let Ok(session) = server::run_stream(config, stream, handler).await {
                            let _ = session.await;
                        }
                    });
                }
            });
        });
        port
    }

    fn test_creds() -> Credentials {
        Credentials {
            user: "u".into(),
            password: Some("p".into()),
            key_path: None,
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

    fn drive_to_end(mut handle: SshHandle) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            assert!(Instant::now() < deadline, "SCP transfer timed out");
            match handle.try_recv() {
                Ok(SshEvent::UnknownHostKey(p)) => {
                    let _ = p.reply.send(ssh::HostKeyDecision::AcceptOnce);
                }
                Ok(SshEvent::Error(e)) => return Err(e),
                Ok(SshEvent::Closed) | Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => return Ok(()),
                Ok(_) => {}
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(5)),
            }
        }
    }

    #[test]
    fn end_to_end_scp_over_ssh_server() {
        let tmp = std::env::temp_dir().join(format!("opencrt-scp-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let (server_root, client_dir) = (tmp.join("srv"), tmp.join("cli"));
        std::fs::create_dir_all(server_root.join("inbox")).unwrap();
        std::fs::create_dir_all(client_dir.join("tree/sub")).unwrap();
        std::fs::write(client_dir.join("hello.txt"), b"from client").unwrap();
        std::fs::write(client_dir.join("tree/a.txt"), b"alpha").unwrap();
        std::fs::write(client_dir.join("tree/sub/b.bin"), [1u8, 2, 3, 4]).unwrap();

        let port = start_scp_server(server_root.clone(), ServerMode::BuiltIn);
        let kh = Some(tmp.join("known_hosts"));

        // 1. Direct SCP single-file upload and download.
        let h = connect(
            "127.0.0.1".into(),
            port,
            test_creds(),
            kh.clone(),
            Job::Upload { files: vec![client_dir.join("hello.txt")], remote: "inbox/hello.txt".into(), recursive: false },
        );
        drive_to_end(h).unwrap();
        assert_eq!(std::fs::read(server_root.join("inbox/hello.txt")).unwrap(), b"from client");

        let h = connect(
            "127.0.0.1".into(),
            port,
            test_creds(),
            kh.clone(),
            Job::Download { remote: "inbox/hello.txt".into(), local: client_dir.join("got.txt"), recursive: false },
        );
        drive_to_end(h).unwrap();
        assert_eq!(std::fs::read(client_dir.join("got.txt")).unwrap(), b"from client");

        // 2. Recursive directory upload and download.
        let h = connect(
            "127.0.0.1".into(),
            port,
            test_creds(),
            kh.clone(),
            Job::Upload { files: vec![client_dir.join("tree")], remote: "inbox".into(), recursive: true },
        );
        drive_to_end(h).unwrap();
        assert_eq!(std::fs::read(server_root.join("inbox/tree/sub/b.bin")).unwrap(), [1, 2, 3, 4]);

        let downloaded_tree = client_dir.join("out");
        std::fs::create_dir_all(&downloaded_tree).unwrap();
        let h = connect(
            "127.0.0.1".into(),
            port,
            test_creds(),
            kh.clone(),
            Job::Download { remote: "inbox/tree".into(), local: downloaded_tree.clone(), recursive: true },
        );
        drive_to_end(h).unwrap();
        assert_eq!(std::fs::read(downloaded_tree.join("tree/a.txt")).unwrap(), b"alpha");
        assert_eq!(std::fs::read(downloaded_tree.join("tree/sub/b.bin")).unwrap(), [1, 2, 3, 4]);

        // 3. `connect_auto`: server rejects SFTP, client falls back to SCP on the same SSH session.
        let h = connect_auto(
            "127.0.0.1".into(),
            port,
            test_creds(),
            kh.clone(),
            Job::Download { remote: "inbox/hello.txt".into(), local: client_dir.join("auto.txt"), recursive: false },
            vec![r#"get "inbox/hello.txt" "auto.txt""#.into()],
            client_dir.clone(),
        );
        drive_to_end(h).unwrap();
        assert_eq!(std::fs::read(client_dir.join("auto.txt")).unwrap(), b"from client");

        // 4. `run_shared`: GUI transfer over an active tab's shared SSH connection.
        let mut shell = ssh::connect("127.0.0.1".into(), port, test_creds(), kh, ssh::Pty::new("", 80, 24), Vec::new());
        let deadline = Instant::now() + Duration::from_secs(10);
        let shared = loop {
            assert!(Instant::now() < deadline, "shell connect timed out");
            match shell.try_recv() {
                Ok(SshEvent::UnknownHostKey(p)) => {
                    let _ = p.reply.send(ssh::HostKeyDecision::AcceptOnce);
                }
                Ok(SshEvent::Session(link)) => break link.upgrade().unwrap(),
                Ok(SshEvent::Error(e)) => panic!("shell failed: {e}"),
                Ok(_) => {}
                Err(_) => std::thread::sleep(Duration::from_millis(5)),
            }
        };
        let rx = run_shared(
            shared,
            Job::Upload { files: vec![client_dir.join("hello.txt")], remote: "inbox/shared.txt".into(), recursive: false },
        );
        let mut done = None;
        while let Ok(p) = rx.recv_timeout(Duration::from_secs(10)) {
            if let Progress::Done(res) = p {
                done = Some(res);
                break;
            }
        }
        assert!(done.expect("Done event").is_ok());
        assert_eq!(std::fs::read(server_root.join("inbox/shared.txt")).unwrap(), b"from client");
        drop(shell);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    #[test]
    fn interoperates_with_system_openssh_scp() {
        if std::process::Command::new("scp").output().is_err() {
            return;
        }
        let tmp = std::env::temp_dir().join(format!("opencrt-scp-real-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let (server_root, client_dir) = (tmp.join("srv"), tmp.join("cli"));
        std::fs::create_dir_all(&server_root).unwrap();
        std::fs::create_dir_all(client_dir.join("dir/nest")).unwrap();
        // Spaces and an apostrophe exercise POSIX shell quoting against real /bin/sh + scp.
        let tricky = client_dir.join("it's a test.txt");
        std::fs::write(&tricky, b"real openssh scp payload").unwrap();
        std::fs::write(client_dir.join("dir/nest/item.txt"), b"nested payload").unwrap();

        let port = start_scp_server(server_root.clone(), ServerMode::SystemScp);
        let kh = Some(tmp.join("known_hosts"));

        // Single file upload & download against real OpenSSH `scp`.
        let h = connect(
            "127.0.0.1".into(),
            port,
            test_creds(),
            kh.clone(),
            Job::Upload { files: vec![tricky], remote: "it's a test.txt".into(), recursive: false },
        );
        drive_to_end(h).unwrap();
        assert_eq!(std::fs::read(server_root.join("it's a test.txt")).unwrap(), b"real openssh scp payload");

        let h = connect(
            "127.0.0.1".into(),
            port,
            test_creds(),
            kh.clone(),
            Job::Download { remote: "it's a test.txt".into(), local: client_dir.join("back.txt"), recursive: false },
        );
        drive_to_end(h).unwrap();
        assert_eq!(std::fs::read(client_dir.join("back.txt")).unwrap(), b"real openssh scp payload");

        // Recursive directory upload & download against real OpenSSH `scp -r`.
        let h = connect(
            "127.0.0.1".into(),
            port,
            test_creds(),
            kh.clone(),
            Job::Upload { files: vec![client_dir.join("dir")], remote: ".".into(), recursive: true },
        );
        drive_to_end(h).unwrap();
        assert_eq!(std::fs::read(server_root.join("dir/nest/item.txt")).unwrap(), b"nested payload");

        let out_dir = client_dir.join("out");
        std::fs::create_dir_all(&out_dir).unwrap();
        let h = connect(
            "127.0.0.1".into(),
            port,
            test_creds(),
            kh.clone(),
            Job::Download { remote: "dir".into(), local: out_dir.clone(), recursive: true },
        );
        drive_to_end(h).unwrap();
        assert_eq!(std::fs::read(out_dir.join("dir/nest/item.txt")).unwrap(), b"nested payload");

        // Nonexistent remote file reports OpenSSH scp's error cleanly.
        let h = connect(
            "127.0.0.1".into(),
            port,
            test_creds(),
            kh,
            Job::Download { remote: "no-such-file.txt".into(), local: client_dir.join("nope.txt"), recursive: false },
        );
        assert!(drive_to_end(h).is_err());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn connect_auto_uses_sftp_when_available() {
        let tmp = std::env::temp_dir().join(format!("opencrt-scp-sftp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let files: crate::memfs::Files = Default::default();
        files.lock().unwrap().insert("/home/note.txt".into(), b"via sftp".to_vec());

        // `ServerMode::Sftp` rejects `exec`, so this only passes if `connect_auto` uses SFTP.
        let port = start_scp_server(tmp.clone(), ServerMode::Sftp(files.clone()));
        let kh = Some(tmp.join("known_hosts"));

        let h = connect_auto(
            "127.0.0.1".into(),
            port,
            test_creds(),
            kh.clone(),
            Job::Download { remote: "note.txt".into(), local: tmp.join("got.txt"), recursive: false },
            vec![r#"get "note.txt" "got.txt""#.into()],
            tmp.clone(),
        );
        drive_to_end(h).unwrap();
        assert_eq!(std::fs::read(tmp.join("got.txt")).unwrap(), b"via sftp");

        std::fs::write(tmp.join("up.txt"), b"uploaded via sftp").unwrap();
        let h = connect_auto(
            "127.0.0.1".into(),
            port,
            test_creds(),
            kh,
            Job::Upload { files: vec![tmp.join("up.txt")], remote: "up.txt".into(), recursive: false },
            vec![r#"put "up.txt" "up.txt""#.into()],
            tmp.clone(),
        );
        drive_to_end(h).unwrap();
        assert_eq!(files.lock().unwrap().get("/home/up.txt").map(Vec::as_slice), Some(&b"uploaded via sftp"[..]));

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
