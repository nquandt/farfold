# How farfold works

On the computer that has the folders (Linux):

```
sudo farfold service install --user <who can read the files>
sudo farfold share /srv/files --name files
sudo farfold share /srv/taxes --name taxes --private   # only for computers that you name
sudo farfold password taxes           # and each computer needs a password for it
sudo farfold invite                   # prints the line for one more computer
sudo farfold devices
sudo farfold allow <computer> taxes write
sudo farfold remove <computer>
sudo farfold ui                       # the page: shares, space, computers with access, invites
```

On the other computers:

```
farfold service install          # Windows: as administrator, also for `join` and `use`
farfold join farfold2_...        # asks for the folder (~/share), the space, and which drives
farfold drives                   # all drives that this computer can open
farfold use music                # open one more. --at G: gives it a letter
farfold unlock taxes             # and `lock`
farfold keep ~/share/files/work  # always on this computer. `unkeep`, `space 100`
farfold ui                       # the page: files, old versions, trash, settings
farfold status
```

`install/` has one-line installers. `install/pack.sh` puts them and the programs in one folder for a web server.

- Each drive is a folder in `~/share`, and shows all its files. Only the files that you open come to this computer. They stay in an encrypted store, 10% of the disk and 50 GB at most, and the ones that nobody uses go first.
- farfold puts an `AGENTS.md` next to the drives: rules for AI agents that work with the files. To write your own, delete its first line, and farfold leaves it alone. Rules for one drive go in an `AGENTS.md` in that drive, and then all computers have them.
- AI agents also get a small skill, `farfold`, in `~/.claude/skills` (Claude Code) and `~/.agents/skills` (Codex, Gemini CLI, Copilot and others), but only if such a program is on the computer. An agent sees one line of it, and reads the rules only for work in the drives. `farfold skill off` takes it away. To write your own, delete the line that begins with `<!-- farfold`.
- Packages, caches and build output stay on the computer that makes them: they show in the drive, but never go to the server, and each computer has its own. The list is on the server (`sudo farfold ignore`, `--edit`), for all drives. `sudo farfold ignore --git on` also keeps whole git projects on their computer. `.farfoldignore` at the top of a drive adds lines, as in a `.gitignore`: `!name/` takes a rule back, and `target/ if Cargo.toml` counts only beside that file. A rule is only for new files: what is on the server stays there. Rules for single files count when a program writes the file, not when it saves with a rename. A drive with a password has no such files, because they are not encrypted.
- `farfold local <folder>` takes a folder off the server (to its trash) and keeps it only here. `farfold shared <folder>` is the way back, also for a folder that the list names. `farfold ignore` on a computer with drives shows all that is only there. If another computer deletes or renames the folder around it, it is not lost, but you see it only after you make that folder again.
- Without the server, all files that are on this computer still open, and changes wait here. They go to the server when it is back. If another computer changed the same file, both stay.
- A new drive on the server comes to all computers that selected "all", without a new invite. Drives without access are not in the list, not even their names.
- A drive with a password closes after 8 hours (`password --hours`), when farfold stops, and when you lock the screen (Windows, and Linux desktops that tell it to systemd, such as GNOME and KDE). Its local copies, lists and waiting changes are encrypted, with a secret that needs the password too. It also opens without the server, if this computer opened it before. After 5 wrong passwords, the server makes the computer wait. On the server itself, the files are normal files.
- The page answers only on this computer (127.0.0.1), and needs a key that `farfold ui` gives it. A computer that only shares has its own page on port 7448. It is for that computer alone: from another one, use a tunnel, for example `ssh -L 7448:127.0.0.1:7448 <server>`, and a page password (`sudo farfold ui --password`). It has the same pages: files, deleted files, sharing, settings. A shared folder with a password opens there only with its password, for each browser. New folders to share must be next to one that is shared already.
- The computers find each other by key, not by address, and the connection is encrypted ([iroh](https://www.iroh.computer)). On one network the data goes directly. For other places, farfold uses the public servers of n0. They can see keys, IP addresses and the amount of data, but not the contents.
- An invite adds one computer. It works one time, for 24 hours. Only its hash is on the disk. `remove` works in less than a second, also for an open drive.
- The server tells all its computers about a problem: its storage does not take new changes, its disk is nearly full, or a backup failed. You see it on the page, in `farfold status`, and as a message on the screen. A computer also tells you when the server is away for more than an hour.
- If the storage of the server takes nothing for 2 minutes (for example, the cloud behind it refuses), the server takes no more changes. Reading goes on, and new changes wait on the disk of each computer until it works again.
- A backup can use this too. After a good run: `touch /var/lib/farfold/backup-good`; farfold then warns if the last one is older than 3 days. After a bad run: write the reason to `/var/lib/farfold/notices/backup.txt`, and empty that file later. Both must be readable for the user of the service.
- Keys and settings are in `/var/lib/farfold` (root), `~/.local/share/farfold` or `%LOCALAPPDATA%\farfold`. `--dir` or `FARFOLD_DIR` changes that. Keep a backup of `server.key`: without it, all computers must pair again.
- The service opens the drives again after a restart. On Windows it runs from the start of the computer, for all its users. On Linux and macOS it runs from the login of the user.
- When the network breaks, the first program waits about 10 seconds. After that, farfold knows it, and nothing waits.
- On Windows, a folder is a link to `\\farfold\<name>`. Programs in the background do not index the files.
- Windows writes the messages of the service to `C:\ProgramData\farfold\farfold.log`. Linux writes them to the journal.
- `share-local`, and the addresses `tcp:<host>:<port>` and `mush:<machine>`, are for tests and for mush. That port has no login.
- An invite lets the computer write. `invite --read-only` does not. `allow <computer> <share> read|write|none` changes it later.
- A save goes to a hidden file first, and then takes the name in one step. Others see the old file or the new one, never a half. Large files (over 16 MB) that a program changes in the middle, and files that stay open after a save, change in their place.
- When two computers change one file at the same time, both stay: `plan (from laptop, 2026-12-25 14.03).txt`. `status` tells it too.
- Files that a program makes and deletes in one minute are not kept. Other old versions and deleted files stay 30 days in `.farfold` in the folder (`share --keep-days`). `farfold old cloud plan` shows them, and `farfold restore cloud <id>` brings one back, on every computer with the drive. A program that saves often makes one old version in 10 minutes.
- Each drive has its own trash. Put a file back on the page, and it is out of the trash again, with its folders. Or delete it there for ever.
- `farfold move <files> <place>` and "Move to…" on the page move files and folders to another drive of the same server at once: no data moves. Both drives must be on one disk of the server. Explorer, Finder and `mv` see two disks, so they copy.
- `farfold have <files or folders>` tells which files from outside are in the drives already, and where. It compares contents, so another name or folder is no problem, and nothing goes to the server but the fingerprints. It also knows contents that were there before (changed, deleted or moved), and says if the server still keeps them. `--new` gives only the paths of the files that are in no drive now. A file that a program saved again, or a photo with another size, is another content: then it only finds the same name.
- For this, the server has an index: a SQLite database for each drive, on its own disk (`index` in the folder with its settings). After the first start it reads each file one time. When something changed, a copy goes to `.farfold/index.db` in the drive, at most each hour (each day if it is over 20 MB). So it is in your backup of the drive, and another server with this drive begins with it. Without it, farfold can find again what is there, but not what was there before.
- `farfold also <files> <place>` and "Also show in…" show a file in one more place. It is stored one time (a hard link), and a change in one place shows in all. This is for files, not for folders. To delete it in one place leaves the others: the data goes when no drive and no trash has it. A program on the server that replaces the file without farfold ends this for its place.
- `README.md` and `readme.md` are one file, on all systems. The name keeps the letters that it got. On Linux, a rename that changes only the case needs two steps.
- When a program gets an error in the middle of a write, for example in a long outage, its half of the file never replaces the old one.
- On a full disk, the oldest old versions go before their 30 days.
- On Linux, the service can use 1 GB of memory at most. Normal is 20 to 150 MB. Above 800 MB the system makes it slower and takes its file cache first. At 1 GB it starts again; no change that waits gets lost.
- A change that you make without a connection stays on your computer until the server says that it is on its disk. If the server starts again before that, the change goes one more time.
- With a connection, a save goes directly to the server, and the server puts it on its disk within about 15 seconds. A power cut of the server in that time can lose it, as on any computer. `fsync` waits. With cloud storage, the disk is the cloud.
- Locks between computers do not exist. Links, owners and permissions of Linux do not exist, only `chmod +x`.
- The kernel keeps all paths in the folder (`openat2`). All that depends on the system is in `src/disk`. Links, pipes, sockets and devices are not shown.
- Each file has a version. A read names the version that it wants. A save compares it too.
- A change on the sharing computer shows after about 1 to 2 seconds.
- Do not run `serve` with the systemd options `DynamicUser` or `RestrictSUIDSGID`: they block `openat2`, and then every request fails.
- On Windows, farfold uses [WinFsp](https://github.com/winfsp/winfsp) (WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos) if it is there. Without it, drives are folders with the Cloud Files of Windows, as OneDrive does.

- On a Mac, farfold is a file server only for this Mac (NFS), so it needs no driver. The mark of a download, tags and other extra data of macOS (`._*`, `.DS_Store`) stay in the memory of the Mac until the drive closes. They never get to the server, and files with such names from other computers do not show on a Mac. `fsync` on a Mac waits for the server, but not for its disk. There is no Trash on the drive: Finder deletes at once, and `farfold old` still has the file. The messages of the service are in `~/Library/Logs/farfold.log`.

Not there yet: previews in the Windows Explorer and in Finder.
