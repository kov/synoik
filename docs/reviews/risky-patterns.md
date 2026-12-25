# Risky patterns

Shapes of code that have cost synoik real bugs. Each entry says how the shape goes wrong, where it
did, and what closes it. Use the list when designing a change, and as the checklist of a
[design review](README.md). A hash is a commit of this repository.

## A bake that does not carry its key

Something is computed once and drawn later, and nothing records what it was computed from. One path
that changes an input forgets to rebuild it.

- A workspace moved between displays kept the shadow of the one it had left: the move refreshed the
  config, and the loop that rebakes the shape skipped workspaces that were off the screen (25b8a67e).
- The popover's hover survived an update of its contents, and lit up whatever control had moved under
  the pointer (6b7d9e24).

**Closes it:** the cache holds the key of every input and compares it where it is read. A cull is then
only a question of speed.

## One slot where there can be several

A single value serves every display, and each one evicts the other's.

- The panel's bar cache, the wallpaper's blur, the preview chrome and the strip's label pills each had
  one slot. Two displays rebuilt it on every frame, and every backdrop blur on both with it (d9bb66ef,
  90fc25ac, 414219fe, 05143de2).
- The icon upload map is shared on purpose, and each surface's first draw wiped it for the others
  (cb499324).

**Closes it:** state is keyed by its output, window or seat from the start. A map with the right key is
still shared if one display prunes it. `assert_quiet_across_outputs` covers each new scene.

## A draw input the damage tracker cannot see

An element's pixels depend on something outside its geometry and commit, or it claims more than it
paints. The tracker then keeps old pixels, or blends over them.

- A rounded element's radius drifted while its instance looked unchanged, and the corner kept the older
  arc (82d7abac).
- A fading popover still claimed its opaque regions, so it was blended over the last frame's copy of
  itself (11b7746d).
- A group that redraws only its damage began each pass with undefined contents, and lost whole tiles
  (f000fac3).

**Closes it:** `Element::draw_key` holds every drawn input, `opaque_regions` is honest both ways, and a
partial pass asks for its old contents.

## An identity minted for something that did not change

A fresh element `Id`, swapchain or buffer tells the tracker that a stranger arrived.

- A fade of the Activities button threw away the whole panel bake on each overview transition
  (d7d049e4).
- A blur's own keep-alive was taken for a foreign owner, so the buffer was rebuilt, which queued the
  next blur, on every frame (af36d86a).

**Closes it:** an `Id` lives as long as the thing drawn. A cache never counts its own consumer as a
reason to rebuild. Tests assert zero rebuilds on a settled scene.

## Freed or reused while the GPU or the display still reads it

Recorded work names a raw handle, and the owner drops it, or draws into it, before the work is done.

- A queued upload did not hold its image. A client that committed and left destroyed it under the
  command buffer, and the device was lost (b547202e).
- A deferred frame held what it sampled, not what it rendered into (de411857).
- A switch between sessions could flip to a buffer that the inner compositor was drawing into
  (bc8f5274).

**Closes it:** whatever records a handle holds its owner until the submit retires, and a slot is given
back only once it has been superseded on the screen.

## An answer that outlives what it was true of

A snapshot is used after the thing it described has moved on.

- Maximizing again before a slow client had shrunk saved the full-screen size as the one to return to
  (43b7622f).
- A window's own transient geometry was read back and sent to it as a configure, which made it
  permanent (0aae1a47).
- A preview raised by hover stayed raised for the whole exit, because hover is recomputed only when the
  pointer moves (8bda8c2d).

**Closes it:** keep what was asked for apart from what the client is wearing. State that an event sets
is also cleared by the end of the mode it belongs to.

## Two numbers compared at different precision, scale or space

- A remembered size with a fraction was compared with one that had been through an integer configure,
  so on a fractional scale a window never got its place back (32226488).
- A bitmap rasterized in physical pixels was tagged with scale 1, right on every scale-1 test
  (3dff0940).

**Closes it:** convert once, where the value enters, and compare both sides after the same rounding.
Tests run at 1.5 as well as at 1.

## A client, or a race, reaches a panic

An index, an `unwrap` or an extent is trusted because our own code always set it. A panic in the
compositor ends the session.

- Closing a window while a cycler was up removed from an empty list, inside a destructor, where a panic
  is an abort (e3904783).
- A drop on a workspace that was culled from the overview unwrapped its missing geometry (9cb3678c).
- A row of zero height gave an infinite scale and a window at NaN (370c2b68).

**Closes it:** a lookup that can miss returns, and says so in the log. A value from a client, a bus or a
file is checked where it enters.

## A second way in that skips the check

A gate is on the usual path, and another path leads to the same place.

- A panel menu over the lock screen let keys through to the desktop, and the overview could open behind
  the lock (ab1f7acd).
- Any program on the session bus could list every window title (f7b12a1c), or watch the keyboard
  (a5c8d089).
- A blocked-out window showed its contents in a cast while it was being resized (c61c6c34).

**Closes it:** one gate that every path passes, denying by default. For each new surface ask what it
does under the lock, in a cast, and to a stranger on the bus.

## A failure that opens, or that nobody hears

- A shield whose unlock channel died became dismissible, so a daemon restart opened every locked session
  (b3eb9673).
- A cold icon returned no texture and the caller drew nothing, so the icon blinked (3c5edebb).
- A subscription on logind's `session/auto` succeeded and never delivered anything (81423ff9).

**Closes it:** decide what each failure leaves standing. Below the lock, it stays locked. A result that
is not there yet keeps the old one.

## Waiting on one thing stops hearing the others

- One `select` over a D-Bus call and its signals let the signal queue fill, and the full queue held back
  the reply. The input method was gone for good (1e70e521).

**Closes it:** a pump of its own for each direction, and a wait with an end after which the user gets on
without it.

## Something runs once per frame that should run once

- The lock screen's per-frame tidying finished every animation, not only the one it was for, so the
  others lasted one frame (93efda38).
- With no vblank, nothing asked for the next frame, and an animation drew one and stopped (af39b14c).

**Closes it:** a per-frame call touches only what it names. A test samples the middle of the animation.

## An input that inherited the wrong target

Focus, pointer, display and workspace each answer "which one?", and the code asks the wrong one.

- A workspace key acted on the display that had focus, not the one under the pointer (679634f1).
- The overview opened with a layer surface still holding the keyboard, or a client's popup its grab
  (9453a995, 23a5412c).

**Closes it:** one function answers for each kind of action, and a mode that takes the screen takes every
grab with it.

## Drawn in one order, hit in another

The render path stacks the scene, and each input path keeps an order of its own. What is on top does
not get the click, or something invisible does.

- An `Overlay` surface was drawn under the panel, and once drawn over it had to be put first in every
  pointer path by hand (728af49f).
- The preview's close button took clicks ahead of the launcher drawn over it, and the dock lost them to
  the bar drawn under it.

- A peeked thumbnail strip was drawn over a desktop widget's menu, and the menu took the click.

**Closes it:** one owner of the order, which drawing and input both ask. For clients' surfaces it is
`src/stacking.rs`. The shell's own chrome still has an order in `render_inner` and one in `contents_under`:
a change to it tests the pair with a click.

## Space taken by one, placed by another

One part reserves room, another lays things out, and the second does not hear that the first changed.

- The panel's strut was unknown to the layer map, so a client's bar went under the panel (d660c574).
- Large Text made the panel taller, and the windows kept the old room.

**Closes it:** one value for the room, and the function that changes it also lays out again.

## A process setting that leaks into what we start

- Applications started with `SIGTERM` blocked, inherited from us, so no logout could ask them to quit
  (cc8d83da).
- A path read from the environment on each call made parallel tests fail one run in six (453ffe7e).

**Closes it:** every launch goes through one function that resets signals, limits and environment. The
environment is read once, at construction.

## A test that could not fail

- A test re-ran itself with a filter that no longer matched anything, and passed for having run nothing
  (1b384de1).
- The fixture closed its loop with half of the real turn, and called itself settled having drawn no
  frame (1d16846d).
- The lock screen kept time by the wall clock, so a test that froze the clock tested something else
  (37c27f74).

**Closes it:** see the test fail first, count what ran, run the session's own code, and put every
deadline on the compositor's clock.

## Sweeping for them

Searches worth running over a tree, whether or not a bug was reported:

- `unwrap`, `expect`, indexing, `as i32` and division on a value that a client, a bus peer or a file sent;
- a new `Option<…>` or `RefCell<…>` cache in a struct that draws every output;
- `Id::new()` outside a constructor;
- a `RenderElement` whose `draw` reads a field that neither `geometry`, `alpha` nor `draw_key` covers;
- `let _ =`, `.ok()` and `unwrap_or_default()` on a D-Bus, PAM, DRM or Vulkan result;
- a D-Bus method that returns user data, or takes input, without `check_sender`;
- a raw `vk::` handle stored without its owner;
- `==` or `>=` between sizes of which one has been through a configure;
- `std::env::var` outside a constructor;
- a comment saying "keep in step with", "must match" or "consistent with";
- a test whose assertion names the constant it guards.
