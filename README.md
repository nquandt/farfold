# farfold

Share folders of one computer, and use them as normal folders on your other computers.
Files come from the other computer when you open them, so a small disk can show a very large folder.

- Computers connect directly and encrypted, at home and away ([iroh](https://www.iroh.computer)). No account, no open ports.
- What you used stays on your computer, up to a size that you choose. You can keep folders there always.
- Works without a connection: changes are saved on your computer, and sent when the other one is back.
- Each drive has a trash, and old versions of files can be restored.
- Files move between drives of one computer at once, and one file can show in several drives.
- Drives can have a password.
- A page in your browser shows files, previews and settings: `farfold ui`

This is an early version. Keep a backup of important files.

## Install

**The computer with the files** must run Linux (x86-64, systemd). Put in the user that owns the files:

```sh
curl -fsSL https://github.com/nquandt/farfold/releases/latest/download/install.sh | sudo sh -s -- --server --user "$USER"
```

**The other computers.** Linux (x86-64, systemd and the package `fuse3`) or a Mac with Apple silicon, as a normal user:

```sh
curl -fsSL https://github.com/nquandt/farfold/releases/latest/download/install.sh | sh
```

Windows 10 or 11 (64-bit), in PowerShell:

```powershell
irm https://github.com/nquandt/farfold/releases/latest/download/install.ps1 | iex
```

On Windows this also installs the driver [WinFsp](https://github.com/winfsp/winfsp). A Mac needs no driver. To do without it on Windows, start
`$env:FARFOLD_NO_DRIVER = '1'` first: the drives are then folders like those of OneDrive, and a file downloads completely when a program needs all of it.

The programs have no paid signature, so Windows or macOS can show a warning.
To install a new version, start the same line again. To remove farfold: `farfold service uninstall`.

## Use

On the computer with the files:

```sh
sudo farfold --dir /var/lib/farfold share /path/to/folder --name music
sudo farfold --dir /var/lib/farfold invite
```

On the other computer, with the text that `invite` shows:

```sh
farfold join <invite>
```

The drives are then in `~/share`, or in the folder that you chose in the installation.

The page with files, previews and settings is always at http://127.0.0.1:7447 (on the computer with the files: port 7448).
`farfold ui` opens it the first time. In its settings you can set a password, and then a browser needs only that.

`farfold --help` shows all commands.

## Good to know

- Windows and Mac computers can open drives, but not share folders yet.
- When two computers change the same file at the same time, both versions stay.
- The files on the computer that shares them are normal files. A password for a drive is a lock, not an encryption of these files.
- Computers find each other through public servers of [n0](https://n0.computer). These see keys, IP addresses and the amount of data, not the contents.
- [docs/details.md](docs/details.md) says how it works, and what it cannot do.

## Build

With a current Rust: `cargo build --release` on Linux or a Mac. On Windows `cargo build --release --features winfsp`, which also needs
`libclang` (set `LIBCLANG_PATH`). `cargo test` needs Linux with FUSE. `install/` has the scripts for a release.

## Licence

[MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), as you like. There is no warranty of any kind.

The programs contain other software with its own licences: `THIRD-PARTY.txt` in each release. The program for Windows uses
WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos (https://github.com/winfsp/winfsp), through a library with the LGPL-3.0.
