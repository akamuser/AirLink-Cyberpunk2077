# AirLink (CET part)

The in-game side of AirLink: lyrics on screen, a menu, the "allow this phone?" pop-up, and the glue
that tells AirLink when you are in a car. It needs only **Cyber Engine Tweaks** (CET): 1.39 or newer on game 2.51, 1.38 on 2.5.
No RED4ext, redscript, RadioExt or Codeware.

## Install
Unzip `AirLink-vX-mod.zip` into the game folder (the folder with `bin` and `archive`), or install it
with a mod manager:

```
bin\x64\plugins\AirLink.asi                                         AirLink itself: runs inside the game
bin\x64\plugins\cyber_engine_tweaks\mods\AirLink\init.lua           this mod (and the other files next to it)
archive\pc\mod\AirLink.archive                                       the radio-list icon
```

Start the game. AirLink runs inside the game process (no separate program, no tray icon) and ends with it.

## Music source
In the AirLink menu, **Music from**:
- **PC (browser / apps)** (the default): whatever plays on this PC (Spotify, YouTube in a browser, ...).
  The radio on / off plays and pauses it. Nothing listens on the network, so Windows never asks anything.
- **Music folder**: AirLink plays the songs in a folder on this PC itself (mp3, flac, m4a, aac, ogg, wav;
  sub-folders included), like a radio station: it plays while the radio is on, at the car-radio / pocket-radio
  volume, and pauses when the radio is off. Type the folder in the menu and press **Use** (empty = your Music
  folder); **Shuffle** plays in random order. Title and artist come from the file's tags, else from a file name
  like `Artist - Title.mp3`, and the lyrics are looked up like for any song.
- **Volume boost** (-12 to +12 dB) and **Auto level** (evens out quiet and loud songs), for the Music folder
  and the iPhone: AirLink's own output, before the game's radio volume, with a limiter against distortion.
- **iPhone (AirPlay)**: the PC shows up as a speaker on the iPhone (Control Center > AirPlay). The first time,
  Windows asks whether Cyberpunk 2077 may use the network: allow it (private networks are enough at home).
  "iPhone settings" in the menu: who may connect (Ask / Allow list / Open), a password, the name. The mod and AirLink talk through three small files in this folder
(`state.json`, `cmd.jsonl`, `game.json`); do not edit them. Settings, lyrics and logs stay in
`%APPDATA%\AirLink`.

## Set the keys (once)
CET cannot pre-assign keys. Open the CET overlay (default key shown in CET's first-run window),
go to the **Bindings** tab, find **AirLink**, and bind what you want, for example **F7** for
"AirLink menu":

| Binding | What it does |
|---|---|
| AirLink menu | Show or hide the AirLink window. |
| Tune AirLink radio | Switch the car (or the pocket radio, when it is on) to the AirLink radio, or back. |
| AirLink: allow request (once) | Let the phone that is asking stream, this time. |
| AirLink: deny request | Refuse that phone. |
| AirLink: play / pause, next track, previous track | Control the PC music source. |
| AirLink: show / hide lyrics | Turn the lyrics line on screen on or off (remembered). |

These bindings keep working while you drive (they are CET "inputs", not "hotkeys", which would be
ignored while you hold W).

## What you see
- **Lyrics line:** by default shown as the game's own subtitles (game font, position and subtitle
  settings, speaker name = the artist). Each line goes after 3 seconds (**Hide each line after** in the
  menu: 1 to 30 seconds, or off). In the menu, **Lyrics** can be **Subtitles / Off**.
  Lyrics show only when AirLink has some it trusts for the current song.
- **Approval pop-up:** when an unknown phone wants to stream, "<name> wants to stream" appears at the
  top with a countdown. Press your Allow or Deny key. If the CET overlay is open you can click
  **Allow once / Always / Deny / Block** instead.
- **Menu window ("AirLink"):** needs the mouse, and CET only gives the mouse to windows while its
  overlay is open. So:
  - With the **overlay open**, the window is there and fully clickable: music source (and the iPhone
    settings), now playing with Prev / Play-Pause / Next, lyrics (Subtitles / Off, timing,
    how long a line stays, **Wrong lyrics**, **Search lyrics**), and **Start on AirLink in vehicles**.
  - With the overlay closed, the "AirLink menu" key pins a read-only status window in the top right
    (no clicking; use the bindings above for actions).
- If AirLink is not running, the menu says so and nothing is sent.
- **Search lyrics** (in the menu): type artist, title or both, press **Search** (or Enter) and click a result.
  AirLink uses it for the playing song now and every next time, whichever music source plays it (same title,
  artist and length). Only the typed text is sent to LRCLIB. **Back to automatic lyrics** drops your pick.

- **Place the lyrics** (in the menu, only for lyrics that have no times): the picture shows how loud the voice
  range of the song is, with a mark for every line. It fills while the song plays. Drag a mark to where that line
  is sung, or pick a line with **<** and **>** and press **Starts now** when you hear it. AirLink spreads the other
  lines between the ones you placed. Three or more over the whole song work best (each verse start is ideal).
  AirLink remembers them for this song.

## The AirLink radio
AirLink is a station in the game's own car-radio list, named **404.0 AirLink**, at the end of the list
(after the FM stations). **You do not have to do anything:** when you get in a vehicle AirLink tunes
itself (if it was the last station you used, or "Start on AirLink" is on in the menu, the default). If
AirLink has not started yet, it keeps trying quietly and connects as soon as it appears. In a vehicle:
1. Or open the radio list (hold the radio key) and pick **404.0 AirLink**. The game is told the radio is
   on with AirLink as the station (so the list row, the equalizer animation and the HUD radio widget show
   it as playing); the car's own receiver is switched off so nothing vanilla plays. AirLink plays through
   your Windows sound output at the car-radio volume from your game audio settings. The list opens on it
   while you are tuned.
2. Pick any other station or "No Station", press the radio on/off key, press the next-station key, or
   get out of the car: AirLink stops.

The **Tune AirLink radio** key still works and stays in sync with the list.
If AirLink is not running, picking AirLink in the list does nothing (the menu shows a notice).
The menu warns when the list entry is missing. It works next to RadioExt.

**On foot (pocket radio).** The same station is in the pocket radio's list (hold the radio key on foot).
Pick it and the pocket radio's own music stays silent while AirLink plays, at the pocket radio volume
("Radioport" in the game's audio settings; the car radio slider is used in a vehicle). Pick another
station, or switch the pocket radio off, or let the game stop it (scenes, phone calls...): AirLink stops.
Getting out of a car tuned to AirLink: it goes on with the pocket radio if the game hands the station over
(or the pocket radio is on). Getting back in: back to the car radio. "Start on AirLink" (or "last station
was AirLink") also applies when you switch the pocket radio on; a vanilla pick on the pocket radio is
respected until you get in or out of a vehicle.

**Subtitles.** The lyrics are sent as the game's own dialogue subtitles, in a vehicle and on the pocket
radio: the artist's name in red, the lyrics in blue, like a character talking. They follow
the dialogue subtitles switch in Settings > Accessibility > Subtitles (the menu tells you when it is off). At most two lines
are on screen; a new line pushes the oldest out. Lyrics show only while AirLink is the station playing:
radio off, another station or a paused song clears them.
**Other scripts:** Japanese, Korean, Chinese, Cyrillic, Greek, Arabic, Hebrew, Thai and Vietnamese lyrics use the
game's own fonts for them, whatever language the game is in. Arabic, Persian and Urdu letters are joined; vowel marks
are left out, and so is the small v of some Kurdish letters. A few rare characters are not in those fonts, and
there is none for Hindi and other Indian scripts. The menu itself uses CET's font: when it shows "?" for letters,
it tells you what to set in CET's `config.json`.
**Singer** in the menu changes the name shown (empty = the artist) and the colours of the name and the lyrics,
for all singers or only the artist that is playing (an artist's own settings win). **Reset** goes back to the
game's look. Only AirLink's lines change, never the game's dialogue.
**Lyrics timing** in the menu moves the game lyrics earlier (default -1000 ms, range -3000..0) if they
come in late.

The station icon is AirLink's logo when its icon archive is installed, otherwise a vanilla radio icon.

## If something does not work
- Nothing happens at all: check that `bin\x64\plugins\AirLink.asi` is installed (menu: "AirLink is running"),
  and look in `AirLink-asi.log` next to it and in `%APPDATA%\AirLink\logs`.
- Errors from this mod appear once each in the CET console as `[AirLink] ...`. Please include them in a bug report.
- Settings kept by the mod: `prefs.json` in this folder (lyrics hidden, height, size, subtitles mode, lyrics timing, how long a line stays, Start on
  AirLink, last station, custom icon, singer names and colours). Delete it to reset.
- Lyrics do not show: the menu says so when dialogue subtitles are off in the game settings.

## Licence
`airlink_json.lua` is rxi's json.lua (MIT), the same library CET ships; its licence header is kept in the file.
