# MemGuard

A game-session memory manager for the Windows tray. It trims background apps when a
game starts, leaves the game itself alone, and shows what your memory is really doing.

## What "clearing RAM" really does

Windows splits memory four ways:

- **In use**: pages programs are working with right now.
- **Cached (standby)**: file data Windows keeps in RAM in case it's needed again. Any
  program that asks for memory gets these pages at once, so they count as *available*.
- **Free**: pages holding nothing. Windows keeps this list small on purpose: empty RAM
  does no work.
- **Commit charge**: memory programs have reserved, backed by RAM plus the pagefile.
  When it reaches the commit limit, allocations fail and programs crash. This is what
  really runs out, not "used %".

So a cleaner that empties the cache mostly makes Windows read those files from disk
again. For a game that means longer loads and stutter, not more FPS. MemGuard works
around that:

- **When a game starts** (an app stays fullscreen for about 10 seconds), it trims
  background apps (browsers, chat, launchers) so the game can take their memory. The game
  is never trimmed until it exits, even while you alt-tab out or watch a fullscreen video,
  and alt-tabbing back does not count as a new game. Browsers, video players and Steam's
  Big Picture don't count as games.
- **During a game** it only shows pressure: no automatic purge runs while a fullscreen
  app owns the screen, idle or not.
- **After a game, when idle or when you lock the PC** (all optional, off by default) it
  runs a gentle cache clean, when nobody notices.
- **Always** it shows in use, cached, free and commit, so you can see why memory looks
  high.

## Install

- **Installer** (`memguard-<version>-setup.exe`): installs to Program Files, adds a Start
  menu entry and can set up *Start with Windows*.
- **Portable** (`memguard-<version>-portable.zip`, or `memguard.exe` on its own): run it
  from anywhere.

The exe is not code-signed, so SmartScreen may say "Windows protected your PC": choose
*More info → Run anyway*. You can check a download against `SHA256SUMS` from the same
release (`certutil -hashfile memguard.exe SHA256`).

### Administrator rights without a UAC prompt each time

Cache cleaning needs administrator rights. MemGuard starts without them, so launching it
never shows a UAC prompt. Then:

- **Start with Windows** (tray menu, or the installer's checkbox) creates a scheduled
  task that starts MemGuard with administrator rights at logon, without a prompt. From
  then on, launching MemGuard yourself hands over to that task, so you never see a prompt
  again. Creating the task asks once.
- Without the task, MemGuard runs in **limited mode**: it can trim your own apps, but
  cache cleaning is off. **Restart as administrator** in the tray menu fixes that for one
  session.

Portable use: the task runs the exe where it lies. Keep it in a folder only
administrators can write to (such as `C:\Program Files\MemGuard`), or another program
could replace the file and be started with administrator rights at your next logon. The
installer puts it there for you.

## Using it

- **Left-click** the tray icon (or launch MemGuard again) to open the dashboard.
- **Right-click** for the menu. With the keyboard: Win+B, arrow to the icon, then Enter
  (dashboard) or Shift+F10 (menu).
- The shield's color shows pressure: green is fine, yellow is under 40% available,
  orange under 20%, red under 6% (MemGuard then trims background apps). Commit charge
  counts too: yellow from 80% of the commit limit, red from 90%.
- Windows 11 hides new tray icons in the ^ overflow. To keep it visible: Settings →
  Personalization → Taskbar → Other system tray icons → MemGuard.

### Actions

| Action | What it does | When it runs |
|---|---|---|
| **Gentle clean** | Drops only low-priority cached pages. | Tray menu, dashboard; optionally after a game, when idle or when locked. |
| **Trim background apps** | Empties the working sets of every app except the one you were just using, the running game, the compositor (dwm.exe), the audio engine, the shell (Explorer, Start, search, typing), Defender, system processes and your skip list. Their pages move to the cache and come back cheaply if needed. | Tray menu, dashboard, hotkey Ctrl+Alt+Shift+M, once when a game goes fullscreen, and automatically when available memory is critical. |
| **Deep clean** | Everything: flushes the file cache and the whole standby list, empties every working set (the game's too) and writes out modified pages. Expect stutter and longer loads afterwards. | Manual only. Asks first when a fullscreen app is running. |

When available memory is critical, MemGuard trims background apps by itself. It never does
so under a fullscreen app, on battery, or while paused (tray menu → *Pause automatic
actions for 1 hour*), and it can be switched off (tray menu → *Automatic*). The next
automatic trim or purge waits at least 5 minutes.

The cache is left alone. `auto_purge_cache` adds an automatic cache purge under the same
rules: a gentle clean that falls back to the whole standby list when it frees less than
64 MB. It needs the free list under 1.5% of RAM, the cache over 15%, and commit charge at
or above 60% of the limit. It is off because it did not help when measured: on a 4 GB test
machine three such purges dropped 0.7–1.4 GB of cache and changed available memory by
−31, −20 and +4 MB.

### Dashboard

- a five-minute graph of in use, cached and free memory, with the numbers behind it
  (commit charge, its peak, the pagefile);
- the top processes by private memory (what Task Manager calls "Memory") and by commit;
- possible memory leaks: programs whose private memory climbed steadily by 500 MB or
  more over 30 minutes;
- the last actions, with what they actually did.

### Notifications

MemGuard shows a notification when an action you started finishes (this one can be
turned off), when something fails, when commit charge reaches 90%, and when a possible
leak is found.

## Settings

`%APPDATA%\MemGuard\config.json` is created on first run; open it from the tray menu
(*Edit settings…*). MemGuard picks up saved changes while it runs. If the file can't be
read, the current settings stay. A broken file found at startup, or when you change a
setting from the menu, is kept as `config.json.bad` and replaced. Thresholds outside a sane range are
clamped (for example `critical_available_pct` to at most 20).

| Key | Default | Meaning |
|---|---|---|
| `auto_purge` | `true` | Trim background apps when available memory is critical. |
| `auto_purge_cache` | `false` | With `auto_purge`, also purge a big cache under commit pressure (see above). |
| `trim_on_game_start` | `true` | Trim background apps once when a fullscreen app takes over. |
| `clean_on_game_exit` | `false` | Gentle clean when the game's process exits. |
| `clean_on_lock` | `false` | Gentle clean when you lock the PC. |
| `clean_on_idle` | `false` | Gentle clean after 10 minutes without input. |
| `notifications` | `true` | Notify when an action you started finishes. Failures and warnings always show. |
| `timer_resolution` | `false` | Ask Windows for a 0.5 ms timer (see Caveats). |
| `hotkey` | `"Ctrl+Alt+Shift+M"` | Runs *Trim background apps*. Ctrl, Alt, Shift, Win plus A–Z, 0–9 or F1–F24. `""` turns it off. |
| `skip_processes` | `[]` | Exe names a trim must never touch, e.g. `["eldenring.exe"]`. |
| `thresholds.critical_available_pct` | `6` | Below this % of RAM available, background apps are trimmed. |
| `thresholds.free_low_pct` | `1.5` | The automatic cache purge needs the free list under this % of RAM, |
| `thresholds.standby_big_pct` | `15` | the cache over this %, |
| `thresholds.commit_pressure_pct` | `60` | and commit charge at or above this % of the commit limit. |
| `thresholds.commit_warn_pct` | `90` | Warn when commit charge reaches this %. |

## Command line

```
memguard.exe --purge gentle|standby|trim|deep   run one purge, print the result, exit
memguard.exe --autostart on|off                 create or delete the Start with Windows task
memguard.exe --version
memguard.exe --help
```

Exit codes: 0 success, 1 a step failed, 2 bad arguments. Every purge except `trim` needs
an elevated prompt; `trim` without one reaches only your own apps.

## Logs, and measuring whether it helps

The log is `%LOCALAPPDATA%\MemGuard\memguard.log` (tray menu → *Open log*); one older copy
is kept as `memguard.log.1`. Every purge writes a line with the numbers before and
after:

```
purge kind=Gentle trigger=manual free=20->220 standby=1357->1157 avail=1377->1373 commit=45%->45% trimmed=- esc=false dur=37ms fg=game.exe fail=-
```

To see whether cleaning helps *your* games: record frametimes with
[PresentMon](https://github.com/GameTechDev/PresentMon) or CapFrameX for a few minutes,
run a Deep clean halfway (from the tray menu), and compare the 1% lows before and
after the timestamp in the log. Then do the same with a Gentle clean. Expect the Deep
clean to make things briefly worse and the Gentle clean to change nothing. If that's what
you see, keep the defaults and run *Trim background apps* before you play.

### Measured on a test machine

A Windows 11 VM with 4 GB of RAM, on an idle desktop. These numbers show what each action
moves; they are not a gaming benchmark.

| Action | Result | Time |
|---|---|---|
| Gentle clean | cache cleared 1–200 MB, available unchanged | under 40 ms |
| Standby purge (escalated) | cache cleared 1.2 GB, available +128 MB | 275 ms |
| Trim background apps | 125 apps, 247 MB of private memory moved to the cache | 105 ms |
| Deep clean | available +646 MB to +1.4 GB | 1.7–2.5 s, mostly writing modified pages to the pagefile |

## Caveats

- **Anti-cheat.** A trim calls `EmptyWorkingSet` on other processes; it never reads or
  writes their memory, and it skips the running game. The cache purges use undocumented
  but long-standing NT calls, the same ones Mem Reduct and ISLC use. None of this has been
  tried with games behind anti-cheat (EAC, BattlEye, Vanguard): add such a game to
  `skip_processes` to be safe.
- **Antivirus.** Memory cleaners are often flagged. The source is all here; build it
  yourself if in doubt.
- **Timer resolution.** Since Windows 10 2004 a timer request only speeds up the process
  that makes it (on Windows 11 the global behaviour returns only with the
  `GlobalTimerResolutionRequests` registry value). It also costs battery. Off by default.

## Building

```
cargo test                                                      # any OS: the shared logic
cargo xwin build --release --target x86_64-pc-windows-msvc       # Linux, needs cargo-xwin
cargo build --release --target x86_64-pc-windows-msvc            # Windows
iscc /DVersion=0.9.2 installer\memguard.iss                      # installer, Inno Setup 6.3+
python3 assets/make_icons.py                                     # regenerate icons (Pillow)
```

The compiler version is pinned in `rust-toolchain.toml`. The C runtime is linked
statically (`.cargo/config.toml`), so the exe needs no Visual C++ redistributable.
Pushing a tag `vX.Y.Z` makes GitHub Actions build the exe, installer, portable zip, PDB
and `SHA256SUMS` into a draft release.

## License

MIT, see [LICENSE](LICENSE).
