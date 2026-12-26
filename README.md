# farfold

Share folders of one computer, and use them as normal folders on your other computers.
Files come from the other computer when you open them, so a small disk can show a very large folder.

- Computers connect directly and encrypted, at home and away ([iroh](https://www.iroh.computer)). No account, no open ports.
- What you used stays on your computer, up to a size that you choose. You can keep folders there always.
- Works without a connection: changes are saved on your computer, and sent when the other one is back.
- Old versions and deleted files can be restored.
- Drives can have a password.
- A page in your browser shows files, previews and settings: `farfold ui`

This is an early version. Keep a backup of important files.

## Install

Linux with x86-64, systemd and FUSE 3 (the package `fuse3`).

The computer with the files (put in the user that owns them):

```sh
curl -fsSL https://github.com/nquandt/farfold/releases/latest/download/install.sh | sudo sh -s -- --server --user "$USER"
```

The other computers, as a normal user:

```sh
curl -fsSL https://github.com/nquandt/farfold/releases/latest/download/install.sh | sh
```

There is no download for Windows and macOS yet.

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
`farfold --help` shows all commands.

## Licence

The source of farfold is not public. There is no warranty of any kind.
The software inside it and its licences: [THIRD-PARTY.txt](THIRD-PARTY.txt)
