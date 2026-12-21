//! The hob command interpreter, independent of any GUI toolkit.
//!
//! Commands are registered on an [`Interpreter`] by name, with a one-line
//! description. A command can declare its arguments with an [`args::Spec`]
//! ([`Interpreter::register_spec`]), which parses them and gives its usage
//! and help. A command can instead be registered by a prefix that starts
//! with a special character, such as `!`: it then gets the rest of the line
//! ([`Interpreter::register_prefix`]). Running a command
//! line ([`Interpreter::run`]) starts the command on its own thread. The
//! command talks to the user through a [`Context`], in the style of a terminal
//! program: [`Context::print`] shows a message, [`Context::print_island`] shows
//! a frozen island (e.g. a result), and [`Context::show`] shows a kettle-ui
//! island and blocks until the user submits or cancels it. [`Context::error`],
//! [`warn`](Context::warn), [`info`](Context::info) and
//! [`debug`](Context::debug) log messages ([`LogRecord`]s), and
//! [`Context::log_records`] reads back all records the frontend has.
//! [`Context::clear`] clears the scrollback, [`Context::exit`] asks the
//! frontend to exit, and [`Context::running_commands`] lists the other
//! commands still running.
//!
//! The interpreter has a working directory, simulated: the process's own
//! isn't changed. A command gets it with [`Context::cwd`], resolves paths
//! against it with [`Context::resolve`], and changes it with
//! [`Context::set_cwd`].
//!
//! [`builtins`] has commands that work with any frontend, such as a log viewer.
//!
//! [Aliases](Interpreter::set_aliases) stand for the start of a command
//! line, like a shell's: with `ll` for `ls -l`, `ll foo` runs `ls -l foo`.
//!
//! A frontend (such as `hob-gui`) carries out these [`Request`]s. For its
//! prompt, there's a [`History`] of entered lines and
//! [completion](Interpreter::complete), and a [`Session`] to save and
//! restore across restarts.
//!
//! ```
//! use hob_core::Interpreter;
//!
//! let mut interpreter = Interpreter::new();
//! interpreter.register("hello", "Greet someone", |ctx, args| {
//!     ctx.print(format!("Hello, {}!", args.join(" ")));
//!     Ok(())
//! });
//! // A frontend handles the requests until the stream ends.
//! let requests = interpreter.run("hello world").unwrap();
//! ```

mod alias;
pub mod args;
pub mod builtins;
mod complete;
mod history;
mod line;
pub mod logger;
mod record;
mod session;
mod trim;

use std::collections::BTreeMap;
use std::fmt;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError, mpsc as std_mpsc};
use std::task::{Context as TaskContext, Poll};
use std::thread;

use alias::Aliases;
use args::{Matches, Spec};
use futures_channel::mpsc;
use futures_core::Stream;
use kettle_ui::{FrozenIsland, IslandBuilder, Outcome};
use serde::{Deserialize, Serialize};

pub use alias::{Alias, AliasError};
pub use complete::{Choice, Completion};
pub use history::History;
pub use line::{quote, trim_line_end};
pub use record::{Level, LogRecord};
pub use session::{CommandId, Content, Record, Session, SessionError, Start};
pub use trim::{Limits, Trim, strip_image};

/// What a command returns: any error is shown to the user.
pub type CommandResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

/// A command's function, given its arguments.
type CommandFn<Args> = Arc<dyn Fn(&mut Context, &Args) -> CommandResult + Send + Sync>;

/// A command, with its arguments, ready to run on its thread.
type Job = Box<dyn FnOnce(&mut Context) -> CommandResult + Send>;

/// How a command is run.
#[derive(Clone)]
enum Run {
    /// With the words after its name.
    Words(CommandFn<[String]>),
    /// With the rest of the line after its prefix, which is completed as
    /// a shell command if `sh`.
    Rest { run: CommandFn<str>, sh: bool },
    /// With the words after its name, parsed by a spec.
    Parsed(Arc<Spec>, CommandFn<Matches>),
}

/// A registered command.
#[derive(Clone)]
struct Command {
    description: String,
    run: Run,
}

/// The registered commands, by name (or prefix). Shared with running
/// commands, see [`Context::commands`].
type Commands = Arc<BTreeMap<String, Command>>;

/// The interpreter's working directory, shared with running commands so
/// that the last one started can change it.
type Cwd = Arc<Mutex<SharedCwd>>;

/// The interpreter's working directory, and which command may change it.
struct SharedCwd {
    path: PathBuf,
    /// How many commands have been started: the number of the last one,
    /// the only one that may change the directory.
    started: u64,
}

/// Runs command lines by looking up registered commands.
pub struct Interpreter {
    name: String,
    commands: Commands,
    /// Shared so that a frontend can set them through an `Arc`.
    aliases: Mutex<Aliases>,
    cwd: Cwd,
}

impl Default for Interpreter {
    fn default() -> Self {
        Self::new()
    }
}

impl Interpreter {
    /// An interpreter named hob, with no commands. Its working directory is
    /// the process's (or `/`, if that can't be found).
    pub fn new() -> Self {
        Self::named("hob")
    }

    /// Like [`new`](Self::new), but with the given name, which commands and
    /// frontends show to the user (e.g. "Exit hob").
    pub fn named(name: impl Into<String>) -> Self {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
        Self {
            name: name.into(),
            commands: Commands::default(),
            aliases: Mutex::default(),
            cwd: Arc::new(Mutex::new(SharedCwd {
                path: cwd,
                started: 0,
            })),
        }
    }

    /// The program's name, as shown to the user.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The working directory, which commands started from now on get.
    pub fn cwd(&self) -> PathBuf {
        lock(&self.cwd).path.clone()
    }

    /// Changes the working directory, for commands started from now on.
    ///
    /// # Panics
    ///
    /// If the path is relative.
    pub fn set_cwd(&self, path: impl Into<PathBuf>) {
        lock(&self.cwd).path = absolute(path.into());
    }

    /// Registers a command. It gets the words after its name as arguments.
    /// The description says in one line what it does, e.g. "Print the
    /// arguments"; `help` lists it.
    ///
    /// # Panics
    ///
    /// If a command with this name is already registered, the name doesn't
    /// start with a letter or digit (other first characters are reserved for
    /// other features), or the description is empty or has more than one line.
    pub fn register(
        &mut self,
        name: &str,
        description: impl Into<String>,
        run: impl Fn(&mut Context, &[String]) -> CommandResult + Send + Sync + 'static,
    ) {
        assert!(
            name.starts_with(char::is_alphanumeric),
            "the name {name:?} must start with a letter or digit"
        );
        self.insert(name, description.into(), Run::Words(Arc::new(run)));
    }

    /// Registers a command that declares its arguments: it gets them parsed by
    /// `spec`, which also gives its usage, `help`, and completion. Parse
    /// errors are the command's errors, with its usage.
    ///
    /// # Panics
    ///
    /// Like [`register`](Interpreter::register).
    pub fn register_spec(
        &mut self,
        name: &str,
        description: impl Into<String>,
        spec: Spec,
        run: impl Fn(&mut Context, &Matches) -> CommandResult + Send + Sync + 'static,
    ) {
        assert!(
            name.starts_with(char::is_alphanumeric),
            "the name {name:?} must start with a letter or digit"
        );
        let run = Run::Parsed(Arc::new(spec), Arc::new(run));
        self.insert(name, description.into(), run);
    }

    /// Registers a command that's run for every line starting with `prefix`,
    /// e.g. `!` for `!ls -l`. It gets the rest of the line, unsplit (`ls -l`).
    /// If several prefixes match, the longest wins. `help` lists it like
    /// other commands; Tab doesn't complete it, nor the rest of the line.
    ///
    /// # Panics
    ///
    /// If a command with this prefix is already registered, the prefix
    /// doesn't start with a special character (one that isn't a letter, digit
    /// or whitespace; quotes and `\` aren't allowed either, as they quote the
    /// command name) or contains whitespace, or the description is empty or
    /// has more than one line.
    pub fn register_prefix(
        &mut self,
        prefix: &str,
        description: impl Into<String>,
        run: impl Fn(&mut Context, &str) -> CommandResult + Send + Sync + 'static,
    ) {
        self.insert_prefix(prefix, description.into(), Arc::new(run), false);
    }

    /// Registers a prefix command whose rest of the line is a shell command,
    /// for completion (`!`).
    pub(crate) fn register_sh_prefix(
        &mut self,
        prefix: &str,
        description: impl Into<String>,
        run: impl Fn(&mut Context, &str) -> CommandResult + Send + Sync + 'static,
    ) {
        self.insert_prefix(prefix, description.into(), Arc::new(run), true);
    }

    fn insert_prefix(&mut self, prefix: &str, description: String, run: CommandFn<str>, sh: bool) {
        assert!(
            is_prefix(prefix)
                && !prefix.starts_with(['\'', '"', '\\'])
                && !prefix.contains(char::is_whitespace),
            "the prefix {prefix:?} must start with a special character other than a quote \
             or backslash, and have no whitespace"
        );
        self.insert(prefix, description, Run::Rest { run, sh });
    }

    fn insert(&mut self, name: &str, description: String, run: Run) {
        assert!(
            !description.trim().is_empty() && !description.contains('\n'),
            "the description of {name:?} must be one non-empty line"
        );
        let command = Command { description, run };
        let previous = Arc::make_mut(&mut self.commands).insert(name.to_owned(), command);
        assert!(previous.is_none(), "command {name:?} is already registered");
    }

    /// The names (or prefixes) of all commands, sorted.
    pub fn commands(&self) -> impl Iterator<Item = &str> {
        self.commands.keys().map(String::as_str)
    }

    /// Replaces the aliases with these, for lines run from now on. A line
    /// whose first word (unquoted) is an alias runs with that word replaced
    /// by the alias's line. Its first word can be an alias too, but not
    /// one already replaced, so `ls` can stand for `ls -a`. An alias with
    /// the name of a command hides it; quoting the name (`'ls'`) runs the
    /// command. If two aliases have the same name, the last one counts.
    pub fn set_aliases(&self, aliases: impl IntoIterator<Item = Alias>) {
        let aliases = aliases.into_iter().map(Alias::into_parts).collect();
        *self.aliases.lock().unwrap_or_else(PoisonError::into_inner) = Arc::new(aliases);
    }

    /// The aliases, sorted by name.
    pub fn aliases(&self) -> Vec<Alias> {
        (self.alias_map().iter())
            .map(|(name, line)| Alias::new(name, line).expect("checked when set"))
            .collect()
    }

    fn alias_map(&self) -> Aliases {
        self.aliases
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Completes the word at the end of `line`, like a shell does on Tab:
    /// as far as it's unambiguous, with a space after a finished word. The
    /// first word is a command name; after it, what the command's
    /// [`Spec`] says comes next (options, subcommands, paths, ...).
    /// The rest of a `!` line is completed as a shell command: programs on
    /// `PATH`, then paths. Commands without a spec, and other prefix
    /// commands, aren't completed. Aliases are completed like command
    /// names; after one, the line is completed as its expansion. To
    /// complete at a cursor, pass the line up to it.
    pub fn complete(&self, line: &str) -> Completion {
        let path = std::env::var_os("PATH");
        let aliases = self.alias_map();
        let complete = |line: &str| {
            complete::complete(&self.commands, &aliases, &self.cwd(), path.as_deref(), line)
        };
        match alias::expand(&aliases, line) {
            // Only once the alias is finished, so it can still be completed
            // to a longer name.
            Some(expansion) if expansion.from < line.len() => {
                expansion.unexpand(complete(&expansion.line), line)
            }
            _ => complete(line),
        }
    }

    /// Starts running a command line on a new thread. If it starts with a
    /// special character (after any whitespace), it runs the command with the
    /// longest matching prefix. Otherwise it's split into words at whitespace,
    /// with quotes and backslashes as in a shell (`'a b'`, `"a b"`, `a\ b`)
    /// and `~` as the home directory; the first is the command name.
    /// Aliases are expanded first (see [`set_aliases`](Self::set_aliases)).
    ///
    /// Returns the command's requests, which the frontend must carry out. The
    /// stream ends when the command finishes, after a [`Request::Finished`].
    /// If the command fails or panics, that comes after a [`Request::Log`]
    /// of the error.
    pub fn run(&self, line: &str) -> Result<Requests, Error> {
        let aliases = self.alias_map();
        let expansion = alias::expand(&aliases, line);
        let line = expansion.as_ref().map_or(line, |e| e.line.as_str());
        let line = line.trim_start();
        let unknown = |name: &str| Error::UnknownCommand {
            name: name.to_owned(),
            known: self.commands.keys().cloned().collect(),
        };
        let (name, command): (String, Job) =
            if let Some((prefix, command)) = prefixed(&self.commands, line) {
                let Run::Rest { run, .. } = command.run.clone() else {
                    unreachable!("prefixes are registered with Run::Rest");
                };
                let rest = line[prefix.len()..].to_owned();
                (prefix.clone(), Box::new(move |ctx| run(ctx, &rest)))
            } else {
                let words = line::split(line).map_err(|e| Error::Syntax(e.to_string()))?;
                let mut words = words.into_iter().map(|w| w.value);
                let name = words.next().ok_or(Error::Empty)?;
                // A quoted name can't run a prefix command.
                let command = (self.commands.get(&name))
                    .filter(|_| !is_prefix(&name))
                    .ok_or_else(|| unknown(&name))?;
                let args: Vec<String> = words.collect();
                let job: Job = match command.run.clone() {
                    Run::Words(run) => Box::new(move |ctx| run(ctx, &args)),
                    Run::Parsed(spec, run) => {
                        let path = name.clone();
                        Box::new(move |ctx| run(ctx, &spec.parse(&args, &path)?))
                    }
                    Run::Rest { .. } => unreachable!("prefixes aren't looked up by name"),
                };
                (name, job)
            };
        let (cwd, number) = {
            let mut shared = lock(&self.cwd);
            shared.started += 1;
            (shared.path.clone(), shared.started)
        };
        let (sender, receiver) = mpsc::unbounded();
        let mut ctx = Context {
            name: name.clone(),
            commands: self.commands.clone(),
            aliases,
            cwd: cwd.clone(),
            shared_cwd: self.cwd.clone(),
            number,
            sender,
        };
        thread::Builder::new()
            .name(format!("hob command {name}"))
            .spawn(move || {
                let _scope = logger::for_command(ctx.sender.clone());
                let error = match panic::catch_unwind(AssertUnwindSafe(|| command(&mut ctx))) {
                    Ok(Ok(())) => None,
                    Ok(Err(e)) => Some(e.to_string()),
                    Err(panic) => Some(match panic_message(&*panic) {
                        Some(message) => format!("panicked: {message}"),
                        None => "panicked".to_owned(),
                    }),
                };
                let ending = match error {
                    Some(error) => {
                        ctx.error(error);
                        Ending::Failed
                    }
                    None => Ending::Succeeded,
                };
                let _ = ctx.sender.unbounded_send(Request::Finished(ending));
            })
            .map_err(Error::Spawn)?;
        Ok(Requests { receiver, cwd })
    }
}

/// Whether a command name is a prefix: it starts with a special character.
/// The prefix command that runs `line` (without leading whitespace): the
/// one with the longest matching prefix.
fn prefixed<'a>(commands: &'a Commands, line: &str) -> Option<(&'a String, &'a Command)> {
    (commands.iter())
        .filter(|(prefix, _)| is_prefix(prefix) && line.starts_with(prefix.as_str()))
        .max_by_key(|(prefix, _)| prefix.len())
}

fn is_prefix(name: &str) -> bool {
    name.starts_with(|c: char| !c.is_alphanumeric() && !c.is_whitespace())
}

/// Locks the working directory. Nothing can panic while it's locked, but
/// a poisoned lock would still hold a valid path.
fn lock(cwd: &Cwd) -> std::sync::MutexGuard<'_, SharedCwd> {
    cwd.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Checks that a new working directory is absolute.
fn absolute(path: PathBuf) -> PathBuf {
    assert!(
        path.is_absolute(),
        "the working directory must be absolute: {path:?}"
    );
    path
}

/// The message of a panic, if it has one (`panic!` with a message does).
fn panic_message(panic: &(dyn std::any::Any + Send)) -> Option<&str> {
    match panic.downcast_ref::<&str>() {
        Some(message) => Some(message),
        None => panic.downcast_ref::<String>().map(String::as_str),
    }
}

/// Why [`Interpreter::run`] couldn't start a command.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The line has no command name.
    Empty,
    /// The line couldn't be split into words, e.g. a quote isn't closed.
    Syntax(String),
    /// No command with this name is registered.
    UnknownCommand {
        /// The name in the command line.
        name: String,
        /// The names of all registered commands.
        known: Vec<String>,
    },
    /// The command's thread couldn't be started.
    Spawn(std::io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Empty => f.write_str("no command given"),
            Error::Syntax(message) => f.write_str(message),
            Error::UnknownCommand { name, known } => {
                write!(
                    f,
                    "unknown command {name:?} (commands: {})",
                    known.join(", ")
                )
            }
            Error::Spawn(e) => write!(f, "couldn't start the command: {e}"),
        }
    }
}

impl std::error::Error for Error {}

/// How a command talks to the user. Its methods block the command's thread,
/// not the frontend.
pub struct Context {
    /// The command's name, as the target of its log records.
    name: String,
    commands: Commands,
    aliases: Aliases,
    /// The command's working directory.
    cwd: PathBuf,
    /// The interpreter's working directory.
    shared_cwd: Cwd,
    /// Which command this is, counting from 1 (see [`SharedCwd::started`]).
    number: u64,
    sender: mpsc::UnboundedSender<Request>,
}

impl Context {
    /// All registered commands, sorted by name: their names (or prefixes)
    /// and descriptions.
    pub fn commands(&self) -> impl Iterator<Item = (&str, &str)> {
        (self.commands.iter()).map(|(name, command)| (name.as_str(), command.description.as_str()))
    }

    /// The aliases, sorted by name: their names and lines.
    pub fn aliases(&self) -> impl Iterator<Item = (&str, &str)> {
        (self.aliases.iter()).map(|(name, line)| (name.as_str(), line.as_str()))
    }

    /// Help for a command (or prefix): its description, and its usage and
    /// options if it declared its arguments ([`Interpreter::register_spec`]).
    /// For an alias, what it stands for, then the help of a command it
    /// hides, if any. `None` if there's no such command or alias.
    pub fn help(&self, name: &str) -> Option<String> {
        let alias = (self.aliases.get(name)).map(|line| format!("{name} is an alias for {line}"));
        let command = self.commands.get(name).map(|command| {
            let summary = format!("{name} — {}", command.description);
            match &command.run {
                Run::Parsed(spec, _) => format!("{summary}\n{}", spec.help(name)),
                _ => summary,
            }
        });
        match (alias, command) {
            (Some(alias), Some(command)) => Some(format!("{alias}\n{command}")),
            (alias, command) => alias.or(command),
        }
    }

    /// The working directory: the interpreter's when the command started,
    /// unless the command changed it.
    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    /// Changes the working directory, like `cd`: for this command, and, if
    /// no command has been started since this one, for commands started
    /// from now on. Commands already running keep theirs. The path isn't
    /// checked or normalized.
    ///
    /// # Panics
    ///
    /// If the path is relative; [`resolve`](Context::resolve) it first.
    pub fn set_cwd(&mut self, path: impl Into<PathBuf>) {
        self.cwd = absolute(path.into());
        let mut shared = lock(&self.shared_cwd);
        if shared.started == self.number {
            shared.path = self.cwd.clone();
        }
    }

    /// Turns a path given by the user into one the command can use: relative
    /// to the working directory. It isn't normalized, so `..` is left for the
    /// OS to follow. (`~` is expanded when the command line is split, so it
    /// isn't expanded here.)
    pub fn resolve(&self, path: impl AsRef<Path>) -> PathBuf {
        self.cwd.join(path)
    }

    /// Shows a message to the user.
    pub fn print(&self, message: impl Into<String>) {
        // If the frontend is gone, nobody would see it anyway.
        let _ = self.sender.unbounded_send(Request::Print(message.into()));
    }

    /// Logs an error: something failed. Returning an error from the command
    /// logs it too.
    pub fn error(&self, message: impl Into<String>) {
        self.log(Level::Error, message);
    }

    /// Logs a warning: something may be wrong.
    pub fn warn(&self, message: impl Into<String>) {
        self.log(Level::Warn, message);
    }

    /// Logs something useful to know.
    pub fn info(&self, message: impl Into<String>) {
        self.log(Level::Info, message);
    }

    /// Logs something only useful for debugging. It isn't saved with the
    /// session, and frontends may hide it.
    pub fn debug(&self, message: impl Into<String>) {
        self.log(Level::Debug, message);
    }

    fn log(&self, level: Level, message: impl Into<String>) {
        let record = LogRecord::new(level, &self.name, message);
        let _ = self.sender.unbounded_send(Request::Log(record));
    }

    /// All log records the frontend has, oldest first: from commands and from
    /// elsewhere, including hidden and ephemeral ones.
    pub fn log_records(&self) -> Result<Vec<LogRecord>, Closed> {
        let (reply, receiver) = std_mpsc::channel();
        let request = Request::LogRecords(RecordsReply(reply));
        self.sender.unbounded_send(request).map_err(|_| Closed)?;
        receiver.recv().map_err(|_| Closed)
    }

    /// The command lines of the other commands still running, oldest first.
    pub fn running_commands(&self) -> Result<Vec<String>, Closed> {
        let (reply, receiver) = std_mpsc::channel();
        let request = Request::RunningCommands(LinesReply(reply));
        self.sender.unbounded_send(request).map_err(|_| Closed)?;
        receiver.recv().map_err(|_| Closed)
    }

    /// Clears the scrollback, like `clear` in a terminal. Blocks of other
    /// commands that are still running are kept, and so are log records, for
    /// [`log_records`](Context::log_records). This command's own block is
    /// cleared too, so it should be the last thing the command does: the
    /// frontend may drop what it shows afterwards.
    pub fn clear(&self) {
        let _ = self.sender.unbounded_send(Request::Clear);
    }

    /// Asks the frontend to exit, like closing its window. Commands still
    /// running are interrupted, so this should be the last thing the command
    /// does. A frontend without a window of its own leaves it to its client.
    pub fn exit(&self) {
        let _ = self.sender.unbounded_send(Request::Exit);
    }

    /// Shows a frozen island, e.g. to present a result. Create it with
    /// [`IslandBuilder::freeze`].
    pub fn print_island(&self, island: FrozenIsland) {
        let _ = self.sender.unbounded_send(Request::PrintIsland(island));
    }

    /// Shows an island and waits until the user submits or cancels it.
    pub fn show(&self, builder: IslandBuilder) -> Result<Outcome, ShowError> {
        let (reply, receiver) = std_mpsc::channel();
        let show = Show {
            builder,
            reply: Reply(reply),
        };
        self.sender
            .unbounded_send(Request::Show(show))
            .map_err(|_| ShowError::Closed)?;
        match receiver.recv() {
            Ok(Ok(outcome)) => Ok(outcome),
            Ok(Err(e)) => Err(ShowError::Invalid(e)),
            Err(_) => Err(ShowError::Closed),
        }
    }
}

/// Why [`Context::show`] failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum ShowError {
    /// The island is invalid (see [`IslandBuilder::build`]).
    Invalid(kettle_ui::Error),
    /// The frontend closed the island without an outcome, e.g. because it is
    /// shutting down.
    Closed,
}

impl fmt::Display for ShowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ShowError::Invalid(e) => write!(f, "invalid island: {e}"),
            ShowError::Closed => f.write_str("the island was closed"),
        }
    }
}

impl std::error::Error for ShowError {}

/// The frontend dropped a request without replying, e.g. because it is
/// shutting down.
#[derive(Debug)]
pub struct Closed;

impl fmt::Display for Closed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the frontend closed the request")
    }
}

impl std::error::Error for Closed {}

/// Something a running command asks the frontend to do.
pub enum Request {
    /// Show a message to the user.
    Print(String),
    /// Show a log record to the user (and save it, unless it's ephemeral).
    Log(LogRecord),
    /// Show a frozen island to the user.
    PrintIsland(FrozenIsland),
    /// Show an island, and reply with its outcome.
    Show(Show),
    /// Reply with all log records; see [`Context::log_records`].
    LogRecords(RecordsReply),
    /// Reply with the command lines of the other running commands; see
    /// [`Context::running_commands`].
    RunningCommands(LinesReply),
    /// Clear the scrollback; see [`Context::clear`].
    Clear,
    /// Exit; see [`Context::exit`].
    Exit,
    /// The command finished; this is its last request.
    Finished(Ending),
}

/// How a command ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Ending {
    /// It returned `Ok`.
    Succeeded,
    /// It returned an error or panicked.
    Failed,
    /// The frontend exited while it was running. Never sent by a command.
    Interrupted,
}

/// Sends log records back to the command; see [`Context::log_records`].
pub struct RecordsReply(std_mpsc::Sender<Vec<LogRecord>>);

impl RecordsReply {
    /// Sends the records, oldest first.
    pub fn send(self, records: Vec<LogRecord>) {
        let _ = self.0.send(records);
    }
}

/// Sends command lines back to the command; see
/// [`Context::running_commands`].
pub struct LinesReply(std_mpsc::Sender<Vec<String>>);

impl LinesReply {
    /// Sends the lines.
    pub fn send(self, lines: Vec<String>) {
        let _ = self.0.send(lines);
    }
}

/// A request to show an island; see [`Context::show`].
pub struct Show {
    builder: IslandBuilder,
    reply: Reply,
}

impl Show {
    /// The island to show, and where to send its outcome.
    pub fn into_parts(self) -> (IslandBuilder, Reply) {
        (self.builder, self.reply)
    }
}

/// Sends the outcome of a shown island back to the command. Dropping it
/// without sending makes [`Context::show`] fail with [`ShowError::Closed`].
pub struct Reply(std_mpsc::Sender<Result<Outcome, kettle_ui::Error>>);

impl Reply {
    /// Sends the outcome: the user submitted or cancelled the island.
    pub fn send(self, outcome: Outcome) {
        // The command may have panicked meanwhile; then nobody is waiting.
        let _ = self.0.send(Ok(outcome));
    }

    /// Reports that the island couldn't be shown because it's invalid.
    pub fn fail(self, error: kettle_ui::Error) {
        let _ = self.0.send(Err(error));
    }
}

/// The requests of one running command. The stream ends when the command
/// finishes.
pub struct Requests {
    receiver: mpsc::UnboundedReceiver<Request>,
    cwd: PathBuf,
}

impl Requests {
    /// The working directory the command started in.
    pub fn cwd(&self) -> &Path {
        &self.cwd
    }
}

impl Stream for Requests {
    type Item = Request;

    fn poll_next(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Request>> {
        Pin::new(&mut self.get_mut().receiver).poll_next(cx)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use kettle_ui::widget::column;

    use super::*;

    /// Waits for the next request; `None` once the command has finished
    /// (after [`Request::Finished`], see [`ending`]).
    fn next(requests: &mut Requests) -> Option<Request> {
        match receive(requests)? {
            Request::Finished(_) => None,
            request => Some(request),
        }
    }

    fn receive(requests: &mut Requests) -> Option<Request> {
        loop {
            match requests.receiver.try_recv() {
                Ok(request) => return Some(request),
                Err(mpsc::TryRecvError::Closed) => return None,
                Err(mpsc::TryRecvError::Empty) => thread::sleep(Duration::from_millis(1)),
            }
        }
    }

    /// Waits for the command to finish, skipping its other requests; how it
    /// ended. Checks that the stream ends right after.
    fn ending(requests: &mut Requests) -> Ending {
        loop {
            match receive(requests) {
                Some(Request::Finished(ending)) => {
                    assert!(receive(requests).is_none());
                    return ending;
                }
                Some(_) => {}
                None => panic!("finished without Request::Finished"),
            }
        }
    }

    /// Waits for a log record; returns it as `level: message`.
    fn logged(requests: &mut Requests) -> String {
        match next(requests) {
            Some(Request::Log(record)) => record.to_string(),
            Some(_) => panic!("expected Log"),
            None => panic!("expected Log, but the command finished"),
        }
    }

    fn printed(requests: &mut Requests) -> String {
        match next(requests) {
            Some(Request::Print(message)) => message,
            Some(_) => panic!("expected Print"),
            None => panic!("expected Print, but the command finished"),
        }
    }

    fn interpreter() -> Interpreter {
        let mut i = Interpreter::new();
        i.register("echo", "Test", |ctx, args| {
            ctx.print(args.join("|"));
            Ok(())
        });
        i.register("fail", "Test", |_, _| Err("it broke".into()));
        i.register("panic", "Test", |_, _| panic!("test panic"));
        i.register("ask", "Test", |ctx, _| {
            match ctx.show(IslandBuilder::new(column([]))) {
                Ok(Outcome::Submitted(_)) => ctx.print("submitted"),
                Ok(Outcome::Cancelled) => ctx.print("cancelled"),
                Ok(Outcome::Pressed(id, _)) => ctx.print(format!("pressed {id}")),
                Err(e) => ctx.print(e.to_string()),
            }
            Ok(())
        });
        i
    }

    #[test]
    fn arguments_are_split_at_whitespace() {
        let mut requests = interpreter().run("  echo a  b\tc ").unwrap();
        assert_eq!(printed(&mut requests), "a|b|c");
        assert!(next(&mut requests).is_none());
    }

    #[test]
    fn arguments_can_be_quoted() {
        let i = interpreter();
        assert_eq!(
            printed(&mut i.run(r#"'echo' "a b" c\ d"#).unwrap()),
            "a b|c d"
        );
        let Err(Error::Syntax(message)) = i.run("echo 'a") else {
            panic!("expected Syntax");
        };
        assert_eq!(message, "missing closing '");
    }

    #[test]
    fn quoted_names_are_not_prefixes() {
        let Err(Error::UnknownCommand { name, .. }) = prefixed().run("'!' x") else {
            panic!("expected UnknownCommand");
        };
        assert_eq!(name, "!");
    }

    #[test]
    fn unknown_command_lists_known_ones() {
        let error = interpreter().run("nope").err().unwrap();
        assert_eq!(
            error.to_string(),
            r#"unknown command "nope" (commands: ask, echo, fail, panic)"#
        );
    }

    #[test]
    fn empty_line_is_an_error() {
        assert!(matches!(interpreter().run("  "), Err(Error::Empty)));
    }

    #[test]
    fn errors_and_panics_are_logged() {
        let mut requests = interpreter().run("fail").unwrap();
        assert_eq!(logged(&mut requests), "error: it broke");
        assert_eq!(ending(&mut requests), Ending::Failed);
        let mut requests = interpreter().run("panic").unwrap();
        assert_eq!(logged(&mut requests), "error: panicked: test panic");
        assert_eq!(ending(&mut requests), Ending::Failed);
        let mut requests = interpreter().run("echo hi").unwrap();
        assert_eq!(ending(&mut requests), Ending::Succeeded);
    }

    #[test]
    fn commands_log_with_their_name_as_target() {
        let mut i = Interpreter::new();
        i.register("chatty", "Test", |ctx, _| {
            ctx.warn("careful");
            ctx.debug("details");
            Ok(())
        });
        let mut requests = i.run("chatty").unwrap();
        let Some(Request::Log(warning)) = next(&mut requests) else {
            panic!("expected Log");
        };
        assert_eq!((warning.level, &*warning.target), (Level::Warn, "chatty"));
        assert!(!warning.ephemeral);
        assert_eq!(logged(&mut requests), "debug: details");
    }

    #[test]
    fn frozen_islands_can_be_printed() {
        let mut i = Interpreter::new();
        i.register("result", "Test", |ctx, _| {
            ctx.print_island(IslandBuilder::new(column([])).freeze()?);
            Ok(())
        });
        let mut requests = i.run("result").unwrap();
        assert!(matches!(next(&mut requests), Some(Request::PrintIsland(_))));
        assert!(next(&mut requests).is_none());
    }

    #[test]
    fn show_waits_for_the_outcome() {
        let mut requests = interpreter().run("ask").unwrap();
        let Some(Request::Show(show)) = next(&mut requests) else {
            panic!("expected Show");
        };
        let (_, reply) = show.into_parts();
        reply.send(Outcome::Cancelled);
        assert_eq!(printed(&mut requests), "cancelled");
    }

    #[test]
    fn show_fails_when_the_reply_is_dropped() {
        let mut requests = interpreter().run("ask").unwrap();
        let Some(Request::Show(show)) = next(&mut requests) else {
            panic!("expected Show");
        };
        drop(show);
        assert_eq!(printed(&mut requests), "the island was closed");
    }

    fn completion(line: &str, candidates: &[&str]) -> complete::Listed {
        complete::Listed::new(line, candidates)
    }

    /// Completes `line`, leaving out the filled-in lines (tested in
    /// `complete`).
    fn complete(i: &Interpreter, line: &str) -> complete::Listed {
        i.complete(line).into()
    }

    #[test]
    fn completes_command_names() {
        let mut i = Interpreter::new();
        for name in ["fruit", "fruit-search", "contact", "căt", "cătalog"] {
            i.register(name, "Test", |_, _| Ok(()));
        }
        assert_eq!(complete(&i, "co"), completion("contact ", &[]));
        assert_eq!(complete(&i, "  co"), completion("  contact ", &[]));
        assert_eq!(
            complete(&i, "fr"),
            completion("fruit", &["fruit", "fruit-search"])
        );
        assert_eq!(
            complete(&i, "c"),
            completion("c", &["contact", "căt", "cătalog"])
        );
        assert_eq!(complete(&i, "că"), completion("căt", &["căt", "cătalog"]));
        assert_eq!(complete(&i, "x"), completion("x", &[]));
        // Arguments aren't completed.
        assert_eq!(complete(&i, "contact co"), completion("contact co", &[]));
        assert_eq!(complete(&i, "contact "), completion("contact ", &[]));
    }

    #[test]
    fn completing_nothing_lists_all_commands() {
        let c = complete(&interpreter(), "");
        assert_eq!(c, completion("", &["ask", "echo", "fail", "panic"]));
    }

    #[test]
    fn commands_share_the_working_directory() {
        let mut i = Interpreter::new();
        i.set_cwd("/start");
        i.register("cd", "Test", |ctx, args| {
            let path = ctx.resolve(&args[0]);
            ctx.set_cwd(path);
            ctx.print(ctx.cwd().display().to_string());
            Ok(())
        });
        i.register("pwd", "Test", |ctx, _| {
            ctx.print(ctx.cwd().display().to_string());
            Ok(())
        });
        let mut requests = i.run("cd sub").unwrap();
        assert_eq!(requests.cwd(), Path::new("/start"));
        assert_eq!(printed(&mut requests), "/start/sub");
        assert!(next(&mut requests).is_none());
        assert_eq!(i.cwd(), Path::new("/start/sub"));
        let mut requests = i.run("pwd").unwrap();
        assert_eq!(requests.cwd(), Path::new("/start/sub"));
        assert_eq!(printed(&mut requests), "/start/sub");
    }

    #[test]
    fn running_commands_keep_their_working_directory() {
        let mut i = Interpreter::new();
        i.set_cwd("/old");
        i.register("wait", "Test", |ctx, _| {
            let _ = ctx.show(IslandBuilder::new(column([])));
            ctx.print(ctx.cwd().display().to_string());
            Ok(())
        });
        let mut requests = i.run("wait").unwrap();
        let Some(Request::Show(show)) = next(&mut requests) else {
            panic!("expected Show");
        };
        i.set_cwd("/new");
        drop(show);
        assert_eq!(printed(&mut requests), "/old");
    }

    #[test]
    fn only_the_last_command_started_changes_the_working_directory() {
        let mut i = Interpreter::new();
        i.set_cwd("/start");
        i.register("later", "Test", |ctx, args| {
            let _ = ctx.show(IslandBuilder::new(column([])));
            ctx.set_cwd(ctx.resolve(&args[0]));
            ctx.print(ctx.cwd().display().to_string());
            Ok(())
        });
        i.register("pwd", "Test", |ctx, _| {
            ctx.print(ctx.cwd().display().to_string());
            Ok(())
        });
        let mut requests = i.run("later a").unwrap();
        let Some(Request::Show(show)) = next(&mut requests) else {
            panic!("expected Show");
        };
        // A command started later, even one that has finished, takes over.
        let mut pwd = i.run("pwd").unwrap();
        assert_eq!(printed(&mut pwd), "/start");
        assert!(next(&mut pwd).is_none());
        drop(show);
        assert_eq!(printed(&mut requests), "/start/a");
        assert!(next(&mut requests).is_none());
        assert_eq!(i.cwd(), Path::new("/start"));

        // With nothing started since, it changes the shared one.
        let mut requests = i.run("later b").unwrap();
        let Some(Request::Show(show)) = next(&mut requests) else {
            panic!("expected Show");
        };
        drop(show);
        assert_eq!(printed(&mut requests), "/start/b");
        assert!(next(&mut requests).is_none());
        assert_eq!(i.cwd(), Path::new("/start/b"));
    }

    #[test]
    fn paths_are_resolved_against_the_working_directory() {
        let mut i = Interpreter::new();
        i.set_cwd("/work");
        i.register("resolve", "Test", |ctx, args| {
            for arg in args {
                ctx.print(ctx.resolve(arg).display().to_string());
            }
            Ok(())
        });
        let mut requests = i.run("resolve a ../b /c ~x '~'").unwrap();
        for expected in ["/work/a", "/work/../b", "/c", "/work/~x", "/work/~"] {
            assert_eq!(printed(&mut requests), expected);
        }
        if let Some(home) = std::env::home_dir() {
            let mut requests = i.run("resolve ~ ~/d").unwrap();
            assert_eq!(printed(&mut requests), home.display().to_string());
            assert_eq!(printed(&mut requests), home.join("d").display().to_string());
        }
    }

    #[test]
    #[should_panic(expected = "must be absolute")]
    fn the_working_directory_must_be_absolute() {
        Interpreter::new().set_cwd("relative");
    }

    #[test]
    #[should_panic(expected = "must be one non-empty line")]
    fn descriptions_must_be_one_line() {
        Interpreter::new().register("x", "One\ntwo", |_, _| Ok(()));
    }

    #[test]
    #[should_panic(expected = "must start with a letter or digit")]
    fn names_must_not_start_with_a_special_character() {
        Interpreter::new().register("!x", "Test", |_, _| Ok(()));
    }

    #[test]
    #[should_panic(expected = "must start with a letter or digit")]
    fn names_must_not_be_empty() {
        Interpreter::new().register("", "Test", |_, _| Ok(()));
    }

    fn prefixed() -> Interpreter {
        let mut i = Interpreter::new();
        i.register("echo", "Test", |ctx, args| {
            ctx.print(args.join(" "));
            Ok(())
        });
        i.register_prefix("!", "Test", |ctx, rest| {
            ctx.print(format!("1:{rest}"));
            Ok(())
        });
        i.register_prefix("!!", "Test", |ctx, rest| {
            ctx.print(format!("2:{rest}"));
            Ok(())
        });
        i
    }

    #[test]
    fn prefix_commands_get_the_rest_of_the_line() {
        let i = prefixed();
        assert_eq!(printed(&mut i.run("!ls  -l").unwrap()), "1:ls  -l");
        assert_eq!(printed(&mut i.run("  ! ls").unwrap()), "1: ls");
        assert_eq!(printed(&mut i.run("!").unwrap()), "1:");
        assert_eq!(printed(&mut i.run("echo !x").unwrap()), "!x");
    }

    #[test]
    fn the_longest_prefix_wins() {
        let i = prefixed();
        assert_eq!(printed(&mut i.run("!!x").unwrap()), "2:x");
    }

    #[test]
    fn unmatched_prefixes_are_unknown_commands() {
        let Err(Error::UnknownCommand { name, .. }) = prefixed().run("@x y") else {
            panic!("expected UnknownCommand");
        };
        assert_eq!(name, "@x");
    }

    #[test]
    fn prefix_commands_are_not_completed() {
        let i = prefixed();
        assert_eq!(complete(&i, "").line, "echo ");
        assert_eq!(complete(&i, "!").line, "!");
    }

    #[test]
    #[should_panic(expected = "must start with a special character")]
    fn prefixes_must_start_with_a_special_character() {
        Interpreter::new().register_prefix("x", "Test", |_, _| Ok(()));
    }

    #[test]
    #[should_panic(expected = "must start with a special character")]
    fn prefixes_must_not_start_with_a_quote() {
        Interpreter::new().register_prefix("'", "Test", |_, _| Ok(()));
    }

    #[test]
    #[should_panic(expected = "must start with a special character")]
    fn prefixes_must_not_contain_whitespace() {
        Interpreter::new().register_prefix("! ", "Test", |_, _| Ok(()));
    }

    #[test]
    #[should_panic(expected = "already registered")]
    fn registering_twice_panics() {
        let mut i = interpreter();
        i.register("echo", "Test", |_, _| Ok(()));
    }

    fn aliased() -> Interpreter {
        let mut i = prefixed();
        i.register_spec(
            "color",
            "Test",
            Spec::new().arg("WHEN", args::Kind::Choice(&["always", "never"])),
            |ctx, args| {
                ctx.print(args.value("WHEN").unwrap_or_default().to_owned());
                Ok(())
            },
        );
        let aliases = [
            ("e", "echo a"),
            ("echo", "echo x"),
            ("bang", "!b"),
            ("c", "color"),
            ("cc", "c"),
        ];
        i.set_aliases(aliases.map(|(name, line)| Alias::new(name, line).unwrap()));
        i
    }

    #[test]
    fn aliases_are_expanded() {
        let i = aliased();
        let run = |line| printed(&mut i.run(line).unwrap());
        assert_eq!(run("e b c"), "x a b c");
        assert_eq!(run("'echo' b"), "b");
        assert_eq!(run("bang  c"), "1:b  c");
        assert_eq!(run("cc never"), "never");
        assert_eq!(
            i.aliases().iter().map(Alias::name).collect::<Vec<_>>(),
            ["bang", "c", "cc", "e", "echo"]
        );
        i.set_aliases([]);
        assert_eq!(run("echo b"), "b");
    }

    #[test]
    fn aliases_are_completed() {
        let i = aliased();
        assert_eq!(complete(&i, "ec"), completion("echo ", &[]));
        assert_eq!(complete(&i, "c"), completion("c", &["c", "cc", "color"]));
        assert_eq!(complete(&i, "cc "), completion("cc ", &["always", "never"]));
        assert_eq!(complete(&i, " cc  n"), completion(" cc  never ", &[]));
        let only = i.complete("c a").only.unwrap();
        assert_eq!(only.bare, "c always");
    }
}

// The README's examples, compiled as doctests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
