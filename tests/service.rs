//! Drives the background service over a private D-Bus, with a script in place
//! of the process that shares.

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use galaxy_control::service::{NAME, PATH, Service};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use zbus::{Connection, connection};

/// Reports that a phone is ready, follows commands, and ends when its input does.
const SHARING: &str = r#"#!/bin/sh
echo "$@" > "$(dirname "$0")/arguments"
status() { echo "{\"status\":{\"keys_only\":KEYS,\"ready\":[{\"name\":\"Fold7\",\"network\":false}],\"current\":$1}}"; }
echo 'something for people'
status null
while read -r line; do
  case "$line" in
    '{"switch_to":"Fold7"}') status '"Fold7"' ;;
    '"switch_to_pc"') status null ;;
    *) exit 3 ;;
  esac
done
touch "$(dirname "$0")/cleaned-up"
"#;

#[zbus::proxy(interface = "io.github.BlackOutedMind.GalaxyControl")]
trait Galaxy {
    fn start(&self, mode: &str) -> zbus::Result<()>;
    fn stop(&self) -> zbus::Result<()>;
    fn switch_to(&self, device: &str) -> zbus::Result<()>;
    fn switch_to_pc(&self) -> zbus::Result<()>;
    fn place(&self, device: &str, side: &str) -> zbus::Result<()>;
    #[zbus(property)]
    fn state(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn last_error(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn keys_only(&self) -> zbus::Result<bool>;
    #[zbus(property)]
    fn current_device(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn devices(&self) -> zbus::Result<Vec<(String, String, String)>>;
}

struct Setup {
    folder: PathBuf,
    proxy: GalaxyProxy<'static>,
    address: String,
    service: JoinHandle<anyhow::Result<()>>,
    bus: Child,
}

async fn connect(address: &str) -> Connection {
    connection::Builder::address(address).build().await.unwrap()
}

fn service(folder: &std::path::Path) -> Service {
    Service {
        program: folder.join("sharing"),
        adapter: "hci7".into(),
        known: || vec!["Fold7".into(), "Tab S10".into()],
    }
}

impl Setup {
    /// All tests share the environment, so they also share one folder for settings.
    async fn new(name: &str, script: &str) -> Self {
        let base = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("service-{}", std::process::id()));
        let folder = base.join(name);
        std::fs::create_dir_all(&folder).unwrap();
        let program = folder.join("sharing");
        std::fs::write(&program, script).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = folder.join("bus.conf");
        let rules = r#"<busconfig><type>session</type><listen>unix:tmpdir=/tmp</listen><policy context="default">
            <allow send_destination="*" eavesdrop="true"/><allow eavesdrop="true"/><allow own="*"/></policy></busconfig>"#;
        std::fs::write(&config, rules).unwrap();
        let mut bus = Command::new("dbus-daemon")
            .arg(format!("--config-file={}", config.display()))
            .args(["--nofork", "--print-address"])
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("dbus-daemon is needed for this test");
        let address = BufReader::new(bus.stdout.take().unwrap()).lines().next_line().await.unwrap().unwrap();
        let service = tokio::spawn(service(&folder).run(connect(&address).await));
        let proxy = GalaxyProxy::builder(&connect(&address).await)
            .destination(NAME)
            .path(PATH)
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
            .unwrap();
        let setup = Self { folder, proxy, address, service, bus };
        setup.until("the service", async || setup.proxy.state().await.is_ok()).await;
        setup
    }

    async fn until(&self, what: &str, done: impl AsyncFn() -> bool) {
        let wait = async {
            while !done().await {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        timeout(Duration::from_secs(8), wait).await.unwrap_or_else(|_| panic!("waited too long for {what}"));
    }

    async fn running(&self) {
        self.until("sharing", async || self.proxy.state().await.unwrap() == "running").await;
    }
}

fn row(name: &str, side: &str, connection: &str) -> (String, String, String) {
    (name.into(), side.into(), connection.into())
}

/// One test, because the settings folder is set for the whole process.
#[tokio::test]
async fn starts_follows_and_stops_sharing() {
    let settings = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("settings-{}", std::process::id()));
    std::fs::create_dir_all(&settings).unwrap();
    std::fs::write(settings.join("config.toml"), "share_options = [\"--pointer-speed\", \"0.7\"]").unwrap();
    // SAFETY: the test runs on one thread and nothing else reads the environment yet.
    unsafe { std::env::set_var("GALAXY_CONTROL_CONFIG_DIR", &settings) };

    let setup = Setup::new("keys", &SHARING.replace("KEYS", "true")).await;
    let proxy = &setup.proxy;
    assert_eq!(proxy.state().await.unwrap(), "stopped");
    assert_eq!(proxy.devices().await.unwrap(), [row("Tab S10", "", ""), row("Fold7", "", "")]);
    assert!(proxy.switch_to("Fold7").await.is_err());
    assert!(proxy.start("carrier pigeon").await.is_err());

    proxy.start("").await.unwrap();
    setup.running().await;
    let arguments = std::fs::read_to_string(setup.folder.join("arguments")).unwrap();
    assert_eq!(arguments.trim(), "--adapter hci7 bluetooth --remote --pointer-speed 0.7");
    assert!(proxy.keys_only().await.unwrap());
    proxy.start("bluetooth").await.unwrap();
    assert!(!setup.folder.join("cleaned-up").exists(), "starting twice must not interrupt");

    proxy.switch_to("Fold7").await.unwrap();
    setup.until("the phone", async || proxy.current_device().await.unwrap() == "Fold7").await;
    proxy.switch_to_pc().await.unwrap();
    setup.until("this PC", async || proxy.current_device().await.unwrap().is_empty()).await;
    assert!(proxy.switch_to("Tab S10").await.is_err(), "it is not ready");

    proxy.place("Fold7", "left").await.unwrap();
    assert!(proxy.place("Fold7", "inside").await.is_err());
    assert!(proxy.place("Toaster", "left").await.is_err());
    let placed = [row("Tab S10", "", ""), row("Fold7", "left", "bluetooth")];
    setup.until("the side", async || proxy.devices().await.unwrap() == placed).await;

    proxy.stop().await.unwrap();
    assert_eq!(proxy.state().await.unwrap(), "stopped");
    assert!(setup.folder.join("cleaned-up").exists(), "sharing was not left time to clean up");
    assert_eq!(proxy.last_error().await.unwrap(), "");

    // Only one service can own the name.
    let second = service(&setup.folder).run(connect(&setup.address).await);
    assert!(timeout(Duration::from_secs(5), second).await.expect("must give up").is_err());

    // With screen edges, the desktop does not let anyone switch from this PC.
    let edges = Setup::new("edges", &SHARING.replace("KEYS", "false")).await;
    edges.proxy.start("network").await.unwrap();
    edges.running().await;
    let refused = edges.proxy.switch_to("Fold7").await.unwrap_err().to_string();
    assert!(refused.contains("edge"), "{refused}");

    // When sharing fails by itself, the reason is kept.
    let failing = Setup::new("failing", "#!/bin/sh\necho '{\"failed\":\"no Bluetooth\"}'\nexit 1\n").await;
    failing.proxy.start("").await.unwrap();
    failing.until("the reason", async || failing.proxy.last_error().await.unwrap() == "no Bluetooth").await;
    assert_eq!(failing.proxy.state().await.unwrap(), "stopped");

    // It does not outlive the desktop session, and neither does sharing.
    let mut edges = edges;
    edges.bus.kill().await.unwrap();
    let ended = timeout(Duration::from_secs(5), &mut edges.service).await.expect("must end").unwrap();
    assert!(ended.is_ok(), "{ended:?}");
    assert!(edges.folder.join("cleaned-up").exists());
}
