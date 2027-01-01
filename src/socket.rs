//! The control socket: a local socket that streams the daemon's state to its
//! clients and takes their commands. It runs on the daemon's one thread, in
//! the time it would otherwise sleep, so no client can hold up the fans.

use std::{
    ffi::CString,
    fs,
    io::{self, BufRead, BufReader, ErrorKind, Read, Write},
    net::Shutdown,
    os::{
        fd::AsRawFd,
        unix::{
            fs::{FileTypeExt, PermissionsExt},
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    thread,
    time::Instant,
};

use anyhow::{bail, Context, Result};

use crate::api::{Command, Message, State};

/// Where the socket is unless the config or --socket says otherwise.
pub const DEFAULT_PATH: &str = "/run/t2fanrd.sock";
const MAX_CLIENTS: usize = 16;
/// The longest command, and the most a client may leave unread.
const MAX_INPUT: usize = 4 * 1024;
const MAX_OUTPUT: usize = 64 * 1024;

/// What a call to [`Server::serve`] ended with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Served {
    /// The time is up, or a signal arrived.
    Quiet,
    /// A client came or sent a command, so the state should go out now.
    News,
}

pub struct Server {
    listener: UnixListener,
    path: PathBuf,
    clients: Vec<Client>,
}

impl Server {
    /// Opens the socket for root and, if given, the members of a group.
    pub fn bind(path: &Path, group: Option<&str>) -> Result<Self> {
        remove_stale(path)?;
        // Nobody else can connect until the group and the mode are set. The tests
        // have more threads, whose new folders this leaves usable.
        // SAFETY: umask has no preconditions, and the daemon has one thread.
        let old = unsafe { libc::umask(0o077) };
        let listener = UnixListener::bind(path);
        // SAFETY: as above.
        unsafe { libc::umask(old) };
        let server = Self {
            listener: listener.with_context(|| format!("cannot open {}", path.display()))?,
            path: path.to_owned(),
            clients: Vec::new(),
        };
        server.listener.set_nonblocking(true)?;
        if let Some(group) = group {
            std::os::unix::fs::chown(path, None, Some(group_id(group)?))
                .with_context(|| format!("cannot give {} to {group}", path.display()))?;
            fs::set_permissions(path, fs::Permissions::from_mode(0o660))?;
        }
        Ok(server)
    }

    pub fn has_clients(&self) -> bool {
        !self.clients.is_empty()
    }

    /// Sends the state to every client. One that still has older messages to
    /// read skips this one.
    pub fn publish(&mut self, state: State) {
        let line = line(&Message::State(state));
        for client in &mut self.clients {
            if client.output.is_empty() {
                client.output.extend_from_slice(&line);
            }
            if client.phase == Phase::Asked {
                client.phase = Phase::Answered;
            }
            client.flush();
        }
        self.clients.retain(|c| !c.finished());
    }

    /// Takes clients and their commands until the given time, or until there is
    /// news for them.
    pub fn serve(
        &mut self,
        until: Instant,
        handle: &mut dyn FnMut(Command) -> Result<()>,
    ) -> Result<Served> {
        loop {
            let mut polled = vec![poll_fd(&self.listener, libc::POLLIN)];
            polled.extend(self.clients.iter().map(Client::poll_fd));
            let left = until.saturating_duration_since(Instant::now());
            let timeout = i32::try_from(left.as_micros().div_ceil(1000)).unwrap_or(i32::MAX);
            // SAFETY: the pointer and the length describe one live array.
            let ready =
                unsafe { libc::poll(polled.as_mut_ptr(), polled.len() as libc::nfds_t, timeout) };
            if ready < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == ErrorKind::Interrupted {
                    return Ok(Served::Quiet);
                }
                return Err(err).context("cannot wait for clients");
            }
            if ready == 0 {
                return Ok(Served::Quiet);
            }

            let mut served = Served::Quiet;
            for (client, polled) in self.clients.iter_mut().zip(&polled[1..]) {
                if polled.revents & libc::POLLOUT != 0 {
                    client.flush();
                }
                if polled.revents & libc::POLLIN != 0 {
                    if client.receive(handle) == Served::News {
                        served = Served::News;
                    }
                } else if polled.revents & (libc::POLLHUP | libc::POLLERR) != 0 {
                    client.phase = Phase::Gone;
                }
            }
            self.clients.retain(|c| !c.finished());
            if polled[0].revents != 0 && self.accept()? == Served::News {
                served = Served::News;
            }
            if served == Served::News {
                return Ok(served);
            }
        }
    }

    fn accept(&mut self) -> Result<Served> {
        let stream = match self.listener.accept() {
            Ok((stream, _)) => stream,
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::WouldBlock | ErrorKind::ConnectionAborted | ErrorKind::Interrupted
                ) =>
            {
                return Ok(Served::Quiet)
            }
            Err(err) => return Err(err).context("cannot accept a client"),
        };
        if self.clients.len() >= MAX_CLIENTS {
            return Ok(Served::Quiet);
        }
        stream.set_nonblocking(true)?;
        self.clients.push(Client {
            stream,
            phase: Phase::Open,
            input: Vec::new(),
            output: Vec::new(),
        });
        Ok(Served::News)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Open,
    /// It sent everything and still gets one more state, so that
    /// `t2fanrd ctl < commands` ends with the result.
    Asked,
    Answered,
    Gone,
}

struct Client {
    stream: UnixStream,
    phase: Phase,
    input: Vec<u8>,
    output: Vec<u8>,
}

impl Client {
    fn poll_fd(&self) -> libc::pollfd {
        let mut events = 0;
        if self.phase == Phase::Open {
            events |= libc::POLLIN;
        }
        if !self.output.is_empty() {
            events |= libc::POLLOUT;
        }
        poll_fd(&self.stream, events)
    }

    fn finished(&self) -> bool {
        match self.phase {
            Phase::Open | Phase::Asked => self.output.len() > MAX_OUTPUT,
            Phase::Answered => self.output.is_empty(),
            Phase::Gone => true,
        }
    }

    /// Reads what has arrived and runs each whole command.
    fn receive(&mut self, handle: &mut dyn FnMut(Command) -> Result<()>) -> Served {
        let mut buf = [0u8; MAX_INPUT];
        match self.stream.read(&mut buf) {
            Ok(0) => {
                self.phase = Phase::Asked;
                return Served::News;
            }
            Ok(n) => self.input.extend_from_slice(&buf[..n]),
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
            Err(_) => self.phase = Phase::Gone,
        }

        let mut served = Served::Quiet;
        while let Some(end) = self.input.iter().position(|&b| b == b'\n') {
            let command: Vec<u8> = self.input.drain(..=end).collect();
            if command.trim_ascii().is_empty() {
                continue;
            }
            let result = serde_json::from_slice(&command)
                .context("not a command")
                .and_then(&mut *handle);
            self.output.extend(line(&match result {
                Ok(()) => Message::Done(true),
                Err(err) => Message::Error(format!("{err:#}")),
            }));
            served = Served::News;
        }
        if self.input.len() > MAX_INPUT {
            self.phase = Phase::Gone;
        }
        self.flush();
        served
    }

    /// Writes what the socket takes; the rest waits for the next poll.
    fn flush(&mut self) {
        while !self.output.is_empty() {
            match self.stream.write(&self.output) {
                Ok(n) if n > 0 => drop(self.output.drain(..n)),
                Err(err) if err.kind() == ErrorKind::WouldBlock => return,
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                _ => {
                    self.phase = Phase::Gone;
                    return;
                }
            }
        }
    }
}

fn poll_fd(file: &impl AsRawFd, events: i16) -> libc::pollfd {
    libc::pollfd {
        fd: file.as_raw_fd(),
        events,
        revents: 0,
    }
}

fn line(message: &Message) -> Vec<u8> {
    let mut line = serde_json::to_vec(message).expect("messages have only string keys");
    line.push(b'\n');
    line
}

/// Removes the socket of a daemon that was killed; one that still answers is in
/// use.
fn remove_stale(path: &Path) -> Result<()> {
    let is_socket = match fs::symlink_metadata(path) {
        Ok(found) => found.file_type().is_socket(),
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err).with_context(|| format!("cannot open {}", path.display())),
    };
    if !is_socket {
        bail!("{} exists and is not a socket", path.display());
    }
    if UnixStream::connect(path).is_ok() {
        bail!("{} is in use", path.display());
    }
    fs::remove_file(path).with_context(|| format!("cannot remove {}", path.display()))
}

fn group_id(name: &str) -> Result<u32> {
    let c_name = CString::new(name).context("a group name has no NUL")?;
    // SAFETY: the name is a valid C string, and nothing else uses the group
    // database while the result is read.
    let group = unsafe { libc::getgrnam(c_name.as_ptr()).as_ref() };
    group
        .map(|g| g.gr_gid)
        .with_context(|| format!("no group {name}"))
}

/// Sends one command to the daemon and waits for its answer.
pub fn send(path: &Path, command: &Command) -> Result<()> {
    let mut stream = connect(path)?;
    let mut text = serde_json::to_vec(command)?;
    text.push(b'\n');
    stream.write_all(&text)?;
    for line in BufReader::new(stream).lines() {
        match serde_json::from_str(&line?).context("cannot read the answer")? {
            Message::State(_) => {}
            Message::Done(_) => return Ok(()),
            Message::Error(err) => bail!(err),
        }
    }
    bail!("t2fanrd stopped before it answered")
}

/// Joins stdin and stdout to the socket, so a program can reach the daemon of
/// another machine through `ssh machine t2fanrd ctl`. Ends when the daemon
/// stops, or one state after stdin ends.
pub fn relay(path: &Path) -> Result<()> {
    let mut stream = connect(path)?;
    let mut commands = stream.try_clone()?;
    thread::spawn(move || {
        // Either way there are no more commands; the reading side goes on.
        let _ = io::copy(&mut io::stdin(), &mut commands);
        let _ = commands.shutdown(Shutdown::Write);
    });
    let mut stdout = io::stdout();
    let mut buf = [0u8; 8 * 1024];
    loop {
        let n = match stream.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(err).context("lost t2fanrd"),
        };
        let written = stdout.write_all(&buf[..n]).and_then(|()| stdout.flush());
        match written {
            Err(err) if err.kind() == ErrorKind::BrokenPipe => return Ok(()),
            result => result.context("cannot write to stdout")?,
        }
    }
}

fn connect(path: &Path) -> Result<UnixStream> {
    UnixStream::connect(path).with_context(|| format!("cannot reach t2fanrd at {}", path.display()))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn state() -> State {
        State {
            version: "test".to_owned(),
            config: "/etc/t2fanrd.toml".to_owned(),
            full_speed: false,
            notice: None,
            fans: Vec::new(),
            curves: Vec::new(),
            cpu: None,
        }
    }

    /// A server that takes one kind of command, until the client is done.
    fn answer(server: &mut Server) -> Vec<Command> {
        let mut taken = Vec::new();
        while taken.is_empty() || server.has_clients() {
            let served = server
                .serve(Instant::now() + Duration::from_secs(5), &mut |c| {
                    if matches!(c, Command::FullSpeed(_)) {
                        taken.push(c);
                        return Ok(());
                    }
                    bail!("no such fan")
                })
                .expect("serve");
            assert_eq!(served, Served::News, "the client never came back");
            server.publish(state());
        }
        taken
    }

    #[test]
    fn answers_commands_and_ends_with_the_state() {
        let path = std::env::temp_dir().join(format!("t2fanrd-{}.sock", std::process::id()));
        let mut server = Server::bind(&path, None).expect("bind");
        assert!(Server::bind(&path, None).is_err(), "the socket is in use");

        let client = {
            let path = path.clone();
            thread::spawn(move || {
                let mut stream = connect(&path).expect("connect");
                stream
                    .write_all(b"{\"full_speed\":true}\n\nnonsense\n{\"reset_fan\":\"x\"}\n")
                    .expect("send");
                stream.shutdown(Shutdown::Write).expect("shutdown");
                BufReader::new(stream)
                    .lines()
                    .map(|l| serde_json::from_str(&l.expect("read")).expect("parse"))
                    .collect::<Vec<Message>>()
            })
        };
        assert_eq!(answer(&mut server), [Command::FullSpeed(true)]);

        let mut messages = client.join().expect("client");
        assert_eq!(messages.pop(), Some(Message::State(state())));
        messages.retain(|m| !matches!(m, Message::State(_)));
        assert_eq!(messages.len(), 3, "{messages:?}");
        assert_eq!(messages[0], Message::Done(true));
        assert!(matches!(&messages[1], Message::Error(e) if e.starts_with("not a command")));
        assert_eq!(messages[2], Message::Error("no such fan".to_owned()));

        drop(server);
        assert!(!path.exists());
    }
}
