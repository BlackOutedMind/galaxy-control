//! Reports in the debug log how the mouse is doing, once a second while a device
//! is in use, to tell where movement gets lost.

use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use tokio::process::Command;
use tokio::task::JoinSet;
use tracing::{Level, debug, enabled};

use crate::input::Kind;

/// What happened to movement since the last report.
#[derive(Default)]
pub struct Trace {
    /// Movements that the desktop handed over.
    received: u32,
    /// Movements that were sent to the device.
    sent: u32,
    /// How many of those went by TCP instead of UDP.
    reliable: u32,
    /// How far those moved, before and after `speed` changed them.
    distance: (f32, f32),
    /// Wheel steps, 120 each.
    scrolled: i32,
    /// Keys and buttons.
    other: u32,
    /// The longest that sending took.
    slowest: Duration,
    /// Asks the device for a sign of life. Stops when dropped.
    ping: JoinSet<()>,
}

impl Trace {
    /// Starts anew for a device, which `network` can reach at an address.
    pub fn start(&mut self, network: Option<(Ipv4Addr, String)>) {
        *self = Self::default();
        if let Some((address, interface)) = network
            && enabled!(Level::DEBUG)
        {
            self.ping.spawn(ping(address, interface));
        }
    }

    pub fn stop(&mut self) {
        *self = Self::default();
    }

    pub fn received(&mut self, kind: Kind) {
        match kind {
            Kind::Move(..) => self.received += 1,
            Kind::Wheel(x, y) => self.scrolled += x.abs() + y.abs(),
            _ => self.other += 1,
        }
    }

    pub fn moved(&mut self, from: (i32, i32), to: (i32, i32)) {
        let length = |(x, y): (i32, i32)| (x as f32).hypot(y as f32);
        self.distance.0 += length(from);
        self.distance.1 += length(to);
    }

    pub fn sent(&mut self, since: Instant, reliable: bool) {
        self.sent += 1;
        self.reliable += u32::from(reliable);
        self.slowest = self.slowest.max(since.elapsed());
    }

    pub fn report(&mut self) {
        let (received, sent, other, slowest) = (self.received, self.sent, self.other, self.slowest.as_millis());
        let (from, to) = self.distance;
        debug!(
            "mouse: {received} movements from the desktop, {sent} sent ({} by TCP), slowest {slowest} ms; \
             distance {from:.0}, sent as {to:.0}; {} wheel steps, {other} other inputs",
            self.reliable,
            self.scrolled as f32 / 120.0
        );
        (self.distance, self.scrolled) = ((0.0, 0.0), 0);
        (self.received, self.sent, self.reliable, self.other, self.slowest) = (0, 0, 0, 0, Duration::ZERO);
    }
}

/// Uses the same way out as the movement, which need not be what the system would choose.
async fn ping(address: Ipv4Addr, interface: String) {
    let mut pace = tokio::time::interval(Duration::from_secs(1));
    loop {
        pace.tick().await;
        let mut command = Command::new("ping");
        command.args(["-n", "-c", "1", "-W", "1", "-I", &interface]).arg(address.to_string()).kill_on_drop(true);
        let Ok(output) = command.output().await else {
            return debug!("network: `ping` is missing, so the connection is not checked");
        };
        let text = String::from_utf8_lossy(&output.stdout);
        match text.split_once("time=").and_then(|(_, rest)| rest.split_whitespace().next()) {
            Some(time) => debug!("network: the device answered after {time} ms"),
            None if text.contains("Unreachable") => debug!("network: the device cannot be found on {interface}"),
            None => debug!("network: the device did not answer on {interface}"),
        }
    }
}
