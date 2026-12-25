# Design review: layer shell and the window picker

2026-12-25. synoik `7e057b9c..1910d46f`, smithay `5820d0bb..f5cc8ba0`. The process is in
[`README.md`](README.md). Three reviewers and three verifiers read the code and ran nothing.

## What became of each finding

| Finding | Kind, severity | Verdict | Outcome |
|---|---|---|---|
| Overall 1: In App Exposé, `Bottom` and `Background` layer surfaces still take the pointer although the backdrop hides them | bug, medium | confirmed | Fixed in 6183edf5. |
| Overall 2: A menu open on a `Bottom` or `Background` bar keeps its grab when the overview or App Exposé opens | bug, medium | confirmed | Fixed in 6183edf5. |
| Overall 3: `Exclusive` on `Top` loses the keyboard to a fullscreen window, though layer-shell.md says it always wins as the protocol requires | mismatch, medium | confirmed | The owner agreed: a prompt goes over a fullscreen window. |
| Overall 4: `grab()` admits popups by a partial copy of the focus rules, so a popup can take the pointer after a shell mode has opened | bug, low | confirmed | Fixed in 6183edf5. |
| Overall 5: Give the stacking order and liveness of client surfaces one owner | design-change, medium | partly | The owner agreed. `src/stacking.rs` holds the order. |
| Overall 6: risky-patterns.md lacks the two shapes behind three of this range's fixes | cleanup, low | confirmed | Fixed in 6183edf5. |
| Ahead 1: A Top bar hidden behind a fullscreen window flashes over it when the overview or App Exposé opens or closes | bug, medium | confirmed | Fixed in 6183edf5. |
| Ahead 2: The stacking order is written out separately for drawing and for picking, and Top already disagrees with the dock and the panel | design-change, medium | partly | The order is fixed in 6183edf5. `src/stacking.rs` holds the order for clients' surfaces, as in overall 5. |
| Ahead 3: Touch and pen cannot use the shell's chrome: panel, popovers, banner, dock and dash answer to the pointer only | mismatch, medium | confirmed | Backlog, in `docs/fork/input-peripherals-port.md`. The owner agreed to leave it there. The pen in App Exposé is fixed in 6183edf5, without a test. |
| Ahead 4: The panel's reserved strip is a stored copy that is not refreshed when Large Text or the font changes the panel's height | bug, medium | confirmed | Fixed in 6183edf5. |
| Ahead 5: Every commit of a layer surface runs the full output-resize path, including the icon prewarm for the whole app grid | cleanup, low | partly | Fixed in 6183edf5. The cost was never measured. |
| Ahead 6: An exclusive launcher on Top gets neither the keyboard nor the screen over a fullscreen window, though the document says it always wins | mismatch, medium | confirmed | The same as overall 3. |
| Ahead 7: A client's wallpaper is absent from the overview's backdrop, the thumbnails and App Exposé, which show GNOME's instead | design-change, low | confirmed | **Backlog**, by the owner's decision. `layer-shell.md` records the gap. |
| Ahead 8: App Exposé builds the preview chrome twice per frame, the second time under an opaque backdrop | cleanup, low | confirmed | Fixed in 6183edf5. |
| Tenets 1: A click on an Exclusive Top launcher over App Exposé or the overview goes to the preview beneath it | bug, medium | confirmed | Fixed in 6183edf5. |
| Tenets 2: exceptions.md misses several approved differences from GNOME, including the one made in this range | mismatch, low | partly | Fixed in 6183edf5. |
| Tenets 3: Two exception entries do not match what their named test pins | mismatch, low | confirmed | Fixed in 6183edf5. |
| Tenets 4: The sabotage sweep reports a timeout or any crash as RED | bug, low | confirmed | Fixed in 6183edf5. |
| Tenets 5: The port documents still describe the old caption, a missing caption and the deleted layer-rule placement | mismatch, low | confirmed | Fixed in 6183edf5. |
| Tenets 6: The rule that `unsafe` stays in named places names no places, and the exception covers only the Vulkan code | mismatch, low | confirmed | The documents are fixed in 6183edf5. Every block outside the Vulkan code gives its reason, and `clippy::undocumented_unsafe_blocks` holds that. |
| Tenets 7: The new caption plate repeats helpers the toolkit already has | cleanup, low | partly | Fixed in 6183edf5. |

Each fix to behaviour has a test that was seen to fail on the unfixed code, with these exceptions, which
have none: the pen (ahead 3), the window menu open under an input method (overall 2), and the skipped
icon warming and second chrome pass (ahead 5 and 8), which change only cost.

## The review of the fixes

One read-only pass over the round found five problems, all fixed in 6183edf5 except the launcher
test, which is right from 8791d8ae:

- The Large Text test moved the base font of the tests running beside it. The font is per thread under test.
- The dock took the pointer over its whole width, also while it only poked. It now takes it only where it draws.
- The launcher test could not see a preview being closed. It asserts it, and the sweep has the edit.
- A tap on the panel or a dialog left App Exposé.
- The backlog note on touch and pen said that a tap reaches what is beneath. It does not.

The sabotage sweep then found two tests that could not fail, the launcher's close button and the poke's
undrawn tiles. Both are repaired in 8791d8ae, and all 20 entries are caught.

## Overall

The overall design holds. One part should change: where a layer surface stands, and whether it is live, has no single owner. Everything here comes from reading 1910d46f and smithay f5cc8ba0. Nothing was run.

**Defects fixed in the range, grouped by cause**
1. A mode takes the screen, but some focus or grab survives it: 9453a995 and 23a5412c. This belongs to the risky pattern "An input that inherited the wrong target". Earlier relatives are 2141bac6 and ab1f7acd. The shape is still allowed: `Bottom` surfaces were missed, which gives findings 1 and 2.
2. Draw order and input order are written separately: 728af49f, and earlier 7db102d3 (the peeked strip and the dock). No risky pattern covers it (finding 6).
3. Space is taken by one party and placed by another that does not know: d660c574 (panel strut against client bars) and 9e5bf3ca (preview chrome against the picker area). No risky pattern covers this either.

**Do the layer-surface answers have one owner?**
- **Work area: yes, now.** The strut goes into `LayerMap` before `arrange`, and `compute_working_area` (src/layout/workspace.rs:4199-4215) returns the map's zone. `-1` surfaces still get the full output.
- **`Overlay` over the shell's chrome: mostly.** `chrome_under` and `is_overlay_layer_under` share one test. The panel, popover, banner, dock and overview-widget pointer paths I read in src/input/mod.rs use one or the other.
- **`Top` fading: yes.** Drawing and input share `fades_in_shell_view`.
- **Everything else: no.** The stacking order is written out by hand in the render path, `contents_under`, the two `is_*_obscured_under` functions, `update_keyboard_focus` and `XdgShellHandler::grab`. They disagree in the ways reported below.

**Documents:** every test named in exceptions.md exists, and every commit hash in risky-patterns.md resolves. layer-shell.md contradicts the code on `Exclusive` over fullscreen (finding 3) and does not say what happens to `Bottom` and `Background` input in App Exposé.

I found no knob, trait or parameter that exists only for testing in the layer-shell code I read.

**Not covered**

- **Nothing was run.** The runs that would settle findings 1 to 4 are named in their recommendations.
- **Not reviewed in depth:** the caption and picker geometry of 9e5bf3ca, the damage and opaque-region side of fading layer surfaces, scripts/reviews/design-review.workflow.js, and the second half of scripts/sabotage-sweep.py.
- **Fix history before the range** was sampled from commit subjects and a few bodies, not read in full.
- **Touch and tablet** were read only at tip, axis and touch-down.
- **No real layer-shell client's defaults were checked.** The scenarios say "a bar on `Bottom`" and do not depend on a particular client.
- **No GNOME source was consulted.** None of the findings makes a claim about GNOME, and layer-shell.md records that GNOME has no layer shell.

### Overall 1. In App Exposé, `Bottom` and `Background` layer surfaces still take the pointer although the backdrop hides them

*Reported as bug, medium. Verdict: confirmed, bug, medium.*

**Evidence**

- src/synoik.rs:11227 and 11249-11261: `contents_under` drops the Bottom and Background layers only when `is_overview_open()`. It never asks `is_app_expose_open()`.
- src/synoik.rs:10727: `is_layout_obscured_under` has the same overview-only test.
- src/synoik.rs:10411-10414: `is_layer_surface_hidden` covers both modes, but only for `Top` (10403-10407).
- src/synoik.rs:14018-14046 pushes the covering backdrop before the group holding those layers (14177-14217), so they are drawn under it.
- src/input/mod.rs:9666-9677: a press leaves App Exposé only if `pointer_contents.layer.is_none()`. Its comment says 'nothing beneath is on screen to receive it'.
- src/input/mod.rs:11652-11654: touch has the same condition.
- docs/fork/app-expose.md, Rendering: 'nothing invisible can take a click'. Input: 'click anywhere else leaves'.

**Scenario.** A bar or desktop widget sits on the `Bottom` layer. The user opens App Exposé and clicks the empty backdrop above where the bar is. App Exposé does not close, and the click goes to the hidden bar, which may launch something or open a menu. A `Background` surface that accepts input over the whole output blocks click-to-leave everywhere no preview is. An open popup of a `Bottom` surface is also tested before the previews (11249-11255), so it takes a preview's click.

**Recommendation.** Ask one question, 'is a shell view open', in all these places, and extend `is_layer_surface_hidden` to answer for `Bottom` and `Background` too. In the overview they are drawn but inert; in App Exposé they are covered. Add a corpus test that maps an input-taking surface on each layer, opens App Exposé, presses over it, and asserts that it closes and the client sees nothing. Add a sabotage entry for the App Exposé half.

**Verifier.** Traced at 1910d46f; I could not refute it. src/synoik.rs:11227 takes only `is_overview_open()`, so in App Exposé `contents_under` still asks Bottom/Background popups before the previews (11249-11255) and their toplevels after them (11257-11261). `is_layer_surface_hidden` cannot help, because `fades_in_shell_view` is Top-only (10403-10414). `render_above_top_layer` is false while App Exposé is up (src/layout/monitor.rs:4743-4751), so that is the branch taken. Drawing pushes the previews and then a backdrop that must cover (src/synoik.rs:13989-14046) before the group holding Bottom/Background (14177 on), so those surfaces are hidden once it is fully up. The press handler leaves App Exposé only when `pointer_contents.layer.is_none()` (src/input/mod.rs:9671); otherwise the press falls through and is forwarded to the hidden client. Touch has the same condition (11652-11654). For a preview under a Bottom popup, `is_layout_obscured_under` (src/synoik.rs:10727, overview-only) also makes `window_under` return None, so the preview is not picked. This contradicts docs/fork/app-expose.md ('nothing invisible can take a click', 'click anywhere else leaves'). `git grep -i layer -- src/tests/app_expose.rs` finds nothing, no exception records it, and the sabotage entry for hidden layers names only the overview test.

**Verifier's recommendation.** Use one 'shell view open' predicate in `contents_under` and `is_layout_obscured_under`, and make the input predicate `is_layer_surface_hidden` true for Bottom and Background too. Do not extend `fades_in_shell_view`: it also drives the drawn alpha (`layer_surface_alpha`), and in the overview these layers must stay drawn with their workspaces. Test pointer and touch, for a toplevel and for a popup lying over a preview.

### Overall 2. A menu open on a `Bottom` or `Background` bar keeps its grab when the overview or App Exposé opens

*Reported as bug, medium. Verdict: confirmed, bug, medium.*

**Evidence**

- src/synoik.rs:3879-3890: the new code ends a popup grab only if `is_layer_surface_hidden`, which is false for every layer but `Top` (10403-10413).
- src/synoik.rs:4123-4132: the other way out needs `has_keyboard_grab`.
- src/handlers/xdg_shell.rs:444-477: `has_keyboard_grab` is false for a surface with no keyboard interactivity, and for any popup, a window's included, while an input method holds the keyboard.
- src/synoik.rs:4007-4010: in App Exposé `grab_on_layer(Bottom)` still wins the keyboard, because only the overview is excluded.
- src/tests/layer_shell.rs:423-456 states the harm ('the whole overview would answer to a menu nobody can see') but its cases are `Top` and `Overlay` only. `git grep 'Layer::Bottom\|Layer::Background' -- src/tests` finds only layer_shell.rs:345, 346 and 472, none about grabs.

**Scenario.** A bar on `Bottom` with keyboard interactivity `none` has its menu open. The user presses Super. The pointer grab survives, so previews and strip thumbnails, which need `!pointer.is_grabbed()` (src/input/mod.rs:9736-9739, 9759), ignore the first press, which only dismisses the menu. If the bar takes the keyboard and App Exposé opens instead, the hidden menu keeps the keys, so App Exposé's Escape and arrows go to the client. A window's menu survives the overview the same way while an `input-method-v2` client holds the keyboard.

**Recommendation.** When a shell view opens, end any popup grab whose root does not stay live: everything except `Overlay` surfaces and `Exclusive` `Top` ones, windows included, whether or not it holds the keyboard. Add `(Bottom, None)`, `(Bottom, OnDemand)` and a window popup without a keyboard grab to the existing test, for both the overview and App Exposé.

**Verifier.** The code paths hold, with one detail wrong. The edge check at src/synoik.rs:3881-3890 ends a grab only for a hidden surface, which means Top only (10403-10414). The other exit needs `has_keyboard_grab` (4123-4132), which is false for a layer with no keyboard interactivity and for any popup while an input method holds the keyboard (src/handlers/xdg_shell.rs:444-477). So a Bottom/None menu keeps its pointer grab into the overview. The press on a preview then skips MoveGrab because the pointer is grabbed (src/input/mod.rs:9759), does not activate the window because the overview is open, and only dismisses the menu in smithay's PopupPointerGrab::button. In App Exposé, `grab_on_layer(Bottom)` and `(Background)` are skipped only for the overview (src/synoik.rs:4007-4010), so an OnDemand bar's menu keeps `KeyboardFocus::LayerShell`. The Escape, Tab and arrow handling requires `keyboard_focus.is_app_expose()` (src/input/mod.rs:1754), so those keys go to the client. The existing test covers Top and Overlay in the overview only (src/tests/layer_shell.rs:427-456). Overstated: a thumbnail press is not simply lost. The grab guard skips `press_on_thumbnail_strip`, but with no window under the pointer the later branch calls `activate_overview_workspace` through `thumbnail_workspace_under_cursor`, with no grab check. What is lost there is the drag/reorder grab. The window-popup case needs an input-method-v2 keyboard grab, so it is rarer.

**Verifier's recommendation.** As proposed: on the opening edge, end any popup grab whose root is not an Overlay surface or an Exclusive Top one, windows included. Also exclude Bottom and Background from `grab_on_layer` in App Exposé as in the overview. If finding 1 makes `is_layer_surface_hidden` cover those layers, the layer half of this follows from it, and only the window-popup case needs its own condition. Test previews rather than thumbnails.

### Overall 3. `Exclusive` on `Top` loses the keyboard to a fullscreen window, though layer-shell.md says it always wins as the protocol requires

*Reported as mismatch, medium. Verdict: confirmed, mismatch, medium.*

**Evidence**

- docs/fork/layer-shell.md, Keyboard focus: '`Exclusive` on `Top` and `Overlay` always wins, as the protocol requires.'
- src/synoik.rs:4014-4018: when `render_above_top_layer()`, `layout_focus` is asked before `focus_on_layer(Layer::Top)`.
- wayland-protocols-wlr-0.3.12, wlr-layer-shell-unstable-v1.xml:230-232: 'For the top and overlay layers, the seat will always give exclusive keyboard focus to the top-most layer which has keyboard interactivity set to exclusive.'
- src/synoik.rs:13911-13942: `Top` is also drawn under the fullscreen window.
- docs/reviews/exceptions.md has no entry for this.

**Scenario.** A window is fullscreen and the user starts a launcher or password prompt that uses `Top` with `Exclusive`. It maps behind the window and gets no keys. What the user types, possibly a password, goes to the fullscreen application.

**Recommendation.** The owner should choose. My recommendation is to treat a mapped `Exclusive` `Top` surface as above the fullscreen window for drawing, pointer and keyboard together, because giving it only the keyboard would send keys to something invisible. Otherwise, correct the sentence in layer-shell.md and record the exception. Either way, pin it with a test that maps an exclusive `Top` surface over a fullscreen window.

**Verifier.** With `render_above_top_layer()` true, `layout_focus` is asked before `focus_on_layer(Layer::Top)` (src/synoik.rs:4014-4016). The fullscreen window is the layout focus, so an Exclusive Top surface never gets the keyboard. The protocol text in wayland-protocols-wlr 0.3.12 says that for the top and overlay layers the seat 'will always give exclusive keyboard focus to the top-most layer which has keyboard interactivity set to exclusive'. docs/fork/layer-shell.md:48 says Exclusive on Top 'always wins, as the protocol requires', so both the protocol and our own document are contradicted. The same document says Top drops below the windows over fullscreen, which records the drawing order but not the loss of focus. exceptions.md has no entry. The only Exclusive test (src/tests/layer_shell.rs:523-554) has no fullscreen window. The surface is also drawn beneath the window (src/synoik.rs:13911-13942), so the scenario is real. Overlay surfaces are unaffected.

**Verifier's recommendation.** Changing the stacking is the owner's decision. Raising a mapped Exclusive Top surface over the fullscreen window, for drawing, pointer and keyboard together, is the sound option, and must be done in all three or not at all. Until it is decided, correct the 'always wins' sentence in layer-shell.md.

### Overall 4. `grab()` admits popups by a partial copy of the focus rules, so a popup can take the pointer after a shell mode has opened

*Reported as bug, low. Verdict: confirmed, bug, low.*

**Evidence**

- src/handlers/xdg_shell.rs:354-356: the comment requires consistency with `update_keyboard_focus()`, 'otherwise it will desync'.
- src/handlers/xdg_shell.rs:357-370: it refuses only for the exit dialog, the lock and the screenshot UI.
- src/synoik.rs:3913-3939: the focus rules also put the run dialog, message dialogs, polkit, the network secret dialog, the switcher and the panel popover above clients, and 4022-4027 add the overview and App Exposé.
- src/handlers/xdg_shell.rs:409-414: for a window it checks `layout.focus()`, which is still that window while one of those modes holds the keyboard.
- src/synoik.rs:4088 and 4123-4132: a mismatched grab is ended only when the computed focus changes, so one granted after the mode opened stays.
- 23a5412c removed the FIXME that said `is_overview_open` needed checking here, and added only the hidden-layer case.

**Scenario.** The user right-clicks in a slow application and presses Super. The overview opens, and then the client's popup asks for its grab. It is granted, because the window is still the layout's focus. The keyboard focus stays `Overview`, so nothing ends the grab, and the next press on a preview or thumbnail is lost to dismissing the menu.

**Recommendation.** Take the decision from the focus computation: a popup grab is allowed only if its root is what `update_keyboard_focus` would focus, or a live layer surface that takes no keyboard. Check an existing grab against the same rule on every focus update, not only when focus changes. Test it by opening the overview and then requesting a window popup grab.

**Verifier.** `grab()` refuses only for the exit dialog, the lock and the screenshot UI (src/handlers/xdg_shell.rs:357-370). A window's popup is then checked against `layout.focus()` (409-414), which is unchanged while the overview, App Exposé, switcher, popover or a dialog holds the keyboard. Nothing later refuses it: smithay's `grab_popup` does not validate the serial against current focus, and the mismatch check needs an existing grab. After it is granted, `update_keyboard_focus` computes the same `Overview` focus, so the ungrab inside the `keyboard_focus != focus` guard (src/synoik.rs:4088, 4123-4132) never runs. The opening-edge check has already passed and looks only at hidden layers. 23a5412c did remove the FIXME about `is_overview_open` and added only the hidden-layer refusal. The effect is one lost press on a preview, in a narrow race with a slow client. A thumbnail click still activates its workspace through the later branch in src/input/mod.rs, so that part of the scenario is overstated. Low is right.

**Verifier's recommendation.** The direction is right, but do not compare with the live `keyboard_focus` alone. It is deliberately held on the old window during a workspace switch (src/synoik.rs, 'A workspace switch holds its focus change'), and layer surfaces that take no keyboard must still be allowed a grab. Factor the unheld focus computation into a function that `grab()` can ask. A smaller first step is to refuse window popups in `grab()` while any shell mode that outranks clients is open.

### Overall 5. Give the stacking order and liveness of client surfaces one owner

*Reported as design-change, medium. Verdict: partly, design-change, medium.*

**Evidence**

The order of layers, windows and modes is written out separately in:
- src/synoik.rs:13650-13668 and 13911-14254 (drawing)
- src/synoik.rs:11224-11262 (`contents_under`)
- src/synoik.rs:10705-10756 (`is_sticky_obscured_under`, `is_layout_obscured_under`)
- src/synoik.rs:3995-4037 (keyboard focus)
- src/handlers/xdg_shell.rs:371-415 (popup grabs)

The comments at src/synoik.rs:10710 and 11055 say the ordering 'must be consistent' with `render()`, which nothing enforces. They already differ:
- The mode test is overview-only in some places and both views in others (findings 1 and 2).
- Drawing and hit-testing walk a layer newest first with `.rev()` (14293, 11144), while the exclusive-focus search does not (3969). With two `Exclusive` surfaces on one layer, the older one gets the keys and the newer one is on top. The protocol leaves that choice to us.
- On-demand focus is a bare field that src/input/mod.rs alone clears at 37 sites between lines 4618 and 5546.

**Scenario.** The next mode or layer rule, such as another full-screen shell view or a peek raised above `Top`, needs matching edits in five places. Missing one compiles and shows up as chrome that is visible but dead, or hidden but live. That is what 728af49f, 23a5412c, 2141bac6 and 7db102d3 each fixed once.

**Recommendation.** Add one function per output that returns the front-to-back list of client strata (`Overlay`, `Top`, windows, `Bottom`, `Background`) for the current mode, each marked drawn, takes pointer and may take keyboard. Hit-testing, obscured tests, focus and popup grabs should iterate it. The render path can keep its own code for groups and effects but should take the order and alpha from the list. Fix findings 1, 2 and 4 first as small changes with tests, so the refactor has something to hold it. Separately, clear on-demand focus in one place when a window or shell surface is activated.

**Verifier.** The duplication is real. The order is written out in the render path (src/synoik.rs:13650-13668, 13911-14254), `contents_under` (11224-11262), the obscured tests (10705-10756), focus (3995-4037) and `grab()` (src/handlers/xdg_shell.rs:371-415), held together only by the comments at 10710 and 11055. Findings 1 and 2 are actual drift between them. `excl_focus_on_layer` does iterate without `.rev()` while drawing and hit-testing use it, so the older of two Exclusive surfaces gets the keys. The count of 37 clears in src/input/mod.rs is exact, with more in src/handlers. Weaker parts: the order among Exclusive surfaces on one layer is left to the compositor by the protocol, so it is an oddity and not a mismatch. 23a5412c introduced a new rule (bars fade and go inert) more than it repaired a missed edit. The keyboard order is also not the stacking order by design: popup grabs come first, on-demand Bottom/Background surfaces come before the window, and exclusive ones there only when there is no window. One front-to-back list iterated by all five would therefore not express focus.

**Verifier's recommendation.** Make the shared piece smaller: one per-output function giving the front-to-back strata for the current mode, each with drawn and takes-pointer flags, used by `contents_under`, the obscured tests and the render order. Give it a may-take-keyboard flag that focus and `grab()` both consult, but keep the focus priority as its own single function shared by those two (finding 4). Fix findings 1, 2 and 4 first, with tests. Centralising the on-demand clears is a separate cleanup.

### Overall 6. risky-patterns.md lacks the two shapes behind three of this range's fixes

*Reported as cleanup, low. Verdict: confirmed, cleanup, low.*

**Evidence**

- docs/reviews/risky-patterns.md: I read every heading. None describes a draw order and an input order kept separately, or space reserved by one party and placed by another. The nearest, 'An input that inherited the wrong target', is about which display or focus is asked.
- Draw order against input order: 728af49f, and 7db102d3 ('Chrome over a live desktop must take the pointer with it').
- Reserved space: d660c574 (the strut was taken out after layer surfaces were placed) and 9e5bf3ca (preview chrome hung outside the area the picker laid out in).
- The sweep list does ask for comments saying 'keep in step with' or 'must match', but the two comments at src/synoik.rs:10710 and 11055 say 'must be consistent', so that search misses them.

**Scenario.** The next reviewer or designer uses the list as the checklist it says it is, adds a surface that is drawn above another, and is never prompted to ask who takes the pointer there or whose layout knows about the space.

**Recommendation.** Add two entries. First, 'Drawn in one order, hit in another', closed by a single ordered list or by one hit gate per stratum such as `chrome_under`. Second, 'Space taken by one, placed by another', closed by reserving it before anything is placed. Add 'must be consistent with' to the sweep searches.

**Verifier.** I read docs/reviews/risky-patterns.md whole. No entry covers draw order kept apart from input order, or space reserved by one party and placed by another. The nearest are 'An input that inherited the wrong target' and 'A second way in that skips the check', and neither prompts either question. The commits support the shapes: 728af49f added `chrome_under` as the input half of a new draw order, and 7db102d3 is titled 'Chrome over a live desktop must take the pointer with it'. d660c574 says the strut was taken out after the layer surfaces had been placed, and 9e5bf3ca fixed chrome hanging outside the laid-out area. The sweep list names only 'keep in step with' and 'must match', while src/synoik.rs:10710 and 11055 say 'must be consistent with', so it misses them. docs/reviews/README.md, 'Acting on it' step 6, asks for new classes to be added here.

**Verifier's recommendation.** 

## Ahead

I read the code at 1910d46f and at f5cc8ba0 in smithay. Nothing was run.

What holds up:
- The reserved strip in the smithay fork is clean. It is taken out of the zone before any surface is placed, and -1 surfaces keep the whole output. The clamp stops a strip taller than the output.
- The Overlay layer is above panel, popovers, banner and dock in rendering. The pointer paths that test chrome go through chrome_under.
- State::update_keyboard_focus handles on-demand focus and popup grabs on the edge where the overview or App Exposé opens.
- Removing the layer rules leaves no dead branch in the code I read.
- The new per-frame work is small: one alpha per layer surface and one caption fit per visible caption. Both text measures are memoized, and the caption bake is keyed by size and cut text. I found no new submit or fence wait in the frame path.

What does not hold up:
- The front-to-back order is written out separately in render, contents_under and the input handlers. They already disagree for Top against the dock and panel.
- Touch and pen never reach the shell's chrome.
- The new Top fade ignores fullscreen, so a bar that was hidden flashes.
- The panel strip is now a stored copy in the layer map, and nothing refreshes it when Large Text changes the panel height.
- Every layer-surface commit runs the whole output-resize path. That matters as soon as real bars and animated wallpapers are tried.
- A client's wallpaper is missing from the overview's backdrop and thumbnails.

On the approved imports: anchoring the blur grain is local to one shader and one push-constant builder. I found nothing in the range that has to change before the other six.

**Not covered**

- No measurement was made. The cost of a layer commit (finding 5) is argued from the code and needs a timed run with an animated layer client.
- I did not read the Vulkan renderer internals, the lock-screen paths beyond the render early return, screencast rendering of layer surfaces, or the new sabotage sweep and review scripts.
- Third-party keyboards such as wvkbd: smithay sends zwp_virtual_keyboard keys straight to the focused client (src/wayland/virtual_keyboard/virtual_keyboard_handle.rs), so I expect they cannot type into our own entries. I did not trace whether synoik handles this elsewhere, so it is not a finding. Typing into the overview search with wvkbd would settle it.
- Layer surfaces across an output unplug were not traced.
- The approved imports were only checked for places they would touch, not designed. Microphone audio, the backlight tile, screenshot keys and airplane mode were not examined in the code.

### Ahead 1. A Top bar hidden behind a fullscreen window flashes over it when the overview or App Exposé opens or closes

*Reported as bug, medium. Verdict: confirmed, bug, medium.*

**Evidence**

src/layout/monitor.rs:4743-4754: render_above_top_layer() returns false as soon as overview_progress or app_expose is set, so Top moves from below the fullscreen window to above it on the first frame. src/synoik.rs layer_surface_alpha (after is_layer_surface_hidden, ~10411) returns 1 - shell_view_progress, which is about 1 on that frame, and takes no account of fullscreen. The panel does: Monitor::panel_hidden_fraction (monitor.rs:4768-4786) multiplies its fullscreen share by (1 - overview). The render test vulkan_a_top_layer_bar_fades_out_as_the_overview_opens has no fullscreen window.

**Scenario.** A waybar on Top and a fullscreen video. The user opens the overview. The bar, which was not visible, appears at nearly full opacity over the video and then fades out. On closing it fades in over the video and vanishes on the last frame, when render_above_top_layer turns true again.

**Recommendation.** Make the alpha of a fading Top surface also depend on how fullscreen the workspace in view is, from the same interpolation that panel_hidden_fraction uses, so a bar that was hidden stays hidden. Add a render test that samples mid-way, opening and closing, over a fullscreen window.

**Verifier.** Traced at 1910d46f. Monitor::render_above_top_layer (src/layout/monitor.rs:4743-4754) returns false as soon as overview_progress or app_expose is set. The render path then takes the else branch and pushes Top before the workspaces (src/synoik.rs, just after 'mon.render_workspace_shadows ... } else {'). layer_surface_alpha (src/synoik.rs:10417-10423) is 1 - shell_view_progress and has no fullscreen term. expose_progress starts at 0 (monitor.rs:3091-3101), so the first frame draws the bar at about full alpha over the video. On closing, alpha climbs back to 1 until the state is dropped, and then Top goes under the window again. The panel avoids this with between * (1 - overview) (monitor.rs:4768-4786). The render test vulkan_a_top_layer_bar_fades_out_as_the_overview_opens (src/tests/vulkan_render.rs:17544) has no fullscreen window, and no document or exception covers the case. The jump to the front is older than the range: the bar used to pop over at full alpha and stay. The fade only shortened it. The effect is cosmetic and brief, but it happens on every open and close over a fullscreen window. Not seen in a run.

**Verifier's recommendation.** As proposed: multiply a fading Top surface's alpha by 1 minus the fullscreen share that panel_hidden_fraction interpolates ('between', before its overview factor). Expose that share as one function that the panel and the layer alpha both use. Test mid-way, opening and closing, over a fullscreen window.

### Ahead 2. The stacking order is written out separately for drawing and for picking, and Top already disagrees with the dock and the panel

*Reported as design-change, medium. Verdict: partly, design-change, medium.*

**Evidence**

Render (src/synoik.rs ~13672-13715, 13919) pushes the panel, banner and dock before Layer::Top, so they are above it. contents_under (src/synoik.rs, the final else branch, ~11240-11265) asks layer_popup_under(Top) and layer_toplevel_under(Top) before desktop_chrome, which is the dock, and never asks about the panel. The press path goes through chrome_under and overview_hit (src/input/mod.rs:9477-9530, 8838-8850), so the dock takes the click. docs/fork/layer-shell.md says chrome is 'never visible but dead, or covered but live'. The comment in contents_under says its order must match render(). is_sticky_obscured_under and chrome_under hold further partial copies of the order.

**Scenario.** A bar anchored to the bottom on Top, with the dock pushed out over it. A click on a dock icon goes to the dock, but contents_under gives the bar pointer focus at the same point. The covered bar therefore gets hover and scroll and can set the cursor. In the same way, a Top surface with exclusive zone -1 that reaches under the panel gets hover, and it gets a press on an empty part of the panel.

**Recommendation.** Fix the disagreement now: test desktop_chrome, and the panel strip while the panel takes input, before Top. Then propose to the owner one ordered pick function that returns what is on top at a point (chrome of a named kind, layer surface, window, nothing), used by hover, press, scroll, touch and tablet. The next surface or layer would then be added in one place.

**Verifier.** The dock and panel disagreement is real. Render pushes panel, banner and dock before Layer::Top. contents_under's else branch (src/synoik.rs:11240-11256) asks Top before desktop_chrome and never asks about the panel, although its comment says the order must match render(). Dock::area is the bottom strip of the whole output (src/ui/dock.rs:368-380), so a bottom Top bar does overlap it. The press goes to the dock through chrome_under and overview_hit (src/input/mod.rs:8838-8850, 9527-9530), while pointer focus, and so hover, scroll and cursor, goes to the bar. A press on an empty part of the panel falls through panel_button_click to whatever contents_under named. The 'fix now' step is wrong as written, though. is_desktop_chrome_under (src/synoik.rs:10769-10783) covers the peeked thumbnail strip as well as the dock, and the strip is drawn below Top. docs/fork/workspace-peek.md section 7 records that, defers changing it, and says render and hit test must move together. Moving desktop_chrome as a whole before Top would make a strip that is live under a bar covering it.

**Verifier's recommendation.** Split is_desktop_chrome_under. Test the dock, and the panel strip while panel_takes_input_on, before Top; leave the peeked strip after Top, where it is drawn. That part contradicts layer-shell.md and can be fixed without asking, with a corpus test that checks pointer focus over the dock and over the panel. Take the single ordered pick function to the owner as the design change.

### Ahead 3. Touch and pen cannot use the shell's chrome: panel, popovers, banner, dock and dash answer to the pointer only

*Reported as mismatch, medium. Verdict: confirmed, mismatch, medium.*

**Evidence**

src/input/mod.rs on_touch_down (11598-11742) and on_tablet_tool_tip (10901-11015) handle the screenshot UI, the switcher, windows and workspaces, and nothing else of the shell; touch also handles App Exposé and our on-screen keyboard. A search for panel_button_click, popover_click, on_banner_hit, overview_hit, message_dialog_click and polkit_pointer_click finds calls only from on_pointer_button, its shield branch, and drag or release code; the control is that the same search finds those pointer calls (9268-9611). In GNOME the panel buttons use Clutter.ClickGesture (js/ui/panelMenu.js:105-111), and Clutter gestures accept CLUTTER_TOUCH_BEGIN (mutter clutter/clutter/clutter-press-gesture.c:173). docs/fork/overview-port.md:303 records 'touch falls through' for the dash only. docs/reviews/exceptions.md has no entry. on_tablet_tool_tip also has no App Exposé branch, which on_touch_down has.

**Scenario.** On a touchscreen, a tap on the clock or quick settings does nothing. With a popover opened by the mouse, a tap outside does not close it. A tap on a dash icon in the overview starts TouchOverviewGrab instead of launching the application. A pen tap on an App Exposé preview takes the under.window branch, which activates the window and has no call to leave App Exposé. A user with an on-screen keyboard is the user most likely to have only touch.

**Recommendation.** Route a tap from touch and pen through the same chrome press and release handling as the left button, on top of the single pick function above. Until then record the limit in exceptions.md. Pin with corpus tests that tap the clock, a dash icon and outside an open popover, using Fixture::touch_down.

**Verifier.** on_touch_down (src/input/mod.rs:11598-11742) and on_tablet_tool_tip (10901-11015) have no call to the panel, popover, banner, dash or dialog handlers. A search over src for those handlers finds callers only in on_pointer_button (9268-9611), the drag code (8539) and an activation helper (9056). contents_under returns an empty hit under a popover, so a tap outside one only focuses the output. In the overview a tap on the dash has under.layer none and an output, so it starts TouchOverviewGrab. A pen tap on an App Expose preview calls only activate_window. close_app_expose_if_focus_left (src/layout/app_expose.rs:385-396) declines when the new focus is one of the shown windows, so App Expose stays up. GNOME: js/ui/panelMenu.js:105-111 uses Clutter.ClickGesture, and clutter-press-gesture.c accepts CLUTTER_TOUCH_BEGIN. The documents record only the dash (docs/fork/overview-port.md:303) and the missing dock swipe (docs/fork/dock-divergence.md:65). The input-peripherals deferral is about device settings, not this. The gap is older than the range.

**Verifier's recommendation.** Route touch and pen taps through the same chrome press and release handling as the left button, and pin it as proposed. The pen's missing App Expose branch is a small separate fix: copy the one in on_touch_down. Until the rest is done, record it as a backlog item in the port document, not in exceptions.md: that file is for deliberate differences and says unfinished work is a backlog item.

### Ahead 4. The panel's reserved strip is a stored copy that is not refreshed when Large Text or the font changes the panel's height

*Reported as bug, medium. Verdict: confirmed, bug, medium.*

**Evidence**

panel_height() is em(2.2) of the realized base font (src/ui/panel.rs:76-82), which publish_style changes at run time (src/gnome.rs:722; callers src/synoik.rs:2642 and src/input/mod.rs:2624). Neither caller recomputes the working area. compute_working_area (src/layout/workspace.rs:4199-4215), which now also pushes the height into LayerMap::set_reserved_top, is called only from Workspace and Monitor construction and update_output_size. A search for output_resized finds only layer-shell commits and destruction, output configuration, and the nested and tty backends. GNOME recomputes on allocation: js/ui/layout.js:961 queues _updateRegions, which calls set_builtin_struts at 1148. The working area was already stale here before the range; the range adds the layer map's copy, so client bars are now stale too.

**Scenario.** The user turns on Large Text from the accessibility menu. The panel grows from 32 px to 40 px. Maximized windows keep starting at 32, and a client's top bar is still placed at 32, so the panel covers 8 px of each. It stays so until something else resizes the output or a layer surface commits.

**Recommendation.** When the style generation moves, call output_resized, or a smaller 'struts changed' step, for every output. Better, let publish_style return whether it changed so that no caller can forget. Pin with a corpus test that flips text-scaling-factor and checks both a maximized window and a Top bar.

**Verifier.** panel_height() is em(2.2) of the published base font, rounded (src/ui/panel.rs:76-82): 32 at 11pt, 40 at Large Text's 1.25. The runtime callers of publish_style, src/synoik.rs:2642 and src/input/mod.rs:2624, are followed by queue_redraw_all only. compute_working_area is called only from src/layout/workspace.rs:565 and 1245 and src/layout/monitor.rs:901 and 2456. Workspace::update_config and Monitor::update_config reuse the stored working_area. output_resized is called from layer_shell.rs:74 and 198, nested.rs:459, tty.rs:2665 and synoik.rs:4663, none of them on a style change. GNOME recomputes when tracked chrome is reallocated (js/ui/layout.js:950-968, set_builtin_struts at 1148). No test covers the strut under a text-scale change. The stale working area is older than the range; the range adds the layer map's stale copy. With a bar running, its next root commit heals both. Without a layer client it stays until an output changes.

**Verifier's recommendation.** Have publish_style report whether the panel height moved, and on a change run a small 'struts changed' step for every output: Layout::update_output_size plus queue_redraw. That reaches set_reserved_top, which re-arranges the layer map. Prefer this to the full output_resized, which also closes over prewarming and buffer resizes that are not needed. Pin with the proposed corpus test.

### Ahead 5. Every commit of a layer surface runs the full output-resize path, including the icon prewarm for the whole app grid

*Reported as design-change, medium. Verdict: partly, cleanup, low.*

**Evidence**

src/handlers/layer_shell.rs:198 calls output_resized after every root-surface commit, mapped or not. output_resized (src/synoik.rs:10133-10195) sends scale and transform to every layer surface, arranges the map a second time (the commit already did at layer_shell.rs:118), recomputes the working area for the monitor and each workspace, then calls prewarm_app_icons and warm_avatar, whose comment says 'Idempotent, and outputs resize rarely'. prewarm_app_icons (17287-17325) walks the dash, every grid entry and every folder member for each output variant, and each step clones an AppIconRef and hashes it (src/render_helpers/icon.rs:1053-1063). A window's commit does none of this.

**Scenario.** An animated wallpaper program or a bar with a moving graph commits 60 times a second. Each commit walks all installed applications' icons and re-arranges the layer map twice on the main thread, beside the frame, although no geometry changed. This is the next thing planned: trying real bars and wallpaper programs.

**Recommendation.** Split it. A layer commit arranges once, and only if the zone changed updates the working area; otherwise it just queues a redraw. Keep the prewarm, the avatar and the buffer resizes for a real change of size or scale. The owner should agree on the split because output_resized is a shared entry point. Measure first with an animated layer client and the frame log.

**Verifier.** The path is as described. src/handlers/layer_shell.rs:118 arranges, and line 198 calls output_resized on every root-surface commit. output_resized (src/synoik.rs:10133-10195) sends scale to every layer surface, arranges again, updates the layout, then calls prewarm_app_icons (17287) and warm_avatar. Each icon step clones an AppIconRef, whose Themed case is a Vec<String>, and hashes it (src/render_helpers/icon.rs:1053-1064). The cost is smaller than the finding implies. Workspace::set_view_size returns early when nothing changed, set_reserved_top does nothing when the height is equal, icon hits are map lookups that clone an Arc, and subsurface commits return before all this. No measurement shows the walk matters beside a frame. The shape was inherited and is older than the range. Removing redundant work changes no behaviour, so this is a cleanup rather than an owner decision.

**Verifier's recommendation.** First measure output_resized with an animated layer client at 60 commits a second, using the frame log or a tracy span. Then give layer_shell.rs its own step: arrange once, call Layout::update_output_size (already a no-op when the zone is unchanged), queue a redraw. Keep the icon and avatar warm and the buffer resizes in output_resized for a real change of size, scale or transform.

### Ahead 6. An exclusive launcher on Top gets neither the keyboard nor the screen over a fullscreen window, though the document says it always wins

*Reported as mismatch, medium. Verdict: confirmed, mismatch, medium.*

**Evidence**

docs/fork/layer-shell.md, Keyboard focus: '`Exclusive` on `Top` and `Overlay` always wins, as the protocol requires.' In State::update_keyboard_focus (src/synoik.rs, the mon.render_above_top_layer() branch) layout_focus is taken before focus_on_layer(Layer::Top). The protocol text for 'exclusive' in wlr-layer-shell-unstable-v1.xml says that for the top and overlay layers 'the seat will always give exclusive keyboard focus to the top-most layer which has keyboard interactivity set to exclusive'. The render path draws Top below the windows in the same case.

**Scenario.** A launcher that uses the Top layer with exclusive keyboard is started by a shortcut while a video is fullscreen. It maps under the video, and the keys keep going to the video player. The user sees nothing, starts it again, and finds several launchers after leaving fullscreen.

**Recommendation.** Decide which is meant. The simplest reading of the document is that a mapped Top surface with exclusive keyboard is lifted above a fullscreen window for focus, drawing and picking, as is_layer_surface_hidden already treats it as a prompt that stays. If not, correct the sentence in layer-shell.md and add the case to exceptions.md. Pin either choice in src/tests/layer_shell.rs.

**Verifier.** In State::update_keyboard_focus (src/synoik.rs:4014-4018) the render_above_top_layer branch takes layout_focus before focus_on_layer(Layer::Top). With a focused fullscreen window an Exclusive Top surface therefore never gets the keyboard, and render draws Top under the windows in the same state. docs/fork/layer-shell.md says 'Exclusive on Top and Overlay always wins, as the protocol requires', and wlr-layer-shell-unstable-v1.xml:230-236 (wayland-protocols-wlr 0.3.12) says the seat 'will always give exclusive keyboard focus' for the top and overlay layers. The same document says Top drops below a fullscreen window, but does not say that focus is lost with it. exceptions.md has no entry, and src/tests/layer_shell.rs has no fullscreen case. The ordering is inherited and older than the range; the sentence it contradicts was added in the range. Launchers on Overlay are not affected.

**Verifier's recommendation.** 

### Ahead 7. A client's wallpaper is absent from the overview's backdrop, the thumbnails and App Exposé, which show GNOME's instead

*Reported as design-change, low. Verdict: confirmed, design-change, low.*

**Evidence**

In the overview each workspace draws the Background layer (src/synoik.rs, push_normal_from_layer!(Layer::Background, ns, ...)). The backdrop behind it is self.wallpaper.render_blurred (~14023 for App Exposé, ~14267 for the overview). Monitor::render_thumbnails (src/layout/monitor.rs:4932-5085) draws the windows, then the Wallpaper it is given or a solid colour, and takes no layer surfaces. docs/fork/layer-shell.md does not mention it, although a wallpaper program is on its list of clients to try.

**Scenario.** The user runs swaybg with a picture different from org.gnome.desktop.background. In the overview the workspaces show the swaybg picture, while the blurred backdrop and every thumbnail show the GNOME one.

**Recommendation.** The owner should choose before the client trial: either say in layer-shell.md that the shell's own wallpaper is the one GNOME setting provides and a Background client is only drawn on the workspaces, or make the thumbnails and the blur take the Background layer as their source. The second needs a blur source that changes with client commits, so its cost must be weighed against foundation.md.

**Verifier.** The picker draws Layer::Background per workspace, above the GNOME wallpaper (src/synoik.rs, the push_normal_from_layer! calls after render_workspaces). Both backdrops come from self.wallpaper.render_blurred. Monitor::render_thumbnails (src/layout/monitor.rs:4932 on) receives only Some(&self.wallpaper) and no layer map. docs/fork/layer-shell.md mentions wallpaper only for the -1 zone and in the list of clients to try, and a search of docs for the background layer finds only an unrelated line in client-blur.md. The mismatch would be visible with swaybg. It is a product choice, and the setup is one that GNOME does not have.

**Verifier's recommendation.** Prefer the first option: state in layer-shell.md and exceptions.md that the backdrop and the thumbnails show the org.gnome.desktop.background picture. It costs nothing and fits the tenet. Revisit it only if the client trial shows that people want otherwise.

### Ahead 8. App Exposé builds the preview chrome twice per frame, the second time under an opaque backdrop

*Reported as cleanup, low. Verdict: confirmed, cleanup, low.*

**Evidence**

src/synoik.rs:13996 renders preview_chrome for preview_overlays_for(mon) in the App Exposé block. The picker group at 14191 does the same with no gate, and Monitor::preview_rects (src/layout/monitor.rs:4521-4528) returns the App Exposé rectangles to both. The blurred wallpaper or solid backdrop pushed between them covers the second copy. This is older than the range, but the caption now does more work per call: fit, measure and hash.

**Scenario.** With App Exposé open, each frame resolves every preview's application and caption twice. When a preview is hovered, its close button and caption are pushed a second time with the same element ids, where nobody can see them.

**Recommendation.** Skip the picker's chrome block while mon.app_expose_progress() is some, or compute the overlays once and give them to the one block that is on top.

**Verifier.** With App Expose up, preview_chrome.render runs in the app_expose_progress block and again, with no gate, in the picker group (src/synoik.rs:14189-14200). Both get their rectangles from Monitor::preview_rects, which returns App Expose's while it takes input (src/layout/monitor.rs:4521-4528). The second copy goes below the wallpaper or solid backdrop pushed between them, so it is hidden once open. preview_app_chrome does a linear window search and an app lookup for each preview, twice. The render loop also pushes the close disc and glyph for every preview even at alpha 0 (src/ui/window_preview.rs:267-326), so the duplicate elements exist without any hover. docs/fork/app-expose.md:112 says 'The overview's chrome block ... are all gated off', which this contradicts. Nothing visible or clickable is wrong.

**Verifier's recommendation.** Skip the picker's chrome block when mon.app_expose_progress() is some. Skip the call itself and do not pass an empty list: render() with no overlays removes that output's cached chrome (src/ui/window_preview.rs:245-248), which would throw away the bake the App Expose block has just used, on every frame.

## Tenets

Read-only review of synoik 7e057b9c..1910d46f and smithay 5820d0bb..f5cc8ba0. I read the source, docs and git history at the head commits; nothing was built or run.

What holds up:
- **Risky patterns:** all 40 or so commit hashes in risky-patterns.md exist, and each commit message supports the claim made for it.
- **Exceptions, tests:** every test named in exceptions.md exists. I read the bodies of nearly all of them, and they pin their entries except the two in finding 3.
- **Exceptions, facts:** "seven calloop timers" is right (seven `#[allow(clippy::disallowed_methods)]`). The "No test" on `SetActive(false)` is honest: `the_screen_saver_bus_calls_drive_the_shield` raises a shield whose lock never got its verifier, so a truly locked one is not covered.
- **Layer shell:** the smithay strip clamps its input and keeps `-1` surfaces on the whole output. The panel strut has one owner. Popup grabs and keyboard focus on a hidden bar are ended and tested.
- **Lock, block-out, D-Bus:** the range adds no path around the lock or a D-Bus sender check. Removing layer block-out is written down in layer-shell.md. I found no new panic that a client can reach.
- **Sweep:** BROKEN, UNUSABLE and SURVIVED all count as failures. The restore-and-rebuild order is sound. The Vulkan fixture prints "skipping", which the script catches, so I found no path to a wrong clean pass except a wrong RED.

What does not hold up:
- The rule that chrome is never covered but live fails for an Exclusive `Top` surface over the overview or App Exposé. This is the one real behaviour bug.
- The new exceptions list has a wrong entry and misses several approved differences.
- Two port documents contradict the caption and layer-rule changes.
- The sweep can call a timeout or a crash RED.

**Not covered**

- Nothing was run, so finding 1 is traced through the code only. The run that settles it is a new test: map an Exclusive `Top` surface over App Exposé, press on it above a preview, and check that App Exposé stays open and the client gets the button.
- The sweep's timeout behaviour was read, not reproduced.
- I did not audit `unsafe` blocks one by one. The counts come from a scan for SAFETY within four lines above each block, so a reason written further away is missed.
- I did not check every "Divergence" note in the tree against exceptions.md, only the ones with their own document, section or approval.
- GNOME claims in the documents were not re-checked against the 50.3 checkouts, and no finding rests on one that I verified there.
- The remaining `output_under` callers in the drag and grab code, tablet input beyond the tip and axis handlers, and scripts/reviews/design-review.workflow.js were only skimmed.

### Tenets 1. A click on an Exclusive Top launcher over App Exposé or the overview goes to the preview beneath it

*Reported as bug, medium. Verdict: confirmed, bug, medium.*

**Evidence**

src/synoik.rs `fades_in_shell_view` (after line 10400) keeps a `Top` surface with Exclusive keyboard on screen in both views. The render path pushes `Layer::Top` before the preview chrome and previews (App Exposé chrome at 13996, picker chrome at 14191), so the launcher is drawn over them. `Synoik::chrome_under` (10353) filters only `Layer::Overlay`. The press path takes `under` from `chrome_under` (src/input/mod.rs:9480) and calls `overview_hit`, which returns `PreviewClose` (8855, 8871) or, in App Exposé, `AppExposeWindow` for any preview (8861). It then suppresses the button and returns. The later guard that says a Top or Overlay launcher 'has the pointer, and keeps its clicks' (9670) is never reached. `update_expose_hover` (6329) and the close-button hover (6644) use `chrome_under` too, so the covered preview also arms its close button. docs/fork/layer-shell.md:23 says chrome is never 'covered but live', and line 39 says these surfaces stay. Tests: `a_top_layer_bar_is_inert_in_the_overview` has a Top Exclusive case but checks only `pointer_contents` in the overview, and never presses. A case-insensitive search for 'layer' in src/tests/app_expose.rs finds nothing, while the same search finds the layer tests in src/tests/layer_shell.rs.

**Scenario.** App Exposé is open and the user starts a launcher that uses the `Top` layer with exclusive keyboard. It is drawn over the previews. Clicking an entry in it activates the window whose preview lies beneath and leaves App Exposé; the launcher never sees the click. In the overview, the preview under the launcher hovers, and a click at the place of its hidden close button asks that window to close.

**Recommendation.** Give the previews and their close buttons a hit test that also respects a visible `Top` surface, since they are drawn below that layer, while the panel, dash, search and app grid keep `chrome_under`. `is_sticky_obscured_under` already answers this question and the thumbnail strip uses it. Add tests that press on a Top Exclusive surface over a preview in App Exposé and over a close button in the overview, and a sabotage entry. Correct layer-shell.md's front-to-back list, which puts all of 'the overview's controls' above `Top`.

**Verifier.** Traced at head by reading; nothing was run. In the non-fullscreen branch, render pushes Layer::Top popups and surfaces (start of the else branch, about src/synoik.rs:13975) before the App Expose chrome and previews (13996) and the picker chrome (14191), and first pushed is topmost. An Exclusive Top surface is exempt from hiding (fades_in_shell_view, is_layer_surface_hidden), so it is drawn over the previews. chrome_under filters only Layer::Overlay (10353). The press path takes `under` from it (src/input/mod.rs:9480) and calls overview_hit. That returns PreviewClose or AppExposeWindow in App Expose, and PreviewClose first in the overview, then suppresses the button and returns. The release re-tests with the same chrome_under and activates. The guard at 9670, whose comment says a Top launcher keeps its clicks, runs only after that. Nothing between the start of the press handling and 9480 checks for a layer surface. update_expose_hover and the close-button hover use chrome_under too. In the overview only the close buttons are affected: a preview body is not an OverviewHit, so that press falls through to the normal path. The only test with a Top Exclusive case, a_top_layer_bar_is_inert_in_the_overview (src/tests/layer_shell.rs:522), checks pointer_contents in the overview and never presses; src/tests/app_expose.rs has no layer test. The Top half predates the range (output_under had no filter at all), but the range wrote the rule it breaks.

**Verifier's recommendation.** As proposed. Apply the Top check only to the previews, their close buttons and their hover, because the dash, search, app grid and folder dialog are drawn above Top. is_sticky_obscured_under is the right test, since it also handles render_above_top_layer. Both the press and the release re-test need it, which putting it in preview_close_under and the App Expose branch of overview_hit gives. In layer-shell.md, say that the previews, their chrome and the thumbnail strip are below Top and the other controls above it.

### Tenets 2. exceptions.md misses several approved differences from GNOME, including the one made in this range

*Reported as mismatch, medium. Verdict: partly, mismatch, low.*

**Evidence**

docs/disciplines.md requires a deliberate difference to be recorded in its port document and in reviews/exceptions.md with its test. A search of exceptions.md for caption, reorder, motion and claim finds nothing. Missing: (1) the window picker's caption inside the preview and the chrome margin on every edge, approved and landed in 9e5bf3ca (src/ui/window_preview.rs:125, src/layout/workspace.rs:3193), pinned by `a_crowded_grid_keeps_the_preview_chrome_on_screen` and the window_preview.rs unit tests; (2) the continuous strip and motion blur on a workspace switch, which has its own document (docs/fork/workspace-switch-motion-blur.md:3), pinned by `a_keyboard_workspace_switch_is_smeared_by_how_fast_it_moves`; (3) dragging a thumbnail reorders workspaces (src/input/thumb_grab.rs:7), pinned by `overview_dragging_a_thumbnail_reorders_the_workspaces`; (4) the strip and the app-grid row are one row (docs/fork/dynamic-workspaces-divergence.md §2b); (5) a dead toplevel's session name can be claimed again, a protocol-visible difference from mutter (docs/fork/session-management-port.md:365), pinned by `a_dead_toplevels_name_can_be_claimed_again`.

**Scenario.** A later reviewer or port compares the picker's caption, the workspace switch or the session protocol with GNOME, finds a difference that the list does not mention, and reports it or 'fixes' it back.

**Recommendation.** Add these five entries with the tests named above. Then go through the 'Divergence (approved' notes in src and docs once, and either list each or leave it to its port document by the file's own rule about smaller differences.

**Verifier.** The five differences are real and absent from docs/reviews/exceptions.md: a search for caption, reorder, motion, claim and blur finds nothing, and all four named tests exist (src/tests/app_expose.rs:815, src/tests/gnome.rs:40558, 12770, 32821). But each is recorded as approved elsewhere: the caption in app-lifecycle-port.md section 2.5 and window_preview.rs:125, the motion blur in its own document, the reorder in thumb_grab.rs:7, the shared row in dynamic-workspaces-divergence.md section 2b, the session name in session-management-port.md:365. exceptions.md:7 also says it indexes only differences that change behaviour across a subsystem and leaves smaller ones to the port documents, while disciplines.md asks for both places. By that intro the caption's placement can reasonably stay out. The continuous strip, thumbnail reorder, the one shared row and the reclaimable session name fit the index and are missing. The harm is a wasted review finding, since the code and port documents say 'approved' at the spot, so low rather than medium. The smear test pins the blur's speed, not directly that the strip is continuous, though its far-over-near ratio depends on it.

**Verifier's recommendation.** Add the four that change behaviour (continuous strip with motion blur, thumbnail reorder, strip and app-grid row as one row, reclaimable session name) with their tests. Leave the caption to app-lifecycle-port.md section 2.5, or add one line for it. Make the disciplines.md sentence agree with the intro of exceptions.md about which differences belong in the index.

### Tenets 3. Two exception entries do not match what their named test pins

*Reported as mismatch, low. Verdict: confirmed, mismatch, low.*

**Evidence**

docs/reviews/exceptions.md:39 says each switcher previews what it would raise 'in drawing order only', pinned by `the_switcher_previews_another_workspace_and_gives_it_back`. That test (src/tests/gnome.rs:29553) asserts the opposite half: resting on an item really switches the active workspace, and Escape switches back. docs/fork/alt-tab-port.md §3 says so too: 'a real `switch_workspace`'. The drawing-order half is pinned by `a_switcher_shows_what_it_would_raise_and_puts_it_back_on_escape` (gnome.rs:29468), which the entry does not name. exceptions.md:52 says a `Top` bar 'fades out with the overview', but `a_top_layer_bar_is_inert_in_the_overview` checks only pointer, keyboard and reserved zone; the fade is pinned by `vulkan_a_top_layer_bar_fades_out_as_the_overview_opens`.

**Scenario.** Someone relies on the entry and treats the workspace trip as a bug because the preview is 'drawing order only', or changes the draw-order raise believing the named test guards it.

**Recommendation.** Reword the switcher entry: the raise is drawing order only, and a selection on another workspace takes you there and back. Name both tests. Add the Vulkan fade test to the layer-shell entry.

**Verifier.** exceptions.md says 'in drawing order only', pinned by the_switcher_previews_another_workspace_and_gives_it_back. That test asserts that resting on an item moves active_workspace_idx from 2 to 1 and that Escape brings it back, which is a real workspace switch. alt-tab-port.md section 3 says 'a real `switch_workspace`'. The draw-order half is asserted by a_switcher_shows_what_it_would_raise_and_puts_it_back_on_escape, just above it in src/tests/gnome.rs, which the entry does not name. For the layer entry, a_top_layer_bar_is_inert_in_the_overview (src/tests/layer_shell.rs:522) checks the pointer, the keyboard and the exclusive zone, not pixels. The fade is pinned by vulkan_a_top_layer_bar_fades_out_as_the_overview_opens (src/tests/vulkan_render.rs:17544), which samples mid-animation.

**Verifier's recommendation.** 

### Tenets 4. The sabotage sweep reports a timeout or any crash as RED

*Reported as bug, low. Verdict: confirmed, bug, low.*

**Evidence**

scripts/sabotage-sweep.py:200-201 returns 'failed' on `subprocess.TimeoutExpired`, and line 208 returns 'failed' for any non-zero exit. Line 257 maps 'failed' to RED, which the header defines as 'the witness catching it' (line 8). The output that would show why it failed is dropped. The clean tree is checked once, before the long series of rebuilds.

**Scenario.** The machine stalls for more than 120 s, the GPU device is lost, or the witness flakes during one sabotaged run. The entry prints RED and counts as caught although no assertion noticed the edit, so a real hole reads as covered and the sweep exits 0.

**Recommendation.** Report a timeout as its own verdict that counts as bad. For RED, print the panic message or the signal, so a reader can see it is the intended assertion. An entry whose expected result is an abort or a hang can say so explicitly. A second clean run of the witness after a RED would also expose a flake.

**Verifier.** scripts/sabotage-sweep.py: witness() returns 'failed' on TimeoutExpired and for any non-zero exit once 'running 1 test' was printed. main() maps 'failed' to RED, which does not count as bad, and drops the output. Accepting an abort is deliberate and commented; accepting a timeout has no comment, and the header defines RED as 'the witness catching it'. The clean-tree run rules out a witness that always fails, but not a flake, a stall or a lost device during the sabotaged run. It is a reporting weakness in a developer tool that needs a coincidence to mislead.

**Verifier's recommendation.** Give a timeout its own verdict that counts as bad, unless the entry declares that it expects a hang. For RED, print the panic line or the signal. The second clean run is optional: it costs a rebuild unless the clean binary is kept aside.

### Tenets 5. The port documents still describe the old caption, a missing caption and the deleted layer-rule placement

*Reported as mismatch, low. Verdict: confirmed, mismatch, low.*

**Evidence**

docs/fork/overview-port.md:593 says the title caption and the always-visible app icon are 'Still missing from the overlay', but src/ui/window_preview.rs draws both. overview-port.md:31 names `place_within_backdrop` as part of the backdrop render; `git grep` finds that name nowhere in the source at head, only on this line. docs/fork/app-lifecycle-port.md:198 (§3.4) still says the preview caption lands as the shared `widget::Tooltip`, while §2.5 of the same file, edited in this range, says it is now a plate of its own, and `caption_element` no longer uses `Tooltip`.

**Scenario.** The next person working on the picker reads overview-port.md, the document named for it, and starts to port a caption that exists, or looks for a backdrop hook that was removed with the layer rules.

**Recommendation.** Rewrite those three passages to what is true now, and point overview-port.md at app-lifecycle-port.md §2.5 for the caption and its divergence.

**Verifier.** overview-port.md:593 says the caption and app icon are 'Still missing from the overlay', but PreviewChrome in src/ui/window_preview.rs draws both, and app-lifecycle-port.md:211 marks them done. overview-port.md:31 names place_within_backdrop; git grep at head finds only that line, while at 7e057b9c the name was in src/layer/mapped.rs, src/layer/mod.rs and src/handlers/xdg_shell.rs, so this range removed it. app-lifecycle-port.md section 3.4 says the caption lands as widget::Tooltip, while section 2.5 describes the plate and caption_element paints its own; in window_preview.rs, Tooltip now appears only in a test. Section 3.4 is worded as a plan, but nothing marks it as superseded.

**Verifier's recommendation.** As proposed. The L3 line at app-lifecycle-port.md:211 also names widget::Tooltip and should change with it.

### Tenets 6. The rule that `unsafe` stays in named places names no places, and the exception covers only the Vulkan code

*Reported as mismatch, low. Verdict: confirmed, mismatch, low.*

**Evidence**

docs/disciplines.md:17 says '`unsafe` stays in named places' and that each block states its invariant. Searching the tree for 'named place' finds only that line and the review script's prompt, so no list exists. No lint holds it either: `undocumented_unsafe` finds nothing. exceptions.md:71 excuses blocks without a reason in synoik-vk and the Vulkan renderer only. A scan for a SAFETY comment within four lines above each `unsafe {` finds none in src/screencasting/pw_utils.rs (12 blocks), src/system_compositor/protocol.rs (10), src/backend/vulkan_scanout.rs (8) or src/utils/spawning.rs (7), and 7 of 16 in src/system_compositor/outer.rs. The scan does find them in synoik-login/src/pam.rs (29 of 29) and synoik-splash/src/keyboard.rs (19 of 19).

**Scenario.** A new `unsafe` block lands in a D-Bus or UI module with no reason. Nothing in the rule, the exception or a lint says that it is out of place, and a reviewer cannot tell it from the accepted ones.

**Recommendation.** List the places in disciplines.md. Turn on clippy's `undocumented_unsafe_blocks` with an `#[allow]` on the Vulkan modules, which makes the exception checkable, and write the missing reasons in the few other files. If that is too much now, widen the exception to say what is true.

**Verifier.** docs/disciplines.md:17 names no places; git grep for 'named place' and 'undocumented_unsafe' finds only that line and the review script's prompt (scripts/reviews/design-review.workflow.js:126). exceptions.md excuses only synoik-vk and the Vulkan renderer. My own scan (the word 'safety' within four lines above each `unsafe {`) finds no reason on 12 of 12 in src/screencasting/pw_utils.rs, 10 of 10 in src/system_compositor/protocol.rs (some in its tests), 8 of 8 in src/backend/vulkan_scanout.rs and 7 of 7 in src/utils/spawning.rs. In outer.rs, 9 of 16 lack one; the finding's 7 is the number that have one. The gap is wider than 'a few other files': src/app_system.rs, src/utils/signals.rs, src/backend/nested.rs, src/ui/panel.rs, synoik-splash/src/plymouth.rs and others also have blocks without a reason. vulkan_scanout.rs could be read as part of 'the Vulkan renderer', but it is under src/backend.

**Verifier's recommendation.** List the places in disciplines.md. Enable clippy::undocumented_unsafe_blocks with an #[allow] on synoik-vk, src/render_helpers/vulkan and src/backend/vulkan_scanout.rs, and write the reasons elsewhere: roughly 20 files, so a task of its own. Until then, make the exception say that several libc and PipeWire modules lack reasons too.

### Tenets 7. The new caption plate repeats helpers the toolkit already has

*Reported as cleanup, low. Verdict: partly, cleanup, low.*

**Evidence**

src/ui/window_preview.rs:387 builds a `DefaultHasher` by hand to make the bake's revision, while `widget::Revision` (src/ui/widget/mod.rs:2448) exists for this and src/ui/app_grid.rs:2392 uses it. `caption_element` also recomputes the shadow's reach (`blur * 1.5 + 1.` plus the offset), which `widget::bake_card_shadow` already owns.

**Scenario.** The shadow reach or the way revisions are folded is changed in the toolkit. The caption keeps its own copy, and its shadow is clipped or its bake keyed differently from every other widget.

**Recommendation.** Use `widget::Revision::new().of(&text).done()`, and take the padding from one shared function next to `DropShadowSpec`.

**Verifier.** The facts hold. src/ui/window_preview.rs:389 hashes with a bare DefaultHasher although widget::Revision (src/ui/widget/mod.rs:2438) wraps the same hasher for this purpose. Line 381 repeats the `blur * 1.5 + 1.` reach of bake_card_shadow (widget/mod.rs:2590); those are the only two copies in src. The scenario is overstated: a change to Revision could not make this bake wrong, because its key only has to be consistent with itself, and the caption is not the only holdout, as src/ui/message_dialog.rs:619 does the same. The padding is not a plain copy either: the caption adds the offset on every side and bakes shadow and plate into one texture, while bake_card_shadow makes a separate texture with the offset only at the bottom. Only the blur reach is really shared.

**Verifier's recommendation.** Use widget::Revision here and in src/ui/message_dialog.rs:619. Add a small DropShadowSpec::reach() returning `blur * 1.5 + 1.`, used by both bake_card_shadow and caption_element, and let each keep its own handling of the offset.
