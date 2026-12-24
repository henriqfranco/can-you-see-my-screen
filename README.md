<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/logo-inverted.png">
  <img src="assets/logo.png" alt="" width="128">
</picture>

# Can you see my screen?

Share your screen with friends while you talk on Discord. No accounts: type a name and create a room, or join a
friend's room with its code. Your computer's sound goes along, **except for Discord**, so nobody hears their own voice
back.

Works on Linux and Windows, up to 1080p at 60 fps.

## Download

Get the latest version from the [releases page](../../releases/latest).

**Windows:** unzip and open `can-you-see-my-screen.exe`. The file isn't signed, so Windows may show "Windows protected
your PC" the first time: click **More info**, then **Run anyway**.

**Linux** (Ubuntu 24.04 or newer, or another distribution from the same period, with PipeWire): extract and run
`./can-you-see-my-screen`. To have it in the applications menu, with its icon, run `./install.sh` once for each version
you download.

## Use

1. One person clicks **Create room** and sends the code, such as `K7QF-2MXP-9TRA`.
2. Friends type the code and click **Join**.
3. Anyone in the room clicks **Share screen** and picks a screen or window.

`F11` enters full screen and `Esc` leaves it. The room lasts while the person who created it keeps the app open.

## Good to know

- **Discord in the browser is not left out**, because the system sees that sound as the browser's. Use the Discord app.
- On Linux, a program the app can't identify stays silent in the share, so Discord never leaks.
- On Windows, Microsoft only guarantees separating sound by program from Windows 11 on.
- Each person watching uses about 10 Mbps, and everything goes through whoever created the room: 4 friends watching
  take about 40 Mbps of upload. Quality drops by itself when the connection can't keep up, so let the person with the
  best internet create the room.
- Computers connect directly to each other and everything is encrypted. When a network doesn't allow that, traffic goes
  through the free public relays run by [iroh](https://www.iroh.computer), which limit speed.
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

GitHub tests and builds both programs and publishes them on the releases page.

## License

[MIT](LICENSE). Each release includes the licenses of the libraries it uses in `THIRD_PARTY_LICENSES.txt`. The compiled
shaders in `windows-shaders` come from [GPUI](https://crates.io/crates/gpui_renderer_d3d11) and keep its license,
Apache-2.0.
