//! Platform signal listeners and their corresponding process exit codes.

/// A request from outside to stop cfmpeg.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interrupt {
    /// Ctrl-C (SIGINT).
    CtrlC,
    /// SIGTERM, or Ctrl-Break and a closing console on Windows.
    Terminate,
}

impl Interrupt {
    /// The status shells report for a process stopped by the signal: 128 plus
    /// the signal number.
    pub fn exit_code(self) -> i32 {
        match self {
            Self::CtrlC => 130,
            Self::Terminate => 143,
        }
    }
}

/// Listens for interrupts for as long as it is alive.
///
/// Once a listener exists, Ctrl-C and SIGTERM no longer end the process on
/// their own; whoever holds the listener decides how to stop.
pub struct Interrupts {
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
    #[cfg(windows)]
    ctrl_c: tokio::signal::windows::CtrlC,
    #[cfg(windows)]
    ctrl_break: tokio::signal::windows::CtrlBreak,
    #[cfg(windows)]
    ctrl_close: tokio::signal::windows::CtrlClose,
}

impl Interrupts {
    #[cfg(unix)]
    pub fn listen() -> std::io::Result<Self> {
        use tokio::signal::unix::{signal, SignalKind};

        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
        })
    }

    #[cfg(windows)]
    pub fn listen() -> std::io::Result<Self> {
        use tokio::signal::windows::{ctrl_break, ctrl_c, ctrl_close};

        Ok(Self {
            ctrl_c: ctrl_c()?,
            ctrl_break: ctrl_break()?,
            ctrl_close: ctrl_close()?,
        })
    }

    /// Waits for the next interrupt. Cancel safe: an interrupt that arrives
    /// while nobody is waiting is delivered to the next call.
    #[cfg(unix)]
    pub async fn next(&mut self) -> Interrupt {
        tokio::select! {
            _ = self.interrupt.recv() => Interrupt::CtrlC,
            _ = self.terminate.recv() => Interrupt::Terminate,
        }
    }

    /// Waits for the next interrupt. Cancel safe: an interrupt that arrives
    /// while nobody is waiting is delivered to the next call.
    #[cfg(windows)]
    pub async fn next(&mut self) -> Interrupt {
        tokio::select! {
            _ = self.ctrl_c.recv() => Interrupt::CtrlC,
            _ = self.ctrl_break.recv() => Interrupt::Terminate,
            _ = self.ctrl_close.recv() => Interrupt::Terminate,
        }
    }
}
