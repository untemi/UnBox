# Packaging

UnBox ships two binaries that must be installed next to each other:

- `unbox`
- `unbox-approval`

`unbox` finds the approval dialog in its own directory. A package that splits
them across `bin` and `libexec` needs a wrapper or a patch.

## Runtime dependencies

- bubblewrap 0.8 or newer
- Sway 1.8 or newer
- D-Bus and `dbus-run-session`
- GTK4 for `unbox-approval`
- libxkbcommon and `xkbcli`
- grim
- wl-clipboard (`wl-copy`, `wl-paste`)
- at-spi2-core and the AT-SPI registry

`unbox doctor` checks the tools it can find and reports missing pieces.

## Arch Linux

A minimal PKGBUILD:

```bash
pkgname=unbox
pkgver=1.7.0
pkgrel=1
pkgdesc="Headless Sway sandbox with user-approved host grants"
arch=('x86_64')
url="https://example.invalid/unbox"
license=('MIT' 'Apache-2.0')
depends=('bubblewrap' 'sway' 'dbus' 'gtk4' 'gtk4-layer-shell' 'libxkbcommon'
         'grim' 'wl-clipboard' 'xdotool' 'imagemagick' 'at-spi2-core')
makedepends=('rust' 'cargo' 'pkgconf')
source=("$pkgname-$pkgver.tar.gz")
sha256sums=('SKIP')

build() {
  cd "$srcdir/UnBox-$pkgver"
  cargo build --release --workspace --locked
}

package() {
  cd "$srcdir/UnBox-$pkgver"
  install -Dm755 target/release/unbox "$pkgdir/usr/bin/unbox"
  install -Dm755 target/release/unbox-approval "$pkgdir/usr/bin/unbox-approval"
  install -Dm644 LICENSE-MIT "$pkgdir/usr/share/licenses/$pkgname/LICENSE-MIT"
  install -Dm644 LICENSE-APACHE "$pkgdir/usr/share/licenses/$pkgname/LICENSE-APACHE"
  install -Dm644 docs/PLAN.md "$pkgdir/usr/share/doc/$pkgname/PLAN.md"
  install -Dm644 docs/MCP.md "$pkgdir/usr/share/doc/$pkgname/MCP.md"
}
```

## Ubuntu and Debian

Build dependencies:

```sh
sudo apt install build-essential pkg-config libgtk-4-dev libxkbcommon-dev \
  bubblewrap sway dbus grim wl-clipboard xdotool imagemagick at-spi2-core \
  libgtk4-layer-shell-dev
```

Run `cargo build --release --workspace --locked` and install both binaries to
`/usr/bin`.

The approval dialog needs `libgtk4-layer-shell0` at runtime on Debian and
Ubuntu. The build dependency above pulls it in. On Arch, `gtk4-layer-shell` is
both the build and runtime package.

## AppImage, Flatpak, and containers

The sandbox needs user namespaces, `bwrap`, and a Wayland compositor. Running
UnBox itself inside a container usually needs `--privileged` or explicit
namespace and mount capabilities. That weakens the model and is not a
supported default.

The approval dialog needs a real desktop session owned by the user. A headless
or remote session can use the zenity fallback, but the dialog is still a
same-UID boundary only.

## Permissions

- The state file is `0600`.
- The session lock is `0600`.
- The session work, run, input, output, and shot directories are `0700`.
- The AX socket is `0600`.
- The Sway IPC socket and Wayland socket live under the session run directory,
  which is bind-mounted into the sandbox as `/run/user/<uid>`.

## Upgrade notes

There is no on-disk database. `Cargo.lock` pins the build. Stop every session
before replacing the binaries, because a running grant helper uses the binary
path from the old install.
