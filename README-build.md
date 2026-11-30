# myterm

An SSH/SFTP client for Galaxy Kylin Desktop V10/V11 (x86_64 and arm64).
It began as a fork of the upstream project named in `NOTICE` and has since
grown its own split views, session restore, configurable shortcuts and
send-to-terminals bar.

## Features

- Tabbed SSH terminals with 256-color/true-color, scrollback, mouse reporting
  and a Chinese/English interface.
- Split views: divide a tab into several terminals that share one SSH
  connection, then type once and run the command in all of them.
- Find in the terminal, including the scrollback.
- Docked two-pane SFTP browser beside the terminal: browse, upload/download,
  recursive folder transfer, rename, delete and permissions.
- Session manager for hosts, users, keys and passwords, with a searchable
  folder tree.
- Locally encrypted `sessions.toml` (PBKDF2-HMAC-SHA256 + AES-256-GCM).
  The vault password is requested at startup; there is no system keyring
  auto-unlock in this build.
- Nine interface themes, F11 fullscreen and a focus mode that hides
  everything but the terminal.

## What was removed

Dropbox sync, auto-update, the system keyring auto-unlock, and the
`igssh`/`igscp`/`igsftp` CLI tools.

Port forwarding, server monitoring and the reverse workspace (sshfs) are
kept from upstream. The local shell/PTY was removed upstream and has since
been reinstated here, over `libc` rather than `portable-pty`.

## Install (Kylin V10)

```bash
sudo dpkg -i myterm_*_amd64.deb    # x86_64
sudo dpkg -i myterm_*_arm64.deb    # arm64
myterm
```

If dependencies are missing:

```bash
sudo apt-get -f install
```

### If dpkg refuses the package

Kylin V10 ships `/etc/dpkg/dpkg.cfg` with `verify-kylinsign`, so dpkg rejects
any package that has not been signed with `kylinsigntool`. The error reads
"软件包验证失败" / "verification failed", and `--force-bad-verify` does **not**
bypass it. Either sign the package with a Kylin certificate, or turn the check
off for this installation:

```bash
sudo setsignstatus off     # 关闭安装 deb 包的麒麟签名校验
sudo dpkg -i myterm_*_arm64.deb
```

`setsignstatus warning` (the factory setting on some images) also rejects
unsigned packages; `getsignstatus` reports the current mode.

### If the window does not appear

The application draws through OpenGL (glow). That is the renderer Kylin V10
can run: its Mesa 20.0.8 finds a Vulkan device and then dies creating the
compute pipelines wgpu needs, so a wgpu build never shows a window there.

If no window appears at all, run it from a terminal and read the output:

```bash
myterm 2>&1 | head -20
```

A `GLXBadContextTag` from the driver means the GLX path failed; the build
already asks for EGL first for that reason. Report the first error line.

## Build

The release workflow builds both architectures inside `manylinux_2_28`
containers to keep the glibc baseline at 2.28:

- `linux-amd64`: `ubuntu-22.04` + `quay.io/pypa/manylinux_2_28_x86_64`
- `linux-arm64`: `ubuntu-24.04-arm` + `quay.io/pypa/manylinux_2_28_aarch64`

To build the same way locally:

```bash
docker run --rm -v "$PWD:/src" -w /src \
  -e HOST_UID="$(id -u)" -e HOST_GID="$(id -g)" \
  quay.io/pypa/manylinux_2_28_x86_64 bash ci/build-manylinux.sh amd64
bash ci/package-deb.sh amd64
```

Or just build on the machine you are on:

```bash
cargo build --release
```

A build made on Kylin itself will require that machine's glibc (2.30 on V10
SP1), so it is only usable on SP1 and newer; the container build is the one
that runs across V10.

## Data and security

- Config and sessions: `~/.config/myterm/` (override with `MYTERM_HOME`).
- Passwords are not written to `config.toml`.
- The encrypted session file uses PBKDF2-HMAC-SHA256 (600,000 iterations,
  random salt) and AES-256-GCM; the vault password cannot be recovered.
- SSH host keys are verified; check the fingerprint on first connection.

## License

Apache License 2.0. See `LICENSE` and `NOTICE`. This project is based on
ImGoSSH by Alex.Wu; modifications are documented in `NOTICE`.
