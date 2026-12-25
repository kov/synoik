<!-- SPDX-License-Identifier: GPL-3.0-only -->

# Layer shell in a GNOME shell

`zwlr_layer_shell_v1` version 5 is implemented: smithay carries the protocol and the per-output
`LayerMap`, `src/handlers/layer_shell.rs` the lifecycle, `src/layer/` the mapped surface, and
`State::update_keyboard_focus` / `Synoik::contents_under` / the render path place it. Sandboxed
(security-context) clients do not see the global.

GNOME has no layer shell: neither mutter nor gnome-shell `main` mentions it (checked 2026-12-25).
There is no upstream behaviour to port, so the rules below are ours. Tests: `src/tests/layer_shell.rs`
and `vulkan_*layer*` in `src/tests/vulkan_render.rs`.

## Where each layer goes

Front to back: lock screen, modal dialogs, screenshot UI, switcher, OSD, **`Overlay`**, our panel and
its popovers, notification banner, dock, the overview's controls, **`Top`**, windows, **`Bottom`**,
**`Background`**. Over a fullscreen window, `Top` drops below the windows.

- **`Overlay` covers all the shell's resting chrome**, because that is what the layer means: an area
  selector has to reach the panel. The input half is `Synoik::chrome_under` — every pointer path that
  tests panel, popover, banner, dock or overview widgets goes through it rather than `output_under`,
  so chrome is never visible but dead, or covered but live. A new chrome hit test must do the same.
- An open popover still holds the pointer. A press on an `Overlay` surface over it closes it.

## The overview and App Exposé

- **`Top` surfaces fade out as they open**, with the panel's background. From the moment they start
  to open the surfaces are inert: no pointer, no keyboard, and a menu's popup grab ends. Their
  exclusive zone stays, so nothing reflows.
- **A `Top` surface with `Exclusive` keyboard interactivity stays**: it is a launcher or a prompt the
  user is in the middle of. `Overlay` surfaces stay too. An on-demand launcher that should open over
  the overview belongs on `Overlay`.

## Keyboard focus

- Mapping an on-demand surface focuses it on `Top` and `Overlay` only. The layers under the windows
  are the desktop, and must not take the keyboard from a window.
- Opening the overview or App Exposé ends on-demand focus, or type-to-search would go to the client.
- `Exclusive` on `Top` and `Overlay` always wins, as the protocol requires.

## No layer rules

There is no per-surface configuration. Blur comes from the client, through
`ext-background-effect-v1`. Hiding a surface from screencasts has no equivalent; if it is wanted, it
is a setting of its own.

## Open

- **A client's top bar is placed under our panel.** `LayerMap::arrange` starts from the whole output
  and `compute_working_area` (`src/layout/workspace.rs`) adds the panel's strut afterwards, so a 30px
  bar sits at y=0 and leaves a 30px dead strip under the panel. The strut has to be reserved inside
  the layer map, before it places anything.
- **Never run against real clients.** Wanted: a bar (waybar), a launcher (fuzzel), a region picker
  (slurp), a wallpaper (swaybg) and an on-screen keyboard (wvkbd), at 1× and a fractional scale, on
  two displays, across an unplug.
