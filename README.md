# DeckHand

![icon](assets/icon.png)

A small Rust system-tray app that drives an Elgato Stream Deck (15-key), a
Mirabox N1 (sold as the ActionRing stream dock) and Soomfon's 15-key and 10-key
controllers **without their makers' software**. All of them can be plugged in
at once, each with its own layout. Keys are set up in a plain `config.toml`. Each key gets a
label, a colour, an icon and an action: a hotkey, typed text, or a program to launch.

The default layout covers cut/copy/paste, undo/redo and screen capture (snip,
full screen, window, record).

![A Mirabox N1 (left) and a Stream Deck (right), both driven by DeckHand with the default layouts](assets/decks.jpg)

## Features

- Icons from your own PNG/JPG files, or from the built-in Windows *Segoe Fluent Icons* font
- Edit `config.toml` while it runs and the deck redraws instantly
- A clock, the date and the local weather on a screen strip (N1, either Soomfon)
- System tray menu: edit config, open icons folder, reload, view log,
  pause, **Start with Windows**, quit
- Reconnects automatically if the deck is unplugged
- Single instance
- Can be controlled from other programs (`--pause`, `--resume`, `--quit`, `--status`),
  so another app can borrow the deck. See [CONTROL.md](CONTROL.md)

## Build

Needs Rust (MSVC toolchain) on Windows.

```powershell
cargo build --release
Copy-Item target\release\deckhand.exe DeckHand.exe
.\DeckHand.exe
```

Quit the Elgato Stream Deck app first, because only one program can own the device.
`cargo run` gives a debug build with a console window, which helps when debugging.

## Configuring keys

Keys are numbered 0–14, left to right and top to bottom:

```
 0  1  2  3  4
 5  6  7  8  9
10 11 12 13 14
```

```toml
[[button]]
key = 8
label = "My Thing"
color = "#1abc9c"
icon = "icons/mything.png"      # or: glyph = "E722"
action = { type = "hotkey", keys = "ctrl+shift+s" }
# { type = "text", text = "hello" }   { type = "run", command = "notepad" }
```

Hotkeys can combine `ctrl`, `shift`, `alt` and `win` with letters, digits,
`f1`–`f24`, `printscreen`, `enter`, `tab`, `esc`, `delete`, the arrow keys and so on,
and the media keys `volumeup`, `volumedown`, `mute`, `playpause`, `nexttrack`,
`prevtrack` and `stop`.

## Mirabox N1 (ActionRing)

The N1 has 15 keys in five rows of three, a strip of screen above them in three
segments, a knob that turns and presses, and two side buttons. Its part of
`config.toml` is under `[n1]`:

```
 0  1  2
 3  4  5
 6  7  8
 9 10 11
12 13 14
```

```toml
[n1]
brightness = 70                 # optional; the Stream Deck's otherwise

[[n1.button]]                   # same settings as a Stream Deck key
key = 0
label = "Play/Pause"
glyph = "E768"
action = { type = "hotkey", keys = "playpause" }

[n1.knob]                       # left/right run once per click turned
label = "Volume"                # shown on the strip over the knob
glyph = "E767"
left = { type = "hotkey", keys = "volumedown" }
right = { type = "hotkey", keys = "volumeup" }
press = { type = "hotkey", keys = "mute" }

[n1.side.a]                     # the side buttons: a, then b
label = "Switch"                # shown on the strip over the button
glyph = "E8AB"
action = { type = "hotkey", keys = "alt+tab" }

[n1.side.b]
action = { type = "hotkey", keys = "win+d" }   # no label: the strip says "Win+D"
```

The strip above the keys shows what the side buttons and the knob do, one
segment over each, and lights up while its button or the knob is held down.
A side button can also be just its action (`a = { type = "hotkey", keys = "alt+tab" }`),
and `[[n1.strip]]` with `segment = 0..2` gives a segment a picture of its own.

Out of the box the N1 runs as a number pad with its own pictures. DeckHand
switches it into PC mode and keeps talking to it every two seconds, as it needs;
when DeckHand quits or pauses, the deck goes back to its own mode by itself.
Close the maker's Stream Dock / VSD Craft app first, as with Elgato's.

## Soomfon 15-key controller

The Soomfon is the N1's panel turned on its side: 15 keys in three rows of five,
numbered like the Stream Deck's, with a strip of screen down the right-hand side
in three segments (0 top, 1 middle, 2 bottom). It has no knob or side buttons,
and the strip only shows pictures: tapping it does nothing. Its part of
`config.toml` is under `[soomfon]`:

```
 0  1  2  3  4
 5  6  7  8  9
10 11 12 13 14
```

```toml
[soomfon]
brightness = 70                 # optional; the Stream Deck's otherwise

[[soomfon.button]]              # same settings as a Stream Deck key
key = 0
label = "Cut"
glyph = "E8C6"
action = { type = "hotkey", keys = "ctrl+x" }

[[soomfon.strip]]               # a segment of the strip
segment = 0
show = "clock"
```

DeckHand turns the pictures and renumbers the keys to suit the way it sits, and
keeps it in PC mode the same way as the N1.

## Soomfon 10 (10 keys, 4 knobs)

The Soomfon 10 has 10 keys in two rows of five, a long touchscreen under them in
four segments, and four knobs under that, one below each segment. Its part of
`config.toml` is under `[soomfon10]`:

```
 0  1  2  3  4
 5  6  7  8  9
[ 0  ][ 1  ][ 2  ][ 3  ]     screen segments
 (0)   (1)   (2)   (3)       knobs
```

```toml
[soomfon10]
brightness = 70

[[soomfon10.button]]            # same settings as a Stream Deck key
key = 0
label = "Play/Pause"
glyph = "E768"
action = { type = "hotkey", keys = "playpause" }

[[soomfon10.dial]]              # a knob: dial = 0..3, left to right
dial = 0
label = "Volume"                # shown on the segment over the knob
glyph = "E767"
left = { type = "hotkey", keys = "volumedown" }   # once per click turned
right = { type = "hotkey", keys = "volumeup" }
press = { type = "hotkey", keys = "mute" }        # pushed in, or its segment tapped
```

Each segment shows what the knob under it does and flashes when the knob is
pushed or the segment tapped (the deck reports no release). With no label it
names the action. `[[soomfon10.strip]]` with `segment = 0..3` gives a segment a
picture of its own, or a clock, the date or the weather (below).

## Clock, date and weather on the strip

A `[[soomfon.strip]]`, `[[soomfon10.strip]]` or `[[n1.strip]]` segment with
`show` set keeps itself up to date:

- `show = "clock"`: the time, with AM/PM under it. `format = "%H:%M"` gives a
  24-hour clock (any [strftime](https://docs.rs/chrono/latest/chrono/format/strftime/) format works).
- `show = "date"`: the day of the month, with the weekday and month under it.
- `show = "weather"`: the temperature and the conditions, in a colour to match.

The weather comes from [Open-Meteo](https://open-meteo.com/) (free, no key)
every 15 minutes, for the place under `[weather]`:

```toml
[weather]
place = "Wendell, ID"           # "Town, ST" or "Town, Country"
# latitude = 42.78              # or the position itself
# longitude = -114.70
# celsius = true                # °F otherwise
```

The log says which place it found. Change `[weather]` and the weather is
fetched again straight away.

## Icon

The app icon is generated by `cargo run --bin make_icon`, which writes
`assets/icon.png` and `assets/icon.ico`.
