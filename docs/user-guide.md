# User guide

How to use rust-lwpe once it is installed. Installation is in the [README](../README.md).

- [Commands](#commands)
- [Playlists](#playlists)
- [Profiles](#profiles)
- [Desktop app](#desktop-app)
  - [Keyboard](#keyboard)
  - [Global hotkeys](#global-hotkeys)
- [Tray menu](#tray-menu)
- [Start at login](#start-at-login)
- [Desktop wallpaper](#desktop-wallpaper)
- [Wallpaper Engine folder](#wallpaper-engine-folder)
- [Sound](#sound)
- [Web wallpaper folders and files](#web-wallpaper-folders-and-files)
- [Video in scenes](#video-in-scenes)
- [Multiple monitors](#multiple-monitors)
  - [Split a monitor](#split-a-monitor)
- [Screen shape](#screen-shape)
- [Flip, color and image filter](#flip-color-and-image-filter)
- [Local presets](#local-presets)
- [Mouse](#mouse)
- [Particles and playback rate](#particles-and-playback-rate)
- [Playback rules](#playback-rules)
- [KDE Plasma](#kde-plasma)
- [Configuration](#configuration)

## Commands

| Command | Does |
|---|---|
| `rust-lwpe list [--json]` | list Workshop items; `-` marks items missing a file or helper |
| `rust-lwpe play <id or folder> [--output NAME]` | play a scene, video, or web wallpaper, on the first screen or on screen NAME |
| `rust-lwpe playlist <name> [--output NAME]` | play a saved playlist, on the first screen or on screen NAME |
| `rust-lwpe profile <name>` | load a saved display layout, wallpaper, playlist, and options profile |
| `rust-lwpe stop [--output NAME]` | show nothing on the first screen or on screen NAME |
| `rust-lwpe pause [on\|off\|toggle] [--output NAME]` | pause or resume wallpapers (default: toggle), on all screens or on screen NAME |
| `rust-lwpe mute [on\|off\|toggle] [--output NAME]` | mute or unmute wallpaper sound (default: toggle), on all screens or on screen NAME (per-screen mute is saved in `settings.json`) |
| `rust-lwpe recording [on\|off\|toggle]` | enable or disable global audio recording (`parec`) for audio-reactive wallpapers (default: toggle; runtime only) |
| `rust-lwpe copy <FROM> <TO>` | copy a display's wallpaper and playlist to another display (sets TO to `own`) |
| `rust-lwpe swap <A> <B>` | swap the wallpapers and playlists of two `own` displays |
| `rust-lwpe flip [on\|off\|toggle] --output NAME` | flip a `duplicate` (clone) display horizontally (default: toggle) |
| `rust-lwpe split <NAME> <CxR\|off>` | split a monitor into an equal grid, such as `2x1`, or remove all its splits (also `split <CxR\|off> --output NAME`) |
| `rust-lwpe split <NAME> <v\|h> <POSITION>` | add a vertical or horizontal [split line](#split-a-monitor) to a monitor or to one of its regions (`DP-1#2`) |
| `rust-lwpe split <NAME> move <POSITION>` | move a split line |
| `rust-lwpe split <NAME> remove` | remove a split line |
| `rust-lwpe next [--output NAME]` | play the next wallpaper in the active playlist, or the next supported Workshop item |
| `rust-lwpe status [--json]` | what each screen shows and the daemon's memory |
| `rust-lwpe quit` | stop the daemon |
| `rust-lwpe autostart [on\|off]` | start the daemon at login; without an argument, print `on` or `off` |
| `rust-lwpe daemon [--output NAME] [--fps N] [--layer background\|bottom\|above]` | the background service |
| `rust-lwpe run <id or folder> [--output NAME] [--fps N] [--layer background\|bottom\|above] [--window] [--size WxH]` | play in the foreground, for testing, or in a window |

Each screen's last played wallpaper comes back when the daemon restarts.

To control wallpapers with keys that work in any app, set [Global hotkeys](#global-hotkeys) or bind these commands in your compositor config. `pause` and `mute` apply to every screen when `--output` is omitted; `next` acts on the first screen (or the screen given to `--output`), clears a manual pause on that screen, and returns an error on a time-of-day playlist. Manual `pause` and global `mute` (without `--output`) are runtime state and reset when the daemon restarts; per-display mute (`mute --output NAME`) is saved in `settings.json` under `displays.<key>.muted`. Unmuting from the command line starts audio for currently loaded wallpapers without reloading the scene.

Pass `--window` to `rust-lwpe run` to play a scene, video, or web wallpaper in a regular window instead of a layer-shell background surface. `--size WxH` sets the initial window size (default `1280x720`, each side `64` to `8192`); the compositor may resize the window, and closing it exits `rust-lwpe run`. Interactive scenes receive pointer input inside the window. In the desktop app, click **Play in Window** next to **Set as wallpaper** in a wallpaper's panel to open it in a detached window (it runs `rust-lwpe run <id> --window` and closes independently of the app). `--window` is not supported with `daemon`.

## Playlists

A playlist changes a screen's wallpaper on its own on a **Timer** (every so many hours and minutes, random or in order), by **Time of day**, by **Day of week** (up to 7 entries split across Monday to Sunday), by **Day and night** (switching between Day and Night entries by **Times below**, **System theme** from the XDG settings portal, or **Coordinates (manual)** via NOAA sunrise/sunset calculation without network or GeoClue queries), **At login** (`logon`), or **Never**. For **Day and night**, it is day when the system states no theme preference, when no coordinates are set, and when **Sunrise** and **Sunset** are equal, matching Wallpaper Engine; where the sun does not rise or does not set that day, it is night or day all day, and if no entry belongs to the current half, no wallpaper is shown until day or night switches to a half with entries. Each entry can also pick a saved local **Preset**, applied without overwriting `wallpapers/<id>.json`. Turn on **Allow wallpaper to change while paused** to let timer, scheduled, and day-and-night playlists advance while paused, or **Change when video ends** (`videosequence`) to move to the next item once a video wallpaper finishes playing. **At login** records the current login session in `~/.local/state/rust-lwpe/logon-sessions.json` so daemon restarts (such as saving Settings) do not re-advance the playlist; if `XDG_SESSION_ID` is not passed to the daemon service, it falls back to boot ID (once per boot). Make one with **Playlists** in the app: create it, select wallpapers in the grid and add them, set the mode and times or presets, then **Play playlist**. Each screen follows its own playlist, and it comes back when the daemon restarts. Playing a single wallpaper or `stop` on that screen ends its playlist. A stopped screen changes only once it plays again.

Playlists are saved in `~/.config/rust-lwpe/playlists/<name>.json` in Wallpaper Engine's playlist format. A playlist copied from Wallpaper Engine's `config.json` plays here too, with its Windows paths matched to your Workshop folder. Choose a **Transition** (**None**, **None (reduce flicker)**, **Random**, or any of Wallpaper Engine's 27 transitions) and **Transition time** (`0` to `3000` ms, default `1500`). For **Random**, pick which effects belong in `transitionpool` (`Enable all` / `Disable all`). Transitions run on the GPU for scene and video wallpapers using a temporary snapshot freed once finished; leaving or entering a web wallpaper switches immediately.

## Profiles

A profile saves your display layout (`own`, `duplicate` and `extend` modes), each anchor screen's wallpaper, any active playlist, and each saved wallpaper's options from `wallpapers/<id>.json` under a name. Open **Profiles** in the desktop app's top bar to save the current setup (overwriting if the name already exists), load a saved profile, or delete one. Profiles are stored in `~/.config/rust-lwpe/profiles/<name>.json`.

Run `rust-lwpe profile <name>` to load a saved profile from the command line or a compositor key binding. Loading a profile writes any snapshotted wallpaper options back to `wallpapers/<id>.json` before updating `displays` in `settings.json`, regrouping connected screens, and reloading the saved wallpapers and playlists. Older profiles without an `options` object still load without changing existing `wallpapers/<id>.json` files, and options for wallpapers not listed in the profile are left untouched.

## Desktop app

`rust-lwpe-gui` is an optional window on top of the CLI. It shows the Workshop library with previews, plays a wallpaper on double-click, edits a wallpaper's options, and has one button that starts or stops the wallpaper. Closing the window leaves the wallpaper running.

Start it with `rust-lwpe-gui`, or run the AppImage without arguments. It runs the `rust-lwpe` next to its own binary, or the one on `PATH`.

Below the search box and type filters (`All`, `Scene`, `Video`, `Web`), a second toolbar row filters and sorts the library:

- **Age rating** reads `contentrating` (`Everyone`, `Questionable`, `Mature`); items without a valid rating appear under **Unrated** when any are present.
- **Genre** reads `tags` from `project.json` and lists the genres present in the loaded library; items with no tags appear under **Unspecified**.
- **Resolution** uses Wallpaper Engine's categories (plus `7680 x 4320`). It reads `resolution` from `project.json` if set, `general.orthogonalprojection` from loose scene JSON or a scene `.pkg` header (without unpacking the package), and the `tkhd` box of MP4, M4V and MOV videos (skipping media data). No external probe runs during library load, and web wallpapers or other video formats appear under **Unknown**. Resolution loads in the background after the grid opens.
- **Source** (`Workshop`, `Local`, `Official`) appears when more than one source is present, based on `official`, `workshopid`, and whether the folder sits under `workshop/content/431960`.
- **Sort** orders by **Name**, **Modified** (`project.json` modification time, or the folder's time), **Age rating** (from `contentrating`; Steam upvote ratings are not stored on disk), or **Type**, with an **Asc** / **Desc** toggle. Missing dates and ratings stay at the end in both directions.

When any filter or search is active, the toolbar shows `(shown of total)` and enables **Reset** to clear filters while keeping the chosen sort order.

### Keyboard

The app works without a mouse while its window is focused:

| Key | Does |
|---|---|
| Tab, Shift+Tab | move to the next or previous area: Search, the type filters, Start/Stop wallpaper, the library, the wallpaper's options, Playlists, Settings, Refresh. From the type filters, Down/Arrow keys step into Age rating, Genre, Resolution, Source and Sort. When Playlists or Settings is open, Tab from its button goes into it |
| Arrow keys, W A S D | move inside an area: between wallpapers in the library, between controls in the options and windows |
| Enter | on a wallpaper: play it and open its options; on a button or checkbox: press it; on a slider: go inside, so Left and Right change it, and Enter again to leave |
| Esc | leave a slider or text field, close an open list, close the wallpaper's options, then open or close Settings |

Letters type into Search and other text fields; Tab or Esc leaves the field. Change any key in **Settings > Controls**: **Add key** waits for the next key or combination you press, such as Ctrl+Q (click it again to cancel), and a key you give to a new action leaves its old one. **Start wallpaper** and **Stop wallpaper** have no key until you add one. **Reset keys to defaults** puts the keys above back. Keys take effect when you press **Save**, and saving only keys does not restart the wallpaper. They are kept as `keys` in `settings.json`.

### Global hotkeys

**Settings > Global hotkeys** sets keys that work while any app is focused, unlike **Controls**, which needs the app's window. Wallpaper Engine's actions are listed: **Pause wallpapers**, **Stop wallpapers**, **Mute wallpapers**, **Toggle audio recording**, **Next wallpaper**, **Browse wallpapers** and **Settings**. **Add hotkey** adds one that plays a wallpaper, a playlist or a profile. **Set** waits for the next combination (Esc cancels), or type it, such as `Ctrl+Alt+P`. A combination needs Ctrl, Shift, Alt or Super and one key. Combinations with Super, and Ctrl with C, X or V, have to be typed. **Stop**, **Next**, wallpapers and playlists act on the first screen, like their commands without `--output`.

The daemon asks your desktop for these keys through the XDG portal `org.freedesktop.portal.GlobalShortcuts`, so the desktop needs a portal that has it, such as KDE Plasma's or Hyprland's. It asks only when at least one hotkey is saved:

- The desktop may show a dialog first, and it decides the final keys. Once it knows a hotkey, change the keys in the desktop's own shortcut settings if a change here has no effect.
- Hyprland's portal ignores the keys set here. Save the hotkey with any keys, then bind its name in your Hyprland config, for example `bind = CTRL ALT, P, global, rust-lwpe:pause`. The name is `rust-lwpe:` and the hotkey's `id` from the table below; `hyprctl globalshortcuts` lists them.
- Portals identify an app by its desktop entry, so the daemon atomically writes a hidden managed entry to `$XDG_DATA_HOME/applications/rust-lwpe.desktop` (default `~/.local/share/applications/rust-lwpe.desktop`). Existing user-managed desktop entries are preserved untouched.
- Without a session bus, global hotkeys stay off silently; if the bus has no `GlobalShortcuts` portal, the daemon writes one line to its log and runs on without hotkeys.

Hotkeys are kept as `hotkeys` in `settings.json`, up to 64, and apply when the daemon starts; saving them in the app restarts it. Entries that are not valid are skipped.

```json
"hotkeys": [
  { "id": "pause", "trigger": "Ctrl+Alt+P" },
  { "id": "playlist:Night mix", "trigger": "Super+F5" }
]
```

| `id` | Does |
|---|---|
| `pause`, `mute`, `recording` | the command of that name with `toggle` |
| `stop`, `next` | the command of that name |
| `browser`, `settings` | open the app, or the app on its Settings |
| `wallpaper:<Workshop id>` | `play` |
| `playlist:<name>`, `profile:<name>` | `playlist`, `profile` |

Key bindings in the compositor config work without a portal, for example `bind = CTRL ALT, P, exec, rust-lwpe pause` in Hyprland or `bindsym Ctrl+Alt+p exec rust-lwpe pause` in Sway. Any [command](#commands) can be bound this way, also for one screen with `--output`.

## Tray menu

When a Wayland bar with `StatusNotifierItem` support (such as Quickshell, Waybar, or KDE Plasma) is running, `rust-lwpe daemon` exposes a system tray icon and menu without an extra resident process. Clicking the icon opens `rust-lwpe-gui`; middle-clicking toggles pause; the menu provides **Change Wallpaper**, **Settings** (opens `rust-lwpe-gui --settings`), **Pause** / **Unpause**, **Mute** / **Unmute**, **Next Wallpaper**, **Recent Wallpapers** (up to 10 recent Workshop IDs with **Clear list**, stored in `~/.local/state/rust-lwpe/recent.json`), **Saved Playlists**, **Saved Profiles**, and **Quit**.

Turn off **Show tray icon** in **Settings** (`show_tray_icon` in `settings.json`, on by default) to disable the tray icon.

## Start at login

`rust-lwpe autostart on`, or **Start at login** in the app's settings, writes `~/.config/autostart/rust-lwpe.desktop`, which starts the daemon when you log in. It points at the AppImage when you run the AppImage, otherwise at the `rust-lwpe` binary. Each time the daemon starts, it updates the file to its own path, so after you update or move the AppImage, open the new one once. `rust-lwpe autostart off` removes the file. Use this or the systemd unit from Getting started, not both.

## Desktop wallpaper

Your desktop may draw its own wallpaper, such as Omarchy's shell, `swaybg` or `hyprpaper`. When it starts after rust-lwpe, as it can at login, it covers the wallpaper. **Override desktop wallpaper** in the app's settings (`override_wallpaper`, on by default) draws rust-lwpe one layer higher, on the compositor's bottom layer, so it stays on top; the mouse still reaches the wallpaper. Turn it off to draw on the background layer as before. The equivalent flag is `--layer above`.

## Wallpaper Engine folder

rust-lwpe plays wallpapers made for Wallpaper Engine but does not run Wallpaper Engine itself. It needs Wallpaper Engine installed through Steam and the wallpapers you want subscribed in the Workshop. From that install it reads two folders: the Workshop folder with your wallpapers and Wallpaper Engine's `assets` folder, which scene wallpapers need.

It looks for them in this order:

1. `RUST_LWPE_WORKSHOP` and `RUST_LWPE_ASSETS`, when set.
2. The Wallpaper Engine folder saved in the app's settings.
3. The usual Steam locations: `~/.local/share/Steam`, Flatpak Steam and `~/.steam/steam`.

A Steam library on another drive is not found automatically. In the app, open **Settings**, press **Browse…** and pick the Wallpaper Engine folder, the one Steam opens from Wallpaper Engine's **Manage → Browse local files**. Its path ends in `steamapps/common/wallpaper_engine`, for example `~/.local/share/Steam/steamapps/common/wallpaper_engine`. **Clear** goes back to automatic detection. Without the app, put the same path in `wallpaper_engine` in `settings.json`.

## Sound

Wallpaper sound starts muted. Turn off **Mute all wallpapers** in the app's settings to hear it. While that is on, no audio process runs. Each video wallpaper with a sound track, each scene with sound and each web wallpaper then has its own **Volume** (0 to 100, 50 by default) in its options, as in Wallpaper Engine. Sounds fade in over half a second, so a click at the very start of a sound file is not heard. Video wallpapers play their sound track, and scene wallpapers play their sound layers. Web wallpapers play their own sound through WebKit, including Web Audio, which needs GStreamer's PulseAudio plugin (`gst-plugins-good` on Arch); **Mute all wallpapers** and the playback rules mute them too.

Any wallpaper can also play a sound of your choice: pick a file under **Custom sound** in its options, and **Clear** removes it. The file loops while the wallpaper plays, replaces the wallpaper's own sound, and gets a **Volume** option, even on a wallpaper that had no sound before. Any file `ffmpeg` can play works, including the sound track of a video.

Scene scripts can start, pause and stop sounds, so music players built into wallpapers work: a paused song resumes where it stopped, and the next song starts when one ends. A volume a script sets applies the next time that sound starts.

Wallpapers that show what you are playing get it from any MPRIS player, such as Spotify, a browser or mpv: the title, artist, play state, progress and album art. This needs `busctl` (part of systemd), and album art from the web needs `curl`. Wallpapers that don't use it never start the check.

To ignore specific players for now-playing info, add them under **Settings > Media blocklist** (comma-separated) or in the `media_blocklist` array in `settings.json`. Matching is case-insensitive and checks the MPRIS bus name (with or without `org.mpris.MediaPlayer2.` and any `.instance...` suffix), `Identity`, and `DesktopEntry`. The list is empty by default, duplicate entries are removed case-insensitively, and entries are capped at 128 items of 256 bytes each. If the active player is blocked, rust-lwpe switches to another unblocked player or clears the track info.

Sound fades in and out over 10 milliseconds, so starting, pausing and stopping it does not click. A muted wallpaper keeps playing silently, so a video's sound stays in step with its picture.

**Audio output device** in **Settings** (`audio_output_device` in `settings.json`) sends scene, video and custom wallpaper sound to a chosen PulseAudio or PipeWire sink via `pacat --device=<sink>`. Leave it on **Default** (`null`, empty, or `"default"`) to use the system default output. The list is read from `pactl list short sinks` when Settings opens; if `pactl` is missing or a previously saved sink is unplugged, **Default** stays available and the saved sink remains selectable with an `(unavailable)` label. Web wallpapers receive both `PULSE_SINK` and `PIPEWIRE_NODE`, covering PulseAudio / `pipewire-pulse` (`pulsesink`) as well as native GStreamer `pipewiresink` (note `libpipewire` applies `PIPEWIRE_NODE` to every `pw_stream` created inside the web helper).

Scenes that react to sound record what your system plays with `parec`. Their **Audio reactive** option (on by default) turns this off for that wallpaper: no recording process starts, and the scene reacts as if nothing were playing. It shows only for scenes that use sound this way.

Global capture settings live under **Settings > Audio recording** (`audioinputdevice`, `audioinputvolume`, and `audioinputthreshold` in `settings.json`), matching Wallpaper Engine:

- **Recording device** (`audioinputdevice`, default `"default"`): picks any PulseAudio/PipeWire source listed by `pactl list short sources`, or **Default** (`@DEFAULT_MONITOR@`). Invalid, empty, or flag-like values fall back to **Default**.
- **Recording volume** (`audioinputvolume`, `0` to `200`, default `50`): scales the captured spectrum linearly by `volume / 50` (so `50` is `1.0x`, `100` is `2.0x`, and `200` is `4.0x`).
- **Recording threshold** (`audioinputthreshold`, `0` to `10` in steps of `0.1`, default `0`): zeroes the spectrum when the capture buffer peak falls strictly below `threshold * 0.001`. `0` disables gating.

`rust-lwpe recording [on|off|toggle]` toggles global audio capture at runtime (suitable for a compositor key binding). Turning recording off stops `parec`, zeroes shader and script audio buffers on the next frame, and leaves the separate **Other app playing audio** playback rule running. `rust-lwpe status` includes `"recording"` in JSON and prints `(audio recording off)` when disabled.

## Web wallpaper folders and files

A web wallpaper option that takes a folder, such as a slideshow folder, gets the folder's files the way Wallpaper Engine sends them, subfolders included: images (png, apng, jpg, jpeg, bmp, gif, svg, webp), or videos (webm, ogv) when the option asks for videos. The folder is watched, so files you add, rename or delete reach the wallpaper while it runs.

The file picker for a file option opens filtered to what the wallpaper asks for: images unless it asks for videos, and sound files for **Custom sound**. **All files** stays available as a second choice in the picker.

## Video in scenes

Some scene wallpapers draw a video on one of their layers, such as 3648491942, whose main layer is an 8K (7680 x 2160) 60 fps video. These need `ffmpeg`. rust-lwpe decodes the video at the size it appears on screen, at most 4096 pixels wide.

A video larger than the screen plays straight away while a smaller copy is made in the background. Once the copy is ready, rust-lwpe switches to it and uses it from then on. Copies are kept in `~/.cache/rust-lwpe/video/`. For 3648491942 on a laptop with 16 CPU threads, the first play used about 7 cores for the video and 5 more, at low priority, for the copy. The copy took 6 minutes and 15 MB, and playing it used about a quarter of a core. Neither of that laptop's GPUs (AMD Radeon Vega and NVIDIA RTX 3050) decodes H.264 wider than 4096 pixels, so the 8K original decodes in software.

Like Wallpaper Engine, a video stops decoding when its layer has not been drawn for 30 frames, and its own sound stays silent.

## Multiple monitors

With more than one screen connected, **Settings > Displays** lists each screen with one of three modes:

- **Own wallpaper**: the screen plays its own wallpaper. Pick it in **Play on** above **Set as wallpaper**, or pass `--output NAME` to `play`.
- **Duplicate**: the screen mirrors another screen. A mirror of a different shape is cropped to fill it, around the center, and a mirror of a different size is scaled, so it can look a little softer.
- **Extend**: one wallpaper spans this screen and the screen it extends, laid out as the screens are placed on your desktop. The picture covers the box around both screens, so parts of it that fall in a gap or beside a smaller screen are not shown.

The first time a screen is plugged in, it duplicates the first screen, the leftmost one (then the topmost). Each screen's mode and its wallpaper are saved for that monitor by make and model, so unplugging it and plugging it back restores both. Two monitors of the same make and model are told apart by their connector name, such as `DP-1`.

A mirrored or extended group draws its wallpaper once and copies it to each screen. The copy costs one extra image the size of the picture in GPU memory, about 8 MB for a 1080p mirror. Web wallpapers draw themselves, so a web wallpaper runs one browser helper on each screen of its group, each taking 100 MB or more; Extend then shows the whole page on each screen, and only the helper on the screen the others follow plays sound.

`play` and `stop` without `--output` act on the first screen. `--output` with a screen that duplicates or extends another fails and names the screen it follows; set it to **Own wallpaper** first. **Only this screen** in the settings (`output` in `settings.json`, or `daemon --output NAME`) limits rust-lwpe to one screen.

Each display in **Settings > Displays** also has these actions:

- **Mute / Unmute** (`rust-lwpe mute on|off|toggle --output NAME`): silences that display and saves `"muted": true` under `displays.<key>` in `settings.json`. In a duplicated or extended group, audio is muted when global mute is on, the group's anchor (source) display is muted, or every member display is muted; muting a follower alone in the CLI or GUI is rejected with a message pointing at its source display.
- **Copy to** (`rust-lwpe copy <FROM> <TO>`): copies the source display's wallpaper (and playlist, if any) to the target display, switching the target to **Own wallpaper** and clearing any clone flip flag on it.
- **Swap with** (`rust-lwpe swap <A> <B>`): swaps the assigned wallpapers and playlists between two **Own wallpaper** displays.
- **Flip clone display** (`rust-lwpe flip [on|off|toggle] --output NAME`): mirrors a **Duplicate** display left to right and saves `"flip": true` under `displays.<key>`. Scene and video wallpapers flip during the swapchain blit without an extra GPU image, and web wallpapers mirror via CSS `transform: scaleX(-1)`. Mouse coordinates on a flipped clone mirror to match. At least one display must remain the source display and cannot be flipped; `own` and `extend` displays are rejected in both the CLI and the GUI (shown disabled with a `(!)` tooltip).

### Split a monitor

A monitor can be split into regions that each play their own wallpaper. The regions of `DP-1` are named `DP-1#1`, `DP-1#2` and so on, and work wherever a screen name does: in `--output`, **Play on**, and the modes and actions above. A new region is an **Own wallpaper** screen with nothing playing, and the first region takes over the monitor's wallpaper.

In **Settings > Displays**, next to **Split**:

- The list has equal grids (`2×1`, `3×1`, `4×1`, `1×2`, `2×2` and `3×2`) and **Off**. It says **Custom** when the lines do not form an equal grid.
- **Add split line** divides the screen, or one of its regions, in the middle: a vertical line into left and right, a horizontal one into top and bottom.
- Each line is listed with the regions on its two sides. Drag its percentage, or click it and type one, to move the line. **Remove** joins the regions on both sides into one, along with any lines inside them.
- **Remove all splits** makes the monitor one screen again.

Changes apply at once and are saved, without **Save**. From the command line:

```sh
rust-lwpe split DP-1 2x2          # an equal grid, 1 to 4 columns and rows
rust-lwpe split DP-1 off          # remove all splits
rust-lwpe split DP-1 v 30%        # a vertical line 30% from the left
rust-lwpe split DP-1#2 h 0.6      # divide the region on the right, 60% from its top
rust-lwpe split DP-1#3 move 50%   # move the line beside region 3
rust-lwpe split DP-1#3 remove     # remove it again
```

A position is a fraction (`0.05` to `0.95`) or a percentage (`5%` to `95%`) of the region that the line divides. `move` and `remove` act on the line that made the region you name, or on the monitor's first line if you name the monitor. To reach a line between those, give the sides that lead to it, `L` for left or top and `R` for right or bottom: `DP-1/R` is the line that divides the right side of `DP-1`. A cell of an equal grid can be divided too, and its lines moved.

Regions are numbered from the first side of each line to the second, which is row by row in a grid. Adding or removing a line changes the numbers after it. Wallpapers, playlists, modes and mutes move along, so the other regions keep what they show. Joined regions keep the first one's wallpaper, unless that one showed another's. Turning a split off or shrinking a grid clears the removed regions' saved wallpapers, playlists, and modes. A monitor can have up to 16 regions, with up to 8 lines around each.

**Extend** works across regions as it does across monitors. For a web wallpaper, the regions have to be on one monitor and form a rectangle; a single browser helper then shows the page over all of them.

`status` shows each region's split. In `status --json`, `split` is `{"cols", "rows"}` for an equal grid and the split lines otherwise, `region` is the region's number, `region_path` the sides that lead to it, and `region_rect` its `[x, y, width, height]` on the monitor.

## Screen shape

When a wallpaper and the screen have different shapes, the **Scaling** option at the top of each scene or video wallpaper's options decides what you see:

- **Fill (crop)** (the default) covers the screen and crops what does not fit.
- **Fit (bars)** shows the whole wallpaper and leaves bars at two edges. **Bars** sets what fills them: **Black** (the default) or **Edge pixels**, which stretch the wallpaper's outermost row or column across each bar, so a blue sky stays blue.
- **Stretch** fills the screen exactly and distorts the wallpaper.
- **Center** shows the wallpaper at its own size. **X** and **Y** move it across the screen.
- **Free** shows it at a size set by **Zoom** (0 to 200, 100 by default; lower is smaller), moved by **X** and **Y**.

With Fill and Fit, **Position** (0 to 100, 50 by default) slides the wallpaper along the side that is cropped or barred. As in Wallpaper Engine, it shows only when the wallpaper and the screen have different shapes, since otherwise nothing is cropped or barred; while rust-lwpe isn't running, the app can't tell the screen's shape and shows it anyway. These sliders move the wallpaper the same way as in Wallpaper Engine 2.9.3, checked side by side on Windows. Web wallpapers lay themselves out, and 3D scenes (scenes without a flat 2D camera) fill the screen their own way, so neither has these options. When the screen crops part of a scene, text the scene pins to an edge or corner of the screen moves with that edge, as in Wallpaper Engine, so a clock pinned to the top right stays in view. On a screen with the wallpaper's own shape, Fill, Fit and Stretch look the same. In tests on a 2560 x 1080 screen, Fit with edge pixels used the same memory and GPU memory as Fill.

## Flip, color and image filter

Each wallpaper's options also have these, as in Wallpaper Engine:

- **Flip** mirrors the wallpaper left to right. On scenes the mouse is mirrored too, so hover and clicks still land on the right spot.
- **Color**, when turned on, shows **Brightness**, **Contrast**, **Saturation** and **Hue** sliders (0 to 100, 50 by default, which leaves the picture unchanged).
- **Image filter** (scenes and videos) applies one of Wallpaper Engine's 25 color filters, such as Amber or Sepia Modern, at a **Filter strength** of 0 to 100. The filters are read from your Wallpaper Engine install, so a filter shows no change if that install can't be found.

Flip costs nothing. Color and the filter add one drawing pass to scenes, and only while one of them is on; videos apply them while drawing each frame. On web wallpapers, Flip and Color use the browser's own CSS filters, which are close to Wallpaper Engine's but not identical.

## Local presets

In the desktop app, the **Presets** row above a wallpaper's options saves, loads and shares named option sets for that wallpaper:

- **Save** stores the current edited options under `~/.config/rust-lwpe/presets/<id>/<name>.json`. Saving under an existing name overwrites it.
- **Load** lists saved presets for the selected wallpaper, or every saved preset when **Show all** is checked. Double-click a preset or press **OK** to replace the currently selected wallpaper's saved options in `wallpapers/<id>.json` and reload it if it is playing; **Delete** removes the selected preset.
- **Share JSON** opens a window to copy or paste preset options as pretty-printed JSON or standard padded Base64. Pasting Base64 into the text box decodes it automatically. Wallpaper Engine shortcut values starting with `cmd:`, `file:`, `directory:` or `web:` and rust-lwpe's local `_sound` path are stripped during share and import, and malformed JSON, non-object JSON, invalid Base64 and JSON payloads over 256 KB are rejected. On Wayland, the **Paste** buttons read the clipboard with `wl-paste` when installed; `Ctrl+V` inside the text box also works.

## Post-processing

**Settings > Post-processing** is Wallpaper Engine's setting of the same name. It applies to every scene wallpaper:

| Level | What it draws |
|---|---|
| Disabled | no bloom |
| Enabled (default) | standard bloom in scenes that use bloom |
| Ultra | HDR bloom in scenes made for it, standard bloom in the others |

**Display HDR** selects Wallpaper Engine's `"displayhdr"` post-processing mode. On a Wayland compositor with `wp-color-management-v1` and an HDR-capable Vulkan surface, it outputs HDR10 ST.2084 PQ (10-bit `A2B10G10R10`, with FP16 fallback when needed) with a 203-nit SDR reference white and preserves highlights above SDR white. Otherwise it uses Ultra's SDR output. Moving a standalone `--window` between an HDR monitor and an SDR monitor switches the swapchain and reloads playback. Turning Display HDR off selects Ultra, matching Wallpaper Engine.

HDR bloom gives bright lights a wide glow without washing out the rest of the picture. Such a scene is drawn in 16-bit color, so it needs more video memory and GPU time. On an integrated GPU at 1080p, a scene made for 1080p went from 127 to 191 MB of video memory and one made for 8K from about 710 to 1160 MB. Scenes without HDR bloom look the same and use the same memory at Enabled and Ultra. With **Color** or an image filter on, Ultra applies them to linear light, as Wallpaper Engine does, so the same slider values look different than at Enabled.

## Texture resolution

**Settings > Texture resolution** (`resolution` in `settings.json`) matches Wallpaper Engine's setting of the same name:

| Level | `settings.json` | What it loads |
|---|---|---|
| High Quality (default) | `"full"` | full textures (mip 0 unchanged) |
| High Performance | `"half"` | skips the largest mip level on eligible multi-mip scene textures |
| Automatic | `"auto"` | for orthographic scenes, skips the largest mip level when the scene area exceeds 3.9 times the screen area (such as 4K or 8K scenes on a 1080p screen); for perspective scenes, skips it when the output area is smaller than 1920×1080×0.95 (1,969,920 px², below about 1080p) |

Single-mip textures, pixel-art textures, sprite sheets, LUTs, masks, morph maps, video textures, and render targets stay at full resolution, and BC/DXT compressed textures skip mip 0 only when mip 1 is 4x4 block-aligned and at least 4x4 pixels. Normalized UVs and logical layer sizes stay unchanged so framing, scaling, and scripts behave the same.

## Anti-aliasing

**Settings > Anti-aliasing** (`msaa` in `settings.json`) matches Wallpaper Engine's MSAA setting for scene wallpapers:

| Level | `settings.json` | What it draws |
|---|---|---|
| None (default) | `"none"` | 1x rendering (no extra GPU memory) |
| MSAA x2 | `"x2"` | 2x multisampled scene pass |
| MSAA x4 | `"x4"` | 4x multisampled scene pass |
| MSAA x8 | `"x8"` | 8x multisampled scene pass |

If your GPU cannot draw and sample both color and depth images at the requested sample count, rust-lwpe clamps it down to the highest supported level. The multisampled scene color target is resolved back to 1x before framebuffer snapshots, bloom, HDR bloom, color grading/LUTs, and mirror/extend copies; offscreen effect passes, bloom targets, shadow maps, video wallpapers, and web wallpapers stay 1x. Higher sample counts multiply VRAM used by the full-size scene color target (and depth buffer in 3D/perspective scenes) and increase GPU load, especially in HDR scenes (`R16G16B16A16_SFLOAT`) and at **MSAA x8**.

## Shadows

**Settings > Shadows** (`shadows` in `settings.json`) and **Soft shadows (PCSS)** (`pcss` in `settings.json`, off by default) match Wallpaper Engine's shadow settings for lit 3D scene wallpapers:

| Level | `settings.json` | Tile size | Notes |
|---|---|---|---|
| Disabled | `"disabled"` | none | turns shadow maps off with zero shadow atlas memory |
| Low | `"low"` | 256 px | fixed shadow filter |
| Medium (default) | `"medium"` | 256 px | fixed shadow filter |
| High | `"high"` | 512 px | supports Soft shadows (PCSS) |
| Ultra | `"ultra"` | 1024 px | supports Soft shadows (PCSS); larger GPU memory footprint when many shadowed lights are active |

Soft shadows (`"pcss": true`) apply percentage-closer soft shadow filtering (distance-dependent penumbra blur driven by each light's `penumbra` value) only when **Shadows** is **High** or **Ultra**. At **Disabled**, **Low**, or **Medium**, PCSS stays inactive. If a custom Workshop shader uses all ten texture slots or a toon material uses a shading gradient, that material falls back to the fixed shadow filter. Changing either setting in the desktop app restarts a running daemon so scenes reload with the new shadow atlas and shaders.

## Ambient occlusion (SSAO)

**Settings > Ambient occlusion (SSAO)** (`ssao` in `settings.json`) matches Wallpaper Engine's screen-space ambient occlusion setting for lit 3D scene wallpapers:

| Level | `settings.json` | Resolution | Notes |
|---|---|---|---|
| Disabled (default) | `"disabled"` | none | no ambient occlusion passes; a scene whose materials read the scene depth still draws a depth prepass |
| Medium | `"medium"` | half resolution, capped at 1280×720 (720×1280 portrait) | 3 slices, 4 steps |
| High | `"high"` | half resolution, capped at 1280×720 (720×1280 portrait) | 4 slices, 5 steps |
| Ultra | `"ultra"` | uncapped half resolution | 6 slices, 6 steps; adds a world-space normal prepass buffer for smoother shading |

SSAO applies to lit 3D scenes only; 2D orthographic scenes ignore it and allocate no extra buffers. Because it adds a depth prepass and screen-space occlusion passes, Wallpaper Engine recommends a desktop graphics card when it is enabled. Changing this setting in the desktop app restarts a running daemon so active scenes reload with the updated shaders. If the GPU has no memory for these buffers, the scene plays without ambient occlusion, and its materials read an empty scene depth until it is loaded again.

## Volumetric lighting

**Settings > Volumetric lighting** (`volumetrics` in `settings.json`) is Wallpaper Engine's setting of the same name. It draws the glow that lights leave in the air, in scenes with a light that has **Cast volumetrics** on:

| Level | `settings.json` | Resolution of the glow | Samples along the view, with shadows or a cookie |
|---|---|---|---|
| Disabled | `"disabled"` | none | none |
| Low | `"low"` | an eighth of the screen | 12 |
| Medium (default) | `"medium"` | an eighth of the screen | 24 |
| High | `"high"` | a quarter of the screen | 32 |
| Ultra | `"ultra"` | a quarter of the screen | 48 |

Point, spot, cookie and directional lights can glow; tube lights cannot, as in Wallpaper Engine. Shadow shafts need **Shadows** to be on. Scenes without such a light use no extra memory. Changing this setting in the desktop app restarts a running daemon.

## Reflections

**Settings > Reflections** (`reflection` in `settings.json`, on by default) matches Wallpaper Engine's reflection toggle for scene wallpapers:

- **Enabled** (`true`, default): scenes with reflective materials lazily allocate a full-resolution mipmapped framebuffer (`_rt_MipMappedFrameBuffer`) for roughness-blurred screen-space reflections and a vertically mirrored reflection target (`_rt_Reflection`) for legacy `generic2` reflective materials. Scenes without reflective materials allocate neither target.
- **Disabled** (`false`): forces `REFLECTION` off on scene materials so reflective shaders skip reflection sampling and allocate zero extra GPU memory or reflection passes. Changing this setting in the desktop app restarts a running daemon so active scenes reload with the updated shaders.

## Process priority

**Settings > Process priority** (`process_priority` in `settings.json`) matches Wallpaper Engine's setting of the same name:

| Level | `settings.json` | Behavior |
|---|---|---|
| Normal (default) | `"normal"` | leaves the daemon at the priority it was launched with |
| Below normal | `"belownormal"` | sets the daemon to nice 10 (or leaves it lower if already at nice 10 or above) with `setpriority` before starting threads or helper processes, so video, sound, audio capture and web helpers inherit the lower priority |

**Normal** never raises priority above the launch value, which would require extra privileges. Changing this setting in the desktop app restarts a running daemon so switching from **Below normal** back to **Normal** takes effect. If `setpriority` fails, the daemon logs a warning to stderr and keeps running.

## Pause when VRAM is exhausted

**Settings > Pause when VRAM is exhausted** (`pause_vram` in `settings.json`, off by default) checks device-local GPU video memory roughly every 2 seconds and unloads active wallpapers' GPU resources, offscreen pictures, web helpers, and sound when VRAM is nearly full, without stopping the daemon or breaking CLI/IPC commands:

- **Unload**: when usage reaches **95%** of the reported budget/total, or less than **256 MiB** remains. A single non-blocking desktop notification is sent via `notify-send` if installed (one per exhaustion episode, matching Wallpaper Engine's alert text; ignored silently if `notify-send` is missing).
- **Reload**: once usage drops to **85%** or less **and** at least **512 MiB** remains with room for the unloaded wallpapers (with a retry backoff if the estimate was skewed by another app freeing memory).

It queries `VK_EXT_memory_budget` on the open Vulkan device when advertised, and falls back to Linux DRM sysfs (`mem_info_vram_used` / `mem_info_vram_total` under `/sys/class/drm/card*/device/`) for the matching vendor and device IDs. Nothing is polled when the setting is off. If neither source is available (or total budget is zero), wallpapers are never unloaded falsely. Warnings are logged to stderr on unload and recovery, and `rust-lwpe status` keeps the active wallpaper IDs while reporting `vram_paused` (plus `(paused: VRAM exhausted)` in text output). Any wallpaper requested while VRAM is exhausted is checked and loaded once memory recovers. It is inactive in `rust-lwpe run --window` mode.

## Mouse

Scenes that react to the mouse get the pointer position and the left button while the pointer is over bare desktop, scenes with camera parallax shift their layers by depth as the pointer moves, and scene scripts get hover, press, release, click and drag events on their layers, so buttons and sliders work. Over a window, they keep the last position. The **Mouse** option (on by default) turns this off for that wallpaper; it shows only for scenes that use the mouse. With **Fix for KDE**, the wallpaper never takes mouse input, so desktop icons and clicks keep working.

## Particles and playback rate

Scenes with particle systems, such as snow, dust or sparks, get a **Particles** option (on by default), as in Wallpaper Engine. Turned off, the scene skips its particle systems when it loads, so they are never simulated or drawn. Sleepy Anya (2818536820) loads 6 layers with particles and 3 without.

**Playback rate** (10 to 200, 100 by default) speeds a scene or a video wallpaper up or slows it down. A video's own sound keeps its normal speed.

## Playback rules

The **Playback** settings decide what the wallpaper does while another app needs the screen or the speakers, like Wallpaper Engine's playback settings. Each of these situations has its own choice:

| Situation | Default | `settings.json` key |
|---|---|---|
| Other app focused | Keep running | `playback_focused` |
| Other app maximized | Pause | `playback_maximized` |
| Other app fullscreen | Stop | `playback_fullscreen` |
| Other app playing audio | Mute | `playback_audio` |
| Laptop on battery | Keep running | `playback_battery` |
| Display asleep | Stop (free memory) | `playback_sleep` |

The choices are:

- **Keep running** (`"play"`) changes nothing.
- **Mute** (`"mute"`) silences the wallpaper. It keeps playing, so its sound continues from the right place when the situation ends.
- **Pause** (`"pause"`) keeps everything in memory but stops it: no frames are drawn, and the wallpaper's processes are frozen. When the situation ends, everything continues from where it stopped, including a sound track mid-way through.
- **Stop (free memory)** (`"stop"`) unloads the wallpaper, so its memory, its GPU memory and its video, sound, audio capture and web helper processes are all freed. When the situation ends, the wallpaper loads again and starts over; the scenes, videos and web wallpapers tried so far took 0.1 to 0.8 seconds. In one test, the 8K video scene 3648491942 went from 470 MB of memory and 260 MB of GPU memory to 19 MB and none, and Persona (2955378002) freed 1.8 GB of GPU memory.

With more than one screen, **Apply to** (`playback_screens`) sets where the window rules look. **Each screen** (`"each"`, the default) applies them per screen, so a fullscreen game on one screen stops only the wallpaper there; a mirrored or extended group pauses or stops only when every screen in it would. **All screens** (`"all"`) applies a window on any screen to every wallpaper. Display asleep always applies per screen; a mirrored or extended group stops or pauses only when every screen in it is asleep.

When several situations apply at once, the strongest choice wins, in the order above. For audio, every 2 seconds rust-lwpe listens to the other apps' audio streams for a moment, and the situation lasts until 5 seconds after they go quiet. Apps with an `"audio"` application rule set to `"play"` are left out. A stream that is open but silent, such as an idle voice chat, does not count.

A laptop counts as on battery when its charger is unplugged; rust-lwpe checks every 5 seconds, and only when this rule is not **Keep running**. Display asleep is detected through KWin's DPMS protocol on Plasma 6, Hyprland and Sway IPC sockets, and `/sys/class/drm` connector DPMS elsewhere, without taking exclusive `zwlr_output_power_v1` control. The window situations need `wlr-foreign-toplevel-management` (Hyprland, Sway) or Plasma's window management protocol (KDE Plasma 6); on other compositors they do nothing. Settings saved by earlier versions keep their meaning: the old fullscreen choice and its mute option become **Other app fullscreen**, and turning off the old automatic mute becomes **Keep running** for audio.

### Application rules

**Settings > Application rules** (`application_rules` in `settings.json`) overrides playback rules for matching apps. Each entry is an object:

```json
{ "app": "firefox", "condition": "maximized", "action": "play" }
```

- `app`: case-insensitive substring matched against a mapped window's `app_id` (from `wlr-foreign-toplevel-management` or Plasma's `org_kde_plasma_window.app_id_changed`), an audio stream name (`"audio"`), or a running process's `/proc/<pid>/comm` and `/proc/<pid>/exe` basename (`"running"`), trimmed, up to 256 bytes; entries with empty values or control characters are skipped.
- `condition`: `"running"`, `"focused"`, `"maximized"`, `"fullscreen"`, or `"audio"`. `"maximized"` and `"fullscreen"` match application rules even while unfocused (global playback rules remain focus-gated). `"audio"` matches uncorked, unmuted PulseAudio/`pipewire-pulse` sink inputs via `pactl` (application name, process binary, or application id), including apps without a window; open but silent streams count, and an app still counts for 3 seconds after its stream stops. `"running"` also polls Linux `/proc` every 2 seconds (only when at least one `"running"` rule is configured) to match headless or background processes without a window, skipping kernel threads, zombies, and `rust-lwpe`'s own helper processes.
- `action`: `"play"`, `"mute"`, `"pause"`, `"stop"`, `"loadwallpaper"`, `"loadplaylist"`, or `"loadprofile"`. The three `load*` actions require a `file` field (wallpaper id or folder path up to 512 bytes, saved playlist name, or saved profile name). Load overrides are runtime-only (they never overwrite `screens.json`, `playlists`, or `wallpapers/<id>.json`) and restore the previous setup when the rule stops matching.
- Up to 64 rules are loaded; invalid entries are skipped.

Rules follow **Apply to** (`playback_screens`: per screen for `"each"`, across all screens for `"all"`). For each window, the first matching rule for an active condition (`focused`, `maximized`, or `fullscreen`) replaces that condition's global default on that window (so `"play"` can exempt an app from global `"pause"` or `"stop"`). The first matching `"running"` rule for each window and the first matching `"audio"` rule for each playing stream name add their action on top (`"play"` on `"audio"` exempts that app from the global `audio` rule: its sound no longer mutes, pauses or stops the wallpaper, while other apps still do). System-wide rules (`audio`, `battery`, `sleep`) fold in with `max`, and the strongest action wins across all windows (`play < mute < pause < stop`). Load rules run independently: the first matching `load*` rule picks what is shown (`loadprofile` applies globally across screens; `loadwallpaper` and `loadplaylist` follow `playback_screens`), while playback rules decide whether it runs. Manual `pause` and `mute` still apply on top.

## KDE Plasma
Plasma 6 supports `wlr-layer-shell`, but its desktop covers the background layer and hides the wallpaper. Turn on **Fix for KDE** in the app's settings, or pass `--layer bottom`, to draw on the bottom layer instead. Desktop icons are then covered. GNOME does not support `wlr-layer-shell`, so rust-lwpe does not run there.

## Configuration

| Variable | Default |
|---|---|
| `RUST_LWPE_WORKSHOP` | `steamapps/workshop/content/431960` in the Steam library found as described in [Wallpaper Engine folder](#wallpaper-engine-folder) |
| `RUST_LWPE_ASSETS` | `steamapps/common/wallpaper_engine/assets` in the same library |
| `RUST_LWPE_GPU=discrete` | use the discrete GPU instead of the integrated one |

Saved settings live in `~/.config/rust-lwpe/settings.json` (`fix_for_kde`, `override_wallpaper`, `show_tray_icon`, `fps`, `output`, `discrete_gpu`, `pause_vram`, `post_processing` (`"disabled"`, `"enabled"`, `"ultra"` or `"displayhdr"`), `resolution` (`"full"`, `"half"` or `"auto"`), `msaa` (`"none"`, `"x2"`, `"x4"` or `"x8"`), `shadows` (`"disabled"`, `"low"`, `"medium"`, `"high"` or `"ultra"`), `pcss` (`true` or `false`), `ssao` (`"disabled"`, `"medium"`, `"high"` or `"ultra"`), `volumetrics` (`"disabled"`, `"low"`, `"medium"`, `"high"` or `"ultra"`), `reflection` (`true` or `false`, default `true`), `process_priority` (`"normal"` or `"belownormal"`), `media_blocklist` (array of MPRIS player names to ignore), `audioinputdevice`, `audioinputvolume` (`0` to `200`, default `50`), `audioinputthreshold` (`0` to `10`, default `0`), `wallpaper_engine`, `muted`, `audio_output_device` (PulseAudio/PipeWire sink name, or `null` for default), the six `playback_` keys, `playback_screens`, `application_rules`, `hotkeys` (see [Global hotkeys](#global-hotkeys)), `keys` (the app's keys, see [Keyboard](#keyboard)), and `displays`, which maps a monitor's make and model to `{"mode": "own"}`, `{"mode": "duplicate", "of": "<make> <model>"}` or `{"mode": "extend", "of": "<make> <model>"}`, with optional `"muted": true` and, on `duplicate` entries, `"flip": true`; a split monitor also has `"split"`, either `{"cols": 2, "rows": 1}` or a line `{"direction": "vertical", "position": 0.3, "first": ..., "second": ...}`, whose sides are again lines, or left out for a region); command-line flags override them. The wallpaper each monitor plays is kept in `~/.local/state/rust-lwpe/screens.json`. Recent wallpapers for the tray menu live in `~/.local/state/rust-lwpe/recent.json`. Saved profiles live under `~/.config/rust-lwpe/profiles/<name>.json`. Saved local presets live under `~/.config/rust-lwpe/presets/<id>/<name>.json`. A wallpaper's changed options live in `~/.config/rust-lwpe/wallpapers/<id>.json` and apply the next time it plays. The same file holds `_scaling` (`"fill"`, `"fit"`, `"stretch"`, `"center"` or `"free"`), `_position`, `_x` and `_y` (0 to 100), `_zoom` (0 to 200), `_bars` (`"black"` or `"edge"`), `_mouse` (`false` turns the mouse off), `_particles` and `_audio` (`false` turns particles or audio reactivity off), `_volume` (0 to 100), `_rate` (a scene's or video's **Playback rate**, 10 to 200, 100 by default), `_flip`, `_color`, `_brightness`, `_contrast`, `_saturation` and `_hue` (0 to 100), `_filter` (a filter's file name, such as `"lutx32_amber"`), `_filter_amount` (0 to 100) and `_sound` (the custom sound's full path).

By default only the boot GPU's Vulkan driver is loaded and implicit Vulkan layers are off. Setting `VK_LOADER_DRIVERS_SELECT` or `VK_LOADER_LAYERS_DISABLE` yourself overrides that.
