# Deliberate exceptions

Places where synoik does something that GNOME, a protocol or its own rules would not lead a reader to
expect, on purpose. A [design review](README.md) checks that each entry is still true and asks which are
missing.

This is the index of the differences that change behaviour across a subsystem. The reasons, and the
smaller differences, are in the port document named. An entry says what pins it. **No test** is an honest
answer, and a standing question for the next review. What is merely unfinished is a backlog item.

## Workspaces and the overview

- **Each display has its own workspaces**, and a workspace key means the display under the pointer. GNOME
  has one list for all. `docs/fork/dynamic-workspaces-divergence.md` §4, `docs/fork/multi-display.md`.
  *Pinned by* `a_workspace_switch_lands_on_the_display_under_the_pointer`.
- **The thumbnail strip is always shown.** GNOME hides it at two workspaces. Same document, §2.
  *Pinned by* `thumbnail_strip_is_shown_at_every_workspace_count`.
- **Empty workspaces are closed by hand.** GNOME removes them. Same document, §3.
  *Pinned by* `move_to_workspace_by_idx_leaves_the_emptied_workspace_in_place` and
  `the_workspace_menu_closes_an_empty_workspace`.
- **The keyboard changes hands when a workspace switch lands**, not when it starts, so keys typed during
  it go to the window being left. `docs/fork/workspace-switch-focus-divergence.md`.
  *Pinned by* `a_workspace_switch_holds_its_focus_change_until_it_settles` and
  `a_key_during_a_switch_goes_to_the_window_being_left`.
- **A workspace that a switch only passes over keeps its size.**
  `docs/fork/workspace-inactive-scale-divergence.md`.
  *Pinned by* `a_switch_that_skips_workspaces_leaves_their_size_alone`.
- **A switch slides one continuous row, blurred by its speed.** `docs/fork/workspace-switch-motion-blur.md`.
  *Pinned by* `a_keyboard_workspace_switch_is_smeared_by_how_fast_it_moves`.
- **Thumbnails can be dragged to reorder workspaces, and the strip and the app grid's row are one row.**
  `docs/fork/dynamic-workspaces-divergence.md` §2b.
  *Pinned by* `overview_dragging_a_thumbnail_reorders_the_workspaces` and
  `the_workspace_row_closes_and_reorders_in_the_app_grid_too`.
- **The search entry rests collapsed.** `docs/fork/overview-port.md`.
  *Pinned by* `overview_search_entry_rests_collapsed_and_expands_on_typing`.
- **The dash is also a dock.** Both draw one `Dash`. `docs/fork/dock-divergence.md`.
  *Pinned by* `the_dock_hit_tests_the_same_dash_as_the_overview`.

## Switchers and capture

- **`switch-group` lists the application's windows**, with no row of applications, and its second chord
  keeps to this workspace. `docs/fork/alt-tab-port.md`.
  *Pinned by* `switch_group_walks_the_current_apps_windows_as_a_window_switcher` and
  `alt_above_tab_switches_the_apps_windows_on_this_workspace_only`.
- **Each switcher previews what it would raise.** The raise is in drawing order only. A selection on
  another workspace really switches there, and Escape goes back.
  *Pinned by* `a_switcher_shows_what_it_would_raise_and_puts_it_back_on_escape` and
  `the_switcher_previews_another_workspace_and_gives_it_back`.
- **The screenshot UI can take every display, and can wait.** `docs/fork/screenshot-ui-port.md`.
  *Pinned by* `all_displays_takes_every_display_and_a_press_narrows_it` and
  `arming_a_delayed_capture_does_not_answer_its_caller`.

## Panel and layer surfaces

- **The clock is at the far right.** `docs/fork/panel-status-port.md`.
  *Pinned by* `panel_clock_sits_right_of_the_status_indicators`.
- **The panel slides off over a fullscreen window**, where GNOME hides it at once.
  *Pinned by* `panel_slides_away_with_the_switch_onto_a_fullscreen_workspace`.
- **Layer shell is supported, which GNOME does not do.** `Overlay` goes above our panel and dock, a `Top`
  bar goes below the panel and fades out with the overview. `docs/fork/layer-shell.md`.
  *Pinned by* `an_overlay_surface_takes_the_pointer_from_the_panel`, `a_top_bar_goes_below_our_panel`,
  `a_top_layer_bar_is_inert_in_the_overview` and
  `vulkan_a_top_layer_bar_fades_out_as_the_overview_opens`.

## Sessions

- **The name of a closed window in a saved session can be claimed again.**
  `docs/fork/session-management-port.md`. *Pinned by* `a_dead_toplevels_name_can_be_claimed_again`.

## Lock and accessibility

- **A locked shield that loses its unlock channel stays locked and asks for another.** GNOME's dialog
  stays on the dead one. `docs/fork/lock-screen-port.md`.
  *Pinned by* `losing_the_unlock_channel_keeps_the_lock_and_recovers_it`.
- **`SetActive(false)` raises a locked shield without a password**, for any client on the session bus. It
  is GNOME's own behaviour, inherited on purpose. Same document. *No test.*
- **A modifier that Slow Keys holds back never reaches the clients.** mutter filters after the keyboard
  state has changed, so there it does. `docs/fork/a11y-port.md`.
  *Pinned by* `slow_keys_deliver_only_a_key_held_past_the_delay`.

## The code's own rules

- **Seven calloop timers are not on the compositor's clock.** Each has an `#[allow]`;
  `clippy.toml` gives the reasons and refuses the rest. *Pinned by* the clippy gate.
- **Vulkan calls have no reason written.** The contract of a call into `ash` is the specification, and the
  validation layer is the checker. In `synoik-vk` and `src/render_helpers/vulkan/` an `#![allow]` says so.
  A block there that does anything else (a system call, a copy, a descriptor taken over) does give its
  reason, but only a reader checks that. *Pinned by* the clippy gate everywhere else.
