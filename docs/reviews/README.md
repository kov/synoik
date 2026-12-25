# Design reviews

A design review asks whether the shape of the code is still right, given the defects it has had and
the work that comes next. It is not a hunt for bugs in one diff, though it finds some.

**When:** at the end of each milestone or large piece of work, and on request. It covers the commits
since the last review, and looks past the diff where the question needs it.

## What it is held against

- `CLAUDE.md`: the tenet that GNOME's way replaces niri's, reference-first, toolkit-first, the frame's
  submit.
- [`../disciplines.md`](../disciplines.md): how we fix, test and claim things.
- The design documents: `docs/fork/STRATEGY.md`, `docs/fork/foundation.md`,
  `docs/fork/frame-submit-discipline.md`, and the port document of each subsystem in the range. They
  say what is true now, so a document the code contradicts is a finding too.
- [`risky-patterns.md`](risky-patterns.md): shapes that have cost synoik real bugs.
- [`exceptions.md`](exceptions.md): what we do differently on purpose, and what pins each case.
- The oracles: `~/Projects/gnome-shell`, `~/Projects/mutter` and the protocol specifications.

## Three reviewers, one focus each

They run in parallel and change nothing.

- **Overall.** Does the design need to change, given what was learned? Group the defects fixed since
  the last review by cause. Which groups share a shape the types still allow?
- **Ahead.** Given what is to be built next, should the design change now?
- **Tenets.** Does the code keep the spirit of the documents above? Is each recorded exception still
  true, and is one missing?

Each also looks for complexity that exists only for testing: a public knob, trait or parameter that
production never varies.

## Rules for a reviewer

- Work at the fixed base and head commits given. The checkout may have moved on.
- Read the last review first. Do not repeat what was acted on or declined without new evidence, and
  then say what is new.
- Evidence is `path:line` that was read at the head commit. A claim about GNOME cites its file too.
- To claim that something is absent, name the search that would have found it, and a control that
  shows the search works.
- Read only files that git tracks. The checkout also holds private ones.
- Run nothing: no builds, no tests, no session, no git state changes. Where only a run can settle a
  claim, name the run.
- At most eight findings, the most important first. Few is a fine result.
- Say what holds up and how that was checked, and what was not covered.

A finding has a title, a kind, a severity (high, medium, low), its evidence, a concrete scenario in
which something goes wrong, and a recommendation. The kinds:

| Kind | Meaning |
|---|---|
| `bug` | wrong by any standard |
| `mismatch` | differs from its reference, GNOME's source, a protocol or our own design document, and no exception records it |
| `design-change` | restructuring, or a new difference from GNOME, that needs the owner's decision |
| `cleanup` | local quality, no change in behaviour |

## A second agent tries to refute

One verifier per focus takes the findings and tries to break each: it reads the cited code, traces
whether the scenario can happen, and checks whether a test, a document or an earlier decision covers
it. It adds no findings of its own. It answers `confirmed`, `partly`, `refuted` or `needs-a-run`
(naming the run), and corrects the kind, severity and recommendation where they are wrong.

That makes six agents for a full review.

## Acting on it

1. **A finding is a hypothesis.** Re-read it at its lines and reproduce it by running the code before
   fixing it. Neither the reviewers nor the verifiers ran anything.
2. **Bugs, mismatches and cleanups are fixed without asking**, each by `docs/disciplines.md`: a test
   seen to fail first, and a sabotage entry for an invariant.
3. **Design changes go to the owner**, written up with a recommendation.
4. **Review the fixes.** One read-only pass over the round's fixes: each is a new design.
5. **Save the review whole** as `docs/reviews/<date>-<topic>.md`, with every verdict and what became
   of each finding. The next review reads it. A weakness in someone else's code that is not public
   yet is named by its place only.
6. **Update the two lists.** A new class of bug goes into `risky-patterns.md`; a decision to differ
   goes into `exceptions.md` with its test.

## Running it

`scripts/reviews/design-review.workflow.js` runs the six agents in Claude Code's Workflow tool; its
header describes the arguments. It costs six agents, so it runs when the owner asks or agrees.
Without that harness, the sections above are the brief to give each reviewer.
