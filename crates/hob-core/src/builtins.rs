//! Commands that work with any frontend. Register them with [`register`]:
//!
//! - `clear`: clears the scrollback.
//! - `exit`: exits hob; if other commands are running, asks first, listing
//!   them.
//! - `help [COMMAND]`: lists all commands with their descriptions in a table,
//!   then the aliases, or shows the full help of one.
//! - `jobs`: lists the other commands still running, oldest first.
//! - `messages [LEVEL]`: lists the log records the frontend has, oldest
//!   first, from `LEVEL` up (`info` by default, so `messages debug` lists
//!   all).
//!
//! The shell command is separate ([`register_shell`]), so a program can
//! have the builtins without it:
//!
//! - `!COMMAND`: runs a shell command with `sh -c`, in the working directory,
//!   printing its output (stdout and stderr) as it comes.

use std::io::Read;
use std::process::Stdio;
use std::sync::mpsc;
use std::thread;

use jiff::tz::TimeZone;
use jiff::{Timestamp, Zoned};

use kettle_ui::widget::{button_danger, cancel_button, column, label, row, table_horizontal};
use kettle_ui::{IslandBuilder, Outcome};

use crate::args::{Kind, Matches, Spec};
use crate::{CommandResult, Context, Interpreter, Level, LogRecord};

/// Registers the built-in commands, except the shell command.
pub fn register(interpreter: &mut Interpreter) {
    interpreter.register_spec("clear", "Clear the scrollback", Spec::new(), clear);
    let exit_description = format!("Exit {}", interpreter.name());
    interpreter.register_spec("exit", exit_description, Spec::new(), exit);
    let commands = Kind::custom(|ctx| {
        let names = ctx.commands().iter().chain(ctx.aliases());
        names.map(|&c| c.to_owned()).collect()
    });
    interpreter.register_spec(
        "help",
        "List the commands, or describe one",
        Spec::new().arg("COMMAND", commands).optional(),
        help,
    );
    interpreter.register_spec("jobs", "List the other running commands", Spec::new(), jobs);
    let levels = Kind::custom(|_| {
        let levels = ["error", "warn", "info", "debug"];
        levels.map(str::to_owned).to_vec()
    });
    interpreter.register_spec(
        "messages",
        "List log messages, from LEVEL up (info by default)",
        Spec::new().arg("LEVEL", levels).optional(),
        messages,
    );
}

/// Registers the shell command, `!COMMAND`.
pub fn register_shell(interpreter: &mut Interpreter) {
    interpreter.register_sh_prefix("!", "Run a shell command: !COMMAND", shell);
}

/// The most output of a shell command that's shown. The scrollback isn't
/// made for more, and it's saved with the session.
const SHELL_OUTPUT_LIMIT: usize = 1024 * 1024;

/// Runs `command` with `sh -c`, with pipes for stdio. Nothing is written to
/// its stdin, which is closed right away. It doesn't inherit startup
/// notification tokens. Its stdout and stderr are printed
/// as they come, a chunk of whole lines at a time, up to
/// [`SHELL_OUTPUT_LIMIT`]; the rest is read but dropped. Exiting with a
/// failure is an error.
fn shell(ctx: &mut Context, command: &str) -> CommandResult {
    if command.trim().is_empty() {
        return Err("usage: !COMMAND".into());
    }
    let mut child = std::process::Command::new("sh")
        .arg("-c")
        .arg(command)
        .current_dir(ctx.cwd())
        // The launcher's startup notification token is for hob's window.
        .env_remove("XDG_ACTIVATION_TOKEN")
        .env_remove("DESKTOP_STARTUP_ID")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("couldn't run sh: {e}"))?;
    drop(child.stdin.take());
    let pipes: [Box<dyn Read + Send>; 2] = [
        Box::new(child.stdout.take().expect("stdout is piped")),
        Box::new(child.stderr.take().expect("stderr is piped")),
    ];
    let (sender, receiver) = mpsc::channel();
    thread::scope(|scope| {
        for (index, mut pipe) in pipes.into_iter().enumerate() {
            let sender = sender.clone();
            scope.spawn(move || {
                let mut buffer = vec![0; 64 * 1024];
                // A read error is treated like the end of the output.
                while let Ok(n @ 1..) = pipe.read(&mut buffer) {
                    let _ = sender.send((index, buffer[..n].to_vec()));
                }
            });
        }
        drop(sender);
        let mut output = ShellOutput::default();
        for (index, chunk) in receiver {
            output.add(ctx, index, &chunk);
        }
        output.finish(ctx);
    });
    let status = child.wait()?;
    match status.code() {
        _ if status.success() => Ok(()),
        Some(code) => Err(format!("exited with status {code}").into()),
        None => Err("was killed by a signal".into()),
    }
}

/// Prints a shell command's output: whole lines, each stream's own.
#[derive(Default)]
struct ShellOutput {
    /// The incomplete last line of stdout and of stderr.
    partial: [Vec<u8>; 2],
    /// How many bytes were printed.
    printed: usize,
    /// Whether output was dropped over the limit.
    truncated: bool,
}

impl ShellOutput {
    /// Adds a chunk read from stream `index`, printing its whole lines.
    fn add(&mut self, ctx: &Context, index: usize, chunk: &[u8]) {
        if self.truncated {
            return;
        }
        let partial = &mut self.partial[index];
        partial.extend_from_slice(chunk);
        if partial.len() > SHELL_OUTPUT_LIMIT {
            // A line too long to show whole.
            let line = std::mem::take(partial);
            self.print(ctx, &line);
        } else if let Some(end) = partial.iter().rposition(|&b| b == b'\n') {
            let rest = partial.split_off(end + 1);
            let lines = std::mem::replace(partial, rest);
            self.print(ctx, &lines);
        }
    }

    /// Prints the incomplete last lines.
    fn finish(mut self, ctx: &Context) {
        for partial in std::mem::take(&mut self.partial) {
            self.print(ctx, &partial);
        }
    }

    /// Prints `bytes` (without a final line break), as far as the limit
    /// allows; warns once when it's reached.
    fn print(&mut self, ctx: &Context, bytes: &[u8]) {
        if bytes.is_empty() || self.truncated {
            return;
        }
        let left = SHELL_OUTPUT_LIMIT - self.printed;
        let shown = &bytes[..bytes.len().min(left)];
        self.printed += shown.len();
        let shown = shown.strip_suffix(b"\n").unwrap_or(shown);
        if !shown.is_empty() {
            ctx.print(String::from_utf8_lossy(shown));
        }
        if bytes.len() > left {
            self.truncated = true;
            ctx.warn("output truncated at 1 MiB");
        }
    }
}

fn clear(ctx: &mut Context, _: &Matches) -> CommandResult {
    ctx.clear();
    Ok(())
}

fn exit(ctx: &mut Context, _: &Matches) -> CommandResult {
    let running = ctx.running_commands()?;
    if !running.is_empty() {
        // "Yes" isn't a submit button, so Enter can't confirm by accident.
        let island = IslandBuilder::new(column(
            [label("These commands are still running:")]
                .into_iter()
                .chain(running.into_iter().map(label))
                .chain([
                    label("Exit anyway? They will be interrupted."),
                    row([button_danger("exit", "Yes [y]"), cancel_button("No [n]")]),
                ]),
        ));
        if !matches!(ctx.show(island)?, Outcome::Pressed(..)) {
            ctx.print("Not exiting.");
            return Ok(());
        }
    }
    ctx.exit();
    Ok(())
}

fn help(ctx: &mut Context, args: &Matches) -> CommandResult {
    match args.value("COMMAND") {
        None => {
            let commands =
                (ctx.commands()).map(|(name, description)| (name, description.to_owned()));
            let aliases = (ctx.aliases()).map(|(name, line)| (name, format!("Alias for {line}")));
            let rows = (commands.chain(aliases))
                .map(|(name, description)| [label(name), label(description)]);
            let table = table_horizontal(rows.collect::<Vec<_>>());
            ctx.print_island(IslandBuilder::new(table).freeze()?);
        }
        Some(name) => match ctx.help(name) {
            Some(help) => ctx.print(help),
            None => return Err(format!("no command or alias {name:?}").into()),
        },
    }
    Ok(())
}

fn jobs(ctx: &mut Context, _: &Matches) -> CommandResult {
    let running = ctx.running_commands()?;
    match running.is_empty() {
        true => ctx.print("No other commands are running."),
        false => ctx.print(running.join("\n")),
    }
    Ok(())
}

fn messages(ctx: &mut Context, args: &Matches) -> CommandResult {
    let level = match args.value("LEVEL") {
        None => Level::Info,
        Some(level) => level.parse()?,
    };
    let now = Timestamp::now().to_zoned(TimeZone::system());
    let lines: Vec<String> = (ctx.log_records()?.iter())
        .filter(|record| record.level <= level)
        .map(|record| format_record(record, &now))
        .collect();
    // One print, rather than one per record.
    match lines.is_empty() {
        true => ctx.print("No messages."),
        false => ctx.print(lines.join("\n")),
    }
    Ok(())
}

/// `time level target: message`. The time is in the time zone of `now`, with
/// the date only if it isn't today.
fn format_record(record: &LogRecord, now: &Zoned) -> String {
    let time = match Timestamp::try_from(record.time) {
        Ok(time) => {
            let time = time.to_zoned(now.time_zone().clone());
            let format = match time.date() == now.date() {
                true => "%H:%M:%S",
                false => "%Y-%m-%d %H:%M:%S",
            };
            time.strftime(format).to_string()
        }
        Err(_) => "?".to_owned(),
    };
    let LogRecord {
        level,
        target,
        message,
        ..
    } = record;
    format!("{time} {level} {target}: {message}")
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use futures_core::Stream;

    use kettle_ui_headless::outline;

    use super::*;
    use crate::Request;

    fn record(level: Level, target: &str, message: &str, secs: u64) -> LogRecord {
        LogRecord {
            time: SystemTime::UNIX_EPOCH + Duration::from_secs(secs),
            ..LogRecord::new(level, target, message)
        }
    }

    #[test]
    fn formats_records_with_the_date_only_if_not_today() {
        let now = Timestamp::from_second(86_400 + 3_600)
            .unwrap()
            .to_zoned(TimeZone::UTC);
        let today = record(Level::Warn, "iced_winit", "slow", 86_400 + 61);
        assert_eq!(
            format_record(&today, &now),
            "00:01:01 warning iced_winit: slow"
        );
        let yesterday = record(Level::Error, "fail", "it broke", 3_599);
        assert_eq!(
            format_record(&yesterday, &now),
            "1970-01-01 00:59:59 error fail: it broke"
        );
    }

    /// Runs `line`, answering its request for log records with `records`;
    /// returns what it prints or logs.
    fn run(line: &str, records: Vec<LogRecord>) -> Vec<String> {
        run_with(line, records, vec![], None)
    }

    /// Like [`run`], but also answers the request for running commands with
    /// `running`, and an island with `outcome` (shown as `<island>`).
    fn run_with(
        line: &str,
        records: Vec<LogRecord>,
        running: Vec<String>,
        outcome: Option<Outcome>,
    ) -> Vec<String> {
        run_on(&interpreter(), line, records, running, outcome)
    }

    fn interpreter() -> Interpreter {
        let mut interpreter = Interpreter::new();
        register(&mut interpreter);
        register_shell(&mut interpreter);
        interpreter
    }

    /// Like [`run_with`], with `interpreter`.
    fn run_on(
        interpreter: &Interpreter,
        line: &str,
        records: Vec<LogRecord>,
        running: Vec<String>,
        outcome: Option<Outcome>,
    ) -> Vec<String> {
        let mut requests = interpreter.run(line).unwrap();
        let mut records = Some(records);
        let (mut running, mut outcome) = (Some(running), outcome);
        let mut output = Vec::new();
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);
        loop {
            match std::pin::Pin::new(&mut requests).poll_next(&mut cx) {
                std::task::Poll::Ready(Some(request)) => match request {
                    Request::LogRecords(reply) => reply.send(records.take().unwrap()),
                    Request::RunningCommands(reply) => reply.send(running.take().unwrap()),
                    Request::Show(show) => {
                        output.push("<island>".to_owned());
                        show.into_parts().1.send(outcome.take().unwrap());
                    }
                    Request::Print(message) => output.push(message),
                    Request::PrintIsland(island) => output.push(outline(&island)),
                    Request::Log(record) => output.push(record.to_string()),
                    Request::Clear => output.push("<clear>".to_owned()),
                    Request::Exit => output.push("<exit>".to_owned()),
                    Request::Finished(_) => {}
                },
                std::task::Poll::Ready(None) => return output,
                std::task::Poll::Pending => std::thread::sleep(Duration::from_millis(1)),
            }
        }
    }

    /// The message part of printed lines.
    fn messages(output: &[String]) -> Vec<&str> {
        let lines = output.iter().flat_map(|o| o.lines());
        lines.map(|l| l.split_once(": ").unwrap().1).collect()
    }

    #[test]
    fn lists_records_from_a_level_up() {
        let records = || {
            vec![
                record(Level::Debug, "a", "d", 0),
                record(Level::Info, "a", "i", 0),
                record(Level::Error, "b", "e", 0),
            ]
        };
        let output = run("messages", records());
        assert_eq!(output.len(), 1, "printed at once");
        assert_eq!(messages(&output), ["i", "e"]);
        assert_eq!(messages(&run("messages debug", records())), ["d", "i", "e"]);
        assert_eq!(messages(&run("messages error", records())), ["e"]);
        assert_eq!(run("messages", vec![]), ["No messages."]);
    }

    #[test]
    fn help_lists_commands() {
        assert_eq!(
            run("help", vec![]),
            ["table (horizontal borders)\n\
              \x20 row\n\
              \x20   label \"!\"\n\
              \x20   label \"Run a shell command: !COMMAND\"\n\
              \x20 row\n\
              \x20   label \"clear\"\n\
              \x20   label \"Clear the scrollback\"\n\
              \x20 row\n\
              \x20   label \"exit\"\n\
              \x20   label \"Exit hob\"\n\
              \x20 row\n\
              \x20   label \"help\"\n\
              \x20   label \"List the commands, or describe one\"\n\
              \x20 row\n\
              \x20   label \"jobs\"\n\
              \x20   label \"List the other running commands\"\n\
              \x20 row\n\
              \x20   label \"messages\"\n\
              \x20   label \"List log messages, from LEVEL up (info by default)\"\n"]
        );
        assert_eq!(
            run("help help", vec![]),
            ["help — List the commands, or describe one\nusage: help [COMMAND]"]
        );
        assert_eq!(
            run("help nope", vec![]),
            [r#"error: no command or alias "nope""#]
        );
    }

    #[test]
    fn help_lists_and_describes_aliases() {
        let i = interpreter();
        let aliases = [("q", "exit"), ("clear", "clear")];
        i.set_aliases(aliases.map(|(name, line)| crate::Alias::new(name, line).unwrap()));
        let run = |line| run_on(&i, line, vec![], vec![], None);
        let table = &run("help")[0];
        assert!(
            table.ends_with(
                "\x20 row\n\
                 \x20   label \"clear\"\n\
                 \x20   label \"Alias for clear\"\n\
                 \x20 row\n\
                 \x20   label \"q\"\n\
                 \x20   label \"Alias for exit\"\n"
            ),
            "{table}"
        );
        assert_eq!(run("help q"), ["q is an alias for exit"]);
        assert_eq!(
            run("help clear"),
            ["clear is an alias for clear\nclear — Clear the scrollback\nusage: clear"]
        );
    }

    #[test]
    fn clear_asks_to_clear() {
        assert_eq!(run("clear", vec![]), ["<clear>"]);
        assert_eq!(
            run("clear x", vec![]),
            [r#"error: unexpected argument "x"; usage: clear"#]
        );
    }

    #[test]
    fn exit_is_described_with_the_interpreters_name() {
        let mut interpreter = Interpreter::named("kettle");
        register(&mut interpreter);
        let mut requests = interpreter.run("help exit").unwrap();
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);
        let message = loop {
            match std::pin::Pin::new(&mut requests).poll_next(&mut cx) {
                std::task::Poll::Ready(Some(Request::Print(message))) => break message,
                std::task::Poll::Ready(other) => panic!("unexpected {:?}", other.is_some()),
                std::task::Poll::Pending => std::thread::sleep(Duration::from_millis(1)),
            }
        };
        assert!(message.contains("Exit kettle"), "{message}");
    }

    #[test]
    fn exit_asks_to_exit() {
        assert_eq!(run("exit", vec![]), ["<exit>"]);
        assert_eq!(
            run("exit now", vec![]),
            [r#"error: unexpected argument "now"; usage: exit"#]
        );
    }

    #[test]
    fn jobs_lists_running_commands() {
        let running = vec!["count 9".to_owned(), "confirm".to_owned()];
        assert_eq!(
            run_with("jobs", vec![], running, None),
            ["count 9\nconfirm"]
        );
        assert_eq!(run("jobs", vec![]), ["No other commands are running."]);
        assert_eq!(
            run("jobs x", vec![]),
            [r#"error: unexpected argument "x"; usage: jobs"#]
        );
    }

    #[test]
    fn exit_asks_first_if_commands_are_running() {
        let running = || vec!["count 9".to_owned()];
        let pressed = Outcome::Pressed("exit".into(), Default::default());
        assert_eq!(
            run_with("exit", vec![], running(), Some(pressed)),
            ["<island>", "<exit>"]
        );
        assert_eq!(
            run_with("exit", vec![], running(), Some(Outcome::Cancelled)),
            ["<island>", "Not exiting."]
        );
    }

    /// What a shell command prints or logs, as one string.
    fn shell(line: &str) -> String {
        run(line, vec![]).join("\n")
    }

    #[test]
    fn shell_commands_print_their_output() {
        assert_eq!(shell("!echo a; echo b"), "a\nb");
        assert_eq!(shell("! printf 'no newline'"), "no newline");
        assert_eq!(shell("!echo oops >&2"), "oops");
        assert_eq!(shell("!true"), "");
    }

    #[test]
    fn shell_commands_run_in_the_working_directory() {
        let mut interpreter = Interpreter::new();
        register(&mut interpreter);
        register_shell(&mut interpreter);
        interpreter.set_cwd("/");
        let mut requests = interpreter.run("!pwd").unwrap();
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);
        let message = loop {
            match std::pin::Pin::new(&mut requests).poll_next(&mut cx) {
                std::task::Poll::Ready(Some(Request::Print(message))) => break message,
                std::task::Poll::Ready(_) => panic!("expected Print"),
                std::task::Poll::Pending => std::thread::sleep(Duration::from_millis(1)),
            }
        };
        assert_eq!(message, "/");
    }

    #[test]
    fn shell_commands_get_an_empty_stdin() {
        assert_eq!(shell("!cat; echo done"), "done");
    }

    #[test]
    fn failing_shell_commands_are_errors() {
        assert_eq!(shell("!exit 3"), "error: exited with status 3");
        assert_eq!(shell("!kill -9 $$"), "error: was killed by a signal");
        assert_eq!(shell("!"), "error: usage: !COMMAND");
    }

    #[test]
    fn shell_output_is_limited() {
        let limit = SHELL_OUTPUT_LIMIT;
        // Lines are printed without their line breaks.
        let lines = |output: &[String]| output.iter().map(|p| p.len() + 1).sum::<usize>();
        let output = run(&format!("!yes | head -c {limit}"), vec![]);
        assert_eq!(lines(&output), limit, "all of it, without a warning");
        let output = run(&format!("!yes | head -c {}", 3 * limit), vec![]);
        let (warning, printed) = output.split_last().unwrap();
        assert_eq!(warning, "warning: output truncated at 1 MiB");
        assert_eq!(lines(printed), limit);
        let output = run(
            &format!("!yes | tr -d '\\n' | head -c {}", 3 * limit),
            vec![],
        );
        assert_eq!(output.len(), 2);
        assert_eq!(output[0].len(), limit, "one long line");
    }

    #[test]
    fn rejects_bad_arguments() {
        let output = run("messages loud", vec![]);
        assert!(
            output[0].starts_with("error: unknown log level"),
            "{output:?}"
        );
        assert_eq!(
            run("messages a b", vec![]),
            [r#"error: unexpected argument "b"; usage: messages [LEVEL]"#]
        );
    }
}
