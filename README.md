# keyview

Shows the key bindings of your Steam games in a browser, and updates live when you change them in the game.

## Use

Copy `keyview.exe` to any 64-bit Windows PC with Steam and run it. Nothing to install; it opens your browser.
`keyview --help` lists the options. `--host 0.0.0.0` makes it reachable from a tablet or phone on your network.

`keyview --service` makes it start hidden whenever you sign in to Windows, listening on all network addresses on
port 7878. It copies itself to `%LOCALAPPDATA%\keyview` and adds an entry under the user's `Run` registry key, so it
needs no administrator rights. Run it again from a newer exe to update. `keyview --remove-service` undoes it.

## Build

`cargo build --release` produces `target/release/keyview.exe`, with the web page embedded and the C runtime linked in.

## Supported games

**Enshrouded** (keyboard & mouse). Reads `<Steam>/userdata/<account>/1203620/remote/user_settings.json`.

- That file only holds bindings that differ from the preset, so the defaults ship in
  `src/games/enshrouded_defaults.txt`. They come from a published guide for 1.0; fix them there if a patch changes them.
- The format of changed bindings was derived from type information in `enshrouded.exe`, not from a real customized file.

To add a game, implement the `Game` trait (`src/games/mod.rs`) and add it to `ALL`.
