# Bugs

Known defects in the current code. Plans and open questions are in
TODO.md.

## kettle-ui core

- Frozen islands restore infinities as NaN. They could be saved as strings
  or tagged numbers instead.

## kettle-ui-iced

- Text fields of a frozen island are low-contrast (iced's disabled style),
  which makes the result hard to read.
- Two updates in quick succession may cause unpleasant flicker, especially
  if both change the layout. The fix is either to add some delay when
  applying updates, or to implement atomic updates in `kettle-ui`.

## hob-headless and hob-cli

- Output in hob-cli interferes with the prompt and with what the user is
  typing. Stopgap: the prompt is shown only after output has paused for
  50 ms (and not at all if stdin isn't a terminal), and output overwrites
  it. A real fix needs line editing that redraws the input line.
- Log records are kept in memory without limit (for `messages`), like in
  the GUI.
- Derived state is computed on the server thread, so a slow computation
  holds up everything else (see kettle-ui-headless in DECISIONS.md).
- hob-cli quits at the end of piped input without waiting for commands
  still running, so their output is lost (and a command may be killed
  mid-way): `printf 'note x\n' | hob-cli` with a new `HOB_NOTES` file
  prints nothing, as creating the database takes a moment.

## hob-mcp

- If a command makes hob exit before hob has replied to `run` (hob-headless
  starts it first), `run` fails with "hob has exited" and the command's
  block isn't reported as interrupted, since the bridge never learned it.

## hob-mcp-test-client

- Flaky test: `shows_notifications_in_the_block` sometimes gets the
  server's log notification and progress/info lines in a different order
  (seen once in six runs).

## Note commands (hob-notes)

- Dates in `notes show` use SQLite's local-time conversion, while the
  rest of hob uses jiff.
- A note edited so it's no longer a TODO note keeps its active or done
  status, and then `done` and `notes reopen` refuse it.

## Logging

- A dependency that logs many different messages (e.g. with a changing
  number in them) still adds them all; they may need a limit.

## hob-gui (shell)

- PageUp and PageDown in a text area move its cursor and also scroll the
  scrollback (the shell's bindings work anywhere).
- Log records cleared by `clear` are kept only in memory, so `messages`
  no longer lists them after a restart.
- Output of a command still running is never trimmed, so a command that
  prints without end (e.g. by accident) grows memory and the session file
  without limit. See the `hob-session` plan in TODO.md.
- Edits in a live island are only saved on close (or with the next
  scrollback change), so a crash loses them.
- Upstream (iced): if the Wayland connection breaks (e.g. the compositor
  sends a protocol error), hob prints "Protocol error ..." a few hundred
  times and then exits with status 0, because iced ignores the event loop's
  error (see ICED_WISHLIST.md). Seen in agent-compositor, which sends
  `xdg_toplevel.configure(0, 0)` when switching a window to client-side
  decorations; winit's title bar (sctk-adwaita) then creates a 0-wide
  buffer.
- Upstream (winit 0.30 on Wayland, calloop): releasing a repeating key
  sometimes logs "[calloop] Received an event for non-existence source"
  (about 1 in 10 key releases). If the key release and the due repeat
  timer come back from the same poll, the Wayland event goes first and
  winit removes the timer; calloop then warns about the timer's event.
  Harmless: no key is lost or repeated. Still present in calloop 0.14.
