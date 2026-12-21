//! The hob shell: owns the main window, runs commands, and shows kettle-ui
//! islands in it.
//!
//! The shell itself is plain iced. It works like a terminal: a scrollback,
//! with a command prompt below it. Each command gets a block in the
//! scrollback: its command line, then what it prints, logs and the islands it
//! shows, in order. A live island freezes in place once the user submits or
//! cancels it. The `clear` command clears the scrollback, except for
//! commands still running, and `exit` closes the window.
//!
//! Log records that aren't from a command (from the shell itself, kettle-ui
//! or dependencies, through the `log` crate) are added to the scrollback as
//! notices; errors and warnings among them are shown, except warnings from
//! dependencies, which are rarely something the user can act on. Repeats of
//! a dependency's record are dropped. `HOB_LOG` sets the
//! lowest level shown (`info` by default; `debug` shows debug records).
//! Commands can read all records with
//! [`Context::log_records`](hob_core::Context::log_records).
//!
//! The prompt works like a shell's: Enter runs the command line (it has one
//! line; long lines wrap, and pasted line breaks become spaces). Up and Down
//! browse the history, and Tab completes command names and arguments (the
//! word before the cursor; the rest of the line stays). Tab again, while candidates are
//! listed, picks one (Tab and Shift+Tab move on, as do the arrows, as the
//! candidates are laid out; letters and digits search
//! the candidates, Escape goes back to the line from before). Taking one
//! with Space finishes it, Shift+Space leaves it bare (quote still open),
//! and its delimiter (the `/` of a directory) goes on into it; Shift+Space
//! then cycles between those endings. Tab doesn't move focus. Anywhere, PageUp and
//! PageDown scroll the scrollback, and Ctrl+L clears it (like `clear`). Ctrl+D
//! in the empty prompt, or while nothing has focus, exits (like `exit`), unless
//! commands are running: then it says so, and focuses an island waiting for
//! input. Typing while nothing has focus types into the prompt, and Escape
//! focuses it. The bindings are a table (see the `keys` module), which
//! the config file can change.
//!
//! The config file ([`GuiConfig::config_file`]) is TOML, read once at
//! start, by the shell and the preview. A missing file is fine; one that
//! can't be read or parsed is reported with a notice (not saved), and
//! the defaults are used. In its `[keys]` table, each key (modifiers first, joined by `+`, e.g. `"Ctrl+Shift+L"`;
//! named keys like `Tab`, `PageUp` or `F1`) gets an action, named in kebab
//! case (e.g. `"clear"`, `"delete-word-before"`), or `false` to unbind it.
//! Other keys keep their default bindings. A `[prompt]` table can set
//! `word-chars`: the chars that, besides letters and digits, make up a word
//! for Ctrl+W, like zsh's `WORDCHARS` (without it, words end at whitespace,
//! as in bash). An `[aliases]` table sets the interpreter's aliases
//! ([`Interpreter::set_aliases`]), e.g. `ll = "ls -l"`.
//!
//! Command lines and output can be selected with the mouse and copied with
//! Ctrl+C, one printed text or log record at a time.
//!
//! A newly shown island gets focus, unless the user is busy elsewhere
//! (something other than the empty prompt has focus). When an island
//! freezes and nothing has focus, the prompt gets it back. Islands handle
//! some keys themselves (see [`kettle_ui_iced`]).
//!
//! The history and scrollback are saved as a [`Session`] after every change
//! and on exit, and restored on the next start. Before saving, they're
//! trimmed to [`Limits`] (see [`Limits::from_env`]): the oldest output is
//! dropped when it gets too big (a command whose output was partly dropped
//! says so), and older output loses its images' data when the images do.
//! Commands still running on exit are marked as interrupted. A command line
//! starting with a space is private: neither it nor its output is saved. It
//! stays in the history while its block is in the scrollback.
//!
//! [`preview`] shows a saved session read-only, without an interpreter: there
//! is no prompt, nothing runs, and the session file is never written.

use std::cmp::Reverse;
use std::fmt;
use std::mem;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use hob_core::{
    Choice, CommandId, Ending, History, Interpreter, Level, Limits, LogRecord, Record, Reply,
    Request, Session, SessionError, Start, Trim,
};
use iced::advanced::widget::operation::{
    Focusable, Outcome as OperationOutcome, Scrollable, focusable,
};
use iced::advanced::widget::{Operation, operate};
use iced::keyboard::{self, Modifiers};
use iced::widget::scrollable::AbsoluteOffset;
use iced::widget::text_editor::{self, Content, Edit, KeyPress, Motion};
use iced::widget::{Id, column, container, operation, rich_text, row, rule, span, text};
use iced::{Element, Event, Rectangle, Subscription, Task, Theme, event, padding, window};
use kettle_ui::FrozenIsland;
use kettle_ui_iced::{Island, spacing, view_frozen};
use nucleo_matcher::pattern::{Atom, AtomKind, CaseMatching, Normalization};
use nucleo_matcher::{Matcher, Utf32Str};

use config::Config;
use follow::follow;
use keyed::keyed;
use keys::{Action, Binding, Scope};
use panes::{Min, panes};
use prompt::{BOLD, prompt};
use selectable::selectable;
use sticky::sticky;

mod config;
mod follow;
mod keyed;
mod keys;
mod panes;
mod prompt;
mod selectable;
mod sticky;

/// The target of the shell's own log records.
const TARGET: &str = "hob_gui";

/// The name of the program that saved a session without a name: such
/// sessions are older than names, and were all saved by hob.
const UNNAMED_SESSION: &str = "hob";

/// Configuration supplied by the application running the shell.
#[derive(Clone, Debug)]
pub struct GuiConfig {
    /// The window's title.
    pub title: String,
    /// The window's Wayland app ID and X11 class, which should match the
    /// name of the desktop file.
    pub app_id: String,
    /// The placeholder shown in the empty prompt, e.g. a hint on how to list
    /// the commands.
    pub command_placeholder: String,
    /// Starts the shell's messages on stderr, followed by `: `.
    pub log_prefix: String,
    /// Command lines run on start, in order, as if typed in the prompt (but
    /// not in a preview).
    pub startup: Vec<String>,
    /// The config file to read on start, if any (see the [crate] docs).
    pub config_file: Option<PathBuf>,
}

/// Opens the main window, running commands with `interpreter`, and blocks
/// until it closes. If `session` is given, the session is restored from that
/// file, and saved to it.
pub fn run(interpreter: Interpreter, session: Option<PathBuf>, config: GuiConfig) -> iced::Result {
    let early_log = hob_core::logger::early_log_stderr(&config.log_prefix);
    let level = hob_core::logger::level_from_env(early_log);
    let records = hob_core::logger::install(level, config.log_prefix.clone());
    let limits = Limits::from_env();
    application(
        Some(Arc::new(interpreter)),
        session,
        limits,
        config,
        level,
        records,
    )
    .run()
}

/// Opens the session saved in `session` read-only, and blocks until the
/// window closes. No commands run, and the file isn't changed, even if it
/// can't be read. The program's name is the one saved in the session.
pub fn preview(session: PathBuf, config: GuiConfig) -> iced::Result {
    let early_log = hob_core::logger::early_log_stderr(&config.log_prefix);
    let level = hob_core::logger::level_from_env(early_log);
    let records = hob_core::logger::install(level, config.log_prefix.clone());
    let config = GuiConfig {
        title: format!("{} (preview of {})", config.title, session.display()),
        ..config
    };
    let limits = Limits::default();
    application(None, Some(session), limits, config, level, records).run()
}

/// The shell as an iced application, ready to run. Without an interpreter,
/// it's a read-only preview of the session. The session is trimmed to
/// `limits` when saved. The window is set up as `config` says. Log records
/// that aren't from a command are read from `records`, if given.
fn application(
    interpreter: Option<Arc<Interpreter>>,
    session: Option<PathBuf>,
    limits: Limits,
    config: GuiConfig,
    level: Level,
    records: Option<futures_channel::mpsc::UnboundedReceiver<LogRecord>>,
) -> iced::Application<impl iced::Program<State = Shell, Message = Message, Theme = iced::Theme>> {
    let title = config.title.clone();
    let window = window_settings(&config.app_id);
    let config = Arc::new(config);
    // The boot function is `Fn`, but it's only called once.
    let records = Mutex::new(records);
    iced::application(
        move || {
            let records = records.lock().unwrap().take();
            Shell::new(
                interpreter.clone(),
                session.clone(),
                limits,
                config.clone(),
                level,
                records,
            )
        },
        Shell::update,
        Shell::view,
    )
    .subscription(Shell::subscription)
    // Save the session before exiting.
    .exit_on_close_request(false)
    .title(move |_: &Shell| title.clone())
    .window(window)
}

#[cfg_attr(not(target_os = "linux"), expect(unused_variables))]
fn window_settings(app_id: &str) -> iced::window::Settings {
    iced::window::Settings {
        size: iced::Size::new(640.0, 560.0),
        #[cfg(target_os = "linux")]
        platform_specific: iced::window::settings::PlatformSpecific {
            application_id: app_id.to_owned(),
            ..Default::default()
        },
        ..Default::default()
    }
}

const PROMPT: &str = "prompt";
const SCROLLBACK: &str = "scrollback";

/// The id of the picked completion candidate, kept in view.
const PICKED: &str = "picked";

/// The id of the other listed candidates, to find their bounds.
const CANDIDATE: &str = "candidate";

struct Shell {
    /// Runs commands; without one, the shell is a read-only preview.
    interpreter: Option<Arc<Interpreter>>,
    /// The program's name, as the interpreter has it (or, in a preview, as
    /// the session has it), e.g. for notes.
    name: String,
    /// Configuration provided by the application.
    config: Arc<GuiConfig>,
    /// Where the session is saved, if anywhere.
    session: Option<PathBuf>,
    /// How big the saved session may get; the scrollback and history are
    /// trimmed to fit.
    limits: Limits,
    /// The last error saving the session, so it's reported only once.
    save_error: Option<String>,
    /// The lowest level of log records shown.
    level: Level,
    /// The prompt's text and cursor.
    prompt: Content,
    history: History,
    /// The candidates Tab found, if there are several; shown above the
    /// prompt.
    offer: Option<Offer>,
    /// The completion taken last, while Shift+Space cycles its endings.
    taken: Option<Taken>,
    /// The key bindings.
    bindings: Vec<Binding>,
    /// The chars that, besides letters and digits, make up a word for
    /// Ctrl+W; without them, anything but whitespace does (see
    /// [`deleted_range`]).
    word_chars: Option<String>,
    /// The scrollback, oldest first.
    scrollback: Vec<Item>,
    /// Log records of cleared items, kept for `messages`, but not saved.
    cleared_records: Vec<LogRecord>,
    /// For block and island ids.
    next_id: u64,
    /// The sequence number of the last thing shown, see [`Shown::seq`].
    seq: u64,
    /// Changed to scroll the scrollback to the bottom, dropping the empty
    /// space left there when content got shorter.
    reveal: u64,
}

type BlockId = u64;
type IslandId = u64;

/// Something in the scrollback.
enum Item {
    Block(Block),
    /// A log record that isn't from a command, with its sequence number
    /// (see [`Shown::seq`]).
    Notice(u64, LogRecord),
}

/// Candidates offered by Tab completion. Tab again starts picking one: the
/// picked candidate is filled in to the prompt, and Tab and Shift+Tab (or
/// the arrows) pick another. While picking, letters and digits search the candidates (fuzzy,
/// best match first, picked), and Backspace takes them back. Escape, or
/// Backspace without a query, restores the line from before; Escape again
/// hides the candidates. Anything else that changes the line ends the
/// offer, taking the candidate: its delimiter (`/` after a directory)
/// goes on as completing it alone would, Space finishes it, Shift+Space
/// leaves it bare (all three then cycle its endings, see [`Taken`]), and
/// other text goes after it bare (quote still open).
///
/// Completion works on the line up to the cursor; the lines here are only
/// that part, and `rest` (what was after the cursor) stays after them.
struct Offer {
    /// The candidates, and the line with each filled in.
    choices: Vec<Choice>,
    /// The text after the cursor.
    rest: String,
    /// What's been typed to search the candidates while picking.
    query: String,
    /// The candidates matching the query, best first; all of them, in
    /// order, without one.
    matches: Vec<Match>,
    /// The match picked, while picking (unless none matches).
    picked: Option<usize>,
    /// The line (up to the cursor) from before picking, while picking.
    before: Option<String>,
}

/// A candidate matching an [`Offer`]'s query.
struct Match {
    /// Which of the offer's choices.
    index: usize,
    /// The positions of the chars of its listed name that match, ascending.
    positions: Vec<usize>,
}

impl Offer {
    fn new(choices: Vec<Choice>, rest: String) -> Self {
        let mut offer = Offer {
            choices,
            rest,
            query: String::new(),
            matches: Vec::new(),
            picked: None,
            before: None,
        };
        offer.search();
        offer
    }

    /// Whether a candidate is being picked (or searched for, even if none
    /// matches).
    fn picking(&self) -> bool {
        self.before.is_some()
    }

    /// Finds the candidates matching the query, best first, ties in order,
    /// and while picking, picks the best.
    fn search(&mut self) {
        self.matches = if self.query.is_empty() {
            (0..self.choices.len())
                .map(|index| Match {
                    index,
                    positions: Vec::new(),
                })
                .collect()
        } else {
            let atom = Atom::new(
                &self.query,
                CaseMatching::Smart,
                Normalization::Smart,
                AtomKind::Fuzzy,
                false,
            );
            let mut matcher = Matcher::new(nucleo_matcher::Config::DEFAULT);
            let (mut chars, mut indices) = (Vec::new(), Vec::new());
            let mut scored: Vec<(u16, Match)> = (self.choices.iter().enumerate())
                .filter_map(|(index, choice)| {
                    // Without its delimiter (the `/` of a directory).
                    let name = (choice.delimiter)
                        .and_then(|d| choice.shown.strip_suffix(d))
                        .unwrap_or(&choice.shown);
                    indices.clear();
                    let haystack = Utf32Str::new(name, &mut chars);
                    let score = atom.indices(haystack, &mut matcher, &mut indices)?;
                    indices.sort_unstable();
                    indices.dedup();
                    let positions = indices.iter().map(|&i| i as usize).collect();
                    Some((score, Match { index, positions }))
                })
                .collect();
            scored.sort_by_key(|(score, _)| Reverse(*score));
            scored.into_iter().map(|(_, m)| m).collect()
        };
        if self.picking() {
            self.picked = (!self.matches.is_empty()).then_some(0);
        }
    }

    /// The picked choice, if any.
    fn picked(&self) -> Option<&Choice> {
        let m = &self.matches[self.picked?];
        Some(&self.choices[m.index])
    }

    /// The line to show while picking, and how many chars before its end
    /// the cursor goes: the picked candidate filled in, with the cursor
    /// before its terminator (where typing goes on), or if none matches,
    /// the line from before with the query typed after it.
    fn line(&self) -> Option<(String, usize)> {
        match self.picked() {
            Some(choice) => Some((choice.filled(), choice.terminator.chars().count())),
            None => Some((format!("{}{}", self.before.as_ref()?, self.query), 0)),
        }
    }
}

/// A completion that was taken (by Tab, Space, its delimiter or
/// Shift+Space), while Shift+Space cycles how it ends: with its delimiter
/// (if it has one), finished with a space, and bare (quote still open).
struct Taken {
    choice: Choice,
    /// The text after the cursor, which stays after the endings.
    rest: String,
    /// Which of its endings the prompt shows.
    ending: usize,
}

impl Taken {
    /// The choice taken, if `line` (up to the cursor) is one of its
    /// endings; `rest` is the text after the cursor.
    fn find(choice: Choice, line: &str, rest: String) -> Option<Self> {
        let ending = Self::endings(&choice).iter().position(|e| e == line)?;
        Some(Taken {
            choice,
            rest,
            ending,
        })
    }

    /// The lines with each ending, in the order Shift+Space cycles them.
    fn endings(choice: &Choice) -> Vec<String> {
        let bare = choice.bare.clone();
        (choice.continued().into_iter())
            .chain([choice.finished(), bare])
            .collect()
    }

    /// The line (up to the cursor) with the ending shown.
    fn line(&self) -> String {
        Self::endings(&self.choice).swap_remove(self.ending)
    }

    /// Whether the ending shown is finished with a space.
    fn finished(&self) -> bool {
        self.line() == self.choice.finished()
    }

    /// Moves on to the next ending, and returns its line.
    fn next(&mut self) -> String {
        let endings = Self::endings(&self.choice);
        self.ending = (self.ending + 1) % endings.len();
        endings[self.ending].clone()
    }
}

/// A command line and its output.
struct Block {
    id: BlockId,
    /// Identifies the command in the session.
    command: CommandId,
    /// When it started, and in what order, see [`Shown::seq`].
    seq: u64,
    started: SystemTime,
    line: String,
    /// The working directory it started in; `None` if restored from an
    /// older session.
    cwd: Option<PathBuf>,
    entries: Vec<Shown>,
    /// Whether the command is still running.
    running: bool,
    /// When it finished, if it has and that's known.
    finished: Option<SystemTime>,
    /// How it ended, if it has and that's known.
    ending: Option<Ending>,
    /// Whether some of its output was dropped to keep the session small.
    trimmed: bool,
}

impl Block {
    /// A block of a command started now.
    fn new(id: BlockId, seq: u64, line: String) -> Block {
        Block {
            id,
            command: CommandId::random(),
            seq,
            started: SystemTime::now(),
            line,
            cwd: None,
            entries: Vec::new(),
            running: false,
            finished: None,
            ending: None,
            trimmed: false,
        }
    }

    /// Whether the command was interrupted by exiting, in an earlier session.
    fn interrupted(&self) -> bool {
        !self.running && self.ending == Some(Ending::Interrupted)
    }
}

/// An entry, with when it was shown.
struct Shown {
    /// Orders everything shown in the scrollback, across blocks, for saving
    /// it as records in the order it came.
    seq: u64,
    time: SystemTime,
    entry: Entry,
}

/// Something a command showed.
enum Entry {
    Text(String),
    Log(LogRecord),
    Live {
        id: IslandId,
        island: Island,
        reply: Reply,
    },
    /// A frozen island, with when it was closed, if it was live.
    Frozen(FrozenIsland, Option<SystemTime>),
    /// Saved output that couldn't be restored, e.g. an island saved by a
    /// newer version. It's saved back unchanged.
    Unreadable {
        error: String,
        raw: serde_json::Map<String, serde_json::Value>,
    },
}

#[derive(Clone, Debug)]
enum Message {
    /// The user did something in the prompt.
    PromptEdited(text_editor::Action),
    PromptSubmitted,
    /// A key was pressed (the shell's bindings decide what it does), and
    /// whether a widget took it.
    Key(keyboard::Key, Modifiers, event::Status),
    /// Text was typed, and no widget took it.
    Typed(String),
    /// Text was typed while nothing had focus; it goes to the prompt.
    TypedUnfocused(String),
    /// Performs a bound action; for one that needs the prompt, it has
    /// focus.
    Action(Action),
    /// Performs a bound action while nothing has focus.
    ActionUnfocused(Action),
    /// Moves focus, depending on what has it now (the Id).
    Refocus(Refocus, Option<Id>),
    /// Picks the candidate below the picked one (above, if false), given
    /// the bounds of the listed candidates, in order.
    PickVertically(bool, Vec<Rectangle>),
    /// A request from the command of a block.
    Request(BlockId, Pending<Request>),
    Island(IslandId, kettle_ui_iced::Message),
    /// The command of a block finished.
    Finished(BlockId),
    /// A record from the `log` crate.
    Log(LogRecord),
    CloseRequested,
}

/// Where focus may go, see [`Message::Refocus`].
#[derive(Clone, Copy, Debug)]
enum Refocus {
    /// A new island, unless something other than the empty prompt has
    /// focus.
    Island(IslandId),
    /// The prompt, if nothing has focus.
    Prompt,
}

/// Makes a value that isn't `Clone` or `Debug` fit in a [`Message`]; it can
/// be taken out once.
struct Pending<T>(Arc<Mutex<Option<T>>>);

impl<T> Pending<T> {
    fn new(value: T) -> Self {
        Pending(Arc::new(Mutex::new(Some(value))))
    }

    fn take(&self) -> Option<T> {
        self.0.lock().unwrap().take()
    }
}

impl<T> Clone for Pending<T> {
    fn clone(&self) -> Self {
        Pending(self.0.clone())
    }
}

impl<T> fmt::Debug for Pending<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Pending(..)")
    }
}

impl Shell {
    fn new(
        interpreter: Option<Arc<Interpreter>>,
        session: Option<PathBuf>,
        limits: Limits,
        config: Arc<GuiConfig>,
        level: Level,
        records: Option<futures_channel::mpsc::UnboundedReceiver<LogRecord>>,
    ) -> (Self, Task<Message>) {
        let name = interpreter.as_ref().map(|i| i.name().to_owned());
        let mut shell = Shell {
            config,
            interpreter,
            name: name.unwrap_or_else(|| UNNAMED_SESSION.to_owned()),
            session,
            limits,
            save_error: None,
            level,
            prompt: Content::new(),
            history: History::new(),
            offer: None,
            taken: None,
            bindings: keys::defaults(),
            word_chars: None,
            scrollback: Vec::new(),
            cleared_records: Vec::new(),
            next_id: 0,
            seq: 0,
            reveal: 0,
        };
        shell.restore();
        shell.load_config();
        let mut tasks = Vec::new();
        if !shell.is_preview() {
            tasks.push(operation::focus(Id::new(PROMPT)));
            let startup = shell.config.startup.clone();
            for line in &startup {
                tasks.push(shell.run_line(line.clone()));
            }
            if !startup.is_empty() {
                shell.save();
            }
        }
        if let Some(records) = records {
            tasks.push(Task::run(records, Message::Log));
        }
        (shell, Task::batch(tasks))
    }

    /// Whether this is a read-only preview of a session, without an
    /// interpreter.
    fn is_preview(&self) -> bool {
        self.interpreter.is_none()
    }

    /// Restores the saved session, if there is one. Errors are reported; a
    /// file with bad contents is moved aside, so it isn't overwritten (but
    /// not in a preview, which never writes it).
    ///
    /// A preview takes the program's name from the session. Otherwise, a
    /// session saved by another program is warned about; the warning is
    /// saved with the next change, not right away.
    fn restore(&mut self) {
        let Some(path) = self.session.clone() else {
            return;
        };
        let restored = match Session::load(&path) {
            Ok(Some(session)) => session,
            Ok(None) if self.is_preview() => {
                let message = format!("There's no saved session at {}.", path.display());
                let notice = self.notice(Level::Error, message);
                self.push_notice(notice);
                return;
            }
            Ok(None) => return,
            Err(e) => {
                let mut message =
                    format!("Couldn't restore the session from {}: {e}", path.display());
                // The file was read, but its contents are no good.
                if !matches!(e, SessionError::Io(_)) && !self.is_preview() {
                    match move_aside(&path) {
                        Ok(aside) => message += &format!("; moved it to {}", aside.display()),
                        Err(e) => message += &format!("; couldn't move it aside: {e}"),
                    }
                }
                let notice = self.notice(Level::Error, message);
                self.push_notice(notice);
                return;
            }
        };
        let other_name = match restored.name {
            Some(name) if self.is_preview() => {
                self.name = name;
                None
            }
            Some(name) if name != self.name => Some(name),
            _ => None,
        };
        self.history = History::from(restored.history);
        for record in restored.scrollback {
            self.restore_record(record);
        }
        if let Some(other_name) = other_name {
            let message = format!("a session from {other_name} was loaded into {}", self.name);
            let notice = self.notice(Level::Warn, message);
            self.push_notice(notice);
        }
    }

    /// Adds a restored record to the scrollback: a start as a new block,
    /// output to its command's block. Output without its command's start,
    /// and notices other than log records, aren't expected; they're dropped.
    fn restore_record(&mut self, record: Record) {
        let seq = self.next_seq();
        let Some(command) = record.command else {
            if let hob_core::Content::Log(log) = record.content {
                self.scrollback.push(Item::Notice(seq, log));
            }
            return;
        };
        let entries = match record.content {
            hob_core::Content::Start(start) => {
                let id = self.next_id();
                self.scrollback.push(Item::Block(Block {
                    command,
                    started: record.time,
                    cwd: start.cwd,
                    finished: start.finished,
                    ending: start.ending,
                    trimmed: start.trimmed,
                    ..Block::new(id, seq, start.line)
                }));
                return;
            }
            hob_core::Content::Text(texts) => texts.into_iter().map(Entry::Text).collect(),
            hob_core::Content::Log(log) => vec![Entry::Log(log)],
            hob_core::Content::Island { island, closed } => vec![Entry::Frozen(island, closed)],
            hob_core::Content::Unreadable { error, raw } => vec![Entry::Unreadable { error, raw }],
        };
        let block = (self.scrollback.iter_mut().rev()).find_map(|item| match item {
            Item::Block(block) if block.command == command => Some(block),
            _ => None,
        });
        if let Some(block) = block {
            let time = record.time;
            let shown = entries.into_iter().map(|entry| Shown { seq, time, entry });
            block.entries.extend(shown);
        }
    }

    /// Reads the config file, if there is one, and applies it. If it
    /// can't be read or parsed, says so with an ephemeral notice (shown
    /// on every start until it's fixed, so not saved), and keeps the
    /// defaults.
    fn load_config(&mut self) {
        let Some(path) = &self.config.config_file else {
            return;
        };
        match Config::load(path) {
            Ok(config) => {
                config.apply(&mut self.bindings);
                self.word_chars = config.prompt.word_chars;
                if let Some(interpreter) = &self.interpreter {
                    interpreter.set_aliases(config.aliases.0);
                }
            }
            Err(e) => {
                let message = format!("Couldn't read the config file, so using the defaults: {e}");
                let notice = self.notice(Level::Error, message).ephemeral();
                self.push_notice(notice);
            }
        }
    }

    /// Saves the history and scrollback, with live islands frozen as they are
    /// now, and without ephemeral log records or private blocks. Both are
    /// trimmed first to keep the file within the limits (see
    /// [`trim`](Shell::trim)).
    ///
    /// An error is shown once, as an ephemeral notice: it can't be saved,
    /// and saving it mustn't cause another save. A preview saves nothing.
    fn save(&mut self) {
        let Some(path) = self.session.clone() else {
            return;
        };
        if self.is_preview() {
            return;
        }
        self.history.truncate(self.limits.history);
        let (seqs, mut session) = self.saved_records();
        let trim = Trim::new(&session.scrollback, &self.limits);
        if !trim.is_empty() {
            self.trim(&seqs, trim);
            (_, session) = self.saved_records();
        }
        let notice = match session.save(&path) {
            Ok(()) => match self.save_error.take() {
                Some(_) => LogRecord::new(Level::Info, TARGET, "Saving the session works again."),
                None => return,
            },
            Err(e) => {
                let message = format!("Couldn't save the session to {}: {e}", path.display());
                if self.save_error.as_ref() == Some(&message) {
                    return;
                }
                self.save_error = Some(message.clone());
                self.notice(Level::Error, message).ephemeral()
            }
        };
        self.push_notice(notice);
    }

    /// A notice of the shell's own, also printed to stderr. Not logged with
    /// the `log` crate, since its records come back as notices that aren't
    /// ephemeral, and later than the shell's own.
    fn notice(&self, level: Level, message: String) -> LogRecord {
        let record = LogRecord::new(level, TARGET, message);
        eprintln!("{}: {record}", self.config.log_prefix);
        record
    }

    /// The session to save, and the sequence number of the first thing in
    /// each of its records. The scrollback is saved as records in the order
    /// things were shown, without private blocks and ephemeral log records;
    /// live islands are frozen as they are now.
    fn saved_records(&self) -> (Vec<u64>, Session) {
        let mut records: Vec<(u64, Record)> = Vec::new();
        for item in &self.scrollback {
            match item {
                Item::Block(block) if History::is_private(&block.line) => {}
                Item::Block(block) => {
                    records.push((block.seq, block.start_record()));
                    let entries = block.entries.iter().filter(|s| !s.entry.is_ephemeral());
                    records.extend(entries.map(|s| (s.seq, s.to_record(block.command))));
                }
                Item::Notice(_, record) if record.ephemeral => {}
                Item::Notice(seq, record) => {
                    let notice = Record {
                        time: record.time,
                        command: None,
                        content: hob_core::Content::Log(record.clone()),
                    };
                    records.push((*seq, notice));
                }
            }
        }
        records.sort_by_key(|(seq, _)| *seq);
        let mut session = Session {
            name: Some(self.name.clone()),
            history: self.history.saved_lines(),
            scrollback: Vec::new(),
        };
        let mut seqs = Vec::new();
        for (seq, record) in records {
            let len = session.scrollback.len();
            session.push(record);
            // Unless it was added to the last record.
            if session.scrollback.len() > len {
                seqs.push(seq);
            }
        }
        (seqs, session)
    }

    /// Trims the scrollback as `trim` says, for saved records that start
    /// with the sequence numbers `seqs`. Unsaved output (of private blocks)
    /// goes with the saved output before it. A block whose start is dropped
    /// is kept while it has output left, marked as trimmed if it lost some.
    /// Blocks of commands still running aren't trimmed, since their
    /// commands still use them, nor are live islands' images.
    ///
    /// Dropped output is gone, unlike with `clear`: its log records aren't
    /// kept for `messages`, since the point is to use less space.
    fn trim(&mut self, seqs: &[u64], trim: Trim) {
        // The newest saved record is always kept, so the indices are there.
        let images_from = seqs[trim.images_from];
        let keep_from = seqs[trim.keep_from];
        for item in &mut self.scrollback {
            let Item::Block(block) = item else {
                continue;
            };
            for shown in &mut block.entries {
                if let Entry::Frozen(island, _) = &mut shown.entry
                    && shown.seq < images_from
                {
                    *island = island.map_images(hob_core::strip_image);
                }
            }
            if block.running {
                continue;
            }
            let count = block.entries.len();
            block.entries.retain(|shown| shown.seq >= keep_from);
            if block.entries.len() < count {
                block.trimmed = true;
            }
        }
        self.scrollback.retain(|item| match item {
            Item::Block(block) => {
                block.running || block.seq >= keep_from || !block.entries.is_empty()
            }
            Item::Notice(seq, _) => *seq >= keep_from,
        });
        self.forget_private_lines();
    }

    /// Forgets private lines from the history whose blocks are gone from the
    /// scrollback.
    fn forget_private_lines(&mut self) {
        let shown: Vec<&str> = (self.scrollback.iter())
            .filter_map(|item| match item {
                Item::Block(block) => Some(block.line.as_str()),
                Item::Notice(..) => None,
            })
            .collect();
        self.history.retain_private(|line| shown.contains(&line));
    }

    fn next_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    /// The sequence number for something shown now (see [`Shown::seq`]).
    fn next_seq(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }

    /// Adds a notice to the scrollback.
    fn push_notice(&mut self, record: LogRecord) {
        let seq = self.next_seq();
        self.scrollback.push(Item::Notice(seq, record));
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::PromptEdited(action) => {
                use text_editor::Action::Edit as A;
                let action = match action {
                    // The command line has one line.
                    A(Edit::Enter) => return Task::none(),
                    A(Edit::Paste(text)) => A(Edit::Paste(Arc::new(one_line(&text)))),
                    action => action,
                };
                // While picking, letters and digits search the candidates.
                if let Some(offer) = self.offer.as_mut().filter(|o| o.picking()) {
                    let searched = match action {
                        A(Edit::Insert(c)) if c.is_alphanumeric() => {
                            offer.query.push(c);
                            true
                        }
                        // With no query, it goes back like Escape.
                        A(Edit::Backspace) if offer.query.is_empty() => {
                            return self.perform(Action::CancelPick);
                        }
                        A(Edit::Backspace) => {
                            offer.query.pop();
                            true
                        }
                        _ => false,
                    };
                    if searched {
                        offer.search();
                        self.show_pick();
                        return Task::none();
                    }
                }
                // Anything else stops cycling a taken completion's endings.
                self.taken = None;
                if action.is_edit() {
                    self.history.stop_browsing();
                    let picked =
                        (self.offer.take()).and_then(|o| Some((o.picked().cloned()?, o.rest)));
                    if let Some((choice, rest)) = picked {
                        let line = match &action {
                            // Its delimiter goes on as completing it alone
                            // would; Space finishes it. Shift+Space then
                            // cycles its endings.
                            A(Edit::Insert(c)) if choice.delimiter == Some(*c) => {
                                choice.continued()
                            }
                            A(Edit::Insert(' ')) => Some(choice.finished()),
                            // Other text goes after it bare.
                            A(Edit::Insert(c)) => {
                                self.set_prompt_at(&format!("{}{c}", choice.bare), &rest, false);
                                return Task::none();
                            }
                            A(Edit::Paste(text)) => {
                                let line = format!("{}{text}", choice.bare);
                                self.set_prompt_at(&line, &rest, false);
                                return Task::none();
                            }
                            // Other edits work at the cursor, before the
                            // terminator.
                            _ => None,
                        };
                        match line {
                            Some(line) => {
                                let finished = line == choice.finished();
                                self.set_prompt_at(&line, &rest, finished);
                                self.taken = Taken::find(choice, &line, rest);
                            }
                            None => self.prompt.perform(action),
                        }
                        return Task::none();
                    }
                }
                let cursor = self.prompt.cursor();
                self.prompt.perform(action);
                // The candidates are for the word before the cursor.
                if self.prompt.cursor() != cursor {
                    self.offer = None;
                }
                Task::none()
            }
            Message::PromptSubmitted => {
                let task = self.run_prompt();
                self.save();
                task
            }
            Message::Key(key, modifiers, status) => {
                match keys::lookup(&self.bindings, key, modifiers) {
                    Some(action) => match action.scope() {
                        Scope::Anywhere => self.perform(action),
                        // While the prompt has focus, its key bindings do it.
                        Scope::Prompt => Task::none(),
                        // The prompt's bindings did it (and Escape may have
                        // unfocused it since, so asking would be too late).
                        Scope::PromptOrNothing if status == event::Status::Captured => Task::none(),
                        Scope::PromptOrNothing => focused().then(move |focused| match focused {
                            None => Task::done(Message::ActionUnfocused(action)),
                            Some(_) => Task::none(),
                        }),
                    },
                    None => Task::none(),
                }
            }
            Message::Action(action) => self.perform(action),
            // Escape focuses the prompt, also restoring the line if a
            // candidate is picked; listed candidates stay.
            Message::ActionUnfocused(Action::CancelPick)
                if !self.offer.as_ref().is_some_and(Offer::picking) =>
            {
                operation::focus(Id::new(PROMPT))
            }
            Message::ActionUnfocused(action) => self.perform(action),
            Message::Typed(text) if !self.is_preview() => {
                focused().then(move |focused| match focused {
                    None => Task::done(Message::TypedUnfocused(text.clone())),
                    Some(_) => Task::none(),
                })
            }
            Message::Typed(_) => Task::none(),
            Message::TypedUnfocused(text) => {
                self.prompt
                    .perform(text_editor::Action::Move(Motion::DocumentEnd));
                let paste = text_editor::Action::Edit(Edit::Paste(Arc::new(text)));
                let _ = self.update(Message::PromptEdited(paste));
                operation::focus(Id::new(PROMPT))
            }
            Message::Refocus(target, focused) => self.refocus(target, focused),
            Message::PickVertically(down, bounds) => {
                let Some(offer) = self.offer.as_mut().filter(|o| o.picking()) else {
                    return Task::none();
                };
                // The bounds may be from before the list changed.
                if let Some(picked) = offer.picked
                    && bounds.len() == offer.matches.len()
                    && let Some(index) = vertical_neighbour(&bounds, picked, down)
                {
                    offer.picked = Some(index);
                    self.show_pick();
                }
                Task::none()
            }
            Message::Request(block, request) => match request.take() {
                Some(request) => {
                    let ephemeral = match &request {
                        Request::Log(record) => record.ephemeral,
                        // Changes nothing.
                        Request::LogRecords(_) => true,
                        // Saved when the stream ends, right after.
                        Request::Finished(_) => true,
                        _ => false,
                    };
                    let task = self.handle(block, request);
                    if !ephemeral {
                        self.save();
                    }
                    task
                }
                None => Task::none(),
            },
            Message::Island(id, message) => self.update_island(id, message),
            Message::Finished(id) => {
                if let Some(block) = self.block_mut(id) {
                    block.running = false;
                }
                self.save();
                Task::none()
            }
            Message::Log(record) => {
                let ephemeral = record.ephemeral;
                self.push_notice(record);
                if !ephemeral {
                    self.save();
                }
                Task::none()
            }
            Message::CloseRequested => self.exit(),
        }
    }

    fn block_mut(&mut self, id: BlockId) -> Option<&mut Block> {
        self.scrollback.iter_mut().find_map(|item| match item {
            Item::Block(block) if block.id == id => Some(block),
            _ => None,
        })
    }

    fn run_prompt(&mut self) -> Task<Message> {
        // Trailing spaces are invisible (completion leaves one), so they
        // shouldn't reach the command or the history, unless escaped or quoted.
        let text = mem::take(&mut self.prompt).text();
        let line = hob_core::trim_line_end(&text).to_owned();
        self.run_line(line)
    }

    /// Runs `line` in a new block, and adds it to the history.
    fn run_line(&mut self, line: String) -> Task<Message> {
        let Some(interpreter) = self.interpreter.clone() else {
            return Task::none();
        };
        if line.is_empty() {
            return Task::none();
        }
        self.history.push(&line);
        self.offer = None;
        // So its output is seen.
        self.reveal += 1;
        let id = self.next_id();
        let mut block = Block::new(id, self.next_seq(), line);
        let task = match interpreter.run(&block.line) {
            Ok(requests) => {
                block.running = true;
                block.cwd = Some(requests.cwd().to_owned());
                // The stream ends when the command finishes.
                Task::run(requests, move |r| Message::Request(id, Pending::new(r)))
                    .chain(Task::done(Message::Finished(id)))
            }
            Err(e) => {
                block.cwd = Some(interpreter.cwd());
                let record = LogRecord::new(Level::Error, TARGET, e.to_string());
                block.entries.push(Shown {
                    seq: self.next_seq(),
                    time: record.time,
                    entry: Entry::Log(record),
                });
                block.finished = Some(SystemTime::now());
                block.ending = Some(Ending::Failed);
                Task::none()
            }
        };
        self.scrollback.push(Item::Block(block));
        task
    }

    fn perform(&mut self, action: Action) -> Task<Message> {
        // A preview only scrolls; nothing in it changes.
        if self.is_preview() && !matches!(action, Action::PageUp | Action::PageDown) {
            return Task::none();
        }
        let line = match action {
            // While picking, the arrows pick a candidate, as they're laid
            // out; Up and Down need their bounds for that.
            Action::Up | Action::Down if self.offer.as_ref().is_some_and(Offer::picking) => {
                let down = action == Action::Down;
                return candidate_bounds().map(move |bounds| Message::PickVertically(down, bounds));
            }
            Action::Left if self.offer.as_ref().is_some_and(Offer::picking) => {
                self.pick(-1);
                None
            }
            Action::Right if self.offer.as_ref().is_some_and(Offer::picking) => {
                self.pick(1);
                None
            }
            Action::Up => {
                self.offer = None;
                self.history.back(&self.prompt.text()).map(str::to_owned)
            }
            Action::Down => {
                self.offer = None;
                self.history.forward().map(str::to_owned)
            }
            Action::Left | Action::Right => {
                let motion = match action {
                    Action::Left => Motion::Left,
                    _ => Motion::Right,
                };
                let motion = text_editor::Action::Move(motion);
                return self.update(Message::PromptEdited(motion));
            }
            Action::Complete if self.offer.is_some() => {
                self.pick(1);
                None
            }
            Action::Complete => {
                let Some(interpreter) = &self.interpreter else {
                    return Task::none();
                };
                // The line up to the cursor is completed; the rest stays.
                let (head, rest) = self.split_prompt();
                let completion = interpreter.complete(&head);
                let finished =
                    (completion.only.as_ref()).is_some_and(|c| c.finished() == completion.line);
                // Without any completions, a taken one still cycles.
                if !completion.choices.is_empty() || completion.only.is_some() {
                    self.taken = (completion.only)
                        .and_then(|c| Taken::find(c, &completion.line, rest.clone()));
                }
                self.history.stop_browsing();
                self.set_prompt_at(&completion.line, &rest, finished);
                self.offer =
                    (!completion.choices.is_empty()).then(|| Offer::new(completion.choices, rest));
                None
            }
            Action::PickPrevious => {
                self.pick(-1);
                None
            }
            Action::TakePick => {
                let (head, rest) = self.split_prompt();
                let taken = (self.taken.as_mut())
                    .filter(|t| t.line() == head && rest_after(&t.rest, t.finished()) == rest);
                if let Some(taken) = taken {
                    let line = taken.next();
                    let (rest, finished) = (taken.rest.clone(), taken.finished());
                    self.set_prompt_at(&line, &rest, finished);
                    None
                } else if let Some(offer) = self.offer.take_if(|o| o.picking()) {
                    let Some(choice) = offer.picked() else {
                        // The prompt already shows the query typed.
                        return Task::none();
                    };
                    // Bare; it cycles on from there.
                    let line = choice.bare.clone();
                    self.set_prompt_at(&line, &offer.rest, false);
                    self.taken = Taken::find(choice.clone(), &line, offer.rest);
                    None
                } else {
                    let space = text_editor::Action::Edit(Edit::Insert(' '));
                    return self.update(Message::PromptEdited(space));
                }
            }
            Action::CancelPick => {
                let Some(offer) = self.offer.as_mut() else {
                    // Escape unfocuses the prompt, unless candidates are
                    // listed.
                    return operate(focusable::unfocus());
                };
                let Some(before) = offer.before.take() else {
                    // Listed but none picked: it hides them first.
                    self.offer = None;
                    return Task::none();
                };
                offer.query.clear();
                offer.picked = None;
                offer.search();
                let rest = offer.rest.clone();
                self.set_prompt_at(&before, &rest, false);
                // Escape may have been pressed while nothing had focus.
                return operation::focus(Id::new(PROMPT));
            }
            Action::DeleteWordBefore | Action::DeleteToStart | Action::DeleteToEnd => {
                let position = self.prompt.cursor().position;
                let line = self.prompt.line(position.line).map(|l| l.text.into_owned());
                let line = line.unwrap_or_default();
                let word_chars = self.word_chars.as_deref();
                let range = deleted_range(&line, position.column, action, word_chars);
                if range.is_empty() {
                    return Task::none();
                }
                // Deleting the range selected is an edit like any other
                // (e.g. it takes a picked candidate first).
                let at = |column| text_editor::Position {
                    line: position.line,
                    column,
                };
                self.prompt.move_to(text_editor::Cursor {
                    position: at(range.start),
                    selection: Some(at(range.end)),
                });
                let delete = text_editor::Action::Edit(Edit::Delete);
                return self.update(Message::PromptEdited(delete));
            }
            Action::PageUp => return scroll_page(1.0),
            Action::PageDown => return scroll_page(-1.0),
            Action::Clear => {
                self.clear(None);
                self.save();
                return Task::none();
            }
            Action::Exit if self.prompt.is_empty() => return self.exit_if_idle(),
            Action::Exit => return Task::none(),
        };
        if let Some(line) = line {
            self.set_prompt(&line);
        }
        Task::none()
    }

    /// Replaces the prompt's text, with the cursor at its end.
    fn set_prompt(&mut self, text: &str) {
        self.prompt = Content::with_text(text);
        (self.prompt).perform(text_editor::Action::Move(Motion::DocumentEnd));
    }

    /// Replaces the prompt's text with `head` and then `rest`, with the
    /// cursor between them. If `head` ends with a word `finished` with a
    /// space, see [`rest_after`].
    fn set_prompt_at(&mut self, head: &str, rest: &str, finished: bool) {
        let rest = rest_after(rest, finished);
        self.prompt = Content::with_text(&format!("{head}{rest}"));
        let line = head.matches('\n').count();
        let column = head.len() - head.rfind('\n').map_or(0, |i| i + 1);
        self.prompt.move_to(text_editor::Cursor {
            position: text_editor::Position { line, column },
            selection: None,
        });
    }

    /// The prompt's text before the cursor, and after it.
    fn split_prompt(&self) -> (String, String) {
        let mut text = self.prompt.text();
        let position = self.prompt.cursor().position;
        let mut at = 0;
        for line in text.split('\n').take(position.line) {
            at += line.len() + 1;
        }
        at = (at + position.column).min(text.len());
        let rest = text.split_off(at);
        (text, rest)
    }

    /// Shows the offer's line while picking in the prompt.
    fn show_pick(&mut self) {
        let Some((line, back)) = self.offer.as_ref().and_then(Offer::line) else {
            return;
        };
        let rest = (self.offer.as_ref()).map_or_else(String::new, |o| o.rest.clone());
        self.set_prompt_at(&line, &rest, false);
        for _ in 0..back {
            self.prompt.perform(text_editor::Action::Move(Motion::Left));
        }
    }

    /// Picks the match `step` places after the picked one (before, if
    /// negative), and shows it filled in. If none is picked yet, starts
    /// picking with the first (or, going back, the last).
    fn pick(&mut self, step: isize) {
        let head = self.split_prompt().0;
        let Some(offer) = self.offer.as_mut() else {
            return;
        };
        let len = offer.matches.len();
        if len == 0 {
            return;
        }
        let index = match offer.picked {
            Some(index) => (index as isize + step).rem_euclid(len as isize) as usize,
            None if step < 0 => len - 1,
            None => 0,
        };
        if offer.before.is_none() {
            offer.before = Some(head);
        }
        offer.picked = Some(index);
        self.show_pick();
    }

    fn subscription(&self) -> Subscription<Message> {
        let close = window::close_requests().map(|_| Message::CloseRequested);
        let keys = event::listen_with(|event, status, _window| key_message(event, status));
        Subscription::batch([close, keys])
    }

    fn handle(&mut self, block: BlockId, request: Request) -> Task<Message> {
        let request = match request {
            Request::LogRecords(reply) => {
                reply.send(self.log_records());
                return Task::none();
            }
            Request::RunningCommands(reply) => {
                let others = self.running().filter(|b| b.id != block);
                reply.send(others.map(|b| b.line.clone()).collect());
                return Task::none();
            }
            Request::Clear => {
                self.clear(Some(block));
                return Task::none();
            }
            Request::Exit => {
                // The caller is done, so it isn't interrupted.
                if let Some(block) = self.block_mut(block) {
                    block.running = false;
                }
                return self.exit();
            }
            Request::Finished(ending) => {
                if let Some(block) = self.block_mut(block) {
                    block.finished = Some(SystemTime::now());
                    block.ending = Some(ending);
                }
                return Task::none();
            }
            request => request,
        };
        let island_id = self.next_id();
        let seq = self.next_seq();
        let Some(block) = self.block_mut(block) else {
            return Task::none();
        };
        let mut time = SystemTime::now();
        let entry = match request {
            Request::Print(message) => Entry::Text(message),
            Request::Log(record) => {
                time = record.time;
                Entry::Log(record)
            }
            Request::PrintIsland(island) => Entry::Frozen(island, None),
            Request::LogRecords(_)
            | Request::RunningCommands(_)
            | Request::Clear
            | Request::Exit
            | Request::Finished(_) => {
                unreachable!("handled above")
            }
            Request::Show(show) => {
                let (builder, reply) = show.into_parts();
                match Island::new(builder) {
                    Ok((island, task)) => {
                        let entry = Entry::Live {
                            id: island_id,
                            island,
                            reply,
                        };
                        block.entries.push(Shown { seq, time, entry });
                        let focus = focused()
                            .map(move |id| Message::Refocus(Refocus::Island(island_id), id));
                        return Task::batch([
                            task.map(move |m| Message::Island(island_id, m)),
                            focus,
                        ]);
                    }
                    Err(e) => {
                        reply.fail(e);
                        return Task::none();
                    }
                }
            }
        };
        block.entries.push(Shown { seq, time, entry });
        Task::none()
    }

    /// The blocks of commands still running, oldest first.
    fn running(&self) -> impl Iterator<Item = &Block> {
        self.scrollback.iter().filter_map(|item| match item {
            Item::Block(block) if block.running => Some(block),
            _ => None,
        })
    }

    /// Exits, unless commands are running: then says so instead, and moves
    /// focus to the newest island waiting for input, if any, scrolling it
    /// into view.
    fn exit_if_idle(&mut self) -> Task<Message> {
        let running: Vec<&Block> = self.running().collect();
        let waiting = (running.iter().rev()).find_map(|block| {
            block.entries.iter().rev().find_map(|e| match &e.entry {
                Entry::Live { island, .. } => Some((block, island)),
                _ => None,
            })
        });
        let (named, focus) = match (waiting, running.last()) {
            (Some((block, island)), _) => {
                let focus = island.focus();
                (block, Task::batch([focus, scroll_into_view(island.id())]))
            }
            (None, Some(block)) => (block, Task::none()),
            (None, None) => return self.exit(),
        };
        let message = match running.len() - 1 {
            0 => format!("Not exiting: {} is running", named.line),
            1 => format!(
                "Not exiting: {} and 1 other command are running",
                named.line
            ),
            n => format!(
                "Not exiting: {} and {n} other commands are running",
                named.line
            ),
        };
        let record = LogRecord::new(Level::Warn, TARGET, message).ephemeral();
        self.push_notice(record);
        focus
    }

    /// Saves the session and exits.
    fn exit(&mut self) -> Task<Message> {
        self.save();
        iced::exit()
    }

    /// Clears the scrollback, except for blocks of commands still running
    /// other than `caller`'s. Their log records are kept for `messages`.
    /// Private lines of cleared blocks are forgotten from the history.
    fn clear(&mut self, caller: Option<BlockId>) {
        let (kept, cleared): (Vec<_>, Vec<_>) = mem::take(&mut self.scrollback)
            .into_iter()
            .partition(|item| matches!(item, Item::Block(b) if b.running && Some(b.id) != caller));
        self.scrollback = kept;
        // Otherwise only the empty space left at the bottom would be shown.
        self.reveal += 1;
        self.cleared_records.extend(log_records(&cleared));
        self.forget_private_lines();
    }

    /// All log records, oldest first: of cleared items, then of the
    /// scrollback.
    fn log_records(&self) -> Vec<LogRecord> {
        let mut records = self.cleared_records.clone();
        records.extend(log_records(&self.scrollback));
        records
    }

    fn update_island(&mut self, id: IslandId, message: kettle_ui_iced::Message) -> Task<Message> {
        let entry = (self.scrollback.iter_mut())
            .flat_map(|item| match item {
                Item::Block(block) => &mut block.entries[..],
                Item::Notice(..) => &mut [],
            })
            .find(|e| matches!(e.entry, Entry::Live { id: i, .. } if i == id));
        // Messages can still arrive for an island that was just frozen.
        let Some(Shown { entry, .. }) = entry else {
            return Task::none();
        };
        let Entry::Live { island, .. } = &mut *entry else {
            unreachable!("found a live island");
        };
        let (task, outcome) = island.update(message);
        if let Some(outcome) = outcome {
            let frozen = Entry::Frozen(island.freeze(), Some(SystemTime::now()));
            if let Entry::Live { reply, .. } = mem::replace(entry, frozen) {
                reply.send(outcome);
            }
            self.save();
            let focus = focused().map(|id| Message::Refocus(Refocus::Prompt, id));
            return Task::batch([task.map(move |m| Message::Island(id, m)), focus]);
        }
        task.map(move |m| Message::Island(id, m))
    }

    /// Moves focus to `target`, depending on what has focus now.
    fn refocus(&self, target: Refocus, focused: Option<Id>) -> Task<Message> {
        let prompt = Id::new(PROMPT);
        match target {
            Refocus::Island(id) => {
                let free = match &focused {
                    None => true,
                    Some(f) => *f == prompt && self.prompt.is_empty(),
                };
                match self.live_island(id) {
                    Some(island) if free => island.focus(),
                    _ => Task::none(),
                }
            }
            Refocus::Prompt if focused.is_none() => operation::focus(prompt),
            Refocus::Prompt => Task::none(),
        }
    }

    fn live_island(&self, id: IslandId) -> Option<&Island> {
        (self.scrollback.iter())
            .flat_map(|item| match item {
                Item::Block(block) => &block.entries[..],
                Item::Notice(..) => &[],
            })
            .find_map(|e| match &e.entry {
                Entry::Live { id: i, island, .. } if *i == id => Some(island),
                _ => None,
            })
    }

    fn view(&self) -> Element<'_, Message> {
        // Keyed, so a live island keeps its state (focus, cursor) when `clear`
        // removes blocks before it. Notices are plain text, so they can share
        // a key.
        let items = self.scrollback.iter().filter_map(|item| match item {
            Item::Block(block) => Some((Some(block.id), view_block(block, self.level, &self.name))),
            Item::Notice(_, record) if shows_notice(record, self.level) => {
                Some((None, view_record(record)))
            }
            // Kept for `messages`.
            Item::Notice(..) => None,
        });
        let scrollback = keyed(items).spacing(2.0 * spacing());
        // It doesn't move what it shows when content changes, except to
        // stay at the bottom.
        let scrollback = sticky(
            container(scrollback).padding(2.0 * spacing()),
            Id::new(SCROLLBACK),
            self.reveal,
        );

        // A preview has no prompt; it says what it is instead.
        if let (true, Some(path)) = (self.is_preview(), &self.session) {
            let note = format!("Read-only preview of {}", path.display());
            return column([
                scrollback.into(),
                rule::horizontal(1).into(),
                container(text(note).style(text::secondary))
                    .padding(padding::vertical(spacing()).horizontal(2.0 * spacing()))
                    .into(),
            ])
            .into();
        }

        let bindings = &self.bindings;
        let prompt = prompt(&self.prompt, &self.config.command_placeholder, |editor| {
            editor
                .id(Id::new(PROMPT))
                .on_action(Message::PromptEdited)
                .key_binding(move |key| prompt_binding(bindings, key))
        });

        let pad = padding::vertical(spacing()).horizontal(2.0 * spacing());
        // The candidates, between rules, above the prompt's rule. Always a
        // column, empty without them, so the prompt keeps its place in the
        // tree, and so its state (focus), when they appear. They scroll if
        // there's no room for all of them, keeping the picked one in view.
        let offer = self.offer.as_ref().map(|offer| {
            column([
                rule::horizontal(1).into(),
                container(follow(view_offer(offer), Id::new(PICKED), spacing()))
                    .padding(pad)
                    .into(),
            ])
        });
        let prompt = column([
            rule::horizontal(1).into(),
            container(prompt).padding(pad).into(),
        ]);
        // When the window is short: first a line of the prompt, then a line
        // of candidates, then a few lines of the scrollback; the rest is
        // shared.
        let rule_and_pad = 1.0 + 2.0 * spacing();
        panes(
            [
                (
                    scrollback.into(),
                    Min {
                        pixels: 4.0 * spacing(),
                        lines: 3.0,
                    },
                ),
                (
                    offer.unwrap_or_else(|| column([])).into(),
                    Min {
                        pixels: rule_and_pad,
                        lines: 1.0,
                    },
                ),
                (
                    prompt.into(),
                    Min {
                        pixels: rule_and_pad + 2.0 * prompt::TOP,
                        lines: 1.0,
                    },
                ),
            ],
            [2, 1, 0],
        )
        .into()
    }
}

impl Block {
    /// The record of the command's start, as saved: a command still running
    /// is saved as interrupted, since that's how it will be restored.
    fn start_record(&self) -> Record {
        let ending = match self.running {
            true => Some(Ending::Interrupted),
            false => self.ending,
        };
        let start = Start {
            line: self.line.clone(),
            cwd: self.cwd.clone(),
            finished: self.finished,
            ending,
            trimmed: self.trimmed,
        };
        Record {
            time: self.started,
            command: Some(self.command),
            content: hob_core::Content::Start(start),
        }
    }
}

impl Shown {
    /// The record of the entry, as saved; a live island is frozen as it is
    /// now.
    fn to_record(&self, command: CommandId) -> Record {
        let content = match &self.entry {
            Entry::Text(text) => hob_core::Content::Text(vec![text.clone()]),
            Entry::Log(record) => hob_core::Content::Log(record.clone()),
            Entry::Live { island, .. } => hob_core::Content::Island {
                island: island.freeze(),
                closed: None,
            },
            Entry::Frozen(island, closed) => hob_core::Content::Island {
                island: island.clone(),
                closed: *closed,
            },
            Entry::Unreadable { error, raw } => hob_core::Content::Unreadable {
                error: error.clone(),
                raw: raw.clone(),
            },
        };
        Record {
            time: self.time,
            command: Some(command),
            content,
        }
    }
}

impl Entry {
    /// Whether it's left out when saving.
    fn is_ephemeral(&self) -> bool {
        matches!(self, Entry::Log(record) if record.ephemeral)
    }
}

/// The log records in `items`, oldest first.
fn log_records(items: &[Item]) -> Vec<LogRecord> {
    (items.iter())
        .flat_map(|item| match item {
            Item::Block(block) => (block.entries.iter())
                .filter_map(|shown| match &shown.entry {
                    Entry::Log(record) => Some(record.clone()),
                    _ => None,
                })
                .collect(),
            Item::Notice(_, record) => vec![record.clone()],
        })
        .collect()
}

/// The message for a key press that reached the shell: [`Message::Typed`]
/// for printable text no widget took, [`Message::Key`] for other keys.
/// Printable text is never looked up in the bindings.
fn key_message(event: Event, status: event::Status) -> Option<Message> {
    let Event::Keyboard(keyboard::Event::KeyPressed {
        key,
        modified_key,
        modifiers,
        text,
        ..
    }) = event
    else {
        return None;
    };
    let command = modifiers.control() || modifiers.alt() || modifiers.logo();
    match text {
        Some(text) if !command && !text.chars().any(char::is_control) => {
            (status == event::Status::Ignored).then(|| Message::Typed(text.into()))
        }
        _ => Some(Message::Key(
            keys::bound_key(key, modified_key),
            modifiers,
            status,
        )),
    }
}

/// Finds out which widget has focus, if any (its Id; `None` also if it has
/// none). Unlike iced's `find_focused`, it always gives an answer.
fn focused() -> Task<Option<Id>> {
    struct Focused(Option<Id>);

    impl Operation<Option<Id>> for Focused {
        fn focusable(&mut self, id: Option<&Id>, _: iced::Rectangle, state: &mut dyn Focusable) {
            if state.is_focused() {
                self.0 = id.cloned();
            }
        }

        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<Option<Id>>)) {
            operate(self);
        }

        fn finish(&self) -> OperationOutcome<Option<Id>> {
            OperationOutcome::Some(self.0.clone())
        }
    }

    operate(Focused(None))
}

/// The bounds of the listed candidates, in order.
fn candidate_bounds() -> Task<Vec<Rectangle>> {
    struct Candidates(Vec<Rectangle>);

    impl Operation<Vec<Rectangle>> for Candidates {
        fn container(&mut self, id: Option<&Id>, bounds: Rectangle) {
            if id.is_some_and(|id| *id == Id::new(PICKED) || *id == Id::new(CANDIDATE)) {
                self.0.push(bounds);
            }
        }

        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<Vec<Rectangle>>)) {
            operate(self);
        }

        fn finish(&self) -> OperationOutcome<Vec<Rectangle>> {
            OperationOutcome::Some(self.0.clone())
        }
    }

    operate(Candidates(Vec::new()))
}

/// The candidate in the row below the one at `from` (above, if not
/// `down`), wrapping around, that's closest to it horizontally (the first
/// of equally close ones), given the candidates' `bounds` in order, rows
/// wrapped like text. `None` if there's only one row.
fn vertical_neighbour(bounds: &[Rectangle], from: usize, down: bool) -> Option<usize> {
    // Where each row starts; a row starts where a candidate is below the
    // one before it.
    let starts: Vec<usize> = (0..bounds.len())
        .filter(|&i| i == 0 || bounds[i].y > bounds[i - 1].y + 0.5)
        .collect();
    if starts.len() < 2 {
        return None;
    }
    let row = starts.iter().rposition(|&start| start <= from)?;
    let target = match down {
        true => (row + 1) % starts.len(),
        false => (row + starts.len() - 1) % starts.len(),
    };
    let end = starts.get(target + 1).copied().unwrap_or(bounds.len());
    let x = bounds[from].center_x();
    (starts[target]..end).min_by(|&a, &b| {
        let distance = |i: usize| (bounds[i].center_x() - x).abs();
        distance(a).total_cmp(&distance(b))
    })
}

/// Scrolls the scrollback up by `pages` pages (down if negative).
fn scroll_page<T: Send + 'static>(pages: f32) -> Task<T> {
    scroll_by(Amount::Pages(pages))
}

/// How far to scroll; up if positive.
#[derive(Clone, Copy)]
enum Amount {
    /// Pages, each a bit less than the scrollback's height, so some lines
    /// stay in view.
    Pages(f32),
    Pixels(f32),
}

/// Scrolls the scrollback by `amount`.
fn scroll_by<T: Send + 'static>(amount: Amount) -> Task<T> {
    struct ScrollBy(Amount);

    impl<T> Operation<T> for ScrollBy {
        fn scrollable(
            &mut self,
            id: Option<&Id>,
            bounds: Rectangle,
            content_bounds: Rectangle,
            _: iced::Vector,
            state: &mut dyn Scrollable,
        ) {
            if id == Some(&Id::new(SCROLLBACK)) {
                let up = match self.0 {
                    Amount::Pages(pages) => {
                        pages * (bounds.height - 3.0 * spacing()).max(spacing())
                    }
                    Amount::Pixels(pixels) => pixels,
                };
                let offset = AbsoluteOffset { x: 0.0, y: -up };
                state.scroll_by(offset, bounds, content_bounds);
            }
        }

        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<T>)) {
            operate(self);
        }
    }

    operate(ScrollBy(amount))
}

/// Scrolls the scrollback as little as needed to show the focusable widget
/// `target` (e.g. an island), or its top if it doesn't fit.
fn scroll_into_view<T: Send + 'static>(target: Id) -> Task<T> {
    struct Find {
        target: Id,
        /// The visible part of the scrollback's content, in its coordinates.
        view: Option<Rectangle>,
        /// The target's top and bottom, in the content's coordinates.
        found: Option<(f32, f32)>,
        /// The top of the content, where the target is measured from.
        content_top: f32,
    }

    impl Operation<f32> for Find {
        fn scrollable(
            &mut self,
            id: Option<&Id>,
            bounds: Rectangle,
            content_bounds: Rectangle,
            translation: iced::Vector,
            _: &mut dyn Scrollable,
        ) {
            if id == Some(&Id::new(SCROLLBACK)) {
                self.view = Some(Rectangle {
                    y: translation.y,
                    ..bounds
                });
                self.content_top = content_bounds.y;
            }
        }

        fn focusable(&mut self, id: Option<&Id>, bounds: Rectangle, _: &mut dyn Focusable) {
            if id == Some(&self.target) {
                let top = bounds.y - self.content_top;
                self.found = Some((top, top + bounds.height));
            }
        }

        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<f32>)) {
            operate(self);
        }

        fn finish(&self) -> OperationOutcome<f32> {
            let (Some(view), Some((top, bottom))) = (self.view, self.found) else {
                return OperationOutcome::Some(0.0);
            };
            // Some room around it, like between blocks.
            let (top, bottom) = (top - 2.0 * spacing(), bottom + 2.0 * spacing());
            let up = if top < view.y {
                view.y - top
            } else if bottom > view.y + view.height {
                -(bottom - (view.y + view.height)).min(top - view.y)
            } else {
                0.0
            };
            OperationOutcome::Some(up)
        }
    }

    operate(Find {
        target,
        view: None,
        found: None,
        content_top: 0.0,
    })
    .then(|up| match up {
        0.0 => Task::none(),
        up => scroll_by(Amount::Pixels(up)),
    })
}

/// Moves a file to `<path>.bad`, and returns the new path.
fn move_aside(path: &Path) -> std::io::Result<PathBuf> {
    let mut aside = path.as_os_str().to_owned();
    aside.push(".bad");
    let aside = PathBuf::from(aside);
    std::fs::rename(path, &aside)?;
    Ok(aside)
}

/// Whether a notice is shown in the scrollback: errors, and warnings from our
/// crates, at most down to `level`.
fn shows_notice(record: &LogRecord, level: Level) -> bool {
    let lowest = match hob_core::logger::is_ours(&record.target) {
        true => Level::Warn,
        false => Level::Error,
    };
    record.level <= lowest.min(level)
}

/// Shown in a private block.
const PRIVATE_NOTE: &str = "Not saved: the command line starts with a space.";

/// The note on a block whose output was partly dropped.
const TRIMMED_NOTE: &str = "Earlier output was dropped to keep the session small.";

/// The binding of a key pressed in the prompt: the shell's actions for
/// the prompt, Enter to run the line, and otherwise the editor's usual
/// keys. Shift+Enter does nothing: it's kept for a multi-line mode (see
/// planning/TODO.md).
fn prompt_binding(bindings: &[Binding], key: KeyPress) -> Option<text_editor::Binding<Message>> {
    if !matches!(key.status, text_editor::Status::Focused { .. }) {
        return None;
    }
    let custom = |action| Some(text_editor::Binding::Custom(Message::Action(action)));
    let bound = keys::bound_key(key.key.clone(), key.modified_key.clone());
    match keys::lookup(bindings, bound, key.modifiers) {
        // Escape is decided when it's done (it unfocuses, unless candidates
        // are listed), since keys pressed before the next view would see a
        // stale state here.
        Some(action) if action.scope() != Scope::Anywhere => custom(action),
        // The shell does it (e.g. PageUp scrolls the scrollback).
        Some(_) => None,
        _ => match key.key {
            keyboard::Key::Named(keyboard::key::Named::Enter) => (!key.modifiers.shift())
                .then_some(text_editor::Binding::Custom(Message::PromptSubmitted)),
            _ => text_editor::Binding::from_key_press(key),
        },
    }
}

/// What stays of the `rest` of a line, after the cursor, once completion
/// fills in what's before it: if it `finished` a word with a space, that
/// takes the place of a space at the start of `rest` (the cursor goes past
/// it), as in readline.
fn rest_after(rest: &str, finished: bool) -> &str {
    match finished {
        true => rest.strip_prefix(' ').unwrap_or(rest),
        false => rest,
    }
}

/// The byte range of `line` that a delete `action` removes, with the
/// cursor at byte `cursor`. A word is letters, digits and `word_chars`,
/// like with Ctrl+W in zsh; without `word_chars`, it's anything but
/// whitespace, as in bash.
fn deleted_range(
    line: &str,
    cursor: usize,
    action: Action,
    word_chars: Option<&str>,
) -> std::ops::Range<usize> {
    let cursor = cursor.min(line.len());
    match action {
        Action::DeleteWordBefore => {
            let is_word = |c: char| match word_chars {
                Some(chars) => c.is_alphanumeric() || chars.contains(c),
                None => !c.is_whitespace(),
            };
            // What's after the word, then the word.
            let before = line[..cursor].trim_end_matches(|c| !is_word(c));
            before.trim_end_matches(is_word).len()..cursor
        }
        Action::DeleteToStart => 0..cursor,
        Action::DeleteToEnd => cursor..line.len(),
        _ => cursor..cursor,
    }
}

/// Pasted text for the one-line prompt: line breaks at the ends are dropped
/// (so a leading one doesn't make the line private), and the others become
/// spaces.
fn one_line(text: &str) -> String {
    (text.trim_matches(['\n', '\r']))
        .replace("\r\n", " ")
        .replace(['\n', '\r'], " ")
}

/// Shows a block; log records below `level` are hidden.
/// `name` is the program's name, for the note on interrupted commands.
fn view_block<'a>(block: &'a Block, level: Level, name: &str) -> Element<'a, Message> {
    let trimmed = block
        .trimmed
        .then(|| (None, text(TRIMMED_NOTE).style(text::secondary).into()));
    let interrupted = block.interrupted().then(|| {
        let note = text(format!(
            "Interrupted: {name} exited while this command was running."
        ));
        (None, note.style(text::secondary).into())
    });
    let private = History::is_private(&block.line)
        .then(|| (None, text(PRIVATE_NOTE).style(text::secondary).into()));
    // Keyed by index, so a live island keeps its state when the level
    // hides or shows log records before it. The notes are plain text.
    let entries = (block.entries.iter().enumerate())
        .filter(|(_, shown)| !matches!(&shown.entry, Entry::Log(r) if r.level > level))
        .map(|(i, shown)| (Some(i), view_entry(&shown.entry)));
    let entries = trimmed
        .into_iter()
        .chain(entries)
        .chain(interrupted)
        .chain(private);
    column([
        selectable(format!("> {}", block.line)).font(BOLD).into(),
        container(keyed(entries).spacing(spacing()))
            .padding(padding::left(2.0 * spacing()))
            .into(),
    ])
    .spacing(spacing())
    .into()
}

/// Lists the candidates of an offer that match its query; the picked one
/// has a box of the primary colour, and the chars matching the query are
/// underlined.
fn view_offer(offer: &Offer) -> Element<'_, Message> {
    if offer.matches.is_empty() {
        let note = format!("no match for \"{}\"", offer.query);
        return text(note).style(text::secondary).into();
    }
    let picked = offer.picked;
    let candidates = offer.matches.iter().enumerate().map(|(i, m)| {
        let choice = &offer.choices[m.index];
        let style = move |theme: &Theme| match picked == Some(i) {
            true => {
                let primary = theme.extended_palette().primary.base;
                container::Style::default()
                    .background(primary.color)
                    .color(primary.text)
            }
            false => container::Style::default(),
        };
        let candidate = container(highlighted(&choice.shown, &m.positions))
            .padding(padding::horizontal(spacing() / 2.0))
            .style(style);
        match picked == Some(i) {
            // Kept in view.
            true => candidate.id(Id::new(PICKED)).into(),
            false => candidate.id(Id::new(CANDIDATE)).into(),
        }
    });
    row(candidates).spacing(spacing()).wrap().into()
}

/// `name`, with the chars at `positions` (ascending) underlined. Not bold:
/// a bold span makes the rest of its word bold too (see ICED_WISHLIST.md).
fn highlighted<'a>(name: &'a str, positions: &[usize]) -> Element<'a, Message> {
    if positions.is_empty() {
        return text(name).into();
    }
    // Runs of chars that match, or don't.
    let mut spans = Vec::new();
    let mut start = 0;
    let mut matching = false;
    let mut positions = positions.iter().peekable();
    for (i, (offset, _)) in name.char_indices().enumerate() {
        let matches = positions.next_if_eq(&&i).is_some();
        if matches != matching {
            spans.push((&name[start..offset], matching));
            (start, matching) = (offset, matches);
        }
    }
    spans.push((&name[start..], matching));
    let spans = (spans.into_iter())
        .filter(|(s, _)| !s.is_empty())
        .map(|(s, matching)| match matching {
            true => span(s).underline(true),
            false => span(s),
        });
    let spans: Vec<text::Span<'_>> = spans.collect();
    rich_text(spans).into()
}

fn view_entry(entry: &Entry) -> Element<'_, Message> {
    match entry {
        Entry::Text(message) => selectable(message).into(),
        Entry::Log(record) => view_record(record),
        Entry::Live { id, island, .. } => {
            let id = *id;
            island.view().map(move |m| Message::Island(id, m))
        }
        Entry::Frozen(island, _) => view_frozen(island),
        Entry::Unreadable { error, .. } => text(format!("Couldn't restore this output: {error}"))
            .style(text::danger)
            .into(),
    }
}

/// Shows a log record as `level: message`, coloured by level.
fn view_record(record: &LogRecord) -> Element<'_, Message> {
    let style = match record.level {
        Level::Error => text::danger,
        Level::Warn => text::warning,
        Level::Info => text::default,
        Level::Debug => text::secondary,
    };
    selectable(record.to_string()).style(style).into()
}

#[cfg(test)]
mod tests;

// The README's examples, compiled as doctests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
