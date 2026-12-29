use std::collections::BTreeMap;
use std::io::Write;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use bluer::Address;
use clap::{Args, Parser, Subcommand, ValueEnum};
use futures::FutureExt;

use galaxy_control::auth::{Credentials, DeviceInfo, browser};
use galaxy_control::connect::{self, Connector, Settings};
use galaxy_control::control::Side;
use galaxy_control::edges::Edges;
use galaxy_control::input::{self, Held, Hotkey};
use galaxy_control::keyboard::{Capture, Controls, Network, Offer};
use galaxy_control::placement::Placement;
use galaxy_control::remote::{Remote, Report, report};
use galaxy_control::{check, config, interval, keyboard, login, service};
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Bluetooth adapter
    #[arg(long, global = true, default_value = "hci0")]
    adapter: String,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Sign in to your Samsung account in the browser
    Login,
    /// List the devices on your Samsung account
    Devices,
    /// Set which device comes first and which side each is on, also while sharing
    Arrange(ArrangeArgs),
    /// Share the keyboard and mouse only over the network, through Samsung Multi control
    Run(RunArgs),
    /// Share the keyboard and mouse over Bluetooth, and over the network when it can
    #[command(alias = "keyboard")]
    Bluetooth(BluetoothArgs),
    /// Wait in the background until another program starts sharing over D-Bus
    Service,
    /// Make the pointer smoother in Bluetooth mode; run once with sudo
    Setup,
    /// Find out what stops devices from connecting; takes half a minute
    Check(NetworkArgs),
    /// Used by the browser to finish signing in
    #[command(hide = true)]
    AuthCallback { url: String },
}

#[derive(Args)]
struct BluetoothArgs {
    /// Let a new phone or tablet pair while this runs
    #[arg(long)]
    pair: bool,
    /// Stay on Bluetooth, even when the network could be used
    #[arg(long)]
    bluetooth_only: bool,
    #[command(flatten)]
    share: ShareArgs,
}

#[derive(Args)]
struct RunArgs {
    /// Use only this phone or tablet; its name or part of it, as shown by `devices`
    #[arg(long)]
    device: Option<String>,
    #[command(flatten)]
    share: ShareArgs,
}

#[derive(Args)]
struct ArrangeArgs {
    /// Devices, the most important one first, such as "Tab=left" "Fold7=right"; asks when left out
    #[arg(value_name = "NAME[=SIDE]", value_parser = parse_entry)]
    devices: Vec<(String, Option<Side>)>,
}

#[derive(Args)]
struct ShareArgs {
    /// Switch only with the keys, not at the edges of the screen
    #[arg(long)]
    keys_only: bool,
    /// Where a device is, such as "Z Fold7=right"; see also `arrange`
    #[arg(long, value_name = "NAME=SIDE", value_parser = parse_place)]
    place: Vec<(String, Side)>,
    /// Keys that come back to this PC; with --keys-only they also go to each device in turn
    #[arg(long, default_value = "leftctrl+leftalt+space")]
    toggle: Hotkey,
    /// Keys that go to the other device when an edge led to the wrong one
    #[arg(long, default_value = "leftctrl+leftalt+n")]
    next: Hotkey,
    /// How fast the pointer moves on devices, such as 0.7 or 1.5
    #[arg(long, default_value_t = 1.0, value_parser = parse_speed)]
    pointer_speed: f32,
    /// How far two fingers on the touchpad scroll on devices, such as 0.5 or 2
    #[arg(long, default_value_t = 1.0, value_parser = parse_speed)]
    scroll_speed: f32,
    /// What one wheel step is sent as over the network; try 120 if scrolling does nothing
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(i32).range(1..=120))]
    wheel_step: i32,
    /// Size of this PC's screen
    #[arg(long, default_value = "1920x1080", value_parser = parse_screen)]
    screen: (u32, u32),
    /// Used by the service: report and take commands as JSON
    #[arg(long, hide = true)]
    remote: bool,
    #[command(flatten)]
    network: NetworkArgs,
}

#[derive(Args)]
struct NetworkArgs {
    /// Do not open a hotspot when the device is on another network
    #[arg(long)]
    no_hotspot: bool,
    /// Send mouse movement over TCP, if the mouse stops while the keyboard still works
    #[arg(long)]
    reliable_mouse: bool,
    /// Network interface to use; the default is the one with internet access
    #[arg(long)]
    interface: Option<String>,
    /// TCP port the phone may connect to for Multi Control
    #[arg(long, default_value_t = 47801)]
    feature_port: u16,
    /// TCP port the phone may connect to for commands
    #[arg(long, default_value_t = 47802)]
    command_port: u16,
}

impl NetworkArgs {
    fn connector(&self, adapter: &str, only: bool) -> Connector {
        Connector::new(Settings {
            adapter: adapter.to_string(),
            interface: self.interface.clone(),
            feature_port: self.feature_port,
            command_port: self.command_port,
            only,
            hotspot: !self.no_hotspot,
            reliable: self.reliable_mouse,
        })
    }
}

fn parse_place(text: &str) -> Result<(String, Side)> {
    let (name, side) = text.rsplit_once('=').context("write it as \"Z Fold7=right\"")?;
    let side = Side::from_str(side.trim(), true).map_err(|_| anyhow!("use left, right, above or below"))?;
    Ok((name.trim().to_string(), side))
}

fn parse_entry(text: &str) -> Result<(String, Option<Side>)> {
    if !text.contains('=') {
        return Ok((text.trim().to_string(), None));
    }
    parse_place(text).map(|(name, side)| (name, Some(side)))
}

fn parse_speed(text: &str) -> Result<f32> {
    let speed: f32 = text.parse()?;
    if !(0.1..=5.0).contains(&speed) {
        bail!("use a number from 0.1 to 5");
    }
    Ok(speed)
}

fn parse_screen(text: &str) -> Result<(u32, u32)> {
    let (width, height) = text.split_once('x').context("write the size as 1920x1080")?;
    let (width, height) = (width.parse()?, height.parse()?);
    if width == 0 || height == 0 || width > 100_000 || height > 100_000 {
        bail!("that is not a screen size");
    }
    Ok((width, height))
}

#[tokio::main]
async fn main() -> Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| "galaxy_control=info".into());
    tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr).with_target(false).init();
    let cli = Cli::parse();
    if !matches!(cli.command, Command::AuthCallback { .. }) {
        info!("galaxy-control {}", env!("CARGO_PKG_VERSION"));
    }
    let remote = match &cli.command {
        Command::Run(args) => args.share.remote,
        Command::Bluetooth(args) => args.share.remote,
        _ => false,
    };
    let result = execute(cli).await;
    if remote && let Err(error) = &result {
        report(&Report::Failed(format!("{error:#}")));
    }
    result
}

async fn execute(cli: Cli) -> Result<()> {
    match cli.command {
        Command::Login => {
            let credentials = login::login(&cli.adapter, true).await?;
            println!("Signed in. Devices on this account:");
            print_devices(&credentials);
            Ok(())
        }
        Command::Devices => {
            print_devices(&stored()?);
            Ok(())
        }
        Command::Service => {
            let service = service::Service { program: std::env::current_exe()?, adapter: cli.adapter, known: account };
            service.run(zbus::Connection::session().await?).await
        }
        Command::Setup => interval::setup(),
        Command::Check(args) => check::run(&cli.adapter, args.interface.as_deref(), &stored()?).await,
        Command::AuthCallback { url } => Ok(browser::send_callback(&url).await?),
        Command::Arrange(args) => arrange(args),
        Command::Run(args) => {
            let credentials = stored()?;
            let mut devices = capable(&credentials);
            if let Some(name) = &args.device {
                devices = vec![pick(&credentials.devices, name)?];
            }
            if devices.is_empty() {
                bail!("no phone or tablet on this account; see `galaxy-control devices`");
            }
            share(&cli.adapter, args.share, names(&devices), None, true).await
        }
        Command::Bluetooth(args) => {
            if !interval::is_fast() {
                warn!("the pointer may stutter; run `sudo galaxy-control setup` once to make it smoother");
            }
            // Works without a Samsung account too.
            let names = Credentials::load().ok().flatten().map(|c| names(&capable(&c))).unwrap_or_default();
            let offer = Offer { adapter: &cli.adapter, pairing: args.pair };
            share(&cli.adapter, args.share, names, Some(offer), !args.bluetooth_only).await
        }
    }
}

/// Names of the devices on the account that sharing can use.
fn account() -> Vec<String> {
    Credentials::load().ok().flatten().map(|c| names(&capable(&c)).into_values().collect()).unwrap_or_default()
}

fn stored() -> Result<Credentials> {
    Credentials::load()?.context("not signed in yet; run `galaxy-control login`")
}

fn print_devices(credentials: &Credentials) {
    for device in &credentials.devices {
        println!("  {}", listed(device));
    }
}

fn listed(device: &DeviceInfo) -> String {
    format!("{} ({})", device.device_name, device.device_model)
}

fn pick<'a>(devices: &'a [DeviceInfo], name: &str) -> Result<&'a DeviceInfo> {
    let wanted = name.to_lowercase();
    let same = |name: &str| name.to_lowercase() == wanted;
    let exact: Vec<_> = devices.iter().filter(|d| same(&d.device_name) || same(&listed(d))).collect();
    let found = if exact.is_empty() {
        devices.iter().filter(|d| d.device_name.to_lowercase().contains(&wanted)).collect()
    } else {
        exact
    };
    match found[..] {
        [device] => Ok(device),
        [] => bail!("no device called {name:?} on this account; see `galaxy-control devices`"),
        _ => bail!("{name:?} matches more than one device; use its full name"),
    }
}

fn capable(credentials: &Credentials) -> Vec<&DeviceInfo> {
    credentials.devices.iter().filter(|d| connect::capable(d)).collect()
}

fn names(devices: &[&DeviceInfo]) -> BTreeMap<Address, String> {
    let address = |d: &DeviceInfo| connect::address_bytes(&d.bt_address).ok().map(Address::new);
    devices.iter().filter_map(|d| Some((address(d)?, d.device_name.clone()))).collect()
}

/// The device whose name contains `name`, or `name` itself if none is known.
fn full_name(known: &[String], name: &str) -> Result<String> {
    let wanted = name.to_lowercase();
    if let Some(same) = known.iter().find(|k| k.to_lowercase() == wanted) {
        return Ok(same.clone());
    }
    let found: Vec<_> = known.iter().filter(|k| k.to_lowercase().contains(&wanted)).collect();
    match found[..] {
        [one] => Ok(one.clone()),
        [] if known.is_empty() => Ok(name.to_string()),
        [] => bail!("no device called {name:?}; known are: {}", known.join(", ")),
        _ => bail!("{name:?} matches more than one device; use its full name"),
    }
}

fn placement() -> Placement {
    Placement::load(config::try_config_dir().ok().map(|folder| folder.join("sides.json")))
}

fn arrange(args: ArrangeArgs) -> Result<()> {
    let mut placement = placement();
    let mut known = account();
    known.extend(placement.names().filter(|name| !known.contains(name)).collect::<Vec<_>>());
    known.sort_by_key(|name| placement.rank(name));
    let devices = if args.devices.is_empty() {
        ask_arrangement(&known, &placement)?
    } else {
        args.devices.iter().map(|(name, side)| Ok((full_name(&known, name)?, *side))).collect::<Result<_>>()?
    };
    placement.arrange(&devices);
    for (index, (name, _)) in devices.iter().enumerate() {
        let side = placement.side(name).map_or("decided by the first push".to_string(), |side| format!("{side:?}"));
        println!("{}. {name}: {}", index + 1, side.to_lowercase());
    }
    println!("Saved. A running galaxy-control follows at once.");
    Ok(())
}

fn ask_arrangement(known: &[String], placement: &Placement) -> Result<Vec<(String, Option<Side>)>> {
    if known.is_empty() {
        bail!("no devices known yet; sign in, or name them, such as `arrange \"Tab=left\"`");
    }
    let ask = |question: String| -> Result<String> {
        print!("{question} ");
        std::io::stdout().flush()?;
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        Ok(line.trim().to_lowercase())
    };
    for (index, name) in known.iter().enumerate() {
        println!("{}. {name}", index + 1);
    }
    let answer = ask("Which do you use here, the most important first? Such as \"2 1\":".into())?;
    let mut chosen: Vec<&String> = Vec::new();
    for number in answer.split_whitespace() {
        let index: usize = number.parse().context("answer with the numbers from the list")?;
        let name = index.checked_sub(1).and_then(|i| known.get(i)).context("that number is not in the list")?;
        if !chosen.contains(&name) {
            chosen.push(name);
        }
    }
    if chosen.is_empty() {
        bail!("nothing changed");
    }
    let mut devices = Vec::new();
    for name in chosen {
        let now = placement.side(name).map(|s| format!("{s:?}").to_lowercase()).unwrap_or("first push".into());
        let answer = ask(format!("Where is {name}? left, right, above, below or auto [{now}]:"))?;
        let side = match answer.as_str() {
            "" => placement.side(name),
            "auto" => None,
            side => Some(Side::from_str(side, true).map_err(|_| anyhow!("use left, right, above, below or auto"))?),
        };
        devices.push((name.clone(), side));
    }
    Ok(devices)
}

/// How often to say that the desktop has not answered.
const PATIENCE: Duration = Duration::from_secs(8);

/// Prepares to watch the edges that lead to a device.
async fn open_edges() -> Option<Edges> {
    info!("if the desktop asks to allow input capture, accept it");
    let mut opening = std::pin::pin!(Edges::open());
    let opened = loop {
        match tokio::time::timeout(PATIENCE, &mut opening).await {
            Ok(opened) => break opened,
            Err(_) => warn!("still waiting for the desktop: allow input capture in its window, or use --keys-only"),
        }
    };
    match opened {
        Ok(edges) => Some(edges),
        Err(error) => {
            warn!("screen edges are not available ({error:#}); switch with the keys instead");
            None
        }
    }
}

/// Shares the keyboard and mouse. With an `offer`, devices also use them over Bluetooth.
async fn share(
    adapter: &str,
    args: ShareArgs,
    names: BTreeMap<Address, String>,
    offer: Option<Offer<'_>>,
    use_network: bool,
) -> Result<()> {
    let (tx, mut events) = mpsc::channel(1024);
    let mut placement = placement();
    let known: Vec<String> = names.values().cloned().collect();
    for (name, side) in &args.place {
        placement.put(&full_name(&known, name)?, *side);
    }
    let (remote, mut other_gone) = if args.remote { Remote::stdio() } else { (Remote::none(), oneshot::channel().1) };
    let edges = if args.keys_only {
        None
    } else {
        tokio::select! {
            edges = open_edges() => edges,
            // The service may be told to stop before the desktop is answered.
            _ = &mut other_gone, if args.remote => return Ok(()),
        }
    };
    let (capture, reader) = match edges {
        Some(edges) => {
            let (asks, asked) = mpsc::unbounded_channel();
            (Capture::Edges(asks), edges.run(tx, asked, args.scroll_speed).boxed_local())
        }
        None => {
            let (grab, grabbed) = watch::channel(false);
            (Capture::Devices(grab), input::watch(tx, grabbed).boxed_local())
        }
    };
    let arrow = |key: &str, side| anyhow::Ok((Held::new(format!("leftctrl+leftalt+{key}").parse()?), side));
    let sides = vec![
        arrow("left", Side::Left)?,
        arrow("right", Side::Right)?,
        arrow("up", Side::Above)?,
        arrow("down", Side::Below)?,
    ];
    let (toggle, next) = (Held::new(args.toggle), Held::new(args.next));
    let mut controls = Controls {
        capture,
        toggle,
        next,
        sides,
        placement,
        pointer_speed: args.pointer_speed,
        wheel_step: args.wheel_step,
        remote,
    };
    let mut network_args = args.network;
    // Nobody would see the code that a hotspot may need, while this PC is off its Wi-Fi.
    network_args.no_hotspot |= args.remote;
    let mut connector = network_args.connector(adapter, offer.is_none());
    let (wanted, wishes) = mpsc::unbounded_channel();
    let (ready, features) = mpsc::unbounded_channel();
    let network = Network { names, screen: args.screen, wanted, features };
    let only = offer.is_none();
    let upgrade = async {
        if !use_network {
            std::future::pending::<()>().await;
        }
        connect::upgrade(&mut connector, only, wishes, ready).await
    };
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let result = tokio::select! {
        result = reader => result,
        result = keyboard::run(offer, &mut events, &mut controls, network) => result,
        result = upgrade => result,
        _ = &mut other_gone, if args.remote => Ok(()),
        _ = tokio::signal::ctrl_c() => Ok(()),
        _ = terminate.recv() => Ok(()),
    };
    connector.close().await;
    result
}
