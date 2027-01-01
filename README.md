# AirLink: your own music on the Night City radio

A Cyberpunk 2077 mod that adds a radio station, **404.0 AirLink**, that plays **your** music, with synced
lyrics shown as in-game subtitles.

- **Three music sources:** music playing on your PC (Spotify, YouTube in a browser, any app), a **folder of
  songs** on your PC, or your **iPhone** over AirPlay.
- **A real station:** 404.0 AirLink sits in the car radio list and in the pocket radio on foot. It plays at
  the game's radio volume and stops when you switch the radio off or change station.
- **Synced lyrics** from [LRCLIB](https://lrclib.net), shown like dialogue subtitles: the artist's name in
  red, the lyric in blue. In every language the game has a font for: Japanese, Korean,
  Chinese, Cyrillic, Arabic, Persian, Hebrew, Thai, Greek and more. You can turn them off.
- **Self-contained:** AirLink runs inside the game. There is no extra program to start and nothing in the
  tray, and it ends with the game.

> Not affiliated with CD PROJEKT RED or Apple.

## Requirements

- Cyberpunk 2077 on PC, patch **2.51** or **2.5** (tested on both).
- [Cyber Engine Tweaks](https://www.nexusmods.com/cyberpunk2077/mods/107) (CET) for your game version: **1.39** or newer on 2.51, **1.38** on 2.5.
- Windows 10 or 11.
- An internet connection for the lyrics (song lookups only; the music never leaves your PC).

No RED4ext, redscript, Codeware or RadioExt needed. It works alongside RadioExt.

## Install

1. Download `AirLink-vX.Y.Z-mod.zip` from the [Releases](../../releases) page.
2. Unzip it into your Cyberpunk 2077 folder (the one that contains `bin` and `archive`), or install it with
   Vortex or Mod Organizer 2.

That adds:

```
bin\x64\plugins\AirLink.asi                           AirLink itself
bin\x64\plugins\cyber_engine_tweaks\mods\AirLink\     the in-game part (menu, subtitles, radio)
archive\pc\mod\AirLink.archive                        the station icon
```

**Uninstall:** delete those three. Your settings stay in `%APPDATA%\AirLink`; delete that folder too for a
clean removal.

## First start

1. Start the game and open the CET overlay. CET shows its overlay key the first time it runs.
2. In the **Bindings** tab, find **AirLink** and bind at least **AirLink menu** (for example F7).
3. Open the AirLink menu and choose where the music comes from (**Music from**):

| Source | What it does | Setup |
|---|---|---|
| **PC apps** (default) | Follows whatever plays on your PC. Turning the radio on or off plays or pauses that app. | None. |
| **Music folder** | AirLink plays the songs in a folder itself (mp3, flac, m4a, aac, ogg, wav; sub-folders included). | Type the folder, press **Use**. Empty = your Music folder. **Shuffle** is optional. |
| **iPhone** | Your PC appears as an AirPlay speaker named "Night City Radio". | On the iPhone: Control Center > AirPlay > Night City Radio. Windows asks once whether Cyberpunk 2077 may use the network: allow it. |

4. Get in a car and pick **404.0 AirLink** in the radio list (hold the radio key). With **Start on AirLink**
   on (the default), AirLink tunes itself when you get in.

On foot, the same station is in the pocket radio's list.

## Using it

**The AirLink menu** (overlay open):

- Music source and its settings.
- Now playing, with Prev / Pause / Next.
- **Volume boost** (-12 to +12 dB) and **Auto level**, which evens out quiet and loud songs. A limiter keeps
  boosted songs from distorting. These work for the Music folder and iPhone sources (PC apps play through
  Windows, so use the app's own volume).
- **Lyrics:** Subtitles / Off.
  - **Timing** moves the lyrics earlier if they come in late (default -1000 ms).
  - **Wrong lyrics** asks for another match.
  - **Search lyrics:** type the song (artist, title or both), press **Search** and click the right result. AirLink
    remembers it for that song, also offline. Results marked "text only" have no timing and cannot be used, unless their length fits the song: those say "estimated timing", and AirLink spreads the lines over the song, so they can be several seconds off until you place some of them.
  - **Place the lyrics** (only for lyrics without timing) shows a picture of the song's sound with a mark for every line. Drag a mark to where the line is sung, or press **Starts now** when you hear it. AirLink spreads the other lines between the ones you placed and remembers them.
  - **Back to automatic lyrics** (shown when you picked the lyrics) drops your pick.
  - **Hide each line after** a number of seconds (default 3, from 1 to 30), or keep it until the next line.
  - **Singer:** the name shown and the colours of the name and the lyrics, for all singers or only the artist
    that is playing. The game's own dialogue is never changed.
- **Start on AirLink in vehicles.**

**Key bindings** (CET > Bindings > AirLink), all optional:

| Binding | Does |
|---|---|
| AirLink menu | Show or hide the menu (without the overlay it shows a read-only status window) |
| Tune AirLink radio | Switch to AirLink or back |
| AirLink: play / pause, next track, previous track | Control the music |
| AirLink: show / hide lyrics | Toggle the lyrics |
| AirLink: allow request (once) / deny request | Answer an iPhone asking to connect (iPhone source) |

**Subtitles:** the lyrics use the game's dialogue subtitles. They follow the game setting in
Settings > Accessibility > Subtitles, and the menu tells you if that setting is off.

**iPhone settings** (in the menu, iPhone source only):

- Who may connect: Ask (a pop-up in the game) / Allow list / Open.
- An optional password.
- The speaker name.

## Files and logs

| Where | What |
|---|---|
| `%APPDATA%\AirLink\settings.json` | Source, music folder, shuffle, iPhone access and name |
| `%APPDATA%\AirLink\lyrics\` | Lyrics cache, and which lyrics belong to which song (your picks too) |
| `%APPDATA%\AirLink\logs\` | AirLink's daily log |
| `bin\x64\plugins\AirLink-asi.log` | Start-up log of AirLink.asi |
| `bin\x64\plugins\cyber_engine_tweaks\mods\AirLink\prefs.json` | In-game preferences (lyrics style, timing, ...) |

## Troubleshooting

- **The menu says "AirLink is not running":** check that `bin\x64\plugins\AirLink.asi` is there and that CET
  works. Look in `AirLink-asi.log` next to it.
- **No subtitles:** the lyrics show only while **404.0 AirLink** is the station that plays. Also switch on dialogue subtitles
  in the game settings.
- **Lyrics early or late:** use **Timing** in the menu.
- **iPhone doesn't see "Night City Radio":** see [the iPhone can't find AirLink](#the-iphone-cant-find-airlink-windows-firewall) below.
- **The iPhone's song info and lyrics show up, but there is no sound:** the menu says "no sound is arriving".
  Restart the iPhone and turn off VPNs, then try **iPhone settings > One port for sound** and pick AirLink on
  the iPhone again. Still silent? Send the log (see below).
- **A song has no lyrics, or the wrong ones:** try **Search lyrics** in the menu. LRCLIB may not have the song.
  Without a pick of yours, synced lyrics only show when a trusted match is found.
- **Bug reports:** include the AirLink log from `%APPDATA%\AirLink\logs` and any `[AirLink]` lines from the
  CET console.

### The iPhone can't find AirLink (Windows Firewall)

AirLink runs **inside the game**, so Windows Firewall sees it as **Cyberpunk 2077**, not as "AirLink". If
"Night City Radio" does not show up in the iPhone's AirPlay list, the firewall is usually blocking the game.

1. Open **Windows Security > Firewall & network protection > Allow an app through firewall**.
2. Click **Change settings** (needs admin).
3. Find **Cyberpunk 2077** (or `Cyberpunk2077.exe`) in the list. Not there? **Allow another app... > Browse**
   and pick `Cyberpunk 2077\bin\x64\Cyberpunk2077.exe` in your game folder.
4. Tick **Private**. Tick **Public** too if Windows has your home network set to Public.
5. Click **OK** and restart the game.

Or in an **administrator** PowerShell (change the path to your game folder):

```powershell
New-NetFirewallRule -DisplayName 'AirLink (Cyberpunk 2077)' -Direction Inbound -Action Allow -Profile Private -Program 'C:\Program Files (x86)\Steam\steamapps\common\Cyberpunk 2077\bin\x64\Cyberpunk2077.exe'
```

Better than allowing Public: set your home network to **Private** (Settings > Network & internet > Wi-Fi or
Ethernet > your network > Private network).

Still not showing up:

- The PC and the iPhone must be on the **same network** (same router, not the guest Wi-Fi). A PC on Ethernet
  is fine.
- **IPv4 and IPv6** both work; there is nothing to set up.
- Routers with **AP / client isolation** switched on, or a separate VLAN, block AirPlay discovery.
- A third-party antivirus firewall needs the same exception for `Cyberpunk2077.exe`.

## Building from source

Needs Rust (stable, from [rustup](https://rustup.rs)) on Windows. A project-local toolchain in `.toolchain\` is used instead when it exists.

- `Install-AirLink-CET.bat` builds AirLink and installs it into the game folder. Close the game first.
  `-Uninstall` removes it.
- `airlink\tools\make-release.ps1` builds the release. It writes `airlink\release\AirLink-vX-mod.zip` (the
  download above) and a full zip with the developer tools.
- Tests:
  - Rust: `cargo test --workspace` in `airlink\`.
  - Lua: `.toolchain\lua\lua.exe airlink\cet\tests\run.lua`.

Layout:

| Path | What |
|---|---|
| `airlink/crates/airlink-asi` | `AirLink.asi`, loaded by CET's ASI loader. It runs AirLink inside the game |
| `airlink/crates/airlink-app` | AirLink: sources, lyrics, timing, sound output, file IPC with the Lua mod |
| `airlink/crates/airlink-raop` | AirPlay receiver |
| `airlink/crates/airlink-lyrics` | LRCLIB client and lyrics cache |
| `airlink/crates/airlink-align`, `airlink-stream`, `airlink-media` | Lyrics alignment, audio pipeline, Windows media and audio |
| `airlink/cet/AirLink` | The CET Lua mod (menu, subtitles, radio station) |
| `airlink/cet/DECISIONS.md` | Why things are the way they are |

## Credits

- [LRCLIB](https://lrclib.net) for the lyrics.
- [Cyber Engine Tweaks](https://github.com/maximegmd/CyberEngineTweaks).
- [Symphonia](https://github.com/pdeljanov/Symphonia) (MPL-2.0) for decoding the music folder.
- [shairport-sync](https://github.com/mikebrady/shairport-sync) (James Laird, Mike Brady), where the AirPort Express
  key that every AirPlay 1 receiver needs comes from (see `airlink/crates/airlink-raop/keys/README.md`).

## License

MIT, see [LICENSE](LICENSE). The download includes `THIRD-PARTY-LICENSES.txt` with the licences of every
library compiled into AirLink (generated by `airlink/tools/third-party-licenses.py`).
