# TODO

Plans and open questions. Decisions already made are in DECISIONS.md;
known bugs are in BUGS.md.

What's most important is to get the core primitives right. UI polish can
come later.

## Larger plans

A rough order: pinning and command tabs (see scrollback/), then the
widgets below (a prompt widget, subislands), workspaces, the first
version of resources, a character grid, and running commands out of
process. The last two are what replacing a terminal with hob needs, an
eventual goal.

- **Workspaces:** for separating unrelated work, each with its own
  scrollback, history, working directory and running commands, and its
  own config (e.g. project-specific aliases) on top of the global one.
  Notes stay global. Could give an agent connected through hob-mcp a
  workspace of its own. Open: one interpreter per workspace or a shared
  one (decide before resources, whose variables would belong to a
  workspace), and saving a session per workspace.
- **A `hob-session` crate:** what happened in a run, for frontends,
  whether it's saved or not. hob-core would then be only the command
  side (interpreter, `Context`, `Request`), which command crates depend
  on and which out-of-process commands would run on their side.
  - It would hold the in-memory model now in hob-gui: commands and their
    records, with sequence numbers and times, taking a command's requests
    and stamping them as they arrive, merging prints, `clear`, private
    lines, and answering `log_records` and `running_commands` (which
    hob-headless now does with its own `records` and `running`). So every
    frontend gets times, and hob-gui would only show the model.
  - Trimming, always: memory has to be bounded too, not only the file
    (a command printing 10 GB by accident). `Limits` would then bound
    memory, and the file follows. Today `Trim` measures by serializing
    the whole scrollback on every save; without a file to save, the model
    would need to keep a running size instead. A running command's output
    is never trimmed now, so a runaway command isn't bounded even with
    a file: its old text and log records could be dropped too, keeping
    its live islands. (`!COMMAND` already stops at 1 MiB.)
  - Saving and restoring, optional: `Session`, `Record`, the file
    format, and `History` (the session saves it, and private lines tie it
    to the scrollback). All of these move out of hob-core; only hob-gui
    uses them now.
  - Live islands are frontend types (hob-gui's `kettle_ui_iced::Island`),
    so the model would be generic over them, needing only a way to
    freeze one. No GUI toolkit in it, like hob-core.
  - Rejected: putting the model in hob-core, the smallest move since the
    format already is there. Nothing in hob-core needs it, command crates
    would carry it for nothing, and it's on the frontend's side of the
    line out-of-process commands would draw.
  - Makes easier: hob-mcp saving a session (see hob-headless and hob-mcp
    below), a session per workspace, the chronological scrollback (a flat
    model belongs here, not in hob-gui), and times in the headless
    protocol. Best done as the first step of whichever comes first.
- **Out-of-process commands:** a `kettle-ipc` crate bridging an island in
  another process to the GUI host. Islands can already be serialized
  (hob-headless's protocol, `kettle-render`'s JSON), which may be a
  start. New widgets should keep this in mind.

## kettle-ui core

### Dependency tracking

- Option to highlight outdated values (being recomputed, or waiting for
  derived state they depend on). `Model::is_outdated` already tells the
  backend which they are.
- What to do when a computation panics. For now, the old value stays until
  one of the inputs read before the panic changes. Alternatives: show an
  error in place of the value, or treat it as a bug and abort (at least in
  strict mode, where reading undeclared state panics on purpose but is
  currently caught like any other panic).

### Actions

- Nothing shows that an action is running (it may be slow); backends could
  disable its button or mark it, like outdated values.
- The outline doesn't tell an agent that a button runs an action and keeps
  the island open; maybe mark it (e.g. `(action)`).

### Frozen islands

- Should buttons of a frozen island be shown at all?

## Widgets

The widget API is defined in kettle-ui core; kettle-ui-iced renders it.

- **`suggestions()`:** make it a full-featured autocomplete widget, with
  suggestions selectable by keyboard like in an IDE. (Currently it only
  supports clicking.) Or keep it as it is, which has its uses, and add a
  prompt widget instead: a text field with Tab completion like hob's own
  prompt (which lives in hob-gui; moving it into kettle-ui-iced could let
  hob-gui use the widget).
- **Subislands:** a widget whose content can be swapped, for changing
  parts of an island dynamically. An exception to the widget tree being
  fixed once built, at explicit points. Open: field ids inside a swapped
  part, and how headless outlines show the swap.
- **Character grid:** monospace, for terminal emulators (e.g. `!COMMAND`
  through a pty) and code editors.
- **Keyboard:** buttons can't get focus (iced can only focus text inputs;
  checkboxes have our own wrapper), so a button's key without Alt works
  only while the island as a whole has focus.
- Revisit button keys. They're allowed without Alt in islands with
  checkboxes (but not text fields), yet work only once focus has moved
  past the last checkbox, so they're hard to discover there; and in a
  checkbox, `y`/`n` mean something else than a button's `[y]`/`[n]`.

### Images

- Opt-in lossy compression for lossless images: lossy JPEG XL can still be
  visually transparent. The key would then have to include the setting.
- Images are decoded on the UI thread when first shown, which can stall it
  for big images; decode in the background, or when the image is made.
- Color management: ICC profiles are kept when compressing, but ignored when
  showing images.
- The session is saved in full after every change, images included, so a
  session with big images is slow to save.
- The headless protocol has no times, working directories or endings
  (succeeded or failed) of commands, which the session now records.
- hob-headless resends a live island's images with every change of the
  island; clients could get each image once.
- Animated images show only their first frame.
- hob-mcp sends JPEGs (and recompressed ones, reconstructed) as they are,
  with their Exif orientation tag. A client that ignores the tag shows a
  rotated photo sideways, and the size in the outline (after orientation)
  doesn't match. Unchecked whether MCP clients or the Claude API apply it;
  if not, decode and rotate JPEGs whose orientation isn't the default.

## kettle-ui-iced

- **Smart layout:** automatically insert all necessary gaps, so the UI looks
  good without manual spacing adjustments. The spacing itself stays fixed;
  only where the gaps go becomes automatic. (Done so far: widgets with
  nothing to show get no gaps.)
- Post-MVP: some global styling customization. It will be set by the host
  application, not the island, and may be iced-specific.

## kettle-ui-headless

- Show outdated values in the outline (relevant only if computations become
  asynchronous, e.g. for agents with timeouts).

## hob-headless and hob-cli

- The protocol has no version, so a new widget kind breaks older clients
  (they drop islands that use it). Consider one, e.g. a `hello`
  notification with a version, or a version on islands.
- Whether the text outline is the right thing to show an agent; hob-mcp
  hasn't been tried with a real agent yet.
    - The outline works fine, but simplifying it and converting to Markdown
      would reduce noise for the agent.
    - Hypothesis: for smaller models, it might also help to reduce jargon,
      e.g. "island" -> "form" or "view", "frozen" -> "non-interactive".
- hob-mcp has no tool for picking a suggestion (filling in the text has the
  same effect), and doesn't use MCP notifications or resources.
- hob-mcp could return a PNG of an island (`kettle_ui_iced::render_png`).
- Records of what an agent did, for inspecting later (hob-headless saves
  nothing; see DECISIONS.md):
  - hob-mcp could save a session file (`hob_core::Session`), built from
    the notifications it gets, to open with `hob --preview`. It
    would show only final states.
  - hob-mcp could write a log of the messages to and from hob (one JSON
    line each, with times). It would include the intermediate states its
    results leave out (e.g. each change of a progress bar).
- hob-mcp reports a changed island of the command a result is about in
  full, which is a lot of text for small changes (e.g. a progress bar).
- No completion or history over the protocol yet, and hob-cli has no line
  editing.
- hob-cli runs piped lines without waiting, so a script can't act on an
  island (`/type` before it's shown fails with "no live island"). It could
  wait for a live island before a `/` line, or have a `/wait`.
- hob-cli's `/type` takes one line, so it can't put several lines into a
  text area.
- hob-cli prints changed lines of an island only if no lines were added or
  removed; otherwise it prints the whole island again.

## hob-core (command interpreter)

- Longer help for a command (a paragraph, examples), beyond the usage and
  options that `help COMMAND` shows from its declared arguments.

- `!COMMAND`: there's no way to stop a shell command, or to give it input,
  and it's left running when hob exits. A pty would give programs colours
  and progress output, but would need a terminal emulator to show it.

- The working directory is saved with each command, but isn't shown
  anywhere but by `pwd`. The prompt, or each block's command line, could
  show it (see scrollback/TODO.md). Likewise a command's times and how it
  ended.
- Deleting a command from the scrollback and the session (e.g. a block
  action). It should take all its records, the images only it used, its
  log records kept for `messages`, and its line from the history. History
  lines aren't tied to commands, and the same line may have been entered
  by commands that are kept: the history could record command IDs, or
  deleting could remove only one occurrence of the line.

## Filesystem commands (hob-fs)

- More commands: `mkdir`, `touch`, `rm`, `cp`, `mv` (`rm` could ask to
  confirm, like `exit`), maybe `cd -`.
- `ls -l` (sizes, times, permissions), possibly as an island with a table
  rather than text.
- `cat` could show big files in parts, or a binary file as hex.

## Git commands (hob-git)

- Commands that change the repository, as islands: `git commit` with a
  checkbox per changed file (staging) and a text area for the message;
  `git switch` picking a branch with suggestions. Note that gix runs no
  hooks and doesn't sign commits; decide whether that's acceptable or
  whether those should run the `git` program.
- `log` with more than one line per commit (author, date, body), and
  decorations (branch names); `show`.
- `diff` of particular paths or commits; colours (needs styled text,
  which kettle-ui doesn't have).
- `branch` doesn't show upstreams or ahead/behind counts.
- Long operations (`status` in a huge repository) can't be interrupted.

## Note commands (hob-notes)

- More TODO sources (e.g. Git: uncommitted changes), and a better choice
  of which 3 items to offer than oldest first, in turn.
- `notes list` shows everything at once; no paging or sorting.
- `notes search` matches words as substrings of the title and text only
  (not categories), and reads all the notes on every change; a full-text
  index (SQLite FTS5) would scale better and rank by relevance.
- Completing IDs (`notes show <Tab>`), with the notes' titles, and
  category names (`notes list -c <Tab>`).
- Categories can be set only through the islands; maybe `note -c NAME
  TEXT…` (but `note`'s text is free-form, so no options yet).
- Edits by two commands at once aren't detected (the last one wins).
- `todo` is the only tag. More tags with a meaning, and maybe tags the
  user defines; `notes show` and `notes list` would then show tags.
- `note TEXT` only prints "Saved note #ID.". It could show the new note:
  maybe all notes (with a limit), or a frozen island, as if the note had
  been entered interactively.
- `notes browse` could offer editing (or marking done) the note shown;
  a plain button ends the island without saying which note was shown, so
  it'd need the id in a field or a way to read named state at the end.
- `note`'s text is free-form, but quotes are still parsed, so an
  apostrophe has to be quoted. Its arguments could be left unparsed.
- A way to write a new text and make the existing text the title.
- Scratch notes: temporary notes for pinning something down for a short
  while, not shown by `notes list` and cleaned up automatically somehow.
- Reconsider these:
  - A title starting with `-` needs `--` before it (`title -- -x`).
  - `notes --all` is an error: the flags work only after `list`.

## Logging

- `log` records from threads a command starts go outside its block; only
  those from the command's own thread go into it.
- Record times are only shown by `messages`, in local time (UTC if the
  system time zone can't be found).
- `messages` could filter by source, or colour its output.
- hob-headless's client prints its errors (e.g. a bad message from the
  headless frontend) with hob-headless's `LOG_PREFIX`, so hob-cli and
  hob-mcp label them `hob:`. It could take the prefix from its user, as
  the server does.

## hob-gui (shell)

- How commands, their output and islands are shown (pinning, command
  tabs, a chronological scrollback, fitting each kind of island in) is
  planned in scrollback/.

- An icon, for the desktop file (`Icon=`) and the window.

- A kill ring for the prompt: Ctrl+Y to paste what Ctrl+W, Ctrl+U or Ctrl+K
  deleted, as in readline.
- Multi-line command lines, as a mode the prompt is in only when asked
  (dropped for now; see DECISIONS.md). A sketch, which needs more thought:
  - Normally, Up and Down always browse the history; a recalled
    multi-line entry is shown whole, and Up goes on past it. Enter runs the
    line.
  - Shift+Enter switches to multi-line mode and starts a new line. There,
    Enter starts a new line, Up and Down move the cursor, and Ctrl+Enter
    runs the command (like in island text fields). Escape goes back to the
    normal mode, keeping the text; running the line ends the mode too. To
    edit a recalled multi-line entry, recall it, then switch.
  - The `>` should show the mode (another glyph or colour), since Enter
    does something else in it.
  - In the normal mode, maybe don't break the line at line breaks, but show
    them as a grey `⏎`.
  - When the prompt has a line break in the normal mode, maybe show a hint
    like "press Ctrl+E to expand".
  - Multi-line command lines in the scrollback should line up their later
    lines with the first one's text, after the `> `; messages that quote
    the line (e.g. "Not exiting: … is running") need a look too.
  - A line starting with a line break counts as private
    (`History::is_private` looks at any whitespace).
- Ctrl+R history search. Needs a UI design: a bash-style search in the
  prompt line, or a list of matches?
- Shell completion for `!` could also offer shell builtins (`cd`, `export`,
  ...), variable names after `$`, and paths starting with a variable.
- Completing a path reads its directory on the UI thread, which could
  stall on a slow or network filesystem; so could a command's custom
  completer (e.g. `git log` reading refs), or reading the `PATH`
  directories for `!`.
- There is no way to move focus to the command prompt using only the keyboard.
- Selecting output works only within one printed text or log record; a
  selection can't span several, nor include islands.
