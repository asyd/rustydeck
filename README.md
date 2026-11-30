# rustydeck

A small Linux daemon for the **Streonor S10 Pro** stream deck (`1500:3007`, a clone
of the AJAZZ AKP05): 10 LCD keys, 4 dials and an 800×128 touch strip. A TOML file
gives each key and dial an image or icon and an action. rustydeck pushes the
images to the device, runs the actions, and reloads the file when it changes.

- **Actions**: shell commands, native key combos (X11 XTEST), and sequences of both.
- **Plugins** draw live content on their control:
  - `volume`: the default output, or one application as seen in the mixer;
  - `homeassistant`: entity state, services, light editing on the dials, and statistics;
  - `memory`: RAM usage;
  - `command`: the output of any shell command.
- **Icons**: all Material Design Icons are built in, and any SVG renders sharp at panel resolution.
- **Per-application keys**, switched on the focused window.
- A single binary that talks to `/dev/hidraw` directly, with no hidapi, OpenDeck or Electron.

![What the keypad shows with a sample configuration](docs/preview.png)

*Rendered with `rustydeck preview`: keys, the touch strip above the dials, and live
plugin values (Home Assistant energy cost, RAM, volume).*

```sh
cargo build --release
target/release/rustydeck probe                                # locate the device, print its firmware (read-only)
target/release/rustydeck check --config examples/config.toml  # validate a config
target/release/rustydeck --config examples/config.toml        # run (Ctrl-C clears the screens and exits)
RUST_LOG=debug target/release/rustydeck …                     # log every decoded input (trace = raw reports)
target/release/rustydeck preview -o preview.png               # render the config to a PNG, no device needed
```

The default config path is `~/.config/rustydeck/config.toml`. See
[`examples/config.toml`](examples/config.toml) for the format. The file is reloaded on save.

**Quit OpenDeck first.** Both programs would otherwise drive the same device.

### Running as a systemd user service

```sh
cargo install --path . --root ~/.local                 # -> ~/.local/bin/rustydeck
install -Dm644 contrib/rustydeck.service ~/.config/systemd/user/rustydeck.service
systemctl --user daemon-reload
systemctl --user enable --now rustydeck.service
journalctl --user -u rustydeck -f                      # logs
```

The unit is tied to `graphical-session.target`, because key combos need the X11
session's `DISPLAY` and `XAUTHORITY`. On SIGTERM, rustydeck clears the panels
before exiting. Editing the config needs no restart.

## Bindings and plugins

Each key or dial is bound to one of two things:

- **plain actions**: `on_press` / `on_release` for keys, `cw` / `ccw` / `press` for dials;
- **a plugin**, with `plugin = "name"` and `settings = { … }`.

Built-in plugins:

| Plugin   | Dial                                  | Key            |
|----------|---------------------------------------|----------------|
| `volume` | turn = volume ±`step`%, push = mute; level shown on the strip | press = mute; level shown on the key |
| `memory` | RAM in use (% and GB) with a gauge, every `interval` s; push = % / GB | same, press = % / GB |
| `command` | runs `command` every `interval` s and shows its first output line under `icon`; push = `press` command | same |
| `homeassistant` | shows an entity live; turn = brightness, volume, position, temperature… per domain, push = `press` service | same, without turn |

`volume` drives the default output by default. `target = "…"` picks another
device, such as the microphone. `app = "deezer"` drives one application's
volume as shown in the desktop mixer, with the app's icon taken from its
`.desktop` file. The display is live in both directions: a `pactl subscribe`
watcher redraws as soon as the volume changes anywhere, in the mixer or with
keyboard keys.

`memory` reads `/proc/meminfo` ("used" = total − available, like `free`).
`command` turns any CLI into a status key, e.g. a CI counter:
`command = "glab api --paginate 'projects/ID/pipelines?status=running&per_page=100' | jq -s 'add | length'"`.
A failing or timed-out command shows a red `?` and logs its stderr. The service
runs with a minimal `PATH`, so give tools in `~/bin` with an absolute path.

`homeassistant` follows a Home Assistant entity over the WebSocket API: the key
shows it live (icon coloured when on, grey when off, dimmed when unavailable),
a press calls a service (by default the one that fits the domain: toggle a light
or switch, play/pause a media player, turn on a scene…) and a dial sets the
domain's value (light brightness, player volume, cover position, fan speed,
climate target temperature, `number`/`input_number` value). All controls share
one connection, which reconnects by itself. The URL and a long-lived access
token are read from `~/.config/rustydeck/homeassistant.toml` (or `HASS_SERVER` /
`HASS_TOKEN`), so the main config can stay in a dotfiles repository:

```toml
# ~/.config/rustydeck/homeassistant.toml (chmod 600)
url = "http://homeassistant.local:8123"
token = "eyJ…"

# config.toml
[[dial]]
dial = 3
plugin = "homeassistant"
settings = { entity = "light.living_room", step = 10 }
```

Other settings: `press = "domain.service"` (or `"none"`) with `data = { … }`,
`label`, `icon`, `color`, and `attribute` to show an attribute instead of the
state. See `src/plugin/homeassistant/` for the details.

**Statistics.** `period` shows a long-term statistic instead of the state, like
the Lovelace `statistic` card. Home Assistant computes the value
(`recorder/statistic_during_period`), so the entity needs a `state_class`. The
card's own keys work as they are (`stat_type`, `name`, `icon`, `unit`):

```toml
[[key]]
key = 8
plugin = "homeassistant"
settings = { entity = "sensor.energy_cost", period = "day",
             stat_type = "change", name = "Electricity", icon = "mdi:lightning-bolt", unit = "€" }
```

`period` takes `"day"`, `"week"`, `"month"` or `"year"` (the current one),
`{ calendar = "day", offset = -1 }` (yesterday), or a sliding window (`"24h"`,
`"7d"`). `stat` (or `stat_type`) is `change` (the default), `mean`, `min` or
`max`. `precision` sets the decimals (2 by default for currencies). The value is
fetched again every minute, and soon after the entity changes.

**Light edit mode.** On a key bound to a dimmable light, a short press toggles
the light (on release), and a long press (0.5 s) lends the four dials to it,
while the key is framed: dial 1 = brightness, 2 = white temperature, 3 = hue,
4 = saturation, each shown live on the touch strip over a gradient bar. Dials
the light cannot use (a white-only bulb has no hue) keep their own binding.
Pushing dial 1 toggles the light, pushing the others goes back to neutral white.
Press the key again, or leave the dials alone for `edit_timeout` seconds
(default 10), to get the dials back. `edit_dials = false` turns this off.

Every bound control runs its own plugin worker thread, so events for that control
are handled in order. Detents that pile up while the plugin is busy are merged into
a single turn. Plugins implement `plugin::Plugin` (`src/plugin/`).

A plugin can draw on its control through `Ctx::set_image`: on the key's LCD
(112×112) for a key, or on the quarter of the touch strip above it (200×128) for
a dial. A plugin's image replaces the `image` set in the config. Only what changed
is sent to the device.

## Per-application keys

While an application has the focus, the keys listed under its `[[app]]` entry
replace the default ones; the other keys and the dials stay as they are.
Applications are matched by `WM_CLASS` (instance or class, case-insensitive),
read from the window manager's `_NET_ACTIVE_WINDOW` on X11. Find an application's
class with `sleep 3; xdotool getactivewindow getwindowclassname`, then focus it.

```toml
[[app]]
class = "pianoglow"            # or a list: ["firefox", "chromium"]

[[app.key]]
key = 6
icon = "mdi:sync"
on_press = { keys = "alt+F1" }
```

Popups, panels, launchers and notifications do not count as a focus change.
Switching is applied once the focus has settled for 150 ms.

## Icons

Instead of a raster `image`, a key or a dial can show a vector `icon`. It is
rendered with `resvg` directly at the panel's resolution, so it stays sharp:

```toml
icon = "mdi:play-pause"                                      # white on black
icon = { mdi = "volume-high", color = "#ffffff", background = "#1e88e5", padding = 12 }
icon = { svg = "icons/logo.svg", color = "#ffcc00" }         # color fills currentColor
```

All ~7400 [Material Design Icons](https://pictogrammers.com/library/mdi/) are
embedded in the binary as a ~790 kB gzip table (`assets/mdi/`), so no download
is needed. An unknown name is reported when the config loads, with suggestions.
`scripts/update-mdi.sh` updates the table to a newer MDI release. SVG text is not
rendered (no font database is bundled for SVGs).

## Touch strip

The strip above the dials takes one 800×128 image. Each dial owns the 200×128
quarter right above it, set with `image = "…"` in its `[[dial]]` block or drawn by
its plugin. This needs firmware `V3.S10.02.017` or later; `rustydeck probe`
reports whether yours qualifies. Taps and swipes on the strip are not handled yet.

## Notes

- **Access**: rustydeck uses `/dev/hidrawN` directly, with no hidapi or libudev. It needs
  read/write access to that node; here the `plugdev` group provides it.
- **Key combos** go through the X11 XTEST extension (`x11rb`, the same mechanism as xdotool).
  They avoid the RemoteDesktop portal that breaks OpenDeck's "Simulate Input" on X11.
  Combos are not available under Wayland; use a `shell` action there.
- **Images** are always decoded and re-encoded as 112×112 JPEG, rotated 180° (the panels
  are mounted upside down). This means no EXIF or other metadata ever reaches the device.
- **Protocol** comes from [ambiso/opendeck-akp05](https://github.com/ambiso/opendeck-akp05)
  and its [mirajazz](https://github.com/ambiso/mirajazz) crate (protocol v3). See
  `src/protocol.rs`.
- **Font**: text is drawn with Noto Sans Bold, embedded in the binary
  (SIL OFL 1.1, see `assets/fonts/NOTICE`).
- **MDI icons**: © Pictogrammers, Pictogrammers Free License (icons under Apache 2.0),
  see `assets/mdi/`.
- **Not done yet**: touch-strip taps and swipes, pages, external plugins, and a GUI.
