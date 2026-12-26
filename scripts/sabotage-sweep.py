#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-only
#
# Copyright (C) 2026 Gustavo Noronha Silva <gustavo@noronha.dev.br>
"""Break the code on purpose, and report which breakages the tests notice.

Each entry below is a small edit that makes the code wrong in a way that matters. It is applied alone
to a clean tree, its witness is run, and the file is put back. RED is the witness catching it.
SURVIVED is a hole. docs/disciplines.md says when an invariant gets an entry.

    scripts/sabotage-sweep.py [--keep] [pattern ...]
    scripts/sabotage-sweep.py --check-targets

A pattern is a substring of an entry's name; with none, every entry runs. The sweep works on the
COMMITTED head, in a git worktree of its own with its own target directory, so uncommitted work is
neither tested nor touched. The worktree is removed at the end; --keep leaves it, and the next sweep
starts from its build.

--check-targets builds nothing. It looks whether each entry's target is in the working tree exactly
once and its witness still exists, which the pre-commit hook asks.

Every witness is first run on the clean tree, and must run and pass there: a witness that skips or was
renamed says nothing. RED prints the assertion that failed, to be read: it should be the one the entry
is about. An edit that does not compile, or a witness that hangs or dies without a panic, is BROKEN.

When an entry moves a bound, it moves it to another finite value. The witness may feed the code an
enormous one, and a bound that is gone takes the machine's memory with it.
"""

import os
import re
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
TREE = ROOT.parent / 'synoik-sabotage'
WITNESS_TIMEOUT = 120

GOOD, FAILED = 'passed', 'failed'

# (what goes wrong, file, what to replace, what with, witness: the test's full path)
SABOTAGES = [
    (
        'the panel takes the pointer from an overlay surface above it',
        'src/synoik.rs',
        '.filter(|(output, pos)| !self.is_overlay_layer_under(output, *pos))',
        '.filter(|_| true)',
        'tests::layer_shell::an_overlay_surface_takes_the_pointer_from_the_panel',
    ),
    (
        "a client's bar is placed over our panel",
        'src/layout/workspace.rs',
        'layers.set_reserved_top(reserved);',
        'layers.set_reserved_top(reserved.min(0));',
        'tests::layer_shell::a_top_bar_goes_below_our_panel',
    ),
    (
        'a bar that has faded out of the overview still takes input',
        'src/synoik.rs',
        """                || Self::fades_in_shell_view(surface, layer))""",
        """                || Self::fades_in_shell_view(surface, layer) && self.is_locked())""",
        'tests::layer_shell::a_top_layer_bar_is_inert_in_the_overview',
    ),
    (
        'a desktop layer that App Exposé covers still takes input',
        'src/synoik.rs',
        """            && (matches!(layer, Layer::Bottom | Layer::Background)""",
        """            && (matches!(layer, Layer::Bottom | Layer::Background) && self.is_locked()""",
        'tests::layer_shell::a_desktop_layer_is_inert_under_app_expose',
    ),
    (
        'a menu keeps its grab when the overview opens',
        'src/synoik.rs',
        """            if !stays {
                self.end_popup_grab();""",
        """            if !stays && self.synoik.is_locked() {
                self.end_popup_grab();""",
        'tests::layer_shell::opening_the_overview_ends_a_bars_popup_grab',
    ),
    (
        'a window is given a popup grab while the shell has the input',
        'src/handlers/xdg_shell.rs',
        """        let allowed = focus.surface() == Some(&root)
""",
        """        let allowed = self.synoik.layout.focus().is_some()
""",
        'tests::layer_shell::a_late_menu_gets_no_grab_from_an_open_shell_view',
    ),
    (
        'a preview takes the click meant for the launcher over it',
        'src/input/mod.rs',
        """            if self.synoik.is_sticky_obscured_under(output, pos) {
                return None;
            }
            return self""",
        """            return self""",
        'tests::layer_shell::a_launcher_takes_the_pointer_from_the_previews_beneath',
    ),
    (
        'a fullscreen window covers a prompt',
        'src/stacking.rs',
        """            Popups(TopPrompts),
            Surfaces(TopPrompts),
            MovedWindow,
            Windows,""",
        """            MovedWindow,
            Windows,
            Popups(TopPrompts),
            Surfaces(TopPrompts),""",
        'tests::layer_shell::a_prompt_goes_over_a_fullscreen_window_and_a_bar_does_not',
    ),
    (
        'a desktop menu takes the click meant for the strip over it',
        'src/stacking.rs',
        """            ThumbnailStrip,
            Popups(Bottom),
            Popups(Background),""",
        """            Popups(Bottom),
            Popups(Background),
            ThumbnailStrip,""",
        'tests::layer_shell::the_peeked_strip_takes_the_pointer_from_a_desktop_menu',
    ),
    (
        'a game keeps the pointer locked under a prompt',
        'src/synoik.rs',
        """        if self.keyboard_focus.surface() == Some(&root) {
""",
        """        if root.is_alive() {
""",
        'tests::layer_shell::a_prompt_frees_the_pointer_from_the_game_beneath',
    ),
    (
        'a menu opened beside a prompt gets its keys',
        'src/handlers/xdg_shell.rs',
        """            && self.synoik.wanted_keyboard_focus().surface() == Some(&root);
""",
        """            && self.synoik.popup_grab.is_some();
""",
        'tests::layer_shell::a_menu_opened_beside_a_prompt_does_not_get_its_keys',
    ),
    (
        'a preview closes under the launcher over it',
        'src/input/mod.rs',
        """        if self.synoik.is_sticky_obscured_under(output, pos) {
            return None;
        }
        let mon""",
        """        let mon""",
        'tests::layer_shell::a_launcher_takes_the_pointer_from_the_previews_beneath',
    ),
    (
        'a tap on the panel leaves App Exposé',
        'src/input/mod.rs',
        """            _ if under.shell_chrome => return true,""",
        """            _ if under.shell_chrome && self.synoik.is_locked() => return true,""",
        'tests::layer_shell::a_touch_on_the_panel_does_not_leave_app_expose',
    ),
    (
        'a poking dock takes the pointer where it draws nothing',
        'src/synoik.rs',
        """self.dash.filter_poke(hit, self.dock.is_poking_on(output))""",
        """self.dash.filter_poke(hit, self.dock.is_poking_on(output) && self.is_locked())""",
        'tests::layer_shell::a_poking_dock_takes_the_pointer_only_where_an_icon_is',
    ),
    (
        'a bar under the dock takes the pointer from it',
        'src/synoik.rs',
        """                || self.dock_hit(output, pos_within_output).is_some())
        {""",
        """                || self.dock_hit(output, pos_within_output).is_some() && self.is_locked())
        {""",
        'tests::layer_shell::the_dock_takes_the_pointer_from_a_bar_beneath',
    ),
    (
        'the panel grows over the windows it reserved room from',
        'src/synoik.rs',
        """                self.reserved_space_changed(&output);
            }
        }
    }""",
        """                self.queue_redraw(&output);
            }
        }
    }""",
        'tests::layer_shell::the_reserved_strip_follows_the_panels_height',
    ),
    (
        'a workspace switch moves the keyboard before it lands',
        'src/synoik.rs',
        'let focus = if switching && holding {',
        'let focus = if switching && holding && self.synoik.is_locked() {',
        'tests::gnome::a_workspace_switch_holds_its_focus_change_until_it_settles',
    ),
    (
        'a remembered size is compared at a precision no configure can carry',
        'src/layout/floating.rs',
        """        let desired_win = Size::<i32, Logical>::from((
            tile.window_width_for_tile_width(desired.size.w).round() as i32,""",
        """        let desired_win = Size::<i32, Logical>::from((
            tile.window_width_for_tile_width(desired.size.w).ceil() as i32,""",
        'tests::gnome::a_window_on_a_fractional_scale_returns_to_its_position',
    ),
    (
        'a saved session can grow the workspace strip',
        'src/layout/monitor.rs',
        'pub const MAX_NUM_WORKSPACES: usize = 36;',
        'pub const MAX_NUM_WORKSPACES: usize = 200;',
        'tests::gnome::a_nonsense_saved_workspace_index_does_not_inflate_the_strip',
    ),
    (
        'a locked shield opens when its unlock channel dies',
        'src/screen_shield.rs',
        """        warn!("the unlock channel died; keeping the lock and asking for a new channel");
""",
        """        self.locked = false;
""",
        'screen_shield::tests::losing_the_channel_keeps_the_lock_and_recovers_it',
    ),
    (
        'the panel over the lock screen follows a window the shield hides',
        'src/synoik.rs',
        """        // The panel over the shield tracks no window: the curtain hides the fullscreen one.
        if self.screen_is_covered() {""",
        """        if self.screen_is_covered() && self.layout.is_overview_open() {""",
        'tests::gnome::the_lock_screen_panel_ignores_a_fullscreen_window',
    ),
    (
        "the lock screen's per-frame tidying ends its other animations",
        'src/ui/lock_screen.rs',
        """            return;
        }
        self.retire_curtain();
    }""",
        """            return;
        }
        self.settle();
    }""",
        'ui::lock_screen::tests::the_per_frame_retirement_does_not_settle_the_other_animations',
    ),
    (
        'a wedged input method holds every key',
        'src/input_method/mod.rs',
        'const UNRESPONSIVE_AFTER: u32 = 3;',
        'const UNRESPONSIVE_AFTER: u32 = 30;',
        'tests::gnome::an_unresponsive_input_method_stops_holding_keys_and_recovers',
    ),
    (
        'a fading element claims to hide what is under it',
        'src/render_helpers/texture.rs',
        'if self.alpha < 1.0 {',
        'if self.alpha < 0.0 {',
        'tests::vulkan_render::vulkan_translucent_texture_element_claims_no_opaque_regions',
    ),
    (
        'a key held for the input method loses the modifiers it was typed with',
        'src/input_method/mod.rs',
        'KeyboardTarget::modifiers(&focus, &seat, self, mods, serial);',
        'KeyboardTarget::modifiers(&focus, &seat, self, keyboard.modifier_state(), serial);',
        'tests::gnome::a_held_back_key_keeps_the_modifiers_it_was_typed_with',
    ),
    (
        'a modifier the input method swallowed stays held in the client',
        'src/input_method/mod.rs',
        'if keyboard.modifier_state() != delivered {',
        'if keyboard.modifier_state() == delivered {',
        'tests::gnome::a_swallowed_modifier_release_does_not_stick_in_the_client',
    ),
    (
        "a program without text input has its keys sent to the input method",
        'src/input_method/mod.rs',
        """        if !active {
            self.forget_client_text_input();
        }""",
        '',
        'tests::gnome::text_input_does_not_outlive_the_focus_it_was_enabled_under',
    ),
    (
        'a key typed at one window is delivered to the next',
        'src/synoik.rs',
        """            self.flush_pending_im_keys();

            if let Some(grab)""",
        """            if let Some(grab)""",
        'tests::gnome::keys_in_flight_go_to_the_window_they_were_typed_at',
    ),
]


def stale(root):
    """What no longer matches the tree, one line for each."""
    problems = []
    for name, file, old, new, witness in SABOTAGES:
        path = root / file
        count = path.read_text().count(old) if path.is_file() else 0
        if count != 1:
            problems.append(f'{name}: its target is in {file} {count} times, not once')
        if old == new:
            problems.append(f'{name}: the edit changes nothing')
        parts = witness.split('::')
        module = root / 'src' / '/'.join(parts[:-1])
        # An inline `mod tests` lives in its parent's file.
        inline = module.parent
        files = [f for m in (module, inline) for f in (m.with_suffix('.rs'), m / 'mod.rs')]
        if not any(f.is_file() and f'fn {parts[-1]}()' in f.read_text() for f in files):
            problems.append(f'{name}: no test {witness}')
    return problems


def git(*args, cwd=ROOT):
    return subprocess.run(['git', *args], cwd=cwd, check=True, capture_output=True, text=True).stdout


def prepare():
    head = git('rev-parse', 'HEAD').strip()
    if TREE.exists():
        # Only ever reuse a tree that this script made and left clean.
        if git('rev-parse', '--show-toplevel', cwd=TREE).strip() != str(TREE):
            sys.exit(f'{TREE} is not a worktree of ours')
        if git('status', '--porcelain', '--untracked-files=no', cwd=TREE).strip():
            sys.exit(f'{TREE} has changes; look at them, then remove it with git worktree remove')
        git('checkout', '--detach', head, cwd=TREE)
    else:
        git('worktree', 'add', '--detach', str(TREE), head)
    return head


def build():
    """The test binary, or None when the tree does not compile."""
    env = dict(
        os.environ,
        CARGO_TARGET_DIR=str(TREE / 'target'),
        CARGO_PROFILE_DEV_DEBUG='0',
        CARGO_PROFILE_TEST_DEBUG='0',
        TMPDIR=str(TREE / 'target' / 'tmp'),
    )
    (TREE / 'target' / 'tmp').mkdir(parents=True, exist_ok=True)
    run = subprocess.run(
        ['cargo', 'test', '--locked', '-p', 'synoik', '--lib', '--no-run'],
        cwd=TREE, env=env, capture_output=True, text=True,
    )
    found = re.search(r'Executable .*\((.+)\)', run.stderr)
    if run.returncode or not found:
        return None, run.stderr
    return TREE / found.group(1), ''


def witness(binary, test):
    """GOOD, FAILED or why it is neither, and what the witness said when it failed."""
    try:
        run = subprocess.run(
            [str(binary), test, '--exact', '--nocapture'],
            cwd=TREE, capture_output=True, text=True, timeout=WITNESS_TIMEOUT,
        )
    except subprocess.TimeoutExpired:
        return f'hung for {WITNESS_TIMEOUT} s', ''
    out = run.stdout + run.stderr
    if 'running 1 test' not in out:
        return 'did not run', ''
    if re.search(r'^.*\bskipping\b', out, re.M | re.I):
        return 'skipped itself', ''
    if run.returncode == 0:
        return GOOD, ''
    # A panic in a destructor aborts, and that is a witness catching it too. A death without a panic
    # is not: nothing asserted.
    said = re.search(r'panicked at (.+)\n(.*)', out)
    if not said:
        return f'died without a panic (exit {run.returncode})', ''
    return FAILED, f'{said[1]} {said[2]}'[:150]


def main():
    args = sys.argv[1:]
    problems = stale(ROOT)
    if '--check-targets' in args or problems:
        for problem in problems:
            print(f'sabotage-sweep: {problem}', file=sys.stderr)
        return 1 if problems else 0

    keep = '--keep' in args
    unknown = [a for a in args if a.startswith('--') and a != '--keep']
    if unknown:
        sys.exit(f'unknown option {unknown[0]}')
    patterns = [a for a in args if not a.startswith('--')]
    entries = [e for e in SABOTAGES if not patterns or any(p in e[0] for p in patterns)]
    if not entries:
        sys.exit('no entry matches')

    head = prepare()
    # The entries were checked against the working tree; the sweep edits the committed one.
    if problems := stale(TREE):
        sys.exit('the committed tree does not match the entries:\n' + '\n'.join(problems))
    print(f'sweeping {len(entries)} of {len(SABOTAGES)} entries at {head[:8]}', flush=True)

    bad = 0
    binary, errors = build()
    if not binary:
        sys.exit(f'the clean tree does not build:\n{errors[-3000:]}')
    ready = []
    for entry in entries:
        result, _ = witness(binary, entry[4])
        if result == GOOD:
            ready.append(entry)
        else:
            bad += 1
            print(f'UNUSABLE  {entry[0]}: on the clean tree its witness {result}', flush=True)

    for name, file, old, new, test in ready:
        path = TREE / file
        clean = path.read_text()
        start = time.monotonic()
        try:
            path.write_text(clean.replace(old, new))
            binary, errors = build()
            result, said = witness(binary, test) if binary else ('does not compile', '')
        finally:
            path.write_text(clean)
        verdict = {FAILED: 'RED', GOOD: 'SURVIVED'}.get(result, 'BROKEN')
        bad += verdict != 'RED'
        print(f'{verdict:<9} {name} ({time.monotonic() - start:.0f} s)', flush=True)
        if verdict == 'RED':
            print(f'          {said}', flush=True)
        elif verdict == 'BROKEN':
            print(f'          {result}\n{errors[-1500:]}', flush=True)

    if not keep:
        git('worktree', 'remove', '--force', str(TREE))
    print(f'{len(entries) - bad} of {len(entries)} caught', flush=True)
    return 1 if bad else 0


if __name__ == '__main__':
    sys.exit(main())
