# Scrollback and islands: TODO

A subproject: how hob-gui presents commands, their output and their
islands. Decisions are in DECISIONS.md here; everything below is ideas
and open questions, nothing decided yet. Partly inspired by how chat apps
(Discord in particular) improved on IRC: richer presentation, little
clutter, details a hover away.

## Goal

Make each kind of island fit in well, while the scrollback stays a
simple record of what happened.

## Kinds of island

Live islands mostly fall into four kinds:

| | Status | Confirmation | Form | Applet |
|---|---|---|---|---|
| Example | Progress bar | "Overwrite?" | `notes add` | Notes search |
| Takes input | No | One choice | Several fields | Continuously |
| Who waits | The user, on the command | The command, on the user | The command, on the user | Nobody |
| Lifetime | The command's work | Seconds | Until submitted | As long as it's used |
| Needs attention | Only at the end | Yes, now | Yes, but the user asked for it | No |
| Frozen | Final state | One line: question and answer | What was submitted | Little value: "closed" |

Where each might fit:

- Status: updates in place, never moves. The natural thing to pin for a
  background command; could shrink to a progress mark in the gutter.
- Confirmation: interrupts, so it shows at the bottom where the user
  looks, even from a background command (where the current scrollback
  buries it). Shrinks to one line once answered.
- Form: usually why the command was run, so it's already where the user
  looks. A long one could go in a tab.
- Applet: a place to work, not an event, so it fits a chronological
  record badly. The natural candidate for a command tab.

Open:

- hob can't reliably tell the kinds apart (a form and an applet can look
  the same), so an island might declare its kind, as a hint for where to
  show it. That's a new kettle-ui option; headless clients could use it
  too.
- A command can show several kinds over its life (`cp`: status, then
  "overwrite?", then status again): each island placed by its own kind.

## Chronological scrollback

Long-running commands are like the participants of a chat: each produces
output independently. Now, output is appended to its command's block,
which for a background command is likely far up the scrollback.

- Instead, the scrollback could be ordered by time: new output goes at
  the bottom, labeled with its command (`[12] cargo watch`), and
  consecutive output of one command is joined, so a single foreground
  command looks as it does now.
- The command's first block then starts a thread, with a stub leading to
  the rest ("14 more lines, 2 minutes ago"); the full per-command view is
  its tab.
- Newly shown islands are new entries at the bottom; changes to an
  existing island stay in place.
- Noisy commands (a log watcher) would flood it: a command could be
  quieted, its output going only to its own view, with an unread count.
  Maybe the default for background commands.
- What counts as one entry: each print, or output joined until another
  command's comes in?
- The scrollback becomes a list of entries, each a stretch of one
  command's output; they need stable keys for scroll anchoring. The
  session file already is such a list (see "Session file" in
  ../DECISIONS.md); hob-gui still groups it into blocks when loading.
- hob-cli already prints events as they come, labeled with their block:
  a plain-text version of this to look at.

## Pinning and command tabs

- Pinning a command's island, so it isn't buried in the scrollback.
- A tab per running command (not per island, as before the scrollback),
  the command staying in the scrollback too.
- Pinning and tabs may be one feature, a view of running commands; the
  kinds of island suggest which (status pinned, applets tabbed).
- A live island shown in several places is live in only one; the others
  show a stub, or a frozen copy clearly labeled as a secondary view.
- Separate scrollbacks are for workspaces (see ../TODO.md), not tabs.
- Attention: a command waiting for input (a confirmation) is more urgent
  than one that just printed more; a list of running commands or a tab
  could mark the two differently.

## Presentation of blocks

- A block's details: command line, working directory, start time,
  duration, how it ended, whether it's still running. Show little by
  default; the rest on hover.
- A status mark in the gutter (running, succeeded, failed) as a visual
  anchor for where each command starts.
- Grouping consecutive blocks: show the working directory only when it
  changes, times only on hover, with a divider after a long gap; quiet
  successful commands (`cd`) take one line.
- Actions on a block, on hover: run again, copy the command line or the
  output, pin, open in a tab.
- Everything on hover needs a keyboard path too (selecting a block with
  keys, then an action key), and headless clients should still get the
  hidden details.
- Recalling the command line of a selected block into the prompt.
