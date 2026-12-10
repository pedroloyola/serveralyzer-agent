# serveralyzer-agent, the binary

One Linux binary with three commands. It runs as the user, needs no root and opens no socket.
`init` and `sample` touch nothing outside `/proc`, `statvfs("/")` and the agent's folder. The app
installs it over SSH and reads its file over the same session.

## Folder

Everything lives in `~/.local/share/serveralyzer-agent/` (mode 0700), from `$HOME`, which must
be an absolute path:

| File | What |
|---|---|
| `serveralyzer-agent` | the binary, 0700 |
| `run` | the wrapper cron or the timer calls |
| `.sha256` | the binary's checksum, checked by the app |
| `samples.sabuf` | the samples, 0600; see `file-format.md` |
| `schedule` | `cron` or `systemd`: how `sample` is scheduled |
| `crontab.bak` | the user's crontab as it was before `uninstall` edited it, there only while putting it back failed |

The app writes the binary, `run`, `.sha256`, `schedule` and the schedule entry. The binary writes
only `samples.sabuf` and `crontab.bak`.

## Commands

Each takes no options. On success it prints nothing and exits 0.

`init` creates the folder (0700) and `samples.sabuf` (0600), all slots empty. A file that is
already a valid format version 1 file of the right length is kept with its samples. Anything else
there, such as another format version, a damaged header or a wrong length, is replaced by an
empty file. Out of disk it removes what it wrote and fails with `no_space`. It fails with `busy`
while a `sample` holds the file.

`sample` appends one record:

1. Opens the existing file (never creates it) and takes its lock without waiting. If another run
   holds it, it exits 0 and writes nothing.
2. Reads the file and picks the next `seq`, as `file-format.md` says.
3. Reads `/proc/stat` twice, 500 ms apart, then `/proc/meminfo`, `statvfs("/")` and
   `/proc/loadavg`, the wall clock and `CLOCK_BOOTTIME`.
4. Writes the 32-byte record with one `pwrite` at its slot. No `fsync`: a torn write fails its
   CRC and the reader skips it.

It gives up after 5 seconds, writing nothing; at 6 seconds the kernel ends it (`alarm`). A full
disk at the write skips that minute and exits 0.

`uninstall` removes the schedule entry named in `schedule`, then the folder. With no `schedule`
file, or an unknown word in it, it clears both kinds. It reads at most 16 bytes of `schedule`,
without following a symlink, and refuses one that is not a regular file. Running it again is not
an error.

- cron: lists the crontab (`crontab -l`; "no crontab" means nothing to do), saves it to
  `crontab.bak`, writes it back without the lines ending in `# serveralyzer-agent`, and lists it
  again. The new listing must hold every line it wrote, in the same order, and no line ending in
  the marker; lines are compared without trailing blanks, and blank lines and lines the listing
  adds (such as a header) are allowed. If not, it puts the original back, checks it the same
  way, removes `crontab.bak` and fails, keeping the folder. If putting it back fails too,
  `crontab.bak` stays.
- While `crontab.bak` is in the folder the crontab may be damaged and that file may be its only
  copy, so `uninstall` changes nothing and fails with `crontab_restore_failed` again. Once the
  crontab is fixed by hand, removing `crontab.bak` lets `uninstall` run.
- systemd: `systemctl --user disable --now serveralyzer-agent.timer`, then removes
  `~/.config/systemd/user/serveralyzer-agent.{service,timer}` and the timer's link in
  `timers.target.wants/`, then `systemctl --user daemon-reload`. `systemctl` failing does not
  stop it; the files going is what counts.

It refuses a folder that is a symlink. `uninstall` runs `crontab` and `systemctl`, so unlike
`init` and `sample` it does not run in the sandbox.

## Metrics

They match what the app computes when it reads the same files over SSH. A metric that cannot be
read is stored as unknown, never as zero. Percents are hundredths.

| Metric | From | How |
|---|---|---|
| CPU | `/proc/stat`, line `cpu ` | busy / total between the two readings; total is the first 8 counters (guest is already in user), idle is idle + iowait. Unknown when no time passed, a counter went back or a field is not a number. Rounded half up. |
| Memory | `/proc/meminfo` | (MemTotal - MemAvailable) / MemTotal; both in kB, MemTotal above 0. Rounded half up. |
| Disk | `statvfs("/")` | used / (used + available), used = blocks - free, like `df`: blocks reserved for root count as neither, so a full disk reads 100 %. Rounded up, like `df`. |
| load1 | `/proc/loadavg` | the first field × 100. |

## Failures

On failure the binary prints exactly one line on stderr, `serveralyzer-agent: <code>`, with no
value and no path, and exits with the code's number. Exit 1 is never used.

| Exit | Code | When |
|---|---|---|
| 2 | `usage` | not exactly one argument, or not `init`, `sample` or `uninstall` |
| 3 | `home` | `$HOME` unset, empty or not absolute |
| 4 | `no_file` | `sample` found no `samples.sabuf`: run `init` |
| 5 | `unreadable` | `samples.sabuf` is not a valid format version 1 file of the right length |
| 6 | `no_space` | `init` ran out of disk or quota; nothing is left behind |
| 7 | `io` | any other I/O error |
| 8 | `busy` | `init` while another run holds the file |
| 9 | `seq_exhausted` | the newest `seq` is 4,294,967,295; nothing more is written |
| 10 | `deadline` | `sample` took over 5 seconds and wrote nothing |
| 11 | `crontab_unreadable` | `crontab -l` failed other than with "no crontab"; nothing changed |
| 12 | `crontab_restored` | the edited crontab did not stick; the original is back, folder kept |
| 13 | `crontab_restore_failed` | putting the original back failed too, or an earlier run left `crontab.bak`; the original is in `crontab.bak` |
| 14 | `unsafe_path` | the folder, `samples.sabuf` or `schedule` is a symlink or not the expected type |
| 15 | | kept for the sandbox |

A held lock and a full disk during `sample` are not failures: that minute is skipped, exit 0.
