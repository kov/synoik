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

`src/stacking.rs` holds the order of what clients draw. Drawing and the pointer take it from there, and
the keyboard goes to the prompt that is on top in it.

Front to back: lock screen, modal dialogs, screenshot UI, switcher, OSD, **`Overlay`**, our panel and
its popovers, notification banner, dock, the overview's controls, **`Top`**, windows, **`Bottom`**,
**`Background`**. The previews of the overview and App Exposé, their close buttons and the thumbnail
strip count as windows here: they are below `Top`.

- **Over a fullscreen window, the bars of `Top` drop below the windows, and its prompts stay.** A prompt
  is a surface with `Exclusive` keyboard interactivity: a launcher or a password dialog. It is raised for
  drawing, the pointer and the keyboard together, because the protocol gives it the keyboard, and keys
  must not go to something unseen.
- Of several prompts on one layer, the one on top has the keyboard.
- **`Overlay` covers all the shell's resting chrome**, because that is what the layer means: an area
  selector has to reach the panel. The input half is `Synoik::chrome_under` — every pointer path that
  tests panel, popover, banner, dock or overview widgets goes through it rather than `output_under`,
  so chrome is never visible but dead, or covered but live. A new chrome hit test must do the same.
- **Below `Overlay` too, what is drawn on top takes the pointer.** `Synoik::contents_under` stops at the
  panel and the dock before it asks a `Top` surface, and a preview or its close button gives way to one
  (`Synoik::is_sticky_obscured_under`).
- An open popover still holds the pointer. A press on an `Overlay` surface over it closes it.

## Space at the top

Our panel's strut goes to the layer map (`LayerMap::set_reserved_top`, from `compute_working_area`),
which reserves it before it places anything: a client's top bar sits under the panel, and the
windows start under the bar. The panel's height follows the font and Large Text, and
`Synoik::publish_style` moves the strut with it. A surface with exclusive zone `-1` gets the whole
output, as the protocol requires — a wallpaper has to reach under the panel. The strut does not follow the panel's
slide over a fullscreen window, or every bar would be reconfigured each time.

## The overview and App Exposé

- **`Top` surfaces fade out as they open**, with the panel's background. From the moment they start
  to open the surfaces are inert: no pointer, no keyboard, and a menu's popup grab ends. Their
  exclusive zone stays, so nothing reflows. A bar behind a fullscreen window stays hidden throughout.
- **`Bottom` and `Background` surfaces are inert too** (`Synoik::is_layer_surface_inert`). They are the
  desktop: the overview shows them small with their workspaces, and App Exposé covers them.
- **A `Top` surface with `Exclusive` keyboard interactivity stays**: it is a launcher or a prompt the
  user is in the middle of. `Overlay` surfaces stay too. An on-demand launcher that should open over
  the overview belongs on `Overlay`.

## Keyboard focus

- Mapping an on-demand surface focuses it on `Top` and `Overlay` only. The layers under the windows
  are the desktop, and must not take the keyboard from a window.
- Opening the overview or App Exposé ends on-demand focus, or type-to-search would go to the client.
- `Exclusive` on `Top` and `Overlay` wins over windows and other surfaces' menus, as the protocol
  requires. The shell's own modes come before it. A prompt on a display that is not in use gets the
  keyboard once the user goes there.
  A menu opened beside a prompt does not get the keys.
- A window's lock or confinement of the pointer lasts only while it has the keyboard, as in mutter, so a
  prompt over a game can be reached. A layer surface, which may never get the keyboard, keeps its own
  unless a prompt or the shell has it.
- A client's popup grab is given only to a surface that has the input, by the same function that places
  the focus (`Synoik::wanted_keyboard_focus`).

## No layer rules

There is no per-surface configuration. Blur comes from the client, through
`ext-background-effect-v1`. Hiding a surface from screencasts has no equivalent; if it is wanted, it
is a setting of its own.

## Open

- **A client's wallpaper is missing from the overview's backdrop, the thumbnails and App Exposé**, which
  draw GNOME's picture. Backlog. Closing it needs a blur source that changes with the client's commits;
  weigh that cost against `foundation.md` first.

- **An on-screen keyboard covers the overview's dock.** `Overlay` surfaces stay up over the overview, so a
  client's keyboard hides the dock and the lower part of the previews; the overview does not make room.

## Tried with real clients

On 2026-12-26, in a VM: waybar 0.15.0, fuzzel 1.14.0, slurp 1.5.0, swaybg 1.2.2 and wvkbd a7a1d7f. On one
display at scales 1, 1.25, 1.5 and 2, in a session on the seat. On two displays, with one at 1.5, across an
unplug and replug of each, with the headless backend. Placement, clicks, keyboard focus over a fullscreen
window and in the overview, and region selection over the panel follow the rules above.

Not tried: a second display on a real seat, touch, and what a client that commits every frame costs.
