# galaxy-control

Use this PC's keyboard and mouse on a Galaxy phone or tablet.

This is an unofficial project. It is not made, endorsed or supported by Samsung.
Samsung and Galaxy are trademarks of Samsung Electronics.

- `galaxy-control bluetooth` makes the PC an ordinary Bluetooth keyboard and
  mouse, and moves to the network by itself when it can. Start here.
- `galaxy-control run` only uses Samsung's Multi control, described further down.

## Install on Arch Linux

```sh
git clone -b background-service https://github.com/BlackOutedMind/galaxy-control
cd galaxy-control/packaging/arch
makepkg -si
```

## Bluetooth, then the network

The PC needs Bluetooth. Run this once, or the pointer stutters. It asks phones
for a faster link in `/etc/bluetooth/main.conf`, keeps a copy of the old file and
restarts Bluetooth. The NixOS module does the same.

```sh
sudo galaxy-control setup
```

Pair once per device:

```sh
galaxy-control bluetooth --pair
```

On the phone, open Settings, Connections, Bluetooth and choose this PC. Compare
the codes, type `y` in the terminal and accept on the phone. If the phone
already knew this PC, remove it there first. Afterwards, leave out `--pair`:

```sh
galaxy-control bluetooth
```

The first time, your desktop asks whether galaxy-control may capture input.
Accept it. Then push the pointer against the left or right edge of the screen and
keep pushing: it moves to a nearby device, which from then on is on that side.

- **Come back:** push the pointer back towards the PC. Over Bluetooth the phone
  does not say where its pointer is, so galaxy-control follows it by the movement
  it sends. The edges then rest for a moment. **Left
  Ctrl + Left Alt + Space** always comes back at once.
- **Wrong device:** press **Left Ctrl + Left Alt + N** while you are on it. The
  two devices swap sides.
- **Moved a device:** while you are on it, press **Left Ctrl + Left Alt + an arrow
  key** towards the side it is on now, seen from the PC.

- **Pointer too fast or slow:** add `--pointer-speed 0.7` or
  another number; 1 is like on the PC.
- **Scrolling too fast or slow:** add `--scroll-speed 0.5` or another number. It
  counts for two fingers on the touchpad. Devices only take whole wheel steps, so
  scrolling is less smooth than with a finger on the screen.

### Touchpad gestures

While you are on a device:

| Fingers | Does |
| --- | --- |
| Two, left to right | Back |
| Two, right to left | Split screen |
| Two, down from the left side of the touchpad | Notifications |
| Two, down from the right side of the touchpad | Quick panel |
| Three, up | Home |

Sides are about the outer centimetre of the touchpad. The gestures that start there
and the one with three fingers need your user to be in the `input` group, because
GNOME does not pass them on. GNOME's own overview may show up on this PC for a
moment with three fingers. Two fingers no longer scroll sideways on devices.

### Arranging devices

```sh
galaxy-control arrange "Tab S10=left" "Fold7=right"
galaxy-control arrange "Tab S10" "Fold7"     # sides decided by the first push
galaxy-control arrange                       # asks
```

The order is the priority: the first push against an edge without a device goes
to the first one that is connected. Without an order, tablets come before phones.
Part of a name is enough. A running galaxy-control follows at once, and tells
devices on the network where they are next to the PC.

### Moving to the network

This needs `galaxy-control login` and Multi control on the device. Everything
starts over Bluetooth. Meanwhile the PC opens Samsung's Multi control to the
device, and uses it from the next time you go there. Bluetooth takes over again
if that connection breaks.

- **Same network:** nothing else happens.
- **Different networks, or none:** the PC opens a hotspot and tells the phone to
  join. If it does not, a code appears that you scan with the phone's camera. The
  PC's own Wi-Fi pauses while the hotspot is open, and comes back afterwards. If
  the phone has not joined after two minutes, the hotspot closes and stays off
  until you start galaxy-control again.

The hotspot needs NetworkManager and `dnsmasq`. `--no-hotspot` never opens one,
and `--bluetooth-only` stays on Bluetooth.

### Requirements

This works with a mouse or touchpad and needs a desktop with the InputCapture portal,
such as GNOME. Close other programs that use the screen edges, such as a Deskflow
server, while it runs. Where the portal is missing, or with `--keys-only`, Left
Ctrl + Left Alt + Space goes to each device in turn and back to the PC. That way
needs the `input` group and leaves touchpads alone.

A device that comes back into range is ready after about six seconds. Preparing
it interrupts the other devices for a moment, so it waits until you are back on
the PC. There is no clipboard sharing.

Bluetooth mode works with real Galaxy devices. The hotspot was only tested between
emulated Bluetooth and Wi-Fi adapters, with a simulated phone
(`examples/simulated_phone.rs`).

`cargo build --release --features portable --target x86_64-unknown-linux-musl`
makes a single file that runs on any distribution. It needs a musl C compiler.

# Samsung Multi control

Use this PC's keyboard and mouse on a Galaxy phone or tablet, through Samsung's
own Multi control. Nothing is installed on the phone.

**Status:** early, but in use from a GNOME laptop with a Galaxy Z Fold7 and a Galaxy
Tab S10 FE. Other devices are untested, and a Samsung update can break it. Most of
what it knows about the messages comes from two open-source projects, listed in
`THIRD_PARTY.md`.

## Before you start

- Signing in registers this PC on your Samsung account as if it were a Windows
  PC. Samsung does not support this.
- The sign-in is stored encrypted in `~/.config/galaxy-control`, next to its
  key. Anyone who can read that folder can use it, so keep it private.
- Reading keyboards needs the `input` group. Every program you run can then read
  them too, including what you type into other apps.

## Install on NixOS

Add the input and the module to your system flake:

```nix
inputs.galaxy-control.url = "github:BlackOutedMind/galaxy-control";
```

```nix
imports = [ inputs.galaxy-control.nixosModules.default ];
programs.galaxy-control = {
  enable = true;
  users = [ "your-user-name" ];
};
```

Rebuild, then sign out and in again so that the group applies. The module opens
TCP ports 47801 and 47802, which the phone uses to connect back.

## Try it without changing your system

These last until you restart. The first lets your user read keyboards and mice,
the second opens the ports.

```sh
sudo setfacl -m u:$(id -u):rw /dev/input/event*
sudo nixos-firewall-tool open tcp 47801
sudo nixos-firewall-tool open tcp 47802
nix run github:BlackOutedMind/galaxy-control -- login
nix run github:BlackOutedMind/galaxy-control -- run
```

## Use

On the phone or tablet, turn on Multi control (Settings, Connected devices) and
Bluetooth.

```sh
galaxy-control login                       # once, opens the browser
galaxy-control devices                     # names on your account
galaxy-control run                         # every phone and tablet it finds
galaxy-control run --device "Fold7"        # only this one
```

When it says that a device is ready, push the pointer past an edge of the screen.
Edges, `arrange` and the key combinations work as described above. Several
devices can be connected at once. Move the pointer off the edge of the device that
faces the PC to come back.

There is no file drag and drop or clipboard sharing.

## Control it from another program

`galaxy-control service` waits in the background, so that a desktop's menu can start
and stop sharing. It is `io.github.BlackOutedMind.GalaxyControl` on the session
bus, at `/io/github/BlackOutedMind/GalaxyControl`. With the NixOS module or the Arch
package, D-Bus starts it when something calls it. Elsewhere, run it yourself, or replace `@bin@` in
`data/io.github.BlackOutedMind.GalaxyControl.service` and copy the file to
`~/.local/share/dbus-1/services`.

```sh
name=io.github.BlackOutedMind.GalaxyControl
path=/io/github/BlackOutedMind/GalaxyControl
gdbus call --session -d $name -o $path -m $name.Start bluetooth
gdbus introspect --session -d $name -o $path --only-properties
gdbus call --session -d $name -o $path -m $name.Stop
```

| Method | Does |
| --- | --- |
| `Start(mode)` | Shares like `bluetooth`, or like `run` when the mode is `network` |
| `Stop()` | Stops, and returns once this PC has its input back |
| `SwitchTo(name)` | Uses a device |
| `SwitchToPc()` | Comes back |
| `Place(name, side)` | Puts a device `left`, `right`, `above` or `below` |

The properties `State`, `Mode`, `LastError`, `KeysOnly`, `CurrentDevice` and `Devices`
announce their changes. Each device has a name, a side and a connection.

- `SwitchTo` cannot leave this PC while the screen edges are in use, because the desktop
  only hands over input there. It works with `--keys-only`.
- Options come from `~/.config/galaxy-control/config.toml`, such as
  `share_options = ["--pointer-speed", "0.7"]`. They are read at each start.
- The service never opens a hotspot, since nobody would see the code to scan.
- Pairing a new device and signing in still happen in a terminal. Do not share from a
  terminal and the service at the same time.

## If it does not work

`galaxy-control check` listens for half a minute and tells which step fails. It
prints the names of your devices, but no addresses.

Run it with more detail:

```sh
RUST_LOG=galaxy_control=debug galaxy-control run
```

The log names your devices, your home folder and your network interface. Read it
before you post it anywhere, and never post anything from `~/.config/galaxy-control`.

While a device is in use, a line starting with `mouse:` appears once a second. If
it counts no movements while you move the mouse, the desktop hands over nothing. If
movements are sent but the pointer stands still, see whether `network:` lines say
that the device answers. If only the mouse stops, try `--reliable-mouse`. If
scrolling does nothing over the network, try `--wheel-step 120`.

- *Bluetooth is off and could not be turned on*: run `rfkill unblock bluetooth`.
- *no sign of it over Bluetooth*: Bluetooth or Multi control is off on the device,
  it is asleep or out of range.
- *different networks*: `run` opens a hotspot too. Otherwise put both on the same
  Wi-Fi, or choose the right `--interface`. VPNs can take over the default network.
- *no permission to read /dev/input*: you have not signed in again since joining
  the `input` group.

## Develop

`cargo test` runs everything, including a simulated phone. It needs `pkg-config`,
the D-Bus headers and `dbus-daemon`.
