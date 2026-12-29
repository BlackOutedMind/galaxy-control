//! Lets another program follow and steer sharing. The background service starts
//! sharing as a process of its own and talks to it in lines of JSON: `Report`s
//! come out of its standard output, and it reads `Command`s from its input.

use std::io::Write;

use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot, watch};

/// How things stand while sharing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    /// Whether only keys switch, because the edges of the screen are not used.
    pub keys_only: bool,
    /// Devices that are ready, the most important one first.
    pub ready: Vec<Ready>,
    /// The device in use, or `None` for this PC.
    pub current: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ready {
    pub name: String,
    /// Whether it is reached over the network rather than Bluetooth.
    pub network: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Report {
    Status(Status),
    /// Why sharing ended.
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Command {
    /// Use the device with this name.
    SwitchTo(String),
    SwitchToPc,
}

/// Sharing's end of the conversation.
pub struct Remote {
    /// `None` until sharing has started.
    pub status: watch::Sender<Option<Status>>,
    pub commands: mpsc::UnboundedReceiver<Command>,
}

impl Remote {
    /// For when nobody listens.
    pub fn none() -> Self {
        Self { status: watch::channel(None).0, commands: mpsc::unbounded_channel().1 }
    }

    /// Talks over standard input and output. The receiver resolves when the
    /// other program is gone.
    pub fn stdio() -> (Self, oneshot::Receiver<()>) {
        let (status, mut changes) = watch::channel(None);
        let (tx, commands) = mpsc::unbounded_channel();
        let (gone, over) = oneshot::channel();
        // A plain thread, because a waiting read in tokio would hold up exiting.
        std::thread::spawn(move || {
            for line in std::io::stdin().lines().map_while(Result::ok) {
                match serde_json::from_str(&line) {
                    Ok(command) => drop(tx.send(command)),
                    Err(error) => tracing::warn!("ignoring a command: {error}"),
                }
            }
            let _ = gone.send(());
        });
        tokio::spawn(async move {
            while changes.changed().await.is_ok() {
                let status = changes.borrow_and_update().clone();
                if let Some(status) = status {
                    report(&Report::Status(status));
                }
            }
        });
        (Self { status, commands }, over)
    }
}

/// Writes one line. If nobody reads it, sharing is about to stop anyway.
pub fn report(report: &Report) {
    let line = serde_json::to_string(report).expect("plain data");
    let _ = writeln!(std::io::stdout().lock(), "{line}");
}
