# Disciplines

How we fix, test and claim things in synoik. `CLAUDE.md` holds the conventions and the rules of the
code; this file is what a [design review](reviews/README.md) checks beside them.

## Fixing

- **Prefer a structural fix.** Ask whether a future call site could still get it wrong. If it can, it
  is a patch. A hazard you can describe is one to fix now, and then look for in the neighbours.
- **One fact has one owner.** Two values that must agree are one value; everything else derives from
  it or holds a key to it. A cache holds the key of everything it was made from.
- **Bad state does not compile.** Ids, scales and coordinate spaces get types of their own. An
  operation valid in one state only takes a value that only that state can produce.
- **Refuse at the trust boundary, assert behind it.** A client, a bus peer, a saved file or a font
  never takes the session down or reads what it was not given: its input is checked and refused by
  name. An `assert!` is for a mistake of ours.
- **`unsafe` stays at the edges**: Vulkan (`synoik-vk`, `src/render_helpers/vulkan/`), DRM and dmabuf,
  PipeWire, PAM, and system calls that have no safe wrapper. Each block says which invariant holds and
  who upholds it, in a `SAFETY:` comment; clippy refuses one without. The Vulkan code is the exception
  (`docs/reviews/exceptions.md`).
- **After a round of fixes, review the fixes.** Each one is a new design.

## Testing

- **Each behaviour fix has a test, and the test is seen to fail without the fix.** A pinning test that
  passes before the fix is the wrong test. It drives the real `State`, never a copy of the logic.
- **An invariant gets a sabotage entry** in `scripts/sabotage-sweep.py`: the edit that breaks it, and
  the test that must catch it. An entry that survives is a hole. Move a bound, never delete it: the
  test may feed it an enormous value.
- **An assertion about a limit uses a literal.** Phrased in the constant it guards, it cannot fail.
- **Each property gets the cheapest checker that can hold it**: a type, a lint (`clippy.toml` holds
  the timers), a unit test, a corpus test, a Vulkan render test, and a seat for what only a seat shows.
- **Have an oracle.** The gnome-shell and mutter checkouts, the protocol specification, the Vulkan
  validation layer, a real client. Compare output, not opinions, and cite the file.
- **Sample an animation mid-way, a rate more than once, and a cache with two outputs.** The endpoints,
  the first sample and the single display are where these bugs do not show.
- **Pixels settle what is on the screen**, and a capture cannot show a missing repaint: compare the
  slot the display was given.
- **A change is done after `cargo test --workspace`**, and after a renderer change also with
  `SYNOIK_VK_VALIDATION=1`, judged by the exit status.

## Claiming

- **An unrun test is absent, not passing.** Read the skipped list. A filter that matches nothing
  passes, `cargo test` without `--workspace` leaves crates out, and a render test without a device
  returns early and reads as ok.
- **Check that what was measured is what was built**: the right commit, a build that succeeded, and
  the binary the session really runs. `cargo test` does not rebuild `target/debug/synoik`.
- **Before believing "no difference", name the result that would have shown one**, and check that the
  tool can show it. A metric at exactly zero is suspect.
- **A correlation is reported as one** until a run that varies one thing alone has been made.
- **A failure without an explanation is reported as unexplained**, with what was tried. A passing
  retry does not explain it.
- **A failure that was there before is still reported**, with the run on the unchanged code that
  shows it.
- **Look at the live failure before bisecting or theorising.** It is still there to be asked.

## Writing

- **Documents and comments say what is true now.** History goes in the commit message.
- **A deliberate difference from GNOME is recorded** in its port document, with the test that pins it.
  One that changes behaviour across a subsystem is also listed in
  [`reviews/exceptions.md`](reviews/exceptions.md).
