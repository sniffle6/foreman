# Diff window: dense panes

**Status: built on `diff-dense-panes`, tests green, not yet judged in the
app.** Both open decisions at the end are settled: dense panes, branched from
`main` after `git-on-remotes` was fast-forwarded into it.

## The problem

In the Diff window a block that exists on one side only is padded with empty
filler rows on the other side, so both sides stay level. A large deletion
shows half a screen of nothing. Rider keeps both sides dense and joins them
with a ribbon in the middle gutter. The user compared the two and named this
as one reason they still review in Rider.

## The design

Both sides paint their own lines with no filler. The scroll offset keeps the
meaning it has today: a position in aligned rows.

- **Scroll stays in aligned-row space.** The marker strip, `step_block`, F7,
  the Home/End/Page keys and the scroll extent in `src/git_history/diff_view.rs`
  `body` do not change meaning.
- **Mapping.** `src/git_history/diff.rs` adds, per `Block`, the count of old
  lines and of new lines before it. Built once on the worker. A binary search
  over blocks turns an aligned position into each side's dense line. Inside a
  block the shorter side advances at `shorter / longer` rate; through a pure
  deletion the new side stands still.
- **Anchor.** The two sides are level at one line a third of the way down the
  viewport. That is where F7 already lands a block. Each side's offset is
  clamped at the file's start and end.
- **Painting.** `paint_row` becomes a per-side painter. Each side is
  virtualised on its own line range. The gutter gets one straight-edged quad
  per visible block, joining its old span to its new span. `show_rows` gives
  way to `show_viewport` over a blank of the same total height.
- **Per-frame cost.** Two binary searches and one quad per visible block. No
  new allocation and no text layout in the paint path.

## What it costs

- Paired lines in an uneven `Modified` block are level only at the anchor. The
  ribbon carries the pairing. Rider behaves the same way.
- `large_diff_paints_only_viewport_rows` and the tests that use fixed pixel
  positions need rewriting: the drawn range becomes one range per side.
- The feel of the anchor and the edge clamps can only be judged in the app.
- The Diff window has no text selection and no per-row hit testing, so nothing
  else depends on the rows being level.

## Rejected: collapse the filler run into a stub

Keep the aligned rows; shrink a one-sided filler run beyond a few rows to a
short stub with a connector in the gutter.

Rejected because one row index means both sides have the same height. Shrinking
a 200-row filler run also shrinks the 200 removed lines beside it. That is a
fold: it closes the hole by hiding the deletion, which is the thing under
review. As click-to-expand, the hole returns on expand.

## What this does not fix

After this the Diff window still reads differently from Rider, biggest gap
first. The Rider side of this list is from memory, not a side-by-side check.

1. No syntax colour. Needs a highlighter dependency; its own session.
2. Changed text is one run per line (`diff.rs` `trim`: common prefix and
   suffix removed). Rider marks each changed word.
3. Blocks are git's hunks, with removed line *n* paired to added line *n*.
   Rider splits a large rewrite into smaller changes.
4. Long unchanged stretches are not folded.
5. Ribbons are straight quads, not curves.

Items 2 and 3 decide whether a ribbon points at the right thing. Word-level
highlight is the suggested follow-up: parser-only, no new dependency.

## Open decisions (the user's)

- **Layout.** Go ahead with dense panes, or prototype the fold beside it
  first. The user asked whether dense panes will "feel like JetBrains"; the
  answer given is the list above.
- **Branch.** The work is unrelated to Remotes, but the current look of the
  Diff window lives on `git-on-remotes`, unmerged. Either branch off
  `git-on-remotes`, or merge that to `main` first and branch from there.

## Starting cold

- The exe cannot be rebuilt while a dev build from `target\agent` is open.
  Check with `Get-Process foreman | Select Id, Path`.
- Focused tests: `cargo test --target-dir target/agent git_history`.
- The tests at the bottom of `diff_view.rs` were not read when this was
  written. Read them before changing `body`.
