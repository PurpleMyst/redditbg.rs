redditbg
========

A Windows tray app that rotates your wallpaper hourly using SFW images from
[Wallhaven](https://wallhaven.cc/). No account or API key is required.

Usage
-----

Run `redditbg.exe` from the [latest release](https://github.com/PurpleMyst/redditbg.rs/releases/latest),
or build it with `cargo build --release` and run `target/release/redditbg.exe`.
To start it on sign-in, put a shortcut to the executable in `shell:startup`.

Use the tray menu to change the wallpaper now, copy it to the clipboard, or quit.
Cached images work offline. If the cache is empty and Wallhaven is unreachable,
the app keeps your current wallpaper.

Upgrading from the Reddit version? Existing cached wallpapers still work.
`subreddits.txt` is no longer used.
