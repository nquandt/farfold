<!-- farfold writes this file. To write your own, delete this line: farfold then leaves the file alone. -->
# Shared drives

Each folder here is a drive of [farfold](https://github.com/nquandt/farfold). Its files are on another computer, and a change here is a change on all computers of the user. This file is for AI agents and scripts that work with them. It is not on the server: each computer has its own copy.

**First read the `AGENTS.md` at the top of the drive, if there is one.** It says what belongs there and how its folders work. It is more important than this file.

## Before you write

- Run `farfold status`. The drive must be in the list. "offline" is not a problem: changes wait on this computer and go to the server later.
- If the folder of a drive is missing, farfold does not run or the drive is locked. Stop and tell the user. Do not make the folder yourself: the files would stay on this computer only.
- Put files in a drive, not next to this file.

## Be careful

- Delete, overwrite, move or rename only what the user asked for. Look at it first.
- Deleted files and old versions stay for some time, normally 30 days: `farfold old <drive> <text>` shows them, `farfold restore <drive> <id>` brings one back. This is not a backup.
- An empty or short list can be a connection problem. It does not prove that files are gone. Never run `rsync --delete` or `robocopy /MIR` because of it.
- Other computers can use the same file now, and there are no locks between computers. Read a file again just before you change it. If two change it, both stay, and one gets a name such as `plan (from laptop, 2026-12-25 14.03).txt`. Show such files to the user; do not delete them.
- No passwords, keys, tokens or `.env` files, if the user did not ask for it.
- Do not reorganize, and do not make new folders at the top of a drive, without a question.

## Reading is a download

- Lists of names are cheap. The contents come over the network when a program opens a file, and can cost the user money.
- Search names first, in the smallest folder that can have the file. Do not run `grep -r`, checksums or thumbnails over a whole drive.
- farfold stops a program that loads very many files. Do not work around that. The user can allow it with `farfold trust`.

## Not for these drives

Work on the local disk, and copy only the result here:

- `node_modules`, `.venv`, `target`, build output, caches, temporary files
- Git folders that you work in: use a git remote
- Live databases (also SQLite) and disks of virtual machines

## Names and files for Windows, macOS and Linux

- Not in names: `< > : " / \ | ? *`, a dot or space at the end, `CON`, `NUL`, `AUX`, `COM1`
- `README.md` and `readme.md` are one file. Do not make names that differ only in that.
- Text is UTF-8 without BOM, with LF. `.bat` and `.cmd` have CRLF.
- No symbolic links. Inside files, use relative paths, not `/home/...` or `C:\...`.

To move files between drives of one server without a download: `farfold move <files> <folder>`. To show one file in two places: `farfold also <file> <folder>`.
