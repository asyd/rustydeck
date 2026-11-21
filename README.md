# rustydeck

A small daemon for the **Streonor S10 Pro** keypad (`1500:3007`, an AJAZZ AKP05 clone)
on Linux/X11. It reads a TOML file that gives each key an image and an action and each
dial three actions, then pushes the images to the keypad and runs the actions.

```sh
cargo build --release
target/release/rustydeck probe                                # locate the device, print its firmware (read-only)
target/release/rustydeck check --config examples/config.toml  # validate a config
target/release/rustydeck --config examples/config.toml        # run (Ctrl-C clears the screens and exits)
RUST_LOG=debug target/release/rustydeck …                     # log every decoded input (trace = raw reports)
```

The default config path is `~/.config/rustydeck/config.toml`. See
[`examples/config.toml`](examples/config.toml) for the format. The file is reloaded on save.

**Quit OpenDeck first.** Both programs would otherwise drive the same device.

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
- **Not in v1**: images and taps on the touch strip under the dials (firmware ≥
  `V3.S10.02.017` supports an 800×128 image there), pages, and a GUI.
