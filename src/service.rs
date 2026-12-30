//! The background service: lets a desktop's menu start, stop and follow sharing
//! over D-Bus. Sharing itself runs as a separate process, so that everything it
//! took over is given back whenever it ends.

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use clap::ValueEnum;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::timeout;
use tracing::{info, warn};
use zbus::Connection;
use zbus::fdo::{self, RequestNameFlags};

use crate::config;
use crate::control::Side;
use crate::placement::Placement;
use crate::remote::{Command, Report, Status};

pub const NAME: &str = "io.github.BlackOutedMind.GalaxyControl";
pub const PATH: &str = "/io/github/BlackOutedMind/GalaxyControl";

/// How long sharing gets to close its hotspot and let go of devices.
const CLOSING: Duration = Duration::from_secs(10);
/// How often to look for devices that `arrange` or `login` changed.
const REFRESH: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Mode {
    /// Bluetooth first, and the network when it can.
    Bluetooth,
    /// Only Samsung's Multi control.
    Network,
}

impl Mode {
    fn name(self) -> &'static str {
        match self {
            Self::Bluetooth => "bluetooth",
            Self::Network => "network",
        }
    }

    fn command(self) -> &'static str {
        match self {
            Self::Bluetooth => "bluetooth",
            Self::Network => "run",
        }
    }
}

/// What the properties show.
#[derive(Debug, Clone, Default, PartialEq)]
struct View {
    state: &'static str,
    mode: &'static str,
    error: String,
    keys_only: bool,
    current: String,
    /// Name, side and connection.
    devices: Vec<(String, String, String)>,
}

type Answer = oneshot::Sender<Result<()>>;

enum Request {
    Start(Mode, Answer),
    Stop(Answer),
    Send(Command, Answer),
    Place(String, Side, Answer),
}

struct Interface {
    view: watch::Receiver<View>,
    requests: mpsc::Sender<Request>,
}

impl Interface {
    async fn ask(&self, request: impl FnOnce(Answer) -> Request) -> fdo::Result<()> {
        let (answer, answered) = oneshot::channel();
        let stopped = || fdo::Error::Failed("the service is stopping".into());
        self.requests.send(request(answer)).await.map_err(|_| stopped())?;
        answered.await.map_err(|_| stopped())?.map_err(|error| fdo::Error::Failed(format!("{error:#}")))
    }
}

#[zbus::interface(name = "io.github.BlackOutedMind.GalaxyControl")]
impl Interface {
    /// Starts sharing. `mode` is "bluetooth", which is also used when it is empty, or "network".
    async fn start(&self, mode: &str) -> fdo::Result<()> {
        let mode = if mode.is_empty() { "bluetooth" } else { mode };
        let mode = Mode::from_str(mode, false)
            .map_err(|_| fdo::Error::InvalidArgs("the mode is \"bluetooth\" or \"network\"".into()))?;
        self.ask(|answer| Request::Start(mode, answer)).await
    }

    /// Stops sharing. Returns once this PC has its input back.
    async fn stop(&self) -> fdo::Result<()> {
        self.ask(Request::Stop).await
    }

    /// Uses the device with this name. From this PC that only works when `KeysOnly` is true.
    async fn switch_to(&self, device: String) -> fdo::Result<()> {
        self.ask(|answer| Request::Send(Command::SwitchTo(device), answer)).await
    }

    /// Comes back to this PC.
    async fn switch_to_pc(&self) -> fdo::Result<()> {
        self.ask(|answer| Request::Send(Command::SwitchToPc, answer)).await
    }

    /// Puts a device on a side: "left", "right", "above" or "below".
    async fn place(&self, device: String, side: &str) -> fdo::Result<()> {
        let side = Side::from_str(side, false)
            .map_err(|_| fdo::Error::InvalidArgs("the side is left, right, above or below".into()))?;
        self.ask(|answer| Request::Place(device, side, answer)).await
    }

    /// "stopped", "starting" (perhaps waiting for the desktop's permission) or "running".
    #[zbus(property)]
    fn state(&self) -> String {
        self.view.borrow().state.into()
    }

    /// The mode in use, or empty.
    #[zbus(property)]
    fn mode(&self) -> String {
        self.view.borrow().mode.into()
    }

    /// Why sharing ended by itself the last time, or empty.
    #[zbus(property)]
    fn last_error(&self) -> String {
        self.view.borrow().error.clone()
    }

    /// Whether only keys and `SwitchTo` lead to devices, not the edges of the screen.
    #[zbus(property)]
    fn keys_only(&self) -> bool {
        self.view.borrow().keys_only
    }

    /// The name of the device in use, or empty for this PC.
    #[zbus(property)]
    fn current_device(&self) -> String {
        self.view.borrow().current.clone()
    }

    /// Each device's name, side (or empty) and connection: "bluetooth", "network",
    /// or empty when it is not ready.
    #[zbus(property)]
    fn devices(&self) -> Vec<(String, String, String)> {
        self.view.borrow().devices.clone()
    }
}

/// A process that shares.
struct Sharing {
    mode: Mode,
    child: Child,
    input: ChildStdin,
    output: Lines<BufReader<ChildStdout>>,
    status: Option<Status>,
    error: Option<String>,
}

impl Sharing {
    fn start(program: &PathBuf, adapter: &str, options: &[String], mode: Mode) -> Result<Self> {
        let mut child = tokio::process::Command::new(program)
            .args(["--adapter", adapter, mode.command(), "--remote"])
            .args(options)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("start sharing")?;
        let input = child.stdin.take().expect("piped");
        let output = BufReader::new(child.stdout.take().expect("piped")).lines();
        Ok(Self { mode, child, input, output, status: None, error: None })
    }

    /// Checks whether `command` can work now, because nothing answers it later.
    fn check(&self, command: &Command) -> Result<()> {
        let status = self.status.as_ref().context("sharing has not started yet")?;
        let Command::SwitchTo(name) = command else { return Ok(()) };
        if !status.ready.iter().any(|ready| ready.name == *name) {
            bail!("{name} is not ready");
        }
        if !status.keys_only && status.current.is_none() {
            bail!("the desktop only allows this at the edges of the screen: push the pointer past one");
        }
        Ok(())
    }

    async fn send(&mut self, command: &Command) -> Result<()> {
        self.check(command)?;
        let line = serde_json::to_string(command)? + "\n";
        self.input.write_all(line.as_bytes()).await.context("sharing just ended")
    }

    async fn stop(self) {
        let Self { mut child, input, output, .. } = self;
        // Sharing cleans up and ends once nobody can send it commands any more.
        drop(input);
        if timeout(CLOSING, child.wait()).await.is_err() {
            warn!("sharing did not stop by itself");
            let _ = child.kill().await;
        }
        drop(output);
    }

    /// Why it ended, once its output did.
    async fn ended(mut self) -> String {
        let status = match timeout(CLOSING, self.child.wait()).await {
            Ok(status) => status,
            Err(_) => return "sharing hung".into(),
        };
        self.error.unwrap_or_else(|| match status {
            Ok(status) if status.success() => String::new(),
            Ok(status) => format!("sharing ended unexpectedly ({status})"),
            Err(error) => error.to_string(),
        })
    }
}

/// The next line of a running process. `None` when it ended, never without one.
async fn next_line(sharing: &mut Option<Sharing>) -> Option<String> {
    match sharing {
        Some(sharing) => sharing.output.next_line().await.ok().flatten(),
        None => std::future::pending().await,
    }
}

pub struct Service {
    /// This program.
    pub program: PathBuf,
    pub adapter: String,
    /// Names of the devices on the Samsung account.
    pub known: fn() -> Vec<String>,
}

/// The devices to show, and the sign-in they come from.
struct Devices {
    known: Vec<String>,
    placement: Placement,
}

impl Devices {
    fn list(&self, status: Option<&Status>) -> Vec<(String, String, String)> {
        let ready = status.map(|status| &status.ready[..]).unwrap_or_default();
        let mut names: Vec<String> = ready.iter().map(|ready| ready.name.clone()).collect();
        for name in self.known.iter().cloned().chain(self.placement.names()) {
            if !names.contains(&name) {
                names.push(name);
            }
        }
        names.sort_by_key(|name| self.placement.rank(name));
        let row = |name: String| {
            let side = self.placement.side(&name).map(|side| format!("{side:?}").to_lowercase()).unwrap_or_default();
            let connection = match ready.iter().find(|ready| ready.name == name) {
                Some(ready) if ready.network => "network",
                Some(_) => "bluetooth",
                None => "",
            };
            (name, side, connection.to_string())
        };
        names.into_iter().map(row).collect()
    }

    fn view(&self, sharing: Option<&Sharing>, error: &str) -> View {
        let status = sharing.and_then(|sharing| sharing.status.as_ref());
        View {
            state: match (sharing, status) {
                (None, _) => "stopped",
                (Some(_), None) => "starting",
                (Some(_), Some(_)) => "running",
            },
            mode: sharing.map(|sharing| sharing.mode.name()).unwrap_or_default(),
            error: error.to_string(),
            keys_only: status.is_some_and(|status| status.keys_only),
            current: status.and_then(|status| status.current.clone()).unwrap_or_default(),
            devices: self.list(status),
        }
    }
}

impl Service {
    /// Serves until the process is told to end.
    pub async fn run(self, connection: Connection) -> Result<()> {
        let folder = config::try_config_dir()?;
        let sign_in = folder.join("credentials.json");
        let signed_in = || std::fs::metadata(&sign_in).and_then(|file| file.modified()).ok();
        let mut last_sign_in = signed_in();
        let mut devices =
            Devices { known: (self.known)(), placement: Placement::load(Some(folder.join("sides.json"))) };
        let mut sharing: Option<Sharing> = None;
        let mut error = String::new();

        let (show, view) = watch::channel(devices.view(None, ""));
        let (requests, mut asked) = mpsc::channel(16);
        connection.object_server().at(PATH, Interface { view, requests }).await?;
        connection
            .request_name_with_flags(NAME, RequestNameFlags::DO_NOT_QUEUE)
            .await
            .context("another galaxy-control service is running")?;
        info!("waiting on D-Bus as {NAME}");

        let mut refresh = tokio::time::interval(REFRESH);
        let mut terminate = signal(SignalKind::terminate())?;
        let result = loop {
            self.show(&connection, &show, devices.view(sharing.as_ref(), &error)).await?;
            tokio::select! {
                Some(request) = asked.recv() => match request {
                    Request::Start(mode, answer) => {
                        if sharing.as_ref().is_some_and(|sharing| sharing.mode == mode) {
                            let _ = answer.send(Ok(()));
                            continue;
                        }
                        if let Some(old) = sharing.take() {
                            old.stop().await;
                        }
                        error.clear();
                        let options = config::load().share_options;
                        let started = Sharing::start(&self.program, &self.adapter, &options, mode);
                        let _ = answer.send(started.map(|new| sharing = Some(new)));
                    }
                    Request::Stop(answer) => {
                        if let Some(old) = sharing.take() {
                            old.stop().await;
                        }
                        error.clear();
                        // Shown first, so that who asked sees it stopped.
                        self.show(&connection, &show, devices.view(None, "")).await?;
                        let _ = answer.send(Ok(()));
                    }
                    Request::Send(command, answer) => {
                        let result = match &mut sharing {
                            Some(sharing) => sharing.send(&command).await,
                            None => Err(anyhow!("sharing is not running")),
                        };
                        let _ = answer.send(result);
                    }
                    Request::Place(name, side, answer) => {
                        let known = devices.list(sharing.as_ref().and_then(|s| s.status.as_ref()));
                        let result = if known.iter().any(|(device, ..)| *device == name) {
                            // Running sharing notices the changed file.
                            devices.placement.refresh();
                            devices.placement.put(&name, side);
                            Ok(())
                        } else {
                            Err(anyhow!("no device called {name:?}"))
                        };
                        let _ = answer.send(result);
                    }
                },
                line = next_line(&mut sharing) => match (line, &mut sharing) {
                    (Some(line), Some(sharing)) => match serde_json::from_str(&line) {
                        Ok(Report::Status(status)) => sharing.status = Some(status),
                        Ok(Report::Failed(reason)) => sharing.error = Some(reason),
                        // Sign-in and the hotspot also print for people.
                        Err(_) => info!("{line}"),
                    },
                    _ => {
                        if let Some(old) = sharing.take() {
                            error = old.ended().await;
                            info!("sharing ended: {}", if error.is_empty() { "nothing went wrong" } else { &error });
                        }
                    }
                },
                _ = refresh.tick() => {
                    devices.placement.refresh();
                    let now = signed_in();
                    if now != last_sign_in {
                        last_sign_in = now;
                        devices.known = (self.known)();
                    }
                }
                // The desktop session is over.
                () = connection.closed() => break Ok(()),
                _ = tokio::signal::ctrl_c() => break Ok(()),
                _ = terminate.recv() => break Ok(()),
            }
        };
        if let Some(old) = sharing.take() {
            old.stop().await;
        }
        result
    }

    /// Updates the properties and tells who watches them.
    async fn show(&self, connection: &Connection, show: &watch::Sender<View>, new: View) -> Result<()> {
        let old = show.borrow().clone();
        if old == new {
            return Ok(());
        }
        show.send_replace(new.clone());
        let interface = connection.object_server().interface::<_, Interface>(PATH).await?;
        let to = interface.signal_emitter();
        let interface = interface.get().await;
        if old.state != new.state {
            interface.state_changed(to).await?;
        }
        if old.mode != new.mode {
            interface.mode_changed(to).await?;
        }
        if old.error != new.error {
            interface.last_error_changed(to).await?;
        }
        if old.keys_only != new.keys_only {
            interface.keys_only_changed(to).await?;
        }
        if old.current != new.current {
            interface.current_device_changed(to).await?;
        }
        if old.devices != new.devices {
            interface.devices_changed(to).await?;
        }
        Ok(())
    }
}
