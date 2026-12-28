<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/logo-inverted.png">
  <img src="assets/logo.png" alt="" width="128">
</picture>

# Can you see my screen?

Share your screen with friends while you talk on Discord. No accounts: type a name and create a room, or join a
friend's room with its code. Your computer's sound goes along, **except for Discord**, so nobody hears their own voice
back.

Works on Linux and Windows, up to 1440p at 60 fps.

## Download

Get the latest version from the [releases page](../../releases/latest).

**Windows:** unzip and open `can-you-see-my-screen.exe`. The file isn't signed, so Windows may show "Windows protected
your PC" the first time: click **More info**, then **Run anyway**.

**Linux** (Ubuntu 24.04 or newer, or another distribution from the same period, with PipeWire): extract and run
`./can-you-see-my-screen`. To have it in the applications menu, with its icon, run `./install.sh`.

You only download it once: when there is a newer version, an **Update** button shows up at the top of the app when you
open it. One click downloads the new version, showing how far it is, and restarts the app. On Windows the button only
works from version 0.5.1 on: with an older one, download the app here once more.

## Use

1. One person clicks **Create room** and sends the code, such as `K7QF-2MXP-9TRA`.
2. Friends type the code and click **Join**.
3. Anyone in the room clicks **Share screen**, picks the resolution, the frames per second and whether the computer's
   sound goes along, and then chooses a screen or window.
4. Everyone else clicks the name marked **Live** to start watching, and **Stop watching** to leave the picture.

While you share, **Change screen** switches to another screen or window without stopping: your friends keep seeing the
current one until you choose. The button above it changes the resolution, frames per second and sound.

**Settings**, at the top of the app, lists the apps with sound open, each with its live sound wave to tell which is
which. Turn off the ones your friends shouldn't hear, even in the middle of a share. Discord is always off.

While you watch, the **Picture in Picture** button, next to the full screen one, moves the picture to a small window
that stays above everything else. Drag it anywhere and resize it by its edges; close it to bring the picture back. On a
Linux desktop without XWayland, the window only stays on top if you choose that in its menu (`Alt` + `Space` on GNOME).

`F11` enters full screen and `Esc` leaves it. The room lasts while the person who created it keeps the app open.

## Good to know

- **Discord in the browser is not left out**, because the system sees that sound as the browser's. Use the Discord app,
  or turn the whole browser off in Settings.
- On Linux, a program the app can't identify stays silent in the share, so Discord never leaks.
- On Windows, Microsoft only guarantees separating sound by program from Windows 11 on.
- Each person watching uses about 10 Mbps at 1080p and 60 fps, from 2 Mbps at 720p and 15 fps to 16 Mbps at 1440p and
  60 fps. Everything goes through whoever created the room: 4 friends watching at 10 Mbps take about 40 Mbps of upload.
  Quality drops by itself when the connection can't keep up, so let the person with the best internet create the room.
- A screen smaller than the chosen resolution is sent at its own size, never enlarged.
- Computers connect directly to each other and everything is encrypted. When a network doesn't allow that, traffic goes
  through the free public relays run by [iroh](https://www.iroh.computer), which limit speed.
- The app remembers the last name you used and the apps you turned off, only on your computer.
- When it opens, the app asks GitHub which version is the newest. It sends nothing about you or your rooms.
- Anyone with the code can join, and whoever created the room and each friend can see each other's IP address. Only
  share codes with people you trust. Every new room gets a new code.

## Build

You need [Rust](https://rustup.rs) and, on Ubuntu or Debian:

```bash
sudo apt install build-essential clang libclang-dev cmake nasm pkg-config libpipewire-0.3-dev libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev libxcb1-dev libx11-xcb-dev libasound2-dev libfontconfig-dev libfreetype-dev libssl-dev
```

```bash
cargo build --release
```

The program is written to `target/release/can-you-see-my-screen`.

The Windows program is also built on Linux (Ubuntu 24.04 or 26.04):

```bash
sudo apt install mingw-w64
```

```bash
rustup target add x86_64-pc-windows-gnu
```

```bash
cargo build --release --target x86_64-pc-windows-gnu
```

It is written to `target/x86_64-pc-windows-gnu/release/`. The `windows-shaders` folder holds GPUI 0.3 shaders already
compiled with Microsoft's `fxc.exe`, which only runs on Windows. They must be compiled again when GPUI is updated.

To run the tests, including the one that opens a real room and needs internet:

```bash
cargo test --release -- --include-ignored
```

GitHub also checks formatting (`cargo fmt --check`) and lints (`cargo clippy`) on every push and pull request.

## Release

Set `version` in `Cargo.toml`, run `cargo check` to update `Cargo.lock`, commit, then push a tag with the same version:

```bash
git tag v0.1.0 && git push origin v0.1.0
```

GitHub tests and builds both programs and publishes them on the releases page. The app updates itself from the
`update-*.gz` files there, so they must keep their names.

## License

[MIT](LICENSE). Each release includes the licenses of the libraries it uses in `THIRD_PARTY_LICENSES.txt`. The compiled
shaders in `windows-shaders` come from [GPUI](https://crates.io/crates/gpui_renderer_d3d11) and keep its license,
Apache-2.0.
