//! `tokio::process` for a program that cannot start one.
//!
//! An app is one module on the host; there is no second program to run. The
//! types are Tokio's, so code that names them builds, and starting a process
//! fails the way std's does on wasm32-wasip1: `Unsupported`.

use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::pin::Pin;
use std::process::{ExitStatus, Output, Stdio};
use std::task::{Context, Poll};

use tokio_real::io::{AsyncRead, AsyncWrite, ReadBuf};

fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "this app runs on Lacho, which does not start other processes",
    )
}

#[derive(Debug)]
pub struct Command(std::process::Command);

impl Command {
    pub fn new(program: impl AsRef<OsStr>) -> Command {
        Command(std::process::Command::new(program))
    }

    pub fn as_std(&self) -> &std::process::Command {
        &self.0
    }

    pub fn as_std_mut(&mut self) -> &mut std::process::Command {
        &mut self.0
    }

    pub fn into_std(self) -> std::process::Command {
        self.0
    }

    pub fn arg(&mut self, arg: impl AsRef<OsStr>) -> &mut Command {
        self.0.arg(arg);
        self
    }

    pub fn args<I, S>(&mut self, args: I) -> &mut Command
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.0.args(args);
        self
    }

    pub fn env(&mut self, key: impl AsRef<OsStr>, val: impl AsRef<OsStr>) -> &mut Command {
        self.0.env(key, val);
        self
    }

    pub fn envs<I, K, V>(&mut self, vars: I) -> &mut Command
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
    {
        self.0.envs(vars);
        self
    }

    pub fn env_remove(&mut self, key: impl AsRef<OsStr>) -> &mut Command {
        self.0.env_remove(key);
        self
    }

    pub fn env_clear(&mut self) -> &mut Command {
        self.0.env_clear();
        self
    }

    pub fn current_dir(&mut self, dir: impl AsRef<Path>) -> &mut Command {
        self.0.current_dir(dir);
        self
    }

    pub fn stdin(&mut self, cfg: impl Into<Stdio>) -> &mut Command {
        self.0.stdin(cfg);
        self
    }

    pub fn stdout(&mut self, cfg: impl Into<Stdio>) -> &mut Command {
        self.0.stdout(cfg);
        self
    }

    pub fn stderr(&mut self, cfg: impl Into<Stdio>) -> &mut Command {
        self.0.stderr(cfg);
        self
    }

    pub fn kill_on_drop(&mut self, _kill_on_drop: bool) -> &mut Command {
        self
    }

    pub fn get_program(&self) -> &OsStr {
        self.0.get_program()
    }

    pub fn get_args(&self) -> std::process::CommandArgs<'_> {
        self.0.get_args()
    }

    pub fn get_current_dir(&self) -> Option<&Path> {
        self.0.get_current_dir()
    }

    pub fn spawn(&mut self) -> io::Result<Child> {
        Err(unsupported())
    }

    pub async fn status(&mut self) -> io::Result<ExitStatus> {
        Err(unsupported())
    }

    pub async fn output(&mut self) -> io::Result<Output> {
        Err(unsupported())
    }
}

impl From<std::process::Command> for Command {
    fn from(std: std::process::Command) -> Command {
        Command(std)
    }
}

/// Never made: `Command::spawn` always fails.
#[derive(Debug)]
pub struct Child {
    pub stdin: Option<ChildStdin>,
    pub stdout: Option<ChildStdout>,
    pub stderr: Option<ChildStderr>,
}

impl Child {
    pub fn id(&self) -> Option<u32> {
        None
    }

    pub fn start_kill(&mut self) -> io::Result<()> {
        Err(unsupported())
    }

    pub async fn kill(&mut self) -> io::Result<()> {
        Err(unsupported())
    }

    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        Err(unsupported())
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        Err(unsupported())
    }

    pub async fn wait_with_output(self) -> io::Result<Output> {
        Err(unsupported())
    }
}

macro_rules! pipe {
    ($name:ident) => {
        #[derive(Debug)]
        pub struct $name(());

        impl AsyncRead for $name {
            fn poll_read(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                _buf: &mut ReadBuf<'_>,
            ) -> Poll<io::Result<()>> {
                Poll::Ready(Err(unsupported()))
            }
        }

        impl AsyncWrite for $name {
            fn poll_write(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                _buf: &[u8],
            ) -> Poll<io::Result<usize>> {
                Poll::Ready(Err(unsupported()))
            }

            fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }

            fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }
    };
}

pipe!(ChildStdin);
pipe!(ChildStdout);
pipe!(ChildStderr);
